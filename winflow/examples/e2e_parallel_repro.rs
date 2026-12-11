//! End-to-end Win32 + DirectComposition + SendInput + high-FPS pixel-inspection reproducer
//! for parallel minimize animations (App 1 front RED, App 2 back BLUE).
//!
//! Run with:
//!   cargo run --release --example e2e_parallel_repro -- --mode a
//!   cargo run --release --example e2e_parallel_repro -- --mode b
//!   cargo run --release --example e2e_parallel_repro -- --mode all

use std::ffi::c_void;
use std::fs;
use std::mem::size_of;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{
    COLORREF, GetLastError, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM,
};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_EXTENDED_FRAME_BOUNDS};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CreateCompatibleDC, CreateDIBSection, CreateSolidBrush, DeleteDC,
    DeleteObject, EndPaint, FillRect, GetDC, InvalidateRect, ReleaseDC, SelectObject,
    UpdateWindow, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HBRUSH, HGDIOBJ,
    PAINTSTRUCT, SRCCOPY,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{
    OpenEventW, OpenMutexW, ResetEvent, SetEvent, EVENT_MODIFY_STATE, SYNCHRONIZATION_ACCESS_RIGHTS,
};
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_LEFTDOWN,
    MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_VIRTUALDESK, MOUSEINPUT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, FindWindowW, GetCursorPos,
    GetMessageW, GetSystemMetrics, GetWindowLongPtrW, GetWindowRect, IsIconic, PostMessageW,
    PostQuitMessage, RegisterClassW, SendMessageW, SetForegroundWindow, SetWindowLongPtrW,
    ShowWindow, TranslateMessage, CREATESTRUCTW, GWLP_USERDATA, HCURSOR, HICON, HMENU, HTMINBUTTON,
    MSG, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SW_RESTORE,
    WM_APP, WM_CLOSE, WM_CREATE, WM_DESTROY, WM_ERASEBKGND, WM_NCHITTEST, WM_PAINT, WNDCLASSW,
    WNDCLASS_STYLES, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_OVERLAPPEDWINDOW, WS_POPUP, WS_VISIBLE,
};

const CAP_X: i32 = 180;
const CAP_Y: i32 = 120;
const CAP_W: i32 = 720; // 180..900
const CAP_H: i32 = 540; // 120..660

const WM_APP_TEARDOWN: u32 = WM_APP + 10;

// COLORREF is 0x00BBGGRR
const COLOR_BACKDROP: u32 = 0x0018_1818; // #181818
const COLOR_APP2_BLUE: u32 = 0x00FF_4000; // #0040FF
const COLOR_APP1_RED: u32 = 0x0020_20FF; // #FF2020

#[derive(Clone, Copy)]
struct WindowHandles {
    backdrop: HWND,
    app2: HWND,
    app1: HWND,
}

unsafe impl Send for WindowHandles {}

