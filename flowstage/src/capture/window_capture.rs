//! [Hydrogen-3] DXGI Desktop Duplication + background PrintWindow capture helpers.

#![allow(dead_code)]

use crate::gpu::GpuContext;
use crate::types::{BgraBitmap, CapturedWindowBitmap, GpuTexture, HwndKey, RectPx};
use crossbeam_channel::Receiver;
use std::collections::{HashSet, VecDeque};
use std::ffi::OsString;
use std::mem::size_of;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::slice;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use windows::core::{w, Interface, PCWSTR};
use windows::Win32::Foundation::{BOOL, GENERIC_READ, HWND, RECT, RPC_E_CHANGED_MODE};
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11ShaderResourceView, ID3D11Texture2D, D3D11_BIND_RENDER_TARGET,
    D3D11_BIND_SHADER_RESOURCE, D3D11_BOX, D3D11_RESOURCE_MISC_GENERATE_MIPS,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
};
use windows::Win32::Graphics::Dwm::{
    DwmGetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    IDXGIOutputDuplication, IDXGIResource, DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_INVALID_CALL,
    DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
};
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleDC, CreateDIBSection, CreateRectRgn, DeleteDC, DeleteObject, GdiFlush,
    GetDC, GetSysColor, GetWindowRgn, PtInRegion, ReleaseDC, SelectObject, BITMAPINFO,
    BITMAPINFOHEADER, BI_RGB, COLOR_DESKTOP, COMPLEXREGION, DIB_RGB_COLORS, HBITMAP, HDC, HGDIOBJ,
    SRCCOPY,
};
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_WICPixelFormat32bppBGRA, IWICBitmapClipper, IWICBitmapDecoder,
    IWICBitmapFrameDecode, IWICBitmapScaler, IWICFormatConverter, IWICImagingFactory, IWICPalette,
    WICBitmapDitherTypeNone, WICBitmapInterpolationModeFant, WICBitmapPaletteTypeCustom,
    WICDecodeMetadataCacheOnLoad, WICRect,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED,
};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowExW, FindWindowW, GetClassNameW, GetLayeredWindowAttributes, GetWindow,
    GetWindowLongPtrW, GetWindowRect, IsIconic, IsWindow, IsWindowVisible, SystemParametersInfoW,
    GWL_EXSTYLE, GWL_STYLE, GW_HWNDPREV, LAYERED_WINDOW_ATTRIBUTES_FLAGS, LWA_ALPHA,
    SPI_GETDESKWALLPAPER, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, WS_CAPTION, WS_EX_LAYERED,
    WS_EX_NOACTIVATE, WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT,
    WS_THICKFRAME,
};

/// Maximum width or height for foreground / direct DXGI `PrintWindow` bitmaps before worker-side box downsampling.
pub const MAX_CAPTURE_DIM: u32 = 2560;

/// Maximum width or height for occluded background `PrintWindow` bitmaps (~1.6-2.8x supersampled
/// for Mission Control cards while cutting UMA RAM and upload bandwidth by 36% vs 1600px).
pub const MAX_BACKGROUND_CAPTURE_DIM: u32 = 1280;

/// Minimum window dimensions eligible for `PrintWindow` capture.
pub const MIN_WINDOW_DIM: i32 = 32;

/// Upper sanity cap on window capture dimensions to guard against corrupted window rects.
const MAX_SAFE_CAPTURE_DIM: i32 = 16384;

/// Number of background `PrintWindow` worker threads (scratch buffers release after 1s idle).
const CAPTURE_WORKER_COUNT: usize = 4;

/// Timeout in milliseconds passed to `IDXGIOutputDuplication::AcquireNextFrame`.
const DXGI_ACQUIRE_TIMEOUT_MS: u32 = 16;

/// Shorter timeout in milliseconds when recreating a cold/idle-released `IDXGIOutputDuplication`
/// so a static desktop does not stall cold wake by a full 16ms frame interval.
const DXGI_COLD_ACQUIRE_TIMEOUT_MS: u32 = 4;

#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PrintWindowFlags(u32);

const PW_RENDERFULLCONTENT: PrintWindowFlags = PrintWindowFlags(2);
const PW_DEFAULT: PrintWindowFlags = PrintWindowFlags(0);

#[link(name = "user32")]
extern "system" {
    fn PrintWindow(hwnd: HWND, hdc_blt: HDC, n_flags: PrintWindowFlags) -> BOOL;
}

/// GPU texture together with format and usage capability metadata.
#[derive(Clone)]
pub struct CachedTexture {
    pub gpu: GpuTexture,
    pub format: DXGI_FORMAT,
    pub is_copy_target: bool,
}

impl CachedTexture {
    pub fn immutable(gpu: GpuTexture) -> Self {
        Self {
            gpu,
            format: DXGI_FORMAT_B8G8R8A8_UNORM,
            is_copy_target: false,
        }
    }

    pub fn updatable(gpu: GpuTexture) -> Self {
        Self {
            gpu,
            format: DXGI_FORMAT_B8G8R8A8_UNORM,
            is_copy_target: true,
        }
    }
}

/// Outcome of a single desktop duplication acquisition attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AcquireOutcome {
    /// A new desktop frame was copied into `desktop_backdrop`.
    Updated,
    /// No new desktop present arrived within the timeout; existing backdrop remains valid.
    Timeout,
    /// Desktop duplication is unavailable (e.g., `E_ACCESSDENIED` or transient failure).
    Unavailable,
}

/// Lazily initialized DXGI Desktop Duplication manager with safe COM lifetime handling.
pub struct DesktopDuplicator {
    duplication: Option<IDXGIOutputDuplication>,
    error_logged: bool,
}

impl Default for DesktopDuplicator {
    fn default() -> Self {
        Self::new()
    }
}

impl DesktopDuplicator {
    pub fn new() -> Self {
        Self {
            duplication: None,
            error_logged: false,
        }
    }

    fn ensure_duplication(&mut self, gpu: &GpuContext) -> bool {
        if self.duplication.is_some() {
            return true;
        }
        match unsafe { gpu.output.DuplicateOutput(&gpu.device) } {
            Ok(dup) => {
                self.duplication = Some(dup);
                self.error_logged = false;
                true
            }
            Err(err) => {
                if !self.error_logged {
                    eprintln!(
                        "[flowstage::capture] IDXGIOutput1::DuplicateOutput failed ({:?}); degrading gracefully",
                        err
                    );
                    self.error_logged = true;
                }
                false
            }
        }
    }

    /// Acquire the next desktop frame and copy it into `backdrop` via GPU `CopyResource`,
    /// waiting up to `timeout_ms` milliseconds.
    ///
    /// Never holds a local clone of `IDXGIOutputDuplication` across recreation: on
    /// `DXGI_ERROR_ACCESS_LOST`, the old `Option<IDXGIOutputDuplication>` is dropped cleanly
    /// before calling `DuplicateOutput` again.
    pub fn acquire_into_with_timeout(
        &mut self,
        gpu: &GpuContext,
        backdrop: &mut Option<CachedTexture>,
        timeout_ms: u32,
    ) -> AcquireOutcome {
        for attempt in 0..2 {
            if !self.ensure_duplication(gpu) {
                return AcquireOutcome::Unavailable;
            }

            let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut desktop_resource: Option<IDXGIResource> = None;

            let acquire_res = {
                let Some(dup) = self.duplication.as_ref() else {
                    return AcquireOutcome::Unavailable;
                };
                unsafe {
                    dup.AcquireNextFrame(timeout_ms, &mut frame_info, &mut desktop_resource)
                }
            };

            match acquire_res {
                Ok(()) => {
                    let has_image =
                        frame_info.LastPresentTime != 0 || frame_info.AccumulatedFrames > 0;

                    let copied = if !has_image && backdrop.is_some() {
                        // Pointer/metadata-only update; keep existing desktop backdrop.
                        drop(desktop_resource);
                        if let Some(dup) = self.duplication.as_ref() {
                            unsafe {
                                let _ = dup.ReleaseFrame();
                            }
                        }
                        return AcquireOutcome::Timeout;
                    } else if !has_image && backdrop.is_none() && attempt == 0 {
                        // Initial call before any DWM present; release and give one more acquire attempt.
                        drop(desktop_resource);
                        if let Some(dup) = self.duplication.as_ref() {
                            unsafe {
                                let _ = dup.ReleaseFrame();
                            }
                        }
                        continue;
                    } else {
                        let copy_ok = if let Some(res) = desktop_resource.take() {
                            copy_acquired_resource(gpu, &res, backdrop)
                        } else {
                            false
                        };
                        if let Some(dup) = self.duplication.as_ref() {
                            unsafe {
                                let _ = dup.ReleaseFrame();
                            }
                        }
                        copy_ok
                    };

                    return if copied {
                        AcquireOutcome::Updated
                    } else {
                        AcquireOutcome::Unavailable
                    };
                }
                Err(err) if err.code() == DXGI_ERROR_WAIT_TIMEOUT => {
                    return AcquireOutcome::Timeout;
                }
                Err(err)
                    if err.code() == DXGI_ERROR_ACCESS_LOST
                        || err.code() == DXGI_ERROR_INVALID_CALL =>
                {
                    // Drop the old duplication instance before recreating on the next iteration.
                    self.duplication = None;
                    continue;
                }
                Err(err) => {
                    if !self.error_logged {
                        eprintln!(
                            "[flowstage::capture] AcquireNextFrame failed ({:?}); degrading gracefully",
                            err
                        );
                        self.error_logged = true;
                    }
                    self.duplication = None;
                    return AcquireOutcome::Unavailable;
                }
            }
        }

        AcquireOutcome::Unavailable
    }

    /// Acquire the next desktop frame using `DXGI_COLD_ACQUIRE_TIMEOUT_MS` (4 ms) when recreating
    /// an idle-released duplication, or `DXGI_ACQUIRE_TIMEOUT_MS` (16 ms) when already warm.
    pub fn acquire_into(
        &mut self,
        gpu: &GpuContext,
        backdrop: &mut Option<CachedTexture>,
    ) -> AcquireOutcome {
        let timeout_ms = if self.duplication.is_none() {
            DXGI_COLD_ACQUIRE_TIMEOUT_MS
        } else {
            DXGI_ACQUIRE_TIMEOUT_MS
        };
        self.acquire_into_with_timeout(gpu, backdrop, timeout_ms)
    }

    /// Non-blocking desktop frame acquisition (`timeout_ms = 0`) so live 60 FPS DXGI updates
    /// never stall the 180Hz render loop.
    pub fn acquire_into_nonblocking(
        &mut self,
        gpu: &GpuContext,
        backdrop: &mut Option<CachedTexture>,
    ) -> AcquireOutcome {
        self.acquire_into_with_timeout(gpu, backdrop, 0)
    }

    /// Release the active `IDXGIOutputDuplication` instance while idle so WDDM frees its
    /// internal desktop frame ring buffers; `ensure_duplication` recreates it lazily on demand.
    pub fn release_idle(&mut self) {
        self.duplication = None;
        self.error_logged = false;
    }
}

fn copy_acquired_resource(
    gpu: &GpuContext,
    resource: &IDXGIResource,
    backdrop: &mut Option<CachedTexture>,
) -> bool {
    let Ok(src_tex) = resource.cast::<ID3D11Texture2D>() else {
        return false;
    };

    let mut desc = D3D11_TEXTURE2D_DESC::default();
    unsafe {
        src_tex.GetDesc(&mut desc);
    }
    if desc.Width == 0 || desc.Height == 0 {
        return false;
    }

    let needs_recreate = match backdrop.as_ref() {
        Some(existing) => {
            !existing.is_copy_target
                || existing.gpu.width != desc.Width
                || existing.gpu.height != desc.Height
                || existing.format != desc.Format
        }
        None => true,
    };

    if needs_recreate {
        match create_default_texture(&gpu.device, desc.Width, desc.Height, desc.Format) {
            Ok(tex) => *backdrop = Some(tex),
            Err(_) => return false,
        }
    }

    if let Some(dst) = backdrop.as_ref() {
        unsafe {
            gpu.context.CopyResource(&dst.gpu.texture, &src_tex);
        }
        true
    } else {
        false
    }
}

/// Allocate a `D3D11_USAGE_DEFAULT` shader-resource texture usable with `CopyResource` / `CopySubresourceRegion`.
/// When `mip_levels > 1`, also enables `BIND_RENDER_TARGET` and `GENERATE_MIPS` so
/// hardware `GenerateMips` can populate downsampled thumbnail mip levels after a GPU copy.
pub fn create_default_texture_with_mips(
    device: &ID3D11Device,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
    mip_levels: u32,
) -> windows::core::Result<CachedTexture> {
    let mip_levels = mip_levels.max(1);
    let mut bind_flags = D3D11_BIND_SHADER_RESOURCE.0 as u32;
    let mut misc_flags = 0u32;
    if mip_levels > 1 {
        bind_flags |= D3D11_BIND_RENDER_TARGET.0 as u32;
        misc_flags |= D3D11_RESOURCE_MISC_GENERATE_MIPS.0 as u32;
    }
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: mip_levels,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: bind_flags,
        CPUAccessFlags: 0,
        MiscFlags: misc_flags,
    };

    unsafe {
        let mut texture: Option<ID3D11Texture2D> = None;
        device.CreateTexture2D(&desc, None, Some(&mut texture))?;
        let texture = texture.ok_or_else(windows::core::Error::from_win32)?;

        let mut srv: Option<ID3D11ShaderResourceView> = None;
        device.CreateShaderResourceView(&texture, None, Some(&mut srv))?;
        let srv = srv.ok_or_else(windows::core::Error::from_win32)?;

        Ok(CachedTexture {
            gpu: GpuTexture {
                texture,
                srv,
                width,
                height,
                has_alpha_mask: false,
            },
            format,
            is_copy_target: true,
        })
    }
}

/// Allocate a `D3D11_USAGE_DEFAULT` shader-resource texture usable with `CopyResource` / `CopySubresourceRegion`.
pub fn create_default_texture(
    device: &ID3D11Device,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
) -> windows::core::Result<CachedTexture> {
    create_default_texture_with_mips(device, width, height, format, 1)
}

/// Crop a desktop-clamped screen rectangle from `backdrop` into a per-HWND `GpuTexture` using `CopySubresourceRegion`.
pub fn crop_window_from_backdrop(
    gpu: &GpuContext,
    backdrop: &CachedTexture,
    clamped_rect: RectPx,
    slot: &mut Option<CachedTexture>,
) -> bool {
    let monitor_rect = gpu.monitor.rect;
    let src_left = (clamped_rect.left - monitor_rect.left).max(0) as u32;
    let src_top = (clamped_rect.top - monitor_rect.top).max(0) as u32;
    let src_right = ((clamped_rect.right - monitor_rect.left).max(0) as u32).min(backdrop.gpu.width);
    let src_bottom =
        ((clamped_rect.bottom - monitor_rect.top).max(0) as u32).min(backdrop.gpu.height);

    if src_right <= src_left || src_bottom <= src_top {
        return false;
    }

    let crop_w = src_right - src_left;
    let crop_h = src_bottom - src_top;
    let want_mips = GpuContext::mip_levels_for_size(crop_w, crop_h);

    let needs_recreate = match slot.as_ref() {
        Some(existing) => {
            !existing.is_copy_target
                || existing.gpu.width != crop_w
                || existing.gpu.height != crop_h
                || existing.format != backdrop.format
        }
        None => true,
    };

    if needs_recreate {
        match create_default_texture_with_mips(&gpu.device, crop_w, crop_h, backdrop.format, want_mips) {
            Ok(tex) => *slot = Some(tex),
            Err(_) => return false,
        }
    }

    let Some(dst) = slot.as_mut() else {
        return false;
    };
    dst.gpu.has_alpha_mask = false;

    let src_box = D3D11_BOX {
        left: src_left,
        top: src_top,
        front: 0,
        right: src_right,
        bottom: src_bottom,
        back: 1,
    };

    unsafe {
        gpu.context.CopySubresourceRegion(
            &dst.gpu.texture,
            0,
            0,
            0,
            0,
            &backdrop.gpu.texture,
            0,
            Some(&src_box),
        );
        if want_mips > 1 {
            gpu.context.GenerateMips(&dst.gpu.srv);
        }
    }

    true
}

