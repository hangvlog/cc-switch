use serde_json::{json, Value};
use std::path::Path;

// Build numbers are diagnostic only. Transport, snapshot and operation schemas
// are checked independently so unrelated desktop updates do not disable access.

#[cfg(target_os = "macos")]
fn is_desktop_executable(path: &str) -> bool {
    let trimmed = path.trim();
    trimmed.ends_with("/ChatGPT.app/Contents/MacOS/ChatGPT")
        || trimmed.ends_with("/Codex.app/Contents/MacOS/Codex")
}

#[cfg(target_os = "macos")]
fn process_comm(pid: i32) -> Option<String> {
    let output = std::process::Command::new("/bin/ps")
        .args(["-p", &pid.to_string(), "-o", "comm="])
        .output()
        .ok()?;
    let comm = String::from_utf8(output.stdout).ok()?.trim().to_owned();
    (!comm.is_empty()).then_some(comm)
}

#[cfg(target_os = "macos")]
fn process_parent(pid: i32) -> Option<i32> {
    let output = std::process::Command::new("/bin/ps")
        .args(["-p", &pid.to_string(), "-o", "ppid="])
        .output()
        .ok()?;
    let ppid = String::from_utf8(output.stdout)
        .ok()?
        .trim()
        .parse::<i32>()
        .ok()?;
    (ppid > 1 && ppid != pid).then_some(ppid)
}

#[cfg(target_os = "macos")]
fn desktop_ancestor(mut pid: i32) -> Option<i32> {
    for _ in 0..8 {
        if process_comm(pid).is_some_and(|s| is_desktop_executable(&s)) {
            return Some(pid);
        }
        pid = process_parent(pid)?;
    }
    None
}

#[cfg(target_os = "macos")]
fn socket_pids(path: &Path) -> Vec<i32> {
    if !path.exists() {
        return Vec::new();
    }
    let Some(output) = std::process::Command::new("/usr/sbin/lsof")
        .args(["-a", "-U", "-Fp"])
        .arg(path)
        .output()
        .ok()
    else {
        return Vec::new();
    };
    let Ok(text) = String::from_utf8(output.stdout) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|s| s.strip_prefix('p')?.parse().ok())
        .collect()
}

#[cfg(target_os = "macos")]
fn ipc_pids(home: &Path) -> Vec<i32> {
    use std::os::unix::fs::MetadataExt;
    let sock = home.join("ipc/ipc.sock");
    let mut pids = socket_pids(&sock);
    // When our router owns the pathname, lsof lists only the router's end of
    // connected sockets. Its peer PID list comes from LOCAL_PEERPID, never a
    // client-supplied initialize field.
    if let Some(marker) = std::fs::read(home.join("ipc/clawkit-router.json"))
        .ok()
        .and_then(|v| serde_json::from_slice::<Value>(&v).ok())
    {
        if marker["pid"]
            .as_i64()
            .is_some_and(|pid| pids.contains(&(pid as i32)))
            && std::fs::symlink_metadata(&sock)
                .is_ok_and(|m| marker["inode"].as_u64() == Some(m.ino()))
        {
            pids.extend(
                marker["peerPids"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|v| v.as_i64().and_then(|n| i32::try_from(n).ok())),
            );
        }
    }
    pids
}

#[cfg(target_os = "macos")]
fn ipc_desktop_pid(home: &Path) -> Option<i32> {
    ipc_pids(home)
        .into_iter()
        .find(|pid| process_comm(*pid).is_some_and(|s| is_desktop_executable(&s)))
}

#[cfg(target_os = "macos")]
fn is_default_codex_home(home: &Path) -> bool {
    let Some(default_home) =
        std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join(".codex"))
    else {
        return false;
    };
    let a = std::fs::canonicalize(home).unwrap_or_else(|_| home.to_path_buf());
    let b = std::fs::canonicalize(&default_home).unwrap_or(default_home);
    a == b
}

#[cfg(target_os = "macos")]
fn parse_ps_desktop_pid(text: &str) -> Option<i32> {
    for line in text.lines() {
        let trimmed = line.trim_start();
        let Some((pid_str, comm)) = trimmed.split_once(char::is_whitespace) else {
            continue;
        };
        let Ok(pid) = pid_str.parse::<i32>() else {
            continue;
        };
        if pid > 1 && is_desktop_executable(comm) {
            return Some(pid);
        }
    }
    None
}

#[cfg(target_os = "macos")]
fn same_user_desktop_pid() -> Option<i32> {
    let uid = unsafe { libc::geteuid() }.to_string();
    let output = std::process::Command::new("/bin/ps")
        .args(["-u", &uid, "-o", "pid=,comm="])
        .output()
        .ok()?;
    let text = String::from_utf8(output.stdout).ok()?;
    parse_ps_desktop_pid(&text)
}

#[cfg(target_os = "macos")]
pub(crate) fn running_pid(home: &Path) -> Option<i32> {
    let ipc = ipc_pids(home);
    if let Some(pid) = ipc
        .iter()
        .copied()
        .find(|pid| process_comm(*pid).is_some_and(|s| is_desktop_executable(&s)))
    {
        return Some(pid);
    }
    if let Some(pid) = socket_pids(&crate::native::socket_path(home))
        .into_iter()
        .find_map(desktop_ancestor)
    {
        return Some(pid);
    }
    if let Some(pid) = ipc.into_iter().find_map(desktop_ancestor) {
        return Some(pid);
    }
    if is_default_codex_home(home) {
        return same_user_desktop_pid();
    }
    None
}

