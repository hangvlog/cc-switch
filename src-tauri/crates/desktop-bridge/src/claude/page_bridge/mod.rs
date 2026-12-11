//! Optional Unix/macOS in-page resident bridge for Claude Desktop.
//!
//! Claude Desktop's `inpage_runtime.js` opens a native Electron `MessagePort`
//! via `claudeAppBindings.connectToMcpServer("clawkit-bridge")` to our 0-tool
//! stdio MCP shim (`--clawkit-claude-page-bridge`), bypassing `app://localhost`
//! CSP without touching `app.asar`. The shim forwards JSON-RPC 2.0 frames over
//! this authenticated local Unix socket to `--clawkit-remote-service`.
//!
//! When disconnected (locked screen, Claude closed, Developer Mode off, or
//! Windows), callers fall back cleanly to the existing disk/UDS/AX paths.

#[cfg(unix)]
pub mod lifecycle;
pub mod live_state;
#[cfg(unix)]
mod mcp_shim;
#[cfg(unix)]
mod server;
#[cfg(unix)]
pub mod setup;
#[cfg(all(test, unix))]
mod stage2_tests;
#[cfg(all(test, unix))]
mod tests;

pub use live_state::LiveSessionState;
#[cfg(unix)]
pub use mcp_shim::maybe_run_page_bridge;

use serde_json::{json, Value};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

#[cfg(unix)]
use {
    server::{
        accept_loop, fail_all_pending, generate_token, persist_status, remove_pending,
        write_secret_file, Inner, Waiter,
    },
    std::{
        fs,
        io::Write,
        os::unix::fs::PermissionsExt,
        os::unix::net::{UnixListener, UnixStream},
        sync::atomic::Ordering,
    },
};

pub const BRIDGE_SERVER_NAME: &str = "clawkit-bridge";

#[cfg(not(unix))]
struct Inner;

#[derive(Clone)]
pub struct PageBridge {
    inner: Arc<Inner>,
}

impl PageBridge {
    pub fn disabled() -> Self {
        #[cfg(unix)]
        {
            Self { inner: Arc::new(Inner::new(None, None, None, String::new(), false, true, None)) }
        }
        #[cfg(not(unix))]
        {
            Self { inner: Arc::new(Inner) }
        }
    }

    #[cfg(all(test, unix))]
    pub fn for_test<F>(handler: F) -> Self
    where
        F: Fn(&str, &Value) -> Result<Value, String> + Send + Sync + 'static,
    {
        Self { inner: Arc::new(Inner::new(None, None, None, String::new(), true, false, Some(Arc::new(handler)))) }
    }

    #[cfg(unix)]
    pub fn start(storage: &Path) -> Self {
        let socket_path = storage.join("claude-page-bridge.sock");
        let token_path = storage.join("claude-page-bridge.token");
        let status_path = storage.join("claude-page-bridge-status.json");
        let token = generate_token();
        if let Err(err) = write_secret_file(&token_path, &token) {
            eprintln!("[clawkit-page-bridge] token write failed: {err}");
            return Self::disabled();
        }
        let _ = fs::remove_file(&socket_path);
        let listener = match UnixListener::bind(&socket_path) {
            Ok(l) => l,
            Err(err) => {
                eprintln!("[clawkit-page-bridge] bind failed: {err}");
                return Self::disabled();
            }
        };
        let _ = fs::set_permissions(&socket_path, fs::Permissions::from_mode(0o600));

        let inner = Arc::new(Inner::new(
            Some(socket_path),
            Some(token_path),
            Some(status_path),
            token,
            false,
            false,
            None,
        ));
        persist_status(&inner);
        let accept_inner = Arc::clone(&inner);
        let _ = std::thread::Builder::new()
            .name("clawkit-claude-page-bridge".into())
            .spawn(move || accept_loop(listener, accept_inner));

        Self { inner }
    }

    #[cfg(not(unix))]
    pub fn start(_storage: &Path) -> Self {
        Self::disabled()
    }

    #[cfg(unix)]
    pub fn socket_path(&self) -> Option<&Path> {
        self.inner.socket_path.as_deref()
    }

