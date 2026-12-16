//! Durable SQLite store for phone-created Claude sessions, with one-time migration
//! from legacy `claude-sessions.json` and `claude-native.sqlite`.
use super::index::{is_uuid, Paths};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::{fs, path::PathBuf, time::Duration};

#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;

const MAX_SESSIONS: usize = 500;
pub const MAX_SYNC_ATTEMPTS: u32 = 6;
pub const SYNC_TTL_MS: u64 = 24 * 60 * 60 * 1000;

#[derive(Clone, Debug)]
pub struct StoredSession {
    pub cli_session_id: String,
    pub cwd: String,
    pub model: Option<String>,
    pub title: String,
    pub group_id: Option<String>,
    pub permission_mode: Option<String>,
    pub digest: Option<String>,
    pub accepted: bool,
    pub created_at: u64,
    pub updated_at: u64,
}

#[derive(Clone, Debug)]
pub struct PendingSync {
    pub session: StoredSession,
    pub desktop_synced: bool,
    pub group_synced: bool,
}

pub enum CreateStage {
    New,
    Existing(StoredSession),
}

pub fn database(paths: &Paths) -> PathBuf {
    paths.registry.with_file_name("claude-remote.sqlite")
}

fn legacy_native_db(paths: &Paths) -> PathBuf {
    paths.registry.with_file_name("claude-native.sqlite")
}

fn open_db(paths: &Paths) -> Result<Connection, String> {
    let file = database(paths);
    if let Some(parent) = file.parent() {
        fs::create_dir_all(parent).map_err(|_| "无法创建 Claude 会话存储目录")?;
    }
    #[cfg(unix)]
    if !file.exists() {
        fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(&file)
            .map_err(|_| "无法创建 Claude 会话数据库")?;
    }
    let db = Connection::open(&file).map_err(|_| "无法打开 Claude 会话数据库")?;
    db.busy_timeout(Duration::from_secs(2))
        .map_err(|_| "Claude 会话数据库繁忙")?;
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS sessions(
            cli_session_id TEXT PRIMARY KEY,
            cwd TEXT NOT NULL,
            model TEXT,
            title TEXT NOT NULL,
            group_id TEXT,
            permission_mode TEXT,
            digest TEXT,
            accepted INTEGER NOT NULL DEFAULT 0,
            desktop_synced INTEGER NOT NULL DEFAULT 0,
            sync_attempts INTEGER NOT NULL DEFAULT 0,
            group_synced INTEGER NOT NULL DEFAULT 0,
            group_attempts INTEGER NOT NULL DEFAULT 0,
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);",
    )
    .map_err(|_| "无法初始化 Claude 会话表")?;
    ensure_sync_columns(&db)?;
    migrate_legacy_once(&db, paths);
    migrate_desktop_sync_once(&db, paths);
    migrate_group_sync_once(&db, paths);
    Ok(db)
}

fn ensure_sync_columns(db: &Connection) -> Result<(), String> {
    let mut cols = std::collections::HashSet::new();
    let mut stmt = db
        .prepare("PRAGMA table_info(sessions)")
        .map_err(|_| "无法检查 Claude 会话表结构")?;
    let names = stmt
        .query_map([], |r| r.get::<_, String>(1))
        .map_err(|_| "无法读取 Claude 会话表字段")?;
    for name in names.flatten() {
        cols.insert(name);
    }
    for (col, ddl) in [
        ("desktop_synced", "ALTER TABLE sessions ADD COLUMN desktop_synced INTEGER NOT NULL DEFAULT 0"),
        ("sync_attempts", "ALTER TABLE sessions ADD COLUMN sync_attempts INTEGER NOT NULL DEFAULT 0"),
        ("group_synced", "ALTER TABLE sessions ADD COLUMN group_synced INTEGER NOT NULL DEFAULT 0"),
        ("group_attempts", "ALTER TABLE sessions ADD COLUMN group_attempts INTEGER NOT NULL DEFAULT 0"),
    ] {
        if !cols.contains(col) {
            db.execute(ddl, []).map_err(|_| format!("无法迁移 {col} 字段"))?;
        }
    }
    Ok(())
}

