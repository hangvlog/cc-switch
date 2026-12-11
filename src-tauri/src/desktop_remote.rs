//! Native relay lifetime is independent of the settings WebView.
use crate::clawkit_account::ClawkitAccountClient;
#[path = "desktop_remote_events.rs"]
mod events;
#[cfg(target_os = "macos")]
mod service;
#[cfg(target_os = "macos")]
mod watch;
use clawkit_desktop_bridge::{Bridge, CatalogReader};
use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};
use tauri::{AppHandle, Emitter, Manager, State};
use tokio_tungstenite::tungstenite::{protocol::WebSocketConfig, Message};

#[derive(Default)]
struct Runtime {
    task: Option<tauri::async_runtime::JoinHandle<()>>,
    enabled: bool,
    phase: String,
    dispatch_enabled: Option<Arc<std::sync::atomic::AtomicBool>>,
}

#[derive(Clone, Default)]
pub struct DesktopRemoteState {
    runtime: Arc<Mutex<Runtime>>,
    notify: Arc<tokio::sync::Notify>,
}

fn storage() -> PathBuf {
    #[cfg(target_os = "macos")]
    if let Some(path) = service::storage_override() { return path; }
    crate::config::get_app_config_dir().join("desktop-remote")
}
fn preference() -> PathBuf {
    storage().join("enabled.json")
}
fn codex_home() -> PathBuf {
    std::env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| crate::config::get_home_dir().join(".codex"))
}

fn phase(app: Option<&AppHandle>, state: &DesktopRemoteState, value: &str) {
    let changed = if let Ok(mut runtime) = state.runtime.lock() {
        let changed = runtime.phase != value;
        if changed {
            crate::desktop_remote_log::report(value);
        }
        runtime.phase = value.into();
        if let Some(app) = app { let _ = app.emit(
            "desktop-remote-status",
            json!({"enabled":runtime.enabled,"phase":value}),
        ); }
        changed
    } else {
        false
    };
    if changed {
        state.notify.notify_one();
    }
}

impl DesktopRemoteState {
    fn status(&self) -> Result<Value, String> {
        let state = self.runtime.lock().map_err(|_| "远程状态不可用")?;
        Ok(json!({"enabled":state.enabled,"phase":state.phase,"mode":"desktop-owner"}))
    }

    #[cfg(target_os = "macos")]
    pub(super) fn is_running(&self) -> bool {
        self.runtime.lock().is_ok_and(|state| {
            state.enabled && state.task.as_ref().is_some_and(|t| !t.inner().is_finished())
        })
    }

    #[cfg(target_os = "macos")]
    pub(super) fn changed(&self) -> Arc<tokio::sync::Notify> {
        self.notify.clone()
    }

    fn stop(&self) -> Result<(), String> {
        {
            let mut state = self.runtime.lock().map_err(|_| "远程状态不可用")?;
            state.enabled = false;
            if let Some(flag) = state.dispatch_enabled.take() {
                flag.store(false, std::sync::atomic::Ordering::SeqCst);
            }
            state.phase = "disabled".into();
            if let Some(task) = state.task.take() {
                task.abort();
            }
        }
        self.notify.notify_one();
        Ok(())
    }

    fn start(&self, app: Option<AppHandle>) -> Result<(), String> {
        self.start_with_account(app, &ClawkitAccountClient::default())
    }

