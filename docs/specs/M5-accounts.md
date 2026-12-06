# M5 设计：ACP 能力表、多账号与额度

> 日期：2026-12-04。范围：ROADMAP M0 遗留的「ACP 能力表」+ M5 第一块「多账号与额度」。参考 Antumi 的 `core/src/agents/acp/acp-driver.ts`、`core/src/agent-accounts.ts`、`core/src/agent-account-home.ts`、`core/src/usage-service.ts`、`core/src/usage-limit-resume.ts`、`core/src/conversation-handoff.ts`。

## 1. ACP 能力表

实测对象：codex-acp 2.13.0、claude-agent-acp 0.114.0，用 Helm 的启动命令跑 `initialize`、`session/new` 和一次很短的提示。没有实际触发的（计划审批、额度用完、fork）来自适配器源码，表里标「源码」。

| 功能 | Antumi 原生做法 | codex-acp | claude-agent-acp | Helm 的做法 |
|---|---|---|---|---|
| 回合中途插话 | Claude 往 stdin 再写一帧；Codex `turn/steer` | 支持：扩展方法 `_session/steering`，`initialize._meta.steering.supported=true`；`/compact`、`/review` 回合不收 | 支持：同上，权限请求挂起时排在之后 | 用 `_session/steering`（Antumi 的 ACP 驱动也是这样）；返回 `promptRequired` 时改为正常发送。替换现在的「打断并发送」 |
| 回退（编辑旧消息） | Claude `--resume-session-at --fork-session` + `rewind_files`；Codex `thread/fork` | 部分：`session/fork` + `cursorId` 在某一轮处分叉（源码）；`_session/rewind` 只对 JetBrains AIR 客户端开放 | 同 codex | **降级**：在旧消息处 fork 出一个新会话（需要 `unstable_session_fork`、`unstable_session_cursors`）；不恢复文件，文件用 git/worktree 自己处理。不冒充 AIR 去调 `_session/rewind` |
| 计划审批 | Claude `ExitPlanMode` 的 `can_use_tool`；Codex `collaborationMode: plan` + plan 条目 | 支持：配置项 `collaboration_mode`（default/plan）；计划完成时发权限请求「Implement this plan?」，选项 `implement_plan` / `revise_plan`（源码） | 支持：模式 `plan`；`ExitPlanMode` 变成权限请求「Ready to code?」，选项 `exit-plan-*` 和「No, keep planning」（源码） | 现有权限卡片已能显示和回答；只需按 `kind = switch_mode` 把它渲染成计划卡（计划正文 + 批准/继续规划）。不做 Antumi 的「保存计划不执行」 |
| 每回合 token | Claude `result.usage`；Codex `thread/tokenUsage/updated` | 支持：`PromptResponse.usage` + `_meta.quota` | 支持：同上，按模型细分 | 打开 `unstable_end_turn_token_usage`，回合结束写 `usage` 表 |
| 上下文用量 | 同上 | 支持：`usage_update {used, size}` | 支持：同上 | 聊天头部显示上下文占用环 |
| 费用 | Claude `total_cost_usd` | **不支持** | 支持：`usage_update.cost`（会话累计） | 有就记差值，codex 显示「—」 |
| 额度窗口（5 小时 / 7 天） | Claude `rate_limit_event`；Codex `account/rateLimits/updated`；另有带外 HTTP 轮询 | **不支持**（只在 `/status` 的文字里） | 支持：`usage_update._meta["_claude/rateLimit"]` | 带外轮询（§3.4），两家统一；claude 的 `_meta` 顺手用来更新 |
| 额度用完的识别 | Claude 错误文字 / `rate_limit_event.status=rejected`；Codex `codexErrorInfo=usageLimitExceeded` | `-32603`，`data.codexErrorInfo = "usageLimitExceeded"`（源码） | `-32603`，`data.errorKind = "rate_limit"`，`data.rateLimit.resetsAt`（源码） | 在 `AgentAdapter` 上加 `usage_limit(&error) -> Option<UsageLimit>`，每家一个实现 |
| 账号隔离 | `CLAUDE_CONFIG_DIR` / `CODEX_HOME` | 支持（实测：空目录里生成了状态文件） | 支持（实测：空目录显示未登录） | `AgentAdapter::launch(cwd, account_home)` 已经有这个参数，接上即可 |
| 登录 | 终端里跑 `claude auth login` / `codex login` | `authMethods`: `api-key`、`chat-gpt`；或 `CODEX_HOME=… codex login` | `authMethods` 默认为空；或 `CLAUDE_CONFIG_DIR=… claude auth login` | 和 Antumi 一样：在 Helm 的终端面板里跑登录命令，结束后读邮箱 |
| 斜杠命令 | 各自协议 | 支持：`available_commands_update` | 支持 | M5 后面的块再接 |
| MCP（给 `helm-mcp` 用） | 启动参数 | stdio、http、acp；**不支持 SSE** | stdio、http、sse、acp | `helm-mcp` 用 stdio，两家都能用 |

