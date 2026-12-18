//! Comprehensive WinFlow E2E Audit Suite (Hybrid-GPU & High-Refresh Verification)
//!
//! Tests WinFlow end-to-end against real Win32 windows on the live desktop:
//! 1. Startup & idle-overlay state
//! 2. Minimize (click minimize button): blank-flash check, animation continuity, screen FPS, max frame gap, zero residual ghost
//! 3. Restore (SW_RESTORE): animation continuity, screen FPS, post-restore visibility & unconceal integrity
//! 4. Close (WM_CLOSE): SpringScale close animation FPS, clean teardown, zero ghost pixels
//! 5. Repeated Min/Restore stress (5 cycles) & memory growth tracking
//! 6. Idle memory trim (21.5s wait -> WorkingSet <= 20 MB) + Cold-Wake Minimize/Restore from 1x1 shrunk swapchain
//! 7. Graceful shutdown (Local\WinFlowShutdownEvent), exit code 0, and SPI_GETANIMATION restoration
//!
//! Usage (run from an elevated shell when testing release winflow.exe):
//!   cargo run --release --example e2e_audit

#[path = "audit/grid.rs"]
mod grid;
#[path = "audit/plate.rs"]
mod plate;

use std::ffi::c_void;
use std::fs;
use std::mem::size_of;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Arc,
};
use std::thread;
use std::time::{Duration, Instant};

use windows::core::{w, Interface, PCWSTR};
use windows::Win32::Foundation::{BOOL, COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
    D3D11_SDK_VERSION,
};
use windows::Win32::Graphics::Dwm::{
    DwmDefWindowProc, DwmGetWindowAttribute, DWMWA_EXTENDED_FRAME_BOUNDS,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter1, IDXGIDevice, IDXGIFactory1, IDXGIOutput1,
    IDXGIOutputDuplication, IDXGIResource, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_ERROR_WAIT_TIMEOUT,
    DXGI_OUTDUPL_FRAME_INFO,
};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreateSolidBrush, DeleteObject, EndPaint, FillRect, InvalidateRect, UpdateWindow,
    HBRUSH, PAINTSTRUCT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::ProcessStatus::{
    K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX,
};
use windows::Win32::System::Threading::{
    AttachThreadInput, GetCurrentThread, GetCurrentThreadId, OpenEventW, OpenMutexW, OpenProcess,
    QueryFullProcessImageNameW, SetEvent, SetThreadPriority, EVENT_MODIFY_STATE,
    PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, SYNCHRONIZATION_ACCESS_RIGHTS,
    THREAD_PRIORITY_TIME_CRITICAL,
};
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_LEFTDOWN,
    MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_VIRTUALDESK, MOUSEINPUT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    BringWindowToTop, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
    EnumWindows, FindWindowW, GetClassNameW, GetForegroundWindow, GetLayeredWindowAttributes,
    GetMessageW, GetPropW, GetSystemMetrics, GetWindowLongPtrW, GetWindowRect, GetWindowTextW,
    GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible, IsZoomed, PostMessageW,
    PostQuitMessage, RegisterClassW, SendMessageW, SetForegroundWindow, SetWindowLongPtrW,
    SetWindowPos, ShowWindow, SystemParametersInfoW, TranslateMessage, ANIMATIONINFO,
    CREATESTRUCTW, GWL_EXSTYLE, GWL_STYLE, GWLP_USERDATA, HCURSOR, HICON, HMENU, HTMINBUTTON,
    HWND_NOTOPMOST, HWND_TOP, HWND_TOPMOST, LAYERED_WINDOW_ATTRIBUTES_FLAGS, MSG,
    SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
    SPI_GETANIMATION, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW, SW_MAXIMIZE,
    SW_RESTORE, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, WM_APP, WM_CLOSE, WM_CREATE, WM_DESTROY,
    WM_ERASEBKGND, WM_NCHITTEST, WM_NCLBUTTONDOWN, WM_NCLBUTTONUP, WM_NCMOUSEMOVE, WM_PAINT,
    WM_SYSCOMMAND, WNDCLASSW, WNDCLASS_STYLES, WS_EX_LAYERED, WS_EX_APPWINDOW,
    WS_MINIMIZEBOX, WS_OVERLAPPEDWINDOW, WS_POPUP, WS_VISIBLE,
};

const WM_APP_TEARDOWN: u32 = WM_APP + 20;

// COLORREF = 0x00BBGGRR
const COLOR_BACKDROP: u32 = 0x0090_4870; // #704890, distinct from test windows
const COLOR_APP1_RED: u32 = 0x0020_20FF; // #FF2020
const COLOR_APP2_BLUE: u32 = 0x00FF_4000; // #0040FF

#[derive(Clone, Copy)]
struct WindowHandles {
    backdrop: HWND,
    app1: HWND,
    app2: HWND,
}

unsafe impl Send for WindowHandles {}

struct WindowCreationResult {
    handles: WindowHandles,
    pump_thread: thread::JoinHandle<()>,
}

unsafe extern "system" fn solid_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_CREATE => {
            let cs = &*(lparam.0 as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, cs.lpCreateParams as isize);
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            let color = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as u32;
            let brush = CreateSolidBrush(COLORREF(color));
            let _ = FillRect(hdc, &ps.rcPaint, brush);
            let _ = DeleteObject(brush);
            if color == COLOR_APP1_RED || color == COLOR_APP2_BLUE {
                let mut client = RECT::default();
                let _ = windows::Win32::UI::WindowsAndMessaging::GetClientRect(hwnd, &mut client);
                let marker = if color == COLOR_APP1_RED { 0x20ff20 } else { 0x20ffff };
                let pen = CreateSolidBrush(COLORREF(marker));
                for q in [1, 3] {
                    let x = client.right * q / 4;
                    let bar = RECT { left: x - 12, right: x + 12, ..client };
                    let _ = FillRect(hdc, &bar, pen);
                }
                let _ = DeleteObject(pen);
            }
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_NCHITTEST => {
            let mut dwm_res = LRESULT(0);
            if DwmDefWindowProc(hwnd, msg, wparam, lparam, &mut dwm_res).as_bool() {
                dwm_res
            } else {
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
        }
        WM_NCMOUSEMOVE | WM_NCLBUTTONDOWN | WM_NCLBUTTONUP | WM_SYSCOMMAND => {
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_APP_TEARDOWN | WM_CLOSE => {
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => LRESULT(0),
        _ => {
            let mut dwm_res = LRESULT(0);
            if DwmDefWindowProc(hwnd, msg, wparam, lparam, &mut dwm_res).as_bool() {
                return dwm_res;
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
    }
}

unsafe extern "system" fn backdrop_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_DESTROY {
        PostQuitMessage(0);
        return LRESULT(0);
    }
    solid_wndproc(hwnd, msg, wparam, lparam)
}

fn spawn_test_windows(backdrop_only: bool) -> WindowCreationResult {
    let (tx, rx) = mpsc::channel::<WindowHandles>();
    let pump_thread = thread::spawn(move || unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let hinstance = HINSTANCE(GetModuleHandleW(None::<&PCWSTR>).unwrap().0);

        let bg_class = w!("WinFlowAuditBackdrop");
        let app_class = w!("WinFlowAuditApp");

        let wc_bg = WNDCLASSW {
            style: WNDCLASS_STYLES(0),
            lpfnWndProc: Some(backdrop_wndproc),
            hInstance: hinstance,
            hCursor: HCURSOR::default(),
            hIcon: HICON::default(),
            hbrBackground: HBRUSH::default(),
            lpszClassName: bg_class,
            ..Default::default()
        };
        let _ = RegisterClassW(&wc_bg);

        let wc_app = WNDCLASSW {
            style: windows::Win32::UI::WindowsAndMessaging::CS_HREDRAW
                | windows::Win32::UI::WindowsAndMessaging::CS_VREDRAW,
            lpfnWndProc: Some(solid_wndproc),
            hInstance: hinstance,
            hCursor: HCURSOR::default(),
            hIcon: HICON::default(),
            hbrBackground: HBRUSH::default(),
            lpszClassName: app_class,
            ..Default::default()
        };
        let _ = RegisterClassW(&wc_app);

        let backdrop = CreateWindowExW(
            // The shell skips tool windows when choosing the next foreground
            // app. Keep the known background active even with a fullscreen app
            // behind this fixture (the normal fullscreen exclusion must stay on).
            WS_EX_APPWINDOW,
            bg_class,
            w!("WinFlowAudit_Backdrop"),
            WS_POPUP | WS_VISIBLE,
            0,
            0,
            2560,
            1536,
            HWND::default(),
            HMENU::default(),
            hinstance,
            Some(COLOR_BACKDROP as usize as *const c_void),
        )
        .expect("create backdrop");
        let _ = InvalidateRect(backdrop, None, false);
        let _ = UpdateWindow(backdrop);

        let (app2, app1) = if backdrop_only {
            (HWND::default(), HWND::default())
        } else {
        let app2 = CreateWindowExW(
            Default::default(),
            app_class,
            w!("WinFlowAudit_App2_Blue"),
            WS_OVERLAPPEDWINDOW | WS_MINIMIZEBOX | WS_VISIBLE,
            280,
            180,
            640,
            480,
            HWND::default(),
            HMENU::default(),
            hinstance,
            Some(COLOR_APP2_BLUE as usize as *const c_void),
        )
        .expect("create app2");
        let _ = InvalidateRect(app2, None, false);
        let _ = UpdateWindow(app2);

        let app1 = CreateWindowExW(
            Default::default(),
            app_class,
            w!("WinFlowAudit_App1_Red"),
            WS_OVERLAPPEDWINDOW | WS_MINIMIZEBOX | WS_VISIBLE,
            180,
            120,
            640,
            480,
            HWND::default(),
            HMENU::default(),
            hinstance,
            Some(COLOR_APP1_RED as usize as *const c_void),
        )
        .expect("create app1");
        let _ = InvalidateRect(app1, None, false);
        let _ = UpdateWindow(app1);
        (app2, app1)
        };

        let _ = tx.send(WindowHandles {
            backdrop,
            app1,
            app2,
        });

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, HWND::default(), 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    });

    WindowCreationResult {
        handles: rx.recv().expect("window handles"),
        pump_thread,
    }
}

fn teardown_test_windows(res: WindowCreationResult) {
    unsafe {
        if IsWindow(res.handles.app1).as_bool() {
            let _ = PostMessageW(res.handles.app1, WM_APP_TEARDOWN, WPARAM(0), LPARAM(0));
        }
        if IsWindow(res.handles.app2).as_bool() {
            let _ = PostMessageW(res.handles.app2, WM_APP_TEARDOWN, WPARAM(0), LPARAM(0));
        }
        if IsWindow(res.handles.backdrop).as_bool() {
            let _ = PostMessageW(res.handles.backdrop, WM_APP_TEARDOWN, WPARAM(0), LPARAM(0));
        }
    }
    let _ = res.pump_thread.join();
}

fn get_ext_rect(hwnd: HWND) -> RECT {
    let mut win_rect = RECT::default();
    let mut ext_rect = RECT::default();
    unsafe {
        let _ = GetWindowRect(hwnd, &mut win_rect);
        if DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut ext_rect as *mut RECT as *mut c_void,
            size_of::<RECT>() as u32,
        )
        .is_err()
        {
            ext_rect = win_rect;
        }
    }
    ext_rect
}

fn find_minimize_button_center(hwnd: HWND) -> (i32, i32) {
    let ext = get_ext_rect(hwnd);
    let dpi = unsafe { windows::Win32::UI::HiDpi::GetDpiForWindow(hwnd) }.max(96);
    let scale = dpi as f64 / 96.0;
    if scale > 1.05 {
        let btn_w = 45.0 * scale;
        let cx = ext.right - (btn_w * 2.5).round() as i32;
        let cy = ext.top + (15.0 * scale).round() as i32;
        return (cx, cy);
    }
    let mut min_x = i32::MAX;
    let mut max_x = i32::MIN;
    let mut min_y = i32::MAX;
    let mut max_y = i32::MIN;

    unsafe {
        let y_start = ext.top;
        let y_end = (ext.top + 80).min(ext.bottom);
        let x_start = (ext.right - 320).max(ext.left);
        let x_end = ext.right;

        for y in (y_start..y_end).step_by(2) {
            for x in (x_start..x_end).step_by(2) {
                let lparam = LPARAM(((y as u16 as u32) << 16 | (x as u16 as u32)) as isize);
                let hit = SendMessageW(hwnd, WM_NCHITTEST, WPARAM(0), lparam).0 as u32;
                if hit == HTMINBUTTON {
                    min_x = min_x.min(x);
                    max_x = max_x.max(x);
                    min_y = min_y.min(y);
                    max_y = max_y.max(y);
                }
            }
        }
    }

    if min_x <= max_x && min_y <= max_y {
        ((min_x + max_x) / 2, (min_y + max_y) / 2)
    } else {
        (ext.right - 115, ext.top + 16)
    }
}

fn find_close_button_center(hwnd: HWND) -> (i32, i32) {
    let ext = get_ext_rect(hwnd);
    let dpi = unsafe { windows::Win32::UI::HiDpi::GetDpiForWindow(hwnd) }.max(96);
    let scale = dpi as f64 / 96.0;
    if scale > 1.05 {
        let btn_w = 45.0 * scale;
        let cx = ext.right - (btn_w * 0.5).round() as i32;
        let cy = ext.top + (15.0 * scale).round() as i32;
        return (cx, cy);
    }
    (ext.right - 22, ext.top + 16)
}

fn send_mouse_move(x: i32, y: i32) {
    unsafe {
        let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1);
        let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1);
        let nx = (((x - vx) * 65535) + (vw / 2)) / (vw - 1).max(1);
        let ny = (((y - vy) * 65535) + (vh / 2)) / (vh - 1).max(1);
        let input = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: nx,
                    dy: ny,
                    mouseData: 0,
                    dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        SendInput(&[input], size_of::<INPUT>() as i32);
    }
}

fn send_mouse_button(down: bool) {
    let flag = if down {
        MOUSEEVENTF_LEFTDOWN
    } else {
        MOUSEEVENTF_LEFTUP
    };
    let input = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: 0,
                dy: 0,
                mouseData: 0,
                dwFlags: flag,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    unsafe {
        SendInput(&[input], size_of::<INPUT>() as i32);
    }
}

