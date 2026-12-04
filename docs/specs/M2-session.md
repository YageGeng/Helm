# M2 设计：会话

> 日期：2026-12-04。范围：ROADMAP M2。前置：`M1-protocol-daemon.md`、`M1-core-shell.md`。

## 1. 拆分

| 步 | 内容 | 验证 |
|---|---|---|
| 2.1 | core 会话引擎：core 连 daemon，在 daemon 里跑 ACP agent，把 ACP 事件归一成 `chat_items`，推送给客户端；权限确认、中断；core 重启后续上 | 真实 codex-acp 的端到端测试（经 core 的 WebSocket） |
| 2.2 | 桌面聊天页：聊天流（用户气泡、Markdown 回复、思考、工具调用折叠行、计划、回合结束行）、输入框、权限 Dock | nsh-testing 无头测试 + 截图 |
| 2.3 | 会话列表增强：状态环、相对时间、未读；系统通知（等你确认、回合完成） | 无头测试 |
| 2.4 | 输入框增强：@ 引用、图片、发送方式卡片、模型/权限模式选择；更多 agent（Gemini、OpenCode、Cursor） | 无头测试 + 真实 agent |

本文件详细写 2.1 和它给 2.2 定下的协议；后面几步动手前再补。

## 2. 会话引擎（helm-core::session）

### 2.1 core 和 daemon

- core 启动时连 daemon；连不上就启动 `helm daemon`（找法同 app 找 core：先找 core 可执行文件所在目录，再找 `PATH`），最多重试 5 秒。
- 一个 core 只用一个 `DaemonClient`。daemon 的事件由 `DaemonRouter` 按 `process_id` 分发给各个会话。
- 拉起 agent 时，`Launch.owner` 设为会话 ID。core 重启后用 daemon 的 `list` 按 owner 找回还活着的进程。

### 2.2 一个会话的生命周期

每个会话有一个 `Session`（core 里的任务），会话第一次发消息时才创建：

1. 按 `conversation.agent_id` 找 `AgentAdapter`（`claude-acp`、`codex-acp`）。工作目录用项目路径；没有项目时用 `~/.helm/scratch`。
2. 进程：daemon 里有该 owner 的活进程就 `attach`，只接收 `end_offset` 之后的输出；没有就 `spawn`。
3. ACP 连接：`initialize`。会话有 `acp_session_id` 时执行 `session/load`，回放期间收到的更新全部丢弃（数据库里已经有了）；没有时执行 `session/new`，并把 ID 存回数据库。
4. 会话的 `options.mode` 有值时，发 `session/set_mode`。例如 Codex 设为 `read-only` 后，改文件前会先请求确认。
5. 之后在同一个 ACP 连接上处理 `send`、`cancel` 和权限回答。

agent 进程退出、ACP 连接断开时，`Session` 结束：正在进行的回合写一条 `turn_end{stop_reason:"error"}`，会话状态改为 `failed`。下次发送时重新走 1–4 步。

### 2.3 回合

- `chat.send` 生成 `turn_id`（UUID），先写入 `user_message`，再发 `session/prompt`。会话状态改为 `running`。
- 回合进行中再次发送会被拒绝（`-32003 conversation_busy`）。`shortcut:` 「回合后发送 / 立即插入」放到 2.4 做。
- `chat.cancel` 发出 `session/cancel`，并取消所有还没回答的权限请求。
- prompt 返回后写 `turn_end`，会话状态改回 `idle`。

**停止原因归一**：用户按了中断时记为 `cancelled`。否则 agent 返回的 `Cancelled` 记为 `end_turn`，因为 Codex 在权限被拒后会回 `Cancelled`，Claude 回的是 `EndTurn`。其余原因照搬：`end_turn`、`max_tokens`、`max_turn_requests`、`refusal`。prompt 出错时记为 `error`，并附上错误信息。

### 2.4 归一后的 chat item

`chat_items.kind` 和 `payload` 是 Helm 自己的格式，不保存 ACP 原文：

