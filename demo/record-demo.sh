#!/usr/bin/env bash
set -Eeuo pipefail

script_path=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)/$(basename -- "${BASH_SOURCE[0]}")
repo_root=$(cd -- "$(dirname -- "$script_path")/.." && pwd)
plugin_script="$repo_root/plugins/codex-thread-title/scripts/codex_thread_title.py"
cast_path="$repo_root/demo/thread-title-demo.cast"
gif_path="$repo_root/demo/thread-title-demo.gif"
codex_bin=$(command -v codex || true)
session_name="codex-thread-title-demo-$$"
pane_id=""
tracked_session_id=""
demo_interval=10
terminal_cols=120
terminal_rows=34

first_prompt="For the Codex Thread Title plugin demo, run exactly 'sleep 30' as your first action so this recording can observe the active turn. Then reply exactly 'README phase complete'. Do not inspect or modify files."
second_prompt="Switch focus to test coverage and CI reliability. Run exactly 'sleep 30' as your first action, then inspect tests and .github/workflows/ci.yml read-only. Do not modify files."

fail() {
    printf 'record-demo: %s\n' "$*" >&2
    exit 1
}

need_command() {
    command -v "$1" >/dev/null 2>&1 || fail "missing command: $1"
}

cleanup() {
    if [[ -n "${session_name:-}" ]] && tmux has-session -t "$session_name" 2>/dev/null; then
        tmux kill-session -t "$session_name" 2>/dev/null || true
    fi
}

state_snapshot() {
    python3 - "$pane_id" "$tracked_session_id" <<'PY'
import json
import os
import sys
from pathlib import Path

pane_id = sys.argv[1]
session_hint = sys.argv[2]
codex_home = Path(os.environ.get("CODEX_HOME", "~/.codex")).expanduser()
roots = []
configured = os.environ.get("PLUGIN_DATA")
if configured:
    roots.append(Path(configured).expanduser())
roots.extend(codex_home.joinpath("plugins", "data").glob("*"))
state_home = Path(os.environ.get("XDG_STATE_HOME", "~/.local/state")).expanduser()
roots.append(state_home / "codex-thread-title")

seen = set()
matches = []
for root in roots:
    root = root.resolve() if root.exists() else root
    if root in seen:
        continue
    seen.add(root)
    for path in root.glob("thread-title-state/*.json"):
        try:
            value = json.loads(path.read_text(encoding="utf-8"))
        except (OSError, json.JSONDecodeError):
            continue
        if value.get("tmux_pane_id") == pane_id or (
            session_hint and value.get("session_id") == session_hint
        ):
            matches.append((str(value.get("updated_at", "")), path, value))

if not matches:
    raise SystemExit(1)

_, path, value = max(matches, key=lambda item: item[0])
fields = (
    str(path.parent.parent),
    str(value.get("session_id", "")),
    str(value.get("title", "")),
    str(value.get("title_source", "")),
    str(value.get("active_turn", False)).lower(),
)
print("\t".join(fields))
PY
}

read_snapshot() {
    local snapshot
    snapshot=$(state_snapshot 2>/dev/null || true)
    if [[ -z "$snapshot" ]]; then
        return 1
    fi
    IFS=$'\t' read -r data_root session_id title title_source active_turn <<<"$snapshot"
    return 0
}

pane_title() {
    tmux display-message -p -t "$pane_id" '#{pane_title}' 2>/dev/null || printf 'Codex demo pane'
}

render_snapshot() {
    local phase=$1
    local title_value=${2:-}
    local progress=${3:-}
    local live_pane_title
    live_pane_title=$(pane_title)

    printf '\033[2J\033[H'
    printf '\033[1;36m CODEX THREAD TITLE \033[0m  \033[2m%s\033[0m\n' "$phase"
    printf '\033[2m demo interval: %ss | default: 15min | pane: %s\033[0m\n' "$demo_interval" "$live_pane_title"
    if [[ -n "$progress" ]]; then
        printf '\033[1;33m %-18s \033[0m %s\n' "AUTO-REFRESH" "$progress"
    else
        printf '\033[1;33m %-18s \033[0m %s\n' "THREAD TITLE" "$title_value"
    fi
    printf '\033[2m%s\033[0m\n\n' '------------------------------------------------------------------------'
    tmux capture-pane -e -p -t "$pane_id" -S "-$((terminal_rows - 8))" -E - 2>/dev/null \
        | tail -n "$((terminal_rows - 8))" || true
}

wait_for_first_summary() {
    local deadline=$((SECONDS + 180))
    while ((SECONDS < deadline)); do
        if read_snapshot && [[ "$title_source" == "model-first-prompt" && -n "$title" ]]; then
            return 0
        fi
        sleep 1
    done
    return 1
}

wait_for_idle() {
    local deadline=$((SECONDS + 180))
    while ((SECONDS < deadline)); do
        if read_snapshot && [[ "$active_turn" == "false" ]]; then
            return 0
        fi
        sleep 1
    done
    return 1
}

wait_for_periodic_summary() {
    local previous_title=$1
    local deadline=$((SECONDS + 120))
    while ((SECONDS < deadline)); do
        if read_snapshot && [[ "$title_source" == "model-periodic-summary" && "$title" != "$previous_title" ]]; then
            return 0
        fi
        sleep 1
    done
    return 1
}

