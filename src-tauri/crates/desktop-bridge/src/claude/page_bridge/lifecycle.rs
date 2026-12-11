//! Controlled lifecycle management for the optional macOS in-page bridge:
//! - Watches Claude Desktop's `main.log` for page load / reload events
//!   (`Loaded app://localhost` or `Loaded https://claude.ai`) without polling AX.
//! - Enforces opt-in gating (`CLAWKIT_CLAUDE_PAGE_BRIDGE_AUTOINJECT=1` or
//!   `<app_data>/clawkit-page-bridge.json` `{"autoInject": true}`) and retry cooldowns.
//! - Provides an explicit on-demand `connect_now` path for CLI / RPC invocation.

use super::{setup, PageBridge};
use serde_json::{json, Value};
use std::{
    fs::{self, File},
    io::{Read, Seek, SeekFrom},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

#[cfg(all(target_os = "macos", not(test)))]
extern "C" {
    fn clawkit_claude_inject_devtools(script_utf8: *const std::ffi::c_char) -> i32;
}

pub const RETRY_COOLDOWN_MS: u64 = 60_000;
const PAGE_LOAD_MARKERS: [&str; 2] = ["Loaded app://localhost", "Loaded https://claude.ai"];

#[derive(Clone, Debug, Default)]
pub struct LifecycleTelemetry {
    pub auto_inject_enabled: bool,
    pub reload_count: u64,
    pub last_inject_attempt_ms: u64,
    pub last_inject_code: Option<i32>,
    pub last_inject_error: Option<String>,
}

impl LifecycleTelemetry {
    pub fn to_json(&self) -> Value {
        json!({
            "autoInjectEnabled": self.auto_inject_enabled,
            "reloadCount": self.reload_count,
            "lastInjectAttemptMs": (self.last_inject_attempt_ms > 0).then_some(self.last_inject_attempt_ms),
            "lastInjectCode": self.last_inject_code,
            "lastInjectError": self.last_inject_error,
        })
    }
}

/// Resolve the matching `~/Library/Logs/<Claude|Claude-3p>/main.log` path from `app_data`.
pub fn claude_log_path(app_data: &Path) -> Option<PathBuf> {
    let dir_name = app_data.file_name()?;
    let home = std::env::var_os("HOME").map(PathBuf::from)?;
    Some(home.join("Library/Logs").join(dir_name).join("main.log"))
}

/// Opt-in gate for background DevTools auto-injection. Defaults to `false` so
/// untouched machines never open DevTools unexpectedly.
pub fn auto_inject_opted_in(app_data: &Path) -> bool {
    if let Some(val) = std::env::var_os("CLAWKIT_CLAUDE_PAGE_BRIDGE_AUTOINJECT") {
        let s = val.to_string_lossy();
        return matches!(s.as_ref(), "1" | "true" | "TRUE" | "yes");
    }
    fs::read(app_data.join("clawkit-page-bridge.json"))
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .is_some_and(|v| v["autoInject"] == true)
}

/// Incremental log tailer that detects Claude Desktop page load/reload markers
/// while surviving log rotation (`main.log` → `main1.log`).
pub struct LogReloadDetector {
    path: PathBuf,
    inode: Option<u64>,
    offset: u64,
}

impl LogReloadDetector {
    pub fn open_at_eof(path: PathBuf) -> Self {
        let (inode, offset) = fs::metadata(&path)
            .map(|m| (Some(m.ino()), m.len()))
            .unwrap_or((None, 0));
        Self { path, inode, offset }
    }

    /// Scan newly appended bytes and return how many page-load markers were observed.
    pub fn poll_reloads(&mut self) -> usize {
        let Ok(meta) = fs::metadata(&self.path) else {
            self.inode = None;
            self.offset = 0;
            return 0;
        };
        let ino = meta.ino();
        let len = meta.len();
        if self.inode != Some(ino) || len < self.offset {
            self.inode = Some(ino);
            self.offset = 0;
        }
        if len == self.offset {
            return 0;
        }
        let Ok(mut file) = File::open(&self.path) else { return 0 };
        if file.seek(SeekFrom::Start(self.offset)).is_err() {
            return 0;
        }
        let to_read = (len - self.offset).min(256 * 1024) as usize;
        let mut buf = vec![0u8; to_read];
        let Ok(n) = file.read(&mut buf) else { return 0 };
        self.offset += n as u64;
        let chunk = String::from_utf8_lossy(&buf[..n]);
        chunk
            .lines()
            .filter(|line| PAGE_LOAD_MARKERS.iter().any(|m| line.contains(m)))
            .count()
    }
}

pub fn should_attempt_inject(
    opted_in: bool,
    dev_tools_enabled: bool,
    connected: bool,
    saw_reload: bool,
    last_attempt_ms: u64,
    now_ms: u64,
) -> bool {
    if !opted_in || !dev_tools_enabled || connected {
        return false;
    }
    if saw_reload {
        return true;
    }
    last_attempt_ms == 0 || now_ms.saturating_sub(last_attempt_ms) >= RETRY_COOLDOWN_MS
}

pub fn inject_error_message(code: i32) -> &'static str {
    match code {
        0 => "",
        1 => "缺少 macOS 辅助功能权限，无法自动注入页内桥接",
        2 => "Mac 已锁屏或 Claude 桌面端没有可操作窗口",
        3 => "未能打开 Claude DevTools 窗口，请确认已开启 allowDevTools 并重启过 Claude",
        4 => "未能安全聚焦 DevTools 控制台输入框，已取消粘贴",
        _ => "页内桥接脚本无效或当前平台不支持自动注入",
    }
}

