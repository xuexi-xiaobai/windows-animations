//! [Hydrogen-2] Top-level window enumeration, UWP ApplicationFrameHost unpacking, app grouping,
//! and reliable foreground activation.

use crate::config::FlowStageConfig;
use crate::types::{AppGroup, AppId, HwndKey, RectPx, WindowEntry};
use crossbeam_channel::Sender;
use std::collections::HashMap;
use std::mem::size_of;
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use windows::core::PWSTR;
use windows::Win32::Foundation::{
    BOOL, CloseHandle, ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS, FALSE, HANDLE, HMODULE, HWND,
    LPARAM, RECT, TRUE,
};
use windows::Win32::Graphics::Dwm::{
    DwmGetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS,
    DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DEFAULT, DWMWCP_DONOTROUND, DWMWCP_ROUND,
    DWMWCP_ROUNDSMALL, DWM_WINDOW_CORNER_PREFERENCE,
};
use windows::Win32::Graphics::Gdi::{
    CreateRectRgn, DeleteObject, GetMonitorInfoW, GetWindowRgn, MonitorFromWindow, COMPLEXREGION,
    HGDIOBJ, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::Storage::Packaging::Appx::GetApplicationUserModelId;
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYBD_EVENT_FLAGS,
    KEYEVENTF_KEYUP, MOUSEEVENTF_MOVE, MOUSEINPUT, VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, EnumChildWindows, EnumWindows, GetAncestor, GetClassNameW,
    GetForegroundWindow, GetWindow, GetWindowLongPtrW, GetWindowPlacement, GetWindowRect,
    GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindow,
    IsWindowVisible, IsZoomed, SetForegroundWindow, ShowWindowAsync, ASFW_ANY,
    EVENT_SYSTEM_FOREGROUND, GA_ROOT, GWL_EXSTYLE, GWL_STYLE, GW_OWNER, SW_RESTORE,
    WINDOWPLACEMENT, WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS, WS_CAPTION, WS_EX_APPWINDOW,
    WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_THICKFRAME,
};

const EXCLUDED_CLASSES: &[&str] = &[
    "Progman",
    "WorkerW",
    "Shell_TrayWnd",
    "Shell_SecondaryTrayWnd",
    "Windows.UI.Core.CoreWindow",
    "WinFlowOverlayClass",
    "FlowStageOverlayClass",
    "ApplicationManager_DesktopShellWindow",
    "TaskListThumbnailWnd",
];

struct EnumContext<'a> {
    config: &'a FlowStageConfig,
    own_overlay_hwnd: Option<HwndKey>,
    entries: Vec<WindowEntry>,
}

struct UwpChildSearch {
    host_pid: u32,
    core_pid: Option<u32>,
    fallback_pid: Option<u32>,
}

struct HandleGuard(HANDLE);

impl Drop for HandleGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

/// Ensure the true foreground window is placed at index 0 (`z_order == 0`) so
/// `WS_EX_TOPMOST` floating/utility windows enumerated earlier do not steal `z_order == 0`.
pub(crate) fn promote_foreground_entry(
    entries: &mut Vec<WindowEntry>,
    fg_hwnd: Option<HwndKey>,
) {
    if let Some(fg) = fg_hwnd {
        if let Some(pos) = entries.iter().position(|e| e.hwnd == fg) {
            if pos > 0 {
                let entry = entries.remove(pos);
                entries.insert(0, entry);
                for (i, e) in entries.iter_mut().enumerate() {
                    e.z_order = i;
                }
            }
        }
    }
}

/// Enumerate all eligible visible top-level windows in top-to-bottom Z-order,
/// unpacking UWP `ApplicationFrameHost.exe` windows and grouping by canonical `AppId`.
#[allow(dead_code)]
pub fn enumerate_app_groups(
    config: &FlowStageConfig,
    own_overlay_hwnd: Option<HwndKey>,
) -> Vec<AppGroup> {
    let mut ctx = EnumContext {
        config,
        own_overlay_hwnd,
        entries: Vec::new(),
    };

    unsafe {
        let ptr = &mut ctx as *mut EnumContext<'_> as isize;
        let _ = EnumWindows(Some(enum_top_level_proc), LPARAM(ptr));
    }

    let fg_raw = unsafe { GetForegroundWindow() };
    let fg_root = if !fg_raw.0.is_null() {
        let root = unsafe { GetAncestor(fg_raw, GA_ROOT) };
        let chosen = if !root.0.is_null() { root } else { fg_raw };
        Some(HwndKey::from_hwnd(chosen))
    } else {
        None
    };
    promote_foreground_entry(&mut ctx.entries, fg_root);

    group_windows(ctx.entries)
}

struct ResolvedWindowInfo {
    hwnd_key: HwndKey,
    pid: u32,
    app_id: AppId,
    app_name: String,
    title: String,
    exe_path: Option<String>,
    aumid: Option<String>,
    rect: RectPx,
    is_minimized: bool,
}

unsafe fn inspect_top_level_window(
    hwnd: HWND,
    config: &FlowStageConfig,
    own_overlay_hwnd: Option<HwndKey>,
) -> Option<ResolvedWindowInfo> {
    if hwnd.0.is_null() {
        return None;
    }

    let hwnd_key = HwndKey::from_hwnd(hwnd);

    if Some(hwnd_key) == own_overlay_hwnd {
        return None;
    }

    if !IsWindowVisible(hwnd).as_bool() {
        return None;
    }

    if is_window_cloaked(hwnd) {
        return None;
    }

    let class_name = get_window_class(hwnd);
    if EXCLUDED_CLASSES
        .iter()
        .any(|c| c.eq_ignore_ascii_case(&class_name))
    {
        return None;
    }

    if !is_taskbar_eligible(hwnd) {
        return None;
    }

    let is_minimized = IsIconic(hwnd).as_bool();
    let title = get_window_title(hwnd);
    let rect = get_window_bounds(hwnd, is_minimized);

    // Filter tiny <= 1px non-minimized helper windows
    if !is_minimized && (rect.width() <= 1 || rect.height() <= 1) {
        return None;
    }

    let mut host_pid = 0u32;
    GetWindowThreadProcessId(hwnd, Some(&mut host_pid));
    if host_pid == 0 {
        return None;
    }

    let host_exe_path = query_process_exe_path(host_pid);
    let host_exe_lower = host_exe_path
        .as_deref()
        .and_then(extract_file_name_lower);

    if let Some(ref host_name) = host_exe_lower {
        if config.is_process_excluded(host_name) {
            return None;
        }
    }

    let is_uwp_host = host_exe_lower.as_deref() == Some("applicationframehost.exe");

    let (pid, exe_path, aumid, uwp_title_fallback) = if is_uwp_host {
        if let Some(real_pid) = find_uwp_child_pid(hwnd, host_pid) {
            let real_exe = query_process_exe_path(real_pid);
            let real_aumid = query_process_aumid(real_pid);
            (real_pid, real_exe, real_aumid, false)
        } else if title.trim().is_empty() {
            // Suspended UWP with no child PID and no title: skip cleanly
            return None;
        } else {
            // Suspended UWP fallback using window title without attributing to ApplicationFrameHost
            (host_pid, None, None, true)
        }
    } else {
        let real_aumid = query_process_aumid(host_pid);
        (host_pid, host_exe_path, real_aumid, false)
    };

    if let Some(exe_lower) = exe_path.as_deref().and_then(extract_file_name_lower) {
        if config.is_process_excluded(&exe_lower) {
            return None;
        }
    }

    // Skip windows with empty title AND no app identity
    if title.trim().is_empty() && aumid.is_none() && exe_path.is_none() {
        return None;
    }

    let (app_id, app_name) = if uwp_title_fallback {
        let trimmed = title.trim();
        (
            AppId::new(format!("uwp-title:{}", trimmed.to_lowercase())),
            trimmed.to_string(),
        )
    } else {
        let id = build_app_id(pid, exe_path.as_deref(), aumid.as_deref());
        let name = friendly_app_name(exe_path.as_deref(), aumid.as_deref(), &title);
        (id, name)
    };

    Some(ResolvedWindowInfo {
        hwnd_key,
        pid,
        app_id,
        app_name,
        title,
        exe_path,
        aumid,
        rect,
        is_minimized,
    })
}

