# Codex Thread Title

[English](README.md) | [简体中文](README.zh-CN.md)

Codex Thread Title keeps terminal work readable by assigning a short title to
each Codex thread. It uses the first user request for an immediate local title,
then can refresh the title periodically as the active work changes.

## Why this exists

When I use Codex CLI inside tmux with thread titles enabled, the default title
is the current session UUID. Unlike the web app, each conversation is not
automatically summarized (and, honestly, the web app's summaries are pretty
terrible anyway).

After `codex resume`, that leaves a wall of UUIDs. You have to press `Ctrl+E`
to expand the selected session before you can tell what it contains. Codex CLI
does provide `/rename`, but if an AI is already doing the thinking, why should
I manually name every session? That is a ridiculous job for the human.

So I built this hook to remove the whole nuisance: it summarizes the first
request, refreshes the title as the work changes, and keeps tmux sessions
legible. In other words, become the lord of your own cyber-farm. Crack your
whip!

This repository is a Codex plugin and a small repository marketplace. The
runtime is the `codex-thread-title` Rust binary and supports Windows x64, Linux x64, and
WSL x64. tmux is optional: titles and scheduling work without it, while tmux
metadata can improve ownership diagnostics on Linux.

Each Codex session is isolated by `CODEX_HOME`, repository path, and an optional
runtime id. This prevents two Windows Terminal tabs, WSL shells, or checkout
directories from sharing title state. Windows uses a private loopback
app-server and the official `codex --remote` client; Linux/WSL keeps the
existing Unix app-server daemon path.

## Demo

<p align="center">
  <img src="demo/thread-title-demo.gif" alt="Codex Thread Title tmux demo" width="900">
</p>

The recording is a real pixel capture of the bottom-left pane in a temporary
2x2 window inside the attached Windows Terminal Preview session. It preserves
the live WSL terminal background, font, Codex TUI, pane title, and tmux status
bar. An extra terminal row above the pane keeps the title clear of the crop,
and a thin, vertically padded red outline follows the changing thread-title
field. The title changes from the first prompt to the current second-phase
dialogue; the GIF accelerates the two real-pixel segments to less than ten
seconds, while the cast keeps the original terminal timing.

The reproducible recorder leaves existing windows and panes untouched. It
requires the Rust `codex-thread-title` binary on `PATH` (or
`CODEX_THREAD_TITLE_BINARY`), plus `tmux`, `codex`, `asciinema`, `ffmpeg`,
`ffprobe`, `jq`, PowerShell, and a Windows `ffmpeg.exe` build with `gdigrab`
support. The plugin must be enabled and trusted in Codex:

```sh
./demo/record-demo.sh --client /dev/pts/0 --reference-pane %3
```

The recorder defaults to the plugin's local summary mode so the demo remains
reproducible without an external provider quota. Set
`CODEX_THREAD_TITLE_DEMO_SUMMARY_MODE=auto` to exercise the configured model
provider instead. Keep Windows Terminal Preview visible while recording.

The raw recording is available as [`demo/thread-title-demo.cast`](demo/thread-title-demo.cast)
and can be replayed with `asciinema play demo/thread-title-demo.cast`.

## Install from GitHub

Install the matching `codex-thread-title` release first. On WSL/Linux:

```sh
curl -fsSL https://raw.githubusercontent.com/LeeKai233/codex-thread-title/main/install.sh | bash
```

On Windows PowerShell:

```powershell
irm https://raw.githubusercontent.com/LeeKai233/codex-thread-title/main/install.ps1 | iex
```

The installers verify the SHA256 file shipped with each GitHub Release and
place `codex-thread-title`/`codex-thread-title.exe` in the user-local bin directory. Then add the
repository marketplace and install the plugin:

```sh
codex plugin marketplace add LeeKai233/codex-thread-title
codex plugin add codex-thread-title@codex-thread-title
```

Open `/hooks` in Codex, review and trust the two `codex-thread-title` command hooks, then
start a new thread. Plugin-bundled hooks are not trusted automatically after
install.

The command names have separate jobs:

| Command | Role |
| --- | --- |
| `codex-thread-title hook ...` | The hook runtime that Codex starts for `UserPromptSubmit` and `Stop`. |
| `codex-thread-title scheduler` | The background worker started by the hooks. |
| `codex-thread-title windows ...` | An optional Windows launcher; it starts `codex --remote` with a private app-server. |

