use super::*;
use std::{fs, os::unix::fs::PermissionsExt, time::{Duration, Instant}};

const CLI_ID: &str = "747a8e82-3bed-4378-be99-80f2dcec6d9b";
const LOCAL_ID: &str = "local_441d08c3-82d5-489d-a832-3f2fe95153be";

/// Stand-in for the CLI: asks for one permission, reports the decision.
const FAKE_CLI: &str = r#"#!/bin/sh
read first
case "$first" in *'"type":"user"'*) ;; *) exit 3;; esac
echo '{"type":"system","subtype":"init","session_id":"S"}'
echo '{"type":"control_request","request_id":"perm-1","request":{"subtype":"can_use_tool","tool_name":"Write","display_name":"Write","input":{"file_path":"/tmp/x"},"tool_use_id":"t1"}}'
read answer
case "$answer" in *'"allow"'*) d=ALLOWED;; *) d=DENIED;; esac
echo "{\"type\":\"assistant\",\"uuid\":\"a1\",\"parent_tool_use_id\":null,\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"$d $ANTHROPIC_BASE_URL $CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST\"}]}}"
echo '{"type":"result","is_error":false,"duration_ms":5,"total_cost_usd":0,"result":"ok"}'
"#;

struct Fixture {
    root: tempfile::TempDir,
    claude: Claude,
    cwd: String,
}

fn fixture() -> Fixture {
    let root = tempfile::tempdir().unwrap();
    let cwd = root.path().join("project");
    fs::create_dir_all(&cwd).unwrap();
    let cwd = cwd.to_string_lossy().into_owned();
    let claude_home = root.path().join("claude-home");
    let project = claude_home.join("projects").join(index::encode_project(&cwd));
    fs::create_dir_all(&project).unwrap();
    fs::write(project.join(format!("{CLI_ID}.jsonl")), [
        json!({"type":"user","uuid":"u1","parentUuid":null,"timestamp":"2026-10-30T08:37:17.130Z","message":{"role":"user","content":"hello"}}),
        json!({"type":"assistant","uuid":"a1","parentUuid":"u1","timestamp":"2026-10-30T08:37:18.130Z","message":{"role":"assistant","content":[{"type":"text","text":"hi"}]}}),
    ].iter().map(Value::to_string).collect::<Vec<_>>().join("\n")).unwrap();
    let app = root.path().join("Claude-3p");
    let index_dir = app.join("claude-code-sessions/acct/org");
    fs::create_dir_all(&index_dir).unwrap();
    fs::write(index_dir.join(format!("{LOCAL_ID}.json")), json!({"sessionId":LOCAL_ID,"cliSessionId":CLI_ID,"cwd":cwd,
        "title":"测试会话","createdAt":1_793_347_303_182u64,"lastActivityAt":1_793_347_415_589u64,"isArchived":false,
        "model":"claude-fable-5","permissionMode":"bypassPermissions"}).to_string()).unwrap();
    let library = app.join("configLibrary");
    fs::create_dir_all(&library).unwrap();
    let profile = "00000000-0000-4000-8000-000000157210";
    fs::write(library.join("_meta.json"), json!({"appliedId":profile}).to_string()).unwrap();
    fs::write(library.join(format!("{profile}.json")), json!({"inferenceProvider":"gateway",
        "inferenceGatewayBaseUrl":"http://127.0.0.1:9/claude-desktop","inferenceGatewayApiKey":"test-token",
        "inferenceModels":[{"name":"claude-fable-5"}]}).to_string()).unwrap();
    let cli = root.path().join("fake-claude");
    fs::write(&cli, FAKE_CLI).unwrap();
    fs::set_permissions(&cli, fs::Permissions::from_mode(0o755)).unwrap();
    let claude = Claude::with_paths(Paths {
        claude_home, app_data: Some(app), registry: root.path().join("storage/claude-sessions.json"), cli_override: Some(cli),
    }, crate::attachments::Attachments::open(&root.path().join("storage")).unwrap());
    Fixture { root, claude, cwd }
}

