# Helm：复刻 Antumi 的技术选型与路线图

> 调研日期：2026-12-03。调研对象：`~/Documents/WorkSpace/antumi`（v0.22.4，提交 `2d181a91`）。
> 目标：用 Rust 完整复刻 Antumi，UI 风格完全照抄；Cargo 多 crate 工作区；首批平台为 **Linux/Wayland 桌面** 和 **Android**；锦上添花的功能后置。

---

## 1. Antumi 是什么

Antumi 是一个「任务优先的多 Agent 工作台」：它站在本机已经装好的 Agent CLI（Claude Code、Codex、Cursor、Gemini CLI 等 17 种）前面，负责接活、分派、隔离（每个任务一个 git worktree）、审批、换号续跑，并把需要人处理的事收拢到一处。手机端可以远程看会话、回答确认、发消息。

### 1.1 规模

| 包 | 技术 | 行数（含测试） | 职责 |
|---|---|---:|---|
| `core` | Node + TS | ~139.5k | 任务、会话、git/worktree、持久化、RPC 服务、MCP、手机网关、聊天平台网关 |
| `desktop` | Electron + React 19 + zustand | ~142.7k（其中 `styles.css` 1.2 万行） | 纯客户端 UI；内置浏览器（WebContentsView + playwright-core） |
| `protocol` | zod | ~18k | 唯一协议源：464 个 RPC、62 个通知、Noise 链路 |
| `daemon` | Node + node-pty | ~1.5k | 持有所有 Agent 进程与终端 PTY，UI/core 重启不影响 Agent |
| `mobile` | Expo 58 / RN 0.88 | ~9.5k | Android 客户端 |
| `harmony` | ArkTS | ~16.8k | 鸿蒙客户端（本次不做） |
| `plugin-sdk` / `dsh-runtime` | TS | ~1.4k | 来源插件 SDK / DeepSeek ACP 包装 |

### 1.2 进程模型（复刻时保留）

```
                 ┌──────────── desktop (UI 客户端) ────────────┐
                 │  WebSocket JSON-RPC  ws://127.0.0.1:port?token │
                 └──────────────────────┬────────────────────────┘
 phone ──Noise/WS──> gateway ──IPC──> core  <──RPC── mcp-main（每个 Agent 启动一个，stdio MCP）
                                       │   ──IPC──> channel-gateway（Slack/飞书/钉钉）
                                       │ NDJSON over unix socket
                                     daemon ──stdio pipe──> agent CLI 进程
                                            ──PTY──────────> 终端 shell
```

关键约束（来自 antumi `AGENTS.md`，复刻时照搬）：

- daemon 持有所有 Agent 进程和 PTY；core 持有任务、git、持久化；UI 只是客户端。
- core 只绑 `127.0.0.1`，连接必须带 `~/.antumi/core.json`（0600）里的 token，首个调用是 `system.hello` 握手版本。
- Agent 命令一律是 argv 数组，prompt 前加 `--`，**永不经过 shell**。
- 只有「连接被拒绝」才能证明 daemon socket 失效，超时/EPERM 不算。
- worktree 可能是 Agent 工作的唯一副本：只在用户清理或「可证明为空」时无 force 删除，保留分支。
- 手机能调用哪些 RPC 由 core 的白名单（`MOBILE_METHODS`，约 51 个，分 view/operate 两级）决定。

### 1.3 存储

- 单个 SQLite `antumi.db`（WAL，`node:sqlite`），81 张表，迁移是按 `PRAGMA user_version` 追加的数组。
- 配置/账号/服务商/MCP/凭据走 JSON 文件；凭据文件 0600。
- core 还会读取其它 Agent 自己的会话存储（opencode/Cursor 的 SQLite、zstd、protobuf、JSONL）用于会话导入与用量统计。

### 1.4 Agent 接入方式

| 驱动方式 | Agent |
|---|---|
| stream-json（`claude -p --output-format stream-json`） | Claude Code |
| app-server JSON-RPC | Codex、ZCode |
| pi RPC | Pi |
| **ACP**（统一 `AcpDriver` + 每家方言） | Gemini、OpenCode、Cursor、Kimi、CodeBuddy、CodeArts、TRAE、omp、Hermes、WorkBuddy、MiniMax、Antigravity、DeepSeek |

Helm 不照搬这三种驱动：Claude 和 Codex 也有 ACP 适配器（Zed 就是这么接的），所以**全部走 ACP，只写一个会话实现**，详见 §3.1。

### 1.5 手机链路

- QR 码 `antumi://pair?p=<base64url JSON>` 携带地址列表、端口（默认 7820）、桌面静态公钥、一次性配对码。
- 配对：`Noise_XXpsk3_25519_ChaChaPoly_BLAKE2s`（配对码作 PSK，5 分钟有效）；之后：`Noise_XX_25519_ChaChaPoly_BLAKE2s`，双方钉住对方静态公钥。
- 分帧：1 字节结束标志 + u32 BE 序号 + ≤60 KiB 载荷，单帧 ≤8 MiB、30 秒内拼完。
- 链路里跑同一套 JSON-RPC；网关只接受私网来源地址；可走 LAN / Tailscale / 自建中继 / WireGuard。

---

## 2. 技术选型

### 2.1 UI 框架：nsh 与 gpui-kit 对比

两个候选都来自 longbridge，定位不同：