    fn start_with_account(&self, app: Option<AppHandle>, account: &ClawkitAccountClient) -> Result<(), String> {
        {
            let mut state = self.runtime.lock().map_err(|_| "远程状态不可用")?;
            if state.enabled && state.task.as_ref().is_some_and(|task| !task.inner().is_finished()) {
                return Ok(());
            }
            if let Some(flag)=state.dispatch_enabled.take() {
                flag.store(false,std::sync::atomic::Ordering::SeqCst);
            }
            state.enabled=false;
            state.task.take();
            // Validate local storage before claiming remote is enabled.
            let account = account.clone();
            let queue_scope = account.remote_queue_scope()?;
            let bridge = Bridge::open_with_queue_storage(
                &codex_home(),
                // Preserve durable receipts from prior releases; never lose unknown sends.
                &storage(),
                &storage().join("accounts").join(&queue_scope),
            )?;
            state.dispatch_enabled = Some(bridge.enable_flag());
            let queue_pending = bridge.queue_pending_flag();
            let queue_notify = Arc::new(tokio::sync::Notify::new());
            let bridge = Arc::new(Mutex::new(bridge));
            state.enabled = true;
            state.phase = "connecting".into();
            let runtime = self.clone();
            state.task = Some(tauri::async_runtime::spawn(async move {
                let queue_bridge = bridge.clone();
                let queue_account = account.clone();
                let queue_enabled = state_flag(&queue_bridge);
                let relay_scope = queue_scope.clone();
                struct Disable(
                    std::sync::Arc<std::sync::atomic::AtomicBool>,
                    Arc<tokio::sync::Notify>,
                );
                impl Drop for Disable {
                    fn drop(&mut self) {
                        self.0.store(false, std::sync::atomic::Ordering::SeqCst);
                        self.1.notify_one();
                    }
                }
                let _disable = Disable(queue_enabled.clone(), queue_notify.clone());
                let worker_notify = queue_notify.clone();
                let queue_worker = tauri::async_runtime::spawn(async move {
                    loop {
                        if !queue_pending.load(std::sync::atomic::Ordering::Acquire) {
                            worker_notify.notified().await;
                        } else {
                            tokio::time::sleep(Duration::from_secs(3)).await;
                        }
                        if !queue_enabled.load(std::sync::atomic::Ordering::SeqCst)
                            || queue_account.remote_queue_scope().ok().as_deref()
                                != Some(queue_scope.as_str())
                        {
                            break;
                        }
                        let bridge = queue_bridge.clone();
                        let _ = tauri::async_runtime::spawn_blocking(move || {
                            if let Ok(bridge) = bridge.lock() {
                                let _ = bridge.drain_queue();
                            }
                        })
                        .await;
                    }
                });
                let mut delay = 1;
                loop {
                    let _ = account.ensure_session().await;
                    if account.remote_queue_scope().ok().as_deref() != Some(relay_scope.as_str()) {
                        phase(app.as_ref(), &runtime, "login-required");
                        break;
                    }
                    phase(app.as_ref(), &runtime, "connecting");
                    match account.create_owner_socket_ticket().await {
                        Ok(ticket) => if let Some(url) = ticket["websocketUrl"].as_str() {
                            if relay(app.as_ref(), &runtime, &account, bridge.clone(), url, &relay_scope, queue_notify.clone()).await.is_ok() { delay = 1; }
                        },
                        Err(error) if error.contains("重新登录") => { phase(app.as_ref(),&runtime,"login-required");break; },
                        Err(_) => {},
                    }
                    phase(app.as_ref(), &runtime, "reconnecting");
                    tokio::time::sleep(Duration::from_secs(delay)).await;
                    delay = (delay * 2).min(30);
                }
                queue_worker.abort();
                if let Ok(mut state) = runtime.runtime.lock() {
                    state.enabled = false;
                }
                runtime.notify.notify_one();
            }));
        }
        self.notify.notify_one();
        Ok(())
    }
}

fn state_flag(bridge: &Arc<Mutex<Bridge>>) -> Arc<std::sync::atomic::AtomicBool> {
    bridge.lock().expect("new bridge mutex").enable_flag()
}

async fn connect_relay_socket(
    url: &str,
) -> Result<
    tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    (),
> {
    let parsed = url::Url::parse(url).map_err(|_| ())?;
    if parsed.scheme() != "wss" {
        return Err(());
    }
    let config = WebSocketConfig::default()
        .read_buffer_size(8 * 1024)
        .write_buffer_size(8 * 1024)
        .max_message_size(Some(2 * 1024 * 1024))
        .max_frame_size(Some(2 * 1024 * 1024));
    let (socket, _) = tokio::time::timeout(
        Duration::from_secs(12),
        tokio_tungstenite::connect_async_with_config(url, Some(config), false),
    )
    .await
    .map_err(|_| ())?
    .map_err(|_| ())?;
    Ok(socket)
}

