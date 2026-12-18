//! Top-level window lifecycle tracking.
//!
//! A single out-of-context `SetWinEventHook` set, installed on the UI thread, observes
//! minimize/restore, foreground, move-size and destroy/hide transitions and translates
//! them into [`AppCommand`] messages for the GPU render thread. Window geometry is read
//! from the DWM extended frame bounds so the animation matches what the user actually
//! sees (no invisible resize borders).

use crate::config::AppConfig;
use crate::taskbar::{TaskbarClickMatch, TaskbarLocator};
use crate::types::{AppCommand, PointPx, RectPx, TrackedWindowInfo};
use crossbeam_channel::{bounded, Sender};
use std::collections::HashMap;
use std::ffi::c_void;
use std::mem::size_of;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, RwLock, RwLockReadGuard};
use std::time::{Duration, Instant};

use windows::core::{w, PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    BOOL, CloseHandle, HMODULE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM,
};
use windows::Win32::Graphics::Dwm::{
    DwmGetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS,
};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::System::Threading::{
    GetCurrentProcessId, OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, GetDpiForWindow, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, GetLastInputInfo, LASTINPUTINFO, VK_DOWN, VK_LMENU, VK_LWIN, VK_RMENU,
    VK_RWIN,
};
use windows::Win32::UI::Shell::{
    SHQueryUserNotificationState, QUNS_PRESENTATION_MODE, QUNS_RUNNING_D3D_FULL_SCREEN,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, EnumWindows, FindWindowW, GetAncestor, GetClassNameW, GetCursorPos,
    GetForegroundWindow, GetWindowLongPtrW, GetWindowRect, GetWindowTextW,
    GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible, IsZoomed, SendMessageTimeoutW,
    SetWindowsHookExW, ShowWindowAsync, SystemParametersInfoW, UnhookWindowsHookEx,
    WindowFromPoint, ANIMATIONINFO, EVENT_OBJECT_DESTROY, EVENT_OBJECT_HIDE,
    EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_MINIMIZEEND, EVENT_SYSTEM_MINIMIZESTART,
    EVENT_SYSTEM_MOVESIZEEND, GA_ROOT, GWL_EXSTYLE, GWL_STYLE, HHOOK, HTCLOSE, HTMAXBUTTON,
    HTMINBUTTON, KBDLLHOOKSTRUCT, MSLLHOOKSTRUCT, OBJID_WINDOW, SMTO_ABORTIFHUNG, SMTO_BLOCK,
    SPIF_SENDCHANGE, SPI_GETANIMATION, SPI_SETANIMATION, SW_SHOWMINNOACTIVE,
    SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, WH_KEYBOARD_LL, WH_MOUSE_LL, WINEVENT_OUTOFCONTEXT,
    WINEVENT_SKIPOWNPROCESS, WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_NCHITTEST,
    WS_CAPTION, WS_CHILD, WS_EX_APPWINDOW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_MAXIMIZEBOX,
    WS_MINIMIZEBOX,
};

/// Window classes that must never be animated: the desktop, shell surfaces and popup menus.
const IGNORED_CLASSES: &[&str] = &[
    "Progman",
    "WorkerW",
    "Shell_TrayWnd",
    "Shell_SecondaryTrayWnd",
    "tooltips_class32",
    "#32768",
    "Windows.UI.Core.CoreWindow",
    "WinFlowOverlayClass",
];

/// Coordinates below this are the Win32 "minimized window parked off screen" convention.
const OFFSCREEN_THRESHOLD: i32 = -10_000;

/// Maximum time the mouse/keyboard hook waits for the GPU thread to commit and
/// `DwmFlush` a Pre-Hold frame before releasing the click to the target app.
const PRE_HOLD_WAIT_TIMEOUT: Duration = Duration::from_millis(110);

// ---------------------------------------------------------------------------
// Native minimize animation opt-out
// ---------------------------------------------------------------------------

/// Temporarily disables the native Windows minimize animation (`SPI_GETANIMATION` /
/// `SPI_SETANIMATION`) and restores the previous setting when dropped.
pub struct NativeAnimationGuard {
    /// `Some(value)` only when this guard actually changed the setting.
    original: Option<i32>,
}

impl NativeAnimationGuard {
    /// When `disable_native` is true, queries the current `ANIMATIONINFO` and clears
    /// `iMinAnimate`, remembering the original value for restoration.
    pub fn new(disable_native: bool) -> Self {
        let mut guard = Self { original: None };
        if !disable_native {
            return guard;
        }

        let cb_size = size_of::<ANIMATIONINFO>() as u32;
        let mut current = ANIMATIONINFO {
            cbSize: cb_size,
            iMinAnimate: 1,
        };
        let queried = unsafe {
            SystemParametersInfoW(
                SPI_GETANIMATION,
                cb_size,
                Some(&mut current as *mut ANIMATIONINFO as *mut c_void),
                SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
            )
        };
        if queried.is_err() || current.iMinAnimate == 0 {
            return guard;
        }

        let mut disabled = ANIMATIONINFO {
            cbSize: cb_size,
            iMinAnimate: 0,
        };
        let applied = unsafe {
            SystemParametersInfoW(
                SPI_SETANIMATION,
                cb_size,
                Some(&mut disabled as *mut ANIMATIONINFO as *mut c_void),
                SPIF_SENDCHANGE,
            )
        };
        if applied.is_ok() {
            eprintln!("winflow: disabled Windows native minimize animation (was {})", current.iMinAnimate);
            guard.original = Some(current.iMinAnimate);
        } else {
            eprintln!("winflow: failed to disable Windows native minimize animation: {:?}", applied);
        }
        guard
    }
}

impl Drop for NativeAnimationGuard {
    fn drop(&mut self) {
        if let Some(original) = self.original.take() {
            let cb_size = size_of::<ANIMATIONINFO>() as u32;
            let mut restore = ANIMATIONINFO {
                cbSize: cb_size,
                iMinAnimate: original,
            };
            unsafe {
                let _ = SystemParametersInfoW(
                    SPI_SETANIMATION,
                    cb_size,
                    Some(&mut restore as *mut ANIMATIONINFO as *mut c_void),
                    SPIF_SENDCHANGE,
                );
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Small Win32 helpers
// ---------------------------------------------------------------------------

fn hwnd_key(hwnd: HWND) -> isize {
    hwnd.0 as isize
}

fn empty_rect() -> RECT {
    RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    }
}

fn rect_from_win32(rect: RECT) -> RectPx {
    RectPx::new(rect.left, rect.top, rect.right, rect.bottom)
}

/// A rect is usable when it is large enough and not parked off screen by a minimize.
fn rect_is_usable(rect: RectPx) -> bool {
    rect.is_valid() && rect.left > OFFSCREEN_THRESHOLD && rect.top > OFFSCREEN_THRESHOLD
}

fn is_iconic(hwnd: HWND) -> bool {
    unsafe { IsIconic(hwnd).as_bool() }
}

fn is_visible(hwnd: HWND) -> bool {
    unsafe { IsWindowVisible(hwnd).as_bool() }
}

fn window_class(hwnd: HWND) -> String {
    let mut buffer = [0u16; 256];
    let len = unsafe { GetClassNameW(hwnd, &mut buffer) };
    if len <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buffer[..len as usize])
}

fn is_ignored_class(class_name: &str) -> bool {
    IGNORED_CLASSES
        .iter()
        .any(|candidate| candidate.eq_ignore_ascii_case(class_name))
}

fn cursor_position() -> PointPx {
    let mut point = POINT { x: 0, y: 0 };
    if unsafe { GetCursorPos(&mut point) }.is_ok() {
        PointPx {
            x: point.x,
            y: point.y,
        }
    } else {
        PointPx::default()
    }
}

// ---------------------------------------------------------------------------
// Public geometry / identity queries
// ---------------------------------------------------------------------------

/// Returns the visible frame bounds of `hwnd` in physical pixels.
///
/// `DWMWA_EXTENDED_FRAME_BOUNDS` is preferred because `GetWindowRect` includes the
/// invisible resize borders on Windows 10/11; falls back to `GetWindowRect` on failure.
pub fn get_window_extended_rect(hwnd: HWND) -> Option<RectPx> {
    if hwnd.is_invalid() {
        return None;
    }

    let mut bounds = empty_rect();
    let dwm_ok = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut bounds as *mut RECT as *mut c_void,
            size_of::<RECT>() as u32,
        )
    }
    .is_ok();
    if dwm_ok {
        let rect = rect_from_win32(bounds);
        if rect.width() > 0 && rect.height() > 0 {
            return Some(rect);
        }
    }

    let mut bounds = empty_rect();
    if unsafe { GetWindowRect(hwnd, &mut bounds) }.is_ok() {
        let rect = rect_from_win32(bounds);
        if rect.width() > 0 && rect.height() > 0 {
            return Some(rect);
        }
    }
    None
}

/// Resolves the executable file name (for example `msedge.exe`) of `pid`.
pub fn get_process_name(pid: u32) -> String {
    if pid == 0 {
        return String::new();
    }

    let handle = match unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) } {
        Ok(handle) => handle,
        Err(_) => return String::new(),
    };

    let mut buffer = vec![0u16; 1024];
    let mut len = buffer.len() as u32;
    let queried = unsafe {
        QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(buffer.as_mut_ptr()),
            &mut len,
        )
    };
    let _ = unsafe { CloseHandle(handle) };

    if queried.is_err() || len == 0 {
        return String::new();
    }

    let full_path = String::from_utf16_lossy(&buffer[..len as usize]);
    Path::new(&full_path)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Returns the current window caption, or an empty string.
pub fn get_window_title(hwnd: HWND) -> String {
    if hwnd.is_invalid() {
        return String::new();
    }

    let mut buffer = vec![0u16; 512];
    let len = unsafe { GetWindowTextW(hwnd, &mut buffer) };
    if len <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buffer[..len as usize])
}

// ---------------------------------------------------------------------------
// Fullscreen detection
// ---------------------------------------------------------------------------

