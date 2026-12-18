#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod animator;
mod autostart;
mod capture;
mod config;
mod gpu;
mod render;
mod taskbar;
mod tray;
mod types;
mod window_cloak;
mod window_tracker;

use crate::animator::Animator;
use crate::capture::cache::SnapshotCache;
use crate::capture::dxgi_dup::DesktopCapturer;
use crate::config::AppConfig;
use crate::gpu::GpuContext;
use crate::render::overlay::{
    compute_overlay_rect, create_overlay_hwnd, hide_overlay, restore_taskbar_topmost_if_demoted,
    show_overlay_below_taskbar, show_overlay_below_window, sync_overlay_bounds, DirectCompOverlay,
    DwmTimingSnapshot,
};
use crate::render::pipeline::RenderPipeline;
use crate::taskbar::TaskbarLocator;
use crate::tray::{TrayAction, TrayIcon, WM_TRAY_ICON};
use crate::types::{
    AppCommand, CapturedFrame, EffectStyle, MonitorInfo, PointPx, RectPx, RenderItem,
    TransitionKind,
};
use crate::window_tracker::{NativeAnimationGuard, WindowTracker};

use crossbeam_channel::{unbounded, Receiver, RecvTimeoutError, Sender};
use std::cell::RefCell;
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE, HINSTANCE, HWND, LPARAM, LRESULT,
    POINT, WAIT_OBJECT_0, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromPoint, HBRUSH, MONITORINFO, MONITOR_DEFAULTTOPRIMARY,
};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{
    CreateEventW, CreateMutexW, GetCurrentProcess, GetCurrentThread, ResetEvent, SetPriorityClass,
    SetThreadPriority, WaitForSingleObject, ABOVE_NORMAL_PRIORITY_CLASS, THREAD_PRIORITY_HIGHEST,
};
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, IsIconic,
    IsWindow, KillTimer, MessageBoxW, PostMessageW, PostQuitMessage, RegisterClassW, SetTimer,
    TranslateMessage, HCURSOR, HICON, HMENU, MB_ICONWARNING, MB_OK, MSG, SPI_SETWORKAREA, WM_APP,
    WM_CLOSE, WM_DESTROY, WM_DISPLAYCHANGE, WM_SETTINGCHANGE, WM_TIMER, WNDCLASSW,
    WNDCLASS_STYLES, WINDOW_EX_STYLE, WINDOW_STYLE,
};

const TIMER_SNAPSHOT_ID: usize = 1;
const SNAPSHOT_CACHE_LIMIT: usize = 24;
const PRE_HOLD_TIMEOUT: Duration = Duration::from_millis(220);
const HOLD_FOREGROUND_GRACE: Duration = Duration::from_millis(150);
const POST_RESTORE_SETTLE: Duration = Duration::from_millis(60);
const POST_RESTORE_MAX_WAIT: Duration = Duration::from_millis(180);
const POST_RESTORE_POLL_SLICE: Duration = Duration::from_millis(8);
const POST_RESTORE_DISPLAY_REFRESHES: u8 = 2;
const POST_RESTORE_DISPLAY_MAX_WAIT: Duration = Duration::from_millis(80);
const PRE_HOLD_WARM_CACHE_MAX_AGE: Duration = Duration::from_millis(250);
const PRE_HOLD_WARM_CACHE_SIZE_TOLERANCE_PX: i32 = 4;
const IDLE_TRIM_DELAY: Duration = Duration::from_secs(20);
const IDLE_MAX_UNPINNED_CACHE: usize = 0;
const WM_APP_HIDE_OVERLAY: u32 = WM_APP + 2;

struct SingleInstanceGuard(HANDLE);

impl SingleInstanceGuard {
    fn acquire() -> Option<Self> {
        unsafe {
            let handle = CreateMutexW(None, false, w!("Local\\WinFlowSingleInstanceMutex")).ok()?;
            if GetLastError() == ERROR_ALREADY_EXISTS {
                let _ = CloseHandle(handle);
                return None;
            }
            Some(Self(handle))
        }
    }
}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

struct UiContext {
    tx: Sender<AppCommand>,
    config: Arc<RwLock<AppConfig>>,
    config_path: PathBuf,
    tray: Option<Rc<TrayIcon>>,
    tracker: Option<Rc<WindowTracker>>,
    overlay_hwnd: HWND,
    overlay_rect: RectPx,
    overlay_visible: bool,
    overlay_below_hwnd: Option<HWND>,
    overlay_gen: Arc<AtomicU64>,
    shutdown_event: HANDLE,
}

thread_local! {
    static UI_CTX: RefCell<Option<UiContext>> = const { RefCell::new(None) };
}

/// Returns the UI thread's own overlay HWND (or invalid HWND if unavailable).
pub(crate) fn current_overlay_hwnd() -> HWND {
    UI_CTX.with(|cell| {
        cell.try_borrow()
            .ok()
            .and_then(|b| b.as_ref().map(|ctx| ctx.overlay_hwnd))
            .unwrap_or_default()
    })
}

/// Show the overlay window on the UI thread before sending an animation command,
/// optionally positioned strictly below `below_hwnd` (so a background window animates
/// behind foreground overlapping windows).
///
/// Bumps `overlay_gen` and posts `AppCommand::OverlayShown(gen)` on the FIFO channel
/// so a stale idle-hide message from the GPU thread can never hide an active burst.
pub(crate) fn show_overlay_for_animation_below(below_hwnd: Option<HWND>) {
    enum OverlayShowPlan {
        NoChange,
        BelowTaskbar,
        BelowWindow(HWND),
    }

    let action = UI_CTX.with(|cell| {
        let Ok(mut borrow) = cell.try_borrow_mut() else {
            return None;
        };
        let ctx = borrow.as_mut()?;
        let enabled = ctx
            .config
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .general
            .enabled;
        if !enabled {
            return None;
        }
        let gen_id = ctx.overlay_gen.fetch_add(1, Ordering::SeqCst) + 1;
        let plan = if !ctx.overlay_visible {
            ctx.overlay_visible = true;
            ctx.overlay_below_hwnd = below_hwnd;
            match below_hwnd {
                Some(upper) => OverlayShowPlan::BelowWindow(upper),
                None => OverlayShowPlan::BelowTaskbar,
            }
        } else {
            match (ctx.overlay_below_hwnd, below_hwnd) {
                // Foreground animation arrived while overlay was demoted for a background
                // window: promote immediately back to topmost-below-taskbar.
                (Some(_), None) => {
                    ctx.overlay_below_hwnd = None;
                    OverlayShowPlan::BelowTaskbar
                }
                // Another background window with a different upper occluder.
                (Some(prev), Some(next)) if prev != next => {
                    ctx.overlay_below_hwnd = Some(next);
                    OverlayShowPlan::BelowWindow(next)
                }
                // Already visible at the right band (or already topmost for an active
                // foreground animation — do not demote beneath a foreground burst).
                _ => OverlayShowPlan::NoChange,
            }
        };
        Some((ctx.overlay_hwnd, ctx.overlay_rect, plan, gen_id, ctx.tx.clone()))
    });

    if let Some((hwnd, rect, plan, gen_id, tx)) = action {
        match plan {
            OverlayShowPlan::NoChange => {}
            OverlayShowPlan::BelowTaskbar => show_overlay_below_taskbar(hwnd, rect),
            OverlayShowPlan::BelowWindow(upper) => show_overlay_below_window(hwnd, rect, upper),
        }
        let _ = tx.send(AppCommand::OverlayShown(gen_id));
    }
}

/// Show the overlay window (strictly below `Shell_TrayWnd`) on the UI thread
/// before sending an animation command.
pub(crate) fn show_overlay_for_animation() {
    show_overlay_for_animation_below(None);
}

fn hide_overlay_on_ui_thread() {
    let to_hide = UI_CTX.with(|cell| {
        let Ok(mut borrow) = cell.try_borrow_mut() else {
            return None;
        };
        let ctx = borrow.as_mut()?;
        ctx.overlay_gen.fetch_add(1, Ordering::SeqCst);
        ctx.overlay_below_hwnd = None;
        if ctx.overlay_visible {
            ctx.overlay_visible = false;
            Some(ctx.overlay_hwnd)
        } else {
            None
        }
    });
    if let Some(overlay_hwnd) = to_hide {
        hide_overlay(overlay_hwnd);
    }
}

fn resolve_config_path() -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let candidate = dir.join("config.toml");
            if candidate.exists() {
                return candidate;
            }
        }
    }
    PathBuf::from("config.toml")
}

fn is_trace_enabled() -> bool {
    std::env::args().any(|a| a == "--trace")
        || std::env::var_os("WINFLOW_TRACE")
            .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
}

fn resolve_trace_log_path() -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            return dir.join("winflow-trace.log");
        }
    }
    PathBuf::from("winflow-trace.log")
}

/// Opt-in diagnostic trace logger writing compact timestamped lines to
/// `winflow-trace.log` next to `winflow.exe`. Never instantiated (zero file I/O)
/// unless `--trace` or `WINFLOW_TRACE=1` is set.
struct TraceLoggerInner {
    writer: BufWriter<File>,
    started: Instant,
}

impl TraceLoggerInner {
    fn write_line(&mut self, msg: &str) {
        let epoch = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
        let elapsed_ms = self.started.elapsed().as_secs_f64() * 1000.0;
        let _ = writeln!(
            self.writer,
            "[{}.{:03} +{elapsed_ms:.2}ms] {msg}",
            epoch.as_secs(),
            epoch.subsec_millis()
        );
        let _ = self.writer.flush();
    }
}

static TRACE_ENABLED: AtomicBool = AtomicBool::new(false);
static TRACE_LOGGER: OnceLock<Mutex<TraceLoggerInner>> = OnceLock::new();

pub(crate) fn init_trace_logger() {
    if !is_trace_enabled() || TRACE_LOGGER.get().is_some() {
        return;
    }
    let path = resolve_trace_log_path();
    if let Ok(file) = OpenOptions::new().create(true).append(true).open(&path) {
        let mut inner = TraceLoggerInner {
            writer: BufWriter::new(file),
            started: Instant::now(),
        };
        inner.write_line("TraceEnabled");
        if TRACE_LOGGER.set(Mutex::new(inner)).is_ok() {
            TRACE_ENABLED.store(true, Ordering::Release);
        }
    }
}

#[inline]
pub(crate) fn is_trace_active() -> bool {
    TRACE_ENABLED.load(Ordering::Relaxed)
}

#[inline]
pub(crate) fn trace_log(msg: &str) {
    if !is_trace_active() {
        return;
    }
    if let Some(mutex) = TRACE_LOGGER.get() {
        if let Ok(mut inner) = mutex.lock() {
            inner.write_line(msg);
        }
    }
}

