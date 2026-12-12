# Claude desktop sessions on ClawKit mobile

ClawKit's remote service lists the Code-tab sessions of the Claude desktop app on
this computer and lets the phone continue them. Implementation:
`src-tauri/crates/desktop-bridge/src/claude/`.

## Sources

| Data | Location |
| --- | --- |
| Session index | `<app data>/Claude-3p/claude-code-sessions/<account>/<org>/local_*.json` |
| Transcript | `~/.claude/projects/<encoded cwd>/<cliSessionId>.jsonl` |
| Live CLI processes | `~/.claude/sessions/<pid>.json` |
| Model route | `<app data>/Claude-3p/configLibrary/_meta.json` → applied profile (`inferenceGatewayBaseUrl`, `inferenceGatewayApiKey`) |
| CLI build | `<app data>/Claude-3p/claude-code/<version>/<build>/claude.app/Contents/MacOS/claude` |

Only `user` and `assistant` content is projected to the phone. Other transcript
records carry the system prompt and must not leave the computer. History follows
the `parentUuid` chain from the latest record, the branch `--resume` continues.
A record lost to a failed write (for example a full disk) leaves a dangling
parent; the walk continues from the record written just before it, and
compaction boundaries are crossed through `logicalParentUuid`.

## List layout

The list mirrors the desktop sidebar (3.19.80; first released together with database forward compatibility as 3.19.81):

| Field | Source |
| --- | --- |
| `updatedAtMs` | later of `lastActivityAt` and the last `user`/`assistant` record's `timestamp`. Not the file mtime: the CLI appends untimestamped `last-prompt`/`mode`/`cost-state` records whenever a session is opened. |
| `parentId` | `spawnedFrom.sessionId` (the session that opened it), unless `lineageDetached`; only when that session is listed |
| `lineage` | `fork` (`spawnedFrom.userFork` or `forkedFromSessionId`), `side` (`spawnedFrom.sideSession`) |
| `groupId` | `claude_desktop_config.json` → `preferences.epitaxyPrefs["dframe-group-scopes"][scope].assignments["code:<id>"]`, inherited from the parent chain |
| `pinned` | `epitaxyPrefs["starred-local-code-sessions"]` |
| `desktop.turnEndedAt` / `desktop.focusedAt` | `lastTurnEdgeAt` / `lastFocusedAt`; the phone marks a session unread when a turn ended after you last looked (3.19.82) |
| `desktop.waitingOnDesktop` | an entry naming the session in `claude-code-sessions/<account>/<org>/waiting-input/` |
| `sections` (list) | `epitaxyPrefs["dframe-code-sections"][scope].sections`: pinned, manual groups and the ungrouped `sessions` section in `order`, hidden ones dropped |

## Search (3.19.82)

`claude/thread/search {query}` matches every whitespace-separated term in one
message you sent and returns the newest match per session as `searchMatch`.
Each transcript is parsed once and then read from its last offset; a line
without its newline yet waits for the next search.

## What counts as your message

A turn starts at a `user` record that is not `isMeta`, `isSidechain` or
`isCompactSummary`, whose `origin.kind` is `human` (desktop composer) or absent
(phone/CLI turn), and that has text left after dropping blocks the app wraps in
tags (`<system-reminder>`, `<task-notification>`, `<command-name>`…) and the
`[Request interrupted by user]` marker. Those blocks carry CLAUDE.md and
session status and are never projected. Other user records only contribute
tool results.

## Turns

Each phone message starts one CLI process:

```
claude -p --verbose --input-format stream-json --output-format stream-json \
  --permission-prompt-tool stdio --resume <cliSessionId> --model <model> --permission-mode <mode>
```

The environment is cleared and rebuilt with the gateway URL and key, the
login-shell `PATH`, and `CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST=1`. Without that
flag the `env` block of `~/.claude/settings.json` can re-point the provider.
`can_use_tool` control requests become phone approvals; `AskUserQuestion`
answers go back through `updatedInput.answers`, keyed by question text. The
process exits when the turn ends.