/// Return `true` if `rect` overlaps any valid higher-Z rectangle in `occluders`.
///
/// Touching edges (zero-area intersection) are not considered occluded.
#[inline]
pub fn is_rect_occluded(rect: RectPx, occluders: &[RectPx]) -> bool {
    if !rect.is_valid() {
        return false;
    }
    occluders.iter().any(|occ| {
        occ.is_valid()
            && rect.left < occ.right
            && rect.right > occ.left
            && rect.top < occ.bottom
            && rect.bottom > occ.top
    })
}

/// Return `true` if `rect` is 100% covered by the union of valid higher-Z rectangles in `occluders`.
///
/// Invalid/empty rectangles are treated as completely covered (nothing visible).
/// Uses exact multi-rectangle subtraction with a conservative fragment cap so partially-visible
/// windows (e.g. a maximized window behind a smaller centered foreground window) return `false`.
pub fn is_rect_completely_covered(rect: RectPx, occluders: &[RectPx]) -> bool {
    if !rect.is_valid() {
        return true;
    }
    if occluders.is_empty() {
        return false;
    }

    // Fast path: any single valid occluder completely contains `rect`.
    if occluders.iter().any(|occ| {
        occ.is_valid()
            && occ.left <= rect.left
            && occ.top <= rect.top
            && occ.right >= rect.right
            && occ.bottom >= rect.bottom
    }) {
        return true;
    }

    // Exact multi-rectangle subtraction.
    let mut remaining = vec![rect];
    let mut next = Vec::new();

    for occ in occluders {
        if !occ.is_valid() {
            continue;
        }
        next.clear();
        for r in remaining.drain(..) {
            let ix0 = r.left.max(occ.left);
            let iy0 = r.top.max(occ.top);
            let ix1 = r.right.min(occ.right);
            let iy1 = r.bottom.min(occ.bottom);

            if ix0 >= ix1 || iy0 >= iy1 {
                next.push(r);
                continue;
            }

            // Top strip
            if iy0 > r.top {
                next.push(RectPx::new(r.left, r.top, r.right, iy0));
            }
            // Bottom strip
            if iy1 < r.bottom {
                next.push(RectPx::new(r.left, iy1, r.right, r.bottom));
            }
            // Left middle strip
            if ix0 > r.left {
                next.push(RectPx::new(r.left, iy0, ix0, iy1));
            }
            // Right middle strip
            if ix1 < r.right {
                next.push(RectPx::new(ix1, iy0, r.right, iy1));
            }
        }
        std::mem::swap(&mut remaining, &mut next);
        if remaining.is_empty() {
            return true;
        }
        // Conservative cap: treat excessive fragmentation as partially visible rather than risking blowup.
        if remaining.len() > 64 {
            return false;
        }
    }

    remaining.is_empty()
}

/// Return `true` if both rectangles are valid and all four edges match within `tol` pixels.
#[inline]
pub(crate) fn rects_match_within_tolerance(a: RectPx, b: RectPx, tol: i32) -> bool {
    a.is_valid()
        && b.is_valid()
        && (a.left - b.left).abs() <= tol
        && (a.top - b.top).abs() <= tol
        && (a.right - b.right).abs() <= tol
        && (a.bottom - b.bottom).abs() <= tol
}

unsafe fn is_hwnd_cloaked(hwnd: HWND) -> bool {
    let mut cloaked: u32 = 0;
    let hr = DwmGetWindowAttribute(
        hwnd,
        DWMWA_CLOAKED,
        &mut cloaked as *mut u32 as *mut _,
        size_of::<u32>() as u32,
    );
    hr.is_ok() && cloaked != 0
}

unsafe fn query_live_window_rect(hwnd: HWND) -> Option<RectPx> {
    let mut ext_rect = RECT::default();
    if DwmGetWindowAttribute(
        hwnd,
        DWMWA_EXTENDED_FRAME_BOUNDS,
        &mut ext_rect as *mut RECT as *mut _,
        size_of::<RECT>() as u32,
    )
    .is_ok()
    {
        return Some(RectPx::from_win32(ext_rect));
    }
    let mut win_rect = RECT::default();
    if GetWindowRect(hwnd, &mut win_rect).is_ok() {
        return Some(RectPx::from_win32(win_rect));
    }
    None
}

unsafe fn get_window_class_name(hwnd: HWND) -> String {
    let mut buf = [0u16; 128];
    let len = GetClassNameW(hwnd, &mut buf);
    if len <= 0 {
        return String::new();
    }
    let len = (len as usize).min(buf.len());
    String::from_utf16_lossy(&buf[..len])
}

/// Returns `true` for click-through layered/DirectComposition overlays, non-activating
/// DirectComposition tool/HUD overlays, or known Windows shell/overlay window classes that
/// should not trigger false occlusion rejections.
pub(crate) fn is_non_occluding_overlay_style(ex_style: u32, class_name: &str) -> bool {
    // a) Click-through layered or DirectComposition overlays (covers Windhawk, NVIDIA/GameBar,
    //    PowerToys, IME, screenshot helpers, and UpdateLayeredWindow overlays where
    //    GetLayeredWindowAttributes fails).
    if (ex_style & WS_EX_TRANSPARENT.0) != 0
        && ((ex_style & WS_EX_LAYERED.0) != 0 || (ex_style & WS_EX_NOREDIRECTIONBITMAP.0) != 0)
    {
        return true;
    }

    // b) Non-activating DirectComposition tool/HUD overlays.
    if (ex_style & WS_EX_NOREDIRECTIONBITMAP.0) != 0
        && (ex_style & WS_EX_NOACTIVATE.0) != 0
        && (ex_style & WS_EX_TOOLWINDOW.0) != 0
    {
        return true;
    }

    // c) Known system shell / overlay window classes.
    const NON_OCCLUDING_CLASSES: &[&str] = &[
        "Shell_TrayWnd",
        "Shell_SecondaryTrayWnd",
        "Windows.UI.Core.CoreWindow",
        "EdgeUiInputTopWndClass",
        "ApplicationManager_DesktopShellWindow",
        "Progman",
        "WorkerW",
        "TaskListThumbnailWnd",
        "ForegroundStaging",
        "FlowStageOverlayClass",
        "WinFlowOverlayClass",
    ];
    NON_OCCLUDING_CLASSES
        .iter()
        .any(|c| class_name.eq_ignore_ascii_case(c))
}

/// Returns `true` when `a` and `b` are both valid and overlap by strictly more than
/// `min_overlap_px` in both width and height.
pub(crate) fn rect_overlap_exceeds_sliver(a: RectPx, b: RectPx, min_overlap_px: i32) -> bool {
    if !a.is_valid() || !b.is_valid() {
        return false;
    }
    let overlap_w = a.right.min(b.right) - a.left.max(b.left);
    let overlap_h = a.bottom.min(b.bottom) - a.top.max(b.top);
    overlap_w > min_overlap_px && overlap_h > min_overlap_px
}

/// Verify in real time against Win32's live Z-order that `hwnd_key` is visible, uncloaked,
/// positioned within 2 px of `expected_rect` (optionally clamped to `monitor_rect` to handle
/// maximized windows whose extended frame bounds slightly overhang the monitor), and has no
/// visible opaque higher-Z window overlapping `expected_rect` by more than a 2 px sliver.
pub fn is_hwnd_physically_unoccluded_on_monitor(
    hwnd_key: HwndKey,
    expected_rect: RectPx,
    monitor_rect: Option<RectPx>,
    own_overlay_hwnd: Option<HwndKey>,
) -> bool {
    if !hwnd_key.is_valid() || !expected_rect.is_valid() {
        return false;
    }

    let hwnd = hwnd_key.to_hwnd();
    unsafe {
        if !IsWindow(hwnd).as_bool()
            || !IsWindowVisible(hwnd).as_bool()
            || IsIconic(hwnd).as_bool()
            || is_hwnd_cloaked(hwnd)
        {
            return false;
        }

        let Some(live_rect) = query_live_window_rect(hwnd) else {
            return false;
        };
        let effective_live_rect = match monitor_rect {
            Some(mon) => {
                let Some(clamped) = live_rect.clamp_to(mon) else {
                    return false;
                };
                clamped
            }
            None => live_rect,
        };
        if !rects_match_within_tolerance(effective_live_rect, expected_rect, 2) {
            return false;
        }

        let mut cur = hwnd;
        let mut reached_top = false;
        for _ in 0..512 {
            let Ok(prev) = GetWindow(cur, GW_HWNDPREV) else {
                reached_top = true;
                break;
            };
            if prev.0.is_null() {
                reached_top = true;
                break;
            }
            cur = prev;

            if Some(HwndKey::from_hwnd(prev)) == own_overlay_hwnd {
                continue;
            }
            if !IsWindowVisible(prev).as_bool()
                || IsIconic(prev).as_bool()
                || is_hwnd_cloaked(prev)
            {
                continue;
            }

            let ex_style = GetWindowLongPtrW(prev, GWL_EXSTYLE) as u32;
            let class_name = get_window_class_name(prev);
            if is_non_occluding_overlay_style(ex_style, &class_name) {
                continue;
            }

            if (ex_style & WS_EX_LAYERED.0) != 0 {
                let mut alpha: u8 = 255;
                let mut flags = LAYERED_WINDOW_ATTRIBUTES_FLAGS::default();
                if GetLayeredWindowAttributes(prev, None, Some(&mut alpha), Some(&mut flags))
                    .is_ok()
                    && (flags.0 & LWA_ALPHA.0) != 0
                    && alpha == 0
                {
                    continue;
                }
            }

            let Some(prev_rect) = query_live_window_rect(prev) else {
                continue;
            };
            if prev_rect.width() <= 1 || prev_rect.height() <= 1 {
                continue;
            }

            if rect_overlap_exceeds_sliver(expected_rect, prev_rect, 2) {
                return false;
            }
        }

        reached_top
    }
}

/// Verify in real time against Win32's live Z-order that `hwnd_key` is visible, uncloaked,
/// positioned within 2 px of `expected_rect`, and has no visible higher-Z window intersecting
/// `expected_rect` (skipping FlowStage's own capture-excluded overlay window).
pub fn is_hwnd_physically_unoccluded(
    hwnd_key: HwndKey,
    expected_rect: RectPx,
    own_overlay_hwnd: Option<HwndKey>,
) -> bool {
    is_hwnd_physically_unoccluded_on_monitor(hwnd_key, expected_rect, None, own_overlay_hwnd)
}

/// Compute the valid `(x, y, width, height)` crop box inside `win_rect` corresponding to `ext_rect`.
///
/// Clamps to `[0..win_w, 0..win_h]` so Windows 11's ~7px invisible resize border is cleanly trimmed off.
/// Falls back to the full `(0, 0, win_w, win_h)` if `ext_rect` does not intersect `win_rect`.
pub fn compute_extended_crop(win_rect: RectPx, ext_rect: RectPx) -> (u32, u32, u32, u32) {
    let win_w = win_rect.width().max(0);
    let win_h = win_rect.height().max(0);
    if win_w == 0 || win_h == 0 {
        return (0, 0, 0, 0);
    }

    let left = (ext_rect.left - win_rect.left).clamp(0, win_w);
    let top = (ext_rect.top - win_rect.top).clamp(0, win_h);
    let right = (ext_rect.right - win_rect.left).clamp(0, win_w);
    let bottom = (ext_rect.bottom - win_rect.top).clamp(0, win_h);

    if right > left && bottom > top {
        (
            left as u32,
            top as u32,
            (right - left) as u32,
            (bottom - top) as u32,
        )
    } else {
        (0, 0, win_w as u32, win_h as u32)
    }
}

/// Inspect the alpha channel inside `[crop_x..crop_x+crop_w, crop_y..crop_y+crop_h]` of a BGRA8 buffer.
///
/// Returns `true` ONLY when at least one of the 4 corner 4x4 regions has transparent pixels (`alpha == 0`)
/// AND the center/interior has opaque pixels (`alpha >= 200`).
fn has_meaningful_transparency_in_rect(
    buf: &[u8],
    buf_w: u32,
    buf_h: u32,
    crop_x: u32,
    crop_y: u32,
    crop_w: u32,
    crop_h: u32,
) -> bool {
    let expected_len = (buf_w as usize)
        .saturating_mul(buf_h as usize)
        .saturating_mul(4);
    if buf_w == 0
        || buf_h == 0
        || crop_w == 0
        || crop_h == 0
        || crop_x >= buf_w
        || crop_y >= buf_h
        || buf.len() < expected_len
    {
        return false;
    }

    let w = crop_w.min(buf_w - crop_x);
    let h = crop_h.min(buf_h - crop_y);
    if w == 0 || h == 0 {
        return false;
    }

    let stride = (buf_w as usize) * 4;
    let alpha_at = |lx: u32, ly: u32| -> u8 {
        let idx = ((crop_y + ly) as usize) * stride + ((crop_x + lx) as usize) * 4 + 3;
        buf[idx]
    };

    let cw = w.min(4);
    let ch = h.min(4);
    let corners = [
        (0..cw, 0..ch),
        (w.saturating_sub(4)..w, 0..ch),
        (0..cw, h.saturating_sub(4)..h),
        (w.saturating_sub(4)..w, h.saturating_sub(4)..h),
    ];

    let mut any_corner_transparent = false;
    'corners: for (xr, yr) in corners {
        for ly in yr {
            for lx in xr.clone() {
                if alpha_at(lx, ly) == 0 {
                    any_corner_transparent = true;
                    break 'corners;
                }
            }
        }
    }

    if !any_corner_transparent {
        return false;
    }

    let ix0 = w / 4;
    let ix1 = (w * 3 / 4).max(ix0 + 1).min(w);
    let iy0 = h / 4;
    let iy1 = (h * 3 / 4).max(iy0 + 1).min(h);
    let step_x = ((ix1 - ix0) / 32).max(1);
    let step_y = ((iy1 - iy0) / 32).max(1);

    let mut ly = iy0;
    while ly < iy1 {
        let mut lx = ix0;
        while lx < ix1 {
            if alpha_at(lx, ly) >= 200 {
                return true;
            }
            lx += step_x;
        }
        ly += step_y;
    }

    alpha_at(w / 2, h / 2) >= 200
}

/// Return `true` ONLY when at least one of the 4 corner 4x4 regions has transparent pixels (`alpha == 0`)
/// AND the center/interior has opaque pixels (`alpha >= 200`).
pub fn has_meaningful_transparency(buf: &[u8], w: u32, h: u32) -> bool {
    has_meaningful_transparency_in_rect(buf, w, h, 0, 0, w, h)
}

