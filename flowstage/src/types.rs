//! Shared data contracts across all FlowStage modules.
//! Locked by the architect in Stage 0 so parallel subagents integrate cleanly.
#![allow(dead_code)]

use std::time::Instant;
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Direct3D11::{ID3D11ShaderResourceView, ID3D11Texture2D};

/// Physical pixel rectangle in virtual/desktop screen coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RectPx {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl RectPx {
    pub const fn new(left: i32, top: i32, right: i32, bottom: i32) -> Self {
        Self {
            left,
            top,
            right,
            bottom,
        }
    }

    pub const fn from_win32(r: RECT) -> Self {
        Self {
            left: r.left,
            top: r.top,
            right: r.right,
            bottom: r.bottom,
        }
    }

    pub const fn width(&self) -> i32 {
        self.right - self.left
    }

    pub const fn height(&self) -> i32 {
        self.bottom - self.top
    }

    pub const fn is_valid(&self) -> bool {
        self.width() > 0 && self.height() > 0
    }

    pub fn to_rect_f(self) -> RectF {
        RectF {
            x: self.left as f32,
            y: self.top as f32,
            w: (self.right - self.left).max(0) as f32,
            h: (self.bottom - self.top).max(0) as f32,
        }
    }

    pub fn clamp_to(&self, bounds: RectPx) -> Option<RectPx> {
        let left = self.left.max(bounds.left);
        let top = self.top.max(bounds.top);
        let right = self.right.min(bounds.right);
        let bottom = self.bottom.min(bounds.bottom);
        if right > left && bottom > top {
            Some(RectPx {
                left,
                top,
                right,
                bottom,
            })
        } else {
            None
        }
    }
}

/// Floating-point 2D point in physical pixels relative to the overlay surface (0,0 = top-left).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct PointF {
    pub x: f32,
    pub y: f32,
}

impl PointF {
    pub const fn new(x: f32, y: f32) -> Self {
        Self { x, y }
    }
}

/// Floating-point rectangle in physical pixels relative to the overlay surface (0,0 = top-left).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct RectF {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl RectF {
    pub const fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }

    pub fn from_center(cx: f32, cy: f32, w: f32, h: f32) -> Self {
        Self {
            x: cx - w * 0.5,
            y: cy - h * 0.5,
            w,
            h,
        }
    }

    pub fn right(&self) -> f32 {
        self.x + self.w
    }

    pub fn bottom(&self) -> f32 {
        self.y + self.h
    }

    pub fn center(&self) -> PointF {
        PointF {
            x: self.x + self.w * 0.5,
            y: self.y + self.h * 0.5,
        }
    }

    pub fn contains(&self, px: f32, py: f32) -> bool {
        px >= self.x && px <= self.x + self.w && py >= self.y && py <= self.y + self.h
    }

    pub fn expand(&self, dx: f32, dy: f32) -> Self {
        Self {
            x: self.x - dx,
            y: self.y - dy,
            w: (self.w + dx * 2.0).max(0.0),
            h: (self.h + dy * 2.0).max(0.0),
        }
    }

    pub fn lerp(a: Self, b: Self, t: f32) -> Self {
        Self {
            x: a.x + (b.x - a.x) * t,
            y: a.y + (b.y - a.y) * t,
            w: a.w + (b.w - a.w) * t,
            h: a.h + (b.h - a.h) * t,
        }
    }

    pub fn scale_about_center(&self, s: f32) -> Self {
        let c = self.center();
        Self::from_center(c.x, c.y, self.w * s, self.h * s)
    }
}

/// Primary monitor geometry, DPI scale, and refresh rate.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MonitorInfo {
    pub rect: RectPx,
    pub work_rect: RectPx,
    pub width: u32,
    pub height: u32,
    pub dpi: u32,
    pub scale_factor: f32,
    pub refresh_hz: u32,
}

impl MonitorInfo {
    /// Convert logical dp units into physical pixels using the monitor DPI scale.
    #[inline]
    pub fn dp(&self, logical: f32) -> f32 {
        logical * self.scale_factor
    }

    /// Convert desktop virtual screen coordinates into overlay-local physical coordinates.
    #[inline]
    pub fn to_local_rect(&self, r: RectPx) -> RectF {
        RectF {
            x: (r.left - self.rect.left) as f32,
            y: (r.top - self.rect.top) as f32,
            w: (r.right - r.left).max(1) as f32,
            h: (r.bottom - r.top).max(1) as f32,
        }
    }
}

/// Send + Sync key wrapper for Win32 `HWND`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct HwndKey(pub isize);

impl HwndKey {
    #[inline]
    pub fn from_hwnd(hwnd: HWND) -> Self {
        Self(hwnd.0 as isize)
    }

    #[inline]
    pub fn to_hwnd(self) -> HWND {
        HWND(self.0 as *mut core::ffi::c_void)
    }

    #[inline]
    pub fn is_valid(self) -> bool {
        self.0 != 0
    }
}