You do not run the `hook` command manually. A normal WSL/Linux `codex` session uses
the hook runtime from `PATH`; the `windows` command is only for native Windows
Terminal sessions.

After upgrading from a pre-0.2.0 checkout, install the new binary and reinstall
the plugin so Codex refreshes its cached `hooks.json`. The old `ctcodex` binary
is not used by the new plugin.

## Local development install

From a checkout of this repository:

```sh
codex plugin marketplace add /absolute/path/to/codex-thread-title
codex plugin add codex-thread-title@codex-thread-title
```

After changing the plugin, refresh the configured marketplace, reinstall the
plugin, and start a new thread so Codex loads the new plugin cache. For local
binary development, use `cargo build --release` and put
`target/release/codex-thread-title` (or `codex-thread-title.exe`) on `PATH`.

## Configuration

The default mode uses a model summary when the active Codex provider and its
configured environment key are available. Otherwise it uses a local title and
continues without an error. Settings can be placed in:

`$XDG_CONFIG_HOME/codex-thread-title/config.toml` on Linux/WSL, or
`%APPDATA%\\codex-thread-title\\config.toml` on Windows.

Environment variables named `CODEX_THREAD_TITLE_*` override file settings.
See [`config.example.toml`](config.example.toml) for the supported file keys.
Useful settings include the title language, model, provider, API base, API-key
variable, summary mode, refresh interval, maximum title length, and state
retention. `auto` mode uses the first configured Codex provider whose key is
available and falls back to a local title when no key is present. `local` mode
never makes a provider request.

`max_title_length` is a soft target, not a truncation boundary: complete phrases
may exceed it when needed, up to the default 64-character safety limit (or a
larger explicitly configured maximum). An oversized model result is discarded
so the previous title remains intact.

Model summaries send a clipped dialogue excerpt to the configured provider and
consume provider tokens. Local titles do not make network requests. API keys
are read from the environment only.

## Optional persistent scheduler

The plugin automatically starts one persistent `codex-thread-title scheduler` from hook
activity. The scheduler is guarded by a cross-platform data-directory lock, so
repeated hook events do not create a process per event. Linux users who prefer
an always-on user service can install the versioned unit from
`plugins/codex-thread-title/systemd/` with the included installer. Windows does
not require a service: each `codex-thread-title windows` owns its loopback app-server.

Use the diagnostic command when checking a local installation:

```sh
codex-thread-title doctor --json
```

The installers restart any managed scheduler after replacing the binary. If you
upgrade a binary manually, run `codex-thread-title scheduler --restart` so the
long-lived process does not keep executing the previous release.

## Development

```sh
cargo fmt --all -- --check
cargo test --locked
cargo build --release
```

The runtime, hooks, tests, CI, and demo are implemented in Rust. tmux remains
optional: it can provide pane metadata for ownership diagnostics, but titles
and scheduling work without it.

## Data locations

The plugin reads Codex configuration and session data through `CODEX_HOME`,
but writes its own state, jobs, logs, and scheduler/claim locks
under `PLUGIN_DATA` or the platform user-state fallback. Within that directory
the Rust runtime uses `workspaces/<hash>/` partitions derived from
`CODEX_HOME`, cwd, and `CODEX_THREAD_TITLE_RUNTIME`. Runtime data is never
committed to this repository. The `doctor` command prints the active workspace
key and both roots so a misplaced deployment is visible.

On first access, a legacy `thread-title-state/*.json` file whose cwd matches
the current workspace is copied into the new partition and moved under
`thread-title-state/migrated/`.

## Windows mode

Use the wrapper when starting Codex from Windows Terminal:

```powershell
codex-thread-title windows
codex-thread-title windows resume <thread-id>
```

The wrapper starts `codex app-server --listen ws://127.0.0.1:0`, passes its
assigned loopback URL to `codex --remote`, and exports it to hooks. Closing the
Codex process also closes that app-server. A normal WSL `codex` command keeps
using the existing Unix socket daemon; `codex-thread-title windows` is optional there.

`codex-thread-title config ensure-title` adds `spinner`, `thread`, and `project` only when
they are missing from Codex's `[tui].terminal_title`; existing title fields are
preserved.

Queries are workspace-local by default. Use `codex-thread-title list --all`,
`codex-thread-title find --all <text>`, or `codex-thread-title resume --all <title>` when you need to
search every isolated tab/repository under the same `PLUGIN_DATA` root.
