//! [Hydrogen-4] Alt+Tab HUD + hover preview layout and Mission Control stacked layout.

use crate::config::{AltTabConfig, MissionControlConfig};
use crate::types::{AppGroup, HwndKey, MonitorInfo, PointF, RectF, RectPx, WindowEntry};

const MIN_ASPECT: f32 = 0.65;
const MAX_ASPECT: f32 = 2.20;
const DEFAULT_ASPECT: f32 = 1.60;

#[derive(Debug, Clone)]
pub struct AltTabIconSlot {
    pub group_index: usize,
    pub tile_rect: RectF,
    pub icon_rect: RectF,
}

#[derive(Debug, Clone)]
pub struct AltTabPreviewSlot {
    pub group_index: usize,
    pub window_index: usize,
    pub hwnd: HwndKey,
    pub card_rect: RectF,
}

#[derive(Debug, Clone, Default)]
pub struct AltTabLayout {
    pub hud_panel: RectF,
    pub icon_tiles: Vec<AltTabIconSlot>,
    pub preview_panel: Option<RectF>,
    pub preview_cards: Vec<AltTabPreviewSlot>,
}

#[derive(Debug, Clone)]
pub struct MissionCardSlot {
    pub group_index: usize,
    pub window_index: usize,
    pub hwnd: HwndKey,
    pub rect: RectF,
    pub z_index: i32,
    pub dim: f32,
    pub elevation: f32,
}

#[derive(Debug, Clone)]
pub struct MissionBadgeSlot {
    pub group_index: usize,
    pub icon_rect: RectF,
    pub label_center: PointF,
    pub is_expanded: bool,
}

#[derive(Debug, Clone, Default)]
pub struct MissionControlLayout {
    pub cards: Vec<MissionCardSlot>,
    pub badges: Vec<MissionBadgeSlot>,
}

#[inline]
fn window_aspect(rect: RectPx) -> f32 {
    if rect.is_valid() {
        (rect.width() as f32 / rect.height() as f32).clamp(MIN_ASPECT, MAX_ASPECT)
    } else {
        DEFAULT_ASPECT
    }
}

#[inline]
fn fit_aspect_box(aspect: f32, max_w: f32, max_h: f32) -> (f32, f32) {
    if max_h <= 0.0 || max_w <= 0.0 {
        return (1.0, 1.0);
    }
    if max_w / max_h > aspect {
        let h = max_h;
        (h * aspect, h)
    } else {
        let w = max_w;
        (w, w / aspect)
    }
}