#[derive(Clone, Copy, Debug)]
struct FrameSample {
    t_ms: f64,
    red_overlap_px: u32,
    red_total_px: u32,
    blue_unoccluded_px: u32,
    blue_overlap_px: u32,
    blue_total_px: u32,
}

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
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_APP_TEARDOWN => {
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_CLOSE => {
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => LRESULT(0),
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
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

fn spawn_test_windows() -> WindowCreationResult {
    let (tx, rx) = mpsc::channel::<WindowHandles>();
    let pump_thread = thread::spawn(move || unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let hinstance = HINSTANCE(GetModuleHandleW(None::<&PCWSTR>).unwrap().0);

        let bg_class = w!("WinFlowE2EBackdrop");
        let app_class = w!("WinFlowE2EApp");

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
            style: WNDCLASS_STYLES(0),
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
            WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            bg_class,
            w!("WinFlowE2E_Backdrop"),
            WS_POPUP | WS_VISIBLE,
            50,
            50,
            1280,
            800,
            HWND::default(),
            HMENU::default(),
            hinstance,
            Some(COLOR_BACKDROP as usize as *const c_void),
        )
        .expect("create backdrop");
        let _ = InvalidateRect(backdrop, None, false);
        let _ = UpdateWindow(backdrop);

        let app2 = CreateWindowExW(
            Default::default(),
            app_class,
            w!("WinFlowE2E_App2"),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            260,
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
            w!("WinFlowE2E_App1"),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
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

        let _ = tx.send(WindowHandles {
            backdrop,
            app2,
            app1,
        });

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, HWND::default(), 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    });

    let handles = rx.recv().expect("window handles");
    WindowCreationResult {
        handles,
        pump_thread,
    }
}

fn teardown_test_windows(res: WindowCreationResult) {
    unsafe {
        let _ = PostMessageW(res.handles.app1, WM_APP_TEARDOWN, WPARAM(0), LPARAM(0));
        let _ = PostMessageW(res.handles.app2, WM_APP_TEARDOWN, WPARAM(0), LPARAM(0));
        let _ = PostMessageW(res.handles.backdrop, WM_APP_TEARDOWN, WPARAM(0), LPARAM(0));
    }
    let _ = res.pump_thread.join();
}

fn get_rect_info(hwnd: HWND) -> (RECT, RECT) {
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
    (win_rect, ext_rect)
}

fn find_minimize_button_center(hwnd: HWND) -> (i32, i32) {
    let (_, ext) = get_rect_info(hwnd);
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
        // Fallback standard Win11 position at 96 DPI
        (ext.right - 115, ext.top + 16)
    }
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
        let sent = SendInput(&[input], size_of::<INPUT>() as i32);
        if sent == 0 {
            eprintln!("SendInput move failed err={:?}", GetLastError());
        }
    }
}

fn send_mouse_button(down: bool) {
    unsafe {
        let input = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: 0,
                    dy: 0,
                    mouseData: 0,
                    dwFlags: if down {
                        MOUSEEVENTF_LEFTDOWN
                    } else {
                        MOUSEEVENTF_LEFTUP
                    },
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        let sent = SendInput(&[input], size_of::<INPUT>() as i32);
        if sent == 0 {
            eprintln!("SendInput button failed err={:?}", GetLastError());
        }
    }
}

fn find_winflow_exe() -> PathBuf {
    let exe = std::env::current_exe().expect("current_exe");
    // target/release/examples/e2e_parallel_repro.exe -> target/release/winflow.exe
    let release_dir = exe
        .parent()
        .and_then(|p| p.parent())
        .expect("target/release");
    let candidate = release_dir.join("winflow.exe");
    if candidate.exists() {
        return candidate;
    }
    PathBuf::from("target/release/winflow.exe")
}

fn signal_existing_winflow_shutdown() {
    unsafe {
        if let Ok(ev) = OpenEventW(
            EVENT_MODIFY_STATE,
            false,
            w!("Local\\WinFlowShutdownEvent"),
        ) {
            let _ = SetEvent(ev);
            let _ = windows::Win32::Foundation::CloseHandle(ev);
        }
    }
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
}

fn stop_winflow_child(mut child: Child) {
    unsafe {
        if let Ok(ev) = OpenEventW(
            EVENT_MODIFY_STATE,
            false,
            w!("Local\\WinFlowShutdownEvent"),
        ) {
            let _ = SetEvent(ev);
            let _ = windows::Win32::Foundation::CloseHandle(ev);
        }
    }
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(50)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break;
            }
        }
    }
    unsafe {
        if let Ok(ev) = OpenEventW(
            EVENT_MODIFY_STATE,
            false,
            w!("Local\\WinFlowShutdownEvent"),
        ) {
            let _ = ResetEvent(ev);
            let _ = windows::Win32::Foundation::CloseHandle(ev);
        }
    }
}

struct ScreenSampler {
    screen_dc: windows::Win32::Graphics::Gdi::HDC,
    mem_dc: windows::Win32::Graphics::Gdi::HDC,
    dib: windows::Win32::Graphics::Gdi::HBITMAP,
    old_obj: HGDIOBJ,
    bits: *const u32,
}

