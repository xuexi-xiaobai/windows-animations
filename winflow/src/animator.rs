use crate::types::{CapturedFrame, EffectStyle, PointPx, RectPx, RenderItem, TransitionKind};
use std::cmp::Reverse;
use std::collections::HashMap;
use std::time::{Duration, Instant};

/// Maximum elapsed time from the current receding burst's start timestamp for
/// subsequent receding transitions (`Minimize` / `Close`) to be grouped into
/// the same simultaneous batch (e.g. `Win+M` minimizing all windows at once).
const RECEDING_BURST_WINDOW: Duration = Duration::from_millis(25);

/// Completed transition returned by [`Animator::tick`], moving out the owned
/// [`CapturedFrame`] without cloning the GPU texture.
pub struct FinishedTransition {
    pub hwnd: isize,
    pub kind: TransitionKind,
    pub frame: CapturedFrame,
}

/// One in-flight window transition. Holds the captured GPU frame so the render
/// pipeline can draw it every tick without re-capturing the desktop.
struct ActiveAnimation {
    kind: TransitionKind,
    style: EffectStyle,
    start: Instant,
    duration: Duration,
    frame: CapturedFrame,
    target_anchor: PointPx,
    target_slot_width: f32,
    /// Burst identifier grouping simultaneous receding transitions (`<= 25ms`).
    burst_id: u64,
    /// Desktop Z-order rank at minimize start (`0` = frontmost).
    z_rank: u32,
    /// Monotonic creation order.
    seq: u64,
}

/// Two-band Z-order sort key for `Animator::tick`.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum LayerSortKey {
    /// Band 0 (drawn first / behind): rising Restore animations, ordered
    /// oldest-to-newest by `seq` so newer restores rise in front of older ones,
    /// while staying behind any original foreground window currently receding.
    Restoring(u64),
    /// Band 1 (drawn second / in front): receding Minimize & Close animations.
    /// 1. Later minimize bursts always draw behind earlier bursts.
    /// 2. Within a simultaneous batch (`<= 25ms`, e.g. Win+M), back windows
    ///    (`higher z_rank`) draw behind front windows (`lower z_rank`).
    /// 3. Deterministic tie-break: higher `seq` behind lower `seq`.
    Receding(Reverse<u64>, Reverse<u32>, Reverse<u64>),
}

impl LayerSortKey {
    fn for_anim(kind: TransitionKind, burst_id: u64, z_rank: u32, seq: u64) -> Self {
        match kind {
            TransitionKind::Minimize | TransitionKind::Close => {
                Self::Receding(Reverse(burst_id), Reverse(z_rank), Reverse(seq))
            }
            TransitionKind::Restore => Self::Restoring(seq),
        }
    }
}

impl ActiveAnimation {
    /// Raw normalized progress in [0.0, 1.0] at `now`.
    fn raw_progress(&self, now: Instant) -> f32 {
        let elapsed = now.saturating_duration_since(self.start);
        let duration = self.duration.as_secs_f32();
        if duration <= f32::EPSILON {
            return 1.0;
        }
        (elapsed.as_secs_f32() / duration).clamp(0.0, 1.0)
    }
}

/// Owns all active transitions and turns them into per-frame `RenderItem`s.
pub struct Animator {
    active: HashMap<isize, ActiveAnimation>,
    /// Monotonically increasing creation counter, independent of `hwnd` values.
    next_seq: u64,
    /// Monotonically increasing burst identifier for receding transitions.
    next_receding_burst: u64,
    /// Start timestamp and `burst_id` of the most recent receding transition.
    last_receding_start: Option<(Instant, u64)>,
}

