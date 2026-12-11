//! Configuration helpers for Claude Desktop's `mcpServers` entry and DevTools
//! snippet persistence. Never modifies `app.asar` and never kills a running
//! Claude Desktop instance.

use serde_json::{json, Value};
use std::{fs, path::Path};

pub const SNIPPET_NAME: &str = "clawkit-bridge";
pub const RUNTIME_JS: &str = include_str!("inpage_runtime.js");

pub fn is_dev_tools_enabled(app_data: &Path) -> bool {
    fs::read(app_data.join("developer_settings.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .is_some_and(|v| v["allowDevTools"] == true)
}

pub fn set_dev_tools_enabled(app_data: &Path, enabled: bool) -> Result<bool, String> {
    let path = app_data.join("developer_settings.json");
    let mut obj = if path.is_file() {
        fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({}))
    } else {
        json!({})
    };
    if obj["allowDevTools"] == enabled {
        return Ok(false);
    }
    obj["allowDevTools"] = json!(enabled);
    atomic_write_json(&path, &obj)?;
    Ok(true)
}

pub fn set_auto_inject_enabled(app_data: &Path, enabled: bool) -> Result<bool, String> {
    let path = app_data.join("clawkit-page-bridge.json");
    let mut obj = if path.is_file() {
        fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({}))
    } else {
        json!({})
    };
    if obj["autoInject"] == enabled {
        return Ok(false);
    }
    obj["autoInject"] = json!(enabled);
    atomic_write_json(&path, &obj)?;
    Ok(true)
}

pub fn is_mcp_server_registered(app_data: &Path) -> bool {
    fs::read(app_data.join("claude_desktop_config.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .is_some_and(|v| v["mcpServers"].get(super::BRIDGE_SERVER_NAME).is_some())
}

/// Atomically upsert `mcpServers["clawkit-bridge"]` in `claude_desktop_config.json`
/// without altering any other user preferences or MCP server entries.
pub fn ensure_mcp_server_registered(
    app_data: &Path,
    binary_path: &Path,
    socket_path: &Path,
    token_path: &Path,
) -> Result<bool, String> {
    let config_path = app_data.join("claude_desktop_config.json");
    let mut cfg = if config_path.is_file() {
        let bytes = fs::read(&config_path).map_err(|e| format!("无法读取 Claude 配置: {e}"))?;
        serde_json::from_slice::<Value>(&bytes).map_err(|e| format!("Claude 配置解析失败: {e}"))?
    } else {
        json!({})
    };
    let Some(root) = cfg.as_object_mut() else {
        return Err("Claude 配置根节点不是 JSON 对象".into());
    };
    let desired = json!({
        "command": binary_path.to_string_lossy(),
        "args": [
            super::mcp_shim::BRIDGE_FLAG,
            socket_path.to_string_lossy(),
            token_path.to_string_lossy(),
        ],
    });
    let mcp = root
        .entry("mcpServers")
        .or_insert_with(|| json!({}));
    let Some(mcp_obj) = mcp.as_object_mut() else {
        return Err("Claude 配置中的 mcpServers 不是 JSON 对象".into());
    };
    if mcp_obj.get(super::BRIDGE_SERVER_NAME) == Some(&desired) {
        return Ok(false);
    }
    mcp_obj.insert(super::BRIDGE_SERVER_NAME.into(), desired);
    atomic_write_json(&config_path, &cfg)?;
    Ok(true)
}

/// Remove `mcpServers["clawkit-bridge"]` from `claude_desktop_config.json`
/// without altering any other keys.
pub fn unregister_mcp_server(app_data: &Path) -> Result<bool, String> {
    let config_path = app_data.join("claude_desktop_config.json");
    if !config_path.is_file() {
        return Ok(false);
    }
    let bytes = fs::read(&config_path).map_err(|e| format!("无法读取 Claude 配置: {e}"))?;
    let mut cfg = serde_json::from_slice::<Value>(&bytes)
        .map_err(|e| format!("Claude 配置解析失败: {e}"))?;
    let removed = cfg
        .get_mut("mcpServers")
        .and_then(Value::as_object_mut)
        .and_then(|obj| obj.remove(super::BRIDGE_SERVER_NAME))
        .is_some();
    if !removed {
        return Ok(false);
    }
    atomic_write_json(&config_path, &cfg)?;
    Ok(true)
}

/// Persist the `clawkit-bridge` DevTools snippet into Chromium's `Preferences`
/// file while Claude Desktop is closed (Electron overwrites `Preferences` on exit).
pub fn install_devtools_snippet_to_preferences(app_data: &Path) -> Result<bool, String> {
    let pref_path = app_data.join("Preferences");
    if !pref_path.is_file() {
        return Ok(false);
    }
    let backup = app_data.join("Preferences.clawkit-backup");
    if !backup.exists() {
        fs::copy(&pref_path, &backup).map_err(|e| format!("备份 Preferences 失败: {e}"))?;
    }
    let bytes = fs::read(&pref_path).map_err(|e| format!("读取 Preferences 失败: {e}"))?;
    let mut data = serde_json::from_slice::<Value>(&bytes)
        .map_err(|e| format!("解析 Preferences 失败: {e}"))?;

    let dt_prefs = data
        .as_object_mut()
        .ok_or("Preferences 根节点无效")?
        .entry("electron")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or("Preferences.electron 无效")?
        .entry("devtools")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or("Preferences.electron.devtools 无效")?
        .entry("preferences")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or("Preferences.electron.devtools.preferences 无效")?;

    let mut snippets: Vec<Value> = dt_prefs
        .get("script-snippets")
        .and_then(Value::as_str)
        .and_then(|s| serde_json::from_str::<Vec<Value>>(s).ok())
        .unwrap_or_default();
    let existing_same = snippets.iter().any(|s| {
        s["name"].as_str() == Some(SNIPPET_NAME) && s["content"].as_str() == Some(RUNTIME_JS)
    });
    if existing_same {
        return Ok(false);
    }
    snippets.retain(|s| s["name"].as_str() != Some(SNIPPET_NAME));
    snippets.push(json!({ "name": SNIPPET_NAME, "content": RUNTIME_JS }));
    let encoded = serde_json::to_string(&snippets).map_err(|e| e.to_string())?;
    dt_prefs.insert("script-snippets".into(), Value::String(encoded));
    dt_prefs
        .entry("script-snippets-last-identifier")
        .or_insert_with(|| Value::String("1".into()));
    dt_prefs.insert("disable-self-xss-warning".into(), Value::String("true".into()));
    dt_prefs.insert("currentDockState".into(), Value::String("\"undocked\"".into()));

    atomic_write_json(&pref_path, &data)?;
    Ok(true)
}

fn atomic_write_json(path: &Path, value: &Value) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(value).map_err(|e| e.to_string())?;
    let tmp = path.with_extension("clawkit.tmp");
    fs::write(&tmp, bytes).map_err(|e| format!("写入临时文件失败: {e}"))?;
    fs::rename(&tmp, path).map_err(|e| format!("替换配置文件失败: {e}"))
}
