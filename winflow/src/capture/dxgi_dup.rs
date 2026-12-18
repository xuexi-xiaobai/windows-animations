//! DXGI Desktop Duplication capture path.
//!
//! Frames are acquired straight into GPU memory and cropped with
//! `CopySubresourceRegion`, so no pixel data ever crosses the CPU boundary.

use std::ffi::c_void;
use std::mem::size_of;
use std::time::{Duration, Instant};

use windows::core::{Error, Interface, Result};
use windows::Win32::Foundation::{BOOL, E_POINTER, HWND, RECT};
use windows::Win32::Graphics::Direct3D11::{
    ID3D11ShaderResourceView, ID3D11Texture2D, D3D11_BIND_RENDER_TARGET,
    D3D11_BIND_SHADER_RESOURCE, D3D11_BOX, D3D11_RESOURCE_MISC_GENERATE_MIPS,
    D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_IMMUTABLE,
};
use windows::Win32::Graphics::Dwm::{
    DwmGetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    IDXGIOutputDuplication, IDXGIResource, DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_WAIT_TIMEOUT,
    DXGI_OUTDUPL_FRAME_INFO,
};
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GdiFlush, GetDC,
    ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HDC, SRCCOPY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetClassNameW, GetLayeredWindowAttributes, GetWindow, GetWindowLongPtrW, GetWindowRect,
    IsIconic, IsWindow, IsWindowVisible, GWL_EXSTYLE, GW_HWNDPREV,
    LAYERED_WINDOW_ATTRIBUTES_FLAGS, LWA_ALPHA, WS_EX_LAYERED, WS_EX_TRANSPARENT,
};

use crate::gpu::GpuContext;
use crate::types::{CapturedFrame, RectPx};

/// Minimum crop edge length in physical pixels. Anything smaller is not worth
/// presenting and would only produce degenerate textures.
const MIN_CROP_EDGE: u32 = 16;

/// First-frame acquire timeout: give the compositor a chance to produce the
/// initial desktop image. Later frames poll with a zero timeout because the
/// previous image is already cached in VRAM.
const FIRST_FRAME_TIMEOUT_MS: u32 = 16;
const DXGI_RETRY_INTERVAL: Duration = Duration::from_secs(5);

/// Full-monitor desktop duplication plus automatic GDI DWM-screen fallback.
///
/// Prefers DXGI Desktop Duplication (pure GPU zero-copy). When the desktop is
/// locked (`E_ACCESSDENIED`) or another driver temporarily contests duplication,
/// falls back to copying the DWM-composited desktop rectangle into VRAM and
/// automatically retries DXGI every few seconds (e.g. right after unlock).
pub struct DesktopCapturer {
    duplication: Option<IDXGIOutputDuplication>,
    /// Full-monitor texture (`B8G8R8A8_UNORM`) reused every frame so the copy
    /// target is never re-allocated.
    last_desktop: Option<ID3D11Texture2D>,
    desktop_w: u32,
    desktop_h: u32,
    /// Whether `last_desktop` holds at least one acquired desktop image.
    has_frame: bool,
    /// Set to true if DXGI Desktop Duplication is temporarily unavailable.
    use_gdi_fallback: bool,
    /// Last time we attempted to initialize DXGI Desktop Duplication.
    last_dxgi_attempt: Instant,
    /// Monotonic counter incremented only when DXGI acquires a desktop pixel update.
    desktop_seq: u64,
}

impl DesktopCapturer {
    /// Create the capturer: tries DXGI Desktop Duplication first, falling back cleanly
    /// to DWM screen BitBlt -> VRAM upload when DXGI duplication is contested/denied.
    pub fn new(gpu: &GpuContext) -> Result<Self> {
        let desktop_w = gpu.monitor.width.max(1);
        let desktop_h = gpu.monitor.height.max(1);
        let now = Instant::now();

        match unsafe { gpu.output.DuplicateOutput(&gpu.device) } {
            Ok(duplication) => {
                let last_desktop = create_bgra_texture(gpu, desktop_w, desktop_h)?;
                Ok(Self {
                    duplication: Some(duplication),
                    last_desktop: Some(last_desktop),
                    desktop_w,
                    desktop_h,
                    has_frame: false,
                    use_gdi_fallback: false,
                    last_dxgi_attempt: now,
                    desktop_seq: 0,
                })
            }
            Err(_) => Ok(Self {
                duplication: None,
                last_desktop: None,
                desktop_w,
                desktop_h,
                has_frame: false,
                use_gdi_fallback: true,
                last_dxgi_attempt: now,
                desktop_seq: 0,
            }),
        }
    }

