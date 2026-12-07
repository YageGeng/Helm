# M5 设计：完整设置页

> 日期：2026-12-07。范围：ROADMAP M5「完整设置页」，**不含**模型服务商和 CC Switch 导入（用户决定先不做）。
>
> 参考 Antumi 的以下文件（`packages/desktop/src/renderer/src/components/`）：`SettingsPage.tsx`（分区注册、搜索）、`AppearanceSettings.tsx`、`InstalledAgentsSettings.tsx`、`McpSettingsSection.tsx`、`AutoArchiveSettings.tsx`、`ArchivedConversationSettings.tsx`、`WorktreeRootSettings.tsx`、`WorktreeCleanSettings.tsx`、`TitleNamingSettings.tsx`；core 的 `user-mcp-launch.ts`、`mcp-read-only-filter.ts`、`antumi-mcp-server.ts`（`userMcpServer`）。

## 1. 现状

- 设置页（`crates/helm-app/src/accounts.rs` 的 `settings_page`）只有「账号」一块。
- 外观（深 / 浅 / 跟随系统）、配色、语言在状态栏切换，**都不保存**，重启后回到默认。
- 会话表有 `archived_at` 列，侧栏也只列没归档的会话，但没有任何「归档」的方法和入口。
- worktree 固定放在 `~/.helm/worktrees`，只有任务完成或取消后手动清理。
- 开会话时 `mcpServers` 里只有 Helm 自己的 `helm-mcp`。
- 新建会话菜单列出所有已知 agent，装没装由 `AgentInfo.available` 判断，没有版本信息，也不能停用某个 agent。

## 2. 范围

Antumi 的 18 个分区里，这次做下面 5 个，其余不做：

| 分区 | 内容 |
|---|---|
| 通用 | 语言、外观、配色、新建会话默认用哪个 agent。状态栏的开关保留，和这里同步 |
| 账号 | 现有内容原样搬进来 |
| 会话 | 自动起标题开关、自动归档（N 天没有新消息）、已归档会话列表（恢复、删除）、worktree 存放目录、worktree 自动清理 |
| 已安装的 agent | 每个 agent 的命令、是否找到、版本；启用 / 停用（停用的不出现在新建菜单和档案里）；没装时显示安装命令，可复制 |
| MCP 服务器 | 用户自己的 MCP 服务器：增删改、启用、共享给哪些 agent、测试连接；开会话时注入；智能体档案可以选 |

**不做**（`shortcut:`，并写明以后怎么补）：

| 不做 | 原因 / 以后怎么补 |
|---|---|
| 模型服务商、CC Switch 导入 | 用户决定先不做 |
| 在 app 里安装 / 升级 / 回滚 agent | 要跑 npm 等外部命令，失败情况多。先只显示安装命令让用户自己跑 |
| 从 Claude / Codex / Cursor 的配置导入 MCP 服务器 | 要读各家配置文件；Claude 的配置和凭据放在一起，不碰。以后按 agent 加解析即可 |
| 技能、聊天命令、快捷键自定义 | Helm 没有技能库和聊天命令；快捷键在 M3 已决定不做 |
| 代理、调试、知识库、浏览器、后端位置、手机、插件、来源、会话导入、关于 / 更新 | 属于 M4 / M6 或还没有对应功能 |
| 设置项搜索 | 分区只有 5 个，一眼能看完。分区多了再加 |

## 3. 设计

### 3.1 存储

按 ROADMAP §3.2：不需要查询的配置不进 SQLite。

- **`~/.helm/config.json`**：由 core 读写，app 不直接碰。内容是 `Settings` 结构（见下），缺省值都在代码里，缺的分区和字段都取缺省值。用 JSON 而不是 TOML，是因为 serde_json 已经在用，不用加新依赖。
- **`~/.helm/secrets.json`**（权限 0600）：只放 MCP 服务器的环境变量值和请求头值。客户端永远拿不到原值，只看到「已设置」；编辑时留空表示不改。
- 写文件先写临时文件再 `rename`，避免写一半时崩溃把文件弄坏。文件内容不合法时，启动照常进行（用缺省值），在日志和设置页里报错，**不覆盖**原文件。

