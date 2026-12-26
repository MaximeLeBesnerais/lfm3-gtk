//! Optional cloud AI providers for LFM3 Ask.
//!
//! The local llama.cpp server at `127.0.0.1:9931` remains the default and
//! offline fallback. When the user enables cloud AI and saves an API key for a
//! provider, chats are routed to that provider's OpenAI-compatible endpoint
//! while the internet is reachable. Provider/model metadata comes from
//! `https://models.dev/api.json`, cached under `~/.cache/lfm3/` with a TTL;
//! a small bundled catalog covers Kimi/Moonshot and OpenCode Zen offline.
//!
//! API keys are only read from the user's config (or the provider's standard
//! environment variable) and are never logged or printed in full.

use crate::config::{AppConfig, CloudConfig};
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs;
use std::io::Read;
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

pub const MODELS_DEV_URL: &str = "https://models.dev/api.json";
/// Refresh the cached models.dev catalog at most once per day.
pub const CACHE_TTL: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// Short network timeout for the background models.dev refresh.
pub const FETCH_TIMEOUT: Duration = Duration::from_secs(8);
const FETCH_CONNECT_TIMEOUT: Duration = Duration::from_secs(4);
const MAX_CACHE_BYTES: u64 = 32 * 1024 * 1024;
const ONLINE_CACHE_TTL: Duration = Duration::from_secs(30);
const ONLINE_PROBE_TIMEOUT: Duration = Duration::from_millis(800);

