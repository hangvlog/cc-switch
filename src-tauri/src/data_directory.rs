//! One-time, copy-only migration from CC Switch into ClawKit-owned storage.
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
};

use crate::error::AppError;
use rusqlite::{
    backup::{Backup, StepResult},
    Connection, OpenFlags,
};
use serde_json::{json, Value};

const MARKER: &str = "clawkit-storage-v1.json";
const DEVICE_STATE_MARKER: &str = "clawkit-device-state-v1.json";

pub(crate) fn initialize(app: &tauri::AppHandle) -> Result<(), AppError> {
    crate::app_store::refresh_app_config_dir_override(app);
    let dest = crate::config::get_app_config_dir();
    validate_destination(&dest)?;
    if !(dest.join(MARKER).exists() || dest.join("clawkit.db").exists()) {
        migrate_from_cc_switch(app, &dest)?;
    }
    isolate_inherited_device_state(&crate::config::get_device_dir())
}

fn resolve_legacy_sources(app: &tauri::AppHandle) -> Result<(PathBuf, PathBuf), AppError> {
    let home = crate::config::get_home_dir();
    let source = match crate::app_store::legacy_app_config_dir(app)? {
        Some(path) => path,
        None => legacy_default(&home),
    };
    Ok((source, home.join(".cc-switch/settings.json")))
}

fn migrate_from_cc_switch(app: &tauri::AppHandle, dest: &Path) -> Result<(), AppError> {
    let (source, legacy_settings) = resolve_legacy_sources(app)?;
    migrate(&source, &legacy_settings, dest)?;
    Ok(())
}

/// 在设置页写入自定义目录覆盖前复核可用性，避免写入 `app_paths.json` 后下次启动死锁。
pub(crate) fn validate_override_destination(
    app: &tauri::AppHandle,
    dest: &Path,
) -> Result<(), AppError> {
    let (source, legacy_settings) = resolve_legacy_sources(app)?;
    validate_switch_target(dest, &source, &legacy_settings)
}

pub(crate) fn validate_switch_target(
    dest: &Path,
    source: &Path,
    legacy_settings: &Path,
) -> Result<(), AppError> {
    validate_destination(dest)?;
    if dest.join(MARKER).exists() || dest.join("clawkit.db").exists() {
        return Ok(());
    }
    let has_legacy_source = source.exists() || legacy_settings.exists();
    inspect_destination_for_init(dest, has_legacy_source).map(|_| ())
}

/// 3.20.0 之前的 ClawKit 从不写设备模式状态；目录里已有的 `live-state.json` 只能是首次迁移
/// 从 CC Switch 复制来的。沿用它会去接上 CC Switch 的路由并改写它正在管理的客户端配置，
/// 所以第一次运行时改名留档，由 ClawKit 从直连重新开始记录。
pub(crate) fn isolate_inherited_device_state(device_dir: &Path) -> Result<(), AppError> {
    let marker = device_dir.join(DEVICE_STATE_MARKER);
    if marker.exists() {
        return Ok(());
    }
    fs::create_dir_all(device_dir).map_err(|e| AppError::io(device_dir, e))?;
    let state = device_dir.join("live-state.json");
    let isolated = if state.exists() {
        let target = device_dir.join("live-state.inherited-from-cc-switch.json");
        fs::rename(&state, &target).map_err(|e| AppError::io(&state, e))?;
        Some(target)
    } else {
        None
    };
    let record = json!({"version":1,"isolatedInheritedState":isolated,
        "completedAt":chrono::Utc::now().to_rfc3339()});
    fs::write(&marker, serde_json::to_vec_pretty(&record).unwrap())
        .map_err(|e| AppError::io(&marker, e))?;
    private_permissions(&marker, false)
}

fn legacy_default(home: &Path) -> PathBuf {
    let default = home.join(".cc-switch");
    #[cfg(windows)]
    if std::env::var_os("CC_SWITCH_TEST_HOME").is_none() && !default.join("cc-switch.db").exists() {
        if let Some(old_home) = std::env::var_os("HOME") {
            let old = PathBuf::from(old_home).join(".cc-switch");
            if old.join("cc-switch.db").exists() {
                return old;
            }
        }
    }
    default
}