#[derive(Clone, Debug)]
struct FrameSample {
    grid: Arc<[u32]>,
    plate_width: [usize; 2],
    t_ms: f64,
    red_px: u32,
    blue_px: u32,
    grid_hash: u64,
    acc_frames: u32,
    center_px: [u32; 24],
}

const CENTER_XS: [usize; 4] = [420, 960, 1580, 2120];

const STRIP_W: u32 = 2560;
const STRIP_YS: [u32; 8] = [260, 460, 720, 1020, 1300, 1495, 24, 1532];
const MAX_BURST_FRAMES: usize = 240;

/// Hard gates. These are deliberately at the 180 Hz display target, not at a
/// softened value, and they apply to every covered animation.
const MIN_SCREEN_FPS: f64 = 120.0;
const MIN_DWM_FPS: f64 = 120.0;
const MAX_MOTION_GAP_MS: f64 = 33.34;
const MIN_DISTINCT_FRAMES: usize = 12;
const MIN_ACTIVE_SPAN_MS: f64 = 100.0;
const COLOR_FLASH_DROP_RATIO: f64 = 0.25;
const COLOR_FLASH_REBOUND_RATIO: f64 = 0.50;

struct BurstReply {
    samples: Vec<FrameSample>,
    error: Option<String>,
}

struct StaticReply {
    sample: Option<FrameSample>,
    error: Option<String>,
}

enum DxgiCmd {
    Static {
        reply: mpsc::Sender<StaticReply>,
    },
    Burst {
        t0_qpc: i64,
        stop: Arc<AtomicBool>,
        reply: mpsc::Sender<BurstReply>,
    },
    Shutdown,
}

struct DxgiSampler {
    tx: mpsc::Sender<DxgiCmd>,
    worker: Option<thread::JoinHandle<()>>,
    qpc_freq: i64,
}

impl Drop for DxgiSampler {
    fn drop(&mut self) {
        let _ = self.tx.send(DxgiCmd::Shutdown);
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
    }
}

impl DxgiSampler {
    fn try_new() -> Result<Self, String> {
        let mut qpc_freq = 1i64;
        unsafe {
            let _ = QueryPerformanceFrequency(&mut qpc_freq);
        }
        let (cmd_tx, cmd_rx) = mpsc::channel::<DxgiCmd>();
        let (init_tx, init_rx) = mpsc::channel::<Result<(), String>>();

        let worker = thread::spawn(move || unsafe {
            let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL);
            let init_res = (|| -> Result<
                (
                    ID3D11DeviceContext,
                    IDXGIOutputDuplication,
                    ID3D11Device,
                    grid::GridPack,
                ),
                String,
            > {
                let factory: IDXGIFactory1 =
                    CreateDXGIFactory1().map_err(|e| format!("CreateDXGIFactory1 failed: {e}"))?;
                let mut adapter_idx = 0u32;
                let mut found: Option<(IDXGIAdapter1, IDXGIOutput1)> = None;
                while let Ok(adapter) = factory.EnumAdapters1(adapter_idx) {
                    adapter_idx += 1;
                    let adesc = adapter
                        .GetDesc1()
                        .map_err(|e| format!("adapter GetDesc1 failed: {e}"))?;
                    if (adesc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0 {
                        continue;
                    }
                    let mut out_idx = 0u32;
                    while let Ok(out) = adapter.EnumOutputs(out_idx) {
                        out_idx += 1;
                        let odesc = out
                            .GetDesc()
                            .map_err(|e| format!("output GetDesc failed: {e}"))?;
                        if !odesc.AttachedToDesktop.as_bool() {
                            continue;
                        }
                        let r = odesc.DesktopCoordinates;
                        if r.left == 0
                            && r.top == 0
                            && (r.right - r.left) > 0
                            && (r.bottom - r.top) > 0
                        {
                            found = Some((
                                adapter.clone(),
                                out.cast()
                                    .map_err(|e| format!("output cast to IDXGIOutput1 failed: {e}"))?,
                            ));
                            break;
                        }
                    }
                    if found.is_some() {
                        break;
                    }
                }
                let (adapter, output) = found.ok_or_else(|| {
                    "no attached desktop output at (0,0) with positive size".to_string()
                })?;
                let mut device: Option<ID3D11Device> = None;
                let mut context: Option<ID3D11DeviceContext> = None;
                D3D11CreateDevice(
                    &adapter,
                    D3D_DRIVER_TYPE_UNKNOWN,
                    windows::Win32::Foundation::HMODULE(std::ptr::null_mut()),
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    Some(&[D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0]),
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    Some(&mut context),
                )
                .map_err(|e| format!("D3D11CreateDevice failed: {e}"))?;
                let device =
                    device.ok_or_else(|| "D3D11CreateDevice returned no device".to_string())?;
                let context =
                    context.ok_or_else(|| "D3D11CreateDevice returned no context".to_string())?;
                if let Ok(dxgi_dev) = device.cast::<IDXGIDevice>() {
                    // Use WDDM absolute priority 19 (falling back to relative 4) so the
                    // DXGI screen observer is not starved by Chromium SW_RESTORE GPU bursts.
                    const OBSERVER_ABSOLUTE_GPU_PRIORITY: i32 = 0x4000_0000 | 19;
                    if dxgi_dev
                        .SetGPUThreadPriority(OBSERVER_ABSOLUTE_GPU_PRIORITY)
                        .is_err()
                    {
                        if let Err(e) = dxgi_dev.SetGPUThreadPriority(4) {
                            eprintln!("DXGI observer priority failed: {e}");
                        }
                    }
                }
                let duplication = output.DuplicateOutput(&device)
                    .map_err(|e| format!("DuplicateOutput failed: {e}"))?;

                let mode = duplication.GetDesc().ModeDesc;
                if mode.Width != STRIP_W || mode.Height != 1600 {
                    return Err(format!("Audit requires 2560x1600, got {}x{}", mode.Width, mode.Height));
                }
                let pack = grid::GridPack::new(&device, MAX_BURST_FRAMES as u32)
                    .map_err(|e| format!("DXGI grid shader initialization failed: {e}"))?;
                Ok((context, duplication, device, pack))
            })();

            let (context, duplication, device, pack) = match init_res {
                Ok(v) => {
                    let _ = init_tx.send(Ok(()));
                    v
                }
                Err(e) => {
                    let _ = init_tx.send(Err(e));
                    return;
                }
            };

            let scan_slot = |slot: u32, t_ms: f64| -> Option<FrameSample> {
                context.CopySubresourceRegion(&pack.staging, 0, 0, 0, 0, &pack.ring, slot, None);
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                if context
                    .Map(&pack.staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                    .is_err()
                {
                    return None;
                }
                let stride_u32 = (mapped.RowPitch as usize) / 4;
                let base = mapped.pData as *const u32;
                let mut sample = scan_bgra_dense_bands(base, stride_u32, t_ms);
                context.Unmap(&pack.staging, 0);
                sample.acc_frames = 1;
                Some(sample)
            };

            let mut last_sample: Option<FrameSample> = None;
            let mut times: Vec<(f64, u32)> = Vec::with_capacity(MAX_BURST_FRAMES);
            let freq_f = qpc_freq.max(1) as f64;

            while let Ok(cmd) = cmd_rx.recv() {
                match cmd {
                    DxgiCmd::Shutdown => break,
                    DxgiCmd::Static { reply } => {
                        let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
                        let mut res: Option<IDXGIResource> = None;
                        let reply_val = match duplication
                            .AcquireNextFrame(0, &mut frame_info, &mut res)
                        {
                            Ok(()) => {
                                let mut sample = last_sample.clone();
                                let mut error = None;
                                if let Some(desktop_tex) = res
                                    .as_ref()
                                    .and_then(|r| r.cast::<ID3D11Texture2D>().ok())
                                {
                                    match pack.record(&device, &context, &desktop_tex, 0) {
                                        Ok(()) => match scan_slot(0, 0.0) {
                                            Some(s) => {
                                                sample = Some(s.clone());
                                                last_sample = Some(s);
                                            }
                                            None => error = Some("Map failed for static capture".into()),
                                        },
                                        Err(e) => error = Some(format!("DXGI static grid failed: {e}")),
                                    }
                                } else if frame_info.AccumulatedFrames > 0 {
                                    error = Some(
                                        "AcquireNextFrame(static) returned no desktop texture"
                                            .to_string(),
                                    );
                                }
                                // Pointer-only updates carry no desktop texture;
                                // keep the cached frame instead of failing.
                                let _ = duplication.ReleaseFrame();
                                StaticReply { sample, error }
                            }
                            Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => StaticReply {
                                sample: last_sample.clone(),
                                error: None,
                            },
                            Err(e) => StaticReply {
                                sample: last_sample.clone(),
                                error: Some(format!("AcquireNextFrame(static) failed: {e}")),
                            },
                        };
                        let _ = reply.send(reply_val);
                    }
                    DxgiCmd::Burst { t0_qpc, stop, reply } => {
                        times.clear();
                        let mut perf = Vec::with_capacity(256);
                        let mut error: Option<String> = None;
                        while !stop.load(Ordering::Relaxed) {
                            let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
                            let mut res: Option<IDXGIResource> = None;
                            let a0=Instant::now();
                            match duplication.AcquireNextFrame(16, &mut frame_info, &mut res) {
                                Ok(()) => {
                                    let acquired=Instant::now();
                                    if frame_info.AccumulatedFrames > 0
                                        && times.len() < MAX_BURST_FRAMES
                                    {
                                        if let Some(desktop_tex) = res
                                            .as_ref()
                                            .and_then(|r| r.cast::<ID3D11Texture2D>().ok())
                                        {
                                            let qpc = if frame_info.LastPresentTime > 0 {
                                                frame_info.LastPresentTime
                                            } else {
                                                let mut now = 0i64;
                                                let _ = QueryPerformanceCounter(&mut now);
                                                now
                                            };
                                            let t_ms = (qpc - t0_qpc) as f64 * 1000.0 / freq_f;
                                            if let Some(&(prev_t, _)) = times.last() {
                                                if t_ms <= prev_t {
                                                    error = Some(format!(
                                                        "non-monotonic DXGI frame timestamps: {prev_t:.3}ms -> {t_ms:.3}ms"
                                                    ));
                                                    let _ = duplication.ReleaseFrame();
                                                    break;
                                                }
                                            }
                                            if let Err(e) = pack.record(&device, &context, &desktop_tex, times.len()) {
                                                error = Some(format!("DXGI burst grid failed: {e}"));
                                            } else {
                                                context.Flush();
                                                times.push((t_ms, frame_info.AccumulatedFrames));
                                            }
                                        } else {
                                            error = Some("Missing DXGI texture".into());
                                        }
                                    } else if times.len() >= MAX_BURST_FRAMES {
                                        error = Some("DXGI burst overflow".into());
                                    }
                                    let done=Instant::now();
                                    if let Err(e) = duplication.ReleaseFrame() {
                                        error = Some(format!("ReleaseFrame failed: {e}"));
                                    }
                                    let released=Instant::now();
                                    if frame_info.AccumulatedFrames > 0 {
                                        let mut now=0;
                                        let _=QueryPerformanceCounter(&mut now);
                                        let stamp = (frame_info.LastPresentTime - t0_qpc) as f64 * 1000.0/freq_f;
                                        perf.push((stamp,(now-frame_info.LastPresentTime) as f64 *1000.0/freq_f, (acquired-a0).as_secs_f64()*1000.,(done-acquired).as_secs_f64()*1000., (released-done).as_secs_f64()*1000.));
                                    }
                                    if error.is_some() { break; }
                                }
                                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => {}
                                Err(e) => {
                                    error = Some(format!("AcquireNextFrame(burst) failed: {e}"));
                                    break;
                                }
                            }
                        }

                        if std::env::var_os("WINFLOW_AUDIT_DETAIL").is_some() {
                            let timings=perf.iter().filter(|x|x.1>10.0||x.2>9.0||x.3>2.0||x.4>2.0).map(|(t,lag,acq,work,rel)|format!("{t:.0}:{lag:.1}/{acq:.1}/{work:.1}/{rel:.1}")).collect::<Vec<_>>();
                            eprintln!("[DXGI PERF] {}",timings.join(" "));
                        }
                        let mut samples = Vec::with_capacity(times.len());
                        if error.is_none() {
                            for (slot, &(t_ms, acc)) in times.iter().enumerate() {
                                match scan_slot(slot as u32, t_ms) {
                                    Some(mut sample) => {
                                        sample.acc_frames = acc;
                                        samples.push(sample);
                                    }
                                    None => {
                                        error = Some(format!(
                                            "Map(staging) failed for burst slot {slot}"
                                        ));
                                        break;
                                    }
                                }
                            }
                        }
                        if let Some(last) = samples.last().cloned() {
                            last_sample = Some(last);
                        }
                        let _ = reply.send(BurstReply { samples, error });
                    }
                }
            }
        });

        match init_rx.recv().ok() {
            Some(Ok(())) => {}
            Some(Err(e)) => {
                let _ = worker.join();
                return Err(e);
            }
            None => {
                let _ = worker.join();
                return Err("DXGI sampler worker exited before initialization".to_string());
            }
        }

        Ok(Self {
            tx: cmd_tx,
            worker: Some(worker),
            qpc_freq: qpc_freq.max(1),
        })
    }

    fn capture_static(&self) -> Result<Option<FrameSample>, String> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(DxgiCmd::Static { reply: reply_tx })
            .map_err(|_| "DXGI sampler worker stopped".to_string())?;
        let reply = reply_rx
            .recv_timeout(Duration::from_millis(600))
            .map_err(|_| "DXGI static capture timed out".to_string())?;
        if let Some(err) = reply.error {
            Err(err)
        } else {
            Ok(reply.sample)
        }
    }

    fn start_burst(
        &self,
        t0_qpc: i64,
    ) -> Result<(Arc<AtomicBool>, mpsc::Receiver<BurstReply>), String> {
        let stop = Arc::new(AtomicBool::new(false));
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(DxgiCmd::Burst {
                t0_qpc,
                stop: stop.clone(),
                reply: reply_tx,
            })
            .map_err(|_| "DXGI sampler worker stopped".to_string())?;
        Ok((stop, reply_rx))
    }
}