fn migrate_group_sync_once(db: &Connection, paths: &Paths) {
    let done: Option<String> = db
        .query_row("SELECT value FROM meta WHERE key='group_synced_v1'", [], |r| r.get(0))
        .optional()
        .ok()
        .flatten();
    if done.is_some() {
        return;
    }
    let cutoff = crate::now_ms().saturating_sub(SYNC_TTL_MS) as i64;
    let _ = db.execute(
        "UPDATE sessions SET group_synced=1 WHERE group_id IS NULL OR group_id='' OR created_at < ?1",
        [cutoff],
    );
    let layout = super::sidebar::read(paths.app_data.as_deref());
    if let Ok(mut stmt) = db.prepare("SELECT cli_session_id, group_id FROM sessions WHERE group_synced=0") {
        if let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))) {
            for (cli_id, gid) in rows.flatten() {
                if layout.assignments.get(&format!("local_{cli_id}")).map(String::as_str) == Some(gid.as_str()) {
                    let _ = db.execute("UPDATE sessions SET group_synced=1 WHERE cli_session_id=?1", [cli_id]);
                }
            }
        }
    }
    let _ = db.execute("INSERT OR REPLACE INTO meta(key,value) VALUES('group_synced_v1','1')", []);
}

fn migrate_desktop_sync_once(db: &Connection, paths: &Paths) {
    let done: Option<String> = db
        .query_row(
            "SELECT value FROM meta WHERE key='desktop_synced_v1'",
            [],
            |r| r.get(0),
        )
        .optional()
        .ok()
        .flatten();
    if done.is_some() {
        return;
    }
    let cutoff = crate::now_ms().saturating_sub(SYNC_TTL_MS) as i64;
    let _ = db.execute(
        "UPDATE sessions SET desktop_synced=1 WHERE created_at < ?1",
        [cutoff],
    );
    if let Ok(mut stmt) = db.prepare(
        "SELECT cli_session_id FROM sessions WHERE desktop_synced=0",
    ) {
        if let Ok(ids) = stmt.query_map([], |r| r.get::<_, String>(0)) {
            for cli_id in ids.flatten() {
                if super::index::has_desktop_record(paths, &cli_id) {
                    let _ = db.execute(
                        "UPDATE sessions SET desktop_synced=1 WHERE cli_session_id=?1",
                        [cli_id],
                    );
                }
            }
        }
    }
    let _ = db.execute(
        "INSERT OR REPLACE INTO meta(key,value) VALUES('desktop_synced_v1','1')",
        [],
    );
}

fn migrate_legacy_once(db: &Connection, paths: &Paths) {
    let migrated: Option<String> = db
        .query_row("SELECT value FROM meta WHERE key='legacy_migrated_v1'", [], |r| r.get(0))
        .optional()
        .ok()
        .flatten();
    if migrated.is_some() {
        return;
    }
    let now = crate::now_ms() as i64;
    // 1. Migrate legacy JSON registry (`claude-sessions.json`).
    if let Ok(bytes) = fs::read(&paths.registry) {
        if let Ok(Value::Array(entries)) = serde_json::from_slice::<Value>(&bytes) {
            for e in entries {
                let Some(cli_id) = e["cliSessionId"].as_str().filter(|id| is_uuid(id)) else { continue };
                let Some(cwd) = e["cwd"].as_str().filter(|s| !s.is_empty()) else { continue };
                let model = e["model"].as_str();
                let title = e["title"].as_str().unwrap_or("");
                let group_id = e["groupId"].as_str().filter(|s| !s.is_empty());
                let created = e["createdAt"].as_u64().map(|v| v as i64).unwrap_or(now);
                let _ = db.execute(
                    "INSERT OR IGNORE INTO sessions(cli_session_id,cwd,model,title,group_id,accepted,created_at,updated_at)
                     VALUES(?1,?2,?3,?4,?5,1,?6,?6)",
                    params![cli_id, cwd, model, title, group_id, created],
                );
            }
        }
    }
    // 2. Migrate legacy `headless_requests` and `pending_sync` rows from `claude-native.sqlite`.
    let old_path = legacy_native_db(paths);
    if old_path.is_file() {
        if let Ok(old) = Connection::open_with_flags(&old_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY) {
            let _ = old.busy_timeout(Duration::from_secs(1));
            if let Ok(mut stmt) = old.prepare(
                "SELECT session,cwd,model,title,group_id,digest,accepted,created_at FROM headless_requests",
            ) {
                if let Ok(rows) = stmt.query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, Option<String>>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, Option<String>>(4)?,
                        r.get::<_, Option<String>>(5)?,
                        r.get::<_, i64>(6)? != 0,
                        r.get::<_, i64>(7)?,
                    ))
                }) {
                    for row in rows.flatten() {
                        if !is_uuid(&row.0) || row.1.is_empty() { continue; }
                        let _ = db.execute(
                            "INSERT OR IGNORE INTO sessions(cli_session_id,cwd,model,title,group_id,digest,accepted,created_at,updated_at)
                             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?8)",
                            params![row.0, row.1, row.2, row.3, row.4, row.5, i64::from(row.6), row.7],
                        );
                    }
                }
            }
            if let Ok(mut stmt) = old.prepare("SELECT session,cwd,title,group_id,created_at FROM pending_sync") {
                if let Ok(rows) = stmt.query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, Option<String>>(3)?,
                        r.get::<_, i64>(4)?,
                    ))
                }) {
                    for row in rows.flatten() {
                        if !is_uuid(&row.0) || row.1.is_empty() { continue; }
                        let created_ms = if row.4 < 10_000_000_000 { row.4 * 1000 } else { row.4 };
                        let _ = db.execute(
                            "INSERT OR IGNORE INTO sessions(cli_session_id,cwd,title,group_id,accepted,created_at,updated_at)
                             VALUES(?1,?2,?3,?4,1,?5,?5)",
                            params![row.0, row.1, row.2, row.3, created_ms],
                        );
                    }
                }
            }
        }
    }
    let _ = db.execute("INSERT OR REPLACE INTO meta(key,value) VALUES('legacy_migrated_v1','1')", []);
}

