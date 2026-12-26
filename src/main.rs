mod backend;
mod cloud;
mod config;

use backend::{AskResult, Message};
use gtk4 as gtk;
use gtk::gio::{self, prelude::AppInfoExt};
use gtk::glib;
use gtk::pango;
use gtk::prelude::*;
use gtk::gdk::prelude::MonitorExt;
use gtk::{
    Align, Application, ApplicationWindow, Box as GtkBox, Button, CssProvider, Entry,
    EventControllerFocus, EventControllerKey, GestureClick, Image, Label, Orientation, Overlay,
    PolicyType, ScrolledWindow, SearchEntry, Separator, UriLauncher, Window,
};
#[allow(deprecated)] // GtkComboBoxText is deprecated in GTK 4.10 but still supported.
use gtk::ComboBoxText;
use webkit6::prelude::WebViewExt;
use pulldown_cmark::{CodeBlockKind, Event as MdEvent, HeadingLevel, Options, Parser, Tag, TagEnd};
use serde::{Deserialize, Serialize};
use std::cell::{Cell, RefCell};
use std::fs;
use std::io::{Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc::SyncSender, Arc};
use std::time::Duration;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ClientMessageEvent, ConfigureWindowAux, ConnectionExt as _, EventMask, InputFocus,
    PropMode,
};




/// Optional runtime binding to gtk4-layer-shell. Loaded with dlopen so builds
/// do not require the library (and the GTK3 libgtk-layer-shell package is not
/// ABI-compatible with GTK4). When available on a Wayland session, the main
/// overlay becomes a full-output layer-shell surface, giving native Wayland
/// input and correct placement without XWayland.
mod layer_shell {
    use gtk4 as gtk;
    use gtk::glib::translate::ToGlibPtr;
    use std::ffi::{c_char, c_int, c_void, CString};
    use std::path::PathBuf;
    use std::sync::OnceLock;

    #[link(name = "dl")]
    extern "C" {
        fn dlopen(filename: *const c_char, flags: c_int) -> *mut c_void;
        fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    }

    const RTLD_NOW: c_int = 2;
    const LAYER_OVERLAY: c_int = 3;
    const EDGE_LEFT: c_int = 0;
    const EDGE_RIGHT: c_int = 1;
    const EDGE_TOP: c_int = 2;
    const EDGE_BOTTOM: c_int = 3;
    const KEYBOARD_EXCLUSIVE: c_int = 1;

    struct Api {
        is_supported: unsafe extern "C" fn() -> c_int,
        init_for_window: unsafe extern "C" fn(*mut c_void),
        set_namespace: unsafe extern "C" fn(*mut c_void, *const c_char),
        set_layer: unsafe extern "C" fn(*mut c_void, c_int),
        set_anchor: unsafe extern "C" fn(*mut c_void, c_int, c_int),
        set_margin: unsafe extern "C" fn(*mut c_void, c_int, c_int),
        set_exclusive_zone: unsafe extern "C" fn(*mut c_void, c_int),
        set_keyboard_mode: unsafe extern "C" fn(*mut c_void, c_int),
    }

    unsafe fn lookup<T: Copy>(handle: *mut c_void, name: &[u8]) -> Option<T> {
        let ptr = dlsym(handle, name.as_ptr() as *const c_char);
        if ptr.is_null() {
            None
        } else {
            Some(std::mem::transmute_copy(&ptr))
        }
    }

    unsafe fn load() -> Option<Api> {
        let mut candidates: Vec<PathBuf> = Vec::new();
        if let Some(home) = std::env::var_os("HOME") {
            let home = PathBuf::from(home);
            candidates.push(home.join(".local/lib/x86_64-linux-gnu/libgtk4-layer-shell.so.0"));
            candidates.push(home.join(".local/lib/libgtk4-layer-shell.so.0"));
            candidates.push(home.join(".local/lib/libgtk4-layer-shell.so"));
        }
        candidates.push(PathBuf::from("libgtk4-layer-shell.so.0"));
        candidates.push(PathBuf::from("libgtk4-layer-shell.so"));
        let mut handle = std::ptr::null_mut();
        for candidate in candidates {
            let Ok(path) = CString::new(candidate.to_string_lossy().as_bytes()) else {
                continue;
            };
            handle = dlopen(path.as_ptr(), RTLD_NOW);
            if !handle.is_null() {
                break;
            }
        }
        if handle.is_null() {
            return None;
        }
        Some(Api {
            is_supported: lookup(handle, b"gtk_layer_is_supported\0")?,
            init_for_window: lookup(handle, b"gtk_layer_init_for_window\0")?,
            set_namespace: lookup(handle, b"gtk_layer_set_namespace\0")?,
            set_layer: lookup(handle, b"gtk_layer_set_layer\0")?,
            set_anchor: lookup(handle, b"gtk_layer_set_anchor\0")?,
            set_margin: lookup(handle, b"gtk_layer_set_margin\0")?,
            set_exclusive_zone: lookup(handle, b"gtk_layer_set_exclusive_zone\0")?,
            set_keyboard_mode: lookup(handle, b"gtk_layer_set_keyboard_mode\0")?,
        })
    }

    fn api() -> Option<&'static Api> {
        static API: OnceLock<Option<Api>> = OnceLock::new();
        API.get_or_init(|| unsafe { load() }).as_ref()
    }

    /// Configure `window` as a full-output overlay layer surface. Must be
    /// called before the window is realized/presented. Returns true only when
    /// the compositor supports wlr-layer-shell and configuration succeeded.
    pub fn configure_overlay(window: &gtk::Window) -> bool {
        // Only native Wayland sessions can use wlr-layer-shell. GNOME Shell
        // does not implement the protocol, so skip the probe there (the C
        // library otherwise prints a misleading stderr notice).
        if std::env::var_os("WAYLAND_DISPLAY").is_none()
            || std::env::var("GDK_BACKEND").map(|v| v == "x11").unwrap_or(false)
        {
            return false;
        }
        if std::env::var("XDG_CURRENT_DESKTOP")
            .map(|v| v.to_ascii_uppercase().contains("GNOME"))
            .unwrap_or(false)
        {
            return false;
        }
        let Some(api) = api() else {
            return false;
        };
        if unsafe { (api.is_supported)() } == 0 {
            return false;
        }
        let raw_gtk: *mut gtk::ffi::GtkWindow = window.to_glib_none().0;
        let raw = raw_gtk as *mut c_void;
        let namespace = b"lfm3-overlay\0";
        unsafe {
            (api.init_for_window)(raw);
            (api.set_namespace)(raw, namespace.as_ptr() as *const c_char);
            (api.set_layer)(raw, LAYER_OVERLAY);
            for edge in [EDGE_LEFT, EDGE_RIGHT, EDGE_TOP, EDGE_BOTTOM] {
                (api.set_anchor)(raw, edge, 1);
                (api.set_margin)(raw, edge, 0);
            }
            (api.set_exclusive_zone)(raw, -1);
            (api.set_keyboard_mode)(raw, KEYBOARD_EXCLUSIVE);
        }
        true
    }
}

const APP_ID: &str = "io.github.lfm3ask.Lfm3Ask";
/// Number of currently open modal dialogs (so focus loss to our own dialog
/// does not close the overlay).
static DIALOG_COUNT: AtomicUsize = AtomicUsize::new(0);

// ---------------------------------------------------------------------------
// Persistent history, action log and settings (companion app data)
// ---------------------------------------------------------------------------

const COMPANION_APP_ID: &str = "io.github.lfm3ask.Lfm3Ask.Companion";

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
struct LogEvent {
    #[serde(default)]
    time: String,
    #[serde(default)]
    kind: String,
    #[serde(default)]
    conversation: Option<String>,
    #[serde(default)]
    text: String,
    #[serde(default)]
    note: Option<String>,
    #[serde(default)]
    tps: Option<f64>,
}

fn data_dir() -> PathBuf {
    config::data_dir()
}

fn timestamp_now() -> String {
    match Command::new("date").args(["+%Y-%m-%d %H:%M:%S"]).output() {
        Ok(output) if output.status.success() => {
            String::from_utf8_lossy(&output.stdout).trim().to_string()
        }
        _ => String::new(),
    }
}

fn events_path() -> PathBuf {
    data_dir().join("events.jsonl")
}

fn log_event(
    kind: &str,
    conversation: Option<&str>,
    text: &str,
    note: Option<&str>,
    tps: Option<f64>,
) {
    let dir = data_dir();
    if fs::create_dir_all(&dir).is_err() {
        return;
    }
    let event = LogEvent {
        time: timestamp_now(),
        kind: kind.to_string(),
        conversation: conversation.map(str::to_string),
        text: text.to_string(),
        note: note.map(str::to_string),
        tps,
    };
    if let Ok(line) = serde_json::to_string(&event) {
        if let Ok(mut file) = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(events_path())
        {
            let _ = writeln!(file, "{line}");
        }
    }
}

fn load_events() -> Vec<LogEvent> {
    let Ok(text) = fs::read_to_string(events_path()) else {
        return Vec::new();
    };
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .filter_map(|line| serde_json::from_str::<LogEvent>(line).ok())
        .collect()
}

fn load_settings() -> config::AppConfig {
    config::load()
}

fn save_settings(settings: &config::AppConfig) {
    let _ = config::save(settings);
}

// Fixed-size transparent X11 surface anchored to the bottom-left work area.
const PANEL_WIDTH: i32 = 700;
// Input bar sits at ~30% of screen height (its center around 35% from the top).
const PANEL_TOP_FRACTION: f64 = 0.30;
// Both the app list and the AI transcript show at most ~7 rows before scrolling.
const CONTENT_MAX_HEIGHT: i32 = 326;

const CSS: &str = r#"
window.lfm-root,
window.lfm-root.background,
window.lfm-root.background:backdrop,
window.lfm-root.background:focus,
window.lfm-root.background:backdrop:focus,
window.lfm-root.csd,
window.lfm-root.solid-csd {
  background-color: transparent;
  background-image: none;
  box-shadow: none;
  border: none;
}
.backdrop { background-color: transparent; }
.companion-header {
  padding: 8px 12px;
  border-bottom: 1px solid alpha(@theme_fg_color, 0.12);
}
.update-bar {
  padding: 6px 12px;
  background-color: alpha(@theme_selected_bg_color, 0.10);
  border-bottom: 1px solid alpha(@theme_fg_color, 0.10);
}
.update-text { font-size: 12px; font-weight: 600; }
.pane-title {
  font-size: 12px;
  font-weight: 700;
  opacity: 0.6;
  padding: 8px 10px 4px 10px;
}
.conv-btn {
  background: transparent;
  border: none;
  box-shadow: none;
  padding: 6px 8px;
  border-radius: 8px;
}
.conv-btn:hover { background-color: alpha(@theme_fg_color, 0.08); }
.conv-title { font-size: 13px; font-weight: 600; }
.conv-sub { font-size: 11px; opacity: 0.6; }
.action-row { padding: 3px 2px; font-size: 12px; }
.action-time { font-size: 11px; opacity: 0.5; }
.pin {
  font-size: 10px;
  opacity: 0.6;
  padding-right: 4px;
}
.allow {
  font-size: 10px;
  opacity: 0.75;
  padding-right: 4px;
}
.bar {
  background-color: @theme_bg_color;
  border: 1px solid alpha(@theme_fg_color, 0.20);
  border-radius: 16px;
  padding: 6px 10px;
  box-shadow: 0 12px 34px rgba(0, 0, 0, 0.38);
}
.bar entry {
  background-color: transparent;
  background-image: none;
  border-width: 0;
  border-style: none;
  box-shadow: none;
  font-size: 17px;
  padding: 8px 6px;
}
.bar entry:focus,
.bar entry:focus-within {
  outline-style: none;
  outline-width: 0;
  box-shadow: none;
}
.bar.command-mode {
  border: 1.5px solid #ffb24d;
  box-shadow: 0 0 0 2px rgba(255, 178, 77, 0.22), 0 12px 34px rgba(0, 0, 0, 0.38);
}
.command-card {
  background-color: @theme_bg_color;
  border: 1px solid alpha(@theme_fg_color, 0.17);
  border-radius: 16px;
  box-shadow: 0 14px 40px rgba(0, 0, 0, 0.38);
  padding: 8px;
}
.command-list { background: transparent; }
.command-list row { padding: 0; border-radius: 9px; }
.command-list row:selected { background-color: alpha(@theme_selected_bg_color, 0.35); }
.command-list row:hover { background-color: alpha(@theme_fg_color, 0.07); }
.command-name { font-size: 13px; font-weight: 600; }
.command-desc { font-size: 11px; opacity: 0.6; }
.settings-sidebar {
  padding-right: 12px;
  border-right: 1px solid alpha(@theme_fg_color, 0.12);
}
.settings-tab {
  font-size: 13px;
  font-weight: 600;
  padding: 8px 10px;
  border-radius: 8px;
  background: transparent;
  border: none;
  box-shadow: none;
}
.settings-tab:hover { background-color: alpha(@theme_fg_color, 0.08); }
.settings-tab.active { background-color: rgba(255, 178, 77, 0.22); }
.settings-page { padding: 4px 10px 4px 4px; }
.provider-card {
  background-color: alpha(@theme_fg_color, 0.04);
  border: 1px solid alpha(@theme_fg_color, 0.10);
  border-radius: 10px;
  padding: 9px 10px;
}
.provider-row-btn {
  font-size: 12px;
  padding: 5px 8px;
  border-radius: 7px;
  background: transparent;
  border: none;
  box-shadow: none;
}
.provider-row-btn:hover { background-color: rgba(255, 178, 77, 0.18); }

.icon { opacity: 0.55; }
.speed {
  font-size: 10px;
  opacity: 0.45;
  padding-right: 4px;
}
.thinking {
  font-size: 15px;
  opacity: 0.9;
}
.card {
  background-color: @theme_bg_color;
  border: 1px solid alpha(@theme_fg_color, 0.17);
  border-radius: 16px;
  box-shadow: 0 14px 40px rgba(0, 0, 0, 0.38);
}
.messages { padding: 12px; }
.user {
  background-color: alpha(@theme_selected_bg_color, 0.18);
  padding: 8px 10px;
  border-radius: 10px;
}
.pending { opacity: 0.6; }
.md-p { margin-top: 2px; margin-bottom: 2px; }
.md-h1 { font-size: 18px; font-weight: 700; margin-top: 6px; }
.md-h2 { font-size: 16px; font-weight: 700; margin-top: 6px; }
.md-h3 { font-size: 14px; font-weight: 700; margin-top: 4px; }
.md-li { margin-top: 1px; margin-bottom: 1px; }
.md-rule { margin-top: 6px; margin-bottom: 6px; opacity: 0.3; }
.codeblock {
  background-color: alpha(@theme_fg_color, 0.07);
  border: 1px solid alpha(@theme_fg_color, 0.12);
  border-radius: 10px;
  margin-top: 4px;
  margin-bottom: 4px;
}
.codehead {
  padding: 4px 8px;
  border-bottom: 1px solid alpha(@theme_fg_color, 0.08);
}
.codelang { font-size: 11px; opacity: 0.55; }
.codetext { font-family: monospace; font-size: 13px; padding: 8px 10px; }
.codescroll { background: transparent; }
.smallbtn { font-size: 11px; padding: 2px 8px; min-height: 0; }
.runbtn { font-weight: 700; }
.note { font-size: 11px; opacity: 0.6; }
.runwarn { font-size: 12px; opacity: 0.75; }
.error { color: #c01c28; }
.modebtn {
  font-size: 11px;
  font-weight: 700;
  padding: 3px 9px;
  min-height: 0;
  border-radius: 999px;
  background-color: alpha(@theme_fg_color, 0.10);
  box-shadow: none;
}
.modebtn:hover { background-color: alpha(@theme_fg_color, 0.16); }
.app-row { padding: 5px 7px; border-radius: 9px; }
.app-row.selected { background-color: alpha(@theme_selected_bg_color, 0.35); }
.app-row:hover { background-color: alpha(@theme_fg_color, 0.07); }
.app-name { font-size: 14px; font-weight: 600; }
.app-sub { font-size: 11px; opacity: 0.6; }
.empty { opacity: 0.6; padding: 10px; }
.dialoginner {
  background-color: @theme_bg_color;
  border: 1px solid alpha(@theme_fg_color, 0.18);
  border-radius: 14px;
  padding: 16px;
  box-shadow: 0 12px 34px rgba(0, 0, 0, 0.35);
}
.runpreview {
  background-color: alpha(@theme_fg_color, 0.07);
  border: 1px solid alpha(@theme_fg_color, 0.12);
  border-radius: 8px;
  padding: 8px 10px;
}
.runoutput {
  background-color: alpha(@theme_fg_color, 0.05);
  border: 1px solid alpha(@theme_fg_color, 0.10);
  border-radius: 8px;
  padding: 8px;
}
.runoutput text { font-family: monospace; font-size: 12px; }
"#;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SlashCommandSpec {
    name: &'static str,
    description: &'static str,
}

const SLASH_COMMANDS: &[SlashCommandSpec] = &[
    SlashCommandSpec { name: "settings", description: "Open settings" },
    SlashCommandSpec { name: "keys", description: "Manage API keys" },
    SlashCommandSpec { name: "cloud", description: "Cloud AI provider & model" },
    SlashCommandSpec { name: "clear", description: "Start a fresh conversation" },
    SlashCommandSpec { name: "apps", description: "Switch to Apps mode" },
    SlashCommandSpec { name: "ai", description: "Switch to AI mode" },
    SlashCommandSpec { name: "pin", description: "Toggle keep overlay in foreground" },
    SlashCommandSpec { name: "allow", description: "Toggle allow-all commands" },
    SlashCommandSpec { name: "help", description: "Show slash commands & shortcuts" },
    SlashCommandSpec { name: "quit", description: "Close LFM3 Ask" },
];

/// Commands matching a typed prefix (empty prefix shows all). The leading '/'
/// is hidden in command mode, so a stray '/' is tolerated for convenience.
fn slash_command_matches(prefix: &str) -> Vec<&'static SlashCommandSpec> {
    let query = prefix.trim().trim_start_matches('/').to_ascii_lowercase();
    SLASH_COMMANDS
        .iter()
        .filter(|spec| spec.name.starts_with(&query))
        .collect()
}

/// Resolve input in command mode to one command: exact name wins, otherwise a
/// unique prefix match is accepted. Ambiguous/unknown input returns None.
fn resolve_slash_command(input: &str) -> Option<&'static SlashCommandSpec> {
    let query = input.trim().trim_start_matches('/').to_ascii_lowercase();
    if query.is_empty() {
        return None;
    }
    if let Some(exact) = SLASH_COMMANDS.iter().find(|spec| spec.name == query) {
        return Some(exact);
    }
    let matches = slash_command_matches(&query);
    if matches.len() == 1 {
        matches.into_iter().next()
    } else {
        None
    }
}

enum Event {
    Progress(String),
    Done {
        question: String,
        result: Result<AskResult, String>,
    },
}

struct UiConfirm {
    request: backend::ToolConfirm,
    reply: SyncSender<bool>,
}

/// Modal Allow/Deny dialog for state-changing tool calls (terminal commands,
/// cron edits). The worker thread blocks on `reply` until the user chooses.
fn show_confirm_dialog(parent: &ApplicationWindow, request: backend::ToolConfirm, reply: SyncSender<bool>) {
    let dialog = Window::builder()
        .title(&request.title)
        .transient_for(parent)
        .modal(true)
        .decorated(false)
        .default_width(600)
        .resizable(true)
        .build();
    dialog.add_css_class("lfm-root");
    DIALOG_COUNT.fetch_add(1, Ordering::SeqCst);
    {
        let parent = parent.clone();
        dialog.connect_destroy(move |_| {
            let remaining = DIALOG_COUNT.fetch_sub(1, Ordering::SeqCst).saturating_sub(1);
            if remaining == 0 {
                let parent = parent.clone();
                // Let the WM finish destroying the dialog first, then give focus back.
                glib::timeout_add_local_once(Duration::from_millis(120), move || {
                    if parent.is_visible() {
                        parent.present();
                        focus_x11_window(&parent);
                    }
                });
            }
        });
    }

    let outer = GtkBox::new(Orientation::Vertical, 0);
    outer.set_margin_top(36);
    outer.set_margin_bottom(36);
    outer.set_margin_start(36);
    outer.set_margin_end(36);

    let card = GtkBox::new(Orientation::Vertical, 10);
    card.add_css_class("dialoginner");

    let title = Label::builder().label(&request.title).xalign(0.0).build();
    title.add_css_class("md-h2");
    card.append(&title);

    let preview = GtkBox::new(Orientation::Vertical, 0);
    preview.add_css_class("runpreview");
    let detail = Label::builder()
        .label(&request.detail)
        .wrap(true)
        .wrap_mode(pango::WrapMode::Char)
        .selectable(true)
        .xalign(0.0)
        .build();
    detail.add_css_class("codetext");
    preview.append(&detail);
    card.append(&preview);

    let warning = Label::builder()
        .label("The AI requested this action. Allow it only if you asked for it.")
        .wrap(true)
        .xalign(0.0)
        .build();
    warning.add_css_class("runwarn");
    card.append(&warning);

    let buttons = GtkBox::new(Orientation::Horizontal, 8);
    buttons.set_halign(Align::End);
    let deny_button = Button::with_label("Deny");
    let allow_button = Button::with_label("Allow");
    allow_button.add_css_class("destructive-action");
    buttons.append(&deny_button);
    buttons.append(&allow_button);
    card.append(&buttons);

    outer.append(&card);
    dialog.set_child(Some(&outer));

    let reply_deny = reply.clone();
    let reply_allow = reply.clone();
    let reply_esc = reply.clone();
    {
        let dialog = dialog.clone();
        deny_button.connect_clicked(move |_| {
            let _ = reply_deny.send(false);
            dialog.close();
        });
    }
    {
        let dialog = dialog.clone();
        allow_button.connect_clicked(move |_| {
            let _ = reply_allow.send(true);
            dialog.close();
        });
    }

    let keys = EventControllerKey::new();
    let dialog_for_key = dialog.clone();
    keys.connect_key_pressed(move |_, keyval, _, _| {
        if keyval == gtk::gdk::Key::Escape {
            let _ = reply_esc.send(false);
            dialog_for_key.close();
            glib::Propagation::Stop
        } else {
            glib::Propagation::Proceed
        }
    });
    dialog.add_controller(keys);

    dialog.present();
    set_x11_above(&dialog);
}

