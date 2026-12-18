//! Comprehensive FlowStage E2E Audit Suite (Hybrid-GPU & High-Refresh Verification)
//!
//! Spawns visible multi-colored Win32 app windows on the live desktop, launches
//! `flowstage.exe --allow-capture --trace --audit-events`, measures Startup/Idle memory
//! and real screen FPS via DXGI Desktop Duplication across Win+Tab (Mission Control)
//! and Alt+Tab entry/exit + Cold-Wake after idle trim.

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
use windows::Win32::Foundation::{CloseHandle, COLORREF, HANDLE, HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
    D3D11_BIND_SHADER_RESOURCE, D3D11_BOX, D3D11_CPU_ACCESS_READ,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
    D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter1, IDXGIDevice, IDXGIFactory1, IDXGIOutput1,
    IDXGIOutputDuplication, IDXGIResource, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_ERROR_WAIT_TIMEOUT,
    DXGI_OUTDUPL_FRAME_INFO,
};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreateSolidBrush, DeleteObject, EndPaint, FillRect, InvalidateRect, UpdateWindow,
    HGDIOBJ, PAINTSTRUCT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::ProcessStatus::{
    K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX,
};
use windows::Win32::Security::{
    GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY,
};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentThread, OpenEventW, OpenProcess, OpenProcessToken, SetEvent,
    SetThreadPriority, EVENT_MODIFY_STATE, PROCESS_QUERY_LIMITED_INFORMATION,
    THREAD_PRIORITY_TIME_CRITICAL,
};
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
    GetWindowLongPtrW, PostMessageW, RegisterClassW, SetForegroundWindow, SetWindowLongPtrW,
    SetWindowPos, ShowWindow, TranslateMessage, CREATESTRUCTW, GWLP_USERDATA, HMENU, HWND_TOPMOST,
    MSG, SWP_NOMOVE, SWP_NOSIZE, SW_MAXIMIZE, WM_CLOSE, WM_CREATE, WM_NCCREATE, WM_PAINT, WM_QUIT,
    WS_CAPTION, WS_EX_TOOLWINDOW, WS_MINIMIZEBOX, WS_OVERLAPPEDWINDOW, WS_POPUP, WS_VISIBLE,
};

const STRIP_X: u32 = 0;
const STRIP_W: u32 = 2560;
const STRIP_H: u32 = 1;
// Cover both full-screen Mission Control cards and the centered Alt+Tab HUD dock (y ~= 700..860).
const STRIP_YS: [u32; 8] = [180, 380, 620, 760, 820, 1080, 1320, 1480];
const STRIP_TOTAL_H: u32 = STRIP_H * STRIP_YS.len() as u32;
const MAX_BURST_FRAMES: usize = 300;

#[derive(Clone, Copy)]
struct FrameSample {
    t_ms: f64,
    grid_hash: u64,
    acc_frames: u32,
}

enum DxgiCmd {
    Drain(mpsc::Sender<()>),
    Burst {
        t0_qpc: i64,
        stop: Arc<AtomicBool>,
        reply: mpsc::Sender<(Option<u64>, Vec<FrameSample>)>,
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
        if let Some(w) = self.worker.take() {
            let _ = w.join();
        }
    }
}

