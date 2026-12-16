//! Deferred post-turn adoption of phone-created Claude CLI sessions into a
//! running Claude Desktop instance via its official `claude://resume` deep link,
//! plus standalone macOS Accessibility sidebar section placement.
//!
//! Design invariants:
//! - Headless Turn 1 never blocks on Claude Desktop.
//! - Deferred gating prevents mid-work black flashes / forced route jumps while
//!   the user is actively viewing Claude Desktop (requires >= 45s idle when
//!   Claude is frontmost, >= 15s idle when another app is frontmost).
//! - On macOS, when Accessibility permission is granted and the session targets
//!   a manual sidebar section (e.g. `Chat专项`), moves the newly imported row
//!   from Recents into that section via standalone `sidebar_mover.m` without
//!   DevTools injection, fake MCP servers, or hooks.
#[path = "adopt_platform.rs"]
mod platform;

use super::{
    index::{self, Paths},
    runner::Turns,
    sidebar, store,
};
use platform::{FrontState, MoveStatus, OsPlatform, Platform};
use std::{
    sync::{Arc, Condvar, Mutex},
    time::{Duration, Instant},
};

const CLAUDE_FRONT_IDLE_SECS: f64 = 45.0;
const OTHER_APP_IDLE_SECS: f64 = 15.0;
const CONFIRM_TIMEOUT: Duration = Duration::from_secs(6);
const CONFIRM_POLL: Duration = Duration::from_millis(100);
const GROUP_CONFIRM_TIMEOUT: Duration = Duration::from_secs(3);
const SIDEBAR_SETTLE: Duration = Duration::from_millis(350);
const MISSING_TRANSCRIPT_GIVEUP_MS: u64 = 10 * 60 * 1000;

pub fn resume_url(cli_id: &str) -> Option<String> {
    index::is_uuid(cli_id).then(|| format!("claude://resume?session={cli_id}"))
}

#[derive(Clone, Default)]
pub struct Adopter {
    signal: Option<Arc<(Mutex<bool>, Condvar)>>,
}

impl Adopter {
    pub fn disabled() -> Self {
        Self { signal: None }
    }

