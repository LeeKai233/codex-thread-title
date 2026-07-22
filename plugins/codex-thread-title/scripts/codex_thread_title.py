#!/usr/bin/env python3
from __future__ import annotations

import argparse
import base64
import fcntl
import hashlib
import json
import os
import re
import socket
import struct
import subprocess
import sys
import time
import tomllib
import urllib.error
import urllib.request
from contextlib import contextmanager
from dataclasses import dataclass
from datetime import datetime
from pathlib import Path
import shutil
from typing import Any, Callable, Iterator


INDEX_NAME = "thread_titles.jsonl"
STATE_DIR_NAME = "thread-title-state"
JOB_DIR_NAME = "thread-title-jobs"
LOG_NAME = "thread-title-worker.log"
PROVIDER_HEALTH_NAME = "thread-title-provider.json"
PROVIDER_LOCK_NAME = "thread-title-provider.lock"
SCHEDULER_LOCK_NAME = "scheduler.lock"
SCHEDULER_PID_NAME = "scheduler.json"
LOG_LOCK_NAME = "thread-title-worker.log.lock"
SUMMARY_MODEL = "gpt-5.6-luna"
SUMMARY_REASONING_EFFORT = "low"
SUMMARY_REQUEST_TIMEOUT_SECONDS = 60
SUMMARY_INTERVAL_SECONDS = 15 * 60
IDLE_LEASE_SECONDS = 30 * 60
SCHEDULER_POLL_SECONDS = 30
SUMMARY_JOB_STALE_SECONDS = 10 * 60
SUMMARY_RETRY_SECONDS = 30
SUMMARY_AUTH_RETRY_SECONDS = 15 * 60
SUMMARY_TRANSIENT_RETRY_MAX_SECONDS = 15 * 60
PROVIDER_LEASE_SECONDS = 90
NO_ROLLOUT_RETRY_DELAYS = (30, 120, 600)
STATE_RETENTION_SECONDS = 30 * 24 * 60 * 60
STALE_LOCK_SECONDS = 60 * 60
LOG_MAX_BYTES = 1_048_576
LOG_BACKUP_COUNT = 2
SLOW_HOOK_SECONDS = 0.5
MAX_DIALOGUE_CHARS = 120_000
USER_CLIP = 400
ASSISTANT_CLIP = 600
DIALOGUE_MESSAGE_CLIP = 12_000
RECENT_PAIR_LIMIT = 8
MAX_TITLE_LENGTH = 24
UUID_RE = re.compile(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}", re.I)
CCR_RE = re.compile(r"<<ccr:[^>]+>>")
TMUX_PANE_RE = re.compile(r"%\d+")
OWNER_FIELDS = (
    "tmux_pane_id",
    "tmux_pane_pid",
    "tmux_pane_pid_start_time",
    "codex_pid",
    "codex_pid_start_time",
)


@dataclass(frozen=True)
class PluginSettings:
    language: str = "zh-CN"
    summary_mode: str = "auto"
    provider: str = ""
    model: str = SUMMARY_MODEL
    reasoning_effort: str = SUMMARY_REASONING_EFFORT
    api_base: str = ""
    api_key_env: str = ""
    summary_interval_seconds: int = SUMMARY_INTERVAL_SECONDS
    idle_lease_seconds: int = IDLE_LEASE_SECONDS
    scheduler_poll_seconds: int = SCHEDULER_POLL_SECONDS
    summary_job_stale_seconds: int = SUMMARY_JOB_STALE_SECONDS
    summary_retry_seconds: int = SUMMARY_RETRY_SECONDS
    summary_auth_retry_seconds: int = SUMMARY_AUTH_RETRY_SECONDS
    summary_transient_retry_max_seconds: int = SUMMARY_TRANSIENT_RETRY_MAX_SECONDS
    provider_lease_seconds: int = PROVIDER_LEASE_SECONDS
    request_timeout_seconds: int = SUMMARY_REQUEST_TIMEOUT_SECONDS
    max_title_length: int = MAX_TITLE_LENGTH
    state_retention_seconds: int = STATE_RETENTION_SECONDS
    stale_lock_seconds: int = STALE_LOCK_SECONDS
    log_max_bytes: int = LOG_MAX_BYTES


def codex_home() -> Path:
    return Path(os.environ.get("CODEX_HOME", "~/.codex")).expanduser()


def plugin_data() -> Path:
    configured = os.environ.get("PLUGIN_DATA")
    if configured:
        return Path(configured).expanduser()
    state_root = os.environ.get("XDG_STATE_HOME")
    if state_root:
        return Path(state_root).expanduser() / "codex-thread-title"
    return Path("~/.local/state/codex-thread-title").expanduser()


def plugin_config_path() -> Path:
    configured = os.environ.get("CODEX_THREAD_TITLE_CONFIG")
    if configured:
        return Path(configured).expanduser()
    config_root = os.environ.get("XDG_CONFIG_HOME")
    if config_root:
        return Path(config_root).expanduser() / "codex-thread-title" / "config.toml"
    return Path("~/.config/codex-thread-title/config.toml").expanduser()


def read_plugin_config() -> tuple[dict[str, Any], str]:
    path = plugin_config_path()
    if not path.exists():
        return {}, ""
    try:
        with path.open("rb") as handle:
            value = tomllib.load(handle)
    except (OSError, tomllib.TOMLDecodeError) as exc:
        return {}, f"{type(exc).__name__}: {exc}"
    if not isinstance(value, dict):
        return {}, "config must be a TOML table"
    nested = value.get("codex_thread_title")
    if isinstance(nested, dict):
        return nested, ""
    return value, ""


def _config_value(config: dict[str, Any], key: str, env_name: str, default: Any) -> Any:
    return os.environ.get(env_name, config.get(key, default))


def _positive_int(value: Any, default: int, minimum: int = 1) -> int:
    try:
        parsed = int(value)
    except (TypeError, ValueError):
        return default
    return parsed if parsed >= minimum else default


def plugin_settings() -> PluginSettings:
    config, _ = read_plugin_config()
    summary_mode = str(
        _config_value(config, "summary_mode", "CODEX_THREAD_TITLE_SUMMARY_MODE", "auto")
    ).strip().lower()
    if summary_mode not in {"auto", "model", "local"}:
        summary_mode = "auto"
    return PluginSettings(
        language=str(_config_value(config, "language", "CODEX_THREAD_TITLE_LANGUAGE", "zh-CN")),
        summary_mode=summary_mode,
        provider=str(_config_value(config, "provider", "CODEX_THREAD_TITLE_PROVIDER", "")),
        model=str(_config_value(config, "model", "CODEX_THREAD_TITLE_MODEL", SUMMARY_MODEL)),
        reasoning_effort=str(
            _config_value(
                config,
                "reasoning_effort",
                "CODEX_THREAD_TITLE_REASONING_EFFORT",
                SUMMARY_REASONING_EFFORT,
            )
        ),
        api_base=str(_config_value(config, "api_base", "CODEX_THREAD_TITLE_API_BASE", "")),
        api_key_env=str(
            _config_value(config, "api_key_env", "CODEX_THREAD_TITLE_API_KEY_ENV", "")
        ),
        summary_interval_seconds=_positive_int(
            _config_value(
                config,
                "summary_interval_seconds",
                "CODEX_THREAD_TITLE_SUMMARY_INTERVAL_SECONDS",
                SUMMARY_INTERVAL_SECONDS,
            ),
            SUMMARY_INTERVAL_SECONDS,
        ),
        idle_lease_seconds=_positive_int(
            _config_value(
                config,
                "idle_lease_seconds",
                "CODEX_THREAD_TITLE_IDLE_LEASE_SECONDS",
                IDLE_LEASE_SECONDS,
            ),
            IDLE_LEASE_SECONDS,
        ),
        scheduler_poll_seconds=_positive_int(
            _config_value(
                config,
                "scheduler_poll_seconds",
                "CODEX_THREAD_TITLE_SCHEDULER_POLL_SECONDS",
                SCHEDULER_POLL_SECONDS,
            ),
            SCHEDULER_POLL_SECONDS,
        ),
        summary_job_stale_seconds=_positive_int(
            _config_value(
                config,
                "summary_job_stale_seconds",
                "CODEX_THREAD_TITLE_SUMMARY_JOB_STALE_SECONDS",
                SUMMARY_JOB_STALE_SECONDS,
            ),
            SUMMARY_JOB_STALE_SECONDS,
        ),
        summary_retry_seconds=_positive_int(
            _config_value(
                config,
                "summary_retry_seconds",
                "CODEX_THREAD_TITLE_SUMMARY_RETRY_SECONDS",
                SUMMARY_RETRY_SECONDS,
            ),
            SUMMARY_RETRY_SECONDS,
        ),
        summary_auth_retry_seconds=_positive_int(
            _config_value(
                config,
                "summary_auth_retry_seconds",
                "CODEX_THREAD_TITLE_SUMMARY_AUTH_RETRY_SECONDS",
                SUMMARY_AUTH_RETRY_SECONDS,
            ),
            SUMMARY_AUTH_RETRY_SECONDS,
        ),
        summary_transient_retry_max_seconds=_positive_int(
            _config_value(
                config,
                "summary_transient_retry_max_seconds",
                "CODEX_THREAD_TITLE_SUMMARY_TRANSIENT_RETRY_MAX_SECONDS",
                SUMMARY_TRANSIENT_RETRY_MAX_SECONDS,
            ),
            SUMMARY_TRANSIENT_RETRY_MAX_SECONDS,
        ),
        provider_lease_seconds=_positive_int(
            _config_value(
                config,
                "provider_lease_seconds",
                "CODEX_THREAD_TITLE_PROVIDER_LEASE_SECONDS",
                PROVIDER_LEASE_SECONDS,
            ),
            PROVIDER_LEASE_SECONDS,
        ),
        request_timeout_seconds=_positive_int(
            _config_value(
                config,
                "request_timeout_seconds",
                "CODEX_THREAD_TITLE_REQUEST_TIMEOUT_SECONDS",
                SUMMARY_REQUEST_TIMEOUT_SECONDS,
            ),
            SUMMARY_REQUEST_TIMEOUT_SECONDS,
        ),
        max_title_length=_positive_int(
            _config_value(
                config,
                "max_title_length",
                "CODEX_THREAD_TITLE_MAX_TITLE_LENGTH",
                MAX_TITLE_LENGTH,
            ),
            MAX_TITLE_LENGTH,
            minimum=8,
        ),
        state_retention_seconds=_positive_int(
            _config_value(
                config,
                "state_retention_seconds",
                "CODEX_THREAD_TITLE_STATE_RETENTION_SECONDS",
                STATE_RETENTION_SECONDS,
            ),
            STATE_RETENTION_SECONDS,
        ),
        stale_lock_seconds=_positive_int(
            _config_value(
                config,
                "stale_lock_seconds",
                "CODEX_THREAD_TITLE_STALE_LOCK_SECONDS",
                STALE_LOCK_SECONDS,
            ),
            STALE_LOCK_SECONDS,
        ),
        log_max_bytes=_positive_int(
            _config_value(
                config,
                "log_max_bytes",
                "CODEX_THREAD_TITLE_LOG_MAX_BYTES",
                LOG_MAX_BYTES,
            ),
            LOG_MAX_BYTES,
            minimum=1024,
        ),
    )