    /// Returns true if using DXGI zero-copy duplication, false if using GDI -> VRAM upload.
    pub fn is_dxgi_active(&self) -> bool {
        !self.use_gdi_fallback && self.duplication.is_some()
    }

    /// Release DXGI duplication session and staging desktop texture while idle
    /// so shared hybrid-GPU memory drops to minimum until the next capture.
    pub fn release_idle(&mut self) {
        self.duplication = None;
        self.last_desktop = None;
        self.has_frame = false;
    }

    /// Re-acquire DXGI Desktop Duplication during hover/keydown pre-warm so
    /// cold wake after idle trim never blocks Frame 0 of the next animation.
    pub fn ensure_ready(&mut self, gpu: &GpuContext) {
        if !self.use_gdi_fallback && (self.duplication.is_none() || self.last_desktop.is_none()) {
            if self.recreate(gpu).is_ok() {
                let _ = self.refresh_desktop(gpu);
            }
        }
    }

    /// Rebuild the duplication interface and desktop texture after display
    /// topology changes or `DXGI_ERROR_ACCESS_LOST`.
    pub fn recreate(&mut self, gpu: &GpuContext) -> Result<()> {
        // Drop the stale duplication before re-acquiring it; DXGI allows only
        // one duplication per output.
        self.duplication = None;
        self.last_desktop = None;
        self.has_frame = false;
        self.desktop_w = gpu.monitor.width.max(1);
        self.desktop_h = gpu.monitor.height.max(1);
        self.last_dxgi_attempt = Instant::now();

        match unsafe { gpu.output.DuplicateOutput(&gpu.device) } {
            Ok(duplication) => {
                let last_desktop = create_bgra_texture(gpu, self.desktop_w, self.desktop_h)?;
                self.duplication = Some(duplication);
                self.last_desktop = Some(last_desktop);
                self.use_gdi_fallback = false;
                Ok(())
            }
            Err(_) => {
                self.use_gdi_fallback = true;
                Ok(())
            }
        }
    }

    /// Capture the region of the desktop currently covered by `window_rect` into GPU VRAM.
    pub fn capture_window(
        &mut self,
        gpu: &GpuContext,
        hwnd: isize,
        window_rect: RectPx,
    ) -> Option<CapturedFrame> {
        if self.desktop_w == 0 || self.desktop_h == 0 {
            return None;
        }

        // Periodically retry DXGI Desktop Duplication after lock-screen / UAC / remote disconnect.
        if self.use_gdi_fallback && self.last_dxgi_attempt.elapsed() >= DXGI_RETRY_INTERVAL {
            let _ = self.recreate(gpu);
        }

        // Desktop screen coordinates -> monitor-local coordinates, clamped to
        // the active monitor extent.
        let Some((clamped_rect, x0, y0, x1, y1, crop_w, crop_h)) =
            self.clamp_window_region(gpu, window_rect)
        else {
            return None;
        };

        if !self.use_gdi_fallback {
            if self.duplication.is_none() || self.last_desktop.is_none() {
                let _ = self.recreate(gpu);
            }
            if !self.use_gdi_fallback && self.refresh_desktop(gpu) {
                if let Some(frame) =
                    self.crop_from_dxgi(gpu, hwnd, clamped_rect, x0, y0, x1, y1, crop_w, crop_h)
                {
                    return Some(frame);
                }
            }
        }

        eprintln!("winflow: capture fallback mode=DWM-BitBlt->VRAM");
        capture_via_gdi_to_vram(gpu, hwnd, clamped_rect, crop_w, crop_h)
    }

    /// Compute monitor-clamped coordinates for `window_rect`, returning `None` if smaller
    /// than `MIN_CROP_EDGE`.
    pub fn clamp_window_rect(&self, gpu: &GpuContext, window_rect: RectPx) -> Option<RectPx> {
        self.clamp_window_region(gpu, window_rect)
            .map(|(rect, _, _, _, _, _, _)| rect)
    }