const CLOUD_MODEL_DEFAULT_ID: &str = "__default__";

/// Provider ids shown on the merged Cloud AI page and its Default provider
/// dropdown: only the user's saved/selected providers. Nothing is pre-filled;
/// the full models.dev catalog is available through Add provider.
fn cloud_key_provider_ids(cfg: &config::CloudConfig, catalog: &cloud::Catalog) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    let selected = cfg.provider.trim();
    if !selected.is_empty() && !selected.eq_ignore_ascii_case("auto") {
        ids.push(selected.to_string());
    }
    for id in cfg.api_keys.keys() {
        if !id.eq_ignore_ascii_case("auto") && !ids.iter().any(|known| known == id) {
            ids.push(id.clone());
        }
    }
    // Drop unknown ids without catalog metadata (except explicitly keyed ones).
    ids.retain(|id| {
        catalog.get(id).is_some() || cfg.api_key(id).is_some() || cfg.provider == *id
    });
    ids
}

fn cloud_provider_label(provider_id: &str, catalog: &cloud::Catalog) -> String {
    match catalog.get(provider_id) {
        Some(provider) if provider.name != provider_id => {
            format!("{} ({})", provider.name, provider.id)
        }
        _ => provider_id.to_string(),
    }
}

/// Default-provider dropdown: Auto plus only the user's configured/keyed
/// providers (add more through Add provider on the same page).
fn populate_cloud_providers(
    combo: &ComboBoxText,
    cfg: &config::CloudConfig,
    catalog: &cloud::Catalog,
    selected: &str,
) {
    combo.remove_all();
    combo.append(Some("auto"), "Auto — first available provider");
    let ordered: Vec<String> = cloud_key_provider_ids(cfg, catalog);
    for id in &ordered {
        let provider = catalog.get(id);
        let name = provider
            .map(|p| p.name.as_str())
            .unwrap_or(id.as_str());
        let marker = if cfg.api_key(id).is_some() { "  • key saved" } else { "" };
        combo.append(Some(id), &format!("{name} ({id}){marker}"));
    }
    let target = if selected.trim().is_empty() || selected == "auto" {
        "auto"
    } else {
        selected
    };
    let _ = combo.set_active_id(Some(target));
    if combo.active_id().is_none() {
        let _ = combo.set_active_id(Some("auto"));
    }
}

/// Model dropdown for a selected provider (or the recommended model for Auto).
fn populate_cloud_models(
    combo: &ComboBoxText,
    provider_id: &str,
    catalog: &cloud::Catalog,
    selected: &str,
) {
    combo.remove_all();
    combo.append(Some(CLOUD_MODEL_DEFAULT_ID), "Default — recommended model");
    if provider_id.trim().is_empty() || provider_id == "auto" {
        let _ = combo.set_active_id(Some(CLOUD_MODEL_DEFAULT_ID));
        return;
    }
    let selected_model = selected.trim();
    let mut selected_found = selected_model.is_empty();
    if let Some(provider) = catalog.get(provider_id) {
        let mut models: Vec<&cloud::ModelInfo> = provider.models.iter().collect();
        models.sort_by(|a, b| {
            a.name
                .to_ascii_lowercase()
                .cmp(&b.name.to_ascii_lowercase())
        });
        for model in models {
            if model.id == selected_model {
                selected_found = true;
            }
            let label = match model.context {
                Some(context) => format!(
                    "{} — {} ({})",
                    model.id,
                    model.name,
                    cloud::format_context(context)
                ),
                None => format!("{} — {}", model.id, model.name),
            };
            combo.append(Some(&model.id), &label);
        }
    }
    if !selected_found && !selected_model.is_empty() {
        combo.append(
            Some(selected_model),
            &format!("{selected_model} (saved/custom)"),
        );
    }
    let _ = combo.set_active_id(Some(if selected_model.is_empty() {
        CLOUD_MODEL_DEFAULT_ID
    } else {
        selected_model
    }));
    if combo.active_id().is_none() {
        let _ = combo.set_active_id(Some(CLOUD_MODEL_DEFAULT_ID));
    }
}

fn cloud_key_status_text(
    cfg: &config::CloudConfig,
    provider: &str,
    env_names: &[String],
) -> String {
    if let Some(masked) = cfg.masked_key(provider) {
        return format!("Saved: {masked}");
    }
    if let Some(name) = env_names.iter().find(|name| {
        std::env::var(name.as_str())
            .map(|value| !value.trim().is_empty())
            .unwrap_or(false)
    }) {
        return format!("Using env var {name} (no key saved)");
    }
    "Not saved".to_string()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SettingsTab {
    General,
    CloudAi,
    Tools,
}

impl SettingsTab {
    fn name(self) -> &'static str {
        match self {
            SettingsTab::General => "general",
            SettingsTab::CloudAi => "cloud",
            SettingsTab::Tools => "tools",
        }
    }
    fn label(self) -> &'static str {
        match self {
            SettingsTab::General => "General",
            SettingsTab::CloudAi => "Cloud AI",
            SettingsTab::Tools => "Tools",
        }
    }
}

/// Modal picker for any models.dev provider (searchable). Saves the key,
/// enables cloud AI, selects the provider, and calls `on_added` so the main
/// settings list refreshes without reopening the dialog.
#[allow(deprecated)]
fn show_add_provider_dialog(
    parent: &Window,
    catalog: Rc<RefCell<cloud::Catalog>>,
    on_added: Rc<dyn Fn()>,
) {
    let dialog = Window::builder()
        .title("Add cloud provider")
        .transient_for(parent)
        .modal(true)
        .decorated(false)
        .default_width(620)
        .default_height(560)
        .resizable(true)
        .build();
    dialog.add_css_class("lfm-root");
    DIALOG_COUNT.fetch_add(1, Ordering::SeqCst);
    {
        let parent = parent.clone();
        dialog.connect_destroy(move |_| {
            let remaining = DIALOG_COUNT.fetch_sub(1, Ordering::SeqCst).saturating_sub(1);
            if remaining == 0 {
                let parent = parent.clone();
                glib::timeout_add_local_once(Duration::from_millis(100), move || {
                    if parent.is_visible() {
                        parent.present();
                    }
                });
            }
        });
    }
    let outer = GtkBox::new(Orientation::Vertical, 0);
    outer.set_margin_top(18);
    outer.set_margin_bottom(18);
    outer.set_margin_start(18);
    outer.set_margin_end(18);
    let card = GtkBox::new(Orientation::Vertical, 10);
    card.add_css_class("dialoginner");
    let title = Label::builder().label("Add a cloud provider").xalign(0.0).build();
    title.add_css_class("md-h2");
    card.append(&title);
    let note = Label::builder()
        .label("Pick any provider from models.dev, paste its API key, then Add. It will be selected in Cloud AI and you can choose its model.")
        .xalign(0.0)
        .wrap(true)
        .build();
    note.add_css_class("note");
    card.append(&note);
    let search = SearchEntry::new();
    search.set_placeholder_text(Some("Search providers (e.g. openrouter, groq, mistral, xai, kimi)…"));
    card.append(&search);
    let list = GtkBox::new(Orientation::Vertical, 2);
    let scroll = ScrolledWindow::builder()
        .hscrollbar_policy(PolicyType::Never)
        .vscrollbar_policy(PolicyType::Automatic)
        .min_content_height(220)
        .max_content_height(320)
        .propagate_natural_height(true)
        .child(&list)
        .build();
    card.append(&scroll);
    let selected_entry = Entry::new();
    selected_entry.set_placeholder_text(Some("Selected provider id"));
    card.append(&selected_entry);
    let key_row = GtkBox::new(Orientation::Horizontal, 8);
    let key_entry = Entry::new();
    key_entry.set_visibility(false);
    key_entry.set_hexpand(true);
    key_entry.set_placeholder_text(Some("API key"));
    let add_btn = Button::with_label("Add provider");
    add_btn.add_css_class("suggested-action");
    key_row.append(&key_entry);
    key_row.append(&add_btn);
    card.append(&key_row);
    let status = Label::builder().label("").xalign(0.0).wrap(true).build();
    status.add_css_class("note");
    card.append(&status);
    let buttons = GtkBox::new(Orientation::Horizontal, 8);
    buttons.set_halign(Align::End);
    let cancel = Button::with_label("Close");
    buttons.append(&cancel);
    card.append(&buttons);
    outer.append(&card);
    dialog.set_child(Some(&outer));

    let rebuild: Rc<dyn Fn(&str)> = {
        let list = list.clone();
        let selected_entry = selected_entry.clone();
        let status = status.clone();
        let catalog = catalog.clone();
        Rc::new(move |query: &str| {
            while let Some(child) = list.first_child() {
                list.remove(&child);
            }
            let q = query.trim().to_ascii_lowercase();
            let catalog_borrow = catalog.borrow();
            let mut shown = 0;
            for provider in catalog_borrow.all_providers() {
                if !q.is_empty()
                    && !provider.name.to_ascii_lowercase().contains(&q)
                    && !provider.id.to_ascii_lowercase().contains(&q)
                {
                    continue;
                }
                let label = format!("{}  ·  {} ({} models)", provider.name, provider.id, provider.models.len());
                let btn = Button::builder().label(&label).halign(Align::Fill).build();
                btn.add_css_class("provider-row-btn");
                let provider_id = provider.id.clone();
                let selected_entry = selected_entry.clone();
                let status = status.clone();
                btn.connect_clicked(move |_| {
                    selected_entry.set_text(&provider_id);
                    status.set_label(&format!("Selected {provider_id}. Paste its API key and click Add provider."));
                });
                list.append(&btn);
                shown += 1;
                if shown >= 250 {
                    break;
                }
            }
            if shown == 0 {
                let none = Label::builder().label("No matching provider").xalign(0.0).build();
                none.add_css_class("note");
                list.append(&none);
            }
        })
    };
    rebuild("");
    {
        let rebuild = rebuild.clone();
        search.connect_search_changed(move |entry| rebuild(&entry.text()));
    }
    {
        let dialog = dialog.clone();
        cancel.connect_clicked(move |_| dialog.close());
    }
    {
        let dialog = dialog.clone();
        let selected_entry = selected_entry.clone();
        let key_entry = key_entry.clone();
        let status = status.clone();
        let catalog = catalog.clone();
        let on_added = on_added.clone();
        add_btn.connect_clicked(move |_| {
            let provider_id = selected_entry.text().trim().to_string();
            let key = key_entry.text().trim().to_string();
            if provider_id.is_empty() || provider_id.eq_ignore_ascii_case("auto") {
                status.set_label("Pick a provider from the list first.");
                return;
            }
            if !cloud::is_valid_api_key(&key) {
                status.set_label("API keys must be non-empty printable ASCII without spaces or newlines.");
                return;
            }
            let mut settings = load_settings();
            settings.cloud_ai.set_api_key(&provider_id, &key);
            settings.cloud_ai.enabled = true;
            settings.cloud_ai.provider = provider_id.clone();
            settings.cloud_ai.model.clear();
            save_settings(&settings);
            on_added();
            dialog.close();
        });
    }
    let keys = EventControllerKey::new();
    let dialog_for_key = dialog.clone();
    keys.connect_key_pressed(move |_, keyval, _, _| {
        if keyval == gtk::gdk::Key::Escape {
            dialog_for_key.close();
            glib::Propagation::Stop
        } else {
            glib::Propagation::Proceed
        }
    });
    dialog.add_controller(keys);
    dialog.present();
}

