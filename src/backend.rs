//! Backend for the LFM3 overlay app.
//!
//! Safety model:
//! - The LLM can only return text or request the two read-only file tools
//!   below. It cannot execute shell commands or write files.
//! - File tools are implemented in-process in Rust: no shell is involved,
//!   access is limited to the home directory, and sensitive/binary files are
//!   blocked.
//! - The only subprocess spawned during Q&A is `tldr` with a sanitized single
//!   command name, used purely as documentation lookup.
//! - Running a suggested command is only ever done from the UI after the user
//!   clicks Run and confirms in a dialog; that code lives in the UI, not here.

use gtk4 as gtk;
use gtk::gio::{self, prelude::AppInfoExt};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::fs;
use std::io::{Read, Write};
use std::net::UdpSocket;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const CHAT_BASE_URL: &str = "http://127.0.0.1:9931";
pub const MODEL: &str = "lfm3-1.7b";

// Exa web search (used for news / recent info and research topics). The key
// is never logged; it comes from EXA_API_KEY or the app config
// (~/.config/lfm3-gtk/config.json, editable in /settings).
const EXA_SEARCH_URL: &str = "https://api.exa.ai/search";
const WEB_SEARCH_DEFAULT_RESULTS: usize = 4;
const WEB_SEARCH_MAX_RESULTS: usize = 8;
const REPORT_MARKER_PREFIX: &str = "[HTML report: ";

pub const SYSTEM_PROMPT: &str = r#"You are a concise, practical Linux assistant on the user's computer (Linux desktop).

Your job: answer questions, check this computer's real state, find files, explain and run commands, and help launch things.

Capabilities and rules:
- You HAVE tools and can inspect this computer and run commands through them. Never say you cannot inspect the system or run a command when a tool can do it. Never claim to have read a file, run a command, or completed an action unless the tool returned its output. If a tool returns no results, an error, or a denial, say so briefly.
- Read-only tools run automatically. State-changing tools (run_terminal, adding/removing cron entries) normally show an Allow/Deny prompt in the app (in allow-all mode they run immediately); if denied, do not retry.
- You can do most tasks on this computer through the shell with run_terminal: create, write, read and edit files, change settings, install packages, manage services. Never say you cannot create files or change settings — call run_terminal with the right command.
- Tools:
  - search_files: search file and folder names under the home folder.
  - read_file: read a text file.
  - run_readonly: run one whitelisted read-only command on this computer (cd, ls, cat, head, tail, find, grep, rg, du, df, free, uname, ps, ip, ...). Use it when the answer depends on the actual state of this computer (which files exist, what OS or disk space, what is running, network/VPN status). It can NEVER change anything: mv, cp, rm, mkdir, rmdir, touch, ln, chmod, chown, apt, systemctl, etc. are rejected. No pipes, redirects, globs, or shell operators; run one simple command per call (for example "ip -brief addr" or "ip route", never "ip route | grep vpn"). `cd` changes the directory for later calls. You may chain at most 3 simple commands with &&.
  - tldr_lookup: return the local tldr documentation page for a command. Before you suggest any shell command, or whenever you are unsure about a command or its flags, call tldr_lookup for the base command and make sure your suggested command matches that page. Do not mention tldr in your final answer; the app shows tool use separately.
  - open_app: open/launch an installed desktop application by name. Use only when the user asks to open an app. The overlay closes automatically after launching.
  - get_weather: current weather plus a daily forecast. Pass days=7 when the user asks for a weekly or multi-day forecast (default 3). If the user does not say where, pass an empty location to auto-detect from the network.
  - get_system_info: OS, kernel, uptime, CPU, memory, load, battery, disk, network interfaces, active VPN (WireGuard/OpenVPN/tun) and local IP. Use for "what are my specs", battery, memory, disk, system health, and "what is my VPN / network status" questions.
  - get_current_time: current local date, time, timezone and weekday. Use whenever today's date, day or time matters.
  - fetch_url: fetch a web page (http/https) and return its readable text. Use when the user gives a URL or asks you to read a page; never invent page contents.
  - web_search: search the live web via Exa for recent events/news/current information (NOT weather — use get_weather) and for complex research topics that need up-to-date sources beyond your knowledge. Pass recent_days (1 = today, 7 = this week, 30 = this month) whenever the user asks about recent/latest/news/current events; set max_results 3-6. It saves and shows a formatted HTML results page to the user. After using it, summarize the key points in a few bullets and cite the source URLs from the results; never invent facts or URLs not in the results. Do not use web_search for weather, local system info, simple arithmetic, time, or things you reliably know.
  - open_path: open a URL or a file/folder in the default app. The overlay closes after opening. Use only when the user asks to open that file, folder or link.
  - send_notification: show a desktop notification with a title and message.
  - calculate: evaluate an arithmetic expression (digits and + - * / ( ) . % ^ only). Use it instead of doing arithmetic in your head when precision matters.
  - save_note: append a note to ~/.local/share/lfm3-gtk/notes.md. Use ONLY when the user asks you to remember a note; to create any other file (a markdown file, poems, a document in Downloads, ...) use run_terminal instead.
  - run_terminal: run a real shell command in a non-interactive bash shell (30 s timeout) and return its output. Use it to create, write, read, edit, move, copy, delete or rename files/folders (e.g. `mkdir -p DIR && cat > FILE <<'EOF' ... EOF`), change settings (gsettings, dconf, config files), install packages, manage user services, and for any other command that changes state, whenever the user asks you to do it ("move this to Downloads", "create a markdown file with 10 poems", "delete that file", "turn off animations", "run X"). Never try those commands in run_readonly, and never reply that you cannot create/edit files — use run_terminal. The user may be asked to approve each command in the app; if denied, do not retry and do not re-run it as run_readonly. Do not use it for read-only inspection (use run_readonly) or for GUI apps (use open_app).
  - manage_cron: list, add, or remove entries in the user's crontab (schedule + command). Add/remove require user approval in the app; list does not. Use only when the user asks about cronjobs.
- When the user asks about THIS computer (files, network, VPN, disk, processes, battery, system state) or says "run it yourself" / "check it yourself" / "run those commands", use the read-only tools (get_system_info, run_readonly, search_files, read_file) and answer from their output. Never tell the user to run a read-only check themselves when a tool can do it, and never answer such a request by merely repeating your previous answer.
- Only use tools when they help answer the question. Always pass a non-empty query to search_files and a real path to read_file.
- For actions the tools cannot do or the user prefers to run themselves, put the command in a fenced `bash` block; the user decides whether to run it.
- Put every suggested shell command in its own fenced code block tagged `bash`, one command per line, without a leading "$".
- Prefer simple, standard commands. If you are unsure of a command or flag, say so briefly instead of inventing one.
- Linux paths are case-sensitive. For the user's standard folders (Downloads, Documents, Desktop, Pictures, Music, Videos, ...) use the exact paths from the "Known user folders" list at the end of this prompt — e.g. use ~/Downloads, never ~/downloads or ~/Download. Never create a new folder merely because you guessed a different capitalization; check with run_readonly (`ls ~`) if unsure.
- Earlier turns are in the conversation history. For a follow-up, answer only the new request; do not repeat information you already gave.
- Keep explanatory answers short and direct (usually under 150 words). Skip preamble, get straight to the answer. Reply in the user's language. This brevity rule is ONLY for explanations: when the user asks you to write content (files, documents, poems, stories, lists, code), produce complete, original, well-written content with the requested count and a reasonable length (e.g. 10 complete poems with several vivid lines each) in one go — never use placeholder or filler text, never shorten or summarize it. You may append the content in several `cat >>` calls if it is too long for one command.
"#;

/// Appended to the system prompt only while "Allow all commands" mode is on.
const ALLOW_ALL_PROMPT_SECTION: &str = r#"
APPROVAL MODE — ALLOW ALL COMMANDS IS ON:
You can run ANY shell command directly with run_terminal; no approval prompt will be shown to the user. Use run_terminal freely for most tasks: creating, writing, reading, editing, moving, copying or deleting files and folders (write a file with a heredoc such as `cat > EXACT_PATH <<'EOF' ... EOF`, creating its parent folder first with `mkdir -p` only if needed), changing settings (gsettings, dconf, config files), installing or removing packages, and managing user services. When the user asks you to do something a shell command can do, DO IT with run_terminal right away using the exact path the user asked for instead of saying you cannot or telling the user to run it themselves. Do not ask for permission first; only skip running when the user explicitly says not to.
"#;

// ---------------------------------------------------------------------------
// Profiles: adapt model settings to what the user asks / what the model is
// doing (thinking, verbosity, temperature, token budgets, and optionally a
// different model endpoint via the `profiles` map in
// ~/.config/lfm3-gtk/config.json).
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProfileKind {
    Quick,
    Detailed,
    Deep,
    Creative,
}

impl ProfileKind {
    fn parse(word: &str) -> Option<Self> {
        match word.to_lowercase().as_str() {
            "quick" | "brief" | "fast" | "short" => Some(ProfileKind::Quick),
            "detailed" | "detail" | "long" => Some(ProfileKind::Detailed),
            "deep" | "think" | "reason" => Some(ProfileKind::Deep),
            "creative" | "write" => Some(ProfileKind::Creative),
            _ => None,
        }
    }
}

#[derive(Clone, Debug)]
struct Profile {
    name: &'static str,
    url: String,
    model: String,
    thinking: bool,
    temperature: f32,
    max_answer_tokens: u32,
    max_tool_tokens: u32,
    directive: &'static str,
}

const QUICK_DIRECTIVE: &str = "\nPROFILE — quick: Keep the answer very short and direct (a sentence or two, under ~75 words). Skip preamble; if a tool is needed, call it directly.\n";
const DETAILED_DIRECTIVE: &str = "\nPROFILE — detailed: This overrides the usual short-answer rule. Give a clear, accurate, well-structured answer with useful specifics or examples (up to ~250 words), using short paragraphs or bullets.\n";
const DEEP_DIRECTIVE: &str = "\nPROFILE — deep: This is a complex reasoning task; think it through carefully before answering. This overrides the usual short-answer rule: give a clear, well-structured answer with the key reasoning steps and a concrete conclusion (up to ~350 words). Use tools when they help.\n";
const CREATIVE_DIRECTIVE: &str = "\nPROFILE — creative: This overrides the usual brevity rule. Write the complete, original, vivid content the user asked for, with the requested item count and a satisfying length (e.g. every poem several lines with imagery; every section several sentences). Never use placeholders or filler text; never summarize or shorten the requested content. Do not add meta commentary.\n";

fn default_profile(kind: ProfileKind) -> Profile {
    match kind {
        ProfileKind::Quick => Profile {
            name: "quick",
            url: CHAT_BASE_URL.to_string(),
            model: MODEL.to_string(),
            thinking: false,
            temperature: 0.1,
            max_answer_tokens: MAX_ANSWER_TOKENS,
            max_tool_tokens: MAX_TOOL_TURN_TOKENS,
            directive: QUICK_DIRECTIVE,
        },
        ProfileKind::Detailed => Profile {
            name: "detailed",
            url: CHAT_BASE_URL.to_string(),
            model: MODEL.to_string(),
            thinking: false,
            temperature: 0.2,
            max_answer_tokens: MAX_ANSWER_TOKENS,
            max_tool_tokens: MAX_TOOL_TURN_TOKENS,
            directive: DETAILED_DIRECTIVE,
        },
        ProfileKind::Deep => Profile {
            name: "deep",
            url: CHAT_BASE_URL.to_string(),
            model: MODEL.to_string(),
            thinking: true,
            temperature: 0.1,
            max_answer_tokens: 3072,
            max_tool_tokens: 5120,
            directive: DEEP_DIRECTIVE,
        },
        ProfileKind::Creative => Profile {
            name: "creative",
            url: CHAT_BASE_URL.to_string(),
            model: MODEL.to_string(),
            thinking: false,
            temperature: 0.7,
            max_answer_tokens: 3072,
            max_tool_tokens: 5120,
            directive: CREATIVE_DIRECTIVE,
        },
    }
}

/// Default profile of `kind`, with optional per-profile overrides from the
/// `profiles` map in `~/.config/lfm3-gtk/config.json`
/// (url/model/temperature/thinking/token budgets). This is also how a profile
/// can point at another model.
fn build_profile(kind: ProfileKind) -> Profile {
    let mut profile = default_profile(kind);
    let overrides = crate::config::load().profiles;
    if let Some(o) = overrides.get(profile.name) {
        if let Some(url) = &o.url {
            let url = url.trim().trim_end_matches('/');
            if url.starts_with("http://") || url.starts_with("https://") {
                profile.url = url.to_string();
            }
        }
        if let Some(model) = &o.model {
            let model = model.trim();
            if !model.is_empty() {
                profile.model = model.to_string();
            }
        }
        if let Some(t) = o.temperature {
            profile.temperature = t.clamp(0.0, 2.0);
        }
        if let Some(b) = o.thinking {
            profile.thinking = b;
        }
        if let Some(n) = o.max_answer_tokens {
            profile.max_answer_tokens = n.clamp(512, 8192);
        }
        if let Some(n) = o.max_tool_tokens {
            profile.max_tool_tokens = n.clamp(512, 8192);
        }
    }
    profile
}

/// Pick a profile from the wording of the request. Explicit slash directives
/// (`/quick`, `/detailed`, `/deep`, `/creative`) override this.
fn select_profile_kind(question: &str) -> ProfileKind {
    let q = question.to_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| q.contains(w));

    let creative_nouns = [
        "poem", "poems", "story", "stories", "essay", "lyrics", "haiku", "song", "novel",
        "screenplay", "blog post", "article", "speech", "caption", "creative writing", "joke",
    ];
    let creative_verbs = [
        "write", "compose", "draft", "create", "generate", "make up", "tell me a",
    ];
    if has(&creative_nouns) && has(&creative_verbs) {
        return ProfileKind::Creative;
    }

    let deep_words = [
        "why ", "why?", "debug", "analyze", "analyse", "plan ", "plan?", "design", "architecture",
        "compare", "trade-off", "tradeoff", "prove", "solve", "derive", "algorithm", "strategy",
        "evaluate", "optimize", "optimise", "root cause", "reason about", "think carefully",
        "step by step", "explain why", "how does", "how do i",
    ];
    if has(&deep_words) {
        return ProfileKind::Deep;
    }

    let detailed_words = [
        "in detail", "detailed", "thorough", "comprehensive", "elaborate", "explain", "how to",
        "what is", "what's the difference", "difference between", "guide", "tutorial",
    ];
    if has(&detailed_words) {
        return ProfileKind::Detailed;
    }
    ProfileKind::Quick
}

/// Strip a leading `/quick`, `/detailed`, `/deep` or `/creative` directive.
/// Unknown `/...` text (e.g. a path) is left untouched.
fn split_profile_directive(question: &str) -> (Option<ProfileKind>, &str) {
    let trimmed = question.trim_start();
    if let Some(rest) = trimmed.strip_prefix('/') {
        let (cmd, after) = match rest.find(char::is_whitespace) {
            Some(pos) => (&rest[..pos], &rest[pos..]),
            None => (rest, ""),
        };
        let after = after.trim();
        if let Some(kind) = ProfileKind::parse(cmd) {
            if !after.is_empty() {
                return (Some(kind), after);
            }
        }
    }
    (None, question.trim())
}

const HISTORY_MESSAGES: usize = 4;
/// Response budget for a normal final-answer turn.
const MAX_ANSWER_TOKENS: u32 = 2048;
/// Larger response budget for turns that call tools, so long commands/file
/// contents (e.g. heredocs written via run_terminal) are not cut off.
const MAX_TOOL_TURN_TOKENS: u32 = 4096;
/// Must match `--ctx-size` in /etc/systemd/system/lfm3.service; used to clamp
/// the per-turn max_tokens so prompt + response never overflow the context.
const MODEL_CTX_SIZE: u32 = 16384;
const MAX_TLDR_PAGE_CHARS: usize = 1100;
const MAX_TOOL_ROUNDS: usize = 6;
const READ_FILE_DEFAULT_LINES: usize = 120;
const READ_FILE_HARD_MAX_LINES: usize = 300;
const READ_FILE_MAX_BYTES: usize = 24 * 1024;
const SEARCH_DEFAULT_LIMIT: usize = 15;
const SEARCH_MAX_LIMIT: usize = 30;
const MAX_INDEXED_FILES: usize = 200_000;
const MAX_INDEX_DEPTH: usize = 14;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Message {
    pub role: String,
    pub content: String,
}