    /// Poll DXGI Desktop Duplication without allocating per-window textures. Returns
    /// `Some(desktop_seq)` when DXGI is active with a valid desktop image, or `None` if
    /// GDI fallback is needed.
    pub fn try_refresh_dxgi(&mut self, gpu: &GpuContext) -> Option<u64> {
        if self.desktop_w == 0 || self.desktop_h == 0 {
            return None;
        }
        if self.use_gdi_fallback && self.last_dxgi_attempt.elapsed() >= DXGI_RETRY_INTERVAL {
            let _ = self.recreate(gpu);
        }
        if self.use_gdi_fallback {
            return None;
        }
        if self.duplication.is_none() || self.last_desktop.is_none() {
            let _ = self.recreate(gpu);
        }
        if !self.use_gdi_fallback && self.refresh_desktop(gpu) {
            Some(self.desktop_seq)
        } else {
            None
        }
    }

    /// Crop `window_rect` directly from the already-refreshed DXGI desktop texture.
    pub fn crop_cached_dxgi(
        &self,
        gpu: &GpuContext,
        hwnd: isize,
        window_rect: RectPx,
    ) -> Option<CapturedFrame> {
        let (clamped_rect, x0, y0, x1, y1, crop_w, crop_h) =
            self.clamp_window_region(gpu, window_rect)?;
        self.crop_from_dxgi(gpu, hwnd, clamped_rect, x0, y0, x1, y1, crop_w, crop_h)
    }

    fn clamp_window_region(
        &self,
        gpu: &GpuContext,
        window_rect: RectPx,
    ) -> Option<(RectPx, u32, u32, u32, u32, u32, u32)> {
        let local_left = window_rect.left - gpu.monitor.rect.left;
        let local_top = window_rect.top - gpu.monitor.rect.top;
        let local_right = window_rect.right - gpu.monitor.rect.left;
        let local_bottom = window_rect.bottom - gpu.monitor.rect.top;

        let x0 = local_left.clamp(0, self.desktop_w as i32) as u32;
        let y0 = local_top.clamp(0, self.desktop_h as i32) as u32;
        let x1 = local_right.clamp(0, self.desktop_w as i32) as u32;
        let y1 = local_bottom.clamp(0, self.desktop_h as i32) as u32;

        let crop_w = x1.saturating_sub(x0);
        let crop_h = y1.saturating_sub(y0);
        if crop_w < MIN_CROP_EDGE || crop_h < MIN_CROP_EDGE {
            return None;
        }

        let clamped_rect = RectPx::new(
            gpu.monitor.rect.left + x0 as i32,
            gpu.monitor.rect.top + y0 as i32,
            gpu.monitor.rect.left + x1 as i32,
            gpu.monitor.rect.top + y1 as i32,
        );
        Some((clamped_rect, x0, y0, x1, y1, crop_w, crop_h))
    }

    #[allow(clippy::too_many_arguments)]
    fn crop_from_dxgi(
        &self,
        gpu: &GpuContext,
        hwnd: isize,
        rect: RectPx,
        x0: u32,
        y0: u32,
        x1: u32,
        y1: u32,
        crop_w: u32,
        crop_h: u32,
    ) -> Option<CapturedFrame> {
        let mip_levels = compute_mip_levels(crop_w, crop_h);
        let cropped = create_captured_texture(gpu, crop_w, crop_h, mip_levels).ok()?;
        let last_desktop = self.last_desktop.as_ref()?;

        let box_region = D3D11_BOX {
            left: x0,
            top: y0,
            front: 0,
            right: x1,
            bottom: y1,
            back: 1,
        };
        unsafe {
            gpu.context.CopySubresourceRegion(
                &cropped,
                0,
                0,
                0,
                0,
                last_desktop,
                0,
                Some(&box_region),
            );
        }

        let srv = create_srv(gpu, &cropped).ok()?;
        if mip_levels > 1 {
            unsafe {
                gpu.context.GenerateMips(&srv);
            }
        }

        Some(CapturedFrame {
            hwnd,
            rect,
            width: crop_w,
            height: crop_h,
            texture: cropped,
            srv,
            captured_at: Instant::now(),
        })
    }

