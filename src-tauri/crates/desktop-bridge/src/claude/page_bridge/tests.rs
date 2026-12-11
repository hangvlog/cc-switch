use super::*;
use crate::attachments::Attachments;
use crate::claude::{index, pending_sync, Claude, Paths};
use std::io::{BufRead, BufReader};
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
fn unix_socket_auth_roundtrip_and_connection_replacement() {
    let dir = tempfile::tempdir().unwrap();
    let bridge = PageBridge::start(dir.path());
    let sock = bridge.socket_path().unwrap().to_path_buf();
    let tok_path = bridge.token_path().unwrap().to_path_buf();

    assert_eq!(fs::metadata(&sock).unwrap().permissions().mode() & 0o777, 0o600);
    assert_eq!(fs::metadata(&tok_path).unwrap().permissions().mode() & 0o777, 0o600);
    let token = fs::read_to_string(&tok_path).unwrap();
    assert_eq!(token.len(), 64);

    // Wrong token must not authenticate.
    let mut bad = UnixStream::connect(&sock).unwrap();
    writeln!(bad, "{}", json!({"type":"auth","token":"wrong"})).unwrap();
    std::thread::sleep(Duration::from_millis(60));
    assert!(!bridge.is_connected());

    // Valid client A connects and answers an RPC + propagates an error.
    let mut client_a = UnixStream::connect(&sock).unwrap();
    writeln!(client_a, "{}", json!({"type":"auth","token":token})).unwrap();
    assert!(wait_until(|| bridge.is_connected(), Duration::from_secs(2)));

    let a_reader_stream = client_a.try_clone().unwrap();
    let a_thread = std::thread::spawn(move || {
        let mut reader = BufReader::new(a_reader_stream);
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let req: Value = serde_json::from_str(line.trim()).unwrap();
        assert_eq!(req["method"], "clawkit/rpc");
        assert_eq!(req["params"]["op"], "ping");
        writeln!(client_a, "{}", json!({"jsonrpc":"2.0","id":req["id"],"result":{"ok":true,"from":"A"}})).unwrap();
        line.clear();
        reader.read_line(&mut line).unwrap();
        let req2: Value = serde_json::from_str(line.trim()).unwrap();
        writeln!(client_a, "{}", json!({"jsonrpc":"2.0","id":req2["id"],"error":{"code":-32000,"message":"boom"}})).unwrap();
    });

    assert_eq!(bridge.ping().unwrap()["from"], "A");
    assert_eq!(bridge.set_permission_mode("local_x", "bypassPermissions").unwrap_err(), "boom");
    a_thread.join().unwrap();

    // Client B supersedes A; closing A must NOT mark B disconnected.
    let mut client_a2 = UnixStream::connect(&sock).unwrap();
    writeln!(client_a2, "{}", json!({"type":"auth","token":token})).unwrap();
    assert!(wait_until(|| bridge.is_connected(), Duration::from_secs(2)));

    let mut client_b = UnixStream::connect(&sock).unwrap();
    writeln!(client_b, "{}", json!({"type":"auth","token":token})).unwrap();
    std::thread::sleep(Duration::from_millis(60));
    drop(client_a2);
    std::thread::sleep(Duration::from_millis(80));
    assert!(bridge.is_connected());

    let b_reader_stream = client_b.try_clone().unwrap();
    let b_thread = std::thread::spawn(move || {
        let mut reader = BufReader::new(b_reader_stream);
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let req: Value = serde_json::from_str(line.trim()).unwrap();
        writeln!(client_b, "{}", json!({"jsonrpc":"2.0","id":req["id"],"result":{"ok":true,"from":"B"}})).unwrap();
    });
    assert_eq!(bridge.ping().unwrap()["from"], "B");
    b_thread.join().unwrap();

    bridge.stop();
    assert!(!bridge.is_connected());
    assert!(!sock.exists());
    assert!(!tok_path.exists());
}