| kind | payload | 合并规则 |
|---|---|---|
| `user_message` | `{text}` | — |
| `agent_message` | `{text}` | 连续的消息片段拼接到同一条，中间插进别的条目就新开一条 |
| `thought` | `{text}` | 同上 |
| `tool_call` | `{tool_call_id, title, kind, status, content, locations, raw_input}` | 同一 `tool_call_id` 的后续更新合并到同一条（只覆盖有值的字段） |
| `plan` | `{entries:[{content, priority, status}]}` | 一个回合只有一条，每次更新整体替换 |
| `permission` | `{request_id, title, options:[{option_id, name, kind}], outcome}` | 回答后更新 `outcome`：`{selected:option_id}` 或 `"cancelled"` |
| `turn_end` | `{stop_reason, error?, duration_ms}` | — |

可用命令、模式、用量、会话信息等其他更新，2.1 先不记录。

「更新已有条目」需要 store 新增 `update_chat_item(conversation_id, seq, payload)`。条目的 `seq` 不变，客户端按 `seq` 原位替换。

### 2.5 权限

ACP 请求在连接的处理函数里必须马上返回，否则会堵住消息循环，所以先用 `connection.spawn` 起一个任务，在任务里等用户回答：

1. 写入 `permission` 条目，会话状态改为 `waiting`。
2. 等待 `permission.respond`；回合被取消或会话结束时视为 `cancelled`。
3. 回给 agent，更新条目的 `outcome`，会话状态改回 `running`。

### 2.6 core 重启

- 启动时把状态为 `running` / `waiting` 的会话改为 `idle`，并各写一条 `turn_end{stop_reason:"interrupted"}`。`shortcut:` 这段时间里 agent 的输出会丢失；以后可以改为从 daemon 缓冲区的 offset 处接着回放。
- 进程还活着时，下次发送会 `attach` 回去，再 `session/load`，对话照常继续。

## 2.7 桌面聊天页（2.2）

- **数据**：打开会话时用 `chat.items` 取最新一页（200 条）。之后靠 `chat.item` 通知按 `seq` 原位更新：只处理当前打开的会话，`seq` 已有就替换，没有就追加。`conversation.changed` 替换侧栏里对应的会话。
- **聊天流**：阅读宽度 800，各种条目的显示方式：
  - `user_message`：靠右的气泡。
  - `agent_message`：用 nsh 的 `TextView` 渲染 Markdown。
  - `thought`：弱化的小字。
  - `tool_call`：一行，显示「标题 · 状态」。
  - `plan`：每步一行，前面加状态符号。
  - `permission`：一行，显示请求内容和回答结果。
  - `turn_end`：弱化的一行，显示「结束原因 · 用时」。
- **权限 Dock**：最后一条 `permission` 还没回答时，在输入框上方显示请求内容和带编号的选项按钮，按下即调用 `permission.respond`。按钮的无障碍名称以「允许」或「拒绝」开头，后面跟 agent 给的选项名。`shortcut:` 数字键选择、回车提交留到 2.4。
- **输入框**：多行输入，回车发送。会话 `running` / `waiting` 时，「发送」换成「中断」（`chat.cancel`）。发送失败时在输入框上方显示错误。
- `shortcut:` core 断开后不会自动重连，客户端重连后用 `chat.items{after}` 补齐的逻辑留到以后。
- **测试**：`crates/helm-app/tests/chat.rs`，用 nsh-testing 无头驱动 app，连接进程内的 daemon、core 和真实 codex-acp：发送后等到回复 pong；在 read-only 模式下让它执行命令，从 Dock 选择拒绝，确认回合正常结束。

## 2.8 会话列表与系统通知（2.3）

- **状态标记**：侧栏每行标题前一个 8px 的圆点，无障碍名称说明状态：
  - `running`：强调色圆环，「运行中」。
  - `waiting`：警告色实心点，「等待确认」。
  - `failed`：危险色实心点，「失败」。
  - 空闲但有未读：强调色实心点，「未读」。
  - 空闲且已读：不显示。