结论：

- 没有做不出来的功能。**降级的只有一项**：回退只能在旧消息处分叉成新会话，不能原地改写，也不恢复文件。
- 不用写针对某个智能体的特判。差异放在 `AgentAdapter` 的方法里，分两类：
  - 能力声明：从 `initialize` 读到的 `steering`、`fork`；
  - 额度相关：额度错误怎么解析、带外怎么查额度。
- 要打开 `agent-client-protocol` 的这几个 feature：
  - `unstable_end_turn_token_usage`
  - `unstable_session_fork`
  - `unstable_session_cursors`
  - `unstable_auth_status`

插话、计划卡和回退不在 M5 原来的清单里，但代价小。放在本块之后，作为 5.2 单独做（§4）。

## 2. 多账号与额度：范围

ROADMAP M5 第一条：

- 按账号隔离配置目录；
- 额度用完自动换号；
- 到点续跑；
- 移交给另一个 Agent。

另外加上用量记录，因为换号和续跑都要靠它。

不做（`shortcut:`）：

- 定时让额度窗口开始计时（Antumi 的 quota warmup），放到「定时」那块；
- 模型服务商（API key 账号），放到设置页那块；
- macOS 钥匙串，Helm 只有 Linux。

## 3. 设计

### 3.1 数据

迁移分两份：`0003_m5_usage.sql` 建 `usage` 表（5.1a），`0004_m5_accounts.sql` 建 `accounts` 表，并给 `conversations` 加 `account_id`（5.1b）：

| 表 | 字段 |
|---|---|
| `accounts` | `id`、`agent_id`、`label`、`email`（可空）、`home_dir`、`limited_until`（可空，毫秒）、`last_used_at`、`created_at` |
| `usage` | `conversation_id`、`account_id`（可空 = 默认账号）、`agent_id`、`model`、`input_tokens`、`output_tokens`、`cached_tokens`、`cost_micros`（可空）、`at` |

另外在 `conversations` 表新加一列 `account_id`，可空。为空表示用户自己的默认账号，也就是不设环境变量。

- 默认账号不写进表。界面上显示成「本机账号」。
- 账号目录是 `<helm home>/accounts/<agent>/<id>`。id 一旦生成就不再改，因为 Claude 把登录状态和目录路径绑在一起。

### 3.2 账号目录与共享（照搬 Antumi `agent-account-home.ts`）

新建账号时，把会话历史等共享内容用软链接指回用户自己的目录。这样同一个会话换了账号也能 `session/load` 接着跑。

- **Claude**：
  - 软链接：`projects`、`file-history`、`todos`、`plans`、`shell-snapshots`、`session-env`、`paste-cache`、`tasks`、`transcripts`、`history.jsonl`、`skills`、`plugins`、`agents`、`commands`、`output-styles`；
  - `settings.json` 复制一份；
  - `CLAUDE.md` 只写一行 `@import`，指向用户自己的文件。
- **Codex**：除了 `auth.json`、`*.lock` 和 SQLite 的 `-wal`/`-shm`/`-journal` 文件，其他全部软链接。

这部分放在 `helm-agents` 里，每家的 `AgentAdapter` 实现一个 `prepare_home(home, user_home)`。

### 3.3 登录

1. 「添加账号」时先建好账号目录。
2. 在右侧面板的终端里，用这个账号的环境变量跑 `codex login` 或 `claude auth login`。终端已有的 `Launch.env` 就能传。
3. 终端退出后，读出账号身份：
   - Codex：解码 `auth.json` 里 id_token 的 `email`；
   - Claude：读 `.claude.json` 里的 `oauthAccount.emailAddress`。
