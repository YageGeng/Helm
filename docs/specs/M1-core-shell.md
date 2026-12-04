# M1 设计：core 的 WebSocket 与桌面外壳

> 日期：2026-12-03。范围：ROADMAP M1 第 4 步。前置：`M1-protocol-daemon.md`、`helm-store`。

## 1. 目标

- `helm core`：监听 `127.0.0.1:0`，把端口和 token 写进 `~/.helm/core.json`（0600）；只接受带正确 token 的 WebSocket 连接；第一个请求必须是 `system.hello`。
- M1 提供的方法只够桌面外壳显示真实数据：项目列表、新建项目、会话列表、新建会话。
- `helm-app` 桌面外壳：标题栏、侧栏（可拖拽 240–480，可收起为 56 宽的图标栏）、主区域页面切换、右侧面板容器、状态栏、浅色 / 深色 / 跟随系统，5 套配色。

## 2. 协议（helm-protocol::core）

JSON-RPC 2.0，WebSocket 文本帧，每帧一条消息。

```jsonc
{"jsonrpc":"2.0","id":1,"method":"project.list","params":{}}
{"jsonrpc":"2.0","id":1,"result":[...]}
{"jsonrpc":"2.0","id":1,"error":{"code":-32001,"message":"..."}}
{"jsonrpc":"2.0","method":"conversation.changed","params":{...}}   // 通知，M1 暂不发
```

- 和 daemon 一样，每个参数类型实现 `CoreMethod`：`const NAME` 加结果类型。客户端用 `call::<M>()` 直接拿到带类型的结果。
- 错误码：标准的 `-32700/-32600/-32601/-32602/-32603`，再加 Helm 自定义的 `-32001 handshake_required`、`-32002 protocol_mismatch`、`-32004 not_found`。

M1 方法：

| 方法 | 参数 | 结果 |
|---|---|---|
| `system.hello` | `protocol_version`, `client` | `version`, `protocol_version` |
| `project.list` | — | `Vec<Project>` |
| `project.create` | `path`, `name`, `color` | `Project` |
| `conversation.list` | `project_id`（可空） | `Vec<Conversation>` |
| `conversation.create` | `NewConversation` | `Conversation` |

### 数据类型只定义一份

`Project`、`Conversation`、`ChatItem`、它们的 ID 和枚举都移到 `helm-protocol::model`。这些类型既是数据库的行，也是线上传输的结构，所以只定义一份。`helm-protocol` 新增可选的 `sqlx` 特性，用 `cfg_attr` 给这些类型加上 `sqlx::FromRow` / `sqlx::Type`；只有 `helm-store` 开这个特性，UI 和 Android 不会引入 sqlx。

## 3. core（helm-core）

- `CoreServer::bind(paths, store)`：生成 32 字节随机 token（hex 编码），绑定端口，先写临时文件再 rename，得到 `core.json`（0600）。
- 握手时检查 `Authorization: Bearer <token>`，不对就返回 HTTP 401。
- 每个连接：没完成 `system.hello` 之前，其他请求一律返回 `handshake_required`。请求在当前连接上依次处理。
- 退出时删除 `core.json`。
- 单实例：如果 `core.json` 里记录的进程还活着，并且端口能连上，新启动的 core 直接退出（退出码 0）。
- M1 的 core 不连 daemon，等 M2 有会话业务时再连。

## 4. 客户端（helm-client::core）

`CoreClient::connect(endpoint) -> (CoreClient, 通知接收器)`，内部用 `tokio-tungstenite`。`call()` 只等待 tokio 的 channel，不挑执行器，所以 nsh 的 `spawn` 里也能直接 await。只有 `connect` 必须在 tokio runtime 里跑。

## 5. 桌面外壳（helm-app）

- **后台线程**：启动时开一个 tokio runtime 线程，在 runtime 里执行连接；界面用 nsh 的 `spawn` 等连接结果和每次调用的结果，再写入 signal。
- **启动 core**：先读 `core.json` 去连；连不上就启动 `helm core`（先找 `helm-app` 所在目录，再找 `PATH`），之后最多重试 5 秒。连不上时界面显示「无法连接 Helm 服务」，并提供重试按钮。
- **布局**（照 Antumi DESIGN.md）：
  - 窗口 1280×820，最小 900×600。
  - 侧栏默认 320 宽，拖拽范围 240–480；收起后是 56 宽的图标栏。
  - 侧栏顶部是品牌名和收起按钮，下面是入口：总览、定时、智能体、任务。
  - 会话区按项目分组，每组有标题和会话行；底部是「新建会话」和「新建项目」。
  - 主区域：标题栏 44 高，下面是页面内容。M1 除了「会话」页，其他页面都是占位。
  - 右侧面板：用一个开关控制显示，默认 360 宽，可拖拽。M1 只是空容器。
  - 状态栏 24 高：显示连接状态和 core 版本。
- **配色**：从 Antumi `styles.css` 生成 5 个主题文件 `themes/{terracotta,indigo,nord,paper,catppuccin}.json`，在设置弹层里切换配色和浅 / 深 / 系统。M1 不保存选择，重启后恢复默认（`shortcut:`，M2 存进 config.toml）。

## 6. 日志

- core 记录：启动和监听端口（不记 token）、连接建立和断开、握手失败（token 错或协议版本不对）、每个出错的请求（方法名加错误码，不记参数）。
- app 记录：启动 core、连接成功或失败、调用出错。

## 7. 测试

- `helm-core/tests/`：在临时 HOME 下启动 core，用 `CoreClient`：token 错时被拒；握手前调用被拒；`project.create` 加 `project.list`；`conversation.create` 加 `conversation.list`；`core.json` 的权限是 0600，退出后文件被删除。
- 外壳：在隔离的虚拟 KWin 会话里截图，看真实数据、侧栏收起、深色模式、换配色。

## 8. 不在本次范围

- 通知推送、会话页的聊天流（M2）；core 连 daemon（M2）；配置持久化（M2）；手机端连接（M4）。