async fn relay(
    app: Option<&AppHandle>,
    state: &DesktopRemoteState,
    account: &ClawkitAccountClient,
    bridge: Arc<Mutex<Bridge>>,
    url: &str,
    expected_scope: &str,
    queue_notify: Arc<tokio::sync::Notify>,
) -> Result<(), ()> {
    let mut connected_token = account.active_credentials().map_err(|_| ())?.0;
    let mut socket = connect_relay_socket(url).await?;
    phase(app, state, "waiting");
    let (responses, mut outbound) = tokio::sync::mpsc::channel::<Value>(64);
    let catalog_reader = bridge.lock().map_err(|_| ())?.catalog_reader();
    // Separate bounded lanes: slow status scans cannot occupy directory slots.
    // Stateful commands retain the original bridge mutex and receipt ordering.
    let catalog_slots = Arc::new(tokio::sync::Semaphore::new(2));
    let status_slots = Arc::new(tokio::sync::Semaphore::new(2));
    let claude_read_slots = Arc::new(tokio::sync::Semaphore::new(2));
    let claude_write_slots = Arc::new(tokio::sync::Semaphore::new(2));
    let (owner_streams, claude_events, claude_reader, bridge_enabled) = {
        let bridge = bridge.lock().expect("bridge");
        (bridge.owner_streams(), bridge.claude_events(), bridge.claude(), bridge.enable_flag())
    };
    let capability_tracker = Arc::new(Mutex::new(events::CapabilityTracker::default()));
    let rehandshake = Arc::new(tokio::sync::Notify::new());
    // The relay only forwards to online mobile peers. Start each subscription
    // with a fresh cursor so reconnecting phones get the normal reset snapshot.
    struct EventPump(tauri::async_runtime::JoinHandle<()>);
    impl Drop for EventPump { fn drop(&mut self) { self.0.abort(); } }
    let mut event_pump: Option<EventPump> = None;
    let mut heartbeat = tokio::time::interval(Duration::from_secs(20));
    let mut last_received = std::time::Instant::now();
    loop {
        if account.remote_queue_scope().ok().as_deref() != Some(expected_scope) {
            state_flag(&bridge).store(false, std::sync::atomic::Ordering::SeqCst); return Ok(());
        }
        tokio::select! {
            _ = rehandshake.notified() => {
                if event_pump.is_none() {
                    continue;
                }
                // Make-before-break replacement: server atomically updates desktop's
                // connected_at session marker and pushes relay.peer(online=true, session=NEW)
                // so already-connected mobile clients re-run initialize without offline flicker.
                let replacement = match account.create_owner_socket_ticket().await {
                    Ok(ticket) => match ticket["websocketUrl"].as_str() {
                        Some(next_url) => connect_relay_socket(next_url).await.ok(),
                        None => None,
                    },
                    Err(_) => None,
                };
                if let Some(new_socket) = replacement {
                    event_pump = None;
                    if let Ok(mut guard) = capability_tracker.lock() {
                        guard.reset_session();
                    }
                    if let Ok((token, _)) = account.active_credentials() {
                        connected_token = token;
                    }
                    drop(std::mem::replace(&mut socket, new_socket));
                    last_received = std::time::Instant::now();
                    crate::desktop_remote_log::report("capabilities-rehandshake");
                } else {
                    return Ok(());
                }
            }
            response = outbound.recv() => {
                if let Some(response) = response {
                    for frame in events::frames(response) { socket.send(Message::Text(frame.into())).await.map_err(|_| ())?; }
                }
            }
            _ = heartbeat.tick() => {
                if last_received.elapsed()>Duration::from_secs(60) {return Err(());}
                // Reconnect with a fresh ticket before the old WebSocket auth deadline.
                if account.ensure_session().await == Ok(true) { return Ok(()); }
                if account.active_credentials().map(|s|s.0).ok().as_deref() != Some(connected_token.as_str()) { return Ok(()); }
                socket.send(Message::Ping(Vec::new().into())).await.map_err(|_| ())?;
            }
            message = socket.next() => {
                last_received=std::time::Instant::now();
                match message {
                    Some(Ok(Message::Text(raw))) => {
                        let Ok(envelope) = serde_json::from_str::<Value>(&raw) else {continue;};
                        if envelope["type"] == "relay.peer" && envelope["role"] == "mobile" {
                            let online = envelope["online"] == true;
                            if online && event_pump.is_none() {
                                event_pump = Some(EventPump(tauri::async_runtime::spawn(events::pump(
                                    owner_streams.clone(), claude_events.clone(), codex_home(),
                                    storage().join("accounts").join(expected_scope), responses.clone(),
                                    capability_tracker.clone(), rehandshake.clone(),
                                ))));
                            } else if !online {
                                event_pump = None;
                                if let Ok(mut guard) = capability_tracker.lock() {
                                    guard.reset_session();
                                }
                            }
                            phase(app,state,if online {"connected"} else {"waiting"});
                        }
                        if envelope["type"] != "relay.data" {continue;}
                        let Some(payload) = envelope["payload"].as_str().filter(|value|value.len()<=32*1024) else {continue;};
                        let Ok(request) = serde_json::from_str::<Value>(payload) else {continue;};
                        let bridge = bridge.clone();
                        let responses = responses.clone();
                        // Bounded dispatch queue; a slow RPC cannot stop heartbeats or events.
                        let permit = responses.try_reserve_owned().map_err(|_| ())?;
                        if CatalogReader::accepts(&request) {
                            let reader = catalog_reader.clone();
                            let slots = if request["method"] == "desktop/thread/list" { catalog_slots.clone() } else { status_slots.clone() };
                            tauri::async_runtime::spawn(async move {
                                if let Ok(slot) = slots.acquire_owned().await {
                                    let _ = tauri::async_runtime::spawn_blocking(move || {
                                        let _slot = slot;
                                        if let Some(response) = reader.handle(request) { permit.send(response); }
                                    }).await;
                                }
                            });
                            continue;
                        }
                        if request["method"].as_str().is_some_and(clawkit_desktop_bridge::claude::Claude::is_claude_method) {
                            let claude = claude_reader.clone();
                            let enabled = bridge_enabled.clone();
                            let is_read = request["method"]
                                .as_str()
                                .is_some_and(clawkit_desktop_bridge::claude::Claude::is_read_only);
                            let slots = if is_read { claude_read_slots.clone() } else { claude_write_slots.clone() };
                            tauri::async_runtime::spawn(async move {
                                if let Ok(slot) = slots.acquire_owned().await {
                                    let _ = tauri::async_runtime::spawn_blocking(move || {
                                        let _slot = slot;
                                        if let Some(response) = claude.handle_request(request, &enabled) { permit.send(response); }
                                    }).await;
                                }
                            });
                            continue;
                        }
                        let is_queue_add = request["method"] == "desktop/queue/add";
                        let is_initialize = request["method"] == "initialize";
                        let init_gen = if is_initialize {
                            capability_tracker.lock().ok().map(|guard| guard.generation())
                        } else {
                            None
                        };
                        let tracker_for_init = capability_tracker.clone();
                        let notify = queue_notify.clone();
                        tauri::async_runtime::spawn_blocking(move || {
                            if let Some(response) = bridge.lock().ok().and_then(|bridge|bridge.handle(request)) {
                                if let Some(gen) = init_gen {
                                    if let Some(caps) = events::capabilities_from_initialize(&response) {
                                        if let Ok(mut guard) = tracker_for_init.lock() {
                                            guard.record_announced(gen, caps, std::time::Instant::now());
                                        }
                                    }
                                }
                                if is_queue_add {
                                    notify.notify_one();
                                }
                                permit.send(response);
                            }
                        });
                    }
                    Some(Ok(Message::Ping(payload))) => { socket.send(Message::Pong(payload)).await.map_err(|_| ())?; }
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => return Err(()),
                    _ => {}
                }
            }
        }
    }
}