4. 下面两种情况删掉这个新账号，并提示原因：
   - 读不到身份（登录没成功）；
   - 和已有账号是同一个人。

### 3.4 额度查询

core 里有一个 `UsageService`，每 5 分钟查一次每个已登录账号，默认账号也查。查询从 core 进程直接发到智能体厂商，用的是这个账号自己的凭据，和 Antumi 的做法相同：

- **Claude**：`GET https://api.anthropic.com/api/oauth/usage`，令牌取自账号目录里的 `.credentials.json`，读 `five_hour` 和 `seven_day` 的 `utilization` 和 `resets_at`。
- **Codex**：`GET https://chatgpt.com/backend-api/wham/usage`，令牌取自 `auth.json`，读 `primary_window` 和 `secondary_window`。

查询结果只放在内存里，通过新的 `AccountsChanged` 事件推给客户端，不写库。

- 查询失败（令牌过期、网络不通）只记一条警告，界面显示「未知」，不影响聊天。
- 需要新增 HTTP 客户端依赖 `reqwest`，使用 rustls。这是 M5 里唯一新增的依赖。

### 3.5 额度用完：换号与到点续跑

一个回合失败时，先用 `adapter.usage_limit(&error)` 判断是不是额度用完。如果是：

1. 把这个账号的 `limited_until` 设为错误里给的 `resetsAt`，错误里没有就用查询到的额度窗口。然后在聊天里插一条 `usage_limit` 消息，包含：
   - `resets_at`；
   - 换到了哪个账号（`switched_to`）；
   - 什么时候续跑（`continue_at`）。
2. **换号**：这个会话没有手动指定账号时才换。规则和 Antumi 的 `pickAccount` 一样：
   - 只从已登录、没用完额度的账号里选；
   - 先比用量，选用得最少的；
   - 用量相同时，选闲置最久的。

   选中后杀掉当前的智能体进程，改写会话的 `account_id`，用新账号的环境变量重新拉起，再 `session/load` 接上原会话，然后马上续跑。
3. **到点续跑**：没有账号可换时，在 `resets_at + 5 秒` 续跑，发 Antumi 的续跑提示词，意思是「额度已恢复，请继续刚才的工作」。时间存在 `usage_limit` 那条消息里，core 重启后从库里恢复定时。
4. 连续 3 次撞到额度、而且中间没有一个回合成功结束，就停止自动续跑。用户自己发了消息，就取消待续跑。

### 3.6 移交

会话菜单里加一项「移交给…」，选另一个智能体。流程：

1. 把会话里能看到的消息写成一个 Markdown 文件，放在 `<helm home>/handoffs/`。
2. 停掉当前智能体。
3. 新建一个同项目的会话，第一条消息是：「请先阅读移交文件 `<path>`，结合当前项目目录现状继续协助用户。」后面跟上用户填的备注。

移交不经过任何智能体协议。任务会话不能移交，因为一个任务只对应一个会话。

### 3.7 界面

- **设置 → 账号**：
  - 按智能体分组列出账号，每个显示名称、邮箱、两个额度条（5 小时、7 天）、「受限至 HH:mm」；
  - 操作：添加（打开登录终端）、重新登录、改名、删除（会停掉正在用这个账号的会话）。
- **输入框底部**：加一个账号选择器，就叫「账号」，放在模型旁边。默认是「自动」；选定某个账号，就等于手动指定，不再自动换号。
- **聊天里的 `usage_limit` 消息**：显示「额度已用完，HH:mm 恢复」。按情况再显示：
  - 换了号：「已切换到 X」；
  - 等待续跑：「将于 HH:mm 自动继续」和「取消」按钮。
- **聊天头部**：上下文占用环（`used/size`），claude 的会话再加上累计费用。

### 3.8 协议（只加不改）

- 新方法：
  - `account.list`、`account.add`、`account.login`、`account.rename`、`account.delete`；
  - `conversation.set_account`；
  - `conversation.handoff`。
- 新事件：`AccountsChanged`。
- 新增的字段：
  - `Conversation.account_id`（可空）；
  - `ChatContent` 新增 `UsageLimit` 这一种。

