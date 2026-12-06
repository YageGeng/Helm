# M5 设计：总览、用量统计、定时

> 日期：2026-12-05。范围：ROADMAP M5 第二块「定时与预约、总览页（数字格 + 分类卡片）、用量统计」。参考 Antumi 的 `desktop/src/renderer/src/overview.ts`、`components/OverviewView.tsx`、`DashboardPanel.tsx`、`core/src/schedule-service.ts`、`core/src/routine-service.ts`、`protocol/src/routine.ts`、`core/src/usage-analytics.ts`。

## 1. 范围

做：

- **用量统计**：只统计 Helm 自己记下的回合（`usage` 表），按天、按 agent + 模型、按账号汇总。
- **总览页**：两个标签，「现在」（数字格 + 分类卡片）和「统计」（上面的用量统计）。
- **定时**：
  - 周期任务：每天、工作日、每周几、每隔 N 小时，或只手动运行。每次运行开一个新会话。
  - 一次性预约：到点开一个新会话，或给已有会话发一条消息。
- 聊天输入框加「预约发送」：选一个时间，到点把这条消息发出去。

不做（`shortcut:`，写明以后怎么补）：

| 不做 | 原因 / 以后怎么补 |
|---|---|
| 扫描 agent 本地日志统计用量（Antumi 读 `~/.codex/sessions` 等） | Helm 之外用的 token 不计入。真要统计时，在 `helm-agents` 里按 agent 加读日志的方法，再写进 `usage` 表 |
| 没有价格表，不估算费用 | 只显示 agent 自己报的费用：claude 有，codex 显示「—」 |
| 「额度恢复时运行」「额度预热」 | 额度用完时，现有的自动换号和到点续跑已经覆盖了主要场景 |
| 预约开始一个任务（task） | 任务有自己的状态机，预约可以放到看板那边以后再做 |
| 「自动选 agent」、模板库 | 先让用户自己选 agent；模板以后作为编辑器里的预设加 |
| 电脑睡眠时保持唤醒 | 睡眠期间错过的运行，醒来后补跑一次（§4.3） |
| 按项目统计用量 | `usage` 表没有项目列；需要时按 `conversation_id` 关联 `conversations` 即可 |

## 2. 用量统计

### 2.1 查询

新方法 `usage.summary`：

```text
UsageQuery   { days: u32 (1..=90), agent_id: Option<String> }
UsageSummary {
  totals: UsageTotals,
  days:     Vec<DayUsage>,        // 每天一行，最近 days 天，没用量的天也给 0
  models:   Vec<ModelUsage>,      // agent_id + model，按 token 从多到少
  accounts: Vec<AccountUsage>,    // agent_id + account_id（None 是默认登录）
}
UsageTotals  { turns, input_tokens, output_tokens, cached_tokens, cost_micros: Option<i64>, priced_turns }
```

- 「天」按 core 所在机器的本地时区划分，直接在 SQLite 里算：`date(at / 1000, 'unixepoch', 'localtime')`。
- `cost_micros` 只加报了费用的回合，`priced_turns` 说明其中多少回合有价钱。界面上写「N 个回合有费用数据」，不假装是全部。
- 每次查询现算，不缓存。单用户的数据量下，一次查询是毫秒级。
- 每个回合结束时 core 发 `UsageChanged`（不带数据），打开着的统计页收到后重新查询。

### 2.2 界面（总览 →「统计」）

- 工具栏：范围选 7 / 30 / 90 天（分段按钮），agent 选「全部」或某个 agent。
- 三个数字卡：总 token（下面写回合数）、费用（下面写「N/M 个回合有费用数据」，没有就写「—」）、缓存命中率（缓存 token ÷ 输入 token）。
- 柱状图：每天的 token，输入和输出分两段堆叠。用普通 view 画（每天一列，按最多的那天缩放），没用 nsh 的 `plot` 画布：一张柱状图用不上它的坐标轴和动画。
- 两张表：
  - 按模型：模型、agent、回合数、token、费用；
  - 按账号：账号名（默认登录写「默认」）、agent、回合数、token。

## 3. 总览「现在」