def index_path(root: Path) -> Path:
    return root / INDEX_NAME


def state_dir(root: Path) -> Path:
    return root / STATE_DIR_NAME


def state_path(root: Path, session_id: str) -> Path:
    return state_dir(root) / f"{session_id}.json"


def provider_health_path(root: Path) -> Path:
    return root / PROVIDER_HEALTH_NAME


def provider_lock_path(root: Path) -> Path:
    return root / PROVIDER_LOCK_NAME


def scheduler_lock_path(root: Path) -> Path:
    return root / SCHEDULER_LOCK_NAME


def scheduler_pid_path(root: Path) -> Path:
    return root / SCHEDULER_PID_NAME


def now_iso() -> str:
    return time.strftime("%Y-%m-%dT%H:%M:%S%z")


def now_epoch() -> float:
    return time.time()


def parse_epoch(value: Any) -> float:
    if isinstance(value, (int, float)):
        return float(value)
    if isinstance(value, str) and value:
        try:
            return datetime.fromisoformat(value).timestamp()
        except ValueError:
            return 0.0
    return 0.0


def clean_text(text: str, limit: int) -> str:
    text = CCR_RE.sub("", text)
    text = re.sub(r"\s+", " ", text).strip()
    if len(text) > limit:
        return text[:limit].rstrip() + "..."
    return text


def is_bootstrap_text(text: str) -> bool:
    stripped = text.lstrip()
    return stripped.startswith(("# AGENTS.md instructions", "<environment_context>", "<turn_aborted>"))


def default_title_for_language(language: str) -> str:
    return "Codex Session" if language.casefold().startswith("en") else "Codex 会话"


def sanitize_title(
    title: str,
    fallback: str = "Codex 会话",
    max_length: int = MAX_TITLE_LENGTH,
) -> str:
    title = clean_text(title, 200)
    title = title.strip(" \"'“”‘’。！？!?：:；;，,|-")
    title = re.sub(r"^(标题|会话标题|线程标题)\s*[:：-]?\s*", "", title)
    title = UUID_RE.sub("", title)
    title = re.sub(r"\s+", " ", title).strip()
    if len(title) > max_length:
        clipped = title[:max_length].rstrip()
        next_character = title[max_length : max_length + 1]
        if next_character and next_character.isascii() and next_character.isalnum():
            clipped = re.sub(r"\s*[A-Za-z0-9_.+-]+$", "", clipped).rstrip()
        title = clipped
    return title or fallback


def local_title(
    prompt: str,
    fallback: str = "Codex 会话",
    max_length: int = MAX_TITLE_LENGTH,
) -> str:
    prompt = clean_text(prompt, 300)
    prompt = re.sub(
        r"^(?:(?:请你|帮我|帮忙|再等等|好的|请|能否|可以|现在|继续|行|Implement the plan\.?)\s*)+",
        "",
        prompt,
        flags=re.I,
    )
    prompt = re.sub(r"^第\s*\d+\s*轮\s*[:：-]?\s*", "", prompt)
    prompt = re.split(r"[？?。！!\n]", prompt, maxsplit=1)[0]
    prompt = re.sub(r"\s+", " ", prompt).strip(" ，,;；:：")
    tokens = re.findall(r"[\u4e00-\u9fff]+|[A-Za-z][A-Za-z0-9_.+-]*|\d+", prompt)
    return sanitize_title(" ".join(tokens), fallback=fallback, max_length=max_length)


@contextmanager
def file_lock(path: Path) -> Iterator[None]:
    path.parent.mkdir(parents=True, exist_ok=True)
    with path.open("a+", encoding="utf-8") as lock_file:
        fcntl.flock(lock_file.fileno(), fcntl.LOCK_EX)
        try:
            yield
        finally:
            fcntl.flock(lock_file.fileno(), fcntl.LOCK_UN)


def load_json(path: Path) -> dict[str, Any]:
    if not path.exists():
        return {}
    try:
        value = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError):
        return {}
    return value if isinstance(value, dict) else {}


def atomic_write_json(path: Path, value: dict[str, Any]) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_name(f".{path.name}.{os.getpid()}.tmp")
    with tmp.open("w", encoding="utf-8") as handle:
        json.dump(value, handle, ensure_ascii=False, sort_keys=True)
        handle.write("\n")
        handle.flush()
        os.fsync(handle.fileno())
    os.chmod(tmp, 0o600)
    os.replace(tmp, path)


def update_state(
    root: Path,
    session_id: str,
    mutator: Callable[[dict[str, Any]], tuple[dict[str, Any], dict[str, Any] | None]],
) -> tuple[dict[str, Any], dict[str, Any] | None]:
    path = state_path(root, session_id)
    with file_lock(path.with_suffix(".lock")):
        state = load_json(path)
        before = json.loads(json.dumps(state, ensure_ascii=False, sort_keys=True))
        state, job = mutator(state)
        if state != before:
            atomic_write_json(path, state)
    return state, job


def read_jsonl(path: Path) -> list[dict[str, Any]]:
    rows: list[dict[str, Any]] = []
    if not path.exists():
        return rows
    with path.open("r", encoding="utf-8", errors="replace") as handle:
        for line in handle:
            try:
                value = json.loads(line)
            except json.JSONDecodeError:
                continue
            if isinstance(value, dict):
                rows.append(value)
    return rows


def load_index(root: Path) -> dict[str, dict[str, Any]]:
    entries: dict[str, dict[str, Any]] = {}
    for value in read_jsonl(index_path(root)):
        session_id = value.get("session_id")
        if isinstance(session_id, str) and session_id:
            entries[session_id] = value
    directory = state_dir(root)
    if directory.exists():
        for path in directory.glob("*.json"):
            state = load_json(path)
            session_id = str(state.get("session_id") or "")
            if session_id:
                entries[session_id] = index_entry(state)
    return entries


def index_entry(state: dict[str, Any]) -> dict[str, Any]:
    return {
        "session_id": str(state.get("session_id") or ""),
        "title": state.get("title", ""),
        "title_source": state.get("title_source", ""),
        "completed_turns": state.get("completed_turns", 0),
        "cwd": state.get("cwd", ""),
        "source_file": state.get("transcript_path", ""),
        "first_user_prompt": state.get("first_user_prompt", ""),
        "last_summary_at": state.get("last_summary_at", 0),
        "last_error": state.get("last_error", ""),
        "updated_at": state.get("updated_at", now_iso()),
    }


def combined_index(root: Path) -> dict[str, dict[str, Any]]:
    return load_index(root)


def rebuild_index(root: Path, states: list[dict[str, Any]] | None = None, now: float | None = None) -> bool:
    now = now if now is not None else now_epoch()
    retention_seconds = plugin_settings().state_retention_seconds
    if states is None:
        states = all_states(root)
    entries = {
        str(state.get("session_id")): index_entry(state)
        for state in states
        if UUID_RE.fullmatch(str(state.get("session_id") or ""))
    }
    for session_id, entry in load_index(root).items():
        if session_id in entries:
            continue
        updated_at = parse_epoch(entry.get("updated_at"))
        if updated_at and now - updated_at <= retention_seconds:
            entries[session_id] = entry

    payload = "".join(
        json.dumps(value, ensure_ascii=False, sort_keys=True) + "\n"
        for value in sorted(entries.values(), key=lambda item: str(item.get("updated_at", "")))
    )
    path = index_path(root)
    with file_lock(path.with_suffix(".lock")):
        if path.exists():
            try:
                if path.read_text(encoding="utf-8") == payload:
                    return False
            except OSError:
                pass
        tmp = path.with_name(f".{path.name}.{os.getpid()}.tmp")
        with tmp.open("w", encoding="utf-8") as handle:
            handle.write(payload)
            handle.flush()
            os.fsync(handle.fileno())
        os.chmod(tmp, 0o600)
        os.replace(tmp, path)
    return True


def update_index(root: Path, state: dict[str, Any]) -> None:
    """Compatibility wrapper for callers outside this script."""
    rebuild_index(root)


def default_socket() -> str:
    configured = os.environ.get("CODEX_THREAD_TITLE_SOCKET")
    if configured:
        return configured
    return str(codex_home() / "app-server-control" / "app-server-control.sock")


def parse_pid(value: Any) -> int:
    try:
        pid = int(value)
    except (TypeError, ValueError):
        return 0
    return pid if pid > 0 else 0


def process_stat(pid: int) -> tuple[int, str] | None:
    if pid <= 0:
        return None
    try:
        value = Path(f"/proc/{pid}/stat").read_text(encoding="utf-8")
    except OSError:
        return None
    closing = value.rfind(") ")
    if closing < 0:
        return None
    fields = value[closing + 2 :].split()
    if len(fields) < 20:
        return None
    try:
        parent_pid = int(fields[1])
    except ValueError:
        return None
    return parent_pid, fields[19]


def process_start_time(pid: int) -> str:
    stat = process_stat(pid)
    return stat[1] if stat else ""


def process_parent_pid(pid: int) -> int:
    stat = process_stat(pid)
    return stat[0] if stat else 0


def process_argv(pid: int) -> list[str]:
    if pid <= 0:
        return []
    try:
        value = Path(f"/proc/{pid}/cmdline").read_bytes()
    except OSError:
        return []
    return [part.decode("utf-8", errors="replace") for part in value.split(b"\0") if part]


def process_tty(pid: int) -> str:
    if pid <= 0:
        return ""
    for fd in ("0", "1", "2"):
        try:
            value = os.readlink(f"/proc/{pid}/fd/{fd}")
        except OSError:
            continue
        if value.startswith("/dev/pts/"):
            return value.removesuffix(" (deleted)")
    return ""


def process_cwd(pid: int) -> str:
    if pid <= 0:
        return ""
    try:
        return os.readlink(f"/proc/{pid}/cwd")
    except OSError:
        return ""


def is_codex_cli_process(pid: int) -> bool:
    argv = process_argv(pid)
    if not argv:
        return False
    executable = Path(argv[0]).name.casefold()
    if executable not in {"codex", "codex.exe", "codex-linux-sandbox"}:
        return False
    return not any(Path(argument).name.casefold() == "app-server" for argument in argv[1:])