pub(super) fn run_platform_inject() -> i32 {
    #[cfg(all(target_os = "macos", not(test)))]
    {
        if let Ok(c_script) = std::ffi::CString::new(setup::RUNTIME_JS) {
            return unsafe { clawkit_claude_inject_devtools(c_script.as_ptr()) };
        }
        5
    }
    #[cfg(any(not(target_os = "macos"), test))]
    {
        5
    }
}

fn pid_alive(pid: u32) -> bool {
    pid > 0
        && (unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
            || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM))
}

/// Read the background remote service's persisted page-bridge status file and
/// combine it with live Claude Desktop profile configuration flags.
pub fn read_daemon_status(bridge_dir: &Path, app_data: Option<&Path>) -> Value {
    let dev_tools = app_data.is_some_and(setup::is_dev_tools_enabled);
    let mcp_registered = app_data.is_some_and(setup::is_mcp_server_registered);
    let auto_inject = app_data.is_some_and(auto_inject_opted_in);
    let status_file = bridge_dir.join("claude-page-bridge-status.json");
    let raw = fs::read(&status_file)
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok());
    let alive = raw
        .as_ref()
        .and_then(|v| v["pid"].as_u64())
        .is_some_and(|p| pid_alive(p as u32));
    let connected = alive && raw.as_ref().is_some_and(|v| v["connected"] == true);
    let fresh = connected
        && raw.as_ref().is_some_and(|v| {
            v["snapshotFresh"] == true
                && v["lastHeartbeatMs"]
                    .as_u64()
                    .is_some_and(|ts| crate::now_ms().saturating_sub(ts) <= super::live_state::LIVE_TTL_MS)
        });
    json!({
        "supported": cfg!(target_os = "macos"),
        "serviceAlive": alive,
        "connected": connected,
        "devToolsEnabled": dev_tools,
        "mcpRegistered": mcp_registered,
        "autoInjectEnabled": auto_inject,
        "snapshotFresh": fresh,
        "liveSessionCount": if fresh { raw.as_ref().and_then(|v| v["liveSessionCount"].as_u64()).unwrap_or(0) } else { 0 },
        "liveRunningCount": if fresh { raw.as_ref().and_then(|v| v["liveRunningCount"].as_u64()).unwrap_or(0) } else { 0 },
        "liveBackgroundCount": if fresh { raw.as_ref().and_then(|v| v["liveBackgroundCount"].as_u64()).unwrap_or(0) } else { 0 },
        "lastHeartbeatMs": raw.as_ref().and_then(|v| v["lastHeartbeatMs"].as_u64()),
        "lastInjectCode": raw.as_ref().and_then(|v| v["lastInjectCode"].as_i64()),
        "lastInjectError": raw.as_ref().and_then(|v| v["lastInjectError"].as_str()),
        "appDataDetected": app_data.is_some(),
    })
}

