use crate::types::{MonitorInfo, PointPx, RectPx};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::thread::{self, JoinHandle};
use std::time::Duration;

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

const REFRESH_PERIOD_MS: u64 = 1500;
const REFRESH_SLICE_MS: u64 = 250;
const TASKBAR_CLASS: windows::core::PCWSTR = w!("Shell_TrayWnd");

#[derive(Clone)]
pub(crate) struct TaskbarButton {
    /// Lowercased UIA name (window title / app label).
    name: String,
    /// Lowercased UIA AutomationId (e.g., `appid: ...`), empty if unavailable.
    automation_id: String,
    rect: RectPx,
    center_x: f32,
    center_y: f32,
    width: f32,
    height: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TaskbarEdge {
    Bottom,
    Top,
    Left,
    Right,
}

fn detect_taskbar_edge(bar: RectPx, monitor_rect: RectPx) -> TaskbarEdge {
    if bar.width() >= bar.height() {
        if bar.center().y < monitor_rect.center().y {
            TaskbarEdge::Top
        } else {
            TaskbarEdge::Bottom
        }
    } else if bar.center().x < monitor_rect.center().x {
        TaskbarEdge::Left
    } else {
        TaskbarEdge::Right
    }
}

fn edge_anchor(bar: RectPx, monitor_rect: RectPx, x: i32, y: i32) -> PointPx {
    match detect_taskbar_edge(bar, monitor_rect) {
        TaskbarEdge::Top => PointPx { x, y: bar.bottom },
        TaskbarEdge::Bottom => PointPx { x, y: bar.top },
        TaskbarEdge::Left => PointPx { x: bar.right, y },
        TaskbarEdge::Right => PointPx { x: bar.left, y },
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskbarClickMatch {
    MatchesForeground,
    MatchesOtherButton,
    Unknown,
}

#[derive(Clone, Default)]
pub(crate) struct TaskbarSnapshot {
    pub(crate) rect: Option<RectPx>,
    pub(crate) visible: bool,
    pub(crate) buttons: Vec<TaskbarButton>,
}

/// Resolves a minimize/restore target point on the Windows taskbar.
///
/// A background thread refreshes taskbar geometry (and best-effort UIA button
/// boxes) every ~1.5s. `resolve_anchor` only reads the cached snapshot, so it
/// never blocks the caller on UIA / Win32 calls.
pub struct TaskbarLocator {
    snapshot: Arc<RwLock<TaskbarSnapshot>>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl TaskbarLocator {
    pub fn new() -> Self {
        let snapshot = Arc::new(RwLock::new(TaskbarSnapshot::default()));
        let stop = Arc::new(AtomicBool::new(false));

        let worker = {
            let snapshot = Arc::clone(&snapshot);
            let stop = Arc::clone(&stop);
            thread::Builder::new()
                .name("winflow-taskbar".to_string())
                .spawn(move || refresh_loop(snapshot, stop))
                .ok()
        };

        Self {
            snapshot,
            stop,
            worker,
        }
    }

    /// Never blocks: reads the cached taskbar snapshot only.
    ///
    /// Priority:
    /// 1. Cursor inside the taskbar on a matching app button -> that button's geometric center.
    /// 2. Any cached UIA taskbar button matching the window (AutomationId / title / alias / stem) -> its geometric center.
    /// 3. Cursor inside the taskbar on an unrecognized non-chrome button -> that button's geometric center.
    /// 4. Cursor on empty taskbar space or shell chrome -> cursor edge anchor.
    /// 5. Geometry fallback (clamped window center on the taskbar edge).
    pub fn resolve_anchor(
        &self,
        process_name: &str,
        title: &str,
        window_rect: RectPx,
        cursor: PointPx,
        monitor: MonitorInfo,
    ) -> (PointPx, f32) {
        let state = match self.snapshot.read() {
            Ok(guard) => guard.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        };

        resolve_anchor_from_snapshot(&state, process_name, title, window_rect, cursor, monitor)
    }

    /// Never blocks: reads the cached taskbar snapshot only.
    ///
    /// Returns `true` only when cached UIA buttons exist, `cursor` lies within
    /// a button's rectangle, and that button matches `(process_name, title)`.
    #[allow(dead_code)]
    pub fn is_cursor_on_window_button(
        &self,
        cursor: PointPx,
        process_name: &str,
        title: &str,
    ) -> bool {
        let state = match self.snapshot.read() {
            Ok(guard) => guard.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        };

        is_cursor_on_window_button_in_snapshot(&state, cursor, process_name, title)
    }

    /// Never blocks: reads the cached taskbar snapshot only.
    ///
    /// Classifies a taskbar click against the foreground window, other tracked
    /// windows, and known shell chrome controls.
    pub fn classify_taskbar_click(
        &self,
        cursor: PointPx,
        fg_process: &str,
        fg_title: &str,
        other_windows: &[(String, String)],
    ) -> TaskbarClickMatch {
        let state = match self.snapshot.read() {
            Ok(guard) => guard.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        };

        classify_taskbar_click_in_snapshot(&state, cursor, fg_process, fg_title, other_windows)
    }

    #[cfg(test)]
    pub(crate) fn with_snapshot_for_test(snapshot: TaskbarSnapshot) -> Self {
        Self {
            snapshot: Arc::new(RwLock::new(snapshot)),
            stop: Arc::new(AtomicBool::new(true)),
            worker: None,
        }
    }
}

#[allow(dead_code)]
fn is_cursor_on_window_button_in_snapshot(
    state: &TaskbarSnapshot,
    cursor: PointPx,
    process_name: &str,
    title: &str,
) -> bool {
    if !state.visible || state.buttons.is_empty() {
        return false;
    }

    let button = if let Some(bar) = state.rect {
        if !point_in_rect(cursor, bar) {
            return false;
        }
        let edge = if bar.width() >= bar.height() {
            TaskbarEdge::Bottom
        } else {
            TaskbarEdge::Left
        };
        find_best_button_at_cursor(&state.buttons, cursor, edge, |_| true)
    } else {
        state
            .buttons
            .iter()
            .find(|button| point_in_rect(cursor, button.rect))
    };

    button.is_some_and(|button| button_matches(button, process_name, title))
}

fn is_shell_chrome_button_name(name: &str) -> bool {
    let lower = name.trim().to_lowercase();
    if lower.is_empty() {
        return false;
    }

    // Exact or prefix CJK shell chrome labels
    if ["开始", "搜索", "聊天"].iter().any(|kw| lower.starts_with(kw)) {
        return true;
    }

    // Unambiguous CJK / multi-word shell chrome labels
    if [
        "任务视图",
        "小组件",
        "显示桌面",
        "系统托盘",
        "通知",
        "显示隐藏的图标",
        "网络",
        "音量",
        "电源",
        "时钟",
        "电池",
        "输入指示",
        "托盘",
        "task view",
        "show desktop",
        "show hidden icons",
        "system tray",
    ]
    .iter()
    .any(|kw| lower.contains(kw))
    {
        return true;
    }

    // Word-level ASCII shell chrome labels (avoids false positives like "wechat" matching "chat")
    lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|word| {
            matches!(
                word,
                "start"
                    | "search"
                    | "widgets"
                    | "chat"
                    | "notification"
                    | "notifications"
                    | "tray"
                    | "clock"
                    | "volume"
                    | "network"
                    | "battery"
                    | "power"
                    | "chevron"
                    | "overflow"
            )
        })
}

fn is_shell_chrome_button(button: &TaskbarButton) -> bool {
    if button.automation_id.starts_with("appid:") {
        return false;
    }
    if !button.automation_id.is_empty()
        && [
            "trayicon",
            "systemtray",
            "startbutton",
            "searchbutton",
            "taskview",
            "widgets",
            "notification",
            "inputindicator",
        ]
        .iter()
        .any(|kw| button.automation_id.contains(kw))
    {
        return true;
    }
    is_shell_chrome_button_name(&normalize_button_name(&button.name))
}

fn classify_taskbar_click_in_snapshot(
    state: &TaskbarSnapshot,
    cursor: PointPx,
    fg_process: &str,
    fg_title: &str,
    other_windows: &[(String, String)],
) -> TaskbarClickMatch {
    let hit_button = if let Some(bar) = state.rect {
        if !point_in_rect(cursor, bar) {
            return TaskbarClickMatch::MatchesOtherButton;
        }
        let edge = if bar.width() >= bar.height() {
            TaskbarEdge::Bottom
        } else {
            TaskbarEdge::Left
        };
        find_best_button_at_cursor(&state.buttons, cursor, edge, |_| true)
    } else {
        state
            .buttons
            .iter()
            .find(|button| point_in_rect(cursor, button.rect))
    };

    if let Some(btn) = hit_button {
        if button_matches(btn, fg_process, fg_title) {
            return TaskbarClickMatch::MatchesForeground;
        }
        if other_windows
            .iter()
            .any(|(proc_name, title)| button_matches(btn, proc_name, title))
        {
            return TaskbarClickMatch::MatchesOtherButton;
        }
        if is_shell_chrome_button(btn) {
            return TaskbarClickMatch::MatchesOtherButton;
        }
        return TaskbarClickMatch::Unknown;
    }

    if state.buttons.is_empty() {
        TaskbarClickMatch::Unknown
    } else {
        TaskbarClickMatch::MatchesOtherButton
    }
}

fn button_anchor(bar: RectPx, monitor_rect: RectPx, button: &TaskbarButton) -> (PointPx, f32) {
    let edge = detect_taskbar_edge(bar, monitor_rect);
    let anchor = edge_anchor(
        bar,
        monitor_rect,
        button.center_x.round() as i32,
        button.center_y.round() as i32,
    );
    let slot_extent = match edge {
        TaskbarEdge::Top | TaskbarEdge::Bottom => button.width,
        TaskbarEdge::Left | TaskbarEdge::Right => button.height,
    };
    (anchor, slot_extent.clamp(36.0, 120.0))
}

fn find_best_button_at_cursor<'a>(
    buttons: &'a [TaskbarButton],
    cursor: PointPx,
    edge: TaskbarEdge,
    mut pred: impl FnMut(&TaskbarButton) -> bool,
) -> Option<&'a TaskbarButton> {
    let mut best: Option<(u8, f32, &'a TaskbarButton)> = None;

    for button in buttons {
        if !pred(button) {
            continue;
        }

        let priority = if point_in_rect(cursor, button.rect) {
            0
        } else {
            let axis_hit = match edge {
                TaskbarEdge::Top | TaskbarEdge::Bottom => {
                    cursor.x >= button.rect.left && cursor.x < button.rect.right
                }
                TaskbarEdge::Left | TaskbarEdge::Right => {
                    cursor.y >= button.rect.top && cursor.y < button.rect.bottom
                }
            };
            if axis_hit {
                1
            } else {
                continue;
            }
        };

        let area = button.width * button.height;
        let replace = match best {
            None => true,
            Some((best_prio, best_area, _)) => {
                priority < best_prio || (priority == best_prio && area < best_area)
            }
        };
        if replace {
            best = Some((priority, area, button));
        }
    }

    best.map(|(_, _, button)| button)
}

fn resolve_anchor_from_snapshot(
    state: &TaskbarSnapshot,
    process_name: &str,
    title: &str,
    window_rect: RectPx,
    cursor: PointPx,
    monitor: MonitorInfo,
) -> (PointPx, f32) {
    if let Some(bar) = state.rect {
        let edge = detect_taskbar_edge(bar, monitor.rect);
        let cursor_in_bar = point_in_rect(cursor, bar);

        if state.visible {
            // Priority 1: Cursor inside a matching app button -> snap to its exact center
            // (also disambiguates ungrouped multi-window buttons).
            if cursor_in_bar {
                if let Some(btn) = find_best_button_at_cursor(&state.buttons, cursor, edge, |b| {
                    button_matches(b, process_name, title)
                }) {
                    return button_anchor(bar, monitor.rect, btn);
                }
            }

            // Priority 2: Any matching app button in the taskbar -> snap to its center
            // (handles titlebar minimize, Win+Down, or fast mouse movement onto a neighbor icon).
            if let Some(btn) = find_button(&state.buttons, process_name, title) {
                return button_anchor(bar, monitor.rect, btn);
            }

            // Priority 3: Cursor inside an unrecognized non-chrome taskbar button -> snap to its center.
            if cursor_in_bar {
                if let Some(btn) = find_best_button_at_cursor(&state.buttons, cursor, edge, |b| {
                    !is_shell_chrome_button(b)
                }) {
                    return button_anchor(bar, monitor.rect, btn);
                }
            }
        }

        // Priority 4: Empty taskbar space, shell chrome, or empty UIA list -> cursor edge anchor.
        if cursor_in_bar {
            return (edge_anchor(bar, monitor.rect, cursor.x, cursor.y), 48.0);
        }
    }

    // Priority 5: Geometry fallback.
    fallback_anchor(
        window_rect,
        if state.visible { state.rect } else { None },
        monitor,
    )
}

impl Default for TaskbarLocator {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for TaskbarLocator {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(worker) = self.worker.take() {
            // The worker checks `stop` every 250ms, so this cannot stall exit.
            let _ = worker.join();
        }
    }
}

fn refresh_loop(snapshot: Arc<RwLock<TaskbarSnapshot>>, stop: Arc<AtomicBool>) {
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
    }

    // Best-effort UIA session. If COM/UIA is unavailable we keep refreshing
    // plain Win32 taskbar geometry and never touch UIA again.
    let session = unsafe { create_uia_session() };

    loop {
        if stop.load(Ordering::Relaxed) {
            return;
        }

        let next = unsafe { probe_taskbar(session.as_ref().and_then(|s| s.automation.as_ref())) };
        match snapshot.write() {
            Ok(mut guard) => *guard = next,
            Err(poisoned) => *poisoned.into_inner() = next,
        }

        // Sleep in short slices so Drop does not wait a full refresh period.
        let slices = REFRESH_PERIOD_MS / REFRESH_SLICE_MS;
        for _ in 0..slices {
            if stop.load(Ordering::Relaxed) {
                return;
            }
            thread::sleep(Duration::from_millis(REFRESH_SLICE_MS));
        }
    }
}

struct UiaSession {
    automation: Option<IUIAutomation>,
    owns_init: bool,
}

impl Drop for UiaSession {
    fn drop(&mut self) {
        // Release the COM interface BEFORE uninitializing COM on this thread.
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
        Ok(hwnd) => hwnd,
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

/// Enumerates taskbar buttons via UIA. Any COM/UIA failure simply yields an
/// empty list; the caller falls back to geometry.
unsafe fn collect_buttons(
    automation: &IUIAutomation,
    hwnd: HWND,
    bar: RectPx,
) -> Vec<TaskbarButton> {
    let mut buttons = Vec::new();

    let root = match automation.ElementFromHandle(hwnd) {
        Ok(root) => root,
        Err(_) => return buttons,
    };
    let condition = match automation.CreateTrueCondition() {
        Ok(condition) => condition,
        Err(_) => return buttons,
    };
    let elements = match root.FindAll(TreeScope_Descendants, &condition) {
        Ok(elements) => elements,
        Err(_) => return buttons,
    };
    let length = match elements.Length() {
        Ok(length) => length,
        Err(_) => return buttons,
    };

    for index in 0..length.min(1024) {
        let element = match elements.GetElement(index) {
            Ok(element) => element,
            Err(_) => continue,
        };

        // Taskbar app buttons are Buttons or ListItems inside the taskbar band.
        let control_type = match element.CurrentControlType() {
            Ok(control_type) => control_type,
            Err(_) => continue,
        };
        if control_type.0 != UIA_ButtonControlTypeId.0
            && control_type.0 != UIA_ListItemControlTypeId.0
        {
            continue;
        }

        let rect = match element.CurrentBoundingRectangle() {
            Ok(rect) => rect,
            Err(_) => continue,
        };
        let width = rect.right - rect.left;
        let height = rect.bottom - rect.top;
        if width < 16 || height < 16 || width > 600 || height > 200 {
            continue;
        }
        // Keep only elements that actually overlap the taskbar band.
        if rect.bottom <= bar.top
            || rect.top >= bar.bottom
            || rect.right <= bar.left
            || rect.left >= bar.right
        {
            continue;
        }

        let name = match element.CurrentName() {
            Ok(name) => name,
            Err(_) => continue,
        };
        let name = String::from_utf16_lossy(name.as_wide());
        let name = name.trim().to_lowercase();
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
            center_x: (rect.left + rect.right) as f32 / 2.0,
            center_y: (rect.top + rect.bottom) as f32 / 2.0,
            width: width as f32,
            height: height as f32,
        });

        if buttons.len() >= 64 {
            break;
        }
    }

