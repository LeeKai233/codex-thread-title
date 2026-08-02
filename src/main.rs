#![allow(clippy::too_many_arguments)]

use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use chrono::{DateTime, FixedOffset};
use regex::Regex;
use reqwest::blocking::Client;
use serde_json::{json, Map, Value};
use sha1::{Digest as Sha1Digest, Sha1};
use sha2::Sha256;
use std::collections::BTreeMap;
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use toml::Value as TomlValue;

#[cfg(unix)]
use std::os::unix::net::UnixStream;

const VERSION: &str = env!("CARGO_PKG_VERSION");
const SUMMARY_MODEL: &str = "gpt-5.6-luna";
const SUMMARY_REASONING: &str = "low";
const SUMMARY_INTERVAL: f64 = 15.0 * 60.0;
const IDLE_LEASE: f64 = 30.0 * 60.0;
const SCHEDULER_POLL: u64 = 30;
const JOB_STALE: f64 = 10.0 * 60.0;
const RETRY_SECONDS: f64 = 30.0;
const RETENTION: f64 = 30.0 * 24.0 * 60.0 * 60.0;
const MAX_TITLE: usize = 24;
const TITLE_HARD_LIMIT: usize = 64;
const MAX_DIALOGUE: usize = 120_000;
const MESSAGE_CLIP: usize = 12_000;
const USER_CLIP: usize = 400;
const ASSISTANT_CLIP: usize = 600;
const RECENT_PAIR_LIMIT: usize = 8;

type Object = Map<String, Value>;

fn now_epoch() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn now_iso() -> String {
    chrono::Utc::now().to_rfc3339()
}

fn parse_epoch(value: Option<&Value>) -> f64 {
    match value {
        Some(Value::Number(number)) => number.as_f64().unwrap_or(0.0),
        Some(Value::String(text)) => {
            if let Ok(number) = text.parse::<f64>() {
                return number;
            }
            DateTime::<FixedOffset>::parse_from_rfc3339(text)
                .map(|date| date.timestamp_millis() as f64 / 1000.0)
                .unwrap_or(0.0)
        }
        _ => 0.0,
    }
}

fn value_string(object: &Object, key: &str) -> String {
    object
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

fn value_bool(object: &Object, key: &str) -> bool {
    object.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn value_i64(object: &Object, key: &str) -> i64 {
    object
        .get(key)
        .and_then(|value| {
            value
                .as_i64()
                .or_else(|| value.as_f64().map(|number| number as i64))
        })
        .unwrap_or(0)
}

fn set_string(object: &mut Object, key: &str, value: impl Into<String>) {
    object.insert(key.to_string(), Value::String(value.into()));
}

fn set_bool(object: &mut Object, key: &str, value: bool) {
    object.insert(key.to_string(), Value::Bool(value));
}

fn set_number(object: &mut Object, key: &str, value: f64) {
    object.insert(key.to_string(), json!(value));
}

fn sha256_hex(input: impl AsRef<[u8]>) -> String {
    let mut digest = Sha256::new();
    digest.update(input);
    digest
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn env_path(name: &str) -> Option<PathBuf> {
    env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn home_dir() -> PathBuf {
    if let Some(value) = env_path("USERPROFILE") {
        if cfg!(windows) {
            return value;
        }
    }
    env_path("HOME").unwrap_or_else(|| PathBuf::from("."))
}

fn codex_home() -> PathBuf {
    env_path("CODEX_HOME").unwrap_or_else(|| home_dir().join(".codex"))
}

fn plugin_data() -> PathBuf {
    if let Some(value) = env_path("PLUGIN_DATA") {
        return value;
    }
    if let Some(value) = env_path("CODEX_THREAD_TITLE_DATA") {
        return value;
    }
    if cfg!(windows) {
        env_path("LOCALAPPDATA")
            .unwrap_or_else(|| home_dir().join("AppData").join("Local"))
            .join("codex-thread-title")
    } else if let Some(value) = env_path("XDG_STATE_HOME") {
        value.join("codex-thread-title")
    } else {
        home_dir()
            .join(".local")
            .join("state")
            .join("codex-thread-title")
    }
}

fn platform_plugin_data() -> PathBuf {
    if cfg!(windows) {
        env_path("LOCALAPPDATA")
            .unwrap_or_else(|| home_dir().join("AppData").join("Local"))
            .join("codex-thread-title")
    } else if let Some(value) = env_path("XDG_STATE_HOME") {
        value.join("codex-thread-title")
    } else {
        home_dir()
            .join(".local")
            .join("state")
            .join("codex-thread-title")
    }
}

/// Return every data root that may belong to this plugin installation.
///
/// Codex injects `PLUGIN_DATA` only into plugin hook processes, while a
/// standalone invocation normally has no such variable. Queries therefore
/// need to inspect the same managed roots as hooks, even when no scheduler has
/// been started in a root yet.
fn data_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let plugin_root = plugin_data();
    let mut add = |root: PathBuf| {
        if !root.as_os_str().is_empty() && !roots.iter().any(|item| item == &root) {
            roots.push(root);
        }
    };
    add(plugin_root);
    add(platform_plugin_data());

    // Plugin hook processes receive a Codex-managed data root whose suffix is
    // derived from the plugin id. Discover matching roots instead of relying
    // on one cache naming convention.
    let codex_plugin_data = codex_home().join("plugins").join("data");
    if let Ok(entries) = fs::read_dir(codex_plugin_data) {
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if path.is_dir() && name.starts_with("codex-thread-title") {
                add(path);
            }
        }
    }
    roots
}

/// Return data roots that may own a persistent scheduler.
fn scheduler_data_roots() -> Vec<PathBuf> {
    data_roots()
        .into_iter()
        .filter(|root| {
            root.join("scheduler.lock.d").exists() || root.join("scheduler.json").exists()
        })
        .collect()
}

fn plugin_config_path() -> PathBuf {
    if let Some(value) = env_path("CODEX_THREAD_TITLE_CONFIG") {
        return value;
    }
    if cfg!(windows) {
        env_path("APPDATA")
            .unwrap_or_else(|| home_dir().join("AppData").join("Roaming"))
            .join("codex-thread-title")
            .join("config.toml")
    } else if let Some(value) = env_path("XDG_CONFIG_HOME") {
        value.join("codex-thread-title").join("config.toml")
    } else {
        home_dir()
            .join(".config")
            .join("codex-thread-title")
            .join("config.toml")
    }
}

fn current_cwd() -> PathBuf {
    env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

fn canonical_or_absolute(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| {
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            current_cwd().join(path)
        }
    })
}

#[derive(Clone, Debug)]
struct Workspace {
    base: PathBuf,
    root: PathBuf,
    key: String,
    cwd: PathBuf,
    runtime: String,
}

impl Workspace {
    fn for_cwd(cwd: impl AsRef<Path>) -> Self {
        let base = plugin_data();
        let cwd = canonical_or_absolute(cwd.as_ref());
        let runtime = env::var("CODEX_THREAD_TITLE_RUNTIME").unwrap_or_default();
        let identity = format!(
            "{}\n{}\n{}",
            cwd.display(),
            canonical_or_absolute(&codex_home()).display(),
            runtime
        );
        let key = sha256_hex(identity)[..24].to_string();
        let root = base.join("workspaces").join(&key);
        let workspace = Self {
            base,
            root,
            key,
            cwd,
            runtime,
        };
        let _ = workspace.migrate_legacy();
        workspace
    }

    fn from_root_key(base: impl AsRef<Path>, key: &str) -> Self {
        let base = base.as_ref().to_path_buf();
        Self {
            base: base.clone(),
            root: base.join("workspaces").join(key),
            key: key.to_string(),
            cwd: current_cwd(),
            runtime: env::var("CODEX_THREAD_TITLE_RUNTIME").unwrap_or_default(),
        }
    }

    fn from_key(key: &str) -> Self {
        Self::from_root_key(plugin_data(), key)
    }

    fn state_dir(&self) -> PathBuf {
        self.root.join("state")
    }

    fn jobs_dir(&self) -> PathBuf {
        self.root.join("jobs")
    }

    fn state_path(&self, session_id: &str) -> PathBuf {
        self.state_dir().join(format!("{session_id}.json"))
    }

    fn index_path(&self) -> PathBuf {
        self.root.join("thread_titles.jsonl")
    }

    fn migrate_legacy(&self) -> io::Result<()> {
        let legacy = self.base.join("thread-title-state");
        if !legacy.is_dir() {
            return Ok(());
        }
        fs::create_dir_all(legacy.join("migrated"))?;
        for entry in fs::read_dir(&legacy)? {
            let entry = match entry {
                Ok(value) => value,
                Err(_) => continue,
            };
            let path = entry.path();
            if path.extension().and_then(|x| x.to_str()) != Some("json") {
                continue;
            }
            let mut state = match load_object(&path) {
                Ok(value) => value,
                Err(_) => continue,
            };
            let state_cwd = value_string(&state, "cwd");
            if state_cwd.is_empty() || canonical_or_absolute(Path::new(&state_cwd)) != self.cwd {
                continue;
            }
            let session_id = value_string(&state, "session_id");
            if session_id.is_empty() {
                continue;
            }
            set_string(&mut state, "workspace_key", &self.key);
            set_string(&mut state, "codex_home", codex_home().display().to_string());
            let target = self.state_path(&session_id);
            if !target.exists() {
                atomic_write(&target, &Value::Object(state))?;
            }
            let _ = fs::rename(
                &path,
                legacy
                    .join("migrated")
                    .join(path.file_name().unwrap_or_default()),
            );
        }
        Ok(())
    }
}

fn load_object(path: &Path) -> io::Result<Object> {
    let text = fs::read_to_string(path)?;
    let value: Value = serde_json::from_str(&text).map_err(io::Error::other)?;
    match value {
        Value::Object(object) => Ok(object),
        _ => Ok(Object::new()),
    }
}

fn set_private_mode(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
}

fn atomic_write(path: &Path, value: &Value) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let pid = std::process::id();
    let temp = path.with_file_name(format!(
        ".{}.{}.tmp",
        path.file_name().unwrap_or_default().to_string_lossy(),
        pid
    ));
    let bytes = serde_json::to_vec_pretty(value).map_err(io::Error::other)?;
    {
        let mut file = File::create(&temp)?;
        file.write_all(&bytes)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
    }
    set_private_mode(&temp);
    atomic_replace(&temp, path)?;
    set_private_mode(path);
    Ok(())
}

fn atomic_replace(temp: &Path, path: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::{
            MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
        };

        let mut source = temp.as_os_str().encode_wide().collect::<Vec<_>>();
        let mut destination = path.as_os_str().encode_wide().collect::<Vec<_>>();
        source.push(0);
        destination.push(0);
        let flags = MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH;
        let result = unsafe { MoveFileExW(source.as_ptr(), destination.as_ptr(), flags) };
        if result == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        fs::rename(temp, path)
    }
}

struct DirectoryLock {
    path: PathBuf,
}

impl Drop for DirectoryLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(self.path.join("owner"));
        let _ = fs::remove_dir(&self.path);
    }
}

fn lock_dir(path: &Path, timeout: Duration) -> io::Result<DirectoryLock> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let started = SystemTime::now();
    loop {
        match fs::create_dir(path) {
            Ok(()) => {
                let owner = path.join("owner");
                let _ = fs::write(&owner, format!("{}\n{}\n", std::process::id(), now_epoch()));
                return Ok(DirectoryLock {
                    path: path.to_path_buf(),
                });
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                let owner_pid = fs::read_to_string(path.join("owner"))
                    .ok()
                    .and_then(|text| text.lines().next()?.parse::<u32>().ok())
                    .unwrap_or(0);
                if owner_pid > 0 && !process_alive(owner_pid) {
                    let _ = fs::remove_dir_all(path);
                    continue;
                }
                if started.elapsed().unwrap_or_default() >= timeout {
                    if let Ok(metadata) = fs::metadata(path) {
                        if let Ok(modified) = metadata.modified() {
                            if modified.elapsed().unwrap_or_default() > Duration::from_secs(3600) {
                                let _ = fs::remove_dir_all(path);
                                continue;
                            }
                        }
                    }
                    return Err(io::Error::new(io::ErrorKind::WouldBlock, "lock timeout"));
                }
                thread::sleep(Duration::from_millis(25));
            }
            Err(error) => return Err(error),
        }
    }
}

fn with_lock<T>(path: &Path, action: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
    let _guard = lock_dir(path, Duration::from_secs(10))?;
    action()
}

fn process_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(unix)]
    {
        let Ok(text) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
            return false;
        };
        let Some((_, fields)) = text.rsplit_once(") ") else {
            return false;
        };
        !matches!(fields.split_whitespace().next(), Some("Z" | "X" | "x"))
    }
    #[cfg(windows)]
    {
        let output = Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH"])
            .output();
        return output
            .ok()
            .map(|value| String::from_utf8_lossy(&value.stdout).contains(&pid.to_string()))
            .unwrap_or(false);
    }
    #[cfg(not(any(unix, windows)))]
    {
        false
    }
}