impl Message {
    pub fn new(role: &str, content: impl Into<String>) -> Self {
        Self {
            role: role.to_string(),
            content: content.into(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct AskResult {
    pub answer: String,
    pub tldr_note: Option<String>,
    pub tools_note: Option<String>,
    /// True when a tool launched an app, so the overlay should close and get out of the way.
    pub close_overlay: bool,
    /// Local HTML search-report files created by `web_search` (to show the user).
    pub search_reports: Vec<String>,
    /// Average decode speed reported by llama-server for this request (tok/s).
    pub tokens_per_second: Option<f64>,
}

/// A dangerous/state-changing tool call that must be approved by the user in
/// the UI before anything runs.
#[derive(Debug, Clone)]
pub struct ToolConfirm {
    pub title: String,
    pub detail: String,
}

pub type ConfirmFn = Arc<dyn Fn(ToolConfirm) -> bool + Send + Sync>;

/// Live progress text ("LFM is ...") sent to the UI while a request is running.
pub type ProgressFn = Arc<dyn Fn(String) + Send + Sync>;

struct AssistantTurn {
    content: String,
    tool_calls: Vec<Value>,
    reasoning_content: Option<String>,
    finish_reason: String,
    predicted_n: f64,
    predicted_ms: f64,
}

struct CompletionFailure {
    message: String,
    fallback_to_local: bool,
}

impl CompletionFailure {
    fn fatal(message: String) -> Self {
        Self {
            message,
            fallback_to_local: false,
        }
    }
}

/// Per-turn output budget: final answers use the profile's answer budget;
/// tool-call turns use its (larger) tool budget. Clamped to the context left
/// after a conservative prompt estimate so prompt + response fit in n_ctx.
fn response_token_budget(with_tools: bool, messages: &[Value], profile: &Profile) -> u32 {
    let cap = if with_tools {
        profile.max_tool_tokens
    } else {
        profile.max_answer_tokens
    };
    let mut chars = serde_json::to_string(messages).map(|s| s.len()).unwrap_or(0);
    if with_tools {
        chars += serde_json::to_string(&tool_definitions()).map(|s| s.len()).unwrap_or(0);
    }
    let estimated_prompt_tokens = chars / 3 + 256;
    let available = (MODEL_CTX_SIZE as usize).saturating_sub(estimated_prompt_tokens + 256);
    cap.min(available.max(512) as u32)
}

/// Remove inline `<think>...</think>` reasoning blocks from final text.
fn strip_think_blocks(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    loop {
        let Some(start) = rest.find("<think>") else {
            out.push_str(rest);
            break;
        };
        out.push_str(&rest[..start]);
        if let Some(end_rel) = rest[start..].find("</think>") {
            rest = &rest[start + end_rel + "</think>".len()..];
        } else {
            // Unterminated thinking: drop the remainder.
            break;
        }
    }
    out.trim().to_string()
}

/// Remove raw `<tool_call>...</tool_call>` markup that the small model
/// sometimes emits as plain text instead of structured tool calls.
fn strip_tool_markup(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    loop {
        let Some(start) = rest.find("<tool_call>") else {
            out.push_str(rest);
            break;
        };
        out.push_str(&rest[..start]);
        if let Some(end_rel) = rest[start..].find("</tool_call>") {
            rest = &rest[start + end_rel + "</tool_call>".len()..];
        } else {
            // Unterminated tool-call markup: drop the remainder.
            break;
        }
    }
    strip_think_blocks(&out.replace("<think>", "").replace("</think>", ""))
}

fn redact_secret(text: &str, secret: Option<&str>) -> String {
    match secret.filter(|value| !value.is_empty()) {
        Some(secret) => text.replace(secret, "[redacted]"),
        None => text.to_string(),
    }
}

fn extract_message_content(message: &Value) -> String {
    match message.get("content") {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|part| {
                part.as_str()
                    .or_else(|| part.get("text").and_then(Value::as_str))
            })
            .collect::<Vec<_>>()
            .join(""),
        _ => String::new(),
    }
}

/// OpenAI-compatible providers normally send `function.arguments` as a JSON
/// string, but some cloud gateways return an object. Normalize to a string so
/// the tool loop never loses arguments or panics.
fn normalize_tool_calls(raw: &[Value]) -> Vec<Value> {
    let mut calls = raw.to_vec();
    for call in &mut calls {
        let Some(function) = call.get_mut("function").and_then(Value::as_object_mut) else {
            continue;
        };
        let arguments = match function.get("arguments") {
            Some(Value::String(_)) | Some(Value::Null) | None => continue,
            Some(other) => other.to_string(),
        };
        function.insert("arguments".to_string(), Value::String(arguments));
    }
    calls
}

/// POST one chat completions request. Local requests keep the original
/// llama.cpp request shape; cloud requests use the OpenAI-compatible shape
/// with Bearer auth and no llama.cpp-only fields.
fn post_completion(
    messages: &[Value],
    with_tools: bool,
    profile: &Profile,
    route: &crate::cloud::ChatRoute,
) -> Result<AssistantTurn, CompletionFailure> {
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(180))
        .build();
    let max_tokens = response_token_budget(with_tools, messages, profile);
    let (endpoint, mut body, auth_key, local_url, label, bad_label) = match route {
        crate::cloud::ChatRoute::Local { base_url, model } => {
            let body = json!({
                "model": model,
                "messages": messages,
                "max_tokens": max_tokens,
                "temperature": profile.temperature,
                "top_k": 50,
                "repeat_penalty": 1.1,
                "chat_template_kwargs": { "enable_thinking": profile.thinking }
            });
            let base = base_url.trim().trim_end_matches('/');
            (
                format!("{base}/v1/chat/completions"),
                body,
                None,
                Some(base_url.clone()),
                "LFM3 service".to_string(),
                "LFM3".to_string(),
            )
        }
        crate::cloud::ChatRoute::Cloud {
            provider_name,
            base_url,
            model,
            api_key,
            ..
        } => {
            let body = json!({
                "model": model,
                "messages": messages,
                "max_tokens": max_tokens,
                "temperature": profile.temperature,
                "stream": false
            });
            (
                crate::cloud::chat_completions_url(base_url),
                body,
                Some(api_key.clone()),
                None,
                format!("Cloud AI ({provider_name})"),
                format!("Cloud AI ({provider_name})"),
            )
        }
    };
    if with_tools {
        let defs = tool_definitions();
        if !defs.as_array().map(|arr| arr.is_empty()).unwrap_or(true) {
            body["tools"] = defs;
            body["tool_choice"] = json!("auto");
        }
    }

    let mut request = agent
        .post(&endpoint)
        .set("Content-Type", "application/json");
    if let Some(key) = auth_key.as_deref() {
        request = request
            .set("Authorization", &format!("Bearer {key}"))
            .set("User-Agent", &format!("lfm3-gtk/{}", env!("CARGO_PKG_VERSION")));
    }
    let response = match request.send_json(body) {
        Ok(response) => response,
        Err(ureq::Error::Status(code, response)) => {
            let text = response.into_string().unwrap_or_default();
            let snippet: String = redact_secret(&text, auth_key.as_deref())
                .chars()
                .take(200)
                .collect();
            return Err(CompletionFailure {
                message: format!("{label} returned HTTP {code}. {snippet}"),
                // Auth/model errors should be shown to the user rather than
                // silently hidden; rate limits/outages degrade to local.
                fallback_to_local: route.is_cloud() && (code == 429 || code >= 500),
            });
        }
        Err(error) => {
            let error_text = redact_secret(&error.to_string(), auth_key.as_deref());
            let message = match &local_url {
                Some(url) => format!(
                    "LFM3 service is not reachable at {url} ({error_text}).\nStart it with: sudo systemctl start lfm3"
                ),
                None => format!("{label} is not reachable ({error_text})."),
            };
            return Err(CompletionFailure {
                message,
                fallback_to_local: route.is_cloud(),
            });
        }
    };

    let value: Value = response.into_json().map_err(|error| CompletionFailure {
        message: format!("Bad response from {bad_label}: {error}"),
        fallback_to_local: route.is_cloud(),
    })?;
    let message = value
        .pointer("/choices/0/message")
        .ok_or_else(|| CompletionFailure {
            message: format!("Bad response from {bad_label}: missing message."),
            fallback_to_local: route.is_cloud(),
        })?;
    let content = strip_tool_markup(&extract_message_content(message));
    let tool_calls = normalize_tool_calls(
        message
            .get("tool_calls")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]),
    );
    let reasoning_content = message
        .get("reasoning_content")
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map(str::to_string);
    let finish_reason = value
        .pointer("/choices/0/finish_reason")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let timings = value.get("timings");
    let predicted_n = timings
        .and_then(|t| t.get("predicted_n"))
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let predicted_ms = timings
        .and_then(|t| t.get("predicted_ms"))
        .and_then(Value::as_f64)
        .unwrap_or(0.0);

    if content.is_empty() && tool_calls.is_empty() {
        let reasoning = reasoning_content
            .as_deref()
            .or_else(|| message.get("reasoning").and_then(Value::as_str))
            .unwrap_or("");
        if !reasoning.is_empty() {
            return Err(CompletionFailure::fatal(
                "The model only produced reasoning and no final answer. Try rephrasing the question."
                    .to_string(),
            ));
        }
        return Err(CompletionFailure::fatal(
            "The model returned an empty answer.".to_string(),
        ));
    }
    Ok(AssistantTurn {
        content,
        tool_calls,
        reasoning_content,
        finish_reason,
        predicted_n,
        predicted_ms,
    })
}

/// POST a chat completion request to the active route. If a cloud request
/// fails for connectivity/rate-limit/5xx reasons, switch to the local
/// llama-server for this and later rounds instead of failing the question.
fn chat_completion(
    messages: &[Value],
    with_tools: bool,
    profile: &Profile,
    route: &mut crate::cloud::ChatRoute,
) -> Result<AssistantTurn, String> {
    match post_completion(messages, with_tools, profile, route) {
        Ok(turn) => Ok(turn),
        Err(failure) if route.is_cloud() && failure.fallback_to_local => {
            let cloud_error = failure.message;
            let local_route = crate::cloud::ChatRoute::local(profile.url.clone(), profile.model.clone());
            match post_completion(messages, with_tools, profile, &local_route) {
                Ok(turn) => {
                    *route = local_route;
                    Ok(turn)
                }
                Err(local_failure) => Err(format!(
                    "{cloud_error} Local fallback failed: {}",
                    local_failure.message
                )),
            }
        }
        Err(failure) => Err(failure.message),
    }
}

/// Assistant tool-call message for the next round. Kimi/OpenCode reasoning
/// models expect `reasoning_content` echoed alongside tool calls; local
/// llama-server requests keep the original message shape.
fn assistant_tool_message(
    route: &crate::cloud::ChatRoute,
    turn: &AssistantTurn,
) -> Value {
    let mut message = json!({
        "role": "assistant",
        "content": turn.content,
        "tool_calls": turn.tool_calls
    });
    if route.echoes_reasoning() {
        if let Some(reasoning) = turn
            .reasoning_content
            .as_deref()
            .filter(|text| !text.is_empty())
        {
            message["reasoning_content"] = json!(reasoning);
        }
    }
    message
}

// ---------------------------------------------------------------------------
// Read-only file tools
// ---------------------------------------------------------------------------

fn all_tool_definitions() -> Value {
    json!([
        {
            "type": "function",
            "function": {
                "name": "search_files",
                "description": "Search file and directory names under the user's home folder (substring ranking with an fzf fuzzy fallback, e.g. 'thmbnl' matches 'thumbnail'). Use this to locate files, folders, or projects. Returns matching absolute paths.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "query": {
                            "type": "string",
                            "description": "Words to match in paths, e.g. a filename, folder name, or project name"
                        },
                        "limit": {
                            "type": "integer",
                            "description": "Maximum number of results (default 15, max 30)"
                        }
                    },
                    "required": ["query"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "read_file",
                "description": "Read a UTF-8 text file from the user's home folder. Sensitive files (keys, passwords, browser data, .env) and binary files are blocked.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": {
                            "type": "string",
                            "description": "Absolute path, ~/path, or path relative to the home folder"
                        },
                        "max_lines": {
                            "type": "integer",
                            "description": "Maximum lines to return (default 120, max 300)"
                        }
                    },
                    "required": ["path"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "run_readonly",
                "description": "Run whitelisted read-only commands on this computer and return their output. Allowed commands: cd, pwd, ls, cat, head, tail, wc, stat, file, find, grep, rg, du, df, free, uname, whoami, id, date, which, realpath, readlink, basename, dirname, sort, cut, tr, tree, lsblk, uptime, ps, hostname, groups, nproc, lscpu, lspci, lsusb, ip (read-only forms only: ip addr, ip link, ip route, ip neigh, ip rule, e.g. \"ip -brief addr\" or \"ip route\"). You may chain up to 3 simple commands with &&, e.g. \"cd DIR && ls -la\" or \"cd DIR && cat Cargo.toml\"; `cd DIR` alone also changes the directory for later calls. No pipes, redirects, globs, command substitution, ; or other shell operators. Sensitive paths and write/exec flags are blocked. State-changing commands (mv, cp, rm, mkdir, rmdir, touch, ln, chmod, chown, ...) are never allowed here — use run_terminal for those.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "command": {
                            "type": "string",
                            "description": "A single read-only command line, e.g. \"ls -la ~/Documents\" or \"cat /etc/os-release\""
                        }
                    },
                    "required": ["command"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "tldr_lookup",
                "description": "Look up the local tldr documentation page for a single command (e.g. ls, find, tar, systemctl) to check its exact syntax and flags. Call this before suggesting a command or when unsure about options.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "command": {
                            "type": "string",
                            "description": "Base command name, e.g. \"ls\" or \"tar\""
                        }
                    },
                    "required": ["command"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "open_app",
                "description": "Open/launch an installed desktop application by name (e.g. Firefox, Files, Calculator). Use only when the user asks to open an app. The overlay closes after launching.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "name": {
                            "type": "string",
                            "description": "Application name, e.g. \"Firefox\", \"Files\", \"Calculator\""
                        }
                    },
                    "required": ["name"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "get_weather",
                "description": "Get the current weather and a daily forecast (1 to 7 days) for a location using open-meteo. Use days=7 for a weekly/multi-day outlook; default 3. Returns current condition, temperature, feels-like, humidity, wind, and each day's condition with min/max temperature, precipitation chance and amount. If no location is given, auto-detects approximate location from the network.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "location": {
                            "type": "string",
                            "description": "City or place, e.g. \"Berlin\" or \"Tokyo, Japan\". Empty or omitted for auto-detect."
                        },
                        "days": {
                            "type": "integer",
                            "description": "Number of forecast days, 1-7 (default 3; use 7 for a full weekly forecast)"
                        }
                    },
                    "required": []
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "get_system_info",
                "description": "Return read-only system information: OS, kernel, hostname, uptime, CPU model/cores, memory usage, load average, battery status, root disk usage, user folders (Desktop, Documents, Downloads, ...), network interfaces, active VPN connection (WireGuard/OpenVPN/tun/ppp), default route, desktop session and internet source IP. Use this for network or VPN status questions (\"what is my VPN\", \"am I on a VPN\") or to look up the exact path of a standard folder.",
                "parameters": {
                    "type": "object",
                    "properties": {},
                    "required": []
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "get_current_time",
                "description": "Return the current local date, time, timezone and weekday of this computer.",
                "parameters": {
                    "type": "object",
                    "properties": {},
                    "required": []
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "fetch_url",
                "description": "Fetch an http/https web page and return its readable text (title + plain text, up to ~3500 characters). Does not log in or submit forms.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "url": {
                            "type": "string",
                            "description": "Full http:// or https:// URL"
                        }
                    },
                    "required": ["url"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "web_search",
                "description": "Search the live web via Exa for recent events/news/current information (not weather; use get_weather) or complex research topics needing up-to-date sources. Returns titles, URLs, publication dates and snippets, and saves + displays a formatted HTML results page to the user. Set recent_days for news/recent questions. Cite source URLs from the results; never invent facts or URLs.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "query": {
                            "type": "string",
                            "description": "Specific natural-language search query, e.g. 'latest Linux kernel release news' or 'how do solar panels work'"
                        },
                        "max_results": {
                            "type": "integer",
                            "description": "Number of results to return, 1-8 (default 4)"
                        },
                        "recent_days": {
                            "type": "integer",
                            "description": "Only include results published in the last N days (1-365). Use for news/recent/current questions; also switches Exa to fresher auto mode."
                        }
                    },
                    "required": ["query"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "open_path",
                "description": "Open a URL (http/https) or a file/folder under the home folder using the default application. Use only when the user asks to open that file, folder or link. The overlay closes after opening.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "target": {
                            "type": "string",
                            "description": "An http/https URL, an absolute path, ~/path, or a path relative to the home folder"
                        }
                    },
                    "required": ["target"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "send_notification",
                "description": "Show a desktop notification with a short title and message. Use for reminders or when the user asks to notify them.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "title": {
                            "type": "string",
                            "description": "Notification title (short)"
                        },
                        "message": {
                            "type": "string",
                            "description": "Notification body text"
                        }
                    },
                    "required": ["title", "message"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "calculate",
                "description": "Evaluate an arithmetic expression exactly using bc (digits, whitespace and + - * / ( ) . % ^ only). Use for calculations instead of guessing.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "expression": {
                            "type": "string",
                            "description": "Arithmetic expression, e.g. \"(1234.5 * 0.18) / 3\""
                        }
                    },
                    "required": ["expression"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "save_note",
                "description": "Append a short note to the user's notes file (~/.local/share/lfm3-gtk/notes.md) with a timestamp. Use when the user asks you to remember/note something.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "text": {
                            "type": "string",
                            "description": "Note text to remember"
                        }
                    },
                    "required": ["text"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "run_terminal",
                "description": "Run a shell command in a non-interactive bash shell (30 s timeout) and return its output. Use this to move, copy, delete, rename or create files/folders and for any other state-changing command the user asks you to do. Requires user approval in the app unless the user enabled allow-all mode. Not for read-only inspection (use run_readonly) and not for GUI apps (use open_app).",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "command": {
                            "type": "string",
                            "description": "The shell command to run"
                        }
                    },
                    "required": ["command"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "manage_cron",
                "description": "Inspect or change the user's crontab. action='list' shows it; 'add' adds a schedule+command line (requires user approval); 'remove' removes lines containing a pattern (requires user approval). Use only when the user asks about cronjobs.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "action": {
                            "type": "string",
                            "enum": ["list", "add", "remove"],
                            "description": "list, add, or remove"
                        },
                        "schedule": {
                            "type": "string",
                            "description": "Cron schedule with 5 fields, e.g. '0 9 * * *' (for add)"
                        },
                        "command": {
                            "type": "string",
                            "description": "Command to run on schedule (for add)"
                        },
                        "name": {
                            "type": "string",
                            "description": "Optional short label/comment for the cronjob (for add)"
                        },
                        "pattern": {
                            "type": "string",
                            "description": "Substring/exact line to remove from crontab (for remove)"
                        }
                    },
                    "required": ["action"]
                }
            }
        }
    ])
}

/// Catalog for the /settings dialog: (tool name, short description).
pub fn tool_catalog() -> Vec<(String, String)> {
    let defs = all_tool_definitions();
    let mut out = Vec::new();
    if let Some(arr) = defs.as_array() {
        for d in arr {
            let name = d
                .pointer("/function/name")
                .and_then(Value::as_str)
                .unwrap_or("");
            let desc = d
                .pointer("/function/description")
                .and_then(Value::as_str)
                .unwrap_or("");
            if name.is_empty() {
                continue;
            }
            let short = desc.split_once(". ").map(|(first, _)| first).unwrap_or(desc);
            out.push((name.to_string(), truncate_chars(short.trim(), 90)));
        }
    }
    out
}

fn filter_tool_definitions(all: &Value, disabled: &[String]) -> Value {
    let filtered: Vec<Value> = all
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter(|d| {
                    let name = d
                        .pointer("/function/name")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    !disabled.iter().any(|x| x == name)
                })
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    Value::Array(filtered)
}

/// Tool definitions currently offered to the model (disabled tools from
/// /settings are removed).
pub fn tool_definitions() -> Value {
    filter_tool_definitions(&all_tool_definitions(), &crate::config::load().disabled_tools)
}

fn home_dir() -> PathBuf {
    crate::config::home_dir()
}

/// Directories never walked when building the file-name index. Besides build
/// caches these include secret stores so the model cannot even list them.
const SKIP_DIR_NAMES: &[&str] = &[
    ".git",
    "node_modules",
    "target",
    ".cache",
    ".cargo",
    ".rustup",
    ".npm",
    ".pnpm-store",
    "snap",
    ".venv",
    "venv",
    "__pycache__",
    ".gradle",
    ".m2",
    ".ssh",
    ".gnupg",
    ".password-store",
    ".aws",
    ".kube",
    ".mozilla",
    "google-chrome",
    "chromium",
    "BraveSoftware",
    "keyrings",
    "Trash",
    "containers",
    "flatpak",
];

fn is_skipped_dir(name: &str) -> bool {
    SKIP_DIR_NAMES.contains(&name)
}

fn is_sensitive_path(path: &Path, home: &Path) -> bool {
    let rel = path.strip_prefix(home).unwrap_or(path);
    for component in rel.components() {
        if let Component::Normal(name) = component {
            let name = name.to_string_lossy();
            if matches!(
                name.as_ref(),
                ".ssh"
                    | ".gnupg"
                    | ".password-store"
                    | ".aws"
                    | ".kube"
                    | ".mozilla"
                    | "google-chrome"
                    | "chromium"
                    | "BraveSoftware"
                    | "keyrings"
            ) {
                return true;
            }
        }
    }
    let file_name = path
        .file_name()
        .map(|s| s.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    if matches!(
        file_name.as_str(),
        ".netrc" | ".git-credentials" | "id_rsa" | "id_ed25519" | ".env"
    ) {
        return true;
    }
    [".pem", ".key", ".p12", ".pfx", ".kdbx"]
        .iter()
        .any(|ext| file_name.ends_with(ext))
}

static FILE_INDEX: OnceLock<Vec<PathBuf>> = OnceLock::new();

fn file_index() -> &'static Vec<PathBuf> {
    FILE_INDEX.get_or_init(|| {
        let home = home_dir();
        let mut out = Vec::new();
        collect_files(&home, &home, &mut out, 0);
        out
    })
}

