//! Fresh in-memory session state cache pushed by `inpage_runtime.js`.
//!
//! Entries expire automatically after `LIVE_TTL_MS` or immediately on bridge
//! disconnect so stale renderer state can never mask on-disk truth.

use serde_json::{json, Value};
use std::collections::HashMap;

pub const LIVE_TTL_MS: u64 = 30_000;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LiveSessionState {
    pub session_id: String,
    pub is_running: bool,
    pub turn_running: bool,
    pub has_background_activity: bool,
    pub has_background_work: bool,
    pub permission_mode: Option<String>,
    pub model: Option<String>,
    pub is_archived: bool,
    pub last_activity_at: u64,
    pub scheduled_task_id: Option<String>,
}

impl LiveSessionState {
    pub fn is_busy(&self) -> bool {
        self.turn_running || self.is_running
    }

    pub fn has_background(&self) -> bool {
        self.has_background_activity || self.has_background_work
    }
}

#[derive(Default)]
pub struct LiveStateCache {
    sessions: HashMap<String, LiveSessionState>,
    updated_at_ms: u64,
    last_heartbeat_ms: u64,
    snapshot_count: u64,
}

impl LiveStateCache {
    pub fn apply_snapshot(&mut self, params: &Value, now_ms: u64) {
        let Some(items) = params["sessions"].as_array() else {
            self.last_heartbeat_ms = now_ms;
            return;
        };
        let mut next = HashMap::with_capacity(items.len());
        for item in items {
            let Some(sid) = item["sessionId"].as_str().filter(|s| !s.is_empty()) else {
                continue;
            };
            next.insert(
                sid.to_string(),
                LiveSessionState {
                    session_id: sid.to_string(),
                    is_running: item["isRunning"] == true,
                    turn_running: item["turnRunning"] == true,
                    has_background_activity: item["hasBackgroundActivity"] == true,
                    has_background_work: item["hasBackgroundWork"] == true,
                    permission_mode: item["permissionMode"].as_str().map(str::to_owned),
                    model: item["model"].as_str().map(str::to_owned),
                    is_archived: item["isArchived"] == true,
                    last_activity_at: item["lastActivityAt"].as_u64().unwrap_or(0),
                    scheduled_task_id: item["scheduledTaskId"].as_str().map(str::to_owned),
                },
            );
        }
        self.sessions = next;
        self.updated_at_ms = now_ms;
        self.last_heartbeat_ms = now_ms;
        self.snapshot_count = self.snapshot_count.saturating_add(1);
    }

    pub fn record_heartbeat(&mut self, now_ms: u64) {
        self.last_heartbeat_ms = now_ms;
    }

    pub fn clear(&mut self) {
        self.sessions.clear();
        self.updated_at_ms = 0;
    }

    pub fn is_fresh(&self, now_ms: u64) -> bool {
        self.updated_at_ms > 0 && now_ms.saturating_sub(self.updated_at_ms) <= LIVE_TTL_MS
    }

    pub fn get(&self, session_id: &str, now_ms: u64) -> Option<LiveSessionState> {
        if !self.is_fresh(now_ms) {
            return None;
        }
        self.sessions.get(session_id).cloned()
    }

    pub fn metrics(&self, now_ms: u64) -> Value {
        let fresh = self.is_fresh(now_ms);
        let (count, running, background) = if fresh {
            let mut run = 0usize;
            let mut bg = 0usize;
            for s in self.sessions.values() {
                if s.is_busy() {
                    run += 1;
                }
                if s.has_background() {
                    bg += 1;
                }
            }
            (self.sessions.len(), run, bg)
        } else {
            (0, 0, 0)
        };
        json!({
            "snapshotFresh": fresh,
            "liveSessionCount": count,
            "liveRunningCount": running,
            "liveBackgroundCount": background,
            "lastHeartbeatMs": (self.last_heartbeat_ms > 0).then_some(self.last_heartbeat_ms),
            "snapshotCount": self.snapshot_count,
        })
    }
}