全部在客户端，用已经在内存里的会话、任务、定时算出来；数据一变就重算，另外每分钟刷新一次相对时间。core 不需要新接口。

| 数字格 | 怎么算 | 下面那行 |
|---|---|---|
| 等我处理 | 状态是「等你确认」或「失败」的会话数，加上最近一次运行失败、且还没看过的定时数 | 「N 个等确认 · N 个失败」或「没有要处理的」 |
| 运行中 | 状态是运行中的会话数 | 运行中的会话标题，或「没有运行中的」 |
| 接下来 | 未来 24 小时内要运行的定时数 | 「下一个 HH:MM」或「没有安排」 |
| 未读 | `unread` 的会话数 | 「最新 N 分钟前」或「全部已读」 |

- 点数字格：只显示对应的卡片；再点一次恢复全部。
- 卡片分左右两栏。左栏是要你处理的（「需要我」「未读」），右栏是要你关注的（「进行中」「接下来」）。
- 每一行点了就打开对应的会话、任务或定时页。
- 「未读」卡片有「全部标为已读」，调用现有的 `conversation.mark_read`。
- 侧栏「总览」旁边显示「等我处理」的数字。

## 4. 定时

### 4.1 数据

迁移 `0007_m5_schedules.sql`：

```sql
CREATE TABLE schedules (
    id TEXT PRIMARY KEY,
    title TEXT NOT NULL,
    -- 何时运行，JSON：见下
    spec TEXT NOT NULL,
    -- 运行做什么，JSON：见下
    target TEXT NOT NULL,
    enabled INTEGER NOT NULL DEFAULT 1,
    -- 下次运行时间（Unix 毫秒）；NULL：已暂停、只手动、或一次性已经跑过
    next_run_at INTEGER,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);
CREATE INDEX schedules_due ON schedules (next_run_at) WHERE next_run_at IS NOT NULL;

CREATE TABLE schedule_runs (
    id TEXT PRIMARY KEY,
    schedule_id TEXT NOT NULL REFERENCES schedules (id) ON DELETE CASCADE,
    -- 这次运行本该在什么时间（补跑时早于 started_at）
    due_at INTEGER NOT NULL,
    started_at INTEGER NOT NULL,
    -- started / failed / skipped
    status TEXT NOT NULL,
    conversation_id TEXT REFERENCES conversations (id) ON DELETE SET NULL,
    error TEXT,
    seen INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX schedule_runs_by_schedule ON schedule_runs (schedule_id, started_at);
```

协议类型（`helm_protocol::schedule`，和下次时间的计算放在一起）：

```text
ScheduleSpec =
  | Once     { at: i64 }                       // Unix 毫秒
  | Daily    { time: "HH:MM" }
  | Weekdays { time }                          // 周一到周五
  | Weekly   { days: Vec<Weekday>, time }      // 至少一天
  | Hourly   { every: 1|2|3|4|6|8|12 }         // 从本地零点对齐
  | Manual                                     // 只在「立即运行」时跑
ScheduleTarget =
  | NewChat  { agent_id, project_id: Option<ProjectId>, text, options: JSON }
  | Message  { conversation_id, text }         // 只能配 Once
Schedule { id, title, spec, target, enabled, next_run_at, last_run: Option<ScheduleRun>, created_at, updated_at }
ScheduleRun { id, schedule_id, due_at, started_at, status, conversation_id, error, seen }
```

- 周期任务的时间是 core 本地时区的「墙上时间」。用 `jiff` 算下一次：它能读系统时区，并处理夏令时（新加依赖，放进根 `Cargo.toml` 的 `[workspace.dependencies]`）。
  - 遇到夏令时跳过的时刻，往后顺延；
  - 遇到重复的时刻，只跑一次。
- core 启动时，重算周期任务的 `next_run_at`，以防时区或系统时间改过。只重算还没到期的；已经到期的保持不动，按 §4.3 补跑一次。

### 4.2 方法与通知