/// Trigger a one-shot guarded DevTools injection from the desktop settings UI
/// so Claude Desktop connects into the already-running background remote daemon.
pub fn trigger_connect_for_daemon(
    bridge_dir: &Path,
    app_data: Option<&Path>,
    binary_path: &Path,
) -> Result<Value, String> {
    let dir = app_data.ok_or("未检测到 Claude Desktop 数据目录")?;
    if !setup::is_dev_tools_enabled(dir) {
        return Err("请先开启 Claude 开发者模式（allowDevTools），并重启一次 Claude Desktop 后再连接".into());
    }
    let sock = bridge_dir.join("claude-page-bridge.sock");
    let tok = bridge_dir.join("claude-page-bridge.token");
    if !sock.exists() || !tok.is_file() {
        return Err("请先启用「手机远程」服务，再连接页内桥接".into());
    }
    setup::ensure_mcp_server_registered(dir, binary_path, &sock, &tok)?;
    let current = read_daemon_status(bridge_dir, app_data);
    if current["connected"] == true {
        return Ok(current);
    }
    let code = run_platform_inject();
    if code != 0 {
        return Err(inject_error_message(code).into());
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        let st = read_daemon_status(bridge_dir, app_data);
        if st["connected"] == true {
            return Ok(st);
        }
        std::thread::sleep(Duration::from_millis(120));
    }
    Err("页内脚本已注入但 5 秒内未连上后台服务，请确认手机远程已启用并重试".into())
}

/// Explicitly register `clawkit-bridge` MCP entry (when Developer Mode is on) and
/// perform a one-shot guarded DevTools injection, waiting up to 5s for connection.
pub fn connect_now(
    bridge: &PageBridge,
    app_data: &Path,
    telemetry: &Mutex<LifecycleTelemetry>,
) -> Result<Value, String> {
    if bridge.is_connected() {
        return Ok(json!({ "connected": true, "alreadyConnected": true }));
    }
    if !setup::is_dev_tools_enabled(app_data) {
        return Err("Claude 未开启 Developer Mode（developer_settings.json 中 allowDevTools 不为 true）".into());
    }
    bridge.register_if_enabled(app_data);

    let now = crate::now_ms();
    let code = run_platform_inject();
    let err_msg = if code == 0 { None } else { Some(inject_error_message(code).to_string()) };
    if let Ok(mut t) = telemetry.lock() {
        t.last_inject_attempt_ms = now;
        t.last_inject_code = Some(code);
        t.last_inject_error = err_msg.clone();
    }
    if let Some(err) = err_msg {
        return Err(err);
    }

    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        if bridge.is_connected() {
            return Ok(json!({ "connected": true, "alreadyConnected": false }));
        }
        std::thread::sleep(Duration::from_millis(120));
    }
    Err("页内脚本已注入但 5 秒内未建立桥接连接，请检查 Claude MCP 配置或日志".into())
}

/// Spawn a lightweight background watcher that listens for Claude Desktop page reloads
/// and triggers guarded re-injection only when explicitly opted in.
pub fn spawn_watcher(
    bridge: PageBridge,
    app_data: PathBuf,
    telemetry: Arc<Mutex<LifecycleTelemetry>>,
    stop: Arc<AtomicBool>,
) {
    let Some(log_path) = claude_log_path(&app_data) else { return };
    let _ = std::thread::Builder::new()
        .name("clawkit-page-bridge-lifecycle".into())
        .spawn(move || {
            let mut detector = LogReloadDetector::open_at_eof(log_path);
            let mut last_attempt_ms = 0u64;
            while !stop.load(Ordering::Acquire) {
                let opted_in = auto_inject_opted_in(&app_data);
                let reloads = detector.poll_reloads();
                if let Ok(mut t) = telemetry.lock() {
                    t.auto_inject_enabled = opted_in;
                    t.reload_count = t.reload_count.saturating_add(reloads as u64);
                }
                let dev_tools = setup::is_dev_tools_enabled(&app_data);
                let now = crate::now_ms();
                if should_attempt_inject(
                    opted_in,
                    dev_tools,
                    bridge.is_connected(),
                    reloads > 0,
                    last_attempt_ms,
                    now,
                ) {
                    if reloads > 0 {
                        // Allow Electron renderer a short window to mount preload globals after load.
                        std::thread::sleep(Duration::from_millis(1200));
                    }
                    if !stop.load(Ordering::Acquire) && !bridge.is_connected() {
                        last_attempt_ms = crate::now_ms();
                        let _ = connect_now(&bridge, &app_data, &telemetry);
                    }
                }
                for _ in 0..20 {
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        });
}
