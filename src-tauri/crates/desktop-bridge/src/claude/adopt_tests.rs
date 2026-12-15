use super::*;
use serde_json::json;
use std::fs;

struct FakePlatform {
    running: bool,
    idle: Option<f64>,
    front: Option<String>,
    write_record_on_open: Option<std::path::PathBuf>,
    opened: Mutex<Vec<String>>,
    restored: Mutex<Vec<String>>,
}

impl Platform for FakePlatform {
    fn desktop_running(&self) -> bool {
        self.running
    }
    fn idle_seconds(&self) -> Option<f64> {
        self.idle
    }
    fn frontmost_app(&self) -> Option<String> {
        self.front.clone()
    }
    fn open_resume_url(&self, url: &str) -> Result<(), String> {
        self.opened.lock().unwrap().push(url.to_string());
        if let Some(path) = &self.write_record_on_open {
            let id = url.split("session=").nth(1).unwrap_or("");
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(
                path,
                json!({
                    "sessionId": format!("local_{id}"),
                    "cliSessionId": id,
                    "cwd": "/tmp",
                    "title": "Test"
                })
                .to_string(),
            )
            .unwrap();
        }
        Ok(())
    }
    fn restore_app(&self, app_id: &str) {
        self.restored.lock().unwrap().push(app_id.to_string());
    }
}

fn setup_session(root: &std::path::Path, cli_id: &str) -> (Paths, std::path::PathBuf) {
    let cwd = root.join("proj");
    let claude_home = root.join("claude-home");
    let app = root.join("Claude-3p");
    let storage = root.join("storage");
    fs::create_dir_all(&cwd).unwrap();
    let proj = claude_home
        .join("projects")
        .join(index::encode_project(&cwd.to_string_lossy()));
    fs::create_dir_all(&proj).unwrap();
    fs::write(proj.join(format!("{cli_id}.jsonl")), "{\"type\":\"user\"}\n").unwrap();
    let org = app.join("claude-code-sessions/acct/org");
    fs::create_dir_all(&org).unwrap();
    let paths = Paths {
        claude_home,
        app_data: Some(app),
        registry: storage.join("claude-sessions.json"),
        cli_override: None,
    };
    store::begin_create(
        &paths,
        cli_id,
        &cwd.to_string_lossy(),
        Some("claude-fable-5"),
        "你好呀",
        Some("cg-1"),
        "bypassPermissions",
        "digest-1",
    )
    .unwrap();
    store::finish_create(&paths, cli_id, true).unwrap();
    (paths, org.join(format!("local_{cli_id}.json")))
}

#[test]
fn parses_macos_idle_and_bundle_id() {
    let sample = "  | |   \"HIDIdleTime\" = 4250000000\n";
    assert!((parse_hid_idle_seconds(sample).unwrap() - 4.25).abs() < 1e-6);
    assert_eq!(
        parse_lsappinfo_bundle_id("\"CFBundleIdentifier\"=\"com.deepseek.dsh\"\n").as_deref(),
        Some("com.deepseek.dsh")
    );
    assert_eq!(parse_lsappinfo_bundle_id("\"CFBundleIdentifier\"=[ NULL ]"), None);
}

