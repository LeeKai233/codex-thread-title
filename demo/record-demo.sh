#!/usr/bin/env bash
set -Eeuo pipefail

script_path=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)/$(basename -- "${BASH_SOURCE[0]}")
repo_root=$(cd -- "$(dirname -- "$script_path")/.." && pwd)
region_script="$repo_root/demo/windows-terminal-region.ps1"
plugin_script="$repo_root/plugins/codex-thread-title/scripts/codex_thread_title.py"
cast_path="$repo_root/demo/thread-title-demo.cast"
gif_path="$repo_root/demo/thread-title-demo.gif"
codex_bin=$(command -v codex || true)
asciinema_bin=$(command -v asciinema || true)
ffmpeg_bin=$(command -v ffmpeg || true)
ffprobe_bin=$(command -v ffprobe || true)
windows_ffmpeg=$(command -v ffmpeg.exe || true)
powershell_bin=$(command -v powershell.exe || true)
wslpath_bin=$(command -v wslpath || true)

demo_interval=10
demo_summary_mode=${CODEX_THREAD_TITLE_DEMO_SUMMARY_MODE:-local}
title_context_height=16
title_box_start_column=44
title_box_vertical_margin=5
title_box_line_width=1
title_box_padding=4
client_tty=""
reference_pane=""
session_name=""
original_window=""
original_pane=""
demo_window=""
demo_pane=""
temp_root=""
cast_temp=""
segment_one=""
segment_two=""
segment_one_processed=""
segment_two_processed=""
joined_video=""
gif_temp=""
screen_pid=""
screen_fd=""
teardown_done=0
data_root=""
session_id=""
title=""
title_source=""
active_turn=""
first_title=""
periodic_title=""
capture_x=0
capture_y=0
capture_w=0
capture_h=0
capture_title=""
capture_dpi=96
capture_cell_width=""
record_started_at=0

first_prompt="For the Codex Thread Title plugin demo, run exactly 'sleep 30' as your first action so this recording can observe the active turn. Then reply exactly 'README phase complete'. Do not inspect or modify files."
second_prompt="Switch focus to test coverage and CI reliability. Run exactly 'sleep 30' as your first action, then inspect tests and .github/workflows/ci.yml read-only. Do not modify files."

fail() {
    printf 'record-demo: %s\n' "$*" >&2
    exit 1
}

need_command() {
    command -v "$1" >/dev/null 2>&1 || fail "missing command: $1"
}

usage() {
    cat <<EOF
Usage: $script_path [--check] [--client TTY] [--reference-pane PANE]

  --check                   Validate WSL, Windows Terminal, tmux, and ffmpeg only.
  --client TTY              Select an attached tmux client, for example /dev/pts/0.
  --reference-pane PANE     Use a known pane when multiple Codex panes exist.
EOF
}

