//! Keep the idempotency receipt and deferred import in the same SQLite
//! transaction before handing bytes to a CLI. Old clients used a JSON registry.
use super::super::{native_create::clean_title, sidebar};
use super::{index, open_db, upsert, Paths};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};

pub(in crate::claude) struct HeadlessRequest {
    pub digest: String,
    pub cwd: String,
    pub accepted: bool,
    pub group_id: Option<String>,
}

fn schema(db: &Connection) -> Result<(), String> {
    db.execute_batch("CREATE TABLE IF NOT EXISTS headless_requests(
        session TEXT PRIMARY KEY, cwd TEXT NOT NULL, model TEXT NOT NULL, title TEXT NOT NULL,
        group_id TEXT, digest TEXT NOT NULL, created_ms INTEGER NOT NULL, accepted INTEGER NOT NULL DEFAULT 0
    )").map_err(|_| "无法初始化手机发送记录".into())
}

pub(in crate::claude) fn headless_request(
    paths: &Paths,
    sid: &str,
) -> Result<Option<HeadlessRequest>, String> {
    let Some(db) = open_db(paths, false)? else {
        return Ok(None);
    };
    schema(&db)?;
    db.query_row(
        "SELECT digest,cwd,accepted,group_id FROM headless_requests WHERE session=?",
        [sid],
        |r| {
            Ok(HeadlessRequest {
                digest: r.get(0)?,
                cwd: r.get(1)?,
                accepted: r.get(2)?,
                group_id: r.get(3)?,
            })
        },
    )
    .optional()
    .map_err(|_| "无法核实手机发送记录".into())
}

pub(in crate::claude) fn stage_headless(
    paths: &Paths,
    sid: &str,
    cwd: &str,
    model: &str,
    title: &str,
    group: Option<(&str, &str)>,
    bypass: bool,
    digest: &str,
) -> Result<(), String> {
    let mut db = open_db(paths, true)?.ok_or("无法打开同步队列")?;
    schema(&db)?;
    let tx = db.transaction().map_err(|_| "无法登记手机发送请求")?;
    let gid = group.map(|g| g.0);
    tx.execute("INSERT INTO headless_requests(session,cwd,model,title,group_id,digest,created_ms) VALUES(?,?,?,?,?,?,?)",
        params![sid,cwd,model,title,gid,digest,crate::now_ms() as i64]).map_err(|_| "无法登记手机发送请求")?;
    upsert(&tx, sid, cwd, title, gid, group.map(|g| g.1), bypass)?;
    tx.commit().map_err(|_| "无法保存手机发送请求".into())
}

pub(in crate::claude) fn finish_headless(
    paths: &Paths,
    sid: &str,
    started: bool,
) -> Result<(), String> {
    let mut db = open_db(paths, false)?.ok_or("找不到手机发送记录")?;
    let tx = db.transaction().map_err(|_| "无法更新手机发送记录")?;
    if started {
        tx.execute(
            "UPDATE headless_requests SET accepted=1 WHERE session=?",
            [sid],
        )
    } else {
        tx.execute("DELETE FROM pending_sync WHERE session=?", [sid])
            .map_err(|_| "无法撤销同步任务")?;
        tx.execute(
            "DELETE FROM headless_requests WHERE session=? AND accepted=0",
            [sid],
        )
    }
    .map_err(|_| "无法更新手机发送记录")?;
    tx.commit().map_err(|_| "无法保存手机发送结果".into())
}

pub(in crate::claude) fn registry_entries(paths: &Paths) -> Result<Vec<Value>, String> {
    let Some(db) = open_db(paths, false)? else {
        return Ok(vec![]);
    };
    schema(&db)?;
    let mut stmt = db
        .prepare("SELECT session,cwd,model,title,group_id,created_ms FROM headless_requests")
        .map_err(|_| "无法读取手机会话")?;
    let rows = stmt.query_map([], |r| Ok(json!({"cliSessionId":r.get::<_,String>(0)?, "cwd":r.get::<_,String>(1)?,
        "model":r.get::<_,String>(2)?, "title":r.get::<_,String>(3)?, "groupId":r.get::<_,Option<String>>(4)?,
        "createdAt":r.get::<_,i64>(5)?}))).map_err(|_| "无法读取手机会话")?;
    rows.collect::<Result<_, _>>()
        .map_err(|_| "无法读取手机会话".into())
}

pub(in crate::claude) fn recover_registry(paths: &Paths) -> Result<(), String> {
    let entries = index::legacy_registry(paths)?;
    if entries.is_empty() {
        return Ok(());
    }
    let layout = sidebar::read(paths.app_data.as_deref());
    let mut db = open_db(paths, true)?.ok_or("无法打开同步队列")?;
    for e in entries {
        let (Some(sid), Some(cwd)) = (
            e["cliSessionId"].as_str().filter(|v| index::is_uuid(v)),
            e["cwd"].as_str(),
        ) else {
            continue;
        };
        if index::find_transcript(paths, sid, cwd).is_none()
            || index::imported_session(paths, sid)?.is_some()
        {
            continue;
        }
        let gid = e["groupId"].as_str();
        let title = clean_title(e["title"].as_str().unwrap_or(""));
        let tx = db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|_| "同步队列繁忙")?;
        let exists: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM pending_sync WHERE session=?)",
                [sid],
                |r| r.get(0),
            )
            .map_err(|_| "无法核实同步队列")?;
        if !exists {
            // Legacy JSON stores a group ID, but no permission-mode intent.
            upsert(
                &tx,
                sid,
                cwd,
                &title,
                gid,
                gid.and_then(|id| layout.manual_section_name(id)),
                false,
            )?;
        }
        tx.commit().map_err(|_| "无法恢复手机会话")?;
    }
    Ok(())
}
