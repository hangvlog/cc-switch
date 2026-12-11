//! Durable deferred desktop adoption, permission restoration, and sidebar section
//! sync for phone-created Claude sessions on macOS.
//!
//! When the Mac screen is locked or Claude Desktop's window is inaccessible,
//! phone-created sessions run immediately via the official CLI in the user's
//! configured permission mode instead of failing. Once the Mac unlocks and the
//! session is idle (so two writers never race), the reconciler adopts the
//! session into Claude Desktop, restores Bypass permissions, and moves it into
//! the requested sidebar section while preserving the user's active window.
use super::{index, native_approval, page_bridge::PageBridge, runner, ClaudeEvents, Paths};
use serde_json::json;
use std::{
    sync::{Arc, Condvar, Mutex},
    time::{Duration, Instant},
};

mod recovery;
mod store;
use store::{backoff_secs, list_all, mark_attempt, now_secs, open_db, remove, upsert};
pub(super) use store::{enqueue, group_overlays};
#[cfg(test)]
pub(super) use store::has_any;
pub(super) use recovery::{stage_headless, finish_headless, headless_request, registry_entries};
#[cfg(test)]
pub(super) use recovery::recover_registry;

#[derive(Clone, Debug)]
pub(super) struct PendingEntry {
    pub session: String,
    pub cwd: String,
    pub title: String,
    pub group_id: Option<String>,
    pub group_name: Option<String>,
    pub needs_bypass: bool,
    pub attempts: i64,
    pub last_attempt_at: i64,
}

#[derive(Default)]
struct WakeState {
    notified: bool,
    has_pending: bool,
    stopped: bool,
}

#[derive(Default)]
pub(super) struct WakeSignal {
    state: Mutex<WakeState>,
    cv: Condvar,
}

impl WakeSignal {
    pub fn notify(&self) {
        if let Ok(mut guard) = self.state.lock() {
            guard.has_pending = true;
            guard.notified = true;
            self.cv.notify_all();
        }
    }

    pub fn finish_pass(&self, has_more: bool) {
        if let Ok(mut guard) = self.state.lock() {
            if has_more {
                guard.has_pending = true;
            } else if !guard.notified {
                // Keep pending armed if a concurrent notify() arrived while the pass was finishing.
                guard.has_pending = false;
            }
        }
    }

    #[cfg(test)]
    pub(super) fn is_pending(&self) -> bool {
        self.state.lock().map(|g| g.has_pending).unwrap_or(false)
    }

    pub fn stop(&self) {
        if let Ok(mut guard) = self.state.lock() {
            guard.stopped = true;
            self.cv.notify_all();
        }
    }

    fn stopped(&self) -> bool {
        self.state.lock().map_or(true, |g| g.stopped)
    }

    fn wait_next(&self, poll: Duration) {
        let Ok(mut guard) = self.state.lock() else { std::thread::sleep(poll); return; };
        if guard.stopped { return; }
        if guard.notified {
            guard.notified = false;
            return;
        }
        if !guard.has_pending {
            while !guard.notified && !guard.has_pending && !guard.stopped {
                guard = match self.cv.wait(guard) { Ok(g) => g, Err(_) => return };
            }
            guard.notified = false;
            return;
        }
        if let Ok((mut g, _)) = self.cv.wait_timeout(guard, poll) {
            g.notified = false;
        }
    }
}

