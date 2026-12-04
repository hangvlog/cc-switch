//! Claude Code transcript (jsonl) -> the turn/item shapes the phone renders.
//! Only user and assistant content leaves this module: other record types
//! carry the system prompt, attachments and cost state.
use serde_json::{json, Value};
use std::{collections::HashMap, fs, path::Path};

const MAX_TRANSCRIPT: u64 = 64 * 1024 * 1024;
const MAX_TEXT: usize = 8000;
const MAX_OUTPUT: usize = 4000;
const FILE_TOOLS: [&str; 4] = ["Edit", "Write", "MultiEdit", "NotebookEdit"];
const COMMAND_TOOLS: [&str; 2] = ["Bash", "PowerShell"];

/// Known Claude Code harness/context wrapper tags; normal user HTML/XML tags
/// (e.g. `<div>`, `<button>`) are not listed and remain visible.
const INJECTED_TAGS: &[&str] = &[
    "system-reminder", "system_reminder", "task-notification", "agent-notification",
    "bash-notification", "command-name", "command-message", "command-args",
    "local-command-stdout", "local-command-stderr", "local-command-caveat",
    "bash-input", "bash-stdout", "bash-stderr", "bash-exit-code",
    "agent-message", "teammate-message", "cross-session-message", "coordinator-relay",
    "remote-review", "slack-ping", "slack-tag-message", "channel", "tick",
    "fetched-web-content", "untrusted-widget-state", "voice-call-talk",
    "persisted-output", "user-prompt-submit-hook", "tool_use_error",
    "sandbox_violations", "function_results", "total_tokens",
    "ide_opened_file", "ide_selection", "ide_diagnostics", "terminal-selection",
    "fork-boilerplate", "ci-monitor-event", "side-sessions-event",
    "github-webhook-activity", "available-deferred-tools", "new-diagnostics",
    "critical_user_preferences_reminder", "mcp-resource", "mcp-resource-update",
    "mcp-polling-update", "uploaded_files", "browser-output", "browser_instruction",
    "cu_window_hints", "sync_sources", "widget_context_hint", "no-action-needed",
    "comprehensive-mode-instructions", "launch-selected-element",
    "mobile-simulator-selected-element", "preview-annotation-context",
    "github_issue", "slack_context", "connected_office_files", "pr-created",
    "untrusted-comment", "untrusted-document", "cowritten-artifact-html",
    "artifact-file-content", "artifact-content-authored-by-others",
    "artifact-origin-notes", "artifact-stored-declaration", "artifact-type-instructions",
];

pub fn clip(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.into();
    }
    let mut end = limit;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n…（已截断 {} 字节）", &text[..end], text.len() - end)
}

/// Short labels (titles, previews): cut on a char boundary with an ellipsis.
pub fn truncate(text: &str, limit: usize) -> String {
    let text = text.trim();
    if text.len() <= limit {
        return text.into();
    }
    let mut end = limit;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", text[..end].trim_end())
}

pub fn read_records(path: &Path) -> Result<Vec<Value>, String> {
    let size = fs::metadata(path).map_err(|_| "会话记录不可读")?.len();
    if size > MAX_TRANSCRIPT {
        return Err("会话记录过大，请在电脑上查看".into());
    }
    let text = fs::read_to_string(path).map_err(|_| "会话记录不可读")?;
    Ok(text.lines().filter_map(|line| serde_json::from_str(line).ok()).collect())
}

fn conversational(record: &Value) -> bool {
    matches!(record["type"].as_str(), Some("user" | "assistant")) && record["isSidechain"] != true
}

