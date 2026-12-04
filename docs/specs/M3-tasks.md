# M3 设计：任务与工作台

> 日期：2026-12-04。范围：ROADMAP M3。前置：`M2-session.md`。参考 Antumi 的 `protocol/src/task.ts`、`core/src/task-service.ts`、`core/src/workspace.ts`、`core/src/task-changes.ts`。

## 1. 拆分

| 步 | 内容 | 验证 |
|---|---|---|
| 3.1 | core 任务引擎：`tasks` 表、状态机、开始任务（建 worktree、开会话、发提示词）、提交验收、取消、重开、清理 worktree | 真实 codex-acp 的端到端测试 + git 规则的集成测试 |
| 3.2 | 桌面看板：列、卡片、拖动、新建任务、任务详情 | nsh-testing 无头测试 |
| 3.3 | 检查器：分支改动文件列表（按类型着色）、单文件 diff | 无头测试 |
| 3.4 | 文件面板（编辑 + Markdown 预览）、终端面板（helm-terminal）、Git 面板 | 无头测试 + 虚拟会话截图 |
| 3.5 | 分屏（两列会话）、⌘K 搜索、可自定义快捷键 | 无头测试 |

本文件先详细写 3.1，后面几步动手前再补（3.5 见 §6）。

## 2. 任务模型（3.1）

### 2.1 字段

`tasks` 表，迁移 `0002_m3_tasks.sql`：

| 字段 | 说明 |
|---|---|
| `id` | UUID |
| `project_id` | 所属项目，也是 agent 的工作仓库。`shortcut:` 只支持一个仓库；Antumi 的多仓库任务以后再做 |
| `title`、`body` | 标题、详情（Markdown） |
| `status` | `pending` 未执行、`running` 执行中、`review` 待验收、`done` 已完成、`abandoned` 已取消 |
| `agent_id` | 执行的 agent |
| `depends_on` | JSON 数组，依赖的任务 ID |
| `conversation_id` | 第一次开始时创建的会话（`kind = task`），之前为空 |
| `start_commit` | 建 worktree 时的基准提交，检查器算 diff 用 |
| `created_at`、`updated_at` | 毫秒时间戳 |

- worktree 路径和分支存在会话的 `worktree`、`branch` 字段上（M1 已有）。会话有 `worktree` 时，agent 的工作目录就是它。
- 看板按 `updated_at` 倒序排；不存位置字段（Antumi 也没有）。
- 依赖：只有 `done` 的依赖算完成。新建或修改时检查环，有环返回 `-32602`「任务依赖不能成环」。

### 2.2 状态机

| 操作 | 允许的起点 | 终点 | 说明 |
|---|---|---|---|
| 开始 `task.start` | `pending` | `running` | 检查顺序见下 |
| 手动移动 `task.move` | `pending`、`running`、`review` | `done` | 其他移动一律返回「当前状态不能这样移动」 |
| 提交验收 `task.submit` | `running` | `review` | 会话正在跑回合时拒绝 |
| 取消 `task.cancel` | 除 `done`、`abandoned` 外 | `abandoned` | 会话和 worktree 都保留；正在跑的回合会被中断 |
| 重开 `task.reopen` | `done`、`abandoned` | worktree 还在就回到 `review`，否则回到 `pending` | |
| 删除 `task.delete` | 任意 | — | worktree 留在磁盘上，会话保留 |

开始前按顺序检查，返回 `-32602` 和中文说明：

1. 不是 `pending` → 「只有未执行的任务可以开始」
2. 项目不是 git 仓库 → 「项目不是 git 仓库」
3. 有依赖没完成 → 「依赖的任务还没完成」。`shortcut:` Antumi 这时可以先只读规划，这里先直接拒绝。

回合结束时任务状态**不变**，和 Antumi 一样：进入待验收只能由用户提交。

### 2.3 开始任务做什么

