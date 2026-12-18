//! Transparent, click-through DirectComposition overlay.
//!
//! The overlay is a single topmost popup window covering the monitored desktop
//! bounds. Its swap chain is composed by DirectComposition straight into the DWM,
//! which keeps the whole animation path on the GPU: Desktop Duplication textures
//! are sampled directly by the shaders and nothing round-trips through the CPU.
//!
//! `WDA_EXCLUDEFROMCAPTURE` is applied on a best-effort basis so Desktop
//! Duplication never captures the overlay's own animation frames (which would
//! otherwise feed back into the next snapshot).

use crate::gpu::GpuContext;
use crate::types::{MonitorInfo, PointPx, RectPx};
use std::ffi::c_void;
use windows::core::{w, IUnknown, Interface, PCWSTR, Result};
use windows::Win32::Foundation::{
    BOOL, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, S_OK, WPARAM,
};
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Asynchronous, ID3D11Device, ID3D11DeviceContext, ID3D11DeviceContext1, ID3D11Query,
    ID3D11RenderTargetView, ID3D11Resource, ID3D11Texture2D, D3D11_QUERY_DESC, D3D11_QUERY_EVENT,
};
use windows::Win32::Graphics::DirectComposition::{
    DCompositionCreateDevice, IDCompositionDevice, IDCompositionScaleTransform, IDCompositionTarget,
    IDCompositionVisual, DCOMPOSITION_BITMAP_INTERPOLATION_MODE_LINEAR,
};
use windows::Win32::Graphics::Dwm::{
    DwmFlush, DwmGetCompositionTimingInfo, DwmSetWindowAttribute, DWMNCRP_DISABLED,
    DWMWA_EXCLUDED_FROM_PEEK, DWMWA_NCRENDERING_POLICY, DWMWA_TRANSITIONS_FORCEDISABLED,
    DWM_TIMING_INFO,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_PREMULTIPLIED, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    IDXGIFactory2, IDXGIOutput, IDXGIOutput1, IDXGISwapChain, IDXGISwapChain1, DXGI_PRESENT,
    DXGI_PRESENT_PARAMETERS, DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_CHAIN_FLAG,
    DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL, DXGI_USAGE_RENDER_TARGET_OUTPUT,
};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromPoint, HBRUSH, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, FindWindowW, GetWindowLongPtrW, IsIconic, IsWindow,
    IsWindowVisible, RegisterClassW, SetWindowDisplayAffinity, SetWindowPos, ShowWindow,
    GWL_EXSTYLE, HCURSOR, HICON, HMENU, HTTRANSPARENT, HWND_NOTOPMOST, HWND_TOPMOST,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW, SW_HIDE,
    WDA_EXCLUDEFROMCAPTURE, WM_NCHITTEST, WNDCLASSW, WNDCLASS_STYLES, WS_EX_LAYERED,
    WS_EX_NOACTIVATE, WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_EX_TRANSPARENT, WS_POPUP,
};

const OVERLAY_CLASS: &str = "WinFlowOverlayClass";
const OVERLAY_TITLE: &str = "WinFlow Overlay";

/// UTF-16, NUL terminated, for the duration of a single Win32 call.
fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Compute the safe overlay window rectangle for `monitor_rect`.
///
/// Uses the monitor's work area (`rcWork`) clamped inside `monitor_rect` so the
/// overlay never covers the Windows taskbar. If `work` still covers the entire
/// monitor rectangle (for example, auto-hide taskbar where `rcWork == rcMonitor`,
/// or if `GetMonitorInfoW` fails), the bottom edge is inset by 1px so the
/// overlay window never equals `rcMonitor` and never triggers Windows Explorer's
/// fullscreen taskbar demotion heuristic.
pub fn compute_overlay_rect(monitor_rect: RectPx) -> RectPx {
    let center = monitor_rect.center();
    let mut work = monitor_rect;
    let mut mi_monitor: Option<RectPx> = None;

    unsafe {
        let hmon = MonitorFromPoint(
            POINT {
                x: center.x,
                y: center.y,
            },
            MONITOR_DEFAULTTONEAREST,
        );
        if !hmon.is_invalid() {
            let mut mi = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            if GetMonitorInfoW(hmon, &mut mi).as_bool() {
                mi_monitor = Some(RectPx::new(
                    mi.rcMonitor.left,
                    mi.rcMonitor.top,
                    mi.rcMonitor.right,
                    mi.rcMonitor.bottom,
                ));
                let clamped = RectPx::new(
                    mi.rcWork.left.max(monitor_rect.left),
                    mi.rcWork.top.max(monitor_rect.top),
                    mi.rcWork.right.min(monitor_rect.right),
                    mi.rcWork.bottom.min(monitor_rect.bottom),
                );
                if clamped.width() >= 1 && clamped.height() >= 1 {
                    work = clamped;
                }
            }
        }
    }

    let covers_monitor_rect = work.left <= monitor_rect.left
        && work.top <= monitor_rect.top
        && work.right >= monitor_rect.right
        && work.bottom >= monitor_rect.bottom;
    let covers_rc_monitor = mi_monitor.is_some_and(|rc_mon| {
        work.left <= rc_mon.left
            && work.top <= rc_mon.top
            && work.right >= rc_mon.right
            && work.bottom >= rc_mon.bottom
    });

    if covers_monitor_rect || covers_rc_monitor {
        let target_bottom = mi_monitor.map_or(monitor_rect.bottom, |rc| {
            monitor_rect.bottom.min(rc.bottom)
        });
        if target_bottom - 1 > work.top {
            work.bottom = target_bottom - 1;
        } else if work.height() > 1 {
            work.bottom -= 1;
        } else if work.width() > 1 {
            work.right -= 1;
        }
    }

    work.right = work.right.max(work.left + 1);
    work.bottom = work.bottom.max(work.top + 1);
    work
}