/// Process all currently due pending sync entries once. Returns `true` when more
/// pending rows remain (waiting for turn completion, unlock, or retry backoff).
pub(super) fn reconcile_pass(
    paths: &Paths,
    turns: &runner::Turns,
    events: &ClaudeEvents,
    create_lock: &Mutex<()>,
    adopter: &super::Adopter,
    ui_ready: &dyn Fn() -> bool,
    page_bridge: &PageBridge,
) -> bool {
    let Ok(entries) = list_all(paths) else { return true };
    if entries.is_empty() {
        return false;
    }
    let now = now_secs();
    let mut remaining = false;
    for entry in entries {
        if now.saturating_sub(entry.last_attempt_at) < backoff_secs(entry.attempts) {
            remaining = true;
            continue;
        }
        // Serialise state checks and adoption with local create/resume actions. A
        // concurrent start may have happened while this pass was reading SQLite.
        let Ok(_guard) = create_lock.lock() else { return true };
        if turns.running(&entry.session).is_some() {
            remaining = true;
            continue;
        }
        let imported = match index::imported_session(paths, &entry.session) {
            Ok(s) => s,
            Err(_) => {
                remaining = true;
                continue;
            }
        };
        if imported.as_ref().is_some_and(|s| s.cwd != entry.cwd) {
            mark_attempt(paths, &entry.session, now);
            remaining = true;
            continue;
        }
        if imported.as_ref().is_some_and(|s| s.archived) {
            remaining |= !remove(paths, &entry.session);
            continue;
        }
        let local_id = imported.as_ref().map(|s| s.id.clone()).unwrap_or_else(|| format!("local_{}", entry.session));
        let need_import = imported.is_none();
        #[cfg(target_os = "macos")]
        let need_bypass = entry.needs_bypass
            && imported.as_ref().is_none_or(|s| s.permission_mode.as_deref() != Some("bypassPermissions"));
        #[cfg(not(target_os = "macos"))]
        let need_bypass = false;
        #[cfg(target_os = "macos")]
        let need_group = entry.group_id.as_deref().is_some_and(|gid| {
            entry.group_name.as_deref().is_some_and(|n| !n.is_empty())
                && !super::native_mode::assigned_to(paths, &local_id, gid)
        });
        #[cfg(not(target_os = "macos"))]
        let need_group = false;

        if !need_import && !need_bypass && !need_group {
            if remove(paths, &entry.session) {
                imported_event(events, &local_id, &entry);
            } else { remaining = true; }
            continue;
        }
        if index::find_transcript(paths, &entry.session, &entry.cwd).is_none() {
            mark_attempt(paths, &entry.session, now);
            remaining = true;
            continue;
        }
        // A service restart loses the in-memory turn map. A live external CLI
        // still owns the transcript until it exits.
        match index::creation_writer(paths, &entry.session) {
            Ok(None) => (),
            Ok(Some(w)) if !need_import && w.host.as_deref() == Some(local_id.as_str()) && w.status == "idle" => (),
            _ => { remaining = true; continue; }
        }
        let bridge_ready = page_bridge.is_connected();
        if !bridge_ready && !ui_ready() {
            return true;
        }
        #[cfg(target_os = "macos")]
        let mut ui_guard: Option<super::native_mode::UiGuard> = None;
        let mut opened_here = false;
        let mut session = imported;
        if session.is_none() {
            if bridge_ready && page_bridge.resume_cli_session(&entry.session).is_ok() {
                let deadline = Instant::now() + Duration::from_secs(8);
                while Instant::now() < deadline {
                    if let Ok(Some(found)) = index::imported_session(paths, &entry.session) {
                        session = Some(found);
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(150));
                }
            }
            if session.is_none() {
                if !ui_ready() {
                    return true;
                }
                #[cfg(target_os = "macos")]
                {
                    let guard = super::native_mode::UiGuard::capture();
                    if !guard.can_navigate() { return true; }
                    ui_guard = Some(guard);
                }
                if adopter(&entry.session).is_err() {
                    mark_attempt(paths, &entry.session, now);
                    remaining = true;
                    continue;
                }
                opened_here = true;
                #[cfg(target_os = "macos")]
                if let Some(guard) = ui_guard.as_mut() {
                    guard.mark_navigated(local_id.clone());
                }
                let deadline = Instant::now() + Duration::from_secs(8);
                while Instant::now() < deadline {
                    if let Ok(Some(found)) = index::imported_session(paths, &entry.session) {
                        session = Some(found);
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(150));
                }
            }
        }
        let Some(session) = session else {
            mark_attempt(paths, &entry.session, now);
            remaining = true;
            continue;
        };
        if session.cwd != entry.cwd {
            mark_attempt(paths, &entry.session, now);
            remaining = true;
            continue;
        }
        if session.archived {
            remaining |= !remove(paths, &entry.session);
            continue;
        }
        let mut all_ok = true;
        #[cfg(target_os = "macos")]
        {
            if entry.needs_bypass && session.permission_mode.as_deref() != Some("bypassPermissions") {
                if super::native_mode::ensure_in_place(paths, page_bridge, &session, opened_here).is_err() {
                    all_ok = false;
                }
            }
            if let (Some(gid), Some(gname)) = (entry.group_id.as_deref(), entry.group_name.as_deref()) {
                if !gname.is_empty() && !super::native_mode::assigned_to(paths, &session.id, gid) {
                    if super::native_mode::assign_section(paths, page_bridge, &session, gid, &entry.title, opened_here).is_err() {
                        all_ok = false;
                    }
                }
            }
            if let Some(mut guard) = ui_guard {
                guard.restore();
            }
        }
        if all_ok {
            if remove(paths, &entry.session) {
                imported_event(events, &session.id, &entry);
            } else { remaining = true; }
        } else {
            mark_attempt(paths, &entry.session, now);
            remaining = true;
        }
    }
    remaining
}

fn imported_event(events: &ClaudeEvents, id: &str, entry: &PendingEntry) {
    events.push(json!({"method":"claude/event","params":{"threadId":id,"cliSessionId":entry.session,
        "groupId":entry.group_id,"kind":"desktopImport","accepted":true}}));
}

pub(super) fn spawn_reconciler(
    paths: Paths,
    turns: runner::Turns,
    events: ClaudeEvents,
    create_lock: Arc<Mutex<()>>,
    adopter: super::Adopter,
    ui_ready: super::UiReady,
    wake: Arc<WakeSignal>,
    page_bridge: PageBridge,
) {
    std::thread::spawn(move || {
        let mut recover = true;
        while !wake.stopped() {
            if recover {
                if let Ok(_guard) = create_lock.lock() {
                    recover = recovery::recover_registry(&paths).is_err();
                }
            }
            let more = reconcile_pass(
                &paths,
                &turns,
                &events,
                &create_lock,
                &adopter,
                &|| !wake.stopped() && ui_ready(),
                &page_bridge,
            );
            wake.finish_pass(more || recover);
            wake.wait_next(Duration::from_secs(3));
        }
    });
}