// The staging texture contains exact scanlines and a packed 8px work-area grid.
// Only the samples of the current burst are kept. No desktop images go to disk.
unsafe fn scan_bgra_dense_bands(base: *const u32, stride: usize, t_ms: f64) -> FrameSample {
    let mut sample = FrameSample {
        t_ms, red_px: 0, blue_px: 0, grid_hash: 0xcbf29ce484222325,
        acc_frames: 1, center_px: [0; 24], plate_width: [0; 2], grid: Arc::from([]),
    };
    let mut cells = Vec::with_capacity(grid::GRID_W * grid::GRID_H);
    for y in 0..grid::PACK_H as usize {
        let row = std::slice::from_raw_parts(base.add(y * stride), grid::PACK_W as usize);
        if y >= STRIP_YS.len() {
            cells.extend_from_slice(row);
        } else {
            if y < 6 {
                for (i, &x) in CENTER_XS.iter().enumerate() {
                    sample.center_px[y * 4 + i] = row[x];
                }
                for (i, width) in sample.plate_width.iter_mut().enumerate() {
                    *width = (*width).max(plate::plate_pixels(row, i == 0));
                }
            }
            for &px in row {
                sample.grid_hash = (sample.grid_hash ^ px as u64).wrapping_mul(0x100000001b3);
            }
        }
    }
    for &px in &cells {
        let (r, g, b) = (px >> 16, (px >> 8) & 255, px & 255);
        if r >= 165 && g <= 95 && b <= 95 {
            sample.red_px += 64;
        } else if b >= 165 && r <= 95 && g <= 125 {
            sample.blue_px += 64;
        }
    }
    sample.grid = cells.into();
    sample
}

struct ScreenSampler {
    dxgi: DxgiSampler,
}

impl ScreenSampler {
    fn new() -> Result<Self, String> {
        let dxgi = DxgiSampler::try_new()?;
        let sampler = Self { dxgi };
        let mut primed = false;
        let deadline = Instant::now() + Duration::from_millis(800);
        while Instant::now() < deadline {
            match sampler.dxgi.capture_static()? {
                Some(_) => {
                    primed = true;
                    break;
                }
                None => thread::sleep(Duration::from_millis(10)),
            }
        }
        if !primed {
            return Err(
                "DXGI Desktop Duplication produced no initial desktop frame within 800ms"
                    .to_string(),
            );
        }
        println!("ScreenSampler: using DXGI Desktop Duplication (zero DWM GDI lock)");
        Ok(sampler)
    }

    fn capture_static(&self) -> Result<FrameSample, String> {
        self.dxgi.capture_static()?.ok_or_else(|| {
            "DXGI static capture has neither a pending frame nor a cached desktop frame"
                .to_string()
        })
    }

    fn sample_burst<F: FnMut(f64)>(
        &self,
        total_ms: u64,
        _sample_interval_us: u64,
        mut on_tick: F,
    ) -> Result<Vec<FrameSample>, String> {
        let mut seed = self.capture_static()?;
        seed.t_ms = 0.0;
        let mut t0_qpc = 0i64;
        unsafe {
            let _ = QueryPerformanceCounter(&mut t0_qpc);
        }
        let freq_f = self.dxgi.qpc_freq as f64;
        let (stop, reply_rx) = self.dxgi.start_burst(t0_qpc)?;
        let end_qpc = t0_qpc + ((total_ms as f64 / 1000.0) * freq_f).round() as i64;
        loop {
            let mut now_qpc = 0i64;
            unsafe {
                let _ = QueryPerformanceCounter(&mut now_qpc);
            }
            if now_qpc >= end_qpc {
                break;
            }
            let t_ms = (now_qpc - t0_qpc) as f64 * 1000.0 / freq_f;
            on_tick(t_ms);
            thread::sleep(Duration::from_millis(1));
        }
        stop.store(true, Ordering::Relaxed);
        let reply = reply_rx
            .recv_timeout(Duration::from_millis(800))
            .map_err(|_| "DXGI burst reply timed out".to_string())?;
        if let Some(err) = reply.error {
            return Err(err);
        }
        if reply.samples.len() < 2 {
            return Err(format!(
                "DXGI burst collected only {} frames; empty sample data rejected",
                reply.samples.len()
            ));
        }
        let mut samples = reply.samples;
        if samples.iter().any(|s| s.grid.len() != grid::GRID_W * grid::GRID_H) {
            return Err("Incomplete DXGI grid".into());
        }
        if samples.first().is_some_and(|s| s.t_ms > 0.0) {
            samples.insert(0, seed);
        }
        Ok(samples)
    }
}

#[derive(Debug, Clone)]
struct AnimMetrics {
    ran: bool,
    samples: usize,
    distinct_frames: usize,
    /// Trigger -> first visible image change. This latency is part of the
    /// measurement window, so a slow animation start cannot be cropped away.
    first_frame_ms: f64,
    /// Trigger -> last visible image change.
    active_span_ms: f64,
    /// First visible change -> last visible change.
    motion_span_ms: f64,
    screen_fps: f64,
    dwm_fps: f64,
    max_gap_ms: f64,
    blank_flash_frames: usize,
    plate_frames: usize,
    coverage_error: Option<String>,
    tail_ms: f64,
    start_color_px: u32,
    end_color_px: u32,
}

impl AnimMetrics {
    fn not_run() -> Self {
        Self {
            ran: false,
            samples: 0,
            distinct_frames: 0,
            first_frame_ms: 0.0,
            active_span_ms: 0.0,
            motion_span_ms: 0.0,
            screen_fps: 0.0,
            dwm_fps: 0.0,
            max_gap_ms: 0.0,
            blank_flash_frames: 0,
            plate_frames: 0,
            coverage_error: None,
            tail_ms: 0.0,
            start_color_px: 0,
            end_color_px: 0,
        }
    }
}

fn occupied(sample: &FrameSample) -> usize {
    sample.grid.iter().filter(|&&px| !pixels_close(px, 0x704890, 12)).count()
}

// A maximized T3 window must actually travel between taskbar and work area.
// A full surface behind the moving texture hides the reference background.
// Keep checking the whole capture, including after the final handoff.
fn t3_integrity(samples: &[FrameSample], trigger_ms: f64, restore: bool) -> (usize, usize, Option<String>) {
    let total = grid::GRID_W * grid::GRID_H;
    let active: Vec<_> = samples.iter().filter(|s| s.t_ms >= trigger_ms)
        .map(|s| (s.t_ms - trigger_ms, occupied(s))).collect();
    let mut plates = 0;
    let mut flashes = 0;
    let mut appeared = !restore;
    let mut intermediate = 0;
    for (i, &(ms, area)) in active.iter().enumerate() {
        if area > total / 2 { appeared = true; }
        if area > total / 10 && area < total * 9 / 10 { intermediate += 1; }
        if restore && ms < 175.0 && area > total * 9 / 10 { plates += 1; }
        if appeared && area < total / 4 && active[i+1..].iter().any(|&(_, n)| n >= total / 2) {
            flashes += 1;
        }
    }
    if std::env::var_os("WINFLOW_AUDIT_DETAIL").is_some() {
        let timeline = samples.iter().filter(|f| f.t_ms >= trigger_ms).step_by(4)
            .map(|f| format!("{:.0}:{:06x}/{:06x}/{:06x}", f.t_ms-trigger_ms,
                f.grid[0], f.grid[120*320+6], f.grid[120*320+250])).collect::<Vec<_>>();
        println!("[T3 edges] {}", timeline.join(" "));
    }
    let missing = intermediate < 6 || samples.iter().any(|s| s.grid.len() != total)
        || samples.first().is_none_or(|s| if restore { occupied(s) > total/100 } else { occupied(s) < total*9/10 })
        || samples.last().is_none_or(|s| if restore { occupied(s) < total*9/10 } else { occupied(s) > total/100 });
    let error = missing.then(|| format!("invalid DXGI coverage: intermediate={intermediate}, start={:?}, end={:?}",
        samples.first().map(occupied), samples.last().map(occupied)));
    (plates, flashes, error)
}

/// Analyze one DXGI burst.
///
/// `screen_fps` is derived only from acquired frames whose image actually
/// changed; `AccumulatedFrames` never contributes to it. `dwm_fps` is the
/// separate accumulated-present estimate and must also clear 120 FPS.
/// The measurement window starts at `trigger_ms`, so first-frame latency is
/// included in `active_span_ms` instead of being cropped.
///
/// `start_blank` suppresses the natural blank -> visible ramp of a restore
/// animation: only a drop after the window has already appeared counts as a
/// flash. `check_color_flash` stays off for T3, whose foreground is not a
/// solid red/blue window and is checked separately through center pixels.
fn analyze_animation(
    samples: &[FrameSample],
    trigger_ms: f64,
    use_red: bool,
    start_blank: bool,
    check_color_flash: bool,
) -> AnimMetrics {
    let color_of = |s: &FrameSample| if use_red { s.red_px } else { s.blue_px };

    let mut change_times = Vec::new();
    if std::env::var_os("WINFLOW_AUDIT_DETAIL").is_some() {
        for f in samples.first().into_iter().chain(samples.last()) {
            let mut colors = std::collections::HashMap::new();
            for &px in f.grid.iter() { *colors.entry(px).or_insert(0usize) += 1; }
            let mut colors: Vec<_> = colors.into_iter().collect();
            colors.sort_unstable_by_key(|v| std::cmp::Reverse(v.1));
            println!("[Palette] {}", colors.iter().take(4).map(|(px, n)|format!("{px:06x}x{n}")).collect::<Vec<_>>().join(","));
        }
        let mut prev = 0;
        let log: Vec<_> = samples.iter().filter(|f| f.t_ms >= trigger_ms).filter_map(|f| {
            if prev == f.grid_hash { return None; }
            prev = f.grid_hash;
            let fg = f.grid.iter().filter(|&&p| !pixels_close(p, 0x704890, 12)).count();
            Some(format!("{:.0}:{}:{}:{}:{}", f.t_ms-trigger_ms, color_of(f), fg, f.plate_width[usize::from(!use_red)], f.acc_frames))
        }).collect();
        println!("[Shape ms:color:fg:plate:acc] {}", log.join(" "));
    }
    let mut acc_intervals: u64 = 0;
    let mut samples_in_window = 0usize;
    let mut first_sample: Option<&FrameSample> = None;
    let baseline_before = samples.iter().rfind(|s| s.t_ms < trigger_ms);
    let mut prev_hash: Option<u64> = baseline_before.map(|s| s.grid_hash);
    let mut prev_color: Option<u32> = baseline_before.map(color_of);

    for s in samples {
        if s.t_ms < trigger_ms {
            continue;
        }
        samples_in_window += 1;
        if first_sample.is_none() {
            first_sample = Some(s);
        }
        let cur_c = color_of(s);
        let changed = match (prev_hash, prev_color) {
            (Some(h), Some(c)) => h != s.grid_hash || cur_c.abs_diff(c) >= 120,
            _ => true,
        };
        if changed {
            if !change_times.is_empty() {
                acc_intervals += u64::from(s.acc_frames.max(1));
            }
            change_times.push(s.t_ms);
        }
        // Update the comparison baseline for every acquired frame, changed or
        // not, so duplicate compositor frames cannot accumulate fake changes.
        prev_hash = Some(s.grid_hash);
        prev_color = Some(cur_c);
    }

    let mut plates = samples.iter().filter(|s| s.t_ms >= trigger_ms &&
        s.plate_width[usize::from(!use_red)] >= 4).count();
    let mut grid_flashes = 0;
    let mut coverage_error = None;
    let measured = samples.first().is_some_and(|s| !s.grid.is_empty());
    if measured && !check_color_flash {
        (plates, grid_flashes, coverage_error) = t3_integrity(samples, trigger_ms, start_blank);
    }

    // On restore (including an interrupted minimize), motion ends on the first
    // frame of the final uninterrupted run of the exact final silhouette.
    // Repaints of a stationary title bar and hover effects must not add frames.
    // Do not truncate on early full-size plates or a transient stop in motion.
    let raw_end = change_times.last().copied().unwrap_or(trigger_ms);
    if measured && plates == 0 && coverage_error.is_none() {
        let final_area = |s: &FrameSample| if check_color_flash { color_of(s) as usize } else { occupied(s) };
        let target = final_area(samples.last().unwrap());
        if (check_color_flash && target > 2000) || (!check_color_flash && start_blank) {
            if let Some(idx) = samples.iter().rposition(|s| final_area(s) != target) {
                let end = samples[idx + 1].t_ms;
                if end >= trigger_ms {
                    change_times.retain(|&ms| ms <= end);
                    acc_intervals = change_times.iter().skip(1).map(|&t| {
                        u64::from(samples.iter().find(|s| s.t_ms == t).unwrap().acc_frames.max(1))
                    }).sum();
                }
            }
        }
    }
    let tail_ms = raw_end - change_times.last().copied().unwrap_or(trigger_ms);
    let distinct_frames = change_times.len();
    let first_frame_ms = if change_times.is_empty() {
        0.0
    } else {
        (change_times[0] - trigger_ms).max(0.0)
    };
    let active_span_ms = if change_times.len() >= 2 {
        change_times.last().unwrap() - trigger_ms
    } else {
        0.0
    };
    let motion_span_ms = if change_times.len() >= 2 {
        change_times.last().unwrap() - change_times[0]
    } else {
        0.0
    };
    let screen_fps = if change_times.len() >= 2 && active_span_ms > 0.0 {
        (change_times.len() - 1) as f64 / (active_span_ms / 1000.0)
    } else {
        0.0
    };
    let dwm_fps = if change_times.len() >= 2 && active_span_ms > 0.0 {
        acc_intervals as f64 / (active_span_ms / 1000.0)
    } else {
        0.0
    };
    let max_gap_ms = change_times
        .windows(2)
        .map(|w| w[1] - w[0])
        .fold(0.0f64, f64::max);
    if (dwm_fps > 0.0 && dwm_fps < MIN_DWM_FPS) || max_gap_ms > MAX_MOTION_GAP_MS {
        let gap_entries: Vec<(f64, usize)> = change_times
            .windows(2)
            .enumerate()
            .filter_map(|(i, w)| {
                let d = w[1] - w[0];
                if d > 7.5 {
                    Some((d, i + 1))
                } else {
                    None
                }
            })
            .collect();
        let gaps: Vec<String> = gap_entries
            .iter()
            .map(|(d, idx)| {
                let t = change_times[*idx];
                let acc = samples
                    .iter()
                    .find(|s| (s.t_ms - t).abs() < 0.01)
                    .map_or(0, |s| s.acc_frames);
                format!("{:.1}@{:.1}(a{})", d, change_times[*idx - 1] - trigger_ms, acc)
            })
            .collect();
        eprintln!(
            "[DiagGaps] total_samples={samples_in_window} distinct={distinct_frames} span={active_span_ms:.1}ms fps={screen_fps:.1} dwm_fps={dwm_fps:.1} max_gap={max_gap_ms:.2}ms big_gaps=[{}]",
            gaps.join(",")
        );
    }

    // Blank-flash check on the burst's own dense foreground baseline. Using
    // the pre-trigger frames (plus the first post-trigger frame) keeps the
    // threshold on the same sampling basis as the burst.
    let mut blank_flash_frames = grid_flashes;
    if check_color_flash {
        let fg_baseline = samples
            .iter()
            .filter(|s| start_blank || s.t_ms <= trigger_ms + 25.0)
            .map(color_of)
            .max()
            .or_else(|| first_sample.map(color_of))
            .unwrap_or(0);
        if fg_baseline > 2000 {
            let drop_thresh = (fg_baseline as f64 * COLOR_FLASH_DROP_RATIO) as u32;
            let rebound_thresh = (fg_baseline as f64 * COLOR_FLASH_REBOUND_RATIO) as u32;
            let early: Vec<&FrameSample> = samples
                .iter()
                .filter(|s| s.t_ms >= trigger_ms && (start_blank || s.t_ms <= trigger_ms + 170.0))
                .collect();
            // A restore animation starts from the blank minimized state. Skip
            // frames up to and including the first visible appearance so that
            // the natural 0 -> full ramp is never reported as a flash.
            let start_idx = if start_blank {
                early
                    .iter()
                    .position(|s| color_of(s) >= rebound_thresh)
                    .map(|idx| idx + 1)
                    .unwrap_or(early.len())
            } else {
                0
            };
            for (idx, s) in early.iter().enumerate().skip(start_idx) {
                if color_of(s) <= drop_thresh {
                    let rebounds = early[idx + 1..]
                        .iter()
                        .any(|later| color_of(later) >= rebound_thresh);
                    if rebounds {
                        if blank_flash_frames == 0 {
                            let around: Vec<String> = early
                                .iter()
                                .map(|x| format!("{:.1}:{}", x.t_ms - trigger_ms, color_of(x)))
                                .collect();
                            eprintln!("[BlankFlashTrace] {}", around.join(" "));
                        }
                        blank_flash_frames += 1;
                    }
                }
            }
        }
    }

    let start_color_px = samples
        .iter()
        .find(|s| s.t_ms >= trigger_ms - 10.0)
        .map_or(0, color_of);
    let end_color_px = samples.last().map_or(0, color_of);

    AnimMetrics {
        ran: true,
        samples: samples_in_window,
        distinct_frames,
        first_frame_ms,
        active_span_ms,
        motion_span_ms,
        screen_fps,
        dwm_fps,
        max_gap_ms,
        blank_flash_frames,
        plate_frames: plates,
        coverage_error,
        tail_ms,
        start_color_px,
        end_color_px,
    }
}