#[tauri::command]
pub fn get_desktop_remote_status(state: State<'_, DesktopRemoteState>) -> Result<Value, String> {
    #[cfg(target_os = "macos")]
    {
        let local=state.status()?;
        if local["enabled"]==true { Ok(json!({"backgroundService":false,"fallback":true,"enabled":true,"phase":local["phase"],"mode":"desktop-owner"})) } else {service::status()}
    }
    #[cfg(not(target_os = "macos"))]
    { state.status() }
}

#[tauri::command]
pub async fn get_desktop_remote_capabilities() -> Result<Value, String> {
    tauri::async_runtime::spawn_blocking(|| {
        Bridge::open(&codex_home(), &storage())?.dispatch("desktop/status", &json!({}))
    })
    .await
    .map_err(|_| "检测 Codex 失败".to_string())?
}

#[tauri::command]
pub async fn set_desktop_remote_enabled(
    enabled: bool,
    app: AppHandle,
    state: State<'_, DesktopRemoteState>,
) -> Result<Value, String> {
    if enabled {
        let account = ClawkitAccountClient::default();
        account.ensure_session().await.or_else(|error| {
            account.active_credentials().map(|_| false).map_err(|_| error)
        })?;
    }
    #[cfg(target_os = "macos")]
    {
        state.stop()?;
        let result=tauri::async_runtime::spawn_blocking(move || service::set_enabled(enabled))
            .await.map_err(|_| "后台服务操作未完成".to_string())?;
        match result {
            Ok(value)=>Ok(value),
            Err(_) if enabled && service::can_fallback()=>{
                state.start(Some(app))?;
                crate::config::atomic_write(&preference(),b"true").map_err(|e|e.to_string())?;
                let mut value=state.status()?;value["backgroundService"]=json!(false);value["fallback"]=json!(true);Ok(value)
            },
            Err(error)=>Err(error),
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        if enabled {
            ClawkitAccountClient::default().active_credentials()?;
            state.start(Some(app.clone()))?;
        } else { state.stop()?; }
        if let Err(error) = crate::config::atomic_write(&preference(), if enabled { b"true" } else { b"false" }) {
            let _ = state.stop(); return Err(error.to_string());
        }
        phase(Some(&app), &state, if enabled { "connecting" } else { "disabled" });
        state.status()
    }
}

pub fn restore(app: &AppHandle) {
    #[cfg(target_os = "macos")]
    {
        let app=app.clone();
        tauri::async_runtime::spawn_blocking(move || {
            if service::restore().is_err() && service::can_fallback() {
                let _=app.state::<DesktopRemoteState>().start(Some(app.clone()));
            }
        });
    }
    #[cfg(not(target_os = "macos"))]
    if std::fs::read_to_string(preference()).ok().as_deref() == Some("true") {
        let app = app.clone();
        tauri::async_runtime::spawn(async move {
            let _ = ClawkitAccountClient::default().ensure_session().await;
            let _ = app.state::<DesktopRemoteState>().start(Some(app.clone()));
        });
    }
}

pub fn sign_out(app: &AppHandle) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    { app.state::<DesktopRemoteState>().stop()?; service::set_enabled(false).map(|_| ()) }
    #[cfg(not(target_os = "macos"))]
    {
        let state = app.state::<DesktopRemoteState>();
        state.stop()?;
        crate::config::atomic_write(&preference(), b"false").map_err(|error| error.to_string())?;
        phase(Some(app), &state, "disabled"); Ok(())
    }
}