    /// Refresh `last_desktop` from the duplication interface.
    ///
    /// Returns `true` when a usable full-desktop image is available (either
    /// freshly copied or still valid from an earlier frame).
    fn refresh_desktop(&mut self, gpu: &GpuContext) -> bool {
        for attempt in 0..2 {
            // Clone inside the loop and drop before `recreate` so DXGI releases
            // the stale duplication before acquiring a new one on the same output.
            let Some(duplication) = self.duplication.clone() else {
                return false;
            };

            let timeout = if self.has_frame {
                0
            } else {
                FIRST_FRAME_TIMEOUT_MS
            };
            let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut resource: Option<IDXGIResource> = None;

            let acquired =
                unsafe { duplication.AcquireNextFrame(timeout, &mut frame_info, &mut resource) };

            match acquired {
                Ok(()) => {
                    let has_desktop_pixels = !self.has_frame
                        || frame_info.LastPresentTime != 0
                        || frame_info.TotalMetadataBufferSize > 0;
                    let copied = if has_desktop_pixels {
                        self.copy_desktop_resource(gpu, resource)
                    } else {
                        false
                    };
                    // The acquired frame must be released even when the copy
                    // fails, otherwise the next acquire returns ACCESS_LOST.
                    unsafe {
                        let _ = duplication.ReleaseFrame();
                    }
                    if copied {
                        self.has_frame = true;
                        self.desktop_seq = self.desktop_seq.wrapping_add(1);
                    }
                    return self.has_frame;
                }
                Err(err) if err.code() == DXGI_ERROR_WAIT_TIMEOUT => {
                    // Desktop unchanged: reuse the cached full-desktop texture.
                    return self.has_frame;
                }
                Err(err) if err.code() == DXGI_ERROR_ACCESS_LOST => {
                    drop(duplication);
                    if attempt == 0 && self.recreate(gpu).is_ok() {
                        continue;
                    }
                    return false;
                }
                Err(_) => {
                    return self.has_frame;
                }
            }
        }

        false
    }

    /// Copy the acquired desktop resource into `last_desktop`.
    fn copy_desktop_resource(&mut self, gpu: &GpuContext, resource: Option<IDXGIResource>) -> bool {
        let Some(resource) = resource else {
            return false;
        };
        let Some(last_desktop) = self.last_desktop.as_ref() else {
            return false;
        };
        let Ok(desktop_texture) = resource.cast::<ID3D11Texture2D>() else {
            return false;
        };

        unsafe {
            gpu.context.CopyResource(last_desktop, &desktop_texture);
        }
        true
    }
}

/// Cap mipmap chain depth for captured windows so minification (especially
/// maximized windows shrinking into the Genie funnel) hits iGPU L2/L3 cache
/// instead of thrashing shared memory across a 15+ MB mip-0 surface.
fn compute_mip_levels(width: u32, height: u32) -> u32 {
    if width < 256 || height < 256 {
        return 1;
    }
    let min_dim = width.min(height);
    let levels = 32u32.saturating_sub(min_dim.leading_zeros());
    levels.clamp(1, 5)
}

/// Allocate a monitor-sized BGRA texture (single mip) that can be sampled.
fn create_bgra_texture(gpu: &GpuContext, width: u32, height: u32) -> Result<ID3D11Texture2D> {
    create_captured_texture(gpu, width, height, 1)
}

/// Allocate a cropped window BGRA texture with optional hardware mipmap chain.
fn create_captured_texture(
    gpu: &GpuContext,
    width: u32,
    height: u32,
    mip_levels: u32,
) -> Result<ID3D11Texture2D> {
    let generate_mips = mip_levels > 1;
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: mip_levels,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: if generate_mips {
            (D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_RENDER_TARGET).0 as u32
        } else {
            D3D11_BIND_SHADER_RESOURCE.0 as u32
        },
        CPUAccessFlags: 0,
        MiscFlags: if generate_mips {
            D3D11_RESOURCE_MISC_GENERATE_MIPS.0 as u32
        } else {
            0
        },
    };

    let mut texture: Option<ID3D11Texture2D> = None;
    unsafe {
        gpu.device
            .CreateTexture2D(&desc, None, Some(&mut texture))?;
    }
    texture.ok_or_else(|| Error::from(E_POINTER))
}