    #[cfg(unix)]
    pub fn token_path(&self) -> Option<&Path> {
        self.inner.token_path.as_deref()
    }

    #[cfg(unix)]
    pub fn register_if_enabled(&self, app_data: &Path) {
        if !setup::is_dev_tools_enabled(app_data) {
            return;
        }
        let (Some(sock), Some(tok)) = (self.socket_path(), self.token_path()) else { return };
        if let Ok(exe) = std::env::current_exe() {
            let _ = setup::ensure_mcp_server_registered(app_data, &exe, sock, tok);
        }
    }

    pub fn is_connected(&self) -> bool {
        #[cfg(unix)]
        {
            self.inner.connected.load(Ordering::Acquire) && !self.inner.stopped.load(Ordering::Acquire)
        }
        #[cfg(not(unix))]
        {
            false
        }
    }

    pub fn stop(&self) {
        #[cfg(unix)]
        {
            self.inner.lifecycle_stop.store(true, Ordering::Release);
            self.inner.stopped.store(true, Ordering::Release);
            self.inner.connected.store(false, Ordering::Release);
            if let Ok(mut w) = self.inner.writer.lock() {
                *w = None;
            }
            if let Ok(mut cache) = self.inner.live_cache.lock() {
                cache.clear();
            }
            fail_all_pending(&self.inner, "页内桥接已停止");
            if let Some(path) = self.inner.socket_path.as_deref() {
                let _ = UnixStream::connect(path);
                let _ = fs::remove_file(path);
            }
            if let Some(path) = self.inner.token_path.as_deref() {
                let _ = fs::remove_file(path);
            }
            persist_status(&self.inner);
        }
    }