/// Prevent selecting a CC Switch directory, including aliases and descendants.
pub(crate) fn validate_destination(path: &Path) -> Result<(), AppError> {
    if !path.is_absolute() {
        return Err(AppError::Config("ClawKit 数据目录必须使用绝对路径".into()));
    }
    if path.exists() && !path.is_dir() {
        return Err(AppError::Config(format!(
            "ClawKit 数据目录路径不是文件夹：{}",
            path.display()
        )));
    }
    let canonical = if path.exists() {
        fs::canonicalize(path).map_err(|e| AppError::io(path, e))?
    } else if let Some(parent) = path.parent().filter(|p| p.exists()) {
        fs::canonicalize(parent)
            .map_err(|e| AppError::io(parent, e))?
            .join(
                path.file_name()
                    .ok_or_else(|| AppError::Config("无效数据目录".into()))?,
            )
    } else {
        path.to_path_buf()
    };
    if canonical.ancestors().any(|p| {
        p.file_name()
            .is_some_and(|n| n.to_string_lossy().eq_ignore_ascii_case(".cc-switch"))
            || p.join("cc-switch.db").exists()
    }) {
        return Err(AppError::Config(
            "请选择独立的 ClawKit 数据目录，不能使用 CC Switch 目录或其子目录".into(),
        ));
    }
    Ok(())
}

#[derive(Default)]
struct DestEntries {
    os_noise: Vec<PathBuf>,
    crash_logs: Vec<PathBuf>,
    preinit_clawkit: Vec<String>,
    unknown: Vec<String>,
}

fn is_os_metadata_noise(name: &str) -> bool {
    matches!(name, ".DS_Store" | "._.DS_Store" | ".localized")
        || name.eq_ignore_ascii_case("Thumbs.db")
        || name.eq_ignore_ascii_case("desktop.ini")
}

fn is_crash_log_file(name: &str) -> bool {
    name == "crash.log"
        || name
            .strip_prefix("crash.log.")
            .is_some_and(|suffix| !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit()))
}

fn is_preinit_clawkit_entry(name: &str, is_dir: bool) -> bool {
    if is_dir {
        matches!(name, "logs" | "desktop-remote")
    } else {
        matches!(name, "settings.json" | DEVICE_STATE_MARKER)
    }
}

fn format_entry_preview(entries: &[String]) -> String {
    const MAX_PREVIEW: usize = 5;
    let mut sorted: Vec<&str> = entries.iter().map(String::as_str).collect();
    sorted.sort_unstable();
    if sorted.len() <= MAX_PREVIEW {
        sorted.join(", ")
    } else {
        format!(
            "{} 等 {} 项",
            sorted[..MAX_PREVIEW].join(", "),
            sorted.len()
        )
    }
}

fn inspect_destination_for_init(
    dest: &Path,
    has_legacy_source: bool,
) -> Result<DestEntries, AppError> {
    let mut entries = DestEntries::default();
    if !dest.exists() {
        return Ok(entries);
    }
    for entry in fs::read_dir(dest).map_err(|e| AppError::io(dest, e))? {
        let entry = entry.map_err(|e| AppError::io(dest, e))?;
        let file_type = entry.file_type().map_err(|e| AppError::io(dest, e))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if file_type.is_symlink() {
            entries.unknown.push(name);
        } else if file_type.is_file() && is_os_metadata_noise(&name) {
            entries.os_noise.push(entry.path());
        } else if file_type.is_file() && is_crash_log_file(&name) {
            entries.crash_logs.push(entry.path());
        } else if is_preinit_clawkit_entry(&name, file_type.is_dir()) {
            entries.preinit_clawkit.push(name);
        } else {
            entries.unknown.push(name);
        }
    }

    if !entries.unknown.is_empty() {
        return Err(AppError::Config(format!(
            "ClawKit 目标目录非空且未完成迁移，检测到以下文件：{}。请先保全并检查目录：{}",
            format_entry_preview(&entries.unknown),
            dest.display()
        )));
    }
    if has_legacy_source && !entries.preinit_clawkit.is_empty() {
        return Err(AppError::Config(format!(
            "检测到旧版 CC Switch 数据需要迁移，但 ClawKit 目标目录已包含以下文件：{}。为避免覆盖现有配置，请先保全并检查目录：{}",
            format_entry_preview(&entries.preinit_clawkit),
            dest.display()
        )));
    }
    Ok(entries)
}