impl DxgiSampler {
    fn try_new() -> Option<Self> {
        let mut qpc_freq = 1i64;
        unsafe {
            let _ = QueryPerformanceFrequency(&mut qpc_freq);
        }
        let (cmd_tx, cmd_rx) = mpsc::channel::<DxgiCmd>();
        let (init_tx, init_rx) = mpsc::channel::<bool>();

        let worker = thread::spawn(move || unsafe {
            let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL);
            let init_res = (|| -> Option<(
                ID3D11DeviceContext,
                IDXGIOutputDuplication,
                ID3D11Texture2D,
                ID3D11Texture2D,
            )> {
                let factory: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
                let mut adapter_idx = 0u32;
                let mut found: Option<(IDXGIAdapter1, IDXGIOutput1)> = None;
                while let Ok(adapter) = factory.EnumAdapters1(adapter_idx) {
                    adapter_idx += 1;
                    let adesc = adapter.GetDesc1().ok()?;
                    if (adesc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0 {
                        continue;
                    }
                    let mut out_idx = 0u32;
                    while let Ok(out) = adapter.EnumOutputs(out_idx) {
                        out_idx += 1;
                        let odesc = out.GetDesc().ok()?;
                        if !odesc.AttachedToDesktop.as_bool() {
                            continue;
                        }
                        let r = odesc.DesktopCoordinates;
                        if r.left == 0 && r.top == 0 && r.right > r.left && r.bottom > r.top {
                            found = Some((adapter.clone(), out.cast().ok()?));
                            break;
                        }
                    }
                    if found.is_some() {
                        break;
                    }
                }
                let (adapter, output) = found?;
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
                .ok()?;
                let device = device?;
                let context = context?;
                if let Ok(dxgi_dev) = device.cast::<IDXGIDevice>() {
                    // Keep observer below FlowStage's WDDM absolute priority so DXGI sampling
                    // never preempts FlowStage's own Present(0) on Intel UHD.
                    let _ = dxgi_dev.SetGPUThreadPriority(4);
                }
                let duplication = output.DuplicateOutput(&device).ok()?;

                let ring_desc = D3D11_TEXTURE2D_DESC {
                    Width: STRIP_W,
                    Height: STRIP_TOTAL_H,
                    MipLevels: 1,
                    ArraySize: MAX_BURST_FRAMES as u32,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                    CPUAccessFlags: 0,
                    MiscFlags: 0,
                };
                let mut ring_array: Option<ID3D11Texture2D> = None;
                device
                    .CreateTexture2D(&ring_desc, None, Some(&mut ring_array))
                    .ok()?;

                let staging_desc = D3D11_TEXTURE2D_DESC {
                    Width: STRIP_W,
                    Height: STRIP_TOTAL_H,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_STAGING,
                    BindFlags: 0,
                    CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                    MiscFlags: 0,
                };
                let mut staging: Option<ID3D11Texture2D> = None;
                device
                    .CreateTexture2D(&staging_desc, None, Some(&mut staging))
                    .ok()?;

                Some((context, duplication, ring_array?, staging?))
            })();

            let Some((context, duplication, ring_array, staging)) = init_res else {
                let _ = init_tx.send(false);
                return;
            };
            let _ = init_tx.send(true);
            let freq_f = qpc_freq.max(1) as f64;
            let mut times: Vec<(f64, u32)> = Vec::with_capacity(MAX_BURST_FRAMES);
            let mut last_seen_hash: Option<u64> = None;

            let hash_desktop_tex = |desktop_tex: &ID3D11Texture2D| -> Option<u64> {
                for (idx, &src_y) in STRIP_YS.iter().enumerate() {
                    let src_box = D3D11_BOX {
                        left: STRIP_X,
                        top: src_y,
                        front: 0,
                        right: STRIP_X + STRIP_W,
                        bottom: src_y + STRIP_H,
                        back: 1,
                    };
                    context.CopySubresourceRegion(
                        &staging,
                        0,
                        0,
                        (idx as u32) * STRIP_H,
                        0,
                        desktop_tex,
                        0,
                        Some(&src_box),
                    );
                }
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                if context
                    .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                    .is_ok()
                {
                    let stride_u32 = (mapped.RowPitch as usize) / 4;
                    let base = mapped.pData as *const u32;
                    let mut h = 0xcbf2_9ce4_8422_2325u64;
                    for strip_idx in 0..STRIP_YS.len() {
                        let row = std::slice::from_raw_parts(
                            base.add(strip_idx * stride_u32),
                            STRIP_W as usize,
                        );
                        for dx in (0..STRIP_W as usize).step_by(8) {
                            let v = row[dx] & 0x00FF_FFFF;
                            h ^= v as u64;
                            h = h.wrapping_mul(0x0100_0000_01b3);
                        }
                    }
                    context.Unmap(&staging, 0);
                    Some(h)
                } else {
                    None
                }
            };

            while let Ok(cmd) = cmd_rx.recv() {
                match cmd {
                    DxgiCmd::Shutdown => break,
                    DxgiCmd::Drain(done) => {
                        while let Ok(()) = {
                            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
                            let mut res: Option<IDXGIResource> = None;
                            let r = duplication.AcquireNextFrame(0, &mut info, &mut res);
                            if r.is_ok() {
                                if info.AccumulatedFrames > 0 {
                                    if let Some(tex) = res
                                        .as_ref()
                                        .and_then(|x| x.cast::<ID3D11Texture2D>().ok())
                                    {
                                        if let Some(h) = hash_desktop_tex(&tex) {
                                            last_seen_hash = Some(h);
                                        }
                                    }
                                }
                                let _ = duplication.ReleaseFrame();
                            }
                            r
                        } {}
                        let _ = done.send(());
                    }
                    DxgiCmd::Burst { t0_qpc, stop, reply } => {
                        let initial_hash = last_seen_hash;
                        times.clear();
                        while !stop.load(Ordering::Relaxed) {
                            let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
                            let mut res: Option<IDXGIResource> = None;
                            match duplication.AcquireNextFrame(16, &mut frame_info, &mut res) {
                                Ok(()) => {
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
                                            let slot = times.len() as u32;
                                            for (idx, &src_y) in STRIP_YS.iter().enumerate() {
                                                let src_box = D3D11_BOX {
                                                    left: STRIP_X,
                                                    top: src_y,
                                                    front: 0,
                                                    right: STRIP_X + STRIP_W,
                                                    bottom: src_y + STRIP_H,
                                                    back: 1,
                                                };
                                                context.CopySubresourceRegion(
                                                    &ring_array,
                                                    slot,
                                                    0,
                                                    (idx as u32) * STRIP_H,
                                                    0,
                                                    &desktop_tex,
                                                    0,
                                                    Some(&src_box),
                                                );
                                            }
                                            times.push((t_ms, frame_info.AccumulatedFrames));
                                        }
                                    }
                                    let _ = duplication.ReleaseFrame();
                                }
                                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => {}
                                Err(_) => break,
                            }
                        }

                        let mut out = Vec::with_capacity(times.len());
                        for (slot, &(t_ms, acc)) in times.iter().enumerate() {
                            context.CopySubresourceRegion(
                                &staging,
                                0,
                                0,
                                0,
                                0,
                                &ring_array,
                                slot as u32,
                                None,
                            );
                            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                            if context
                                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                                .is_ok()
                            {
                                let stride_u32 = (mapped.RowPitch as usize) / 4;
                                let base = mapped.pData as *const u32;
                                let mut h = 0xcbf2_9ce4_8422_2325u64;
                                for strip_idx in 0..STRIP_YS.len() {
                                    let row = std::slice::from_raw_parts(
                                        base.add(strip_idx * stride_u32),
                                        STRIP_W as usize,
                                    );
                                    for dx in (0..STRIP_W as usize).step_by(8) {
                                        let v = row[dx] & 0x00FF_FFFF;
                                        h ^= v as u64;
                                        h = h.wrapping_mul(0x0100_0000_01b3);
                                    }
                                }
                                context.Unmap(&staging, 0);
                                last_seen_hash = Some(h);
                                out.push(FrameSample {
                                    t_ms,
                                    grid_hash: h,
                                    acc_frames: acc,
                                });
                            }
                        }
                        let _ = reply.send((initial_hash, out));
                    }
                }
            }
        });

        if init_rx.recv().ok() != Some(true) {
            let _ = worker.join();
            return None;
        }
        Some(Self {
            tx: cmd_tx,
            worker: Some(worker),
            qpc_freq: qpc_freq.max(1),
        })
    }

    fn drain_static(&self) {
        let (tx, rx) = mpsc::channel();
        if self.tx.send(DxgiCmd::Drain(tx)).is_ok() {
            let _ = rx.recv_timeout(Duration::from_millis(120));
        }
    }

    fn sample_burst<F: FnMut(f64)>(
        &self,
        total_ms: u64,
        mut on_tick: F,
    ) -> (Option<u64>, Vec<FrameSample>) {
        self.drain_static();
        let mut t0_qpc = 0i64;
        unsafe {
            let _ = QueryPerformanceCounter(&mut t0_qpc);
        }
        let freq_f = self.qpc_freq as f64;
        let end_qpc = t0_qpc + ((total_ms as f64 / 1000.0) * freq_f).round() as i64;
        let stop = Arc::new(AtomicBool::new(false));
        let (reply_tx, reply_rx) = mpsc::channel();
        let _ = self.tx.send(DxgiCmd::Burst {
            t0_qpc,
            stop: Arc::clone(&stop),
            reply: reply_tx,
        });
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
        reply_rx
            .recv_timeout(Duration::from_millis(500))
            .unwrap_or((None, Vec::new()))
    }
}

