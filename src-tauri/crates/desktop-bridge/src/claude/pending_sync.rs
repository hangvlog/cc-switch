//! Durable deferred desktop adoption, permission restoration, and sidebar section
//! sync for phone-created Claude sessions on macOS.
//!
//! When the Mac screen is locked or Claude Desktop's window is inaccessible,
//! phone-created sessions run immediately via the official CLI in the user's
//! configured permission mode instead of failing. Once the Mac unlocks and the
//! session is idle (so two writers never race), the reconciler adopts the
//! session into Claude Desktop, restores Bypass permissions, and moves it into
//! the requested sidebar section while preserving the user's active window.
use super::{index, native_approval, runner, ClaudeEvents, Paths};
use rusqlite::{params, Connection};
use serde_json::json;
use std::{
    collections::HashMap,
    fs,
    os::unix::fs::OpenOptionsExt,
    sync::{Arc, Condvar, Mutex},
    time::{Duration, Instant},
};

const MAX_ATTEMPTS: i64 = 20;
const MAX_AGE_SECS: i64 = 14 * 24 * 3600;
const MISSING_TRANSCRIPT_GRACE_SECS: i64 = 600;

#[derive(Clone, Debug)]
pub(super) struct PendingEntry {
    pub session: String,
    pub cwd: String,
    pub title: String,
    pub group_id: Option<String>,
    pub group_name: Option<String>,
    pub needs_bypass: bool,
    pub created_at: i64,
    pub attempts: i64,
    pub last_attempt_at: i64,
}

#[derive(Default)]
struct WakeState {
    notified: bool,
    has_pending: bool,
}

#[derive(Default)]
pub(super) struct WakeSignal {
    state: Mutex<WakeState>,
    cv: Condvar,
}

impl WakeSignal {
    pub fn seed(&self, pending: bool) {
        if let Ok(mut guard) = self.state.lock() {
            guard.has_pending = pending;
            if pending {
                guard.notified = true;
                self.cv.notify_all();
            }
        }
    }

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