/// Shared hard gates for every covered animation. Empty or sparse bursts are
/// rejected before any FPS value is trusted, so a two-frame sample cannot
/// produce a meaningless high FPS.
fn anim_failures(name: &str, m: &AnimMetrics, require_flash_zero: bool) -> Vec<String> {
    if !m.ran {
        return Vec::new();
    }
    let mut out = Vec::new();
    if m.samples < MIN_DISTINCT_FRAMES {
        out.push(format!(
            "{name}: only {} post-trigger DXGI samples (need >= {MIN_DISTINCT_FRAMES}); empty/sparse data rejected",
            m.samples
        ));
    }
    if m.distinct_frames < MIN_DISTINCT_FRAMES {
        out.push(format!(
            "{name}: only {} visible image changes (need >= {MIN_DISTINCT_FRAMES})",
            m.distinct_frames
        ));
    }
    if m.active_span_ms < MIN_ACTIVE_SPAN_MS {
        out.push(format!(
            "{name}: active span {:.1}ms too short (need >= {MIN_ACTIVE_SPAN_MS}ms)",
            m.active_span_ms
        ));
    }
    if m.screen_fps < MIN_SCREEN_FPS {
        out.push(format!(
            "{name}: visible screen_fps {:.1} < {MIN_SCREEN_FPS:.0}",
            m.screen_fps
        ));
    }
    if m.dwm_fps < MIN_DWM_FPS {
        out.push(format!(
            "{name}: accumulated dwm_fps {:.1} < {MIN_DWM_FPS:.0}",
            m.dwm_fps
        ));
    }
    if m.max_gap_ms > MAX_MOTION_GAP_MS {
        out.push(format!(
            "{name}: max motion gap {:.2}ms > {MAX_MOTION_GAP_MS:.2}ms",
            m.max_gap_ms
        ));
    }
    if let Some(reason) = &m.coverage_error {
        out.push(format!("{name}: {reason}"));
    }
    if m.plate_frames != 0 {
        out.push(format!("{name}: {} static backing plate frames", m.plate_frames));
    }
    if m.first_frame_ms > 66.67 {
        out.push(format!("{name}: first change delayed {:.2}ms", m.first_frame_ms));
    }
    if require_flash_zero && m.blank_flash_frames > 0 {
        out.push(format!(
            "{name}: {} blank flash frames",
            m.blank_flash_frames
        ));
    }
    out
}

fn fps_fields(m: &AnimMetrics) -> String {
    if !m.ran {
        return "skipped".to_string();
    }
    format!(
        "samples={} frames={} first={:.1}ms span={:.1}ms motion={:.1}ms fps={:.1} dwm_fps={:.1} max_gap={:.2}ms tail={:.1}ms",
        m.samples,
        m.distinct_frames,
        m.first_frame_ms,
        m.active_span_ms,
        m.motion_span_ms,
        m.screen_fps,
        m.dwm_fps,
        m.max_gap_ms, m.tail_ms
    )
}

fn sample_high_speed<F: FnMut(f64)>(
    sampler: &ScreenSampler,
    total_ms: u64,
    sample_interval_us: u64,
    on_tick: F,
) -> Result<Vec<FrameSample>, String> {
    sampler.sample_burst(total_ms, sample_interval_us, on_tick)
}

fn query_process_memory_mb(pid: u32) -> Option<(f64, f64)> {
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut pmc = PROCESS_MEMORY_COUNTERS_EX {
            cb: size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
            ..Default::default()
        };
        let ok = K32GetProcessMemoryInfo(
            handle,
            &mut pmc as *mut PROCESS_MEMORY_COUNTERS_EX as *mut _,
            size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
        )
        .as_bool();
        let _ = windows::Win32::Foundation::CloseHandle(handle);
        if ok {
            let ws_mb = pmc.WorkingSetSize as f64 / (1024.0 * 1024.0);
            let priv_mb = pmc.PrivateUsage as f64 / (1024.0 * 1024.0);
            Some((ws_mb, priv_mb))
        } else {
            None
        }
    }
}