/// Canonical application grouping identifier (e.g. `aumid:...` or `exe:...`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub struct AppId(pub String);

impl AppId {
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Single enumerated top-level application window.
#[derive(Debug, Clone)]
pub struct WindowEntry {
    pub hwnd: HwndKey,
    pub pid: u32,
    pub app_id: AppId,
    pub app_name: String,
    pub title: String,
    pub exe_path: Option<String>,
    pub aumid: Option<String>,
    /// Desktop physical bounds (for minimized windows, normal restored rect).
    pub rect: RectPx,
    pub is_minimized: bool,
    pub is_maximized: bool,
    /// Native Windows 11 corner radius in logical dp (0 = sharp/maximized, 4 = small, 8 = default Win11).
    pub corner_radius_dp: f32,
    /// True when the window uses a non-rectangular HRGN or per-pixel layered silhouette.
    pub has_custom_shape: bool,
    /// Z-order rank (0 = topmost / most recently active).
    pub z_order: usize,
}

/// Group of windows belonging to the same application, ordered by MRU (z-order).
#[derive(Debug, Clone)]
pub struct AppGroup {
    pub app_id: AppId,
    pub app_name: String,
    pub exe_path: Option<String>,
    pub aumid: Option<String>,
    pub primary_hwnd: HwndKey,
    pub windows: Vec<WindowEntry>,
}

/// Current active mode of FlowStage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OverlayMode {
    #[default]
    Hidden,
    /// macOS-style Cmd+Tab icon strip; `locked` keeps the panel open after Alt is released.
    AltTab { locked: bool },
    /// macOS-style Mission Control stacked window overview.
    MissionControl,
}

impl OverlayMode {
    #[inline]
    pub fn is_active(self) -> bool {
        !matches!(self, OverlayMode::Hidden)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
}

/// Input events emitted by low-level hooks and the interactive overlay window.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum InputEvent {
    AltTabTrigger { reverse: bool },
    AltBacktick { reverse: bool },
    AltReleased,
    AltTabToggleLock,
    WinTabTrigger,
    Navigate { dx: i32, dy: i32 },
    Confirm,
    Cancel,
    PointerMove { x: f32, y: f32 },
    PointerDown { x: f32, y: f32, button: MouseButton },
    PointerUp { x: f32, y: f32, button: MouseButton },
    MouseWheel { x: f32, y: f32, delta: i32 },
    /// Left-click on a running application's taskbar icon while the overlay is open.
    TaskbarAppClick { hwnd: HwndKey, is_minimized: bool },
}

/// Commands emitted by the system tray icon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayCommand {
    TriggerAltTab,
    TriggerMissionControl,
    TogglePause,
    ToggleAutoStart,
    RestartAsAdmin,
    ReloadConfig,
    WorkAreaMaybeChanged,
    Exit,
}

/// CPU-side BGRA premultiplied/straight bitmap (used for icons and async PrintWindow captures).
#[derive(Debug, Clone)]
pub struct BgraBitmap {
    pub width: u32,
    pub height: u32,
    /// Tightly packed BGRA8 pixels (`width * height * 4` bytes).
    pub data: Vec<u8>,
    /// True when alpha channel encodes a real transparent window silhouette (HRGN / layered alpha).
    pub has_alpha_mask: bool,
}

/// Captured window bitmap arriving asynchronously from background capture workers.
#[derive(Debug, Clone)]
pub struct CapturedWindowBitmap {
    pub hwnd: HwndKey,
    pub bitmap: BgraBitmap,
    pub captured_at: Instant,
}

/// GPU texture pair (SRV + owning Texture2D) ready for D3D11 pixel shaders.
#[derive(Clone)]
pub struct GpuTexture {
    pub texture: ID3D11Texture2D,
    pub srv: ID3D11ShaderResourceView,
    pub width: u32,
    pub height: u32,
    /// True when the texture carries a real per-pixel transparent silhouette mask.
    pub has_alpha_mask: bool,
}

/// Frosted glass panel pose (used for Alt+Tab pill HUD and hover preview tray).
#[derive(Debug, Clone)]
pub struct GlassPanelPose {
    pub rect: RectF,
    pub corner_radius: f32,
    pub alpha: f32,
    pub blur_strength: f32,
    pub tint_rgba: [f32; 4],
    pub border_rgba: [f32; 4],
    pub shadow_strength: f32,
}

/// One application icon tile inside the Alt+Tab HUD.
#[derive(Debug, Clone)]
pub struct HudIconPose {
    pub group_index: usize,
    pub app_id: AppId,
    pub app_name: String,
    pub primary_hwnd: HwndKey,
    pub rect: RectF,
    pub icon_rect: RectF,
    pub alpha: f32,
    pub is_selected: bool,
    pub is_hovered: bool,
    /// True for the currently active / topmost foreground application (shows bottom indicator dot).
    pub is_foreground: bool,
    /// True for the previously topmost application (rendered with a dashed rounded outline in Alt+Tab).
    pub is_previous_foreground: bool,
    pub highlight_alpha: f32,
    pub window_count: usize,
}

