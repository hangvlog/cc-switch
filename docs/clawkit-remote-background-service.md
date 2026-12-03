# macOS remote background service

Enabling phone remote installs a same-user launchd job and runs the existing original-owner relay without the Tauri window. SSO credentials, stable desktop identity, account-scoped queues and durable dispatch receipts keep their existing storage. No second Codex engine is started.

The job restarts on failure and starts at user login. Disable remote or sign out to stop it and remove its login registration. A file lock prevents duplicate daemons. Status uses a five-second heartbeat plus PID liveness. If launchd registration fails and no daemon is present, the existing in-process relay remains the fallback.

Installed executable commands: `--clawkit-remote-enable`, `--clawkit-remote-status`, `--clawkit-remote-disable`. The internal `--clawkit-remote-service <storage>` entry is dispatched before Tauri single-instance/window initialization. Mounted DMG paths cannot register a persistent service.

Ordinarily launched Codex continues to expose only the already supported owner IPC capabilities. Existing native engine and renderer adapters remain optional enhancement paths. This release does not claim ordinary-launch activity/read-state/full-event parity. No Windows or mobile packaging changes.

Validation: 12 RemoteControlPage tests passed; isolated compiled-binary launchd start, repeated enable, crash recovery and disable/removal passed. Rust unit tests could not run offline due to missing cached scc 2.4.0; dependencies were not installed. Final package and live relay evidence is recorded in chat-all docs/front/clawkit-desktop-3.19.56-release.json.

Rollback: disable the service, restore 3.19.55, then enable its in-process remote connection. Keep account, queue and receipt files.

## 3.19.59：后台预备普通启动的 IPC

远程后台服务定期检查当前用户的 IPC。已有可连接或仍被进程占用的端点保持原样；只有不存在或确认失效的旧端点才建立统一路由。旧失效 socket 改名保留。官方应用仍可从 Dock 或应用目录直接启动，不需要 ClawKit 发起启动、调试参数或 CLI adapter。

路由在后台服务存活期间保持待命；服务退出后，仍有官方客户端连接时继续转发，空闲后退出。官方进程身份通过系统 LOCAL_PEERPID 记录并核对可执行路径，避免只有路由运行就报告 Codex 可发送，也避免原有 lsof 路径检查只找到路由而漏掉真实官方窗口。

隔离实测：官方自行启动的实例，UI 标未读后外部清除广播未生效；预备路由后，同一个 profile 普通启动，未读和已读广播均持久化成功，官方版本检测也恢复正确。此功能只影响下次自然启动；不替换当前官方 socket，不中断用户任务。精确活动视图、新任务与完整事件流仍不是普通启动全功能等价。

### 长会话 IPC 响应

接收上限从旧的 32 MiB 对齐官方已安装版本的 256 MiB envelope；发送仍为 32 MiB，手机可见历史仍有独立条数和文本预算，不将整个大快照转发到手机。33 MiB 合法快照在旧版复现“Codex IPC 帧长度不兼容”，修复后同一测试通过；0 字节和超过官方上限的响应仍在分配正文前拒绝，并带字节数帮助定位。生产当前任务只读快照约 9.3 MB，未复现超限；用户报告的具体会话仍待核对，不能把上限差异认定为该次报错的唯一原因。

## 3.19.60：普通 owner 连续更新

手机0.1.44打开会话后，以独立watch租约订阅原owner的version11快照及Immer补丁。补丁严格检查owner、会话ID与前置revision，正文分段和socket超时不丢弃已接收片段；缺口或断线先标记状态未知，再从新快照恢复。不创建另一个引擎，不修改官方包。原始状态留在本机，仅推送已有的限量可见投影；内部状态变化不重复发送，突发变化合并为最新状态，租约90秒到期，同一任务不同手机互不取消。移动端保留8秒轮询兜底，并拒绝旧revision覆盖新状态。

此入口提供原owner可见状态流，不声称等同完整原始app-server事件日志；活动renderer视图与普通新任务接口仍有缺口。针对性测试覆盖分段超时、patch数组操作、revision缺口、可见投影去重、手机确认竞态与切换会话。正式安装/发布验收记录在chat-all。

## 3.19.61：手机执行记录不传完整脚本

普通命令记录仅投影状态、工作目录、输出、退出码和耗时，标题使用“执行命令”；MCP/动态工具执行记录移除输入 arguments。快照、历史、item 和 turn 事件共用输出投影。原生订阅响应去除已复制到 thread.turns 的 initialTurnsPage，避免未经精简的重复内容。待审批请求保留准确指令和权限信息。精简发生在本机向中继发送前，不改变官方本地 IPC 的状态快照。