    fn wait_next(&self, poll: Duration) {
        let Ok(mut guard) = self.state.lock() else { std::thread::sleep(poll); return; };
        if guard.notified {
            guard.notified = false;
            return;
        }
        if !guard.has_pending {
            while !guard.notified && !guard.has_pending {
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

fn now_secs() -> i64 {
    (crate::now_ms() / 1000) as i64
}

fn open_db(paths: &Paths, create: bool) -> Result<Option<Connection>, String> {
    let file = native_approval::database(paths);
    if !create && !file.is_file() {
        return Ok(None);
    }
    if create {
        if let Some(parent) = file.parent() {
            fs::create_dir_all(parent).map_err(|_| "无法创建账户目录")?;
        }
        fs::OpenOptions::new().write(true).create(true).truncate(false).mode(0o600).open(&file)
            .map_err(|_| "无法创建同步状态库")?;
    }
    let db = Connection::open(&file).map_err(|_| "无法打开同步状态库")?;
    db.busy_timeout(Duration::from_secs(2)).map_err(|_| "同步状态库繁忙")?;
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS pending_sync(
            session TEXT PRIMARY KEY, cwd TEXT NOT NULL, title TEXT NOT NULL,
            group_id TEXT, group_name TEXT, needs_bypass INTEGER NOT NULL DEFAULT 0,
            created_at INTEGER NOT NULL, attempts INTEGER NOT NULL DEFAULT 0, last_attempt_at INTEGER NOT NULL DEFAULT 0
        );",
    )
    .map_err(|_| "无法初始化同步队列")?;
    Ok(Some(db))
}

pub(super) fn enqueue(
    paths: &Paths,
    sid: &str,
    cwd: &str,
    title: &str,
    group_id: Option<&str>,
    group_name: Option<&str>,
    needs_bypass: bool,
) -> Result<(), String> {
    let Some(db) = open_db(paths, true)? else {
        return Ok(());
    };
    let now = now_secs();
    db.execute(
        "INSERT INTO pending_sync(session,cwd,title,group_id,group_name,needs_bypass,created_at,attempts,last_attempt_at)
         VALUES(?1,?2,?3,?4,?5,?6,?7,0,0)
         ON CONFLICT(session) DO UPDATE SET
            cwd=excluded.cwd,
            title=CASE WHEN excluded.title != '' THEN excluded.title ELSE pending_sync.title END,
            group_id=COALESCE(excluded.group_id, pending_sync.group_id),
            group_name=COALESCE(excluded.group_name, pending_sync.group_name),
            needs_bypass=MAX(pending_sync.needs_bypass, excluded.needs_bypass),
            attempts=0,
            last_attempt_at=0",
        params![sid, cwd, title, group_id, group_name, i64::from(needs_bypass), now],
    )
    .map_err(|_| "无法登记后台同步任务")?;
    Ok(())
}

pub(super) fn remove(paths: &Paths, sid: &str) {
    if let Ok(Some(db)) = open_db(paths, false) {
        let _ = db.execute("DELETE FROM pending_sync WHERE session=?1", [sid]);
    }
}

pub(super) fn has_any(paths: &Paths) -> bool {
    let Ok(Some(db)) = open_db(paths, false) else {
        return false;
    };
    db.query_row("SELECT EXISTS(SELECT 1 FROM pending_sync)", [], |r| r.get::<_, bool>(0))
        .unwrap_or(false)
}

/// Overlay target `groupId` for sessions whose desktop sidebar move is still queued
/// (for example while the Mac is locked) so mobile keeps showing them in the chosen section.
pub(super) fn group_overlays(paths: &Paths) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let Ok(Some(db)) = open_db(paths, false) else {
        return map;
    };
    let Ok(mut stmt) = db.prepare("SELECT session, group_id FROM pending_sync WHERE group_id IS NOT NULL AND group_id != ''") else {
        return map;
    };
    if let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))) {
        for (sid, gid) in rows.flatten() {
            map.insert(format!("local_{sid}"), gid.clone());
            map.insert(format!("cli:{sid}"), gid);
        }
    }
    map
}

fn backoff_secs(attempts: i64) -> i64 {
    match attempts {
        0 => 0,
        1 => 5,
        2 => 15,
        3 => 30,
        4 => 60,
        _ => 120,
    }
}

fn list_all(paths: &Paths) -> Vec<PendingEntry> {
    let Ok(Some(db)) = open_db(paths, false) else {
        return Vec::new();
    };
    let Ok(mut stmt) = db.prepare(
        "SELECT session,cwd,title,group_id,group_name,needs_bypass,created_at,attempts,last_attempt_at
         FROM pending_sync ORDER BY created_at ASC",
    ) else {
        return Vec::new();
    };
    stmt.query_map([], |r| {
        Ok(PendingEntry {
            session: r.get(0)?,
            cwd: r.get(1)?,
            title: r.get(2)?,
            group_id: r.get(3)?,
            group_name: r.get(4)?,
            needs_bypass: r.get::<_, i64>(5)? != 0,
            created_at: r.get(6)?,
            attempts: r.get(7)?,
            last_attempt_at: r.get(8)?,
        })
    })
    .into_iter()
    .flatten()
    .flatten()
    .collect()
}