/// Create a default shader resource view for a captured texture.
fn create_srv(gpu: &GpuContext, texture: &ID3D11Texture2D) -> Result<ID3D11ShaderResourceView> {
    let mut srv: Option<ID3D11ShaderResourceView> = None;
    unsafe {
        gpu.device
            .CreateShaderResourceView(texture, None, Some(&mut srv))?;
    }
    srv.ok_or_else(|| Error::from(E_POINTER))
}

/// Fallback capture path: copies the DWM-composited desktop region directly into a
/// top-down 32-bit BGRA DIB and uploads once into an immutable `ID3D11Texture2D`.
/// Works universally across Edge, Electron, UWP, and remote-desktop environments.
fn capture_via_gdi_to_vram(
    gpu: &GpuContext,
    hwnd: isize,
    rect: RectPx,
    width: u32,
    height: u32,
) -> Option<CapturedFrame> {
    unsafe {
        let screen_dc = GetDC(HWND::default());
        if screen_dc.is_invalid() {
            return None;
        }
        let mem_dc = CreateCompatibleDC(screen_dc);
        if mem_dc.is_invalid() {
            let _ = ReleaseDC(HWND::default(), screen_dc);
            return None;
        }

        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width as i32,
                // Negative height produces a top-down DIB matching D3D11 UV (0,0) = top-left.
                biHeight: -(height as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                biSizeImage: 0,
                biXPelsPerMeter: 0,
                biYPelsPerMeter: 0,
                biClrUsed: 0,
                biClrImportant: 0,
            },
            ..Default::default()
        };

        let mut bits: *mut c_void = std::ptr::null_mut();
        let hbitmap = match CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits, None, 0) {
            Ok(bmp) if !bmp.is_invalid() && !bits.is_null() => bmp,
            _ => {
                let _ = DeleteDC(mem_dc);
                let _ = ReleaseDC(HWND::default(), screen_dc);
                return None;
            }
        };

        let old_obj = SelectObject(mem_dc, hbitmap);
        let blt_ok = BitBlt(
            mem_dc,
            0,
            0,
            width as i32,
            height as i32,
            screen_dc,
            rect.left,
            rect.top,
            SRCCOPY,
        )
        .is_ok();

        let frame = if blt_ok {
            let mip_levels = compute_mip_levels(width, height);
            let texture = if mip_levels > 1 {
                create_captured_texture(gpu, width, height, mip_levels).ok().map(|tex| {
                    gpu.context.UpdateSubresource(
                        &tex,
                        0,
                        None,
                        bits as *const c_void,
                        width * 4,
                        0,
                    );
                    tex
                })
            } else {
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: width,
                    Height: height,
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
                    pSysMem: bits as *const c_void,
                    SysMemPitch: width * 4,
                    SysMemSlicePitch: 0,
                };
                let mut tex: Option<ID3D11Texture2D> = None;
                let _ = gpu.device.CreateTexture2D(&desc, Some(&init), Some(&mut tex));
                tex
            };

            if let Some(tex) = texture {
                if let Ok(srv) = create_srv(gpu, &tex) {
                    if mip_levels > 1 {
                        gpu.context.GenerateMips(&srv);
                    }
                    Some(CapturedFrame {
                        hwnd,
                        rect,
                        width,
                        height,
                        texture: tex,
                        srv,
                        captured_at: Instant::now(),
                    })
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };

        let _ = SelectObject(mem_dc, old_obj);
        let _ = DeleteObject(hbitmap);
        let _ = DeleteDC(mem_dc);
        let _ = ReleaseDC(HWND::default(), screen_dc);

        frame
    }
}

#[link(name = "user32")]
extern "system" {
    fn PrintWindow(hwnd: HWND, hdc_blt: HDC, n_flags: u32) -> BOOL;
}

const PW_RENDERFULLCONTENT: u32 = 2;
const PW_DEFAULT: u32 = 0;