    pub fn call(&self, op: &str, params: Value, timeout: Duration) -> Result<Value, String> {
        #[cfg(not(unix))]
        {
            let _ = (op, params, timeout);
            Err("当前平台不支持页内桥接".into())
        }
        #[cfg(unix)]
        {
            if let Some(mock) = &self.inner.mock {
                return if self.is_connected() { mock(op, &params) } else { Err("页内桥接未连接".into()) };
            }
            if !self.is_connected() {
                return Err("页内桥接未连接".into());
            }
            let seq = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
            let id = format!("ck-{seq}");
            let waiter = Arc::new(Waiter::new());
            if let Ok(mut map) = self.inner.pending.lock() {
                map.insert(id.clone(), Arc::clone(&waiter));
            } else {
                return Err("页内桥接请求表异常".into());
            }
            let req = json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "clawkit/rpc",
                "params": { "op": op, "params": params }
            });
            let write_res = match self.inner.writer.lock() {
                Ok(mut guard) => match guard.as_mut() {
                    Some(active) => {
                        let line = format!("{req}\n");
                        active
                            .stream
                            .write_all(line.as_bytes())
                            .and_then(|_| active.stream.flush())
                            .map_err(|e| format!("页内桥接发送失败: {e}"))
                    }
                    None => Err("页内桥接连接已断开".into()),
                },
                Err(_) => Err("页内桥接写锁异常".into()),
            };
            if let Err(err) = write_res {
                remove_pending(&self.inner, &id);
                self.inner.connected.store(false, Ordering::Release);
                return Err(err);
            }
            let res = waiter.wait(timeout);
            remove_pending(&self.inner, &id);
            res
        }
    }

    pub fn ping(&self) -> Result<Value, String> {
        self.call("ping", json!({}), Duration::from_secs(3))
    }

    pub fn get_session_list(&self) -> Result<Value, String> {
        self.call("getSessionList", json!({}), Duration::from_secs(6))
    }

    pub fn resume_cli_session(&self, cli_session_id: &str) -> Result<Value, String> {
        self.call("resumeCliSession", json!({ "cliSessionId": cli_session_id }), Duration::from_secs(10))
    }

    pub fn set_permission_mode(&self, session_id: &str, mode: &str) -> Result<Value, String> {
        self.call("setPermissionMode", json!({ "sessionId": session_id, "mode": mode }), Duration::from_secs(6))
    }

    pub fn assign_group(&self, session_id: &str, group_id: &str) -> Result<Value, String> {
        self.call("assignGroup", json!({ "sessionId": session_id, "groupId": group_id }), Duration::from_secs(6))
    }

    pub fn interrupt_session(&self, session_id: &str) -> Result<Value, String> {
        self.call("interruptSession", json!({ "sessionId": session_id }), Duration::from_secs(6))
    }

    pub fn stop_session(&self, session_id: &str) -> Result<Value, String> {
        self.call("stopSession", json!({ "sessionId": session_id }), Duration::from_secs(6))
    }

    #[cfg(unix)]
    pub fn set_on_connect(&self, hook: Arc<dyn Fn() + Send + Sync>) {
        if let Ok(mut slot) = self.inner.on_connect.lock() {
            *slot = Some(hook);
        }
    }

    pub fn live_session(&self, session_id: &str) -> Option<LiveSessionState> {
        #[cfg(unix)]
        {
            if !self.is_connected() {
                return None;
            }
            self.inner
                .live_cache
                .lock()
                .ok()
                .and_then(|c| c.get(session_id, crate::now_ms()))
        }
        #[cfg(not(unix))]
        {
            let _ = session_id;
            None
        }
    }

    #[cfg(all(test, unix))]
    pub fn apply_test_snapshot(&self, sessions: Value) {
        if let Ok(mut c) = self.inner.live_cache.lock() {
            c.apply_snapshot(&json!({ "sessions": sessions }), crate::now_ms());
        }
    }

    #[cfg(unix)]
    pub fn start_lifecycle_watcher(&self, app_data: std::path::PathBuf) {
        lifecycle::spawn_watcher(
            self.clone(),
            app_data,
            Arc::clone(&self.inner.telemetry),
            Arc::clone(&self.inner.lifecycle_stop),
        );
    }

    pub fn connect_now(&self, app_data: Option<&Path>) -> Result<Value, String> {
        #[cfg(unix)]
        {
            let dir = app_data.ok_or("未找到 Claude 桌面端数据目录")?;
            lifecycle::connect_now(self, dir, &self.inner.telemetry)
        }
        #[cfg(not(unix))]
        {
            let _ = app_data;
            Err("当前平台不支持页内桥接".into())
        }
    }

    pub fn status_json(&self, app_data: Option<&Path>) -> Value {
        #[cfg(unix)]
        {
            let connected = self.is_connected();
            let dev_tools = app_data.is_some_and(setup::is_dev_tools_enabled);
            let mcp_registered = app_data.is_some_and(setup::is_mcp_server_registered);
            let auto_inject_opted = app_data.is_some_and(lifecycle::auto_inject_opted_in);
            let metrics = self
                .inner
                .live_cache
                .lock()
                .map(|c| c.metrics(crate::now_ms()))
                .unwrap_or_else(|_| json!({}));
            let tel = self
                .inner
                .telemetry
                .lock()
                .map(|t| t.to_json())
                .unwrap_or_else(|_| json!({}));
            json!({
                "connected": connected,
                "devToolsEnabled": dev_tools,
                "mcpRegistered": mcp_registered,
                "autoInjectEnabled": auto_inject_opted,
                "snapshotFresh": metrics["snapshotFresh"] == true,
                "liveSessionCount": metrics["liveSessionCount"].as_u64().unwrap_or(0),
                "liveRunningCount": metrics["liveRunningCount"].as_u64().unwrap_or(0),
                "liveBackgroundCount": metrics["liveBackgroundCount"].as_u64().unwrap_or(0),
                "lastHeartbeatMs": metrics["lastHeartbeatMs"],
                "snapshotCount": metrics["snapshotCount"].as_u64().unwrap_or(0),
                "reloadCount": tel["reloadCount"].as_u64().unwrap_or(0),
                "lastInjectAttemptMs": tel["lastInjectAttemptMs"],
                "lastInjectCode": tel["lastInjectCode"],
                "lastInjectError": tel["lastInjectError"],
            })
        }
        #[cfg(not(unix))]
        {
            let _ = app_data;
            json!({ "connected": false, "supported": false })
        }
    }
}