/// Also used as the built-in ordering for "Auto" provider selection.
pub const BUILTIN_PROVIDER_IDS: [&str; 3] = ["moonshotai", "moonshotai-cn", "opencode"];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelInfo {
    pub id: String,
    pub name: String,
    pub context: Option<u64>,
    pub release_date: Option<String>,
    pub tool_call: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderInfo {
    pub id: String,
    pub name: String,
    pub base_url: String,
    /// Environment variable names that can provide the API key.
    pub env: Vec<String>,
    pub models: Vec<ModelInfo>,
    pub default_model: String,
}

#[derive(Clone, Debug, Default)]
pub struct Catalog {
    providers: HashMap<String, ProviderInfo>,
}

impl Catalog {
    pub fn get(&self, id: &str) -> Option<&ProviderInfo> {
        self.providers
            .get(id)
            .or_else(|| self.providers.get(&id.to_ascii_lowercase()))
    }

    /// All providers with at least one usable model, sorted by display name.
    pub fn all_providers(&self) -> Vec<&ProviderInfo> {
        let mut providers: Vec<&ProviderInfo> = self.providers.values().collect();
        providers.sort_by(|a, b| {
            a.name
                .to_ascii_lowercase()
                .cmp(&b.name.to_ascii_lowercase())
                .then_with(|| a.id.cmp(&b.id))
        });
        providers
    }
}

/// `/v1`-style base URL -> full chat completions URL.
pub fn chat_completions_url(base_url: &str) -> String {
    format!("{}/chat/completions", base_url.trim().trim_end_matches('/'))
}

// ---------------------------------------------------------------------------
// Cache locations
// ---------------------------------------------------------------------------

pub fn cache_dir() -> PathBuf {
    std::env::var_os("XDG_CACHE_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| crate::config::home_dir().join(".cache"))
        .join("lfm3")
}

pub fn cache_path() -> PathBuf {
    cache_dir().join("models.dev.json")
}

// ---------------------------------------------------------------------------
// Bundled fallback catalog (used offline or before the first fetch)
// ---------------------------------------------------------------------------

fn model(
    id: &str,
    name: &str,
    context: u64,
    release_date: &str,
    tool_call: bool,
) -> ModelInfo {
    ModelInfo {
        id: id.to_string(),
        name: name.to_string(),
        context: Some(context),
        release_date: Some(release_date.to_string()),
        tool_call,
    }
}

fn moonshot_models() -> Vec<ModelInfo> {
    vec![
        model("kimi-k3.1-pro", "Kimi K3.1 Pro", 1_048_576, "2026-10-23", true),
        model(
            "kimi-k3.1-pro-highspeed",
            "Kimi K3.1 Pro Highspeed",
            1_048_576,
            "2026-10-23",
            true,
        ),
        model("kimi-k3", "Kimi K3", 1_048_576, "2026-07-16", true),
        model("kimi-k2.7-code", "Kimi K2.7 Code", 262_144, "2026-06-12", true),
        model(
            "kimi-k2.7-code-highspeed",
            "Kimi K2.7 Code HighSpeed",
            262_144,
            "2026-06-12",
            true,
        ),
        model("kimi-k2.6", "Kimi K2.6", 262_144, "2026-04-20", true),
    ]
}

fn opencode_models() -> Vec<ModelInfo> {
    vec![
        model(
            "kimi-k3.1-pro-fast",
            "Kimi K3.1 Pro Fast",
            1_048_576,
            "2026-12-19",
            true,
        ),
        model("kimi-k3.1-pro", "Kimi K3.1 Pro", 1_048_576, "2026-10-23", true),
        model("kimi-k3", "Kimi K3", 1_048_576, "2026-07-16", true),
        model("kimi-k2.6", "Kimi K2.6", 262_144, "2026-04-20", true),
        model("kimi-k2.5", "Kimi K2.5", 262_144, "2026-01-27", true),
        model("kimi-k2.5-free", "Kimi K2.5 Free", 262_144, "2026-01-27", true),
        model(
            "kimi-k2-thinking",
            "Kimi K2 Thinking",
            262_144,
            "2025-11-06",
            true,
        ),
        model("kimi-k2", "Kimi K2", 262_144, "2025-09-05", true),
    ]
}

fn bundled_provider(
    id: &str,
    name: &str,
    base_url: &str,
    env: &[&str],
    mut models: Vec<ModelInfo>,
) -> ProviderInfo {
    sort_models(&mut models);
    let default_model = choose_default_model(id, &models);
    ProviderInfo {
        id: id.to_string(),
        name: name.to_string(),
        base_url: base_url.to_string(),
        env: env.iter().map(|value| value.to_string()).collect(),
        models,
        default_model,
    }
}

pub fn bundled_catalog() -> Catalog {
    let mut providers = HashMap::new();
    let moonshot_base = "https://api.moonshot.ai/v1";
    let moonshot_cn_base = "https://api.moonshot.cn/v1";
    let opencode_base = "https://opencode.ai/inference/openai/v1";

    for (id, name, base) in [
        ("moonshotai", "Kimi / Moonshot AI", moonshot_base),
        ("moonshotai-cn", "Kimi / Moonshot AI (China)", moonshot_cn_base),
    ] {
        providers.insert(
            id.to_string(),
            bundled_provider(id, name, base, &["MOONSHOT_API_KEY"], moonshot_models()),
        );
    }
    providers.insert(
        "opencode".to_string(),
        bundled_provider(
            "opencode",
            "OpenCode Zen",
            opencode_base,
            &["OPENCODE_API_KEY"],
            opencode_models(),
        ),
    );
    Catalog { providers }
}

// ---------------------------------------------------------------------------
// models.dev parsing
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct RawProvider {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    api: Option<String>,
    #[serde(default)]
    env: Option<Vec<String>>,
    #[serde(default)]
    models: Option<HashMap<String, RawModel>>,
}

#[derive(Deserialize)]
struct RawModel {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    release_date: Option<String>,
    #[serde(default)]
    tool_call: Option<bool>,
    #[serde(default)]
    limit: Option<RawLimit>,
}

#[derive(Deserialize)]
struct RawLimit {
    #[serde(default)]
    context: Option<u64>,
}

fn sort_models(models: &mut [ModelInfo]) {
    models.sort_by(|a, b| {
        let a_date = a.release_date.as_deref().unwrap_or("");
        let b_date = b.release_date.as_deref().unwrap_or("");
        b_date
            .cmp(a_date)
            .then_with(|| a.id.cmp(&b.id))
    });
}

fn choose_default_model(provider_id: &str, models: &[ModelInfo]) -> String {
    // Keep a stable, high-quality default for the providers we know best even
    // when models.dev adds faster variants.
    let preferred = match provider_id {
        "moonshotai" | "moonshotai-cn" | "opencode" => Some("kimi-k3.1-pro"),
        _ => None,
    };
    if let Some(preferred) = preferred {
        if models.iter().any(|model| model.id == preferred) {
            return preferred.to_string();
        }
    }
    models
        .first()
        .map(|model| model.id.clone())
        .unwrap_or_default()
}

/// Parse the models.dev `/api.json` response into our small catalog.
/// Providers without an HTTP(S) API endpoint or without models are skipped.
pub fn parse_models_dev(text: &str) -> Result<Catalog, String> {
    let raw: HashMap<String, RawProvider> =
        serde_json::from_str(text).map_err(|err| format!("models.dev JSON: {err}"))?;
    let mut providers = HashMap::new();
    for (key, provider) in raw {
        let id = match provider.id {
            Some(value) if !value.trim().is_empty() => value.trim().to_string(),
            _ => key.trim().to_string(),
        };
        if id.is_empty() {
            continue;
        }
        let base_url = provider
            .api
            .unwrap_or_default()
            .trim()
            .trim_end_matches('/')
            .to_string();
        if !(base_url.starts_with("https://") || base_url.starts_with("http://")) {
            continue;
        }
        let mut models = Vec::new();
        if let Some(raw_models) = provider.models {
            for (model_key, raw_model) in raw_models {
                let model_id = match raw_model.id {
                    Some(value) if !value.trim().is_empty() => value.trim().to_string(),
                    _ => model_key.trim().to_string(),
                };
                if model_id.is_empty() {
                    continue;
                }
                let name = raw_model
                    .name
                    .filter(|value| !value.trim().is_empty())
                    .unwrap_or_else(|| model_id.clone());
                models.push(ModelInfo {
                    id: model_id,
                    name,
                    context: raw_model.limit.and_then(|limit| limit.context),
                    release_date: raw_model.release_date,
                    tool_call: raw_model.tool_call.unwrap_or(true),
                });
            }
        }
        if models.is_empty() {
            continue;
        }
        sort_models(&mut models);
        let default_model = choose_default_model(&id, &models);
        let name = provider
            .name
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| id.clone());
        let env = provider
            .env
            .unwrap_or_default()
            .into_iter()
            .filter(|value| !value.trim().is_empty())
            .collect();
        providers.insert(
            id.clone(),
            ProviderInfo {
                id,
                name,
                base_url,
                env,
                models,
                default_model,
            },
        );
    }
    if providers.is_empty() {
        return Err("models.dev returned no usable providers".to_string());
    }
    Ok(Catalog { providers })
}

fn with_bundled_fallbacks(mut catalog: Catalog) -> Catalog {
    let bundled = bundled_catalog();
    for (id, provider) in bundled.providers {
        catalog.providers.entry(id).or_insert(provider);
    }
    catalog
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct CacheSignature {
    modified: Option<SystemTime>,
    len: u64,
}

fn cache_signature() -> CacheSignature {
    match fs::metadata(cache_path()) {
        Ok(meta) => CacheSignature {
            modified: meta.modified().ok(),
            len: meta.len(),
        },
        Err(_) => CacheSignature {
            modified: None,
            len: 0,
        },
    }
}

fn parsed_catalog_cache() -> &'static Mutex<Option<(CacheSignature, Catalog)>> {
    static CACHE: OnceLock<Mutex<Option<(CacheSignature, Catalog)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(None))
}