1. 在 `~/.helm/worktrees/<id 前 8 位>/<仓库目录名>` 建 worktree，同名时加 `-2`、`-3`。分支名 `helm/<id 前 8 位>[-<slug>]`，slug 是标题转小写、非 `[a-z0-9]` 换成 `-`、截到 40 个字符；中文标题的 slug 为空，就不加。
2. 基准：`origin/HEAD` 存在就用它，否则用仓库的 `HEAD`。`shortcut:` 不先 `git fetch`（离线也能开始）；需要最新远端时再加。
3. 命令：`git worktree add --no-track -b <分支> <路径> <基准提交>`；分支已存在时 `git worktree add <路径> <分支>`。基准提交记进 `start_commit`。
4. 新建会话：`kind = task`，标题同任务，`worktree`、`branch` 指向上面的结果，agent 用任务的 `agent_id`。
5. 状态改为 `running`，然后发提示词。

提示词按 Antumi：`标题\n\n详情`，然后按模式结尾：

- `plan`（默认）：「请先阅读相关代码，有不清楚的地方先问我，然后给出实现计划；我确认之后再开始修改代码。」
- `direct`：「请先阅读相关代码，按任务要求直接开始实现，不需要另行等待计划确认；操作权限按当前模式处理。做完后运行相关检查和测试，说明结果。」

### 2.4 清理 worktree（`worktree.clean`）

worktree 可能是 agent 工作的唯一副本，所以只有满足下面全部条件才删，并且**从不 force、保留分支**：

1. 任务是 `done` 或 `abandoned`。
2. 会话没有在跑回合。
3. 没有未提交的改动（`git status --porcelain` 为空）。
4. worktree 的 `HEAD` 被分支自己以外的某个引用包含（`git for-each-ref --contains HEAD`），也就是提交已经合进别处。
5. 删除命令：`git -C <主仓库> worktree remove <路径>`，然后删掉空的父目录，并清空会话的 `worktree` 字段（分支名保留）。

不满足时返回 `-32602`，说明是哪一条。`shortcut:` Antumi 的定时自动清理和「会话已归档」条件先不做（还没有归档界面）。

### 2.5 协议

方法：

| 方法 | 参数 | 返回 |
|---|---|---|
| `task.list` | `{project_id?}` | `Vec<Task>` |
| `task.create` | `NewTask {project_id, title, body, agent_id, depends_on}` | `Task` |
| `task.update` | `{id, title?, body?, agent_id?, depends_on?}` | `Task` |
| `task.delete` | `{id}` | `Ack` |
| `task.start` | `{id, mode: plan \\| direct}` | `Task` |
| `task.move` | `{id, status}` | `Task` |
| `task.submit` / `task.cancel` / `task.reopen` | `{id}` | `Task` |
| `worktree.clean` | `{task_id}` | `Task` |

通知：`task.changed`（完整的 `Task`）、`task.deleted`（`{id}`）。

### 2.6 测试

- `crates/helm-core/tests/tasks.rs`：临时 git 仓库，进程内 daemon 和 core，真实 codex-acp。
  1. 依赖成环被拒；依赖没完成时开始被拒。
  2. 以 `direct` 模式开始一个「创建 hello.txt」的任务：任务变成 `running`，worktree 在新分支上，文件出现在 worktree 里、不在主仓库里。
  3. 非法移动（`running → pending`）被拒；提交后变成 `review`。
  4. 清理：没完成时被拒；完成后因为有未提交的改动被拒；提交了但没合并时被拒；合并进主分支后清理成功，目录消失、分支还在。
- git 规则另有不需要 agent 的单元测试（分支名、路径去重）。

## 3. 桌面看板（3.2）

### 3.1 看板页（侧栏「任务」）

- 顶部一行：「新建任务」按钮、「显示已取消」开关。
- 列：未执行、执行中、待验收、已完成；打开开关后再加「已取消」。每列标题是「状态名 · 数量」，列宽 240–400，横向放不下时整页横向滚动。列内按 `updated_at` 倒序。
- 卡片：标题、项目名、agent 名、更新时间，一个操作按钮：
  - 未执行 → 「开始」（计划模式）
  - 执行中 → 「提交验收」
  - 待验收 → 「验收通过」（移到已完成）
  - 已完成、已取消 → 「重开」
  点卡片其余地方进入任务详情。
- `shortcut:` nsh 没有视图之间的拖放，所以不做拖动；Antumi 的拖动本来也只能拖到「已完成」，用按钮代替。

### 3.2 新建任务