For phone turns run by the bridge, the official CLI receives the user's
`permissions.defaultMode: "bypassPermissions"` from their Claude settings
as an explicit launch mode. This also applies to an older conversation
recorded with `acceptEdits`. Otherwise the bridge preserves a recorded
`default`, `plan`, or `bypassPermissions` and uses `acceptEdits` as its fallback.
The CLI enforces its managed policy. A loaded Claude Desktop session runs
with the mode in its own selector. Claude Desktop 6.28899.6 imports CLI
sessions as `acceptEdits` even when the CLI seed used bypass; the import
alone does not switch its running worker. On macOS, when the same local user has selected bypass in their Claude
settings and opted in for their desktop account, ClawKit uses the Code
tab's macOS accessibility controls to restore the mode. Each action targets
the web area for the exact native session ID. The bridge verifies Claude's
persisted mode before delivery. A locked Mac, missing Accessibility access,
or unavailable selection returns an actionable error on the phone. If
the session already runs in bypass mode, no UI change is needed. Cross-session
inbound settings still apply. Windows uses the CLI setting for bridge-owned
turns; a session open in Windows Claude Desktop retains its native mode.

## Session ownership

The desktop keeps a CLI process for every loaded session, idle or not
(observed idle for 12+ hours; it only pauses under memory pressure). Two
processes appending to one transcript both succeed silently and fork the
conversation, so a phone message never starts a second process for such a
session (3.19.83):

- The process's registry record (`~/.claude/sessions/<pid>.json`) names its
  cross-session inbox, `messagingSocketPath`; `<pid>.<sha256>.key` holds the
  `peerToken`. The bridge connects, sends `{"type":"auth","token":…}` and
  `{"type":"user","from":"clawkit-mobile","uuid":<requestId>,"msg_id":<requestId>,"message":{"role":"user","content":"<cross-session-message from=\"clawkit-mobile\" from-name=\"ClawKit 手机\">\n…\n</cross-session-message>"}}`.
- Idle: the process starts a turn with a `user` record (`isMeta`,
  `origin: {kind:"peer", from}`) whose content is wrapped in the CLI's peer
  notice; the model treats it as a teammate's request within the session's own
  permissions (it will not edit settings, CLAUDE.md or config, or approve a
  pending prompt, because of it). Busy: it joins the running turn as a
  `queued_command` attachment at the next tool step. The desktop shows both.
- The phone sees `desktop.status` `desktop-live` (idle) or `running`
  (`canSteer`, `activeTurnId = desktop:<pid>`); it cannot stop or approve a
  desktop-run turn. Projection shows these records as your messages, without
  the notice. A live process without an inbox (older CLI) stays read-only.
- The receiving CLI holds a message from another process when the session
  runs `bypassPermissions` and the sender did not attest a permission mode,
  unless `crossSessionInbound` is `accept` (managed settings win, a repository
  `.claude/settings.json` may only tighten, then `~/.claude/settings.json` /
  `settings.local.json`; `refuse` drops them). The bridge applies the same
  rules (3.19.84) and keeps such sessions read-only with that reason instead
  of sending into a hold. It does not assert `from-mode`: Claude documents
  that field as declared only by the host on local stdin.

For each CLI turn the bridge passes an explicit `--model`. New sessions use
the requested model, or the recent project selection if compatible with the
applied desktop profile. Otherwise they use the first model in the profile,
including its preferred 1M context. Phone-created sessions retain the model
until the desktop imports them. An inactive session resumes using its recorded
model when compatible, with the same profile default for older records.
Profiles using discovery alone need an explicit model or a desktop session
selection. A model chosen explicitly outside a configured list returns an
error before a turn starts.

Sessions created from the phone are kept in `claude-sessions.json` in the account
storage directory and listed as `cli:<uuid>` until imported in the desktop app.

## Protocol

| Method | Params | Result |
| --- | --- | --- |
| `claude/status` | — | `{available, reason?, models}` |
| `claude/thread/list` | `limit`, `includeArchived` | `{data, total, projects, capability}` |
| `claude/thread/read` | `threadId`, `limit` | `{thread}` with `turns` and `desktop.approvals` |
| `claude/turn/start` | `threadId`, `requestId`, `text` | receipt, idempotent per `requestId`; queues follow-up when a bridge CLI turn is already running |
| `claude/queue/cancel` | `threadId`, `requestId` | `{ok, cancelled, queued}` |
| `claude/thread/create` | `cwd?`, `groupId?`, `requestId`, `text`, `images?`, `model?` | receipt with `threadId` and optional `groupId` |
| `claude/turn/interrupt` | `threadId` | `{ok}` |
| `claude/request/respond` | `threadId`, `requestId`, `decision`, `answers?` | `{ok}` |