fn write_marker_atomic(dir: &Path, record: &Value) -> Result<(), AppError> {
    let mut tmp = tempfile::Builder::new()
        .prefix(".clawkit-marker-")
        .tempfile_in(dir)
        .map_err(|e| AppError::io(dir, e))?;
    let bytes = serde_json::to_vec_pretty(record).unwrap();
    tmp.as_file_mut()
        .write_all(&bytes)
        .and_then(|_| tmp.as_file_mut().sync_all())
        .map_err(|e| AppError::io(tmp.path(), e))?;
    private_permissions(tmp.path(), false)?;
    let marker = dir.join(MARKER);
    tmp.persist(&marker)
        .map_err(|e| AppError::io(&marker, e.error))?;
    Ok(())
}

pub(crate) fn migrate(
    source: &Path,
    legacy_settings: &Path,
    dest: &Path,
) -> Result<bool, AppError> {
    validate_destination(dest)?;
    if dest.join(MARKER).exists() || dest.join("clawkit.db").exists() {
        return Ok(false); // Never merge or overwrite an established ClawKit profile.
    }
    let has_legacy_source = source.exists() || legacy_settings.exists();
    let existing = inspect_destination_for_init(dest, has_legacy_source)?;

    // 无旧版迁移源且目标目录已存在（仅含可保留的 ClawKit 预置文件或系统元数据）：就地写入标记，避免误删或拒绝启动。
    if !has_legacy_source && dest.exists() {
        private_permissions(dest, true)?;
        let record = json!({
            "version": 1,
            "source": source,
            "database": "clawkit.db",
            "completedAt": chrono::Utc::now().to_rfc3339(),
            "sourcePreserved": true,
            "cloudSyncRequiresReview": false,
        });
        write_marker_atomic(dest, &record)?;
        return Ok(true);
    }

    let parent = dest
        .parent()
        .ok_or_else(|| AppError::Config("数据目录缺少父目录".into()))?;
    fs::create_dir_all(parent).map_err(|e| AppError::io(parent, e))?;
    let stage = tempfile::Builder::new()
        .prefix(".clawkit-migration-")
        .tempdir_in(parent)
        .map_err(|e| AppError::io(parent, e))?;
    private_permissions(stage.path(), true)?;
    if source.exists() {
        let root = fs::canonicalize(source).map_err(|e| AppError::io(source, e))?;
        let stage_path =
            fs::canonicalize(stage.path()).map_err(|e| AppError::io(stage.path(), e))?;
        if stage_path.starts_with(&root) {
            return Err(AppError::Config(
                "ClawKit 目标目录不能位于旧数据目录内".into(),
            ));
        }
        copy_tree(&root, stage.path(), &root, &mut Vec::new())?;
        let old_db = stage.path().join("cc-switch.db");
        if old_db.exists() {
            fs::rename(&old_db, stage.path().join("clawkit.db"))
                .map_err(|e| AppError::io(&old_db, e))?;
        }
    }
    // Old releases stored device settings in the default home even with a DB override.
    if legacy_settings.exists() {
        copy_file(legacy_settings, &stage.path().join("settings.json"))?;
    }
    isolate_sync_settings(&stage.path().join("settings.json"))?;
    for crash_log in &existing.crash_logs {
        if let Some(name) = crash_log.file_name() {
            let mut target = stage.path().join(name);
            if target.exists() {
                target = stage
                    .path()
                    .join(format!("{}.pre-migration", name.to_string_lossy()));
            }
            copy_file(crash_log, &target)?;
        }
    }
    let record = json!({
        "version": 1,
        "source": source,
        "database": "clawkit.db",
        "completedAt": chrono::Utc::now().to_rfc3339(),
        "sourcePreserved": true,
        "cloudSyncRequiresReview": has_legacy_source,
    });
    let marker = stage.path().join(MARKER);
    fs::write(&marker, serde_json::to_vec_pretty(&record).unwrap())
        .map_err(|e| AppError::io(&marker, e))?;
    private_permissions(&marker, false)?;
    // Publish only after every file and the consistent SQLite snapshot succeeded.
    // An interrupted copy leaves the destination absent; a later launch retries.
    if dest.exists() {
        for path in existing.os_noise.iter().chain(existing.crash_logs.iter()) {
            if path.exists() {
                fs::remove_file(path).map_err(|e| AppError::io(path, e))?;
            }
        }
        fs::remove_dir(dest).map_err(|e| AppError::io(dest, e))?; // Only an empty destination.
    }
    fs::rename(stage.path(), dest).map_err(|e| AppError::io(dest, e))?;
    Ok(true)
}

