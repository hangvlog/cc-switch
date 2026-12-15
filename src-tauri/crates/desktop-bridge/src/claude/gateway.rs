//! Resolves how headless Claude Code CLI turns reach the model and binary:
//! 1) Prefer Claude Desktop's applied third-party gateway profile (written by CC Switch / ClawKit)
//!    and pinned `claude-code/<version>/<hash>/` CLI binary.
//! 2) Gracefully fall back to native Claude Code CLI auth and PATH binary when Claude Desktop
//!    is not installed or not configured in gateway mode.
use super::index::Paths;
use serde_json::Value;
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::OnceLock,
    time::{Duration, Instant},
};

pub struct Gateway {
    pub base_url: Option<String>,
    pub token: Option<String>,
    pub models: Vec<Model>,
    pub source: &'static str,
}

pub struct Model {
    pub name: String,
    supports_1m: bool,
    prefer_1m: bool,
}

fn valid_model(name: &str) -> bool {
    !name.is_empty()
        && name.len() < 200
        && !name.starts_with('-')
        && !name.chars().any(|c| c.is_control() || c.is_whitespace())
}

impl Gateway {
    /// Choose the model for a headless CLI turn.
    /// In gateway mode, constrain to the desktop gateway's configured models so unrelated
    /// CLI settings never route to an invalid model. In native mode, return `None` when
    /// unspecified so the official CLI uses its own active default.
    pub fn select_model(&self, explicit: Option<&str>, previous: Option<&str>) -> Result<Option<String>, String> {
        let supported = |id: &str| {
            valid_model(id)
                && (self.models.is_empty()
                    || self.models.iter().any(|m| {
                        m.name == id || (m.supports_1m && id.strip_suffix("[1m]") == Some(&m.name))
                    }))
        };
        if let Some(id) = explicit {
            return supported(id)
                .then(|| Some(id.to_owned()))
                .ok_or_else(|| "选择的模型不在当前 Claude 网关配置中或名称无效".into());
        }
        if let Some(id) = previous.filter(|id| supported(id)) {
            return Ok(Some(id.to_owned()));
        }
        if let Some(first) = self.models.first() {
            let name = if first.prefer_1m {
                format!("{}[1m]", first.name)
            } else {
                first.name.clone()
            };
            return Ok(Some(name));
        }
        if self.source == "desktop-gateway" {
            return Err("请先在 Claude 桌面端为此项目选择模型，或在网关配置中指定模型".into());
        }
        Ok(None)
    }
}