fn collect_files(dir: &Path, home: &Path, out: &mut Vec<PathBuf>, depth: usize) {
    if depth > MAX_INDEX_DEPTH || out.len() >= MAX_INDEXED_FILES {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if out.len() >= MAX_INDEXED_FILES {
            return;
        }
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_symlink() {
            continue;
        }
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if file_type.is_dir() {
            if is_skipped_dir(&name) || is_sensitive_path(&path, home) {
                continue;
            }
            collect_files(&path, home, out, depth + 1);
        } else if file_type.is_file() && !is_sensitive_path(&path, home) {
            out.push(path);
        }
    }
}

fn search_files(query: &str, limit: usize) -> String {
    let tokens: Vec<String> = query
        .to_lowercase()
        .split_whitespace()
        .filter(|t| !t.is_empty())
        .map(str::to_string)
        .collect();
    if tokens.is_empty() {
        return "Error: query is empty. Provide words to match in file paths.".to_string();
    }
    let home = home_dir();
    let phrase = tokens.join(" ");
    let mut scored: Vec<(i32, usize, &PathBuf)> = Vec::new();

    for path in file_index().iter() {
        let rel = path.strip_prefix(&home).unwrap_or(path);
        let rel_lower = rel.to_string_lossy().to_lowercase();
        if !tokens.iter().all(|t| rel_lower.contains(t)) {
            continue;
        }
        let base_lower = path
            .file_name()
            .map(|s| s.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        let mut score = 10;
        if base_lower == phrase {
            score = 100;
        } else if base_lower.contains(&phrase) {
            score = 80;
        } else if tokens.iter().all(|t| base_lower.contains(t)) {
            score = 60;
        }
        if base_lower.starts_with(&tokens[0]) {
            score += 15;
        }
        score -= (rel.components().count() as i32).min(20);
        scored.push((score, rel_lower.len(), path));
    }

    if scored.is_empty() {
        if let Some(fuzzy) = fzf_filter_paths(query, limit) {
            return format!(
                "No exact path matches; fzf fuzzy matches for \"{query}\":\n{}",
                fuzzy.join("\n")
            );
        }
        return format!("No files or folders found matching \"{query}\".");
    }
    scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)).then(a.2.cmp(b.2)));
    let limit = limit.clamp(1, SEARCH_MAX_LIMIT);
    let total = scored.len();
    let mut out = String::new();
    for (_, _, path) in scored.iter().take(limit) {
        out.push_str(&path.to_string_lossy());
        out.push('\n');
    }
    if total > limit {
        out.push_str(&format!("... and {} more matches\n", total - limit));
    }
    out.trim_end().to_string()
}

/// Fallback fuzzy search over the indexed file paths using the real `fzf`
/// binary (`fzf --filter=QUERY --scheme=path`), so typos / abbreviations like
/// "thmbnl" still find "thumbnail".
fn fzf_filter_paths(query: &str, limit: usize) -> Option<Vec<String>> {
    let index = file_index();
    if index.is_empty() {
        return None;
    }
    let mut input = String::new();
    for path in index.iter() {
        input.push_str(&path.to_string_lossy());
        input.push('\n');
    }
    let mut child = Command::new("fzf")
        .arg(format!("--filter={query}"))
        .arg("--scheme=path")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(input.as_bytes());
    }
    let output = child.wait_with_output().ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let cap = limit.clamp(1, SEARCH_MAX_LIMIT);
    let matches: Vec<String> = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .take(cap)
        .map(str::to_string)
        .collect();
    if matches.is_empty() {
        None
    } else {
        Some(matches)
    }
}

fn resolve_home_path(input: &str) -> Result<PathBuf, String> {
    let home = home_dir();
    let raw = input.trim();
    if raw.is_empty() {
        return Err("Error: path is empty.".to_string());
    }
    let expanded = if raw == "~" {
        home.clone()
    } else if let Some(rest) = raw.strip_prefix("~/") {
        home.join(rest)
    } else {
        PathBuf::from(raw)
    };
    let joined = if expanded.is_absolute() {
        expanded
    } else {
        home.join(expanded)
    };
    let canonical = fs::canonicalize(&joined).map_err(|_| format!("Error: file not found: {raw}"))?;
    let home_canonical = fs::canonicalize(&home).unwrap_or(home);
    if !canonical.starts_with(&home_canonical) {
        return Err("Error: access is limited to the home folder.".to_string());
    }
    if is_sensitive_path(&canonical, &home_canonical) {
        return Err("Error: that path looks sensitive and cannot be read.".to_string());
    }
    Ok(canonical)
}

fn read_file(path: &str, max_lines: usize) -> String {
    let max_lines = if max_lines == 0 {
        READ_FILE_DEFAULT_LINES
    } else {
        max_lines.min(READ_FILE_HARD_MAX_LINES)
    };
    let canonical = match resolve_home_path(path) {
        Ok(p) => p,
        Err(e) => return e,
    };
    let meta = match fs::metadata(&canonical) {
        Ok(m) => m,
        Err(e) => return format!("Error: {e}"),
    };
    if meta.is_dir() {
        return format!(
            "Error: {} is a directory, not a file. Use search_files to find files inside it.",
            canonical.display()
        );
    }
    if !meta.is_file() {
        return "Error: not a regular file.".to_string();
    }
    let file = match fs::File::open(&canonical) {
        Ok(f) => f,
        Err(e) => return format!("Error: {e}"),
    };
    let mut buf = Vec::new();
    let mut limited = file.take((READ_FILE_MAX_BYTES + 1) as u64);
    if let Err(e) = limited.read_to_end(&mut buf) {
        return format!("Error reading file: {e}");
    }
    let truncated_bytes = buf.len() > READ_FILE_MAX_BYTES;
    if truncated_bytes {
        buf.truncate(READ_FILE_MAX_BYTES);
    }
    if buf.iter().take(1024).any(|&b| b == 0) {
        return format!(
            "Error: {} looks like a binary file and was not shown.",
            canonical.display()
        );
    }
    let text = String::from_utf8_lossy(&buf);
    let all_lines: Vec<&str> = text.lines().collect();
    let total_lines = all_lines.len();
    let shown_lines = total_lines.min(max_lines);

    let size_note = if truncated_bytes || total_lines > max_lines {
        format!("showing {shown_lines} of ~{total_lines}+ lines")
    } else {
        format!("{total_lines} lines")
    };
    let mut out = format!(
        "{} ({} bytes, {}):\n",
        canonical.display(),
        meta.len(),
        size_note
    );
    for (index, line) in all_lines.iter().take(max_lines).enumerate() {
        let line = if line.chars().count() > 500 {
            let clipped: String = line.chars().take(500).collect();
            format!("{clipped}…")
        } else {
            (*line).to_string()
        };
        out.push_str(&format!("{:>4}: {}\n", index + 1, line));
    }
    if truncated_bytes {
        out.push_str("...[truncated: file is larger than 24 KiB]\n");
    }
    if total_lines > max_lines {
        out.push_str(&format!(
            "...[truncated: showing first {max_lines} lines; call read_file again with a larger max_lines if needed]\n"
        ));
    }
    out.trim_end().to_string()
}

// ---------------------------------------------------------------------------
// Whitelisted read-only commands (no shell, no pipes, no writes)
// ---------------------------------------------------------------------------

const READONLY_COMMANDS: &[&str] = &[
    "cd", "pwd", "ls", "cat", "head", "tail", "wc", "stat", "file", "find", "grep", "rg", "du",
    "df", "free", "uname", "whoami", "id", "date", "which", "realpath", "readlink", "basename",
    "dirname", "sort", "cut", "tr", "tree", "lsblk", "uptime", "ps", "hostname", "groups",
    "nproc", "lscpu", "lspci", "lsusb", "ip",
];
const READONLY_TIMEOUT_SECS: &str = "10";
const READONLY_MAX_OUTPUT_CHARS: usize = 8000;

static TOOL_CWD: OnceLock<Mutex<PathBuf>> = OnceLock::new();

fn tool_cwd() -> &'static Mutex<PathBuf> {
    TOOL_CWD.get_or_init(|| Mutex::new(home_dir()))
}

fn current_tool_cwd() -> PathBuf {
    tool_cwd()
        .lock()
        .map(|guard| guard.clone())
        .unwrap_or_else(|_| home_dir())
}

fn has_shell_operators(command: &str) -> bool {
    command.chars().any(|c| {
        matches!(
            c,
            ';' | '|' | '&' | '>' | '<' | '`' | '$' | '\n' | '\r' | '\0' | '(' | ')' | '{' | '}'
                | '\\'
        )
    })
}

/// Paths that must never be inspected through the command runner either.
fn is_sensitive_arg(arg: &str) -> bool {
    let lower = arg.to_lowercase();
    const PATTERNS: &[&str] = &[
        ".ssh",
        ".gnupg",
        ".password-store",
        ".aws",
        ".kube",
        ".mozilla",
        "google-chrome",
        "chromium",
        "bravesoftware",
        "keyrings",
        ".netrc",
        ".git-credentials",
        "id_rsa",
        "id_ed25519",
        ".env",
        ".pem",
        ".p12",
        ".pfx",
        ".kdbx",
        "environ",
        "ssl/private",
    ];
    if PATTERNS.iter().any(|pattern| lower.contains(pattern)) {
        return true;
    }
    lower.ends_with(".key") || lower.contains(".key/")
}

/// `ip` can also change network state, so only allow its read-only query
/// forms: `ip [flags] {addr|link|route|neigh|rule|tunnel|maddr|mroute}
/// [show|list|ls|get] ...`. Mutating verbs (`set`, `add`, `del`, ...) and
/// exec-capable objects (`netns`, `vrf`, `tuntap`) are rejected.
fn validate_ip_readonly(args: &[String]) -> Result<(), String> {
    const VALUE_FLAGS: &[&str] = &[
        "-f", "-family", "--family", "-n", "-netns", "--netns", "-l", "-loops",
        "--loops", "-rc", "-rcvbuf", "--rcvbuf",
    ];
    const OBJECTS: &[&str] = &[
        "a", "addr", "address", "l", "link", "r", "route", "ro", "n", "neigh",
        "neighbour", "neighbor", "rule", "ru", "tunnel", "tun", "maddr",
        "maddress", "mroute", "mr",
    ];
    const VERBS: &[&str] = &["show", "list", "ls", "s", "get", "g"];

    let mut i = 0usize;
    while i < args.len() {
        let arg = args[i].as_str();
        if !arg.starts_with('-') {
            break;
        }
        if matches!(arg, "-b" | "-batch" | "--batch" | "-force" | "--force") {
            return Err(format!(
                "option '{arg}' is not allowed with ip; only read-only forms are permitted."
            ));
        }
        if VALUE_FLAGS.contains(&arg) {
            i += 1;
        }
        i += 1;
    }
    let Some(object) = args.get(i).map(String::as_str) else {
        return Err("provide a read-only ip query such as \"ip -brief addr\" or \"ip route\".".to_string());
    };
    if !OBJECTS.contains(&object) {
        return Err(format!(
            "'ip {object}' is not allowed; only read-only ip queries are permitted (addr, link, route, neigh, rule, tunnel)."
        ));
    }
    let mut j = i + 1;
    while j < args.len() && args[j].starts_with('-') {
        j += 1;
    }
    if let Some(verb) = args.get(j) {
        if !VERBS.contains(&verb.as_str()) {
            return Err(format!(
                "'ip {object} {verb}' is not allowed; only read-only ip queries are permitted (show/list/get)."
            ));
        }
    }
    Ok(())
}

/// Flags that would let a "read-only" command write files or execute other
/// programs.
fn is_forbidden_argument(program: &str, arg: &str) -> bool {
    match program {
        "find" => {
            matches!(
                arg,
                "-delete" | "-exec" | "-execdir" | "-ok" | "-okdir" | "-fls"
            ) || arg.starts_with("-fprint")
        }
        "sort" => {
            arg == "-o"
                || arg.starts_with("-o")
                || arg.starts_with("--output")
                || arg == "--compress-program"
                || arg.starts_with("--compress-program=")
        }
        "tree" => arg == "-o" || (arg.starts_with("-o") && arg.len() > 2),
        "file" => matches!(arg, "-C" | "--compile"),
        "date" => arg == "-s" || arg.starts_with("--set"),
        "rg" => {
            arg == "--pre"
                || arg.starts_with("--pre=")
                || arg == "--pre-glob"
                || arg.starts_with("--pre-glob=")
        }
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// Standard user folders (XDG user dirs) so the model uses exact, existing
// paths with the right capitalization (e.g. ~/Downloads, not ~/downloads).
// ---------------------------------------------------------------------------

const USER_DIR_KEYS: &[(&str, &str)] = &[
    ("XDG_DESKTOP_DIR", "Desktop"),
    ("XDG_DOCUMENTS_DIR", "Documents"),
    ("XDG_DOWNLOAD_DIR", "Downloads"),
    ("XDG_MUSIC_DIR", "Music"),
    ("XDG_PICTURES_DIR", "Pictures"),
    ("XDG_VIDEOS_DIR", "Videos"),
    ("XDG_PUBLICSHARE_DIR", "Public"),
    ("XDG_TEMPLATES_DIR", "Templates"),
];

fn shorten_home(path: &Path, home: &Path) -> String {
    let path_str = path.to_string_lossy().to_string();
    let home_str = home.to_string_lossy().to_string();
    if path_str == home_str {
        return "~".to_string();
    }
    if let Some(rest) = path_str.strip_prefix(&format!("{home_str}/")) {
        format!("~/{rest}")
    } else {
        path_str
    }
}

/// Parse `user-dirs.dirs` lines into (label, absolute path) pairs, keeping
/// only directories that actually exist.
fn parse_user_dirs_config(text: &str, home: &Path) -> Vec<(String, String)> {
    let home_str = home.to_string_lossy().to_string();
    let mut found: Vec<(String, String)> = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let Some((_, label)) = USER_DIR_KEYS.iter().find(|(k, _)| *k == key.trim()) else {
            continue;
        };
        let mut value = value.trim().trim_matches('"').to_string();
        if let Some(rest) = value.strip_prefix("$HOME") {
            value = format!("{home_str}{rest}");
        } else if !value.starts_with('/') {
            value = home.join(&value).to_string_lossy().to_string();
        }
        if !Path::new(&value).is_dir() {
            continue;
        }
        if !found.iter().any(|(_, existing)| existing == &value) {
            found.push((label.to_string(), value));
        }
    }
    found
}

/// Existing standard user folders as (label, absolute path), ordered like the
/// usual desktop layout. Uses `~/.config/user-dirs.dirs` plus a case-insensitive
/// scan of HOME so the real on-disk capitalization is always reported.
fn user_directories() -> Vec<(String, String)> {
    let home = home_dir();
    let config_home = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| home.join(".config"));
    let text = fs::read_to_string(config_home.join("user-dirs.dirs")).unwrap_or_default();
    let mut dirs = parse_user_dirs_config(&text, &home);
    if let Ok(entries) = fs::read_dir(&home) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let Some((_, label)) = USER_DIR_KEYS
                .iter()
                .find(|(_, label)| label.eq_ignore_ascii_case(name))
            else {
                continue;
            };
            let path_str = path.to_string_lossy().to_string();
            if !dirs.iter().any(|(_, existing)| existing == &path_str) {
                dirs.push((label.to_string(), path_str));
            }
        }
    }
    dirs.sort_by_key(|(label, _)| {
        USER_DIR_KEYS
            .iter()
            .position(|(_, l)| l == label)
            .unwrap_or(usize::MAX)
    });
    dirs
}

/// Extra system-prompt section listing the exact standard folder paths.
fn user_dirs_prompt_section() -> String {
    let home = home_dir();
    let dirs = user_directories();
    let mut text = String::from(
        "\nKnown user folders on this computer (these folders exist with exactly these names; paths are case-sensitive):\n",
    );
    for (label, path) in &dirs {
        text.push_str(&format!(
            "- {label}: {}\n",
            shorten_home(Path::new(path), &home)
        ));
    }
    text.push_str("- Home: ~\n");
    text.push_str(
        "When the user mentions Downloads, Documents, Desktop, Pictures, Music, Videos, etc., use the exact path listed above — never invent lowercase variants like ~/downloads. If a standard folder is not listed, check with run_readonly (`ls ~`).\n",
    );
    text
}

/// Complete system prompt: base rules + exact user folders + the active
/// profile's verbosity/thinking directive + (when allow-all mode is on) the
/// explicit "you can run any CLI command" section.
fn system_prompt_for(profile: &Profile, auto_approve: bool) -> String {
    let mut text = format!(
        "{SYSTEM_PROMPT}{}{}",
        user_dirs_prompt_section(),
        profile.directive
    );
    if auto_approve {
        text.push_str(ALLOW_ALL_PROMPT_SECTION);
    }
    let disabled = crate::config::load().disabled_tools;
    if !disabled.is_empty() {
        text.push_str(&format!(
            "\nDISABLED TOOLS (disabled by the user in /settings — do not call these): {}.\n",
            disabled.join(", ")
        ));
    }
    text
}

fn expand_tilde(arg: &str, home: &Path) -> String {
    if arg == "~" {
        home.to_string_lossy().to_string()
    } else if let Some(rest) = arg.strip_prefix("~/") {
        home.join(rest).to_string_lossy().to_string()
    } else {
        arg.to_string()
    }
}

fn path_exists_relative_to(arg: &str, cwd: &Path) -> bool {
    let path = Path::new(arg);
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    };
    absolute.exists()
}

/// The small model often forgets to quote paths containing spaces. Re-join
/// adjacent non-flag arguments when the joined result is an existing path
/// (e.g. `/home/user/My` + `Documents/notes.txt` -> one argument).
fn merge_unquoted_paths(args: Vec<String>, cwd: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let token = &args[i];
        if token.starts_with('-') || path_exists_relative_to(token, cwd) {
            out.push(token.clone());
            i += 1;
            continue;
        }
        let max_end = (i + 5).min(args.len());
        let mut merged = false;
        for end in (i + 2..=max_end).rev() {
            let candidate = args[i..end].join(" ");
            if path_exists_relative_to(&candidate, cwd) {
                out.push(candidate);
                i = end;
                merged = true;
                break;
            }
        }
        if !merged {
            out.push(token.clone());
            i += 1;
        }
    }
    out
}

/// Run one read-only command line. Supports a small `cmd && cmd && cmd`
/// chain (each part must itself be a whitelisted single command); pipes,
/// redirects, semicolons, substitutions and all other shell syntax remain
/// rejected because no shell is ever involved.
fn run_readonly(command_line: &str) -> String {
    let command_line = command_line.trim();
    if command_line.is_empty() {
        return "Error: command is empty.".to_string();
    }
    let chain: Vec<&str> = command_line
        .split("&&")
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect();
    if chain.len() > 1 {
        if chain.len() > 3 {
            return "Error: at most 3 commands joined by && are allowed.".to_string();
        }
        let mut outputs = Vec::new();
        for part in chain {
            let result = run_readonly_single(part);
            if result.starts_with("Error:") {
                if outputs.is_empty() {
                    return result;
                }
                outputs.push(result);
                return outputs.join("\n");
            }
            outputs.push(result);
        }
        return outputs.join("\n");
    }
    run_readonly_single(command_line)
}

