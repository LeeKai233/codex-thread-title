#!/usr/bin/env bash
set -euo pipefail

plugin_root=$(CDPATH= cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
template="$plugin_root/systemd/codex-thread-title.service.in"
config_root="${XDG_CONFIG_HOME:-$HOME/.config}"
unit_dir="$config_root/systemd/user"
unit_path="$unit_dir/codex-thread-title.service"

mkdir -p "$unit_dir"
python3 - "$template" "$unit_path" "$plugin_root" <<'PY'
from pathlib import Path
import sys

template, target, plugin_root = map(Path, sys.argv[1:])
value = template.read_text(encoding="utf-8").replace("@PLUGIN_ROOT@", str(plugin_root))
target.write_text(value, encoding="utf-8")
PY

systemctl --user daemon-reload
systemctl --user enable --now codex-thread-title.service
printf 'Installed %s\n' "$unit_path"
