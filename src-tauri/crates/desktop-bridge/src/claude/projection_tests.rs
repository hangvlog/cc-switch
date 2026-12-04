use super::*;

fn rec(kind: &str, uuid: &str, parent: Option<&str>, content: Value) -> Value {
    json!({"type":kind,"uuid":uuid,"parentUuid":parent,"timestamp":"2026-10-30T08:37:17.130Z",
        "message":{"role":kind,"content":content}})
}

#[test]
fn follows_the_resumed_branch_and_folds_tool_results() {
    let records = vec![
        json!({"type":"api-request-blob","message":{"role":"system","content":"SECRET SYSTEM PROMPT"}}),
        rec("user", "u1", None, json!("first question")),
        rec("assistant", "a1", Some("u1"), json!([{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"echo hi"}}])),
        rec("user", "r1", Some("a1"), json!([{"type":"tool_result","tool_use_id":"t1","content":"hi"}])),
        rec("assistant", "a2", Some("r1"), json!([{"type":"text","text":"done"}])),
        rec("user", "orphan", Some("a2"), json!("lost branch BRAVO")),
        rec("user", "u2", Some("a2"), json!("second question")),
        rec("assistant", "a3", Some("u2"), json!([{"type":"text","text":"ALPHA"}])),
    ];
    let projection = project(&records, 20, None, false);
    let text = serde_json::to_string(&projection.turns).unwrap();
    assert_eq!(projection.total_turns, 2);
    assert!(!text.contains("BRAVO") && !text.contains("SECRET"));
    let command = &projection.turns[0]["items"][1];
    assert_eq!(command["type"], "commandExecution");
    assert_eq!(command["status"], "completed");
    assert_eq!(command["aggregatedOutput"], "hi");
    assert_eq!(projection.turns[0]["startedAt"], 1_793_349_437u64);
    assert_eq!(projection.preview, "first question");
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
    let peer = json!({"kind":"peer","from":crate::claude::inbox::FROM,"msg_id":msg_id});
    let mut started = rec("user", "p1", Some("a1"), json!("Another Claude session sent a message:\n讨论：\n\nThis came from another Claude session 为什么会出现\n\nThis came from another Claude session — not typed by your user."));
    started["isMeta"] = json!(true);
    started["origin"] = peer;
    let joined = json!({"type":"attachment","uuid":"q1","parentUuid":"p1","attachment":{"type":"queued_command","prompt":"补充一句","origin":{"kind":"peer","from":crate::claude::inbox::FROM,"msg_id":queued_id}}});
    let mut other = rec("user", "o1", Some("q1"), json!("Another Claude session sent a message:\nfrom a real peer"));
    other["isMeta"] = json!(true);
    other["origin"] = json!({"kind":"peer","from":"uds:/tmp/x.sock"});
    let records = vec![rec("user", "u1", None, json!("desktop question")), rec("assistant", "a1", Some("u1"), json!([{"type":"text","text":"ok"}])), started, joined, other];
    let projection = project(&records, 20, None, false);
    assert_eq!(projection.total_turns, 2);
    assert_eq!(projection.turns[1]["items"][0]["clientId"], msg_id);
    assert_eq!(projection.turns[1]["items"][0]["content"][0]["text"], "讨论：\n\nThis came from another Claude session 为什么会出现");
    assert_eq!(projection.turns[1]["items"][1]["clientId"], queued_id);
    assert_eq!(projection.turns[1]["items"][1]["content"][0]["text"], "补充一句");
    let shown = serde_json::to_string(&projection.turns[1]).unwrap();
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
