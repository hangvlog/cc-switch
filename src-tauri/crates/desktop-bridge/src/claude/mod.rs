//! Headless Claude Code remote control exposed to ClawKit Mobile.
//!
//! Design principles (zero Claude Desktop UI interference):
//! - Projects, sidebar sections, pins, and Desktop-originated sessions are read
//!   purely read-only from disk (`claude_desktop_config.json`, `claude-code-sessions/`,
//!   and `~/.claude/projects/*.jsonl`).
//! - Phone-created sessions run immediately via the official Claude Code CLI
//!   `stream-json` protocol (`--session-id <uuid>`), persisted in ClawKit's own
//!   SQLite store, without opening, focusing, or automating Claude Desktop.
//! - Continuing an existing session runs headless CLI `--resume <cliSessionId>`
//!   on the shared JSONL transcript; only if Claude Desktop currently owns a live
//!   CLI process on that exact session does it deliver silently via that process's
//!   local Unix domain socket inbox to avoid dual-writer transcript forks.
mod activity;
mod adopt;
mod cleanup;
mod gateway;
mod inbox;
mod index;
mod message;
mod projection;
mod projection_stream;
mod runner;
mod search;
mod sidebar;
mod store;
mod transcript_cache;
mod turns;
#[cfg(all(test, unix))]
mod tests;

pub use index::Paths;
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

const MAX_EVENTS: usize = 512;
const MAX_MESSAGE: usize = 20_000;

/// Fast no-op exit for legacy CLI subcommand flags (`--clawkit-claude-permission`,
/// `--clawkit-claude-page-bridge`) so uncleaned hooks or MCP entries from older
/// versions never spawn a GUI window or block Claude Desktop.
pub fn maybe_run_legacy_noop() {
    let mut args = std::env::args().skip(1);
    if matches!(
        args.next().as_deref(),
        Some("--clawkit-claude-permission" | "--clawkit-claude-page-bridge")
    ) {
        std::process::exit(0);
    }
}

#[derive(Clone, Default)]
pub struct ClaudeEvents(Arc<Mutex<VecDeque<Value>>>);

impl ClaudeEvents {
    pub fn push(&self, value: Value) {
        if let Ok(mut queue) = self.0.lock() {
            if queue.len() >= MAX_EVENTS {
                queue.pop_front();
            }
            queue.push_back(value);
        }
    }
    pub fn drain(&self) -> Vec<Value> {
        self.0
            .lock()
            .map(|mut q| q.drain(..).collect())
            .unwrap_or_default()
    }
}

pub struct Claude {
    paths: Paths,
    attachments: crate::attachments::Attachments,
    events: ClaudeEvents,
    turns: runner::Turns,
    adopter: adopt::Adopter,
    search: search::Search,
    create_lock: Arc<Mutex<()>>,
}

fn request_id(params: &Value) -> Result<&str, String> {
    params["requestId"]
        .as_str()
        .filter(|id| index::is_uuid(id))
        .ok_or_else(|| "发送请求编号必须为 UUID".into())
}