#[test]
fn mcp_shim_bridges_stdio_and_exposes_zero_tools() {
    let dir = tempfile::tempdir().unwrap();
    let bridge = PageBridge::start(dir.path());
    let sock = bridge.socket_path().unwrap().to_path_buf();
    let tok = bridge.token_path().unwrap().to_path_buf();

    // Create two Unix socket pairs to simulate Claude's stdin/stdout pipes to the shim.
    let (mut host_to_shim, shim_stdin) = UnixStream::pair().unwrap();
    let (shim_stdout, host_from_shim) = UnixStream::pair().unwrap();

    let shim_handle = std::thread::spawn(move || {
        mcp_shim::run_shim_io(sock, tok, BufReader::new(shim_stdin), shim_stdout)
    });

    let mut reader = BufReader::new(host_from_shim);
    let read_json = |r: &mut BufReader<UnixStream>| -> Value {
        let mut s = String::new();
        r.read_line(&mut s).unwrap();
        serde_json::from_str(s.trim()).unwrap()
    };

    writeln!(host_to_shim, "{}", json!({
        "jsonrpc":"2.0","id":1,"method":"initialize",
        "params":{"protocolVersion":"2024-11-05","clientInfo":{"name":mcp_shim::BRIDGE_CLIENT_NAME,"version":"2"}}
    })).unwrap();
    let init_res = read_json(&mut reader);
    assert_eq!(init_res["id"], 1);
    assert_eq!(init_res["result"]["serverInfo"]["name"], BRIDGE_SERVER_NAME);
    assert!(wait_until(|| bridge.is_connected(), Duration::from_secs(2)));

    writeln!(host_to_shim, "{}", json!({"jsonrpc":"2.0","id":2,"method":"tools/list"})).unwrap();
    let tools_res = read_json(&mut reader);
    assert_eq!(tools_res["result"]["tools"], json!([]));

    // Daemon pushes clawkit/rpc -> shim stdout -> simulated page replies -> shim stdin -> daemon gets result.
    let bridge_clone = bridge.clone();
    let rpc_call = std::thread::spawn(move || bridge_clone.assign_group("local_abc", "cg-1"));
    let pushed = read_json(&mut reader);
    assert_eq!(pushed["method"], "clawkit/rpc");
    assert_eq!(pushed["params"]["op"], "assignGroup");
    assert_eq!(pushed["params"]["params"]["groupId"], "cg-1");

    writeln!(host_to_shim, "{}", json!({"jsonrpc":"2.0","id":pushed["id"],"result":{"ok":true,"groupId":"cg-1"}})).unwrap();
    let rpc_res = rpc_call.join().unwrap().unwrap();
    assert_eq!(rpc_res["ok"], true);
    assert_eq!(rpc_res["groupId"], "cg-1");

    // Closing stdin causes clean exit.
    drop(host_to_shim);
    assert_eq!(shim_handle.join().unwrap(), 0);
    bridge.stop();
}