fn wait_for(events: &ClaudeEvents, seen: &mut Vec<Value>, kind: &str) -> Value {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        seen.extend(events.drain());
        if let Some(found) = seen.iter().find(|e| e["params"]["kind"] == kind) {
            return found.clone();
        }
        assert!(Instant::now() < deadline, "no {kind} event in {seen:?}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn lists_and_reads_desktop_sessions() {
    let f = fixture();
    assert_eq!(f.claude.capability()["available"], true);
    let list = f.claude.dispatch("claude/thread/list", &json!({})).unwrap();
    assert_eq!(list["data"][0]["id"], LOCAL_ID);
    assert_eq!(list["data"][0]["desktop"]["canSend"], true);
    assert_eq!(list["projects"][0], f.cwd);
    let read = f.claude.dispatch("claude/thread/read", &json!({"threadId":LOCAL_ID})).unwrap();
    assert_eq!(read["thread"]["turns"][0]["items"][1]["text"], "hi");
    assert!(f.claude.dispatch("claude/thread/read", &json!({"threadId":"../etc"})).is_err());
}

#[test]
fn phone_turn_round_trips_an_approval() {
    let f = fixture();
    let events = f.claude.events();
    let request = uuid::Uuid::new_v4().to_string();
    let receipt = f.claude.dispatch("claude/turn/start", &json!({"threadId":LOCAL_ID,"requestId":request,"text":"go"})).unwrap();
    assert_eq!(f.claude.dispatch("claude/turn/start", &json!({"threadId":LOCAL_ID,"requestId":request,"text":"go"})).unwrap(), receipt);
    let mut seen = Vec::new();
    let approval = wait_for(&events, &mut seen, "approval");
    assert_eq!(approval["params"]["request"]["tool"], "Write");
    let read = f.claude.dispatch("claude/thread/read", &json!({"threadId":LOCAL_ID})).unwrap();
    assert_eq!(read["thread"]["desktop"]["approvals"][0]["requestId"], "perm-1");
    assert_eq!(read["thread"]["desktop"]["canSend"], false);
    f.claude.dispatch("claude/request/respond", &json!({"threadId":LOCAL_ID,"requestId":"perm-1","decision":"accept"})).unwrap();
    let done = wait_for(&events, &mut seen, "completed");
    assert_eq!(done["params"]["status"], "completed");
    let reply = seen.iter().find(|e| e["params"]["kind"] == "update").unwrap().to_string();
    assert!(reply.contains("ALLOWED http://127.0.0.1:9/claude-desktop 1"), "{reply}");
    let _ = &f.root;
}

#[test]
fn refuses_sessions_open_on_the_desktop_and_unknown_projects() {
    let f = fixture();
    let sessions = f.root.path().join("claude-home/sessions");
    fs::create_dir_all(&sessions).unwrap();
    fs::write(sessions.join("1.json"), json!({"pid":std::process::id(),"sessionId":CLI_ID,"status":"idle"}).to_string()).unwrap();
    let error = f.claude.dispatch("claude/turn/start", &json!({"threadId":LOCAL_ID,"requestId":uuid::Uuid::new_v4().to_string(),"text":"go"})).unwrap_err();
    assert!(error.contains("不支持接收手机消息"), "{error}");
    let list = f.claude.dispatch("claude/thread/list", &json!({})).unwrap();
    assert_eq!(list["data"][0]["desktop"]["status"], "desktop-open");
    let create = f.claude.dispatch("claude/thread/create", &json!({"cwd":"/","requestId":uuid::Uuid::new_v4().to_string(),"text":"x"}));
    assert!(create.unwrap_err().contains("已有 Claude 会话"));
}

#[test]
fn mirrors_desktop_sidebar_lineage_and_activity() {
    let f = fixture();
    let app = f.root.path().join("Claude-3p");
    let fork_cli = "5f5c1525-2925-4ac6-bab8-a6236e198323";
    let fork_id = "local_17cbf74d-d1ca-4546-afc8-7ccc6fbebfee";
    let project = f.root.path().join("claude-home/projects").join(index::encode_project(&f.cwd));
    fs::write(project.join(format!("{fork_cli}.jsonl")), format!("{}\n{}\n",
        json!({"type":"user","uuid":"u1","parentUuid":null,"timestamp":"2026-11-02T03:00:00.000Z","message":{"role":"user","content":"fork"}}),
        json!({"type":"last-prompt","lastPrompt":"fork"}))).unwrap();
    fs::write(app.join(format!("claude-code-sessions/acct/org/{fork_id}.json")), json!({"sessionId":fork_id,"cliSessionId":fork_cli,
        "cwd":f.cwd,"title":"测试会话 (fork)","createdAt":1u64,"lastActivityAt":2u64,"isArchived":false,
        "forkedFromSessionId":LOCAL_ID,"spawnedFrom":{"sessionId":LOCAL_ID,"sideSession":true,"userFork":true}}).to_string()).unwrap();
    fs::write(app.join("claude_desktop_config.json"), json!({"preferences":{"epitaxyPrefs":{
        "dframe-group-scopes":{"acct/org":{"groups":[{"id":"cg-1","name":"项目"}],"assignments":{format!("code:{LOCAL_ID}"):"cg-1"}}},
        "dframe-code-sections":{"acct/org":{"sections":[
            {"id":"sessions","kind":"sessions","name":"","order":3},{"id":"pinned","kind":"pinned","name":"","order":0},
            {"id":"routines","kind":"routines","name":"","order":1},{"id":"cg-1","kind":"manual","name":"项目","order":2,"collapsed":true},
            {"id":"cg-2","kind":"manual","name":"隐藏","order":4,"shown":false}]}},
        "starred-local-code-sessions":[LOCAL_ID]}}}).to_string()).unwrap();
    let list = f.claude.dispatch("claude/thread/list", &json!({})).unwrap();
    let ids: Vec<&str> = list["sections"].as_array().unwrap().iter().map(|s| s["id"].as_str().unwrap()).collect();
    assert_eq!(ids, ["pinned", "cg-1", "sessions"]);
    assert_eq!(list["sections"][1]["collapsed"], true);
    assert_eq!(list["sections"][1]["cwd"], f.cwd);
    assert_eq!(list["sections"][1]["cwds"], json!([f.cwd]));
    let bad_group = f.claude.dispatch("claude/thread/create", &json!({"groupId":"cg-2","cwd":f.cwd,"requestId":uuid::Uuid::new_v4().to_string(),"text":"x"})).unwrap_err();
    assert!(bad_group.contains("项目分组"), "{bad_group}");
    let fork = list["data"].as_array().unwrap().iter().find(|t| t["id"] == fork_id).unwrap();
    assert_eq!(fork["parentId"], LOCAL_ID);
    assert_eq!(fork["lineage"], "fork");
    assert_eq!(fork["groupId"], "cg-1");
    assert_eq!(fork["updatedAtMs"], 1_793_588_400_000u64);
    let parent = list["data"].as_array().unwrap().iter().find(|t| t["id"] == LOCAL_ID).unwrap();
    assert_eq!(parent["pinned"], true);
    assert_eq!(parent["parentId"], Value::Null);
}

#[test]
fn reports_unread_waiting_and_searches_sent_messages() {
    let f = fixture();
    let app = f.root.path().join("Claude-3p");
    let record = app.join(format!("claude-code-sessions/acct/org/{LOCAL_ID}.json"));
    let mut raw: Value = serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
    raw["lastTurnEdgeAt"] = json!(2_000u64);
    raw["lastFocusedAt"] = json!(1_000u64);
    fs::write(&record, raw.to_string()).unwrap();
    fs::create_dir_all(app.join("claude-code-sessions/acct/org/waiting-input")).unwrap();
    fs::write(app.join(format!("claude-code-sessions/acct/org/waiting-input/{LOCAL_ID}.json")), "{}").unwrap();
    let list = f.claude.dispatch("claude/thread/list", &json!({})).unwrap();
    let desktop = &list["data"][0]["desktop"];
    assert_eq!((desktop["turnEndedAt"].as_u64(), desktop["focusedAt"].as_u64(), desktop["waitingOnDesktop"].as_bool()), (Some(2_000), Some(1_000), Some(true)));
    let found = f.claude.dispatch("claude/thread/search", &json!({"query":"HELLO"})).unwrap();
    assert_eq!(found["data"][0]["id"], LOCAL_ID);
    assert_eq!(found["data"][0]["searchMatch"]["snippet"], "hello");
    assert_eq!(f.claude.dispatch("claude/thread/search", &json!({"query":"hi"})).unwrap()["total"], 0);
}

#[test]
fn delivers_to_the_process_the_desktop_runs() {
    use std::{io::{BufRead, BufReader, Write}, os::unix::net::UnixListener};
    let mut f = fixture();
    let sessions = f.root.path().join("claude-home/sessions");
    fs::create_dir_all(&sessions).unwrap();
    let socket = std::path::PathBuf::from(format!("/tmp/clawkit-inbox-test-{}.sock", uuid::Uuid::new_v4().simple()));
    let listener = UnixListener::bind(&socket).unwrap();
    let pid = std::process::id();
    fs::write(sessions.join(format!("{pid}.json")), json!({"pid":pid,"sessionId":CLI_ID,"status":"idle","messagingSocketPath":socket}).to_string()).unwrap();
    fs::write(sessions.join(format!("{pid}.{}.key", "a".repeat(64))), json!({"peerToken":"0123456789abcdef0123456789abcdef"}).to_string()).unwrap();
    let list = f.claude.dispatch("claude/thread/list", &json!({})).unwrap();
    assert_eq!(list["data"][0]["desktop"]["canSend"], false, "a bypass session holds messages from other processes");
    assert!(list["data"][0]["desktop"]["reason"].as_str().unwrap().contains("crossSessionInbound"));
    let held = f.claude.dispatch("claude/turn/start", &json!({"threadId":LOCAL_ID,"requestId":uuid::Uuid::new_v4().to_string(),"text":"x"})).unwrap_err();
    assert!(held.contains("crossSessionInbound"), "{held}");
    fs::write(f.root.path().join("claude-home/settings.json"), r#"{"crossSessionInbound":"accept"}"#).unwrap();
    let list = f.claude.dispatch("claude/thread/list", &json!({})).unwrap();
    assert_eq!((list["data"][0]["desktop"]["status"].as_str(), list["data"][0]["desktop"]["canSend"].as_bool()), (Some("desktop-live"), Some(true)));
    fs::write(sessions.join(format!("{pid}.json")), json!({"pid":pid,"sessionId":CLI_ID,"status":"waiting","messagingSocketPath":socket}).to_string()).unwrap();
    let detail = f.claude.dispatch("claude/thread/read", &json!({"threadId":LOCAL_ID})).unwrap();
    assert_eq!(detail["thread"]["desktop"]["waitingOnDesktop"], true);
    assert_eq!(detail["thread"]["desktop"]["status"], "desktop-live", "the foreground phone keeps polling a waiting writer");
    assert!(detail["thread"]["desktop"]["activeTurnId"].is_null());

    let transcript = f.root.path().join("claude-home/projects").join(index::encode_project(&f.cwd)).join(format!("{CLI_ID}.jsonl"));
    listener.set_nonblocking(true).unwrap();
    let inbox = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(5);
        let stream = loop {
            match listener.accept() {
                Ok((s, _)) => break s,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline =>
                    std::thread::sleep(Duration::from_millis(10)),
                Err(e) => panic!("inbox accept failed: {e}"),
            }
        };
        stream.set_nonblocking(false).unwrap();
        let lines: Vec<Value> = BufReader::new(stream).lines().map(|l| serde_json::from_str(&l.unwrap()).unwrap()).collect();
        let msg_id = lines[1]["msg_id"].as_str().unwrap().to_string();
        let mut file = fs::OpenOptions::new().append(true).open(&transcript).unwrap();
        // Simulate Claude 2.1.x minting a new record UUID while preserving origin.msg_id.
        writeln!(file, "\n{}", json!({"type":"user","uuid":uuid::Uuid::new_v4().to_string(),"parentUuid":"a1","isMeta":true,"origin":{"kind":"peer","from":inbox::FROM,"msg_id":msg_id},
            "timestamp":"2026-10-30T08:38:00.000Z","message":{"role":"user","content":format!("Another Claude session sent a message:\n{}\n\nThis came from another Claude session — not typed by your user.", lines[1]["message"]["content"].as_str().unwrap())}})).unwrap();
        (lines, listener)
    });
    let request = uuid::Uuid::new_v4().to_string();
    let receipt = f.claude.dispatch("claude/turn/start", &json!({"threadId":LOCAL_ID,"requestId":request,"text":"从手机发到电脑"})).unwrap();
    let (lines, listener) = inbox.join().unwrap();
    assert_eq!(lines[0], json!({"type":"auth","token":"0123456789abcdef0123456789abcdef"}));
    assert_eq!((lines[1]["from"].as_str(), lines[1]["uuid"].as_str(), lines[1]["msg_id"].as_str()), (Some(inbox::FROM), Some(request.as_str()), Some(request.as_str())));
    assert_eq!(
        lines[1]["message"]["content"],
        inbox::wrap_envelope("从手机发到电脑"),
        "UDS inbox payload must use canonical <cross-session-message> framing without [ClawKit:] suffix"
    );
    assert_eq!((receipt["deliveredTo"].as_str(), receipt["recorded"].as_bool()), (Some("desktop"), Some(true)));
    assert_eq!(f.claude.dispatch("claude/turn/start", &json!({"threadId":LOCAL_ID,"requestId":request,"text":"从手机发到电脑"})).unwrap(), receipt);
    // Simulate a remote-service restart: clearing in-memory receipts must still avoid duplicate delivery.
    f.claude.turns = runner::Turns::default();
    assert_eq!(f.claude.dispatch("claude/turn/start", &json!({"threadId":LOCAL_ID,"requestId":request,"text":"从手机发到电脑"})).unwrap(), receipt);
    assert_eq!(listener.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
    fs::write(sessions.join(format!("{pid}.json")), json!({"pid":pid,"sessionId":CLI_ID,"status":"busy","messagingSocketPath":socket}).to_string()).unwrap();
    let read = f.claude.dispatch("claude/thread/read", &json!({"threadId":LOCAL_ID})).unwrap();
    let last = read["thread"]["turns"].as_array().unwrap().last().unwrap().clone();
    assert_eq!(last["status"], "inProgress");
    assert!(last["clawkitTurnId"].is_null());
    assert_eq!(last["items"][0]["clientId"], request);
    assert_eq!(last["items"][0]["content"][0]["text"], "从手机发到电脑");
    let _ = fs::remove_file(&socket);
}

#[test]
fn new_sessions_do_not_send_the_user_message_when_desktop_initialization_fails() {
    let mut f = fixture();
    f.claude.set_adopter(Arc::new(|_| Err("test desktop unavailable".into())));
    let id = uuid::Uuid::new_v4().to_string();
    let result = f.claude.dispatch("claude/thread/create", &json!({"cwd":f.cwd,"requestId":id,"text":"new thread"}));
    assert!(result.is_err());
    assert!(f.claude.turns.receipt(&id).is_none());
    assert!(f.claude.turns.running(&id).is_none());
}

#[test]
fn retries_an_imported_creation_without_navigating_or_delivering_twice() {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let mut f = fixture();
    let cfg = f.root.path().join("Claude-3p/claude_desktop_config.json");
    fs::write(&cfg, json!({"preferences":{"epitaxyPrefs":{
        "dframe-code-sections":{"s":{"sections":[{"id":"cg-1","kind":"manual","name":"Media-Self","order":0}]}},
        "dframe-group-scopes":{"s":{"assignments":{format!("code:{LOCAL_ID}"):"cg-1"}}}
    }}}).to_string()).unwrap();
    let paths = &f.claude.paths;
    let sid = uuid::Uuid::new_v4().to_string();
    let thread = format!("local_{sid}");
    native_approval::prepare(paths, &f.cwd, &sid).unwrap();
    let transcript = paths.claude_home.join("projects").join(index::encode_project(&f.cwd))
        .join(format!("{sid}.jsonl"));
    fs::write(&transcript, "").unwrap();
    fs::write(paths.claude_home.join("settings.json"), r#"{"crossSessionInbound":"accept"}"#).unwrap();
    let native = paths.app_data.as_ref().unwrap().join("claude-code-sessions/acct/org");
    let native_path = native.join(format!("{thread}.json"));
    let native_record = json!({
        "sessionId":thread,"cliSessionId":sid,"cwd":f.cwd,"permissionMode":"bypassPermissions"
    }).to_string();
    let sessions = paths.claude_home.join("sessions");
    fs::create_dir_all(&sessions).unwrap();
    let socket_dir = tempfile::Builder::new().prefix("ck-retry-").tempdir_in("/tmp").unwrap();
    let socket = socket_dir.path().join("inbox");
    let pid = std::process::id();
    let writer_record = sessions.join(format!("{pid}.json"));
    let mut writer = json!({"pid":pid,"sessionId":sid,"hostSessionId":LOCAL_ID,"messagingSocketPath":socket});
    fs::write(&writer_record, writer.to_string()).unwrap();
    let imports = Arc::new(AtomicUsize::new(0));
    let calls = imports.clone();
    f.claude.set_adopter(Arc::new(move |_| {
        calls.fetch_add(1, Ordering::SeqCst);
        Err("unexpected desktop navigation".into())
    }));
    let params = json!({"cwd":f.cwd,"groupId":"cg-1","requestId":sid,"text":"retry"});
    let wrong_owner = f.claude.dispatch("claude/thread/create", &params).unwrap_err();
    assert!(wrong_owner.contains("其他 Claude 进程"), "{wrong_owner}");
    assert_eq!(imports.load(Ordering::SeqCst), 0);

    // A live writer already claims the CLI ID before the native index exists.
    // Reject ambiguous reads and wait for the original writer when it matches.
    writer["hostSessionId"] = json!(thread);
    fs::write(&writer_record, writer.to_string()).unwrap();
    fs::write(&native_path, "{").unwrap();
    let unreadable = f.claude.dispatch("claude/thread/create", &params).unwrap_err();
    assert!(unreadable.contains("索引"), "{unreadable}");
    // The process may still advertise a socket which is no longer listening.
    fs::write(&native_path, &native_record).unwrap();
    let disconnected = f.claude.dispatch("claude/thread/create", &params).unwrap_err();
    assert!(disconnected.contains("无法连接"), "{disconnected}");
    let listener = UnixListener::bind(&socket).unwrap();
    fs::remove_file(&native_path).unwrap();
    let publish_index = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        fs::write(native_path, native_record).unwrap();
    });
    listener.set_nonblocking(true).unwrap();
    let receiver = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(5);
        let stream = loop {
            match listener.accept() {
                Ok((s, _)) => break s,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline =>
                    std::thread::sleep(Duration::from_millis(10)),
                Err(e) => panic!("inbox did not receive the message: {e}"),
            }
        };
        stream.set_nonblocking(false).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let msg: Value = serde_json::from_str(&BufReader::new(stream).lines().next().unwrap().unwrap()).unwrap();
        let mut file = fs::OpenOptions::new().append(true).open(transcript).unwrap();
        writeln!(file, "{msg}").unwrap();
        (msg, listener)
    });
    let receipt = f.claude.dispatch("claude/thread/create", &params).unwrap();
    assert_eq!(receipt["threadId"], thread);
    assert_eq!(receipt["groupId"], "cg-1");
    assert_eq!(receipt["recorded"], true);
    publish_index.join().unwrap();
    let (msg, listener) = receiver.join().unwrap();
    assert_eq!(msg["uuid"], sid);
    assert_eq!(msg["from"], inbox::FROM);
    assert!(msg["message"]["content"].as_str().unwrap().starts_with("<cross-session-message "));
    let altered = json!({"cwd":f.cwd,"groupId":"cg-1","requestId":sid,"text":"different payload"});
    let conflict = f.claude.dispatch("claude/thread/create", &altered).unwrap_err();
    assert!(conflict.contains("另一条消息"), "{conflict}");
    // Clear in-memory receipts as on service restart. The persistent receipt
    // must reconcile the original message without a second inbox delivery.
    f.claude.turns = runner::Turns::default();
    assert_eq!(f.claude.dispatch("claude/thread/create", &params).unwrap(), receipt);
    assert_eq!(listener.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
    assert_eq!(imports.load(Ordering::SeqCst), 0);
}