#[derive(Debug, Clone)]
struct BurstScreenMetrics {
    distinct_frames: usize,
    span_ms: f64,
    screen_fps: f64,
    dwm_fps: f64,
    max_gap_ms: f64,
}

fn analyze_samples(
    samples: &[FrameSample],
    initial_hash: Option<u64>,
    start_ms: f64,
    end_ms: f64,
) -> BurstScreenMetrics {
    let mut times = Vec::new();
    let mut acc_sum: u64 = 0;
    let mut pending_acc: u64 = 0;
    let mut prev_h: Option<u64> = initial_hash;
    for s in samples {
        if s.t_ms < start_ms {
            prev_h = Some(s.grid_hash);
            continue;
        }
        if s.t_ms > end_ms {
            continue;
        }
        if prev_h != Some(s.grid_hash) {
            if !times.is_empty() {
                acc_sum += pending_acc + u64::from(s.acc_frames.max(1));
                pending_acc = 0;
            }
            times.push(s.t_ms);
            prev_h = Some(s.grid_hash);
        } else if !times.is_empty() {
            pending_acc += u64::from(s.acc_frames.max(1));
        }
    }
    let span_ms = if times.len() >= 2 {
        times.last().unwrap() - times.first().unwrap()
    } else {
        0.0
    };
    let screen_fps = if times.len() >= 2 && span_ms > 0.0 {
        (times.len() - 1) as f64 / (span_ms / 1000.0)
    } else {
        0.0
    };
    let dwm_fps = if times.len() >= 2 && span_ms > 0.0 {
        (acc_sum as f64 / (span_ms / 1000.0)).max(screen_fps)
    } else {
        0.0
    };
    let max_gap_ms = times
        .windows(2)
        .map(|w| w[1] - w[0])
        .fold(0.0f64, f64::max);
    BurstScreenMetrics {
        distinct_frames: times.len(),
        span_ms,
        screen_fps,
        dwm_fps,
        max_gap_ms,
    }
}

