use super::*;
use std::{
    io::{BufRead, BufReader, Write},
    os::unix::{fs::PermissionsExt, net::UnixListener},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
};
#[test]
fn native_creation_is_account_scoped_and_reconciles_only_exact_client_id() {
    // Keep Unix socket paths short on macOS.
    let dir = tempfile::Builder::new()
        .prefix("ck-native-")
        .tempdir_in("/tmp")
        .unwrap();
    let home = dir.path();
    std::fs::create_dir(home.join("clawkit-runtime")).unwrap();
    std::fs::set_permissions(
        home.join("clawkit-runtime"),
        std::fs::Permissions::from_mode(0o700),
    )
    .unwrap();
    let socket = socket_path(home);
    let listener = UnixListener::bind(&socket).unwrap();
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600)).unwrap();
    let create_count = Arc::new(AtomicUsize::new(0));
    let count = create_count.clone();
    let project = uuid::Uuid::new_v4().to_string();
    let thread = uuid::Uuid::new_v4().to_string();
    let id = uuid::Uuid::new_v4().to_string();
    let (p, t, r, cwd) = (
        project.clone(),
        thread.clone(),
        id.clone(),
        home.to_string_lossy().to_string(),
    );
    let server = std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut line = String::new();
            BufReader::new(stream.try_clone().unwrap())
                .read_line(&mut line)
                .unwrap();
            let request: Value = serde_json::from_str(&line).unwrap();
            let result = match request["method"].as_str().unwrap() {
                "clawkit/status" => json!({"result":{"ready":true,"protocolVersion":1}}),
                "project/read" => json!({"result":{"project":{"id":p,"roots":[{"path":cwd}]}}}),
                "thread/start" => {
                    count.fetch_add(1, Ordering::SeqCst);
                    json!({"result":{"thread":{"id":t,"projectId":p,"cwd":cwd}}})
                }
                // Simulate lost first-turn response after the engine has accepted it.
                "turn/start" => json!({"error":{"code":-32002}}),
                "thread/read" => {
                    json!({"result":{"thread":{"id":t,"projectId":p,"turns":[{"items":[{"type":"userMessage","clientId":r}]}]}}})
                }
                "stop" => break,
                _ => panic!("unexpected request"),
            };
            writeln!(stream, "{result}").unwrap();
        }
    });
    let storage = home.join("account-a");
    let ledger = creation::NativeCreations::open(&storage).unwrap();
    let enabled = AtomicBool::new(true);
    let accepted = ledger
        .create(
            home,
            &id,
            &project,
            "synthetic",
            json!([{"type":"text","text":"synthetic","text_elements":[]}]),
            &enabled,
        )
        .unwrap();
    assert_eq!(accepted["status"], "accepted");
    assert_eq!(accepted["threadId"], thread);
    assert_eq!(
        ledger
            .create(
                home,
                &id,
                &project,
                "synthetic",
                json!([{"type":"text","text":"synthetic","text_elements":[]}]),
                &enabled
            )
            .unwrap(),
        accepted
    );
    assert!(ledger
        .create(home, &id, &project, "different", json!([]), &enabled)
        .is_err());
    assert_eq!(create_count.load(Ordering::SeqCst), 1);
    drop(ledger);
    assert_eq!(
        creation::NativeCreations::open(&storage)
            .unwrap()
            .read(home, &id, &project)
            .unwrap(),
        accepted
    );
    assert!(!creation::NativeCreations::open(&home.join("account-b"))
        .unwrap()
        .exists(&id));
    let mut stream = std::os::unix::net::UnixStream::connect(socket).unwrap();
    writeln!(stream, "{{\"method\":\"stop\"}}").unwrap();
    server.join().unwrap();
}

fn os_pipe() -> (std::fs::File, std::fs::File) {
    use std::os::fd::FromRawFd;
    let mut fds = [0; 2];
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
    unsafe { (std::fs::File::from_raw_fd(fds[0]), std::fs::File::from_raw_fd(fds[1])) }
}