send_prompt() {
    local prompt=$1
    tmux send-keys -t "$pane_id" -l "$prompt"
    tmux send-keys -t "$pane_id" Enter
    local deadline=$((SECONDS + 5))
    while ((SECONDS < deadline)); do
        if read_snapshot && [[ "$active_turn" == "true" ]]; then
            return 0
        fi
        sleep 0.5
    done
    # Codex can still be leaving its startup screen when the first Enter arrives.
    tmux send-keys -t "$pane_id" Enter
}

queue_targeted_periodic_summary() {
    local data_root_value=$1
    local session_id_value=$2
    PLUGIN_DATA="$data_root_value" CODEX_THREAD_TITLE_SUMMARY_INTERVAL_SECONDS="$demo_interval" \
        TMUX_PANE="$pane_id" python3 - "$plugin_script" "$session_id_value" "$pane_id" <<'PY'
import importlib.util
import os
import sys
from pathlib import Path

script_path = Path(sys.argv[1]).resolve()
session_id = sys.argv[2]
pane_id = sys.argv[3]
spec = importlib.util.spec_from_file_location("codex_thread_title_demo", script_path)
if spec is None or spec.loader is None:
    raise SystemExit("cannot load thread-title script")
module = importlib.util.module_from_spec(spec)
sys.modules[spec.name] = module
spec.loader.exec_module(module)
root = module.plugin_data()

# Re-anchor the demo state to the pane this recorder created before claiming.
owner = module.capture_runtime_owner(session_id, "")
if owner:
    def refresh_owner(value):
        value.update(owner)
        return value, None
    module.update_state(root, session_id, refresh_owner)

job = module.claim_state_job(root, session_id, kind="periodic-summary")
if job is None:
    raise SystemExit("periodic summary is not due or the demo turn is no longer active")
module.enqueue_job(root, job)
PY
}

capture_demo() {
    trap cleanup EXIT
    trap 'exit 130' INT TERM

    local codex_command
    codex_command=$(printf '%q' "$codex_bin")
    tmux new-session -d -s "$session_name" -x "$terminal_cols" -y "$terminal_rows" -c "$repo_root" \
        "exec $codex_command --no-alt-screen -s read-only -a never"
    pane_id=$(tmux display-message -p -t "$session_name:0.0" '#{pane_id}')
    tmux set-option -t "$session_name" status-left ' CODEX THREAD TITLE ' \
        && tmux set-option -t "$session_name" status-right ' demo | #{pane_title} ' \
        && tmux set-option -t "$session_name" status-style 'bg=#161b22,fg=#c9d1d9' \
        && tmux set-option -t "$session_name" status-left-length 40 \
        && tmux set-option -t "$session_name" status-right-length 100 \
        && tmux set-option -t "$session_name" automatic-rename off \
        && tmux rename-window -t "$session_name:0" demo

    sleep 2
    render_snapshot 'FIRST PROMPT' 'waiting for model summary'
    send_prompt "$first_prompt"

    if ! wait_for_first_summary; then
        render_snapshot 'FAILED' 'model-first-prompt was not observed'
        fail 'timed out waiting for the first model title; verify hook trust and provider access'
    fi
    local first_title=$title
    local first_session_id=$session_id
    local first_data_root=$data_root
    tracked_session_id=$first_session_id
    render_snapshot 'FIRST MODEL TITLE' "$first_title"

    if ! wait_for_idle; then
        render_snapshot 'FAILED' 'first turn did not finish'
        fail 'timed out waiting for the first Codex turn to finish'
    fi

    send_prompt "$second_prompt"
    local countdown=10
    while ((countdown > 0)); do
        local bar
        bar=$(printf '%*s' "$((10 - countdown))" '' | tr ' ' '#')
        bar+=$(printf '%*s' "$countdown" '' | tr ' ' '.')
        render_snapshot 'SECOND PHASE' "$first_title" "[$bar] ${countdown}s"
        sleep 1
        countdown=$((countdown - 1))
    done

    render_snapshot 'SUMMARY QUEUED' "$first_title" '[##########] summarizing current dialogue'
    if ! queue_targeted_periodic_summary "$first_data_root" "$first_session_id"; then
        render_snapshot 'FAILED' 'periodic summary could not be queued'
        fail 'could not queue the targeted periodic summary'
    fi

    if ! wait_for_periodic_summary "$first_title"; then
        render_snapshot 'FAILED' 'model-periodic-summary was not observed'
        fail 'timed out waiting for the periodic model title'
    fi
    render_snapshot 'UPDATED MODEL TITLE' "$title"
    sleep 3
}

record_demo() {
    need_command tmux
    need_command python3
    need_command asciinema
    need_command agg
    [[ -n "$codex_bin" ]] || fail 'missing command: codex'
    [[ -f "$plugin_script" ]] || fail "plugin script not found: $plugin_script"

    mkdir -p "$repo_root/demo"
    local capture_command
    capture_command=$(printf '%q --capture' "$script_path")
    asciinema rec --overwrite --quiet --env TERM --title 'Codex Thread Title demo' \
        --idle-time-limit 2 --cols "$terminal_cols" --rows "$terminal_rows" \
        --command "$capture_command" "$cast_path"

    rm -f "$gif_path"
    agg --font-size 16 --fps-cap 20 --idle-time-limit 2 --last-frame-duration 3 \
        "$cast_path" "$gif_path"
    printf 'cast: %s\n' "$cast_path"
    printf 'gif:  %s\n' "$gif_path"
}

case "${1:-}" in
    --capture)
        capture_demo
        ;;
    "")
        record_demo
        ;;
    *)
        printf 'Usage: %s\n' "$script_path"
        printf '       %s --capture  # internal asciinema target\n' "$script_path"
        exit 2
        ;;
esac