| 方法 | 作用 |
|---|---|
| `schedule.list` → `Vec<Schedule>` | 全部定时，带最近一次运行 |
| `schedule.create { title, spec, target }` → `Schedule` | 校验：`Message` 只能配 `Once`；`Once` 的时间不能早于现在减 1 分钟；`Weekly` 至少一天；agent 和项目必须存在 |
| `schedule.update { id, title?, spec?, target?, enabled? }` → `Schedule` | 改了 `spec` 或重新启用，就从现在起重算下次时间；暂停则把 `next_run_at` 设为 NULL |
| `schedule.delete { id }` → `Ack` | |
| `schedule.run_now { id }` → `ScheduleRun` | 不管时间，立刻跑一次；不改 `next_run_at` |
| `schedule.runs { id, before: Option<i64>, limit }` → `Vec<ScheduleRun>` | 运行历史，从新到旧分页 |
| `schedule.mark_seen { id }` → `Ack` | 把这个定时的运行都标为已看 |

通知 `ScheduleChanged(Schedule)`、`ScheduleRemoved { id }`。每次运行之后，也发一条带 `last_run` 的 `ScheduleChanged`。

### 4.3 调度

core 里一个后台任务，运行在 `Sessions` 旁边的 `Scheduler` 结构上：

1. 一直循环：等到最早的 `next_run_at` 为止，但最多等 60 秒；增删改定时会提前把它叫醒（`tokio::sync::Notify`）。每轮都用墙上时间重新判断哪些到期。电脑睡眠时单调时钟不走，所以不能一次睡到底。
2. 对每个 `next_run_at <= now` 的定时：
   - 先算下一次时间并写回。周期任务从 `now` 往后算，所以睡眠或关机期间错过的多次运行**只补跑一次**；`due_at` 记原来那次的时间。一次性预约设为 NULL。
   - 然后执行（§4.4），并写一条 `schedule_runs`。
   - 写回在执行之前，所以运行中途崩溃也不会重复跑。代价是那一次可能丢失；在历史里看到的是没有那一条。
3. 一次性预约过期多久都照样跑（醒来或启动后的第一轮）。

### 4.4 一次运行做什么

- `NewChat`：
  - 上一次运行开出的会话还在运行中：这次记为 `skipped`，原因写「上次还没结束」。
  - 否则：建一个新会话，带上 agent、项目和 `options`，标题用定时的标题；再用现有的 `chat.send` 发出 `text`。状态记 `started`。
  - 会话后面怎么样（结束、等确认、失败），都在会话自己的状态和未读里体现，不另记结果。
- `Message`：用 `chat.send` 发出，`delivery = AfterTurn`。会话正在跑的话就进队列，队列已经能跨重启保存，不需要另写重试。会话已经不在了：记为 `failed`。
- 任何错误（agent 未安装、启动失败等）都记为 `failed` 并写明原因。这一次不重试，下次照常运行。
- 运行结果是 `failed` 时，客户端发一条系统通知。

## 5. 界面

### 5.1 定时页（侧栏「定时」）

- 页头：「新建定时」按钮。
- 列表分两组：「周期」和「预约」。每行显示：
  - 标题、状态（已启用 / 已暂停 / 只手动）；
  - 一行说明：「每天 09:00 · Codex · shop · 下次 明天 09:00」；
  - 最近一次运行失败、且还没看过时，显示原因；
  - 右边依次是：启用开关、「立即运行」、编辑、删除。
- 点一行展开运行历史（最近 20 条：时间、状态、打开对应会话）。展开即调用 `schedule.mark_seen`。
- 编辑弹窗：
  - 标题（可空，空就用指令的第一行）；
  - 指令（多行）；
  - agent、项目（沿用新建会话菜单里的选择方式）；
  - 何时：分段选择「每天 / 工作日 / 每周 / 每隔 N 小时 / 只手动 / 一次」，下面对应时间输入、星期选择、间隔选择或日期时间；
  - 底部实时显示「下次运行：…」。下次时间由客户端用同一份计算函数算出：函数放在 `helm-protocol`，两边共用。

### 5.2 预约发送

- 发送方式卡片里加一项「预约发送…」，打开一个小弹窗：日期、时间，以及预设「1 小时后」「今晚 22:00」「明早 09:00」。
- 确认后创建 `Once + Message` 定时，标题是消息的第一行；输入框清空。
- 这条会话上面显示「已预约 1 条 · 明天 09:00」，点了跳到定时页。

