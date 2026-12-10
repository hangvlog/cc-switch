use super::{native_approval, Paths, PendingEntry};
use rusqlite::{params, Connection};
use std::{collections::HashMap, fs, os::unix::fs::OpenOptionsExt, time::Duration};

pub(super) fn now_secs() -> i64 {
    (crate::now_ms() / 1000) as i64
}

pub(super) fn open_db(paths: &Paths, create: bool) -> Result<Option<Connection>, String> {
    let file = native_approval::database(paths);
    if !create {
        match file.metadata() {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Ok(meta) if meta.is_file() => (),
            _ => return Err("无法读取同步状态库".into()),
        }
    }
    if create {
        if let Some(parent) = file.parent() {
            fs::create_dir_all(parent).map_err(|_| "无法创建账户目录")?;
        }
        fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(&file)
            .map_err(|_| "无法创建同步状态库")?;
    }
    let db = Connection::open(&file).map_err(|_| "无法打开同步状态库")?;
    db.busy_timeout(Duration::from_secs(2))
        .map_err(|_| "同步状态库繁忙")?;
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

pub(in crate::claude) fn enqueue(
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
    upsert(&db, sid, cwd, title, group_id, group_name, needs_bypass)
}

pub(super) fn upsert(
    db: &Connection,
    sid: &str,
    cwd: &str,
    title: &str,
    group_id: Option<&str>,
    group_name: Option<&str>,
    needs_bypass: bool,
) -> Result<(), String> {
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
        params![sid, cwd, title, group_id, group_name, i64::from(needs_bypass), now_secs()],
    )
    .map_err(|_| "无法登记后台同步任务")?;
    Ok(())
}

pub(super) fn remove(paths: &Paths, sid: &str) -> bool {
    open_db(paths, false).is_ok_and(|db| {
        db.is_none_or(|db| {
            db.execute("DELETE FROM pending_sync WHERE session=?1", [sid])
                .is_ok()
        })
    })
}

#[cfg(test)]
pub(in crate::claude) fn has_any(paths: &Paths) -> bool {
    let Ok(Some(db)) = open_db(paths, false) else {
        return false;
    };
    db.query_row("SELECT EXISTS(SELECT 1 FROM pending_sync)", [], |r| {
        r.get::<_, bool>(0)
    })
    .unwrap_or(false)
}

/// Overlay target `groupId` for sessions whose desktop sidebar move is still queued
/// (for example while the Mac is locked) so mobile keeps showing them in the chosen section.
pub(in crate::claude) fn group_overlays(paths: &Paths) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let Ok(Some(db)) = open_db(paths, false) else {
        return map;
    };
    let Ok(mut stmt) = db.prepare(
        "SELECT session, group_id FROM pending_sync WHERE group_id IS NOT NULL AND group_id != ''",
    ) else {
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

pub(super) fn backoff_secs(attempts: i64) -> i64 {
    match attempts {
        0 => 0,
        1 => 5,
        2 => 15,
        3 => 30,
        4 => 60,
        5..=19 => 120,
        _ => 900,
    }
}

pub(super) fn list_all(paths: &Paths) -> Result<Vec<PendingEntry>, String> {
    let Some(db) = open_db(paths, false)? else {
        return Ok(Vec::new());
    };
    let mut stmt = db
        .prepare(
            "SELECT session,cwd,title,group_id,group_name,needs_bypass,attempts,last_attempt_at
         FROM pending_sync ORDER BY created_at ASC",
        )
        .map_err(|_| "无法读取同步队列")?;
    let rows = stmt
        .query_map([], |r| {
            Ok(PendingEntry {
                session: r.get(0)?,
                cwd: r.get(1)?,
                title: r.get(2)?,
                group_id: r.get(3)?,
                group_name: r.get(4)?,
                needs_bypass: r.get(5)?,
                attempts: r.get(6)?,
                last_attempt_at: r.get(7)?,
            })
        })
        .map_err(|_| "无法读取同步队列")?;
    rows.collect::<Result<_, _>>()
        .map_err(|_| "无法读取同步任务".into())
}

pub(super) fn mark_attempt(paths: &Paths, sid: &str, now: i64) {
    if let Ok(Some(db)) = open_db(paths, false) {
        let _ = db.execute(
            "UPDATE pending_sync SET attempts=attempts+1, last_attempt_at=?2 WHERE session=?1",
            params![sid, now],
        );
    }
}