#[test]
fn deferred_engine_bind_recovers_after_previous_lock_releases_and_preserves_ready_state() {
    use std::time::{Duration, Instant};
    let dir = tempfile::Builder::new()
        .prefix("ck-lock-")
        .tempdir_in("/tmp")
        .unwrap();
    let home = dir.path().to_path_buf();

    // Hold engine.lock like an exiting previous ChatGPT/Codex engine-relay.
    let (old_listener, old_lock, old_token) = endpoint::bind(&home).unwrap();
    let (desktop_in_r, mut desktop_in_w) = os_pipe();
    let (engine_in_r, engine_in_w) = os_pipe();
    let (engine_out_r, mut engine_out_w) = os_pipe();
    let (desktop_out_r, desktop_out_w) = os_pipe();

    let relay_home = home.clone();
    let relay_handle = std::thread::spawn(move || {
        runtime::run_relay_with_io(
            desktop_in_r,
            desktop_out_w,
            engine_in_w,
            engine_out_r,
            &relay_home,
        )
    });

    // Stdio must stay completely unblocked and track initialize while engine.lock is held.
    writeln!(
        desktop_in_w,
        "{}",
        json!({"id":1,"method":"initialize","params":{"clientInfo":{"name":"Codex Desktop"},"capabilities":{"experimentalApi":true}}})
    )
    .unwrap();
    desktop_in_w.flush().unwrap();
    let mut engine_reader = BufReader::new(engine_in_r);
    let mut forwarded = String::new();
    engine_reader.read_line(&mut forwarded).unwrap();
    assert!(forwarded.contains("\"initialize\""));

    writeln!(engine_out_w, "{}", json!({"id":1,"result":{"userAgent":"codex"}})).unwrap();
    engine_out_w.flush().unwrap();
    let mut desktop_reader = BufReader::new(desktop_out_r);
    let mut reply = String::new();
    desktop_reader.read_line(&mut reply).unwrap();
    assert!(reply.contains("\"userAgent\":\"codex\""));

    // Release previous engine's lock and socket; the new relay must take over automatically.
    endpoint::cleanup(&old_token);
    drop(old_listener);
    drop(old_lock);

    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline && !event_ready(&home) {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(ready(&home), "new relay should bind engine.sock and report ready");
    assert!(event_ready(&home), "new relay should report eventProtocolVersion=1");
    assert!(fork_ready(&home), "new relay should report threadFork=true");

    drop(engine_out_w);
    drop(desktop_in_w);
    relay_handle.join().unwrap().unwrap();
    assert!(!socket_path(&home).exists(), "engine.sock should be removed on relay exit");
}

#[test]
fn inode_safe_cleanup_does_not_remove_newer_socket() {
    use std::os::unix::fs::MetadataExt;
    let dir = tempfile::Builder::new()
        .prefix("ck-ino-")
        .tempdir_in("/tmp")
        .unwrap();
    let path = dir.path().join("engine.sock");
    let first = UnixListener::bind(&path).unwrap();
    let old_inode = std::fs::symlink_metadata(&path).unwrap().ino();
    drop(first);
    std::fs::remove_file(&path).unwrap();
    let second = UnixListener::bind(&path).unwrap();
    let new_inode = std::fs::symlink_metadata(&path).unwrap().ino();
    assert_ne!(old_inode, new_inode);
    endpoint::cleanup(&(path.clone(), old_inode));
    assert!(path.exists(), "cleanup with stale inode must not remove newer socket");
    drop(second);
    endpoint::cleanup(&(path.clone(), new_inode));
    assert!(!path.exists(), "cleanup with matching inode must remove socket");
}

#[test]
fn only_default_primary_desktop_server_is_adapted() {
    assert!(runtime::is_main(&[
        "-c",
        "features.code_mode_host=true",
        "app-server",
        "-c",
        "plugins.example.enabled=true"
    ]));
    for args in [
        vec!["--version"],
        vec!["app-server"],
        vec![
            "-c",
            "features.code_mode_host=true",
            "app-server",
            "generate-json-schema",
        ],
        vec![
            "-c",
            "features.code_mode_host=true",
            "app-server",
            "--listen=unix://",
        ],
        vec![
            "-c",
            "features.code_mode_host=true",
            "-c",
            "permissions.latex={}",
            "app-server",
        ],
    ] {
        assert!(!runtime::is_main(&args));
    }
}