- **相对时间**：行右侧显示 `updated_at` 距今多久：「刚刚」（1 分钟内）、「N 分钟前」、「N 小时前」、「N 天前」（7 天内）、「N 周前」（30 天内），更早显示「N 个月前」，不用处理时区。每分钟刷新一次。
- **未读**：回合结束（状态从 `running` / `waiting` 变成 `idle` / `failed`）时，如果这个会话没打开，或者 app 不在前台，就标为未读。打开会话、或者 app 回到前台时正打开的那个会话，清掉未读。`shortcut:` 未读只记在 app 内存里，重启 app 后丢失；手机端（M5）需要跨端同步时再存进 core。
- **系统通知**：app 不在前台，或者变化的不是正打开的会话时，发系统通知：
  - 变成 `waiting`：「等你确认」+ 会话标题。
  - 回合结束：「回合完成」或「回合失败」+ 会话标题。
  - 通知 ID 用会话 ID；点通知打开那个会话。连上 core 时请求一次通知权限。
- **测试**：扩展 `tests/chat.rs`：
  - 回合进行中，行上出现「运行中」。
  - 等确认时出现「等待确认」。
  - app 切到后台时结束的回合留下「未读」，回到前台后消失。
  - `tests/shell.rs` 检查种子会话显示「刚刚」。
  - 无头环境里没有系统通知，所以通知只靠日志人工确认。

## 2.9 输入框增强（2.4）

分五小步，每步各自测试：

### 2.4a 会话配置（模型、推理强度、权限模式）

- 配置项全部来自 agent：`session/new`、`session/load` 返回的 `configOptions`，以及会话中途的 `config_option_update`。老式的 `modes` 换算成一个 `id = "mode"` 的配置项。codex-acp 实测给出 `model`、`reasoning_effort`、`fast-mode`、`mode`、`collaboration_mode`。
- 只支持下拉选择（`select`）类型；开关（`boolean`）类型先跳过（`shortcut:`）。
- 用户的选择存进会话的 `options`：键是配置项 id，值是选项值。M2.1 用的 `options.mode` 正好就是其中一项。
- 会话打开时，按 `options` 逐项设置：配置项来自 `configOptions` 的用 `session/set_config_option`，老式 mode 用 `session/set_mode`。agent 不认识的键记一条警告后跳过。
- 协议：
  - `conversation.config {conversation_id}` 返回 `Vec<ConfigOption>`。会话没在运行时会先启动它（打开对话页时调用，相当于预热）。
  - `conversation.set_config {conversation_id, config_id, value}` 返回新的 `Vec<ConfigOption>`：先存进 `options`，会话在运行就立刻应用；回合进行中返回 `-32003`。
  - 通知 `conversation.config {conversation_id, options}`：配置项变化时推送。
- 界面：输入框底栏显示「权限模式」「模型」「推理强度」三个按钮（按 category 区分 `mode`、`model`、`thought_level`），点开是选项列表。

### 2.4b 发送方式

- `chat.send` 新增 `delivery` 字段：
  - `now`（默认）：空闲时直接发送，忙时返回 `-32003`。
  - `after_turn`：忙时排队，空闲时直接发送。
  - `interrupt`：中断当前回合，回合结束后立刻发送。
- 排队的消息存在 core 内存里，每个会话一个队列。`shortcut:` core 重启后队列丢失。
- 回合以 `end_turn` 结束时，自动发出队首；以其他原因结束（中断、出错）时，队列暂停，等用户处理。
- 协议：
  - `chat.queue {conversation_id}` 返回 `QueueState {held, items: [{id, text}]}`。
  - `chat.unqueue {conversation_id, queued_id}`：删除一条。
  - `chat.send_queued {conversation_id, queued_id}`：空闲时立刻发送这一条，同时解除暂停。
  - 通知 `chat.queue`：推送 `{conversation_id, held, items}`。
