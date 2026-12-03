//! Event pump is independent of RPC dispatch and never holds the bridge mutex.
use clawkit_desktop_bridge::native::Capabilities;
use serde_json::{json, Value};
use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, Notify};

const SETTLE_AFTER_INIT: Duration = Duration::from_millis(350);
const DOWNGRADE_DEBOUNCE: Duration = Duration::from_millis(2500);
const REHANDSHAKE_COOLDOWN: Duration = Duration::from_secs(3);

/// Tracks the capabilities advertised to mobile on the active relay session so
/// desktop can trigger a make-before-break re-handshake when Codex's native
/// engine later becomes ready (or leaves after a sustained outage).
#[derive(Default)]
pub struct CapabilityTracker {
    session_gen: u64,
    announced: Option<Capabilities>,
    announced_at: Option<Instant>,
    diverged: bool,
    downgrade_since: Option<Instant>,
    last_rehandshake: Option<Instant>,
}

impl CapabilityTracker {
    pub fn generation(&self) -> u64 {
        self.session_gen
    }

    pub fn record_announced(&mut self, generation: u64, caps: Capabilities, now: Instant) {
        if generation != self.session_gen {
            return;
        }
        match self.announced {
            None => {
                self.announced = Some(caps);
                self.announced_at = Some(now);
            }
            Some(prev) if prev != caps => {
                self.diverged = true;
                self.announced_at = Some(now);
            }
            Some(_) => {}
        }
    }

    pub fn reset_session(&mut self) {
        self.session_gen = self.session_gen.wrapping_add(1);
        self.announced = None;
        self.announced_at = None;
        self.diverged = false;
        self.downgrade_since = None;
    }

    /// Returns whether the pump needs an explicit `clawkit/status` probe when
    /// `read_events` succeeded. Steady-state fully-ready sessions skip probing.
    pub fn needs_probe_on_event_ok(&self) -> bool {
        let Some(announced) = self.announced else {
            return false;
        };
        self.diverged || !announced.ready || !announced.event_ready || !announced.fork_ready
    }

    pub fn clear_downgrade(&mut self) {
        self.downgrade_since = None;
    }

    pub fn evaluate(&mut self, current: Capabilities, now: Instant) -> bool {
        let (Some(announced), Some(announced_at)) = (self.announced, self.announced_at) else {
            self.downgrade_since = None;
            return false;
        };
        if now.saturating_duration_since(announced_at) < SETTLE_AFTER_INIT {
            return false;
        }
        if self
            .last_rehandshake
            .is_some_and(|t| now.saturating_duration_since(t) < REHANDSHAKE_COOLDOWN)
        {
            return false;
        }
        let upgraded = (!announced.ready && current.ready)
            || (!announced.event_ready && current.event_ready)
            || (!announced.fork_ready && current.fork_ready);
        if self.diverged || upgraded {
            self.trigger(now);
            return true;
        }
        if current != announced {
            let since = *self.downgrade_since.get_or_insert(now);
            if now.saturating_duration_since(since) >= DOWNGRADE_DEBOUNCE {
                self.trigger(now);
                return true;
            }
            return false;
        }
        self.downgrade_since = None;
        false
    }

    fn trigger(&mut self, now: Instant) {
        self.session_gen = self.session_gen.wrapping_add(1);
        self.announced = None;
        self.announced_at = None;
        self.diverged = false;
        self.downgrade_since = None;
        self.last_rehandshake = Some(now);
    }
}

pub fn capabilities_from_initialize(response: &Value) -> Option<Capabilities> {
    let clawkit = response.get("result")?.get("clawkit")?;
    Some(Capabilities {
        ready: clawkit["newThread"] == true,
        event_ready: clawkit["eventStream"] == true,
        fork_ready: clawkit["threadFork"] == true,
    })
}

