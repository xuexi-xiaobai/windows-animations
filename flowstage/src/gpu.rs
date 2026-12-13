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
    ID3D11Texture2D, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_RESOURCE_MISC_GENERATE_MIPS, D3D11_SDK_VERSION,
    D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_IMMUTABLE,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter1, IDXGIDevice, IDXGIDevice1, IDXGIDevice3, IDXGIFactory1,
    IDXGIOutput1, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_ERROR_NOT_FOUND, DXGI_OUTPUT_DESC,
};
use windows::Win32::Foundation::POINT;
use windows::Win32::Graphics::Gdi::{
    EnumDisplaySettingsW, GetMonitorInfoW, MonitorFromPoint, DEVMODEW, ENUM_CURRENT_SETTINGS,
    HMONITOR, MONITORINFO, MONITORINFOEXW, MONITOR_DEFAULTTOPRIMARY, MONITOR_DEFAULTTONEAREST,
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
            if let Ok(dxgi1) = dxgi_device.cast::<IDXGIDevice1>() {
                // Keep 3 frames of pipelining so full-screen 2560x1528 composition on Intel UHD
                // never stalls CPU Present(0) waiting for DWM retirement (latency=1 regressed
                // present_ms from <1ms to 10-35ms on this machine).
                let _ = dxgi1.SetMaximumFrameLatency(3);
            }
            // Request WDDM Absolute High GPU priority (0x4000_0000 | 19) when elevated so DWM/iGPU
            // scheduling prioritizes FlowStage during Mission Control & Alt+Tab bursts, with safe
            // fallback to relative priority 5 when non-elevated.
            const WDDM_ABSOLUTE_PRIORITY_HIGH: i32 = (0x4000_0000u32 | 19u32) as i32;
            if dxgi_device
                .SetGPUThreadPriority(WDDM_ABSOLUTE_PRIORITY_HIGH)
                .is_err()
            {
                let _ = dxgi_device.SetGPUThreadPriority(5);
            }

            let r = odesc.DesktopCoordinates;
            let fallback_rect = RectPx::new(r.left, r.top, r.right, r.bottom);
            let monitor = query_monitor_info_from_hmonitor(
                odesc.Monitor,
                fallback_rect,
                Some(odesc.DeviceName.as_ptr()),
            );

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

    /// Re-query the primary/bound monitor geometry, work area (`rcWork`), DPI, and refresh rate.
    /// Returns `true` when `self.monitor` changed.
    pub fn refresh_monitor_info(&mut self) -> bool {
        unsafe {
            let hmonitor = if self.monitor.rect.left == 0 && self.monitor.rect.top == 0 {
                MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY)
            } else if let Ok(odesc) = self.output.GetDesc() {
                odesc.Monitor
            } else {
                MonitorFromPoint(
                    POINT {
                        x: self.monitor.rect.left,
                        y: self.monitor.rect.top,
                    },
                    MONITOR_DEFAULTTONEAREST,
                )
            };
            if hmonitor.0.is_null() {
                return false;
            }
            let updated = query_monitor_info_from_hmonitor(hmonitor, self.monitor.rect, None);
            if updated != self.monitor {
                self.monitor = updated;
                true
            } else {
                false
            }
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

    /// Compute the mip level count for a card texture. Small icons/cards stay at 1 level,
    /// while large window captures use up to 5 mip levels so thumbnail downscaling uses
    /// hardware trilinear filtering instead of 4-tap software supersampling.
    pub fn mip_levels_for_size(w: u32, h: u32) -> u32 {
        if w < 256 || h < 256 {
            return 1;
        }
        let max_dim = w.max(h);
        (32 - max_dim.leading_zeros()).min(5)
    }

    /// Upload tightly-packed BGRA8 pixel data with hardware-generated mipmaps when large
    /// enough to benefit from mipmapped thumbnail sampling.
    pub fn upload_bgra_bitmap_mipmapped(
        gpu: &GpuContext,
        bmp: &BgraBitmap,
    ) -> Result<GpuTexture> {
        let mip_levels = Self::mip_levels_for_size(bmp.width, bmp.height);
        if mip_levels <= 1 {
            return Self::upload_bgra_bitmap(&gpu.device, bmp);
        }
        if bmp.width == 0 || bmp.height == 0 || bmp.data.len() < (bmp.width * bmp.height * 4) as usize
        {
            return Err(windows::core::Error::from(
                windows::Win32::Foundation::E_INVALIDARG,
            ));
        }

        let desc = D3D11_TEXTURE2D_DESC {
            Width: bmp.width,
            Height: bmp.height,
            MipLevels: mip_levels,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: D3D11_RESOURCE_MISC_GENERATE_MIPS.0 as u32,
        };

        unsafe {
            let mut texture: Option<ID3D11Texture2D> = None;
            gpu.device.CreateTexture2D(&desc, None, Some(&mut texture))?;
            let texture = texture.unwrap();

            gpu.context.UpdateSubresource(
                &texture,
                0,
                None,
                bmp.data.as_ptr() as *const _,
                bmp.width * 4,
                0,
            );

            let mut srv: Option<ID3D11ShaderResourceView> = None;
            gpu.device
                .CreateShaderResourceView(&texture, None, Some(&mut srv))?;
            let srv = srv.unwrap();
            gpu.context.GenerateMips(&srv);

            Ok(GpuTexture {
                texture,
                srv,
                width: bmp.width,
                height: bmp.height,
                has_alpha_mask: bmp.has_alpha_mask,
            })
        }
    }

    /// Update an existing `D3D11_USAGE_DEFAULT` BGRA8 texture in-place via `UpdateSubresource`
    /// (and regenerate hardware mipmaps when `mip_levels > 1`), avoiding repeated GPU texture
    /// allocations during live thumbnail refreshes.
    pub fn update_bgra_texture_in_place(
        gpu: &GpuContext,
        existing: &mut GpuTexture,
        bmp: &BgraBitmap,
    ) -> bool {
        if existing.width != bmp.width
            || existing.height != bmp.height
            || bmp.width == 0
            || bmp.height == 0
            || bmp.data.len() < (bmp.width * bmp.height * 4) as usize
        {
            return false;
        }
        let mip_levels = Self::mip_levels_for_size(bmp.width, bmp.height);
        if mip_levels <= 1 {
            return false;
        }
        unsafe {
            gpu.context.UpdateSubresource(
                &existing.texture,
                0,
                None,
                bmp.data.as_ptr() as *const _,
                bmp.width * 4,
                0,
            );
            gpu.context.GenerateMips(&existing.srv);
        }
        existing.has_alpha_mask = bmp.has_alpha_mask;
        true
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

unsafe fn query_monitor_info_from_hmonitor(
    hmonitor: HMONITOR,
    fallback_rect: RectPx,
    fallback_device_name: Option<*const u16>,
) -> MonitorInfo {
    let mut mi = MONITORINFOEXW::default();
    mi.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
    let has_mi = GetMonitorInfoW(hmonitor, &mut mi.monitorInfo as *mut MONITORINFO).as_bool();

    let rect = if has_mi {
        let r = RectPx::from_win32(mi.monitorInfo.rcMonitor);
        if r.is_valid() {
            r
        } else {
            fallback_rect
        }
    } else {
        fallback_rect
    };

    let work_rect = if has_mi {
        let w = RectPx::from_win32(mi.monitorInfo.rcWork);
        w.clamp_to(rect).unwrap_or(rect)
    } else {
        rect
    };

    let mut dpi_x = 96u32;
    let mut dpi_y = 96u32;
    let dpi = if GetDpiForMonitor(hmonitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y).is_ok()
        && dpi_x >= 96
    {
        dpi_x
    } else {
        96
    };

    let device_ptr = if has_mi && mi.szDevice[0] != 0 {
        Some(mi.szDevice.as_ptr())
    } else {
        fallback_device_name
    };
    let mut devmode = DEVMODEW {
        dmSize: size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    let refresh_hz = if let Some(ptr) = device_ptr {
        if EnumDisplaySettingsW(
            windows::core::PCWSTR(ptr),
            ENUM_CURRENT_SETTINGS,
            &mut devmode,
        )
        .as_bool()
            && (24..=1000).contains(&devmode.dmDisplayFrequency)
        {
            devmode.dmDisplayFrequency
        } else {
            60
        }
    } else {
        60
    };

    MonitorInfo {
        rect,
        work_rect,
        width: rect.width().max(1) as u32,
        height: rect.height().max(1) as u32,
        dpi,
        scale_factor: dpi as f32 / 96.0,
        refresh_hz,
    }
}
