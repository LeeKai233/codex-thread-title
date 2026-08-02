# Changelog

## Unreleased

- Kept generated titles as complete task phrases: the configured maximum is a
  soft target, with a default 64-character safety limit and fallback instead
  of mid-phrase truncation.
- Removed the legacy runtime, tests, CI matrix, and demo helpers so the plugin
  is implemented and shipped entirely in Rust.

## 0.2.0

- Replaced the hook runtime with the cross-platform Rust `codex-thread-title` binary.
- Renamed the old `ctcodex` runtime to `codex-thread-title`; the Windows-only
  launcher is now the explicit `codex-thread-title windows` mode.
- Added Windows x64 launcher support using a private loopback app-server and
  `codex --remote`.
- Added workspace-scoped state partitions, portable locking, migration of the
  previous flat state directory, installers, checksums, and release CI.
- Kept Linux/WSL Unix-socket app-server support and local provider fallback.

## 0.1.0

- Initial public Codex plugin packaging.
- First-prompt local titles with optional model summaries.
- Periodic scheduler with retry backoff and bounded local state.
- Separate plugin data/config paths from `CODEX_HOME`.
- Automatic single-instance scheduler startup, local provider fallback, and `doctor` diagnostics.