点「新建任务」在看板上方展开一块表单：标题、详情、项目（每个项目一个按钮）、agent（只列已安装的）、依赖（同项目的其他任务，点一下选中/取消）。标题为空或没选项目时「创建」按钮不起作用，并在表单里提示。创建成功后表单收起。

### 3.3 任务详情（`Route::Task(id)`）

- 标题、状态、项目、agent、依赖（显示依赖任务的标题和状态）、详情（Markdown）。
- 按状态显示能做的操作：开始（计划）/直接执行、打开对话、提交验收、标记完成、取消、重开、清理 worktree、删除。core 拒绝时把原因显示在页面上。
- 删除后回到看板。

### 3.4 项目

侧栏加「添加项目」按钮，用系统的选文件夹对话框（nsh `pick_paths`），名字取文件夹名。无头测试里没有对话框，所以项目由测试直接通过 core 创建。

### 3.5 同步

app 收到 `task.changed` 时替换或插入任务，收到 `task.deleted` 时移除；连接后先 `task.list` 全量加载一次。

### 3.6 测试

`crates/helm-app/tests/board.rs`：真实 core、daemon 和 codex-acp，临时 git 仓库作为项目。
1. 打开看板，用表单新建任务 A 和依赖 A 的任务 B；空标题创建被拒。
2. 打开 B 的详情，点开始，页面显示「依赖的任务还没完成」。
3. 在看板上点 A 的「开始」，A 移到「执行中」列；打开对话能看到任务提示词。
4. 等回合结束，点「提交验收」→「待验收」，点「验收通过」→「已完成」。
5. 打开 A 的详情，点「清理 worktree」，页面显示未提交改动的原因。
6. 删除 B，回到看板，B 不见了。

## 4. 检查器（3.3）

### 4.1 core

- `task.changes {id}` → `TaskChanges {id, base, files}`；`task.diff {id, path}` → `FileDiff {path, patch, truncated}`。
- 基准：`git merge-base <start_commit> HEAD`（和 Antumi 一样从开始时的提交算起）。任务还没开始时拒绝。
- worktree 还在：在 worktree 里比较基准和工作区，未提交的改动也算；另加 `git ls-files --others --exclude-standard` 列出的未跟踪文件（标 `U`）。
- worktree 已清理：在主仓库里比较基准和保留下来的分支，所以清理后仍能看改动。
- 文件列表来自 `git diff --name-status -z -M` 和 `--numstat -z -M`，按路径排序；二进制文件没有行数。
- 单文件 diff：`git diff -M <基准> [分支] -- [旧路径] 路径`；未跟踪文件用 `git diff --no-index -- /dev/null 路径`。超过 256 KB 时在字符边界截断，`truncated = true`。

### 4.2 右侧面板

- 打开任务详情或任务的对话时，面板显示「改动 · N 个文件」和文件列表；其他页面显示提示语。
- 每行：标记（A/U 绿色 `status-done`，M/R 蓝色 `info`，D 红色 `destructive`，和 Antumi 一致）、路径、`+增 −删`。
- 点一行在下方用 nsh `DiffView`（上下排列）显示 diff。
- 面板打开、换任务、任务状态变化时自动刷新；也有「刷新」按钮。`shortcut:` agent 回合中改文件不会自动刷新，要点刷新；以后可在回合结束时刷新。
- `shortcut:` 不显示提交列表（Antumi 显示最近 50 个提交）。

### 4.3 测试

- `crates/helm-core/tests/tasks.rs`：未提交时列出 `M README.md` 和 `U hello.txt`、行数和两种 diff；超大文件被截断；提交后变成 `A`；清理 worktree 后从分支仍能读出改动。
- `crates/helm-app/tests/board.rs`：往任务 A 的 worktree 写文件后，面板列出 2 个文件和行数，点开 diff 能看到内容；打开 A 的对话时面板同样显示；清理被拒并显示「未提交的改动」。
- 解析 `name-status`/`numstat` 有单元测试。

## 5. 工作台面板（3.4）

右侧面板分四个标签：改动（3.3）、文件、终端、Git。后三个都作用在同一个「工作目录」：

