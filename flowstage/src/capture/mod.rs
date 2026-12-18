//! [Hydrogen-3] Hybrid DXGI + async PrintWindow capture manager.

#![allow(dead_code)]

pub mod window_capture;

use crate::gpu::GpuContext;
use crate::types::{AppGroup, BgraBitmap, GpuTexture, HwndKey, RectPx, WindowEntry};
use crossbeam_channel::{unbounded, Receiver, Sender};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};
use window_capture::{
    capture_desktop_gdi, capture_desktop_surface_with_icons_lazy, crop_window_from_backdrop,
    is_hwnd_physically_unoccluded_on_monitor, is_rect_completely_covered, is_rect_occluded,
    load_wallpaper_bitmap, query_desktop_wallpaper_path, solid_desktop_color_bitmap,
    AcquireOutcome, AsyncCapturePool, CachedTexture, DesktopDuplicator,
};

/// Maximum number of async `PrintWindow` bitmaps uploaded to the GPU per frame.
const MAX_ASYNC_UPLOADS_PER_FRAME: usize = 6;

/// Settle delay after promoting a window on exit before DXGI is allowed to crop it,
/// giving DWM time to finish raising and compositing the newly activated window on top.
const EXIT_CROP_SETTLE_DELAY: Duration = Duration::from_millis(65);

/// Maximum invisible maximize border overhang (e.g. 7-32px across 100%-300% DPI on Win11
/// Electron/Chromium frameless maximized windows) still eligible for monitor-clamped DXGI crop.
const MAXIMIZED_BORDER_OVERHANG_PX: i32 = 32;

/// Maximum subtle DWM/snapped rounding overhang for non-maximized windows.
const SNAPPED_BORDER_OVERHANG_PX: i32 = 2;

/// Returns `true` when `win_rect` is valid and lies completely inside `monitor_rect`
/// so a DXGI monitor crop matches the window's full `1:1` dimensions without clipping.
#[inline]
pub(crate) fn is_fully_inside_monitor(win_rect: RectPx, monitor_rect: RectPx) -> bool {
    win_rect.is_valid()
        && win_rect.left >= monitor_rect.left
        && win_rect.top >= monitor_rect.top
        && win_rect.right <= monitor_rect.right
        && win_rect.bottom <= monitor_rect.bottom
}

/// Returns `true` when `win_rect` lies inside `monitor_rect` up to an allowed invisible
/// border overhang (`32px` for maximized windows, `2px` for snapped/borderless windows, or
/// up to `32px` for non-maximized borderless full-work-area windows with >= 96% on-screen area)
/// and has a valid clamped overlap with `monitor_rect`.
#[inline]
pub(crate) fn is_window_croppable_from_monitor(
    win_rect: RectPx,
    is_maximized: bool,
    monitor_rect: RectPx,
) -> bool {
    if !win_rect.is_valid() || !monitor_rect.is_valid() {
        return false;
    }
    let Some(clamped) = win_rect.clamp_to(monitor_rect) else {
        return false;
    };
    let tol = if is_maximized {
        MAXIMIZED_BORDER_OVERHANG_PX
    } else {
        SNAPPED_BORDER_OVERHANG_PX
    };
    if win_rect.left >= monitor_rect.left - tol
        && win_rect.top >= monitor_rect.top - tol
        && win_rect.right <= monitor_rect.right + tol
        && win_rect.bottom <= monitor_rect.bottom + tol
    {
        return true;
    }

    let within_max_overhang = win_rect.left >= monitor_rect.left - MAXIMIZED_BORDER_OVERHANG_PX
        && win_rect.top >= monitor_rect.top - MAXIMIZED_BORDER_OVERHANG_PX
        && win_rect.right <= monitor_rect.right + MAXIMIZED_BORDER_OVERHANG_PX
        && win_rect.bottom <= monitor_rect.bottom + MAXIMIZED_BORDER_OVERHANG_PX;
    if within_max_overhang
        && clamped.width() >= (monitor_rect.width() * 95) / 100
        && clamped.height() >= (monitor_rect.height() * 85) / 100
    {
        let clamped_area = (clamped.width() as u64) * (clamped.height() as u64);
        let win_area = (win_rect.width() as u64) * (win_rect.height() as u64);
        return clamped_area * 100 >= win_area * 96;
    }

    false
}

/// Returns `true` once DWM has had at least 65 ms to composite `hwnd` on top after an exit
/// activation override, or immediately when no exit override applies to `hwnd`.
#[inline]
pub(crate) fn is_exit_crop_settled(
    override_since: Option<(HwndKey, Instant)>,
    hwnd: HwndKey,
    now: Instant,
) -> bool {
    match override_since {
        Some((override_hwnd, ts)) if override_hwnd == hwnd => {
            now.saturating_duration_since(ts) >= EXIT_CROP_SETTLE_DELAY
        }
        _ => true,
    }
}

/// Sort windows front-to-back for occlusion tracking, placing `topmost_override` first
/// while preserving ascending `z_order` for all remaining windows.
#[inline]
pub(crate) fn sort_windows_for_occlusion(
    windows: &mut [&WindowEntry],
    topmost_override: Option<HwndKey>,
) {
    windows.sort_by_key(|w| {
        let rank = if topmost_override == Some(w.hwnd) {
            0u8
        } else {
            1u8
        };
        (rank, w.z_order)
    });
}

type DesktopSurfaceResult = (BgraBitmap, RectPx, Option<PathBuf>, Option<SystemTime>, Instant);

/// RAII guard that resets the background desktop-surface in-flight flag even on panic or early exit.
struct InFlightGuard(Arc<AtomicBool>);

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