impl Animator {
    pub fn new() -> Self {
        Self {
            active: HashMap::new(),
            next_seq: 0,
            next_receding_burst: 0,
            last_receding_start: None,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.active.is_empty()
    }

    pub fn is_animating(&self, hwnd: isize) -> bool {
        self.active.contains_key(&hwnd)
    }

    pub fn cancel(&mut self, hwnd: isize) {
        self.active.remove(&hwnd);
    }

    pub fn clear(&mut self) {
        self.active.clear();
        self.last_receding_start = None;
    }

    /// Start a new transition for `frame.hwnd`, or reverse an in-flight one.
    ///
    /// When a Minimize is interrupted by a Restore (or vice versa), the new
    /// animation starts with progress `1.0 - old_progress` by back-dating its
    /// start time AND reuses the exact in-flight frame, anchor, and slot width
    /// so the visual trajectory reverses continuously without any snap or jump.
    #[allow(clippy::too_many_arguments)]
    pub fn start_or_reverse(
        &mut self,
        kind: TransitionKind,
        style: EffectStyle,
        duration_ms: u32,
        frame: CapturedFrame,
        target_anchor: PointPx,
        target_slot_width: f32,
        z_rank: u32,
        event_time: Option<Instant>,
    ) {
        let anim_start_now = Instant::now();
        let event_time = event_time.unwrap_or(anim_start_now);
        self.start_or_reverse_at(
            anim_start_now,
            event_time,
            kind,
            style,
            duration_ms,
            frame,
            target_anchor,
            target_slot_width,
            z_rank,
        );
    }

    /// Clock-injectable core of [`start_or_reverse`]; tests use it to reverse an
    /// animation or separate UI event timestamps from GPU render timestamps at an
    /// exact simulated instant without sleeping.
    #[allow(clippy::too_many_arguments)]
    fn start_or_reverse_at(
        &mut self,
        anim_start_now: Instant,
        event_time: Instant,
        kind: TransitionKind,
        style: EffectStyle,
        duration_ms: u32,
        frame: CapturedFrame,
        target_anchor: PointPx,
        target_slot_width: f32,
        z_rank: u32,
    ) {
        let duration = Duration::from_millis(u64::from(duration_ms.max(1)));
        let hwnd = frame.hwnd;
        // Every start (including a same-HWND reversal) gets a fresh sequence
        // number for ordering within its Z-band.
        let seq = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1);

        let burst_id = match kind {
            TransitionKind::Minimize | TransitionKind::Close => {
                let reuse_last = self.last_receding_start.and_then(|(last_t, last_id)| {
                    if event_time.saturating_duration_since(last_t) <= RECEDING_BURST_WINDOW
                        && self.active.values().any(|anim| {
                            matches!(anim.kind, TransitionKind::Minimize | TransitionKind::Close)
                                && anim.burst_id == last_id
                        })
                    {
                        Some(last_id)
                    } else {
                        None
                    }
                });
                match reuse_last {
                    Some(id) => id,
                    None => {
                        let id = self.next_receding_burst;
                        self.next_receding_burst = self.next_receding_burst.wrapping_add(1);
                        self.last_receding_start = Some((event_time, id));
                        id
                    }
                }
            }
            TransitionKind::Restore => 0,
        };

        let reversal = self
            .active
            .get(&hwnd)
            .filter(|old| is_opposite(old.kind, kind))
            .map(|old| {
                (
                    old.raw_progress(anim_start_now),
                    old.style,
                    old.frame.clone(),
                    old.target_anchor,
                    old.target_slot_width,
                )
            });

        let (start, use_style, use_frame, use_anchor, use_slot) = match reversal {
            Some((old_progress, old_style, old_frame, old_anchor, old_slot)) => {
                // New progress at `anim_start_now` must be `1.0 - old_progress`.
                let back_dated = duration.mul_f32((1.0 - old_progress).clamp(0.0, 1.0));
                let start = anim_start_now.checked_sub(back_dated).unwrap_or(anim_start_now);
                (start, old_style, old_frame, old_anchor, old_slot)
            }
            None => (anim_start_now, style, frame, target_anchor, target_slot_width),
        };

        self.active.insert(
            hwnd,
            ActiveAnimation {
                kind,
                style: use_style,
                start,
                duration,
                frame: use_frame,
                target_anchor: use_anchor,
                target_slot_width: use_slot,
                burst_id,
                z_rank,
                seq,
            },
        );
    }