/// Detects exclusive/fullscreen presentation that must not be animated over.
///
/// Two independent signals are combined: the shell notification state
/// (`QUNS_RUNNING_D3D_FULL_SCREEN` / `QUNS_PRESENTATION_MODE`), and a borderless
/// foreground window whose frame covers its entire monitor.
pub fn is_fullscreen_app_active() -> bool {
    static CACHE: Mutex<(isize, Option<Instant>, bool)> = Mutex::new((0, None, false));
    let fg_raw = unsafe { GetForegroundWindow().0 as isize };
    let now = Instant::now();
    if let Ok(guard) = CACHE.lock() {
        if guard.0 == fg_raw {
            if let Some(ts) = guard.1 {
                if now.saturating_duration_since(ts) < Duration::from_millis(250) {
                    return guard.2;
                }
            }
        }
    }

    let active = is_fullscreen_app_active_uncached();
    if let Ok(mut guard) = CACHE.lock() {
        *guard = (fg_raw, Some(Instant::now()), active);
    }
    active
}

fn is_quns_fullscreen_cached() -> bool {
    static QUNS_CACHE: Mutex<(Option<Instant>, bool)> = Mutex::new((None, false));
    let now = Instant::now();
    if let Ok(guard) = QUNS_CACHE.lock() {
        if let Some(ts) = guard.0 {
            if now.saturating_duration_since(ts) < Duration::from_millis(250) {
                return guard.1;
            }
        }
    }
    let active = unsafe { SHQueryUserNotificationState() }.is_ok_and(|state| {
        state.0 == QUNS_RUNNING_D3D_FULL_SCREEN.0 || state.0 == QUNS_PRESENTATION_MODE.0
    });
    if let Ok(mut guard) = QUNS_CACHE.lock() {
        *guard = (Some(Instant::now()), active);
    }
    active
}

fn is_fullscreen_app_active_uncached() -> bool {
    if is_quns_fullscreen_cached() {
        return true;
    }

    unsafe {
        let foreground = GetForegroundWindow();
        if foreground.is_invalid() {
            return false;
        }
        if is_ignored_class(&window_class(foreground)) {
            return false;
        }
        if !is_visible(foreground) {
            return false;
        }

        let style = GetWindowLongPtrW(foreground, GWL_STYLE) as u32;
        if style & WS_CAPTION.0 != 0 {
            return false;
        }

        let monitor = MonitorFromWindow(foreground, MONITOR_DEFAULTTONEAREST);
        if monitor.0.is_null() {
            return false;
        }
        let mut monitor_info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            rcMonitor: empty_rect(),
            rcWork: empty_rect(),
            dwFlags: 0,
        };
        if !GetMonitorInfoW(monitor, &mut monitor_info).as_bool() {
            return false;
        }

        let mut window_rect = empty_rect();
        if GetWindowRect(foreground, &mut window_rect).is_err() {
            return false;
        }
        let screen = monitor_info.rcMonitor;
        window_rect.left <= screen.left
            && window_rect.top <= screen.top
            && window_rect.right >= screen.right
            && window_rect.bottom >= screen.bottom
    }
}

// ---------------------------------------------------------------------------
// Eligibility filter
// ---------------------------------------------------------------------------

/// Decides whether `hwnd` is a normal, visible, top-level application window worth animating.
pub fn is_eligible_window(hwnd: HWND, config: &AppConfig, own_pid: u32) -> bool {
    if hwnd.is_invalid() {
        return false;
    }

    unsafe {
        if !IsWindow(hwnd).as_bool() || !IsWindowVisible(hwnd).as_bool() {
            return false;
        }

        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 || pid == own_pid {
            return false;
        }

        let style = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;
        if style & WS_CHILD.0 != 0 {
            return false;
        }

        let ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
        if (ex_style & (WS_EX_TOOLWINDOW.0 | WS_EX_NOACTIVATE.0)) != 0
            && ex_style & WS_EX_APPWINDOW.0 == 0
        {
            return false;
        }

        if is_ignored_class(&window_class(hwnd)) {
            return false;
        }

        match get_window_extended_rect(hwnd) {
            Some(rect) if rect.is_valid() => {}
            _ => return false,
        }

        let process_name = get_process_name(pid);
        if config.is_process_excluded(&process_name) {
            return false;
        }
    }

    true
}

// ---------------------------------------------------------------------------
// Global tracker state shared with the WinEvent callback
// ---------------------------------------------------------------------------

struct TrackerShared {
    tx: Sender<AppCommand>,
    config: Arc<RwLock<AppConfig>>,
    taskbar: Arc<TaskbarLocator>,
    own_pid: u32,
    windows: HashMap<isize, TrackedWindowInfo>,
    last_eligible_fg: Option<isize>,
}

static TRACKER_STATE: Mutex<Option<TrackerShared>> = Mutex::new(None);
static ANIMATION_ACTIVE: AtomicBool = AtomicBool::new(false);
static LAST_PREWARM_MS: AtomicU64 = AtomicU64::new(0);
static PREWARM_EPOCH: OnceLock<Instant> = OnceLock::new();

pub(crate) fn set_animation_active(active: bool) {
    ANIMATION_ACTIVE.store(active, Ordering::Relaxed);
}

#[inline]
fn try_take_prewarm_slot(cooldown_ms: u64) -> bool {
    let now_ms = PREWARM_EPOCH
        .get_or_init(Instant::now)
        .elapsed()
        .as_millis() as u64;
    let prev = LAST_PREWARM_MS.load(Ordering::Relaxed);
    if now_ms.saturating_sub(prev) < cooldown_ms {
        return false;
    }
    LAST_PREWARM_MS
        .compare_exchange(prev, now_ms, Ordering::Relaxed, Ordering::Relaxed)
        .is_ok()
}

fn send_prewarm_cmd() {
    let tx = {
        let guard = state_lock();
        guard.as_ref().map(|s| s.tx.clone())
    };
    if let Some(tx) = tx {
        let _ = tx.send(AppCommand::PreWarmOverlay);
    }
}

fn maybe_prewarm_on_mouse_move(pt: POINT) {
    if ANIMATION_ACTIVE.load(Ordering::Relaxed) || !try_take_prewarm_slot(450) {
        return;
    }
    if point_in_taskbar(pt) {
        send_prewarm_cmd();
        return;
    }
    let fg = unsafe { GetForegroundWindow() };
    if fg.is_invalid()
        || !unsafe { IsWindow(fg).as_bool() }
        || is_iconic(fg)
        || is_ignored_class(&window_class(fg))
    {
        return;
    }
    if let Some(rect) = get_window_extended_rect(fg) {
        if rect_is_usable(rect) && is_in_titlebar_right_strip(fg, rect, pt) {
            send_prewarm_cmd();
        }
    }
}

fn state_lock() -> MutexGuard<'static, Option<TrackerShared>> {
    // A panic elsewhere must not permanently disable tracking.
    TRACKER_STATE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn config_read(config: &Arc<RwLock<AppConfig>>) -> RwLockReadGuard<'_, AppConfig> {
    config
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Builds fresh metadata for `hwnd`; returns `None` when it cannot be attributed to a process.
fn build_tracked_info(hwnd: HWND) -> Option<TrackedWindowInfo> {
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    if pid == 0 {
        return None;
    }

    Some(TrackedWindowInfo {
        hwnd: hwnd_key(hwnd),
        pid,
        process_name: get_process_name(pid),
        title: get_window_title(hwnd),
        last_rect: get_window_extended_rect(hwnd)?,
        was_minimized: false,
        z_rank: 0,
    })
}

/// Looks the window up in the tracked map, inserting it when eligible.
fn ensure_tracked(shared: &mut TrackerShared, hwnd: HWND, key: isize) -> bool {
    if shared.windows.contains_key(&key) {
        return true;
    }

    let config = shared.config.clone();
    let eligible = {
        let cfg = config_read(&config);
        is_eligible_window(hwnd, &cfg, shared.own_pid)
    };
    if !eligible {
        return false;
    }

    match build_tracked_info(hwnd) {
        Some(info) => {
            shared.windows.insert(key, info);
            true
        }
        None => false,
    }
}

// ---------------------------------------------------------------------------
// Event handlers
// ---------------------------------------------------------------------------

fn handle_minimize_start(hwnd: HWND) {
    let event_time = Instant::now();
    let key = hwnd_key(hwnd);

    let (tx, rect, process_name, title, z_rank) = {
        let mut guard = state_lock();
        let Some(shared) = guard.as_mut() else {
            return;
        };

        if !ensure_tracked(shared, hwnd, key) {
            return;
        }

        // Fast path: avoid synchronous cross-process Win32 SendMessage calls (like
        // `GetWindowTextW`) on the MinimizeStart hot path so Frame 0 hits the GPU
        // overlay within ~1ms of Windows hiding the window.
        let (rect, process_name, title, z_rank) = match shared.windows.get_mut(&key) {
            Some(info) => {
                let rect = if rect_is_usable(info.last_rect) {
                    info.last_rect
                } else {
                    match get_window_extended_rect(hwnd) {
                        Some(current) if rect_is_usable(current) => current,
                        _ => return,
                    }
                };
                info.last_rect = rect;
                info.was_minimized = true;
                (rect, info.process_name.clone(), info.title.clone(), info.z_rank)
            }
            None => return,
        };

        let (enabled, min_enabled, skip_fullscreen) = {
            let cfg = config_read(&shared.config);
            (
                cfg.general.enabled,
                cfg.minimize.enabled,
                cfg.general.skip_fullscreen_apps,
            )
        };
        if !enabled || !min_enabled || (skip_fullscreen && is_fullscreen_app_active()) {
            return;
        }

        if shared.last_eligible_fg == Some(key) {
            shared.last_eligible_fg = None;
        }

        (shared.tx.clone(), rect, process_name, title, z_rank)
    };

    let below_upper = take_recent_bg_minimize_anchor(key).or_else(|| {
        if !is_iconic(hwnd) {
            crate::capture::dxgi_dup::find_lowest_occluding_upper_window(
                key,
                rect,
                crate::current_overlay_hwnd(),
            )
        } else {
            None
        }
    });
    crate::show_overlay_for_animation_below(below_upper);

    let cursor = cursor_position();
    let _ = tx.send(AppCommand::MinimizeStart {
        hwnd: key,
        rect,
        cursor,
        process_name,
        title,
        z_rank,
        event_time,
    });
}

