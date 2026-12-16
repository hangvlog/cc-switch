//! OS-specific platform probes and actions for deferred Claude Desktop
//! session adoption and standalone macOS Accessibility sidebar placement.
use std::process::{Command, Stdio};

pub(super) const CLAUDE_BUNDLE_ID: &str = "com.anthropic.claudefordesktop";

#[cfg(target_os = "macos")]
extern "C" {
    fn clawkit_claude_screen_locked() -> std::os::raw::c_int;
    fn clawkit_claude_move_to_section(
        session_id: *const std::os::raw::c_char,
        session_title: *const std::os::raw::c_char,
        section_name: *const std::os::raw::c_char,
        allow_any_code_page: std::os::raw::c_int,
    ) -> std::os::raw::c_int;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum FrontState {
    ScreenLocked,
    ClaudeFront,
    OtherApp(String),
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum MoveStatus {
    Moved,
    NoPermission,
    BusyOrLocked,
    NotFound,
}

pub(super) trait Platform {
    fn desktop_running(&self) -> bool;
    fn idle_seconds(&self) -> Option<f64>;
    fn front_state(&self) -> FrontState;
    fn open_resume_url(&self, url: &str) -> Result<(), String>;
    fn restore_app(&self, app_id: &str);
    fn move_to_section(
        &self,
        local_id: &str,
        title: &str,
        section_name: &str,
        allow_any_code_page: bool,
    ) -> MoveStatus;
}

pub(super) struct OsPlatform;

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
                .is_some_and(|o| {
                    o.status.success() && !String::from_utf8_lossy(&o.stdout).trim().is_empty()
                })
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

    fn front_state(&self) -> FrontState {
        #[cfg(target_os = "macos")]
        {
            if unsafe { clawkit_claude_screen_locked() } != 0 {
                return FrontState::ScreenLocked;
            }
            let Ok(list) = Command::new("/usr/bin/lsappinfo")
                .arg("visibleProcessList")
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .output()
            else {
                return FrontState::Unknown;
            };
            if !list.status.success() {
                return FrontState::Unknown;
            }
            let Some(first_asn) = String::from_utf8_lossy(&list.stdout)
                .split_whitespace()
                .next()
                .map(str::to_string)
            else {
                return FrontState::Unknown;
            };
            let Ok(info) = Command::new("/usr/bin/lsappinfo")
                .args(["info", "-only", "CFBundleIdentifier", &first_asn])
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .output()
            else {
                return FrontState::Unknown;
            };
            if !info.status.success() {
                return FrontState::Unknown;
            }
            match parse_lsappinfo_bundle_id(&String::from_utf8_lossy(&info.stdout)).as_deref() {
                Some("com.apple.loginwindow" | "com.apple.ScreenSaver.Engine") => {
                    FrontState::ScreenLocked
                }
                Some(CLAUDE_BUNDLE_ID) => FrontState::ClaudeFront,
                Some(bundle) => FrontState::OtherApp(bundle.to_string()),
                None => FrontState::Unknown,
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            FrontState::Unknown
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

    fn move_to_section(
        &self,
        local_id: &str,
        title: &str,
        section_name: &str,
        allow_any_code_page: bool,
    ) -> MoveStatus {
        #[cfg(target_os = "macos")]
        {
            let (Ok(c_id), Ok(c_title), Ok(c_sec)) = (
                std::ffi::CString::new(local_id),
                std::ffi::CString::new(title),
                std::ffi::CString::new(section_name),
            ) else {
                return MoveStatus::NotFound;
            };
            let code = unsafe {
                clawkit_claude_move_to_section(
                    c_id.as_ptr(),
                    c_title.as_ptr(),
                    c_sec.as_ptr(),
                    i32::from(allow_any_code_page),
                )
            };
            match code {
                0 => MoveStatus::Moved,
                1 => MoveStatus::NoPermission,
                2 => MoveStatus::BusyOrLocked,
                _ => MoveStatus::NotFound,
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (local_id, title, section_name, allow_any_code_page);
            MoveStatus::NoPermission
        }
    }
}

pub(super) fn parse_hid_idle_seconds(text: &str) -> Option<f64> {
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

pub(super) fn parse_lsappinfo_bundle_id(text: &str) -> Option<String> {
    let val = text.split('=').nth(1)?.trim();
    let trimmed = val.trim_matches('"').trim();
    (!trimmed.is_empty() && trimmed != "[ NULL ]").then(|| trimmed.to_string())
}