/// Read the kernel start-time token so a recycled PID cannot keep a turn
/// alive. The token is stable for the lifetime of a Unix process; other
/// platforms fall back to the PID liveness check.
fn process_start_time(pid: u32) -> Option<String> {
    #[cfg(unix)]
    {
        let text = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let (_, fields) = text.rsplit_once(") ")?;
        fields.split_whitespace().nth(19).map(ToOwned::to_owned)
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        None
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PaneCandidate {
    id: String,
    pid: u32,
    start_time: String,
    tty: String,
    cwd: PathBuf,
    title: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ProcessCandidate {
    pid: u32,
    start_time: String,
    tty: String,
    cwd: PathBuf,
    argv: Vec<String>,
    ancestors: Vec<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct OwnerCandidate {
    process: ProcessCandidate,
    pane: Option<PaneCandidate>,
}

const OWNER_IDENTITY_FIELDS: [&str; 5] = [
    "tmux_pane_id",
    "tmux_pane_pid",
    "tmux_pane_pid_start_time",
    "owner_pid",
    "owner_pid_start_time",
];

fn valid_tmux_pane_id(value: &str) -> bool {
    let mut chars = value.chars();
    matches!(chars.next(), Some('%'))
        && chars.next().is_some()
        && chars.all(|character| character.is_ascii_digit())
}

fn command_output_bounded(
    program: &str,
    args: &[&str],
    timeout: Duration,
) -> Option<std::process::Output> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => {
                let output = child.wait_with_output().ok()?;
                return output.status.success().then_some(output);
            }
            Ok(None) if started.elapsed() < timeout => {
                thread::sleep(Duration::from_millis(10));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

fn process_tty(pid: u32) -> String {
    #[cfg(unix)]
    {
        for fd in ["0", "1", "2"] {
            let Ok(value) = fs::read_link(format!("/proc/{pid}/fd/{fd}")) else {
                continue;
            };
            let value = value.to_string_lossy();
            if value.starts_with("/dev/pts/") {
                return value.trim_end_matches(" (deleted)").to_string();
            }
        }
    }
    let _ = pid;
    String::new()
}

fn is_codex_argv(argv: &[String]) -> bool {
    let executable = argv
        .first()
        .map(|value| value.trim_matches(['"', '\'']))
        .and_then(|value| Path::new(value).file_name())
        .map(|value| value.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    matches!(
        executable.as_str(),
        "codex" | "codex.exe" | "codex-linux-sandbox"
    ) && !argv.iter().skip(1).any(|value| {
        Path::new(value)
            .file_name()
            .is_some_and(|name| name.to_string_lossy().eq_ignore_ascii_case("app-server"))
    })
}

fn process_ancestor_ids(pid: u32, limit: usize) -> Vec<u32> {
    let mut ancestors = Vec::new();
    let mut current = pid;
    for _ in 0..limit {
        if current == 0 || ancestors.contains(&current) {
            break;
        }
        ancestors.push(current);
        let Some(parent) = parent_process_id(current) else {
            break;
        };
        current = parent;
    }
    ancestors
}

fn process_candidate(pid: u32) -> Option<ProcessCandidate> {
    let argv = scheduler_command_line(pid);
    if !is_codex_argv(&argv) {
        return None;
    }
    Some(ProcessCandidate {
        pid,
        start_time: process_start_time(pid)?,
        tty: process_tty(pid),
        cwd: process_cwd(pid)?,
        argv,
        ancestors: process_ancestor_ids(pid, 32),
    })
}

fn tmux_pane_identity(pane_id: &str) -> Option<PaneCandidate> {
    if !valid_tmux_pane_id(pane_id) {
        return None;
    }
    let format = "#{pane_id}\t#{pane_pid}\t#{pane_tty}\t#{pane_current_path}\t#{pane_title}";
    let output = command_output_bounded(
        "tmux",
        &["display-message", "-p", "-t", pane_id, format],
        Duration::from_secs(1),
    )?;
    let line = String::from_utf8_lossy(&output.stdout);
    let values = line
        .trim_end_matches(['\r', '\n'])
        .splitn(5, '\t')
        .collect::<Vec<_>>();
    if values.len() != 5 || values[0] != pane_id {
        return None;
    }
    let pid = values[1].parse::<u32>().ok()?;
    let start_time = process_start_time(pid).unwrap_or_default();
    Some(PaneCandidate {
        id: values[0].to_string(),
        pid,
        start_time,
        tty: values[2].to_string(),
        cwd: PathBuf::from(values[3]),
        title: values[4].to_string(),
    })
}

fn tmux_pane_catalog() -> Vec<PaneCandidate> {
    let format = "#{pane_id}\t#{pane_pid}\t#{pane_tty}\t#{pane_current_path}\t#{pane_title}";
    let Some(output) = command_output_bounded(
        "tmux",
        &["list-panes", "-a", "-F", format],
        Duration::from_secs(1),
    ) else {
        return Vec::new();
    };
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| {
            let values = line.splitn(5, '\t').collect::<Vec<_>>();
            if values.len() != 5 || !valid_tmux_pane_id(values[0]) {
                return None;
            }
            let pid = values[1].parse::<u32>().ok()?;
            let start_time = process_start_time(pid).unwrap_or_default();
            Some(PaneCandidate {
                id: values[0].to_string(),
                pid,
                start_time,
                tty: values[2].to_string(),
                cwd: PathBuf::from(values[3]),
                title: values[4].to_string(),
            })
        })
        .collect()
}

fn tmux_pane_for_tty(tty: &str) -> String {
    if tty.is_empty() {
        return String::new();
    }
    let Some(output) = command_output_bounded(
        "tmux",
        &["list-panes", "-a", "-F", "#{pane_id}\t#{pane_tty}"],
        Duration::from_secs(1),
    ) else {
        return String::new();
    };
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .find_map(|line| {
            let (pane_id, pane_tty) = line.split_once('\t')?;
            (pane_tty == tty && valid_tmux_pane_id(pane_id)).then(|| pane_id.to_string())
        })
        .unwrap_or_default()
}

fn runtime_tty() -> String {
    process_ancestor_ids(std::process::id(), 32)
        .into_iter()
        .map(process_tty)
        .find(|tty| !tty.is_empty())
        .unwrap_or_default()
}

fn codex_process_catalog() -> Vec<ProcessCandidate> {
    #[cfg(unix)]
    {
        fs::read_dir("/proc")
            .ok()
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .filter_map(|entry| entry.file_name().to_str()?.parse::<u32>().ok())
            .filter_map(process_candidate)
            .collect()
    }
    #[cfg(not(unix))]
    {
        Vec::new()
    }
}

fn path_matches_cwd(candidate: &Path, cwd: &Path, allow_parent: bool) -> bool {
    let candidate = canonical_or_absolute(candidate);
    let cwd = canonical_or_absolute(cwd);
    candidate == cwd || (allow_parent && candidate.starts_with(&cwd))
}

fn owner_pane_for_process(
    process: &ProcessCandidate,
    panes: &[PaneCandidate],
) -> Option<PaneCandidate> {
    let matches = panes
        .iter()
        .filter(|pane| {
            !process.tty.is_empty()
                && pane.tty == process.tty
                && process.ancestors.contains(&pane.pid)
        })
        .cloned()
        .collect::<Vec<_>>();
    if matches.len() == 1 {
        matches.into_iter().next()
    } else {
        None
    }
}

fn owner_from_process(
    process: ProcessCandidate,
    preferred_pane: Option<PaneCandidate>,
    panes: &[PaneCandidate],
) -> OwnerCandidate {
    OwnerCandidate {
        pane: preferred_pane.or_else(|| owner_pane_for_process(&process, panes)),
        process,
    }
}

fn select_runtime_owner(
    session_id: &str,
    cwd: &Path,
    preferred_pane: Option<PaneCandidate>,
    panes: &[PaneCandidate],
    processes: &[ProcessCandidate],
) -> Option<OwnerCandidate> {
    let processes = processes
        .iter()
        .filter(|process| is_codex_argv(&process.argv))
        .cloned()
        .collect::<Vec<_>>();
    let mut all_panes = panes.to_vec();
    if let Some(pane) = preferred_pane.as_ref() {
        if !all_panes.iter().any(|value| value.id == pane.id) {
            all_panes.push(pane.clone());
        }
    }

    let mut pane_matches = processes
        .iter()
        .filter(|process| {
            preferred_pane.as_ref().is_some_and(|pane| {
                // Pane lineage is stronger than cwd: Codex may change its
                // process cwd after the hook captured the session state.
                process.ancestors.contains(&pane.pid)
            })
        })
        .cloned()
        .collect::<Vec<_>>();
    if pane_matches.len() > 1 && !session_id.is_empty() {
        let hinted = pane_matches
            .iter()
            .filter(|process| process.argv.iter().any(|value| value == session_id))
            .cloned()
            .collect::<Vec<_>>();
        if hinted.len() == 1 {
            pane_matches = hinted;
        }
    }
    if pane_matches.len() == 1 {
        return Some(owner_from_process(
            pane_matches.remove(0),
            preferred_pane,
            &all_panes,
        ));
    }

    let hinted = processes
        .iter()
        .filter(|process| {
            !session_id.is_empty() && process.argv.iter().any(|value| value == session_id)
        })
        .cloned()
        .collect::<Vec<_>>();
    if hinted.len() == 1 {
        return Some(owner_from_process(hinted[0].clone(), None, &all_panes));
    }

    let titled = if !session_id.is_empty() {
        processes
            .iter()
            .filter(|process| {
                path_matches_cwd(&process.cwd, cwd, true)
                    && all_panes.iter().any(|pane| {
                        pane.tty == process.tty
                            && pane
                                .title
                                .to_ascii_lowercase()
                                .contains(&session_id.to_ascii_lowercase())
                    })
            })
            .cloned()
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    if titled.len() == 1 {
        return Some(owner_from_process(titled[0].clone(), None, &all_panes));
    }

    let exact = processes
        .iter()
        .filter(|process| path_matches_cwd(&process.cwd, cwd, false))
        .cloned()
        .collect::<Vec<_>>();
    if exact.len() == 1 {
        return Some(owner_from_process(exact[0].clone(), None, &all_panes));
    }
    if exact.is_empty() {
        let parents = processes
            .iter()
            .filter(|process| path_matches_cwd(&process.cwd, cwd, true))
            .cloned()
            .collect::<Vec<_>>();
        if parents.len() == 1 {
            return Some(owner_from_process(parents[0].clone(), None, &all_panes));
        }
    }
    None
}

fn runtime_ancestor_owner(session_id: &str, cwd: &Path) -> Option<OwnerCandidate> {
    let ids = process_ancestor_ids(std::process::id(), 32);
    let mut cwd_match = None;
    for pid in ids.into_iter().skip(1) {
        let Some(process) = process_candidate(pid) else {
            continue;
        };
        if !session_id.is_empty() && process.argv.iter().any(|value| value == session_id) {
            return Some(owner_from_process(process, None, &tmux_pane_catalog()));
        }
        if cwd_match.is_none() && path_matches_cwd(&process.cwd, cwd, true) {
            cwd_match = Some(owner_from_process(process, None, &tmux_pane_catalog()));
        }
    }
    cwd_match
}

fn discover_runtime_owner(
    session_id: &str,
    cwd: &Path,
    preferred_pane_id: &str,
) -> Option<OwnerCandidate> {
    let preferred_pane = if valid_tmux_pane_id(preferred_pane_id) {
        tmux_pane_identity(preferred_pane_id)
    } else {
        None
    };
    let panes = tmux_pane_catalog();
    let processes = codex_process_catalog();
    select_runtime_owner(session_id, cwd, preferred_pane, &panes, &processes)
}

fn apply_owner_candidate(state: &mut Object, owner: &OwnerCandidate) {
    set_number(state, "owner_pid", owner.process.pid as f64);
    set_string(state, "owner_pid_start_time", &owner.process.start_time);
    if let Some(pane) = &owner.pane {
        set_string(state, "tmux_pane_id", &pane.id);
        set_number(state, "tmux_pane_pid", pane.pid as f64);
        set_string(state, "tmux_pane_pid_start_time", &pane.start_time);
    } else {
        for key in ["tmux_pane_id", "tmux_pane_pid", "tmux_pane_pid_start_time"] {
            state.remove(key);
        }
    }
}

fn pane_candidate_matches_state(pane: &PaneCandidate, state: &Object) -> bool {
    pane.id == value_string(state, "tmux_pane_id")
        && pane.pid as i64 == value_i64(state, "tmux_pane_pid")
        && pane.start_time == value_string(state, "tmux_pane_pid_start_time")
}

fn pane_identity_alive(state: &Object) -> bool {
    let pane_id = value_string(state, "tmux_pane_id");
    if pane_id.is_empty()
        || value_i64(state, "tmux_pane_pid") <= 0
        || value_string(state, "tmux_pane_pid_start_time").is_empty()
    {
        return false;
    }
    tmux_pane_identity(&pane_id).is_some_and(|pane| pane_candidate_matches_state(&pane, state))
}

#[cfg(test)]
fn owner_candidate_matches_state(owner: &OwnerCandidate, state: &Object) -> bool {
    if owner.process.pid as i64 != value_i64(state, "owner_pid")
        || owner.process.start_time != value_string(state, "owner_pid_start_time")
    {
        return false;
    }
    match &owner.pane {
        Some(pane) => pane_candidate_matches_state(pane, state),
        None => value_string(state, "tmux_pane_id").is_empty(),
    }
}

fn process_identity_alive(state: &Object) -> bool {
    let pid = value_i64(state, "owner_pid");
    if pid <= 0 || pid > u32::MAX as i64 {
        return false;
    }
    let pid = pid as u32;
    if !process_alive(pid) {
        return false;
    }
    let argv = scheduler_command_line(pid);
    if !argv.is_empty() && !is_codex_argv(&argv) {
        return false;
    }
    let expected = value_string(state, "owner_pid_start_time");
    if !expected.is_empty() && process_start_time(pid).is_none_or(|actual| actual != expected) {
        return false;
    }
    let pane_id = value_string(state, "tmux_pane_id");
    let pane_bound = if pane_id.is_empty() {
        false
    } else {
        if !pane_identity_alive(state) {
            return false;
        }
        true
    };
    let expected_cwd = value_string(state, "cwd");
    if !pane_bound
        && !expected_cwd.is_empty()
        && process_cwd(pid)
            .is_some_and(|actual| !path_matches_cwd(&actual, Path::new(&expected_cwd), true))
    {
        return false;
    }
    true
}

fn parent_process_id(pid: u32) -> Option<u32> {
    #[cfg(unix)]
    {
        let text = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let (_, fields) = text.rsplit_once(") ")?;
        fields.split_whitespace().nth(1)?.parse().ok()
    }
    #[cfg(windows)]
    {
        let script = format!(
            "(Get-CimInstance Win32_Process -Filter \"ProcessId = {pid}\").ParentProcessId"
        );
        return Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .output()
            .ok()
            .and_then(|output| {
                String::from_utf8_lossy(&output.stdout)
                    .trim()
                    .parse::<u32>()
                    .ok()
            });
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = pid;
        None
    }
}

fn process_cwd(pid: u32) -> Option<PathBuf> {
    #[cfg(unix)]
    {
        fs::read_link(format!("/proc/{pid}/cwd")).ok()
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        None
    }
}

fn find_codex_process(session_id: &str, cwd: &Path) -> Option<u32> {
    discover_runtime_owner(session_id, cwd, "").map(|owner| owner.process.pid)
}

fn runtime_owner_pid(session_id: &str, cwd: &Path) -> u32 {
    if let Some(owner) = runtime_ancestor_owner(session_id, cwd) {
        return owner.process.pid;
    }
    find_codex_process(session_id, cwd).unwrap_or_else(std::process::id)
}

fn clean_text(text: &str, limit: usize) -> String {
    let ccr = Regex::new(r"<<ccr:[^>]+>>").expect("valid regex");
    let whitespace = Regex::new(r"\s+").expect("valid regex");
    let without_ccr = ccr.replace_all(text, "");
    let value = whitespace.replace_all(&without_ccr, " ");
    let value = value.trim();
    value.chars().take(limit).collect()
}

fn normalize_title_text(text: &str) -> String {
    let ccr = Regex::new(r"<<ccr:[^>]+>>").expect("valid regex");
    let whitespace = Regex::new(r"\s+").expect("valid regex");
    let without_ccr = ccr.replace_all(text, "");
    whitespace.replace_all(&without_ccr, " ").trim().to_string()
}

fn is_bootstrap_text(text: &str) -> bool {
    let value = text.trim_start();
    value.starts_with("# AGENTS.md instructions")
        || value.starts_with("<environment_context>")
        || value.starts_with("<turn_aborted>")
}

fn default_title(language: &str) -> String {
    if language.to_ascii_lowercase().starts_with("en") {
        "Codex Session".to_string()
    } else {
        "Codex 会话".to_string()
    }
}

fn sanitize_title(title: &str, fallback: &str, max_length: usize) -> String {
    let uuid =
        Regex::new(r"(?i)[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}").unwrap();
    let prefix = Regex::new(r"^(标题|会话标题|线程标题)\s*[:：-]?\s*").unwrap();
    let mut value = normalize_title_text(title);
    value = value
        .trim_matches(|c: char| " \"'“”‘’。！？!?：:；;，,.-|".contains(c))
        .to_string();
    value = prefix.replace(&value, "").to_string();
    value = uuid.replace_all(&value, "").to_string();
    value = Regex::new(r"\s+")
        .unwrap()
        .replace_all(&value, " ")
        .trim()
        .to_string();
    let hard_limit = max_length.max(TITLE_HARD_LIMIT);
    if value.chars().count() > hard_limit {
        return fallback.to_string();
    }
    if value.is_empty() {
        fallback.to_string()
    } else {
        value
    }
}

fn local_title(prompt: &str, fallback: &str, max_length: usize) -> String {
    let mut value = normalize_title_text(prompt);
    let leading = Regex::new(r"(?i)^(?:(请你|帮我|帮忙|再等等|好的|请|能否|可以|现在|继续|行|Implement the plan\.?)[\s]*)+").unwrap();
    value = leading.replace(&value, "").to_string();
    value = Regex::new(r"^第\s*\d+\s*轮\s*[:：-]?\s*")
        .unwrap()
        .replace(&value, "")
        .to_string();
    value = value
        .split(['？', '?', '。', '！', '!', '\n'])
        .next()
        .unwrap_or("")
        .to_string();
    value = value
        .trim_matches(|c: char| " ，,;；:：".contains(c))
        .to_string();
    let token_re = Regex::new(r"[\p{Han}]+|[A-Za-z][A-Za-z0-9_.+-]*|\d+").unwrap();
    let tokens = token_re
        .find_iter(&value)
        .map(|m| m.as_str())
        .collect::<Vec<_>>();
    sanitize_title(&tokens.join(" "), fallback, max_length)
}

fn parse_settings() -> Settings {
    let config = fs::read_to_string(plugin_config_path()).ok();
    let table = config
        .as_deref()
        .and_then(|text| text.parse::<TomlValue>().ok())
        .and_then(|value| {
            if let Some(nested) = value.get("codex_thread_title") {
                nested.as_table().cloned()
            } else {
                value.as_table().cloned()
            }
        })
        .unwrap_or_default();
    let string = |key: &str, env_name: &str, default: &str| {
        env::var(env_name)
            .ok()
            .or_else(|| {
                table
                    .get(key)
                    .and_then(TomlValue::as_str)
                    .map(ToOwned::to_owned)
            })
            .unwrap_or_else(|| default.to_string())
    };
    let number = |key: &str, env_name: &str, default: f64| {
        env::var(env_name)
            .ok()
            .and_then(|value| value.parse::<f64>().ok())
            .or_else(|| {
                table
                    .get(key)
                    .and_then(TomlValue::as_integer)
                    .map(|v| v as f64)
            })
            .filter(|value| *value > 0.0)
            .unwrap_or(default)
    };
    let mut summary_mode =
        string("summary_mode", "CODEX_THREAD_TITLE_SUMMARY_MODE", "auto").to_ascii_lowercase();
    if !matches!(summary_mode.as_str(), "auto" | "model" | "local") {
        summary_mode = "auto".to_string();
    }
    Settings {
        language: string("language", "CODEX_THREAD_TITLE_LANGUAGE", "zh-CN"),
        summary_mode,
        provider: string("provider", "CODEX_THREAD_TITLE_PROVIDER", ""),
        model: string("model", "CODEX_THREAD_TITLE_MODEL", SUMMARY_MODEL),
        reasoning_effort: string(
            "reasoning_effort",
            "CODEX_THREAD_TITLE_REASONING_EFFORT",
            SUMMARY_REASONING,
        ),
        api_base: string("api_base", "CODEX_THREAD_TITLE_API_BASE", ""),
        api_key_env: string("api_key_env", "CODEX_THREAD_TITLE_API_KEY_ENV", ""),
        summary_interval: number(
            "summary_interval_seconds",
            "CODEX_THREAD_TITLE_SUMMARY_INTERVAL_SECONDS",
            SUMMARY_INTERVAL,
        ),
        idle_lease: number(
            "idle_lease_seconds",
            "CODEX_THREAD_TITLE_IDLE_LEASE_SECONDS",
            IDLE_LEASE,
        ),
        scheduler_poll: number(
            "scheduler_poll_seconds",
            "CODEX_THREAD_TITLE_SCHEDULER_POLL_SECONDS",
            SCHEDULER_POLL as f64,
        ) as u64,
        request_timeout: number(
            "request_timeout_seconds",
            "CODEX_THREAD_TITLE_REQUEST_TIMEOUT_SECONDS",
            60.0,
        ) as u64,
        max_title_length: number(
            "max_title_length",
            "CODEX_THREAD_TITLE_MAX_TITLE_LENGTH",
            MAX_TITLE as f64,
        )
        .max(8.0) as usize,
        retention: number(
            "state_retention_seconds",
            "CODEX_THREAD_TITLE_STATE_RETENTION_SECONDS",
            RETENTION,
        ),
    }
}

#[derive(Clone, Debug)]
struct Settings {
    language: String,
    summary_mode: String,
    provider: String,
    model: String,
    reasoning_effort: String,
    api_base: String,
    api_key_env: String,
    summary_interval: f64,
    idle_lease: f64,
    scheduler_poll: u64,
    request_timeout: u64,
    max_title_length: usize,
    retention: f64,
}

fn default_socket() -> String {
    if let Ok(value) = env::var("CODEX_THREAD_TITLE_SOCKET") {
        if !value.is_empty() {
            return value;
        }
    }
    if cfg!(windows) {
        "".to_string()
    } else {
        codex_home()
            .join("app-server-control")
            .join("app-server-control.sock")
            .display()
            .to_string()
    }
}

fn session_id_valid(value: &str) -> bool {
    Regex::new(r"(?i)^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$")
        .unwrap()
        .is_match(value)
}

fn load_state(ws: &Workspace, session_id: &str) -> Object {
    load_object(&ws.state_path(session_id)).unwrap_or_default()
}

fn ensure_state_fields(state: &mut Object) {
    let defaults: [(&str, Value); 20] = [
        ("completed_turns", json!(0)),
        ("last_title_turn", json!(0)),
        ("recent_pairs", json!([])),
        ("active_turn", json!(false)),
        ("active_turn_id", json!("")),
        ("last_stop_turn_id", json!("")),
        ("content_generation", json!(0)),
        ("first_summary_at", json!(0.0)),
        ("first_summary_queued_at", json!(0.0)),
        ("first_summary_retry_after", json!(0.0)),
        ("last_summary_at", json!(0.0)),
        ("last_summary_fingerprint", json!("")),
        ("summary_queued_at", json!(0.0)),
        ("summary_retry_after", json!(0.0)),
        ("summary_failure_count", json!(0)),
        ("summary_blocked_generation", json!(0)),
        ("summary_blocked_reason", json!("")),
        ("title_updates_disabled_reason", json!("")),
        ("last_activity_at", json!(0.0)),
        ("inactive_reason", json!("")),
    ];
    for (key, value) in defaults {
        state.entry(key.to_string()).or_insert(value);
    }
}

fn update_state(
    ws: &Workspace,
    session_id: &str,
    mutate: impl FnOnce(&mut Object) -> Option<Object>,
) -> io::Result<(Object, Option<Object>)> {
    let path = ws.state_path(session_id);
    with_lock(&path.with_extension("lock.d"), || {
        let mut state = load_state(ws, session_id);
        let before = serde_json::to_string(&state).unwrap_or_default();
        let job = mutate(&mut state);
        if before != serde_json::to_string(&state).unwrap_or_default() {
            atomic_write(&path, &Value::Object(state.clone()))?;
        }
        Ok((state, job))
    })
}

fn owner_snapshot(state: &Object) -> Object {
    let mut owner = Object::new();
    for key in [
        "runtime",
        "tmux_pane_id",
        "tmux_pane_pid",
        "tmux_pane_pid_start_time",
        "owner_pid",
        "owner_pid_start_time",
        "cwd",
        "workspace_key",
    ] {
        if let Some(value) = state.get(key) {
            owner.insert(key.to_string(), value.clone());
        }
    }
    owner
}

fn event_cwd(payload: &Object) -> PathBuf {
    let value = value_string(payload, "cwd");
    if value.is_empty() {
        current_cwd()
    } else {
        PathBuf::from(value)
    }
}

fn event_workspace(payload: &Object) -> Workspace {
    Workspace::for_cwd(event_cwd(payload))
}

fn recover_owner_with_resolver(
    state: &mut Object,
    resolver: &dyn Fn(&Object) -> Option<OwnerCandidate>,
) -> bool {
    let Some(owner) = resolver(state) else {
        return false;
    };
    apply_owner_candidate(state, &owner);
    true
}

fn capture_owner(state: &mut Object) {
    set_string(
        state,
        "runtime",
        env::var("CODEX_THREAD_TITLE_RUNTIME").unwrap_or_default(),
    );
    let session_id = value_string(state, "session_id");
    let cwd = PathBuf::from(value_string(state, "cwd"));
    let pane_id = env::var("TMUX_PANE")
        .ok()
        .filter(|value| valid_tmux_pane_id(value))
        .or_else(|| {
            let tty = runtime_tty();
            let pane = tmux_pane_for_tty(&tty);
            (!pane.is_empty()).then_some(pane)
        })
        .unwrap_or_default();
    let resolver = |_: &Object| discover_runtime_owner(&session_id, &cwd, &pane_id);
    if let Some(owner) = runtime_ancestor_owner(&session_id, &cwd).or_else(|| resolver(state)) {
        apply_owner_candidate(state, &owner);
        return;
    }

    // Keep the historical PID fallback for environments where process
    // inspection is unavailable. A later scheduler scan can recover from a
    // pane identity if one was captured above.
    let owner_pid = runtime_owner_pid(&session_id, &cwd);
    set_number(state, "owner_pid", owner_pid as f64);
    if let Some(start_time) = process_start_time(owner_pid) {
        set_string(state, "owner_pid_start_time", start_time);
    } else {
        state.remove("owner_pid_start_time");
    }
    if let Some(pane) = tmux_pane_identity(&pane_id) {
        set_string(state, "tmux_pane_id", pane.id);
        set_number(state, "tmux_pane_pid", pane.pid as f64);
        set_string(state, "tmux_pane_pid_start_time", pane.start_time);
    }
}

fn recover_runtime_owner(state: &mut Object) -> bool {
    let session_id = value_string(state, "session_id");
    let cwd = PathBuf::from(value_string(state, "cwd"));
    let pane_id = value_string(state, "tmux_pane_id");
    let resolver = |_: &Object| discover_runtime_owner(&session_id, &cwd, &pane_id);
    recover_owner_with_resolver(state, &resolver)
}

fn activity_epoch(state: &Object) -> f64 {
    parse_epoch(state.get("last_activity_at")).max(parse_epoch(state.get("updated_at")))
}

fn expire_abandoned_turn_with_hooks(
    ws: &Workspace,
    session: &str,
    now: f64,
    settings: &Settings,
    owner_alive: &dyn Fn(&Object) -> bool,
    pane_alive: &dyn Fn(&Object) -> bool,
    recover_owner: &dyn Fn(&mut Object) -> bool,
) -> io::Result<bool> {
    if !session_id_valid(session) {
        return Ok(false);
    }
    let (state, marker) = update_state(ws, session, |state| {
        ensure_state_fields(state);
        if !value_bool(state, "active_turn") {
            return None;
        }
        let activity = activity_epoch(state);
        if activity <= 0.0 || now - activity < settings.idle_lease {
            return None;
        }
        if !owner_alive(state) {
            // A live pane is still a valid session anchor even when the
            // short-lived hook PID cannot yet be resolved to Codex.
            if pane_alive(state) {
                return None;
            }
            // A hook can record its own short-lived PID while the Codex
            // process and pane remain alive. Recover those identities before
            // treating the turn as abandoned.
            if recover_owner(state) && owner_alive(state) {
                return None;
            }
        }
        set_bool(state, "active_turn", false);
        set_string(state, "active_turn_id", "");
        set_string(state, "pending_user", "");
        set_number(state, "first_summary_queued_at", 0.0);
        set_number(state, "summary_queued_at", 0.0);
        set_number(state, "first_summary_retry_after", 0.0);
        set_number(state, "summary_retry_after", 0.0);
        set_string(
            state,
            "inactive_reason",
            if value_i64(state, "owner_pid") > 0 {
                "owner-unavailable"
            } else {
                "idle-lease-expired"
            },
        );
        set_string(state, "updated_at", now_iso());
        let mut marker = Object::new();
        set_bool(&mut marker, "abandoned", true);
        Some(marker)
    })?;
    if marker.is_some() {
        if let Ok(entries) = fs::read_dir(ws.jobs_dir()) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with(session))
                {
                    let _ = fs::remove_file(path);
                }
            }
        }
        rebuild_index(ws, &state)?;
        return Ok(true);
    }
    Ok(false)
}

fn expire_abandoned_turn(
    ws: &Workspace,
    session: &str,
    now: f64,
    settings: &Settings,
) -> io::Result<bool> {
    let owner_alive = |state: &Object| process_identity_alive(state);
    let pane_alive = |state: &Object| pane_identity_alive(state);
    let recover_owner = |state: &mut Object| recover_runtime_owner(state);
    expire_abandoned_turn_with_hooks(
        ws,
        session,
        now,
        settings,
        &owner_alive,
        &pane_alive,
        &recover_owner,
    )
}

fn handle_user_prompt(ws: &Workspace, payload: &Object) -> io::Result<Option<Object>> {
    let session_id = value_string(payload, "session_id");
    let raw_prompt = value_string(payload, "prompt");
    if !session_id_valid(&session_id) || raw_prompt.is_empty() || is_bootstrap_text(&raw_prompt) {
        return Ok(None);
    }
    let prompt = clean_text(&raw_prompt, MESSAGE_CLIP);
    let settings = parse_settings();
    let event_time = now_epoch();
    let (state, job) = update_state(ws, &session_id, |state| {
        ensure_state_fields(state);
        let first_prompt = {
            let existing = value_string(state, "first_user_prompt");
            if existing.is_empty() {
                prompt.clone()
            } else {
                existing
            }
        };
        set_string(state, "session_id", &session_id);
        set_string(state, "workspace_key", &ws.key);
        set_string(state, "cwd", ws.cwd.display().to_string());
        set_string(state, "codex_home", codex_home().display().to_string());
        set_string(
            state,
            "transcript_path",
            value_string(payload, "transcript_path"),
        );
        set_string(state, "model", value_string(payload, "model"));
        let socket = env::var("CODEX_THREAD_TITLE_SOCKET").unwrap_or_else(|_| default_socket());
        set_string(state, "remote_socket", socket);
        set_string(state, "first_user_prompt", &first_prompt);
        set_string(state, "pending_user", clean_text(&prompt, USER_CLIP));
        set_bool(state, "root_initialized", true);
        set_bool(state, "active_turn", true);
        set_string(state, "active_turn_id", value_string(payload, "turn_id"));
        set_string(state, "last_stop_turn_id", "");
        set_string(state, "last_error", "");
        set_string(state, "inactive_reason", "");
        set_string(state, "summary_blocked_reason", "");
        set_string(state, "title_updates_disabled_reason", "");
        set_number(state, "summary_blocked_generation", 0.0);
        set_number(state, "summary_failure_count", 0.0);
        set_number(state, "last_activity_at", event_time);
        set_string(state, "updated_at", now_iso());
        let generation = value_i64(state, "content_generation") + 1;
        state.insert("content_generation".to_string(), json!(generation));
        state.insert("summary_queued_at".to_string(), json!(0.0));
        state.insert("summary_retry_after".to_string(), json!(0.0));
        capture_owner(state);

        if value_string(state, "first_summary_at").is_empty()
            && parse_epoch(state.get("first_summary_at")) <= 0.0
            && parse_epoch(state.get("first_summary_queued_at")) <= 0.0
            && parse_epoch(state.get("first_summary_retry_after")) <= event_time
        {
            let title = local_title(
                &first_prompt,
                &default_title(&settings.language),
                settings.max_title_length,
            );
            set_string(state, "title", &title);
            set_string(state, "title_source", "local-first-pending");
            set_number(state, "first_summary_queued_at", event_time);
            let mut job = Object::new();
            set_string(&mut job, "kind", "first-summary");
            set_string(&mut job, "session_id", &session_id);
            set_string(&mut job, "workspace_key", &ws.key);
            set_string(&mut job, "prompt", &first_prompt);
            job.insert("content_generation".to_string(), json!(generation));
            set_number(&mut job, "claimed_at", event_time);
            job.insert("owner".to_string(), Value::Object(owner_snapshot(state)));
            Some(job)
        } else {
            None
        }
    })?;
    rebuild_index(ws, &state)?;
    if let Some(job) = job.clone() {
        enqueue_job(ws, &job)?;
    }
    Ok(job)
}

fn handle_stop(ws: &Workspace, payload: &Object) -> io::Result<Option<Object>> {
    let session_id = value_string(payload, "session_id");
    let turn_id = value_string(payload, "turn_id");
    let assistant = clean_text(
        &value_string(payload, "last_assistant_message"),
        ASSISTANT_CLIP,
    );
    if !session_id_valid(&session_id) || turn_id.is_empty() || !ws.state_path(&session_id).exists()
    {
        return Ok(None);
    }
    let (state, job) = update_state(ws, &session_id, |state| {
        ensure_state_fields(state);
        if !value_bool(state, "root_initialized") {
            return None;
        }
        let active_turn_id = value_string(state, "active_turn_id");
        if !active_turn_id.is_empty() && active_turn_id != turn_id {
            return None;
        }
        if active_turn_id.is_empty() && !value_bool(state, "active_turn") {
            return None;
        }
        if value_string(state, "last_stop_turn_id") == turn_id {
            return None;
        }
        let pending_user = clean_text(&value_string(state, "pending_user"), USER_CLIP);
        set_bool(state, "active_turn", false);
        set_string(state, "active_turn_id", "");
        set_string(state, "last_stop_turn_id", &turn_id);
        set_string(state, "pending_user", "");
        set_number(state, "first_summary_queued_at", 0.0);
        set_number(state, "first_summary_retry_after", 0.0);
        set_number(state, "summary_queued_at", 0.0);
        set_number(state, "summary_retry_after", 0.0);
        set_number(state, "last_activity_at", now_epoch());
        set_string(state, "updated_at", now_iso());
        capture_owner(state);
        if assistant.is_empty() {
            return None;
        }
        let mut pairs = state
            .get("recent_pairs")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        pairs.push(json!({"user": pending_user, "assistant": assistant}));
        if pairs.len() > RECENT_PAIR_LIMIT {
            pairs.drain(0..pairs.len() - RECENT_PAIR_LIMIT);
        }
        state.insert("recent_pairs".to_string(), Value::Array(pairs));
        let completed = value_i64(state, "completed_turns") + 1;
        state.insert("completed_turns".to_string(), json!(completed));
        set_string(state, "last_turn_id", &turn_id);
        state.insert(
            "content_generation".to_string(),
            json!(value_i64(state, "content_generation") + 1),
        );
        None
    })?;
    rebuild_index(ws, &state)?;
    Ok(job)
}

fn enqueue_job(ws: &Workspace, job: &Object) -> io::Result<PathBuf> {
    fs::create_dir_all(ws.jobs_dir())?;
    let session = value_string(job, "session_id");
    let kind = value_string(job, "kind");
    let path = ws.jobs_dir().join(format!(
        "{session}-{kind}-{}.json",
        (now_epoch() * 1_000_000_000.0) as u128
    ));
    atomic_write(&path, &Value::Object(job.clone()))?;
    let executable = env::current_exe().unwrap_or_else(|_| PathBuf::from("codex-thread-title"));
    let _ = Command::new(executable)
        .arg("worker")
        .arg(&path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    Ok(path)
}

fn append_log(ws: &Workspace, message: &str) {
    let path = ws.root.join("log").join("thread-title-worker.log");
    let _ = fs::create_dir_all(path.parent().unwrap_or(&ws.root));
    let lock_path = path.with_extension("lock.d");
    let line = format!("{} {}\n", now_iso(), message);
    let _ = with_lock(&lock_path, || {
        if let Ok(metadata) = fs::metadata(&path) {
            if metadata.len() + line.len() as u64 > 1_048_576 {
                let backup = path.with_extension("log.1");
                let _ = fs::rename(&path, backup);
            }
        }
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)?
            .write_all(line.as_bytes())
    });
}

fn read_jsonl(path: &Path) -> Vec<Object> {
    let Ok(file) = File::open(path) else {
        return Vec::new();
    };
    io::BufReader::new(file)
        .lines()
        .map_while(Result::ok)
        .filter_map(|line| serde_json::from_str::<Value>(&line).ok())
        .filter_map(|value| value.as_object().cloned())
        .collect()
}

fn content_text(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|item| match item {
                Value::String(text) => Some(text.clone()),
                Value::Object(object) => object
                    .get("text")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn thread_messages(thread: &Object) -> Vec<(String, String)> {
    let mut messages = Vec::new();
    let Some(turns) = thread.get("turns").and_then(Value::as_array) else {
        return messages;
    };
    for turn in turns {
        let Some(items) = turn.get("items").and_then(Value::as_array) else {
            continue;
        };
        for item in items {
            let Some(object) = item.as_object() else {
                continue;
            };
            let kind = object.get("type").and_then(Value::as_str).unwrap_or("");
            let (role, text) = match kind {
                "userMessage" => ("用户", content_text(object.get("content"))),
                "agentMessage" => ("助手", value_string(object, "text")),
                _ => continue,
            };
            let text = clean_text(&text, MESSAGE_CLIP);
            if !text.is_empty() && !is_bootstrap_text(&text) {
                messages.push((role.to_string(), text));
            }
        }
    }
    messages
}

fn transcript_messages(path: &Path) -> Vec<(String, String)> {
    let mut messages = Vec::new();
    for item in read_jsonl(path) {
        if value_string(&item, "type") != "response_item" {
            continue;
        }
        let Some(payload) = item.get("payload").and_then(Value::as_object) else {
            continue;
        };
        let role = value_string(payload, "role");
        if role != "user" && role != "assistant" {
            continue;
        }
        let mut text = content_text(payload.get("content"));
        if text.is_empty() {
            text = value_string(payload, "text");
        }
        let text = clean_text(&text, MESSAGE_CLIP);
        if !text.is_empty() && !is_bootstrap_text(&text) {
            messages.push((
                if role == "user" { "用户" } else { "助手" }.to_string(),
                text,
            ));
        }
    }
    messages
}

fn format_dialogue(messages: &[(String, String)]) -> String {
    let blocks: Vec<String> = messages
        .iter()
        .filter(|(_, text)| !text.is_empty())
        .map(|(role, text)| format!("{role}：{text}"))
        .collect();
    let dialogue = blocks.join("\n\n");
    if dialogue.chars().count() <= MAX_DIALOGUE {
        return dialogue;
    }
    let first = blocks.first().cloned().unwrap_or_default();
    let tail_limit = MAX_DIALOGUE.saturating_sub(first.chars().count() + 40);
    let tail: String = dialogue
        .chars()
        .rev()
        .take(tail_limit)
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    format!("{first}\n\n……（省略较早内容）……\n\n{tail}")
}

fn dialogue_fingerprint(dialogue: &str) -> String {
    sha256_hex(dialogue.as_bytes())
}

fn fallback_title(dialogue: &str, settings: &Settings) -> String {
    let user = dialogue
        .lines()
        .filter_map(|line| line.strip_prefix("用户："))
        .next_back()
        .unwrap_or("");
    local_title(
        user,
        &default_title(&settings.language),
        settings.max_title_length,
    )
}

enum SocketStream {
    Tcp(TcpStream),
    #[cfg(unix)]
    Unix(UnixStream),
}

impl Read for SocketStream {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Tcp(stream) => stream.read(buffer),
            #[cfg(unix)]
            Self::Unix(stream) => stream.read(buffer),
        }
    }
}

impl Write for SocketStream {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        match self {
            Self::Tcp(stream) => stream.write(buffer),
            #[cfg(unix)]
            Self::Unix(stream) => stream.write(buffer),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Tcp(stream) => stream.flush(),
            #[cfg(unix)]
            Self::Unix(stream) => stream.flush(),
        }
    }
}

fn parse_ws_host(url: &str) -> io::Result<(String, u16)> {
    let value = url.strip_prefix("ws://").unwrap_or(url);
    let authority = value.split('/').next().unwrap_or(value);
    let (host, port) = authority.rsplit_once(':').ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "WebSocket URL must include a port",
        )
    })?;
    let port = port.parse::<u16>().map_err(io::Error::other)?;
    Ok((host.trim_matches(['[', ']']).to_string(), port))
}