```text
Settings {
  general:  { language, appearance, palette, default_agent: Option<String> }
  chat:     { auto_title: bool, auto_archive_days: Option<u32> }   // None = 不自动归档
  worktree: { root: Option<PathBuf>, auto_clean: bool }            // None = ~/.helm/worktrees
  agents:   { disabled: Vec<String> }
  mcp:      Vec<McpServer>
}
McpServer { id, name, transport: Stdio{command, args, cwd} | Http{url},
            env_keys: Vec<String>, header_keys: Vec<String>,  // 值在 secrets.json
            enabled: bool, agents: Vec<String> }              // 空 = 所有 agent
```

### 3.2 方法和事件

- `settings.get` → `Settings`（密钥只给出键名）；`settings.set`：传入一个分区的完整新值，校验后保存，返回新的 `Settings`；事件 `settings.changed`。
- `mcp.save`（新建或修改一个服务器，可带密钥值）、`mcp.delete`、`mcp.test`（按配置启动或连接，列出工具，10 秒超时，返回工具名或错误）。
- `conversation.archive` / `conversation.unarchive`，`conversation.list_archived`。
- `agent.list` 的 `AgentInfo` 加 `command`、`version: Option<String>`、`enabled`（只新增字段）。

### 3.3 各分区的规则

- **语言、外观、配色**：app 启动时从 `settings.get` 读取并应用；状态栏切换时调 `settings.set`。
- **默认 agent**：新建会话菜单把它放第一位；它被停用或没装时退回第一个可用的。
- **自动起标题**：关掉后，新会话不再用第一条消息命名。
- **自动归档**：core 每小时检查一次，最后一条消息早于 N 天、且不忙的会话归档。有任务的会话不自动归档。
- **已归档的会话**：按归档时间倒序，可以恢复或删除（删除要确认）。
- **worktree 目录**：只影响以后新建的 worktree；目录必须是绝对路径，不存在就创建，不能在任何项目目录里面。
- **worktree 自动清理**：任务完成或取消后，满足 M3 的安全条件（没有未提交改动、提交已合并）就自动清理，不满足就保留，和手动清理一样。
- **已安装的 agent**：版本用 agent 命令的 `--version` 读取（5 秒超时，读不到就显示「未知」）。不能停用所有 agent。
- **MCP 服务器**：
  - 名字在已有服务器中唯一，只能用字母、数字、`-`、`_`（会成为 agent 里工具名的一部分）；不能叫 `helm`。
  - stdio：命令必填；http：只接受 `http` / `https`，URL 里不能带账号密码。
  - 开会话时，把启用的、共享给这个 agent 的服务器加进 `mcpServers`，排在 `helm-mcp` 后面。和 Antumi 一样，交给 agent 的**不是服务器本身**，而是 Helm 的启动器：`helm mcp --run <名字>`。启动器自己从 `config.json` 和 `secrets.json` 读出服务器和密钥，stdio 服务器由它启动并转发消息，http 服务器由它连接并转发。所以密钥不会出现在 agent 的配置、命令行、ACP 请求和 Helm 的日志里。
  - 只读会话（委派、团队成员、群聊发言人、只读档案）也带上用户的 MCP 服务器，但启动器加 `--read-only`，和 Antumi 的 `ReadOnlyToolFilter` 一样过滤：
    - `tools/list` 的回复只保留服务器标了 `annotations.readOnlyHint: true` 的工具；没有标注的工具按「会改东西」处理；
    - 调用其他工具时，启动器直接回一个错误，请求不会到达服务器。
  - 智能体档案加 `mcp_servers: Vec<id>`；档案开的会话只带档案选中的那些（空 = 跟随设置）。

## 4. 分步

| 步 | 内容 | 测试 |
|---|---|---|
| 6a | 设置存储、`settings.get/set/changed`；设置页改成左侧分区导航；「通用」「账号」两个分区；外观、配色、语言保存 | core 测试：缺省值、保存后重读、文件损坏时不覆盖；KWin 截图：改语言和配色后重启 app 仍保留 |
| 6b | 会话归档（侧栏右键 / 菜单里的「归档」、设置里的列表）、自动归档、自动起标题开关、worktree 目录和自动清理 | core 测试：自动归档的条件（忙的、有任务的不归档）、worktree 目录校验、自动清理只在安全条件满足时进行；KWin 截图 |
| 6c | 已安装的 agent：版本、启用 / 停用、安装命令 | core 测试：停用的 agent 不在可用列表里、不能全部停用；KWin 截图 |
| 6d | MCP 服务器：增删改、密钥文件、测试连接、`helm mcp --run` 启动器和只读过滤、开会话注入、档案选择 | core 测试：名字和 URL 校验、密钥不出现在 `settings.get` 和日志里、注入规则；只读过滤的单元测试（列表只剩只读工具、调用其他工具直接被拒）；**真实 codex**：配置一个真实的 MCP 服务器，让 codex 调用它的工具；KWin 截图 |