/// Resolve the canonical `AppId` for a given window handle (e.g., from `EVENT_SYSTEM_FOREGROUND`),
/// resolving its root top-level ancestor and applying the same eligibility, exclusion, and UWP
/// `ApplicationFrameHost.exe` unpacking logic as [`enumerate_app_groups`].
#[allow(dead_code)]
pub fn resolve_app_id_for_hwnd(
    hwnd: HWND,
    config: &FlowStageConfig,
    own_overlay_hwnd: Option<HwndKey>,
) -> Option<AppId> {
    if hwnd.0.is_null() {
        return None;
    }
    unsafe {
        let root = GetAncestor(hwnd, GA_ROOT);
        let target = if !root.0.is_null() { root } else { hwnd };
        if target.0.is_null() {
            return None;
        }
        inspect_top_level_window(target, config, own_overlay_hwnd).map(|info| info.app_id)
    }
}

unsafe extern "system" fn enum_top_level_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let ctx = &mut *(lparam.0 as *mut EnumContext<'_>);
    let Some(info) = inspect_top_level_window(hwnd, ctx.config, ctx.own_overlay_hwnd) else {
        return TRUE;
    };

    let is_maximized = IsZoomed(hwnd).as_bool();
    let (corner_radius_dp, has_custom_shape) = detect_window_shape(hwnd, is_maximized, info.rect);
    let z_order = ctx.entries.len();
    ctx.entries.push(WindowEntry {
        hwnd: info.hwnd_key,
        pid: info.pid,
        app_id: info.app_id,
        app_name: info.app_name,
        title: info.title,
        exe_path: info.exe_path,
        aumid: info.aumid,
        rect: info.rect,
        is_minimized: info.is_minimized,
        is_maximized,
        corner_radius_dp,
        has_custom_shape,
        z_order,
    });

    TRUE
}

/// Group flat window entries by `app_id`, sorting each group's windows by ascending `z_order`
/// and sorting groups by their topmost window's `z_order` ascending.
pub fn group_windows(entries: Vec<WindowEntry>) -> Vec<AppGroup> {
    let mut grouped: HashMap<AppId, Vec<WindowEntry>> = HashMap::new();
    for entry in entries {
        grouped
            .entry(entry.app_id.clone())
            .or_default()
            .push(entry);
    }

    let mut groups: Vec<AppGroup> = grouped
        .into_iter()
        .filter_map(|(app_id, mut windows)| {
            if windows.is_empty() {
                return None;
            }
            windows.sort_by_key(|w| w.z_order);
            let primary = &windows[0];
            let primary_hwnd = primary.hwnd;
            let app_name = primary.app_name.clone();
            let exe_path = primary
                .exe_path
                .clone()
                .or_else(|| windows.iter().find_map(|w| w.exe_path.clone()));
            let aumid = primary
                .aumid
                .clone()
                .or_else(|| windows.iter().find_map(|w| w.aumid.clone()));

            Some(AppGroup {
                app_id,
                app_name,
                exe_path,
                aumid,
                primary_hwnd,
                windows,
            })
        })
        .collect();

    groups.sort_by_key(|g| g.windows[0].z_order);
    groups
}

/// Persistent left-to-right application order tracker so Alt+Tab / Mission Control slots
/// remain visually anchored across focus switches, alongside a true MRU activation stack.
#[allow(dead_code)]
#[derive(Debug, Default, Clone)]
pub struct AppOrderTracker {
    order: Vec<AppId>,
    mru_order: Vec<AppId>,
    last_activated: Option<(AppId, Instant)>,
}

#[allow(dead_code)]
impl AppOrderTracker {
    const ACTIVATION_GRACE_WINDOW: Duration = Duration::from_millis(350);

    pub fn new() -> Self {
        Self {
            order: Vec::new(),
            mru_order: Vec::new(),
            last_activated: None,
        }
    }

    fn move_to_mru_front(&mut self, app_id: &AppId) {
        self.mru_order.retain(|id| id != app_id);
        self.mru_order.insert(0, app_id.clone());
    }

    /// Record an activation initiated by FlowStage so rapid subsequent Alt+Tab presses
    /// preserve accurate `(foreground_app, previous_app)` even before Windows commits
    /// the async focus/Z-order change.
    pub fn record_activation(&mut self, app_id: AppId, now: Instant) {
        self.move_to_mru_front(&app_id);
        self.last_activated = Some((app_id, now));
    }

    /// Record a real-time OS foreground switch (e.g., taskbar click, desktop click, or newly
    /// launched app) so the MRU stack stays accurate between FlowStage invocations.
    pub fn record_external_foreground(&mut self, app_id: AppId, _now: Instant) {
        if !self.order.contains(&app_id) {
            self.order.push(app_id.clone());
        }
        self.move_to_mru_front(&app_id);
        if self
            .last_activated
            .as_ref()
            .is_some_and(|(id, _)| id != &app_id)
        {
            self.last_activated = None;
        }
    }

    /// Stabilize `groups` into fixed left-to-right icon positions so icons never jump around.
    /// Returns `(stabilized_groups, foreground_app_id, previous_app_id)` where `foreground_app_id`
    /// is the current MRU foreground app and `previous_app_id` is the true previous foreground app.
    pub fn stabilize(
        &mut self,
        groups: Vec<AppGroup>,
    ) -> (Vec<AppGroup>, Option<AppId>, Option<AppId>) {
        self.stabilize_at(groups, Instant::now())
    }

