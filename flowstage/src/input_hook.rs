//! [Hydrogen-1] Low-level keyboard and mouse hooks for Alt+Tab / Alt+` / Win+Tab and overlay click interception.

use crate::config::HotkeysConfig;
use crate::taskbar::{TaskbarHit, TaskbarHitMap};
use crate::types::{InputEvent, MouseButton, RectPx};
use crossbeam_channel::Sender;
use std::mem::size_of;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use windows::core::Result;
use windows::Win32::Foundation::{HINSTANCE, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTOPRIMARY,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYBD_EVENT_FLAGS,
    KEYEVENTF_KEYUP, VIRTUAL_KEY, VK_DOWN, VK_ESCAPE, VK_LEFT, VK_LMENU, VK_LSHIFT, VK_LWIN,
    VK_MENU, VK_NONAME, VK_OEM_3, VK_RETURN, VK_RIGHT, VK_RMENU, VK_RSHIFT, VK_RWIN, VK_SHIFT,
    VK_SPACE, VK_TAB, VK_UP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, SetWindowsHookExW, UnhookWindowsHookEx, HHOOK, KBDLLHOOKSTRUCT,
    LLKHF_INJECTED, LLMHF_INJECTED, MSLLHOOKSTRUCT, WH_KEYBOARD_LL, WH_MOUSE_LL, WM_KEYDOWN,
    WM_KEYUP, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_SYSKEYDOWN, WM_SYSKEYUP,
};

const VK_MENU_U32: u32 = VK_MENU.0 as u32;
const VK_LMENU_U32: u32 = VK_LMENU.0 as u32;
const VK_RMENU_U32: u32 = VK_RMENU.0 as u32;
const VK_LWIN_U32: u32 = VK_LWIN.0 as u32;
const VK_RWIN_U32: u32 = VK_RWIN.0 as u32;
const VK_SHIFT_U32: u32 = VK_SHIFT.0 as u32;
const VK_LSHIFT_U32: u32 = VK_LSHIFT.0 as u32;
const VK_RSHIFT_U32: u32 = VK_RSHIFT.0 as u32;
const VK_TAB_U32: u32 = VK_TAB.0 as u32;
const VK_OEM_3_U32: u32 = VK_OEM_3.0 as u32;
const VK_ESCAPE_U32: u32 = VK_ESCAPE.0 as u32;
const VK_RETURN_U32: u32 = VK_RETURN.0 as u32;
const VK_SPACE_U32: u32 = VK_SPACE.0 as u32;
const VK_LEFT_U32: u32 = VK_LEFT.0 as u32;
const VK_UP_U32: u32 = VK_UP.0 as u32;
const VK_RIGHT_U32: u32 = VK_RIGHT.0 as u32;
const VK_DOWN_U32: u32 = VK_DOWN.0 as u32;

// Bitmask indices for overlay navigation/action keyups whose keydowns were swallowed.
const NAV_BIT_ESCAPE: u8 = 1 << 0;
const NAV_BIT_RETURN: u8 = 1 << 1;
const NAV_BIT_SPACE: u8 = 1 << 2;
const NAV_BIT_LEFT: u8 = 1 << 3;
const NAV_BIT_RIGHT: u8 = 1 << 4;
const NAV_BIT_UP: u8 = 1 << 5;
const NAV_BIT_DOWN: u8 = 1 << 6;

/// Key edge transition observed by the low-level keyboard hook.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyTransition {
    Down,
    Up,
}

/// Snapshot of tracked or asynchronous modifier key states.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ModifierState {
    pub left_alt: bool,
    pub right_alt: bool,
    pub generic_alt: bool,
    pub left_win: bool,
    pub right_win: bool,
    pub left_shift: bool,
    pub right_shift: bool,
    pub generic_shift: bool,
}

impl ModifierState {
    #[inline]
    pub fn alt_down(&self) -> bool {
        self.left_alt || self.right_alt || self.generic_alt
    }

    #[inline]
    pub fn win_down(&self) -> bool {
        self.left_win || self.right_win
    }

    #[inline]
    pub fn shift_down(&self) -> bool {
        self.left_shift || self.right_shift || self.generic_shift
    }
}

/// Pure-Rust input descriptor passed into [`HotkeyStateMachine::process_key`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HookKeyEvent {
    pub vk: u32,
    pub transition: KeyTransition,
    pub is_injected: bool,
    /// Optional OS async modifier snapshot used to recover from missed keyups (e.g. UAC).
    pub async_modifiers: Option<ModifierState>,
}

/// Fixed-capacity stack buffer of emitted [`InputEvent`]s (max 2 per key event, zero heap allocs).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct EmittedEvents {
    items: [Option<InputEvent>; 2],
    len: usize,
}

impl EmittedEvents {
    #[inline]
    fn push(&mut self, event: InputEvent) {
        if self.len < self.items.len() {
            self.items[self.len] = Some(event);
            self.len += 1;
        }
    }

    #[allow(dead_code)]
    #[inline]
    pub fn as_slice(&self) -> &[Option<InputEvent>] {
        &self.items[..self.len]
    }

    #[inline]
    pub fn iter(&self) -> impl Iterator<Item = InputEvent> + '_ {
        self.items[..self.len].iter().flatten().copied()
    }

    #[allow(dead_code)]
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

/// Output decision returned by [`HotkeyStateMachine::process_key`].
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct HookDecision {
    /// When true, swallow the key event instead of forwarding via `CallNextHookEx`.
    pub swallow: bool,
    /// When true, inject `VK_NONAME` down+up while Win is held to suppress Start Menu on Win release.
    pub inject_win_mask: bool,
    /// When true, inject silent `0xE8` down+up while Alt is held to suppress `SC_KEYMENU` on Alt release.
    pub inject_alt_mask: bool,
    /// Zero-allocation list of events to enqueue via `try_send`.
    pub events: EmittedEvents,
}

impl HookDecision {
    #[inline]
    fn pass_through() -> Self {
        Self::default()
    }
}

/// Pure-Rust state machine governing hotkey interception, repeat suppression, and modifier tracking.
#[derive(Debug, Clone)]
pub struct HotkeyStateMachine {
    hotkeys: HotkeysConfig,
    modifiers: ModifierState,
    alt_tab_session_active: bool,
    win_tab_held: bool,
    swallow_tab_keyup: bool,
    swallow_backtick_keyup: bool,
    swallowed_overlay_keys: u8,
}

