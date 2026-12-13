use crate::types::{MonitorInfo, RectPx};
use windows::core::{Interface, Result};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_SDK_VERSION,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter1, IDXGIDevice, IDXGIDevice1, IDXGIDevice3, IDXGIFactory1,
    IDXGIOutput1, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_ERROR_NOT_FOUND, DXGI_OUTPUT_DESC,
};
use windows::Win32::System::Threading::{GetCurrentProcess, SetProcessWorkingSetSize};

/// Shared GPU context bound strictly to the adapter driving the primary active desktop output.
/// Sharing this single device between DXGI Desktop Duplication and DirectComposition guarantees
/// zero-copy VRAM texture cropping and avoids hybrid-GPU (iGPU + dGPU) adapter mismatches.
#[allow(dead_code)]
pub struct GpuContext {
    pub factory: IDXGIFactory1,
    pub adapter: IDXGIAdapter1,
    pub output: IDXGIOutput1,
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
    pub dxgi_device: IDXGIDevice,
    pub monitor: MonitorInfo,
}

impl GpuContext {
    /// Discover the hardware adapter driving the primary desktop output (containing origin 0,0,
    /// or the first attached desktop output) and initialize a BGRA-capable D3D11 device on it.
    pub fn new_for_primary_monitor() -> Result<Self> {
        unsafe {
            let factory: IDXGIFactory1 = CreateDXGIFactory1()?;

            let mut fallback_candidate: Option<(IDXGIAdapter1, IDXGIOutput1, DXGI_OUTPUT_DESC)> =
                None;
            let mut primary_candidate: Option<(IDXGIAdapter1, IDXGIOutput1, DXGI_OUTPUT_DESC)> =
                None;

            let mut adapter_idx = 0u32;
            loop {
                let adapter = match factory.EnumAdapters1(adapter_idx) {
                    Ok(a) => a,
                    Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                    Err(e) => return Err(e),
                };
                adapter_idx += 1;

                let adesc = adapter.GetDesc1()?;
                // Skip software WARP adapters.
                if (adesc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0 {
                    continue;
                }

                let mut output_idx = 0u32;
                loop {
                    let output = match adapter.EnumOutputs(output_idx) {
                        Ok(o) => o,
                        Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                        Err(e) => return Err(e),
                    };
                    output_idx += 1;

                    let odesc = output.GetDesc()?;
                    if !odesc.AttachedToDesktop.as_bool() {
                        continue;
                    }

                    let r = odesc.DesktopCoordinates;
                    let width = r.right - r.left;
                    let height = r.bottom - r.top;
                    if width <= 0 || height <= 0 {
                        continue;
                    }

                    let output1: IDXGIOutput1 = output.cast()?;
                    let is_primary = r.left == 0 && r.top == 0;
                    if is_primary {
                        primary_candidate = Some((adapter.clone(), output1, odesc));
                        break;
                    } else if fallback_candidate.is_none() {
                        fallback_candidate = Some((adapter.clone(), output1, odesc));
                    }
                }

                if primary_candidate.is_some() {
                    break;
                }
            }

            let (adapter, output, odesc) = primary_candidate
                .or(fallback_candidate)
                .ok_or_else(|| windows::core::Error::from(DXGI_ERROR_NOT_FOUND))?;

            let feature_levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
            let mut device: Option<ID3D11Device> = None;
            let mut context: Option<ID3D11DeviceContext> = None;

            D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                None,
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&feature_levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )?;

            let device = device.unwrap();
            let context = context.unwrap();
            let dxgi_device: IDXGIDevice = device.cast()?;
            if let Ok(dxgi1) = dxgi_device.cast::<IDXGIDevice1>() {
                let _ = dxgi1.SetMaximumFrameLatency(1);
            }
            // Request Windows 10+ WDDM Absolute Priority Mode (bit 30 = 0x4000_0000, level 19)
            // when elevated so tiny 1-quad WinFlow frames preempt heavy Chromium/Electron
            // SW_RESTORE GPU bursts on shared Intel UHD graphics while staying below DWM's
            // hard-realtime band. Falls back to relative priority 5 if non-elevated/unsupported.
            const DXGI_GPU_PRIORITY_ABSOLUTE_LEVEL_19: i32 = 0x4000_0000 | 19;
            if dxgi_device
                .SetGPUThreadPriority(DXGI_GPU_PRIORITY_ABSOLUTE_LEVEL_19)
                .is_err()
            {
                let _ = dxgi_device.SetGPUThreadPriority(5);
            }

            use windows::Win32::Graphics::Gdi::{EnumDisplaySettingsW, DEVMODEW, ENUM_CURRENT_SETTINGS};
            let mut mode = DEVMODEW { dmSize: std::mem::size_of::<DEVMODEW>() as u16, ..Default::default() };
            let refresh = if EnumDisplaySettingsW(windows::core::PCWSTR(odesc.DeviceName.as_ptr()), ENUM_CURRENT_SETTINGS, &mut mode).as_bool()
                && (24..=1000).contains(&mode.dmDisplayFrequency) { mode.dmDisplayFrequency } else { 60 };
            let r = odesc.DesktopCoordinates;
            let monitor = MonitorInfo {
                rect: RectPx::new(r.left, r.top, r.right, r.bottom),
                width: (r.right - r.left) as u32,
                height: (r.bottom - r.top) as u32,
                refresh_hz: refresh,
            };

            Ok(Self {
                factory,
                adapter,
                output,
                device,
                context,
                dxgi_device,
                monitor,
            })
        }
    }

    /// Release cached DXGI/driver staging memory and trim process working set when idle.
    pub fn trim_memory(&self) {
        unsafe {
            self.context.ClearState();
            self.context.Flush();
            if let Ok(dxgi3) = self.dxgi_device.cast::<IDXGIDevice3>() {
                dxgi3.Trim();
            }
            let _ = SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX);
        }
    }
}
