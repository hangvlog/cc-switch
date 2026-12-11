//! Initialize the official CLI using a local-only command, close it, and then
//! deliver the first real message to the sole writer owned by Claude Desktop.
use super::{gateway, inbox, index, message, native_approval, runner, Claude};
use rusqlite::{params, OptionalExtension};
use serde_json::{json, Value};
use std::{
    io::Write,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

pub(super) fn clean_title(text: &str) -> String {
    let cleaned: String = text
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .filter(|c| !c.is_control())
        .take(60)
        .collect();
    if cleaned.is_empty() {
        "图片".to_string()
    } else {
        cleaned
    }
}

fn seed(launch: runner::Launch, sid: &str, title: &str) -> Result<(), String> {
    let mut process = Command::new(launch.cli)
        .args(launch.args)
        .args(["--name", title])
        .current_dir(launch.cwd)
        .env_clear()
        .envs(launch.env)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| "无法初始化 Claude 会话")?;
    let deadline = Instant::now() + Duration::from_secs(12);
    let result = (|| {
        let mut stdin = process.stdin.take().ok_or("无法初始化 Claude 会话")?;
        writeln!(stdin,"{}",json!({"type":"user","uuid":uuid::Uuid::new_v4().to_string(),"session_id":sid,"parent_tool_use_id":null,
            "message":{"role":"user","content":format!("/rename {title}")}})).map_err(|_|"Claude 未收到会话名")?;
        drop(stdin);
        while Instant::now() < deadline {
            if let Some(status) = process
                .try_wait()
                .map_err(|_| "无法核对 Claude 初始化状态")?
            {
                return if status.success() {
                    Ok(())
                } else {
                    Err("Claude 未完成会话初始化".into())
                };
            }
            std::thread::sleep(Duration::from_millis(60));
        }
        Err("Claude 初始化会话超时".into())
    })();
    if result.is_err() {
        let _ = process.kill();
        let _ = process.wait();
    }
    result
}