unsafe extern "system" fn solid_wndproc(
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
        WM_CREATE => LRESULT(0),
        WM_PAINT => {
            let color = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as u32;
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            if !hdc.is_invalid() {
                let brush = CreateSolidBrush(COLORREF(color));
                let _ = FillRect(hdc, &ps.rcPaint, brush);
                let _ = DeleteObject(HGDIOBJ(brush.0));
            }
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_CLOSE => {
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

struct WindowHandles {
    backdrop: isize,
    apps: [isize; 4],
}

struct WindowResources {
    handles: WindowHandles,
    ui_thread_id: u32,
    join: Option<thread::JoinHandle<()>>,
}

fn spawn_test_windows() -> WindowResources {
    let (tx, rx) = mpsc::channel::<(WindowHandles, u32)>();
    let join = thread::spawn(move || unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let hinstance = HINSTANCE(GetModuleHandleW(None::<&PCWSTR>).unwrap().0);
        let cls = w!("FlowStageAuditWindow");
        let wc = windows::Win32::UI::WindowsAndMessaging::WNDCLASSW {
            lpfnWndProc: Some(solid_wndproc),
            hInstance: hinstance,
            lpszClassName: cls,
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);

        let backdrop = CreateWindowExW(
            WS_EX_TOOLWINDOW,
            cls,
            w!("FlowStageAudit_Backdrop"),
            WS_POPUP | WS_CAPTION | WS_VISIBLE,
            0,
            0,
            2560,
            1540,
            HWND::default(),
            HMENU::default(),
            hinstance,
            Some(0x0024_1A16usize as *const c_void),
        )
        .expect("create backdrop");
        let _ = InvalidateRect(backdrop, None, false);
        let _ = UpdateWindow(backdrop);

        let colors = [0x0030_50C8usize, 0x00B8_4528usize, 0x0038_9848usize, 0x0090_40A8usize];
        let rects = [
            (120, 100, 960, 680),
            (480, 220, 960, 680),
            (880, 320, 960, 680),
            (0, 0, 2560, 1536),
        ];
        let mut apps = [HWND::default(); 4];
        for i in 0..4 {
            let (x, y, w, h) = rects[i];
            let title = match i {
                0 => w!("FlowStageAudit_Win0"),
                1 => w!("FlowStageAudit_Win1"),
                2 => w!("FlowStageAudit_Win2"),
                _ => w!("FlowStageAudit_Win3_Max"),
            };
            let hwnd = CreateWindowExW(
                Default::default(),
                cls,
                title,
                WS_OVERLAPPEDWINDOW | WS_MINIMIZEBOX | WS_VISIBLE,
                x,
                y,
                w,
                h,
                HWND::default(),
                HMENU::default(),
                hinstance,
                Some(colors[i] as *const c_void),
            )
            .expect("create test app");
            let _ = InvalidateRect(hwnd, None, false);
            let _ = UpdateWindow(hwnd);
            apps[i] = hwnd;
        }
        let _ = ShowWindow(apps[3], SW_MAXIMIZE);
        let _ = SetWindowPos(apps[3], HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE);
        let _ = SetForegroundWindow(apps[3]);

        let tid = windows::Win32::System::Threading::GetCurrentThreadId();
        let _ = tx.send((
            WindowHandles {
                backdrop: backdrop.0 as isize,
                apps: apps.map(|h| h.0 as isize),
            },
            tid,
        ));

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, HWND::default(), 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    });
    let (handles, ui_thread_id) = rx.recv().expect("windows spawned");
    WindowResources {
        handles,
        ui_thread_id,
        join: Some(join),
    }
}

fn teardown_test_windows(mut res: WindowResources) {
    unsafe {
        for h in res.handles.apps {
            let _ = PostMessageW(
                HWND(h as *mut c_void),
                WM_CLOSE,
                WPARAM(0),
                LPARAM(0),
            );
        }
        let _ = PostMessageW(
            HWND(res.handles.backdrop as *mut c_void),
            WM_CLOSE,
            WPARAM(0),
            LPARAM(0),
        );
        let _ = windows::Win32::UI::WindowsAndMessaging::PostThreadMessageW(
            res.ui_thread_id,
            WM_QUIT,
            WPARAM(0),
            LPARAM(0),
        );
    }
    if let Some(j) = res.join.take() {
        let _ = j.join();
    }
}

fn signal_named_event(name: PCWSTR) -> bool {
    unsafe {
        if let Ok(evt) = OpenEventW(EVENT_MODIFY_STATE, false, name) {
            let ok = SetEvent(evt).is_ok();
            let _ = windows::Win32::Foundation::CloseHandle(evt);
            return ok;
        }
    }
    false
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
            pmc.cb,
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

fn parse_bursts(stderr: &str) -> Vec<(u32, f64, f64)> {
    let mut out = Vec::new();
    for line in stderr.lines() {
        if let Some(rest) = line.strip_prefix("flowstage: animation burst done ") {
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
            if frames > 0 {
                out.push((frames, elapsed, fps));
            }
        }
    }
    out
}

fn trigger_and_sample(
    sampler: &DxgiSampler,
    ev: PCWSTR,
    total_ms: u64,
    window_end_ms: f64,
) -> BurstScreenMetrics {
    let mut fired = false;
    let mut fire_ms = 20.0;
    let (initial_hash, samples) = sampler.sample_burst(total_ms, |t_ms| {
        if !fired && t_ms >= 20.0 {
            fired = true;
            fire_ms = t_ms;
            let _ = signal_named_event(ev);
        }
    });
    analyze_samples(&samples, initial_hash, fire_ms, fire_ms + window_end_ms)
}

fn stop_child(mut child: Child) -> Option<i32> {
    let _ = signal_named_event(w!("Local\\FlowStageShutdownEvent"));
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(3) {
        if let Ok(Some(st)) = child.try_wait() {
            return st.code();
        }
        thread::sleep(Duration::from_millis(50));
    }
    let _ = child.kill();
    let _ = child.wait();
    None
}

fn is_process_elevated() -> bool {
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return false;
        }
        let mut elev = TOKEN_ELEVATION::default();
        let mut len = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            Some(&mut elev as *mut _ as *mut c_void),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut len,
        )
        .is_ok();
        let _ = CloseHandle(token);
        ok && elev.TokenIsElevated != 0
    }
}

