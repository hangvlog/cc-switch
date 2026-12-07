//! Streaming reader for arbitrarily large Claude Code JSONL transcripts.
//! Reads one line at a time, skips non-chain records without JSON parsing,
//! and immediately discards tool payloads, thinking blocks, and raw image
//! base64 so multi-hundred-MB transcripts project with minimal memory.
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs::File,
    io::{BufRead, BufReader, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
};

const MAX_CACHED_FILES: usize = 16;

#[derive(Default)]
struct CachedTranscript {
    offset: u64,
    records: Vec<Value>,
    access_seq: u64,
}

#[derive(Default)]
struct TranscriptCache {
    seq: u64,
    files: HashMap<PathBuf, CachedTranscript>,
}

fn cache() -> &'static Mutex<TranscriptCache> {
    static CACHE: OnceLock<Mutex<TranscriptCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(TranscriptCache::default()))
}

fn compact_content(kind: &str, content: &Value) -> Value {
    if let Some(s) = content.as_str() {
        return Value::String(s.to_owned());
    }
    let Some(blocks) = content.as_array() else {
        return Value::Null;
    };
    if kind == "user" && blocks.iter().any(|b| b["type"] == "tool_result") {
        return json!([{"type": "tool_result"}]);
    }
    let mut out = Vec::new();
    let mut images = 0usize;
    for b in blocks {
        match b["type"].as_str() {
            Some("text") => {
                if let Some(t) = b["text"].as_str() {
                    if !t.is_empty() {
                        out.push(json!({"type": "text", "text": t}));
                    }
                }
            }
            Some("image") if kind == "user" && images < 4 => {
                images += 1;
                let id = b["source"]["data"]
                    .as_str()
                    .filter(|s| s.len() <= 7_000_000)
                    .and_then(|s| STANDARD.decode(s).ok())
                    .map(|bytes| format!("{:x}", Sha256::digest(bytes)));
                match id {
                    Some(id) => out.push(json!({"type": "image", "clawkitImageId": id})),
                    None => out.push(json!({"type": "image"})),
                }
            }
            _ => {}
        }
    }
    Value::Array(out)
}

fn slim_record(record: &Value) -> Option<Value> {
    let uuid = record["uuid"].as_str()?;
    let kind = record["type"].as_str().unwrap_or("");
    let mut obj = serde_json::Map::new();
    obj.insert("type".into(), json!(kind));
    obj.insert("uuid".into(), json!(uuid));
    if let Some(p) = record["parentUuid"].as_str() {
        obj.insert("parentUuid".into(), json!(p));
    }
    if let Some(lp) = record["logicalParentUuid"].as_str() {
        obj.insert("logicalParentUuid".into(), json!(lp));
    }
    if record["isSidechain"] == true {
        obj.insert("isSidechain".into(), json!(true));
    }
    if record["isMeta"] == true {
        obj.insert("isMeta".into(), json!(true));
    }
    if record["isCompactSummary"] == true {
        obj.insert("isCompactSummary".into(), json!(true));
    }
    if let Some(ts) = record["timestamp"].as_str() {
        obj.insert("timestamp".into(), json!(ts));
    }
    if !record["origin"].is_null() {
        obj.insert("origin".into(), record["origin"].clone());
    }
    match kind {
        "user" | "assistant" => {
            if let Some(msg) = record["message"].as_object() {
                let role = msg.get("role").and_then(Value::as_str).unwrap_or(kind);
                let content = msg
                    .get("content")
                    .map(|c| compact_content(kind, c))
                    .unwrap_or(Value::Null);
                obj.insert("message".into(), json!({"role": role, "content": content}));
            }
        }
        "attachment" if record["attachment"]["type"] == "queued_command" => {
            let att = &record["attachment"];
            obj.insert(
                "attachment".into(),
                json!({
                    "type": "queued_command",
                    "prompt": att["prompt"].as_str().unwrap_or(""),
                    "origin": att["origin"],
                }),
            );
        }
        _ => {}
    }
    Some(Value::Object(obj))
}

fn read_range(path: &Path, start: u64) -> Result<(u64, Vec<Value>, Option<Value>), String> {
    let mut file = File::open(path).map_err(|_| "会话记录不可读")?;
    file.seek(SeekFrom::Start(start)).map_err(|_| "会话记录不可读")?;
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let mut line = String::new();
    let mut offset = start;
    let mut complete_records = Vec::new();
    let mut trailing = None;
    loop {
        line.clear();
        let n = reader.read_line(&mut line).map_err(|_| "会话记录不可读")?;
        if n == 0 {
            break;
        }
        let complete = line.ends_with('\n');
        let parsed = if line.contains("\"uuid\"") {
            serde_json::from_str::<Value>(&line).ok().and_then(|raw| slim_record(&raw))
        } else {
            None
        };
        if complete {
            offset += n as u64;
            if let Some(slim) = parsed {
                complete_records.push(slim);
            }
        } else {
            trailing = parsed;
            break;
        }
        if line.capacity() > 1024 * 1024 {
            line = String::new();
        }
    }
    Ok((offset, complete_records, trailing))
}

/// Stream a JSONL transcript of any size into compact chain records,
/// incrementally reusing previously parsed lines across polls.
pub fn read_slim_records(path: &Path) -> Result<Vec<Value>, String> {
    let len = path.metadata().map_err(|_| "会话记录不可读")?.len();
    let key = path.to_path_buf();
    let mut state = cache().lock().map_err(|_| "会话记录缓存不可用")?;
    state.seq = state.seq.wrapping_add(1);
    let seq = state.seq;
    if !state.files.contains_key(&key) && state.files.len() >= MAX_CACHED_FILES {
        if let Some(oldest) = state.files.iter().min_by_key(|(_, e)| e.access_seq).map(|(k, _)| k.clone()) {
            state.files.remove(&oldest);
        }
    }
    let entry = state.files.entry(key).or_default();
    entry.access_seq = seq;
    if len < entry.offset {
        entry.offset = 0;
        entry.records.clear();
    }
    let mut records = entry.records.clone();
    let start = entry.offset;
    drop(state);
    // Parse newly appended bytes outside the lock so concurrent reads don't block.
    let (new_offset, appended, trailing) = read_range(path, start)?;
    if new_offset > start {
        if let Ok(mut state) = cache().lock() {
            if let Some(entry) = state.files.get_mut(path) {
                if entry.offset == start {
                    entry.offset = new_offset;
                    entry.records.extend(appended.iter().cloned());
                }
            }
        }
    }
    records.extend(appended);
    if let Some(last) = trailing {
        records.push(last);
    }
    Ok(records)
}
