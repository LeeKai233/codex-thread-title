#!/usr/bin/env bash
set -euo pipefail

plugin_root=$(CDPATH= cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
template="$plugin_root/systemd/codex-thread-title.service.in"
config_root="${XDG_CONFIG_HOME:-$HOME/.config}"
unit_dir="$config_root/systemd/user"
unit_path="$unit_dir/codex-thread-title.service"
runtime_bin="$(command -v codex-thread-title || true)"

if [[ -z "$runtime_bin" ]]; then
    printf 'codex-thread-title is not installed; run ./install.sh first\n' >&2
    exit 1
fi

mkdir -p "$unit_dir"
sed "s|@RUNTIME_BIN@|$runtime_bin|g" "$template" > "$unit_path"

systemctl --user daemon-reload
systemctl --user enable --now codex-thread-title.service
printf 'Installed %s\n' "$unit_path"
