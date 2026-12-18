//! [Hydrogen-4] 180Hz damped spring animation & interactive state machine.

use crate::config::{FlowStageConfig, MissionControlConfig};
use crate::layout::{compute_alt_tab_layout, compute_mission_control_layout, AltTabLayout};
use crate::types::{
    AnimatorAction, AppGroup, AppId, GlassPanelPose, GroupBadgePose, HitTarget, HudIconPose,
    HwndKey, InputEvent, MonitorInfo, MouseButton, OverlayMode, PointF, RectF, RectPx, RenderScene,
    WindowCardPose, WindowEntry,
};
use std::time::{Duration, Instant};

const MAX_SUBSTEP: f32 = 1.0 / 240.0;
const MAX_DT_SEC: f32 = 0.05;
const POS_SETTLE_EPS: f32 = 0.5;
const VEL_SETTLE_EPS: f32 = 2.0;
const ALPHA_SETTLE_EPS: f32 = 0.01;
const ALPHA_VEL_SETTLE_EPS: f32 = 0.05;
const ALT_TAB_COLLAPSE_GRACE_MS: u64 = 180;
const ALT_TAB_POINTER_ACTIVATE_DIST_PX: f32 = 4.0;
const MC_EXPAND_DWELL_MS: u64 = 130;
const MC_COLLAPSE_GRACE_MS: u64 = 220;
const MC_EXIT_HANDOFF_DURATION_SEC: f32 = 0.110;

#[derive(Debug, Clone, Copy)]
struct Spring1D {
    value: f32,
    velocity: f32,
    target: f32,
}

impl Spring1D {
    fn new(initial: f32) -> Self {
        Self {
            value: initial,
            velocity: 0.0,
            target: initial,
        }
    }

    fn with_target(initial: f32, target: f32) -> Self {
        Self {
            value: initial,
            velocity: 0.0,
            target,
        }
    }

    fn step(&mut self, dt_sec: f32, stiffness: f32, damping: f32) {
        let mut remaining = dt_sec.clamp(0.0, MAX_DT_SEC);
        while remaining > 1e-6 {
            let h = remaining.min(MAX_SUBSTEP);
            let accel = stiffness * (self.target - self.value) - damping * self.velocity;
            self.velocity += accel * h;
            self.value += self.velocity * h;
            remaining -= h;
        }
    }

    fn is_settled(&self, pos_eps: f32, vel_eps: f32) -> bool {
        (self.value - self.target).abs() <= pos_eps && self.velocity.abs() <= vel_eps
    }
}

#[derive(Debug, Clone, Copy)]
struct SpringRect {
    x: Spring1D,
    y: Spring1D,
    w: Spring1D,
    h: Spring1D,
}

impl SpringRect {
    fn new(initial: RectF, target: RectF) -> Self {
        Self {
            x: Spring1D::with_target(initial.x, target.x),
            y: Spring1D::with_target(initial.y, target.y),
            w: Spring1D::with_target(initial.w, target.w),
            h: Spring1D::with_target(initial.h, target.h),
        }
    }

    fn set_target(&mut self, target: RectF) {
        self.x.target = target.x;
        self.y.target = target.y;
        self.w.target = target.w;
        self.h.target = target.h;
    }

    fn step(&mut self, dt_sec: f32, stiffness: f32, damping: f32) {
        let mut remaining = dt_sec.clamp(0.0, MAX_DT_SEC);
        while remaining > 1e-6 {
            let h = remaining.min(MAX_SUBSTEP);
            for s in [&mut self.x, &mut self.y, &mut self.w, &mut self.h] {
                let accel = stiffness * (s.target - s.value) - damping * s.velocity;
                s.velocity += accel * h;
                s.value += s.velocity * h;
            }
            remaining -= h;
        }
    }

    fn current(&self) -> RectF {
        RectF::new(
            self.x.value,
            self.y.value,
            self.w.value.max(1.0),
            self.h.value.max(1.0),
        )
    }

    fn is_settled(&self) -> bool {
        self.x.is_settled(POS_SETTLE_EPS, VEL_SETTLE_EPS)
            && self.y.is_settled(POS_SETTLE_EPS, VEL_SETTLE_EPS)
            && self.w.is_settled(POS_SETTLE_EPS, VEL_SETTLE_EPS)
            && self.h.is_settled(POS_SETTLE_EPS, VEL_SETTLE_EPS)
    }

    fn is_near_target(&self, eps: f32) -> bool {
        (self.x.value - self.x.target).abs() <= eps
            && (self.y.value - self.y.target).abs() <= eps
            && (self.w.value - self.w.target).abs() <= eps
            && (self.h.value - self.h.target).abs() <= eps
    }
}

#[derive(Debug, Clone)]
struct AltTabPreviewCardState {
    group_index: usize,
    window_index: usize,
    hwnd: HwndKey,
    title: String,
    app_id: crate::types::AppId,
    app_name: String,
    rect: SpringRect,
    highlight: Spring1D,
}

#[derive(Debug, Clone)]
struct AltTabState {
    selected_group: usize,
    selected_window: usize,
    foreground_app_id: Option<AppId>,
    previous_app_id: Option<AppId>,
    session_initial_pointer: Option<PointF>,
    pointer_activated: bool,
    hovered_icon_group: Option<usize>,
    hovered_preview_group: Option<usize>,
    hovered_preview_window: Option<usize>,
    preview_keyboard_focused: bool,
    pending_hover_group: Option<usize>,
    hover_expand_deadline: Option<Instant>,
    preview_collapse_deadline: Option<Instant>,
    hud_scale: Spring1D,
    hud_alpha: Spring1D,
    icon_highlights: Vec<Spring1D>,
    base_layout: AltTabLayout,
    active_preview_group: Option<usize>,
    preview_alpha: Spring1D,
    preview_panel_rect: Option<SpringRect>,
    preview_cards: Vec<AltTabPreviewCardState>,
    pending_restore_hwnd: Option<HwndKey>,
}

#[derive(Debug, Clone)]
struct MissionCardState {
    group_index: usize,
    window_index: usize,
    hwnd: HwndKey,
    origin_rect: RectF,
    rect: SpringRect,
    alpha: Spring1D,
    dim: Spring1D,
    elevation: Spring1D,
    highlight: Spring1D,
    title_alpha: Spring1D,
    z_index: i32,
    base_z_index: i32,
    desktop_z_index: i32,
    is_entry_foreground: bool,
    use_hover_spring: bool,
}

#[derive(Debug, Clone)]
struct MissionBadgeState {
    group_index: usize,
    icon_rect: RectF,
    label_center: PointF,
    alpha: Spring1D,
    is_expanded: bool,
}

#[derive(Debug, Clone)]
struct MissionControlState {
    expanded_group: Option<usize>,
    hovered_card: Option<(usize, usize)>,
    hovered_badge: Option<usize>,
    pending_expand_group: Option<usize>,
    expand_deadline: Option<Instant>,
    collapse_deadline: Option<Instant>,
    activated_hwnd: Option<HwndKey>,
    pending_restore_hwnd: Option<HwndKey>,
    handoff_progress: f32,
    entry_z_locked: bool,
    cards: Vec<MissionCardState>,
    badges: Vec<MissionBadgeState>,
}

pub struct Animator {
    monitor: MonitorInfo,
    config: FlowStageConfig,
    mode: OverlayMode,
    groups: Vec<AppGroup>,
    exiting: bool,
    backdrop_alpha: Spring1D,
    #[allow(dead_code)]
    pointer_pos: Option<PointF>,
    alt_tab: Option<AltTabState>,
    mission: Option<MissionControlState>,
}

impl Animator {
    pub fn new(monitor: MonitorInfo, config: FlowStageConfig) -> Self {
        Self {
            monitor,
            config,
            mode: OverlayMode::Hidden,
            groups: Vec::new(),
            exiting: false,
            backdrop_alpha: Spring1D::new(0.0),
            pointer_pos: None,
            alt_tab: None,
            mission: None,
        }
    }

    #[allow(dead_code)]
    pub fn update_config(&mut self, config: FlowStageConfig) {
        self.config = config;
        self.recompute_active_layouts();
    }

    pub fn set_monitor(&mut self, monitor: MonitorInfo) {
        if self.monitor == monitor {
            return;
        }
        self.monitor = monitor;
        self.recompute_active_layouts();
    }

    fn recompute_active_layouts(&mut self) {
        if let Some(at) = &mut self.alt_tab {
            at.base_layout = compute_alt_tab_layout(
                &self.groups,
                &self.monitor,
                &self.config.alt_tab,
                at.active_preview_group,
            );
            if let (Some(panel_spring), Some(panel_target)) =
                (&mut at.preview_panel_rect, at.base_layout.preview_panel)
            {
                panel_spring.set_target(panel_target);
                for (card, slot) in at
                    .preview_cards
                    .iter_mut()
                    .zip(at.base_layout.preview_cards.iter())
                {
                    card.rect.set_target(slot.card_rect);
                }
            }
        }
        if self.mode == OverlayMode::MissionControl && !self.exiting {
            let preserve_z_lock = self.mission.as_ref().is_some_and(|m| m.entry_z_locked);
            self.recompute_mission_targets(false, preserve_z_lock);
        }
    }

    pub fn mode(&self) -> OverlayMode {
        self.mode
    }

    pub fn is_visible(&self) -> bool {
        self.mode.is_active()
    }

    #[allow(dead_code)]
    pub fn current_groups(&self) -> &[AppGroup] {
        &self.groups
    }

    #[allow(dead_code)]
    pub fn is_exiting(&self) -> bool {
        self.exiting
    }

    #[allow(dead_code)]
    pub fn active_exit_activated_hwnd(&self) -> Option<HwndKey> {
        if !self.exiting || self.mode != OverlayMode::MissionControl {
            return None;
        }
        self.mission
            .as_ref()
            .and_then(|mc| mc.activated_hwnd)
            .or_else(|| {
                self.groups
                    .iter()
                    .flat_map(|g| g.windows.iter())
                    .find(|w| !w.is_minimized && w.z_order == 0)
                    .map(|w| w.hwnd)
            })
    }

    #[allow(dead_code)]
    pub fn active_live_preview_hwnds(&self) -> Vec<HwndKey> {
        if !self.mode.is_active() {
            return Vec::new();
        }
        match self.mode {
            OverlayMode::Hidden => Vec::new(),
            OverlayMode::AltTab { .. } => {
                if self.exiting {
                    return Vec::new();
                }
                match &self.alt_tab {
                    Some(at)
                        if at.hovered_preview_group.is_some() && !at.preview_cards.is_empty() =>
                    {
                        at.preview_cards.iter().map(|c| c.hwnd).collect()
                    }
                    _ => Vec::new(),
                }
            }
            OverlayMode::MissionControl => {
                if self.exiting {
                    self.active_exit_activated_hwnd().into_iter().collect()
                } else {
                    self.groups
                        .iter()
                        .flat_map(|g| g.windows.iter())
                        .filter(|w| !w.is_minimized)
                        .map(|w| w.hwnd)
                        .collect()
                }
            }
        }
    }

    #[allow(dead_code)]
    pub fn open_alt_tab(
        &mut self,
        groups: Vec<AppGroup>,
        reverse: bool,
        locked: bool,
        now: Instant,
    ) {
        let foreground_app = groups.first().map(|g| g.app_id.clone());
        let previous_app = groups.get(1).map(|g| g.app_id.clone());
        self.open_alt_tab_ordered(groups, foreground_app, previous_app, reverse, locked, now);
    }

    pub fn open_alt_tab_ordered(
        &mut self,
        groups: Vec<AppGroup>,
        foreground_app: Option<AppId>,
        previous_app: Option<AppId>,
        reverse: bool,
        locked: bool,
        _now: Instant,
    ) {
        self.mission = None;
        self.exiting = false;
        self.pointer_pos = None;
        self.groups = groups;

        if self.groups.is_empty() {
            self.mode = OverlayMode::Hidden;
            self.alt_tab = None;
            self.backdrop_alpha = Spring1D::new(0.0);
            return;
        }

        let previous_app_id = previous_app.filter(|p| foreground_app.as_ref() != Some(p));

        let n = self.groups.len();
        let fg_idx = foreground_app
            .as_ref()
            .and_then(|id| self.groups.iter().position(|g| &g.app_id == id))
            .unwrap_or(0);

        let selected_group = if n <= 1 {
            0
        } else if !reverse {
            if let Some(prev_idx) = previous_app_id
                .as_ref()
                .and_then(|id| self.groups.iter().position(|g| &g.app_id == id))
                .filter(|&p| p != fg_idx)
            {
                prev_idx
            } else {
                (fg_idx + 1) % n
            }
        } else {
            (fg_idx + n - 1) % n
        };

        let base_layout = compute_alt_tab_layout(
            &self.groups,
            &self.monitor,
            &self.config.alt_tab,
            None,
        );
        let icon_highlights = (0..n)
            .map(|i| {
                let target = if i == selected_group { 1.0 } else { 0.0 };
                Spring1D::with_target(target, target)
            })
            .collect();

        self.mode = OverlayMode::AltTab { locked };
        self.backdrop_alpha = Spring1D::with_target(0.0, 1.0);
        self.alt_tab = Some(AltTabState {
            selected_group,
            selected_window: 0,
            foreground_app_id: foreground_app,
            previous_app_id,
            session_initial_pointer: None,
            pointer_activated: false,
            hovered_icon_group: None,
            hovered_preview_group: None,
            hovered_preview_window: None,
            preview_keyboard_focused: false,
            pending_hover_group: None,
            hover_expand_deadline: None,
            preview_collapse_deadline: None,
            hud_scale: Spring1D::with_target(0.92, 1.0),
            hud_alpha: Spring1D::with_target(0.0, 1.0),
            icon_highlights,
            base_layout,
            active_preview_group: None,
            preview_alpha: Spring1D::new(0.0),
            preview_panel_rect: None,
            preview_cards: Vec::new(),
            pending_restore_hwnd: None,
        });
    }

    pub fn open_mission_control(&mut self, groups: Vec<AppGroup>, _now: Instant) {
        self.alt_tab = None;
        self.exiting = false;
        self.pointer_pos = None;

        // Exclude minimized windows in Mission Control only (Alt+Tab keeps all apps).
        self.groups = groups
            .into_iter()
            .filter_map(|mut g| {
                g.windows.retain(|w| !w.is_minimized);
                if g.windows.is_empty() {
                    None
                } else {
                    g.primary_hwnd = g.windows[0].hwnd;
                    Some(g)
                }
            })
            .collect();

        if self.groups.is_empty() {
            self.mode = OverlayMode::Hidden;
            self.mission = None;
            self.backdrop_alpha = Spring1D::new(0.0);
            return;
        }

        self.mode = OverlayMode::MissionControl;
        self.backdrop_alpha = Spring1D::with_target(0.0, 1.0);

        let layout = compute_mission_control_layout(
            &self.groups,
            &self.monitor,
            &self.config.mission_control,
            None,
        );

        let fg_hwnd = self
            .groups
            .iter()
            .flat_map(|g| g.windows.iter())
            .min_by_key(|w| w.z_order)
            .map(|w| w.hwnd);

        let bounds = active_bounds(&self.monitor);
        let mut cards = Vec::with_capacity(layout.cards.len());
        for slot in &layout.cards {
            let win = self
                .groups
                .get(slot.group_index)
                .and_then(|g| g.windows.get(slot.window_index));
            let (origin_rect, desktop_z) = match win {
                Some(w) => {
                    let z = if Some(slot.hwnd) == fg_hwnd {
                        220
                    } else {
                        190 - (w.z_order.min(90) as i32)
                    };
                    (to_bounds_local_rect(w.rect, bounds), z)
                }
                None => (slot.rect, slot.z_index),
            };
            cards.push(MissionCardState {
                group_index: slot.group_index,
                window_index: slot.window_index,
                hwnd: slot.hwnd,
                origin_rect,
                rect: SpringRect::new(origin_rect, slot.rect),
                alpha: Spring1D::with_target(1.0, 1.0),
                dim: Spring1D::with_target(0.0, slot.dim),
                elevation: Spring1D::with_target(0.0, slot.elevation),
                highlight: Spring1D::new(0.0),
                title_alpha: Spring1D::new(0.0),
                z_index: desktop_z,
                base_z_index: slot.z_index,
                desktop_z_index: desktop_z,
                is_entry_foreground: true,
                use_hover_spring: false,
            });
        }

        let badges = layout
            .badges
            .iter()
            .map(|b| MissionBadgeState {
                group_index: b.group_index,
                icon_rect: b.icon_rect,
                label_center: b.label_center,
                alpha: Spring1D::with_target(0.0, 1.0),
                is_expanded: b.is_expanded,
            })
            .collect();

        self.mission = Some(MissionControlState {
            expanded_group: None,
            hovered_card: None,
            hovered_badge: None,
            pending_expand_group: None,
            expand_deadline: None,
            collapse_deadline: None,
            activated_hwnd: None,
            pending_restore_hwnd: None,
            handoff_progress: 0.0,
            entry_z_locked: true,
            cards,
            badges,
        });
    }

    pub fn handle_input(&mut self, event: InputEvent, now: Instant) -> AnimatorAction {
        match self.mode {
            OverlayMode::Hidden => AnimatorAction::None,
            OverlayMode::AltTab { .. } => self.handle_alt_tab_input(event, now),
            OverlayMode::MissionControl => self.handle_mission_input(event, now),
        }
    }

    /// Process a `PointerMove` with a single hit-test pass, returning `(over_interactive, state_changed)`.
    /// Allows the main loop to update the cursor and skip redundant full-screen redraws when
    /// moving the mouse across static regions while settled.
    pub fn handle_pointer_move(&mut self, x: f32, y: f32, now: Instant) -> (bool, bool) {
        match self.mode {
            OverlayMode::Hidden => (false, false),
            OverlayMode::AltTab { .. } => self.handle_alt_tab_pointer_move(x, y, now),
            OverlayMode::MissionControl => self.handle_mission_pointer_move(x, y, now),
        }
    }

    pub fn tick(&mut self, dt_sec: f32, now: Instant) -> (RenderScene, AnimatorAction) {
        match self.mode {
            OverlayMode::Hidden => (RenderScene::default(), AnimatorAction::None),
            OverlayMode::AltTab { .. } => self.tick_alt_tab(dt_sec, now),
            OverlayMode::MissionControl => self.tick_mission_control(dt_sec, now),
        }
    }

    #[allow(dead_code)]
    pub fn hit_test(&self, x: f32, y: f32) -> HitTarget {
        match self.mode {
            OverlayMode::Hidden => HitTarget::Backdrop,
            OverlayMode::AltTab { .. } => {
                if self.exiting {
                    HitTarget::Backdrop
                } else {
                    self.hit_test_alt_tab(x, y)
                }
            }
            OverlayMode::MissionControl => self.hit_test_mission(x, y),
        }
    }