fn mark_attempt(paths: &Paths, sid: &str, now: i64) {
    if let Ok(Some(db)) = open_db(paths, false) {
        let _ = db.execute(
            "UPDATE pending_sync SET attempts=attempts+1, last_attempt_at=?2 WHERE session=?1",
            params![sid, now],
        );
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
    ui_ready: &super::UiReady,
) -> bool {
    let entries = list_all(paths);
    if entries.is_empty() {
        return false;
    }
    let now = now_secs();
    let mut remaining = false;
    for entry in entries {
        if entry.attempts >= MAX_ATTEMPTS || now.saturating_sub(entry.created_at) > MAX_AGE_SECS {
            remove(paths, &entry.session);
            continue;
        }
        if now.saturating_sub(entry.last_attempt_at) < backoff_secs(entry.attempts) {
            remaining = true;
            continue;
        }
        if turns.running(&entry.session).is_some() {
            remaining = true;
            continue;
        }
        if index::find_transcript(paths, &entry.session, &entry.cwd).is_none() {
            if now.saturating_sub(entry.created_at) > MISSING_TRANSCRIPT_GRACE_SECS {
                remove(paths, &entry.session);
            } else {
                remaining = true;
            }
            continue;
        }
        let imported = match index::imported_session(paths, &entry.session) {
            Ok(s) => s,
            Err(_) => {
                remaining = true;
                continue;
            }
        };
        if imported.as_ref().is_some_and(|s| s.archived) {
            remove(paths, &entry.session);
            continue;
        }
        let local_id = format!("local_{}", entry.session);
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
            remove(paths, &entry.session);
            continue;
        }
        if !ui_ready() {
            // Keep attempts untouched while Mac is locked or Claude UI is hidden.
            return true;
        }
        let Ok(_guard) = create_lock.lock() else {
            remaining = true;
            continue;
        };
        if turns.running(&entry.session).is_some() {
            remaining = true;
            continue;
        }
        #[cfg(target_os = "macos")]
        let mut ui_guard = super::native_mode::UiGuard::capture();
        let mut opened_here = false;
        let mut session = match index::imported_session(paths, &entry.session) {
            Ok(s) => s,
            Err(_) => {
                remaining = true;
                continue;
            }
        };
        if session.is_none() {
            if adopter(&entry.session).is_err() {
                mark_attempt(paths, &entry.session, now);
                remaining = true;
                continue;
            }
            opened_here = true;
            #[cfg(target_os = "macos")]
            ui_guard.mark_navigated(local_id.clone());
            let deadline = Instant::now() + Duration::from_secs(8);
            while Instant::now() < deadline {
                if let Ok(Some(found)) = index::imported_session(paths, &entry.session) {
                    session = Some(found);
                    break;
                }
                std::thread::sleep(Duration::from_millis(150));
            }
        }
        let Some(session) = session else {
            mark_attempt(paths, &entry.session, now);
            remaining = true;
            continue;
        };
        if session.archived {
            remove(paths, &entry.session);
            continue;
        }
        let mut all_ok = true;
        #[cfg(target_os = "macos")]
        {
            if entry.needs_bypass && session.permission_mode.as_deref() != Some("bypassPermissions") {
                if super::native_mode::ensure_in_place(paths, &session, opened_here).is_err() {
                    all_ok = false;
                }
            }
            if let (Some(gid), Some(gname)) = (entry.group_id.as_deref(), entry.group_name.as_deref()) {
                if !gname.is_empty() && !super::native_mode::assigned_to(paths, &session.id, gid) {
                    if super::native_mode::assign_section(paths, &session, gid, gname, &entry.title, opened_here).is_err() {
                        all_ok = false;
                    }
                }
            }
            ui_guard.restore();
        }
        if all_ok {
            remove(paths, &entry.session);
            events.push(json!({
                "method": "claude/event",
                "params": {
                    "threadId": local_id,
                    "cliSessionId": entry.session,
                    "groupId": entry.group_id,
                    "kind": "desktopImport",
                    "accepted": true
                }
            }));
        } else {
            mark_attempt(paths, &entry.session, now);
            remaining = true;
        }
    }
    remaining
}

pub(super) fn spawn_reconciler(
    paths: Paths,
    turns: runner::Turns,
    events: ClaudeEvents,
    create_lock: Arc<Mutex<()>>,
    adopter: super::Adopter,
    ui_ready: super::UiReady,
    wake: Arc<WakeSignal>,
) {
    wake.seed(has_any(&paths));
    std::thread::spawn(move || loop {
        wake.wait_next(Duration::from_secs(3));
        let more = reconcile_pass(&paths, &turns, &events, &create_lock, &adopter, &ui_ready);
        wake.finish_pass(more);
    });
}
