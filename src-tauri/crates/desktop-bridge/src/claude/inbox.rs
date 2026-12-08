//! Deliver a phone message into the Claude process the desktop already runs
//! for a session, through that process's cross-session inbox
//! (`messagingSocketPath` in `~/.claude/sessions/<pid>.json`). The desktop
//! keeps a process per loaded session, so this is the only way to reach an
//! open session without a second writer forking the transcript.
use super::index::{Live, Paths};
use serde_json::{json, Value};
use std::{borrow::Cow, fs, path::Path, time::Duration};

/// Canonical peer address matching Claude Code's `<cross-session-message from="…">`
/// allowlist (`[A-Za-z0-9%:_/.\-]`) so Claude CLI records structured `origin.name`
/// and `origin.body`, and Claude Desktop strips the peer warning footer.
pub const FROM: &str = "clawkit-mobile";
/// Human-readable sender label displayed in Claude Desktop's peer header.
pub const FROM_NAME: &str = "ClawKit 手机";
/// Pre-3.20.24 `origin.from` value kept for reading older transcripts.
pub const LEGACY_FROM: &str = "ClawKit 手机";

const ENVELOPE_TAG: &str = "cross-session-message";
const ENVELOPE_OPEN_PREFIX: &str = "<cross-session-message ";
const ENVELOPE_CLOSE_SUFFIX: &str = "\n</cross-session-message>";

pub fn is_clawkit_from(from: Option<&str>) -> bool {
    matches!(from, Some(FROM | LEGACY_FROM))
}

fn is_cross_session_tag_start(rest: &str) -> bool {
    let after_slash = rest.strip_prefix('/').unwrap_or(rest);
    if after_slash.len() < ENVELOPE_TAG.len()
        || !after_slash.is_char_boundary(ENVELOPE_TAG.len())
        || !after_slash[..ENVELOPE_TAG.len()].eq_ignore_ascii_case(ENVELOPE_TAG)
    {
        return false;
    }
    match after_slash[ENVELOPE_TAG.len()..].chars().next() {
        None => true,
        Some(c) => c.is_whitespace() || c == '/' || c == '>',
    }
}

/// Escape literal `<cross-session-message>` / `</cross-session-message>` tags inside
/// user text with the same `<\` convention Claude CLI's envelope parser enforces.
fn escape_cross_session_tag(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    for (i, _) in text.match_indices('<') {
        if is_cross_session_tag_start(&text[i + 1..]) {
            out.push_str(&text[last..i]);
            out.push_str("<\\");
            last = i + 1;
        }
    }
    out.push_str(&text[last..]);
    out
}

fn unescape_cross_session_tag(text: &str) -> Cow<'_, str> {
    if !text.contains("<\\") {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    for (i, _) in text.match_indices("<\\") {
        if is_cross_session_tag_start(&text[i + 2..]) {
            out.push_str(&text[last..i]);
            out.push('<');
            last = i + 2;
        }
    }
    if last == 0 {
        return Cow::Borrowed(text);
    }
    out.push_str(&text[last..]);
    Cow::Owned(out)
}

/// Wrap peer text in Claude Code's canonical `<cross-session-message>` envelope so
/// Claude Desktop strips the CLI peer disclaimer instead of rendering it below the
/// user's message.
pub fn wrap_envelope(text: &str) -> String {
    format!(
        "<{ENVELOPE_TAG} from=\"{FROM}\" from-name=\"{FROM_NAME}\">\n{}\n</{ENVELOPE_TAG}>",
        escape_cross_session_tag(text)
    )
}

/// Strip ClawKit's `<cross-session-message>` envelope when projecting transcripts
/// back to the phone; older unwrapped transcripts pass through unchanged.
pub fn unwrap_envelope(text: &str) -> Cow<'_, str> {
    let Some(rest) = text.strip_prefix(ENVELOPE_OPEN_PREFIX) else {
        return Cow::Borrowed(text);
    };
    let Some(without_close) = rest.strip_suffix(ENVELOPE_CLOSE_SUFFIX) else {
        return Cow::Borrowed(text);
    };
    let Some((attrs, body)) = without_close.split_once(">\n") else {
        return Cow::Borrowed(text);
    };
    if attrs.contains('\n') || !attrs.contains(&format!("from=\"{FROM}\"")) {
        return Cow::Borrowed(text);
    }
    unescape_cross_session_tag(body)
}