fn handle_minimize_end(hwnd: HWND) {
    let key = hwnd_key(hwnd);
    // A foreground notification may have claimed this same transition
    // already. Do not reset the clock or invalidate its conceal generation.
    if crate::window_cloak::is_actively_restoring(key) {
        return;
    }

    // Synchronously claim concealment on the UI thread BEFORE `EVENT_SYSTEM_FOREGROUND`
    // or any watchdog can prematurely reveal the window during a Restore or mid-minimize
    // interruption!
    let concealed = crate::window_cloak::begin_restore_reveal(key);

    let (tx, rect, process_name, title) = {
        let mut guard = state_lock();
        let Some(shared) = guard.as_mut() else {
            if concealed {
                crate::window_cloak::reveal_window_async(key);
            }
            return;
        };

        if !ensure_tracked(shared, hwnd, key) {
            if concealed {
                crate::window_cloak::reveal_window_async(key);
            }
            return;
        }

        let cached_rect = shared.windows.get(&key).map(|info| info.last_rect);
        let rect = match get_window_extended_rect(hwnd) {
            Some(current) if rect_is_usable(current) => current,
            _ => match cached_rect {
                Some(cached) if rect_is_usable(cached) => cached,
                _ => {
                    if concealed {
                        crate::window_cloak::reveal_window_async(key);
                    }
                    return;
                }
            },
        };

        let (process_name, title) = match shared.windows.get_mut(&key) {
            Some(info) => {
                info.last_rect = rect;
                info.was_minimized = false;
                (info.process_name.clone(), info.title.clone())
            }
            None => {
                if concealed {
                    crate::window_cloak::reveal_window_async(key);
                }
                return;
            }
        };

        let config = shared.config.clone();
        let (enabled, skip_fullscreen) = {
            let cfg = config_read(&config);
            (cfg.general.enabled, cfg.general.skip_fullscreen_apps)
        };
        if !enabled || (skip_fullscreen && is_fullscreen_app_active()) {
            if concealed {
                crate::window_cloak::reveal_window_async(key);
            }
            return;
        }

        (shared.tx.clone(), rect, process_name, title)
    };

    if concealed {
        crate::show_overlay_for_animation();
    }

    let cursor = cursor_position();
    let _ = tx.send(AppCommand::MinimizeEnd {
        hwnd: key,
        rect,
        cursor,
        process_name,
        title,
        concealed,
    });
}

fn cancel_hold_nonblocking(new_foreground: isize) {
    let tx = {
        let guard = state_lock();
        guard.as_ref().map(|shared| shared.tx.clone())
    };
    if let Some(tx) = tx {
        let _ = tx.send(AppCommand::CancelHold { new_foreground });
    }
}

/// Handles `EVENT_SYSTEM_FOREGROUND` and `EVENT_SYSTEM_MOVESIZEEND`.
fn handle_foreground_change(hwnd: HWND, is_foreground_event: bool) {
    let key = hwnd_key(hwnd);

    // Foreground switched / moved: cancel stale non-iconic pre-hold frames BEFORE
    // checking concealment so restoring a concealed window clears stale holds while
    // preserving any iconic minimizing window whose `MinimizeStart` arrives 1-5ms later.
    cancel_hold_nonblocking(key);

    // On Chromium the foreground event can lead MINIMIZEEND by tens of
    // milliseconds. Only claim a genuine non-iconic, tracked restore. Moves
    // and unrelated focus changes still use the existing orphan watchdog.
    if !is_iconic(hwnd) {
        if crate::window_cloak::is_concealed(key) {
            let resume = is_foreground_event && unsafe { GetForegroundWindow() } == hwnd
                && state_lock().as_ref().and_then(|s| s.windows.get(&key))
                    .is_some_and(|info| info.was_minimized && rect_is_usable(info.last_rect));
            if resume {
                handle_minimize_end(hwnd);
            } else {
                crate::window_cloak::mark_seen_non_iconic(key);
            }
            return;
        }
        // If NOT tracked in our map yet stuck cloaked (e.g. stranded by an earlier
        // killed instance), heal it immediately and force a repaint!
        if crate::window_cloak::is_window_cloaked(key) {
            let _ = crate::window_cloak::heal_stranded_window(key);
        }
    }

    let mut guard = state_lock();
    let Some(shared) = guard.as_mut() else {
        return;
    };

    let config = shared.config.clone();
    let eligible = {
        let cfg = config_read(&config);
        is_eligible_window(hwnd, &cfg, shared.own_pid)
    };
    if !eligible || is_iconic(hwnd) || !is_visible(hwnd) {
        return;
    }

    let rect = match get_window_extended_rect(hwnd) {
        Some(rect) if rect_is_usable(rect) => rect,
        _ => return,
    };

    shared.last_eligible_fg = Some(key);

    if is_foreground_event {
        for (&other_key, other_info) in &mut shared.windows {
            if other_key != key
                && !other_info.was_minimized
                && !is_iconic(HWND(other_key as *mut c_void))
            {
                other_info.z_rank = other_info.z_rank.saturating_add(1);
            }
        }
    }

    match shared.windows.get_mut(&key) {
        Some(info) => {
            info.last_rect = rect;
            if is_foreground_event {
                info.z_rank = 0;
            }
        }
        None => {
            if let Some(info) = build_tracked_info(hwnd) {
                shared.windows.insert(key, info);
            }
        }
    }

    let (enabled, skip_fullscreen) = {
        let cfg = config_read(&config);
        (cfg.general.enabled, cfg.general.skip_fullscreen_apps)
    };
    if !enabled {
        return;
    }
    if skip_fullscreen && is_fullscreen_app_active() {
        return;
    }

    let _ = shared.tx.send(AppCommand::RefreshSnapshot { hwnd: key, rect });
}

/// Refresh a single window's cached rect and GPU snapshot without sending `CancelHold`.
fn refresh_window_snapshot_only(hwnd: HWND) {
    let key = hwnd_key(hwnd);

    if !is_iconic(hwnd) {
        if crate::window_cloak::is_concealed(key) {
            crate::window_cloak::mark_seen_non_iconic(key);
            return;
        }
        if crate::window_cloak::is_window_cloaked(key) {
            let _ = crate::window_cloak::heal_stranded_window(key);
        }
    }

    if is_iconic(hwnd) || !is_visible(hwnd) {
        return;
    }

    let rect = match get_window_extended_rect(hwnd) {
        Some(rect) if rect_is_usable(rect) => rect,
        _ => return,
    };

    let tx = {
        let mut guard = state_lock();
        let Some(shared) = guard.as_mut() else {
            return;
        };

        let config = shared.config.clone();
        let (eligible, enabled, skip_fullscreen) = {
            let cfg = config_read(&config);
            (
                is_eligible_window(hwnd, &cfg, shared.own_pid),
                cfg.general.enabled,
                cfg.general.skip_fullscreen_apps,
            )
        };
        if !eligible || !enabled {
            return;
        }
        if skip_fullscreen && is_fullscreen_app_active() {
            return;
        }

        match shared.windows.get_mut(&key) {
            Some(info) => info.last_rect = rect,
            None => {
                if let Some(info) = build_tracked_info(hwnd) {
                    shared.windows.insert(key, info);
                }
            }
        }
        shared.last_eligible_fg = Some(key);

        shared.tx.clone()
    };

    let _ = tx.send(AppCommand::RefreshSnapshot { hwnd: key, rect });
}

/// Handles `EVENT_OBJECT_DESTROY` / `EVENT_OBJECT_HIDE` for the window itself.
fn handle_window_gone(hwnd: HWND, event: u32) {
    let key = hwnd_key(hwnd);

    let (tx, info, close_anim_enabled) = {
        let mut guard = state_lock();
        let Some(shared) = guard.as_mut() else {
            return;
        };

        let config = shared.config.clone();
        let (enabled, close_enabled, animate_hide) = {
            let cfg = config_read(&config);
            (
                cfg.general.enabled,
                cfg.close.enabled,
                cfg.close.animate_hide_to_tray,
            )
        };

        let Some(info_ref) = shared.windows.get(&key) else {
            return;
        };

        // A minimizing window fires HIDE on some applications (e.g. Electron/Chromium);
        // keep its tracked entry intact so a subsequent restore still knows its rect.
        if event == EVENT_OBJECT_HIDE && (info_ref.was_minimized || !animate_hide || is_iconic(hwnd)) {
            return;
        }

        let Some(info) = shared.windows.remove(&key) else {
            return;
        };

        if shared.last_eligible_fg == Some(key) {
            shared.last_eligible_fg = None;
        }

        if info.was_minimized || !enabled {
            return;
        }

        (shared.tx.clone(), info, enabled && close_enabled)
    };

    if close_anim_enabled {
        crate::show_overlay_for_animation();
    }

    let _ = tx.send(AppCommand::WindowClosed {
        hwnd: key,
        rect: info.last_rect,
        process_name: info.process_name,
    });
}

// ---------------------------------------------------------------------------
// WinEvent plumbing
// ---------------------------------------------------------------------------

unsafe extern "system" fn win_event_proc(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    id_object: i32,
    id_child: i32,
    _thread: u32,
    _time: u32,
) {
    if hwnd.is_invalid() {
        return;
    }

    match event {
        EVENT_SYSTEM_MINIMIZESTART => {
            if id_object == OBJID_WINDOW.0 && id_child == 0 {
                if crate::is_trace_active() {
                    crate::trace_log(&format!(
                        "WinEvent event=MINIMIZESTART hwnd={:#x} is_iconic={}",
                        hwnd_key(hwnd),
                        is_iconic(hwnd)
                    ));
                }
                handle_minimize_start(hwnd);
            }
        }
        EVENT_SYSTEM_MINIMIZEEND => {
            if id_object == OBJID_WINDOW.0 && id_child == 0 {
                if crate::is_trace_active() {
                    crate::trace_log(&format!(
                        "WinEvent event=MINIMIZEEND hwnd={:#x} is_iconic={}",
                        hwnd_key(hwnd),
                        is_iconic(hwnd)
                    ));
                }
                handle_minimize_end(hwnd);
            }
        }
        EVENT_SYSTEM_FOREGROUND => {
            if crate::is_trace_active() {
                crate::trace_log(&format!(
                    "WinEvent event=FOREGROUND hwnd={:#x} is_iconic={}",
                    hwnd_key(hwnd),
                    is_iconic(hwnd)
                ));
            }
            handle_foreground_change(hwnd, true);
        }
        EVENT_SYSTEM_MOVESIZEEND => {
            handle_foreground_change(hwnd, false);
        }
        EVENT_OBJECT_DESTROY | EVENT_OBJECT_HIDE => {
            if id_object == OBJID_WINDOW.0 && id_child == 0 {
                handle_window_gone(hwnd, event);
            }
        }
        _ => {}
    }
}