impl HotkeyStateMachine {
    pub fn new(hotkeys: HotkeysConfig) -> Self {
        Self {
            hotkeys,
            modifiers: ModifierState::default(),
            alt_tab_session_active: false,
            win_tab_held: false,
            swallow_tab_keyup: false,
            swallow_backtick_keyup: false,
            swallowed_overlay_keys: 0,
        }
    }

    pub fn set_hotkeys(&mut self, hotkeys: HotkeysConfig) {
        self.hotkeys = hotkeys;
    }

    pub fn reset(&mut self) {
        self.modifiers = ModifierState::default();
        self.alt_tab_session_active = false;
        self.win_tab_held = false;
        self.swallow_tab_keyup = false;
        self.swallow_backtick_keyup = false;
        self.swallowed_overlay_keys = 0;
    }

    #[allow(dead_code)]
    pub fn modifiers(&self) -> ModifierState {
        self.modifiers
    }

    /// Process a single keyboard hook event and return whether to swallow it and what to emit.
    pub fn process_key(
        &mut self,
        event: HookKeyEvent,
        overlay_active: bool,
        enabled: bool,
    ) -> HookDecision {
        if !enabled {
            self.reset();
            return HookDecision::pass_through();
        }

        // Ignore synthetic/injected events (including our own VK_NONAME Start-Menu mask key).
        if event.is_injected {
            return HookDecision::pass_through();
        }

        let mut decision = HookDecision::default();

        // Reconcile tracked modifiers with GetAsyncKeyState for all keys EXCEPT `event.vk`,
        // because Windows updates GetAsyncKeyState for `event.vk` only after the LL hook returns.
        if let Some(async_mods) = event.async_modifiers {
            self.reconcile_other_modifiers(event.vk, async_mods, &mut decision);
        }

        // Update modifier key state for `event.vk` and detect Alt release.
        if self.handle_modifier_key(event.vk, event.transition, overlay_active, &mut decision) {
            // Never swallow modifier keys themselves so OS modifier state never gets stuck.
            return decision;
        }

        let alt_down = self.modifiers.alt_down();
        let win_down = self.modifiers.win_down();
        let shift_down = self.modifiers.shift_down();

        match (event.vk, event.transition) {
            (VK_TAB_U32, KeyTransition::Down) => {
                if win_down && !alt_down && self.hotkeys.intercept_win_tab {
                    self.swallow_tab_keyup = true;
                    decision.swallow = true;
                    if !self.win_tab_held {
                        self.win_tab_held = true;
                        decision.inject_win_mask = true;
                        decision.events.push(InputEvent::WinTabTrigger);
                    }
                } else if alt_down && self.hotkeys.intercept_alt_tab {
                    if !self.alt_tab_session_active {
                        decision.inject_alt_mask = true;
                    }
                    self.alt_tab_session_active = true;
                    self.swallow_tab_keyup = true;
                    decision.swallow = true;
                    decision
                        .events
                        .push(InputEvent::AltTabTrigger { reverse: shift_down });
                } else if overlay_active {
                    self.swallow_tab_keyup = true;
                    decision.swallow = true;
                    decision
                        .events
                        .push(InputEvent::AltTabTrigger { reverse: shift_down });
                }
            }
            (VK_TAB_U32, KeyTransition::Up) => {
                let should_swallow = self.swallow_tab_keyup
                    || (alt_down && self.hotkeys.intercept_alt_tab)
                    || (win_down && self.hotkeys.intercept_win_tab);
                self.swallow_tab_keyup = false;
                self.win_tab_held = false;
                decision.swallow = should_swallow;
            }
            (VK_OEM_3_U32, KeyTransition::Down) => {
                if alt_down
                    && self.hotkeys.intercept_alt_backtick
                    && (overlay_active || self.alt_tab_session_active)
                {
                    self.swallow_backtick_keyup = true;
                    decision.swallow = true;
                    decision
                        .events
                        .push(InputEvent::AltBacktick { reverse: shift_down });
                }
            }
            (VK_OEM_3_U32, KeyTransition::Up) => {
                let should_swallow = self.swallow_backtick_keyup
                    || (alt_down
                        && self.hotkeys.intercept_alt_backtick
                        && (overlay_active || self.alt_tab_session_active));
                self.swallow_backtick_keyup = false;
                decision.swallow = should_swallow;
            }
            (vk, KeyTransition::Down) if overlay_active => {
                if let Some((bit, input_event)) = map_overlay_action_key(vk) {
                    self.swallowed_overlay_keys |= bit;
                    decision.swallow = true;
                    decision.events.push(input_event);
                }
            }
            (vk, KeyTransition::Up) => {
                if let Some((bit, _)) = map_overlay_action_key(vk) {
                    if (self.swallowed_overlay_keys & bit) != 0 {
                        self.swallowed_overlay_keys &= !bit;
                        decision.swallow = true;
                    }
                }
            }
            _ => {}
        }

        decision
    }

    fn reconcile_other_modifiers(
        &mut self,
        current_vk: u32,
        async_mods: ModifierState,
        decision: &mut HookDecision,
    ) {
        if current_vk != VK_LMENU_U32 {
            self.modifiers.left_alt = async_mods.left_alt;
        }
        if current_vk != VK_RMENU_U32 {
            self.modifiers.right_alt = async_mods.right_alt;
        }
        if current_vk != VK_MENU_U32 && !async_mods.left_alt && !async_mods.right_alt {
            self.modifiers.generic_alt = false;
        }

        if current_vk != VK_LWIN_U32 {
            self.modifiers.left_win = async_mods.left_win;
        }
        if current_vk != VK_RWIN_U32 {
            self.modifiers.right_win = async_mods.right_win;
        }

        if current_vk != VK_LSHIFT_U32 {
            self.modifiers.left_shift = async_mods.left_shift;
        }
        if current_vk != VK_RSHIFT_U32 {
            self.modifiers.right_shift = async_mods.right_shift;
        }
        if current_vk != VK_SHIFT_U32 && !async_mods.left_shift && !async_mods.right_shift {
            self.modifiers.generic_shift = false;
        }

        // Recover if Alt was released while focus was in an elevated/UAC window.
        let is_alt_vk = matches!(current_vk, VK_LMENU_U32 | VK_RMENU_U32 | VK_MENU_U32);
        if !is_alt_vk && self.alt_tab_session_active && !self.modifiers.alt_down() {
            self.alt_tab_session_active = false;
            decision.events.push(InputEvent::AltReleased);
        }

        if !self.modifiers.win_down() {
            self.win_tab_held = false;
        }
    }