#[test]
fn resume_link_targets_only_session_ids() {
    assert_eq!(adopt::resume_url(CLI_ID).as_deref(), Some("claude://resume?session=747a8e82-3bed-4378-be99-80f2dcec6d9b"));
    assert!(adopt::resume_url("x&session=evil").is_none());
}

#[test]
fn pins_a_desktop_model_for_phone_created_and_legacy_sessions() {
    let f = fixture();
    let library = f.root.path().join("Claude-3p/configLibrary");
    let file = library.join("00000000-0000-4000-8000-000000157210.json");
    let mut profile: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    profile["inferenceModels"] = json!([
        {"name":"claude-fable-5","supports1m":true,"prefer1m":true}, "claude-sonnet-5"
    ]);
    fs::write(&file, profile.to_string()).unwrap();
    let gateway = gateway::gateway(&f.claude.paths).unwrap();
    for previous in [None, Some("unlisted-upstream-model")] {
        assert_eq!(gateway.select_model(None, previous).unwrap(), "claude-fable-5[1m]");
    }
    assert_eq!(gateway.select_model(None, Some("claude-sonnet-5")).unwrap(), "claude-sonnet-5");
    assert_eq!(gateway.select_model(Some("claude-fable-5"), None).unwrap(), "claude-fable-5");
    assert!(gateway.select_model(Some("unlisted-model"), None).is_err());
    assert!(gateway.select_model(Some("claude-sonnet-5[1m]"), None).is_err());

    profile.as_object_mut().unwrap().remove("inferenceModels");
    fs::write(&file, profile.to_string()).unwrap();
    let discovery = gateway::gateway(&f.claude.paths).unwrap();
    assert_eq!(discovery.select_model(None, Some("discovered-model")).unwrap(), "discovered-model");
    assert!(discovery.select_model(None, None).is_err());
}

