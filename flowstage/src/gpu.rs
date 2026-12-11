//! Shared hardware GPU context bound to the primary desktop output adapter.
//! Reuses the hybrid-GPU (iGPU + dGPU) adapter matching pattern proven in WinFlow,
//! plus thread-safe BGRA8 GPU texture upload helpers.

use crate::types::{BgraBitmap, GpuTexture, MonitorInfo, RectPx};
use std::mem::size_of;
use windows::core::{Interface, Result};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11ShaderResourceView,
    ID3D11Texture2D, D3D11_BIND_SHADER_RESOURCE, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_SDK_VERSION, D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE2D_DESC, D3D11_USAGE_IMMUTABLE,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter1, IDXGIDevice, IDXGIDevice3, IDXGIFactory1, IDXGIOutput1,
    DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_ERROR_NOT_FOUND, DXGI_OUTPUT_DESC,
};
use windows::Win32::Graphics::Gdi::{
    EnumDisplaySettingsW, GetMonitorInfoW, DEVMODEW, ENUM_CURRENT_SETTINGS, MONITORINFO,
};
use windows::Win32::System::Threading::{GetCurrentProcess, SetProcessWorkingSetSize};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};

/// Shared D3D11 + DXGI context on the adapter driving the primary monitor.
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
                    if r.right - r.left <= 0 || r.bottom - r.top <= 0 {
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

            let r = odesc.DesktopCoordinates;
            let rect = RectPx::new(r.left, r.top, r.right, r.bottom);

            // Query monitor work area (excludes taskbar).
            let mut mi = MONITORINFO {
                cbSize: size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            let work_rect = if GetMonitorInfoW(odesc.Monitor, &mut mi).as_bool() {
                RectPx::from_win32(mi.rcWork)
            } else {
                rect
            };

            // Query effective monitor DPI.
            let mut dpi_x = 96u32;
            let mut dpi_y = 96u32;
            let dpi = if GetDpiForMonitor(odesc.Monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y)
                .is_ok()
                && dpi_x >= 96
            {
                dpi_x
            } else {
                96
            };

            // Query real display refresh rate (e.g. 180Hz).
            let mut devmode = DEVMODEW {
                dmSize: size_of::<DEVMODEW>() as u16,
                ..Default::default()
            };
            let refresh_hz = if EnumDisplaySettingsW(
                windows::core::PCWSTR(odesc.DeviceName.as_ptr()),
                ENUM_CURRENT_SETTINGS,
                &mut devmode,
            )
            .as_bool()
                && devmode.dmDisplayFrequency >= 30
            {
                devmode.dmDisplayFrequency
            } else {
                60
            };

            let monitor = MonitorInfo {
                rect,
                work_rect,
                width: (rect.right - rect.left) as u32,
                height: (rect.bottom - rect.top) as u32,
                dpi,
                scale_factor: dpi as f32 / 96.0,
                refresh_hz,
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

    /// Create an immutable GPU texture + SRV from tightly-packed BGRA8 pixel data.
    /// Uses only `ID3D11Device` (thread-safe in D3D11).
    pub fn upload_bgra_bitmap(device: &ID3D11Device, bmp: &BgraBitmap) -> Result<GpuTexture> {
        if bmp.width == 0 || bmp.height == 0 || bmp.data.len() < (bmp.width * bmp.height * 4) as usize
        {
            return Err(windows::core::Error::from(
                windows::Win32::Foundation::E_INVALIDARG,
            ));
        }

        let desc = D3D11_TEXTURE2D_DESC {
            Width: bmp.width,
            Height: bmp.height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_IMMUTABLE,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };

        let init = D3D11_SUBRESOURCE_DATA {
            pSysMem: bmp.data.as_ptr() as *const _,
            SysMemPitch: bmp.width * 4,
            SysMemSlicePitch: 0,
        };

        unsafe {
            let mut texture: Option<ID3D11Texture2D> = None;
            device.CreateTexture2D(&desc, Some(&init), Some(&mut texture))?;
            let texture = texture.unwrap();

            let mut srv: Option<ID3D11ShaderResourceView> = None;
            device.CreateShaderResourceView(&texture, None, Some(&mut srv))?;
            let srv = srv.unwrap();

            Ok(GpuTexture {
                texture,
                srv,
                width: bmp.width,
                height: bmp.height,
                has_alpha_mask: bmp.has_alpha_mask,
            })
        }
    }

    /// Release cached GPU driver/DXGI memory and trim the process working set when idle.
    #[allow(dead_code)]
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