- 界面：
  - 运行中按回车，默认是「回合结束后发送」。
  - 发送按钮旁边的「⌄」打开发送方式卡片，选项有：中断、回合结束后发送、打断并发送。
  - 队列显示在输入框上方，每条可以删除；暂停时显示「已暂停」和「立即发送」按钮。
  - 立即插入（steer）需要 agent 支持，codex-acp 不支持，先不做。

### 2.4c @ 引用文件

- `project.files {project_id, query}` 返回最多 50 个相对路径。
  - 候选来自 `git ls-files --cached --others --exclude-standard`；不是 git 仓库时，按广度优先遍历目录，最多 5000 项，跳过以 `.` 开头的目录和 `node_modules`。
  - 匹配顺序：文件名前缀、文件名包含、路径包含、文件名按字母顺序匹配。
- 输入框里最后一个词以 `@` 开头时，在上方弹出候选列表。选中后替换成 `@路径 `，路径里有空格时写成 `@"路径"`。
- 发送给 agent 时就是普通文本，和 Antumi 一样。没有项目的会话不弹出候选。

### 2.4d 图片

- 往输入框粘贴图片：支持 png、jpeg、gif、webp，每条消息最多 10 张，每张最大 10 MB。输入框上方显示缩略图，可以删除。
- `chat.send` 新增 `images: [{mime_type, data}]`，`data` 是 base64。
  - core 检查 agent 的 `promptCapabilities.image`，不支持就返回 `-32602`，提示「该 agent 不支持图片」。
  - 图片存进 `~/.helm/attachments/<uuid>.<ext>`，`user_message` 新增 `images: [文件路径]`。
  - 发给 agent 时，文本后面跟着 ACP 的 `image` 内容块。
- 聊天流里的用户气泡下方显示缩略图。

### 2.4e 更多 agent

- 新增适配器：
  - Gemini：`gemini --acp --skip-trust`
  - OpenCode：`opencode acp`，环境变量 `OPENCODE_DISABLE_AUTOUPDATE=1`
  - Cursor：`cursor-agent acp`
- `agent.list` 返回 `[{id, name, available}]`。命令在 `PATH` 上才算可用；Claude 和 Codex 走 npx，看 `npx` 在不在 `PATH` 上。
- 侧栏「新建对话」改成先选 agent，不可用的显示为灰色。
- 本机没装这三个 CLI，只做启动命令的单元测试；真实对话等装好后再测。

## 3. 协议新增（helm-protocol::core）

| 方法 | 参数 | 结果 |
|---|---|---|
| `chat.items` | `conversation_id`, `after`（seq，可空）, `before`（seq，可空）, `limit` | `Vec<ChatItem>` |
| `chat.send` | `conversation_id`, `text` | `{turn_id}` |
| `chat.cancel` | `conversation_id` | `{}` |
| `permission.respond` | `conversation_id`, `request_id`, `option_id`（可空，表示取消） | `{}` |

通知：

| 方法 | 参数 | 时机 |
|---|---|---|
| `chat.item` | `ChatItem` | 新增或更新一条（客户端按 `conversation_id + seq` 原位替换） |
| `conversation.changed` | `Conversation` | 状态、标题、`acp_session_id` 变了 |

新错误码：`-32003 conversation_busy`、`-32005 agent_unavailable`（未知的 agent、进程起不来、ACP 初始化失败）。

core 内部用一个 `broadcast` 通道把通知发给每个连接；某个连接跟不上时断开它，客户端重连后用 `chat.items{after}` 补齐。

## 4. 测试

`crates/helm-core/tests/session.rs`，用真实 codex-acp（需要网络和本机的 Codex 登录），经 core 的 WebSocket 测：

1. 新建项目和会话，`chat.send("Reply with exactly: pong")`，等到 `turn_end`，确认 `agent_message` 里有 pong，`chat.items` 和通知收到的一致。
2. 让 agent 执行一个需要确认的命令，收到 `permission` 后拒绝，确认回合以 `end_turn` 结束，条目的 `outcome` 已更新。
3. 停掉 core，daemon 保持运行，再启一个 core，问「上一条你回了哪个词」，确认回答是 pong（走 attach + `session/load`）。