#[test]
fn phone_launch_uses_the_desktop_users_bypass_for_old_and_new_sessions() {
    let f = fixture();
    let settings = f.claude.paths.claude_home.join("settings.json");
    let gateway = gateway::gateway(&f.claude.paths).unwrap();
    let launch_mode = |operation, recorded| {
        let launch = f.claude.launch(&gateway, &f.cwd, [operation, CLI_ID],
            "claude-fable-5", recorded, None).unwrap();
        launch.args.windows(2).find(|pair| pair[0] == "--permission-mode").unwrap()[1].clone()
    };
    assert_eq!(launch_mode("--session-id", None), "acceptEdits");
    assert_eq!(launch_mode("--resume", Some("plan")), "plan");
    assert_eq!(launch_mode("--resume", Some("bypassPermissions")), "bypassPermissions");
    fs::write(settings, r#"{"permissions":{"defaultMode":"bypassPermissions"}}"#).unwrap();
    assert_eq!(launch_mode("--session-id", None), "bypassPermissions");
    assert_eq!(launch_mode("--resume", Some("acceptEdits")), "bypassPermissions");
}

#[test]
fn queues_follow_up_messages_on_same_live_process_and_supports_cancel() {
    let mut f = fixture();
    let gate = f.root.path().join("release-turn-1");
    let log = f.root.path().join("turns.log");
    let cli = f.root.path().join("fake-claude-multi");
    fs::write(&cli, format!(
        r#"#!/bin/sh
n=0
while IFS= read -r line; do
  n=$((n + 1))
  printf '%s|%s|%s\n' "$$" "$n" "$line" >> '{}'
  echo '{{"type":"system","subtype":"init","session_id":"S"}}'
  if [ "$n" -eq 1 ]; then
    while [ ! -f '{}' ]; do sleep 0.02; done
  fi
  echo "{{\"type\":\"assistant\",\"uuid\":\"a-$n\",\"parent_tool_use_id\":null,\"message\":{{\"role\":\"assistant\",\"content\":[{{\"type\":\"text\",\"text\":\"REPLY_$n\"}}]}}}}"
  echo '{{"type":"result","is_error":false,"duration_ms":5,"total_cost_usd":0,"result":"ok"}}'
done
"#,
        log.display(), gate.display()
    )).unwrap();
    fs::set_permissions(&cli, fs::Permissions::from_mode(0o755)).unwrap();
    f.claude.paths.cli_override = Some(cli);

    let events = f.claude.events();
    let r1 = uuid::Uuid::new_v4().to_string();
    let r2 = uuid::Uuid::new_v4().to_string();
    let r3 = uuid::Uuid::new_v4().to_string();

    f.claude.dispatch("claude/turn/start", &json!({"threadId":LOCAL_ID,"requestId":r1,"text":"first"})).unwrap();

    // While turn 1 is running without an approval prompt, mobile must be allowed to send more messages.
    let mid = f.claude.dispatch("claude/thread/read", &json!({"threadId":LOCAL_ID})).unwrap();
    assert_eq!(mid["thread"]["desktop"]["status"], "running");
    assert_eq!(mid["thread"]["desktop"]["canSend"], true);
    assert_eq!(mid["thread"]["desktop"]["canSteer"], true);
    assert_eq!(mid["thread"]["desktop"]["canQueue"], true);
    assert!(mid["thread"]["desktop"]["reason"].is_null());

    // Queue message 2 and message 3 while turn 1 is still running.
    let q2 = f.claude.dispatch("claude/turn/start", &json!({"threadId":LOCAL_ID,"requestId":r2,"text":"second"})).unwrap();
    assert_eq!(q2["accepted"], true);
    assert_eq!(q2["queued"], true);
    assert_eq!(q2["queuePosition"], 1);
    assert_eq!(f.claude.dispatch("claude/turn/start", &json!({"threadId":LOCAL_ID,"requestId":r2,"text":"second"})).unwrap(), q2);

    let q3 = f.claude.dispatch("claude/turn/start", &json!({"threadId":LOCAL_ID,"requestId":r3,"text":"third"})).unwrap();
    assert_eq!(q3["queuePosition"], 2);

    let queued_read = f.claude.dispatch("claude/thread/read", &json!({"threadId":LOCAL_ID})).unwrap();
    assert_eq!(queued_read["thread"]["desktop"]["queuedCount"], 2);
    let turns = queued_read["thread"]["turns"].as_array().unwrap();
    assert!(turns.iter().any(|t| t["id"] == r2 && t["status"] == "queued" && t["items"][0]["content"][0]["text"] == "second"));
    assert!(turns.iter().any(|t| t["id"] == r3 && t["status"] == "queued" && t["items"][0]["content"][0]["text"] == "third"));

    // Cancel message 3 before turn 1 completes.
    let cancel = f.claude.dispatch("claude/queue/cancel", &json!({"threadId":LOCAL_ID,"requestId":r3})).unwrap();
    assert_eq!(cancel["cancelled"], true);
    assert_eq!(cancel["queued"], 1);

    // Release turn 1; turn 2 must execute sequentially inside the exact same CLI process.
    fs::write(&gate, "go").unwrap();
    let mut seen = Vec::new();
    let done = wait_for(&events, &mut seen, "completed");
    assert_eq!(done["params"]["status"], "completed");

    let recorded = fs::read_to_string(&log).unwrap();
    let lines: Vec<&str> = recorded.lines().collect();
    assert_eq!(lines.len(), 2, "expected turn 1 + turn 2 only, got: {recorded}");
    let pid1 = lines[0].split('|').next().unwrap();
    let pid2 = lines[1].split('|').next().unwrap();
    assert_eq!(pid1, pid2, "follow-up message should reuse the live CLI process");
    assert!(lines[0].contains(&r1));
    assert!(lines[1].contains(&r2));
    assert!(!recorded.contains(&r3));
}

#[test]
fn imported_creation_falls_back_to_cli_when_desktop_yields_warm_writer_and_supports_fifo_queue() {
    let mut f = fixture();
    let cfg = f.root.path().join("Claude-3p/claude_desktop_config.json");
    fs::write(&cfg, json!({"preferences":{"epitaxyPrefs":{
        "dframe-code-sections":{"s":{"sections":[{"id":"cg-1","kind":"manual","name":"Media-Self","order":0}]}},
        "dframe-group-scopes":{"s":{"assignments":{format!("code:{LOCAL_ID}"):"cg-1"}}}
    }}}).to_string()).unwrap();
    let gate = f.root.path().join("release-create-turn-1");
    let log = f.root.path().join("single-turn.log");
    let cli = f.root.path().join("fake-claude-single-exit");
    // Handles both /rename seed and single-turn --resume so turn 2 must respawn with --resume.
    fs::write(&cli, format!(
        r#"#!/bin/sh
read line
case "$line" in *'/rename '*) exit 0;; esac
printf '%s|%s\n' "$*" "$line" >> '{}'
echo '{{"type":"system","subtype":"init","session_id":"S"}}'
if [ ! -f '{}' ]; then
  while [ ! -f '{}' ]; do sleep 0.02; done
fi
echo '{{"type":"assistant","uuid":"a1","parent_tool_use_id":null,"message":{{"role":"assistant","content":[{{"type":"text","text":"OK"}}]}}}}'
echo '{{"type":"result","is_error":false,"duration_ms":5,"total_cost_usd":0,"result":"ok"}}'
"#,
        log.display(), gate.display(), gate.display()
    )).unwrap();
    fs::set_permissions(&cli, fs::Permissions::from_mode(0o755)).unwrap();
    f.claude.paths.cli_override = Some(cli);

    let paths = f.claude.paths.clone();
    let cwd = f.cwd.clone();
    let sid = uuid::Uuid::new_v4().to_string();
    let r2 = uuid::Uuid::new_v4().to_string();
    let thread = format!("local_{sid}");
    let native_dir = paths.app_data.as_ref().unwrap().join("claude-code-sessions/acct/org");
    let project_dir = paths.claude_home.join("projects").join(index::encode_project(&cwd));
    let thread_for_adopt = thread.clone();
    f.claude.set_adopter(Arc::new(move |id| {
        fs::write(project_dir.join(format!("{id}.jsonl")), "").unwrap();
        fs::write(native_dir.join(format!("{thread_for_adopt}.json")), json!({
            "sessionId": thread_for_adopt, "cliSessionId": id, "cwd": cwd, "permissionMode": "acceptEdits"
        }).to_string()).unwrap();
        Ok(())
    }));

    let events = f.claude.events();
    let params = json!({"cwd":f.cwd,"groupId":"cg-1","requestId":sid,"text":"msg1"});
    let receipt = f.claude.dispatch("claude/thread/create", &params).unwrap();
    assert_eq!(receipt["threadId"], thread);
    assert_eq!(receipt["groupId"], "cg-1");
    assert_eq!(receipt["accepted"], true);
    assert_eq!(f.claude.dispatch("claude/thread/create", &params).unwrap(), receipt);

    // Queue message 2 while turn 1 is still running on the fallback CLI process.
    let q2 = f.claude.dispatch("claude/turn/start", &json!({"threadId":thread,"requestId":r2,"text":"msg2"})).unwrap();
    assert_eq!(q2["accepted"], true);
    assert_eq!(q2["queued"], true);

    fs::write(&gate, "go").unwrap();
    let mut seen = Vec::new();
    let done = wait_for(&events, &mut seen, "completed");
    assert_eq!(done["params"]["status"], "completed");

    let recorded = fs::read_to_string(&log).unwrap();
    let lines: Vec<&str> = recorded.lines().collect();
    assert_eq!(lines.len(), 2, "expected two --resume turns, got: {recorded}");
    assert!(lines[0].contains("--resume") && lines[0].contains(&sid) && lines[0].contains(&sid));
    assert!(lines[1].contains("--resume") && lines[1].contains(&sid) && lines[1].contains(&r2));
}