Notifications: `claude/event` with `kind` = `started` / `update` / `approval` /
`approvalResolved` / `completed`. `initialize` reports `clawkit.claudeDesktop`.

Acceptance on real sessions: `cargo run --example claude_probe -- <storage> <method> '<json>'`.

### macOS 首轮会话及双端审批（3.20.8）

手机新建时，ClawKit 使用本地 `/rename` 初始化会话。初始化进程退出后，Claude Desktop 通过官方 resume 链接接管。ClawKit 核对原生会话、项目、模型和进程，再向该进程投递首条消息，并在转录中确认发送编号。同一发送编号复用同一原生会话。

重试未送达的首条消息时，如果原生会话已经导入、项目匹配，且原生进程可接收消息，桥接直接使用该进程。权限模式已就绪时整个重试无需打开桌面页面。同一编号重试会核对消息内容。收件 socket 尚未连通时可继续重试；开始写入后按转录核对回执，以免重复投递。原生索引无法读取、同一会话有多个进程或进程与原生会话不匹配时，手机会收到错误。首次导入和需要通过桌面选择权限模式的路径仍可能切换桌面会话。

首次在该项目使用时，ClawKit 向项目的 `.claude/settings.local.json` 合并一个 `PermissionRequest` hook。它仅为该账户通过新流程创建的会话登记待处理请求。手机上的允许或拒绝交给 Claude 自身处理；用户也可以在电脑上作出决定。移除该配置中包含 `--clawkit-claude-permission` 的 hook 即可取消手机审批接入。已有独立 CLI 正在等待的审批继续由其原进程处理。Windows 保留首轮退出后收录的现有流程。

### 桌面已处理的审批（macOS 3.20.10）

Claude 可以在写入工具结果后继续保留等待中的手机审批 hook。手机读取待处理卡和提交决定时，桥接会核对同一会话、当前分支上的工具调用编号与结果。已结束的调用从待处理列表移除，仍在等待的 hook 随之退出。原生进程等待用户输入时仍作为在线会话返回，手机停留在详情页时会继续刷新卡片。旧卡没有调用编号时，只在卡片创建时能唯一匹配进行中的调用、工具和参数，且随后有明确结果时收起。

### macOS 新建会话后自动恢复原桌面焦点与会话（3.20.11）

由于 3P 模式 Claude Desktop 尚无免切页的本地新建 IPC，首次导入仍通过官方 `claude://resume` 链接把会话注册进原生侧栏，并在同一页面直接完成 Bypass permissions 切换（消除此前的二次深链调用）。在触发导入前，ClawKit 通过 macOS 辅助功能快照当前前台应用、Claude 活跃窗口、主窗口原会话 URL 以及输入框焦点、未发送草稿和光标位置；在 Bypass 模式持久化后、投递首条消息前，立即自动返回原会话（优先点击 Claude 原生 Back 按钮，失败回退至原会话深链）并恢复原窗口、输入焦点、草稿与光标，或切回此前的前台应用。若中途异常退出，RAII 守卫也会自动还原现场。

当 Claude Desktop 达到 `CliGovernor` 并发预热上限（`cap=6`）导致会话已成功注册进原生侧栏但暂未拉起常驻写入进程时，桥接在等待 2.5 秒后自动复用该已登记的原生会话，通过官方 CLI `--resume` 完成首轮回复，避免因预热让出而报错超时。

### 保持用户原文与活跃桌面会话修复（3.20.20）

向已打开的 Claude Desktop 活跃会话投递手机消息时，不再把 `\n[ClawKit:<requestId>]` 拼入用户正文；请求编号改由 UDS 协议原生 `msg_id` 字段传递，Claude Code 2.1.x 会将其原样写入 `user` 与 `queued_command` 转录行的 `origin.msg_id`，历史 `[ClawKit:<uuid>]` 记录保持兼容解析。投递前会先按结构化转录字段校验该 `requestId` 是否已落盘，避免后台服务重启后的重复投递。同时修复了三处投影与状态偏差：仅过滤 Claude 真实注入的系统标签（保留用户发送的普通 HTML/XML）、使用尾部匹配剥离 peer 尾注（避免引用该英文提示的正文被截断）、桌面活跃执行中将最后一轮标记为 `inProgress`，并在多份同会话进程文件并存时优先选择有效 socket 与最新 `updatedAt`。