/// One animated window thumbnail card (used in both Mission Control and Alt+Tab hover previews).
#[derive(Debug, Clone)]
pub struct WindowCardPose {
    pub group_index: usize,
    pub window_index: usize,
    pub hwnd: HwndKey,
    pub app_id: AppId,
    pub app_name: String,
    pub title: String,
    pub rect: RectF,
    pub alpha: f32,
    pub corner_radius: f32,
    pub shadow_strength: f32,
    /// Card's live visual scale relative to its native desktop window size (`0.25..=1.0`)
    /// so drop shadow spread/offset scales continuously with window size & position.
    pub shadow_scale: f32,
    pub elevation: f32,
    pub highlight: f32,
    pub dim: f32,
    pub z_index: i32,
    pub show_title_pill: bool,
    /// When true (Mission Control hover), render a centered frosted app-name pill in the middle
    /// of the card with a crisp solid perimeter ring; when false (Alt+Tab preview), render bottom title pill.
    pub center_label: bool,
    pub title_alpha: f32,
}

/// Application cluster badge shown underneath each Mission Control app group/stack.
#[derive(Debug, Clone)]
pub struct GroupBadgePose {
    pub group_index: usize,
    pub app_id: AppId,
    pub app_name: String,
    pub primary_hwnd: HwndKey,
    pub window_count: usize,
    pub icon_rect: RectF,
    pub label_center: PointF,
    pub alpha: f32,
    pub is_expanded: bool,
    pub is_hovered: bool,
}

/// Complete frame description emitted by `Animator` at 180Hz for `RenderPipeline`.
#[derive(Debug, Clone)]
pub struct RenderScene {
    pub mode: OverlayMode,
    /// Whole-visual opacity driven via DirectComposition for zero-bleed exit dissolve,
    /// keeping internal swapchain cards and wallpaper 100% opaque.
    pub overlay_opacity: f32,
    pub backdrop_alpha: f32,
    pub blur_strength: f32,
    pub backdrop_dim: f32,
    pub hud_panel: Option<GlassPanelPose>,
    pub preview_panel: Option<GlassPanelPose>,
    pub hud_icons: Vec<HudIconPose>,
    pub window_cards: Vec<WindowCardPose>,
    pub group_badges: Vec<GroupBadgePose>,
    pub is_animating: bool,
    /// True only during full-screen Mission Control enter/exit layout flight where a half-res
    /// hardware-scaled DComp motion surface is visually imperceptible; false during settled hover
    /// highlights, title pill fades, dwell timers, and stack expand/collapse so stationary windows
    /// stay razor-sharp at native monitor resolution.
    pub allow_half_res_motion: bool,
    pub should_be_visible: bool,
}

impl Default for RenderScene {
    fn default() -> Self {
        Self {
            mode: OverlayMode::Hidden,
            overlay_opacity: 1.0,
            backdrop_alpha: 0.0,
            blur_strength: 0.0,
            backdrop_dim: 0.0,
            hud_panel: None,
            preview_panel: None,
            hud_icons: Vec::new(),
            window_cards: Vec::new(),
            group_badges: Vec::new(),
            is_animating: false,
            allow_half_res_motion: false,
            should_be_visible: false,
        }
    }
}

/// Result of pointer hit-testing against the current layout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HitTarget {
    Backdrop,
    HudAppIcon {
        group_index: usize,
        app_id: AppId,
    },
    PreviewCard {
        group_index: usize,
        window_index: usize,
        hwnd: HwndKey,
    },
    MissionCard {
        group_index: usize,
        window_index: usize,
        hwnd: HwndKey,
    },
    MissionBadge {
        group_index: usize,
        app_id: AppId,
    },
}

/// Side-effect requested by the animator state machine for `main.rs` to execute.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AnimatorAction {
    None,
    ActivateWindow(HwndKey),
    Hidden,
    /// Overlay rollback exit finished and hid; immediately restore & activate `HwndKey`.
    HiddenAndRestore(HwndKey),
}

/// Zero-allocation GPU texture lookup interface passed into `RenderPipeline::render_scene`.
pub trait TextureProvider {
    fn backdrop(&self) -> Option<&GpuTexture>;
    /// Real desktop wallpaper texture (used behind Mission Control cards so shrinking the active
    /// window smoothly reveals the desktop wallpaper instead of a blurred copy of the active app).
    fn wallpaper(&self) -> Option<&GpuTexture> {
        self.backdrop()
    }
    /// Monotonic generation incremented whenever the active backdrop/wallpaper texture
    /// is replaced or updated in place, allowing blur targets to skip redundant passes.
    fn backdrop_generation(&self) -> u64 {
        0
    }
    fn window_texture(&self, hwnd: HwndKey) -> Option<&GpuTexture>;
    fn app_icon(&self, app_id: &AppId) -> Option<&GpuTexture>;
}