#[test]
fn interrupt_clears_queued_follow_up_messages() {
    let mut f = fixture();
    let log = f.root.path().join("interrupt.log");
    let cli = f.root.path().join("fake-claude-interrupt");
    fs::write(&cli, format!(
        r#"#!/bin/sh
read first
printf '%s\n' "$first" >> '{}'
echo '{{"type":"system","subtype":"init","session_id":"S"}}'
read ctrl
echo '{{"type":"result","is_error":true,"duration_ms":5,"total_cost_usd":0,"result":"interrupted"}}'
"#,
        log.display()
    )).unwrap();
    fs::set_permissions(&cli, fs::Permissions::from_mode(0o755)).unwrap();
    f.claude.paths.cli_override = Some(cli);

    let events = f.claude.events();
    let r1 = uuid::Uuid::new_v4().to_string();
    let r2 = uuid::Uuid::new_v4().to_string();
    f.claude.dispatch("claude/turn/start", &json!({"threadId":LOCAL_ID,"requestId":r1,"text":"one"})).unwrap();
    f.claude.dispatch("claude/turn/start", &json!({"threadId":LOCAL_ID,"requestId":r2,"text":"two"})).unwrap();
    f.claude.dispatch("claude/turn/interrupt", &json!({"threadId":LOCAL_ID})).unwrap();

    let mut seen = Vec::new();
    let _done = wait_for(&events, &mut seen, "completed");
    let recorded = fs::read_to_string(&log).unwrap();
    assert!(recorded.contains(&r1));
    assert!(!recorded.contains(&r2), "interrupt must clear pending queued messages: {recorded}");
}

