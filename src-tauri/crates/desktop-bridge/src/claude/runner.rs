//! One phone session run = one CLI process speaking the SDK stream-json
//! protocol, the same one the desktop uses. Queued follow-up messages drain
//! sequentially into the same live process after each `result` (falling back to
//! `--resume` if the process exits during shutdown), and the process exits once
//! the queue is empty so it never keeps a session from being resumed on desktop.
use super::{projection, ClaudeEvents};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, VecDeque},
    io::{BufRead, BufReader, Read, Write},
    path::PathBuf,
    process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const MAX_RECEIPTS: usize = 256;
const MAX_STDERR: usize = 4096;
const MAX_QUEUED: usize = 50;

/// Runs once the turn's process has exited.
pub type AfterExit = Box<dyn FnOnce() + Send>;

#[derive(Clone)]
pub struct Launch {
    pub cli: PathBuf,
    pub cwd: PathBuf,
    pub env: Vec<(String, String)>,
    pub args: Vec<String>,
}

#[derive(Clone)]
pub struct QueuedMessage {
    pub request_id: String,
    pub text: String,
    pub image_ids: Vec<String>,
    pub content: Value,
    pub created_at: u64,
}

impl QueuedMessage {
    pub fn user_item(&self) -> Value {
        let mut parts = Vec::new();
        if !self.text.is_empty() {
            parts.push(json!({"type":"text","text":projection::clip(&self.text, 8000)}));
        }
        for id in &self.image_ids {
            parts.push(json!({"type":"image","imageId":id}));
        }
        json!({"type":"userMessage","id":self.request_id,"clientId":self.request_id,"content":parts})
    }
}

struct QueueState {
    active_turn_id: String,
    active_message: Option<QueuedMessage>,
    queued: VecDeque<QueuedMessage>,
    closing: bool,
    interrupted: bool,
    child_gen: u64,
}

pub struct Running {
    pub thread_id: String,
    stdin: Mutex<Option<ChildStdin>>,
    child: Mutex<Child>,
    approvals: Mutex<Vec<Value>>,
    state: Mutex<QueueState>,
    resume_launch: Launch,
}

impl Running {
    pub fn active_turn_id(&self) -> String {
        self.state.lock().map(|s| s.active_turn_id.clone()).unwrap_or_default()
    }
    pub fn approvals(&self) -> Vec<Value> {
        self.approvals.lock().map(|a| a.clone()).unwrap_or_default()
    }
    pub fn queued_len(&self) -> usize {
        self.state.lock().map(|s| s.queued.len()).unwrap_or(0)
    }
    pub fn queued_items(&self) -> Vec<Value> {
        let Ok(state) = self.state.lock() else { return Vec::new() };
        state.queued.iter().map(|m| json!({
            "id": m.request_id,
            "text": m.text,
            "status": "queued",
            "imageCount": m.image_ids.len(),
            "fileCount": 0,
            "createdAt": m.created_at,
        })).collect()
    }
    pub fn pending_messages(&self) -> Vec<QueuedMessage> {
        let Ok(state) = self.state.lock() else { return Vec::new() };
        let mut out = Vec::with_capacity(state.queued.len() + usize::from(state.active_message.is_some()));
        if let Some(active) = state.active_message.as_ref() {
            out.push(active.clone());
        }
        out.extend(state.queued.iter().cloned());
        out
    }
    fn write(&self, value: &Value) -> Result<(), String> {
        let mut stdin = self.stdin.lock().map_err(|_| "执行状态不可用")?;
        let pipe = stdin.as_mut().ok_or("这次执行已结束")?;
        writeln!(pipe, "{value}").and_then(|_| pipe.flush()).map_err(|_| "无法写入 Claude 进程".into())
    }
}

fn user_line(cli_id: &str, msg: &QueuedMessage) -> Value {
    json!({
        "type": "user",
        "uuid": msg.request_id,
        "session_id": cli_id,
        "parent_tool_use_id": null,
        "origin": {"kind": "human"},
        "message": {"role": "user", "content": msg.content}
    })
}

