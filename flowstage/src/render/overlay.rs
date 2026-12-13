//! [Hydrogen-5] Fullscreen DirectComposition overlay with dynamic click-through / interactive toggle.
#![allow(dead_code)]

use crate::gpu::GpuContext;
use crate::types::{HwndKey, InputEvent, MouseButton, RectPx};
use crossbeam_channel::Sender;
use std::ffi::c_void;
use std::mem::size_of;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows::core::{w, Interface, Result, PCWSTR};
use windows::Win32::Foundation::{
    GetLastError, ERROR_CLASS_ALREADY_EXISTS, HWND, LPARAM, LRESULT, POINT, WPARAM,
};
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Query, ID3D11RenderTargetView, ID3D11Texture2D, D3D11_QUERY_DESC, D3D11_QUERY_EVENT,
};
use windows::Win32::Graphics::DirectComposition::{
    DCompositionCreateDevice, IDCompositionDevice, IDCompositionEffectGroup,
    IDCompositionScaleTransform, IDCompositionTarget, IDCompositionVisual,
    DCOMPOSITION_BITMAP_INTERPOLATION_MODE_LINEAR,
};
use windows::Win32::Graphics::Dwm::DwmFlush;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_PREMULTIPLIED, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    IDXGIFactory2, IDXGIOutput, IDXGISwapChain1, DXGI_PRESENT, DXGI_SCALING_STRETCH,
    DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_CHAIN_FLAG, DXGI_SWAP_EFFECT_FLIP_DISCARD,
    DXGI_USAGE_RENDER_TARGET_OUTPUT,
};
use windows::Win32::Graphics::Gdi::ScreenToClient;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    ChangeWindowMessageFilterEx, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
    GetWindowLongPtrW, GetWindowLongW, LoadCursorW, PeekMessageW, RegisterClassExW,
    RegisterWindowMessageW, SetCursor, SetWindowDisplayAffinity, SetWindowLongPtrW, SetWindowLongW,
    SetWindowPos, ShowWindow, TranslateMessage, CREATESTRUCTW, GWL_EXSTYLE, GWLP_USERDATA, HCURSOR,
    HWND_TOPMOST, IDC_ARROW, IDC_HAND, MA_NOACTIVATE, MSG, MSGFLT_ALLOW, PM_REMOVE,
    SPI_SETWORKAREA, SWP_FRAMECHANGED, SWP_HIDEWINDOW, SWP_NOACTIVATE, SWP_NOZORDER,
    SWP_SHOWWINDOW, SW_HIDE, WDA_EXCLUDEFROMCAPTURE, WDA_NONE, WM_DISPLAYCHANGE, WM_MOUSEACTIVATE,
    WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_NCCREATE, WM_NCDESTROY, WM_RBUTTONDOWN, WM_RBUTTONUP,
    WM_SETCURSOR, WM_SETTINGCHANGE, WNDCLASSEXW, WS_EX_NOACTIVATE, WS_EX_NOREDIRECTIONBITMAP,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

pub const OVERLAY_CLASS_NAME: &str = "FlowStageOverlayClass";

