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
    DCompositionCreateDevice, IDCompositionDevice, IDCompositionEffectGroup, IDCompositionTarget,
    IDCompositionVisual,
};
use windows::Win32::Graphics::Dwm::DwmFlush;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_PREMULTIPLIED, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    IDXGIFactory2, IDXGISwapChain1, DXGI_PRESENT, DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1,
    DXGI_SWAP_CHAIN_FLAG, DXGI_SWAP_EFFECT_FLIP_DISCARD, DXGI_USAGE_RENDER_TARGET_OUTPUT,
};
use windows::Win32::Graphics::Gdi::ScreenToClient;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetWindowLongPtrW,
    GetWindowLongW, LoadCursorW, PeekMessageW, RegisterClassExW, SetCursor,
    SetWindowDisplayAffinity, SetWindowLongPtrW, SetWindowLongW, SetWindowPos, ShowWindow,
    TranslateMessage, CREATESTRUCTW, GWL_EXSTYLE, GWLP_USERDATA, HCURSOR, HWND_TOPMOST,
    IDC_ARROW, IDC_HAND, MA_NOACTIVATE, MSG, PM_REMOVE, SWP_FRAMECHANGED, SWP_NOACTIVATE,
    SWP_SHOWWINDOW, SW_HIDE, WDA_EXCLUDEFROMCAPTURE, WDA_NONE, WM_MOUSEACTIVATE, WM_MOUSEMOVE,
    WM_MOUSEWHEEL, WM_NCCREATE, WM_NCDESTROY, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SETCURSOR,
    WNDCLASSEXW, WS_EX_NOACTIVATE, WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_EX_TRANSPARENT, WS_POPUP,
};

pub const OVERLAY_CLASS_NAME: &str = "FlowStageOverlayClass";

struct OverlayState {
    input_tx: Sender<InputEvent>,
    origin_x: i32,
    origin_y: i32,
    pointer_hand: Arc<AtomicBool>,
    arrow_cursor: HCURSOR,
    hand_cursor: HCURSOR,
}

#[allow(dead_code)]
pub struct OverlayWindow {
    hwnd: HWND,
    rect: RectPx,
    interactive: bool,
    pointer_hand: Arc<AtomicBool>,
    arrow_cursor: HCURSOR,
    hand_cursor: HCURSOR,
    dcomp_device: IDCompositionDevice,
    dcomp_target: IDCompositionTarget,
    dcomp_visual: IDCompositionVisual,
    dcomp_effect_group: Option<IDCompositionEffectGroup>,
    last_opacity: f32,
    swap_chain: IDXGISwapChain1,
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
            let state = Box::new(OverlayState {
                input_tx,
                origin_x: rect.left,
                origin_y: rect.top,
                pointer_hand: Arc::clone(&pointer_hand),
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
                Ok(h) => h,
                Err(e) => {
                    drop(Box::from_raw(state_ptr));
                    return Err(e);
                }
            };

            let dcomp_device: IDCompositionDevice = DCompositionCreateDevice(&gpu.dxgi_device)?;
            let dcomp_target = dcomp_device.CreateTargetForHwnd(hwnd, true)?;
            let dcomp_visual = dcomp_device.CreateVisual()?;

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
                BufferCount: 2,
                Scaling: DXGI_SCALING_STRETCH,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                AlphaMode: DXGI_ALPHA_MODE_PREMULTIPLIED,
                Flags: 0,
            };

            let factory2: IDXGIFactory2 = gpu.factory.cast()?;
            let swap_chain =
                factory2.CreateSwapChainForComposition(&gpu.device, &swap_desc, None)?;

            dcomp_visual.SetContent(&swap_chain)?;
            clear_back_buffer_transparent(&swap_chain, gpu);
            let dcomp_effect_group = dcomp_device.CreateEffectGroup().ok();
            if let Some(ref eg) = dcomp_effect_group {
                let _ = eg.SetOpacity2(1.0);
                let _ = dcomp_visual.SetEffect(eg);
            }
            dcomp_target.SetRoot(&dcomp_visual)?;
            dcomp_device.Commit()?;