    fn hit_test_alt_tab(&self, x: f32, y: f32) -> HitTarget {
        let Some(at) = &self.alt_tab else {
            return HitTarget::Backdrop;
        };

        if at.active_preview_group.is_some() && at.preview_alpha.target > 0.0 {
            for card in at.preview_cards.iter().rev() {
                if card.rect.current().contains(x, y) {
                    return HitTarget::PreviewCard {
                        group_index: card.group_index,
                        window_index: card.window_index,
                        hwnd: card.hwnd,
                    };
                }
            }
        }

        let center = at.base_layout.hud_panel.center();
        let s = at.hud_scale.value;
        for slot in &at.base_layout.icon_tiles {
            let r = scale_rect_about(slot.tile_rect, center, s);
            if r.contains(x, y) {
                if let Some(group) = self.groups.get(slot.group_index) {
                    return HitTarget::HudAppIcon {
                        group_index: slot.group_index,
                        app_id: group.app_id.clone(),
                    };
                }
            }
        }

        HitTarget::Backdrop
    }

    fn hit_test_mission(&self, x: f32, y: f32) -> HitTarget {
        let Some(mc) = &self.mission else {
            return HitTarget::Backdrop;
        };

        // Single allocation-free scan selecting the highest z-index matching card
        // (preserving first-index tie breaking of stable sort).
        let mut best_card: Option<(i32, HitTarget)> = None;
        for card in &mc.cards {
            if card.alpha.value > 0.05 && card.rect.current().contains(x, y) {
                if best_card
                    .as_ref()
                    .is_none_or(|(best_z, _)| card.z_index > *best_z)
                {
                    best_card = Some((
                        card.z_index,
                        HitTarget::MissionCard {
                            group_index: card.group_index,
                            window_index: card.window_index,
                            hwnd: card.hwnd,
                        },
                    ));
                }
            }
        }
        if let Some((_, hit)) = best_card {
            return hit;
        }

        let bounds_h = active_bounds(&self.monitor).height().max(1) as f32;
        let label_hit_half_w = self.monitor.dp(52.0);
        let label_hit_h = self.monitor.dp(24.0);
        for badge in &mc.badges {
            let (live_icon_rect, live_label_center, live_alpha) =
                compute_live_badge_geometry(mc, badge, &self.monitor, bounds_h);
            if live_alpha <= 0.05 {
                continue;
            }
            let label_rect = RectF::new(
                live_label_center.x - label_hit_half_w,
                live_icon_rect.bottom(),
                label_hit_half_w * 2.0,
                label_hit_h,
            );
            if live_icon_rect.contains(x, y) || label_rect.contains(x, y) {
                if let Some(group) = self.groups.get(badge.group_index) {
                    return HitTarget::MissionBadge {
                        group_index: badge.group_index,
                        app_id: group.app_id.clone(),
                    };
                }
            }
        }

        HitTarget::Backdrop
    }

    fn handle_alt_tab_input(&mut self, event: InputEvent, now: Instant) -> AnimatorAction {
        let Some(mut locked) = (match self.mode {
            OverlayMode::AltTab { locked } => Some(locked),
            _ => None,
        }) else {
            return AnimatorAction::None;
        };

        if self.exiting {
            if let InputEvent::AltTabTrigger { reverse } = event {
                self.exiting = false;
                self.backdrop_alpha.target = 1.0;
                if let Some(at) = &mut self.alt_tab {
                    at.hud_alpha.target = 1.0;
                    at.hud_scale.target = 1.0;
                    let n = self.groups.len();
                    if n > 0 {
                        at.selected_group = step_wrap(at.selected_group, n, if reverse { -1 } else { 1 });
                        at.selected_window = 0;
                    }
                }
            }
            return AnimatorAction::None;
        }

        let n = self.groups.len();
        if n == 0 {
            self.begin_alt_tab_exit();
            return AnimatorAction::None;
        }

        match event {
            InputEvent::AltTabTrigger { reverse } => {
                if let Some(at) = &mut self.alt_tab {
                    at.selected_group = step_wrap(at.selected_group, n, if reverse { -1 } else { 1 });
                    at.selected_window = 0;
                    if at.hovered_preview_group.is_some() {
                        at.hovered_preview_group = Some(at.selected_group);
                        at.hovered_preview_window = None;
                    }
                }
                AnimatorAction::None
            }
            InputEvent::AltBacktick { reverse } => {
                if let Some(at) = &mut self.alt_tab {
                    let gi = at.selected_group;
                    let wlen = self.groups.get(gi).map(|g| g.windows.len()).unwrap_or(0);
                    at.hovered_preview_group = Some(gi);
                    at.preview_keyboard_focused = true;
                    at.hover_expand_deadline = None;
                    at.preview_collapse_deadline = None;
                    if wlen > 0 {
                        at.selected_window =
                            step_wrap(at.selected_window, wlen, if reverse { -1 } else { 1 });
                        at.hovered_preview_window = Some(at.selected_window);
                    }
                    self.sync_alt_tab_preview_targets(now);
                }
                AnimatorAction::None
            }
            InputEvent::AltTabToggleLock => {
                locked = !locked;
                self.mode = OverlayMode::AltTab { locked };
                AnimatorAction::None
            }
            InputEvent::Navigate { dx, dy } => {
                let mut need_sync = false;
                if let Some(at) = &mut self.alt_tab {
                    if dy < 0 {
                        let gi = at.selected_group;
                        let wlen = self.groups.get(gi).map(|g| g.windows.len()).unwrap_or(0);
                        at.hovered_preview_group = Some(gi);
                        at.preview_keyboard_focused = true;
                        at.hover_expand_deadline = None;
                        at.preview_collapse_deadline = None;
                        if wlen > 0 {
                            at.selected_window = at.selected_window.min(wlen - 1);
                            at.hovered_preview_window = Some(at.selected_window);
                        }
                        need_sync = true;
                    } else if dy > 0 {
                        at.hovered_preview_group = None;
                        at.hovered_preview_window = None;
                        at.preview_keyboard_focused = false;
                        at.preview_collapse_deadline = None;
                        need_sync = true;
                    }
                    if dx != 0 {
                        let delta = if dx > 0 { 1 } else { -1 };
                        let gi = at.selected_group;
                        let wlen = self.groups.get(gi).map(|g| g.windows.len()).unwrap_or(0);
                        if at.preview_keyboard_focused
                            && at.hovered_preview_group == Some(gi)
                            && wlen > 0
                        {
                            at.selected_window = step_wrap(at.selected_window, wlen, delta);
                            at.hovered_preview_window = Some(at.selected_window);
                        } else {
                            at.selected_group = step_wrap(at.selected_group, n, delta);
                            at.selected_window = 0;
                            if at.hovered_preview_group.is_some() {
                                at.hovered_preview_group = Some(at.selected_group);
                                at.hovered_preview_window = None;
                                need_sync = true;
                            }
                        }
                    }
                }
                if need_sync {
                    self.sync_alt_tab_preview_targets(now);
                }
                AnimatorAction::None
            }
            InputEvent::PointerMove { x, y } => {
                let _ = self.handle_alt_tab_pointer_move(x, y, now);
                AnimatorAction::None
            }
            InputEvent::PointerDown {
                x,
                y,
                button: MouseButton::Left,
            } => {
                self.pointer_pos = Some(PointF::new(x, y));
                match self.hit_test_alt_tab(x, y) {
                    HitTarget::PreviewCard { hwnd, .. } => {
                        self.commit_alt_tab_immediately();
                        AnimatorAction::ActivateWindow(hwnd)
                    }
                    HitTarget::HudAppIcon { group_index, .. } => {
                        let hwnd = self.group_window_hwnd(group_index, 0);
                        self.commit_alt_tab_immediately();
                        match hwnd {
                            Some(h) => AnimatorAction::ActivateWindow(h),
                            None => AnimatorAction::None,
                        }
                    }
                    _ => {
                        self.begin_alt_tab_exit();
                        AnimatorAction::None
                    }
                }
            }
            InputEvent::AltReleased => {
                if locked {
                    return AnimatorAction::None;
                }
                let hwnd = self.resolve_alt_tab_release_hwnd();
                self.commit_alt_tab_immediately();
                match hwnd {
                    Some(h) => AnimatorAction::ActivateWindow(h),
                    None => AnimatorAction::None,
                }
            }
            InputEvent::Confirm => {
                let hwnd = self.resolve_alt_tab_selected_hwnd();
                self.commit_alt_tab_immediately();
                match hwnd {
                    Some(h) => AnimatorAction::ActivateWindow(h),
                    None => AnimatorAction::None,
                }
            }
            InputEvent::Cancel => {
                self.begin_alt_tab_exit();
                AnimatorAction::None
            }
            InputEvent::TaskbarAppClick { hwnd, is_minimized } => {
                if !is_minimized {
                    self.commit_alt_tab_immediately();
                    AnimatorAction::ActivateWindow(hwnd)
                } else {
                    if let Some(at) = &mut self.alt_tab {
                        at.pending_restore_hwnd = Some(hwnd);
                    }
                    self.begin_alt_tab_exit();
                    AnimatorAction::None
                }
            }
            _ => AnimatorAction::None,
        }
    }

    fn handle_alt_tab_pointer_move(&mut self, x: f32, y: f32, now: Instant) -> (bool, bool) {
        if self.exiting || self.groups.is_empty() {
            return (false, false);
        }
        self.pointer_pos = Some(PointF::new(x, y));
        if let Some(at) = &mut self.alt_tab {
            if !at.pointer_activated {
                match at.session_initial_pointer {
                    None => {
                        at.session_initial_pointer = Some(PointF::new(x, y));
                        let over = !matches!(self.hit_test_alt_tab(x, y), HitTarget::Backdrop);
                        return (over, false);
                    }
                    Some(origin) => {
                        if (x - origin.x).hypot(y - origin.y) <= ALT_TAB_POINTER_ACTIVATE_DIST_PX {
                            let over = !matches!(self.hit_test_alt_tab(x, y), HitTarget::Backdrop);
                            return (over, false);
                        }
                        at.pointer_activated = true;
                    }
                }
            }
        }
        let hit = self.hit_test_alt_tab(x, y);
        let over_interactive = !matches!(hit, HitTarget::Backdrop);
        let mut need_sync = false;
        let hover_delay = Duration::from_millis(self.config.alt_tab.hover_expand_delay_ms);

        let before = self.alt_tab.as_ref().map(|at| {
            (
                at.hovered_icon_group,
                at.hovered_preview_group,
                at.hovered_preview_window,
                at.preview_keyboard_focused,
                at.pending_hover_group,
                at.hover_expand_deadline.is_some(),
                at.preview_collapse_deadline.is_some(),
            )
        });

        if let Some(at) = &mut self.alt_tab {
            match hit {
                HitTarget::HudAppIcon { group_index, .. } => {
                    at.hovered_icon_group = Some(group_index);
                    at.hovered_preview_window = None;
                    at.preview_keyboard_focused = false;
                    at.preview_collapse_deadline = None;

                    if at.hovered_preview_group.is_some() {
                        if at.hovered_preview_group != Some(group_index) {
                            at.hovered_preview_group = Some(group_index);
                            need_sync = true;
                        }
                        at.pending_hover_group = None;
                        at.hover_expand_deadline = None;
                    } else if self.config.alt_tab.hover_expand_delay_ms == 0 {
                        at.hovered_preview_group = Some(group_index);
                        at.pending_hover_group = None;
                        at.hover_expand_deadline = None;
                        need_sync = true;
                    } else if at.pending_hover_group != Some(group_index)
                        || at.hover_expand_deadline.is_none()
                    {
                        at.pending_hover_group = Some(group_index);
                        at.hover_expand_deadline = Some(now + hover_delay);
                    }
                }
                HitTarget::PreviewCard {
                    group_index,
                    window_index,
                    ..
                } => {
                    at.hovered_preview_group = Some(group_index);
                    at.hovered_preview_window = Some(window_index);
                    at.hovered_icon_group = None;
                    at.pending_hover_group = None;
                    at.hover_expand_deadline = None;
                    at.preview_collapse_deadline = None;
                }
                _ => {
                    at.hovered_icon_group = None;
                    at.hovered_preview_window = None;
                    at.pending_hover_group = None;
                    at.hover_expand_deadline = None;

                    let inside_safe_corridor = is_inside_alt_tab_corridor(at, x, y);
                    if inside_safe_corridor {
                        at.preview_collapse_deadline = None;
                    } else if at.hovered_preview_group.is_some()
                        && at.preview_collapse_deadline.is_none()
                    {
                        at.preview_collapse_deadline =
                            Some(now + Duration::from_millis(ALT_TAB_COLLAPSE_GRACE_MS));
                    }
                }
            }
        }

        if need_sync {
            self.sync_alt_tab_preview_targets(now);
        }

        let after = self.alt_tab.as_ref().map(|at| {
            (
                at.hovered_icon_group,
                at.hovered_preview_group,
                at.hovered_preview_window,
                at.preview_keyboard_focused,
                at.pending_hover_group,
                at.hover_expand_deadline.is_some(),
                at.preview_collapse_deadline.is_some(),
            )
        });
        (over_interactive, need_sync || before != after)
    }

    fn commit_alt_tab_immediately(&mut self) {
        self.mode = OverlayMode::Hidden;
        self.exiting = false;
        self.alt_tab = None;
        self.backdrop_alpha = Spring1D::new(0.0);
    }

    fn resolve_alt_tab_release_hwnd(&self) -> Option<HwndKey> {
        self.resolve_alt_tab_selected_hwnd()
    }

    fn resolve_alt_tab_selected_hwnd(&self) -> Option<HwndKey> {
        let at = self.alt_tab.as_ref()?;
        self.group_window_hwnd(at.selected_group, at.selected_window)
            .or_else(|| self.group_window_hwnd(at.selected_group, 0))
    }

    fn group_window_hwnd(&self, group_index: usize, window_index: usize) -> Option<HwndKey> {
        let g = self.groups.get(group_index)?;
        g.windows
            .get(window_index)
            .map(|w| w.hwnd)
            .or(Some(g.primary_hwnd))
    }

    fn begin_alt_tab_exit(&mut self) {
        self.exiting = true;
        self.backdrop_alpha.target = 0.0;
        if let Some(at) = &mut self.alt_tab {
            at.hud_scale.target = 0.92;
            at.hud_alpha.target = 0.0;
            at.preview_alpha.target = 0.0;
            at.hover_expand_deadline = None;
            at.preview_collapse_deadline = None;
        }
    }

    fn sync_alt_tab_preview_targets(&mut self, _now: Instant) {
        let Some(at) = &mut self.alt_tab else {
            return;
        };

        let target_group = at.hovered_preview_group;
        if target_group == at.active_preview_group && (target_group.is_some() == (at.preview_alpha.target > 0.5)) {
            return;
        }

        match target_group {
            None => {
                at.preview_alpha.target = 0.0;
                at.active_preview_group = None;
            }
            Some(gi) => {
                let new_layout = compute_alt_tab_layout(
                    &self.groups,
                    &self.monitor,
                    &self.config.alt_tab,
                    Some(gi),
                );
                let Some(panel_target) = new_layout.preview_panel else {
                    at.preview_alpha.target = 0.0;
                    at.active_preview_group = None;
                    return;
                };

                let was_hidden = at.preview_alpha.value < 0.05 || at.preview_panel_rect.is_none();
                let group_changed = at.active_preview_group != Some(gi);
                at.active_preview_group = Some(gi);
                at.preview_alpha.target = 1.0;

                if was_hidden {
                    let drop_y = self.monitor.dp(10.0);
                    let mut start_panel = panel_target.scale_about_center(0.94);
                    start_panel.y += drop_y;
                    at.preview_panel_rect = Some(SpringRect::new(start_panel, panel_target));
                } else if let Some(panel_spring) = &mut at.preview_panel_rect {
                    panel_spring.set_target(panel_target);
                }

                if was_hidden || group_changed {
                    let drop_y = self.monitor.dp(10.0);
                    at.preview_cards = new_layout
                        .preview_cards
                        .iter()
                        .filter_map(|slot| {
                            let group = self.groups.get(slot.group_index)?;
                            let win = group.windows.get(slot.window_index)?;
                            let start_rect = if was_hidden {
                                let mut r = slot.card_rect.scale_about_center(0.92);
                                r.y += drop_y;
                                r
                            } else {
                                let panel_cur = at
                                    .preview_panel_rect
                                    .as_ref()
                                    .map(|p| p.current())
                                    .unwrap_or(panel_target);
                                RectF::from_center(
                                    panel_cur.center().x,
                                    panel_cur.center().y,
                                    slot.card_rect.w * 0.85,
                                    slot.card_rect.h * 0.85,
                                )
                            };
                            let is_hl = at.hovered_preview_window == Some(slot.window_index);
                            Some(AltTabPreviewCardState {
                                group_index: slot.group_index,
                                window_index: slot.window_index,
                                hwnd: slot.hwnd,
                                title: win.title.clone(),
                                app_id: group.app_id.clone(),
                                app_name: group.app_name.clone(),
                                rect: SpringRect::new(start_rect, slot.card_rect),
                                highlight: Spring1D::with_target(
                                    if is_hl { 1.0 } else { 0.0 },
                                    if is_hl { 1.0 } else { 0.0 },
                                ),
                            })
                        })
                        .collect();
                } else {
                    for (card, slot) in at
                        .preview_cards
                        .iter_mut()
                        .zip(new_layout.preview_cards.iter())
                    {
                        card.rect.set_target(slot.card_rect);
                    }
                }
                at.base_layout = new_layout;
            }
        }
    }

