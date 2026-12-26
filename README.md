# lfm3-gtk

Created by [MaximeLeBesnerais](https://github.com/MaximeLeBesnerais), with
contributions from the LFM3 Ask contributors.

A Spotlight/Raycast-style launcher overlay for the local LFM3-1.7B service
(`http://127.0.0.1:9931`, llama.cpp + DFlash2), plus a companion app for
history, actions and settings.

## Behaviour

- **App launcher mode (default):** searchable list of installed applications
  (GIO `AppInfo`, icons + descriptions) using **fzf-style fuzzy matching**
  (e.g. `bwb` → Brave Web Browser). The list shows **at most 7 rows** (~326 px)
  at once, then scrolls (selection keeps the row in view). Type to filter,
  `Up`/`Down` to select, `Enter` or click to launch, `Esc` or click-outside to
  dismiss.
- **AI mode:** click the **Apps** pill or press `Tab` to switch. Same bar is a
  chat input for the local model (short history, tools, Markdown answers).
  `Tab` switches back to Apps; keyboard focus returns to the entry after each
  answer. **Switching Apps ↔ AI never erases the typed text** — whatever is in
  the entry is kept in both directions.
- **Overlay appearance:** a transparent surface covering the work area with a
  700 px wide, **100% opaque** input bar fixed at ~30% of the monitor height
  (its center around 35% from the top). The app list / AI transcript sits
  directly **below the bar**; the bar never moves when the list filters or
  answers arrive. Uses XWayland (`GDK_BACKEND=x11`) for positioning + ARGB,
  and sets EWMH `_NET_WM_WINDOW_TYPE_UTILITY` + `_NET_WM_STATE_SKIP_TASKBAR`,
  `SKIP_PAGER`, `ABOVE` so it does not appear in the dock, taskbar, pager or
  Alt-Tab. Dialogs also get `ABOVE` and share the transparent window class so
  they sit correctly over the overlay.
- **AI mode layout:** the input bar stays at the top; user/assistant messages
  render in a scrollable card below it with the **same 7-row cap (~326 px)**,
  then scroll independently. New answers auto-scroll to the bottom; the mouse
  wheel scrolls the transcript while the bar stays fixed.
- **Live progress inline in the input bar:** while a request runs, the entry
  is replaced by a status line that updates as tools execute, e.g.
  `LFM is thinking…` → `LFM is looking at the 7-day weather forecast for
  Berlin…` → `LFM is checking tldr for \`df\`…` → `LFM is reviewing the
  results…` → `LFM is writing the answer…`. Confirm-required tools show
  `LFM is waiting for your approval to run this terminal command…`. Existing
  answers remain visible below; the entry returns (with the tok/s readout)
  when the answer is ready.
- **Dismiss:** pressing `Esc`, clicking outside the bar/card, or the window
  losing keyboard focus closes it. There is no Esc button; a small dim
  `NN tok/s` readout (from llama-server timings) sits at the right end of the
  bar after an AI answer.
- **Keyboard shortcuts in the overlay:**
  - `Tab` — switch Apps ↔ AI (text preserved)
  - `Up` / `Down` in **AI mode** — browse past conversations: `Up` goes to
    older conversations, `Down` goes to newer ones. The default state is a
    fresh conversation with a bare input area (no transcript); pressing
    `Down` past the most recent past conversation returns to that blank,
    fresh-conversation state. Loading a past conversation shows its
    transcript below the bar and makes it the active context, so follow-up
    questions continue it.
  - `Ctrl+P` — **pin / keep foreground**: the overlay stops closing on focus
    loss, and its X11 input region is restricted to the visible panel so clicks
    outside pass through to other apps. Persisted in `config.json`; a small
    `pinned` hint appears in the bar.
  - `Ctrl+Shift+A` — toggle **allow all commands** mode (see below). Persisted
    in `config.json`; a small `allow all` hint appears in the bar while on.
  - `Ctrl+M` — open the **companion app** on the history/actions view and close
    the overlay.
  - Type **`/settings`** in the input bar and press Enter — open the Settings
    dialog to set API keys (Exa, and optional cloud AI providers such as
    Kimi/Moonshot and OpenCode Zen), choose a cloud provider/model, and
    enable/disable tools (see Settings).
  - `Esc` — close.
- Desktop entry for the overlay has `NoDisplay=true` (not in the app grid);
  bind a shortcut (e.g. `Super+Space`) to `/usr/local/bin/lfm3-gtk`. The
  companion has its own visible app-grid entry **LFM3 Companion**
  (`/usr/local/bin/lfm3-companion`).
- Launching `lfm3-gtk` again while open brings the existing window to front.

## History, actions log and companion app

- Every AI turn is persisted to `~/.local/share/lfm3-gtk/events.jsonl`:
  `question`, live `action` events (each `LFM is …` progress line, tool use,
  approvals/denials and app launches), and `answer` (with tools note + tok/s).
- **The overlay always opens on a new conversation in AI mode**: a bare input
  area with no previous transcript. Past conversations are recalled on demand
  with `Up` (older) / `Down` (newer) in AI mode, ordered by most recent
  activity; a recalled conversation is shown below the bar and follow-up
  questions continue it (and move it to the most recent position). `Down` past
  the newest past conversation returns to the fresh blank conversation.
- **Companion app** (`lfm3-companion` / `lfm3-gtk --companion`, also `Ctrl+M`
  from the overlay): a normal 1080×720 window with:
  - left **History** list: `All actions` plus every past conversation (newest
    first) — clicking one renders its full Q&A/Markdown conversation on the
    right; `All actions` lists the chronological action log with timestamps;
  - **Keep input foreground (Ctrl+P)** checkbox (writes the same setting the
    overlay uses);
  - **Refresh**, **Open Input** (spawns the overlay), and **Maximize /
    Restore** (fullscreen toggle to read a conversation large).
- Data files in `$XDG_DATA_HOME/lfm3-gtk/` (default `~/.local/share/lfm3-gtk/`):
  `events.jsonl` (history + actions), `notes.md` (from `save_note`), and
  `searches/*.html`/`.json` (from `web_search`).
- Settings/config live in `$XDG_CONFIG_HOME/lfm3-gtk/config.json` (default
  `~/.config/lfm3-gtk/config.json`, chmod 600 whenever it holds an API key).
  The models.dev provider/model catalog is cached at
  `$XDG_CACHE_HOME/lfm3/models.dev.json` (default
  `~/.cache/lfm3/models.dev.json`).

## Markdown + commands

- Markdown rendering: headings, bold/italic/strike, links (http/https only),
  inline code, tight/loose bullet and ordered lists, rules, fenced code blocks.
- Shell code blocks get **Copy** and **Run…** buttons. **Run…** opens a
  confirmation dialog with the exact command; after clicking **Run** it runs
  with `timeout 30s bash -lc` as the user and shows status + output.

## Tools available to the model

1. `search_files(query, limit)` — search file/folder names under `$HOME`.
   Substring ranking first, then an **fzf fallback** (`fzf --filter=QUERY
   --scheme=path` over the indexed paths) so abbreviations/typos like `cttsnd`
   still find `thumbnail`. (`fzf` and `ripgrep` are installed system-wide; `rg`
   is also available through `run_readonly`.)
2. `read_file(path, max_lines)` — read text files under `$HOME` (max 300 lines
   / 24 KiB); outside-home, sensitive and binary files blocked.
3. `run_readonly(command)` — whitelisted read-only commands only: `cd, pwd,
   ls, cat, head, tail, wc, stat, file, find, grep, rg, du, df, free, uname,
   whoami, id, date, which, realpath, readlink, basename, dirname, sort, cut,
   tr, tree, lsblk, uptime, ps, hostname, groups, nproc, lscpu, lspci, lsusb,
   ip` (read-only `ip` queries only: `ip addr`, `ip link`, `ip route`,
   `ip neigh`, `ip rule`, `ip tunnel` with `show`/`list`/`get`; mutating verbs
   like `set`/`add`/`del`/`flush`, `-batch`, and exec-capable objects like
   `netns`/`tuntap`/`vrf` are rejected).
   argv execution (never a shell), no pipes/redirects/`;`/globs/`$`; up to 3
   commands chained with `&&` (`cd DIR && ls -la`); `cd` persists; sensitive
   paths and write/exec flags blocked; recursive `grep/rg/find` can't start at
   whole `$HOME` or `/`; 10 s timeout; 8 KiB output cap; unquoted paths with
   spaces are re-joined when they match an existing path.
4. `tldr_lookup(command)` — local tldr page for a base command. The system
   prompt tells the model to call it before suggesting any command and match
   the suggestion to the page. Tool notes show `↳ tools: tldr checked \`df\``.
5. `open_app(name)` — open an installed desktop application via GIO (matches
   name/description). On success the overlay closes so the app is visible.
6. `get_weather(location?, days?)` — current conditions + daily forecast from
   open-meteo (1–7 days; default 3, pass `days=7` for a weekly outlook):
   condition, min/max temp, precipitation chance/amount; auto-detects location
   via wttr.in when empty. Needs network.
7. `get_system_info()` — OS, kernel, hostname, uptime, CPU, memory, load,
   battery, root disk usage, user folders with exact paths (Desktop, Documents,
   Downloads, Music, Pictures, Videos, Public, Templates), network interfaces
   with addresses, active VPN connection (WireGuard/OpenVPN/tun/PPP detected
   via interface name and NetworkManager), default route, internet source IP,
   desktop/session.
8. `get_current_time()` — current local date, time, timezone, weekday.
9. `fetch_url(url)` — fetch an http/https page and return title + readable
   text (up to ~3500 chars); rejects non-http(s) URLs and whitespace.
10. `open_path(target)` — open an http/https URL or a file/folder under `$HOME`
    with `xdg-open`; sensitive paths blocked; overlay closes after opening.
11. `send_notification(title, message)` — desktop notification via
    `notify-send`.
12. `calculate(expression)` — exact arithmetic via `bc -l`; only digits and
    `+ - * / ( ) . % ^` allowed.
13. `save_note(text)` — append a timestamped note to
    `~/.local/share/lfm3-gtk/notes.md` (read back with `read_file`).
14. `run_terminal(command)` — runs a shell command via `timeout 30s bash -lc`
    and returns output. **Requires explicit Allow/Deny confirmation** in a modal
    dialog (title + exact command); denied commands are not run and the model is
    told not to retry.
15. `manage_cron(action, …)` — `list` shows the user's crontab (no approval);
    `add` (5-field schedule + single-line command + optional name) and `remove`
    (pattern) edit it with `crontab -` after **Allow/Deny** confirmation.
    Schedule is validated; `%` in commands is rejected.
16. `web_search(query, max_results?, recent_days?)` — Exa AI web search for
    **recent news/current info** (not weather — that's `get_weather`) and
    **complex research topics**. Returns titles, URLs, dates and snippets to
    the model, and saves a formatted local HTML results page plus JSON:
    `~/.local/share/lfm3-gtk/searches/<timestamp>-<slug>.html` / `.json` (and
    `latest.html`). The page is shown to the user in a WebKitGTK window titled
    **LFM3 Web Results**; the overlay hides while that window is open and comes
    back with the answer when it is closed (Esc or window close). `recent_days`
    (1–365) filters by publication date and switches Exa from cheap `lite` to
    fresher `auto`; "latest/recent/news/current/today/this week" in the query
    also infers a window if the model forgets it. The API key is read from
    the `EXA_API_KEY` environment variable or `exa_api_key` in
    `~/.config/lfm3-gtk/config.json` (set it in `/settings`); it is never
    logged. CLI `--ask` prints the report path. Building needs
    `libwebkitgtk-6.0-dev` (runtime `libwebkitgtk-6.0-4`).

Tool notes under answers distinguish successful calls from rejected/denied
ones, e.g. `↳ tools: did not run \`touch …\`` or `↳ tools: added cronjob`.

## Standard user folders

The model is told the real, existing user folders on this computer in a
"Known user folders" section appended to the system prompt (built from
`~/.config/user-dirs.dirs` plus a case-insensitive scan of `$HOME`) and in
`get_system_info()` output, e.g. `- Downloads: ~/Downloads`. It is instructed
to use those exact paths because Linux paths are case-sensitive — so "move
this to Downloads" targets `~/Downloads`, not a newly invented `~/downloads`.
The same exact paths are listed in `README`'s tool section above.

## Profiles: thinking, verbosity, temperature and multiple models

A profile adapts model settings to what you asked for; it is chosen automatically from the wording of the question (and can be forced with a leading slash directive):

| Profile | Auto-selected for | Thinking | Temp | Answer / tool budget | Behaviour |
|---|---|---|---|---|---|
| `quick` | default, commands, chit-chat, "briefly" | off | 0.1 | 2048 / 4096 | 1-2 sentence answers |
| `detailed` | "explain", "in detail", "guide", "what is…" | off | 0.2 | 2048 / 4096 | structured answer up to ~250 words |
| `deep` | "why", "debug", "plan", "design", "compare", "analyze", "solve", "step by step" | **on** | 0.1 | 3072 / 5120 | careful reasoning + thorough answer (~350 words) |
| `creative` | "write/create … poem, story, essay, lyrics, article…" | off | 0.7 | 3072 / 5120 | full-length original content, ignores the brevity rule |

- **Forcing a profile:** start the question with `/quick`, `/detailed`, `/deep` or `/creative` (e.g. `/deep explain X`); the prefix is stripped before the model sees it. Unknown `/...` text (paths) is left untouched.
- **Thinking:** the deep profile sends `chat_template_kwargs: {"enable_thinking": true}` per request (no server restart); the model's `reasoning_content` is separated and never shown in the answer. Live status shows `LFM is thinking deeply…`.
- **Multiple models / endpoints:** each profile can be pointed at a different model or llama-server URL through the optional `"profiles"` object in `~/.config/lfm3-gtk/config.json` (fields can be partial):
  ```json
  {
    "profiles": {
      "deep":     {"url": "http://127.0.0.1:9931", "model": "lfm3-1.7b", "thinking": true, "temperature": 0.1},
      "creative": {"url": "http://127.0.0.1:9932", "model": "some-4b-model", "thinking": false, "temperature": 0.8},
      "quick":    {"max_answer_tokens": 1024}
    }
  }
  ```
  Supported keys: `url` (base URL of a llama-server, e.g. a second service on another port), `model` (alias the server expects — with llama-server router mode `--models-dir DIR --models-max 2`, the same port serves several GGUFs and this picks one), `thinking`, `temperature`, `max_answer_tokens`, `max_tool_tokens`. Unset fields keep the defaults from the table.
- With only LFM3 installed, all profiles share the local `lfm3.service` on `127.0.0.1:9931`; adding a second model is just another GGUF + service (or router entry) referenced from the config's `profiles` object.

## Model response budgets

- Final-answer turns are capped at **2048 tokens** (`MAX_ANSWER_TOKENS`).
- Tool-call turns (e.g. a `run_terminal` heredoc that writes a file) get a
  larger **4096-token** budget (`MAX_TOOL_TURN_TOKENS`).
- The llama-server context is **16384** tokens (`--ctx-size` in
  `lfm3.service`); both budgets are clamped to the context remaining after a
  conservative prompt estimate so prompt + response never overflow.
- If a tool call is cut off by the length limit (`finish_reason == "length"`),
  it is **never executed** (it could be an incomplete command); the model is
  told to retry with a shorter command or split the content into `cat >>`
  chunks. Up to 6 tool rounds are allowed.

## Safety model

- The model has no direct shell/write access except through the tools above.
- `run_terminal` and cron `add`/`remove` block on a modal Allow/Deny dialog; in
  CLI mode (`lfm3-gtk --ask`) those tools are refused because there is no
  approval UI. `open_app`, weather, file/read-only and tldr tools run directly.
- Running a suggested command from a code block still requires an explicit
  click on Run… plus confirmation in the dialog.
- **Allow all commands mode** (`Ctrl+Shift+A` in the overlay, or the
  **Allow all commands (Ctrl+Shift+A)** checkbox in the companion window;
  persisted as `"allow_all_commands"` in `config.json`, default off):
  - `run_terminal` and cron `add`/`remove` run immediately without the
    Allow/Deny dialog (progress shows `LFM is running a terminal command…`).
  - Clicking **Run…** on a suggested code block starts the command right away;
    the dialog only reports "Running command…" and shows the output (no extra
    confirmation click).
  - `lfm3-gtk --ask` also honours the persisted setting: when on, confirmation-
    gated tools run instead of being refused.
  - A small `allow all` hint is shown at the right end of the overlay bar while
    the mode is on.

## Settings (`/settings`)

Type `/settings` in the input bar (Apps or AI mode) and press Enter:

- **Exa API key** — masked entry, saved as `exa_api_key` in
  `~/.config/lfm3-gtk/config.json` (blank clears it; the `EXA_API_KEY`
  environment variable takes precedence if set).
- **Cloud AI (optional)** — off by default; the local LFM3 model at
  `127.0.0.1:9931` remains the default and automatic offline fallback.
  - Toggle **Use cloud AI when online…** to route chats to a cloud provider
    only when the internet is reachable and a key is available. Offline, with
    no key, with cloud AI disabled, or on a cloud connectivity/rate-limit/5xx
    failure, requests fall back to the local model automatically.
  - **Provider** selection: `Auto` (first provider with a saved key, order:
    Kimi/Moonshot AI `moonshotai` → Kimi China `moonshotai-cn` → OpenCode Zen
    `opencode` → other saved providers), or pick a provider explicitly.
  - **Model** selection: `Default` (recommended model from models.dev) or a
    specific model from the provider's list. Provider/model changes apply to
    the next question. Verified base URLs and models from
    `https://models.dev/api.json`:
    - `moonshotai` — `https://api.moonshot.ai/v1` (and `moonshotai-cn` —
      `https://api.moonshot.cn/v1`), e.g. `kimi-k3.1-pro`, `kimi-k2.7-code`,
      `kimi-k2.6`.
    - `opencode` — `https://opencode.ai/inference/openai/v1`, e.g.
      `kimi-k3.1-pro`, `kimi-k3.1-pro-fast`, `kimi-k2.6`.
  - **Cloud API keys** — one masked row per provider with `Saved: sk-…1234
    (N chars)` or `Not saved`; paste a new key to replace it (blank keeps the
    current key), or click **Clear** to delete it. A generic **Add key for
    another models.dev provider** row accepts any provider id present in
    models.dev; reopen `/settings` afterwards to select it and its models.
    Keys are saved under `cloud_ai.api_keys` keyed by provider id in
    `~/.config/lfm3-gtk/config.json` (mode 0600), are never displayed in full
    or logged, and are masked in config debug output. Standard environment
    variables (`MOONSHOT_API_KEY`, `OPENCODE_API_KEY`, or the provider's
    `env` name from models.dev) are used as fallbacks when no saved key exists;
    a saved key wins.
  - **Catalog refresh** — `models.dev/api.json` is fetched in a background
    thread with a short timeout (8 s total / 4 s connect) on startup and when
    `/settings` opens if the cache is missing or older than 24 h, written
    atomically to `~/.cache/lfm3/models.dev.json`. If the network/cache is
    unavailable, a bundled list for Kimi/Moonshot and OpenCode Zen is used;
    the GTK main thread never waits on the network.
- **Tools** — checkbox per built-in tool. Unchecked tools are removed from the
  tool list sent to the model, refused by `run_tool`, and listed as disabled in
  the system prompt. Changes apply to the next question.
- **Cancel / Save** (Esc closes; the config is written atomically, directory
  0700 / file 0600 when any key is present).

`~/.config/lfm3-gtk/config.json` (default location, XDG-aware) holds all
personal settings:

```json
{
  "keep_foreground": false,
  "allow_all_commands": false,
  "exa_api_key": "exa-...",
  "cloud_ai": {
    "enabled": true,
    "provider": "opencode",
    "model": "kimi-k3.1-pro",
    "api_keys": {
      "moonshotai": "sk-...",
      "opencode": "sk-..."
    }
  },
  "disabled_tools": ["run_terminal"],
  "profiles": {
    "creative": { "temperature": 0.8 }
  }
}
```

`keep_foreground` and `allow_all_commands` are toggled by `Ctrl+P`,
`Ctrl+Shift+A`, or the companion checkboxes; `/settings` edits API keys,
cloud provider/model and disabled tools. Environment variables are optional
(`EXA_API_KEY`, `MOONSHOT_API_KEY`, `OPENCODE_API_KEY`). The cloud route uses
standard OpenAI-compatible `/chat/completions` requests (`Authorization:
Bearer …`, `stream: false`) with the same 16 tool definitions; tool-call
arguments and reasoning fields are normalized so tool calls, web search and
overlay actions keep working with cloud responses.

## Build / install

Runtime/build dependencies on Debian/Ubuntu-based systems:

```bash
sudo apt install build-essential cargo libgtk-4-dev libwebkitgtk-6.0-dev \
  libnotify-bin tealdeer fzf ripgrep
```

Build and test locally:

```bash
cargo test --locked
cargo build --release --locked
```

For a no-root install, use the binary release installer below (or copy
`target/release/lfm3-gtk` and the wrappers/desktop entries from `packaging/`
to `~/.local/bin` and `~/.local/share/applications`, updating `Exec=` paths).

### Binary releases (no root)

Published releases provide `lfm3-linux-x86_64.tar.gz` (binary, wrappers
`lfm3-companion` and `lfm3-ask`, desktop entries, `packaging/lfm3.service.example`,
optional `packaging/download-models.py` / updater / resident-overlay units,
`install.sh`, `VERSION`, `LICENSE`, `README.md`) and `SHA256SUMS` on GitHub.
Download, verify and install under `~/.local`:

```bash
curl -fsSLO https://github.com/MaximeLeBesnerais/lfm3-gtk/releases/latest/download/lfm3-linux-x86_64.tar.gz
curl -fsSLO https://github.com/MaximeLeBesnerais/lfm3-gtk/releases/latest/download/SHA256SUMS
sha256sum -c --ignore-missing SHA256SUMS
tar -xzf lfm3-linux-x86_64.tar.gz
./lfm3-linux-x86_64/install.sh
```

The installer unpacks the release into
`~/.local/lib/lfm3/releases/<tag>-<sha12>`, atomically switches
`~/.local/lib/lfm3/current` (keeping the previous release for rollback), and
creates user-level symlinks and desktop entries in `~/.local/bin` and
`~/.local/share/applications`. `LFM3_RUNTIME`, `XDG_BIN_HOME` and
`XDG_DATA_HOME` override the target directories.

### Automatic updates

`packaging/lfm3-auto-update` (installed as `~/.local/bin/lfm3-auto-update`) is a
quiet user-level updater. It checks only GitHub `/releases/latest`, installs
only strictly newer semver tags, verifies `SHA256SUMS`, validates the archive,
atomically switches `current`, keeps one previous release, and skips a failed
release until a newer one is published. Optional user timer units are in
`packaging/lfm3-auto-update.service` and `packaging/lfm3-auto-update.timer`:

```bash
install -Dm644 packaging/lfm3-auto-update.service ~/.config/systemd/user/lfm3-auto-update.service
install -Dm644 packaging/lfm3-auto-update.timer ~/.config/systemd/user/lfm3-auto-update.timer
systemctl --user daemon-reload
# Enable once a release is published:
# systemctl --user enable --now lfm3-auto-update.timer
```

### Resident overlay service (optional)

The overlay can stay running in the background and only show/hide its window,
so Super+Space toggles it over IPC instead of starting a new process each time:

```bash
install -Dm644 packaging/lfm3-gtk.service ~/.config/systemd/user/lfm3-gtk.service
systemctl --user daemon-reload
systemctl --user enable --now lfm3-gtk.service
```

`lfm3-gtk` toggles the resident overlay; `lfm3-gtk --show`, `--hide`, `--service`
(start hidden for autostart) and `--quit` are also available. Native Wayland is
preferred (layer-shell when the compositor supports it, otherwise a regular
borderless ARGB window — not xdg fullscreen, which GNOME backs with an opaque
black curtain); `LFM3_FORCE_X11=1` forces the X11/XWayland path.

### Model provisioning

The backend needs two GGUF files from ModelScope/HuggingFace (same repo names):

| Role | File | Size | Source repo |
|---|---|---|---|
| Main model | `LFM3-1.7B-QAD-Q4_0.gguf` | 1,049,615,680 bytes (~1.0 GiB) | `LiquidAI/LFM3-1.7B-GGUF` |
| Drafter (`--spec-draft-model`) | `LFM3-1.7B-DFlash2-Q8_0.gguf` | 368,525,024 bytes (~352 MiB) | `LiquidAI/LFM3-1.7B-DFlash2-GGUF` |

`packaging/download-models.py` is a user-level (no `sudo`) provisioning script
meant to be run during install/upgrade, before starting `lfm3.service`.
`install.sh` runs it automatically (set `LFM3_SKIP_MODELS=1` to skip):

```bash
python3 packaging/download-models.py            # provision / verify both models
python3 packaging/download-models.py --dry-run  # show plan, URLs and curl commands
# optional system-wide command name:
sudo install -Dm755 packaging/download-models.py /usr/local/bin/lfm3-provision-models
lfm3-provision-models
```

- **Existing models are never re-downloaded.** It checks each model in
  `--model-dir` (default `$LFM3_MODEL_DIR` or `$XDG_DATA_HOME/lfm3/models` =
  `~/.local/share/lfm3/models`), any extra `--search-dir`, and
  `/opt/lfm3/models` (disable with `--no-system-search`). A file that exists,
  is non-empty, and matches the expected size (or is a large file with `GGUF`
  magic) is reported as installed and skipped. If both models already live in
  `/opt/lfm3/models`, the script prints their paths and exits `0` immediately
  without any network access.
- **Automatic mirror selection with fallback.** When something is missing it
  sends short HEAD-only probes to both sources for each missing model
  (latency + HTTP availability) and downloads from the fastest reachable one.
  ModelScope URLs use
  `https://www.modelscope.cn/models/<repo>/resolve/master/<file>`, HuggingFace
  URLs use `https://huggingface.co/<repo>/resolve/main/<file>`. Use
  `--source modelscope` or `--source huggingface` to prefer one explicitly; if
  it fails, the other source is tried automatically. `--timeout SECONDS`
  adjusts the HEAD probe timeout.
- **Resumable and verified.** Downloads use `curl -C -` into
  `<file>.part` in the target directory, so interrupted downloads resume on
  the next run (also across mirror fallback). Each finished file is checked for
  expected size and `GGUF` magic, then atomically renamed to its final name.
  Partial `.part` files are kept on failure for the next attempt.
- **Output** lists all candidate URLs, probe results, the selected source and
  fallback order, the destination paths, and finally the exact paths to use in
  `lfm3.service`. If it reports `~/.local/share/lfm3/models/...` instead of
  `/opt/lfm3/models/...`, adjust `--model` and `--spec-draft-model` in the
  unit to match. `--quiet` suppresses curl's progress output.

Backend: a local `llama-server` (llama.cpp with Vulkan/CUDA) serving LFM3 on
`http://127.0.0.1:9931` (OpenAI-compatible `/v1/chat/completions`). See
`packaging/lfm3.service.example` for a systemd unit template — edit the
`User=`/`Group=` and model paths for your machine. The model files are not
included; provision them with `packaging/download-models.py` (or point the
unit at your local GGUF(s)). XWayland (`DISPLAY=:0`) is
needed for overlay positioning; network is used for weather, Exa web search,
the optional background models.dev catalog refresh, and optional cloud AI
when configured; `crontab` is used by the cron tools.

## CLI mode

```bash
lfm3-gtk                 # open the overlay
lfm3-gtk --companion     # open the history/actions companion
lfm3-gtk --ask "what's the weather in Berlin?"
```

Debug window positioning with `LFM3_DEBUG_POS=1 lfm3-gtk`.

## License

MIT — Copyright (c) 2026 MaximeLeBesnerais and LFM3 Ask contributors. See
[LICENSE](LICENSE).