/// The branch `--resume` continues. Two writers on one session leave the
/// other branch orphaned; it must not be shown as part of the conversation.
/// A record lost to a failed write leaves a dangling parent: continue from
/// the record written just before it. Compaction boundaries link through
/// `logicalParentUuid`.
pub fn active_chain(records: &[Value]) -> Vec<&Value> {
    let index: HashMap<&str, usize> = records.iter().enumerate().filter_map(|(i, r)| Some((r["uuid"].as_str()?, i))).collect();
    let mut chain = std::collections::HashSet::new();
    let mut position = records.iter().rposition(|r| conversational(r) && r["uuid"].is_string());
    while let Some(i) = position {
        let record = &records[i];
        if !chain.insert(record["uuid"].as_str().unwrap_or_default()) {
            break;
        }
        position = match record["parentUuid"].as_str().or(record["logicalParentUuid"].as_str()) {
            None => None,
            Some(parent) => index.get(parent).copied()
                .or_else(|| records[..i].iter().rposition(|r| r["uuid"].is_string() && r["isSidechain"] != true)),
        };
    }
    records.iter().filter(|r| r["uuid"].as_str().is_some_and(|id| chain.contains(id))).collect()
}

/// A block the app wraps in known harness tags (`<system-reminder>…`,
/// `<task-notification>…`, `<command-name>…`) is context the desktop added,
/// not what you typed; it can carry CLAUDE.md and must not reach the phone.
fn injected(text: &str) -> bool {
    let text = text.trim();
    let Some(rest) = text.strip_prefix('<') else { return false };
    let Some(close) = rest.find('>') else { return false };
    let header = &rest[..close];
    let tag = header.split(|c: char| c.is_ascii_whitespace()).next().unwrap_or("");
    INJECTED_TAGS.contains(&tag)
        && text.ends_with('>')
        && text.contains(&format!("</{tag}>"))
}

fn typed(text: &str) -> bool {
    !injected(text) && !text.trim_start().starts_with("[Request interrupted by user")
}

pub fn user_text(content: &Value) -> Option<String> {
    if let Some(text) = content.as_str() {
        return typed(text).then(|| text.into());
    }
    let blocks = content.as_array()?;
    if blocks.iter().any(|b| b["type"] == "tool_result") {
        return None;
    }
    let text: Vec<&str> = blocks.iter().filter(|b| b["type"] == "text").filter_map(|b| b["text"].as_str()).filter(|t| typed(t)).collect();
    if text.is_empty() && blocks.iter().any(|b| b["type"] == "image") { return Some(String::new()); }
    (!text.is_empty()).then(|| text.join("\n"))
}

const PEER_HEADER: &str = "Another Claude session sent a message";
const PEER_FOOTER: &str = "\n\nThis came from another Claude session";

/// What you typed on the phone, delivered through the desktop session's inbox:
/// a turn-starting `user` record (wrapped in the CLI's peer notice) or a
/// `queued_command` attachment when it joined a running turn.
fn peer_record(record: &Value) -> Option<(&Value, &str)> {
    let (origin, text) = match record["type"].as_str() {
        Some("user") => (&record["origin"], record["message"]["content"].as_str()?),
        Some("attachment") if record["attachment"]["type"] == "queued_command" => (&record["attachment"]["origin"], record["attachment"]["prompt"].as_str()?),
        _ => return None,
    };
    if origin["kind"] != "peer" || origin["from"].as_str() != Some(super::inbox::FROM) {
        return None;
    }
    let body = match text.strip_prefix(PEER_HEADER).and_then(|rest| rest.split_once('\n')) {
        Some((_, rest)) => rest.rsplit_once(PEER_FOOTER).map_or(rest, |(head, _)| head),
        None => text,
    };
    let body = body.trim_end();
    (!body.is_empty()).then_some((origin, body))
}

pub(super) fn legacy_peer_request_id(record: &Value) -> Option<&str> {
    let (_, body) = peer_record(record)?;
    super::message::peer_parts(body).2
}

fn phone_text(record: &Value) -> Option<String> {
    let (_, body) = peer_record(record)?;
    let (text, ids, _) = super::message::peer_parts(body);
    Some(if text.trim().is_empty() && !ids.is_empty() { "图片".into() } else { text.trim().into() })
}

