//! Read-only discovery of Claude sessions across Claude Desktop metadata,
//! ClawKit's own headless session store, `~/.claude/projects/*.jsonl` transcripts,
//! and `~/.claude/sessions/*.json` live processes.
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
};

#[derive(Clone, Debug)]
pub struct Paths {
    pub claude_home: PathBuf,
    pub app_data: Option<PathBuf>,
    pub registry: PathBuf,
    pub cli_override: Option<PathBuf>,
}

impl Paths {
    pub fn detect(storage: &Path) -> Self {
        let home = home_dir();
        let claude_home = std::env::var_os("CLAUDE_CONFIG_DIR")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .unwrap_or_else(|| home.join(".claude"));
        let app_data = select_app_data(&app_candidates(&home));
        Self {
            claude_home,
            app_data,
            registry: storage.join("claude-sessions.json"),
            cli_override: std::env::var_os("CLAWKIT_CLAUDE_CLI").map(PathBuf::from),
        }
    }
}

pub(super) fn select_app_data(candidates: &[PathBuf]) -> Option<PathBuf> {
    let mut existing: Vec<(usize, std::time::SystemTime, &PathBuf)> = candidates
        .iter()
        .enumerate()
        .filter(|(_, p)| p.join("claude-code-sessions").is_dir())
        .map(|(idx, p)| (idx, app_data_mtime(p), p))
        .collect();
    if existing.is_empty() {
        return None;
    }
    // Prefer the most recently active profile (e.g. Claude vs Claude-3p); break ties by candidate order.
    existing.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    Some(existing[0].2.clone())
}

fn app_data_mtime(dir: &Path) -> std::time::SystemTime {
    let mut latest = std::time::UNIX_EPOCH;
    for rel in ["claude_desktop_config.json", "claude-code-sessions"] {
        if let Ok(mtime) = fs::metadata(dir.join(rel)).and_then(|m| m.modified()) {
            latest = latest.max(mtime);
        }
    }
    if let Ok(accounts) = fs::read_dir(dir.join("claude-code-sessions")) {
        for account in accounts.flatten() {
            if let Ok(mtime) = account.metadata().and_then(|m| m.modified()) {
                latest = latest.max(mtime);
            }
            if let Ok(orgs) = fs::read_dir(account.path()) {
                for org in orgs.flatten() {
                    if let Ok(mtime) = org.metadata().and_then(|m| m.modified()) {
                        latest = latest.max(mtime);
                    }
                }
            }
        }
    }
    latest
}

fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_default()
}

fn app_candidates(home: &Path) -> Vec<PathBuf> {
    let base = if cfg!(target_os = "macos") {
        home.join("Library/Application Support")
    } else if cfg!(windows) {
        std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join("AppData/Roaming"))
    } else {
        home.join(".config")
    };
    vec![base.join("Claude-3p"), base.join("Claude")]
}

#[derive(Clone, Debug)]
pub struct Live {
    pub pid: i64,
    pub status: String,
    /// Cross-session inbox socket of a live Claude process (silent UDS IPC, no UI).
    pub socket: Option<PathBuf>,
    pub updated_at: u64,
}

#[derive(Clone, Debug)]
pub struct Session {
    pub id: String,
    pub cli_id: String,
    pub cwd: String,
    pub title: String,
    pub created_at: u64,
    pub activity_at: u64,
    pub archived: bool,
    pub model: Option<String>,
    pub permission_mode: Option<String>,
    pub cli_version: Option<String>,
    pub transcript: Option<PathBuf>,
    pub message_at: u64,
    pub live: Option<Live>,
    /// Session that opened this one (desktop nests it there), unless detached.
    pub started_by: Option<String>,
    pub forked_from: Option<String>,
    /// `fork` for a user fork, `side` for a side session.
    pub lineage: Option<&'static str>,
    pub turn_ended_at: u64,
    pub focused_at: u64,
    pub waiting: bool,
    pub group_id: Option<String>,
}

impl Session {
    /// Desktop metadata is not touched by phone turns; the transcript is.
    /// Live busy/waiting processes also advance activity before the next message flushes.
    pub fn updated_at(&self) -> u64 {
        let live_active_at = self
            .live
            .as_ref()
            .filter(|l| matches!(l.status.as_str(), "busy" | "waiting"))
            .map_or(0, |l| l.updated_at);
        self.activity_at.max(self.message_at).max(live_active_at)
    }
}