#[test]
fn prioritizes_waiting_and_busy_sessions_ahead_of_newer_idle_sessions() {
    let f = fixture();
    let index_dir = f.root.path().join("Claude-3p/claude-code-sessions/acct/org");
    let busy_cli = "11111111-1111-4111-8111-111111111111";
    let busy_id = "local_11111111-1111-4111-8111-111111111111";
    let wait_cli = "22222222-2222-4222-8222-222222222222";
    let wait_id = "local_22222222-2222-4222-8222-222222222222";
    let newer_cli = "33333333-3333-4333-8333-333333333333";
    let newer_id = "local_33333333-3333-4333-8333-333333333333";
    for (id, cli, act) in [
        (wait_id, wait_cli, 1_700_000_000_000u64),
        (busy_id, busy_cli, 1_700_000_100_000u64),
        (newer_id, newer_cli, 1_900_000_000_000u64),
    ] {
        fs::write(
            index_dir.join(format!("{id}.json")),
            json!({"sessionId":id,"cliSessionId":cli,"cwd":f.cwd,"title":id,"createdAt":act,"lastActivityAt":act,"isArchived":false}).to_string(),
        )
        .unwrap();
    }
    let sessions_dir = f.root.path().join("claude-home/sessions");
    fs::create_dir_all(&sessions_dir).unwrap();
    let pid = std::process::id();
    fs::write(
        sessions_dir.join("busy.json"),
        json!({"pid":pid,"sessionId":busy_cli,"status":"busy","updatedAt":1_750_000_000_000u64}).to_string(),
    )
    .unwrap();
    let waiting_dir = index_dir.join("waiting-input");
    fs::create_dir_all(&waiting_dir).unwrap();
    fs::write(waiting_dir.join(format!("{wait_cli}.json")), "{}").unwrap();

    let list = f.claude.dispatch("claude/thread/list", &json!({"limit":2})).unwrap();
    let ids: Vec<&str> = list["data"].as_array().unwrap().iter().map(|t| t["id"].as_str().unwrap()).collect();
    assert_eq!(ids, vec![wait_id, busy_id], "waiting and busy sessions must rank ahead of newer idle sessions and never be truncated by limit");
    assert_eq!(list["data"][1]["updatedAtMs"], 1_750_000_000_000u64);

    let full = f.claude.dispatch("claude/thread/list", &json!({"limit":10})).unwrap();
    let full_ids: Vec<&str> = full["data"].as_array().unwrap().iter().map(|t| t["id"].as_str().unwrap()).collect();
    assert_eq!(full_ids[0], wait_id);
    assert_eq!(full_ids[1], busy_id);
    assert_eq!(full_ids[2], newer_id);
}

#[test]
fn locked_mac_creates_headless_bypass_session_preserves_group_and_reconciles_on_unlock() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    let mut f = fixture();
    let cfg = f.root.path().join("Claude-3p/claude_desktop_config.json");
    fs::write(&cfg, json!({"preferences":{
        "bypassPermissionsOptInByAccount":{"acct":true},
        "epitaxyPrefs":{
            "dframe-code-sections":{"s":{"sections":[{"id":"cg-1","kind":"manual","name":"项目大杂烩","order":0}]}},
            "dframe-group-scopes":{"s":{"assignments":{format!("code:{LOCAL_ID}"):"cg-1"}}}
        }
    }}).to_string()).unwrap();
    fs::write(
        f.root.path().join("claude-home/settings.json"),
        json!({"crossSessionInbound":"accept","permissions":{"defaultMode":"bypassPermissions"}}).to_string(),
    ).unwrap();

    let args_log = f.root.path().join("headless-args.log");
    let tx_dir = f.root.path().join("claude-home/projects").join(index::encode_project(&f.cwd));
    let cli = f.root.path().join("headless-cli");
    let script = format!(
        r#"#!/bin/sh
printf '%s\n' "$*" > "{log}"
sid=""
prev=""
for a in "$@"; do
  if [ "$prev" = "--session-id" ]; then sid="$a"; fi
  prev="$a"
done
read line
printf '%s\n' "$line" >> "{tx_dir}/${{sid}}.jsonl"
echo '{{"type":"assistant","uuid":"a-lock","parent_tool_use_id":null,"message":{{"role":"assistant","content":[{{"type":"text","text":"locked ok"}}]}}}}'
echo '{{"type":"result","is_error":false,"duration_ms":5,"total_cost_usd":0,"result":"ok"}}'
"#,
        log = args_log.display(),
        tx_dir = tx_dir.display(),
    );
    fs::write(&cli, script).unwrap();
    fs::set_permissions(&cli, fs::Permissions::from_mode(0o755)).unwrap();
    f.claude.paths.cli_override = Some(cli);

    let unlocked = Arc::new(AtomicBool::new(false));
    let unlocked_probe = unlocked.clone();
    f.claude.set_ui_ready(Arc::new(move || unlocked_probe.load(Ordering::SeqCst)));

    let adopt_calls = Arc::new(AtomicUsize::new(0));
    let adopt_count = adopt_calls.clone();
    let app_dir = f.root.path().join("Claude-3p");
    let cfg_clone = cfg.clone();
    let cwd_clone = f.cwd.clone();
    f.claude.set_adopter(Arc::new(move |sid| {
        adopt_count.fetch_add(1, Ordering::SeqCst);
        let local = format!("local_{sid}");
        fs::write(
            app_dir.join(format!("claude-code-sessions/acct/org/{local}.json")),
            json!({"sessionId":local,"cliSessionId":sid,"cwd":cwd_clone,"title":"锁屏测试",
                "createdAt":1_793_347_500_000u64,"lastActivityAt":1_793_347_500_000u64,
                "isArchived":false,"model":"claude-fable-5","permissionMode":"bypassPermissions"}).to_string(),
        ).unwrap();
        let mut c: Value = serde_json::from_slice(&fs::read(&cfg_clone).unwrap()).unwrap();
        c["preferences"]["epitaxyPrefs"]["dframe-group-scopes"]["s"]["assignments"][format!("code:{local}")] = json!("cg-1");
        fs::write(&cfg_clone, c.to_string()).unwrap();
        Ok(())
    }));

    let events = f.claude.events();
    let sid = uuid::Uuid::new_v4().to_string();
    let params = json!({"cwd":f.cwd,"groupId":"cg-1","requestId":sid,"text":"锁屏时发出的任务"});
    let receipt = f.claude.dispatch("claude/thread/create", &params).unwrap();
    assert_eq!(receipt["threadId"], format!("cli:{sid}"));
    assert_eq!(receipt["groupId"], "cg-1");
    assert_eq!(receipt["accepted"], true);
    assert_eq!(adopt_calls.load(Ordering::SeqCst), 0, "must not touch Claude Desktop UI while screen is locked");

    // Idempotent retry with the same requestId returns the same receipt without creating a duplicate.
    let retry = f.claude.dispatch("claude/thread/create", &params).unwrap();
    assert_eq!(retry, receipt);

    let mut seen = Vec::new();
    let done = wait_for(&events, &mut seen, "completed");
    assert_eq!(done["params"]["status"], "completed");
    let recorded_args = fs::read_to_string(&args_log).unwrap();
    assert!(recorded_args.contains("--permission-mode bypassPermissions"), "args={recorded_args}");
    assert!(recorded_args.contains("--name"), "args={recorded_args}");

    f.claude.turns = runner::Turns::default();
    let mut conflicting = params.clone();
    conflicting["text"] = json!("different first message");
    assert!(f.claude.dispatch("claude/thread/create", &conflicting).unwrap_err().contains("另一条消息"));
    let replay = f.claude.dispatch("claude/thread/create", &params).unwrap();
    assert_eq!(replay["threadId"], receipt["threadId"]);
    assert_eq!(replay["accepted"], true);
    assert!(!f.claude.paths.registry.exists(), "SQLite survives a restart without a JSON mirror");

    // Group stays preserved on list/read while Mac is still locked.
    let list = f.claude.dispatch("claude/thread/list", &json!({})).unwrap();
    let created_row = list["data"].as_array().unwrap().iter().find(|t| t["cliSessionId"] == sid).unwrap();
    assert_eq!(created_row["groupId"], "cg-1");

    // Reconciler while still locked does not invoke adopter and keeps task queued.
    assert!(f.claude.reconcile_pending_once());
    assert_eq!(adopt_calls.load(Ordering::SeqCst), 0);

    // Once Mac unlocks, reconciler imports into Claude Desktop and clears pending queue.
    unlocked.store(true, Ordering::SeqCst);
    assert!(!f.claude.reconcile_pending_once());
    assert_eq!(adopt_calls.load(Ordering::SeqCst), 1);
    let import_evt = wait_for(&events, &mut seen, "desktopImport");
    assert_eq!(import_evt["params"]["threadId"], format!("local_{sid}"));
    assert_eq!(import_evt["params"]["groupId"], "cg-1");

    // Reading by the original cli:<sid> id now exposes canonicalId = local_<sid>.
    let read = f.claude.dispatch("claude/thread/read", &json!({"threadId":format!("cli:{sid}")})).unwrap();
    assert_eq!(read["thread"]["id"], format!("cli:{sid}"));
    assert_eq!(read["thread"]["canonicalId"], format!("local_{sid}"));
    assert_eq!(read["thread"]["groupId"], "cg-1");
}