fn row_to_session(r: &rusqlite::Row<'_>) -> rusqlite::Result<StoredSession> {
    Ok(StoredSession {
        cli_session_id: r.get(0)?,
        cwd: r.get(1)?,
        model: r.get(2)?,
        title: r.get(3)?,
        group_id: r.get(4)?,
        permission_mode: r.get(5)?,
        digest: r.get(6)?,
        accepted: r.get::<_, i64>(7)? != 0,
        created_at: r.get::<_, i64>(8)?.max(0) as u64,
        updated_at: r.get::<_, i64>(9)?.max(0) as u64,
    })
}

pub fn list(paths: &Paths) -> Vec<StoredSession> {
    let Ok(db) = open_db(paths) else { return Vec::new() };
    let Ok(mut stmt) = db.prepare(
        "SELECT cli_session_id,cwd,model,title,group_id,permission_mode,digest,accepted,created_at,updated_at
         FROM sessions ORDER BY updated_at DESC LIMIT ?1",
    ) else { return Vec::new() };
    let Ok(rows) = stmt.query_map([MAX_SESSIONS as i64], row_to_session) else { return Vec::new() };
    rows.flatten().collect()
}

pub fn find(paths: &Paths, cli_id: &str) -> Result<Option<StoredSession>, String> {
    if !is_uuid(cli_id) {
        return Ok(None);
    }
    let db = open_db(paths)?;
    db.query_row(
        "SELECT cli_session_id,cwd,model,title,group_id,permission_mode,digest,accepted,created_at,updated_at
         FROM sessions WHERE cli_session_id=?1",
        [cli_id],
        row_to_session,
    )
    .optional()
    .map_err(|_| "无法查询 Claude 会话记录".into())
}

#[allow(clippy::too_many_arguments)]
pub fn begin_create(
    paths: &Paths,
    cli_id: &str,
    cwd: &str,
    model: Option<&str>,
    title: &str,
    group_id: Option<&str>,
    permission_mode: &str,
    digest: &str,
) -> Result<CreateStage, String> {
    let db = open_db(paths)?;
    if let Some(existing) = db
        .query_row(
            "SELECT cli_session_id,cwd,model,title,group_id,permission_mode,digest,accepted,created_at,updated_at
             FROM sessions WHERE cli_session_id=?1",
            [cli_id],
            row_to_session,
        )
        .optional()
        .map_err(|_| "无法检查重复会话请求")?
    {
        let same_digest = existing.digest.as_deref().is_none_or(|d| d == digest);
        if existing.cwd != cwd || existing.group_id.as_deref() != group_id || !same_digest {
            return Err("此发送编号已用于另一条消息或项目".into());
        }
        return Ok(CreateStage::Existing(existing));
    }
    let now = crate::now_ms() as i64;
    let group_synced = i64::from(group_id.is_none_or(|g| g.is_empty()));
    db.execute(
        "INSERT INTO sessions(cli_session_id,cwd,model,title,group_id,permission_mode,digest,accepted,desktop_synced,group_synced,created_at,updated_at)
         VALUES(?1,?2,?3,?4,?5,?6,?7,0,0,?8,?9,?9)",
        params![cli_id, cwd, model, title, group_id, permission_mode, digest, group_synced, now],
    )
    .map_err(|_| "无法登记新建 Claude 会话")?;
    Ok(CreateStage::New)
}