def ancestor_pids(pid: int, limit: int = 32) -> Iterator[int]:
    seen: set[int] = set()
    current = parse_pid(pid)
    for _ in range(limit):
        if not current or current in seen:
            return
        seen.add(current)
        yield current
        current = process_parent_pid(current)


def find_codex_process(parent_pid: int | None = None, pane_pid: int = 0, tty: str = "") -> int:
    for candidate in ancestor_pids(parent_pid or os.getppid()):
        if is_codex_cli_process(candidate):
            return candidate

    if pane_pid > 0:
        for path in Path("/proc").glob("[0-9]*"):
            candidate = parse_pid(path.name)
            if not candidate or not is_codex_cli_process(candidate):
                continue
            if pane_pid in set(ancestor_pids(candidate)):
                return candidate

    if tty:
        for path in Path("/proc").glob("[0-9]*"):
            candidate = parse_pid(path.name)
            if not candidate or not is_codex_cli_process(candidate):
                continue
            if process_tty(candidate) == tty:
                return candidate
    return 0


def tmux_pane_identity(pane_id: str) -> dict[str, Any]:
    if not TMUX_PANE_RE.fullmatch(pane_id):
        return {}
    try:
        result = subprocess.run(
            ["tmux", "display-message", "-p", "-t", pane_id, "#{pane_id}\t#{pane_pid}"],
            check=True,
            capture_output=True,
            text=True,
            timeout=1,
        )
    except (OSError, subprocess.SubprocessError):
        return {}
    values = result.stdout.strip().split("\t")
    if len(values) != 2 or values[0] != pane_id:
        return {}
    pane_pid = parse_pid(values[1])
    pane_start_time = process_start_time(pane_pid)
    if not pane_pid or not pane_start_time:
        return {}
    return {
        "tmux_pane_id": pane_id,
        "tmux_pane_pid": pane_pid,
        "tmux_pane_pid_start_time": pane_start_time,
    }


def tmux_pane_for_tty(tty: str) -> str:
    if not tty:
        return ""
    try:
        result = subprocess.run(
            ["tmux", "list-panes", "-a", "-F", "#{pane_id}\t#{pane_tty}"],
            check=True,
            capture_output=True,
            text=True,
            timeout=1,
        )
    except (OSError, subprocess.SubprocessError):
        return ""
    for line in result.stdout.splitlines():
        values = line.split("\t", 1)
        if len(values) == 2 and values[1] == tty and TMUX_PANE_RE.fullmatch(values[0]):
            return values[0]
    return ""


def runtime_tty() -> str:
    for pid in (os.getpid(), *ancestor_pids(os.getppid())):
        tty = process_tty(pid)
        if tty:
            return tty
    return ""


def tmux_pane_catalog() -> list[dict[str, Any]]:
    try:
        result = subprocess.run(
            [
                "tmux",
                "list-panes",
                "-a",
                "-F",
                "#{pane_id}\t#{pane_pid}\t#{pane_tty}\t#{pane_current_path}\t#{pane_title}",
            ],
            check=True,
            capture_output=True,
            text=True,
            timeout=1,
        )
    except (OSError, subprocess.SubprocessError):
        return []
    panes: list[dict[str, Any]] = []
    for line in result.stdout.splitlines():
        values = line.split("\t", 4)
        if len(values) != 5 or not TMUX_PANE_RE.fullmatch(values[0]):
            continue
        pane_pid = parse_pid(values[1])
        pane_start_time = process_start_time(pane_pid)
        if not pane_pid or not pane_start_time:
            continue
        panes.append(
            {
                "tmux_pane_id": values[0],
                "tmux_pane_pid": pane_pid,
                "tmux_pane_pid_start_time": pane_start_time,
                "tty": values[2],
                "cwd": values[3],
                "title": values[4],
            }
        )
    return panes


def codex_process_catalog() -> list[dict[str, Any]]:
    processes: list[dict[str, Any]] = []
    for path in Path("/proc").glob("[0-9]*"):
        pid = parse_pid(path.name)
        if not pid or not is_codex_cli_process(pid):
            continue
        tty = process_tty(pid)
        start_time = process_start_time(pid)
        cwd = process_cwd(pid)
        if not tty or not start_time or not cwd:
            continue
        processes.append(
            {
                "pid": pid,
                "start_time": start_time,
                "tty": tty,
                "cwd": cwd,
                "argv": process_argv(pid),
            }
        )
    return processes


def owner_from_process(
    process: dict[str, Any], panes_by_tty: dict[str, list[dict[str, Any]]]
) -> dict[str, Any]:
    panes = panes_by_tty.get(str(process.get("tty") or ""), [])
    if len(panes) != 1:
        return {}
    pane = panes[0]
    return {
        "tmux_pane_id": pane["tmux_pane_id"],
        "tmux_pane_pid": pane["tmux_pane_pid"],
        "tmux_pane_pid_start_time": pane["tmux_pane_pid_start_time"],
        "codex_pid": process["pid"],
        "codex_pid_start_time": process["start_time"],
    }


def path_matches_cwd(candidate: str, cwd_value: str, *, allow_parent: bool = True) -> bool:
    try:
        candidate_path = Path(candidate).expanduser().resolve()
        cwd = Path(cwd_value).expanduser().resolve()
    except OSError:
        return False
    return candidate_path == cwd or (allow_parent and cwd in candidate_path.parents)


def owner_for_session_hints(
    session_id: str,
    cwd_value: str,
    catalog: dict[str, list[dict[str, Any]]] | None = None,
) -> dict[str, Any]:
    catalog = catalog or {
        "panes": tmux_pane_catalog(),
        "processes": codex_process_catalog(),
    }
    panes = catalog.get("panes", [])
    processes = catalog.get("processes", [])
    panes_by_tty: dict[str, list[dict[str, Any]]] = {}
    for pane in panes:
        panes_by_tty.setdefault(str(pane.get("tty") or ""), []).append(pane)

    hinted: list[dict[str, Any]] = []
    for process in processes:
        argv = process.get("argv") or []
        if session_id in argv and path_matches_cwd(str(process.get("cwd") or ""), cwd_value):
            hinted.append(process)
    if len(hinted) == 1:
        return owner_from_process(hinted[0], panes_by_tty)
    if len(hinted) > 1:
        return {}

    titled: list[dict[str, Any]] = []
    for pane in panes:
        title = str(pane.get("title") or "")
        if session_id.casefold() not in {value.casefold() for value in UUID_RE.findall(title)}:
            continue
        for process in processes:
            if process.get("tty") != pane.get("tty"):
                continue
            if path_matches_cwd(str(process.get("cwd") or ""), cwd_value):
                titled.append(process)
    if len(titled) == 1:
        return owner_from_process(titled[0], panes_by_tty)
    if len(titled) > 1:
        return {}

    exact = [
        process
        for process in processes
        if path_matches_cwd(str(process.get("cwd") or ""), cwd_value, allow_parent=False)
    ]
    if len(exact) == 1:
        return owner_from_process(exact[0], panes_by_tty)
    if not exact:
        parents = [
            process
            for process in processes
            if path_matches_cwd(str(process.get("cwd") or ""), cwd_value)
        ]
        if len(parents) == 1:
            return owner_from_process(parents[0], panes_by_tty)
    return {}


def capture_runtime_owner(session_id: str = "", cwd_value: str = "") -> dict[str, Any]:
    pane_id = str(os.environ.get("TMUX_PANE") or "").strip()
    pane = tmux_pane_identity(pane_id) if TMUX_PANE_RE.fullmatch(pane_id) else {}
    tty = runtime_tty()
    codex_pid = find_codex_process(
        pane_pid=parse_pid(pane.get("tmux_pane_pid")),
        tty=tty,
    )
    if not pane_id and codex_pid:
        pane_id = tmux_pane_for_tty(process_tty(codex_pid) or tty)
        pane = tmux_pane_identity(pane_id)
    owner: dict[str, Any] = dict(pane)
    if codex_pid:
        codex_start_time = process_start_time(codex_pid)
        if codex_start_time:
            owner.update(
                {
                    "codex_pid": codex_pid,
                    "codex_pid_start_time": codex_start_time,
                }
            )
    if owner:
        return owner
    if session_id:
        return owner_for_session_hints(session_id, cwd_value)
    return {}


def recover_runtime_owner(
    state: dict[str, Any], catalog: dict[str, list[dict[str, Any]]] | None = None
) -> dict[str, Any]:
    if not state.get("active_turn") or not state.get("active_turn_id"):
        return {}
    cwd_value = str(state.get("cwd") or "")
    if not cwd_value:
        return {}
    return owner_for_session_hints(str(state.get("session_id") or ""), cwd_value, catalog)


def owner_snapshot(state: dict[str, Any]) -> dict[str, Any]:
    return {field: state.get(field) for field in OWNER_FIELDS if state.get(field) not in (None, "", 0)}


def owner_signature(value: dict[str, Any]) -> tuple[str, ...]:
    return tuple(str(value.get(field) or "") for field in OWNER_FIELDS)


def process_identity_matches(pid: Any, start_time: Any) -> bool:
    parsed_pid = parse_pid(pid)
    expected_start_time = str(start_time or "")
    if not parsed_pid or not expected_start_time:
        return False
    return is_codex_cli_process(parsed_pid) and process_start_time(parsed_pid) == expected_start_time


def runtime_owner_is_alive(state: dict[str, Any]) -> bool:
    if not process_identity_matches(state.get("codex_pid"), state.get("codex_pid_start_time")):
        return False
    pane_id = str(state.get("tmux_pane_id") or "")
    if not pane_id:
        return True
    current_pane = tmux_pane_identity(pane_id)
    return bool(
        current_pane
        and owner_signature(current_pane)[0:3]
        == owner_signature(state)[0:3]
    )


def job_owner_matches(state: dict[str, Any], job: dict[str, Any]) -> bool:
    job_owner = job.get("owner")
    if isinstance(job_owner, dict) and job_owner:
        if owner_signature(state) != owner_signature(job_owner):
            return False
    return runtime_owner_is_alive(state)


def event_base_state(payload: dict[str, Any], session_id: str) -> dict[str, Any]:
    cwd = str(payload.get("cwd") or "")
    settings = plugin_settings()
    state = {
        "session_id": session_id,
        "cwd": cwd,
        "transcript_path": str(payload.get("transcript_path") or ""),
        "model": str(payload.get("model") or ""),
        "remote_socket": default_socket(),
        "api_base": settings.api_base,
    }
    state.update(capture_runtime_owner(session_id, cwd))
    return state