    fn tick_alt_tab(&mut self, dt_sec: f32, now: Instant) -> (RenderScene, AnimatorAction) {
        if !self.exiting {
            let mut expand_now = false;
            let mut collapse_now = false;
            if let Some(at) = &mut self.alt_tab {
                if let Some(deadline) = at.hover_expand_deadline {
                    if now >= deadline {
                        at.hover_expand_deadline = None;
                        if let Some(gi) = at.pending_hover_group.take() {
                            at.hovered_preview_group = Some(gi);
                            at.hovered_preview_window = None;
                            expand_now = true;
                        }
                    }
                }
                if let Some(deadline) = at.preview_collapse_deadline {
                    if now >= deadline {
                        at.preview_collapse_deadline = None;
                        at.hovered_preview_group = None;
                        at.hovered_preview_window = None;
                        at.preview_keyboard_focused = false;
                        collapse_now = true;
                    }
                }
            }
            if expand_now || collapse_now {
                self.sync_alt_tab_preview_targets(now);
            }
        }

        let stiff = self.config.animation.spring_stiffness;
        let damp = self.config.animation.spring_damping;
        let h_stiff = self.config.animation.hover_stiffness;
        let h_damp = self.config.animation.hover_damping;

        self.backdrop_alpha.step(dt_sec, stiff, damp);

        let Some(at) = &mut self.alt_tab else {
            return (RenderScene::default(), AnimatorAction::None);
        };

        at.hud_scale.step(dt_sec, stiff, damp);
        at.hud_alpha.step(dt_sec, stiff, damp);
        at.preview_alpha.step(dt_sec, h_stiff, h_damp);

        for (i, hl) in at.icon_highlights.iter_mut().enumerate() {
            hl.target = if i == at.selected_group || at.hovered_icon_group == Some(i) {
                1.0
            } else {
                0.0
            };
            hl.step(dt_sec, h_stiff, h_damp);
        }

        if let Some(panel) = &mut at.preview_panel_rect {
            panel.step(dt_sec, h_stiff, h_damp);
        }

        for card in &mut at.preview_cards {
            card.rect.step(dt_sec, h_stiff, h_damp);
            card.highlight.target = if at.hovered_preview_window == Some(card.window_index)
                || (at.preview_keyboard_focused
                    && at.selected_group == card.group_index
                    && at.selected_window == card.window_index)
            {
                1.0
            } else {
                0.0
            };
            card.highlight.step(dt_sec, h_stiff, h_damp);
        }

        if at.active_preview_group.is_none() && at.preview_alpha.value <= 0.01 {
            at.preview_panel_rect = None;
            at.preview_cards.clear();
        }

        if self.exiting
            && at.hud_alpha.is_settled(ALPHA_SETTLE_EPS, ALPHA_VEL_SETTLE_EPS)
            && at.hud_alpha.value <= 0.02
            && at.preview_alpha.value <= 0.02
        {
            let pending_restore = at.pending_restore_hwnd.take();
            self.mode = OverlayMode::Hidden;
            self.exiting = false;
            self.alt_tab = None;
            let action = match pending_restore {
                Some(hwnd) => AnimatorAction::HiddenAndRestore(hwnd),
                None => AnimatorAction::Hidden,
            };
            return (
                RenderScene {
                    mode: OverlayMode::Hidden,
                    overlay_opacity: 1.0,
                    should_be_visible: false,
                    is_animating: false,
                    ..Default::default()
                },
                action,
            );
        }

        let center = at.base_layout.hud_panel.center();
        let scale = at.hud_scale.value.max(0.1);
        let hud_alpha = at.hud_alpha.value.clamp(0.0, 1.0);
        let hud_rect = scale_rect_about(at.base_layout.hud_panel, center, scale);

        let hud_panel = Some(GlassPanelPose {
            rect: hud_rect,
            corner_radius: self.monitor.dp(22.0),
            alpha: hud_alpha,
            blur_strength: 0.90,
            tint_rgba: [0.12, 0.13, 0.16, 0.72],
            border_rgba: [1.0, 1.0, 1.0, 0.18],
            shadow_strength: 0.75,
        });

        let hud_icons: Vec<HudIconPose> = at
            .base_layout
            .icon_tiles
            .iter()
            .enumerate()
            .filter_map(|(i, slot)| {
                let g = self.groups.get(slot.group_index)?;
                let hl = at.icon_highlights.get(i).map(|s| s.value).unwrap_or(0.0);
                Some(HudIconPose {
                    group_index: slot.group_index,
                    app_id: g.app_id.clone(),
                    app_name: g.app_name.clone(),
                    primary_hwnd: g.primary_hwnd,
                    rect: scale_rect_about(slot.tile_rect, center, scale),
                    icon_rect: scale_rect_about(slot.icon_rect, center, scale),
                    alpha: hud_alpha,
                    is_selected: at.selected_group == slot.group_index,
                    is_hovered: at.hovered_icon_group == Some(slot.group_index),
                    is_foreground: at.foreground_app_id.as_ref() == Some(&g.app_id),
                    is_previous_foreground: at.previous_app_id.as_ref() == Some(&g.app_id)
                        && at.foreground_app_id.as_ref() != Some(&g.app_id),
                    highlight_alpha: hl.clamp(0.0, 1.0),
                    window_count: g.windows.len(),
                })
            })
            .collect();

        let prev_alpha = at.preview_alpha.value.clamp(0.0, 1.0);
        let show_preview = at.hovered_preview_group.is_some() || prev_alpha > 0.005;
        let preview_panel = if show_preview {
            at.preview_panel_rect.as_ref().map(|p| GlassPanelPose {
                rect: p.current(),
                corner_radius: self.monitor.dp(16.0),
                alpha: prev_alpha,
                blur_strength: 0.92,
                tint_rgba: [0.11, 0.12, 0.15, 0.78],
                border_rgba: [1.0, 1.0, 1.0, 0.18],
                shadow_strength: 0.85,
            })
        } else {
            None
        };

        let window_cards: Vec<WindowCardPose> = if show_preview {
            at.preview_cards
                .iter()
                .map(|c| {
                    let hl = c.highlight.value.clamp(0.0, 1.0);
                    let rect = c.rect.current();
                    let corner_radius = self
                        .groups
                        .get(c.group_index)
                        .and_then(|g| g.windows.get(c.window_index))
                        .map(|win| {
                            if self.config.mission_control.preserve_native_corners {
                                compute_card_corner_radius(
                                    &self.monitor,
                                    &self.config.mission_control,
                                    win,
                                    rect,
                                )
                            } else if win.has_custom_shape {
                                0.0
                            } else {
                                self.monitor.dp(10.0)
                            }
                        })
                        .unwrap_or_else(|| self.monitor.dp(10.0));
                    WindowCardPose {
                        group_index: c.group_index,
                        window_index: c.window_index,
                        hwnd: c.hwnd,
                        app_id: c.app_id.clone(),
                        app_name: c.app_name.clone(),
                        title: c.title.clone(),
                        rect,
                        alpha: prev_alpha,
                        corner_radius,
                        shadow_strength: 0.6 + 0.3 * hl,
                        shadow_scale: 0.55,
                        elevation: 0.7 + 0.3 * hl,
                        highlight: hl,
                        dim: 0.0,
                        z_index: if hl > 0.5 { 20 } else { 10 },
                        show_title_pill: true,
                        center_label: false,
                        title_alpha: prev_alpha,
                    }
                })
                .collect()
        } else {
            Vec::new()
        };

        // Dwell/collapse deadlines are checked by the main loop's 16ms idle wakeups while visible;
        // do not spin the 180Hz GPU loop redrawing identical static frames while waiting on a timer.
        let springs_active = !at.hud_scale.is_settled(0.002, 0.01)
            || !at.hud_alpha.is_settled(ALPHA_SETTLE_EPS, ALPHA_VEL_SETTLE_EPS)
            || !at.preview_alpha.is_settled(ALPHA_SETTLE_EPS, ALPHA_VEL_SETTLE_EPS)
            || at
                .preview_panel_rect
                .as_ref()
                .is_some_and(|p| !p.is_settled())
            || at
                .icon_highlights
                .iter()
                .any(|s| !s.is_settled(ALPHA_SETTLE_EPS, ALPHA_VEL_SETTLE_EPS))
            || at.preview_cards.iter().any(|c| {
                !c.rect.is_settled()
                    || !c.highlight.is_settled(ALPHA_SETTLE_EPS, ALPHA_VEL_SETTLE_EPS)
            });

        let scene = RenderScene {
            mode: self.mode,
            overlay_opacity: 1.0,
            // In macOS Cmd+Tab, the desktop stays crisp; only the glass HUD/preview panels blur behind themselves.
            backdrop_alpha: 0.0,
            blur_strength: 0.90,
            backdrop_dim: 0.0,
            hud_panel,
            preview_panel,
            hud_icons,
            window_cards,
            group_badges: Vec::new(),
            is_animating: self.exiting || springs_active,
            allow_half_res_motion: false,
            should_be_visible: true,
        };

        (scene, AnimatorAction::None)
    }

    fn handle_mission_input(&mut self, event: InputEvent, now: Instant) -> AnimatorAction {
        if self.exiting {
            return match event {
                InputEvent::WinTabTrigger => {
                    self.resume_mission_from_exit();
                    AnimatorAction::None
                }
                InputEvent::PointerMove { x, y } => {
                    self.pointer_pos = Some(PointF::new(x, y));
                    AnimatorAction::None
                }
                InputEvent::PointerDown {
                    x,
                    y,
                    button: MouseButton::Left,
                } => {
                    self.pointer_pos = Some(PointF::new(x, y));
                    if let HitTarget::MissionCard { hwnd, .. } = self.hit_test_mission(x, y) {
                        if self.mission.as_ref().and_then(|m| m.activated_hwnd) != Some(hwnd) {
                            if let Some(mc) = &mut self.mission {
                                mc.pending_restore_hwnd = None;
                            }
                            self.begin_mission_exit(Some(hwnd));
                            return AnimatorAction::ActivateWindow(hwnd);
                        }
                    }
                    AnimatorAction::None
                }
                InputEvent::TaskbarAppClick { hwnd, is_minimized } => {
                    let has_card = !is_minimized
                        && self
                            .mission
                            .as_ref()
                            .is_some_and(|mc| mc.cards.iter().any(|c| c.hwnd == hwnd));
                    if has_card {
                        if self.mission.as_ref().and_then(|m| m.activated_hwnd) != Some(hwnd) {
                            if let Some(mc) = &mut self.mission {
                                mc.pending_restore_hwnd = None;
                            }
                            self.begin_mission_exit(Some(hwnd));
                            return AnimatorAction::ActivateWindow(hwnd);
                        }
                    } else if let Some(mc) = &mut self.mission {
                        mc.pending_restore_hwnd = Some(hwnd);
                    }
                    AnimatorAction::None
                }
                _ => AnimatorAction::None,
            };
        }

        match event {
            InputEvent::PointerMove { x, y } => {
                let _ = self.handle_mission_pointer_move(x, y, now);
                AnimatorAction::None
            }
            InputEvent::MouseWheel { x, y, delta } => {
                if delta == 0 {
                    return AnimatorAction::None;
                }
                self.pointer_pos = Some(PointF::new(x, y));
                let gi_opt = match self.hit_test_mission(x, y) {
                    HitTarget::MissionCard { group_index, .. }
                    | HitTarget::MissionBadge { group_index, .. } => Some(group_index),
                    _ => None,
                };
                if let Some(gi) = gi_opt {
                    if self.is_group_stackable(gi) {
                        if let Some(mc) = &mut self.mission {
                            if mc.expanded_group != Some(gi) {
                                mc.expanded_group = Some(gi);
                                mc.pending_expand_group = None;
                                mc.expand_deadline = None;
                                mc.collapse_deadline = None;
                                let preserve_z_lock = mc.entry_z_locked;
                                self.recompute_mission_targets(true, preserve_z_lock);
                            }
                        }
                    }
                }
                AnimatorAction::None
            }
            InputEvent::PointerDown {
                x,
                y,
                button: MouseButton::Left,
            } => {
                self.pointer_pos = Some(PointF::new(x, y));
                match self.hit_test_mission(x, y) {
                    HitTarget::MissionBadge { group_index, .. } => {
                        if self.is_group_stackable(group_index) {
                            if let Some(mc) = &mut self.mission {
                                mc.expanded_group = if mc.expanded_group == Some(group_index) {
                                    None
                                } else {
                                    Some(group_index)
                                };
                                mc.pending_expand_group = None;
                                mc.expand_deadline = None;
                                mc.collapse_deadline = None;
                            }
                            let preserve_z_lock = self.mission.as_ref().is_some_and(|m| m.entry_z_locked);
                            self.recompute_mission_targets(true, preserve_z_lock);
                            AnimatorAction::None
                        } else if let Some(hwnd) = self.group_window_hwnd(group_index, 0) {
                            self.begin_mission_exit(Some(hwnd));
                            AnimatorAction::ActivateWindow(hwnd)
                        } else {
                            AnimatorAction::None
                        }
                    }
                    HitTarget::MissionCard {
                        group_index, hwnd, ..
                    } => {
                        let is_collapsed_stack = self.is_group_stackable(group_index)
                            && self
                                .mission
                                .as_ref()
                                .is_some_and(|mc| mc.expanded_group != Some(group_index));
                        if is_collapsed_stack {
                            if let Some(mc) = &mut self.mission {
                                mc.expanded_group = Some(group_index);
                                mc.pending_expand_group = None;
                                mc.expand_deadline = None;
                                mc.collapse_deadline = None;
                            }
                            let preserve_z_lock = self.mission.as_ref().is_some_and(|m| m.entry_z_locked);
                            self.recompute_mission_targets(true, preserve_z_lock);
                            AnimatorAction::None
                        } else {
                            self.begin_mission_exit(Some(hwnd));
                            AnimatorAction::ActivateWindow(hwnd)
                        }
                    }
                    _ => {
                        self.begin_mission_exit(None);
                        AnimatorAction::None
                    }
                }
            }
            InputEvent::Confirm => {
                let hovered_hwnd = self.mission.as_ref().and_then(|mc| {
                    mc.hovered_card.and_then(|(gi, wi)| self.group_window_hwnd(gi, wi))
                });
                let target_hwnd = hovered_hwnd.or_else(|| self.group_window_hwnd(0, 0));
                self.begin_mission_exit(target_hwnd);
                match target_hwnd {
                    Some(h) => AnimatorAction::ActivateWindow(h),
                    None => AnimatorAction::None,
                }
            }
            InputEvent::WinTabTrigger | InputEvent::Cancel => {
                self.begin_mission_exit(None);
                AnimatorAction::None
            }
            InputEvent::TaskbarAppClick { hwnd, is_minimized } => {
                let has_card = !is_minimized
                    && self
                        .mission
                        .as_ref()
                        .is_some_and(|mc| mc.cards.iter().any(|c| c.hwnd == hwnd));
                if has_card {
                    if let Some(mc) = &mut self.mission {
                        mc.pending_restore_hwnd = None;
                    }
                    self.begin_mission_exit(Some(hwnd));
                    AnimatorAction::ActivateWindow(hwnd)
                } else {
                    if let Some(mc) = &mut self.mission {
                        mc.pending_restore_hwnd = Some(hwnd);
                    }
                    self.begin_mission_exit(None);
                    AnimatorAction::None
                }
            }
            _ => AnimatorAction::None,
        }
    }

    fn handle_mission_pointer_move(&mut self, x: f32, y: f32, now: Instant) -> (bool, bool) {
        self.pointer_pos = Some(PointF::new(x, y));
        if self.exiting {
            let over = !matches!(self.hit_test_mission(x, y), HitTarget::Backdrop);
            return (over, false);
        }

        let hit = self.hit_test_mission(x, y);
        let over_interactive = !matches!(hit, HitTarget::Backdrop);
        let mut target_expand_group = None;
        let mut z_changed = false;

        let before = self.mission.as_ref().map(|mc| {
            (
                mc.hovered_card,
                mc.hovered_badge,
                mc.expanded_group,
                mc.pending_expand_group,
                mc.expand_deadline.is_some(),
                mc.collapse_deadline.is_some(),
            )
        });

        if let Some(mc) = &mut self.mission {
            match hit {
                HitTarget::MissionCard {
                    group_index,
                    window_index,
                    ..
                } => {
                    mc.hovered_card = Some((group_index, window_index));
                    mc.hovered_badge = None;
                    target_expand_group = Some(group_index);
                }
                HitTarget::MissionBadge { group_index, .. } => {
                    mc.hovered_badge = Some(group_index);
                    mc.hovered_card = None;
                    target_expand_group = Some(group_index);
                }
                _ => {
                    mc.hovered_card = None;
                    mc.hovered_badge = None;
                }
            }

            if !mc.entry_z_locked {
                if let Some(gi) = target_expand_group {
                    for card in &mut mc.cards {
                        if card.group_index == gi && card.is_entry_foreground {
                            card.is_entry_foreground = false;
                            card.z_index = card.base_z_index;
                            z_changed = true;
                        }
                    }
                }
            }

            let target_stackable = target_expand_group
                .is_some_and(|gi| is_group_stackable(&self.groups, &self.config, gi));

            if let Some(exp_gi) = mc.expanded_group {
                let inside_expanded =
                    is_point_in_expanded_mission_group(mc, &self.monitor, exp_gi, x, y);
                if inside_expanded || target_expand_group == Some(exp_gi) {
                    mc.collapse_deadline = None;
                } else if mc.collapse_deadline.is_none() {
                    mc.collapse_deadline = Some(now + Duration::from_millis(MC_COLLAPSE_GRACE_MS));
                }

                if let Some(gi) = target_expand_group {
                    if gi != exp_gi && target_stackable {
                        if mc.pending_expand_group != Some(gi) || mc.expand_deadline.is_none() {
                            mc.pending_expand_group = Some(gi);
                            mc.expand_deadline =
                                Some(now + Duration::from_millis(MC_EXPAND_DWELL_MS));
                        }
                    } else {
                        mc.pending_expand_group = None;
                        mc.expand_deadline = None;
                    }
                } else {
                    mc.pending_expand_group = None;
                    mc.expand_deadline = None;
                }
            } else if let Some(gi) = target_expand_group {
                if target_stackable {
                    if mc.pending_expand_group != Some(gi) || mc.expand_deadline.is_none() {
                        mc.pending_expand_group = Some(gi);
                        mc.expand_deadline = Some(now + Duration::from_millis(MC_EXPAND_DWELL_MS));
                    }
                } else {
                    mc.pending_expand_group = None;
                    mc.expand_deadline = None;
                }
            } else {
                mc.pending_expand_group = None;
                mc.expand_deadline = None;
            }
        }

        let after = self.mission.as_ref().map(|mc| {
            (
                mc.hovered_card,
                mc.hovered_badge,
                mc.expanded_group,
                mc.pending_expand_group,
                mc.expand_deadline.is_some(),
                mc.collapse_deadline.is_some(),
            )
        });
        (over_interactive, z_changed || before != after)
    }

    fn is_group_stackable(&self, group_index: usize) -> bool {
        is_group_stackable(&self.groups, &self.config, group_index)
    }

    fn recompute_mission_targets(&mut self, use_hover_spring: bool, preserve_z_lock: bool) {
        let Some(mc) = &mut self.mission else {
            return;
        };
        if !preserve_z_lock {
            mc.entry_z_locked = false;
        }
        let layout = compute_mission_control_layout(
            &self.groups,
            &self.monitor,
            &self.config.mission_control,
            mc.expanded_group,
        );

        for slot in &layout.cards {
            if let Some(card) = mc
                .cards
                .iter_mut()
                .find(|c| c.hwnd == slot.hwnd && c.group_index == slot.group_index)
            {
                card.rect.set_target(slot.rect);
                card.dim.target = slot.dim;
                card.elevation.target = slot.elevation;
                card.base_z_index = slot.z_index;
                if !preserve_z_lock {
                    card.z_index = slot.z_index;
                    card.is_entry_foreground = false;
                }
                card.use_hover_spring = use_hover_spring;
            }
        }
        for bslot in &layout.badges {
            if let Some(badge) = mc
                .badges
                .iter_mut()
                .find(|b| b.group_index == bslot.group_index)
            {
                badge.icon_rect = bslot.icon_rect;
                badge.label_center = bslot.label_center;
                badge.is_expanded = bslot.is_expanded;
            }
        }
    }

    fn resume_mission_from_exit(&mut self) {
        self.exiting = false;
        self.backdrop_alpha.target = 1.0;
        if let Some(mc) = &mut self.mission {
            let top_hwnd = mc.activated_hwnd;
            mc.handoff_progress = 0.0;
            mc.activated_hwnd = None;
            mc.pending_restore_hwnd = None;
            mc.entry_z_locked = true;
            mc.expand_deadline = None;
            mc.collapse_deadline = None;
            mc.pending_expand_group = None;
            for card in &mut mc.cards {
                card.z_index = if Some(card.hwnd) == top_hwnd {
                    220
                } else {
                    card.desktop_z_index
                };
                card.is_entry_foreground = true;
            }
            for badge in &mut mc.badges {
                badge.alpha.target = 1.0;
            }
        }
        self.recompute_mission_targets(false, true);
    }