    fn handle_modifier_key(
        &mut self,
        vk: u32,
        transition: KeyTransition,
        overlay_active: bool,
        decision: &mut HookDecision,
    ) -> bool {
        let is_down = transition == KeyTransition::Down;
        match vk {
            VK_LMENU_U32 => {
                self.modifiers.left_alt = is_down;
                if !is_down
                    && !self.modifiers.alt_down()
                    && (self.alt_tab_session_active || overlay_active)
                {
                    self.alt_tab_session_active = false;
                    decision.events.push(InputEvent::AltReleased);
                }
                true
            }
            VK_RMENU_U32 => {
                self.modifiers.right_alt = is_down;
                if !is_down
                    && !self.modifiers.alt_down()
                    && (self.alt_tab_session_active || overlay_active)
                {
                    self.alt_tab_session_active = false;
                    decision.events.push(InputEvent::AltReleased);
                }
                true
            }
            VK_MENU_U32 => {
                self.modifiers.generic_alt = is_down;
                if !is_down {
                    self.modifiers.left_alt = false;
                    self.modifiers.right_alt = false;
                    if self.alt_tab_session_active || overlay_active {
                        self.alt_tab_session_active = false;
                        decision.events.push(InputEvent::AltReleased);
                    }
                }
                true
            }
            VK_LWIN_U32 => {
                self.modifiers.left_win = is_down;
                if !is_down && !self.modifiers.win_down() {
                    self.win_tab_held = false;
                }
                true
            }
            VK_RWIN_U32 => {
                self.modifiers.right_win = is_down;
                if !is_down && !self.modifiers.win_down() {
                    self.win_tab_held = false;
                }
                true
            }
            VK_LSHIFT_U32 => {
                self.modifiers.left_shift = is_down;
                true
            }
            VK_RSHIFT_U32 => {
                self.modifiers.right_shift = is_down;
                true
            }
            VK_SHIFT_U32 => {
                self.modifiers.generic_shift = is_down;
                if !is_down {
                    self.modifiers.left_shift = false;
                    self.modifiers.right_shift = false;
                }
                true
            }
            _ => false,
        }
    }
}

#[inline]
fn map_overlay_action_key(vk: u32) -> Option<(u8, InputEvent)> {
    match vk {
        VK_ESCAPE_U32 => Some((NAV_BIT_ESCAPE, InputEvent::Cancel)),
        VK_RETURN_U32 => Some((NAV_BIT_RETURN, InputEvent::Confirm)),
        VK_SPACE_U32 => Some((NAV_BIT_SPACE, InputEvent::AltTabToggleLock)),
        VK_LEFT_U32 => Some((NAV_BIT_LEFT, InputEvent::Navigate { dx: -1, dy: 0 })),
        VK_RIGHT_U32 => Some((NAV_BIT_RIGHT, InputEvent::Navigate { dx: 1, dy: 0 })),
        VK_UP_U32 => Some((NAV_BIT_UP, InputEvent::Navigate { dx: 0, dy: -1 })),
        VK_DOWN_U32 => Some((NAV_BIT_DOWN, InputEvent::Navigate { dx: 0, dy: 1 })),
        _ => None,
    }
}

/// Pure-Rust state machine governing `WH_MOUSE_LL` left-click interception inside the overlay work area.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MouseClickState {
    work_rect: RectPx,
    swallow_next_left_up: bool,
}

impl MouseClickState {
    pub fn new(work_rect: RectPx) -> Self {
        Self {
            work_rect,
            swallow_next_left_up: false,
        }
    }

    pub fn set_work_rect(&mut self, work_rect: RectPx) {
        self.work_rect = work_rect;
    }

    #[allow(dead_code)]
    pub fn process_mouse(
        &mut self,
        msg: u32,
        pt_x: i32,
        pt_y: i32,
        is_injected: bool,
        overlay_active: bool,
        enabled: bool,
    ) -> (bool, Option<InputEvent>) {
        self.process_mouse_with_taskbar(
            msg,
            pt_x,
            pt_y,
            is_injected,
            overlay_active,
            enabled,
            TaskbarHit::Outside,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn process_mouse_with_taskbar(
        &mut self,
        msg: u32,
        pt_x: i32,
        pt_y: i32,
        is_injected: bool,
        overlay_active: bool,
        enabled: bool,
        taskbar_hit: TaskbarHit,
    ) -> (bool, Option<InputEvent>) {
        if is_injected || !enabled {
            if !enabled {
                self.swallow_next_left_up = false;
            }
            return (false, None);
        }

        if msg == WM_LBUTTONUP {
            if self.swallow_next_left_up {
                self.swallow_next_left_up = false;
                return (true, None);
            }
            return (false, None);
        }

        if !overlay_active {
            return (false, None);
        }

        if msg == WM_LBUTTONDOWN {
            let inside = pt_x >= self.work_rect.left
                && pt_x < self.work_rect.right
                && pt_y >= self.work_rect.top
                && pt_y < self.work_rect.bottom;
            if !inside {
                return match taskbar_hit {
                    TaskbarHit::App(target) => {
                        // Swallow so Windows Taskbar does not prematurely restore/minimize
                        // behind FlowStage's overlay; FlowStage orchestrates exit & handoff.
                        self.swallow_next_left_up = true;
                        (
                            true,
                            Some(InputEvent::TaskbarAppClick {
                                hwnd: target.hwnd,
                                is_minimized: target.is_minimized,
                            }),
                        )
                    }
                    TaskbarHit::OtherTaskbar => {
                        // Pass Start/Search/Tray/pinned-launch clicks through to Windows while
                        // automatically rolling FlowStage back out of the way.
                        (false, Some(InputEvent::Cancel))
                    }
                    TaskbarHit::Outside => (false, None),
                };
            }
            self.swallow_next_left_up = true;
            let x = (pt_x - self.work_rect.left) as f32;
            let y = (pt_y - self.work_rect.top) as f32;
            return (
                true,
                Some(InputEvent::PointerDown {
                    x,
                    y,
                    button: MouseButton::Left,
                }),
            );
        }

        (false, None)
    }
}

struct HookRuntime {
    generation: u64,
    kbd_hook_raw: isize,
    mouse_hook_raw: isize,
    tx: Sender<InputEvent>,
    overlay_active: Arc<AtomicBool>,
    enabled: Arc<AtomicBool>,
    taskbar_hit_map: Arc<RwLock<TaskbarHitMap>>,
    machine: HotkeyStateMachine,
    mouse: MouseClickState,
}

struct HookGlobalState {
    next_generation: u64,
    active: Option<HookRuntime>,
}

static HOOK_STATE: OnceLock<Mutex<HookGlobalState>> = OnceLock::new();

fn hook_state() -> &'static Mutex<HookGlobalState> {
    HOOK_STATE.get_or_init(|| {
        Mutex::new(HookGlobalState {
            next_generation: 1,
            active: None,
        })
    })
}

/// RAII handle owning the installed `WH_KEYBOARD_LL` and `WH_MOUSE_LL` hooks.
#[allow(dead_code)]
pub struct HookHandle {
    kbd_hook_raw: isize,
    mouse_hook_raw: isize,
    generation: u64,
}

impl HookHandle {
    #[allow(dead_code)]
    pub fn update_hotkeys(&self, hotkeys: HotkeysConfig) {
        if let Ok(mut guard) = hook_state().lock() {
            if let Some(active) = guard.active.as_mut() {
                if active.generation == self.generation {
                    active.machine.set_hotkeys(hotkeys);
                }
            }
        }
    }

