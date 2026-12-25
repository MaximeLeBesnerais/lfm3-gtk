# lfm3-gtk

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
    dialog to set the Exa API key and enable/disable tools (see Settings).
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
  `~/.config/lfm3-gtk/config.json`, chmod 600 when it holds the Exa key).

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
- **Tools** — checkbox per built-in tool. Unchecked tools are removed from the
  tool list sent to the model, refused by `run_tool`, and listed as disabled in
  the system prompt. Changes apply to the next question.
- **Cancel / Save** (Esc closes; the config is written atomically, directory
  0700 / file 0600 when a key is present).

`~/.config/lfm3-gtk/config.json` (default location, XDG-aware) holds all
personal settings:

```json
{
  "keep_foreground": false,
  "allow_all_commands": false,
  "exa_api_key": "exa-...",
  "disabled_tools": ["run_terminal"],
  "profiles": {
    "creative": { "temperature": 0.8 }
  }
}
```

`keep_foreground` and `allow_all_commands` are toggled by `Ctrl+P`,
`Ctrl+Shift+A`, or the companion checkboxes; `/settings` edits the Exa key and
disabled tools. Environment variables are never required except the optional
`EXA_API_KEY` override.

## Build / install

Runtime/build dependencies on Debian/Ubuntu-based systems:

```bash
sudo apt install build-essential cargo libgtk-4-dev libwebkitgtk-6.0-dev \
  libnotify-bin tealdeer fzf ripgrep
```

```bash
cargo build --release
sudo install -m755 target/release/lfm3-gtk /usr/local/bin/lfm3-gtk
sudo install -m755 packaging/lfm3-companion /usr/local/bin/lfm3-companion
install -Dm644 lfm3-gtk.desktop ~/.local/share/applications/lfm3-gtk.desktop
install -Dm644 packaging/lfm3-companion.desktop ~/.local/share/applications/lfm3-companion.desktop
update-desktop-database ~/.local/share/applications
```

Backend: a local `llama-server` (llama.cpp with Vulkan/CUDA) serving LFM3 on
`http://127.0.0.1:9931` (OpenAI-compatible `/v1/chat/completions`). See
`packaging/lfm3.service.example` for a systemd unit template — edit the
`User=`/`Group=` and model paths for your machine. The model files are not
included; point the unit at your local GGUF(s). XWayland (`DISPLAY=:0`) is
needed for overlay positioning; network is used for weather and Exa web search;
`crontab` is used by the cron tools.

## CLI mode

```bash
lfm3-gtk                 # open the overlay
lfm3-gtk --companion     # open the history/actions companion
lfm3-gtk --ask "what's the weather in Berlin?"
```

Debug window positioning with `LFM3_DEBUG_POS=1 lfm3-gtk`.

## License

MIT — see [LICENSE](LICENSE).
