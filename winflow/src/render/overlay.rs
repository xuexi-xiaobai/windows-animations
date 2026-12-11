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
use windows::Win32::Foundation::{BOOL, HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11DeviceContext, ID3D11RenderTargetView, ID3D11Resource, ID3D11Texture2D,
};
use windows::Win32::Graphics::DirectComposition::{
    DCompositionCreateDevice, IDCompositionDevice, IDCompositionTarget, IDCompositionVisual,
};
use windows::Win32::Graphics::Dwm::{
    DwmFlush, DwmSetWindowAttribute, DWMNCRP_DISABLED, DWMWA_EXCLUDED_FROM_PEEK,
    DWMWA_NCRENDERING_POLICY, DWMWA_TRANSITIONS_FORCEDISABLED,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_PREMULTIPLIED, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    IDXGIFactory2, IDXGIOutput, IDXGISwapChain, DXGI_PRESENT, DXGI_SCALING_STRETCH,
    DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_CHAIN_FLAG, DXGI_SWAP_EFFECT_FLIP_DISCARD,
    DXGI_USAGE_RENDER_TARGET_OUTPUT,
};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromPoint, HBRUSH, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, FindWindowW, GetWindowLongPtrW, IsWindowVisible,
    RegisterClassW, SetWindowDisplayAffinity, SetWindowPos, ShowWindow, GWL_EXSTYLE, HCURSOR,
    HICON, HMENU, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER,
    SWP_SHOWWINDOW, SW_HIDE, WDA_EXCLUDEFROMCAPTURE, WNDCLASSW, WNDCLASS_STYLES, WS_EX_LAYERED,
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
        // the window never intercepts mouse input, tool window so it stays out of
        // the taskbar / Alt+Tab, topmost so it floats above every normal app.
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