    /// Timestamped variant of [`Self::stabilize`] that reconciles OS foreground reporting
    /// with any recent FlowStage-initiated activation within the async-commit grace window.
    pub fn stabilize_at(
        &mut self,
        groups: Vec<AppGroup>,
        now: Instant,
    ) -> (Vec<AppGroup>, Option<AppId>, Option<AppId>) {
        let mut by_id: HashMap<AppId, AppGroup> = HashMap::with_capacity(groups.len());
        let mut incoming_ids: Vec<AppId> = Vec::with_capacity(groups.len());
        for group in groups {
            let id = group.app_id.clone();
            if !by_id.contains_key(&id) {
                incoming_ids.push(id.clone());
                by_id.insert(id, group);
            }
        }

        // Retain only apps still present in `groups`, preserving exact relative order.
        self.order.retain(|id| by_id.contains_key(id));
        self.mru_order.retain(|id| by_id.contains_key(id));

        // Append any newly opened apps to the end of the persistent order and MRU stack.
        for id in &incoming_ids {
            if !self.order.contains(id) {
                self.order.push(id.clone());
            }
            if !self.mru_order.contains(id) {
                self.mru_order.push(id.clone());
            }
        }

        let os_fg = incoming_ids.first().cloned();
        let recent_act = self
            .last_activated
            .as_ref()
            .filter(|(id, ts)| {
                now.saturating_duration_since(*ts) <= Self::ACTIVATION_GRACE_WINDOW
                    && by_id.contains_key(id)
            })
            .map(|(id, _)| id.clone());

        if let Some(act_id) = recent_act {
            if os_fg.as_ref() == Some(&act_id) {
                // OS caught up; clear grace window and ensure act_id is at mru_order[0].
                self.last_activated = None;
                self.move_to_mru_front(&act_id);
            } else if os_fg.as_ref() == self.mru_order.get(1) {
                // OS still reports the previous foreground window from before our async
                // activation settled; keep act_id at mru_order[0] for rapid Alt+Tab toggle.
                self.move_to_mru_front(&act_id);
            } else if let Some(fg) = os_fg {
                // User externally focused a third app; clear grace window and promote fg.
                self.last_activated = None;
                self.move_to_mru_front(&fg);
            }
        } else {
            self.last_activated = None;
            if let Some(fg) = os_fg {
                self.move_to_mru_front(&fg);
            }
        }

        let mut ordered_groups = Vec::with_capacity(self.order.len());
        for id in &self.order {
            if let Some(group) = by_id.remove(id) {
                ordered_groups.push(group);
            }
        }

        (
            ordered_groups,
            self.mru_order.first().cloned(),
            self.mru_order.get(1).cloned(),
        )
    }
}

static FG_EVENT_TX: OnceLock<Mutex<Option<Sender<HwndKey>>>> = OnceLock::new();

unsafe extern "system" fn foreground_win_event_proc(
    _hwineventhook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    _idobject: i32,
    _idchild: i32,
    _ideventthread: u32,
    _dwmseventtime: u32,
) {
    if event != EVENT_SYSTEM_FOREGROUND || hwnd.0.is_null() {
        return;
    }
    if let Some(slot) = FG_EVENT_TX.get() {
        if let Ok(guard) = slot.try_lock() {
            if let Some(ref tx) = *guard {
                let _ = tx.try_send(HwndKey::from_hwnd(hwnd));
            }
        }
    }
}

/// RAII wrapper for a zero-idle-CPU out-of-context `EVENT_SYSTEM_FOREGROUND` WinEvent hook.
#[allow(dead_code)]
pub struct ForegroundHook {
    hook: HWINEVENTHOOK,
}

impl Drop for ForegroundHook {
    fn drop(&mut self) {
        if !self.hook.is_invalid() {
            unsafe {
                let _ = UnhookWinEvent(self.hook);
            }
        }
        if let Some(slot) = FG_EVENT_TX.get() {
            if let Ok(mut guard) = slot.lock() {
                *guard = None;
            }
        }
    }
}

/// Install a zero-idle-CPU `EVENT_SYSTEM_FOREGROUND` WinEvent hook forwarding non-null
/// foreground HWNDs into `tx` via `try_send`.
#[allow(dead_code)]
pub fn install_foreground_hook(tx: Sender<HwndKey>) -> Option<ForegroundHook> {
    let slot = FG_EVENT_TX.get_or_init(|| Mutex::new(None));
    if let Ok(mut guard) = slot.lock() {
        *guard = Some(tx);
    } else {
        return None;
    }

    let hook = unsafe {
        SetWinEventHook(
            EVENT_SYSTEM_FOREGROUND,
            EVENT_SYSTEM_FOREGROUND,
            HMODULE::default(),
            Some(foreground_win_event_proc),
            0,
            0,
            WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
        )
    };

    if hook.is_invalid() {
        if let Ok(mut guard) = slot.lock() {
            *guard = None;
        }
        return None;
    }

    Some(ForegroundHook { hook })
}

const VK_SILENT_MASK: VIRTUAL_KEY = VIRTUAL_KEY(0xE8);

/// Send a zero-delta mouse move event to satisfy Windows foreground lock checks without moving the cursor.
unsafe fn send_zero_delta_mouse_input() {
    let input = [INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: 0,
                dy: 0,
                mouseData: 0,
                dwFlags: MOUSEEVENTF_MOVE,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }];
    let _ = SendInput(&input, size_of::<INPUT>() as i32);
}

/// Send an unassigned virtual key (`0xE8`) press and release so `TranslateMessage` emits no character or beep.
unsafe fn send_silent_mask_key() {
    let inputs = [
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VK_SILENT_MASK,
                    wScan: 0,
                    dwFlags: KEYBD_EVENT_FLAGS(0),
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        },
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VK_SILENT_MASK,
                    wScan: 0,
                    dwFlags: KEYEVENTF_KEYUP,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        },
    ];
    let _ = SendInput(&inputs, size_of::<INPUT>() as i32);
}

/// Bring a target window to the foreground using shell-safe Windows 11 foreground
/// activation (`AllowSetForegroundWindow`, `SetForegroundWindow`, zero-delta `MOUSEINPUT`,
/// and an unassigned `0xE8` virtual key unlock), without `SwitchToThisWindow`, `SetWindowPos`,
/// `AttachThreadInput`, or `HWND_TOPMOST`/`HWND_NOTOPMOST` bounces.
#[allow(dead_code)]
pub fn activate_window(hwnd: HwndKey) -> bool {
    if !hwnd.is_valid() {
        return false;
    }
    let target = hwnd.to_hwnd();
    unsafe {
        if !IsWindow(target).as_bool() {
            return false;
        }
        if IsIconic(target).as_bool() {
            let _ = ShowWindowAsync(target, SW_RESTORE);
        }
        if GetForegroundWindow() == target {
            return true;
        }
        let _ = AllowSetForegroundWindow(ASFW_ANY);
        if SetForegroundWindow(target).as_bool() || GetForegroundWindow() == target {
            return true;
        }
        // Unlock Windows 11 foreground lock cleanly via zero-delta mouse input (zero cursor drift, zero beep)
        send_zero_delta_mouse_input();
        if SetForegroundWindow(target).as_bool() || GetForegroundWindow() == target {
            return true;
        }
        // Final shell-safe unlock via silent unassigned vkE8 mask key (MapVirtualKey==0 -> zero beep)
        send_silent_mask_key();
        let fg_ok = SetForegroundWindow(target).as_bool();
        fg_ok || GetForegroundWindow() == target
    }
}

/// Check whether a window handle still refers to an existing, visible, non-cloaked window.
#[allow(dead_code)]
pub fn is_window_still_valid(hwnd: HwndKey) -> bool {
    if !hwnd.is_valid() {
        return false;
    }
    let raw = hwnd.to_hwnd();
    unsafe {
        IsWindow(raw).as_bool() && IsWindowVisible(raw).as_bool() && !is_window_cloaked(raw)
    }
}

unsafe fn is_window_cloaked(hwnd: HWND) -> bool {
    let mut cloaked: u32 = 0;
    let hr = DwmGetWindowAttribute(
        hwnd,
        DWMWA_CLOAKED,
        &mut cloaked as *mut u32 as *mut _,
        size_of::<u32>() as u32,
    );
    hr.is_ok() && cloaked != 0
}

