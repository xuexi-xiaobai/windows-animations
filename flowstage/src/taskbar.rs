//! Demand-driven Windows taskbar UIA button cache & running-app matcher for FlowStage.
//!
//! When the overlay is open (`Win + Tab` or `Alt + Tab`), clicks on the Windows taskbar
//! outside the overlay work area are hit-tested lock-free against [`TaskbarHitMap`] from
//! `WH_MOUSE_LL` so:
//! - clicking a running, restored app's taskbar icon triggers the same exit-to-app animation
//!   as clicking its card inside Mission Control (or activating it in Alt+Tab);
//! - clicking a minimized app's taskbar icon first plays FlowStage's rollback exit animation
//!   back to the pre-overlay state and then restores & activates that app (allowing WinFlow
//!   to animate the restore cleanly above the desktop);
//! - clicking shell chrome (Start/Search/Tray) or an unlaunched pinned app passes the click
//!   through to Windows while rolling FlowStage back out of the way.

use crate::types::{AppGroup, HwndKey, RectPx};
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::thread::{self, JoinHandle};
use windows::core::{w, IUnknown, PCWSTR};
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};
use windows::Win32::System::Threading::{
    GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, TreeScope_Descendants, UIA_ButtonControlTypeId,
    UIA_ListItemControlTypeId,
};
use windows::Win32::UI::WindowsAndMessaging::{FindWindowW, GetWindowRect, IsWindowVisible};

const TASKBAR_CLASS: PCWSTR = w!("Shell_TrayWnd");

/// A matched running application button on the Windows taskbar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TaskbarAppTarget {
    pub rect: RectPx,
    pub hwnd: HwndKey,
    pub is_minimized: bool,
}

/// Classification of a left-click outside the overlay work area.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskbarHit {
    /// Click landed on a taskbar icon belonging to a currently running application.
    App(TaskbarAppTarget),
    /// Click landed on the taskbar, but on shell chrome, empty space, or an unlaunched pinned icon.
    OtherTaskbar,
    /// Click did not land inside the taskbar rectangle.
    Outside,
}

/// Shared hit-test table read synchronously from `WH_MOUSE_LL` (`try_read`, zero COM/alloc).
#[derive(Debug, Clone, Default)]
pub struct TaskbarHitMap {
    pub taskbar_rect: Option<RectPx>,
    pub targets: Vec<TaskbarAppTarget>,
}