def ensure_state_fields(state: dict[str, Any]) -> None:
    state.setdefault("completed_turns", 0)
    state.setdefault("last_title_turn", 0)
    state.setdefault("recent_pairs", [])
    state.setdefault("active_turn", False)
    state.setdefault("active_turn_id", "")
    state.setdefault("last_stop_turn_id", "")
    state.setdefault("content_generation", 0)
    state.setdefault("first_summary_at", 0.0)
    state.setdefault("first_summary_queued_at", 0.0)
    state.setdefault("first_summary_retry_after", 0.0)
    state.setdefault("last_summary_at", 0.0)
    state.setdefault("last_summary_fingerprint", "")
    state.setdefault("summary_queued_at", 0.0)
    state.setdefault("summary_retry_after", 0.0)
    state.setdefault("summary_failure_count", 0)
    state.setdefault("summary_blocked_generation", 0)
    state.setdefault("title_updates_disabled_reason", "")
    state.setdefault("inactive_reason", "")
    state.setdefault("last_activity_at", parse_epoch(state.get("updated_at")))
    state.setdefault("last_transcript_mtime", 0.0)


def transcript_mtime(state: dict[str, Any]) -> float:
    transcript_value = str(state.get("transcript_path") or "")
    if not transcript_value:
        return 0.0
    transcript = Path(transcript_value).expanduser()
    try:
        return transcript.stat().st_mtime
    except OSError:
        return 0.0


def activity_epoch(state: dict[str, Any]) -> float:
    activity = parse_epoch(state.get("last_activity_at"))
    if not activity:
        activity = parse_epoch(state.get("updated_at"))
    return max(activity, transcript_mtime(state))


def handle_user_prompt(root: Path, payload: dict[str, Any], *, enqueue: bool = True) -> dict[str, Any] | None:
    session_id = str(payload.get("session_id") or "")
    raw_prompt = str(payload.get("prompt") or "")
    if not UUID_RE.fullmatch(session_id) or not raw_prompt or is_bootstrap_text(raw_prompt):
        return None
    prompt = clean_text(raw_prompt, DIALOGUE_MESSAGE_CLIP)

    def mutate(state: dict[str, Any]) -> tuple[dict[str, Any], dict[str, Any] | None]:
        ensure_state_fields(state)
        for field in OWNER_FIELDS:
            state.pop(field, None)
        state.update(event_base_state(payload, session_id))
        event_now = now_epoch()
        state["root_initialized"] = True
        first_prompt = str(state.get("first_user_prompt") or "") or prompt
        state["first_user_prompt"] = first_prompt
        state["pending_user"] = clean_text(prompt, USER_CLIP)
        state["active_turn"] = True
        state["active_turn_id"] = str(payload.get("turn_id") or "")
        state["last_stop_turn_id"] = ""
        state["last_error"] = ""
        state["title_updates_disabled_reason"] = ""
        state["summary_blocked_generation"] = 0
        state["summary_failure_count"] = 0
        state["inactive_reason"] = ""
        if not state.get("first_summary_at"):
            state["first_summary_retry_after"] = 0.0
        state["summary_queued_at"] = 0.0
        state["summary_retry_after"] = 0.0
        state["content_generation"] = int(state.get("content_generation") or 0) + 1
        state["last_activity_at"] = event_now
        state["last_transcript_mtime"] = max(
            float(state.get("last_transcript_mtime") or 0),
            transcript_mtime(state),
        )
        state["updated_at"] = now_iso()
        job: dict[str, Any] | None = None
        if (
            not state.get("first_summary_at")
            and not state.get("first_summary_queued_at")
            and parse_epoch(state.get("first_summary_retry_after")) <= now_epoch()
        ):
            settings = plugin_settings()
            title = local_title(
                first_prompt,
                fallback=default_title_for_language(settings.language),
                max_length=settings.max_title_length,
            )
            state["title"] = title
            state["title_source"] = "local-first-pending"
            state["first_summary_queued_at"] = event_now
            job = {
                "kind": "first-summary",
                "session_id": session_id,
                "prompt": first_prompt,
                "title_turn": 0,
                "remote_socket": state["remote_socket"],
                "api_base": state.get("api_base") or "",
                "content_generation": state.get("content_generation", 0),
                "claimed_at": event_now,
                "owner": owner_snapshot(state),
            }
        return state, job

    state, job = update_state(root, session_id, mutate)
    if enqueue and job:
        enqueue_job(root, job)
    return job


def handle_stop(root: Path, payload: dict[str, Any], *, enqueue: bool = True) -> dict[str, Any] | None:
    session_id = str(payload.get("session_id") or "")
    turn_id = str(payload.get("turn_id") or "")
    assistant = clean_text(str(payload.get("last_assistant_message") or ""), ASSISTANT_CLIP)
    path = state_path(root, session_id)
    if not UUID_RE.fullmatch(session_id) or not turn_id or not path.exists():
        return None

    def mutate(state: dict[str, Any]) -> tuple[dict[str, Any], dict[str, Any] | None]:
        ensure_state_fields(state)
        if not state.get("root_initialized"):
            return state, None
        active_turn_id = str(state.get("active_turn_id") or "")
        if active_turn_id and active_turn_id != turn_id:
            return state, None
        if not active_turn_id and not state.get("active_turn"):
            return state, None
        if state.get("last_stop_turn_id") == turn_id:
            return state, None
        user = clean_text(str(state.get("pending_user") or ""), USER_CLIP)
        state.update(event_base_state(payload, session_id))
        state["active_turn"] = False
        state["active_turn_id"] = ""
        state["last_stop_turn_id"] = turn_id
        state["pending_user"] = ""
        state["summary_queued_at"] = 0.0
        state["summary_retry_after"] = 0.0
        state["last_activity_at"] = now_epoch()
        state["updated_at"] = now_iso()
        if not assistant:
            return state, None
        pairs = list(state.get("recent_pairs") or [])
        pairs.append({"user": user, "assistant": assistant})
        pairs = pairs[-RECENT_PAIR_LIMIT:]
        completed = int(state.get("completed_turns") or 0) + 1
        state["recent_pairs"] = pairs
        state["completed_turns"] = completed
        state["last_turn_id"] = turn_id
        state["content_generation"] = int(state.get("content_generation") or 0) + 1
        state["last_transcript_mtime"] = max(
            float(state.get("last_transcript_mtime") or 0),
            transcript_mtime(state),
        )
        return state, None

    state, job = update_state(root, session_id, mutate)
    if enqueue and job:
        enqueue_job(root, job)
    return job


def enqueue_job(root: Path, job: dict[str, Any]) -> Path:
    directory = root / JOB_DIR_NAME
    directory.mkdir(parents=True, exist_ok=True)
    job_path = directory / f"{job['session_id']}-{job['kind']}-{time.time_ns()}.json"
    atomic_write_json(job_path, job)
    try:
        subprocess.Popen(
            [sys.executable, str(Path(__file__).resolve()), "worker", str(job_path)],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            start_new_session=True,
            close_fds=True,
        )
    except Exception:
        job_path.unlink(missing_ok=True)
        raise
    return job_path


def append_log(root: Path, message: str) -> None:
    path = root / "log" / LOG_NAME
    path.parent.mkdir(parents=True, exist_ok=True)
    lock_path = path.parent / LOG_LOCK_NAME
    line = f"{now_iso()} {message}\n"
    max_bytes = plugin_settings().log_max_bytes
    with file_lock(lock_path):
        try:
            if path.exists() and path.stat().st_size + len(line.encode("utf-8")) > max_bytes:
                for number in range(LOG_BACKUP_COUNT, 0, -1):
                    source = path.with_name(f"{path.name}.{number}")
                    target = path.with_name(f"{path.name}.{number + 1}")
                    if source.exists():
                        if number == LOG_BACKUP_COUNT:
                            source.unlink(missing_ok=True)
                        else:
                            os.replace(source, target)
                if path.exists():
                    os.replace(path, path.with_name(f"{path.name}.1"))
        except OSError:
            pass
        with path.open("a", encoding="utf-8") as handle:
            handle.write(line)


def load_provider_health(root: Path) -> dict[str, Any]:
    value = load_json(provider_health_path(root))
    value.setdefault("failure_count", 0)
    value.setdefault("retry_after", 0.0)
    value.setdefault("lease_until", 0.0)
    value.setdefault("last_status", 0)
    return value


def acquire_provider_lease(root: Path, now: float | None = None) -> str:
    now = now if now is not None else now_epoch()
    lease_seconds = plugin_settings().provider_lease_seconds
    path = provider_health_path(root)
    with file_lock(provider_lock_path(root)):
        health = load_provider_health(root)
        if parse_epoch(health.get("lease_until")) > now:
            return "provider-busy"
        if parse_epoch(health.get("retry_after")) > now:
            return "provider-backoff"
        health["lease_until"] = now + lease_seconds
        health["updated_at"] = now_iso()
        atomic_write_json(path, health)
    return "ok"


def provider_retry_after(root: Path) -> float:
    return parse_epoch(load_provider_health(root).get("retry_after"))


def record_provider_result(root: Path, status: int = 0, *, success: bool) -> None:
    now = now_epoch()
    settings = plugin_settings()
    path = provider_health_path(root)
    with file_lock(provider_lock_path(root)):
        health = load_provider_health(root)
        health["lease_until"] = 0.0
        health["last_status"] = status
        if success:
            health["failure_count"] = 0
            health["retry_after"] = 0.0
        else:
            failures = int(health.get("failure_count") or 0) + 1
            health["failure_count"] = failures
            if status in {401, 403}:
                delay = min(
                    60 * 60,
                    settings.summary_auth_retry_seconds * (2 ** min(failures - 1, 2)),
                )
            elif status == 429 or status >= 500:
                delay = min(
                    settings.summary_transient_retry_max_seconds,
                    settings.summary_retry_seconds * (2 ** min(failures - 1, 8)),
                )
            else:
                delay = 0
            health["retry_after"] = now + delay if delay else 0.0
        health["updated_at"] = now_iso()
        atomic_write_json(path, health)


