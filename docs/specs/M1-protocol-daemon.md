# M1 设计：helm-protocol 与 helm-daemon

> 日期：2026-12-03。范围：ROADMAP M1 的前两步。不考虑与 Antumi 兼容（ROADMAP §5）。

## 1. 目标

- **daemon**：负责托管所有子进程，包括 Agent（ACP，走管道）和终端（PTY）。core 或 UI 重启时，这些进程继续运行；重连后能补回断开期间的输出。
- **core**：负责业务（会话、任务、存储），UI 通过 WebSocket JSON-RPC 访问 core。
- **helm-protocol**：两条连接（core↔daemon、UI↔core）共用的消息类型都定义在这里，作为唯一的定义来源。

M1 只做到 core 能连上 daemon，能启动、读写、结束、重新接回进程，UI 能和 core 完成握手。会话业务在 M2 做。

## 2. 进程与连接

```
helm-app (UI) ──WebSocket JSON-RPC──▶ helm core ──NDJSON over unix socket──▶ helm daemon ──▶ 子进程（ACP agent / PTY shell）
                 127.0.0.1 + token                ~/.helm/daemon.sock (0600)
```

- 一个二进制 `helm`，子命令 `helm daemon`、`helm core`（ROADMAP §3）。
- **ACP 链路**：Agent 是 daemon 的管道子进程。core 用 `agent-client-protocol` 的 `Lines` 传输，把每一行 JSON-RPC 经 daemon 的 `write` 发给 Agent，Agent 的 `output` 事件按行喂回 ACP 连接。好处是 core 重启时 Agent 不断，重连后用 `attach` 取回缓冲区，再接着跑。
  - 已确认：`agent-client-protocol` 5.6 提供了 `Lines<Sink<String>, Stream<String>>` 和 `ByteStreams`，可以接自定义传输。
  - 风险：core 重启时 ACP 连接的状态（还没回复的请求）会丢失。M2 处理方法：重连后调用 `session/load` 重建状态；如果 Agent 不支持，就结束进程重新开。

## 3. core ↔ daemon 协议（NDJSON）

每行一个 JSON 对象。

```jsonc
// 请求（core → daemon）
{"id": 1, "method": "spawn", "params": {...}}
// 回复
{"id": 1, "result": {...}}
{"id": 1, "error": {"code": "process_not_found", "message": "..."}}
// 事件（daemon → 所有连着的客户端，没有 id）
{"event": "output", "process_id": "...", "offset": 1024, "data": "..."}
```

错误码是一个枚举（`DaemonErrorCode`），不传自由文本，方便 core 按错误码分支处理。

### 方法

| 方法 | 参数 | 结果 | 说明 |
|---|---|---|---|
| `hello` | `protocol_version` | `version`, `pid`, `protocol_version` | 版本对不上时，core 直接报错 |
| `spawn` | `Launch` + `io: pipe \| pty{cols,rows}` | `process_id` | 一个接口覆盖管道和 PTY |
| `write` | `process_id`, `data` | `{}` | 进程已退出时直接忽略 |
| `resize` | `process_id`, `cols`, `rows` | `{}` | 只对 PTY 有效 |
| `kill` | `process_id`, `force` | `{}` | 先发 SIGTERM，2 秒后还没退出就发 SIGKILL；`force` 表示直接发 SIGKILL |
| `attach` | `process_id` | `ProcessInfo` + `buffer`, `buffer_start`, `end_offset`, `stderr` | 补回断开期间的输出 |
| `list` | — | `Vec<ProcessInfo>` | core 启动时用它对账 |
| `release` | `process_id` | `{}` | 进程退出后释放缓冲区；进程还在运行时调用会报错 |

`Launch`：`command`、`args`、`cwd`、`env`（追加的）、`unset_env`（要删的变量）、`owner`（由 core 填写，如 `conversation:<id>`，方便对账）。

### 事件

| 事件 | 字段 |
|---|---|
| `output` | `process_id`, `offset`, `data` |
| `stderr` | `process_id`, `data`（只有管道进程有） |
| `exit` | `process_id`, `exit_code`（被信号结束时为 null）, `signal` |

### 输出缓冲