struct TraceLogger(&'static Mutex<TraceLoggerInner>);

impl TraceLogger {
    fn open_if_enabled() -> Option<Self> {
        init_trace_logger();
        TRACE_LOGGER.get().map(TraceLogger)
    }

    fn write_line(&mut self, msg: &str) {
        if let Ok(mut inner) = self.0.lock() {
            inner.write_line(msg);
        }
    }

    fn log_transition(
        &mut self,
        event: &str,
        hwnd: isize,
        proc_name: &str,
        z_rank: Option<u32>,
        concealed: bool,
        frame_source: &str,
        active_count: usize,
    ) {
        let z_str = z_rank.map_or_else(|| "-".to_string(), |z| z.to_string());
        self.write_line(&format!(
            "{event} hwnd={hwnd:#x} proc={proc_name:?} z_rank={z_str} concealed={concealed} frame_source={frame_source} active_count={active_count}"
        ));
    }

    fn format_draw_items(items: &[RenderItem]) -> String {
        let mut entries = String::from("[");
        for (idx, item) in items.iter().enumerate() {
            if idx > 0 {
                entries.push_str(", ");
            }
            entries.push_str(&format!(
                "({:#x}, {:?}, {:.3})",
                item.hwnd, item.kind, item.progress
            ));
        }
        entries.push(']');
        entries
    }

    fn log_dual_draw_order(&mut self, hold_items: &[RenderItem], anim_items: &[RenderItem]) {
        let holds = Self::format_draw_items(hold_items);
        let anims = Self::format_draw_items(anim_items);
        self.write_line(&format!("DrawOrder hold={holds} anim={anims}"));
    }

    fn log_pre_hold(
        &mut self,
        hwnd: isize,
        held: bool,
        used_cache: bool,
        active_anims: usize,
        elapsed_ms: f64,
    ) {
        self.write_line(&format!(
            "PreHoldFrame hwnd={hwnd:#x} held={held} used_cache={used_cache} active_anims={active_anims} elapsed_ms={elapsed_ms:.2}"
        ));
    }

    fn log_cancel_hold(&mut self, new_fg: isize, before: usize, after: usize) {
        self.write_line(&format!(
            "CancelHold new_fg={new_fg:#x} before={before} after={after}"
        ));
    }
}

fn query_primary_monitor_info() -> MonitorInfo {
    unsafe {
        let hmon = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(hmon, &mut mi).as_bool() {
            let r = mi.rcMonitor;
            let w = (r.right - r.left).max(1) as u32;
            let h = (r.bottom - r.top).max(1) as u32;
            return MonitorInfo {
                rect: RectPx::new(r.left, r.top, r.right, r.bottom),
                width: w,
                height: h,
                refresh_hz: 60,
            };
        }
    }
    MonitorInfo {
        rect: RectPx::new(0, 0, 1920, 1080),
        width: 1920,
        height: 1080,
        refresh_hz: 60,
    }
}

unsafe extern "system" fn tray_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_TRAY_ICON => {
            let tray_state = UI_CTX.with(|cell| {
                let borrow = cell.borrow();
                let ctx = borrow.as_ref()?;
                let tray = ctx.tray.as_ref()?.clone();
                let (enabled, style) = {
                    let cfg = ctx.config.read().unwrap_or_else(|e| e.into_inner());
                    (cfg.general.enabled, cfg.minimize.style)
                };
                Some((tray, enabled, style))
            });

            if let Some((tray, enabled, style)) = tray_state {
                let autostart_enabled = autostart::is_autostart_enabled();
                if let Some(action) =
                    tray.handle_tray_message(hwnd, lparam, enabled, style, autostart_enabled)
                {
                    handle_tray_action(hwnd, action);
                }
            }
            LRESULT(0)
        }
        WM_TIMER => {
            if wparam.0 == TIMER_SNAPSHOT_ID {
                let mut remote_shutdown = false;
                let tracker = UI_CTX.with(|cell| {
                    let borrow = cell.borrow();
                    let ctx = borrow.as_ref()?;
                    if !ctx.shutdown_event.is_invalid()
                        && WaitForSingleObject(ctx.shutdown_event, 0) == WAIT_OBJECT_0
                    {
                        let _ = ctx.tx.send(AppCommand::Shutdown);
                        remote_shutdown = true;
                        return None;
                    }
                    ctx.tracker.as_ref().cloned()
                });
                if remote_shutdown {
                    hide_overlay_on_ui_thread();
                    let _ = DestroyWindow(hwnd);
                } else if let Some(tracker) = tracker {
                    tracker.tick_snapshot_refresh();
                }
            }
            LRESULT(0)
        }
        WM_APP_HIDE_OVERLAY => {
            let target_gen = wparam.0 as u64;
            let to_hide = UI_CTX.with(|cell| {
                let Ok(mut borrow) = cell.try_borrow_mut() else {
                    return None;
                };
                let ctx = borrow.as_mut()?;
                if target_gen == ctx.overlay_gen.load(Ordering::SeqCst) && ctx.overlay_visible {
                    ctx.overlay_visible = false;
                    ctx.overlay_below_hwnd = None;
                    Some(ctx.overlay_hwnd)
                } else {
                    None
                }
            });
            if let Some(overlay_hwnd) = to_hide {
                hide_overlay(overlay_hwnd);
            }
            LRESULT(0)
        }
        WM_DISPLAYCHANGE => {
            let mon = query_primary_monitor_info();
            let new_rect = compute_overlay_rect(mon.rect);
            let sync = UI_CTX.with(|cell| {
                let mut borrow = cell.borrow_mut();
                let ctx = borrow.as_mut()?;
                ctx.overlay_rect = new_rect;
                Some((ctx.overlay_hwnd, ctx.overlay_visible, ctx.tx.clone()))
            });
            if let Some((overlay_hwnd, keep_visible, tx)) = sync {
                sync_overlay_bounds(overlay_hwnd, new_rect, keep_visible);
                let _ = tx.send(AppCommand::DisplayChanged);
            }
            LRESULT(0)
        }
        WM_SETTINGCHANGE => {
            if wparam.0 == SPI_SETWORKAREA.0 as usize {
                let mon = query_primary_monitor_info();
                let new_rect = compute_overlay_rect(mon.rect);
                let sync = UI_CTX.with(|cell| {
                    let mut borrow = cell.borrow_mut();
                    let ctx = borrow.as_mut()?;
                    if new_rect != ctx.overlay_rect {
                        ctx.overlay_rect = new_rect;
                        Some((ctx.overlay_hwnd, ctx.overlay_visible, ctx.tx.clone()))
                    } else {
                        None
                    }
                });
                if let Some((overlay_hwnd, keep_visible, tx)) = sync {
                    sync_overlay_bounds(overlay_hwnd, new_rect, keep_visible);
                    let _ = tx.send(AppCommand::WorkAreaChanged(new_rect));
                }
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            hide_overlay_on_ui_thread();
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            hide_overlay_on_ui_thread();
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn handle_tray_action(hwnd: HWND, action: TrayAction) {
    let mut should_quit = false;
    let mut should_hide_overlay = false;
    let mut should_toggle_autostart = false;
    UI_CTX.with(|cell| {
        let borrow = cell.borrow();
        if let Some(ctx) = borrow.as_ref() {
            match action {
                TrayAction::ToggleEnabled => {
                    let new_state = {
                        let mut cfg = ctx.config.write().unwrap_or_else(|e| e.into_inner());
                        cfg.general.enabled = !cfg.general.enabled;
                        cfg.general.enabled
                    };
                    if !new_state {
                        should_hide_overlay = true;
                    }
                    let _ = ctx.tx.send(AppCommand::SetEnabled(new_state));
                }
                TrayAction::SelectStyle(style) => {
                    {
                        let mut cfg = ctx.config.write().unwrap_or_else(|e| e.into_inner());
                        cfg.minimize.style = style;
                        cfg.restore.style = style;
                    }
                    let _ = ctx.tx.send(AppCommand::SetMinimizeStyle(style));
                }
                TrayAction::ToggleAutostart => {
                    should_toggle_autostart = true;
                }
                TrayAction::ReloadConfig => {
                    let loaded = AppConfig::load_or_default(&ctx.config_path);
                    let enabled = loaded.general.enabled;
                    {
                        let mut cfg = ctx.config.write().unwrap_or_else(|e| e.into_inner());
                        *cfg = loaded;
                    }
                    if !enabled {
                        should_hide_overlay = true;
                    }
                    let _ = ctx.tx.send(AppCommand::ReloadConfig);
                }
                TrayAction::Exit => {
                    should_hide_overlay = true;
                    let _ = ctx.tx.send(AppCommand::Shutdown);
                    should_quit = true;
                }
            }
        }
    });

    if should_toggle_autostart {
        let result = if autostart::is_autostart_enabled() {
            autostart::disable_autostart()
        } else {
            autostart::enable_autostart()
        };
        if let Err(err) = result {
            let wide: Vec<u16> = err.encode_utf16().chain(std::iter::once(0)).collect();
            unsafe {
                MessageBoxW(
                    hwnd,
                    PCWSTR(wide.as_ptr()),
                    w!("WinFlow - Startup Setting"),
                    MB_OK | MB_ICONWARNING,
                );
            }
        }
    }

    if should_hide_overlay {
        hide_overlay_on_ui_thread();
    }

    if should_quit {
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
    }
}

fn create_message_hwnd() -> windows::core::Result<HWND> {
    unsafe {
        let hinstance = HINSTANCE(GetModuleHandleW(None::<&PCWSTR>)?.0);
        let class_name = w!("WinFlowTrayWndClass");

        let wc = WNDCLASSW {
            style: WNDCLASS_STYLES(0),
            lpfnWndProc: Some(tray_wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinstance,
            hIcon: HICON(std::ptr::null_mut()),
            hCursor: HCURSOR(std::ptr::null_mut()),
            hbrBackground: HBRUSH(std::ptr::null_mut()),
            lpszMenuName: PCWSTR::null(),
            lpszClassName: class_name,
        };
        let _ = RegisterClassW(&wc);

        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class_name,
            w!("WinFlow Host"),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            HWND::default(),
            HMENU::default(),
            hinstance,
            None,
        )
    }
}

/// Dedicated GPU capture + DirectComposition zero-backlog animation thread.
/// Owns all D3D11 / DXGI / DirectComposition COM objects exclusively on one thread.
#[allow(clippy::too_many_arguments)]
fn run_gpu_thread(
    overlay_hwnd_raw: isize,
    msg_hwnd_raw: isize,
    overlay_gen: Arc<AtomicU64>,
    exclude_from_capture_active: bool,
    test_parallel_hold: bool,
    rx: Receiver<AppCommand>,
    config: Arc<RwLock<AppConfig>>,
    taskbar: Arc<TaskbarLocator>,
    config_path: PathBuf,
) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }

    if let Err(err) = gpu_thread_inner(
        overlay_hwnd_raw,
        msg_hwnd_raw,
        overlay_gen,
        exclude_from_capture_active,
        test_parallel_hold,
        rx,
        config,
        taskbar,
        &config_path,
    ) {
        eprintln!("winflow: GPU thread fatal error: {err}");
    }

    unsafe {
        CoUninitialize();
    }
}

enum PostRestorePhase {
    /// Final Restore frame (`progress = 1.0`) was rendered to `anim_visual`; hold
    /// off attaching `hold_visual` and revealing until prior scaling frames drain
    /// off scanout so `hold_visual` can never appear as a static plate behind them.
    AwaitingAnimDisplay {
        committed_frame: Option<u64>,
        remaining_refreshes: u8,
        last_refresh: Option<u64>,
        deadline: Instant,
    },
    /// Ready to transfer the static 1:1 snapshot onto `hold_visual` and clear
    /// `anim_visual` in the next composite.
    AwaitingHoldPendingCommit,
    /// `hold_visual` (`PostRestore`) was rendered, GPU-synced, presented, and
    /// latched by DWM (`WaitForCommitCompletion`); wait until DWM actually displays
    /// those final static pixels before launching async reveal.
    AwaitingHoldDisplay {
        committed_frame: Option<u64>,
        remaining_refreshes: u8,
        last_refresh: Option<u64>,
        deadline: Instant,
    },
    /// Async reveal worker has been dispatched; wait for `reveal_done` before
    /// starting the `POST_RESTORE_SETTLE` countdown.
    Revealing {
        reveal_done: Arc<AtomicBool>,
        revealed_at: Option<Instant>,
    },
}

enum HoldKind {
    PreHold,
    PostRestore(PostRestorePhase),
}

struct HoldState {
    hwnd: isize,
    frame: CapturedFrame,
    created_at: Instant,
    expires_at: Instant,
    seq: u64,
    kind: HoldKind,
}

impl HoldState {
    fn is_awaiting_anim_display(&self) -> bool {
        matches!(
            self.kind,
            HoldKind::PostRestore(PostRestorePhase::AwaitingAnimDisplay { .. })
        )
    }

    fn is_awaiting_display(&self) -> bool {
        matches!(
            self.kind,
            HoldKind::PostRestore(
                PostRestorePhase::AwaitingAnimDisplay { .. }
                    | PostRestorePhase::AwaitingHoldPendingCommit
                    | PostRestorePhase::AwaitingHoldDisplay { .. }
            )
        )
    }

    fn renders_on_hold_visual(&self) -> bool {
        !self.is_awaiting_anim_display()
    }

    fn to_static_render_item(&self, origin: PointPx) -> RenderItem {
        let draw_rect = self.frame.rect;
        let local_rect = RectPx::new(
            draw_rect.left - origin.x,
            draw_rect.top - origin.y,
            draw_rect.right - origin.x,
            draw_rect.bottom - origin.y,
        );
        RenderItem {
            hwnd: self.hwnd,
            kind: TransitionKind::Restore,
            style: EffectStyle::SpringScale,
            progress: 1.0,
            eased: 1.0,
            alpha: 1.0,
            src_rect: local_rect,
            target_anchor: local_rect.center(),
            target_slot_width: 48.0,
            srv: self.frame.srv.clone(),
        }
    }
}

fn any_awaiting_display(active_holds: &HashMap<isize, HoldState>) -> bool {
    active_holds.values().any(HoldState::is_awaiting_display)
}

fn has_awaiting_anim_display(active_holds: &HashMap<isize, HoldState>) -> bool {
    active_holds
        .values()
        .any(HoldState::is_awaiting_anim_display)
}

fn advance_display_wait(
    committed_frame: Option<u64>,
    remaining_refreshes: &mut u8,
    last_refresh: &mut Option<u64>,
    deadline: Instant,
    now: Instant,
    timing: Option<DwmTimingSnapshot>,
) -> bool {
    if now >= deadline {
        *remaining_refreshes = 0;
        return true;
    }

    match timing {
        Some(t) if t.refresh_count > 0 => {
            if last_refresh.is_none_or(|prev| t.refresh_count > prev) {
                *last_refresh = Some(t.refresh_count);
                *remaining_refreshes = remaining_refreshes.saturating_sub(1);
            }
        }
        _ => {
            *remaining_refreshes = remaining_refreshes.saturating_sub(1);
        }
    }

    if *remaining_refreshes > 0 {
        return false;
    }

    match (committed_frame, timing) {
        (Some(target), Some(t)) if t.frame_displayed > 0 => t.frame_displayed >= target,
        _ => true,
    }
}

fn step_post_restore_display(
    active_holds: &mut HashMap<isize, HoldState>,
    surface_state: &mut DualSurfaceState,
    timing: Option<DwmTimingSnapshot>,
    mut reveal_fn: impl FnMut(isize) -> Arc<AtomicBool>,
    now: Instant,
) {
    let mut bumped_hold = false;
    for hold in active_holds.values_mut() {
        if let HoldKind::PostRestore(phase) = &mut hold.kind {
            match phase {
                PostRestorePhase::AwaitingAnimDisplay {
                    committed_frame,
                    remaining_refreshes,
                    last_refresh,
                    deadline,
                } => {
                    if advance_display_wait(
                        *committed_frame,
                        remaining_refreshes,
                        last_refresh,
                        *deadline,
                        now,
                        timing,
                    ) {
                        *phase = PostRestorePhase::AwaitingHoldPendingCommit;
                        bumped_hold = true;
                    }
                }
                PostRestorePhase::AwaitingHoldDisplay {
                    committed_frame,
                    remaining_refreshes,
                    last_refresh,
                    deadline,
                } => {
                    if advance_display_wait(
                        *committed_frame,
                        remaining_refreshes,
                        last_refresh,
                        *deadline,
                        now,
                        timing,
                    ) {
                        let reveal_done = reveal_fn(hold.hwnd);
                        *phase = PostRestorePhase::Revealing {
                            reveal_done,
                            revealed_at: None,
                        };
                    }
                }
                PostRestorePhase::AwaitingHoldPendingCommit
                | PostRestorePhase::Revealing { .. } => {}
            }
        }
    }
    if bumped_hold {
        surface_state.bump_hold_version();
    }
}

/// Remove expired holds and start the `POST_RESTORE_SETTLE` countdown for any
/// `PostRestore` hold whose async reveal job has completed. If a `PostRestore`
/// hold expires while still awaiting display confirmation, invoke `reveal_fallback`
/// so no window can ever remain stranded invisible. Returns `true` if any hold
/// was removed.
fn prune_expired_holds_with(
    active_holds: &mut HashMap<isize, HoldState>,
    now: Instant,
    mut reveal_fallback: impl FnMut(isize),
) -> bool {
    let prev_len = active_holds.len();
    active_holds.retain(|_, hold| match &mut hold.kind {
        HoldKind::PreHold => now < hold.expires_at,
        HoldKind::PostRestore(phase) => {
            if now >= hold.expires_at {
                if !matches!(phase, PostRestorePhase::Revealing { .. }) {
                    reveal_fallback(hold.hwnd);
                }
                return false;
            }
            if let PostRestorePhase::Revealing {
                reveal_done,
                revealed_at,
            } = phase
            {
                if revealed_at.is_none() && reveal_done.load(Ordering::Acquire) {
                    *revealed_at = Some(now);
                    hold.expires_at = hold.expires_at.min(now + POST_RESTORE_SETTLE);
                }
            }
            now < hold.expires_at
        }
    });
    active_holds.len() != prev_len
}

#[cfg(test)]
fn prune_expired_holds(active_holds: &mut HashMap<isize, HoldState>, now: Instant) -> bool {
    prune_expired_holds_with(active_holds, now, |_| {})
}

/// Compute the next `recv_timeout` duration for active idle holds: `Duration::ZERO`
/// when a `PostRestore` hold needs compositor-tick display progression, polling at
/// `POST_RESTORE_POLL_SLICE` while waiting on the reveal worker, or the exact
/// remaining settle/expiry duration.
fn next_hold_wake_timeout(
    active_holds: &HashMap<isize, HoldState>,
    now: Instant,
) -> Option<Duration> {
    active_holds
        .values()
        .map(|hold| match &hold.kind {
            HoldKind::PreHold => hold.expires_at.saturating_duration_since(now),
            HoldKind::PostRestore(
                PostRestorePhase::AwaitingAnimDisplay { .. }
                | PostRestorePhase::AwaitingHoldPendingCommit
                | PostRestorePhase::AwaitingHoldDisplay { .. },
            ) => Duration::ZERO,
            HoldKind::PostRestore(PostRestorePhase::Revealing {
                revealed_at: Some(_),
                ..
            }) => hold.expires_at.saturating_duration_since(now),
            HoldKind::PostRestore(PostRestorePhase::Revealing {
                revealed_at: None, ..
            }) => hold
                .expires_at
                .saturating_duration_since(now)
                .min(POST_RESTORE_POLL_SLICE),
        })
        .min()
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct DualSurfaceState {
    hold_version: u64,
    presented_hold_version: u64,
    hold_surface_dirty: bool,
    anim_surface_dirty: bool,
    prev_hold_dirty: Option<RectPx>,
    prev2_hold_dirty: Option<RectPx>,
    prev_anim_dirty: Option<RectPx>,
    prev2_anim_dirty: Option<RectPx>,
    prev3_anim_dirty: Option<RectPx>,
    prev4_anim_dirty: Option<RectPx>,
}

impl DualSurfaceState {
    fn bump_hold_version(&mut self) {
        self.hold_version = self.hold_version.wrapping_add(1);
    }

    fn hold_needs_update(&self) -> bool {
        self.hold_version != self.presented_hold_version
    }

    fn any_dirty(&self) -> bool {
        self.hold_surface_dirty || self.anim_surface_dirty
    }

    fn mark_all_clean(&mut self) {
        self.hold_surface_dirty = false;
        self.anim_surface_dirty = false;
        self.prev_hold_dirty = None;
        self.prev2_hold_dirty = None;
        self.prev_anim_dirty = None;
        self.prev2_anim_dirty = None;
        self.prev3_anim_dirty = None;
        self.prev4_anim_dirty = None;
        self.presented_hold_version = self.hold_version;
    }
}

fn union_opt_rect(a: Option<RectPx>, b: Option<RectPx>) -> Option<RectPx> {
    match (a, b) {
        (Some(x), Some(y)) => Some(union_rect(x, y)),
        _ => a.or(b),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DualFramePlan {
    update_hold: bool,
    clear_hold: bool,
    present_anim: bool,
    clear_anim: bool,
    commit: bool,
}

fn plan_dual_frame(
    surface_state: &DualSurfaceState,
    active_holds: &HashMap<isize, HoldState>,
    hold_items_empty: bool,
    anim_items: &[RenderItem],
) -> DualFramePlan {
    let has_hold_overlap = surface_state.hold_surface_dirty
        && anim_items.iter().any(|item| {
            active_holds
                .get(&item.hwnd)
                .is_some_and(HoldState::renders_on_hold_visual)
        });
    let has_unpresented_hold = !surface_state.hold_surface_dirty
        && active_holds.values().any(|h| {
            h.renders_on_hold_visual() && !anim_items.iter().any(|item| item.hwnd == h.hwnd)
        });
    let update_hold =
        surface_state.hold_needs_update() || has_hold_overlap || has_unpresented_hold;
    let clear_hold = update_hold && hold_items_empty;
    let present_anim = !anim_items.is_empty();
    let clear_anim = !present_anim && surface_state.anim_surface_dirty;
    let commit = update_hold || present_anim || clear_anim;
    DualFramePlan {
        update_hold,
        clear_hold,
        present_anim,
        clear_anim,
        commit,
    }
}

/// Clamp a window's desktop rectangle to the visible monitor bounds so cached
/// textures (which are cropped to the monitor) always map 1:1 to screen pixels
/// without stretching or shifting when part of the window is offscreen.
fn clamp_rect_to_monitor(rect: RectPx, mon: RectPx) -> RectPx {
    RectPx::new(
        rect.left.clamp(mon.left, mon.right),
        rect.top.clamp(mon.top, mon.bottom),
        rect.right.clamp(mon.left, mon.right),
        rect.bottom.clamp(mon.top, mon.bottom),
    )
}

/// Build the hold draw list from non-animating active pre-hold / post-restore frames
/// eligible for `hold_visual`, sorted by hold sequence ascending, excluding any HWND
/// present in `anim_items` or still waiting for its final animation frame to scan out.
fn build_hold_items(
    active_holds: &HashMap<isize, HoldState>,
    anim_items: &[RenderItem],
    origin: PointPx,
) -> Vec<RenderItem> {
    if active_holds.is_empty() {
        return Vec::new();
    }

    let mut holds: Vec<&HoldState> = active_holds
        .values()
        .filter(|h| {
            h.renders_on_hold_visual() && !anim_items.iter().any(|item| item.hwnd == h.hwnd)
        })
        .collect();
    if holds.is_empty() {
        return Vec::new();
    }

    holds.sort_by_key(|h| h.seq);
    holds
        .into_iter()
        .map(|hold| hold.to_static_render_item(origin))
        .collect()
}

/// Keep any `PostRestore` entries still in `AwaitingAnimDisplay` rendered at
/// `progress = 1.0` on `anim_visual` while concurrent animations play or when
/// `hold_visual` updates (`PreHold` on another window), preserving Band 0 order.
fn append_awaiting_anim_display_items(
    anim_items: &mut Vec<RenderItem>,
    active_holds: &HashMap<isize, HoldState>,
    origin: PointPx,
) {
    let mut awaiting: Vec<&HoldState> = active_holds
        .values()
        .filter(|h| {
            h.is_awaiting_anim_display() && !anim_items.iter().any(|item| item.hwnd == h.hwnd)
        })
        .collect();
    if awaiting.is_empty() {
        return;
    }
    awaiting.sort_by_key(|h| h.seq);
    let mut prefix: Vec<RenderItem> = awaiting
        .into_iter()
        .map(|h| h.to_static_render_item(origin))
        .collect();
    prefix.append(anim_items);
    *anim_items = prefix;
}

fn union_rect(a: RectPx, b: RectPx) -> RectPx {
    RectPx::new(
        a.left.min(b.left),
        a.top.min(b.top),
        a.right.max(b.right),
        a.bottom.max(b.bottom),
    )
}

#[inline]
fn lerp_f32(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

#[inline]
fn genie_ease_out_quad(x: f32) -> f32 {
    let c = x.clamp(0.0, 1.0);
    let inv = 1.0 - c;
    1.0 - inv * inv
}

#[inline]
fn genie_ease_in_out_sine(x: f32) -> f32 {
    let c = x.clamp(0.0, 1.0);
    0.5 - 0.5 * (std::f32::consts::PI * c).cos()
}

/// Exact per-frame bounding rectangle for one `RenderItem` in monitor-local pixels.
/// Matches `genie.hlsl` and `spring_scale.hlsl` vertex displacements plus an AA pad
/// so maximized windows don't force full-screen clears or full-screen DWM composites.
fn compute_item_bounds(item: &RenderItem, max_w: u32, max_h: u32) -> Option<RectPx> {
    let mw = max_w as i32;
    let mh = max_h as i32;
    let src_l = item.src_rect.left as f32;
    let src_t = item.src_rect.top as f32;
    let src_r = item.src_rect.right as f32;
    let src_b = item.src_rect.bottom as f32;
    let target_x = item.target_anchor.x as f32;
    let target_y = item.target_anchor.y as f32;
    let is_close = item.kind == TransitionKind::Close;
    let use_genie = item.style == EffectStyle::Genie && !is_close;

    let (min_x, min_y, max_x, max_y) = if use_genie {
        let suck = match item.kind {
            TransitionKind::Minimize => item.progress,
            _ => 1.0 - item.progress,
        }
        .clamp(0.0, 1.0);
        let slot_w = item.target_slot_width.max(1.0);
        let pinch = genie_ease_out_quad(suck / 0.50);
        let bot_t = genie_ease_out_quad(suck / 0.50);
        let top_t = genie_ease_in_out_sine((suck - 0.12) / 0.88);
        let top_y = lerp_f32(src_t, target_y, top_t);
        let bot_y = lerp_f32(src_b, target_y, bot_t);

        let denom = (target_y - src_t).max(1.0);
        let curve_at = |py: f32| -> f32 {
            let t_y = ((py - src_t) / denom).clamp(0.0, 1.0);
            0.5 - 0.5 * (std::f32::consts::PI * t_y).cos()
        };
        let c0 = curve_at(top_y) * pinch;
        let c1 = curve_at(bot_y) * pinch;
        let slot_l = target_x - slot_w * 0.5;
        let slot_r = target_x + slot_w * 0.5;
        let l0 = lerp_f32(src_l, slot_l, c0);
        let l1 = lerp_f32(src_l, slot_l, c1);
        let r0 = lerp_f32(src_r, slot_r, c0);
        let r1 = lerp_f32(src_r, slot_r, c1);
        (
            l0.min(l1).min(r0).min(r1),
            top_y.min(bot_y),
            l0.max(l1).max(r0).max(r1),
            top_y.max(bot_y),
        )
    } else if is_close {
        let e = item.eased.clamp(0.0, 1.0);
        let scale = lerp_f32(1.0, 0.90, e).max(0.0);
        let hw = (src_r - src_l) * 0.5 * scale;
        let hh = (src_b - src_t) * 0.5 * scale;
        let cx = (src_l + src_r) * 0.5;
        let cy = (src_t + src_b) * 0.5 + 18.0 * e;
        (cx - hw, cy - hh, cx + hw, cy + hh)
    } else {
        let e = item.eased.clamp(-0.1, 1.1);
        let scale = lerp_f32(0.10, 1.0, e).max(0.0);
        let hw = (src_r - src_l) * 0.5 * scale;
        let hh = (src_b - src_t) * 0.5 * scale;
        let cx = lerp_f32(target_x, (src_l + src_r) * 0.5, e);
        let cy = lerp_f32(target_y, (src_t + src_b) * 0.5, e);
        (cx - hw, cy - hh, cx + hw, cy + hh)
    };

    const AA_PAD: f32 = 16.0;
    let left = (min_x - AA_PAD).floor() as i32;
    let top = (min_y - AA_PAD).floor() as i32;
    let right = (max_x + AA_PAD).ceil() as i32;
    let bottom = (max_y + AA_PAD).ceil() as i32;
    let left = left.clamp(0, mw);
    let top = top.clamp(0, mh);
    let right = right.clamp(left, mw);
    let bottom = bottom.clamp(top, mh);
    if right > left && bottom > top {
        Some(RectPx::new(left, top, right, bottom))
    } else {
        None
    }
}

fn compute_items_dirty_rect(items: &[RenderItem], max_w: u32, max_h: u32) -> Option<RectPx> {
    let mut acc: Option<RectPx> = None;
    for item in items {
        if let Some(r) = compute_item_bounds(item, max_w, max_h) {
            acc = Some(acc.map_or(r, |prev| union_rect(prev, r)));
        }
    }
    acc
}

trait DualCompositeTarget {
    fn origin(&self) -> PointPx;
    fn width(&self) -> u32;
    fn height(&self) -> u32;
    fn render_hold(&mut self, items: &[RenderItem], clear_dirty: Option<RectPx>);
    fn render_anim(&mut self, items: &[RenderItem], clear_dirty: Option<RectPx>);
    fn clear_anim_dirty(&mut self, clear_dirty: Option<RectPx>);
    fn wait_for_gpu_ready(&mut self);
    fn present_hold_dirty(&mut self, dirty: Option<RectPx>);
    fn present_anim_dirty(&mut self, dirty: Option<RectPx>);
    fn set_hold_visual_active(&mut self, active: bool) -> bool;
    fn commit(&mut self);
    fn wait_for_commit_completion(&mut self);
    fn dwm_timing_snapshot(&self) -> Option<DwmTimingSnapshot>;
}

struct DirectCompOverlayTarget<'a> {
    gpu: &'a GpuContext,
    overlay: &'a mut DirectCompOverlay,
    pipeline: &'a RenderPipeline,
}

impl DualCompositeTarget for DirectCompOverlayTarget<'_> {
    fn origin(&self) -> PointPx {
        self.overlay.origin()
    }

    fn width(&self) -> u32 {
        self.overlay.width()
    }

    fn height(&self) -> u32 {
        self.overlay.height()
    }

    fn render_hold(&mut self, items: &[RenderItem], clear_dirty: Option<RectPx>) {
        self.pipeline.render_to_rtv_rect(
            &self.gpu.context,
            self.overlay.hold_rtv(),
            self.overlay.width(),
            self.overlay.height(),
            items,
            clear_dirty,
        );
    }

    fn render_anim(&mut self, items: &[RenderItem], clear_dirty: Option<RectPx>) {
        let scaled_clear = self.overlay.anim_dirty_rect(clear_dirty);
        self.pipeline.render_to_rtv_rect_scaled(
            &self.gpu.context,
            self.overlay.anim_rtv(),
            self.overlay.anim_width(),
            self.overlay.anim_height(),
            self.overlay.width(),
            self.overlay.height(),
            items,
            scaled_clear,
        );
    }

    fn clear_anim_dirty(&mut self, clear_dirty: Option<RectPx>) {
        self.overlay.clear_anim_dirty(&self.gpu.context, clear_dirty);
    }

    fn wait_for_gpu_ready(&mut self) {
        self.overlay.wait_for_gpu_ready(&self.gpu.context);
    }

    fn present_hold_dirty(&mut self, dirty: Option<RectPx>) {
        let _ = self.overlay.present_hold_dirty(dirty);
    }

    fn present_anim_dirty(&mut self, dirty: Option<RectPx>) {
        let _ = self.overlay.present_anim_dirty(dirty);
    }

    fn set_hold_visual_active(&mut self, active: bool) -> bool {
        self.overlay.set_hold_visual_active(active)
    }

    fn commit(&mut self) {
        let _ = self.overlay.commit();
    }

    fn wait_for_commit_completion(&mut self) {
        self.overlay.wait_for_commit_completion();
    }

    fn dwm_timing_snapshot(&self) -> Option<DwmTimingSnapshot> {
        DirectCompOverlay::dwm_timing_snapshot()
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct FrameCompositeOutcome {
    did_commit_wait: bool,
    refresh_advanced: bool,
}

/// Atomically compose the dual-visual overlay:
/// - Render `hold_visual` and/or `anim_visual` (with zero 4-frame defer),
/// - Synchronize GPU completion ONLY at handoff/boundary frames (never per anim frame),
/// - Present ready surfaces and update/commit `hold_visual` in the same composite,
/// - Hold Restore completion in `PostRestorePhase` until its final static pixels are
///   truly committed and displayed before firing async reveal.
/// When idle with a single `PreHold` and no dirty `hold_visual`, draw that static
/// hold directly on `anim_visual` so `PreHold -> Minimize Frame 0` flips atomically
/// on a single swap chain with zero visual-tree topology change or cross-chain flash.
fn single_idle_pre_hold<'a>(
    anim_items: &[RenderItem],
    active_holds: &'a HashMap<isize, HoldState>,
    surface_state: &DualSurfaceState,
) -> Option<&'a HoldState> {
    if anim_items.is_empty() && active_holds.len() == 1 && !surface_state.hold_surface_dirty {
        active_holds
            .values()
            .find(|h| matches!(h.kind, HoldKind::PreHold))
    } else {
        None
    }
}

#[allow(clippy::too_many_arguments)]
fn render_dual_composite_frame_with(
    target: &mut impl DualCompositeTarget,
    animator: &mut Animator,
    active_holds: &mut HashMap<isize, HoldState>,
    hold_seq: &mut u64,
    surface_state: &mut DualSurfaceState,
    trace: &mut Option<TraceLogger>,
    trace_draw_order_pending: &mut bool,
    now: Instant,
) -> FrameCompositeOutcome {
    let origin = target.origin();
    let (mut anim_items, finished) = animator.tick(now, origin);

    let mut newly_finished_restores: Vec<isize> = Vec::new();
    for fin in finished {
        if fin.kind == TransitionKind::Restore {
            // Release any temporary Restore process-tree throttle now (~350ms) so the
            // target app repaints at full CPU/GPU priority during the ~85ms PostRestore
            // display + settle window behind `hold_visual`.
            window_cloak::restore_process_tree_priority(fin.hwnd);
            *hold_seq = hold_seq.wrapping_add(1);
            active_holds.insert(
                fin.hwnd,
                HoldState {
                    hwnd: fin.hwnd,
                    frame: fin.frame,
                    created_at: now,
                    expires_at: now + POST_RESTORE_MAX_WAIT,
                    seq: *hold_seq,
                    kind: HoldKind::PostRestore(PostRestorePhase::AwaitingAnimDisplay {
                        committed_frame: None,
                        remaining_refreshes: POST_RESTORE_DISPLAY_REFRESHES,
                        last_refresh: None,
                        deadline: now + POST_RESTORE_DISPLAY_MAX_WAIT,
                    }),
                },
            );
            newly_finished_restores.push(fin.hwnd);
        }
    }

    let awaiting_anim_display = has_awaiting_anim_display(active_holds);
    if let Some(h) = single_idle_pre_hold(&anim_items, active_holds, surface_state) {
        anim_items.push(h.to_static_render_item(origin));
    }
    if awaiting_anim_display && (!anim_items.is_empty() || surface_state.hold_needs_update()) {
        append_awaiting_anim_display_items(&mut anim_items, active_holds, origin);
    }

    let has_hold_overlap = surface_state.hold_surface_dirty
        && anim_items.iter().any(|item| {
            active_holds
                .get(&item.hwnd)
                .is_some_and(HoldState::renders_on_hold_visual)
        });
    let has_unpresented_hold = !surface_state.hold_surface_dirty
        && active_holds.values().any(|h| {
            h.renders_on_hold_visual() && !anim_items.iter().any(|item| item.hwnd == h.hwnd)
        });
    let hold_items =
        if surface_state.hold_needs_update() || has_hold_overlap || has_unpresented_hold {
            Some(build_hold_items(active_holds, &anim_items, origin))
        } else {
            None
        };

    let mut plan = plan_dual_frame(
        surface_state,
        active_holds,
        hold_items.as_ref().is_none_or(Vec::is_empty),
        &anim_items,
    );
    if awaiting_anim_display && anim_items.is_empty() && !plan.update_hold {
        // Keep `Frame K` (`progress = 1.0`) displayed on `anim_visual` while prior
        // scaling frames drain off scanout; do not clear `anim_visual` prematurely.
        plan.clear_anim = false;
        plan.commit = false;
    }

    let was_anim_dirty = surface_state.anim_surface_dirty;
    let restore_boundary = !newly_finished_restores.is_empty();
    let hold_pending_commit = active_holds.values().any(|h| {
        matches!(
            h.kind,
            HoldKind::PostRestore(PostRestorePhase::AwaitingHoldPendingCommit)
        )
    });

    let t_frame = Instant::now();
    let mut hold_present_dirty: Option<RectPx> = None;
    let mut anim_present_dirty: Option<RectPx> = None;
    let mut anim_clear_present_dirty: Option<RectPx> = None;

    if plan.update_hold && !plan.clear_hold {
        let items = hold_items.as_deref().unwrap_or(&[]);
        let curr_hold_dirty = compute_items_dirty_rect(items, target.width(), target.height());
        let clear_dirty = union_opt_rect(
            surface_state.prev2_hold_dirty,
            union_opt_rect(surface_state.prev_hold_dirty, curr_hold_dirty),
        );
        hold_present_dirty = union_opt_rect(surface_state.prev_hold_dirty, curr_hold_dirty);
        target.render_hold(items, clear_dirty);
        surface_state.prev2_hold_dirty = surface_state.prev_hold_dirty;
        surface_state.prev_hold_dirty = curr_hold_dirty;
        surface_state.hold_surface_dirty = true;
    }
    let after_hold_ms = t_frame.elapsed().as_secs_f64() * 1000.0;

    if plan.present_anim {
        let curr_anim_dirty = compute_items_dirty_rect(&anim_items, target.width(), target.height());
        let clear_dirty = union_opt_rect(
            surface_state.prev4_anim_dirty,
            union_opt_rect(
                surface_state.prev3_anim_dirty,
                union_opt_rect(
                    surface_state.prev2_anim_dirty,
                    union_opt_rect(surface_state.prev_anim_dirty, curr_anim_dirty),
                ),
            ),
        );
        anim_present_dirty = union_opt_rect(surface_state.prev_anim_dirty, curr_anim_dirty);
        target.render_anim(&anim_items, clear_dirty);
        surface_state.prev4_anim_dirty = surface_state.prev3_anim_dirty;
        surface_state.prev3_anim_dirty = surface_state.prev2_anim_dirty;
        surface_state.prev2_anim_dirty = surface_state.prev_anim_dirty;
        surface_state.prev_anim_dirty = curr_anim_dirty;
        surface_state.anim_surface_dirty = true;
    } else if plan.clear_anim {
        let clear_dirty = union_opt_rect(
            surface_state.prev4_anim_dirty,
            union_opt_rect(
                surface_state.prev3_anim_dirty,
                union_opt_rect(surface_state.prev2_anim_dirty, surface_state.prev_anim_dirty),
            ),
        );
        target.clear_anim_dirty(clear_dirty);
        let stale_other = surface_state.prev_anim_dirty.take();
        anim_clear_present_dirty = stale_other;
        surface_state.prev4_anim_dirty = surface_state.prev3_anim_dirty;
        surface_state.prev3_anim_dirty = surface_state.prev2_anim_dirty;
        surface_state.prev2_anim_dirty = stale_other;
        surface_state.anim_surface_dirty = false;
    }
    let after_anim_draw_ms = t_frame.elapsed().as_secs_f64() * 1000.0;

    // Boundary-only GPU readiness wait: ensures the first animation surface (Frame 0)
    // and any hold/post-restore surface are 100% rendered in VRAM BEFORE Present1 and
    // visual-tree Commit() handoff, with zero per-frame flush on middle anim frames.
    let need_boundary_gpu_sync = (plan.present_anim && !was_anim_dirty
        && anim_items.iter().any(|i| i.kind != TransitionKind::Restore))
        || plan.update_hold
        || plan.clear_anim
        || restore_boundary;
    if need_boundary_gpu_sync {
        target.wait_for_gpu_ready();
    }

    if plan.update_hold && !plan.clear_hold {
        target.present_hold_dirty(hold_present_dirty);
    }
    if plan.present_anim {
        target.present_anim_dirty(anim_present_dirty);
        let after_anim_present_ms = t_frame.elapsed().as_secs_f64() * 1000.0;
        if (after_anim_present_ms - after_hold_ms) > 2.5 {
            if let Some(logger) = trace.as_mut() {
                logger.write_line(&format!(
                    "SlowAnimFrame draw_ms={:.2} present_ms={:.2} dirty={:?}",
                    after_anim_draw_ms - after_hold_ms,
                    after_anim_present_ms - after_anim_draw_ms,
                    anim_present_dirty
                ));
            }
        }
    } else if plan.clear_anim {
        target.present_anim_dirty(anim_clear_present_dirty);
    }
    let after_anim_ms = t_frame.elapsed().as_secs_f64() * 1000.0;

    let mut topo_changed = false;
    if plan.update_hold {
        if plan.clear_hold {
            topo_changed |= target.set_hold_visual_active(false);
            surface_state.hold_surface_dirty = false;
        } else {
            topo_changed |= target.set_hold_visual_active(true);
        }
        surface_state.presented_hold_version = surface_state.hold_version;
    }

    let need_commit_wait = restore_boundary || hold_pending_commit;
    let need_commit = topo_changed || plan.update_hold || plan.clear_anim || need_commit_wait;
    let mut outcome = FrameCompositeOutcome::default();

    if need_commit {
        let pre_timing = if need_commit_wait {
            target.dwm_timing_snapshot()
        } else {
            None
        };
        target.commit();
        if need_commit_wait {
            target.wait_for_commit_completion();
            let post_timing = target.dwm_timing_snapshot();
            outcome.did_commit_wait = true;
            outcome.refresh_advanced = match (pre_timing, post_timing) {
                (Some(pre), Some(post)) => post.refresh_count > pre.refresh_count,
                _ => false,
            };
            let committed_frame = match (pre_timing, post_timing) {
                (Some(pre), Some(post)) => {
                    Some(post.frame_submitted.max(pre.frame_submitted.saturating_add(1)))
                }
                (None, Some(post)) => Some(post.frame_submitted),
                _ => None,
            };
            let last_refresh = post_timing.or(pre_timing).map(|t| t.refresh_count);
            for hold in active_holds.values_mut() {
                if let HoldKind::PostRestore(phase) = &mut hold.kind {
                    match phase {
                        PostRestorePhase::AwaitingAnimDisplay {
                            committed_frame: cf,
                            last_refresh: lr,
                            ..
                        } if newly_finished_restores.contains(&hold.hwnd) => {
                            *cf = committed_frame;
                            *lr = last_refresh;
                        }
                        PostRestorePhase::AwaitingHoldPendingCommit => {
                            *phase = PostRestorePhase::AwaitingHoldDisplay {
                                committed_frame,
                                remaining_refreshes: POST_RESTORE_DISPLAY_REFRESHES,
                                last_refresh,
                                deadline: now + POST_RESTORE_DISPLAY_MAX_WAIT,
                            };
                        }
                        _ => {}
                    }
                }
            }
        }
    }
    let after_commit_ms = t_frame.elapsed().as_secs_f64() * 1000.0;

    if *trace_draw_order_pending {
        if let Some(logger) = trace.as_mut() {
            match hold_items.as_ref() {
                Some(holds) => logger.log_dual_draw_order(holds, &anim_items),
                None => {
                    let holds = build_hold_items(active_holds, &anim_items, origin);
                    logger.log_dual_draw_order(&holds, &anim_items);
                }
            }
            logger.write_line(&format!(
                "FrameTiming hold_ms={:.2} anim_ms={:.2} commit_ms={:.2} topo={} update_hold={}",
                after_hold_ms,
                after_anim_ms - after_hold_ms,
                after_commit_ms - after_anim_ms,
                topo_changed,
                plan.update_hold
            ));
        }
        *trace_draw_order_pending = false;
    }

    outcome
}

#[allow(clippy::too_many_arguments)]
fn render_dual_composite_frame(
    gpu: &GpuContext,
    overlay: &mut DirectCompOverlay,
    pipeline: &RenderPipeline,
    animator: &mut Animator,
    active_holds: &mut HashMap<isize, HoldState>,
    hold_seq: &mut u64,
    surface_state: &mut DualSurfaceState,
    trace: &mut Option<TraceLogger>,
    trace_draw_order_pending: &mut bool,
) -> FrameCompositeOutcome {
    let mut target = DirectCompOverlayTarget {
        gpu,
        overlay,
        pipeline,
    };
    render_dual_composite_frame_with(
        &mut target,
        animator,
        active_holds,
        hold_seq,
        surface_state,
        trace,
        trace_draw_order_pending,
        Instant::now(),
    )
}

/// Sync `hold_visual` and/or clear a stale `anim_visual` when no animations are
/// active while at least one pre-hold / post-restore frame remains visible on screen.
#[allow(clippy::too_many_arguments)]
fn sync_idle_holds_overlay(
    gpu: &GpuContext,
    overlay: Option<&mut DirectCompOverlay>,
    pipeline: &RenderPipeline,
    animator: &mut Animator,
    active_holds: &mut HashMap<isize, HoldState>,
    hold_seq: &mut u64,
    surface_state: &mut DualSurfaceState,
    trace: &mut Option<TraceLogger>,
    trace_draw_order_pending: &mut bool,
) {
    let needs_anim_clear = surface_state.anim_surface_dirty
        && !has_awaiting_anim_display(active_holds)
        && single_idle_pre_hold(&[], active_holds, surface_state).is_none();
    if !needs_anim_clear && !surface_state.hold_needs_update() {
        return;
    }
    if let Some(ov) = overlay {
        let outcome = render_dual_composite_frame(
            gpu,
            ov,
            pipeline,
            animator,
            active_holds,
            hold_seq,
            surface_state,
            trace,
            trace_draw_order_pending,
        );
        if !outcome.did_commit_wait {
            DirectCompOverlay::wait_for_dwm_flush();
        }
    }
}

fn clear_idle_overlay(
    gpu: &GpuContext,
    overlay: Option<&mut DirectCompOverlay>,
    anim_burst_start: &mut Option<Instant>,
    active_frame_count: &mut u32,
    surface_state: &mut DualSurfaceState,
    trace: &mut Option<TraceLogger>,
) {
    let mut frames_cleared = 0u32;
    if let Some(start) = anim_burst_start.take() {
        let ms = start.elapsed().as_secs_f64() * 1000.0;
        let fps = if ms > 0.0 {
            (*active_frame_count as f64) / (ms / 1000.0)
        } else {
            0.0
        };
        frames_cleared = *active_frame_count;
        eprintln!(
            "winflow: animation burst done frames={active_frame_count} elapsed={ms:.1}ms effective_fps={fps:.1}"
        );
        *active_frame_count = 0;
    }
    if let Some(overlay) = overlay {
        let clear_start = Instant::now();
        let mut presented = false;
        let topo_changed = overlay.set_hold_visual_active(false);
        let mut hold_clear_present = None;
        let mut anim_clear_present = None;
        if surface_state.hold_surface_dirty || surface_state.hold_needs_update() {
            let clear_dirty =
                union_opt_rect(surface_state.prev2_hold_dirty, surface_state.prev_hold_dirty);
            overlay.clear_hold_dirty(&gpu.context, clear_dirty);
            let stale_other = surface_state.prev_hold_dirty.take();
            hold_clear_present = Some(stale_other);
            surface_state.prev2_hold_dirty = stale_other;
            presented = true;
        }
        if surface_state.anim_surface_dirty {
            let clear_dirty = union_opt_rect(
                surface_state.prev4_anim_dirty,
                union_opt_rect(
                    surface_state.prev3_anim_dirty,
                    union_opt_rect(surface_state.prev2_anim_dirty, surface_state.prev_anim_dirty),
                ),
            );
            overlay.clear_anim_dirty(&gpu.context, clear_dirty);
            let stale_other = surface_state.prev_anim_dirty.take();
            anim_clear_present = Some(stale_other);
            surface_state.prev4_anim_dirty = surface_state.prev3_anim_dirty;
            surface_state.prev3_anim_dirty = surface_state.prev2_anim_dirty;
            surface_state.prev2_anim_dirty = stale_other;
            presented = true;
        }
        if presented {
            overlay.wait_for_gpu_ready(&gpu.context);
            if let Some(dirty) = hold_clear_present {
                let _ = overlay.present_hold_dirty(dirty);
            }
            if let Some(dirty) = anim_clear_present {
                let _ = overlay.present_anim_dirty(dirty);
            }
        }
        if presented || topo_changed {
            let _ = overlay.commit();
        }
        let before_flush_ms = clear_start.elapsed().as_secs_f64() * 1000.0;
        DirectCompOverlay::wait_for_dwm_flush();
        let after_flush_ms = clear_start.elapsed().as_secs_f64() * 1000.0;
        if let Some(logger) = trace.as_mut() {
            logger.write_line(&format!(
                "OverlayClear reason=idle frames={frames_cleared} before_flush_ms={before_flush_ms:.2} after_flush_ms={after_flush_ms:.2}"
            ));
        }
    }
    surface_state.hold_surface_dirty = false;
    surface_state.anim_surface_dirty = false;
    surface_state.presented_hold_version = surface_state.hold_version;
}

/// Pure generation state-machine check for `maybe_post_hide_overlay`.
///
/// Advances `*last_hide_posted_gen` whenever `last_shown_gen` exceeds it, even if
/// `overlay_gen` has moved ahead (e.g. tray pause or a newer `show_overlay_for_animation`
/// call), so the GPU loop never spins in a 20ms polling loop waiting on a superseded generation.
fn next_hide_overlay_gen(
    overlay_gen: &AtomicU64,
    last_shown_gen: u64,
    last_hide_posted_gen: &mut u64,
) -> Option<u64> {
    if last_shown_gen <= *last_hide_posted_gen {
        return None;
    }
    *last_hide_posted_gen = last_shown_gen;
    if last_shown_gen == overlay_gen.load(Ordering::SeqCst) {
        Some(last_shown_gen)
    } else {
        None
    }
}

fn maybe_post_hide_overlay(
    msg_hwnd: HWND,
    overlay_gen: &AtomicU64,
    last_shown_gen: u64,
    last_hide_posted_gen: &mut u64,
) {
    if let Some(gen_id) = next_hide_overlay_gen(overlay_gen, last_shown_gen, last_hide_posted_gen) {
        unsafe {
            let _ = PostMessageW(
                msg_hwnd,
                WM_APP_HIDE_OVERLAY,
                WPARAM(gen_id as usize),
                LPARAM(0),
            );
        }
    }
}

fn restore_fallback_overlay(
    gpu: &GpuContext,
    overlay: &mut Option<DirectCompOverlay>,
    overlay_hwnd: HWND,
) {
    match DirectCompOverlay::new(gpu, overlay_hwnd) {
        Ok(fallback_overlay) => {
            *overlay = Some(fallback_overlay);
        }
        Err(err) => {
            eprintln!(
                "winflow: DisplayChanged fallback DirectCompOverlay recreation failed: {err}"
            );
        }
    }
}

fn recreate_display_resources(
    gpu: &mut GpuContext,
    overlay: &mut Option<DirectCompOverlay>,
    pipeline: &mut RenderPipeline,
    capturer: &mut Option<DesktopCapturer>,
    overlay_hwnd: HWND,
) {
    if let Some(old_overlay) = overlay.as_ref() {
        old_overlay.clear_hold_transparent(&gpu.context);
        old_overlay.clear_anim_transparent(&gpu.context);
        let _ = old_overlay.present_hold_immediate();
        let _ = old_overlay.present_anim_immediate();
        let _ = old_overlay.commit();
    }
    // Drop the old DirectCompOverlay first so its IDCompositionTarget is released
    // before calling CreateTargetForHwnd on the same overlay_hwnd.
    *overlay = None;

    let new_gpu = match GpuContext::new_for_primary_monitor() {
        Ok(g) => g,
        Err(err) => {
            eprintln!("winflow: DisplayChanged GpuContext recreation failed: {err}");
            restore_fallback_overlay(gpu, overlay, overlay_hwnd);
            return;
        }
    };

    let new_overlay = match DirectCompOverlay::new(&new_gpu, overlay_hwnd) {
        Ok(ov) => ov,
        Err(err) => {
            eprintln!("winflow: DisplayChanged DirectCompOverlay recreation failed: {err}");
            restore_fallback_overlay(gpu, overlay, overlay_hwnd);
            return;
        }
    };

    let new_pipeline = match RenderPipeline::new(&new_gpu.device) {
        Ok(p) => p,
        Err(err) => {
            eprintln!("winflow: DisplayChanged RenderPipeline recreation failed: {err}");
            drop(new_overlay);
            restore_fallback_overlay(gpu, overlay, overlay_hwnd);
            return;
        }
    };

    *capturer = match DesktopCapturer::new(&new_gpu) {
        Ok(cap) => Some(cap),
        Err(err) => {
            eprintln!("winflow: DisplayChanged DesktopCapturer recreation failed: {err}");
            None
        }
    };

    *overlay = Some(new_overlay);
    *pipeline = new_pipeline;
    *gpu = new_gpu;
}

#[allow(clippy::too_many_arguments)]
fn gpu_thread_inner(
    overlay_hwnd_raw: isize,
    msg_hwnd_raw: isize,
    overlay_gen: Arc<AtomicU64>,
    exclude_from_capture_active: bool,
    test_parallel_hold: bool,
    rx: Receiver<AppCommand>,
    config: Arc<RwLock<AppConfig>>,
    taskbar: Arc<TaskbarLocator>,
    config_path: &Path,
) -> windows::core::Result<()> {
    let overlay_hwnd = HWND(overlay_hwnd_raw as *mut std::ffi::c_void);
    let msg_hwnd = HWND(msg_hwnd_raw as *mut std::ffi::c_void);
    unsafe {
        let _ = SetPriorityClass(GetCurrentProcess(), ABOVE_NORMAL_PRIORITY_CLASS);
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
    }
    let mut gpu = GpuContext::new_for_primary_monitor()?;
    eprintln!(
        "winflow: GPU ready monitor={}x{} @ ({},{})",
        gpu.monitor.width, gpu.monitor.height, gpu.monitor.rect.left, gpu.monitor.rect.top
    );
    let mut overlay = Some(DirectCompOverlay::new(&gpu, overlay_hwnd)?);
    eprintln!("winflow: DirectCompOverlay (dual-visual) ready");
    let mut pipeline = RenderPipeline::new(&gpu.device)?;
    eprintln!("winflow: RenderPipeline (HLSL Genie + SpringScale) ready");
    let mut capturer = match DesktopCapturer::new(&gpu) {
        Ok(c) => {
            eprintln!(
                "winflow: DesktopCapturer ready (mode={})",
                if c.is_dxgi_active() { "DXGI-zero-copy" } else { "DWM-BitBlt->VRAM" }
            );
            Some(c)
        }
        Err(err) => {
            eprintln!("winflow: DesktopCapturer init failed: {err}");
            None
        }
    };
    let mut cache = SnapshotCache::new(SNAPSHOT_CACHE_LIMIT);
    let mut animator = Animator::new();
    let mut active_frame_count: u32 = 0;
    let mut anim_burst_start: Option<Instant> = None;
    let mut pending_conceal: Vec<(isize, u64)> = Vec::new();
    let mut active_holds: HashMap<isize, HoldState> = HashMap::new();
    let mut hold_seq: u64 = 0;
    let mut surface_state = DualSurfaceState::default();
    let mut last_shown_gen: u64 = 0;
    let mut last_hide_posted_gen: u64 = 0;
    let mut trace = TraceLogger::open_if_enabled();
    let mut trace_draw_order_pending = false;
    let mut last_activity = Instant::now();
    let mut last_cache_prune = Instant::now();
    let mut idle_trimmed = false;

    loop {
        // Advance PostRestore display barriers and expire stale pre-hold / post-restore
        // holds cleanly on every iteration (both idle and active animations).
        let now = Instant::now();
        let display_timing = if any_awaiting_display(&active_holds) {
            DirectCompOverlay::dwm_timing_snapshot()
        } else { None };
        step_post_restore_display(
            &mut active_holds,
            &mut surface_state,
            display_timing,
            window_cloak::reveal_window_async_with_signal,
            now,
        );
        if prune_expired_holds_with(
            &mut active_holds,
            now,
            window_cloak::reveal_window_async,
        ) {
            surface_state.bump_hold_version();
        }
        if animator.is_empty() && !active_holds.is_empty() {
            if let Some(ov) = overlay.as_mut() {
                let _ = ov.ensure_full_size(&gpu);
            }
            sync_idle_holds_overlay(
                &gpu,
                overlay.as_mut(),
                &pipeline,
                &mut animator,
                &mut active_holds,
                &mut hold_seq,
                &mut surface_state,
                &mut trace,
                &mut trace_draw_order_pending,
            );
        }

        window_tracker::set_animation_active(!animator.is_empty());
        // When idle, block with 0% CPU and 0% GPU until an event arrives
        // (or until the nearest active hold expires / display-sync / reveal-poll fires).
        let first_cmd = if animator.is_empty() {
            if let Some(rem) = next_hold_wake_timeout(&active_holds, Instant::now()) {
                match rx.recv_timeout(rem) {
                    Ok(cmd) => Some(cmd),
                    Err(RecvTimeoutError::Timeout) => {
                        if any_awaiting_display(&active_holds) {
                            if overlay.is_some() {
                                DirectCompOverlay::wait_for_dwm_flush();
                            } else {
                                thread::sleep(Duration::from_millis(6));
                            }
                        }
                        let now = Instant::now();
                        step_post_restore_display(
                            &mut active_holds,
                            &mut surface_state,
                            DirectCompOverlay::dwm_timing_snapshot(),
                            window_cloak::reveal_window_async_with_signal,
                            now,
                        );
                        if prune_expired_holds_with(
                            &mut active_holds,
                            now,
                            window_cloak::reveal_window_async,
                        ) {
                            surface_state.bump_hold_version();
                        }
                        if active_holds.is_empty() {
                            if surface_state.any_dirty() || surface_state.hold_needs_update() {
                                clear_idle_overlay(
                                    &gpu,
                                    overlay.as_mut(),
                                    &mut anim_burst_start,
                                    &mut active_frame_count,
                                    &mut surface_state,
                                    &mut trace,
                                );
                            }
                            maybe_post_hide_overlay(
                                msg_hwnd,
                                &overlay_gen,
                                last_shown_gen,
                                &mut last_hide_posted_gen,
                            );
                        } else {
                            if let Some(ov) = overlay.as_mut() {
                                let _ = ov.ensure_full_size(&gpu);
                            }
                            sync_idle_holds_overlay(
                                &gpu,
                                overlay.as_mut(),
                                &pipeline,
                                &mut animator,
                                &mut active_holds,
                                &mut hold_seq,
                                &mut surface_state,
                                &mut trace,
                                &mut trace_draw_order_pending,
                            );
                        }
                        continue;
                    }
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            } else if surface_state.any_dirty() || surface_state.hold_needs_update() {
                clear_idle_overlay(
                    &gpu,
                    overlay.as_mut(),
                    &mut anim_burst_start,
                    &mut active_frame_count,
                    &mut surface_state,
                    &mut trace,
                );
                maybe_post_hide_overlay(
                    msg_hwnd,
                    &overlay_gen,
                    last_shown_gen,
                    &mut last_hide_posted_gen,
                );
                match rx.recv() {
                    Ok(cmd) => Some(cmd),
                    Err(_) => break,
                }
            } else if last_shown_gen > last_hide_posted_gen {
                // UI thread showed the overlay (e.g. just before a command that was
                // skipped without rendering). Give the follow-up command a brief
                // window before posting WM_APP_HIDE_OVERLAY.
                match rx.recv_timeout(Duration::from_millis(20)) {
                    Ok(cmd) => Some(cmd),
                    Err(RecvTimeoutError::Timeout) => {
                        maybe_post_hide_overlay(
                            msg_hwnd,
                            &overlay_gen,
                            last_shown_gen,
                            &mut last_hide_posted_gen,
                        );
                        continue;
                    }
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            } else {
                let now_idle = Instant::now();
                if now_idle.saturating_duration_since(last_cache_prune) >= IDLE_TRIM_DELAY {
                    cache.prune_unpinned_idle(IDLE_MAX_UNPINNED_CACHE, IDLE_TRIM_DELAY, now_idle);
                    last_cache_prune = now_idle;
                }
                if !idle_trimmed {
                    let elapsed = now_idle.saturating_duration_since(last_activity);
                    if elapsed >= IDLE_TRIM_DELAY {
                        cache.prune_unpinned_idle(
                            IDLE_MAX_UNPINNED_CACHE,
                            IDLE_TRIM_DELAY,
                            now_idle,
                        );
                        if let Some(ov) = overlay.as_mut() {
                            ov.shrink_for_idle(&gpu);
                        }
                        if let Some(cap) = capturer.as_mut() {
                            cap.release_idle();
                        }
                        gpu.trim_memory();
                        last_cache_prune = now_idle;
                        idle_trimmed = true;
                        match rx.recv() {
                            Ok(cmd) => Some(cmd),
                            Err(_) => break,
                        }
                    } else {
                        match rx.recv_timeout(IDLE_TRIM_DELAY - elapsed) {
                            Ok(cmd) => Some(cmd),
                            Err(RecvTimeoutError::Timeout) => continue,
                            Err(RecvTimeoutError::Disconnected) => break,
                        }
                    }
                } else {
                    match rx.recv() {
                        Ok(cmd) => Some(cmd),
                        Err(_) => break,
                    }
                }
            }
        } else {
            last_activity = Instant::now();
            idle_trimmed = false;
            rx.try_recv().ok()
        };

        let mut shutdown = false;
        let mut rendered_this_iter = false;

        if let Some(cmd) = first_cmd {
            if !matches!(cmd, AppCommand::RefreshSnapshot { .. } | AppCommand::DropSnapshot { .. }) {
                last_activity = Instant::now();
                idle_trimmed = false;
            }
            if !process_command(
                cmd,
                &mut gpu,
                &mut overlay,
                &mut pipeline,
                &mut capturer,
                &mut cache,
                &mut animator,
                &mut pending_conceal,
                &mut active_holds,
                &mut hold_seq,
                &mut surface_state,
                &mut last_shown_gen,
                &mut last_hide_posted_gen,
                &mut rendered_this_iter,
                exclude_from_capture_active,
                test_parallel_hold,
                &config,
                &taskbar,
                config_path,
                overlay_hwnd,
                &mut trace,
                &mut trace_draw_order_pending,
            ) {
                shutdown = true;
            }
        }

        // Drain any burst of queued commands before rendering the next frame.
        while !shutdown {
            match rx.try_recv() {
                Ok(cmd) => {
                    if !matches!(
                        cmd,
                        AppCommand::RefreshSnapshot { .. } | AppCommand::DropSnapshot { .. }
                    ) {
                        last_activity = Instant::now();
                        idle_trimmed = false;
                    }
                    if !process_command(
                        cmd,
                        &mut gpu,
                        &mut overlay,
                        &mut pipeline,
                        &mut capturer,
                        &mut cache,
                        &mut animator,
                        &mut pending_conceal,
                        &mut active_holds,
                        &mut hold_seq,
                        &mut surface_state,
                        &mut last_shown_gen,
                        &mut last_hide_posted_gen,
                        &mut rendered_this_iter,
                        exclude_from_capture_active,
                        test_parallel_hold,
                        &config,
                        &taskbar,
                        config_path,
                        overlay_hwnd,
                        &mut trace,
                        &mut trace_draw_order_pending,
                    ) {
                        shutdown = true;
                    }
                }
                Err(_) => break,
            }
        }

        if shutdown {
            break;
        }

        if !animator.is_empty() {
            let is_first_frame = anim_burst_start.is_none();
            if is_first_frame {
                anim_burst_start = Some(Instant::now());
                active_frame_count = 0;
                // A running transition owns its cropped texture. Keeping a
                // second duplication stream live makes DWM copy the overlay
                // itself every refresh, even though snapshots are suppressed.
                // New captures (including concurrent pre-holds) reopen lazily.
                if let Some(cap) = capturer.as_mut() {
                    cap.release_idle();
                }
            }
            let frame_start = Instant::now();
            let frame_period = Duration::from_secs_f64(1.0 / gpu.monitor.refresh_hz.max(1) as f64);
            let mut frame_outcome = FrameCompositeOutcome::default();
            if !rendered_this_iter {
                if let Some(ov) = overlay.as_mut() {
                    let _ = ov.ensure_full_size(&gpu);
                    frame_outcome = render_dual_composite_frame(
                        &gpu,
                        ov,
                        &pipeline,
                        &mut animator,
                        &mut active_holds,
                        &mut hold_seq,
                        &mut surface_state,
                        &mut trace,
                        &mut trace_draw_order_pending,
                    );
                    active_frame_count += 1;
                } else {
                    // If overlay recreation failed, drain finished Restore animations so
                    // concealed windows still reveal cleanly instead of stalling.
                    let (_, finished) = animator.tick(Instant::now(), gpu.monitor.rect.center());
                    trace_draw_order_pending = false;
                    for fin in finished {
                        if fin.kind == TransitionKind::Restore {
                            window_cloak::reveal_window_async(fin.hwnd);
                        }
                    }
                }
            } else {
                active_frame_count += 1;
            }

            // Run cross-process pre-concealment AFTER Frame 0 is already presented
            // on screen, off the GPU thread, so it can never cause a blank gap.
            // Retry briefly until Windows finishes setting WS_MINIMIZE (IsIconic == true),
            // aborting immediately if a mid-flight Restore bumped this window's generation.
            if !pending_conceal.is_empty() {
                let batch = std::mem::take(&mut pending_conceal);
                thread::spawn(move || {
                    const RETRY_DELAYS_MS: [u64; 4] = [3, 5, 8, 12];
                    for (hwnd, expected_gen) in batch {
                        for attempt in 0..=RETRY_DELAYS_MS.len() {
                            if window_cloak::conceal_for_restore(hwnd, expected_gen) {
                                break;
                            }
                            if window_cloak::snapshot_generation(hwnd) != expected_gen {
                                break;
                            }
                            if let Some(&delay_ms) = RETRY_DELAYS_MS.get(attempt) {
                                thread::sleep(Duration::from_millis(delay_ms));
                            }
                        }
                    }
                });
            }

            // Strictly zero-backlog pacing locked to the primary monitor hardware VBlank.
            // Skip duplicate wait when PreHoldFrame, a Restore commit-wait, or a slightly
            // contended Present1 already spanned >= 1 monitor refresh period this iteration.
            let frame_crossed_vblank = frame_start.elapsed() >= frame_period;
            if !rendered_this_iter && !frame_outcome.refresh_advanced && !frame_crossed_vblank {
                if overlay.is_some() {
                    let vb_t0 = Instant::now();
                    DirectCompOverlay::wait_for_vblank(&gpu.output);
                    let vb_ms = vb_t0.elapsed().as_secs_f64() * 1000.0;
                    if vb_ms > 7.5 {
                        if let Some(logger) = trace.as_mut() {
                            logger.write_line(&format!("SlowVBlank vb_ms={:.2}", vb_ms));
                        }
                    }
                } else {
                    thread::sleep(Duration::from_millis(8));
                }
            }
            if animator.is_empty() {
                if let Some(start) = anim_burst_start.take() {
                    let ms = start.elapsed().as_secs_f64() * 1000.0;
                    let fps = if ms > 0.0 {
                        (active_frame_count as f64) / (ms / 1000.0)
                    } else {
                        0.0
                    };
                    eprintln!(
                        "winflow: animation burst done frames={active_frame_count} elapsed={ms:.1}ms effective_fps={fps:.1}"
                    );
                }
            }
        } else if !active_holds.is_empty()
            && !rendered_this_iter
            && ((surface_state.anim_surface_dirty && !has_awaiting_anim_display(&active_holds))
                || surface_state.hold_needs_update())
        {
            if let Some(ov) = overlay.as_mut() {
                let _ = ov.ensure_full_size(&gpu);
            }
            sync_idle_holds_overlay(
                &gpu,
                overlay.as_mut(),
                &pipeline,
                &mut animator,
                &mut active_holds,
                &mut hold_seq,
                &mut surface_state,
                &mut trace,
                &mut trace_draw_order_pending,
            );
        }

        window_cloak::sweep_stale_restores(Duration::from_millis(1800));
    }

    // Clear both visuals before shutting down so no stale frame remains.
    if let Some(ov) = overlay.as_ref() {
        ov.clear_hold_transparent(&gpu.context);
        ov.clear_anim_transparent(&gpu.context);
        let _ = ov.present_hold_immediate();
        let _ = ov.present_anim_immediate();
        let _ = ov.commit();
    }
    Ok(())
}

fn is_hwnd_iconic(hwnd_raw: isize) -> bool {
    if hwnd_raw == 0 {
        return false;
    }
    let hwnd = HWND(hwnd_raw as *mut std::ffi::c_void);
    unsafe { IsWindow(hwnd).as_bool() && IsIconic(hwnd).as_bool() }
}

/// Remove `target_hwnd` (the newly foregrounded or restoring window) and any
/// non-iconic `PreHold` holds older than `HOLD_FOREGROUND_GRACE`, while preserving
/// `PreHold` holds whose window is already `IsIconic` OR was held within the last 35ms,
/// and ALWAYS preserving `PostRestore` settle holds (since Windows fires
/// `EVENT_SYSTEM_FOREGROUND` for the restored window right during/after Restore).
fn retain_holds_on_foreground_change(
    active_holds: &mut HashMap<isize, HoldState>,
    target_hwnd: isize,
    now: Instant,
    mut is_iconic_fn: impl FnMut(isize) -> bool,
) {
    active_holds.retain(|&h, hold| match hold.kind {
        HoldKind::PostRestore { .. } => true,
        HoldKind::PreHold => {
            h != target_hwnd
                && (is_iconic_fn(h)
                    || now.saturating_duration_since(hold.created_at) < HOLD_FOREGROUND_GRACE)
        }
    });
}

/// Select the best frame for `PreHoldFrame`:
/// 1. Prefer an already-warmed `SnapshotCache` entry if `<= 250ms` old and both
///    its position (`left`/`top`) and size (`width`/`height`) match `visible_rect`
///    within `<= 4px` (0.0ms capture latency).
/// 2. Otherwise capture a fresh frame when allowed, falling back to `cache.get`.
/// Returns `(frame, used_cache)`.
#[allow(clippy::too_many_arguments)]
fn pick_pre_hold_frame(
    hwnd: isize,
    rect: RectPx,
    visible_rect: RectPx,
    now: Instant,
    exclude_from_capture_active: bool,
    active_holds_empty: bool,
    cache: &SnapshotCache,
    mut capture_fn: impl FnMut(isize, RectPx) -> Option<CapturedFrame>,
) -> (Option<CapturedFrame>, bool) {
    if let Some(cached) = cache.get(hwnd) {
        let age_ok =
            now.saturating_duration_since(cached.captured_at) <= PRE_HOLD_WARM_CACHE_MAX_AGE;
        let pos_and_size_ok = visible_rect.is_valid()
            && (cached.rect.left - visible_rect.left).abs()
                <= PRE_HOLD_WARM_CACHE_SIZE_TOLERANCE_PX
            && (cached.rect.top - visible_rect.top).abs()
                <= PRE_HOLD_WARM_CACHE_SIZE_TOLERANCE_PX
            && (cached.rect.width() - visible_rect.width()).abs()
                <= PRE_HOLD_WARM_CACHE_SIZE_TOLERANCE_PX
            && (cached.rect.height() - visible_rect.height()).abs()
                <= PRE_HOLD_WARM_CACHE_SIZE_TOLERANCE_PX;
        if age_ok && pos_and_size_ok {
            return (Some(cached), true);
        }
    }

    if exclude_from_capture_active || active_holds_empty {
        if let Some(fresh) = capture_fn(hwnd, rect) {
            return (Some(fresh), false);
        }
    }

    match cache.get(hwnd) {
        Some(fallback) => (Some(fallback), true),
        None => (None, false),
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_pre_hold_frame(
    hwnd: isize,
    rect: RectPx,
    monitor_rect: RectPx,
    ack: Sender<()>,
    exclude_from_capture_active: bool,
    test_parallel_hold: bool,
    cache: &mut SnapshotCache,
    animator: &mut Animator,
    active_holds: &mut HashMap<isize, HoldState>,
    hold_seq: &mut u64,
    surface_state: &mut DualSurfaceState,
    rendered_this_iter: &mut bool,
    capture_fn: impl FnMut(isize, RectPx) -> Option<CapturedFrame>,
    mut present_holds: impl FnMut(
        &mut Animator,
        &mut HashMap<isize, HoldState>,
        &mut u64,
        &mut DualSurfaceState,
    ) -> bool,
) -> (bool, bool, f64) {
    let started = Instant::now();
    let can_capture_window = !animator.is_animating(hwnd)
        && !window_cloak::is_concealed(hwnd)
        && !window_cloak::is_window_cloaked(hwnd);

    // When animations are already in flight, only capture & hold if WDA_EXCLUDEFROMCAPTURE
    // is active (or `--test-parallel-hold` is passed for visual E2E capture verification)
    // so we never capture the overlay itself into the new hold texture.
    // Because `hold_visual` sits strictly behind `anim_visual`, holding App 2 while
    // App 1 is minimizing causes ZERO occlusion and ZERO flip-discard of App 1.
    let allowed_while_animating =
        animator.is_empty() || exclude_from_capture_active || test_parallel_hold;
    let mut held = false;
    let mut used_cache = false;

    if allowed_while_animating && can_capture_window {
        let visible_rect = clamp_rect_to_monitor(rect, monitor_rect);
        let safe_for_live_capture = animator.is_empty() && active_holds.is_empty();
        let (frame, from_cache) = pick_pre_hold_frame(
            hwnd,
            rect,
            visible_rect,
            started,
            exclude_from_capture_active,
            safe_for_live_capture,
            cache,
            capture_fn,
        );

        if let Some(frame) = frame {
            used_cache = from_cache;
            if !from_cache {
                cache.insert(frame.clone());
            }
            *hold_seq = hold_seq.wrapping_add(1);
            let now = Instant::now();
            active_holds.insert(
                hwnd,
                HoldState {
                    hwnd,
                    frame,
                    created_at: now,
                    expires_at: now + PRE_HOLD_TIMEOUT,
                    seq: *hold_seq,
                    kind: HoldKind::PreHold,
                },
            );
            surface_state.bump_hold_version();
            held = true;
            if present_holds(animator, active_holds, hold_seq, surface_state) {
                *rendered_this_iter = true;
            }
        }
    }

    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    let _ = ack.send(());
    (held, used_cache, elapsed_ms)
}

#[allow(clippy::too_many_arguments)]
fn handle_minimize_end_cmd(
    hwnd: isize,
    rect: RectPx,
    cursor: crate::types::PointPx,
    process_name: &str,
    title: &str,
    concealed: bool,
    monitor: MonitorInfo,
    config: &Arc<RwLock<AppConfig>>,
    taskbar: &Arc<TaskbarLocator>,
    cache: &mut SnapshotCache,
    animator: &mut Animator,
    pending_conceal: &mut Vec<(isize, u64)>,
    active_holds: &mut HashMap<isize, HoldState>,
    surface_state: &mut DualSurfaceState,
    trace: &mut Option<TraceLogger>,
    trace_draw_order_pending: &mut bool,
) -> bool {
    // Remove any hold for the restoring window immediately and prune stale non-iconic
    // PreHold holds, while preserving PostRestore settle holds for other windows and
    // any PreHold whose window is already `IsIconic` or held within the 35ms grace window.
    let prev_holds = active_holds.len();
    active_holds.remove(&hwnd);
    retain_holds_on_foreground_change(active_holds, hwnd, Instant::now(), is_hwnd_iconic);
    let holds_changed = active_holds.len() != prev_holds;
    if holds_changed {
        surface_state.bump_hold_version();
    }
    // Cancel any queued conceal for this HWND so a fast reversal never hides it later.
    pending_conceal.retain(|&(h, _)| h != hwnd);

    let (enabled, style, duration_ms) = {
        let cfg = config.read().unwrap_or_else(|e| e.into_inner());
        (
            cfg.general.enabled && cfg.restore.enabled,
            cfg.restore.style,
            cfg.restore.duration_ms,
        )
    };
    if !enabled {
        let was_animating = animator.is_animating(hwnd);
        if was_animating {
            animator.cancel(hwnd);
        }
        window_cloak::reveal_window_async(hwnd);
        if let Some(logger) = trace.as_mut() {
            logger.log_transition(
                "MinimizeEnd",
                hwnd,
                process_name,
                None,
                concealed,
                "disabled",
                animator.active_count(),
            );
        }
        return holds_changed || was_animating;
    }

    // Only animate Restore if the real window was concealed while minimized;
    // otherwise the real window is already visible onscreen, so cancel any
    // in-flight Minimize animation immediately instead of playing a double ghost.
    if !concealed {
        let was_animating = animator.is_animating(hwnd);
        if was_animating {
            animator.cancel(hwnd);
        }
        if window_cloak::is_window_cloaked(hwnd) {
            window_cloak::reveal_window_async(hwnd);
        }
        if let Some(logger) = trace.as_mut() {
            logger.log_transition(
                "MinimizeEnd",
                hwnd,
                process_name,
                None,
                concealed,
                "skipped_unconcealed",
                animator.active_count(),
            );
        }
        return holds_changed || was_animating;
    }

    // Use the cached VRAM texture (0ms latency) — never capture the concealed window.
    cache.unpin(hwnd);
    if let Some(mut frame) = cache.get(hwnd) {
        let visible_rect = clamp_rect_to_monitor(rect, monitor.rect);
        if visible_rect.is_valid()
            && (frame.rect.width() - visible_rect.width()).abs() <= 8
            && (frame.rect.height() - visible_rect.height()).abs() <= 8
        {
            frame.rect = visible_rect;
        }
        let draw_rect = frame.rect;
        eprintln!("winflow: MinimizeEnd hwnd={hwnd:#x} proc={process_name} style={style:?}");
        let (anchor, slot_w) =
            taskbar.resolve_anchor(process_name, title, draw_rect, cursor, monitor);
        animator.start_or_reverse(
            TransitionKind::Restore,
            style,
            duration_ms,
            frame,
            anchor,
            slot_w,
            0,
            None,
        );
        *trace_draw_order_pending = true;
        if let Some(logger) = trace.as_mut() {
            logger.log_transition(
                "MinimizeEnd",
                hwnd,
                process_name,
                None,
                concealed,
                "cache",
                animator.active_count(),
            );
        }
        true
    } else {
        // No snapshot to animate: immediately reveal the real window!
        window_cloak::reveal_window_async(hwnd);
        if let Some(logger) = trace.as_mut() {
            logger.log_transition(
                "MinimizeEnd",
                hwnd,
                process_name,
                None,
                concealed,
                "none",
                animator.active_count(),
            );
        }
        holds_changed
    }
}

#[allow(clippy::too_many_arguments)]
fn process_command(
    cmd: AppCommand,
    gpu: &mut GpuContext,
    overlay: &mut Option<DirectCompOverlay>,
    pipeline: &mut RenderPipeline,
    capturer: &mut Option<DesktopCapturer>,
    cache: &mut SnapshotCache,
    animator: &mut Animator,
    pending_conceal: &mut Vec<(isize, u64)>,
    active_holds: &mut HashMap<isize, HoldState>,
    hold_seq: &mut u64,
    surface_state: &mut DualSurfaceState,
    last_shown_gen: &mut u64,
    last_hide_posted_gen: &mut u64,
    rendered_this_iter: &mut bool,
    exclude_from_capture_active: bool,
    test_parallel_hold: bool,
    config: &Arc<RwLock<AppConfig>>,
    taskbar: &Arc<TaskbarLocator>,
    config_path: &Path,
    overlay_hwnd: HWND,
    trace: &mut Option<TraceLogger>,
    trace_draw_order_pending: &mut bool,
) -> bool {
    match cmd {
        AppCommand::OverlayShown(g) => {
            *last_shown_gen = (*last_shown_gen).max(g);
        }
        AppCommand::PreWarmOverlay => {
            if let Some(ov) = overlay.as_mut() {
                let _ = ov.ensure_full_size(gpu);
            }
            if let Some(cap) = capturer.as_mut() {
                cap.ensure_ready(gpu);
            }
        }
        AppCommand::CaptureIsolatedSnapshot { hwnd, rect } => {
            if !animator.is_empty()
                || !active_holds.is_empty()
                || window_cloak::is_concealed(hwnd)
                || window_cloak::is_window_cloaked(hwnd)
                || window_cloak::is_recently_revealed(hwnd, Duration::from_millis(120))
                || is_hwnd_iconic(hwnd)
            {
                return true;
            }
            let visible_rect = clamp_rect_to_monitor(rect, gpu.monitor.rect);
            if let Some(frame) =
                capture::dxgi_dup::capture_window_isolated(gpu, hwnd, visible_rect)
            {
                cache.insert(frame);
            }
        }
        AppCommand::PreHoldFrame {
            hwnd,
            rect,
            allow_occluded,
            ack,
        } => {
            let visible_rect = clamp_rect_to_monitor(rect, gpu.monitor.rect);
            let occluded =
                capture::dxgi_dup::is_window_occluded_by_upper(hwnd, visible_rect, overlay_hwnd);
            if occluded && !allow_occluded {
                // Never draw a static hold of a background window on top of an overlapping
                // foreground window (e.g. Clash Verge sitting in front of T3 Code), and never
                // capture the upper window into the background window's snapshot cache.
                let _ = ack.send(());
                return true;
            }
            if let Some(ov) = overlay.as_mut() {
                let _ = ov.ensure_full_size(gpu);
            }
            let pre_hold_start = Instant::now();
            let recently_revealed =
                window_cloak::is_recently_revealed(hwnd, Duration::from_millis(120));
            let (held, used_cache, elapsed_ms) = handle_pre_hold_frame(
                hwnd,
                rect,
                gpu.monitor.rect,
                ack,
                exclude_from_capture_active,
                test_parallel_hold,
                cache,
                animator,
                active_holds,
                hold_seq,
                surface_state,
                rendered_this_iter,
                |target_hwnd, target_rect| {
                    if recently_revealed {
                        return None;
                    }
                    if occluded {
                        return capture::dxgi_dup::capture_window_isolated(
                            gpu,
                            target_hwnd,
                            clamp_rect_to_monitor(target_rect, gpu.monitor.rect),
                        );
                    }
                    if capturer.is_none() {
                        *capturer = DesktopCapturer::new(gpu).ok();
                    }
                    capturer
                        .as_mut()
                        .and_then(|cap| cap.capture_window(gpu, target_hwnd, target_rect))
                },
                |anim, holds, seq, surf| {
                    if let Some(ov) = overlay.as_mut() {
                        *trace_draw_order_pending = true;
                        let outcome = render_dual_composite_frame(
                            gpu,
                            ov,
                            pipeline,
                            anim,
                            holds,
                            seq,
                            surf,
                            trace,
                            trace_draw_order_pending,
                        );
                        let before_flush_ms = pre_hold_start.elapsed().as_secs_f64() * 1000.0;
                        // Ensure DirectComposition finishes latching the pixel-identical hold
                        // frame onto DWM BEFORE releasing the click to the target app.
                        if !outcome.did_commit_wait {
                            ov.wait_for_commit_completion();
                        }
                        DirectCompOverlay::wait_for_dwm_flush();
                        let after_flush_ms = pre_hold_start.elapsed().as_secs_f64() * 1000.0;
                        if let Some(logger) = trace.as_mut() {
                            logger.write_line(&format!(
                                "PreHoldPresentDone hwnd={hwnd:#x} before_flush_ms={before_flush_ms:.2} after_flush_ms={after_flush_ms:.2}"
                            ));
                        }
                        true
                    } else {
                        false
                    }
                },
            );
            if let Some(logger) = trace.as_mut() {
                logger.log_pre_hold(hwnd, held, used_cache, animator.active_count(), elapsed_ms);
            }
        }
        AppCommand::CancelHold { new_foreground } => {
            let prev_len = active_holds.len();
            retain_holds_on_foreground_change(
                active_holds,
                new_foreground,
                Instant::now(),
                is_hwnd_iconic,
            );
            let after_len = active_holds.len();
            if after_len != prev_len {
                surface_state.bump_hold_version();
                *rendered_this_iter = false;
            }
            if let Some(logger) = trace.as_mut() {
                logger.log_cancel_hold(new_foreground, prev_len, after_len);
            }
        }
        AppCommand::Shutdown => {
            if !active_holds.is_empty() {
                active_holds.clear();
                surface_state.bump_hold_version();
            }
            animator.clear();
            pending_conceal.clear();
            window_cloak::reveal_all();
            return false;
        }
        AppCommand::SetEnabled(enabled) => {
            if !enabled {
                if !active_holds.is_empty() {
                    active_holds.clear();
                    surface_state.bump_hold_version();
                }
                animator.clear();
                pending_conceal.clear();
                window_cloak::reveal_all();
                *last_hide_posted_gen = *last_shown_gen;
                if surface_state.any_dirty() || surface_state.hold_needs_update() {
                    if let Some(ov) = overlay.as_ref() {
                        let mut presented = false;
                        if surface_state.hold_surface_dirty || surface_state.hold_needs_update() {
                            ov.clear_hold_transparent(&gpu.context);
                            let _ = ov.present_hold_immediate();
                            presented = true;
                        }
                        if surface_state.anim_surface_dirty {
                            ov.clear_anim_transparent(&gpu.context);
                            let _ = ov.present_anim_immediate();
                            presented = true;
                        }
                        if presented {
                            let _ = ov.commit();
                        }
                        if let Some(logger) = trace.as_mut() {
                            logger.write_line("OverlayClear reason=disabled");
                        }
                    }
                    surface_state.mark_all_clean();
                }
            }
        }
        AppCommand::SetMinimizeStyle(_) => {
            // Already updated in shared `config`.
        }
        AppCommand::ReloadConfig => {
            let _ = AppConfig::load_or_default(config_path);
        }
        AppCommand::DropSnapshot { hwnd } => {
            cache.remove(hwnd);
        }
        AppCommand::WorkAreaChanged(new_rect) => {
            if let Some(ov) = overlay.as_mut() {
                match ov.resize(gpu, new_rect) {
                    Ok(()) => {
                        surface_state.mark_all_clean();
                        if !active_holds.is_empty() {
                            surface_state.bump_hold_version();
                        }
                        if animator.is_empty() && !active_holds.is_empty() {
                            render_dual_composite_frame(
                                gpu,
                                ov,
                                pipeline,
                                animator,
                                active_holds,
                                hold_seq,
                                surface_state,
                                trace,
                                trace_draw_order_pending,
                            );
                        }
                    }
                    Err(err) => {
                        eprintln!("winflow: WorkAreaChanged overlay resize failed: {err}");
                    }
                }
            }
        }
        AppCommand::DisplayChanged => {
            if !active_holds.is_empty() {
                active_holds.clear();
                surface_state.bump_hold_version();
            }
            animator.clear();
            cache.clear();
            pending_conceal.clear();
            // Since Restore snapshots were just cleared, immediately reveal any concealed
            // minimized windows so none can ever become invisible on next restore!
            window_cloak::reveal_all();
            *last_hide_posted_gen = *last_shown_gen;
            recreate_display_resources(gpu, overlay, pipeline, capturer, overlay_hwnd);
            surface_state.mark_all_clean();
        }
        AppCommand::RefreshSnapshot { hwnd, rect } => {
            // Never contend with active animations or holds on the GPU thread, never capture a
            // cloaked/just-revealed window before it finishes repainting, and never overwrite a
            // clean cached snapshot with a desktop crop polluted by an overlapping upper window.
            if !animator.is_empty()
                || !active_holds.is_empty()
                || window_cloak::is_concealed(hwnd)
                || window_cloak::is_window_cloaked(hwnd)
                || window_cloak::is_recently_revealed(hwnd, Duration::from_millis(120))
                || capture::dxgi_dup::is_window_occluded_by_upper(
                    hwnd,
                    clamp_rect_to_monitor(rect, gpu.monitor.rect),
                    overlay_hwnd,
                )
            {
                return true;
            }
            if capturer.is_none() {
                *capturer = DesktopCapturer::new(gpu).ok();
            }
            if let Some(cap) = capturer.as_mut() {
                if let Some(seq) = cap.try_refresh_dxgi(gpu) {
                    let Some(clamped_rect) = cap.clamp_window_rect(gpu, rect) else {
                        return true;
                    };
                    if cache.touch_if_matching(hwnd, clamped_rect, seq) {
                        return true;
                    }
                    if let Some(frame) = cap.crop_cached_dxgi(gpu, hwnd, rect) {
                        cache.insert_with_seq(frame, Some(seq));
                        return true;
                    }
                }
                if let Some(frame) = cap.capture_window(gpu, hwnd, rect) {
                    cache.insert(frame);
                }
            }
        }
        AppCommand::MinimizeStart {
            hwnd,
            rect,
            cursor,
            process_name,
            title,
            z_rank,
            event_time,
        } => {
            window_cloak::restore_process_tree_priority(hwnd);
            let held_frame = active_holds.remove(&hwnd).map(|h| h.frame);
            if held_frame.is_some() {
                surface_state.bump_hold_version();
                *rendered_this_iter = false;
            }

            let (enabled, style, duration_ms) = {
                let cfg = config.read().unwrap_or_else(|e| e.into_inner());
                (
                    cfg.general.enabled && cfg.minimize.enabled,
                    cfg.minimize.style,
                    cfg.minimize.duration_ms,
                )
            };
            if !enabled {
                return true;
            }

            let visible_rect = clamp_rect_to_monitor(rect, gpu.monitor.rect);

            // Never capture the desktop underneath a window that is still concealed or stuck
            // at LWA_ALPHA == 0, otherwise we would capture other windows sitting behind it!
            let is_still_concealed = window_cloak::is_concealed(hwnd)
                || window_cloak::is_window_cloaked(hwnd)
                || window_cloak::is_reveal_in_flight(hwnd);
            let occluded_by_upper = !is_still_concealed
                && capture::dxgi_dup::is_window_occluded_by_upper(
                    hwnd,
                    visible_rect,
                    overlay_hwnd,
                );

            // Priority:
            // - Occluded behind another visible window (e.g. Clash Verge above T3 Code):
            //   1. Exact isolated Pre-Hold frame (captured behind upper window before minimize)
            //   2. Isolated PrintWindow(PW_RENDERFULLCONTENT) of ONLY `hwnd` (if still non-iconic)
            //   3. Clean VRAM cache.
            //   (Never crop the flat desktop, which would bake the upper window into `hwnd`!)
            // - Unoccluded normal window:
            //   1. Exact Pre-Hold frame -> 2. Hot VRAM cache -> 3. Zero-copy DXGI desktop crop.
            let mut frame_source = "none";
            let frame = if occluded_by_upper {
                held_frame
                    .map(|f| {
                        frame_source = "pre_hold_isolated";
                        f
                    })
                    .or_else(|| {
                        if is_hwnd_iconic(hwnd) {
                            return None;
                        }
                        capture::dxgi_dup::capture_window_isolated(gpu, hwnd, visible_rect).map(
                            |f| {
                                frame_source = "isolated_pw";
                                f
                            },
                        )
                    })
                    .or_else(|| {
                        cache
                            .get(hwnd)
                            .filter(|f| {
                                (f.rect.width() - visible_rect.width()).abs() <= 64
                                    && (f.rect.height() - visible_rect.height()).abs() <= 64
                            })
                            .map(|f| {
                                frame_source = "cache";
                                f
                            })
                    })
            } else {
                held_frame
                    .map(|f| {
                        frame_source = "pre_hold";
                        f
                    })
                    .or_else(|| {
                        cache
                            .get(hwnd)
                            .filter(|f| {
                                (f.rect.width() - visible_rect.width()).abs() <= 64
                                    && (f.rect.height() - visible_rect.height()).abs() <= 64
                            })
                            .map(|f| {
                                frame_source = "cache";
                                f
                            })
                    })
                    .or_else(|| {
                        if is_still_concealed {
                            return None;
                        }
                        if capturer.is_none() {
                            *capturer = DesktopCapturer::new(gpu).ok();
                        }
                        capturer
                            .as_mut()
                            .and_then(|cap| cap.capture_window(gpu, hwnd, rect))
                            .map(|f| {
                                frame_source = "capture";
                                f
                            })
                    })
            };

            if let Some(frame) = frame {
                let draw_rect = frame.rect;
                eprintln!(
                    "winflow: MinimizeStart hwnd={hwnd:#x} proc={process_name} rect=({},{},{},{}) style={style:?} z={z_rank}",
                    draw_rect.left, draw_rect.top, draw_rect.right, draw_rect.bottom
                );
                // Pin this minimized window's snapshot in VRAM so it survives long
                // background intervals (10+ minutes) without getting evicted!
                cache.insert(frame.clone());
                cache.pin(hwnd);
                // Defer cross-process pre-concealment until AFTER Frame 0 is presented
                // so the overlay hits the screen with minimum possible latency.
                let generation = window_cloak::snapshot_generation(hwnd);
                pending_conceal.push((hwnd, generation));
                let (anchor, slot_w) =
                    taskbar.resolve_anchor(&process_name, &title, draw_rect, cursor, gpu.monitor);
                animator.start_or_reverse(
                    TransitionKind::Minimize,
                    style,
                    duration_ms,
                    frame,
                    anchor,
                    slot_w,
                    z_rank,
                    Some(event_time),
                );
                *rendered_this_iter = false;
                *trace_draw_order_pending = true;
                if let Some(logger) = trace.as_mut() {
                    logger.log_transition(
                        "MinimizeStart",
                        hwnd,
                        &process_name,
                        Some(z_rank),
                        is_still_concealed,
                        frame_source,
                        animator.active_count(),
                    );
                }
            } else {
                if is_still_concealed {
                    window_cloak::reveal_window_async(hwnd);
                }
                eprintln!("winflow: MinimizeStart skipped (no frame) hwnd={hwnd:#x} proc={process_name}");
                if let Some(logger) = trace.as_mut() {
                    logger.log_transition(
                        "MinimizeStart",
                        hwnd,
                        &process_name,
                        Some(z_rank),
                        is_still_concealed,
                        frame_source,
                        animator.active_count(),
                    );
                }
            }
        }
        AppCommand::MinimizeEnd {
            hwnd,
            rect,
            cursor,
            process_name,
            title,
            concealed,
        } => {
            if handle_minimize_end_cmd(
                hwnd,
                rect,
                cursor,
                &process_name,
                &title,
                concealed,
                gpu.monitor,
                config,
                taskbar,
                cache,
                animator,
                pending_conceal,
                active_holds,
                surface_state,
                trace,
                trace_draw_order_pending,
            ) {
                *rendered_this_iter = false;
            }
        }
        AppCommand::WindowClosed { hwnd, rect, .. } => {
            let held_frame = active_holds.remove(&hwnd).map(|h| h.frame);
            if held_frame.is_some() {
                surface_state.bump_hold_version();
                *rendered_this_iter = false;
            }
            pending_conceal.retain(|&(h, _)| h != hwnd);
            window_cloak::reveal_window_async(hwnd);
            let (enabled, style, duration_ms) = {
                let cfg = config.read().unwrap_or_else(|e| e.into_inner());
                (
                    cfg.general.enabled && cfg.close.enabled,
                    cfg.close.style,
                    cfg.close.duration_ms,
                )
            };
            if !enabled {
                cache.remove(hwnd);
                return true;
            }

            // Promote any active PreHold snapshot FIRST so closing via `×` transitions
            // directly from `hold_visual` -> `anim_visual` without a vanish/pop-back flash.
            let close_frame = held_frame.or_else(|| cache.take(hwnd));
            cache.remove(hwnd);
            if let Some(mut frame) = close_frame {
                eprintln!("winflow: WindowClosed hwnd={hwnd:#x} style={style:?}");
                let visible_rect = clamp_rect_to_monitor(rect, gpu.monitor.rect);
                if visible_rect.is_valid()
                    && (frame.rect.width() - visible_rect.width()).abs() <= 8
                    && (frame.rect.height() - visible_rect.height()).abs() <= 8
                {
                    frame.rect = visible_rect;
                }
                let center = frame.rect.center();
                animator.start_or_reverse(
                    TransitionKind::Close,
                    style,
                    duration_ms,
                    frame,
                    center,
                    48.0,
                    0,
                    None,
                );
                *rendered_this_iter = false;
                *trace_draw_order_pending = true;
            }
        }
    }

    true
}

fn handle_cli_autostart_flags() -> Option<i32> {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--install-autostart") {
        match autostart::enable_autostart() {
            Ok(()) => {
                println!(
                    "WinFlow elevated autostart task '{}' installed.",
                    autostart::AUTOSTART_TASK_NAME
                );
                return Some(0);
            }
            Err(err) => {
                eprintln!("winflow: failed to install autostart: {err}");
                return Some(1);
            }
        }
    }
    if args.iter().any(|a| a == "--uninstall-autostart") {
        match autostart::disable_autostart() {
            Ok(()) => {
                println!(
                    "WinFlow autostart task '{}' removed.",
                    autostart::AUTOSTART_TASK_NAME
                );
                return Some(0);
            }
            Err(err) => {
                eprintln!("winflow: failed to uninstall autostart: {err}");
                return Some(1);
            }
        }
    }
    if args.iter().any(|a| a == "--autostart-status") {
        let enabled = autostart::is_autostart_enabled();
        let elevated = autostart::is_process_elevated();
        println!(
            "autostart={} elevated={}",
            if enabled { "enabled" } else { "disabled" },
            elevated
        );
        return Some(if enabled { 0 } else { 1 });
    }
    None
}

fn main() {
    if let Some(exit_code) = handle_cli_autostart_flags() {
        std::process::exit(exit_code);
    }

    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }

    let _single_instance = match SingleInstanceGuard::acquire() {
        Some(guard) => guard,
        None => {
            eprintln!("winflow: another instance is already running.");
            return;
        }
    };

    init_trace_logger();

    let config_path = resolve_config_path();
    let initial_config = AppConfig::load_or_default(&config_path);
    let disable_native = initial_config.general.disable_native_animations;
    let refresh_ms = initial_config.general.snapshot_refresh_ms.clamp(100, 2000) as u32;

    // Heal any windows left stranded at LWA_ALPHA == 0 from an earlier killed instance,
    // and restore the taskbar if an older WinFlow build demoted its topmost state.
    window_cloak::heal_all_stranded_on_startup();
    restore_taskbar_topmost_if_demoted(window_tracker::is_fullscreen_app_active());

    let shutdown_event = unsafe {
        match CreateEventW(None, true, false, w!("Local\\WinFlowShutdownEvent")) {
            Ok(ev) => {
                let _ = ResetEvent(ev);
                ev
            }
            Err(_) => HANDLE::default(),
        }
    };

    let _native_anim_guard = NativeAnimationGuard::new(disable_native);
    let _cloak_guard = window_cloak::CloakGuard;

    let config = Arc::new(RwLock::new(initial_config));
    let taskbar = Arc::new(TaskbarLocator::new());
    let (tx, rx) = unbounded::<AppCommand>();

    let allow_capture = std::env::args().any(|a| a == "--allow-capture");
    let test_parallel_hold = std::env::args().any(|a| a == "--test-parallel-hold");
    let primary_monitor = query_primary_monitor_info();
    let overlay_rect = compute_overlay_rect(primary_monitor.rect);
    let overlay_gen = Arc::new(AtomicU64::new(0));
    let (overlay_hwnd, exclude_from_capture_active) =
        match create_overlay_hwnd(primary_monitor, !allow_capture) {
            Ok(res) => res,
            Err(err) => {
                eprintln!("winflow: failed to create overlay window: {err}");
                unsafe {
                    if !shutdown_event.is_invalid() {
                        let _ = CloseHandle(shutdown_event);
                    }
                }
                return;
            }
        };

    let msg_hwnd = match create_message_hwnd() {
        Ok(h) => h,
        Err(err) => {
            eprintln!("winflow: failed to create host window: {err}");
            unsafe {
                let _ = DestroyWindow(overlay_hwnd);
                if !shutdown_event.is_invalid() {
                    let _ = CloseHandle(shutdown_event);
                }
            }
            return;
        }
    };

    let tray = TrayIcon::new(msg_hwnd, autostart::is_process_elevated()).ok();
    let tracker = match WindowTracker::install(
        tx.clone(),
        Arc::clone(&config),
        Arc::clone(&taskbar),
    ) {
        Ok(t) => t,
        Err(err) => {
            eprintln!("winflow: failed to install WinEvent hooks: {err}");
            unsafe {
                let _ = DestroyWindow(msg_hwnd);
                let _ = DestroyWindow(overlay_hwnd);
                if !shutdown_event.is_invalid() {
                    let _ = CloseHandle(shutdown_event);
                }
            }
            return;
        }
    };

    // Seed an initial foreground snapshot immediately on startup.
    tracker.tick_snapshot_refresh();

    let gpu_thread = {
        let overlay_raw = overlay_hwnd.0 as isize;
        let msg_raw = msg_hwnd.0 as isize;
        let overlay_gen_clone = Arc::clone(&overlay_gen);
        let config_clone = Arc::clone(&config);
        let taskbar_clone = Arc::clone(&taskbar);
        let cfg_path_clone = config_path.clone();
        thread::Builder::new()
            .name("winflow-gpu".to_string())
            .spawn(move || {
                run_gpu_thread(
                    overlay_raw,
                    msg_raw,
                    overlay_gen_clone,
                    exclude_from_capture_active,
                    test_parallel_hold,
                    rx,
                    config_clone,
                    taskbar_clone,
                    cfg_path_clone,
                )
            })
            .expect("failed to spawn winflow-gpu thread")
    };

    UI_CTX.with(|cell| {
        *cell.borrow_mut() = Some(UiContext {
            tx: tx.clone(),
            config: Arc::clone(&config),
            config_path,
            tray: tray.map(Rc::new),
            tracker: Some(Rc::new(tracker)),
            overlay_hwnd,
            overlay_rect,
            overlay_visible: false,
            overlay_below_hwnd: None,
            overlay_gen,
            shutdown_event,
        });
    });

    unsafe {
        let _ = SetTimer(msg_hwnd, TIMER_SNAPSHOT_ID, refresh_ms, None);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, HWND::default(), 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        let _ = KillTimer(msg_hwnd, TIMER_SNAPSHOT_ID);
    }

    // Tear down cleanly: stop hooks & tray first, then shut down GPU thread, then restore native animations.
    hide_overlay_on_ui_thread();
    UI_CTX.with(|cell| {
        *cell.borrow_mut() = None;
    });

    let _ = tx.send(AppCommand::Shutdown);
    let _ = gpu_thread.join();

    unsafe {
        if !shutdown_event.is_invalid() {
            let _ = CloseHandle(shutdown_event);
        }
        let _ = DestroyWindow(overlay_hwnd);
    }
}

#[cfg(test)]
mod tests {
    use super::{
        build_hold_items, handle_minimize_end_cmd, handle_pre_hold_frame, next_hide_overlay_gen,
        next_hold_wake_timeout, pick_pre_hold_frame, plan_dual_frame, prune_expired_holds,
        prune_expired_holds_with, render_dual_composite_frame_with,
        retain_holds_on_foreground_change, step_post_restore_display, DualCompositeTarget,
        DualFramePlan, DualSurfaceState, FrameCompositeOutcome, HoldKind, HoldState,
        PostRestorePhase, HOLD_FOREGROUND_GRACE, POST_RESTORE_DISPLAY_MAX_WAIT,
        POST_RESTORE_DISPLAY_REFRESHES, POST_RESTORE_MAX_WAIT, POST_RESTORE_POLL_SLICE,
        POST_RESTORE_SETTLE, PRE_HOLD_TIMEOUT, SNAPSHOT_CACHE_LIMIT,
    };
    use crate::animator::Animator;
    use crate::capture::cache::SnapshotCache;
    use crate::config::AppConfig;
    use crate::render::overlay::DwmTimingSnapshot;
    use crate::taskbar::{TaskbarLocator, TaskbarSnapshot};
    use crate::types::{
        CapturedFrame, EffectStyle, MonitorInfo, PointPx, RectPx, RenderItem, TransitionKind,
    };
    use crossbeam_channel::bounded;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Arc, RwLock};
    use std::time::{Duration, Instant};
    use windows::Win32::Foundation::HMODULE;
    use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL_11_0};
    use windows::Win32::Graphics::Direct3D11::{
        D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11ShaderResourceView,
        ID3D11Texture2D, D3D11_BIND_SHADER_RESOURCE, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
        D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    };
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
    use windows::Win32::Graphics::Dxgi::IDXGIAdapter;

    fn test_warp_device() -> ID3D11Device {
        unsafe {
            let mut device: Option<ID3D11Device> = None;
            let mut context: Option<ID3D11DeviceContext> = None;
            let levels = [D3D_FEATURE_LEVEL_11_0];
            D3D11CreateDevice(
                None::<&IDXGIAdapter>,
                D3D_DRIVER_TYPE_WARP,
                None::<&HMODULE>,
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .expect("create WARP D3D11 device");
            device.expect("device")
        }
    }

    fn dummy_frame(device: &ID3D11Device, hwnd: isize, rect: RectPx) -> CapturedFrame {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: 16,
            Height: 16,
            MipLevels: 1,
            ArraySize: 1,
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
        unsafe {
            let mut texture: Option<ID3D11Texture2D> = None;
            device
                .CreateTexture2D(&desc, None, Some(&mut texture))
                .expect("create dummy texture");
            let texture = texture.expect("dummy texture");
            let mut srv: Option<ID3D11ShaderResourceView> = None;
            device
                .CreateShaderResourceView(&texture, None, Some(&mut srv))
                .expect("create dummy srv");
            CapturedFrame {
                hwnd,
                rect,
                width: 16,
                height: 16,
                texture,
                srv: srv.expect("dummy srv"),
                captured_at: Instant::now(),
            }
        }
    }

    #[test]
    fn pre_hold_while_animating_holds_behind_active_animation_when_excluded_from_capture() {
        let device = test_warp_device();
        let mut cache = SnapshotCache::new(SNAPSHOT_CACHE_LIMIT);
        let mut animator = Animator::new();
        let mut active_holds: HashMap<isize, HoldState> = HashMap::new();
        let mut hold_seq = 0u64;
        let mut surface_state = DualSurfaceState::default();
        let rect = RectPx::new(100, 100, 900, 700);

        let hwnd_a = 0x1001isize;
        let hwnd_b = 0x2002isize;
        let hwnd_c = 0x3003isize;

        animator.start_or_reverse(
            TransitionKind::Minimize,
            EffectStyle::Genie,
            5_000,
            dummy_frame(&device, hwnd_a, rect),
            PointPx { x: 400, y: 1032 },
            48.0,
            0,
            None,
        );
        assert!(!animator.is_empty());

        // Without WDA_EXCLUDEFROMCAPTURE: skips capture/hold/present so overlay is never captured.
        let (ack_tx, ack_rx) = bounded(1);
        let mut rendered_this_iter = false;
        let mut capture_called = false;
        let mut present_called = false;
        let monitor_rect = RectPx::new(0, 0, 1920, 1080);
        handle_pre_hold_frame(
            hwnd_c,
            rect,
            monitor_rect,
            ack_tx,
            false,
            false,
            &mut cache,
            &mut animator,
            &mut active_holds,
            &mut hold_seq,
            &mut surface_state,
            &mut rendered_this_iter,
            |h, r| {
                capture_called = true;
                Some(dummy_frame(&device, h, r))
            },
            |_, _, _, _| {
                present_called = true;
                true
            },
        );
        ack_rx.try_recv().expect("ack sent");
        assert!(active_holds.is_empty());
        assert!(!capture_called);
        assert!(!present_called);
        assert!(!rendered_this_iter);
        assert_eq!(surface_state.hold_version, 0);
        assert!(cache.get(hwnd_c).is_none());

        // With WDA_EXCLUDEFROMCAPTURE active: captures/caches B, inserts B into active_holds,
        // bumps hold_version, presents immediately, and hold_items contains hold(B) excluding anim(A).
        let (ack_tx, ack_rx) = bounded(1);
        let mut rendered_this_iter = false;
        let mut present_called = false;
        handle_pre_hold_frame(
            hwnd_b,
            rect,
            monitor_rect,
            ack_tx,
            true,
            false,
            &mut cache,
            &mut animator,
            &mut active_holds,
            &mut hold_seq,
            &mut surface_state,
            &mut rendered_this_iter,
            |h, r| Some(dummy_frame(&device, h, r)),
            |_, _, _, _| {
                present_called = true;
                true
            },
        );
        ack_rx.try_recv().expect("ack sent");
        assert!(
            active_holds.contains_key(&hwnd_b),
            "must insert App 2 hold while App 1 animates when WDA_EXCLUDEFROMCAPTURE is active"
        );
        assert!(rendered_this_iter);
        assert!(present_called);
        assert_eq!(surface_state.hold_version, 1);
        assert!(cache.get(hwnd_b).is_some(), "should warm VRAM cache for B");

        let (anim_items, _) = animator.tick(Instant::now(), PointPx::default());
        let hold_items = build_hold_items(&active_holds, &anim_items, PointPx::default());
        assert_eq!(
            hold_items.iter().map(|i| i.hwnd).collect::<Vec<_>>(),
            vec![hwnd_b],
            "hold(App 2) renders in hold_visual while anim(App 1) renders in anim_visual"
        );
        assert_eq!(
            anim_items.iter().map(|i| i.hwnd).collect::<Vec<_>>(),
            vec![hwnd_a]
        );
    }

    #[test]
    fn pre_hold_while_idle_and_minimize_end_clears_all_stale_holds() {
        let device = test_warp_device();
        let mut cache = SnapshotCache::new(SNAPSHOT_CACHE_LIMIT);
        let mut animator = Animator::new();
        let mut active_holds: HashMap<isize, HoldState> = HashMap::new();
        let mut hold_seq = 0u64;
        let mut surface_state = DualSurfaceState::default();
        let mut pending_conceal = Vec::new();
        let rect = RectPx::new(100, 100, 900, 700);
        let monitor = MonitorInfo {
            rect: RectPx::new(0, 0, 1920, 1080),
            width: 1920,
            height: 1080,
            refresh_hz: 60,
        };
        let config = Arc::new(RwLock::new(AppConfig::default()));
        let taskbar = Arc::new(TaskbarLocator::with_snapshot_for_test(TaskbarSnapshot {
            rect: Some(RectPx::new(0, 1032, 1920, 1080)),
            visible: true,
            buttons: Vec::new(),
        }));

        let hwnd_a = 0x1111isize;
        let hwnd_b = 0x2222isize;
        let hwnd_stale = 0x3333isize;
        let hwnd_parallel = 0x4444isize;

        // Idle PreHoldFrame inserts hold with <= 65ms expiry and marks rendered_this_iter.
        let before = Instant::now();
        let (ack_tx, ack_rx) = bounded(1);
        let mut rendered_this_iter = false;
        handle_pre_hold_frame(
            hwnd_a,
            rect,
            monitor.rect,
            ack_tx,
            true,
            false,
            &mut cache,
            &mut animator,
            &mut active_holds,
            &mut hold_seq,
            &mut surface_state,
            &mut rendered_this_iter,
            |h, r| Some(dummy_frame(&device, h, r)),
            |_, _, _, _| true,
        );
        ack_rx.try_recv().expect("ack sent");
        assert!(rendered_this_iter);
        assert_eq!(active_holds.len(), 1);
        assert_eq!(surface_state.hold_version, 1);
        let hold_a = active_holds.get(&hwnd_a).expect("hold A present");
        assert!(
            hold_a.expires_at.saturating_duration_since(before)
                <= PRE_HOLD_TIMEOUT + std::time::Duration::from_millis(50)
        );

        // Age hold_a past HOLD_FOREGROUND_GRACE and add another stale hold; also add a fresh
        // concurrent hold (< 35ms) and cache a frame for B. MinimizeEnd(B) must clear all
        // stale holds while keeping the concurrent fresh hold safe.
        let past = Instant::now() - HOLD_FOREGROUND_GRACE - std::time::Duration::from_millis(5);
        active_holds.get_mut(&hwnd_a).unwrap().created_at = past;
        active_holds.insert(
            hwnd_stale,
            HoldState {
                hwnd: hwnd_stale,
                frame: dummy_frame(&device, hwnd_stale, rect),
                created_at: past,
                expires_at: Instant::now() + PRE_HOLD_TIMEOUT,
                seq: 99,
                kind: HoldKind::PreHold,
            },
        );
        active_holds.insert(
            hwnd_parallel,
            HoldState {
                hwnd: hwnd_parallel,
                frame: dummy_frame(&device, hwnd_parallel, rect),
                created_at: Instant::now(),
                expires_at: Instant::now() + PRE_HOLD_TIMEOUT,
                seq: 100,
                kind: HoldKind::PreHold,
            },
        );
        cache.insert(dummy_frame(&device, hwnd_b, rect));
        cache.pin(hwnd_b);

        handle_minimize_end_cmd(
            hwnd_b,
            rect,
            PointPx { x: 600, y: 1050 },
            "notepad.exe",
            "Notepad",
            true,
            monitor,
            &config,
            &taskbar,
            &mut cache,
            &mut animator,
            &mut pending_conceal,
            &mut active_holds,
            &mut surface_state,
            &mut None,
            &mut false,
        );

        assert!(!active_holds.contains_key(&hwnd_a));
        assert!(!active_holds.contains_key(&hwnd_stale));
        assert!(
            active_holds.contains_key(&hwnd_parallel),
            "fresh concurrent hold (< 35ms) must survive MinimizeEnd of another window"
        );
        assert_eq!(
            surface_state.hold_version, 2,
            "removing stale holds on MinimizeEnd must bump hold_version"
        );
        assert!(animator.is_animating(hwnd_b));
    }

    #[test]
    fn hide_overlay_generation_state_machine() {
        // 1. Normal hide: overlay_gen matches last_shown_gen -> posts hide and advances.
        let overlay_gen = AtomicU64::new(5);
        let mut last_hide_posted_gen = 4;
        assert_eq!(
            next_hide_overlay_gen(&overlay_gen, 5, &mut last_hide_posted_gen),
            Some(5)
        );
        assert_eq!(last_hide_posted_gen, 5);
        assert_eq!(
            next_hide_overlay_gen(&overlay_gen, 5, &mut last_hide_posted_gen),
            None
        );

        // 2. Superseded by tray pause (hide_overlay_on_ui_thread bumped overlay_gen to 6):
        //    must NOT post stale hide, AND must advance last_hide_posted_gen to 5 so
        //    `last_shown_gen > last_hide_posted_gen` becomes false (no 20ms polling spin).
        let overlay_gen = AtomicU64::new(6);
        let mut last_hide_posted_gen = 4;
        assert_eq!(
            next_hide_overlay_gen(&overlay_gen, 5, &mut last_hide_posted_gen),
            None
        );
        assert_eq!(last_hide_posted_gen, 5);
        assert!(5 <= last_hide_posted_gen);

        // 3. Superseded by a new show_overlay_for_animation (overlay_gen == 6 in flight):
        //    skips stale hide for gen 5, advances to 5, then once OverlayShown(6) arrives
        //    and settles, gen 6 hides normally.
        let overlay_gen = AtomicU64::new(6);
        let mut last_hide_posted_gen = 4;
        assert_eq!(
            next_hide_overlay_gen(&overlay_gen, 5, &mut last_hide_posted_gen),
            None
        );
        assert_eq!(last_hide_posted_gen, 5);
        assert_eq!(
            next_hide_overlay_gen(&overlay_gen, 6, &mut last_hide_posted_gen),
            Some(6)
        );
        assert_eq!(last_hide_posted_gen, 6);
        assert_eq!(overlay_gen.load(Ordering::SeqCst), 6);
    }

    #[test]
    fn build_hold_items_excludes_animating_hwnds_and_preserves_seq_order() {
        let device = test_warp_device();
        let rect = RectPx::new(100, 100, 900, 700);
        let mut animator = Animator::new();
        let hwnd_receding = 0x1001isize;
        let hwnd_hold_late = 0x2002isize;
        let hwnd_hold_early = 0x3003isize;

        animator.start_or_reverse(
            TransitionKind::Minimize,
            EffectStyle::Genie,
            5_000,
            dummy_frame(&device, hwnd_receding, rect),
            PointPx { x: 400, y: 1032 },
            48.0,
            0,
            None,
        );

        let mut active_holds = HashMap::new();
        active_holds.insert(
            hwnd_hold_late,
            HoldState {
                hwnd: hwnd_hold_late,
                frame: dummy_frame(&device, hwnd_hold_late, rect),
                created_at: Instant::now(),
                expires_at: Instant::now() + PRE_HOLD_TIMEOUT,
                seq: 10,
                kind: HoldKind::PreHold,
            },
        );
        active_holds.insert(
            hwnd_hold_early,
            HoldState {
                hwnd: hwnd_hold_early,
                frame: dummy_frame(&device, hwnd_hold_early, rect),
                created_at: Instant::now(),
                expires_at: Instant::now() + PRE_HOLD_TIMEOUT,
                seq: 3,
                kind: HoldKind::PreHold,
            },
        );
        // A hold for an already-animating window must be excluded in favor of the animation.
        active_holds.insert(
            hwnd_receding,
            HoldState {
                hwnd: hwnd_receding,
                frame: dummy_frame(&device, hwnd_receding, rect),
                created_at: Instant::now(),
                expires_at: Instant::now() + PRE_HOLD_TIMEOUT,
                seq: 1,
                kind: HoldKind::PreHold,
            },
        );

        let (anim_items, _) = animator.tick(Instant::now(), PointPx::default());
        let holds = build_hold_items(&active_holds, &anim_items, PointPx::default());
        assert_eq!(
            holds.iter().map(|i| i.hwnd).collect::<Vec<_>>(),
            vec![hwnd_hold_early, hwnd_hold_late],
            "build_hold_items must exclude animating HWNDs and sort remaining holds by ascending seq"
        );
    }

    #[test]
    fn dual_surface_state_transitions_for_pre_hold_minimize_and_idle() {
        let device = test_warp_device();
        let rect = RectPx::new(100, 100, 900, 700);
        let hwnd_a = 0x1001isize;
        let hwnd_b = 0x2002isize;

        let mut surface_state = DualSurfaceState::default();
        let mut active_holds: HashMap<isize, HoldState> = HashMap::new();
        let mut animator = Animator::new();

        // 1. PreHold(A) bumps hold_version -> plan updates hold only, sets hold_surface_dirty.
        active_holds.insert(
            hwnd_a,
            HoldState {
                hwnd: hwnd_a,
                frame: dummy_frame(&device, hwnd_a, rect),
                created_at: Instant::now(),
                expires_at: Instant::now() + PRE_HOLD_TIMEOUT,
                seq: 1,
                kind: HoldKind::PreHold,
            },
        );
        surface_state.bump_hold_version();

        let (anim_items, _) = animator.tick(Instant::now(), PointPx::default());
        let hold_items = build_hold_items(&active_holds, &anim_items, PointPx::default());
        let plan = plan_dual_frame(&surface_state, &active_holds, hold_items.is_empty(), &anim_items);
        assert_eq!(
            plan,
            DualFramePlan {
                update_hold: true,
                clear_hold: false,
                present_anim: false,
                clear_anim: false,
                commit: true,
            }
        );
        surface_state.hold_surface_dirty = true;
        surface_state.presented_hold_version = surface_state.hold_version;

        // 2. MinimizeStart(A) removes A from active_holds, bumps hold_version, and starts anim(A).
        //    Plan atomically clears hold_visual AND presents anim_visual in one Commit().
        let frame_a = active_holds.remove(&hwnd_a).unwrap().frame;
        surface_state.bump_hold_version();
        animator.start_or_reverse(
            TransitionKind::Minimize,
            EffectStyle::Genie,
            5_000,
            frame_a,
            PointPx { x: 400, y: 1032 },
            48.0,
            0,
            None,
        );
        let (anim_items, _) = animator.tick(Instant::now(), PointPx::default());
        let hold_items = build_hold_items(&active_holds, &anim_items, PointPx::default());
        let plan = plan_dual_frame(&surface_state, &active_holds, hold_items.is_empty(), &anim_items);
        assert_eq!(
            plan,
            DualFramePlan {
                update_hold: true,
                clear_hold: true,
                present_anim: true,
                clear_anim: false,
                commit: true,
            }
        );
        surface_state.hold_surface_dirty = false;
        surface_state.anim_surface_dirty = true;
        surface_state.presented_hold_version = surface_state.hold_version;

        // 3. Subsequent animation frame while holds unchanged: updates anim_visual ONLY!
        let (anim_items, _) = animator.tick(Instant::now(), PointPx::default());
        let plan = plan_dual_frame(&surface_state, &active_holds, true, &anim_items);
        assert_eq!(
            plan,
            DualFramePlan {
                update_hold: false,
                clear_hold: false,
                present_anim: true,
                clear_anim: false,
                commit: true,
            }
        );

        // 4. Parallel PreHold(B) while A animates: updates hold_visual AND steps anim_visual atomically.
        active_holds.insert(
            hwnd_b,
            HoldState {
                hwnd: hwnd_b,
                frame: dummy_frame(&device, hwnd_b, rect),
                created_at: Instant::now(),
                expires_at: Instant::now() + PRE_HOLD_TIMEOUT,
                seq: 2,
                kind: HoldKind::PreHold,
            },
        );
        surface_state.bump_hold_version();
        let (anim_items, _) = animator.tick(Instant::now(), PointPx::default());
        let hold_items = build_hold_items(&active_holds, &anim_items, PointPx::default());
        let plan = plan_dual_frame(&surface_state, &active_holds, hold_items.is_empty(), &anim_items);
        assert_eq!(
            plan,
            DualFramePlan {
                update_hold: true,
                clear_hold: false,
                present_anim: true,
                clear_anim: false,
                commit: true,
            }
        );
        surface_state.hold_surface_dirty = true;
        surface_state.presented_hold_version = surface_state.hold_version;

        // 5. Idle clear resets both dirty flags and aligns presented_hold_version with hold_version.
        active_holds.clear();
        surface_state.bump_hold_version();
        assert!(surface_state.any_dirty());
        assert!(surface_state.hold_needs_update());
        surface_state.mark_all_clean();
        assert!(!surface_state.hold_surface_dirty);
        assert!(!surface_state.anim_surface_dirty);
        assert!(!surface_state.hold_needs_update());
        assert_eq!(surface_state.presented_hold_version, surface_state.hold_version);
    }

    #[test]
    fn retain_holds_on_foreground_change_respects_grace_window_and_iconic_state() {
        let device = test_warp_device();
        let rect = RectPx::new(100, 100, 900, 700);
        let now = Instant::now();

        let hwnd_new_fg = 0x1001isize;
        let hwnd_grace_non_iconic = 0x2002isize;
        let hwnd_old_non_iconic = 0x3003isize;
        let hwnd_old_iconic = 0x4004isize;

        let mut active_holds = HashMap::new();
        for (seq, hwnd, created_at) in [
            (1, hwnd_new_fg, now),
            (
                2,
                hwnd_grace_non_iconic,
                now - std::time::Duration::from_millis(10),
            ),
            (3, hwnd_old_non_iconic, now - HOLD_FOREGROUND_GRACE),
            (
                4,
                hwnd_old_iconic,
                now - std::time::Duration::from_millis(40),
            ),
        ] {
            active_holds.insert(
                hwnd,
                HoldState {
                    hwnd,
                    frame: dummy_frame(&device, hwnd, rect),
                    created_at,
                    expires_at: now + PRE_HOLD_TIMEOUT,
                    seq,
                    kind: HoldKind::PreHold,
                },
            );
        }

        retain_holds_on_foreground_change(&mut active_holds, hwnd_new_fg, now, |h| {
            h == hwnd_old_iconic || h == hwnd_new_fg
        });

        assert!(
            !active_holds.contains_key(&hwnd_new_fg),
            "new_foreground must ALWAYS be removed even if < 35ms old or iconic"
        );
        assert!(
            active_holds.contains_key(&hwnd_grace_non_iconic),
            "hold < 35ms old must be preserved even when is_iconic == false"
        );
        assert!(
            !active_holds.contains_key(&hwnd_old_non_iconic),
            "hold >= 35ms old and non-iconic must be removed"
        );
        assert!(
            active_holds.contains_key(&hwnd_old_iconic),
            "hold >= 35ms old and iconic must be preserved"
        );
        assert_eq!(active_holds.len(), 2);
    }

    #[test]
    fn pick_pre_hold_frame_prefers_warm_matching_cache_and_skips_stale_or_resized() {
        let device = test_warp_device();
        let rect = RectPx::new(100, 100, 900, 700);
        let now = Instant::now();
        let hwnd = 0x5005isize;

        // 1. Fresh cache (<= 250ms) and size diff <= 4px -> uses cache without invoking capture_fn.
        let mut cache = SnapshotCache::new(SNAPSHOT_CACHE_LIMIT);
        let mut warm = dummy_frame(&device, hwnd, RectPx::new(100, 100, 902, 698));
        warm.captured_at = now - std::time::Duration::from_millis(120);
        cache.insert(warm);

        let mut capture_called = false;
        let (picked, used_cache) =
            pick_pre_hold_frame(hwnd, rect, rect, now, true, true, &cache, |_, _| {
                capture_called = true;
                Some(dummy_frame(&device, hwnd, rect))
            });
        assert!(picked.is_some());
        assert!(used_cache);
        assert!(
            !capture_called,
            "fresh matching warm cache must avoid capture_fn latency"
        );

        // 2. Stale cache (> 250ms) -> falls back to fresh capture_fn.
        let mut cache_stale = SnapshotCache::new(SNAPSHOT_CACHE_LIMIT);
        let mut stale = dummy_frame(&device, hwnd, rect);
        stale.captured_at = now - std::time::Duration::from_millis(260);
        cache_stale.insert(stale);

        let mut capture_called = false;
        let (picked, used_cache) =
            pick_pre_hold_frame(hwnd, rect, rect, now, true, true, &cache_stale, |_, _| {
                capture_called = true;
                Some(dummy_frame(&device, hwnd, rect))
            });
        assert!(picked.is_some());
        assert!(!used_cache);
        assert!(capture_called, "stale > 250ms cache must trigger fresh capture");

        // 3. Resized cache (> 4px size mismatch) -> falls back to fresh capture_fn.
        let mut cache_resized = SnapshotCache::new(SNAPSHOT_CACHE_LIMIT);
        let mut resized = dummy_frame(&device, hwnd, RectPx::new(100, 100, 910, 700));
        resized.captured_at = now - std::time::Duration::from_millis(20);
        cache_resized.insert(resized);

        let mut capture_called = false;
        let (picked, used_cache) =
            pick_pre_hold_frame(hwnd, rect, rect, now, true, true, &cache_resized, |_, _| {
                capture_called = true;
                Some(dummy_frame(&device, hwnd, rect))
            });
        assert!(picked.is_some());
        assert!(!used_cache);
        assert!(
            capture_called,
            "resized (> 4px diff) cache must trigger fresh capture"
        );

        // 4. Moved without resizing (> 4px left/top shift, identical 800x600 size) ->
        //    must reject stale-position cache and trigger fresh capture_fn.
        let mut cache_moved = SnapshotCache::new(SNAPSHOT_CACHE_LIMIT);
        let mut moved = dummy_frame(&device, hwnd, RectPx::new(220, 100, 1020, 700));
        moved.captured_at = now - std::time::Duration::from_millis(20);
        cache_moved.insert(moved);

        let mut capture_called = false;
        let (picked, used_cache) =
            pick_pre_hold_frame(hwnd, rect, rect, now, true, true, &cache_moved, |_, _| {
                capture_called = true;
                Some(dummy_frame(&device, hwnd, rect))
            });
        assert!(picked.is_some());
        assert!(!used_cache);
        assert!(
            capture_called,
            "moved (> 4px left/top shift) cache with identical size must trigger fresh capture"
        );

        // 5. Small position + size jitter (<= 4px in left, top, width, height) -> accepts cache.
        let mut cache_jitter = SnapshotCache::new(SNAPSHOT_CACHE_LIMIT);
        let mut jitter = dummy_frame(&device, hwnd, RectPx::new(103, 97, 904, 699));
        jitter.captured_at = now - std::time::Duration::from_millis(20);
        cache_jitter.insert(jitter);

        let mut capture_called = false;
        let (picked, used_cache) =
            pick_pre_hold_frame(hwnd, rect, rect, now, true, true, &cache_jitter, |_, _| {
                capture_called = true;
                Some(dummy_frame(&device, hwnd, rect))
            });
        assert!(picked.is_some());
        assert!(used_cache);
        assert!(
            !capture_called,
            "<= 4px position and size delta must accept warm cache"
        );
    }

    #[test]
    fn test_parallel_hold_uses_cache_only_while_animating_without_capture_exclusion() {
        let device = test_warp_device();
        let mut cache = SnapshotCache::new(SNAPSHOT_CACHE_LIMIT);
        let mut animator = Animator::new();
        let mut active_holds: HashMap<isize, HoldState> = HashMap::new();
        let mut hold_seq = 0u64;
        let mut surface_state = DualSurfaceState::default();
        let rect = RectPx::new(100, 100, 900, 700);
        let monitor_rect = RectPx::new(0, 0, 1920, 1080);

        let hwnd_a = 0x1001isize;
        let hwnd_b = 0x2002isize;

        animator.start_or_reverse(
            TransitionKind::Minimize,
            EffectStyle::Genie,
            5_000,
            dummy_frame(&device, hwnd_a, rect),
            PointPx { x: 400, y: 1032 },
            48.0,
            0,
            None,
        );

        // Seed stale cache (> 250ms) for B to verify test_parallel_hold still uses cache
        // without invoking live capture_fn when exclude_from_capture_active == false.
        let mut cached_b = dummy_frame(&device, hwnd_b, rect);
        cached_b.captured_at = Instant::now() - std::time::Duration::from_millis(500);
        cache.insert(cached_b);

        let (ack_tx, ack_rx) = bounded(1);
        let mut rendered_this_iter = false;
        let mut capture_called = false;
        let mut present_called = false;
        let (held, used_cache, _) = handle_pre_hold_frame(
            hwnd_b,
            rect,
            monitor_rect,
            ack_tx,
            false,
            true,
            &mut cache,
            &mut animator,
            &mut active_holds,
            &mut hold_seq,
            &mut surface_state,
            &mut rendered_this_iter,
            |h, r| {
                capture_called = true;
                Some(dummy_frame(&device, h, r))
            },
            |_, _, _, _| {
                present_called = true;
                true
            },
        );
        ack_rx.try_recv().expect("ack sent");
        assert!(held);
        assert!(used_cache);
        assert!(!capture_called, "must never call live capture when overlay is capturable");
        assert!(present_called);
        assert!(active_holds.contains_key(&hwnd_b));
    }

    #[test]
    fn dual_surface_state_clears_anim_while_hold_active_and_updates_remaining_hold() {
        let device = test_warp_device();
        let rect = RectPx::new(100, 100, 900, 700);
        let hwnd_anim = 0x1001isize;
        let hwnd_hold_1 = 0x2002isize;
        let hwnd_hold_2 = 0x3003isize;

        let mut animator = Animator::new();
        animator.start_or_reverse(
            TransitionKind::Restore,
            EffectStyle::SpringScale,
            5_000,
            dummy_frame(&device, hwnd_anim, rect),
            PointPx { x: 400, y: 1032 },
            48.0,
            0,
            None,
        );

        let mut active_holds = HashMap::new();
        for (seq, hwnd) in [(1, hwnd_hold_1), (2, hwnd_hold_2)] {
            active_holds.insert(
                hwnd,
                HoldState {
                    hwnd,
                    frame: dummy_frame(&device, hwnd, rect),
                    created_at: Instant::now(),
                    expires_at: Instant::now() + PRE_HOLD_TIMEOUT,
                    seq,
                    kind: HoldKind::PreHold,
                },
            );
        }

        // Both surfaces dirty and holds already presented at current version.
        let mut surface_state = DualSurfaceState {
            hold_version: 2,
            presented_hold_version: 2,
            hold_surface_dirty: true,
            anim_surface_dirty: true,
            ..DualSurfaceState::default()
        };
        assert!(!surface_state.hold_needs_update());

        // Animation is cancelled (or completes) while holds remain non-empty.
        animator.cancel(hwnd_anim);
        let (anim_items, _) = animator.tick(Instant::now(), PointPx::default());
        assert!(anim_items.is_empty());
        let hold_items = build_hold_items(&active_holds, &anim_items, PointPx::default());
        assert_eq!(hold_items.len(), 2);

        let plan = plan_dual_frame(
            &surface_state,
            &active_holds,
            hold_items.is_empty(),
            &anim_items,
        );
        assert_eq!(
            plan,
            DualFramePlan {
                update_hold: false,
                clear_hold: false,
                present_anim: false,
                clear_anim: true,
                commit: true,
            }
        );

        // After clearing anim_visual, remove one of the two holds while anim_items stays empty.
        surface_state.anim_surface_dirty = false;
        assert!(active_holds.remove(&hwnd_hold_1).is_some());
        surface_state.bump_hold_version();
        assert!(surface_state.hold_needs_update());

        let hold_items = build_hold_items(&active_holds, &anim_items, PointPx::default());
        assert_eq!(
            hold_items.iter().map(|i| i.hwnd).collect::<Vec<_>>(),
            vec![hwnd_hold_2]
        );
        let plan = plan_dual_frame(
            &surface_state,
            &active_holds,
            hold_items.is_empty(),
            &anim_items,
        );
        assert_eq!(
            plan,
            DualFramePlan {
                update_hold: true,
                clear_hold: false,
                present_anim: false,
                clear_anim: false,
                commit: true,
            }
        );
    }

    #[test]
    fn minimize_end_cancellation_signals_rerender_when_animating_or_holds_changed() {
        let device = test_warp_device();
        let rect = RectPx::new(100, 100, 900, 700);
        let monitor = MonitorInfo {
            rect: RectPx::new(0, 0, 1920, 1080),
            width: 1920,
            height: 1080,
            refresh_hz: 60,
        };
        let taskbar = Arc::new(TaskbarLocator::with_snapshot_for_test(TaskbarSnapshot {
            rect: Some(RectPx::new(0, 1032, 1920, 1080)),
            visible: true,
            buttons: Vec::new(),
        }));
        let hwnd_a = 0x1001isize;

        // 1. Not concealed while animating -> cancels animation and returns true to trigger clear.
        let config_enabled = Arc::new(RwLock::new(AppConfig::default()));
        let mut cache = SnapshotCache::new(SNAPSHOT_CACHE_LIMIT);
        let mut animator = Animator::new();
        let mut pending_conceal = Vec::new();
        let mut active_holds = HashMap::new();
        let mut surface_state = DualSurfaceState::default();
        animator.start_or_reverse(
            TransitionKind::Minimize,
            EffectStyle::Genie,
            5_000,
            dummy_frame(&device, hwnd_a, rect),
            PointPx { x: 400, y: 1032 },
            48.0,
            0,
            None,
        );
        let needs_rerender = handle_minimize_end_cmd(
            hwnd_a,
            rect,
            PointPx { x: 400, y: 1032 },
            "notepad.exe",
            "Notepad",
            false,
            monitor,
            &config_enabled,
            &taskbar,
            &mut cache,
            &mut animator,
            &mut pending_conceal,
            &mut active_holds,
            &mut surface_state,
            &mut None,
            &mut false,
        );
        assert!(needs_rerender);
        assert!(animator.is_empty());

        // 2. Restore disabled while animating -> cancels animation and returns true to trigger clear.
        let mut cfg = AppConfig::default();
        cfg.restore.enabled = false;
        let config_disabled = Arc::new(RwLock::new(cfg));
        animator.start_or_reverse(
            TransitionKind::Minimize,
            EffectStyle::Genie,
            5_000,
            dummy_frame(&device, hwnd_a, rect),
            PointPx { x: 400, y: 1032 },
            48.0,
            0,
            None,
        );
        let needs_rerender = handle_minimize_end_cmd(
            hwnd_a,
            rect,
            PointPx { x: 400, y: 1032 },
            "notepad.exe",
            "Notepad",
            true,
            monitor,
            &config_disabled,
            &taskbar,
            &mut cache,
            &mut animator,
            &mut pending_conceal,
            &mut active_holds,
            &mut surface_state,
            &mut None,
            &mut false,
        );
        assert!(needs_rerender);
        assert!(animator.is_empty());
    }

    #[test]
    fn prune_expired_holds_waits_for_reveal_then_settles_and_respects_max_wait() {
        let device = test_warp_device();
        let rect = RectPx::new(100, 100, 900, 700);
        let t0 = Instant::now();
        let hwnd_revealed = 0x1001isize;
        let hwnd_hung = 0x2002isize;

        let reveal_done_ok = Arc::new(AtomicBool::new(false));
        let reveal_done_hung = Arc::new(AtomicBool::new(false));

        let mut active_holds = HashMap::new();
        active_holds.insert(
            hwnd_revealed,
            HoldState {
                hwnd: hwnd_revealed,
                frame: dummy_frame(&device, hwnd_revealed, rect),
                created_at: t0,
                expires_at: t0 + POST_RESTORE_MAX_WAIT,
                seq: 1,
                kind: HoldKind::PostRestore(PostRestorePhase::Revealing {
                    reveal_done: Arc::clone(&reveal_done_ok),
                    revealed_at: None,
                }),
            },
        );
        active_holds.insert(
            hwnd_hung,
            HoldState {
                hwnd: hwnd_hung,
                frame: dummy_frame(&device, hwnd_hung, rect),
                created_at: t0,
                expires_at: t0 + POST_RESTORE_MAX_WAIT,
                seq: 2,
                kind: HoldKind::PostRestore(PostRestorePhase::Revealing {
                    reveal_done: Arc::clone(&reveal_done_hung),
                    revealed_at: None,
                }),
            },
        );

        // Before reveal completes, both holds stay alive well past POST_RESTORE_SETTLE.
        let t_before_reveal = t0 + POST_RESTORE_SETTLE + Duration::from_millis(10);
        assert!(!prune_expired_holds(&mut active_holds, t_before_reveal));
        assert_eq!(active_holds.len(), 2);

        // Once reveal_done flips true for hwnd_revealed, POST_RESTORE_SETTLE countdown starts.
        reveal_done_ok.store(true, Ordering::Release);
        let t_reveal = t_before_reveal + Duration::from_millis(5);
        assert!(!prune_expired_holds(&mut active_holds, t_reveal));
        let hold = active_holds.get(&hwnd_revealed).expect("still settling");
        assert_eq!(hold.expires_at, t_reveal + POST_RESTORE_SETTLE);
        match &hold.kind {
            HoldKind::PostRestore(PostRestorePhase::Revealing { revealed_at, .. }) => {
                assert_eq!(*revealed_at, Some(t_reveal))
            }
            _ => panic!("expected PostRestore Revealing"),
        }

        // Still alive 1ms before POST_RESTORE_SETTLE elapses.
        assert!(!prune_expired_holds(
            &mut active_holds,
            t_reveal + POST_RESTORE_SETTLE - Duration::from_millis(1),
        ));
        assert!(active_holds.contains_key(&hwnd_revealed));

        // Expires cleanly at t_reveal + POST_RESTORE_SETTLE, while hung hold stays until max wait.
        assert!(prune_expired_holds(
            &mut active_holds,
            t_reveal + POST_RESTORE_SETTLE,
        ));
        assert!(!active_holds.contains_key(&hwnd_revealed));
        assert!(active_holds.contains_key(&hwnd_hung));

        // Hung hold (reveal_done never flips) stays alive at max_wait - 1ms and expires at max_wait.
        assert!(!prune_expired_holds(
            &mut active_holds,
            t0 + POST_RESTORE_MAX_WAIT - Duration::from_millis(1),
        ));
        assert!(active_holds.contains_key(&hwnd_hung));
        assert!(prune_expired_holds(
            &mut active_holds,
            t0 + POST_RESTORE_MAX_WAIT,
        ));
        assert!(active_holds.is_empty());
    }

    #[test]
    fn next_hold_wake_timeout_polls_until_revealed_then_waits_settle_duration() {
        let device = test_warp_device();
        let rect = RectPx::new(100, 100, 900, 700);
        let t0 = Instant::now();
        let hwnd = 0x5005isize;
        let reveal_done = Arc::new(AtomicBool::new(false));

        let mut active_holds = HashMap::new();
        assert_eq!(next_hold_wake_timeout(&active_holds, t0), None);

        active_holds.insert(
            hwnd,
            HoldState {
                hwnd,
                frame: dummy_frame(&device, hwnd, rect),
                created_at: t0,
                expires_at: t0 + POST_RESTORE_MAX_WAIT,
                seq: 1,
                kind: HoldKind::PostRestore(PostRestorePhase::Revealing {
                    reveal_done: Arc::clone(&reveal_done),
                    revealed_at: None,
                }),
            },
        );

        // While revealed_at == None, wake slice is capped at POST_RESTORE_POLL_SLICE.
        assert_eq!(
            next_hold_wake_timeout(&active_holds, t0),
            Some(POST_RESTORE_POLL_SLICE)
        );
        let near_cap = t0 + POST_RESTORE_MAX_WAIT - Duration::from_millis(3);
        assert_eq!(
            next_hold_wake_timeout(&active_holds, near_cap),
            Some(Duration::from_millis(3))
        );

        // Once revealed_at == Some(_), returns exact remaining settle duration.
        reveal_done.store(true, Ordering::Release);
        let t_reveal = t0 + Duration::from_millis(12);
        assert!(!prune_expired_holds(&mut active_holds, t_reveal));
        assert_eq!(
            next_hold_wake_timeout(&active_holds, t_reveal),
            Some(POST_RESTORE_SETTLE)
        );
        assert_eq!(
            next_hold_wake_timeout(&active_holds, t_reveal + Duration::from_millis(25)),
            Some(POST_RESTORE_SETTLE - Duration::from_millis(25))
        );
    }

    #[test]
    fn retain_holds_on_foreground_change_preserves_post_restore_even_for_target_hwnd() {
        let device = test_warp_device();
        let rect = RectPx::new(100, 100, 900, 700);
        let now = Instant::now();

        let hwnd_restored_fg = 0x1001isize;
        let hwnd_stale_prehold = 0x2002isize;
        let hwnd_fresh_prehold = 0x3003isize;

        let mut active_holds = HashMap::new();
        active_holds.insert(
            hwnd_restored_fg,
            HoldState {
                hwnd: hwnd_restored_fg,
                frame: dummy_frame(&device, hwnd_restored_fg, rect),
                created_at: now - HOLD_FOREGROUND_GRACE - Duration::from_millis(50),
                expires_at: now + POST_RESTORE_SETTLE,
                seq: 1,
                kind: HoldKind::PostRestore(PostRestorePhase::Revealing {
                    reveal_done: Arc::new(AtomicBool::new(true)),
                    revealed_at: Some(now),
                }),
            },
        );
        active_holds.insert(
            hwnd_stale_prehold,
            HoldState {
                hwnd: hwnd_stale_prehold,
                frame: dummy_frame(&device, hwnd_stale_prehold, rect),
                created_at: now - HOLD_FOREGROUND_GRACE,
                expires_at: now + PRE_HOLD_TIMEOUT,
                seq: 2,
                kind: HoldKind::PreHold,
            },
        );
        active_holds.insert(
            hwnd_fresh_prehold,
            HoldState {
                hwnd: hwnd_fresh_prehold,
                frame: dummy_frame(&device, hwnd_fresh_prehold, rect),
                created_at: now - Duration::from_millis(10),
                expires_at: now + PRE_HOLD_TIMEOUT,
                seq: 3,
                kind: HoldKind::PreHold,
            },
        );

        retain_holds_on_foreground_change(&mut active_holds, hwnd_restored_fg, now, |_| false);

        assert!(
            active_holds.contains_key(&hwnd_restored_fg),
            "PostRestore hold must survive CancelHold even when target_hwnd == hold.hwnd and past grace"
        );
        assert!(
            !active_holds.contains_key(&hwnd_stale_prehold),
            "stale non-iconic PreHold must still be pruned"
        );
        assert!(
            active_holds.contains_key(&hwnd_fresh_prehold),
            "fresh PreHold (< 35ms) must still be preserved"
        );
    }

    #[test]
    fn compute_items_dirty_rect_shrinks_tightly_across_genie_progress() {
        let device = test_warp_device();
        let src = RectPx::new(0, 0, 2560, 1536);
        let start_item = crate::RenderItem {
            hwnd: 0x4001,
            kind: TransitionKind::Minimize,
            style: EffectStyle::Genie,
            progress: 0.0,
            eased: 0.0,
            alpha: 1.0,
            src_rect: src,
            target_anchor: PointPx { x: 1280, y: 1560 },
            target_slot_width: 48.0,
            srv: dummy_frame(&device, 0x4001, src).srv,
        };
        let late_item = crate::RenderItem {
            progress: 0.85,
            eased: 0.85,
            ..start_item.clone()
        };

        let r0 = crate::compute_items_dirty_rect(&[start_item], 2560, 1536).expect("start bounds");
        let r_late =
            crate::compute_items_dirty_rect(&[late_item], 2560, 1536).expect("late bounds");

        assert!(
            r_late.width() < r0.width() / 4 && r_late.height() < r0.height() / 4,
            "expected late Genie dirty rect to shrink sharply: r0={r0:?} r_late={r_late:?}"
        );
    }

    #[test]
    fn window_closed_promotes_pre_hold_frame_without_cache_gap() {
        let device = test_warp_device();
        let rect = RectPx::new(200, 140, 840, 620);
        let hwnd = 0x5002isize;
        let held = dummy_frame(&device, hwnd, rect);
        let mut active_holds = HashMap::new();
        active_holds.insert(
            hwnd,
            HoldState {
                hwnd,
                frame: held,
                created_at: Instant::now(),
                expires_at: Instant::now() + PRE_HOLD_TIMEOUT,
                seq: 1,
                kind: HoldKind::PreHold,
            },
        );
        let mut cache = SnapshotCache::new(4);

        let promoted = active_holds
            .remove(&hwnd)
            .map(|h| h.frame)
            .or_else(|| cache.take(hwnd));
        assert!(
            promoted.is_some(),
            "WindowClosed must promote PreHold frame even when cache has no entry"
        );
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum CompositeOp {
        RenderHold(Vec<isize>),
        RenderAnim(Vec<(isize, u32)>),
        ClearAnim,
        WaitGpuReady,
        PresentHold,
        PresentAnim,
        SetHoldActive(bool),
        Commit,
        WaitCommitCompletion,
    }

    struct RecordingCompositeTarget {
        width: u32,
        height: u32,
        hold_attached: bool,
        ops: Vec<CompositeOp>,
        timing: DwmTimingSnapshot,
        advance_refresh_on_commit_wait: bool,
    }

    impl RecordingCompositeTarget {
        fn new(width: u32, height: u32) -> Self {
            Self {
                width,
                height,
                hold_attached: false,
                ops: Vec::new(),
                timing: DwmTimingSnapshot {
                    refresh_count: 100,
                    frame_submitted: 100,
                    frame_displayed: 98,
                },
                advance_refresh_on_commit_wait: true,
            }
        }

        fn take_ops(&mut self) -> Vec<CompositeOp> {
            std::mem::take(&mut self.ops)
        }
    }

    impl DualCompositeTarget for RecordingCompositeTarget {
        fn origin(&self) -> PointPx {
            PointPx::default()
        }

        fn width(&self) -> u32 {
            self.width
        }

        fn height(&self) -> u32 {
            self.height
        }

        fn render_hold(&mut self, items: &[RenderItem], _clear_dirty: Option<RectPx>) {
            self.ops
                .push(CompositeOp::RenderHold(items.iter().map(|i| i.hwnd).collect()));
        }

        fn render_anim(&mut self, items: &[RenderItem], _clear_dirty: Option<RectPx>) {
            self.ops.push(CompositeOp::RenderAnim(
                items
                    .iter()
                    .map(|i| (i.hwnd, (i.progress * 1000.0).round() as u32))
                    .collect(),
            ));
        }

        fn clear_anim_dirty(&mut self, _clear_dirty: Option<RectPx>) {
            self.ops.push(CompositeOp::ClearAnim);
        }

        fn wait_for_gpu_ready(&mut self) {
            self.ops.push(CompositeOp::WaitGpuReady);
        }

        fn present_hold_dirty(&mut self, _dirty: Option<RectPx>) {
            self.ops.push(CompositeOp::PresentHold);
        }

        fn present_anim_dirty(&mut self, _dirty: Option<RectPx>) {
            self.ops.push(CompositeOp::PresentAnim);
        }

        fn set_hold_visual_active(&mut self, active: bool) -> bool {
            self.ops.push(CompositeOp::SetHoldActive(active));
            if self.hold_attached == active {
                false
            } else {
                self.hold_attached = active;
                true
            }
        }

        fn commit(&mut self) {
            self.ops.push(CompositeOp::Commit);
        }

        fn wait_for_commit_completion(&mut self) {
            self.ops.push(CompositeOp::WaitCommitCompletion);
            if self.advance_refresh_on_commit_wait {
                self.timing.refresh_count += 1;
                self.timing.frame_submitted += 1;
                self.timing.frame_displayed = self.timing.frame_submitted.saturating_sub(2);
            }
        }

        fn dwm_timing_snapshot(&self) -> Option<DwmTimingSnapshot> {
            Some(self.timing)
        }
    }

    #[test]
    fn single_pre_hold_to_minimize_handoff_flips_on_anim_visual_without_topology_change() {
        let device = test_warp_device();
        let rect = RectPx::new(180, 120, 820, 600);
        let hwnd = 0x1001isize;
        let t0 = Instant::now();

        let mut target = RecordingCompositeTarget::new(2560, 1536);
        let mut animator = Animator::new();
        let mut active_holds = HashMap::new();
        let mut hold_seq = 0u64;
        let mut surface_state = DualSurfaceState::default();

        // 1. Single idle PreHoldFrame: draws static window directly on anim_visual so
        //    hold_visual never attaches and PreHold -> Frame 0 has zero cross-chain gap.
        hold_seq += 1;
        active_holds.insert(
            hwnd,
            HoldState {
                hwnd,
                frame: dummy_frame(&device, hwnd, rect),
                created_at: t0,
                expires_at: t0 + PRE_HOLD_TIMEOUT,
                seq: hold_seq,
                kind: HoldKind::PreHold,
            },
        );
        surface_state.bump_hold_version();
        render_dual_composite_frame_with(
            &mut target,
            &mut animator,
            &mut active_holds,
            &mut hold_seq,
            &mut surface_state,
            &mut None,
            &mut false,
            t0,
        );
        assert!(!target.hold_attached);
        assert!(!surface_state.hold_surface_dirty);
        assert!(surface_state.anim_surface_dirty);
        let pre_ops = target.take_ops();
        assert_eq!(pre_ops.len(), 5);
        assert!(matches!(
            &pre_ops[0],
            CompositeOp::RenderAnim(items) if items.len() == 1 && items[0].0 == hwnd && items[0].1 == 1000
        ));
        assert_eq!(
            &pre_ops[1..],
            &[
                CompositeOp::WaitGpuReady,
                CompositeOp::PresentAnim,
                CompositeOp::SetHoldActive(false),
                CompositeOp::Commit,
            ]
        );

        // 2. MinimizeStart(hwnd): removes PreHold and starts Minimize Frame 0 on anim_visual.
        let frame = active_holds.remove(&hwnd).expect("PreHold present").frame;
        surface_state.bump_hold_version();
        animator.start_or_reverse(
            TransitionKind::Minimize,
            EffectStyle::Genie,
            5_000,
            frame,
            PointPx { x: 400, y: 1568 },
            48.0,
            0,
            None,
        );
        let t_anim_start = Instant::now();
        render_dual_composite_frame_with(
            &mut target,
            &mut animator,
            &mut active_holds,
            &mut hold_seq,
            &mut surface_state,
            &mut None,
            &mut false,
            t_anim_start,
        );
        assert!(!target.hold_attached);
        assert!(!surface_state.hold_surface_dirty);
        assert!(!surface_state.hold_needs_update());
        let ops_f0 = target.take_ops();
        assert_eq!(ops_f0.len(), 5, "Frame 0 must sync GPU, present anim, keep hold detached, and commit cleanly");
        assert!(matches!(
            &ops_f0[0],
            CompositeOp::RenderAnim(items) if items.len() == 1 && items[0].0 == hwnd && items[0].1 <= 10
        ));
        assert_eq!(
            &ops_f0[1..],
            &[
                CompositeOp::WaitGpuReady,
                CompositeOp::PresentAnim,
                CompositeOp::SetHoldActive(false),
                CompositeOp::Commit,
            ]
        );

        // 3. Frames 1..3 must run without per-frame WaitGpuReady / Commit and without attaching hold.
        for step in 1..=3u64 {
            let t = t_anim_start + Duration::from_millis(step * 6);
            render_dual_composite_frame_with(
                &mut target,
                &mut animator,
                &mut active_holds,
                &mut hold_seq,
                &mut surface_state,
                &mut None,
                &mut false,
                t,
            );
            assert!(!target.hold_attached);
            let ops = target.take_ops();
            assert_eq!(ops.len(), 2, "middle anim frame must only render+present");
            assert!(matches!(ops[0], CompositeOp::RenderAnim(_)));
            assert_eq!(ops[1], CompositeOp::PresentAnim);
        }
    }

    #[test]
    fn single_pre_hold_transfers_to_hold_visual_when_other_hwnd_animates() {
        let device = test_warp_device();
        let rect_a = RectPx::new(100, 100, 700, 500);
        let rect_b = RectPx::new(800, 120, 1400, 620);
        let hwnd_a = 0x1011isize;
        let hwnd_b = 0x1012isize;
        let t0 = Instant::now();

        let mut target = RecordingCompositeTarget::new(2560, 1536);
        let mut animator = Animator::new();
        let mut active_holds = HashMap::new();
        let mut hold_seq = 0u64;
        let mut surface_state = DualSurfaceState::default();

        // 1. Single PreHold(A) starts on anim_visual without attaching hold_visual.
        hold_seq += 1;
        active_holds.insert(
            hwnd_a,
            HoldState {
                hwnd: hwnd_a,
                frame: dummy_frame(&device, hwnd_a, rect_a),
                created_at: t0,
                expires_at: t0 + PRE_HOLD_TIMEOUT,
                seq: hold_seq,
                kind: HoldKind::PreHold,
            },
        );
        surface_state.bump_hold_version();
        render_dual_composite_frame_with(
            &mut target,
            &mut animator,
            &mut active_holds,
            &mut hold_seq,
            &mut surface_state,
            &mut None,
            &mut false,
            t0,
        );
        assert!(!target.hold_attached);
        assert!(!surface_state.hold_surface_dirty);
        assert!(surface_state.anim_surface_dirty);
        let _ = target.take_ops();

        // 2. A different window B starts animating while PreHold(A) is still active
        //    (without bumping hold_version). A MUST atomically move onto hold_visual
        //    in the same Commit as B's Frame 0 instead of disappearing.
        animator.start_or_reverse(
            TransitionKind::Minimize,
            EffectStyle::Genie,
            5_000,
            dummy_frame(&device, hwnd_b, rect_b),
            PointPx { x: 900, y: 1568 },
            48.0,
            0,
            None,
        );
        let t_b = Instant::now();
        render_dual_composite_frame_with(
            &mut target,
            &mut animator,
            &mut active_holds,
            &mut hold_seq,
            &mut surface_state,
            &mut None,
            &mut false,
            t_b,
        );
        assert!(target.hold_attached, "PreHold(A) must attach onto hold_visual");
        assert!(surface_state.hold_surface_dirty);
        let ops_handoff = target.take_ops();
        assert_eq!(ops_handoff.len(), 7);
        assert_eq!(ops_handoff[0], CompositeOp::RenderHold(vec![hwnd_a]));
        assert!(matches!(
            &ops_handoff[1],
            CompositeOp::RenderAnim(items) if items.len() == 1 && items[0].0 == hwnd_b
        ));
        assert_eq!(
            &ops_handoff[2..],
            &[
                CompositeOp::WaitGpuReady,
                CompositeOp::PresentHold,
                CompositeOp::PresentAnim,
                CompositeOp::SetHoldActive(true),
                CompositeOp::Commit,
            ]
        );

        // 3. Subsequent frames for B must not redraw hold_visual or commit per frame.
        render_dual_composite_frame_with(
            &mut target,
            &mut animator,
            &mut active_holds,
            &mut hold_seq,
            &mut surface_state,
            &mut None,
            &mut false,
            t_b + Duration::from_millis(6),
        );
        assert!(target.hold_attached);
        let ops_mid = target.take_ops();
        assert_eq!(ops_mid.len(), 2);
        assert!(matches!(ops_mid[0], CompositeOp::RenderAnim(_)));
        assert_eq!(ops_mid[1], CompositeOp::PresentAnim);
    }

    #[test]
    fn pre_hold_to_minimize_handoff_detaches_hold_and_syncs_gpu_on_frame_zero() {
        let device = test_warp_device();
        let rect = RectPx::new(180, 120, 820, 600);
        let hwnd = 0x1001isize;
        let hwnd_other = 0x1002isize;
        let t0 = Instant::now();

        let mut target = RecordingCompositeTarget::new(2560, 1536);
        let mut animator = Animator::new();
        let mut active_holds = HashMap::new();
        let mut hold_seq = 0u64;
        let mut surface_state = DualSurfaceState::default();

        // 1. Multi-window PreHold attaches hold_visual, syncs GPU, presents, commits.
        for h in [hwnd, hwnd_other] {
            hold_seq += 1;
            active_holds.insert(
                h,
                HoldState {
                    hwnd: h,
                    frame: dummy_frame(&device, h, rect),
                    created_at: t0,
                    expires_at: t0 + PRE_HOLD_TIMEOUT,
                    seq: hold_seq,
                    kind: HoldKind::PreHold,
                },
            );
        }
        surface_state.bump_hold_version();
        render_dual_composite_frame_with(
            &mut target,
            &mut animator,
            &mut active_holds,
            &mut hold_seq,
            &mut surface_state,
            &mut None,
            &mut false,
            t0,
        );
        assert!(target.hold_attached);
        assert!(surface_state.hold_surface_dirty);
        assert_eq!(
            target.take_ops(),
            vec![
                CompositeOp::RenderHold(vec![hwnd, hwnd_other]),
                CompositeOp::WaitGpuReady,
                CompositeOp::PresentHold,
                CompositeOp::SetHoldActive(true),
                CompositeOp::Commit,
            ]
        );

        // 2. When remaining holds clear and Minimize Frame 0 starts, hold_visual MUST
        //    detach in the VERY SAME composite AFTER WaitGpuReady + PresentAnim (zero 4-frame defer).
        let frame = active_holds.remove(&hwnd).expect("PreHold present").frame;
        active_holds.remove(&hwnd_other);
        surface_state.bump_hold_version();
        animator.start_or_reverse(
            TransitionKind::Minimize,
            EffectStyle::Genie,
            5_000,
            frame,
            PointPx { x: 400, y: 1568 },
            48.0,
            0,
            None,
        );
        let t_anim_start = Instant::now();
        render_dual_composite_frame_with(
            &mut target,
            &mut animator,
            &mut active_holds,
            &mut hold_seq,
            &mut surface_state,
            &mut None,
            &mut false,
            t_anim_start,
        );
        assert!(
            !target.hold_attached,
            "hold_visual MUST detach immediately on Frame 0 (zero 4-frame defer)"
        );
        assert!(!surface_state.hold_surface_dirty);
        assert!(!surface_state.hold_needs_update());
        let ops_f0 = target.take_ops();
        assert_eq!(ops_f0.len(), 5, "Frame 0 must perform exact 5-step atomic handoff");
        assert!(matches!(
            &ops_f0[0],
            CompositeOp::RenderAnim(items) if items.len() == 1 && items[0].0 == hwnd && items[0].1 <= 10
        ));
        assert_eq!(
            &ops_f0[1..],
            &[
                CompositeOp::WaitGpuReady,
                CompositeOp::PresentAnim,
                CompositeOp::SetHoldActive(false),
                CompositeOp::Commit,
            ],
            "Frame 0 must wait GPU, present anim, detach hold, and Commit atomically"
        );

        // 3. Frames 1..3 must run without per-frame WaitGpuReady / Commit and without re-attaching hold.
        for step in 1..=3u64 {
            let t = t_anim_start + Duration::from_millis(step * 6);
            render_dual_composite_frame_with(
                &mut target,
                &mut animator,
                &mut active_holds,
                &mut hold_seq,
                &mut surface_state,
                &mut None,
                &mut false,
                t,
            );
            assert!(!target.hold_attached);
            let ops = target.take_ops();
            assert_eq!(ops.len(), 2, "middle anim frame must only render+present");
            assert!(matches!(ops[0], CompositeOp::RenderAnim(_)));
            assert_eq!(ops[1], CompositeOp::PresentAnim);
        }
    }

    #[test]
    fn restore_completion_waits_for_final_commit_and_display_before_async_reveal() {
        let device = test_warp_device();
        let rect = RectPx::new(0, 0, 2560, 1536);
        let hwnd = 0x2001isize;

        let mut target = RecordingCompositeTarget::new(2560, 1536);
        let mut animator = Animator::new();
        let mut active_holds = HashMap::new();
        let mut hold_seq = 0u64;
        let mut surface_state = DualSurfaceState::default();

        animator.start_or_reverse(
            TransitionKind::Restore,
            EffectStyle::Genie,
            5_000,
            dummy_frame(&device, hwnd, rect),
            PointPx { x: 500, y: 1568 },
            48.0,
            0,
            None,
        );
        let t_start = Instant::now();

        // Mid-animation frame (scaling, markers still inward)
        render_dual_composite_frame_with(
            &mut target,
            &mut animator,
            &mut active_holds,
            &mut hold_seq,
            &mut surface_state,
            &mut None,
            &mut false,
            t_start + Duration::from_millis(4_500),
        );
        assert!(active_holds.is_empty());
        target.take_ops();

        // Final animation tick (progress == 1.0): enters Stage A (AwaitingAnimDisplay).
        // Must NOT attach hold_visual yet and MUST NOT reveal yet.
        let t_end = t_start + Duration::from_millis(5_050);
        let outcome_k = render_dual_composite_frame_with(
            &mut target,
            &mut animator,
            &mut active_holds,
            &mut hold_seq,
            &mut surface_state,
            &mut None,
            &mut false,
            t_end,
        );
        assert!(animator.is_empty());
        assert_eq!(
            outcome_k,
            FrameCompositeOutcome {
                did_commit_wait: true,
                refresh_advanced: true,
            }
        );
        assert!(
            !target.hold_attached,
            "hold_visual must NOT attach before Frame K scans out over scaling frames"
        );
        assert_eq!(
            target.take_ops(),
            vec![
                CompositeOp::RenderAnim(vec![(hwnd, 1000)]),
                CompositeOp::WaitGpuReady,
                CompositeOp::PresentAnim,
                CompositeOp::Commit,
                CompositeOp::WaitCommitCompletion,
            ]
        );

        let revealed = Arc::new(AtomicBool::new(false));
        let reveal_calls = Arc::new(AtomicU64::new(0));
        let mut reveal_fn = |_h: isize| {
            reveal_calls.fetch_add(1, Ordering::SeqCst);
            Arc::clone(&revealed)
        };

        // Even if DWM timing hasn't advanced a refresh yet, Stage A stays on anim_visual.
        step_post_restore_display(
            &mut active_holds,
            &mut surface_state,
            target.dwm_timing_snapshot(),
            &mut reveal_fn,
            t_end + Duration::from_millis(1),
        );
        assert_eq!(reveal_calls.load(Ordering::SeqCst), 0);
        assert!(!surface_state.hold_needs_update());

        // Advance 2 refreshes so Frame K (progress = 1.0) is displayed on screen -> Stage A -> Stage B.
        for i in 1..=POST_RESTORE_DISPLAY_REFRESHES {
            target.timing.refresh_count += 1;
            target.timing.frame_displayed = target.timing.frame_submitted;
            step_post_restore_display(
                &mut active_holds,
                &mut surface_state,
                target.dwm_timing_snapshot(),
                &mut reveal_fn,
                t_end + Duration::from_millis(6 * u64::from(i)),
            );
        }
        assert_eq!(
            reveal_calls.load(Ordering::SeqCst),
            0,
            "must still NOT reveal before PostRestore hold_visual displays"
        );
        assert!(surface_state.hold_needs_update());

        // Stage B composite: renders 1:1 PostRestore to hold_visual AND clears anim_visual atomically.
        let t_stage_b = t_end + Duration::from_millis(12);
        let outcome_b = render_dual_composite_frame_with(
            &mut target,
            &mut animator,
            &mut active_holds,
            &mut hold_seq,
            &mut surface_state,
            &mut None,
            &mut false,
            t_stage_b,
        );
        assert!(outcome_b.did_commit_wait);
        assert!(target.hold_attached);
        assert!(!surface_state.anim_surface_dirty);
        assert_eq!(
            target.take_ops(),
            vec![
                CompositeOp::RenderHold(vec![hwnd]),
                CompositeOp::ClearAnim,
                CompositeOp::WaitGpuReady,
                CompositeOp::PresentHold,
                CompositeOp::PresentAnim,
                CompositeOp::SetHoldActive(true),
                CompositeOp::Commit,
                CompositeOp::WaitCommitCompletion,
            ]
        );

        // Refresh 1 of Stage B where frame_displayed still lags committed_frame -> still no reveal.
        target.timing.refresh_count += 1;
        step_post_restore_display(
            &mut active_holds,
            &mut surface_state,
            target.dwm_timing_snapshot(),
            &mut reveal_fn,
            t_stage_b + Duration::from_millis(6),
        );
        assert_eq!(reveal_calls.load(Ordering::SeqCst), 0);

        // Refresh 2 of Stage B where frame_displayed STILL lags committed_frame -> MUST still wait!
        target.timing.refresh_count += 1;
        step_post_restore_display(
            &mut active_holds,
            &mut surface_state,
            target.dwm_timing_snapshot(),
            &mut reveal_fn,
            t_stage_b + Duration::from_millis(12),
        );
        assert_eq!(
            reveal_calls.load(Ordering::SeqCst),
            0,
            "must NOT reveal while DWM frame_displayed lags committed_frame"
        );

        // Refresh 3: frame_displayed catches up to committed_frame -> NOW async reveal fires!
        target.timing.refresh_count += 1;
        target.timing.frame_displayed = target.timing.frame_submitted;
        let t_revealed = t_stage_b + Duration::from_millis(18);
        step_post_restore_display(
            &mut active_holds,
            &mut surface_state,
            target.dwm_timing_snapshot(),
            &mut reveal_fn,
            t_revealed,
        );
        assert_eq!(
            reveal_calls.load(Ordering::SeqCst),
            1,
            "reveal fires only after final static pixels display"
        );
        assert!(matches!(
            active_holds.get(&hwnd).map(|h| &h.kind),
            Some(HoldKind::PostRestore(PostRestorePhase::Revealing { .. }))
        ));

        // Preserves original PostRestore reveal_done -> POST_RESTORE_SETTLE cleanup lifecycle.
        revealed.store(true, Ordering::Release);
        let t_done = t_revealed + Duration::from_millis(2);
        assert!(!prune_expired_holds(&mut active_holds, t_done));
        assert!(active_holds.contains_key(&hwnd));
        assert!(prune_expired_holds(
            &mut active_holds,
            t_done + POST_RESTORE_SETTLE
        ));
        assert!(active_holds.is_empty());
    }

    #[test]
    fn restore_concurrent_animation_and_interrupt_safety_preserved() {
        let device = test_warp_device();
        let rect1 = RectPx::new(0, 0, 1280, 1024);
        let rect2 = RectPx::new(300, 200, 900, 700);
        let hwnd_1 = 0x3001isize;
        let hwnd_2 = 0x3002isize;
        let t0 = Instant::now();

        let mut target = RecordingCompositeTarget::new(2560, 1536);
        let mut animator = Animator::new();
        let mut active_holds = HashMap::new();
        let mut hold_seq = 0u64;
        let mut surface_state = DualSurfaceState::default();

        // Start Restore(hwnd_1) and a longer Minimize(hwnd_2).
        animator.start_or_reverse(
            TransitionKind::Restore,
            EffectStyle::Genie,
            100,
            dummy_frame(&device, hwnd_1, rect1),
            PointPx { x: 400, y: 1568 },
            48.0,
            0,
            None,
        );
        animator.start_or_reverse(
            TransitionKind::Minimize,
            EffectStyle::Genie,
            5_000,
            dummy_frame(&device, hwnd_2, rect2),
            PointPx { x: 600, y: 1568 },
            48.0,
            0,
            None,
        );
        let t_base = Instant::now();

        // At t_base + 120ms, hwnd_1 finishes Restore while hwnd_2 is still mid-Minimize.
        render_dual_composite_frame_with(
            &mut target,
            &mut animator,
            &mut active_holds,
            &mut hold_seq,
            &mut surface_state,
            &mut None,
            &mut false,
            t_base + Duration::from_millis(120),
        );
        let ops_finish = target.take_ops();
        assert!(matches!(
            &ops_finish[0],
            CompositeOp::RenderAnim(items) if items.iter().map(|i| i.0).collect::<Vec<_>>() == vec![hwnd_1, hwnd_2]
        ));
        assert!(!target.hold_attached);

        // Next frame at t_base + 126ms while hwnd_1 is still in Stage A: hwnd_1 stays rendered on
        // anim_visual alongside active hwnd_2 so hwnd_1 never blanks while hwnd_2 animates.
        render_dual_composite_frame_with(
            &mut target,
            &mut animator,
            &mut active_holds,
            &mut hold_seq,
            &mut surface_state,
            &mut None,
            &mut false,
            t_base + Duration::from_millis(126),
        );
        let ops_stage_a = target.take_ops();
        assert!(matches!(
            &ops_stage_a[0],
            CompositeOp::RenderAnim(items) if items.iter().map(|i| i.0).collect::<Vec<_>>() == vec![hwnd_1, hwnd_2]
        ));
        assert!(!target.hold_attached);

        // Interrupt safety 1: MinimizeStart(hwnd_1) interrupts Stage A -> removes PostRestore,
        // reuses its frame cleanly without triggering reveal, and animates both windows.
        let interrupted_frame = active_holds.remove(&hwnd_1).expect("PostRestore held").frame;
        surface_state.bump_hold_version();
        animator.start_or_reverse(
            TransitionKind::Minimize,
            EffectStyle::Genie,
            5_000,
            interrupted_frame,
            PointPx { x: 400, y: 1568 },
            48.0,
            0,
            None,
        );
        render_dual_composite_frame_with(
            &mut target,
            &mut animator,
            &mut active_holds,
            &mut hold_seq,
            &mut surface_state,
            &mut None,
            &mut false,
            t_base + Duration::from_millis(130),
        );
        assert!(active_holds.is_empty());
        assert!(animator.is_animating(hwnd_1));
        assert!(animator.is_animating(hwnd_2));

        // Interrupt safety 2: if a PostRestore awaiting display ever hits POST_RESTORE_MAX_WAIT,
        // prune_expired_holds_with invokes the reveal fallback so the window cannot stay cloaked.
        let mut fallback_revealed = Vec::new();
        active_holds.insert(
            hwnd_1,
            HoldState {
                hwnd: hwnd_1,
                frame: dummy_frame(&device, hwnd_1, rect1),
                created_at: t0,
                expires_at: t0 + POST_RESTORE_MAX_WAIT,
                seq: 10,
                kind: HoldKind::PostRestore(PostRestorePhase::AwaitingHoldDisplay {
                    committed_frame: Some(999),
                    remaining_refreshes: 2,
                    last_refresh: Some(100),
                    deadline: t0 + POST_RESTORE_DISPLAY_MAX_WAIT,
                }),
            },
        );
        assert!(prune_expired_holds_with(
            &mut active_holds,
            t0 + POST_RESTORE_MAX_WAIT,
            |h| fallback_revealed.push(h),
        ));
        assert_eq!(fallback_revealed, vec![hwnd_1]);
        assert!(active_holds.is_empty());
    }
}