unsafe extern "system" fn enum_windows_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let next_z_rank = &mut *(lparam.0 as *mut u32);
    let mut guard = state_lock();
    if let Some(shared) = guard.as_mut() {
        let config = shared.config.clone();
        let eligible = {
            let cfg = config_read(&config);
            is_eligible_window(hwnd, &cfg, shared.own_pid)
        };
        if eligible {
            if let Some(mut info) = build_tracked_info(hwnd) {
                if !is_iconic(hwnd) {
                    info.z_rank = *next_z_rank;
                    *next_z_rank = next_z_rank.saturating_add(1);
                }
                shared.windows.insert(info.hwnd, info);
            }
        }
    }
    BOOL(1)
}

// ---------------------------------------------------------------------------
// Zero-injection Pre-Hold input hooks (eliminate 1-frame blank flash on minimize)
// ---------------------------------------------------------------------------

fn point_in_taskbar(pt: POINT) -> bool {
    unsafe {
        if let Ok(tray) = FindWindowW(w!("Shell_TrayWnd"), None::<&PCWSTR>) {
            let mut r = empty_rect();
            if GetWindowRect(tray, &mut r).is_ok() {
                return pt.x >= r.left && pt.x < r.right && pt.y >= r.top && pt.y < r.bottom;
            }
        }
        false
    }
}

fn scale_dpi(dip: i32, dpi: i32) -> i32 {
    ((dip * dpi) + 48) / 96
}

fn effective_dpi_for_window(hwnd: HWND) -> i32 {
    let win_dpi = unsafe { GetDpiForWindow(hwnd) as i32 };
    let mon_dpi = unsafe {
        let hmon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut dpi_x = 0u32;
        let mut dpi_y = 0u32;
        if !hmon.0.is_null()
            && GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y).is_ok()
        {
            dpi_x as i32
        } else {
            96
        }
    };
    win_dpi.max(mon_dpi).max(96)
}

/// Classifies whether `pt` hits a window's Minimize (`-`) button using `WM_NCHITTEST`
/// when decisive and DPI-scaled caption geometry for custom-chrome windows.
fn classify_minimize_button_hit(
    rect: RectPx,
    pt: PointPx,
    dpi: i32,
    nchittest: Option<usize>,
    has_maximize_box: bool,
) -> bool {
    let title_h = scale_dpi(46, dpi);
    if pt.y < rect.top - 4 || pt.y > rect.top + title_h || pt.x < rect.left || pt.x > rect.right {
        return false;
    }
    if let Some(hit) = nchittest {
        if hit == HTMINBUTTON as usize {
            return true;
        }
        if hit == HTCLOSE as usize || hit == HTMAXBUTTON as usize {
            return false;
        }
    }

    let (min_left, min_right) = if !has_maximize_box {
        (
            rect.right - scale_dpi(115, dpi),
            rect.right - scale_dpi(36, dpi),
        )
    } else {
        (
            rect.right - scale_dpi(145, dpi),
            rect.right - scale_dpi(72, dpi),
        )
    };
    pt.x >= min_left && pt.x <= min_right
}

/// Shared fast `WM_NCHITTEST` query (10ms timeout so hung apps never stall input).
fn query_caption_nchittest(hwnd: HWND, rect: RectPx, pt: POINT) -> Option<(i32, Option<usize>)> {
    let dpi = effective_dpi_for_window(hwnd);
    let title_h = scale_dpi(46, dpi);
    if pt.y < rect.top - 4
        || pt.y > rect.top + title_h
        || pt.x < rect.left
        || pt.x > rect.right
    {
        return None;
    }
    let lparam =
        LPARAM(((pt.y as i16 as u16 as u32) << 16 | (pt.x as i16 as u16 as u32)) as isize);
    let mut hit: usize = 0;
    let ok = unsafe {
        SendMessageTimeoutW(
            hwnd,
            WM_NCHITTEST,
            WPARAM(0),
            lparam,
            SMTO_ABORTIFHUNG | SMTO_BLOCK,
            10,
            Some(&mut hit),
        )
    };
    let nchittest = if ok.0 != 0 { Some(hit) } else { None };
    Some((dpi, nchittest))
}

/// Classifies whether `pt` hits a window's Close (`×`) button using `WM_NCHITTEST`
/// when decisive and DPI-scaled rightmost caption slot geometry for custom-chrome apps.
fn classify_close_button_hit(
    rect: RectPx,
    pt: PointPx,
    dpi: i32,
    nchittest: Option<usize>,
) -> bool {
    let title_h = scale_dpi(46, dpi);
    if pt.y < rect.top - 4 || pt.y > rect.top + title_h || pt.x < rect.left || pt.x > rect.right {
        return false;
    }
    if let Some(hit) = nchittest {
        if hit == HTCLOSE as usize {
            return true;
        }
        if hit == HTMINBUTTON as usize || hit == HTMAXBUTTON as usize {
            return false;
        }
    }
    let close_left = rect.right - scale_dpi(48, dpi);
    pt.x >= close_left && pt.x <= rect.right + 4
}

/// Checks whether `pt` lies on the target window's Close button (`×`).
fn is_on_close_button(hwnd: HWND, rect: RectPx, pt: POINT) -> bool {
    let Some((dpi, nchittest)) = query_caption_nchittest(hwnd, rect, pt) else {
        return false;
    };
    classify_close_button_hit(rect, PointPx { x: pt.x, y: pt.y }, dpi, nchittest)
}

/// Strict hit classifier for intercepting/swallowing a Minimize (`-`) click on an occluded
/// background window without activating it.
///
/// Never matches Maximize (`□`), Close (`×`), or empty titlebar areas on windows that
/// implement native `WM_NCHITTEST` (detected via `close_slot_is_htclose`).
fn classify_bg_minimize_button_hit(
    rect: RectPx,
    pt: PointPx,
    dpi: i32,
    nchittest: Option<usize>,
    close_slot_is_htclose: bool,
    has_maximize_box: bool,
) -> bool {
    let title_h = scale_dpi(42, dpi);
    if pt.y < rect.top - 4 || pt.y > rect.top + title_h || pt.x < rect.left || pt.x > rect.right {
        return false;
    }
    if let Some(hit) = nchittest {
        if hit == HTMINBUTTON as usize {
            return true;
        }
        if hit == HTCLOSE as usize || hit == HTMAXBUTTON as usize {
            return false;
        }
        if close_slot_is_htclose {
            return false;
        }
    }

    let (min_left, min_right) = if !has_maximize_box {
        (
            rect.right - scale_dpi(96, dpi),
            rect.right - scale_dpi(46, dpi),
        )
    } else {
        (
            rect.right - scale_dpi(138, dpi),
            rect.right - scale_dpi(92, dpi),
        )
    };
    pt.x >= min_left && pt.x <= min_right
}

/// Checks whether `pt` strictly hits an occluded background window's Minimize (`-`) button,
/// safe to swallow without activating the window.
fn is_on_bg_minimize_button(hwnd: HWND, rect: RectPx, pt: POINT) -> bool {
    let Some((dpi, nchittest)) = query_caption_nchittest(hwnd, rect, pt) else {
        return false;
    };
    if nchittest == Some(HTMINBUTTON as usize) {
        return true;
    }
    if nchittest == Some(HTCLOSE as usize) || nchittest == Some(HTMAXBUTTON as usize) {
        return false;
    }
    let close_probe = POINT {
        x: rect.right - scale_dpi(20, dpi),
        y: pt.y,
    };
    let close_slot_is_htclose = query_caption_nchittest(hwnd, rect, close_probe)
        .and_then(|(_, hit)| hit)
        == Some(HTCLOSE as usize);
    let has_maximize_box =
        unsafe { (GetWindowLongPtrW(hwnd, GWL_STYLE) as u32 & WS_MAXIMIZEBOX.0) != 0 };
    classify_bg_minimize_button_hit(
        rect,
        PointPx { x: pt.x, y: pt.y },
        dpi,
        nchittest,
        close_slot_is_htclose,
        has_maximize_box,
    )
}

/// Checks whether `pt` lies on the target window's Minimize button (`—`),
/// supporting both standard Win32 (`WM_NCHITTEST == HTMINBUTTON`) and custom-chrome
/// titlebars (Edge, Electron, WeChat, CEF/LoL, UWP) via DPI-accurate caption geometry.
fn is_on_minimize_button(hwnd: HWND, rect: RectPx, pt: POINT) -> bool {
    let Some((dpi, nchittest)) = query_caption_nchittest(hwnd, rect, pt) else {
        return false;
    };
    let has_maximize_box =
        unsafe { (GetWindowLongPtrW(hwnd, GWL_STYLE) as u32 & WS_MAXIMIZEBOX.0) != 0 };
    classify_minimize_button_hit(
        rect,
        PointPx { x: pt.x, y: pt.y },
        dpi,
        nchittest,
        has_maximize_box,
    )
}

fn is_in_titlebar_right_strip(hwnd: HWND, rect: RectPx, pt: POINT) -> bool {
    let dpi = effective_dpi_for_window(hwnd);
    let title_h = scale_dpi(48, dpi);
    let strip_w = scale_dpi(160, dpi);
    pt.y >= rect.top - 4
        && pt.y <= rect.top + title_h
        && pt.x >= rect.right - strip_w
        && pt.x <= rect.right
}

/// Tracks the window whose top-right caption strip received the most recent `WM_LBUTTONDOWN`
/// so drag/selection releases near the top-right buttons never trigger false `PreHoldFrame`s.
static LAST_CAPTION_MOUSE_DOWN: Mutex<Option<(isize, Instant)>> = Mutex::new(None);
const CAPTION_CLICK_MAX_DURATION: Duration = Duration::from_millis(2000);

struct PendingBgMinimize {
    tx: Sender<AppCommand>,
    key: isize,
    rect: RectPx,
    upper_key: isize,
    down_at: Instant,
}

/// Tracks a swallowed `WM_LBUTTONDOWN` on an occluded background window's Minimize (`-`)
/// button so releasing on `-` minimizes the window in-place via `SW_SHOWMINNOACTIVE`
/// without ever bringing it in front of the foreground window.
static PENDING_BG_MINIMIZE: Mutex<Option<PendingBgMinimize>> = Mutex::new(None);

/// Preserves the pre-minimize upper occluding HWND for up to 500ms so `handle_minimize_start`
/// keeps the overlay strictly below the foreground window even after `ShowWindowAsync`
/// changes the minimized window's Z-order.
static LAST_BG_MINIMIZE_ANCHOR: Mutex<Option<(isize, isize, Instant)>> = Mutex::new(None);
const BG_MINIMIZE_ANCHOR_TTL: Duration = Duration::from_millis(500);