    buttons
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

fn button_matches(button: &TaskbarButton, process_name: &str, title: &str) -> bool {
    let title_lower = title.trim().to_lowercase();
    let stem = process_stem(process_name);
    let aliases = process_aliases(&stem);
    button_matches_automation_id(button, process_name, &stem)
        || button_matches_exact_name(button, &title_lower, aliases, &stem)
        || button_matches_primary(button, &title_lower, aliases)
        || button_matches_stem(button, &stem)
}

fn find_button<'a>(
    buttons: &'a [TaskbarButton],
    process_name: &str,
    title: &str,
) -> Option<&'a TaskbarButton> {
    let title_lower = title.trim().to_lowercase();
    let stem = process_stem(process_name);
    let aliases = process_aliases(&stem);

    // Pass 1: exact / token match on UIA AutomationId (AppId path or package)
    if let Some(btn) = buttons
        .iter()
        .find(|button| button_matches_automation_id(button, process_name, &stem))
    {
        return Some(btn);
    }

    // Pass 2: exact normalized button name match (title / alias / stem)
    if let Some(btn) = buttons
        .iter()
        .find(|button| button_matches_exact_name(button, &title_lower, aliases, &stem))
    {
        return Some(btn);
    }

    // Pass 3: whole-phrase match on window title or known localized app aliases
    if let Some(btn) = buttons
        .iter()
        .find(|button| button_matches_primary(button, &title_lower, aliases))
    {
        return Some(btn);
    }