fn run_readonly_single(command_line: &str) -> String {
    if command_line.is_empty() {
        return "Error: command is empty.".to_string();
    }
    if has_shell_operators(command_line) {
        return "Error: shell operators (pipes, redirects, ;, single &, $, backticks, subshells, line breaks) are not allowed. Run one simple command per call. You may chain at most three commands with &&, e.g. \"cd DIR && ls\".".to_string();
    }
    let argv = match shell_words::split(command_line) {
        Ok(argv) if !argv.is_empty() => argv,
        _ => return "Error: could not parse command line (check quotes).".to_string(),
    };
    let program = argv[0].as_str();
    if !READONLY_COMMANDS.contains(&program) {
        return format!(
            "Error: '{program}' is not allowed. This tool only runs whitelisted read-only commands: {}. If this command changes anything (mv, cp, rm, mkdir, touch, ...), use run_terminal instead.",
            READONLY_COMMANDS.join(", ")
        );
    }

    let home = home_dir();
    let mut args: Vec<String> = argv[1..]
        .iter()
        .map(|arg| expand_tilde(arg, &home))
        .collect();
    if program == "ip" {
        if let Err(message) = validate_ip_readonly(&args) {
            return format!("Error: {message}");
        }
    }
    let cwd = current_tool_cwd();
    if matches!(
        program,
        "cd" | "ls" | "cat" | "head" | "tail" | "wc" | "stat" | "file" | "du" | "tree" | "grep" | "rg"
    ) {
        args = merge_unquoted_paths(args, &cwd);
    }

    if program == "cd" {
        if args.len() > 1 {
            return "Error: cd takes at most one directory argument.".to_string();
        }
        let target = if args.is_empty() {
            home.clone()
        } else {
            PathBuf::from(&args[0])
        };
        let joined = if target.is_absolute() {
            target
        } else {
            cwd.join(target)
        };
        let canonical = match fs::canonicalize(&joined) {
            Ok(path) => path,
            Err(_) => {
                return format!(
                    "Error: directory not found: {}",
                    if args.is_empty() { "~".to_string() } else { args[0].clone() }
                )
            }
        };
        if !canonical.is_dir() {
            return format!("Error: not a directory: {}", canonical.display());
        }
        if is_sensitive_arg(&canonical.to_string_lossy()) {
            return "Error: that directory looks sensitive and cannot be accessed.".to_string();
        }
        if let Ok(mut cwd) = tool_cwd().lock() {
            *cwd = canonical.clone();
        }
        return format!("cwd: {}", canonical.display());
    }

    for arg in &args {
        if is_sensitive_arg(arg) {
            return format!("Error: access to sensitive paths is blocked (argument: {arg}).");
        }
        if is_forbidden_argument(program, arg) {
            return format!(
                "Error: option '{arg}' is blocked because it can write files or run other programs."
            );
        }
    }
    // Do not let recursive content/name searches start at the whole home
    // directory or root, where they could crawl into secret stores.
    if matches!(program, "grep" | "rg" | "find") {
        let home_canonical = fs::canonicalize(&home).unwrap_or(home.clone());
        for arg in &args {
            let path = Path::new(arg);
            let absolute = if path.is_absolute() {
                path.to_path_buf()
            } else {
                cwd.join(path)
            };
            let normalized = fs::canonicalize(&absolute).unwrap_or(absolute);
            if normalized == home_canonical || normalized == Path::new("/") {
                return format!(
                    "Error: refusing to run {program} on the whole home/root directory. Use search_files, or target a specific subfolder."
                );
            }
        }
    }

    let output = Command::new("timeout")
        .arg("-k")
        .arg("1")
        .arg(format!("{READONLY_TIMEOUT_SECS}s"))
        .arg(program)
        .args(&args)
        .current_dir(&cwd)
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .output();

    match output {
        Ok(output) => {
            let code = output.status.code();
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            let mut combined = String::new();
            if !stdout.trim().is_empty() {
                combined.push_str(stdout.trim_end());
            }
            if !stderr.trim().is_empty() {
                if !combined.is_empty() {
                    combined.push('\n');
                }
                combined.push_str(stderr.trim_end());
            }
            if code == Some(124) {
                combined.push_str(&format!(
                    "\n[timed out after {READONLY_TIMEOUT_SECS} s]"
                ));
            }
            if combined.trim().is_empty() {
                combined = match code {
                    Some(0) => "(no output)".to_string(),
                    Some(c) => format!("(no output; exit code {c})"),
                    None => "(terminated)".to_string(),
                };
            }
            if combined.chars().count() > READONLY_MAX_OUTPUT_CHARS {
                combined = truncate_page(&combined, READONLY_MAX_OUTPUT_CHARS);
            }
            if let Some(c) = code {
                if c != 0 && c != 124 {
                    combined = if combined.trim().is_empty() {
                        format!("Error: command exited with code {c}.")
                    } else {
                        format!("Error: command exited with code {c}.\n{combined}")
                    };
                }
            }
            combined
        }
        Err(e) => format!("Error running {program}: {e}"),
    }
}

// ---------------------------------------------------------------------------
// Desktop apps, weather, terminal and cron tools
// ---------------------------------------------------------------------------

fn open_app_by_name(query: &str) -> String {
    let query = query.trim();
    if query.is_empty() {
        return "Error: app name is empty.".to_string();
    }
    let tokens: Vec<String> = query
        .to_lowercase()
        .split_whitespace()
        .map(str::to_string)
        .collect();
    let phrase = tokens.join(" ");
    let mut best: Option<(i32, gio::AppInfo, String)> = None;
    for app in gio::AppInfo::all() {
        if !app.should_show() {
            continue;
        }
        let name = app.name().to_string();
        let lname = name.to_lowercase();
        let desc = app
            .description()
            .map(|d| d.to_lowercase())
            .unwrap_or_default();
        let hay = format!("{lname} {desc}");
        if !tokens.iter().all(|token| hay.contains(token)) {
            continue;
        }
        let mut score = 10;
        if lname == phrase {
            score = 100;
        } else if lname.starts_with(&phrase) {
            score = 70;
        }
        if lname.split_whitespace().any(|word| word == tokens[0]) {
            score += 20;
        }
        if best.as_ref().map(|(s, _, _)| score > *s).unwrap_or(true) {
            best = Some((score, app, name));
        }
    }
    match best {
        Some((_, app, name)) => {
            let files: &[gio::File] = &[];
            match app.launch(files, None::<&gio::AppLaunchContext>) {
                Ok(()) => format!("Opened {name}."),
                Err(e) => format!("Error: failed to open {name}: {e}"),
            }
        }
        None => format!("Error: no installed application matches \"{query}\"."),
    }
}

fn percent_encode_query(input: &str) -> String {
    let mut out = String::new();
    for byte in input.as_bytes() {
        match *byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' => out.push(*byte as char),
            b' ' => out.push('+'),
            b',' | b'-' | b'\'' | b'.' => out.push(*byte as char),
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

fn wmo_description(code: i64) -> &'static str {
    match code {
        0 => "Clear sky",
        1 => "Mainly clear",
        2 => "Partly cloudy",
        3 => "Overcast",
        45 | 48 => "Fog",
        51 | 53 | 55 => "Drizzle",
        56 | 57 => "Freezing drizzle",
        61 | 63 | 65 => "Rain",
        66 | 67 => "Freezing rain",
        71 | 73 | 75 | 77 => "Snow",
        80 | 81 | 82 => "Rain showers",
        85 | 86 => "Snow showers",
        95 => "Thunderstorm",
        96 | 99 => "Thunderstorm with hail",
        _ => "Unknown conditions",
    }
}

fn http_get_text(agent: &ureq::Agent, url: &str) -> Result<String, String> {
    let response = agent
        .get(url)
        .set("User-Agent", "curl")
        .call()
        .map_err(|e| format!("{e}"))?;
    response.into_string().map_err(|e| format!("{e}"))
}

fn fetch_json(agent: &ureq::Agent, url: &str) -> Result<Value, String> {
    let text = http_get_text(agent, url)?;
    serde_json::from_str(&text).map_err(|e| format!("bad JSON response: {e}"))
}

fn get_weather(location: &str, days: u32) -> String {
    let days = if days == 0 { 3 } else { days.min(7) } as usize;
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(20))
        .build();
    let clean: String = location
        .chars()
        .filter(|c| !c.is_control())
        .take(80)
        .collect();
    let clean = clean.trim();

    // Resolve the place name to coordinates with open-meteo geocoding.
    let (place_query, auto_detected) = if clean.is_empty() {
        match http_get_text(&agent, "https://wttr.in/?format=%l") {
            Ok(text) => {
                let name = text
                    .split(',')
                    .next()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());
                match name {
                    Some(name) => (name, true),
                    None => return "Error: could not detect location. Please specify a city.".to_string(),
                }
            }
            Err(e) => return format!("Error: could not detect location ({e}). Please specify a city."),
        }
    } else {
        (clean.to_string(), false)
    };
    let geo_url = format!(
        "https://geocoding-api.open-meteo.com/v1/search?name={}&count=1&language=en&format=json",
        percent_encode_query(&place_query)
    );
    let geo = match fetch_json(&agent, &geo_url) {
        Ok(value) => value,
        Err(e) => {
            return format!("Error: could not look up location \"{place_query}\" ({e}).");
        }
    };
    let first = match geo.pointer("/results/0") {
        Some(first) => first,
        None => return format!("Error: could not find a place named \"{place_query}\"."),
    };
    let lat = first.get("latitude").and_then(Value::as_f64).unwrap_or(0.0);
    let lon = first.get("longitude").and_then(Value::as_f64).unwrap_or(0.0);
    let name = first
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or(&place_query);
    let country = first.get("country").and_then(Value::as_str).unwrap_or("");
    let admin1 = first.get("admin1").and_then(Value::as_str).unwrap_or("");
    let mut place = name.to_string();
    if !admin1.is_empty() && admin1 != name {
        place.push_str(&format!(", {admin1}"));
    }
    if !country.is_empty() {
        place.push_str(&format!(", {country}"));
    }
    if auto_detected {
        place.push_str(" (auto-detected)");
    }

    let forecast_url = format!(
        "https://api.open-meteo.com/v1/forecast?latitude={lat}&longitude={lon}\
&current=temperature_2m,apparent_temperature,relative_humidity_2m,weather_code,wind_speed_10m\
&daily=weather_code,temperature_2m_max,temperature_2m_min,precipitation_probability_max,precipitation_sum\
&timezone=auto&forecast_days={days}"
    );
    let forecast = match fetch_json(&agent, &forecast_url) {
        Ok(value) => value,
        Err(e) => return format!("Error: could not fetch forecast for {place} ({e})."),
    };

    let current = forecast.get("current");
    let cur_code = current
        .and_then(|c| c.get("weather_code"))
        .and_then(Value::as_i64)
        .unwrap_or(-1);
    let cur_temp = current
        .and_then(|c| c.get("temperature_2m"))
        .and_then(Value::as_f64);
    let cur_feels = current
        .and_then(|c| c.get("apparent_temperature"))
        .and_then(Value::as_f64);
    let cur_hum = current
        .and_then(|c| c.get("relative_humidity_2m"))
        .and_then(Value::as_f64);
    let cur_wind = current
        .and_then(|c| c.get("wind_speed_10m"))
        .and_then(Value::as_f64);

    let mut out = format!("Weather for {place}:\nCurrently: {}", wmo_description(cur_code));
    if let Some(temp) = cur_temp {
        out.push_str(&format!(", {temp:.1}°C"));
    }
    if let Some(feels) = cur_feels {
        out.push_str(&format!(" (feels like {feels:.1}°C)"));
    }
    if let Some(hum) = cur_hum {
        out.push_str(&format!(", humidity {hum:.0}%"));
    }
    if let Some(wind) = cur_wind {
        out.push_str(&format!(", wind {wind:.1} km/h"));
    }
    out.push_str(&format!(
        "\nForecast ({days} day{}):",
        if days == 1 { "" } else { "s" }
    ));

    let daily = forecast.get("daily");
    if let Some(dates) = daily
        .and_then(|d| d.get("time"))
        .and_then(Value::as_array)
    {
        let arr_f64 = |key: &str| daily.and_then(|d| d.get(key)).and_then(Value::as_array);
        let codes = arr_f64("weather_code");
        let maxes = arr_f64("temperature_2m_max");
        let mins = arr_f64("temperature_2m_min");
        let probs = arr_f64("precipitation_probability_max");
        let sums = arr_f64("precipitation_sum");
        for (index, date) in dates.iter().enumerate() {
            let date_text = date.as_str().unwrap_or("?");
            let code = codes
                .and_then(|a| a.get(index))
                .and_then(Value::as_i64)
                .unwrap_or(-1);
            let tmax = maxes.and_then(|a| a.get(index)).and_then(Value::as_f64);
            let tmin = mins.and_then(|a| a.get(index)).and_then(Value::as_f64);
            let prob = probs.and_then(|a| a.get(index)).and_then(Value::as_f64);
            let sum = sums.and_then(|a| a.get(index)).and_then(Value::as_f64);
            let mut line = format!("- {date_text}: {}", wmo_description(code));
            match (tmin, tmax) {
                (Some(lo), Some(hi)) => line.push_str(&format!(", {lo:.1}..{hi:.1}°C")),
                (None, Some(hi)) => line.push_str(&format!(", up to {hi:.1}°C")),
                _ => {}
            }
            if let Some(prob) = prob {
                line.push_str(&format!(", precipitation {prob:.0}%"));
            }
            if let Some(sum) = sum {
                if sum > 0.0 {
                    line.push_str(&format!(" ({sum:.1} mm)"));
                }
            }
            out.push_str(&format!("\n{line}"));
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Extra utility tools
// ---------------------------------------------------------------------------

fn read_trimmed(path: &str) -> Option<String> {
    fs::read_to_string(path)
        .ok()
        .map(|text| text.trim().to_string())
}

fn vpn_interface_kind(name: &str) -> Option<&'static str> {
    let lower = name.to_lowercase();
    if lower.starts_with("wg") {
        Some("WireGuard")
    } else if lower.starts_with("tailscale") || lower.starts_with("utun") {
        Some("Tailscale")
    } else if lower.starts_with("tun") || lower.starts_with("tap") {
        Some("OpenVPN/VPN")
    } else if lower.starts_with("ppp") {
        Some("PPP/VPN")
    } else if lower.contains("vpn")
        || lower.starts_with("nordlynx")
        || lower.starts_with("proton")
        || lower.starts_with("mullvad")
    {
        Some("VPN")
    } else {
        None
    }
}

fn interface_is_up(name: &str) -> bool {
    let Ok(flags) = fs::read_to_string(format!("/sys/class/net/{name}/flags")) else {
        return false;
    };
    u32::from_str_radix(flags.trim().trim_start_matches("0x"), 16)
        .map(|value| value & 0x1 != 0)
        .unwrap_or(false)
}

/// Network interfaces, addresses, active VPN connection(s) and default route.
/// Read-only: uses `ip -brief addr`, `ip route show default` and (when
/// available) `nmcli connection show --active` to learn connection types.
fn network_info_lines() -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    let mut interfaces: Vec<(String, Vec<String>)> = Vec::new();
    if let Ok(output) = Command::new("timeout")
        .args(["-k", "1", "3s", "ip", "-brief", "addr"])
        .output()
    {
        if output.status.success() {
            for line in String::from_utf8_lossy(&output.stdout).lines() {
                let mut parts = line.split_whitespace();
                let (Some(name), Some(_state)) = (parts.next(), parts.next()) else {
                    continue;
                };
                if name == "lo" {
                    continue;
                }
                let addrs: Vec<String> = parts.map(str::to_string).collect();
                interfaces.push((name.to_string(), addrs));
            }
        }
    }
    if interfaces.is_empty() {
        return lines;
    }

    // NetworkManager connection types (e.g. "wireguard", "vpn") per device.
    let mut nm_kinds: Vec<(String, &'static str)> = Vec::new();
    if let Ok(output) = Command::new("timeout")
        .args([
            "-k", "1", "2s", "nmcli", "-t", "-f", "TYPE,NAME,DEVICE",
            "connection", "show", "--active",
        ])
        .output()
    {
        if output.status.success() {
            for line in String::from_utf8_lossy(&output.stdout).lines() {
                let parts: Vec<&str> = line.splitn(3, ':').collect();
                if parts.len() != 3 {
                    continue;
                }
                let kind = match parts[0].to_lowercase().as_str() {
                    "wireguard" => Some("WireGuard"),
                    "vpn" | "tun" => Some("VPN"),
                    _ => None,
                };
                if let Some(kind) = kind {
                    nm_kinds.push((parts[2].to_string(), kind));
                }
            }
        }
    }

    let mut vpns: Vec<String> = Vec::new();
    for (name, addrs) in &interfaces {
        let up = interface_is_up(name);
        let addr_text = if addrs.is_empty() {
            String::new()
        } else {
            format!(" — {}", addrs.join(", "))
        };
        lines.push(format!(
            "Interface: {name} ({}){addr_text}",
            if up { "up" } else { "down" }
        ));
        let kind = nm_kinds
            .iter()
            .find(|(device, _)| device == name)
            .map(|(_, kind)| *kind)
            .or_else(|| vpn_interface_kind(name));
        if let Some(kind) = kind {
            let addr_text = if addrs.is_empty() {
                String::new()
            } else {
                format!(", {}", addrs.join(", "))
            };
            vpns.push(format!(
                "{name} ({kind}, {}){addr_text}",
                if up { "active" } else { "inactive" }
            ));
        }
    }
    if vpns.is_empty() {
        lines.push("VPN: none detected".to_string());
    } else {
        lines.push(format!("VPN: {}", vpns.join("; ")));
    }

    if let Ok(output) = Command::new("timeout")
        .args(["-k", "1", "2s", "ip", "route", "show", "default"])
        .output()
    {
        if output.status.success() {
            let routes: Vec<String> = String::from_utf8_lossy(&output.stdout)
                .lines()
                .map(|line| line.trim().to_string())
                .filter(|line| !line.is_empty())
                .collect();
            if !routes.is_empty() {
                lines.push(format!("Default route: {}", routes.join(" | ")));
            }
        }
    }
    lines
}

fn get_system_info() -> String {
    let mut lines: Vec<String> = Vec::new();
    if let Ok(os_release) = fs::read_to_string("/etc/os-release") {
        if let Some(pretty) = os_release.lines().find_map(|l| l.strip_prefix("PRETTY_NAME=")) {
            lines.push(format!(
                "OS: {}",
                pretty.trim_matches('"').trim_matches('\'')
            ));
        }
    }
    if let Some(kernel) = read_trimmed("/proc/sys/kernel/osrelease") {
        lines.push(format!("Kernel: {kernel}"));
    }
    if let Ok(hostname) = fs::read_to_string("/etc/hostname") {
        let hostname = hostname.trim();
        if !hostname.is_empty() {
            lines.push(format!("Hostname: {hostname}"));
        }
    }
    let home = home_dir();
    let user_dirs = user_directories();
    if !user_dirs.is_empty() {
        let list: Vec<String> = user_dirs
            .iter()
            .map(|(label, path)| {
                format!("{label} = {}", shorten_home(Path::new(path), &home))
            })
            .collect();
        lines.push(format!(
            "User folders (exact paths, case-sensitive): {}",
            list.join(", ")
        ));
    }
    if let Ok(uptime) = fs::read_to_string("/proc/uptime") {
        if let Some(secs) = uptime.split_whitespace().next().and_then(|s| s.parse::<f64>().ok()) {
            let secs = secs as u64;
            let days = secs / 86400;
            let hours = (secs % 86400) / 3600;
            let minutes = (secs % 3600) / 60;
            lines.push(format!("Uptime: {days}d {hours}h {minutes}m"));
        }
    }
    if let Ok(cpuinfo) = fs::read_to_string("/proc/cpuinfo") {
        if let Some(model) = cpuinfo.lines().find_map(|line| {
            line.strip_prefix("model name")
                .and_then(|rest| rest.split_once(':').map(|(_, v)| v.trim().to_string()))
        }) {
            let cores = std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(0);
            lines.push(format!("CPU: {model} ({cores} threads)"));
        }
    }
    if let Ok(meminfo) = fs::read_to_string("/proc/meminfo") {
        let value_gib = |key: &str| -> Option<f64> {
            meminfo.lines().find_map(|line| {
                let (name, rest) = line.split_once(':')?;
                if name == key {
                    rest.split_whitespace()
                        .next()?
                        .parse::<f64>()
                        .ok()
                        .map(|kb| kb / 1024.0 / 1024.0)
                } else {
                    None
                }
            })
        };
        if let (Some(total), Some(avail)) = (value_gib("MemTotal"), value_gib("MemAvailable")) {
            lines.push(format!(
                "Memory: {avail:.1} GiB available of {total:.1} GiB"
            ));
        }
    }
    if let Ok(loadavg) = fs::read_to_string("/proc/loadavg") {
        let parts: Vec<&str> = loadavg.split_whitespace().take(3).collect();
        if parts.len() == 3 {
            lines.push(format!("Load average: {}", parts.join(" ")));
        }
    }
    if let Ok(entries) = fs::read_dir("/sys/class/power_supply") {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with("BAT") {
                let capacity = fs::read_to_string(entry.path().join("capacity"))
                    .ok()
                    .map(|s| s.trim().to_string());
                let status = fs::read_to_string(entry.path().join("status"))
                    .ok()
                    .map(|s| s.trim().to_string());
                if let Some(capacity) = capacity {
                    let status_text = status
                        .map(|s| format!(" ({s})"))
                        .unwrap_or_default();
                    lines.push(format!("Battery: {capacity}%{status_text}"));
                }
                break;
            }
        }
    }
    if let Ok(output) = Command::new("df").args(["-h", "/"]).output() {
        if output.status.success() {
            let text = String::from_utf8_lossy(&output.stdout);
            if let Some(line) = text.lines().nth(1) {
                let cols: Vec<&str> = line.split_whitespace().collect();
                if cols.len() >= 5 {
                    lines.push(format!(
                        "Disk (/): {} used of {}, {} free ({} used)",
                        cols[2], cols[1], cols[3], cols[4]
                    ));
                }
            }
        }
    }
    lines.extend(network_info_lines());
    if let Ok(socket) = UdpSocket::bind("0.0.0.0:0") {
        if socket.connect("8.8.8.8:80").is_ok() {
            if let Ok(addr) = socket.local_addr() {
                lines.push(format!("Internet source IP: {}", addr.ip()));
            }
        }
    }
    for var in ["XDG_CURRENT_DESKTOP", "XDG_SESSION_TYPE"] {
        if let Ok(val) = std::env::var(var) {
            if !val.is_empty() {
                lines.push(format!("{var}: {val}"));
            }
        }
    }
    if lines.is_empty() {
        "Error: could not collect system information.".to_string()
    } else {
        lines.join("\n")
    }
}