## 6. 分步

| 步 | 内容 | 验证 |
|---|---|---|
| 5.3a ✅ | `usage.summary`、`UsageChanged`；总览页加两个标签，「统计」标签完整做完 | store 集成测试：按天（本地时区）、按模型、按账号汇总，以及缺天补 0、费用部分缺失；界面无头测试：切范围和 agent |
| 5.3b ✅ | 总览「现在」：数字格、四张卡片、点格过滤、全部标为已读、侧栏徽标 | 界面无头测试，数据来自造好的会话 |
| 5.3c ✅ | 定时的数据、方法、调度循环；`jiff` 算时间 | 单元测试：每种 spec 的下次时间，包括周末、跨月、夏令时（用固定时区）、补跑只一次；core 集成测试：`Manual` + `run_now` 开出新会话、`Message` 进队列、上次没结束时 `skipped`；**真实 codex**：一次性预约 3 秒后给会话发消息，回合正常结束 |
| 5.3d ✅ | 定时页、编辑弹窗、预约发送、总览「接下来」接入定时 | 界面无头测试；虚拟 KWin 里真实 codex 跑一次「预约发送」 |

每步做完：clippy（`-Dwarnings`）、`cargo fmt`、`cargo test --workspace`、检查有没有残留进程；带窗口的测试只在隔离的虚拟 KWin 里跑。只用 codex 测试，不碰任何凭证、不测登录。

## 7. 进度

5.3a 已完成（2026-12-05）：

- `Store::usage_summary`：四条查询共用同一个范围（`UsageRange` 绑定「往前几天」和 agent）。按天的那条用递归 CTE 生成每一天，再 LEFT JOIN，所以没用量的天是 0。
- 每个回合记下用量后，core 发 `usage.changed`（带会话 id）；统计标签显示时收到就重新查询。
- 界面：总览页头部有「现在 / 统计」切换，「现在」先留空（5.3b）。表格的行按 agent+模型 或 agent+账号做 key，行里的数字是响应式读的，同一行的数据变了也会更新。
- 验证：
  - store 集成测试：本地时区按天汇总、空的天补 0、费用只算报了的回合、按 agent 筛选、1 天的范围；
  - 界面无头测试：数字、费用、缓存命中、表格行、7/30 天的柱子数、按 agent 筛选再切回全部；
  - 虚拟 KWin 里真实 codex：停在统计标签上，另一个会话的回合结束后，数字卡和两张表都自动从 3 个回合变成 4 个。

5.3b 已完成（2026-12-05）：

- `overview/now.rs`：`Section`（等我处理 / 运行中 / 接下来 / 未读）用 `holds(&Conversation)` 判断一个会话归哪类；数字格、卡片和侧栏徽标都从这一处算，不会对不上。已归档的会话不算。
- 「接下来」在 5.3d 接入定时之前恒为 0，写着「没有安排」（代码里有 `shortcut:` 注释）。
- 侧栏的入口加了无障碍名（`label`），总览旁边显示「等我处理」的数量。
- 验证：
  - 界面无头测试：等确认、失败、运行中、未读四种会话；数字格下面那行、侧栏徽标、点数字格只看对应卡片、再点恢复、全部标为已读。
  - 虚拟 KWin 里真实 codex：回合进行中出现在「运行中」；在总览页上等回合结束，它进了「未读」；全部标为已读后，库里的 `unread` 也变成 0。

5.3c 已完成（2026-12-05）：

