//! Headless Claude turn creation and continuation handlers (`claude/thread/create`, `claude/turn/start`).
use super::{gateway, inbox, index, message, permission_mode, request_id, runner, sidebar, store, Claude};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

impl Claude {
    pub(super) fn launch(
        &self,
        gateway: &gateway::Gateway,
        cwd: &str,
        session_args: [&str; 2],
        model: Option<&str>,
        mode: Option<&str>,
        pin: Option<&str>,
    ) -> Result<runner::Launch, String> {
        let cli = gateway::cli(&self.paths, pin)?;
        let mut args: Vec<String> = [
            "-p",
            "--verbose",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--permission-prompt-tool",
            "stdio",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        args.extend(session_args.iter().map(|s| s.to_string()));
        if let Some(model) = model {
            args.extend(["--model".into(), model.into()]);
        }
        args.extend([
            "--permission-mode".into(),
            permission_mode(&self.paths, mode).into(),
        ]);
        Ok(runner::Launch {
            cli,
            cwd: PathBuf::from(cwd),
            env: gateway::child_env(gateway),
            args,
        })
    }

    pub(super) fn start(&self, params: &Value) -> Result<Value, String> {
        let id = request_id(params)?;
        if let Some(receipt) = self.turns.receipt(id) {
            return Ok(receipt);
        }
        let message = message::Message::parse(params, &self.attachments)?;
        let _guard = self.create_lock.lock().map_err(|_| "无法核实会话写入进程")?;
        let session = index::resolve(&self.paths, params["threadId"].as_str().unwrap_or(""))?;
        let queued_msg = runner::QueuedMessage {
            request_id: id.into(),
            text: message.text.clone(),
            image_ids: message.image_ids(),
            content: message.content(),
            created_at: crate::now_ms(),
        };
        if let Some(receipt) = self.turns.enqueue(&self.events, &session.cli_id, queued_msg.clone())? {
            return Ok(receipt);
        }
        if session.transcript.is_none() {
            return Err("电脑上没有这个会话的记录".into());
        }
        if let Some(live) = session.live.as_ref() {
            match self.deliver(&session, live, id, &message.peer_text()?) {
                Ok(receipt) => return Ok(receipt),
                Err(err) => {
                    let still_live = index::resolve(&self.paths, &session.id)
                        .ok()
                        .and_then(|s| s.live)
                        .is_some();
                    if still_live || !err.contains("无法连接") {
                        return Err(err);
                    }
                }
            }
        }
        let gateway = gateway::gateway(&self.paths)?;
        let model = gateway.select_model(None, session.model.as_deref())?;
        let launch = self.launch(
            &gateway,
            &session.cwd,
            ["--resume", &session.cli_id],
            model.as_deref(),
            session.permission_mode.as_deref(),
            session.cli_version.as_deref(),
        )?;
        let paths = self.paths.clone();
        let cli_id = session.cli_id.clone();
        let needs_adopt = !session.id.starts_with("local_");
        let adopter = self.adopter.clone();
        let after: runner::AfterExit = Box::new(move || {
            store::touch(&paths, &cli_id);
            if needs_adopt {
                adopter.notify();
            }
        });
        self.turns.start(
            &self.events,
            &session.cli_id,
            &session.id,
            queued_msg,
            launch.clone(),
            launch,
            Some(after),
        )
    }

    /// Silent UDS inbox delivery for sessions currently held by a live Claude Desktop CLI
    /// process. Never touches Claude Desktop's UI, focus, or windows.
    fn deliver(
        &self,
        session: &index::Session,
        live: &index::Live,
        id: &str,
        text: &str,
    ) -> Result<Value, String> {
        let transcript = session.transcript.as_deref().ok_or("电脑上没有这个会话的记录")?;
        if inbox::recorded(transcript, id) {
            let receipt = json!({
                "threadId": session.id,
                "turnId": id,
                "accepted": true,
                "deliveredTo": "desktop",
                "recorded": true,
            });
            self.turns.remember(id, &receipt);
            return Ok(receipt);
        }
        if live.socket.is_some() {
            let mode = session.permission_mode.as_deref();
            if let Some(reason) = inbox::blocked_reason(inbox::inbound(&self.paths, &session.cwd, mode)) {
                return Err(reason.into());
            }
        }
        inbox::deliver(&self.paths, live, id, text)?;
        let mut recorded = false;
        let polls = if live.status == "busy" { 5 } else { 20 };
        for _ in 0..polls {
            recorded = inbox::recorded(transcript, id);
            if recorded {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(150));
        }
        let receipt = json!({
            "threadId": session.id,
            "turnId": id,
            "accepted": true,
            "deliveredTo": "desktop",
            "recorded": recorded,
        });
        self.turns.remember(id, &receipt);
        Ok(receipt)
    }

    /// Always create phone-initiated sessions headlessly via the official Claude Code CLI.
    /// Zero Claude Desktop UI interaction, identical behavior on macOS/Windows/Linux and
    /// when the screen is locked or Claude Desktop is closed.
    pub(super) fn create(&self, params: &Value) -> Result<Value, String> {
        let id = request_id(params)?;
        if let Some(receipt) = self.turns.receipt(id) {
            return Ok(receipt);
        }
        let message = message::Message::parse(params, &self.attachments)?;
        let sessions = index::sessions(&self.paths, true);
        let layout = sidebar::read(self.paths.app_data.as_deref());
        let group_id = params
            .get("groupId")
            .filter(|v| !v.is_null())
            .map(|v| v.as_str().filter(|s| !s.is_empty()).ok_or("项目分组编号无效"))
            .transpose()?;
        if let Some(gid) = group_id {
            if layout.manual_section_name(gid).is_none() {
                return Err("所选项目分组在电脑上不存在或已隐藏".into());
            }
        }
        let requested_cwd = params["cwd"].as_str().unwrap_or("");
        let resolved_cwd = if !requested_cwd.is_empty() {
            requested_cwd.to_string()
        } else if let Some(gid) = group_id {
            layout
                .section_cwds(gid, &sessions)
                .into_iter()
                .next()
                .ok_or("所选项目分组暂无可用工作目录")?
        } else {
            String::new()
        };
        let cwd = resolved_cwd.as_str();
        if !sessions.iter().any(|s| s.cwd == cwd) || !Path::new(cwd).is_dir() {
            return Err("只能在电脑上已有 Claude 会话的项目目录里新建".into());
        }
        let gateway = gateway::gateway(&self.paths)?;
        let previous = sessions
            .iter()
            .filter(|s| s.cwd == cwd && !s.archived)
            .find_map(|s| s.model.as_deref());
        let explicit = params
            .get("model")
            .filter(|v| !v.is_null())
            .map(|v| v.as_str().ok_or("模型名称必须为字符串"))
            .transpose()?;
        let model = gateway.select_model(explicit, previous)?;
        let _guard = self.create_lock.lock().map_err(|_| "会话创建状态不可用")?;
        if let Some(receipt) = self.turns.receipt(id) {
            return Ok(receipt);
        }
        let digest = format!("{:x}", Sha256::digest(message.content().to_string().as_bytes()));
        let title = store::clean_title(&message.text);
        let mode = permission_mode(&self.paths, None);
        let thread_id = format!("cli:{id}");
        match store::begin_create(
            &self.paths,
            id,
            cwd,
            model.as_deref(),
            &title,
            group_id,
            mode,
            &digest,
        )? {
            store::CreateStage::Existing(existing) => {
                if !existing.accepted
                    && !index::find_transcript(&self.paths, id, cwd)
                        .is_some_and(|f| inbox::recorded(&f, id))
                {
                    return Err("上次发送状态尚未确认，请核实转录后再发送".into());
                }
                let receipt = json!({
                    "threadId": thread_id,
                    "turnId": id,
                    "groupId": group_id,
                    "accepted": true,
                });
                self.turns.remember(id, &receipt);
                return Ok(receipt);
            }
            store::CreateStage::New => {
                if index::find_transcript(&self.paths, id, cwd).is_some()
                    || index::live_processes(&self.paths).contains_key(id)
                {
                    let _ = store::finish_create(&self.paths, id, false);
                    return Err("此请求编号已被其他 Claude 会话使用".into());
                }
            }
        }
        let mut launch = self.launch(&gateway, cwd, ["--session-id", id], model.as_deref(), None, None)?;
        launch.args.push("--name".into());
        launch.args.push(title);
        let resume_launch =
            self.launch(&gateway, cwd, ["--resume", id], model.as_deref(), None, None)?;
        let queued_msg = runner::QueuedMessage {
            request_id: id.into(),
            text: message.text.clone(),
            image_ids: message.image_ids(),
            content: message.content(),
            created_at: crate::now_ms(),
        };
        let paths = self.paths.clone();
        let cli_id = id.to_string();
        let adopter = self.adopter.clone();
        let after: runner::AfterExit = Box::new(move || {
            store::touch(&paths, &cli_id);
            adopter.notify();
        });
        let started = self.turns.start(
            &self.events,
            id,
            &thread_id,
            queued_msg,
            launch,
            resume_launch,
            Some(after),
        );
        store::finish_create(&self.paths, id, started.is_ok())?;
        let mut receipt = started?;
        receipt["groupId"] = json!(group_id);
        self.turns.remember(id, &receipt);
        Ok(receipt)
    }
}