## 4. 拆分

| 步 | 内容 | 验证 |
|---|---|---|
| 5.1a ✅ | 打开 ACP feature；把每回合用量写进 `usage` 表；`usage_update` 转发给客户端，聊天头部显示上下文占用环和费用 | 真实 codex-acp 端到端：一个回合后 `usage` 表里有一行，且 token 数大于 0 |
| 5.1b ✅ | `accounts` 表、账号目录与共享软链接、登录终端、设置 → 账号页 | `prepare_home` 的单元测试（临时目录）；账号页的无头测试。登录要真实账号，只手动验一次 |
| 5.1c ✅ | `UsageService` 额度查询、额度条 | 两家响应 JSON 的解析单元测试；真实查询手动验一次 |
| 5.1d ✅ | 识别额度用完、换号、到点续跑、`usage_limit` 消息 | 每家错误数据的解析单元测试；换号和续跑的规则写成纯函数，做单元测试 |
| 5.1e ✅ | 移交 | 真实 codex-acp：移交后新会话的第一条消息引用了移交文件 |
| 5.2 ✅ | 插话（`_session/steering`）、计划卡、在旧消息处分叉 | 真实 codex-acp：回合进行中插一句话，回复里能体现这句话 |

**测试约束（2026-12-04 用户决定）**：凡是要连真实智能体的测试和探测，一律只用 codex。不读、不用 Claude 的登录凭据：不碰 `.credentials.json`，不调 Anthropic 的用量接口，不对真实的 Claude 账号运行 claude-agent-acp。Claude 相关的代码路径（凭据解析、用量查询、额度错误解析）只用写在测试里的假 JSON 数据做单元测试。

5.1a 已完成（2026-12-04）：输入 token 包含缓存读写；每回合费用取会话累计费用的增量，在回合结束那一刻计算（`shortcut:` 费用的推送如果晚于回合结束到达，会被算进下一回合；要更准的话，改成回合结束后再等一次 `usage_update`）。客户端打开会话时，core 会重发一次当前的上下文用量。

5.1b 已完成（2026-12-04）。和上文不同的地方：

- `conversations.account_id` 在 0001 里就已经有了，所以 `0004_m5_accounts.sql` 只建 `accounts` 表。SQLite 不能给已有的列补外键，删账号时在同一个事务里把会话的 `account_id` 清空。
- `account.add` 只建行和一个空的账号目录（目录权限 0700），返回 `Account`；登录拆成单独的 `account.login`，返回 `TerminalOpened`。界面上「添加账号」会连着调这两个。这样测试里可以只测增删改，不碰任何登录。
- 共享软链接不在添加时做，而是在每次 `account.login` 和每次用这个账号启动智能体之前做（`prepare_home` 可以反复跑）。这样用户目录里后来新增的东西也会被链接上，测试也不会碰到真实的 `~/.codex`、`~/.claude`。
- 登录结束的结果通过新事件 `account.login_ended`（`LoginEnded`）告诉客户端，账号列表的变化走 `accounts.changed`。
- 会话指定的账号不可用（被删、目录准备失败）时，启动直接报错，不悄悄退回本机账号。回合进行中不能切换账号（`CONVERSATION_BUSY`）；切换后会停掉空闲的会话进程，下一条消息用新账号重新拉起。
- `shortcut:` 重新登录时如果登成了另一个已有账号的同一个人，两个账号都保留，由用户自己删；只有新账号才会被当成重复删除。
- `shortcut:` Codex 只预先建好 `sessions`、`archived_sessions` 两个共享目录，其他条目只链接用户目录里已经存在的。
- `shortcut:` 设置页的额度条、「受限至」留给 5.1c / 5.1d；输入框的账号选择器里「自动」暂时就是本机账号，自动换号在 5.1d。
- 真实登录没有自动化测试，按用户要求手动验证。

5.1c 已完成（2026-12-04）。和上文不同的地方：