/// Map a Windows 11 DWM corner preference and window frame presence to logical dp radius.
fn corner_dp_from_dwm_preference(pref: DWM_WINDOW_CORNER_PREFERENCE, is_framed: bool) -> f32 {
    if pref == DWMWCP_DONOTROUND {
        0.0
    } else if pref == DWMWCP_ROUNDSMALL {
        4.0
    } else if pref == DWMWCP_ROUND {
        8.0
    } else if is_framed {
        // DWMWCP_DEFAULT or unknown preference falls back to standard Win11 frame rounding
        8.0
    } else {
        0.0
    }
}

/// Returns `true` when `rect` fills at least the monitor work area (within 4px tolerance on
/// width/height and overlapping the work area), identifying borderless full-work-area windows
/// (such as frameless Electron/Chromium apps) that behave like maximized rectangular windows.
pub(crate) fn covers_work_area(rect: RectPx, work_rect: RectPx) -> bool {
    if !rect.is_valid() || !work_rect.is_valid() {
        return false;
    }
    let Some(clamped) = rect.clamp_to(work_rect) else {
        return false;
    };
    clamped.width() >= (work_rect.width() - 4).max(1)
        && clamped.height() >= (work_rect.height() - 4).max(1)
}

/// Detect the native Windows 11 corner radius (dp) and whether the window has a custom
/// non-rectangular region or frameless layered silhouette.
unsafe fn detect_window_shape(hwnd: HWND, is_maximized: bool, rect: RectPx) -> (f32, bool) {
    if is_maximized {
        return (0.0, false);
    }

    let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
    if !monitor.0.is_null() {
        let mut mi = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(monitor, &mut mi).as_bool()
            && (covers_work_area(rect, RectPx::from_win32(mi.rcWork))
                || covers_work_area(rect, RectPx::from_win32(mi.rcMonitor)))
        {
            return (0.0, false);
        }
    }

    let style = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;
    let has_caption = (style & WS_CAPTION.0) != 0;
    let is_framed = has_caption || (style & WS_THICKFRAME.0) != 0;

    let mut pref = DWMWCP_DEFAULT;
    let hr = DwmGetWindowAttribute(
        hwnd,
        DWMWA_WINDOW_CORNER_PREFERENCE,
        &mut pref as *mut DWM_WINDOW_CORNER_PREFERENCE as *mut _,
        size_of::<DWM_WINDOW_CORNER_PREFERENCE>() as u32,
    );
    let corner_dp = if hr.is_ok() {
        corner_dp_from_dwm_preference(pref, is_framed)
    } else {
        corner_dp_from_dwm_preference(DWMWCP_DEFAULT, is_framed)
    };

    let hrgn = CreateRectRgn(0, 0, 0, 0);
    if !hrgn.is_invalid() {
        let rgn_type = GetWindowRgn(hwnd, hrgn);
        let _ = DeleteObject(HGDIOBJ(hrgn.0));
        if rgn_type == COMPLEXREGION {
            return (0.0, true);
        }
    }

    let ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
    if (ex_style & WS_EX_LAYERED.0) != 0 && !is_framed {
        return (0.0, true);
    }

    (corner_dp, false)
}

unsafe fn is_taskbar_eligible(hwnd: HWND) -> bool {
    let ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
    let has_appwindow = (ex_style & WS_EX_APPWINDOW.0) != 0;

    if (ex_style & WS_EX_TOOLWINDOW.0) != 0 && !has_appwindow {
        return false;
    }
    if (ex_style & WS_EX_NOACTIVATE.0) != 0 && !has_appwindow {
        return false;
    }

    if !has_appwindow {
        if let Ok(owner) = GetWindow(hwnd, GW_OWNER) {
            if !owner.0.is_null() {
                return false;
            }
        }
    }

    true
}

unsafe fn get_window_class(hwnd: HWND) -> String {
    let mut buf = [0u16; 256];
    let len = GetClassNameW(hwnd, &mut buf);
    if len > 0 {
        String::from_utf16_lossy(&buf[..len as usize])
    } else {
        String::new()
    }
}

unsafe fn get_window_title(hwnd: HWND) -> String {
    let len = GetWindowTextLengthW(hwnd);
    if len <= 0 {
        return String::new();
    }
    let mut buf = vec![0u16; (len as usize) + 1];
    let copied = GetWindowTextW(hwnd, &mut buf);
    if copied > 0 {
        String::from_utf16_lossy(&buf[..copied as usize])
    } else {
        String::new()
    }
}

unsafe fn get_window_bounds(hwnd: HWND, is_minimized: bool) -> RectPx {
    if is_minimized {
        let mut wp = WINDOWPLACEMENT {
            length: size_of::<WINDOWPLACEMENT>() as u32,
            ..Default::default()
        };
        if GetWindowPlacement(hwnd, &mut wp).is_ok() {
            let r = wp.rcNormalPosition;
            let mut offset_x = 0i32;
            let mut offset_y = 0i32;

            let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
            if !monitor.0.is_null() {
                let mut mi = MONITORINFO {
                    cbSize: size_of::<MONITORINFO>() as u32,
                    ..Default::default()
                };
                if GetMonitorInfoW(monitor, &mut mi).as_bool() {
                    offset_x = mi.rcWork.left - mi.rcMonitor.left;
                    offset_y = mi.rcWork.top - mi.rcMonitor.top;
                }
            }

            let normal = RectPx::new(
                r.left + offset_x,
                r.top + offset_y,
                r.right + offset_x,
                r.bottom + offset_y,
            );
            if normal.is_valid() {
                return normal;
            }
        }
    }

    let mut rect = RECT::default();
    if DwmGetWindowAttribute(
        hwnd,
        DWMWA_EXTENDED_FRAME_BOUNDS,
        &mut rect as *mut RECT as *mut _,
        size_of::<RECT>() as u32,
    )
    .is_ok()
    {
        let r = RectPx::from_win32(rect);
        if r.is_valid() {
            return r;
        }
    }

    if GetWindowRect(hwnd, &mut rect).is_ok() {
        return RectPx::from_win32(rect);
    }

    RectPx::default()
}

unsafe fn find_uwp_child_pid(host_hwnd: HWND, host_pid: u32) -> Option<u32> {
    let mut search = UwpChildSearch {
        host_pid,
        core_pid: None,
        fallback_pid: None,
    };
    let ptr = &mut search as *mut UwpChildSearch as isize;
    let _ = EnumChildWindows(host_hwnd, Some(enum_uwp_child_proc), LPARAM(ptr));
    search.core_pid.or(search.fallback_pid)
}

unsafe extern "system" fn enum_uwp_child_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let search = &mut *(lparam.0 as *mut UwpChildSearch);
    let mut child_pid = 0u32;
    GetWindowThreadProcessId(hwnd, Some(&mut child_pid));

    if child_pid != 0 && child_pid != search.host_pid {
        let class_name = get_window_class(hwnd);
        if class_name.eq_ignore_ascii_case("Windows.UI.Core.CoreWindow") {
            search.core_pid = Some(child_pid);
            return FALSE;
        }
        if search.fallback_pid.is_none() {
            search.fallback_pid = Some(child_pid);
        }
    }

    TRUE
}

unsafe fn query_process_exe_path(pid: u32) -> Option<String> {
    let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
    let _guard = HandleGuard(handle);

    let mut buf = vec![0u16; 1024];
    let mut size = buf.len() as u32;
    if QueryFullProcessImageNameW(
        handle,
        PROCESS_NAME_WIN32,
        PWSTR(buf.as_mut_ptr()),
        &mut size,
    )
    .is_ok()
        && size > 0
    {
        Some(String::from_utf16_lossy(&buf[..size as usize]))
    } else {
        None
    }
}