/// Settings dialog opened by `/settings`, `/keys`, `/cloud`, or the
/// companion's Settings button. Uses a left-hand tab rail + stack so more
/// options fit without one long scroll.
#[allow(deprecated)] // GtkComboBoxText is deprecated in GTK 4.10 but still supported.
fn show_settings_dialog(parent: &ApplicationWindow, initial_tab: SettingsTab) {
    let cfg = load_settings();
    let catalog = Rc::new(RefCell::new(cloud::load_catalog()));
    let dialog = Window::builder()
        .title("LFM3 Settings")
        .transient_for(parent)
        .modal(true)
        .decorated(false)
        .default_width(900)
        .default_height(640)
        .resizable(true)
        .build();
    dialog.add_css_class("lfm-root");
    DIALOG_COUNT.fetch_add(1, Ordering::SeqCst);
    {
        let parent = parent.clone();
        dialog.connect_destroy(move |_| {
            let remaining = DIALOG_COUNT.fetch_sub(1, Ordering::SeqCst).saturating_sub(1);
            if remaining == 0 {
                let parent = parent.clone();
                glib::timeout_add_local_once(Duration::from_millis(120), move || {
                    if parent.is_visible() {
                        parent.present();
                        focus_x11_window(&parent);
                    }
                });
            }
        });
    }

    let outer = GtkBox::new(Orientation::Vertical, 0);
    outer.set_margin_top(18);
    outer.set_margin_bottom(18);
    outer.set_margin_start(18);
    outer.set_margin_end(18);

    let card = GtkBox::new(Orientation::Vertical, 12);
    card.add_css_class("dialoginner");
    card.set_vexpand(true);

    let header = GtkBox::new(Orientation::Vertical, 3);
    let title = Label::builder().label("Settings").xalign(0.0).build();
    title.add_css_class("md-h2");
    header.append(&title);
    let config_note = Label::builder()
        .label(format!(
            "Saved to {} (chmod 600 when keys are stored). API keys are shown masked and never logged.",
            config::config_path().display()
        ))
        .xalign(0.0)
        .wrap(true)
        .selectable(true)
        .build();
    config_note.add_css_class("note");
    header.append(&config_note);
    card.append(&header);

    let body = GtkBox::new(Orientation::Horizontal, 16);
    body.set_vexpand(true);
    body.set_hexpand(true);

    let sidebar = GtkBox::new(Orientation::Vertical, 4);
    sidebar.add_css_class("settings-sidebar");
    sidebar.set_valign(Align::Start);
    sidebar.set_size_request(150, -1);
    let stack = gtk::Stack::builder()
        .transition_type(gtk::StackTransitionType::Crossfade)
        .transition_duration(140)
        .vexpand(true)
        .hexpand(true)
        .build();

    let form_error = Label::new(None);
    form_error.add_css_class("error");
    form_error.set_wrap(true);
    form_error.set_xalign(0.0);
    form_error.set_visible(false);

    // ----- General tab -----
    let general_page = GtkBox::new(Orientation::Vertical, 10);
    general_page.add_css_class("settings-page");
    let general_title = Label::builder().label("General").xalign(0.0).build();
    general_title.add_css_class("md-h2");
    general_page.append(&general_title);
    let pin_check = gtk::CheckButton::with_label("Keep overlay pinned in foreground (Ctrl+P)");
    pin_check.set_active(cfg.keep_foreground);
    general_page.append(&pin_check);
    let allow_all_check = gtk::CheckButton::with_label(
        "Allow shell commands without confirmation (Ctrl+Shift+A)",
    );
    allow_all_check.set_active(cfg.allow_all_commands);
    general_page.append(&allow_all_check);
    let general_note = Label::builder()
        .label("Slash commands: /settings, /keys, /cloud, /clear, /apps, /ai, /pin, /allow, /help, /quit. Type / in the input bar to enter command mode; Backspace on an empty command exits it. Up/Down recall previous conversations; Ctrl+M opens the companion window.")
        .xalign(0.0)
        .wrap(true)
        .selectable(true)
        .build();
    general_note.add_css_class("note");
    general_page.append(&general_note);
    let general_scroll = ScrolledWindow::builder()
        .hscrollbar_policy(PolicyType::Never)
        .vscrollbar_policy(PolicyType::Automatic)
        .vexpand(true)
        .hexpand(true)
        .child(&general_page)
        .build();
    stack.add_named(&general_scroll, Some(SettingsTab::General.name()));

    // ----- Cloud AI & provider keys tab -----
    let cloud_page = GtkBox::new(Orientation::Vertical, 12);
    cloud_page.add_css_class("settings-page");
    let cloud_title = Label::builder().label("Cloud AI").xalign(0.0).build();
    cloud_title.add_css_class("md-h2");
    cloud_page.append(&cloud_title);

    let cloud_intro = Label::builder()
        .label("Use a cloud model when online. Offline, or if the provider fails, LFM3 quietly falls back to the local model. Saved keys live only in config.json (chmod 600), are shown masked, and are never logged.")
        .xalign(0.0)
        .wrap(true)
        .build();
    cloud_intro.add_css_class("note");
    cloud_page.append(&cloud_intro);

    let cloud_check = gtk::CheckButton::with_label("Use cloud AI when online");
    cloud_check.set_active(cfg.cloud_ai.enabled);
    cloud_page.append(&cloud_check);

    let configured_provider = {
        let provider = cfg.cloud_ai.provider.trim();
        if provider.is_empty() { "auto".to_string() } else { provider.to_string() }
    };

    let provider_row = GtkBox::new(Orientation::Horizontal, 10);
    let provider_label = Label::builder()
        .label("Default provider")
        .xalign(0.0)
        .width_chars(15)
        .build();
    let provider_combo = ComboBoxText::new();
    provider_combo.set_hexpand(true);
    populate_cloud_providers(&provider_combo, &cfg.cloud_ai, &catalog.borrow(), &configured_provider);
    provider_row.append(&provider_label);
    provider_row.append(&provider_combo);
    cloud_page.append(&provider_row);

    let model_row = GtkBox::new(Orientation::Horizontal, 10);
    let model_label = Label::builder()
        .label("Default model")
        .xalign(0.0)
        .width_chars(15)
        .build();
    let model_combo = ComboBoxText::new();
    model_combo.set_hexpand(true);
    populate_cloud_models(&model_combo, &configured_provider, &catalog.borrow(), &cfg.cloud_ai.model);
    model_row.append(&model_label);
    model_row.append(&model_combo);
    cloud_page.append(&model_row);

    {
        let catalog = catalog.clone();
        let model_combo = model_combo.clone();
        provider_combo.connect_changed(move |combo| {
            let provider_id = combo.active_id().map(|id| id.to_string()).unwrap_or_else(|| "auto".to_string());
            populate_cloud_models(&model_combo, &provider_id, &catalog.borrow(), "");
        });
    }

    // Refresh the "Default provider" list while preserving the current
    // selection (or using `preferred` when supplied by add/save/clear actions).
    let refresh_default_selector: Rc<dyn Fn(Option<String>)> = {
        let provider_combo = provider_combo.clone();
        let model_combo = model_combo.clone();
        let catalog = catalog.clone();
        Rc::new(move |preferred: Option<String>| {
            let selected = preferred
                .or_else(|| provider_combo.active_id().map(|id| id.to_string()))
                .filter(|id| !id.trim().is_empty())
                .unwrap_or_else(|| "auto".to_string());
            let settings = load_settings();
            let catalog_borrow = catalog.borrow();
            populate_cloud_providers(&provider_combo, &settings.cloud_ai, &catalog_borrow, &selected);
            let actual = provider_combo
                .active_id()
                .map(|id| id.to_string())
                .unwrap_or_else(|| "auto".to_string());
            let model_selected = if actual == selected {
                model_combo
                    .active_id()
                    .map(|id| id.to_string())
                    .filter(|id| id != CLOUD_MODEL_DEFAULT_ID)
                    .unwrap_or_default()
            } else {
                String::new()
            };
            populate_cloud_models(&model_combo, &actual, &catalog_borrow, &model_selected);
        })
    };

    let keys_title = Label::builder().label("Providers & API keys").xalign(0.0).build();
    keys_title.add_css_class("md-h3");
    cloud_page.append(&keys_title);

    // Rebuildable provider cards (saved or selected providers only).
    let provider_rows_box = GtkBox::new(Orientation::Vertical, 8);
    cloud_page.append(&provider_rows_box);
    let rebuild_provider_rows_cell: Rc<RefCell<Option<Rc<dyn Fn()>>>> =
        Rc::new(RefCell::new(None));
    let rebuild_provider_rows: Rc<dyn Fn()> = {
        let provider_rows_box = provider_rows_box.clone();
        let catalog = catalog.clone();
        let refresh_default_selector = refresh_default_selector.clone();
        let rebuild_cell = rebuild_provider_rows_cell.clone();
        Rc::new(move || {
            while let Some(child) = provider_rows_box.first_child() {
                provider_rows_box.remove(&child);
            }
            let cfg_now = load_settings();
            let catalog_borrow = catalog.borrow();
            let ids = cloud_key_provider_ids(&cfg_now.cloud_ai, &catalog_borrow);
            for provider_id in ids {
                let provider_name = cloud_provider_label(&provider_id, &catalog_borrow);
                let env_names = catalog_borrow
                    .get(&provider_id)
                    .map(|p| p.env.clone())
                    .unwrap_or_default();
                let is_default = !cfg_now.cloud_ai.provider.trim().is_empty()
                    && !cfg_now.cloud_ai.provider.eq_ignore_ascii_case("auto")
                    && cfg_now.cloud_ai.provider == provider_id;
                let card = GtkBox::new(Orientation::Vertical, 5);
                card.add_css_class("provider-card");
                let top = GtkBox::new(Orientation::Horizontal, 8);
                let shown_name = if is_default {
                    format!("{provider_name}  ·  default")
                } else {
                    provider_name
                };
                let name = Label::builder().label(shown_name).xalign(0.0).hexpand(true).build();
                let status = Label::builder()
                    .label(cloud_key_status_text(&cfg_now.cloud_ai, &provider_id, &env_names))
                    .xalign(1.0)
                    .build();
                status.add_css_class("note");
                let clear_btn = Button::with_label("Clear");
                clear_btn.add_css_class("smallbtn");
                clear_btn.set_sensitive(cfg_now.cloud_ai.api_key(&provider_id).is_some());
                top.append(&name);
                top.append(&status);
                top.append(&clear_btn);
                card.append(&top);

                let entry_row = GtkBox::new(Orientation::Horizontal, 8);
                let entry = Entry::new();
                entry.set_visibility(false);
                entry.set_hexpand(true);
                entry.set_placeholder_text(Some("Paste API key to save or replace"));
                let save_btn = Button::with_label("Save key");
                save_btn.add_css_class("smallbtn");
                entry_row.append(&entry);
                entry_row.append(&save_btn);
                card.append(&entry_row);
                provider_rows_box.append(&card);

                {
                    let provider_id = provider_id.clone();
                    let entry = entry.clone();
                    let status = status.clone();
                    let env_names = env_names.clone();
                    let refresh_selector = refresh_default_selector.clone();
                    save_btn.connect_clicked(move |_| {
                        let key = entry.text().trim().to_string();
                        if !cloud::is_valid_api_key(&key) {
                            status.set_label("Invalid key (use printable ASCII, no spaces)");
                            return;
                        }
                        let mut settings = load_settings();
                        settings.cloud_ai.set_api_key(&provider_id, &key);
                        save_settings(&settings);
                        entry.set_text("");
                        status.set_label(&cloud_key_status_text(&settings.cloud_ai, &provider_id, &env_names));
                        refresh_selector(Some(provider_id.clone()));
                    });
                }
                {
                    let provider_id = provider_id.clone();
                    let entry = entry.clone();
                    let status = status.clone();
                    let clear_btn_for_click = clear_btn.clone();
                    let refresh_selector = refresh_default_selector.clone();
                    let rebuild_cell = rebuild_cell.clone();
                    clear_btn.connect_clicked(move |_| {
                        let mut settings = load_settings();
                        let was_default = settings.cloud_ai.provider == provider_id;
                        settings.cloud_ai.clear_api_key(&provider_id);
                        if was_default {
                            settings.cloud_ai.provider = "auto".to_string();
                            settings.cloud_ai.model.clear();
                        }
                        save_settings(&settings);
                        entry.set_text("");
                        status.set_label("Not saved");
                        clear_btn_for_click.set_sensitive(false);
                        let rebuild = rebuild_cell.borrow().clone();
                        if let Some(rebuild) = rebuild {
                            rebuild();
                        }
                        refresh_selector(if was_default {
                            Some("auto".to_string())
                        } else {
                            None
                        });
                    });
                }
            }
        })
    };
    *rebuild_provider_rows_cell.borrow_mut() = Some(rebuild_provider_rows.clone());
    rebuild_provider_rows();

    let add_row = GtkBox::new(Orientation::Horizontal, 8);
    let add_provider_btn = Button::with_label("Add provider…");
    add_provider_btn.add_css_class("suggested-action");
    add_row.append(&add_provider_btn);
    cloud_page.append(&add_row);
    {
        let parent_window = dialog.clone();
        let catalog = catalog.clone();
        let rebuild_provider_rows = rebuild_provider_rows.clone();
        let refresh_default_selector = refresh_default_selector.clone();
        let cloud_check_for_add = cloud_check.clone();
        add_provider_btn.connect_clicked(move |_| {
            let rebuild_provider_rows = rebuild_provider_rows.clone();
            let refresh_default_selector = refresh_default_selector.clone();
            let cloud_check_for_add = cloud_check_for_add.clone();
            show_add_provider_dialog(&parent_window, catalog.clone(), {
                Rc::new(move || {
                    cloud_check_for_add.set_active(true);
                    let provider_id = load_settings().cloud_ai.provider;
                    refresh_default_selector(Some(if provider_id.trim().is_empty() {
                        "auto".to_string()
                    } else {
                        provider_id
                    }));
                    rebuild_provider_rows();
                })
            });
        });
    }

    let exa_card = GtkBox::new(Orientation::Vertical, 5);
    exa_card.add_css_class("provider-card");
    let exa_top = GtkBox::new(Orientation::Horizontal, 8);
    let exa_title = Label::builder().label("Exa — web_search").xalign(0.0).hexpand(true).build();
    let exa_saved = !cfg.exa_api_key.trim().is_empty();
    let exa_status_text = if exa_saved {
        format!("Saved: {}", config::mask_api_key(&cfg.exa_api_key))
    } else if std::env::var_os("EXA_API_KEY").is_some() {
        "Using env var EXA_API_KEY".to_string()
    } else {
        "Not saved".to_string()
    };
    let exa_status_label = Label::builder().label(exa_status_text).xalign(1.0).build();
    exa_status_label.add_css_class("note");
    let exa_clear_button = Button::with_label("Clear");
    exa_clear_button.add_css_class("smallbtn");
    exa_clear_button.set_sensitive(exa_saved);
    exa_top.append(&exa_title);
    exa_top.append(&exa_status_label);
    exa_top.append(&exa_clear_button);
    exa_card.append(&exa_top);
    let exa_row = GtkBox::new(Orientation::Horizontal, 8);
    let exa_entry = Entry::new();
    exa_entry.set_visibility(false);
    exa_entry.set_hexpand(true);
    exa_entry.set_placeholder_text(Some("Paste Exa API key to save or replace"));
    let exa_save_btn = Button::with_label("Save key");
    exa_save_btn.add_css_class("smallbtn");
    exa_row.append(&exa_entry);
    exa_row.append(&exa_save_btn);
    exa_card.append(&exa_row);
    cloud_page.append(&exa_card);
    {
        let exa_entry = exa_entry.clone();
        let exa_status_label = exa_status_label.clone();
        let exa_clear_button = exa_clear_button.clone();
        exa_save_btn.connect_clicked(move |_| {
            let key = exa_entry.text().trim().to_string();
            if !cloud::is_valid_api_key(&key) {
                exa_status_label.set_label("Invalid key (use printable ASCII, no spaces)");
                return;
            }
            let mut settings = load_settings();
            settings.exa_api_key = key;
            save_settings(&settings);
            exa_entry.set_text("");
            exa_status_label.set_label(&format!(
                "Saved: {}",
                config::mask_api_key(&settings.exa_api_key)
            ));
            exa_clear_button.set_sensitive(true);
        });
    }
    {
        let exa_entry = exa_entry.clone();
        let exa_status_label = exa_status_label.clone();
        let exa_clear_btn = exa_clear_button.clone();
        exa_clear_button.connect_clicked(move |_| {
            let mut settings = load_settings();
            settings.exa_api_key.clear();
            save_settings(&settings);
            exa_entry.set_text("");
            exa_status_label.set_label(if std::env::var_os("EXA_API_KEY").is_some() {
                "Using env var EXA_API_KEY"
            } else {
                "Not saved"
            });
            exa_clear_btn.set_sensitive(false);
        });
    }

    let cloud_scroll = ScrolledWindow::builder()
        .hscrollbar_policy(PolicyType::Never)
        .vscrollbar_policy(PolicyType::Automatic)
        .vexpand(true)
        .hexpand(true)
        .child(&cloud_page)
        .build();
    stack.add_named(&cloud_scroll, Some(SettingsTab::CloudAi.name()));


    // ----- Tools tab -----
    let tools_page = GtkBox::new(Orientation::Vertical, 10);
    tools_page.add_css_class("settings-page");
    let tools_title = Label::builder().label("Tools").xalign(0.0).build();
    tools_title.add_css_class("md-h2");
    tools_page.append(&tools_title);

    let tools_list = GtkBox::new(Orientation::Vertical, 4);
    let mut tool_checks: Vec<(String, gtk::CheckButton)> = Vec::new();
    for (name, desc) in backend::tool_catalog() {
        let check = gtk::CheckButton::with_label(&format!("{name} — {desc}"));
        check.set_active(cfg.tool_enabled(&name));
        check.set_tooltip_text(Some(&format!("{name}: {desc}")));
        check.set_halign(Align::Start);
        tools_list.append(&check);
        tool_checks.push((name, check));
    }
    tools_page.append(&tools_list);
    let tools_note = Label::builder()
        .label("Unchecked tools are hidden from the model and refused by the app. Changes apply to the next question.")
        .xalign(0.0)
        .wrap(true)
        .build();
    tools_note.add_css_class("note");
    tools_page.append(&tools_note);
    let tools_scroll = ScrolledWindow::builder()
        .hscrollbar_policy(PolicyType::Never)
        .vscrollbar_policy(PolicyType::Automatic)
        .vexpand(true)
        .hexpand(true)
        .child(&tools_page)
        .build();
    stack.add_named(&tools_scroll, Some(SettingsTab::Tools.name()));

    // Left-hand tab rail (horizontal labels, stacked vertically).
    let tabs = [
        (SettingsTab::General, Button::with_label(SettingsTab::General.label())),
        (SettingsTab::CloudAi, Button::with_label(SettingsTab::CloudAi.label())),
        (SettingsTab::Tools, Button::with_label(SettingsTab::Tools.label())),
    ];
    for (_, button) in &tabs {
        button.add_css_class("settings-tab");
        button.set_halign(Align::Fill);
        sidebar.append(button);
    }
    let select_tab: Rc<dyn Fn(SettingsTab)> = {
        let stack = stack.clone();
        let buttons: Vec<(SettingsTab, Button)> = tabs
            .iter()
            .map(|(tab, button)| (*tab, button.clone()))
            .collect();
        Rc::new(move |tab: SettingsTab| {
            stack.set_visible_child_name(tab.name());
            for (button_tab, button) in &buttons {
                if *button_tab == tab {
                    button.add_css_class("active");
                } else {
                    button.remove_css_class("active");
                }
            }
        })
    };
    for (tab, button) in &tabs {
        let select_tab = select_tab.clone();
        let tab = *tab;
        button.connect_clicked(move |_| select_tab(tab));
    }
    select_tab(initial_tab);

    body.append(&sidebar);
    body.append(&stack);
    card.append(&body);
    card.append(&form_error);

    // Footer buttons
    let buttons = GtkBox::new(Orientation::Horizontal, 8);
    buttons.set_halign(Align::End);
    let cancel_button = Button::with_label("Cancel");
    let save_button = Button::with_label("Save");
    save_button.add_css_class("suggested-action");
    buttons.append(&cancel_button);
    buttons.append(&save_button);
    card.append(&buttons);

    outer.append(&card);
    dialog.set_child(Some(&outer));

    {
        let dialog = dialog.clone();
        cancel_button.connect_clicked(move |_| dialog.close());
    }
    {
        let dialog = dialog.clone();
        let tool_checks = tool_checks.clone();
        let cloud_check = cloud_check.clone();
        let provider_combo = provider_combo.clone();
        let model_combo = model_combo.clone();
        let pin_check = pin_check.clone();
        let allow_all_check = allow_all_check.clone();
        save_button.connect_clicked(move |_| {
            let mut settings = load_settings();
            settings.keep_foreground = pin_check.is_active();
            settings.allow_all_commands = allow_all_check.is_active();
            settings.disabled_tools = tool_checks
                .iter()
                .filter(|(_, check)| !check.is_active())
                .map(|(name, _)| name.clone())
                .collect();
            settings.cloud_ai.enabled = cloud_check.is_active();
            let provider = provider_combo
                .active_id()
                .map(|id| id.to_string())
                .filter(|id| !id.trim().is_empty())
                .unwrap_or_else(|| "auto".to_string());
            let model = if provider == "auto" {
                String::new()
            } else {
                model_combo
                    .active_id()
                    .map(|id| id.to_string())
                    .filter(|id| id != CLOUD_MODEL_DEFAULT_ID)
                    .unwrap_or_default()
            };
            settings.cloud_ai.provider = provider;
            settings.cloud_ai.model = model;
            save_settings(&settings);
            dialog.close();
        });
    }

    // Refresh the models.dev catalog in the background if stale.
    cloud::spawn_refresh_if_stale();
    if cloud::is_refreshing() {
        let catalog = catalog.clone();
        let provider_combo = provider_combo.clone();
        let model_combo = model_combo.clone();
        let cloud_cfg = cfg.cloud_ai.clone();
        glib::timeout_add_local(Duration::from_millis(250), move || {
            if cloud::is_refreshing() {
                return glib::ControlFlow::Continue;
            }
            let new_catalog = cloud::load_catalog();
            *catalog.borrow_mut() = new_catalog;
            let selected_provider = provider_combo
                .active_id()
                .map(|id| id.to_string())
                .unwrap_or_else(|| cloud_cfg.provider.clone());
            let selected_model = model_combo
                .active_id()
                .map(|id| id.to_string())
                .filter(|id| id != CLOUD_MODEL_DEFAULT_ID)
                .unwrap_or_default();
            {
                let catalog = catalog.borrow();
                populate_cloud_providers(
                    &provider_combo,
                    &cloud_cfg,
                    &catalog,
                    &selected_provider,
                );
            }
            let provider_now = provider_combo
                .active_id()
                .map(|id| id.to_string())
                .unwrap_or_else(|| "auto".to_string());
            let catalog = catalog.borrow();
            populate_cloud_models(&model_combo, &provider_now, &catalog, &selected_model);
            glib::ControlFlow::Break
        });
    }

    let keys = EventControllerKey::new();
    let dialog_for_key = dialog.clone();
    keys.connect_key_pressed(move |_, keyval, _, _| {
        if keyval == gtk::gdk::Key::Escape {
            dialog_for_key.close();
            glib::Propagation::Stop
        } else {
            glib::Propagation::Proceed
        }
    });
    dialog.add_controller(keys);

    dialog.present();
    set_x11_above(&dialog);
}

#[derive(Default)]
struct ChatState {
    history: Vec<Message>,
    busy: bool,
}

// ---------------------------------------------------------------------------
// Markdown -> GTK widgets
// ---------------------------------------------------------------------------

#[derive(Debug)]
enum MdBlock {
    Paragraph(String),
    Heading { level: u8, text: String },
    ListItem { indent: usize, marker: String, text: String },
    Code { lang: String, code: String },
    Rule,
}

struct ListState {
    ordered: bool,
    next: u64,
}

/// Marker + indentation for the next item of the innermost open list.
fn next_list_marker(list_stack: &mut [ListState]) -> (usize, String) {
    let indent = list_stack.len().saturating_sub(1);
    let marker = match list_stack.last_mut() {
        Some(state) if state.ordered => {
            let marker = format!("{}.", state.next);
            state.next += 1;
            marker
        }
        _ => "•".to_string(),
    };
    (indent, marker)
}