/// Show `overlay_hwnd` at `overlay_rect`, inserted strictly below `Shell_TrayWnd`
/// inside the topmost Z-order band whenever the taskbar is visible and topmost.
/// Must be called on the UI thread that owns `overlay_hwnd`.
pub fn show_overlay_below_taskbar(overlay_hwnd: HWND, overlay_rect: RectPx) {
    if overlay_hwnd.is_invalid() {
        return;
    }
    unsafe {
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

/// Dual-visual DirectComposition overlay for the work-area overlay.
///
/// Owns two independent `FLIP_DISCARD` swap chains under a single `dcomp_root`:
/// - `hold_visual` (bottom): holds pre-captured App snapshots so new holds appear
///   behind active animations without discarding or stalling them.
/// - `anim_visual` (top): renders active animations in front of `hold_visual`.
///
/// Both swap chains use `Flags: 0` and pace strictly with `Present(0)` +
/// `Commit()` + `DwmFlush()` so zero frame backlog ever accumulates.
pub struct DirectCompOverlay {
    hold_swap_chain: IDXGISwapChain,
    anim_swap_chain: IDXGISwapChain,
    dcomp_device: IDCompositionDevice,
    _dcomp_target: IDCompositionTarget,
    _dcomp_root: IDCompositionVisual,
    _hold_visual: IDCompositionVisual,
    _anim_visual: IDCompositionVisual,
    hold_rtv: Option<ID3D11RenderTargetView>,
    anim_rtv: Option<ID3D11RenderTargetView>,
    rect: RectPx,
    width: u32,
    height: u32,
    is_shrunk_idle: bool,
}

impl DirectCompOverlay {
    pub fn new(gpu: &GpuContext, hwnd: HWND) -> Result<Self> {
        let rect = compute_overlay_rect(gpu.monitor.rect);
        let width = rect.width().max(1) as u32;
        let height = rect.height().max(1) as u32;

        unsafe {
            let factory: IDXGIFactory2 = gpu.factory.cast()?;

            let desc = DXGI_SWAP_CHAIN_DESC1 {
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
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                // Premultiplied so DWM composites the transparent regions correctly.
                AlphaMode: DXGI_ALPHA_MODE_PREMULTIPLIED,
                Flags: 0,
            };

            let hold_swap_chain1 = factory.CreateSwapChainForComposition(
                &gpu.dxgi_device,
                &desc,
                None::<&IDXGIOutput>,
            )?;
            let anim_swap_chain1 = factory.CreateSwapChainForComposition(
                &gpu.dxgi_device,
                &desc,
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

            dcomp_root.AddVisual(&hold_visual, BOOL(0), None)?;
            dcomp_root.AddVisual(&anim_visual, BOOL(1), Some(&hold_visual))?;
            dcomp_target.SetRoot(&dcomp_root)?;

            let hold_rtv = create_backbuffer_rtv(&gpu.device, &hold_swap_chain)?;
            let anim_rtv = create_backbuffer_rtv(&gpu.device, &anim_swap_chain)?;

            gpu.context
                .ClearRenderTargetView(&hold_rtv, &[0.0, 0.0, 0.0, 0.0]);
            gpu.context
                .ClearRenderTargetView(&anim_rtv, &[0.0, 0.0, 0.0, 0.0]);
            hold_swap_chain.Present(0, DXGI_PRESENT(0)).ok()?;
            anim_swap_chain.Present(0, DXGI_PRESENT(0)).ok()?;
            dcomp_device.Commit()?;

            Ok(Self {
                hold_swap_chain,
                anim_swap_chain,
                dcomp_device,
                _dcomp_target: dcomp_target,
                _dcomp_root: dcomp_root,
                _hold_visual: hold_visual,
                _anim_visual: anim_visual,
                hold_rtv: Some(hold_rtv),
                anim_rtv: Some(anim_rtv),
                rect,
                width,
                height,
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

    /// Clear the hold visual swap chain to fully transparent black.
    pub fn clear_hold_transparent(&self, ctx: &ID3D11DeviceContext) {
        unsafe {
            ctx.ClearRenderTargetView(self.hold_rtv(), &[0.0, 0.0, 0.0, 0.0]);
        }
    }

    /// Clear the animation visual swap chain to fully transparent black.
    pub fn clear_anim_transparent(&self, ctx: &ID3D11DeviceContext) {
        unsafe {
            ctx.ClearRenderTargetView(self.anim_rtv(), &[0.0, 0.0, 0.0, 0.0]);
        }
    }

    /// Immediate (`SyncInterval = 0`) present of the hold swap chain.
    pub fn present_hold_immediate(&self) -> Result<()> {
        unsafe {
            self.hold_swap_chain.Present(0, DXGI_PRESENT(0)).ok()?;
        }
        Ok(())
    }

    /// Immediate (`SyncInterval = 0`) present of the animation swap chain.
    pub fn present_anim_immediate(&self) -> Result<()> {
        unsafe {
            self.anim_swap_chain.Present(0, DXGI_PRESENT(0)).ok()?;
        }
        Ok(())
    }

    /// Atomically commit pending DirectComposition updates for both visuals.
    pub fn commit(&self) -> Result<()> {
        unsafe {
            self.dcomp_device.Commit()?;
        }
        Ok(())
    }

    /// Pace strictly to one DWM composition cycle; sleeps 8ms if `DwmFlush` fails
    /// so the GPU thread never busy-spins when DWM is temporarily unavailable.
    pub fn wait_for_dwm_flush() {
        let flushed = unsafe { DwmFlush() };
        if flushed.is_err() {
            std::thread::sleep(std::time::Duration::from_millis(8));
        }
    }

    /// Recreate both swap chains' buffers after a resolution / display change.
    pub fn resize(&mut self, gpu: &GpuContext, overlay_rect: RectPx) -> Result<()> {
        let width = overlay_rect.width().max(0) as u32;
        let height = overlay_rect.height().max(0) as u32;
        if width == 0 || height == 0 {
            return Ok(());
        }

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
                2,
                width,
                height,
                DXGI_FORMAT_B8G8R8A8_UNORM,
                DXGI_SWAP_CHAIN_FLAG(0),
            )?;

            self.hold_rtv = Some(create_backbuffer_rtv(&gpu.device, &self.hold_swap_chain)?);
            self.anim_rtv = Some(create_backbuffer_rtv(&gpu.device, &self.anim_swap_chain)?);
            self.rect = overlay_rect;
            self.width = width;
            self.height = height;
            self.is_shrunk_idle = false;

            self.clear_hold_transparent(&gpu.context);
            self.clear_anim_transparent(&gpu.context);
            self.present_hold_immediate()?;
            self.present_anim_immediate()?;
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
                    2,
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