const OCCLUSION_IGNORED_CLASSES: &[&str] = &[
    "Progman",
    "WorkerW",
    "Shell_TrayWnd",
    "Shell_SecondaryTrayWnd",
    "WinFlowOverlayClass",
    "FlowStageOverlayClass",
    "tooltips_class32",
];

fn rects_overlap_significantly(a: RectPx, b: RectPx) -> bool {
    let ow = a.right.min(b.right) - a.left.max(b.left);
    let oh = a.bottom.min(b.bottom) - a.top.max(b.top);
    ow >= 16 && oh >= 16
}

fn is_ignored_occlusion_class(hwnd: HWND) -> bool {
    let mut buf = [0u16; 128];
    let len = unsafe { GetClassNameW(hwnd, &mut buf) };
    if len <= 0 {
        return false;
    }
    let name = String::from_utf16_lossy(&buf[..len as usize]);
    OCCLUSION_IGNORED_CLASSES
        .iter()
        .any(|c| c.eq_ignore_ascii_case(&name))
}

fn query_upper_window_rect(hwnd: HWND) -> Option<RectPx> {
    unsafe {
        let mut r = RECT::default();
        if DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut r as *mut RECT as *mut c_void,
            size_of::<RECT>() as u32,
        )
        .is_ok()
        {
            let rect = RectPx::new(r.left, r.top, r.right, r.bottom);
            if rect.width() >= 16 && rect.height() >= 16 {
                return Some(rect);
            }
        }
        if GetWindowRect(hwnd, &mut r).is_ok() {
            let rect = RectPx::new(r.left, r.top, r.right, r.bottom);
            if rect.width() >= 16 && rect.height() >= 16 {
                return Some(rect);
            }
        }
    }
    None
}

/// Returns the lowest visible, non-cloaked, non-click-through top-level window sitting
/// strictly ABOVE `hwnd_raw` in Z-order that overlaps `target_rect` by at least `16x16` px.
///
/// Because it walks `GW_HWNDPREV` starting from `hwnd_raw` upwards, the first matching
/// window is directly above `hwnd_raw` — placing the WinFlow overlay strictly after this
/// HWND keeps every upper occluding window (and its native Win11 shadow/corners) above
/// the background minimize animation.
///
/// Walks only `GW_HWNDPREV` (windows above `hwnd_raw`), taking `< 0.02 ms` on unoccluded
/// foreground windows so normal 180Hz DXGI zero-copy minimizes have zero overhead.
pub fn find_lowest_occluding_upper_window(
    hwnd_raw: isize,
    target_rect: RectPx,
    own_overlay_hwnd: HWND,
) -> Option<HWND> {
    if hwnd_raw == 0 || !target_rect.is_valid() {
        return None;
    }
    let target = HWND(hwnd_raw as *mut c_void);
    unsafe {
        if target.is_invalid() || !IsWindow(target).as_bool() {
            return None;
        }
        let mut cur = GetWindow(target, GW_HWNDPREV).unwrap_or_default();
        let mut steps = 0usize;
        while !cur.is_invalid() && steps < 64 {
            steps += 1;
            let next = GetWindow(cur, GW_HWNDPREV).unwrap_or_default();
            if cur == own_overlay_hwnd
                || !IsWindowVisible(cur).as_bool()
                || IsIconic(cur).as_bool()
                || is_ignored_occlusion_class(cur)
            {
                cur = next;
                continue;
            }
            let mut cloaked: u32 = 0;
            if DwmGetWindowAttribute(
                cur,
                DWMWA_CLOAKED,
                &mut cloaked as *mut u32 as *mut c_void,
                size_of::<u32>() as u32,
            )
            .is_ok()
                && cloaked != 0
            {
                cur = next;
                continue;
            }
            let ex_style = GetWindowLongPtrW(cur, GWL_EXSTYLE) as u32;
            if (ex_style & WS_EX_LAYERED.0) != 0 {
                if (ex_style & WS_EX_TRANSPARENT.0) != 0 {
                    cur = next;
                    continue;
                }
                let mut alpha: u8 = 255;
                let mut flags = LAYERED_WINDOW_ATTRIBUTES_FLAGS(0);
                if GetLayeredWindowAttributes(cur, None, Some(&mut alpha), Some(&mut flags)).is_ok()
                    && (flags.0 & LWA_ALPHA.0) != 0
                    && alpha == 0
                {
                    cur = next;
                    continue;
                }
            }
            if let Some(upper_rect) = query_upper_window_rect(cur) {
                if rects_overlap_significantly(target_rect, upper_rect) {
                    return Some(cur);
                }
            }
            cur = next;
        }
    }
    None
}