fn try_copy_opaque_pixel(buf: &mut [u8], dst_idx: usize, src_idx: usize) -> bool {
    if buf[src_idx + 3] >= 200 {
        buf[dst_idx] = buf[src_idx];
        buf[dst_idx + 1] = buf[src_idx + 1];
        buf[dst_idx + 2] = buf[src_idx + 2];
        buf[dst_idx + 3] = 255;
        true
    } else {
        false
    }
}

/// Fill transparent and semi-transparent perimeter/corner pixels (`alpha < 200`) along the
/// outer 3px straight edges and the four 24x24 rounded corners of
/// `[crop_x..crop_x+crop_w, crop_y..crop_y+crop_h]` with the nearest inward opaque pixel's
/// `(B, G, R)` and `alpha = 255`, then sanitize any residual 1-2px dark hairline artifacts
/// along the 4 straight edges for both opaque and pure-GDI (`alpha == 0`) bitmaps while
/// leaving uniformly dark windows and intentional dark titlebars untouched.
pub(crate) fn bleed_transparent_border_bgra(
    buf: &mut [u8],
    buf_w: u32,
    buf_h: u32,
    crop_x: u32,
    crop_y: u32,
    crop_w: u32,
    crop_h: u32,
) {
    let expected_len = (buf_w as usize)
        .saturating_mul(buf_h as usize)
        .saturating_mul(4);
    if buf_w == 0
        || buf_h == 0
        || crop_w == 0
        || crop_h == 0
        || crop_x >= buf_w
        || crop_y >= buf_h
        || buf.len() < expected_len
    {
        return;
    }

    let eff_w = crop_w.min(buf_w - crop_x);
    let eff_h = crop_h.min(buf_h - crop_y);
    if eff_w == 0 || eff_h == 0 {
        return;
    }

    let stride = (buf_w as usize) * 4;
    let pixel_idx = |lx: u32, ly: u32| -> usize {
        ((crop_y + ly) as usize) * stride + ((crop_x + lx) as usize) * 4
    };

    // Step 1: Guard against pure-GDI bitmaps whose alpha channel is 0 everywhere.
    let ix0 = eff_w / 4;
    let ix1 = (eff_w * 3 / 4).max(ix0 + 1).min(eff_w);
    let iy0 = eff_h / 4;
    let iy1 = (eff_h * 3 / 4).max(iy0 + 1).min(eff_h);
    let span_x = (ix1 - ix0).max(1);
    let span_y = (iy1 - iy0).max(1);
    let mut has_opaque_interior = false;
    'interior: for gy in 0..5u32 {
        let ly = (iy0 + (gy * span_y) / 5).min(eff_h - 1);
        for gx in 0..5u32 {
            let lx = (ix0 + (gx * span_x) / 5).min(eff_w - 1);
            if buf[pixel_idx(lx, ly) + 3] >= 200 {
                has_opaque_interior = true;
                break 'interior;
            }
        }
    }
    // Step 1B: Even for pure-GDI bitmaps (`alpha == 0` everywhere), clean unpainted 1-2px
    // `(0,0,0)` black straight-edge borders before returning, while keeping uniformly dark
    // GDI windows untouched.
    if !has_opaque_interior {
        sanitize_dark_hairline_edges_bgra(buf, buf_w, crop_x, crop_y, eff_w, eff_h);
        return;
    }

    // Step 2: Straight-edge outer 3px perimeter bleed (top, bottom, left, right strips).
    let edge_band = 3u32.min(eff_w / 4).min(eff_h / 4);
    let max_probe = 10u32;
    if edge_band > 0 {
        // Top strip: scan downward for the first opaque pixel.
        for ly in 0..edge_band {
            for lx in 0..eff_w {
                let dst_idx = pixel_idx(lx, ly);
                if buf[dst_idx + 3] >= 200 {
                    continue;
                }
                let scan_end = (ly + 1 + max_probe).min(eff_h);
                for ny in (ly + 1)..scan_end {
                    if try_copy_opaque_pixel(buf, dst_idx, pixel_idx(lx, ny)) {
                        break;
                    }
                }
            }
        }

        // Bottom strip: scan upward for the first opaque pixel.
        for ly in (eff_h - edge_band..eff_h).rev() {
            for lx in 0..eff_w {
                let dst_idx = pixel_idx(lx, ly);
                if buf[dst_idx + 3] >= 200 {
                    continue;
                }
                let scan_min = ly.saturating_sub(max_probe);
                for ny in (scan_min..ly).rev() {
                    if try_copy_opaque_pixel(buf, dst_idx, pixel_idx(lx, ny)) {
                        break;
                    }
                }
            }
        }

        // Left strip: scan rightward for the first opaque pixel.
        for ly in 0..eff_h {
            for lx in 0..edge_band {
                let dst_idx = pixel_idx(lx, ly);
                if buf[dst_idx + 3] >= 200 {
                    continue;
                }
                let scan_end = (lx + 1 + max_probe).min(eff_w);
                for nx in (lx + 1)..scan_end {
                    if try_copy_opaque_pixel(buf, dst_idx, pixel_idx(nx, ly)) {
                        break;
                    }
                }
            }
        }

        // Right strip: scan leftward for the first opaque pixel.
        for ly in 0..eff_h {
            for lx in (eff_w - edge_band..eff_w).rev() {
                let dst_idx = pixel_idx(lx, ly);
                if buf[dst_idx + 3] >= 200 {
                    continue;
                }
                let scan_min = lx.saturating_sub(max_probe);
                for nx in (scan_min..lx).rev() {
                    if try_copy_opaque_pixel(buf, dst_idx, pixel_idx(nx, ly)) {
                        break;
                    }
                }
            }
        }
    }

    // Step 3: Four 24x24 rounded corners (scan horizontally inward first, then vertically inward).
    let cw = (eff_w / 2).min(24);
    let ch = (eff_h / 2).min(24);
    if cw == 0 || ch == 0 {
        return;
    }

    for (left_side, top_side) in [(true, true), (false, true), (true, false), (false, false)] {
        let x_start = if left_side { 0 } else { eff_w - cw };
        let x_end = if left_side { cw } else { eff_w };
        let y_start = if top_side { 0 } else { eff_h - ch };
        let y_end = if top_side { ch } else { eff_h };

        // Process rows inner-to-outer so vertical fallback on an all-transparent outer row
        // can sample a row that was already filled horizontally.
        for step_y in 0..ch {
            let ly = if top_side {
                y_end - 1 - step_y
            } else {
                y_start + step_y
            };

            // Process columns outer-to-inner so horizontal scans only read unmutated pixels.
            for step_x in 0..cw {
                let lx = if left_side {
                    x_start + step_x
                } else {
                    x_end - 1 - step_x
                };

                let dst_idx = pixel_idx(lx, ly);
                if buf[dst_idx + 3] >= 200 {
                    continue;
                }

                let mut bled = false;

                // 1. Scan horizontally inward on this corner row.
                if left_side {
                    let scan_end = (cw + 1).min(eff_w);
                    for sx in (lx + 1)..scan_end {
                        if try_copy_opaque_pixel(buf, dst_idx, pixel_idx(sx, ly)) {
                            bled = true;
                            break;
                        }
                    }
                } else {
                    let scan_min = x_start.saturating_sub(1);
                    for sx in (scan_min..lx).rev() {
                        if try_copy_opaque_pixel(buf, dst_idx, pixel_idx(sx, ly)) {
                            bled = true;
                            break;
                        }
                    }
                }

                // 2. If the corner row has no opaque pixel inward, scan vertically inward.
                if !bled {
                    if top_side {
                        let scan_end = (ch + 1).min(eff_h);
                        for sy in (ly + 1)..scan_end {
                            if try_copy_opaque_pixel(buf, dst_idx, pixel_idx(lx, sy)) {
                                break;
                            }
                        }
                    } else {
                        let scan_min = y_start.saturating_sub(1);
                        for sy in (scan_min..ly).rev() {
                            if try_copy_opaque_pixel(buf, dst_idx, pixel_idx(lx, sy)) {
                                break;
                            }
                        }
                    }
                }
            }
        }
    }

    // Step 4: Sanitize residual 1-2px dark hairline artifacts on all 4 straight edges.
    sanitize_dark_hairline_edges_bgra(buf, buf_w, crop_x, crop_y, eff_w, eff_h);
}

#[inline]
fn luma_bgra(buf: &[u8], idx: usize) -> u32 {
    (29 * (buf[idx] as u32) + 150 * (buf[idx + 1] as u32) + 77 * (buf[idx + 2] as u32)) >> 8
}

#[derive(Clone, Copy)]
enum EdgeSide {
    Top,
    Bottom,
    Left,
    Right,
}

impl EdgeSide {
    #[inline]
    fn along_len(self, eff_w: u32, eff_h: u32) -> u32 {
        match self {
            EdgeSide::Top | EdgeSide::Bottom => eff_w,
            EdgeSide::Left | EdgeSide::Right => eff_h,
        }
    }

    #[inline]
    fn coord(self, along: u32, depth: u32, eff_w: u32, eff_h: u32) -> (u32, u32) {
        match self {
            EdgeSide::Top => (along, depth),
            EdgeSide::Bottom => (along, eff_h - 1 - depth),
            EdgeSide::Left => (depth, along),
            EdgeSide::Right => (eff_w - 1 - depth, along),
        }
    }
}

/// Detect and replace 1-2px dark hairline borders along each straight edge of
/// `[crop_x..crop_x+eff_w, crop_y..crop_y+eff_h]` while leaving dark-mode windows
/// and intentional dark titlebars untouched.
fn sanitize_dark_hairline_edges_bgra(
    buf: &mut [u8],
    buf_w: u32,
    crop_x: u32,
    crop_y: u32,
    eff_w: u32,
    eff_h: u32,
) {
    if eff_w < 16 || eff_h < 16 {
        return;
    }

    let stride = (buf_w as usize) * 4;
    let pixel_idx = |lx: u32, ly: u32| -> usize {
        ((crop_y + ly) as usize) * stride + ((crop_x + lx) as usize) * 4
    };

    for side in [
        EdgeSide::Top,
        EdgeSide::Bottom,
        EdgeSide::Left,
        EdgeSide::Right,
    ] {
        let along_len = side.along_len(eff_w, eff_h);
        let start = along_len / 10;
        let end = along_len - along_len / 10;
        let span = end.saturating_sub(start);
        if span == 0 {
            continue;
        }
        let sample_count = span.min(64);

        // Verify reference lines 3px and 4px inward are consistent along this edge.
        let mut consistent = 0u32;
        for s in 0..sample_count {
            let along = start + (s * span) / sample_count;
            let (x1, y1) = side.coord(along, 3, eff_w, eff_h);
            let (x2, y2) = side.coord(along, 4, eff_w, eff_h);
            let l1 = luma_bgra(buf, pixel_idx(x1, y1));
            let l2 = luma_bgra(buf, pixel_idx(x2, y2));
            if l1.abs_diff(l2) <= 24 {
                consistent += 1;
            }
        }
        if consistent * 100 < sample_count * 65 {
            continue;
        }

        let line_triggers = |depth: u32| -> bool {
            let mut triggered = 0u32;
            for s in 0..sample_count {
                let along = start + (s * span) / sample_count;
                let (xk, yk) = side.coord(along, depth, eff_w, eff_h);
                let (xr, yr) = side.coord(along, 3, eff_w, eff_h);
                let lk = luma_bgra(buf, pixel_idx(xk, yk));
                let lr = luma_bgra(buf, pixel_idx(xr, yr));
                if (lr >= lk + 24 && lk < 160) || (lk <= 8 && lr >= 24) {
                    triggered += 1;
                }
            }
            triggered * 100 >= sample_count * 60
        };

        if !line_triggers(0) {
            continue;
        }
        let k1_triggers = line_triggers(1);
        let clean_depth = if k1_triggers { 3 } else { 2 };
        let max_k = if k1_triggers { 2 } else { 1 };

        for depth in 0..max_k {
            for along in 0..along_len {
                let (xk, yk) = side.coord(along, depth, eff_w, eff_h);
                let (xr, yr) = side.coord(along, 3, eff_w, eff_h);
                let (xc, yc) = side.coord(along, clean_depth, eff_w, eff_h);
                let dst_idx = pixel_idx(xk, yk);
                let ref_idx = pixel_idx(xr, yr);
                let lk = luma_bgra(buf, dst_idx);
                let lr = luma_bgra(buf, ref_idx);
                if lr >= lk + 16 {
                    let clean_idx = pixel_idx(xc, yc);
                    buf[dst_idx] = buf[clean_idx];
                    buf[dst_idx + 1] = buf[clean_idx + 1];
                    buf[dst_idx + 2] = buf[clean_idx + 2];
                }
            }
        }
    }
}

/// Crop and box-downsample tightly packed BGRA8 pixels so `max(width, height) <= max_dim`
/// while preserving aspect ratio.
///
/// When `preserve_alpha` is `true`, averages and preserves source alpha (`has_alpha_mask = true`);
/// otherwise forces alpha to `255` on all output pixels (`has_alpha_mask = false`).
#[allow(clippy::too_many_arguments)]
pub fn box_downsample_bgra_cropped(
    src: &[u8],
    src_w: u32,
    src_h: u32,
    crop_x: u32,
    crop_y: u32,
    crop_w: u32,
    crop_h: u32,
    max_dim: u32,
    preserve_alpha: bool,
) -> BgraBitmap {
    let expected_len = (src_w as usize)
        .saturating_mul(src_h as usize)
        .saturating_mul(4);
    if src_w == 0
        || src_h == 0
        || crop_w == 0
        || crop_h == 0
        || max_dim == 0
        || crop_x >= src_w
        || crop_y >= src_h
        || src.len() < expected_len
    {
        return BgraBitmap {
            width: 0,
            height: 0,
            data: Vec::new(),
            has_alpha_mask: false,
        };
    }

    let eff_w = crop_w.min(src_w - crop_x);
    let eff_h = crop_h.min(src_h - crop_y);
    if eff_w == 0 || eff_h == 0 {
        return BgraBitmap {
            width: 0,
            height: 0,
            data: Vec::new(),
            has_alpha_mask: false,
        };
    }

    let src_stride = (src_w as usize) * 4;

    if eff_w <= max_dim && eff_h <= max_dim {
        let dst_stride = (eff_w as usize) * 4;
        let mut data = vec![0u8; dst_stride * (eff_h as usize)];
        let row_src_off = (crop_x as usize) * 4;
        for y in 0..(eff_h as usize) {
            let src_start = ((crop_y as usize) + y) * src_stride + row_src_off;
            let dst_start = y * dst_stride;
            data[dst_start..dst_start + dst_stride]
                .copy_from_slice(&src[src_start..src_start + dst_stride]);
        }
        if !preserve_alpha {
            for px in data.chunks_exact_mut(4) {
                px[3] = 255;
            }
        }
        return BgraBitmap {
            width: eff_w,
            height: eff_h,
            data,
            has_alpha_mask: preserve_alpha,
        };
    }

    let (dst_w, dst_h) = if eff_w >= eff_h {
        let h = ((eff_h as u64 * max_dim as u64 + (eff_w as u64 / 2)) / eff_w as u64).max(1) as u32;
        (max_dim, h.min(max_dim))
    } else {
        let w = ((eff_w as u64 * max_dim as u64 + (eff_h as u64 / 2)) / eff_h as u64).max(1) as u32;
        (w.min(max_dim), max_dim)
    };

    let mut data = vec![0u8; (dst_w as usize) * (dst_h as usize) * 4];
    let dst_stride = (dst_w as usize) * 4;
    let cx = crop_x as usize;
    let cy = crop_y as usize;

    for dy in 0..dst_h {
        let rel_y0 = (dy as u64 * eff_h as u64 / dst_h as u64) as usize;
        let rel_y1 = (((dy as u64 + 1) * eff_h as u64) / dst_h as u64)
            .max(rel_y0 as u64 + 1)
            .min(eff_h as u64) as usize;
        let sy0 = cy + rel_y0;
        let sy1 = cy + rel_y1;

        let dst_row = &mut data[(dy as usize) * dst_stride..((dy as usize) + 1) * dst_stride];

        for dx in 0..dst_w {
            let rel_x0 = (dx as u64 * eff_w as u64 / dst_w as u64) as usize;
            let rel_x1 = (((dx as u64 + 1) * eff_w as u64) / dst_w as u64)
                .max(rel_x0 as u64 + 1)
                .min(eff_w as u64) as usize;
            let sx0 = cx + rel_x0;
            let sx1 = cx + rel_x1;

            let mut sum_b: u32 = 0;
            let mut sum_g: u32 = 0;
            let mut sum_r: u32 = 0;
            let mut sum_a: u32 = 0;
            let mut count: u32 = 0;

            for sy in sy0..sy1 {
                let row_off = sy * src_stride;
                for sx in sx0..sx1 {
                    let idx = row_off + sx * 4;
                    sum_b += src[idx] as u32;
                    sum_g += src[idx + 1] as u32;
                    sum_r += src[idx + 2] as u32;
                    if preserve_alpha {
                        sum_a += src[idx + 3] as u32;
                    }
                    count += 1;
                }
            }

            let out_idx = (dx as usize) * 4;
            dst_row[out_idx] = (sum_b / count) as u8;
            dst_row[out_idx + 1] = (sum_g / count) as u8;
            dst_row[out_idx + 2] = (sum_r / count) as u8;
            dst_row[out_idx + 3] = if preserve_alpha {
                (sum_a / count) as u8
            } else {
                255
            };
        }
    }

    BgraBitmap {
        width: dst_w,
        height: dst_h,
        data,
        has_alpha_mask: preserve_alpha,
    }
}