fn peer_item(record: &Value) -> Option<Value> {
    let (origin, body) = peer_record(record)?;
    let (text, images, legacy_client) = super::message::peer_parts(body);
    let client = origin["msg_id"].as_str().filter(|v| super::index::is_uuid(v)).or(legacy_client);
    let mut content = Vec::new();
    if !text.trim().is_empty() { content.push(json!({"type":"text","text":clip(text.trim(), MAX_TEXT)})); }
    content.extend(images.into_iter().map(|id| json!({"type":"image","imageId":id})));
    Some(json!({"type":"userMessage","id":record["uuid"],"clientId":client,"content":content}))
}

/// The text of a message you sent, if this record is one.
pub fn sent_text(record: &Value) -> Option<String> {
    phone_text(record).or_else(|| starts_turn(record).then(|| user_text(&record["message"]["content"])).flatten())
}

/// A message you sent: from the desktop composer (`origin.kind == "human"`) or
/// a phone/CLI turn (no origin). Task notifications and summaries are not.
pub fn starts_turn(record: &Value) -> bool {
    if record["type"] == "user" && phone_text(record).is_some() {
        return true;
    }
    record["type"] == "user" && record["isMeta"] != true && record["isSidechain"] != true && record["isCompactSummary"] != true
        && (record["origin"].is_null() || record["origin"]["kind"] == "human")
        && user_text(&record["message"]["content"]).is_some()
}

fn tool_item(block: &Value) -> Value {
    let name = block["name"].as_str().unwrap_or("");
    let input = &block["input"];
    let id = block["id"].as_str().unwrap_or("");
    if COMMAND_TOOLS.contains(&name) {
        return json!({"type":"commandExecution","id":id,"command":clip(input["command"].as_str().unwrap_or(""),MAX_OUTPUT),"status":"inProgress"});
    }
    if FILE_TOOLS.contains(&name) {
        let path = input["file_path"].as_str().or(input["notebook_path"].as_str()).unwrap_or("");
        let kind = if name == "Write" { "add" } else { "update" };
        return json!({"type":"fileChange","id":id,"changes":[{"path":path,"kind":kind}],"status":"inProgress"});
    }
    json!({"type":"dynamicToolCall","id":id,"tool":name,"arguments":clip(&input.to_string(),1000),"status":"inProgress"})
}

fn result_text(block: &Value) -> String {
    match &block["content"] {
        Value::String(text) => clip(text, MAX_OUTPUT),
        Value::Array(parts) => clip(&parts.iter().filter_map(|p| p["text"].as_str()).collect::<Vec<_>>().join("\n"), MAX_OUTPUT),
        _ => String::new(),
    }
}

/// Items for one user/assistant message. Tool results update `items` in place.
pub fn apply_message(items: &mut Vec<Value>, record_id: &str, role: &str, content: &Value) {
    if role == "user" {
        if let Some(text) = user_text(content) {
            let mut parts = Vec::new();
            if !text.is_empty() { parts.push(json!({"type":"text","text":clip(&text,MAX_TEXT)})); }
            parts.extend(super::message::history_images(content));
            items.push(json!({"type":"userMessage","id":record_id,"content":parts}));
            return;
        }
    }
    let Some(blocks) = content.as_array() else {
        if let Some(text) = content.as_str() {
            items.push(json!({"type":"agentMessage","id":record_id,"text":clip(text,MAX_TEXT)}));
        }
        return;
    };
    for (index, block) in blocks.iter().enumerate() {
        let id = format!("{record_id}:{index}");
        match block["type"].as_str() {
            Some("text") if role == "assistant" => {
                items.push(json!({"type":"agentMessage","id":id,"text":clip(block["text"].as_str().unwrap_or(""),MAX_TEXT)}))
            }
            Some("thinking") if block["thinking"].as_str().is_some_and(|t| !t.trim().is_empty()) => {
                items.push(json!({"type":"reasoning","id":id,"summary":[clip(block["thinking"].as_str().unwrap_or(""),1500)]}))
            }
            Some("tool_use") => items.push(tool_item(block)),
            Some("tool_result") => {
                let target = block["tool_use_id"].as_str().unwrap_or("");
                if let Some(item) = items.iter_mut().rev().find(|i| i["id"] == target) {
                    item["status"] = json!(if block["is_error"] == true { "failed" } else { "completed" });
                    item["aggregatedOutput"] = json!(result_text(block));
                }
            }
            _ => {}
        }
    }
}