pub async fn pump(
    owner: clawkit_desktop_bridge::owner_stream::OwnerStreams,
    claude: clawkit_desktop_bridge::claude::ClaudeEvents,
    home: PathBuf,
    storage: PathBuf,
    output: mpsc::Sender<Value>,
    tracker: Arc<Mutex<CapabilityTracker>>,
    rehandshake: Arc<Notify>,
) {
    let mut cursor = json!({});
    loop {
        let mut had_local_events = false;
        for event in owner.drain().into_iter().chain(claude.drain()) {
            had_local_events = true;
            if output.send(event).await.is_err() {
                return;
            }
        }
        let probe_on_ok = tracker
            .lock()
            .is_ok_and(|guard| guard.needs_probe_on_event_ok());
        let has_announced = tracker.lock().is_ok_and(|guard| guard.announced.is_some());
        let home_for_tick = home.clone();
        let params = cursor.clone();
        let storage_for_tick = storage.clone();
        let result = tauri::async_runtime::spawn_blocking(move || {
            match clawkit_desktop_bridge::native::read_events(&home_for_tick, params) {
                Ok(mut batch) => {
                    clawkit_desktop_bridge::native::project_event_outputs(&mut batch, &storage_for_tick)?;
                    let probed = probe_on_ok.then(|| {
                        clawkit_desktop_bridge::native::capabilities(&home_for_tick)
                    });
                    Ok::<_, String>((Some(batch), probed))
                }
                Err(_) => {
                    let probed = has_announced.then(|| {
                        clawkit_desktop_bridge::native::capabilities(&home_for_tick)
                    });
                    Ok((None, probed))
                }
            }
        })
        .await;

        let mut engine_ok = false;
        if let Ok(Ok((maybe_batch, maybe_caps))) = result {
            if let Some(batch) = maybe_batch {
                engine_ok = true;
                if let Some(caps) = maybe_caps {
                    if tracker
                        .lock()
                        .is_ok_and(|mut guard| guard.evaluate(caps, Instant::now()))
                    {
                        rehandshake.notify_one();
                        return;
                    }
                } else if let Ok(mut guard) = tracker.lock() {
                    guard.clear_downgrade();
                }
                cursor = json!({"engineInstanceId":batch["engineInstanceId"],"afterSeq":batch["cursor"]});
                if batch["resetRequired"] == true
                    || batch["events"].as_array().is_some_and(|v| !v.is_empty())
                {
                    if output
                        .send(json!({"method":"desktop/events","params":batch}))
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
            } else {
                cursor = json!({});
                if let Some(caps) = maybe_caps {
                    if tracker
                        .lock()
                        .is_ok_and(|mut guard| guard.evaluate(caps, Instant::now()))
                    {
                        rehandshake.notify_one();
                        return;
                    }
                }
            }
        } else {
            cursor = json!({});
        }
        if output.is_closed() {
            return;
        }
        let sleep_ms = if engine_ok || had_local_events { 150 } else { 500 };
        tokio::time::sleep(Duration::from_millis(sleep_ms)).await;
    }
}

/// Chunk large snapshots below the relay's frame limit without cutting UTF-8 codepoints.
pub fn frames(value: Value) -> Vec<String> {
    let raw = value.to_string();
    if raw.len() <= 64 * 1024 {
        return vec![json!({"type":"relay.data","payload":raw}).to_string()];
    }
    let id = uuid::Uuid::new_v4().to_string();
    let mut chunks = Vec::new();
    let mut start = 0;
    while start < raw.len() {
        let mut end = (start + 64 * 1024).min(raw.len());
        while !raw.is_char_boundary(end) {
            end -= 1;
        }
        chunks.push(&raw[start..end]);
        start = end;
    }
    let total = chunks.len();
    chunks
        .into_iter()
        .enumerate()
        .map(|(index, chunk)| {
            json!({"type":"relay.data","payload":
                json!({"method":"desktop/segment","params":{"id":id,"index":index,"total":total,"chunk":chunk}}).to_string()})
            .to_string()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ready_caps() -> Capabilities {
        Capabilities {
            ready: true,
            event_ready: true,
            fork_ready: true,
        }
    }

    #[test]
    fn upgrade_triggers_after_settle_and_respects_cooldown() {
        let mut tracker = CapabilityTracker::default();
        let t0 = Instant::now();
        let gen = tracker.generation();
        tracker.record_announced(gen, Capabilities::default(), t0);

        // Before settle window: wait so mobile finishes connectUrl().
        assert!(!tracker.evaluate(ready_caps(), t0 + Duration::from_millis(100)));
        // After settle window: upgrade fires immediately.
        assert!(tracker.evaluate(ready_caps(), t0 + SETTLE_AFTER_INIT));
        // Announced state cleared; cannot re-fire until mobile re-initializes.
        assert!(!tracker.evaluate(ready_caps(), t0 + Duration::from_secs(1)));

        // Even if mobile immediately re-initializes and capabilities flip again,
        // cooldown bounds re-handshake frequency.
        let gen2 = tracker.generation();
        tracker.record_announced(gen2, Capabilities::default(), t0 + Duration::from_secs(1));
        assert!(!tracker.evaluate(ready_caps(), t0 + Duration::from_secs(2)));
        assert!(tracker.evaluate(ready_caps(), t0 + SETTLE_AFTER_INIT + REHANDSHAKE_COOLDOWN));
    }

    #[test]
    fn downgrade_debounces_brief_restart_and_fires_on_sustained_loss() {
        let mut tracker = CapabilityTracker::default();
        let t0 = Instant::now();
        let gen = tracker.generation();
        tracker.record_announced(gen, ready_caps(), t0);
        assert!(!tracker.needs_probe_on_event_ok());

        let t1 = t0 + Duration::from_secs(1);
        assert!(!tracker.evaluate(Capabilities::default(), t1));
        assert!(!tracker.evaluate(Capabilities::default(), t1 + Duration::from_secs(2)));
        // Brief recovery resets downgrade timer.
        assert!(!tracker.evaluate(ready_caps(), t1 + Duration::from_millis(2200)));
        let t2 = t1 + Duration::from_secs(3);
        assert!(!tracker.evaluate(Capabilities::default(), t2));
        assert!(tracker.evaluate(Capabilities::default(), t2 + DOWNGRADE_DEBOUNCE));
    }

    #[test]
    fn diverged_clients_on_same_session_trigger_rehandshake_and_ignore_stale_gen() {
        let mut tracker = CapabilityTracker::default();
        let t0 = Instant::now();
        let gen = tracker.generation();
        tracker.record_announced(gen, Capabilities::default(), t0);
        // Second mobile client connects just after Codex boots on the same desktop socket.
        tracker.record_announced(gen, ready_caps(), t0 + Duration::from_millis(50));
        assert!(tracker.needs_probe_on_event_ok());
        assert!(tracker.evaluate(ready_caps(), t0 + Duration::from_millis(50) + SETTLE_AFTER_INIT));

        // Late initialize completion from the previous socket generation is ignored.
        tracker.record_announced(gen, Capabilities::default(), t0 + Duration::from_secs(5));
        assert!(!tracker.evaluate(ready_caps(), t0 + Duration::from_secs(10)));
    }
}