fn set_pending_bg_minimize(pending: Option<PendingBgMinimize>) {
    if let Ok(mut guard) = PENDING_BG_MINIMIZE.lock() {
        *guard = pending;
    }
}

fn take_pending_bg_minimize() -> Option<PendingBgMinimize> {
    PENDING_BG_MINIMIZE.lock().ok().and_then(|mut g| g.take())
}

fn record_bg_minimize_anchor(hwnd_key: isize, upper_key: isize) {
    if let Ok(mut guard) = LAST_BG_MINIMIZE_ANCHOR.lock() {
        *guard = Some((hwnd_key, upper_key, Instant::now()));
    }
}

fn take_recent_bg_minimize_anchor(hwnd_key: isize) -> Option<HWND> {
    let mut guard = LAST_BG_MINIMIZE_ANCHOR.lock().ok()?;
    let (saved_key, upper_key, recorded_at) = (*guard)?;
    if saved_key == hwnd_key && recorded_at.elapsed() <= BG_MINIMIZE_ANCHOR_TTL {
        guard.take();
        let upper = HWND(upper_key as *mut c_void);
        if !upper.is_invalid() {
            return Some(upper);
        }
    } else if recorded_at.elapsed() > BG_MINIMIZE_ANCHOR_TTL {
        guard.take();
    }
    None
}

fn record_caption_mouse_down(hwnd_key: Option<isize>) {
    if let Ok(mut guard) = LAST_CAPTION_MOUSE_DOWN.lock() {
        *guard = hwnd_key.map(|k| (k, Instant::now()));
    }
}

fn take_matching_caption_mouse_down(hwnd_key: isize) -> bool {
    let Ok(mut guard) = LAST_CAPTION_MOUSE_DOWN.lock() else {
        return false;
    };
    let Some((down_key, down_at)) = guard.take() else {
        return false;
    };
    down_key == hwnd_key && down_at.elapsed() <= CAPTION_CLICK_MAX_DURATION
}

fn point_near_rect(rect: RectPx, pt: POINT) -> bool {
    pt.x >= rect.left && pt.x <= rect.right && pt.y >= rect.top - 4 && pt.y <= rect.bottom
}

fn point_root_window(pt: POINT) -> Option<HWND> {
    unsafe {
        let child = WindowFromPoint(pt);
        if child.is_invalid() {
            return None;
        }
        let root = GetAncestor(child, GA_ROOT);
        let hwnd = if root.is_invalid() { child } else { root };
        if hwnd.is_invalid()
            || !IsWindow(hwnd).as_bool()
            || !is_visible(hwnd)
            || is_iconic(hwnd)
            || is_ignored_class(&window_class(hwnd))
        {
            return None;
        }
        Some(hwnd)
    }
}

struct ForegroundHoldTarget {
    tx: Sender<AppCommand>,
    taskbar: Arc<TaskbarLocator>,
    hwnd: HWND,
    key: isize,
    rect: RectPx,
    process_name: String,
    title: String,
    other_windows: Vec<(String, String)>,
    has_iconic_other: bool,
    min_enabled: bool,
    close_enabled: bool,
}

struct HoldTargetLookup {
    target: Option<ForegroundHoldTarget>,
    raw_fg: isize,
    used_fallback: bool,
}

/// Returns `(minimize_prehold_enabled, close_prehold_enabled)` for the active config.
fn hold_capture_flags(shared: &TrackerShared) -> (bool, bool) {
    let (enabled, min_enabled, close_enabled, skip_fullscreen) = {
        let cfg = config_read(&shared.config);
        (
            cfg.general.enabled,
            cfg.minimize.enabled,
            cfg.close.enabled,
            cfg.general.skip_fullscreen_apps,
        )
    };
    if !enabled || (skip_fullscreen && is_fullscreen_app_active()) {
        (false, false)
    } else {
        (min_enabled, close_enabled)
    }
}

fn build_hold_target(
    shared: &mut TrackerShared,
    hwnd: HWND,
    key: isize,
    include_other_windows: bool,
    min_enabled: bool,
    close_enabled: bool,
) -> Option<ForegroundHoldTarget> {
    if !ensure_tracked(shared, hwnd, key) {
        return None;
    }

    let rect = match get_window_extended_rect(hwnd) {
        Some(r) if rect_is_usable(r) => {
            if let Some(info) = shared.windows.get_mut(&key) {
                info.last_rect = r;
            }
            r
        }
        _ => shared.windows.get(&key).map(|i| i.last_rect)?,
    };
    if !rect_is_usable(rect) {
        return None;
    }

    let mut has_iconic_other = false;
    let other_windows = if include_other_windows {
        shared
            .windows
            .iter()
            .filter(|(&k, _)| k != key)
            .map(|(&k, info)| {
                let h = HWND(k as *mut c_void);
                if unsafe { IsIconic(h).as_bool() } {
                    has_iconic_other = true;
                }
                (info.process_name.clone(), info.title.clone())
            })
            .collect()
    } else {
        Vec::new()
    };

    let info = shared.windows.get(&key)?;
    Some(ForegroundHoldTarget {
        tx: shared.tx.clone(),
        taskbar: Arc::clone(&shared.taskbar),
        hwnd,
        key,
        rect,
        process_name: info.process_name.clone(),
        title: info.title.clone(),
        other_windows,
        has_iconic_other,
        min_enabled,
        close_enabled,
    })
}

fn resolve_point_window_for_hold(pt: POINT) -> Option<ForegroundHoldTarget> {
    let hwnd = point_root_window(pt)?;
    let mut guard = state_lock();
    let shared = guard.as_mut()?;
    let (min_enabled, close_enabled) = hold_capture_flags(shared);
    if !min_enabled && !close_enabled {
        return None;
    }
    build_hold_target(shared, hwnd, hwnd_key(hwnd), false, min_enabled, close_enabled)
}

fn resolve_foreground_for_hold(
    include_other_windows: bool,
    allow_last_fg_fallback: bool,
) -> HoldTargetLookup {
    let live_fg = unsafe { GetForegroundWindow() };
    let raw_fg = live_fg.0 as isize;
    let live_is_shell_or_invalid = live_fg.is_invalid()
        || !unsafe { IsWindow(live_fg).as_bool() }
        || is_ignored_class(&window_class(live_fg));

    let mut guard = state_lock();
    let Some(shared) = guard.as_mut() else {
        return HoldTargetLookup {
            target: None,
            raw_fg,
            used_fallback: false,
        };
    };

    let (min_enabled, close_enabled) = hold_capture_flags(shared);
    if !min_enabled && !close_enabled {
        return HoldTargetLookup {
            target: None,
            raw_fg,
            used_fallback: false,
        };
    }

    let mut used_fallback = false;
    let (fg, key) = if !live_is_shell_or_invalid {
        if is_iconic(live_fg) || !is_visible(live_fg) {
            return HoldTargetLookup {
                target: None,
                raw_fg,
                used_fallback: false,
            };
        }
        let live_key = hwnd_key(live_fg);
        if !ensure_tracked(shared, live_fg, live_key) {
            return HoldTargetLookup {
                target: None,
                raw_fg,
                used_fallback: false,
            };
        }
        shared.last_eligible_fg = Some(live_key);
        (live_fg, live_key)
    } else if allow_last_fg_fallback {
        let Some(last_key) = shared.last_eligible_fg else {
            return HoldTargetLookup {
                target: None,
                raw_fg,
                used_fallback: false,
            };
        };
        let candidate = HWND(last_key as *mut c_void);
        if candidate.is_invalid()
            || !unsafe { IsWindow(candidate).as_bool() }
            || !is_visible(candidate)
            || is_iconic(candidate)
        {
            return HoldTargetLookup {
                target: None,
                raw_fg,
                used_fallback: false,
            };
        }
        let cfg_eligible = {
            let cfg = config_read(&shared.config);
            is_eligible_window(candidate, &cfg, shared.own_pid)
        };
        if !cfg_eligible || !ensure_tracked(shared, candidate, last_key) {
            return HoldTargetLookup {
                target: None,
                raw_fg,
                used_fallback: false,
            };
        }
        used_fallback = true;
        (candidate, last_key)
    } else {
        return HoldTargetLookup {
            target: None,
            raw_fg,
            used_fallback: false,
        };
    };

    let target = build_hold_target(
        shared,
        fg,
        key,
        include_other_windows,
        min_enabled,
        close_enabled,
    );
    HoldTargetLookup {
        target,
        raw_fg,
        used_fallback,
    }
}

fn get_eligible_foreground_for_hold(
    include_other_windows: bool,
    allow_last_fg_fallback: bool,
) -> Option<ForegroundHoldTarget> {
    resolve_foreground_for_hold(include_other_windows, allow_last_fg_fallback).target
}

fn trigger_pre_hold_and_wait_below(
    tx: Sender<AppCommand>,
    hwnd_key: isize,
    rect: RectPx,
    below_upper: Option<HWND>,
) {
    crate::show_overlay_for_animation_below(below_upper);
    let (ack_tx, ack_rx) = bounded::<()>(1);
    if tx
        .send(AppCommand::PreHoldFrame {
            hwnd: hwnd_key,
            rect,
            allow_occluded: below_upper.is_some(),
            ack: ack_tx,
        })
        .is_ok()
    {
        // Wait briefly (max 45ms) for GPU thread to commit & DwmFlush the hold
        // frame BEFORE releasing the click to the target app -> guarantees ZERO blank flash!
        let wait_start = Instant::now();
        let ack_ok = ack_rx.recv_timeout(PRE_HOLD_WAIT_TIMEOUT).is_ok();
        if crate::is_trace_active() {
            let wait_ms = wait_start.elapsed().as_secs_f64() * 1000.0;
            crate::trace_log(&format!(
                "PreHoldWait hwnd={hwnd_key:#x} ack_ok={ack_ok} wait_ms={wait_ms:.2}"
            ));
        }
    } else if crate::is_trace_active() {
        crate::trace_log(&format!(
            "PreHoldWait hwnd={hwnd_key:#x} ack_ok=false wait_ms=0.00"
        ));
    }
}

fn trigger_pre_hold_and_wait(tx: Sender<AppCommand>, hwnd_key: isize, rect: RectPx) {
    trigger_pre_hold_and_wait_below(tx, hwnd_key, rect, None);
}