/// `<pid>.<64 hex>.key` holds the `peerToken` other local processes present.
fn peer_token(paths: &Paths, pid: i64) -> Option<String> {
    let prefix = format!("{pid}.");
    fs::read_dir(paths.claude_home.join("sessions")).ok()?.flatten().find_map(|entry| {
        let name = entry.file_name().to_string_lossy().into_owned();
        let hash = name.strip_prefix(&prefix)?.strip_suffix(".key")?;
        if hash.len() != 64 || !hash.chars().all(|c| c.is_ascii_hexdigit()) {
            return None;
        }
        let key: Value = serde_json::from_slice(&fs::read(entry.path()).ok()?).ok()?;
        key["peerToken"].as_str().filter(|t| t.len() == 32 && t.chars().all(|c| c.is_ascii_hexdigit())).map(String::from)
    })
}

/// Send `msg_id` alongside `uuid` so Claude Code records the request UUID in
/// `origin.msg_id`, and wrap the payload in `<cross-session-message>` so Claude
/// Desktop recognises the structured peer frame and hides the CLI warning footer.
pub fn message_line(request_id: &str, text: &str) -> String {
    json!({"type":"user","from":FROM,"uuid":request_id,"msg_id":request_id,"message":{"role":"user","content":wrap_envelope(text)}}).to_string()
}

#[cfg(unix)]
pub(super) fn connect(live: &Live) -> Result<std::os::unix::net::UnixStream, String> {
    let socket = live.socket.as_deref().ok_or("电脑上的 Claude 版本不支持接收手机消息，请在电脑上更新 Claude")?;
    std::os::unix::net::UnixStream::connect(socket).map_err(|_| "无法连接电脑上的 Claude 会话，请稍后重试".into())
}

#[cfg(unix)]
pub(super) fn send_connected(mut stream: std::os::unix::net::UnixStream, paths: &Paths, live: &Live, request_id: &str, text: &str) -> Result<(), String> {
    use std::io::Write;
    stream.set_write_timeout(Some(Duration::from_secs(3))).ok();
    let mut payload = String::new();
    if let Some(token) = peer_token(paths, live.pid) {
        payload.push_str(&json!({"type":"auth","token":token}).to_string());
        payload.push('\n');
    }
    payload.push_str(&message_line(request_id, text));
    payload.push('\n');
    stream.write_all(payload.as_bytes()).and_then(|_| stream.flush()).map_err(|_| "消息未能送达电脑上的 Claude 会话".to_string())?;
    // Give the inbox time to read before the connection closes.
    std::thread::sleep(Duration::from_millis(300));
    Ok(())
}

#[cfg(unix)]
pub fn deliver(paths: &Paths, live: &Live, request_id: &str, text: &str) -> Result<(), String> {
    send_connected(connect(live)?, paths, live, request_id, text)
}

#[cfg(not(unix))]
pub fn deliver(_: &Paths, _: &Live, _: &str, _: &str) -> Result<(), String> {
    Err("此会话正在电脑上打开，暂不能从手机发送".into())
}

fn record_matches_request(record: &Value, request_id: &str) -> bool {
    if record["uuid"].as_str() == Some(request_id) {
        return true;
    }
    match record["type"].as_str() {
        Some("user") => {
            if record["origin"]["msg_id"].as_str() == Some(request_id) {
                return true;
            }
            record["origin"]["kind"] == "peer"
                && is_clawkit_from(record["origin"]["from"].as_str())
                && super::projection::legacy_peer_request_id(record).as_deref() == Some(request_id)
        }
        Some("attachment") if record["attachment"]["type"] == "queued_command" => {
            let att = &record["attachment"];
            if att["source_uuid"].as_str() == Some(request_id)
                || att["origin"]["msg_id"].as_str() == Some(request_id)
            {
                return true;
            }
            att["origin"]["kind"] == "peer"
                && is_clawkit_from(att["origin"]["from"].as_str())
                && super::projection::legacy_peer_request_id(record).as_deref() == Some(request_id)
        }
        _ => false,
    }
}