- `helm_protocol::schedule`：类型和 `ScheduleSpec::next_after(after, zone)`。每天、工作日、每周、每隔 N 小时用同一段逻辑：从当天起往后最多看 8 天，按 `compatible` 规则把本地时间换成时间戳（跳过的时刻往后顺延，重复的时刻取第一次），取第一个晚于 `after` 的。`HH:MM` 在反序列化时就校验。
- store：`claim_schedule(id, due, next)` 是一条比较后再写的 UPDATE（`WHERE next_run_at IS due`）。调度循环先抢到这一次，再去执行，同一次运行不会跑两遍。列表里每个定时附带最近一次运行，每个定时只查一次索引。运行历史不清理（代码里有 `shortcut:` 注释）。
- core：`Scheduler`。循环最多睡 60 秒，增删改会叫醒它。每次到期的运行各开一个 tokio 任务，慢的 agent 启动不会拖住别的。`skipped` 的 `error` 写英文原因，界面按状态显示中文。
- 验证：
  - 单元测试：每种 spec 的下次时间（跨月、周末、对齐零点），以及纽约时区的两次夏令时切换；
  - store 测试：抢占只成功一次、到期列表、最近一次运行（同一毫秒取后写的）、分页、已看、删除连带删掉运行；
  - core 测试（不起 agent）：五种拒绝、`Manual` + 立即运行开出新会话（没有 daemon，所以记为 failed，会话保留）、上次会话忙时 `skipped`、历史与已看、`Once` 到点自己跑且只跑一次、暂停与恢复；
  - **真实 codex**（`session.rs` 第 7 步）：回合进行中，1 秒后的一次性预约到点，消息进了队列；数数的回合结束后，预约的消息作为新回合发出，回复 `scheduled-ok`。

5.3d 已完成（2026-12-05）：

- `routines/`：定时页（`mod.rs`）、编辑弹窗（`editor.rs`）、预约发送（`later.rs`）。时间统一用 `LocalTime`（`YYYY-MM-DD HH:MM`，读写两用）和 `When`（今天 / 明天 / 月-日）显示。
- 编辑弹窗里的「下次运行」直接调 `ScheduleSpec::next_after`，和 core 用的是同一个函数。
- 日期时间用文本框输入（nsh 没有日期选择器），格式写错时，弹窗底部那行会提示。
- 发送方式卡片现在不在回合中也能打开：中断、插话等几项只在回合进行中显示，「预约发送…」一直都有。预设「今晚 22:00」「明早 09:00」按下一个 22:00 / 下一个零点之后的 09:00 计算，已经过了就顺延到第二天。
- 总览：「等我处理」加上最近一次运行失败、且还没看过的定时；「接下来」是 24 小时内要运行的定时，下面那行写「下一个 …」。点一行会跳到定时页并展开它的运行记录。
- 运行失败时发系统通知（判断依据：最近一次运行的 id 变了）。
- 一次性的预约跑过之后，标签显示「已完成」。
- 每行的按钮都带上了定时的名字作为无障碍名（例如「暂停：早报」），否则同一页上有好几个「暂停」。
- 验证：
  - 界面无头测试：总览里显示失败的和接下来的定时、侧栏数字、打开运行记录后自动标为已看、暂停、编辑弹窗（每周必须选一天、实时预览、保存）、在会话里预约发送（输入框清空、出现「已预约」条、点它跳到定时页）；
  - 虚拟 KWin 里真实 codex：预约到下一分钟，到点后 5 毫秒发出，codex 回复了预期的词，回合正常结束；「已预约」条消失，运行记录显示「已开始」，标签变成「已完成」。

review 之后的修正（2026-12-05）：

- 一次性预约：新写下的时间可以比现在早一分钟以内；已有的预约（恢复、只改标题）只有时间还没到时才重新排上，跑过的不会再跑一次。跑过的预约不再显示暂停 / 启用按钮。
- `schedule.update` 只把真正变了的 spec 或 target 当作修改：编辑弹窗每次都会发全部字段，所以只改标题时不再重排时间，也不再做「时间已过」的检查。清空标题时和新建一样，取指令的第一行。
- `save_schedule` 也改成比较后再写（`next_run_at IS 读到的值`）。调度循环在这期间抢到一次运行的话，保存返回 `CONFLICT`，不会把那次抢占覆盖掉。
- 其它：
  - `string_id!` 宏移到 crate 根，`ScheduleId` / `ScheduleRunId` 都用它生成；
  - 两份 `refused` 合并成 `RpcError::refused`；
  - 时间格式移到 `routines/time.rs`，`When(at, now)` 读每分钟走一次的时钟，过了午夜会更新；
  - 总览每个分区用 `computed` 只算一次；
  - 读单个定时时只查它自己的最近一次运行；
  - 标为已看时，没有未看的就不写库、不广播；
  - `next_after` 遇到不合法的 spec 返回 `None`，不再 panic。