    /// Number of animations currently in flight.
    #[allow(dead_code)]
    pub fn active_count(&self) -> usize {
        self.active.len()
    }

    /// Evaluate every active animation at `now` and emit render data in
    /// monitor-local coordinates, sorted by the two-band Z-order key:
    /// Band 0 (`Restore`) behind Band 1 (`Minimize | Close`), with restoring
    /// windows ordered oldest-to-newest by `seq` and receding windows ordered
    /// back-to-front by `(Reverse(burst_id), Reverse(z_rank), Reverse(seq))`.
    /// Finished animations are removed after their final state has been emitted,
    /// returning `(items, finished_transitions)` so the caller can seamlessly
    /// reveal restored windows on the completion frame.
    pub fn tick(
        &mut self,
        now: Instant,
        monitor_origin: PointPx,
    ) -> (Vec<RenderItem>, Vec<FinishedTransition>) {
        let mut staged: Vec<(LayerSortKey, RenderItem)> = Vec::with_capacity(self.active.len());
        let mut finished_hwnds: Vec<isize> = Vec::new();

        for (&hwnd, anim) in &self.active {
            let progress = anim.raw_progress(now);
            let (eased, alpha) = evaluate(anim.kind, anim.style, progress);

            let src = anim.frame.rect;
            let src_rect = RectPx::new(
                src.left - monitor_origin.x,
                src.top - monitor_origin.y,
                src.right - monitor_origin.x,
                src.bottom - monitor_origin.y,
            );
            let target_anchor = PointPx {
                x: anim.target_anchor.x - monitor_origin.x,
                y: anim.target_anchor.y - monitor_origin.y,
            };

            staged.push((
                LayerSortKey::for_anim(anim.kind, anim.burst_id, anim.z_rank, anim.seq),
                RenderItem {
                    hwnd,
                    kind: anim.kind,
                    style: anim.style,
                    progress,
                    eased,
                    alpha: alpha.clamp(0.0, 1.0),
                    src_rect,
                    target_anchor,
                    target_slot_width: anim.target_slot_width,
                    srv: anim.frame.srv.clone(),
                },
            ));

            if progress >= 1.0 {
                finished_hwnds.push(hwnd);
            }
        }

        let mut finished: Vec<FinishedTransition> = Vec::with_capacity(finished_hwnds.len());
        for hwnd in finished_hwnds {
            if let Some(anim) = self.active.remove(&hwnd) {
                finished.push(FinishedTransition {
                    hwnd,
                    kind: anim.kind,
                    frame: anim.frame,
                });
            }
        }

        staged.sort_by_key(|(key, _)| *key);
        let items: Vec<RenderItem> = staged.into_iter().map(|(_, item)| item).collect();
        (items, finished)
    }
}

impl Default for Animator {
    fn default() -> Self {
        Self::new()
    }
}

fn is_opposite(a: TransitionKind, b: TransitionKind) -> bool {
    matches!(
        (a, b),
        (TransitionKind::Minimize, TransitionKind::Restore)
            | (TransitionKind::Restore, TransitionKind::Minimize)
    )
}

/// Returns `(eased, alpha)` for the given transition state.
fn evaluate(kind: TransitionKind, style: EffectStyle, t: f32) -> (f32, f32) {
    match style {
        EffectStyle::Genie => {
            let eased = ease_in_out_cubic(t);
            let alpha = match kind {
                TransitionKind::Minimize => 1.0 - smoothstep(0.85, 1.0, t),
                TransitionKind::Restore => smoothstep(0.0, 0.15, t),
                TransitionKind::Close => 1.0 - smoothstep(0.75, 1.0, t),
            };
            (eased, alpha)
        }
        EffectStyle::SpringScale => match kind {
            TransitionKind::Restore => {
                let eased = spring_restore(t);
                let alpha = ease_out_cubic((t * 1.4).min(1.0));
                (eased, alpha)
            }
            TransitionKind::Minimize => {
                let curve = ease_in_out_cubic(t);
                let eased = 1.0 - curve;
                let alpha = 1.0 - smoothstep(0.35, 1.0, t);
                (eased, alpha)
            }
            TransitionKind::Close => {
                let curve = ease_out_cubic(t);
                (curve, 1.0 - curve)
            }
        },
    }
}