/// Load the catalog synchronously from the local cache (if present and valid),
/// falling back to the bundled Kimi/OpenCode catalog. Never touches the network.
pub fn load_catalog() -> Catalog {
    let signature = cache_signature();
    if let Ok(guard) = parsed_catalog_cache().lock() {
        if let Some((cached_signature, catalog)) = guard.as_ref() {
            if *cached_signature == signature {
                return catalog.clone();
            }
        }
    }
    let parsed = if signature.modified.is_some() {
        fs::read_to_string(cache_path())
            .ok()
            .and_then(|text| parse_models_dev(&text).ok())
    } else {
        None
    };
    let catalog = with_bundled_fallbacks(parsed.unwrap_or_default());
    if let Ok(mut guard) = parsed_catalog_cache().lock() {
        *guard = Some((signature, catalog.clone()));
    }
    catalog
}

/// True when the models.dev cache is missing, empty/corrupt-looking, or older
/// than the TTL.
pub fn cache_needs_refresh() -> bool {
    let Ok(meta) = fs::metadata(cache_path()) else {
        return true;
    };
    if meta.len() <= 16 {
        return true;
    }
    let Ok(modified) = meta.modified() else {
        return true;
    };
    match SystemTime::now().duration_since(modified) {
        Ok(age) => age > CACHE_TTL,
        Err(_) => false,
    }
}

static REFRESHING: AtomicBool = AtomicBool::new(false);

pub fn is_refreshing() -> bool {
    REFRESHING.load(Ordering::SeqCst)
}

/// Fetch models.dev in a background thread when the cache is stale. Returns
/// true when this call started a refresh. Never blocks the caller on network.
pub fn spawn_refresh_if_stale() -> bool {
    if !cache_needs_refresh() {
        return false;
    }
    if REFRESHING.swap(true, Ordering::SeqCst) {
        return false;
    }
    thread::spawn(|| {
        let _ = refresh_catalog_blocking();
        REFRESHING.store(false, Ordering::SeqCst);
    });
    true
}

/// Fetch `https://models.dev/api.json` with a short timeout, validate it, and
/// atomically write the raw JSON cache (`~/.cache/lfm3/models.dev.json`).
/// Call this from a background thread, not the GTK main thread.
pub fn refresh_catalog_blocking() -> Result<Catalog, String> {
    let agent = ureq::AgentBuilder::new()
        .timeout(FETCH_TIMEOUT)
        .timeout_connect(FETCH_CONNECT_TIMEOUT)
        .build();
    let response = agent
        .get(MODELS_DEV_URL)
        .set("User-Agent", &format!("lfm3-gtk/{}", env!("CARGO_PKG_VERSION")))
        .set("Accept", "application/json")
        .call()
        .map_err(|err| format!("models.dev request failed: {err}"))?;
    let mut body = String::new();
    response
        .into_reader()
        .take(MAX_CACHE_BYTES)
        .read_to_string(&mut body)
        .map_err(|err| format!("models.dev read failed: {err}"))?;
    let catalog = parse_models_dev(&body)?;

    let dir = cache_dir();
    fs::create_dir_all(&dir).map_err(|err| format!("cache dir {}: {err}", dir.display()))?;
    let path = cache_path();
    let tmp = dir.join(format!("models.dev.{}.tmp", std::process::id()));
    fs::write(&tmp, &body).map_err(|err| format!("cache write {}: {err}", tmp.display()))?;
    if let Err(err) = fs::rename(&tmp, &path) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("cache rename {}: {err}", path.display()));
    }
    if let Ok(mut guard) = parsed_catalog_cache().lock() {
        *guard = None;
    }
    Ok(with_bundled_fallbacks(catalog))
}