impl TaskbarHitMap {
    /// Classify screen coordinates `(pt_x, pt_y)` against the taskbar band and matched app icons.
    pub fn hit_test(&self, pt_x: i32, pt_y: i32) -> TaskbarHit {
        let Some(bar) = self.taskbar_rect else {
            return TaskbarHit::Outside;
        };
        if pt_x < bar.left || pt_x >= bar.right || pt_y < bar.top || pt_y >= bar.bottom {
            return TaskbarHit::Outside;
        }

        let horizontal = bar.width() >= bar.height();
        let mut best: Option<(u8, i64, TaskbarAppTarget)> = None;
        for &target in &self.targets {
            let exact = pt_x >= target.rect.left
                && pt_x < target.rect.right
                && pt_y >= target.rect.top
                && pt_y < target.rect.bottom;
            let prio = if exact {
                0u8
            } else {
                let axis_hit = if horizontal {
                    pt_x >= target.rect.left && pt_x < target.rect.right
                } else {
                    pt_y >= target.rect.top && pt_y < target.rect.bottom
                };
                if axis_hit {
                    1u8
                } else {
                    continue;
                }
            };
            let area = (target.rect.width().max(1) as i64) * (target.rect.height().max(1) as i64);
            let replace = match best {
                None => true,
                Some((bp, ba, _)) => prio < bp || (prio == bp && area < ba),
            };
            if replace {
                best = Some((prio, area, target));
            }
        }

        match best {
            Some((_, _, target)) => TaskbarHit::App(target),
            None => TaskbarHit::OtherTaskbar,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct TaskbarButton {
    pub(crate) name: String,
    pub(crate) automation_id: String,
    pub(crate) rect: RectPx,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct TaskbarSnapshot {
    pub(crate) rect: Option<RectPx>,
    pub(crate) visible: bool,
    pub(crate) buttons: Vec<TaskbarButton>,
}

struct WorkerState {
    pending_refresh: bool,
    pending_groups: Option<Vec<AppGroup>>,
    shutdown: bool,
}

/// Demand-driven UIA taskbar button bridge (0% CPU while idle/hidden).
pub struct TaskbarBridge {
    hit_map: Arc<RwLock<TaskbarHitMap>>,
    snapshot: Arc<RwLock<TaskbarSnapshot>>,
    wake: Arc<(Mutex<WorkerState>, Condvar)>,
    worker: Option<JoinHandle<()>>,
}

impl TaskbarBridge {
    pub fn new() -> Self {
        let hit_map = Arc::new(RwLock::new(TaskbarHitMap::default()));
        let snapshot = Arc::new(RwLock::new(TaskbarSnapshot::default()));
        // Trigger one initial async probe on startup so the first Win+Tab has a warm cache.
        let wake = Arc::new((
            Mutex::new(WorkerState {
                pending_refresh: true,
                pending_groups: None,
                shutdown: false,
            }),
            Condvar::new(),
        ));

        let worker_hit_map = Arc::clone(&hit_map);
        let worker_snapshot = Arc::clone(&snapshot);
        let worker_wake = Arc::clone(&wake);
        let worker = thread::Builder::new()
            .name("flowstage-taskbar".to_string())
            .spawn(move || worker_loop(worker_hit_map, worker_snapshot, worker_wake))
            .ok();

        Self {
            hit_map,
            snapshot,
            wake,
            worker,
        }
    }

    /// Returns the shared hit-test map for `input_hook` to query from `WH_MOUSE_LL`.
    pub fn hit_map(&self) -> Arc<RwLock<TaskbarHitMap>> {
        Arc::clone(&self.hit_map)
    }

    /// Immediately publish hit targets from the cached UIA taskbar snapshot and wake the
    /// background UIA worker to refresh the snapshot with `raw_groups` (including minimized apps).
    pub fn request_refresh_with_groups(&self, raw_groups: Vec<AppGroup>) {
        // 1. Instant publication from warm cached snapshot (0ms latency).
        let cached = self
            .snapshot
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let immediate = build_hit_map(&cached, &raw_groups);
        *self.hit_map.write().unwrap_or_else(|e| e.into_inner()) = immediate;

        // 2. Wake background UIA worker to refresh taskbar buttons & re-publish.
        let (lock, cvar) = &*self.wake;
        if let Ok(mut state) = lock.lock() {
            state.pending_groups = Some(raw_groups);
            state.pending_refresh = true;
            cvar.notify_one();
        }
    }

    /// Clear active running-app targets once the overlay hides (keeps taskbar geometry & UIA cache warm).
    pub fn clear_targets(&self) {
        let (lock, _) = &*self.wake;
        if let Ok(mut state) = lock.lock() {
            state.pending_groups = None;
        }
        let mut guard = self.hit_map.write().unwrap_or_else(|e| e.into_inner());
        guard.targets.clear();
    }
}

impl Default for TaskbarBridge {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for TaskbarBridge {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.wake;
        if let Ok(mut state) = lock.lock() {
            state.shutdown = true;
            state.pending_groups = None;
            cvar.notify_all();
        }
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

fn worker_loop(
    hit_map: Arc<RwLock<TaskbarHitMap>>,
    snapshot: Arc<RwLock<TaskbarSnapshot>>,
    wake: Arc<(Mutex<WorkerState>, Condvar)>,
) {
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
    }

    let session = unsafe { create_uia_session() };

    loop {
        {
            let (lock, cvar) = &*wake;
            let Ok(mut state) = lock.lock() else {
                return;
            };
            while !state.shutdown && !state.pending_refresh {
                match cvar.wait(state) {
                    Ok(g) => state = g,
                    Err(_) => return,
                }
            }
            if state.shutdown {
                return;
            }
            state.pending_refresh = false;
        }

        let next = unsafe { probe_taskbar(session.as_ref().and_then(|s| s.automation.as_ref())) };
        *snapshot.write().unwrap_or_else(|e| e.into_inner()) = next.clone();

        // Only publish app targets if the overlay is still active (`pending_groups` wasn't cleared).
        let still_active_groups = {
            let (lock, _) = &*wake;
            lock.lock().ok().and_then(|s| s.pending_groups.clone())
        };
        let next_map = match still_active_groups {
            Some(ref groups) => build_hit_map(&next, groups),
            None => TaskbarHitMap {
                taskbar_rect: if next.visible { next.rect } else { None },
                targets: Vec::new(),
            },
        };
        *hit_map.write().unwrap_or_else(|e| e.into_inner()) = next_map;
    }
}

struct UiaSession {
    automation: Option<IUIAutomation>,
    owns_init: bool,
}

impl Drop for UiaSession {
    fn drop(&mut self) {
        self.automation = None;
        if self.owns_init {
            unsafe { CoUninitialize() };
        }
    }
}

unsafe fn create_uia_session() -> Option<UiaSession> {
    let init = CoInitializeEx(None, COINIT_MULTITHREADED);
    let owns_init = init.is_ok();
    match CoCreateInstance::<_, IUIAutomation>(
        &CUIAutomation,
        None::<&IUnknown>,
        CLSCTX_INPROC_SERVER,
    ) {
        Ok(automation) => Some(UiaSession {
            automation: Some(automation),
            owns_init,
        }),
        Err(_) => {
            if owns_init {
                CoUninitialize();
            }
            None
        }
    }
}

unsafe fn probe_taskbar(uia: Option<&IUIAutomation>) -> TaskbarSnapshot {
    let hwnd = match FindWindowW(TASKBAR_CLASS, None::<&PCWSTR>) {
        Ok(h) => h,
        Err(_) => return TaskbarSnapshot::default(),
    };
    let mut raw = RECT::default();
    if GetWindowRect(hwnd, &mut raw).is_err() {
        return TaskbarSnapshot::default();
    }
    let rect = RectPx::new(raw.left, raw.top, raw.right, raw.bottom);
    let visible = IsWindowVisible(hwnd).as_bool()
        && rect.width().max(rect.height()) > 100
        && rect.width().min(rect.height()) > 8;
    let buttons = if visible {
        match uia {
            Some(automation) => collect_buttons(automation, hwnd, rect),
            None => Vec::new(),
        }
    } else {
        Vec::new()
    };
    TaskbarSnapshot {
        rect: Some(rect),
        visible,
        buttons,
    }
}

unsafe fn collect_buttons(
    automation: &IUIAutomation,
    hwnd: HWND,
    bar: RectPx,
) -> Vec<TaskbarButton> {
    let mut buttons = Vec::new();
    let Ok(root) = automation.ElementFromHandle(hwnd) else {
        return buttons;
    };
    let Ok(condition) = automation.CreateTrueCondition() else {
        return buttons;
    };
    let Ok(elements) = root.FindAll(TreeScope_Descendants, &condition) else {
        return buttons;
    };
    let Ok(length) = elements.Length() else {
        return buttons;
    };

    for index in 0..length.min(1024) {
        let Ok(element) = elements.GetElement(index) else {
            continue;
        };
        let Ok(control_type) = element.CurrentControlType() else {
            continue;
        };
        if control_type.0 != UIA_ButtonControlTypeId.0
            && control_type.0 != UIA_ListItemControlTypeId.0
        {
            continue;
        }
        let Ok(rect) = element.CurrentBoundingRectangle() else {
            continue;
        };
        let width = rect.right - rect.left;
        let height = rect.bottom - rect.top;
        if width < 16 || height < 16 || width > 600 || height > 200 {
            continue;
        }
        if rect.bottom <= bar.top
            || rect.top >= bar.bottom
            || rect.right <= bar.left
            || rect.left >= bar.right
        {
            continue;
        }
        let Ok(name) = element.CurrentName() else {
            continue;
        };
        let name = String::from_utf16_lossy(name.as_wide())
            .trim()
            .to_lowercase();
        if name.is_empty() {
            continue;
        }
        let automation_id = element
            .CurrentAutomationId()
            .ok()
            .map(|id| String::from_utf16_lossy(id.as_wide()).trim().to_lowercase())
            .unwrap_or_default();

        buttons.push(TaskbarButton {
            name,
            automation_id,
            rect: RectPx::new(rect.left, rect.top, rect.right, rect.bottom),
        });
        if buttons.len() >= 64 {
            break;
        }
    }
    buttons
}

pub(crate) fn build_hit_map(snapshot: &TaskbarSnapshot, groups: &[AppGroup]) -> TaskbarHitMap {
    let taskbar_rect = if snapshot.visible {
        snapshot.rect
    } else {
        None
    };
    if taskbar_rect.is_none() || snapshot.buttons.is_empty() || groups.is_empty() {
        return TaskbarHitMap {
            taskbar_rect,
            targets: Vec::new(),
        };
    }

    let mut targets = Vec::new();
    for btn in &snapshot.buttons {
        if is_shell_chrome_button(btn) {
            continue;
        }
        if let Some((hwnd, is_minimized)) = match_button_to_running_window(btn, groups) {
            targets.push(TaskbarAppTarget {
                rect: btn.rect,
                hwnd,
                is_minimized,
            });
        }
    }

    TaskbarHitMap {
        taskbar_rect,
        targets,
    }
}

fn match_button_to_running_window(
    button: &TaskbarButton,
    groups: &[AppGroup],
) -> Option<(HwndKey, bool)> {
    let mut best: Option<(u8, usize, HwndKey, bool)> = None;

    for group in groups {
        if group.windows.is_empty() {
            continue;
        }
        let process_name = group
            .exe_path
            .as_deref()
            .and_then(|p| Path::new(p).file_name())
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| {
                group
                    .app_id
                    .as_str()
                    .strip_prefix("exe:")
                    .unwrap_or("")
                    .to_string()
            });
        let aumid_lower = group
            .aumid
            .as_deref()
            .map(|s| s.trim().to_lowercase())
            .unwrap_or_default();
        let app_name_lower = group.app_name.trim().to_lowercase();
        let stem = process_stem(&process_name);
        let aliases = process_aliases(&stem);

        // Score the best matching window inside this group (handles ungrouped taskbar buttons
        // where each window has its own title on the taskbar, AND grouped icons).
        let mut group_score = 0u8;
        let mut title_matched_window: Option<(HwndKey, bool, usize)> = None;

        if !aumid_lower.is_empty() && button_matches_aumid(button, &aumid_lower) {
            group_score = group_score.max(100);
        }
        if button_matches_automation_id(button, &process_name, &stem) {
            group_score = group_score.max(90);
        }
        if button_matches_exact_name(button, &app_name_lower, aliases, &stem) {
            group_score = group_score.max(80);
        }
        if button_matches_primary(button, &app_name_lower, aliases) {
            group_score = group_score.max(60);
        }
        if button_matches_stem(button, &stem) {
            group_score = group_score.max(40);
        }

        for w in &group.windows {
            let wt = w.title.trim().to_lowercase();
            if wt.is_empty() {
                continue;
            }
            let win_score = if button_matches_exact_name(button, &wt, &[], "") {
                85u8
            } else if button_matches_primary(button, &wt, &[]) {
                65u8
            } else {
                0u8
            };
            if win_score > 0 {
                if win_score > group_score {
                    group_score = win_score;
                }
                let replace_win = match title_matched_window {
                    None => true,
                    Some((_, _, best_z)) => w.z_order < best_z,
                };
                if replace_win {
                    title_matched_window = Some((w.hwnd, w.is_minimized, w.z_order));
                }
            }
        }

        if group_score == 0 {
            continue;
        }

        // If the button matched a specific window's title directly (ungrouped taskbar), use it;
        // otherwise for a grouped app icon prefer the highest-Z non-minimized (restored) window,
        // and only treat the app as minimized when ALL its windows are minimized.
        let (chosen_hwnd, chosen_minimized, chosen_z) = if let Some((h, m, z)) =
            title_matched_window
        {
            if !m {
                (h, false, z)
            } else if let Some(restored) = group.windows.iter().find(|w| !w.is_minimized) {
                (restored.hwnd, false, restored.z_order)
            } else {
                (h, true, z)
            }
        } else if let Some(restored) = group.windows.iter().find(|w| !w.is_minimized) {
            (restored.hwnd, false, restored.z_order)
        } else {
            let first = &group.windows[0];
            (first.hwnd, first.is_minimized, first.z_order)
        };

        let replace = match best {
            None => true,
            Some((bs, bz, _, _)) => group_score > bs || (group_score == bs && chosen_z < bz),
        };
        if replace {
            best = Some((group_score, chosen_z, chosen_hwnd, chosen_minimized));
        }
    }

    best.map(|(_, _, hwnd, is_min)| (hwnd, is_min))
}

fn is_shell_chrome_button(button: &TaskbarButton) -> bool {
    let aid = button.automation_id.as_str();
    if aid.contains("startbutton")
        || aid.contains("searchbutton")
        || aid.contains("taskviewbutton")
        || aid.contains("widgetsbutton")
        || aid.contains("showdesktop")
        || aid.contains("systemtray")
        || aid.contains("notification")
        || aid.contains("clock")
        || aid.contains("chevron")
    {
        return true;
    }

    let normalized = normalize_button_name(&button.name);
    matches!(
        normalized.as_str(),
        "start"
            | "开始"
            | "search"
            | "搜索"
            | "task view"
            | "任务视图"
            | "widgets"
            | "小组件"
            | "show desktop"
            | "显示桌面"
            | "show hidden icons"
            | "显示隐藏的图标"
            | "copilot"
    )
}

fn process_stem(process_name: &str) -> String {
    let lower = process_name.trim().to_lowercase();
    let file = lower.rsplit(['\\', '/']).next().unwrap_or(&lower);
    file.strip_suffix(".exe").unwrap_or(file).to_string()
}

fn process_aliases(stem: &str) -> &'static [&'static str] {
    if stem.starts_with("t3 code") || stem.starts_with("t3code") {
        return &["t3 code", "t3code", "t3"];
    }
    match stem {
        "msedge" => &["microsoft edge", "edge"],
        "explorer" => &["文件资源管理器", "file explorer", "explorer"],
        "code" => &["visual studio code", "vscode"],
        "windowsterminal" | "wt" => &["终端", "terminal", "windows terminal"],
        "notepad" => &["记事本", "notepad"],
        "mspaint" => &["画图", "paint"],
        "calculatorapp" | "calc" => &["计算器", "calculator"],
        "chrome" => &["google chrome", "chrome"],
        "wechat" | "weixin" => &["微信", "wechat"],
        "qq" | "qqnt" => &["qq"],
        "feishu" | "lark" => &["飞书", "feishu", "lark"],
        "dingtalk" => &["钉钉", "dingtalk"],
        "firefox" => &["firefox", "mozilla firefox"],
        "telegram" => &["telegram"],
        "discord" => &["discord"],
        "wps" => &["wps", "wps office"],
        "t3" | "t3code" | "t3 code" => &["t3 code", "t3code", "t3"],
        "cursor" => &["cursor"],
        "antigravity" => &["antigravity"],
        "electron" => &["electron"],
        "slack" => &["slack"],
        "notion" => &["notion"],
        "obsidian" => &["obsidian"],
        "spotify" => &["spotify"],
        "steam" => &["steam"],
        _ => &[],
    }
}

fn strip_trailing_separator(s: &str) -> &str {
    s.trim_end_matches(|c: char| c.is_whitespace() || c == '-' || c == '–')
}

fn has_separator_boundary(prefix: &str) -> bool {
    prefix.is_empty() || prefix.ends_with(|c: char| c.is_whitespace() || c == '-' || c == '–')
}

fn strip_running_window_suffix(s: &str) -> Option<&str> {
    for unit in ["个运行窗口", "running windows", "running window"] {
        if let Some(before_unit) = s.strip_suffix(unit) {
            let trimmed = before_unit.trim_end();
            let digit_count = trimmed
                .bytes()
                .rev()
                .take_while(|b| b.is_ascii_digit())
                .count();
            if digit_count > 0 {
                let before_digits = &trimmed[..trimmed.len() - digit_count];
                if has_separator_boundary(before_digits) {
                    return Some(strip_trailing_separator(before_digits));
                }
            }
        }
    }
    None
}

fn normalize_button_name(name: &str) -> String {
    let mut current = name.trim().to_lowercase();
    loop {
        let trimmed = current.trim();
        let next = if let Some(prefix) = trimmed.strip_suffix("已固定") {
            Some(strip_trailing_separator(prefix))
        } else if let Some(prefix) = trimmed
            .strip_suffix("pinned")
            .filter(|prefix| has_separator_boundary(prefix))
        {
            Some(strip_trailing_separator(prefix))
        } else {
            strip_running_window_suffix(trimmed)
        };

        match next {
            Some(stripped) => current = stripped.to_string(),
            None => return trimmed.to_string(),
        }
    }
}

fn is_ascii_token_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '+' || c == '#'
}

fn contains_phrase(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() || haystack.len() < needle.len() {
        return false;
    }
    if !needle.is_ascii() {
        return haystack.contains(needle);
    }
    haystack.match_indices(needle).any(|(idx, _)| {
        let before_ok = haystack[..idx]
            .chars()
            .next_back()
            .is_none_or(|c| !is_ascii_token_char(c));
        let after_ok = haystack[idx + needle.len()..]
            .chars()
            .next()
            .is_none_or(|c| !is_ascii_token_char(c));
        before_ok && after_ok
    })
}

fn button_matches_aumid(button: &TaskbarButton, aumid_lower: &str) -> bool {
    if button.automation_id.is_empty() || aumid_lower.is_empty() {
        return false;
    }
    let payload = button
        .automation_id
        .strip_prefix("appid:")
        .unwrap_or(&button.automation_id)
        .trim();
    payload == aumid_lower || payload.contains(aumid_lower)
}

fn button_matches_automation_id(button: &TaskbarButton, process_name: &str, stem: &str) -> bool {
    if button.automation_id.is_empty() {
        return false;
    }
    let process_lower = process_name.trim().to_lowercase();
    let process_lower = process_lower
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(process_lower.as_str());

    let payload = button
        .automation_id
        .strip_prefix("appid:")
        .unwrap_or(&button.automation_id)
        .trim();
    if payload.is_empty() {
        return false;
    }
    let base_payload = payload.split('!').next().unwrap_or(payload).trim();
    if base_payload.is_empty() {
        return false;
    }
    let trailing = base_payload
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(base_payload)
        .trim();
    let trailing_stem = trailing.strip_suffix(".exe").unwrap_or(trailing);

    (!process_lower.is_empty() && trailing == process_lower)
        || (!stem.is_empty() && trailing_stem == stem)
        || (!stem.is_empty()
            && base_payload
                .split(['\\', '/', '.', '_', '-', ' '])
                .any(|tok| tok.strip_suffix(".exe").unwrap_or(tok) == stem))
}

fn button_matches_exact_name(
    button: &TaskbarButton,
    title_lower: &str,
    aliases: &[&str],
    stem: &str,
) -> bool {
    let normalized = normalize_button_name(&button.name);
    if normalized.is_empty() {
        return false;
    }
    (!title_lower.is_empty() && normalized == title_lower)
        || aliases.iter().any(|&a| normalized == a)
        || (!stem.is_empty() && normalized == stem)
}

fn button_matches_primary(button: &TaskbarButton, title_lower: &str, aliases: &[&str]) -> bool {
    let normalized = normalize_button_name(&button.name);
    let matches_title = !title_lower.is_empty()
        && (contains_phrase(&button.name, title_lower)
            || (button.name.len() >= 2 && contains_phrase(title_lower, &button.name))
            || (!normalized.is_empty()
                && (contains_phrase(&normalized, title_lower)
                    || (normalized.len() >= 2 && contains_phrase(title_lower, &normalized)))));
    let matches_alias = aliases
        .iter()
        .any(|a| contains_phrase(&button.name, a) || contains_phrase(&normalized, a));
    matches_title || matches_alias
}

fn button_matches_stem(button: &TaskbarButton, stem: &str) -> bool {
    if stem.is_empty() {
        return false;
    }
    let normalized = normalize_button_name(&button.name);
    if stem == "code" {
        return normalized == stem;
    }
    contains_phrase(&button.name, stem) || contains_phrase(&normalized, stem)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{AppId, WindowEntry};

    fn make_group(
        app_id: &str,
        app_name: &str,
        exe: &str,
        aumid: Option<&str>,
        windows: Vec<(isize, &str, bool, usize)>,
    ) -> AppGroup {
        let primary = HwndKey(windows[0].0);
        AppGroup {
            app_id: AppId::new(app_id),
            app_name: app_name.to_string(),
            exe_path: Some(exe.to_string()),
            aumid: aumid.map(|s| s.to_string()),
            primary_hwnd: primary,
            windows: windows
                .into_iter()
                .map(|(h, title, is_min, z)| WindowEntry {
                    hwnd: HwndKey(h),
                    pid: h as u32,
                    app_id: AppId::new(app_id),
                    app_name: app_name.to_string(),
                    title: title.to_string(),
                    exe_path: Some(exe.to_string()),
                    aumid: aumid.map(|s| s.to_string()),
                    rect: RectPx::new(0, 0, 1200, 800),
                    is_minimized: is_min,
                    is_maximized: false,
                    corner_radius_dp: 8.0,
                    has_custom_shape: false,
                    z_order: z,
                })
                .collect(),
        }
    }

    #[test]
    fn taskbar_hit_map_distinguishes_restored_minimized_pinned_and_chrome() {
        let bar = RectPx::new(0, 1528, 2560, 1600);
        let snap = TaskbarSnapshot {
            rect: Some(bar),
            visible: true,
            buttons: vec![
                TaskbarButton {
                    name: "开始".to_string(),
                    automation_id: "StartButton".to_lowercase(),
                    rect: RectPx::new(900, 1532, 960, 1596),
                },
                TaskbarButton {
                    name: "microsoft edge - 1 个运行窗口".to_string(),
                    automation_id: "appid: msedge".to_string(),
                    rect: RectPx::new(1000, 1532, 1064, 1596),
                },
                TaskbarButton {
                    name: "终端 - 1 个运行窗口".to_string(),
                    automation_id: "appid: microsoft.windowsterminal_8wekyb3d8bbwe!app".to_string(),
                    rect: RectPx::new(1080, 1532, 1144, 1596),
                },
                TaskbarButton {
                    name: "记事本 - 已固定".to_string(),
                    automation_id: "appid: microsoft.windowsnotepad!app".to_string(),
                    rect: RectPx::new(1160, 1532, 1224, 1596),
                },
            ],
        };

        let groups = vec![
            make_group(
                "exe:msedge.exe",
                "Microsoft Edge",
                r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
                None,
                vec![(101, "Docs - Edge", false, 0)],
            ),
            make_group(
                "aumid:microsoft.windowsterminal_8wekyb3d8bbwe!app",
                "Windows Terminal",
                r"C:\Program Files\WindowsApps\WindowsTerminal.exe",
                Some("Microsoft.WindowsTerminal_8wekyb3d8bbwe!App"),
                vec![(202, "PowerShell", true, 1)],
            ),
        ];

        let map = build_hit_map(&snap, &groups);

        // Start button -> OtherTaskbar (never matched as running app)
        assert_eq!(map.hit_test(930, 1560), TaskbarHit::OtherTaskbar);

        // Restored Edge icon (including 2px bottom edge of taskbar band) -> App(101, is_minimized=false)
        assert_eq!(
            map.hit_test(1030, 1598),
            TaskbarHit::App(TaskbarAppTarget {
                rect: RectPx::new(1000, 1532, 1064, 1596),
                hwnd: HwndKey(101),
                is_minimized: false,
            })
        );

        // Minimized Windows Terminal icon -> App(202, is_minimized=true)
        assert_eq!(
            map.hit_test(1110, 1560),
            TaskbarHit::App(TaskbarAppTarget {
                rect: RectPx::new(1080, 1532, 1144, 1596),
                hwnd: HwndKey(202),
                is_minimized: true,
            })
        );

        // Pinned unlaunched Notepad -> OtherTaskbar (passes through to launch + cancels overlay)
        assert_eq!(map.hit_test(1190, 1560), TaskbarHit::OtherTaskbar);

        // Above taskbar -> Outside
        assert_eq!(map.hit_test(1030, 1400), TaskbarHit::Outside);
    }

    #[test]
    fn mixed_group_prefers_restored_window_over_minimized_window() {
        let bar = RectPx::new(0, 1528, 2560, 1600);
        let snap = TaskbarSnapshot {
            rect: Some(bar),
            visible: true,
            buttons: vec![TaskbarButton {
                name: "visual studio code - 2 个运行窗口".to_string(),
                automation_id: "appid: code.exe".to_string(),
                rect: RectPx::new(1000, 1532, 1064, 1596),
            }],
        };

        let groups = vec![make_group(
            "exe:code.exe",
            "Visual Studio Code",
            r"C:\Users\me\AppData\Local\Programs\Microsoft VS Code\Code.exe",
            None,
            vec![(301, "MinimizedProj", true, 0), (302, "ActiveProj", false, 1)],
        )];

        let map = build_hit_map(&snap, &groups);
        assert_eq!(
            map.hit_test(1030, 1560),
            TaskbarHit::App(TaskbarAppTarget {
                rect: RectPx::new(1000, 1532, 1064, 1596),
                hwnd: HwndKey(302),
                is_minimized: false,
            })
        );
    }
}