- 打开任务详情或任务的对话：任务的 worktree 还在就用它，否则用项目目录。
- 打开属于项目的普通对话：项目目录。
- 其他页面：没有工作目录，面板显示提示。

core 的相关方法都带 `WorkDir {task_id?, project_id?}`，由 core 解析成目录，客户端不传路径，避免越界。

### 5.1 终端（3.4a）

- core：`terminal.open {dir, cols, rows}` 在 daemon 里用 PTY 启动用户的 `$SHELL`（没有就 `/bin/sh`），`TERM=xterm-256color`，返回 `terminal_id`；`terminal.write`、`terminal.resize`、`terminal.close`（结束进程并释放）。输出通过 `terminal.output {terminal_id, data}` 通知所有客户端，退出时 `terminal.exit {terminal_id, code}`。
- app：nsh `Terminal` 视图，Linux 上用 helm-terminal 的 libghostty 模拟器。每个工作目录同时只有一个终端；切换标签时视图会卸载，所以 app 把输出保存在内存（最多 512 KB），重新挂载、第一次得到尺寸时回放，然后再接实时输出。
- `shortcut:` core 重启后不会重新接上之前的终端（进程仍留在 daemon 里，直到 daemon 退出）；关闭 app 不会自动关闭终端，要点「关闭终端」。

### 5.2 文件（3.4b）

- core：`fs.list {dir}`（复用 `ProjectFiles`，git 仓库用 `git ls-files` 加未跟踪文件）、`fs.read {dir, path}`（最多 1 MB，非 UTF-8 拒绝）、`fs.write {dir, path, text}`。路径必须是相对路径，规范化后仍在目录内，否则拒绝。
- app：文件列表（可筛选）；点文件用 nsh `Editor` 打开，按扩展名高亮；「保存」写回；`.md` 文件可切到 Markdown 预览。

### 5.3 Git（3.4c）

- core：`git.status {dir}` 返回当前分支、相对上游的 ahead/behind、改动文件（复用 3.3 的解析）；`git.commit {dir, message}` 先 `git add -A` 再提交（提交信息为空拒绝）。
- app：分支名、改动列表、提交信息输入框和「提交」按钮。
- `shortcut:` 不做 push、pull、切分支、合并；需要时在终端里做。

## 6. 分屏、⌘K 搜索、快捷键（3.5）

> 2026-12-04 决定：快捷键只做固定的默认按键，不做自定义（优先级低，以后需要再加）。

参考 Antumi 的 `conversation-split.ts`、`search-palette.ts`、`shared/keyboard-shortcuts.ts`、`panel-shortcuts.ts`、`KeyboardShortcutSettings.tsx`。纯 app 改动，core 和协议不变。

### 6.1 先拆出 `ChatPane`

现在聊天相关的状态（`chat`、`config`、`queue`、`images`、`mentions`、`send_card`、`picker`、`draft`、`notice`）都直接放在 `Workspace` 上，只够一个会话用。改成：

- `ChatPane`（`Copy`，全是 signal）：`conversation: Signal<Option<ConversationId>>` 加上面这些字段，再持有 `Workspace`。`chat.rs`、`sending.rs`、`images.rs`、`mentions.rs`、`settings.rs` 里的聊天方法从 `impl Workspace` 挪到 `impl ChatPane`，方法签名基本不变。
- `Workspace` 持有两个固定的 pane：`panes: [ChatPane; 2]`，加 `split: Signal<Option<[ConversationId; 2]>>` 和 `focused: Signal<usize>`。不分屏时只用 `panes[0]`。
- core 推来的 `chat.item`、队列、配置等通知，按会话 id 发给正在显示它的 pane（可能两个都不是）。
- 只是挪代码、不改行为，先跑通现有测试再加分屏。

### 6.2 分屏

规则照搬 `conversation-split.ts`，写成纯函数（`split.rs`），有单元测试：

