//! Post-turn adoption of phone-created Claude CLI sessions into a running
//! Claude Desktop instance via its official `claude://resume?session=<uuid>`
//! deep link.
//!
//! Design invariants:
//! - Headless Turn 1 never waits on Claude Desktop; adoption only runs after
//!   the CLI process exits (`refuseWhileBusy` in Claude Desktop requires no
//!   active writer).
//! - Zero DevTools injection, zero fake MCP servers, zero Accessibility/AX UI
//!   automation, and zero mutation of `claude_desktop_config.json`.
//! - Never force-launches Claude Desktop when the user closed it; defers
//!   adoption while the user is actively typing/clicking on macOS and restores
//!   the previous frontmost app once `local_<uuid>.json` lands on disk.
use super::{
    index::{self, Paths},
    runner::Turns,
    store,
};
use std::{
    process::{Command, Stdio},
    sync::{Arc, Condvar, Mutex},
    time::{Duration, Instant},
};

const CLAUDE_BUNDLE_ID: &str = "com.anthropic.claudefordesktop";
const MIN_IDLE_SECS: f64 = 2.0;
const CONFIRM_TIMEOUT: Duration = Duration::from_secs(6);
const CONFIRM_POLL: Duration = Duration::from_millis(100);
const RESTORE_GRACE: Duration = Duration::from_millis(1200);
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
            // Brief startup delay so daemon initialization and cache warm-up settle first.
            std::thread::sleep(Duration::from_secs(2));
            let platform = OsPlatform;
            loop {
                let outcome = sync_once(&paths, &turns, &platform, CONFIRM_TIMEOUT, CONFIRM_POLL);
                let Ok(mut dirty) = worker_signal.0.lock() else { return };
                if *dirty {
                    *dirty = false;
                    continue;
                }
                if outcome.pending_remaining {
                    let (guard, _) = worker_signal
                        .1
                        .wait_timeout(dirty, outcome.wait_hint)
                        .unwrap_or_else(|e| e.into_inner());
                    let mut g = guard;
                    *g = false;
                } else {
                    let mut g = worker_signal
                        .1
                        .wait(dirty)
                        .unwrap_or_else(|e| e.into_inner());
                    *g = false;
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

trait Platform {
    fn desktop_running(&self) -> bool;
    fn idle_seconds(&self) -> Option<f64>;
    fn frontmost_app(&self) -> Option<String>;
    fn open_resume_url(&self, url: &str) -> Result<(), String>;
    fn restore_app(&self, app_id: &str);
}

struct OsPlatform;

impl Platform for OsPlatform {
    fn desktop_running(&self) -> bool {
        #[cfg(target_os = "macos")]
        {
            Command::new("/usr/bin/lsappinfo")
                .args(["find", &format!("bundleid={CLAUDE_BUNDLE_ID}")])
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .output()
                .ok()
                .is_some_and(|o| o.status.success() && !String::from_utf8_lossy(&o.stdout).trim().is_empty())
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            Command::new("tasklist")
                .args(["/FI", "IMAGENAME eq Claude.exe", "/NH"])
                .creation_flags(CREATE_NO_WINDOW)
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .output()
                .ok()
                .is_some_and(|o| {
                    o.status.success()
                        && String::from_utf8_lossy(&o.stdout)
                            .to_ascii_lowercase()
                            .contains("claude.exe")
                })
        }
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            Command::new("pgrep")
                .args(["-f", "claude-desktop"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success())
        }
    }

    fn idle_seconds(&self) -> Option<f64> {
        #[cfg(target_os = "macos")]
        {
            let output = Command::new("/usr/sbin/ioreg")
                .args(["-c", "IOHIDSystem", "-d", "4"])
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .output()
                .ok()?;
            if !output.status.success() {
                return None;
            }
            parse_hid_idle_seconds(&String::from_utf8_lossy(&output.stdout))
        }
        #[cfg(not(target_os = "macos"))]
        {
            None
        }
    }

    fn frontmost_app(&self) -> Option<String> {
        #[cfg(target_os = "macos")]
        {
            let list = Command::new("/usr/bin/lsappinfo")
                .arg("visibleProcessList")
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .output()
                .ok()?;
            if !list.status.success() {
                return None;
            }
            let first_asn = String::from_utf8_lossy(&list.stdout)
                .split_whitespace()
                .next()?
                .to_string();
            let info = Command::new("/usr/bin/lsappinfo")
                .args(["info", "-only", "CFBundleIdentifier", &first_asn])
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .output()
                .ok()?;
            if !info.status.success() {
                return None;
            }
            let bundle = parse_lsappinfo_bundle_id(&String::from_utf8_lossy(&info.stdout))?;
            if matches!(
                bundle.as_str(),
                CLAUDE_BUNDLE_ID | "com.apple.loginwindow" | "com.apple.ScreenSaver.Engine"
            ) {
                return None;
            }
            Some(bundle)
        }
        #[cfg(not(target_os = "macos"))]
        {
            None
        }
    }

    fn open_resume_url(&self, url: &str) -> Result<(), String> {
        #[cfg(target_os = "macos")]
        let mut command = {
            let mut c = Command::new("/usr/bin/open");
            c.args(["-g", "-b", CLAUDE_BUNDLE_ID, url]);
            c
        };
        #[cfg(windows)]
        let mut command = {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            let mut c = Command::new("rundll32.exe");
            c.args(["url.dll,FileProtocolHandler", url]);
            c.creation_flags(CREATE_NO_WINDOW);
            c
        };
        #[cfg(all(unix, not(target_os = "macos")))]
        let mut command = {
            let mut c = Command::new("xdg-open");
            c.arg(url);
            c
        };
        let status = command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(|_| "无法通知 Claude 桌面端导入会话")?;
        status
            .success()
            .then_some(())
            .ok_or_else(|| "Claude 桌面端未接受会话导入".into())
    }

    fn restore_app(&self, app_id: &str) {
        #[cfg(target_os = "macos")]
        {
            let _ = Command::new("/usr/bin/open")
                .args(["-b", app_id])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = app_id;
        }
    }
}

fn parse_hid_idle_seconds(text: &str) -> Option<f64> {
    for line in text.lines() {
        if !line.contains("HIDIdleTime") {
            continue;
        }
        let val = line.split('=').nth(1)?.trim();
        if let Ok(ns) = val.parse::<u64>() {
            return Some(ns as f64 / 1_000_000_000.0);
        }
    }
    None
}

fn parse_lsappinfo_bundle_id(text: &str) -> Option<String> {
    let val = text.split('=').nth(1)?.trim();
    let trimmed = val.trim_matches('"').trim();
    (!trimmed.is_empty() && trimmed != "[ NULL ]").then(|| trimmed.to_string())
}

fn sync_once(
    paths: &Paths,
    turns: &Turns,
    platform: &dyn Platform,
    confirm_timeout: Duration,
    confirm_poll: Duration,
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
    let mut remaining = false;
    let mut wait_hint = Duration::from_secs(15);

    for (idx, entry) in pending.iter().enumerate() {
        let cli_id = &entry.cli_session_id;
        if index::has_desktop_record(paths, cli_id) {
            store::mark_desktop_synced(paths, cli_id);
            continue;
        }
        if now.saturating_sub(entry.created_at) > store::SYNC_TTL_MS {
            store::mark_desktop_synced(paths, cli_id);
            continue;
        }
        if turns.running(cli_id).is_some() || live.contains_key(cli_id) {
            remaining = true;
            wait_hint = wait_hint.min(Duration::from_secs(3));
            continue;
        }
        if index::find_transcript(paths, cli_id, &entry.cwd).is_none() {
            if now.saturating_sub(entry.created_at) > MISSING_TRANSCRIPT_GIVEUP_MS {
                store::mark_desktop_synced(paths, cli_id);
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
        if platform.idle_seconds().is_some_and(|s| s < MIN_IDLE_SECS) {
            remaining = true;
            wait_hint = wait_hint.min(Duration::from_millis(1500));
            break;
        }

        let Some(url) = resume_url(cli_id) else {
            store::mark_desktop_synced(paths, cli_id);
            continue;
        };
        let prev_app = platform.frontmost_app();
        if platform.open_resume_url(&url).is_err() {
            store::record_sync_attempt(paths, cli_id);
            remaining = true;
            wait_hint = wait_hint.min(Duration::from_secs(15));
            continue;
        }

        let deadline = Instant::now() + confirm_timeout;
        let restore_at = Instant::now() + RESTORE_GRACE;
        let mut restored = false;
        let mut adopted = false;
        while Instant::now() < deadline {
            if index::has_desktop_record(paths, cli_id) {
                adopted = true;
                break;
            }
            if !restored && Instant::now() >= restore_at {
                maybe_restore_app(platform, prev_app.as_deref());
                restored = true;
            }
            std::thread::sleep(confirm_poll);
        }
        if !restored {
            maybe_restore_app(platform, prev_app.as_deref());
        }
        if adopted || index::has_desktop_record(paths, cli_id) {
            store::mark_desktop_synced(paths, cli_id);
            if idx + 1 < pending.len() {
                std::thread::sleep(Duration::from_millis(300));
            }
        } else {
            store::record_sync_attempt(paths, cli_id);
            remaining = true;
            wait_hint = wait_hint.min(Duration::from_secs(15));
        }
    }

    SyncOutcome {
        pending_remaining: remaining,
        wait_hint,
    }
}

fn maybe_restore_app(platform: &dyn Platform, prev_app: Option<&str>) {
    let Some(app_id) = prev_app else { return };
    // If the user explicitly clicked or typed during adoption, respect their new focus.
    if platform.idle_seconds().is_some_and(|s| s < 0.8) {
        return;
    }
    platform.restore_app(app_id);
}

#[cfg(test)]
#[path = "adopt_tests.rs"]
mod tests;