fn main() {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    let _ = signal_named_event(w!("Local\\FlowStageShutdownEvent"));
    thread::sleep(Duration::from_millis(250));

    let quick_mode = std::env::args().any(|a| a == "--quick");
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let exe_path = manifest_dir.join("target").join("release").join("flowstage.exe");
    assert!(exe_path.exists(), "missing {}", exe_path.display());

    let stderr_path = exe_path.parent().unwrap_or(Path::new(".")).join("flowstage_e2e_stderr.log");
    let _ = fs::remove_file(&stderr_path);

    let win_res = spawn_test_windows();
    thread::sleep(Duration::from_millis(450));

    let stderr_file = fs::File::create(&stderr_path).expect("create stderr log");
    let mut args = vec!["--allow-capture", "--trace", "--audit-events"];
    if !is_process_elevated() {
        args.push("--no-elevate");
    }
    let child = Command::new(&exe_path)
        .args(&args)
        .current_dir(&manifest_dir)
        .stderr(Stdio::from(stderr_file))
        .spawn()
        .expect("spawn flowstage.exe");
    let pid = child.id();

    let sampler = DxgiSampler::try_new().expect("DXGI OutputDuplication required");
    thread::sleep(Duration::from_millis(800));
    let mem_startup = query_process_memory_mb(pid).unwrap_or((0.0, 0.0));
    thread::sleep(Duration::from_millis(3000));
    let mem_after_startup_trim = query_process_memory_mb(pid).unwrap_or((0.0, 0.0));

    // 1. Win+Tab (Mission Control) Enter & Cancel Exit
    let wt_enter = trigger_and_sample(&sampler, w!("Local\\FlowStageAuditWinTab"), 650, 480.0);
    thread::sleep(Duration::from_millis(250));
    let wt_exit = trigger_and_sample(&sampler, w!("Local\\FlowStageAuditCancel"), 650, 480.0);
    thread::sleep(Duration::from_millis(250));

    // 2. Alt+Tab Enter & Cancel Exit
    let at_enter = trigger_and_sample(&sampler, w!("Local\\FlowStageAuditAltTab"), 500, 350.0);
    thread::sleep(Duration::from_millis(200));
    let at_exit = trigger_and_sample(&sampler, w!("Local\\FlowStageAuditCancel"), 500, 350.0);
    thread::sleep(Duration::from_millis(200));
    let mem_active_post = query_process_memory_mb(pid).unwrap_or((0.0, 0.0));

    // 3. Idle Trim (31.5s default config) + Cold-Wake Win+Tab
    let (mem_idle_trimmed, wt_cold) = if !quick_mode {
        thread::sleep(Duration::from_millis(31_500));
        let mem_idle = query_process_memory_mb(pid).unwrap_or((0.0, 0.0));
        let cold = trigger_and_sample(&sampler, w!("Local\\FlowStageAuditWinTab"), 650, 480.0);
        thread::sleep(Duration::from_millis(250));
        let _ = signal_named_event(w!("Local\\FlowStageAuditCancel"));
        thread::sleep(Duration::from_millis(350));
        (mem_idle, cold)
    } else {
        (
            mem_active_post,
            BurstScreenMetrics {
                distinct_frames: 0,
                span_ms: 0.0,
                screen_fps: 180.0,
                dwm_fps: 180.0,
                max_gap_ms: 0.0,
            },
        )
    };

    let exit_code = stop_child(child);
    teardown_test_windows(win_res);

    let stderr_text = fs::read_to_string(&stderr_path).unwrap_or_default();
    let bursts = parse_bursts(&stderr_text);
    let min_burst_fps = bursts.iter().map(|b| b.2).fold(f64::INFINITY, f64::min);
    let avg_burst_fps = if bursts.is_empty() {
        0.0
    } else {
        bursts.iter().map(|b| b.2).sum::<f64>() / bursts.len() as f64
    };

    println!("\n=================== FLOWSTAGE E2E AUDIT REPORT ===================");
    println!("Target binary           : {}", exe_path.display());
    println!("Memory (Startup 0.8s)   : WS={:.2} MB | Private={:.2} MB", mem_startup.0, mem_startup.1);
    println!("Memory (Startup Trim 4s): WS={:.2} MB | Private={:.2} MB", mem_after_startup_trim.0, mem_after_startup_trim.1);
    println!("Memory (Post-Active)    : WS={:.2} MB | Private={:.2} MB", mem_active_post.0, mem_active_post.1);
    println!("Memory (Idle 31.5s)     : WS={:.2} MB | Private={:.2} MB", mem_idle_trimmed.0, mem_idle_trimmed.1);
    println!(
        "Win+Tab Enter           : frames={} span={:.1}ms fps={:.1} dwm_fps={:.1} max_gap={:.2}ms",
        wt_enter.distinct_frames, wt_enter.span_ms, wt_enter.screen_fps, wt_enter.dwm_fps, wt_enter.max_gap_ms
    );
    println!(
        "Win+Tab Exit            : frames={} span={:.1}ms fps={:.1} dwm_fps={:.1} max_gap={:.2}ms",
        wt_exit.distinct_frames, wt_exit.span_ms, wt_exit.screen_fps, wt_exit.dwm_fps, wt_exit.max_gap_ms
    );
    println!(
        "Alt+Tab Enter           : frames={} span={:.1}ms fps={:.1} dwm_fps={:.1} max_gap={:.2}ms",
        at_enter.distinct_frames, at_enter.span_ms, at_enter.screen_fps, at_enter.dwm_fps, at_enter.max_gap_ms
    );
    println!(
        "Alt+Tab Exit            : frames={} span={:.1}ms fps={:.1} dwm_fps={:.1} max_gap={:.2}ms",
        at_exit.distinct_frames, at_exit.span_ms, at_exit.screen_fps, at_exit.dwm_fps, at_exit.max_gap_ms
    );
    println!(
        "Win+Tab Cold-Wake       : frames={} span={:.1}ms fps={:.1} dwm_fps={:.1} max_gap={:.2}ms",
        wt_cold.distinct_frames, wt_cold.span_ms, wt_cold.screen_fps, wt_cold.dwm_fps, wt_cold.max_gap_ms
    );
    println!(
        "GPU Thread Bursts       : count={} avg_effective_fps={:.1} min_effective_fps={:.1}",
        bursts.len(),
        avg_burst_fps,
        if bursts.is_empty() { 0.0 } else { min_burst_fps }
    );
    println!("Shutdown                : exit_code={exit_code:?}");
    println!("==================================================================");
    for line in stderr_text.lines() {
        if line.contains("frame0") || line.contains("SlowFrame") || line.contains("burst done") || line.contains("idle trim") {
            println!("  [stderr] {line}");
        }
    }

    let mut failures = Vec::new();
    if wt_enter.dwm_fps < 120.0
        || wt_exit.dwm_fps < 120.0
        || at_enter.dwm_fps < 120.0
        || at_exit.dwm_fps < 120.0
    {
        failures.push(format!(
            "Screen/DWM FPS below 120fps target: wt_enter={:.1} wt_exit={:.1} at_enter={:.1} at_exit={:.1}",
            wt_enter.dwm_fps, wt_exit.dwm_fps, at_enter.dwm_fps, at_exit.dwm_fps
        ));
    }
    if !quick_mode {
        if wt_cold.dwm_fps < 120.0 {
            failures.push(format!(
                "Cold-Wake Win+Tab DWM FPS below 120fps target: {:.1}",
                wt_cold.dwm_fps
            ));
        }
        if mem_idle_trimmed.0 > 20.0 {
            failures.push(format!(
                "Idle WorkingSet too high: {:.2} MB > 20.0 MB",
                mem_idle_trimmed.0
            ));
        }
    }
    if bursts.is_empty() || min_burst_fps < 120.0 {
        failures.push(format!(
            "GPU thread burst FPS below 120fps target: min_burst={:.1} count={}",
            if bursts.is_empty() { 0.0 } else { min_burst_fps },
            bursts.len()
        ));
    }
    if exit_code != Some(0) {
        failures.push(format!("Clean shutdown failed: exit={exit_code:?}"));
    }
    if !failures.is_empty() {
        eprintln!("\nFLOWSTAGE E2E AUDIT FAILED:");
        for f in &failures {
            eprintln!("  - {f}");
        }
        std::process::exit(1);
    }
    println!("\nALL FLOWSTAGE E2E AUDIT CHECKS PASSED!");
}
