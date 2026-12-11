//! Where the Claude desktop app keeps its Code sessions, and which of them a
//! CLI process is currently writing. Everything here is read from disk.
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
};

#[cfg(unix)]
use std::io;

#[cfg(not(unix))]
const MAX_REGISTRY: usize = 200;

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
        std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_else(|| home.join("AppData/Roaming"))
    } else {
        home.join(".config")
    };
    vec![base.join("Claude-3p"), base.join("Claude")]
}

#[derive(Clone, Debug)]
pub struct Live {
    pub pid: i64,
    pub host: Option<String>,
    pub status: String,
    /// Cross-session inbox of that process; phone messages are delivered here.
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
    cwd.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect()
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
            // Duplicate across multiple project dirs: try canonicalized cwd to disambiguate.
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
    if !pid_alive(pid) {
        return None;
    }
    Some((id, Live {
        pid,
        host: record["hostSessionId"].as_str().map(str::to_owned),
        status: record["status"].as_str().unwrap_or("unknown").into(),
        socket: record["messagingSocketPath"].as_str().map(PathBuf::from).filter(|p| p.is_absolute()),
        updated_at: record["updatedAt"].as_u64().unwrap_or(0),
    }))
}

fn live_rank(process: &Live) -> (bool, u64, i64) {
    (process.socket.as_deref().is_some_and(Path::exists), process.updated_at, process.pid)
}

/// CLI session id -> process currently attached to it (desktop or terminal).
pub fn live_processes(paths: &Paths) -> HashMap<String, Live> {
    let mut live: HashMap<String, Live> = HashMap::new();
    let Ok(entries) = fs::read_dir(paths.claude_home.join("sessions")) else { return live };
    for path in entries.flatten().map(|e| e.path()) {
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Some(record) = fs::read(&path).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()) else { continue };
        if let Some((id, process)) = live_record(&record) {
            let replace = live.get(id).is_none_or(|cur| live_rank(&process) > live_rank(cur));
            if replace {
                live.insert(id.to_owned(), process);
            }
        }
    }
    live
}

#[cfg(unix)]
fn read_optional_record(path: &Path) -> io::Result<Option<Value>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

// Delivery decisions need to distinguish a missing writer from unreadable
// state and competing live processes. Listing sessions is best effort.
#[cfg(unix)]
pub(super) fn creation_writer(paths: &Paths, sid: &str) -> Result<Option<Live>, String> {
    let unreadable = "无法核实 Claude 写入进程，首条消息尚未发送";
    let entries = match fs::read_dir(paths.claude_home.join("sessions")) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(unreadable.into()),
    };
    let mut writer = None;
    for entry in entries {
        let path = entry.map_err(|_| unreadable)?.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Some(record) = read_optional_record(&path).map_err(|_| unreadable)? else { continue };
        if record["sessionId"].as_str() != Some(sid) {
            continue;
        }
        record["pid"].as_i64().filter(|p| *p > 1).ok_or(unreadable)?;
        let Some((_, process)) = live_record(&record) else { continue };
        if writer.replace(process).is_some() {
            return Err("多个 Claude 进程正在写入同一会话，首条消息尚未发送".into());
        }
    }
    Ok(writer)
}

#[cfg(unix)]
fn subdirectories(path: &Path) -> io::Result<Vec<PathBuf>> {
    let mut dirs = Vec::new();
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            dirs.push(entry.path());
        }
    }
    Ok(dirs)
}

/// A resume-link import uses local_<CLI UUID>. Read that exact native record
/// across account/org directories without opening other sessions' transcripts.
#[cfg(unix)]
pub(super) fn imported_session(paths: &Paths, sid: &str) -> Result<Option<Session>, String> {
    if !is_uuid(sid) { return Err("Claude 会话 ID 无效".into()); }
    let id = format!("local_{sid}");
    let name = format!("{id}.json");
    let base = paths.app_data.as_ref().ok_or("找不到 Claude 桌面数据")?.join("claude-code-sessions");
    let unreadable = "无法核实 Claude 桌面会话索引，首条消息尚未发送";
    let mut session = None;
    for account in subdirectories(&base).map_err(|_| unreadable)? {
        for org in subdirectories(&account).map_err(|_| unreadable)? {
            let Some(raw) = read_optional_record(&org.join(&name)).map_err(|_| unreadable)? else { continue };
            if session.is_some() || raw["sessionId"] != id || raw["cliSessionId"] != sid {
                return Err("Claude 桌面会话身份不唯一或与手机请求不匹配，首条消息尚未发送".into());
            }
            session = Some(session_from(paths, &raw, &HashMap::new()).ok_or(unreadable)?);
        }
    }
    // Desktop-originated sessions can have a different native UUID. Match
    // metadata without opening other transcripts or replacing an ambiguous ID.
    for record in desktop_records(paths).iter().filter(|r| r["cliSessionId"] == sid && r["sessionId"] != id) {
        let other = record["sessionId"].as_str().filter(|v|
            v.strip_prefix("local_").is_some_and(is_uuid)).ok_or(unreadable)?;
        if session.is_some() {
            return Err("Claude 桌面会话身份不唯一，首条消息尚未发送".into());
        }
        let exact = desktop_record_by_name(paths, &format!("{other}.json")).ok_or(unreadable)?;
        if exact["cliSessionId"] != sid || exact["sessionId"] != other { return Err(unreadable.into()); }
        session = Some(session_from(paths, &exact, &HashMap::new()).ok_or(unreadable)?);
    }
    Ok(session)
}