### 超大转录流式精简投影、侧边栏分组归属与创建前预检（3.20.21）

- **流式读取与精简投影**：移除 `64 MiB` 单文件上限，改为逐行流式解析并即时丢弃 `api-request-blob`、`tool_result` 正文、思考块及原始图片 base64（仅保留 SHA-256 图片 ID），支持 75 MiB–300+ MiB 超长会话在低内存下毫秒级打开；每轮对话仅保留用户发送的消息（含图片和运行中追加消息）与该轮最后一条非空 AI 回复，彻底忽略思考过程、工具调用与中间进度播报。`approval_history` 同步改为流式读取。
- **侧边栏项目分组归属**：`claude/thread/list` 过滤 `scratch-workspaces` 与 `.claude/worktrees` 等临时目录，并为每个手动分组补充解析后的真实工作目录（`cwd` / `cwds`）；`claude/thread/create` 支持透传 `groupId`（省略 `cwd` 时自动按分组目录解析），在 macOS 导入新会话并切换 Bypass 后，自动通过辅助功能将新会话移入目标侧边栏分组并核验 `claude_desktop_config.json` 持久化，再恢复用户原桌面窗口与焦点。
- **创建前辅助功能预检与图片格式兼容**：macOS 在执行 `/rename` 初始化和 `claude://resume` 导入之前先校验 `AXIsProcessTrusted()`、账户 Bypass 启用状态与 `crossSessionInbound` 策略，避免因缺少辅助功能授权留下仅含 `/rename` 的空壳孤儿会话；图片校验放宽含尾部元数据的 JPEG 并新增 WebP（`image/webp`）支持。

### 活跃桌面会话 `<cross-session-message>` 规范封包修复（3.20.24）

Claude Code CLI（如 `2.1.335`）对所有经本地 UDS 收件箱投递的消息统一包裹 `Another Claude session sent a message:\n...\n\nThis came from another Claude session — not typed by your user, ...` 尾注；Claude Desktop 渲染器（`ion-dist.asar`）仅在正文以 `</cross-session-message>`、`</teammate-message>` 或 `</agent-message>` 结尾且属性合法时剥离该英文尾注。此前桥接直接发送纯文本且 `from` 含中文与空格（`"ClawKit 手机"`），导致 Claude Desktop 将整段英文安全提示拼在用户原文下方展示。现改为规范封包：`from` 使用 ASCII 地址 `"clawkit-mobile"`，正文使用 `<cross-session-message from="clawkit-mobile" from-name="ClawKit 手机">\n…\n</cross-session-message>` 并按 CLI 规则转义正文内同名标签，使 Claude CLI 正确提取结构化 `origin.name` / `origin.body`、Claude Desktop 剥离英文尾注仅显示原文与发送方标题；手机侧投影同步兼容新封包与历史 `"ClawKit 手机"` 记录。

### 桥接运行会话的顺序消息队列与同进程续跑（3.20.25）

此前由桥接托管执行的 Claude 会话（含手机新建的无界面 `cli:*` 会话及电脑未打开的 `local_*` 会话）在首条消息执行期间返回 `canSend: false`、`canSteer: false` 并拒绝后续 `claude/turn/start`，导致用户发出一条消息后无法连续追加下一条消息。现支持按会话 FIFO 消息队列：

- 运行中且未处于阻塞审批/提问状态时，桥接返回 `canSend: true`、`canSteer: true`、`canQueue: true` 与 `queuedCount`；新的 `claude/turn/start` 请求（文本或图片）直接入队并按 `requestId` 幂等返回回执（`queued: true`），无需等待上一轮结束或升级手机端即可连续发送。
- `claude/thread/read` 将尚未写入转录的在途消息及排队消息补入 `turns`（按 `requestId` 与转录自动去重），切换会话或重连不丢失展示；支持 `claude/queue/cancel` 取消尚未执行的排队消息，`claude/turn/interrupt` 停止当前轮次并清空待执行队列。
- 上一轮收到 `result` 后，桥接直接向同一存活 Claude CLI 进程的 `stdin` 写入下一条 `user` 消息（约 120ms 衔接且保持完整 `parentUuid` 链路）；若原进程在收尾窗口退出或仅支持单轮，自动以 `--resume <cliSessionId>` 拉起后续进程继续执行；队列全部清空后关闭 `stdin` 使进程正常退出。