fn seconds(timestamp: &Value) -> Option<u64> {
    let text = timestamp.as_str()?;
    // RFC 3339 with milliseconds and a Z suffix, as written by the CLI.
    let (date, time) = text.trim_end_matches('Z').split_once('T')?;
    let mut d = date.split('-').filter_map(|v| v.parse::<i64>().ok());
    let (y, m, day) = (d.next()?, d.next()?, d.next()?);
    let mut t = time.split(':');
    let (h, min) = (t.next()?.parse::<i64>().ok()?, t.next()?.parse::<i64>().ok()?);
    let s = t.next()?.split('.').next()?.parse::<i64>().ok()?;
    let (y, m) = if m <= 2 { (y - 1, m + 9) } else { (y, m - 3) };
    let days = 365 * y + y / 4 - y / 100 + y / 400 + (153 * m + 2) / 5 + day - 1 - 719_468;
    u64::try_from(days * 86_400 + h * 3600 + min * 60 + s).ok()
}

pub struct Projection {
    pub turns: Vec<Value>,
    pub preview: String,
    pub total_turns: usize,
}

pub fn project(records: &[Value], limit: usize, running_turn: Option<&str>, desktop_busy: bool) -> Projection {
    let mut turns: Vec<Value> = Vec::new();
    let mut items: Vec<Value> = Vec::new();
    let mut preview = String::new();
    for record in active_chain(records) {
        if record["type"] == "attachment" {
            // A phone message that joined a running turn.
            if !turns.is_empty() {
                if let Some(item) = peer_item(record) { items.push(item); }
            }
            continue;
        }
        if !conversational(record) {
            continue;
        }
        let id = record["uuid"].as_str().unwrap_or("");
        if starts_turn(record) {
            if let Some(turn) = turns.last_mut() {
                turn["items"] = Value::Array(std::mem::take(&mut items));
            }
            if preview.is_empty() {
                preview = truncate(&sent_text(record).unwrap_or_default(), 160);
            }
            turns.push(json!({"id":id,"status":"completed","items":[],"startedAt":seconds(&record["timestamp"])}));
        }
        if turns.is_empty() {
            continue;
        }
        let role = record["message"]["role"].as_str().unwrap_or(record["type"].as_str().unwrap_or(""));
        // Only tool results ride on user records that do not start a turn.
        if role == "user" && !starts_turn(record) && !record["message"]["content"].as_array().is_some_and(|b| b.iter().any(|b| b["type"] == "tool_result")) {
            continue;
        }
        match peer_item(record) {
            Some(item) => items.push(item),
            None => apply_message(&mut items, id, role, &record["message"]["content"]),
        }
        turns.last_mut().unwrap()["completedAt"] = json!(seconds(&record["timestamp"]));
    }
    if let Some(turn) = turns.last_mut() {
        turn["items"] = Value::Array(items);
        if running_turn.is_some() || desktop_busy {
            turn["status"] = json!("inProgress");
        }
        if let Some(running) = running_turn {
            turn["clawkitTurnId"] = json!(running);
        }
    }
    let total_turns = turns.len();
    let start = total_turns.saturating_sub(limit.max(1));
    Projection { turns: turns.split_off(start), preview, total_turns }
}

#[cfg(test)]
#[path = "projection_tests.rs"]
mod tests;
