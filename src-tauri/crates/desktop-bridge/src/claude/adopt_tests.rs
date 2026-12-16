use super::*;
use serde_json::json;
use std::fs;

struct FakePlatform {
    running: bool,
    idle: Option<f64>,
    front: FrontState,
    write_record_on_open: Option<std::path::PathBuf>,
    write_group_on_move: Option<(std::path::PathBuf, String)>,
    move_status: MoveStatus,
    opened: Mutex<Vec<String>>,
    moved: Mutex<Vec<(String, String, String, bool)>>,
    restored: Mutex<Vec<String>>,
}

impl Platform for FakePlatform {
    fn desktop_running(&self) -> bool {
        self.running
    }
    fn idle_seconds(&self) -> Option<f64> {
        self.idle
    }
    fn front_state(&self) -> FrontState {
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
                    "title": "你好呀"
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
    fn move_to_section(
        &self,
        local_id: &str,
        title: &str,
        section_name: &str,
        allow_any_code_page: bool,
    ) -> MoveStatus {
        self.moved.lock().unwrap().push((
            local_id.to_string(),
            title.to_string(),
            section_name.to_string(),
            allow_any_code_page,
        ));
        if self.move_status == MoveStatus::Moved {
            if let Some((cfg_path, gid)) = &self.write_group_on_move {
                let mut cfg: serde_json::Value =
                    serde_json::from_slice(&fs::read(cfg_path).unwrap()).unwrap();
                cfg["preferences"]["epitaxyPrefs"]["dframe-group-scopes"]["acct/org"]["assignments"]
                    [format!("code:{local_id}")] = json!(gid);
                fs::write(cfg_path, cfg.to_string()).unwrap();
            }
        }
        self.move_status
    }
}

fn setup_session(root: &std::path::Path, cli_id: &str) -> (Paths, std::path::PathBuf, std::path::PathBuf) {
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
    let cfg_path = app.join("claude_desktop_config.json");
    fs::write(
        &cfg_path,
        json!({
            "preferences": {
                "epitaxyPrefs": {
                    "dframe-group-scopes": {
                        "acct/org": {
                            "groups": [{"id": "cg-1", "name": "Chat专项"}],
                            "assignments": {}
                        }
                    },
                    "dframe-code-sections": {
                        "acct/org": {
                            "sections": [{"id": "cg-1", "kind": "manual", "name": "Chat专项", "shown": true}]
                        }
                    }
                }
            }
        })
        .to_string(),
    )
    .unwrap();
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
    (paths, org.join(format!("local_{cli_id}.json")), cfg_path)
}

#[test]
fn parses_macos_idle_and_bundle_id() {
    let sample = "  | |   \"HIDIdleTime\" = 4250000000\n";
    assert!((platform::parse_hid_idle_seconds(sample).unwrap() - 4.25).abs() < 1e-6);
    assert_eq!(
        platform::parse_lsappinfo_bundle_id("\"CFBundleIdentifier\"=\"com.deepseek.dsh\"\n").as_deref(),
        Some("com.deepseek.dsh")
    );
    assert_eq!(
        platform::parse_lsappinfo_bundle_id("\"CFBundleIdentifier\"=[ NULL ]"),
        None
    );
}

#[test]
fn defers_when_claude_is_frontmost_and_user_recently_active() {
    let dir = tempfile::tempdir().unwrap();
    let cli_id = "72dc61f3-74d4-4f19-8d88-a2cb119eb9f2";
    let (paths, local_json, cfg_path) = setup_session(dir.path(), cli_id);
    let platform = FakePlatform {
        running: true,
        idle: Some(10.0),
        front: FrontState::ClaudeFront,
        write_record_on_open: Some(local_json),
        write_group_on_move: Some((cfg_path, "cg-1".into())),
        move_status: MoveStatus::Moved,
        opened: Mutex::new(Vec::new()),
        moved: Mutex::new(Vec::new()),
        restored: Mutex::new(Vec::new()),
    };
    let out = sync_once(
        &paths,
        &Turns::default(),
        &platform,
        Duration::from_millis(100),
        Duration::from_millis(100),
        Duration::from_millis(10),
        Duration::ZERO,
    );
    assert!(out.pending_remaining);
    assert!(platform.opened.lock().unwrap().is_empty());
    assert!(platform.moved.lock().unwrap().is_empty());
}

#[test]
fn adopts_and_moves_to_section_and_restores_frontmost_app_when_idle() {
    let dir = tempfile::tempdir().unwrap();
    let cli_id = "9d583d91-9702-4678-92d8-d2ea84d5afae";
    let (paths, local_json, cfg_path) = setup_session(dir.path(), cli_id);
    let platform = FakePlatform {
        running: true,
        idle: Some(20.0),
        front: FrontState::OtherApp("com.deepseek.dsh".into()),
        write_record_on_open: Some(local_json),
        write_group_on_move: Some((cfg_path, "cg-1".into())),
        move_status: MoveStatus::Moved,
        opened: Mutex::new(Vec::new()),
        moved: Mutex::new(Vec::new()),
        restored: Mutex::new(Vec::new()),
    };
    let out = sync_once(
        &paths,
        &Turns::default(),
        &platform,
        Duration::from_millis(200),
        Duration::from_millis(200),
        Duration::from_millis(10),
        Duration::ZERO,
    );
    assert!(!out.pending_remaining);
    assert_eq!(
        platform.opened.lock().unwrap().as_slice(),
        &[format!("claude://resume?session={cli_id}")]
    );
    assert_eq!(
        platform.moved.lock().unwrap().as_slice(),
        &[(format!("local_{cli_id}"), "你好呀".into(), "Chat专项".into(), false)]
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
}

#[test]
fn screen_locked_adopts_desktop_but_defers_ax_group_move_until_unlocked() {
    let dir = tempfile::tempdir().unwrap();
    let cli_id = "ba23a696-3a50-42d2-bf47-ec3ab9d87f1b";
    let (paths, local_json, cfg_path) = setup_session(dir.path(), cli_id);
    let locked = FakePlatform {
        running: true,
        idle: Some(1.0),
        front: FrontState::ScreenLocked,
        write_record_on_open: Some(local_json),
        write_group_on_move: Some((cfg_path.clone(), "cg-1".into())),
        move_status: MoveStatus::Moved,
        opened: Mutex::new(Vec::new()),
        moved: Mutex::new(Vec::new()),
        restored: Mutex::new(Vec::new()),
    };
    let out1 = sync_once(
        &paths,
        &Turns::default(),
        &locked,
        Duration::from_millis(200),
        Duration::from_millis(200),
        Duration::from_millis(10),
        Duration::ZERO,
    );
    assert!(out1.pending_remaining);
    assert_eq!(locked.opened.lock().unwrap().len(), 1);
    assert!(locked.moved.lock().unwrap().is_empty());
    let pending = store::pending_desktop_sync(&paths);
    assert_eq!(pending.len(), 1);
    assert!(pending[0].desktop_synced);
    assert!(!pending[0].group_synced);

    // Once unlocked and Claude is frontmost & idle >= 45s, only AX move runs (no second resume!).
    let unlocked = FakePlatform {
        running: true,
        idle: Some(50.0),
        front: FrontState::ClaudeFront,
        write_record_on_open: None,
        write_group_on_move: Some((cfg_path, "cg-1".into())),
        move_status: MoveStatus::Moved,
        opened: Mutex::new(Vec::new()),
        moved: Mutex::new(Vec::new()),
        restored: Mutex::new(Vec::new()),
    };
    let out2 = sync_once(
        &paths,
        &Turns::default(),
        &unlocked,
        Duration::from_millis(200),
        Duration::from_millis(200),
        Duration::from_millis(10),
        Duration::ZERO,
    );
    assert!(!out2.pending_remaining);
    assert!(unlocked.opened.lock().unwrap().is_empty());
    assert_eq!(
        unlocked.moved.lock().unwrap().as_slice(),
        &[(format!("local_{cli_id}"), "你好呀".into(), "Chat专项".into(), true)]
    );
    assert!(store::pending_desktop_sync(&paths).is_empty());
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
