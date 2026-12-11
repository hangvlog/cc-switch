//! Zero-tool stdio MCP shim invoked by Claude Desktop via
//! `claudeAppBindings.connectToMcpServer("clawkit-bridge")`.
//!
//! Speaks standard newline-delimited MCP JSON-RPC 2.0 on stdin/stdout so Claude
//! Desktop is satisfied and exposes 0 tools to chats, while forwarding ClawKit's
//! `clawkit/rpc` requests and responses over the authenticated local Unix socket
//! to `--clawkit-remote-service`.

use serde_json::{json, Value};
use std::{
    fs,
    io::{self, BufRead, BufReader, Write},
    os::unix::net::UnixStream,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

pub const BRIDGE_FLAG: &str = "--clawkit-claude-page-bridge";
pub const BRIDGE_CLIENT_NAME: &str = "clawkit-page-bridge";

pub fn maybe_run_page_bridge() {
    let mut args = std::env::args_os().skip(1);
    let Some(flag) = args.next() else { return };
    if flag != BRIDGE_FLAG {
        return;
    }
    let Some(sock_arg) = args.next() else {
        std::process::exit(2);
    };
    let Some(token_arg) = args.next() else {
        std::process::exit(2);
    };
    let code = run_shim(PathBuf::from(sock_arg), PathBuf::from(token_arg));
    std::process::exit(code);
}

fn write_out<W: Write>(out: &Mutex<W>, value: &Value) -> io::Result<()> {
    let mut guard = out.lock().map_err(|_| io::Error::other("stdout lock poisoned"))?;
    let line = serde_json::to_string(value).map_err(io::Error::other)?;
    guard.write_all(line.as_bytes())?;
    guard.write_all(b"\n")?;
    guard.flush()
}

fn run_shim(socket_path: PathBuf, token_path: PathBuf) -> i32 {
    let stdin = io::stdin();
    let reader = BufReader::new(stdin.lock());
    run_shim_io(socket_path, token_path, reader, io::stdout())
}

pub(super) fn run_shim_io<R: BufRead, W: Write + Send + 'static>(
    socket_path: PathBuf,
    token_path: PathBuf,
    reader: R,
    writer: W,
) -> i32 {
    let stdout = Arc::new(Mutex::new(writer));
    let sock_writer: Arc<Mutex<Option<UnixStream>>> = Arc::new(Mutex::new(None));
    let last_snapshot: Arc<Mutex<Option<Value>>> = Arc::new(Mutex::new(None));
    let shutdown = Arc::new(AtomicBool::new(false));
    let socket_started = AtomicBool::new(false);

    for line in reader.lines() {
        let Ok(raw) = line else { break };
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };

        // Forward responses to daemon-initiated `ck-*` requests back over Unix socket.
        if msg.get("method").is_none() {
            if msg["id"].as_str().is_some_and(|id| id.starts_with("ck-")) {
                send_to_daemon(&sock_writer, &msg);
            }
            continue;
        }

        let method = msg["method"].as_str().unwrap_or("");
        let req_id = msg.get("id").cloned();

        match method {
            "initialize" => {
                // Only connect to the daemon Unix socket when initialized by our own
                // in-page runtime; Claude's internal MCP clients (e.g. local-agent-mode)
                // also spawn configured MCP servers and must never hijack the bridge.
                if msg["params"]["clientInfo"]["name"].as_str() == Some(BRIDGE_CLIENT_NAME)
                    && !socket_started.swap(true, Ordering::AcqRel)
                {
                    let bg_out = Arc::clone(&stdout);
                    let bg_writer = Arc::clone(&sock_writer);
                    let bg_snap = Arc::clone(&last_snapshot);
                    let bg_shutdown = Arc::clone(&shutdown);
                    let sp = socket_path.clone();
                    let tp = token_path.clone();
                    let _ = std::thread::Builder::new()
                        .name("clawkit-page-bridge-sock".into())
                        .spawn(move || {
                            socket_loop(sp, tp, bg_out, bg_writer, bg_snap, bg_shutdown);
                        });
                }
                if let Some(id) = req_id {
                    let proto = msg["params"]["protocolVersion"]
                        .as_str()
                        .unwrap_or("2024-11-05");
                    let _ = write_out(
                        &stdout,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "protocolVersion": proto,
                                "capabilities": { "tools": {} },
                                "serverInfo": {
                                    "name": super::BRIDGE_SERVER_NAME,
                                    "version": "1.0.0"
                                }
                            }
                        }),
                    );
                }
            }
            "tools/list" => {
                if let Some(id) = req_id {
                    let _ = write_out(
                        &stdout,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": { "tools": [] }
                        }),
                    );
                }
            }
            "ping" => {
                if let Some(id) = req_id {
                    let _ = write_out(
                        &stdout,
                        &json!({ "jsonrpc": "2.0", "id": id, "result": {} }),
                    );
                }
            }
            "notifications/initialized" => {}
            m if m.starts_with("clawkit/") => {
                if m == "clawkit/sessionSnapshot" {
                    if let Ok(mut snap) = last_snapshot.lock() {
                        *snap = Some(msg.clone());
                    }
                }
                send_to_daemon(&sock_writer, &msg);
            }
            _ => {
                if let Some(id) = req_id {
                    let _ = write_out(
                        &stdout,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": { "code": -32601, "message": format!("Method not found: {method}") }
                        }),
                    );
                }
            }
        }
    }

    shutdown.store(true, Ordering::Release);
    if let Ok(mut w) = sock_writer.lock() {
        *w = None;
    }
    0
}