### 进行中与待处理会话置顶排序（3.20.26）

- **Claude 会话列表**：`claude/thread/list` 在分页截断前按运行态优先级排序——等待审批/输入（`waiting`）→ 正在执行（`running` / `busy`）→ 其他会话，同类内按最新活跃时间倒序；活跃/等待中的进程同时计入进程 `updatedAt`，避免长工具调用期间排在较新已完成会话后面或掉出分页上限。
- **Codex 原生引擎列表**：`engine.sock` 适配器在内存中跟踪 `turn/started`、`thread/status/changed`、`turn/completed` 与待处理审批/问答请求并暴露 `clawkit/active-threads`；`desktop/thread/list` 首页（`offset = 0`）将活跃/等待中的会话合并并置顶，同步写入最新运行态与观察时间戳。

### 恢复手机新建会话自动注册至 Claude 桌面端与目标分组（3.20.28）

3.20.23 将手机新建会话切为纯无界面 CLI 后，新会话仅记录在 ClawKit 私有 `claude-sessions.json`（`cli:<uuid>`），Claude Desktop 既不读取该文件也不会自动扫描 `~/.claude/projects/`，导致手机在项目下新建的会话在 Claude 桌面端完全不可见。3.20.28 恢复原生注册链路并兼容 Claude Desktop `18.35363.2` 及 `3.20.24`–`3.20.27` 改进：

- **macOS 原生注册与项目分组**：`claude/thread/create` 先以本地 `/rename` 初始化会话，再通过官方 `claude://resume?session=<uuid>` 注册进 Claude Desktop（写入 `local_<uuid>.json` 与内存会话列表）、切换 Bypass permissions 并移入目标侧边栏手动分组，随后立即经 `UiGuard` 还原原前台应用、Claude 原窗口/会话、草稿光标以及最小化/隐藏状态；首条消息经 UDS `<cross-session-message>` 规范封包投递，若命中 `CliGovernor` 预热上限则平滑回退至桥接 CLI `--resume` 并保持 `groupId` 与 FIFO 续发队列。
- **Claude Desktop 18.35363.2 辅助功能兼容**：补充紧凑/新版权限触发标签（`Bypass`、`Accept`、`Skip`、`Skip all approvals`、`Manually approve`、`Automatically approve`、`Don't ask`）与分组菜单文案（`Move to group`、`Move to folder`），放宽侧栏更多按钮角色与 `Recents` 容器层级匹配，兼容模型名 `[1m]` 后缀。
- **Windows 自动收录**：Windows 端首轮 CLI 进程退出后恢复通过 `claude://resume` 导入 Claude Desktop，避免手机新建会话长期滞留在桌面端外。

### 锁屏无感新建与后台自动收录、全链路并发与容错修复（3.20.29）

针对手机端在 Mac 锁屏、Claude 窗口隐藏/最小化/分屏或后台服务并发期间新建与续发 Claude 会话的一系列缺陷，重构了新建双路径与并发调度：

