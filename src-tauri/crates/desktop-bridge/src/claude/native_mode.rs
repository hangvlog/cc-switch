//! Claude Desktop downgrades imported CLI sessions. Restore the local user's
//! selection on the single native writer before delivering the phone message,
//! and restore the user's active desktop window/session once UI control ends.
use super::{adopt, inbox, index, page_bridge::PageBridge, permission_mode, sidebar, Paths};
use serde_json::Value;
use std::{
    ffi::{c_void, CString},
    fs,
    ptr::null_mut,
    sync::Mutex,
    time::Duration,
};

extern "C" {
    #[cfg(not(test))]
    fn clawkit_claude_ax_trusted() -> i32;
    #[cfg(not(test))]
    fn clawkit_claude_ui_ready() -> i32;
    fn clawkit_claude_select_bypass(session_id: *const std::ffi::c_char) -> i32;
    #[cfg(not(test))]
    fn clawkit_claude_move_to_section(
        session_id: *const std::ffi::c_char,
        session_title: *const std::ffi::c_char,
        section_name: *const std::ffi::c_char,
    ) -> i32;
    #[cfg(not(test))]
    fn clawkit_claude_capture_ui() -> *mut c_void;
    fn clawkit_claude_restore_ui(snapshot: *mut c_void, imported_session_id: *const std::ffi::c_char) -> i32;
    fn clawkit_claude_free_ui(snapshot: *mut c_void);
}

static SELECTOR: Mutex<()> = Mutex::new(());

pub(super) struct UiGuard {
    snapshot: *mut c_void,
    imported: Option<String>,
}

impl UiGuard {
    pub(super) fn capture() -> Self {
        #[cfg(test)]
        let snapshot = null_mut();
        #[cfg(not(test))]
        let snapshot = unsafe { clawkit_claude_capture_ui() };
        Self { snapshot, imported: None }
    }

    pub(super) fn can_navigate(&self) -> bool {
        cfg!(test) || !self.snapshot.is_null()
    }

    pub(super) fn mark_navigated(&mut self, session_id: impl Into<String>) {
        self.imported = Some(session_id.into());
    }

    pub(super) fn restore(&mut self) {
        let snapshot = std::mem::replace(&mut self.snapshot, null_mut());
        if snapshot.is_null() {
            return;
        }
        if let Some(id) = self.imported.take() {
            if let Ok(c_id) = CString::new(id) {
                unsafe { clawkit_claude_restore_ui(snapshot, c_id.as_ptr()) };
                return;
            }
        }
        unsafe { clawkit_claude_free_ui(snapshot) };
    }
}

impl Drop for UiGuard {
    fn drop(&mut self) {
        self.restore();
    }
}

fn persisted(paths: &Paths, session: &index::Session) -> Result<bool, String> {
    let fresh = index::resolve(paths, &session.id)?;
    if fresh.archived || fresh.cli_id != session.cli_id || fresh.cwd != session.cwd {
        return Err("Claude 会话已归档或发生变化，消息尚未发送".into());
    }
    Ok(fresh.permission_mode.as_deref() == Some("bypassPermissions"))
}

fn opted_in(paths: &Paths, id: &str) -> bool {
    let Some(base) = paths.app_data.as_ref() else { return false };
    let config = fs::read(base.join("claude_desktop_config.json")).ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok());
    let Some(config) = config else { return false };
    fs::read_dir(base.join("claude-code-sessions")).into_iter().flatten().flatten().any(|account| {
        config["preferences"]["bypassPermissionsOptInByAccount"][account.file_name().to_string_lossy().as_ref()] == true &&
            fs::read_dir(account.path()).into_iter().flatten().flatten()
                .any(|org| org.path().join(format!("{id}.json")).is_file())
    })
}

pub(super) fn opted_in_any(paths: &Paths) -> bool {
    let Some(base) = paths.app_data.as_ref() else { return false };
    let config = fs::read(base.join("claude_desktop_config.json")).ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok());
    let Some(config) = config else { return false };
    config["preferences"]["bypassPermissionsOptInByAccount"]
        .as_object()
        .is_some_and(|map| map.values().any(|v| v == true))
}

