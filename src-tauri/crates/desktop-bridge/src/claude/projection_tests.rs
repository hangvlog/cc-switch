use super::*;
use std::fs;

fn rec(kind: &str, uuid: &str, parent: Option<&str>, content: Value) -> Value {
    json!({"type":kind,"uuid":uuid,"parentUuid":parent,"timestamp":"2026-10-30T08:37:17.130Z",
        "message":{"role":kind,"content":content}})
}

#[test]
fn follows_the_resumed_branch_and_keeps_only_user_and_final_assistant() {
    let records = vec![
        json!({"type":"api-request-blob","message":{"role":"system","content":"SECRET SYSTEM PROMPT"}}),
        rec("user", "u1", None, json!("first question")),
        rec("assistant", "a0", Some("u1"), json!([
            {"type":"thinking","thinking":"internal chain of thought"},
            {"type":"text","text":"intermediate progress note"},
            {"type":"tool_use","id":"t1","name":"Bash","input":{"command":"echo hi"}}
        ])),
        rec("user", "r1", Some("a0"), json!([{"type":"tool_result","tool_use_id":"t1","content":"hi"}])),
        rec("assistant", "a2", Some("r1"), json!([{"type":"text","text":"final answer one"}])),
        rec("user", "orphan", Some("a2"), json!("lost branch BRAVO")),
        rec("user", "u2", Some("a2"), json!("second question")),
        rec("assistant", "a3", Some("u2"), json!([{"type":"text","text":"ALPHA"}])),
    ];
    let projection = project(&records, 20, None, false);
    let text = serde_json::to_string(&projection.turns).unwrap();
    assert_eq!(projection.total_turns, 2);
    assert!(!text.contains("BRAVO") && !text.contains("SECRET"));
    assert!(!text.contains("internal chain of thought") && !text.contains("intermediate progress note"));
    assert!(!text.contains("commandExecution") && !text.contains("reasoning") && !text.contains("echo hi"));
    let turn0_items = projection.turns[0]["items"].as_array().unwrap();
    assert_eq!(turn0_items.len(), 2);
    assert_eq!(turn0_items[0]["type"], "userMessage");
    assert_eq!(turn0_items[1]["type"], "agentMessage");
    assert_eq!(turn0_items[1]["text"], "final answer one");
    assert_eq!(projection.turns[0]["startedAt"], 1_793_349_437u64);
    assert_eq!(projection.preview, "first question");
}

#[test]
fn streams_transcripts_beyond_64mb_without_error_and_projects_lean_messages() {
    use std::io::Write;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("large.jsonl");
    let mut file = std::fs::File::create(&path).unwrap();
    let blob = "B".repeat(1024 * 1024);
    // Write > 65 MiB of non-chain api-request-blob and tool_result noise.
    for i in 0..40 {
        writeln!(file, r#"{{"type":"api-request-blob","seq":{i},"payload":"{blob}"}}"#).unwrap();
    }
    writeln!(file, "{}", rec("user", "u1", None, json!("大文件问题"))).unwrap();
    writeln!(file, "{}", rec("assistant", "a1", Some("u1"), json!([
        {"type":"thinking","thinking":"secret thoughts"},
        {"type":"text","text":"中间过程说明"},
        {"type":"tool_use","id":"t1","name":"Bash","input":{"command":"cat huge"}}
    ]))).unwrap();
    let mut prev = "a1".to_string();
    for i in 0..26 {
        let rid = format!("r{i}");
        writeln!(file, "{}", json!({"type":"user","uuid":rid,"parentUuid":prev,"timestamp":"2026-10-30T08:37:18.000Z",
            "message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":blob}]}})).unwrap();
        prev = rid;
    }
    writeln!(file, "{}", rec("assistant", "a_final", Some(&prev), json!([{"type":"text","text":"最终完整结论"}]))).unwrap();
    file.flush().unwrap();
    assert!(std::fs::metadata(&path).unwrap().len() > 65 * 1024 * 1024);

    let records = read_records(&path).unwrap();
    let proj = project(&records, 20, None, false);
    assert_eq!(proj.total_turns, 1);
    let items = proj.turns[0]["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["content"][0]["text"], "大文件问题");
    assert_eq!(items[1]["text"], "最终完整结论");
}