unsafe fn query_process_aumid(pid: u32) -> Option<String> {
    let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
    let _guard = HandleGuard(handle);

    let mut len = 0u32;
    let err = GetApplicationUserModelId(handle, &mut len, PWSTR::null());
    if err != ERROR_INSUFFICIENT_BUFFER || len == 0 {
        return None;
    }

    let mut buf = vec![0u16; len as usize];
    let err = GetApplicationUserModelId(handle, &mut len, PWSTR(buf.as_mut_ptr()));
    if err == ERROR_SUCCESS && len > 0 {
        let actual_len = buf
            .iter()
            .position(|&c| c == 0)
            .unwrap_or((len as usize).saturating_sub(1));
        let s = String::from_utf16_lossy(&buf[..actual_len]);
        if !s.is_empty() {
            return Some(s);
        }
    }
    None
}

fn extract_file_name_lower(path: &str) -> Option<String> {
    Path::new(path)
        .file_name()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
}

fn build_app_id(pid: u32, exe_path: Option<&str>, aumid: Option<&str>) -> AppId {
    if let Some(a) = aumid {
        AppId::new(format!("aumid:{}", a.to_lowercase()))
    } else if let Some(p) = exe_path {
        AppId::new(format!("exe:{}", p.to_lowercase()))
    } else {
        AppId::new(format!("pid:{}", pid))
    }
}

fn known_friendly_name(exe_name_lower: &str) -> Option<&'static str> {
    match exe_name_lower {
        "msedge.exe" => Some("Microsoft Edge"),
        "chrome.exe" => Some("Google Chrome"),
        "explorer.exe" => Some("文件资源管理器"),
        "code.exe" => Some("VS Code"),
        "windowsterminal.exe" => Some("Windows Terminal"),
        "notepad.exe" => Some("记事本"),
        "mspaint.exe" => Some("画图"),
        "calculatorapp.exe" => Some("计算器"),
        "weixin.exe" | "wechat.exe" => Some("微信"),
        "qq.exe" => Some("QQ"),
        "zotero.exe" => Some("Zotero"),
        _ => None,
    }
}

fn title_case_stem(stem: &str) -> String {
    let cleaned = stem.replace(['_', '-'], " ");
    let words: Vec<String> = cleaned
        .split_whitespace()
        .map(|word| {
            let is_all_upper = word.chars().all(|c| !c.is_alphabetic() || c.is_uppercase());
            if is_all_upper && word.chars().count() <= 4 {
                return word.to_string();
            }
            let has_lower = word.chars().any(|c| c.is_lowercase());
            let mut chars = word.chars();
            match chars.next() {
                Some(first) => {
                    let head: String = first.to_uppercase().collect();
                    let tail: String = if has_lower {
                        chars.collect()
                    } else {
                        chars.as_str().to_lowercase()
                    };
                    format!("{head}{tail}")
                }
                None => String::new(),
            }
        })
        .filter(|w| !w.is_empty())
        .collect();

    if words.is_empty() {
        stem.to_string()
    } else {
        words.join(" ")
    }
}

