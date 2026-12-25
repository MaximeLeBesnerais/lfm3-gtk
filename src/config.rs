//! Persistent configuration for LFM3 Ask.
//!
//! Stored in `$XDG_CONFIG_HOME/lfm3-gtk/config.json` (default
//! `~/.config/lfm3-gtk/config.json`, chmod 600 when it contains an API key).
//! Runtime data (events, notes, search reports) stays under
//! `$XDG_DATA_HOME/lfm3-gtk` (default `~/.local/share/lfm3-gtk`).

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;

pub const APP_DIR_NAME: &str = "lfm3-gtk";

/// A user/home directory. Never hard-code a username; use $HOME.
pub fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn config_dir() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| home_dir().join(".config"))
        .join(APP_DIR_NAME)
}

pub fn data_dir() -> PathBuf {
    std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| home_dir().join(".local").join("share"))
        .join(APP_DIR_NAME)
}

pub fn config_path() -> PathBuf {
    config_dir().join("config.json")
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct ProfileOverride {
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub temperature: Option<f32>,
    #[serde(default)]
    pub thinking: Option<bool>,
    #[serde(default)]
    pub max_answer_tokens: Option<u32>,
    #[serde(default)]
    pub max_tool_tokens: Option<u32>,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
pub struct AppConfig {
    /// Overlay stays open and takes no outside clicks (pin mode, Ctrl+P).
    #[serde(default)]
    pub keep_foreground: bool,
    /// "Allow all" mode: confirmation-gated command tools run immediately.
    #[serde(default)]
    pub allow_all_commands: bool,
    /// Exa AI search API key for the web_search tool (also EXA_API_KEY env).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub exa_api_key: String,
    /// Built-in tool names disabled in /settings (tools to hide/remove).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disabled_tools: Vec<String>,
    /// Per-profile overrides: url/model/temperature/thinking/token budgets.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub profiles: HashMap<String, ProfileOverride>,
    /// Latest release tag the user chose to ignore ("Ignore until next").
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub ignored_update_version: String,
}

impl AppConfig {
    pub fn tool_enabled(&self, name: &str) -> bool {
        !self.disabled_tools.iter().any(|t| t == name)
    }
}

/// Load config, falling back to the legacy data-dir `settings.json` (which
/// only held the two boolean toggles) the first time.
pub fn load() -> AppConfig {
    let path = config_path();
    if let Ok(text) = fs::read_to_string(&path) {
        if let Ok(cfg) = serde_json::from_str::<AppConfig>(&text) {
            return cfg;
        }
    }
    let legacy = data_dir().join("settings.json");
    if let Ok(text) = fs::read_to_string(&legacy) {
        if let Ok(cfg) = serde_json::from_str::<AppConfig>(&text) {
            return cfg;
        }
    }
    AppConfig::default()
}

fn set_mode(path: &std::path::Path, mode: u32) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode));
    }
    #[cfg(not(unix))]
    let _ = (path, mode);
}

/// Atomically save config; restricts permissions to the user.
pub fn save(cfg: &AppConfig) -> std::io::Result<()> {
    let dir = config_dir();
    fs::create_dir_all(&dir)?;
    set_mode(&dir, 0o700);
    let path = config_path();
    let tmp = path.with_extension("json.tmp");
    let mut text = serde_json::to_string_pretty(cfg).unwrap_or_else(|_| "{}".to_string());
    text.push('\n');
    fs::write(&tmp, text)?;
    set_mode(&tmp, if cfg.exa_api_key.trim().is_empty() { 0o644 } else { 0o600 });
    fs::rename(&tmp, &path)?;
    Ok(())
}

/// Env EXA_API_KEY wins; otherwise config.exa_api_key.
pub fn exa_api_key() -> Option<String> {
    if let Ok(key) = std::env::var("EXA_API_KEY") {
        let key = key.trim();
        if !key.is_empty() {
            return Some(key.to_string());
        }
    }
    let key = load().exa_api_key;
    let key = key.trim();
    if key.is_empty() {
        None
    } else {
        Some(key.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_roundtrips_and_defaults() {
        let mut cfg = AppConfig::default();
        assert!(cfg.tool_enabled("web_search"));
        cfg.exa_api_key = "example-key".to_string();
        cfg.disabled_tools = vec!["run_terminal".to_string()];
        cfg.ignored_update_version = "v0.2.0".to_string();
        cfg.profiles.insert(
            "creative".to_string(),
            ProfileOverride {
                model: Some("other-model".to_string()),
                temperature: Some(0.8),
                ..Default::default()
            },
        );
        let text = serde_json::to_string(&cfg).unwrap();
        let back: AppConfig = serde_json::from_str(&text).unwrap();
        assert_eq!(back.exa_api_key, "example-key");
        assert!(!back.tool_enabled("run_terminal"));
        assert!(back.tool_enabled("web_search"));
        assert_eq!(back.ignored_update_version, "v0.2.0");
        assert_eq!(back.profiles["creative"].model.as_deref(), Some("other-model"));
        // Minimal / old settings files still parse with safe defaults.
        let legacy: AppConfig =
            serde_json::from_str(r#"{"keep_foreground":true,"allow_all_commands":true}"#).unwrap();
        assert!(legacy.keep_foreground && legacy.allow_all_commands);
        assert!(legacy.exa_api_key.is_empty());
        assert!(legacy.ignored_update_version.is_empty());
        assert!(legacy.tool_enabled("fetch_url"));
    }
}