    #[allow(dead_code)]
    pub fn update_work_rect(&self, work_rect: RectPx) {
        if let Ok(mut guard) = hook_state().lock() {
            if let Some(active) = guard.active.as_mut() {
                if active.generation == self.generation {
                    active.mouse.set_work_rect(work_rect);
                }
            }
        }
    }

    #[allow(dead_code)]
    pub fn uninstall(&mut self) {
        let kbd_raw = std::mem::take(&mut self.kbd_hook_raw);
        let mouse_raw = std::mem::take(&mut self.mouse_hook_raw);
        if kbd_raw == 0 && mouse_raw == 0 {
            return;
        }

        if let Ok(mut guard) = hook_state().lock() {
            if let Some(active) = guard.active.as_ref() {
                if active.generation == self.generation {
                    guard.active = None;
                }
            }
        }

        unsafe {
            if kbd_raw != 0 {
                let _ = UnhookWindowsHookEx(HHOOK(kbd_raw as *mut core::ffi::c_void));
            }
            if mouse_raw != 0 {
                let _ = UnhookWindowsHookEx(HHOOK(mouse_raw as *mut core::ffi::c_void));
            }
        }
    }
}

impl Drop for HookHandle {
    fn drop(&mut self) {
        self.uninstall();
    }
}

fn query_primary_work_rect() -> RectPx {
    let fallback = RectPx::new(0, 0, 100000, 100000);
    unsafe {
        let monitor = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
        if monitor.0.is_null() {
            return fallback;
        }
        let mut mi = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(monitor, &mut mi).as_bool() {
            let rect = RectPx::from_win32(mi.rcWork);
            if rect.is_valid() {
                return rect;
            }
        }
        fallback
    }
}

/// Install the low-level keyboard (`WH_KEYBOARD_LL`) and mouse (`WH_MOUSE_LL`) hooks on the current message-pumping thread.
#[allow(dead_code)]
pub fn install_hooks(
    tx: Sender<InputEvent>,
    overlay_active: Arc<AtomicBool>,
    enabled: Arc<AtomicBool>,
    hotkeys: HotkeysConfig,
    taskbar_hit_map: Arc<RwLock<TaskbarHitMap>>,
) -> Result<HookHandle> {
    let hmodule = unsafe { GetModuleHandleW(None)? };
    let hinstance: HINSTANCE = hmodule.into();
    let work_rect = query_primary_work_rect();

    let kbd_hook = unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_proc), hinstance, 0)? };
    let kbd_hook_raw = kbd_hook.0 as isize;

    let mouse_hook = match unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), hinstance, 0) }
    {
        Ok(h) => h,
        Err(err) => {
            unsafe {
                let _ = UnhookWindowsHookEx(kbd_hook);
            }
            return Err(err);
        }
    };
    let mouse_hook_raw = mouse_hook.0 as isize;

    let mut stale_kbd_raw = 0isize;
    let mut stale_mouse_raw = 0isize;
    let generation = {
        let mut guard = hook_state()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let generation = guard.next_generation;
        guard.next_generation = guard.next_generation.wrapping_add(1).max(1);

        if let Some(prev) = guard.active.take() {
            stale_kbd_raw = prev.kbd_hook_raw;
            stale_mouse_raw = prev.mouse_hook_raw;
        }

        guard.active = Some(HookRuntime {
            generation,
            kbd_hook_raw,
            mouse_hook_raw,
            tx,
            overlay_active,
            enabled,
            taskbar_hit_map,
            machine: HotkeyStateMachine::new(hotkeys),
            mouse: MouseClickState::new(work_rect),
        });
        generation
    };

    unsafe {
        if stale_kbd_raw != 0 {
            let _ = UnhookWindowsHookEx(HHOOK(stale_kbd_raw as *mut core::ffi::c_void));
        }
        if stale_mouse_raw != 0 {
            let _ = UnhookWindowsHookEx(HHOOK(stale_mouse_raw as *mut core::ffi::c_void));
        }
    }

    Ok(HookHandle {
        kbd_hook_raw,
        mouse_hook_raw,
        generation,
    })
}

#[inline]
fn is_async_vk_down(vk: VIRTUAL_KEY) -> bool {
    unsafe { (GetAsyncKeyState(vk.0 as i32) as u16 & 0x8000) != 0 }
}

#[inline]
fn read_async_modifiers() -> ModifierState {
    ModifierState {
        left_alt: is_async_vk_down(VK_LMENU),
        right_alt: is_async_vk_down(VK_RMENU),
        generic_alt: false,
        left_win: is_async_vk_down(VK_LWIN),
        right_win: is_async_vk_down(VK_RWIN),
        left_shift: is_async_vk_down(VK_LSHIFT),
        right_shift: is_async_vk_down(VK_RSHIFT),
        generic_shift: false,
    }
}

/// Inject a down+up pair for an inert mask virtual key so Windows suppresses bare-modifier triggers.
fn send_mask_key(vk: VIRTUAL_KEY) {
    let inputs = [
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: vk,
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
                    wVk: vk,
                    wScan: 0,
                    dwFlags: KEYEVENTF_KEYUP,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        },
    ];

    unsafe {
        let _ = SendInput(&inputs, size_of::<INPUT>() as i32);
    }
}

fn send_win_mask_key() {
    send_mask_key(VK_NONAME);
}

fn send_alt_mask_key() {
    send_mask_key(VIRTUAL_KEY(0xE8));
}

