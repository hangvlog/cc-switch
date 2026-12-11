//! Claude desktop (Code tab) sessions on this computer, exposed to the phone.
//! Lists and transcripts come from the desktop's own files. A message to a
//! session the desktop has loaded goes into that desktop process's inbox, so
//! the desktop runs and shows the turn; a second process would silently fork
//! the conversation. Other sessions run one CLI turn on the desktop's gateway.
mod activity;
#[cfg(unix)]
mod approval_history;
#[cfg(target_os = "macos")]
mod native_mode;
mod adopt;
mod gateway;
mod inbox;
mod message;
#[cfg(unix)]
mod native_create;
#[cfg(unix)]
mod native_approval;
pub mod page_bridge;
#[cfg(unix)]
mod pending_sync;
#[cfg(unix)]
pub use native_approval::maybe_run_hook;
#[cfg(unix)]
pub use page_bridge::maybe_run_page_bridge;
mod index;
mod projection;
mod projection_stream;
mod runner;
mod search;
mod sidebar;
mod transcript_cache;
#[cfg(all(test, unix))]
mod tests;

pub use index::Paths;
use serde_json::{json, Value};
use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

const MAX_EVENTS: usize = 512;
const MAX_MESSAGE: usize = 20_000;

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
        self.0.lock().map(|mut q| q.drain(..).collect()).unwrap_or_default()
    }
}

type Adopter = std::sync::Arc<dyn Fn(&str) -> Result<(), String> + Send + Sync>;
#[cfg(unix)]
type UiReady = std::sync::Arc<dyn Fn() -> bool + Send + Sync>;

pub struct Claude {
    paths: Paths,
    attachments: crate::attachments::Attachments,
    events: ClaudeEvents,
    turns: runner::Turns,
    search: search::Search,
    adopter: Adopter,
    #[cfg(unix)]
    ui_ready: UiReady,
    #[cfg(unix)]
    create_lock: Arc<Mutex<()>>,
    #[cfg(unix)]
    sync_wake: Arc<pending_sync::WakeSignal>,
    page_bridge: page_bridge::PageBridge,
}

#[cfg(unix)]
impl Drop for Claude {
    fn drop(&mut self) {
        self.sync_wake.stop();
        self.page_bridge.stop();
    }
}

fn request_id(params: &Value) -> Result<&str, String> {
    params["requestId"].as_str().filter(|id| index::is_uuid(id)).ok_or_else(|| "发送请求编号必须为 UUID".into())
}