#[cfg(target_os = "macos")]
pub(crate) fn running_contents(home: &Path) -> Option<std::path::PathBuf> {
    use std::process::Command;
    let pid = running_pid(home)?;
    let output = Command::new("/bin/ps")
        .args(["-p", &pid.to_string(), "-o", "comm="])
        .output()
        .ok()?;
    let executable = String::from_utf8(output.stdout).ok()?;
    let contents = Path::new(executable.trim()).parent()?.parent()?;
    if contents.file_name()? != "Contents" {
        return None;
    }
    Some(contents.to_path_buf())
}

#[cfg(target_os = "macos")]
fn running_build(home: &Path) -> Option<String> {
    use std::process::Command;
    let contents = running_contents(home)?;
    let read = |key: &str| -> Option<String> {
        let value = Command::new("/usr/bin/plutil")
            .args(["-extract", key, "raw", "-o", "-"])
            .arg(contents.join("Info.plist"))
            .output()
            .ok()?;
        if !value.status.success() {
            return None;
        }
        Some(String::from_utf8(value.stdout).ok()?.trim().into())
    };
    Some(format!(
        "{}:{}",
        read("CFBundleShortVersionString")?,
        read("CFBundleVersion")?
    ))
}

#[cfg(not(target_os = "macos"))]
fn running_build(_home: &Path) -> Option<String> {
    None
}

pub fn can_send(home: &Path) -> bool {
    if crate::native::event_ready(home) {
        return true;
    }
    #[cfg(target_os = "macos")]
    if home.join("ipc/clawkit-router.json").exists() && ipc_desktop_pid(home).is_none() {
        return false;
    }
    crate::ipc::IpcClient::connect(home).is_ok()
}

pub fn status(home: &Path) -> Value {
    let build = running_build(home);
    #[cfg(target_os="macos")]
    let activity=crate::renderer::request(home,"status",None).unwrap_or_else(|reason|json!({"ready":false,"reason":reason}));
    #[cfg(not(target_os="macos"))]
    let activity=json!({"ready":false,"reason":"此系统尚未支持官方活动视图同步"});
    json!({"mode":"desktop-owner","build":build,"activity":activity,"compatibility":"operation-protocol",
        "canSend":can_send(home),"codexHome":home,
        "socketAvailable":home.join("ipc/ipc.sock").exists(),"nativeCreation":crate::native::ready(home)})
}

/// Ask the installed original desktop to load the conversation through its own
/// deep link. Never launch an app-server, claim ownership, or change task settings.
pub fn open_thread(home: &Path, thread: &str) -> Result<(), String> {
    if uuid::Uuid::parse_str(thread).is_err() {
        return Err("任务 ID 无效".into());
    }
    #[cfg(target_os = "macos")]
    {
        if !can_send(home) {
            return Err("Codex 桌面连接尚未就绪，请打开电脑上的 Codex 后重试".into());
        }
        let contents = running_contents(home).ok_or("找不到正在运行的 Codex 桌面")?;
        let app = contents.parent().ok_or("Codex 应用路径无效")?;
        let status = std::process::Command::new("/usr/bin/open")
            .args(["-g", "-a"])
            .arg(app)
            .arg(format!("codex://threads/{thread}"))
            .status()
            .map_err(|_| "无法请求 Codex 打开原对话")?;
        if !status.success() {
            return Err("Codex 无法打开原对话".into());
        }
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = home;
        Err("当前系统尚未支持自动加载原桌面对话".into())
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    #[test]
    fn desktop_executable_and_ps_parser_match_codex_and_chatgpt() {
        assert!(is_desktop_executable("/Applications/ChatGPT.app/Contents/MacOS/ChatGPT"));
        assert!(is_desktop_executable(" /Applications/Codex.app/Contents/MacOS/Codex\n"));
        assert!(!is_desktop_executable("/Applications/ChatGPT.app/Contents/MacOS/SkyComputerUseService"));
        let sample = "\
  100 /sbin/launchd
48535 /Applications/ChatGPT.app/Contents/MacOS/SkyComputerUseService
47288 /Applications/ChatGPT.app/Contents/MacOS/ChatGPT
";
        assert_eq!(parse_ps_desktop_pid(sample), Some(47288));
        assert_eq!(parse_ps_desktop_pid("48535 /Applications/ChatGPT.app/Contents/MacOS/SkyComputerUseService\n"), None);
    }

    #[test]
    fn isolated_codex_home_does_not_leak_host_desktop_process() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!is_default_codex_home(dir.path()));
        assert_eq!(running_pid(dir.path()), None);
        assert!(!can_send(dir.path()));
    }

    #[test]
    fn router_with_only_helper_peer_does_not_claim_can_send_without_engine() {
        use std::os::unix::{fs::MetadataExt, net::UnixListener};
        let dir = tempfile::tempdir().unwrap();
        let ipc = dir.path().join("ipc");
        std::fs::create_dir(&ipc).unwrap();
        let sock = ipc.join("ipc.sock");
        let _listener = UnixListener::bind(&sock).unwrap();
        let inode = std::fs::metadata(&sock).unwrap().ino();
        std::fs::write(
            ipc.join("clawkit-router.json"),
            json!({"pid": std::process::id(), "inode": inode, "version": 1, "peerPids": [std::process::id()]}).to_string(),
        )
        .unwrap();
        assert_eq!(ipc_desktop_pid(dir.path()), None);
        assert!(!can_send(dir.path()));
    }
}