- **gpui-kit**：GPUI（Zed 的 GPU 渲染框架）+ gpui-component，以桌面为主。Android 要靠另一个仓库 [gpui-mobile](https://github.com/longbridge/gpui-mobile) 注入平台。
- **[nsh](https://github.com/longbridge/nsh)**：跨平台原生 UI 框架（iOS、Android、macOS、Windows、Linux、Web），一套代码。可以纯 Rust 编写（`--template rust`，signals 响应式，不带 JS 运行时），也可以用 TSX。每个平台用原生控件渲染：Android 用原生 View/`EditText`，Linux 用 GTK 4 + Pango；另有 GPUI 后端，可以把 NSH 视图嵌进 gpui-kit 应用。

| 维度 | nsh（纯 Rust 模式） | gpui-kit + gpui-mobile |
|---|---|---|
| Linux/Wayland | GTK 4.14+ 后端（GTK4 默认走 Wayland，但文档没有明确说明，需要实测） | ✅ 原生 Wayland |
| Android | ✅ **一等公民**，API 26+；`nsh run --target android`，不需要 Gradle | ⚠️ gpui-mobile 自称实验性，需要 Gradle 宿主 |
| Android 中文输入 | ✅ 原生 `EditText`，IME 组合输入由系统负责（文档带 `onCompositionChange`） | ❌ README 写明 gpui-pre 版本的移动端 IME 组合输入还没做完 |
| 一套 UI 代码覆盖桌面 + 手机 | ✅ 框架的设计目标 | ⚠️ 共用 GPUI 代码，但 gpui-kit 组件在手机上能不能用没有验证 |
| Antumi 重型控件 | `Editor`（50+ 语言高亮、折叠、多光标、查找替换）、`DiffView`（unified/并排、词级高亮）、`Terminal`、`TextView`（Markdown/HTML）、`RichEditor`、虚拟列表（支持倒序聊天列表、吸顶分组）、Canvas 2D、WGSL `Shader`/`GpuView` | `Editor`、`Diff`、`TextView::markdown`、`Command`（⌘K）、`Resizable`、`DataTable`、`Tree`、`Chart`、虚拟列表；**没有终端组件** |
| **WebView** | ✅ 有（Linux 用 WebKitGTK 6.0） | ❌ 没有 |
| 样式 | Tailwind 4 类名，原生解析，支持任意值（`bg-[#c2542d]`、`p-[13px]`）；主题是 shadcn 格式的 `cssVars`（浅/深/自定义令牌），运行时可以 `setTheme` 切换 | GPUI 的 Styled 链式 API + `cx.theme()` |
| 像素级还原 | 接近，但不保证：控件是原生 View，文字走平台排版 | 更可控：所有像素都由 GPUI 自己画 |
| 成熟度 | v0.8.0（2026-12-02），3.9k star，0.9.0 计划冻结 API；v0.8 仍有破坏性改名 | gpui-kit 较稳定；gpui-mobile 54 star，实验性 |

### 2.2 结论：选 nsh（纯 Rust 模式）

nsh 正好命中这次的硬需求（Android、中文输入、一套代码），而这几点 gpui-kit 都没把握：

1. **Android 是一等公民，中文输入走原生 `EditText`**。gpui-mobile 恰好在 IME 这一点上还没做完。
2. **一套 UI 代码同时出 Linux 桌面和 Android**，不用维护两套界面。
3. **自带 WebView、Terminal、DiffView**。GPUI 没有 WebView，用 gpui-kit 就只能推到最后的内置浏览器、Mermaid、HTML 预览、Agent 可视化都有了可行做法，终端也不用自己写渲染。
4. **主题格式与 Antumi 天然对应**：Antumi 的令牌本来就是 CSS 变量 + `light-dark()`，可以一对一生成 nsh 的 `cssVars` 主题文件；DESIGN.md 里的像素值用 Tailwind 任意值照抄。

**代价与风险（M0 必须实测）**：

- **还原度**：原生控件 + 平台文字排版，和 Electron 截图不会逐像素一致。字号、行高、圆角、间距、颜色可以照抄；字形渲染和原生控件内部细节会有差异。如果你说的「完全照抄」要求逐像素一致，这一条是 nsh 最大的扣分项。
- **Linux 后端怎么选**：GTK4 后端在 Wayland 下有 WebView，但文字和控件是 GTK 的；GPUI 后端绘制更可控，但文档写明它的 WebView 需要 X11（Xwayland）。M0 两个都跑一遍再定，默认 GTK4。
- **API 还没冻结**：v0.8 刚有一批改名（`Stack/Screen/Modal` → `NavStack/NavPage/Dialog`），0.9 才冻结。在此之前锁定版本，升级集中做。
- **未验证的组件**：`DiffView`、`Terminal` 的平台覆盖情况、桌面能力（托盘、多窗口、可拖拽分栏）只读到了一行简介，M0 要逐个确认。
- **运行环境**：预编译运行时要求 glibc 2.39+（Arch 满足），Linux 上要 GTK 4.14+、WebKitGTK 6.0。

**退路**：桌面换回 gpui-kit，并且用 nsh 的 GPUI 后端（`nsh-platform-gpui` 的 `AppView` 可以嵌进 gpui-kit 窗口）把已经写好的 nsh 视图挂进去。也就是说，从 nsh 出发换到 gpui-kit 还能复用代码；反过来不行。业务层（`helm-client`、`helm-link`）不依赖任何 UI 框架，不受影响。

### 2.3 其它依赖选型

| 领域 | Antumi 现状 | Helm 选型 | 备注 |
|---|---|---|---|
| 异步运行时 | Node | `tokio` | |
| RPC 传输 | ws + zod | `axum`（WS）+ `tokio-tungstenite`（客户端）+ `serde` | 方法/通知用 Rust enum 定义在 `helm-protocol`，桌面和 Android 共用，不需要 schema 生成 |
| 数据库 | `node:sqlite` | `sqlx`（sqlite，WAL）+ `sqlx migrate` | 不兼容 `antumi.db`（见 §5） |
| 进程/PTY | node-pty + child_process | `tokio::process`（Agent 管道）+ `portable-pty`（终端） | |
| 终端渲染 | xterm.js | nsh `Terminal`；不够用时再用 `alacritty_terminal` 解析 + Canvas 绘制 | |
| Agent 接入 | stream-json / app-server / ACP 三套 | `agent-client-protocol` crate，全部走 ACP | Claude、Codex 用 `claude-agent-acp`、`codex-acp` 适配器，见 §3.1 |
| MCP 服务端 | 自写 | `rmcp` | 每个 Agent 启动 `helm mcp` 子命令 |
| Noise | 自写（@noble） | `snow`（支持 XX、XXpsk3、25519、ChaChaPoly、BLAKE2s） | 用 antumi 的 `noise-vectors.json` 做测试 |
| HTTP | undici | `reqwest`（rustls） | GitHub/GitLab/服务商接口 |
| git | git CLI | 调 `git` CLI（argv，不走 shell） | 与 antumi 一致，行为最稳；不引 libgit2 |
| Markdown | react-markdown + remark/rehype | nsh `TextView`（Markdown，可自定义代码块渲染） | GFM 表格、提示块需验证 |
| 代码编辑器 | CodeMirror 6 | nsh `Editor` | |
| Diff | 自写 | nsh `DiffView` | |
| 内置浏览器 / Mermaid / HTML 预览 | WebContentsView + playwright-core / mermaid.js / iframe | nsh `WebView`（Mermaid 直接在 WebView 里跑 mermaid.js） | 仍放在 M6，但已经有路线 |
| 委派扇出图、进度环 | canvas / SVG | nsh `Canvas` | |
| 图表 | 自写 SVG | nsh `Canvas` 自绘 | |
| 图标 | 117 个自绘 SVG + Material Icon Theme | 直接把 antumi 的 SVG 作为资源打包 | 「完全照抄」最省事的做法 |
| 二维码 | qrcode | `qrcode` crate | |
| 系统通知 / 托盘 / 防休眠 | Electron | `notify-rust` / `ksni` / logind inhibit（`zbus`） | nsh 没覆盖的再用这些 crate |
| 日志 | — | `tracing`（按项目 AGENTS.md 规则 10、11） | |
| Android 构建 | Expo + Kotlin 模块 | `nsh run/build --target android`（aapt2 + apksigner，不需要 Gradle） | 前台服务、扫码、Keystore 用 nsh 的原生扩展（nshm crate）接入，M0 确认做法 |

---

## 3. 工作区结构

Helm 现在是单包（`Cargo.toml` 里 `name = "Helm"`），要改成虚拟工作区。按项目规则 8、9，所有依赖版本在根 `[workspace.dependencies]` 声明，子 crate 用 `{ workspace = true }`。

```
Helm/
├── Cargo.toml                # [workspace]，无 [package]
└── crates/
    ├── helm-protocol/        # RPC 方法/通知/领域类型、版本号、手机权限白名单（纯数据，无 IO）
    ├── helm-link/            # Noise XX/XXpsk3 + 分帧 + 配对码推导（桌面网关与 Android 共用）
    ├── helm-client/          # RPC 客户端 + 断线重连 + 状态同步（桌面与 Android 共用，无 UI）
    ├── helm-store/           # sqlx 连接、迁移（migrations/）、10 张表的 Store（见 §3.2）
    ├── helm-daemon/          # 进程/PTY 托管，NDJSON over unix socket，输出缓冲与 attach 回放
    ├── helm-agents/          # AgentAdapter trait（每种 Agent 一个）+ 唯一的 AcpSession（见 §3.1）
    ├── helm-core/            # 服务层：会话、任务、worktree、账号/额度、定时、委派；axum RPC 服务
    ├── helm-mcp/             # rmcp 服务端：Helm 提供给 Agent 的工具
    ├── helm-gateway/         # 手机网关（私网地址过滤、设备授权、限流）
    ├── helm-app/             # nsh 应用（lib，nsh.json + theme.json）：桌面和 Android 同一份 UI
    │   ├── src/desktop/      #   桌面布局：标题栏、侧栏、看板、检查器、面板
    │   ├── src/mobile/       #   手机布局：Antumi 手机端的 iOS 风格页面
    │   └── src/shared/       #   共用组件：聊天行、工具调用行、Markdown、状态环、Agent 标记
    └── helm/                 # bin：`helm core` / `helm daemon` / `helm mcp` 子命令（一个二进制，多个进程角色）
```

设计要点：

- **一个二进制、多个进程角色**：保留 antumi 的进程隔离（daemon 独立，Agent 在 UI 或 core 升级重启时不中断）。发布物是 `helm` 后台二进制，加上 nsh 打出的桌面包和 APK。
- **`helm-protocol` 是唯一真源**：沿用 antumi 规则，新 RPC 先在这里定义，再到 core 实现；只增字段不改类型（与全局 API 兼容规则一致）。
- **`helm-client` 不依赖 UI 框架**：退回 gpui-kit 时业务层不用动。
- **主题从 CSS 机械生成**：写一个一次性脚本，解析 antumi `styles.css` 的 `:root` 和 `[data-palette]` 块，生成 nsh 的 `cssVars` 主题文件（5 套配色 × 浅/深），避免手抄出错。桌面和手机两套令牌（`DESIGN.md` 与 `mobile/src/theme.ts`）放在同一个主题文件里，用不同的令牌名区分。

### 3.1 Agent 接入：全部走 ACP，AgentAdapter 只管 ACP 以外的事

参考了两个现成实现：

- **Zed**（`crates/agent_servers`、`crates/acp_thread`）：Claude 和 Codex 也走 ACP，分别用 `@agentclientprotocol/claude-agent-acp` 和 `codex-acp` 适配器，从 ACP Registry 按 npx 包或预编译二进制安装。抽象分两层：
  - `AgentServer`：负责「怎么启动」，`connect()` 返回一个连接；
  - `AgentConnection`：负责「怎么对话」，方法和 ACP 一一对应（`new_session`、`load_session`、`resume_session`、`close_session`、`authenticate`、`logout` 等）。能力差异用 `supports_*()` 声明。
- **t3code**（`packages/provider-core`、`docs/internals/03_providers.md`）：`ProviderAdapter` 边界，编排层和客户端只读能力声明，永远不判断 provider 名字。几条值得照搬的规则：
  - 只声明真正支持的能力，不支持的（fork、回滚、插话、子 Agent）关掉，让上层降级；不伪造权限模式。
  - 按「provider 实例」路由，不按驱动种类：同一个 Agent 的两个账号是两个实例，状态和凭据互不共享。
  - 通用 ACP 适配器严格按规范实现，不为某个 Agent 写特判。
  - 额度/限流错误单独归类为 `usage_limit`，带恢复时间。
  - 每条终止路径（完成、停止、出错、进程退出）都要收尾未完成的工具调用、子 Agent 和待答请求。

  t3code 的 Claude 走 `claude-agent-sdk`、Codex 走 app-server，属于原生驱动；Helm 按你的要求跟 Zed 一样统一走 ACP，Antumi 的 17 种 Agent 只需要**一个 ACP 会话实现**。

Helm 的分层：

```
helm-agents
├── AgentAdapter（trait，每种 Agent 一个实现，只管 ACP 以外的事）
│     descriptor()     id、名称、logo、Antumi 文档里的权限模式与能力表
│     resolve()        找到或安装 ACP 命令（ACP Registry / npx / 本地二进制）、版本检测
│     launch_env()     按账号注入隔离的配置目录（CLAUDE_CONFIG_DIR、CODEX_HOME …）
│     classify_error() 把 Agent 的报错归类，识别 usage_limit 和恢复时间
│     capabilities()   在 ACP initialize 的结果上补充或收紧能力
└── AcpSession（唯一的会话实现，基于 agent-client-protocol crate）
      new / load / resume / prompt / cancel / set_mode / set_model
      权限请求与提问 → Helm 的确认 dock；session/update → chat_items
```

- 绝大多数 Agent 的 `AgentAdapter` 只有几十行：descriptor 加 resolve。真正有量的是 Claude 和 Codex，因为多账号换号和额度识别都在它们身上。
- 进程仍由 `helm-daemon` 持有，ACP 跑在 daemon 转发的 stdio 管道上，所以 core 重启时 Agent 不断。
- **代价**：ACP 适配器暴露的能力比原生协议少。Antumi 中依赖原生协议的功能（回合中途插话 steer、回退 rewind、计划审批的细节、用量和额度明细）要逐项确认 ACP 能否覆盖，覆盖不了的按能力声明降级，不写特判。这个检查放进 M0。
- 适配器 `claude-agent-acp` 和 `codex-acp` 需要 Node 或预编译二进制，Helm 按 Zed 的做法自动下载并管理版本。

### 3.2 数据模型：从 81 张表精简到 10 张

Antumi 表多，有两个原因：

1. **后置功能自带的表**：来源/收件箱 16 张、聊天平台 10 张、用量统计的扫描缓存 9 张、微信 3 张、浏览器 3 张、会话导入 3 张。这些功能都在 M6，届时各自只加最少的表。
2. **过度拆分**：一次会话拆成 `conversations`、`conversation_messages`、`conversation_stages`、`chat_turns`、`chat_turn_stages`、`conversation_todos`、`conversation_usage_limits` 等七八张表。

精简原则：

- **只有需要查询、筛选或关联的数据才进 SQLite**。设置、服务商、MCP 服务器、来源配置放 `~/.helm/config.toml`；密钥放 0600 的 `secrets.toml`；附件按内容哈希存文件。
- **聊天记录只有一张追加日志表** `chat_items`。用户消息、回复、工具调用、计划、待办快照、确认请求、回合结束（含 token 用量）都是其中一行，用 `kind` 区分，内容放 JSON。UI 和手机端就按这张表分页、增量同步。
- **同一个概念不拆表**：委派是 `parent_id` 不为空的会话；群聊是 `kind = discussion` 的会话；团队是 `kind = squad` 的智能体。成员放 JSON 字段。
- **不做 t3code 的事件溯源 + 投影**。它的可靠性很好，但表和代码量都翻倍；Helm 的会话历史本身就是追加日志，需要时还能用 ACP `session/load` 从 Agent 自己的存储恢复。

| 表 | 主要字段 | 支撑的功能 | 里程碑 |
|---|---|---|---|
| `projects` | id、path、name、color、settings（JSON） | 项目、彩色文件夹 | M1 |
| `conversations` | id、kind（chat/task/discussion）、project_id、agent_id、account_id、profile_id、parent_id、acp_session_id、worktree、branch、title、status、options（JSON：模型/模式/推理强度）、pinned、archived_at、时间戳 | 会话、委派、群聊、分屏、换号续跑 | M1 |
| `chat_items` | conversation_id、seq、turn_id、kind、payload（JSON）、created_at | 全部聊天内容、待办、确认、每回合用量 | M1 |
| `tasks` | id、project_id、title、body、status、position、conversation_id、depends_on（JSON）、时间戳 | 看板、任务详情、任务依赖 | M3 |
| `accounts` | id、agent_id、label、home_dir、limited_until、last_used_at | 多账号、额度用完自动换号 | M5 |
| `agent_profiles` | id、kind（agent/squad）、name、config（JSON：Agent、模型、技能、MCP、成员）、pinned、archived_at | 我的智能体、团队 | M5 |
| `memories` | id、profile_id、text、status（pending/accepted） | 智能体记忆 | M5 |
| `schedules` | id、kind（once/recurring）、spec、target（JSON）、next_run_at、enabled | 定时、预约、到点续跑 | M5 |
| `usage` | conversation_id、account_id、agent_id、model、input/output/cache tokens、at | 用量统计、额度预估 | M5 |
| `devices` | id、public_key、name、access（view/operate）、push（JSON）、last_seen_at | 手机配对 | M4 |

用 `sqlx migrate`，每个里程碑一个迁移文件，迁移不写单元测试。

---

## 4. UI 照抄策略

「完全照抄」以 antumi 的 `DESIGN.md` 和 `styles.css` 为准；nsh 自带控件的默认外观和它冲突时，听 antumi 的（用 Tailwind 任意值覆盖）。

1. **令牌层**：nsh 主题文件（shadcn `cssVars` 格式）里放与 CSS 同名的语义令牌（`bg/surface/fill/fill-2/border/border-2/text/text-muted/text-3/accent/accent-bg/info/status-*` 等），5 套配色（赤陶、靛蓝、极夜、宣纸、猫爪）× 浅/深，用 `setTheme` 切换；组件里只用令牌类名（如 `bg-surface`），不写十六进制颜色。
2. **度量**：圆角 4/6/8/12、间距 4px 刻度、字号只有「正文/小字」两档（默认 14/12）、聊天行 28–32px 行高 + 12px 左右内边距、页面宽度 800/896/1152、侧栏 240–480（默认 320）、收起后图标栏 56px、窗口默认 1280×820、最小 900×600。
3. **字体**：界面用系统字体（Linux 上回落到 Noto Sans CJK），等宽字体打包 Geist Mono（与 antumi 一致）。
4. **资源**：antumi 的 117 个自绘图标、Material Icon Theme 文件图标、Agent logo 原样作为 assets（Apache-2.0，注意保留 LICENSE/NOTICE）。
5. **手机端**：antumi 的手机端**不**遵循 DESIGN.md，而是自有的 iOS 风格（`packages/mobile/src/theme.ts`：大标题、圆角分组列表、右侧气泡），Helm Android 照抄这一套。
6. **截图比对流程**：用 `ANTUMI_HOME=~/.antumi-demo pnpm dev` 跑 antumi，在相同窗口尺寸下截图，与 Helm 在隔离的 `kwin_wayland --virtual` 会话中的截图逐页对比（项目规则 14）。nsh 用原生控件，文字排版会有平台差异，比对标准是「尺寸、间距、颜色、层次一致」，不要求逐像素相同。

---

## 5. 与 Antumi 的兼容性（已定：完全不兼容）

2026-12-03 确认：Helm 不需要和 Antumi 有任何兼容。Antumi 只是功能和外观的参考对象，具体如下：

- **数据**：不读写 `~/.antumi`、`antumi.db`、`core.json`，也不做数据迁移或导入。Helm 只用 `~/.helm` 和自己的 10 张表（§3.2）。
- **手机链路**：不和 Antumi 的手机 App 互通。QR 码协议（`helm://`）、prologue（`helm-mobile/…`）、端口和分帧参数都由 Helm 自己定。Noise 模式目前沿用 Antumi 的选择，原因是它安全，而不是为了兼容；`noise-vectors.json` 只用来验证 `snow` 本身。
- **RPC**：方法名、参数和通知都按 Helm 自己的需要设计，不需要和 Antumi 的 464 个方法一一对应。`namespace.method` 这种写法只是风格选择。
- **截图比对**：只在 §4 的 UI 还原检查中运行 Antumi，并且必须用临时的 `ANTUMI_HOME`。

---|---|---|
| 是否读写 antumi 的 `~/.antumi` 和 `antumi.db`？ | **不兼容**，Helm 用 `~/.helm` 和自己的 10 张表（§3.2） | 81 张表的历史迁移包袱很重；复刻的是功能和外观，不是数据文件 |
| 是否与 antumi 的手机 App 互通？ | **不互通**，但链路设计照搬（Noise 模式、分帧参数不变） | Helm 有自己的 Android 端；照搬设计就能复用 antumi 已验证过的安全模型，测试向量照样可用 |
| RPC 方法命名 | 照搬 `namespace.method` 命名 | 对照 antumi 实现时查找成本最低 |

---

## 6. 路线图

原则：先打通「接一个任务 → Agent 在 worktree 里干活 → 审批 → 看 diff → 合并」这条主链路，再横向扩展。每个里程碑结束时都要有可运行的产物。

### M0 技术验证（门槛，不通过就调整方案）

- [ ] nsh 纯 Rust 模板在 Linux 上跑起来，**GTK4 和 GPUI 两个后端都试**：Wayland 原生窗口、中文输入（fcitx5）、HiDPI、Geist Mono、WebView。
- [ ] 同一份代码 `nsh run --target android` 上真机（arm64）：中文输入、长列表滚动、剪贴板。
- [x] 照 Antumi 的样子做一页「会话列表 + 聊天流 + 输入框」，并和 Antumi 截图对比。（2026-12-03，`crates/helm-app`：GTK4 后端在虚拟 KWin 会话中 1 倍缩放渲染，赤陶令牌全部生效；与 Antumi 在同一虚拟会话中的截图对比，字体、侧栏结构、选中行样式、灰阶层次一致。差距：入口图标未打包，Geist Mono 未打包）
- [~] 逐个确认 `Editor`、`DiffView`、`Terminal`、`TextView`（GFM 表格、提示块）在 Linux 和 Android 上的表现；确认桌面能力：可拖拽分栏、右键菜单、多窗口、托盘、系统通知。（2026-12-03，`crates/helm-app/examples/component_probe.rs`，Linux GTK4：TextView 的标题、GFM 表格、`[!WARNING]` 提示块、代码高亮，DiffView 并排 + 词级高亮 + 语法着色，Editor 行号 + 折叠 + 缩进线，Terminal 的 ANSI 颜色，可拖拽分栏，都正常渲染。Terminal 不自带进程，通过 ref 的 `write` 和 `on_data` 接数据，正好接 daemon 的 PTY。右键菜单编译通过但需要指针右击，虚拟 Wayland 无法注入，未验证；托盘、通知 API 存在，未验证；Android 未测）
- [ ] 确认 Android 原生能力的接法（nshm crate）：前台服务、扫码相机、Keystore。
- [x] `snow` 跑通 antumi `noise-vectors.json`，XXpsk3 配对握手。（2026-12-03，`crates/helm-link`：两组向量逐字节一致；配对码推导和错误 PSK 被拒都有测试）
- [x] 用 `agent-client-protocol` 通过 `claude-agent-acp`、`codex-acp` 各完成一轮对话，包括权限请求、取消、`session/load`。（2026-12-03，`crates/helm-agents/examples/acp_probe.rs`、`acp_flows.rs`：两边都通过。拒绝写文件后文件未创建；首个回复片段后取消，回合以 `Cancelled` 结束；新连接加载会话能回放历史）
- [x] 逐项核对 Antumi 依赖原生协议的功能在 ACP 下能否实现：回合中途插话、回退、计划审批、额度/用量信息、用 `CLAUDE_CONFIG_DIR`/`CODEX_HOME` 切换账号。做一张能力表，覆盖不了的标为降级。（2026-12-04：见 `docs/specs/M5-accounts.md` §1，只有「回退」降级为分叉新会话）

**ACP 实测结果（2026-12-03）**

| 能力 | Claude（claude-agent-acp 0.114.0） | Codex（codex-acp 2.13.0） | Antumi 对应功能 |
|---|---|---|---|
| 权限模式 | default、acceptEdits、plan、auto、bypassPermissions | read-only、workspace-write、agent、agent-full-access | 权限模式选择器 |
| 模型 / 推理强度 / 快速模式 | `model`（14 项）、`effort`、`fast` | `model`（8 项）、`reasoning_effort`、`fast-mode` | 模型和推理级别选择器 |
| 计划模式 | `plan` 权限模式 | `collaboration_mode` 配置项 | 计划审批 |
| 加载 / 恢复 / 关闭 / 列出 / 删除会话 | ✅ | ✅ | 会话恢复、移交 |
| 回合中途插话 | ✅（`_meta.steering`），另有排队发送 | ✅（`_meta.steering`） | 立刻插入 ⌘↩ |
| 上下文占用 | `usage_update`（已用 / 窗口） | `usage_update` | 输入框的上下文电量条 |
| 每轮 token | `PromptResponse._meta.quota`，字段 `cachedWriteTokens` | 同一位置，字段 `cacheWriteInputTokens` | 用量统计；字段名不同，由 `AgentAdapter` 归一化 |
| 斜杠命令 | `available_commands_update` | `available_commands_update` | 聊天命令 |
| 回退（rewind） | ACP 没有 | ACP 没有 | 降级：不提供 |
| 额度用完的恢复时间 | 未触发，待验证 | 未触发，待验证 | 换号续跑 |
| 账号隔离 | 适配器读 `CLAUDE_CONFIG_DIR`（Zed 也这样用） | 适配器读 `CODEX_HOME` | 多账号；实际换号待验证 |

**ACP 实测中发现、要在 M2 处理的差异**

- **拒绝权限后的回合结局不同**：Claude 继续回合并以 `EndTurn` 结束；Codex 直接以 `Cancelled` 结束。`AgentAdapter` 要把它们归一成 Helm 自己的「被拒绝」状态，UI 不能把 Codex 的这种情况显示成「已中断」。
- **关闭连接有竞态**：`session/load` 返回后适配器还在回放历史；连接立刻断开会让 `claude-agent-acp` 写管道时 EPIPE 崩溃（退出码 1）。Helm 的会话收尾要先等回放结束、调用 `session/close`，再关进程；进程在 close 之后退出不算错误。
- 两边 token 用量字段名不同（见上表）。

**门槛**：如果桌面还原度或关键控件不过关，桌面切到 §2.2 的退路（gpui-kit，已写的 nsh 视图通过 GPUI 后端嵌入）；Android 继续用 nsh。

### M1 骨架

- 工作区和 crate 布局（§3）、`helm-protocol` 基础类型、`system.hello` 握手与 token。（2026-12-03 进度：设计见 `docs/specs/M1-protocol-daemon.md`；`helm-protocol`、`helm-daemon`、`helm-client`、`helm daemon` 子命令已完成；真实 `codex-acp` 经 daemon 跑通，core 重连后 `session/load` 能接着对话。2026-12-04：`helm-core` 完成，设计见 `docs/specs/M1-core-shell.md`。WebSocket 只监听 127.0.0.1，握手时校验 Bearer token；每个连接必须先调 `system.hello`；`core.json` 权限 0600，退出时删除；同时只允许一个实例。`helm core` 子命令、`CoreClient` 已完成。所有 crate 已接入 workspace lints）
- `helm-daemon`：`spawnPipe`/`spawn`(PTY)/`write`/`kill`/`attach` 回放，过期 socket 判定。
- `helm-store`：首批 3 张表（projects、conversations、chat_items）。（2026-12-03 完成：sqlx + 内置 SQLite，WAL；`chat_items` 的序号在一条 SQL 里分配，并发追加不重号；支持增量同步和向上翻页；删除项目级联删除会话和聊天记录）
- `helm-app` 桌面外壳：标题栏、侧栏（展开/收起）、状态栏、主区域路由、右侧面板容器、浅/深 + 5 套配色切换。（2026-12-04：外壳已完成。启动时自动拉起并连接 core；侧栏按项目分组列出对话，可新建对话；5 套配色由 Antumi 的 `styles.css` 生成到 `crates/helm-app/themes/`；在虚拟 KWin 会话里截图确认。各页面目前是占位；配色和外观选择还没持久化；点击交互由 `crates/helm-app/tests/shell.rs` 验证：用 nsh-testing 无头驱动连接真实 core，逐个按下切换配色、深浅色、打开对话、右侧面板、新建对话、收起侧栏，并断言界面变化。agent-desktop 做不了这件事，因为 nsh 的按钮在 AT-SPI 里没有提供 press 动作。拖动调宽没有验证）

### M2 会话（核心体验）

- `AcpSession` + Claude、Codex 的 `AgentAdapter`；再加 Gemini、OpenCode、Cursor（只需 descriptor + resolve）。（2026-12-04：设计见 `docs/specs/M2-session.md`。2.1 会话引擎已完成：core 按需连接或启动 daemon，在 daemon 里跑 agent；ACP 事件归一成 chat item 并推送给客户端；支持权限确认、中断；core 重启后 attach 回原进程并 `session/load`。`crates/helm-core/tests/session.rs` 用真实 codex-acp 经 WebSocket 验证了一个完整回合、拒绝权限、重启后接着对话。2.2 桌面聊天页已完成：
  - 聊天流：用户气泡、Markdown 回复、思考、工具调用、计划、权限、回合结束。
  - 权限 Dock、输入框（回车发送、运行中可中断）。
  - `crates/helm-app/tests/chat.rs` 用 nsh-testing 无头驱动 app，接真实 codex-acp，验证了发送、流式回复、从 Dock 拒绝权限。
  - 还没有在真实窗口里截图看样式，因为虚拟会话里点不进对话页。
  2.3 会话列表与系统通知已完成：
  - 侧栏有状态点（运行中 / 等待确认 / 失败 / 未读）和相对时间。
  - 回合在没人看时结束会标为未读。
  - 等确认、回合结束时发系统通知，点通知打开对应会话。
  - `tests/chat.rs` 验证了状态点和未读（含后台/前台切换）；系统通知在无头环境里观察不到，还没在真实桌面上确认过。下一步是 2.4 输入框增强。
  2.4 输入框增强已完成，M2 结束：
  - 会话配置：模型、权限模式、推理强度来自 agent 的 configOptions，按会话保存，重开 agent 后自动重新应用。
  - 发送方式：回合结束后发送（排队）、打断并发送、中断；中断后队列暂停，可以立即发送或删除。
  - @ 引用项目文件。
  - 粘贴图片发送。
  - 新增 Gemini、OpenCode、Cursor 适配器，新建对话时先选 agent。
  - `tests/chat.rs` 用真实 codex-acp 验证了以上全部功能（新 agent 本机没装，只有启动命令的单元测试）。
  - 已知缺口：排队消息和未读只在内存里；开关型配置项不显示；新 agent 的版本和登录状态不检查；立即插入（steer）没做。）
- 会话列表（按项目分组的目录树 + 导线、状态环、呼吸提醒、相对时间、上下文电量条）。
- 聊天流：用户气泡、Agent 回复 Markdown、工具调用折叠行、过程时间线、「N 步 · 用时」收起、文件编辑 diff、待办进度环、子 Agent 分叉图（静态版）。
- 输入框：@ 引用（文件/项目/会话）、图片附件、发送方式卡片（发送 / 中断 / 回合后发送 / 立即插入）、权限模式与模型选择器（ChatPicker）。
- Dock：权限确认（编号单选，数字键选、回车提交）、计划审批、提问回答。
- 系统通知（等你确认、回合完成）。

### M3 任务与工作台

- 任务看板（列宽 240–400）、新建任务、任务详情、状态机（照搬 `checkMove`/`checkStart` 规则）。（2026-12-04：设计见 `docs/specs/M3-tasks.md`。3.1 core 任务引擎已完成：`tasks` 表，按 Antumi 规则实现的状态机（手动只能移到「已完成」、提交验收、取消、重开），依赖成环检查；开始任务时在 `~/.helm/worktrees` 建 worktree、开 `kind = task` 的会话并发出提示词。`worktree.clean` 只在任务已完成或已取消、没有未提交改动、提交已合并到其他分支时才删，不加 force，保留分支。`crates/helm-core/tests/tasks.rs` 用真实 codex-acp 验证了整条流程，并做了变异检查。3.2 桌面看板已完成：侧栏「任务」打开看板，四列（可显示「已取消」），卡片带一个操作按钮，表单新建任务（项目、agent、依赖），任务详情页按状态列出操作并显示 core 的拒绝原因；侧栏「添加项目」用系统选文件夹对话框；app 实时应用 `task.changed`/`task.deleted`。nsh 没有视图间拖放，所以用按钮代替拖动。`crates/helm-app/tests/board.rs` 用真实 core 和 codex-acp 无头验证了整条流程和列宽，并做了变异检查。选文件夹对话框和真实窗口里的样式没有验证）
- worktree 生命周期（创建、清理规则严格照搬 §1.2）。
- 检查器：分支 diff、改动文件列表（按改动着色）。（2026-12-04：3.3 已完成，设计见 `docs/specs/M3-tasks.md` §4。core 新增 `task.changes`、`task.diff`：从任务开始时的提交算起，worktree 还在时包含未提交和未跟踪的文件，清理后从保留的分支读取；diff 超过 256 KB 截断。右侧面板在任务详情和任务对话里列出改动文件（A/U 绿、M/R 蓝、D 红）和行数，点开用 nsh `DiffView` 显示。core 和 app 的测试都覆盖了，并做了变异检查。回合中的改动要点「刷新」，提交列表没做）
- 文件面板（Editor + Markdown 预览）、终端面板（nsh `Terminal`）、Git 面板。（2026-12-04：3.4 已完成，设计见 `docs/specs/M3-tasks.md` §5。右侧面板分「改动 / 文件 / 终端 / Git」四个标签，都作用在任务的 worktree 或项目目录，由 core 解析，路径不能越出目录（含符号链接）。终端由 daemon 用 PTY 运行用户的 shell，app 用 libghostty 模拟器显示，切换标签后回放输出；关闭时发 SIGHUP（交互式 shell 会忽略 SIGTERM）。文件标签可筛选、用 nsh `Editor` 编辑保存、Markdown 预览；Git 标签显示分支、未提交改动并可提交全部。`crates/helm-core/tests/workbench.rs` 和 `crates/helm-app/tests/workbench.rs` 不需要 agent，各约 1–3 秒，并做了变异检查。真实窗口里的显示没有截图；push/pull/切分支没做）
- 分屏（两列会话，⌘1/⌘2）、⌘K 搜索、可自定义快捷键。（2026-12-04：3.5 已完成，设计见 `docs/specs/M3-tasks.md` §6。聊天状态拆成每列一份的 `ChatPane`；分屏规则照搬 Antumi 的 `conversation-split.ts`（侧栏「在旁边打开」、Ctrl+\ 切换并恢复上次的两列、Ctrl+1/2 聚焦、每列可关闭）；Ctrl+K 用 nsh `Command`，按 Antumi 的 `matchScore` 排序，分全部/会话/任务/文件；9 个快捷键按 Antumi 的默认键固定绑定，弹窗打开时不响应。决定不做自定义快捷键。同期完成：UI 按 Antumi 重做（看板、任务详情、新建任务弹窗、聊天页、右侧面板），中英文 i18n（nsh `t!`，状态栏切换语言，单元测试检查每个文案两种语言都有）。`shortcut:` 不搜聊天内容（要 core 全文索引）；Ctrl+点击、右键菜单「在旁边打开」未做）

### M4 Android

- `helm-gateway`：配对、设备授权（仅查看 / 查看并操作）、私网过滤、限流；桌面「设置 → 手机」二维码页。
- Android 页面：电脑列表、扫码配对、会话列表、聊天（含确认/提问 dock）、新建会话、任务列表/详情/新建、设置。
- 原生能力（nshm crate 或 nsh 现成模块）：前台服务保持连接、本地通知、扫码（不依赖 Google 服务）、Keystore 存密钥。
- 连接方式先做 LAN + Tailscale；自建中继和 WireGuard 后置。

### M5 补齐主打功能

- 多账号与额度：按账号隔离配置目录（`CLAUDE_CONFIG_DIR`/`CODEX_HOME`）、额度用完自动换号、到点续跑、移交给另一个 Agent。（2026-12-04 已完成，见 `docs/specs/M5-accounts.md`；真实换号未验证）
- 聊天增强：回合中途插话（steer）、计划审批卡、从某条消息分叉重新编辑、协作模式（计划模式）选择、自动标题；排队消息和未读状态存进数据库，重启后还在。（2026-12-05 已完成，见 `docs/specs/M5-accounts.md` §5.2）
- 委派（@ 智能体）、我的智能体（角色/模型/技能/MCP）、团队、群聊。
- 定时与预约、总览页（数字格 + 分类卡片）、用量统计。
- `helm-mcp`：待办、记忆、委派、终端等 Agent 工具。
- 完整设置页、模型服务商（含 CC Switch 导入）。
- 补齐其余 Agent 的 `AgentAdapter`（大多只有 descriptor + resolve）。

### M6 锦上添花（全部后置）

| 功能 | 后置原因 / 未来做法 |
|---|---|
| 收件箱、来源（GitHub/Jira 插件）、事项自动化、回写 | 体量大（core 约 1.2 万行），独立子系统 |
| 聊天平台（Slack/飞书/Lark/钉钉/企业微信/微信） | 独立网关进程，可最后接入 |
| 内置浏览器 | 用 nsh `WebView` 做面板；Agent 自动操作页面要另配 CDP（Linux 的 WebKitGTK 不支持 CDP，需要外部 Chromium） |
| Mermaid、可视化/HTML 预览、插件页面（iframe） | 用 nsh `WebView` 渲染；先显示源码块 |
| 宠物、弹幕、渐变背景、可导入的 Markdown 主题 | 纯装饰 |
| 委派扇出图的粒子动效 | 先做静态线 + 状态色 |
| DiceBear 头像 | 先用 Agent logo；之后移植 bottts 生成算法 |
| 远程 / WSL / SSH 后端、自建中继、WireGuard、UnifiedPush | 部署形态扩展 |
| 小助手翻译、知识库、会话导入、技能库、自动更新 | 外围功能 |
| macOS / Windows / iOS / 鸿蒙 | 平台扩展；nsh 支持 macOS、Windows、iOS，鸿蒙不支持 |

---

## 7. 工作量参考

- antumi 去掉测试后约 20 万行 TS；M0–M5 覆盖的子集大约是其中的 40%（会话、Agent 驱动、任务、git、手机端、账号额度）。
- 体量最大的三块：Agent 驱动（antumi 约 1.8 万行；全部走 ACP 后大幅缩小，主要剩多账号和额度识别）、会话服务（约 8.7 千行）、桌面聊天 UI（约 50k 行 TSX 中的一半）。
- 用 Rust 重写时，nsh 自带的 Editor、DiffView、Terminal、TextView、WebView 能省掉 antumi 里 CodeMirror、xterm、diff、markdown 相关的大量代码；桌面和 Android 共用一份 UI，又省掉手机端的单独实现。

## 8. 主要风险汇总

| 风险 | 影响 | 应对 |
|---|---|---|
| nsh 用原生控件，桌面无法逐像素还原 Electron 版本 | 「完全照抄」打折扣 | M0 做样页对比；不能接受就把桌面切到 gpui-kit（§2.2 退路） |
| nsh 0.9 前 API 不稳定 | 升级时要改代码 | 锁定版本，集中升级 |
| nsh GTK4 后端的 Wayland 支持没有文档说明；GPUI 后端的 WebView 需要 X11 | Wayland 下功能缺失 | M0 两个后端都实测 |
| ACP 适配器能力少于原生协议（插话、回退、额度明细） | 部分 Antumi 功能做不出来 | M0 做能力表；按能力声明降级，不写特判；确实必要的功能再单独评估原生驱动 |
| ACP 适配器版本变化 | 行为变化 | 锁定适配器版本，录制真实交互做回放测试（t3code 的做法） |
| 内置浏览器的自动化（Agent 操作页面） | WebKitGTK 没有 CDP | 列入 M6，需要时外接 Chromium |
| `styles.css` 1.2 万行，「完全照抄」的细节量大 | 视觉偏差 | 令牌脚本化抽取 + 逐页截图对比 |
| antumi 采用 Apache-2.0 | 复用图标、文案需保留版权声明 | 在 `assets/` 附 LICENSE 与 NOTICE |

## 参考

- nsh：<https://github.com/longbridge/nsh>，文档 <https://nsh.dev/docs>（v0.8.0）
- gpui-kit：<https://gpui-kit.com>，<https://github.com/longbridge/gpui-kit>
- gpui-mobile：<https://github.com/longbridge/gpui-mobile>
- Zed：`crates/agent_servers`、`crates/acp_thread`（<https://github.com/zed-industries/zed>）
- t3code：`packages/provider-core`、`docs/internals/01_architecture.md`、`03_providers.md`（<https://github.com/pingdotgg/t3code>）