fn spawn_child(launch: &Launch, cli_id: &str, msg: &QueuedMessage) -> Result<(Child, ChildStdin, ChildStdout, Option<ChildStderr>), String> {
    let mut child = Command::new(&launch.cli).args(&launch.args).current_dir(&launch.cwd)
        .env_clear().envs(launch.env.iter().cloned())
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped())
        .spawn().map_err(|_| "无法启动 Claude Code")?;
    let mut stdin = child.stdin.take().ok_or("无法连接 Claude 进程")?;
    let message = user_line(cli_id, msg);
    if writeln!(stdin, "{message}").and_then(|_| stdin.flush()).is_err() {
        let _ = child.kill();
        let _ = child.wait();
        return Err("消息未能交给 Claude Code，未发送".into());
    }
    let stdout = child.stdout.take().ok_or("无法读取 Claude 进程")?;
    let stderr = child.stderr.take();
    Ok((child, stdin, stdout, stderr))
}

fn spawn_stderr_reader(stderr: Option<ChildStderr>) -> Arc<Mutex<String>> {
    let errors = Arc::new(Mutex::new(String::new()));
    if let Some(mut pipe) = stderr {
        let errors = errors.clone();
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            while let Ok(n) = pipe.read(&mut buf) {
                if n == 0 { break; }
                if let Ok(mut text) = errors.lock() {
                    text.push_str(&String::from_utf8_lossy(&buf[..n]));
                    if text.len() > MAX_STDERR {
                        let cut = text.len() - MAX_STDERR;
                        let cut = (cut..text.len()).find(|i| text.is_char_boundary(*i)).unwrap_or(0);
                        text.drain(..cut);
                    }
                }
            }
        });
    }
    errors
}

#[derive(Clone, Default)]
pub struct Turns {
    running: Arc<Mutex<HashMap<String, Arc<Running>>>>,
    receipts: Arc<Mutex<Vec<(String, Value)>>>,
}

fn event(thread: &str, turn: &str, kind: &str, extra: Value) -> Value {
    let mut params = json!({"threadId":thread,"turnId":turn,"kind":kind});
    if let (Some(target), Some(source)) = (params.as_object_mut(), extra.as_object()) {
        target.extend(source.clone());
    }
    json!({"method":"claude/event","params":params})
}

fn approval_from(request_id: &str, request: &Value) -> Value {
    let tool = request["tool_name"].as_str().unwrap_or("");
    json!({"requestId":request_id,"toolUseId":request["tool_use_id"],"tool":tool,
        "title":request["display_name"].as_str().or(request["title"].as_str()).unwrap_or(tool),
        "description":projection::clip(request["description"].as_str().unwrap_or(""),1000),
        "input":request["input"],"kind":if tool=="AskUserQuestion" {"question"} else {"approval"}})
}

/// AskUserQuestion takes its answers back through the permission response.
pub(super) fn answered_input(input: &Value, answers: &Value) -> Value {
    let mut updated = input.clone();
    let mut map = serde_json::Map::new();
    for (index, question) in input["questions"].as_array().into_iter().flatten().enumerate() {
        let Some(text) = question["question"].as_str() else { continue };
        let picked = answers[index.to_string()]["answers"].as_array().or(answers[text]["answers"].as_array());
        let chosen: Vec<&str> = picked.into_iter().flatten().filter_map(Value::as_str).collect();
        if !chosen.is_empty() {
            map.insert(text.into(), json!(chosen.join(", ")));
        }
    }
    updated["answers"] = Value::Object(map);
    updated
}

impl Turns {
    pub fn running(&self, cli_id: &str) -> Option<Arc<Running>> {
        self.running.lock().ok()?.get(cli_id).cloned()
    }

    pub fn remember(&self, request_id: &str, receipt: &Value) {
        if let Ok(mut receipts) = self.receipts.lock() {
            receipts.retain(|(id, _)| id != request_id);
            if receipts.len() >= MAX_RECEIPTS { receipts.remove(0); }
            receipts.push((request_id.into(), receipt.clone()));
        }
    }

    pub fn receipt(&self, request_id: &str) -> Option<Value> {
        self.receipts.lock().ok()?.iter().find(|(id, _)| id == request_id).map(|(_, v)| v.clone())
    }

    pub fn enqueue(&self, events: &ClaudeEvents, cli_id: &str, msg: QueuedMessage) -> Result<Option<Value>, String> {
        let (thread_id, active_turn_id, req_id, queue_len) = {
            let running = self.running.lock().map_err(|_| "执行状态不可用")?;
            let Some(turn) = running.get(cli_id).cloned() else { return Ok(None); };
            let mut state = turn.state.lock().map_err(|_| "执行状态不可用")?;
            if state.queued.len() >= MAX_QUEUED {
                return Err("排队消息过多，请等待当前任务完成".into());
            }
            state.interrupted = false;
            let req_id = msg.request_id.clone();
            state.queued.push_back(msg);
            (turn.thread_id.clone(), state.active_turn_id.clone(), req_id, state.queued.len())
        };
        let receipt = json!({"threadId":thread_id,"turnId":req_id,"accepted":true,"queued":true,"queuePosition":queue_len});
        self.remember(&req_id, &receipt);
        events.push(event(&thread_id, &active_turn_id, "update", json!({"items":[],"queued":queue_len})));
        Ok(Some(receipt))
    }