- **锁屏/无 UI 自动双路径与后台同步器（`pending_sync.rs`）**：通过 CoreGraphics `CGSessionCopyCurrentDictionary()` + AX 快速检测（`<20ms`）判断 Mac 是否解锁且 Claude 窗口可访问。UI 就绪时走原生即时导入；锁屏、窗口隐藏/最小化或无辅助功能权限时不再直接报错或遗留空壳孤儿会话，立即以官方 CLI（`--session-id`、`--name`、`--permission-mode bypassPermissions`）执行首轮并持久化登记到 `claude-native.sqlite` 的 `pending_sync` 表（同时通过 `group_overlays` 立即保留目标侧边栏分组归属）。后台由 `Condvar` 挂起（空队列零 CPU）的同步器在会话空闲且 Mac 解锁后自动完成 `claude://resume` 导入、Bypass 权限恢复、目标分组迁移与 `UiGuard` 现场还原，并推送 `claude/event`（`kind: "desktopImport"`）通知手机端无感升级 `cli:<uuid>` → `local_<uuid>`。
- **消除 `claude/*` 阻塞全局桥接锁**：`desktop_remote.rs` 将全部 `claude/*` RPC 移出全局 `bridge.lock()`，改为专用 `claude_read_slots` / `claude_write_slots` 并发执行，彻底避免耗时 `claude/thread/create` 阻塞 `initialize` 握手或 Codex RPC 导致手机 12 秒超时断连。
- **辅助功能与容错加固**：`permission_selector.m` / `sidebar_mover.m` 新增锁屏秒退、支持多标签/分屏窗口（`pages.count >= 1`）、BFS 节点上限提升至 20000 并跳过静态文本/图片叶节点；分组迁移失败降级入队后台补齐而不中断消息投递；模型 `[1m]` 后缀对称归一化；UDS 写入 socket 过期时若原进程已退出自动平滑回退 CLI `--resume`；`claude/*` 错误准确返回 `data.notSent`，并补齐 `desktop.queue` 结构化排队列表与 `canonicalId` 字段。

### 修复 Claude Desktop 冷启动无障碍树未激活导致手机会话不可见（3.20.30）

Claude Desktop（Electron）每次新启动后默认关闭 Chromium 无障碍树（`AXManualAccessibility = 0`，且写入 `true` 后读取仍返回 `0`，首次构建 `AXWebArea` 需约 1.5–2 秒）。此前 `clawkit_claude_ui_ready()` 未触发 `AXManualAccessibility`，导致 Claude 桌面端重启后窗口仅暴露 15 个空容器节点、0 个 `AXWebArea`，使 `ui_ready()` 永久返回 `false`：一方面手机新建被迫全部降级走无界面 CLI，另一方面 `pending_sync` 后台同步器每 3 秒因 `!ui_ready()` 提前返回、长期卡在 `attempts = 0` 永不导入，超过 24 小时还会被静默清理。

- **按需自动激活 Electron 无障碍树**：`permission_selector.m` 新增 `waitForMainAppWebArea()`，先走 `<20ms` 快路径；仅当存在可见非最小化 Claude 窗口却尚无 `AXWebArea` 时，向应用设置 `AXManualAccessibility = true` 并按 Claude PID 限频（15 秒冷却）等待最多 2.5 秒（锁屏或隐藏立即中止）；`capture_ui`、`restore_ui`、`pickMode` 与 `sidebar_mover.m` 同步补齐无障碍激活回退。
- **消除 `WakeSignal` 并发丢唤醒并延长离线同步窗口**：将 `WakeSignal` 的 `notified` 与 `has_pending` 收口到同一互斥锁内，避免 `reconcile_pass()` 返回与并发 `notify()` 交错导致同步线程永久挂起；`pending_sync` 保留时长由 24 小时提升至 14 天，覆盖跨天/周末锁屏；无界面创建统一折叠多行标题空白，与 Claude 桌面端侧栏标题规范一致。





### 手机会话的持久化与桌面导入条件（3.20.31，macOS）

手机通过 `claude/thread/create` 新建会话时，若 Claude Desktop 未运行、没有可操作的前台窗口、窗口被隐藏/最小化，或 Mac 已锁屏，桥接器在同一 SQLite 事务中写入首条消息的摘要、请求 UUID、项目和导入任务，再把首条消息交给 CLI。相同编号重试核对内容和项目。发送状态未知时保留原请求。桌面创建中途失去窗口，或初始化 CLI 写出转录后异常退出、超时时，已经生成的转录继续等待导入，未发送的首条消息仍需使用原请求重试。

Claude Desktop 18.57950.2 的官方 resume 链接会显示并聚焦主窗口。守护进程通过系统进程管理器直接查询前台 PID，通过 AX 读取隐藏状态，避免无 AppKit 事件循环时使用过期的前台应用缓存。桥接器只在 Claude 已经获得焦点、有可操作窗口且会话空闲时发出链接。后台、其他 Space 或无主窗口时，可以继续从手机使用会话。用户回到 Claude 后，桥接器再核对原生索引并完成导入。还原页面与草稿前会核对进程、窗口和导入路径。用户名下的旧登记簿只对仍有转录且缺少原生索引的会话补队；原生记录已存在或已归档时跳过。