impl Claude {
    pub(super) fn create_native(
        &self,
        id: &str,
        cwd: &str,
        target_group: Option<(&str, &str)>,
        msg: &message::Message,
        gateway: &gateway::Gateway,
        model: &str,
    ) -> Result<Value, String> {
        let _guard = self.create_lock.lock().map_err(|_| "会话创建状态不可用")?;
        // The UUID from the phone is also the persistent idempotency key.
        let sid = id;
        let thread = format!("local_{sid}");
        let existing = index::find_transcript(&self.paths, sid, cwd);
        // Another create may have completed while this caller waited on the mutex.
        if super::pending_sync::headless_request(&self.paths, id)?.is_some() {
            drop(_guard);
            return self.create_headless(id, cwd, target_group, msg, gateway, model);
        }
        let has_state = existing.is_some()
            || index::creation_writer(&self.paths, sid)?.is_some()
            || index::imported_session(&self.paths, sid)?.is_some();
        let owned = native_approval::owns(&self.paths, sid, cwd);
        if has_state && !owned {
            return Err("此请求编号已被其他 Claude 会话使用".into());
        }
        #[cfg(target_os = "macos")]
        if !has_state {
            super::native_mode::preflight_create(
                &self.paths,
                cwd,
                target_group.is_some(),
                self.page_bridge.is_connected(),
            )?;
        }
        if !owned {
            native_approval::prepare(&self.paths, cwd, sid)?;
        }
        let db = rusqlite::Connection::open(native_approval::database(&self.paths))
            .map_err(|_| "无法检查会话回执")?;
        db.execute_batch("CREATE TABLE IF NOT EXISTS deliveries(session TEXT PRIMARY KEY,text_digest TEXT NOT NULL,sent INTEGER NOT NULL DEFAULT 0);").map_err(|_|"无法检查发送记录")?;
        use sha2::{Digest, Sha256};
        let digest = format!("{:x}", Sha256::digest(msg.content().to_string().as_bytes()));
        db.execute(
            "INSERT OR IGNORE INTO deliveries(session,text_digest) VALUES(?,?)",
            params![sid, digest],
        )
        .map_err(|_| "无法登记发送请求")?;
        let (prior, sent): (String, bool) = db
            .query_row(
                "SELECT text_digest,sent FROM deliveries WHERE session=?",
                [sid],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .ok()
            .flatten()
            .ok_or("无法检查发送回执")?;
        if prior != digest {
            return Err("此发送编号已用于另一条消息".into());
        }
        let group_id = target_group.map(|(gid, _)| gid);
        let receipt = |recorded: bool| json!({"threadId":thread,"turnId":id,"groupId":group_id,"accepted":true,"deliveredTo":"desktop","recorded":recorded});
        if sent {
            if let Some(r) = self.turns.receipt(id).filter(|r| r["threadId"] == thread && (r["recorded"] == true || r["deliveredTo"].is_null())) {
                return Ok(r);
            }
            return if existing.as_deref().is_some_and(|f| inbox::recorded(f, id)) {
                Ok(receipt(true))
            } else {
                Err("上次发送尚未在 Claude 桌面记录，打开对应会话核对后再发送".into())
            };
        }
        if owned {
            native_approval::prepare(&self.paths, cwd, sid)?;
        }
        let seed_title = clean_title(&msg.text);
        let mut seed_result = Ok(());
        if existing.is_none() && index::creation_writer(&self.paths, sid)?.is_none() && index::imported_session(&self.paths,sid)?.is_none() {
            let launch = self.launch(
                gateway,
                cwd,
                ["--session-id", sid],
                model,
                None,
                None,
            )?;
            seed_result = seed(launch, sid, &seed_title);
            // A failed (or timed-out) CLI may already have flushed /rename.
            // Keep its import intent without treating the real message as sent.
            if let Err(error) = &seed_result {
                if index::find_transcript(&self.paths, sid, cwd).is_none() {
                    return Err(error.clone());
                }
            }
        }
        if index::imported_session(&self.paths, sid)?.is_none() {
            super::pending_sync::enqueue(&self.paths, sid, cwd, &seed_title, group_id, target_group.map(|g| g.1), false)?;
            self.sync_wake.notify();
        }
        seed_result?;
        let mut may_open = true;
        #[cfg(target_os = "macos")]
        let mut ui_guard: Option<super::native_mode::UiGuard> = None;
        let mut opened_here = false;
        let mut session_seen_at: Option<Instant> = None;
        let end = Instant::now() + Duration::from_secs(12);
        let (mut live, session) = loop {
            let session = index::imported_session(&self.paths, sid)?;
            if session.as_ref().is_some_and(|s| s.id != thread || s.cwd != cwd || s.archived) {
                return Err("Claude 桌面的会话与手机请求不匹配，首条消息尚未发送".into());
            }
            if session.is_some() && session_seen_at.is_none() {
                session_seen_at = Some(Instant::now());
            }
            match index::creation_writer(&self.paths, sid)? {
                Some(writer) => {
                    // Desktop can publish its process before its index or inbox.
                    // Once observed, never navigate to replace it on this attempt.
                    may_open = false;
                    if writer.host.as_deref() != Some(&thread) {
                        return Err("此会话正由其他 Claude 进程持有，首条消息尚未发送".into());
                    }
                    if let Some(session) = session {
                        if writer.socket.is_some() {
                            break (Some(writer), session);
                        }
                    }
                }
                None if may_open => {
                    let imported_via_bridge = self.page_bridge.is_connected()
                        && self.page_bridge.resume_cli_session(sid).is_ok();
                    if !imported_via_bridge {
                        #[cfg(target_os = "macos")]
                        {
                            let mut guard = super::native_mode::UiGuard::capture();
                            if !guard.can_navigate() { return Err("Claude 窗口已切换，首条消息尚未发送，可用同一请求重试".into()); }
                            (self.adopter)(sid)?;
                            guard.mark_navigated(thread.clone());
                            ui_guard = Some(guard);
                        }
                        #[cfg(not(target_os = "macos"))]
                        (self.adopter)(sid)?;
                        opened_here = true;
                    }
                    may_open = false;
                }
                None => {
                    // When Claude Desktop's CliGovernor is at its warm-process cap,
                    // import succeeds and registers the sidebar row without warming
                    // a live CLI writer. After a brief grace window, proceed with
                    // the registered native session and fall back to CLI resume.
                    if let Some(session) = session {
                        if session_seen_at.is_some_and(|t| t.elapsed() >= Duration::from_millis(2500)) {
                            break (None, session);
                        }
                    }
                }
            }
            if Instant::now() >= end {
                return Err("Claude 桌面会话尚未就绪，首条消息尚未发送".into());
            }
            std::thread::sleep(Duration::from_millis(150));
        };
        if session
            .model
            .as_deref()
            .is_some_and(|actual| {
                actual.trim_end_matches("[1m]") != model.trim_end_matches("[1m]")
            })
        {
            return Err("Claude 桌面采用了不同的模型，首条消息尚未发送".into());
        }
        #[cfg(target_os = "macos")]
        if super::permission_mode(&self.paths, session.permission_mode.as_deref()) == "bypassPermissions" {
            if let Some(reason) = inbox::blocked_reason(inbox::inbound(&self.paths, cwd, Some("bypassPermissions"))) {
                return Err(reason.into());
            }
            super::native_mode::ensure_in_place(&self.paths, &self.page_bridge, &session, opened_here)?;
        }
        #[cfg(target_os = "macos")]
        if let Some((gid, section_name)) = target_group {
            if super::native_mode::assign_section(&self.paths, &self.page_bridge, &session, gid, &seed_title, opened_here).is_err() {
                // Never abort sending the user's message after the native session is ready;
                // defer the sidebar section move so the background reconciler finishes it cleanly.
                super::pending_sync::enqueue(
                    &self.paths,
                    sid,
                    cwd,
                    &seed_title,
                    Some(gid),
                    Some(section_name),
                    false,
                )?;
                self.sync_wake.notify();
            }
        }
        #[cfg(target_os = "macos")]
        if let Some(mut guard) = ui_guard.take() {
            guard.restore();
        }
        if live.is_none() {
            if let Some(writer) = index::creation_writer(&self.paths, sid)? {
                if writer.host.as_deref() != Some(&thread) {
                    return Err("此会话正由其他 Claude 进程持有，首条消息尚未发送".into());
                }
                if writer.socket.is_some() {
                    live = Some(writer);
                }
            }
        }
        let transcript = session.transcript.ok_or("Claude 桌面没有新会话的记录")?;
        if let Some(writer) = live {
            if let Some(reason) = inbox::blocked_reason(inbox::inbound(
                &self.paths,
                cwd,
                session.permission_mode.as_deref(),
            )) {
                return Err(reason.into());
            }
            let text = msg.peer_text()?;
            // A stale socket did not receive any bytes. If the writer already exited,
            // fall through to CLI resume; if it is still alive, surface the error without dual-writing.
            match inbox::connect(&writer) {
                Ok(stream) => {
                    let changed = db
                        .execute(
                            "UPDATE deliveries SET sent=1 WHERE session=? AND sent=0",
                            [sid],
                        )
                        .map_err(|_| "无法确认发送状态")?;
                    if changed != 1 {
                        return Err("同一条消息正在发送".into());
                    }
                    inbox::send_connected(stream, &self.paths, &writer, id, &text)?;
                    for _ in 0..45 {
                        if inbox::recorded(&transcript, id) {
                            let ok = receipt(true);
                            self.turns.remember(id, &ok);
                            return Ok(ok);
                        }
                        std::thread::sleep(Duration::from_millis(120));
                    }
                    let ok = receipt(false);
                    self.turns.remember(id, &ok);
                    return Ok(ok);
                }
                Err(err) => {
                    if index::creation_writer(&self.paths, sid)?.is_some() {
                        return Err(err);
                    }
                }
            }
        }
        let launch = self.launch(
            gateway,
            cwd,
            ["--resume", &session.cli_id],
            model,
            session.permission_mode.as_deref(),
            session.cli_version.as_deref(),
        )?;
        let changed = db
            .execute(
                "UPDATE deliveries SET sent=1 WHERE session=? AND sent=0",
                [sid],
            )
            .map_err(|_| "无法确认发送状态")?;
        if changed != 1 {
            return Err("同一条消息正在发送".into());
        }
        let queued_msg = super::runner::QueuedMessage {
            request_id: id.into(),
            text: msg.text.clone(),
            image_ids: msg.image_ids(),
            content: msg.content(),
            created_at: crate::now_ms(),
        };
        let started = self.turns.start(
            &self.events,
            &session.cli_id,
            &thread,
            queued_msg,
            launch.clone(),
            launch,
            None,
        );
        match started {
            Ok(mut ok) => {
                ok["groupId"] = json!(group_id);
                self.turns.remember(id, &ok);
                Ok(ok)
            }
            Err(err) => {
                let _ = db.execute("UPDATE deliveries SET sent=0 WHERE session=?", [sid]);
                Err(err)
            }
        }
    }

    /// Run a phone-created session immediately via the official CLI when macOS UI
    /// automation is unavailable (for example while the Mac screen is locked or
    /// Claude Desktop is closed/minimized), then reconcile into Claude Desktop
    /// once the session is idle and the UI is accessible.
    pub(super) fn create_headless(
        &self,
        id: &str,
        cwd: &str,
        target_group: Option<(&str, &str)>,
        msg: &message::Message,
        gateway: &gateway::Gateway,
        model: &str,
    ) -> Result<Value, String> {
        let _guard = self.create_lock.lock().map_err(|_| "会话创建状态不可用")?;
        use sha2::{Digest, Sha256};
        let digest = format!("{:x}", Sha256::digest(msg.content().to_string().as_bytes()));
        let group_id = target_group.map(|(gid, _)| gid);
        if let Some(previous) = super::pending_sync::headless_request(&self.paths, id)? {
            if previous.cwd != cwd || previous.digest != digest || previous.group_id.as_deref() != group_id {
                return Err("此发送编号已用于另一条消息或项目".into());
            }
            if let Some(receipt) = self.turns.receipt(id) { return Ok(receipt); }
            if !previous.accepted && !index::find_transcript(&self.paths, id, cwd).is_some_and(|f| inbox::recorded(&f, id)) {
                return Err("上次发送状态尚未确认，请核实转录后再发送".into());
            }
            let thread = index::imported_session(&self.paths, id)?.map(|s| s.id).unwrap_or_else(|| format!("cli:{id}"));
            return Ok(json!({"threadId":thread,"turnId":id,"groupId":group_id,"accepted":true}));
        }
        if let Some(legacy) = index::legacy_registry(&self.paths)?.iter().find(|e| e["cliSessionId"] == id) {
            if legacy["cwd"] != cwd { return Err("此发送编号已用于另一项目".into()); }
            if let Some(receipt) = self.turns.receipt(id) { return Ok(receipt); }
            let thread_id = index::imported_session(&self.paths, id)?.map(|s| s.id).unwrap_or_else(|| format!("cli:{id}"));
            let receipt = json!({"threadId":thread_id,"turnId":id,"groupId":group_id,"accepted":true});
            self.turns.remember(id, &receipt);
            return Ok(receipt);
        }
        if index::find_transcript(&self.paths, id, cwd).is_some()
            || index::creation_writer(&self.paths, id)?.is_some() || index::imported_session(&self.paths,id)?.is_some() {
            return Err("此请求编号已被其他 Claude 会话使用".into());
        }
        let title = clean_title(&msg.text);
        let _ = native_approval::prepare(&self.paths, cwd, id);
        let mut launch = self.launch(gateway, cwd, ["--session-id", id], model, None, None)?;
        launch.args.push("--name".into());
        launch.args.push(title.clone());
        let resume_launch = self.launch(gateway, cwd, ["--resume", id], model, None, None)?;
        let thread_id = format!("cli:{id}");
        #[cfg(target_os = "macos")]
        let needs_bypass = super::permission_mode(&self.paths, None) == "bypassPermissions"
            && (!self
                .paths
                .app_data
                .as_ref()
                .is_some_and(|b| b.join("claude_desktop_config.json").is_file())
                || super::native_mode::opted_in_any(&self.paths));
        #[cfg(not(target_os = "macos"))]
        let needs_bypass = false;
        let queued_msg = runner::QueuedMessage {
            request_id: id.into(),
            text: msg.text.clone(),
            image_ids: msg.image_ids(),
            content: msg.content(),
            created_at: crate::now_ms(),
        };
        let wake = self.sync_wake.clone();
        let after: runner::AfterExit = Box::new(move || {
            wake.notify();
        });
        super::pending_sync::stage_headless(&self.paths, id, cwd, model, &title, target_group, needs_bypass, &digest)?;
        let started = self.turns.start(&self.events, id, &thread_id, queued_msg, launch, resume_launch, Some(after));
        self.sync_wake.notify();
        super::pending_sync::finish_headless(&self.paths, id, started.is_ok())?;
        let mut receipt = started?;
        receipt["groupId"] = json!(group_id);
        self.turns.remember(id, &receipt);
        Ok(receipt)
    }
}

pub(super) fn delivery_not_sent(paths: &super::Paths, sid: &str) -> bool {
    if !index::is_uuid(sid) {
        return true;
    }
    match super::pending_sync::headless_request(paths, sid) {
        Ok(Some(_)) | Err(_) => return false,
        Ok(None) => (),
    }
    if index::read_registry(paths)
        .iter()
        .any(|e| e["cliSessionId"] == sid)
    {
        return false;
    }
    let db_path = native_approval::database(paths);
    if !db_path.is_file() {
        return true;
    }
    let Ok(db) = rusqlite::Connection::open(&db_path) else {
        return false;
    };
    let sent: Option<i64> = db
        .query_row("SELECT sent FROM deliveries WHERE session=?", [sid], |r| r.get(0))
        .optional()
        .ok()
        .flatten();
    sent != Some(1)
}