fn connect_stream(address: &str, timeout: Duration) -> io::Result<SocketStream> {
    let value = address.strip_prefix("unix://").unwrap_or(address);
    if address.starts_with("ws://") {
        let (host, port) = parse_ws_host(address)?;
        let stream = TcpStream::connect((host.as_str(), port))?;
        stream.set_read_timeout(Some(timeout))?;
        stream.set_write_timeout(Some(timeout))?;
        return Ok(SocketStream::Tcp(stream));
    }
    #[cfg(unix)]
    {
        let stream = UnixStream::connect(value)?;
        stream.set_read_timeout(Some(timeout))?;
        stream.set_write_timeout(Some(timeout))?;
        Ok(SocketStream::Unix(stream))
    }
    #[cfg(not(unix))]
    {
        let _ = value;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Unix app-server socket is unavailable on Windows; use ws://",
        ))
    }
}

struct WebSocketClient {
    stream: SocketStream,
    mask_counter: u64,
}

impl WebSocketClient {
    fn connect(address: &str) -> io::Result<Self> {
        let mut stream = connect_stream(address, Duration::from_secs(8))?;
        let seed = format!("{}:{}:{}", std::process::id(), now_epoch(), address);
        let key = B64.encode(&Sha256::digest(seed.as_bytes())[..16]);
        let request = format!(
            "GET / HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n"
        );
        stream.write_all(request.as_bytes())?;
        let headers = read_headers(&mut stream)?;
        if !headers.starts_with(b"HTTP/1.1 101") {
            return Err(io::Error::other(format!(
                "WebSocket upgrade failed: {:?}",
                &headers[..headers.len().min(160)]
            )));
        }
        let mut accept_hash = Sha1::new();
        accept_hash.update(format!("{key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11").as_bytes());
        let expected = B64.encode(accept_hash.finalize());
        let headers_lower = String::from_utf8_lossy(&headers).to_ascii_lowercase();
        if !headers_lower.contains(&format!(
            "sec-websocket-accept: {}",
            expected.to_ascii_lowercase()
        )) {
            return Err(io::Error::other("WebSocket accept key mismatch"));
        }
        Ok(Self {
            stream,
            mask_counter: 0,
        })
    }