/// Standard cubic ease-in-out. Symmetric: `f(1 - t) == 1 - f(t)`.
fn ease_in_out_cubic(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    if t < 0.5 {
        4.0 * t * t * t
    } else {
        let f = -2.0 * t + 2.0;
        1.0 - (f * f * f) / 2.0
    }
}

fn ease_out_cubic(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    let f = 1.0 - t;
    1.0 - f * f * f
}

/// Hermite smoothstep on `[edge0, edge1]`.
fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    if (edge1 - edge0).abs() <= f32::EPSILON {
        return if x < edge0 { 0.0 } else { 1.0 };
    }
    let t = ((x - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Underdamped spring for Restore: `1 - e^(-8t) * cos(10t)`, normalized so the
/// curve starts at exactly 0.0 and settles at exactly 1.0 on `t == 1.0`.
///
/// The raw oscillation overshoots by ~11%; a smooth ceiling compresses only the
/// overshoot region down to ~3-4% for the subtle bounce described by the spec,
/// while staying continuous (slope 1) where the curve crosses 1.0.
fn spring_restore(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    let curve = |x: f32| 1.0 - (-8.0 * x).exp() * (10.0 * x).cos();
    let end = curve(1.0);
    if end.abs() <= f32::EPSILON {
        return t;
    }

    let normalized = (curve(t) / end).max(0.0);
    if normalized <= 1.0 {
        return normalized;
    }

    const MAX_OVERSHOOT: f32 = 0.04;
    let over = normalized - 1.0;
    1.0 + MAX_OVERSHOOT * (1.0 - (-over / MAX_OVERSHOOT).exp())
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::HMODULE;
    use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL_11_0};
    use windows::Win32::Graphics::Direct3D11::{
        D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11ShaderResourceView,
        ID3D11Texture2D, D3D11_BIND_SHADER_RESOURCE, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
        D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    };
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
    use windows::Win32::Graphics::Dxgi::IDXGIAdapter;

    /// Minimal WARP device so tests can build real `CapturedFrame`s (which own
    /// D3D11 COM objects) without touching the desktop capture path.
    struct TestGpu {
        device: ID3D11Device,
        _context: ID3D11DeviceContext,
    }

    fn test_gpu() -> TestGpu {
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
            TestGpu {
                device: device.expect("device"),
                _context: context.expect("immediate context"),
            }
        }
    }

    fn dummy_frame(gpu: &TestGpu, hwnd: isize, rect: RectPx) -> CapturedFrame {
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
            gpu.device
                .CreateTexture2D(&desc, None, Some(&mut texture))
                .expect("create dummy texture");
            let texture = texture.expect("dummy texture");
            let mut srv: Option<ID3D11ShaderResourceView> = None;
            gpu.device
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

    #[allow(clippy::too_many_arguments)]
    fn start_at_z(
        animator: &mut Animator,
        gpu: &TestGpu,
        hwnd: isize,
        kind: TransitionKind,
        duration_ms: u32,
        rect: RectPx,
        anchor: PointPx,
        at: Instant,
        z_rank: u32,
    ) {
        animator.start_or_reverse_at(
            at,
            at,
            kind,
            EffectStyle::Genie,
            duration_ms,
            dummy_frame(gpu, hwnd, rect),
            anchor,
            40.0,
            z_rank,
        );
    }

    fn start_at(
        animator: &mut Animator,
        gpu: &TestGpu,
        hwnd: isize,
        kind: TransitionKind,
        duration_ms: u32,
        rect: RectPx,
        anchor: PointPx,
        at: Instant,
    ) {
        start_at_z(animator, gpu, hwnd, kind, duration_ms, rect, anchor, at, 0);
    }

    #[test]
    fn new_animation_does_not_disturb_in_flight_sibling() {
        let gpu = test_gpu();
        let mut animator = Animator::new();
        let a = 0x2000isize;
        let b = 0x1000isize;
        let base = Instant::now();

        start_at(&mut animator, &gpu, a, TransitionKind::Minimize, 10_000,
            RectPx::new(0, 0, 100, 100), PointPx { x: 50, y: 120 }, base);
        let a_start = animator.active.get(&a).expect("A active").start;
        assert_eq!(a_start, base);

        // B starts 2.5s into A's 10s timeline.
        let b_start = base + Duration::from_millis(2_500);
        start_at(&mut animator, &gpu, b, TransitionKind::Minimize, 10_000,
            RectPx::new(120, 0, 220, 100), PointPx { x: 170, y: 120 }, b_start);

        let a_after = animator.active.get(&a).expect("A still active");
        assert_eq!(a_after.start, a_start, "A's start time must not move");
        assert!(
            (a_after.raw_progress(b_start) - 0.25).abs() < 1e-6,
            "A keeps its own progress when B starts"
        );

        let b_after = animator.active.get(&b).expect("B active");
        assert_eq!(b_after.start, b_start);
        assert_eq!(b_after.raw_progress(b_start), 0.0, "B starts at 0.0");
        assert_eq!(animator.active_count(), 2);
    }

    #[test]
    fn render_items_are_ordered_by_creation_sequence_not_hwnd() {
        let gpu = test_gpu();
        let mut animator = Animator::new();
        // The older restore deliberately owns the *larger* HWND: sorting by
        // `hwnd` would emit B first, while `seq` order must keep A (oldest) first.
        let a = 0x9000isize;
        let b = 0x1000isize;
        let base = Instant::now();

        start_at(&mut animator, &gpu, a, TransitionKind::Restore, 5_000,
            RectPx::new(0, 0, 100, 100), PointPx { x: 50, y: 150 }, base);
        start_at(&mut animator, &gpu, b, TransitionKind::Restore, 5_000,
            RectPx::new(120, 0, 220, 100), PointPx { x: 170, y: 150 },
            base + Duration::from_millis(50));

        let (items, finished) =
            animator.tick(base + Duration::from_millis(100), PointPx::default());
        assert!(finished.is_empty());
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].hwnd, a, "oldest restore is drawn first (behind)");
        assert_eq!(items[1].hwnd, b, "newest restore is drawn last (in front)");
    }

    #[test]
    fn parallel_two_band_z_order_all_five_combinations() {
        let gpu = test_gpu();
        let base = Instant::now();
        let rect = RectPx::new(0, 0, 800, 600);
        let anchor = PointPx { x: 400, y: 1032 };
        let a = 0x1001isize;
        let b = 0x2002isize;

        // 1. Minimize A (front) -> Minimize B (back, became foreground so z_rank=0):
        //    B draws first (behind), A stays visible on top of B.
        {
            let mut anim = Animator::new();
            start_at_z(&mut anim, &gpu, a, TransitionKind::Minimize, 5_000, rect, anchor, base, 0);
            start_at_z(
                &mut anim,
                &gpu,
                b,
                TransitionKind::Minimize,
                5_000,
                rect,
                anchor,
                base + Duration::from_millis(120),
                0,
            );
            let (items, _) = anim.tick(base + Duration::from_millis(150), PointPx::default());
            assert_eq!(items.iter().map(|i| i.hwnd).collect::<Vec<_>>(), vec![b, a]);
        }

        // 2. Simultaneous Win+M Minimize A (front, z=0) + B (back, z=1) within 25ms,
        //    regardless of event arrival order: B draws first, A stays on top of B.
        for b_arrives_first in [false, true] {
            let mut anim = Animator::new();
            if b_arrives_first {
                start_at_z(&mut anim, &gpu, b, TransitionKind::Minimize, 5_000, rect, anchor, base, 1);
                start_at_z(&mut anim, &gpu, a, TransitionKind::Minimize, 5_000, rect, anchor, base + Duration::from_millis(5), 0);
            } else {
                start_at_z(&mut anim, &gpu, a, TransitionKind::Minimize, 5_000, rect, anchor, base, 0);
                start_at_z(&mut anim, &gpu, b, TransitionKind::Minimize, 5_000, rect, anchor, base + Duration::from_millis(5), 1);
            }
            let (items, _) = anim.tick(base + Duration::from_millis(50), PointPx::default());
            assert_eq!(
                items.iter().map(|i| i.hwnd).collect::<Vec<_>>(),
                vec![b, a],
                "Win+M front window A must stay on top of back window B (b_arrives_first={b_arrives_first})"
            );
        }

        // 3. Minimize A -> Restore B: B rises behind receding foreground A!
        {
            let mut anim = Animator::new();
            start_at_z(&mut anim, &gpu, a, TransitionKind::Minimize, 5_000, rect, anchor, base, 0);
            start_at_z(
                &mut anim,
                &gpu,
                b,
                TransitionKind::Restore,
                5_000,
                rect,
                anchor,
                base + Duration::from_millis(50),
                0,
            );
            let (items, _) = anim.tick(base + Duration::from_millis(100), PointPx::default());
            assert_eq!(items.iter().map(|i| i.hwnd).collect::<Vec<_>>(), vec![b, a]);
        }

        // 4. Restore A -> Restore B: A draws first, B rises on top of A.
        {
            let mut anim = Animator::new();
            start_at_z(&mut anim, &gpu, a, TransitionKind::Restore, 5_000, rect, anchor, base, 0);
            start_at_z(
                &mut anim,
                &gpu,
                b,
                TransitionKind::Restore,
                5_000,
                rect,
                anchor,
                base + Duration::from_millis(50),
                0,
            );
            let (items, _) = anim.tick(base + Duration::from_millis(100), PointPx::default());
            assert_eq!(items.iter().map(|i| i.hwnd).collect::<Vec<_>>(), vec![a, b]);
        }

        // 5. Restore A -> Minimize B: receding foreground B stays on top while A rises behind it!
        {
            let mut anim = Animator::new();
            start_at_z(&mut anim, &gpu, a, TransitionKind::Restore, 5_000, rect, anchor, base, 0);
            start_at_z(
                &mut anim,
                &gpu,
                b,
                TransitionKind::Minimize,
                5_000,
                rect,
                anchor,
                base + Duration::from_millis(50),
                0,
            );
            let (items, _) = anim.tick(base + Duration::from_millis(100), PointPx::default());
            assert_eq!(items.iter().map(|i| i.hwnd).collect::<Vec<_>>(), vec![a, b]);
        }
    }

    #[test]
    fn finished_animation_is_removed_without_touching_siblings() {
        let gpu = test_gpu();
        let mut animator = Animator::new();
        let a = 0x2000isize;
        let b = 0x1000isize;
        let base = Instant::now();

        start_at(&mut animator, &gpu, a, TransitionKind::Minimize, 40,
            RectPx::new(0, 0, 100, 100), PointPx { x: 50, y: 120 }, base);
        start_at(&mut animator, &gpu, b, TransitionKind::Minimize, 60_000,
            RectPx::new(120, 0, 220, 100), PointPx { x: 170, y: 120 },
            base + Duration::from_millis(10));
        let b_start = animator.active.get(&b).expect("B active").start;

        // A finishes: its final frame is still emitted once, then only A is dropped.
        let (items, finished) = animator.tick(base + Duration::from_millis(41), PointPx::default());
        assert_eq!(finished.len(), 1);
        assert_eq!(finished[0].hwnd, a);
        assert_eq!(finished[0].kind, TransitionKind::Minimize);
        assert_eq!(items.len(), 2, "A's final frame plus B");
        assert_eq!(items[0].hwnd, b);
        assert_eq!(items[1].hwnd, a);
        assert_eq!(items[1].progress, 1.0);
        assert_eq!(animator.active_count(), 1);
        assert!(!animator.is_animating(a));
        assert!(animator.is_animating(b));

        // B keeps its original timeline after A vanished.
        let (items, finished) = animator.tick(b_start + Duration::from_millis(45_000), PointPx::default());
        assert!(finished.is_empty());
        assert_eq!(items.len(), 1);
        assert!((items[0].progress - 0.75).abs() < 1e-3);

        // B still reaches 1.0 on schedule and is then removed.
        let (items, finished) = animator.tick(b_start + Duration::from_millis(60_000), PointPx::default());
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].progress, 1.0);
        assert_eq!(finished.len(), 1);
        assert_eq!(finished[0].hwnd, b);
        assert_eq!(finished[0].kind, TransitionKind::Minimize);
        assert!(animator.is_empty());
    }

    #[test]
    fn reversing_one_window_is_seamless_and_isolated() {
        let gpu = test_gpu();
        let mut animator = Animator::new();
        let a = 0x2000isize;
        let b = 0x3000isize;
        let original_rect = RectPx::new(0, 0, 120, 100);
        let original_anchor = PointPx { x: 60, y: 150 };
        let base = Instant::now();

        start_at(&mut animator, &gpu, a, TransitionKind::Minimize, 1_000, original_rect, original_anchor, base);
        start_at(&mut animator, &gpu, b, TransitionKind::Minimize, 8_000,
            RectPx::new(140, 0, 260, 100), PointPx { x: 200, y: 150 }, base);

        let a_start = animator.active.get(&a).expect("A active").start;
        let b_start = animator.active.get(&b).expect("B active").start;
        let reference = a_start + Duration::from_millis(400);
        let old_progress = animator.active.get(&a).expect("A active").raw_progress(reference);
        let b_progress = animator.active.get(&b).expect("B active").raw_progress(reference);
        assert!((old_progress - 0.4).abs() < 1e-6);

        // A same-HWND reverse at exactly 40% must reuse the in-flight capture and
        // anchor and continue from `1.0 - old_progress` instead of restarting at 0.0.
        animator.start_or_reverse_at(
            reference,
            reference,
            TransitionKind::Restore,
            EffectStyle::Genie,
            1_000,
            dummy_frame(&gpu, a, RectPx::new(0, 0, 999, 999)),
            PointPx { x: 999, y: 999 },
            999.0,
            0,
        );

        let reversed = animator.active.get(&a).expect("A reversed");
        let reversed_progress = reversed.raw_progress(reference);
        assert!(
            (reversed_progress - (1.0 - old_progress)).abs() < 1e-5,
            "reversed progress {reversed_progress} should be ~{}",
            1.0 - old_progress
        );
        assert_eq!(reversed.frame.rect, original_rect, "reversal reuses in-flight frame");
        assert_eq!(reversed.target_anchor, original_anchor, "reversal reuses anchor");
        assert_eq!(reversed.kind, TransitionKind::Restore);

        // The unrelated sibling keeps its start time, progress and frame.
        let b_after = animator.active.get(&b).expect("B still active");
        assert_eq!(b_after.start, b_start);
        assert!((b_after.raw_progress(reference) - b_progress).abs() <= f32::EPSILON);

        let (items, _) = animator.tick(reference, PointPx::default());
        assert_eq!(items.len(), 2);
        let a_item = items.iter().find(|item| item.hwnd == a).expect("A item");
        assert_eq!(a_item.kind, TransitionKind::Restore);
        assert!((a_item.progress - 0.6).abs() < 1e-4);
    }

    #[test]
    fn sequential_minimize_keeps_earlier_window_on_top_even_if_z_rank_was_flipped_by_foreground_event() {
        let gpu = test_gpu();
        let mut animator = Animator::new();
        let base = Instant::now();
        let rect = RectPx::new(0, 0, 1920, 1080);
        let anchor = PointPx { x: 960, y: 1032 };
        let a = 0x1001isize;
        let b = 0x2002isize;
        let c = 0x3003isize;

        // Simulate Windows delivering EVENT_SYSTEM_FOREGROUND(B) 1-5ms BEFORE
        // EVENT_SYSTEM_MINIMIZESTART(A), which leaves A with corrupted z_rank = 1.
        start_at_z(&mut animator, &gpu, a, TransitionKind::Minimize, 5_000, rect, anchor, base, 1);
        // 120ms later user minimizes B (which was foreground, z_rank = 0).
        start_at_z(
            &mut animator,
            &gpu,
            b,
            TransitionKind::Minimize,
            5_000,
            rect,
            anchor,
            base + Duration::from_millis(120),
            0,
        );

        let (items, _) = animator.tick(base + Duration::from_millis(150), PointPx::default());
        assert_eq!(
            items.iter().map(|i| i.hwnd).collect::<Vec<_>>(),
            vec![b, a],
            "later minimize B must draw behind earlier minimize A even with flipped z_rank"
        );

        // A third sequential minimize C at +200ms must draw behind both B and A: [C, B, A].
        start_at_z(
            &mut animator,
            &gpu,
            c,
            TransitionKind::Minimize,
            5_000,
            rect,
            anchor,
            base + Duration::from_millis(200),
            0,
        );
        let (items, _) = animator.tick(base + Duration::from_millis(220), PointPx::default());
        assert_eq!(
            items.iter().map(|i| i.hwnd).collect::<Vec<_>>(),
            vec![c, b, a],
            "three sequential minimizes must preserve original stack A > B > C"
        );
    }

    #[test]
    fn event_time_separates_bursts_even_when_drained_in_same_gpu_tick() {
        let gpu = test_gpu();
        let mut animator = Animator::new();
        let event_base = Instant::now();
        let gpu_now = event_base + Duration::from_millis(200);
        let rect = RectPx::new(0, 0, 1920, 1080);
        let anchor = PointPx { x: 960, y: 1032 };
        let a = 0x1001isize;
        let b = 0x2002isize;

        // Both MinimizeStart commands are drained at the exact same GPU `gpu_now`,
        // but their UI `event_time`s are 150ms apart (with flipped z_ranks 1 vs 0).
        animator.start_or_reverse_at(
            gpu_now,
            event_base,
            TransitionKind::Minimize,
            EffectStyle::Genie,
            5_000,
            dummy_frame(&gpu, a, rect),
            anchor,
            40.0,
            1,
        );
        animator.start_or_reverse_at(
            gpu_now,
            event_base + Duration::from_millis(150),
            TransitionKind::Minimize,
            EffectStyle::Genie,
            5_000,
            dummy_frame(&gpu, b, rect),
            anchor,
            40.0,
            0,
        );

        let a_anim = animator.active.get(&a).expect("A active");
        let b_anim = animator.active.get(&b).expect("B active");
        assert_ne!(
            a_anim.burst_id, b_anim.burst_id,
            "150ms apart UI events must get distinct burst_ids even if processed at same GPU now"
        );
        assert_eq!(a_anim.start, gpu_now, "A still starts at GPU render time");
        assert_eq!(b_anim.start, gpu_now, "B still starts at GPU render time");

        let (items, _) = animator.tick(gpu_now + Duration::from_millis(16), PointPx::default());
        assert_eq!(
            items.iter().map(|i| i.hwnd).collect::<Vec<_>>(),
            vec![b, a],
            "earlier event A must stay on top of later event B"
        );
    }
}