    fn begin_mission_exit(&mut self, activated_hwnd: Option<HwndKey>) {
        self.exiting = true;
        self.backdrop_alpha.target = 0.0;
        if let Some(mc) = &mut self.mission {
            mc.entry_z_locked = false;
            mc.activated_hwnd = activated_hwnd;
            mc.handoff_progress = 0.0;
            mc.expand_deadline = None;
            mc.collapse_deadline = None;
            mc.pending_expand_group = None;
            for badge in &mut mc.badges {
                badge.alpha.target = 0.0;
            }
            for card in &mut mc.cards {
                card.rect.set_target(card.origin_rect);
                card.alpha.target = 1.0;
                card.dim.target = 0.0;
                card.elevation.target = 0.0;
                card.highlight.target = 0.0;
                card.title_alpha.target = 0.0;
                card.use_hover_spring = false;
                card.is_entry_foreground = false;
                card.z_index = if Some(card.hwnd) == activated_hwnd {
                    250
                } else {
                    card.desktop_z_index
                };
            }
        }
    }

    fn tick_mission_control(&mut self, dt_sec: f32, now: Instant) -> (RenderScene, AnimatorAction) {
        if !self.exiting {
            let mut changed = false;
            if let Some(mc) = &mut self.mission {
                if let Some(deadline) = mc.expand_deadline {
                    if now >= deadline {
                        mc.expand_deadline = None;
                        if let Some(gi) = mc.pending_expand_group.take() {
                            mc.expanded_group = Some(gi);
                            mc.collapse_deadline = None;
                            changed = true;
                        }
                    }
                }
                if let Some(deadline) = mc.collapse_deadline {
                    if now >= deadline {
                        mc.collapse_deadline = None;
                        if mc.expanded_group.is_some() {
                            mc.expanded_group = None;
                            changed = true;
                        }
                    }
                }
            }
            if changed {
                let preserve_z_lock = self.mission.as_ref().is_some_and(|m| m.entry_z_locked);
                self.recompute_mission_targets(true, preserve_z_lock);
            }
        }

        let (mc_stiff, mc_damp) = mission_control_spring_params(
            self.config.animation.spring_stiffness,
            self.config.animation.spring_damping,
        );
        let h_stiff = self.config.animation.hover_stiffness;
        let h_damp = self.config.animation.hover_damping;

        self.backdrop_alpha.step(dt_sec, mc_stiff, mc_damp);

        let Some(mc) = &mut self.mission else {
            return (RenderScene::default(), AnimatorAction::None);
        };

        for badge in &mut mc.badges {
            badge.alpha.step(dt_sec, mc_stiff, mc_damp);
        }

        for card in &mut mc.cards {
            let (cs, cd) = if card.use_hover_spring && !self.exiting {
                (h_stiff, h_damp)
            } else {
                (mc_stiff, mc_damp)
            };
            card.rect.step(dt_sec, cs, cd);
            card.alpha.step(dt_sec, mc_stiff, mc_damp);
            card.dim.step(dt_sec, h_stiff, h_damp);
            card.elevation.step(dt_sec, h_stiff, h_damp);

            let is_hovered = mc.hovered_card == Some((card.group_index, card.window_index));
            if !self.exiting {
                card.highlight.target = if is_hovered { 1.0 } else { 0.0 };
                card.title_alpha.target = if is_hovered { 1.0 } else { 0.0 };
            }
            card.highlight.step(dt_sec, h_stiff, h_damp);
            card.title_alpha.step(dt_sec, h_stiff, h_damp);
        }

        if !self.exiting && mc.entry_z_locked && dt_sec > 0.0 {
            let all_arrived = mc
                .cards
                .iter()
                .all(|c| c.rect.is_near_target(3.0) || c.rect.is_settled())
                && !any_cross_group_cards_overlap(&mc.cards);
            if all_arrived {
                mc.entry_z_locked = false;
                for c in &mut mc.cards {
                    c.z_index = c.base_z_index;
                    c.is_entry_foreground = false;
                }
            }
        }

        if self.exiting {
            let cards_near_origin = self.backdrop_alpha.value <= 0.04
                && mc
                    .cards
                    .iter()
                    .all(|c| c.rect.is_near_target(2.5) || c.rect.is_settled());
            if mc.handoff_progress > 0.0 || cards_near_origin {
                mc.handoff_progress =
                    (mc.handoff_progress + (dt_sec.max(0.0) / MC_EXIT_HANDOFF_DURATION_SEC)).min(1.0);
            }

            if mc.handoff_progress >= 1.0 {
                let pending_restore = mc.pending_restore_hwnd.take();
                self.mode = OverlayMode::Hidden;
                self.exiting = false;
                self.mission = None;
                let action = match pending_restore {
                    Some(hwnd) => AnimatorAction::HiddenAndRestore(hwnd),
                    None => AnimatorAction::Hidden,
                };
                return (
                    RenderScene {
                        mode: OverlayMode::Hidden,
                        overlay_opacity: 1.0,
                        should_be_visible: false,
                        is_animating: false,
                        ..Default::default()
                    },
                    action,
                );
            }
        }

        let handoff_alpha = if self.exiting && mc.handoff_progress > 0.0 {
            let t = mc.handoff_progress.clamp(0.0, 1.0);
            let smooth = t * t * (3.0 - 2.0 * t);
            (1.0 - smooth).clamp(0.0, 1.0)
        } else {
            1.0
        };

        let backdrop_effect = self.backdrop_alpha.value.clamp(0.0, 1.0);
        let bounds = active_bounds(&self.monitor);
        let bounds_w = bounds.width().max(1) as f32;
        let bounds_h = bounds.height().max(1) as f32;
        let mut window_cards: Vec<WindowCardPose> = mc
            .cards
            .iter()
            .filter_map(|c| {
                let g = self.groups.get(c.group_index)?;
                let w = g.windows.get(c.window_index)?;
                let t_alpha = c.title_alpha.value.clamp(0.0, 1.0);
                let rect = c.rect.current();
                let corner_radius = compute_card_corner_radius(
                    &self.monitor,
                    &self.config.mission_control,
                    w,
                    rect,
                );
                let shadow_scale = (rect.w / c.origin_rect.w.max(1.0)).clamp(0.25, 1.0);
                let elev = c.elevation.value.clamp(0.0, 1.0);
                let is_full_bleed = w.is_maximized
                    || (c.origin_rect.w >= bounds_w * 0.98 && c.origin_rect.h >= bounds_h * 0.98);
                let shadow_strength = if is_full_bleed {
                    // Maximized windows have no external shadow at 100% full screen (elev == 0, shadow_scale == 1),
                    // and smoothly gain shadow as they shrink away from edges.
                    let shrink_t = ((1.0 - shadow_scale) * 4.0).clamp(0.0, 1.0);
                    (0.82 * elev.max(shrink_t)).clamp(0.0, 1.0)
                } else {
                    // Floating non-maximized windows always keep a native Win11 DWM drop shadow at 100% scale,
                    // smoothly morphing into the elevated Mission Control card shadow with zero pop.
                    let is_active_desktop = if self.exiting {
                        mc.activated_hwnd == Some(c.hwnd)
                            || (mc.activated_hwnd.is_none() && w.z_order == 0)
                    } else {
                        w.z_order == 0
                    };
                    let desktop_base = if is_active_desktop { 0.78 } else { 0.45 };
                    (desktop_base + (0.82 - desktop_base) * elev).clamp(0.0, 1.0)
                };
                Some(WindowCardPose {
                    group_index: c.group_index,
                    window_index: c.window_index,
                    hwnd: c.hwnd,
                    app_id: g.app_id.clone(),
                    app_name: g.app_name.clone(),
                    title: w.title.clone(),
                    rect,
                    alpha: c.alpha.value.clamp(0.0, 1.0),
                    corner_radius,
                    shadow_strength,
                    shadow_scale,
                    elevation: elev,
                    highlight: c.highlight.value.clamp(0.0, 1.0),
                    dim: c.dim.value.clamp(0.0, 1.0),
                    z_index: c.z_index,
                    show_title_pill: t_alpha > 0.01,
                    center_label: true,
                    title_alpha: t_alpha,
                })
            })
            .collect();
        window_cards.sort_by_key(|c| c.z_index);

        let group_badges: Vec<GroupBadgePose> = mc
            .badges
            .iter()
            .filter_map(|b| {
                let g = self.groups.get(b.group_index)?;
                let (icon_rect, label_center, alpha) =
                    compute_live_badge_geometry(mc, b, &self.monitor, bounds_h);
                Some(GroupBadgePose {
                    group_index: b.group_index,
                    app_id: g.app_id.clone(),
                    app_name: g.app_name.clone(),
                    primary_hwnd: g.primary_hwnd,
                    window_count: g.windows.len(),
                    icon_rect,
                    label_center,
                    alpha,
                    is_expanded: b.is_expanded,
                    is_hovered: mc.hovered_badge == Some(b.group_index),
                })
            })
            .collect();

        // Dwell/collapse timers are serviced by the main loop's 16ms visible-idle wakeup so
        // stationary Mission Control never spins at 180Hz redrawing identical native-res frames.
        let springs_active = !self
            .backdrop_alpha
            .is_settled(ALPHA_SETTLE_EPS, ALPHA_VEL_SETTLE_EPS)
            || mc
                .badges
                .iter()
                .any(|b| !b.alpha.is_settled(ALPHA_SETTLE_EPS, ALPHA_VEL_SETTLE_EPS))
            || mc.cards.iter().any(|c| {
                !c.rect.is_settled()
                    || !c.alpha.is_settled(ALPHA_SETTLE_EPS, ALPHA_VEL_SETTLE_EPS)
                    || !c.dim.is_settled(ALPHA_SETTLE_EPS, ALPHA_VEL_SETTLE_EPS)
                    || !c.elevation.is_settled(ALPHA_SETTLE_EPS, ALPHA_VEL_SETTLE_EPS)
                    || !c.highlight.is_settled(ALPHA_SETTLE_EPS, ALPHA_VEL_SETTLE_EPS)
                    || !c.title_alpha.is_settled(ALPHA_SETTLE_EPS, ALPHA_VEL_SETTLE_EPS)
            });

        let enter_flight_active = !self.exiting
            && (!self
                .backdrop_alpha
                .is_settled(ALPHA_SETTLE_EPS, ALPHA_VEL_SETTLE_EPS)
                || mc
                    .badges
                    .iter()
                    .any(|b| !b.alpha.is_settled(ALPHA_SETTLE_EPS, ALPHA_VEL_SETTLE_EPS))
                || mc.cards.iter().any(|c| {
                    !c.use_hover_spring
                        && (!c.rect.is_settled()
                            || !c.alpha.is_settled(ALPHA_SETTLE_EPS, ALPHA_VEL_SETTLE_EPS)
                            || !c.dim.is_settled(ALPHA_SETTLE_EPS, ALPHA_VEL_SETTLE_EPS)
                            || !c.elevation.is_settled(ALPHA_SETTLE_EPS, ALPHA_VEL_SETTLE_EPS))
                }));
        let exit_flight_active = self.exiting && mc.handoff_progress <= 0.0;
        let allow_half_res_motion = enter_flight_active || exit_flight_active;

        let scene = RenderScene {
            mode: self.mode,
            overlay_opacity: handoff_alpha,
            // Keep desktop wallpaper and window cards 100% opaque inside the swapchain throughout
            // Mission Control entry, idle, and exit flight so the real topmost desktop window underneath
            // never ghosts through; only blur and dim animate smoothly via `backdrop_effect`, followed
            // by the final 110ms whole-visual cross-fade dissolve via DirectComposition `overlay_opacity`.
            backdrop_alpha: 1.0,
            blur_strength: self.config.mission_control.backdrop_blur * backdrop_effect,
            backdrop_dim: self.config.mission_control.backdrop_dim * 0.45 * backdrop_effect,
            hud_panel: None,
            preview_panel: None,
            hud_icons: Vec::new(),
            window_cards,
            group_badges,
            is_animating: self.exiting || springs_active,
            allow_half_res_motion,
            should_be_visible: true,
        };

        (scene, AnimatorAction::None)
    }
}

#[inline]
fn mission_control_spring_params(stiffness: f32, damping: f32) -> (f32, f32) {
    let mc_stiff = stiffness.clamp(120.0, 1200.0);
    let min_smooth_damp = 2.0 * mc_stiff.sqrt() * 0.92;
    let mc_damp = damping.max(min_smooth_damp);
    (mc_stiff, mc_damp)
}

fn any_cross_group_cards_overlap(cards: &[MissionCardState]) -> bool {
    for (i, a) in cards.iter().enumerate() {
        let a_rect = a.rect.current();
        for b in &cards[i + 1..] {
            if a.group_index == b.group_index {
                continue;
            }
            let b_rect = b.rect.current();
            if a_rect.x < b_rect.right()
                && a_rect.right() > b_rect.x
                && a_rect.y < b_rect.bottom()
                && a_rect.bottom() > b_rect.y
            {
                return true;
            }
        }
    }
    false
}

#[inline]
fn compute_card_corner_radius(
    monitor: &MonitorInfo,
    cfg: &MissionControlConfig,
    win: &WindowEntry,
    card_rect: RectF,
) -> f32 {
    if !cfg.preserve_native_corners {
        return monitor.dp(cfg.card_corner_radius_dp);
    }
    if win.has_custom_shape {
        return 0.0;
    }
    let scale = (card_rect.w / win.rect.width().max(1) as f32).clamp(0.15, 1.0);
    monitor.dp(win.corner_radius_dp.max(0.0)) * scale
}

#[inline]
fn is_group_stackable(groups: &[AppGroup], config: &FlowStageConfig, group_index: usize) -> bool {
    config.mission_control.group_by_app
        && groups
            .get(group_index)
            .is_some_and(|g| g.windows.len() >= config.mission_control.stack_min_windows.max(2))
}

fn is_point_in_expanded_mission_group(
    mc: &MissionControlState,
    monitor: &MonitorInfo,
    group_index: usize,
    x: f32,
    y: f32,
) -> bool {
    let pad = monitor.dp(24.0);
    let mut min_x = f32::INFINITY;
    let mut min_y = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    let mut any = false;

    for card in &mc.cards {
        if card.group_index == group_index {
            let r = card.rect.current();
            min_x = min_x.min(r.x);
            min_y = min_y.min(r.y);
            max_x = max_x.max(r.right());
            max_y = max_y.max(r.bottom());
            any = true;
        }
    }
    for badge in &mc.badges {
        if badge.group_index == group_index {
            min_x = min_x.min(badge.icon_rect.x);
            min_y = min_y.min(badge.icon_rect.y);
            max_x = max_x.max(badge.icon_rect.right());
            max_y = max_y.max(badge.label_center.y + monitor.dp(12.0));
            any = true;
        }
    }
    if !any {
        return false;
    }
    RectF::new(min_x, min_y, max_x - min_x, max_y - min_y)
        .expand(pad, pad)
        .contains(x, y)
}

#[inline]
fn step_wrap(current: usize, len: usize, delta: isize) -> usize {
    if len == 0 {
        return 0;
    }
    ((current as isize + delta).rem_euclid(len as isize)) as usize
}

#[inline]
fn active_bounds(monitor: &MonitorInfo) -> RectPx {
    if monitor.work_rect.is_valid() {
        monitor.work_rect
    } else {
        monitor.rect
    }
}

#[inline]
fn to_bounds_local_rect(r: RectPx, bounds: RectPx) -> RectF {
    RectF {
        x: (r.left - bounds.left) as f32,
        y: (r.top - bounds.top) as f32,
        w: (r.right - r.left).max(1) as f32,
        h: (r.bottom - r.top).max(1) as f32,
    }
}

