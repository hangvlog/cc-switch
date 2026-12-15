use super::*;
use std::{
    fs,
    io::{BufRead, BufReader},
    os::unix::{fs::PermissionsExt, net::UnixListener},
    time::{Duration, Instant},
};

const CLI_ID: &str = "747a8e82-3bed-4378-be99-80f2dcec6d9b";
const LOCAL_ID: &str = "local_441d08c3-82d5-489d-a832-3f2fe95153be";

/// Stand-in for the official Claude Code CLI speaking stream-json:
/// handles approvals, multi-turn follow-up messages, and persists a JSONL transcript.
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

const MULTI_TURN_CLI: &str = r#"#!/bin/sh
args="$*"
n=0
while read line; do
  case "$line" in
    *'"subtype":"interrupt"'*)
      echo '{"type":"result","is_error":true,"duration_ms":2,"total_cost_usd":0,"result":"interrupted"}'
      exit 0
      ;;
    *'"type":"user"'*)
      n=$((n + 1))
      if [ "$n" = "1" ]; then sleep 0.25; fi
      echo "{\"type\":\"assistant\",\"uuid\":\"a-$n\",\"parent_tool_use_id\":null,\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"turn-$n args=$args\"}]}}"
      echo '{"type":"result","is_error":false,"duration_ms":5,"total_cost_usd":0,"result":"ok"}'
      ;;
  esac
done
"#;

struct Fixture {
    root: tempfile::TempDir,
    claude: Claude,
    cwd: String,
}