- 服务叫 `Quotas`（`crates/helm-core/src/quotas.rs`），不叫 `UsageService`。启动时查一次，之后每 5 分钟一次；登录成功后马上查这个账号；新方法 `account.quota_refresh` 立刻全部重查。每个请求 15 秒超时。
- 结果走新方法 `account.quotas` 和新事件 `account.quota`（`AccountQuota`），不走 `AccountsChanged`。新协议类型 `QuotaWindow { kind, used_percent, resets_at }` 和 `AccountQuota { account_id, windows, checked_at, error }`，`resets_at` 是 Unix 毫秒。
- 请求和解析在智能体适配器上：`AgentAdapter::quota_request(home)` 从账号目录的凭据文件读令牌，没有令牌就返回 `None`，什么都不发；`parse_quota(body)` 把回复变成窗口。Codex 照 Antumi 多带 `User-Agent: codex-cli`、`OpenAI-Beta`、`originator` 头，有 `tokens.account_id` 时带 `ChatGPT-Account-Id`；Codex 窗口按 `limit_window_seconds` 命名（18000 秒是 `five_hour`，604800 秒是 `seven_day`，误差一分钟），认不出时主窗口当 5 小时、副窗口当 7 天，也接受顶层的 `primary_window`/`secondary_window`。Claude 读 `five_hour`、`seven_day`、`seven_day_opus`、`seven_day_sonnet`，`utilization` 本来就是 0–100。重置时间接受秒、毫秒和 ISO 8601（手写解析，没加日期依赖）。
- 回复里一个认识的窗口都没有，也当成失败，界面显示「额度未知」，次要文字显示原因。错误信息去掉了 URL，不含任何请求头。
- `shortcut:` **默认账号（本机登录）不查额度**，和 §3.4 不同：这样 Helm 永远不读用户自己的凭据。只查 `accounts` 表里、目录在 `<helm home>/accounts/` 下的账号。要查默认账号，得用户明确同意后再加。
- `shortcut:` 界面上的重置时间是相对时间（「3 小时 20 分后重置」「2 天后重置」），不是「重置于 HH:mm」：app 里没有时区来源，又不能加日期依赖。
- `shortcut:` Claude 的 `User-Agent` 固定成 `claude-cli/2.1.0 (external, cli)`，Antumi 是问本机装的 `claude --version`；Claude 回复里的 `limits` 数组（按模型的周额度新格式）没读。
- 测试只覆盖 Codex（用户要求）：Codex 凭据文件、请求头、回复解析、重置时间解析、哪些账号会被查、回复或错误怎样变成 `AccountQuota` 都有单元测试；core 的集成测试确认没有凭据文件时 `account.quota_refresh` 不发请求、结果为空；设置页的无头测试只验「额度未知」。**已知缺口**：Claude 的凭据读取、请求头和回复解析没有任何测试；两家的真实查询都还没手动验过。

5.1d 已完成（2026-12-04）。和上文不同的地方：