fn ax_trusted() -> bool {
    #[cfg(test)]
    { true }
    #[cfg(not(test))]
    { unsafe { clawkit_claude_ax_trusted() == 1 } }
}

pub(super) fn ui_ready() -> bool {
    #[cfg(test)]
    { true }
    #[cfg(not(test))]
    { unsafe { clawkit_claude_ui_ready() == 1 } }
}

pub(super) fn can_native_create(
    paths: &Paths,
    cwd: &str,
    needs_group: bool,
    ui_is_ready: bool,
    page_bridge_connected: bool,
) -> bool {
    (page_bridge_connected || ui_is_ready)
        && preflight_create(paths, cwd, needs_group, page_bridge_connected).is_ok()
}

/// Fail fast before seeding/importing a new session so a missing macOS
/// Accessibility grant or Claude opt-in never leaves an orphan `/rename`-only session.
pub(super) fn preflight_create(
    paths: &Paths,
    cwd: &str,
    needs_group: bool,
    page_bridge_connected: bool,
) -> Result<(), String> {
    let needs_bypass = permission_mode(paths, None) == "bypassPermissions";
    if needs_bypass {
        if let Some(reason) = inbox::blocked_reason(inbox::inbound(paths, cwd, Some("bypassPermissions"))) {
            return Err(reason.into());
        }
        if paths.app_data.as_ref().is_some_and(|b| b.join("claude_desktop_config.json").is_file())
            && !opted_in_any(paths)
        {
            return Err("当前 Claude 桌面账户未开启 Bypass permissions。请在 Claude 的 Code 设置中启用后重试".into());
        }
    }
    if (needs_bypass || needs_group) && !page_bridge_connected && !ax_trusted() {
        return Err("请在 Mac 系统设置的「隐私与安全性 → 辅助功能」允许 ClawKit Desktop，或在 Claude 中为此会话选择 Bypass permissions".into());
    }
    Ok(())
}

pub(super) fn assigned_to(paths: &Paths, session_id: &str, group_id: &str) -> bool {
    sidebar::read(paths.app_data.as_deref())
        .assignments
        .get(session_id)
        .map(String::as_str)
        == Some(group_id)
}