    fn send_json(&mut self, value: &Object) -> io::Result<()> {
        let payload = serde_json::to_vec(value).map_err(io::Error::other)?;
        self.send_frame(0x1, &payload)
    }

    fn send_frame(&mut self, opcode: u8, payload: &[u8]) -> io::Result<()> {
        let mut frame = vec![0x80 | (opcode & 0x0f)];
        let length = payload.len();
        if length < 126 {
            frame.push(0x80 | length as u8);
        } else if length < 65_536 {
            frame.push(0x80 | 126);
            frame.extend_from_slice(&(length as u16).to_be_bytes());
        } else {
            frame.push(0x80 | 127);
            frame.extend_from_slice(&(length as u64).to_be_bytes());
        }
        let seed = format!(
            "{}:{}:{}",
            std::process::id(),
            self.mask_counter,
            now_epoch()
        );
        self.mask_counter = self.mask_counter.wrapping_add(1);
        let mask_bytes = Sha256::digest(seed.as_bytes());
        frame.extend_from_slice(&mask_bytes[..4]);
        frame.extend(
            payload
                .iter()
                .enumerate()
                .map(|(index, byte)| byte ^ mask_bytes[index % 4]),
        );
        self.stream.write_all(&frame)
    }

    fn recv_exact(&mut self, size: usize) -> io::Result<Vec<u8>> {
        let mut value = vec![0; size];
        self.stream.read_exact(&mut value)?;
        Ok(value)
    }

    fn receive_json(&mut self) -> io::Result<Object> {
        let mut fragments = Vec::new();
        loop {
            let header = self.recv_exact(2)?;
            let first = header[0];
            let second = header[1];
            let final_frame = first & 0x80 != 0;
            let opcode = first & 0x0f;
            let mut length = (second & 0x7f) as usize;
            if length == 126 {
                length = u16::from_be_bytes(self.recv_exact(2)?.try_into().unwrap()) as usize;
            }
            if length == 127 {
                length = u64::from_be_bytes(self.recv_exact(8)?.try_into().unwrap()) as usize;
            }
            let masked = second & 0x80 != 0;
            let mask = if masked {
                self.recv_exact(4)?
            } else {
                Vec::new()
            };
            let mut payload = self.recv_exact(length)?;
            if masked {
                for (index, byte) in payload.iter_mut().enumerate() {
                    *byte ^= mask[index % 4];
                }
            }
            match opcode {
                0x8 => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "WebSocket peer closed",
                    ))
                }
                0x9 => {
                    self.send_frame(0xA, &payload)?;
                }
                0x0 | 0x1 => {
                    fragments.extend_from_slice(&payload);
                    if final_frame {
                        let value: Value =
                            serde_json::from_slice(&fragments).map_err(io::Error::other)?;
                        return value.as_object().cloned().ok_or_else(|| {
                            io::Error::other("app-server response is not an object")
                        });
                    }
                }
                _ => {}
            }
        }
    }
}

fn read_headers(stream: &mut SocketStream) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    let mut buffer = [0_u8; 4096];
    while !bytes.windows(4).any(|window| window == b"\r\n\r\n") {
        let read = stream.read(&mut buffer)?;
        if read == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "WebSocket peer closed during upgrade",
            ));
        }
        bytes.extend_from_slice(&buffer[..read]);
        if bytes.len() > 65_536 {
            return Err(io::Error::other("WebSocket response headers are too large"));
        }
    }
    Ok(bytes)
}

fn receive_response(client: &mut WebSocketClient, request_id: i64) -> io::Result<Object> {
    loop {
        let value = client.receive_json()?;
        if value.get("id").and_then(Value::as_i64) == Some(request_id) {
            return Ok(value);
        }
    }
}

fn initialize_app_server(client: &mut WebSocketClient) -> io::Result<()> {
    let request = json!({
        "id": 1,
        "method": "initialize",
        "params": {
            "clientInfo": {"name": "codex-thread-title", "title": "Codex Thread Title", "version": VERSION},
            "capabilities": {"experimentalApi": true}
        }
    });
    client.send_json(request.as_object().unwrap())?;
    let response = receive_response(client, 1)?;
    if response.get("error").is_some() {
        return Err(io::Error::other(response.get("error").unwrap().to_string()));
    }
    client.send_json(json!({"method": "initialized"}).as_object().unwrap())
}

fn set_thread_name(address: &str, session_id: &str, title: &str) -> io::Result<()> {
    if address.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::NotConnected,
            "app-server address is empty",
        ));
    }
    let mut client = WebSocketClient::connect(address)?;
    initialize_app_server(&mut client)?;
    client.send_json(json!({"id": 2, "method": "thread/name/set", "params": {"threadId": session_id, "name": title}}).as_object().unwrap())?;
    let response = receive_response(&mut client, 2)?;
    if let Some(error) = response.get("error") {
        return Err(io::Error::other(error.to_string()));
    }
    Ok(())
}

fn read_thread_dialogue(address: &str, session_id: &str) -> io::Result<String> {
    if address.is_empty() {
        return Ok(String::new());
    }
    let mut client = WebSocketClient::connect(address)?;
    initialize_app_server(&mut client)?;
    client.send_json(json!({"id": 2, "method": "thread/read", "params": {"threadId": session_id, "includeTurns": true}}).as_object().unwrap())?;
    let response = receive_response(&mut client, 2)?;
    if let Some(error) = response.get("error") {
        return Err(io::Error::other(error.to_string()));
    }
    let thread = response
        .get("result")
        .and_then(|result| result.get("thread"))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    Ok(format_dialogue(&thread_messages(&thread)))
}

fn provider_candidates(settings: &Settings, api_base: &str) -> Vec<(String, String)> {
    let mut candidates = Vec::new();
    let codex_config = fs::read_to_string(codex_home().join("config.toml"))
        .ok()
        .and_then(|text| text.parse::<TomlValue>().ok())
        .unwrap_or(TomlValue::Table(Default::default()));
    let providers = codex_config
        .get("model_providers")
        .and_then(TomlValue::as_table);
    let configured_name = if !settings.provider.is_empty() {
        settings.provider.clone()
    } else {
        codex_config
            .get("model_provider")
            .and_then(TomlValue::as_str)
            .unwrap_or("")
            .to_string()
    };
    if !api_base.is_empty() || !settings.api_base.is_empty() {
        let key = providers
            .and_then(|table| table.get(&configured_name))
            .and_then(TomlValue::as_table)
            .and_then(|table| table.get("env_key"))
            .and_then(TomlValue::as_str)
            .or_else(|| (!settings.api_key_env.is_empty()).then_some(settings.api_key_env.as_str()))
            .unwrap_or("OPENAI_API_KEY");
        candidates.push((
            api_base
                .to_string()
                .if_empty_then(|| settings.api_base.clone()),
            key.to_string(),
        ));
    }
    if let Some(table) = providers {
        let mut names = table.keys().cloned().collect::<Vec<_>>();
        names.sort();
        if !configured_name.is_empty() {
            names.sort_by_key(|name| if name == &configured_name { 0 } else { 1 });
        }
        for name in names {
            let Some(provider) = table.get(&name).and_then(TomlValue::as_table) else {
                continue;
            };
            let Some(base) = provider.get("base_url").and_then(TomlValue::as_str) else {
                continue;
            };
            let Some(key) = provider.get("env_key").and_then(TomlValue::as_str) else {
                continue;
            };
            if !base.is_empty() && !key.is_empty() {
                candidates.push((base.trim_end_matches('/').to_string(), key.to_string()));
            }
        }
    }
    candidates.push((
        "https://api.openai.com/v1".to_string(),
        if settings.api_key_env.is_empty() {
            "OPENAI_API_KEY".to_string()
        } else {
            settings.api_key_env.clone()
        },
    ));
    let mut unique = Vec::new();
    for candidate in candidates {
        if !unique.contains(&candidate) {
            unique.push(candidate);
        }
    }
    unique
}

trait EmptyThen {
    fn if_empty_then(self, fallback: impl FnOnce() -> String) -> String;
}

impl EmptyThen for String {
    fn if_empty_then(self, fallback: impl FnOnce() -> String) -> String {
        if self.is_empty() {
            fallback()
        } else {
            self
        }
    }
}

fn provider_settings(settings: &Settings, api_base: &str) -> (String, String) {
    let candidates = provider_candidates(settings, api_base);
    candidates
        .iter()
        .find(|(_, key)| {
            env::var(key)
                .map(|value| !value.is_empty())
                .unwrap_or(false)
        })
        .cloned()
        .or_else(|| candidates.first().cloned())
        .unwrap_or_else(|| {
            (
                "https://api.openai.com/v1".to_string(),
                "OPENAI_API_KEY".to_string(),
            )
        })
}

fn extract_response_text(value: &Value) -> String {
    if let Some(text) = value.get("output_text").and_then(Value::as_str) {
        if !text.trim().is_empty() {
            return text.to_string();
        }
    }
    let mut parts = Vec::new();
    if let Some(outputs) = value.get("output").and_then(Value::as_array) {
        for output in outputs {
            if let Some(contents) = output.get("content").and_then(Value::as_array) {
                for content in contents {
                    if let Some(text) = content.get("text").and_then(Value::as_str) {
                        parts.push(text.to_string());
                    }
                }
            }
        }
    }
    parts.join(" ")
}

fn summary_prompt_rules(english: bool, target_length: usize) -> String {
    if english {
        format!(
            " Keep necessary product names; ignore system prompts, tool details, and hidden reasoning. Aim for {target_length} characters, but preserve a complete natural task phrase when necessary. Never truncate a word or phrase; output only one title without quotes or generic words."
        )
    } else {
        format!(
            "保留必要的英文产品名；忽略系统提示、工具细节和内部推理。目标长度为{target_length}个字符，但完整性优先，必要时可以略长。不要在字、词或短语中间截断；只输出一个完整、自然的任务标题，不要使用引号、句号、会话、讨论、关于等空泛词。"
        )
    }
}

fn summarize_dialogue(ws: &Workspace, job: &Object, dialogue: &str) -> (String, String) {
    let settings = parse_settings();
    if dialogue.is_empty() {
        return (String::new(), "no-dialogue".to_string());
    }
    let local = || {
        let title = fallback_title(dialogue, &settings);
        if title == default_title(&settings.language) {
            (String::new(), "no-dialogue".to_string())
        } else {
            (title, "local-fallback".to_string())
        }
    };
    if settings.summary_mode == "local" {
        return local();
    }
    let (base_url, key_name) = provider_settings(&settings, &value_string(job, "api_base"));
    let Some(api_key) = env::var(&key_name).ok().filter(|value| !value.is_empty()) else {
        return if settings.summary_mode == "auto" {
            local()
        } else {
            (String::new(), "api-key-unavailable".to_string())
        };
    };
    let kind = value_string(job, "kind");
    let english = settings.language.to_ascii_lowercase().starts_with("en");
    let system = if english {
        if kind == "first-summary" {
            "Create a concise and accurate English task title from the first user request."
        } else {
            "Create a concise English task title describing the current phase of this Codex session."
        }
    } else if kind == "first-summary" {
        "请根据这段 Codex 会话的首个用户请求，生成一个简洁、准确的中文任务标题。"
    } else {
        "请根据截至目前这段 Codex 会话的全部可见内容，判断当前阶段正在做什么，并生成一个简洁中文任务标题。"
    };
    let rules = summary_prompt_rules(english, settings.max_title_length);
    let request = json!({
        "model": settings.model,
        "input": [
            {"role": "system", "content": [{"type": "input_text", "text": format!("{system}{rules}")}]},
            {"role": "user", "content": [{"type": "input_text", "text": dialogue}]}
        ],
        "max_output_tokens": 64,
        "reasoning": {"effort": settings.reasoning_effort}
    });
    let client = match Client::builder()
        .timeout(Duration::from_secs(settings.request_timeout))
        .user_agent("codex-thread-title")
        .build()
    {
        Ok(value) => value,
        Err(error) => {
            append_log(ws, &format!("provider client: {error}"));
            return if settings.summary_mode == "auto" {
                local()
            } else {
                (String::new(), "provider-unavailable".to_string())
            };
        }
    };
    let response = match client
        .post(format!("{}/responses", base_url.trim_end_matches('/')))
        .bearer_auth(api_key)
        .json(&request)
        .send()
    {
        Ok(value) => value,
        Err(error) => {
            append_log(ws, &format!("provider request: {error}"));
            return if settings.summary_mode == "auto" {
                local()
            } else {
                (String::new(), "api-network".to_string())
            };
        }
    };
    let status = response.status().as_u16();
    if !response.status().is_success() {
        append_log(ws, &format!("provider HTTP {status}"));
        let source = match status {
            401 => "api-401",
            403 => "api-403",
            429 => "api-429",
            400 => "api-400",
            404 => "api-404",
            409 => "api-409",
            422 => "api-422",
            500..=599 => "api-5xx",
            _ => "api-error",
        };
        if (400..500).contains(&status) && status != 429 {
            return (String::new(), format!("api-{status}"));
        }
        return (String::new(), source.to_string());
    }
    let value: Value = match response.json() {
        Ok(value) => value,
        Err(error) => {
            append_log(ws, &format!("provider JSON: {error}"));
            return (String::new(), "api-network".to_string());
        }
    };
    let title = sanitize_title(
        &extract_response_text(&value),
        "",
        settings.max_title_length,
    );
    if title.is_empty() || title == default_title(&settings.language) {
        return (String::new(), "empty-model-output".to_string());
    }
    (
        title,
        if kind == "first-summary" {
            "model-first-prompt"
        } else {
            "model-periodic-summary"
        }
        .to_string(),
    )
}

