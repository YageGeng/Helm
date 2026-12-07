//! `helm mcp` against a real core, spoken to as an agent would over
//! stdio (`docs/specs/M5-agents.md` §2). No agent runs.

use std::process::Stdio;
use std::time::Duration;

use blake2::{Blake2s256, Digest};
use helm_client::{CoreClient, CoreClientError};
use helm_core::CoreServer;
use helm_daemon::Server;
use helm_protocol::core::McpTeamRoster;
use helm_protocol::core::{
    AgentDispatch, CancelAgentCall, CancelTurn, ClientKind, CoreEndpoint,
    CoreEvent, ListAgentCalls, ListProjects, ListTodos, McpAgentStatus,
    McpCancelCall, McpListAgents, McpTools, McpToolsets, ReadCommand,
    RemoveTodo, RpcNotification, RunCommand, SaveProfile, SaveTeam,
    TeamDispatch, TeamFinish,
};
use helm_protocol::delegation::{CallId, CallState, MAX_OPEN_CALLS};
use helm_protocol::discussion::{GetDiscussion, NewDiscussion, Speaker};
use helm_protocol::model::{
    Conversation, ConversationId, ConversationKind, ConversationStatus,
    NewConversation, NewProject, NewTask, ProjectId, TaskStatus,
};
use helm_protocol::team::{TeamMember, TeamRun, TeamRunState};
use helm_protocol::{HOME_ENV, HelmPaths, MCP_TOKEN_ENV};
use helm_store::Store;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::{mpsc, oneshot};

/// How long one MCP answer may take.
const ANSWER: Duration = Duration::from_secs(10);

/// The token the core signs for `id`: `<id>.<blake2s(key || id)>`, the
/// key read from `~/.helm/mcp.key`.
fn token(paths: &HelmPaths, id: &str) -> String {
    let key = std::fs::read(paths.mcp_key()).expect("the core made a key");
    let signature = Blake2s256::new()
        .chain_update(key)
        .chain_update(id.as_bytes())
        .finalize();
    format!("{id}.{}", hex::encode(signature))
}

/// A `helm mcp` process and the lines it answers with.
struct Mcp {
    child: Child,
    stdin: ChildStdin,
    lines: Lines<BufReader<ChildStdout>>,
    next_id: u64,
}

impl Mcp {
    /// Starts `helm mcp` for `token` and runs the MCP handshake.
    async fn start(paths: &HelmPaths, token: &str) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_helm"))
            .arg("mcp")
            .env(HOME_ENV, paths.home())
            .env(MCP_TOKEN_ENV, token)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .expect("helm mcp starts");
        let stdin = child.stdin.take().expect("stdin");
        let lines =
            BufReader::new(child.stdout.take().expect("stdout")).lines();
        let mut mcp = Self {
            child,
            stdin,
            lines,
            next_id: 0,
        };
        let initialized = mcp
            .request(
                "initialize",
                json!({
                    "protocolVersion": "2025-06-18",
                    "capabilities": {},
                    "clientInfo": {"name": "test", "version": "0"},
                }),
            )
            .await;
        assert_eq!(
            initialized.pointer("/serverInfo/name"),
            Some(&json!("helm"))
        );
        mcp.send(
            json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        )
        .await;
        mcp
    }

    /// Writes one message.
    async fn send(&mut self, message: Value) {
        let mut line = message.to_string();
        line.push('\n');
        self.stdin
            .write_all(line.as_bytes())
            .await
            .expect("written");
    }

    /// Sends a request and waits for its result.
    async fn request(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
            .await;
        loop {
            let line = tokio::time::timeout(ANSWER, self.lines.next_line())
                .await
                .expect("answered in time")
                .expect("readable")
                .expect("helm mcp still runs");
            let message: Value = serde_json::from_str(&line).expect("JSON");
            if message.get("id") == Some(&json!(id)) {
                return message.get("result").cloned().unwrap_or_default();
            }
        }
    }

    /// The names of the tools it lists.
    async fn tools(&mut self) -> Vec<String> {
        let listed = self.request("tools/list", json!({})).await;
        let mut names: Vec<String> = listed
            .get("tools")
            .expect("tools")
            .as_array()
            .expect("tools")
            .iter()
            .map(|tool| {
                tool.get("name")
                    .and_then(Value::as_str)
                    .expect("name")
                    .to_owned()
            })
            .collect();
        names.sort();
        names
    }

    /// Calls `name`; its text and whether it is an error.
    async fn call(&mut self, name: &str, arguments: Value) -> (String, bool) {
        let result = self
            .request(
                "tools/call",
                json!({"name": name, "arguments": arguments}),
            )
            .await;
        let text = result
            .pointer("/content/0/text")
            .and_then(Value::as_str)
            .unwrap_or_default();
        (text.to_owned(), result.get("isError") == Some(&json!(true)))
    }

    /// Closes stdin and waits for it to exit.
    async fn close(mut self) {
        drop(self.stdin);
        let status = tokio::time::timeout(ANSWER, self.child.wait())
            .await
            .expect("exits once stdin closes")
            .expect("waited");
        assert!(status.success(), "helm mcp exited with {status}");
    }
}