    pub fn cancel_queued(&self, events: &ClaudeEvents, cli_id: &str, request_id: &str) -> Result<Value, String> {
        let Some(turn) = self.running(cli_id) else {
            return Ok(json!({"ok":false,"cancelled":false}));
        };
        let (cancelled, active_turn_id, queue_len) = {
            let mut state = turn.state.lock().map_err(|_| "执行状态不可用")?;
            let before = state.queued.len();
            state.queued.retain(|m| m.request_id != request_id);
            (state.queued.len() < before, state.active_turn_id.clone(), state.queued.len())
        };
        if cancelled {
            events.push(event(&turn.thread_id, &active_turn_id, "update", json!({"items":[],"queued":queue_len})));
        }
        Ok(json!({"ok":cancelled,"cancelled":cancelled,"queued":queue_len}))
    }

    pub fn start(&self, events: &ClaudeEvents, cli_id: &str, thread_id: &str, msg: QueuedMessage, launch: Launch, resume_launch: Launch, after: Option<AfterExit>) -> Result<Value, String> {
        let request_id = msg.request_id.clone();
        let mut running = self.running.lock().map_err(|_| "执行状态不可用")?;
        if running.contains_key(cli_id) {
            drop(running);
            if let Some(receipt) = self.enqueue(events, cli_id, msg)? {
                return Ok(receipt);
            }
            return Err("这个会话正在执行，请等待完成或先停止".into());
        }
        let (child, stdin, stdout, stderr) = spawn_child(&launch, cli_id, &msg)?;
        let turn_id = uuid::Uuid::new_v4().to_string();
        let turn = Arc::new(Running {
            thread_id: thread_id.into(),
            stdin: Mutex::new(Some(stdin)),
            child: Mutex::new(child),
            approvals: Mutex::new(Vec::new()),
            state: Mutex::new(QueueState {
                active_turn_id: turn_id.clone(),
                active_message: Some(msg),
                queued: VecDeque::new(),
                closing: false,
                interrupted: false,
                child_gen: 1,
            }),
            resume_launch,
        });
        running.insert(cli_id.into(), turn.clone());
        drop(running);
        let receipt = json!({"threadId":thread_id,"turnId":turn_id,"accepted":true});
        self.remember(&request_id, &receipt);
        events.push(event(thread_id, &turn_id, "started", json!({})));
        let errors = spawn_stderr_reader(stderr);
        let turns = self.clone();
        let events = events.clone();
        let cli_id = cli_id.to_string();
        std::thread::spawn(move || {
            turns.pump(&events, &cli_id, turn, stdout, errors);
            if let Some(after) = after { after(); }
        });
        Ok(receipt)
    }