fn get_current_time() -> String {
    match Command::new("date")
        .args(["+%Y-%m-%d %H:%M:%S %Z (%A)"])
        .output()
    {
        Ok(output) if output.status.success() => format!(
            "Current local time: {}",
            String::from_utf8_lossy(&output.stdout).trim()
        ),
        _ => "Error: could not read the current time.".to_string(),
    }
}

fn strip_html(html: &str) -> String {
    let lower = html.to_ascii_lowercase();
    let mut out = String::new();
    let mut i = 0usize;
    while i < html.len() {
        if html.as_bytes()[i] == b'<' {
            if let Some(rel_end) = html[i..].find('>') {
                let tag = &html[i + 1..i + rel_end];
                let trimmed = tag.trim_start();
                let closing = trimmed.starts_with('/');
                let tag_name = trimmed
                    .trim_start_matches('/')
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .trim_end_matches('/')
                    .to_ascii_lowercase();
                if !closing && matches!(tag_name.as_str(), "script" | "style" | "noscript") {
                    let close = format!("</{tag_name}");
                    if let Some(end_rel) = lower[i..].find(&close) {
                        let after = &html[i + end_rel..];
                        if let Some(gt) = after.find('>') {
                            i = i + end_rel + gt + 1;
                            continue;
                        }
                    }
                    i = html.len();
                    continue;
                }
                out.push(' ');
                i += rel_end + 1;
                continue;
            }
            out.push('<');
            i += 1;
            continue;
        }
        let next = html[i..].find('<').map(|p| i + p).unwrap_or(html.len());
        out.push_str(&html[i..next]);
        i = next;
    }
    let decoded = out
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'");
    let mut collapsed = String::with_capacity(decoded.len());
    let mut last_space = false;
    for ch in decoded.chars() {
        if ch.is_whitespace() {
            if !last_space {
                collapsed.push(' ');
                last_space = true;
            }
        } else {
            collapsed.push(ch);
            last_space = false;
        }
    }
    collapsed.trim().to_string()
}

fn extract_html_title(html: &str) -> String {
    let lower = html.to_ascii_lowercase();
    if let Some(start) = lower.find("<title") {
        if let Some(gt) = html[start..].find('>') {
            let content_start = start + gt + 1;
            if let Some(end_rel) = lower[content_start..].find("</title>") {
                return strip_html(&html[content_start..content_start + end_rel]);
            }
        }
    }
    String::new()
}

fn fetch_url(url: &str) -> String {
    let url = url.trim();
    if !(url.starts_with("http://") || url.starts_with("https://"))
        || url.len() > 2048
        || url.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return "Error: provide a full http:// or https:// URL without spaces.".to_string();
    }
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(20))
        .build();
    let response = match agent
        .get(url)
        .set("User-Agent", "Mozilla/5.0 (X11; Linux x86_64) lfm3-gtk/0.1")
        .call()
    {
        Ok(response) => response,
        Err(e) => return format!("Error: could not fetch URL ({e})."),
    };
    let content_type = response
        .header("content-type")
        .unwrap_or("")
        .to_ascii_lowercase();
    let mut body = String::new();
    if let Err(e) = response.into_reader().take(200_000).read_to_string(&mut body) {
        return format!("Error: could not read response ({e}).");
    }
    let is_html = content_type.contains("html") || body.to_ascii_lowercase().contains("<html");
    let (title, text) = if is_html {
        (extract_html_title(&body), strip_html(&body))
    } else {
        (String::new(), body.trim().to_string())
    };
    if text.is_empty() {
        return format!("Fetched {url} but found no readable text.");
    }
    let text = truncate_page(&text, 3500);
    if title.is_empty() {
        format!("URL: {url}\n\n{text}")
    } else {
        format!("URL: {url}\nTitle: {title}\n\n{text}")
    }
}

// ---------------------------------------------------------------------------
// Exa web search + local HTML report
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct WebResult {
    title: String,
    url: String,
    published: String,
    snippet: String,
}

fn load_exa_api_key() -> Option<String> {
    crate::config::exa_api_key()
}

/// UTC date `days` ago as ISO-8601 (used for Exa's startPublishedDate).
fn utc_date_days_ago(days: u32) -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days_since_epoch = (secs / 86_400) as i64 - days as i64;
    // civil_from_days (Howard Hinnant)
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}T00:00:00.000Z")
}

fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 16);
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

fn collapse_whitespace(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn slugify(query: &str) -> String {
    let mut out = String::new();
    let mut last_dash = true;
    for ch in query.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            last_dash = false;
        } else if !last_dash {
            out.push('-');
            last_dash = true;
        }
        if out.len() >= 40 {
            break;
        }
    }
    let out = out.trim_matches('-').to_string();
    if out.is_empty() {
        "search".to_string()
    } else {
        out
    }
}

fn search_file_stamp() -> String {
    if let Ok(out) = Command::new("date").args(["+%Y%m%d-%H%M%S"]).output() {
        if out.status.success() {
            let stamp = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !stamp.is_empty() {
                return stamp;
            }
        }
    }
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs().to_string())
        .unwrap_or_else(|_| "search".to_string())
}

fn display_time_now() -> String {
    Command::new("date")
        .args(["+%Y-%m-%d %H:%M"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default()
}

fn render_search_html(
    query: &str,
    results: &[WebResult],
    search_type: &str,
    recent_days: Option<u32>,
    generated: &str,
) -> String {
    let mut html = String::new();
    html.push_str("<!DOCTYPE html>\n<html lang=\"en\"><head><meta charset=\"utf-8\">\n<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n<title>");
    html.push_str(&escape_html(&format!("{query} — Web results")));
    html.push_str("</title>\n<style>\n");
    html.push_str(
        ":root{color-scheme:light dark}*{box-sizing:border-box}\
body{margin:0;font-family:system-ui,-apple-system,'Cantarell','Segoe UI',sans-serif;line-height:1.5;background:#f3f5f8;color:#1b2430}\
main{max-width:880px;margin:0 auto;padding:34px 20px 56px}\
header .eyebrow{font-size:12px;letter-spacing:.08em;text-transform:uppercase;color:#5a6b7e;font-weight:700}\
header h1{font-size:25px;line-height:1.3;margin:6px 0 8px}\
header .meta{color:#5f6d7c;font-size:13px}\
.results{margin-top:22px;display:flex;flex-direction:column;gap:13px}\
.result{background:#fff;border:1px solid #dce2e9;border-radius:12px;padding:15px 18px;box-shadow:0 2px 8px rgba(20,30,45,.05)}\
.result h2{font-size:17px;line-height:1.35;margin:0 0 4px}\
.result h2 a{color:#1757c2;text-decoration:none}\
.result h2 a:hover{text-decoration:underline}\
.url{color:#1e7a44;font-size:12.5px;word-break:break-all;margin-bottom:5px}\
.date{color:#6c7887;font-size:12px;margin-bottom:7px}\
.snippet{font-size:14.5px;color:#2d3846;margin:0}\
.empty{background:#fff;border:1px dashed #c9d2dd;border-radius:12px;padding:22px;margin-top:22px;color:#55657a}\
footer{margin-top:28px;color:#7a8795;font-size:12px}\
@media(prefers-color-scheme:dark){body{background:#151a21;color:#e7edf4}.result,.empty{background:#1d252f;border-color:#2e3a49}.result h2 a{color:#8fb8ff}.url{color:#7fd3a2}.snippet{color:#d3dde8}.meta,.date,footer,.eyebrow{color:#8e9bab}}\n",
    );
    html.push_str("</style></head><body><main><header>\n<div class=\"eyebrow\">LFM3 Ask · Exa web search</div>\n<h1>");
    html.push_str(&escape_html(query));
    html.push_str("</h1>\n<div class=\"meta\">");
    let mode = match (search_type, recent_days) {
        ("auto", Some(days)) => format!("fresh search · published in the last {days} day(s)"),
        ("auto", None) => "fresh search".to_string(),
        _ => "lite search".to_string(),
    };
    let plural = if results.len() == 1 { "" } else { "s" };
    html.push_str(&escape_html(&format!(
        "{mode} · {} result{plural} · saved {generated}",
        results.len()
    )));
    html.push_str("</div></header>\n");
    if results.is_empty() {
        html.push_str("<div class=\"empty\">No results found. Try a more specific query or a longer date range.</div>\n");
    } else {
        html.push_str("<section class=\"results\">\n");
        for (i, r) in results.iter().enumerate() {
            html.push_str("<article class=\"result\">\n<h2>");
            html.push_str(&format!(
                "<a href=\"{}\" title=\"Open result\">{}</a>",
                escape_html(&r.url),
                escape_html(&r.title)
            ));
            html.push_str("</h2>\n<div class=\"url\">");
            html.push_str(&escape_html(&r.url));
            html.push_str("</div>\n");
            if !r.published.is_empty() {
                html.push_str("<div class=\"date\">");
                html.push_str(&escape_html(&r.published));
                html.push_str("</div>\n");
            }
            if !r.snippet.is_empty() {
                html.push_str("<p class=\"snippet\">");
                html.push_str(&escape_html(&r.snippet));
                html.push_str("</p>\n");
            }
            html.push_str(&format!("<div class=\"date\">Result {}</div>\n</article>\n", i + 1));
        }
        html.push_str("</section>\n");
    }
    html.push_str("<footer>Saved locally by LFM3 Ask. Results via Exa; snippets may be excerpts from third-party pages.</footer>\n</main></body></html>");
    html
}

/// If the model forgets `recent_days` on an obviously news/recent query,
/// infer a window so Exa uses its fresher 'auto' mode with a date cutoff.
fn infer_recent_days(query: &str) -> Option<u32> {
    let q = query.to_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| q.contains(w));
    if has(&["today", "right now", "just now", "breaking", "this morning"]) {
        Some(2)
    } else if has(&["this week", "past week", "last week", "past few days"]) {
        Some(7)
    } else if has(&["latest", "recent", "news", "current", "this month", "newest", "upcoming"]) {
        Some(30)
    } else {
        None
    }
}

fn web_search(query: &str, max_results: usize, recent_days: Option<u32>) -> String {
    let query = query.trim();
    if query.is_empty() || query.len() > 500 {
        return "Error: provide a search query between 1 and 500 characters.".to_string();
    }
    let Some(api_key) = load_exa_api_key() else {
        return "Error: Exa web search is not configured (EXA_API_KEY missing). Add your Exa API key in /settings (or set the EXA_API_KEY environment variable), then try again.".to_string();
    };
    let n = max_results.clamp(1, WEB_SEARCH_MAX_RESULTS);
    let days = recent_days
        .filter(|d| *d > 0)
        .map(|d| d.min(365))
        .or_else(|| infer_recent_days(query));
    // Use fresher 'auto' search when recency is requested, otherwise cheaper lite.
    let search_type = if days.is_some() { "auto" } else { "lite" };
    let mut body = json!({
        "query": query,
        "numResults": n,
        "type": search_type,
        "contents": {
            "highlights": true,
            "text": { "maxCharacters": 1200 }
        }
    });
    if let Some(days) = days {
        body["startPublishedDate"] = json!(utc_date_days_ago(days));
    }
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(25))
        .build();
    let response = match agent
        .post(EXA_SEARCH_URL)
        .set("Content-Type", "application/json")
        .set("x-api-key", &api_key)
        .send_json(body)
    {
        Ok(response) => response,
        Err(ureq::Error::Status(code, resp)) => {
            let text = resp.into_string().unwrap_or_default();
            let snippet = truncate_chars(text.trim(), 200);
            return match code {
                401 | 403 => format!(
                    "Error: Exa rejected the API key (HTTP {code}). Update it in /settings."
                ),
                429 => "Error: Exa rate limit or monthly credit reached (HTTP 429). Try again later.".to_string(),
                _ => format!("Error: Exa web search failed (HTTP {code}): {snippet}"),
            };
        }
        Err(e) => return format!("Error: Exa web search failed ({e})."),
    };
    let value: Value = match response.into_json() {
        Ok(v) => v,
        Err(e) => return format!("Error: bad response from Exa ({e})."),
    };
    let mut results: Vec<WebResult> = Vec::new();
    if let Some(arr) = value.get("results").and_then(Value::as_array) {
        for item in arr {
            if results.len() >= n {
                break;
            }
            let url = item.get("url").and_then(Value::as_str).unwrap_or("").trim().to_string();
            if !(url.starts_with("http://") || url.starts_with("https://")) {
                continue;
            }
            let title = item.get("title").and_then(Value::as_str).unwrap_or("").trim().to_string();
            let published = item.get("publishedDate").and_then(Value::as_str).unwrap_or("").trim().to_string();
            let mut snippet = item.get("text").and_then(Value::as_str).unwrap_or("").trim().to_string();
            if snippet.is_empty() {
                if let Some(highlights) = item.get("highlights").and_then(Value::as_array) {
                    snippet = highlights
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .collect::<Vec<_>>()
                        .join(" … ");
                }
            }
            if snippet.is_empty() {
                snippet = item.get("summary").and_then(Value::as_str).unwrap_or("").trim().to_string();
            }
            let title = if title.is_empty() { url.clone() } else { title };
            results.push(WebResult {
                title,
                url,
                published,
                snippet: truncate_chars(&collapse_whitespace(&snippet), 700),
            });
        }
    }

    let dir = crate::config::data_dir().join("searches");
    if let Err(e) = fs::create_dir_all(&dir) {
        return format!("Error: could not create search report folder: {e}");
    }
    let stamp = search_file_stamp();
    let slug = slugify(query);
    let html_path = dir.join(format!("{stamp}-{slug}.html"));
    let json_path = dir.join(format!("{stamp}-{slug}.json"));
    let generated = display_time_now();
    let html = render_search_html(query, &results, search_type, days, &generated);
    if let Err(e) = fs::write(&html_path, html.as_bytes()) {
        return format!("Error: could not save HTML search report: {e}");
    }
    let _ = fs::copy(&html_path, dir.join("latest.html"));
    let report_json = json!({
        "query": query,
        "searched_at": generated,
        "provider": "exa",
        "type": search_type,
        "recent_days": days,
        "results": results.iter().map(|r| json!({
            "title": r.title, "url": r.url, "published": r.published, "snippet": r.snippet
        })).collect::<Vec<_>>()
    });
    let _ = fs::write(&json_path, serde_json::to_string_pretty(&report_json).unwrap_or_default());

    let mut out = format!(
        "Web search results for \"{query}\" via Exa ({} result{}):\n",
        results.len(),
        if results.len() == 1 { "" } else { "s" }
    );
    if results.is_empty() {
        out.push_str("No results found.\n");
    }
    for (i, r) in results.iter().enumerate() {
        out.push_str(&format!("{}. {}\nURL: {}\n", i + 1, r.title, r.url));
        if !r.published.is_empty() {
            out.push_str(&format!("Published: {}\n", r.published));
        }
        if !r.snippet.is_empty() {
            out.push_str(&format!("Snippet: {}\n", r.snippet));
        }
        out.push('\n');
    }
    out.push_str(&format!("{REPORT_MARKER_PREFIX}{}]\n", html_path.display()));
    out.push_str("A formatted HTML results page was saved locally and is shown to the user. Answer from these results, cite the source URLs, and say briefly if the results were insufficient.\n");
    out
}