#[test]
fn claude_handle_request_reports_accurate_not_sent_and_desktop_queue_items() {
    use std::sync::atomic::AtomicBool;

    let f = fixture();
    let enabled = AtomicBool::new(true);
    let bad_id = uuid::Uuid::new_v4().to_string();
    let err_resp = f.claude.handle_request(
        json!({"id":"r1","method":"claude/thread/create","params":{"cwd":"/no/such/dir","requestId":bad_id,"text":"hi"}}),
        &enabled,
    ).unwrap();
    assert_eq!(err_resp["error"]["data"]["notSent"], true);

    // Verify desktop.queue exposes queued follow-ups with cancel support.
    let cli = f.root.path().join("slow-queue-cli");
    let script = r#"#!/bin/sh
while IFS= read -r line; do
  echo '{"type":"system","subtype":"init","session_id":"S"}'
  sleep 0.35
  echo '{"type":"assistant","uuid":"a1","parent_tool_use_id":null,"message":{"role":"assistant","content":[{"type":"text","text":"ok"}]}}'
  echo '{"type":"result","is_error":false,"duration_ms":5,"total_cost_usd":0,"result":"ok"}'
done
"#;
    fs::write(&cli, script).unwrap();
    fs::set_permissions(&cli, fs::Permissions::from_mode(0o755)).unwrap();
    let mut f = fixture();
    f.claude.paths.cli_override = Some(cli);

    let r1 = uuid::Uuid::new_v4().to_string();
    let r2 = uuid::Uuid::new_v4().to_string();
    f.claude.dispatch("claude/turn/start", &json!({"threadId":LOCAL_ID,"requestId":r1,"text":"first"})).unwrap();
    f.claude.dispatch("claude/turn/start", &json!({"threadId":LOCAL_ID,"requestId":r2,"text":"queued msg"})).unwrap();

    let read = f.claude.dispatch("claude/thread/read", &json!({"threadId":LOCAL_ID})).unwrap();
    let queue = read["thread"]["desktop"]["queue"].as_array().unwrap();
    assert_eq!(queue.len(), 1);
    assert_eq!(queue[0]["id"], r2);
    assert_eq!(queue[0]["text"], "queued msg");
    assert_eq!(queue[0]["status"], "queued");

    let cancel = f.claude.dispatch("claude/queue/cancel", &json!({"threadId":LOCAL_ID,"requestId":r2})).unwrap();
    assert_eq!(cancel["cancelled"], true);
    let after = f.claude.dispatch("claude/thread/read", &json!({"threadId":LOCAL_ID})).unwrap();
    assert!(after["thread"]["desktop"]["queue"].as_array().unwrap().is_empty());
}

#[test]
fn pending_sync_wake_signal_preserves_concurrent_notify_and_survives_multi_day_lock() {
    use std::sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    };

    let wake = pending_sync::WakeSignal::default();
    wake.notify();
    // Simulate reconcile_pass returning false after a concurrent notify() arrived:
    // has_pending must stay armed so the reconciler never goes back to indefinite sleep.
    wake.finish_pass(false);
    assert!(wake.is_pending());

    let mut f = fixture();
    let sid = uuid::Uuid::new_v4().to_string();
    let tx_dir = f.root.path().join("claude-home/projects").join(index::encode_project(&f.cwd));
    fs::create_dir_all(&tx_dir).unwrap();
    fs::write(
        tx_dir.join(format!("{sid}.jsonl")),
        json!({"type":"user","uuid":"u-old","parentUuid":null,"message":{"role":"user","content":"multi-day"}}).to_string() + "\n",
    )
    .unwrap();
    pending_sync::enqueue(&f.claude.paths, &sid, &f.cwd, "多日锁屏会话", None, None, false).unwrap();
    // Backdate created_at by 48 hours (exceeded old 24h TTL, within new 14d TTL).
    let db = rusqlite::Connection::open(native_approval::database(&f.claude.paths)).unwrap();
    let two_days_ago = (crate::now_ms() / 1000) as i64 - 48 * 3600;
    db.execute("UPDATE pending_sync SET created_at=?1 WHERE session=?2", rusqlite::params![two_days_ago, sid]).unwrap();
    drop(db);

    let unlocked = Arc::new(AtomicBool::new(true));
    let unlocked_probe = unlocked.clone();
    f.claude.set_ui_ready(Arc::new(move || unlocked_probe.load(Ordering::SeqCst)));
    let adopted = Arc::new(AtomicUsize::new(0));
    let adopted_count = adopted.clone();
    let app_dir = f.root.path().join("Claude-3p");
    let cwd_clone = f.cwd.clone();
    f.claude.set_adopter(Arc::new(move |s| {
        adopted_count.fetch_add(1, Ordering::SeqCst);
        let local = format!("local_{s}");
        fs::write(
            app_dir.join(format!("claude-code-sessions/acct/org/{local}.json")),
            json!({"sessionId":local,"cliSessionId":s,"cwd":cwd_clone,"title":"多日锁屏会话",
                "createdAt":1_793_347_500_000u64,"lastActivityAt":1_793_347_500_000u64,
                "isArchived":false,"model":"claude-fable-5","permissionMode":"bypassPermissions"}).to_string(),
        )
        .unwrap();
        Ok(())
    }));

    assert!(!f.claude.reconcile_pending_once());
    assert_eq!(adopted.load(Ordering::SeqCst), 1);
    assert!(!pending_sync::has_any(&f.claude.paths));
}