    fn pump(&self, events: &ClaudeEvents, cli_id: &str, turn: Arc<Running>, mut stdout: ChildStdout, mut errors: Arc<Mutex<String>>) {
        let thread = turn.thread_id.clone();
        let mut in_flight_fallback: Option<QueuedMessage> = None;
        let mut consecutive_empty_respawns: u32 = 0;

        loop {
            let mut current_turn_id = turn.active_turn_id();
            let mut outcome = json!({"status":"failed","error":"Claude Code 未返回结果"});
            let mut saw_any_output = false;

            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                let Ok(message) = serde_json::from_str::<Value>(&line) else { continue };
                saw_any_output = true;
                if let Some(pending) = in_flight_fallback.as_ref() {
                    let starts_pending = matches!(
                        message["type"].as_str(),
                        Some("system" | "assistant" | "control_request" | "result")
                    ) || (message["type"] == "command_lifecycle"
                        && message["command_uuid"].as_str() == Some(pending.request_id.as_str()));
                    if starts_pending {
                        in_flight_fallback = None;
                    }
                }
                consecutive_empty_respawns = 0;
                match message["type"].as_str() {
                    Some("control_request") => {
                        let id = message["request_id"].as_str().unwrap_or("").to_string();
                        let request = &message["request"];
                        if request["subtype"] == "can_use_tool" {
                            let approval = approval_from(&id, request);
                            if let Ok(mut list) = turn.approvals.lock() { list.push(approval.clone()); }
                            events.push(event(&thread, &current_turn_id, "approval", json!({"request":approval})));
                        } else {
                            let _ = turn.write(&json!({"type":"control_response","response":{"subtype":"error","request_id":id,
                                "error":format!("ClawKit 不支持 {}", request["subtype"].as_str().unwrap_or("该请求"))}}));
                        }
                    }
                    Some("control_cancel_request") => {
                        let id = message["request_id"].as_str().unwrap_or("");
                        if let Ok(mut list) = turn.approvals.lock() { list.retain(|a| a["requestId"] != id); }
                        events.push(event(&thread, &current_turn_id, "approvalResolved", json!({"requestId":id})));
                    }
                    Some(kind @ ("assistant" | "user")) if message["parent_tool_use_id"].is_null() => {
                        let mut items = Vec::new();
                        let role = message["message"]["role"].as_str().unwrap_or(kind);
                        projection::apply_message(&mut items, message["uuid"].as_str().unwrap_or(&current_turn_id), role, &message["message"]["content"]);
                        events.push(event(&thread, &current_turn_id, "update", json!({"items":items})));
                    }
                    Some("result") => {
                        let failed = message["is_error"] == true;
                        outcome = json!({"status":if failed {"failed"} else {"completed"},"durationMs":message["duration_ms"],
                            "costUsd":message["total_cost_usd"],"error":if failed {Some(projection::clip(message["result"].as_str().unwrap_or("执行失败"),500))} else {None}});
                        let next = turn.state.lock().ok().and_then(|mut s| {
                            if s.interrupted {
                                s.closing = true;
                                return None;
                            }
                            if let Some(next_msg) = s.queued.pop_front() {
                                let next_turn = uuid::Uuid::new_v4().to_string();
                                s.active_turn_id = next_turn.clone();
                                s.active_message = Some(next_msg.clone());
                                Some((next_msg, next_turn))
                            } else {
                                s.closing = true;
                                None
                            }
                        });
                        if let Some((next_msg, next_turn)) = next {
                            if turn.write(&user_line(cli_id, &next_msg)).is_ok() {
                                current_turn_id = next_turn;
                                in_flight_fallback = Some(next_msg);
                                outcome = json!({"status":"failed","error":"Claude Code 未返回结果"});
                                events.push(event(&thread, &current_turn_id, "started", json!({})));
                                continue;
                            }
                            if let Ok(mut s) = turn.state.lock() {
                                s.queued.push_front(next_msg);
                                s.closing = true;
                            }
                        }
                        break;
                    }
                    _ => {}
                }
            }

            if let Ok(mut stdin) = turn.stdin.lock() { stdin.take(); }
            let deadline = Instant::now() + Duration::from_secs(15);
            loop {
                let done = turn.child.lock().map(|mut c| c.try_wait().ok().flatten().is_some()).unwrap_or(true);
                if done { break; }
                if Instant::now() > deadline { if let Ok(mut c) = turn.child.lock() { let _ = c.kill(); let _ = c.wait(); } break; }
                std::thread::sleep(Duration::from_millis(100));
            }
            if let Ok(mut approvals) = turn.approvals.lock() { approvals.clear(); }

            if let Some(unstarted) = in_flight_fallback.take() {
                if let Ok(mut s) = turn.state.lock() {
                    if !s.interrupted {
                        s.queued.push_front(unstarted);
                    }
                }
            }

            let respawn = {
                let Ok(mut running) = self.running.lock() else { break };
                let next = turn.state.lock().ok().and_then(|mut s| {
                    if s.interrupted {
                        s.queued.clear();
                        return None;
                    }
                    s.queued.pop_front()
                });
                match next {
                    Some(next_msg) if consecutive_empty_respawns < 2 => {
                        match spawn_child(&turn.resume_launch, cli_id, &next_msg) {
                            Ok((new_child, new_stdin, new_stdout, new_stderr)) => {
                                let next_turn = uuid::Uuid::new_v4().to_string();
                                if let Ok(mut s) = turn.state.lock() {
                                    s.closing = false;
                                    s.active_turn_id = next_turn.clone();
                                    s.active_message = Some(next_msg);
                                    s.child_gen = s.child_gen.wrapping_add(1);
                                }
                                if let Ok(mut stdin) = turn.stdin.lock() { *stdin = Some(new_stdin); }
                                if let Ok(mut child) = turn.child.lock() { *child = new_child; }
                                if !saw_any_output {
                                    consecutive_empty_respawns += 1;
                                }
                                Some((next_turn, new_stdout, spawn_stderr_reader(new_stderr)))
                            }
                            Err(err) => {
                                outcome = json!({"status":"failed","error":err});
                                if running.get(cli_id).is_some_and(|r| Arc::ptr_eq(r, &turn)) { running.remove(cli_id); }
                                None
                            }
                        }
                    }
                    _ => {
                        if outcome["status"] == "failed" && outcome["durationMs"].is_null() {
                            let detail = errors.lock().map(|e| e.trim().to_string()).unwrap_or_default();
                            if !detail.is_empty() { outcome["error"] = json!(projection::clip(&detail, 500)); }
                        }
                        if running.get(cli_id).is_some_and(|r| Arc::ptr_eq(r, &turn)) { running.remove(cli_id); }
                        None
                    }
                }
            };

            match respawn {
                Some((next_turn, new_stdout, new_errors)) => {
                    stdout = new_stdout;
                    errors = new_errors;
                    events.push(event(&thread, &next_turn, "started", json!({})));
                }
                None => {
                    events.push(event(&thread, &current_turn_id, "completed", outcome));
                    break;
                }
            }
        }
    }

    pub fn respond(&self, events: &ClaudeEvents, cli_id: &str, request_id: &str, allow: bool, answers: &Value) -> Result<Value, String> {
        let turn = self.running(cli_id).ok_or("这次执行已结束")?;
        let approval = turn.approvals().into_iter().find(|a| a["requestId"] == request_id).ok_or("审批请求已失效")?;
        let decision = if allow {
            let input = if approval["kind"] == "question" { answered_input(&approval["input"], answers) } else { approval["input"].clone() };
            json!({"behavior":"allow","updatedInput":input})
        } else {
            json!({"behavior":"deny","message":"已在 ClawKit 手机端拒绝"})
        };
        turn.write(&json!({"type":"control_response","response":{"subtype":"success","request_id":request_id,"response":decision}}))?;
        if let Ok(mut list) = turn.approvals.lock() { list.retain(|a| a["requestId"] != request_id); }
        events.push(event(&turn.thread_id, &turn.active_turn_id(), "approvalResolved", json!({"requestId":request_id})));
        Ok(json!({"ok":true}))
    }

    pub fn interrupt(&self, cli_id: &str) -> Result<Value, String> {
        let turn = self.running(cli_id).ok_or("没有正在执行的任务")?;
        let child_gen = {
            let mut state = turn.state.lock().map_err(|_| "执行状态不可用")?;
            state.interrupted = true;
            state.queued.clear();
            state.child_gen
        };
        let sent = turn.write(&json!({"type":"control_request","request_id":uuid::Uuid::new_v4().to_string(),"request":{"subtype":"interrupt"}}));
        let running = self.running.clone();
        let key = cli_id.to_string();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(if sent.is_ok() { 8 } else { 0 }));
            let still = running.lock().ok().and_then(|m| m.get(&key).cloned()).filter(|r| Arc::ptr_eq(r, &turn));
            if let Some(turn) = still {
                let same_child = turn.state.lock().is_ok_and(|s| s.child_gen == child_gen && s.interrupted);
                if same_child {
                    if let Ok(mut c) = turn.child.lock() { let _ = c.kill(); }
                }
            }
        });
        Ok(json!({"ok":true}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn question_answers_are_keyed_by_question_text() {
        let input = json!({"questions":[{"question":"Which?","options":[{"label":"A"},{"label":"B"}]}]});
        let updated = answered_input(&input, &json!({"0":{"answers":["B"]}}));
        assert_eq!(updated["answers"]["Which?"], "B");
        assert_eq!(updated["questions"], input["questions"]);
    }

    #[test]
    fn user_line_marks_origin_as_human_for_desktop_transcript_parity() {
        let msg = QueuedMessage {
            request_id: "req-1".into(),
            text: "hello".into(),
            image_ids: vec![],
            content: json!("hello"),
            created_at: 1,
        };
        let line = user_line("cli-1", &msg);
        assert_eq!(line["origin"], json!({"kind": "human"}));
        assert_eq!(line["message"]["role"], "user");
        assert_eq!(line["message"]["content"], "hello");
    }
}