// ---------------------------------------------------------------------------
// Online check (short timeout, cached, no DNS/UI blocking)
// ---------------------------------------------------------------------------

fn online_cache() -> &'static Mutex<Option<(Instant, bool)>> {
    static CACHE: OnceLock<Mutex<Option<(Instant, bool)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(None))
}

fn probe_internet() -> bool {
    // IP literals avoid blocking DNS resolution. Check two well-known anycast
    // endpoints so a single blocked address does not look like "offline".
    for target in ["1.1.1.1:443", "8.8.8.8:53"] {
        let Ok(addr) = target.parse::<SocketAddr>() else {
            continue;
        };
        if TcpStream::connect_timeout(&addr, ONLINE_PROBE_TIMEOUT).is_ok() {
            return true;
        }
    }
    false
}

/// Best-effort connectivity check with a short timeout, cached for 30 seconds.
pub fn internet_available() -> bool {
    let cache = online_cache();
    if let Ok(guard) = cache.lock() {
        if let Some((at, online)) = *guard {
            if at.elapsed() < ONLINE_CACHE_TTL {
                return online;
            }
        }
    }
    let online = probe_internet();
    if let Ok(mut guard) = cache.lock() {
        *guard = Some((Instant::now(), online));
    }
    online
}

// ---------------------------------------------------------------------------
// Provider/key selection and routing
// ---------------------------------------------------------------------------

/// A resolved chat endpoint. `Debug` redacts the API key.
#[derive(Clone, PartialEq, Eq)]
pub enum ChatRoute {
    Local {
        base_url: String,
        model: String,
    },
    Cloud {
        provider_id: String,
        provider_name: String,
        base_url: String,
        model: String,
        api_key: String,
    },
}

impl ChatRoute {
    pub fn local(base_url: impl Into<String>, model: impl Into<String>) -> Self {
        ChatRoute::Local {
            base_url: base_url.into(),
            model: model.into(),
        }
    }

    pub fn is_cloud(&self) -> bool {
        matches!(self, ChatRoute::Cloud { .. })
    }

    /// Kimi/Moonshot and OpenCode reasoning models may return
    /// `reasoning_content` alongside tool calls and expect it echoed back
    /// within the same assistant tool-call message.
    pub fn echoes_reasoning(&self) -> bool {
        match self {
            ChatRoute::Cloud { provider_id, .. } => {
                provider_id == "opencode" || provider_id.starts_with("moonshotai")
            }
            ChatRoute::Local { .. } => false,
        }
    }
}

impl fmt::Debug for ChatRoute {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ChatRoute::Local { base_url, model } => f
                .debug_struct("ChatRoute::Local")
                .field("base_url", base_url)
                .field("model", model)
                .finish(),
            ChatRoute::Cloud {
                provider_id,
                provider_name,
                base_url,
                model,
                ..
            } => f
                .debug_struct("ChatRoute::Cloud")
                .field("provider_id", provider_id)
                .field("provider_name", provider_name)
                .field("base_url", base_url)
                .field("model", model)
                .field("api_key", &"<redacted>")
                .finish(),
        }
    }
}

/// API keys must be single-line printable ASCII so they can be sent in an
/// Authorization header safely. Empty/whitespace keys are ignored.
pub fn is_valid_api_key(key: &str) -> bool {
    let key = key.trim();
    !key.is_empty() && key.len() <= 4096 && key.bytes().all(|byte| byte.is_ascii_graphic())
}

fn key_for_provider(
    cfg: &CloudConfig,
    provider: &ProviderInfo,
    env: &HashMap<String, String>,
) -> Option<String> {
    if let Some(key) = cfg.api_key(&provider.id) {
        if is_valid_api_key(key) {
            return Some(key.to_string());
        }
    }
    for name in &provider.env {
        if let Some(value) = env.get(name) {
            let value = value.trim();
            if is_valid_api_key(value) {
                return Some(value.to_string());
            }
        }
    }
    None
}