- 识别：`AgentAdapter::usage_limit(&data)` 读 `session/prompt` 失败时 ACP 错误的 `data`。Codex 认 `codexErrorInfo` 为 `usageLimitExceeded`（文字，或对象的键），不带重置时间；Claude 认 `errorKind = rate_limit`，重置时间取 `rateLimit.resetsAt`。用户自己中断的回合不算。
- 重置时间：错误里没有，就用这个账号最近一次额度读数里「已满」窗口的最晚重置时间；还没有，就当 15 分钟后（`shortcut:`，和 Antumi 一样）。账号的 `limited_until` 设成这个时间。
- 「手动指定」用新列 `conversations.account_pinned`（迁移 `0005_m5_limits.sql`，协议 `Conversation.account_pinned`，`#[serde(default)]`）。`conversation.set_account` 选了账号就是手动；选「自动」（`account_id = None`）回到本机账号并允许自动换号。core 自己换号时不置这个标记，所以输入框里仍显示「自动」。
- 换号规则在 `crates/helm-core/src/session/limits.rs` 的 `AccountPick::pick`：同一智能体、已登录、不是当前账号、`limited_until` 已过、额度读数里没有已满且未重置的窗口；按最满窗口的用量升序，再按 `last_used_at` 升序（没用过的最先），再按创建顺序。`last_used_at` 在每次以这个账号启动智能体时更新。`shortcut:` **永远不会换回本机账号**，因为 Helm 不读它的额度。
- 换号后：停掉智能体进程（等它退出，最多 5 秒），用新账号重新拉起并 `session/load`，再发续跑提示词。这条消息走会话自己的命令通道，不算用户操作。
- 续跑提示词用 Antumi 的英文原文（`CONTINUE_TEXT`），在聊天里显示为一条用户消息（`shortcut:` Antumi 不显示它）。
- 「连续」的计数放在内存里，回合正常结束或用户自己发消息时清零，core 重启也清零（和 Antumi 一样）。超过 3 次就既不换号也不续跑，`usage_limit` 消息里没有 `continue_at`。
- 新方法 `conversation.cancel_resume`：取消等待中的续跑，并把那条消息的 `continue_at` 清空。用户自己发消息也会取消。
- 重启恢复：`usage_limit` 消息是会话最后一条、并且有 `continue_at` 时，core 启动后重新定时；时间已过就马上续跑。后面只要有任何消息（续跑或用户发言），就说明已经处理过。
- 界面：聊天里显示「额度已用完，X 后恢复」，加上「已切换到 X 并继续」或「将于 X 后自动继续」和「取消」按钮；设置页的账号显示「受限，X 后恢复」。时间都是相对时间（同 5.1c）。
- **测试**：Codex 错误解析、换号规则、续跑时间和次数上限、续跑定时器的状态、store 的 `pending_resumes` 和新字段都有单元测试；core 集成测试验证手动选账号会置 `account_pinned`、没有待续跑时 `cancel_resume` 不出错。**没测的**：真实的额度用完（没法稳定制造）；真实换号需要两个已登录的 Codex 账号，而按用户要求不做登录，所以也没跑；Claude 的错误解析没有测试；聊天里的额度卡片没有无头测试。

5.1e 已完成（2026-12-04）。和上文不同的地方：

- 新方法 `conversation.handoff`（`Handoff { conversation_id, agent_id, note }`），返回新会话；实现在 `crates/helm-core/src/session/handoff.rs`。
- 回合进行中不能移交（`CONVERSATION_BUSY`），不去中途停掉回合；任务会话拒绝（`INVALID_PARAMS`）。
- 移交文件是 `<helm home>/handoffs/<原会话 id>-<毫秒>.md`。写入用户消息（含图片路径）、Agent 回复、工具调用（标题和状态各一行）、计划；不写思考、权限请求、回合结束和额度消息。新会话沿用原标题和项目，账号是本机账号（「自动」）。
- 界面：聊天头部的「移交」按钮（只对空闲的聊天会话显示），点开后在输入框上方列出已安装的 Agent；输入框里的文字作为备注一起发出，成功后清空并打开新会话。`shortcut:` 没有单独的备注输入框，也没有放进会话菜单（Helm 还没有会话菜单）。
- **测试**：真实 codex-acp 端到端：移交给 codex-acp 后，新会话第一条消息含移交文件路径，文件里有原会话的用户消息，新 Agent 读文件后答出了原会话里要求回复的词。界面的无头测试只验证「移交」能打开、关闭 Agent 列表，没有点下去真正移交。移交给 Claude 没测（按用户要求）。

5.2 已完成（2026-12-04）。做法和取舍：