pub fn maybe_run_service() {
    #[cfg(target_os = "macos")]
    service::maybe_run();
}

#[tauri::command]
pub async fn launch_original_codex() -> Result<Value, String> {
    #[cfg(any(target_os = "macos",windows))]
    {
        let adapter = std::env::current_exe().map_err(|_| "无法定位 ClawKit 运行程序")?;
        let result = tauri::async_runtime::spawn_blocking(move || {
            clawkit_desktop_bridge::native::launch(&codex_home(), &adapter)?;
            Bridge::open(&codex_home(), &storage())?.dispatch("desktop/status", &json!({}))
        }).await.map_err(|_| "启动检查未完成".to_string())?;
        crate::desktop_remote_log::report(if result.is_ok() {
            "native-launch-requested"
        } else {
            "native-launch-unavailable"
        });
        result
    }
    #[cfg(not(any(target_os = "macos",windows)))]
    {
        Err("请从系统应用菜单打开 Codex；此版本原桌面接续仅验证了 macOS".into())
    }
}

#[tauri::command]
pub async fn get_claude_page_bridge_status() -> Result<Value, String> {
    #[cfg(unix)]
    {
        let dir = storage();
        tauri::async_runtime::spawn_blocking(move || {
            let paths = clawkit_desktop_bridge::claude::Paths::detect(&dir);
            clawkit_desktop_bridge::claude::page_bridge::lifecycle::read_daemon_status(
                &dir,
                paths.app_data.as_deref(),
            )
        })
        .await
        .map_err(|_| "读取 Claude 页内桥接状态失败".to_string())
    }
    #[cfg(not(unix))]
    {
        Ok(json!({ "supported": false, "connected": false }))
    }
}