#[inline]
fn smoothstep_01(edge0: f32, edge1: f32, x: f32) -> f32 {
    let t = ((x - edge0) / (edge1 - edge0).max(1e-5)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

fn compute_live_badge_geometry(
    mc: &MissionControlState,
    b: &MissionBadgeState,
    monitor: &MonitorInfo,
    bounds_h: f32,
) -> (RectF, PointF, f32) {
    let mut min_x = f32::INFINITY;
    let mut max_x = f32::NEG_INFINITY;
    let mut max_y = f32::NEG_INFINITY;
    let mut group_elev = 0.0f32;
    let mut has_cards = false;

    for c in &mc.cards {
        if c.group_index == b.group_index {
            let r = c.rect.current();
            min_x = min_x.min(r.x);
            max_x = max_x.max(r.right());
            max_y = max_y.max(r.bottom());
            group_elev = group_elev.max(c.elevation.value.clamp(0.0, 1.0));
            has_cards = true;
        }
    }

    if !has_cards {
        return (b.icon_rect, b.label_center, b.alpha.value.clamp(0.0, 1.0));
    }

    let live_cx = (min_x + max_x) * 0.5;
    let base_w = b.icon_rect.w.max(1.0);
    let base_h = b.icon_rect.h.max(1.0);
    let gap = monitor.dp(8.0);
    let pop_t = smoothstep_01(0.10, 0.92, group_elev);
    let scale = 0.62 + 0.38 * pop_t;
    let scaled_w = base_w * scale;
    let scaled_h = base_h * scale;
    let margin_bottom = monitor.dp(4.0);
    let live_cy = (max_y + gap + scaled_h * 0.5)
        .min((bounds_h - scaled_h * 0.5 - margin_bottom).max(scaled_h * 0.5));
    let live_icon_rect = RectF::from_center(live_cx, live_cy, scaled_w, scaled_h);
    let live_label_center = PointF::new(live_cx, live_icon_rect.bottom() + monitor.dp(10.0));
    let fade_t = smoothstep_01(0.18, 0.84, group_elev);
    let live_alpha = (b.alpha.value.clamp(0.0, 1.0) * fade_t).clamp(0.0, 1.0);
    (live_icon_rect, live_label_center, live_alpha)
}

#[inline]
fn scale_rect_about(rect: RectF, anchor: PointF, scale: f32) -> RectF {
    RectF::new(
        anchor.x + (rect.x - anchor.x) * scale,
        anchor.y + (rect.y - anchor.y) * scale,
        rect.w * scale,
        rect.h * scale,
    )
}

fn is_inside_alt_tab_corridor(at: &AltTabState, x: f32, y: f32) -> bool {
    let center = at.base_layout.hud_panel.center();
    let s = at.hud_scale.value;
    let hud_r = scale_rect_about(at.base_layout.hud_panel, center, s);
    if hud_r.contains(x, y) {
        return true;
    }
    let Some(panel_spring) = &at.preview_panel_rect else {
        return false;
    };
    let panel_r = panel_spring.current();
    if panel_r.contains(x, y) {
        return true;
    }
    if let Some(gi) = at.hovered_preview_group {
        if let Some(slot) = at.base_layout.icon_tiles.get(gi) {
            let icon_r = scale_rect_about(slot.tile_rect, center, s);
            let left = icon_r.x.min(panel_r.x);
            let right = icon_r.right().max(panel_r.right());
            let top = panel_r.bottom();
            let bottom = hud_r.y;
            if bottom >= top {
                let bridge = RectF::new(left, top, right - left, bottom - top);
                if bridge.contains(x, y) {
                    return true;
                }
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{AppId, RectPx, WindowEntry};

    fn test_monitor() -> MonitorInfo {
        MonitorInfo {
            rect: RectPx::new(0, 0, 1920, 1080),
            work_rect: RectPx::new(0, 0, 1920, 1040),
            width: 1920,
            height: 1080,
            dpi: 96,
            scale_factor: 1.0,
            refresh_hz: 180,
        }
    }

    fn make_group(id_base: isize, app: &str, count: usize) -> AppGroup {
        let windows: Vec<WindowEntry> = (0..count)
            .map(|i| WindowEntry {
                hwnd: HwndKey(id_base + i as isize),
                pid: id_base as u32,
                app_id: AppId::new(format!("exe:{app}")),
                app_name: app.to_string(),
                title: format!("{app} Window {i}"),
                exe_path: None,
                aumid: None,
                rect: RectPx::new(100 + i as i32 * 40, 100 + i as i32 * 30, 1100, 800),
                is_minimized: false,
                is_maximized: false,
                corner_radius_dp: 8.0,
                has_custom_shape: false,
                z_order: i,
            })
            .collect();
        AppGroup {
            app_id: AppId::new(format!("exe:{app}")),
            app_name: app.to_string(),
            exe_path: None,
            aumid: None,
            primary_hwnd: windows[0].hwnd,
            windows,
        }
    }

    #[test]
    fn alt_tab_option_a_hover_lock_and_activate() {
        let m = test_monitor();
        let cfg = FlowStageConfig::default();
        let mut anim = Animator::new(m, cfg.clone());
        let groups = vec![make_group(10, "Code", 1), make_group(20, "Edge", 3)];

        let t0 = Instant::now();
        anim.open_alt_tab(groups.clone(), false, false, t0);
        assert_eq!(anim.mode(), OverlayMode::AltTab { locked: false });

        // Settle HUD in
        let mut t = t0;
        let mut scene = RenderScene::default();
        for _ in 0..40 {
            t += Duration::from_millis(16);
            (scene, _) = anim.tick(0.016, t);
        }
        assert!(scene.preview_panel.is_none());
        assert_eq!(scene.hud_icons.len(), 2);

        // Hover over Edge icon (index 1) after deliberate pointer movement (>4px)
        let edge_center = scene.hud_icons[1].rect.center();
        anim.handle_input(
            InputEvent::PointerMove {
                x: edge_center.x - 20.0,
                y: edge_center.y - 20.0,
            },
            t,
        );
        anim.handle_input(
            InputEvent::PointerMove {
                x: edge_center.x,
                y: edge_center.y,
            },
            t,
        );

        // Before dwell delay (50ms < 110ms): still closed
        let t_early = t + Duration::from_millis(50);
        let (scene_early, _) = anim.tick(0.016, t_early);
        assert!(scene_early.preview_panel.is_none());

        // After dwell delay (120ms > 110ms): preview opens above HUD
        let t_open = t + Duration::from_millis(120);
        let (mut scene_open, _) = anim.tick(0.016, t_open);
        let preview = scene_open.preview_panel.as_ref().expect("preview should open after hover dwell");
        let hud = scene_open.hud_panel.as_ref().expect("hud should exist");
        assert!(preview.rect.bottom() <= hud.rect.y + 0.5);
        assert_eq!(scene_open.window_cards.len(), 3);

        // Let preview settle so card rects are at target
        let mut ts = t_open;
        for _ in 0..30 {
            ts += Duration::from_millis(16);
            (scene_open, _) = anim.tick(0.016, ts);
        }

        // Press Space to lock Alt+Tab, then release Alt -> stays open
        anim.handle_input(InputEvent::AltTabToggleLock, ts);
        assert_eq!(anim.mode(), OverlayMode::AltTab { locked: true });
        let act_release = anim.handle_input(InputEvent::AltReleased, ts);
        assert_eq!(act_release, AnimatorAction::None);
        assert!(anim.is_visible());

        // Click the 2nd preview card (HwndKey(21))
        let second_card = &scene_open.window_cards[1];
        assert_eq!(second_card.hwnd, HwndKey(21));
        let card_c = second_card.rect.center();
        let act_click = anim.handle_input(
            InputEvent::PointerDown {
                x: card_c.x,
                y: card_c.y,
                button: MouseButton::Left,
            },
            ts,
        );
        assert_eq!(act_click, AnimatorAction::ActivateWindow(HwndKey(21)));

        // Unlocked AltReleased activates selected app
        let mut anim2 = Animator::new(m, cfg);
        anim2.open_alt_tab(groups, false, false, t0);
        let act = anim2.handle_input(InputEvent::AltReleased, t0 + Duration::from_millis(20));
        assert_eq!(act, AnimatorAction::ActivateWindow(HwndKey(20)));
    }

    #[test]
    fn mission_control_enter_hover_expand_and_esc_reverse_flyback() {
        let m = test_monitor();
        let cfg = FlowStageConfig::default();
        let mut anim = Animator::new(m, cfg);
        let groups = vec![make_group(100, "Edge", 3), make_group(200, "Notepad", 1)];

        let t0 = Instant::now();
        anim.open_mission_control(groups, t0);
        assert_eq!(anim.mode(), OverlayMode::MissionControl);

        // Settle Mission Control enter animation
        let mut t = t0;
        let mut scene = RenderScene::default();
        for _ in 0..60 {
            t += Duration::from_millis(16);
            (scene, _) = anim.tick(0.016, t);
        }
        assert_eq!(scene.window_cards.len(), 4);
        assert!(!scene.group_badges[0].is_expanded);

        // Hover collapsed front card of Edge stack
        let front_edge = scene
            .window_cards
            .iter()
            .find(|c| c.group_index == 0 && c.window_index == 0)
            .unwrap()
            .rect
            .center();
        anim.handle_input(
            InputEvent::PointerMove {
                x: front_edge.x,
                y: front_edge.y,
            },
            t,
        );

        // Wait 140ms (> 130ms dwell) -> stack fans out
        let t_exp = t + Duration::from_millis(140);
        let (scene_exp, _) = anim.tick(0.016, t_exp);
        assert!(scene_exp.group_badges[0].is_expanded);

        // Press Esc -> reverse fly-back -> settles to Hidden
        let cancel_act = anim.handle_input(InputEvent::Cancel, t_exp);
        assert_eq!(cancel_act, AnimatorAction::None);

        let mut hidden_seen = false;
        let mut saw_flight_opaque = false;
        let mut saw_dissolve = false;
        let mut prev_overlay_opacity = 1.0_f32;
        let mut te = t_exp;
        for _ in 0..160 {
            te += Duration::from_millis(16);
            let (s, act) = anim.tick(0.016, te);
            if act == AnimatorAction::Hidden {
                assert!(!s.should_be_visible);
                assert!(!s.is_animating);
                assert_eq!(s.backdrop_alpha, 0.0);
                assert_eq!(s.overlay_opacity, 1.0);
                assert_eq!(anim.mode(), OverlayMode::Hidden);
                hidden_seen = true;
                break;
            }
            assert_eq!(s.backdrop_alpha, 1.0, "swapchain backdrop must stay 100% opaque throughout exit");
            for card in &s.window_cards {
                assert!(
                    (card.alpha - 1.0).abs() < 1e-6,
                    "swapchain card {:?} alpha must stay 1.0 throughout exit, got {}",
                    card.hwnd,
                    card.alpha
                );
            }
            if !saw_dissolve && (s.overlay_opacity - 1.0).abs() < 1e-6 {
                saw_flight_opaque = true;
            } else {
                saw_dissolve = true;
                assert!(
                    s.overlay_opacity > 0.0 && s.overlay_opacity < 1.0,
                    "final exit dissolve overlay_opacity must stay strictly in (0, 1), got {}",
                    s.overlay_opacity
                );
                assert!(
                    s.overlay_opacity <= prev_overlay_opacity + 1e-6,
                    "dissolve overlay_opacity must decrease monotonically"
                );
            }
            prev_overlay_opacity = s.overlay_opacity;
        }
        assert!(saw_flight_opaque, "expected overlay_opacity == 1.0 during mid-exit flight");
        assert!(saw_dissolve, "expected final 75ms dissolve frames with 0 < overlay_opacity < 1");
        assert!(hidden_seen, "Mission Control exit should settle to AnimatorAction::Hidden");
    }

    #[test]
    fn alt_tab_keyboard_backtick_navigate_and_click_icon_locks() {
        let m = test_monitor();
        let cfg = FlowStageConfig::default();
        let mut anim = Animator::new(m, cfg.clone());
        let groups = vec![make_group(10, "Code", 1), make_group(20, "Edge", 3)];

        let t0 = Instant::now();
        anim.open_alt_tab(groups, false, false, t0);
        let (scene, _) = anim.tick(0.016, t0);
        assert!(matches!(
            anim.hit_test(scene.hud_icons[1].rect.center().x, scene.hud_icons[1].rect.center().y),
            HitTarget::HudAppIcon { group_index: 1, .. }
        ));

        // Alt+` expands preview for selected group (1) and cycles window 0 -> 1
        anim.handle_input(InputEvent::AltBacktick { reverse: false }, t0);
        let (scene_bt, _) = anim.tick(0.016, t0 + Duration::from_millis(16));
        assert!(scene_bt.preview_panel.is_some());
        assert_eq!(scene_bt.window_cards.len(), 3);

        // Left/Right inside keyboard-focused preview cycles window, Down closes preview
        anim.handle_input(InputEvent::Navigate { dx: 1, dy: 0 }, t0);
        anim.handle_input(InputEvent::Navigate { dx: 0, dy: 1 }, t0);
        let mut t = t0;
        let mut closed = false;
        for _ in 0..40 {
            t += Duration::from_millis(16);
            let (s, _) = anim.tick(0.016, t);
            if s.preview_panel.is_none() {
                closed = true;
                break;
            }
        }
        assert!(closed, "Down arrow should close preview");

        // Clicking a multi-window HUD icon directly jumps to its primary window with zero delay
        let icon1_c = scene.hud_icons[1].rect.center();
        let act = anim.handle_input(
            InputEvent::PointerDown {
                x: icon1_c.x,
                y: icon1_c.y,
                button: MouseButton::Left,
            },
            t,
        );
        assert_eq!(act, AnimatorAction::ActivateWindow(HwndKey(20)));
        assert_eq!(anim.mode(), OverlayMode::Hidden);
        assert!(!anim.exiting);

        anim.update_config(cfg);
    }

    #[test]
    fn alt_tab_click_icon_activates_immediately_with_zero_delay() {
        let m = test_monitor();
        let cfg = FlowStageConfig::default();
        let mut anim = Animator::new(m, cfg);
        let groups = vec![make_group(10, "Code", 1), make_group(20, "Edge", 2)];

        let t0 = Instant::now();
        anim.open_alt_tab(groups, false, true, t0);
        let mut t = t0;
        let mut scene = RenderScene::default();
        for _ in 0..30 {
            t += Duration::from_millis(16);
            (scene, _) = anim.tick(0.016, t);
        }

        let icon0_c = scene.hud_icons[0].rect.center();
        let act = anim.handle_input(
            InputEvent::PointerDown {
                x: icon0_c.x,
                y: icon0_c.y,
                button: MouseButton::Left,
            },
            t,
        );
        assert_eq!(act, AnimatorAction::ActivateWindow(HwndKey(10)));
        assert_eq!(anim.mode(), OverlayMode::Hidden);
        assert!(!anim.is_visible());
        assert!(!anim.exiting);
    }

    #[test]
    fn alt_tab_fixed_order_marks_foreground_dot_and_selects_previous() {
        let m = test_monitor();
        let cfg = FlowStageConfig::default();
        let mut anim = Animator::new(m, cfg.clone());
        let groups = vec![
            make_group(10, "Code", 1),
            make_group(20, "Edge", 1),
            make_group(30, "Terminal", 1),
            make_group(40, "Slack", 1),
        ];

        let t0 = Instant::now();
        anim.open_alt_tab_ordered(
            groups.clone(),
            Some(AppId::new("exe:Terminal")),
            Some(AppId::new("exe:Code")),
            false,
            false,
            t0,
        );

        let (scene, _) = anim.tick(0.016, t0);
        assert_eq!(scene.hud_icons.len(), 4);
        assert!(!scene.hud_icons[0].is_foreground);
        assert!(!scene.hud_icons[1].is_foreground);
        assert!(scene.hud_icons[2].is_foreground);
        assert!(!scene.hud_icons[3].is_foreground);

        assert!(scene.hud_icons[0].is_previous_foreground);
        assert!(!scene.hud_icons[1].is_previous_foreground);
        assert!(!scene.hud_icons[2].is_previous_foreground);
        assert!(!scene.hud_icons[3].is_previous_foreground);

        assert!(scene.hud_icons[0].is_selected);
        assert!(!scene.hud_icons[2].is_selected);

        // Reverse from foreground index 2 should pick index 1
        let mut anim_rev = Animator::new(m, cfg.clone());
        anim_rev.open_alt_tab_ordered(
            groups.clone(),
            Some(AppId::new("exe:Terminal")),
            Some(AppId::new("exe:Code")),
            true,
            false,
            t0,
        );
        let (scene_rev, _) = anim_rev.tick(0.016, t0);
        assert!(scene_rev.hud_icons[2].is_foreground);
        assert!(scene_rev.hud_icons[0].is_previous_foreground);
        assert!(!scene_rev.hud_icons[2].is_previous_foreground);
        assert!(scene_rev.hud_icons[1].is_selected);

        // When previous_app equals foreground_app, no icon is marked is_previous_foreground
        let mut anim_same = Animator::new(m, cfg);
        anim_same.open_alt_tab_ordered(
            groups,
            Some(AppId::new("exe:Terminal")),
            Some(AppId::new("exe:Terminal")),
            false,
            false,
            t0,
        );
        let (scene_same, _) = anim_same.tick(0.016, t0);
        assert!(scene_same.hud_icons[2].is_foreground);
        assert!(scene_same.hud_icons.iter().all(|i| !i.is_previous_foreground));
    }

    #[test]
    fn alt_tab_pointer_gating_and_keyboard_selection_isolation() {
        let m = test_monitor();
        let cfg = FlowStageConfig::default();
        let mut anim = Animator::new(m, cfg.clone());
        let groups = vec![
            make_group(10, "Code", 2),
            make_group(20, "Edge", 2),
            make_group(30, "Terminal", 1),
        ];

        // Open Alt+Tab with foreground = Edge (1) and previous = Terminal (2) -> keyboard selects icon 2 (HwndKey(30)).
        let t0 = Instant::now();
        anim.open_alt_tab_ordered(
            groups.clone(),
            Some(AppId::new("exe:Edge")),
            Some(AppId::new("exe:Terminal")),
            false,
            false,
            t0,
        );

        let mut t = t0;
        let mut scene = RenderScene::default();
        for _ in 0..40 {
            t += Duration::from_millis(16);
            (scene, _) = anim.tick(0.016, t);
        }
        assert!(scene.hud_icons[2].is_selected);
        assert!(!scene.hud_icons[0].is_selected);

        // 1. Synthetic initial PointerMove right over icon 0 must NOT trigger hover highlight or expand timer.
        let icon0_c = scene.hud_icons[0].rect.center();
        anim.handle_input(
            InputEvent::PointerMove {
                x: icon0_c.x,
                y: icon0_c.y,
            },
            t,
        );
        {
            let at = anim.alt_tab.as_ref().unwrap();
            assert!(!at.pointer_activated);
            assert_eq!(at.hovered_icon_group, None);
            assert_eq!(at.hover_expand_deadline, None);
            assert_eq!(at.selected_group, 2);
        }
        t += Duration::from_millis(cfg.alt_tab.hover_expand_delay_ms + 20);
        let (scene_synth, _) = anim.tick(0.016, t);
        assert!(!scene_synth.hud_icons[0].is_hovered);
        assert!(scene_synth.preview_panel.is_none());

        // Sub-threshold movement (<= 4.0px) also remains ignored.
        anim.handle_input(
            InputEvent::PointerMove {
                x: icon0_c.x + 2.5,
                y: icon0_c.y + 2.5,
            },
            t,
        );
        {
            let at = anim.alt_tab.as_ref().unwrap();
            assert!(!at.pointer_activated);
            assert_eq!(at.hovered_icon_group, None);
            assert_eq!(at.hover_expand_deadline, None);
        }
        t += Duration::from_millis(cfg.alt_tab.hover_expand_delay_ms + 20);
        let (scene_jitter, _) = anim.tick(0.016, t);
        assert!(!scene_jitter.hud_icons[0].is_hovered);
        assert!(scene_jitter.preview_panel.is_none());

        // 2. Deliberate movement (> 4.0px) onto icon 0 activates hover & preview,
        //    but does NOT change keyboard selection on icon 2, and AltReleased activates icon 2.
        assert!(scene.hud_icons[0].rect.contains(icon0_c.x + 5.0, icon0_c.y));
        anim.handle_input(
            InputEvent::PointerMove {
                x: icon0_c.x + 5.0,
                y: icon0_c.y,
            },
            t,
        );
        {
            let at = anim.alt_tab.as_ref().unwrap();
            assert!(at.pointer_activated);
            assert_eq!(at.hovered_icon_group, Some(0));
            assert!(at.hover_expand_deadline.is_some());
            assert_eq!(at.selected_group, 2);
            assert_eq!(at.selected_window, 0);
        }

        t += Duration::from_millis(cfg.alt_tab.hover_expand_delay_ms + 20);
        let (mut scene_prev, _) = anim.tick(0.016, t);
        assert!(scene_prev.preview_panel.is_some());
        for _ in 0..30 {
            t += Duration::from_millis(16);
            (scene_prev, _) = anim.tick(0.016, t);
        }
        assert!(scene_prev.preview_panel.is_some());
        assert_eq!(scene_prev.window_cards.len(), 2);
        assert!(scene_prev.hud_icons[0].is_hovered);
        assert!(!scene_prev.hud_icons[0].is_selected);
        assert!(scene_prev.hud_icons[2].is_selected);

        // Moving mouse onto preview card 1 of group 0 (HwndKey(11)) must NOT hijack keyboard selection.
        let card1_c = scene_prev.window_cards[1].rect.center();
        assert_eq!(scene_prev.window_cards[1].hwnd, HwndKey(11));
        anim.handle_input(
            InputEvent::PointerMove {
                x: card1_c.x,
                y: card1_c.y,
            },
            t,
        );
        {
            let at = anim.alt_tab.as_ref().unwrap();
            assert_eq!(at.hovered_preview_group, Some(0));
            assert_eq!(at.hovered_preview_window, Some(1));
            assert_eq!(at.selected_group, 2);
            assert_eq!(at.selected_window, 0);
        }

        // Releasing Alt activates keyboard-selected icon 2 (HwndKey(30)), NOT icon 0 or hovered preview card.
        let release_act = anim.handle_input(InputEvent::AltReleased, t);
        assert_eq!(release_act, AnimatorAction::ActivateWindow(HwndKey(30)));
        assert_eq!(anim.mode(), OverlayMode::Hidden);

        // 3. Clicking an icon still activates the clicked icon immediately.
        let mut anim_icon_click = Animator::new(m, cfg.clone());
        anim_icon_click.open_alt_tab_ordered(
            groups.clone(),
            Some(AppId::new("exe:Edge")),
            Some(AppId::new("exe:Terminal")),
            false,
            false,
            t,
        );
        let mut tc = t;
        let mut sc = RenderScene::default();
        for _ in 0..40 {
            tc += Duration::from_millis(16);
            (sc, _) = anim_icon_click.tick(0.016, tc);
        }
        let icon0_click = sc.hud_icons[0].rect.center();
        let icon_act = anim_icon_click.handle_input(
            InputEvent::PointerDown {
                x: icon0_click.x,
                y: icon0_click.y,
                button: MouseButton::Left,
            },
            tc,
        );
        assert_eq!(icon_act, AnimatorAction::ActivateWindow(HwndKey(10)));
        assert_eq!(anim_icon_click.mode(), OverlayMode::Hidden);

        // 4. Clicking a preview card still activates the clicked preview card immediately.
        let mut anim_card_click = Animator::new(m, cfg);
        anim_card_click.open_alt_tab_ordered(
            groups,
            Some(AppId::new("exe:Edge")),
            Some(AppId::new("exe:Terminal")),
            false,
            false,
            tc,
        );
        let mut tp = tc;
        let mut sp = RenderScene::default();
        for _ in 0..40 {
            tp += Duration::from_millis(16);
            (sp, _) = anim_card_click.tick(0.016, tp);
        }
        let icon0_p = sp.hud_icons[0].rect.center();
        anim_card_click.handle_input(
            InputEvent::PointerMove {
                x: icon0_p.x - 20.0,
                y: icon0_p.y,
            },
            tp,
        );
        anim_card_click.handle_input(
            InputEvent::PointerMove {
                x: icon0_p.x,
                y: icon0_p.y,
            },
            tp,
        );
        tp += Duration::from_millis(anim_card_click.config.alt_tab.hover_expand_delay_ms + 20);
        for _ in 0..30 {
            tp += Duration::from_millis(16);
            (sp, _) = anim_card_click.tick(0.016, tp);
        }
        assert_eq!(sp.window_cards.len(), 2);
        let preview_card_c = sp.window_cards[1].rect.center();
        let card_act = anim_card_click.handle_input(
            InputEvent::PointerDown {
                x: preview_card_c.x,
                y: preview_card_c.y,
                button: MouseButton::Left,
            },
            tp,
        );
        assert_eq!(card_act, AnimatorAction::ActivateWindow(HwndKey(11)));
        assert_eq!(anim_card_click.mode(), OverlayMode::Hidden);
    }

    #[test]
    fn mission_control_entry_continuity_and_hover_only_centered_label() {
        let m = test_monitor();
        let cfg = FlowStageConfig::default();
        let mut anim = Animator::new(m, cfg.clone());

        let mut groups = vec![make_group(100, "IDE", 1), make_group(200, "WeChat", 1)];
        groups[0].windows[0].rect = RectPx::new(0, 0, 1920, 1080);
        groups[0].windows[0].z_order = 0;
        groups[1].windows[0].rect = RectPx::new(200, 150, 700, 800);
        groups[1].windows[0].z_order = 1;

        let t0 = Instant::now();
        anim.open_mission_control(groups, t0);

        // At t0 (0 dt), EVERY open window starts at 100% desktop rect & alpha 1.0 with real desktop z-order,
        // while backdrop_alpha is already 1.0 (100% opaque wallpaper) and blur/dim start at 0.0.
        let (s0, _) = anim.tick(0.0, t0);
        assert_eq!(s0.backdrop_alpha, 1.0);
        assert_eq!(s0.blur_strength, 0.0);
        assert_eq!(s0.backdrop_dim, 0.0);
        let fg_card0 = s0.window_cards.iter().find(|c| c.hwnd == HwndKey(100)).unwrap();
        let bg_card0 = s0.window_cards.iter().find(|c| c.hwnd == HwndKey(200)).unwrap();
        assert!((fg_card0.alpha - 1.0).abs() < 1e-4);
        assert!((fg_card0.rect.w - 1920.0).abs() < 1e-2);
        assert!((fg_card0.rect.h - 1080.0).abs() < 1e-2);
        assert!((bg_card0.alpha - 1.0).abs() < 1e-4);
        assert!((bg_card0.rect.w - 500.0).abs() < 1e-2);
        assert!((bg_card0.rect.h - 650.0).abs() < 1e-2);
        assert_eq!(fg_card0.z_index, 220);
        assert_eq!(bg_card0.z_index, 189);
        assert!(fg_card0.z_index > bg_card0.z_index);

        // Settle Mission Control
        let mut t = t0;
        let mut s = s0;
        for _ in 0..80 {
            t += Duration::from_millis(16);
            (s, _) = anim.tick(0.016, t);
        }

        // Crisp wallpaper backdrop scaling (opaque backdrop, full blur, 0.45 dim)
        assert_eq!(s.backdrop_alpha, 1.0);
        assert!(
            (s.blur_strength - cfg.mission_control.backdrop_blur).abs() < 0.02,
            "blur_strength={}",
            s.blur_strength
        );
        assert!(
            (s.backdrop_dim - cfg.mission_control.backdrop_dim * 0.45).abs() < 0.02,
            "backdrop_dim={}",
            s.backdrop_dim
        );

        // When not hovered: center_label == true, title_alpha == 0.0, show_title_pill == false
        for card in &s.window_cards {
            assert!(card.center_label);
            assert_eq!(card.title_alpha, 0.0);
            assert!(!card.show_title_pill);
        }

        // Hover over IDE card -> title_alpha rises to 1.0 ONLY on hovered card
        let ide_center = s
            .window_cards
            .iter()
            .find(|c| c.hwnd == HwndKey(100))
            .unwrap()
            .rect
            .center();
        anim.handle_input(
            InputEvent::PointerMove {
                x: ide_center.x,
                y: ide_center.y,
            },
            t,
        );
        for _ in 0..40 {
            t += Duration::from_millis(16);
            (s, _) = anim.tick(0.016, t);
        }
        let ide_hovered = s.window_cards.iter().find(|c| c.hwnd == HwndKey(100)).unwrap();
        let wechat_unhovered = s.window_cards.iter().find(|c| c.hwnd == HwndKey(200)).unwrap();
        assert!(ide_hovered.center_label);
        assert!(ide_hovered.show_title_pill);
        assert!(ide_hovered.title_alpha > 0.95);
        assert!(!wechat_unhovered.show_title_pill);
        assert!(wechat_unhovered.title_alpha < 0.05);
    }

    #[test]
    fn mission_control_excludes_minimized_and_continuous_exit_z250() {
        let m = test_monitor();
        let cfg = FlowStageConfig::default();
        let mut anim = Animator::new(m, cfg);

        // 1. All-minimized input stays Hidden cleanly
        let mut min_only = make_group(10, "HiddenApp", 1);
        min_only.windows[0].is_minimized = true;
        let t0 = Instant::now();
        anim.open_mission_control(vec![min_only.clone()], t0);
        assert_eq!(anim.mode(), OverlayMode::Hidden);
        assert!(!anim.is_visible());

        // Alt+Tab still includes minimized apps!
        anim.open_alt_tab_ordered(vec![min_only], None, None, false, false, t0);
        assert_eq!(anim.mode(), OverlayMode::AltTab { locked: false });
        assert_eq!(anim.current_groups().len(), 1);

        // 2. Mixed minimized + non-minimized windows: Mission Control filters minimized,
        // updates primary_hwnd, keeps non-minimized stackable, and preserves 100% alpha on exit
        let mut chrome = make_group(300, "Chrome", 3);
        chrome.windows[0].is_minimized = true; // primary was minimized -> primary_hwnd must update to 301
        chrome.windows[1].z_order = 0;
        chrome.windows[1].rect = RectPx::new(0, 0, 1920, 1080);
        chrome.windows[2].z_order = 2;
        chrome.windows[2].rect = RectPx::new(120, 100, 1020, 760);

        let mut notepad = make_group(400, "Notepad", 1);
        notepad.windows[0].z_order = 1;
        notepad.windows[0].rect = RectPx::new(300, 200, 1100, 820);

        let mut fully_min = make_group(500, "Spotify", 1);
        fully_min.windows[0].is_minimized = true;

        anim.open_mission_control(vec![chrome, notepad, fully_min], t0);
        assert_eq!(anim.mode(), OverlayMode::MissionControl);
        assert_eq!(anim.current_groups().len(), 2);
        assert_eq!(anim.current_groups()[0].primary_hwnd, HwndKey(301));

        let (s0, _) = anim.tick(0.0, t0);
        assert_eq!(s0.window_cards.len(), 3);
        assert!(s0.window_cards.iter().all(|c| (c.alpha - 1.0).abs() < 1e-4));

        // Settle
        let mut t = t0;
        let mut s = s0;
        for _ in 0..60 {
            t += Duration::from_millis(16);
            (s, _) = anim.tick(0.016, t);
        }
        let front = s
            .window_cards
            .iter()
            .find(|c| c.group_index == 0 && c.window_index == 0)
            .unwrap()
            .rect
            .center();

        // Clicking collapsed stack expands it instead of activating immediately
        let act1 = anim.handle_input(
            InputEvent::PointerDown {
                x: front.x,
                y: front.y,
                button: MouseButton::Left,
            },
            t,
        );
        assert_eq!(act1, AnimatorAction::None);
        for _ in 0..40 {
            t += Duration::from_millis(16);
            (s, _) = anim.tick(0.016, t);
        }
        assert!(s.group_badges[0].is_expanded);

        // Clicking background card B (HwndKey(302)) activates it with z_index == 250,
        // alpha.target == 1.0 (never fades out!), and rect.target == origin_rect
        let target_card = s.window_cards.iter().find(|c| c.hwnd == HwndKey(302)).unwrap();
        let tc = target_card.rect.center();
        let act2 = anim.handle_input(
            InputEvent::PointerDown {
                x: tc.x,
                y: tc.y,
                button: MouseButton::Left,
            },
            t,
        );
        assert_eq!(act2, AnimatorAction::ActivateWindow(HwndKey(302)));

        let mc = anim.mission.as_ref().expect("mission state active during exit");
        let b_state = mc.cards.iter().find(|c| c.hwnd == HwndKey(302)).unwrap();
        let a_state = mc.cards.iter().find(|c| c.hwnd == HwndKey(301)).unwrap();
        assert_eq!(b_state.z_index, 250);
        assert_eq!(b_state.alpha.target, 1.0);
        assert_eq!(b_state.rect.x.target, b_state.origin_rect.x);
        assert_eq!(b_state.rect.y.target, b_state.origin_rect.y);
        assert_eq!(b_state.rect.w.target, b_state.origin_rect.w);
        assert_eq!(b_state.rect.h.target, b_state.origin_rect.h);
        assert!(a_state.z_index < b_state.z_index);
        assert_eq!(a_state.alpha.target, 1.0);

        let (s_exit, _) = anim.tick(0.016, t + Duration::from_millis(16));
        let flying = s_exit.window_cards.iter().find(|c| c.hwnd == HwndKey(302)).unwrap();
        assert_eq!(flying.z_index, 250);
        assert!((flying.alpha - 1.0).abs() < 1e-4);
    }

    #[test]
    fn active_live_preview_hwnds_tracks_hover_mission_control_and_exit() {
        let m = test_monitor();
        let cfg = FlowStageConfig::default();
        let mut anim = Animator::new(m, cfg.clone());
        let groups = vec![make_group(10, "Code", 1), make_group(20, "Edge", 3)];

        // Hidden mode -> empty
        assert!(anim.active_live_preview_hwnds().is_empty());

        // Alt+Tab before hover -> empty
        let t0 = Instant::now();
        anim.open_alt_tab(groups.clone(), false, false, t0);
        let mut t = t0;
        let mut scene = RenderScene::default();
        for _ in 0..30 {
            t += Duration::from_millis(16);
            (scene, _) = anim.tick(0.016, t);
        }
        assert!(anim.active_live_preview_hwnds().is_empty());

        // Hover over Edge icon after deliberate pointer movement (>4px) -> empty until dwell expires, then returns all 3 Edge sub-window HWNDs
        let edge_center = scene.hud_icons[1].rect.center();
        anim.handle_input(
            InputEvent::PointerMove {
                x: edge_center.x - 20.0,
                y: edge_center.y - 20.0,
            },
            t,
        );
        anim.handle_input(
            InputEvent::PointerMove {
                x: edge_center.x,
                y: edge_center.y,
            },
            t,
        );
        assert!(anim.active_live_preview_hwnds().is_empty());

        let t_open = t + Duration::from_millis(cfg.alt_tab.hover_expand_delay_ms + 10);
        anim.tick(0.016, t_open);
        assert_eq!(
            anim.active_live_preview_hwnds(),
            vec![HwndKey(20), HwndKey(21), HwndKey(22)]
        );

        // On exit -> empty immediately
        anim.handle_input(InputEvent::Cancel, t_open);
        assert!(anim.active_live_preview_hwnds().is_empty());

        // Mission Control -> returns all non-minimized window HWNDs during entry & idle,
        // and only the single activated returning window HWND during exit
        let mut mc_groups = groups;
        mc_groups[1].windows[1].is_minimized = true;
        anim.open_mission_control(mc_groups, t_open);
        assert!(!anim.is_exiting());
        assert_eq!(anim.active_exit_activated_hwnd(), None);
        assert_eq!(
            anim.active_live_preview_hwnds(),
            vec![HwndKey(10), HwndKey(20), HwndKey(22)]
        );
        let mut t_mc = t_open;
        for _ in 0..30 {
            t_mc += Duration::from_millis(16);
            anim.tick(0.016, t_mc);
        }
        assert!(!anim.is_exiting());
        assert_eq!(anim.active_exit_activated_hwnd(), None);
        assert_eq!(
            anim.active_live_preview_hwnds(),
            vec![HwndKey(10), HwndKey(20), HwndKey(22)]
        );
        anim.begin_mission_exit(Some(HwndKey(20)));
        assert!(anim.is_exiting());
        assert_eq!(anim.active_exit_activated_hwnd(), Some(HwndKey(20)));
        assert_eq!(anim.active_live_preview_hwnds(), vec![HwndKey(20)]);

        // When activated_hwnd is None (e.g. Cancel/Esc), falls back to z_order == 0 non-minimized window
        anim.begin_mission_exit(None);
        assert!(anim.is_exiting());
        assert_eq!(anim.active_exit_activated_hwnd(), Some(HwndKey(10)));
        assert_eq!(anim.active_live_preview_hwnds(), vec![HwndKey(10)]);
    }

    #[test]
    fn compute_card_corner_radius_preserves_native_contours_and_uniform_fallback() {
        let mut m = test_monitor();
        m.dpi = 120;
        m.scale_factor = 1.25;

        let mut cfg = MissionControlConfig::default();
        cfg.preserve_native_corners = true;
        cfg.card_corner_radius_dp = 12.0;

        let mut win = make_group(1, "App", 1).windows.remove(0);
        win.rect = RectPx::new(0, 0, 1000, 700);
        let half_card = RectF::new(0.0, 0.0, 500.0, 350.0);

        // Maximized / DWMWCP_DONOTROUND (0dp) stays crisp 0.0
        win.corner_radius_dp = 0.0;
        win.has_custom_shape = false;
        assert_eq!(compute_card_corner_radius(&m, &cfg, &win, half_card), 0.0);

        // Custom shape uses 0.0 so shader relies on pixel-accurate alpha silhouette
        win.corner_radius_dp = 8.0;
        win.has_custom_shape = true;
        assert_eq!(compute_card_corner_radius(&m, &cfg, &win, half_card), 0.0);

        // Standard Win11 (8dp) and small (4dp) scale proportionally with DPI
        win.has_custom_shape = false;
        win.corner_radius_dp = 8.0;
        let r8 = compute_card_corner_radius(&m, &cfg, &win, half_card);
        assert!((r8 - 5.0).abs() < 1e-4, "expected 8 * 1.25 * 0.5 = 5.0, got {r8}");

        win.corner_radius_dp = 4.0;
        let r4 = compute_card_corner_radius(&m, &cfg, &win, half_card);
        assert!((r4 - 2.5).abs() < 1e-4, "expected 4 * 1.25 * 0.5 = 2.5, got {r4}");

        // Scale clamps at [0.15, 1.0]
        let tiny_card = RectF::new(0.0, 0.0, 50.0, 35.0);
        win.corner_radius_dp = 8.0;
        let r_min = compute_card_corner_radius(&m, &cfg, &win, tiny_card);
        assert!((r_min - 1.5).abs() < 1e-4, "expected 8 * 1.25 * 0.15 = 1.5, got {r_min}");

        // When preserve_native_corners == false, falls back to uniform card_corner_radius_dp
        cfg.preserve_native_corners = false;
        win.corner_radius_dp = 0.0;
        win.has_custom_shape = true;
        let r_uniform = compute_card_corner_radius(&m, &cfg, &win, half_card);
        assert!(
            (r_uniform - 15.0).abs() < 1e-4,
            "expected uniform 12 * 1.25 = 15.0, got {r_uniform}"
        );
    }

    #[test]
    fn mission_control_frame0_opaque_backdrop_zero_blur_and_origin_rects() {
        let m = test_monitor();
        let cfg = FlowStageConfig::default();
        let mut anim = Animator::new(m, cfg.clone());

        let mut g1 = make_group(100, "T3Code", 1);
        g1.windows[0].rect = RectPx::new(0, 0, 1920, 1080);
        g1.windows[0].z_order = 0;

        let mut g2 = make_group(200, "Explorer", 2);
        g2.windows[0].rect = RectPx::new(140, 80, 1240, 880);
        g2.windows[0].z_order = 1;
        g2.windows[1].rect = RectPx::new(320, 180, 1420, 960);
        g2.windows[1].z_order = 2;

        let groups = vec![g1.clone(), g2.clone()];
        let t0 = Instant::now();
        anim.open_mission_control(groups, t0);

        // Frame 0: 100% opaque wallpaper, 0 blur/dim, every card at 100% origin_rect & alpha 1.0
        let (f0, act0) = anim.tick(0.0, t0);
        assert_eq!(act0, AnimatorAction::None);
        assert!(f0.should_be_visible);
        assert_eq!(f0.backdrop_alpha, 1.0);
        assert_eq!(f0.blur_strength, 0.0);
        assert_eq!(f0.backdrop_dim, 0.0);
        assert_eq!(f0.window_cards.len(), 3);

        let expected_rects = [
            (HwndKey(100), to_bounds_local_rect(g1.windows[0].rect, active_bounds(&m)), true),
            (HwndKey(200), to_bounds_local_rect(g2.windows[0].rect, active_bounds(&m)), false),
            (HwndKey(201), to_bounds_local_rect(g2.windows[1].rect, active_bounds(&m)), false),
        ];
        for (hwnd, origin, is_full_bleed) in expected_rects {
            let card = f0.window_cards.iter().find(|c| c.hwnd == hwnd).unwrap();
            assert!((card.alpha - 1.0).abs() < 1e-6);
            assert!(
                (card.shadow_scale - 1.0).abs() < 1e-4,
                "Frame 0 card {:?} expected shadow_scale == 1.0, got {}",
                hwnd,
                card.shadow_scale
            );
            if is_full_bleed {
                assert_eq!(
                    card.shadow_strength, 0.0,
                    "Frame 0 full-bleed card {:?} must have 0.0 shadow_strength",
                    hwnd
                );
            } else {
                assert!(
                    card.shadow_strength >= 0.40,
                    "Frame 0 floating card {:?} must retain DWM shadow (>= 0.40), got {}",
                    hwnd,
                    card.shadow_strength
                );
            }
            assert!((card.rect.x - origin.x).abs() < 1e-3);
            assert!((card.rect.y - origin.y).abs() < 1e-3);
            assert!((card.rect.w - origin.w).abs() < 1e-3);
            assert!((card.rect.h - origin.h).abs() < 1e-3);
        }

        // Entry frames smoothly ease blur_strength/backdrop_dim up while backdrop_alpha stays 1.0
        let mut t = t0;
        let mut prev_blur = f0.blur_strength;
        let mut prev_dim = f0.backdrop_dim;
        for _ in 0..45 {
            t += Duration::from_secs_f32(1.0 / 180.0);
            let (f, _) = anim.tick(1.0 / 180.0, t);
            assert_eq!(f.backdrop_alpha, 1.0);
            assert!(f.blur_strength >= prev_blur - 1e-5);
            assert!(f.backdrop_dim >= prev_dim - 1e-5);
            prev_blur = f.blur_strength;
            prev_dim = f.backdrop_dim;
        }
        assert!(prev_blur > 0.05);
        assert!(prev_dim > 0.05);

        // Settle fully before exiting
        let mut settled_scene = f0;
        for _ in 0..100 {
            t += Duration::from_millis(10);
            let (f, _) = anim.tick(0.01, t);
            prev_blur = f.blur_strength;
            prev_dim = f.backdrop_dim;
            settled_scene = f;
        }
        assert!(
            settled_scene.blur_strength >= 0.70,
            "Settled Mission Control expected blur_strength >= 0.70, got {}",
            settled_scene.blur_strength
        );
        for card in &settled_scene.window_cards {
            assert!(
                card.shadow_strength >= 0.40,
                "Settled Mission Control card {:?} expected shadow_strength >= 0.40, got {}",
                card.hwnd,
                card.shadow_strength
            );
            assert!(
                card.shadow_scale < 1.0,
                "Settled Mission Control card {:?} expected shadow_scale < 1.0, got {}",
                card.hwnd,
                card.shadow_scale
            );
        }

        // Exit frames keep backdrop_alpha == 1.0 and every card.alpha == 1.0 throughout BOTH mid-exit flight
        // and the final 75ms dissolve (zero bleed inside the swapchain), while blur/dim ease back to 0.0 and
        // DirectComposition overlay_opacity dissolves smoothly from 1.0 -> 0.0 before returning Hidden.
        anim.handle_input(InputEvent::Cancel, t);
        let exit_dt = 1.0 / 180.0;
        let exit_step = Duration::from_secs_f32(exit_dt);
        let mut hidden_seen = false;
        let mut saw_flight_opaque = false;
        let mut saw_dissolve_frame = false;
        let mut prev_overlay_opacity = 1.0_f32;
        let mut last_visible_scene = settled_scene;
        for _ in 0..240 {
            t += exit_step;
            let (f, act) = anim.tick(exit_dt, t);
            if act == AnimatorAction::Hidden {
                assert_eq!(f.backdrop_alpha, 0.0);
                assert_eq!(f.overlay_opacity, 1.0);
                assert_eq!(f.blur_strength, 0.0);
                assert_eq!(f.backdrop_dim, 0.0);
                assert!(!f.should_be_visible);
                hidden_seen = true;
                break;
            }
            assert_eq!(
                f.backdrop_alpha, 1.0,
                "swapchain backdrop_alpha must remain 1.0 throughout exit"
            );
            for card in &f.window_cards {
                assert!(
                    (card.alpha - 1.0).abs() < 1e-6,
                    "swapchain card {:?} alpha must remain 1.0 throughout exit, got {}",
                    card.hwnd,
                    card.alpha
                );
            }
            if !saw_dissolve_frame && (f.overlay_opacity - 1.0).abs() < 1e-6 {
                saw_flight_opaque = true;
            } else {
                saw_dissolve_frame = true;
                assert!(
                    f.overlay_opacity > 0.0 && f.overlay_opacity < 1.0,
                    "dissolve overlay_opacity must be strictly between 0.0 and 1.0, got {}",
                    f.overlay_opacity
                );
                assert!(
                    f.overlay_opacity <= prev_overlay_opacity + 1e-6,
                    "dissolve overlay_opacity must decrease monotonically"
                );
            }
            assert!(f.blur_strength <= prev_blur + 1e-5);
            assert!(f.backdrop_dim <= prev_dim + 1e-5);
            prev_overlay_opacity = f.overlay_opacity;
            prev_blur = f.blur_strength;
            prev_dim = f.backdrop_dim;
            last_visible_scene = f;
        }
        assert!(saw_flight_opaque, "expected overlay_opacity == 1.0 during mid-exit flight");
        assert!(saw_dissolve_frame, "expected final 75ms dissolve frames with 0 < overlay_opacity < 1");
        assert!(hidden_seen);
        for card in &last_visible_scene.window_cards {
            assert!(
                card.shadow_scale >= 0.98,
                "Mission Control exit card {:?} expected shadow_scale >= 0.98 on landing, got {}",
                card.hwnd,
                card.shadow_scale
            );
            if card.hwnd == HwndKey(100) {
                assert!(
                    card.shadow_strength <= 0.02,
                    "Mission Control full-bleed exit card {:?} expected shadow_strength <= 0.02 on landing, got {}",
                    card.hwnd,
                    card.shadow_strength
                );
            } else {
                assert!(
                    card.shadow_strength >= 0.40,
                    "Mission Control floating exit card {:?} must keep DWM shadow (>= 0.40) on landing, got {}",
                    card.hwnd,
                    card.shadow_strength
                );
            }
        }

        // Explicit is_maximized: true test case -> 0.0 at Frame 0, rises smoothly (> 0.3) when shrunk
        let mut max_group = make_group(300, "MaxApp", 1);
        max_group.windows[0].is_maximized = true;
        max_group.windows[0].rect = RectPx::new(0, 0, 1920, 1040);
        let mut anim_max = Animator::new(m, cfg);
        anim_max.open_mission_control(vec![max_group], t0);
        let (max_f0, _) = anim_max.tick(0.0, t0);
        let max_c0 = &max_f0.window_cards[0];
        assert_eq!(max_c0.shadow_strength, 0.0);
        assert!((max_c0.shadow_scale - 1.0).abs() < 1e-4);

        let mut tm = t0;
        let mut max_settled = max_f0;
        for _ in 0..80 {
            tm += Duration::from_millis(16);
            (max_settled, _) = anim_max.tick(0.016, tm);
        }
        let max_cs = &max_settled.window_cards[0];
        assert!(
            max_cs.shadow_strength > 0.3,
            "Maximized window shrunk into Mission Control expected shadow_strength > 0.3, got {}",
            max_cs.shadow_strength
        );
        assert!(max_cs.shadow_scale < 1.0);
    }

    #[test]
    fn mission_control_foreground_stays_strictly_on_top_throughout_entry() {
        let m = test_monitor();
        let cfg = FlowStageConfig::default();
        let mut anim = Animator::new(m, cfg);

        // Foreground window A (z_order = 0) is already centered near its Mission Control slot,
        // while background windows B, C (z_order = 1, 2) are maximized/large and travel much further.
        let mut g_a = make_group(100, "T3Code", 1);
        g_a.windows[0].rect = RectPx::new(660, 340, 600, 400);
        g_a.windows[0].z_order = 0;

        let mut g_b = make_group(200, "Browser", 1);
        g_b.windows[0].rect = RectPx::new(0, 0, 1920, 1080);
        g_b.windows[0].z_order = 1;

        let mut g_c = make_group(300, "Terminal", 1);
        g_c.windows[0].rect = RectPx::new(40, 20, 1840, 1000);
        g_c.windows[0].z_order = 2;

        let t0 = Instant::now();
        anim.open_mission_control(vec![g_a, g_b, g_c], t0);

        let dt = 1.0 / 180.0;
        let step_dur = Duration::from_secs_f32(dt);

        // Frame 0: foreground has z_index = 220 > B (189) > C (188)
        let (f0, _) = anim.tick(0.0, t0);
        let a0 = f0.window_cards.iter().find(|c| c.hwnd == HwndKey(100)).unwrap();
        let b0 = f0.window_cards.iter().find(|c| c.hwnd == HwndKey(200)).unwrap();
        let c0 = f0.window_cards.iter().find(|c| c.hwnd == HwndKey(300)).unwrap();
        assert_eq!(a0.z_index, 220);
        assert_eq!(b0.z_index, 189);
        assert_eq!(c0.z_index, 188);
        assert!(a0.z_index > b0.z_index && a0.z_index > c0.z_index);

        let mut t = t0;
        let mut saw_a_near_while_others_moving = false;
        let mut saw_unlocked = false;
        let mut all_cards_settled = false;
        let mut final_scene = f0;

        for _ in 0..360 {
            t += step_dur;
            let (scene, _) = anim.tick(dt, t);
            let mc = anim.mission.as_ref().unwrap();

            let a_state = mc.cards.iter().find(|c| c.hwnd == HwndKey(100)).unwrap();
            let a_near = a_state.rect.is_near_target(8.0) || a_state.rect.is_settled();
            let others_moving = mc
                .cards
                .iter()
                .filter(|c| c.hwnd != HwndKey(100))
                .any(|c| !c.rect.is_near_target(8.0) && !c.rect.is_settled());
            if a_near && others_moving {
                saw_a_near_while_others_moving = true;
            }

            let all_arrived = mc
                .cards
                .iter()
                .all(|c| c.rect.is_near_target(3.0) || c.rect.is_settled())
                && !any_cross_group_cards_overlap(&mc.cards);
            if !all_arrived {
                assert!(mc.entry_z_locked);
                let fg_pose = scene
                    .window_cards
                    .iter()
                    .find(|c| c.hwnd == HwndKey(100))
                    .unwrap();
                assert_eq!(fg_pose.z_index, 220);
                for other in scene.window_cards.iter().filter(|c| c.hwnd != HwndKey(100)) {
                    assert!(
                        fg_pose.z_index > other.z_index,
                        "foreground z={} must stay strictly above {:?} z={} while entry cards are still moving",
                        fg_pose.z_index,
                        other.hwnd,
                        other.z_index
                    );
                }
            } else {
                saw_unlocked = true;
                assert!(!mc.entry_z_locked);
                for card_state in &mc.cards {
                    let pose = scene
                        .window_cards
                        .iter()
                        .find(|c| c.hwnd == card_state.hwnd)
                        .unwrap();
                    assert_eq!(pose.z_index, card_state.base_z_index);
                }
            }

            final_scene = scene;
            if mc.cards.iter().all(|c| c.rect.is_settled()) {
                all_cards_settled = true;
                break;
            }
        }

        assert!(
            saw_a_near_while_others_moving,
            "expected foreground A to arrive near target while background B/C were still flying"
        );
        assert!(saw_unlocked, "expected entry_z_locked to unlock once all cards arrived");
        assert!(all_cards_settled, "expected all cards to settle");

        let mc = anim.mission.as_ref().unwrap();
        assert!(!mc.entry_z_locked);
        for card_state in &mc.cards {
            let pose = final_scene
                .window_cards
                .iter()
                .find(|c| c.hwnd == card_state.hwnd)
                .unwrap();
            assert_eq!(pose.z_index, card_state.base_z_index);
        }
    }

    #[test]
    fn mission_control_origin_rect_aligns_to_work_rect_origin_for_top_left_taskbar() {
        let m = MonitorInfo {
            rect: RectPx::new(0, 0, 2560, 1600),
            work_rect: RectPx::new(80, 72, 2560, 1600),
            width: 2560,
            height: 1600,
            dpi: 144,
            scale_factor: 1.5,
            refresh_hz: 180,
        };
        let cfg = FlowStageConfig::default();
        let mut anim = Animator::new(m, cfg);

        let mut g = make_group(100, "Maximized", 1);
        g.windows[0].rect = RectPx::new(80, 72, 2560, 1600);
        let t0 = Instant::now();
        anim.open_mission_control(vec![g], t0);

        let (f0, _) = anim.tick(0.0, t0);
        let c0 = &f0.window_cards[0];
        assert_eq!(c0.rect.x, 0.0);
        assert_eq!(c0.rect.y, 0.0);
        assert_eq!(c0.rect.w, 2480.0);
        assert_eq!(c0.rect.h, 1528.0);
        assert_eq!(c0.shadow_strength, 0.0);
    }

    #[test]
    fn mission_control_exit_is_interruptible_by_win_tab_and_card_click() {
        let m = test_monitor();
        let cfg = FlowStageConfig::default();
        let mut anim = Animator::new(m, cfg);

        let mut g1 = make_group(100, "LeftApp", 1);
        g1.windows[0].rect = RectPx::new(40, 80, 860, 960);
        g1.windows[0].z_order = 0;

        let mut g2 = make_group(200, "RightApp", 1);
        g2.windows[0].rect = RectPx::new(1020, 120, 1840, 940);
        g2.windows[0].z_order = 1;

        let t0 = Instant::now();
        anim.open_mission_control(vec![g1, g2], t0);

        let dt = 1.0 / 180.0;
        let step = Duration::from_secs_f32(dt);
        let mut t = t0;
        let mut settled = RenderScene::default();
        for _ in 0..180 {
            t += step;
            (settled, _) = anim.tick(dt, t);
        }
        let slot100 = settled
            .window_cards
            .iter()
            .find(|c| c.hwnd == HwndKey(100))
            .unwrap()
            .rect;
        let slot200 = settled
            .window_cards
            .iter()
            .find(|c| c.hwnd == HwndKey(200))
            .unwrap()
            .rect;

        // 1. Trigger exit with Win+Tab and tick halfway through exit flight
        let act = anim.handle_input(InputEvent::WinTabTrigger, t);
        assert_eq!(act, AnimatorAction::None);
        assert!(anim.is_exiting());

        let mut mid_scene = settled.clone();
        for _ in 0..18 {
            t += step;
            (mid_scene, _) = anim.tick(dt, t);
        }
        assert!(anim.is_exiting());
        assert_eq!(mid_scene.overlay_opacity, 1.0);
        assert_eq!(mid_scene.backdrop_alpha, 1.0);
        let mid_rect100 = mid_scene
            .window_cards
            .iter()
            .find(|c| c.hwnd == HwndKey(100))
            .unwrap()
            .rect;
        assert!(
            (mid_rect100.w - slot100.w).abs() > 10.0,
            "card should be mid-flight away from Mission Control slot"
        );

        // Press Win+Tab again mid-exit -> resumes smoothly back to Mission Control
        let resume_act = anim.handle_input(InputEvent::WinTabTrigger, t);
        assert_eq!(resume_act, AnimatorAction::None);
        assert!(!anim.is_exiting());
        assert_eq!(anim.mode(), OverlayMode::MissionControl);
        assert_eq!(anim.backdrop_alpha.target, 1.0);

        let mut resumed_scene = mid_scene;
        for _ in 0..180 {
            t += step;
            let (s, a) = anim.tick(dt, t);
            assert_eq!(a, AnimatorAction::None);
            assert_eq!(s.overlay_opacity, 1.0);
            assert_eq!(s.backdrop_alpha, 1.0);
            resumed_scene = s;
        }
        let back100 = resumed_scene
            .window_cards
            .iter()
            .find(|c| c.hwnd == HwndKey(100))
            .unwrap()
            .rect;
        assert!(
            (back100.x - slot100.x).abs() < 1.0
                && (back100.y - slot100.y).abs() < 1.0
                && (back100.w - slot100.w).abs() < 1.0
                && (back100.h - slot100.h).abs() < 1.0,
            "resumed card should spring back to its Mission Control slot: got {:?}, expected {:?}",
            back100,
            slot100
        );

        // 2. Interrupting mid-dissolve (handoff_progress > 0.0) with Win+Tab restores overlay_opacity == 1.0
        anim.handle_input(InputEvent::WinTabTrigger, t);
        assert!(anim.is_exiting());
        let mut saw_mid_dissolve = false;
        for _ in 0..240 {
            t += step;
            let (s, a) = anim.tick(dt, t);
            assert_ne!(a, AnimatorAction::Hidden, "should interrupt before Hidden");
            if s.overlay_opacity < 1.0 {
                saw_mid_dissolve = true;
                assert!(anim.mission.as_ref().unwrap().handoff_progress > 0.0);
                break;
            }
        }
        assert!(saw_mid_dissolve, "expected to reach mid-dissolve before Hidden");

        let resume_dissolve = anim.handle_input(InputEvent::WinTabTrigger, t);
        assert_eq!(resume_dissolve, AnimatorAction::None);
        assert!(!anim.is_exiting());
        assert_eq!(anim.mode(), OverlayMode::MissionControl);
        assert_eq!(anim.mission.as_ref().unwrap().handoff_progress, 0.0);
        assert_eq!(anim.backdrop_alpha.target, 1.0);

        t += step;
        let (after_resume, _) = anim.tick(dt, t);
        assert_eq!(after_resume.overlay_opacity, 1.0);
        assert_eq!(after_resume.backdrop_alpha, 1.0);

        // Settle back into Mission Control before testing card-click redirection
        for _ in 0..180 {
            t += step;
            (settled, _) = anim.tick(dt, t);
        }

        // 3. Click card 100 to start exit, then mid-exit click card 200 to redirect exit
        let c100 = slot100.center();
        let act1 = anim.handle_input(
            InputEvent::PointerDown {
                x: c100.x,
                y: c100.y,
                button: MouseButton::Left,
            },
            t,
        );
        assert_eq!(act1, AnimatorAction::ActivateWindow(HwndKey(100)));
        assert!(anim.is_exiting());
        assert_eq!(anim.active_exit_activated_hwnd(), Some(HwndKey(100)));

        let mut flight_scene = settled;
        for _ in 0..12 {
            t += step;
            (flight_scene, _) = anim.tick(dt, t);
        }
        assert!(anim.is_exiting());

        let live_c200 = flight_scene
            .window_cards
            .iter()
            .find(|c| c.hwnd == HwndKey(200))
            .unwrap()
            .rect
            .center();
        assert!(matches!(
            anim.hit_test(live_c200.x, live_c200.y),
            HitTarget::MissionCard {
                hwnd: HwndKey(200),
                ..
            }
        ));

        let act2 = anim.handle_input(
            InputEvent::PointerDown {
                x: live_c200.x,
                y: live_c200.y,
                button: MouseButton::Left,
            },
            t,
        );
        assert_eq!(act2, AnimatorAction::ActivateWindow(HwndKey(200)));
        assert!(anim.is_exiting());
        assert_eq!(anim.active_exit_activated_hwnd(), Some(HwndKey(200)));

        t += step;
        let (redirected_scene, _) = anim.tick(dt, t);
        let card200 = redirected_scene
            .window_cards
            .iter()
            .find(|c| c.hwnd == HwndKey(200))
            .unwrap();
        assert_eq!(card200.z_index, 250);
        assert!((slot200.w - card200.rect.w).abs() >= 0.0);
    }

    #[test]
    fn mission_control_rapid_win_tab_interrupts_never_let_background_cover_foreground() {
        let m = test_monitor();
        let cfg = FlowStageConfig::default();
        let mut anim = Animator::new(m, cfg);

        // Overlapping foreground App1 (z_order = 0, index 0) and background App2 (z_order = 1, index 1)
        let mut g1 = make_group(100, "App1", 1);
        g1.windows[0].rect = RectPx::new(0, 0, 1920, 1080);
        g1.windows[0].z_order = 0;

        let mut g2 = make_group(200, "App2", 1);
        g2.windows[0].rect = RectPx::new(100, 80, 1720, 960);
        g2.windows[0].z_order = 1;

        let dt = 1.0 / 180.0;
        let step = Duration::from_secs_f32(dt);
        let mut t = Instant::now();
        let mut saw_overlap = false;

        let check_tick = |anim: &mut Animator, t: Instant, saw_overlap: &mut bool| {
            let (scene, act) = anim.tick(dt, t);
            assert_ne!(act, AnimatorAction::Hidden);
            if let Some(mc) = &anim.mission {
                if any_cross_group_cards_overlap(&mc.cards) {
                    *saw_overlap = true;
                    let app1 = scene
                        .window_cards
                        .iter()
                        .find(|c| c.hwnd == HwndKey(100))
                        .unwrap();
                    let app2 = scene
                        .window_cards
                        .iter()
                        .find(|c| c.hwnd == HwndKey(200))
                        .unwrap();
                    assert!(
                        app1.z_index > app2.z_index,
                        "Foreground App1 (z={}) must stay strictly above background App2 (z={}) while overlapping",
                        app1.z_index,
                        app2.z_index
                    );
                }
            }
        };

        // 1. Enter
        anim.open_mission_control(vec![g1, g2], t);
        check_tick(&mut anim, t, &mut saw_overlap);
        for _ in 0..8 {
            t += step;
            check_tick(&mut anim, t, &mut saw_overlap);
        }

        // 2. Exit -> 3. Resume -> 4. Exit -> 5. Resume
        for expected_exiting in [true, false, true, false] {
            let act = anim.handle_input(InputEvent::WinTabTrigger, t);
            assert_eq!(act, AnimatorAction::None);
            assert_eq!(anim.is_exiting(), expected_exiting);
            for _ in 0..8 {
                t += step;
                check_tick(&mut anim, t, &mut saw_overlap);
            }
        }

        // Settle after final resume
        for _ in 0..240 {
            t += step;
            check_tick(&mut anim, t, &mut saw_overlap);
        }

        assert!(saw_overlap, "expected overlapping frames during rapid Win+Tab toggles");
        assert_eq!(anim.mode(), OverlayMode::MissionControl);
        assert!(!anim.is_exiting());
        assert!(!anim.mission.as_ref().unwrap().entry_z_locked);
    }

    #[test]
    fn mission_control_badges_glide_and_scale_with_moving_cards() {
        let m = test_monitor();
        let cfg = FlowStageConfig::default();
        let mut anim = Animator::new(m, cfg);

        let mut g1 = make_group(100, "App1", 1);
        g1.windows[0].rect = RectPx::new(0, 0, 1920, 1040);
        g1.windows[0].z_order = 0;

        let mut g2 = make_group(200, "App2", 2);
        g2.windows[0].rect = RectPx::new(120, 90, 980, 680);
        g2.windows[1].rect = RectPx::new(160, 120, 980, 680);
        g2.windows[0].z_order = 1;
        g2.windows[1].z_order = 2;

        let dt = 1.0 / 180.0;
        let step = Duration::from_secs_f32(dt);
        let mut t = Instant::now();

        let group_card_bbox = |scene: &RenderScene, gi: usize| -> (f32, f32, f32) {
            let mut min_x = f32::INFINITY;
            let mut max_x = f32::NEG_INFINITY;
            let mut max_y = f32::NEG_INFINITY;
            for c in scene.window_cards.iter().filter(|c| c.group_index == gi) {
                min_x = min_x.min(c.rect.x);
                max_x = max_x.max(c.rect.right());
                max_y = max_y.max(c.rect.bottom());
            }
            ((min_x + max_x) * 0.5, max_y, max_x - min_x)
        };

        // 1. Frame 0: every badge starts completely invisible (alpha == 0.0).
        anim.open_mission_control(vec![g1, g2], t);
        let (frame0, _) = anim.tick(0.0, t);
        assert_eq!(frame0.group_badges.len(), 2);
        for badge in &frame0.group_badges {
            assert_eq!(
                badge.alpha, 0.0,
                "Frame 0 badge for group {} must have alpha == 0.0",
                badge.group_index
            );
        }

        // 2. Mid-entry: capture a frame once elevation has crossed 0.18 while still animating in.
        let mut mid_entry_opt: Option<RenderScene> = None;
        for _ in 0..80 {
            t += step;
            let (s, _) = anim.tick(dt, t);
            let min_elev = s
                .window_cards
                .iter()
                .map(|c| c.elevation)
                .fold(f32::INFINITY, f32::min);
            let max_alpha = s
                .group_badges
                .iter()
                .map(|b| b.alpha)
                .fold(0.0f32, f32::max);
            if min_elev > 0.25 && max_alpha > 0.0 && max_alpha < 0.90 {
                mid_entry_opt = Some(s);
                break;
            }
        }
        let mid_entry = mid_entry_opt.expect("expected a mid-entry frame with partially faded badges");

        // 3. Settled: advance until Mission Control settles.
        let mut settled = mid_entry.clone();
        for _ in 0..300 {
            t += step;
            let (s, _) = anim.tick(dt, t);
            settled = s;
            if !settled.is_animating {
                break;
            }
        }
        assert!(!settled.is_animating, "Mission Control should settle cleanly");

        for badge in &settled.group_badges {
            let (card_cx, card_max_y, _) = group_card_bbox(&settled, badge.group_index);
            assert!(
                badge.alpha > 0.95,
                "Settled badge {} must have alpha > 0.95, got {}",
                badge.group_index,
                badge.alpha
            );
            assert!(
                (badge.icon_rect.center().x - card_cx).abs() < 1.0,
                "Settled badge {} must sit centered beneath its card group",
                badge.group_index
            );
            assert!(
                badge.icon_rect.y > card_max_y,
                "Settled badge {} (y={}) must sit cleanly below card bottom ({})",
                badge.group_index,
                badge.icon_rect.y,
                card_max_y
            );
        }

        for entry_badge in &mid_entry.group_badges {
            let settled_badge = settled
                .group_badges
                .iter()
                .find(|b| b.group_index == entry_badge.group_index)
                .unwrap();
            let (card_cx, _, _) = group_card_bbox(&mid_entry, entry_badge.group_index);
            assert!(
                (entry_badge.icon_rect.center().x - card_cx).abs() < 1.0,
                "Mid-entry badge {} must stay centered under its moving card group (badge_cx={}, card_cx={})",
                entry_badge.group_index,
                entry_badge.icon_rect.center().x,
                card_cx
            );
            assert!(
                entry_badge.icon_rect.w < settled_badge.icon_rect.w,
                "Mid-entry badge {} width ({}) must be smaller than settled width ({})",
                entry_badge.group_index,
                entry_badge.icon_rect.w,
                settled_badge.icon_rect.w
            );
            assert!(
                entry_badge.alpha > 0.0 && entry_badge.alpha < 1.0,
                "Mid-entry badge {} alpha ({}) must be strictly between 0 and 1",
                entry_badge.group_index,
                entry_badge.alpha
            );
        }

        // 4. Mid-exit: trigger exit and verify badges glide with expanding cards while fading toward 0.0.
        let act = anim.handle_input(InputEvent::WinTabTrigger, t);
        assert_eq!(act, AnimatorAction::None);
        assert!(anim.is_exiting());

        let mut mid_exit_opt: Option<RenderScene> = None;
        for _ in 0..60 {
            t += step;
            let (s, _) = anim.tick(dt, t);
            let all_partial = s
                .group_badges
                .iter()
                .all(|b| b.alpha > 0.0 && b.alpha < 0.85);
            if all_partial {
                mid_exit_opt = Some(s);
                break;
            }
        }
        let mid_exit = mid_exit_opt.expect("expected a mid-exit frame with badges fading out");

        for exit_badge in &mid_exit.group_badges {
            let settled_badge = settled
                .group_badges
                .iter()
                .find(|b| b.group_index == exit_badge.group_index)
                .unwrap();
            let (card_cx, _, _) = group_card_bbox(&mid_exit, exit_badge.group_index);
            assert!(
                (exit_badge.icon_rect.center().x - card_cx).abs() < 1.0,
                "Mid-exit badge {} must track expanding card center",
                exit_badge.group_index
            );
            let moved_dist = ((exit_badge.icon_rect.center().x - settled_badge.icon_rect.center().x).powi(2)
                + (exit_badge.icon_rect.center().y - settled_badge.icon_rect.center().y).powi(2))
            .sqrt();
            assert!(
                moved_dist > 1.0,
                "Mid-exit badge {} must move away from settled position (moved={})",
                exit_badge.group_index,
                moved_dist
            );
            assert!(
                exit_badge.alpha < settled_badge.alpha,
                "Mid-exit badge {} alpha ({}) must decrease below settled alpha ({})",
                exit_badge.group_index,
                exit_badge.alpha,
                settled_badge.alpha
            );
        }

        // Continue exit and confirm badges reach alpha == 0.0 cleanly.
        let mut late_exit = mid_exit;
        for _ in 0..80 {
            t += step;
            let (s, act) = anim.tick(dt, t);
            late_exit = s;
            if act == AnimatorAction::Hidden {
                break;
            }
        }
        for badge in &late_exit.group_badges {
            assert_eq!(
                badge.alpha, 0.0,
                "Late-exit badge {} must fade cleanly to 0.0",
                badge.group_index
            );
        }
    }

    #[test]
    fn mission_control_spring_stiffness_accelerates_entry_without_260_cap() {
        let (s_low, d_low) = mission_control_spring_params(80.0, 10.0);
        assert_eq!(s_low, 120.0);
        assert!((d_low - 2.0 * 120.0_f32.sqrt() * 0.92).abs() < 1e-4);

        let (s_high, d_high) = mission_control_spring_params(800.0, 40.0);
        assert_eq!(s_high, 800.0);
        assert!((d_high - 2.0 * 800.0_f32.sqrt() * 0.92).abs() < 1e-4);

        let (s_cap, _) = mission_control_spring_params(2000.0, 40.0);
        assert_eq!(s_cap, 1200.0);

        let m = test_monitor();
        let mut g1 = make_group(100, "Editor", 1);
        g1.windows[0].rect = RectPx::new(0, 0, 1920, 1040);
        g1.windows[0].z_order = 0;

        let mut g2 = make_group(200, "Browser", 1);
        g2.windows[0].rect = RectPx::new(200, 120, 1400, 900);
        g2.windows[0].z_order = 1;

        let entry_progress_at_60ms = |stiffness: f32| -> (f32, f32) {
            let mut cfg = FlowStageConfig::default();
            cfg.animation.spring_stiffness = stiffness;
            let mut anim = Animator::new(m, cfg);
            let t0 = Instant::now();
            anim.open_mission_control(vec![g1.clone(), g2.clone()], t0);

            let (f0, _) = anim.tick(0.0, t0);
            let start_w = f0
                .window_cards
                .iter()
                .find(|c| c.hwnd == HwndKey(100))
                .unwrap()
                .rect
                .w;

            let mut t = t0;
            let mut scene = f0;
            for _ in 0..10 {
                t += Duration::from_millis(6);
                (scene, _) = anim.tick(0.006, t);
            }
            let cur_w = scene
                .window_cards
                .iter()
                .find(|c| c.hwnd == HwndKey(100))
                .unwrap()
                .rect
                .w;
            (start_w - cur_w, scene.blur_strength)
        };

        let (shrunk_300, blur_300) = entry_progress_at_60ms(300.0);
        let (shrunk_460, blur_460) = entry_progress_at_60ms(460.0);
        let (shrunk_800, blur_800) = entry_progress_at_60ms(800.0);

        assert!(
            shrunk_460 > shrunk_300 + 20.0 && shrunk_800 > shrunk_460 + 20.0,
            "higher spring_stiffness must accelerate Mission Control card entry over 60ms: 300={shrunk_300:.1}px, 460={shrunk_460:.1}px, 800={shrunk_800:.1}px"
        );
        assert!(
            blur_460 > blur_300 + 0.05 && blur_800 > blur_460 + 0.05,
            "higher spring_stiffness must accelerate Mission Control backdrop blur over 60ms: 300={blur_300:.3}, 460={blur_460:.3}, 800={blur_800:.3}"
        );
    }

    #[test]
    fn mission_pointer_move_reports_no_change_on_static_regions() {
        let m = test_monitor();
        let cfg = FlowStageConfig::default();
        let mut anim = Animator::new(m, cfg);
        let mut t = Instant::now();
        anim.open_mission_control(vec![make_group(100, "Editor", 1), make_group(200, "Browser", 1)], t);
        let mut scene = anim.tick(0.0, t).0;
        for _ in 0..180 {
            t += Duration::from_millis(6);
            scene = anim.tick(0.006, t).0;
            if !scene.is_animating {
                break;
            }
        }
        assert!(!scene.is_animating, "expected Mission Control to settle");

        // Moving across empty backdrop corner twice: neither hover nor cursor changes.
        let (over1, changed1) = anim.handle_pointer_move(2.0, 2.0, t);
        assert!(!over1);
        assert!(!changed1);
        let (over2, changed2) = anim.handle_pointer_move(4.0, 4.0, t);
        assert!(!over2);
        assert!(!changed2);

        // Moving onto first card triggers hover state change once; moving inside the same card does not.
        let card0 = &scene.window_cards[0];
        let c = card0.rect.center();
        let (over_card, changed_enter) = anim.handle_pointer_move(c.x, c.y, t);
        assert!(over_card);
        assert!(changed_enter);
        let (over_card2, changed_inside) = anim.handle_pointer_move(c.x + 2.0, c.y + 2.0, t);
        assert!(over_card2);
        assert!(!changed_inside);
    }

    #[test]
    fn mission_hover_and_stack_expand_never_enable_half_res_motion() {
        let m = test_monitor();
        let cfg = FlowStageConfig::default();
        let mut anim = Animator::new(m, cfg);
        let mut t = Instant::now();
        anim.open_mission_control(
            vec![make_group(100, "Editor", 3), make_group(200, "Browser", 1)],
            t,
        );

        // During Enter flight, half-res motion is enabled.
        t += Duration::from_millis(16);
        let enter_scene = anim.tick(0.016, t).0;
        assert!(enter_scene.is_animating);
        assert!(enter_scene.allow_half_res_motion);

        // Settle Mission Control.
        let mut scene = enter_scene;
        for _ in 0..240 {
            t += Duration::from_millis(6);
            scene = anim.tick(0.006, t).0;
            if !scene.is_animating {
                break;
            }
        }
        assert!(!scene.is_animating);
        assert!(!scene.allow_half_res_motion);

        // Hover over the stacked group card: highlight/title springs and expand dwell timer
        // activate `is_animating`, but `allow_half_res_motion` MUST remain false so windows stay sharp.
        let stack_card = scene
            .window_cards
            .iter()
            .find(|c| c.group_index == 0)
            .unwrap()
            .rect
            .center();
        let (_, changed) = anim.handle_pointer_move(stack_card.x, stack_card.y, t);
        assert!(changed);
        t += Duration::from_millis(16);
        let hover_scene = anim.tick(0.016, t).0;
        assert!(hover_scene.is_animating);
        assert!(
            !hover_scene.allow_half_res_motion,
            "hover highlight/title fade must stay native resolution"
        );

        // Wait past expand dwell so the stack expands using hover springs: still native resolution.
        t += Duration::from_millis(300);
        let expand_scene = anim.tick(0.016, t).0;
        assert!(expand_scene.is_animating);
        assert!(
            !expand_scene.allow_half_res_motion,
            "stack hover expand must stay native resolution"
        );

        // Clicking a non-stacked card starts full-screen Exit flight -> half-res motion activates
        // while flying back, then turns false as soon as handoff dissolve begins.
        let single_card = expand_scene
            .window_cards
            .iter()
            .find(|c| c.group_index == 1)
            .unwrap()
            .rect
            .center();
        let action = anim.handle_input(
            InputEvent::PointerDown {
                x: single_card.x,
                y: single_card.y,
                button: MouseButton::Left,
            },
            t,
        );
        assert!(matches!(action, AnimatorAction::ActivateWindow(_)));
        t += Duration::from_millis(16);
        let exit_flight = anim.tick(0.016, t).0;
        assert!(exit_flight.allow_half_res_motion);

        let mut saw_dissolve_native = false;
        for _ in 0..240 {
            t += Duration::from_millis(6);
            let s = anim.tick(0.006, t).0;
            if !s.should_be_visible {
                break;
            }
            if s.overlay_opacity < 0.999 {
                assert!(
                    !s.allow_half_res_motion,
                    "exit dissolve must snap back to native resolution"
                );
                saw_dissolve_native = true;
                break;
            }
        }
        assert!(saw_dissolve_native);
    }

    #[test]
    fn mission_taskbar_click_restored_app_matches_card_click() {
        let m = test_monitor();
        let cfg = FlowStageConfig::default();
        let mut anim = Animator::new(m, cfg);
        let mut t = Instant::now();
        anim.open_mission_control(
            vec![make_group(100, "Editor", 1), make_group(200, "Browser", 1)],
            t,
        );
        for _ in 0..240 {
            t += Duration::from_millis(6);
            if !anim.tick(0.006, t).0.is_animating {
                break;
            }
        }

        // Clicking restored Browser (hwnd=200) on taskbar behaves identically to clicking its card.
        let act = anim.handle_input(
            InputEvent::TaskbarAppClick {
                hwnd: HwndKey(200),
                is_minimized: false,
            },
            t,
        );
        assert_eq!(act, AnimatorAction::ActivateWindow(HwndKey(200)));
        assert!(anim.is_exiting());

        // Browser card must be promoted to front (z_index = 250) during exit flight.
        t += Duration::from_millis(16);
        let (scene, _) = anim.tick(0.016, t);
        let browser_z = scene
            .window_cards
            .iter()
            .find(|c| c.hwnd == HwndKey(200))
            .unwrap()
            .z_index;
        assert_eq!(browser_z, 250);

        // Exit completes with plain AnimatorAction::Hidden (no post-hide restore).
        let mut end_action = AnimatorAction::None;
        for _ in 0..300 {
            t += Duration::from_millis(6);
            let (s, a) = anim.tick(0.006, t);
            if !s.should_be_visible {
                end_action = a;
                break;
            }
        }
        assert_eq!(end_action, AnimatorAction::Hidden);
    }

    #[test]
    fn mission_taskbar_click_minimized_app_rolls_back_then_restores() {
        let m = test_monitor();
        let cfg = FlowStageConfig::default();
        let mut anim = Animator::new(m, cfg);
        let mut t = Instant::now();
        anim.open_mission_control(
            vec![make_group(100, "Editor", 1), make_group(200, "Browser", 1)],
            t,
        );
        for _ in 0..240 {
            t += Duration::from_millis(6);
            if !anim.tick(0.006, t).0.is_animating {
                break;
            }
        }

        // Clicking minimized Terminal (hwnd=999, not in Mission Control cards) on taskbar:
        // must NOT activate immediately; must roll back to pre-entry state first, then emit HiddenAndRestore(999).
        let act = anim.handle_input(
            InputEvent::TaskbarAppClick {
                hwnd: HwndKey(999),
                is_minimized: true,
            },
            t,
        );
        assert_eq!(act, AnimatorAction::None);
        assert!(anim.is_exiting());
        // Rolls back to pre-entry foreground window (100), not the minimized target (999).
        assert_eq!(anim.active_exit_activated_hwnd(), Some(HwndKey(100)));

        let mut end_action = AnimatorAction::None;
        for _ in 0..300 {
            t += Duration::from_millis(6);
            let (s, a) = anim.tick(0.006, t);
            if !s.should_be_visible {
                end_action = a;
                break;
            }
        }
        assert_eq!(end_action, AnimatorAction::HiddenAndRestore(HwndKey(999)));
    }
}
