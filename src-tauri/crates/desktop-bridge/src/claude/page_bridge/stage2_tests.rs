use super::*;
use crate::attachments::Attachments;
use crate::claude::{index, Claude, Paths};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::sync::{atomic::AtomicUsize, Mutex};

fn wait_until(cond: impl Fn() -> bool, max: Duration) -> bool {
    let deadline = std::time::Instant::now() + max;
    while std::time::Instant::now() < deadline {
        if cond() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    cond()
}

#[test]
fn non_bridge_mcp_client_cannot_hijack_page_bridge_socket() {
    let dir = tempfile::tempdir().unwrap();
    let bridge = PageBridge::start(dir.path());
    let sock = bridge.socket_path().unwrap().to_path_buf();
    let tok = bridge.token_path().unwrap().to_path_buf();

    let (mut host_to_shim, shim_stdin) = UnixStream::pair().unwrap();
    let (shim_stdout, host_from_shim) = UnixStream::pair().unwrap();

    let handle = std::thread::spawn(move || {
        mcp_shim::run_shim_io(sock, tok, BufReader::new(shim_stdin), shim_stdout)
    });

    let mut reader = BufReader::new(host_from_shim);
    let mut line = String::new();

    writeln!(host_to_shim, "{}", json!({
        "jsonrpc":"2.0","id":0,"method":"initialize",
        "params":{"protocolVersion":"2025-11-25","clientInfo":{"name":"local-agent-mode-clawkit-bridge","version":"1.0.0"}}
    })).unwrap();
    reader.read_line(&mut line).unwrap();
    let init: Value = serde_json::from_str(line.trim()).unwrap();
    assert_eq!(init["result"]["serverInfo"]["name"], BRIDGE_SERVER_NAME);

    line.clear();
    writeln!(host_to_shim, "{}", json!({"jsonrpc":"2.0","id":1,"method":"tools/list"})).unwrap();
    reader.read_line(&mut line).unwrap();
    let tools: Value = serde_json::from_str(line.trim()).unwrap();
    assert_eq!(tools["result"]["tools"], json!([]));

    // Must never connect to the daemon Unix socket when initialized by Claude's internal MCP client.
    std::thread::sleep(Duration::from_millis(120));
    assert!(!bridge.is_connected());

    drop(host_to_shim);
    assert_eq!(handle.join().unwrap(), 0);
    bridge.stop();
}

#[test]
fn snapshot_push_populates_live_cache_wakes_on_connect_and_clears_on_disconnect() {
    let dir = tempfile::tempdir().unwrap();
    let bridge = PageBridge::start(dir.path());
    let sock = bridge.socket_path().unwrap().to_path_buf();
    let tok_path = bridge.token_path().unwrap().to_path_buf();
    let token = fs::read_to_string(&tok_path).unwrap();

    let connect_hits = Arc::new(AtomicUsize::new(0));
    let connect_hits_c = Arc::clone(&connect_hits);
    bridge.set_on_connect(Arc::new(move || {
        connect_hits_c.fetch_add(1, Ordering::SeqCst);
    }));

    let mut client = UnixStream::connect(&sock).unwrap();
    writeln!(client, "{}", json!({"type":"auth","token":token})).unwrap();
    assert!(wait_until(|| bridge.is_connected(), Duration::from_secs(2)));
    assert_eq!(connect_hits.load(Ordering::SeqCst), 1);

    writeln!(client, "{}", json!({
        "jsonrpc": "2.0",
        "method": "clawkit/sessionSnapshot",
        "params": {
            "ts": crate::now_ms(),
            "sessions": [
                {
                    "sessionId": "local_aaa",
                    "isRunning": true,
                    "turnRunning": true,
                    "hasBackgroundActivity": true,
                    "hasBackgroundWork": false,
                    "permissionMode": "bypassPermissions",
                    "lastActivityAt": 1700000005000u64
                },
                {
                    "sessionId": "local_bbb",
                    "isRunning": false,
                    "turnRunning": false,
                    "hasBackgroundActivity": false,
                    "hasBackgroundWork": true,
                    "permissionMode": "acceptEdits",
                    "lastActivityAt": 1700000001000u64
                }
            ]
        }
    })).unwrap();

    assert!(wait_until(|| bridge.live_session("local_aaa").is_some(), Duration::from_secs(2)));
    let a = bridge.live_session("local_aaa").unwrap();
    assert!(a.is_busy());
    assert!(a.has_background());
    assert_eq!(a.permission_mode.as_deref(), Some("bypassPermissions"));

    let st = bridge.status_json(None);
    assert_eq!(st["connected"], true);
    assert_eq!(st["snapshotFresh"], true);
    assert_eq!(st["liveSessionCount"], 2);
    assert_eq!(st["liveRunningCount"], 1);
    assert_eq!(st["liveBackgroundCount"], 2);

    // Dropping the client clears live cache immediately.
    drop(client);
    assert!(wait_until(|| !bridge.is_connected(), Duration::from_secs(2)));
    assert!(bridge.live_session("local_aaa").is_none());
    bridge.stop();
}

#[test]
fn claude_list_merges_live_state_pins_background_active_and_routes_interrupt() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("repo");
    fs::create_dir_all(&cwd).unwrap();
    let sid_busy = "33333333-3333-4333-8333-333333333333";
    let sid_idle = "44444444-4444-4444-8444-444444444444";
    let local_busy = format!("local_{sid_busy}");
    let local_idle = format!("local_{sid_idle}");

    let claude_home = dir.path().join(".claude");
    let project_dir = claude_home.join("projects").join(index::encode_project(&cwd.to_string_lossy()));
    fs::create_dir_all(&project_dir).unwrap();
    fs::write(project_dir.join(format!("{sid_busy}.jsonl")), "{\"type\":\"user\",\"message\":{\"content\":\"old\"}}\n").unwrap();
    fs::write(project_dir.join(format!("{sid_idle}.jsonl")), "{\"type\":\"user\",\"message\":{\"content\":\"new\"}}\n").unwrap();

    let app_data = dir.path().join("Claude-3p");
    let org_dir = app_data.join("claude-code-sessions/acc-1/org-1");
    fs::create_dir_all(&org_dir).unwrap();
    fs::write(org_dir.join(format!("{local_busy}.json")), serde_json::to_vec(&json!({
        "sessionId": local_busy,
        "cliSessionId": sid_busy,
        "cwd": cwd.to_string_lossy(),
        "title": "后台任务会话",
        "createdAt": 1700000000000u64,
        "lastActivityAt": 1700000001000u64
    })).unwrap()).unwrap();
    fs::write(org_dir.join(format!("{local_idle}.json")), serde_json::to_vec(&json!({
        "sessionId": local_idle,
        "cliSessionId": sid_idle,
        "cwd": cwd.to_string_lossy(),
        "title": "更新但空闲会话",
        "createdAt": 1700000000000u64,
        "lastActivityAt": 1700000009000u64
    })).unwrap()).unwrap();

    let storage = dir.path().join("storage");
    fs::create_dir_all(&storage).unwrap();
    let paths = Paths {
        claude_home,
        app_data: Some(app_data),
        registry: storage.join("claude-sessions.json"),
        cli_override: None,
    };
    let mut claude = Claude::with_paths(paths, Attachments::open(&storage).unwrap());

    let interrupted = Arc::new(Mutex::new(Vec::<String>::new()));
    let interrupted_c = Arc::clone(&interrupted);
    let bridge = PageBridge::for_test(move |op, params| {
        if op == "interruptSession" {
            interrupted_c.lock().unwrap().push(params["sessionId"].as_str().unwrap().to_string());
            return Ok(json!({"ok": true}));
        }
        Err(format!("unexpected {op}"))
    });
    bridge.apply_test_snapshot(json!([
        {
            "sessionId": local_busy,
            "isRunning": true,
            "turnRunning": true,
            "hasBackgroundActivity": true,
            "hasBackgroundWork": true,
            "lastActivityAt": 1700000002000u64
        },
        {
            "sessionId": local_idle,
            "isRunning": false,
            "turnRunning": false,
            "hasBackgroundActivity": false,
            "hasBackgroundWork": false,
            "lastActivityAt": 1700000009000u64
        }
    ]));
    claude.set_page_bridge(bridge);

    let list = claude.dispatch("claude/thread/list", &json!({"limit": 10})).unwrap();
    let data = list["data"].as_array().unwrap();
    assert_eq!(data.len(), 2);
    // Busy/background session ranks ahead of newer idle session.
    assert_eq!(data[0]["id"], local_busy);
    assert_eq!(data[0]["desktop"]["status"], "running");
    assert_eq!(data[0]["desktop"]["canInterrupt"], true);
    assert_eq!(data[0]["desktop"]["backgroundActivity"], true);
    assert_eq!(data[0]["desktop"]["backgroundWork"], true);
    assert_eq!(data[0]["desktop"]["pageBridgeLive"], true);
    assert_eq!(data[1]["id"], local_idle);
    assert_eq!(data[1]["desktop"]["canInterrupt"], false);

    // Interrupting a desktop-live session routes through PageBridge.
    let res = claude.dispatch("claude/turn/interrupt", &json!({"threadId": local_busy})).unwrap();
    assert_eq!(res["interrupted"], true);
    assert_eq!(res["via"], "pageBridge");
    assert_eq!(*interrupted.lock().unwrap(), vec![local_busy]);

    // Read-only status RPC reflects live counts.
    let pb_status = claude.dispatch("claude/pageBridge/status", &json!({})).unwrap();
    assert_eq!(pb_status["connected"], true);
    assert_eq!(pb_status["liveRunningCount"], 1);
    assert_eq!(pb_status["liveBackgroundCount"], 1);
}