- 管道进程的 stdout 缓冲 8 MiB（ACP 需要回放），stderr 缓冲 64 KiB；PTY 的回滚缓冲 512 KiB。
- `offset` 从进程启动时开始累计，单位是**字节**（Rust 里按字节处理最简单，Antumi 用的是 JS 字符数）。重连时 core 拿 `attach` 返回的 `end_offset` 和自己已经收到的位置比，不重复也不遗漏。
- 管道输出不保证按 UTF-8 边界分块，所以 `data` 用 `String::from_utf8_lossy` 前要先缓存还没拼完整的字节（PTY 也一样）。M1 统一由 daemon 处理：每个进程有一个 UTF-8 拼接器，只发出完整的字符。

### socket 抢占（照搬 Antumi 的判定逻辑）

启动时先探测 `~/.helm/daemon.sock`：
- 能连上：说明已有 daemon 在运行，打一行日志后退出，退出码 0，不算错误。
- 连接被拒（ECONNREFUSED）：是遗留的 socket 文件，删掉后监听。
- 文件不存在：直接监听。
- 超时或其他错误：拒绝启动。理由是误删一个还在运行的 socket，会让它托管的所有进程失去连接。

监听后把 socket 权限设为 0600，`~/.helm` 目录设为 0700。

### 退出

SIGTERM/SIGINT 时：给所有还在运行的进程发 SIGTERM，然后关闭 socket 退出。M1 不做 Antumi 的 `retire`（升级时交接），留到发布流程再做。

## 4. UI ↔ core 协议（M1 只做握手）

- core 绑定 `127.0.0.1:0`，把 `{port, token, pid}` 写到 `~/.helm/core.json`（权限 0600）。token 是 32 字节随机数，hex 编码。
- WebSocket 连接时用 `Authorization: Bearer <token>` 头；token 不对时直接返回 401。
- 第一个请求必须是 `system.hello { protocol_version, client: "desktop"|"mobile" }`，返回 `{ version, protocol_version }`。之前发来的其他请求一律报 `handshake_required`。
- JSON-RPC 2.0 格式；方法名用 `namespace.method`。

## 5. Crate 划分

| crate | 内容 | 依赖 |
|---|---|---|
| `helm-protocol` | `daemon` 模块：请求、回复、事件、`Launch`、`ProcessInfo`、错误码；`core` 模块：`system.hello`、JSON-RPC 信封；路径（`HelmPaths`：home、socket、core.json） | serde、thiserror |
| `helm-daemon`（lib） | `ProcessHost`（进程表 + 输出缓冲 + 事件广播）、`Server`（socket 监听 + 分发） | helm-protocol、tokio、portable-pty |
| `helm-client`（lib） | `DaemonClient`：连接、请求和回复配对、事件流 | helm-protocol、tokio |
| `helm`（bin） | `daemon` / `core` 子命令 | 以上 |

core 的 WebSocket 部分放在 M1 第 4 步（桌面外壳接 core 时）再做，这一份 spec 只写到 daemon 和 `DaemonClient`。

### 选型

- **PTY**：`portable-pty`，负责创建伪终端和启动 shell，Linux 和 Android 都能用。PTY 读是阻塞的，每个 PTY 用一个 `spawn_blocking` 读循环。
- **终端模拟用 libghostty**（2026-12-03 定）：libghostty-vt 负责解析转义序列、维护屏幕状态，不负责创建 PTY，所以它和 `portable-pty` 分工如下：
  - daemon 只转发 PTY 的原始字节（上面的 `output` 事件和 512 KiB 回滚缓冲），不解析。
  - UI 的 nsh `Terminal` 通过 `TerminalEmulatorFactory` 换成基于 `ghostty-vt`（libghostty-vt 的 Rust 绑定）实现的 `TerminalEmulator`，视图、按键、事件都不变。
  - 已完成（2026-12-03）：自写 `crates/helm-terminal`（参考 `nsh-ghostty` 的 emulator，只保留模拟器部分，约 300 行），`GhosttyEmulator::factory()` 交给 `provide_context`；libghostty 分配失败时回退到 nsh 的 `VtEmulator`。Zig 0.17.1 源码构建通过，5 个模拟器测试通过，虚拟 KWin 会话截图确认颜色、样式、宽字符、制表符显示正确。`helm-app` 只在 Linux 目标依赖它。
  - 构建：`ghostty-vt` 在 Linux 上没有预编译库，要用 Zig 0.17 从源码编（Arch 的 `extra/zig` 是 0.17.1）。绑定作者说明这个版本只在 macOS 上做过运行测试，其他平台只保证在 CI 里能编译，所以接入前先在 Linux 上做一次 M0 式验证（ANSI 颜色、光标、备用屏、中文宽字符、滚动）。
  - Android：`ghostty-vt` 的目标列表里没有 Android。M4 之前先用 nsh 自带的 `VtEmulator`，同一个 `TerminalEmulator` 接口，到时候再评估从源码交叉编译。
  - 接入时间：M1 第 4 步（桌面外壳）做终端面板时；daemon 这一步不受影响。