/// Decide whether a taskbar click should pre-hold the current foreground window.
/// Never pre-holds `MatchesOtherButton`, and refuses `Unknown` when another tracked
/// window is already iconic (e.g. Electron/localized apps like T3 Code restoring from
/// taskbar) or when an animation burst is in progress.
fn should_prehold_on_taskbar_click(
    cls: TaskbarClickMatch,
    min_enabled: bool,
    has_iconic_other: bool,
    anim_active: bool,
) -> bool {
    if !min_enabled {
        return false;
    }
    match cls {
        TaskbarClickMatch::MatchesForeground => !anim_active,
        TaskbarClickMatch::MatchesOtherButton => false,
        TaskbarClickMatch::Unknown => !has_iconic_other && !anim_active,
    }
}

unsafe extern "system" fn low_level_mouse_proc(
    code: i32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if code >= 0 {
        let msg = wparam.0 as u32;
        if msg == WM_MOUSEMOVE {
            let info = &*(lparam.0 as *const MSLLHOOKSTRUCT);
            maybe_prewarm_on_mouse_move(info.pt);
        } else if msg == WM_LBUTTONDOWN || msg == WM_LBUTTONUP {
            let info = &*(lparam.0 as *const MSLLHOOKSTRUCT);
            let pt = info.pt;
            let in_taskbar = point_in_taskbar(pt);
            let lookup =
                resolve_foreground_for_hold(msg == WM_LBUTTONUP && in_taskbar, in_taskbar);
            let resolved_fg = lookup.target.as_ref().map_or(0, |t| t.key);

            if msg == WM_LBUTTONDOWN {
                set_pending_bg_minimize(None);
                let pt_target_opt = if !in_taskbar {
                    resolve_point_window_for_hold(pt)
                } else {
                    None
                };

                // If the user presses the Minimize (`-`) button of a background window that is
                // currently occluded behind an upper window (e.g. Clash Verge above T3 Code),
                // swallow the click so Windows never activates/raises the background window,
                // pre-capture an isolated snapshot while the button is held, and minimize via
                // `SW_SHOWMINNOACTIVE` strictly behind the foreground window on MouseUp.
                if let Some(ref pt_target) = pt_target_opt {
                    if pt_target.min_enabled
                        && is_in_titlebar_right_strip(pt_target.hwnd, pt_target.rect, pt)
                        && (GetWindowLongPtrW(pt_target.hwnd, GWL_STYLE) as u32 & WS_MINIMIZEBOX.0)
                            != 0
                    {
                        if let Some(upper_hwnd) =
                            crate::capture::dxgi_dup::find_lowest_occluding_upper_window(
                                pt_target.key,
                                pt_target.rect,
                                crate::current_overlay_hwnd(),
                            )
                        {
                            if is_on_bg_minimize_button(pt_target.hwnd, pt_target.rect, pt) {
                                record_caption_mouse_down(None);
                                set_pending_bg_minimize(Some(PendingBgMinimize {
                                    tx: pt_target.tx.clone(),
                                    key: pt_target.key,
                                    rect: pt_target.rect,
                                    upper_key: upper_hwnd.0 as isize,
                                    down_at: Instant::now(),
                                }));
                                let _ = pt_target.tx.send(AppCommand::PreWarmOverlay);
                                if !ANIMATION_ACTIVE.load(Ordering::Relaxed) {
                                    let _ = pt_target.tx.send(AppCommand::CaptureIsolatedSnapshot {
                                        hwnd: pt_target.key,
                                        rect: pt_target.rect,
                                    });
                                }
                                if crate::is_trace_active() {
                                    crate::trace_log(&format!(
                                        "BgMinimizeDown hwnd={:#x} upper={:#x} pt=({},{})",
                                        pt_target.key,
                                        upper_hwnd.0 as isize,
                                        pt.x,
                                        pt.y
                                    ));
                                }
                                return LRESULT(1);
                            }
                        }
                    }
                }

                let warm_target = if in_taskbar {
                    lookup.target
                } else if let Some(pt_target) = pt_target_opt {
                    if is_in_titlebar_right_strip(pt_target.hwnd, pt_target.rect, pt) {
                        Some(pt_target)
                    } else {
                        lookup.target.filter(|fg| {
                            fg.key == pt_target.key
                                && is_in_titlebar_right_strip(fg.hwnd, fg.rect, pt)
                        })
                    }
                } else {
                    lookup
                        .target
                        .filter(|fg| is_in_titlebar_right_strip(fg.hwnd, fg.rect, pt))
                };
                let warm_fg = warm_target.as_ref().map_or(resolved_fg, |t| t.key);
                if crate::is_trace_active() {
                    crate::trace_log(&format!(
                        "MouseDown pt=({},{}) in_taskbar={} fg={:#x} resolved_fg={:#x} warm_fg={:#x} used_fallback={}",
                        pt.x, pt.y, in_taskbar, lookup.raw_fg, resolved_fg, warm_fg, lookup.used_fallback
                    ));
                }
                if let Some(target) = warm_target {
                    record_caption_mouse_down(if in_taskbar { None } else { Some(target.key) });
                    // Pre-warm overlay buffers (expand from 1x1 idle shrink if needed) and refresh
                    // VRAM snapshot immediately on MouseDown so MouseUp PreHold takes <0.5ms.
                    let _ = target.tx.send(AppCommand::PreWarmOverlay);
                    if !ANIMATION_ACTIVE.load(Ordering::Relaxed) {
                        let _ = target.tx.send(AppCommand::RefreshSnapshot {
                            hwnd: target.key,
                            rect: target.rect,
                        });
                    }
                } else {
                    record_caption_mouse_down(None);
                    if in_taskbar {
                        // Desktop or minimized-app restore click from taskbar: still wake overlay &
                        // capturer on MouseDown so cold-wake never blocks Frame 0.
                        send_prewarm_cmd();
                    }
                }
            } else if msg == WM_LBUTTONUP {
                if let Some(bg) = take_pending_bg_minimize() {
                    let bg_hwnd = HWND(bg.key as *mut c_void);
                    let still_on_btn = !in_taskbar
                        && bg.down_at.elapsed() <= CAPTION_CLICK_MAX_DURATION
                        && !bg_hwnd.is_invalid()
                        && IsWindow(bg_hwnd).as_bool()
                        && !IsIconic(bg_hwnd).as_bool()
                        && point_root_window(pt) == Some(bg_hwnd)
                        && is_on_bg_minimize_button(bg_hwnd, bg.rect, pt);
                    if still_on_btn {
                        let upper_hwnd =
                            crate::capture::dxgi_dup::find_lowest_occluding_upper_window(
                                bg.key,
                                bg.rect,
                                crate::current_overlay_hwnd(),
                            )
                            .unwrap_or(HWND(bg.upper_key as *mut c_void));
                        record_bg_minimize_anchor(bg.key, upper_hwnd.0 as isize);
                        if crate::is_trace_active() {
                            crate::trace_log(&format!(
                                "BgMinimizeUp hwnd={:#x} upper={:#x} pt=({},{})",
                                bg.key,
                                upper_hwnd.0 as isize,
                                pt.x,
                                pt.y
                            ));
                        }
                        trigger_pre_hold_and_wait_below(
                            bg.tx,
                            bg.key,
                            bg.rect,
                            Some(upper_hwnd),
                        );
                        let _ = ShowWindowAsync(bg_hwnd, SW_SHOWMINNOACTIVE);
                    }
                    return LRESULT(1);
                }

                let target = if !in_taskbar
                    && lookup
                        .target
                        .as_ref()
                        .map_or(true, |t| !point_near_rect(t.rect, pt))
                {
                    resolve_point_window_for_hold(pt).or(lookup.target)
                } else {
                    lookup.target
                };
                let effective_fg = target.as_ref().map_or(0, |t| t.key);

                if let Some(target) = target {
                    // Pre-commit pixel-identical Hold Frame right before the click reaches the app
                    // for Minimize (`—`), Close (`×`), or minimizing the active taskbar button.
                    let pt_px = PointPx { x: pt.x, y: pt.y };
                    let caption_down_ok =
                        !in_taskbar && take_matching_caption_mouse_down(target.key);
                    let hit_min_btn = caption_down_ok
                        && target.min_enabled
                        && is_on_minimize_button(target.hwnd, target.rect, pt);
                    let hit_close_btn = caption_down_ok
                        && !hit_min_btn
                        && target.close_enabled
                        && is_on_close_button(target.hwnd, target.rect, pt);
                    let mut taskbar_class: Option<TaskbarClickMatch> = None;
                    let hit_taskbar_hold = if !hit_min_btn && !hit_close_btn && in_taskbar {
                        let cls = target.taskbar.classify_taskbar_click(
                            pt_px,
                            &target.process_name,
                            &target.title,
                            &target.other_windows,
                        );
                        taskbar_class = Some(cls);
                        should_prehold_on_taskbar_click(
                            cls,
                            target.min_enabled,
                            target.has_iconic_other,
                            ANIMATION_ACTIVE.load(Ordering::Relaxed),
                        )
                    } else {
                        false
                    };
                    let will_pre_hold = hit_min_btn || hit_close_btn || hit_taskbar_hold;

                    if crate::is_trace_active() {
                        let cls_str = taskbar_class
                            .map_or_else(|| "None".to_string(), |c| format!("{c:?}"));
                        crate::trace_log(&format!(
                            "MouseUp pt=({},{}) in_taskbar={} fg={:#x} resolved_fg={:#x} used_fallback={} hit_min_btn={} hit_close_btn={} taskbar_class={} will_pre_hold={}",
                            pt.x, pt.y, in_taskbar, lookup.raw_fg, effective_fg, lookup.used_fallback, hit_min_btn, hit_close_btn, cls_str, will_pre_hold
                        ));
                    }

                    if will_pre_hold {
                        trigger_pre_hold_and_wait(target.tx, target.key, target.rect);
                    }
                } else if crate::is_trace_active() {
                    crate::trace_log(&format!(
                        "MouseUp pt=({},{}) in_taskbar={} fg={:#x} resolved_fg=0x0 used_fallback={} hit_min_btn=false hit_close_btn=false taskbar_class=None will_pre_hold=false",
                        pt.x, pt.y, in_taskbar, lookup.raw_fg, lookup.used_fallback
                    ));
                }
            }
        }
    }
    CallNextHookEx(HHOOK::default(), code, wparam, lparam)
}