#[derive(Clone)]
struct CloudChoice {
    provider_id: String,
    provider_name: String,
    base_url: String,
    model: String,
    api_key: String,
}

fn choice_for_provider(
    cfg: &CloudConfig,
    provider: &ProviderInfo,
    env: &HashMap<String, String>,
) -> Option<CloudChoice> {
    let base_url = provider.base_url.trim().trim_end_matches('/').to_string();
    if !(base_url.starts_with("https://") || base_url.starts_with("http://")) {
        return None;
    }
    let api_key = key_for_provider(cfg, provider, env)?;
    let override_model = cfg.model.trim();
    let model = if !override_model.is_empty() {
        override_model.to_string()
    } else if !provider.default_model.trim().is_empty() {
        provider.default_model.trim().to_string()
    } else if let Some(model) = provider.models.first() {
        model.id.clone()
    } else {
        return None;
    };
    Some(CloudChoice {
        provider_id: provider.id.clone(),
        provider_name: provider.name.clone(),
        base_url,
        model,
        api_key,
    })
}

fn select_cloud(
    cfg: &CloudConfig,
    catalog: &Catalog,
    env: &HashMap<String, String>,
) -> Option<CloudChoice> {
    let selected = cfg.provider.trim();
    if selected.is_empty() || selected.eq_ignore_ascii_case("auto") {
        // Deterministic auto order: built-in providers first (Kimi/Moonshot,
        // Kimi China, OpenCode Zen), then any other saved provider id sorted.
        let mut candidates: Vec<String> = BUILTIN_PROVIDER_IDS
            .iter()
            .map(|id| id.to_string())
            .collect();
        let mut extras: Vec<String> = cfg
            .api_keys
            .keys()
            .filter(|id| !candidates.iter().any(|known| known == *id))
            .filter(|id| !id.eq_ignore_ascii_case("auto"))
            .cloned()
            .collect();
        extras.sort();
        candidates.extend(extras);
        for id in candidates {
            if let Some(provider) = catalog.get(&id) {
                if let Some(choice) = choice_for_provider(cfg, provider, env) {
                    return Some(choice);
                }
            }
        }
        None
    } else {
        let provider = catalog.get(selected)?;
        choice_for_provider(cfg, provider, env)
    }
}

/// Snapshot the relevant provider API-key environment variables (never logged).
pub fn env_snapshot(cfg: &CloudConfig, catalog: &Catalog) -> HashMap<String, String> {
    let mut ids: HashSet<String> = BUILTIN_PROVIDER_IDS
        .iter()
        .map(|id| id.to_string())
        .collect();
    ids.extend(cfg.api_keys.keys().cloned());
    let selected = cfg.provider.trim();
    if !selected.is_empty() && !selected.eq_ignore_ascii_case("auto") {
        ids.insert(selected.to_string());
    }
    let mut env = HashMap::new();
    for id in ids {
        let Some(provider) = catalog.get(&id) else {
            continue;
        };
        for name in &provider.env {
            if name.trim().is_empty() || env.contains_key(name) {
                continue;
            }
            if let Ok(value) = std::env::var(name) {
                if !value.trim().is_empty() {
                    env.insert(name.clone(), value);
                }
            }
        }
    }
    env
}

/// Pure route resolution (used by production with the cached catalog and by
/// tests with synthetic configs/env/connectivity).
pub fn resolve_chat_route(
    cfg: &CloudConfig,
    catalog: &Catalog,
    env: &HashMap<String, String>,
    online: bool,
    local_base_url: &str,
    local_model: &str,
) -> ChatRoute {
    if cfg.enabled && online {
        if let Some(choice) = select_cloud(cfg, catalog, env) {
            return ChatRoute::Cloud {
                provider_id: choice.provider_id,
                provider_name: choice.provider_name,
                base_url: choice.base_url,
                model: choice.model,
                api_key: choice.api_key,
            };
        }
    }
    ChatRoute::Local {
        base_url: local_base_url.to_string(),
        model: local_model.to_string(),
    }
}

/// Resolve the endpoint for the current config. Local is returned immediately
/// when cloud AI is disabled, offline, or no usable key is available.
pub fn current_route(cfg: &AppConfig, local_base_url: &str, local_model: &str) -> ChatRoute {
    if !cfg.cloud_ai.enabled {
        return ChatRoute::local(local_base_url, local_model);
    }
    let catalog = load_catalog();
    let env = env_snapshot(&cfg.cloud_ai, &catalog);
    // Do not probe connectivity or wait when no usable provider key exists.
    if select_cloud(&cfg.cloud_ai, &catalog, &env).is_none() {
        return ChatRoute::local(local_base_url, local_model);
    }
    let online = internet_available();
    resolve_chat_route(
        &cfg.cloud_ai,
        &catalog,
        &env,
        online,
        local_base_url,
        local_model,
    )
}