fn copy_tree(
    source: &Path,
    dest: &Path,
    root: &Path,
    ancestors: &mut Vec<PathBuf>,
) -> Result<(), AppError> {
    let canonical = fs::canonicalize(source).map_err(|e| AppError::io(source, e))?;
    if !canonical.starts_with(root) || ancestors.contains(&canonical) {
        return Err(AppError::Config(format!(
            "迁移遇到外部链接或循环链接，请先检查：{}",
            source.display()
        )));
    }
    if source.is_dir() {
        fs::create_dir_all(dest).map_err(|e| AppError::io(dest, e))?;
        private_permissions(dest, true)?;
        ancestors.push(canonical);
        for entry in fs::read_dir(source).map_err(|e| AppError::io(source, e))? {
            let entry = entry.map_err(|e| AppError::io(source, e))?;
            let name = entry.file_name();
            let text = name.to_string_lossy();
            if ["-wal", "-shm", "-journal"].iter().any(|suffix| {
                text.strip_suffix(suffix)
                    .is_some_and(|base| source.join(base).is_file())
            }) {
                continue; // Captured through the SQLite backup API, never raw-copied.
            }
            copy_tree(&entry.path(), &dest.join(name), root, ancestors)?;
        }
        ancestors.pop();
        Ok(())
    } else if source.is_file() {
        copy_file(source, dest)
    } else {
        Err(AppError::Config(format!(
            "无法迁移特殊文件：{}",
            source.display()
        )))
    }
}

fn copy_file(source: &Path, dest: &Path) -> Result<(), AppError> {
    if source
        .extension()
        .is_some_and(|ext| ext == "db" || ext == "sqlite" || ext == "sqlite3")
    {
        let conn = Connection::open_with_flags(source, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|e| AppError::Database(format!("读取迁移源失败 {}: {e}", source.display())))?;
        let mut target = Connection::open(dest).map_err(|e| AppError::Database(e.to_string()))?;
        {
            let backup =
                Backup::new(&conn, &mut target).map_err(|e| AppError::Database(e.to_string()))?;
            match backup
                .step(-1)
                .map_err(|e| AppError::Database(e.to_string()))?
            {
                StepResult::Done => {}
                _ => {
                    return Err(AppError::Database(
                        "数据库正在写入，请关闭 CC Switch 后重试迁移".into(),
                    ))
                }
            }
        }
        let check: String = target
            .query_row("PRAGMA quick_check", [], |r| r.get(0))
            .map_err(|e| AppError::Database(e.to_string()))?;
        if check != "ok" {
            return Err(AppError::Database("迁移快照完整性校验失败".into()));
        }
        // Make the published image self-contained even if the source used WAL.
        target
            .pragma_update(None, "journal_mode", "DELETE")
            .map_err(|e| AppError::Database(e.to_string()))?;
        target
            .close()
            .map_err(|(_, e)| AppError::Database(e.to_string()))?;
    } else {
        fs::copy(source, dest).map_err(|e| AppError::io(source, e))?;
    }
    private_permissions(dest, false)
}

fn isolate_sync_settings(path: &Path) -> Result<(), AppError> {
    if !path.exists() {
        return Ok(());
    }
    let bytes = fs::read(path).map_err(|e| AppError::io(path, e))?;
    let mut settings: Value =
        serde_json::from_slice(&bytes).map_err(|e| AppError::json(path, e))?;
    for key in ["webdavSync", "s3Sync", "webdavBackup"] {
        if let Some(sync) = settings.get_mut(key).and_then(Value::as_object_mut) {
            sync.insert("enabled".into(), false.into());
            sync.insert("autoSync".into(), false.into());
            sync.insert("status".into(), json!({}));
        }
    }
    fs::write(path, serde_json::to_vec_pretty(&settings).unwrap())
        .map_err(|e| AppError::io(path, e))
}

fn private_permissions(path: &Path, directory: bool) -> Result<(), AppError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // Preserve executable bits on scripts/skills, restrict access to the owner.
        let mode = if directory {
            0o700
        } else {
            0o600
                | (fs::metadata(path)
                    .map_err(|e| AppError::io(path, e))?
                    .permissions()
                    .mode()
                    & 0o100)
        };
        fs::set_permissions(path, fs::Permissions::from_mode(mode))
            .map_err(|e| AppError::io(path, e))?;
    }
    #[cfg(not(unix))]
    let _ = (path, directory); // Inherit the destination user's Windows ACL.
    Ok(())
}
