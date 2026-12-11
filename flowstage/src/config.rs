//! Configuration loading and hot-reload for FlowStage.

use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct FlowStageConfig {
    pub general: GeneralConfig,
    pub hotkeys: HotkeysConfig,
    pub alt_tab: AltTabConfig,
    pub mission_control: MissionControlConfig,
    pub animation: AnimationConfig,
    pub performance: PerformanceConfig,
}

impl Default for FlowStageConfig {
    fn default() -> Self {
        Self {
            general: GeneralConfig::default(),
            hotkeys: HotkeysConfig::default(),
            alt_tab: AltTabConfig::default(),
            mission_control: MissionControlConfig::default(),
            animation: AnimationConfig::default(),
            performance: PerformanceConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct GeneralConfig {
    pub enabled: bool,
    pub run_as_admin: bool,
    pub exclude_from_capture: bool,
    pub excluded_processes: Vec<String>,
}

impl Default for GeneralConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            run_as_admin: true,
            exclude_from_capture: true,
            excluded_processes: vec![
                "winflow.exe".to_string(),
                "flowstage.exe".to_string(),
                "searchhost.exe".to_string(),
                "shellexperiencehost.exe".to_string(),
                "startmenuexperiencehost.exe".to_string(),
                "textinputhost.exe".to_string(),
                "lockapp.exe".to_string(),
            ],
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct HotkeysConfig {
    pub intercept_alt_tab: bool,
    pub intercept_win_tab: bool,
    pub intercept_alt_backtick: bool,
}

impl Default for HotkeysConfig {
    fn default() -> Self {
        Self {
            intercept_alt_tab: true,
            intercept_win_tab: true,
            intercept_alt_backtick: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AltTabConfig {
    pub icon_size_dp: f32,
    pub icon_spacing_dp: f32,
    pub hover_expand_delay_ms: u64,
    pub preview_card_max_width_dp: f32,
    pub preview_card_max_height_dp: f32,
    pub show_app_label: bool,
}

impl Default for AltTabConfig {
    fn default() -> Self {
        Self {
            icon_size_dp: 68.0,
            icon_spacing_dp: 16.0,
            hover_expand_delay_ms: 110,
            preview_card_max_width_dp: 300.0,
            preview_card_max_height_dp: 190.0,
            show_app_label: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct MissionControlConfig {
    pub group_by_app: bool,
    pub stack_min_windows: usize,
    pub stack_offset_x_dp: f32,
    pub stack_offset_y_dp: f32,
    pub backdrop_blur: f32,
    pub backdrop_dim: f32,
    /// Preserve each window's real native Windows 11 corner radius & custom silhouette.
    /// Set false to force uniform `card_corner_radius_dp` across all cards.
    pub preserve_native_corners: bool,
    pub card_corner_radius_dp: f32,
}

impl Default for MissionControlConfig {
    fn default() -> Self {
        Self {
            group_by_app: true,
            stack_min_windows: 2,
            stack_offset_x_dp: 20.0,
            stack_offset_y_dp: -16.0,
            backdrop_blur: 0.85,
            backdrop_dim: 0.42,
            preserve_native_corners: true,
            card_corner_radius_dp: 12.0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AnimationConfig {
    pub spring_stiffness: f32,
    pub spring_damping: f32,
    pub hover_stiffness: f32,
    pub hover_damping: f32,
    pub max_fps: u32,
}

impl Default for AnimationConfig {
    fn default() -> Self {
        Self {
            spring_stiffness: 460.0,
            spring_damping: 40.0,
            hover_stiffness: 560.0,
            hover_damping: 44.0,
            max_fps: 0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct PerformanceConfig {
    /// Seconds of idle time while hidden before trimming GPU/capture memory (`0` = keep warm for instant wake).
    pub idle_trim_delay_secs: u64,
    /// Max wait (ms) for occluded background windows before rendering Frame 0.
    pub initial_capture_wait_ms: u64,
    /// Extra max wait (ms) ONLY when desktop-visible windows (e.g. Electron behind foreground) still lack a texture.
    pub visible_capture_wait_ms: u64,
    /// Seconds between asynchronous background refreshes of desktop icons/wallpaper (`0` = only when wallpaper file changes).
    pub desktop_surface_refresh_secs: u64,
}

impl Default for PerformanceConfig {
    fn default() -> Self {
        Self {
            idle_trim_delay_secs: 30,
            initial_capture_wait_ms: 25,
            visible_capture_wait_ms: 160,
            desktop_surface_refresh_secs: 30,
        }
    }
}

impl FlowStageConfig {
    pub fn default_config_path() -> PathBuf {
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                let candidate = dir.join("config.toml");
                if candidate.exists() {
                    return candidate;
                }
            }
        }
        PathBuf::from("config.toml")
    }

    pub fn load_or_default(path: &Path) -> Self {
        match fs::read_to_string(path) {
            Ok(content) => match toml::from_str::<FlowStageConfig>(&content) {
                Ok(mut cfg) => {
                    cfg.sanitize();
                    cfg
                }
                Err(err) => {
                    eprintln!("[flowstage] Failed to parse {:?}: {err}; using defaults", path);
                    Self::default()
                }
            },
            Err(_) => Self::default(),
        }
    }

    pub fn sanitize(&mut self) {
        self.alt_tab.icon_size_dp = self.alt_tab.icon_size_dp.clamp(40.0, 128.0);
        self.alt_tab.icon_spacing_dp = self.alt_tab.icon_spacing_dp.clamp(4.0, 48.0);
        self.alt_tab.hover_expand_delay_ms = self.alt_tab.hover_expand_delay_ms.min(1000);
        self.alt_tab.preview_card_max_width_dp =
            self.alt_tab.preview_card_max_width_dp.clamp(140.0, 600.0);
        self.alt_tab.preview_card_max_height_dp =
            self.alt_tab.preview_card_max_height_dp.clamp(90.0, 420.0);
        self.mission_control.stack_min_windows = self.mission_control.stack_min_windows.max(2);
        self.mission_control.backdrop_blur = self.mission_control.backdrop_blur.clamp(0.0, 1.0);
        self.mission_control.backdrop_dim = self.mission_control.backdrop_dim.clamp(0.0, 0.9);
        self.mission_control.card_corner_radius_dp =
            self.mission_control.card_corner_radius_dp.clamp(0.0, 32.0);
        self.animation.spring_stiffness = self.animation.spring_stiffness.clamp(60.0, 1200.0);
        self.animation.spring_damping = self.animation.spring_damping.clamp(8.0, 120.0);
        self.animation.hover_stiffness = self.animation.hover_stiffness.clamp(80.0, 1400.0);
        self.animation.hover_damping = self.animation.hover_damping.clamp(8.0, 120.0);
        self.performance.idle_trim_delay_secs = self.performance.idle_trim_delay_secs.min(3600);
        self.performance.initial_capture_wait_ms =
            self.performance.initial_capture_wait_ms.min(500);
        self.performance.visible_capture_wait_ms =
            self.performance.visible_capture_wait_ms.min(500);
        self.performance.desktop_surface_refresh_secs =
            self.performance.desktop_surface_refresh_secs.min(3600);
    }

    pub fn is_process_excluded(&self, process_name_lower: &str) -> bool {
        self.general
            .excluded_processes
            .iter()
            .any(|p| p.eq_ignore_ascii_case(process_name_lower))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn performance_config_defaults() {
        let perf = PerformanceConfig::default();
        assert_eq!(perf.idle_trim_delay_secs, 30);
        assert_eq!(perf.initial_capture_wait_ms, 25);
        assert_eq!(perf.visible_capture_wait_ms, 160);
        assert_eq!(perf.desktop_surface_refresh_secs, 30);

        let cfg = FlowStageConfig::default();
        assert!(cfg.general.run_as_admin);
        assert_eq!(cfg.performance.idle_trim_delay_secs, 30);
        assert_eq!(cfg.performance.initial_capture_wait_ms, 25);
        assert_eq!(cfg.performance.visible_capture_wait_ms, 160);
        assert_eq!(cfg.performance.desktop_surface_refresh_secs, 30);
    }

    #[test]
    fn sanitize_clamps_performance_upper_bounds() {
        let mut cfg = FlowStageConfig::default();
        cfg.performance.idle_trim_delay_secs = 99_999;
        cfg.performance.initial_capture_wait_ms = 5_000;
        cfg.performance.visible_capture_wait_ms = 10_000;
        cfg.performance.desktop_surface_refresh_secs = 86_400;

        cfg.sanitize();

        assert_eq!(cfg.performance.idle_trim_delay_secs, 3600);
        assert_eq!(cfg.performance.initial_capture_wait_ms, 500);
        assert_eq!(cfg.performance.visible_capture_wait_ms, 500);
        assert_eq!(cfg.performance.desktop_surface_refresh_secs, 3600);
    }
}