#[inline]
fn clamp_rect_to_bounds(r: RectF, min_x: f32, min_y: f32, max_x: f32, max_y: f32) -> RectF {
    let avail_w = (max_x - min_x).max(1.0);
    let avail_h = (max_y - min_y).max(1.0);
    let w = r.w.min(avail_w).max(1.0);
    let h = r.h.min(avail_h).max(1.0);
    let x = r.x.clamp(min_x, (max_x - w).max(min_x));
    let y = r.y.clamp(min_y, (max_y - h).max(min_y));
    RectF::new(x, y, w, h)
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

pub fn compute_alt_tab_layout(
    groups: &[AppGroup],
    monitor: &MonitorInfo,
    cfg: &AltTabConfig,
    hovered_group: Option<usize>,
) -> AltTabLayout {
    let bounds = active_bounds(monitor);
    if groups.is_empty() || !bounds.is_valid() {
        return AltTabLayout::default();
    }

    let screen_w = bounds.width() as f32;
    let screen_h = bounds.height() as f32;

    let mut icon_size = monitor.dp(cfg.icon_size_dp).max(16.0);
    let mut spacing = monitor.dp(cfg.icon_spacing_dp).max(2.0);
    let mut tile_pad_x = icon_size * 0.20;
    let mut tile_pad_top = monitor.dp(10.0);
    let mut tile_pad_bottom = monitor.dp(12.0);
    let mut hud_pad_x = monitor.dp(22.0);
    let mut hud_pad_top = monitor.dp(14.0);
    let mut hud_pad_bottom = if cfg.show_app_label {
        monitor.dp(40.0)
    } else {
        monitor.dp(18.0)
    };

    let mut tile_w = icon_size + tile_pad_x * 2.0;
    let mut tile_h = tile_pad_top + icon_size + tile_pad_bottom;

    let n = groups.len();
    let raw_hud_w = n as f32 * tile_w + n.saturating_sub(1) as f32 * spacing + hud_pad_x * 2.0;
    let max_hud_w = (screen_w * 0.88).max(40.0);
    let max_hud_h = (screen_h * 0.36).max(40.0);
    let raw_hud_h = tile_h + hud_pad_top + hud_pad_bottom;

    let scale_w = if raw_hud_w > max_hud_w {
        max_hud_w / raw_hud_w
    } else {
        1.0
    };
    let scale_h = if raw_hud_h > max_hud_h {
        max_hud_h / raw_hud_h
    } else {
        1.0
    };
    let hud_scale = scale_w.min(scale_h);

    if hud_scale < 1.0 {
        icon_size *= hud_scale;
        spacing *= hud_scale;
        tile_pad_x *= hud_scale;
        tile_pad_top *= hud_scale;
        tile_pad_bottom *= hud_scale;
        hud_pad_x *= hud_scale;
        hud_pad_top *= hud_scale;
        hud_pad_bottom *= hud_scale;
        tile_w = icon_size + tile_pad_x * 2.0;
        tile_h = tile_pad_top + icon_size + tile_pad_bottom;
    }

    let hud_w = n as f32 * tile_w + n.saturating_sub(1) as f32 * spacing + hud_pad_x * 2.0;
    let hud_h = tile_h + hud_pad_top + hud_pad_bottom;

    let margin = monitor.dp(16.0).min(screen_w * 0.04).min(screen_h * 0.04);
    let hud_panel = clamp_rect_to_bounds(
        RectF::from_center(screen_w * 0.5, screen_h * 0.52, hud_w, hud_h),
        margin,
        margin,
        screen_w - margin,
        screen_h - margin,
    );

    let mut icon_tiles = Vec::with_capacity(n);
    for gi in 0..n {
        let tx = hud_panel.x + hud_pad_x + gi as f32 * (tile_w + spacing);
        let ty = hud_panel.y + hud_pad_top;
        let tile_rect = RectF::new(tx, ty, tile_w, tile_h);
        let ix = tx + (tile_w - icon_size) * 0.5;
        let iy = ty + tile_pad_top;
        let icon_rect = RectF::new(ix, iy, icon_size, icon_size);
        icon_tiles.push(AltTabIconSlot {
            group_index: gi,
            tile_rect,
            icon_rect,
        });
    }

    let mut preview_panel = None;
    let mut preview_cards = Vec::new();

    if let Some(gi) = hovered_group {
        if let Some(group) = groups.get(gi) {
            if !group.windows.is_empty() {
                let anchor_cx = icon_tiles[gi].tile_rect.center().x;
                let (panel_rect, cards) = compute_alt_tab_preview(
                    gi,
                    &group.windows,
                    monitor,
                    cfg,
                    hud_panel,
                    anchor_cx,
                    margin,
                );
                preview_panel = Some(panel_rect);
                preview_cards = cards;
            }
        }
    }

    AltTabLayout {
        hud_panel,
        icon_tiles,
        preview_panel,
        preview_cards,
    }
}

fn compute_alt_tab_preview(
    group_index: usize,
    windows: &[WindowEntry],
    monitor: &MonitorInfo,
    cfg: &AltTabConfig,
    hud_panel: RectF,
    anchor_cx: f32,
    margin: f32,
) -> (RectF, Vec<AltTabPreviewSlot>) {
    let screen_w = active_bounds(monitor).width() as f32;
    let gap = monitor.dp(14.0).min((hud_panel.y - margin) * 0.15).max(4.0);
    let max_panel_w = (screen_w - margin * 2.0).max(40.0);
    let max_panel_h = (hud_panel.y - gap - margin).max(40.0);

    let max_card_w = monitor.dp(cfg.preview_card_max_width_dp);
    let max_card_h = monitor.dp(cfg.preview_card_max_height_dp);
    let base_pad_x = monitor.dp(16.0);
    let base_pad_y = monitor.dp(16.0);
    let base_gap_x = monitor.dp(14.0);
    let base_gap_y = monitor.dp(24.0);

    let raw_sizes: Vec<(f32, f32)> = windows
        .iter()
        .map(|w| fit_aspect_box(window_aspect(w.rect), max_card_w, max_card_h))
        .collect();

    let rows: Vec<std::ops::Range<usize>> = if windows.len() <= 5 {
        vec![0..windows.len()]
    } else {
        let top_count = windows.len().div_ceil(2);
        vec![0..top_count, top_count..windows.len()]
    };

    let row_metrics = |scale: f32| -> (Vec<(f32, f32)>, f32, f32) {
        let px = base_pad_x * scale;
        let py = base_pad_y * scale;
        let gx = base_gap_x * scale;
        let gy = base_gap_y * scale;
        let mut metrics = Vec::with_capacity(rows.len());
        let mut max_rw = 0.0f32;
        let mut total_rh = 0.0f32;
        for (ri, range) in rows.iter().enumerate() {
            let count = range.end - range.start;
            let mut rw = count.saturating_sub(1) as f32 * gx;
            let mut rh = 0.0f32;
            for idx in range.clone() {
                let (cw, ch) = raw_sizes[idx];
                rw += cw * scale;
                rh = rh.max(ch * scale);
            }
            max_rw = max_rw.max(rw);
            total_rh += rh;
            if ri > 0 {
                total_rh += gy;
            }
            metrics.push((rw, rh));
        }
        (metrics, max_rw + px * 2.0, total_rh + py * 2.0)
    };

    let (_, raw_w, raw_h) = row_metrics(1.0);
    let scale = (max_panel_w / raw_w).min(max_panel_h / raw_h).min(1.0);

    let panel_pad_y = base_pad_y * scale;
    let card_gap_x = base_gap_x * scale;
    let card_gap_y = base_gap_y * scale;

    let (metrics, panel_w, panel_h) = row_metrics(scale);
    let panel_x = (anchor_cx - panel_w * 0.5).clamp(margin, (screen_w - margin - panel_w).max(margin));
    let panel_y = (hud_panel.y - gap - panel_h).clamp(margin, (hud_panel.y - gap - panel_h).max(margin));
    let panel_rect = RectF::new(panel_x, panel_y, panel_w, panel_h);

    let mut cards = Vec::with_capacity(windows.len());
    let mut cur_y = panel_rect.y + panel_pad_y;

    for (ri, range) in rows.iter().enumerate() {
        let (row_w, row_h) = metrics[ri];
        let mut cur_x = panel_rect.x + (panel_rect.w - row_w) * 0.5;
        for wi in range.clone() {
            let (cw, ch) = raw_sizes[wi];
            let w = cw * scale;
            let h = ch * scale;
            let card_y = cur_y + (row_h - h) * 0.5;
            cards.push(AltTabPreviewSlot {
                group_index,
                window_index: wi,
                hwnd: windows[wi].hwnd,
                card_rect: RectF::new(cur_x, card_y, w, h),
            });
            cur_x += w + card_gap_x;
        }
        cur_y += row_h + card_gap_y;
    }

    (panel_rect, cards)
}

#[derive(Debug, Clone, Copy)]
struct ClusterMeta {
    base_w: f32,
    base_h: f32,
    orig_w_px: f32,
    prominence: f32,
    anchor_x: f32,
    anchor_y: f32,
    is_stackable: bool,
    k_max: f32,
}

#[derive(Debug, Clone, Copy)]
struct PlacedCluster {
    card_x: f32,
    card_y: f32,
    w: f32,
    h: f32,
    peek_left: f32,
    peek_right: f32,
    peek_top: f32,
    peek_bottom: f32,
    eff_ox_step: f32,
    eff_oy_step: f32,
}

impl PlacedCluster {
    #[inline]
    fn card_rect(&self) -> RectF {
        RectF::new(self.card_x, self.card_y, self.w, self.h)
    }

    #[inline]
    fn visual_bounds(&self, badge_extra_h: f32) -> RectF {
        let extra_bottom = self.peek_bottom.max(badge_extra_h);
        RectF::new(
            self.card_x - self.peek_left,
            self.card_y - self.peek_top,
            self.w + self.peek_left + self.peek_right,
            self.h + self.peek_top + extra_bottom,
        )
    }
}

pub fn compute_mission_control_layout(
    groups: &[AppGroup],
    monitor: &MonitorInfo,
    cfg: &MissionControlConfig,
    expanded_group: Option<usize>,
) -> MissionControlLayout {
    let bounds = active_bounds(monitor);
    if groups.is_empty() || !bounds.is_valid() {
        return MissionControlLayout::default();
    }

    let screen_w = bounds.width() as f32;
    let screen_h = bounds.height() as f32;

    let margin_x = screen_w * 0.028;
    let margin_top = screen_h * 0.032;
    let margin_bottom = screen_h * 0.052;

    let safe_x = margin_x;
    let safe_y = margin_top;
    let safe_w = (screen_w - margin_x * 2.0).max(40.0);
    let safe_h = (screen_h - margin_top - margin_bottom).max(40.0);
    let safe_cx = safe_x + safe_w * 0.5;
    let safe_cy = safe_y + safe_h * 0.5;

    let icon_size = monitor.dp(28.0).min(safe_h * 0.22).max(12.0);
    let icon_gap = monitor.dp(6.0);
    let badge_extra_h = monitor.dp(36.0).max(icon_size + icon_gap + monitor.dp(2.0));
    let gap = monitor.dp(18.0);
    let min_sep = monitor.dp(14.0);

    let min_dim = monitor.dp(160.0).min(safe_w * 0.45).min(safe_h * 0.45);
    let max_base_w = safe_w * 0.78;
    let max_base_h = safe_h * 0.78;
    let screen_area = (screen_w * screen_h).max(1.0);
    let n_groups = groups.len();

    let mut metas = Vec::with_capacity(n_groups);
    let mut total_base_area = 0.0f32;

    for (gi, group) in groups.iter().enumerate() {
        let (orig_w_px, raw_area, ar, win_cx, win_cy) = if let Some(w) = group.windows.first() {
            if w.rect.is_valid() {
                let ow = w.rect.width() as f32;
                let oh = w.rect.height() as f32;
                let ar = (ow / oh.max(1.0)).clamp(0.55, 2.25);
                let area = (ow * oh).max(320.0 * 260.0);
                let local = to_bounds_local_rect(w.rect, bounds);
                let c = local.center();
                (
                    ow.max(1.0),
                    area,
                    ar,
                    c.x.clamp(safe_x, safe_x + safe_w),
                    c.y.clamp(safe_y, safe_y + safe_h),
                )
            } else {
                let rw = (screen_w * 0.60).max(320.0_f32.min(screen_w));
                let rh = (screen_h * 0.60).max(260.0_f32.min(screen_h));
                (
                    rw,
                    rw * rh,
                    (rw / rh.max(1.0)).clamp(0.55, 2.25),
                    safe_cx,
                    safe_cy,
                )
            }
        } else {
            let rw = screen_w * 0.5;
            let rh = screen_h * 0.5;
            (
                rw,
                rw * rh,
                (rw / rh.max(1.0)).clamp(0.55, 2.25),
                safe_cx,
                safe_cy,
            )
        };

        let size_weight = (raw_area / screen_area).clamp(0.06, 1.0).powf(0.32);
        let prominence = 1.0 + 0.14 * (1.0 - gi as f32 / n_groups.max(1) as f32);

        let mut base_h = safe_h * size_weight * prominence / ar.sqrt().max(0.75);
        let mut base_w = base_h * ar;

        if base_w < min_dim || base_h < min_dim {
            let up = (min_dim / base_w.max(1.0))
                .max(min_dim / base_h.max(1.0))
                .max(1.0);
            base_w *= up;
            base_h *= up;
        }
        if base_w > max_base_w || base_h > max_base_h {
            let down = (max_base_w / base_w.max(1.0))
                .min(max_base_h / base_h.max(1.0))
                .min(1.0);
            base_w *= down;
            base_h *= down;
        }

        // Golden-angle spiral offset separates windows sharing the same desktop center (e.g. maximized).
        let angle = (gi as f32) * 2.3999632;
        let radius = (gi as f32).sqrt() * monitor.dp(42.0);
        let anchor_x = (win_cx + angle.cos() * radius).clamp(safe_x, safe_x + safe_w);
        let anchor_y = (win_cy + angle.sin() * radius).clamp(safe_y, safe_y + safe_h);

        let is_stackable =
            cfg.group_by_app && group.windows.len() >= cfg.stack_min_windows.max(2);
        let k_max = if is_stackable {
            group.windows.len().saturating_sub(1).min(4) as f32
        } else {
            0.0
        };

        total_base_area += base_w * base_h;
        metas.push(ClusterMeta {
            base_w,
            base_h,
            orig_w_px,
            prominence,
            anchor_x,
            anchor_y,
            is_stackable,
            k_max,
        });
    }

    let mut scale = ((0.78 * safe_w * safe_h) / total_base_area.max(1.0))
        .sqrt()
        .clamp(0.30, 0.92);
    if metas.len() == 1 {
        let m0 = metas[0];
        let native_cap = m0.orig_w_px.max(monitor.dp(320.0));
        let cap = ((safe_w * 0.76).min(native_cap) / m0.base_w.max(1.0))
            .min((safe_h * 0.76) / m0.base_h.max(1.0))
            .min(0.92);
        scale = scale.min(cap);
    }

    let raw_ox_step = monitor.dp(cfg.stack_offset_x_dp);
    let raw_oy_step = monitor.dp(cfg.stack_offset_y_dp);

    // Phase 1: Snug high-coverage magnetic packing with guaranteed 0px overlap.
    let mut placed = Vec::new();
    for _step in 0..16 {
        let candidate = relax_magnetic_clusters(
            &metas,
            scale,
            safe_x,
            safe_y,
            safe_w,
            safe_h,
            badge_extra_h,
            gap,
            raw_ox_step,
            raw_oy_step,
        );

        let is_clean = verify_magnetic_layout(
            &candidate,
            safe_x,
            safe_y,
            safe_w,
            safe_h,
            badge_extra_h,
            min_sep,
        );
        placed = candidate;
        if is_clean {
            break;
        }
        scale *= 0.92;
    }

    // Phase 2: Per-window independent aspect-preserving inflate-to-fill.
    inflate_magnetic_clusters(
        &mut placed,
        &metas,
        monitor,
        safe_x,
        safe_y,
        safe_w,
        safe_h,
        badge_extra_h,
        min_sep,
        raw_ox_step,
        raw_oy_step,
    );

    // Center the combined bounding box inside the screen safe area while preserving all relative offsets.
    if !placed.is_empty() {
        let mut min_x = f32::INFINITY;
        let mut min_y = f32::INFINITY;
        let mut max_x = f32::NEG_INFINITY;
        let mut max_y = f32::NEG_INFINITY;
        for p in &placed {
            let vb = p.visual_bounds(badge_extra_h);
            min_x = min_x.min(vb.x);
            min_y = min_y.min(vb.y);
            max_x = max_x.max(vb.right());
            max_y = max_y.max(vb.bottom());
        }
        let bbox_cx = (min_x + max_x) * 0.5;
        let bbox_cy = (min_y + max_y) * 0.5;
        let min_shift_x = safe_x - min_x;
        let max_shift_x = (safe_x + safe_w) - max_x;
        let min_shift_y = safe_y - min_y;
        let max_shift_y = (safe_y + safe_h) - max_y;
        let shift_x = if min_shift_x <= max_shift_x {
            (safe_cx - bbox_cx).clamp(min_shift_x, max_shift_x)
        } else {
            (min_shift_x + max_shift_x) * 0.5
        };
        let shift_y = if min_shift_y <= max_shift_y {
            (safe_cy - bbox_cy).clamp(min_shift_y, max_shift_y)
        } else {
            (min_shift_y + max_shift_y) * 0.5
        };
        for p in &mut placed {
            p.card_x += shift_x;
            p.card_y += shift_y;
        }
    }

    let stack_bound_min_x = safe_x * 0.5;
    let stack_bound_max_x = screen_w - safe_x * 0.5;
    let stack_bound_min_y = safe_y * 0.5;
    let stack_bound_max_y = screen_h - margin_bottom * 0.5;

    let mut cards = Vec::new();
    let mut badges = Vec::with_capacity(groups.len());
    let other_expanded = expanded_group.is_some();

    for (gi, (group, p)) in groups.iter().zip(placed.iter()).enumerate() {
        let slot_rect = p.card_rect();
        let is_this_expanded = expanded_group == Some(gi);
        let is_stackable = metas[gi].is_stackable;

        if is_this_expanded && group.windows.len() > 1 {
            let fan_rects = compute_fan_out_rects(
                &group.windows,
                slot_rect.center(),
                slot_rect.h,
                monitor,
                safe_x,
                safe_y,
                safe_w,
                safe_h,
            );
            let total = group.windows.len();
            for (wi, (win, fan_rect)) in
                group.windows.iter().zip(fan_rects.into_iter()).enumerate()
            {
                cards.push(MissionCardSlot {
                    group_index: gi,
                    window_index: wi,
                    hwnd: win.hwnd,
                    rect: fan_rect,
                    z_index: 100 + (total - wi) as i32,
                    dim: 0.0,
                    elevation: 1.0,
                });
            }
        } else if is_stackable {
            let bg_dim = if other_expanded { 0.25 } else { 0.0 };
            let ox_step = p.eff_ox_step;
            let oy_step = p.eff_oy_step;

            for (wi, win) in group.windows.iter().enumerate() {
                if wi == 0 {
                    cards.push(MissionCardSlot {
                        group_index: gi,
                        window_index: 0,
                        hwnd: win.hwnd,
                        rect: slot_rect,
                        z_index: 20,
                        dim: bg_dim,
                        elevation: 0.85,
                    });
                } else {
                    let k = wi.min(4);
                    let kf = k as f32;
                    let card_scale = 1.0 - 0.035 * kf;
                    let scaled = slot_rect.scale_about_center(card_scale);
                    let shrink_x = (slot_rect.w - scaled.w) * 0.5;
                    let shrink_y = (slot_rect.h - scaled.h) * 0.5;
                    let dx = if ox_step >= 0.0 {
                        shrink_x + kf * ox_step
                    } else {
                        -shrink_x + kf * ox_step
                    };
                    let dy = if oy_step <= 0.0 {
                        -shrink_y + kf * oy_step
                    } else {
                        shrink_y + kf * oy_step
                    };
                    let offset_rect =
                        RectF::new(scaled.x + dx, scaled.y + dy, scaled.w, scaled.h);
                    let clamped = clamp_rect_to_bounds(
                        offset_rect,
                        stack_bound_min_x,
                        stack_bound_min_y,
                        stack_bound_max_x,
                        stack_bound_max_y,
                    );
                    let stack_dim = (0.14 * kf).min(0.45).max(bg_dim);
                    let elevation = (0.7 - 0.15 * kf).max(0.2);
                    cards.push(MissionCardSlot {
                        group_index: gi,
                        window_index: wi,
                        hwnd: win.hwnd,
                        rect: clamped,
                        z_index: 20 - wi as i32,
                        dim: stack_dim,
                        elevation,
                    });
                }
            }
        } else {
            let bg_dim = if other_expanded && !is_this_expanded {
                0.25
            } else {
                0.0
            };
            for (wi, win) in group.windows.iter().enumerate() {
                let k = wi.min(4) as f32;
                let rect = if wi == 0 {
                    slot_rect
                } else {
                    clamp_rect_to_bounds(
                        slot_rect.scale_about_center(1.0 - 0.05 * k),
                        stack_bound_min_x,
                        stack_bound_min_y,
                        stack_bound_max_x,
                        stack_bound_max_y,
                    )
                };
                cards.push(MissionCardSlot {
                    group_index: gi,
                    window_index: wi,
                    hwnd: win.hwnd,
                    rect,
                    z_index: 20 - wi as i32,
                    dim: if wi == 0 {
                        bg_dim
                    } else {
                        (0.14 * k).min(0.45).max(bg_dim)
                    },
                    elevation: if wi == 0 {
                        0.85
                    } else {
                        (0.7 - 0.15 * k).max(0.2)
                    },
                });
            }
        }

        let icon_x = (slot_rect.center().x - icon_size * 0.5)
            .clamp(0.0, (screen_w - icon_size).max(0.0));
        let icon_y = (slot_rect.bottom() + icon_gap)
            .clamp(0.0, (screen_h - icon_size).max(0.0));
        let icon_rect = RectF::new(icon_x, icon_y, icon_size, icon_size);
        let label_center = slot_rect.center();

        badges.push(MissionBadgeSlot {
            group_index: gi,
            icon_rect,
            label_center,
            is_expanded: is_this_expanded,
        });
    }

    MissionControlLayout { cards, badges }
}

#[allow(clippy::too_many_arguments)]
fn relax_magnetic_clusters(
    metas: &[ClusterMeta],
    scale: f32,
    safe_x: f32,
    safe_y: f32,
    safe_w: f32,
    safe_h: f32,
    badge_extra_h: f32,
    gap: f32,
    raw_ox_step: f32,
    raw_oy_step: f32,
) -> Vec<PlacedCluster> {
    let n = metas.len();
    let step_scale = scale.clamp(0.55, 1.0);
    let eff_ox_step = raw_ox_step * step_scale;
    let eff_oy_step = raw_oy_step * step_scale;

    let mut w = Vec::with_capacity(n);
    let mut h = Vec::with_capacity(n);
    let mut peek_l = Vec::with_capacity(n);
    let mut peek_r = Vec::with_capacity(n);
    let mut peek_t = Vec::with_capacity(n);
    let mut peek_b = Vec::with_capacity(n);
    let mut env_w = Vec::with_capacity(n);
    let mut env_h = Vec::with_capacity(n);
    let mut cx = Vec::with_capacity(n);
    let mut cy = Vec::with_capacity(n);

    for m in metas {
        let cw = (m.base_w * scale).max(16.0);
        let ch = (m.base_h * scale).max(16.0);
        let pl = if m.is_stackable && eff_ox_step < 0.0 {
            m.k_max * (-eff_ox_step)
        } else {
            0.0
        };
        let pr = if m.is_stackable && eff_ox_step > 0.0 {
            m.k_max * eff_ox_step
        } else {
            0.0
        };
        let pt = if m.is_stackable && eff_oy_step < 0.0 {
            m.k_max * (-eff_oy_step)
        } else {
            0.0
        };
        let pb = if m.is_stackable && eff_oy_step > 0.0 {
            m.k_max * eff_oy_step
        } else {
            0.0
        };
        let ew = cw + pl + pr + gap;
        let eh = ch + pt + pb.max(badge_extra_h) + gap;

        w.push(cw);
        h.push(ch);
        peek_l.push(pl);
        peek_r.push(pr);
        peek_t.push(pt);
        peek_b.push(pb);
        env_w.push(ew);
        env_h.push(eh);

        // Anchor envelope center so card center sits near m.anchor_x/y.
        let half_ew = ew * 0.5;
        let half_eh = eh * 0.5;
        let min_cx = safe_x + half_ew;
        let max_cx = (safe_x + safe_w - half_ew).max(min_cx);
        let min_cy = safe_y + half_eh;
        let max_cy = (safe_y + safe_h - half_eh).max(min_cy);
        cx.push(m.anchor_x.clamp(min_cx, max_cx));
        cy.push(m.anchor_y.clamp(min_cy, max_cy));
    }

    let safe_cx = safe_x + safe_w * 0.5;
    let safe_cy = safe_y + safe_h * 0.5;

    let clamp_center = |i: usize, cx_v: f32, cy_v: f32| -> (f32, f32) {
        let half_ew = env_w[i] * 0.5;
        let half_eh = env_h[i] * 0.5;
        let min_cx = safe_x + half_ew;
        let max_cx = safe_x + safe_w - half_ew;
        let min_cy = safe_y + half_eh;
        let max_cy = safe_y + safe_h - half_eh;
        let clamped_x = if min_cx <= max_cx {
            cx_v.clamp(min_cx, max_cx)
        } else {
            safe_cx
        };
        let clamped_y = if min_cy <= max_cy {
            cy_v.clamp(min_cy, max_cy)
        } else {
            safe_cy
        };
        (clamped_x, clamped_y)
    };

    for iter in 0..80 {
        // Gentle magnetic pull toward each window's desktop anchor and screen center,
        // fading out before the final polish passes so hard collisions settle cleanly.
        if iter < 65 {
            let fade = if iter < 50 {
                1.0
            } else {
                (65 - iter) as f32 / 15.0
            };
            let pull_center = 0.075 * fade;
            let pull_anchor = 0.030 * fade;
            for i in 0..n {
                cx[i] += (safe_cx - cx[i]) * pull_center
                    + (metas[i].anchor_x - cx[i]) * pull_anchor;
                cy[i] += (safe_cy - cy[i]) * pull_center
                    + (metas[i].anchor_y - cy[i]) * pull_anchor;
            }
        }

        let sub_passes = if iter >= 65 { 3 } else { 1 };
        for _ in 0..sub_passes {
            for i in 0..n {
                for j in (i + 1)..n {
                    let dx = cx[j] - cx[i];
                    let dy = cy[j] - cy[i];
                    let min_sep_x = (env_w[i] + env_w[j]) * 0.5;
                    let min_sep_y = (env_h[i] + env_h[j]) * 0.5;
                    let ox = min_sep_x - dx.abs();
                    let oy = min_sep_y - dy.abs();

                    if ox > 0.0 && oy > 0.0 {
                        let area_i = env_w[i] * env_h[i];
                        let area_j = env_w[j] * env_h[j];
                        let share_i = area_j / (area_i + area_j).max(1.0);
                        let share_j = 1.0 - share_i;

                        let tie_angle = ((i * 7 + j * 13) as f32) * 2.3999632;
                        let dir_x = if dx.abs() > 1e-3 {
                            dx.signum()
                        } else if tie_angle.cos() >= 0.0 {
                            1.0
                        } else {
                            -1.0
                        };
                        let dir_y = if dy.abs() > 1e-3 {
                            dy.signum()
                        } else if tie_angle.sin() >= 0.0 {
                            1.0
                        } else {
                            -1.0
                        };

                        if ox < oy {
                            let new_xi = cx[i] - dir_x * ox * share_i;
                            let new_xj = cx[j] + dir_x * ox * share_j;
                            let (cxi, cyi) = clamp_center(i, new_xi, cy[i]);
                            let (cxj, cyj) = clamp_center(j, new_xj, cy[j]);
                            cx[i] = cxi;
                            cy[i] = cyi;
                            cx[j] = cxj;
                            cy[j] = cyj;

                            // If horizontal separation was blocked by safe-area walls, resolve vertically.
                            let rem_ox = min_sep_x - (cx[j] - cx[i]).abs();
                            let rem_oy = min_sep_y - (cy[j] - cy[i]).abs();
                            if rem_ox > 0.5 && rem_oy > 0.5 {
                                let (cxi2, cyi2) =
                                    clamp_center(i, cx[i], cy[i] - dir_y * rem_oy * share_i);
                                let (cxj2, cyj2) =
                                    clamp_center(j, cx[j], cy[j] + dir_y * rem_oy * share_j);
                                cx[i] = cxi2;
                                cy[i] = cyi2;
                                cx[j] = cxj2;
                                cy[j] = cyj2;
                            }
                        } else {
                            let new_yi = cy[i] - dir_y * oy * share_i;
                            let new_yj = cy[j] + dir_y * oy * share_j;
                            let (cxi, cyi) = clamp_center(i, cx[i], new_yi);
                            let (cxj, cyj) = clamp_center(j, cx[j], new_yj);
                            cx[i] = cxi;
                            cy[i] = cyi;
                            cx[j] = cxj;
                            cy[j] = cyj;

                            // If vertical separation was blocked by safe-area walls, resolve horizontally.
                            let rem_ox = min_sep_x - (cx[j] - cx[i]).abs();
                            let rem_oy = min_sep_y - (cy[j] - cy[i]).abs();
                            if rem_ox > 0.5 && rem_oy > 0.5 {
                                let (cxi2, cyi2) =
                                    clamp_center(i, cx[i] - dir_x * rem_ox * share_i, cy[i]);
                                let (cxj2, cyj2) =
                                    clamp_center(j, cx[j] + dir_x * rem_ox * share_j, cy[j]);
                                cx[i] = cxi2;
                                cy[i] = cyi2;
                                cx[j] = cxj2;
                                cy[j] = cyj2;
                            }
                        }
                    }
                }
            }

            for i in 0..n {
                let (cxi, cyi) = clamp_center(i, cx[i], cy[i]);
                cx[i] = cxi;
                cy[i] = cyi;
            }
        }
    }

    (0..n)
        .map(|i| {
            let env_x = cx[i] - env_w[i] * 0.5;
            let env_y = cy[i] - env_h[i] * 0.5;
            PlacedCluster {
                card_x: env_x + gap * 0.5 + peek_l[i],
                card_y: env_y + gap * 0.5 + peek_t[i],
                w: w[i],
                h: h[i],
                peek_left: peek_l[i],
                peek_right: peek_r[i],
                peek_top: peek_t[i],
                peek_bottom: peek_b[i],
                eff_ox_step,
                eff_oy_step,
            }
        })
        .collect()
}

fn verify_magnetic_layout(
    placed: &[PlacedCluster],
    safe_x: f32,
    safe_y: f32,
    safe_w: f32,
    safe_h: f32,
    badge_extra_h: f32,
    min_sep: f32,
) -> bool {
    let eps = 0.5;
    for p in placed {
        let vb = p.visual_bounds(badge_extra_h);
        if vb.x < safe_x - eps
            || vb.y < safe_y - eps
            || vb.right() > safe_x + safe_w + eps
            || vb.bottom() > safe_y + safe_h + eps
        {
            return false;
        }
    }

    for i in 0..placed.len() {
        let a = placed[i].visual_bounds(badge_extra_h);
        for b_cluster in placed.iter().skip(i + 1) {
            let b = b_cluster.visual_bounds(badge_extra_h);
            let sep_x = a.x.max(b.x) - a.right().min(b.right());
            let sep_y = a.y.max(b.y) - a.bottom().min(b.bottom());
            if sep_x < min_sep - eps && sep_y < min_sep - eps {
                return false;
            }
        }
    }
    true
}

#[inline]
fn build_cluster_with_size(
    meta: &ClusterMeta,
    card_cx: f32,
    card_cy: f32,
    w: f32,
    h: f32,
    raw_ox_step: f32,
    raw_oy_step: f32,
) -> PlacedCluster {
    let step_scale = (w / meta.base_w.max(1.0)).clamp(0.55, 1.0);
    let eff_ox_step = raw_ox_step * step_scale;
    let eff_oy_step = raw_oy_step * step_scale;
    let peek_left = if meta.is_stackable && eff_ox_step < 0.0 {
        meta.k_max * (-eff_ox_step)
    } else {
        0.0
    };
    let peek_right = if meta.is_stackable && eff_ox_step > 0.0 {
        meta.k_max * eff_ox_step
    } else {
        0.0
    };
    let peek_top = if meta.is_stackable && eff_oy_step < 0.0 {
        meta.k_max * (-eff_oy_step)
    } else {
        0.0
    };
    let peek_bottom = if meta.is_stackable && eff_oy_step > 0.0 {
        meta.k_max * eff_oy_step
    } else {
        0.0
    };
    PlacedCluster {
        card_x: card_cx - w * 0.5,
        card_y: card_cy - h * 0.5,
        w,
        h,
        peek_left,
        peek_right,
        peek_top,
        peek_bottom,
        eff_ox_step,
        eff_oy_step,
    }
}

#[inline]
fn clamp_cluster_to_safe(
    mut cand: PlacedCluster,
    safe_x: f32,
    safe_y: f32,
    safe_w: f32,
    safe_h: f32,
    badge_extra_h: f32,
) -> Option<PlacedCluster> {
    let vb = cand.visual_bounds(badge_extra_h);
    if vb.w > safe_w + 0.01 || vb.h > safe_h + 0.01 {
        return None;
    }
    if vb.x < safe_x {
        cand.card_x += safe_x - vb.x;
    } else if vb.right() > safe_x + safe_w {
        cand.card_x -= vb.right() - (safe_x + safe_w);
    }
    if vb.y < safe_y {
        cand.card_y += safe_y - vb.y;
    } else if vb.bottom() > safe_y + safe_h {
        cand.card_y -= vb.bottom() - (safe_y + safe_h);
    }
    let vb2 = cand.visual_bounds(badge_extra_h);
    if vb2.x < safe_x - 0.1
        || vb2.y < safe_y - 0.1
        || vb2.right() > safe_x + safe_w + 0.1
        || vb2.bottom() > safe_y + safe_h + 0.1
    {
        return None;
    }
    Some(cand)
}

#[inline]
fn cluster_has_overlap(
    cand: &PlacedCluster,
    self_idx: usize,
    placed: &[PlacedCluster],
    badge_extra_h: f32,
    min_sep: f32,
) -> bool {
    let a = cand.visual_bounds(badge_extra_h);
    for (j, other) in placed.iter().enumerate() {
        if j == self_idx {
            continue;
        }
        let b = other.visual_bounds(badge_extra_h);
        let sep_x = a.x.max(b.x) - a.right().min(b.right());
        let sep_y = a.y.max(b.y) - a.bottom().min(b.bottom());
        if sep_x < min_sep && sep_y < min_sep {
            return true;
        }
    }
    false
}

#[allow(clippy::too_many_arguments)]
fn inflate_magnetic_clusters(
    placed: &mut [PlacedCluster],
    metas: &[ClusterMeta],
    monitor: &MonitorInfo,
    safe_x: f32,
    safe_y: f32,
    safe_w: f32,
    safe_h: f32,
    badge_extra_h: f32,
    min_sep: f32,
    raw_ox_step: f32,
    raw_oy_step: f32,
) {
    let n = placed.len();
    if n == 0 {
        return;
    }

    let native_floor = monitor.dp(320.0);
    let mut prominence_order: Vec<usize> = (0..n).collect();
    prominence_order.sort_by(|&a, &b| {
        let score_a = metas[a].prominence * metas[a].base_w * metas[a].base_h;
        let score_b = metas[b].prominence * metas[b].base_w * metas[b].base_h;
        score_b
            .partial_cmp(&score_a)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.cmp(&b))
    });

    for pass in 0..24 {
        let mut any_grown = false;
        let indices: Vec<usize> = if pass % 2 == 0 {
            prominence_order.clone()
        } else {
            prominence_order.iter().copied().rev().collect()
        };

        for i in indices {
            let cur = placed[i];
            let mut max_w = (safe_w * 0.78).min(metas[i].orig_w_px.max(native_floor));
            let mut max_h = safe_h * 0.78;
            if n == 1 {
                max_w = max_w.min(safe_w * 0.76);
                max_h = max_h.min(safe_h * 0.76);
            } else if n == 2 {
                max_w = max_w.min(safe_w * 0.48);
            }

            let max_factor = (max_w / cur.w.max(1.0)).min(max_h / cur.h.max(1.0));
            if max_factor <= 1.003 {
                continue;
            }
            let factor = 1.05_f32.min(max_factor);
            let new_w = cur.w * factor;
            let new_h = cur.h * factor;

            let card_cx = cur.card_x + cur.w * 0.5;
            let card_cy = cur.card_y + cur.h * 0.5;
            let raw_cand = build_cluster_with_size(
                &metas[i],
                card_cx,
                card_cy,
                new_w,
                new_h,
                raw_ox_step,
                raw_oy_step,
            );

            let Some(cand) =
                clamp_cluster_to_safe(raw_cand, safe_x, safe_y, safe_w, safe_h, badge_extra_h)
            else {
                continue;
            };

            if !cluster_has_overlap(&cand, i, placed, badge_extra_h, min_sep) {
                placed[i] = cand;
                any_grown = true;
                continue;
            }

            // Try a small 1-step slide away from overlapping neighbor(s).
            let a = cand.visual_bounds(badge_extra_h);
            let a_cx = a.x + a.w * 0.5;
            let a_cy = a.y + a.h * 0.5;
            let mut push_x = 0.0f32;
            let mut push_y = 0.0f32;

            for (j, other) in placed.iter().enumerate() {
                if j == i {
                    continue;
                }
                let b = other.visual_bounds(badge_extra_h);
                let sep_x = a.x.max(b.x) - a.right().min(b.right());
                let sep_y = a.y.max(b.y) - a.bottom().min(b.bottom());
                if sep_x < min_sep && sep_y < min_sep {
                    let ox = min_sep - sep_x;
                    let oy = min_sep - sep_y;
                    let dx = a_cx - (b.x + b.w * 0.5);
                    let dy = a_cy - (b.y + b.h * 0.5);
                    let sx = if dx.abs() > 1e-3 { dx.signum() } else { 1.0 };
                    let sy = if dy.abs() > 1e-3 { dy.signum() } else { 1.0 };
                    if ox < oy {
                        push_x += sx * (ox + 0.5);
                    } else {
                        push_y += sy * (oy + 0.5);
                    }
                }
            }

            if push_x.abs() > 0.01 || push_y.abs() > 0.01 {
                let mut slid_raw = cand;
                slid_raw.card_x += push_x;
                slid_raw.card_y += push_y;
                if let Some(slid) = clamp_cluster_to_safe(
                    slid_raw,
                    safe_x,
                    safe_y,
                    safe_w,
                    safe_h,
                    badge_extra_h,
                ) {
                    if !cluster_has_overlap(&slid, i, placed, badge_extra_h, min_sep) {
                        placed[i] = slid;
                        any_grown = true;
                    }
                }
            }
        }

        if !any_grown {
            break;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn compute_fan_out_rects(
    windows: &[WindowEntry],
    cluster_center: PointF,
    cluster_h: f32,
    monitor: &MonitorInfo,
    safe_x: f32,
    safe_y: f32,
    safe_w: f32,
    safe_h: f32,
) -> Vec<RectF> {
    let n = windows.len();
    if n == 0 {
        return Vec::new();
    }

    let aspects: Vec<f32> = windows.iter().map(|w| window_aspect(w.rect)).collect();
    let rows: Vec<std::ops::Range<usize>> = if n <= 4 {
        vec![0..n]
    } else if n <= 10 {
        let top = n.div_ceil(2);
        vec![0..top, top..n]
    } else {
        let num_rows = 3usize;
        let per_row = n.div_ceil(num_rows);
        (0..num_rows)
            .filter_map(|ri| {
                let s = ri * per_row;
                if s >= n {
                    None
                } else {
                    Some(s..(s + per_row).min(n))
                }
            })
            .collect()
    };

    let num_rows = rows.len();
    let base_card_h = if num_rows == 1 {
        (cluster_h * 0.94).min(safe_h * 0.44)
    } else {
        (cluster_h * 0.85).min((safe_h * 0.84) / num_rows as f32)
    }
    .max(24.0);

    let mut h_gap = monitor.dp(20.0);
    let mut v_gap = monitor.dp(22.0);
    let max_cols = rows.iter().map(|r| r.len()).max().unwrap_or(1);
    if max_cols > 1 {
        h_gap = h_gap.min((safe_w * 0.30) / (max_cols - 1) as f32);
    }
    if num_rows > 1 {
        v_gap = v_gap.min((safe_h * 0.25) / (num_rows - 1) as f32);
    }

    let mut card_h = base_card_h.min(
        ((safe_h - (num_rows.saturating_sub(1) as f32) * v_gap) / num_rows as f32).max(12.0),
    );
    for r in &rows {
        let ar_sum: f32 = r.clone().map(|i| aspects[i]).sum();
        let gaps = r.len().saturating_sub(1) as f32 * h_gap;
        let row_max_h = ((safe_w - gaps) / ar_sum.max(0.1)).max(12.0);
        card_h = card_h.min(row_max_h);
    }

    let row_widths: Vec<f32> = rows
        .iter()
        .map(|r| {
            let ar_sum: f32 = r.clone().map(|i| aspects[i]).sum();
            ar_sum * card_h + r.len().saturating_sub(1) as f32 * h_gap
        })
        .collect();

    let total_w = row_widths.iter().copied().fold(0.0f32, f32::max);
    let total_h = num_rows as f32 * card_h + num_rows.saturating_sub(1) as f32 * v_gap;

    let grid_x = (cluster_center.x - total_w * 0.5)
        .clamp(safe_x, (safe_x + safe_w - total_w).max(safe_x));
    let grid_y = (cluster_center.y - total_h * 0.5)
        .clamp(safe_y, (safe_y + safe_h - total_h).max(safe_y));

    let mut result = vec![RectF::default(); n];
    let mut cur_y = grid_y;
    for (ri, r) in rows.iter().enumerate() {
        let rw = row_widths[ri];
        let mut cur_x = grid_x + (total_w - rw) * 0.5;
        for wi in r.clone() {
            let cw = card_h * aspects[wi];
            result[wi] = clamp_rect_to_bounds(
                RectF::new(cur_x, cur_y, cw, card_h),
                safe_x,
                safe_y,
                safe_x + safe_w,
                safe_y + safe_h,
            );
            cur_x += cw + h_gap;
        }
        cur_y += card_h + v_gap;
    }

    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::AppId;

    fn test_monitor() -> MonitorInfo {
        MonitorInfo {
            rect: RectPx::new(0, 0, 1920, 1080),
            work_rect: RectPx::new(0, 0, 1920, 1040),
            width: 1920,
            height: 1080,
            dpi: 120,
            scale_factor: 1.25,
            refresh_hz: 180,
        }
    }

    fn make_win(id: isize, app: &str, rect: RectPx) -> WindowEntry {
        WindowEntry {
            hwnd: HwndKey(id),
            pid: id as u32,
            app_id: AppId::new(format!("exe:{app}")),
            app_name: app.to_string(),
            title: format!("{app} #{id}"),
            exe_path: None,
            aumid: None,
            rect,
            is_minimized: false,
            is_maximized: false,
            corner_radius_dp: 8.0,
            has_custom_shape: false,
            z_order: id as usize,
        }
    }

    fn make_group(id_base: isize, app: &str, rects: &[RectPx]) -> AppGroup {
        let windows: Vec<WindowEntry> = rects
            .iter()
            .enumerate()
            .map(|(i, &r)| make_win(id_base + i as isize, app, r))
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

    fn assert_inside_screen(r: RectF, m: &MonitorInfo, label: &str) {
        assert!(
            r.x >= -0.01
                && r.y >= -0.01
                && r.right() <= m.width as f32 + 0.01
                && r.bottom() <= m.height as f32 + 0.01
                && r.w > 0.0
                && r.h > 0.0,
            "{label} out of screen bounds: {r:?} for {}x{}",
            m.width,
            m.height
        );
    }

    fn rects_overlap(a: RectF, b: RectF) -> bool {
        a.x < b.right() - 0.5
            && a.right() > b.x + 0.5
            && a.y < b.bottom() - 0.5
            && a.bottom() > b.y + 0.5
    }

    #[test]
    fn mission_control_bounds_various_counts_and_extreme_aspects() {
        let m = test_monitor();
        let cfg = MissionControlConfig::default();
        let extreme_rects = [
            RectPx::new(0, 0, 3440, 700),  // ultra-wide -> clamped 2.2
            RectPx::new(0, 0, 400, 1400),  // ultra-tall -> clamped 0.65
            RectPx::new(100, 100, 1300, 900),
            RectPx::new(50, 50, 950, 750),
            RectPx::new(200, 100, 1800, 1000),
        ];

        for count in [1usize, 2, 5, 10, 15] {
            let groups: Vec<AppGroup> = (0..count)
                .map(|i| {
                    let r = extreme_rects[i % extreme_rects.len()];
                    make_group((i as isize + 1) * 10, &format!("App{i}"), &[r])
                })
                .collect();

            let layout = compute_mission_control_layout(&groups, &m, &cfg, None);
            assert_eq!(layout.cards.len(), count);
            assert_eq!(layout.badges.len(), count);

            for card in &layout.cards {
                assert_inside_screen(card.rect, &m, &format!("count={count} card"));
            }
            for badge in &layout.badges {
                assert_inside_screen(badge.icon_rect, &m, &format!("count={count} badge"));
                assert!(
                    badge.label_center.x >= 0.0
                        && badge.label_center.x <= m.width as f32
                        && badge.label_center.y >= 0.0
                        && badge.label_center.y <= m.height as f32,
                    "badge label_center out of bounds: {:?}",
                    badge.label_center
                );
            }
            for i in 0..layout.cards.len() {
                for j in (i + 1)..layout.cards.len() {
                    assert!(
                        !rects_overlap(layout.cards[i].rect, layout.cards[j].rect),
                        "cards overlapped at count={count}: {:?} vs {:?}",
                        layout.cards[i].rect,
                        layout.cards[j].rect
                    );
                }
            }
        }
    }

    #[test]
    fn mission_control_stacking_collapsed_vs_expanded() {
        let m = test_monitor();
        let cfg = MissionControlConfig::default();
        let rects = vec![
            RectPx::new(100, 100, 1100, 800),
            RectPx::new(150, 120, 1150, 820),
            RectPx::new(200, 140, 1200, 840),
            RectPx::new(250, 160, 1250, 860),
        ];
        let groups = vec![
            make_group(100, "Edge", &rects),
            make_group(200, "Code", &[RectPx::new(0, 0, 1200, 900)]),
        ];

        // Collapsed
        let collapsed = compute_mission_control_layout(&groups, &m, &cfg, None);
        assert_eq!(collapsed.cards.len(), 5);
        let edge_cards: Vec<&MissionCardSlot> =
            collapsed.cards.iter().filter(|c| c.group_index == 0).collect();
        assert_eq!(edge_cards.len(), 4);
        assert_eq!(edge_cards[0].z_index, 20);
        assert_eq!(edge_cards[0].dim, 0.0);
        assert!((edge_cards[0].elevation - 0.85).abs() < 1e-4);

        // Stepped offsets and descending z-index / scale
        for idx in 1..4 {
            assert!(edge_cards[idx].z_index < edge_cards[idx - 1].z_index);
            assert!(edge_cards[idx].dim > 0.0);
            assert!(edge_cards[idx].rect.w < edge_cards[idx - 1].rect.w);
            assert_inside_screen(edge_cards[idx].rect, &m, "collapsed stack card");
        }

        // Expanded group 0
        let expanded = compute_mission_control_layout(&groups, &m, &cfg, Some(0));
        let exp_edge: Vec<&MissionCardSlot> =
            expanded.cards.iter().filter(|c| c.group_index == 0).collect();
        assert_eq!(exp_edge.len(), 4);
        for (i, c) in exp_edge.iter().enumerate() {
            assert!(c.z_index > 100);
            assert_eq!(c.dim, 0.0);
            assert_eq!(c.elevation, 1.0);
            assert_inside_screen(c.rect, &m, "expanded card");
            for j in (i + 1)..exp_edge.len() {
                assert!(
                    !rects_overlap(c.rect, exp_edge[j].rect),
                    "expanded cards must not overlap: {:?} vs {:?}",
                    c.rect,
                    exp_edge[j].rect
                );
            }
        }

        // Background group dimmed and badge flagged expanded
        let bg_code = expanded.cards.iter().find(|c| c.group_index == 1).unwrap();
        assert!((bg_code.dim - 0.25).abs() < 1e-4);
        assert!(expanded.badges[0].is_expanded);
        assert!(!expanded.badges[1].is_expanded);
    }

    #[test]
    fn alt_tab_layout_scales_many_apps_and_places_preview_above_hud() {
        let m = test_monitor();
        let cfg = AltTabConfig::default();
        let groups: Vec<AppGroup> = (0..18)
            .map(|i| {
                let wins = if i == 4 {
                    vec![
                        RectPx::new(0, 0, 1200, 800),
                        RectPx::new(0, 0, 3000, 700),
                        RectPx::new(0, 0, 500, 1200),
                        RectPx::new(0, 0, 1000, 700),
                        RectPx::new(0, 0, 1000, 700),
                        RectPx::new(0, 0, 1000, 700),
                    ]
                } else {
                    vec![RectPx::new(0, 0, 1200, 800)]
                };
                make_group((i as isize + 1) * 100, &format!("App{i}"), &wins)
            })
            .collect();

        let layout = compute_alt_tab_layout(&groups, &m, &cfg, Some(4));
        assert!(layout.hud_panel.w <= m.width as f32 * 0.88 + 0.5);
        assert_inside_screen(layout.hud_panel, &m, "hud_panel");
        assert_eq!(layout.icon_tiles.len(), 18);
        for slot in &layout.icon_tiles {
            assert_inside_screen(slot.tile_rect, &m, "tile_rect");
            assert_inside_screen(slot.icon_rect, &m, "icon_rect");
        }

        let preview = layout.preview_panel.expect("preview panel expected");
        assert_inside_screen(preview, &m, "preview_panel");
        assert!(
            preview.bottom() <= layout.hud_panel.y + 0.01,
            "preview_panel bottom {} must be above hud_panel top {}",
            preview.bottom(),
            layout.hud_panel.y
        );
        assert_eq!(layout.preview_cards.len(), 6);
        for (i, c) in layout.preview_cards.iter().enumerate() {
            assert_inside_screen(c.card_rect, &m, "preview_card");
            for j in (i + 1)..layout.preview_cards.len() {
                assert!(!rects_overlap(c.card_rect, layout.preview_cards[j].card_rect));
            }
        }
    }

    #[test]
    fn mission_control_magnetic_layout_preserves_size_differences_and_zero_overlap() {
        let m = MonitorInfo {
            rect: RectPx::new(0, 0, 2560, 1600),
            work_rect: RectPx::new(0, 0, 2560, 1540),
            width: 2560,
            height: 1600,
            dpi: 144,
            scale_factor: 1.5,
            refresh_hz: 180,
        };
        let cfg = MissionControlConfig::default();

        // 1. Verify large maximized window (2560x1520) gets strictly larger card area than compact (480x600)
        let size_groups = vec![
            make_group(10, "IDE", &[RectPx::new(0, 0, 2560, 1520)]),
            make_group(20, "WeChat", &[RectPx::new(100, 100, 580, 700)]), // 480x600
        ];
        let size_layout = compute_mission_control_layout(&size_groups, &m, &cfg, None);
        let ide_rect = size_layout
            .cards
            .iter()
            .find(|c| c.group_index == 0)
            .unwrap()
            .rect;
        let wechat_rect = size_layout
            .cards
            .iter()
            .find(|c| c.group_index == 1)
            .unwrap()
            .rect;
        let ide_area = ide_rect.w * ide_rect.h;
        let wechat_area = wechat_rect.w * wechat_rect.h;
        assert!(
            ide_area > wechat_area * 1.5,
            "maximized IDE ({ide_area:.0}) should be substantially larger than compact WeChat ({wechat_area:.0})"
        );

        // 2. Verify 0.0px overlap across EVERY pair of distinct app groups (including stacks & badges)
        let templates = [
            vec![RectPx::new(0, 0, 2560, 1520), RectPx::new(40, 40, 2520, 1500)],
            vec![RectPx::new(120, 80, 1520, 980)],
            vec![RectPx::new(900, 200, 1380, 800)],
            vec![RectPx::new(0, 0, 2560, 1520)],
            vec![RectPx::new(300, 150, 1700, 1050), RectPx::new(340, 180, 1740, 1080), RectPx::new(380, 210, 1780, 1110)],
            vec![RectPx::new(1800, 400, 2300, 1050)],
        ];

        for count in [2usize, 5, 8, 12] {
            let groups: Vec<AppGroup> = (0..count)
                .map(|i| {
                    let rects = &templates[i % templates.len()];
                    make_group((i as isize + 1) * 100, &format!("App{i}"), rects)
                })
                .collect();

            let layout = compute_mission_control_layout(&groups, &m, &cfg, None);
            for card in &layout.cards {
                assert_inside_screen(card.rect, &m, &format!("count={count} card"));
            }
            for badge in &layout.badges {
                assert_inside_screen(badge.icon_rect, &m, &format!("count={count} badge"));
            }

            // Every pair of cards from distinct app groups must have 0.0px overlap
            for i in 0..layout.cards.len() {
                for j in (i + 1)..layout.cards.len() {
                    if layout.cards[i].group_index == layout.cards[j].group_index {
                        continue;
                    }
                    let a = layout.cards[i].rect;
                    let b = layout.cards[j].rect;
                    let overlap_x = (a.right().min(b.right()) - a.x.max(b.x)).max(0.0);
                    let overlap_y = (a.bottom().min(b.bottom()) - a.y.max(b.y)).max(0.0);
                    assert!(
                        overlap_x == 0.0 || overlap_y == 0.0,
                        "distinct group cards overlapped at count={count}: group {} ({a:?}) vs group {} ({b:?})",
                        layout.cards[i].group_index,
                        layout.cards[j].group_index
                    );
                }
            }
        }
    }

    #[test]
    fn mission_control_high_coverage_variable_scale_and_zero_overlap() {
        let m = MonitorInfo {
            rect: RectPx::new(0, 0, 2560, 1600),
            work_rect: RectPx::new(0, 0, 2560, 1540),
            width: 2560,
            height: 1600,
            dpi: 144,
            scale_factor: 1.5,
            refresh_hz: 180,
        };
        let cfg = MissionControlConfig::default();

        // 7 diverse windows at 2560x1600
        let seven_specs = [
            vec![RectPx::new(0, 0, 2560, 1520)],                                            // maximized IDE
            vec![RectPx::new(80, 60, 1880, 1260), RectPx::new(120, 90, 1920, 1290)],        // large browser stack
            vec![RectPx::new(200, 180, 1400, 1080)],                                        // medium terminal
            vec![RectPx::new(1650, 120, 2450, 1320)],                                       // tall right pane
            vec![RectPx::new(900, 220, 1380, 820)],                                         // compact 480x600 chat
            vec![RectPx::new(400, 500, 1900, 1400)],                                        // wide editor
            vec![RectPx::new(1100, 100, 2200, 950), RectPx::new(1140, 140, 2240, 990)],     // stacked app
        ];
        let seven_groups: Vec<AppGroup> = seven_specs
            .iter()
            .enumerate()
            .map(|(i, rects)| make_group((i as isize + 1) * 100, &format!("App{i}"), rects))
            .collect();

        let layout7 = compute_mission_control_layout(&seven_groups, &m, &cfg, None);
        let screen_area = (m.width * m.height) as f32;
        let mut total_card_area = 0.0f32;
        let mut min_scale = f32::INFINITY;
        let mut max_scale = 0.0f32;

        for (gi, g) in seven_groups.iter().enumerate() {
            let front = layout7
                .cards
                .iter()
                .find(|c| c.group_index == gi && c.window_index == 0)
                .unwrap();
            total_card_area += front.rect.w * front.rect.h;

            let orig_w = g.windows[0].rect.width() as f32;
            let orig_h = g.windows[0].rect.height() as f32;
            let orig_ar = (orig_w / orig_h).clamp(0.55, 2.25);
            let card_ar = front.rect.w / front.rect.h;
            let ar_err = (card_ar - orig_ar).abs() / orig_ar;
            assert!(
                ar_err <= 0.01,
                "card {gi} aspect ratio drifted: orig_ar={orig_ar:.4}, card_ar={card_ar:.4}"
            );

            let scale_ratio = front.rect.w / orig_w;
            min_scale = min_scale.min(scale_ratio);
            max_scale = max_scale.max(scale_ratio);
        }

        let coverage = total_card_area / screen_area;
        assert!(
            coverage >= 0.52,
            "expected >= 52% coverage for 7 windows at 2560x1600, got {:.2}%",
            coverage * 100.0
        );
        assert!(
            max_scale > min_scale * 1.08,
            "expected independent variable scales across windows, got min={min_scale:.3}, max={max_scale:.3}"
        );

        // 0.0px pairwise overlap across 2, 5, 7, and 12 windows
        let templates = [
            vec![RectPx::new(0, 0, 2560, 1520)],
            vec![RectPx::new(80, 60, 1880, 1260), RectPx::new(120, 90, 1920, 1290)],
            vec![RectPx::new(200, 180, 1400, 1080)],
            vec![RectPx::new(1650, 120, 2450, 1320)],
            vec![RectPx::new(900, 220, 1380, 820)],
            vec![RectPx::new(400, 500, 1900, 1400)],
            vec![RectPx::new(1100, 100, 2200, 950), RectPx::new(1140, 140, 2240, 990)],
        ];

        for count in [2usize, 5, 7, 12] {
            let groups: Vec<AppGroup> = (0..count)
                .map(|i| make_group((i as isize + 1) * 100, &format!("Win{i}"), &templates[i % templates.len()]))
                .collect();
            let layout = compute_mission_control_layout(&groups, &m, &cfg, None);
            for card in &layout.cards {
                assert_inside_screen(card.rect, &m, &format!("count={count} card"));
            }
            for badge in &layout.badges {
                assert_inside_screen(badge.icon_rect, &m, &format!("count={count} badge"));
            }
            for i in 0..layout.cards.len() {
                for j in (i + 1)..layout.cards.len() {
                    if layout.cards[i].group_index == layout.cards[j].group_index {
                        continue;
                    }
                    let a = layout.cards[i].rect;
                    let b = layout.cards[j].rect;
                    let overlap_x = (a.right().min(b.right()) - a.x.max(b.x)).max(0.0);
                    let overlap_y = (a.bottom().min(b.bottom()) - a.y.max(b.y)).max(0.0);
                    assert!(
                        overlap_x == 0.0 || overlap_y == 0.0,
                        "distinct group cards overlapped at count={count}: group {} ({a:?}) vs group {} ({b:?})",
                        layout.cards[i].group_index,
                        layout.cards[j].group_index
                    );
                }
            }
        }
    }

    #[test]
    fn layout_respects_work_rect_bounds_and_non_zero_taskbar_offset() {
        let m = MonitorInfo {
            rect: RectPx::new(0, 0, 2560, 1600),
            work_rect: RectPx::new(80, 72, 2560, 1528),
            width: 2560,
            height: 1600,
            dpi: 144,
            scale_factor: 1.5,
            refresh_hz: 180,
        };
        let bounds_w = m.work_rect.width() as f32;
        let bounds_h = m.work_rect.height() as f32;

        let groups = vec![
            make_group(10, "Code", &[RectPx::new(80, 72, 1300, 1528)]),
            make_group(20, "Edge", &[RectPx::new(1320, 100, 2540, 1500)]),
        ];

        let mc = compute_mission_control_layout(&groups, &m, &MissionControlConfig::default(), None);
        assert_eq!(mc.cards.len(), 2);
        for card in &mc.cards {
            assert!(
                card.rect.x >= -0.01
                    && card.rect.y >= -0.01
                    && card.rect.right() <= bounds_w + 0.01
                    && card.rect.bottom() <= bounds_h + 0.01,
                "Mission Control card outside work_rect bounds: {:?} vs {bounds_w}x{bounds_h}",
                card.rect
            );
        }
        for badge in &mc.badges {
            assert!(
                badge.icon_rect.x >= -0.01
                    && badge.icon_rect.y >= -0.01
                    && badge.icon_rect.right() <= bounds_w + 0.01
                    && badge.icon_rect.bottom() <= bounds_h + 0.01,
                "Mission Control badge outside work_rect bounds: {:?} vs {bounds_w}x{bounds_h}",
                badge.icon_rect
            );
        }

        let at = compute_alt_tab_layout(&groups, &m, &AltTabConfig::default(), Some(1));
        assert!(at.hud_panel.right() <= bounds_w + 0.01);
        assert!(at.hud_panel.bottom() <= bounds_h + 0.01);
        if let Some(prev) = at.preview_panel {
            assert!(prev.right() <= bounds_w + 0.01);
            assert!(prev.bottom() <= bounds_h + 0.01);
        }
    }
}