fn escape_markup(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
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

fn heading_number(level: HeadingLevel) -> u8 {
    match level {
        HeadingLevel::H1 => 1,
        HeadingLevel::H2 => 2,
        HeadingLevel::H3 => 3,
        HeadingLevel::H4 => 4,
        HeadingLevel::H5 => 5,
        HeadingLevel::H6 => 6,
    }
}

fn parse_markdown(md: &str) -> Vec<MdBlock> {
    let mut blocks = Vec::new();
    let mut inline = String::new();
    let mut in_code: Option<(String, String)> = None;
    let mut list_stack: Vec<ListState> = Vec::new();
    let mut item_stack: Vec<Option<String>> = Vec::new();
    let mut current_heading: u8 = 1;
    let mut link_stack: Vec<bool> = Vec::new();

    for event in Parser::new_ext(md, Options::ENABLE_STRIKETHROUGH) {
        match event {
            MdEvent::Start(tag) => match tag {
                Tag::Paragraph | Tag::BlockQuote(_) => inline.clear(),
                Tag::Heading { level, .. } => {
                    inline.clear();
                    current_heading = heading_number(level);
                }
                Tag::CodeBlock(kind) => {
                    let lang = match kind {
                        CodeBlockKind::Fenced(info) => info
                            .split_whitespace()
                            .next()
                            .unwrap_or("")
                            .to_string(),
                        CodeBlockKind::Indented => String::new(),
                    };
                    in_code = Some((lang, String::new()));
                }
                Tag::List(start) => {
                    // Tight list items can have inline text before a nested list.
                    if let Some(Some(top)) = item_stack.last_mut() {
                        let text = inline.trim();
                        if !text.is_empty() {
                            if !top.is_empty() {
                                top.push(' ');
                            }
                            top.push_str(text);
                        }
                    }
                    inline.clear();
                    // A parent item that contains a nested list must be emitted
                    // BEFORE the nested children (otherwise the children would
                    // render above their parent). Mark it as emitted so its
                    // closing TagEnd::Item does not emit it a second time.
                    if let Some(top) = item_stack.last_mut() {
                        if let Some(text) = top.take() {
                            let trimmed = text.trim();
                            if !trimmed.is_empty() {
                                let (indent, marker) = next_list_marker(&mut list_stack);
                                blocks.push(MdBlock::ListItem {
                                    indent,
                                    marker,
                                    text: trimmed.to_string(),
                                });
                            }
                        }
                    }
                    list_stack.push(ListState {
                        ordered: start.is_some(),
                        next: start.unwrap_or(1),
                    });
                }
                Tag::Item => {
                    // Flush any tight-list inline text into the previous item.
                    if let Some(Some(top)) = item_stack.last_mut() {
                        let text = inline.trim();
                        if !text.is_empty() {
                            if !top.is_empty() {
                                top.push(' ');
                            }
                            top.push_str(text);
                        }
                    }
                    inline.clear();
                    item_stack.push(Some(String::new()));
                }
                Tag::Emphasis => inline.push_str("<i>"),
                Tag::Strong => inline.push_str("<b>"),
                Tag::Strikethrough => inline.push_str("<s>"),
                Tag::Link { dest_url, .. } => {
                    let url = dest_url.as_ref();
                    if url.starts_with("http://") || url.starts_with("https://") {
                        inline.push_str(&format!("<a href=\"{}\">", escape_markup(url)));
                        link_stack.push(true);
                    } else {
                        link_stack.push(false);
                    }
                }
                _ => {}
            },
            MdEvent::End(tag) => match tag {
                TagEnd::Paragraph => {
                    let text = inline.trim().to_string();
                    inline.clear();
                    if let Some(Some(item)) = item_stack.last_mut() {
                        if !item.is_empty() && !text.is_empty() {
                            item.push(' ');
                        }
                        item.push_str(&text);
                    } else if !text.is_empty() {
                        blocks.push(MdBlock::Paragraph(text));
                    }
                }
                TagEnd::Heading(_) => {
                    let text = inline.trim().to_string();
                    inline.clear();
                    if !text.is_empty() {
                        blocks.push(MdBlock::Heading {
                            level: current_heading,
                            text,
                        });
                    }
                }
                TagEnd::CodeBlock => {
                    if let Some((lang, code)) = in_code.take() {
                        blocks.push(MdBlock::Code {
                            lang,
                            code: code.trim_end_matches('\n').to_string(),
                        });
                    }
                }
                TagEnd::List(_) => {
                    list_stack.pop();
                }
                TagEnd::Item => {
                    // Tight list items have no Paragraph wrapper: their text is
                    // still in `inline` (or inside a code span), so merge it in.
                    // `None` means the item was already emitted when its nested
                    // list started.
                    match item_stack.pop() {
                        Some(Some(mut text)) => {
                            let trailing = inline.trim();
                            if !trailing.is_empty() {
                                if !text.is_empty() {
                                    text.push(' ');
                                }
                                text.push_str(trailing);
                            }
                            inline.clear();
                            let (indent, marker) = next_list_marker(&mut list_stack);
                            blocks.push(MdBlock::ListItem {
                                indent,
                                marker,
                                text: text.trim().to_string(),
                            });
                        }
                        _ => {
                            inline.clear();
                        }
                    }
                }
                TagEnd::Emphasis => inline.push_str("</i>"),
                TagEnd::Strong => inline.push_str("</b>"),
                TagEnd::Strikethrough => inline.push_str("</s>"),
                TagEnd::Link => {
                    if link_stack.pop() == Some(true) {
                        inline.push_str("</a>");
                    }
                }
                _ => {}
            },
            MdEvent::Text(text) => {
                if let Some((_, code)) = in_code.as_mut() {
                    code.push_str(&text);
                } else {
                    inline.push_str(&escape_markup(&text));
                }
            }
            MdEvent::Code(code) => {
                inline.push_str("<tt>");
                inline.push_str(&escape_markup(&code));
                inline.push_str("</tt>");
            }
            MdEvent::Html(html) | MdEvent::InlineHtml(html) => {
                inline.push_str(&escape_markup(&html));
            }
            MdEvent::SoftBreak => inline.push(' '),
            MdEvent::HardBreak => inline.push('\n'),
            MdEvent::Rule => blocks.push(MdBlock::Rule),
            _ => {}
        }
    }
    if let Some((lang, code)) = in_code.take() {
        blocks.push(MdBlock::Code {
            lang,
            code: code.trim_end_matches('\n').to_string(),
        });
    }
    if !inline.trim().is_empty() {
        blocks.push(MdBlock::Paragraph(inline.trim().to_string()));
    }
    blocks
}

fn markup_label(markup: &str, classes: &[&str]) -> Label {
    let label = Label::new(None);
    label.set_use_markup(true);
    label.set_markup(markup);
    label.set_wrap(true);
    label.set_wrap_mode(pango::WrapMode::WordChar);
    label.set_selectable(true);
    label.set_xalign(0.0);
    label.set_halign(Align::Fill);
    label.set_hexpand(true);
    for class in classes {
        label.add_css_class(class);
    }
    label.connect_activate_link(|_, uri| {
        if uri.starts_with("http://") || uri.starts_with("https://") {
            let launcher = UriLauncher::new(uri);
            launcher.launch(None::<&Window>, None::<&gio::Cancellable>, |_| {});
        }
        glib::Propagation::Stop
    });
    label
}

fn is_shell_lang(lang: &str) -> bool {
    matches!(
        lang.to_ascii_lowercase().as_str(),
        "" | "bash" | "sh" | "shell" | "zsh" | "console" | "shellsession" | "terminal"
    )
}

/// Strip shell prompts like "$ " so the Run button executes clean commands.
fn clean_command_for_run(code: &str) -> String {
    code.lines()
        .map(|line| {
            let trimmed = line.trim_start();
            if let Some(rest) = trimmed.strip_prefix("$ ") {
                rest.to_string()
            } else if let Some(rest) = trimmed.strip_prefix("> ") {
                rest.to_string()
            } else {
                line.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string()
}

fn code_block_widget(lang: &str, code: &str, parent: &ApplicationWindow) -> GtkBox {
    let wrapper = GtkBox::new(Orientation::Vertical, 0);
    wrapper.add_css_class("codeblock");

    let header = GtkBox::new(Orientation::Horizontal, 6);
    header.add_css_class("codehead");
    let lang_label = Label::builder()
        .label(if lang.is_empty() { "code" } else { lang })
        .halign(Align::Start)
        .hexpand(true)
        .build();
    lang_label.add_css_class("codelang");
    header.append(&lang_label);

    let copy_button = Button::builder().label("Copy").build();
    copy_button.add_css_class("flat");
    copy_button.add_css_class("smallbtn");
    {
        let code = code.to_string();
        copy_button.connect_clicked(move |button| {
            if let Some(display) = gtk::gdk::Display::default() {
                display.clipboard().set_text(&code);
                button.set_label("Copied");
                let button = button.clone();
                glib::timeout_add_local_once(Duration::from_millis(1200), move || {
                    button.set_label("Copy");
                });
            }
        });
    }
    header.append(&copy_button);

    if is_shell_lang(lang) && !code.trim().is_empty() {
        let run_button = Button::builder().label("Run…").build();
        run_button.add_css_class("smallbtn");
        run_button.add_css_class("runbtn");
        let command = clean_command_for_run(code);
        let parent = parent.clone();
        run_button.connect_clicked(move |_| {
            if !command.is_empty() {
                let auto_run = load_settings().allow_all_commands;
                show_run_dialog(&parent, &command, auto_run);
            }
        });
        header.append(&run_button);
    }
    wrapper.append(&header);

    let code_label = Label::builder()
        .label(code)
        .wrap(false)
        .selectable(true)
        .xalign(0.0)
        .halign(Align::Start)
        .build();
    code_label.add_css_class("codetext");
    let code_scroll = ScrolledWindow::builder()
        .hscrollbar_policy(PolicyType::Automatic)
        .vscrollbar_policy(PolicyType::Never)
        .child(&code_label)
        .build();
    code_scroll.add_css_class("codescroll");
    wrapper.append(&code_scroll);
    wrapper
}

fn render_markdown_into(container: &GtkBox, markdown: &str, parent: &ApplicationWindow) {
    for block in parse_markdown(markdown) {
        match block {
            MdBlock::Paragraph(markup) => {
                container.append(&markup_label(&markup, &["md-p"]));
            }
            MdBlock::Heading { level, text } => {
                let class = match level {
                    1 => "md-h1",
                    2 => "md-h2",
                    3 => "md-h3",
                    _ => "md-h3",
                };
                container.append(&markup_label(&text, &[class]));
            }
            MdBlock::ListItem {
                indent,
                marker,
                text,
            } => {
                let markup = format!("<b>{}</b> {}", escape_markup(&marker), text);
                let label = markup_label(&markup, &["md-li"]);
                label.set_margin_start(4 + (indent.min(4) as i32) * 16);
                container.append(&label);
            }
            MdBlock::Code { lang, code } => {
                container.append(&code_block_widget(&lang, &code, parent));
            }
            MdBlock::Rule => {
                let separator = Separator::new(Orientation::Horizontal);
                separator.add_css_class("md-rule");
                container.append(&separator);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Explicit, user-confirmed command execution
// ---------------------------------------------------------------------------

struct RunOutcome {
    code: Option<i32>,
    output: String,
    timed_out: bool,
}

impl RunOutcome {
    fn status_line(&self) -> String {
        if self.timed_out {
            "Timed out after 30 s".to_string()
        } else {
            match self.code {
                Some(0) => "Success (exit code 0)".to_string(),
                Some(code) => format!("Finished with exit code {code}"),
                None => "Terminated by a signal".to_string(),
            }
        }
    }
}

fn truncate_output(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        text.to_string()
    } else {
        let tail: String = text
            .chars()
            .rev()
            .take(max_chars)
            .collect::<String>()
            .chars()
            .rev()
            .collect();
        format!("...[output truncated; showing last {max_chars} characters]\n{tail}")
    }
}

fn execute_shell_command(command: &str) -> RunOutcome {
    let home = config::home_dir();
    let result = Command::new("timeout")
        .arg("30s")
        .arg("bash")
        .arg("-lc")
        .arg(command)
        .current_dir(home)
        .stdin(Stdio::null())
        .output();
    match result {
        Ok(output) => {
            let code = output.status.code();
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            let mut combined = String::new();
            if !stdout.trim().is_empty() {
                combined.push_str(&stdout);
            }
            if !stderr.trim().is_empty() {
                if !combined.is_empty() && !combined.ends_with('\n') {
                    combined.push('\n');
                }
                combined.push_str(&stderr);
            }
            let timed_out = code == Some(124);
            RunOutcome {
                code,
                output: truncate_output(combined.trim_end(), 6000),
                timed_out,
            }
        }
        Err(e) => RunOutcome {
            code: None,
            output: format!("Failed to start command: {e}"),
            timed_out: false,
        },
    }
}

/// Confirmation + result dialog. Normally a user click on "Run" executes the
/// command; in "allow all" mode (`auto_run`) clicking the code block's Run…
/// button starts the command right away and the dialog only shows its output.
/// The model can never trigger this.
fn show_run_dialog(parent: &ApplicationWindow, command: &str, auto_run: bool) {
    let dialog = Window::builder()
        .title(if auto_run {
            "Running command"
        } else {
            "Run command?"
        })
        .transient_for(parent)
        .modal(true)
        .decorated(false)
        .default_width(600)
        .resizable(true)
        .build();
    dialog.add_css_class("lfm-root");
    DIALOG_COUNT.fetch_add(1, Ordering::SeqCst);
    {
        let parent = parent.clone();
        dialog.connect_destroy(move |_| {
            let remaining = DIALOG_COUNT.fetch_sub(1, Ordering::SeqCst).saturating_sub(1);
            if remaining == 0 {
                let parent = parent.clone();
                // Let the WM finish destroying the dialog first, then give focus back.
                glib::timeout_add_local_once(Duration::from_millis(120), move || {
                    if parent.is_visible() {
                        parent.present();
                        focus_x11_window(&parent);
                    }
                });
            }
        });
    }

    let outer = GtkBox::new(Orientation::Vertical, 0);
    outer.set_margin_top(36);
    outer.set_margin_bottom(36);
    outer.set_margin_start(36);
    outer.set_margin_end(36);

    let card = GtkBox::new(Orientation::Vertical, 10);
    card.add_css_class("dialoginner");

    let title = Label::builder()
        .label(if auto_run {
            "Running command…"
        } else {
            "Run this command?"
        })
        .xalign(0.0)
        .build();
    title.add_css_class("md-h2");
    card.append(&title);

    let preview = GtkBox::new(Orientation::Vertical, 0);
    preview.add_css_class("runpreview");
    let preview_label = Label::builder()
        .label(command)
        .wrap(true)
        .wrap_mode(pango::WrapMode::Char)
        .selectable(true)
        .xalign(0.0)
        .build();
    preview_label.add_css_class("codetext");
    preview.append(&preview_label);
    card.append(&preview);

    let warning = Label::builder()
        .label(
            "This runs in a non-interactive shell as your user with a 30 s timeout. \
Commands that need a terminal, sudo, or confirmation may fail. The AI did not run this — you are.",
        )
        .wrap(true)
        .xalign(0.0)
        .build();
    warning.add_css_class("runwarn");
    card.append(&warning);

    let status_label = Label::builder().xalign(0.0).wrap(true).build();
    status_label.add_css_class("note");
    status_label.set_visible(false);
    card.append(&status_label);

    let output_label = Label::builder()
        .wrap(true)
        .wrap_mode(pango::WrapMode::WordChar)
        .selectable(true)
        .xalign(0.0)
        .build();
    output_label.add_css_class("codetext");
    let output_scroll = ScrolledWindow::builder()
        .hscrollbar_policy(PolicyType::Never)
        .vscrollbar_policy(PolicyType::Automatic)
        .max_content_height(260)
        .propagate_natural_height(true)
        .child(&output_label)
        .build();
    output_scroll.add_css_class("runoutput");
    output_scroll.set_visible(false);
    card.append(&output_scroll);

    let buttons = GtkBox::new(Orientation::Horizontal, 8);
    buttons.set_halign(Align::End);
    let cancel_button = Button::with_label("Cancel");
    let run_button = Button::with_label("Run");
    run_button.add_css_class("destructive-action");
    buttons.append(&cancel_button);
    buttons.append(&run_button);
    card.append(&buttons);

    outer.append(&card);
    dialog.set_child(Some(&outer));

    {
        let dialog = dialog.clone();
        cancel_button.connect_clicked(move |_| dialog.close());
    }

    let start_run: Rc<dyn Fn()> = {
        let run_for_click = run_button.clone();
        let cancel_button = cancel_button.clone();
        let status_label = status_label.clone();
        let output_label = output_label.clone();
        let output_scroll = output_scroll.clone();
        let command = command.to_string();
        Rc::new(move || {
            run_for_click.set_sensitive(false);
            cancel_button.set_label("Close");
            status_label.set_label("Running…");
            status_label.set_visible(true);
            let command_for_thread = command.clone();
            let (tx, rx) = async_channel::bounded::<RunOutcome>(1);
            std::thread::spawn(move || {
                let outcome = execute_shell_command(&command_for_thread);
                let _ = tx.send_blocking(outcome);
            });
            let status_label = status_label.clone();
            let output_label = output_label.clone();
            let output_scroll = output_scroll.clone();
            let run_button = run_for_click.clone();
            let _ = glib::spawn_future_local(async move {
                if let Ok(outcome) = rx.recv().await {
                    status_label.set_label(&outcome.status_line());
                    let text = if outcome.output.trim().is_empty() {
                        "(no output)".to_string()
                    } else {
                        outcome.output
                    };
                    output_label.set_label(&text);
                    output_scroll.set_visible(true);
                    run_button.set_visible(false);
                }
            });
        })
    };
    {
        let start_run = start_run.clone();
        run_button.connect_clicked(move |_| start_run());
    }
    if auto_run {
        start_run();
    }

    dialog.present();
    set_x11_above(&dialog);
}

/// Show a local HTML search-results report (from the Exa `web_search` tool)
/// in a WebKit window. The overlay stays open while the viewer exists (via
/// DIALOG_COUNT) and gets focus back when the viewer is closed.
fn show_search_report(app: &Application, overlay: &ApplicationWindow, path: &str) {
    let html = match fs::read_to_string(path) {
        Ok(html) => html,
        Err(err) => {
            eprintln!("Could not read search report {path}: {err}");
            return;
        }
    };
    let window = Window::builder()
        .application(app)
        .title("LFM3 Web Results")
        .default_width(980)
        .default_height(720)
        .build();
    let webview = webkit6::WebView::new();
    if let Some(settings) = WebViewExt::settings(&webview) {
        settings.set_enable_javascript(false);
    }
    webview.load_html(&html, None);
    window.set_child(Some(&webview));
    DIALOG_COUNT.fetch_add(1, Ordering::SeqCst);
    let cleaned_up = Rc::new(Cell::new(false));
    let cleanup: Rc<dyn Fn()> = {
        let overlay = overlay.clone();
        let cleaned_up = cleaned_up.clone();
        Rc::new(move || {
            if cleaned_up.replace(true) {
                return;
            }
            DIALOG_COUNT.fetch_sub(1, Ordering::SeqCst);
            let overlay = overlay.clone();
            glib::timeout_add_local_once(Duration::from_millis(120), move || {
                overlay.set_visible(true);
                overlay.present();
                focus_x11_window(&overlay);
            });
        })
    };
    {
        let cleanup = cleanup.clone();
        window.connect_close_request(move |_| {
            cleanup();
            glib::Propagation::Proceed
        });
    }
    window.connect_destroy(move |_| cleanup());
    let keys = EventControllerKey::new();
    let window_for_key = window.clone();
    keys.connect_key_pressed(move |_, keyval, _, _| {
        if keyval == gtk::gdk::Key::Escape {
            window_for_key.close();
            glib::Propagation::Stop
        } else {
            glib::Propagation::Proceed
        }
    });
    window.add_controller(keys);
    // Hide the transparent full-screen overlay while the results window is
    // open so it cannot sit on top of / intercept clicks on the HTML page.
    if overlay.is_visible() {
        overlay.set_visible(false);
    }
    window.present();
    set_x11_above(&window);
}

// ---------------------------------------------------------------------------
// X11 window helpers
// ---------------------------------------------------------------------------

/// Re-activate and focus the overlay window after a modal dialog closes.
fn focus_x11_window<W: IsA<Window>>(window: &W) {
    let window: &Window = window.upcast_ref();
    let Some(surface) = window.surface() else {
        return;
    };
    let Ok(x11_surface) = surface.downcast::<gdk4_x11::X11Surface>() else {
        return;
    };
    let xid = x11_surface.xid();
    let Ok((conn, screen_num)) = x11rb::connect(None) else {
        return;
    };
    let Some(screen) = conn.setup().roots.get(screen_num) else {
        return;
    };
    let _ = conn.set_input_focus(InputFocus::PARENT, xid as u32, x11rb::CURRENT_TIME);
    if let Ok(cookie) = conn.intern_atom(false, b"_NET_ACTIVE_WINDOW") {
        if let Ok(reply) = cookie.reply() {
            let event = ClientMessageEvent::new(32, xid as u32, reply.atom, [1, 0, 0, 0, 0]);
            let _ = conn.send_event(
                false,
                screen.root,
                EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
                event,
            );
        }
    }
    let _ = conn.flush();
}

/// Ask the window manager to keep a dialog above the always-on-top overlay.
fn set_x11_above(window: &Window) {
    let Some(surface) = window.surface() else {
        return;
    };
    let Ok(x11_surface) = surface.downcast::<gdk4_x11::X11Surface>() else {
        return;
    };
    let xid = x11_surface.xid() as u32;
    let Ok((conn, screen_num)) = x11rb::connect(None) else {
        return;
    };
    let Some(screen) = conn.setup().roots.get(screen_num) else {
        return;
    };
    let root = screen.root;
    let atom = |name: &[u8]| -> Option<u32> {
        conn.intern_atom(false, name)
            .ok()?
            .reply()
            .ok()
            .map(|reply| reply.atom)
    };
    if let (Some(state), Some(above)) = (atom(b"_NET_WM_STATE"), atom(b"_NET_WM_STATE_ABOVE")) {
        let event = ClientMessageEvent::new(32, xid, state, [1, above, 0, 1, 0]);
        let _ = conn.send_event(
            false,
            root,
            EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
            event,
        );
        let _ = conn.flush();
    }
}
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Apps,
    Ai,
}

#[derive(Clone)]
struct AppEntry {
    app: Option<gio::AppInfo>,
    id: String,
    name: String,
    subtitle: String,
}

fn resolve_app(entry: &AppEntry) -> Option<gio::AppInfo> {
    if let Some(app) = &entry.app {
        return Some(app.clone());
    }
    if entry.id.is_empty() {
        return None;
    }
    gio::AppInfo::all()
        .into_iter()
        .find(|app| app.id().as_deref() == Some(entry.id.as_str()))
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct CachedApp {
    id: String,
    name: String,
    subtitle: String,
}

fn app_cache_path() -> PathBuf {
    config::data_dir().join("apps-cache.json")
}

/// Load the persisted desktop-entry summary for instant app-list rendering.
/// Files/icons are resolved by id lazily through GDesktopAppInfo when needed.
fn load_cached_apps() -> Vec<AppEntry> {
    let Ok(text) = fs::read_to_string(app_cache_path()) else {
        return Vec::new();
    };
    let Ok(cached) = serde_json::from_str::<Vec<CachedApp>>(&text) else {
        return Vec::new();
    };
    cached
        .into_iter()
        .map(|entry| AppEntry {
            app: None,
            id: entry.id,
            name: entry.name,
            subtitle: entry.subtitle,
        })
        .collect()
}

fn save_cached_apps(apps: &[AppEntry]) {
    let cached: Vec<CachedApp> = apps
        .iter()
        .map(|entry| CachedApp {
            id: if entry.id.is_empty() {
                entry.app.as_ref().and_then(|app| app.id()).map(|s| s.to_string()).unwrap_or_default()
            } else {
                entry.id.clone()
            },
            name: entry.name.clone(),
            subtitle: entry.subtitle.clone(),
        })
        .collect();
    let Ok(dir) = app_cache_path().parent().map(PathBuf::from).ok_or(()) else {
        return;
    };
    if fs::create_dir_all(&dir).is_err() {
        return;
    }
    let Ok(json) = serde_json::to_string(&cached) else {
        return;
    };
    let tmp = dir.join(format!(".apps-cache.{}.tmp", std::process::id()));
    if fs::write(&tmp, json).is_ok() {
        let _ = fs::rename(&tmp, app_cache_path());
    }
}

fn load_apps() -> Vec<AppEntry> {
    let mut seen = std::collections::HashSet::new();
    let mut apps: Vec<AppEntry> = gio::AppInfo::all()
        .into_iter()
        .filter(|app| app.should_show())
        .filter_map(|app| {
            let name = app.name().to_string();
            if name.is_empty() || !seen.insert(name.to_lowercase()) {
                return None;
            }
            let subtitle = app
                .description()
                .map(|d| d.to_string())
                .unwrap_or_default();
            let id = app.id().map(|s| s.to_string()).unwrap_or_default();
            Some(AppEntry {
                app: Some(app),
                id,
                name,
                subtitle,
            })
        })
        .collect();
    apps.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    apps
}

/// fzf-style fuzzy subsequence score: characters of `needle` must appear in
/// order in `haystack`, with bonuses for consecutive runs and word starts.
fn fuzzy_score(haystack: &str, needle: &str) -> Option<i32> {
    if needle.is_empty() {
        return Some(0);
    }
    let hay: Vec<char> = haystack.chars().collect();
    let mut score = 0i32;
    let mut pos = 0usize;
    let mut prev: Option<usize> = None;
    for nc in needle.chars() {
        if nc.is_whitespace() {
            continue;
        }
        let mut found = None;
        let mut i = pos;
        while i < hay.len() {
            if hay[i] == nc {
                found = Some(i);
                break;
            }
            i += 1;
        }
        let idx = found?;
        score += 10;
        if let Some(p) = prev {
            if idx == p + 1 {
                score += 14;
            }
        }
        if idx == 0 || matches!(hay[idx - 1], ' ' | '-' | '_' | '(' | '.' | '/') {
            score += 12;
        }
        prev = Some(idx);
        pos = idx + 1;
    }
    Some(score)
}

fn filter_apps(apps: &[AppEntry], query: &str) -> Vec<AppEntry> {
    let q = query.to_lowercase();
    let tokens: Vec<&str> = q.split_whitespace().collect();
    if tokens.is_empty() {
        let mut all = apps.to_vec();
        all.truncate(30);
        return all;
    }
    let mut scored: Vec<(i32, usize, AppEntry)> = Vec::new();
    for entry in apps {
        let lname = entry.name.to_lowercase();
        let hay = format!("{lname} {}", entry.subtitle.to_lowercase());
        let mut total = 0i32;
        let mut ok = true;
        for token in &tokens {
            match fuzzy_score(&hay, token) {
                Some(score) => total += score,
                None => {
                    ok = false;
                    break;
                }
            }
        }
        if !ok {
            continue;
        }
        if lname.starts_with(&q) {
            total += 200;
        } else if lname.contains(&q) {
            total += 100;
        }
        scored.push((total, entry.name.len(), entry.clone()));
    }
    scored.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then(a.1.cmp(&b.1))
            .then_with(|| a.2.name.to_lowercase().cmp(&b.2.name.to_lowercase()))
    });
    scored.into_iter().take(30).map(|(_, _, e)| e).collect()
}

fn launch_app(app: &gio::AppInfo, window: &ApplicationWindow) {
    let files: &[gio::File] = &[];
    match app.launch(files, None::<&gio::AppLaunchContext>) {
        Ok(()) => {
            log_event("action", None, &format!("Opened app: {}", app.name()), None, None);
            window.close();
        }
        Err(err) => eprintln!("Failed to launch {}: {err}", app.name()),
    }
}

/// Launch the companion history/actions window as a separate process.
fn open_companion() {
    if let Ok(exe) = std::env::current_exe() {
        let _ = Command::new(exe).arg("--companion").spawn();
    }
}

#[allow(deprecated)]
/// Conversation ids ordered by most recent activity (newest first): every
/// `question` / `answer` event moves its conversation to the front.
fn conversation_ids_newest_first(events: &[LogEvent]) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    for ev in events {
        if ev.kind != "question" && ev.kind != "answer" {
            continue;
        }
        let Some(id) = ev.conversation.as_ref().filter(|id| !id.is_empty()) else {
            continue;
        };
        if let Some(pos) = ids.iter().position(|existing| existing == id) {
            ids.remove(pos);
        }
        ids.push(id.clone());
    }
    ids.reverse();
    ids
}

/// Resolve an Up/Down step through past conversations. `ids` is newest-first
/// and `current` is the displayed conversation (`None` = fresh blank
/// conversation). `older` is true for Up. Returns `None` when there is nowhere
/// to go, or `Some(None)` to move down to a fresh blank conversation.
fn history_step(ids: &[String], current: Option<&str>, older: bool) -> Option<Option<String>> {
    let current_index = current.and_then(|id| ids.iter().position(|existing| existing == id));
    match (current_index, older) {
        (Some(index), true) => ids.get(index + 1).cloned().map(Some),
        (Some(0), false) => Some(None),
        (Some(index), false) => Some(Some(ids[index - 1].clone())),
        (None, true) => ids.first().cloned().map(Some),
        (None, false) => None,
    }
}

/// Render a stored conversation into the transcript box and rebuild the model
/// history for follow-up questions (last 8 messages).
fn render_conversation_history(
    messages_box: &GtkBox,
    window: &ApplicationWindow,
    events: &[LogEvent],
    conv_id: &str,
) -> Vec<Message> {
    while let Some(child) = messages_box.first_child() {
        messages_box.remove(&child);
    }
    let mut history: Vec<Message> = Vec::new();
    let mut pending_question: Option<String> = None;
    for ev in events
        .iter()
        .filter(|ev| ev.conversation.as_deref() == Some(conv_id))
    {
        match ev.kind.as_str() {
            "question" => {
                pending_question = Some(ev.text.clone());
                let label = Label::builder()
                    .label(&ev.text)
                    .wrap(true)
                    .wrap_mode(pango::WrapMode::WordChar)
                    .selectable(true)
                    .xalign(0.0)
                    .halign(Align::Start)
                    .max_width_chars(78)
                    .build();
                label.add_css_class("user");
                messages_box.append(&label);
            }
            "answer" => {
                let answer_box = GtkBox::new(Orientation::Vertical, 4);
                render_markdown_into(&answer_box, &ev.text, window);
                messages_box.append(&answer_box);
                if let Some(note) = &ev.note {
                    let label = Label::builder()
                        .label(format!("↳ {note}"))
                        .xalign(0.0)
                        .wrap(true)
                        .selectable(true)
                        .build();
                    label.add_css_class("note");
                    messages_box.append(&label);
                }
                if let Some(question) = pending_question.take() {
                    history.push(Message::new("user", &question));
                    history.push(Message::new("assistant", &ev.text));
                }
            }
            _ => {}
        }
    }
    if history.len() > 8 {
        let excess = history.len() - 8;
        history.drain(0..excess);
    }
    history
}

fn scroll_to_widget(adj: &gtk::Adjustment, list: &GtkBox, row: &GtkBox) {
    let adj = adj.clone();
    let list = list.clone();
    let row = row.clone();
    glib::timeout_add_local_once(Duration::from_millis(20), move || {
        if let Some((_, y)) = row.translate_coordinates(&list, 0.0, 0.0) {
            let height = row.height() as f64;
            let current = adj.value();
            let page = adj.page_size();
            if y < current {
                adj.set_value(y);
            } else if y + height > current + page {
                adj.set_value((y + height - page).max(0.0));
            }
        }
    });
}

fn build_ui(
    app: &Application,
    start_hidden: bool,
    ipc_rx: async_channel::Receiver<IpcCommand>,
) -> ApplicationWindow {
    let provider = CssProvider::new();
    provider.load_from_bytes(&glib::Bytes::from_static(CSS.as_bytes()));
    if let Some(display) = gtk::gdk::Display::default() {
        // USER priority so our transparent-window rule wins over the desktop theme.
        gtk::style_context_add_provider_for_display(
            &display,
            &provider,
            gtk::STYLE_PROVIDER_PRIORITY_USER,
        );
    }

    // Transparent surface covering the whole work area; the panel is laid out
    // inside it with a fixed top offset so it lines up on every monitor size.
    let monitor = gtk::gdk::Display::default().and_then(|display| {
        display
            .monitors()
            .item(0)
            .and_then(|obj| obj.downcast::<gtk::gdk::Monitor>().ok())
    });
    let (win_w, win_h) = monitor
        .as_ref()
        .map(|m| {
            let geometry = m.geometry();
            (geometry.width(), geometry.height())
        })
        .unwrap_or((1366, 768));
    let panel_top_margin = ((win_h as f64) * PANEL_TOP_FRACTION) as i32;

    let window = ApplicationWindow::builder()
        .application(app)
        .title("LFM3 Ask")
        .decorated(false)
        .resizable(true)
        .default_width(win_w)
        .default_height(win_h)
        .build();
    // Resident overlay: closing/hiding the window keeps the process alive so
    // the next Super+Space summon is instant. Only explicit Quit destroys it.
    let quitting = Rc::new(Cell::new(false));
    {
        let window_for_close = window.clone();
        let quitting = quitting.clone();
        window.connect_close_request(move |_| {
            if quitting.get() {
                glib::Propagation::Proceed
            } else {
                window_for_close.set_visible(false);
                glib::Propagation::Stop
            }
        });
    }
    let layer_shell_active = {
        let window_ref: &gtk::Window = window.upcast_ref();
        layer_shell::configure_overlay(window_ref)
    };
    let native_wayland_fallback = !layer_shell_active
        && std::env::var_os("WAYLAND_DISPLAY").is_some()
        && std::env::var("GDK_BACKEND")
            .map(|backend| backend.split(':').any(|part| part == "wayland"))
            .unwrap_or(true);
    if std::env::var_os("LFM3_DEBUG_POS").is_some() {
        eprintln!(
            "position: layer-shell active={layer_shell_active} native-wayland-borderless={native_wayland_fallback}"
        );
    }
    window.add_css_class("lfm-root");
    let startup_settings = load_settings();
    let pinned = Rc::new(Cell::new(startup_settings.keep_foreground));
    let allow_all = Arc::new(AtomicBool::new(startup_settings.allow_all_commands));

    let overlay = Overlay::new();

    let backdrop = GtkBox::new(Orientation::Vertical, 0);
    backdrop.set_hexpand(true);
    backdrop.set_vexpand(true);
    backdrop.add_css_class("backdrop");
    overlay.set_child(Some(&backdrop));

    let click = GestureClick::new();
    {
        let window = window.clone();
        let pinned = pinned.clone();
        click.connect_pressed(move |_, _, _, _| {
            if !pinned.get() {
                window.close();
            }
        });
    }
    backdrop.add_controller(click);

    // Panel: input bar fixed near the top (~35% of screen height), with the
    // app list / AI transcript below it. 100% opaque bar and cards.
    let panel = GtkBox::new(Orientation::Vertical, 8);
    panel.set_halign(Align::Center);
    panel.set_valign(Align::Start);
    panel.set_margin_top(panel_top_margin);
    panel.set_size_request(PANEL_WIDTH, -1);

    // Applications card (launcher mode)
    let apps_list = GtkBox::new(Orientation::Vertical, 2);
    apps_list.add_css_class("messages");
    let apps_scrolled = ScrolledWindow::builder()
        .hscrollbar_policy(PolicyType::Never)
        .vscrollbar_policy(PolicyType::Automatic)
        .propagate_natural_height(true)
        .max_content_height(CONTENT_MAX_HEIGHT)
        .min_content_height(60)
        .child(&apps_list)
        .build();
    let apps_adj = apps_scrolled.vadjustment();
    let apps_card = GtkBox::new(Orientation::Vertical, 0);
    apps_card.add_css_class("card");
    apps_card.set_visible(false);
    apps_card.append(&apps_scrolled);

    // AI results card (hidden until the first question)
    let results_card = GtkBox::new(Orientation::Vertical, 0);
    results_card.add_css_class("card");
    results_card.set_visible(false);

    let messages_box = GtkBox::new(Orientation::Vertical, 8);
    messages_box.add_css_class("messages");
    let scrolled = ScrolledWindow::builder()
        .hscrollbar_policy(PolicyType::Never)
        .vscrollbar_policy(PolicyType::Automatic)
        .propagate_natural_height(true)
        .max_content_height(CONTENT_MAX_HEIGHT)
        .min_content_height(60)
        .child(&messages_box)
        .build();
    results_card.append(&scrolled);

    // Input bar: search icon, mode pill (Apps / AI), entry, speed readout.
    let bar = GtkBox::new(Orientation::Horizontal, 8);
    bar.add_css_class("bar");
    let icon = Image::from_icon_name("system-search-symbolic");
    icon.add_css_class("icon");
    bar.append(&icon);
    let mode_button = Button::builder().label("Apps").build();
    mode_button.add_css_class("modebtn");
    mode_button.set_valign(Align::Center);
    bar.append(&mode_button);
    let entry = Entry::builder()
        .placeholder_text("Search applications…  (Tab for AI)")
        .hexpand(true)
        .build();
    // Inline status overlay for live "LFM is ..." progress inside the input area.
    let entry_overlay = Overlay::new();
    entry_overlay.set_hexpand(true);
    entry_overlay.set_valign(Align::Center);
    entry_overlay.set_child(Some(&entry));
    let thinking_label = Label::builder()
        .label("")
        .xalign(0.0)
        .halign(Align::Start)
        .valign(Align::Center)
        .hexpand(true)
        .ellipsize(pango::EllipsizeMode::End)
        .build();
    thinking_label.add_css_class("thinking");
    thinking_label.set_margin_start(4);
    thinking_label.set_visible(false);
    entry_overlay.add_overlay(&thinking_label);
    bar.append(&entry_overlay);
    let pin_label = Label::builder().label("pinned").valign(Align::Center).build();
    pin_label.add_css_class("pin");
    pin_label.set_visible(pinned.get());
    bar.append(&pin_label);
    let allow_label = Label::builder().label("allow all").valign(Align::Center).build();
    allow_label.add_css_class("allow");
    allow_label.set_visible(allow_all.load(Ordering::SeqCst));
    bar.append(&allow_label);
    let speed_label = Label::builder().label("").valign(Align::Center).build();
    speed_label.add_css_class("speed");
    bar.append(&speed_label);

    // Slash-command list, shown directly below the input bar in command mode.
    let command_panel = GtkBox::new(Orientation::Vertical, 0);
    command_panel.add_css_class("command-card");
    let command_list = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::Single)
        .activate_on_single_click(true)
        .build();
    command_list.add_css_class("command-list");
    command_panel.append(&command_list);
    command_panel.set_visible(false);

    // Bar first (fixed at top), command suggestions and content cards below it.
    panel.append(&bar);
    panel.append(&command_panel);
    panel.append(&apps_card);
    panel.append(&results_card);

    overlay.add_overlay(&panel);
    window.set_child(Some(&overlay));

    // While pinned, restrict the X11 input region to the visible panel so
    // clicks outside pass through to other apps; otherwise take clicks anywhere
    // (outside clicks dismiss the overlay).
    let update_input_region: Rc<dyn Fn()> = {
        let window = window.clone();
        let panel = panel.clone();
        let pinned = pinned.clone();
        Rc::new(move || {
            if let Some(surface) = window.surface() {
                if pinned.get() {
                    if let Some(rect) = panel.compute_bounds(&window) {
                        let region = gtk::cairo::Region::create_rectangle(
                            &gtk::cairo::RectangleInt::new(
                                rect.x() as i32,
                                rect.y() as i32,
                                (rect.width() as i32).max(1),
                                (rect.height() as i32).max(1),
                            ),
                        );
                        surface.set_input_region(Some(&region));
                    }
                } else {
                    surface.set_input_region(None);
                }
            }
        })
    };
    let schedule_region_update: Rc<dyn Fn()> = {
        let update = update_input_region.clone();
        Rc::new(move || {
            let update = update.clone();
            glib::timeout_add_local_once(Duration::from_millis(80), move || update());
        })
    };

    // Toggle the persisted "allow all commands" setting and the bar badge.
    let toggle_allow_all: Rc<dyn Fn()> = {
        let allow_all = allow_all.clone();
        let allow_label = allow_label.clone();
        Rc::new(move || {
            let next = !allow_all.load(Ordering::SeqCst);
            allow_all.store(next, Ordering::SeqCst);
            let mut settings = load_settings();
            settings.allow_all_commands = next;
            save_settings(&settings);
            allow_label.set_visible(next);
        })
    };

    let key_controller = EventControllerKey::new();
    {
        let window = window.clone();
        let pinned = pinned.clone();
        let pin_label = pin_label.clone();
        let toggle_allow_all = toggle_allow_all.clone();
        let update_input_region = update_input_region.clone();
        let schedule_region_update = schedule_region_update.clone();
        key_controller.connect_key_pressed(move |_, keyval, _, modifiers| {
            let ctrl = modifiers.contains(gtk::gdk::ModifierType::CONTROL_MASK);
            let shift = modifiers.contains(gtk::gdk::ModifierType::SHIFT_MASK);
            if keyval == gtk::gdk::Key::Escape && window.is_active() {
                window.close();
                glib::Propagation::Stop
            } else if ctrl && keyval == gtk::gdk::Key::p {
                // Toggle "keep foreground" (pin) and persist the setting.
                let next = !pinned.get();
                pinned.set(next);
                let mut settings = load_settings();
                settings.keep_foreground = next;
                save_settings(&settings);
                pin_label.set_visible(next);
                update_input_region();
                schedule_region_update();
                glib::Propagation::Stop
            } else if ctrl
                && shift
                && (keyval == gtk::gdk::Key::a || keyval == gtk::gdk::Key::A)
            {
                toggle_allow_all();
                glib::Propagation::Stop
            } else if ctrl && keyval == gtk::gdk::Key::m {
                open_companion();
                window.close();
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });
    }
    window.add_controller(key_controller);

    // Dismiss the overlay when it loses keyboard focus (e.g. user clicks the
    // desktop or another app). Ignore focus loss caused by our own dialogs or
    // when the user pinned the overlay.
    let focus_controller = EventControllerFocus::new();
    {
        let window = window.clone();
        let pinned = pinned.clone();
        focus_controller.connect_leave(move |_| {
            if DIALOG_COUNT.load(Ordering::SeqCst) != 0 || pinned.get() {
                return;
            }
            // Widget focus can move (e.g. entry disabled while asking). Only
            // close if the whole window is no longer the active window.
            let window = window.clone();
            let pinned = pinned.clone();
            glib::timeout_add_local_once(Duration::from_millis(70), move || {
                if DIALOG_COUNT.load(Ordering::SeqCst) == 0
                    && !pinned.get()
                    && window.is_visible()
                    && !window.is_active()
                {
                    window.close();
                }
            });
        });
    }
    window.add_controller(focus_controller);

    let adj = scrolled.vadjustment();
    let state = Rc::new(RefCell::new(ChatState::default()));

    // The overlay always opens on a fresh conversation in AI mode (a bare
    // input area). Past conversations are recalled with Up / Down instead.
    let conversation_id: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));
    let (tx, rx) = async_channel::unbounded::<Event>();
    let (confirm_tx, confirm_rx) = async_channel::unbounded::<UiConfirm>();
    {
        let window = window.clone();
        let _ = glib::spawn_future_local(async move {
            while let Ok(item) = confirm_rx.recv().await {
                show_confirm_dialog(&window, item.request, item.reply);
            }
        });
    }
    let mode = Rc::new(RefCell::new(Mode::Apps));
    let apps: Rc<RefCell<Vec<AppEntry>>> = Rc::new(RefCell::new(load_cached_apps()));
    let visible_apps: Rc<RefCell<Vec<AppEntry>>> = Rc::new(RefCell::new(Vec::new()));
    let selected: Rc<Cell<usize>> = Rc::new(Cell::new(0));
    let app_rows: Rc<RefCell<Vec<GtkBox>>> = Rc::new(RefCell::new(Vec::new()));

    // Receive worker results on the GTK main thread.
    {
        let app = app.clone();
        let messages_box = messages_box.clone();
        let adj = adj.clone();
        let results_card = results_card.clone();
        let entry = entry.clone();
        let state = state.clone();
        let thinking_label = thinking_label.clone();
        let window = window.clone();
        let mode = mode.clone();
        let speed_label = speed_label.clone();
        let conversation_id = conversation_id.clone();
        let schedule_region_update = schedule_region_update.clone();
        let _ = glib::spawn_future_local(async move {
            while let Ok(event) = rx.recv().await {
                let (question, result) = match event {
                    Event::Progress(text) => {
                        let conv = conversation_id.borrow().clone();
                        log_event("action", conv.as_deref(), &text, None, None);
                        thinking_label.set_label(&format!("{text}…"));
                        thinking_label.set_visible(true);
                        entry.set_visible(false);
                        continue;
                    }
                    Event::Done { question, result } => (question, result),
                };
                thinking_label.set_visible(false);
                state.borrow_mut().busy = false;
                entry.set_visible(true);
                entry.set_sensitive(true);
                entry.grab_focus();
                if matches!(&result, Ok(res) if res.close_overlay) {
                    // A tool opened an app: get the overlay out of the way.
                    window.close();
                }
                match result {
                    Ok(result) => {
                        let conv = conversation_id.borrow().clone();
                        log_event(
                            "answer",
                            conv.as_deref(),
                            &result.answer,
                            result.tools_note.as_deref(),
                            result.tokens_per_second,
                        );
                        if let Some(tps) = result.tokens_per_second {
                            speed_label.set_label(&format!("{tps:.0} tok/s"));
                        } else {
                            speed_label.set_label("");
                        }
                        let answer_box = GtkBox::new(Orientation::Vertical, 4);
                        render_markdown_into(&answer_box, &result.answer, &window);
                        messages_box.append(&answer_box);
                        let search_reports = result.search_reports.clone();
                        if let Some(note) = result.tools_note {
                            let label = Label::builder()
                                .label(format!("↳ {note}"))
                                .xalign(0.0)
                                .wrap(true)
                                .selectable(true)
                                .build();
                            label.add_css_class("note");
                            messages_box.append(&label);
                        }
                        if let Some(note) = result.tldr_note {
                            let label = Label::builder()
                                .label(format!("↳ {note}"))
                                .xalign(0.0)
                                .wrap(true)
                                .selectable(true)
                                .build();
                            label.add_css_class("note");
                            messages_box.append(&label);
                        }
                        {
                            let mut st = state.borrow_mut();
                            st.history.push(Message::new("user", &question));
                            st.history.push(Message::new("assistant", &result.answer));
                            if st.history.len() > 8 {
                                let excess = st.history.len() - 8;
                                st.history.drain(0..excess);
                            }
                        }
                        // Exa web_search produced local HTML results: show them in a WebKit viewer
                        // (the overlay hides itself while viewers are open and returns on close).
                        for report in &search_reports {
                            show_search_report(&app, &window, report);
                        }
                    }
                    Err(err) => {
                        speed_label.set_label("");
                        let label = Label::builder()
                            .label(format!("⚠ {err}"))
                            .xalign(0.0)
                            .wrap(true)
                            .selectable(true)
                            .build();
                        label.add_css_class("error");
                        messages_box.append(&label);
                    }
                }
                results_card.set_visible(*mode.borrow() == Mode::Ai);
                schedule_region_update();
                let adj = adj.clone();
                glib::timeout_add_local_once(Duration::from_millis(60), move || {
                    adj.set_value(adj.upper());
                });
            }
        });
    }

    // Submit handler for AI mode.
    let submit: Rc<dyn Fn()> = {
        let entry = entry.clone();
        let messages_box = messages_box.clone();
        let adj = adj.clone();
        let results_card = results_card.clone();
        let state = state.clone();
        let tx = tx.clone();
        let confirm_tx = confirm_tx.clone();
        let speed_label = speed_label.clone();
        let thinking_label = thinking_label.clone();
        let conversation_id = conversation_id.clone();
        let schedule_region_update = schedule_region_update.clone();
        let allow_all = allow_all.clone();
        Rc::new(move || {
            if state.borrow().busy {
                return;
            }
            let question = entry.text().trim().to_string();
            if question.is_empty() {
                return;
            }
            let conv = {
                let mut guard = conversation_id.borrow_mut();
                if guard.is_none() {
                    *guard = Some(timestamp_now());
                }
                guard.clone().unwrap_or_default()
            };
            log_event("question", Some(&conv), &question, None, None);
            state.borrow_mut().busy = true;
            speed_label.set_label("");
            entry.set_text("");
            entry.set_sensitive(false);
            entry.set_visible(false);
            thinking_label.set_label("LFM is thinking…");
            thinking_label.set_visible(true);
            results_card.set_visible(true);

            let user_label = Label::builder()
                .label(&question)
                .wrap(true)
                .wrap_mode(pango::WrapMode::WordChar)
                .selectable(true)
                .xalign(0.0)
                .halign(Align::Start)
                .max_width_chars(78)
                .build();
            user_label.add_css_class("user");
            messages_box.append(&user_label);

            let adj = adj.clone();
            glib::timeout_add_local_once(Duration::from_millis(60), move || {
                adj.set_value(adj.upper());
            });

            schedule_region_update();
            let history = state.borrow().history.clone();
            let tx = tx.clone();
            let confirm: backend::ConfirmFn = {
                let confirm_tx = confirm_tx.clone();
                let conv = conv.clone();
                Arc::new(move |request: backend::ToolConfirm| {
                    let title = request.title.trim_end_matches('?').to_string();
                    let detail: String = request
                        .detail
                        .lines()
                        .map(str::trim)
                        .filter(|line| !line.is_empty())
                        .collect::<Vec<_>>()
                        .join(" · ");
                    let short_detail: String = detail.chars().take(160).collect();
                    let (reply_tx, reply_rx) = std::sync::mpsc::sync_channel::<bool>(1);
                    if confirm_tx
                        .send_blocking(UiConfirm {
                            request,
                            reply: reply_tx,
                        })
                        .is_err()
                    {
                        return false;
                    }
                    let allowed = reply_rx.recv().unwrap_or(false);
                    log_event(
                        "action",
                        Some(&conv),
                        &format!(
                            "{}: {} — {}",
                            if allowed { "Approved" } else { "Denied" },
                            title,
                            short_detail
                        ),
                        None,
                        None,
                    );
                    allowed
                })
            };
            let progress: backend::ProgressFn = {
                let tx_progress = tx.clone();
                Arc::new(move |text: String| {
                    let _ = tx_progress.send_blocking(Event::Progress(text));
                })
            };
            let allow_all = allow_all.load(Ordering::SeqCst);
            std::thread::spawn(move || {
                let result = backend::ask_with_options(
                    &history,
                    &question,
                    Some(confirm),
                    Some(progress),
                    allow_all,
                );
                let _ = tx.send_blocking(Event::Done { question, result });
            });
        })
    };

    // Up/Down in AI mode browse past conversations: Up = older, Down = newer.
    // Down past the most recent past conversation returns to a fresh blank
    // conversation (the default state). A loaded conversation becomes the
    // active context, so follow-up questions continue it.
    let navigate_conversation: Rc<dyn Fn(i32)> = {
        let messages_box = messages_box.clone();
        let adj = adj.clone();
        let results_card = results_card.clone();
        let state = state.clone();
        let conversation_id = conversation_id.clone();
        let speed_label = speed_label.clone();
        let mode = mode.clone();
        let window = window.clone();
        let schedule_region_update = schedule_region_update.clone();
        Rc::new(move |delta: i32| {
            if *mode.borrow() != Mode::Ai || state.borrow().busy {
                return;
            }
            let events = load_events();
            let ids = conversation_ids_newest_first(&events);
            let current = conversation_id.borrow().clone();
            let Some(target) = history_step(&ids, current.as_deref(), delta < 0) else {
                return;
            };
            if target == current {
                return;
            }
            speed_label.set_label("");
            match target {
                Some(id) => {
                    let history =
                        render_conversation_history(&messages_box, &window, &events, &id);
                    state.borrow_mut().history = history;
                    *conversation_id.borrow_mut() = Some(id);
                    results_card.set_visible(messages_box.first_child().is_some());
                    let adj = adj.clone();
                    glib::timeout_add_local_once(Duration::from_millis(60), move || {
                        adj.set_value(adj.upper());
                    });
                }
                None => {
                    while let Some(child) = messages_box.first_child() {
                        messages_box.remove(&child);
                    }
                    state.borrow_mut().history.clear();
                    *conversation_id.borrow_mut() = None;
                    adj.set_value(0.0);
                    results_card.set_visible(false);
                }
            }
            schedule_region_update();
        })
    };

    // --- App launcher state helpers -------------------------------------
    let apply_selection: Rc<dyn Fn()> = {
        let app_rows = app_rows.clone();
        let selected = selected.clone();
        let apps_adj = apps_adj.clone();
        let apps_list = apps_list.clone();
        Rc::new(move || {
            let rows = app_rows.borrow();
            let index = selected.get();
            for (i, row) in rows.iter().enumerate() {
                if i == index {
                    row.add_css_class("selected");
                } else {
                    row.remove_css_class("selected");
                }
            }
            if let Some(row) = rows.get(index) {
                scroll_to_widget(&apps_adj, &apps_list, row);
            }
        })
    };

    let refresh_apps: Rc<dyn Fn()> = {
        let entry = entry.clone();
        let apps = apps.clone();
        let visible_apps = visible_apps.clone();
        let selected = selected.clone();
        let app_rows = app_rows.clone();
        let apps_list = apps_list.clone();
        let apps_adj = apps_adj.clone();
        let window = window.clone();
        let apply_selection = apply_selection.clone();
        let schedule_region_update = schedule_region_update.clone();
        Rc::new(move || {
            while let Some(child) = apps_list.first_child() {
                apps_list.remove(&child);
            }
            app_rows.borrow_mut().clear();
            let apps_borrow = apps.borrow();
            if apps_borrow.is_empty() {
                visible_apps.borrow_mut().clear();
                selected.set(0);
                apps_adj.set_value(0.0);
                schedule_region_update();
                return;
            }
            let filtered = filter_apps(&apps_borrow, &entry.text());
            if filtered.is_empty() {
                let empty = Label::builder()
                    .label("No matching applications")
                    .xalign(0.0)
                    .build();
                empty.add_css_class("empty");
                apps_list.append(&empty);
                visible_apps.borrow_mut().clear();
                selected.set(0);
                apps_adj.set_value(0.0);
                schedule_region_update();
                return;
            }
            let mut rows = Vec::new();
            for app_entry in &filtered {
                let row = GtkBox::new(Orientation::Horizontal, 10);
                row.add_css_class("app-row");
                let icon = app_entry.app.as_ref().and_then(|app| app.icon());
                let image = match icon {
                    Some(icon) => Image::from_gicon(&icon),
                    None => Image::from_icon_name("application-x-executable"),
                };
                image.set_pixel_size(28);
                row.append(&image);
                let text_box = GtkBox::new(Orientation::Vertical, 1);
                text_box.set_hexpand(true);
                let name_label = Label::builder()
                    .label(&app_entry.name)
                    .xalign(0.0)
                    .ellipsize(pango::EllipsizeMode::End)
                    .build();
                name_label.add_css_class("app-name");
                text_box.append(&name_label);
                if !app_entry.subtitle.is_empty() {
                    let sub_label = Label::builder()
                        .label(&app_entry.subtitle)
                        .xalign(0.0)
                        .ellipsize(pango::EllipsizeMode::End)
                        .build();
                    sub_label.add_css_class("app-sub");
                    text_box.append(&sub_label);
                }
                row.append(&text_box);
                let click = GestureClick::new();
                let app = resolve_app(app_entry);
                let window = window.clone();
                click.connect_pressed(move |_, _, _, _| {
                    if let Some(ref app) = app {
                        launch_app(app, &window);
                    }
                });
                row.add_controller(click);
                apps_list.append(&row);
                rows.push(row);
            }
            *visible_apps.borrow_mut() = filtered;
            *app_rows.borrow_mut() = rows;
            selected.set(0);
            apply_selection();
            apps_adj.set_value(0.0);
            schedule_region_update();
        })
    };

    let refresh_mode: Rc<dyn Fn()> = {
        let mode = mode.clone();
        let mode_button = mode_button.clone();
        let entry = entry.clone();
        let apps_card = apps_card.clone();
        let results_card = results_card.clone();
        let messages_box = messages_box.clone();
        let refresh_apps = refresh_apps.clone();
        let adj = adj.clone();
        let schedule_region_update = schedule_region_update.clone();
        Rc::new(move || {
            match *mode.borrow() {
                Mode::Apps => {
                    mode_button.set_label("Apps");
                    entry.set_placeholder_text(Some("Search apps…"));
                    apps_card.set_visible(true);
                    results_card.set_visible(false);
                    refresh_apps();
                }
                Mode::Ai => {
                    mode_button.set_label("AI");
                    entry.set_placeholder_text(Some("Ask AI…"));
                    apps_card.set_visible(false);
                    results_card.set_visible(messages_box.first_child().is_some());
                    let adj = adj.clone();
                    glib::timeout_add_local_once(Duration::from_millis(60), move || {
                        adj.set_value(adj.upper());
                    });
                }
            }
            schedule_region_update();
        })
    };

    let toggle_mode: Rc<dyn Fn()> = {
        let mode = mode.clone();
        let refresh_mode = refresh_mode.clone();
        let schedule_region_update = schedule_region_update.clone();
        Rc::new(move || {
            let next = match *mode.borrow() {
                Mode::Apps => Mode::Ai,
                Mode::Ai => Mode::Apps,
            };
            *mode.borrow_mut() = next;
            // Keep whatever the user typed; switching modes never erases text.
            refresh_mode();
            schedule_region_update();
        })
    };

    let move_selection: Rc<dyn Fn(i32)> = {
        let visible_apps = visible_apps.clone();
        let selected = selected.clone();
        let apply_selection = apply_selection.clone();
        Rc::new(move |delta: i32| {
            let len = visible_apps.borrow().len();
            if len == 0 {
                return;
            }
            let current = selected.get() as i32;
            let next = (current + delta).rem_euclid(len as i32) as usize;
            selected.set(next);
            apply_selection();
        })
    };

    // --- Slash command mode ------------------------------------------
    let command_mode = Rc::new(Cell::new(false));
    let syncing_command_text = Rc::new(Cell::new(false));
    let command_matches: Rc<RefCell<Vec<&'static SlashCommandSpec>>> =
        Rc::new(RefCell::new(Vec::new()));
    let exit_command_mode: Rc<dyn Fn()> = {
        let command_mode = command_mode.clone();
        let syncing = syncing_command_text.clone();
        let entry = entry.clone();
        let bar = bar.clone();
        let command_panel = command_panel.clone();
        let refresh_mode = refresh_mode.clone();
        Rc::new(move || {
            if !command_mode.replace(false) {
                return;
            }
            bar.remove_css_class("command-mode");
            command_panel.set_visible(false);
            syncing.set(true);
            entry.set_text("");
            syncing.set(false);
            refresh_mode();
            entry.grab_focus();
        })
    };
    let execute_command: Rc<dyn Fn(&str)> = {
        let window = window.clone();
        let mode = mode.clone();
        let messages_box = messages_box.clone();
        let state = state.clone();
        let conversation_id = conversation_id.clone();
        let speed_label = speed_label.clone();
        let results_card = results_card.clone();
        let adj = adj.clone();
        let schedule_region_update = schedule_region_update.clone();
        let pinned = pinned.clone();
        let pin_label = pin_label.clone();
        let update_input_region = update_input_region.clone();
        let toggle_allow_all = toggle_allow_all.clone();
        let exit_command_mode = exit_command_mode.clone();
        let quitting = quitting.clone();
        let app_for_quit = app.clone();
        Rc::new(move |raw: &str| {
            let cmd = raw.trim().trim_start_matches('/').to_ascii_lowercase();
            match cmd.as_str() {
                "settings" => {
                    exit_command_mode();
                    show_settings_dialog(&window, SettingsTab::General);
                }
                "keys" => {
                    exit_command_mode();
                    show_settings_dialog(&window, SettingsTab::CloudAi);
                }
                "cloud" => {
                    exit_command_mode();
                    show_settings_dialog(&window, SettingsTab::CloudAi);
                }
                "clear" | "new" => {
                    while let Some(child) = messages_box.first_child() {
                        messages_box.remove(&child);
                    }
                    state.borrow_mut().history.clear();
                    *conversation_id.borrow_mut() = None;
                    speed_label.set_label("");
                    results_card.set_visible(false);
                    adj.set_value(0.0);
                    schedule_region_update();
                    exit_command_mode();
                }
                "apps" => {
                    *mode.borrow_mut() = Mode::Apps;
                    exit_command_mode();
                    schedule_region_update();
                }
                "ai" => {
                    *mode.borrow_mut() = Mode::Ai;
                    exit_command_mode();
                    schedule_region_update();
                }
                "pin" => {
                    let next = !pinned.get();
                    pinned.set(next);
                    let mut settings = load_settings();
                    settings.keep_foreground = next;
                    save_settings(&settings);
                    pin_label.set_visible(next);
                    update_input_region();
                    schedule_region_update();
                    exit_command_mode();
                }
                "allow" => {
                    toggle_allow_all();
                    exit_command_mode();
                }
                "help" => {
                    *mode.borrow_mut() = Mode::Ai;
                    exit_command_mode();
                    let help_box = GtkBox::new(Orientation::Vertical, 4);
                    let help_title = Label::builder()
                        .label("Slash commands")
                        .xalign(0.0)
                        .build();
                    help_title.add_css_class("md-h3");
                    help_box.append(&help_title);
                    for spec in SLASH_COMMANDS {
                        let line = Label::builder()
                            .label(format!("/{} — {}", spec.name, spec.description))
                            .xalign(0.0)
                            .wrap(true)
                            .selectable(true)
                            .build();
                        line.add_css_class("note");
                        help_box.append(&line);
                    }
                    let extra = Label::builder()
                        .label("Type / in an empty input bar to enter command mode. Type to filter, Up/Down choose, Enter runs; Backspace on an empty command or Esc exits. Ctrl+P pin · Ctrl+Shift+A allow all · Ctrl+M companion · Up/Down history in AI mode.")
                        .xalign(0.0)
                        .wrap(true)
                        .build();
                    extra.add_css_class("note");
                    help_box.append(&extra);
                    messages_box.append(&help_box);
                    results_card.set_visible(true);
                    schedule_region_update();
                    let adj = adj.clone();
                    glib::timeout_add_local_once(Duration::from_millis(60), move || {
                        adj.set_value(adj.upper());
                    });
                }
                "quit" => {
                    exit_command_mode();
                    quitting.set(true);
                    app_for_quit.quit();
                }
                _ => {}
            }
        })
    };
    let update_command_suggestions: Rc<dyn Fn(&str)> = {
        let command_list = command_list.clone();
        let command_matches = command_matches.clone();
        Rc::new(move |prefix: &str| {
            while let Some(child) = command_list.first_child() {
                command_list.remove(&child);
            }
            let matches = slash_command_matches(prefix);
            if matches.is_empty() {
                command_matches.borrow_mut().clear();
                let row = gtk::ListBoxRow::new();
                row.set_selectable(false);
                row.set_activatable(false);
                let note = Label::builder()
                    .label("No matching command — Backspace to exit command mode")
                    .xalign(0.0)
                    .wrap(true)
                    .build();
                note.add_css_class("note");
                note.set_margin_top(6);
                note.set_margin_bottom(6);
                note.set_margin_start(8);
                note.set_margin_end(8);
                row.set_child(Some(&note));
                command_list.append(&row);
                return;
            }
            let mut first_row = None;
            for spec in matches.iter().copied() {
                let row = gtk::ListBoxRow::new();
                row.set_activatable(true);
                row.set_selectable(true);
                let content = GtkBox::new(Orientation::Horizontal, 10);
                content.set_margin_top(5);
                content.set_margin_bottom(5);
                content.set_margin_start(8);
                content.set_margin_end(8);
                let name = Label::builder()
                    .label(spec.name)
                    .xalign(0.0)
                    .width_chars(9)
                    .build();
                name.add_css_class("command-name");
                let desc = Label::builder()
                    .label(spec.description)
                    .xalign(0.0)
                    .hexpand(true)
                    .ellipsize(pango::EllipsizeMode::End)
                    .build();
                desc.add_css_class("command-desc");
                content.append(&name);
                content.append(&desc);
                row.set_child(Some(&content));
                command_list.append(&row);
                if first_row.is_none() {
                    first_row = Some(row);
                }
            }
            *command_matches.borrow_mut() = matches;
            if let Some(row) = first_row {
                command_list.select_row(Some(&row));
            }
        })
    };
    {
        let command_list = command_list.clone();
        let command_matches = command_matches.clone();
        let execute_command = execute_command.clone();
        command_list.connect_row_activated(move |_, row| {
            let index = row.index();
            if index < 0 {
                return;
            }
            let selected = command_matches.borrow().get(index as usize).copied();
            if let Some(spec) = selected {
                execute_command(spec.name);
            }
        });
    }

    // Typing in the entry: a leading '/' enters command mode (the slash is
    // hidden; Backspace on an empty command exits). Apps mode still filters.
    {
        let refresh_apps = refresh_apps.clone();
        let mode = mode.clone();
        let command_mode = command_mode.clone();
        let syncing = syncing_command_text.clone();
        let entry = entry.clone();
        let bar = bar.clone();
        let apps_card = apps_card.clone();
        let results_card = results_card.clone();
        let command_panel = command_panel.clone();
        let mode_button = mode_button.clone();
        let update_command_suggestions = update_command_suggestions.clone();
        entry.connect_changed(move |widget| {
            if syncing.get() {
                return;
            }
            let text = widget.text().to_string();
            if !command_mode.get() && text.starts_with('/') {
                let rest = text.strip_prefix('/').unwrap_or("").to_string();
                command_mode.set(true);
                bar.add_css_class("command-mode");
                apps_card.set_visible(false);
                results_card.set_visible(false);
                command_panel.set_visible(true);
                syncing.set(true);
                widget.set_text(&rest);
                widget.set_position(-1);
                syncing.set(false);
                widget.set_placeholder_text(Some("Type a command…"));
                mode_button.set_label("Commands");
                update_command_suggestions(&rest);
                return;
            }
            if command_mode.get() {
                update_command_suggestions(&text);
                return;
            }
            if *mode.borrow() == Mode::Apps {
                refresh_apps();
            }
        });
    }

    // Clicking the mode pill toggles Apps <-> AI (or leaves command mode first).
    {
        let toggle_mode = toggle_mode.clone();
        let entry = entry.clone();
        let command_mode = command_mode.clone();
        let exit_command_mode = exit_command_mode.clone();
        mode_button.connect_clicked(move |_| {
            if command_mode.get() {
                exit_command_mode();
            }
            toggle_mode();
            entry.grab_focus();
        });
    }

    // Keys in the entry: Tab toggles mode; in Apps mode Up/Down/Return
    // navigate/launch apps; in AI mode Up/Down browse older/newer conversations.
    let entry_keys = EventControllerKey::new();
    entry_keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    {
        let toggle_mode = toggle_mode.clone();
        let move_selection = move_selection.clone();
        let navigate_conversation = navigate_conversation.clone();
        let toggle_allow_all = toggle_allow_all.clone();
        let mode = mode.clone();
        let visible_apps = visible_apps.clone();
        let selected = selected.clone();
        let entry = entry.clone();
        let window = window.clone();
        let command_mode = command_mode.clone();
        let exit_command_mode = exit_command_mode.clone();
        let execute_command = execute_command.clone();
        let update_command_suggestions = update_command_suggestions.clone();
        let command_list = command_list.clone();
        let command_matches = command_matches.clone();
        entry_keys.connect_key_pressed(move |_, keyval, _, modifiers| {
            let ctrl = modifiers.contains(gtk::gdk::ModifierType::CONTROL_MASK);
            let shift = modifiers.contains(gtk::gdk::ModifierType::SHIFT_MASK);
            // Handle allow-all here in the capture phase: with Ctrl+Shift held
            // the entry would otherwise swallow the key before the window
            // controller sees it.
            if ctrl
                && shift
                && (keyval == gtk::gdk::Key::a || keyval == gtk::gdk::Key::A)
            {
                toggle_allow_all();
                return glib::Propagation::Stop;
            }
            if command_mode.get() {
                if keyval == gtk::gdk::Key::Escape {
                    exit_command_mode();
                    return glib::Propagation::Stop;
                }
                if matches!(
                    keyval,
                    gtk::gdk::Key::BackSpace | gtk::gdk::Key::Delete
                ) && entry.text().is_empty()
                {
                    exit_command_mode();
                    return glib::Propagation::Stop;
                }
                if matches!(keyval, gtk::gdk::Key::Tab | gtk::gdk::Key::ISO_Left_Tab) {
                    exit_command_mode();
                    toggle_mode();
                    return glib::Propagation::Stop;
                }
                let cmd_len = command_matches.borrow().len();
                if matches!(keyval, gtk::gdk::Key::Down | gtk::gdk::Key::Up) && cmd_len > 0 {
                    let current = command_list
                        .selected_row()
                        .map(|row| row.index().max(0) as usize)
                        .unwrap_or(0);
                    let next = if keyval == gtk::gdk::Key::Down {
                        (current + 1) % cmd_len
                    } else {
                        (current + cmd_len - 1) % cmd_len
                    };
                    if let Some(row) = command_list.row_at_index(next as i32) {
                        command_list.select_row(Some(&row));
                    }
                    return glib::Propagation::Stop;
                }
                if matches!(keyval, gtk::gdk::Key::Return | gtk::gdk::Key::KP_Enter) {
                    let selected = command_list
                        .selected_row()
                        .map(|row| row.index().max(0) as usize)
                        .and_then(|index| command_matches.borrow().get(index).copied());
                    if let Some(spec) = selected {
                        execute_command(spec.name);
                    } else {
                        let text = entry.text();
                        if let Some(spec) = resolve_slash_command(&text) {
                            execute_command(spec.name);
                        } else {
                            update_command_suggestions(&text);
                        }
                    }
                    return glib::Propagation::Stop;
                }
            }
            match keyval {
                gtk::gdk::Key::Tab | gtk::gdk::Key::ISO_Left_Tab => {
                    toggle_mode();
                    glib::Propagation::Stop
                }
            gtk::gdk::Key::Down if *mode.borrow() == Mode::Ai => {
                navigate_conversation(1);
                glib::Propagation::Stop
            }
            gtk::gdk::Key::Up if *mode.borrow() == Mode::Ai => {
                navigate_conversation(-1);
                glib::Propagation::Stop
            }
            gtk::gdk::Key::Down if *mode.borrow() == Mode::Apps => {
                move_selection(1);
                glib::Propagation::Stop
            }
            gtk::gdk::Key::Up if *mode.borrow() == Mode::Apps => {
                move_selection(-1);
                glib::Propagation::Stop
            }
            gtk::gdk::Key::Return | gtk::gdk::Key::KP_Enter
                if *mode.borrow() == Mode::Apps =>
            {
                if let Some(app_entry) = visible_apps.borrow().get(selected.get()) {
                    if let Some(app) = resolve_app(app_entry) {
                        launch_app(&app, &window);
                    }
                }
                glib::Propagation::Stop
            }
                _ => glib::Propagation::Proceed,
            }
        });
    }
    entry.add_controller(entry_keys);

    // Enter in AI mode submits the question; `/settings` opens the settings dialog.
    {
        let submit = submit.clone();
        let mode = mode.clone();
        let window = window.clone();
        entry.connect_activate(move |entry| {
            if entry.text().trim().eq_ignore_ascii_case("/settings") {
                entry.set_text("");
                show_settings_dialog(&window, SettingsTab::General);
            } else if *mode.borrow() == Mode::Ai {
                submit();
            }
        });
    }

    {
        let apps = apps.clone();
        let refresh_apps = refresh_apps.clone();
        let mode = mode.clone();
        // Deferred background scan: the window is already visible from the
        // persisted cache (or empty), then the list updates in place.
        // gio::AppInfo is not Send: do the refresh on the main loop after the
        // window is already on screen (a few ms), keeping launch instant.
        glib::timeout_add_local(Duration::from_millis(60), move || {
            let fresh = load_apps();
            save_cached_apps(&fresh);
            *apps.borrow_mut() = fresh;
            if *mode.borrow() == Mode::Apps {
                refresh_apps();
            }
            glib::ControlFlow::Break
        });
    }
    refresh_mode();

    let show_overlay: Rc<dyn Fn()> = {
        let window = window.clone();
        let entry = entry.clone();
        let schedule_region_update = schedule_region_update.clone();
        Rc::new(move || {
            // Native Wayland has no client-side absolute positioning. Avoid
            // xdg_toplevel fullscreen on GNOME: Mutter backs fullscreen
            // surfaces with an opaque black direct-scanout curtain, hiding
            // ARGB transparency. A regular borderless window sized to the
            // monitor/work area is centered by the compositor and stays
            // transparent. Layer-shell compositors use the anchored surface.
            let _ = native_wayland_fallback;
            window.present();
            position_overlay(&window);
            {
                let window = window.clone();
                glib::timeout_add_local_once(Duration::from_millis(120), move || {
                    position_overlay(&window);
                });
            }
            {
                let window = window.clone();
                glib::timeout_add_local_once(Duration::from_millis(400), move || {
                    position_overlay(&window);
                });
            }
            {
                let entry = entry.clone();
                glib::timeout_add_local_once(Duration::from_millis(40), move || {
                    entry.grab_focus();
                });
            }
            {
                let schedule_region_update = schedule_region_update.clone();
                glib::timeout_add_local_once(Duration::from_millis(120), move || {
                    schedule_region_update();
                });
            }
        })
    };

    // Refresh models.dev metadata in the background after startup.
    glib::timeout_add_local_once(Duration::from_millis(800), || {
        cloud::spawn_refresh_if_stale();
    });

    // IPC commands from the hotkey/launcher: toggle or show the existing
    // overlay instead of paying process + GTK startup on every summon.
    {
        let window = window.clone();
        let show_overlay = show_overlay.clone();
        let quitting = quitting.clone();
        let app = app.clone();
        glib::spawn_future_local(async move {
            while let Ok(command) = ipc_rx.recv().await {
                match command {
                    IpcCommand::Toggle => {
                        if window.is_visible() {
                            window.close();
                        } else {
                            show_overlay();
                        }
                    }
                    IpcCommand::Show => show_overlay(),
                    IpcCommand::Hide => window.close(),
                    IpcCommand::Quit => {
                        quitting.set(true);
                        app.quit();
                    }
                    IpcCommand::Noop => {}
                }
            }
        });
    }

    if !start_hidden {
        show_overlay();
    }
    window
}

/// Resize/move the X11/XWayland window to cover the desktop work area. On
/// native Wayland this is a no-op: layer-shell covers the output when supported,
/// otherwise the overlay is a regular borderless ARGB window (no xdg fullscreen,
/// because GNOME renders an opaque black curtain behind fullscreen surfaces).
fn position_overlay(window: &ApplicationWindow) {
    let debug = std::env::var_os("LFM3_DEBUG_POS").is_some();
    let Some(surface) = window.surface() else {
        if debug {
            eprintln!("position: no surface yet");
        }
        return;
    };
    let Ok(x11_surface) = surface.downcast::<gdk4_x11::X11Surface>() else {
        if debug {
            eprintln!("position: surface is not an X11 surface");
        }
        return;
    };
    let xid = x11_surface.xid();
    let Ok((conn, screen_num)) = x11rb::connect(None) else {
        if debug {
            eprintln!("position: x11rb connect failed");
        }
        return;
    };
    let Some(screen) = conn.setup().roots.get(screen_num) else {
        return;
    };
    let root = screen.root;
    let (mut area_x, mut area_y, mut area_w, mut area_h) = (
        0i32,
        0i32,
        screen.width_in_pixels as i32,
        screen.height_in_pixels as i32,
    );
    if let Ok(cookie) = conn.intern_atom(false, b"_NET_WORKAREA") {
        if let Ok(reply) = cookie.reply() {
            if let Ok(prop) = conn
                .get_property(false, root, reply.atom, AtomEnum::CARDINAL, 0, 4)
                .map(|c| c.reply())
            {
                if let Ok(prop) = prop {
                    let values: Vec<u32> = prop.value32().map(|it| it.collect()).unwrap_or_default();
                    if values.len() >= 4 {
                        area_x = values[0] as i32;
                        area_y = values[1] as i32;
                        area_w = values[2] as i32;
                        area_h = values[3] as i32;
                    }
                }
            }
        }
    }
    // Cover the whole work area with a transparent surface; the panel inside
    // is placed at a fixed fraction from the top.
    let x = area_x;
    let y = area_y;
    let width = area_w;
    let height = area_h;
    if debug {
        eprintln!(
            "position: xid={xid:#x} workarea=({area_x},{area_y},{area_w}x{area_h}) -> ({x},{y},{width}x{height})"
        );
    }

    // Keep this launcher-style window out of the dock/taskbar/pager/Alt-Tab:
    // window type UTILITY + EWMH states SKIP_TASKBAR, SKIP_PAGER and ABOVE.
    let atom = |name: &[u8]| -> Option<u32> {
        conn.intern_atom(false, name)
            .ok()?
            .reply()
            .ok()
            .map(|reply| reply.atom)
    };
    if let (Some(window_type), Some(utility)) = (
        atom(b"_NET_WM_WINDOW_TYPE"),
        atom(b"_NET_WM_WINDOW_TYPE_UTILITY"),
    ) {
        let _ = conn.change_property(
            PropMode::REPLACE,
            xid as u32,
            window_type,
            AtomEnum::ATOM,
            32,
            1,
            &utility.to_ne_bytes(),
        );
    }
    if let (Some(state_atom), Some(skip_taskbar), Some(skip_pager), Some(above)) = (
        atom(b"_NET_WM_STATE"),
        atom(b"_NET_WM_STATE_SKIP_TASKBAR"),
        atom(b"_NET_WM_STATE_SKIP_PAGER"),
        atom(b"_NET_WM_STATE_ABOVE"),
    ) {
        for (first, second) in [(skip_taskbar, skip_pager), (above, 0u32)] {
            let event = ClientMessageEvent::new(
                32,
                xid as u32,
                state_atom,
                [1, first, second, 1, 0],
            );
            let _ = conn.send_event(
                false,
                root,
                EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
                event,
            );
        }
    }

    let _ = conn.configure_window(
        xid as u32,
        &ConfigureWindowAux::new()
            .x(x)
            .y(y)
            .width(width as u32)
            .height(height as u32),
    );
    // Also ask the window manager via EWMH _NET_MOVERESIZE_WINDOW (some WMs
    // ignore raw configure requests for mapped windows).
    if let Ok(cookie) = conn.intern_atom(false, b"_NET_MOVERESIZE_WINDOW") {
        if let Ok(reply) = cookie.reply() {
            let flags = 10u32 | (1 << 8) | (1 << 9) | (1 << 10) | (1 << 11) | (1 << 12);
            let event = ClientMessageEvent::new(
                32,
                xid as u32,
                reply.atom,
                [flags, x as u32, y as u32, width as u32, height as u32],
            );
            let _ = conn.send_event(
                false,
                root,
                EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
                event,
            );
        }
    }
    let _ = conn.flush();
    let _ = debug;
}

// ---------------------------------------------------------------------------
// Companion app: full conversation history + action log
// ---------------------------------------------------------------------------

#[derive(Clone, PartialEq)]
enum CompanionView {
    Actions,
    Conversation(String),
}

fn companion_conversations(events: &[LogEvent]) -> Vec<(String, String, String)> {
    let mut convs: Vec<(String, String, String)> = Vec::new();
    for ev in events {
        if ev.kind == "question" {
            if let Some(id) = &ev.conversation {
                if id.is_empty() {
                    continue;
                }
                if !convs.iter().any(|item| &item.0 == id) {
                    convs.push((id.clone(), ev.time.clone(), ev.text.clone()));
                }
            }
        }
    }
    convs.reverse();
    convs
}

fn render_companion_right(
    right: &GtkBox,
    events: &[LogEvent],
    view: &CompanionView,
    window: &ApplicationWindow,
) {
    while let Some(child) = right.first_child() {
        right.remove(&child);
    }
    match view {
        CompanionView::Actions => {
            let title = Label::builder().label("All actions").xalign(0.0).build();
            title.add_css_class("md-h2");
            right.append(&title);
            let mut count = 0;
            for ev in events {
                if ev.kind != "action" {
                    continue;
                }
                count += 1;
                let time = if ev.time.is_empty() { "--" } else { ev.time.as_str() };
                let row = Label::builder()
                    .label(format!("{time}   {}", ev.text))
                    .xalign(0.0)
                    .wrap(true)
                    .wrap_mode(pango::WrapMode::WordChar)
                    .selectable(true)
                    .build();
                row.add_css_class("action-row");
                right.append(&row);
            }
            if count == 0 {
                let empty = Label::builder()
                    .label("No actions recorded yet.")
                    .xalign(0.0)
                    .build();
                empty.add_css_class("empty");
                right.append(&empty);
            }
        }
        CompanionView::Conversation(id) => {
            let mut any = false;
            for ev in events
                .iter()
                .filter(|ev| ev.conversation.as_deref() == Some(id.as_str()))
            {
                match ev.kind.as_str() {
                    "question" => {
                        any = true;
                        let label = Label::builder()
                            .label(&ev.text)
                            .wrap(true)
                            .wrap_mode(pango::WrapMode::WordChar)
                            .selectable(true)
                            .xalign(0.0)
                            .halign(Align::Start)
                            .max_width_chars(100)
                            .build();
                        label.add_css_class("user");
                        right.append(&label);
                    }
                    "answer" => {
                        any = true;
                        let answer_box = GtkBox::new(Orientation::Vertical, 4);
                        render_markdown_into(&answer_box, &ev.text, window);
                        right.append(&answer_box);
                        if let Some(note) = &ev.note {
                            let note_label = Label::builder()
                                .label(format!("↳ {note}"))
                                .xalign(0.0)
                                .wrap(true)
                                .selectable(true)
                                .build();
                            note_label.add_css_class("note");
                            right.append(&note_label);
                        }
                        let mut meta = ev.time.clone();
                        if let Some(tps) = ev.tps {
                            meta.push_str(&format!("   ·   {tps:.0} tok/s"));
                        }
                        if !meta.trim().is_empty() {
                            let meta_label = Label::builder().label(meta).xalign(0.0).build();
                            meta_label.add_css_class("note");
                            right.append(&meta_label);
                        }
                    }
                    _ => {}
                }
            }
            if !any {
                let empty = Label::builder()
                    .label("This conversation has no messages.")
                    .xalign(0.0)
                    .build();
                empty.add_css_class("empty");
                right.append(&empty);
            }
        }
    }
}

const LATEST_RELEASE_API: &str =
    "https://api.github.com/repos/MaximeLeBesnerais/lfm3-gtk/releases/latest";

#[derive(Debug, PartialEq, Eq)]
struct ParsedVersion {
    numbers: Vec<u64>,
    prerelease: Option<String>,
}

/// Parse a tag/version such as `v0.2.0`, `0.2.0-rc.1` or `v1.2.3+build`.
fn parse_version(raw: &str) -> Option<ParsedVersion> {
    let text = raw.trim();
    let text = text
        .strip_prefix('v')
        .or_else(|| text.strip_prefix('V'))
        .unwrap_or(text);
    let text = text.split('+').next().unwrap_or(text);
    let (numbers_part, prerelease) = match text.split_once('-') {
        Some((numbers, pre)) => {
            if pre.is_empty() {
                return None;
            }
            (numbers, Some(pre.to_string()))
        }
        None => (text, None),
    };
    if numbers_part.is_empty() {
        return None;
    }
    let mut numbers = Vec::new();
    for part in numbers_part.split('.') {
        if part.is_empty() || !part.chars().all(|c| c.is_ascii_digit()) {
            return None;
        }
        numbers.push(part.parse::<u64>().ok()?);
    }
    Some(ParsedVersion {
        numbers,
        prerelease,
    })
}

fn compare_prerelease(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let a_parts: Vec<&str> = a.split('.').collect();
    let b_parts: Vec<&str> = b.split('.').collect();
    for (x, y) in a_parts.iter().zip(b_parts.iter()) {
        let order = match (x.parse::<u64>(), y.parse::<u64>()) {
            (Ok(xn), Ok(yn)) => xn.cmp(&yn),
            (Ok(_), Err(_)) => Ordering::Less,
            (Err(_), Ok(_)) => Ordering::Greater,
            (Err(_), Err(_)) => x.cmp(y),
        };
        if order != Ordering::Equal {
            return order;
        }
    }
    a_parts.len().cmp(&b_parts.len())
}

/// Numeric semver-style comparison; returns None if either version is unparseable.
fn compare_versions(a: &str, b: &str) -> Option<std::cmp::Ordering> {
    use std::cmp::Ordering;
    let left = parse_version(a)?;
    let right = parse_version(b)?;
    let width = left.numbers.len().max(right.numbers.len());
    for i in 0..width {
        let x = left.numbers.get(i).copied().unwrap_or(0);
        let y = right.numbers.get(i).copied().unwrap_or(0);
        if x != y {
            return Some(x.cmp(&y));
        }
    }
    match (&left.prerelease, &right.prerelease) {
        (None, None) => Some(Ordering::Equal),
        (None, Some(_)) => Some(Ordering::Greater),
        (Some(_), None) => Some(Ordering::Less),
        (Some(x), Some(y)) => Some(compare_prerelease(x, y)),
    }
}

fn latest_is_newer(latest: &str, current: &str) -> bool {
    matches!(compare_versions(latest, current), Some(std::cmp::Ordering::Greater))
}

/// Show the update only when the latest release is strictly newer than the
/// running app and is not the release the user ignored.
fn update_should_be_shown(latest: &str, current: &str, ignored: Option<&str>) -> bool {
    if !latest_is_newer(latest, current) {
        return false;
    }
    let Some(ignored) = ignored.map(str::trim).filter(|v| !v.is_empty()) else {
        return true;
    };
    match compare_versions(latest, ignored) {
        Some(std::cmp::Ordering::Greater) => true,
        Some(_) => false,
        None => latest.trim() != ignored,
    }
}

fn fetch_latest_release_tag() -> Option<String> {
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(10))
        .build();
    let response = agent
        .get(LATEST_RELEASE_API)
        .set("User-Agent", &format!("lfm3-gtk/{}", env!("CARGO_PKG_VERSION")))
        .set("Accept", "application/vnd.github+json")
        .call()
        .ok()?;
    let text = response.into_string().ok()?;
    let json: serde_json::Value = serde_json::from_str(&text).ok()?;
    let tag = json.get("tag_name")?.as_str()?.trim();
    if tag.is_empty() {
        None
    } else {
        Some(tag.to_string())
    }
}

fn auto_update_bin() -> PathBuf {
    config::home_dir()
        .join(".local")
        .join("bin")
        .join("lfm3-auto-update")
}

fn installed_lfm_version() -> Option<String> {
    let home = config::home_dir();
    std::fs::read_to_string(home.join(".local/lib/lfm3/current/VERSION"))
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn run_auto_update(bin: &std::path::Path, target_version: &str) -> Result<(), String> {
    if !bin.exists() {
        return Err(format!("Updater not found at {}", bin.display()));
    }
    let output = Command::new(bin)
        .stdin(Stdio::null())
        .env("LFM3_UPDATER_GUI", "1")
        .output()
        .map_err(|e| format!("Could not start updater: {e}"))?;
    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr);
        let out = String::from_utf8_lossy(&output.stdout);
        let detail = if !err.trim().is_empty() {
            err.trim()
        } else {
            out.trim()
        };
        let detail = detail.lines().last().unwrap_or("").trim();
        if detail.is_empty() {
            return Err(format!("Updater exited with {}", output.status));
        }
        return Err(format!("Update failed: {detail}"));
    }
    match installed_lfm_version() {
        Some(installed) if !latest_is_newer(target_version, &installed) => Ok(()),
        _ => Err("Update wasn't installed. Please try again.".to_string()),
    }
}