/// Box-downsample tightly packed BGRA8 pixels so `max(width, height) <= max_dim` while preserving aspect ratio,
/// forcing alpha to `255` on all output pixels.
///
/// If both `src_w` and `src_h` are already `<= max_dim`, copies the buffer and sets alpha to `255`.
pub fn box_downsample_bgra(src: &[u8], src_w: u32, src_h: u32, max_dim: u32) -> BgraBitmap {
    box_downsample_bgra_cropped(src, src_w, src_h, 0, 0, src_w, src_h, max_dim, false)
}

/// Sample a grid of pixels across a BGRA8 buffer and return `true` if all sampled pixels are zeroed.
fn is_buffer_all_zero(buf: &[u8], width: u32, height: u32) -> bool {
    let expected_len = (width as usize)
        .saturating_mul(height as usize)
        .saturating_mul(4);
    if width == 0 || height == 0 || buf.len() < expected_len {
        return true;
    }

    let step_x = (width / 16).max(1);
    let step_y = (height / 16).max(1);
    let stride = (width as usize) * 4;

    let mut y = 0u32;
    while y < height {
        let row_off = (y as usize) * stride;
        let mut x = 0u32;
        while x < width {
            let idx = row_off + (x as usize) * 4;
            if buf[idx] != 0 || buf[idx + 1] != 0 || buf[idx + 2] != 0 || buf[idx + 3] != 0 {
                return false;
            }
            x += step_x;
        }
        y += step_y;
    }

    true
}

/// RAII owner for a screen DC, compatible memory DC, and top-down 32-bit DIBSection.
struct GdiCaptureTarget {
    screen_dc: HDC,
    mem_dc: HDC,
    hbm: HBITMAP,
    old_obj: HGDIOBJ,
    bits_ptr: *mut u8,
    width: u32,
    height: u32,
}

impl GdiCaptureTarget {
    fn new(width: i32, height: i32) -> Option<Self> {
        if width <= 0 || height <= 0 || width > MAX_SAFE_CAPTURE_DIM || height > MAX_SAFE_CAPTURE_DIM
        {
            return None;
        }

        unsafe {
            let screen_dc = GetDC(None);
            if screen_dc.is_invalid() {
                return None;
            }

            let mem_dc = CreateCompatibleDC(screen_dc);
            if mem_dc.is_invalid() {
                ReleaseDC(None, screen_dc);
                return None;
            }

            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: width,
                    biHeight: -height, // top-down DIB
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };

            let mut bits_raw: *mut core::ffi::c_void = std::ptr::null_mut();
            let Ok(hbm) = CreateDIBSection(
                mem_dc,
                &bmi,
                DIB_RGB_COLORS,
                &mut bits_raw,
                None,
                0,
            ) else {
                let _ = DeleteDC(mem_dc);
                ReleaseDC(None, screen_dc);
                return None;
            };

            if hbm.is_invalid() || bits_raw.is_null() {
                if !hbm.is_invalid() {
                    let _ = DeleteObject(HGDIOBJ(hbm.0));
                }
                let _ = DeleteDC(mem_dc);
                ReleaseDC(None, screen_dc);
                return None;
            }

            let old_obj = SelectObject(mem_dc, HGDIOBJ(hbm.0));

            Some(Self {
                screen_dc,
                mem_dc,
                hbm,
                old_obj,
                bits_ptr: bits_raw as *mut u8,
                width: width as u32,
                height: height as u32,
            })
        }
    }

    fn pixels(&self) -> &[u8] {
        let len = (self.width as usize) * (self.height as usize) * 4;
        unsafe { slice::from_raw_parts(self.bits_ptr, len) }
    }

    fn pixels_mut(&mut self) -> &mut [u8] {
        let len = (self.width as usize) * (self.height as usize) * 4;
        unsafe { slice::from_raw_parts_mut(self.bits_ptr, len) }
    }
}

impl Drop for GdiCaptureTarget {
    fn drop(&mut self) {
        unsafe {
            let _ = SelectObject(self.mem_dc, self.old_obj);
            let _ = DeleteObject(HGDIOBJ(self.hbm.0));
            let _ = DeleteDC(self.mem_dc);
            ReleaseDC(None, self.screen_dc);
        }
    }
}

/// Internal helper to capture a non-minimized window via `PrintWindow` on a reusable 32-bit
/// top-down `DIBSection`, box-downsampling to `max_dim`.
fn capture_window_print_window_with_cap(
    hwnd_key: HwndKey,
    max_dim: u32,
    scratch: &mut Option<GdiCaptureTarget>,
) -> Option<CapturedWindowBitmap> {
    if !hwnd_key.is_valid() {
        return None;
    }
    let hwnd = hwnd_key.to_hwnd();

    unsafe {
        if !IsWindow(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            return None;
        }
    }

    let mut rect = RECT::default();
    if unsafe { GetWindowRect(hwnd, &mut rect) }.is_err() {
        return None;
    }

    let win_rect = RectPx::from_win32(rect);
    let width = win_rect.width();
    let height = win_rect.height();
    if width < MIN_WINDOW_DIM || height < MIN_WINDOW_DIM {
        return None;
    }

    let can_reuse = scratch
        .as_ref()
        .is_some_and(|t| t.width == width as u32 && t.height == height as u32);
    if can_reuse {
        if let Some(t) = scratch.as_mut() {
            t.pixels_mut().fill(0);
        }
    } else {
        *scratch = GdiCaptureTarget::new(width, height);
    }
    let target = scratch.as_mut()?;

    let ok_full = unsafe { PrintWindow(hwnd, target.mem_dc, PW_RENDERFULLCONTENT).as_bool() };
    unsafe {
        let _ = GdiFlush();
    }

    let mut empty = is_buffer_all_zero(target.pixels(), target.width, target.height);
    if !ok_full || empty {
        let ok_default = unsafe { PrintWindow(hwnd, target.mem_dc, PW_DEFAULT).as_bool() };
        unsafe {
            let _ = GdiFlush();
        }
        empty = is_buffer_all_zero(target.pixels(), target.width, target.height);
        if !ok_full && !ok_default && empty {
            return None;
        }
    }

    if empty {
        return None;
    }

    let mut ext_rect = RECT::default();
    let (crop_x, crop_y, crop_w, crop_h) = if unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut ext_rect as *mut RECT as *mut _,
            size_of::<RECT>() as u32,
        )
    }
    .is_ok()
    {
        compute_extended_crop(win_rect, RectPx::from_win32(ext_rect))
    } else {
        (0, 0, target.width, target.height)
    };

    let mut preserve_alpha = false;
    unsafe {
        let hrgn = CreateRectRgn(0, 0, 0, 0);
        if !hrgn.is_invalid() {
            let rgn_type = GetWindowRgn(hwnd, hrgn);
            if rgn_type == COMPLEXREGION {
                let had_alpha = has_meaningful_transparency_in_rect(
                    target.pixels(),
                    target.width,
                    target.height,
                    crop_x,
                    crop_y,
                    crop_w,
                    crop_h,
                );
                let target_w = target.width as usize;
                let pixels = target.pixels_mut();
                for ly in 0..crop_h {
                    let y = crop_y + ly;
                    let row_off = (y as usize) * target_w * 4;
                    for lx in 0..crop_w {
                        let x = crop_x + lx;
                        let idx = row_off + (x as usize) * 4;
                        if !PtInRegion(hrgn, x as i32, y as i32).as_bool() {
                            pixels[idx] = 0;
                            pixels[idx + 1] = 0;
                            pixels[idx + 2] = 0;
                            pixels[idx + 3] = 0;
                        } else if !had_alpha {
                            pixels[idx + 3] = 255;
                        }
                    }
                }
                preserve_alpha = true;
            }
            let _ = DeleteObject(HGDIOBJ(hrgn.0));
        }
    }

    if !preserve_alpha {
        let style = unsafe { GetWindowLongPtrW(hwnd, GWL_STYLE) } as u32;
        let ex_style = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) } as u32;
        let is_frameless_layered = (ex_style & WS_EX_LAYERED.0) != 0
            && (style & (WS_CAPTION.0 | WS_THICKFRAME.0)) == 0;
        if is_frameless_layered {
            preserve_alpha = has_meaningful_transparency_in_rect(
                target.pixels(),
                target.width,
                target.height,
                crop_x,
                crop_y,
                crop_w,
                crop_h,
            );
        }
    }

    if !preserve_alpha {
        let target_w = target.width;
        let target_h = target.height;
        bleed_transparent_border_bgra(
            target.pixels_mut(),
            target_w,
            target_h,
            crop_x,
            crop_y,
            crop_w,
            crop_h,
        );
    }

    let bitmap = box_downsample_bgra_cropped(
        target.pixels(),
        target.width,
        target.height,
        crop_x,
        crop_y,
        crop_w,
        crop_h,
        max_dim,
        preserve_alpha,
    );
    if bitmap.width == 0 || bitmap.height == 0 {
        return None;
    }

    Some(CapturedWindowBitmap {
        hwnd: hwnd_key,
        bitmap,
        captured_at: Instant::now(),
    })
}

/// Capture a non-minimized window via `PrintWindow` on a 32-bit top-down `DIBSection`.
///
/// Retries once with `PRINT_WINDOW_FLAGS(0)` if `PW_RENDERFULLCONTENT` produces an empty buffer,
/// trims Windows 11's invisible resize border via `DWMWA_EXTENDED_FRAME_BOUNDS`, preserves real
/// `HRGN` / per-pixel layered alpha silhouettes when present, and box-downsamples windows larger
/// than `MAX_CAPTURE_DIM`.
pub fn capture_window_print_window(hwnd_key: HwndKey) -> Option<CapturedWindowBitmap> {
    capture_window_print_window_with_cap(hwnd_key, MAX_CAPTURE_DIM, &mut None)
}

/// Fallback full-screen GDI desktop capture when DXGI Desktop Duplication is unavailable.
pub fn capture_desktop_gdi(monitor_rect: RectPx) -> Option<BgraBitmap> {
    let width = monitor_rect.width();
    let height = monitor_rect.height();
    let target = GdiCaptureTarget::new(width, height)?;

    unsafe {
        BitBlt(
            target.mem_dc,
            0,
            0,
            width,
            height,
            target.screen_dc,
            monitor_rect.left,
            monitor_rect.top,
            SRCCOPY,
        )
        .ok()?;
        let _ = GdiFlush();
    }

    let mut data = target.pixels().to_vec();
    for px in data.chunks_exact_mut(4) {
        px[3] = 255;
    }

    Some(BgraBitmap {
        width: target.width,
        height: target.height,
        data,
        has_alpha_mask: false,
    })
}

/// Query the active Windows desktop wallpaper image file path.
///
/// Calls `SystemParametersInfoW(SPI_GETDESKWALLPAPER, ...)` first; if the returned path is empty
/// or missing on disk, falls back to `%APPDATA%\Microsoft\Windows\Themes\TranscodedWallpaper`.
pub fn query_desktop_wallpaper_path() -> Option<PathBuf> {
    let mut buf = [0u16; 1024];
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETDESKWALLPAPER,
            buf.len() as u32,
            Some(buf.as_mut_ptr() as *mut _),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    }
    .is_ok();

    if ok {
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        if len > 0 {
            let path = PathBuf::from(OsString::from_wide(&buf[..len]));
            if path.is_file() {
                return Some(path);
            }
        }
    }

    if let Some(appdata) = std::env::var_os("APPDATA") {
        let fallback = PathBuf::from(appdata)
            .join("Microsoft")
            .join("Windows")
            .join("Themes")
            .join("TranscodedWallpaper");
        if fallback.is_file() {
            return Some(fallback);
        }
    }

    None
}

/// Compute aspect-fill ("cover") scaled dimensions and centered crop rectangle inside `(dst_w, dst_h)`.
///
/// Returns `(scale_w, scale_h, crop_x, crop_y, dst_w, dst_h)` with `scale_w >= dst_w`,
/// `scale_h >= dst_h`, `crop_x + dst_w <= scale_w`, and `crop_y + dst_h <= scale_h`.
pub fn compute_cover_crop(
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
) -> (u32, u32, u32, u32, u32, u32) {
    let dst_w = dst_w.max(1);
    let dst_h = dst_h.max(1);
    if src_w == 0 || src_h == 0 {
        return (dst_w, dst_h, 0, 0, dst_w, dst_h);
    }

    let lhs = (src_w as u64).saturating_mul(dst_h as u64);
    let rhs = (dst_w as u64).saturating_mul(src_h as u64);

    if lhs == rhs {
        (dst_w, dst_h, 0, 0, dst_w, dst_h)
    } else if lhs > rhs {
        // Source is wider than target: match height and center-crop horizontally.
        let scale_h = dst_h;
        let scaled = ((dst_h as f64) * (src_w as f64) / (src_h as f64)).round();
        let scale_w = (scaled.clamp(dst_w as f64, i32::MAX as f64)) as u32;
        let crop_x = (scale_w - dst_w) / 2;
        (scale_w, scale_h, crop_x, 0, dst_w, dst_h)
    } else {
        // Source is taller than target: match width and center-crop vertically.
        let scale_w = dst_w;
        let scaled = ((dst_w as f64) * (src_h as f64) / (src_w as f64)).round();
        let scale_h = (scaled.clamp(dst_h as f64, i32::MAX as f64)) as u32;
        let crop_y = (scale_h - dst_h) / 2;
        (scale_w, scale_h, 0, crop_y, dst_w, dst_h)
    }
}