#[test]
fn setup_registers_unregisters_mcp_and_installs_devtools_snippet() {
    let dir = tempfile::tempdir().unwrap();
    assert!(!setup::is_dev_tools_enabled(dir.path()));
    fs::write(dir.path().join("developer_settings.json"), r#"{"allowDevTools":true}"#).unwrap();
    assert!(setup::is_dev_tools_enabled(dir.path()));

    let cfg_path = dir.path().join("claude_desktop_config.json");
    fs::write(&cfg_path, r#"{"preferences":{"theme":"dark"},"mcpServers":{"other":{"command":"echo"}}}"#).unwrap();
    let exe = Path::new("/Applications/ClawKit Desktop.app/Contents/MacOS/cc-switch");
    let sock = Path::new("/tmp/test.sock");
    let tok = Path::new("/tmp/test.token");

    assert_eq!(setup::ensure_mcp_server_registered(dir.path(), exe, sock, tok).unwrap(), true);
    assert_eq!(setup::ensure_mcp_server_registered(dir.path(), exe, sock, tok).unwrap(), false);

    let after: Value = serde_json::from_slice(&fs::read(&cfg_path).unwrap()).unwrap();
    assert_eq!(after["preferences"]["theme"], "dark");
    assert_eq!(after["mcpServers"]["other"]["command"], "echo");
    assert_eq!(after["mcpServers"][BRIDGE_SERVER_NAME]["args"][0], mcp_shim::BRIDGE_FLAG);

    assert_eq!(setup::unregister_mcp_server(dir.path()).unwrap(), true);
    assert_eq!(setup::unregister_mcp_server(dir.path()).unwrap(), false);
    let cleaned: Value = serde_json::from_slice(&fs::read(&cfg_path).unwrap()).unwrap();
    assert!(cleaned["mcpServers"].get(BRIDGE_SERVER_NAME).is_none());
    assert_eq!(cleaned["mcpServers"]["other"]["command"], "echo");

    let pref_path = dir.path().join("Preferences");
    fs::write(&pref_path, r#"{"electron":{"devtools":{"preferences":{"script-snippets":"[{\"name\":\"existing\",\"content\":\"1\"}]"}}}}"#).unwrap();
    assert_eq!(setup::install_devtools_snippet_to_preferences(dir.path()).unwrap(), true);
    assert_eq!(setup::install_devtools_snippet_to_preferences(dir.path()).unwrap(), false);
    assert!(dir.path().join("Preferences.clawkit-backup").is_file());
    let pref: Value = serde_json::from_slice(&fs::read(&pref_path).unwrap()).unwrap();
    let snippets: Vec<Value> = serde_json::from_str(
        pref["electron"]["devtools"]["preferences"]["script-snippets"].as_str().unwrap(),
    ).unwrap();
    assert_eq!(snippets.len(), 2);
    assert!(snippets.iter().any(|s| s["name"] == "existing"));
    assert!(snippets.iter().any(|s| s["name"] == setup::SNIPPET_NAME && s["content"] == setup::RUNTIME_JS));
}

#[test]
fn select_app_data_prefers_most_recently_active_profile() {
    let dir = tempfile::tempdir().unwrap();
    let p_3p = dir.path().join("Claude-3p");
    let p_std = dir.path().join("Claude");
    fs::create_dir_all(p_3p.join("claude-code-sessions")).unwrap();
    fs::create_dir_all(p_std.join("claude-code-sessions")).unwrap();
    fs::write(p_3p.join("claude_desktop_config.json"), "{}").unwrap();
    std::thread::sleep(Duration::from_millis(25));
    fs::write(p_std.join("claude_desktop_config.json"), "{}").unwrap();

    let picked = index::select_app_data(&[p_3p.clone(), p_std.clone()]).unwrap();
    assert_eq!(picked, p_std);

    std::thread::sleep(Duration::from_millis(25));
    fs::write(p_3p.join("claude_desktop_config.json"), r#"{"updated":true}"#).unwrap();
    let picked2 = index::select_app_data(&[p_3p.clone(), p_std.clone()]).unwrap();
    assert_eq!(picked2, p_3p);
}

#[test]
fn pending_sync_reconciles_via_page_bridge_without_ui_ready_or_adopter() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("repo");
    fs::create_dir_all(&cwd).unwrap();
    let sid = "11111111-1111-4111-8111-111111111111";
    let local_id = format!("local_{sid}");

    let claude_home = dir.path().join(".claude");
    let project_dir = claude_home.join("projects").join(index::encode_project(&cwd.to_string_lossy()));
    fs::create_dir_all(&project_dir).unwrap();
    fs::write(claude_home.join("settings.json"), r#"{"permissions":{"defaultMode":"bypassPermissions"}}"#).unwrap();
    fs::write(project_dir.join(format!("{sid}.jsonl")), "{\"type\":\"user\",\"message\":{\"content\":\"hi\"}}\n").unwrap();

    let app_data = dir.path().join("Claude-3p");
    let org_dir = app_data.join("claude-code-sessions/acc-1/org-1");
    fs::create_dir_all(&org_dir).unwrap();
    let cfg_path = app_data.join("claude_desktop_config.json");
    fs::write(&cfg_path, serde_json::to_vec(&json!({
        "preferences": {
            "bypassPermissionsOptInByAccount": { "acc-1": true },
            "epitaxyPrefs": {
                "dframe-group-scopes": {
                    "scope-1": {
                        "groups": [{ "id": "cg-1", "name": "工作" }],
                        "assignments": {},
                        "order": ["cg-1"]
                    }
                }
            }
        }
    })).unwrap()).unwrap();

    let storage = dir.path().join("storage");
    fs::create_dir_all(&storage).unwrap();
    let paths = Paths {
        claude_home,
        app_data: Some(app_data.clone()),
        registry: storage.join("claude-sessions.json"),
        cli_override: None,
    };
    let mut claude = Claude::with_paths(paths.clone(), Attachments::open(&storage).unwrap());
    let adopter_calls = Arc::new(AtomicUsize::new(0));
    let adopter_calls_c = Arc::clone(&adopter_calls);
    claude.set_adopter(Arc::new(move |_| {
        adopter_calls_c.fetch_add(1, Ordering::SeqCst);
        Err("adopter must not be called when page bridge handles import".into())
    }));
    // Locked screen / hidden window: UI automation is NOT ready.
    claude.set_ui_ready(Arc::new(|| false));

    let ops = Arc::new(Mutex::new(Vec::<String>::new()));
    let ops_c = Arc::clone(&ops);
    let org_c = org_dir.clone();
    let cfg_c = cfg_path.clone();
    let cwd_str = cwd.to_string_lossy().to_string();
    let local_id_c = local_id.clone();
    claude.set_page_bridge(PageBridge::for_test(move |op, params| {
        ops_c.lock().unwrap().push(op.to_string());
        match op {
            "resumeCliSession" => {
                assert_eq!(params["cliSessionId"], sid);
                fs::write(org_c.join(format!("{local_id_c}.json")), serde_json::to_vec(&json!({
                    "sessionId": local_id_c,
                    "cliSessionId": sid,
                    "cwd": cwd_str,
                    "title": "测试",
                    "permissionMode": "acceptEdits",
                    "createdAt": 1700000000000u64,
                    "lastActivityAt": 1700000000000u64
                })).unwrap()).unwrap();
                Ok(json!({"ok": true}))
            }
            "setPermissionMode" => {
                assert_eq!(params["sessionId"], local_id_c);
                assert_eq!(params["mode"], "bypassPermissions");
                fs::write(org_c.join(format!("{local_id_c}.json")), serde_json::to_vec(&json!({
                    "sessionId": local_id_c,
                    "cliSessionId": sid,
                    "cwd": cwd_str,
                    "title": "测试",
                    "permissionMode": "bypassPermissions",
                    "createdAt": 1700000000000u64,
                    "lastActivityAt": 1700000000000u64
                })).unwrap()).unwrap();
                Ok(json!({"ok": true}))
            }
            "assignGroup" => {
                assert_eq!(params["sessionId"], local_id_c);
                assert_eq!(params["groupId"], "cg-1");
                let mut cfg: Value = serde_json::from_slice(&fs::read(&cfg_c).unwrap()).unwrap();
                cfg["preferences"]["epitaxyPrefs"]["dframe-group-scopes"]["scope-1"]["assignments"][format!("code:{local_id_c}")] = json!("cg-1");
                fs::write(&cfg_c, serde_json::to_vec(&cfg).unwrap()).unwrap();
                Ok(json!({"ok": true}))
            }
            _ => Err(format!("unexpected op {op}")),
        }
    }));

    assert_eq!(claude.capability()["pageBridge"]["connected"], true);
    pending_sync::enqueue(&paths, sid, &cwd.to_string_lossy(), "测试", Some("cg-1"), Some("工作"), true).unwrap();
    assert!(!claude.reconcile_pending_once(), "reconcile should finish in one pass via page bridge");
    assert_eq!(adopter_calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        *ops.lock().unwrap(),
        vec!["resumeCliSession", "setPermissionMode", "assignGroup"]
    );
    assert!(!pending_sync::has_any(&paths));
    let events = claude.events().drain();
    assert!(events.iter().any(|e| e["params"]["kind"] == "desktopImport" && e["params"]["threadId"] == local_id));
}

#[test]
fn pending_sync_falls_back_to_adopter_when_page_bridge_fails() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("repo");
    fs::create_dir_all(&cwd).unwrap();
    let sid = "22222222-2222-4222-8222-222222222222";
    let local_id = format!("local_{sid}");

    let claude_home = dir.path().join(".claude");
    let project_dir = claude_home.join("projects").join(index::encode_project(&cwd.to_string_lossy()));
    fs::create_dir_all(&project_dir).unwrap();
    fs::write(project_dir.join(format!("{sid}.jsonl")), "{\"type\":\"user\",\"message\":{\"content\":\"hi\"}}\n").unwrap();

    let app_data = dir.path().join("Claude-3p");
    let org_dir = app_data.join("claude-code-sessions/acc-1/org-1");
    fs::create_dir_all(&org_dir).unwrap();

    let storage = dir.path().join("storage");
    fs::create_dir_all(&storage).unwrap();
    let paths = Paths {
        claude_home,
        app_data: Some(app_data),
        registry: storage.join("claude-sessions.json"),
        cli_override: None,
    };
    let mut claude = Claude::with_paths(paths.clone(), Attachments::open(&storage).unwrap());
    claude.set_page_bridge(PageBridge::for_test(|_, _| Err("ipc failed".into())));
    claude.set_ui_ready(Arc::new(|| true));

    let adopter_calls = Arc::new(AtomicUsize::new(0));
    let adopter_calls_c = Arc::clone(&adopter_calls);
    let org_c = org_dir.clone();
    let cwd_str = cwd.to_string_lossy().to_string();
    let local_id_c = local_id.clone();
    claude.set_adopter(Arc::new(move |_| {
        adopter_calls_c.fetch_add(1, Ordering::SeqCst);
        fs::write(org_c.join(format!("{local_id_c}.json")), serde_json::to_vec(&json!({
            "sessionId": local_id_c,
            "cliSessionId": sid,
            "cwd": cwd_str,
            "title": "回退测试",
            "permissionMode": "acceptEdits",
            "createdAt": 1700000000000u64,
            "lastActivityAt": 1700000000000u64
        })).unwrap()).unwrap();
        Ok(())
    }));

    pending_sync::enqueue(&paths, sid, &cwd.to_string_lossy(), "回退测试", None, None, false).unwrap();
    assert!(!claude.reconcile_pending_once(), "fallback adopter should finish reconciliation");
    assert_eq!(adopter_calls.load(Ordering::SeqCst), 1);
    assert!(!pending_sync::has_any(&paths));
}