struct OverlayState {
    input_tx: Sender<InputEvent>,
    origin_x: i32,
    origin_y: i32,
    pointer_hand: Arc<AtomicBool>,
    bounds_dirty: Arc<AtomicBool>,
    taskbar_created_msg: u32,
    arrow_cursor: HCURSOR,
    hand_cursor: HCURSOR,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActiveSurface {
    /// Full native monitor work-area resolution (Frame 0, settled frames, exit dissolve, Alt+Tab).
    Native,
    /// Half-resolution swapchain scaled 2x by DirectComposition hardware transform for 180Hz motion.
    Motion,
}

#[allow(dead_code)]
pub struct OverlayWindow {
    hwnd: HWND,
    rect: RectPx,
    interactive: bool,
    pointer_hand: Arc<AtomicBool>,
    bounds_dirty: Arc<AtomicBool>,
    arrow_cursor: HCURSOR,
    hand_cursor: HCURSOR,
    dcomp_device: IDCompositionDevice,
    dcomp_target: IDCompositionTarget,
    root_visual: IDCompositionVisual,
    native_visual: IDCompositionVisual,
    motion_visual: IDCompositionVisual,
    motion_scale: IDCompositionScaleTransform,
    dcomp_effect_group: Option<IDCompositionEffectGroup>,
    effect_attached: bool,
    active_surface: ActiveSurface,
    last_opacity: f32,
    swap_chain: IDXGISwapChain1,
    motion_swap_chain: IDXGISwapChain1,
    is_shrunk_idle: bool,
}

impl OverlayWindow {
    pub fn new(
        gpu: &GpuContext,
        exclude_from_capture: bool,
        input_tx: Sender<InputEvent>,
    ) -> Result<Self> {
        unsafe {
            let hinstance = GetModuleHandleW(None)?;
            let arrow_cursor = LoadCursorW(None, IDC_ARROW)?;
            let hand_cursor = LoadCursorW(None, IDC_HAND)?;
            let pointer_hand = Arc::new(AtomicBool::new(false));

            let wc = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                style: Default::default(),
                lpfnWndProc: Some(overlay_wnd_proc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: hinstance.into(),
                hIcon: Default::default(),
                hCursor: arrow_cursor,
                hbrBackground: Default::default(),
                lpszMenuName: PCWSTR::null(),
                lpszClassName: w!("FlowStageOverlayClass"),
                hIconSm: Default::default(),
            };

            if RegisterClassExW(&wc) == 0 {
                let err = GetLastError();
                if err != ERROR_CLASS_ALREADY_EXISTS {
                    return Err(windows::core::Error::from_win32());
                }
            }

            let rect = if gpu.monitor.work_rect.is_valid() {
                gpu.monitor.work_rect
            } else {
                gpu.monitor.rect
            };
            let bounds_dirty = Arc::new(AtomicBool::new(false));
            let taskbar_created_msg = RegisterWindowMessageW(w!("TaskbarCreated"));
            let state = Box::new(OverlayState {
                input_tx,
                origin_x: rect.left,
                origin_y: rect.top,
                pointer_hand: Arc::clone(&pointer_hand),
                bounds_dirty: Arc::clone(&bounds_dirty),
                taskbar_created_msg,
                arrow_cursor,
                hand_cursor,
            });
            let state_ptr = Box::into_raw(state);

            let ex_style = WS_EX_TOPMOST
                | WS_EX_TOOLWINDOW
                | WS_EX_NOREDIRECTIONBITMAP
                | WS_EX_NOACTIVATE
                | WS_EX_TRANSPARENT;

            let hwnd = match CreateWindowExW(
                ex_style,
                w!("FlowStageOverlayClass"),
                w!("FlowStageOverlay"),
                WS_POPUP,
                rect.left,
                rect.top,
                rect.width().max(1),
                rect.height().max(1),
                None,
                None,
                hinstance,
                Some(state_ptr as *const c_void),
            ) {
                Ok(h) => {
                    // Allow work-area/display broadcasts from unelevated Shell/Explorer when
                    // FlowStage runs elevated under UAC UIPI.
                    let _ = ChangeWindowMessageFilterEx(h, WM_SETTINGCHANGE, MSGFLT_ALLOW, None);
                    let _ = ChangeWindowMessageFilterEx(h, WM_DISPLAYCHANGE, MSGFLT_ALLOW, None);
                    if taskbar_created_msg != 0 {
                        let _ = ChangeWindowMessageFilterEx(
                            h,
                            taskbar_created_msg,
                            MSGFLT_ALLOW,
                            None,
                        );
                    }
                    h
                },
                Err(e) => {
                    drop(Box::from_raw(state_ptr));
                    return Err(e);
                }
            };

            let dcomp_device: IDCompositionDevice = DCompositionCreateDevice(&gpu.dxgi_device)?;
            let dcomp_target = dcomp_device.CreateTargetForHwnd(hwnd, true)?;
            let root_visual = dcomp_device.CreateVisual()?;
            let native_visual = dcomp_device.CreateVisual()?;
            let motion_visual = dcomp_device.CreateVisual()?;
            let motion_scale = dcomp_device.CreateScaleTransform()?;
            let _ = motion_scale.SetCenterX2(0.0);
            let _ = motion_scale.SetCenterY2(0.0);
            let _ = motion_scale.SetScaleX2(1.0);
            let _ = motion_scale.SetScaleY2(1.0);
            motion_visual.SetTransform(&motion_scale)?;
            motion_visual
                .SetBitmapInterpolationMode(DCOMPOSITION_BITMAP_INTERPOLATION_MODE_LINEAR)?;

            let swap_desc = DXGI_SWAP_CHAIN_DESC1 {
                Width: 1,
                Height: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                Stereo: false.into(),
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 3,
                Scaling: DXGI_SCALING_STRETCH,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                AlphaMode: DXGI_ALPHA_MODE_PREMULTIPLIED,
                Flags: 0,
            };

            let factory2: IDXGIFactory2 = gpu.factory.cast()?;
            let swap_chain =
                factory2.CreateSwapChainForComposition(&gpu.device, &swap_desc, None)?;
            let motion_swap_chain =
                factory2.CreateSwapChainForComposition(&gpu.device, &swap_desc, None)?;

            native_visual.SetContent(&swap_chain)?;
            motion_visual.SetContent(&motion_swap_chain)?;
            prime_all_buffers_transparent(&swap_chain, gpu, 3);
            prime_all_buffers_transparent(&motion_swap_chain, gpu, 3);

            // Create EffectGroup lazily for exit dissolve only: keeping SetEffect detached while
            // opacity == 1.0 avoids forcing DWM through a full-screen offscreen effect layer.
            let dcomp_effect_group = dcomp_device.CreateEffectGroup().ok();
            if let Some(ref eg) = dcomp_effect_group {
                let _ = eg.SetOpacity2(1.0);
            }
            root_visual.AddVisual(&native_visual, false, None)?;
            dcomp_target.SetRoot(&root_visual)?;
            dcomp_device.Commit()?;

            let overlay = Self {
                hwnd,
                rect,
                interactive: false,
                pointer_hand,
                bounds_dirty,
                arrow_cursor,
                hand_cursor,
                dcomp_device,
                dcomp_target,
                root_visual,
                native_visual,
                motion_visual,
                motion_scale,
                dcomp_effect_group,
                effect_attached: false,
                active_surface: ActiveSurface::Native,
                last_opacity: 1.0,
                swap_chain,
                motion_swap_chain,
                is_shrunk_idle: true,
            };
            overlay.set_exclude_from_capture(exclude_from_capture);
            Ok(overlay)
        }
    }