impl ScreenSampler {
    fn new() -> Self {
        unsafe {
            let screen_dc = GetDC(HWND::default());
            let mem_dc = CreateCompatibleDC(screen_dc);
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: CAP_W,
                    biHeight: -CAP_H, // top-down
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits_ptr: *mut c_void = std::ptr::null_mut();
            let dib = CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits_ptr, None, 0)
                .expect("CreateDIBSection");
            let old_obj = SelectObject(mem_dc, dib);
            Self {
                screen_dc,
                mem_dc,
                dib,
                old_obj,
                bits: bits_ptr as *const u32,
            }
        }
    }

    fn diag_probe(&self) {
        unsafe {
            let _ = BitBlt(
                self.mem_dc,
                0,
                0,
                CAP_W,
                CAP_H,
                self.screen_dc,
                CAP_X,
                CAP_Y,
                SRCCOPY,
            );
        }
        let slice = unsafe { std::slice::from_raw_parts(self.bits, (CAP_W * CAP_H) as usize) };
        let px1 = slice[((300 - CAP_Y) * CAP_W + (400 - CAP_X)) as usize];
        let px2 = slice[((400 - CAP_Y) * CAP_W + (860 - CAP_X)) as usize];
        let mut pt = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut pt);
        }
        println!(
            "DiagProbe: px(400,300)={px1:#010x} px(860,400)={px2:#010x} cursor=({},{})",
            pt.x, pt.y
        );
    }

    fn capture_and_analyze(&self, t_ms: f64) -> FrameSample {
        unsafe {
            let _ = BitBlt(
                self.mem_dc,
                0,
                0,
                CAP_W,
                CAP_H,
                self.screen_dc,
                CAP_X,
                CAP_Y,
                SRCCOPY,
            );
        }
        let slice = unsafe { std::slice::from_raw_parts(self.bits, (CAP_W * CAP_H) as usize) };

        let mut red_overlap_px = 0u32;
        let mut red_total_px = 0u32;
        let mut blue_unoccluded_px = 0u32;
        let mut blue_overlap_px = 0u32;
        let mut blue_total_px = 0u32;

        for ly in 0..CAP_H {
            let sx = CAP_X;
            let sy = CAP_Y + ly;
            let in_overlap_y = (190..580).contains(&sy);
            let in_strip_y = (200..550).contains(&sy);
            let row_off = (ly * CAP_W) as usize;

            for lx in 0..CAP_W {
                let px = slice[row_off + lx as usize];
                let b = (px & 0xFF) as u8;
                let g = ((px >> 8) & 0xFF) as u8;
                let r = ((px >> 16) & 0xFF) as u8;

                let is_red = r >= 170 && g <= 90 && b <= 90;
                let is_blue = b >= 170 && r <= 90 && g <= 120;

                if is_red || is_blue {
                    let abs_x = sx + lx;
                    let in_overlap_x = (270..800).contains(&abs_x);
                    if is_red {
                        red_total_px += 1;
                        if in_overlap_x && in_overlap_y {
                            red_overlap_px += 1;
                        }
                    } else {
                        blue_total_px += 1;
                        if in_overlap_x && in_overlap_y {
                            blue_overlap_px += 1;
                        }
                        if in_strip_y && (830..890).contains(&abs_x) {
                            blue_unoccluded_px += 1;
                        }
                    }
                }
            }
        }

        FrameSample {
            t_ms,
            red_overlap_px,
            red_total_px,
            blue_unoccluded_px,
            blue_overlap_px,
            blue_total_px,
        }
    }
}

impl Drop for ScreenSampler {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.mem_dc, self.old_obj);
            let _ = DeleteObject(self.dib);
            let _ = DeleteDC(self.mem_dc);
            ReleaseDC(HWND::default(), self.screen_dc);
        }
    }
}

fn spin_sleep_until(target: Instant) {
    loop {
        let now = Instant::now();
        if now >= target {
            break;
        }
        let rem = target.duration_since(now);
        if rem > Duration::from_millis(18) {
            thread::sleep(Duration::from_millis(1));
        } else {
            thread::yield_now();
        }
    }
}

#[derive(Clone, Copy)]
enum Variant {
    DirectTitlebar,
    FocusLossBeforeClick2,
}