pub fn is_uuid(value: &str) -> bool {
    value.len() == 36 && uuid::Uuid::parse_str(value).is_ok()
}

pub fn encode_project(cwd: &str) -> String {
    cwd.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

pub fn find_transcript(paths: &Paths, cli_id: &str, cwd: &str) -> Option<PathBuf> {
    find_transcript_with(paths, cli_id, cwd, None)
}

fn find_transcript_with(
    paths: &Paths,
    cli_id: &str,
    cwd: &str,
    lookup: Option<&HashMap<String, Option<PathBuf>>>,
) -> Option<PathBuf> {
    if !is_uuid(cli_id) {
        return None;
    }
    let projects = paths.claude_home.join("projects");
    let name = format!("{cli_id}.jsonl");
    if !cwd.is_empty() {
        let direct = projects.join(encode_project(cwd)).join(&name);
        if direct.is_file() {
            return Some(direct);
        }
    }
    if let Some(table) = lookup {
        if let Some(entry) = table.get(cli_id) {
            if let Some(path) = entry.as_ref().filter(|p| p.is_file()) {
                return Some(path.clone());
            }
            if !cwd.is_empty() {
                if let Ok(real) = fs::canonicalize(cwd) {
                    let path = projects.join(encode_project(&real.to_string_lossy())).join(&name);
                    if path.is_file() {
                        return Some(path);
                    }
                }
            }
            return None;
        }
        return None;
    }
    if !cwd.is_empty() {
        if let Ok(real) = fs::canonicalize(cwd) {
            let path = projects.join(encode_project(&real.to_string_lossy())).join(&name);
            if path.is_file() {
                return Some(path);
            }
        }
    }
    super::transcript_cache::lookup_unique(&projects, cli_id)
}

#[cfg(unix)]
fn pid_alive(pid: i64) -> bool {
    if pid <= 1 || pid > i32::MAX as i64 {
        return false;
    }
    let alive = unsafe { libc::kill(pid as i32, 0) == 0 };
    alive || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(not(unix))]
fn pid_alive(pid: i64) -> bool {
    pid > 0
}

fn live_record(record: &Value) -> Option<(&str, Live)> {
    let pid = record["pid"].as_i64()?;
    let id = record["sessionId"].as_str()?;
    // Parked `--await-claim`/`--await-initialize` spares expose a UDS socket that
    // only records `queue-operation: enqueue` without running a turn loop.
    if record["spare"] == true || !pid_alive(pid) {
        return None;
    }
    Some((
        id,
        Live {
            pid,
            status: record["status"].as_str().unwrap_or("unknown").into(),
            socket: record["messagingSocketPath"]
                .as_str()
                .map(PathBuf::from)
                .filter(|p| p.is_absolute()),
            updated_at: record["updatedAt"].as_u64().unwrap_or(0),
        },
    ))
}

fn live_rank(process: &Live) -> (bool, u64, i64) {
    (
        process.socket.as_deref().is_some_and(Path::exists),
        process.updated_at,
        process.pid,
    )
}

/// CLI session id -> process currently attached to it (desktop or terminal).
pub fn live_processes(paths: &Paths) -> HashMap<String, Live> {
    let mut live: HashMap<String, Live> = HashMap::new();
    let Ok(entries) = fs::read_dir(paths.claude_home.join("sessions")) else { return live };
    for path in entries.flatten().map(|e| e.path()) {
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Some(record) = fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        else {
            continue;
        };
        if let Some((id, process)) = live_record(&record) {
            let replace = live.get(id).is_none_or(|cur| live_rank(&process) > live_rank(cur));
            if replace {
                live.insert(id.to_owned(), process);
            }
        }
    }
    live
}

fn waiting_entries(paths: &Paths) -> Vec<String> {
    let Some(base) = paths.app_data.as_ref().map(|p| p.join("claude-code-sessions")) else {
        return vec![];
    };
    let mut names = Vec::new();
    for account in fs::read_dir(base).into_iter().flatten().flatten() {
        for org in fs::read_dir(account.path()).into_iter().flatten().flatten() {
            for entry in fs::read_dir(org.path().join("waiting-input"))
                .into_iter()
                .flatten()
                .flatten()
            {
                names.push(entry.file_name().to_string_lossy().into_owned());
            }
        }
    }
    names
}

fn desktop_records(paths: &Paths) -> Vec<std::sync::Arc<Value>> {
    let Some(base) = paths.app_data.as_ref().map(|p| p.join("claude-code-sessions")) else {
        return vec![];
    };
    let mut records = Vec::new();
    for account in fs::read_dir(base).into_iter().flatten().flatten() {
        for org in fs::read_dir(account.path()).into_iter().flatten().flatten() {
            for file in fs::read_dir(org.path()).into_iter().flatten().flatten() {
                let name = file.file_name().to_string_lossy().into_owned();
                if !(name.starts_with("local_") && name.ends_with(".json")) {
                    continue;
                }
                if let Some(v) = crate::file_cache::json(&file.path(), 2 * 1024 * 1024) {
                    records.push(v);
                }
            }
        }
    }
    records
}

fn desktop_record_by_name(paths: &Paths, filename: &str) -> Option<std::sync::Arc<Value>> {
    let base = paths.app_data.as_ref()?.join("claude-code-sessions");
    for account in fs::read_dir(base).into_iter().flatten().flatten() {
        for org in fs::read_dir(account.path()).into_iter().flatten().flatten() {
            let candidate = org.path().join(filename);
            if let Some(v) = crate::file_cache::json(&candidate, 2 * 1024 * 1024) {
                return Some(v);
            }
        }
    }
    None
}

pub fn has_desktop_record(paths: &Paths, cli_id: &str) -> bool {
    is_uuid(cli_id) && desktop_record_by_name(paths, &format!("local_{cli_id}.json")).is_some()
}

pub fn desktop_record_title(paths: &Paths, cli_id: &str) -> Option<String> {
    if !is_uuid(cli_id) {
        return None;
    }
    let rec = desktop_record_by_name(paths, &format!("local_{cli_id}.json"))?;
    rec["title"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn session_from_opts(
    paths: &Paths,
    raw: &Value,
    live: &HashMap<String, Live>,
    lookup: Option<&HashMap<String, Option<PathBuf>>>,
    resolve_transcript: bool,
) -> Option<Session> {
    let cli_id = raw["cliSessionId"].as_str().filter(|v| is_uuid(v))?.to_string();
    let id = raw["sessionId"].as_str()?.to_string();
    let cwd = raw["cwd"]
        .as_str()
        .or(raw["originCwd"].as_str())
        .unwrap_or("")
        .to_string();
    let archived = raw["isArchived"] == true;
    let transcript = if resolve_transcript {
        find_transcript_with(paths, &cli_id, &cwd, lookup)
    } else {
        None
    };
    let message_at = if resolve_transcript {
        transcript
            .as_deref()
            .map(super::activity::last_message_ms)
            .unwrap_or(0)
    } else {
        0
    };
    let spawn = &raw["spawnedFrom"];
    let id_of = |v: &Value| v.as_str().filter(|s| s.starts_with("local_")).map(String::from);
    Some(Session {
        message_at,
        transcript,
        started_by: if raw["lineageDetached"] == true {
            None
        } else {
            id_of(&spawn["sessionId"])
        },
        forked_from: id_of(&raw["forkedFromSessionId"]),
        lineage: if spawn["userFork"] == true || raw["forkedFromSessionId"].is_string() {
            Some("fork")
        } else if spawn["sideSession"] == true {
            Some("side")
        } else {
            None
        },
        live: live.get(&cli_id).cloned(),
        title: raw["title"].as_str().unwrap_or("").into(),
        created_at: raw["createdAt"].as_u64().unwrap_or(0),
        activity_at: raw["lastActivityAt"].as_u64().unwrap_or(0),
        archived,
        model: raw["model"].as_str().map(Into::into),
        permission_mode: raw["permissionMode"].as_str().map(Into::into),
        cli_version: raw["cliBinaryPin"]["version"].as_str().map(Into::into),
        turn_ended_at: raw["lastTurnEdgeAt"].as_u64().unwrap_or(0),
        focused_at: raw["lastFocusedAt"].as_u64().unwrap_or(0),
        waiting: false,
        group_id: raw["groupId"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(Into::into),
        id,
        cli_id,
        cwd,
    })
}

fn session_from(paths: &Paths, raw: &Value, live: &HashMap<String, Live>) -> Option<Session> {
    session_from_opts(paths, raw, live, None, true)
}

pub fn sessions(paths: &Paths, include_archived: bool) -> Vec<Session> {
    let mut all = sessions_with_archived_meta(paths, include_archived);
    if !include_archived {
        all.retain(|s| !s.archived);
    }
    all
}

/// Unified read-only scan merging Claude Desktop sessions and ClawKit phone-created sessions.
pub fn sessions_with_archived_meta(paths: &Paths, resolve_archived: bool) -> Vec<Session> {
    let live = live_processes(paths);
    let lookup = super::transcript_cache::snapshot(&paths.claude_home.join("projects"));
    let stored = super::store::list(paths);
    let stored_groups: HashMap<String, String> = stored
        .iter()
        .filter_map(|e| Some((e.cli_session_id.clone(), e.group_id.clone()?)))
        .collect();
    let mut list: Vec<Session> = desktop_records(paths)
        .iter()
        .filter_map(|r| {
            let resolve_tx = resolve_archived || r["isArchived"] != true;
            let mut session = session_from_opts(paths, r, &live, Some(&lookup), resolve_tx)?;
            if session.group_id.is_none() {
                session.group_id = stored_groups.get(&session.cli_id).cloned();
            }
            Some(session)
        })
        .collect();
    let known: HashSet<String> = list.iter().map(|s| s.cli_id.clone()).collect();
    for entry in stored {
        if !entry.accepted || known.contains(&entry.cli_session_id) {
            continue;
        }
        let raw = super::store::session_to_raw(&entry);
        let fresh = crate::now_ms().saturating_sub(entry.created_at) < 10 * 60 * 1000;
        if let Some(session) = session_from_opts(paths, &raw, &live, Some(&lookup), true)
            .filter(|s| s.transcript.is_some() || fresh)
        {
            list.push(session);
        }
    }
    let waiting = waiting_entries(paths);
    for session in &mut list {
        let uuid = session.id.trim_start_matches("local_");
        session.waiting = waiting.iter().any(|name| name.contains(uuid));
    }
    list.sort_by(|a, b| b.updated_at().cmp(&a.updated_at()).then_with(|| a.id.cmp(&b.id)));
    list
}

pub fn resolve(paths: &Paths, id: &str) -> Result<Session, String> {
    let cli_uuid = id
        .strip_prefix("local_")
        .or_else(|| id.strip_prefix("cli:"))
        .or_else(|| is_uuid(id).then_some(id))
        .filter(|u| is_uuid(u))
        .ok_or_else(|| "Claude 会话 ID 无效".to_string())?;
    let live = live_processes(paths);
    let waiting = waiting_entries(paths);
    let finish = |mut session: Session| {
        let uuid = session.id.trim_start_matches("local_");
        session.waiting = waiting.iter().any(|name| name.contains(uuid));
        session
    };
    let attach_stored_group = |mut session: Session| -> Session {
        if session.group_id.is_none() {
            session.group_id = super::store::find(paths, &session.cli_id)
                .ok()
                .flatten()
                .and_then(|e| e.group_id);
        }
        session
    };
    if id.starts_with("local_") {
        if let Some(raw) = desktop_record_by_name(paths, &format!("{id}.json")) {
            if raw["sessionId"].as_str() == Some(id) {
                if let Some(session) = session_from(paths, &raw, &live) {
                    return Ok(finish(attach_stored_group(session)));
                }
            }
        }
    } else {
        if let Some(raw) = desktop_record_by_name(paths, &format!("local_{cli_uuid}.json")) {
            if raw["cliSessionId"].as_str() == Some(cli_uuid) {
                if let Some(session) = session_from(paths, &raw, &live) {
                    return Ok(finish(attach_stored_group(session)));
                }
            }
        }
        if let Ok(Some(entry)) = super::store::find(paths, cli_uuid) {
            let raw = super::store::session_to_raw(&entry);
            let fresh = crate::now_ms().saturating_sub(entry.created_at) < 10 * 60 * 1000;
            if let Some(session) =
                session_from(paths, &raw, &live).filter(|s| s.transcript.is_some() || fresh)
            {
                return Ok(finish(session));
            }
        }
    }
    sessions(paths, true)
        .into_iter()
        .find(|s| s.id == id || s.cli_id == cli_uuid)
        .ok_or_else(|| "电脑上找不到这个 Claude 会话".into())
}