    // Pass 4: fallback whole-phrase match on process stem
    buttons
        .iter()
        .find(|button| button_matches_stem(button, &stem))
}

fn process_stem(process_name: &str) -> String {
    let lower = process_name.trim().to_lowercase();
    let base = lower
        .rsplit(|c| c == '\\' || c == '/')
        .next()
        .unwrap_or(lower.as_str());
    base.strip_suffix(".exe").unwrap_or(base).to_string()
}

fn fallback_anchor(
    window_rect: RectPx,
    bar: Option<RectPx>,
    monitor: MonitorInfo,
) -> (PointPx, f32) {
    match bar {
        Some(bar) => {
            let edge = detect_taskbar_edge(bar, monitor.rect);
            let anchor = match edge {
                TaskbarEdge::Top | TaskbarEdge::Bottom => {
                    let min_x = bar.left + 80;
                    let max_x = bar.right - 200;
                    let center_x = window_rect.center().x;
                    let x = if max_x >= min_x {
                        center_x.clamp(min_x, max_x)
                    } else {
                        (bar.left + bar.right) / 2
                    };
                    edge_anchor(bar, monitor.rect, x, bar.center().y)
                }
                TaskbarEdge::Left | TaskbarEdge::Right => {
                    let min_y = bar.top + 80;
                    let max_y = bar.bottom - 200;
                    let center_y = window_rect.center().y;
                    let y = if max_y >= min_y {
                        center_y.clamp(min_y, max_y)
                    } else {
                        (bar.top + bar.bottom) / 2
                    };
                    edge_anchor(bar, monitor.rect, bar.center().x, y)
                }
            };
            (anchor, 56.0)
        }
        None => (
            PointPx {
                x: monitor.rect.center().x,
                y: monitor.rect.bottom - 48,
            },
            56.0,
        ),
    }
}