    pub fn hwnd(&self) -> HwndKey {
        HwndKey::from_hwnd(self.hwnd)
    }

    pub fn surface_size(&self) -> (u32, u32) {
        (
            self.rect.width().max(1) as u32,
            self.rect.height().max(1) as u32,
        )
    }

    pub fn take_bounds_dirty(&self) -> bool {
        self.bounds_dirty.swap(false, Ordering::AcqRel)
    }

    /// Update the overlay window position and swapchain dimensions to `new_rect`.
    /// Returns `true` when active swapchains were resized (callers should drop cached RTVs).
    pub fn sync_rect(&mut self, gpu: &GpuContext, new_rect: RectPx) -> bool {
        if !new_rect.is_valid() || self.rect == new_rect {
            return false;
        }
        let prev_size = self.surface_size();
        self.rect = new_rect;
        let new_size = self.surface_size();

        unsafe {
            let ptr = GetWindowLongPtrW(self.hwnd, GWLP_USERDATA) as *mut OverlayState;
            if !ptr.is_null() {
                (*ptr).origin_x = new_rect.left;
                (*ptr).origin_y = new_rect.top;
            }
            if self.interactive {
                let _ = SetWindowPos(
                    self.hwnd,
                    HWND_TOPMOST,
                    new_rect.left,
                    new_rect.top,
                    new_rect.width().max(1),
                    new_rect.height().max(1),
                    SWP_SHOWWINDOW | SWP_NOACTIVATE | SWP_FRAMECHANGED,
                );
            } else {
                let _ = SetWindowPos(
                    self.hwnd,
                    HWND_TOPMOST,
                    new_rect.left,
                    new_rect.top,
                    new_rect.width().max(1),
                    new_rect.height().max(1),
                    SWP_NOZORDER | SWP_NOACTIVATE | SWP_HIDEWINDOW,
                );
            }
        }

        if !self.is_shrunk_idle && new_size != prev_size {
            let (full_w, full_h) = new_size;
            let (motion_w, motion_h) = crate::render::pipeline::motion_surface_size(full_w, full_h);
            unsafe {
                gpu.context.ClearState();
                gpu.context.Flush();
                let ok_native = self
                    .swap_chain
                    .ResizeBuffers(
                        3,
                        full_w,
                        full_h,
                        DXGI_FORMAT_B8G8R8A8_UNORM,
                        DXGI_SWAP_CHAIN_FLAG(0),
                    )
                    .is_ok();
                let ok_motion = self
                    .motion_swap_chain
                    .ResizeBuffers(
                        3,
                        motion_w,
                        motion_h,
                        DXGI_FORMAT_B8G8R8A8_UNORM,
                        DXGI_SWAP_CHAIN_FLAG(0),
                    )
                    .is_ok();
                if ok_native && ok_motion {
                    let _ = self.motion_scale.SetScaleX2(full_w as f32 / motion_w as f32);
                    let _ = self.motion_scale.SetScaleY2(full_h as f32 / motion_h as f32);
                    let _ = self.native_visual.SetContent(&self.swap_chain);
                    let _ = self.motion_visual.SetContent(&self.motion_swap_chain);
                    let _ = self.dcomp_device.Commit();
                    return true;
                }
            }
        }

        false
    }