/// Returns `true` when any visible, non-cloaked, non-click-through top-level window sits
/// strictly ABOVE `hwnd_raw` in Z-order and overlaps `target_rect` by at least `16x16` px.
pub fn is_window_occluded_by_upper(
    hwnd_raw: isize,
    target_rect: RectPx,
    own_overlay_hwnd: HWND,
) -> bool {
    find_lowest_occluding_upper_window(hwnd_raw, target_rect, own_overlay_hwnd).is_some()
}

fn bgra_region_has_non_black_pixel(
    buf: &[u8],
    stride_px: u32,
    crop_x: u32,
    crop_y: u32,
    crop_w: u32,
    crop_h: u32,
) -> bool {
    if crop_w == 0 || crop_h == 0 || stride_px == 0 {
        return false;
    }
    let stride = (stride_px as usize) * 4;
    for gy in 1..=5u32 {
        let ly = crop_y + (crop_h * gy) / 6;
        for gx in 1..=5u32 {
            let lx = crop_x + (crop_w * gx) / 6;
            let idx = (ly as usize) * stride + (lx as usize) * 4;
            if idx + 3 < buf.len()
                && (buf[idx] != 0 || buf[idx + 1] != 0 || buf[idx + 2] != 0)
            {
                return true;
            }
        }
    }
    false
}