fn read_job_dialogue(_ws: &Workspace, job: &Object, state: &Object) -> String {
    if value_string(job, "kind") == "first-summary" {
        return format_dialogue(&[(
            "用户".to_string(),
            clean_text(&value_string(job, "prompt"), MESSAGE_CLIP),
        )]);
    }
    let address = value_string(job, "remote_socket")
        .if_empty_then(|| value_string(state, "remote_socket"))
        .if_empty_then(default_socket);
    let session = value_string(job, "session_id");
    if let Ok(dialogue) = read_thread_dialogue(&address, &session) {
        if !dialogue.is_empty() {
            return dialogue;
        }
    }
    let transcript = PathBuf::from(value_string(state, "transcript_path"));
    if transcript.exists() {
        return format_dialogue(&transcript_messages(&transcript));
    }
    String::new()
}

fn owner_snapshot_matches(state: &Object, job: &Object) -> bool {
    let Some(owner) = job.get("owner").and_then(Value::as_object) else {
        return true;
    };
    if owner.is_empty() {
        return true;
    }
    OWNER_IDENTITY_FIELDS.iter().all(|field| {
        owner
            .get(*field)
            .is_none_or(|expected| state.get(*field) == Some(expected))
    })
}

fn claim_matches(state: &Object, job: &Object) -> bool {
    let kind = value_string(job, "kind");
    let field = if kind == "first-summary" {
        "first_summary_queued_at"
    } else {
        "summary_queued_at"
    };
    let queued = parse_epoch(state.get(field));
    let claimed = parse_epoch(job.get("claimed_at"));
    queued > 0.0
        && (claimed <= 0.0 || (queued - claimed).abs() < 0.01)
        && owner_snapshot_matches(state, job)
}

fn job_is_current(state: &mut Object, job: &Object) -> bool {
    ensure_state_fields(state);
    let kind = value_string(job, "kind");
    let generation_matches = job.get("content_generation").is_none_or(|_| {
        value_i64(state, "content_generation") == value_i64(job, "content_generation")
    });
    let active_ok = value_bool(state, "active_turn") || value_bool(job, "allow_inactive");
    value_bool(state, "root_initialized")
        && value_string(state, "session_id") == value_string(job, "session_id")
        && claim_matches(state, job)
        && active_ok
        && generation_matches
        && (kind == "first-summary" || kind == "periodic-summary")
}

fn permanent_summary_failure(source: &str, state: &Object) -> bool {
    let source = source.to_ascii_lowercase();
    if source.starts_with("api-4") && source != "api-429" {
        return true;
    }
    if matches!(
        source.as_str(),
        "api-400"
            | "api-401"
            | "api-403"
            | "api-404"
            | "api-409"
            | "api-422"
            | "api-key-unavailable"
            | "ephemeral-unsupported"
            | "unsupported-ephemeral"
            | "no-rollout"
    ) {
        return true;
    }
    if source.contains("ephemeral thread")
        || source.contains("metadata update")
        || source.contains("unsupported")
    {
        return true;
    }
    source == "no-rollout" && value_i64(state, "summary_failure_count") >= 2
}

fn retry_delay(source: &str, failures: i64, settings: &Settings) -> f64 {
    let source = source.to_ascii_lowercase();
    let failures = failures.clamp(0, 8) as i32;
    if source == "api-429" {
        return settings.summary_interval.clamp(RETRY_SECONDS, 300.0);
    }
    let multiplier = 2_f64.powi(failures);
    (RETRY_SECONDS * multiplier).min(30.0 * 60.0)
}

fn release_claim(ws: &Workspace, job: &Object, source: &str) {
    let session = value_string(job, "session_id");
    if !session_id_valid(&session) {
        return;
    }
    let settings = parse_settings();
    let _ = update_state(ws, &session, |state| {
        ensure_state_fields(state);
        if !claim_matches(state, job) {
            return None;
        }
        let kind = value_string(job, "kind");
        let permanent = permanent_summary_failure(source, state);
        let failures = value_i64(state, "summary_failure_count");
        let delay = retry_delay(source, failures, &settings);
        if kind == "first-summary" {
            set_number(state, "first_summary_queued_at", 0.0);
            set_number(
                state,
                "first_summary_retry_after",
                if permanent { 0.0 } else { now_epoch() + delay },
            );
        } else {
            set_number(state, "summary_queued_at", 0.0);
            set_number(
                state,
                "summary_retry_after",
                if permanent { 0.0 } else { now_epoch() + delay },
            );
        }
        if permanent {
            set_number(
                state,
                "summary_blocked_generation",
                value_i64(state, "content_generation") as f64,
            );
            set_string(state, "summary_blocked_reason", source);
            set_string(state, "title_updates_disabled_reason", source);
        } else {
            state.insert(
                "summary_failure_count".to_string(),
                json!(failures.saturating_add(1)),
            );
        }
        set_string(state, "last_error", source);
        set_string(state, "updated_at", now_iso());
        None
    });
}

fn worker_command(job_path: &Path) -> i32 {
    let job = load_object(job_path).unwrap_or_default();
    let key = value_string(&job, "workspace_key");
    let ws = if key.is_empty() {
        Workspace::for_cwd(current_cwd())
    } else {
        Workspace::from_key(&key)
    };
    let session = value_string(&job, "session_id");
    let result = (|| -> io::Result<()> {
        if job.is_empty() || !session_id_valid(&session) {
            return Ok(());
        }
        let mut state = load_state(&ws, &session);
        if state.is_empty() || !job_is_current(&mut state, &job) {
            return Ok(());
        }
        let dialogue = read_job_dialogue(&ws, &job, &state);
        if dialogue.is_empty() {
            release_claim(&ws, &job, "no-dialogue");
            return Ok(());
        }
        state = load_state(&ws, &session);
        if state.is_empty() || !job_is_current(&mut state, &job) {
            release_claim(&ws, &job, "stale-claim");
            return Ok(());
        }
        let fingerprint = dialogue_fingerprint(&dialogue);
        if value_string(&job, "kind") != "first-summary"
            && fingerprint == value_string(&state, "last_summary_fingerprint")
        {
            let _ = update_state(&ws, &session, |value| {
                if claim_matches(value, &job) {
                    set_number(value, "summary_queued_at", 0.0);
                    set_number(value, "last_summary_at", now_epoch());
                    set_string(value, "last_summary_fingerprint", &fingerprint);
                }
                None
            });
            return Ok(());
        }
        let (title, source) = summarize_dialogue(&ws, &job, &dialogue);
        if title.is_empty()
            || !matches!(
                source.as_str(),
                "local-fallback" | "model-first-prompt" | "model-periodic-summary"
            )
        {
            release_claim(&ws, &job, &source);
            return Ok(());
        }
        // The provider request can outlive a new prompt or a Stop hook. Read
        // state again before touching the visible Codex thread name so an old
        // generation can never win a race with newer session state.
        state = load_state(&ws, &session);
        if state.is_empty() || !job_is_current(&mut state, &job) {
            release_claim(&ws, &job, "stale-claim");
            return Ok(());
        }
        let address = value_string(&job, "remote_socket")
            .if_empty_then(|| value_string(&state, "remote_socket"))
            .if_empty_then(default_socket);
        if let Err(error) = set_thread_name(&address, &session, &title) {
            append_log(&ws, &format!("{session} thread/name/set: {error}"));
            release_claim(&ws, &job, &error.to_string());
            return Ok(());
        }
        let _ = update_state(&ws, &session, |value| {
            if !claim_matches(value, &job) {
                return None;
            }
            set_string(value, "title", &title);
            set_string(value, "title_source", &source);
            set_string(value, "last_error", "");
            set_number(value, "summary_failure_count", 0.0);
            set_number(value, "summary_blocked_generation", 0.0);
            set_string(value, "summary_blocked_reason", "");
            set_string(value, "title_updates_disabled_reason", "");
            let now = now_epoch();
            if value_string(&job, "kind") == "first-summary" {
                set_number(value, "first_summary_at", now);
                set_number(value, "first_summary_queued_at", 0.0);
                set_number(value, "last_summary_at", now);
            } else {
                set_number(value, "summary_queued_at", 0.0);
                set_number(value, "last_summary_at", now);
                set_string(value, "last_summary_fingerprint", &fingerprint);
            }
            set_string(value, "updated_at", now_iso());
            None
        });
        let _ = rebuild_index(&ws, &load_state(&ws, &session));
        Ok(())
    })();
    let _ = fs::remove_file(job_path);
    if let Err(error) = result {
        append_log(&ws, &format!("{session} worker: {error}"));
        1
    } else {
        0
    }
}

fn index_entry(state: &Object) -> Object {
    let mut entry = Object::new();
    for key in [
        "session_id",
        "title",
        "title_source",
        "cwd",
        "transcript_path",
        "first_user_prompt",
        "last_error",
        "updated_at",
    ] {
        if let Some(value) = state.get(key) {
            entry.insert(key.to_string(), value.clone());
        }
    }
    entry.insert(
        "completed_turns".to_string(),
        json!(value_i64(state, "completed_turns")),
    );
    entry
}

fn all_states(ws: &Workspace) -> Vec<Object> {
    let Ok(entries) = fs::read_dir(ws.state_dir()) else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().and_then(|x| x.to_str()) == Some("json"))
        .filter_map(|path| load_object(&path).ok())
        .filter(|state| !value_string(state, "session_id").is_empty())
        .collect()
}

fn rebuild_index(ws: &Workspace, _changed: &Object) -> io::Result<()> {
    fs::create_dir_all(&ws.root)?;
    let mut entries: Vec<Object> = all_states(ws).iter().map(index_entry).collect();
    entries.sort_by_key(|entry| value_string(entry, "updated_at"));
    let payload = entries
        .iter()
        .map(|entry| serde_json::to_string(entry).unwrap_or_else(|_| "{}".to_string()) + "\n")
        .collect::<String>();
    let path = ws.index_path();
    with_lock(&path.with_extension("lock.d"), || {
        if fs::read_to_string(&path).ok().as_deref() == Some(&payload) {
            return Ok(());
        }
        let value = Value::String(payload);
        let bytes = value.as_str().unwrap_or("").as_bytes();
        let temp = path.with_file_name(format!(
            ".{}.{}.tmp",
            path.file_name().unwrap_or_default().to_string_lossy(),
            std::process::id()
        ));
        fs::write(&temp, bytes)?;
        set_private_mode(&temp);
        atomic_replace(&temp, &path)?;
        set_private_mode(&path);
        Ok(())
    })
}

fn load_index(ws: &Workspace) -> Vec<Object> {
    let mut values = Vec::new();
    if let Ok(text) = fs::read_to_string(ws.index_path()) {
        for line in text.lines() {
            if let Ok(Value::Object(object)) = serde_json::from_str(line) {
                values.push(object);
            }
        }
    }
    for state in all_states(ws) {
        let session = value_string(&state, "session_id");
        values.retain(|entry| value_string(entry, "session_id") != session);
        values.push(index_entry(&state));
    }
    values
}

fn query_workspaces(all: bool) -> Vec<Workspace> {
    let current = Workspace::for_cwd(current_cwd());
    if !all {
        return vec![current];
    }
    let mut workspaces = Vec::new();
    for root in data_roots() {
        workspaces.extend(workspace_dirs_in(&root));
    }
    if !workspaces
        .iter()
        .any(|workspace| workspace.base == current.base && workspace.key == current.key)
    {
        workspaces.push(current);
    }
    workspaces
}

fn query_entries(all: bool) -> Vec<Object> {
    let mut entries = Vec::new();
    for workspace in query_workspaces(all) {
        entries.extend(load_index(&workspace));
    }
    let mut unique = Vec::new();
    for entry in entries {
        let session = value_string(&entry, "session_id");
        unique.retain(|item| value_string(item, "session_id") != session);
        unique.push(entry);
    }
    unique
}

fn claim_state_job_with_hooks(
    ws: &Workspace,
    session: &str,
    now: f64,
    resolver: &dyn Fn(&Object) -> Option<OwnerCandidate>,
    alive: &dyn Fn(&Object) -> bool,
) -> io::Result<Option<Object>> {
    if !session_id_valid(session) {
        return Ok(None);
    }
    let settings = parse_settings();
    let (state, job) = update_state(ws, session, |state| {
        ensure_state_fields(state);
        if !value_bool(state, "root_initialized") || !value_bool(state, "active_turn") {
            return None;
        }
        // A hook can leave a stale owner PID while its Codex pane is still
        // alive. Refresh the owner before declining a due periodic job.
        if !alive(state) && (!recover_owner_with_resolver(state, resolver) || !alive(state)) {
            return None;
        }
        if value_i64(state, "summary_blocked_generation") > 0
            && value_i64(state, "summary_blocked_generation")
                == value_i64(state, "content_generation")
        {
            return None;
        }
        let first_queued = parse_epoch(state.get("first_summary_queued_at"));
        if !value_string(state, "first_user_prompt").is_empty()
            && parse_epoch(state.get("first_summary_at")) <= 0.0
            && parse_epoch(state.get("first_summary_retry_after")) <= now
            && (first_queued <= 0.0 || now - first_queued >= JOB_STALE)
        {
            set_number(state, "first_summary_queued_at", now);
            let mut job = Object::new();
            set_string(&mut job, "kind", "first-summary");
            set_string(&mut job, "session_id", session);
            set_string(&mut job, "workspace_key", &ws.key);
            set_string(&mut job, "prompt", value_string(state, "first_user_prompt"));
            job.insert(
                "content_generation".to_string(),
                json!(value_i64(state, "content_generation")),
            );
            set_number(&mut job, "claimed_at", now);
            job.insert("owner".to_string(), Value::Object(owner_snapshot(state)));
            return Some(job);
        }
        if parse_epoch(state.get("first_summary_at")) <= 0.0 {
            return None;
        }
        let queued = parse_epoch(state.get("summary_queued_at"));
        let last = parse_epoch(state.get("last_summary_at"));
        if parse_epoch(state.get("summary_retry_after")) > now
            || (queued > 0.0 && now - queued < JOB_STALE)
            || (last > 0.0 && now - last < settings.summary_interval)
        {
            return None;
        }
        set_number(state, "summary_queued_at", now);
        let mut job = Object::new();
        set_string(&mut job, "kind", "periodic-summary");
        set_string(&mut job, "session_id", session);
        set_string(&mut job, "workspace_key", &ws.key);
        set_number(
            &mut job,
            "content_generation",
            value_i64(state, "content_generation") as f64,
        );
        set_number(&mut job, "claimed_at", now);
        job.insert("owner".to_string(), Value::Object(owner_snapshot(state)));
        Some(job)
    })?;
    rebuild_index(ws, &state)?;
    Ok(job)
}

fn claim_state_job(ws: &Workspace, session: &str, now: f64) -> io::Result<Option<Object>> {
    let resolver = |state: &Object| {
        let session_id = value_string(state, "session_id");
        let cwd = PathBuf::from(value_string(state, "cwd"));
        let pane_id = value_string(state, "tmux_pane_id");
        discover_runtime_owner(&session_id, &cwd, &pane_id)
    };
    let alive = |state: &Object| process_identity_alive(state);
    claim_state_job_with_hooks(ws, session, now, &resolver, &alive)
}

fn scheduler_scan(ws: &Workspace) -> io::Result<usize> {
    let now = now_epoch();
    let settings = parse_settings();
    let mut count = 0;
    for state in all_states(ws) {
        let session = value_string(&state, "session_id");
        let _ = expire_abandoned_turn(ws, &session, now, &settings);
        let current = load_state(ws, &session);
        if !value_bool(&current, "active_turn") {
            continue;
        }
        if let Some(job) = claim_state_job(ws, &session, now)? {
            enqueue_job(ws, &job)?;
            count += 1;
        }
    }
    prune_states(ws, now)?;
    rebuild_index(ws, &Object::new())?;
    Ok(count)
}

fn workspace_dirs_in(root: &Path) -> Vec<Workspace> {
    let base = root.join("workspaces");
    let Ok(entries) = fs::read_dir(base) else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .filter(|entry| entry.path().is_dir())
        .filter_map(|entry| {
            entry
                .file_name()
                .to_str()
                .map(|key| Workspace::from_root_key(root, key))
        })
        .collect()
}

fn workspace_dirs() -> Vec<Workspace> {
    workspace_dirs_in(&plugin_data())
}