    pub fn set_pointer_cursor(&mut self, hand: bool) {
        let prev = self.pointer_hand.swap(hand, Ordering::Relaxed);
        if prev != hand {
            unsafe {
                SetCursor(if hand {
                    self.hand_cursor
                } else {
                    self.arrow_cursor
                });
            }
        }
    }

    pub fn active_surface(&self) -> ActiveSurface {
        self.active_surface
    }

    fn apply_surface_uncommitted(&mut self, surface: ActiveSurface) -> bool {
        if self.active_surface == surface {
            return false;
        }
        unsafe {
            match surface {
                ActiveSurface::Native => {
                    let _ = self.root_visual.RemoveVisual(&self.motion_visual);
                    let _ = self.root_visual.AddVisual(&self.native_visual, false, None);
                }
                ActiveSurface::Motion => {
                    let _ = self.root_visual.RemoveVisual(&self.native_visual);
                    let _ = self.root_visual.AddVisual(&self.motion_visual, false, None);
                }
            }
        }
        self.active_surface = surface;
        true
    }

    fn apply_opacity_uncommitted(&mut self, opacity: f32) -> bool {
        let clamped = opacity.clamp(0.0, 1.0);
        if clamped >= 0.999 {
            self.last_opacity = 1.0;
            if self.effect_attached {
                unsafe {
                    let _ = self.root_visual.SetEffect(None);
                }
                self.effect_attached = false;
                return true;
            }
            return false;
        }
        if self.effect_attached && (clamped - self.last_opacity).abs() < 0.001 {
            return false;
        }
        self.last_opacity = clamped;
        if let Some(ref eg) = self.dcomp_effect_group {
            unsafe {
                let _ = eg.SetOpacity2(clamped);
                if !self.effect_attached {
                    let _ = self.root_visual.SetEffect(eg);
                    self.effect_attached = true;
                }
            }
            return true;
        }
        false
    }

    pub fn set_active_surface(&mut self, surface: ActiveSurface) {
        if self.apply_surface_uncommitted(surface) {
            unsafe {
                let _ = self.dcomp_device.Commit();
            }
        }
    }