- **管道进程**：`tokio::process::Command`，设 `kill_on_drop(false)`，因为进程的生死由 daemon 自己管理。
- **ID**：`uuid` v4。
- **序列化**：`serde_json`，按 `\n` 分行；单行上限 16 MiB，超过就断开这个客户端，防止内存被耗尽。

## 6. 主要类型（示意）

```rust
// helm-protocol::daemon
#[derive(Serialize, Deserialize)]
#[serde(tag = "method", content = "params", rename_all = "snake_case")]
pub enum DaemonRequest { Hello(Hello), Spawn(Spawn), Write(Write), Resize(Resize),
                         Kill(Kill), Attach(ProcessRef), List, Release(ProcessRef) }

#[derive(Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum DaemonEvent { Output { process_id, offset, data }, Stderr { .. }, Exit { .. } }
```

请求和结果的配对靠 `trait DaemonMethod { type Result; }`，每个参数类型都实现它。`DaemonClient::call<M: DaemonMethod>(params) -> Result<M::Result>` 就能拿到带类型的结果，不需要每个方法各写一个函数。

```rust
// helm-daemon
pub struct ProcessHost { processes: Mutex<HashMap<ProcessId, Hosted>>, events: broadcast::Sender<DaemonEvent> }
impl ProcessHost {
    pub fn spawn(&self, spawn: Spawn) -> Result<ProcessId, DaemonError>;
    pub fn write(&self, ..); pub fn kill(&self, ..); pub fn attach(&self, ..) -> Attached; ...
}
struct OutputBuffer { chunks: VecDeque<Bytes>, size: usize, total: u64, limit: usize }
```

## 7. 日志

- 用 `tracing::info!` 记录：daemon 启动和监听、socket 判定结果、进程启动（命令、process_id、owner；**不记 env 的值**，只记变量名）、进程退出、客户端连接和断开。
- 用 `tracing::warn!` / `tracing::error!` 记录：请求解析失败、超过行长上限、kill 后超时升级到 SIGKILL、启动失败。
- 不记 `write` 和 `output` 的内容，里面可能有提示词或密钥。

## 8. 测试

- `helm-protocol`：请求、事件 JSON 往返的快照测试（`#[cfg(test)] mod tests`）。
- `helm-daemon/tests/`：在临时目录启动 `Server`，用 `DaemonClient`：
  1. 启动管道进程 `cat`，写入后能收到相同的 output，offset 连续；
  2. 启动 PTY `sh -c 'printf hi'`，能收到 output 和 exit；
  3. 断开客户端后进程仍在运行，新客户端 `attach` 能拿到完整缓冲区；
  4. `kill` 一个忽略 SIGTERM 的进程（`sh -c 'trap "" TERM; sleep 30'`），2 秒后升级为 SIGKILL；
  5. socket 判定：遗留的 socket 文件被替换，已有 daemon 在运行时第二个直接退出；
  6. 输出按 UTF-8 边界切分（中文跨块不乱码）。
- `helm-agents/tests/` 增加一个用例：通过 daemon 启动**真实的 `codex-acp`**（`CodexAdapter` 的启动参数），用 `Lines` 依次完成 `initialize`、`session/new`、一轮 `Reply with: pong`；然后断开 core 端连接，用新连接 `attach` 并 `session/load`，确认会话还在。不写假的 Agent 或回显脚本。这个用例需要联网和本机的 Codex 登录。

## 9. 不在本次范围

- `retire` 升级交接、Agent CLI 维护会话、端口扫描（`ports*`）、防休眠（awake）、`processUnder`：都是 Antumi daemon 里的附加功能，后面再加。
- Windows：不支持。
- core 的 WebSocket、存储、桌面外壳：M1 第 3、4 步。