fn open_path(target: &str) -> String {
    let target = target.trim();
    if target.is_empty() {
        return "Error: target is empty.".to_string();
    }
    let open_target: String;
    if target.starts_with("http://") || target.starts_with("https://") {
        if target.len() > 2048 || target.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return "Error: invalid URL.".to_string();
        }
        open_target = target.to_string();
    } else {
        let home = home_dir();
        let expanded = if target == "~" {
            home.clone()
        } else if let Some(rest) = target.strip_prefix("~/") {
            home.join(rest)
        } else {
            PathBuf::from(target)
        };
        let joined = if expanded.is_absolute() {
            expanded
        } else {
            home.join(expanded)
        };
        let canonical = match fs::canonicalize(&joined) {
            Ok(path) => path,
            Err(_) => return format!("Error: path not found: {target}"),
        };
        let home_canonical = fs::canonicalize(&home).unwrap_or(home);
        if !canonical.starts_with(&home_canonical) {
            return "Error: only files/folders under the home folder can be opened.".to_string();
        }
        if is_sensitive_path(&canonical, &home_canonical) {
            return "Error: that path looks sensitive and cannot be opened.".to_string();
        }
        open_target = canonical.to_string_lossy().to_string();
    }
    match Command::new("xdg-open")
        .arg(&open_target)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(_) => format!("Opened {open_target}"),
        Err(e) => format!("Error: could not open {open_target}: {e}"),
    }
}

fn send_notification(title: &str, message: &str) -> String {
    let title = title.trim();
    let message = message.trim();
    if title.is_empty() && message.is_empty() {
        return "Error: notification title and message are empty.".to_string();
    }
    let title = truncate_chars(title, 100);
    let message = truncate_chars(message, 500);
    match Command::new("timeout")
        .arg("5s")
        .arg("notify-send")
        .arg("--app-name=LFM3")
        .arg(&title)
        .arg(&message)
        .output()
    {
        Ok(output) if output.status.success() => "Notification sent.".to_string(),
        Ok(output) => format!(
            "Error: notify-send failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ),
        Err(e) => format!("Error: could not run notify-send: {e}"),
    }
}

fn calculate(expression: &str) -> String {
    let expression = expression.trim();
    if expression.is_empty() {
        return "Error: expression is empty.".to_string();
    }
    if expression.len() > 200
        || !expression.chars().all(|c| {
            c.is_ascii_digit() || matches!(c, '+' | '-' | '*' | '/' | '(' | ')' | '.' | '%' | '^' | ' ')
        })
    {
        return "Error: only digits and + - * / ( ) . % ^ are allowed.".to_string();
    }
    let mut child = match Command::new("bc")
        .arg("-l")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(e) => return format!("Error: bc is not available: {e}"),
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = writeln!(stdin, "{expression}");
    }
    match child.wait_with_output() {
        Ok(output) => {
            if !output.status.success() {
                return format!(
                    "Error: bc failed: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                );
            }
            let raw = String::from_utf8_lossy(&output.stdout);
            let cleaned = raw.replace("\\\n", "");
            let cleaned = cleaned.trim();
            if cleaned.is_empty() {
                "Error: could not evaluate expression.".to_string()
            } else {
                format!("{expression} = {cleaned}")
            }
        }
        Err(e) => format!("Error: bc failed: {e}"),
    }
}

fn save_note(text: &str) -> String {
    let text = text.trim();
    if text.is_empty() {
        return "Error: note text is empty.".to_string();
    }
    let dir = crate::config::data_dir();
    if let Err(e) = fs::create_dir_all(&dir) {
        return format!("Error: could not create notes folder: {e}");
    }
    let path = dir.join("notes.md");
    let timestamp = match Command::new("date").args(["+%Y-%m-%d %H:%M"]).output() {
        Ok(output) if output.status.success() => {
            String::from_utf8_lossy(&output.stdout).trim().to_string()
        }
        _ => String::new(),
    };
    let clean: String = text
        .chars()
        .take(2000)
        .collect::<String>()
        .replace('\n', " ");
    let entry = format!("- [{timestamp}] {clean}\n");
    match fs::OpenOptions::new().create(true).append(true).open(&path) {
        Ok(mut file) => match file.write_all(entry.as_bytes()) {
            Ok(()) => format!("Saved note to {}", path.display()),
            Err(e) => format!("Error: could not write note: {e}"),
        },
        Err(e) => format!("Error: could not open notes file: {e}"),
    }
}

fn run_terminal_command(command: &str) -> String {
    let command = command.trim();
    if command.is_empty() {
        return "Error: command is empty.".to_string();
    }
    let output = Command::new("timeout")
        .arg("-k")
        .arg("1")
        .arg("30s")
        .arg("bash")
        .arg("-lc")
        .arg(command)
        .current_dir(home_dir())
        .env("LC_ALL", "C.UTF-8")
        .stdin(Stdio::null())
        .output();
    match output {
        Ok(output) => {
            let code = output.status.code();
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            let mut combined = String::new();
            if !stdout.trim().is_empty() {
                combined.push_str(stdout.trim_end());
            }
            if !stderr.trim().is_empty() {
                if !combined.is_empty() {
                    combined.push('\n');
                }
                combined.push_str(stderr.trim_end());
            }
            if code == Some(124) {
                combined.push_str("\n[timed out after 30 s]");
            }
            if combined.trim().is_empty() {
                combined = match code {
                    Some(0) => "(no output)".to_string(),
                    Some(c) => format!("(no output; exit code {c})"),
                    None => "(terminated by signal)".to_string(),
                };
            }
            if combined.chars().count() > READONLY_MAX_OUTPUT_CHARS {
                combined = truncate_page(&combined, READONLY_MAX_OUTPUT_CHARS);
            }
            if let Some(c) = code {
                if c != 0 && c != 124 {
                    combined.push_str(&format!("\n[exit code {c}]"));
                }
            }
            combined
        }
        Err(e) => format!("Error: failed to start command: {e}"),
    }
}

fn read_crontab() -> Result<String, String> {
    match Command::new("crontab").arg("-l").output() {
        Ok(output) => {
            if output.status.success() {
                Ok(String::from_utf8_lossy(&output.stdout).to_string())
            } else {
                let err = String::from_utf8_lossy(&output.stderr).to_lowercase();
                if err.contains("no crontab") {
                    Ok(String::new())
                } else {
                    Err(format!(
                        "Error: could not read crontab: {}",
                        err.trim()
                    ))
                }
            }
        }
        Err(e) => Err(format!("Error: crontab is not available: {e}")),
    }
}

fn write_crontab(content: &str) -> Result<(), String> {
    let mut child = Command::new("crontab")
        .arg("-")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Error: crontab is not available: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(content.as_bytes())
            .map_err(|e| format!("Error: could not write crontab: {e}"))?;
    }
    let output = child
        .wait_with_output()
        .map_err(|e| format!("Error: crontab failed: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "Error: crontab failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(())
}

pub fn validate_cron_schedule(schedule: &str) -> Result<String, String> {
    let normalized = schedule.split_whitespace().collect::<Vec<_>>().join(" ");
    let fields: Vec<&str> = normalized.split(' ').collect();
    if fields.len() != 5 {
        return Err(
            "Error: cron schedule must have exactly 5 fields (minute hour day month weekday), e.g. '0 9 * * *'."
                .to_string(),
        );
    }
    if !normalized
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, ' ' | '*' | '/' | ',' | '-'))
    {
        return Err("Error: cron schedule contains invalid characters.".to_string());
    }
    Ok(normalized)
}

fn manage_cron(args: &Value) -> String {
    let action = args
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_lowercase();
    match action.as_str() {
        "list" => match read_crontab() {
            Ok(content) if content.trim().is_empty() => {
                "No crontab is configured for this user.".to_string()
            }
            Ok(content) => content.trim_end().to_string(),
            Err(e) => e,
        },
        "add" => {
            let schedule_raw = args
                .get("schedule")
                .and_then(Value::as_str)
                .unwrap_or("");
            let schedule = match validate_cron_schedule(schedule_raw) {
                Ok(schedule) => schedule,
                Err(e) => return e,
            };
            let command = args
                .get("command")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if command.is_empty() {
                return "Error: cron command is empty.".to_string();
            }
            if command.contains('\n') || command.contains('\r') {
                return "Error: cron command must be a single line.".to_string();
            }
            if command.contains('%') {
                return "Error: '%' is special in cron commands; avoid it in the command."
                    .to_string();
            }
            let mut line = format!("{schedule} {command}");
            if let Some(name) = args.get("name").and_then(Value::as_str) {
                let name: String = name
                    .chars()
                    .filter(|c| !c.is_control() && *c != '#')
                    .collect();
                let name = name.trim();
                if !name.is_empty() {
                    line.push_str(&format!(" # {name}"));
                }
            }
            let mut content = match read_crontab() {
                Ok(content) => content,
                Err(e) => return e,
            };
            if content.lines().any(|existing| existing.trim() == line.trim()) {
                return "That cronjob already exists.".to_string();
            }
            if !content.is_empty() && !content.ends_with('\n') {
                content.push('\n');
            }
            content.push_str(&line);
            content.push('\n');
            if let Err(e) = write_crontab(&content) {
                return e;
            }
            format!("Added cronjob: {line}")
        }
        "remove" => {
            let pattern = args
                .get("pattern")
                .or_else(|| args.get("line"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if pattern.is_empty() {
                return "Error: provide a pattern (substring of the crontab line) to remove."
                    .to_string();
            }
            let content = match read_crontab() {
                Ok(content) => content,
                Err(e) => return e,
            };
            if content.trim().is_empty() {
                return "Error: no crontab is configured for this user.".to_string();
            }
            let mut kept = Vec::new();
            let mut removed = Vec::new();
            for line in content.lines() {
                let trimmed = line.trim();
                if !trimmed.is_empty() && !trimmed.starts_with('#') && trimmed.contains(pattern) {
                    removed.push(trimmed.to_string());
                } else {
                    kept.push(line.to_string());
                }
            }
            if removed.is_empty() {
                return format!("Error: no crontab line matched \"{pattern}\".");
            }
            let mut new_content = kept.join("\n");
            if !new_content.is_empty() {
                new_content.push('\n');
            }
            if let Err(e) = write_crontab(&new_content) {
                return e;
            }
            format!("Removed cronjob(s):\n{}", removed.join("\n"))
        }
        _ => "Error: action must be 'list', 'add', or 'remove'.".to_string(),
    }
}

/// Short human-readable progress line shown inline in the input bar while a
/// tool is executing.
fn tool_progress_text(name: &str, args: &Value) -> String {
    match name {
        "search_files" => {
            let query = args.get("query").and_then(Value::as_str).unwrap_or("").trim();
            if query.is_empty() {
                "LFM is searching files".to_string()
            } else {
                format!("LFM is searching files for \"{}\"", truncate_chars(query, 40))
            }
        }
        "read_file" => {
            let path = args.get("path").and_then(Value::as_str).unwrap_or("");
            let short = Path::new(path)
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| path.to_string());
            format!("LFM is reading {}", truncate_chars(&short, 40))
        }
        "run_readonly" => {
            let command = args.get("command").and_then(Value::as_str).unwrap_or("").trim();
            format!("LFM is running `{}`", truncate_chars(command, 50))
        }
        "tldr_lookup" => {
            let command = args.get("command").and_then(Value::as_str).unwrap_or("").trim();
            let base = command_in_segment(command).unwrap_or_else(|| command.to_string());
            format!("LFM is checking tldr for `{}`", truncate_chars(&base, 30))
        }
        "open_app" => {
            let name = args.get("name").and_then(Value::as_str).unwrap_or("").trim();
            format!("LFM is opening {}", truncate_chars(name, 40))
        }
        "get_weather" => {
            let location = args.get("location").and_then(Value::as_str).unwrap_or("").trim();
            let days = args.get("days").and_then(Value::as_u64).unwrap_or(3);
            if location.is_empty() {
                "LFM is checking the weather".to_string()
            } else if days > 3 {
                format!(
                    "LFM is looking at the {days}-day weather forecast for {}",
                    truncate_chars(location, 30)
                )
            } else {
                format!("LFM is looking at the weather for {}", truncate_chars(location, 30))
            }
        }
        "get_system_info" => "LFM is checking system info".to_string(),
        "get_current_time" => "LFM is checking the time".to_string(),
        "fetch_url" => {
            let url = args.get("url").and_then(Value::as_str).unwrap_or("").trim();
            let host = url
                .split("://")
                .nth(1)
                .and_then(|rest| rest.split('/').next())
                .unwrap_or(url);
            format!("LFM is fetching {}", truncate_chars(host, 30))
        }
        "web_search" => {
            let query = args.get("query").and_then(Value::as_str).unwrap_or("").trim();
            if query.is_empty() {
                "LFM is searching the web".to_string()
            } else {
                format!("LFM is searching the web for \"{}\"", truncate_chars(query, 40))
            }
        }
        "open_path" => {
            let target = args.get("target").and_then(Value::as_str).unwrap_or("").trim();
            format!("LFM is opening {}", truncate_chars(target, 40))
        }
        "send_notification" => "LFM is sending a notification".to_string(),
        "calculate" => {
            let expr = args.get("expression").and_then(Value::as_str).unwrap_or("").trim();
            format!("LFM is calculating `{}`", truncate_chars(expr, 40))
        }
        "save_note" => "LFM is saving a note".to_string(),
        "run_terminal" => "LFM is running a terminal command".to_string(),
        "manage_cron" => {
            let action = args.get("action").and_then(Value::as_str).unwrap_or("").trim().to_lowercase();
            match action.as_str() {
                "add" | "remove" => "LFM is updating cronjobs".to_string(),
                _ => "LFM is checking cronjobs".to_string(),
            }
        }
        _ => "LFM is using a tool".to_string(),
    }
}

fn confirmation_request(name: &str, args: &Value) -> Option<ToolConfirm> {
    match name {
        "run_terminal" => {
            let command = args
                .get("command")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if command.is_empty() {
                return None; // run_tool will return an empty-command error
            }
            Some(ToolConfirm {
                title: "Run this terminal command?".to_string(),
                detail: format!(
                    "The AI wants to run this in bash as your user (30 s timeout, non-interactive):\n\n{command}"
                ),
            })
        }
        "manage_cron" => {
            let action = args
                .get("action")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_lowercase();
            match action.as_str() {
                "add" => {
                    let schedule = args
                        .get("schedule")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim();
                    let command = args
                        .get("command")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim();
                    if validate_cron_schedule(schedule).is_err() || command.is_empty() {
                        return None; // run_tool will reject it without needing approval
                    }
                    let name = args
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim();
                    let mut detail = format!(
                        "The AI wants to add an entry to your crontab:\n\nSchedule: {schedule}\nCommand:  {command}"
                    );
                    if !name.is_empty() {
                        detail.push_str(&format!("\nName:     {name}"));
                    }
                    Some(ToolConfirm {
                        title: "Add this cronjob?".to_string(),
                        detail,
                    })
                }
                "remove" => {
                    let pattern = args
                        .get("pattern")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim();
                    if pattern.is_empty() {
                        return None;
                    }
                    Some(ToolConfirm {
                        title: "Remove cronjob(s)?".to_string(),
                        detail: format!(
                            "The AI wants to remove crontab lines containing:\n\n{pattern}"
                        ),
                    })
                }
                _ => None,
            }
        }
        _ => None,
    }
}

pub fn run_tool(name: &str, args: &Value) -> String {
    if !crate::config::load().tool_enabled(name) {
        return format!(
            "Error: the tool '{name}' is disabled in settings (/settings). Do not call it."
        );
    }
    match name {
        "search_files" => {
            let query = args.get("query").and_then(Value::as_str).unwrap_or("");
            let limit = args
                .get("limit")
                .and_then(Value::as_u64)
                .map(|n| n as usize)
                .unwrap_or(SEARCH_DEFAULT_LIMIT);
            search_files(query, limit)
        }
        "read_file" => {
            let path = args.get("path").and_then(Value::as_str).unwrap_or("");
            let max_lines = args
                .get("max_lines")
                .and_then(Value::as_u64)
                .map(|n| n as usize)
                .unwrap_or(READ_FILE_DEFAULT_LINES);
            read_file(path, max_lines)
        }
        "run_readonly" => {
            let command = args.get("command").and_then(Value::as_str).unwrap_or("");
            run_readonly(command)
        }
        "tldr_lookup" => {
            let raw = args.get("command").and_then(Value::as_str).unwrap_or("");
            match command_in_segment(raw.trim()) {
                Some(name) => match tldr_lookup(&name) {
                    Some(page) => page,
                    None => format!(
                        "Error: no tldr page found for '{name}'. Say you are unsure or suggest checking `man {name}`."
                    ),
                },
                None => "Error: give a plain base command name like 'ls' or 'tar'.".to_string(),
            }
        }
        "open_app" => {
            let name = args.get("name").and_then(Value::as_str).unwrap_or("");
            open_app_by_name(name)
        }
        "get_weather" => {
            let location = args.get("location").and_then(Value::as_str).unwrap_or("");
            let days = args
                .get("days")
                .and_then(Value::as_u64)
                .map(|d| d as u32)
                .unwrap_or(3);
            get_weather(location, days)
        }
        "get_system_info" => get_system_info(),
        "get_current_time" => get_current_time(),
        "fetch_url" => {
            let url = args.get("url").and_then(Value::as_str).unwrap_or("");
            fetch_url(url)
        }
        "web_search" => {
            let query = args.get("query").and_then(Value::as_str).unwrap_or("");
            let max_results = args
                .get("max_results")
                .and_then(Value::as_u64)
                .map(|n| n as usize)
                .unwrap_or(WEB_SEARCH_DEFAULT_RESULTS);
            let recent_days = args
                .get("recent_days")
                .and_then(Value::as_u64)
                .map(|n| n.min(u32::MAX as u64) as u32);
            web_search(query, max_results, recent_days)
        }
        "open_path" => {
            let target = args.get("target").and_then(Value::as_str).unwrap_or("");
            open_path(target)
        }
        "send_notification" => {
            let title = args.get("title").and_then(Value::as_str).unwrap_or("");
            let message = args.get("message").and_then(Value::as_str).unwrap_or("");
            send_notification(title, message)
        }
        "calculate" => {
            let expression = args
                .get("expression")
                .and_then(Value::as_str)
                .unwrap_or("");
            calculate(expression)
        }
        "save_note" => {
            let text = args.get("text").and_then(Value::as_str).unwrap_or("");
            save_note(text)
        }
        "run_terminal" => {
            let command = args.get("command").and_then(Value::as_str).unwrap_or("");
            run_terminal_command(command)
        }
        "manage_cron" => manage_cron(args),
        other => format!("Error: unknown tool '{other}'."),
    }
}

fn summarize_tool_call(name: &str, args: &Value, error: bool) -> String {
    match name {
        "search_files" => {
            let query = args
                .get("query")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if query.is_empty() {
                "searched files (missing query)".to_string()
            } else {
                format!("searched files for \"{}\"", truncate_chars(query, 40))
            }
        }
        "read_file" => {
            let path = args.get("path").and_then(Value::as_str).unwrap_or("?");
            let short = Path::new(path)
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| path.to_string());
            if error {
                format!("could not read {}", truncate_chars(&short, 50))
            } else {
                format!("read {}", truncate_chars(&short, 50))
            }
        }
        "run_readonly" => {
            let command = args
                .get("command")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if command.is_empty() {
                "did not run empty command".to_string()
            } else if error {
                format!("did not run `{}`", truncate_chars(command, 60))
            } else {
                format!("ran `{}`", truncate_chars(command, 60))
            }
        }
        "tldr_lookup" => {
            let command = args
                .get("command")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let base = command_in_segment(command).unwrap_or_else(|| command.to_string());
            if error {
                format!("no tldr check for `{}`", truncate_chars(&base, 30))
            } else {
                format!("tldr checked `{}`", truncate_chars(&base, 30))
            }
        }
        "open_app" => {
            let name = args.get("name").and_then(Value::as_str).unwrap_or("").trim();
            if error {
                format!("could not open app \"{}\"", truncate_chars(name, 30))
            } else {
                format!("opened app \"{}\"", truncate_chars(name, 30))
            }
        }
        "get_weather" => {
            let location = args.get("location").and_then(Value::as_str).unwrap_or("").trim();
            let days = args.get("days").and_then(Value::as_u64).unwrap_or(3);
            if error {
                "weather lookup failed".to_string()
            } else {
                let place = if location.is_empty() {
                    "auto location".to_string()
                } else {
                    truncate_chars(location, 30)
                };
                let span = if days > 3 {
                    format!(", {days}-day forecast")
                } else {
                    String::new()
                };
                format!("checked weather for {place}{span}")
            }
        }
        "get_system_info" => {
            if error { "could not read system info".to_string() } else { "read system info".to_string() }
        }
        "get_current_time" => {
            if error { "could not read time".to_string() } else { "checked current time".to_string() }
        }
        "fetch_url" => {
            let url = args.get("url").and_then(Value::as_str).unwrap_or("").trim();
            let host = url
                .split("://")
                .nth(1)
                .and_then(|rest| rest.split('/').next())
                .unwrap_or(url);
            if error {
                format!("could not fetch {}", truncate_chars(host, 30))
            } else {
                format!("fetched {}", truncate_chars(host, 30))
            }
        }
        "web_search" => {
            let query = args.get("query").and_then(Value::as_str).unwrap_or("").trim();
            if error {
                format!("web search failed for \"{}\"", truncate_chars(query, 40))
            } else {
                format!("searched the web for \"{}\"", truncate_chars(query, 40))
            }
        }
        "open_path" => {
            let target = args.get("target").and_then(Value::as_str).unwrap_or("").trim();
            if error {
                format!("could not open {}", truncate_chars(target, 40))
            } else {
                format!("opened {}", truncate_chars(target, 40))
            }
        }
        "send_notification" => {
            let title = args.get("title").and_then(Value::as_str).unwrap_or("").trim();
            if error {
                "notification failed".to_string()
            } else {
                format!("sent notification \"{}\"", truncate_chars(title, 30))
            }
        }
        "calculate" => {
            let expression = args.get("expression").and_then(Value::as_str).unwrap_or("").trim();
            if error {
                "calculation failed".to_string()
            } else {
                format!("calculated `{}`", truncate_chars(expression, 40))
            }
        }
        "save_note" => {
            if error { "could not save note".to_string() } else { "saved note".to_string() }
        }
        "run_terminal" => {
            let command = args.get("command").and_then(Value::as_str).unwrap_or("").trim();
            if error {
                format!("did not run terminal `{}`", truncate_chars(command, 60))
            } else {
                format!("ran in terminal `{}`", truncate_chars(command, 60))
            }
        }
        "manage_cron" => {
            let action = args.get("action").and_then(Value::as_str).unwrap_or("").trim().to_lowercase();
            if error {
                format!("cron {action} failed")
            } else {
                match action.as_str() {
                    "list" => "listed cronjobs".to_string(),
                    "add" => "added cronjob".to_string(),
                    "remove" => "removed cronjob(s)".to_string(),
                    _ => "cron updated".to_string(),
                }
            }
        }
        other => other.to_string(),
    }
}