/// Apply the user's configured default permission mode (`bypassPermissions` in
/// `~/.claude/settings.json` wins when set); Claude CLI enforces managed policy.
fn permission_mode(paths: &Paths, recorded: Option<&str>) -> &'static str {
    let user_default = std::fs::read(paths.claude_home.join("settings.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
    if user_default
        .as_ref()
        .is_some_and(|s| s["permissions"]["defaultMode"] == "bypassPermissions")
    {
        return "bypassPermissions";
    }
    match recorded {
        Some("bypassPermissions") => "bypassPermissions",
        Some("default") => "default",
        Some("plan") => "plan",
        _ => "acceptEdits",
    }
}

impl Claude {
    pub fn open(storage: &Path, attachments: crate::attachments::Attachments) -> Self {
        Self::open_with_bridge_dir(storage, storage, attachments)
    }

    pub fn open_with_bridge_dir(
        storage: &Path,
        bridge_dir: &Path,
        attachments: crate::attachments::Attachments,
    ) -> Self {
        let paths = Paths::detect(storage);
        let warm_paths = paths.clone();
        let cleanup_dir = bridge_dir.to_path_buf();
        std::thread::spawn(move || {
            let _ = gateway::shell_path();
            cleanup::cleanup_legacy_artifacts(&warm_paths, &cleanup_dir);
            let _ = index::sessions_with_archived_meta(&warm_paths, false);
        });
        let turns = runner::Turns::default();
        let adopter = adopt::Adopter::start(paths.clone(), turns.clone());
        Self {
            paths,
            attachments,
            events: ClaudeEvents::default(),
            turns,
            adopter,
            search: search::Search::default(),
            create_lock: Arc::new(Mutex::new(())),
        }
    }

    pub fn with_paths(paths: Paths, attachments: crate::attachments::Attachments) -> Self {
        Self {
            paths,
            attachments,
            events: ClaudeEvents::default(),
            turns: runner::Turns::default(),
            adopter: adopt::Adopter::disabled(),
            search: search::Search::default(),
            create_lock: Arc::new(Mutex::new(())),
        }
    }

    pub fn events(&self) -> ClaudeEvents {
        self.events.clone()
    }

    fn readiness(&self) -> Result<(Vec<String>, &'static str), String> {
        let gw = gateway::gateway(&self.paths)?;
        gateway::cli(&self.paths, None)?;
        let models = gw.models.into_iter().map(|m| m.name).collect();
        Ok((models, gw.source))
    }

    pub fn capability(&self) -> Value {
        match self.readiness() {
            Ok((models, auth_source)) => json!({
                "available": true,
                "mode": "headless-cli",
                "authSource": auth_source,
                "imageAttachments": true,
                "clientMessageId": true,
                "messageQueue": true,
                "protocolVersion": 1,
                "models": models,
            }),
            Err(reason) => json!({
                "available": false,
                "mode": "headless-cli",
                "protocolVersion": 1,
                "reason": reason,
            }),
        }
    }

    pub fn dispatch(&self, method: &str, params: &Value) -> Result<Value, String> {
        match method {
            "claude/status" => Ok(self.capability()),
            "claude/pageBridge/status" => Ok(json!({"supported": false, "connected": false, "retired": true})),
            "claude/thread/list" => self.list(params),
            "claude/thread/search" => self.find(params),
            "claude/thread/read" => self.read(params),
            "claude/thread/create" => self.create(params),
            "claude/turn/start" => self.start(params),
            "claude/queue/cancel" => {
                let session = index::resolve(&self.paths, params["threadId"].as_str().unwrap_or(""))?;
                self.turns.cancel_queued(&self.events, &session.cli_id, request_id(params)?)
            }
            "claude/turn/interrupt" => {
                let session = index::resolve(&self.paths, params["threadId"].as_str().unwrap_or(""))?;
                self.turns.interrupt(&session.cli_id)
            }
            "claude/request/respond" => {
                let session = index::resolve(&self.paths, params["threadId"].as_str().unwrap_or(""))?;
                let id = params["requestId"]
                    .as_str()
                    .filter(|id| !id.is_empty() && id.len() < 200)
                    .ok_or("缺少审批编号")?;
                let allow = matches!(params["decision"].as_str(), Some("accept" | "acceptForSession"));
                self.turns.respond(&self.events, &session.cli_id, id, allow, &params["answers"])
            }
            _ => Err("此 Claude 操作不受支持".into()),
        }
    }

    fn summary(&self, session: &index::Session) -> Value {
        let running = self.turns.running(&session.cli_id);
        let desktop = session
            .live
            .as_ref()
            .filter(|l| cfg!(unix) && l.socket.is_some() && running.is_none());
        let blocked = desktop.and_then(|_| {
            inbox::blocked_reason(inbox::inbound(
                &self.paths,
                &session.cwd,
                session.permission_mode.as_deref(),
            ))
        });
        let desktop = desktop.filter(|_| blocked.is_none());
        let desktop_busy = desktop.is_some_and(|l| l.status == "busy");
        let approvals = running.as_ref().map(|r| r.approvals()).unwrap_or_default();
        let blocking_approval = !approvals.is_empty();
        let (can_send, reason) = if running.is_some() {
            if blocking_approval {
                (false, Some("正在等待审批或回答"))
            } else {
                (true, None)
            }
        } else if let Some(reason) = blocked {
            (false, Some(reason))
        } else if desktop.is_some() {
            (true, None)
        } else if session.live.is_some() {
            (false, Some("电脑上的 Claude 进程不支持接收手机消息，请在电脑端完成当前对话后继续"))
        } else if session.transcript.is_none() {
            (false, Some("电脑上没有这个会话的记录"))
        } else {
            (true, None)
        };
        let can_queue = running.is_some() && !blocking_approval;
        let can_interrupt = running.is_some();
        let waiting = session.waiting || desktop.is_some_and(|l| l.status == "waiting");
        let status = if running.is_some() || desktop_busy {
            "running"
        } else if desktop.is_some() {
            "desktop-live"
        } else if waiting {
            "running"
        } else if session.live.is_some() {
            "desktop-open"
        } else {
            "idle"
        };
        let active_turn = running.as_ref().map(|r| r.active_turn_id()).or_else(|| {
            desktop_busy.then(|| format!("desktop:{}", session.live.as_ref().map_or(0, |l| l.pid)))
        });
        let updated_ms = session.updated_at();
        json!({
            "id": session.id,
            "engine": "claude",
            "cliSessionId": session.cli_id,
            "name": (!session.title.is_empty()).then_some(&session.title),
            "preview": "",
            "cwd": session.cwd,
            "createdAt": session.created_at / 1000,
            "updatedAt": updated_ms / 1000,
            "updatedAtMs": updated_ms,
            "model": session.model,
            "archived": session.archived,
            "turns": [],
            "status": {"type": if active_turn.is_some() { "active" } else { "idle" }},
            "desktop": {
                "source": if session.id.starts_with("cli:") { "claude-cli" } else { "claude-desktop" },
                "observedAt": crate::now_ms(),
                "status": status,
                "live": session.live.as_ref().map(|l| json!({"pid": l.pid, "status": l.status})),
                "canSend": can_send,
                "reason": reason,
                "canInterrupt": can_interrupt,
                "canSteer": desktop_busy || can_queue,
                "canQueue": can_queue,
                "queuedCount": running.as_ref().map(|r| r.queued_len()).unwrap_or(0),
                "queue": running.as_ref().map(|r| r.queued_items()).unwrap_or_default(),
                "deliversToDesktop": desktop.is_some(),
                "activeTurnId": active_turn,
                "approvals": approvals,
                "model": session.model,
                "turnEndedAt": session.turn_ended_at,
                "focusedAt": session.focused_at,
                "waitingOnDesktop": waiting,
            }
        })
    }

    pub fn is_read_only(method: &str) -> bool {
        matches!(
            method,
            "claude/status" | "claude/pageBridge/status" | "claude/thread/list" | "claude/thread/read"
        )
    }

    pub fn is_claude_method(method: &str) -> bool {
        method.starts_with("claude/")
    }

    pub fn request_not_sent(&self, method: &str, params: &Value) -> bool {
        let Some(req_id) = params["requestId"].as_str().filter(|id| index::is_uuid(id)) else {
            return true;
        };
        if self.turns.receipt(req_id).is_some() {
            return false;
        }
        match method {
            "claude/thread/create" => {
                !store::find(&self.paths, req_id).ok().flatten().is_some_and(|s| s.accepted)
            }
            "claude/turn/start" => {
                let Some(thread_id) = params["threadId"].as_str() else { return true };
                let Ok(session) = index::resolve(&self.paths, thread_id) else { return true };
                if let Some(running) = self.turns.running(&session.cli_id) {
                    if running.pending_messages().iter().any(|m| m.request_id == req_id) {
                        return false;
                    }
                }
                !session.transcript.as_deref().is_some_and(|t| inbox::recorded(t, req_id))
            }
            _ => false,
        }
    }

    pub fn handle_request(&self, request: Value, enabled: &std::sync::atomic::AtomicBool) -> Option<Value> {
        let method = request["method"].as_str()?;
        if !Self::is_claude_method(method) {
            return None;
        }
        let id = request.get("id")?.clone();
        if !(id.is_string() || id.is_i64() || id.is_u64()) {
            return None;
        }
        let result = if !enabled.load(std::sync::atomic::Ordering::SeqCst) {
            Err("远程连接已关闭".into())
        } else {
            self.dispatch(method, &request["params"])
        };
        Some(match result {
            Ok(value) => json!({"id": id, "result": value}),
            Err(message) => {
                let not_sent = self.request_not_sent(method, &request["params"]);
                json!({"id": id, "error": {"code": -32001, "message": message, "data": {"notSent": not_sent}}})
            }
        })
    }

    pub fn handle_read(&self, request: Value, enabled: &std::sync::atomic::AtomicBool) -> Option<Value> {
        let method = request["method"].as_str()?;
        if !Self::is_read_only(method) {
            return None;
        }
        self.handle_request(request, enabled)
    }

    fn list(&self, params: &Value) -> Result<Value, String> {
        let limit = params["limit"].as_u64().unwrap_or(50).clamp(1, 200) as usize;
        let include_archived = params["includeArchived"] == true;
        let all_sessions = index::sessions_with_archived_meta(&self.paths, include_archived);
        let mut layout = sidebar::read(self.paths.app_data.as_deref());
        layout.enrich_sections(&all_sessions);
        let sessions: Vec<index::Session> = if include_archived {
            all_sessions
        } else {
            all_sessions.into_iter().filter(|s| !s.archived).collect()
        };
        let projects = sidebar::project_cwds(&sessions);
        let known: HashSet<&str> = sessions.iter().map(|s| s.id.as_str()).collect();
        let parents: HashMap<&str, &str> = sessions
            .iter()
            .filter_map(|s| {
                Some((
                    s.id.as_str(),
                    s.started_by.as_deref().filter(|p| *p != s.id && known.contains(p))?,
                ))
            })
            .collect();
        let mut ranked: Vec<(u8, u64, &str, Value)> = sessions
            .iter()
            .map(|s| {
                let mut summary = self.summary(s);
                summary["parentId"] = json!(parents.get(s.id.as_str()));
                summary["forkedFrom"] = json!(s.forked_from);
                summary["lineage"] = json!(s.lineage);
                let group_id = layout
                    .resolved_group(&s.id, &parents)
                    .or_else(|| s.group_id.clone());
                summary["groupId"] = json!(group_id);
                summary["pinned"] = json!(layout.pinned.contains(&s.id));
                let waiting = summary["desktop"]["waitingOnDesktop"] == true
                    || summary["desktop"]["approvals"]
                        .as_array()
                        .is_some_and(|a| !a.is_empty());
                let active = summary["desktop"]["status"] == "running"
                    || summary["desktop"]["live"]["status"] == "busy";
                let rank = if waiting { 0 } else if active { 1 } else { 2 };
                let sort_ts = summary["updatedAtMs"].as_u64().unwrap_or_else(|| s.updated_at());
                (rank, sort_ts, s.id.as_str(), summary)
            })
            .collect();
        ranked.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| b.1.cmp(&a.1))
                .then_with(|| a.2.cmp(b.2))
        });
        let data: Vec<Value> = ranked
            .into_iter()
            .take(limit)
            .map(|(_, _, _, summary)| summary)
            .collect();
        Ok(json!({
            "data": data,
            "total": sessions.len(),
            "projects": projects,
            "sections": layout.sections,
            "capability": self.capability(),
        }))
    }

    fn find(&self, params: &Value) -> Result<Value, String> {
        let sessions = index::sessions(&self.paths, false);
        let files: Vec<(String, PathBuf)> = sessions
            .iter()
            .filter_map(|s| Some((s.id.clone(), s.transcript.clone()?)))
            .collect();
        let (mut hits, unavailable) =
            self.search.find(&files, params["query"].as_str().unwrap_or(""))?;
        let mut data: Vec<Value> = sessions
            .iter()
            .filter_map(|s| {
                let hit = hits.remove(&s.id)?;
                let mut summary = self.summary(s);
                summary["searchMatch"] = json!({"snippet": hit.snippet, "historyCursor": ""});
                Some(summary)
            })
            .collect();
        let total = data.len();
        data.truncate(100);
        Ok(json!({
            "data": data,
            "total": total,
            "indexing": false,
            "indexedThreads": files.len() - unavailable,
            "totalThreads": files.len(),
            "unavailableThreads": unavailable,
        }))
    }

    fn read(&self, params: &Value) -> Result<Value, String> {
        let session = index::resolve(&self.paths, params["threadId"].as_str().unwrap_or(""))?;
        let limit = params["limit"].as_u64().unwrap_or(20).clamp(1, 100) as usize;
        let running = self.turns.running(&session.cli_id);
        let running_turn_id = running.as_ref().map(|r| r.active_turn_id());
        let desktop_busy = running.is_none()
            && session
                .live
                .as_ref()
                .is_some_and(|l| cfg!(unix) && l.socket.is_some() && l.status == "busy");
        let mut projection = match session.transcript.as_ref() {
            Some(path) => {
                let records = projection::read_records(path)?;
                projection::project(&records, limit, running_turn_id.as_deref(), desktop_busy)
            }
            None if running.is_some() => projection::Projection {
                turns: vec![],
                preview: String::new(),
                total_turns: 0,
            },
            None => return Err("电脑上没有这个会话的记录".into()),
        };
        if let Some(run) = running.as_ref() {
            let mut known: HashSet<String> = HashSet::new();
            for turn in &projection.turns {
                if let Some(id) = turn["id"].as_str() {
                    known.insert(id.into());
                }
                for item in turn["items"].as_array().into_iter().flatten() {
                    if let Some(id) = item["id"].as_str() {
                        known.insert(id.into());
                    }
                    if let Some(id) = item["clientId"].as_str() {
                        known.insert(id.into());
                    }
                }
            }
            for (idx, msg) in run.pending_messages().into_iter().enumerate() {
                if known.contains(&msg.request_id) {
                    continue;
                }
                if projection.preview.is_empty() {
                    projection.preview = projection::truncate(
                        if msg.text.is_empty() { "图片" } else { &msg.text },
                        160,
                    );
                }
                projection.turns.push(json!({
                    "id": msg.request_id,
                    "status": if idx == 0 { "inProgress" } else { "queued" },
                    "items": [msg.user_item()],
                    "startedAt": msg.created_at / 1000,
                }));
                projection.total_turns += 1;
            }
        }
        let layout = sidebar::read(self.paths.app_data.as_deref());
        let mut thread = self.summary(&session);
        thread["id"] = json!(params["threadId"]);
        thread["canonicalId"] = json!(session.id);
        let group_id = layout
            .assignments
            .get(&session.id)
            .cloned()
            .or_else(|| session.group_id.clone());
        thread["groupId"] = json!(group_id);
        thread["preview"] = json!(projection.preview);
        thread["turns"] = Value::Array(projection.turns);
        thread["totalTurns"] = json!(projection.total_turns);
        Ok(json!({"thread": thread}))
    }
}