每步做完：clippy（`-Dwarnings`）、`cargo fmt`、`cargo test --workspace`、检查有没有残留进程；带窗口的测试只在隔离的虚拟 KWin 里跑。只用 codex 测试，不碰任何凭证、不测登录。

## 5. 已定（2026-12-06）

1. 会话归档放进 6b：侧栏的「归档」入口、设置里的已归档列表、自动归档。
2. 6d 的真实测试用官方参考实现 `npx -y @modelcontextprotocol/server-everything`（不需要任何密钥），让 codex 调用它的 `echo` 工具；只读会话再验证一次，确认非只读工具被过滤掉。
3. 只读会话照 Antumi 的做法处理：带上用户的 MCP 服务器，但只能用服务器标为只读的工具（§3.3）。

## 6. 进度

- **6a 完成（2026-12-06）**：
  - 协议 `settings.rs`：`Settings{general}`、`GeneralSettings{language, palette, appearance, default_agent}`、`SettingsState{settings, problem}`；方法 `settings.get` / `settings.set`（给出的分区整段替换），事件 `settings.changed`。
  - core `settings.rs`：启动时读 `~/.helm/config.json`；没有文件用缺省值；读不了或解析失败也用缺省值，把原因放进 `problem`，此时 `settings.set` 一律拒绝，原文件不动。保存前检查（界面选项非空且不超过 64 字节、默认 agent 必须是 Helm 认识的），写临时文件再 rename，然后广播。
  - app `preferences.rs`：`UiChoice` trait 给语言、配色、外观提供存盘用的名字；连上 core 后先读设置并应用；状态栏的三个切换和设置页的选项都会保存。设置页改成左侧分区：「通用」（语言、外观、配色、默认 Agent）和「账号」（原来的内容）。
  - 默认 agent：新建会话菜单里排第一；新建任务、档案、团队、群聊、定时的表单先选中它（没选或没安装时取第一个已安装的）。
  - 测试：core `settings_are_kept_and_a_broken_file_is_left_alone`（缺省值、错误值被拒、重启后读回、坏文件不覆盖）；app 的单元测试检查每个选项的名字都能读回；账号的窗口测试改成先点「账号」分区。KWin 截图 120–123：通用分区；改成英文 + Nord + 深色 + 默认 Codex；账号分区；重启 app 后设置仍在。
- **6b 完成（2026-12-06）**：
  - 协议：`Settings` 加 `chat{auto_title, auto_archive_days}`、`worktree{root, auto_clean}`，`SetSettings` 同步加两个可选分区；新方法 `conversation.archive` / `unarchive` / `list_archived` / `delete`（只能删已归档的；agent 忙时归档和删除都拒绝）。
  - store：`set_conversation_archived`、`list_archived_conversations`、`delete_conversation`、`archive_stale_conversations`（一条 `UPDATE … RETURNING`：只归档空闲或失败、没置顶、不是任务会话、没有任务指向、最后一条消息早于截止时间的会话）。
  - core：新 `conversations.rs`（`Conversations`）负责归档操作；自动归档在启动时、每小时、以及每次设置变化后各跑一次。设置校验：天数 1–3650；worktree 目录必须是绝对路径、不在任何项目里，不存在就创建。自动起标题关掉后，第一条消息不再给会话命名。新任务的 worktree 放到设置的目录；任务标记完成或取消后，开了自动清理就按 `worktree.clean` 的规则清理，不满足条件就保留。`Sessions` 改用 typed-builder。
  - app：设置页加「会话」分区（自动起标题、自动归档天数、worktree 目录、自动清理、已归档列表：恢复 / 删除要确认）；侧栏会话行悬停时多一个「归档」按钮（agent 忙时不显示）；归档的会话从侧栏移走，恢复后回来。
  - 测试：store `only_quiet_idle_chats_are_archived_and_archived_ones_can_go`；core `conversation_rules_and_worktree_folders_are_checked`；recorder 单元测试 `a_first_message_names_the_chat_only_with_auto_titles_on`；真实 codex 的任务测试加了第 5 步：自定义目录 + 完成后自动清理。KWin 截图 124–130。
  - `shortcut:` 侧栏只有悬停按钮，没有右键菜单（app 还没有右键菜单组件，以后有了再加）；删除会话不删它的 worktree 和分支。
