//! One-time cleanup of retired desktop-UI bridge artifacts left by older ClawKit versions:
//! 1) `clawkit-bridge` MCP server in `claude_desktop_config.json` (only if it runs `--clawkit-claude-page-bridge`),
//! 2) `claude-page-bridge.{sock,token,status.json}` in `bridge_dir`,
//! 3) `--clawkit-claude-permission` hooks in project `.claude/settings.local.json` recorded in `claude-native.sqlite`.
use super::index::Paths;
use rusqlite::Connection;
use serde_json::Value;
use std::{
    fs,
    path::{Path, PathBuf},
};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

const LEGACY_HOOK_FLAG: &str = "--clawkit-claude-permission";
const LEGACY_BRIDGE_FLAG: &str = "--clawkit-claude-page-bridge";
const LEGACY_BRIDGE_SERVER: &str = "clawkit-bridge";

pub fn cleanup_legacy_artifacts(paths: &Paths, bridge_dir: &Path) {
    for name in [
        "claude-page-bridge.sock",
        "claude-page-bridge.token",
        "claude-page-bridge-status.json",
    ] {
        let _ = fs::remove_file(bridge_dir.join(name));
    }
    if let Some(app_data) = paths.app_data.as_deref() {
        let _ = remove_legacy_mcp_server(&app_data.join("claude_desktop_config.json"));
    }
    let old_path = paths.registry.with_file_name("claude-native.sqlite");
    if old_path.is_file() {
        let mut cwds = Vec::new();
        if let Ok(old) = Connection::open_with_flags(&old_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY) {
            if let Ok(mut stmt) = old.prepare("SELECT DISTINCT cwd FROM owners") {
                if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) {
                    cwds.extend(rows.flatten());
                }
            }
        }
        for cwd in cwds {
            let _ = remove_legacy_permission_hook(&PathBuf::from(cwd).join(".claude/settings.local.json"));
        }
    }
}

pub(crate) fn remove_legacy_mcp_server(config_path: &Path) -> Result<bool, String> {
    let Ok(bytes) = fs::read(config_path) else { return Ok(false) };
    let Ok(mut root) = serde_json::from_slice::<Value>(&bytes) else { return Ok(false) };
    let Some(servers) = root.get_mut("mcpServers").and_then(Value::as_object_mut) else {
        return Ok(false);
    };
    let is_ours = servers.get(LEGACY_BRIDGE_SERVER).is_some_and(|entry| {
        entry["args"]
            .as_array()
            .is_some_and(|args| args.iter().any(|a| a.as_str() == Some(LEGACY_BRIDGE_FLAG)))
    });
    if !is_ours {
        return Ok(false);
    }
    servers.remove(LEGACY_BRIDGE_SERVER);
    write_json_atomic(config_path, &root)?;
    Ok(true)
}

pub(crate) fn remove_legacy_permission_hook(settings_path: &Path) -> Result<bool, String> {
    let Ok(bytes) = fs::read(settings_path) else { return Ok(false) };
    let Ok(mut root) = serde_json::from_slice::<Value>(&bytes) else { return Ok(false) };
    let Some(groups) = root
        .get_mut("hooks")
        .and_then(|h| h.get_mut("PermissionRequest"))
        .and_then(Value::as_array_mut)
    else {
        return Ok(false);
    };
    let mut changed = false;
    for group in groups.iter_mut() {
        if let Some(arr) = group.get_mut("hooks").and_then(Value::as_array_mut) {
            let before = arr.len();
            arr.retain(|h| {
                !h["command"]
                    .as_str()
                    .is_some_and(|cmd| cmd.contains(LEGACY_HOOK_FLAG))
            });
            if arr.len() != before {
                changed = true;
            }
        }
    }
    if !changed {
        return Ok(false);
    }
    groups.retain(|g| g["hooks"].as_array().is_some_and(|a| !a.is_empty()));
    if groups.is_empty() {
        if let Some(hooks) = root.get_mut("hooks").and_then(Value::as_object_mut) {
            hooks.remove("PermissionRequest");
            if hooks.is_empty() {
                if let Some(obj) = root.as_object_mut() {
                    obj.remove("hooks");
                }
            }
        }
    }
    write_json_atomic(settings_path, &root)?;
    Ok(true)
}

fn write_json_atomic(path: &Path, value: &Value) -> Result<(), String> {
    let serialized = serde_json::to_vec_pretty(value).map_err(|_| "无法序列化配置")?;
    let tmp = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
    #[cfg(unix)]
    let mode = fs::metadata(path).map(|m| m.permissions().mode() & 0o777).unwrap_or(0o600);
    fs::write(&tmp, serialized).map_err(|_| "无法写入临时配置")?;
    #[cfg(unix)]
    let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(mode));
    if fs::rename(&tmp, path).is_err() {
        let _ = fs::remove_file(&tmp);
        return Err("无法更新配置文件".into());
    }
    Ok(())
}
