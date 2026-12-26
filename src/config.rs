//! Persistent configuration for LFM3 Ask.
//!
//! Stored in `$XDG_CONFIG_HOME/lfm3-gtk/config.json` (default
//! `~/.config/lfm3-gtk/config.json`, chmod 600 when it contains an API key).
//! Runtime data (events, notes, search reports) stays under
//! `$XDG_DATA_HOME/lfm3-gtk` (default `~/.local/share/lfm3-gtk`).

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fmt;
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

fn default_cloud_provider() -> String {
    "auto".to_string()
}

/// Optional cloud AI provider settings. Keys live only in this user config
/// file (never in the repository, history log, or UI output) and the file is
/// saved with mode 0600 whenever any key is present.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CloudConfig {
    /// Route AI chats to the selected cloud provider when online and keyed.
    #[serde(default)]
    pub enabled: bool,
    /// "auto" (pick the first provider with a saved/env key) or a models.dev
    /// provider id such as "moonshotai", "moonshotai-cn" or "opencode".
    #[serde(default = "default_cloud_provider")]
    pub provider: String,
    /// Optional model id override; empty means the provider's default model
    /// from models.dev (with a bundled fallback when offline).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub model: String,
    /// Provider id (from models.dev) -> API key.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub api_keys: HashMap<String, String>,
}

impl Default for CloudConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            provider: default_cloud_provider(),
            model: String::new(),
            api_keys: HashMap::new(),
        }
    }
}

impl fmt::Debug for CloudConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Never print raw API keys, even if a debug log is added later.
        let masked: Vec<(String, String)> = self
            .api_keys
            .iter()
            .map(|(provider, key)| (provider.clone(), mask_api_key(key)))
            .collect();
        f.debug_struct("CloudConfig")
            .field("enabled", &self.enabled)
            .field("provider", &self.provider)
            .field("model", &self.model)
            .field("api_keys", &masked)
            .finish()
    }
}

impl CloudConfig {
    /// Trimmed key for `provider`, if one is saved.
    pub fn api_key(&self, provider: &str) -> Option<&str> {
        self.api_keys
            .get(provider)
            .map(|key| key.trim())
            .filter(|key| !key.is_empty())
    }

    /// Save/replace a provider key; an empty key clears it.
    pub fn set_api_key(&mut self, provider: &str, key: &str) {
        let provider = provider.trim();
        if provider.is_empty() {
            return;
        }
        let key = key.trim();
        if key.is_empty() {
            self.api_keys.remove(provider);
        } else {
            self.api_keys.insert(provider.to_string(), key.to_string());
        }
    }

    pub fn clear_api_key(&mut self, provider: &str) {
        self.api_keys.remove(provider.trim());
    }

    /// Masked form for UI display; the full key is never returned.
    pub fn masked_key(&self, provider: &str) -> Option<String> {
        self.api_key(provider).map(mask_api_key)
    }

    pub fn has_any_key(&self) -> bool {
        self.api_keys.values().any(|key| !key.trim().is_empty())
    }
}

/// Mask an API key for display: at most a 3-char prefix and 4-char suffix
/// for long keys, otherwise bullets plus the length. Never reveals the full key.
pub fn mask_api_key(key: &str) -> String {
    let key = key.trim();
    let len = key.chars().count();
    if len == 0 {
        return "not set".to_string();
    }
    if len < 12 {
        return format!("•••• ({len} chars)");
    }
    let chars: Vec<char> = key.chars().collect();
    let prefix: String = chars[..3].iter().collect();
    let suffix: String = chars[len - 4..].iter().collect();
    format!("{prefix}…{suffix} ({len} chars)")
}

#[derive(Clone, Serialize, Deserialize, Default)]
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
    /// Optional cloud AI providers (Kimi/Moonshot, OpenCode Zen, ...).
    #[serde(default)]
    pub cloud_ai: CloudConfig,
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

impl fmt::Debug for AppConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AppConfig")
            .field("keep_foreground", &self.keep_foreground)
            .field("allow_all_commands", &self.allow_all_commands)
            .field(
                "exa_api_key",
                &if self.exa_api_key.trim().is_empty() {
                    ""
                } else {
                    "<redacted>"
                },
            )
            .field("cloud_ai", &self.cloud_ai)
            .field("disabled_tools", &self.disabled_tools)
            .field("profiles", &self.profiles)
            .field("ignored_update_version", &self.ignored_update_version)
            .finish()
    }
}

impl AppConfig {
    pub fn tool_enabled(&self, name: &str) -> bool {
        !self.disabled_tools.iter().any(|t| t == name)
    }

    /// True when the config contains at least one API key (Exa or cloud).
    pub fn has_secret(&self) -> bool {
        !self.exa_api_key.trim().is_empty() || self.cloud_ai.has_any_key()
    }
}