            let overlay = Self {
                hwnd,
                rect,
                interactive: false,
                pointer_hand,
                arrow_cursor,
                hand_cursor,
                dcomp_device,
                dcomp_target,
                dcomp_visual,
                dcomp_effect_group,
                last_opacity: 1.0,
                swap_chain,
                is_shrunk_idle: true,
            };
            overlay.set_exclude_from_capture(exclude_from_capture);
            Ok(overlay)
        }
    }

    pub fn hwnd(&self) -> HwndKey {
        HwndKey::from_hwnd(self.hwnd)
    }

    pub fn set_pointer_cursor(&mut self, hand: bool) {
        let prev = self.pointer_hand.swap(hand, Ordering::Relaxed);
        if prev != hand || self.interactive {
            unsafe {
                SetCursor(if hand {
                    self.hand_cursor
                } else {
                    self.arrow_cursor
                });
            }
        }
    }

    pub fn set_opacity(&mut self, opacity: f32) {
        let clamped = opacity.clamp(0.0, 1.0);
        if (clamped - self.last_opacity).abs() < 0.001 {
            return;
        }
        self.last_opacity = clamped;
        if let Some(ref eg) = self.dcomp_effect_group {
            unsafe {
                let _ = eg.SetOpacity2(clamped);
                let _ = self.dcomp_device.Commit();
            }
        }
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
        if !interactive {
            self.set_opacity(1.0);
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
        unsafe { self.swap_chain.GetBuffer(0) }
    }

    pub fn present(&self, vsync: bool) -> Result<()> {
        unsafe {
            let sync_interval = if vsync { 1 } else { 0 };
            self.swap_chain.Present(sync_interval, DXGI_PRESENT(0)).ok()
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

    pub fn clear_and_present_transparent(&mut self, gpu: &GpuContext) -> Result<()> {
        if self.is_shrunk_idle {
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
            self.present(false)
        }
    }

    #[allow(dead_code)]
    pub fn ensure_full_size(&mut self, gpu: &GpuContext) -> Result<bool> {
        if !self.is_shrunk_idle {
            return Ok(false);
        }
        unsafe {
            gpu.context.ClearState();
            gpu.context.Flush();
            self.swap_chain.ResizeBuffers(
                2,
                self.rect.width().max(1) as u32,
                self.rect.height().max(1) as u32,
                DXGI_FORMAT_B8G8R8A8_UNORM,
                DXGI_SWAP_CHAIN_FLAG(0),
            )?;
            let _ = self.dcomp_visual.SetContent(&self.swap_chain);
        }
        self.is_shrunk_idle = false;
        Ok(true)
    }

    pub fn commit_frame0_and_sync(&self, gpu: &GpuContext, cold_resized: bool) {
        unsafe {
            gpu.context.Flush();
            let _ = self.dcomp_device.Commit();
            if cold_resized {
                wait_for_gpu_idle_bounded(gpu, Duration::from_millis(30));
                let _ = self.dcomp_device.Commit();
                let _ = self.dcomp_device.WaitForCommitCompletion();
                let _ = DwmFlush();
            }
        }
    }

    #[allow(dead_code)]
    pub fn shrink_for_idle(&mut self, gpu: &GpuContext) {
        if self.interactive || self.is_shrunk_idle {
            return;
        }
        unsafe {
            gpu.context.ClearState();
            gpu.context.Flush();
            if self
                .swap_chain
                .ResizeBuffers(2, 1, 1, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SWAP_CHAIN_FLAG(0))
                .is_ok()
            {
                clear_back_buffer_transparent(&self.swap_chain, gpu);
                gpu.context.Flush();
                let _ = self.dcomp_device.Commit();
                self.is_shrunk_idle = true;
            }
        }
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
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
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
}