3.19.62 的通知事件直接附带 threadTitle/projectName：按事件 threadId 查询本地索引并复用官方项目归属，不加载会话历史、不分页读取侧栏，也不向执行 owner 请求状态。普通启动与增强引擎提醒共用元数据补齐。

3.19.63 将普通工具记录投影为 toolActivity（仅ID、状态和图片附件）。命令输出、工具名称/参数/JSON、文件diff、搜索明细不发往手机；增量输出改为保留原序号的轻量进度事件，审批请求保持原信息。

## 3.20.13 macOS 手机远控待机

在设置中开启手机远控，关闭桌面的「开机自启」「关闭时最小化到托盘」及静默启动，并退出轻量模式。远控有自己的用户登录 LaunchAgent。手动打开应用会显示主窗口并运行托盘、会话用量同步及备份检查，关闭窗口会正常退出桌面进程。此时桌面代理也会按正常退出流程断开。

手机离线时保留认证、中继心跳、待发队列与本机回放。手机在线后启动事件订阅，重新获取回放位置与待处理请求。集成 Mac 包的 IPC 路由与 Codex 会话中继使用独立的小型可执行文件。已有连接在其原进程内继续，直到使用者自然退出。macOS 对可压缩的回放记录使用系统 LZ4，条数、原始字节预算、分页和重置规则维持原协议，超出单页的事件仅保留原始长度与序号。

3.20.14 的 Mac 集成包单独构建 IPC 辅助程序，使用 `cargo build --release --locked --no-default-features --bin clawkit-ipc`（工作目录 `src-tauri/crates/desktop-bridge`），再将二进制通过 `CLAWKIT_IPC_BINARY` 传给打包脚本。辅助程序无需加载 AppKit 或辅助功能框架。远控 LaunchAgent 和独立 IPC 子进程使用面向低并发的系统内存分配器设置；桌面界面以及用户的 Codex 引擎沿用自己的设置。

## 3.20.15 后台写入与空闲唤醒优化

macOS 远控守护不再每秒通过临时文件 + `fsync` 覆写 `service-status.json`：状态文件仅在启动、阶段/状态变更和退出时以无 `fsync` 原子重命名落盘；存活检查通过 `service.lock` 的非阻塞 `flock` 与 PID 核验完成，并通过 `kqueue EVFILT_VNODE` 监听配置目录替代 1 秒轮询。后台路由巡检降频至 30 秒，且对活跃的自有 `clawkit-router.json`（同 inode 且进程存活）直接放行，不再发起探测性 socket 连接。远控待发队列为空时由原子标记和 `Notify` 驱动休眠，取消每 3 秒 SQLite 轮询。`clawkit-ipc --clawkit-ipc-router` 用 `poll(2)` + 非阻塞唤醒管道替换 100 ms 休眠循环，在存在连接且无待决请求时无限期阻塞等待事件。

## 3.20.16 升级保留 IPC 与重开引擎抢锁恢复

macOS 远控 LaunchAgent plist 新增 `<key>AbandonProcessGroup</key><true/>`，且 `clawkit-ipc --clawkit-ipc-router` 启动时调用 `setsid()` 独立会话与进程组，避免升级或重载服务执行 `launchctl bootout` 时连带终止正在服务 Codex 的 IPC 路由。`clawkit-engine-relay` 遇到 `engine.lock` 被上一实例短时占用（`EWOULDBLOCK`）时不再永久退化为无远控转发：主循环立即透明转发 stdio 并追踪 `initialize`/事件流，同时在后台线程通过阻塞 `flock(LOCK_EX)` 零唤醒等待前序引擎退出后自动接管 `engine.sock`，退出清理前校验 inode 避免误删新实例 socket。

## 3.20.19 macOS 后台内存与用量同步

引擎桥累计转发 2 MiB 后，在消息间隔达到 2 秒时向系统归还空闲堆页；两次回收至少间隔 60 秒。无待回收批次时没有定时器。此操作不修改事件留存、回放游标或连接。轻量托盘在后台同步处理至少 128 个文件后也归还空闲堆页。

后台 Codex 用量同步通过 macOS FSEvents 收集会话目录的变化，定时处理修改过的文件和上次延后的文件。首次扫描、每小时核对、目录结构变化和系统丢失事件时重扫全目录。手动同步与重建沿用完整扫描；无法监听时回到原有扫描。普通与压缩文件共存时优先普通文件，父会话查找覆盖完整目录索引。