state_snapshot() {
    python3 - "$demo_pane" "$session_id" "$first_prompt" "$record_started_at" <<'PY'
import json
import os
import sys
from pathlib import Path

pane_id = sys.argv[1]
session_hint = sys.argv[2]
prompt_hint = sys.argv[3]
minimum_mtime = float(sys.argv[4] or 0)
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
            if path.stat().st_mtime < minimum_mtime:
                continue
        except OSError:
            continue
        try:
            value = json.loads(path.read_text(encoding="utf-8"))
        except (OSError, json.JSONDecodeError):
            continue
        if (
            value.get("tmux_pane_id") == pane_id
            or (session_hint and value.get("session_id") == session_hint)
            or (not session_hint and value.get("first_user_prompt") == prompt_hint)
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
    [[ -n "$snapshot" ]] || return 1
    IFS=$'\t' read -r data_root session_id title title_source active_turn <<<"$snapshot"
    return 0
}

wait_for_first_summary() {
    local deadline=$((SECONDS + 180))
    while ((SECONDS < deadline)); do
        if read_snapshot && [[ "$title_source" =~ ^(model-first-prompt|local-fallback)$ && -n "$title" ]]; then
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
        if read_snapshot && [[ "$title_source" =~ ^(model-periodic-summary|local-fallback)$ && "$title" != "$previous_title" ]]; then
            return 0
        fi
        sleep 1
    done
    return 1
}

send_prompt() {
    local prompt=$1
    tmux send-keys -t "$demo_pane" -l "$prompt"
    tmux send-keys -t "$demo_pane" Enter
    local deadline=$((SECONDS + 30))
    local retry_at=$((SECONDS + 5))
    local retried=0
    while ((SECONDS < deadline)); do
        if read_snapshot && [[ "$active_turn" == "true" ]]; then
            return 0
        fi
        if ((retried == 0 && SECONDS >= retry_at)); then
            tmux send-keys -t "$demo_pane" Enter
            retried=1
        fi
        sleep 0.5
    done
    return 1
}

wait_for_initial_state() {
    local deadline=$((SECONDS + 90))
    while ((SECONDS < deadline)); do
        if read_snapshot && [[ -n "$session_id" ]]; then
            return 0
        fi
        sleep 1
    done
    return 1
}

queue_targeted_periodic_summary() {
    local data_root_value=$1
    local session_id_value=$2
    PLUGIN_DATA="$data_root_value" CODEX_THREAD_TITLE_SUMMARY_INTERVAL_SECONDS="$demo_interval" \
        CODEX_THREAD_TITLE_SUMMARY_MODE="$demo_summary_mode" \
        TMUX_PANE="$demo_pane" python3 - "$plugin_script" "$session_id_value" <<'PY'
import importlib.util
import sys
import types
from pathlib import Path

script_path = Path(sys.argv[1]).resolve()
session_id = sys.argv[2]
spec = importlib.util.spec_from_file_location("codex_thread_title_demo", script_path)
if spec is None or spec.loader is None:
    raise SystemExit("cannot load thread-title script")
module = importlib.util.module_from_spec(spec)
sys.modules[spec.name] = module
spec.loader.exec_module(module)
root = module.plugin_data()

owner = module.capture_runtime_owner(session_id, "")
if owner:
    def refresh_owner(value):
        value.update(owner)
        return value, None
    module.update_state(root, session_id, refresh_owner)

job = module.claim_state_job(root, session_id, kind="periodic-summary")
if job is None:
    raise SystemExit("periodic summary is not due or the demo turn is no longer active")
job_path = root / module.JOB_DIR_NAME / f"{session_id}-periodic-summary-demo-{module.time.time_ns()}.json"
module.atomic_write_json(job_path, job)
module.worker_command(types.SimpleNamespace(job=str(job_path)))
PY
}

run_first_summary_worker() {
    local data_root_value=$1
    local session_id_value=$2
    PLUGIN_DATA="$data_root_value" CODEX_THREAD_TITLE_SUMMARY_MODE="$demo_summary_mode" \
        TMUX_PANE="$demo_pane" python3 - "$plugin_script" "$session_id_value" <<'PY'
import importlib.util
import sys
import types
from pathlib import Path

script_path = Path(sys.argv[1]).resolve()
session_id = sys.argv[2]
spec = importlib.util.spec_from_file_location("codex_thread_title_demo_first", script_path)
if spec is None or spec.loader is None:
    raise SystemExit("cannot load thread-title script")
module = importlib.util.module_from_spec(spec)
sys.modules[spec.name] = module
spec.loader.exec_module(module)
root = module.plugin_data()
state_path = module.state_path(root, session_id)
state = module.load_json(state_path)
if not state:
    raise SystemExit("first-summary state is not available")
if state.get("first_summary_at") and state.get("title"):
    raise SystemExit(0)

owner = module.capture_runtime_owner(session_id, str(state.get("cwd") or ""))
if owner:
    def refresh_owner(value):
        value.update(owner)
        return value, None
    module.update_state(root, session_id, refresh_owner)
    state = module.load_json(state_path)

job_path = next(
    iter(sorted((root / module.JOB_DIR_NAME).glob(f"{session_id}-first-summary-*.json"))),
    None,
)
if job_path is None:
    queued_at = module.parse_epoch(state.get("first_summary_queued_at"))
    if queued_at:
        job = {
            "kind": "first-summary",
            "session_id": session_id,
            "prompt": str(state.get("first_user_prompt") or ""),
            "title_turn": 0,
            "remote_socket": str(state.get("remote_socket") or module.default_socket()),
            "api_base": str(state.get("api_base") or ""),
            "content_generation": state.get("content_generation", 0),
            "claimed_at": queued_at,
            "owner": module.owner_snapshot(state),
        }
    else:
        job = module.claim_state_job(root, session_id, kind="first-summary")
    if job is None:
        raise SystemExit("first-summary job is not queued")
    job_path = root / module.JOB_DIR_NAME / f"{session_id}-first-summary-demo-{module.time.time_ns()}.json"
    module.atomic_write_json(job_path, job)

module.worker_command(types.SimpleNamespace(job=str(job_path)))
PY
}

find_client() {
    if [[ -n "$client_tty" ]]; then
        tmux list-clients -F '#{client_tty}' | rg -Fx "$client_tty" >/dev/null \
            || fail "tmux client not attached: $client_tty"
        return
    fi
    local clients
    clients=$(tmux list-clients -F '#{client_tty}' 2>/dev/null || true)
    [[ -n "$clients" ]] || fail 'no attached tmux client found'
    if [[ "$(wc -l <<<"$clients")" -ne 1 ]]; then
        fail 'multiple attached tmux clients; pass --client TTY'
    fi
    client_tty=$clients
}

load_client_context() {
    local context
    context=$(tmux list-clients -F '#{client_tty}|#{session_name}|#{window_id}|#{pane_id}' \
        | awk -F '|' -v tty="$client_tty" '$1 == tty {print; exit}')
    [[ -n "$context" ]] || fail "could not resolve attached client: $client_tty"
    IFS='|' read -r _ session_name original_window original_pane <<<"$context"
    [[ -n "$session_name" && -n "$original_window" ]] || fail 'tmux client context is incomplete'
}

find_reference_pane() {
    if [[ -n "$reference_pane" ]]; then
        tmux display-message -p -t "$reference_pane" '#{pane_id}' >/dev/null \
            || fail "reference pane not found: $reference_pane"
        return
    fi
    local matches
    matches=$(tmux list-panes -a -F '#{pane_id}|#{pane_current_command}' \
        | awk -F '|' '$2 == "codex" {print $1}')
    if [[ "$(wc -l <<<"$matches")" -eq 1 ]]; then
        reference_pane=$matches
        return
    fi
    fail 'could not choose a unique Codex reference pane; pass --reference-pane PANE'
}

create_temp_window() {
    demo_window=$(tmux new-window -d -P -F '#{window_id}' -t "$session_name:" -n thread-title-demo)
    local first_pane
    first_pane=$(tmux list-panes -t "$demo_window" -F '#{pane_id}' | head -1)
    tmux split-window -h -d -t "$first_pane"
    tmux split-window -v -d -t "$first_pane"
    local right_pane
    right_pane=$(tmux list-panes -t "$demo_window" -F '#{pane_id}|#{pane_left}' \
        | awk -F '|' '$2 > 0 {print $1; exit}')
    tmux split-window -v -d -t "$right_pane"
    tmux select-layout -t "$demo_window" tiled >/dev/null

    local best_top=-1
    local pane left top width height
    while IFS='|' read -r pane left top width height; do
        if ((left == 0 && top > best_top)); then
            best_top=$top
            demo_pane=$pane
        fi
    done < <(tmux list-panes -t "$demo_window" -F '#{pane_id}|#{pane_left}|#{pane_top}|#{pane_width}|#{pane_height}')
    [[ -n "$demo_pane" ]] || fail 'could not choose bottom-left demo pane'
    tmux select-pane -t "$demo_pane"
}

start_codex() {
    local codex_command target_command
    codex_command=$(printf '%q ' env "CODEX_THREAD_TITLE_SUMMARY_MODE=$demo_summary_mode" \
        "TMUX_PANE=$demo_pane" \
        "$codex_bin" --no-alt-screen -s read-only -a never "$first_prompt")
    target_command=$(printf '%q ' "$asciinema_bin" rec --overwrite --quiet --env TERM \
        --title 'Codex Thread Title real pane demo' --idle-time-limit 2 \
        --command "$codex_command" "$cast_temp")
    tmux respawn-pane -k -t "$demo_pane" -c "$repo_root" "$target_command"
}

wait_for_codex() {
    local deadline=$((SECONDS + 45))
    while ((SECONDS < deadline)); do
        if tmux capture-pane -p -t "$demo_pane" -S -12 -E - 2>/dev/null \
            | rg -q 'gpt-5\.6-luna'; then
            return 0
        fi
        sleep 1
    done
    return 1
}

wait_for_demo_resize() {
    local client_context client_width client_height expected_width expected_height
    client_context=$(tmux list-clients -F '#{client_tty}|#{client_width}|#{client_height}' \
        | awk -F '|' -v tty="$client_tty" '$1 == tty {print; exit}')
    IFS='|' read -r _ client_width client_height <<<"$client_context"
    expected_width=$((client_width / 2 - 1))
    expected_height=$(( (client_height - 1) / 2 ))
    local target_width target_height
    local deadline=$((SECONDS + 15))
    while ((SECONDS < deadline)); do
        target_width=$(tmux display-message -p -t "$demo_pane" '#{pane_width}')
        target_height=$(tmux display-message -p -t "$demo_pane" '#{pane_height}')
        if [[ "$target_width" == "$expected_width" && "$target_height" == "$expected_height" ]]; then
            return 0
        fi
        sleep 0.25
    done
    fail "temporary pane did not resize to ${expected_width}x${expected_height}"
}

compute_capture_region() {
    local region_json=""
    for _ in 1 2 3; do
        if region_json=$("$powershell_bin" -NoProfile -ExecutionPolicy Bypass \
            -File "$region_script" -Activate -RequireForeground 2>/dev/null); then
            break
        fi
        sleep 0.5
    done
    [[ -n "$region_json" ]] \
        || fail 'could not identify the foreground Windows Terminal Preview window'
    local client_width client_height client_x client_y
    capture_title=$(jq -r '.title' <<<"$region_json")
    capture_dpi=$(jq -r '.dpi // 96' <<<"$region_json")
    client_width=$(jq -r '.client_width' <<<"$region_json")
    client_height=$(jq -r '.client_height' <<<"$region_json")
    client_x=$(jq -r '.client_x' <<<"$region_json")
    client_y=$(jq -r '.client_y' <<<"$region_json")
    [[ "$client_width" =~ ^[0-9]+$ && "$client_height" =~ ^[0-9]+$ ]] \
        || fail 'invalid Windows Terminal client geometry'

    local client_context pane_rows pane_cols target_left target_top target_width target_height
    client_context=$(tmux list-clients -F '#{client_tty}|#{client_width}|#{client_height}' \
        | awk -F '|' -v tty="$client_tty" '$1 == tty {print; exit}')
    IFS='|' read -r _ pane_cols pane_rows <<<"$client_context"
    [[ -n "$pane_cols" && -n "$pane_rows" ]] || fail 'could not read attached client grid'
    target_left=$(tmux display-message -p -t "$demo_pane" '#{pane_left}')
    target_top=$(tmux display-message -p -t "$demo_pane" '#{pane_top}')
    target_width=$(tmux display-message -p -t "$demo_pane" '#{pane_width}')
    target_height=$(tmux display-message -p -t "$demo_pane" '#{pane_height}')

    local region_right=$pane_cols
    local region_bottom=$pane_rows
    local pane left top width height
    while IFS='|' read -r pane left top width height; do
        if ((left > target_left && top < target_top + target_height && top + height > target_top)); then
            ((left < region_right)) && region_right=$left
        fi
        if ((top > target_top && left < target_left + target_width && left + width > target_left)); then
            ((top < region_bottom)) && region_bottom=$top
        fi
    done < <(tmux list-panes -t "$demo_window" -F '#{pane_id}|#{pane_left}|#{pane_top}|#{pane_width}|#{pane_height}')

    capture_x=$((client_x + target_left * client_width / pane_cols))
    capture_y=$((client_y + target_top * client_height / pane_rows))
    capture_w=$((region_right * client_width / pane_cols - target_left * client_width / pane_cols))
    capture_h=$((region_bottom * client_height / pane_rows - target_top * client_height / pane_rows))
    capture_y=$((capture_y - title_context_height))
    capture_h=$((capture_h + title_context_height))
    capture_w=$((capture_w - capture_w % 2))
    capture_h=$((capture_h - capture_h % 2))
    capture_cell_width=$(awk -v width="$client_width" -v cols="$pane_cols" \
        'BEGIN { printf "%.8f", width / cols }')
    [[ "$capture_w" == 1280 && "$capture_h" == 720 ]] || \
        fail "unexpected capture region: ${capture_x},${capture_y} ${capture_w}x${capture_h}"
    printf 'record-demo: window=%s dpi=%s logical capture=%s,%s %sx%s\n' \
        "$capture_title" "$capture_dpi" "$capture_x" "$capture_y" "$capture_w" "$capture_h"
}

ensure_terminal_foreground() {
    local _
    for _ in 1 2 3; do
        if "$powershell_bin" -NoProfile -ExecutionPolicy Bypass \
            -File "$region_script" -Activate -RequireForeground >/dev/null 2>&1; then
            return 0
        fi
        sleep 0.5
    done
    fail 'Windows Terminal Preview lost foreground focus before pixel capture'
}

start_screen_capture() {
    local output=$1
    ensure_terminal_foreground
    local output_win
    output_win=$($wslpath_bin -w "$output")
    local source_x source_y source_w source_h
    source_x=$((capture_x * capture_dpi / 96))
    source_y=$((capture_y * capture_dpi / 96))
    source_w=$((capture_w * capture_dpi / 96))
    source_h=$((capture_h * capture_dpi / 96))
    coproc SCREEN_CAPTURE {
        "$windows_ffmpeg" -hide_banner -loglevel error -y \
            -f gdigrab -framerate 15 -draw_mouse 0 \
            -i desktop \
            -vf "crop=${source_w}:${source_h}:${source_x}:${source_y},scale=${capture_w}:${capture_h}:flags=lanczos" \
            -an -c:v libx264 -preset ultrafast -crf 18 -pix_fmt yuv420p "$output_win"
    }
    screen_pid=$SCREEN_CAPTURE_PID
    screen_fd=${SCREEN_CAPTURE[1]}
    sleep 1
}

stop_screen_capture() {
    [[ -n "$screen_pid" ]] || return 0
    if [[ -n "$screen_fd" ]]; then
        { printf 'q\n' >&"$screen_fd"; } 2>/dev/null || true
        eval "exec ${screen_fd}>&-" 2>/dev/null || true
    fi
    wait "$screen_pid" 2>/dev/null || true
    screen_pid=""
    screen_fd=""
}

restore_and_remove_window() {
    ((teardown_done == 1)) && return 0
    stop_screen_capture || true
    if [[ -n "$demo_pane" && -n "$cast_temp" ]]; then
        tmux send-keys -t "$demo_pane" Escape 2>/dev/null || true
        sleep 1
        tmux send-keys -t "$demo_pane" C-d 2>/dev/null || true
        sleep 2
    fi
    if [[ -n "$client_tty" && -n "$original_window" ]]; then
        tmux switch-client -c "$client_tty" -t "$original_window" 2>/dev/null || true
        [[ -n "$original_pane" ]] && tmux select-pane -t "$original_pane" 2>/dev/null || true
    fi
    if [[ -n "$demo_window" ]]; then
        tmux kill-window -t "$demo_window" 2>/dev/null || true
    fi
    teardown_done=1
}

cleanup() {
    local status=$?
    set +e
    restore_and_remove_window
    if [[ -n "$temp_root" && -d "$temp_root" ]]; then
        rm -rf -- "$temp_root"
    fi
    exit "$status"
}

prepare_temp_paths() {
    local windows_temp windows_temp_wsl
    windows_temp=$("$powershell_bin" -NoProfile -Command '[IO.Path]::GetTempPath()' | tr -d '\r\n')
    windows_temp_wsl=$($wslpath_bin -u "$windows_temp")
    temp_root=$(mktemp -d "$windows_temp_wsl/codex-thread-title-demo.XXXXXX")
    cast_temp="$temp_root/thread-title-demo.cast"
    segment_one="$temp_root/segment-one.mp4"
    segment_two="$temp_root/segment-two.mp4"
    segment_one_processed="$temp_root/segment-one-processed.mp4"
    segment_two_processed="$temp_root/segment-two-processed.mp4"
    joined_video="$temp_root/thread-title-demo.mp4"
    gif_temp="$temp_root/thread-title-demo.gif"
}

process_segment() {
    local input=$1 output=$2 max_duration=$3 hold_duration=$4 title_value=$5
    local duration factor box_x box_width box_y box_height
    duration=$("$ffprobe_bin" -v error -show_entries format=duration -of default=nw=1:nk=1 "$input")
    factor=$(awk -v duration="$duration" -v target="$max_duration" \
        'BEGIN { if (duration > target) printf "%.8f", target / duration; else print "1.00000000" }')
    box_x=$(awk -v cell="$capture_cell_width" -v start="$title_box_start_column" \
        -v padding="$title_box_padding" 'BEGIN { printf "%d", start * cell - padding }')
    box_width=$(awk -v cell="$capture_cell_width" -v chars="${#title_value}" \
        -v padding="$title_box_padding" 'BEGIN { printf "%d", (chars + 3) * cell + 2 * padding }')
    box_y=$((title_context_height - title_box_vertical_margin))
    box_height=$((title_context_height + 2 * title_box_vertical_margin))
    "$ffmpeg_bin" -hide_banner -loglevel error -y -i "$input" \
        -vf "setpts=${factor}*PTS,tpad=stop_mode=clone:stop_duration=${hold_duration},drawbox=x=${box_x}:y=${box_y}:w=${box_width}:h=${box_height}:color=0xFF3B30@0.95:t=${title_box_line_width}" \
        -an -c:v libx264 -preset veryfast -crf 18 -pix_fmt yuv420p "$output"
}

build_gif() {
    process_segment "$segment_one" "$segment_one_processed" 3.0 1.2 "$first_title"
    process_segment "$segment_two" "$segment_two_processed" 3.5 1.8 "$periodic_title"
    local concat_list="$temp_root/concat.txt"
    printf "file '%s'\nfile '%s'\n" "$segment_one_processed" "$segment_two_processed" >"$concat_list"
    "$ffmpeg_bin" -hide_banner -loglevel error -y -f concat -safe 0 -i "$concat_list" \
        -c copy "$joined_video"
    "$ffmpeg_bin" -hide_banner -loglevel error -y -i "$joined_video" \
        -vf 'fps=10,split[s0][s1];[s0]palettegen=max_colors=128:stats_mode=diff[p];[s1][p]paletteuse=dither=sierra2_4a:diff_mode=rectangle' \
        -loop 0 "$gif_temp"
}

validate_gif() {
    local duration black_end
    duration=$("$ffprobe_bin" -v error -show_entries format=duration -of default=nw=1:nk=1 "$gif_temp")
    black_end=$("$ffmpeg_bin" -hide_banner -i "$gif_temp" \
        -vf 'blackdetect=d=0.5:pic_th=0.98' -an -f null - 2>&1 \
        | sed -n 's/.*black_end:\([0-9.]*\).*/\1/p' | tail -1)
    if [[ -n "$black_end" ]] && awk -v end="$black_end" -v total="$duration" \
        'BEGIN { exit !(end >= total - 0.2) }'; then
        fail 'captured GIF is entirely black; keep Windows Terminal visible and retry'
    fi
}

install_artifact() {
    local source=$1 destination=$2
    local staging="${destination}.tmp.$$"
    cp -- "$source" "$staging"
    chmod 0644 "$staging"
    mv -f -- "$staging" "$destination"
}

check_prerequisites() {
    need_command tmux
    need_command python3
    need_command jq
    need_command shellcheck
    [[ -n "$asciinema_bin" ]] || fail 'missing command: asciinema'
    [[ -n "$ffmpeg_bin" ]] || fail 'missing command: ffmpeg'
    [[ -n "$ffprobe_bin" ]] || fail 'missing command: ffprobe'
    [[ -n "$codex_bin" ]] || fail 'missing command: codex'
    [[ -n "$windows_ffmpeg" ]] || fail 'missing Windows command: ffmpeg.exe'
    [[ -n "$powershell_bin" ]] || fail 'missing command: powershell.exe'
    [[ -n "$wslpath_bin" ]] || fail 'missing command: wslpath'
    [[ -f "$plugin_script" ]] || fail "plugin script not found: $plugin_script"
    [[ -f "$region_script" ]] || fail "region helper not found: $region_script"
}

check_only() {
    check_prerequisites
    find_client
    load_client_context
    find_reference_pane
    local profile_id
    profile_id=$(tmux show-environment -g WT_PROFILE_ID 2>/dev/null | sed 's/^WT_PROFILE_ID=//' || true)
    printf 'record-demo: client=%s session=%s reference-pane=%s profile=%s\n' \
        "$client_tty" "$session_name" "$reference_pane" "${profile_id:-unknown}"
    "$powershell_bin" -NoProfile -ExecutionPolicy Bypass -File "$region_script" >/dev/null \
        || fail 'Windows Terminal Preview window could not be identified'
    printf 'record-demo: prerequisites and foreground Terminal check passed\n'
}

record_demo() {
    check_prerequisites
    find_client
    load_client_context
    find_reference_pane
    record_started_at=$(date +%s)
    prepare_temp_paths
    trap cleanup EXIT INT TERM

    create_temp_window
    start_codex
    tmux switch-client -c "$client_tty" -t "$demo_window"
    wait_for_demo_resize
    "$powershell_bin" -NoProfile -ExecutionPolicy Bypass -File "$region_script" >/dev/null
    compute_capture_region
    wait_for_initial_state || fail 'timed out waiting for the first Codex state in demo pane'

    start_screen_capture "$segment_one"
    read_snapshot || fail 'could not read first demo state'
    run_first_summary_worker "$data_root" "$session_id"
    wait_for_first_summary || fail 'timed out waiting for model-first-prompt'
    first_title=$title
    stop_screen_capture
    printf 'record-demo: first title=%s\n' "$first_title"

    wait_for_idle || fail 'timed out waiting for first turn to finish'
    start_screen_capture "$segment_two"
    send_prompt "$second_prompt"
    sleep "$demo_interval"
    read_snapshot || fail 'could not read active demo state before periodic summary'
    queue_targeted_periodic_summary "$data_root" "$session_id"
    wait_for_periodic_summary "$first_title" || fail 'timed out waiting for model-periodic-summary'
    periodic_title=$title
    stop_screen_capture
    printf 'record-demo: periodic title=%s\n' "$periodic_title"
    [[ "$periodic_title" != "$first_title" ]] || fail 'periodic title did not change'

    restore_and_remove_window
    [[ -s "$cast_temp" ]] || fail 'asciinema cast was not finalized'
    build_gif
    validate_gif
    install_artifact "$cast_temp" "$cast_path"
    install_artifact "$gif_temp" "$gif_path"
    printf 'cast: %s\n' "$cast_path"
    printf 'gif:  %s\n' "$gif_path"
}

check_mode=0
while (($# > 0)); do
    case "$1" in
        --check)
            check_mode=1
            shift
            ;;
        --client)
            [[ $# -ge 2 ]] || fail '--client requires a TTY'
            client_tty=$2
            shift 2
            ;;
        --reference-pane)
            [[ $# -ge 2 ]] || fail '--reference-pane requires a pane id'
            reference_pane=$2
            shift 2
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            usage >&2
            exit 2
            ;;
    esac
done

if ((check_mode)); then
    check_only
else
    record_demo
fi