- 只有普通会话（`kind = chat`）能分屏；任务会话不行。
- **选会话**：选的是两列之一，就聚焦它；选别的会话，替换当前聚焦的那一列（像编辑器的标签页）；离开会话页（看板、任务等），分屏收起。
- **在旁边打开**：只有一列时放到右边；已有两列时替换另一列。入口是侧栏会话行悬停出现的「在旁边打开」按钮。Antumi 还支持 Ctrl+点击和右键菜单，nsh 拿不到点击的修饰键，右键在测试里也模拟不了，所以先不做。
- **关闭一列**：剩下的那列回到单列。
- **Ctrl+\\**：在会话页切换分屏。没有分屏时，恢复上次的两列（另一列还在的话），否则把最近更新的另一个普通会话放在右边；已经分屏就收起，留下聚焦的那列。上次的两列只记在内存里。
- **Ctrl+1 / Ctrl+2**：聚焦左列 / 右列，焦点进到那列的输入框。
- 布局：两列等宽，中间用 nsh `h_resizable` 可拖动。每列有自己的页头（带关闭按钮）、聊天流和输入框；聚焦的列页头用强调色细线标出。右侧面板跟着聚焦的列走。

### 6.3 ⌘K 搜索

- Ctrl+K 打开居中弹窗，里面是 nsh-base 的 `Command`，设成 `filterable(false)`，排序由我们自己做。
- 分类标签：全部 / 会话 / 任务 / 文件。「全部」每类最多 5 条，单选一类最多 50 条。
- 打分照搬 `matchScore`：任何一个词不包含就是 0 分；整个查询是开头 3 分；某个词的开头 2 分；只是包含 1 分。项目名匹配减 0.5。任务的短 id 完全匹配算 3 分。分类按各自最高分排序，回车打开最可能的那个。
- 没输入时显示最近 8 条：普通会话和未完成的任务，按更新时间排序。
- 文件：当前工作目录（同 §5，复用 `fs.list`）里的文件，选中后在右侧面板的「文件」标签打开。没有工作目录就不显示这一类。
- `shortcut:` 不搜聊天内容。Antumi 靠 core 的全文索引，Helm 没有，以后加 FTS 时再补。智能体一类留到 M5 有「我的智能体」时再加。

### 6.4 快捷键

动作表（Linux 上 `mod` 是 Ctrl，默认值照搬 Antumi）：

| 动作 | 默认 |
|---|---|
| 搜索 | `mod+k` |
| 新建任务 | `mod+n` |
| 切换侧栏 | `mod+b` |
| 切换分屏 | `mod+\` |
| 聚焦左列 / 右列 | `mod+1` / `mod+2` |
| 文件面板 | `mod+e` |
| 终端面板 | ``mod+` `` |
| Git 面板 | `mod+g` |

- 绑定用 nsh 的 `on_key`（`KeyScope::App`），app 启动时在根组件里绑定一次。
- 面板三个键：右侧面板没开或不在那个标签，就打开到那个标签；已经在那个标签上，就关闭。
- 有弹窗（新建任务、⌘K）时不响应应用快捷键，和 Antumi 一样。
- 侧栏、⌘K 弹窗、分屏按钮的提示文字里带上按键（如「搜索 · Ctrl+K」），按键显示用 nsh 的 `Shortcut::label`。
- `shortcut:` 不能自定义按键。以后要做时：设置页 + nsh `storage` 保存 + `on_key_down` 加 `capture_keys(All)` 录制（录制时暂停应用快捷键），和 Antumi 一样。

### 6.5 测试

- `split.rs`：选择、在旁边打开、关闭、恢复的规则单元测试（纯函数，不需要引擎）。
- 搜索打分：`matchScore` 和分区排序的单元测试。
- 无头测试（真实 core，会话不需要真的跑 Agent）：
  - Ctrl+K 打开搜索，输入后回车打开会话；切到「任务」分类打开任务。
  - 「在旁边打开」出现两列；Ctrl+2 聚焦右列，在右列发消息时只有右列的输入框清空；关闭一列回到单列；Ctrl+\\ 恢复。
  - 快捷键：Ctrl+B 收起侧栏、Ctrl+E / Ctrl+G 打开和关闭右侧面板的标签、Ctrl+N 打开新建任务；新建任务弹窗打开时 Ctrl+K 不生效。
- 收尾：虚拟会话里截图对比 Antumi 的分屏和搜索弹窗。

### 6.6 顺序

1. 拆 `ChatPane`（行为不变，现有测试全过）。
2. 快捷键（固定默认按键）。
3. ⌘K 搜索。
4. 分屏。