/// Entries the desktop keeps in `waiting-input/` while a session waits for you.
fn waiting_entries(paths: &Paths) -> Vec<String> {
    let Some(base) = paths.app_data.as_ref().map(|p| p.join("claude-code-sessions")) else { return vec![] };
    let mut names = Vec::new();
    for account in fs::read_dir(base).into_iter().flatten().flatten() {
        for org in fs::read_dir(account.path()).into_iter().flatten().flatten() {
            for entry in fs::read_dir(org.path().join("waiting-input")).into_iter().flatten().flatten() {
                names.push(entry.file_name().to_string_lossy().into_owned());
            }
        }
    }
    names
}

fn desktop_records(paths: &Paths) -> Vec<std::sync::Arc<Value>> {
    let Some(base) = paths.app_data.as_ref().map(|p| p.join("claude-code-sessions")) else { return vec![] };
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

fn session_from_opts(
    paths: &Paths,
    raw: &Value,
    live: &HashMap<String, Live>,
    lookup: Option<&HashMap<String, Option<PathBuf>>>,
    resolve_transcript: bool,
) -> Option<Session> {
    let cli_id = raw["cliSessionId"].as_str().filter(|v| is_uuid(v))?.to_string();
    let id = raw["sessionId"].as_str()?.to_string();
    let cwd = raw["cwd"].as_str().or(raw["originCwd"].as_str()).unwrap_or("").to_string();
    let archived = raw["isArchived"] == true;
    let transcript = if resolve_transcript {
        find_transcript_with(paths, &cli_id, &cwd, lookup)
    } else {
        None
    };
    let message_at = if resolve_transcript {
        transcript.as_deref().map(super::activity::last_message_ms).unwrap_or(0)
    } else {
        0
    };
    let spawn = &raw["spawnedFrom"];
    let id_of = |v: &Value| v.as_str().filter(|s| s.starts_with("local_")).map(String::from);
    Some(Session {
        message_at,
        transcript,
        started_by: if raw["lineageDetached"] == true { None } else { id_of(&spawn["sessionId"]) },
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
        group_id: raw["groupId"].as_str().filter(|s| !s.is_empty()).map(Into::into),
        id,
        cli_id,
        cwd,
    })
}

fn session_from(paths: &Paths, raw: &Value, live: &HashMap<String, Live>) -> Option<Session> {
    session_from_opts(paths, raw, live, None, true)
}

pub(super) fn legacy_registry(paths: &Paths) -> Result<Vec<Value>, String> {
    match fs::read(&paths.registry) {
        Ok(b) => serde_json::from_slice(&b).map_err(|_| "无法解析手机会话登记簿".into()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(vec![]),
        Err(_) => Err("无法读取手机会话登记簿".into()),
    }
}

pub fn read_registry(paths: &Paths) -> Vec<Value> {
    #[allow(unused_mut)]
    let mut entries = legacy_registry(paths).unwrap_or_default();
    #[cfg(unix)]
    entries.extend(super::pending_sync::registry_entries(paths).unwrap_or_default());
    entries
}

/// Track phone-created CLI sessions until Claude Desktop imports them.
#[cfg(not(unix))]
pub fn remember(paths: &Paths, cli_id: &str, cwd: &str, model: &str, title: &str, group_id: Option<&str>) -> Result<(), String> {
    let mut entries = read_registry(paths);
    entries.retain(|e| e["cliSessionId"] != cli_id);
    entries.push(json!({"cliSessionId":cli_id,"cwd":cwd,"model":model,"title":title,"groupId":group_id,"createdAt":crate::now_ms()}));
    let start = entries.len().saturating_sub(MAX_REGISTRY);
    if let Some(parent) = paths.registry.parent() {
        fs::create_dir_all(parent).map_err(|_| "无法保存 Claude 会话记录")?;
    }
    let tmp = paths.registry.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
    fs::write(&tmp, Value::Array(entries[start..].to_vec()).to_string())
        .and_then(|_| fs::rename(&tmp, &paths.registry))
        .map_err(|_| "无法保存 Claude 会话记录".into())
}

pub fn sessions(paths: &Paths, include_archived: bool) -> Vec<Session> {
    let mut all = sessions_with_archived_meta(paths, include_archived);
    if !include_archived {
        all.retain(|s| !s.archived);
    }
    all
}

/// Scan all sessions once. When `resolve_archived` is false, archived sessions
/// still retain cwd/group metadata for sidebar section resolution while skipping
/// transcript lookup and JSONL tail scans.
pub fn sessions_with_archived_meta(paths: &Paths, resolve_archived: bool) -> Vec<Session> {
    let live = live_processes(paths);
    let lookup = super::transcript_cache::snapshot(&paths.claude_home.join("projects"));
    let mut list: Vec<Session> = desktop_records(paths)
        .iter()
        .filter_map(|r| {
            let resolve_tx = resolve_archived || r["isArchived"] != true;
            session_from_opts(paths, r, &live, Some(&lookup), resolve_tx)
        })
        .collect();
    let known: std::collections::HashSet<String> = list.iter().map(|s| s.cli_id.clone()).collect();
    for entry in read_registry(paths) {
        let Some(cli_id) = entry["cliSessionId"].as_str().filter(|id| is_uuid(id) && !known.contains(*id)) else { continue };
        let raw = json!({"sessionId":format!("cli:{cli_id}"),"cliSessionId":cli_id,"cwd":entry["cwd"],
            "model":entry["model"],"title":entry["title"],"groupId":entry["groupId"],"createdAt":entry["createdAt"],"lastActivityAt":entry["createdAt"]});
        // A new session has no transcript until the CLI writes its first record.
        let fresh = crate::now_ms().saturating_sub(entry["createdAt"].as_u64().unwrap_or(0)) < 10 * 60 * 1000;
        if let Some(session) = session_from_opts(paths, &raw, &live, Some(&lookup), true).filter(|s| s.transcript.is_some() || fresh) {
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
    let valid = id.strip_prefix("local_").or_else(|| id.strip_prefix("cli:")).is_some_and(is_uuid);
    if !valid {
        return Err("Claude 会话 ID 无效".into());
    }
    let live = live_processes(paths);
    let waiting = waiting_entries(paths);
    let finish = |mut session: Session| {
        let uuid = session.id.trim_start_matches("local_");
        session.waiting = waiting.iter().any(|name| name.contains(uuid));
        session
    };
    if id.starts_with("local_") {
        if let Some(raw) = desktop_record_by_name(paths, &format!("{id}.json")) {
            if raw["sessionId"].as_str() == Some(id) {
                if let Some(session) = session_from(paths, &raw, &live) {
                    return Ok(finish(session));
                }
            }
        }
    } else if let Some(cli_id) = id.strip_prefix("cli:") {
        if let Some(raw) = desktop_record_by_name(paths, &format!("local_{cli_id}.json")) {
            if raw["cliSessionId"].as_str() == Some(cli_id) {
                if let Some(session) = session_from(paths, &raw, &live) {
                    return Ok(finish(session));
                }
            }
        }
        if let Some(entry) = read_registry(paths).into_iter().find(|e| e["cliSessionId"].as_str() == Some(cli_id)) {
            let raw = json!({"sessionId":format!("cli:{cli_id}"),"cliSessionId":cli_id,"cwd":entry["cwd"],
                "model":entry["model"],"title":entry["title"],"groupId":entry["groupId"],"createdAt":entry["createdAt"],"lastActivityAt":entry["createdAt"]});
            let fresh = crate::now_ms().saturating_sub(entry["createdAt"].as_u64().unwrap_or(0)) < 10 * 60 * 1000;
            if let Some(session) = session_from(paths, &raw, &live).filter(|s| s.transcript.is_some() || fresh) {
                return Ok(finish(session));
            }
        }
    }
    // Fallback for non-standard desktop filenames where cliSessionId != filename UUID.
    let cli_id = id.strip_prefix("cli:");
    sessions(paths, true).into_iter().find(|s| s.id == id || cli_id == Some(s.cli_id.as_str()))
        .ok_or_else(|| "电脑上找不到这个 Claude 会话".into())
}