fn write_cli(path: &Path, script: &str) {
    fs::write(path, script).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn fixture_with_cli(script: &str) -> Fixture {
    let root = tempfile::tempdir().unwrap();
    let cwd = root.path().join("project");
    fs::create_dir_all(&cwd).unwrap();
    let cwd = cwd.to_string_lossy().into_owned();
    let claude_home = root.path().join("claude-home");
    let project = claude_home.join("projects").join(index::encode_project(&cwd));
    fs::create_dir_all(&project).unwrap();
    fs::write(
        project.join(format!("{CLI_ID}.jsonl")),
        [
            json!({"type":"user","uuid":"u1","parentUuid":null,"timestamp":"2026-10-30T08:37:17.130Z","message":{"role":"user","content":"hello"}}),
            json!({"type":"assistant","uuid":"a1","parentUuid":"u1","timestamp":"2026-10-30T08:37:18.130Z","message":{"role":"assistant","content":[{"type":"text","text":"hi"}]}}),
        ]
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n"),
    )
    .unwrap();
    let app = root.path().join("Claude-3p");
    let index_dir = app.join("claude-code-sessions/acct/org");
    fs::create_dir_all(&index_dir).unwrap();
    fs::write(
        index_dir.join(format!("{LOCAL_ID}.json")),
        json!({
            "sessionId": LOCAL_ID,
            "cliSessionId": CLI_ID,
            "cwd": cwd,
            "title": "测试会话",
            "createdAt": 1_793_347_303_182u64,
            "lastActivityAt": 1_793_347_415_589u64,
            "isArchived": false,
            "model": "claude-fable-5",
            "permissionMode": "bypassPermissions"
        })
        .to_string(),
    )
    .unwrap();
    let library = app.join("configLibrary");
    fs::create_dir_all(&library).unwrap();
    let profile = "00000000-0000-4000-8000-000000157210";
    fs::write(library.join("_meta.json"), json!({"appliedId": profile}).to_string()).unwrap();
    fs::write(
        library.join(format!("{profile}.json")),
        json!({
            "inferenceProvider": "gateway",
            "inferenceGatewayBaseUrl": "http://127.0.0.1:9/claude-desktop",
            "inferenceGatewayApiKey": "test-token",
            "inferenceModels": [{"name": "claude-fable-5"}]
        })
        .to_string(),
    )
    .unwrap();
    let cli = root.path().join("fake-claude");
    write_cli(&cli, script);
    let storage = root.path().join("storage");
    let claude = Claude::with_paths(
        Paths {
            claude_home,
            app_data: Some(app),
            registry: storage.join("claude-sessions.json"),
            cli_override: Some(cli),
        },
        crate::attachments::Attachments::open(&storage).unwrap(),
    );
    Fixture { root, claude, cwd }
}

fn fixture() -> Fixture {
    fixture_with_cli(FAKE_CLI)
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
    let cap = f.claude.capability();
    assert_eq!(cap["available"], true);
    assert_eq!(cap["mode"], "headless-cli");
    assert_eq!(cap["authSource"], "desktop-gateway");
    let list = f.claude.dispatch("claude/thread/list", &json!({})).unwrap();
    assert_eq!(list["data"][0]["id"], LOCAL_ID);
    assert_eq!(list["data"][0]["desktop"]["canSend"], true);
    assert_eq!(list["projects"][0], f.cwd);
    let read = f
        .claude
        .dispatch("claude/thread/read", &json!({"threadId": LOCAL_ID}))
        .unwrap();
    assert_eq!(read["thread"]["turns"][0]["items"][1]["text"], "hi");
    assert!(f
        .claude
        .dispatch("claude/thread/read", &json!({"threadId": "../etc"}))
        .is_err());
}

#[test]
fn phone_turn_round_trips_an_approval() {
    let f = fixture();
    let events = f.claude.events();
    let request = uuid::Uuid::new_v4().to_string();
    let receipt = f
        .claude
        .dispatch(
            "claude/turn/start",
            &json!({"threadId": LOCAL_ID, "requestId": request, "text": "go"}),
        )
        .unwrap();
    assert_eq!(
        f.claude
            .dispatch(
                "claude/turn/start",
                &json!({"threadId": LOCAL_ID, "requestId": request, "text": "go"}),
            )
            .unwrap(),
        receipt
    );
    let mut seen = Vec::new();
    let approval = wait_for(&events, &mut seen, "approval");
    assert_eq!(approval["params"]["request"]["tool"], "Write");
    let read = f
        .claude
        .dispatch("claude/thread/read", &json!({"threadId": LOCAL_ID}))
        .unwrap();
    assert_eq!(read["thread"]["desktop"]["approvals"][0]["requestId"], "perm-1");
    assert_eq!(read["thread"]["desktop"]["canSend"], false);
    f.claude
        .dispatch(
            "claude/request/respond",
            &json!({"threadId": LOCAL_ID, "requestId": "perm-1", "decision": "accept"}),
        )
        .unwrap();
    let done = wait_for(&events, &mut seen, "completed");
    assert_eq!(done["params"]["status"], "completed");
    let reply = seen
        .iter()
        .find(|e| e["params"]["kind"] == "update")
        .unwrap()
        .to_string();
    assert!(
        reply.contains("ALLOWED http://127.0.0.1:9/claude-desktop 1"),
        "{reply}"
    );
}

#[test]
fn creates_headless_session_with_sidebar_section_and_queues_followups() {
    let f = fixture_with_cli(MULTI_TURN_CLI);
    let app = f.claude.paths.app_data.as_ref().unwrap();
    fs::write(
        app.join("claude_desktop_config.json"),
        json!({
            "preferences": {
                "epitaxyPrefs": {
                    "dframe-code-sections": {
                        "acct/org": {
                            "sections": [
                                {"id": "cg-1", "kind": "manual", "name": "研发项目", "order": 1, "shown": true}
                            ]
                        }
                    },
                    "dframe-group-scopes": {
                        "acct/org": {
                            "assignments": { format!("code:{LOCAL_ID}"): "cg-1" }
                        }
                    }
                }
            }
        })
        .to_string(),
    )
    .unwrap();

    let events = f.claude.events();
    let req1 = uuid::Uuid::new_v4().to_string();
    let receipt = f
        .claude
        .dispatch(
            "claude/thread/create",
            &json!({"groupId": "cg-1", "requestId": req1, "text": "帮我分析下这个模块"}),
        )
        .unwrap();
    let thread_id = format!("cli:{req1}");
    assert_eq!(receipt["threadId"], thread_id);
    assert_eq!(receipt["groupId"], "cg-1");
    assert_eq!(receipt["accepted"], true);

    // Same requestId is strictly idempotent; different payload is rejected.
    assert_eq!(
        f.claude
            .dispatch(
                "claude/thread/create",
                &json!({"groupId": "cg-1", "requestId": req1, "text": "帮我分析下这个模块"}),
            )
            .unwrap(),
        receipt
    );

    // Enqueue a follow-up message while turn 1 is still running.
    let req2 = uuid::Uuid::new_v4().to_string();
    let q_receipt = f
        .claude
        .dispatch(
            "claude/turn/start",
            &json!({"threadId": thread_id, "requestId": req2, "text": "顺便补上单测"}),
        )
        .unwrap();
    assert_eq!(q_receipt["queued"], true);
    assert_eq!(q_receipt["queuePosition"], 1);

    // Wait for both turns to drain and complete.
    let mut seen = Vec::new();
    let done = wait_for(&events, &mut seen, "completed");
    assert_eq!(done["params"]["status"], "completed");
    let updates: Vec<String> = seen
        .iter()
        .filter(|e| e["params"]["kind"] == "update")
        .map(Value::to_string)
        .collect();
    assert!(updates.iter().any(|u| u.contains("turn-1") && u.contains("--session-id")));
    assert!(updates.iter().any(|u| u.contains("turn-2")));

    // Newly created session shows up in list under the chosen Desktop sidebar section.
    let list = f.claude.dispatch("claude/thread/list", &json!({})).unwrap();
    let created = list["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == thread_id)
        .expect("phone-created session must appear in list");
    assert_eq!(created["groupId"], "cg-1");
    assert_eq!(created["cwd"], f.cwd);
    assert_eq!(created["desktop"]["source"], "claude-cli");
}

#[test]
fn delivers_silently_via_uds_inbox_when_desktop_cli_is_live() {
    let f = fixture();
    let sock_path = f.root.path().join("live.sock");
    let listener = UnixListener::bind(&sock_path).unwrap();
    let sessions_dir = f.root.path().join("claude-home/sessions");
    fs::create_dir_all(&sessions_dir).unwrap();
    let pid = std::process::id();
    let token = "0123456789abcdef0123456789abcdef";
    fs::write(
        sessions_dir.join(format!("{pid}.json")),
        json!({
            "pid": pid,
            "sessionId": CLI_ID,
            "status": "idle",
            "messagingSocketPath": sock_path.to_string_lossy(),
            "updatedAt": crate::now_ms(),
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        sessions_dir.join(format!("{pid}.{}.key", "a".repeat(64))),
        json!({"peerToken": token}).to_string(),
    )
    .unwrap();
    fs::write(
        f.root.path().join("claude-home/settings.json"),
        json!({"crossSessionInbound": "accept"}).to_string(),
    )
    .unwrap();

    let server = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let lines: Vec<String> = BufReader::new(stream)
            .lines()
            .take(2)
            .map(|l| l.unwrap())
            .collect();
        lines
    });

    let req = uuid::Uuid::new_v4().to_string();
    let receipt = f
        .claude
        .dispatch(
            "claude/turn/start",
            &json!({"threadId": LOCAL_ID, "requestId": req, "text": "ping from phone"}),
        )
        .unwrap();
    assert_eq!(receipt["deliveredTo"], "desktop");
    assert_eq!(receipt["accepted"], true);
    let received = server.join().unwrap();
    assert!(received[0].contains(token));
    assert!(received[1].contains("ping from phone"));
    assert!(received[1].contains(&req));
}

#[test]
fn refuses_unknown_projects_and_sessions_without_inbox() {
    let f = fixture();
    let sessions = f.root.path().join("claude-home/sessions");
    fs::create_dir_all(&sessions).unwrap();
    fs::write(
        sessions.join("1.json"),
        json!({"pid": std::process::id(), "sessionId": CLI_ID, "status": "idle"}).to_string(),
    )
    .unwrap();
    let error = f
        .claude
        .dispatch(
            "claude/turn/start",
            &json!({"threadId": LOCAL_ID, "requestId": uuid::Uuid::new_v4().to_string(), "text": "go"}),
        )
        .unwrap_err();
    assert!(error.contains("不支持接收手机消息"), "{error}");
    let list = f.claude.dispatch("claude/thread/list", &json!({})).unwrap();
    assert_eq!(list["data"][0]["desktop"]["status"], "desktop-open");
    let create = f.claude.dispatch(
        "claude/thread/create",
        &json!({"cwd": "/", "requestId": uuid::Uuid::new_v4().to_string(), "text": "x"}),
    );
    assert!(create.unwrap_err().contains("已有 Claude 会话"));
}

#[test]
fn falls_back_to_native_cli_auth_without_desktop_gateway() {
    let root = tempfile::tempdir().unwrap();
    let cli = root.path().join("fake-claude");
    write_cli(&cli, FAKE_CLI);
    let storage = root.path().join("storage");
    let claude = Claude::with_paths(
        Paths {
            claude_home: root.path().join("claude-home"),
            app_data: None,
            registry: storage.join("claude-sessions.json"),
            cli_override: Some(cli),
        },
        crate::attachments::Attachments::open(&storage).unwrap(),
    );
    let cap = claude.capability();
    assert_eq!(cap["available"], true);
    assert_eq!(cap["authSource"], "native-cli");
}

#[test]
fn migrates_legacy_sessions_and_cleans_retired_ui_artifacts() {
    let f = fixture();
    let app = f.claude.paths.app_data.as_ref().unwrap();
    let desktop_cfg = app.join("claude_desktop_config.json");
    fs::write(
        &desktop_cfg,
        json!({
            "mcpServers": {
                "clawkit-bridge": {
                    "command": "/Applications/ClawKit Desktop.app/Contents/MacOS/cc-switch",
                    "args": ["--clawkit-claude-page-bridge", "/tmp/s.sock", "/tmp/t"]
                },
                "user-mcp": { "command": "npx", "args": ["my-mcp"] }
            }
        })
        .to_string(),
    )
    .unwrap();
    let proj_settings = PathBuf::from(&f.cwd).join(".claude/settings.local.json");
    fs::create_dir_all(proj_settings.parent().unwrap()).unwrap();
    fs::write(
        &proj_settings,
        json!({
            "hooks": {
                "PermissionRequest": [
                    {"hooks": [{"type": "command", "command": "'/Applications/ClawKit Desktop.app/cc-switch' --clawkit-claude-permission '/tmp/db'"}]},
                    {"hooks": [{"type": "command", "command": "my-user-hook"}]}
                ]
            }
        })
        .to_string(),
    )
    .unwrap();
    let old_db = f.claude.paths.registry.with_file_name("claude-native.sqlite");
    fs::create_dir_all(old_db.parent().unwrap()).unwrap();
    let legacy_sid = uuid::Uuid::new_v4().to_string();
    {
        let conn = rusqlite::Connection::open(&old_db).unwrap();
        conn.execute_batch(
            "CREATE TABLE owners(session TEXT PRIMARY KEY, cwd TEXT NOT NULL);
             CREATE TABLE headless_requests(session TEXT PRIMARY KEY, cwd TEXT NOT NULL, model TEXT, title TEXT NOT NULL, group_id TEXT, digest TEXT, accepted INTEGER NOT NULL, created_at INTEGER NOT NULL);",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO owners(session,cwd) VALUES(?1,?2)",
            rusqlite::params![&legacy_sid, &f.cwd],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO headless_requests(session,cwd,model,title,group_id,digest,accepted,created_at) VALUES(?1,?2,'claude-fable-5','旧手机会话','cg-old','abc',1,?3)",
            rusqlite::params![&legacy_sid, &f.cwd, crate::now_ms() as i64],
        )
        .unwrap();
    }

    let bridge_dir = f.root.path().join("bridge-dir");
    fs::create_dir_all(&bridge_dir).unwrap();
    fs::write(bridge_dir.join("claude-page-bridge.sock"), "x").unwrap();
    fs::write(bridge_dir.join("claude-page-bridge.token"), "x").unwrap();
    fs::write(bridge_dir.join("claude-page-bridge-status.json"), "{}").unwrap();

    cleanup::cleanup_legacy_artifacts(&f.claude.paths, &bridge_dir);

    assert!(!bridge_dir.join("claude-page-bridge.sock").exists());
    assert!(!bridge_dir.join("claude-page-bridge.token").exists());
    assert!(!bridge_dir.join("claude-page-bridge-status.json").exists());

    let cfg_after: Value = serde_json::from_slice(&fs::read(&desktop_cfg).unwrap()).unwrap();
    assert!(cfg_after["mcpServers"]["clawkit-bridge"].is_null());
    assert_eq!(cfg_after["mcpServers"]["user-mcp"]["command"], "npx");

    let hooks_after: Value = serde_json::from_slice(&fs::read(&proj_settings).unwrap()).unwrap();
    let perm_hooks = hooks_after["hooks"]["PermissionRequest"].as_array().unwrap();
    assert_eq!(perm_hooks.len(), 1);
    assert_eq!(perm_hooks[0]["hooks"][0]["command"], "my-user-hook");

    // Legacy headless_requests row is migrated seamlessly into the new store.
    let migrated = store::find(&f.claude.paths, &legacy_sid).unwrap().unwrap();
    assert_eq!(migrated.title, "旧手机会话");
    assert_eq!(migrated.group_id.as_deref(), Some("cg-old"));
}