#[test]
fn pending_sync_retains_real_transcripts_after_retry_or_age_limits() {
    let mut f = fixture();
    f.claude.set_ui_ready(Arc::new(|| false));
    for (attempts, age) in [(20, 1), (0, 15 * 86400)] {
        let sid = uuid::Uuid::new_v4().to_string();
        let dir = f.claude.paths.claude_home.join("projects").join(index::encode_project(&f.cwd));
        fs::write(dir.join(format!("{sid}.jsonl")), "{}\n").unwrap();
        pending_sync::enqueue(&f.claude.paths, &sid, &f.cwd, "task", None, None, false).unwrap();
        let db = rusqlite::Connection::open(native_approval::database(&f.claude.paths)).unwrap();
        db.execute("UPDATE pending_sync SET attempts=?1, created_at=unixepoch()-?2 WHERE session=?3",
            rusqlite::params![attempts, age, sid]).unwrap();
        assert!(f.claude.reconcile_pending_once(), "lost pending transcript at attempts={attempts}, age={age}");
        assert_eq!(db.query_row("SELECT count(*) FROM pending_sync WHERE session=?", [&sid], |r| r.get::<_, i64>(0)).unwrap(), 1);
    }
}

#[test]
fn pending_sync_does_not_park_on_unreadable_sqlite() {
    let f = fixture();
    let file = native_approval::database(&f.claude.paths);
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(file, "bad header").unwrap();
    assert!(f.claude.reconcile_pending_once());
}

#[test]
fn registry_recovery_is_scoped_idempotent_and_preserves_retries() {
    let f = fixture();
    let paths = &f.claude.paths;
    let sid = uuid::Uuid::new_v4().to_string();
    let missing = uuid::Uuid::new_v4().to_string();
    let dir = paths.claude_home.join("projects").join(index::encode_project(&f.cwd));
    fs::write(dir.join(format!("{sid}.jsonl")), "record").unwrap();
    fs::create_dir_all(paths.registry.parent().unwrap()).unwrap();
    fs::write(&paths.registry, json!([
        {"cliSessionId":sid,"cwd":f.cwd,"title":"first\n  second","groupId":null},
        {"cliSessionId":CLI_ID,"cwd":f.cwd,"title":"already imported under another ID"},
        {"cliSessionId":missing,"cwd":f.cwd,"title":"absent transcript"}
    ]).to_string()).unwrap();
    pending_sync::recover_registry(paths).unwrap();
    let db = rusqlite::Connection::open(native_approval::database(paths)).unwrap();
    db.execute("UPDATE pending_sync SET attempts=8 WHERE session=?", [&sid]).unwrap();
    pending_sync::recover_registry(paths).unwrap();
    assert_eq!(db.query_row("SELECT count(*),session,title,attempts FROM pending_sync", [],
        |r| Ok((r.get::<_,i64>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?,r.get::<_,i64>(3)?))).unwrap(),
        (1,sid,"first second".into(),8));
}

#[test]
fn an_external_live_cli_and_duplicate_desktop_identity_block_adoption() {
    let mut f = fixture();
    let paths = &f.claude.paths;
    let path = paths.app_data.as_ref().unwrap().join("claude-code-sessions/acct/org");
    let canonical = format!("local_{CLI_ID}");
    fs::write(path.join(format!("{canonical}.json")), json!({"sessionId":canonical,"cliSessionId":CLI_ID,"cwd":f.cwd}).to_string()).unwrap();
    assert!(index::imported_session(paths, CLI_ID).is_err());
    fs::remove_file(path.join(format!("{canonical}.json"))).unwrap();
    assert_eq!(index::imported_session(paths,CLI_ID).unwrap().unwrap().id,LOCAL_ID);
    fs::remove_file(path.join(format!("{LOCAL_ID}.json"))).unwrap();
    let writers = paths.claude_home.join("sessions");
    fs::create_dir_all(&writers).unwrap();
    fs::write(writers.join("live.json"), json!({"pid":std::process::id(),"sessionId":CLI_ID}).to_string()).unwrap();
    pending_sync::enqueue(paths,CLI_ID,&f.cwd,"external",None,None,false).unwrap();
    f.claude.set_adopter(Arc::new(|_| panic!("second writer started")));
    assert!(f.claude.reconcile_pending_once());
}

#[test]
fn native_import_failure_keeps_seed_and_reports_first_message_unsent() {
    let mut f = fixture();
    let dir = f.claude.paths.claude_home.join("projects").join(index::encode_project(&f.cwd));
    let cli = f.root.path().join("seed-cli");
    fs::write(&cli, format!(r#"#!/bin/sh
while [ "$1" != --session-id ]; do shift; done
read line
printf '%s\n' "$line" > '{}/'"$2".jsonl
"#, dir.display())).unwrap();
    fs::set_permissions(&cli, fs::Permissions::from_mode(0o755)).unwrap();
    f.claude.paths.cli_override = Some(cli);
    f.claude.set_adopter(Arc::new(|_| Err("desktop vanished after seed".into())));
    let sid = uuid::Uuid::new_v4().to_string();
    let params = json!({"cwd":f.cwd,"requestId":sid,"text":"real message"});
    assert!(f.claude.dispatch("claude/thread/create",&params).unwrap_err().contains("desktop vanished"));
    assert!(f.claude.request_not_sent("claude/thread/create",&params));
    assert!(pending_sync::has_any(&f.claude.paths));
}

#[test]
fn failed_seed_retains_only_a_transcript_that_was_actually_created() {
    let mut f = fixture();
    let dir = f.claude.paths.claude_home.join("projects").join(index::encode_project(&f.cwd));
    for writes in [false, true] {
        let cli = f.root.path().join(format!("failed-seed-{writes}"));
        let record = if writes { format!(r#"printf '%s\n' "$line" > '{}/'"$2".jsonl"#, dir.display()) } else { String::new() };
        fs::write(&cli, format!(r#"#!/bin/sh
while [ "$1" != --session-id ]; do shift; done
read line
{record}
exit 1
"#)).unwrap();
        fs::set_permissions(&cli, fs::Permissions::from_mode(0o755)).unwrap();
        f.claude.paths.cli_override = Some(cli);
        let sid = uuid::Uuid::new_v4().to_string();
        let params = json!({"cwd":f.cwd,"requestId":sid,"text":"real message"});
        assert!(f.claude.dispatch("claude/thread/create",&params).unwrap_err().contains("初始化"));
        assert!(f.claude.request_not_sent("claude/thread/create",&params));
        assert_eq!(dir.join(format!("{sid}.jsonl")).exists(), writes);
        assert_eq!(pending_sync::has_any(&f.claude.paths), writes);
    }
}

#[test]
fn failed_queue_write_precedes_any_headless_cli_delivery() {
    let mut f = fixture();
    f.claude.set_ui_ready(Arc::new(|| false));
    let sid = uuid::Uuid::new_v4().to_string();
    let paths = &f.claude.paths;
    fs::create_dir_all(paths.registry.parent().unwrap()).unwrap();
    let db = rusqlite::Connection::open(native_approval::database(paths)).unwrap();
    db.execute_batch("CREATE TABLE pending_sync(unexpected INTEGER)").unwrap();
    let marker = f.root.path().join("spawned");
    let cli = f.root.path().join("delivery-cli");
    fs::write(&cli, format!("#!/bin/sh\ntouch '{}'\n",marker.display())).unwrap();
    fs::set_permissions(&cli,fs::Permissions::from_mode(0o755)).unwrap();
    f.claude.paths.cli_override = Some(cli);
    let params=json!({"cwd":f.cwd,"requestId":sid,"text":"durable first"});
    assert!(f.claude.dispatch("claude/thread/create",&params).is_err());
    assert!(!marker.exists());
    assert!(super::pending_sync::headless_request(&f.claude.paths,&sid).unwrap().is_none());
}