    pub fn start(paths: Paths, turns: Turns) -> Self {
        let signal = Arc::new((Mutex::new(true), Condvar::new()));
        let worker_signal = signal.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(2));
            let platform = OsPlatform;
            loop {
                let outcome = sync_once(
                    &paths,
                    &turns,
                    &platform,
                    CONFIRM_TIMEOUT,
                    GROUP_CONFIRM_TIMEOUT,
                    CONFIRM_POLL,
                    SIDEBAR_SETTLE,
                );
                let Ok(mut dirty) = worker_signal.0.lock() else { return };
                if *dirty {
                    *dirty = false;
                    continue;
                }
                if outcome.pending_remaining {
                    let (mut guard, _) = worker_signal
                        .1
                        .wait_timeout(dirty, outcome.wait_hint)
                        .unwrap_or_else(|e| e.into_inner());
                    *guard = false;
                } else {
                    let mut guard = worker_signal
                        .1
                        .wait(dirty)
                        .unwrap_or_else(|e| e.into_inner());
                    *guard = false;
                }
            }
        });
        Self { signal: Some(signal) }
    }

    pub fn notify(&self) {
        if let Some(signal) = &self.signal {
            if let Ok(mut dirty) = signal.0.lock() {
                *dirty = true;
                signal.1.notify_one();
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct SyncOutcome {
    pending_remaining: bool,
    wait_hint: Duration,
}

fn assigned_to(paths: &Paths, local_id: &str, group_id: &str) -> bool {
    sidebar::read(paths.app_data.as_deref())
        .assignments
        .get(local_id)
        .map(String::as_str)
        == Some(group_id)
}

fn confirm_group_assignment(
    paths: &Paths,
    local_id: &str,
    group_id: &str,
    timeout: Duration,
    poll: Duration,
) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if assigned_to(paths, local_id, group_id) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(poll);
    }
}

#[allow(clippy::too_many_arguments)]
fn try_move_group(
    paths: &Paths,
    platform: &dyn Platform,
    cli_id: &str,
    fallback_title: &str,
    group_id: &str,
    section_name: &str,
    allow_any_code_page: bool,
    group_timeout: Duration,
    poll: Duration,
) -> (bool, Duration) {
    let local_id = format!("local_{cli_id}");
    if assigned_to(paths, &local_id, group_id) {
        store::mark_group_synced(paths, cli_id);
        return (false, Duration::from_secs(15));
    }
    let title = index::desktop_record_title(paths, cli_id)
        .unwrap_or_else(|| fallback_title.to_string());
    match platform.move_to_section(&local_id, &title, section_name, allow_any_code_page) {
        MoveStatus::Moved => {
            if confirm_group_assignment(paths, &local_id, group_id, group_timeout, poll) {
                store::mark_group_synced(paths, cli_id);
                (false, Duration::from_secs(15))
            } else {
                store::record_group_attempt(paths, cli_id);
                (true, Duration::from_secs(15))
            }
        }
        MoveStatus::NoPermission => {
            store::mark_group_synced(paths, cli_id);
            (false, Duration::from_secs(15))
        }
        MoveStatus::BusyOrLocked => (true, Duration::from_secs(5)),
        MoveStatus::NotFound => {
            store::record_group_attempt(paths, cli_id);
            (true, Duration::from_secs(15))
        }
    }
}

fn sync_once(
    paths: &Paths,
    turns: &Turns,
    platform: &dyn Platform,
    confirm_timeout: Duration,
    group_timeout: Duration,
    confirm_poll: Duration,
    sidebar_settle: Duration,
) -> SyncOutcome {
    let pending = store::pending_desktop_sync(paths);
    if pending.is_empty() {
        return SyncOutcome {
            pending_remaining: false,
            wait_hint: Duration::from_secs(15),
        };
    }

    let now = crate::now_ms();
    let live = index::live_processes(paths);
    let layout = sidebar::read(paths.app_data.as_deref());
    let mut remaining = false;
    let mut wait_hint = Duration::from_secs(15);

    for (idx, item) in pending.iter().enumerate() {
        let entry = &item.session;
        let cli_id = &entry.cli_session_id;
        let local_id = format!("local_{cli_id}");
        let mut desktop_synced = item.desktop_synced;
        let mut group_synced = item.group_synced;

        if !desktop_synced && index::has_desktop_record(paths, cli_id) {
            store::mark_desktop_synced(paths, cli_id);
            desktop_synced = true;
        }
        let target_group = entry.group_id.as_deref().filter(|g| !g.is_empty()).and_then(|gid| {
            layout.manual_section_name(gid).map(|name| (gid, name))
        });
        if !group_synced {
            match target_group {
                None => {
                    store::mark_group_synced(paths, cli_id);
                    group_synced = true;
                }
                Some((gid, _))
                    if layout.assignments.get(&local_id).map(String::as_str) == Some(gid) =>
                {
                    store::mark_group_synced(paths, cli_id);
                    group_synced = true;
                }
                _ => {}
            }
        }
        if desktop_synced && group_synced {
            continue;
        }
        if now.saturating_sub(entry.created_at) > store::SYNC_TTL_MS {
            if !desktop_synced {
                store::mark_desktop_synced(paths, cli_id);
            }
            if !group_synced {
                store::mark_group_synced(paths, cli_id);
            }
            continue;
        }
        if !desktop_synced && (turns.running(cli_id).is_some() || live.contains_key(cli_id)) {
            remaining = true;
            wait_hint = wait_hint.min(Duration::from_secs(3));
            continue;
        }
        if !desktop_synced && index::find_transcript(paths, cli_id, &entry.cwd).is_none() {
            if now.saturating_sub(entry.created_at) > MISSING_TRANSCRIPT_GIVEUP_MS {
                store::mark_desktop_synced(paths, cli_id);
                store::mark_group_synced(paths, cli_id);
            } else {
                remaining = true;
                wait_hint = wait_hint.min(Duration::from_secs(3));
            }
            continue;
        }
        if !platform.desktop_running() {
            remaining = true;
            wait_hint = wait_hint.min(Duration::from_secs(15));
            break;
        }

        let front = platform.front_state();
        let idle = platform.idle_seconds();

        if !desktop_synced {
            let need_idle = match front {
                FrontState::ScreenLocked => 0.0,
                FrontState::ClaudeFront => CLAUDE_FRONT_IDLE_SECS,
                FrontState::OtherApp(_) | FrontState::Unknown => OTHER_APP_IDLE_SECS,
            };
            if need_idle > 0.0 && idle.is_some_and(|s| s < need_idle) {
                remaining = true;
                wait_hint = wait_hint.min(Duration::from_secs(5));
                break;
            }
            let Some(url) = resume_url(cli_id) else {
                store::mark_desktop_synced(paths, cli_id);
                store::mark_group_synced(paths, cli_id);
                continue;
            };
            if platform.open_resume_url(&url).is_err() {
                store::record_sync_attempt(paths, cli_id);
                remaining = true;
                wait_hint = wait_hint.min(Duration::from_secs(15));
                continue;
            }
            let deadline = Instant::now() + confirm_timeout;
            let mut adopted = false;
            while Instant::now() < deadline {
                if index::has_desktop_record(paths, cli_id) {
                    adopted = true;
                    break;
                }
                std::thread::sleep(confirm_poll);
            }
            if adopted || index::has_desktop_record(paths, cli_id) {
                store::mark_desktop_synced(paths, cli_id);
                if !group_synced {
                    if let Some((gid, section_name)) = target_group {
                        if front != FrontState::ScreenLocked {
                            if !sidebar_settle.is_zero() {
                                std::thread::sleep(sidebar_settle);
                            }
                            let (more, hint) = try_move_group(
                                paths,
                                platform,
                                cli_id,
                                &entry.title,
                                gid,
                                section_name,
                                false,
                                group_timeout,
                                confirm_poll,
                            );
                            if more {
                                remaining = true;
                                wait_hint = wait_hint.min(hint);
                            }
                        } else {
                            remaining = true;
                            wait_hint = wait_hint.min(Duration::from_secs(15));
                        }
                    }
                }
            } else {
                store::record_sync_attempt(paths, cli_id);
                remaining = true;
                wait_hint = wait_hint.min(Duration::from_secs(15));
            }
            if let FrontState::OtherApp(ref prev_app) = front {
                maybe_restore_app(platform, prev_app);
            }
            if idx + 1 < pending.len() {
                std::thread::sleep(Duration::from_millis(300));
            }
            continue;
        }

        // Already adopted (`desktop_synced == true`), only sidebar section move remains.
        if let Some((gid, section_name)) = target_group {
            if front != FrontState::ClaudeFront || idle.is_some_and(|s| s < CLAUDE_FRONT_IDLE_SECS) {
                remaining = true;
                wait_hint = wait_hint.min(Duration::from_secs(10));
                continue;
            }
            let (more, hint) = try_move_group(
                paths,
                platform,
                cli_id,
                &entry.title,
                gid,
                section_name,
                true,
                group_timeout,
                confirm_poll,
            );
            if more {
                remaining = true;
                wait_hint = wait_hint.min(hint);
            }
        }
    }

    SyncOutcome {
        pending_remaining: remaining,
        wait_hint,
    }
}

fn maybe_restore_app(platform: &dyn Platform, app_id: &str) {
    if platform.idle_seconds().is_some_and(|s| s < 0.8) {
        return;
    }
    platform.restore_app(app_id);
}

#[cfg(test)]
#[path = "adopt_tests.rs"]
mod tests;