/// A daemon and a core serving a fresh home, and a desktop client.
struct TestCore {
    paths: HelmPaths,
    endpoint: CoreEndpoint,
    desktop: CoreClient,
    events: mpsc::UnboundedReceiver<RpcNotification>,
    stops: Vec<oneshot::Sender<()>>,
    served: Vec<tokio::task::JoinHandle<()>>,
}

impl TestCore {
    /// Starts both in a home named after `name`.
    async fn start(name: &str) -> Self {
        let home = std::env::temp_dir()
            .join(format!("helm-mcp-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let paths = HelmPaths::new(&home);
        let daemon = Server::bind(&paths.daemon_socket(), "test")
            .await
            .expect("daemon binds");
        let (stop_daemon, daemon_stopped) = oneshot::channel::<()>();
        let daemon_served = tokio::spawn(daemon.run(async {
            let _ = daemon_stopped.await;
        }));
        let server =
            CoreServer::bind(&paths, "test").await.expect("core binds");
        let store = Store::open(&paths.database()).await.expect("store opens");
        let (stop_core, core_stopped) = oneshot::channel::<()>();
        let core_served = tokio::spawn(server.run(store, async {
            let _ = core_stopped.await;
        }));
        let endpoint: CoreEndpoint = serde_json::from_slice(
            &std::fs::read(paths.core_file()).expect("core.json"),
        )
        .expect("parses");
        let (desktop, events) =
            CoreClient::connect(&endpoint, ClientKind::Desktop)
                .await
                .expect("connects");
        Self {
            paths,
            endpoint,
            desktop,
            events,
            // The core stops before the daemon it uses.
            stops: vec![stop_core, stop_daemon],
            served: vec![core_served, daemon_served],
        }
    }

    /// A new codex chat, of `project` when given, with `options`.
    async fn chat(
        &self,
        project: Option<ProjectId>,
        parent: Option<ConversationId>,
        options: Value,
    ) -> Conversation {
        let mut new = NewConversation::builder()
            .kind(ConversationKind::Chat)
            .agent_id("codex-acp")
            .options(options)
            .build();
        new.project_id = project;
        new.parent_id = parent;
        self.desktop.call(new).await.expect("chat")
    }

    /// An MCP client connected straight to the core as `id`'s helm-mcp.
    async fn as_mcp(&self, id: &ConversationId) -> CoreClient {
        let endpoint = CoreEndpoint {
            token: token(&self.paths, &id.0),
            ..self.endpoint.clone()
        };
        let (client, _) = CoreClient::connect(&endpoint, ClientKind::Mcp)
            .await
            .expect("an MCP token connects");
        client
    }

    /// Stops the core, then the daemon, and removes the home.
    async fn stop(self) {
        for stop in self.stops {
            let _ = stop.send(());
        }
        for served in self.served {
            served.await.expect("stops");
        }
        let _ = std::fs::remove_dir_all(self.paths.home());
    }
}

#[tokio::test]
async fn helm_mcp_serves_one_conversations_todos() {
    let mut core = TestCore::start("todos").await;
    let paths = core.paths.clone();
    let endpoint = core.endpoint.clone();
    let desktop = &core.desktop;
    let chat = core.chat(None, None, json!({})).await;
    let child = core.chat(None, Some(chat.id.clone()), json!({})).await;

    // The chat's agent sees its to-do tools and keeps a list; it may
    // delegate too.
    let mut mcp = Mcp::start(&paths, &token(&paths, &chat.id.0)).await;
    assert_eq!(
        mcp.tools().await,
        [
            "agent_cancel",
            "agent_dispatch",
            "agent_list",
            "agent_status",
            "terminal_read",
            "terminal_run",
            "terminal_stop",
            "todo_add",
            "todo_check",
            "todo_list"
        ]
    );
    let (added, failed) = mcp
        .call(
            "todo_add",
            json!({"title": "Release", "items": [
                {"text": "Review the changelog"},
                {"text": "Tag v1", "owner": "agent"},
                {"text": "review the changelog"},
            ]}),
        )
        .await;
    assert!(!failed, "{added}");
    assert!(added.contains("## Release (group "), "{added}");
    assert!(
        added.contains("- [ ] Review the changelog (user, item "),
        "{added}"
    );
    assert!(added.contains("- [ ] Tag v1 (agent, item "), "{added}");
    assert_eq!(added.matches("changelog").count(), 1, "duplicates skipped");

    let groups = desktop
        .call(ListTodos {
            conversation_id: chat.id.clone(),
        })
        .await
        .expect("listed");
    let group = groups.first().expect("one group");
    let (checked, _) = mcp
        .call(
            "todo_check",
            json!({"group": group.id, "item": group.items.get(1).expect("two items").id}),
        )
        .await;
    assert!(checked.contains("- [x] Tag v1"), "{checked}");
    let (refused, failed) =
        mcp.call("todo_check", json!({"group": "nope"})).await;
    assert!(
        failed && refused.contains("no to-do group nope"),
        "{refused}"
    );
    let (empty, failed) = mcp
        .call("todo_add", json!({"title": "x", "items": []}))
        .await;
    assert!(failed && empty.contains("1 to 30 items"), "{empty}");

    // The desktop hears of each change and may remove items.
    let heard = tokio::time::timeout(ANSWER, async {
        loop {
            let notification = core.events.recv().await.expect("events flow");
            if let Ok(CoreEvent::TodosChanged(todos)) = serde_json::from_value(
                serde_json::to_value(&notification).expect("value"),
            ) {
                return todos;
            }
        }
    })
    .await
    .expect("todo.changed heard");
    assert_eq!(heard.conversation_id, chat.id);
    let kept = desktop
        .call(RemoveTodo {
            conversation_id: chat.id.clone(),
            group: group.id.clone(),
            item: None,
        })
        .await
        .expect("removed");
    assert!(kept.is_empty());
    mcp.close().await;

    // A delegated child keeps no to-dos: no such tools, and the core
    // refuses.
    let mut mcp = Mcp::start(&paths, &token(&paths, &child.id.0)).await;
    let tools = mcp.tools().await;
    assert!(
        !tools.iter().any(|tool| tool.starts_with("todo_")),
        "{tools:?}"
    );
    mcp.close().await;
    let child_token = CoreEndpoint {
        token: token(&paths, &child.id.0),
        ..endpoint.clone()
    };
    let (as_child, _) = CoreClient::connect(&child_token, ClientKind::Mcp)
        .await
        .expect("an MCP token connects");
    assert_eq!(
        as_child.call(McpTools {}).await.expect("tool sets"),
        McpToolsets {
            todos: false,
            commands: true,
            delegation: false,
            team: false,
            team_lead: false,
        }
    );

    // An MCP token reaches only `mcp.*`, and only as an MCP client.
    let refused = as_child.call(ListProjects {}).await.unwrap_err();
    assert!(refused.to_string().contains("cannot call"), "{refused}");
    assert!(matches!(
        CoreClient::connect(&child_token, ClientKind::Desktop).await,
        Err(CoreClientError::Rpc(_))
    ));
    // A token signed for another id does not connect.
    let forged = CoreEndpoint {
        token: format!("{}.{}", chat.id, "0".repeat(64)),
        ..endpoint.clone()
    };
    assert!(matches!(
        CoreClient::connect(&forged, ClientKind::Mcp).await,
        Err(CoreClientError::Connect(_))
    ));

    core.stop().await;
}

#[tokio::test]
async fn helm_mcp_runs_reads_and_stops_commands() {
    let core = TestCore::start("commands").await;
    let work = core.paths.home().join("work");
    std::fs::create_dir_all(work.join("sub")).expect("work dir");
    let project = core
        .desktop
        .call(NewProject {
            path: work.clone(),
            name: "work".into(),
            color: None,
        })
        .await
        .expect("project");
    let chat = core.chat(Some(project.id.clone()), None, json!({})).await;
    let other = core.chat(Some(project.id.clone()), None, json!({})).await;
    let read_only = core
        .chat(Some(project.id), None, json!({"mode": "read-only"}))
        .await;
    let work = work.canonicalize().expect("canonical");

    let mut mcp =
        Mcp::start(&core.paths, &token(&core.paths, &chat.id.0)).await;
    let tools = mcp.tools().await;
    for name in ["terminal_read", "terminal_run", "terminal_stop"] {
        assert!(tools.iter().any(|tool| tool == name), "{tools:?}");
    }

    // A quick command finishes within the first moment; colours and
    // carriage returns are cleaned out.
    let (ran, failed) = mcp
        .call(
            "terminal_run",
            json!({"command": "printf '\\033[31mred\\033[0m\\n'; pwd"}),
        )
        .await;
    assert!(!failed, "{ran}");
    assert!(ran.contains("exited with code 0"), "{ran}");
    assert!(ran.contains("\nred\n") || ran.contains("\nred\r"), "{ran}");
    assert!(!ran.contains('\u{1b}'), "escapes left: {ran:?}");
    assert!(ran.contains(&work.display().to_string()), "{ran}");

    // A folder inside runs there; one outside is refused.
    let (inside, _) = mcp
        .call("terminal_run", json!({"command": "pwd", "cwd": "sub"}))
        .await;
    assert!(
        inside.contains(&work.join("sub").display().to_string()),
        "{inside}"
    );
    let (outside, failed) = mcp
        .call("terminal_run", json!({"command": "pwd", "cwd": "../"}))
        .await;
    assert!(failed, "{outside}");

    // A long command keeps running until stopped.
    let (long, _) = mcp
        .call("terminal_run", json!({"command": "echo started; sleep 30"}))
        .await;
    assert!(
        long.contains("still running") && long.contains("started"),
        "{long}"
    );
    let id = long
        .lines()
        .next()
        .and_then(|line| line.split(' ').nth(1))
        .expect("terminal id")
        .to_owned();
    let (read, _) = mcp.call("terminal_read", json!({"id": id})).await;
    assert!(read.contains("still running"), "{read}");
    let (stopped, failed) = mcp.call("terminal_stop", json!({"id": id})).await;
    assert!(!failed, "{stopped}");
    let ended = tokio::time::timeout(ANSWER, async {
        loop {
            let (read, _) = mcp.call("terminal_read", json!({"id": id})).await;
            if !read.contains("still running") {
                return read;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("the command ended");
    assert!(
        ended.contains("stopped") || ended.contains("exited"),
        "{ended}"
    );
    mcp.close().await;

    // Another conversation cannot read it.
    let as_other = core.as_mcp(&other.id).await;
    let unknown = as_other
        .call(ReadCommand {
            id: id.clone(),
            tail: None,
        })
        .await
        .unwrap_err();
    assert!(unknown.to_string().contains("no terminal"), "{unknown}");

    // A read-only conversation reads but runs nothing.
    let mut mcp =
        Mcp::start(&core.paths, &token(&core.paths, &read_only.id.0)).await;
    let tools = mcp.tools().await;
    assert!(
        tools.iter().any(|tool| tool == "terminal_read"),
        "{tools:?}"
    );
    assert!(
        !tools.iter().any(|tool| tool == "terminal_run"),
        "{tools:?}"
    );
    mcp.close().await;
    let as_read_only = core.as_mcp(&read_only.id).await;
    let refused = as_read_only
        .call(RunCommand {
            command: "touch nope".into(),
            cwd: None,
        })
        .await
        .unwrap_err();
    assert!(refused.to_string().contains("does not have"), "{refused}");
    assert!(!work.join("nope").exists());

    core.stop().await;
}

/// A writing delegation to `target` under `call_ref`: it waits for a turn
/// end, so no agent starts.
fn dispatch(
    target: (Option<&str>, Option<&str>),
    call_ref: &str,
) -> AgentDispatch {
    AgentDispatch {
        profile_id: target.0.map(str::to_owned),
        agent_id: target.1.map(str::to_owned),
        instruction: format!("Do part {call_ref}."),
        call_ref: call_ref.to_owned(),
        read_only: Some(false),
    }
}

#[tokio::test]
async fn delegations_are_one_level_deep_capped_and_deduplicated() {
    let core = TestCore::start("delegate").await;
    let parent = core.chat(None, None, json!({})).await;
    let child = core.chat(None, Some(parent.id.clone()), json!({})).await;
    let as_parent = core.as_mcp(&parent.id).await;
    let as_child = core.as_mcp(&child.id).await;

    // Only one level: a child has no agent tools and is refused them.
    assert!(as_parent.call(McpTools {}).await.expect("sets").delegation);
    assert!(!as_child.call(McpTools {}).await.expect("sets").delegation);
    as_child
        .call(dispatch((None, Some("codex-acp")), "deep"))
        .await
        .expect_err("a child cannot delegate");

    // A plain chat may call every profile and every agent as it is.
    let save = |name: &str, callable| {
        SaveProfile::builder()
            .name(name)
            .agent_id("codex-acp")
            .callable(callable)
            .build()
    };
    let helper = core
        .desktop
        .call(save("Helper", None))
        .await
        .expect("saved");
    let other = core.desktop.call(save("Other", None)).await.expect("saved");
    let lead = core
        .desktop
        .call(save("Lead", Some(vec![helper.id.clone()])))
        .await
        .expect("saved");
    let targets = as_parent.call(McpListAgents {}).await.expect("targets");
    assert!(
        targets
            .iter()
            .any(|t| t.profile_id.as_ref() == Some(&other.id))
    );
    assert!(targets.iter().any(|t| t.profile_id.is_none()));

    // A profile's chat may call only the profiles it lists.
    let mut as_lead = NewConversation::builder()
        .kind(ConversationKind::Chat)
        .agent_id("codex-acp")
        .build();
    as_lead.profile_id = Some(lead.id.clone());
    let lead_chat = core.desktop.call(as_lead).await.expect("chat");
    let lead_mcp = core.as_mcp(&lead_chat.id).await;
    let targets = lead_mcp.call(McpListAgents {}).await.expect("targets");
    let names: Vec<_> = targets.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(names, ["Helper"]);
    lead_mcp
        .call(dispatch((Some(&other.id.0), None), "o"))
        .await
        .expect_err("not callable");
    lead_mcp
        .call(dispatch((None, Some("codex-acp")), "raw"))
        .await
        .expect_err("a profile's chat calls no plain agent");
    let call = lead_mcp
        .call(dispatch((Some(&helper.id.0), None), "h"))
        .await
        .expect("callable");
    assert_eq!(call.state, CallState::Queued);

    // The same ref returns the first call; another task under it is
    // refused.
    let first = as_parent
        .call(dispatch((None, Some("codex-acp")), "r0"))
        .await
        .expect("dispatched");
    let again = as_parent
        .call(dispatch((None, Some("codex-acp")), "r0"))
        .await
        .expect("same ref");
    assert_eq!(again.id, first.id);
    let mut changed = dispatch((None, Some("codex-acp")), "r0");
    changed.instruction = "Something else.".into();
    as_parent.call(changed).await.expect_err("ref reused");

    // At most ten open at once; cancelling one makes room.
    for index in 1..MAX_OPEN_CALLS {
        as_parent
            .call(dispatch((None, Some("codex-acp")), &format!("r{index}")))
            .await
            .expect("under the cap");
    }
    as_parent
        .call(dispatch((None, Some("codex-acp")), "over"))
        .await
        .expect_err("over the cap");
    let listed = core
        .desktop
        .call(ListAgentCalls {
            parent_id: parent.id.clone(),
        })
        .await
        .expect("listed");
    assert_eq!(listed.len(), MAX_OPEN_CALLS);
    // The parent cancels one itself: no news comes back for it, so no
    // agent starts.
    let cancelled = as_parent
        .call(McpCancelCall {
            call_id: first.id.0.clone(),
        })
        .await
        .expect("cancelled");
    assert_eq!(cancelled.state, CallState::Cancelled);
    assert!(cancelled.delivered);
    as_parent
        .call(dispatch((None, Some("codex-acp")), "over"))
        .await
        .expect("room again");
    let status = as_parent.call(McpAgentStatus {}).await.expect("status");
    assert!(status.iter().all(|call| call.state == CallState::Queued
        || call.state == CallState::Cancelled));
    // The user's cancel of a call that is not the conversation's.
    core.desktop
        .call(CancelAgentCall {
            id: helm_protocol::delegation::CallId("none".into()),
        })
        .await
        .expect_err("no such call");
    core.stop().await;
}

/// A codex team member called `name`, writing unless `read_only`.
fn member(name: &str, read_only: bool) -> TeamMember {
    TeamMember {
        id: name.to_lowercase(),
        name: name.to_owned(),
        profile_id: None,
        agent_id: "codex-acp".to_owned(),
        options: json!({}),
        role: format!("the {name}"),
        read_only,
    }
}

/// `leader` hands `member_id` a work, perhaps retrying `retry_of`.
fn hand(member_id: &str, retry_of: Option<&CallId>) -> TeamDispatch {
    TeamDispatch {
        member_id: member_id.to_owned(),
        instruction: "Change the file.".to_owned(),
        retry_of: retry_of.map(|id| id.0.clone()),
    }
}

#[tokio::test]
async fn a_teams_leader_hands_out_work_and_finishes_once_it_is_done() {
    let core = TestCore::start("team").await;
    // Saved as §6.1 says: 2-5 members, one that writes, unique names.
    let team = |members: Vec<TeamMember>| {
        SaveTeam::builder()
            .name("Crew")
            .leader(member("Lead", false))
            .members(members)
            .build()
    };
    core.desktop
        .call(team(vec![member("Coder", false)]))
        .await
        .expect_err("too few members");
    core.desktop
        .call(team(vec![member("A", true), member("B", true)]))
        .await
        .expect_err("no one writes");
    core.desktop
        .call(team(vec![member("Coder", false), member("coder", true)]))
        .await
        .expect_err("two members with one name");
    let crew = core
        .desktop
        .call(team(vec![member("Coder", false), member("Reviewer", true)]))
        .await
        .expect("saved");
    assert!(crew.leader.read_only, "the leader is made read-only");
    core.desktop
        .call(team(vec![member("X", false), member("Y", true)]))
        .await
        .expect_err("the name is taken");

    // A task the team carries out, its run recorded as task.start does,
    // without starting an agent.
    let store = Store::open(&core.paths.database()).await.expect("store");
    let project = store
        .create_project(NewProject {
            path: core.paths.home().to_path_buf(),
            name: "p".into(),
            color: None,
        })
        .await
        .expect("project");
    let task = store
        .create_task(
            NewTask::builder()
                .project_id(project.id)
                .title("Do it")
                .agent_id("codex-acp")
                .team_id(Some(crew.id.clone()))
                .build(),
        )
        .await
        .expect("task");
    let leader = core.chat(None, None, json!({})).await;
    let now = 1;
    store
        .insert_team_run(
            &TeamRun::builder()
                .task_id(task.id.clone())
                .team_id(crew.id.clone())
                .conversation_id(leader.id.clone())
                .created_at(now)
                .updated_at(now)
                .build(),
        )
        .await
        .expect("run");
    // The leader thinks: a writing work waits for its turn to end, so no
    // agent starts here.
    store
        .set_conversation_status(&leader.id, ConversationStatus::Running)
        .await
        .expect("busy");
    let member_chat = core.chat(None, Some(leader.id.clone()), json!({})).await;
    let as_leader = core.as_mcp(&leader.id).await;
    let as_member = core.as_mcp(&member_chat.id).await;

    // The leader leads instead of delegating; a member only reads the
    // roster.
    let sets = as_leader.call(McpTools {}).await.expect("sets");
    assert!(sets.team && sets.team_lead && !sets.delegation);
    let sets = as_member.call(McpTools {}).await.expect("sets");
    assert!(sets.team && !sets.team_lead);
    as_member
        .call(hand("coder", None))
        .await
        .expect_err("only the leader hands out work");
    as_leader
        .call(hand("nobody", None))
        .await
        .expect_err("no such member");

    // One work at a time per member: the second waits for the first.
    let first = as_leader.call(hand("coder", None)).await.expect("handed");
    let second = as_leader.call(hand("coder", None)).await.expect("handed");
    assert_eq!(first.state, CallState::Queued);
    assert_eq!(first.member_id.as_deref(), Some("coder"));
    assert_eq!(
        (first.call_ref.as_str(), second.call_ref.as_str()),
        ("Coder #1", "Coder #2")
    );
    let roster = as_member.call(McpTeamRoster {}).await.expect("roster");
    assert_eq!(roster.works.len(), 2);
    // At most ten open at once, as for delegations; the writer's works
    // only queue, so no agent starts.
    let mut extra = Vec::new();
    for _ in 2..MAX_OPEN_CALLS {
        extra.push(
            as_leader
                .call(hand("coder", None))
                .await
                .expect("under the cap"),
        );
    }
    as_leader
        .call(hand("coder", None))
        .await
        .expect_err("over the cap");
    for work in extra {
        as_leader
            .call(McpCancelCall {
                call_id: work.id.0.clone(),
            })
            .await
            .expect("cancelled");
    }
    assert_eq!(roster.team.id, crew.id);

    // No finish while work is open, nor with a failed one not retried.
    let finish = || TeamFinish {
        summary: "Done.".to_owned(),
    };
    as_leader.call(finish()).await.expect_err("work is open");
    store
        .end_call(&first.id, CallState::Failed, (None, Some("broke")), true)
        .await
        .expect("failed");
    as_leader
        .call(McpCancelCall {
            call_id: second.id.0.clone(),
        })
        .await
        .expect("cancelled");
    as_leader.call(finish()).await.expect_err("a failed work");
    as_leader
        .call(hand("reviewer", Some(&first.id)))
        .await
        .expect_err("another member's work");
    let retry = as_leader
        .call(hand("coder", Some(&first.id)))
        .await
        .expect("retried");
    as_leader
        .call(McpCancelCall {
            call_id: retry.id.0.clone(),
        })
        .await
        .expect("cancelled");

    // Finished: the run and the task wait for the user's review.
    let run = as_leader.call(finish()).await.expect("finished");
    assert_eq!(run.state, TeamRunState::Review);
    assert_eq!(run.summary.as_deref(), Some("Done."));
    let task = store.existing_task(&task.id).await.expect("the task");
    assert_eq!(task.status, TaskStatus::Review);
    assert!(!as_leader.call(McpTools {}).await.expect("sets").team_lead);
    core.stop().await;
}

/// A codex speaker called `name`.
fn speaker(name: &str) -> Speaker {
    Speaker {
        id: String::new(),
        name: name.to_owned(),
        agent_id: "codex-acp".to_owned(),
        options: json!({}),
        role: format!("argues as {name}"),
        conversation_id: None,
    }
}

#[tokio::test]
async fn a_discussion_is_checked_and_kept_without_starting_agents() {
    let core = TestCore::start("discussion").await;
    let new = |members: Vec<Speaker>, rounds: u32| {
        NewDiscussion::builder()
            .members(members)
            .chair(speaker("Chair"))
            .max_rounds(rounds)
            .build()
    };
    core.desktop
        .call(new(vec![speaker("Ann")], 3))
        .await
        .expect_err("too few members");
    core.desktop
        .call(new(vec![speaker("Ann"), speaker("Bo")], 6))
        .await
        .expect_err("too many rounds");
    core.desktop
        .call(new(vec![speaker("Ann"), speaker("chair")], 3))
        .await
        .expect_err("a member named as the chair");
    let mut unknown = speaker("Bo");
    unknown.agent_id = "nobody".to_owned();
    core.desktop
        .call(new(vec![speaker("Ann"), unknown], 3))
        .await
        .expect_err("an unknown agent");

    let conversation = core
        .desktop
        .call(new(vec![speaker("Ann"), speaker("Bo")], 2))
        .await
        .expect("created");
    assert_eq!(conversation.kind, ConversationKind::Discussion);
    let discussion = core
        .desktop
        .call(GetDiscussion {
            conversation_id: conversation.id.clone(),
        })
        .await
        .expect("kept");
    assert_eq!(discussion.max_rounds, 2);
    assert!(discussion.topic.is_empty());
    // Ids are the core's; speakers get their conversations when they
    // first speak.
    let speakers: Vec<&Speaker> = discussion
        .members
        .iter()
        .chain(std::iter::once(&discussion.chair))
        .collect();
    assert!(speakers.iter().all(|s| !s.id.is_empty()));
    assert!(speakers.iter().all(|s| s.conversation_id.is_none()));
    // A plain chat is no discussion; cancelling a resting one is a no-op.
    let chat = core.chat(None, None, json!({})).await;
    core.desktop
        .call(GetDiscussion {
            conversation_id: chat.id,
        })
        .await
        .expect_err("not a discussion");
    core.desktop
        .call(CancelTurn {
            conversation_id: conversation.id,
        })
        .await
        .expect("nothing to cancel");
    core.stop().await;
}