/// Short human-readable context size for the model picker.
pub fn format_context(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        let millions = tokens as f64 / 1_000_000.0;
        if (millions - millions.round()).abs() < 0.05 {
            format!("{:.0}M ctx", millions)
        } else {
            format!("{:.1}M ctx", millions)
        }
    } else if tokens >= 1_000 {
        format!("{}k ctx", tokens / 1_000)
    } else {
        format!("{tokens} ctx")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_MODELS_DEV: &str = r#"{
        "moonshotai": {
            "id": "moonshotai",
            "name": "Moonshot AI",
            "api": "https://api.moonshot.ai/v1",
            "env": ["MOONSHOT_API_KEY"],
            "models": {
                "kimi-k2.7-code": {"id": "kimi-k2.7-code", "name": "Kimi K2.7 Code", "release_date": "2026-06-12", "tool_call": true, "limit": {"context": 262144}},
                "kimi-k3.1-pro": {"id": "kimi-k3.1-pro", "name": "Kimi K3.1 Pro", "release_date": "2026-10-23", "tool_call": true, "limit": {"context": 1048576}}
            }
        },
        "opencode": {
            "id": "opencode",
            "name": "OpenCode",
            "api": "https://opencode.ai/inference/openai/v1",
            "env": ["OPENCODE_API_KEY"],
            "models": {
                "kimi-k3.1-pro": {"id": "kimi-k3.1-pro", "name": "Kimi K3.1 Pro", "release_date": "2026-10-23", "tool_call": true, "limit": {"context": 1048576}},
                "kimi-k3.1-pro-fast": {"id": "kimi-k3.1-pro-fast", "name": "Kimi K3.1 Pro Fast", "release_date": "2026-12-19", "tool_call": true, "limit": {"context": 1048576}}
            }
        },
        "custom": {
            "id": "custom",
            "name": "Custom Cloud",
            "api": "https://api.example.com/v1/",
            "env": ["CUSTOM_API_KEY"],
            "models": {
                "new-model": {"id": "new-model", "name": "New Model", "release_date": "2026-01-01", "tool_call": true}
            }
        },
        "no-api": {
            "id": "no-api",
            "name": "No API Provider",
            "env": [],
            "models": {"x": {"id": "x", "name": "X"}}
        }
    }"#;

    fn key_map(entries: &[(&str, &str)]) -> HashMap<String, String> {
        entries
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect()
    }

    #[test]
    fn bundled_catalog_has_kimi_and_opencode_fallbacks() {
        let catalog = bundled_catalog();
        let moonshot = catalog.get("moonshotai").expect("moonshotai");
        assert_eq!(moonshot.base_url, "https://api.moonshot.ai/v1");
        assert_eq!(moonshot.default_model, "kimi-k3.1-pro");
        assert!(moonshot.models.iter().any(|m| m.id == "kimi-k2.7-code"));
        assert_eq!(moonshot.env, vec!["MOONSHOT_API_KEY".to_string()]);

        let china = catalog.get("moonshotai-cn").expect("moonshotai-cn");
        assert_eq!(china.base_url, "https://api.moonshot.cn/v1");

        let opencode = catalog.get("opencode").expect("opencode");
        assert_eq!(opencode.base_url, "https://opencode.ai/inference/openai/v1");
        assert_eq!(opencode.default_model, "kimi-k3.1-pro");
        assert!(opencode
            .models
            .iter()
            .any(|m| m.id == "kimi-k3.1-pro-fast"));
        assert_eq!(opencode.env, vec!["OPENCODE_API_KEY".to_string()]);
    }

    #[test]
    fn models_dev_parsing_extracts_metadata_and_skips_non_http() {
        let catalog = parse_models_dev(SAMPLE_MODELS_DEV).unwrap();
        let opencode = catalog.get("opencode").unwrap();
        assert_eq!(opencode.base_url, "https://opencode.ai/inference/openai/v1");
        // Sorted newest first.
        assert_eq!(opencode.models[0].id, "kimi-k3.1-pro-fast");
        assert_eq!(opencode.models[0].context, Some(1_048_576));
        assert_eq!(opencode.default_model, "kimi-k3.1-pro");
        let custom = catalog.get("custom").unwrap();
        assert_eq!(custom.base_url, "https://api.example.com/v1");
        assert_eq!(custom.default_model, "new-model");
        assert!(catalog.get("no-api").is_none());
        assert!(parse_models_dev("{}").is_err());
        assert!(parse_models_dev("not json").is_err());
        assert_eq!(format_context(1_048_576), "1M ctx");
        assert_eq!(format_context(262_144), "262k ctx");
        assert_eq!(chat_completions_url("https://api.example.com/v1/"), "https://api.example.com/v1/chat/completions");
    }

    #[test]
    fn cloud_routes_when_enabled_online_and_keyed() {
        let catalog = parse_models_dev(SAMPLE_MODELS_DEV).unwrap();
        let env = HashMap::new();
        let local = ("http://127.0.0.1:9931", "lfm3-1.7b");

        let cfg = CloudConfig {
            enabled: true,
            provider: "moonshotai".to_string(),
            model: String::new(),
            api_keys: key_map(&[("moonshotai", "sk-moonshot-test-1234567890")]),
        };
        match resolve_chat_route(&cfg, &catalog, &env, true, local.0, local.1) {
            ChatRoute::Cloud { provider_id, base_url, model, api_key, .. } => {
                assert_eq!(provider_id, "moonshotai");
                assert_eq!(base_url, "https://api.moonshot.ai/v1");
                assert_eq!(model, "kimi-k3.1-pro");
                assert_eq!(api_key, "sk-moonshot-test-1234567890");
            }
            other => panic!("expected cloud route, got {other:?}"),
        }

        // Disabled cloud AI always stays local.
        let disabled = CloudConfig { enabled: false, ..cfg.clone() };
        assert!(!resolve_chat_route(&disabled, &catalog, &env, true, local.0, local.1).is_cloud());

        // Offline falls back to local even with key + enabled.
        match resolve_chat_route(&cfg, &catalog, &env, false, local.0, local.1) {
            ChatRoute::Local { base_url, model } => {
                assert_eq!(base_url, local.0);
                assert_eq!(model, local.1);
            }
            other => panic!("expected local fallback, got {other:?}"),
        }

        // No key falls back to local.
        let no_key = CloudConfig { api_keys: HashMap::new(), ..cfg.clone() };
        assert!(!resolve_chat_route(&no_key, &catalog, &env, true, local.0, local.1).is_cloud());
    }

    #[test]
    fn provider_selection_auto_priority_and_model_override() {
        let catalog = parse_models_dev(SAMPLE_MODELS_DEV).unwrap();
        let env = HashMap::new();
        let local = ("http://127.0.0.1:9931", "lfm3-1.7b");

        // Auto prefers Kimi/Moonshot global when both it and OpenCode have keys.
        let both = CloudConfig {
            enabled: true,
            provider: "auto".to_string(),
            model: String::new(),
            api_keys: key_map(&[
                ("opencode", "sk-opencode-1234567890"),
                ("moonshotai", "sk-moonshot-1234567890"),
            ]),
        };
        match resolve_chat_route(&both, &catalog, &env, true, local.0, local.1) {
            ChatRoute::Cloud { provider_id, base_url, .. } => {
                assert_eq!(provider_id, "moonshotai");
                assert_eq!(base_url, "https://api.moonshot.ai/v1");
            }
            other => panic!("expected moonshot auto route, got {other:?}"),
        }

        // Only OpenCode key -> auto picks OpenCode and uses its verified URL.
        let opencode_only = CloudConfig {
            enabled: true,
            provider: "auto".to_string(),
            model: String::new(),
            api_keys: key_map(&[("opencode", "sk-opencode-1234567890")]),
        };
        match resolve_chat_route(&opencode_only, &catalog, &env, true, local.0, local.1) {
            ChatRoute::Cloud { provider_id, base_url, model, .. } => {
                assert_eq!(provider_id, "opencode");
                assert_eq!(base_url, "https://opencode.ai/inference/openai/v1");
                assert_eq!(model, "kimi-k3.1-pro");
            }
            other => panic!("expected opencode route, got {other:?}"),
        }

        // Explicit provider + model override.
        let explicit = CloudConfig {
            enabled: true,
            provider: "opencode".to_string(),
            model: "kimi-k3.1-pro-fast".to_string(),
            api_keys: key_map(&[("opencode", "sk-opencode-1234567890")]),
        };
        match resolve_chat_route(&explicit, &catalog, &env, true, local.0, local.1) {
            ChatRoute::Cloud { provider_id, model, .. } => {
                assert_eq!(provider_id, "opencode");
                assert_eq!(model, "kimi-k3.1-pro-fast");
            }
            other => panic!("expected explicit opencode route, got {other:?}"),
        }

        // Explicit provider without its own key stays local (does not silently
        // reuse another provider's key).
        let missing = CloudConfig {
            enabled: true,
            provider: "opencode".to_string(),
            model: String::new(),
            api_keys: key_map(&[("moonshotai", "sk-moonshot-1234567890")]),
        };
        assert!(!resolve_chat_route(&missing, &catalog, &env, true, local.0, local.1).is_cloud());

        // Generic models.dev provider works when explicitly selected/keyed.
        let custom = CloudConfig {
            enabled: true,
            provider: "custom".to_string(),
            model: String::new(),
            api_keys: key_map(&[("custom", "sk-custom-1234567890")]),
        };
        match resolve_chat_route(&custom, &catalog, &env, true, local.0, local.1) {
            ChatRoute::Cloud { provider_id, base_url, model, .. } => {
                assert_eq!(provider_id, "custom");
                assert_eq!(base_url, "https://api.example.com/v1");
                assert_eq!(model, "new-model");
            }
            other => panic!("expected custom route, got {other:?}"),
        }
    }

    #[test]
    fn env_keys_are_supported_and_config_key_wins() {
        let catalog = parse_models_dev(SAMPLE_MODELS_DEV).unwrap();
        let local = ("http://127.0.0.1:9931", "lfm3-1.7b");
        let env = key_map(&[("MOONSHOT_API_KEY", "sk-env-moonshot-1234567890")]);
        let cfg = CloudConfig {
            enabled: true,
            provider: "auto".to_string(),
            model: String::new(),
            api_keys: HashMap::new(),
        };
        match resolve_chat_route(&cfg, &catalog, &env, true, local.0, local.1) {
            ChatRoute::Cloud { provider_id, api_key, .. } => {
                assert_eq!(provider_id, "moonshotai");
                assert_eq!(api_key, "sk-env-moonshot-1234567890");
            }
            other => panic!("expected env route, got {other:?}"),
        }
        let with_saved = CloudConfig {
            api_keys: key_map(&[("moonshotai", "sk-saved-moonshot-1234567890")]),
            ..cfg.clone()
        };
        match resolve_chat_route(&with_saved, &catalog, &env, true, local.0, local.1) {
            ChatRoute::Cloud { api_key, .. } => assert_eq!(api_key, "sk-saved-moonshot-1234567890"),
            other => panic!("expected saved key route, got {other:?}"),
        }
        // Header-unsafe keys are rejected.
        assert!(!is_valid_api_key("sk-bad key"));
        assert!(!is_valid_api_key("sk-bad\r\nkey"));
        assert!(!is_valid_api_key(""));
        assert!(is_valid_api_key("sk-good_key-1234"));
        let invalid = CloudConfig {
            enabled: true,
            provider: "auto".to_string(),
            model: String::new(),
            api_keys: key_map(&[("moonshotai", "sk-bad key")]),
        };
        assert!(!resolve_chat_route(&invalid, &catalog, &HashMap::new(), true, local.0, local.1).is_cloud());
    }

    #[test]
    fn route_debug_redacts_api_key() {
        let route = ChatRoute::Cloud {
            provider_id: "opencode".to_string(),
            provider_name: "OpenCode".to_string(),
            base_url: "https://opencode.ai/inference/openai/v1".to_string(),
            model: "kimi-k3.1-pro".to_string(),
            api_key: "sk-super-secret-value-123456".to_string(),
        };
        let debug = format!("{route:?}");
        assert!(debug.contains("<redacted>"));
        assert!(!debug.contains("sk-super-secret-value-123456"));
        assert!(route.is_cloud());
        assert!(route.echoes_reasoning());
        let local_route = ChatRoute::local("http://127.0.0.1:9931", "lfm3-1.7b");
        assert!(!local_route.is_cloud());
        assert!(!local_route.echoes_reasoning());
    }

    #[test]
    fn optional_network_refresh_writes_cache() {
        if std::env::var("LFM3_TEST_MODELS_DEV_NETWORK").is_err() {
            return;
        }
        let catalog = refresh_catalog_blocking().expect("fetch and cache models.dev");
        assert_eq!(
            catalog.get("opencode").expect("opencode").base_url,
            "https://opencode.ai/inference/openai/v1"
        );
        assert_eq!(
            catalog.get("moonshotai").expect("moonshotai").base_url,
            "https://api.moonshot.ai/v1"
        );
        let cached = fs::read_to_string(cache_path()).expect("cache file written");
        assert!(parse_models_dev(&cached).is_ok());
        assert!(!cache_needs_refresh());
    }

    #[test]
    fn optional_real_models_dev_fixture_parses() {
        let Ok(path) = std::env::var("LFM3_MODELS_DEV_FIXTURE") else {
            return;
        };
        let text = fs::read_to_string(&path).expect("read fixture");
        let catalog = parse_models_dev(&text).expect("parse real models.dev snapshot");
        let opencode = catalog.get("opencode").expect("opencode provider");
        assert_eq!(opencode.base_url, "https://opencode.ai/inference/openai/v1");
        assert!(opencode.models.iter().any(|m| m.id.starts_with("kimi-")));
        let moonshot = catalog.get("moonshotai").expect("moonshotai provider");
        assert_eq!(moonshot.base_url, "https://api.moonshot.ai/v1");
        assert!(moonshot.models.iter().any(|m| m.id == "kimi-k3.1-pro"));
        let moonshot_cn = catalog.get("moonshotai-cn").expect("moonshotai-cn provider");
        assert_eq!(moonshot_cn.base_url, "https://api.moonshot.cn/v1");
        assert!(catalog.get("openrouter").is_some());
    }
}