SQLite 读取出错会再次检查。未完成任务按退避重试，累计 20 次失败后间隔为 15 分钟，保留会话与导入意图。导入会核对 CLI UUID，也识别桌面另行分配的原生 UUID。手机收到 `desktopImport` 后刷新列表，也可用原 `cli:` 编号读取 `canonicalId`。本地用户改变焦点、会话、归档或写入状态时优先保留该状态。

### 可选页内常驻桥接阶段 1（双层快路径与自动降级，macOS）

在不修改 `Claude.app` / `app.asar` 与应用签名的前提下，新增可选的页内常驻桥接层（`src-tauri/crates/desktop-bridge/src/claude/page_bridge/`），与既有“磁盘 + UDS `<cross-session-message>` + 无界面 CLI + `pending_sync` + AX”链路组成双层架构：页内桥接在线时优先走静默 IPC 快路径，未连接或失败时自动无缝回退到原有链路，锁屏、Claude 未启动或 Windows 端零退化。

- **CSP 安全的双向通信通道**：受 `app://localhost` 的 `connect-src` CSP 限制，页内脚本不直连本地 HTTP/WebSocket，而是通过 Claude Desktop 预加载暴露的 `claudeAppBindings.connectToMcpServer("clawkit-bridge")` 拉起零工具 stdio MCP 子命令（`--clawkit-claude-page-bridge <socket_path> <token_path>`），利用原生 Electron `MessagePort` 双向透传 JSON-RPC 2.0 帧；`inpage_runtime.js` 以 DOM2 `addEventListener`（`message`/`close`/`messageerror`）与 Claude 前端自带 MCP 客户端共存于同一 `MessagePort`，不覆盖 `port.onmessage`、不发重复 `initialize`，改用无 `id` 的 JSON-RPC 通知帧（`clawkit/hello` → `clawkit/ready`、`clawkit/rpc` ↔ `clawkit/rpcResult`）通信，避免 Claude 内置 MCP 客户端握手 120 秒超时断连或弹窗报错。
- **鉴权与配置边界**：守护进程在存储目录创建 `0600` 权限的 `claude-page-bridge.sock` 与 256-bit 随机令牌 `claude-page-bridge.token`；仅当作为 `--clawkit-remote-service` 运行且目标 profile 已启用 `developer_settings.json`（`allowDevTools: true`）时，才原子写入 `claude_desktop_config.json` 的 `mcpServers["clawkit-bridge"]`（`tools/list` 恒为空，不向对话暴露任何工具）。`Paths::detect` 同步升级为按活跃修改时间在 `Claude-3p` 与 `Claude` 间自动选择最新 profile。
- **快路径接入范围（阶段 1）**：
  - **后台导入**：`native_create` 与 `pending_sync` 优先调用 `LocalSessions.resumeCliSession(cliSessionId)` 并核验原生索引落盘，无需拉起 `claude://resume` 抢前台。
  - **切 Bypass 权限**：`native_mode::ensure_in_place` 优先调用 `LocalSessions.setPermissionMode(sessionId, "bypassPermissions")` 并核验会话 JSON 持久化。
  - **侧边栏分组归属**：`native_mode::assign_section` 优先调用 `AppPreferences.patchCodePreferences`（更新 `dframe-group-scopes`）与 `LocalSessions.setCustomGroups` 并核验 `claude_desktop_config.json` 持久化。
  - **后台自动收敛与状态上报**：页内桥接在线时，`pending_sync` 与 `can_native_create` 不再强依赖 `ui_ready()` / `AXIsProcessTrusted()` / `UiGuard`，可在后台直接完成导入、权限恢复与分组迁移；`claude/status` 新增 `pageBridge.connected` 观测字段。

### 页内实时状态推送、桌面会话中断与受控生命周期管理（阶段 2）

在阶段 1 底座之上补齐实时状态闭环、桌面中断能力与防劫持/受控注入生命周期：