fn run_single_scenario(
    label: &str,
    winflow_args: &[&str],
    warm_app2_first: bool,
    variant: Variant,
    winflow_exe: &Path,
) {
    println!("\n============================================================");
    println!("SCENARIO: {label}");
    println!("args={winflow_args:?} warm_app2_first={warm_app2_first}");
    println!("============================================================");

    signal_existing_winflow_shutdown();

    let trace_path = winflow_exe
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("winflow-trace.log");
    let _ = fs::remove_file(&trace_path);

    let windows_res = spawn_test_windows();
    thread::sleep(Duration::from_millis(250));

    unsafe {
        let _ = SetForegroundWindow(windows_res.handles.app2);
    }
    thread::sleep(Duration::from_millis(100));
    unsafe {
        let _ = SetForegroundWindow(windows_res.handles.app1);
    }
    thread::sleep(Duration::from_millis(200));

    let (app1_win, app1_ext) = get_rect_info(windows_res.handles.app1);
    let (app2_win, app2_ext) = get_rect_info(windows_res.handles.app2);
    let btn1 = find_minimize_button_center(windows_res.handles.app1);
    let btn2 = find_minimize_button_center(windows_res.handles.app2);
    println!(
        "App1 hwnd={:#x} win=({},{},{},{}) ext=({},{},{},{}) min_btn={:?}",
        windows_res.handles.app1.0 as isize,
        app1_win.left,
        app1_win.top,
        app1_win.right,
        app1_win.bottom,
        app1_ext.left,
        app1_ext.top,
        app1_ext.right,
        app1_ext.bottom,
        btn1
    );
    println!(
        "App2 hwnd={:#x} win=({},{},{},{}) ext=({},{},{},{}) min_btn={:?}",
        windows_res.handles.app2.0 as isize,
        app2_win.left,
        app2_win.top,
        app2_win.right,
        app2_win.bottom,
        app2_ext.left,
        app2_ext.top,
        app2_ext.right,
        app2_ext.bottom,
        btn2
    );

    let child = Command::new(winflow_exe)
        .args(winflow_args)
        .spawn()
        .expect("spawn winflow.exe");

    // Wait for hooks & snapshots to warm up.
    thread::sleep(Duration::from_millis(800));

    if warm_app2_first {
        unsafe {
            let _ = SetForegroundWindow(windows_res.handles.app2);
        }
        thread::sleep(Duration::from_millis(180));
        unsafe {
            let _ = SetForegroundWindow(windows_res.handles.app1);
        }
        thread::sleep(Duration::from_millis(400));
    }

    let sampler = ScreenSampler::new();
    sampler.diag_probe();
    let mut samples: Vec<FrameSample> = Vec::with_capacity(260);

    let t0 = Instant::now();
    let mut next_sample = t0;
    let total_end = t0 + Duration::from_millis(900);

    // Schedule input steps on exact timeline relative to t0:
    // Click 1: move+down at 100ms, up at 160ms
    // Optional focus loss: at 195ms click empty taskbar or set foreground to Shell_TrayWnd
    // Click 2: move+down at 220ms, up at 280ms
    #[derive(Clone, Copy)]
    enum StepKind {
        Click1Down,
        Click1Up,
        FocusLoss,
        Click2Down,
        Click2Up,
    }
    let mut schedule: Vec<(Instant, StepKind)> = vec![
        (t0 + Duration::from_millis(100), StepKind::Click1Down),
        (t0 + Duration::from_millis(160), StepKind::Click1Up),
    ];
    if matches!(variant, Variant::FocusLossBeforeClick2) {
        schedule.push((t0 + Duration::from_millis(195), StepKind::FocusLoss));
    }
    schedule.push((t0 + Duration::from_millis(220), StepKind::Click2Down));
    schedule.push((t0 + Duration::from_millis(280), StepKind::Click2Up));

    let mut next_step_idx = 0usize;
    let mut click1_up_ms = 160.0f64;
    let mut click2_up_ms = 280.0f64;

    while Instant::now() < total_end {
        let now = Instant::now();
        while next_step_idx < schedule.len() && now >= schedule[next_step_idx].0 {
            let actual_ms = now.duration_since(t0).as_secs_f64() * 1000.0;
            match schedule[next_step_idx].1 {
                StepKind::Click1Down => {
                    send_mouse_move(btn1.0, btn1.1);
                    thread::sleep(Duration::from_millis(2));
                    let mut pt = POINT::default();
                    unsafe {
                        let _ = GetCursorPos(&mut pt);
                    }
                    println!("Click1Down target={btn1:?} actual_cursor=({},{})", pt.x, pt.y);
                    send_mouse_button(true);
                }
                StepKind::Click1Up => {
                    send_mouse_button(false);
                    click1_up_ms = actual_ms;
                }
                StepKind::FocusLoss => unsafe {
                    if let Ok(tray) = FindWindowW(w!("Shell_TrayWnd"), None::<&PCWSTR>) {
                        let _ = SetForegroundWindow(tray);
                    }
                },
                StepKind::Click2Down => {
                    send_mouse_move(btn2.0, btn2.1);
                    thread::sleep(Duration::from_millis(2));
                    send_mouse_button(true);
                }
                StepKind::Click2Up => {
                    send_mouse_button(false);
                    click2_up_ms = actual_ms;
                }
            }
            next_step_idx += 1;
        }

        if now >= next_sample {
            let t_ms = now.duration_since(t0).as_secs_f64() * 1000.0;
            samples.push(sampler.capture_and_analyze(t_ms));
            next_sample += Duration::from_millis(4);
            if next_sample < Instant::now() {
                next_sample = Instant::now() + Duration::from_millis(1);
            }
        } else {
            let next_event = if next_step_idx < schedule.len() {
                next_sample.min(schedule[next_step_idx].0)
            } else {
                next_sample
            };
            spin_sleep_until(next_event);
        }
    }

    let app1_iconic = unsafe { IsIconic(windows_res.handles.app1).as_bool() };
    let app2_iconic = unsafe { IsIconic(windows_res.handles.app2).as_bool() };
    println!(
        "Post-capture window states: app1_iconic={app1_iconic} app2_iconic={app2_iconic} samples={}",
        samples.len()
    );

    // Analyze baseline blue strip BEFORE Click 2 (e.g., t in 0..80ms)
    let baseline_strip_blue = samples
        .iter()
        .filter(|s| s.t_ms < 90.0)
        .map(|s| s.blue_unoccluded_px)
        .max()
        .unwrap_or(0);
    let baseline_red_overlap = samples
        .iter()
        .filter(|s| s.t_ms < 90.0)
        .map(|s| s.red_overlap_px)
        .max()
        .unwrap_or(0);

    // Detect GAP!: after click2_up, blue_unoccluded drops >80% relative to baseline AND jumps back up later.
    let drop_threshold = (baseline_strip_blue as f64 * 0.20) as u32;
    let rebound_threshold = (baseline_strip_blue as f64 * 0.50) as u32;
    let post_click2: Vec<usize> = samples
        .iter()
        .enumerate()
        .filter(|(_, s)| s.t_ms >= click2_up_ms && s.t_ms <= click2_up_ms + 200.0)
        .map(|(i, _)| i)
        .collect();

    let mut gap_indices = vec![false; samples.len()];
    for &idx in &post_click2 {
        if baseline_strip_blue > 100 && samples[idx].blue_unoccluded_px <= drop_threshold {
            let rebounds_later = post_click2
                .iter()
                .any(|&later| later > idx && samples[later].blue_unoccluded_px >= rebound_threshold);
            if rebounds_later {
                gap_indices[idx] = true;
            }
        }
    }

    // Detect OCCLUDED!: while App 1 is animating (click1_up .. click1_up + 300ms),
    // red_overlap drops abruptly (>60% single-step drop while previously > 2000px and still early in anim)
    let mut occluded_indices = vec![false; samples.len()];
    for i in 1..samples.len() {
        let prev = samples[i - 1];
        let cur = samples[i];
        if cur.t_ms >= click1_up_ms && cur.t_ms <= click1_up_ms + 280.0 {
            if prev.red_overlap_px > 2000
                && (cur.red_overlap_px as f64) < (prev.red_overlap_px as f64 * 0.35)
            {
                occluded_indices[i] = true;
            }
        }
    }

    println!(
        "Baseline: red_overlap_max={baseline_red_overlap} blue_strip_max={baseline_strip_blue} (gap_drop_thresh={drop_threshold}, rebound_thresh={rebound_threshold})"
    );
    println!("Click1_up={click1_up_ms:.1}ms Click2_up={click2_up_ms:.1}ms");

    let print_start = (click1_up_ms - 25.0).max(0.0);
    let print_end = click2_up_ms + 260.0;
    println!("\n--- Frame Timeline ({print_start:.0}ms .. {print_end:.0}ms) ---");
    println!(
        "{:>8} | {:>11} | {:>9} | {:>10} | {:>12} | {:>10} | {}",
        "t_ms", "red_overlap", "red_total", "blue_strip", "blue_overlap", "blue_total", "flags"
    );
    for (i, s) in samples.iter().enumerate() {
        if s.t_ms >= print_start && s.t_ms <= print_end {
            let mut flags = Vec::new();
            if gap_indices[i] {
                flags.push("GAP!");
            }
            if occluded_indices[i] {
                flags.push("OCCLUDED!");
            }
            if (s.t_ms - click1_up_ms).abs() < 4.5 {
                flags.push("[C1_UP]");
            }
            if (s.t_ms - click2_up_ms).abs() < 4.5 {
                flags.push("[C2_UP]");
            }
            println!(
                "{:8.2} | {:11} | {:9} | {:10} | {:12} | {:10} | {}",
                s.t_ms,
                s.red_overlap_px,
                s.red_total_px,
                s.blue_unoccluded_px,
                s.blue_overlap_px,
                s.blue_total_px,
                flags.join(" ")
            );
        }
    }

    let gap_count = gap_indices.iter().filter(|&&b| b).count();
    let occ_count = occluded_indices.iter().filter(|&&b| b).count();
    println!("SUMMARY [{label}]: gap_frames={gap_count} occluded_frames={occ_count}");

    // Restore windows cleanly before teardown so desktop isn't left with minimized ghosts.
    unsafe {
        let _ = ShowWindow(windows_res.handles.app1, SW_RESTORE);
        let _ = ShowWindow(windows_res.handles.app2, SW_RESTORE);
    }
    thread::sleep(Duration::from_millis(450));

    stop_winflow_child(child);
    teardown_test_windows(windows_res);

    println!("\n--- FULL winflow-trace.log ({}) ---", trace_path.display());
    match fs::read_to_string(&trace_path) {
        Ok(contents) => println!("{contents}"),
        Err(err) => println!("(failed to read {}: {err})", trace_path.display()),
    }
}