fn send_to_daemon(writer: &Mutex<Option<UnixStream>>, msg: &Value) {
    let Ok(line) = serde_json::to_string(msg) else { return };
    if let Ok(mut guard) = writer.lock() {
        if let Some(stream) = guard.as_mut() {
            if stream.write_all(line.as_bytes()).is_err()
                || stream.write_all(b"\n").is_err()
                || stream.flush().is_err()
            {
                *guard = None;
            }
        }
    }
}

fn socket_loop<W: Write>(
    socket_path: PathBuf,
    token_path: PathBuf,
    stdout: Arc<Mutex<W>>,
    sock_writer: Arc<Mutex<Option<UnixStream>>>,
    last_snapshot: Arc<Mutex<Option<Value>>>,
    shutdown: Arc<AtomicBool>,
) {
    while !shutdown.load(Ordering::Acquire) {
        let token = match fs::read_to_string(&token_path) {
            Ok(t) if !t.trim().is_empty() => t.trim().to_string(),
            _ => {
                std::thread::sleep(Duration::from_millis(800));
                continue;
            }
        };
        let Ok(mut stream) = UnixStream::connect(&socket_path) else {
            std::thread::sleep(Duration::from_millis(800));
            continue;
        };
        let auth = format!("{}\n", json!({ "type": "auth", "token": token }));
        if stream.write_all(auth.as_bytes()).is_err() || stream.flush().is_err() {
            std::thread::sleep(Duration::from_millis(800));
            continue;
        }
        let Ok(writer_clone) = stream.try_clone() else {
            std::thread::sleep(Duration::from_millis(800));
            continue;
        };
        if let Ok(mut guard) = sock_writer.lock() {
            *guard = Some(writer_clone);
        }
        if let Some(snap) = last_snapshot.lock().ok().and_then(|g| g.clone()) {
            send_to_daemon(&sock_writer, &snap);
        }

        let reader = BufReader::new(stream);
        for line in reader.lines() {
            if shutdown.load(Ordering::Acquire) {
                break;
            }
            let Ok(raw) = line else { break };
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(msg) = serde_json::from_str::<Value>(trimmed) {
                if write_out(&stdout, &msg).is_err() {
                    shutdown.store(true, Ordering::Release);
                    break;
                }
            }
        }

        if let Ok(mut guard) = sock_writer.lock() {
            *guard = None;
        }
        if !shutdown.load(Ordering::Acquire) {
            std::thread::sleep(Duration::from_millis(800));
        }
    }
}