#[tauri::command]
pub async fn set_claude_page_bridge_auto_inject(enabled: bool) -> Result<Value, String> {
    #[cfg(unix)]
    {
        let dir = storage();
        tauri::async_runtime::spawn_blocking(move || {
            let paths = clawkit_desktop_bridge::claude::Paths::detect(&dir);
            let app_data = paths.app_data.as_deref().ok_or("未检测到 Claude Desktop 数据目录")?;
            clawkit_desktop_bridge::claude::page_bridge::setup::set_auto_inject_enabled(app_data, enabled)?;
            Ok(clawkit_desktop_bridge::claude::page_bridge::lifecycle::read_daemon_status(
                &dir,
                Some(app_data),
            ))
        })
        .await
        .map_err(|_| "更新页内桥接自动重连设置失败".to_string())?
    }
    #[cfg(not(unix))]
    {
        let _ = enabled;
        Err("当前系统暂不支持 Claude 页内桥接".into())
    }
}

#[tauri::command]
pub async fn enable_claude_dev_tools() -> Result<Value, String> {
    #[cfg(unix)]
    {
        let dir = storage();
        tauri::async_runtime::spawn_blocking(move || {
            let paths = clawkit_desktop_bridge::claude::Paths::detect(&dir);
            let app_data = paths.app_data.as_deref().ok_or("未检测到 Claude Desktop 数据目录")?;
            let changed = clawkit_desktop_bridge::claude::page_bridge::setup::set_dev_tools_enabled(app_data, true)?;
            let mut st = clawkit_desktop_bridge::claude::page_bridge::lifecycle::read_daemon_status(
                &dir,
                Some(app_data),
            );
            st["restartRequired"] = json!(changed);
            Ok(st)
        })
        .await
        .map_err(|_| "开启 Claude 开发者模式失败".to_string())?
    }
    #[cfg(not(unix))]
    {
        Err("当前系统暂不支持 Claude 页内桥接".into())
    }
}

#[tauri::command]
pub async fn connect_claude_page_bridge() -> Result<Value, String> {
    #[cfg(unix)]
    {
        let dir = storage();
        let exe = std::env::current_exe().map_err(|_| "无法定位 ClawKit 运行程序")?;
        tauri::async_runtime::spawn_blocking(move || {
            let paths = clawkit_desktop_bridge::claude::Paths::detect(&dir);
            clawkit_desktop_bridge::claude::page_bridge::lifecycle::trigger_connect_for_daemon(
                &dir,
                paths.app_data.as_deref(),
                &exe,
            )
        })
        .await
        .map_err(|_| "连接 Claude 页内桥接失败".to_string())?
    }
    #[cfg(not(unix))]
    {
        Err("当前系统暂不支持 Claude 页内桥接".into())
    }
}