pub(super) fn assign_section(
    paths: &Paths,
    page_bridge: &PageBridge,
    session: &index::Session,
    group_id: &str,
    fallback_title: &str,
    already_opened: bool,
) -> Result<(), String> {
    if assigned_to(paths, &session.id, group_id) {
        return Ok(());
    }
    if page_bridge.is_connected() {
        if let Ok(res) = page_bridge.assign_group(&session.id, group_id) {
            if res["ok"] != false {
                for _ in 0..20 {
                    if assigned_to(paths, &session.id, group_id) {
                        return Ok(());
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        }
    }
    #[cfg(test)]
    {
        let _ = (fallback_title, already_opened);
        return Ok(());
    }
    #[cfg(not(test))]
    {
        let _lock = SELECTOR.lock().map_err(|_| "无法访问 Claude 分组菜单")?;
        if assigned_to(paths, &session.id, group_id) {
            return Ok(());
        }
        let mut ui_guard = if already_opened { None } else { Some(UiGuard::capture()) };
        if !already_opened {
            if !ui_guard.as_ref().is_some_and(UiGuard::can_navigate) || !ui_ready() { return Err("Claude 窗口当前不可操作".into()); }
            adopt::open(&session.cli_id)?;
            if let Some(guard) = ui_guard.as_mut() {
                guard.mark_navigated(session.id.clone());
            }
        }
        let layout = sidebar::read(paths.app_data.as_deref());
        let section_name = layout.manual_section_name(group_id).ok_or("所选项目分组不存在或已隐藏")?;
        let title = if session.title.trim().is_empty() { fallback_title } else { session.title.as_str() };
        let c_id = CString::new(session.id.as_str()).map_err(|_| "Claude 会话编号无效")?;
        let c_title = CString::new(title).map_err(|_| "Claude 会话标题无效")?;
        let c_section = CString::new(section_name).map_err(|_| "Claude 分组名称无效")?;
        let code = unsafe { clawkit_claude_move_to_section(c_id.as_ptr(), c_title.as_ptr(), c_section.as_ptr()) };
        match code {
            0 => (),
            1 => return Err("请在 Mac 系统设置的「隐私与安全性 → 辅助功能」允许 ClawKit Desktop，再将新会话归入目标项目分组".into()),
            2 => return Err("Claude 未显示目标会话，未能将其移入所选项目分组".into()),
            _ => return Err(format!("未能将新会话移入项目分组「{section_name}」，请核对 Claude 侧边栏分组名称后重试")),
        }
        for _ in 0..25 {
            if assigned_to(paths, &session.id, group_id) {
                if let Some(mut guard) = ui_guard {
                    guard.restore();
                }
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        Err(format!("Claude 尚未保存新会话到项目分组「{section_name}」，请重试"))
    }
}

pub(super) fn ensure_in_place(
    paths: &Paths,
    page_bridge: &PageBridge,
    session: &index::Session,
    already_opened: bool,
) -> Result<(), String> {
    ensure_with_open(paths, page_bridge, session, already_opened)
}

fn ensure_with_open(
    paths: &Paths,
    page_bridge: &PageBridge,
    session: &index::Session,
    already_opened: bool,
) -> Result<(), String> {
    if session.permission_mode.as_deref() == Some("bypassPermissions") ||
        permission_mode(paths, session.permission_mode.as_deref()) != "bypassPermissions" {
        return Ok(());
    }
    if !session.id.strip_prefix("local_").is_some_and(index::is_uuid) {
        return Err("找不到此会话对应的 Claude 桌面权限选择器".into());
    }
    let _lock = SELECTOR.lock().map_err(|_| "无法访问 Claude 权限选择器")?;
    if persisted(paths, session)? { return Ok(()); }
    if !opted_in(paths, &session.id) {
        return Err("当前 Claude 桌面账户未开启 Bypass permissions。请在 Claude 的 Code 设置中启用后重试".into());
    }
    if page_bridge.is_connected() {
        if let Ok(res) = page_bridge.set_permission_mode(&session.id, "bypassPermissions") {
            if res["ok"] != false {
                for _ in 0..16 {
                    if persisted(paths, session)? {
                        return Ok(());
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        }
    }
    let mut ui_guard = if already_opened { None } else { Some(UiGuard::capture()) };
    if !already_opened {
        if !ui_guard.as_ref().is_some_and(UiGuard::can_navigate) || !ui_ready() { return Err("Claude 窗口当前不可操作".into()); }
        adopt::open(&session.cli_id)?;
        if let Some(guard) = ui_guard.as_mut() {
            guard.mark_navigated(session.id.clone());
        }
    }
    let id = CString::new(session.id.as_str()).map_err(|_| "Claude 会话编号无效")?;
    // The native helper reads this borrowed C string synchronously.
    let code = unsafe { clawkit_claude_select_bypass(id.as_ptr()) };
    match code {
        0 => (),
        1 => return Err("请在 Mac 系统设置的「隐私与安全性 → 辅助功能」允许 ClawKit Desktop，或在 Claude 中为此会话选择 Bypass permissions".into()),
        2 => return Err("Claude 未显示目标会话。请解锁 Mac，打开此会话，再从手机重试".into()),
        _ => return Err("Claude 未能选择 Bypass permissions。请在该会话的权限菜单核对可用模式".into()),
    }
    for _ in 0..16 {
        if persisted(paths, session)? {
            if let Some(mut guard) = ui_guard {
                guard.restore();
            }
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Err("Claude 尚未保存此会话的 Bypass permissions，消息尚未发送".into())
}