- **防内部 MCP 误劫持与零工具能力声明（`mcp_shim.rs`）**：实测 Claude Desktop 的 `local-agent-mode` 与渲染进程内置 MCP 客户端都会连接 `clawkit-bridge` 并发送 `initialize`。`mcp_shim` 在 `initialize` 中返回空能力对象（`"capabilities": {}`，同时保留 `tools/list` → `[]` 响应），使渲染进程跳过多余工具枚举且主进程 `LocalMcpServerManager` 不将其标为异常 `no_tools` 连接器；仅在收到 `clientName === "clawkit-page-bridge"` 的 `clawkit/hello` 通知（及兼容旧版 `initialize`）时才连接守护进程 Unix 套接字，并把守护进程下发的 `clawkit/rpc` 请求转换为无 `id` 通知帧、将页内回传的 `clawkit/rpcResult` 还原为守护进程 `ck-*` 响应，同时缓存最近一次 `clawkit/sessionSnapshot` 以便重连即刻回放。
- **事件驱动实时状态合并与后台任务置顶（`live_state.rs` + `claude/mod.rs`）**：`inpage_runtime.js` 连接后订阅 `LocalSessions.onOnEvent`（过滤高频流式 delta，600ms 防抖）并配 8 秒心跳，持续推送精简快照（`isRunning`、`turnRunning`、`hasBackgroundActivity`、`hasBackgroundWork`、`permissionMode`、`lastActivityAt`）。守护进程设置 30 秒 TTL 且断连即清空；`claude/thread/list` 自动合并该实时层，将运行中与含子代理/后台任务的会话置顶，并暴露 `desktop.backgroundActivity`、`desktop.backgroundWork`、`desktop.pageBridgeLive`；桥接建连瞬间通过 `on_connect` 立即唤醒 `pending_sync`。
- **桌面活跃会话原生中断**：`claude/turn/interrupt` 对由 Claude Desktop 托管运行的 `local_*` 会话新增页内快路径（调用 `LocalSessions.interrupt(sessionId)`），对应会话的 `desktop.canInterrupt` 同步变为 `true`。
- **受控注入生命周期与诊断接口（`lifecycle.rs` + `injector.m`）**：通过 `LogReloadDetector` 增量监听 `~/Library/Logs/<Claude|Claude-3p>/main.log` 中的 `Loaded app://localhost` / `Loaded https://claude.ai`（支持日志轮转）；后台自动注入默认关闭，仅在显式配置 `CLAWKIT_CLAUDE_PAGE_BRIDGE_AUTOINJECT=1` 或 `<app_data>/clawkit-page-bridge.json`（`{"autoInject": true}`）且满足 `allowDevTools: true` 与 60 秒重试冷却时触发。Objective-C 注入器保留锁屏秒退、剪贴板全量备份还原、`1×1` 离屏 DevTools 与 `AXTextArea` 聚焦校验。新增只读观测接口 `claude/pageBridge/status`（及 `probe --claude-page-bridge-status`）与按需连接接口 `claude/pageBridge/connect`。

### 桌面端页内桥接设置面板、设备级状态共享与一键连接（阶段 3，3.20.32）

将页内桥接配置与连接控制接入 ClawKit Desktop「手机远程控制」设置页，降低开启与排障门槛：

- **设备级桥接目录与 GUI/守护进程状态共享**：`Bridge::open_with_queue_storage` 将账号隔离的队列目录（`~/.clawkit/desktop-remote/accounts/<scope>`）与设备级桥接目录（`~/.clawkit/desktop-remote`）分离，`claude-page-bridge.sock`、`claude-page-bridge.token` 与 `claude-page-bridge-status.json`（`0600`，含运行中守护进程 PID、连接态、实时会话/运行/后台任务计数与最近注入提示）统一落在设备目录。桌面 GUI 通过只读文件与 PID 存活检查展示实时状态，不另起监听端口。
- **桌面设置卡片与 Tauri 命令**：在 `RemoteControlPage.tsx` 挂载 `<ClaudePageBridgeCard />`（Windows 端自动隐藏），新增 4 个 Tauri 命令：`get_claude_page_bridge_status`、`enable_claude_dev_tools`（原子写入 `developer_settings.json` 并提示重启一次 Claude Desktop）、`connect_claude_page_bridge`（按需登记 MCP 并触发离屏 DevTools 连接，直接连入常驻 `--clawkit-remote-service`）与 `set_claude_page_bridge_auto_inject`（显式开关 Claude 重载后自动重连，默认关闭）。