class UnixWebSocket:
    def __init__(self, path: str, timeout: float = 5.0) -> None:
        self.socket = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.socket.settimeout(timeout)
        self.socket.connect(path.removeprefix("unix://"))
        key = base64.b64encode(os.urandom(16)).decode()
        request = (
            "GET / HTTP/1.1\r\n"
            "Host: localhost\r\n"
            "Upgrade: websocket\r\n"
            "Connection: Upgrade\r\n"
            f"Sec-WebSocket-Key: {key}\r\n"
            "Sec-WebSocket-Version: 13\r\n\r\n"
        )
        self.socket.sendall(request.encode("ascii"))
        headers = self._receive_headers()
        if not headers.startswith(b"HTTP/1.1 101 "):
            raise RuntimeError(f"WebSocket upgrade failed: {headers[:120]!r}")
        expected = base64.b64encode(
            hashlib.sha1((key + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11").encode()).digest()
        ).decode()
        if f"sec-websocket-accept: {expected}".lower().encode() not in headers.lower():
            raise RuntimeError("WebSocket accept key mismatch")

    def _receive_headers(self) -> bytes:
        data = b""
        while b"\r\n\r\n" not in data:
            block = self.socket.recv(4096)
            if not block:
                raise RuntimeError("WebSocket peer closed during upgrade")
            data += block
            if len(data) > 65536:
                raise RuntimeError("WebSocket response headers are too large")
        return data

    def _recv_exact(self, size: int) -> bytes:
        data = b""
        while len(data) < size:
            block = self.socket.recv(size - len(data))
            if not block:
                raise RuntimeError("WebSocket peer closed")
            data += block
        return data

    def _send_frame(self, opcode: int, payload: bytes) -> None:
        mask = os.urandom(4)
        length = len(payload)
        frame = bytearray([0x80 | opcode])
        if length < 126:
            frame.append(0x80 | length)
        elif length < 65536:
            frame.extend((0x80 | 126,))
            frame.extend(struct.pack("!H", length))
        else:
            frame.extend((0x80 | 127,))
            frame.extend(struct.pack("!Q", length))
        frame.extend(mask)
        frame.extend(bytes(value ^ mask[index % 4] for index, value in enumerate(payload)))
        self.socket.sendall(frame)

    def send_json(self, value: dict[str, Any]) -> None:
        self._send_frame(0x1, json.dumps(value, ensure_ascii=False).encode("utf-8"))

    def receive_json(self) -> dict[str, Any]:
        fragments = bytearray()
        while True:
            first, second = self._recv_exact(2)
            final = bool(first & 0x80)
            opcode = first & 0x0F
            length = second & 0x7F
            if length == 126:
                length = struct.unpack("!H", self._recv_exact(2))[0]
            elif length == 127:
                length = struct.unpack("!Q", self._recv_exact(8))[0]
            mask = self._recv_exact(4) if second & 0x80 else b""
            payload = self._recv_exact(length)
            if mask:
                payload = bytes(value ^ mask[index % 4] for index, value in enumerate(payload))
            if opcode == 0x8:
                raise RuntimeError("WebSocket peer closed")
            if opcode == 0x9:
                self._send_frame(0xA, payload)
                continue
            if opcode in (0x0, 0x1):
                fragments.extend(payload)
                if final:
                    value = json.loads(fragments.decode("utf-8"))
                    if isinstance(value, dict):
                        return value
                    fragments.clear()

    def close(self) -> None:
        try:
            self._send_frame(0x8, b"")
        except OSError:
            pass
        self.socket.close()


def receive_response(client: UnixWebSocket, request_id: int) -> dict[str, Any]:
    while True:
        value = client.receive_json()
        if value.get("id") == request_id:
            return value


def initialize_app_server(client: UnixWebSocket) -> None:
    client.send_json(
        {
            "id": 1,
            "method": "initialize",
            "params": {
                "clientInfo": {
                    "name": "codex-thread-title",
                    "title": "Codex Thread Title Hook",
                    "version": "3.0",
                },
                "capabilities": {"experimentalApi": True},
            },
        }
    )
    initialized = receive_response(client, 1)
    if "error" in initialized:
        raise RuntimeError(str(initialized["error"]))
    client.send_json({"method": "initialized"})


def set_thread_name(socket_path: str, session_id: str, title: str) -> None:
    client = UnixWebSocket(socket_path)
    try:
        initialize_app_server(client)
        client.send_json(
            {
                "id": 2,
                "method": "thread/name/set",
                "params": {"threadId": session_id, "name": title},
            }
        )
        renamed = receive_response(client, 2)
        if "error" in renamed:
            raise RuntimeError(str(renamed["error"]))
    finally:
        client.close()


def read_thread_dialogue(socket_path: str, session_id: str) -> str:
    client = UnixWebSocket(socket_path)
    try:
        initialize_app_server(client)
        client.send_json(
            {
                "id": 2,
                "method": "thread/read",
                "params": {"threadId": session_id, "includeTurns": True},
            }
        )
        response = receive_response(client, 2)
        if "error" in response:
            raise RuntimeError(str(response["error"]))
        result = response.get("result") or {}
        thread = result.get("thread") or {}
        return format_dialogue(thread_messages(thread))
    finally:
        client.close()


def content_text(value: Any) -> str:
    if isinstance(value, str):
        return value
    if not isinstance(value, list):
        return ""
    parts: list[str] = []
    for item in value:
        if isinstance(item, str):
            parts.append(item)
        elif isinstance(item, dict) and isinstance(item.get("text"), str):
            parts.append(item["text"])
    return "\n".join(parts)


def thread_messages(thread: dict[str, Any]) -> list[tuple[str, str]]:
    messages: list[tuple[str, str]] = []
    for turn in thread.get("turns") or []:
        if not isinstance(turn, dict):
            continue
        for item in turn.get("items") or []:
            if not isinstance(item, dict):
                continue
            item_type = str(item.get("type") or "")
            if item_type == "userMessage":
                text = content_text(item.get("content"))
                role = "用户"
            elif item_type == "agentMessage":
                text = str(item.get("text") or "")
                role = "助手"
            else:
                continue
            text = clean_text(text, DIALOGUE_MESSAGE_CLIP)
            if text and not is_bootstrap_text(text):
                messages.append((role, text))
    return messages


def transcript_messages(transcript: Path) -> list[tuple[str, str]]:
    messages: list[tuple[str, str]] = []
    for item in read_jsonl(transcript):
        if item.get("type") != "response_item":
            continue
        payload = item.get("payload")
        if not isinstance(payload, dict):
            continue
        role = str(payload.get("role") or "")
        if role not in {"user", "assistant"}:
            continue
        text = content_text(payload.get("content"))
        if not text and isinstance(payload.get("text"), str):
            text = payload["text"]
        text = clean_text(text, DIALOGUE_MESSAGE_CLIP)
        if text and not is_bootstrap_text(text):
            messages.append(("用户" if role == "user" else "助手", text))
    return messages


def format_dialogue(messages: list[tuple[str, str]]) -> str:
    blocks = [f"{role}：{text}" for role, text in messages if text]
    dialogue = "\n\n".join(blocks)
    if len(dialogue) <= MAX_DIALOGUE_CHARS:
        return dialogue
    first = blocks[0] if blocks else ""
    tail_limit = max(MAX_DIALOGUE_CHARS - len(first) - 40, 0)
    tail = dialogue[-tail_limit:] if tail_limit else ""
    return f"{first}\n\n……（省略较早内容）……\n\n{tail}"


def fallback_title_from_dialogue(
    dialogue: str,
    fallback: str = "",
    *,
    language: str = "zh-CN",
    max_length: int = MAX_TITLE_LENGTH,
) -> str:
    users = [line.removeprefix("用户：").strip() for line in dialogue.splitlines() if line.startswith("用户：")]
    return local_title(
        users[-1] if users else fallback,
        fallback=fallback or default_title_for_language(language),
        max_length=max_length,
    )


def dialogue_fingerprint(dialogue: str) -> str:
    return hashlib.sha256(dialogue.encode("utf-8")).hexdigest()


def read_job_dialogue(root: Path, job: dict[str, Any], state: dict[str, Any]) -> str:
    if job.get("kind") == "first-summary":
        return format_dialogue([("用户", clean_text(str(job.get("prompt") or ""), DIALOGUE_MESSAGE_CLIP))])

    socket_path = str(job.get("remote_socket") or state.get("remote_socket") or default_socket())
    session_id = str(job.get("session_id") or state.get("session_id") or "")
    try:
        dialogue = read_thread_dialogue(socket_path, session_id)
        if dialogue:
            return dialogue
    except Exception as exc:
        append_log(root, f"{session_id} thread/read {type(exc).__name__}: {exc}")

    transcript = Path(str(state.get("transcript_path") or "")).expanduser()
    if str(state.get("transcript_path") or "") and transcript.exists():
        dialogue = format_dialogue(transcript_messages(transcript))
        if dialogue:
            return dialogue
    return ""


def read_codex_config() -> tuple[dict[str, Any], str]:
    path = codex_home() / "config.toml"
    if not path.exists():
        return {}, ""
    try:
        with path.open("rb") as handle:
            value = tomllib.load(handle)
    except (OSError, tomllib.TOMLDecodeError) as exc:
        return {}, f"{type(exc).__name__}: {exc}"
    if not isinstance(value, dict):
        return {}, "Codex config must be a TOML table"
    return value, ""


def provider_candidates(api_base: str = "") -> list[tuple[str, str]]:
    settings = plugin_settings()
    codex_config, _ = read_codex_config()
    providers = codex_config.get("model_providers") or {}
    if not isinstance(providers, dict):
        providers = {}
    configured_name = settings.provider or str(codex_config.get("model_provider") or "")
    ordered_names: list[str] = []
    if configured_name:
        ordered_names.append(configured_name)
    ordered_names.extend(str(name) for name in providers if str(name) not in ordered_names)

    candidates: list[tuple[str, str]] = []
    if api_base or settings.api_base:
        configured_provider = providers.get(configured_name) or {}
        configured_key = settings.api_key_env or str(
            configured_provider.get("env_key") or ""
        )
        candidates.append(
            (
                (api_base or settings.api_base).rstrip("/"),
                configured_key or "OPENAI_API_KEY",
            )
        )

    for name in ordered_names:
        provider = providers.get(name) or {}
        if not isinstance(provider, dict):
            continue
        base_url = str(provider.get("base_url") or "").rstrip("/")
        env_key = str(provider.get("env_key") or "")
        if base_url and env_key:
            candidates.append((base_url, env_key))

    candidates.append(("https://api.openai.com/v1", settings.api_key_env or "OPENAI_API_KEY"))
    unique: list[tuple[str, str]] = []
    for candidate in candidates:
        if candidate not in unique:
            unique.append(candidate)
    return unique


def provider_settings(root: Path, api_base: str) -> tuple[str, str]:
    del root
    candidates = provider_candidates(api_base)
    for base_url, env_key in candidates:
        if os.environ.get(env_key):
            return base_url, env_key
    return candidates[0]


def extract_response_text(value: dict[str, Any]) -> str:
    direct = value.get("output_text")
    if isinstance(direct, str) and direct.strip():
        return direct
    parts: list[str] = []
    for output in value.get("output") or []:
        if not isinstance(output, dict):
            continue
        for content in output.get("content") or []:
            if isinstance(content, dict) and isinstance(content.get("text"), str):
                parts.append(content["text"])
    return " ".join(parts)


def summarize_dialogue(root: Path, job: dict[str, Any], dialogue: str) -> tuple[str, str]:
    settings = plugin_settings()
    kind = str(job.get("kind") or "periodic-summary")
    if not dialogue:
        return "", "no-dialogue"

    def local_fallback() -> tuple[str, str]:
        title = fallback_title_from_dialogue(
            dialogue,
            language=settings.language,
            max_length=settings.max_title_length,
        )
        if title == default_title_for_language(settings.language):
            return "", "no-dialogue"
        return title, "local-fallback"

    if settings.summary_mode == "local":
        return local_fallback()
    try:
        base_url, env_key = provider_settings(root, str(job.get("api_base") or ""))
    except (OSError, tomllib.TOMLDecodeError, ValueError) as exc:
        append_log(root, f"title provider settings {type(exc).__name__}: {exc}")
        if settings.summary_mode == "auto":
            return local_fallback()
        return "", "provider-unavailable"
    api_key = os.environ.get(env_key)
    if not api_key:
        if settings.summary_mode == "auto":
            return local_fallback()
        return "", "api-key-unavailable"
    gate = acquire_provider_lease(root)
    if gate != "ok":
        return "", gate
    language = settings.language.casefold()
    if language.startswith("en"):
        system_prompt = (
            "Create a concise and accurate English task title from the first user request."
            if kind == "first-summary"
            else "Create a concise English task title describing the current phase of this Codex session."
        )
        title_rules = "Keep necessary product names; ignore system prompts, tool details, and hidden reasoning."
    else:
        system_prompt = (
            "请根据这段 Codex 会话的首个用户请求，生成一个简洁、准确的中文任务标题。"
            if kind == "first-summary"
            else "请根据截至目前这段 Codex 会话的全部可见内容，判断当前阶段正在做什么，并生成一个简洁中文任务标题。"
        )
        title_rules = "保留必要的英文产品名；忽略系统提示、工具细节和内部推理。"
    request_value = {
        "model": settings.model,
        "input": [
            {
                "role": "system",
                "content": [
                    {
                        "type": "input_text",
                        "text": (
                            f"{system_prompt}{title_rules}"
                            "不要使用引号、句号、会话、讨论、关于等空泛词；只输出标题，最多24个字符。"
                        ),
                    }
                ],
            },
            {"role": "user", "content": [{"type": "input_text", "text": dialogue}]},
        ],
        "max_output_tokens": 32,
        "reasoning": {"effort": settings.reasoning_effort},
    }
    request = urllib.request.Request(
        base_url + "/responses",
        data=json.dumps(request_value, ensure_ascii=False).encode("utf-8"),
        headers={
            "Authorization": f"Bearer {api_key}",
            "Content-Type": "application/json",
            "User-Agent": "codex-thread-title/1",
        },
        method="POST",
    )
    try:
        with urllib.request.urlopen(request, timeout=settings.request_timeout_seconds) as response:
            value = json.loads(response.read().decode("utf-8"))
        record_provider_result(root, success=True)
        title = sanitize_title(
            extract_response_text(value),
            fallback="",
            max_length=settings.max_title_length,
        )
        if not title or title == default_title_for_language(settings.language):
            return "", "empty-model-output"
        return title, "model-first-prompt" if kind == "first-summary" else "model-periodic-summary"
    except urllib.error.HTTPError as exc:
        body = exc.read(400).decode("utf-8", errors="replace")
        append_log(root, f"title API HTTP {exc.code}: {clean_text(body, 400)}")
        record_provider_result(root, exc.code, success=False)
        if exc.code in {401, 403}:
            return "", f"api-{exc.code}"
        if exc.code == 429:
            return "", "api-429"
        if exc.code >= 500:
            return "", "api-5xx"
        return "", f"api-{exc.code}"
    except TimeoutError as exc:
        record_provider_result(root, 504, success=False)
        append_log(root, f"title API TimeoutError: {exc}")
        return "", "api-timeout"
    except (OSError, urllib.error.URLError, json.JSONDecodeError, ValueError) as exc:
        record_provider_result(root, 503, success=False)
        append_log(root, f"title API {type(exc).__name__}: {exc}")
        return "", "api-network"


def claim_field(kind: str) -> str:
    return "first_summary_queued_at" if kind == "first-summary" else "summary_queued_at"


def claim_matches(state: dict[str, Any], job: dict[str, Any]) -> bool:
    queued_at = parse_epoch(state.get(claim_field(str(job.get("kind") or ""))))
    if not queued_at:
        return False
    claimed_at = parse_epoch(job.get("claimed_at"))
    return not claimed_at or abs(queued_at - claimed_at) < 0.01


def job_is_current(state: dict[str, Any], job: dict[str, Any]) -> bool:
    ensure_state_fields(state)
    kind = str(job.get("kind") or "")
    if not state.get("root_initialized") or state.get("session_id") != job.get("session_id"):
        return False
    if not claim_matches(state, job) or not job_owner_matches(state, job):
        return False
    if kind in {"periodic-summary", "summarize"}:
        return bool(
            state.get("active_turn")
            and int(state.get("content_generation") or 0) == int(job.get("content_generation") or 0)
        )
    if kind == "first-summary":
        return not state.get("first_summary_at")
    return True


def classify_failure_source(value: Any) -> str:
    message = str(value or "").casefold()
    if "ephemeral thread does not support metadata updates" in message:
        return "ephemeral-unsupported"
    if "no rollout found" in message:
        return "no-rollout"
    return "worker-error"


def retry_policy(
    root: Path,
    state: dict[str, Any],
    source: str,
    now: float | None = None,
) -> tuple[bool, float, str]:
    now = now if now is not None else now_epoch()
    settings = plugin_settings()
    source = source or "worker-error"
    permanent = {
        "ephemeral-unsupported",
        "api-400",
        "api-404",
        "api-409",
        "api-422",
    }
    if source in permanent:
        return False, 0.0, source
    if source == "no-rollout":
        failures = int(state.get("summary_failure_count") or 0)
        if failures >= len(NO_ROLLOUT_RETRY_DELAYS):
            return False, 0.0, source
        return True, float(NO_ROLLOUT_RETRY_DELAYS[failures]), source
    if source in {"api-401", "api-403", "api-429", "provider-backoff"}:
        return True, max(settings.summary_retry_seconds, provider_retry_after(root) - now), source
    if source in {"api-5xx", "api-timeout", "api-network", "api-key-unavailable", "provider-unavailable"}:
        failures = int(state.get("summary_failure_count") or 0)
        delay = min(
            settings.summary_transient_retry_max_seconds,
            settings.summary_retry_seconds * (2 ** min(failures, 8)),
        )
        return True, float(delay), source
    if source == "provider-busy":
        return True, float(settings.summary_retry_seconds), source
    return True, float(settings.summary_retry_seconds), source


def worker_command(args: argparse.Namespace) -> int:
    root = plugin_data()
    job_path = Path(args.job).expanduser()
    job = load_json(job_path)
    kind = str(job.get("kind") or "")
    session_id = str(job.get("session_id") or "")
    try:
        if not job:
            return 0
        state = load_json(state_path(root, session_id))
        if not state:
            return 0
        ensure_state_fields(state)
        if not job_is_current(state, job):
            release_claim(root, job, retry=False)
            return 0

        fingerprint = ""
        if kind in {"first-summary", "periodic-summary", "summarize"}:
            dialogue = read_job_dialogue(root, job, state)
            current = load_json(state_path(root, session_id))
            if not job_is_current(current, job):
                release_claim(root, job, retry=False)
                return 0
            fingerprint = dialogue_fingerprint(dialogue)
            if kind != "first-summary" and fingerprint == str(current.get("last_summary_fingerprint") or ""):
                def record_no_change(value: dict[str, Any]) -> tuple[dict[str, Any], None]:
                    ensure_state_fields(value)
                    if not claim_matches(value, job):
                        return value, None
                    value["summary_queued_at"] = 0.0
                    value["summary_retry_after"] = 0.0
                    value["last_summary_at"] = now_epoch()
                    value["last_summary_fingerprint"] = fingerprint
                    value["updated_at"] = now_iso()
                    return value, None

                state, _ = update_state(root, session_id, record_no_change)
                return 0
            title, source = summarize_dialogue(root, job, dialogue)
            if not title or source not in {
                "local-fallback",
                "model-first-prompt",
                "model-periodic-summary",
            }:
                release_claim(
                    root,
                    job,
                    f"summary skipped: {source}",
                    retry=None,
                    failure_source=source,
                )
                return 0
        else:
            title = sanitize_title(str(job.get("title") or ""))
            source = "local-first-prompt"

        current = load_json(state_path(root, session_id))
        if not job_is_current(current, job):
            release_claim(root, job, retry=False)
            return 0
        set_thread_name(str(job.get("remote_socket") or current.get("remote_socket") or default_socket()), session_id, title)

        def mutate(value: dict[str, Any]) -> tuple[dict[str, Any], None]:
            ensure_state_fields(value)
            if not claim_matches(value, job):
                return value, None
            value["title"] = title
            value["title_source"] = source
            value["last_error"] = ""
            value["summary_failure_count"] = 0
            value["summary_blocked_generation"] = 0
            value["title_updates_disabled_reason"] = ""
            value["updated_at"] = now_iso()
            if kind == "first-summary":
                value["first_summary_at"] = now_epoch()
                value["first_summary_queued_at"] = 0.0
                value["first_summary_retry_after"] = 0.0
                value["last_summary_at"] = value["first_summary_at"]
            elif kind in {"periodic-summary", "summarize"}:
                value["summary_queued_at"] = 0.0
                value["summary_retry_after"] = 0.0
                value["last_summary_at"] = now_epoch()
                value["last_summary_fingerprint"] = fingerprint
            else:
                title_turn = int(job.get("title_turn") or 0)
                if title_turn >= int(value.get("last_title_turn") or 0):
                    value["last_title_turn"] = title_turn
            return value, None

        state, _ = update_state(root, session_id, mutate)
    except Exception as exc:
        append_log(root, f"{job.get('session_id', 'unknown')} {type(exc).__name__}: {exc}")
        if UUID_RE.fullmatch(session_id) and state_path(root, session_id).exists():
            release_claim(
                root,
                job,
                f"{type(exc).__name__}: {exc}",
                retry=None,
                failure_source=classify_failure_source(exc),
            )
        return 1
    finally:
        job_path.unlink(missing_ok=True)
    return 0


def claim_state_job(
    root: Path,
    session_id: str,
    kind: str | None = None,
    now: float | None = None,
    owner_catalog: dict[str, list[dict[str, Any]]] | None = None,
) -> dict[str, Any] | None:
    now = now if now is not None else now_epoch()
    settings = plugin_settings()
    path = state_path(root, session_id)
    if not path.exists():
        return None

    def mutate(state: dict[str, Any]) -> tuple[dict[str, Any], dict[str, Any] | None]:
        ensure_state_fields(state)
        if not state.get("root_initialized") or not UUID_RE.fullmatch(session_id):
            return state, None
        if not state.get("active_turn"):
            return state, None
        if not runtime_owner_is_alive(state):
            for field in OWNER_FIELDS:
                state.pop(field, None)
            owner = recover_runtime_owner(state, owner_catalog)
            if not owner:
                if now - activity_epoch(state) >= settings.idle_lease_seconds:
                    state["active_turn"] = False
                    state["active_turn_id"] = ""
                    state["pending_user"] = ""
                    state["first_summary_queued_at"] = 0.0
                    state["summary_queued_at"] = 0.0
                    state["first_summary_retry_after"] = 0.0
                    state["summary_retry_after"] = 0.0
                    state["inactive_reason"] = "owner-unavailable"
                    state["updated_at"] = now_iso()
                return state, None
            state.update(owner)
            if not runtime_owner_is_alive(state):
                return state, None

        remote_socket = str(state.get("remote_socket") or default_socket())
        api_base = str(state.get("api_base") or "")
        kinds = [kind] if kind else ["first-summary", "periodic-summary"]
        for candidate_kind in kinds:
            if candidate_kind == "first-summary":
                queued_at = parse_epoch(state.get("first_summary_queued_at"))
                if queued_at and now - queued_at < settings.summary_job_stale_seconds:
                    continue
                if queued_at:
                    state["first_summary_queued_at"] = 0.0
                prompt = str(state.get("first_user_prompt") or "")
                if (
                    not prompt
                    or state.get("first_summary_at")
                    or parse_epoch(state.get("first_summary_retry_after")) > now
                    or (
                        state.get("title_updates_disabled_reason")
                        and int(state.get("summary_blocked_generation") or 0)
                        == int(state.get("content_generation") or 0)
                    )
                ):
                    continue
                state["first_summary_queued_at"] = now
                state["updated_at"] = now_iso()
                return state, {
                    "kind": "first-summary",
                    "session_id": session_id,
                    "prompt": prompt,
                    "title_turn": 0,
                    "remote_socket": remote_socket,
                    "api_base": api_base,
                    "content_generation": state.get("content_generation", 0),
                    "claimed_at": now,
                    "owner": owner_snapshot(state),
                }

            if candidate_kind != "periodic-summary":
                continue
            if not state.get("first_summary_at"):
                continue
            queued_at = parse_epoch(state.get("summary_queued_at"))
            if queued_at and now - queued_at < settings.summary_job_stale_seconds:
                continue
            if queued_at:
                state["summary_queued_at"] = 0.0
            if (
                parse_epoch(state.get("summary_retry_after")) > now
                or (
                    state.get("title_updates_disabled_reason")
                    and int(state.get("summary_blocked_generation") or 0)
                    == int(state.get("content_generation") or 0)
                )
            ):
                continue
            last_summary_at = parse_epoch(state.get("last_summary_at"))
            if last_summary_at and now - last_summary_at < settings.summary_interval_seconds:
                continue
            state["summary_queued_at"] = now
            state["updated_at"] = now_iso()
            return state, {
                "kind": "periodic-summary",
                "session_id": session_id,
                "title_turn": int(state.get("completed_turns") or 0),
                "remote_socket": remote_socket,
                "api_base": api_base,
                "content_generation": state.get("content_generation", 0),
                "claimed_at": now,
                "owner": owner_snapshot(state),
            }
        return state, None

    state, job = update_state(root, session_id, mutate)
    return job


def release_claim(
    root: Path,
    job: dict[str, Any],
    error: str = "",
    *,
    retry: bool | None = True,
    failure_source: str = "",
) -> None:
    settings = plugin_settings()
    session_id = str(job.get("session_id") or "")
    if not UUID_RE.fullmatch(session_id) or not state_path(root, session_id).exists():
        return

    def mutate(state: dict[str, Any]) -> tuple[dict[str, Any], None]:
        ensure_state_fields(state)
        if not claim_matches(state, job):
            return state, None
        kind = str(job.get("kind") or "")
        if retry is None:
            should_retry, delay, source = retry_policy(root, state, failure_source, now_epoch())
            if should_retry:
                state["summary_failure_count"] = int(state.get("summary_failure_count") or 0) + 1
            else:
                state["title_updates_disabled_reason"] = source
                state["summary_blocked_generation"] = int(state.get("content_generation") or 0)
        else:
            should_retry, delay = retry, settings.summary_retry_seconds if retry else 0.0
        if kind == "first-summary":
            state["first_summary_queued_at"] = 0.0
            state["first_summary_retry_after"] = now_epoch() + delay if should_retry else 0.0
        elif kind in {"periodic-summary", "summarize"}:
            state["summary_queued_at"] = 0.0
            state["summary_retry_after"] = now_epoch() + delay if should_retry else 0.0
        if error:
            state["last_error"] = error
        state["updated_at"] = now_iso()
        return state, None

    update_state(root, session_id, mutate)


def prune_state_files(root: Path, now: float | None = None) -> None:
    now = now if now is not None else now_epoch()
    settings = plugin_settings()
    directory = state_dir(root)
    if not directory.exists():
        return
    for path in directory.glob("*.json"):
        state = load_json(path)
        if not state or state.get("active_turn"):
            continue
        last_activity = activity_epoch(state)
        if last_activity and now - last_activity > settings.state_retention_seconds:
            path.unlink(missing_ok=True)
            path.with_suffix(".lock").unlink(missing_ok=True)
    for path in directory.glob("*.lock"):
        if path.with_suffix(".json").exists():
            continue
        try:
            if now - path.stat().st_mtime > settings.stale_lock_seconds:
                path.unlink(missing_ok=True)
        except OSError:
            continue


def scheduler_scan(root: Path, now: float | None = None) -> int:
    scan_now = now if now is not None else now_epoch()
    queued = 0
    states = all_states(root)
    owner_catalog = {
        "panes": tmux_pane_catalog(),
        "processes": codex_process_catalog(),
    }
    for state in states:
        session_id = str(state.get("session_id") or "")
        if not UUID_RE.fullmatch(session_id):
            continue
        job = claim_state_job(root, session_id, now=scan_now, owner_catalog=owner_catalog)
        if job is None:
            continue
        try:
            enqueue_job(root, job)
            queued += 1
        except Exception as exc:
            release_claim(
                root,
                job,
                f"{type(exc).__name__}: {exc}",
                retry=None,
                failure_source="worker-error",
            )
            append_log(root, f"{session_id} enqueue {type(exc).__name__}: {exc}")
    prune_state_files(root, scan_now)
    rebuild_index(root, all_states(root), scan_now)
    return queued


def scheduler_process_is_alive(pid: int) -> bool:
    if pid <= 0:
        return False
    try:
        os.kill(pid, 0)
    except OSError:
        return False
    argv = process_argv(pid)
    script_name = Path(__file__).name
    return (
        any(Path(argument).name == script_name for argument in argv)
        and "scheduler" in argv
        and "--persistent" in argv
    )


def scheduler_is_running(root: Path) -> bool:
    value = load_json(scheduler_pid_path(root))
    pid = parse_pid(value.get("pid"))
    if scheduler_process_is_alive(pid):
        return True
    scheduler_pid_path(root).unlink(missing_ok=True)
    return False


def ensure_scheduler(root: Path) -> bool:
    root.mkdir(parents=True, exist_ok=True)
    if scheduler_is_running(root):
        return False
    lock_path = scheduler_lock_path(root)
    with lock_path.open("a+", encoding="utf-8") as lock_file:
        try:
            fcntl.flock(lock_file.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            return False
        if scheduler_is_running(root):
            return False
        try:
            process = subprocess.Popen(
                [sys.executable, str(Path(__file__).resolve()), "scheduler", "--persistent"],
                stdin=subprocess.DEVNULL,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                start_new_session=True,
                close_fds=True,
            )
        except OSError:
            return False
        atomic_write_json(
            scheduler_pid_path(root),
            {"pid": process.pid, "started_at": now_iso()},
        )
        return True


def scheduler_command(args: argparse.Namespace) -> int:
    root = plugin_data()
    if getattr(args, "once", False):
        scheduler_scan(root)
        return 0

    lock_path = scheduler_lock_path(root)
    root.mkdir(parents=True, exist_ok=True)
    try:
        lock_file = lock_path.open("a+", encoding="utf-8")
        fcntl.flock(lock_file.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
    except (BlockingIOError, OSError):
        try:
            lock_file.close()
        except UnboundLocalError:
            pass
        return 0

    atomic_write_json(
        scheduler_pid_path(root),
        {"pid": os.getpid(), "started_at": now_iso()},
    )
    try:
        while True:
            scheduler_scan(root)
            time.sleep(plugin_settings().scheduler_poll_seconds)
    except KeyboardInterrupt:
        return 0
    finally:
        value = load_json(scheduler_pid_path(root))
        if parse_pid(value.get("pid")) == os.getpid():
            scheduler_pid_path(root).unlink(missing_ok=True)
        fcntl.flock(lock_file.fileno(), fcntl.LOCK_UN)
        lock_file.close()


def load_hook_payload() -> dict[str, Any]:
    raw = sys.stdin.read()
    if not raw.strip():
        raise ValueError("empty hook payload")
    try:
        value = json.loads(raw)
    except (OSError, json.JSONDecodeError) as exc:
        raise ValueError("invalid hook payload") from exc
    if not isinstance(value, dict):
        raise ValueError("hook payload must be an object")
    return value


def hook_command(args: argparse.Namespace) -> int:
    started = time.monotonic()
    event = str(getattr(args, "event", "") or "")
    root = plugin_data()
    try:
        payload = load_hook_payload()
        if not event:
            event_name = str(payload.get("hook_event_name") or "").casefold()
            event = "user-prompt" if event_name in {"userpromptsubmit", "user_prompt_submit"} else "stop"
        if event == "user-prompt":
            handle_user_prompt(root, payload)
        else:
            handle_stop(root, payload)
        ensure_scheduler(root)
        return 0
    except Exception as exc:
        try:
            append_log(root, f"hook {event or 'unknown'} {type(exc).__name__}: {exc}")
        except OSError:
            pass
        return 1
    finally:
        elapsed = time.monotonic() - started
        if elapsed > SLOW_HOOK_SECONDS:
            try:
                append_log(root, f"hook {event or 'unknown'} slow {elapsed:.3f}s")
            except OSError:
                pass


def all_states(root: Path) -> list[dict[str, Any]]:
    directory = state_dir(root)
    if not directory.exists():
        return []
    states = []
    for path in directory.glob("*.json"):
        value = load_json(path)
        if value:
            states.append(value)
    return states


def resolve_entry(root: Path, selector: str) -> dict[str, Any]:
    states = all_states(root)
    entries = combined_index(root)
    if selector:
        for state in states:
            if state.get("session_id") == selector:
                return state
        for entry in entries.values():
            if entry.get("session_id") == selector:
                return entry
    if states:
        return max(states, key=lambda item: str(item.get("updated_at", "")))
    if entries:
        return max(entries.values(), key=lambda item: str(item.get("updated_at", "")))
    return {}


def list_command(args: argparse.Namespace) -> int:
    entries = sorted(
        combined_index(plugin_data()).values(),
        key=lambda item: str(item.get("updated_at", "")),
        reverse=True,
    )
    for item in entries[: args.limit]:
        print(f"{item.get('updated_at', '')}\t{item.get('title', '')}\t{item.get('session_id', '')}\t{item.get('cwd', '')}")
    return 0


def current_command(args: argparse.Namespace) -> int:
    entry = resolve_entry(plugin_data(), args.selector)
    if not entry:
        return 1
    print(f"{entry.get('title', '')}\t{entry.get('session_id', '')}\t{entry.get('cwd', '')}")
    return 0


def find_command(args: argparse.Namespace) -> int:
    query = args.query.casefold()
    matches = []
    for entry in combined_index(plugin_data()).values():
        haystack = "\n".join(str(entry.get(key, "")) for key in ("title", "session_id", "cwd", "first_user_prompt"))
        if query in haystack.casefold():
            matches.append(entry)
    for item in sorted(matches, key=lambda value: str(value.get("updated_at", "")), reverse=True):
        print(f"{item.get('updated_at', '')}\t{item.get('title', '')}\t{item.get('session_id', '')}\t{item.get('cwd', '')}")
    return 0


def resume_command(args: argparse.Namespace) -> int:
    entry = resolve_entry(plugin_data(), args.query)
    session_id = args.query if UUID_RE.fullmatch(args.query) else str(entry.get("session_id") or "")
    if not session_id:
        print(f"No title matched: {args.query}", file=sys.stderr)
        return 1
    command = ["codex", "resume", session_id]
    if args.print_only:
        print(" ".join(command))
        return 0
    return subprocess.call(command)


def status_command(args: argparse.Namespace) -> int:
    entry = resolve_entry(plugin_data(), args.selector)
    if not entry:
        return 1
    print(json.dumps(entry, ensure_ascii=False, indent=2, sort_keys=True))
    return 0


def refresh_command(args: argparse.Namespace) -> int:
    root = plugin_data()
    codex_root = codex_home()
    selector = args.selector
    transcript = Path(selector).expanduser() if selector else None
    if not transcript or not transcript.exists():
        files = sorted(
            (codex_root / "sessions").rglob("*.jsonl"),
            key=lambda path: path.stat().st_mtime,
            reverse=True,
        )
        transcript = files[0] if files else None
    if not transcript:
        return 1
    matches = UUID_RE.findall(transcript.name)
    session_id = matches[0] if matches else transcript.stem
    cwd = ""
    first_prompt = ""
    for item in read_jsonl(transcript):
        payload = item.get("payload")
        if item.get("type") == "session_meta" and isinstance(payload, dict):
            session_id = str(payload.get("id") or session_id)
            cwd = str(payload.get("cwd") or cwd)
        if item.get("type") == "response_item" and isinstance(payload, dict) and payload.get("role") == "user":
            text = content_text(payload.get("content"))
            if text and not is_bootstrap_text(text):
                first_prompt = clean_text(text, DIALOGUE_MESSAGE_CLIP)
                break
    state = {
        "session_id": session_id,
        "root_initialized": True,
        "cwd": cwd,
        "transcript_path": str(transcript),
        "first_user_prompt": first_prompt,
        "title": local_title(
            first_prompt,
            fallback=default_title_for_language(plugin_settings().language),
            max_length=plugin_settings().max_title_length,
        ),
        "title_source": "local-refresh-pending",
        "completed_turns": 0,
        "active_turn": False,
        "last_activity_at": now_epoch(),
        "first_summary_queued_at": now_epoch() if first_prompt else 0.0,
        "updated_at": now_iso(),
    }
    state.update(capture_runtime_owner(session_id, cwd))
    ensure_state_fields(state)
    atomic_write_json(state_path(root, session_id), state)
    rebuild_index(root)
    if first_prompt:
        enqueue_job(
            root,
            {
                "kind": "first-summary",
                "session_id": session_id,
                "prompt": first_prompt,
                "title_turn": 0,
                "remote_socket": default_socket(),
                "api_base": plugin_settings().api_base,
                "content_generation": state.get("content_generation", 0),
                "claimed_at": state.get("first_summary_queued_at", 0.0),
                "owner": owner_snapshot(state),
            },
        )
    print(f"{state['title']}\t{session_id}")
    return 0


def doctor_writable(path: Path) -> tuple[bool, str]:
    try:
        path.mkdir(parents=True, exist_ok=True)
        probe = path / f".doctor-{os.getpid()}.tmp"
        probe.write_text("ok\n", encoding="utf-8")
        probe.unlink()
    except OSError as exc:
        return False, f"not writable: {exc}"
    return True, "writable"


def doctor_payload() -> dict[str, Any]:
    data_root = plugin_data()
    codex_root = codex_home()
    plugin_root = Path(
        os.environ.get("PLUGIN_ROOT", str(Path(__file__).resolve().parents[1]))
    ).expanduser()
    settings = plugin_settings()
    config_error = read_plugin_config()[1]
    codex_config, codex_config_error = read_codex_config()
    checks: dict[str, dict[str, str]] = {}

    def add(name: str, status: str, message: str) -> None:
        checks[name] = {"status": status, "message": message}

    if sys.version_info >= (3, 11):
        add("python", "ok", f"{sys.version_info.major}.{sys.version_info.minor}")
    else:
        add("python", "error", "Python 3.11 or newer is required")

    if (plugin_root / "scripts" / "codex_thread_title.py").exists():
        add("plugin_script", "ok", str(plugin_root / "scripts" / "codex_thread_title.py"))
    else:
        add("plugin_script", "error", "plugin script not found")
    if (plugin_root / "hooks" / "hooks.json").exists():
        add("plugin_hooks", "ok", str(plugin_root / "hooks" / "hooks.json"))
    else:
        add("plugin_hooks", "error", "hooks.json not found")

    if codex_root.is_dir():
        add("codex_home", "ok", str(codex_root))
    else:
        add("codex_home", "error", f"directory not found: {codex_root}")
    if codex_config_error:
        add("codex_config", "error", codex_config_error)
    elif codex_config:
        add("codex_config", "ok", str(codex_root / "config.toml"))
    else:
        add("codex_config", "warning", "config.toml not found; OpenAI defaults will be used")

    if config_error:
        add("plugin_config", "error", config_error)
    else:
        add("plugin_config", "ok", str(plugin_config_path()))
    writable, writable_message = doctor_writable(data_root)
    add("plugin_data", "ok" if writable else "error", f"{data_root}: {writable_message}")

    socket_path = Path(default_socket().removeprefix("unix://"))
    if socket_path.exists():
        add("app_server_socket", "ok", str(socket_path))
    else:
        add("app_server_socket", "warning", f"not found: {socket_path}")

    base_url, env_key = provider_settings(data_root, "")
    if settings.summary_mode == "local":
        add("provider", "ok", "local mode; no provider request will be made")
    elif os.environ.get(env_key):
        add("provider", "ok", f"{base_url} via ${env_key}")
    elif settings.summary_mode == "auto":
        add("provider", "warning", f"${env_key} is unavailable; local fallback is enabled")
    else:
        add("provider", "error", f"${env_key} is unavailable in model mode")

    if shutil.which("tmux"):
        add("tmux", "ok", "available")
    else:
        add("tmux", "warning", "not installed; pane ownership recovery is limited")
    if scheduler_is_running(data_root):
        scheduler_info = load_json(scheduler_pid_path(data_root))
        add("scheduler", "ok", f"running as PID {scheduler_info.get('pid')}")
    else:
        add("scheduler", "warning", "not running; the next hook will start it")

    statuses = {item["status"] for item in checks.values()}
    overall = "error" if "error" in statuses else "warning" if "warning" in statuses else "ok"
    return {
        "overall_status": overall,
        "paths": {
            "codex_home": str(codex_root),
            "plugin_data": str(data_root),
            "plugin_root": str(plugin_root),
            "plugin_config": str(plugin_config_path()),
            "app_server_socket": str(socket_path),
        },
        "settings": {
            "language": settings.language,
            "summary_mode": settings.summary_mode,
            "provider": settings.provider,
            "model": settings.model,
            "reasoning_effort": settings.reasoning_effort,
            "summary_interval_seconds": settings.summary_interval_seconds,
            "idle_lease_seconds": settings.idle_lease_seconds,
        },
        "checks": checks,
    }


def doctor_command(args: argparse.Namespace) -> int:
    payload = doctor_payload()
    if args.json:
        print(json.dumps(payload, ensure_ascii=False, indent=2, sort_keys=True))
    else:
        for name, check in payload["checks"].items():
            print(f"{check['status']}\t{name}\t{check['message']}")
        print(f"overall\t{payload['overall_status']}")
    return 1 if payload["overall_status"] == "error" else 0


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description="Manage human-readable Codex thread titles.")
    sub = parser.add_subparsers(dest="command", required=True)
    hook = sub.add_parser("hook")
    hook.add_argument("event", nargs="?", choices=("user-prompt", "stop"), default="")
    hook.set_defaults(func=hook_command)
    worker = sub.add_parser("worker")
    worker.add_argument("job")
    worker.set_defaults(func=worker_command)
    scheduler = sub.add_parser("scheduler")
    scheduler.add_argument("--once", action="store_true")
    scheduler.add_argument("--persistent", action="store_true")
    scheduler.set_defaults(func=scheduler_command)
    refresh = sub.add_parser("refresh")
    refresh.add_argument("selector", nargs="?", default="")
    refresh.set_defaults(func=refresh_command)
    current = sub.add_parser("current")
    current.add_argument("selector", nargs="?", default="")
    current.set_defaults(func=current_command)
    list_parser = sub.add_parser("list")
    list_parser.add_argument("--limit", type=int, default=30)
    list_parser.set_defaults(func=list_command)
    find = sub.add_parser("find")
    find.add_argument("query")
    find.set_defaults(func=find_command)
    resume = sub.add_parser("resume")
    resume.add_argument("query")
    resume.add_argument("--print-only", action="store_true")
    resume.set_defaults(func=resume_command)
    status = sub.add_parser("status")
    status.add_argument("selector", nargs="?", default="")
    status.set_defaults(func=status_command)
    doctor = sub.add_parser("doctor")
    doctor.add_argument("--json", action="store_true")
    doctor.set_defaults(func=doctor_command)
    return parser


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    return int(args.func(args))


if __name__ == "__main__":
    raise SystemExit(main())