fn prune_states(ws: &Workspace, now: f64) -> io::Result<()> {
    let settings = parse_settings();
    for state in all_states(ws) {
        if value_bool(&state, "active_turn") {
            continue;
        }
        let last = activity_epoch(&state);
        if last > 0.0 && now - last > settings.retention {
            let session = value_string(&state, "session_id");
            let _ = fs::remove_file(ws.state_path(&session));
            let _ = fs::remove_dir_all(ws.state_path(&session).with_extension("lock.d"));
        }
    }
    Ok(())
}

fn scheduler_command(persistent: bool) -> i32 {
    let base = plugin_data();
    if !persistent {
        for ws in workspace_dirs() {
            let _ = scheduler_scan(&ws);
        }
        return 0;
    }
    let lock = base.join("scheduler.lock.d");
    let Ok(_guard) = lock_dir(&lock, Duration::from_millis(1)) else {
        return 0;
    };
    let pid_path = base.join("scheduler.json");
    let _ = atomic_write(
        &pid_path,
        &json!({"pid": std::process::id(), "started_at": now_iso(), "version": VERSION}),
    );
    loop {
        for ws in workspace_dirs() {
            let _ = scheduler_scan(&ws);
        }
        thread::sleep(Duration::from_secs(parse_settings().scheduler_poll));
    }
}

fn scheduler_running_at(root: &Path) -> bool {
    if !root.is_dir() {
        return false;
    }
    let path = root.join("scheduler.lock.d");
    match fs::create_dir(&path) {
        Ok(()) => {
            let _ = fs::remove_dir(&path);
            false
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            let owner_pid = fs::read_to_string(path.join("owner"))
                .ok()
                .and_then(|text| text.lines().next()?.parse::<u32>().ok())
                .unwrap_or(0);
            if owner_pid > 0 {
                if process_alive(owner_pid) {
                    // A live owner is authoritative. The directory mtime can
                    // be old simply because the scheduler has been healthy
                    // for a long time.
                    return true;
                }
                let _ = fs::remove_dir_all(&path);
                return false;
            }
            if fs::metadata(&path)
                .and_then(|metadata| metadata.modified())
                .and_then(|modified| modified.elapsed().map_err(io::Error::other))
                .map(|age| age > Duration::from_secs(3600))
                .unwrap_or(false)
            {
                let _ = fs::remove_dir_all(&path);
                return false;
            }
            true
        }
        Err(_) => false,
    }
}

fn scheduler_running() -> bool {
    scheduler_running_at(&plugin_data())
}

fn running_scheduler_root() -> Option<PathBuf> {
    scheduler_data_roots()
        .into_iter()
        .find(|root| scheduler_running_at(root))
}

fn ensure_scheduler() {
    if scheduler_running() {
        return;
    }
    let executable = env::current_exe().unwrap_or_else(|_| PathBuf::from("codex-thread-title"));
    let _ = Command::new(executable)
        .args(["scheduler", "--persistent"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}

fn scheduler_command_line(pid: u32) -> Vec<String> {
    #[cfg(unix)]
    {
        fs::read(format!("/proc/{pid}/cmdline"))
            .ok()
            .map(|bytes| {
                bytes
                    .split(|byte| *byte == 0)
                    .filter(|part| !part.is_empty())
                    .map(|part| String::from_utf8_lossy(part).to_string())
                    .collect()
            })
            .unwrap_or_default()
    }
    #[cfg(windows)]
    {
        let script =
            format!("(Get-CimInstance Win32_Process -Filter \"ProcessId = {pid}\").CommandLine");
        return Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .output()
            .ok()
            .map(|output| {
                String::from_utf8_lossy(&output.stdout)
                    .split_whitespace()
                    .map(ToOwned::to_owned)
                    .collect()
            })
            .unwrap_or_default();
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = pid;
        Vec::new()
    }
}

fn scheduler_process_matches(pid: u32) -> bool {
    if !process_alive(pid) {
        return false;
    }
    let argv = scheduler_command_line(pid);
    let executable = argv
        .first()
        .map(|value| value.trim_matches(['"', '\'']))
        .and_then(|value| Path::new(value).file_name())
        .map(|value| value.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    (executable == "codex-thread-title" || executable == "codex-thread-title.exe")
        && argv.iter().any(|value| value == "scheduler")
        && argv.iter().any(|value| value == "--persistent")
}

fn scheduler_pid(root: &Path) -> u32 {
    let from_json = load_object(&root.join("scheduler.json"))
        .ok()
        .map(|value| value_i64(&value, "pid"))
        .unwrap_or(0);
    if from_json > 0 && from_json <= u32::MAX as i64 {
        return from_json as u32;
    }
    fs::read_to_string(root.join("scheduler.lock.d/owner"))
        .ok()
        .and_then(|text| text.lines().next()?.parse::<u32>().ok())
        .unwrap_or(0)
}

fn terminate_process(pid: u32, force: bool) {
    #[cfg(unix)]
    {
        let signal = if force { "-KILL" } else { "-TERM" };
        let _ = Command::new("kill")
            .args([signal, &pid.to_string()])
            .status();
    }
    #[cfg(windows)]
    {
        let mut command = Command::new("taskkill");
        command.args(["/PID", &pid.to_string()]);
        if force {
            command.arg("/F");
        }
        let _ = command.status();
    }
}

fn stop_scheduler_at(root: &Path) -> bool {
    let pid = scheduler_pid(root);
    if pid == 0 || pid == std::process::id() || !scheduler_process_matches(pid) {
        return false;
    }
    terminate_process(pid, false);
    let deadline = now_epoch() + 5.0;
    while process_alive(pid) && now_epoch() < deadline {
        thread::sleep(Duration::from_millis(50));
    }
    if process_alive(pid) {
        terminate_process(pid, true);
        let hard_deadline = now_epoch() + 2.0;
        while process_alive(pid) && now_epoch() < hard_deadline {
            thread::sleep(Duration::from_millis(50));
        }
    }
    if process_alive(pid) {
        return false;
    }
    let _ = fs::remove_file(root.join("scheduler.json"));
    let _ = fs::remove_dir_all(root.join("scheduler.lock.d"));
    true
}

fn start_scheduler_at(root: &Path) -> io::Result<()> {
    let executable = env::current_exe().unwrap_or_else(|_| PathBuf::from("codex-thread-title"));
    #[cfg(unix)]
    let mut command = {
        let mut command = Command::new("setsid");
        command.args(["-f"]);
        command.arg(&executable);
        command
    };
    #[cfg(not(unix))]
    let mut command = Command::new(&executable);
    command
        .args(["scheduler", "--persistent"])
        .env("PLUGIN_DATA", root)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(|_| ())
}

fn scheduler_restart_command() -> i32 {
    let roots = scheduler_data_roots();
    for root in roots {
        if stop_scheduler_at(&root) {
            if let Err(error) = start_scheduler_at(&root) {
                eprintln!(
                    "codex-thread-title: unable to restart scheduler at {}: {error}",
                    root.display()
                );
                return 1;
            }
        }
    }
    0
}

fn read_hook_payload() -> io::Result<Object> {
    let mut text = String::new();
    io::stdin().read_to_string(&mut text)?;
    if text.trim().is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "empty hook payload",
        ));
    }
    let value: Value = serde_json::from_str(&text).map_err(io::Error::other)?;
    value.as_object().cloned().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "hook payload must be an object",
        )
    })
}

fn hook_command(event: Option<&str>) -> i32 {
    let started = now_epoch();
    let payload = match read_hook_payload() {
        Ok(value) => value,
        Err(error) => {
            let ws = Workspace::for_cwd(current_cwd());
            append_log(&ws, &format!("hook payload: {error}"));
            return 1;
        }
    };
    let hook_event = event.unwrap_or("").to_ascii_lowercase();
    let event = if hook_event.is_empty() {
        let name = value_string(&payload, "hook_event_name").to_ascii_lowercase();
        if matches!(name.as_str(), "userpromptsubmit" | "user_prompt_submit") {
            "user-prompt"
        } else {
            "stop"
        }
    } else {
        hook_event.as_str()
    };
    let ws = event_workspace(&payload);
    let result = if event == "user-prompt" {
        handle_user_prompt(&ws, &payload).map(|_| ())
    } else {
        handle_stop(&ws, &payload).map(|_| ())
    };
    if let Err(error) = result {
        append_log(&ws, &format!("hook {event}: {error}"));
        return 1;
    }
    ensure_scheduler();
    if now_epoch() - started > 0.5 {
        append_log(
            &ws,
            &format!("hook {event} slow {:.3}s", now_epoch() - started),
        );
    }
    0
}

fn resolve_entry(ws: &Workspace, selector: &str) -> Option<Object> {
    let states = all_states(ws);
    if !selector.is_empty() {
        if let Some(state) = states
            .iter()
            .find(|state| value_string(state, "session_id") == selector)
        {
            return Some(state.clone());
        }
        if let Some(entry) = load_index(ws)
            .into_iter()
            .find(|entry| value_string(entry, "session_id") == selector)
        {
            return Some(entry);
        }
        if let Some(state) = states
            .iter()
            .find(|state| value_string(state, "title") == selector)
        {
            return Some(state.clone());
        }
        if let Some(entry) = load_index(ws)
            .into_iter()
            .find(|entry| value_string(entry, "title") == selector)
        {
            return Some(entry);
        }
        return None;
    }
    states
        .into_iter()
        .max_by_key(|state| value_string(state, "updated_at"))
        .or_else(|| {
            load_index(ws)
                .into_iter()
                .max_by_key(|entry| value_string(entry, "updated_at"))
        })
}

fn print_entry(entry: &Object) {
    println!(
        "{}\t{}\t{}\t{}",
        value_string(entry, "updated_at"),
        value_string(entry, "title"),
        value_string(entry, "session_id"),
        value_string(entry, "cwd")
    );
}

fn command_list(limit: usize, all: bool) -> i32 {
    let mut entries = query_entries(all);
    entries.sort_by_key(|entry| value_string(entry, "updated_at"));
    entries.reverse();
    for entry in entries.into_iter().take(limit) {
        print_entry(&entry);
    }
    0
}

fn command_current(selector: &str, json_output: bool, all: bool) -> i32 {
    let ws = Workspace::for_cwd(current_cwd());
    let entry = resolve_entry(&ws, selector).or_else(|| {
        if all {
            query_entries(true).into_iter().find(|entry| {
                value_string(entry, "session_id") == selector
                    || value_string(entry, "title") == selector
            })
        } else {
            None
        }
    });
    let Some(entry) = entry else {
        return 1;
    };
    if json_output {
        println!(
            "{}",
            serde_json::to_string_pretty(&entry).unwrap_or_default()
        );
    } else {
        println!(
            "{}\t{}\t{}",
            value_string(&entry, "title"),
            value_string(&entry, "session_id"),
            value_string(&entry, "cwd")
        );
    }
    0
}

fn command_find(query: &str, all: bool) -> i32 {
    let query = query.to_ascii_lowercase();
    let mut matches = query_entries(all)
        .into_iter()
        .filter(|entry| {
            ["title", "session_id", "cwd", "first_user_prompt"]
                .iter()
                .any(|key| {
                    value_string(entry, key)
                        .to_ascii_lowercase()
                        .contains(&query)
                })
        })
        .collect::<Vec<_>>();
    matches.sort_by_key(|entry| value_string(entry, "updated_at"));
    matches.reverse();
    for entry in matches {
        print_entry(&entry);
    }
    0
}

fn codex_binary() -> String {
    env::var("CODEX_THREAD_TITLE_CODEX").unwrap_or_else(|_| {
        if cfg!(windows) {
            "codex.exe".to_string()
        } else {
            "codex".to_string()
        }
    })
}

fn command_resume(query: &str, print_only: bool, all: bool) -> i32 {
    let ws = Workspace::for_cwd(current_cwd());
    let session = if session_id_valid(query) {
        query.to_string()
    } else {
        resolve_entry(&ws, query)
            .or_else(|| {
                if all {
                    let entries = query_entries(true);
                    entries
                        .iter()
                        .find(|entry| {
                            value_string(entry, "session_id") == query
                                || value_string(entry, "title") == query
                        })
                        .cloned()
                        .or_else(|| {
                            let folded = query.to_ascii_lowercase();
                            entries.into_iter().find(|entry| {
                                ["title", "session_id", "cwd", "first_user_prompt"]
                                    .iter()
                                    .any(|key| {
                                        value_string(entry, key)
                                            .to_ascii_lowercase()
                                            .contains(&folded)
                                    })
                            })
                        })
                } else {
                    None
                }
            })
            .map(|entry| value_string(&entry, "session_id"))
            .unwrap_or_default()
    };
    if session.is_empty() {
        eprintln!("No title matched: {query}");
        return 1;
    }
    let args = vec!["resume".to_string(), session];
    if print_only {
        println!("{} {}", codex_binary(), args.join(" "));
        return 0;
    }
    command_codex(&args)
}

fn command_status(selector: &str, all: bool) -> i32 {
    command_current(selector, true, all)
}

fn find_jsonl(root: &Path, result: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        if path.is_dir() {
            find_jsonl(&path, result);
        } else if path.extension().and_then(|x| x.to_str()) == Some("jsonl") {
            result.push(path);
        }
    }
}

fn command_refresh(selector: &str) -> i32 {
    let ws = Workspace::for_cwd(current_cwd());
    let mut transcript = if !selector.is_empty() {
        Some(PathBuf::from(selector))
    } else {
        None
    };
    if transcript.as_ref().is_none_or(|path| !path.exists()) {
        let mut files = Vec::new();
        find_jsonl(&codex_home().join("sessions"), &mut files);
        files.sort_by_key(|path| fs::metadata(path).and_then(|meta| meta.modified()).ok());
        transcript = files.pop();
    }
    let Some(transcript) = transcript else {
        return 1;
    };
    let rows = read_jsonl(&transcript);
    let mut session = transcript
        .file_stem()
        .and_then(|x| x.to_str())
        .unwrap_or("")
        .to_string();
    let mut cwd = ws.cwd.display().to_string();
    let mut first_prompt = String::new();
    for item in rows {
        if value_string(&item, "type") == "session_meta" {
            if let Some(payload) = item.get("payload").and_then(Value::as_object) {
                if !value_string(payload, "id").is_empty() {
                    session = value_string(payload, "id");
                }
                if !value_string(payload, "cwd").is_empty() {
                    cwd = value_string(payload, "cwd");
                }
            }
        }
        if value_string(&item, "type") == "response_item" {
            if let Some(payload) = item.get("payload").and_then(Value::as_object) {
                if value_string(payload, "role") == "user" {
                    let text = clean_text(&content_text(payload.get("content")), MESSAGE_CLIP);
                    if !text.is_empty() && !is_bootstrap_text(&text) {
                        first_prompt = text;
                        break;
                    }
                }
            }
        }
    }
    if !session_id_valid(&session) {
        eprintln!("Unable to identify a UUID session");
        return 1;
    }
    let target = Workspace::for_cwd(&cwd);
    let settings = parse_settings();
    let now = now_epoch();
    let mut state = Object::new();
    set_string(&mut state, "session_id", &session);
    set_string(&mut state, "workspace_key", &target.key);
    set_string(&mut state, "cwd", &cwd);
    set_string(
        &mut state,
        "transcript_path",
        transcript.display().to_string(),
    );
    set_string(&mut state, "first_user_prompt", &first_prompt);
    set_string(
        &mut state,
        "title",
        local_title(
            &first_prompt,
            &default_title(&settings.language),
            settings.max_title_length,
        ),
    );
    set_string(&mut state, "title_source", "local-refresh-pending");
    set_bool(&mut state, "root_initialized", true);
    set_bool(&mut state, "active_turn", false);
    set_number(&mut state, "last_activity_at", now);
    set_number(
        &mut state,
        "first_summary_queued_at",
        if first_prompt.is_empty() { 0.0 } else { now },
    );
    set_string(&mut state, "updated_at", now_iso());
    ensure_state_fields(&mut state);
    if atomic_write(&target.state_path(&session), &Value::Object(state.clone())).is_err() {
        return 1;
    }
    let _ = rebuild_index(&target, &state);
    if !first_prompt.is_empty() {
        let mut job = Object::new();
        set_string(&mut job, "kind", "first-summary");
        set_string(&mut job, "session_id", &session);
        set_string(&mut job, "workspace_key", &target.key);
        set_string(&mut job, "prompt", &first_prompt);
        set_bool(&mut job, "allow_inactive", true);
        set_number(&mut job, "claimed_at", now);
        let _ = enqueue_job(&target, &job);
    }
    println!("{}\t{}", value_string(&state, "title"), session);
    0
}