fn build_companion(app: &Application) {
    let provider = CssProvider::new();
    provider.load_from_bytes(&glib::Bytes::from_static(CSS.as_bytes()));
    if let Some(display) = gtk::gdk::Display::default() {
        gtk::style_context_add_provider_for_display(
            &display,
            &provider,
            gtk::STYLE_PROVIDER_PRIORITY_USER,
        );
    }

    let window = ApplicationWindow::builder()
        .application(app)
        .title("LFM3 Companion")
        .default_width(1080)
        .default_height(720)
        .build();

    let root = GtkBox::new(Orientation::Vertical, 0);

    let header = GtkBox::new(Orientation::Horizontal, 8);
    header.add_css_class("companion-header");
    let title = Label::builder()
        .label("LFM3 Companion")
        .xalign(0.0)
        .hexpand(true)
        .build();
    title.add_css_class("md-h2");
    header.append(&title);
    let companion_settings = load_settings();
    let pin_check = gtk::CheckButton::with_label("Keep foreground (Ctrl+P)");
    pin_check.set_active(companion_settings.keep_foreground);
    header.append(&pin_check);
    let allow_all_check = gtk::CheckButton::with_label("Allow all commands (Ctrl+Shift+A)");
    allow_all_check.set_active(companion_settings.allow_all_commands);
    header.append(&allow_all_check);
    let refresh_button = Button::with_label("Refresh");
    header.append(&refresh_button);
    let open_button = Button::with_label("Open Input");
    header.append(&open_button);
    let maximize_button = Button::with_label("Maximize");
    header.append(&maximize_button);
    root.append(&header);

    // Unobtrusive update banner; hidden unless a newer, non-ignored release exists.
    let update_bar = GtkBox::new(Orientation::Vertical, 4);
    update_bar.add_css_class("update-bar");
    update_bar.set_visible(false);
    let update_row = GtkBox::new(Orientation::Horizontal, 8);
    let update_label = Label::builder().label("").xalign(0.0).hexpand(true).build();
    update_label.add_css_class("update-text");
    update_row.append(&update_label);
    let restart_button = Button::with_label("Restart");
    restart_button.add_css_class("smallbtn");
    restart_button.add_css_class("suggested-action");
    restart_button.set_visible(false);
    update_row.append(&restart_button);
    let download_button = Button::with_label("Download");
    download_button.add_css_class("smallbtn");
    update_row.append(&download_button);
    let ignore_button = Button::with_label("Ignore until next");
    ignore_button.add_css_class("smallbtn");
    update_row.append(&ignore_button);
    update_bar.append(&update_row);
    let update_status = Label::builder()
        .label("")
        .xalign(0.0)
        .wrap(true)
        .wrap_mode(pango::WrapMode::WordChar)
        .build();
    update_status.add_css_class("note");
    update_status.set_visible(false);
    update_bar.append(&update_status);
    root.append(&update_bar);

    let paned = gtk::Paned::new(Orientation::Horizontal);
    paned.set_vexpand(true);
    paned.set_position(320);

    let left_box = GtkBox::new(Orientation::Vertical, 2);
    left_box.set_margin_top(6);
    left_box.set_margin_bottom(6);
    left_box.set_margin_start(6);
    left_box.set_margin_end(6);
    let left_scroll = ScrolledWindow::builder()
        .hscrollbar_policy(PolicyType::Never)
        .vscrollbar_policy(PolicyType::Automatic)
        .min_content_width(280)
        .child(&left_box)
        .build();

    let right_box = GtkBox::new(Orientation::Vertical, 10);
    right_box.set_margin_top(14);
    right_box.set_margin_bottom(14);
    right_box.set_margin_start(16);
    right_box.set_margin_end(16);
    let right_scroll = ScrolledWindow::builder()
        .hscrollbar_policy(PolicyType::Never)
        .vscrollbar_policy(PolicyType::Automatic)
        .hexpand(true)
        .child(&right_box)
        .build();

    paned.set_start_child(Some(&left_scroll));
    paned.set_end_child(Some(&right_scroll));
    paned.set_resize_start_child(false);
    paned.set_shrink_start_child(false);
    root.append(&paned);
    window.set_child(Some(&root));

    let events = Rc::new(RefCell::new(load_events()));
    let view = Rc::new(RefCell::new(CompanionView::Actions));

    let render_right: Rc<dyn Fn()> = {
        let events = events.clone();
        let view = view.clone();
        let right_box = right_box.clone();
        let window = window.clone();
        Rc::new(move || {
            render_companion_right(&right_box, &events.borrow(), &view.borrow(), &window);
        })
    };

    let build_left: Rc<dyn Fn()> = {
        let events = events.clone();
        let view = view.clone();
        let left_box = left_box.clone();
        let render_right = render_right.clone();
        Rc::new(move || {
            while let Some(child) = left_box.first_child() {
                left_box.remove(&child);
            }
            let heading = Label::builder().label("History").xalign(0.0).build();
            heading.add_css_class("pane-title");
            left_box.append(&heading);

            let actions_button = Button::new();
            actions_button.add_css_class("conv-btn");
            let actions_label = Label::builder()
                .label("All actions")
                .xalign(0.0)
                .halign(Align::Start)
                .build();
            actions_button.set_child(Some(&actions_label));
            {
                let view = view.clone();
                let render_right = render_right.clone();
                actions_button.connect_clicked(move |_| {
                    *view.borrow_mut() = CompanionView::Actions;
                    render_right();
                });
            }
            left_box.append(&actions_button);

            let convs = companion_conversations(&events.borrow());
            if convs.is_empty() {
                let empty = Label::builder()
                    .label("No conversations yet.")
                    .xalign(0.0)
                    .build();
                empty.add_css_class("empty");
                left_box.append(&empty);
            }
            for (conv_id, time, question) in convs {
                let button = Button::new();
                button.add_css_class("conv-btn");
                let vbox = GtkBox::new(Orientation::Vertical, 1);
                let one_line: String = question
                    .replace('\n', " ")
                    .chars()
                    .take(70)
                    .collect();
                let snippet = if one_line.trim().is_empty() {
                    "(empty question)".to_string()
                } else {
                    one_line
                };
                let question_label = Label::builder()
                    .label(snippet)
                    .xalign(0.0)
                    .halign(Align::Start)
                    .ellipsize(pango::EllipsizeMode::End)
                    .build();
                question_label.add_css_class("conv-title");
                let time_label = Label::builder()
                    .label(format!("Conversation · {time}"))
                    .xalign(0.0)
                    .halign(Align::Start)
                    .build();
                time_label.add_css_class("conv-sub");
                vbox.append(&question_label);
                vbox.append(&time_label);
                button.set_child(Some(&vbox));
                {
                    let view = view.clone();
                    let render_right = render_right.clone();
                    let conv_id = conv_id.clone();
                    button.connect_clicked(move |_| {
                        *view.borrow_mut() = CompanionView::Conversation(conv_id.clone());
                        render_right();
                    });
                }
                left_box.append(&button);
            }
        })
    };

    build_left();
    render_right();

    {
        let events = events.clone();
        let build_left = build_left.clone();
        let render_right = render_right.clone();
        refresh_button.connect_clicked(move |_| {
            *events.borrow_mut() = load_events();
            build_left();
            render_right();
        });
    }
    {
        let pin_check = pin_check.clone();
        pin_check.connect_toggled(move |check| {
            let mut settings = load_settings();
            settings.keep_foreground = check.is_active();
            save_settings(&settings);
        });
    }
    {
        let allow_all_check = allow_all_check.clone();
        allow_all_check.connect_toggled(move |check| {
            let mut settings = load_settings();
            settings.allow_all_commands = check.is_active();
            save_settings(&settings);
        });
    }
    open_button.connect_clicked(move |_| {
        if let Ok(exe) = std::env::current_exe() {
            let _ = Command::new(exe).spawn();
        }
    });
    {
        let window = window.clone();
        let maximized = Rc::new(Cell::new(false));
        maximize_button.connect_clicked(move |button| {
            if maximized.get() {
                window.unfullscreen();
                maximized.set(false);
                button.set_label("Maximize");
            } else {
                window.fullscreen();
                maximized.set(true);
                button.set_label("Restore");
            }
        });
    }

    // Background release check: never touch GTK from the worker thread.
    let current_version = env!("CARGO_PKG_VERSION").to_string();
    {
        let update_bar = update_bar.clone();
        let update_label = update_label.clone();
        let download_button = download_button.clone();
        let ignore_button = ignore_button.clone();
        let restart_button = restart_button.clone();
        let update_status = update_status.clone();
        let window = window.clone();
        let ignored_version = companion_settings.ignored_update_version.clone();
        let current_for_check = current_version.clone();
        let (check_tx, check_rx) = async_channel::bounded::<Option<String>>(1);
        std::thread::spawn(move || {
            let latest = fetch_latest_release_tag();
            let ignored = if ignored_version.trim().is_empty() {
                None
            } else {
                Some(ignored_version.as_str())
            };
            let offer = latest
                .filter(|version| update_should_be_shown(version, &current_for_check, ignored));
            let _ = check_tx.send_blocking(offer);
        });
        let _ = glib::spawn_future_local(async move {
            let Ok(Some(version)) = check_rx.recv().await else {
                return;
            };
            let ignored_now = load_settings().ignored_update_version;
            let ignored = if ignored_now.trim().is_empty() {
                None
            } else {
                Some(ignored_now.as_str())
            };
            if !update_should_be_shown(&version, &current_version, ignored) {
                return;
            }
            update_label.set_label(&format!(
                "Update available: {version} (current v{current_version})"
            ));
            update_bar.set_visible(true);

            {
                let update_bar = update_bar.clone();
                let update_status = update_status.clone();
                let version = version.clone();
                ignore_button.connect_clicked(move |_| {
                    let mut settings = load_settings();
                    settings.ignored_update_version = version.clone();
                    save_settings(&settings);
                    update_bar.set_visible(false);
                    update_status.set_visible(false);
                });
            }
            {
                let download_widget = download_button.clone();
                let ignore_widget = ignore_button.clone();
                let restart_widget = restart_button.clone();
                let status_widget = update_status.clone();
                let label_widget = update_label.clone();
                let window_widget = window.clone();
                let version_widget = version.clone();
                download_button.connect_clicked(move |_| {
                    download_widget.set_sensitive(false);
                    ignore_widget.set_sensitive(false);
                    status_widget.set_label("Downloading update in the background…");
                    status_widget.set_visible(true);
                    let bin = auto_update_bin();
                    let target_version = version_widget.clone();
                    let (result_tx, result_rx) =
                        async_channel::bounded::<Result<(), String>>(1);
                    std::thread::spawn(move || {
                        let _ = result_tx.send_blocking(run_auto_update(&bin, &target_version));
                    });
                    let download_button = download_widget.clone();
                    let ignore_button = ignore_widget.clone();
                    let restart_button = restart_widget.clone();
                    let update_status = status_widget.clone();
                    let update_label = label_widget.clone();
                    let window = window_widget.clone();
                    let version = version_widget.clone();
                    let _ = glib::spawn_future_local(async move {
                        match result_rx.recv().await {
                            Ok(Ok(())) => {
                                update_label.set_label(&format!("Update installed: {version}"));
                                update_status.set_label(
                                    "Restart LFM3 Companion to use the new version.",
                                );
                                download_button.set_visible(false);
                                ignore_button.set_visible(false);
                                restart_button.set_visible(true);
                                {
                                    let window = window.clone();
                                    let update_status = update_status.clone();
                                    restart_button.connect_clicked(move |_| {
                                        let spawned = std::env::current_exe().and_then(|exe| {
                                            Command::new(exe)
                                                .arg("--companion")
                                                .spawn()
                                                .map(|_| ())
                                        });
                                        match spawned {
                                            Ok(()) => window.close(),
                                            Err(err) => update_status
                                                .set_label(&format!("Could not restart: {err}")),
                                        }
                                    });
                                }
                            }
                            Ok(Err(err)) => {
                                update_status.set_label(&err);
                                download_button.set_sensitive(true);
                                ignore_button.set_sensitive(true);
                            }
                            Err(_) => {
                                update_status.set_label(
                                    "Update failed: updater stopped unexpectedly.",
                                );
                                download_button.set_sensitive(true);
                                ignore_button.set_sensitive(true);
                            }
                        }
                    });
                });
            }
        });
    }

    window.present();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slash_commands_resolve_prefixes_and_ignore_leading_slash() {
        assert_eq!(resolve_slash_command("settings").unwrap().name, "settings");
        assert_eq!(resolve_slash_command("/settings").unwrap().name, "settings");
        assert_eq!(resolve_slash_command("KEYS").unwrap().name, "keys");
        assert_eq!(resolve_slash_command("cle").unwrap().name, "clear");
        assert_eq!(resolve_slash_command("  /he ").unwrap().name, "help");
        assert_eq!(resolve_slash_command("sett").unwrap().name, "settings");
        assert_eq!(resolve_slash_command("s").unwrap().name, "settings");
        assert_eq!(resolve_slash_command("c"), None); // clear/cloud are ambiguous
    }

    #[test]
    fn slash_command_suggestions_filter_and_include_api_commands() {
        assert!(slash_command_matches("").len() >= 8);
        let names: Vec<_> = slash_command_matches("k").iter().map(|s| s.name).collect();
        assert!(names.contains(&"keys"));
        let commands: Vec<_> = slash_command_matches("").iter().map(|s| s.name).collect();
        for expected in ["settings", "keys", "cloud", "clear", "help", "quit"] {
            assert!(commands.contains(&expected), "missing /{expected}");
        }
        assert!(slash_command_matches("zzz").is_empty());
    }

    #[test]
    fn settings_tabs_have_stable_stack_names() {
        assert_eq!(SettingsTab::General.name(), "general");
        assert_eq!(SettingsTab::CloudAi.name(), "cloud");
        assert_eq!(SettingsTab::Tools.name(), "tools");
    }

    #[test]
    fn tight_list_items_are_preserved() {
        let blocks = parse_markdown(
            "Found many files:\n\n- `a/one.txt`\n- two\n- **three**\n\nWould you like details?",
        );
        let items: Vec<&str> = blocks
            .iter()
            .filter_map(|b| match b {
                MdBlock::ListItem { text, marker, .. } => {
                    assert_eq!(marker, "•");
                    Some(text.as_str())
                }
                _ => None,
            })
            .collect();
        assert_eq!(items.len(), 3);
        assert!(items[0].contains("a/one.txt"), "{:?}", items);
        assert_eq!(items[1], "two");
        assert!(items[2].contains("<b>three</b>"), "{:?}", items);
        assert!(blocks
            .iter()
            .any(|b| matches!(b, MdBlock::Paragraph(p) if p.contains("Found many files"))));
        assert!(blocks
            .iter()
            .any(|b| matches!(b, MdBlock::Paragraph(p) if p.contains("Would you like details"))));
    }

    #[test]
    fn loose_and_ordered_lists_work() {
        let blocks = parse_markdown("1. first\n2. second\n\n- loose one\n\n- loose two\n");
        let items: Vec<(String, String)> = blocks
            .iter()
            .filter_map(|b| match b {
                MdBlock::ListItem { marker, text, .. } => {
                    Some((marker.clone(), text.clone()))
                }
                _ => None,
            })
            .collect();
        assert_eq!(items.len(), 4);
        assert_eq!(items[0], ("1.".to_string(), "first".to_string()));
        assert_eq!(items[1], ("2.".to_string(), "second".to_string()));
        assert_eq!(items[2], ("•".to_string(), "loose one".to_string()));
        assert_eq!(items[3], ("•".to_string(), "loose two".to_string()));
    }

    #[test]
    fn nested_list_parent_comes_before_children() {
        let blocks = parse_markdown(
            "Your **~/Downloads** folder contains:\n\n- `LiaomiShare` (directory)\n- Two JPEG files:\n  - `1797786825326.jpg`\n  - `1797787063540.jpg`\n\nLet me know if you'd like to view any of these.",
        );
        let items: Vec<(usize, String)> = blocks
            .iter()
            .filter_map(|b| match b {
                MdBlock::ListItem { indent, text, .. } => Some((*indent, text.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(items.len(), 4, "{items:?}");
        assert_eq!(items[0].0, 0);
        assert!(items[0].1.contains("LiaomiShare"), "{items:?}");
        assert_eq!(items[1].0, 0);
        assert!(items[1].1.contains("Two JPEG files"), "{items:?}");
        assert_eq!(items[2].0, 1);
        assert!(items[2].1.contains("1797786825326.jpg"), "{items:?}");
        assert_eq!(items[3].0, 1);
        assert!(items[3].1.contains("1797787063540.jpg"), "{items:?}");
    }

    #[test]
    fn fuzzy_score_matches_fzf_style_subsequences() {
        assert!(fuzzy_score("brave web browser", "bwb").is_some());
        assert!(fuzzy_score("brave web browser", "brwsr").is_some());
        assert!(fuzzy_score("calculator", "calc").unwrap() > fuzzy_score("calculator", "clr").unwrap());
        assert!(fuzzy_score("calculator", "xyz").is_none());
    }

    #[test]
    fn code_blocks_and_headings_parse() {
        let blocks = parse_markdown("## Title\n\n```bash\nls -la\n```\n\nUse `df -h` now.");
        assert!(matches!(&blocks[0], MdBlock::Heading { level: 2, text } if text == "Title"));
        assert!(matches!(&blocks[1], MdBlock::Code { lang, code } if lang == "bash" && code == "ls -la"));
        assert!(matches!(&blocks[2], MdBlock::Paragraph(p) if p.contains("<tt>df -h</tt>")));
    }

    #[test]
    fn history_navigation_walks_older_and_newer() {
        let ids = vec!["c".to_string(), "b".to_string(), "a".to_string()];
        // Default fresh conversation: Up opens the most recent past one, Down does nothing.
        assert_eq!(history_step(&ids, None, true), Some(Some("c".to_string())));
        assert_eq!(history_step(&ids, None, false), None);
        // Up walks older (higher index); stops at the oldest.
        assert_eq!(history_step(&ids, Some("c"), true), Some(Some("b".to_string())));
        assert_eq!(history_step(&ids, Some("b"), true), Some(Some("a".to_string())));
        assert_eq!(history_step(&ids, Some("a"), true), None);
        // Down walks newer; down past the most recent returns to a fresh blank conversation.
        assert_eq!(history_step(&ids, Some("a"), false), Some(Some("b".to_string())));
        assert_eq!(history_step(&ids, Some("b"), false), Some(Some("c".to_string())));
        assert_eq!(history_step(&ids, Some("c"), false), Some(None));
        // Empty history: nothing to browse either way.
        assert_eq!(history_step(&[], None, true), None);
        assert_eq!(history_step(&[], None, false), None);
    }

    #[test]
    fn conversation_ids_are_ordered_by_recent_activity() {
        let ev = |kind: &str, conv: Option<&str>| LogEvent {
            time: String::new(),
            kind: kind.to_string(),
            conversation: conv.map(str::to_string),
            text: String::new(),
            note: None,
            tps: None,
        };
        let events = vec![
            ev("question", Some("a")),
            ev("action", Some("a")),
            ev("question", Some("b")),
            ev("answer", Some("a")), // a becomes the most recent conversation
            ev("question", Some("")),
            ev("question", None),
            ev("question", Some("c")),
        ];
        assert_eq!(
            conversation_ids_newest_first(&events),
            vec!["c".to_string(), "a".to_string(), "b".to_string()]
        );
    }

    #[test]
    fn cloud_provider_list_starts_empty_until_user_adds_one() {
        let cfg = config::CloudConfig::default();
        let catalog = cloud::Catalog::default();
        assert!(cloud_key_provider_ids(&cfg, &catalog).is_empty());
        let mut cfg = cfg;
        cfg.set_api_key("openrouter", "sk-or-test-1234567890");
        let ids = cloud_key_provider_ids(&cfg, &catalog);
        assert_eq!(ids, vec!["openrouter".to_string()]);
    }

    #[test]
    fn version_comparison_is_numeric_semver() {
        use std::cmp::Ordering;
        assert!(latest_is_newer("v0.2.0", "0.1.0"));
        assert!(latest_is_newer("0.10.0", "0.9.9"));
        assert!(latest_is_newer("1.0", "0.99.99"));
        assert!(latest_is_newer("v0.2.0", "v0.2.0-rc.1"));
        assert!(!latest_is_newer("v0.2.0", "0.2.0"));
        assert!(!latest_is_newer("v0.1.0", "0.1.0"));
        assert!(!latest_is_newer("v0.1.9", "0.2.0"));
        assert!(!latest_is_newer("nightly", "0.1.0"));
        assert_eq!(
            compare_versions("v0.2.0+build5", "0.2.0"),
            Some(Ordering::Equal)
        );
        assert_eq!(
            compare_versions("1.0.0-alpha", "1.0.0-alpha.1"),
            Some(Ordering::Less)
        );
        assert_eq!(
            compare_versions("1.0.0-alpha.2", "1.0.0-alpha.10"),
            Some(Ordering::Less)
        );
    }

    #[test]
    fn ignored_update_hides_until_a_newer_release() {
        assert!(update_should_be_shown("v0.3.0", "0.1.0", None));
        assert!(!update_should_be_shown("v0.3.0", "0.1.0", Some("v0.3.0")));
        assert!(!update_should_be_shown("v0.3.0", "0.1.0", Some("0.3.0")));
        assert!(update_should_be_shown("v0.3.1", "0.1.0", Some("v0.3.0")));
        assert!(update_should_be_shown("v0.4.0", "0.1.0", Some("v0.3.0")));
        assert!(!update_should_be_shown("v0.3.0", "0.1.0", Some("v0.4.0")));
        assert!(!update_should_be_shown("v0.1.0", "0.1.0", None));
    }
}

#[derive(Clone, Copy, Debug)]
enum IpcCommand {
    Toggle,
    Show,
    Hide,
    Quit,
    Noop,
}

fn ipc_socket_path() -> PathBuf {
    let dir = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    dir.join("lfm3-gtk.sock")
}

/// Send a command to the already-running resident overlay. Returns false when
/// no instance is listening (so the caller should start normally).
fn send_ipc_command(command: &str) -> bool {
    let Ok(mut stream) = UnixStream::connect(ipc_socket_path()) else {
        return false;
    };
    let _ = stream.set_write_timeout(Some(Duration::from_millis(300)));
    stream
        .write_all(command.as_bytes())
        .and_then(|_| stream.write_all(b"\n"))
        .is_ok()
}

/// Listen for show/hide/toggle/quit commands from subsequent hotkey launches.
fn spawn_ipc_server(sender: async_channel::Sender<IpcCommand>) -> Option<PathBuf> {
    let path = ipc_socket_path();
    if path.exists() {
        let _ = fs::remove_file(&path);
    }
    let listener = match UnixListener::bind(&path) {
        Ok(listener) => listener,
        Err(err) => {
            eprintln!("Could not listen on {}: {err}", path.display());
            return None;
        }
    };
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
    }
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else {
                continue;
            };
            let mut buffer = [0u8; 32];
            let Ok(count) = stream.read(&mut buffer) else {
                continue;
            };
            let raw = String::from_utf8_lossy(&buffer[..count]).trim().to_ascii_lowercase();
            let command = match raw.as_str() {
                "show" | "open" => IpcCommand::Show,
                "hide" | "close" => IpcCommand::Hide,
                "toggle" => IpcCommand::Toggle,
                "quit" | "exit" => IpcCommand::Quit,
                _ => IpcCommand::Noop,
            };
            if sender.send_blocking(command).is_err() {
                break;
            }
        }
    });
    Some(path)
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // Prefer native Wayland whenever the session provides a Wayland display
    // (even if a parent shell exported GDK_BACKEND=x11). X11 is used only on
    // X11 sessions or when explicitly forced with LFM3_FORCE_X11=1.
    if std::env::var_os("WAYLAND_DISPLAY").is_some()
        && std::env::var_os("LFM3_FORCE_X11").is_none()
    {
        std::env::set_var("GDK_BACKEND", "wayland");
    } else if std::env::var_os("DISPLAY").is_some()
        && (std::env::var_os("WAYLAND_DISPLAY").is_none()
            || std::env::var_os("LFM3_FORCE_X11").is_some())
        && std::env::var_os("GDK_BACKEND").is_none()
    {
        std::env::set_var("GDK_BACKEND", "x11");
    }
    if args.first().map(String::as_str) == Some("--companion") {
        let app = Application::builder().application_id(COMPANION_APP_ID).build();
        app.connect_activate(build_companion);
        // GApplication would reject our custom --companion flag, so run with a
        // clean argv (program name only).
        let clean_args = ["lfm3-gtk"];
        let _ = app.run_with_args(&clean_args);
        return;
    }
    if args.first().map(String::as_str) == Some("--ask") {
        let question = args[1..].join(" ");
        let auto_approve = load_settings().allow_all_commands;
        match backend::ask_with_options(&[], &question, None, None, auto_approve) {
            Ok(result) => {
                println!("{}", result.answer);
                if let Some(note) = result.tools_note {
                    eprintln!("↳ {note}");
                }
                if let Some(note) = result.tldr_note {
                    eprintln!("↳ {note}");
                }
                if let Some(tps) = result.tokens_per_second {
                    eprintln!("↳ {tps:.0} tok/s");
                }
                for report in &result.search_reports {
                    eprintln!("↳ HTML report: {report}");
                }
            }
            Err(err) => {
                eprintln!("Error: {err}");
                std::process::exit(1);
            }
        }
        return;
    }
    if args.first().map(String::as_str) == Some("--help")
        || args.first().map(String::as_str) == Some("-h")
    {
        println!("Usage: lfm3-gtk               # toggle the overlay input bar");
        println!("       lfm3-gtk --toggle      # toggle show/hide on the resident overlay");
        println!("       lfm3-gtk --show        # show the resident overlay");
        println!("       lfm3-gtk --hide        # hide the resident overlay");
        println!("       lfm3-gtk --service     # start resident hidden (for autostart)");
        println!("       lfm3-gtk --quit        # quit the resident overlay");
        println!("       lfm3-gtk --companion   # open the history / actions companion");
        println!("       lfm3-gtk --ask Q…     # ask one question in the terminal");
        println!(
            "Overlay keys: Tab Apps/AI · ↑/↓ conversation history (AI) · Ctrl+P pin/keep foreground · Ctrl+Shift+A allow all commands · Ctrl+M companion · Esc close"
        );
        println!(
            "Profiles (auto-selected): quick · detailed · deep (thinking on) · creative — prefix a question with /quick, /detailed, /deep or /creative to force one"
        );
        println!("Slash commands: /settings (tabs: General, Cloud AI, Tools), /keys, /cloud, /clear, /apps, /ai, /pin, /allow, /help, /quit");
        return;
    }

    // Resident overlay commands. When an overlay is already running, the
    // hotkey invocation just sends an IPC command and exits immediately.
    let mut start_hidden = false;
    match args.first().map(String::as_str) {
        Some("--service") | Some("--daemon") => {
            if send_ipc_command("noop") {
                return;
            }
            start_hidden = true;
        }
        Some("--toggle") => {
            if send_ipc_command("toggle") {
                return;
            }
        }
        Some("--show") => {
            if send_ipc_command("show") {
                return;
            }
        }
        Some("--hide") => {
            let _ = send_ipc_command("hide");
            return;
        }
        Some("--quit") => {
            let _ = send_ipc_command("quit");
            return;
        }
        None => {
            if send_ipc_command("toggle") {
                return;
            }
        }
        Some(_) => {}
    }

    let (ipc_tx, ipc_rx) = async_channel::unbounded();
    let socket_path = spawn_ipc_server(ipc_tx);

    // Launcher overlay: skip GApplication's D-Bus single-instance wait. Our
    // own Unix-socket IPC handles toggling the resident process.
    let app = Application::builder()
        .application_id(APP_ID)
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    let window_holder: Rc<RefCell<Option<ApplicationWindow>>> = Rc::new(RefCell::new(None));
    let ipc_rx_for_activate = ipc_rx.clone();
    app.connect_activate(move |app| {
        if let Some(window) = window_holder.borrow().as_ref() {
            window.present();
            position_overlay(window);
            return;
        }
        let window = build_ui(app, start_hidden, ipc_rx_for_activate.clone());
        *window_holder.borrow_mut() = Some(window);
    });
    let clean_args = ["lfm3-gtk"];
    let _ = app.run_with_args(&clean_args);
    if let Some(path) = socket_path {
        let _ = fs::remove_file(path);
    }
}
