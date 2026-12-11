//! Unix domain socket server and per-request waiter table for `PageBridge`.

use super::{lifecycle::LifecycleTelemetry, live_state::LiveStateCache};
use serde_json::Value;
use std::{
    collections::HashMap,
    fs,
    io::{BufRead, BufReader, Read},
    os::unix::fs::PermissionsExt,
    os::unix::net::{UnixListener, UnixStream},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Condvar, Mutex,
    },
    time::Duration,
};

pub(super) type MockHandler = Arc<dyn Fn(&str, &Value) -> Result<Value, String> + Send + Sync>;
pub(super) type ConnectHook = Arc<dyn Fn() + Send + Sync>;

pub(super) struct Waiter {
    result: Mutex<Option<Result<Value, String>>>,
    cv: Condvar,
}

impl Waiter {
    pub(super) fn new() -> Self {
        Self { result: Mutex::new(None), cv: Condvar::new() }
    }

    pub(super) fn complete(&self, res: Result<Value, String>) {
        if let Ok(mut guard) = self.result.lock() {
            *guard = Some(res);
            self.cv.notify_all();
        }
    }

    pub(super) fn wait(&self, timeout: Duration) -> Result<Value, String> {
        let Ok(mut guard) = self.result.lock() else { return Err("页内桥接等待锁异常".into()); };
        let deadline = std::time::Instant::now() + timeout;
        while guard.is_none() {
            let Some(rem) = deadline.checked_duration_since(std::time::Instant::now()) else {
                return Err("页内桥接请求超时".into());
            };
            let Ok((g, _)) = self.cv.wait_timeout(guard, rem) else {
                return Err("页内桥接等待中断".into());
            };
            guard = g;
        }
        guard.take().unwrap_or_else(|| Err("页内桥接未返回结果".into()))
    }
}

pub(super) struct ActiveWriter {
    pub(super) gen: u64,
    pub(super) stream: UnixStream,
}

pub(super) struct Inner {
    pub(super) socket_path: Option<PathBuf>,
    pub(super) token_path: Option<PathBuf>,
    pub(super) status_path: Option<PathBuf>,
    pub(super) token: String,
    pub(super) writer: Mutex<Option<ActiveWriter>>,
    pub(super) pending: Mutex<HashMap<String, Arc<Waiter>>>,
    pub(super) live_cache: Mutex<LiveStateCache>,
    pub(super) telemetry: Arc<Mutex<LifecycleTelemetry>>,
    pub(super) lifecycle_stop: Arc<AtomicBool>,
    pub(super) on_connect: Mutex<Option<ConnectHook>>,
    pub(super) connected: AtomicBool,
    pub(super) stopped: AtomicBool,
    pub(super) next_id: AtomicU64,
    pub(super) conn_gen: AtomicU64,
    pub(super) mock: Option<MockHandler>,
}

impl Inner {
    pub(super) fn new(
        socket_path: Option<PathBuf>,
        token_path: Option<PathBuf>,
        status_path: Option<PathBuf>,
        token: String,
        connected: bool,
        stopped: bool,
        mock: Option<MockHandler>,
    ) -> Self {
        Self {
            socket_path,
            token_path,
            status_path,
            token,
            writer: Mutex::new(None),
            pending: Mutex::new(HashMap::new()),
            live_cache: Mutex::new(LiveStateCache::default()),
            telemetry: Arc::new(Mutex::new(LifecycleTelemetry::default())),
            lifecycle_stop: Arc::new(AtomicBool::new(false)),
            on_connect: Mutex::new(None),
            connected: AtomicBool::new(connected),
            stopped: AtomicBool::new(stopped),
            next_id: AtomicU64::new(1),
            conn_gen: AtomicU64::new(u64::from(connected)),
            mock,
        }
    }
}

pub(super) fn persist_status(inner: &Inner) {
    let Some(path) = inner.status_path.as_deref() else { return };
    let now = crate::now_ms();
    let connected = inner.connected.load(Ordering::Acquire) && !inner.stopped.load(Ordering::Acquire);
    let metrics = inner
        .live_cache
        .lock()
        .map(|c| c.metrics(now))
        .unwrap_or_else(|_| serde_json::json!({}));
    let tel = inner
        .telemetry
        .lock()
        .map(|t| t.to_json())
        .unwrap_or_else(|_| serde_json::json!({}));
    let payload = serde_json::json!({
        "pid": std::process::id(),
        "updatedAtMs": now,
        "connected": connected,
        "snapshotFresh": connected && metrics["snapshotFresh"] == true,
        "liveSessionCount": if connected { metrics["liveSessionCount"].as_u64().unwrap_or(0) } else { 0 },
        "liveRunningCount": if connected { metrics["liveRunningCount"].as_u64().unwrap_or(0) } else { 0 },
        "liveBackgroundCount": if connected { metrics["liveBackgroundCount"].as_u64().unwrap_or(0) } else { 0 },
        "lastHeartbeatMs": metrics["lastHeartbeatMs"],
        "snapshotCount": metrics["snapshotCount"].as_u64().unwrap_or(0),
        "reloadCount": tel["reloadCount"].as_u64().unwrap_or(0),
        "lastInjectAttemptMs": tel["lastInjectAttemptMs"],
        "lastInjectCode": tel["lastInjectCode"],
        "lastInjectError": tel["lastInjectError"],
    });
    if let Ok(bytes) = serde_json::to_vec(&payload) {
        let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
        if fs::write(&tmp, bytes).is_ok() {
            let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
            let _ = fs::rename(&tmp, path);
        }
    }
}