// ---------------------------------------------------------------------------
// tldr documentation check
// ---------------------------------------------------------------------------

fn is_env_assignment(token: &str) -> bool {
    match token.split_once('=') {
        Some((name, _)) if !name.is_empty() => {
            let mut chars = name.chars();
            match chars.next() {
                Some(c) if c.is_ascii_alphabetic() || c == '_' => {
                    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
                }
                _ => false,
            }
        }
        _ => false,
    }
}

/// Turn a raw token into a plain command name, or None if it is not a
/// plausible command word (path, flag, variable, punctuation, ...).
fn normalize_command(token: &str) -> Option<String> {
    let token = token.trim_matches(|c: char| {
        matches!(
            c,
            '"' | '\'' | '`' | '(' | ')' | '{' | '}' | '[' | ']' | ',' | ':' | ';'
        )
    });
    let token = token.trim_end_matches(|c: char| matches!(c, '.' | ',' | ':' | ';' | '?' | '!'));
    let first = token.chars().next()?;
    if !first.is_ascii_alphabetic() {
        return None;
    }
    if token.contains('/') || token.len() > 32 {
        return None;
    }
    if !token
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '+'))
    {
        return None;
    }
    Some(token.to_string())
}

const SHELL_KEYWORDS: &[&str] = &[
    "if", "then", "else", "elif", "fi", "for", "while", "until", "do", "done", "case", "esac",
    "function", "select", "export", "unset", "local", "readonly", "declare", "typeset", "source",
    "trap",
];

/// Extract the command word from one shell-ish segment (already split on
/// `&&`, `||`, `|`, `;`). Shell syntax is understood only well enough to find
/// candidates for documentation lookup; nothing here is ever executed.
fn command_in_segment(segment: &str) -> Option<String> {
    let mut tokens = segment.split_whitespace().peekable();
    while let Some(raw) = tokens.next() {
        let token = raw.trim_matches(|c: char| matches!(c, '"' | '\'' | '`' | '(' | ')' | '{' | '}'));
        if token.is_empty() || is_env_assignment(token) {
            continue;
        }
        if matches!(
            token,
            "sudo" | "doas" | "env" | "nohup" | "time" | "command" | "exec"
        ) {
            // Skip wrapper flags (and the argument of sudo -u / -g / ...).
            while let Some(&next) = tokens.peek() {
                if next.starts_with('-') {
                    let flag = tokens.next().unwrap_or("");
                    if matches!(token, "sudo" | "doas")
                        && matches!(
                            flag,
                            "-u" | "-g" | "-C" | "-h" | "-p" | "-U" | "-r" | "-t" | "-T"
                        )
                    {
                        tokens.next();
                    }
                } else if is_env_assignment(next) {
                    tokens.next();
                } else {
                    break;
                }
            }
            continue;
        }
        if SHELL_KEYWORDS.contains(&token) {
            return None;
        }
        return normalize_command(token);
    }
    None
}

fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max).collect();
        out.push('…');
        out
    }
}

fn truncate_page(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max).collect();
        out.push_str("\n...[truncated]");
        out
    }
}

/// Look up a command in the local tldr cache. `cmd` must already be a plain
/// command name (validated again here); tldr is invoked directly, never
/// through a shell, and the suggested command itself is never run.
pub fn tldr_lookup(cmd: &str) -> Option<String> {
    if normalize_command(cmd).as_deref() != Some(cmd) {
        return None;
    }
    let output = Command::new("tldr")
        .args(["--color", "never", "--platform", "linux", "--raw", cmd])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if text.is_empty() {
        return None;
    }
    Some(truncate_page(&text, MAX_TLDR_PAGE_CHARS))
}

/// Ask the model with an optional approval callback for run_terminal / cron
/// changes, a progress callback for live "LFM is ..." status updates, and an
/// `auto_approve` switch ("allow all" mode): when true, confirmation-gated
/// tools (run_terminal, cron add/remove) run immediately without invoking the
/// callback or showing any approval prompt. Without a callback (CLI mode) and
/// with `auto_approve` false, those tools are refused instead of running.
pub fn ask_with_options(
    history: &[Message],
    question: &str,
    confirm: Option<ConfirmFn>,
    progress: Option<ProgressFn>,
    auto_approve: bool,
) -> Result<AskResult, String> {
    ask_inner(history, question, confirm, progress, auto_approve)
}