unsafe extern "system" fn keyboard_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code < 0 || lparam.0 == 0 {
        return unsafe { CallNextHookEx(HHOOK::default(), code, wparam, lparam) };
    }

    let transition = match wparam.0 as u32 {
        WM_KEYDOWN | WM_SYSKEYDOWN => KeyTransition::Down,
        WM_KEYUP | WM_SYSKEYUP => KeyTransition::Up,
        _ => return unsafe { CallNextHookEx(HHOOK::default(), code, wparam, lparam) },
    };

    let kbd = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
    let is_injected = (kbd.flags.0 & LLKHF_INJECTED.0) != 0;

    if is_injected {
        return unsafe { CallNextHookEx(HHOOK::default(), code, wparam, lparam) };
    }

    let async_mods = Some(read_async_modifiers());
    let key_event = HookKeyEvent {
        vk: kbd.vkCode,
        transition,
        is_injected: false,
        async_modifiers: async_mods,
    };

    let (hhook, tx_opt, decision) = {
        let mut guard = match hook_state().lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };

        if let Some(runtime) = guard.active.as_mut() {
            let overlay_active = runtime.overlay_active.load(Ordering::Relaxed);
            let enabled = runtime.enabled.load(Ordering::Relaxed);
            let decision = runtime.machine.process_key(key_event, overlay_active, enabled);
            let hhook = HHOOK(runtime.kbd_hook_raw as *mut core::ffi::c_void);
            (hhook, Some(runtime.tx.clone()), decision)
        } else {
            (HHOOK::default(), None, HookDecision::pass_through())
        }
    };

    if decision.inject_win_mask {
        send_win_mask_key();
    }
    if decision.inject_alt_mask {
        send_alt_mask_key();
    }

    if let Some(tx) = tx_opt {
        for ev in decision.events.iter() {
            let _ = tx.try_send(ev);
        }
    }

    if decision.swallow {
        LRESULT(1)
    } else {
        unsafe { CallNextHookEx(hhook, code, wparam, lparam) }
    }
}