pub struct CaptureManager {
    duplicator: DesktopDuplicator,
    desktop_backdrop: Option<CachedTexture>,
    desktop_backdrop_updated_at: Option<Instant>,
    desktop_surface_captured_at: Option<Instant>,
    desktop_surface_rx: Receiver<DesktopSurfaceResult>,
    desktop_surface_tx: Sender<DesktopSurfaceResult>,
    desktop_surface_in_flight: Arc<AtomicBool>,
    desktop_surface_refresh_interval: Option<Duration>,
    last_wallpaper_meta_check: Option<Instant>,
    wallpaper_tex: Option<GpuTexture>,
    wallpaper_path: Option<PathBuf>,
    wallpaper_mtime: Option<SystemTime>,
    window_textures: HashMap<HwndKey, CachedTexture>,
    async_pool: AsyncCapturePool,
    last_async_enqueue: HashMap<HwndKey, Instant>,
    own_overlay_hwnd: Option<HwndKey>,
    allow_dxgi_while_visible: bool,
    topmost_override_since: Option<(HwndKey, Instant)>,
    backdrop_gen: u64,
}

impl CaptureManager {
    pub fn new(_gpu: &GpuContext) -> Self {
        let (desktop_surface_tx, desktop_surface_rx) = unbounded();
        Self {
            duplicator: DesktopDuplicator::new(),
            desktop_backdrop: None,
            desktop_backdrop_updated_at: None,
            desktop_surface_captured_at: None,
            desktop_surface_rx,
            desktop_surface_tx,
            desktop_surface_in_flight: Arc::new(AtomicBool::new(false)),
            desktop_surface_refresh_interval: Some(Duration::from_secs(30)),
            last_wallpaper_meta_check: None,
            wallpaper_tex: None,
            wallpaper_path: None,
            wallpaper_mtime: None,
            window_textures: HashMap::new(),
            async_pool: AsyncCapturePool::new(),
            last_async_enqueue: HashMap::new(),
            own_overlay_hwnd: None,
            allow_dxgi_while_visible: true,
            topmost_override_since: None,
            backdrop_gen: 0,
        }
    }

    pub fn backdrop_generation(&self) -> u64 {
        self.backdrop_gen
    }

    pub fn poll_desktop_surface_only(&mut self, gpu: &GpuContext) -> bool {
        self.poll_desktop_surface_upload(gpu)
    }

    pub fn set_overlay_hwnd(&mut self, hwnd: HwndKey) {
        self.own_overlay_hwnd = Some(hwnd);
    }

    pub fn set_allow_dxgi_while_visible(&mut self, allow: bool) {
        self.allow_dxgi_while_visible = allow;
    }

    pub fn allow_dxgi_while_visible(&self) -> bool {
        self.allow_dxgi_while_visible
    }

    pub fn set_desktop_surface_refresh_secs(&mut self, secs: u64) {
        self.desktop_surface_refresh_interval = if secs == 0 {
            None
        } else {
            Some(Duration::from_secs(secs))
        };
    }

    pub fn handle_monitor_change(&mut self, rect_changed: bool, work_rect_changed: bool) {
        if rect_changed {
            self.desktop_backdrop = None;
            self.desktop_backdrop_updated_at = None;
        }
        if rect_changed || work_rect_changed {
            self.wallpaper_tex = None;
            self.desktop_surface_captured_at = None;
            self.backdrop_gen = self.backdrop_gen.wrapping_add(1);
        }
    }

    fn spawn_async_desktop_surface_refresh(
        &self,
        monitor_rect: RectPx,
        work_rect: RectPx,
        monitor_w: u32,
        monitor_h: u32,
        known_path: Option<PathBuf>,
        known_mtime: Option<SystemTime>,
    ) {
        if self
            .desktop_surface_in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }

        let guard = InFlightGuard(Arc::clone(&self.desktop_surface_in_flight));
        let tx = self.desktop_surface_tx.clone();
        let _ = std::thread::Builder::new()
            .name("flowstage-desktop-bg".to_string())
            .spawn(move || {
                let _guard = guard;
                let (path, mtime) = if known_path.is_some() {
                    let mtime = known_mtime.or_else(|| {
                        known_path
                            .as_deref()
                            .and_then(|p| std::fs::metadata(p).and_then(|m| m.modified()).ok())
                    });
                    (known_path, mtime)
                } else {
                    let p = query_desktop_wallpaper_path();
                    let m = p
                        .as_deref()
                        .and_then(|path| std::fs::metadata(path).and_then(|meta| meta.modified()).ok());
                    (p, m)
                };

                let active_work = if work_rect.is_valid() {
                    work_rect
                } else {
                    monitor_rect
                };
                let surface = capture_desktop_surface_with_icons_lazy(
                    monitor_rect,
                    work_rect,
                    || {
                        path.as_deref()
                            .and_then(|p| load_wallpaper_bitmap(p, monitor_w, monitor_h))
                            .unwrap_or_else(solid_desktop_color_bitmap)
                    },
                );
                let _ = tx.send((surface, active_work, path, mtime, Instant::now()));
            });
    }

    /// Asynchronously pre-warm the desktop wallpaper + icons texture off the main thread
    /// so startup and the first `Win + Tab` activation never stall on `Progman`/WIC.
    pub fn prewarm_desktop_surface_async(&mut self, gpu: &GpuContext) {
        self.spawn_async_desktop_surface_refresh(
            gpu.monitor.rect,
            gpu.monitor.work_rect,
            gpu.monitor.width,
            gpu.monitor.height,
            None,
            None,
        );
    }

    fn poll_desktop_surface_upload(&mut self, gpu: &GpuContext) -> bool {
        let mut latest: Option<DesktopSurfaceResult> = None;
        while let Ok(item) = self.desktop_surface_rx.try_recv() {
            latest = Some(item);
        }
        let Some((bmp, captured_work_rect, path, mtime, captured_at)) = latest else {
            return false;
        };
        let expected_rect = if gpu.monitor.work_rect.is_valid() {
            gpu.monitor.work_rect
        } else {
            gpu.monitor.rect
        };
        if captured_work_rect != expected_rect {
            // Discard stale async desktop surface captured before a work-area/display change.
            return false;
        }
        if let Ok(tex) = GpuContext::upload_bgra_bitmap(&gpu.device, &bmp) {
            self.wallpaper_tex = Some(tex);
            self.wallpaper_path = path;
            self.wallpaper_mtime = mtime;
            self.desktop_surface_captured_at = Some(captured_at);
            self.last_wallpaper_meta_check = Some(captured_at);
            self.backdrop_gen = self.backdrop_gen.wrapping_add(1);
            true
        } else {
            false
        }
    }

    fn refresh_desktop_surface_texture(&mut self, gpu: &GpuContext, now: Instant) {
        let current_path = self.wallpaper_path.as_deref();
        let surface = capture_desktop_surface_with_icons_lazy(
            gpu.monitor.rect,
            gpu.monitor.work_rect,
            || {
                current_path
                    .and_then(|p| load_wallpaper_bitmap(p, gpu.monitor.width, gpu.monitor.height))
                    .unwrap_or_else(solid_desktop_color_bitmap)
            },
        );
        if let Ok(tex) = GpuContext::upload_bgra_bitmap(&gpu.device, &surface) {
            self.wallpaper_tex = Some(tex);
            self.desktop_surface_captured_at = Some(now);
            self.backdrop_gen = self.backdrop_gen.wrapping_add(1);
        }
    }

    pub fn refresh_wallpaper_if_changed(&mut self, gpu: &GpuContext) {
        let current_path = query_desktop_wallpaper_path();
        let current_mtime = current_path
            .as_deref()
            .and_then(|p| std::fs::metadata(p).and_then(|m| m.modified()).ok());

        if self.wallpaper_tex.is_some()
            && self.wallpaper_path == current_path
            && self.wallpaper_mtime == current_mtime
        {
            return;
        }

        self.wallpaper_path = current_path;
        self.wallpaper_mtime = current_mtime;
        self.refresh_desktop_surface_texture(gpu, Instant::now());
    }

    pub fn wallpaper_texture(&self) -> Option<&GpuTexture> {
        self.wallpaper_tex.as_ref()
    }

    /// Lightweight backdrop-only capture for `Alt+Tab` open: updates `desktop_backdrop` for the
    /// frosted glass HUD without cropping or enqueuing `PrintWindow` jobs for every background
    /// window (which otherwise floods UMA RAM and background worker queues when no preview tray
    /// is expanded).
    pub fn capture_desktop_backdrop_only(&mut self, gpu: &GpuContext) {
        self.topmost_override_since = None;
        let now = Instant::now();
        self.poll_desktop_surface_upload(gpu);

        let outcome = self
            .duplicator
            .acquire_into(gpu, &mut self.desktop_backdrop);
        let need_gdi_fallback = match outcome {
            AcquireOutcome::Updated => {
                if self.desktop_backdrop.is_some() {
                    self.desktop_backdrop_updated_at = Some(now);
                    self.backdrop_gen = self.backdrop_gen.wrapping_add(1);
                    false
                } else {
                    true
                }
            }
            AcquireOutcome::Timeout | AcquireOutcome::Unavailable => true,
        };

        if need_gdi_fallback {
            if let Some(bmp) = capture_desktop_gdi(gpu.monitor.rect) {
                if let Ok(tex) = GpuContext::upload_bgra_bitmap(&gpu.device, &bmp) {
                    self.desktop_backdrop = Some(CachedTexture::immutable(tex));
                    self.desktop_backdrop_updated_at = Some(Instant::now());
                    self.backdrop_gen = self.backdrop_gen.wrapping_add(1);
                }
            }
        }
    }

    pub fn capture_desktop_and_visible(
        &mut self,
        gpu: &GpuContext,
        groups: &[AppGroup],
    ) -> Vec<HwndKey> {
        self.topmost_override_since = None;
        let now = Instant::now();

        self.poll_desktop_surface_upload(gpu);
        if self.wallpaper_tex.is_none() {
            // Cold fallback: ensure Frame 0 always has a wallpaper even if triggered
            // immediately after launch before async pre-warm completes.
            self.refresh_wallpaper_if_changed(gpu);
            if self.wallpaper_tex.is_none() {
                self.refresh_desktop_surface_texture(gpu, now);
            }
            self.last_wallpaper_meta_check = Some(now);
        }
        // Defer periodic 30s `Progman` desktop-surface refreshes out of the cold-wake hot path
        // (handled by `maybe_refresh_desktop_surface_async` once the overlay is settled) so
        // `PrintWindow(Progman)` never stalls DWM during a 180Hz Mission Control entry animation.
        let outcome = self
            .duplicator
            .acquire_into(gpu, &mut self.desktop_backdrop);

        let mut can_crop_from_backdrop = false;
        let need_gdi_fallback = match outcome {
            AcquireOutcome::Updated => {
                if self.desktop_backdrop.is_some() {
                    self.desktop_backdrop_updated_at = Some(now);
                    self.backdrop_gen = self.backdrop_gen.wrapping_add(1);
                    can_crop_from_backdrop = true;
                    false
                } else {
                    true
                }
            }
            AcquireOutcome::Timeout | AcquireOutcome::Unavailable => true,
        };

        // Degrade gracefully when DXGI duplication is unavailable, hasn't presented yet,
        // or timed out so a stale backdrop from an earlier session is never cropped.
        if need_gdi_fallback {
            if let Some(bmp) = capture_desktop_gdi(gpu.monitor.rect) {
                if let Ok(tex) = GpuContext::upload_bgra_bitmap(&gpu.device, &bmp) {
                    self.desktop_backdrop = Some(CachedTexture::immutable(tex));
                    self.desktop_backdrop_updated_at = Some(Instant::now());
                    self.backdrop_gen = self.backdrop_gen.wrapping_add(1);
                    can_crop_from_backdrop = true;
                }
            }
        }

        // Collect all windows across groups sorted by ascending z_order (0 = topmost).
        let mut windows: Vec<&WindowEntry> =
            groups.iter().flat_map(|g| g.windows.iter()).collect();
        sort_windows_for_occlusion(&mut windows, None);

        let mut occluders: Vec<RectPx> = Vec::with_capacity(windows.len());
        let mut desktop_visible_hwnds: Vec<HwndKey> = Vec::new();

        for win in windows {
            if win.is_minimized {
                // Enqueue to background pool (worker skips IsIconic to preserve cached live snapshot).
                self.async_pool.enqueue(win.hwnd);
                continue;
            }

            if let Some(clamped) = win.rect.clamp_to(gpu.monitor.rect) {
                let occluded = is_rect_occluded(clamped, &occluders);
                let completely_covered =
                    occluded && is_rect_completely_covered(clamped, &occluders);
                if !completely_covered {
                    desktop_visible_hwnds.push(win.hwnd);
                }
                let croppable_on_screen = is_window_croppable_from_monitor(
                    win.rect,
                    win.is_maximized,
                    gpu.monitor.rect,
                );
                let physically_unoccluded = !occluded
                    && is_hwnd_physically_unoccluded_on_monitor(
                        win.hwnd,
                        clamped,
                        Some(gpu.monitor.rect),
                        self.own_overlay_hwnd,
                    );

                if !win.has_custom_shape
                    && croppable_on_screen
                    && can_crop_from_backdrop
                    && physically_unoccluded
                {
                    let mut cropped = false;
                    if let Some(backdrop) = self.desktop_backdrop.as_ref() {
                        let mut slot = self.window_textures.remove(&win.hwnd);
                        cropped = crop_window_from_backdrop(gpu, backdrop, clamped, &mut slot);
                        if let Some(tex) = slot {
                            self.window_textures.insert(win.hwnd, tex);
                        }
                    }
                    if !cropped {
                        self.async_pool.enqueue_priority(win.hwnd);
                    }
                } else if !occluded {
                    if !self.window_textures.contains_key(&win.hwnd)
                        && !win.has_custom_shape
                        && croppable_on_screen
                        && can_crop_from_backdrop
                    {
                        if let Some(backdrop) = self.desktop_backdrop.as_ref() {
                            let mut slot = None;
                            let _ = crop_window_from_backdrop(gpu, backdrop, clamped, &mut slot);
                            if let Some(tex) = slot {
                                self.window_textures.insert(win.hwnd, tex);
                            }
                        }
                    }
                    self.async_pool.enqueue_priority(win.hwnd);
                } else if !completely_covered {
                    self.async_pool.enqueue_priority(win.hwnd);
                } else if !self.window_textures.contains_key(&win.hwnd) {
                    self.async_pool.enqueue_priority(win.hwnd);
                } else {
                    self.async_pool.enqueue(win.hwnd);
                }

                occluders.push(clamped);
            } else if !self.window_textures.contains_key(&win.hwnd) {
                self.async_pool.enqueue_priority(win.hwnd);
            } else {
                self.async_pool.enqueue(win.hwnd);
            }
        }

        desktop_visible_hwnds
    }

    /// Refresh live thumbnails for `target_hwnds` while the overlay is open without stalling the 180Hz loop.
    ///
    /// - Non-occluded rectangular windows fully inside the monitor are zero-copy cropped at 60 FPS whenever non-blocking DXGI updates.
    /// - Occluded, custom-shaped, partially/fully off-monitor, or non-DXGI windows are throttled to `min_async_interval_ms` via `AsyncCapturePool`.
    #[allow(dead_code)]
    pub fn refresh_live_windows(
        &mut self,
        gpu: &GpuContext,
        groups: &[AppGroup],
        target_hwnds: &[HwndKey],
        min_async_interval_ms: u64,
        now: Instant,
    ) -> bool {
        self.refresh_live_windows_ex(
            gpu,
            groups,
            target_hwnds,
            min_async_interval_ms,
            true,
            None,
            now,
        )
    }

    /// Extended live window refresh with control over background `PrintWindow` fallback and
    /// optional `topmost_override` window promotion during exit transitions.
    #[allow(clippy::too_many_arguments)]
    pub fn refresh_live_windows_ex(
        &mut self,
        gpu: &GpuContext,
        groups: &[AppGroup],
        target_hwnds: &[HwndKey],
        min_async_interval_ms: u64,
        allow_print_window: bool,
        topmost_override: Option<HwndKey>,
        now: Instant,
    ) -> bool {
        if let Some(top) = topmost_override {
            if self.topmost_override_since.map(|(h, _)| h) != Some(top) {
                self.topmost_override_since = Some((top, now));
            }
        } else {
            self.topmost_override_since = None;
        }

        if target_hwnds.is_empty() {
            return false;
        }

        let target_set: HashSet<HwndKey> = target_hwnds.iter().copied().collect();

        // Step A (60 FPS zero-copy GPU path): never block the 180Hz render loop.
        // Skip DXGI while our overlay is visible in screen-recording mode (`exclude_from_capture == false`)
        // to avoid recursively capturing FlowStage's own blurred overlay into topmost cards.
        let dxgi_updated = if self.allow_dxgi_while_visible {
            self.duplicator
                .acquire_into_nonblocking(gpu, &mut self.desktop_backdrop)
                == AcquireOutcome::Updated
        } else {
            false
        };

        if dxgi_updated {
            self.desktop_backdrop_updated_at = Some(now);
            self.backdrop_gen = self.backdrop_gen.wrapping_add(1);
        }

        // Collect all windows across groups sorted by ascending z_order (0 = topmost),
        // promoting `topmost_override` to rank 0 so returning windows are treated as unobstructed.
        let mut windows: Vec<&WindowEntry> =
            groups.iter().flat_map(|g| g.windows.iter()).collect();
        sort_windows_for_occlusion(&mut windows, topmost_override);

        let mut occluders: Vec<RectPx> = Vec::with_capacity(windows.len());
        let mut any_gpu_updated = false;
        let min_interval = Duration::from_millis(min_async_interval_ms);

        for win in windows {
            if win.is_minimized {
                continue;
            }

            let clamped_opt = win.rect.clamp_to(gpu.monitor.rect);

            if target_set.contains(&win.hwnd) {
                let mut cropped = false;
                let croppable_on_screen = is_window_croppable_from_monitor(
                    win.rect,
                    win.is_maximized,
                    gpu.monitor.rect,
                );
                if self.allow_dxgi_while_visible
                    && !win.has_custom_shape
                    && croppable_on_screen
                    && dxgi_updated
                    && is_exit_crop_settled(self.topmost_override_since, win.hwnd, now)
                {
                    if let Some(clamped) = clamped_opt {
                        if !is_rect_occluded(clamped, &occluders)
                            && is_hwnd_physically_unoccluded_on_monitor(
                                win.hwnd,
                                clamped,
                                Some(gpu.monitor.rect),
                                self.own_overlay_hwnd,
                            )
                        {
                            if let Some(backdrop) = self.desktop_backdrop.as_ref() {
                                let mut slot = self.window_textures.remove(&win.hwnd);
                                cropped =
                                    crop_window_from_backdrop(gpu, backdrop, clamped, &mut slot);
                                if let Some(tex) = slot {
                                    self.window_textures.insert(win.hwnd, tex);
                                }
                                if cropped {
                                    any_gpu_updated = true;
                                }
                            }
                        }
                    }
                }

                if !cropped && allow_print_window {
                    let should_enqueue = match self.last_async_enqueue.get(&win.hwnd) {
                        None => true,
                        Some(&prev) => now.saturating_duration_since(prev) >= min_interval,
                    };
                    if should_enqueue {
                        self.last_async_enqueue.insert(win.hwnd, now);
                        self.async_pool.enqueue(win.hwnd);
                    }
                }
            }

            if let Some(clamped) = clamped_opt {
                occluders.push(clamped);
            }
        }

        any_gpu_updated
    }

    fn upload_or_update_window_bitmap(
        &mut self,
        gpu: &GpuContext,
        hwnd: HwndKey,
        bitmap: &BgraBitmap,
    ) -> bool {
        if let Some(existing) = self.window_textures.get_mut(&hwnd) {
            if existing.is_copy_target
                && existing.format
                    == windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM
                && GpuContext::update_bgra_texture_in_place(gpu, &mut existing.gpu, bitmap)
            {
                return true;
            }
        }
        if let Ok(tex) = GpuContext::upload_bgra_bitmap_mipmapped(gpu, bitmap) {
            let cached = if GpuContext::mip_levels_for_size(bitmap.width, bitmap.height) > 1 {
                CachedTexture::updatable(tex)
            } else {
                CachedTexture::immutable(tex)
            };
            self.window_textures.insert(hwnd, cached);
            true
        } else {
            false
        }
    }

    pub fn poll_async_uploads(&mut self, gpu: &GpuContext) -> bool {
        let mut updated = self.poll_desktop_surface_upload(gpu);
        for _ in 0..MAX_ASYNC_UPLOADS_PER_FRAME {
            let Some(item) = self.async_pool.try_recv() else {
                break;
            };
            if self.upload_or_update_window_bitmap(gpu, item.hwnd, &item.bitmap) {
                updated = true;
            }
        }
        updated
    }

    fn drain_async_uploads(&mut self, gpu: &GpuContext) -> bool {
        let mut updated = self.poll_desktop_surface_upload(gpu);
        while let Some(item) = self.async_pool.try_recv() {
            if self.upload_or_update_window_bitmap(gpu, item.hwnd, &item.bitmap) {
                updated = true;
            }
        }
        updated
    }

    /// Upload up to `max_uploads` finished background window bitmaps per frame so missing-texture
    /// windows appear promptly during Mission Control entry flight without spiking any single frame.
    pub fn poll_async_uploads_budgeted(&mut self, gpu: &GpuContext, max_uploads: usize) -> bool {
        let mut updated = self.poll_desktop_surface_upload(gpu);
        let mut uploaded = 0usize;
        while uploaded < max_uploads {
            let Some(item) = self.async_pool.try_recv() else {
                break;
            };
            if self.upload_or_update_window_bitmap(gpu, item.hwnd, &item.bitmap) {
                updated = true;
                uploaded += 1;
            }
        }
        updated
    }

    /// Returns `true` when any non-minimized window in `groups` currently lacks a GPU texture
    /// AND still has a capture job in flight or a finished bitmap awaiting GPU upload.
    pub fn has_pending_missing_textures(&self, groups: &[AppGroup]) -> bool {
        let missing: Vec<HwndKey> = groups
            .iter()
            .flat_map(|g| g.windows.iter())
            .filter(|w| !w.is_minimized && !self.window_textures.contains_key(&w.hwnd))
            .map(|w| w.hwnd)
            .collect();
        if missing.is_empty() {
            return false;
        }
        self.async_pool.has_any_in_flight(&missing) || self.async_pool.has_pending_results()
    }

    /// Periodically trigger background desktop-surface (`Progman`/wallpaper) refresh when
    /// the overlay is settled, keeping cold-wake animations completely free of `Progman` stalls.
    pub fn maybe_refresh_desktop_surface_async(&mut self, gpu: &GpuContext, now: Instant) {
        if self.wallpaper_tex.is_none() {
            return;
        }
        let interval_due = self.desktop_surface_refresh_interval.is_some_and(|interval| {
            self.desktop_surface_captured_at
                .is_none_or(|t| now.saturating_duration_since(t) >= interval)
        });
        if interval_due {
            self.last_wallpaper_meta_check = Some(now);
            self.spawn_async_desktop_surface_refresh(
                gpu.monitor.rect,
                gpu.monitor.work_rect,
                gpu.monitor.width,
                gpu.monitor.height,
                None,
                None,
            );
            return;
        }
        const WALLPAPER_META_CHECK_INTERVAL: Duration = Duration::from_secs(5);
        let should_check_meta = self.last_wallpaper_meta_check.is_none_or(|t| {
            now.saturating_duration_since(t) >= WALLPAPER_META_CHECK_INTERVAL
        });
        if should_check_meta {
            self.last_wallpaper_meta_check = Some(now);
            let current_path = query_desktop_wallpaper_path();
            let current_mtime = current_path
                .as_deref()
                .and_then(|p| std::fs::metadata(p).and_then(|m| m.modified()).ok());
            if current_path != self.wallpaper_path || current_mtime != self.wallpaper_mtime {
                self.spawn_async_desktop_surface_refresh(
                    gpu.monitor.rect,
                    gpu.monitor.work_rect,
                    gpu.monitor.width,
                    gpu.monitor.height,
                    current_path,
                    current_mtime,
                );
            }
        }
    }

    /// Pause or resume background `PrintWindow` workers during active 180Hz animation bursts.
    pub fn set_async_capture_paused(&self, paused: bool) {
        self.async_pool.set_paused(paused);
    }

    /// Cancel queued `PrintWindow` jobs and drop unconsumed bitmaps when the overlay hides.
    pub fn cancel_pending_async_captures(&self) {
        self.async_pool.set_paused(false);
        self.async_pool.clear_pending_and_results();
    }

    pub fn desktop_backdrop(&self) -> Option<&GpuTexture> {
        self.desktop_backdrop.as_ref().map(|c| &c.gpu)
    }

    pub fn has_window_texture(&self, hwnd: HwndKey) -> bool {
        self.window_textures.contains_key(&hwnd)
    }

    /// Briefly pre-warm missing window captures before Frame 0 so occluded background windows
    /// already have live GPU textures when Mission Control starts its shrink animation.
    pub fn wait_initial_captures(
        &mut self,
        gpu: &GpuContext,
        needed_hwnds: &[HwndKey],
        max_wait_ms: u64,
    ) {
        let missing: Vec<HwndKey> = needed_hwnds
            .iter()
            .copied()
            .filter(|hwnd| !self.has_window_texture(*hwnd))
            .collect();
        if missing.is_empty() || max_wait_ms == 0 {
            return;
        }

        let deadline = Instant::now() + Duration::from_millis(max_wait_ms);
        loop {
            self.drain_async_uploads(gpu);
            let still_missing: Vec<HwndKey> = missing
                .iter()
                .copied()
                .filter(|hwnd| !self.has_window_texture(*hwnd))
                .collect();
            if still_missing.is_empty() {
                break;
            }
            // Stop waiting immediately if all remaining missing windows have already finished
            // (e.g. returned None from PrintWindow) instead of sleeping until the full deadline.
            if !self.async_pool.has_any_in_flight(&still_missing) {
                self.drain_async_uploads(gpu);
                break;
            }
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let remaining = deadline.saturating_duration_since(now);
            std::thread::sleep(remaining.min(Duration::from_millis(1)));
        }
    }

    pub fn window_texture(&self, hwnd: HwndKey) -> Option<&GpuTexture> {
        self.window_textures.get(&hwnd).map(|c| &c.gpu)
    }

    pub fn evict_closed(&mut self, valid_hwnds: &[HwndKey]) {
        let valid_set: HashSet<HwndKey> = valid_hwnds.iter().copied().collect();
        self.window_textures
            .retain(|hwnd, _| valid_set.contains(hwnd));
        self.last_async_enqueue
            .retain(|hwnd, _| valid_set.contains(hwnd));
    }

    /// Release per-window GPU textures, desktop backdrop, cached enqueue timestamps, and DXGI
    /// desktop duplication state while the overlay is hidden so idle memory stays minimal.
    ///
    /// Keeps `wallpaper_tex`, `wallpaper_path`, `wallpaper_mtime`, and `desktop_surface_captured_at`
    /// warm across idle trims to avoid a 20–40ms WIC decode + `Progman` capture stall on cold wake.
    #[allow(dead_code)]
    pub fn trim_idle_resources(&mut self) {
        self.window_textures.clear();
        self.window_textures.shrink_to_fit();
        self.desktop_backdrop = None;
        self.desktop_backdrop_updated_at = None;
        self.last_async_enqueue.clear();
        self.last_async_enqueue.shrink_to_fit();
        self.topmost_override_since = None;
        self.async_pool.clear_pending_and_results();
        self.duplicator.release_idle();
        self.backdrop_gen = self.backdrop_gen.wrapping_add(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MONITOR: RectPx = RectPx::new(0, 0, 2560, 1600);

    #[test]
    fn fully_inside_monitor_accepts_contained_and_exact_bounds() {
        assert!(is_fully_inside_monitor(
            RectPx::new(120, 80, 1320, 880),
            MONITOR
        ));
        // Maximized window with taskbar work-area height (Win11 DWMWA_EXTENDED_FRAME_BOUNDS).
        assert!(is_fully_inside_monitor(
            RectPx::new(0, 0, 2560, 1528),
            MONITOR
        ));
        // Exact full monitor bounds.
        assert!(is_fully_inside_monitor(MONITOR, MONITOR));
    }

    #[test]
    fn fully_inside_monitor_rejects_partially_off_screen_edges() {
        // Off right edge.
        assert!(!is_fully_inside_monitor(
            RectPx::new(1800, 100, 3000, 900),
            MONITOR
        ));
        // Off left edge.
        assert!(!is_fully_inside_monitor(
            RectPx::new(-200, 100, 1000, 900),
            MONITOR
        ));
        // Off top edge.
        assert!(!is_fully_inside_monitor(
            RectPx::new(100, -50, 1300, 850),
            MONITOR
        ));
        // Off bottom edge.
        assert!(!is_fully_inside_monitor(
            RectPx::new(100, 1000, 1300, 1800),
            MONITOR
        ));
        // Slightly negative maximized border.
        assert!(!is_fully_inside_monitor(
            RectPx::new(-1, 0, 2560, 1528),
            MONITOR
        ));
    }

    #[test]
    fn fully_inside_monitor_rejects_invalid_and_handles_negative_origin_monitors() {
        assert!(!is_fully_inside_monitor(
            RectPx::new(100, 100, 100, 500),
            MONITOR
        ));
        assert!(!is_fully_inside_monitor(
            RectPx::new(400, 400, 200, 500),
            MONITOR
        ));

        let left_monitor = RectPx::new(-1920, 0, 0, 1080);
        assert!(is_fully_inside_monitor(
            RectPx::new(-1800, 50, -100, 900),
            left_monitor
        ));
        assert!(!is_fully_inside_monitor(
            RectPx::new(-1800, 50, 1, 900),
            left_monitor
        ));
    }

    #[test]
    fn window_croppable_from_monitor_accepts_maximized_invisible_border_overhang() {
        // Maximized Electron/Chromium window with -8px invisible resize borders.
        assert!(is_window_croppable_from_monitor(
            RectPx::new(-8, -8, 2568, 1536),
            true,
            MONITOR
        ));
        // Maximized high-DPI window with -16px and -24px (200% DPI) overhang.
        assert!(is_window_croppable_from_monitor(
            RectPx::new(-16, -16, 2576, 1616),
            true,
            MONITOR
        ));
        assert!(is_window_croppable_from_monitor(
            RectPx::new(-24, -24, 2584, 1624),
            true,
            MONITOR
        ));
        // Maximized 300% DPI boundary (at MAXIMIZED_BORDER_OVERHANG_PX = 32).
        assert!(is_window_croppable_from_monitor(
            RectPx::new(-32, -32, 2592, 1632),
            true,
            MONITOR
        ));
        // Negative-origin monitor with maximized overhang.
        let left_monitor = RectPx::new(-1920, 0, 0, 1080);
        assert!(is_window_croppable_from_monitor(
            RectPx::new(-1928, -8, 8, 1040),
            true,
            left_monitor
        ));
    }

    #[test]
    fn window_croppable_from_monitor_rejects_excessive_maximized_overhang() {
        // -40px overhang exceeds the 32px maximized tolerance.
        assert!(!is_window_croppable_from_monitor(
            RectPx::new(-40, -40, 2600, 1640),
            true,
            MONITOR
        ));
        assert!(!is_window_croppable_from_monitor(
            RectPx::new(-40, 0, 2560, 1528),
            true,
            MONITOR
        ));
        assert!(!is_window_croppable_from_monitor(
            RectPx::new(0, 0, 2600, 1528),
            true,
            MONITOR
        ));
    }

    #[test]
    fn window_croppable_from_monitor_handles_non_maximized_snapped_and_offscreen_windows() {
        // Subtle -1px / -2px snapped or DWM rounding overhang is accepted.
        assert!(is_window_croppable_from_monitor(
            RectPx::new(-1, 0, 1280, 1528),
            false,
            MONITOR
        ));
        assert!(is_window_croppable_from_monitor(
            RectPx::new(-2, -2, 2562, 1602),
            false,
            MONITOR
        ));
        // Non-maximized borderless full-work-area Electron window with slight DPI border overhang.
        assert!(is_window_croppable_from_monitor(
            RectPx::new(-12, -12, 2572, 1540),
            false,
            MONITOR
        ));
        // Floating non-maximized window dragged slightly off-screen (-8px) or far off-screen (-200px) is rejected.
        assert!(!is_window_croppable_from_monitor(
            RectPx::new(-8, 100, 1200, 900),
            false,
            MONITOR
        ));
        assert!(!is_window_croppable_from_monitor(
            RectPx::new(-200, 100, 1000, 900),
            false,
            MONITOR
        ));
    }

    #[test]
    fn window_croppable_from_monitor_rejects_invalid_rects() {
        // Zero-width or inverted window rects.
        assert!(!is_window_croppable_from_monitor(
            RectPx::new(100, 100, 100, 500),
            true,
            MONITOR
        ));
        assert!(!is_window_croppable_from_monitor(
            RectPx::new(400, 400, 200, 500),
            false,
            MONITOR
        ));
        // Invalid monitor rect.
        assert!(!is_window_croppable_from_monitor(
            RectPx::new(100, 100, 500, 500),
            true,
            RectPx::new(0, 0, 0, 1600)
        ));
    }

    #[test]
    fn exit_crop_settle_guard_respects_65ms_window() {
        let now = Instant::now();
        let target = HwndKey(10);
        let other = HwndKey(20);

        assert!(is_exit_crop_settled(None, target, now));
        assert!(is_exit_crop_settled(Some((other, now)), target, now));
        assert!(!is_exit_crop_settled(
            Some((target, now.checked_sub(Duration::from_millis(30)).unwrap())),
            target,
            now
        ));
        assert!(!is_exit_crop_settled(
            Some((target, now.checked_sub(Duration::from_millis(64)).unwrap())),
            target,
            now
        ));
        assert!(is_exit_crop_settled(
            Some((target, now.checked_sub(Duration::from_millis(65)).unwrap())),
            target,
            now
        ));
        assert!(is_exit_crop_settled(
            Some((target, now.checked_sub(Duration::from_millis(120)).unwrap())),
            target,
            now
        ));
    }

    fn make_test_window(hwnd: isize, z_order: usize) -> WindowEntry {
        WindowEntry {
            hwnd: HwndKey(hwnd),
            pid: 1000 + hwnd as u32,
            app_id: crate::types::AppId::new("test.app"),
            app_name: "Test".to_string(),
            title: format!("Window {hwnd}"),
            exe_path: None,
            aumid: None,
            rect: RectPx::new(0, 0, 800, 600),
            is_minimized: false,
            is_maximized: false,
            corner_radius_dp: 8.0,
            has_custom_shape: false,
            z_order,
        }
    }

    #[test]
    fn sort_windows_for_occlusion_promotes_topmost_override_and_preserves_z_order() {
        let w1 = make_test_window(10, 2);
        let w2 = make_test_window(20, 0);
        let w3 = make_test_window(30, 5);
        let w4 = make_test_window(40, 1);

        let mut list = vec![&w1, &w2, &w3, &w4];
        sort_windows_for_occlusion(&mut list, None);
        let order_default: Vec<isize> = list.iter().map(|w| w.hwnd.0).collect();
        assert_eq!(order_default, vec![20, 40, 10, 30]);

        let mut list_override = vec![&w1, &w2, &w3, &w4];
        sort_windows_for_occlusion(&mut list_override, Some(HwndKey(30)));
        let order_override: Vec<isize> = list_override.iter().map(|w| w.hwnd.0).collect();
        assert_eq!(order_override, vec![30, 20, 40, 10]);
    }

    #[test]
    fn capture_manager_lazy_init_and_trim_idle_resources_reset_state() {
        let gpu = GpuContext::new_for_primary_monitor().expect("GPU init for capture test");
        let mut mgr = CaptureManager::new(&gpu);

        // CaptureManager::new stays lazy without decoding wallpaper or capturing Progman.
        assert!(mgr.wallpaper_texture().is_none());
        assert!(mgr.desktop_backdrop().is_none());
        assert!(mgr.window_textures.is_empty());
        assert!(mgr.desktop_surface_captured_at.is_none());

        let bmp = solid_desktop_color_bitmap();
        let tex_win = GpuContext::upload_bgra_bitmap(&gpu.device, &bmp).expect("upload win tex");
        let tex_backdrop =
            GpuContext::upload_bgra_bitmap(&gpu.device, &bmp).expect("upload backdrop tex");
        let tex_wall =
            GpuContext::upload_bgra_bitmap(&gpu.device, &bmp).expect("upload wallpaper tex");

        let now = Instant::now();
        let hwnd = HwndKey(12345);
        mgr.window_textures
            .insert(hwnd, CachedTexture::immutable(tex_win));
        mgr.desktop_backdrop = Some(CachedTexture::immutable(tex_backdrop));
        mgr.desktop_backdrop_updated_at = Some(now);
        mgr.wallpaper_tex = Some(tex_wall);
        mgr.desktop_surface_captured_at = Some(now);
        mgr.last_async_enqueue.insert(hwnd, now);
        mgr.topmost_override_since = Some((hwnd, now));

        assert!(mgr.has_window_texture(hwnd));
        assert!(mgr.desktop_backdrop().is_some());
        assert!(mgr.wallpaper_texture().is_some());

        mgr.trim_idle_resources();

        assert!(mgr.window_textures.is_empty());
        assert!(!mgr.has_window_texture(hwnd));
        assert!(mgr.desktop_backdrop.is_none());
        assert!(mgr.desktop_backdrop().is_none());
        assert!(mgr.desktop_backdrop_updated_at.is_none());
        // Wallpaper surface stays warm across idle trims to eliminate cold-wake WIC/Progman stalls.
        assert!(mgr.wallpaper_tex.is_some());
        assert!(mgr.wallpaper_texture().is_some());
        assert_eq!(mgr.desktop_surface_captured_at, Some(now));
        assert!(mgr.last_async_enqueue.is_empty());
        assert!(mgr.topmost_override_since.is_none());
    }

    #[test]
    fn wait_initial_captures_returns_immediately_when_empty_or_zero_timeout() {
        let gpu = GpuContext::new_for_primary_monitor().expect("GPU init for capture test");
        let mut mgr = CaptureManager::new(&gpu);

        let start = Instant::now();
        // Empty target slice must return immediately even with a long timeout.
        mgr.wait_initial_captures(&gpu, &[], 5_000);
        // Zero timeout must return immediately even when the target HWND is missing.
        mgr.wait_initial_captures(&gpu, &[HwndKey(999_999)], 0);
        assert!(
            start.elapsed() < Duration::from_millis(100),
            "wait_initial_captures blocked unexpectedly: {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn allow_dxgi_while_visible_defaults_true_and_toggles() {
        let gpu = GpuContext::new_for_primary_monitor().expect("GPU init for capture test");
        let mut mgr = CaptureManager::new(&gpu);

        assert!(mgr.allow_dxgi_while_visible());
        mgr.set_allow_dxgi_while_visible(false);
        assert!(!mgr.allow_dxgi_while_visible());
        mgr.set_allow_dxgi_while_visible(true);
        assert!(mgr.allow_dxgi_while_visible());
    }

    #[test]
    fn desktop_surface_refresh_interval_and_async_upload_work() {
        let gpu = GpuContext::new_for_primary_monitor().expect("GPU init for capture test");
        let mut mgr = CaptureManager::new(&gpu);

        assert_eq!(
            mgr.desktop_surface_refresh_interval,
            Some(Duration::from_secs(30))
        );
        mgr.set_desktop_surface_refresh_secs(0);
        assert_eq!(mgr.desktop_surface_refresh_interval, None);
        mgr.set_desktop_surface_refresh_secs(45);
        assert_eq!(
            mgr.desktop_surface_refresh_interval,
            Some(Duration::from_secs(45))
        );

        let bmp = solid_desktop_color_bitmap();
        let captured_at = Instant::now();
        let path = Some(PathBuf::from("C:\\fake\\wallpaper.jpg"));
        let expected_work = if gpu.monitor.work_rect.is_valid() {
            gpu.monitor.work_rect
        } else {
            gpu.monitor.rect
        };
        let stale_work = RectPx::new(
            expected_work.left,
            expected_work.top,
            expected_work.right,
            expected_work.bottom + 48,
        );
        let _ = mgr.desktop_surface_tx.send((
            bmp.clone(),
            stale_work,
            path.clone(),
            None,
            captured_at,
        ));
        assert!(!mgr.poll_async_uploads(&gpu));
        assert!(mgr.wallpaper_texture().is_none());

        let _ = mgr.desktop_surface_tx.send((
            bmp,
            expected_work,
            path.clone(),
            None,
            captured_at,
        ));

        assert!(mgr.poll_async_uploads(&gpu));
        assert!(mgr.wallpaper_texture().is_some());
        assert_eq!(mgr.wallpaper_path, path);
        assert_eq!(mgr.desktop_surface_captured_at, Some(captured_at));
        assert!(!mgr.poll_async_uploads(&gpu));

        let gen_before = mgr.backdrop_generation();
        mgr.handle_monitor_change(false, true);
        assert!(mgr.wallpaper_texture().is_none());
        assert_eq!(mgr.backdrop_generation(), gen_before + 1);
    }
}