unsafe extern "system" fn overlay_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_NCHITTEST {
        return LRESULT(HTTRANSPARENT as isize);
    }
    // The overlay is intentionally inert: no input, no painting, no state.
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

/// Register the overlay window class (idempotent) and create the click-through,
/// topmost, non-activating popup covering `compute_overlay_rect(monitor.rect)`.
///
/// The window starts hidden (without `WS_VISIBLE`) and should only be shown
/// during active animations via `show_overlay_below_taskbar`.
///
/// When `exclude_from_capture` is true (normal production mode), applies
/// `WDA_EXCLUDEFROMCAPTURE` so Desktop Duplication never captures the overlay.
/// Pass `false` (`--allow-capture`) when screen-recording demos/tests.
///
/// Returns `(overlay_hwnd, exclude_from_capture_active)`.
pub fn create_overlay_hwnd(
    monitor: MonitorInfo,
    exclude_from_capture: bool,
) -> Result<(HWND, bool)> {
    let overlay_rect = compute_overlay_rect(monitor.rect);

    unsafe {
        let hinstance = HINSTANCE(GetModuleHandleW(None::<&PCWSTR>)?.0);
        let class_name = wide(OVERLAY_CLASS);
        let title = wide(OVERLAY_TITLE);

        let wc = WNDCLASSW {
            style: WNDCLASS_STYLES(0),
            lpfnWndProc: Some(overlay_wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinstance,
            hIcon: HICON(std::ptr::null_mut()),
            hCursor: HCURSOR(std::ptr::null_mut()),
            hbrBackground: HBRUSH(std::ptr::null_mut()),
            lpszMenuName: PCWSTR::null(),
            lpszClassName: PCWSTR::from_raw(class_name.as_ptr()),
        };

        // A second registration for the same name fails harmlessly; CreateWindowExW
        // below is the real success check.
        let _ = RegisterClassW(&wc);

        // No redirection bitmap (DComp owns the surface), layered + transparent so
        // Windows skips this window for ALL cross-process mouse hit-testing (without
        // WS_EX_LAYERED, WS_EX_TRANSPARENT is same-thread only and steals WM_LBUTTONUP
        // from WinUI/XAML titlebars like Windows Terminal), tool window so it stays out
        // of the taskbar / Alt+Tab, topmost so it floats above every normal app.
        let ex_style = WS_EX_NOREDIRECTIONBITMAP
            | WS_EX_LAYERED
            | WS_EX_TRANSPARENT
            | WS_EX_TOOLWINDOW
            | WS_EX_TOPMOST
            | WS_EX_NOACTIVATE;

        let hwnd = CreateWindowExW(
            ex_style,
            PCWSTR::from_raw(class_name.as_ptr()),
            PCWSTR::from_raw(title.as_ptr()),
            WS_POPUP,
            overlay_rect.left,
            overlay_rect.top,
            overlay_rect.width(),
            overlay_rect.height(),
            HWND::default(),
            HMENU::default(),
            hinstance,
            None,
        )?;

        // Disable DWM non-client rendering/shadows, DWM show/hide fade transitions,
        // and Aero Peek participation (best-effort; ignore non-fatal errors).
        let ncrp = DWMNCRP_DISABLED;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_NCRENDERING_POLICY,
            &ncrp as *const _ as *const c_void,
            std::mem::size_of_val(&ncrp) as u32,
        );
        let disable_transitions = BOOL(1);
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_TRANSITIONS_FORCEDISABLED,
            &disable_transitions as *const _ as *const c_void,
            std::mem::size_of_val(&disable_transitions) as u32,
        );
        let exclude_from_peek = BOOL(1);
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_EXCLUDED_FROM_PEEK,
            &exclude_from_peek as *const _ as *const c_void,
            std::mem::size_of_val(&exclude_from_peek) as u32,
        );

        // Keep the animation out of Desktop Duplication / PrintScreen in normal mode
        // so captured snapshots never contain the overlay that is drawing them.
        let mut exclude_from_capture_active = false;
        if exclude_from_capture {
            match SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE) {
                Ok(()) => {
                    exclude_from_capture_active = true;
                }
                Err(err) => {
                    // Older builds or unusual drivers may reject the affinity; the overlay
                    // still renders, so this is logged rather than treated as fatal.
                    eprintln!(
                        "winflow: SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE) failed: {err}"
                    );
                }
            }
        }

        Ok((hwnd, exclude_from_capture_active))
    }
}

/// Returns `(hwnd, is_topmost)` if `Shell_TrayWnd` exists and is visible.
unsafe fn find_visible_taskbar() -> Option<(HWND, bool)> {
    let tray = FindWindowW(w!("Shell_TrayWnd"), None::<&PCWSTR>).ok()?;
    if tray.is_invalid() || !IsWindowVisible(tray).as_bool() {
        return None;
    }
    let is_topmost = (GetWindowLongPtrW(tray, GWL_EXSTYLE) & WS_EX_TOPMOST.0 as isize) != 0;
    Some((tray, is_topmost))
}