    pub fn set_opacity(&mut self, opacity: f32) {
        if self.apply_opacity_uncommitted(opacity) {
            unsafe {
                let _ = self.dcomp_device.Commit();
            }
        }
    }

    /// Present `surface`, wait for GPU retirement if switching away from the currently displayed
    /// swapchain (so DWM never composites a stale front buffer from the target swapchain), and
    /// commit any visual-tree swap + opacity change atomically in a single `dcomp_device.Commit()`.
    pub fn present_and_commit_surface(
        &mut self,
        gpu: &GpuContext,
        surface: ActiveSurface,
        opacity: f32,
        vsync: bool,
    ) -> Result<()> {
        self.present_surface(surface, vsync)?;
        if self.active_surface != surface {
            wait_for_gpu_idle_bounded(gpu, Duration::from_millis(60));
        }
        let tree_dirty = self.apply_surface_uncommitted(surface);
        let opacity_dirty = self.apply_opacity_uncommitted(opacity);
        if tree_dirty || opacity_dirty {
            unsafe {
                let _ = self.dcomp_device.Commit();
            }
        }
        Ok(())
    }

    pub fn set_interactive(&mut self, interactive: bool) {
        if self.interactive == interactive {
            return;
        }
        self.interactive = interactive;
        if !interactive {
            self.pointer_hand.store(false, Ordering::Relaxed);
        } else {
            self.set_opacity(1.0);
        }
        unsafe {
            let ex_style = GetWindowLongW(self.hwnd, GWL_EXSTYLE);
            if interactive {
                SetWindowLongW(
                    self.hwnd,
                    GWL_EXSTYLE,
                    ex_style & !(WS_EX_TRANSPARENT.0 as i32),
                );
                let _ = SetWindowPos(
                    self.hwnd,
                    HWND_TOPMOST,
                    self.rect.left,
                    self.rect.top,
                    self.rect.width().max(1),
                    self.rect.height().max(1),
                    SWP_SHOWWINDOW | SWP_NOACTIVATE | SWP_FRAMECHANGED,
                );
            } else {
                SetWindowLongW(
                    self.hwnd,
                    GWL_EXSTYLE,
                    ex_style | (WS_EX_TRANSPARENT.0 as i32),
                );
                let _ = ShowWindow(self.hwnd, SW_HIDE);
            }
        }
    }

    pub fn set_exclude_from_capture(&self, exclude: bool) {
        unsafe {
            let affinity = if exclude {
                WDA_EXCLUDEFROMCAPTURE
            } else {
                WDA_NONE
            };
            let _ = SetWindowDisplayAffinity(self.hwnd, affinity);
        }
    }