fn read_json(path: &Path) -> Option<Value> {
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

pub fn gateway(paths: &Paths) -> Result<Gateway, String> {
    if let Some(app_data) = paths.app_data.as_ref() {
        let library = app_data.join("configLibrary");
        if let Some(applied) = read_json(&library.join("_meta.json"))
            .and_then(|meta| meta["appliedId"].as_str().filter(|id| super::index::is_uuid(id)).map(String::from))
        {
            if let Some(profile) = read_json(&library.join(format!("{applied}.json"))) {
                if profile["inferenceProvider"] == "gateway" {
                    let base_url = profile["inferenceGatewayBaseUrl"]
                        .as_str()
                        .filter(|u| u.starts_with("http"))
                        .ok_or("网关地址缺失")?;
                    let token = profile["inferenceGatewayApiKey"]
                        .as_str()
                        .filter(|t| !t.is_empty())
                        .ok_or("网关凭据缺失")?;
                    let mut models = Vec::new();
                    if let Some(entries) = profile.get("inferenceModels") {
                        for item in entries.as_array().ok_or("Claude 桌面网关的模型列表无效")? {
                            let name = item
                                .as_str()
                                .or_else(|| item["name"].as_str())
                                .filter(|name| valid_model(name))
                                .ok_or("Claude 桌面网关的模型名称无效")?;
                            let supports_1m = item["supports1m"] == true;
                            models.push(Model {
                                name: name.into(),
                                supports_1m,
                                prefer_1m: supports_1m && item["prefer1m"] == true,
                            });
                        }
                    }
                    return Ok(Gateway {
                        base_url: Some(base_url.into()),
                        token: Some(token.into()),
                        models,
                        source: "desktop-gateway",
                    });
                }
            }
        }
    }
    Ok(Gateway {
        base_url: None,
        token: None,
        models: Vec::new(),
        source: "native-cli",
    })
}

fn version_key(name: &str) -> Vec<u64> {
    name.split('.').map(|p| p.parse().unwrap_or(0)).collect()
}

/// Locate the official Claude Code CLI binary:
/// 1) `CLAWKIT_CLAUDE_CLI` override,
/// 2) Claude Desktop's pinned `claude-code/<version>/<hash>/...`,
/// 3) User/system `claude` binary on PATH or `~/.local/bin/claude`.
pub fn cli(paths: &Paths, pinned: Option<&str>) -> Result<PathBuf, String> {
    if let Some(path) = paths.cli_override.as_ref().filter(|p| p.is_file()) {
        return Ok(path.clone());
    }
    let binary = if cfg!(windows) { "claude.exe" } else { "claude" };
    if let Some(app_data) = paths.app_data.as_ref() {
        let root = app_data.join("claude-code");
        if let Ok(entries) = fs::read_dir(&root) {
            let mut versions: Vec<String> = entries
                .flatten()
                .filter_map(|e| e.file_name().to_str().map(Into::into))
                .collect();
            versions.sort_by_key(|v| version_key(v));
            if let Some(pin) = pinned.filter(|p| versions.iter().any(|v| v == p)) {
                versions.retain(|v| v == pin);
            }
            for version in versions.iter().rev() {
                for build in fs::read_dir(root.join(version)).into_iter().flatten().flatten() {
                    for candidate in [
                        build.path().join("claude.app/Contents/MacOS").join(binary),
                        build.path().join(binary),
                    ] {
                        if candidate.is_file() {
                            return Ok(candidate);
                        }
                    }
                }
            }
        }
    }
    if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).map(PathBuf::from) {
        let local_bin = home.join(".local/bin").join(binary);
        if local_bin.is_file() {
            return Ok(local_bin);
        }
    }
    for dir in std::env::split_paths(&shell_path()) {
        let candidate = dir.join(binary);
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    Err("未找到 Claude Code CLI 运行程序，请安装 Claude Code 或 Claude 桌面端".into())
}

/// launchd starts services with a minimal PATH; tools the session uses
/// (git, node, brew) live on the user's login-shell PATH.
pub fn shell_path() -> String {
    static PATH: OnceLock<String> = OnceLock::new();
    PATH.get_or_init(|| {
        let fallback = format!(
            "{}:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin",
            std::env::var("PATH").unwrap_or_default()
        );
        if cfg!(windows) {
            return std::env::var("PATH").unwrap_or_default();
        }
        let shell = std::env::var("SHELL")
            .ok()
            .filter(|s| s.starts_with('/'))
            .unwrap_or_else(|| "/bin/zsh".into());
        let Ok(mut child) = Command::new(shell)
            .args(["-ilc", "printf %s \"$PATH\""])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
        else {
            return fallback;
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Ok(Some(_)) = child.try_wait() {
                let mut out = String::new();
                use std::io::Read;
                let _ = child.stdout.take().map(|mut s| s.read_to_string(&mut out));
                let line = out.lines().last().unwrap_or("").trim().to_string();
                return if line.contains("/usr/bin") { line } else { fallback };
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = child.kill();
        fallback
    })
    .clone()
}

/// Environment for the headless CLI child. In gateway mode, PROVIDER_MANAGED_BY_HOST
/// stops `~/.claude/settings.json` from re-pointing the provider.
pub fn child_env(gateway: &Gateway) -> Vec<(String, String)> {
    let mut keys = vec![
        "HOME", "USER", "LOGNAME", "LANG", "TMPDIR", "SHELL",
        "USERPROFILE", "APPDATA", "LOCALAPPDATA", "SystemRoot",
        "CLAUDE_CONFIG_DIR",
    ];
    if gateway.base_url.is_none() {
        keys.extend(["ANTHROPIC_API_KEY", "ANTHROPIC_BASE_URL", "ANTHROPIC_AUTH_TOKEN"]);
    }
    let mut env: Vec<(String, String)> = keys
        .iter()
        .filter_map(|k| std::env::var(k).ok().map(|v| (k.to_string(), v)))
        .collect();
    env.push(("PATH".into(), shell_path()));
    if let (Some(base_url), Some(token)) = (&gateway.base_url, &gateway.token) {
        env.push(("ANTHROPIC_BASE_URL".into(), base_url.clone()));
        env.push(("ANTHROPIC_AUTH_TOKEN".into(), token.clone()));
        env.push(("CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST".into(), "1".into()));
    }
    env
}