fn query_native_min_animate() -> Option<i32> {
    let cb_size = size_of::<ANIMATIONINFO>() as u32;
    let mut info = ANIMATIONINFO {
        cbSize: cb_size,
        iMinAnimate: 0,
    };
    unsafe {
        if SystemParametersInfoW(
            SPI_GETANIMATION,
            cb_size,
            Some(&mut info as *mut ANIMATIONINFO as *mut c_void),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
        .is_ok()
        {
            Some(info.iMinAnimate)
        } else {
            None
        }
    }
}

fn is_window_concealed_or_cloaked(hwnd: HWND) -> bool {
    unsafe {
        // WinFlow tags every concealed window. `WinFlowRegionCleared` is the
        // marker for the empty-region cloak used by WS_EX_NOREDIRECTIONBITMAP
        // windows (T3 Code), so it must count as concealment too.
        if !GetPropW(hwnd, w!("WinFlowConcealed")).0.is_null() {
            return true;
        }
        if !GetPropW(hwnd, w!("WinFlowRegionCleared")).0.is_null() {
            return true;
        }
        let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
        if (ex & WS_EX_LAYERED.0) != 0 {
            let mut alpha = 255u8;
            let mut flags = LAYERED_WINDOW_ATTRIBUTES_FLAGS(0);
            if GetLayeredWindowAttributes(hwnd, None, Some(&mut alpha), Some(&mut flags)).is_ok()
                && alpha < 250
            {
                return true;
            }
        }
        let style = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;
        !IsWindowVisible(hwnd).as_bool() || (style & WS_VISIBLE.0) == 0
    }
}

/// Fail the audit and gracefully stop the tested WinFlow process through its
/// shutdown event before exiting. Used for sampler/DXGI errors so a broken
/// measurement never leaves WinFlow running with a hidden window.
fn graceful_fail(msg: String) -> ! {
    eprintln!("\nE2E AUDIT ABORTED: {msg}");
    let _ = signal_winflow_shutdown();
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        let mutex_exists = unsafe {
            match OpenMutexW(
                SYNCHRONIZATION_ACCESS_RIGHTS(0x0010_0000),
                false,
                w!("Local\\WinFlowSingleInstanceMutex"),
            ) {
                Ok(handle) => {
                    let _ = windows::Win32::Foundation::CloseHandle(handle);
                    true
                }
                Err(_) => false,
            }
        };
        if !mutex_exists {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    std::process::exit(1);
}

fn unwrap_or_fail<T>(result: Result<T, String>, context: &str) -> T {
    match result {
        Ok(value) => value,
        Err(err) => graceful_fail(format!("{context}: {err}")),
    }
}

fn capture_static_or_fail(sampler: &ScreenSampler) -> FrameSample {
    unwrap_or_fail(sampler.capture_static(), "DXGI static capture failed")
}

fn signal_winflow_shutdown() -> bool {
    unsafe {
        if let Ok(evt) = OpenEventW(EVENT_MODIFY_STATE, false, w!("Local\\WinFlowShutdownEvent")) {
            let ok = SetEvent(evt).is_ok();
            let _ = windows::Win32::Foundation::CloseHandle(evt);
            return ok;
        }
        false
    }
}

fn stop_existing_winflow() {
    let _ = signal_winflow_shutdown();
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        let mutex_exists = unsafe {
            match OpenMutexW(
                SYNCHRONIZATION_ACCESS_RIGHTS(0x0010_0000),
                false,
                w!("Local\\WinFlowSingleInstanceMutex"),
            ) {
                Ok(h) => {
                    let _ = windows::Win32::Foundation::CloseHandle(h);
                    true
                }
                Err(_) => false,
            }
        };
        if !mutex_exists {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    thread::sleep(Duration::from_millis(200));
}

fn find_winflow_exe(use_debug: bool) -> PathBuf {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    if use_debug {
        return manifest_dir.join("target").join("debug").join("winflow.exe");
    }
    let release = manifest_dir.join("target").join("release").join("winflow.exe");
    if release.exists() {
        release
    } else {
        manifest_dir.join("winflow.exe")
    }
}

fn click_button_and_sample(
    sampler: &ScreenSampler,
    btn: (i32, i32),
    total_ms: u64,
    use_red: bool,
    start_blank: bool,
    check_color_flash: bool,
) -> (AnimMetrics, f64) {
    let mut down_done = false;
    let mut up_done = false;
    let mut click_up_ms = 85.0f64;

    let samples = unwrap_or_fail(
        sample_high_speed(sampler, total_ms, 1800, |t_ms| {
            if !down_done && t_ms >= 30.0 {
                down_done = true;
                send_mouse_move(btn.0, btn.1);
                thread::sleep(Duration::from_millis(2));
                send_mouse_button(true);
            }
            if !up_done && t_ms >= 85.0 {
                up_done = true;
                send_mouse_button(false);
                click_up_ms = t_ms;
            }
        }),
        "DXGI burst failed during click animation",
    );

    let metrics = analyze_animation(
        &samples,
        click_up_ms,
        use_red,
        start_blank,
        check_color_flash,
    );
    (metrics, click_up_ms)
}

fn click_minimize_and_sample(sampler: &ScreenSampler, hwnd: HWND) -> (AnimMetrics, f64) {
    let btn = find_minimize_button_center(hwnd);
    click_button_and_sample(sampler, btn, 560, true, false, true)
}

fn click_close_and_sample(sampler: &ScreenSampler, hwnd: HWND) -> AnimMetrics {
    let btn = find_close_button_center(hwnd);
    click_button_and_sample(sampler, btn, 760, false, false, true).0
}

fn interrupt_min_with_restore_and_sample(sampler: &ScreenSampler, hwnd: HWND) -> AnimMetrics {
    let btn = find_minimize_button_center(hwnd);
    let mut down_done = false;
    let mut up_done = false;
    let mut rest_done = false;
    let mut click_up_ms = 85.0f64;

    let samples = unwrap_or_fail(
        sample_high_speed(sampler, 700, 1800, |t_ms| {
            if !down_done && t_ms >= 30.0 {
                down_done = true;
                send_mouse_move(btn.0, btn.1);
                thread::sleep(Duration::from_millis(2));
                send_mouse_button(true);
            }
            if !up_done && t_ms >= 85.0 {
                up_done = true;
                send_mouse_button(false);
                click_up_ms = t_ms;
            }
            if up_done && !rest_done && t_ms >= click_up_ms + 135.0 {
                rest_done = true;
                unsafe {
                    let _ = ShowWindow(hwnd, SW_RESTORE);
                    let _ = SetForegroundWindow(hwnd);
                }
            }
        }),
        "DXGI burst failed during interrupt animation",
    );

    analyze_animation(&samples, click_up_ms, true, false, true)
}

fn restore_and_sample(
    sampler: &ScreenSampler,
    hwnd: HWND,
    start_blank: bool,
    check_color_flash: bool,
) -> Result<AnimMetrics, String> {
    let mut triggered = false;
    let mut trigger_ms = 30.0f64;

    let samples = sample_high_speed(sampler, 620, 1800, |t_ms| {
        if !triggered && t_ms >= 30.0 {
            triggered = true;
            trigger_ms = t_ms;
            unsafe {
                let _ = ShowWindow(hwnd, SW_RESTORE);
                let _ = SetForegroundWindow(hwnd);
            }
        }
    })?;

    Ok(analyze_animation(
        &samples,
        trigger_ms,
        true,
        start_blank,
        check_color_flash,
    ))
}

fn stop_child_gracefully(mut child: Child) -> Option<i32> {
    let _ = signal_winflow_shutdown();
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(3) {
        if let Ok(Some(status)) = child.try_wait() {
            return status.code();
        }
        thread::sleep(Duration::from_millis(50));
    }
    let _ = child.kill();
    let _ = child.wait();
    None
}

fn check_overlay_hidden() -> bool {
    unsafe {
        match FindWindowW(w!("WinFlowOverlayClass"), w!("WinFlow Overlay")) {
            Ok(h) if !h.is_invalid() => !IsWindowVisible(h).as_bool(),
            _ => true,
        }
    }
}

fn parse_burst_fps_from_stderr(stderr_text: &str) -> Vec<(u32, f64, f64)> {
    let mut out = Vec::new();
    for line in stderr_text.lines() {
        if let Some(rest) = line.strip_prefix("winflow: animation burst done ") {
            let mut frames = 0u32;
            let mut elapsed = 0.0f64;
            let mut fps = 0.0f64;
            for tok in rest.split_whitespace() {
                if let Some(v) = tok.strip_prefix("frames=") {
                    frames = v.parse().unwrap_or(0);
                } else if let Some(v) = tok.strip_prefix("elapsed=") {
                    elapsed = v.trim_end_matches("ms").parse().unwrap_or(0.0);
                } else if let Some(v) = tok.strip_prefix("effective_fps=") {
                    fps = v.parse().unwrap_or(0.0);
                }
            }
            out.push((frames, elapsed, fps));
        }
    }
    out
}

fn parse_prehold_ms_from_trace(trace_text: &str) -> Vec<f64> {
    let mut out = Vec::new();
    for line in trace_text.lines() {
        if line.contains("PreHoldFrame ") {
            for tok in line.split_whitespace() {
                if let Some(v) = tok.strip_prefix("elapsed_ms=") {
                    if let Ok(ms) = v.parse::<f64>() {
                        out.push(ms);
                    }
                }
            }
        }
    }
    out
}

fn parse_slow_anim_present_ms(trace_text: &str) -> Vec<f64> {
    let mut out = Vec::new();
    for line in trace_text.lines() {
        if line.contains("SlowAnimFrame") {
            for tok in line.split_whitespace() {
                if let Some(v) = tok.strip_prefix("present_ms=") {
                    if let Ok(ms) = v.parse::<f64>() {
                        out.push(ms);
                    }
                }
            }
        }
    }
    out
}

fn count_trace_marker(trace_text: &str, marker: &str) -> usize {
    trace_text.lines().filter(|line| line.contains(marker)).count()
}

/// Validate the tested WinFlow process itself, not just the captured pixels:
/// DXGI capture mode, every GPU burst, trace presence and animation event
/// counts, and the worst self-reported present stall.
fn validate_winflow_runtime(
    stderr_text: &str,
    trace_text: &str,
    bursts: &[(u32, f64, f64)],
    min_bursts: usize,
    min_minimize_start: usize,
    min_minimize_end: usize,
    min_frame_timing: usize,
) -> Vec<String> {
    let mut out = Vec::new();
    if stderr_text.contains("DWM-BitBlt->VRAM") {
        out.push(
            "window capture fell back to DWM-BitBlt->VRAM; DXGI capture is required".to_string(),
        );
    }
    if !stderr_text.contains("mode=DXGI-zero-copy") {
        out.push("tested winflow stderr does not report mode=DXGI-zero-copy".to_string());
    }
    if bursts.len() < min_bursts {
        out.push(format!(
            "GPU burst log missing: parsed {} < expected {min_bursts}",
            bursts.len()
        ));
    }
    for (idx, (frames, elapsed, fps)) in bursts.iter().enumerate() {
        if *frames == 0
            || !elapsed.is_finite()
            || *elapsed <= 0.0
            || !fps.is_finite()
            || *fps <= 0.0
        {
            out.push(format!(
                "GPU burst #{idx} invalid: frames={frames} elapsed={elapsed:.1} fps={fps:.1}"
            ));
        } else if *fps > 200.0 || (*frames as f64 * 1000.0 / elapsed - fps).abs() > 1.0 {
            // This fixture is fixed at 180 Hz. A few frames of rounding are
            // possible, but unpaced repeats are never a valid GPU benchmark.
            out.push(format!("GPU burst #{idx}: inconsistent or unpaced submissions ({frames}/{elapsed:.1}ms, {fps:.1} FPS)"));
        } else if *fps < MIN_SCREEN_FPS {
            out.push(format!(
                "GPU burst #{idx} effective_fps {fps:.1} < {MIN_SCREEN_FPS:.0}"
            ));
        }
    }
    if !trace_text.contains("TraceEnabled") {
        out.push("winflow trace log missing TraceEnabled header".to_string());
    }
    let starts = count_trace_marker(trace_text, "MinimizeStart");
    if starts < min_minimize_start {
        out.push(format!(
            "trace MinimizeStart count {starts} < expected {min_minimize_start}"
        ));
    }
    let ends = count_trace_marker(trace_text, "MinimizeEnd");
    if ends < min_minimize_end {
        out.push(format!(
            "trace MinimizeEnd count {ends} < expected {min_minimize_end}"
        ));
    }
    let frame_timing = count_trace_marker(trace_text, "FrameTiming");
    if frame_timing < min_frame_timing {
        out.push(format!(
            "trace FrameTiming count {frame_timing} < expected {min_frame_timing}"
        ));
    }
    out
}

fn bring_window_front(hwnd: HWND, activate: bool) {
    unsafe {
        if activate {
            let fg = GetForegroundWindow();
            let fg_tid = if !fg.is_invalid() {
                GetWindowThreadProcessId(fg, None)
            } else {
                0
            };
            let cur_tid = GetCurrentThreadId();
            if fg_tid != 0 && fg_tid != cur_tid {
                let _ = AttachThreadInput(cur_tid, fg_tid, true);
            }
            let _ = SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW,
            );
            let _ = SetWindowPos(
                hwnd,
                HWND_NOTOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW,
            );
            let _ = BringWindowToTop(hwnd);
            let _ = SetForegroundWindow(hwnd);
            if fg_tid != 0 && fg_tid != cur_tid {
                let _ = AttachThreadInput(cur_tid, fg_tid, false);
            }
        } else {
            let _ = SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
            let _ = SetWindowPos(
                hwnd,
                HWND_NOTOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
            let _ = SetWindowPos(
                hwnd,
                HWND_TOP,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
        }
    }
}

fn find_t3_code_window() -> Option<HWND> {
    struct Search {
        found: Option<HWND>,
    }
    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let state = &mut *(lparam.0 as *mut Search);
        if state.found.is_some() {
            return BOOL(0);
        }
        if !IsWindowVisible(hwnd).as_bool() {
            return BOOL(1);
        }
        let mut title_buf = [0u16; 256];
        if GetWindowTextW(hwnd, &mut title_buf) == 0 {
            return BOOL(1);
        }
        let mut class_buf = [0u16; 128];
        let clen = GetClassNameW(hwnd, &mut class_buf);
        let cls = String::from_utf16_lossy(&class_buf[..clen as usize]);
        if cls != "Chrome_WidgetWin_1" {
            return BOOL(1);
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 {
            return BOOL(1);
        }
        if let Ok(proc_h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
            let mut path_buf = [0u16; 512];
            let mut size = path_buf.len() as u32;
            let ok = QueryFullProcessImageNameW(
                proc_h,
                PROCESS_NAME_WIN32,
                windows::core::PWSTR(path_buf.as_mut_ptr()),
                &mut size,
            )
            .is_ok();
            let _ = windows::Win32::Foundation::CloseHandle(proc_h);
            if ok {
                let exe = String::from_utf16_lossy(&path_buf[..size as usize]).to_lowercase();
                if exe.contains("t3 code") {
                    state.found = Some(hwnd);
                    return BOOL(0);
                }
            }
        }
        BOOL(1)
    }
    let mut state = Search { found: None };
    unsafe {
        let _ = EnumWindows(Some(enum_proc), LPARAM(&mut state as *mut _ as isize));
    }
    state.found
}

fn find_t3_minimize_button(hwnd: HWND) -> (i32, i32) {
    let ext = get_ext_rect(hwnd);
    let mut min_x = i32::MAX;
    let mut max_x = i32::MIN;
    let mut min_y = i32::MAX;
    let mut max_y = i32::MIN;
    unsafe {
        let y_start = ext.top.max(0);
        let y_end = (ext.top + 100).min(ext.bottom);
        let x_start = (ext.right - 360).max(ext.left);
        for y in (y_start..y_end).step_by(4) {
            for x in (x_start..ext.right).step_by(4) {
                let lp = LPARAM(((y as u16 as u32) << 16 | (x as u16 as u32)) as isize);
                let hit = SendMessageW(hwnd, WM_NCHITTEST, WPARAM(0), lp).0 as u32;
                if hit == HTMINBUTTON {
                    min_x = min_x.min(x);
                    max_x = max_x.max(x);
                    min_y = min_y.min(y);
                    max_y = max_y.max(y);
                }
            }
        }
    }
    if min_x <= max_x && min_y <= max_y {
        ((min_x + max_x) / 2, (min_y + max_y) / 2)
    } else {
        (ext.right - 230, ext.top + 25)
    }
}

#[inline]
fn pixels_close(a: u32, b: u32, tol: u8) -> bool {
    let ab = (a & 0xFF) as u8;
    let ag = ((a >> 8) & 0xFF) as u8;
    let ar = ((a >> 16) & 0xFF) as u8;
    let bb = (b & 0xFF) as u8;
    let bg = ((b >> 8) & 0xFF) as u8;
    let br = ((b >> 16) & 0xFF) as u8;
    ab.abs_diff(bb) <= tol && ag.abs_diff(bg) <= tol && ar.abs_diff(br) <= tol
}

fn count_t3_distinct_match(s: &FrameSample, fg_ref: &FrameSample, bg_ref: &FrameSample) -> (usize, usize) {
    let mut comparable = 0usize;
    let mut matched = 0usize;
    for i in 0..24 {
        if !pixels_close(fg_ref.center_px[i], bg_ref.center_px[i], 14) {
            comparable += 1;
            if pixels_close(s.center_px[i], fg_ref.center_px[i], 10) {
                matched += 1;
            }
        }
    }
    (matched, comparable)
}

fn run_t3_benchmark(exe_path: &Path, manifest_dir: &Path, assert_pass: bool) {
    let Some(t3_hwnd) = find_t3_code_window() else {
        graceful_fail(
            "T3 Code window not found; T3 coverage is mandatory for the full audit".to_string(),
        );
    };
    let orig_iconic = unsafe { IsIconic(t3_hwnd).as_bool() };
    let orig_zoomed = unsafe { IsZoomed(t3_hwnd).as_bool() };
    let orig_native_anim = query_native_min_animate();

    let sampler = match ScreenSampler::new() {
        Ok(s) => s,
        Err(e) => graceful_fail(format!("DXGI sampler init failed for T3 benchmark: {e}")),
    };
    // A constant background makes the visible area of the real T3 window measurable
    // without counting redraws from whichever application would have focus next.
    let backdrop = spawn_test_windows(true);
    bring_window_front(backdrop.handles.backdrop, true);
    // Control measurement: raw T3 Restore WITHOUT WinFlow running
    unsafe {
        if IsIconic(t3_hwnd).as_bool() {
            let _ = ShowWindow(t3_hwnd, SW_RESTORE);
        }
        bring_window_front(t3_hwnd, true);
        if !IsZoomed(t3_hwnd).as_bool() {
            let _ = ShowWindow(t3_hwnd, SW_MAXIMIZE);
        }
        thread::sleep(Duration::from_millis(350));
        let _ = ShowWindow(t3_hwnd, windows::Win32::UI::WindowsAndMessaging::SW_MINIMIZE);
        thread::sleep(Duration::from_millis(350));
    }
    let raw_rest = match restore_and_sample(&sampler, t3_hwnd, true, false) {
        Ok(metrics) => metrics,
        Err(e) => {
            eprintln!("[Control] Raw T3 Restore unavailable (informational only): {e}");
            AnimMetrics::not_run()
        }
    };
    println!(
        "[Control] Raw T3 Restore (NO WinFlow): {}",
        fps_fields(&raw_rest)
    );
    thread::sleep(Duration::from_millis(350));

    let exe_dir = exe_path.parent().unwrap_or_else(|| Path::new("."));
    let stderr_path = exe_dir.join("e2e_t3_stderr.log");
    let trace_path = exe_dir.join("winflow-trace.log");
    let _ = fs::remove_file(&stderr_path);
    let _ = fs::remove_file(&trace_path);

    let stderr_file = fs::File::create(&stderr_path).expect("create t3 stderr log");
    let child = Command::new(exe_path)
        .args(["--allow-capture", "--test-parallel-hold", "--trace"])
        .current_dir(manifest_dir)
        .stderr(Stdio::from(stderr_file))
        .spawn()
        .expect("spawn winflow.exe for T3 benchmark");
    thread::sleep(Duration::from_millis(1200));
    let startup_memory = query_process_memory_mb(child.id());

    unsafe {
        if IsIconic(t3_hwnd).as_bool() {
            let _ = ShowWindow(t3_hwnd, SW_RESTORE);
        }
        bring_window_front(t3_hwnd, true);
        if !IsZoomed(t3_hwnd).as_bool() {
            let _ = ShowWindow(t3_hwnd, SW_MAXIMIZE);
        }
    }
    thread::sleep(Duration::from_millis(600));
    bring_window_front(backdrop.handles.backdrop, true);
    bring_window_front(t3_hwnd, true);
    thread::sleep(Duration::from_millis(200));
    let btn = find_t3_minimize_button(t3_hwnd);
    let mut down_done = false;
    let mut up_done = false;
    let mut click_up_ms = 85.0f64;
    let min_samples = unwrap_or_fail(
        sample_high_speed(&sampler, 620, 1800, |t_ms| {
            if !down_done && t_ms >= 30.0 {
                down_done = true;
                send_mouse_move(btn.0, btn.1);
                thread::sleep(Duration::from_millis(2));
                send_mouse_button(true);
            }
            if !up_done && t_ms >= 85.0 {
                up_done = true;
                send_mouse_button(false);
                click_up_ms = t_ms;
            }
        }),
        "DXGI burst failed during T3 minimize",
    );
    thread::sleep(Duration::from_millis(260));
    let minimized = unsafe { IsIconic(t3_hwnd).as_bool() } && check_overlay_hidden();
    let bg_ref = capture_static_or_fail(&sampler);
    let min_metrics = analyze_animation(&min_samples, click_up_ms, true, false, false);

    let fg_ref = min_samples
        .iter()
        .rfind(|s| s.t_ms < click_up_ms)
        .cloned()
        .unwrap_or_else(|| min_samples[0].clone());
    let early_matches: Vec<(f64, usize, usize, u32)> = min_samples
        .iter()
        .filter(|s| s.t_ms >= click_up_ms - 5.0 && s.t_ms <= click_up_ms + 180.0)
        .map(|s| {
            let (m, comp) = count_t3_distinct_match(s, &fg_ref, &bg_ref);
            (s.t_ms - click_up_ms, m, comp, s.acc_frames)
        })
        .collect();
    let mut reappear_flash_frames = 0usize;
    for (idx, &(_, m, comp, _)) in early_matches.iter().enumerate() {
        if comp >= 6 && m * 4 <= comp {
            if early_matches[idx + 1..]
                .iter()
                .any(|&(_, lm, lcomp, _)| lcomp >= 6 && lm * 2 >= lcomp)
            {
                reappear_flash_frames += 1;
            }
        }
    }

    let rest_metrics = unwrap_or_fail(
        restore_and_sample(&sampler, t3_hwnd, true, false),
        "DXGI burst failed during T3 restore",
    );
    thread::sleep(Duration::from_millis(300));
    let restored = unsafe { !IsIconic(t3_hwnd).as_bool() && IsZoomed(t3_hwnd).as_bool() }
        && !is_window_concealed_or_cloaked(t3_hwnd) && check_overlay_hidden();
    let t3_idle = std::env::args().any(|arg| arg == "--idle");
    let after_restore = query_process_memory_mb(child.id());
    let idle_memory = if t3_idle {
        thread::sleep(Duration::from_millis(21_500));
        query_process_memory_mb(child.id())
    } else { None };
    let fast_btn = find_t3_minimize_button(t3_hwnd);
    let mut fdown = false;
    let mut fup = false;
    let mut fup_ms = 48.0f64;
    let fast_samples = unwrap_or_fail(
        sample_high_speed(&sampler, 620, 1800, |t_ms| {
            if !fdown && t_ms >= 30.0 {
                fdown = true;
                send_mouse_move(fast_btn.0, fast_btn.1);
                thread::sleep(Duration::from_millis(2));
                send_mouse_button(true);
            }
            if !fup && t_ms >= 48.0 {
                fup = true;
                send_mouse_button(false);
                fup_ms = t_ms;
            }
        }),
        "DXGI burst failed during T3 fast minimize",
    );
    thread::sleep(Duration::from_millis(250));
    let fast_minimized = unsafe { IsIconic(t3_hwnd).as_bool() } && check_overlay_hidden();
    let fast_bg_ref = capture_static_or_fail(&sampler);
    let fast_fg_ref = fast_samples.iter().rfind(|s| s.t_ms < fup_ms).cloned().unwrap_or_else(|| fast_samples[0].clone());
    let mut fast_flash_frames = 0usize;
    let fast_early: Vec<(f64, usize, usize, u32)> = fast_samples
        .iter()
        .filter(|s| s.t_ms >= fup_ms - 5.0 && s.t_ms <= fup_ms + 180.0)
        .map(|s| {
            let (m, comp) = count_t3_distinct_match(s, &fast_fg_ref, &fast_bg_ref);
            (s.t_ms - fup_ms, m, comp, s.acc_frames)
        })
        .collect();
    for (idx, &(_, m, comp, _)) in fast_early.iter().enumerate() {
        if comp >= 6 && m * 4 <= comp {
            if fast_early[idx + 1..]
                .iter()
                .any(|&(_, lm, lcomp, _)| lcomp >= 6 && lm * 2 >= lcomp)
            {
                fast_flash_frames += 1;
            }
        }
    }
    let fast_min_metrics = analyze_animation(&fast_samples, fup_ms, true, false, false);

    // Stop WinFlow BEFORE restoring T3 to its original state, so cleanup
    // cannot add animation bursts or leave the window concealed.
    let exit_code = stop_child_gracefully(child);
    thread::sleep(Duration::from_millis(250));
    let stderr_text = fs::read_to_string(&stderr_path).unwrap_or_default();
    let trace_text = fs::read_to_string(&trace_path).unwrap_or_default();
    let bursts = parse_burst_fps_from_stderr(&stderr_text);
    let max_slow_present_ms = parse_slow_anim_present_ms(&trace_text)
        .iter()
        .copied()
        .fold(0.0f64, f64::max);

    unsafe {
        if orig_iconic {
            if !IsIconic(t3_hwnd).as_bool() {
                let _ = ShowWindow(
                    t3_hwnd,
                    windows::Win32::UI::WindowsAndMessaging::SW_MINIMIZE,
                );
            }
        } else {
            if IsIconic(t3_hwnd).as_bool() {
                let _ = ShowWindow(t3_hwnd, SW_RESTORE);
            }
            if orig_zoomed {
                if !IsZoomed(t3_hwnd).as_bool() {
                    let _ = ShowWindow(t3_hwnd, SW_MAXIMIZE);
                }
            } else if IsZoomed(t3_hwnd).as_bool() {
                let _ = ShowWindow(t3_hwnd, SW_RESTORE);
            }
            let _ = SetForegroundWindow(t3_hwnd);
        }
    }
    thread::sleep(Duration::from_millis(350));
    teardown_test_windows(backdrop);
    let t3_exists = unsafe { IsWindow(t3_hwnd).as_bool() };
    let t3_iconic = unsafe { IsIconic(t3_hwnd).as_bool() };
    let t3_zoomed = unsafe { IsZoomed(t3_hwnd).as_bool() };
    let t3_concealed = t3_exists && !orig_iconic && is_window_concealed_or_cloaked(t3_hwnd);
    let overlay_hidden = check_overlay_hidden();
    let post_native_anim = query_native_min_animate();

    println!("\n==================== T3 CODE BENCHMARK REPORT ====================");
    println!("T3 HWND={:?} min_btn={:?} exit={exit_code:?}", t3_hwnd, btn);
    println!(
        "T3 state             : exists={} iconic={}(orig {}) zoomed={}(orig {}) concealed={} overlay_hidden={}",
        t3_exists, t3_iconic, orig_iconic, t3_zoomed, orig_zoomed, t3_concealed, overlay_hidden
    );
    println!(
        "T3 Min (55ms click)  : samples={} frames={} first={:.1}ms span={:.1}ms motion={:.1}ms fps={:.1} dwm_fps={:.1} max_gap={:.2}ms vanish_flash={}",
        min_metrics.samples, min_metrics.distinct_frames, min_metrics.first_frame_ms, min_metrics.active_span_ms, min_metrics.motion_span_ms, min_metrics.screen_fps, min_metrics.dwm_fps, min_metrics.max_gap_ms, reappear_flash_frames
    );
    println!(
        "T3 Restore           : samples={} frames={} first={:.1}ms span={:.1}ms motion={:.1}ms fps={:.1} dwm_fps={:.1} max_gap={:.2}ms",
        rest_metrics.samples, rest_metrics.distinct_frames, rest_metrics.first_frame_ms, rest_metrics.active_span_ms, rest_metrics.motion_span_ms, rest_metrics.screen_fps, rest_metrics.dwm_fps, rest_metrics.max_gap_ms
    );
    println!(
        "T3 FastMin (18ms)    : samples={} frames={} first={:.1}ms span={:.1}ms motion={:.1}ms fps={:.1} dwm_fps={:.1} max_gap={:.2}ms vanish_flash={}",
        fast_min_metrics.samples, fast_min_metrics.distinct_frames, fast_min_metrics.first_frame_ms, fast_min_metrics.active_span_ms, fast_min_metrics.motion_span_ms, fast_min_metrics.screen_fps, fast_min_metrics.dwm_fps, fast_min_metrics.max_gap_ms, fast_flash_frames
    );
    let early_str: Vec<String> = early_matches.iter().take(20).map(|(dt, m, c, a)| format!("{dt:.1}:{m}/{c}(a{a})")).collect();
    println!("T3 Min timeline      : {}", early_str.join(" "));
    let fast_str: Vec<String> = fast_early.iter().take(20).map(|(dt, m, c, a)| format!("{dt:.1}:{m}/{c}(a{a})")).collect();
    println!("T3 FastMin timeline  : {}", fast_str.join(" "));
    for b in &bursts {
        println!("  [gpu burst] frames={} elapsed={:.1}ms fps={:.1}", b.0, b.1, b.2);
    }
    println!(
        "SPI_GETANIMATION     : before={:?} after={:?}",
        orig_native_anim, post_native_anim
    );
    println!(
        "Trace slow present   : max={max_slow_present_ms:.2}ms"
    );
    for line in trace_text.lines() {
        if line.contains("Mouse")
            || line.contains("PreHold")
            || line.contains("Minimize")
            || line.contains("CancelHold")
            || line.contains("Slow")
            || line.contains("OverlayClear")
        {
            println!("  [trace] {line}");
        }
    }
    println!("==================================================================");

    println!("T3 DXGI area checks  : plate={}/{}/{} flash={}/{}/{} restore_redraw_tail={:.1}ms",
        min_metrics.plate_frames, rest_metrics.plate_frames, fast_min_metrics.plate_frames,
        min_metrics.blank_flash_frames, rest_metrics.blank_flash_frames, fast_min_metrics.blank_flash_frames, rest_metrics.tail_ms);
    let mut t3_failures = Vec::new();
    println!("T3 memory (WS, private MB): startup={startup_memory:.2?} post_restore={after_restore:.2?} idle_21.5s={idle_memory:.2?}");
    if startup_memory.is_none() || after_restore.is_none() ||
        (t3_idle && idle_memory.is_none_or(|(ws,_)| ws>20.0)) {
        t3_failures.push("T3 memory query failed or idle working set exceeded 20 MB".to_string());
    }
    if !minimized || !restored || !fast_minimized {
        t3_failures.push(format!("T3 intermediate state: min={minimized} rest={restored} fast={fast_minimized}"));
    }
    if !t3_exists {
        t3_failures.push("T3 window disappeared during the benchmark".to_string());
    }
    if orig_iconic != t3_iconic {
        t3_failures.push(format!(
            "T3 iconic state not restored: original={orig_iconic} final={t3_iconic}"
        ));
    }
    if !orig_iconic && orig_zoomed != t3_zoomed {
        t3_failures.push(format!(
            "T3 zoomed state not restored: original={orig_zoomed} final={t3_zoomed}"
        ));
    }
    if t3_concealed {
        t3_failures.push("T3 window still concealed/cloaked after WinFlow shutdown".to_string());
    }
    if !overlay_hidden {
        t3_failures.push("WinFlow overlay still visible after T3 benchmark".to_string());
    }
    if exit_code != Some(0) {
        t3_failures.push(format!("winflow.exe did not exit cleanly: {exit_code:?}"));
    }
    if orig_native_anim.is_none() || post_native_anim != orig_native_anim {
        t3_failures.push(format!(
            "SPI_GETANIMATION changed: {orig_native_anim:?} -> {post_native_anim:?}"
        ));
    }
    if reappear_flash_frames > 0 || fast_flash_frames > 0 {
        t3_failures.push(format!(
            "T3 vanish_flash detected: normal={reappear_flash_frames} fast={fast_flash_frames}"
        ));
    }
    t3_failures.extend(validate_winflow_runtime(
        &stderr_text,
        &trace_text,
        &bursts,
        3,
        2,
        1,
        2,
    ));
    t3_failures.extend(anim_failures("T3 Min", &min_metrics, true));
    t3_failures.extend(anim_failures("T3 Restore", &rest_metrics, true));
    t3_failures.extend(anim_failures("T3 FastMin", &fast_min_metrics, true));
    if !t3_failures.is_empty() {
        eprintln!("\nT3 BENCHMARK FAILED:");
        for f in &t3_failures {
            eprintln!("  - {f}");
        }
        if assert_pass {
            std::process::exit(1);
        }
    } else {
        println!("\nT3 CODE BENCHMARK PASSED!");
    }
}

fn main() {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }

    let use_debug = std::env::args().any(|a| a == "--debug");
    let exe_path = find_winflow_exe(use_debug);
    assert!(
        exe_path.exists(),
        "winflow.exe not found at {}",
        exe_path.display()
    );

    stop_existing_winflow();
    let orig_native_anim = query_native_min_animate();
    let quick_mode = std::env::args().any(|a| a == "--quick");
    let max_only = std::env::args().any(|a| a == "--max-only");
    let t3_only = std::env::args().any(|a| a == "--t3-only");
    if t3_only {
        let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        run_t3_benchmark(&exe_path, &manifest_dir, true);
        return;
    }
    if std::env::args().any(|a| a == "--probe-click") {
        let win_res = spawn_test_windows(false);
        thread::sleep(Duration::from_millis(350));
        unsafe {
            let _ = SetWindowPos(
                win_res.handles.app1,
                HWND_TOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE,
            );
            let _ = SetForegroundWindow(win_res.handles.app1);
        }
        thread::sleep(Duration::from_millis(200));
        let ext = get_ext_rect(win_res.handles.app1);
        let btn = find_minimize_button_center(win_res.handles.app1);
        eprintln!(
            "[probe-click] ext=({},{},{},{}) btn={:?}",
            ext.left, ext.top, ext.right, ext.bottom, btn
        );
        send_mouse_move(btn.0, btn.1);
        thread::sleep(Duration::from_millis(10));
        send_mouse_button(true);
        thread::sleep(Duration::from_millis(60));
        send_mouse_button(false);
        thread::sleep(Duration::from_millis(400));
        let iconic = unsafe { IsIconic(win_res.handles.app1).as_bool() };
        let zoomed = unsafe { IsZoomed(win_res.handles.app1).as_bool() };
        eprintln!("[probe-click] after click: iconic={iconic} zoomed={zoomed}");
        teardown_test_windows(win_res);
        return;
    }

    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let exe_dir = exe_path.parent().unwrap_or_else(|| Path::new("."));
    let stderr_path = exe_dir.join("e2e_audit_stderr.log");
    let trace_path = exe_dir.join("winflow-trace.log");
    let _ = fs::remove_file(&stderr_path);
    let _ = fs::remove_file(&trace_path);

    let win_res = spawn_test_windows(false);
    thread::sleep(Duration::from_millis(350));

    bring_window_front(win_res.handles.backdrop, true);
    bring_window_front(win_res.handles.app2, true);
    thread::sleep(Duration::from_millis(200));
    bring_window_front(win_res.handles.app1, true);
    thread::sleep(Duration::from_millis(250));

    let stderr_file = fs::File::create(&stderr_path).expect("create stderr log");
    let child = Command::new(&exe_path)
        .args(["--allow-capture", "--test-parallel-hold", "--trace"])
        .current_dir(&manifest_dir)
        .stderr(Stdio::from(stderr_file))
        .spawn()
        .expect("spawn winflow.exe (must run elevated for release requireAdministrator)");

    let pid = child.id();
    thread::sleep(Duration::from_millis(1200));

    let sampler = match ScreenSampler::new() {
        Ok(s) => s,
        Err(e) => {
            let _ = stop_child_gracefully(child);
            teardown_test_windows(win_res);
            graceful_fail(format!("DXGI sampler init failed: {e}"));
        }
    };
    let mut base_sample = capture_static_or_fail(&sampler);
    if base_sample.red_px <= 50_000 {
        bring_window_front(win_res.handles.backdrop, true);
        bring_window_front(win_res.handles.app2, true);
        bring_window_front(win_res.handles.app1, true);
        thread::sleep(Duration::from_millis(300));
        base_sample = capture_static_or_fail(&sampler);
    }
    let baseline_red_px = base_sample.red_px;
    if baseline_red_px <= 50_000 {
        let fg = unsafe { GetForegroundWindow() };
        eprintln!(
            "DEBUG baseline fail: dxgi_dense_red={} fg={:?} app1={:?}",
            base_sample.red_px, fg, win_res.handles.app1
        );
        let _ = stop_child_gracefully(child);
        teardown_test_windows(win_res);
        graceful_fail(format!(
            "App1 red window baseline unexpectedly small: {baseline_red_px}"
        ));
    }

    let mem_startup = query_process_memory_mb(pid);

    let (
        min1,
        min1_iconic,
        min1_overlay_hidden,
        min1_residual_px,
        rest1,
        rest1_iconic,
        rest1_concealed,
        rest1_overlay_hidden,
        rest1_after_px,
        _base_blue_px,
        close_metrics,
        app2_closed,
        close_residual_blue,
        close_overlay_hidden,
    ) = if !max_only {
        // Warm App2 once so Close test also has a fresh snapshot.
        bring_window_front(win_res.handles.app2, true);
        thread::sleep(Duration::from_millis(450));
        bring_window_front(win_res.handles.app1, true);
        thread::sleep(Duration::from_millis(450));

        // --- Test 1: Minimize App1 ---
        let pre_rect = get_ext_rect(win_res.handles.app1);
        let pre_btn = find_minimize_button_center(win_res.handles.app1);
        let (min1, _) = click_minimize_and_sample(&sampler, win_res.handles.app1);
        thread::sleep(Duration::from_millis(250));
        let min1_iconic = unsafe { IsIconic(win_res.handles.app1).as_bool() };
        let min1_zoomed = unsafe { IsZoomed(win_res.handles.app1).as_bool() };
        let min1_rect = get_ext_rect(win_res.handles.app1);
        let min1_overlay_hidden = check_overlay_hidden();
        let min1_residual_px = capture_static_or_fail(&sampler).red_px;
        println!(
            "[Diag Min1] pre_rect=({},{},{},{}) btn={:?} post_rect=({},{},{},{}) zoomed={}",
            pre_rect.left, pre_rect.top, pre_rect.right, pre_rect.bottom,
            pre_btn,
            min1_rect.left, min1_rect.top, min1_rect.right, min1_rect.bottom,
            min1_zoomed
        );

        // --- Test 2: Restore App1 ---
        let rest1 = unwrap_or_fail(
            restore_and_sample(&sampler, win_res.handles.app1, true, true),
            "DXGI burst failed during App1 restore",
        );
        thread::sleep(Duration::from_millis(300));
        let rest1_iconic = unsafe { IsIconic(win_res.handles.app1).as_bool() };
        let rest1_concealed = is_window_concealed_or_cloaked(win_res.handles.app1);
        let rest1_overlay_hidden = check_overlay_hidden();
        let rest1_after_px = capture_static_or_fail(&sampler).red_px;

        // --- Test 3: Click Close App2 (Blue) ---
        bring_window_front(win_res.handles.app2, true);
        thread::sleep(Duration::from_millis(500));
        let base_blue_px = capture_static_or_fail(&sampler).blue_px;
        let close_metrics = click_close_and_sample(&sampler, win_res.handles.app2);
        thread::sleep(Duration::from_millis(250));
        let app2_closed = unsafe { !IsWindow(win_res.handles.app2).as_bool() };
        let close_residual_blue = capture_static_or_fail(&sampler).blue_px;
        let close_overlay_hidden = check_overlay_hidden();

        (
            min1,
            min1_iconic,
            min1_overlay_hidden,
            min1_residual_px,
            rest1,
            rest1_iconic,
            rest1_concealed,
            rest1_overlay_hidden,
            rest1_after_px,
            base_blue_px,
            close_metrics,
            app2_closed,
            close_residual_blue,
            close_overlay_hidden,
        )
    } else {
        let skipped = AnimMetrics::not_run();
        (
            skipped.clone(),
            true,
            true,
            0,
            skipped.clone(),
            false,
            false,
            true,
            baseline_red_px,
            0,
            skipped,
            true,
            0,
            true,
        )
    };

    // --- Test 3B: Maximized App1 (2560x1504) Min & Restore + Mid-Flight Interrupt ---
    bring_window_front(win_res.handles.backdrop, true);
    bring_window_front(win_res.handles.app1, true);
    unsafe {
        let _ = ShowWindow(win_res.handles.app1, SW_MAXIMIZE);
    }
    thread::sleep(Duration::from_millis(450));
    let max_baseline_px = capture_static_or_fail(&sampler).red_px;
    let (max_min, _) = click_minimize_and_sample(&sampler, win_res.handles.app1);
    thread::sleep(Duration::from_millis(250));
    let max_rest = unwrap_or_fail(
        restore_and_sample(&sampler, win_res.handles.app1, true, true),
        "DXGI burst failed during maximized restore",
    );
    thread::sleep(Duration::from_millis(250));
    let max_rest_concealed = is_window_concealed_or_cloaked(win_res.handles.app1);
    let max_rest_after_px = capture_static_or_fail(&sampler).red_px;

    // Mid-flight interruption (Minimize interrupted at 135ms by Restore) on maximized window
    let interrupt_metrics = interrupt_min_with_restore_and_sample(&sampler, win_res.handles.app1);
    thread::sleep(Duration::from_millis(250));
    let interrupt_concealed = is_window_concealed_or_cloaked(win_res.handles.app1);
    let interrupt_after_px = capture_static_or_fail(&sampler).red_px;

    let mut stress_failures: Vec<String> = Vec::new();
    let mut stress_min_fps = f64::INFINITY;
    let mut stress_rest_fps = f64::INFINITY;
    let mut stress_max_gap = 0.0f64;
    let mut stress_plates = 0;

    let (
        cold_min,
        cold_rest,
        cold_rest_concealed,
        cold_rest_after_px,
        mem_post_stress,
        mem_idle_trimmed,
    ) = if !max_only {
        // Return App1 back to restored normal window size for stress & cold-wake checks
        unsafe {
            let _ = ShowWindow(win_res.handles.app1, SW_RESTORE);
        }
        thread::sleep(Duration::from_millis(350));

        // --- Test 4: 5x Stress Min/Restore ---
        for cycle in 0..5 {
            bring_window_front(win_res.handles.backdrop, true);
            bring_window_front(win_res.handles.app1, true);
            thread::sleep(Duration::from_millis(150));
            let (m, _) = click_minimize_and_sample(&sampler, win_res.handles.app1);
            stress_plates += m.plate_frames;
            stress_min_fps = stress_min_fps.min(m.screen_fps);
            stress_max_gap = stress_max_gap.max(m.max_gap_ms);
            stress_failures.extend(anim_failures(&format!("Stress#{cycle} Min"), &m, true));
            thread::sleep(Duration::from_millis(120));
            let r = unwrap_or_fail(
                restore_and_sample(&sampler, win_res.handles.app1, true, true),
                &format!("DXGI burst failed during stress restore cycle {cycle}"),
            );
            stress_plates += r.plate_frames;
            stress_rest_fps = stress_rest_fps.min(r.screen_fps);
            stress_max_gap = stress_max_gap.max(r.max_gap_ms);
            stress_failures.extend(anim_failures(&format!("Stress#{cycle} Rest"), &r, true));
            thread::sleep(Duration::from_millis(150));
        }
        let mem_post_stress = query_process_memory_mb(pid);

        // --- Test 5: 21.5s Idle Memory Trim + Cold-Wake Min/Restore ---
        bring_window_front(win_res.handles.backdrop, true);
        bring_window_front(win_res.handles.app1, true);
        thread::sleep(Duration::from_millis(120));
        if !quick_mode {
            thread::sleep(Duration::from_millis(21_500));
        }
        let mem_idle_trimmed = query_process_memory_mb(pid);

        let (cold_min, _) = click_minimize_and_sample(&sampler, win_res.handles.app1);
        thread::sleep(Duration::from_millis(200));
        let cold_rest = unwrap_or_fail(
            restore_and_sample(&sampler, win_res.handles.app1, true, true),
            "DXGI burst failed during cold-wake restore",
        );
        thread::sleep(Duration::from_millis(250));
        let cold_rest_concealed = is_window_concealed_or_cloaked(win_res.handles.app1);
        let cold_rest_after_px = capture_static_or_fail(&sampler).red_px;
        (
            cold_min,
            cold_rest,
            cold_rest_concealed,
            cold_rest_after_px,
            mem_post_stress,
            mem_idle_trimmed,
        )
    } else {
        let skipped = AnimMetrics::not_run();
        let mem_now = query_process_memory_mb(pid);
        (
            skipped.clone(),
            skipped,
            false,
            baseline_red_px,
            mem_now,
            mem_now,
        )
    };

    // --- Test 6: Graceful Shutdown ---
    let exit_code = stop_child_gracefully(child);
    thread::sleep(Duration::from_millis(200));
    let post_shutdown_native_anim = query_native_min_animate();
    let app1_final_concealed = is_window_concealed_or_cloaked(win_res.handles.app1);
    let shutdown_overlay_hidden = check_overlay_hidden();

    teardown_test_windows(win_res);

    let stderr_text = fs::read_to_string(&stderr_path).unwrap_or_default();
    let trace_text = fs::read_to_string(&trace_path).unwrap_or_default();
    let bursts = parse_burst_fps_from_stderr(&stderr_text);
    let preholds = parse_prehold_ms_from_trace(&trace_text);

    let min_burst_fps = bursts.iter().map(|b| b.2).fold(f64::INFINITY, f64::min);
    let avg_burst_fps = if bursts.is_empty() {
        0.0
    } else {
        bursts.iter().map(|b| b.2).sum::<f64>() / bursts.len() as f64
    };
    let max_prehold_ms = preholds.iter().copied().fold(0.0f64, f64::max);
    let max_slow_present_ms = parse_slow_anim_present_ms(&trace_text)
        .iter()
        .copied()
        .fold(0.0f64, f64::max);
    let fmt_mem = |m: Option<(f64, f64)>| match m {
        Some((ws, private)) => format!("WS={ws:.2} MB | Private={private:.2} MB"),
        None => "QUERY FAILED".to_string(),
    };

    println!("\n==================== WINFLOW E2E AUDIT REPORT ====================");
    println!("Target binary        : {}", exe_path.display());
    println!("Memory (Startup)     : {}", fmt_mem(mem_startup));
    println!("Memory (Post-Stress) : {}", fmt_mem(mem_post_stress));
    if !quick_mode && !max_only {
        println!("Memory (Idle 21.5s)  : {}", fmt_mem(mem_idle_trimmed));
    }
    println!(
        "Minimize (App1)      : {} px={}->{} blank_flash={} iconic={} overlay_hidden={} residual={}",
        fps_fields(&min1), min1.start_color_px, min1.end_color_px, min1.blank_flash_frames, min1_iconic, min1_overlay_hidden, min1_residual_px
    );
    println!(
        "Restore  (App1)      : {} px={}->{} iconic={} concealed={} overlay_hidden={} restored={}/{}",
        fps_fields(&rest1), rest1.start_color_px, rest1.end_color_px, rest1_iconic, rest1_concealed, rest1_overlay_hidden, rest1_after_px, baseline_red_px
    );
    println!(
        "Close    (App2)      : {} px={}->{} blank_flash={} closed={} overlay_hidden={} residual={}",
        fps_fields(&close_metrics), close_metrics.start_color_px, close_metrics.end_color_px, close_metrics.blank_flash_frames, app2_closed, close_overlay_hidden, close_residual_blue
    );
    println!(
        "Max-Win  Minimize    : {} blank_flash={}",
        fps_fields(&max_min), max_min.blank_flash_frames
    );
    println!(
        "Max-Win  Restore     : {} concealed={} restored={}/{}",
        fps_fields(&max_rest), max_rest_concealed, max_rest_after_px, max_baseline_px
    );
    println!(
        "Interrupt Min->Rest  : {} concealed={} restored={}/{}",
        fps_fields(&interrupt_metrics), interrupt_concealed, interrupt_after_px, max_baseline_px
    );
    println!(
        "Cold-Wake Minimize   : {} blank_flash={}",
        fps_fields(&cold_min), cold_min.blank_flash_frames
    );
    println!(
        "Cold-Wake Restore    : {} concealed={} restored={}/{}",
        fps_fields(&cold_rest), cold_rest_concealed, cold_rest_after_px, baseline_red_px
    );
    println!(
        "Stress 5x Min/Rest   : min_fps={:.1} min_rest_fps={:.1} worst_gap={:.2}ms failures={}",
        if stress_min_fps.is_finite() { stress_min_fps } else { 0.0 },
        if stress_rest_fps.is_finite() { stress_rest_fps } else { 0.0 },
        stress_max_gap,
        stress_failures.len()
    );
    println!(
        "GPU Thread Bursts    : count={} avg_effective_fps={:.1} min_effective_fps={:.1} max_prehold_ms={:.2} max_slow_present_ms={:.2}",
        bursts.len(), avg_burst_fps, if min_burst_fps.is_finite() { min_burst_fps } else { 0.0 }, max_prehold_ms, max_slow_present_ms
    );
    println!(
        "Shutdown             : exit_code={:?} native_anim_before={:?} native_anim_after={:?} app1_concealed={} overlay_hidden={}",
        exit_code, orig_native_anim, post_shutdown_native_anim, app1_final_concealed, shutdown_overlay_hidden
    );
    println!("==================================================================");

    println!("DXGI plate frames    : min={} rest={} close={} max_min={} max_rest={} interrupt={} cold_min={} cold_rest={} stress={}",
        min1.plate_frames, rest1.plate_frames, close_metrics.plate_frames, max_min.plate_frames,
        max_rest.plate_frames, interrupt_metrics.plate_frames, cold_min.plate_frames, cold_rest.plate_frames, stress_plates);
    let mut failures: Vec<String> = Vec::new();
    if mem_startup.is_none() {
        failures.push("Startup memory query failed (empty data)".to_string());
    }
    if !max_only && mem_post_stress.is_none() {
        failures.push("Post-stress memory query failed (empty data)".to_string());
    }
    if !quick_mode && !max_only {
        match mem_idle_trimmed {
            Some((ws, _)) if ws <= 20.0 => {}
            Some((ws, _)) => {
                failures.push(format!("Idle WorkingSet too high: {ws:.2} MB > 20.0 MB"))
            }
            None => failures.push("Idle memory query failed (empty data)".to_string()),
        }
    }

    if !max_only {
        failures.extend(anim_failures("Minimize (App1)", &min1, true));
        failures.extend(anim_failures("Restore (App1)", &rest1, true));
        failures.extend(anim_failures("Close (App2)", &close_metrics, true));
        failures.extend(anim_failures("Cold-Wake Minimize", &cold_min, true));
        failures.extend(anim_failures("Cold-Wake Restore", &cold_rest, true));
        failures.extend(stress_failures);
    }
    failures.extend(anim_failures("Max-Win Minimize", &max_min, true));
    failures.extend(anim_failures("Max-Win Restore", &max_rest, true));

    // The interrupt keeps its original DWM-rate gate; empty or sparse data is
    // still rejected so a failed burst cannot pass silently.
    if let Some(reason) = &interrupt_metrics.coverage_error {
        failures.push(format!("Interrupt: {reason}"));
    }
    if interrupt_metrics.plate_frames > 0 || interrupt_metrics.blank_flash_frames > 0 {
        failures.push(format!("Interrupt: plate={} flash={}", interrupt_metrics.plate_frames, interrupt_metrics.blank_flash_frames));
    }
    if interrupt_metrics.ran {
        if interrupt_metrics.samples < MIN_DISTINCT_FRAMES
            || interrupt_metrics.distinct_frames < MIN_DISTINCT_FRAMES
        {
            failures.push(format!(
                "Interrupt Min->Rest: only {} samples / {} changes; empty/sparse data rejected",
                interrupt_metrics.samples, interrupt_metrics.distinct_frames
            ));
        }
        if interrupt_metrics.dwm_fps < MIN_DWM_FPS {
            failures.push(format!(
                "Interrupt Min->Rest: dwm_fps {:.1} < {MIN_DWM_FPS:.0}",
                interrupt_metrics.dwm_fps
            ));
        }
    }

    if !min1_iconic || !min1_overlay_hidden || min1_residual_px > 400 {
        failures.push(format!("Minimize end state dirty: iconic={min1_iconic} overlay_hidden={min1_overlay_hidden} residual={min1_residual_px}"));
    }
    if rest1_iconic || rest1_concealed || !rest1_overlay_hidden || rest1_after_px < (baseline_red_px * 9 / 10) {
        failures.push(format!("Restore integrity failed: iconic={rest1_iconic} concealed={rest1_concealed} overlay_hidden={rest1_overlay_hidden} px={rest1_after_px}/{baseline_red_px}"));
    }
    if !app2_closed || !close_overlay_hidden || close_residual_blue > 400 {
        failures.push(format!("Close integrity failed: closed={app2_closed} overlay_hidden={close_overlay_hidden} residual_blue={close_residual_blue}"));
    }
    if max_rest_concealed || max_rest_after_px < (max_baseline_px * 9 / 10) {
        failures.push(format!("Maximized integrity failed: concealed={max_rest_concealed} px={max_rest_after_px}/{max_baseline_px}"));
    }
    if interrupt_concealed || interrupt_after_px < (max_baseline_px * 9 / 10) {
        failures.push(format!("Interrupt Min->Rest failed: concealed={interrupt_concealed} px={interrupt_after_px}/{max_baseline_px}"));
    }
    if cold_rest_concealed || cold_rest_after_px < (baseline_red_px * 9 / 10) {
        failures.push(format!("Cold-wake restore failed: concealed={cold_rest_concealed} px={cold_rest_after_px}/{baseline_red_px}"));
    }
    if exit_code != Some(0)
        || app1_final_concealed
        || !shutdown_overlay_hidden
        || orig_native_anim.is_none()
        || post_shutdown_native_anim != orig_native_anim
    {
        failures.push(format!("Clean shutdown failed: exit={exit_code:?} concealed={app1_final_concealed} overlay_hidden={shutdown_overlay_hidden} anim={post_shutdown_native_anim:?}/{orig_native_anim:?}"));
    }

    let (min_bursts, min_start, min_end, min_timing) = if max_only {
        (3, 2, 2, 2)
    } else {
        (17, 8, 8, 8)
    };
    failures.extend(validate_winflow_runtime(
        &stderr_text,
        &trace_text,
        &bursts,
        min_bursts,
        min_start,
        min_end,
        min_timing,
    ));

    if !quick_mode && !max_only && find_t3_code_window().is_none() {
        failures.push(
            "T3 Code window not found; T3 coverage is mandatory in the full audit".to_string(),
        );
    }

    // Keep both suites observable on failure. Release the DXGI observer before
    // entering the T3 benchmark, even when an earlier fixture failed.
    drop(sampler);
    if !failures.is_empty() {
        eprintln!("\nFAILED CHECKS:");
        for f in &failures { eprintln!("  - {f}"); }
    }
    if !quick_mode && !max_only {
        run_t3_benchmark(&exe_path, &manifest_dir, true);
    }
    if !failures.is_empty() {
        std::process::exit(1);
    } else {
        println!("\nALL WINFLOW E2E AUDIT CHECKS PASSED!");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(t_ms: f64, red: u32, hash: u64, acc: u32) -> FrameSample {
        FrameSample {
            t_ms,
            grid: Arc::from([]), plate_width: [0; 2],
            red_px: red,
            blue_px: red,
            grid_hash: hash,
            acc_frames: acc,
            center_px: [0; 24],
        }
    }

    #[test]
    fn over_submission_fails_even_with_a_high_average() {
        let failures = validate_winflow_runtime("mode=DXGI-zero-copy", "TraceEnabled", &[(751,350.1,2144.8)],1,0,0,0);
        assert!(failures.iter().any(|s| s.contains("unpaced")));
    }

    fn t3_scene(t_ms: f64, percent: usize) -> FrameSample {
        let mut s = sample(t_ms, 0, t_ms as u64, 1);
        let total = grid::GRID_W*grid::GRID_H;
        let mut cells = vec![0x704890;total];
        cells[..total*percent/100].fill(0xf3f3f3);
        s.grid = cells.into();
        s
    }

    #[test]
    fn insufficient_motion_is_not_mislabelled_as_a_plate() {
        let frames = [t3_scene(0.,0), t3_scene(185.,20), t3_scene(370.,100)];
        let m = analyze_animation(&frames, 10.,true,true,false);
        assert_eq!(m.plate_frames,0);
        assert!(m.coverage_error.is_some());
        assert!(anim_failures("T3", &m,true).iter().any(|e| e.contains("coverage")));
    }

    #[test]
    fn grid_detects_a_full_background_or_a_flash_during_restore() {
        let mut frames = vec![t3_scene(0.,0),t3_scene(40.,100)];
        for i in 1..=10 { frames.push(t3_scene(45.+i as f64*28.,i*10)); }
        let (plates,flashes,err)=t3_integrity(&frames, 10.,true);
        assert_eq!(plates,1);
        assert!(flashes > 0);
        assert!(err.is_none());
        frames.remove(1);
        assert_eq!(t3_integrity(&frames,10.,true),(0,0,None));
    }

    #[test]
    fn motion_gap_before_final_geometry_still_fails() {
        let mut frames = vec![t3_scene(0.,0)];
        for i in 1..=20 {frames.push(t3_scene(20.+i as f64*10.,i*5));}
        frames.last_mut().unwrap().t_ms=330.;
        frames.push(t3_scene(530.,100));
        let m=analyze_animation(&frames,10.,true,true,false);
        assert_eq!(m.tail_ms,200.);
        assert_eq!(m.max_gap_ms,120.);
        assert!(anim_failures("T3",&m,true).iter().any(|s|s.contains("gap")));
    }

    fn steady(start: f64, end: f64, step: f64, red: u32, hash_base: u64) -> Vec<FrameSample> {
        let mut out = Vec::new();
        let mut t = start;
        let mut i = 0u64;
        while t <= end {
            out.push(sample(t, red, hash_base.wrapping_add(i), 1));
            t += step;
            i += 1;
        }
        out
    }

    #[test]
    fn blank_flash_is_detected_on_minimize_samples() {
        let mut samples = steady(0.0, 30.0, 2.0, 100_000, 1);
        samples.push(sample(32.0, 100_000, 10, 1));
        samples.push(sample(40.0, 1_000, 11, 1));
        samples.push(sample(46.0, 100_000, 12, 1));
        samples.extend(steady(48.0, 200.0, 5.0, 100_000, 20));
        let m = analyze_animation(&samples, 30.0, true, false, true);
        assert!(
            m.blank_flash_frames > 0,
            "synthetic blank flash must be detected"
        );
        assert!(!anim_failures("flash", &m, true).is_empty());
    }

    #[test]
    fn natural_restore_from_blank_is_not_a_flash() {
        let mut samples = vec![sample(0.0, 0, 1, 1), sample(28.0, 0, 2, 1)];
        let mut t = 31.0;
        let mut i = 0u32;
        while t <= 220.0 {
            let red = (((t - 30.0) / 190.0) * 100_000.0) as u32;
            samples.push(sample(t, red, 100 + i as u64, 1));
            t += 5.0;
            i += 1;
        }
        let m = analyze_animation(&samples, 30.0, true, true, true);
        assert_eq!(
            m.blank_flash_frames, 0,
            "a restore that starts from the blank minimized state is not a flash"
        );
    }

    #[test]
    fn restore_flash_after_appearance_is_still_detected() {
        let mut samples = vec![sample(0.0, 0, 1, 1)];
        let mut t = 31.0;
        let mut i = 0u32;
        // Natural 0 -> full appearance.
        while t <= 60.0 {
            let red = (((t - 30.0) / 30.0) * 100_000.0) as u32;
            samples.push(sample(t, red, 100 + i as u64, 1));
            t += 5.0;
            i += 1;
        }
        // Real flash after the window already appeared.
        samples.push(sample(80.0, 0, 200, 1));
        samples.push(sample(90.0, 100_000, 201, 1));
        samples.extend(steady(95.0, 180.0, 5.0, 100_000, 300));
        let m = analyze_animation(&samples, 30.0, true, true, true);
        assert!(
            m.blank_flash_frames > 0,
            "a drop after the restore appearance must still count as a flash"
        );
    }

    #[test]
    fn long_stall_fails_motion_gap_and_fps() {
        let mut samples = steady(20.0, 40.0, 2.0, 100_000, 1);
        let mut t = 41.0;
        for i in 0..12u64 {
            samples.push(sample(t, 90_000, 100 + i, 1));
            t += 8.33;
        }
        t += 60.0;
        for i in 0..12u64 {
            samples.push(sample(t, 80_000, 200 + i, 1));
            t += 8.33;
        }
        let m = analyze_animation(&samples, 40.0, true, false, false);
        assert!(
            m.max_gap_ms > 33.34,
            "long stall must be visible in max gap, got {:.2}ms",
            m.max_gap_ms
        );
        let fails = anim_failures("stall", &m, false);
        assert!(
            fails.iter().any(|f| f.contains("max motion gap") || f.contains("screen_fps")),
            "long stall must fail a gate: {fails:?}"
        );
    }

    #[test]
    fn accumulated_frames_do_not_inflate_visible_fps() {
        // Visible image updates at ~60 FPS while DWM reports three accumulated
        // composites per acquisition. screen_fps must remain ~60 and the
        // strict dual-rate gate must fail.
        let mut samples = Vec::new();
        let mut t = 0.0;
        let mut i = 0u32;
        while t <= 400.0 {
            samples.push(sample(t, 100_000, 1000 + i as u64, 3));
            t += 16.67;
            i += 1;
        }
        let m = analyze_animation(&samples, 30.0, true, false, false);
        assert!(
            m.dwm_fps >= 150.0,
            "accumulated estimate should stay high, got {:.1}",
            m.dwm_fps
        );
        assert!(
            m.screen_fps < MIN_SCREEN_FPS,
            "visible fps must not be inflated by AccumulatedFrames, got {:.1}",
            m.screen_fps
        );
        let fails = anim_failures("inflated", &m, false);
        assert!(
            fails.iter().any(|f| f.contains("visible screen_fps")),
            "inflated accumulation must fail the visible fps gate: {fails:?}"
        );
    }

    #[test]
    fn empty_and_sparse_bursts_are_rejected() {
        let empty = analyze_animation(&[], 30.0, true, false, false);
        assert!(!anim_failures("empty", &empty, false).is_empty());

        let two = vec![sample(31.0, 100_000, 1, 1), sample(120.0, 100_000, 2, 1)];
        let sparse = analyze_animation(&two, 30.0, true, false, false);
        assert!(sparse.screen_fps < MIN_SCREEN_FPS);
        assert!(!anim_failures("sparse", &sparse, false).is_empty());
    }
}
