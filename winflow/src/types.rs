#![allow(dead_code)]

use serde::{Deserialize, Serialize};
use std::time::Instant;
use windows::Win32::Graphics::Direct3D11::{ID3D11ShaderResourceView, ID3D11Texture2D};

/// Physical pixel rectangle in desktop screen coordinates.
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

    pub const fn width(&self) -> i32 {
        self.right - self.left
    }

    pub const fn height(&self) -> i32 {
        self.bottom - self.top
    }

    pub const fn is_valid(&self) -> bool {
        self.width() >= 40 && self.height() >= 40
    }

    pub const fn center(&self) -> PointPx {
        PointPx {
            x: (self.left + self.right) / 2,
            y: (self.top + self.bottom) / 2,
        }
    }
}

/// Physical pixel point in desktop screen coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PointPx {
    pub x: i32,
    pub y: i32,
}

/// Available GPU animation styles.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EffectStyle {
    Genie,
    SpringScale,
}

impl Default for EffectStyle {
    fn default() -> Self {
        Self::Genie
    }
}

/// High-level transition type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransitionKind {
    Minimize,
    Restore,
    Close,
}

/// Metadata tracked for a top-level application window.
#[derive(Debug, Clone)]
pub struct TrackedWindowInfo {
    pub hwnd: isize,
    pub pid: u32,
    pub process_name: String,
    pub title: String,
    pub last_rect: RectPx,
    pub was_minimized: bool,
    pub z_rank: u32,
}

/// Commands sent from the Win32 UI / WinEvent hook thread to the dedicated GPU thread.
#[derive(Debug)]
pub enum AppCommand {
    /// Pre-warm GPU overlay buffers on MouseDown so a cold-wake PreHold at MouseUp has zero flash.
    PreWarmOverlay,
    /// Pre-capture an isolated `PrintWindow(PW_RENDERFULLCONTENT)` snapshot of an occluded
    /// background window on MouseDown before it minimizes, keeping foreground windows out of
    /// its texture and avoiding any capture latency at MouseUp.
    CaptureIsolatedSnapshot {
        hwnd: isize,
        rect: RectPx,
    },
    /// Pre-commit a pixel-identical static overlay frame BEFORE the minimize click
    /// is delivered to the target app, completely eliminating the 1-2 frame blank flash.
    PreHoldFrame {
        hwnd: isize,
        rect: RectPx,
        /// `true` when the overlay has already been placed strictly below any occluding
        /// upper window so holding an occluded background window cannot draw over it.
        allow_occluded: bool,
        ack: crossbeam_channel::Sender<()>,
    },
    /// Cancel stale pre-hold frames when foreground changes, while keeping any
    /// hold whose window is already `IsIconic` (awaiting `MinimizeStart`).
    CancelHold { new_foreground: isize },
    /// Window is minimizing.
    MinimizeStart {
        hwnd: isize,
        rect: RectPx,
        cursor: PointPx,
        process_name: String,
        title: String,
        z_rank: u32,
        event_time: Instant,
    },
    /// Window finished restoring from minimized state.
    MinimizeEnd {
        hwnd: isize,
        rect: RectPx,
        cursor: PointPx,
        process_name: String,
        title: String,
        /// `true` if `window_cloak::begin_restore_reveal` claimed a concealed window
        /// synchronously on the UI thread (guaranteed no real-window flash underneath).
        concealed: bool,
    },
    /// Window closed or hidden to tray.
    WindowClosed {
        hwnd: isize,
        rect: RectPx,
        process_name: String,
    },
    /// Refresh GPU snapshot cache for the currently active foreground window.
    RefreshSnapshot {
        hwnd: isize,
        rect: RectPx,
    },
    /// Drop cached snapshot for a destroyed window (after animation or when skipped).
    DropSnapshot {
        hwnd: isize,
    },
    /// Display topology / resolution changed; recreate capture & overlay buffers.
    DisplayChanged,
    /// Primary monitor work area changed; resize/reposition overlay without recreating D3D11 device.
    WorkAreaChanged(RectPx),
    /// UI thread showed the overlay with the given generation before sending animation commands.
    OverlayShown(u64),
    /// Toggle pause/resume from tray menu.
    SetEnabled(bool),
    /// Switch minimize/restore style from tray menu.
    SetMinimizeStyle(EffectStyle),
    /// Reload config from disk.
    ReloadConfig,
    /// Clean shutdown of GPU thread.
    Shutdown,
}

/// A window frame captured directly into GPU VRAM (zero CPU pixel readback).
#[derive(Clone)]
pub struct CapturedFrame {
    pub hwnd: isize,
    pub rect: RectPx,
    pub width: u32,
    pub height: u32,
    pub texture: ID3D11Texture2D,
    pub srv: ID3D11ShaderResourceView,
    pub captured_at: Instant,
}

/// Per-frame render data produced by `Animator` and consumed by `RenderPipeline`.
#[derive(Clone)]
pub struct RenderItem {
    pub hwnd: isize,
    pub kind: TransitionKind,
    pub style: EffectStyle,
    /// Normalized animation progress in [0.0, 1.0].
    /// For Minimize: 0.0 = full window, 1.0 = tucked into target_anchor.
    /// For Restore:  0.0 = tucked into target_anchor, 1.0 = full window.
    /// For Close:    0.0 = full window, 1.0 = faded/scaled out.
    pub progress: f32,
    /// Eased / spring-evaluated value (may slightly overshoot 1.0 on spring restore).
    pub eased: f32,
    /// Overall alpha multiplier in [0.0, 1.0].
    pub alpha: f32,
    /// Original window rectangle in monitor-local physical pixels.
    pub src_rect: RectPx,
    /// Taskbar anchor target point in monitor-local physical pixels.
    pub target_anchor: PointPx,
    /// Width of the target taskbar slot in pixels (used for Genie funnel neck).
    pub target_slot_width: f32,
    /// Captured GPU texture shader resource view.
    pub srv: ID3D11ShaderResourceView,
}

/// Monitor layout info for the active primary output.
#[derive(Debug, Clone, Copy)]
pub struct MonitorInfo {
    pub rect: RectPx,
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
}