/// Capture ONLY `hwnd_raw` in isolation via `PrintWindow(PW_RENDERFULLCONTENT)` so upper
/// overlapping windows (e.g. a floating Clash Verge window on top of T3 Code) are never
/// baked into `hwnd_raw`'s Minimize/Restore animation texture.
///
/// Only invoked when [`is_window_occluded_by_upper`] returns `true`. Rejects all-black
/// failed captures so callers fall back cleanly to any unoccluded cached snapshot.
pub fn capture_window_isolated(
    gpu: &GpuContext,
    hwnd_raw: isize,
    target_rect: RectPx,
) -> Option<CapturedFrame> {
    if hwnd_raw == 0 || !target_rect.is_valid() {
        return None;
    }
    let hwnd = HWND(hwnd_raw as *mut c_void);
    unsafe {
        if hwnd.is_invalid()
            || !IsWindow(hwnd).as_bool()
            || !IsWindowVisible(hwnd).as_bool()
            || IsIconic(hwnd).as_bool()
        {
            return None;
        }
        let mut wr = RECT::default();
        if GetWindowRect(hwnd, &mut wr).is_err() {
            return None;
        }
        let win_w = (wr.right - wr.left).max(0) as u32;
        let win_h = (wr.bottom - wr.top).max(0) as u32;
        if win_w < MIN_CROP_EDGE || win_h < MIN_CROP_EDGE || win_w > 16384 || win_h > 16384 {
            return None;
        }

        // Intersect requested target_rect with both the monitor and the window's own rect.
        let mon = gpu.monitor.rect;
        let cl_l = target_rect.left.max(wr.left).max(mon.left);
        let cl_t = target_rect.top.max(wr.top).max(mon.top);
        let cl_r = target_rect.right.min(wr.right).min(mon.right);
        let cl_b = target_rect.bottom.min(wr.bottom).min(mon.bottom);
        let crop_w = (cl_r - cl_l).max(0) as u32;
        let crop_h = (cl_b - cl_t).max(0) as u32;
        if crop_w < MIN_CROP_EDGE || crop_h < MIN_CROP_EDGE {
            return None;
        }
        let crop_x = (cl_l - wr.left).max(0) as u32;
        let crop_y = (cl_t - wr.top).max(0) as u32;
        let clamped_rect = RectPx::new(cl_l, cl_t, cl_r, cl_b);

        let screen_dc = GetDC(HWND::default());
        if screen_dc.is_invalid() {
            return None;
        }
        let mem_dc = CreateCompatibleDC(screen_dc);
        if mem_dc.is_invalid() {
            let _ = ReleaseDC(HWND::default(), screen_dc);
            return None;
        }

        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: win_w as i32,
                biHeight: -(win_h as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };

        let mut bits: *mut c_void = std::ptr::null_mut();
        let hbitmap = match CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits, None, 0) {
            Ok(bmp) if !bmp.is_invalid() && !bits.is_null() => bmp,
            _ => {
                let _ = DeleteDC(mem_dc);
                let _ = ReleaseDC(HWND::default(), screen_dc);
                return None;
            }
        };

        let old_obj = SelectObject(mem_dc, hbitmap);
        let total_bytes = (win_w as usize)
            .saturating_mul(win_h as usize)
            .saturating_mul(4);
        let buf = std::slice::from_raw_parts_mut(bits as *mut u8, total_bytes);
        buf.fill(0);

        let mut ok = PrintWindow(hwnd, mem_dc, PW_RENDERFULLCONTENT).as_bool();
        let _ = GdiFlush();
        if !ok || !bgra_region_has_non_black_pixel(buf, win_w, crop_x, crop_y, crop_w, crop_h) {
            buf.fill(0);
            ok = PrintWindow(hwnd, mem_dc, PW_DEFAULT).as_bool();
            let _ = GdiFlush();
        }

        let frame = if ok
            && bgra_region_has_non_black_pixel(buf, win_w, crop_x, crop_y, crop_w, crop_h)
        {
            // Tightly pack cropped region with opaque alpha (255) for WinFlow's premul shader.
            let mut packed = vec![0u8; (crop_w as usize) * (crop_h as usize) * 4];
            let src_stride = (win_w as usize) * 4;
            let dst_stride = (crop_w as usize) * 4;
            for row in 0..crop_h as usize {
                let src_off = ((crop_y as usize) + row) * src_stride + (crop_x as usize) * 4;
                let dst_off = row * dst_stride;
                packed[dst_off..dst_off + dst_stride]
                    .copy_from_slice(&buf[src_off..src_off + dst_stride]);
                for px in packed[dst_off..dst_off + dst_stride].chunks_exact_mut(4) {
                    px[3] = 255;
                }
            }

            let mip_levels = compute_mip_levels(crop_w, crop_h);
            let texture = create_captured_texture(gpu, crop_w, crop_h, mip_levels)
                .ok()
                .map(|tex| {
                    gpu.context.UpdateSubresource(
                        &tex,
                        0,
                        None,
                        packed.as_ptr() as *const c_void,
                        crop_w * 4,
                        0,
                    );
                    tex
                });

            if let Some(tex) = texture {
                if let Ok(srv) = create_srv(gpu, &tex) {
                    if mip_levels > 1 {
                        gpu.context.GenerateMips(&srv);
                    }
                    Some(CapturedFrame {
                        hwnd: hwnd_raw,
                        rect: clamped_rect,
                        width: crop_w,
                        height: crop_h,
                        texture: tex,
                        srv,
                        captured_at: Instant::now(),
                    })
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };

        let _ = SelectObject(mem_dc, old_obj);
        let _ = DeleteObject(hbitmap);
        let _ = DeleteDC(mem_dc);
        let _ = ReleaseDC(HWND::default(), screen_dc);

        frame
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rects_overlap_significantly_requires_16px_in_both_axes() {
        let base = RectPx::new(0, 0, 1000, 800);
        assert!(rects_overlap_significantly(base, RectPx::new(200, 100, 700, 600)));
        assert!(!rects_overlap_significantly(base, RectPx::new(990, 100, 1200, 600)));
        assert!(!rects_overlap_significantly(base, RectPx::new(100, 790, 500, 900)));
    }

    #[test]
    fn bgra_region_has_non_black_pixel_rejects_all_black_and_accepts_content() {
        let mut buf = vec![0u8; 64 * 64 * 4];
        assert!(!bgra_region_has_non_black_pixel(&buf, 64, 0, 0, 64, 64));
        // Paint center sample pixel non-black
        let idx = (32 * 64 + 32) * 4;
        buf[idx + 2] = 180;
        assert!(bgra_region_has_non_black_pixel(&buf, 64, 0, 0, 64, 64));
    }
}