fn ensure_terminal_title_config() -> io::Result<bool> {
    let path = codex_home().join("config.toml");
    let original = fs::read_to_string(&path).unwrap_or_default();
    let desired = ["spinner", "thread", "project"];
    let mut lines = original.lines().map(ToOwned::to_owned).collect::<Vec<_>>();
    let mut in_tui = false;
    let mut tui_found = false;
    let mut tui_end = None;
    let mut title_line = None;
    let mut title_key_found = false;
    for (index, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        if let Some(section) = toml_section_name(trimmed) {
            if in_tui && tui_end.is_none() {
                tui_end = Some(index);
            }
            in_tui = section == "tui";
            tui_found |= in_tui;
        } else if in_tui && trimmed.starts_with("terminal_title") && trimmed.contains('=') {
            title_key_found = true;
            title_line = Some(index);
            break;
        }
    }
    let mut changed = false;
    if let Some(index) = title_line {
        let line = &lines[index];
        if let Some(start) = line.find('[') {
            if let Some(end) = line.rfind(']') {
                let array = &line[start + 1..end];
                let mut values = array
                    .split(',')
                    .map(|part| part.trim().trim_matches('"').trim_matches('\'').to_string())
                    .filter(|part| !part.is_empty())
                    .collect::<Vec<_>>();
                for value in desired {
                    if !values.iter().any(|existing| existing == value) {
                        values.push(value.to_string());
                        changed = true;
                    }
                }
                if changed {
                    let prefix = &line[..start];
                    lines[index] = format!(
                        "{prefix}[{}]",
                        values
                            .iter()
                            .map(|value| format!("\"{value}\""))
                            .collect::<Vec<_>>()
                            .join(", ")
                    );
                }
            }
        }
    } else if title_key_found {
        return Ok(false);
    } else if tui_found {
        let index = tui_end.unwrap_or(lines.len());
        lines.insert(
            index,
            "terminal_title = [\"spinner\", \"thread\", \"project\"]".to_string(),
        );
        changed = true;
    } else {
        if !lines.is_empty() && !lines.last().is_some_and(|line| line.is_empty()) {
            lines.push(String::new());
        }
        lines.push("[tui]".to_string());
        lines.push("terminal_title = [\"spinner\", \"thread\", \"project\"]".to_string());
        changed = true;
    }
    if !changed {
        return Ok(false);
    }
    let mut value = lines.join("\n");
    value.push('\n');
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let temp = path.with_file_name(format!(".config.toml.{}.tmp", std::process::id()));
    fs::write(&temp, value.as_bytes())?;
    set_private_mode(&temp);
    atomic_replace(&temp, &path)?;
    set_private_mode(&path);
    Ok(true)
}

fn toml_section_name(line: &str) -> Option<&str> {
    let section = line
        .split_once('#')
        .map(|(head, _)| head.trim_end())
        .unwrap_or(line)
        .trim();
    section
        .strip_prefix('[')
        .and_then(|value| value.strip_suffix(']'))
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn terminal_title_configured() -> bool {
    let Ok(text) = fs::read_to_string(codex_home().join("config.toml")) else {
        return false;
    };
    let Ok(value) = text.parse::<TomlValue>() else {
        return false;
    };
    let Some(values) = value
        .get("tui")
        .and_then(|tui| tui.get("terminal_title"))
        .and_then(TomlValue::as_array)
    else {
        return false;
    };
    ["spinner", "thread", "project"]
        .iter()
        .all(|desired| values.iter().any(|value| value.as_str() == Some(*desired)))
}

fn command_config(args: &[String]) -> i32 {
    match positional_arg(args) {
        Some("ensure-title") => match ensure_terminal_title_config() {
            Ok(true) => {
                println!("Updated {}", codex_home().join("config.toml").display());
                0
            }
            Ok(false) => {
                println!("terminal_title already contains spinner, thread, and project");
                0
            }
            Err(error) => {
                eprintln!("codex-thread-title: unable to update Codex config: {error}");
                1
            }
        },
        _ => {
            eprintln!("Usage: codex-thread-title config ensure-title");
            2
        }
    }
}

fn doctor_writable(path: &Path) -> (bool, String) {
    if let Err(error) = fs::create_dir_all(path) {
        return (false, format!("not writable: {error}"));
    }
    let probe = path.join(format!(".doctor-{}.tmp", std::process::id()));
    match fs::write(&probe, b"ok\n") {
        Ok(()) => {
            let _ = fs::remove_file(probe);
            (true, "writable".to_string())
        }
        Err(error) => (false, format!("not writable: {error}")),
    }
}

fn doctor_payload() -> Object {
    let settings = parse_settings();
    let ws = Workspace::for_cwd(current_cwd());
    let mut checks = BTreeMap::<String, Object>::new();
    let mut add = |name: &str, status: &str, message: String| {
        let mut value = Object::new();
        set_string(&mut value, "status", status);
        set_string(&mut value, "message", message);
        checks.insert(name.to_string(), value);
    };
    add(
        "runtime",
        "ok",
        format!("codex-thread-title {VERSION} on {}", env::consts::OS),
    );
    let (writable, message) = doctor_writable(&plugin_data());
    add(
        "plugin_data",
        if writable { "ok" } else { "error" },
        format!("{}: {message}", plugin_data().display()),
    );
    if codex_home().is_dir() {
        add("codex_home", "ok", codex_home().display().to_string());
    } else {
        add(
            "codex_home",
            "warning",
            format!("directory not found: {}", codex_home().display()),
        );
    }
    let config = codex_home().join("config.toml");
    if config.exists() {
        add("codex_config", "ok", config.display().to_string());
    } else {
        add(
            "codex_config",
            "warning",
            "config.toml not found; Codex defaults will be used".to_string(),
        );
    }
    if terminal_title_configured() {
        add(
            "terminal_title",
            "ok",
            "spinner/thread/project are configured".to_string(),
        );
    } else {
        add(
            "terminal_title",
            "warning",
            "run `codex-thread-title config ensure-title` to add missing title fields".to_string(),
        );
    }
    if !default_socket().is_empty()
        && Path::new(
            &default_socket()
                .strip_prefix("unix://")
                .unwrap_or(&default_socket()),
        )
        .exists()
    {
        add("app_server", "ok", default_socket());
    } else if cfg!(windows) {
        add(
            "app_server",
            "ok",
            "windows mode uses an isolated ws://127.0.0.1 port".to_string(),
        );
    } else {
        add(
            "app_server",
            "warning",
            format!("not found: {}", default_socket()),
        );
    }
    if settings.summary_mode == "local" {
        add(
            "provider",
            "ok",
            "local mode; no provider request will be made".to_string(),
        );
    } else {
        let (base, key) = provider_settings(&settings, "");
        if env::var(&key)
            .map(|value| !value.is_empty())
            .unwrap_or(false)
        {
            add("provider", "ok", format!("{base} via ${key}"));
        } else if settings.summary_mode == "auto" {
            add(
                "provider",
                "warning",
                format!("${key} unavailable; local fallback enabled"),
            );
        } else {
            add(
                "provider",
                "error",
                format!("${key} unavailable in model mode"),
            );
        }
    }
    if let Some(root) = running_scheduler_root() {
        add("scheduler", "ok", format!("running at {}", root.display()));
    } else {
        add(
            "scheduler",
            "warning",
            "not running; next hook will start it".to_string(),
        );
    }
    let overall = if checks
        .values()
        .any(|value| value_string(value, "status") == "error")
    {
        "error"
    } else if checks
        .values()
        .any(|value| value_string(value, "status") == "warning")
    {
        "warning"
    } else {
        "ok"
    };
    let mut result = Object::new();
    set_string(&mut result, "overall_status", overall);
    let mut paths = Object::new();
    set_string(&mut paths, "codex_home", codex_home().display().to_string());
    set_string(
        &mut paths,
        "plugin_data",
        plugin_data().display().to_string(),
    );
    set_string(&mut paths, "workspace_root", ws.root.display().to_string());
    set_string(&mut paths, "workspace_key", &ws.key);
    set_string(&mut paths, "runtime", &ws.runtime);
    set_string(
        &mut paths,
        "plugin_config",
        plugin_config_path().display().to_string(),
    );
    result.insert("paths".to_string(), Value::Object(paths));
    let mut settings_value = Object::new();
    set_string(&mut settings_value, "language", &settings.language);
    set_string(&mut settings_value, "summary_mode", &settings.summary_mode);
    set_string(&mut settings_value, "model", &settings.model);
    set_number(
        &mut settings_value,
        "summary_interval_seconds",
        settings.summary_interval,
    );
    set_number(
        &mut settings_value,
        "idle_lease_seconds",
        settings.idle_lease,
    );
    result.insert("settings".to_string(), Value::Object(settings_value));
    let checks_value = checks
        .into_iter()
        .map(|(key, value)| (key, Value::Object(value)))
        .collect::<Map<_, _>>();
    result.insert("checks".to_string(), Value::Object(checks_value));
    result
}

fn command_doctor(json_output: bool) -> i32 {
    let payload = doctor_payload();
    if json_output {
        println!(
            "{}",
            serde_json::to_string_pretty(&payload).unwrap_or_default()
        );
    } else if let Some(checks) = payload.get("checks").and_then(Value::as_object) {
        for (name, check) in checks {
            let check = check.as_object().cloned().unwrap_or_default();
            println!(
                "{}\t{}\t{}",
                value_string(&check, "status"),
                name,
                value_string(&check, "message")
            );
        }
        println!("overall\t{}", value_string(&payload, "overall_status"));
    }
    if value_string(&payload, "overall_status") == "error" {
        1
    } else {
        0
    }
}

fn free_loopback_port() -> io::Result<u16> {
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    Ok(listener.local_addr()?.port())
}

fn wait_for_tcp_endpoint(port: u16, timeout: Duration) -> io::Result<()> {
    let deadline = SystemTime::now() + timeout;
    loop {
        if TcpStream::connect(("127.0.0.1", port)).is_ok() {
            return Ok(());
        }
        if SystemTime::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "codex app-server did not open its loopback port",
            ));
        }
        thread::sleep(Duration::from_millis(50));
    }
}

fn command_codex(args: &[String]) -> i32 {
    let mut codex_args = args.to_vec();
    if codex_args.first().is_some_and(|value| value == "--") {
        codex_args.remove(0);
    }
    if !cfg!(windows) {
        let status = Command::new(codex_binary())
            .args(&codex_args)
            .env(
                "CODEX_THREAD_TITLE_RUNTIME",
                format!("pid-{}", std::process::id()),
            )
            .status();
        return status.ok().and_then(|value| value.code()).unwrap_or(1);
    }
    let port = match free_loopback_port() {
        Ok(value) => value,
        Err(error) => {
            eprintln!("codex-thread-title: unable to reserve a loopback port: {error}");
            return 1;
        }
    };
    let url = format!("ws://127.0.0.1:{port}");
    let mut server = match Command::new(codex_binary())
        .args(["app-server", "--listen", &url])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(error) => {
            eprintln!("codex-thread-title: unable to start codex app-server: {error}");
            return 1;
        }
    };
    if let Err(error) = wait_for_tcp_endpoint(port, Duration::from_secs(15)) {
        let _ = server.kill();
        eprintln!("codex-thread-title: {error}");
        return 1;
    }
    let runtime = format!("{}-{}", std::process::id(), &sha256_hex(&url)[..8]);
    let mut command = Command::new(codex_binary());
    command
        .arg("--remote")
        .arg(&url)
        .args(codex_args)
        .env("CODEX_THREAD_TITLE_SOCKET", &url)
        .env("CODEX_THREAD_TITLE_RUNTIME", runtime);
    let status = command
        .status()
        .ok()
        .and_then(|value| value.code())
        .unwrap_or(1);
    let _ = server.kill();
    let _ = server.wait();
    status
}

fn command_windows(args: &[String]) -> i32 {
    if !cfg!(windows) {
        eprintln!("codex-thread-title: `windows` is only available on native Windows; run `codex` directly on WSL/Linux");
        return 2;
    }
    command_codex(args)
}

fn print_help() {
    println!("codex-thread-title {VERSION} - Codex thread title runtime");
    println!("Usage: codex-thread-title <hook|windows|worker|scheduler|list|current|find|resume|status|refresh|doctor|config>");
    println!("  hook [user-prompt|stop]  consume Codex hook JSON from stdin");
    println!("  windows [codex args]     start Codex with the Windows app-server + --remote path");
    println!(
        "  doctor --json            inspect paths, workspace isolation, app-server, and provider"
    );
    println!("  list/find/resume --all   query all isolated workspaces");
    println!("  scheduler --restart      restart managed schedulers after an upgrade");
    println!("  config ensure-title       add missing spinner/thread/project fields");
}

fn positional_arg(args: &[String]) -> Option<&str> {
    args.iter()
        .skip(1)
        .find(|argument| !argument.starts_with('-'))
        .map(String::as_str)
}