/// Ensure `overlay_hwnd` sits in the topmost Z-order band (`want_topmost == true`) or the
/// normal non-topmost band (`want_topmost == false`) without activating or changing visibility.
unsafe fn ensure_overlay_topmost_band(overlay_hwnd: HWND, want_topmost: bool) {
    let is_topmost =
        (GetWindowLongPtrW(overlay_hwnd, GWL_EXSTYLE) & WS_EX_TOPMOST.0 as isize) != 0;
    if is_topmost != want_topmost {
        let band = if want_topmost {
            HWND_TOPMOST
        } else {
            HWND_NOTOPMOST
        };
        let _ = SetWindowPos(
            overlay_hwnd,
            band,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );
    }
}

/// Show `overlay_hwnd` at `overlay_rect`, inserted strictly below `Shell_TrayWnd`
/// inside the topmost Z-order band whenever the taskbar is visible and topmost.
/// Must be called on the UI thread that owns `overlay_hwnd`.
pub fn show_overlay_below_taskbar(overlay_hwnd: HWND, overlay_rect: RectPx) {
    if overlay_hwnd.is_invalid() {
        return;
    }
    unsafe {
        ensure_overlay_topmost_band(overlay_hwnd, true);
        let insert_after = match find_visible_taskbar() {
            Some((tray, true)) => tray,
            _ => HWND_TOPMOST,
        };
        let _ = SetWindowPos(
            overlay_hwnd,
            insert_after,
            overlay_rect.left,
            overlay_rect.top,
            overlay_rect.width(),
            overlay_rect.height(),
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
    }
}

/// Show `overlay_hwnd` at `overlay_rect` positioned strictly BELOW `below_hwnd` in Z-order,
/// so a background window's Genie minimize animation plays behind foreground overlapping
/// windows with their live content, rounded corners, and native drop shadows intact.
///
/// Falls back to [`show_overlay_below_taskbar`] if `below_hwnd` is no longer valid/visible.
/// Must be called on the UI thread that owns `overlay_hwnd`.
pub fn show_overlay_below_window(overlay_hwnd: HWND, overlay_rect: RectPx, below_hwnd: HWND) {
    if overlay_hwnd.is_invalid() {
        return;
    }
    unsafe {
        if below_hwnd.is_invalid()
            || below_hwnd == overlay_hwnd
            || !IsWindow(below_hwnd).as_bool()
            || !IsWindowVisible(below_hwnd).as_bool()
            || IsIconic(below_hwnd).as_bool()
        {
            show_overlay_below_taskbar(overlay_hwnd, overlay_rect);
            return;
        }
        let below_is_topmost =
            (GetWindowLongPtrW(below_hwnd, GWL_EXSTYLE) & WS_EX_TOPMOST.0 as isize) != 0;
        ensure_overlay_topmost_band(overlay_hwnd, below_is_topmost);
        let _ = SetWindowPos(
            overlay_hwnd,
            below_hwnd,
            overlay_rect.left,
            overlay_rect.top,
            overlay_rect.width(),
            overlay_rect.height(),
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
    }
}

/// Hide `overlay_hwnd` cleanly without destroying it.
/// Must be called on the UI thread that owns `overlay_hwnd`.
pub fn hide_overlay(overlay_hwnd: HWND) {
    if overlay_hwnd.is_invalid() {
        return;
    }
    unsafe {
        let _ = ShowWindow(overlay_hwnd, SW_HIDE);
    }
}

/// Reposition and resize `overlay_hwnd` to `overlay_rect` without accidentally
/// showing a hidden overlay. When `keep_visible` is true, also maintains Z-order
/// strictly below `Shell_TrayWnd` if the taskbar is topmost.
/// Must be called on the UI thread that owns `overlay_hwnd`.
pub fn sync_overlay_bounds(overlay_hwnd: HWND, overlay_rect: RectPx, keep_visible: bool) {
    if overlay_hwnd.is_invalid() {
        return;
    }
    unsafe {
        if keep_visible {
            let insert_after = match find_visible_taskbar() {
                Some((tray, true)) => tray,
                _ => HWND_TOPMOST,
            };
            let _ = SetWindowPos(
                overlay_hwnd,
                insert_after,
                overlay_rect.left,
                overlay_rect.top,
                overlay_rect.width(),
                overlay_rect.height(),
                SWP_NOACTIVATE,
            );
        } else {
            let _ = SetWindowPos(
                overlay_hwnd,
                HWND::default(),
                overlay_rect.left,
                overlay_rect.top,
                overlay_rect.width(),
                overlay_rect.height(),
                SWP_NOACTIVATE | SWP_NOZORDER,
            );
        }
    }
}

/// Restore `Shell_TrayWnd` to `HWND_TOPMOST` if it is visible yet missing
/// `WS_EX_TOPMOST` (e.g., left demoted by an earlier run), unless a fullscreen
/// application is currently active.
pub fn restore_taskbar_topmost_if_demoted(fullscreen_active: bool) {
    if fullscreen_active {
        return;
    }
    unsafe {
        if let Some((tray, false)) = find_visible_taskbar() {
            let _ = SetWindowPos(
                tray,
                HWND_TOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
        }
    }
}

/// Snapshot of DWM's composition frame & refresh counters used at Restore boundaries
/// to verify that a committed static frame has actually been displayed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DwmTimingSnapshot {
    pub refresh_count: u64,
    pub frame_submitted: u64,
    pub frame_displayed: u64,
}

/// Dual-visual DirectComposition overlay for the work-area overlay.
///
/// Owns two independent `FLIP_SEQUENTIAL` swap chains under a single `dcomp_root`:
/// - `hold_visual` (bottom): holds pre-captured App snapshots so new holds appear
///   behind active animations without discarding or stalling them.
/// - `anim_visual` (top): renders active animations in front of `hold_visual`.
///
/// Both swap chains use `Flags: 0` and pace strictly with `Present(0)` +
/// `Commit()` + `DwmFlush()` so zero frame backlog ever accumulates.
pub struct DirectCompOverlay {
    hold_swap_chain: IDXGISwapChain,
    hold_swap_chain1: IDXGISwapChain1,
    anim_swap_chain: IDXGISwapChain,
    anim_swap_chain1: IDXGISwapChain1,
    dcomp_device: IDCompositionDevice,
    _dcomp_target: IDCompositionTarget,
    dcomp_root: IDCompositionVisual,
    hold_visual: IDCompositionVisual,
    anim_visual: IDCompositionVisual,
    anim_scale: IDCompositionScaleTransform,
    gpu_fence_query: Option<ID3D11Query>,
    hold_attached: bool,
    hold_rtv: Option<ID3D11RenderTargetView>,
    anim_rtv: Option<ID3D11RenderTargetView>,
    rect: RectPx,
    width: u32,
    height: u32,
    anim_width: u32,
    anim_height: u32,
    is_shrunk_idle: bool,
}

fn compute_anim_size(width: u32, height: u32) -> (u32, u32) {
    // Scale only the transient motion surface to 1/2 resolution on >1200p displays
    // so DWM composition bandwidth drops 4x while the static hold layer stays native.
    if (width as u64) * (height as u64) > 2_304_000 {
        ((width / 2).max(1), (height / 2).max(1))
    } else {
        (width.max(1), height.max(1))
    }
}

fn scale_dirty_to_anim(
    dirty: Option<RectPx>,
    full_w: u32,
    full_h: u32,
    anim_w: u32,
    anim_h: u32,
) -> Option<RectPx> {
    let r = dirty?;
    if full_w == 0 || full_h == 0 || (anim_w == full_w && anim_h == full_h) {
        return Some(r);
    }
    let fw = full_w as i32;
    let fh = full_h as i32;
    let aw = anim_w as i32;
    let ah = anim_h as i32;
    let l = (((r.left - 2).clamp(0, fw)) * aw) / fw;
    let t = (((r.top - 2).clamp(0, fh)) * ah) / fh;
    let ri = (((r.right + 2).clamp(0, fw) * aw + fw - 1) / fw + 1).clamp(l, aw);
    let bo = (((r.bottom + 2).clamp(0, fh) * ah + fh - 1) / fh + 1).clamp(t, ah);
    Some(RectPx::new(l, t, ri, bo))
}

impl DirectCompOverlay {
    pub fn new(gpu: &GpuContext, hwnd: HWND) -> Result<Self> {
        let rect = compute_overlay_rect(gpu.monitor.rect);
        let width = rect.width().max(1) as u32;
        let height = rect.height().max(1) as u32;
        let (anim_width, anim_height) = compute_anim_size(width, height);

        unsafe {
            let factory: IDXGIFactory2 = gpu.factory.cast()?;

            let hold_desc = DXGI_SWAP_CHAIN_DESC1 {
                Width: width,
                Height: height,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                Stereo: BOOL(0),
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2,
                Scaling: DXGI_SCALING_STRETCH,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
                // Premultiplied so DWM composites the transparent regions correctly.
                AlphaMode: DXGI_ALPHA_MODE_PREMULTIPLIED,
                Flags: 0,
            };
            let anim_desc = DXGI_SWAP_CHAIN_DESC1 {
                Width: anim_width,
                Height: anim_height,
                BufferCount: 3,
                ..hold_desc
            };

            let hold_swap_chain1 = factory.CreateSwapChainForComposition(
                &gpu.dxgi_device,
                &hold_desc,
                None::<&IDXGIOutput>,
            )?;
            let anim_swap_chain1 = factory.CreateSwapChainForComposition(
                &gpu.dxgi_device,
                &anim_desc,
                None::<&IDXGIOutput>,
            )?;

            let hold_swap_chain: IDXGISwapChain = hold_swap_chain1.cast()?;
            let anim_swap_chain: IDXGISwapChain = anim_swap_chain1.cast()?;

            let dcomp_device: IDCompositionDevice = DCompositionCreateDevice(&gpu.dxgi_device)?;
            let dcomp_target = dcomp_device.CreateTargetForHwnd(hwnd, BOOL(1))?;
            let dcomp_root = dcomp_device.CreateVisual()?;
            let hold_visual = dcomp_device.CreateVisual()?;
            let anim_visual = dcomp_device.CreateVisual()?;

            let hold_content: IUnknown = hold_swap_chain1.cast()?;
            hold_visual.SetContent(&hold_content)?;
            let anim_content: IUnknown = anim_swap_chain1.cast()?;
            anim_visual.SetContent(&anim_content)?;
            let anim_scale = dcomp_device.CreateScaleTransform()?;
            let _ = anim_scale.SetCenterX2(0.0);
            let _ = anim_scale.SetCenterY2(0.0);
            let _ = anim_scale.SetScaleX2(width as f32 / anim_width as f32);
            let _ = anim_scale.SetScaleY2(height as f32 / anim_height as f32);
            anim_visual.SetTransform(&anim_scale)?;
            anim_visual.SetBitmapInterpolationMode(DCOMPOSITION_BITMAP_INTERPOLATION_MODE_LINEAR)?;

            // Start with only anim_visual attached so DWM never composites a second
            // full-screen premultiplied layer when no hold frame is active.
            dcomp_root.AddVisual(&anim_visual, BOOL(0), None)?;
            dcomp_target.SetRoot(&dcomp_root)?;

            let hold_rtv = create_backbuffer_rtv(&gpu.device, &hold_swap_chain)?;
            let anim_rtv = create_backbuffer_rtv(&gpu.device, &anim_swap_chain)?;

            let mut gpu_fence_query: Option<ID3D11Query> = None;
            let qdesc = D3D11_QUERY_DESC {
                Query: D3D11_QUERY_EVENT,
                MiscFlags: 0,
            };
            let _ = gpu.device.CreateQuery(&qdesc, Some(&mut gpu_fence_query));

            // Prime all backbuffers of both FLIP_SEQUENTIAL swap chains so subsequent
            // `Present1(..., dirty_rect)` calls never hit uninitialized buffers.
            for _ in 0..2 {
                gpu.context
                    .ClearRenderTargetView(&hold_rtv, &[0.0, 0.0, 0.0, 0.0]);
                hold_swap_chain.Present(0, DXGI_PRESENT(0)).ok()?;
            }
            for _ in 0..3 {
                gpu.context
                    .ClearRenderTargetView(&anim_rtv, &[0.0, 0.0, 0.0, 0.0]);
                anim_swap_chain.Present(0, DXGI_PRESENT(0)).ok()?;
            }
            dcomp_device.Commit()?;

            Ok(Self {
                hold_swap_chain,
                hold_swap_chain1,
                anim_swap_chain,
                anim_swap_chain1,
                dcomp_device,
                _dcomp_target: dcomp_target,
                dcomp_root,
                hold_visual,
                anim_visual,
                anim_scale,
                gpu_fence_query,
                hold_attached: false,
                hold_rtv: Some(hold_rtv),
                anim_rtv: Some(anim_rtv),
                rect,
                width,
                height,
                anim_width,
                anim_height,
                is_shrunk_idle: false,
            })
        }
    }

    pub fn hold_rtv(&self) -> &ID3D11RenderTargetView {
        self.hold_rtv
            .as_ref()
            .expect("DirectCompOverlay hold render target view missing after construction")
    }

    pub fn anim_rtv(&self) -> &ID3D11RenderTargetView {
        self.anim_rtv
            .as_ref()
            .expect("DirectCompOverlay anim render target view missing after construction")
    }

    #[allow(dead_code)]
    pub fn rect(&self) -> RectPx {
        self.rect
    }

    pub fn origin(&self) -> PointPx {
        PointPx {
            x: self.rect.left,
            y: self.rect.top,
        }
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    pub fn anim_width(&self) -> u32 {
        self.anim_width
    }

    pub fn anim_height(&self) -> u32 {
        self.anim_height
    }

    pub fn anim_dirty_rect(&self, dirty: Option<RectPx>) -> Option<RectPx> {
        scale_dirty_to_anim(dirty, self.width, self.height, self.anim_width, self.anim_height)
    }

    /// Clear the hold visual swap chain to fully transparent black.
    pub fn clear_hold_transparent(&self, ctx: &ID3D11DeviceContext) {
        unsafe {
            ctx.ClearRenderTargetView(self.hold_rtv(), &[0.0, 0.0, 0.0, 0.0]);
        }
    }

    /// Clear `dirty` region (or full RTV when `None`) on the hold swap chain.
    pub fn clear_hold_dirty(&self, ctx: &ID3D11DeviceContext, dirty: Option<RectPx>) {
        clear_rtv_dirty_rect(ctx, self.hold_rtv(), self.width, self.height, dirty);
    }

    /// Clear the animation visual swap chain to fully transparent black.
    pub fn clear_anim_transparent(&self, ctx: &ID3D11DeviceContext) {
        unsafe {
            ctx.ClearRenderTargetView(self.anim_rtv(), &[0.0, 0.0, 0.0, 0.0]);
        }
    }

    /// Clear `dirty` region (or full RTV when `None`) on the animation swap chain.
    pub fn clear_anim_dirty(&self, ctx: &ID3D11DeviceContext, dirty: Option<RectPx>) {
        let scaled = self.anim_dirty_rect(dirty);
        clear_rtv_dirty_rect(ctx, self.anim_rtv(), self.anim_width, self.anim_height, scaled);
    }

    /// Immediate (`SyncInterval = 0`) present of the hold swap chain.
    pub fn present_hold_immediate(&self) -> Result<()> {
        self.present_hold_dirty(None)
    }

    /// Immediate (`SyncInterval = 0`) present of the hold swap chain with optional dirty rect.
    pub fn present_hold_dirty(&self, dirty: Option<RectPx>) -> Result<()> {
        present_sc_dirty(&self.hold_swap_chain, &self.hold_swap_chain1, self.width, self.height, dirty)
    }

    /// Immediate (`SyncInterval = 0`) present of the animation swap chain.
    pub fn present_anim_immediate(&self) -> Result<()> {
        present_sc_dirty(
            &self.anim_swap_chain,
            &self.anim_swap_chain1,
            self.anim_width,
            self.anim_height,
            None,
        )
    }

    /// Immediate (`SyncInterval = 0`) present of the animation swap chain with optional dirty rect.
    pub fn present_anim_dirty(&self, dirty: Option<RectPx>) -> Result<()> {
        let scaled = self.anim_dirty_rect(dirty);
        present_sc_dirty(
            &self.anim_swap_chain,
            &self.anim_swap_chain1,
            self.anim_width,
            self.anim_height,
            scaled,
        )
    }

    /// Attach or detach `hold_visual` beneath `anim_visual`, returning `true` when
    /// the visual tree changed (caller can avoid redundant per-frame `Commit()` calls).
    pub fn set_hold_visual_active(&mut self, active: bool) -> bool {
        if self.hold_attached == active {
            return false;
        }
        unsafe {
            let res = if active {
                // Insert hold_visual strictly below anim_visual.
                self.dcomp_root
                    .AddVisual(&self.hold_visual, BOOL(0), Some(&self.anim_visual))
            } else {
                self.dcomp_root.RemoveVisual(&self.hold_visual)
            };
            if res.is_ok() {
                self.hold_attached = active;
                return true;
            }
        }
        false
    }

    /// Atomically commit pending DirectComposition updates for both visuals.
    pub fn commit(&self) -> Result<()> {
        unsafe {
            self.dcomp_device.Commit()?;
        }
        Ok(())
    }

    /// Block until DirectComposition finishes latching the committed visual tree onto DWM.
    pub fn wait_for_commit_completion(&self) {
        unsafe {
            let _ = self.dcomp_device.WaitForCommitCompletion();
        }
    }

    /// Boundary GPU completion barrier: wait until all preceding D3D11 draw/clear
    /// commands have finished executing on the GPU so swap-chain surfaces are ready
    /// before `Present1` and visual-tree `Commit()` handoff. Never called per frame.
    pub fn wait_for_gpu_ready(&self, ctx: &ID3D11DeviceContext) {
        unsafe {
            if let Some(query) = self.gpu_fence_query.as_ref() {
                let q_async: &ID3D11Asynchronous = query;
                ctx.End(q_async);
                ctx.Flush();
                let deadline =
                    std::time::Instant::now() + std::time::Duration::from_millis(32);
                loop {
                    let mut done = BOOL(0);
                    let hr = (Interface::vtable(ctx).GetData)(
                        ctx.as_raw(),
                        q_async.as_raw(),
                        (&mut done as *mut BOOL).cast(),
                        std::mem::size_of::<BOOL>() as u32,
                        windows::Win32::Graphics::Direct3D11::D3D11_ASYNC_GETDATA_DONOTFLUSH.0 as u32,
                    );
                    if (hr == S_OK && done.as_bool()) || hr.is_err() {
                        break;
                    }
                    if std::time::Instant::now() >= deadline {
                        break;
                    }
                    std::thread::yield_now();
                }
            } else {
                ctx.Flush();
            }
        }
    }

    /// Query DWM's current composition timing counters (`cRefresh`, `cFrameSubmitted`,
    /// `cFrameDisplayed`) for the desktop output.
    pub fn dwm_timing_snapshot() -> Option<DwmTimingSnapshot> {
        unsafe {
            let mut info = DWM_TIMING_INFO {
                cbSize: std::mem::size_of::<DWM_TIMING_INFO>() as u32,
                ..Default::default()
            };
            DwmGetCompositionTimingInfo(HWND::default(), &mut info).ok()?;
            Some(DwmTimingSnapshot {
                refresh_count: info.cRefresh,
                frame_submitted: info.cFrameSubmitted,
                frame_displayed: info.cFrameDisplayed,
            })
        }
    }

    /// Pace strictly to one DWM composition cycle; sleeps 8ms if `DwmFlush` fails
    /// so the GPU thread never busy-spins when DWM is temporarily unavailable.
    pub fn wait_for_dwm_flush() {
        let flushed = unsafe { DwmFlush() };
        if flushed.is_err() {
            std::thread::sleep(std::time::Duration::from_millis(8));
        }
    }

    /// Pace the active animation loop directly to the primary output's hardware VBlank
    /// (`IDXGIOutput::WaitForVBlank`) so Intel UHD hybrid-GPU DWM software wakeup jitter
    /// (`3.2ms + 7.9ms` beat) never collapses two frames into one compositor cycle.
    /// Falls back to `wait_for_dwm_flush()` if `WaitForVBlank` fails.
    pub fn wait_for_vblank(output: &IDXGIOutput1) {
        if unsafe { output.WaitForVBlank() }.is_err() {
            Self::wait_for_dwm_flush();
        }
    }

    /// Recreate both swap chains' buffers after a resolution / display change.
    pub fn resize(&mut self, gpu: &GpuContext, overlay_rect: RectPx) -> Result<()> {
        let width = overlay_rect.width().max(0) as u32;
        let height = overlay_rect.height().max(0) as u32;
        if width == 0 || height == 0 {
            return Ok(());
        }
        let (anim_width, anim_height) = compute_anim_size(width, height);

        unsafe {
            // Every reference to the back buffers must be released before
            // ResizeBuffers on flip-model swap chains.
            self.hold_rtv = None;
            self.anim_rtv = None;

            self.hold_swap_chain.ResizeBuffers(
                2,
                width,
                height,
                DXGI_FORMAT_B8G8R8A8_UNORM,
                DXGI_SWAP_CHAIN_FLAG(0),
            )?;
            self.anim_swap_chain.ResizeBuffers(
                3,
                anim_width,
                anim_height,
                DXGI_FORMAT_B8G8R8A8_UNORM,
                DXGI_SWAP_CHAIN_FLAG(0),
            )?;

            self.hold_rtv = Some(create_backbuffer_rtv(&gpu.device, &self.hold_swap_chain)?);
            self.anim_rtv = Some(create_backbuffer_rtv(&gpu.device, &self.anim_swap_chain)?);
            self.rect = overlay_rect;
            self.width = width;
            self.height = height;
            self.anim_width = anim_width;
            self.anim_height = anim_height;
            let _ = self.anim_scale.SetScaleX2(width as f32 / anim_width as f32);
            let _ = self.anim_scale.SetScaleY2(height as f32 / anim_height as f32);
            self.is_shrunk_idle = false;

            // Prime all backbuffers after ResizeBuffers before any dirty-rect Present1.
            for _ in 0..2 {
                self.clear_hold_transparent(&gpu.context);
                self.present_hold_immediate()?;
            }
            for _ in 0..3 {
                self.clear_anim_transparent(&gpu.context);
                self.present_anim_immediate()?;
            }
            self.wait_for_gpu_ready(&gpu.context);
            self.commit()?;
        }

        Ok(())
    }

    /// Shrink both swap chains to 1x1 while idle so hybrid-GPU systems reclaim ~60 MB of
    /// shared system memory without destroying the DirectComposition visual tree.
    pub fn shrink_for_idle(&mut self, gpu: &GpuContext) {
        if self.is_shrunk_idle {
            return;
        }
        unsafe {
            gpu.context.ClearState();
            gpu.context.Flush();
            self.hold_rtv = None;
            self.anim_rtv = None;

            let resized_hold = self
                .hold_swap_chain
                .ResizeBuffers(
                    2,
                    1,
                    1,
                    DXGI_FORMAT_B8G8R8A8_UNORM,
                    DXGI_SWAP_CHAIN_FLAG(0),
                )
                .is_ok();
            let resized_anim = self
                .anim_swap_chain
                .ResizeBuffers(
                    3,
                    1,
                    1,
                    DXGI_FORMAT_B8G8R8A8_UNORM,
                    DXGI_SWAP_CHAIN_FLAG(0),
                )
                .is_ok();

            if resized_hold {
                if let Ok(rtv) = create_backbuffer_rtv(&gpu.device, &self.hold_swap_chain) {
                    gpu.context
                        .ClearRenderTargetView(&rtv, &[0.0, 0.0, 0.0, 0.0]);
                    let _ = self.hold_swap_chain.Present(0, DXGI_PRESENT(0));
                    self.hold_rtv = Some(rtv);
                }
            }
            if resized_anim {
                if let Ok(rtv) = create_backbuffer_rtv(&gpu.device, &self.anim_swap_chain) {
                    gpu.context
                        .ClearRenderTargetView(&rtv, &[0.0, 0.0, 0.0, 0.0]);
                    let _ = self.anim_swap_chain.Present(0, DXGI_PRESENT(0));
                    self.anim_rtv = Some(rtv);
                }
            }

            if resized_hold && resized_anim {
                let _ = self.dcomp_device.Commit();
                self.is_shrunk_idle = true;
            } else {
                // Recover back to full size if partial resize failed.
                let _ = self.resize(gpu, self.rect);
            }
        }
    }

    /// Restore both swap chains from 1x1 idle buffers back to full overlay size before
    /// rendering an animation or pre-hold frame.
    pub fn ensure_full_size(&mut self, gpu: &GpuContext) -> Result<bool> {
        if !self.is_shrunk_idle {
            return Ok(false);
        }
        self.resize(gpu, self.rect)?;
        Ok(true)
    }
}

impl Drop for DirectCompOverlay {
    fn drop(&mut self) {
        // Drop GPU references first so both swap chains can be torn down cleanly.
        self.hold_rtv = None;
        self.anim_rtv = None;
    }
}

/// Create the render target view for swap chain buffer 0.
unsafe fn create_backbuffer_rtv(
    device: &ID3D11Device,
    swap_chain: &IDXGISwapChain,
) -> Result<ID3D11RenderTargetView> {
    let backbuffer: ID3D11Texture2D = swap_chain.GetBuffer(0)?;
    let resource: ID3D11Resource = backbuffer.cast()?;

    let mut rtv: Option<ID3D11RenderTargetView> = None;
    device.CreateRenderTargetView(&resource, None, Some(&mut rtv))?;

    rtv.ok_or_else(windows::core::Error::from_win32)
}

pub(crate) fn clear_rtv_dirty_rect(
    ctx: &ID3D11DeviceContext,
    rtv: &ID3D11RenderTargetView,
    width: u32,
    height: u32,
    dirty: Option<RectPx>,
) {
    unsafe {
        if let Some(r) = dirty {
            let left = r.left.clamp(0, width as i32);
            let top = r.top.clamp(0, height as i32);
            let right = r.right.clamp(left, width as i32);
            let bottom = r.bottom.clamp(top, height as i32);
            // Leave a full-surface or >=50%-area erase on the driver's CCS fast-clear path.
            let area = (right - left) as u64 * (bottom - top) as u64;
            let full_area = (width as u64) * (height as u64);
            if right > left && bottom > top && area * 2 < full_area {
                if let Ok(ctx1) = ctx.cast::<ID3D11DeviceContext1>() {
                    let rects = [RECT {
                        left,
                        top,
                        right,
                        bottom,
                    }];
                    let _ = ctx1.ClearView(rtv, &[0.0, 0.0, 0.0, 0.0], Some(&rects));
                    return;
                }
            }
        }
        ctx.ClearRenderTargetView(rtv, &[0.0, 0.0, 0.0, 0.0]);
    }
}

fn present_sc_dirty(
    swap_chain: &IDXGISwapChain,
    swap_chain1: &IDXGISwapChain1,
    width: u32,
    height: u32,
    dirty: Option<RectPx>,
) -> Result<()> {
    unsafe {
        if let Some(r) = dirty {
            let max_w = width as i32;
            let max_h = height as i32;
            let left = r.left.clamp(0, max_w);
            let top = r.top.clamp(0, max_h);
            let right = r.right.clamp(left, max_w);
            let bottom = r.bottom.clamp(top, max_h);
            let w = right - left;
            let h = bottom - top;
            if w > 0 && h > 0 && (w < max_w || h < max_h) {
                let mut dirty_rect = RECT {
                    left,
                    top,
                    right,
                    bottom,
                };
                let params = DXGI_PRESENT_PARAMETERS {
                    DirtyRectsCount: 1,
                    pDirtyRects: &mut dirty_rect,
                    pScrollRect: std::ptr::null_mut(),
                    pScrollOffset: std::ptr::null_mut(),
                };
                if swap_chain1.Present1(0, DXGI_PRESENT(0), &params).is_ok() {
                    return Ok(());
                }
            }
        }
        swap_chain.Present(0, DXGI_PRESENT(0)).ok()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::POINT;
    use windows::Win32::Graphics::Gdi::{GetDC, GetPixel, ReleaseDC};
    use windows::Win32::UI::WindowsAndMessaging::{DestroyWindow, WindowFromPoint};

    #[test]
    #[ignore = "flashes a 20ms magenta frame on the live desktop to verify DComp visibility"]
    fn overlay_layered_dcomp_is_click_through_and_visible() {
        let Ok(gpu) = GpuContext::new_for_primary_monitor() else {
            return;
        };
        let (hwnd, _) =
            create_overlay_hwnd(gpu.monitor, false).expect("create_overlay_hwnd should succeed");
        let overlay =
            DirectCompOverlay::new(&gpu, hwnd).expect("DirectCompOverlay::new should succeed");
        let rect = overlay.rect();
        show_overlay_below_taskbar(hwnd, rect);

        // Verify cross-process click-through: WindowFromPoint must NOT return our overlay.
        let probe = POINT {
            x: rect.left + 120,
            y: rect.top + 120,
        };
        let hit = unsafe { WindowFromPoint(probe) };
        assert_ne!(
            hit, hwnd,
            "WinFlow overlay must never steal hit-testing (would break Windows Terminal minimize)"
        );

        // Render a solid bright magenta frame on anim_visual and verify DWM actually composites it
        // visibly with WS_EX_NOREDIRECTIONBITMAP | WS_EX_LAYERED | WS_EX_TRANSPARENT.
        unsafe {
            gpu.context
                .ClearRenderTargetView(overlay.anim_rtv(), &[1.0, 0.0, 1.0, 1.0]);
        }
        let _ = overlay.present_anim_immediate();
        let _ = overlay.commit();
        overlay.wait_for_commit_completion();
        DirectCompOverlay::wait_for_dwm_flush();
        DirectCompOverlay::wait_for_dwm_flush();

        let pixel = unsafe {
            let dc = GetDC(HWND::default());
            let c = GetPixel(dc, probe.x, probe.y);
            let _ = ReleaseDC(HWND::default(), dc);
            c.0
        };
        let r = pixel & 0xFF;
        let g = (pixel >> 8) & 0xFF;
        let b = (pixel >> 16) & 0xFF;

        hide_overlay(hwnd);
        overlay.clear_anim_transparent(&gpu.context);
        let _ = overlay.present_anim_immediate();
        let _ = overlay.commit();
        unsafe {
            let _ = DestroyWindow(hwnd);
        }

        eprintln!("overlay_layered_dcomp pixel=({r},{g},{b}) hit_stole={}", hit == hwnd);
        assert!(
            r > 200 && g < 55 && b > 200,
            "WS_EX_LAYERED + WS_EX_NOREDIRECTIONBITMAP DComp overlay must render visibly, got rgb=({r},{g},{b})"
        );
    }
}
