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

This repository is a Codex plugin and a small repository marketplace. It is
intended for Linux and WSL with Python 3.11 or newer. tmux is optional, but it
improves process-to-pane ownership checks.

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
requires `tmux`, `codex`, `asciinema`, `ffmpeg`, `ffprobe`, `jq`, PowerShell,
and a Windows `ffmpeg.exe` build with `gdigrab` support. The plugin must be
enabled and trusted in Codex:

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

Add the repository marketplace and install the plugin:

```sh
codex plugin marketplace add LeeKai233/codex-thread-title
codex plugin add codex-thread-title@codex-thread-title
```

Open `/hooks` in Codex, review and trust the two command hooks, then start a
new thread. Plugin-bundled hooks are not trusted automatically after install.

## Local development install

From a checkout of this repository:

```sh
codex plugin marketplace add /absolute/path/to/codex-thread-title
codex plugin add codex-thread-title@codex-thread-title
```

After changing the plugin, refresh the configured marketplace, reinstall the
plugin, and start a new thread so Codex loads the new plugin cache.

## Configuration

The default mode uses a model summary when the active Codex provider and its
configured environment key are available. Otherwise it uses a local title and
continues without an error. Settings can be placed in:

`$XDG_CONFIG_HOME/codex-thread-title/config.toml`

Environment variables named `CODEX_THREAD_TITLE_*` override file settings.
See [`config.example.toml`](config.example.toml) for the supported file keys.
Useful settings include the title language, model, provider, API base, API-key
variable, summary mode, refresh interval, maximum title length, and state
retention. `auto` mode uses the first configured Codex provider whose key is
available and falls back to a local title when no key is present. `local` mode
never makes a provider request.

Model summaries send a clipped dialogue excerpt to the configured provider and
consume provider tokens. Local titles do not make network requests. API keys
are read from the environment only.

## Optional persistent scheduler

The plugin automatically starts one persistent scheduler from hook activity.
The scheduler is guarded by a data-directory lock, so repeated hook events do
not create a process per event. Linux users who prefer an always-on user
service can install the versioned unit from
`plugins/codex-thread-title/systemd/` with the included installer.

Use the diagnostic command when checking a local installation:

```sh
python3 plugins/codex-thread-title/scripts/codex_thread_title.py doctor --json
```

## Development

```sh
python3 -m unittest discover -s tests -p 'test_*.py' -v
python3 -m compileall -q plugins tests
ruff check plugins tests
```

The plugin uses only the Python standard library at runtime.

## Data locations

The plugin reads Codex configuration and session data through `CODEX_HOME`,
but writes its own state, jobs, logs, scheduler lock, and provider health data
under `PLUGIN_DATA` or the user state fallback. Runtime data is never
committed to this repository. The `doctor` command prints both roots so a
misplaced deployment is visible.