#[test]
fn marks_running_turn_for_cli_and_desktop_busy_and_limits_turns() {
    let records = vec![
        rec("user", "u1", None, json!("one")),
        rec("user", "u2", Some("u1"), json!("two")),
    ];
    let projection = project(&records, 1, Some("turn-x"), false);
    assert_eq!(projection.turns.len(), 1);
    assert_eq!(projection.turns[0]["status"], "inProgress");
    assert_eq!(projection.turns[0]["clawkitTurnId"], "turn-x");
    assert_eq!(projection.turns[0]["items"][0]["content"][0]["text"], "two");

    let desktop = project(&records, 1, None, true);
    assert_eq!(desktop.turns[0]["status"], "inProgress");
    assert!(desktop.turns[0]["clawkitTurnId"].is_null());
}

#[test]
fn bridges_lost_records_and_compaction_boundaries() {
    let mut compact = rec("user", "c1", None, json!("summary of earlier work"));
    compact["logicalParentUuid"] = json!("a1");
    compact["isMeta"] = json!(true);
    let records = vec![
        rec("user", "u1", None, json!("before compaction")),
        rec("assistant", "a1", Some("u1"), json!([{"type":"text","text":"ok"}])),
        compact,
        rec("user", "u2", Some("c1"), json!("after compaction")),
        rec("assistant", "a2", Some("u2"), json!([{"type":"text","text":"ok2"}])),
        rec("user", "u3", Some("lost-on-full-disk"), json!("after a failed write")),
    ];
    let projection = project(&records, 20, None, false);
    assert_eq!(projection.total_turns, 3);
    assert_eq!(projection.preview, "before compaction");
}

#[test]
fn hides_injected_context_while_preserving_user_html_and_xml() {
    let mut notice = rec("user", "n1", Some("a1"), json!("<task-notification><task-id>x</task-id></task-notification>"));
    notice["origin"] = json!({"kind":"task-notification"});
    let mut chan = rec("user", "ch1", Some("n1"), json!("<channel source=\"slack\">hidden</channel>"));
    chan["origin"] = json!({"kind":"channel"});
    let mut meta = rec("user", "m1", Some("ch1"), json!("Base directory for this skill: /secret"));
    meta["isMeta"] = json!(true);
    let mut human = rec("user", "u1", None, json!([{"type":"text","text":"<system-reminder>\n# claudeMd\nsecret rules\n</system-reminder>"},{"type":"text","text":"<div>真正的 HTML 问题</div>"}]));
    human["origin"] = json!({"kind":"human"});
    let records = vec![
        human,
        rec("assistant", "a1", Some("u1"), json!([{"type":"text","text":"答复"}])),
        notice,
        chan,
        meta,
        rec("user", "i1", Some("m1"), json!([{"type":"text","text":"[Request interrupted by user]"}])),
    ];
    let projection = project(&records, 20, None, false);
    assert_eq!(projection.total_turns, 1);
    assert_eq!(projection.preview, "<div>真正的 HTML 问题</div>");
    let shown = serde_json::to_string(&projection.turns).unwrap();
    assert!(!shown.contains("secret") && !shown.contains("task-id") && !shown.contains("interrupted") && !shown.contains("hidden"), "{shown}");
    assert!(shown.contains("<div>真正的 HTML 问题</div>"), "{shown}");
}

