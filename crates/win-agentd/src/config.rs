use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DaemonConfig {
    pub default_max_edge: u32,
    pub default_jpeg_quality: u8,
    pub capture_idle_release_secs: u64,
    pub max_script_timeout_ms: u64,
    pub max_script_actions: u32,
    pub max_batch_steps: usize,
    pub cdp_ports: Vec<u16>,
    pub denied_processes: Vec<String>,
    pub denied_title_substrings: Vec<String>,
    pub redact_denied_in_full_capture: bool,
    pub enable_overlay: bool,
    pub enable_virtual_cursor: bool,
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self {
            default_max_edge: 1280,
            default_jpeg_quality: 80,
            capture_idle_release_secs: 90,
            max_script_timeout_ms: 60_000,
            max_script_actions: 1_000,
            max_batch_steps: 200,
            cdp_ports: vec![9222, 9229],
            denied_processes: vec![
                "protonpass.exe".to_string(),
                "pass-cli.exe".to_string(),
                "1password.exe".to_string(),
                "bitwarden.exe".to_string(),
                "keepass.exe".to_string(),
                "keepassxc.exe".to_string(),
                "credentialuibroker.exe".to_string(),
            ],
            denied_title_substrings: vec![
                "proton pass".to_string(),
                "1password".to_string(),
                "bitwarden".to_string(),
                "keepass".to_string(),
                "windows security".to_string(),
                "credential manager".to_string(),
            ],
            redact_denied_in_full_capture: true,
            enable_overlay: true,
            enable_virtual_cursor: true,
        }
    }
}

impl DaemonConfig {
    pub fn config_path() -> Option<PathBuf> {
        if let Ok(explicit) = std::env::var("WIN_AGENT_CONFIG") {
            if !explicit.trim().is_empty() {
                return Some(PathBuf::from(explicit));
            }
        }
        let appdata = std::env::var("APPDATA").ok()?;
        Some(PathBuf::from(appdata).join("WinAgent").join("config.toml"))
    }

    pub fn load() -> Self {
        let Some(path) = Self::config_path() else {
            return Self::default();
        };
        if !path.is_file() {
            let cfg = Self::default();
            if let Some(parent) = path.parent() {
                let _ = fs::create_dir_all(parent);
                if let Ok(serialized) = toml::to_string_pretty(&cfg) {
                    let _ = fs::write(&path, serialized);
                }
            }
            return cfg;
        }
        match fs::read_to_string(&path) {
            Ok(raw) => toml::from_str::<DaemonConfig>(&raw).unwrap_or_default(),
            Err(_) => Self::default(),
        }
    }
}
