use crate::types::EffectStyle;
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    #[serde(default)]
    pub general: GeneralConfig,
    #[serde(default)]
    pub minimize: MinimizeConfig,
    #[serde(default)]
    pub restore: RestoreConfig,
    #[serde(default)]
    pub close: CloseConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GeneralConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_true")]
    pub disable_native_animations: bool,
    #[serde(default = "default_true")]
    pub skip_fullscreen_apps: bool,
    #[serde(default = "default_snapshot_ms")]
    pub snapshot_refresh_ms: u64,
    #[serde(default = "default_excluded")]
    pub excluded_processes: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MinimizeConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub style: EffectStyle,
    #[serde(default = "default_min_duration")]
    pub duration_ms: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RestoreConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub style: EffectStyle,
    #[serde(default = "default_restore_duration")]
    pub duration_ms: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CloseConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_close_style")]
    pub style: EffectStyle,
    #[serde(default = "default_close_duration")]
    pub duration_ms: u32,
    #[serde(default = "default_true")]
    pub animate_hide_to_tray: bool,
}

fn default_true() -> bool {
    true
}
fn default_snapshot_ms() -> u64 {
    300
}
fn default_min_duration() -> u32 {
    350
}
fn default_restore_duration() -> u32 {
    350
}
fn default_close_duration() -> u32 {
    520
}
fn default_close_style() -> EffectStyle {
    EffectStyle::SpringScale
}
fn default_excluded() -> Vec<String> {
    vec![
        "ShellExperienceHost.exe".into(),
        "StartMenuExperienceHost.exe".into(),
        "SearchHost.exe".into(),
        "TextInputHost.exe".into(),
        "LockApp.exe".into(),
        "ScreenClippingHost.exe".into(),
        "Taskmgr.exe".into(),
    ]
}

impl Default for GeneralConfig {
    fn default() -> Self {
        Self {
            enabled: default_true(),
            disable_native_animations: default_true(),
            skip_fullscreen_apps: default_true(),
            snapshot_refresh_ms: default_snapshot_ms(),
            excluded_processes: default_excluded(),
        }
    }
}

impl Default for MinimizeConfig {
    fn default() -> Self {
        Self {
            enabled: default_true(),
            style: EffectStyle::Genie,
            duration_ms: default_min_duration(),
        }
    }
}

impl Default for RestoreConfig {
    fn default() -> Self {
        Self {
            enabled: default_true(),
            style: EffectStyle::Genie,
            duration_ms: default_restore_duration(),
        }
    }
}

impl Default for CloseConfig {
    fn default() -> Self {
        Self {
            enabled: default_true(),
            style: EffectStyle::SpringScale,
            duration_ms: default_close_duration(),
            animate_hide_to_tray: default_true(),
        }
    }
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            general: GeneralConfig::default(),
            minimize: MinimizeConfig::default(),
            restore: RestoreConfig::default(),
            close: CloseConfig::default(),
        }
    }
}

impl AppConfig {
    pub fn load_or_default(path: &Path) -> Self {
        match std::fs::read_to_string(path) {
            Ok(text) => toml::from_str(&text).unwrap_or_default(),
            Err(_) => Self::default(),
        }
    }

    pub fn is_process_excluded(&self, process_name: &str) -> bool {
        self.general
            .excluded_processes
            .iter()
            .any(|p| p.eq_ignore_ascii_case(process_name))
    }
}