#[test]
fn adopts_pending_session_and_restores_frontmost_app() {
    let dir = tempfile::tempdir().unwrap();
    let cli_id = "9d583d91-9702-4678-92d8-d2ea84d5afae";
    let (paths, local_json) = setup_session(dir.path(), cli_id);
    let platform = FakePlatform {
        running: true,
        idle: Some(5.0),
        front: Some("com.deepseek.dsh".into()),
        write_record_on_open: Some(local_json),
        opened: Mutex::new(Vec::new()),
        restored: Mutex::new(Vec::new()),
    };

    let out = sync_once(
        &paths,
        &Turns::default(),
        &platform,
        Duration::from_millis(200),
        Duration::from_millis(10),
    );
    assert!(!out.pending_remaining);
    assert_eq!(
        platform.opened.lock().unwrap().as_slice(),
        &[format!("claude://resume?session={cli_id}")]
    );
    assert_eq!(
        platform.restored.lock().unwrap().as_slice(),
        &["com.deepseek.dsh"]
    );
    assert!(store::pending_desktop_sync(&paths).is_empty());
    let listed = index::sessions(&paths, false);
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, format!("local_{cli_id}"));
    assert_eq!(listed[0].group_id.as_deref(), Some("cg-1"));
    assert_eq!(
        index::resolve(&paths, &format!("cli:{cli_id}")).unwrap().group_id.as_deref(),
        Some("cg-1")
    );
}

#[test]
fn defers_while_user_is_actively_typing_without_burning_attempts() {
    let dir = tempfile::tempdir().unwrap();
    let cli_id = "ba23a696-3a50-42d2-bf47-ec3ab9d87f1b";
    let (paths, local_json) = setup_session(dir.path(), cli_id);
    let platform = FakePlatform {
        running: true,
        idle: Some(0.3),
        front: Some("com.microsoft.VSCode".into()),
        write_record_on_open: Some(local_json),
        opened: Mutex::new(Vec::new()),
        restored: Mutex::new(Vec::new()),
    };

    let out = sync_once(
        &paths,
        &Turns::default(),
        &platform,
        Duration::from_millis(100),
        Duration::from_millis(10),
    );
    assert!(out.pending_remaining);
    assert_eq!(out.wait_hint, Duration::from_millis(1500));
    assert!(platform.opened.lock().unwrap().is_empty());
    assert_eq!(store::pending_desktop_sync(&paths).len(), 1);
}

#[test]
fn defers_when_claude_desktop_is_not_running() {
    let dir = tempfile::tempdir().unwrap();
    let cli_id = "c1234567-3a50-42d2-bf47-ec3ab9d87f1b";
    let (paths, local_json) = setup_session(dir.path(), cli_id);
    let platform = FakePlatform {
        running: false,
        idle: Some(10.0),
        front: None,
        write_record_on_open: Some(local_json),
        opened: Mutex::new(Vec::new()),
        restored: Mutex::new(Vec::new()),
    };

    let out = sync_once(
        &paths,
        &Turns::default(),
        &platform,
        Duration::from_millis(100),
        Duration::from_millis(10),
    );
    assert!(out.pending_remaining);
    assert!(platform.opened.lock().unwrap().is_empty());
    assert_eq!(store::pending_desktop_sync(&paths).len(), 1);
}

#[test]
fn live_processes_ignores_parked_spare_cli_processes() {
    let dir = tempfile::tempdir().unwrap();
    let sessions_dir = dir.path().join("claude-home/sessions");
    fs::create_dir_all(&sessions_dir).unwrap();
    let pid = std::process::id() as i64;
    let spare_id = "ea4c0304-e98b-4f94-a164-fb4a50990f7b";
    let active_id = "9a4df8d0-6281-450f-8a0b-1e7bf42f7311";
    fs::write(
        sessions_dir.join("1.json"),
        json!({
            "pid": pid,
            "sessionId": spare_id,
            "status": "idle",
            "spare": true,
            "messagingSocketPath": "/tmp/cc-socks/spare.sock"
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        sessions_dir.join("2.json"),
        json!({
            "pid": pid,
            "sessionId": active_id,
            "status": "idle",
            "messagingSocketPath": "/tmp/cc-socks/active.sock"
        })
        .to_string(),
    )
    .unwrap();
    let paths = Paths {
        claude_home: dir.path().join("claude-home"),
        app_data: None,
        registry: dir.path().join("r.json"),
        cli_override: None,
    };
    let live = index::live_processes(&paths);
    assert!(!live.contains_key(spare_id));
    assert!(live.contains_key(active_id));
}