fn main() {
    let args = env::args().skip(1).collect::<Vec<_>>();
    let code = match args.first().map(String::as_str) {
        None => {
            print_help();
            0
        }
        Some("hook") => hook_command(args.get(1).map(String::as_str)),
        Some("windows") => command_windows(&args[1..]),
        Some("launch") => {
            eprintln!("codex-thread-title: `launch` is deprecated; use `windows`");
            command_codex(&args[1..])
        }
        Some("worker") => args
            .get(1)
            .map(|path| worker_command(Path::new(path)))
            .unwrap_or(1),
        Some("scheduler") if args.iter().any(|arg| arg == "--restart") => {
            scheduler_restart_command()
        }
        Some("scheduler") => scheduler_command(args.iter().any(|arg| arg == "--persistent")),
        Some("list") => {
            let limit = args
                .windows(2)
                .find(|pair| pair[0] == "--limit")
                .and_then(|pair| pair[1].parse().ok())
                .unwrap_or(30);
            command_list(limit, args.iter().any(|arg| arg == "--all"))
        }
        Some("current") => command_current(
            positional_arg(&args).unwrap_or(""),
            false,
            args.iter().any(|arg| arg == "--all"),
        ),
        Some("find") => positional_arg(&args)
            .map(|query| command_find(query, args.iter().any(|arg| arg == "--all")))
            .unwrap_or(1),
        Some("resume") => {
            let print_only = args.iter().any(|arg| arg == "--print-only");
            let all = args.iter().any(|arg| arg == "--all");
            positional_arg(&args)
                .map(|query| command_resume(query, print_only, all))
                .unwrap_or(1)
        }
        Some("status") => command_status(
            positional_arg(&args).unwrap_or(""),
            args.iter().any(|arg| arg == "--all"),
        ),
        Some("refresh") => command_refresh(args.get(1).map(String::as_str).unwrap_or("")),
        Some("doctor") => command_doctor(args.iter().any(|arg| arg == "--json")),
        Some("config") => command_config(&args),
        Some("--help") | Some("-h") | Some("help") => {
            print_help();
            0
        }
        Some(other) => {
            eprintln!("codex-thread-title: unknown command {other}");
            print_help();
            2
        }
    };
    std::process::exit(code);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn test_temp_dir(label: &str) -> PathBuf {
        let suffix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock before unix epoch")
            .as_nanos();
        let path = env::temp_dir().join(format!(
            "codex-thread-title-{label}-{}-{suffix}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create test directory");
        path
    }

    #[test]
    fn local_title_keeps_product_names_and_discards_prompt_filler() {
        let title = local_title(
            "请帮我修复 GitNexus MCP 调试问题？后面是无关内容",
            "Codex 会话",
            24,
        );
        assert_eq!(title, "修复 GitNexus MCP 调试问题");
    }

    #[test]
    fn local_title_preserves_a_complete_phrase_over_the_soft_target() {
        let title = local_title(
            "重构 Codex standalone 与 thread title 钩子",
            "Codex 会话",
            24,
        );
        assert_eq!(title, "重构 Codex standalone 与 thread title 钩子");
    }

    #[test]
    fn sanitize_title_preserves_complete_mixed_language_phrase() {
        assert_eq!(
            sanitize_title("实现 Rust Bot 与 Python 行为对齐", "旧标题", MAX_TITLE,),
            "实现 Rust Bot 与 Python 行为对齐"
        );
    }

    #[test]
    fn sanitize_title_rejects_unbounded_output_without_cutting_it() {
        let oversized = "实现一个非常长的标题".repeat(10);
        assert_eq!(sanitize_title(&oversized, "旧标题", MAX_TITLE), "旧标题");
    }

    #[test]
    fn summary_prompt_rules_prioritize_complete_titles() {
        let chinese = summary_prompt_rules(false, MAX_TITLE);
        assert!(chinese.contains("目标长度为24个字符"));
        assert!(chinese.contains("完整性优先"));
        assert!(chinese.contains("不要在字、词或短语中间截断"));

        let english = summary_prompt_rules(true, MAX_TITLE);
        assert!(english.contains("Aim for 24 characters"));
        assert!(english.contains("Never truncate a word or phrase"));
    }

    #[test]
    fn local_title_removes_turn_prefix_and_bootstrap_is_ignored() {
        assert_eq!(
            local_title("第 4 轮：继续完善 standalone daemon", "Codex 会话", 24),
            "继续完善 standalone daemon"
        );
        assert!(is_bootstrap_text("# AGENTS.md instructions\nnoise"));
        assert!(!is_bootstrap_text("修复当前项目"));
    }

    #[test]
    fn dialogue_fingerprint_is_stable() {
        assert_eq!(
            dialogue_fingerprint("用户：修复标题"),
            dialogue_fingerprint("用户：修复标题")
        );
        assert_ne!(
            dialogue_fingerprint("用户：修复标题"),
            dialogue_fingerprint("用户：更新标题")
        );
    }

    #[test]
    fn websocket_mask_is_not_part_of_unmasked_server_frames() {
        let mut frame = vec![0x81_u8, 0x02, b'o', b'k'];
        assert_eq!(frame.drain(..2).collect::<Vec<_>>(), vec![0x81, 0x02]);
        assert_eq!(frame, b"ok");
    }

    fn fake_pane() -> PaneCandidate {
        PaneCandidate {
            id: "%5".to_string(),
            pid: 77,
            start_time: "pane-start".to_string(),
            tty: "/dev/pts/5".to_string(),
            cwd: PathBuf::from("/workspace"),
            title: "codex".to_string(),
        }
    }

    fn fake_codex_at(
        pid: u32,
        start_time: &str,
        cwd: &str,
        argv: Vec<String>,
        ancestors: Vec<u32>,
    ) -> ProcessCandidate {
        ProcessCandidate {
            pid,
            start_time: start_time.to_string(),
            tty: "/dev/pts/5".to_string(),
            cwd: PathBuf::from(cwd),
            argv,
            ancestors,
        }
    }

    fn fake_codex(pid: u32, start_time: &str, ancestors: Vec<u32>) -> ProcessCandidate {
        fake_codex_at(
            pid,
            start_time,
            "/workspace",
            vec!["/usr/bin/codex".to_string()],
            ancestors,
        )
    }

    #[test]
    fn pane_lineage_replaces_a_transient_hook_pid_with_codex() {
        let pane = fake_pane();
        let owner = select_runtime_owner(
            "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
            Path::new("/workspace"),
            Some(pane.clone()),
            std::slice::from_ref(&pane),
            &[fake_codex(123, "codex-start", vec![123, 77])],
        )
        .expect("pane lineage should identify Codex");
        assert_eq!(owner.process.pid, 123);
        assert_eq!(owner.pane, Some(pane));
    }

    #[test]
    fn pane_lineage_remains_authoritative_across_cwd_changes() {
        let pane = fake_pane();
        let owner = select_runtime_owner(
            "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
            Path::new("/workspace"),
            Some(pane.clone()),
            std::slice::from_ref(&pane),
            &[fake_codex_at(
                123,
                "codex-start",
                "/other-worktree",
                vec!["/usr/bin/codex".to_string()],
                vec![123, 77],
            )],
        )
        .expect("pane lineage should survive a cwd mismatch");
        assert_eq!(owner.process.pid, 123);
        assert_eq!(owner.process.cwd, PathBuf::from("/other-worktree"));
        assert_eq!(owner.pane, Some(pane));
    }

    #[test]
    fn session_hint_finds_codex_across_cwd_changes_without_a_pane() {
        let session = "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa";
        let owner = select_runtime_owner(
            session,
            Path::new("/workspace"),
            None,
            &[],
            &[fake_codex_at(
                123,
                "codex-start",
                "/other-worktree",
                vec!["/usr/bin/codex".to_string(), session.to_string()],
                vec![123],
            )],
        )
        .expect("session hint should survive a cwd mismatch");
        assert_eq!(owner.process.pid, 123);
        assert!(owner.pane.is_none());
    }

    #[test]
    fn pane_and_codex_start_time_mismatch_rejects_pid_reuse() {
        let owner = OwnerCandidate {
            process: fake_codex(123, "codex-new", vec![123, 77]),
            pane: Some(fake_pane()),
        };
        let mut state = Object::new();
        set_number(&mut state, "owner_pid", 123.0);
        set_string(&mut state, "owner_pid_start_time", "codex-old");
        set_string(&mut state, "tmux_pane_id", "%5");
        set_number(&mut state, "tmux_pane_pid", 77.0);
        set_string(&mut state, "tmux_pane_pid_start_time", "pane-start");
        assert!(!owner_candidate_matches_state(&owner, &state));

        set_string(&mut state, "owner_pid_start_time", "codex-new");
        set_string(&mut state, "tmux_pane_pid_start_time", "pane-reused");
        assert!(!owner_candidate_matches_state(&owner, &state));
    }

    #[test]
    fn no_tmux_fallback_selects_the_unique_codex_by_cwd() {
        let owner = select_runtime_owner(
            "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
            Path::new("/workspace"),
            None,
            &[],
            &[fake_codex(123, "codex-start", vec![123])],
        )
        .expect("cwd fallback should identify Codex");
        assert_eq!(owner.process.pid, 123);
        assert!(owner.pane.is_none());
    }

    fn test_settings() -> Settings {
        Settings {
            language: "zh-CN".to_string(),
            summary_mode: "local".to_string(),
            provider: String::new(),
            model: SUMMARY_MODEL.to_string(),
            reasoning_effort: SUMMARY_REASONING.to_string(),
            api_base: String::new(),
            api_key_env: String::new(),
            summary_interval: SUMMARY_INTERVAL,
            idle_lease: IDLE_LEASE,
            scheduler_poll: SCHEDULER_POLL,
            request_timeout: 60,
            max_title_length: MAX_TITLE,
            retention: RETENTION,
        }
    }

    fn write_test_state(ws: &Workspace, session: &str, title: &str, updated_at: &str) {
        let mut state = Object::new();
        set_string(&mut state, "session_id", session);
        set_string(&mut state, "title", title);
        set_string(&mut state, "updated_at", updated_at);
        set_string(&mut state, "workspace_key", &ws.key);
        set_bool(&mut state, "root_initialized", true);
        ensure_state_fields(&mut state);
        atomic_write(&ws.state_path(session), &Value::Object(state)).expect("write test state");
    }

    #[test]
    fn commented_tui_header_is_recognized_without_a_duplicate_table() {
        assert_eq!(toml_section_name("[tui] # terminal settings"), Some("tui"));
        assert_eq!(
            toml_section_name("[tui.terminal] # nested"),
            Some("tui.terminal")
        );
        assert_eq!(toml_section_name("# [tui]"), None);
    }

    #[cfg(unix)]
    #[test]
    fn atomic_state_writes_remain_private() {
        use std::os::unix::fs::PermissionsExt;

        let root = test_temp_dir("private-state");
        let path = root.join("state.json");
        atomic_write(&path, &json!({"private": true})).expect("write private state");
        let mode = fs::metadata(&path)
            .expect("state metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
        fs::remove_dir_all(root).expect("remove test directory");
    }

    #[test]
    fn resolve_entry_matches_an_exact_title_before_latest_state() {
        let root = test_temp_dir("title-selector");
        let ws = Workspace::from_root_key(&root, "workspace");
        let old = "11111111-1111-1111-1111-111111111111";
        let latest = "22222222-2222-2222-2222-222222222222";
        write_test_state(&ws, old, "旧标题", "2026-01-01T00:00:00Z");
        write_test_state(&ws, latest, "新标题", "2026-01-02T00:00:00Z");

        let entry = resolve_entry(&ws, "旧标题").expect("title should resolve");
        assert_eq!(value_string(&entry, "session_id"), old);
        assert!(resolve_entry(&ws, "不存在").is_none());
        fs::remove_dir_all(root).expect("remove test directory");
    }

    #[test]
    fn permanent_summary_failure_blocks_the_current_generation() {
        let root = test_temp_dir("permanent-failure");
        let ws = Workspace::from_root_key(&root, "workspace");
        let session = "33333333-3333-3333-3333-333333333333";
        let now = now_epoch();
        let mut state = Object::new();
        set_string(&mut state, "session_id", session);
        set_string(&mut state, "workspace_key", &ws.key);
        set_bool(&mut state, "root_initialized", true);
        set_bool(&mut state, "active_turn", true);
        set_number(&mut state, "content_generation", 4.0);
        set_number(&mut state, "first_summary_queued_at", now);
        ensure_state_fields(&mut state);
        atomic_write(&ws.state_path(session), &Value::Object(state)).expect("write state");
        let mut job = Object::new();
        set_string(&mut job, "kind", "first-summary");
        set_string(&mut job, "session_id", session);
        set_number(&mut job, "claimed_at", now);

        release_claim(&ws, &job, "api-400");
        let state = load_state(&ws, session);
        assert_eq!(value_i64(&state, "summary_blocked_generation"), 4);
        assert_eq!(value_string(&state, "summary_blocked_reason"), "api-400");
        assert_eq!(parse_epoch(state.get("first_summary_retry_after")), 0.0);
        assert!(claim_state_job(&ws, session, now + RETRY_SECONDS * 10.0)
            .expect("claim state")
            .is_none());
        fs::remove_dir_all(root).expect("remove test directory");
    }

    #[test]
    fn stale_owner_recovery_allows_a_due_periodic_job() {
        let root = test_temp_dir("stale-owner-recovery");
        let ws = Workspace::from_root_key(&root, "workspace");
        let session = "55555555-5555-5555-5555-555555555555";
        let now = now_epoch();
        let owner = OwnerCandidate {
            process: fake_codex(123, "codex-current", vec![123, 77]),
            pane: Some(fake_pane()),
        };
        let mut state = Object::new();
        set_string(&mut state, "session_id", session);
        set_string(&mut state, "workspace_key", &ws.key);
        set_string(&mut state, "cwd", "/workspace");
        set_bool(&mut state, "root_initialized", true);
        set_bool(&mut state, "active_turn", true);
        set_string(&mut state, "first_user_prompt", "继续更新标题");
        set_number(&mut state, "content_generation", 2.0);
        set_number(&mut state, "first_summary_at", now - SUMMARY_INTERVAL - 1.0);
        set_number(&mut state, "last_summary_at", 0.0);
        set_number(&mut state, "owner_pid", 999.0);
        set_string(&mut state, "owner_pid_start_time", "hook-start");
        set_string(&mut state, "tmux_pane_id", "%5");
        set_number(&mut state, "tmux_pane_pid", 77.0);
        set_string(&mut state, "tmux_pane_pid_start_time", "pane-start");
        ensure_state_fields(&mut state);
        atomic_write(&ws.state_path(session), &Value::Object(state)).expect("write state");

        let resolver_owner = owner.clone();
        let resolver = move |_: &Object| Some(resolver_owner.clone());
        let alive = |value: &Object| owner_candidate_matches_state(&owner, value);
        let job = claim_state_job_with_hooks(&ws, session, now, &resolver, &alive)
            .expect("claim state")
            .expect("periodic job should be created");
        assert_eq!(value_string(&job, "kind"), "periodic-summary");
        let state = load_state(&ws, session);
        assert_eq!(value_i64(&state, "owner_pid"), 123);
        assert_eq!(
            value_string(&state, "owner_pid_start_time"),
            "codex-current"
        );
        assert_eq!(value_string(&state, "tmux_pane_id"), "%5");
        assert_eq!(
            value_string(
                job.get("owner")
                    .and_then(Value::as_object)
                    .unwrap_or(&Object::new()),
                "owner_pid_start_time"
            ),
            "codex-current"
        );

        assert!(
            claim_state_job_with_hooks(&ws, session, now + 1.0, &resolver, &alive,)
                .expect("repeat claim state")
                .is_none()
        );
        fs::remove_dir_all(root).expect("remove test directory");
    }

    #[test]
    fn owner_snapshot_prevents_a_stale_worker_overwrite() {
        let owner = OwnerCandidate {
            process: fake_codex(123, "codex-new", vec![123, 77]),
            pane: Some(fake_pane()),
        };
        let mut state = Object::new();
        set_string(
            &mut state,
            "session_id",
            "77777777-7777-7777-7777-777777777777",
        );
        set_bool(&mut state, "root_initialized", true);
        set_bool(&mut state, "active_turn", true);
        set_number(&mut state, "content_generation", 3.0);
        set_number(&mut state, "summary_queued_at", 10.0);
        set_number(&mut state, "owner_pid", 123.0);
        set_string(&mut state, "owner_pid_start_time", "codex-old");
        set_string(&mut state, "tmux_pane_id", "%5");
        set_number(&mut state, "tmux_pane_pid", 77.0);
        set_string(&mut state, "tmux_pane_pid_start_time", "pane-start");
        ensure_state_fields(&mut state);
        let mut job = Object::new();
        set_string(&mut job, "kind", "periodic-summary");
        set_string(
            &mut job,
            "session_id",
            "77777777-7777-7777-7777-777777777777",
        );
        set_number(&mut job, "content_generation", 3.0);
        set_number(&mut job, "claimed_at", 10.0);
        let mut job_owner = Object::new();
        set_number(&mut job_owner, "owner_pid", 123.0);
        set_string(&mut job_owner, "owner_pid_start_time", "codex-old");
        set_string(&mut job_owner, "tmux_pane_id", "%5");
        set_number(&mut job_owner, "tmux_pane_pid", 77.0);
        set_string(&mut job_owner, "tmux_pane_pid_start_time", "pane-start");
        job.insert("owner".to_string(), Value::Object(job_owner));
        assert!(job_is_current(&mut state, &job));

        apply_owner_candidate(&mut state, &owner);
        assert!(!job_is_current(&mut state, &job));
    }

    #[test]
    fn stop_or_new_generation_invalidates_a_claim_before_worker_side_effects() {
        let mut state = Object::new();
        set_string(
            &mut state,
            "session_id",
            "66666666-6666-6666-6666-666666666666",
        );
        set_bool(&mut state, "root_initialized", true);
        set_bool(&mut state, "active_turn", true);
        set_number(&mut state, "content_generation", 8.0);
        set_number(&mut state, "summary_queued_at", 10.0);
        ensure_state_fields(&mut state);
        let mut job = Object::new();
        set_string(&mut job, "kind", "periodic-summary");
        set_string(
            &mut job,
            "session_id",
            "66666666-6666-6666-6666-666666666666",
        );
        set_number(&mut job, "content_generation", 8.0);
        set_number(&mut job, "claimed_at", 10.0);
        assert!(job_is_current(&mut state, &job));

        set_bool(&mut state, "active_turn", false);
        assert!(!job_is_current(&mut state, &job));
        set_bool(&mut state, "active_turn", true);
        set_number(&mut state, "content_generation", 9.0);
        assert!(!job_is_current(&mut state, &job));
    }

    #[test]
    fn abandoned_turn_is_closed_after_an_unavailable_owner_idle_lease() {
        let root = test_temp_dir("abandoned-turn");
        let ws = Workspace::from_root_key(&root, "workspace");
        let session = "44444444-4444-4444-4444-444444444444";
        let mut state = Object::new();
        set_string(&mut state, "session_id", session);
        set_string(&mut state, "workspace_key", &ws.key);
        set_bool(&mut state, "root_initialized", true);
        set_bool(&mut state, "active_turn", true);
        set_number(&mut state, "owner_pid", u32::MAX as f64);
        set_number(
            &mut state,
            "last_activity_at",
            now_epoch() - IDLE_LEASE - 1.0,
        );
        set_number(&mut state, "first_summary_queued_at", now_epoch());
        ensure_state_fields(&mut state);
        atomic_write(&ws.state_path(session), &Value::Object(state)).expect("write state");

        let owner_alive = |_state: &Object| false;
        let pane_alive = |_state: &Object| false;
        let recover_owner = |_state: &mut Object| false;
        assert!(expire_abandoned_turn_with_hooks(
            &ws,
            session,
            now_epoch(),
            &test_settings(),
            &owner_alive,
            &pane_alive,
            &recover_owner,
        )
        .expect("expire turn"));
        let state = load_state(&ws, session);
        assert!(!value_bool(&state, "active_turn"));
        assert_eq!(value_string(&state, "inactive_reason"), "owner-unavailable");
        assert_eq!(parse_epoch(state.get("first_summary_queued_at")), 0.0);
        fs::remove_dir_all(root).expect("remove test directory");
    }

    #[test]
    fn unresolved_owner_does_not_abandon_a_live_pane() {
        let root = test_temp_dir("live-pane-owner-unavailable");
        let ws = Workspace::from_root_key(&root, "workspace");
        let session = "88888888-8888-8888-8888-888888888888";
        let mut state = Object::new();
        set_string(&mut state, "session_id", session);
        set_string(&mut state, "workspace_key", &ws.key);
        set_bool(&mut state, "root_initialized", true);
        set_bool(&mut state, "active_turn", true);
        set_number(&mut state, "owner_pid", u32::MAX as f64);
        set_string(&mut state, "tmux_pane_id", "%5");
        set_number(&mut state, "tmux_pane_pid", 77.0);
        set_string(&mut state, "tmux_pane_pid_start_time", "pane-start");
        set_number(
            &mut state,
            "last_activity_at",
            now_epoch() - IDLE_LEASE - 1.0,
        );
        ensure_state_fields(&mut state);
        atomic_write(&ws.state_path(session), &Value::Object(state)).expect("write state");

        let owner_alive = |_state: &Object| false;
        let pane_alive = |_state: &Object| true;
        let recover_owner = |_state: &mut Object| false;
        assert!(!expire_abandoned_turn_with_hooks(
            &ws,
            session,
            now_epoch(),
            &test_settings(),
            &owner_alive,
            &pane_alive,
            &recover_owner,
        )
        .expect("keep live pane turn"));
        assert!(value_bool(&load_state(&ws, session), "active_turn"));
        fs::remove_dir_all(root).expect("remove test directory");
    }

    #[test]
    fn scheduler_running_at_accepts_a_live_owner_in_an_alternate_root() {
        let root = test_temp_dir("scheduler-live");
        let lock = root.join("scheduler.lock.d");
        fs::create_dir_all(&lock).expect("create scheduler lock");
        fs::write(
            lock.join("owner"),
            format!("{}\n{}\n", std::process::id(), now_epoch()),
        )
        .expect("write scheduler owner");

        assert!(scheduler_running_at(&root));
        assert!(lock.exists());
        fs::remove_dir_all(root).expect("remove test directory");
    }

    #[test]
    fn scheduler_running_at_reclaims_a_dead_owner() {
        let root = test_temp_dir("scheduler-stale");
        let lock = root.join("scheduler.lock.d");
        fs::create_dir_all(&lock).expect("create scheduler lock");
        fs::write(
            lock.join("owner"),
            format!("{}\n{}\n", u32::MAX, now_epoch()),
        )
        .expect("write stale owner");

        assert!(!scheduler_running_at(&root));
        assert!(!lock.exists());
        fs::remove_dir_all(root).expect("remove test directory");
    }
}