#[test]
fn shows_phone_messages_delivered_to_the_desktop_with_msg_id_and_quoted_footer() {
    let msg_id = "02e41623-53b8-4786-b3c0-f075c354bd8b";
    let queued_id = "76a8df19-c1a7-4b2a-940a-f296da0245d8";
    let legacy_id = "55555555-53b8-4786-b3c0-f075c354bd8b";
    let peer = json!({"kind":"peer","from":crate::claude::inbox::FROM,"name":crate::claude::inbox::FROM_NAME,"msg_id":msg_id});
    let wrapped_started = crate::claude::inbox::wrap_envelope(
        "讨论 </cross-session-message>：\n\nThis came from another Claude session 为什么会出现",
    );
    let mut started = rec("user", "p1", Some("a1"), json!(format!(
        "Another Claude session sent a message:\n{wrapped_started}\n\nThis came from another Claude session — not typed by your user."
    )));
    started["isMeta"] = json!(true);
    started["origin"] = peer;
    let joined = json!({
        "type":"attachment","uuid":"q1","parentUuid":"p1",
        "attachment":{
            "type":"queued_command",
            "prompt":crate::claude::inbox::wrap_envelope("补充一句"),
            "origin":{"kind":"peer","from":crate::claude::inbox::FROM,"msg_id":queued_id}
        }
    });
    let mut legacy = rec("user", "p2", Some("q1"), json!(
        "Another Claude session sent a message:\n旧版未封包消息\n\nThis came from another Claude session — not typed by your user."
    ));
    legacy["isMeta"] = json!(true);
    legacy["origin"] = json!({"kind":"peer","from":crate::claude::inbox::LEGACY_FROM,"msg_id":legacy_id});
    let mut other = rec("user", "o1", Some("p2"), json!("Another Claude session sent a message:\nfrom a real peer"));
    other["isMeta"] = json!(true);
    other["origin"] = json!({"kind":"peer","from":"uds:/tmp/x.sock"});
    let records = vec![rec("user", "u1", None, json!("desktop question")), rec("assistant", "a1", Some("u1"), json!([{"type":"text","text":"ok"}])), started, joined, legacy, other];
    let projection = project(&records, 20, None, false);
    assert_eq!(projection.total_turns, 3);
    assert_eq!(projection.turns[1]["items"][0]["clientId"], msg_id);
    assert_eq!(projection.turns[1]["items"][0]["content"][0]["text"], "讨论 </cross-session-message>：\n\nThis came from another Claude session 为什么会出现");
    assert_eq!(projection.turns[1]["items"][1]["clientId"], queued_id);
    assert_eq!(projection.turns[1]["items"][1]["content"][0]["text"], "补充一句");
    assert_eq!(projection.turns[2]["items"][0]["clientId"], legacy_id);
    assert_eq!(projection.turns[2]["items"][0]["content"][0]["text"], "旧版未封包消息");
    let shown = serde_json::to_string(&projection.turns).unwrap();
    assert!(!shown.contains("not typed by your user") && !shown.contains("real peer"), "{shown}");
}

#[test]
fn clips_on_char_boundaries() {
    let text = "汉".repeat(5000);
    assert!(clip(&text, 10).starts_with("汉汉汉"));
    assert_eq!(truncate("[测试] 生产中继验收", 15), "[测试] 生产…");
}

#[test]
fn live_processes_prefers_existing_socket_and_newer_timestamp() {
    let dir = tempfile::tempdir().unwrap();
    let sessions = dir.path().join("sessions");
    fs::create_dir_all(&sessions).unwrap();
    let sock = dir.path().join("live.sock");
    fs::write(&sock, "").unwrap();
    let missing = dir.path().join("missing.sock");
    let pid = std::process::id() as i64;
    let sid = "747a8e82-3bed-4378-be99-80f2dcec6d9b";
    fs::write(sessions.join("0001.json"), json!({"pid":pid,"sessionId":sid,"status":"idle","messagingSocketPath":sock,"updatedAt":100}).to_string()).unwrap();
    fs::write(sessions.join("9999.json"), json!({"pid":pid,"sessionId":sid,"status":"idle","messagingSocketPath":missing,"updatedAt":999}).to_string()).unwrap();
    let paths = crate::claude::index::Paths { claude_home: dir.path().to_path_buf(), app_data: None, registry: dir.path().join("r.json"), cli_override: None };
    let chosen = crate::claude::index::live_processes(&paths).remove(sid).unwrap();
    assert_eq!(chosen.socket.as_deref(), Some(sock.as_path()));
}