unsafe extern "system" fn low_level_keyboard_proc(
    code: i32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if code >= 0 && wparam.0 as u32 == WM_KEYDOWN {
        let kb = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
        let vk = kb.vkCode;
        if vk == VK_LWIN.0 as u32
            || vk == VK_RWIN.0 as u32
            || vk == VK_LMENU.0 as u32
            || vk == VK_RMENU.0 as u32
        {
            if !ANIMATION_ACTIVE.load(Ordering::Relaxed) && try_take_prewarm_slot(450) {
                send_prewarm_cmd();
            }
        } else if vk == VK_DOWN.0 as u32 {
            let win_down = (GetAsyncKeyState(VK_LWIN.0 as i32) as u16 & 0x8000) != 0
                || (GetAsyncKeyState(VK_RWIN.0 as i32) as u16 & 0x8000) != 0;
            if win_down {
                if let Some(target) = get_eligible_foreground_for_hold(false, false) {
                    // Win+Down minimizes only when window is not maximized.
                    if target.min_enabled && !IsZoomed(target.hwnd).as_bool() {
                        trigger_pre_hold_and_wait(target.tx, target.key, target.rect);
                    }
                }
            }
        }
    }
    CallNextHookEx(HHOOK::default(), code, wparam, lparam)
}

// ---------------------------------------------------------------------------
// WindowTracker
// ---------------------------------------------------------------------------

/// Owns the WinEvent hooks, zero-injection pre-hold input hooks, and tracked-window map.
pub struct WindowTracker {
    hooks: Vec<HWINEVENTHOOK>,
    mouse_hook: HHOOK,
    kb_hook: HHOOK,
}

const MAX_EXTRA_REFRESH_WINDOWS: usize = 3;

fn is_dwm_cloaked(hwnd: HWND) -> bool {
    let mut cloaked: u32 = 0;
    let ok = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            &mut cloaked as *mut u32 as *mut c_void,
            size_of::<u32>() as u32,
        )
    }
    .is_ok();
    ok && cloaked != 0
}

fn rects_intersect(a: RectPx, b: RectPx) -> bool {
    a.left < b.right && a.right > b.left && a.top < b.bottom && a.bottom > b.top
}

struct VisibleWindowScan<'a> {
    config: &'a AppConfig,
    own_pid: u32,
    foreground_key: isize,
    occluders: Vec<RectPx>,
    next_z_rank: u32,
    z_ranked: Vec<(HWND, isize, RectPx, u32)>,
    candidates: Vec<(HWND, isize, RectPx)>,
}

unsafe extern "system" fn visible_window_enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let scan = &mut *(lparam.0 as *mut VisibleWindowScan<'_>);
    if hwnd.is_invalid() || !IsWindow(hwnd).as_bool() || !IsWindowVisible(hwnd).as_bool() {
        return BOOL(1);
    }
    if IsIconic(hwnd).as_bool() {
        return BOOL(1);
    }

    let mut pid = 0u32;
    GetWindowThreadProcessId(hwnd, Some(&mut pid));
    if pid == 0 || pid == scan.own_pid {
        return BOOL(1);
    }

    let style = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;
    if style & WS_CHILD.0 != 0 {
        return BOOL(1);
    }

    let ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
    if (ex_style & (WS_EX_TOOLWINDOW.0 | WS_EX_NOACTIVATE.0)) != 0
        && ex_style & WS_EX_APPWINDOW.0 == 0
    {
        return BOOL(1);
    }

    let class_name = window_class(hwnd);
    if is_ignored_class(&class_name) {
        return BOOL(1);
    }

    if is_dwm_cloaked(hwnd) {
        return BOOL(1);
    }

    let key = hwnd_key(hwnd);
    if crate::window_cloak::is_concealed(key) || crate::window_cloak::is_window_cloaked(key) {
        return BOOL(1);
    }

    let Some(rect) = get_window_extended_rect(hwnd) else {
        return BOOL(1);
    };
    if !rect_is_usable(rect) {
        return BOOL(1);
    }

    let process_name = get_process_name(pid);
    if scan.config.is_process_excluded(&process_name) {
        return BOOL(1);
    }

    // Record desktop Z-order rank (0 = frontmost) for every visible eligible window,
    // including occluded background windows.
    let z_rank = scan.next_z_rank;
    scan.next_z_rank = scan.next_z_rank.saturating_add(1);
    scan.z_ranked.push((hwnd, key, rect, z_rank));

    let occluded = scan.occluders.iter().any(|&occ| rects_intersect(rect, occ));
    scan.occluders.push(rect);

    if !occluded
        && key != scan.foreground_key
        && scan.candidates.len() < MAX_EXTRA_REFRESH_WINDOWS
    {
        scan.candidates.push((hwnd, key, rect));
    }

    BOOL(1)
}

impl WindowTracker {
    /// Installs the WinEvent hooks on the calling (UI) thread and seeds the tracker with
    /// every eligible top-level window that is already open.
    pub fn install(
        tx: Sender<AppCommand>,
        config: Arc<RwLock<AppConfig>>,
        taskbar: Arc<TaskbarLocator>,
    ) -> windows::core::Result<Self> {
        let own_pid = unsafe { GetCurrentProcessId() };

        {
            let mut slot = state_lock();
            *slot = Some(TrackerShared {
                tx,
                config,
                taskbar,
                own_pid,
                windows: HashMap::new(),
                last_eligible_fg: None,
            });
        }

        // Ranges: minimize start/end, foreground, move-size end, object destroy..hide.
        let ranges: [(u32, u32); 4] = [
            (EVENT_SYSTEM_MINIMIZESTART, EVENT_SYSTEM_MINIMIZEEND),
            (EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND),
            (EVENT_SYSTEM_MOVESIZEEND, EVENT_SYSTEM_MOVESIZEEND),
            (EVENT_OBJECT_DESTROY, EVENT_OBJECT_HIDE),
        ];

        let mut hooks = Vec::with_capacity(ranges.len());
        for (event_min, event_max) in ranges {
            let hook = unsafe {
                SetWinEventHook(
                    event_min,
                    event_max,
                    None::<&HMODULE>,
                    Some(win_event_proc),
                    0,
                    0,
                    WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
                )
            };
            if hook.is_invalid() {
                for installed in hooks.drain(..) {
                    unsafe {
                        let _ = UnhookWinEvent(installed);
                    }
                }
                *state_lock() = None;
                return Err(windows::core::Error::from_win32());
            }
            hooks.push(hook);
        }

        // Best-effort low-level input hooks (zero DLL injection, runs strictly in our UI thread)
        // to pre-hold the window frame right before a minimize click/shortcut lands.
        let mouse_hook = unsafe {
            SetWindowsHookExW(WH_MOUSE_LL, Some(low_level_mouse_proc), None, 0)
                .unwrap_or_default()
        };
        let kb_hook = unsafe {
            SetWindowsHookExW(WH_KEYBOARD_LL, Some(low_level_keyboard_proc), None, 0)
                .unwrap_or_default()
        };

        // Seed with windows that already exist (Edge, Explorer, Electron apps, ...).
        let mut initial_z_rank: u32 = 0;
        unsafe {
            let _ = EnumWindows(
                Some(enum_windows_proc),
                LPARAM(&mut initial_z_rank as *mut u32 as isize),
            );
        }

        Ok(Self {
            hooks,
            mouse_hook,
            kb_hook,
        })
    }

