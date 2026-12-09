//! Restricted access to the original desktop's initialized app-server connection.
//! The desktop retains its connection; human replies are arbitrated by the adapter.
pub(crate) mod creation;
mod control;
pub(crate) mod history_index;
pub(crate) mod output;
mod events;
mod replay_payload;
mod reminders;
pub(crate) mod responses;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
mod runtime;
#[cfg(unix)]
mod sidecar;
mod transport;
#[cfg(unix)]
#[path="endpoint_unix.rs"]
mod endpoint;
#[cfg(windows)]
#[path="endpoint_windows.rs"]
pub(crate) mod endpoint;
pub use runtime::maybe_run_adapter;
#[cfg(unix)]
pub(crate) use runtime::run_inherited_relay;
#[cfg(target_os = "macos")]
pub mod ordinary_launch;

#[cfg(target_os = "macos")]
mod launch;
#[cfg(windows)]
#[path="launch_windows.rs"]
mod launch;
#[cfg(any(target_os = "macos",windows))]
pub use launch::launch;

pub(crate) fn socket_path(home: &Path) -> PathBuf {
    #[cfg(unix)] {home.join("clawkit-runtime").join("engine.sock")}
    #[cfg(windows)] {endpoint::socket_path(home)}
}

pub fn read_events(home: &Path, params: Value) -> Result<Value, String> {
    request(home, "clawkit/events/read", params)
}

pub fn active_threads(home: &Path) -> Vec<(String, String, u64)> {
    active_threads_checked(home)
        .map(|map| map.into_iter().map(|(id, (status, ts))| (id, status, ts)).collect())
        .unwrap_or_default()
}

pub fn active_threads_checked(home: &Path) -> Option<std::collections::HashMap<String, (String, u64)>> {
    let value = request(home, "clawkit/active-threads", json!({})).ok()?;
    let rows = value["threads"].as_array()?;
    let mut map = std::collections::HashMap::with_capacity(rows.len());
    for row in rows {
        let Some(id) = row["id"].as_str() else { continue };
        let Some(status) = row["status"].as_str() else { continue };
        if !matches!(status, "active" | "waiting") {
            continue;
        }
        let ts = row["updatedAtMs"].as_u64().unwrap_or(0);
        map.insert(id.to_owned(), (status.to_owned(), ts));
    }
    Some(map)
}

pub fn project_event_outputs(batch:&mut Value,storage:&Path)->Result<(),String> {
    let attachments=crate::attachments::Attachments::open(storage)?;
    output::project_batch(&attachments,batch);
    Ok(())
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Capabilities {
    pub ready: bool,
    pub event_ready: bool,
    pub fork_ready: bool,
}

pub fn capabilities(home: &Path) -> Capabilities {
    match request(home, "clawkit/status", json!({})) {
        Ok(value) if value["ready"] == true => Capabilities {
            ready: value["protocolVersion"] == 1,
            event_ready: value["eventProtocolVersion"] == 1,
            fork_ready: value["threadFork"] == true,
        },
        _ => Capabilities::default(),
    }
}

pub fn event_ready(home: &Path) -> bool {
    capabilities(home).event_ready
}

pub fn ready(home: &Path) -> bool {
    capabilities(home).ready
}

pub(crate) fn request(home: &Path, method: &str, params: Value) -> Result<Value, String> {
    request_outcome(home,method,params).map_err(|e|e.message)
}

pub(crate) fn fork_ready(home:&Path)->bool {
    capabilities(home).fork_ready
}

pub(crate) fn request_outcome(home:&Path,method:&str,params:Value)->Result<Value,transport::Failure> {
    transport::request(&socket_path(home), method, params)
}

// The local endpoint is not a generic app-server proxy, even for an authenticated relay.
fn allowed(method: &str, params: &Value) -> bool {
    let Some(object) = params.as_object() else {
        return false;
    };
    let keys: &[&str] = match method {
        "clawkit/status" | "clawkit/notifications/read" | "clawkit/active-threads" => &[],
        "clawkit/events/read" => &["engineInstanceId", "afterSeq"],
        "clawkit/request/respond" => &["engineInstanceId", "threadId", "serverRequestId", "decision", "answers", "content"],
        "turn/interrupt" => &["threadId", "turnId"],
        "thread/resume" => &["threadId", "excludeTurns", "initialTurnsPage"],
        "turn/steer" => &["threadId", "expectedTurnId", "clientUserMessageId", "input"],
        "thread/turns/list" => &["threadId", "cursor", "limit", "itemsView", "sortDirection"],
        "thread/settings/update" => &["threadId", "model"],
        "model/list" => &["includeHidden", "cursor", "limit"],
        "project/list" => &["cursor", "limit"],
        "project/read" => &["projectId"],
        "thread/fork" => &["threadId","lastTurnId","beforeTurnId","deferGoalContinuation","excludeTurns"],
        "thread/start" => &["projectId", "cwd"],
        "turn/start" => &["threadId", "clientUserMessageId", "input"],
        "thread/read" => &["threadId", "includeTurns"],
        _ => return false,
    };
    object.keys().all(|key| keys.contains(&key.as_str()))
}

#[cfg(all(test, unix))]
#[path = "tests.rs"]
mod native_tests;

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn native_endpoint_rejects_arbitrary_methods_and_permission_overrides() {
        assert!(allowed(
            "thread/start",
            &json!({"projectId":"p","cwd":"/tmp"})
        ));
        assert!(!allowed("thread/start", &json!({"approvalPolicy":"never"})));
        assert!(!allowed("process/spawn", &json!({})));
        assert!(!allowed("account/read", &json!({})));
        assert!(!allowed(
            "item/commandExecution/requestApproval",
            &json!({})
        ));
    }
}