/// Decode, aspect-fill scale, center-crop, and convert a wallpaper image file to opaque BGRA8 via WIC.
///
/// Targets up to `2560x1600` while preserving the monitor aspect ratio. Returns `None` on any error.
pub fn load_wallpaper_bitmap(path: &Path, target_w: u32, target_h: u32) -> Option<BgraBitmap> {
    if target_w == 0 || target_h == 0 || !path.is_file() {
        return None;
    }

    let max_w = target_w.min(2560);
    let max_h = target_h.min(1600);
    let (dst_w, dst_h) = if target_w > max_w || target_h > max_h {
        let scale = (max_w as f64 / target_w as f64).min(max_h as f64 / target_h as f64);
        (
            ((target_w as f64 * scale).round() as u32).clamp(1, max_w),
            ((target_h as f64 * scale).round() as u32).clamp(1, max_h),
        )
    } else {
        (max_w.max(1), max_h.max(1))
    };

    let wide_path: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();

    unsafe {
        let hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        if hr.is_err() && hr != RPC_E_CHANGED_MODE {
            return None;
        }

        let factory: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;

        let decoder: IWICBitmapDecoder = factory
            .CreateDecoderFromFilename(
                PCWSTR(wide_path.as_ptr()),
                None,
                GENERIC_READ,
                WICDecodeMetadataCacheOnLoad,
            )
            .ok()?;

        let frame: IWICBitmapFrameDecode = decoder.GetFrame(0).ok()?;

        let (mut src_w, mut src_h) = (0u32, 0u32);
        frame.GetSize(&mut src_w, &mut src_h).ok()?;
        if src_w == 0 || src_h == 0 {
            return None;
        }

        let (scale_w, scale_h, crop_x, crop_y, out_w, out_h) =
            compute_cover_crop(src_w, src_h, dst_w, dst_h);

        let scaler: IWICBitmapScaler = factory.CreateBitmapScaler().ok()?;
        scaler
            .Initialize(&frame, scale_w, scale_h, WICBitmapInterpolationModeFant)
            .ok()?;

        let clipper: IWICBitmapClipper = factory.CreateBitmapClipper().ok()?;
        let clip_rect = WICRect {
            X: i32::try_from(crop_x).ok()?,
            Y: i32::try_from(crop_y).ok()?,
            Width: i32::try_from(out_w).ok()?,
            Height: i32::try_from(out_h).ok()?,
        };
        clipper.Initialize(&scaler, &clip_rect).ok()?;

        let converter: IWICFormatConverter = factory.CreateFormatConverter().ok()?;
        converter
            .Initialize(
                &clipper,
                &GUID_WICPixelFormat32bppBGRA,
                WICBitmapDitherTypeNone,
                None::<&IWICPalette>,
                0.0,
                WICBitmapPaletteTypeCustom,
            )
            .ok()?;

        let stride = out_w.checked_mul(4)?;
        let buf_len = (stride as usize).checked_mul(out_h as usize)?;
        let mut buf = vec![0u8; buf_len];
        converter
            .CopyPixels(std::ptr::null(), stride, &mut buf)
            .ok()?;

        for px in buf.chunks_exact_mut(4) {
            px[3] = 255;
        }

        Some(BgraBitmap {
            width: out_w,
            height: out_h,
            data: buf,
            has_alpha_mask: false,
        })
    }
}

/// Generate a crisp 64x64 subtle dark-tinted solid BGRA8 bitmap from `GetSysColor(COLOR_DESKTOP)`
/// as a fallback when no desktop wallpaper image file is configured.
pub fn solid_desktop_color_bitmap() -> BgraBitmap {
    const DIM: u32 = 64;
    let colorref = unsafe { GetSysColor(COLOR_DESKTOP) };
    let raw_r = (colorref & 0xFF) as u32;
    let raw_g = ((colorref >> 8) & 0xFF) as u32;
    let raw_b = ((colorref >> 16) & 0xFF) as u32;

    // Apply a subtle dark tint while keeping a non-crushed deep slate floor when COLOR_DESKTOP is 0.
    let r = ((raw_r * 72) / 100).max(16) as u8;
    let g = ((raw_g * 72) / 100).max(18) as u8;
    let b = ((raw_b * 72) / 100).max(24) as u8;

    let mut data = vec![0u8; (DIM * DIM * 4) as usize];
    for px in data.chunks_exact_mut(4) {
        px[0] = b;
        px[1] = g;
        px[2] = r;
        px[3] = 255;
    }

    BgraBitmap {
        width: DIM,
        height: DIM,
        data,
        has_alpha_mask: false,
    }
}

/// Copy `[crop_x..crop_x+crop_w, crop_y..crop_y+crop_h]` from `src` (safely clamped to
/// `src.width` x `src.height`), forcing `alpha = 255` and `has_alpha_mask = false`.
///
/// Returns `src.clone()` if the source buffer or crop rectangle is invalid/empty.
pub fn crop_bgra_rect(
    src: &BgraBitmap,
    crop_x: u32,
    crop_y: u32,
    crop_w: u32,
    crop_h: u32,
) -> BgraBitmap {
    let expected_len = (src.width as usize)
        .saturating_mul(src.height as usize)
        .saturating_mul(4);
    if src.width == 0
        || src.height == 0
        || crop_w == 0
        || crop_h == 0
        || crop_x >= src.width
        || crop_y >= src.height
        || src.data.len() < expected_len
    {
        return src.clone();
    }

    let eff_w = crop_w.min(src.width - crop_x);
    let eff_h = crop_h.min(src.height - crop_y);
    if eff_w == 0 || eff_h == 0 {
        return src.clone();
    }

    let src_stride = (src.width as usize) * 4;
    let dst_stride = (eff_w as usize) * 4;
    let row_src_off = (crop_x as usize) * 4;
    let mut data = vec![0u8; dst_stride * (eff_h as usize)];

    for y in 0..(eff_h as usize) {
        let src_start = ((crop_y as usize) + y) * src_stride + row_src_off;
        let dst_start = y * dst_stride;
        data[dst_start..dst_start + dst_stride]
            .copy_from_slice(&src.data[src_start..src_start + dst_stride]);
    }
    for px in data.chunks_exact_mut(4) {
        px[3] = 255;
    }

    BgraBitmap {
        width: eff_w,
        height: eff_h,
        data,
        has_alpha_mask: false,
    }
}

/// Composite a premultiplied-alpha BGRA overlay onto an opaque `base` BGRA bitmap.
///
/// Gracefully nearest-samples `overlay_premul` if dimensions differ from `base`.
/// Output pixels have `alpha = 255` and `has_alpha_mask = false`.
pub fn composite_bgra_over(base: &BgraBitmap, overlay_premul: &BgraBitmap) -> BgraBitmap {
    let base_len = (base.width as usize)
        .saturating_mul(base.height as usize)
        .saturating_mul(4);
    let ov_len = (overlay_premul.width as usize)
        .saturating_mul(overlay_premul.height as usize)
        .saturating_mul(4);
    if base.width == 0
        || base.height == 0
        || base.data.len() < base_len
        || overlay_premul.width == 0
        || overlay_premul.height == 0
        || overlay_premul.data.len() < ov_len
    {
        return base.clone();
    }

    let dst_w = base.width as usize;
    let dst_h = base.height as usize;
    let ov_w = overlay_premul.width as usize;
    let ov_h = overlay_premul.height as usize;
    let same_size = dst_w == ov_w && dst_h == ov_h;

    let mut data = vec![0u8; base_len];

    for y in 0..dst_h {
        let oy = if same_size {
            y
        } else {
            ((y as u64 * ov_h as u64) / dst_h as u64).min((ov_h - 1) as u64) as usize
        };
        let base_row = y * dst_w * 4;
        let ov_row = oy * ov_w * 4;

        for x in 0..dst_w {
            let ox = if same_size {
                x
            } else {
                ((x as u64 * ov_w as u64) / dst_w as u64).min((ov_w - 1) as u64) as usize
            };
            let b_idx = base_row + x * 4;
            let o_idx = ov_row + ox * 4;

            let ov_b = overlay_premul.data[o_idx] as u32;
            let ov_g = overlay_premul.data[o_idx + 1] as u32;
            let ov_r = overlay_premul.data[o_idx + 2] as u32;
            let ov_a = overlay_premul.data[o_idx + 3] as u32;
            let inv_a = 255 - ov_a;

            let base_b = base.data[b_idx] as u32;
            let base_g = base.data[b_idx + 1] as u32;
            let base_r = base.data[b_idx + 2] as u32;

            data[b_idx] = (ov_b + (base_b * inv_a + 127) / 255).min(255) as u8;
            data[b_idx + 1] = (ov_g + (base_g * inv_a + 127) / 255).min(255) as u8;
            data[b_idx + 2] = (ov_r + (base_r * inv_a + 127) / 255).min(255) as u8;
            data[b_idx + 3] = 255;
        }
    }

    BgraBitmap {
        width: base.width,
        height: base.height,
        data,
        has_alpha_mask: false,
    }
}

/// Locate the Windows desktop shell owner (`Progman` or `WorkerW`) and its child `SHELLDLL_DefView`.
fn find_desktop_shell_windows() -> Option<(HWND, HWND)> {
    unsafe {
        if let Ok(progman) = FindWindowW(w!("Progman"), None) {
            if !progman.0.is_null() {
                if let Ok(defview) = FindWindowExW(progman, None, w!("SHELLDLL_DefView"), None) {
                    if !defview.0.is_null() {
                        return Some((progman, defview));
                    }
                }
            }
        }

        let mut prev_worker = HWND::default();
        for _ in 0..4096 {
            let Ok(worker) = FindWindowExW(None, prev_worker, w!("WorkerW"), None) else {
                break;
            };
            if worker.0.is_null() || prev_worker == worker {
                break;
            }
            if let Ok(defview) = FindWindowExW(worker, None, w!("SHELLDLL_DefView"), None) {
                if !defview.0.is_null() {
                    return Some((worker, defview));
                }
            }
            prev_worker = worker;
        }
    }

    None
}

fn crop_wallpaper_to_work(
    monitor_rect: RectPx,
    active_work: RectPx,
    wallpaper_full: &BgraBitmap,
) -> BgraBitmap {
    if monitor_rect.is_valid() && wallpaper_full.width > 0 && wallpaper_full.height > 0 {
        let mon_w = monitor_rect.width();
        let mon_h = monitor_rect.height();
        let rel_left = (active_work.left - monitor_rect.left).clamp(0, mon_w);
        let rel_top = (active_work.top - monitor_rect.top).clamp(0, mon_h);
        let rel_right = (active_work.right - monitor_rect.left).clamp(0, mon_w);
        let rel_bottom = (active_work.bottom - monitor_rect.top).clamp(0, mon_h);

        if rel_right > rel_left && rel_bottom > rel_top {
            let scale_x = wallpaper_full.width as f64 / mon_w as f64;
            let scale_y = wallpaper_full.height as f64 / mon_h as f64;
            let cx0 = (rel_left as f64 * scale_x)
                .round()
                .clamp(0.0, wallpaper_full.width as f64) as u32;
            let cy0 = (rel_top as f64 * scale_y)
                .round()
                .clamp(0.0, wallpaper_full.height as f64) as u32;
            let cx1 = (rel_right as f64 * scale_x)
                .round()
                .clamp(0.0, wallpaper_full.width as f64) as u32;
            let cy1 = (rel_bottom as f64 * scale_y)
                .round()
                .clamp(0.0, wallpaper_full.height as f64) as u32;

            if cx1 > cx0 && cy1 > cy0 {
                return crop_bgra_rect(wallpaper_full, cx0, cy0, cx1 - cx0, cy1 - cy0);
            }
        }

        crop_bgra_rect(
            wallpaper_full,
            0,
            0,
            wallpaper_full.width,
            wallpaper_full.height,
        )
    } else {
        wallpaper_full.clone()
    }
}

/// Capture the real Windows 11 desktop surface including desktop file icons (`Progman` /
/// `SHELLDLL_DefView`) aligned 1:1 to `work_rect` (without any open application windows).
///
/// Captures `Progman` / `WorkerW` first and returns immediately without calling `load_wallpaper_full`
/// when an opaque full desktop capture succeeds; invokes `load_wallpaper_full` only for the
/// transparent-icon-layer or fallback paths.
pub fn capture_desktop_surface_with_icons_lazy<F>(
    monitor_rect: RectPx,
    work_rect: RectPx,
    load_wallpaper_full: F,
) -> BgraBitmap
where
    F: FnOnce() -> BgraBitmap,
{
    let active_work = if work_rect.is_valid() {
        work_rect
    } else {
        monitor_rect
    };

    // Step A: Locate desktop shell owner + SHELLDLL_DefView first to avoid loading wallpaper unless needed.
    let Some((shell_owner, defview)) = find_desktop_shell_windows() else {
        let wallpaper_full = load_wallpaper_full();
        return crop_wallpaper_to_work(monitor_rect, active_work, &wallpaper_full);
    };

    // Step B: Capture desktop shell surface via PrintWindow (never includes open app windows).
    let capture_hwnd_for_work = |hwnd: HWND| -> Option<(GdiCaptureTarget, u32, u32, u32, u32)> {
        let mut rect = RECT::default();
        if unsafe { GetWindowRect(hwnd, &mut rect) }.is_err() {
            return None;
        }
        let win_rect = RectPx::from_win32(rect);
        if !win_rect.is_valid() {
            return None;
        }
        let clamped = active_work.clamp_to(win_rect)?;
        let crop_x = (clamped.left - win_rect.left) as u32;
        let crop_y = (clamped.top - win_rect.top) as u32;
        let crop_w = clamped.width() as u32;
        let crop_h = clamped.height() as u32;

        let target = GdiCaptureTarget::new(win_rect.width(), win_rect.height())?;
        let _ = unsafe { PrintWindow(hwnd, target.mem_dc, PW_RENDERFULLCONTENT).as_bool() };
        unsafe {
            let _ = GdiFlush();
        }
        if is_buffer_all_zero(target.pixels(), target.width, target.height) {
            return None;
        }
        Some((target, crop_x, crop_y, crop_w, crop_h))
    };

    let Some((target, crop_x, crop_y, crop_w, crop_h)) =
        capture_hwnd_for_work(shell_owner).or_else(|| capture_hwnd_for_work(defview))
    else {
        let wallpaper_full = load_wallpaper_full();
        return crop_wallpaper_to_work(monitor_rect, active_work, &wallpaper_full);
    };

    if crop_w == 0
        || crop_h == 0
        || crop_x >= target.width
        || crop_y >= target.height
    {
        let wallpaper_full = load_wallpaper_full();
        return crop_wallpaper_to_work(monitor_rect, active_work, &wallpaper_full);
    }
    let eff_w = crop_w.min(target.width - crop_x);
    let eff_h = crop_h.min(target.height - crop_y);
    if eff_w == 0 || eff_h == 0 {
        let wallpaper_full = load_wallpaper_full();
        return crop_wallpaper_to_work(monitor_rect, active_work, &wallpaper_full);
    }

    // Classify the captured cropped region on a 16x16 pixel grid.
    let pixels = target.pixels();
    let stride = (target.width as usize) * 4;
    let mut non_zero_rgb: u32 = 0;
    let mut opaque_alpha: u32 = 0;
    let mut transparent_alpha: u32 = 0;
    let mut non_zero_rgb_with_zero_alpha: u32 = 0;

    for gy in 0..16u32 {
        let ly = ((gy * 2 + 1) * eff_h / 32).min(eff_h - 1);
        let row_off = ((crop_y + ly) as usize) * stride;
        for gx in 0..16u32 {
            let lx = ((gx * 2 + 1) * eff_w / 32).min(eff_w - 1);
            let idx = row_off + ((crop_x + lx) as usize) * 4;
            let b = pixels[idx];
            let g = pixels[idx + 1];
            let r = pixels[idx + 2];
            let a = pixels[idx + 3];
            let has_rgb = b != 0 || g != 0 || r != 0;
            if has_rgb {
                non_zero_rgb += 1;
            }
            if a >= 240 {
                opaque_alpha += 1;
            }
            if a <= 15 {
                transparent_alpha += 1;
                if has_rgb {
                    non_zero_rgb_with_zero_alpha += 1;
                }
            }
        }
    }

    // Case 1: Opaque full desktop (wallpaper + icons rendered together by Progman/WorkerW,
    // including GDI-drawn surfaces where RGB is non-zero while the alpha byte stays 0).
    if non_zero_rgb > 0
        && (transparent_alpha == 0 || opaque_alpha > 200 || non_zero_rgb_with_zero_alpha > 16)
    {
        let captured = box_downsample_bgra_cropped(
            pixels,
            target.width,
            target.height,
            crop_x,
            crop_y,
            eff_w,
            eff_h,
            MAX_CAPTURE_DIM,
            false,
        );
        if captured.width > 0 && captured.height > 0 {
            return captured;
        }
    }

    // Case 2: True premultiplied transparent icon layer over (0, 0, 0, 0) background.
    if non_zero_rgb > 0 && transparent_alpha > 0 && non_zero_rgb_with_zero_alpha <= 16 {
        let icon_layer = box_downsample_bgra_cropped(
            pixels,
            target.width,
            target.height,
            crop_x,
            crop_y,
            eff_w,
            eff_h,
            MAX_CAPTURE_DIM,
            true,
        );
        if icon_layer.width > 0 && icon_layer.height > 0 {
            let wallpaper_full = load_wallpaper_full();
            let base_work = crop_wallpaper_to_work(monitor_rect, active_work, &wallpaper_full);
            return composite_bgra_over(&base_work, &icon_layer);
        }
    }

    // Case 3: Unavailable / empty in sandbox.
    let wallpaper_full = load_wallpaper_full();
    crop_wallpaper_to_work(monitor_rect, active_work, &wallpaper_full)
}