    /// Periodic (~300 ms) refresh of the foreground window, Z-order ranks for all
    /// visible eligible top-level windows, and up to 3 additional unoccluded windows'
    /// GPU snapshots (without cancelling any active pre-hold), plus watchdog sweep
    /// to ensure no concealed window stays stuck.
    pub fn tick_snapshot_refresh(&self) {
        crate::window_cloak::sweep_stale_restores(Duration::from_millis(1800));

        // Pause periodic 300ms snapshot polling once user input has been idle >= 15s,
        // letting the GPU thread release DesktopCapturer + trim shared hybrid-GPU memory
        // down to baseline without being woken by taskbar clock / background repaints.
        if is_user_input_idle(Duration::from_secs(15)) {
            return;
        }

        let foreground = unsafe { GetForegroundWindow() };
        if !foreground.is_invalid() {
            refresh_window_snapshot_only(foreground);
        }

        let (tx, config, own_pid) = {
            let guard = state_lock();
            let Some(shared) = guard.as_ref() else {
                return;
            };
            (shared.tx.clone(), shared.config.clone(), shared.own_pid)
        };

        let cfg_snapshot = config_read(&config).clone();
        if !cfg_snapshot.general.enabled
            || (cfg_snapshot.general.skip_fullscreen_apps && is_fullscreen_app_active())
        {
            return;
        }

        let mut scan = VisibleWindowScan {
            config: &cfg_snapshot,
            own_pid,
            foreground_key: if foreground.is_invalid() {
                0
            } else {
                hwnd_key(foreground)
            },
            occluders: Vec::with_capacity(8),
            next_z_rank: 0,
            z_ranked: Vec::with_capacity(16),
            candidates: Vec::with_capacity(MAX_EXTRA_REFRESH_WINDOWS),
        };

        unsafe {
            let _ = EnumWindows(
                Some(visible_window_enum_proc),
                LPARAM(&mut scan as *mut VisibleWindowScan<'_> as isize),
            );
        }

        if !scan.z_ranked.is_empty() {
            let mut guard = state_lock();
            if let Some(shared) = guard.as_mut() {
                for &(hwnd, key, rect, z_rank) in &scan.z_ranked {
                    match shared.windows.get_mut(&key) {
                        Some(info) => {
                            info.last_rect = rect;
                            info.z_rank = z_rank;
                        }
                        None => {
                            if let Some(mut info) = build_tracked_info(hwnd) {
                                info.z_rank = z_rank;
                                shared.windows.insert(key, info);
                            }
                        }
                    }
                }
            }
        }

        for (_, key, rect) in scan.candidates {
            let _ = tx.send(AppCommand::RefreshSnapshot { hwnd: key, rect });
        }
    }
}

impl Drop for WindowTracker {
    fn drop(&mut self) {
        if !self.mouse_hook.is_invalid() {
            unsafe {
                let _ = UnhookWindowsHookEx(self.mouse_hook);
            }
        }
        if !self.kb_hook.is_invalid() {
            unsafe {
                let _ = UnhookWindowsHookEx(self.kb_hook);
            }
        }
        for hook in self.hooks.drain(..) {
            unsafe {
                let _ = UnhookWinEvent(hook);
            }
        }
        *state_lock() = None;
    }
}

fn is_user_input_idle(threshold: Duration) -> bool {
    static INPUT_TRACKER: std::sync::Mutex<Option<(u32, Instant)>> = std::sync::Mutex::new(None);
    let mut lii = LASTINPUTINFO {
        cbSize: size_of::<LASTINPUTINFO>() as u32,
        dwTime: 0,
    };
    if unsafe { !GetLastInputInfo(&mut lii).as_bool() } {
        return false;
    }
    let now = Instant::now();
    let mut guard = INPUT_TRACKER.lock().unwrap_or_else(|e| e.into_inner());
    match *guard {
        Some((prev_tick, last_changed)) if prev_tick == lii.dwTime => {
            now.saturating_duration_since(last_changed) >= threshold
        }
        _ => {
            *guard = Some((lii.dwTime, now));
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::UI::WindowsAndMessaging::{HTCAPTION, HTCLIENT};

    #[test]
    fn classify_win32_nchittest_precedence() {
        let rect = RectPx::new(100, 100, 1500, 1000);
        // Inside Close / Max geometry, explicit HTMINBUTTON still wins.
        assert!(classify_minimize_button_hit(
            rect,
            PointPx {
                x: rect.right - 20,
                y: rect.top + 20,
            },
            192,
            Some(HTMINBUTTON as usize),
            true,
        ));
        // Inside Minimize geometry band, explicit HTMAXBUTTON / HTCLOSE must reject.
        assert!(!classify_minimize_button_hit(
            rect,
            PointPx {
                x: rect.right - 220,
                y: rect.top + 20,
            },
            192,
            Some(HTMAXBUTTON as usize),
            true,
        ));
        assert!(!classify_minimize_button_hit(
            rect,
            PointPx {
                x: rect.right - 220,
                y: rect.top + 20,
            },
            192,
            Some(HTCLOSE as usize),
            false,
        ));
    }

    #[test]
    fn classify_non_maximizable_two_button_app_at_192_dpi() {
        let rect = RectPx::new(200, 150, 1600, 950);
        // LoL RCLIENT (!WS_MAXIMIZEBOX, HTCLIENT, 200% DPI = 192 DPI):
        // Minimize is 2nd button from right: [right-340 .. right-56].
        assert!(classify_minimize_button_hit(
            rect,
            PointPx {
                x: rect.right - 130,
                y: rect.top + 30,
            },
            192,
            Some(HTCLIENT as usize),
            false,
        ));
        assert!(classify_minimize_button_hit(
            rect,
            PointPx {
                x: rect.right - 90,
                y: rect.top + 30,
            },
            192,
            Some(HTCLIENT as usize),
            false,
        ));
        // Close button (right - 20px) is outside [right-340 .. right-56].
        assert!(!classify_minimize_button_hit(
            rect,
            PointPx {
                x: rect.right - 20,
                y: rect.top + 30,
            },
            192,
            Some(HTCLIENT as usize),
            false,
        ));
    }

    #[test]
    fn classify_compact_custom_chrome_at_192_dpi() {
        let rect = RectPx::new(100, 80, 1900, 1180);
        // Compact 32-36 DIP buttons (WeChat / Electron / T3 Code) at 200% DPI:
        assert!(classify_minimize_button_hit(
            rect,
            PointPx {
                x: rect.right - 150,
                y: rect.top + 28,
            },
            192,
            Some(HTCLIENT as usize),
            true,
        ));
        assert!(classify_minimize_button_hit(
            rect,
            PointPx {
                x: rect.right - 180,
                y: rect.top + 28,
            },
            192,
            Some(HTCLIENT as usize),
            true,
        ));
        // Standard 46 DIP minimize button at 200% DPI:
        assert!(classify_minimize_button_hit(
            rect,
            PointPx {
                x: rect.right - 230,
                y: rect.top + 28,
            },
            192,
            Some(HTCLIENT as usize),
            true,
        ));
        // Close button at right - 40px:
        assert!(!classify_minimize_button_hit(
            rect,
            PointPx {
                x: rect.right - 40,
                y: rect.top + 28,
            },
            192,
            Some(HTCLIENT as usize),
            true,
        ));
        // Below titlebar height (110px > scale_dpi(46, 192) = 92px) must reject toolbar clicks:
        assert!(!classify_minimize_button_hit(
            rect,
            PointPx {
                x: rect.right - 180,
                y: rect.top + 110,
            },
            192,
            Some(HTCLIENT as usize),
            true,
        ));
        // Center of standard Maximize button (69dp = 138px from right) must NOT trigger Minimize:
        assert!(!classify_minimize_button_hit(
            rect,
            PointPx {
                x: rect.right - 138,
                y: rect.top + 28,
            },
            192,
            Some(HTCLIENT as usize),
            true,
        ));
        // Toolbar/tab buttons to the left of Minimize (160dp = 320px from right) must reject:
        assert!(!classify_minimize_button_hit(
            rect,
            PointPx {
                x: rect.right - 320,
                y: rect.top + 28,
            },
            192,
            Some(HTCLIENT as usize),
            true,
        ));
    }

    #[test]
    fn classify_96_dpi_both_maximize_modes() {
        let rect = RectPx::new(50, 50, 1050, 850);
        // 96 DPI with WS_MAXIMIZEBOX: [right-160 .. right-60]
        assert!(classify_minimize_button_hit(
            rect,
            PointPx {
                x: rect.right - 115,
                y: rect.top + 16,
            },
            96,
            Some(HTCLIENT as usize),
            true,
        ));
        assert!(!classify_minimize_button_hit(
            rect,
            PointPx {
                x: rect.right - 20,
                y: rect.top + 16,
            },
            96,
            Some(HTCLIENT as usize),
            true,
        ));
        // 96 DPI without WS_MAXIMIZEBOX: [right-170 .. right-28]
        assert!(classify_minimize_button_hit(
            rect,
            PointPx {
                x: rect.right - 65,
                y: rect.top + 16,
            },
            96,
            Some(HTCLIENT as usize),
            false,
        ));
        assert!(!classify_minimize_button_hit(
            rect,
            PointPx {
                x: rect.right - 10,
                y: rect.top + 16,
            },
            96,
            Some(HTCLIENT as usize),
            false,
        ));
    }

    #[test]
    fn classify_close_button_hit_respects_nchittest_and_custom_chrome_bounds() {
        let rect = RectPx::new(100, 100, 1500, 1000);
        // HTCLOSE always matches inside titlebar right strip.
        assert!(classify_close_button_hit(
            rect,
            PointPx {
                x: rect.right - 20,
                y: rect.top + 20,
            },
            144,
            Some(HTCLOSE as usize),
        ));
        // HTMINBUTTON / HTMAXBUTTON must never trigger Close PreHold.
        assert!(!classify_close_button_hit(
            rect,
            PointPx {
                x: rect.right - 20,
                y: rect.top + 20,
            },
            144,
            Some(HTMINBUTTON as usize),
        ));
        // Custom-chrome HTCLIENT falls back to scaled rightmost 54px caption slot.
        assert!(classify_close_button_hit(
            rect,
            PointPx {
                x: rect.right - 24,
                y: rect.top + 24,
            },
            144,
            Some(HTCLIENT as usize),
        ));
        assert!(!classify_close_button_hit(
            rect,
            PointPx {
                x: rect.right - 120,
                y: rect.top + 24,
            },
            144,
            Some(HTCLIENT as usize),
        ));
    }

    #[test]
    fn taskbar_prehold_skips_unknown_when_iconic_window_or_animation_active() {
        assert!(should_prehold_on_taskbar_click(
            TaskbarClickMatch::MatchesForeground,
            true,
            true,
            false
        ));
        assert!(!should_prehold_on_taskbar_click(
            TaskbarClickMatch::MatchesForeground,
            true,
            false,
            true
        ));
        assert!(!should_prehold_on_taskbar_click(
            TaskbarClickMatch::MatchesOtherButton,
            true,
            false,
            false
        ));
        assert!(should_prehold_on_taskbar_click(
            TaskbarClickMatch::Unknown,
            true,
            false,
            false
        ));
        assert!(!should_prehold_on_taskbar_click(
            TaskbarClickMatch::Unknown,
            true,
            true,
            false
        ));
        assert!(!should_prehold_on_taskbar_click(
            TaskbarClickMatch::Unknown,
            true,
            false,
            true
        ));
    }

    #[test]
    fn classify_bg_minimize_button_hit_respects_nchittest_and_avoids_maximize_or_caption() {
        let rect = RectPx::new(0, 0, 2560, 1536);
        let dpi = 192; // 200% DPI (1dp = 2px)

        // Native / Win11 titleBarOverlay apps (T3 Code, Clash Verge, Edge):
        // HTMINBUTTON always matches; HTMAXBUTTON / HTCLOSE always reject;
        // HTCAPTION rejects whenever close slot returns HTCLOSE (empty titlebar left of `-`).
        assert!(classify_bg_minimize_button_hit(
            rect,
            PointPx { x: rect.right - 230, y: 36 }, // 115dp
            dpi,
            Some(HTMINBUTTON as usize),
            true,
            true,
        ));
        assert!(!classify_bg_minimize_button_hit(
            rect,
            PointPx { x: rect.right - 184, y: 36 }, // 92dp (Maximize edge)
            dpi,
            Some(HTMAXBUTTON as usize),
            true,
            true,
        ));
        assert!(!classify_bg_minimize_button_hit(
            rect,
            PointPx { x: rect.right - 230, y: 36 }, // 115dp empty titlebar on Clash Verge
            dpi,
            Some(HTCAPTION as usize),
            true,
            true,
        ));

        // Custom-chrome without native WM_NCHITTEST (Windows Terminal HTCAPTION / QQ HTCLIENT):
        // Matches strict [92dp..138dp] minimize slot and never steals Maximize (< 92dp).
        assert!(classify_bg_minimize_button_hit(
            rect,
            PointPx { x: rect.right - 230, y: 36 }, // 115dp
            dpi,
            Some(HTCAPTION as usize),
            false,
            true,
        ));
        assert!(!classify_bg_minimize_button_hit(
            rect,
            PointPx { x: rect.right - 160, y: 36 }, // 80dp (Maximize)
            dpi,
            Some(HTCAPTION as usize),
            false,
            true,
        ));
        assert!(!classify_bg_minimize_button_hit(
            rect,
            PointPx { x: rect.right - 40, y: 36 }, // 20dp (Close)
            dpi,
            Some(HTCLIENT as usize),
            false,
            true,
        ));
    }
}