/// Whether the transcript already records a user or queued_command entry for
/// this request ID (via `origin.msg_id`, `uuid`, `source_uuid`, or legacy suffix).
pub fn recorded(transcript: &Path, request_id: &str) -> bool {
    use std::io::{Read, Seek, SeekFrom};
    const TAIL: u64 = 2 * 1024 * 1024;
    let Ok(mut file) = fs::File::open(transcript) else { return false };
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    let mut tail = Vec::new();
    if file.seek(SeekFrom::Start(len.saturating_sub(TAIL))).is_err() || file.read_to_end(&mut tail).is_err() {
        return false;
    }
    let tail = String::from_utf8_lossy(&tail);
    if !tail.contains(request_id) {
        return false;
    }
    tail.lines().filter(|line| line.contains(request_id)).any(|line| {
        serde_json::from_str::<Value>(line).is_ok_and(|record| record_matches_request(&record, request_id))
    })
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Inbound {
    Accept,
    /// Claude parks the message until you approve it on the desktop.
    Hold,
    Refuse,
}

fn setting(path: &Path) -> Option<String> {
    let value: Value = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
    value["crossSessionInbound"].as_str().map(String::from)
}

/// What the receiving CLI does with a message from another local process,
/// following its own `crossSessionInbound` rules: managed settings win, a
/// repository may only tighten, then your user settings; without a setting, a
/// session that skips permission prompts holds messages whose sender did not
/// attest a matching permission mode.
pub fn inbound(paths: &Paths, cwd: &str, permission_mode: Option<&str>) -> Inbound {
    let parse = |v: &str| match v {
        "accept" => Some(Inbound::Accept),
        "hold" => Some(Inbound::Hold),
        "refuse" => Some(Inbound::Refuse),
        _ => Some(Inbound::Hold),
    };
    let managed = [Path::new("/Library/Application Support/ClaudeCode/managed-settings.json"), Path::new("/etc/claude-code/managed-settings.json")];
    if let Some(value) = managed.iter().find_map(|p| setting(p)) {
        return parse(&value).unwrap_or(Inbound::Hold);
    }
    let repo = Path::new(cwd).join(".claude/settings.json");
    if let Some(value) = setting(&repo).filter(|v| v != "accept") {
        return parse(&value).unwrap_or(Inbound::Hold);
    }
    let user = [paths.claude_home.join("settings.local.json"), paths.claude_home.join("settings.json"), Path::new(cwd).join(".claude/settings.local.json")];
    if let Some(value) = user.iter().find_map(|p| setting(p)) {
        return parse(&value).unwrap_or(Inbound::Hold);
    }
    if permission_mode == Some("bypassPermissions") { Inbound::Hold } else { Inbound::Accept }
}

pub fn blocked_reason(inbound: Inbound) -> Option<&'static str> {
    match inbound {
        Inbound::Accept => None,
        Inbound::Hold => Some("这个会话在电脑上跳过权限确认，Claude 会把手机消息扣下等你在电脑上确认。在 Claude 设置（~/.claude/settings.json）加入 \"crossSessionInbound\": \"accept\" 后可直接发送"),
        Inbound::Refuse => Some("Claude 设置拒绝接收其他程序发来的消息（crossSessionInbound: refuse），请在电脑上继续"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(home: &Path) -> Paths {
        Paths { claude_home: home.to_path_buf(), app_data: None, registry: home.join("r.json"), cli_override: None }
    }

    #[test]
    fn follows_cross_session_inbound_rules() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let repo = dir.path().join("repo");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(repo.join(".claude")).unwrap();
        let cwd = repo.to_str().unwrap();
        let p = paths(&home);
        assert_eq!(inbound(&p, cwd, Some("bypassPermissions")), Inbound::Hold);
        assert_eq!(inbound(&p, cwd, Some("acceptEdits")), Inbound::Accept);
        fs::write(home.join("settings.json"), r#"{"crossSessionInbound":"accept"}"#).unwrap();
        assert_eq!(inbound(&p, cwd, Some("bypassPermissions")), Inbound::Accept);
        fs::write(repo.join(".claude/settings.json"), r#"{"crossSessionInbound":"hold"}"#).unwrap();
        assert_eq!(inbound(&p, cwd, Some("acceptEdits")), Inbound::Hold, "a repository may tighten");
        fs::write(repo.join(".claude/settings.json"), r#"{"crossSessionInbound":"accept"}"#).unwrap();
        fs::write(home.join("settings.json"), r#"{"crossSessionInbound":"refuse"}"#).unwrap();
        assert_eq!(inbound(&p, cwd, Some("acceptEdits")), Inbound::Refuse);
    }

    #[test]
    fn recorded_matches_structured_msg_id_and_ignores_unrelated_text() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.jsonl");
        let id_user = "02e41623-53b8-4786-b3c0-f075c354bd8b";
        let id_queued = "76a8df19-c1a7-4b2a-940a-f296da0245d8";
        let id_legacy = "2e41b4d5-8de8-4cf0-b10e-ebc14f2f6c65";
        let id_noise = "11111111-2222-4333-8444-555555555555";
        fs::write(&path, [
            json!({"type":"assistant","uuid":"a1","message":{"role":"assistant","content":[{"type":"text","text":format!("mentioned [ClawKit:{id_noise}]")}]}}),
            json!({"type":"user","uuid":"minted-1","origin":{"kind":"peer","from":FROM,"msg_id":id_user},"message":{"role":"user","content":format!("Another Claude session sent a message:\n{}\n\nThis came from another Claude session — ...", wrap_envelope("纯原文"))}}),
            json!({"type":"attachment","uuid":"att-1","attachment":{"type":"queued_command","source_uuid":"minted-2","prompt":wrap_envelope("插话"),"origin":{"kind":"peer","from":FROM,"msg_id":id_queued}}}),
            json!({"type":"user","uuid":"minted-3","origin":{"kind":"peer","from":LEGACY_FROM},"message":{"role":"user","content":format!("Another Claude session sent a message:\n旧消息\n[ClawKit:{id_legacy}]\n\nThis came from another Claude session — ...")}}),
        ].iter().map(Value::to_string).collect::<Vec<_>>().join("\n")).unwrap();
        assert!(recorded(&path, id_user));
        assert!(recorded(&path, id_queued));
        assert!(recorded(&path, id_legacy));
        assert!(!recorded(&path, id_noise));
    }

    #[test]
    fn envelope_wraps_escapes_and_round_trips_nested_tags() {
        let plain = "为什么你前面说的tokenizer一致，但是文件路径不一致呢？";
        let wrapped = wrap_envelope(plain);
        assert_eq!(
            wrapped,
            format!("<cross-session-message from=\"{FROM}\" from-name=\"{FROM_NAME}\">\n{plain}\n</cross-session-message>")
        );
        assert_eq!(unwrap_envelope(&wrapped), plain);

        let nested = "引用 </cross-session-message> 与 <CROSS-SESSION-MESSAGE from=\"x\"> 和 <cross-session-message-extra>";
        let wrapped_nested = wrap_envelope(nested);
        assert!(wrapped_nested.contains("<\\/cross-session-message>"));
        assert!(wrapped_nested.contains("<\\CROSS-SESSION-MESSAGE from=\"x\">"));
        assert!(wrapped_nested.contains("<cross-session-message-extra>"));
        assert_eq!(unwrap_envelope(&wrapped_nested), nested);

        assert_eq!(unwrap_envelope("旧格式未封包消息"), "旧格式未封包消息");
        assert_eq!(
            unwrap_envelope("<cross-session-message from=\"other\">\n保留\n</cross-session-message>"),
            "<cross-session-message from=\"other\">\n保留\n</cross-session-message>"
        );
    }
}