pub fn finish_create(paths: &Paths, cli_id: &str, accepted: bool) -> Result<(), String> {
    let db = open_db(paths)?;
    if accepted {
        let now = crate::now_ms() as i64;
        db.execute(
            "UPDATE sessions SET accepted=1, updated_at=?2 WHERE cli_session_id=?1",
            params![cli_id, now],
        )
        .map_err(|_| "无法确认 Claude 会话创建状态")?;
    } else {
        db.execute("DELETE FROM sessions WHERE cli_session_id=?1 AND accepted=0", [cli_id])
            .map_err(|_| "无法清理未启动的 Claude 会话记录")?;
    }
    Ok(())
}

pub fn touch(paths: &Paths, cli_id: &str) {
    if let Ok(db) = open_db(paths) {
        let _ = db.execute(
            "UPDATE sessions SET updated_at=?2 WHERE cli_session_id=?1",
            params![cli_id, crate::now_ms() as i64],
        );
    }
}

pub fn pending_desktop_sync(paths: &Paths) -> Vec<PendingSync> {
    let Ok(db) = open_db(paths) else { return Vec::new() };
    let cutoff = crate::now_ms().saturating_sub(SYNC_TTL_MS) as i64;
    let Ok(mut stmt) = db.prepare(
        "SELECT cli_session_id,cwd,model,title,group_id,permission_mode,digest,accepted,created_at,updated_at,desktop_synced,group_synced
         FROM sessions
         WHERE accepted=1 AND created_at >= ?2
           AND ((desktop_synced=0 AND sync_attempts < ?1)
                OR (group_id IS NOT NULL AND group_id != '' AND group_synced=0 AND group_attempts < ?1))
         ORDER BY created_at ASC LIMIT 20",
    ) else { return Vec::new() };
    let Ok(rows) = stmt.query_map(params![MAX_SYNC_ATTEMPTS as i64, cutoff], |r| {
        Ok(PendingSync {
            session: row_to_session(r)?,
            desktop_synced: r.get::<_, i64>(10)? != 0,
            group_synced: r.get::<_, i64>(11)? != 0,
        })
    }) else {
        return Vec::new();
    };
    rows.flatten().collect()
}

pub fn mark_desktop_synced(paths: &Paths, cli_id: &str) {
    if let Ok(db) = open_db(paths) {
        let _ = db.execute("UPDATE sessions SET desktop_synced=1 WHERE cli_session_id=?1", [cli_id]);
    }
}

pub fn record_sync_attempt(paths: &Paths, cli_id: &str) {
    if let Ok(db) = open_db(paths) {
        let _ = db.execute(
            "UPDATE sessions
             SET sync_attempts = sync_attempts + 1,
                 desktop_synced = CASE WHEN sync_attempts + 1 >= ?2 THEN 1 ELSE desktop_synced END
             WHERE cli_session_id=?1",
            params![cli_id, MAX_SYNC_ATTEMPTS as i64],
        );
    }
}

pub fn mark_group_synced(paths: &Paths, cli_id: &str) {
    if let Ok(db) = open_db(paths) {
        let _ = db.execute("UPDATE sessions SET group_synced=1 WHERE cli_session_id=?1", [cli_id]);
    }
}

pub fn record_group_attempt(paths: &Paths, cli_id: &str) {
    if let Ok(db) = open_db(paths) {
        let _ = db.execute(
            "UPDATE sessions
             SET group_attempts = group_attempts + 1,
                 group_synced = CASE WHEN group_attempts + 1 >= ?2 THEN 1 ELSE group_synced END
             WHERE cli_session_id=?1",
            params![cli_id, MAX_SYNC_ATTEMPTS as i64],
        );
    }
}

pub fn clean_title(text: &str) -> String {
    let cleaned: String = text
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .filter(|c| !c.is_control())
        .take(60)
        .collect();
    if cleaned.is_empty() { "图片".to_string() } else { cleaned }
}

pub fn session_to_raw(entry: &StoredSession) -> Value {
    json!({
        "sessionId": format!("cli:{}", entry.cli_session_id),
        "cliSessionId": entry.cli_session_id,
        "cwd": entry.cwd,
        "model": entry.model,
        "title": entry.title,
        "groupId": entry.group_id,
        "permissionMode": entry.permission_mode,
        "createdAt": entry.created_at,
        "lastActivityAt": entry.updated_at,
    })
}