fn point_in_rect(point: PointPx, rect: RectPx) -> bool {
    point.x >= rect.left
        && point.x < rect.right
        && point.y >= rect.top
        && point.y < rect.bottom
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_monitor() -> MonitorInfo {
        MonitorInfo {
            rect: RectPx::new(0, 0, 1920, 1080),
            width: 1920,
            height: 1080,
            refresh_hz: 60,
        }
    }

    fn make_button(
        name: &str,
        center_x: f32,
        center_y: f32,
        width: f32,
        height: f32,
    ) -> TaskbarButton {
        make_button_with_id(name, "", center_x, center_y, width, height)
    }

    fn make_button_with_id(
        name: &str,
        automation_id: &str,
        center_x: f32,
        center_y: f32,
        width: f32,
        height: f32,
    ) -> TaskbarButton {
        let half_w = (width / 2.0).round() as i32;
        let half_h = (height / 2.0).round() as i32;
        let cx = center_x.round() as i32;
        let cy = center_y.round() as i32;
        TaskbarButton {
            name: name.into(),
            automation_id: automation_id.trim().to_lowercase(),
            rect: RectPx::new(cx - half_w, cy - half_h, cx + half_w, cy + half_h),
            center_x,
            center_y,
            width,
            height,
        }
    }

    #[test]
    fn resolves_all_four_taskbar_edges_for_cursor_button_and_fallback() {
        let monitor = test_monitor();
        let window_rect = RectPx::new(300, 200, 1100, 900); // center (700, 550)

        let cases = [
            (
                "bottom",
                RectPx::new(0, 1032, 1920, 1080),
                PointPx { x: 450, y: 1055 },
                PointPx { x: 450, y: 1032 },
                PointPx { x: 605, y: 1056 },
                make_button("notepad", 620.0, 1056.0, 60.0, 44.0),
                PointPx { x: 620, y: 1032 },
                60.0,
                PointPx { x: 700, y: 1032 },
            ),
            (
                "top",
                RectPx::new(0, 0, 1920, 48),
                PointPx { x: 450, y: 24 },
                PointPx { x: 450, y: 48 },
                PointPx { x: 635, y: 24 },
                make_button("notepad", 620.0, 24.0, 64.0, 44.0),
                PointPx { x: 620, y: 48 },
                64.0,
                PointPx { x: 700, y: 48 },
            ),
            (
                "left",
                RectPx::new(0, 0, 62, 1080),
                PointPx { x: 30, y: 410 },
                PointPx { x: 62, y: 410 },
                PointPx { x: 31, y: 345 },
                make_button("notepad", 31.0, 360.0, 52.0, 48.0),
                PointPx { x: 62, y: 360 },
                48.0,
                PointPx { x: 62, y: 550 },
            ),
            (
                "right",
                RectPx::new(1858, 0, 1920, 1080),
                PointPx { x: 1890, y: 410 },
                PointPx { x: 1858, y: 410 },
                PointPx { x: 1889, y: 375 },
                make_button("notepad", 1889.0, 360.0, 52.0, 50.0),
                PointPx { x: 1858, y: 360 },
                50.0,
                PointPx { x: 1858, y: 550 },
            ),
        ];

        for (
            name,
            bar,
            empty_bar_cursor,
            expected_cursor_anchor,
            cursor_in_button,
            button,
            expected_button_anchor,
            expected_slot,
            expected_fallback_anchor,
        ) in cases
        {
            let snap = TaskbarSnapshot {
                rect: Some(bar),
                visible: true,
                buttons: vec![button],
            };

            // 1. Cursor in empty taskbar space for an unmatched app -> cursor edge anchor
            let (anchor, slot) = resolve_anchor_from_snapshot(
                &snap,
                "other.exe",
                "Unmatched",
                window_rect,
                empty_bar_cursor,
                monitor,
            );
            assert_eq!(anchor, expected_cursor_anchor, "{name} empty bar cursor anchor");
            assert_eq!(slot, 48.0, "{name} empty bar cursor slot");

            // 2. Cursor inside matched icon (off-center) -> snaps to icon geometric center
            let (anchor, slot) = resolve_anchor_from_snapshot(
                &snap,
                "notepad.exe",
                "Notepad",
                window_rect,
                cursor_in_button,
                monitor,
            );
            assert_eq!(anchor, expected_button_anchor, "{name} in-button snap anchor");
            assert_eq!(slot, expected_slot, "{name} in-button snap slot");

            // 3. UIA matched button with cursor outside taskbar
            let outside_cursor = PointPx { x: 900, y: 500 };
            let (anchor, slot) = resolve_anchor_from_snapshot(
                &snap,
                "notepad.exe",
                "Notepad",
                window_rect,
                outside_cursor,
                monitor,
            );
            assert_eq!(anchor, expected_button_anchor, "{name} button anchor");
            assert_eq!(slot, expected_slot, "{name} button slot");

            // 4. Unmatched app with outside cursor -> geometry fallback
            let (anchor, slot) = resolve_anchor_from_snapshot(
                &snap,
                "other.exe",
                "Unmatched",
                window_rect,
                outside_cursor,
                monitor,
            );
            assert_eq!(anchor, expected_fallback_anchor, "{name} fallback anchor");
            assert_eq!(slot, 56.0, "{name} fallback slot");
        }
    }

    #[test]
    fn cursor_on_window_button_matches_only_own_button() {
        let bar = RectPx::new(0, 1032, 1920, 1080);
        let notepad_btn = TaskbarButton {
            name: "notepad".into(),
            automation_id: String::new(),
            rect: RectPx::new(500, 1034, 560, 1078),
            center_x: 530.0,
            center_y: 1056.0,
            width: 60.0,
            height: 44.0,
        };
        let code_btn = TaskbarButton {
            name: "visual studio code".into(),
            automation_id: String::new(),
            rect: RectPx::new(570, 1034, 630, 1078),
            center_x: 600.0,
            center_y: 1056.0,
            width: 60.0,
            height: 44.0,
        };
        let locator = TaskbarLocator::with_snapshot_for_test(TaskbarSnapshot {
            rect: Some(bar),
            visible: true,
            buttons: vec![notepad_btn, code_btn],
        });

        // Own button -> true
        assert!(locator.is_cursor_on_window_button(
            PointPx { x: 525, y: 1056 },
            "notepad.exe",
            "notes.txt - Notepad",
        ));

        // Different app's button -> false (prevents holding wrong foreground window on restore click)
        assert!(!locator.is_cursor_on_window_button(
            PointPx { x: 600, y: 1056 },
            "notepad.exe",
            "notes.txt - Notepad",
        ));

        // Empty taskbar space -> false
        assert!(!locator.is_cursor_on_window_button(
            PointPx { x: 900, y: 1056 },
            "notepad.exe",
            "notes.txt - Notepad",
        ));

        // Outside taskbar -> false
        assert!(!locator.is_cursor_on_window_button(
            PointPx { x: 525, y: 500 },
            "notepad.exe",
            "notes.txt - Notepad",
        ));

        // Empty UIA button list -> false (never hold wrong window when UIA is unavailable)
        let empty_locator = TaskbarLocator::with_snapshot_for_test(TaskbarSnapshot {
            rect: Some(bar),
            visible: true,
            buttons: Vec::new(),
        });
        assert!(!empty_locator.is_cursor_on_window_button(
            PointPx { x: 525, y: 1056 },
            "notepad.exe",
            "notes.txt - Notepad",
        ));
    }

    #[test]
    fn classify_taskbar_click_handles_foreground_other_chrome_empty_and_unknown() {
        let bar = RectPx::new(0, 1032, 1920, 1080);
        let start_btn = make_button("开始", 120.0, 1056.0, 48.0, 44.0);
        let search_btn = make_button("search", 180.0, 1056.0, 48.0, 44.0);
        let notepad_btn = make_button("notepad", 530.0, 1056.0, 60.0, 44.0);
        let code_btn = make_button("visual studio code", 600.0, 1056.0, 60.0, 44.0);
        let localized_btn = make_button("自定义应用窗口", 670.0, 1056.0, 60.0, 44.0);
        let wechat_btn = make_button("微信", 740.0, 1056.0, 60.0, 44.0);
        let wechat_en_btn = make_button("wechat", 810.0, 1056.0, 60.0, 44.0);

        let locator = TaskbarLocator::with_snapshot_for_test(TaskbarSnapshot {
            rect: Some(bar),
            visible: true,
            buttons: vec![
                start_btn,
                search_btn,
                notepad_btn,
                code_btn,
                localized_btn,
                wechat_btn,
                wechat_en_btn,
            ],
        });

        let others = vec![
            ("Code.exe".to_string(), "main.rs - Visual Studio Code".to_string()),
            ("explorer.exe".to_string(), "Documents".to_string()),
        ];

        // 1. Clicking foreground app's button -> MatchesForeground
        assert_eq!(
            locator.classify_taskbar_click(
                PointPx { x: 530, y: 1056 },
                "notepad.exe",
                "notes.txt - Notepad",
                &others,
            ),
            TaskbarClickMatch::MatchesForeground
        );

        // 2. Clicking WeChat (Chinese or English label) when WeChat is foreground -> MatchesForeground
        assert_eq!(
            locator.classify_taskbar_click(
                PointPx { x: 740, y: 1056 },
                "Weixin.exe",
                "Some Chat",
                &others,
            ),
            TaskbarClickMatch::MatchesForeground
        );
        assert_eq!(
            locator.classify_taskbar_click(
                PointPx { x: 810, y: 1056 },
                "WeChat.exe",
                "Some Chat",
                &others,
            ),
            TaskbarClickMatch::MatchesForeground
        );

        // 3. Clicking another tracked app's button -> MatchesOtherButton
        assert_eq!(
            locator.classify_taskbar_click(
                PointPx { x: 600, y: 1056 },
                "notepad.exe",
                "notes.txt - Notepad",
                &others,
            ),
            TaskbarClickMatch::MatchesOtherButton
        );

        // 4. Clicking shell chrome (Start / Search) -> MatchesOtherButton
        assert_eq!(
            locator.classify_taskbar_click(
                PointPx { x: 120, y: 1056 },
                "notepad.exe",
                "notes.txt - Notepad",
                &others,
            ),
            TaskbarClickMatch::MatchesOtherButton
        );
        assert_eq!(
            locator.classify_taskbar_click(
                PointPx { x: 180, y: 1056 },
                "notepad.exe",
                "notes.txt - Notepad",
                &others,
            ),
            TaskbarClickMatch::MatchesOtherButton
        );

        // 5. Clicking empty taskbar space when UIA list is populated -> MatchesOtherButton
        assert_eq!(
            locator.classify_taskbar_click(
                PointPx { x: 1100, y: 1056 },
                "notepad.exe",
                "notes.txt - Notepad",
                &others,
            ),
            TaskbarClickMatch::MatchesOtherButton
        );

        // 6. Clicking an unmatched localized/Electron app button -> Unknown
        assert_eq!(
            locator.classify_taskbar_click(
                PointPx { x: 670, y: 1056 },
                "custom_electron.exe",
                "Dashboard",
                &others,
            ),
            TaskbarClickMatch::Unknown
        );

        // 7. Regression: "wechat" button when WeChat is NOT matched must NOT be mistaken for
        //    shell chrome "chat" -> Unknown (not MatchesOtherButton)
        assert_eq!(
            locator.classify_taskbar_click(
                PointPx { x: 810, y: 1056 },
                "custom_electron.exe",
                "Dashboard",
                &others,
            ),
            TaskbarClickMatch::Unknown
        );

        // 8. Empty UIA button list -> Unknown
        let empty_locator = TaskbarLocator::with_snapshot_for_test(TaskbarSnapshot {
            rect: Some(bar),
            visible: true,
            buttons: Vec::new(),
        });
        assert_eq!(
            empty_locator.classify_taskbar_click(
                PointPx { x: 530, y: 1056 },
                "notepad.exe",
                "notes.txt - Notepad",
                &others,
            ),
            TaskbarClickMatch::Unknown
        );
    }

    #[test]
    fn clicking_across_icon_edges_snaps_to_exact_icon_center() {
        let monitor = test_monitor();
        let window_rect = RectPx::new(200, 120, 1000, 820);

        // Bottom horizontal taskbar
        let bottom_bar = RectPx::new(0, 1032, 1920, 1080);
        let bottom_btn = make_button("notepad", 620.0, 1056.0, 60.0, 44.0);
        let bottom_snap = TaskbarSnapshot {
            rect: Some(bottom_bar),
            visible: true,
            buttons: vec![bottom_btn],
        };
        for cursor in [
            PointPx { x: 590, y: 1056 }, // left edge
            PointPx { x: 620, y: 1056 }, // center
            PointPx { x: 649, y: 1056 }, // right edge
        ] {
            let (anchor, slot) = resolve_anchor_from_snapshot(
                &bottom_snap,
                "notepad.exe",
                "notes.txt - Notepad",
                window_rect,
                cursor,
                monitor,
            );
            assert_eq!(anchor, PointPx { x: 620, y: 1032 });
            assert_eq!(slot, 60.0);
        }

        // Left vertical taskbar
        let left_bar = RectPx::new(0, 0, 62, 1080);
        let left_btn = make_button("notepad", 31.0, 360.0, 52.0, 48.0);
        let left_snap = TaskbarSnapshot {
            rect: Some(left_bar),
            visible: true,
            buttons: vec![left_btn],
        };
        for cursor in [
            PointPx { x: 31, y: 336 }, // top edge
            PointPx { x: 31, y: 360 }, // center
            PointPx { x: 31, y: 383 }, // bottom edge
        ] {
            let (anchor, slot) = resolve_anchor_from_snapshot(
                &left_snap,
                "notepad.exe",
                "notes.txt - Notepad",
                window_rect,
                cursor,
                monitor,
            );
            assert_eq!(anchor, PointPx { x: 62, y: 360 });
            assert_eq!(slot, 48.0);
        }
    }

    #[test]
    fn clicking_bar_padding_above_or_below_icon_snaps_to_icon_center() {
        let monitor = test_monitor();
        let window_rect = RectPx::new(200, 120, 1000, 820);
        let bar = RectPx::new(0, 1032, 1920, 1080);
        // Button spans y=1036..1076, leaving 4px top/bottom padding inside bar (1032..1080)
        let btn = make_button("notepad", 620.0, 1056.0, 60.0, 40.0);
        let snap = TaskbarSnapshot {
            rect: Some(bar),
            visible: true,
            buttons: vec![btn],
        };

        for cursor in [
            PointPx { x: 605, y: 1033 }, // top padding above icon
            PointPx { x: 635, y: 1078 }, // bottom padding below icon
        ] {
            let (anchor, slot) = resolve_anchor_from_snapshot(
                &snap,
                "notepad.exe",
                "notes.txt - Notepad",
                window_rect,
                cursor,
                monitor,
            );
            assert_eq!(anchor, PointPx { x: 620, y: 1032 });
            assert_eq!(slot, 60.0);
        }
    }

    #[test]
    fn unrecognized_app_icon_snaps_to_center_while_shell_chrome_does_not_hijack() {
        let monitor = test_monitor();
        let window_rect = RectPx::new(200, 120, 1000, 820);
        let bar = RectPx::new(0, 1032, 1920, 1080);
        let start_btn = make_button("开始", 120.0, 1056.0, 48.0, 44.0);
        let search_btn = make_button("搜索", 180.0, 1056.0, 48.0, 44.0);
        let custom_btn = make_button("神秘本地应用 - 1 个运行窗口", 740.0, 1056.0, 64.0, 44.0);
        let snap = TaskbarSnapshot {
            rect: Some(bar),
            visible: true,
            buttons: vec![start_btn, search_btn, custom_btn],
        };

        // Unrecognized app clicked at left and right edges of its icon -> snaps to icon center (740)
        for cursor in [PointPx { x: 710, y: 1056 }, PointPx { x: 770, y: 1056 }] {
            let (anchor, slot) = resolve_anchor_from_snapshot(
                &snap,
                "mystery_app.exe",
                "Opaque Window",
                window_rect,
                cursor,
                monitor,
            );
            assert_eq!(anchor, PointPx { x: 740, y: 1032 });
            assert_eq!(slot, 64.0);
        }

        // Clicking Start or Search chrome button for an unmatched app must NOT snap to Start/Search center
        let (anchor, slot) = resolve_anchor_from_snapshot(
            &snap,
            "mystery_app.exe",
            "Opaque Window",
            window_rect,
            PointPx { x: 105, y: 1056 },
            monitor,
        );
        assert_eq!(anchor, PointPx { x: 105, y: 1032 });
        assert_eq!(slot, 48.0);

        let (anchor, slot) = resolve_anchor_from_snapshot(
            &snap,
            "mystery_app.exe",
            "Opaque Window",
            window_rect,
            PointPx { x: 192, y: 1056 },
            monitor,
        );
        assert_eq!(anchor, PointPx { x: 192, y: 1032 });
        assert_eq!(slot, 48.0);
    }

    #[test]
    fn fast_cursor_move_to_neighbor_icon_still_resolves_target_app_center() {
        let monitor = test_monitor();
        let window_rect = RectPx::new(200, 120, 1000, 820);
        let bar = RectPx::new(0, 1032, 1920, 1080);
        let notepad_btn = make_button("notepad", 530.0, 1056.0, 60.0, 44.0);
        let code_btn = make_button("visual studio code", 600.0, 1056.0, 60.0, 44.0);
        let snap = TaskbarSnapshot {
            rect: Some(bar),
            visible: true,
            buttons: vec![notepad_btn, code_btn],
        };

        // Cursor has already drifted onto neighbor Code icon, but window belongs to Notepad
        let (anchor, slot) = resolve_anchor_from_snapshot(
            &snap,
            "notepad.exe",
            "notes.txt - Notepad",
            window_rect,
            PointPx { x: 605, y: 1056 },
            monitor,
        );
        assert_eq!(anchor, PointPx { x: 530, y: 1032 });
        assert_eq!(slot, 60.0);
    }

    #[test]
    fn ungrouped_multi_window_buttons_disambiguate_by_cursor_click() {
        let monitor = test_monitor();
        let window_rect = RectPx::new(200, 120, 1000, 820);
        let bar = RectPx::new(0, 1032, 1920, 1080);
        let notepad_1 = make_button("notepad", 530.0, 1056.0, 60.0, 44.0);
        let notepad_2 = make_button("notepad", 610.0, 1056.0, 60.0, 44.0);
        let snap = TaskbarSnapshot {
            rect: Some(bar),
            visible: true,
            buttons: vec![notepad_1, notepad_2],
        };

        // Clicking off-center inside button #2 snaps to button #2's center (610), not button #1 (530)
        let (anchor, slot) = resolve_anchor_from_snapshot(
            &snap,
            "notepad.exe",
            "notes.txt - Notepad",
            window_rect,
            PointPx { x: 585, y: 1056 },
            monitor,
        );
        assert_eq!(anchor, PointPx { x: 610, y: 1032 });
        assert_eq!(slot, 60.0);
    }

    #[test]
    fn normalizes_win11_names_and_matches_automation_id() {
        assert_eq!(
            normalize_button_name("PotPlayer 64 bit - 1 个运行窗口 已固定"),
            "potplayer 64 bit"
        );
        assert_eq!(normalize_button_name("微信 - 1 个运行窗口"), "微信");
        assert_eq!(
            normalize_button_name("Visual Studio Code - 2 running windows - pinned"),
            "visual studio code"
        );
        assert_eq!(normalize_button_name("Notepad - 1 running window"), "notepad");
        assert_eq!(normalize_button_name("Foo - Bar"), "foo - bar");

        let monitor = test_monitor();
        let window_rect = RectPx::new(200, 120, 1000, 820);
        let bar = RectPx::new(0, 1032, 1920, 1080);
        let potplayer_btn = make_button_with_id(
            "potplayer 64 bit - 1 个运行窗口 已固定",
            "appid: {6d809377-6d86-4bf5-bc6e-f5b1f0b12345}\\daum\\potplayer\\potplayermini64.exe",
            480.0,
            1056.0,
            64.0,
            44.0,
        );
        let weixin_btn = make_button("微信 - 1 个运行窗口", 560.0, 1056.0, 64.0, 44.0);
        let snap = TaskbarSnapshot {
            rect: Some(bar),
            visible: true,
            buttons: vec![potplayer_btn, weixin_btn],
        };

        // AutomationId matches PotPlayerMini64.exe even when cursor is outside taskbar and title differs
        let (anchor, slot) = resolve_anchor_from_snapshot(
            &snap,
            "PotPlayerMini64.exe",
            "movie.mkv",
            window_rect,
            PointPx { x: 900, y: 500 },
            monitor,
        );
        assert_eq!(anchor, PointPx { x: 480, y: 1032 });
        assert_eq!(slot, 64.0);

        // Normalized Chinese name + alias matches Weixin.exe
        let (anchor, slot) = resolve_anchor_from_snapshot(
            &snap,
            "Weixin.exe",
            "Chat",
            window_rect,
            PointPx { x: 900, y: 500 },
            monitor,
        );
        assert_eq!(anchor, PointPx { x: 560, y: 1032 });
        assert_eq!(slot, 64.0);

        // Button with appid: is never treated as shell chrome even if name contains "chat"
        let chat_app_btn = make_button_with_id(
            "chat client - 1 running window",
            "appid: com.example.chatclient",
            640.0,
            1056.0,
            64.0,
            44.0,
        );
        assert!(!is_shell_chrome_button(&chat_app_btn));
        assert!(is_shell_chrome_button(&make_button("开始", 120.0, 1056.0, 48.0, 44.0)));
        assert!(is_shell_chrome_button(&make_button("search - pinned", 180.0, 1056.0, 48.0, 44.0)));
    }

    #[test]
    fn app_and_pid_never_match_appid_prefix_or_entrypoint() {
        let edge_btn = make_button_with_id(
            "microsoft edge - 1 个运行窗口",
            "appid: msedge",
            300.0,
            1056.0,
            60.0,
            44.0,
        );
        let term_btn = make_button_with_id(
            "终端 - 1 个运行窗口",
            "appid: microsoft.windowsterminal_8wekyb3d8bbwe!app",
            370.0,
            1056.0,
            60.0,
            44.0,
        );
        let buttons = vec![edge_btn.clone(), term_btn.clone()];

        for (proc_name, title) in [("app.exe", "My App"), ("pid.exe", "PID Monitor")] {
            assert!(!button_matches(&edge_btn, proc_name, title));
            assert!(!button_matches(&term_btn, proc_name, title));
            assert!(find_button(&buttons, proc_name, title).is_none());
        }

        // Empty appid payload also never matches
        let empty_appid_btn = make_button_with_id("blank", "appid:   ", 440.0, 1056.0, 60.0, 44.0);
        assert!(!button_matches(&empty_appid_btn, "app.exe", "App"));
    }

    #[test]
    fn notepad_does_not_collide_with_notepad_plus_plus_regardless_of_order() {
        let monitor = test_monitor();
        let window_rect = RectPx::new(200, 120, 1000, 820);
        let bar = RectPx::new(0, 1032, 1920, 1080);

        let npp_btn = make_button_with_id(
            "notepad++ - 1 个运行窗口",
            "appid: {6d809377-6d86-4bf5-bc6e-f5b1f0b12345}\\notepad++\\notepad++.exe",
            420.0,
            1056.0,
            64.0,
            44.0,
        );
        let notepad_btn = make_button_with_id(
            "记事本 - 1 个运行窗口",
            "appid: microsoft.windowsnotepad_8wekyb3d8bbwe!app",
            520.0,
            1056.0,
            64.0,
            44.0,
        );

        assert!(!button_matches(&npp_btn, "notepad.exe", "Untitled - Notepad"));
        assert!(button_matches(&notepad_btn, "notepad.exe", "Untitled - Notepad"));
        assert!(button_matches(&npp_btn, "notepad++.exe", "main.rs - Notepad++"));
        assert!(!button_matches(&notepad_btn, "notepad++.exe", "main.rs - Notepad++"));

        // Notepad++ appears FIRST on the taskbar -> notepad.exe must still resolve strictly to 记事本
        let snap = TaskbarSnapshot {
            rect: Some(bar),
            visible: true,
            buttons: vec![npp_btn, notepad_btn],
        };
        let (anchor, slot) = resolve_anchor_from_snapshot(
            &snap,
            "notepad.exe",
            "Untitled - Notepad",
            window_rect,
            PointPx { x: 900, y: 500 },
            monitor,
        );
        assert_eq!(anchor, PointPx { x: 520, y: 1032 });
        assert_eq!(slot, 64.0);

        // With only Notepad++ on the taskbar, notepad.exe does not match it
        let npp_only = [snap.buttons[0].clone()];
        assert!(find_button(&npp_only, "notepad.exe", "Untitled - Notepad").is_none());
    }

    #[test]
    fn code_does_not_collide_with_zcode_or_t3_code_regardless_of_order() {
        let monitor = test_monitor();
        let window_rect = RectPx::new(200, 120, 1000, 820);
        let bar = RectPx::new(0, 1032, 1920, 1080);

        let zcode_btn = make_button_with_id(
            "zcode 已固定",
            "appid: {6d809377-6d86-4bf5-bc6e-f5b1f0b12345}\\zcode\\zcode.exe",
            400.0,
            1056.0,
            64.0,
            44.0,
        );
        let t3_code_btn = make_button_with_id(
            "t3 code (beta) - 1 个运行窗口",
            "appid: com.t3tools.t3code",
            480.0,
            1056.0,
            64.0,
            44.0,
        );
        let vscode_btn = make_button_with_id(
            "visual studio code - 1 个运行窗口",
            "appid: microsoft.visualstudiocode",
            580.0,
            1056.0,
            64.0,
            44.0,
        );

        assert!(!button_matches(&zcode_btn, "Code.exe", "main.rs - Visual Studio Code"));
        assert!(!button_matches(&t3_code_btn, "Code.exe", "main.rs - Visual Studio Code"));
        assert!(button_matches(&vscode_btn, "Code.exe", "main.rs - Visual Studio Code"));

        // ZCode and T3 Code appear BEFORE Visual Studio Code -> Code.exe resolves strictly to VS Code
        let snap = TaskbarSnapshot {
            rect: Some(bar),
            visible: true,
            buttons: vec![zcode_btn, t3_code_btn, vscode_btn],
        };
        let (anchor, slot) = resolve_anchor_from_snapshot(
            &snap,
            "Code.exe",
            "main.rs - Visual Studio Code",
            window_rect,
            PointPx { x: 900, y: 500 },
            monitor,
        );
        assert_eq!(anchor, PointPx { x: 580, y: 1032 });
        assert_eq!(slot, 64.0);

        // Exact-first pass order: even if a looser title match appears before an exact normalized match,
        // find_button picks the exact match.
        let loose_btn = make_button("visual studio code insiders", 320.0, 1056.0, 64.0, 44.0);
        let exact_btn = make_button("visual studio code - 1 个运行窗口", 660.0, 1056.0, 64.0, 44.0);
        let ordered = [loose_btn, exact_btn];
        let found = find_button(
            &ordered,
            "Code.exe",
            "main.rs - Visual Studio Code",
        )
        .expect("exact VS Code button");
        assert_eq!(found.center_x, 660.0);
    }

    #[test]
    fn real_win11_appids_match_cleanly() {
        let edge_btn = make_button_with_id(
            "microsoft edge - 1 个运行窗口",
            "appid: msedge",
            300.0,
            1056.0,
            60.0,
            44.0,
        );
        let term_btn = make_button_with_id(
            "windows powershell",
            "appid: microsoft.windowsterminal_8wekyb3d8bbwe!app",
            380.0,
            1056.0,
            60.0,
            44.0,
        );
        let t3_btn = make_button_with_id(
            "t3 code (beta) - 1 个运行窗口",
            "appid: com.t3tools.t3code",
            460.0,
            1056.0,
            60.0,
            44.0,
        );
        let potplayer_btn = make_button_with_id(
            "potplayer 64 bit - 1 个运行窗口 已固定",
            "appid: {6d809377-6d86-4bf5-bc6e-f5b1f0b12345}\\daum\\potplayer\\potplayermini64.exe",
            540.0,
            1056.0,
            60.0,
            44.0,
        );

        let buttons = vec![edge_btn, term_btn, t3_btn, potplayer_btn];

        assert_eq!(
            find_button(&buttons, "msedge.exe", "New Tab").map(|b| b.center_x),
            Some(300.0)
        );
        assert_eq!(
            find_button(&buttons, "WindowsTerminal.exe", "PowerShell").map(|b| b.center_x),
            Some(380.0)
        );
        assert_eq!(
            find_button(&buttons, "T3 Code (Beta).exe", "Workspace").map(|b| b.center_x),
            Some(460.0)
        );
        assert_eq!(
            find_button(&buttons, "PotPlayerMini64.exe", "video.mp4").map(|b| b.center_x),
            Some(540.0)
        );

        assert!(contains_phrase("visual studio code", "code"));
        assert!(!contains_phrase("zcode", "code"));
        assert!(!contains_phrase("t3code", "code"));
        assert!(!contains_phrase("notepad++ - 1 个运行窗口", "notepad"));
    }

    #[test]
    fn system_tray_buttons_are_shell_chrome_and_do_not_hijack_priority3_anchors() {
        let monitor = test_monitor();
        let window_rect = RectPx::new(200, 120, 1000, 820);
        let bar = RectPx::new(0, 1032, 1920, 1080);

        let tray_id_btn = make_button_with_id(
            "system tray overflow",
            "systemtrayicon",
            1700.0,
            1056.0,
            32.0,
            44.0,
        );
        let hidden_icons_btn = make_button("显示隐藏的图标", 1740.0, 1056.0, 32.0, 44.0);
        let clock_btn = make_button("时钟 - 12:20", 1850.0, 1056.0, 64.0, 44.0);
        let volume_btn = make_button("音量 80%", 1780.0, 1056.0, 32.0, 44.0);
        let network_btn = make_button("网络已连接", 1812.0, 1056.0, 32.0, 44.0);

        for chrome_btn in [
            &tray_id_btn,
            &hidden_icons_btn,
            &clock_btn,
            &volume_btn,
            &network_btn,
        ] {
            assert!(is_shell_chrome_button(chrome_btn), "expected chrome: {}", chrome_btn.name);
        }

        // An app with an AppId whose name includes a tray keyword is NOT shell chrome
        let clock_app_btn = make_button_with_id(
            "clock app - 1 running window",
            "appid: com.example.clockapp",
            640.0,
            1056.0,
            60.0,
            44.0,
        );
        assert!(!is_shell_chrome_button(&clock_app_btn));

        let snap = TaskbarSnapshot {
            rect: Some(bar),
            visible: true,
            buttons: vec![
                tray_id_btn,
                hidden_icons_btn,
                clock_btn,
                volume_btn,
                network_btn,
            ],
        };

        // Clicking inside system tray controls for an unrecognized app must use cursor edge anchor
        // (Priority 4), NOT snap to tray button center (Priority 3).
        for cursor_x in [1690, 1732, 1774, 1806, 1835] {
            let (anchor, slot) = resolve_anchor_from_snapshot(
                &snap,
                "mystery_app.exe",
                "Opaque Window",
                window_rect,
                PointPx { x: cursor_x, y: 1056 },
                monitor,
            );
            assert_eq!(anchor, PointPx { x: cursor_x, y: 1032 });
            assert_eq!(slot, 48.0);
        }
    }
}