/// Capture the real Windows 11 desktop surface including desktop file icons (`Progman` /
/// `SHELLDLL_DefView`) aligned 1:1 to `work_rect` (without any open application windows).
///
/// Falls back cleanly to a `work_rect`-cropped `wallpaper_full` when shell capture is unavailable.
pub fn capture_desktop_surface_with_icons(
    monitor_rect: RectPx,
    work_rect: RectPx,
    wallpaper_full: &BgraBitmap,
) -> BgraBitmap {
    capture_desktop_surface_with_icons_lazy(monitor_rect, work_rect, || wallpaper_full.clone())
}

struct JobQueue {
    pending: VecDeque<HwndKey>,
    paused: bool,
    shutdown: bool,
}

struct InFlightGuard {
    hwnd: HwndKey,
    in_flight: Arc<Mutex<HashSet<HwndKey>>>,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.in_flight.lock() {
            guard.remove(&self.hwnd);
        }
    }
}

/// Background 4-thread `PrintWindow` capture pool with in-flight HWND deduplication,
/// per-worker reusable `GdiCaptureTarget` scratch buffers, and 1-second idle trimming.
pub struct AsyncCapturePool {
    job_queue: Arc<(Mutex<JobQueue>, Condvar)>,
    result_rx: Receiver<CapturedWindowBitmap>,
    in_flight: Arc<Mutex<HashSet<HwndKey>>>,
    workers: Vec<JoinHandle<()>>,
}

impl Default for AsyncCapturePool {
    fn default() -> Self {
        Self::new()
    }
}

impl AsyncCapturePool {
    pub fn new() -> Self {
        let job_queue = Arc::new((
            Mutex::new(JobQueue {
                pending: VecDeque::new(),
                paused: false,
                shutdown: false,
            }),
            Condvar::new(),
        ));
        let (result_tx, result_rx) = crossbeam_channel::unbounded::<CapturedWindowBitmap>();
        let in_flight = Arc::new(Mutex::new(HashSet::new()));

        let mut workers = Vec::with_capacity(CAPTURE_WORKER_COUNT);
        for idx in 0..CAPTURE_WORKER_COUNT {
            let queue = Arc::clone(&job_queue);
            let tx = result_tx.clone();
            let in_flight_ref = Arc::clone(&in_flight);
            let name = format!("flowstage-capture-{idx}");

            if let Ok(handle) = thread::Builder::new().name(name).spawn(move || {
                let mut scratch: Option<GdiCaptureTarget> = None;
                loop {
                    let hwnd = {
                        let (lock, cvar) = &*queue;
                        let Ok(mut guard) = lock.lock() else {
                            break;
                        };
                        loop {
                            if guard.shutdown {
                                break None;
                            }
                            if !guard.paused {
                                if let Some(hwnd) = guard.pending.pop_front() {
                                    break Some(hwnd);
                                }
                            }
                            let Ok((new_guard, timeout_res)) =
                                cvar.wait_timeout(guard, Duration::from_secs(1))
                            else {
                                break None;
                            };
                            guard = new_guard;
                            if timeout_res.timed_out() && (guard.paused || guard.pending.is_empty())
                            {
                                scratch = None;
                            }
                        }
                    };

                    let Some(hwnd) = hwnd else {
                        break;
                    };

                    let _guard = InFlightGuard {
                        hwnd,
                        in_flight: Arc::clone(&in_flight_ref),
                    };
                    if let Some(captured) = capture_window_print_window_with_cap(
                        hwnd,
                        MAX_BACKGROUND_CAPTURE_DIM,
                        &mut scratch,
                    ) {
                        if tx.send(captured).is_err() {
                            break;
                        }
                    }
                }
            }) {
                workers.push(handle);
            }
        }

        Self {
            job_queue,
            result_rx,
            in_flight,
            workers,
        }
    }

    /// Enqueue a window for background `PrintWindow` capture if not already in flight.
    pub fn enqueue(&self, hwnd: HwndKey) {
        if !hwnd.is_valid() {
            return;
        }
        let inserted = match self.in_flight.lock() {
            Ok(mut guard) => guard.insert(hwnd),
            Err(_) => return,
        };
        if !inserted {
            return;
        }

        let (lock, cvar) = &*self.job_queue;
        let enqueued = if let Ok(mut guard) = lock.lock() {
            if guard.shutdown {
                false
            } else {
                guard.pending.push_back(hwnd);
                true
            }
        } else {
            false
        };

        if enqueued {
            cvar.notify_one();
        } else if let Ok(mut guard) = self.in_flight.lock() {
            guard.remove(&hwnd);
        }
    }

    /// Enqueue a window at the front of the background `PrintWindow` queue.
    ///
    /// If `hwnd` is already queued (not yet picked up by a worker), it is promoted to the front.
    pub fn enqueue_priority(&self, hwnd: HwndKey) {
        if !hwnd.is_valid() {
            return;
        }
        let inserted = match self.in_flight.lock() {
            Ok(mut guard) => guard.insert(hwnd),
            Err(_) => return,
        };

        let (lock, cvar) = &*self.job_queue;
        if inserted {
            let enqueued = if let Ok(mut q) = lock.lock() {
                if q.shutdown {
                    false
                } else {
                    q.pending.push_front(hwnd);
                    true
                }
            } else {
                false
            };

            if enqueued {
                cvar.notify_one();
            } else if let Ok(mut guard) = self.in_flight.lock() {
                guard.remove(&hwnd);
            }
        } else {
            let promoted = if let Ok(mut q) = lock.lock() {
                if !q.shutdown && q.pending.contains(&hwnd) {
                    q.pending.retain(|&h| h != hwnd);
                    q.pending.push_front(hwnd);
                    true
                } else {
                    false
                }
            } else {
                false
            };
            if promoted {
                cvar.notify_one();
            }
        }
    }

    /// Pause or resume background `PrintWindow` workers so active 180Hz animations never
    /// contend with `PW_RENDERFULLCONTENT` inside `dwm.exe`.
    pub fn set_paused(&self, paused: bool) {
        let (lock, cvar) = &*self.job_queue;
        let should_notify = if let Ok(mut guard) = lock.lock() {
            let changed = guard.paused != paused;
            guard.paused = paused;
            changed && !paused && !guard.pending.is_empty()
        } else {
            false
        };
        if should_notify {
            cvar.notify_all();
        }
    }

    /// Cancel queued (not yet started) capture jobs and discard stale completed bitmaps so
    /// closing the overlay or entering idle trim frees CPU bitmap RAM immediately.
    pub fn clear_pending_and_results(&self) {
        let (lock, _cvar) = &*self.job_queue;
        let cancelled: Vec<HwndKey> = if let Ok(mut guard) = lock.lock() {
            guard.pending.drain(..).collect()
        } else {
            Vec::new()
        };
        if !cancelled.is_empty() {
            if let Ok(mut in_flight) = self.in_flight.lock() {
                for hwnd in cancelled {
                    in_flight.remove(&hwnd);
                }
            }
        }
        self.drain_results();
    }

    /// Returns `true` if any HWND in `hwnds` is still queued or actively being captured by a worker.
    pub fn has_any_in_flight(&self, hwnds: &[HwndKey]) -> bool {
        if hwnds.is_empty() {
            return false;
        }
        match self.in_flight.lock() {
            Ok(guard) => hwnds.iter().any(|h| guard.contains(h)),
            Err(_) => false,
        }
    }

    /// Returns `true` if any completed capture bitmap is waiting in the result channel.
    pub fn has_pending_results(&self) -> bool {
        !self.result_rx.is_empty()
    }

    /// Discard any stale completed captures queued in the result channel (e.g. on idle trim).
    pub fn drain_results(&self) {
        while self.result_rx.try_recv().is_ok() {}
    }

    /// Non-blocking receive of one completed background capture.
    pub fn try_recv(&self) -> Option<CapturedWindowBitmap> {
        self.result_rx.try_recv().ok()
    }
}