#[test]
fn lifecycle_reload_detector_and_policy_gates() {
    let dir = tempfile::tempdir().unwrap();
    let log_path = dir.path().join("main.log");
    fs::write(&log_path, "2026-12-11 22:00:00 [info] Loaded app://localhost (old)\n").unwrap();

    // Opening at EOF ignores pre-existing startup lines.
    let mut det = lifecycle::LogReloadDetector::open_at_eof(log_path.clone());
    assert_eq!(det.poll_reloads(), 0);

    // Appending a new reload line triggers detection.
    {
        let mut f = fs::OpenOptions::new().append(true).open(&log_path).unwrap();
        writeln!(f, "2026-12-11 22:05:00 [info] unrelated line").unwrap();
        writeln!(f, "2026-12-11 22:05:01 [info] Loaded app://localhost (web commit local)").unwrap();
    }
    assert_eq!(det.poll_reloads(), 1);
    assert_eq!(det.poll_reloads(), 0);

    // Log rotation (truncation / replacement) resets offset and detects fresh loads.
    fs::write(&log_path, "2026-12-11 22:10:00 [info] Loaded https://claude.ai\n").unwrap();
    assert_eq!(det.poll_reloads(), 1);

    // Policy gates: opt-in, devTools, disconnected, cooldown & immediate reload override.
    assert!(!lifecycle::should_attempt_inject(false, true, false, true, 0, 1000));
    assert!(!lifecycle::should_attempt_inject(true, false, false, true, 0, 1000));
    assert!(!lifecycle::should_attempt_inject(true, true, true, true, 0, 1000));
    assert!(lifecycle::should_attempt_inject(true, true, false, false, 0, 1000));
    assert!(!lifecycle::should_attempt_inject(true, true, false, false, 1000, 1000 + 5_000));
    assert!(lifecycle::should_attempt_inject(true, true, false, true, 1000, 1000 + 5_000));
    assert!(lifecycle::should_attempt_inject(true, true, false, false, 1000, 1000 + lifecycle::RETRY_COOLDOWN_MS));

    // Config file opt-in check.
    let app_dir = dir.path().join("Claude-3p");
    fs::create_dir_all(&app_dir).unwrap();
    assert!(!lifecycle::auto_inject_opted_in(&app_dir));
    assert_eq!(setup::set_auto_inject_enabled(&app_dir, true).unwrap(), true);
    assert_eq!(setup::set_auto_inject_enabled(&app_dir, true).unwrap(), false);
    assert!(lifecycle::auto_inject_opted_in(&app_dir));
    assert_eq!(setup::set_dev_tools_enabled(&app_dir, true).unwrap(), true);
    assert!(setup::is_dev_tools_enabled(&app_dir));

    // Persisted daemon status file reflects live PID and clears when stopped.
    let bridge = PageBridge::start(dir.path());
    let st = lifecycle::read_daemon_status(dir.path(), Some(&app_dir));
    assert_eq!(st["serviceAlive"], true);
    assert_eq!(st["connected"], false);
    assert_eq!(st["devToolsEnabled"], true);
    assert_eq!(st["autoInjectEnabled"], true);
    bridge.stop();
}