unsafe extern "system" fn mouse_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code < 0 || lparam.0 == 0 {
        return unsafe { CallNextHookEx(HHOOK::default(), code, wparam, lparam) };
    }

    let msg = wparam.0 as u32;
    if msg != WM_LBUTTONDOWN && msg != WM_LBUTTONUP {
        return unsafe { CallNextHookEx(HHOOK::default(), code, wparam, lparam) };
    }

    let ms = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };
    let is_injected = (ms.flags & LLMHF_INJECTED) != 0;

    let (hhook, tx_opt, swallow, event_opt) = {
        let mut guard = match hook_state().lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };

        if let Some(runtime) = guard.active.as_mut() {
            let overlay_active = runtime.overlay_active.load(Ordering::Relaxed);
            let enabled = runtime.enabled.load(Ordering::Relaxed);
            let taskbar_hit = if overlay_active && enabled && msg == WM_LBUTTONDOWN {
                runtime
                    .taskbar_hit_map
                    .try_read()
                    .map(|map| map.hit_test(ms.pt.x, ms.pt.y))
                    .unwrap_or(TaskbarHit::Outside)
            } else {
                TaskbarHit::Outside
            };
            let (swallow, event_opt) = runtime.mouse.process_mouse_with_taskbar(
                msg,
                ms.pt.x,
                ms.pt.y,
                is_injected,
                overlay_active,
                enabled,
                taskbar_hit,
            );
            let hhook = HHOOK(runtime.mouse_hook_raw as *mut core::ffi::c_void);
            (hhook, Some(runtime.tx.clone()), swallow, event_opt)
        } else {
            (HHOOK::default(), None, false, None)
        }
    };

    if let (Some(tx), Some(ev)) = (tx_opt, event_opt) {
        let _ = tx.try_send(ev);
    }

    if swallow {
        LRESULT(1)
    } else {
        unsafe { CallNextHookEx(hhook, code, wparam, lparam) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key_event(vk: VIRTUAL_KEY, transition: KeyTransition) -> HookKeyEvent {
        HookKeyEvent {
            vk: vk.0 as u32,
            transition,
            is_injected: false,
            async_modifiers: None,
        }
    }

    fn collect_events(d: &HookDecision) -> Vec<InputEvent> {
        d.events.iter().collect()
    }

    #[test]
    fn alt_tab_forward_and_release() {
        let mut sm = HotkeyStateMachine::new(HotkeysConfig::default());

        let d1 = sm.process_key(key_event(VK_LMENU, KeyTransition::Down), false, true);
        assert!(!d1.swallow);
        assert!(d1.events.is_empty());

        let d2 = sm.process_key(key_event(VK_TAB, KeyTransition::Down), false, true);
        assert!(d2.swallow);
        assert!(!d2.inject_win_mask);
        assert_eq!(
            collect_events(&d2),
            vec![InputEvent::AltTabTrigger { reverse: false }]
        );

        let d3 = sm.process_key(key_event(VK_TAB, KeyTransition::Up), false, true);
        assert!(d3.swallow);
        assert!(d3.events.is_empty());

        let d4 = sm.process_key(key_event(VK_LMENU, KeyTransition::Up), true, true);
        assert!(!d4.swallow, "Alt keyup must not be swallowed");
        assert_eq!(collect_events(&d4), vec![InputEvent::AltReleased]);
    }

    #[test]
    fn alt_shift_tab_reverse() {
        let mut sm = HotkeyStateMachine::new(HotkeysConfig::default());

        sm.process_key(key_event(VK_RMENU, KeyTransition::Down), false, true);
        sm.process_key(key_event(VK_LSHIFT, KeyTransition::Down), false, true);

        let d = sm.process_key(key_event(VK_TAB, KeyTransition::Down), false, true);
        assert!(d.swallow);
        assert_eq!(
            collect_events(&d),
            vec![InputEvent::AltTabTrigger { reverse: true }]
        );

        let d_up = sm.process_key(key_event(VK_TAB, KeyTransition::Up), true, true);
        assert!(d_up.swallow);

        let d_shift_up = sm.process_key(key_event(VK_LSHIFT, KeyTransition::Up), true, true);
        assert!(!d_shift_up.swallow);

        let d_alt_up = sm.process_key(key_event(VK_RMENU, KeyTransition::Up), true, true);
        assert!(!d_alt_up.swallow);
        assert_eq!(collect_events(&d_alt_up), vec![InputEvent::AltReleased]);
    }

    #[test]
    fn alt_backtick_only_when_session_or_overlay_active() {
        let mut sm = HotkeyStateMachine::new(HotkeysConfig::default());

        sm.process_key(key_event(VK_LMENU, KeyTransition::Down), false, true);

        // Not active yet -> pass through
        let d_idle = sm.process_key(key_event(VK_OEM_3, KeyTransition::Down), false, true);
        assert!(!d_idle.swallow);
        assert!(d_idle.events.is_empty());

        // Trigger Alt+Tab to start session (even before overlay_active atomic flips)
        let _ = sm.process_key(key_event(VK_TAB, KeyTransition::Down), false, true);
        let _ = sm.process_key(key_event(VK_TAB, KeyTransition::Up), false, true);

        let d_tick = sm.process_key(key_event(VK_OEM_3, KeyTransition::Down), false, true);
        assert!(d_tick.swallow);
        assert_eq!(
            collect_events(&d_tick),
            vec![InputEvent::AltBacktick { reverse: false }]
        );
        let d_tick_up = sm.process_key(key_event(VK_OEM_3, KeyTransition::Up), false, true);
        assert!(d_tick_up.swallow);

        // With Shift held and overlay_active = true
        sm.process_key(key_event(VK_RSHIFT, KeyTransition::Down), true, true);
        let d_rev = sm.process_key(key_event(VK_OEM_3, KeyTransition::Down), true, true);
        assert!(d_rev.swallow);
        assert_eq!(
            collect_events(&d_rev),
            vec![InputEvent::AltBacktick { reverse: true }]
        );
    }

    #[test]
    fn alt_release_ignored_when_no_session_and_overlay_hidden() {
        let mut sm = HotkeyStateMachine::new(HotkeysConfig::default());

        sm.process_key(key_event(VK_LMENU, KeyTransition::Down), false, true);
        let d = sm.process_key(key_event(VK_LMENU, KeyTransition::Up), false, true);
        assert!(!d.swallow);
        assert!(d.events.is_empty());

        // Generic VK_MENU release when overlay_active is true should still emit AltReleased
        sm.process_key(key_event(VK_MENU, KeyTransition::Down), true, true);
        let d_menu = sm.process_key(key_event(VK_MENU, KeyTransition::Up), true, true);
        assert!(!d_menu.swallow);
        assert_eq!(collect_events(&d_menu), vec![InputEvent::AltReleased]);
    }

    #[test]
    fn win_tab_mask_key_and_repeat_suppression() {
        let mut sm = HotkeyStateMachine::new(HotkeysConfig::default());

        let d_win = sm.process_key(key_event(VK_LWIN, KeyTransition::Down), false, true);
        assert!(!d_win.swallow);

        // Initial Win+Tab down -> swallow, inject mask key, emit WinTabTrigger
        let d1 = sm.process_key(key_event(VK_TAB, KeyTransition::Down), false, true);
        assert!(d1.swallow);
        assert!(d1.inject_win_mask);
        assert_eq!(collect_events(&d1), vec![InputEvent::WinTabTrigger]);

        // Held key repeat -> swallow, NO mask re-injection, NO duplicate WinTabTrigger
        let d2 = sm.process_key(key_event(VK_TAB, KeyTransition::Down), true, true);
        assert!(d2.swallow);
        assert!(!d2.inject_win_mask);
        assert!(d2.events.is_empty());

        // Tab up -> swallowed, clears held state
        let d3 = sm.process_key(key_event(VK_TAB, KeyTransition::Up), true, true);
        assert!(d3.swallow);

        // Pressing Tab again while Win is still held -> fires a new WinTabTrigger
        let d4 = sm.process_key(key_event(VK_TAB, KeyTransition::Down), true, true);
        assert!(d4.swallow);
        assert!(d4.inject_win_mask);
        assert_eq!(collect_events(&d4), vec![InputEvent::WinTabTrigger]);

        let d5 = sm.process_key(key_event(VK_TAB, KeyTransition::Up), true, true);
        assert!(d5.swallow);

        let d_win_up = sm.process_key(key_event(VK_LWIN, KeyTransition::Up), true, true);
        assert!(!d_win_up.swallow);
    }

    #[test]
    fn locked_overlay_keys_handled_without_alt_held() {
        let mut sm = HotkeyStateMachine::new(HotkeysConfig::default());

        let cases = [
            (VK_TAB, InputEvent::AltTabTrigger { reverse: false }),
            (VK_SPACE, InputEvent::AltTabToggleLock),
            (VK_LEFT, InputEvent::Navigate { dx: -1, dy: 0 }),
            (VK_RIGHT, InputEvent::Navigate { dx: 1, dy: 0 }),
            (VK_UP, InputEvent::Navigate { dx: 0, dy: -1 }),
            (VK_DOWN, InputEvent::Navigate { dx: 0, dy: 1 }),
            (VK_RETURN, InputEvent::Confirm),
            (VK_ESCAPE, InputEvent::Cancel),
        ];

        for (vk, expected) in cases {
            let down = sm.process_key(key_event(vk, KeyTransition::Down), true, true);
            assert!(down.swallow, "{:?} down should be swallowed", vk);
            assert_eq!(collect_events(&down), vec![expected]);

            // Even if overlay becomes inactive before keyup, matching keyup is swallowed cleanly.
            let up = sm.process_key(key_event(vk, KeyTransition::Up), false, true);
            assert!(up.swallow, "{:?} up should be swallowed", vk);
        }

        // Locked overlay Shift+Tab reverses
        sm.process_key(key_event(VK_LSHIFT, KeyTransition::Down), true, true);
        let rev_tab = sm.process_key(key_event(VK_TAB, KeyTransition::Down), true, true);
        assert!(rev_tab.swallow);
        assert_eq!(
            collect_events(&rev_tab),
            vec![InputEvent::AltTabTrigger { reverse: true }]
        );
    }

    #[test]
    fn disabled_passthrough_and_state_reset() {
        let mut sm = HotkeyStateMachine::new(HotkeysConfig::default());

        // Hold Alt and start Alt+Tab while enabled
        sm.process_key(key_event(VK_LMENU, KeyTransition::Down), false, true);
        let d1 = sm.process_key(key_event(VK_TAB, KeyTransition::Down), false, true);
        assert!(d1.swallow);

        // Disable while Alt is still down -> passes through and resets tracked modifiers
        let d_disabled = sm.process_key(key_event(VK_TAB, KeyTransition::Down), true, false);
        assert!(!d_disabled.swallow);
        assert!(!d_disabled.inject_win_mask);
        assert!(d_disabled.events.is_empty());
        assert!(!sm.modifiers().alt_down());

        // Re-enable -> stale Alt state is gone so plain Tab is NOT treated as Alt+Tab
        let d_plain_tab = sm.process_key(key_event(VK_TAB, KeyTransition::Down), false, true);
        assert!(!d_plain_tab.swallow);
        assert!(d_plain_tab.events.is_empty());
    }

    #[test]
    fn injected_events_are_ignored() {
        let mut sm = HotkeyStateMachine::new(HotkeysConfig::default());

        let injected_alt = HookKeyEvent {
            vk: VK_LMENU_U32,
            transition: KeyTransition::Down,
            is_injected: true,
            async_modifiers: None,
        };
        let d1 = sm.process_key(injected_alt, false, true);
        assert!(!d1.swallow);
        assert!(d1.events.is_empty());
        assert!(!sm.modifiers().alt_down());

        let injected_mask = HookKeyEvent {
            vk: VK_NONAME.0 as u32,
            transition: KeyTransition::Down,
            is_injected: true,
            async_modifiers: None,
        };
        let d2 = sm.process_key(injected_mask, true, true);
        assert!(!d2.swallow);
        assert!(d2.events.is_empty());

        let injected_tab = HookKeyEvent {
            vk: VK_TAB_U32,
            transition: KeyTransition::Down,
            is_injected: true,
            async_modifiers: None,
        };
        let d3 = sm.process_key(injected_tab, true, true);
        assert!(!d3.swallow);
        assert!(d3.events.is_empty());
    }

    #[test]
    fn stuck_alt_recovers_via_async_modifier_reconciliation() {
        let mut sm = HotkeyStateMachine::new(HotkeysConfig::default());

        // Start Alt+Tab session
        sm.process_key(key_event(VK_LMENU, KeyTransition::Down), false, true);
        let d1 = sm.process_key(key_event(VK_TAB, KeyTransition::Down), false, true);
        assert!(d1.swallow);

        // Simulate Alt keyup missed (e.g. UAC prompt), next key sees async_modifiers with alt=false
        let tab_after_uac = HookKeyEvent {
            vk: VK_TAB_U32,
            transition: KeyTransition::Down,
            is_injected: false,
            async_modifiers: Some(ModifierState::default()),
        };
        let d2 = sm.process_key(tab_after_uac, false, true);
        assert!(!d2.swallow);
        assert!(!sm.modifiers().alt_down());
        assert_eq!(collect_events(&d2), vec![InputEvent::AltReleased]);
    }

    #[test]
    fn dangling_tab_keyup_swallowed_when_alt_released_first() {
        let mut sm = HotkeyStateMachine::new(HotkeysConfig::default());

        sm.process_key(key_event(VK_LMENU, KeyTransition::Down), false, true);
        let d_tab = sm.process_key(key_event(VK_TAB, KeyTransition::Down), false, true);
        assert!(d_tab.swallow);

        let d_alt_up = sm.process_key(key_event(VK_LMENU, KeyTransition::Up), true, true);
        assert!(!d_alt_up.swallow);
        assert_eq!(collect_events(&d_alt_up), vec![InputEvent::AltReleased]);

        let d_tab_up = sm.process_key(key_event(VK_TAB, KeyTransition::Up), false, true);
        assert!(d_tab_up.swallow);
    }

    #[test]
    fn config_disables_specific_hotkeys() {
        let mut sm = HotkeyStateMachine::new(HotkeysConfig {
            intercept_alt_tab: false,
            intercept_win_tab: false,
            intercept_alt_backtick: false,
        });

        sm.process_key(key_event(VK_LMENU, KeyTransition::Down), false, true);
        let d_alt_tab = sm.process_key(key_event(VK_TAB, KeyTransition::Down), false, true);
        assert!(!d_alt_tab.swallow);
        assert!(d_alt_tab.events.is_empty());

        let d_tick = sm.process_key(key_event(VK_OEM_3, KeyTransition::Down), true, true);
        assert!(!d_tick.swallow);
        assert!(d_tick.events.is_empty());

        sm.process_key(key_event(VK_LMENU, KeyTransition::Up), false, true);
        sm.process_key(key_event(VK_LWIN, KeyTransition::Down), false, true);
        let d_win_tab = sm.process_key(key_event(VK_TAB, KeyTransition::Down), false, true);
        assert!(!d_win_tab.swallow);
        assert!(!d_win_tab.inject_win_mask);
        assert!(d_win_tab.events.is_empty());
    }

    #[test]
    fn mouse_click_inside_work_rect_swallowed_and_paired_up_swallowed_after_hide() {
        let mut mouse = MouseClickState::new(RectPx::new(100, 40, 2020, 1080));

        // Left button down inside work_rect while overlay_active = true
        let (swallow_down, ev_down) = mouse.process_mouse(WM_LBUTTONDOWN, 500, 300, false, true, true);
        assert!(swallow_down);
        assert_eq!(
            ev_down,
            Some(InputEvent::PointerDown {
                x: 400.0,
                y: 260.0,
                button: MouseButton::Left,
            })
        );

        // Even after overlay_active flips false immediately on activation, paired UP must be swallowed
        let (swallow_up, ev_up) = mouse.process_mouse(WM_LBUTTONUP, 500, 300, false, false, true);
        assert!(swallow_up);
        assert_eq!(ev_up, None);

        // Next stray UP without a swallowed DOWN passes through
        let (swallow_extra_up, ev_extra_up) =
            mouse.process_mouse(WM_LBUTTONUP, 500, 300, false, false, true);
        assert!(!swallow_extra_up);
        assert_eq!(ev_extra_up, None);
    }

    #[test]
    fn mouse_click_on_taskbar_outside_work_rect_passes_through() {
        let mut mouse = MouseClickState::new(RectPx::new(0, 0, 1920, 1032));

        // Click on Windows taskbar at y = 1050 (bottom edge is exclusive: >= 1032 is outside)
        let (swallow_down, ev_down) = mouse.process_mouse(WM_LBUTTONDOWN, 960, 1050, false, true, true);
        assert!(!swallow_down);
        assert_eq!(ev_down, None);

        let (swallow_up, ev_up) = mouse.process_mouse(WM_LBUTTONUP, 960, 1050, false, true, true);
        assert!(!swallow_up);
        assert_eq!(ev_up, None);

        // Exact right/bottom boundary is also outside
        assert_eq!(
            mouse.process_mouse(WM_LBUTTONDOWN, 1920, 500, false, true, true),
            (false, None)
        );
        assert_eq!(
            mouse.process_mouse(WM_LBUTTONDOWN, 500, 1032, false, true, true),
            (false, None)
        );
    }

    #[test]
    fn mouse_click_when_idle_or_disabled_passes_through() {
        let mut mouse = MouseClickState::new(RectPx::new(0, 0, 1920, 1032));

        // Idle (overlay_active = false)
        assert_eq!(
            mouse.process_mouse(WM_LBUTTONDOWN, 500, 500, false, false, true),
            (false, None)
        );
        assert_eq!(
            mouse.process_mouse(WM_LBUTTONUP, 500, 500, false, false, true),
            (false, None)
        );

        // Disabled (enabled = false)
        assert_eq!(
            mouse.process_mouse(WM_LBUTTONDOWN, 500, 500, false, true, false),
            (false, None)
        );
    }

    #[test]
    fn mouse_injected_clicks_and_non_click_messages_are_ignored() {
        use windows::Win32::UI::WindowsAndMessaging::{WM_MOUSEMOVE, WM_MOUSEWHEEL};

        let mut mouse = MouseClickState::new(RectPx::new(0, 0, 1920, 1032));

        // Injected click is passed through and ignored
        assert_eq!(
            mouse.process_mouse(WM_LBUTTONDOWN, 500, 500, true, true, true),
            (false, None)
        );
        assert_eq!(
            mouse.process_mouse(WM_LBUTTONUP, 500, 500, true, true, true),
            (false, None)
        );

        // Other mouse messages pass through immediately
        assert_eq!(
            mouse.process_mouse(WM_MOUSEMOVE, 500, 500, false, true, true),
            (false, None)
        );
        assert_eq!(
            mouse.process_mouse(WM_MOUSEWHEEL, 500, 500, false, true, true),
            (false, None)
        );
    }

    #[test]
    fn alt_tab_injects_silent_mask_once_per_session() {
        let mut sm = HotkeyStateMachine::new(HotkeysConfig::default());

        // Start session: Alt down -> Tab down => inject_alt_mask == true
        let d_alt_down = sm.process_key(key_event(VK_LMENU, KeyTransition::Down), false, true);
        assert!(!d_alt_down.inject_alt_mask);

        let d_tab1 = sm.process_key(key_event(VK_TAB, KeyTransition::Down), false, true);
        assert!(d_tab1.swallow);
        assert!(d_tab1.inject_alt_mask);
        let d_tab1_up = sm.process_key(key_event(VK_TAB, KeyTransition::Up), true, true);
        assert!(!d_tab1_up.inject_alt_mask);

        // Second Tab while holding Alt => inject_alt_mask == false
        let d_tab2 = sm.process_key(key_event(VK_TAB, KeyTransition::Down), true, true);
        assert!(d_tab2.swallow);
        assert!(!d_tab2.inject_alt_mask);
        let _ = sm.process_key(key_event(VK_TAB, KeyTransition::Up), true, true);

        // Release Alt to end session
        let d_alt_up = sm.process_key(key_event(VK_LMENU, KeyTransition::Up), true, true);
        assert!(!d_alt_up.inject_alt_mask);
        assert_eq!(collect_events(&d_alt_up), vec![InputEvent::AltReleased]);

        // New Alt + Tab session => inject_alt_mask == true again
        let _ = sm.process_key(key_event(VK_LMENU, KeyTransition::Down), false, true);
        let d_tab3 = sm.process_key(key_event(VK_TAB, KeyTransition::Down), false, true);
        assert!(d_tab3.swallow);
        assert!(d_tab3.inject_alt_mask);
    }

    #[test]
    fn mouse_work_rect_updates_dynamically_for_late_taskbar() {
        // Simulates startup before taskbar AppBar registration: full monitor rect
        let mut mouse = MouseClickState::new(RectPx::new(0, 0, 1920, 1080));
        let (swallow_before, _) = mouse.process_mouse(WM_LBUTTONDOWN, 960, 1050, false, true, true);
        assert!(swallow_before);
        let _ = mouse.process_mouse(WM_LBUTTONUP, 960, 1050, false, true, true);

        // Once taskbar registers its work area, clicks in taskbar band pass through
        mouse.set_work_rect(RectPx::new(0, 0, 1920, 1032));
        let (swallow_after, ev_after) =
            mouse.process_mouse(WM_LBUTTONDOWN, 960, 1050, false, true, true);
        assert!(!swallow_after);
        assert_eq!(ev_after, None);
    }

    #[test]
    fn mouse_taskbar_app_click_swallows_and_other_taskbar_cancels_without_swallow() {
        use crate::taskbar::TaskbarAppTarget;
        use crate::types::HwndKey;

        let mut mouse = MouseClickState::new(RectPx::new(0, 0, 2560, 1528));
        let target = TaskbarAppTarget {
            rect: RectPx::new(1000, 1532, 1064, 1596),
            hwnd: HwndKey(777),
            is_minimized: true,
        };

        // Clicking a running app icon on taskbar swallows both Down and Up and emits TaskbarAppClick.
        let (swallow_down, ev_down) = mouse.process_mouse_with_taskbar(
            WM_LBUTTONDOWN,
            1030,
            1560,
            false,
            true,
            true,
            TaskbarHit::App(target),
        );
        assert!(swallow_down);
        assert_eq!(
            ev_down,
            Some(InputEvent::TaskbarAppClick {
                hwnd: HwndKey(777),
                is_minimized: true,
            })
        );
        let (swallow_up, ev_up) = mouse.process_mouse_with_taskbar(
            WM_LBUTTONUP,
            1030,
            1560,
            false,
            true,
            true,
            TaskbarHit::Outside,
        );
        assert!(swallow_up);
        assert_eq!(ev_up, None);

        // Clicking Start / Tray / unlaunched pinned icon does NOT swallow, and emits Cancel.
        let (swallow_other, ev_other) = mouse.process_mouse_with_taskbar(
            WM_LBUTTONDOWN,
            500,
            1560,
            false,
            true,
            true,
            TaskbarHit::OtherTaskbar,
        );
        assert!(!swallow_other);
        assert_eq!(ev_other, Some(InputEvent::Cancel));
        let (swallow_other_up, _) = mouse.process_mouse_with_taskbar(
            WM_LBUTTONUP,
            500,
            1560,
            false,
            true,
            true,
            TaskbarHit::Outside,
        );
        assert!(!swallow_other_up);
    }
}