/// Load config, falling back to the legacy data-dir `settings.json` (which
/// only held the two boolean toggles) the first time.
pub fn load() -> AppConfig {
    load_from_path(&config_path())
        .or_else(|| load_from_path(&data_dir().join("settings.json")))
        .unwrap_or_default()
}

fn load_from_path(path: &std::path::Path) -> Option<AppConfig> {
    let text = fs::read_to_string(path).ok()?;
    serde_json::from_str::<AppConfig>(&text).ok()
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
    save_to_path(&config_dir(), &config_path(), cfg)
}

fn save_to_path(
    dir: &std::path::Path,
    path: &std::path::Path,
    cfg: &AppConfig,
) -> std::io::Result<()> {
    fs::create_dir_all(dir)?;
    set_mode(dir, 0o700);
    let tmp = path.with_extension("json.tmp");
    let mut text = serde_json::to_string_pretty(cfg).unwrap_or_else(|_| "{}".to_string());
    text.push('\n');
    fs::write(&tmp, text)?;
    set_mode(&tmp, if cfg.has_secret() { 0o600 } else { 0o644 });
    fs::rename(&tmp, path)?;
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
        assert!(!legacy.cloud_ai.enabled);
        assert_eq!(legacy.cloud_ai.provider, "auto");
        assert!(legacy.cloud_ai.api_keys.is_empty());
    }

    #[test]
    fn cloud_keys_roundtrip_mask_and_clear() {
        let mut cloud = CloudConfig::default();
        cloud.enabled = true;
        cloud.provider = "opencode".to_string();
        cloud.model = "kimi-k3.1-pro-fast".to_string();
        cloud.set_api_key(" moonshotai ", "  sk-moonshot-secret-123456  ");
        cloud.set_api_key("opencode", "sk-opencode-secret-abcdef");
        assert_eq!(cloud.api_key("moonshotai"), Some("sk-moonshot-secret-123456"));
        assert_eq!(cloud.masked_key("moonshotai").as_deref(), Some(mask_api_key("sk-moonshot-secret-123456").as_str()));

        let mut cfg = AppConfig::default();
        cfg.cloud_ai = cloud.clone();
        let text = serde_json::to_string(&cfg).unwrap();
        let back: AppConfig = serde_json::from_str(&text).unwrap();
        assert_eq!(back.cloud_ai, cloud);
        assert_eq!(back.cloud_ai.api_key("opencode"), Some("sk-opencode-secret-abcdef"));
        assert!(back.has_secret());

        // Empty value clears the key; keys are trimmed.
        cloud.set_api_key("opencode", "   ");
        assert!(cloud.api_key("opencode").is_none());
        assert!(!cloud.api_keys.contains_key("opencode"));
        cloud.clear_api_key("moonshotai");
        assert!(cloud.api_keys.is_empty());
        assert!(!cloud.has_any_key());

        // Debug formatting must not leak key material.
        let debug = format!("{cloud:?} {:?}", back);
        assert!(!debug.contains("sk-opencode-secret-abcdef"));
        assert!(!debug.contains("sk-moonshot-secret-123456"));
    }

    #[test]
    fn api_key_masking_never_reveals_full_key() {
        let long = "sk-moonshot-super-secret-value-9876";
        let masked = mask_api_key(long);
        assert_ne!(masked, long);
        assert!(!masked.contains(long));
        assert!(masked.starts_with("sk-"));
        assert!(masked.contains("9876"));
        assert!(masked.contains("chars"));

        for short in ["a", "sk-1234", "12345678", "12345678901"] {
            let masked = mask_api_key(short);
            assert_eq!(masked, format!("•••• ({} chars)", short.len()));
            if short.len() > 1 {
                assert!(!masked.contains(short));
            }
        }
        assert_eq!(mask_api_key("   "), "not set");
    }

    #[cfg(unix)]
    #[test]
    fn config_with_cloud_key_is_written_user_only() {
        use std::os::unix::fs::PermissionsExt;
        let base = std::env::temp_dir().join(format!(
            "lfm3-config-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let dir = base.join("lfm3-gtk");
        let path = dir.join("config.json");
        let mut cfg = AppConfig::default();
        cfg.cloud_ai.enabled = true;
        cfg.cloud_ai.set_api_key("opencode", "sk-test-secret-1234567890");
        save_to_path(&dir, &path, &cfg).unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let dir_mode = fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700);
        let loaded = load_from_path(&path).unwrap();
        assert_eq!(loaded.cloud_ai.api_key("opencode"), Some("sk-test-secret-1234567890"));
        let raw = fs::read_to_string(&path).unwrap();
        assert!(raw.contains("\"opencode\""));
        // Saving with no keys at all uses 0644 and omits the empty map.
        let plain = AppConfig::default();
        save_to_path(&dir, &path, &plain).unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o644);
        let raw = fs::read_to_string(&path).unwrap();
        assert!(!raw.contains("api_keys"));
        let _ = fs::remove_dir_all(&base);
    }
}