fn ask_inner(
    history: &[Message],
    question: &str,
    confirm: Option<ConfirmFn>,
    progress: Option<ProgressFn>,
    auto_approve: bool,
) -> Result<AskResult, String> {
    let (explicit_kind, question) = split_profile_directive(question);
    let question = question.trim();
    if question.is_empty() {
        return Err("Please type a question.".to_string());
    }
    let kind = explicit_kind.unwrap_or_else(|| select_profile_kind(question));
    let profile = build_profile(kind);
    let app_config = crate::config::load();
    // Local by default; cloud only when enabled + online + keyed. The route
    // stays fixed for the whole question unless a cloud failure falls back.
    let mut route =
        crate::cloud::current_route(&app_config, &profile.url, &profile.model);

    let mut base_messages: Vec<Value> = Vec::new();
    let system_content = system_prompt_for(&profile, auto_approve);
    base_messages.push(json!({"role": "system", "content": system_content}));
    let start = history.len().saturating_sub(HISTORY_MESSAGES);
    for message in &history[start..] {
        base_messages.push(json!({"role": message.role, "content": message.content}));
    }
    base_messages.push(json!({"role": "user", "content": question}));

    let mut messages = base_messages.clone();
    let mut tool_notes: Vec<String> = Vec::new();
    let mut first_answer: Option<String> = None;
    let mut seen_calls: HashSet<String> = HashSet::new();
    let mut force_no_tools = false;
    let mut tool_error_count = 0usize;
    let mut close_overlay = false;
    let mut search_reports: Vec<String> = Vec::new();
    let mut total_pred_n = 0.0f64;
    let mut total_pred_ms = 0.0f64;
    let notify = |text: &str| {
        if let Some(callback) = &progress {
            callback(text.to_string());
        }
    };

    for round in 0..=MAX_TOOL_ROUNDS {
        let use_tools = !force_no_tools && round < MAX_TOOL_ROUNDS;
        if round == 0 {
            notify(if profile.thinking {
                "LFM is thinking deeply"
            } else {
                "LFM is thinking"
            });
        } else if use_tools {
            notify("LFM is reviewing the results");
        } else {
            notify("LFM is writing the answer");
        }
        let turn = match chat_completion(&messages, use_tools, &profile, &mut route) {
            Ok(turn) => turn,
            Err(err) if !use_tools => {
                // The model sometimes answers a no-tools turn with raw tool-call
                // markup instead of text. Nudge it once to answer in plain text.
                let mut retry_messages = messages.clone();
                retry_messages.push(json!({
                    "role": "user",
                    "content": "Reply to the user now in plain text using what you already know. Do not output tool call markup."
                }));
                match chat_completion(&retry_messages, false, &profile, &mut route) {
                    Ok(turn) => turn,
                    Err(_) => return Err(err),
                }
            }
            Err(err) => return Err(err),
        };
        total_pred_n += turn.predicted_n;
        total_pred_ms += turn.predicted_ms;
        if !turn.tool_calls.is_empty() && use_tools && turn.finish_reason == "length" {
            // The tool call was cut off by the output token limit. Never run a
            // truncated command/heredoc; tell the model to retry in smaller chunks.
            messages.push(assistant_tool_message(&route, &turn));
            notify("LFM is splitting the work into smaller chunks");
            for call in &turn.tool_calls {
                let id = call.get("id").and_then(Value::as_str).unwrap_or("");
                let name = call
                    .pointer("/function/name")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                messages.push(json!({
                    "role": "tool",
                    "tool_call_id": id,
                    "name": name,
                    "content": "Error: your response was cut off by the output length limit, so this tool call was NOT run. Retry with a shorter command or split the work into smaller chunks (e.g. several `cat >>` appends to the file)."
                }));
            }
            continue;
        }
        if turn.tool_calls.is_empty() || !use_tools {
            let text = if turn.content.trim().is_empty() {
                "Sorry, I couldn't finish answering that.".to_string()
            } else {
                turn.content
            };
            first_answer = Some(text);
            break;
        }
        messages.push(assistant_tool_message(&route, &turn));
        for call in &turn.tool_calls {
            let id = call.get("id").and_then(Value::as_str).unwrap_or("");
            let name = call
                .pointer("/function/name")
                .and_then(Value::as_str)
                .unwrap_or("");
            let args_raw = call
                .pointer("/function/arguments")
                .and_then(Value::as_str)
                .unwrap_or("{}");
            let args: Value = serde_json::from_str(args_raw).unwrap_or(Value::Null);
            let call_key = format!("{name}:{args_raw}");
            let empty_query = name == "search_files"
                && args
                    .get("query")
                    .and_then(Value::as_str)
                    .map(|q| q.trim().is_empty())
                    .unwrap_or(true);
            let empty_path = name == "read_file"
                && args
                    .get("path")
                    .and_then(Value::as_str)
                    .map(|p| p.trim().is_empty())
                    .unwrap_or(true);
            let empty_command = name == "run_readonly"
                && args
                    .get("command")
                    .and_then(Value::as_str)
                    .map(|c| c.trim().is_empty())
                    .unwrap_or(true);
            if seen_calls.contains(&call_key) {
                // The model is repeating itself: stop tool use and ask for a plain answer.
                force_no_tools = true;
            }
            seen_calls.insert(call_key);
            let mut result = if let Some(request) = confirmation_request(name, &args) {
                if auto_approve {
                    // "Allow all" mode: run confirmation-gated tools right away.
                    if let Some(callback) = &progress {
                        callback(tool_progress_text(name, &args));
                    }
                    run_tool(name, &args)
                } else {
                    let title = request.title.trim_end_matches('?').to_lowercase();
                    if let Some(callback) = &progress {
                        callback(format!("LFM is waiting for your approval to {title}"));
                    }
                    match &confirm {
                        Some(confirm_fn) if confirm_fn(request) => run_tool(name, &args),
                        Some(_) => {
                            "Error: the user denied this action. Do not retry it; ask what they would like instead."
                                .to_string()
                        }
                        None => {
                            "Error: this action requires explicit user confirmation in the overlay app; it was not run."
                                .to_string()
                        }
                    }
                }
            } else {
                if let Some(callback) = &progress {
                    callback(tool_progress_text(name, &args));
                }
                run_tool(name, &args)
            };
            let is_error = result.starts_with("Error:");
            if (name == "open_app" || name == "open_path") && !is_error {
                close_overlay = true;
            }
            if is_error {
                tool_error_count += 1;
                if tool_error_count >= 2 {
                    force_no_tools = true;
                }
            }
            let summary = summarize_tool_call(name, &args, is_error);
            if !tool_notes.contains(&summary) {
                tool_notes.push(summary);
            }
            if empty_query || empty_path || empty_command {
                force_no_tools = true;
                result.push_str("\nStop calling tools and answer the user's question directly from what you already know.");
            }
            for line in result.lines() {
                if let Some(path) = line
                    .trim()
                    .strip_prefix(REPORT_MARKER_PREFIX)
                    .and_then(|rest| rest.strip_suffix(']'))
                {
                    let path = path.trim();
                    if !path.is_empty() && !search_reports.iter().any(|p| p == path) {
                        search_reports.push(path.to_string());
                    }
                }
            }
            messages.push(json!({
                "role": "tool",
                "tool_call_id": id,
                "name": name,
                "content": result
            }));
        }
    }

    let first = first_answer.unwrap_or_default();
    if first.trim().is_empty() {
        return Err("The model returned an empty answer.".to_string());
    }
    let tools_note = if tool_notes.is_empty() {
        None
    } else {
        Some(format!("tools: {}", tool_notes.join(", ")))
    };

    let tokens_per_second = if total_pred_ms > 0.0 && total_pred_n > 0.0 {
        Some(total_pred_n / (total_pred_ms / 1000.0))
    } else {
        None
    };
    Ok(AskResult {
        answer: first,
        tldr_note: None,
        tools_note,
        close_overlay,
        search_reports,
        tokens_per_second,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_rejects_flags_paths_and_odd_tokens() {
        assert_eq!(normalize_command("apt-get"), Some("apt-get".to_string()));
        assert_eq!(normalize_command("./script.sh"), None);
        assert_eq!(normalize_command("/usr/bin/ls"), None);
        assert_eq!(normalize_command("--help"), None);
        assert_eq!(normalize_command("FOO=bar"), None);
        assert_eq!(normalize_command("rm"), Some("rm".to_string()));
    }

    #[test]
    fn tldr_lookup_validates_and_finds_common_page() {
        // The tldr cache is an optional system dependency (not present on CI).
        if tldr_lookup("ls").is_none() {
            return;
        }
        assert!(tldr_lookup("ls").is_some());
        assert!(tldr_lookup("ls; rm -rf /").is_none());
        assert!(tldr_lookup("definitelynotacommandxyz").is_none());
    }

    #[test]
    fn file_tools_block_outside_home_and_sensitive_names() {
        let out = read_file("/etc/passwd", 5);
        assert!(out.contains("limited to the home folder"), "{out}");
        let home = home_dir();
        assert!(is_sensitive_path(&home.join(".ssh/id_rsa"), &home));
        assert!(is_sensitive_path(&home.join("project/.env"), &home));
        assert!(!is_sensitive_path(&home.join("Documents/notes.md"), &home));
        let out = read_file("~/Documents/does-not-exist-xyz.txt", 5);
        assert!(out.contains("file not found"), "{out}");
    }

    #[test]
    fn readonly_commands_run_and_block_dangerous_input() {
        // Simple read-only command works.
        let out = run_readonly("ls");
        assert!(!out.starts_with("Error"), "{out}");
        // Non-whitelisted command.
        let out = run_readonly("rm -rf /tmp/nope");
        assert!(out.contains("not allowed"), "{out}");
        // Shell operators are rejected.
        let out = run_readonly("ls; cat /etc/passwd");
        assert!(out.contains("shell operators"), "{out}");
        let out = run_readonly("cat /etc/hostname | head");
        assert!(out.contains("shell operators"), "{out}");
        // Only read-only `ip` queries are allowed.
        let out = run_readonly("ip link set dev lo down");
        assert!(out.contains("not allowed"), "{out}");
        let ip_out = run_readonly("ip -brief addr");
        assert!(!ip_out.starts_with("Error"), "{ip_out}");
        // Write/exec flags on allowed commands are rejected.
        let out = run_readonly("find . -delete");
        assert!(out.contains("blocked"), "{out}");
        let out = run_readonly("sort -o /tmp/x /etc/hostname");
        assert!(out.contains("blocked"), "{out}");
        let out = run_readonly("rg --pre=sh foo .");
        assert!(out.contains("blocked"), "{out}");
        // Sensitive paths are blocked.
        let out = run_readonly("cat ~/.ssh/id_rsa");
        assert!(out.contains("sensitive"), "{out}");
        let out = run_readonly("ls ~/.aws");
        assert!(out.contains("sensitive"), "{out}");
        // Whole-home recursive grep is refused.
        let out = run_readonly("grep -r root ~");
        assert!(out.contains("refusing"), "{out}");
        // cd works and is restricted to real directories.
        let out = run_readonly("cd /etc");
        assert!(out.starts_with("cwd: /etc"), "{out}");
        let out = run_readonly("cd ~");
        let home = fs::canonicalize(home_dir()).unwrap_or_else(|_| home_dir());
        assert!(out.starts_with(&format!("cwd: {}", home.display())), "{out}");
        let out = run_readonly("cd /definitely/not/a/dir");
        assert!(out.contains("directory not found"), "{out}");
    }

    #[test]
    fn tool_definitions_are_valid_json_with_sixteen_tools() {
        let defs = all_tool_definitions();
        let arr = defs.as_array().expect("array");
        assert_eq!(arr.len(), 16);
        let names: Vec<&str> = arr
            .iter()
            .map(|d| d["function"]["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            vec![
                "search_files",
                "read_file",
                "run_readonly",
                "tldr_lookup",
                "open_app",
                "get_weather",
                "get_system_info",
                "get_current_time",
                "fetch_url",
                "web_search",
                "open_path",
                "send_notification",
                "calculate",
                "save_note",
                "run_terminal",
                "manage_cron"
            ]
        );
        // Disabled tools are filtered out of what the model is offered.
        let filtered = filter_tool_definitions(&defs, &["web_search".to_string(), "manage_cron".to_string()]);
        let kept: Vec<&str> = filtered
            .as_array()
            .unwrap()
            .iter()
            .map(|d| d["function"]["name"].as_str().unwrap())
            .collect();
        assert_eq!(kept.len(), 14);
        assert!(!kept.contains(&"web_search"));
        assert!(!kept.contains(&"manage_cron"));
        assert!(kept.contains(&"run_terminal"));
        let catalog = tool_catalog();
        assert_eq!(catalog.len(), 16);
        assert!(catalog.iter().any(|(name, desc)| name == "web_search" && !desc.is_empty()));
    }

    #[test]
    fn web_search_helpers_validate_and_render_safe_html() {
        assert!(web_search("", 4, None).starts_with("Error:"));
        let date = utc_date_days_ago(0);
        assert_eq!(date.len(), 24, "{date}");
        assert!(date.ends_with("T00:00:00.000Z"), "{date}");
        assert!(utc_date_days_ago(7) < date);
        assert_eq!(slugify("Latest Linux kernel news!"), "latest-linux-kernel-news");
        assert_eq!(slugify("###"), "search");
        assert_eq!(infer_recent_days("latest news about batteries"), Some(30));
        assert_eq!(infer_recent_days("today's earthquake news"), Some(2));
        assert_eq!(infer_recent_days("how do solar panels work"), None);
        let results = vec![WebResult {
            title: "<script>alert('x')</script> & \"quoted\"".to_string(),
            url: "https://example.com/a?b=1&c=2".to_string(),
            published: "2026-12-25T00:00:00.000Z".to_string(),
            snippet: "Use <b>safe</b> text & things.".to_string(),
        }];
        let html = render_search_html("Q <x> & y", &results, "lite", None, "2026-12-25 10:00");
        assert!(!html.contains("<script>alert"), "{html}");
        assert!(html.contains("&lt;script&gt;alert(&#39;x&#39;)&lt;/script&gt;"));
        assert!(html.contains("Q &lt;x&gt; &amp; y"));
        assert!(html.contains("href=\"https://example.com/a?b=1&amp;c=2\""));
        assert!(html.contains("Use &lt;b&gt;safe&lt;/b&gt; text &amp; things."));
        assert!(html.contains("lite search"));
        assert!(html.contains("1 result"));
        let empty = render_search_html("nothing", &[], "auto", Some(7), "now");
        assert!(empty.contains("No results found"));
        assert!(empty.contains("published in the last 7 day(s)"));
    }

    #[test]
    fn utility_tools_validate_and_work() {
        // Weather helper.
        assert_eq!(wmo_description(0), "Clear sky");
        assert_eq!(wmo_description(95), "Thunderstorm");
        assert!(wmo_description(1234).contains("Unknown"));

        // calculate only accepts arithmetic.
        assert_eq!(run_tool("calculate", &json!({"expression": "2+2*10"})), "2+2*10 = 22");
        assert!(run_tool("calculate", &json!({"expression": "system('rm')"})).starts_with("Error:"));

        // URL fetch rejects non-http(s) and whitespace.
        assert!(run_tool("fetch_url", &json!({"url": "file:///etc/passwd"})).starts_with("Error:"));
        assert!(run_tool("fetch_url", &json!({"url": "https://example.com/a b"})).starts_with("Error:"));

        // open_path validates targets without launching anything.
        assert!(run_tool("open_path", &json!({"target": ""})).starts_with("Error:"));
        assert!(run_tool("open_path", &json!({"target": "/etc/passwd"})).starts_with("Error:"));
        assert!(run_tool("open_path", &json!({"target": "~/no-such-file-xyz"})).starts_with("Error:"));

        // Read-only info tools return text.
        let info = run_tool("get_system_info", &json!({}));
        assert!(info.contains("OS:") || info.contains("Kernel:"), "{info}");
        let time = run_tool("get_current_time", &json!({}));
        assert!(time.starts_with("Current local time:"), "{time}");

        // Notification validation.
        assert!(run_tool("send_notification", &json!({"title": "", "message": ""})).starts_with("Error:"));
    }

    #[test]
    fn new_tools_validate_and_confirmation_gates_work() {
        assert!(run_tool("open_app", &json!({"name": "definitely-no-such-app-xyz"}))
            .starts_with("Error:"));
        assert!(run_tool(
            "manage_cron",
            &json!({"action": "add", "schedule": "bad", "command": "echo hi"})
        )
        .contains("5 fields"));
        assert!(run_tool("manage_cron", &json!({"action": "remove", "pattern": ""}))
            .contains("provide a pattern"));
        assert!(run_tool("run_terminal", &json!({"command": ""})).starts_with("Error:"));
        assert!(validate_cron_schedule("0 9 * * 1-5").is_ok());
        assert!(validate_cron_schedule("0 9 * *").is_err());

        let out = run_tool("run_terminal", &json!({"command": "echo hello-terminal"}));
        assert!(out.contains("hello-terminal"), "{out}");

        assert!(confirmation_request("run_terminal", &json!({"command": "echo hi"})).is_some());
        assert!(confirmation_request("run_terminal", &json!({"command": ""})).is_none());
        assert!(confirmation_request("run_readonly", &json!({"command": "ls"})).is_none());
        assert!(confirmation_request("manage_cron", &json!({"action": "list"})).is_none());
        assert!(confirmation_request(
            "manage_cron",
            &json!({"action": "add", "schedule": "0 9 * * *", "command": "echo hi"})
        )
        .is_some());
    }

    #[test]
    fn readonly_ip_queries_are_validated() {
        let ok = |s: &str| validate_ip_readonly(&shell_words::split(s).unwrap()).is_ok();
        let bad = |s: &str| validate_ip_readonly(&shell_words::split(s).unwrap()).is_err();
        assert!(ok("-brief addr"));
        assert!(ok("-br a"));
        assert!(ok("route"));
        assert!(ok("route show default"));
        assert!(ok("-f inet addr show"));
        assert!(ok("link show"));
        assert!(ok("neigh get 1.1.1.1"));
        assert!(bad(""));
        assert!(bad("link set dev eth0 down"));
        assert!(bad("addr add 1.2.3.4/24 dev eth0"));
        assert!(bad("route del default"));
        assert!(bad("addr flush dev eth0"));
        assert!(bad("netns exec foo sh"));
        assert!(bad("tuntap add dev tap0 mode tap"));
        assert!(bad("-batch -"));
    }

    #[test]
    fn user_dirs_config_preserves_exact_capitalization() {
        let home = std::env::temp_dir().join(format!("lfm3-userdirs-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&home);
        fs::create_dir_all(home.join("Downloads")).unwrap();
        fs::create_dir_all(home.join("Docs")).unwrap();
        let cfg = "# comment\nXDG_DOWNLOAD_DIR=\"$HOME/Downloads\"\nXDG_DOCUMENTS_DIR=\"$HOME/Docs\"\nXDG_MUSIC_DIR=\"/nonexistent-music-xyz\"\nXDG_PICTURES_DIR=\"$HOME/Pictures\"\n";
        let dirs = parse_user_dirs_config(cfg, &home);
        assert_eq!(
            dirs,
            vec![
                ("Downloads".to_string(), home.join("Downloads").to_string_lossy().to_string()),
                ("Documents".to_string(), home.join("Docs").to_string_lossy().to_string()),
            ]
        );
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn allow_all_mode_and_response_budget_are_configured() {
        let quick = default_profile(ProfileKind::Quick);
        let off = system_prompt_for(&quick, false);
        let on = system_prompt_for(&quick, true);
        assert!(!off.contains("ALLOW ALL COMMANDS IS ON"));
        assert!(on.contains("ALLOW ALL COMMANDS IS ON"));
        assert!(on.contains("cat >"));
        assert!(on.contains("run_terminal"));
        assert!(on.contains("Known user folders"));
        assert!(MAX_ANSWER_TOKENS >= 2048);
        assert!(MAX_TOOL_TURN_TOKENS > MAX_ANSWER_TOKENS);
    }

    #[test]
    fn answer_and_tool_turn_budgets_are_different_and_clamped() {
        let msgs = vec![json!({"role": "user", "content": "hi"})];
        let quick = default_profile(ProfileKind::Quick);
        let deep = default_profile(ProfileKind::Deep);
        assert_eq!(response_token_budget(false, &msgs, &quick), MAX_ANSWER_TOKENS);
        assert_eq!(response_token_budget(true, &msgs, &quick), MAX_TOOL_TURN_TOKENS);
        assert_eq!(response_token_budget(false, &msgs, &deep), 3072);
        assert_eq!(response_token_budget(true, &msgs, &deep), 5120);
        // Huge prompts shrink the budget so prompt + response fit the context,
        // but always leave a usable minimum.
        let huge = vec![json!({"role": "user", "content": "x".repeat(200_000)})];
        let small = response_token_budget(true, &huge, &quick);
        assert!(small < MAX_TOOL_TURN_TOKENS);
        assert!(small >= 512);
    }

    #[test]
    fn profiles_are_selected_by_intent_and_directives() {
        assert_eq!(select_profile_kind("whats my current vpn"), ProfileKind::Quick);
        assert_eq!(select_profile_kind("open firefox"), ProfileKind::Quick);
        assert_eq!(select_profile_kind("Write 10 poems about the sea"), ProfileKind::Creative);
        assert_eq!(
            select_profile_kind("create a markdown file with 3 stories"),
            ProfileKind::Creative
        );
        assert_eq!(
            select_profile_kind("Write a bash command to list files"),
            ProfileKind::Quick
        );
        assert_eq!(
            select_profile_kind("Why is my disk full? debug it"),
            ProfileKind::Deep
        );
        assert_eq!(
            select_profile_kind("Explain Linux permissions in detail"),
            ProfileKind::Detailed
        );
        let (kind, text) = split_profile_directive("/deep explain gravity");
        assert_eq!(kind, Some(ProfileKind::Deep));
        assert_eq!(text, "explain gravity");
        assert_eq!(split_profile_directive("/tmp/file").0, None);
        assert_eq!(split_profile_directive("/creative").0, None);
        let deep = default_profile(ProfileKind::Deep);
        assert!(deep.thinking && deep.max_tool_tokens > MAX_TOOL_TURN_TOKENS);
        let creative = default_profile(ProfileKind::Creative);
        assert!(!creative.thinking && creative.temperature > 0.5);
        assert!(system_prompt_for(&creative, false).contains("PROFILE — creative"));
    }

    #[test]
    fn cloud_response_helpers_normalize_tool_calls_and_reasoning() {
        let message = json!({
            "role": "assistant",
            "content": null,
            "reasoning_content": "thinking...",
            "tool_calls": [{
                "id": "call_1",
                "type": "function",
                "function": {
                    "name": "calculate",
                    "arguments": {"expression": "2+2"}
                }
            }]
        });
        assert_eq!(extract_message_content(&message), "");
        let calls = normalize_tool_calls(message["tool_calls"].as_array().unwrap());
        assert_eq!(
            calls[0]["function"]["arguments"].as_str(),
            Some("{\"expression\":\"2+2\"}")
        );
        // String arguments pass through unchanged.
        let string_calls = json!([{
            "id": "call_2",
            "type": "function",
            "function": {"name": "calculate", "arguments": "{\"expression\":\"3+3\"}"}
        }]);
        let normalized = normalize_tool_calls(string_calls.as_array().unwrap());
        assert_eq!(
            normalized[0]["function"]["arguments"].as_str(),
            Some("{\"expression\":\"3+3\"}")
        );
        // Content arrays (some cloud gateways) are flattened safely.
        let parts = json!({"content": [
            {"type": "text", "text": "a"},
            "b",
            {"type": "image", "url": "https://example.com/x.png"}
        ]});
        assert_eq!(extract_message_content(&parts), "ab");

        let turn = AssistantTurn {
            content: String::new(),
            tool_calls: calls,
            reasoning_content: Some("thinking...".to_string()),
            finish_reason: "tool_calls".to_string(),
            predicted_n: 0.0,
            predicted_ms: 0.0,
        };
        let cloud_route = crate::cloud::ChatRoute::Cloud {
            provider_id: "moonshotai".to_string(),
            provider_name: "Kimi".to_string(),
            base_url: "https://api.moonshot.ai/v1".to_string(),
            model: "kimi-k3.1-pro".to_string(),
            api_key: "sk-test-redaction-123456".to_string(),
        };
        let cloud_msg = assistant_tool_message(&cloud_route, &turn);
        assert_eq!(cloud_msg["reasoning_content"], "thinking...");
        let local_route = crate::cloud::ChatRoute::local("http://127.0.0.1:9931", "lfm3-1.7b");
        let local_msg = assistant_tool_message(&local_route, &turn);
        assert!(local_msg.get("reasoning_content").is_none());
        assert_eq!(
            redact_secret("provider said sk-test-redaction-123456", Some("sk-test-redaction-123456")),
            "provider said [redacted]"
        );
        assert!(!format!("{cloud_route:?}").contains("sk-test-redaction-123456"));
    }

    fn spawn_mock_server(
        response_body: String,
    ) -> (String, std::thread::JoinHandle<String>) {
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
        let addr = listener.local_addr().expect("mock server addr");
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .expect("read timeout");
            let mut request = Vec::new();
            let mut buf = [0u8; 4096];
            loop {
                let n = match stream.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => n,
                };
                request.extend_from_slice(&buf[..n]);
                if let Some(header_end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                    let head = String::from_utf8_lossy(&request[..header_end]);
                    let content_length = head
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            if name.eq_ignore_ascii_case("content-length") {
                                value.trim().parse::<usize>().ok()
                            } else {
                                None
                            }
                        })
                        .unwrap_or(0);
                    if request.len() >= header_end + 4 + content_length {
                        break;
                    }
                }
            }
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                response_body.len(),
                response_body
            );
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.flush();
            String::from_utf8_lossy(&request).to_string()
        });
        (format!("http://{addr}"), handle)
    }

    #[test]
    fn cloud_request_roundtrip_handles_tool_calls_without_panicking() {
        let response = json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": null,
                    "reasoning_content": "plan the calculation",
                    "tool_calls": [{
                        "id": "call_1",
                        "type": "function",
                        "function": {
                            "name": "calculate",
                            "arguments": {"expression": "2+2"}
                        }
                    }]
                },
                "finish_reason": "tool_calls"
            }]
        })
        .to_string();
        let (base, handle) = spawn_mock_server(response);
        let mut route = crate::cloud::ChatRoute::Cloud {
            provider_id: "opencode".to_string(),
            provider_name: "OpenCode".to_string(),
            base_url: format!("{base}/v1"),
            model: "kimi-k3.1-pro".to_string(),
            api_key: "sk-test-mock-key-1234567890".to_string(),
        };
        let profile = default_profile(ProfileKind::Quick);
        let turn = chat_completion(
            &[json!({"role": "user", "content": "what is 2+2?"})],
            true,
            &profile,
            &mut route,
        )
        .expect("cloud completion");

        let request = handle.join().expect("mock server thread");
        let lower = request.to_ascii_lowercase();
        assert!(lower.starts_with("post /v1/chat/completions "), "{request}");
        assert!(
            lower.contains("authorization: bearer sk-test-mock-key-1234567890"),
            "{request}"
        );
        let body_text = request.split("\r\n\r\n").nth(1).unwrap_or("");
        let body: Value = serde_json::from_str(body_text).expect("request JSON");
        assert_eq!(body["model"], "kimi-k3.1-pro");
        assert_eq!(body["stream"], false);
        assert!(body.get("top_k").is_none());
        assert!(body.get("chat_template_kwargs").is_none());
        assert_eq!(
            body["tools"].as_array().map(|tools| tools.len()),
            Some(16)
        );

        assert_eq!(turn.content, "");
        assert_eq!(turn.finish_reason, "tool_calls");
        assert_eq!(
            turn.tool_calls[0]["function"]["arguments"].as_str(),
            Some("{\"expression\":\"2+2\"}")
        );
        assert_eq!(
            turn.reasoning_content.as_deref(),
            Some("plan the calculation")
        );
        assert!(route.is_cloud());
        // The echoed tool-call message preserves Kimi/OpenCode reasoning.
        let next = assistant_tool_message(&route, &turn);
        assert_eq!(next["reasoning_content"], "plan the calculation");
    }

    #[test]
    fn cloud_transport_failure_falls_back_to_local_automatically() {
        let response = json!({
            "choices": [{
                "message": {"role": "assistant", "content": "local fallback answer"},
                "finish_reason": "stop"
            }]
        })
        .to_string();
        let (base, handle) = spawn_mock_server(response);
        // Reserve and release a port so the cloud endpoint refuses connections.
        let dead = std::net::TcpListener::bind("127.0.0.1:0").expect("bind temp port");
        let dead_addr = dead.local_addr().expect("temp addr");
        drop(dead);

        let mut profile = default_profile(ProfileKind::Quick);
        profile.url = base;
        let mut route = crate::cloud::ChatRoute::Cloud {
            provider_id: "moonshotai".to_string(),
            provider_name: "Kimi / Moonshot AI".to_string(),
            base_url: format!("http://{dead_addr}/v1"),
            model: "kimi-k3.1-pro".to_string(),
            api_key: "sk-test-mock-key-1234567890".to_string(),
        };
        let turn = chat_completion(
            &[json!({"role": "user", "content": "hello"})],
            false,
            &profile,
            &mut route,
        )
        .expect("local fallback completion");

        let request = handle.join().expect("mock local server thread");
        assert!(request.starts_with("POST /v1/chat/completions "), "{request}");
        let body_text = request.split("\r\n\r\n").nth(1).unwrap_or("");
        let body: Value = serde_json::from_str(body_text).expect("local request JSON");
        // Fallback used the original llama-server request shape.
        assert_eq!(body["top_k"], 50);
        assert!(body.get("stream").is_none());
        assert_eq!(turn.content, "local fallback answer");
        assert!(!route.is_cloud());
    }

    #[test]
    fn tldr_tool_returns_docs_and_reports_missing_pages() {
        if tldr_lookup("ls").is_none() {
            return;
        }
        let page = run_tool("tldr_lookup", &json!({"command": "ls -la"}));
        assert!(page.contains("# ls"), "{page}");
        assert!(page.contains("List directory contents"), "{page}");
        let missing = run_tool("tldr_lookup", &json!({"command": "definitelynotacommandxyz"}));
        assert!(missing.starts_with("Error: no tldr page found"), "{missing}");
    }
}