impl Drop for AsyncCapturePool {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.job_queue;
        if let Ok(mut guard) = lock.lock() {
            guard.shutdown = true;
            guard.pending.clear();
        }
        cvar.notify_all();
        for handle in self.workers.drain(..) {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_rect_occluded_unobstructed_topmost() {
        let rect = RectPx::new(100, 100, 500, 400);
        assert!(!is_rect_occluded(rect, &[]));
    }

    #[test]
    fn test_is_rect_occluded_partially_occluded() {
        let rect = RectPx::new(100, 100, 500, 400);
        let occluders = [RectPx::new(400, 250, 700, 500)];
        assert!(is_rect_occluded(rect, &occluders));
    }

    #[test]
    fn test_is_rect_occluded_fully_occluded() {
        let rect = RectPx::new(150, 150, 350, 350);
        let occluders = [RectPx::new(0, 0, 800, 600)];
        assert!(is_rect_occluded(rect, &occluders));
    }

    #[test]
    fn test_is_rect_occluded_non_overlapping_side_by_side() {
        let rect = RectPx::new(0, 0, 400, 400);
        let occluders = [
            RectPx::new(400, 0, 800, 400),   // touching right edge
            RectPx::new(0, 400, 400, 800),   // touching bottom edge
            RectPx::new(900, 900, 1200, 1200),
        ];
        assert!(!is_rect_occluded(rect, &occluders));
    }

    #[test]
    fn test_rects_match_within_tolerance_and_invalid_hwnd_unoccluded_false() {
        let base = RectPx::new(100, 200, 900, 800);
        assert!(rects_match_within_tolerance(base, base, 2));
        assert!(rects_match_within_tolerance(
            base,
            RectPx::new(102, 198, 902, 798),
            2
        ));
        assert!(!rects_match_within_tolerance(
            base,
            RectPx::new(103, 200, 900, 800),
            2
        ));
        assert!(!rects_match_within_tolerance(
            base,
            RectPx::new(100, 200, 100, 800),
            2
        ));
        assert!(!rects_match_within_tolerance(
            RectPx::new(500, 200, 400, 800),
            base,
            2
        ));

        assert!(!is_hwnd_physically_unoccluded(HwndKey(0), base, None));
        assert!(!is_hwnd_physically_unoccluded(
            HwndKey(1),
            RectPx::new(100, 200, 100, 800),
            None
        ));
    }

    #[test]
    fn test_box_downsample_preserves_aspect_ratio_and_alpha() {
        // Landscape 2560x1440 -> 1280x720 (16:9)
        let src_w = 2560u32;
        let src_h = 1440u32;
        let mut src = vec![0u8; (src_w * src_h * 4) as usize];
        for px in src.chunks_exact_mut(4) {
            px[0] = 40;
            px[1] = 80;
            px[2] = 120;
            px[3] = 0; // Simulate GDI zero alpha
        }

        let out = box_downsample_bgra(&src, src_w, src_h, 1280);
        assert_eq!(out.width, 1280);
        assert_eq!(out.height, 720);
        assert_eq!(out.data.len(), (1280 * 720 * 4) as usize);
        assert!(out.data.chunks_exact(4).all(|px| px == [40, 80, 120, 255]));

        // Portrait 1000x2000 -> 640x1280 (1:2)
        let p_w = 1000u32;
        let p_h = 2000u32;
        let p_src = vec![10u8; (p_w * p_h * 4) as usize];
        let p_out = box_downsample_bgra(&p_src, p_w, p_h, 1280);
        assert_eq!(p_out.width, 640);
        assert_eq!(p_out.height, 1280);
        assert_eq!(p_out.data.len(), (640 * 1280 * 4) as usize);
        assert!(p_out.data.chunks_exact(4).all(|px| px[3] == 255));
    }

    #[test]
    fn test_box_downsample_averages_pixels_and_keeps_small_images() {
        // 4x2 image downsampled to max_dim = 2 -> 2x1, averaging 2x2 blocks
        let src: Vec<u8> = vec![
            // Row 0: [10,20,30,0], [30,40,50,0], [100,100,100,0], [200,200,200,0]
            10, 20, 30, 0, 30, 40, 50, 0, 100, 100, 100, 0, 200, 200, 200, 0,
            // Row 1: [10,20,30,0], [30,40,50,0], [100,100,100,0], [200,200,200,0]
            10, 20, 30, 0, 30, 40, 50, 0, 100, 100, 100, 0, 200, 200, 200, 0,
        ];
        let out = box_downsample_bgra(&src, 4, 2, 2);
        assert_eq!(out.width, 2);
        assert_eq!(out.height, 1);
        assert_eq!(out.data, vec![20, 30, 40, 255, 150, 150, 150, 255]);

        // Image <= max_dim keeps original dimensions and forces alpha = 255
        let small = box_downsample_bgra(&src, 4, 2, 1280);
        assert_eq!(small.width, 4);
        assert_eq!(small.height, 2);
        assert_eq!(small.data.len(), 4 * 2 * 4);
        assert!(small.data.chunks_exact(4).all(|px| px[3] == 255));
    }

    #[test]
    fn test_async_capture_pool_clean_shutdown_and_invalid_hwnd() {
        let pool = AsyncCapturePool::new();
        pool.enqueue(HwndKey(0));
        assert!(pool.try_recv().is_none());
        drop(pool);
    }

    #[test]
    fn test_compute_extended_crop_trims_win11_resize_border() {
        // Typical Win11 window with 7px invisible resize shadow on left, right, bottom.
        let win_rect = RectPx::new(93, 100, 907, 707);
        let ext_rect = RectPx::new(100, 100, 900, 700);
        assert_eq!(compute_extended_crop(win_rect, ext_rect), (7, 0, 800, 600));

        // Out-of-bounds extended rect clamps safely within [0..win_w, 0..win_h].
        let oversized_ext = RectPx::new(80, 90, 950, 750);
        assert_eq!(
            compute_extended_crop(win_rect, oversized_ext),
            (0, 0, 814, 607)
        );

        // Disjoint extended rect falls back safely to full window bounds.
        let disjoint_ext = RectPx::new(2000, 2000, 2400, 2400);
        assert_eq!(
            compute_extended_crop(win_rect, disjoint_ext),
            (0, 0, 814, 607)
        );
    }

    #[test]
    fn test_has_meaningful_transparency_distinguishes_gdi_opaque_and_layered() {
        let w = 16u32;
        let h = 16u32;

        // Legacy GDI window: alpha == 0 everywhere -> false
        let gdi_buf = vec![0u8; (w * h * 4) as usize];
        assert!(!has_meaningful_transparency(&gdi_buf, w, h));

        // Opaque DWM window: alpha == 255 everywhere -> false
        let mut opaque_buf = vec![0u8; (w * h * 4) as usize];
        for px in opaque_buf.chunks_exact_mut(4) {
            px[0] = 50;
            px[1] = 100;
            px[2] = 150;
            px[3] = 255;
        }
        assert!(!has_meaningful_transparency(&opaque_buf, w, h));

        // Custom layered/rounded window: transparent 4x4 corners + opaque interior -> true
        let mut layered_buf = opaque_buf.clone();
        for y in 0..4u32 {
            for x in 0..4u32 {
                let idx = ((y * w + x) * 4) as usize;
                layered_buf[idx] = 0;
                layered_buf[idx + 1] = 0;
                layered_buf[idx + 2] = 0;
                layered_buf[idx + 3] = 0;
            }
        }
        assert!(has_meaningful_transparency(&layered_buf, w, h));
    }

    #[test]
    fn test_box_downsample_bgra_cropped_preserves_alpha_silhouette() {
        // 16x12 source with 2px left/right border and 2px bottom border around a 12x10 window.
        // Cropped 12x10 region downsampled with max_dim = 6 -> 6x5.
        let src_w = 16u32;
        let src_h = 12u32;
        let mut src = vec![0u8; (src_w * src_h * 4) as usize];

        // Fill cropped region [2..14, 0..10] with opaque interior, except top-left 2x2 corner (0,0)-(1,1)
        // inside the crop remains alpha == 0 so downsampled corner pixel (0,0) stays alpha == 0.
        for y in 0..10u32 {
            for x in 2..14u32 {
                let lx = x - 2;
                let idx = ((y * src_w + x) * 4) as usize;
                if lx < 2 && y < 2 {
                    src[idx..idx + 4].copy_from_slice(&[0, 0, 0, 0]);
                } else {
                    src[idx..idx + 4].copy_from_slice(&[20, 40, 80, 255]);
                }
            }
        }

        let out = box_downsample_bgra_cropped(&src, src_w, src_h, 2, 0, 12, 10, 6, true);
        assert!(out.has_alpha_mask);
        assert_eq!(out.width, 6);
        assert_eq!(out.height, 5);
        // Top-left 2x2 block of crop was all alpha == 0 -> output (0,0) alpha == 0.
        assert_eq!(out.data[3], 0);
        // Center pixel (3, 2) came from opaque 2x2 block -> alpha == 255.
        let center_idx = ((2 * out.width + 3) * 4) as usize;
        assert_eq!(out.data[center_idx + 3], 255);
        assert_eq!(&out.data[center_idx..center_idx + 3], &[20, 40, 80]);
    }

    #[test]
    fn test_compute_cover_crop_wider_taller_and_exact_aspect() {
        // Wider than monitor: 21:9 (3440x1440) -> 16:9 (1920x1080)
        // scale_h = 1080, scale_w = round(1080 * 3440 / 1440) = 2580, crop_x = (2580 - 1920) / 2 = 330
        let (sw, sh, cx, cy, dw, dh) = compute_cover_crop(3440, 1440, 1920, 1080);
        assert_eq!((dw, dh), (1920, 1080));
        assert_eq!(sh, 1080);
        assert!(sw >= dw);
        assert_eq!(cy, 0);
        assert!(cx + dw <= sw);
        assert_eq!((sw, sh, cx, cy, dw, dh), (2580, 1080, 330, 0, 1920, 1080));

        // Taller than monitor: 4:3 (1600x1200) -> 16:9 (1920x1080)
        // scale_w = 1920, scale_h = round(1920 * 1200 / 1600) = 1440, crop_y = (1440 - 1080) / 2 = 180
        let (sw, sh, cx, cy, dw, dh) = compute_cover_crop(1600, 1200, 1920, 1080);
        assert_eq!((dw, dh), (1920, 1080));
        assert_eq!(sw, 1920);
        assert!(sh >= dh);
        assert_eq!(cx, 0);
        assert!(cy + dh <= sh);
        assert_eq!((sw, sh, cx, cy, dw, dh), (1920, 1440, 0, 180, 1920, 1080));

        // Exact aspect: 3840x2160 -> 1920x1080 (zero crop)
        let (sw, sh, cx, cy, dw, dh) = compute_cover_crop(3840, 2160, 1920, 1080);
        assert_eq!((sw, sh, cx, cy, dw, dh), (1920, 1080, 0, 0, 1920, 1080));
    }

    #[test]
    fn test_solid_desktop_color_bitmap_is_valid_opaque_bgra() {
        let bmp = solid_desktop_color_bitmap();
        assert_eq!(bmp.width, 64);
        assert_eq!(bmp.height, 64);
        assert!(!bmp.has_alpha_mask);
        assert_eq!(bmp.data.len(), 64 * 64 * 4);
        assert!(bmp.data.chunks_exact(4).all(|px| px[3] == 255));
    }

    #[test]
    fn test_bleed_transparent_corners_replaces_black_transparent_corner_pixels() {
        // 16x16 buffer with a 12x12 crop at (2, 2).
        let buf_w = 16u32;
        let buf_h = 16u32;
        let mut buf = vec![0u8; (buf_w * buf_h * 4) as usize];

        let interior = [40u8, 80, 160, 255];
        for y in 2..14u32 {
            for x in 2..14u32 {
                let idx = ((y * buf_w + x) * 4) as usize;
                buf[idx..idx + 4].copy_from_slice(&interior);
            }
        }

        // Carve out transparent black pixels in the top-left 3x3 and bottom-right 2x2 corners
        // of the cropped region (plus an entire transparent corner row at ly=0 in top-left).
        for ly in 0..3u32 {
            for lx in 0..3u32 {
                let idx = (((2 + ly) * buf_w + (2 + lx)) * 4) as usize;
                buf[idx..idx + 4].copy_from_slice(&[0, 0, 0, 0]);
            }
        }
        // Make the entire top-left corner row ly=0 (lx=0..6) transparent to exercise vertical fallback.
        for lx in 0..6u32 {
            let idx = ((2 * buf_w + (2 + lx)) * 4) as usize;
            buf[idx..idx + 4].copy_from_slice(&[0, 0, 0, 0]);
        }
        // Bottom-right 2x2 transparent corner inside the 12x12 crop (lx=10..12, ly=10..12).
        for ly in 10..12u32 {
            for lx in 10..12u32 {
                let idx = (((2 + ly) * buf_w + (2 + lx)) * 4) as usize;
                buf[idx..idx + 4].copy_from_slice(&[0, 0, 0, 0]);
            }
        }

        bleed_transparent_border_bgra(&mut buf, buf_w, buf_h, 2, 2, 12, 12);

        // Top-left and bottom-right transparent corner pixels should be filled with interior color & alpha=255.
        for ly in 0..3u32 {
            for lx in 0..3u32 {
                let idx = (((2 + ly) * buf_w + (2 + lx)) * 4) as usize;
                assert_eq!(&buf[idx..idx + 4], &interior, "top-left ({lx},{ly})");
            }
        }
        for lx in 0..6u32 {
            let idx = ((2 * buf_w + (2 + lx)) * 4) as usize;
            assert_eq!(&buf[idx..idx + 4], &interior, "top-left row0 lx={lx}");
        }
        for ly in 10..12u32 {
            for lx in 10..12u32 {
                let idx = (((2 + ly) * buf_w + (2 + lx)) * 4) as usize;
                assert_eq!(&buf[idx..idx + 4], &interior, "bottom-right ({lx},{ly})");
            }
        }

        // Opaque interior pixel stays untouched, and pixels outside the crop remain zeroed.
        let center_idx = ((8 * buf_w + 8) * 4) as usize;
        assert_eq!(&buf[center_idx..center_idx + 4], &interior);
        assert_eq!(&buf[0..4], &[0, 0, 0, 0]);
    }

    #[test]
    fn test_bleed_transparent_border_fixes_straight_edge_dark_lines_and_preserves_gdi_opaque() {
        // (a) Semi-transparent dark pixels (alpha=0 and alpha=90) along top, bottom, left,
        // and right straight edges (plus an anti-aliased corner) are replaced with interior RGB.
        // (b) Opaque dark border pixels (alpha=255) are left untouched.
        let buf_w = 24u32;
        let buf_h = 24u32;
        let crop_x = 2u32;
        let crop_y = 2u32;
        let crop_w = 20u32;
        let crop_h = 20u32;
        let mut buf = vec![0u8; (buf_w * buf_h * 4) as usize];

        let interior = [240u8, 245, 250, 255];
        for ly in 0..crop_h {
            for lx in 0..crop_w {
                let idx = (((crop_y + ly) * buf_w + (crop_x + lx)) * 4) as usize;
                buf[idx..idx + 4].copy_from_slice(&interior);
            }
        }

        let set_px = |b: &mut [u8], lx: u32, ly: u32, px: [u8; 4]| {
            let idx = (((crop_y + ly) * buf_w + (crop_x + lx)) * 4) as usize;
            b[idx..idx + 4].copy_from_slice(&px);
        };

        // Top straight edge: 2px dark semi-transparent border (ly=0 alpha=0, ly=1 alpha=90).
        for lx in 4..10u32 {
            set_px(&mut buf, lx, 0, [0, 0, 0, 0]);
            set_px(&mut buf, lx, 1, [6, 6, 6, 90]);
        }
        // Bottom straight edge: ly=19 alpha=0, ly=18 alpha=90.
        for lx in 4..10u32 {
            set_px(&mut buf, lx, 19, [0, 0, 0, 0]);
            set_px(&mut buf, lx, 18, [8, 8, 8, 90]);
        }
        // Left straight edge: lx=0 alpha=0, lx=1 alpha=90.
        for ly in 5..12u32 {
            set_px(&mut buf, 0, ly, [0, 0, 0, 0]);
            set_px(&mut buf, 1, ly, [10, 10, 10, 90]);
        }
        // Right straight edge: lx=19 alpha=0, lx=18 alpha=90.
        for ly in 5..12u32 {
            set_px(&mut buf, 19, ly, [0, 0, 0, 0]);
            set_px(&mut buf, 18, ly, [12, 12, 12, 90]);
        }
        // Anti-aliased 4x4 top-right corner (outside the 3px edge band at (16, 3)) with alpha=90.
        set_px(&mut buf, 16, 3, [4, 4, 4, 90]);

        // Opaque dark border pixels (alpha=255) on each straight edge must NOT be modified.
        let opaque_dark = [15u8, 15, 15, 255];
        for lx in 11..15u32 {
            set_px(&mut buf, lx, 0, opaque_dark);
            set_px(&mut buf, lx, 19, opaque_dark);
        }
        for ly in 13..16u32 {
            set_px(&mut buf, 0, ly, opaque_dark);
            set_px(&mut buf, 19, ly, opaque_dark);
        }

        bleed_transparent_border_bgra(&mut buf, buf_w, buf_h, crop_x, crop_y, crop_w, crop_h);

        let get_px = |lx: u32, ly: u32| -> [u8; 4] {
            let idx = (((crop_y + ly) * buf_w + (crop_x + lx)) * 4) as usize;
            [buf[idx], buf[idx + 1], buf[idx + 2], buf[idx + 3]]
        };

        for lx in 4..10u32 {
            assert_eq!(get_px(lx, 0), interior, "top row0 lx={lx}");
            assert_eq!(get_px(lx, 1), interior, "top row1 lx={lx}");
            assert_eq!(get_px(lx, 18), interior, "bottom row18 lx={lx}");
            assert_eq!(get_px(lx, 19), interior, "bottom row19 lx={lx}");
        }
        for ly in 5..12u32 {
            assert_eq!(get_px(0, ly), interior, "left col0 ly={ly}");
            assert_eq!(get_px(1, ly), interior, "left col1 ly={ly}");
            assert_eq!(get_px(18, ly), interior, "right col18 ly={ly}");
            assert_eq!(get_px(19, ly), interior, "right col19 ly={ly}");
        }
        assert_eq!(get_px(16, 3), interior, "corner anti-aliased pixel");

        for lx in 11..15u32 {
            assert_eq!(get_px(lx, 0), opaque_dark, "opaque top lx={lx}");
            assert_eq!(get_px(lx, 19), opaque_dark, "opaque bottom lx={lx}");
        }
        for ly in 13..16u32 {
            assert_eq!(get_px(0, ly), opaque_dark, "opaque left ly={ly}");
            assert_eq!(get_px(19, ly), opaque_dark, "opaque right ly={ly}");
        }
        assert_eq!(&buf[0..4], &[0, 0, 0, 0]);

        // (c) Uniform pure GDI bitmap (alpha=0 everywhere, non-zero BGR across window) must stay completely untouched.
        let mut gdi_buf = vec![0u8; (buf_w * buf_h * 4) as usize];
        for ly in 0..crop_h {
            for lx in 0..crop_w {
                set_px(&mut gdi_buf, lx, ly, [30, 60, 90, 0]);
            }
        }
        let gdi_expected = gdi_buf.clone();
        bleed_transparent_border_bgra(
            &mut gdi_buf,
            buf_w,
            buf_h,
            crop_x,
            crop_y,
            crop_w,
            crop_h,
        );
        assert_eq!(gdi_buf, gdi_expected, "uniform pure GDI bitmap must not be mutated");
    }

    #[test]
    fn test_bleed_cleans_pure_gdi_1px_black_straight_edge_border() {
        let buf_w = 24u32;
        let buf_h = 24u32;
        let crop_x = 2u32;
        let crop_y = 2u32;
        let crop_w = 20u32;
        let crop_h = 20u32;
        let mut buf = vec![0u8; (buf_w * buf_h * 4) as usize];

        let interior_gdi = [243u8, 243, 243, 0];
        for ly in 1..crop_h - 1 {
            for lx in 1..crop_w - 1 {
                let idx = (((crop_y + ly) * buf_w + (crop_x + lx)) * 4) as usize;
                buf[idx..idx + 4].copy_from_slice(&interior_gdi);
            }
        }

        // Outer 1px perimeter of the crop remains unpainted (0, 0, 0, 0).
        bleed_transparent_border_bgra(&mut buf, buf_w, buf_h, crop_x, crop_y, crop_w, crop_h);

        for ly in 0..crop_h {
            for lx in 0..crop_w {
                let idx = (((crop_y + ly) * buf_w + (crop_x + lx)) * 4) as usize;
                assert_eq!(
                    &buf[idx..idx + 4],
                    &interior_gdi,
                    "pure GDI pixel ({lx},{ly}) should match interior while preserving alpha=0"
                );
            }
        }
        // Outside the crop remains untouched.
        assert_eq!(&buf[0..4], &[0, 0, 0, 0]);
    }

    #[test]
    fn test_bleed_cleans_opaque_wechat_like_1_to_2px_dark_border() {
        let buf_w = 28u32;
        let buf_h = 28u32;
        let crop_x = 2u32;
        let crop_y = 2u32;
        let crop_w = 24u32;
        let crop_h = 24u32;
        let mut buf = vec![0u8; (buf_w * buf_h * 4) as usize];

        let interior = [0xF3u8, 0xF3, 0xF3, 255];
        let dark_border = [0x1Au8, 0x1A, 0x1A, 255];
        for ly in 0..crop_h {
            for lx in 0..crop_w {
                let is_2px_edge = lx < 2 || lx >= crop_w - 2 || ly < 2 || ly >= crop_h - 2;
                let px = if is_2px_edge { dark_border } else { interior };
                let idx = (((crop_y + ly) * buf_w + (crop_x + lx)) * 4) as usize;
                buf[idx..idx + 4].copy_from_slice(&px);
            }
        }

        bleed_transparent_border_bgra(&mut buf, buf_w, buf_h, crop_x, crop_y, crop_w, crop_h);

        for ly in 0..crop_h {
            for lx in 0..crop_w {
                let idx = (((crop_y + ly) * buf_w + (crop_x + lx)) * 4) as usize;
                assert_eq!(
                    &buf[idx..idx + 4],
                    &interior,
                    "opaque WeChat-like border ({lx},{ly}) should be cleaned to #F3F3F3"
                );
            }
        }
        assert_eq!(&buf[0..4], &[0, 0, 0, 0]);
    }

    #[test]
    fn test_bleed_preserves_uniform_dark_mode_window() {
        let buf_w = 24u32;
        let buf_h = 24u32;
        let crop_x = 2u32;
        let crop_y = 2u32;
        let crop_w = 20u32;
        let crop_h = 20u32;
        let mut buf = vec![0u8; (buf_w * buf_h * 4) as usize];

        let dark_mode = [0x18u8, 0x18, 0x18, 255];
        for ly in 0..crop_h {
            for lx in 0..crop_w {
                let idx = (((crop_y + ly) * buf_w + (crop_x + lx)) * 4) as usize;
                buf[idx..idx + 4].copy_from_slice(&dark_mode);
            }
        }
        let expected = buf.clone();

        bleed_transparent_border_bgra(&mut buf, buf_w, buf_h, crop_x, crop_y, crop_w, crop_h);

        assert_eq!(buf, expected, "uniform dark-mode window must stay 100% untouched");
    }

    #[test]
    fn test_bleed_preserves_dark_titlebar_and_cleans_other_edges() {
        let crop_w = 32u32;
        let crop_h = 32u32;
        let mut buf = vec![0u8; (crop_w * crop_h * 4) as usize];

        let titlebar = [0x20u8, 0x20, 0x20, 255];
        let body = [0xF3u8, 0xF3, 0xF3, 255];
        let hairline = [0x00u8, 0x00, 0x00, 255];

        for ly in 0..crop_h {
            for lx in 0..crop_w {
                let px = if ly < 12 {
                    if lx == 0 || lx == crop_w - 1 {
                        hairline
                    } else {
                        titlebar
                    }
                } else if lx == 0 || lx == crop_w - 1 || ly == crop_h - 1 {
                    hairline
                } else {
                    body
                };
                let idx = ((ly * crop_w + lx) * 4) as usize;
                buf[idx..idx + 4].copy_from_slice(&px);
            }
        }

        bleed_transparent_border_bgra(&mut buf, crop_w, crop_h, 0, 0, crop_w, crop_h);

        let get_px = |lx: u32, ly: u32| -> [u8; 4] {
            let idx = ((ly * crop_w + lx) * 4) as usize;
            [buf[idx], buf[idx + 1], buf[idx + 2], buf[idx + 3]]
        };

        // Top dark titlebar remains untouched across its interior and top row.
        for ly in 0..12u32 {
            for lx in 0..crop_w {
                assert_eq!(get_px(lx, ly), titlebar, "titlebar ({lx},{ly})");
            }
        }
        // Light body + cleaned left, right, and bottom 1px dark hairlines.
        for ly in 12..crop_h {
            for lx in 0..crop_w {
                assert_eq!(get_px(lx, ly), body, "body/edge ({lx},{ly})");
            }
        }
    }

    #[test]
    fn test_crop_bgra_rect_extracts_work_area_accurately() {
        let src_w = 8u32;
        let src_h = 6u32;
        let mut data = vec![0u8; (src_w * src_h * 4) as usize];
        for y in 0..src_h {
            for x in 0..src_w {
                let idx = ((y * src_w + x) * 4) as usize;
                data[idx] = (x * 10) as u8;
                data[idx + 1] = (y * 20) as u8;
                data[idx + 2] = ((x + y) * 5) as u8;
                data[idx + 3] = 0; // Verify crop forces alpha = 255
            }
        }
        let src = BgraBitmap {
            width: src_w,
            height: src_h,
            data,
            has_alpha_mask: true,
        };

        // Crop [2..6, 1..4] -> 4x3 sub-rect, clamped safely even if requested height overflows.
        let cropped = crop_bgra_rect(&src, 2, 1, 4, 10);
        assert_eq!(cropped.width, 4);
        assert_eq!(cropped.height, 5);
        assert!(!cropped.has_alpha_mask);
        assert_eq!(cropped.data.len(), 4 * 5 * 4);
        assert!(cropped.data.chunks_exact(4).all(|px| px[3] == 255));
        // Top-left pixel of crop corresponds to (2, 1) of src.
        assert_eq!(&cropped.data[0..4], &[20, 20, 15, 255]);
        // Bottom-right pixel of crop corresponds to (5, 5) of src.
        let br_idx = ((4 * 4 + 3) * 4) as usize;
        assert_eq!(&cropped.data[br_idx..br_idx + 4], &[50, 100, 50, 255]);

        // Out-of-bounds / empty crop returns a clone of src.
        let fallback = crop_bgra_rect(&src, 8, 0, 2, 2);
        assert_eq!(fallback.width, src.width);
        assert_eq!(fallback.height, src.height);
        assert_eq!(fallback.data, src.data);
    }

    #[test]
    fn test_composite_bgra_over_blends_icons_onto_wallpaper() {
        let base = BgraBitmap {
            width: 2,
            height: 2,
            data: vec![
                100, 100, 100, 255, // (0,0)
                200, 100, 50, 255, // (1,0)
                0, 0, 255, 255, // (0,1)
                40, 80, 120, 255, // (1,1)
            ],
            has_alpha_mask: false,
        };
        let overlay = BgraBitmap {
            width: 2,
            height: 2,
            data: vec![
                0, 0, 0, 0, // (0,0): fully transparent -> keeps base
                128, 0, 0, 128, // (1,0): semi-transparent premultiplied blue
                10, 20, 30, 255, // (0,1): fully opaque icon pixel
                255, 255, 255, 255, // (1,1): clamped <= 255
            ],
            has_alpha_mask: true,
        };

        let out = composite_bgra_over(&base, &overlay);
        assert_eq!(out.width, 2);
        assert_eq!(out.height, 2);
        assert!(!out.has_alpha_mask);
        assert!(out.data.chunks_exact(4).all(|px| px[3] == 255));

        // (0,0): unchanged base
        assert_eq!(&out.data[0..4], &[100, 100, 100, 255]);
        // (1,0): ov_b=128 + (200 * 127 + 127)/255 = 128 + 100 = 228; g=(100*127+127)/255=50; r=(50*127+127)/255=25
        assert_eq!(&out.data[4..8], &[228, 50, 25, 255]);
        // (0,1): opaque overlay replaces base
        assert_eq!(&out.data[8..12], &[10, 20, 30, 255]);
        // (1,1): clamped white
        assert_eq!(&out.data[12..16], &[255, 255, 255, 255]);

        // Gracefully nearest-samples when overlay dimensions differ slightly.
        let small_overlay = BgraBitmap {
            width: 1,
            height: 1,
            data: vec![10, 20, 30, 255],
            has_alpha_mask: true,
        };
        let scaled = composite_bgra_over(&base, &small_overlay);
        assert_eq!(scaled.width, 2);
        assert_eq!(scaled.height, 2);
        assert!(scaled
            .data
            .chunks_exact(4)
            .all(|px| px == [10, 20, 30, 255]));
    }

    #[test]
    fn test_is_non_occluding_overlay_style_filters_overlays_and_keeps_real_windows() {
        use windows::Win32::UI::WindowsAndMessaging::WS_EX_TOPMOST;

        // Click-through layered overlay
        assert!(is_non_occluding_overlay_style(
            WS_EX_TRANSPARENT.0 | WS_EX_LAYERED.0,
            "CustomOverlayClass"
        ));
        // Click-through DirectComposition overlay
        assert!(is_non_occluding_overlay_style(
            WS_EX_TRANSPARENT.0 | WS_EX_NOREDIRECTIONBITMAP.0,
            "CustomDCompOverlay"
        ));
        // Non-activating DirectComposition tool/HUD overlay
        assert!(is_non_occluding_overlay_style(
            WS_EX_NOREDIRECTIONBITMAP.0 | WS_EX_NOACTIVATE.0 | WS_EX_TOOLWINDOW.0,
            "HudWindowClass"
        ));

        // Known system shell / overlay classes (case-insensitive)
        assert!(is_non_occluding_overlay_style(0, "Shell_TrayWnd"));
        assert!(is_non_occluding_overlay_style(0, "shell_traywnd"));
        assert!(is_non_occluding_overlay_style(
            0,
            "Windows.UI.Core.CoreWindow"
        ));
        assert!(is_non_occluding_overlay_style(
            0,
            "WINDOWS.UI.CORE.COREWINDOW"
        ));
        assert!(is_non_occluding_overlay_style(0, "FlowStageOverlayClass"));
        assert!(is_non_occluding_overlay_style(0, "flowstageoverlayclass"));
        assert!(is_non_occluding_overlay_style(0, "WinFlowOverlayClass"));

        // Normal opaque windows and normal topmost windows must NOT be ignored
        assert!(!is_non_occluding_overlay_style(0, "Chrome_WidgetWin_1"));
        assert!(!is_non_occluding_overlay_style(
            WS_EX_TOPMOST.0,
            "Notepad"
        ));
        assert!(!is_non_occluding_overlay_style(
            WS_EX_TOPMOST.0 | WS_EX_LAYERED.0,
            "ApplicationFrameWindow"
        ));
        assert!(!is_non_occluding_overlay_style(
            WS_EX_NOREDIRECTIONBITMAP.0 | WS_EX_TOPMOST.0,
            "ApplicationFrameWindow"
        ));
    }

    #[test]
    fn test_rect_overlap_exceeds_sliver_boundaries() {
        let base = RectPx::new(0, 0, 100, 100);

        // Touching edges (0px overlap) -> false
        assert!(!rect_overlap_exceeds_sliver(
            base,
            RectPx::new(100, 0, 200, 100),
            2
        ));
        assert!(!rect_overlap_exceeds_sliver(
            base,
            RectPx::new(0, 100, 100, 200),
            2
        ));

        // 1px and 2px slivers -> false
        assert!(!rect_overlap_exceeds_sliver(
            base,
            RectPx::new(99, 0, 200, 100),
            2
        ));
        assert!(!rect_overlap_exceeds_sliver(
            base,
            RectPx::new(98, 0, 200, 100),
            2
        ));
        assert!(!rect_overlap_exceeds_sliver(
            base,
            RectPx::new(0, 98, 100, 200),
            2
        ));
        // Wide in X (50px) but only 2px tall -> false
        assert!(!rect_overlap_exceeds_sliver(
            base,
            RectPx::new(50, 98, 150, 200),
            2
        ));

        // 3px+ in both width and height -> true
        assert!(rect_overlap_exceeds_sliver(
            base,
            RectPx::new(97, 97, 200, 200),
            2
        ));
        assert!(rect_overlap_exceeds_sliver(
            base,
            RectPx::new(20, 20, 80, 80),
            2
        ));

        // Invalid rects -> false
        assert!(!rect_overlap_exceeds_sliver(
            RectPx::new(100, 0, 100, 100),
            base,
            2
        ));
        assert!(!rect_overlap_exceeds_sliver(
            base,
            RectPx::new(50, 50, 10, 90),
            2
        ));
    }

    #[test]
    fn test_is_hwnd_physically_unoccluded_on_monitor_rejects_invalid_inputs() {
        let valid_rect = RectPx::new(0, 0, 1920, 1080);
        let mon_rect = RectPx::new(0, 0, 1920, 1080);

        assert!(!is_hwnd_physically_unoccluded_on_monitor(
            HwndKey(0),
            valid_rect,
            Some(mon_rect),
            None
        ));
        assert!(!is_hwnd_physically_unoccluded_on_monitor(
            HwndKey(1),
            RectPx::new(100, 100, 100, 200),
            Some(mon_rect),
            None
        ));
        assert!(!is_hwnd_physically_unoccluded_on_monitor(
            HwndKey(1),
            RectPx::new(200, 100, 100, 200),
            None,
            None
        ));
    }

    #[test]
    fn test_is_rect_completely_covered_cases() {
        let full = RectPx::new(0, 0, 2560, 1528);

        // Unoccluded rect (empty occluders) -> false
        assert!(!is_rect_completely_covered(full, &[]));

        // Maximized background window with centered floating foreground window (WeChat over T3 Code) -> false
        let centered_floating = RectPx::new(500, 200, 2060, 1250);
        assert!(!is_rect_completely_covered(full, &[centered_floating]));

        // Single larger occluder completely containing rect -> true
        let larger = RectPx::new(-10, -10, 2600, 1600);
        assert!(is_rect_completely_covered(full, &[larger]));
        assert!(is_rect_completely_covered(full, &[full]));

        // Two side-by-side tiled occluders completely covering rect -> true
        let left_half = RectPx::new(0, 0, 1280, 1528);
        let right_half = RectPx::new(1280, 0, 2560, 1528);
        assert!(is_rect_completely_covered(full, &[left_half, right_half]));

        // Two side-by-side occluders leaving a 1px gap -> false
        let left_short = RectPx::new(0, 0, 1279, 1528);
        assert!(!is_rect_completely_covered(full, &[left_short, right_half]));

        // Four quadrant occluders completely covering rect -> true
        let q1 = RectPx::new(0, 0, 1280, 764);
        let q2 = RectPx::new(1280, 0, 2560, 764);
        let q3 = RectPx::new(0, 764, 1280, 1528);
        let q4 = RectPx::new(1280, 764, 2560, 1528);
        assert!(is_rect_completely_covered(full, &[q1, q2, q3, q4]));

        // Invalid/empty rect -> true
        assert!(is_rect_completely_covered(RectPx::new(100, 100, 100, 200), &[]));
        assert!(is_rect_completely_covered(RectPx::new(200, 100, 100, 200), &[]));
    }
}
