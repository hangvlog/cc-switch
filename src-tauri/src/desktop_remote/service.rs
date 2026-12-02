//! Same-user launchd service. No window, Codex restart, token copy or second engine.
use super::{codex_home, preference, storage, ClawkitAccountClient, DesktopRemoteState};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::Write,
    os::unix::{
        fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
        io::AsRawFd,
    },
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

static STORAGE: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
const VERSION: &str = env!("CARGO_PKG_VERSION");
pub(super) fn storage_override() -> Option<PathBuf> {
    STORAGE.get().cloned()
}
fn enabled() -> bool {
    fs::read_to_string(preference()).ok().as_deref() == Some("true")
}
fn label() -> String {
    format!(
        "chat.clawkit.remote.{:x}",
        Sha256::digest(storage().as_os_str().as_encoded_bytes())
    )
}
fn domain() -> String {
    format!("gui/{}", unsafe { libc::geteuid() })
}
fn target() -> String {
    format!("{}/{}", domain(), label())
}
fn plist_path() -> PathBuf {
    crate::config::get_home_dir()
        .join("Library/LaunchAgents")
        .join(format!("{}.plist", label()))
}
fn private_dir(path: &Path) -> Result<(), String> {
    fs::create_dir_all(path).map_err(|_| "无法创建后台服务目录")?;
    let m = fs::symlink_metadata(path).map_err(|_| "后台目录不可用")?;
    if !m.is_dir() || m.file_type().is_symlink() || m.uid() != unsafe { libc::geteuid() } {
        return Err("后台目录不属于当前用户".into());
    }
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
        .map_err(|_| "无法保护后台目录".into())
}
fn write_private(path: &Path, bytes: &[u8]) -> Result<(), String> {
    write_atomic(path, bytes, true)
}
fn write_status(path: &Path, bytes: &[u8]) -> Result<(), String> {
    // Status is recreated on every daemon boot; atomic rename avoids fsync barriers while idle.
    write_atomic(path, bytes, false)
}
fn write_atomic(path: &Path, bytes: &[u8], sync: bool) -> Result<(), String> {
    let tmp = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
    let mut f = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&tmp)
        .map_err(|_| "无法写入后台配置")?;
    let result = f
        .write_all(bytes)
        .and_then(|_| if sync { f.sync_all() } else { Ok(()) })
        .and_then(|_| fs::rename(&tmp, path));
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result.map_err(|_| "无法保存后台配置".into())
}
fn xml(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}
fn plist(exe: &Path) -> String {
    let mut env = vec![
        ("CODEX_HOME".to_owned(), codex_home().to_string_lossy().into_owned()),
        ("MallocNanoZone".to_owned(), "0".to_owned()),
        ("MallocMaxMagazines".to_owned(), "1".to_owned()),
    ];
    // Explicit non-secret endpoint/profile configuration only. Credentials stay in the SSO file.
    for name in [
        "CC_SWITCH_TEST_HOME",
        "CLAWKIT_ACCOUNT_API_BASE_URL",
        "CLAWKIT_RELAY_API_BASE_URL",
        "CLAWKIT_API_BASE_URL",
        "CLAWKIT_LOG_ENDPOINT",
    ] {
        if let Ok(value) = std::env::var(name) {
            env.push((name.into(), value));
        }
    }
    let environment = env
        .into_iter()
        .map(|(k, v)| format!("<key>{}</key><string>{}</string>", xml(&k), xml(&v)))
        .collect::<String>();
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?><!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd"><plist version="1.0"><dict>
<key>Label</key><string>{}</string><key>ProgramArguments</key><array><string>{}</string><string>--clawkit-remote-service</string><string>{}</string></array>
<key>RunAtLoad</key><true/><key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict><key>ThrottleInterval</key><integer>10</integer><key>ProcessType</key><string>Background</string><key>AbandonProcessGroup</key><true/><key>EnvironmentVariables</key><dict>{}</dict></dict></plist>"#,
        xml(&label()),
        xml(&exe.to_string_lossy()),
        xml(&storage().to_string_lossy()),
        environment
    )
}
fn ctl(args: &[&str]) -> bool {
    Command::new("/bin/launchctl")
        .args(args)
        .output()
        .is_ok_and(|o| o.status.success())
}
fn daemon_lock_held_at(dir: &Path) -> bool {
    let Ok(file) = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(dir.join("service.lock"))
    else {
        return false;
    };
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc == 0 {
        let _ = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
        false
    } else {
        matches!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::EWOULDBLOCK)
        )
    }
}
fn heartbeat_at(dir: &Path) -> Option<Value> {
    let path = dir.join("service-status.json");
    let m = fs::symlink_metadata(&path).ok()?;
    if !m.is_file()
        || m.file_type().is_symlink()
        || m.uid() != unsafe { libc::geteuid() }
        || m.len() > 8192
    {
        return None;
    }
    let mut v: Value = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
    let updated_at = v["updatedAt"].as_u64()?;
    let pid = v["pid"].as_i64()?;
    if pid <= 1 || pid > i32::MAX as i64 || unsafe { libc::kill(pid as i32, 0) } != 0 {
        return None;
    }
    let now = clawkit_desktop_bridge::now_ms();
    if v["serviceRunning"] == true && daemon_lock_held_at(dir) {
        v["updatedAt"] = json!(now);
        return Some(v);
    }
    let age = now.checked_sub(updated_at)?;
    if age > 5000 {
        return None;
    }
    Some(v)
}
fn heartbeat() -> Option<Value> {
    heartbeat_at(&storage())
}
pub(super) fn status() -> Result<Value, String> {
    let wanted = enabled();
    let mut v = heartbeat().unwrap_or_else(
        || json!({"phase":if wanted{"reconnecting"}else{"disabled"},"serviceRunning":false}),
    );
    v["enabled"] = json!(wanted);
    v["mode"] = json!("desktop-owner");
    v["backgroundService"] = json!(true);
    if !wanted {
        v["phase"] = json!("disabled");
    }
    Ok(v)
}
fn start() -> Result<(), String> {
    private_dir(&storage())?;
    let exe = std::env::current_exe()
        .map_err(|_| "无法定位后台程序")?
        .canonicalize()
        .map_err(|_| "后台程序不存在")?;
    if exe.to_string_lossy().starts_with("/Volumes/") {
        return Err("请先将 ClawKit Desktop 放入应用程序目录，再启用手机远程".into());
    }
    let path = plist_path();
    fs::create_dir_all(path.parent().unwrap()).map_err(|_| "无法保存登录启动配置")?;
    let text = plist(&exe);
    let unchanged = fs::read_to_string(&path).ok().as_deref() == Some(text.as_str());
    let loaded = ctl(&["print", &target()]);
    let current = heartbeat();
    if loaded && unchanged && current.as_ref().is_some_and(|v| v["version"] == VERSION) {
        return Ok(());
    }
    if loaded {
        let _ = ctl(&["bootout", &target()]);
        // launchctl bootout tears down asynchronously; wait until both the
        // launchd job slot and service.lock are released before bootstrapping.
        for _ in 0..50 {
            if !ctl(&["print", &target()]) && !daemon_lock_held_at(&storage()) {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        if ctl(&["print", &target()]) {
            return Err("旧后台服务尚未退出，请稍后重试".into());
        }
    }
    write_private(&path, text.as_bytes())?;
    let plist_str = path.to_string_lossy();
    let mut bootstrapped = false;
    for attempt in 0..10 {
        if ctl(&["bootstrap", &domain(), &plist_str]) || ctl(&["print", &target()]) {
            bootstrapped = true;
            break;
        }
        if attempt < 9 {
            std::thread::sleep(Duration::from_millis(200));
        }
    }
    if !bootstrapped {
        return Err("系统未能启动远程后台服务".into());
    }
    for _ in 0..50 {
        if heartbeat().is_some_and(|v| v["version"] == VERSION && v["serviceRunning"] == true) {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Err("后台服务启动未确认，可稍后在设置中重试".into())
}
pub(super) fn set_enabled(value: bool) -> Result<Value, String> {
    private_dir(&storage())?;
    if value {
        let account = ClawkitAccountClient::default();
        tauri::async_runtime::block_on(account.ensure_session()).or_else(|error| {
            account.active_credentials().map(|_| false).map_err(|_| error)
        })?;
    }
    let was_enabled = enabled();
    write_private(&preference(), if value { b"true" } else { b"false" })?;
    if value {
        if let Err(e) = start() {
            if !was_enabled {
                let _ = write_private(&preference(), b"false");
                let _ = ctl(&["bootout", &target()]);
            }
            return Err(e);
        }
    } else {
        let exe = std::env::current_exe().map_err(|_| "无法定位普通启动程序")?;
        clawkit_desktop_bridge::native::ordinary_launch::configure(&exe, false)?;
        // Preference is checked in the daemon; invalidate dispatch before unloading it.
        for _ in 0..30 {
            if heartbeat().is_none_or(|v| v["serviceRunning"] != true) {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        if ctl(&["print", &target()]) && !ctl(&["bootout", &target()]) {
            return Err("停止请求已保存，后台卸载尚未确认".into());
        }
        let path = plist_path();
        if path.exists() {
            fs::remove_file(path).map_err(|_| "远程已停用，但登录启动配置移除失败")?;
        }
    }
    status()
}
pub(super) fn can_fallback() -> bool {
    !ctl(&["print", &target()]) && heartbeat().is_none_or(|v| v["serviceRunning"] != true)
}
pub(super) fn restore() -> Result<(), String> {
    if enabled() {
        start()
    } else {
        Ok(())
    }
}
fn daemon() -> Result<(), String> {
    private_dir(&storage())?;
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(storage().join("service.lock"))
        .map_err(|_| "后台服务锁不可用")?;
    let mut locked = false;
    for attempt in 0..10 {
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            locked = true;
            break;
        }
        if attempt < 9 {
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    if !locked {
        return Ok(());
    }
    let router_exe = std::env::current_exe().map_err(|_| "无法定位后台程序")?;
    // Restore the opt-in at login as launchd's environment is scoped to this login session.
    // Failure must not disable continuation of an already running ordinary Codex.
    let ordinary_launch = clawkit_desktop_bridge::native::ordinary_launch::configure(&router_exe, true);
    let state = DesktopRemoteState::default();
    let mut last_snapshot: Option<Value> = None;
    let mut persist = |running: bool| -> Result<(), String> {
        let mut v = state
            .status()
            .unwrap_or_else(|_| json!({"phase":"reconnecting"}));
        v["pid"] = json!(std::process::id());
        v["version"] = json!(VERSION);
        v["serviceRunning"] = json!(running);
        v["ordinaryLaunchConfigured"] = json!(ordinary_launch.is_ok());
        v["ordinaryLaunchReason"] = json!(ordinary_launch.as_ref().err());
        if running && last_snapshot.as_ref() == Some(&v) {
            return Ok(());
        }
        last_snapshot = Some(v.clone());
        v["updatedAt"] = json!(clawkit_desktop_bridge::now_ms());
        write_status(
            &storage().join("service-status.json"),
            v.to_string().as_bytes(),
        )
    };
    // The headless process multiplexes sockets and timers. Database, router and
    // dispatch work already uses spawn_blocking; do not start one worker per CPU.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|e| format!("创建远控运行时失败: {e}"))?;
    tauri::async_runtime::set(runtime.handle().clone());
    runtime.block_on(async {
        let account = ClawkitAccountClient::default();
        let state_changed = state.changed();
        let watcher = super::watch::DirWatcher::new(&storage()).ok();
        let mut maintain_tick = tokio::time::interval(Duration::from_secs(30));
        maintain_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut first_pass = true;
        while enabled() {
            if first_pass {
                first_pass = false;
                persist(true)?;
                let home = codex_home();
                let exe = router_exe.clone();
                let status_path = storage().join("service-status.json");
                let _ = tokio::task::spawn_blocking(move || {
                    clawkit_desktop_bridge::maintain_background_router_with_status(
                        &home,
                        &exe,
                        &status_path,
                    )
                })
                .await;
                let _ = account.ensure_session().await;
                if state.start_with_account(None, &account).is_err() {
                    super::phase(None, &state, "login-required");
                }
                persist(true)?;
                maintain_tick.tick().await;
            }
            tokio::select! {
                _ = state_changed.notified() => {}
                _ = super::watch::wait_or_sleep(watcher.as_ref(), Duration::from_secs(2)) => {}
                _ = maintain_tick.tick() => {
                    let home = codex_home();
                    let exe = router_exe.clone();
                    let status_path = storage().join("service-status.json");
                    let _ = tokio::task::spawn_blocking(move || {
                        clawkit_desktop_bridge::maintain_background_router_with_status(
                            &home,
                            &exe,
                            &status_path,
                        )
                    })
                    .await;
                    if !state.is_running() {
                        let _ = account.ensure_session().await;
                        if state.start_with_account(None, &account).is_err() {
                            super::phase(None, &state, "login-required");
                        }
                    }
                }
            }
            if !enabled() {
                break;
            }
            persist(true)?;
        }
        state.stop()?;
        persist(false)?;
        Ok(())
    })
}
pub(super) fn maybe_run() {
    // The GUI normally installs this in setup; the headless entry skips setup.
    let _ = rustls::crypto::ring::default_provider().install_default();
    let args: Vec<_> = std::env::args_os().collect();
    let Some(flag) = args.get(1).and_then(|v| v.to_str()) else {
        return;
    };
    let result = match flag {
        "--clawkit-remote-service" => {
            let Some(path) = args.get(2).map(PathBuf::from).filter(|p| p.is_absolute()) else {
                std::process::exit(2)
            };
            let _ = STORAGE.set(path);
            daemon().map(|_| json!({"stopped":true}))
        }
        "--clawkit-remote-enable" => set_enabled(true),
        "--clawkit-remote-disable" => set_enabled(false),
        "--clawkit-remote-status" => status(),
        _ => return,
    };
    match result {
        Ok(v) => {
            println!("{v}");
            std::process::exit(0)
        }
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn launchd_arguments_are_escaped_and_do_not_embed_authentication() {
        let text = plist(Path::new(
            "/Applications/A & B.app/Contents/MacOS/cc-switch",
        ));
        assert!(text.contains("A &amp; B.app"));
        assert!(text.contains("--clawkit-remote-service"));
        assert!(!text.contains("Bearer"));
        assert!(!text.contains("clawkit-account.json"));
        assert!(text.contains("<key>SuccessfulExit</key><false/>"));
        assert!(text.contains("<key>AbandonProcessGroup</key><true/>"));
    }

    #[test]
    fn heartbeat_uses_lock_liveness_without_rewriting_status() {
        let dir = tempfile::tempdir().unwrap();
        let lock = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .mode(0o600)
            .open(dir.path().join("service.lock"))
            .unwrap();
        assert_eq!(
            unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            0
        );
        let stale_ts = clawkit_desktop_bridge::now_ms().saturating_sub(60_000);
        write_status(
            &dir.path().join("service-status.json"),
            json!({
                "pid": std::process::id(),
                "version": VERSION,
                "serviceRunning": true,
                "phase": "waiting",
                "updatedAt": stale_ts,
            })
            .to_string()
            .as_bytes(),
        )
        .unwrap();
        let live = heartbeat_at(dir.path()).expect("held lock should report live status");
        assert_eq!(live["phase"], "waiting");
        assert!(live["updatedAt"].as_u64().unwrap() > stale_ts);
        drop(lock);
        assert!(heartbeat_at(dir.path()).is_none());
    }
}