    pub fn pump_messages(&self) {
        unsafe {
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, self.hwnd, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }

    pub fn back_buffer(&self) -> Result<ID3D11Texture2D> {
        self.back_buffer_for(ActiveSurface::Native)
    }

    pub fn back_buffer_for(&self, surface: ActiveSurface) -> Result<ID3D11Texture2D> {
        unsafe {
            match surface {
                ActiveSurface::Native => self.swap_chain.GetBuffer(0),
                ActiveSurface::Motion => self.motion_swap_chain.GetBuffer(0),
            }
        }
    }

    pub fn present(&self, vsync: bool) -> Result<()> {
        self.present_surface(ActiveSurface::Native, vsync)
    }

    pub fn present_surface(&self, surface: ActiveSurface, vsync: bool) -> Result<()> {
        unsafe {
            let sync_interval = if vsync { 1 } else { 0 };
            match surface {
                ActiveSurface::Native => self
                    .swap_chain
                    .Present(sync_interval, DXGI_PRESENT(0))
                    .ok(),
                ActiveSurface::Motion => self
                    .motion_swap_chain
                    .Present(sync_interval, DXGI_PRESENT(0))
                    .ok(),
            }
        }
    }

    /// Pace an active animation loop to one DWM composition cycle without DXGI
    /// `Present(1)` flip-queue stalling on hybrid GPUs.
    pub fn wait_for_dwm_flush() {
        let flushed = unsafe { DwmFlush() };
        if flushed.is_err() {
            std::thread::sleep(Duration::from_millis(8));
        }
    }

    pub fn wait_for_vblank(output: &IDXGIOutput) {
        if unsafe { output.WaitForVBlank() }.is_err() {
            Self::wait_for_dwm_flush();
        }
    }

    pub fn clear_and_present_transparent(&mut self, gpu: &GpuContext) -> Result<()> {
        if self.is_shrunk_idle {
            let tree_dirty = self.apply_surface_uncommitted(ActiveSurface::Native);
            let opacity_dirty = self.apply_opacity_uncommitted(1.0);
            if tree_dirty || opacity_dirty {
                unsafe {
                    let _ = self.dcomp_device.Commit();
                }
            }
            return Ok(());
        }
        unsafe {
            let back_buffer = self.back_buffer()?;
            let mut rtv: Option<ID3D11RenderTargetView> = None;
            gpu.device
                .CreateRenderTargetView(&back_buffer, None, Some(&mut rtv))?;
            if let Some(rtv) = rtv {
                gpu.context
                    .ClearRenderTargetView(&rtv, &[0.0, 0.0, 0.0, 0.0]);
            }
        }
        let need_sync = self.active_surface != ActiveSurface::Native || self.effect_attached;
        self.present_surface(ActiveSurface::Native, false)?;
        if need_sync {
            wait_for_gpu_idle_bounded(gpu, Duration::from_millis(30));
        }
        let tree_dirty = self.apply_surface_uncommitted(ActiveSurface::Native);
        let opacity_dirty = self.apply_opacity_uncommitted(1.0);
        if tree_dirty || opacity_dirty {
            unsafe {
                let _ = self.dcomp_device.Commit();
            }
        }
        Ok(())
    }

    pub fn is_shrunk(&self) -> bool {
        self.is_shrunk_idle
    }

    #[allow(dead_code)]
    pub fn ensure_full_size(&mut self, gpu: &GpuContext) -> Result<bool> {
        if !self.is_shrunk_idle {
            return Ok(false);
        }
        let full_w = self.rect.width().max(1) as u32;
        let full_h = self.rect.height().max(1) as u32;
        let (motion_w, motion_h) = crate::render::pipeline::motion_surface_size(full_w, full_h);
        unsafe {
            gpu.context.ClearState();
            gpu.context.Flush();
            self.swap_chain.ResizeBuffers(
                3,
                full_w,
                full_h,
                DXGI_FORMAT_B8G8R8A8_UNORM,
                DXGI_SWAP_CHAIN_FLAG(0),
            )?;
            self.motion_swap_chain.ResizeBuffers(
                3,
                motion_w,
                motion_h,
                DXGI_FORMAT_B8G8R8A8_UNORM,
                DXGI_SWAP_CHAIN_FLAG(0),
            )?;
            let _ = self.motion_scale.SetScaleX2(full_w as f32 / motion_w as f32);
            let _ = self.motion_scale.SetScaleY2(full_h as f32 / motion_h as f32);
            let _ = self.native_visual.SetContent(&self.swap_chain);
            let _ = self.motion_visual.SetContent(&self.motion_swap_chain);
        }
        self.set_active_surface(ActiveSurface::Native);
        self.is_shrunk_idle = false;
        Ok(true)
    }

    pub fn commit_frame0_and_sync(&self, gpu: &GpuContext, cold_resized: bool) {
        unsafe {
            gpu.context.Flush();
            let _ = self.dcomp_device.Commit();
            if cold_resized {
                wait_for_gpu_idle_bounded(gpu, Duration::from_millis(16));
                let _ = self.dcomp_device.Commit();
                let _ = self.dcomp_device.WaitForCommitCompletion();
            }
        }
    }

    #[allow(dead_code)]
    pub fn shrink_for_idle(&mut self, gpu: &GpuContext) {
        if self.interactive || self.is_shrunk_idle {
            return;
        }
        self.set_active_surface(ActiveSurface::Native);
        self.set_opacity(1.0);
        unsafe {
            gpu.context.ClearState();
            gpu.context.Flush();
            let ok_native = self
                .swap_chain
                .ResizeBuffers(3, 1, 1, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SWAP_CHAIN_FLAG(0))
                .is_ok();
            let ok_motion = self
                .motion_swap_chain
                .ResizeBuffers(3, 1, 1, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SWAP_CHAIN_FLAG(0))
                .is_ok();
            if ok_native && ok_motion {
                prime_all_buffers_transparent(&self.swap_chain, gpu, 3);
                prime_all_buffers_transparent(&self.motion_swap_chain, gpu, 3);
                gpu.context.Flush();
                let _ = self.dcomp_device.Commit();
                self.is_shrunk_idle = true;
            }
        }
    }
}

fn prime_all_buffers_transparent(swap_chain: &IDXGISwapChain1, gpu: &GpuContext, count: u32) {
    for _ in 0..count {
        clear_back_buffer_transparent(swap_chain, gpu);
    }
}

fn clear_back_buffer_transparent(swap_chain: &IDXGISwapChain1, gpu: &GpuContext) {
    unsafe {
        let Ok(back_buffer) = swap_chain.GetBuffer::<ID3D11Texture2D>(0) else {
            return;
        };
        let mut rtv: Option<ID3D11RenderTargetView> = None;
        if gpu
            .device
            .CreateRenderTargetView(&back_buffer, None, Some(&mut rtv))
            .is_ok()
        {
            if let Some(rtv) = rtv {
                gpu.context
                    .ClearRenderTargetView(&rtv, &[0.0, 0.0, 0.0, 0.0]);
                let _ = swap_chain.Present(0, DXGI_PRESENT(0));
            }
        }
    }
}

fn wait_for_gpu_idle_bounded(gpu: &GpuContext, max_wait: Duration) {
    unsafe {
        let desc = D3D11_QUERY_DESC {
            Query: D3D11_QUERY_EVENT,
            MiscFlags: 0,
        };
        let mut query: Option<ID3D11Query> = None;
        if gpu.device.CreateQuery(&desc, Some(&mut query)).is_err() {
            gpu.context.Flush();
            return;
        }
        let Some(query) = query else {
            gpu.context.Flush();
            return;
        };

        gpu.context.End(&query);
        gpu.context.Flush();

        let deadline = Instant::now() + max_wait;
        let mut done: u32 = 0;
        let mut spins: u32 = 0;
        loop {
            let hr = gpu.context.GetData(
                &query,
                Some(&mut done as *mut u32 as *mut c_void),
                size_of::<u32>() as u32,
                0,
            );
            if hr.is_ok() && done != 0 {
                break;
            }
            if hr.is_err() || Instant::now() >= deadline {
                break;
            }
            spins += 1;
            if spins <= 4 {
                std::thread::yield_now();
            } else {
                std::thread::sleep(Duration::from_micros(500));
            }
        }
    }
}

impl Drop for OverlayWindow {
    fn drop(&mut self) {
        unsafe {
            if !self.hwnd.0.is_null() {
                let _ = DestroyWindow(self.hwnd);
                self.hwnd = HWND::default();
            }
        }
    }
}

#[inline]
fn lparam_x(lp: LPARAM) -> i32 {
    (lp.0 as usize & 0xFFFF) as u16 as i16 as i32
}

#[inline]
fn lparam_y(lp: LPARAM) -> i32 {
    ((lp.0 as usize >> 16) & 0xFFFF) as u16 as i16 as i32
}

unsafe extern "system" fn overlay_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_NCCREATE => {
            let cs = &*(lparam.0 as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, cs.lpCreateParams as isize);
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_NCDESTROY => {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut OverlayState;
            if !ptr.is_null() {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                drop(Box::from_raw(ptr));
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_SETCURSOR => {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const OverlayState;
            if !ptr.is_null() {
                let state = &*ptr;
                let hand = state.pointer_hand.load(Ordering::Relaxed);
                SetCursor(if hand {
                    state.hand_cursor
                } else {
                    state.arrow_cursor
                });
            } else if let Ok(cursor) = LoadCursorW(None, IDC_ARROW) {
                SetCursor(cursor);
            }
            LRESULT(1)
        }
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_MOUSEMOVE | WM_RBUTTONDOWN | WM_RBUTTONUP | WM_MOUSEWHEEL => {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const OverlayState;
            if !ptr.is_null() {
                let state = &*ptr;
                let event = match msg {
                    WM_MOUSEMOVE => InputEvent::PointerMove {
                        x: lparam_x(lparam) as f32,
                        y: lparam_y(lparam) as f32,
                    },
                    WM_RBUTTONDOWN => InputEvent::PointerDown {
                        x: lparam_x(lparam) as f32,
                        y: lparam_y(lparam) as f32,
                        button: MouseButton::Right,
                    },
                    WM_RBUTTONUP => InputEvent::PointerUp {
                        x: lparam_x(lparam) as f32,
                        y: lparam_y(lparam) as f32,
                        button: MouseButton::Right,
                    },
                    WM_MOUSEWHEEL => {
                        let mut pt = POINT {
                            x: lparam_x(lparam),
                            y: lparam_y(lparam),
                        };
                        if !ScreenToClient(hwnd, &mut pt).as_bool() {
                            pt.x -= state.origin_x;
                            pt.y -= state.origin_y;
                        }
                        let delta = ((wparam.0 >> 16) & 0xFFFF) as u16 as i16 as i32;
                        InputEvent::MouseWheel {
                            x: pt.x as f32,
                            y: pt.y as f32,
                            delta,
                        }
                    }
                    _ => unreachable!(),
                };
                let _ = state.input_tx.try_send(event);
            }
            LRESULT(0)
        }
        WM_DISPLAYCHANGE => {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const OverlayState;
            if !ptr.is_null() {
                (*ptr).bounds_dirty.store(true, Ordering::Release);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_SETTINGCHANGE => {
            if wparam.0 == SPI_SETWORKAREA.0 as usize {
                let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const OverlayState;
                if !ptr.is_null() {
                    (*ptr).bounds_dirty.store(true, Ordering::Release);
                }
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        _ => {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const OverlayState;
            if !ptr.is_null() {
                let state = &*ptr;
                if state.taskbar_created_msg != 0 && msg == state.taskbar_created_msg {
                    state.bounds_dirty.store(true, Ordering::Release);
                }
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wait_for_gpu_idle_bounded_completes_cleanly() {
        let Ok(gpu) = GpuContext::new_for_primary_monitor() else {
            return;
        };

        let start = Instant::now();
        wait_for_gpu_idle_bounded(&gpu, Duration::from_millis(30));
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_millis(200),
            "wait_for_gpu_idle_bounded took too long: {elapsed:?}"
        );
    }

    #[test]
    fn overlay_marks_bounds_dirty_on_work_area_and_syncs_rect() {
        let Ok(gpu) = GpuContext::new_for_primary_monitor() else {
            return;
        };
        let (tx, _rx) = crossbeam_channel::unbounded();
        let Ok(mut overlay) = OverlayWindow::new(&gpu, false, tx) else {
            return;
        };

        assert!(!overlay.take_bounds_dirty());
        unsafe {
            let _ = overlay_wnd_proc(
                overlay.hwnd,
                WM_SETTINGCHANGE,
                WPARAM(SPI_SETWORKAREA.0 as usize),
                LPARAM(0),
            );
        }
        assert!(overlay.take_bounds_dirty());
        assert!(!overlay.take_bounds_dirty());

        let orig = overlay.surface_size();
        let shrunk = RectPx::new(
            overlay.rect.left,
            overlay.rect.top,
            overlay.rect.right,
            (overlay.rect.bottom - 48).max(overlay.rect.top + 64),
        );
        let _ = overlay.sync_rect(&gpu, shrunk);
        assert_eq!(
            overlay.surface_size(),
            (shrunk.width().max(1) as u32, shrunk.height().max(1) as u32)
        );
        assert_ne!(overlay.surface_size(), orig);
    }
}
