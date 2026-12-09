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
#[cfg(unix)]
pub use native_approval::maybe_run_hook;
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

pub struct Claude {
    paths: Paths,
    attachments: crate::attachments::Attachments,
    events: ClaudeEvents,
    turns: runner::Turns,
    search: search::Search,
    adopter: Adopter,
    #[cfg(unix)]
    create_lock: Mutex<()>,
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
        let paths = Paths::detect(storage);
        // Resolving the login-shell PATH and initial transcript tail timestamps
        // can take seconds on cold start; warm both off the RPC path.
        let warm_paths = paths.clone();
        std::thread::spawn(move || {
            let _ = gateway::shell_path();
            let _ = index::sessions_with_archived_meta(&warm_paths, false);
        });
        Self::with_paths(paths, attachments)
    }

    pub fn with_paths(paths: Paths, attachments: crate::attachments::Attachments) -> Self {
        Self {
            paths, attachments, events: ClaudeEvents::default(), turns: runner::Turns::default(), search: search::Search::default(),
            #[cfg(unix)]
            create_lock: Mutex::new(()),
            adopter: std::sync::Arc::new(adopt::open),
        }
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
        match self.readiness() {
            Ok(models) => json!({"available":true,"imageAttachments":true,"clientMessageId":true,"messageQueue":true,"protocolVersion":1,"models":models}),
            Err(reason) => json!({"available":false,"protocolVersion":1,"reason":reason}),
        }
    }

    pub fn dispatch(&self, method: &str, params: &Value) -> Result<Value, String> {
        match method {
            "claude/status" => Ok(self.capability()),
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
        // An open desktop session runs its own process; messages go to its inbox.
        let desktop = session.live.as_ref().filter(|l| cfg!(unix) && l.socket.is_some() && running.is_none());
        let blocked = desktop.and_then(|_| inbox::blocked_reason(inbox::inbound(&self.paths, &session.cwd, session.permission_mode.as_deref())));
        let desktop = desktop.filter(|_| blocked.is_none());
        let desktop_busy = desktop.is_some_and(|l| l.status == "busy");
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
        let waiting = session.waiting || desktop.is_some_and(|l| l.status == "waiting");
        let status = if running.is_some() || desktop_busy { "running" } else if desktop.is_some() { "desktop-live" } else if waiting { "running" } else if session.live.is_some() { "desktop-open" } else { "idle" };
        let active_turn = running.as_ref().map(|r| r.active_turn_id()).or_else(|| desktop_busy.then(|| format!("desktop:{}", session.live.as_ref().map_or(0, |l| l.pid))));
        json!({
            "id":session.id,"engine":"claude","cliSessionId":session.cli_id,
            "name":(!session.title.is_empty()).then_some(&session.title),"preview":"","cwd":session.cwd,
            "createdAt":session.created_at / 1000,"updatedAt":session.updated_at() / 1000,"updatedAtMs":session.updated_at(),
            "model":session.model,"archived":session.archived,"turns":[],
            "status":{"type":if active_turn.is_some() {"active"} else {"idle"}},
            "desktop":{
                "source":"claude-desktop","observedAt":crate::now_ms(),
                "status":status,
                "live":session.live.as_ref().map(|l| json!({"pid":l.pid,"status":l.status})),
                "canSend":can_send,"reason":reason,"canInterrupt":running.is_some(),
                // Both busy desktop sessions and bridge-run sessions accept follow-up messages while running.
                "canSteer":desktop_busy || can_queue,
                "canQueue":can_queue,
                "queuedCount":running.as_ref().map(|r| r.queued_len()).unwrap_or(0),
                "deliversToDesktop":desktop.is_some(),
                "activeTurnId":active_turn,
                "approvals":approvals,
                "model":session.model,
                "turnEndedAt":session.turn_ended_at,"focusedAt":session.focused_at,"waitingOnDesktop":waiting,
            }
        })
    }

    pub fn is_read_only(method: &str) -> bool {
        matches!(method, "claude/status" | "claude/thread/list" | "claude/thread/read")
    }

    pub fn handle_read(&self, request: Value, enabled: &std::sync::atomic::AtomicBool) -> Option<Value> {
        let method = request["method"].as_str()?;
        if !Self::is_read_only(method) {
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
            Err(message) => json!({"id":id,"error":{"code":-32001,"message":message,"data":{"notSent":false}}}),
        })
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
        let mut ranked: Vec<(u8, u64, &str, Value)> = sessions.iter().map(|s| {
            let mut summary = self.summary(s, None);
            summary["parentId"] = json!(parents.get(s.id.as_str()));
            summary["forkedFrom"] = json!(s.forked_from);
            summary["lineage"] = json!(s.lineage);
            summary["groupId"] = json!(layout.resolved_group(&s.id, &parents).or_else(|| s.group_id.clone()));
            summary["pinned"] = json!(layout.pinned.contains(&s.id));
            let waiting = summary["desktop"]["waitingOnDesktop"] == true
                || summary["desktop"]["approvals"].as_array().is_some_and(|a| !a.is_empty());
            let active = summary["desktop"]["status"] == "running"
                || summary["desktop"]["live"]["status"] == "busy";
            let rank = if waiting { 0 } else if active { 1 } else { 2 };
            (rank, s.updated_at(), s.id.as_str(), summary)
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
        // After the desktop imports a phone-created session, keep the id the phone asked for.
        thread["id"] = json!(params["threadId"]);
        thread["groupId"] = json!(layout.assignments.get(&session.id).cloned().or_else(|| session.group_id.clone()));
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
            return self.deliver(&session, live, id, &message.peer_text()?);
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
            self.create_native(id, cwd, target_group, &message, &gateway, &model)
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
}