/// A user-level bypass selection applies to phone turns too, including old
/// imports recorded as acceptEdits. Claude enforces managed restrictions
/// when it processes the selected mode.
fn permission_mode(paths: &Paths, recorded: Option<&str>) -> &'static str {
    let user_default = std::fs::read(paths.claude_home.join("settings.json")).ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
    if user_default.as_ref().is_some_and(|s| s["permissions"]["defaultMode"] == "bypassPermissions") {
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
        // Resolving the login-shell PATH and initial transcript tail timestamps
        // can take seconds on cold start; warm both off the RPC path.
        let warm_paths = paths.clone();
        std::thread::spawn(move || {
            let _ = gateway::shell_path();
            let _ = index::sessions_with_archived_meta(&warm_paths, false);
        });
        #[allow(unused_mut)]
        let mut claude = Self::with_paths(paths, attachments);
        #[cfg(not(unix))]
        let _ = bridge_dir;
        #[cfg(unix)]
        {
            claude.page_bridge = page_bridge::PageBridge::start(bridge_dir);
            let wake_on_connect = claude.sync_wake.clone();
            claude.page_bridge.set_on_connect(Arc::new(move || wake_on_connect.notify()));
            #[cfg(not(test))]
            if std::env::args_os().any(|a| a == "--clawkit-remote-service") {
                if let Some(app_data) = claude.paths.app_data.clone() {
                    claude.page_bridge.register_if_enabled(&app_data);
                    claude.page_bridge.start_lifecycle_watcher(app_data);
                }
            }
            pending_sync::spawn_reconciler(
                claude.paths.clone(),
                claude.turns.clone(),
                claude.events.clone(),
                claude.create_lock.clone(),
                claude.adopter.clone(),
                claude.ui_ready.clone(),
                claude.sync_wake.clone(),
                claude.page_bridge.clone(),
            );
        }
        claude
    }

    pub fn with_paths(paths: Paths, attachments: crate::attachments::Attachments) -> Self {
        #[cfg(target_os = "macos")]
        let default_ui_ready: UiReady = Arc::new(native_mode::ui_ready);
        #[cfg(all(unix, not(target_os = "macos")))]
        let default_ui_ready: UiReady = Arc::new(|| false);
        Self {
            paths, attachments, events: ClaudeEvents::default(), turns: runner::Turns::default(), search: search::Search::default(),
            #[cfg(unix)]
            ui_ready: default_ui_ready,
            #[cfg(unix)]
            create_lock: Arc::new(Mutex::new(())),
            #[cfg(unix)]
            sync_wake: Arc::new(pending_sync::WakeSignal::default()),
            adopter: std::sync::Arc::new(adopt::open),
            page_bridge: page_bridge::PageBridge::disabled(),
        }
    }

    pub fn page_bridge(&self) -> &page_bridge::PageBridge {
        &self.page_bridge
    }

    pub fn events(&self) -> ClaudeEvents {
        self.events.clone()
    }

    fn readiness(&self) -> Result<Vec<String>, String> {
        if self.paths.app_data.is_none() {
            return Err("这台电脑未安装 Claude 桌面端".into());
        }
        let models = gateway::gateway(&self.paths)?.models;
        gateway::cli(&self.paths, None)?;
        Ok(models.into_iter().map(|m| m.name).collect())
    }

    pub fn capability(&self) -> Value {
        let page_bridge = self.page_bridge.status_json(self.paths.app_data.as_deref());
        match self.readiness() {
            Ok(models) => json!({
                "available":true,"imageAttachments":true,"clientMessageId":true,"messageQueue":true,
                "protocolVersion":1,"models":models,"pageBridge":page_bridge
            }),
            Err(reason) => json!({"available":false,"protocolVersion":1,"reason":reason,"pageBridge":page_bridge}),
        }
    }

    pub fn dispatch(&self, method: &str, params: &Value) -> Result<Value, String> {
        match method {
            "claude/status" => Ok(self.capability()),
            "claude/pageBridge/status" => Ok(self.page_bridge.status_json(self.paths.app_data.as_deref())),
            "claude/pageBridge/connect" => self.page_bridge.connect_now(self.paths.app_data.as_deref()),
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
                if self.turns.running(&session.cli_id).is_some() {
                    return self.turns.interrupt(&session.cli_id);
                }
                if self.page_bridge.is_connected() && session.id.starts_with("local_") {
                    self.page_bridge.interrupt_session(&session.id)?;
                    return Ok(json!({"threadId":session.id,"interrupted":true,"via":"pageBridge"}));
                }
                self.turns.interrupt(&session.cli_id)
            }
            "claude/request/respond" => {
                let session = index::resolve(&self.paths, params["threadId"].as_str().unwrap_or(""))?;
                let id = params["requestId"].as_str().filter(|id| !id.is_empty() && id.len() < 200).ok_or("缺少审批编号")?;
                let allow = matches!(params["decision"].as_str(), Some("accept" | "acceptForSession"));
                #[cfg(unix)]
                if id.starts_with("native:"){
                    return native_approval::respond(&native_approval::database(&self.paths), &session, id, allow, &params["answers"]);
                }
                self.turns.respond(&self.events, &session.cli_id, id, allow, &params["answers"])
            }
            _ => Err("此 Claude 操作不受支持".into()),
        }
    }

    fn summary(&self, session: &index::Session, _records: Option<&[Value]>) -> Value {
        let running = self.turns.running(&session.cli_id);
        let live_page = self.page_bridge.live_session(&session.id);
        let page_busy = live_page.as_ref().is_some_and(page_bridge::LiveSessionState::is_busy);
        let bg_activity = live_page.as_ref().is_some_and(|s| s.has_background_activity);
        let bg_work = live_page.as_ref().is_some_and(|s| s.has_background_work);
        // An open desktop session runs its own process; messages go to its inbox.
        let desktop = session.live.as_ref().filter(|l| cfg!(unix) && l.socket.is_some() && running.is_none());
        let blocked = desktop.and_then(|_| inbox::blocked_reason(inbox::inbound(&self.paths, &session.cwd, session.permission_mode.as_deref())));
        let desktop = desktop.filter(|_| blocked.is_none());
        let desktop_busy = desktop.is_some_and(|l| l.status == "busy") || (running.is_none() && page_busy);
        let mut approvals = running.as_ref().map(|r| r.approvals()).unwrap_or_default();
        #[cfg(unix)]
        if desktop.is_some() && running.is_none() { approvals.extend(native_approval::pending(&native_approval::database(&self.paths), session, _records)); }
        let blocking_approval = !approvals.is_empty();
        let (can_send, reason) = if running.is_some() {
            if blocking_approval { (false, Some("正在等待审批或回答")) } else { (true, None) }
        } else if let Some(reason) = blocked {
            (false, Some(reason))
        } else if desktop.is_some() {
            (true, None)
        } else if session.live.is_some() {
            (false, Some("电脑上的 Claude 版本不支持接收手机消息，请在电脑上更新 Claude"))
        } else if session.transcript.is_none() {
            (false, Some("电脑上没有这个会话的记录"))
        } else {
            (true, None)
        };
        let can_queue = running.is_some() && !blocking_approval;
        let can_interrupt = running.is_some()
            || (desktop_busy && self.page_bridge.is_connected() && session.id.starts_with("local_"));
        let waiting = session.waiting || desktop.is_some_and(|l| l.status == "waiting");
        let status = if running.is_some() || desktop_busy { "running" } else if desktop.is_some() { "desktop-live" } else if waiting { "running" } else if session.live.is_some() { "desktop-open" } else { "idle" };
        let active_turn = running.as_ref().map(|r| r.active_turn_id()).or_else(|| desktop_busy.then(|| format!("desktop:{}", session.live.as_ref().map_or(0, |l| l.pid))));
        let effective_updated_ms = session.updated_at().max(live_page.as_ref().map_or(0, |s| s.last_activity_at));
        json!({
            "id":session.id,"engine":"claude","cliSessionId":session.cli_id,
            "name":(!session.title.is_empty()).then_some(&session.title),"preview":"","cwd":session.cwd,
            "createdAt":session.created_at / 1000,"updatedAt":effective_updated_ms / 1000,"updatedAtMs":effective_updated_ms,
            "model":session.model,"archived":session.archived,"turns":[],
            "status":{"type":if active_turn.is_some() {"active"} else {"idle"}},
            "desktop":{
                "source":"claude-desktop","observedAt":crate::now_ms(),
                "status":status,
                "live":session.live.as_ref().map(|l| json!({"pid":l.pid,"status":l.status})),
                "canSend":can_send,"reason":reason,"canInterrupt":can_interrupt,
                // Both busy desktop sessions and bridge-run sessions accept follow-up messages while running.
                "canSteer":desktop_busy || can_queue,
                "canQueue":can_queue,
                "queuedCount":running.as_ref().map(|r| r.queued_len()).unwrap_or(0),
                "queue":running.as_ref().map(|r| r.queued_items()).unwrap_or_default(),
                "deliversToDesktop":desktop.is_some(),
                "activeTurnId":active_turn,
                "approvals":approvals,
                "model":session.model,
                "turnEndedAt":session.turn_ended_at,"focusedAt":session.focused_at,"waitingOnDesktop":waiting,
                "backgroundActivity":bg_activity,"backgroundWork":bg_work,"pageBridgeLive":live_page.is_some(),
            }
        })
    }

    pub fn is_read_only(method: &str) -> bool {
        matches!(method, "claude/status" | "claude/pageBridge/status" | "claude/thread/list" | "claude/thread/read")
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
                #[cfg(unix)]
                { native_create::delivery_not_sent(&self.paths, req_id) }
                #[cfg(not(unix))]
                { !index::read_registry(&self.paths).iter().any(|e| e["cliSessionId"] == req_id) }
            }
            "claude/turn/start" => {
                let Some(thread_id) = params["threadId"].as_str() else { return true; };
                let Ok(session) = index::resolve(&self.paths, thread_id) else { return true; };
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
            Ok(value) => json!({"id":id,"result":value}),
            Err(message) => {
                let not_sent = self.request_not_sent(method, &request["params"]);
                json!({"id":id,"error":{"code":-32001,"message":message,"data":{"notSent":not_sent}}})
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
        let known: std::collections::HashSet<&str> = sessions.iter().map(|s| s.id.as_str()).collect();
        let parents: std::collections::HashMap<&str, &str> = sessions.iter()
            .filter_map(|s| Some((s.id.as_str(), s.started_by.as_deref().filter(|p| *p != s.id && known.contains(p))?)))
            .collect();
        #[cfg(unix)]
        let pending_groups = pending_sync::group_overlays(&self.paths);
        let mut ranked: Vec<(u8, u64, &str, Value)> = sessions.iter().map(|s| {
            let mut summary = self.summary(s, None);
            summary["parentId"] = json!(parents.get(s.id.as_str()));
            summary["forkedFrom"] = json!(s.forked_from);
            summary["lineage"] = json!(s.lineage);
            let group_id = layout.resolved_group(&s.id, &parents)
                .or_else(|| {
                    #[cfg(unix)]
                    { pending_groups.get(&s.id).cloned() }
                    #[cfg(not(unix))]
                    { None }
                })
                .or_else(|| s.group_id.clone());
            summary["groupId"] = json!(group_id);
            summary["pinned"] = json!(layout.pinned.contains(&s.id));
            let waiting = summary["desktop"]["waitingOnDesktop"] == true
                || summary["desktop"]["approvals"].as_array().is_some_and(|a| !a.is_empty());
            let active = summary["desktop"]["status"] == "running"
                || summary["desktop"]["live"]["status"] == "busy"
                || summary["desktop"]["backgroundActivity"] == true
                || summary["desktop"]["backgroundWork"] == true;
            let rank = if waiting { 0 } else if active { 1 } else { 2 };
            let sort_ts = summary["updatedAtMs"].as_u64().unwrap_or_else(|| s.updated_at());
            (rank, sort_ts, s.id.as_str(), summary)
        }).collect();
        ranked.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| b.1.cmp(&a.1)).then_with(|| a.2.cmp(b.2)));
        let data: Vec<Value> = ranked.into_iter().take(limit).map(|(_, _, _, summary)| summary).collect();
        Ok(json!({
            "data":data,"total":sessions.len(),"projects":projects,"sections":layout.sections,"capability":self.capability(),
        }))
    }

    fn find(&self, params: &Value) -> Result<Value, String> {
        let sessions = index::sessions(&self.paths, false);
        let files: Vec<(String, PathBuf)> = sessions.iter().filter_map(|s| Some((s.id.clone(), s.transcript.clone()?))).collect();
        let (mut hits, unavailable) = self.search.find(&files, params["query"].as_str().unwrap_or(""))?;
        let mut data: Vec<Value> = sessions.iter().filter_map(|s| {
            let hit = hits.remove(&s.id)?;
            let mut summary = self.summary(s, None);
            summary["searchMatch"] = json!({"snippet":hit.snippet,"historyCursor":""});
            Some(summary)
        }).collect();
        let total = data.len();
        data.truncate(100);
        Ok(json!({"data":data,"total":total,"indexing":false,"indexedThreads":files.len() - unavailable,"totalThreads":files.len(),"unavailableThreads":unavailable}))
    }

    fn read(&self, params: &Value) -> Result<Value, String> {
        let session = index::resolve(&self.paths, params["threadId"].as_str().unwrap_or(""))?;
        let limit = params["limit"].as_u64().unwrap_or(20).clamp(1, 100) as usize;
        let running = self.turns.running(&session.cli_id);
        let running_turn_id = running.as_ref().map(|r| r.active_turn_id());
        let desktop_busy = running.is_none()
            && session.live.as_ref().is_some_and(|l| cfg!(unix) && l.socket.is_some() && l.status == "busy");
        let mut projection = match session.transcript.as_ref() {
            Some(path) => {
                let records = projection::read_records(path)?;
                projection::project(&records, limit, running_turn_id.as_deref(), desktop_busy)
            }
            None if running.is_some() => projection::Projection { turns: vec![], preview: String::new(), total_turns: 0 },
            None => return Err("电脑上没有这个会话的记录".into()),
        };
        if let Some(run) = running.as_ref() {
            let mut known: std::collections::HashSet<String> = std::collections::HashSet::new();
            for turn in &projection.turns {
                if let Some(id) = turn["id"].as_str() { known.insert(id.into()); }
                for item in turn["items"].as_array().into_iter().flatten() {
                    if let Some(id) = item["id"].as_str() { known.insert(id.into()); }
                    if let Some(id) = item["clientId"].as_str() { known.insert(id.into()); }
                }
            }
            for (idx, msg) in run.pending_messages().into_iter().enumerate() {
                if known.contains(&msg.request_id) { continue; }
                if projection.preview.is_empty() {
                    projection.preview = projection::truncate(if msg.text.is_empty() { "图片" } else { &msg.text }, 160);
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
        let mut thread = self.summary(&session, None);
        // After the desktop imports a phone-created session, keep the id the phone asked for,
        // and expose `canonicalId` so newer mobile clients can upgrade `cli:` -> `local_` cleanly.
        thread["id"] = json!(params["threadId"]);
        thread["canonicalId"] = json!(session.id);
        let group_id = layout.assignments.get(&session.id).cloned()
            .or_else(|| {
                #[cfg(unix)]
                { pending_sync::group_overlays(&self.paths).get(&session.id).cloned() }
                #[cfg(not(unix))]
                { None }
            })
            .or_else(|| session.group_id.clone());
        thread["groupId"] = json!(group_id);
        thread["preview"] = json!(projection.preview);
        thread["turns"] = Value::Array(projection.turns);
        thread["totalTurns"] = json!(projection.total_turns);
        Ok(json!({"thread":thread}))
    }

    fn launch(&self, gateway: &gateway::Gateway, cwd: &str, session_args: [&str; 2], model: &str, mode: Option<&str>, pin: Option<&str>) -> Result<runner::Launch, String> {
        let cli = gateway::cli(&self.paths, pin)?;
        let mut args: Vec<String> = ["-p", "--verbose", "--input-format", "stream-json", "--output-format", "stream-json",
            "--permission-prompt-tool", "stdio"].iter().map(|s| s.to_string()).collect();
        args.extend(session_args.iter().map(|s| s.to_string()));
        args.extend(["--model".into(), model.into()]);
        args.extend(["--permission-mode".into(), permission_mode(&self.paths, mode).into()]);
        Ok(runner::Launch { cli, cwd: PathBuf::from(cwd), env: gateway::child_env(gateway), args })
    }

    fn start(&self, params: &Value) -> Result<Value, String> {
        let id = request_id(params)?;
        if let Some(receipt) = self.turns.receipt(id) {
            return Ok(receipt);
        }
        let message = message::Message::parse(params, &self.attachments)?;
        #[cfg(unix)]
        let _guard = self.create_lock.lock().map_err(|_| "无法核实会话写入进程")?;
        let session = index::resolve(&self.paths, params["threadId"].as_str().unwrap_or(""))?;
        let queued_msg = runner::QueuedMessage {
            request_id: id.into(),
            text: message.text.clone(),
            image_ids: message.image_ids(),
            content: message.content(),
            created_at: crate::now_ms(),
        };
        if let Some(receipt) = self.turns.enqueue(&self.events, &session.cli_id, queued_msg.clone())? {
            return Ok(receipt);
        }
        if session.transcript.is_none() {
            return Err("电脑上没有这个会话的记录".into());
        }
        if let Some(live) = session.live.as_ref() {
            match self.deliver(&session, live, id, &message.peer_text()?) {
                Ok(receipt) => return Ok(receipt),
                Err(err) => {
                    // If the desktop worker exited while we tried to connect to its stale socket,
                    // fall through cleanly to CLI `--resume` instead of failing the user's send.
                    let still_live = index::resolve(&self.paths, &session.id)
                        .ok()
                        .and_then(|s| s.live)
                        .is_some();
                    if still_live || !err.contains("无法连接") {
                        return Err(err);
                    }
                }
            }
        }
        let gateway = gateway::gateway(&self.paths)?;
        let model = gateway.select_model(None, session.model.as_deref())?;
        let launch = self.launch(&gateway, &session.cwd, ["--resume", &session.cli_id], &model,
            session.permission_mode.as_deref(), session.cli_version.as_deref())?;
        self.turns.start(&self.events, &session.cli_id, &session.id, queued_msg, launch.clone(), launch, None)
    }

    /// Hand the message to the process the desktop runs for this session; it
    /// runs (or joins) the turn there and the desktop shows it.
    fn deliver(&self, session: &index::Session, live: &index::Live, id: &str, text: &str) -> Result<Value, String> {
        let transcript = session.transcript.as_deref().ok_or("电脑上没有这个会话的记录")?;
        if inbox::recorded(transcript, id) {
            let receipt = json!({"threadId":session.id,"turnId":id,"accepted":true,"deliveredTo":"desktop","recorded":true});
            self.turns.remember(id, &receipt);
            return Ok(receipt);
        }
        if live.socket.is_some() {
            // Deliver silently over the live session's local UDS inbox without
            // stealing focus or driving the user's Claude Desktop window.
            let mode = session.permission_mode.as_deref();
            if let Some(reason) = inbox::blocked_reason(inbox::inbound(&self.paths, &session.cwd, mode)) {
                return Err(reason.into());
            }
        }
        inbox::deliver(&self.paths, live, id, text)?;
        let mut recorded = false;
        let polls = if live.status == "busy" { 5 } else { 20 };
        for _ in 0..polls {
            recorded = inbox::recorded(transcript, id);
            if recorded {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(150));
        }
        let receipt = json!({"threadId":session.id,"turnId":id,"accepted":true,"deliveredTo":"desktop","recorded":recorded});
        self.turns.remember(id, &receipt);
        Ok(receipt)
    }

    fn create(&self, params: &Value) -> Result<Value, String> {
        let id = request_id(params)?;
        #[cfg(not(unix))]
        if let Some(receipt) = self.turns.receipt(id) {
            return Ok(receipt);
        }
        let message = message::Message::parse(params, &self.attachments)?;
        let sessions = index::sessions(&self.paths, true);
        let layout = sidebar::read(self.paths.app_data.as_deref());
        let group_id = params.get("groupId").filter(|v| !v.is_null())
            .map(|v| v.as_str().filter(|s| !s.is_empty()).ok_or("项目分组编号无效")).transpose()?;
        let target_group = match group_id {
            Some(gid) => {
                let name = layout.manual_section_name(gid).ok_or("所选项目分组在电脑上不存在或已隐藏")?;
                Some((gid, name))
            }
            None => None,
        };
        let requested_cwd = params["cwd"].as_str().unwrap_or("");
        let resolved_cwd = if !requested_cwd.is_empty() {
            requested_cwd.to_string()
        } else if let Some((gid, _)) = target_group {
            layout.section_cwds(gid, &sessions).into_iter().next().ok_or("所选项目分组暂无可用工作目录")?
        } else {
            String::new()
        };
        let cwd = resolved_cwd.as_str();
        if !sessions.iter().any(|s| s.cwd == cwd) || !Path::new(cwd).is_dir() {
            return Err("只能在电脑上已有 Claude 会话的项目目录里新建".into());
        }
        let gateway = gateway::gateway(&self.paths)?;
        let previous = sessions.iter().filter(|s| s.cwd == cwd && !s.archived).find_map(|s| s.model.as_deref());
        let explicit = params.get("model").filter(|v| !v.is_null())
            .map(|v| v.as_str().ok_or("模型名称必须为字符串")).transpose()?;
        let model = gateway.select_model(explicit, previous)?;
        #[cfg(unix)]
        {
            if pending_sync::headless_request(&self.paths, id)?.is_some() || index::legacy_registry(&self.paths)?.iter().any(|e| e["cliSessionId"] == id) {
                return self.create_headless(id, cwd, target_group, &message, &gateway, &model);
            }
            let has_native_state = native_approval::owns(&self.paths, id, cwd)
                || index::imported_session(&self.paths, id)?.is_some()
                || index::creation_writer(&self.paths, id)?.is_some();
            if has_native_state {
                return self.create_native(id, cwd, target_group, &message, &gateway, &model);
            }
            if let Some(receipt) = self.turns.receipt(id) {
                return Ok(receipt);
            }
            #[cfg(target_os = "macos")]
            let use_native = native_mode::can_native_create(
                &self.paths,
                cwd,
                target_group.is_some(),
                (self.ui_ready)(),
                self.page_bridge.is_connected(),
            );
            #[cfg(not(target_os = "macos"))]
            let use_native = (self.ui_ready)() || self.page_bridge.is_connected();
            if use_native {
                self.create_native(id, cwd, target_group, &message, &gateway, &model)
            } else {
                self.create_headless(id, cwd, target_group, &message, &gateway, &model)
            }
        }
        #[cfg(not(unix))]
        {
            let thread_id = format!("cli:{id}");
            let registered = index::read_registry(&self.paths).iter().any(|e| e["cliSessionId"] == id);
            if index::find_transcript(&self.paths, id, cwd).is_some() {
                if registered {
                    let receipt = json!({"threadId":thread_id,"turnId":id,"groupId":group_id,"accepted":true});
                    self.turns.remember(id, &receipt);
                    return Ok(receipt);
                }
                return Err("此请求编号已被其他 Claude 会话使用".into());
            }
            let launch = self.launch(&gateway, cwd, ["--session-id", id], &model, None, None)?;
            let resume_launch = self.launch(&gateway, cwd, ["--resume", id], &model, None, None)?;
            let title = projection::truncate(if message.text.is_empty() { "图片" } else { &message.text }, 60);
            index::remember(&self.paths, id, cwd, &model, &title, group_id)?;
            let queued_msg = runner::QueuedMessage {
                request_id: id.into(),
                text: message.text.clone(),
                image_ids: message.image_ids(),
                content: message.content(),
                created_at: crate::now_ms(),
            };
            // Only Claude Desktop's own index makes the session appear in its sidebar;
            // import via `claude://resume` once the CLI process exits so two writers never race.
            let (paths, adopter, events) = (self.paths.clone(), self.adopter.clone(), self.events.clone());
            let (session_id, folder) = (id.to_string(), cwd.to_string());
            let after: runner::AfterExit = Box::new(move || {
                if index::find_transcript(&paths, &session_id, &folder).is_none() {
                    return;
                }
                let result = adopter(&session_id);
                events.push(json!({"method":"claude/event","params":{"threadId":format!("cli:{session_id}"),"kind":"desktopImport",
                    "accepted":result.is_ok(),"error":result.err()}}));
            });
            let mut receipt = self.turns.start(&self.events, id, &thread_id, queued_msg, launch, resume_launch, Some(after))?;
            receipt["groupId"] = json!(group_id);
            self.turns.remember(id, &receipt);
            Ok(receipt)
        }
    }

    #[cfg(test)]
    fn set_adopter(&mut self, adopter: Adopter) {
        self.adopter = adopter;
    }

    #[cfg(all(test, unix))]
    fn set_ui_ready(&mut self, ui_ready: UiReady) {
        self.ui_ready = ui_ready;
    }

    #[cfg(all(test, unix))]
    fn set_page_bridge(&mut self, bridge: page_bridge::PageBridge) {
        self.page_bridge = bridge;
    }

    #[cfg(all(test, unix))]
    fn reconcile_pending_once(&self) -> bool {
        pending_sync::reconcile_pass(
            &self.paths,
            &self.turns,
            &self.events,
            &self.create_lock,
            &self.adopter,
            self.ui_ready.as_ref(),
            &self.page_bridge,
        )
    }
}