- **插话**：`initialize` 返回的 `_meta.steering.supported` 记在会话上。新增 `Delivery::Steer`（只加枚举值）：回合进行中，发 `_session/steering { sessionId, prompt, _meta.steering.idleBehavior = "promptRequired" }`（Antumi 的格式）。回 `injected`/`startedNewTurn` 时，这句话作为当前回合里的一条用户消息记下；回 `promptRequired`（回合刚好结束）时，照常开一个新回合；其它结果或请求出错，报错给客户端。不支持插话的智能体，`Steer` 当作「打断并发送」。界面上发送方式卡片里加了「插话」。
- **计划卡**：codex 的计划模式（`collaboration_mode = plan`）在计划写完后发一个权限请求，工具类型是 `switch_mode`，`rawInput.plan` 是计划正文，选项是 `implement_plan` / `revise_plan`。`PermissionItem` 加了 `kind`、`plan` 两个可选字段。权限面板看到 `plan` 时，标题换成「计划已就绪，是否开始执行？」，上面加一块可滚动的 markdown 计划正文；按钮还是智能体给的那两个选项。
- **在旧消息处分叉（回退）**：ACP 不能就地改写会话，所以「回退」做成分叉新会话。客户端在 `initialize` 声明 `session.cursors`；codex 在第 2 个及以后的回合开始时发 `cursor_update`，指向这条用户消息之前的位置。recorder 把回合里第一个可分叉的 cursor 记在这条用户消息上（`ChatContent::UserMessage.fork_cursor`，可选字段）。新方法 `conversation.fork { conversation_id, seq }`：
  - 在第一条用户消息处分叉：不需要智能体，直接建一个空的新会话。
  - 其它位置：让原会话的智能体 `session/fork` 到这个 cursor，拿到新的 ACP 会话 id；然后**停掉原会话的智能体进程**（探测确认：原进程活着时，新会话被它锁住，别的进程 `session/load` 会得到 `thread_active_writer`；`session/close` 也解不开锁，只有进程退出才行）。
  - 新会话复制原会话的智能体、项目、标题、设置、账号和「手动指定」标记，把 seq 之前的聊天记录原样拷过去（`Store::fork_conversation`，一个事务里建会话并拷贝，保留 seq）。
  - 界面：空闲时每条用户消息下面有「重新编辑」，点了就分叉、打开新会话，把原消息的文字放进输入框。
- 验证（真实 codex-acp，`crates/helm-core/tests/session.rs` 第 5、6 步）：让 codex 数数，第一段回复出来后插话「最后加上 banana」，回复里有 banana；再发「Reply with exactly: kiwi」，在这条消息处分叉，问新会话出现过哪些水果，回答里有 banana、没有 kiwi。store 的集成测试覆盖了拷贝范围和拷贝后接着编号。
- 分叉和移交都会先停掉原会话的进程，并等它退出（最多 5 秒），然后才返回新会话。实测不等的话，新会话的第一条消息会卡好几分钟（2026-12-05 真机测试：415 秒和 413 秒）。
- `shortcut:` 只读 cursor 的 id 和是否可分叉，不读 anchor；如果以后智能体在一个回合里报出别的位置，要改成按 anchor 匹配。智能体没给 cursor 的消息（不支持 cursor 的智能体）只能在第一条消息处分叉，其它位置会报错。
- **已知问题清理（2026-12-05）**：
  - agent 回复按 `agent_message_chunk.messageId` 分条：codex 每段消息带自己的 id，id 变了就另起一条，插话前后的两段不再粘在一起。
  - 移交给同一个 agent 时沿用原会话的 `options`（权限模式、推理强度等）；换 agent 不沿用，因为设置 id 是各 agent 自己的。
  - 「新建会话」菜单里可以选项目，默认是当前打开会话所在的项目，没有就用第一个项目，也可以选「无项目」。
  - 输入框的设置按钮加了「协作模式」（codex 的 `collaboration_mode`，Default / Plan），计划卡因此能在界面上用起来。
  - 排队消息存进 `conversation_queues` 表（整条队列一份 JSON），每次改动都写一次；core 重启后会话的队列还在，因为原回合已经没了，恢复后一律处于「等待用户」状态。没有会话时，`chat.queue`/`chat.unqueue` 直接读写库里的队列，`chat.send_queued` 会先启动会话。
  - 未读改成 core 记录：`conversations.unread`，回合结束时置 1；新方法 `conversation.mark_read` 清零（不改 `updated_at`，列表顺序不变）。客户端打开会话且在前台时调用它。
  - 分叉时「不需要智能体」的条件从 `seq == 1` 改成「这条之前没有任何记录」，不再依赖编号。
  - 开发期不兼容旧版本（2026-12-05 起）：`Conversation.account_id` 改成 `Option<AccountId>`；协议里只为读旧数据加的 `#[serde(default)]` 删掉了（`Option` 字段本来缺省就是 `None`，请求里真正可选的参数保留默认值）。
  - 没修：批准权限后 codex 下一个回合卡 6–9 分钟的现象，没能复现，原因未定。
- **没测**：计划卡没有自动化测试（要跑一次真实的计划模式回合，耗时长），只有探测确认了数据格式；插话的「不支持时退化为打断」和 `promptRequired` 分支没有测试；界面的「插话」「重新编辑」按钮没有无头测试。