fn friendly_app_name(exe_path: Option<&str>, aumid: Option<&str>, title: &str) -> String {
    if let Some(path) = exe_path {
        if let Some(file_lower) = extract_file_name_lower(path) {
            if let Some(known) = known_friendly_name(&file_lower) {
                return known.to_string();
            }
        }
    }

    let stem = exe_path
        .and_then(|p| Path::new(p).file_stem())
        .and_then(|s| s.to_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());

    if aumid.is_some() {
        let trimmed_title = title.trim();
        if !trimmed_title.is_empty() {
            if let Some((_, suffix)) = trimmed_title.rsplit_once(" - ") {
                let s = suffix.trim();
                if !s.is_empty() && s.chars().count() <= 32 {
                    return s.to_string();
                }
            }
            if let Some(st) = stem {
                let st_lower = st.to_ascii_lowercase();
                if (st_lower == "applicationframehost"
                    || st_lower == "wwahost"
                    || st_lower.contains('.'))
                    && trimmed_title.chars().count() <= 40
                {
                    return trimmed_title.to_string();
                }
            } else {
                return trimmed_title.to_string();
            }
        }
    }

    if let Some(st) = stem {
        return title_case_stem(st);
    }

    let trimmed = title.trim();
    if !trimmed.is_empty() {
        trimmed.to_string()
    } else {
        "Application".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::UI::Input::KeyboardAndMouse::{MapVirtualKeyW, MAPVK_VK_TO_CHAR};

    fn make_entry(
        hwnd: isize,
        app_id: &str,
        app_name: &str,
        title: &str,
        z_order: usize,
        aumid: Option<&str>,
    ) -> WindowEntry {
        WindowEntry {
            hwnd: HwndKey(hwnd),
            pid: 1000 + hwnd as u32,
            app_id: AppId::new(app_id),
            app_name: app_name.to_string(),
            title: title.to_string(),
            exe_path: Some(format!("C:\\Apps\\{app_name}.exe")),
            aumid: aumid.map(|s| s.to_string()),
            rect: RectPx::new(0, 0, 1280, 720),
            is_minimized: false,
            is_maximized: false,
            corner_radius_dp: 8.0,
            has_custom_shape: false,
            z_order,
        }
    }

    #[test]
    fn covers_work_area_detects_full_work_area_and_rejects_floating_or_invalid() {
        let work = RectPx::new(0, 0, 2560, 1528);

        // Exact work rect
        assert!(covers_work_area(RectPx::new(0, 0, 2560, 1528), work));
        // Maximized overhanging work rect
        assert!(covers_work_area(RectPx::new(-16, -16, 2576, 1544), work));
        // Nearly full work rect within 4px tolerance
        assert!(covers_work_area(RectPx::new(2, 2, 2558, 1526), work));

        // Regular floating window
        assert!(!covers_work_area(RectPx::new(400, 200, 1800, 1100), work));
        // Non-overlapping rect (e.g., on another monitor)
        assert!(!covers_work_area(RectPx::new(2560, 0, 5120, 1528), work));
        // Invalid window rect or invalid work rect
        assert!(!covers_work_area(RectPx::new(0, 0, 0, 1528), work));
        assert!(!covers_work_area(RectPx::new(100, 100, 50, 200), work));
        assert!(!covers_work_area(work, RectPx::new(0, 0, 0, 0)));
    }

    #[test]
    fn corner_dp_maps_dwm_preferences_and_frame_fallback() {
        assert_eq!(corner_dp_from_dwm_preference(DWMWCP_DONOTROUND, true), 0.0);
        assert_eq!(corner_dp_from_dwm_preference(DWMWCP_DONOTROUND, false), 0.0);
        assert_eq!(corner_dp_from_dwm_preference(DWMWCP_ROUNDSMALL, false), 4.0);
        assert_eq!(corner_dp_from_dwm_preference(DWMWCP_ROUND, false), 8.0);
        assert_eq!(corner_dp_from_dwm_preference(DWMWCP_DEFAULT, true), 8.0);
        assert_eq!(corner_dp_from_dwm_preference(DWMWCP_DEFAULT, false), 0.0);
    }

    #[test]
    fn group_windows_empty_input() {
        let groups = group_windows(Vec::new());
        assert!(groups.is_empty());
    }

    #[test]
    fn group_windows_preserves_mru_and_stacks_multi_window_apps() {
        let entries = vec![
            make_entry(10, "exe:c:\\code.exe", "VS Code", "main.rs", 2, None),
            make_entry(20, "exe:c:\\chrome.exe", "Google Chrome", "Docs", 0, None),
            make_entry(30, "exe:c:\\code.exe", "VS Code", "Cargo.toml", 5, None),
            make_entry(40, "exe:c:\\chrome.exe", "Google Chrome", "GitHub", 3, None),
            make_entry(50, "exe:c:\\zotero.exe", "Zotero", "Library", 1, None),
        ];

        let groups = group_windows(entries);
        assert_eq!(groups.len(), 3);

        // Group 0: Chrome (topmost z_order = 0), windows sorted [0, 3]
        assert_eq!(groups[0].app_id.as_str(), "exe:c:\\chrome.exe");
        assert_eq!(groups[0].primary_hwnd, HwndKey(20));
        assert_eq!(
            groups[0].windows.iter().map(|w| w.z_order).collect::<Vec<_>>(),
            vec![0, 3]
        );

        // Group 1: Zotero (topmost z_order = 1)
        assert_eq!(groups[1].app_id.as_str(), "exe:c:\\zotero.exe");
        assert_eq!(groups[1].primary_hwnd, HwndKey(50));
        assert_eq!(groups[1].windows.len(), 1);

        // Group 2: VS Code (topmost z_order = 2), windows sorted [2, 5]
        assert_eq!(groups[2].app_id.as_str(), "exe:c:\\code.exe");
        assert_eq!(groups[2].primary_hwnd, HwndKey(10));
        assert_eq!(
            groups[2].windows.iter().map(|w| w.z_order).collect::<Vec<_>>(),
            vec![2, 5]
        );
    }

    #[test]
    fn group_windows_separates_distinct_uwp_aumids() {
        let entries = vec![
            make_entry(
                101,
                "aumid:microsoft.windowscalculator_8wekyb3d8bbwe!app",
                "计算器",
                "计算器",
                1,
                Some("Microsoft.WindowsCalculator_8wekyb3d8bbwe!App"),
            ),
            make_entry(
                102,
                "aumid:microsoft.windows.photos_8wekyb3d8bbwe!app",
                "Photos",
                "Photos",
                0,
                Some("Microsoft.Windows.Photos_8wekyb3d8bbwe!App"),
            ),
            make_entry(
                103,
                "aumid:microsoft.windowscalculator_8wekyb3d8bbwe!app",
                "计算器",
                "标准",
                4,
                Some("Microsoft.WindowsCalculator_8wekyb3d8bbwe!App"),
            ),
        ];

        let groups = group_windows(entries);
        assert_eq!(groups.len(), 2);
        assert_eq!(
            groups[0].app_id.as_str(),
            "aumid:microsoft.windows.photos_8wekyb3d8bbwe!app"
        );
        assert_eq!(groups[0].windows.len(), 1);
        assert_eq!(
            groups[1].app_id.as_str(),
            "aumid:microsoft.windowscalculator_8wekyb3d8bbwe!app"
        );
        assert_eq!(groups[1].windows.len(), 2);
        assert_eq!(groups[1].primary_hwnd, HwndKey(101));
    }

    #[test]
    fn friendly_name_prettifies_known_and_custom_exes() {
        assert_eq!(
            friendly_app_name(Some("C:\\Program Files\\Microsoft\\Edge\\msedge.exe"), None, ""),
            "Microsoft Edge"
        );
        assert_eq!(
            friendly_app_name(Some("C:\\Windows\\explorer.exe"), None, ""),
            "文件资源管理器"
        );
        assert_eq!(
            friendly_app_name(Some("C:\\Apps\\sublime_text.exe"), None, ""),
            "Sublime Text"
        );
        assert_eq!(
            friendly_app_name(
                Some("C:\\Program Files\\WindowsApps\\WinStore.App.exe"),
                Some("Microsoft.WindowsStore_8wekyb3d8bbwe!App"),
                "Microsoft Store"
            ),
            "Microsoft Store"
        );
    }

    #[test]
    fn app_order_tracker_keeps_slots_fixed_across_mru_switches() {
        let mut tracker = AppOrderTracker::new();

        // Initial MRU order: A (z=0), B (z=1), C (z=2)
        let groups_1 = group_windows(vec![
            make_entry(1, "exe:a.exe", "AppA", "A1", 0, None),
            make_entry(2, "exe:b.exe", "AppB", "B1", 1, None),
            make_entry(3, "exe:c.exe", "AppC", "C1", 2, None),
            make_entry(4, "exe:b.exe", "AppB", "B2", 3, None),
        ]);
        let (ordered_1, fg_1, prev_1) = tracker.stabilize(groups_1);
        assert_eq!(
            ordered_1
                .iter()
                .map(|g| g.app_id.as_str())
                .collect::<Vec<_>>(),
            vec!["exe:a.exe", "exe:b.exe", "exe:c.exe"]
        );
        assert_eq!(fg_1, Some(AppId::new("exe:a.exe")));
        assert_eq!(prev_1, Some(AppId::new("exe:b.exe")));
        assert_eq!(
            ordered_1[1]
                .windows
                .iter()
                .map(|w| w.z_order)
                .collect::<Vec<_>>(),
            vec![1, 3]
        );

        // User switches to C (internal B windows swap MRU too). Since A was the active
        // foreground app right before this call, MRU order becomes [C, A, B].
        let groups_2 = group_windows(vec![
            make_entry(3, "exe:c.exe", "AppC", "C1", 0, None),
            make_entry(4, "exe:b.exe", "AppB", "B2", 1, None),
            make_entry(1, "exe:a.exe", "AppA", "A1", 2, None),
            make_entry(2, "exe:b.exe", "AppB", "B1", 3, None),
        ]);
        let (ordered_2, fg_2, prev_2) = tracker.stabilize(groups_2);
        assert_eq!(
            ordered_2
                .iter()
                .map(|g| g.app_id.as_str())
                .collect::<Vec<_>>(),
            vec!["exe:a.exe", "exe:b.exe", "exe:c.exe"]
        );
        assert_eq!(fg_2, Some(AppId::new("exe:c.exe")));
        assert_eq!(prev_2, Some(AppId::new("exe:a.exe")));
        assert_eq!(
            ordered_2[1]
                .windows
                .iter()
                .map(|w| (w.hwnd, w.z_order))
                .collect::<Vec<_>>(),
            vec![(HwndKey(4), 1), (HwndKey(2), 3)]
        );

        // User switches to B -> MRU order becomes [B, C, A]
        let groups_3 = group_windows(vec![
            make_entry(2, "exe:b.exe", "AppB", "B1", 0, None),
            make_entry(1, "exe:a.exe", "AppA", "A1", 1, None),
            make_entry(3, "exe:c.exe", "AppC", "C1", 2, None),
        ]);
        let (ordered_3, fg_3, prev_3) = tracker.stabilize(groups_3);
        assert_eq!(
            ordered_3
                .iter()
                .map(|g| g.app_id.as_str())
                .collect::<Vec<_>>(),
            vec!["exe:a.exe", "exe:b.exe", "exe:c.exe"]
        );
        assert_eq!(fg_3, Some(AppId::new("exe:b.exe")));
        assert_eq!(prev_3, Some(AppId::new("exe:c.exe")));
    }

    #[test]
    fn app_order_tracker_closing_middle_and_opening_new_app() {
        let mut tracker = AppOrderTracker::new();

        // Start with [A, B, C]
        let initial = group_windows(vec![
            make_entry(1, "exe:a.exe", "AppA", "A1", 0, None),
            make_entry(2, "exe:b.exe", "AppB", "B1", 1, None),
            make_entry(3, "exe:c.exe", "AppC", "C1", 2, None),
        ]);
        let (ordered, _, _) = tracker.stabilize(initial);
        assert_eq!(
            ordered
                .iter()
                .map(|g| g.app_id.as_str())
                .collect::<Vec<_>>(),
            vec!["exe:a.exe", "exe:b.exe", "exe:c.exe"]
        );

        // Close middle app B while C is foreground -> slots must be [A, C]
        let after_close = group_windows(vec![
            make_entry(3, "exe:c.exe", "AppC", "C1", 0, None),
            make_entry(1, "exe:a.exe", "AppA", "A1", 1, None),
        ]);
        let (ordered_after_close, fg, prev) = tracker.stabilize(after_close);
        assert_eq!(
            ordered_after_close
                .iter()
                .map(|g| g.app_id.as_str())
                .collect::<Vec<_>>(),
            vec!["exe:a.exe", "exe:c.exe"]
        );
        assert_eq!(fg, Some(AppId::new("exe:c.exe")));
        assert_eq!(prev, Some(AppId::new("exe:a.exe")));

        // Open new app D (becomes foreground z=0) -> appended to the right: [A, C, D]
        let after_open = group_windows(vec![
            make_entry(4, "exe:d.exe", "AppD", "D1", 0, None),
            make_entry(3, "exe:c.exe", "AppC", "C1", 1, None),
            make_entry(1, "exe:a.exe", "AppA", "A1", 2, None),
        ]);
        let (ordered_after_open, fg_open, prev_open) = tracker.stabilize(after_open);
        assert_eq!(
            ordered_after_open
                .iter()
                .map(|g| g.app_id.as_str())
                .collect::<Vec<_>>(),
            vec!["exe:a.exe", "exe:c.exe", "exe:d.exe"]
        );
        assert_eq!(fg_open, Some(AppId::new("exe:d.exe")));
        assert_eq!(prev_open, Some(AppId::new("exe:c.exe")));
    }

    #[test]
    fn app_order_tracker_handles_empty_and_single_app() {
        let mut tracker = AppOrderTracker::new();

        let (empty, fg_empty, prev_empty) = tracker.stabilize(Vec::new());
        assert!(empty.is_empty());
        assert_eq!(fg_empty, None);
        assert_eq!(prev_empty, None);

        let single = group_windows(vec![make_entry(1, "exe:a.exe", "AppA", "A1", 0, None)]);
        let (ordered_single, fg_single, prev_single) = tracker.stabilize(single);
        assert_eq!(ordered_single.len(), 1);
        assert_eq!(ordered_single[0].app_id, AppId::new("exe:a.exe"));
        assert_eq!(fg_single, Some(AppId::new("exe:a.exe")));
        assert_eq!(prev_single, None);
    }

    #[test]
    fn promote_foreground_entry_moves_true_foreground_to_z_order_zero() {
        // Simulate EnumWindows enumerating two WS_EX_TOPMOST floating/utility windows
        // (hwnd 101 and 102) before the true active foreground window (hwnd 201),
        // followed by normal background windows (hwnd 301 and 401).
        let mut entries = vec![
            make_entry(101, "exe:top1.exe", "TopMost1", "Floating 1", 0, None),
            make_entry(102, "exe:top2.exe", "TopMost2", "Floating 2", 1, None),
            make_entry(201, "exe:t3code.exe", "T3 Code", "Active Workspace", 2, None),
            make_entry(301, "exe:chrome.exe", "Chrome", "Docs", 3, None),
            make_entry(401, "exe:notepad.exe", "Notepad", "Notes", 4, None),
        ];

        promote_foreground_entry(&mut entries, Some(HwndKey(201)));

        let hwnds_and_z: Vec<(HwndKey, usize)> =
            entries.iter().map(|e| (e.hwnd, e.z_order)).collect();
        assert_eq!(
            hwnds_and_z,
            vec![
                (HwndKey(201), 0),
                (HwndKey(101), 1),
                (HwndKey(102), 2),
                (HwndKey(301), 3),
                (HwndKey(401), 4),
            ]
        );

        // Grouping after promotion must place the true foreground app first.
        let groups = group_windows(entries);
        assert_eq!(groups[0].app_id.as_str(), "exe:t3code.exe");
        assert_eq!(groups[0].primary_hwnd, HwndKey(201));

        // No-op when foreground window is already at index 0, None, or absent.
        let mut already_first = vec![
            make_entry(201, "exe:t3code.exe", "T3 Code", "Active", 0, None),
            make_entry(101, "exe:top1.exe", "TopMost1", "Floating 1", 1, None),
        ];
        promote_foreground_entry(&mut already_first, Some(HwndKey(201)));
        assert_eq!(already_first[0].hwnd, HwndKey(201));
        assert_eq!(already_first[0].z_order, 0);

        promote_foreground_entry(&mut already_first, None);
        assert_eq!(already_first[0].hwnd, HwndKey(201));

        promote_foreground_entry(&mut already_first, Some(HwndKey(999)));
        assert_eq!(already_first[0].hwnd, HwndKey(201));
    }

    #[test]
    fn app_order_tracker_rapid_alt_tab_bounces_between_top_two_even_when_os_lags() {
        let mut tracker = AppOrderTracker::new();
        let t0 = Instant::now();

        let make_groups = |order: [(&str, isize); 3]| {
            group_windows(vec![
                make_entry(order[0].1, order[0].0, order[0].0, "W1", 0, None),
                make_entry(order[1].1, order[1].0, order[1].0, "W2", 1, None),
                make_entry(order[2].1, order[2].0, order[2].0, "W3", 2, None),
            ])
        };

        let (_, fg0, prev0) = tracker.stabilize_at(
            make_groups([("exe:app1.exe", 1), ("exe:app2.exe", 2), ("exe:app3.exe", 3)]),
            t0,
        );
        assert_eq!(fg0, Some(AppId::new("exe:app1.exe")));
        assert_eq!(prev0, Some(AppId::new("exe:app2.exe")));

        // FlowStage activates App2 at t0.
        tracker.record_activation(AppId::new("exe:app2.exe"), t0);

        // +50ms: user hits Alt+Tab again while OS still reports groups[0] == App1.
        let t1 = t0 + Duration::from_millis(50);
        let (_, fg1, prev1) = tracker.stabilize_at(
            make_groups([("exe:app1.exe", 1), ("exe:app2.exe", 2), ("exe:app3.exe", 3)]),
            t1,
        );
        assert_eq!(fg1, Some(AppId::new("exe:app2.exe")));
        assert_eq!(prev1, Some(AppId::new("exe:app1.exe")));

        // FlowStage activates App1 at +50ms.
        tracker.record_activation(AppId::new("exe:app1.exe"), t1);

        // +100ms: user hits Alt+Tab yet again while OS lags on App2.
        let t2 = t0 + Duration::from_millis(100);
        let (_, fg2, prev2) = tracker.stabilize_at(
            make_groups([("exe:app2.exe", 2), ("exe:app1.exe", 1), ("exe:app3.exe", 3)]),
            t2,
        );
        assert_eq!(fg2, Some(AppId::new("exe:app1.exe")));
        assert_eq!(prev2, Some(AppId::new("exe:app2.exe")));
    }

    #[test]
    fn app_order_tracker_external_click_overrides_recent_activation() {
        let mut tracker = AppOrderTracker::new();
        let t0 = Instant::now();

        let initial = group_windows(vec![
            make_entry(1, "exe:app1.exe", "App1", "W1", 0, None),
            make_entry(2, "exe:app2.exe", "App2", "W2", 1, None),
            make_entry(3, "exe:app3.exe", "App3", "W3", 2, None),
        ]);
        tracker.stabilize_at(initial, t0);

        tracker.record_activation(AppId::new("exe:app2.exe"), t0);

        // User externally clicks App3 so OS reports groups[0] == App3.
        let external = group_windows(vec![
            make_entry(3, "exe:app3.exe", "App3", "W3", 0, None),
            make_entry(2, "exe:app2.exe", "App2", "W2", 1, None),
            make_entry(1, "exe:app1.exe", "App1", "W1", 2, None),
        ]);
        let (_, fg, prev) = tracker.stabilize_at(external, t0 + Duration::from_millis(80));
        assert_eq!(fg, Some(AppId::new("exe:app3.exe")));
        assert_eq!(prev, Some(AppId::new("exe:app2.exe")));
    }

    #[test]
    fn app_order_tracker_mru_ignores_topmost_utility_at_index_one() {
        let mut tracker = AppOrderTracker::new();
        let t0 = Instant::now();

        let initial = group_windows(vec![
            make_entry(1, "exe:app1.exe", "App1", "W1", 0, None),
            make_entry(99, "exe:widget.exe", "TopmostWidget", "Overlay", 1, None),
            make_entry(2, "exe:app2.exe", "App2", "W2", 2, None),
        ]);
        tracker.stabilize_at(initial, t0);

        // Switch App1 -> App2 via FlowStage.
        tracker.record_activation(AppId::new("exe:app2.exe"), t0);

        // OS enumerates [App2, TopmostWidget, App1]; prev must stay App1 both inside and after grace.
        let after_switch = || {
            group_windows(vec![
                make_entry(2, "exe:app2.exe", "App2", "W2", 0, None),
                make_entry(99, "exe:widget.exe", "TopmostWidget", "Overlay", 1, None),
                make_entry(1, "exe:app1.exe", "App1", "W1", 2, None),
            ])
        };
        let (_, fg_fast, prev_fast) =
            tracker.stabilize_at(after_switch(), t0 + Duration::from_millis(60));
        assert_eq!(fg_fast, Some(AppId::new("exe:app2.exe")));
        assert_eq!(prev_fast, Some(AppId::new("exe:app1.exe")));

        let (_, fg_later, prev_later) =
            tracker.stabilize_at(after_switch(), t0 + Duration::from_millis(500));
        assert_eq!(fg_later, Some(AppId::new("exe:app2.exe")));
        assert_eq!(prev_later, Some(AppId::new("exe:app1.exe")));
    }

    #[test]
    fn app_order_tracker_tracks_external_taskbar_switches_accurately() {
        let mut tracker = AppOrderTracker::new();
        let t0 = Instant::now();

        let make_groups = |order: [(&str, isize); 3]| {
            group_windows(vec![
                make_entry(order[0].1, order[0].0, order[0].0, "W1", 0, None),
                make_entry(order[1].1, order[1].0, order[1].0, "W2", 1, None),
                make_entry(order[2].1, order[2].0, order[2].0, "W3", 2, None),
            ])
        };

        // Initial order [app1, app2, app3], Alt+Tab between app1 & app2 -> mru = [app1, app2, app3].
        let (_, fg0, prev0) = tracker.stabilize_at(
            make_groups([("exe:app1.exe", 1), ("exe:app2.exe", 2), ("exe:app3.exe", 3)]),
            t0,
        );
        assert_eq!(fg0, Some(AppId::new("exe:app1.exe")));
        assert_eq!(prev0, Some(AppId::new("exe:app2.exe")));

        let t1 = t0 + Duration::from_millis(40);
        tracker.record_activation(AppId::new("exe:app2.exe"), t1);
        let (_, fg1, prev1) = tracker.stabilize_at(
            make_groups([("exe:app2.exe", 2), ("exe:app1.exe", 1), ("exe:app3.exe", 3)]),
            t1 + Duration::from_millis(40),
        );
        assert_eq!(fg1, Some(AppId::new("exe:app2.exe")));
        assert_eq!(prev1, Some(AppId::new("exe:app1.exe")));

        let t2 = t0 + Duration::from_millis(120);
        tracker.record_activation(AppId::new("exe:app1.exe"), t2);
        let (_, fg2, prev2) = tracker.stabilize_at(
            make_groups([("exe:app1.exe", 1), ("exe:app2.exe", 2), ("exe:app3.exe", 3)]),
            t2 + Duration::from_millis(40),
        );
        assert_eq!(fg2, Some(AppId::new("exe:app1.exe")));
        assert_eq!(prev2, Some(AppId::new("exe:app2.exe")));

        // User clicks app3 on taskbar, then clicks back to app1.
        let t3 = t0 + Duration::from_millis(300);
        tracker.record_external_foreground(AppId::new("exe:app3.exe"), t3);
        let t4 = t0 + Duration::from_millis(450);
        tracker.record_external_foreground(AppId::new("exe:app1.exe"), t4);

        // Calling stabilize_at with os_fg = app1 must yield fg = Some(app1) and prev = Some(app3)
        // (not app2!), while keeping fixed slot order [app1, app2, app3].
        let (ordered_back, fg_back, prev_back) = tracker.stabilize_at(
            make_groups([("exe:app1.exe", 1), ("exe:app2.exe", 2), ("exe:app3.exe", 3)]),
            t4 + Duration::from_millis(20),
        );
        assert_eq!(
            ordered_back
                .iter()
                .map(|g| g.app_id.as_str())
                .collect::<Vec<_>>(),
            vec!["exe:app1.exe", "exe:app2.exe", "exe:app3.exe"]
        );
        assert_eq!(fg_back, Some(AppId::new("exe:app1.exe")));
        assert_eq!(prev_back, Some(AppId::new("exe:app3.exe")));

        // Switching from app1 -> taskbar app3 (even superseding a recent activation grace window)
        // followed by immediate stabilize_at with os_fg = app3 yields fg = Some(app3), prev = Some(app1).
        let t5 = t0 + Duration::from_millis(600);
        tracker.record_activation(AppId::new("exe:app1.exe"), t5);
        let t6 = t5 + Duration::from_millis(50);
        tracker.record_external_foreground(AppId::new("exe:app3.exe"), t6);
        let (_, fg_ext, prev_ext) = tracker.stabilize_at(
            make_groups([("exe:app3.exe", 3), ("exe:app2.exe", 2), ("exe:app1.exe", 1)]),
            t6 + Duration::from_millis(10),
        );
        assert_eq!(fg_ext, Some(AppId::new("exe:app3.exe")));
        assert_eq!(prev_ext, Some(AppId::new("exe:app1.exe")));
    }

    #[test]
    fn silent_mask_key_has_no_char_mapping_and_invalid_hwnd_returns_false() {
        assert_eq!(
            unsafe { MapVirtualKeyW(VK_SILENT_MASK.0 as u32, MAPVK_VK_TO_CHAR) },
            0
        );
        assert!(!activate_window(HwndKey(0)));
    }
}