fn main() {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }

    let mode = std::env::args()
        .skip_while(|a| a != "--mode")
        .nth(1)
        .unwrap_or_else(|| "all".to_string());

    let winflow_exe = find_winflow_exe();
    assert!(
        winflow_exe.exists(),
        "winflow.exe not found at {}; build release binary first",
        winflow_exe.display()
    );

    if mode == "a" || mode == "all" {
        run_single_scenario(
            "Mode A (Production: WDA_EXCLUDEFROMCAPTURE + --trace, warmed App2)",
            &["--trace"],
            true,
            Variant::DirectTitlebar,
            &winflow_exe,
        );
        run_single_scenario(
            "Mode A-Cold (Production: WDA_EXCLUDEFROMCAPTURE + --trace, cold App2 behind App1)",
            &["--trace"],
            false,
            Variant::DirectTitlebar,
            &winflow_exe,
        );
        run_single_scenario(
            "Mode A-FocusLoss (Production: focus Shell_TrayWnd before Click 2)",
            &["--trace"],
            true,
            Variant::FocusLossBeforeClick2,
            &winflow_exe,
        );
    }

    if mode == "b" || mode == "all" {
        run_single_scenario(
            "Mode B (Visual Capture: --allow-capture --trace --test-parallel-hold, warmed App2)",
            &["--allow-capture", "--trace", "--test-parallel-hold"],
            true,
            Variant::DirectTitlebar,
            &winflow_exe,
        );
        run_single_scenario(
            "Mode B-FocusLoss (Visual Capture: focus Shell_TrayWnd before Click 2)",
            &["--allow-capture", "--trace", "--test-parallel-hold"],
            true,
            Variant::FocusLossBeforeClick2,
            &winflow_exe,
        );
    }
}