pub(super) fn generate_token() -> String {
    let mut bytes = [0u8; 32];
    if fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut bytes)).is_ok() {
        return bytes.iter().map(|b| format!("{b:02x}")).collect();
    }
    format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple())
}

pub(super) fn write_secret_file(path: &Path, content: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let tmp = path.with_extension("token.tmp");
    fs::write(&tmp, content.as_bytes()).map_err(|e| e.to_string())?;
    fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600)).map_err(|e| e.to_string())?;
    fs::rename(&tmp, path).map_err(|e| e.to_string())
}

pub(super) fn remove_pending(inner: &Inner, id: &str) {
    if let Ok(mut map) = inner.pending.lock() {
        map.remove(id);
    }
}

pub(super) fn fail_all_pending(inner: &Inner, reason: &str) {
    if let Ok(mut map) = inner.pending.lock() {
        for (_, waiter) in map.drain() {
            waiter.complete(Err(reason.into()));
        }
    }
}

pub(super) fn accept_loop(listener: UnixListener, inner: Arc<Inner>) {
    for incoming in listener.incoming() {
        if inner.stopped.load(Ordering::Acquire) {
            break;
        }
        let Ok(stream) = incoming else { continue };
        let conn_inner = Arc::clone(&inner);
        let _ = std::thread::Builder::new()
            .name("clawkit-page-bridge-conn".into())
            .spawn(move || handle_client(stream, conn_inner));
    }
}

fn handle_client(stream: UnixStream, inner: Arc<Inner>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let Ok(writer_clone) = stream.try_clone() else { return };
    let mut reader = BufReader::new(stream);
    let mut first_line = String::new();
    if reader.read_line(&mut first_line).ok().filter(|&n| n > 0).is_none() {
        return;
    }
    let Ok(auth) = serde_json::from_str::<Value>(first_line.trim()) else { return };
    if auth["type"] != "auth" || auth["token"].as_str() != Some(inner.token.as_str()) {
        return;
    }
    let _ = reader.get_ref().set_read_timeout(None);

    let my_gen = inner.conn_gen.fetch_add(1, Ordering::AcqRel) + 1;
    if let Ok(mut w) = inner.writer.lock() {
        *w = Some(ActiveWriter { gen: my_gen, stream: writer_clone });
    }
    inner.connected.store(true, Ordering::Release);
    persist_status(&inner);
    if let Some(hook) = inner.on_connect.lock().ok().and_then(|g| g.clone()) {
        hook();
    }

    let mut line = String::new();
    while let Ok(n) = reader.read_line(&mut line) {
        if n == 0 {
            break;
        }
        if let Ok(msg) = serde_json::from_str::<Value>(line.trim()) {
            if let Some(id) = msg["id"].as_str() {
                if let Some(waiter) = inner.pending.lock().ok().and_then(|mut m| m.remove(id)) {
                    let res = match msg.get("error").filter(|v| !v.is_null()) {
                        Some(err) => Err(err["message"].as_str().map(str::to_owned).unwrap_or_else(|| err.to_string())),
                        None => Ok(msg.get("result").cloned().unwrap_or(Value::Null)),
                    };
                    waiter.complete(res);
                }
            } else if let Some(method) = msg["method"].as_str() {
                let now = crate::now_ms();
                let mut updated = false;
                if let Ok(mut cache) = inner.live_cache.lock() {
                    match method {
                        "clawkit/sessionSnapshot" => { cache.apply_snapshot(&msg["params"], now); updated = true; }
                        "clawkit/heartbeat" => { cache.record_heartbeat(now); updated = true; }
                        _ => {}
                    }
                }
                if updated {
                    persist_status(&inner);
                }
            }
        }
        line.clear();
    }

    // Only clear active state if no newer client connection superseded this one.
    if let Ok(mut w) = inner.writer.lock() {
        if w.as_ref().is_some_and(|active| active.gen == my_gen) {
            *w = None;
            inner.connected.store(false, Ordering::Release);
            if let Ok(mut cache) = inner.live_cache.lock() {
                cache.clear();
            }
            fail_all_pending(&inner, "页内桥接连接已断开");
            persist_status(&inner);
        }
    }
}
