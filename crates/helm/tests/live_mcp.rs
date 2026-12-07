//! The real `codex-acp` calling Helm's tools through `helm mcp`
//! (`docs/specs/M5-agents.md` §2, steps 5.4a-5.4g).
//!
//! Needs the network (npx fetches the adapter) and a local Codex login.

use std::time::Duration;

use helm_client::CoreClient;
use helm_core::CoreServer;
use helm_daemon::Server;
use helm_protocol::HelmPaths;
use helm_protocol::core::{
    CancelTurn, ClientKind, CoreEndpoint, CoreEvent, GetTeamRun,
    ListAgentCalls, ListChatItems, ListConversations, ListTodos,
    RespondPermission, RpcNotification, SaveProfile, SaveTeam, SendMessage,
    StartMode, StartTask,
};
use helm_protocol::delegation::{CallResult, CallState};
use helm_protocol::discussion::{NewDiscussion, Speaker, Speech};
use helm_protocol::model::{
    ChatContent, ChatItem, ConversationId, ConversationKind, NewConversation,
    NewProject, NewTask, PermissionItem, StopReason, TaskId, TaskStatus,
    TurnEnd,
};
use helm_protocol::team::{TeamMember, TeamRunState};
use helm_protocol::todo::TodoOwner;
use helm_store::Store;
use tokio::sync::{mpsc, oneshot};

/// Longest the turn may take.
const TURN: Duration = Duration::from_secs(240);
/// Longest a team may take to carry out its task.
const TEAM_TASK: Duration = Duration::from_secs(900);

/// Allows what `asked` asks for in the conversation of `item`.
async fn allow(client: &CoreClient, item: &ChatItem, asked: &PermissionItem) {
    let allow = asked
        .options
        .iter()
        .find(|option| option.kind.starts_with("allow"))
        .expect("an allow option");
    client
        .call(RespondPermission {
            conversation_id: item.conversation_id.clone(),
            request_id: asked.request_id.clone(),
            option_id: Some(allow.option_id.clone()),
        })
        .await
        .expect("answered");
}

/// Sends `text` to `chat`, allows any permission the agent asks for and
/// waits for the turn's end; the end and the agent's last message.
async fn turn(
    client: &CoreClient,
    events: &mut mpsc::UnboundedReceiver<RpcNotification>,
    chat: &ConversationId,
    text: &str,
) -> (TurnEnd, String) {
    client
        .call(
            SendMessage::builder()
                .conversation_id(chat.clone())
                .text(text)
                .build(),
        )
        .await
        .expect("turn starts");
    turn_end(client, events, chat).await
}

/// Allows any permission `chat`'s agent asks for until a turn of it
/// ends; the end and the agent's last message.
async fn turn_end(
    client: &CoreClient,
    events: &mut mpsc::UnboundedReceiver<RpcNotification>,
    chat: &ConversationId,
) -> (TurnEnd, String) {
    let mut reply = String::new();
    let end = tokio::time::timeout(TURN, async {
        loop {
            let notification = events.recv().await.expect("core connected");
            let Ok(CoreEvent::ChatItem(item)) =
                CoreEvent::try_from(notification)
            else {
                continue;
            };
            if item.conversation_id != *chat {
                continue;
            }
            match ChatContent::try_from(&item) {
                Ok(ChatContent::AgentMessage { text }) => reply = text,
                Ok(ChatContent::Permission(asked))
                    if asked.outcome.is_none() =>
                {
                    allow(client, &item, &asked).await;
                }
                Ok(ChatContent::TurnEnd(end)) => return end,
                _ => {}
            }
        }
    })
    .await
    .expect("the turn ended in time");
    (end, reply)
}

/// Allows any permission any agent asks for until task `task` waits for
/// review.
async fn until_review(
    client: &CoreClient,
    events: &mut mpsc::UnboundedReceiver<RpcNotification>,
    task: &TaskId,
) {
    tokio::time::timeout(TEAM_TASK, async {
        loop {
            let notification = events.recv().await.expect("core connected");
            match CoreEvent::try_from(notification) {
                Ok(CoreEvent::TaskChanged(changed))
                    if changed.id == *task
                        && changed.status == TaskStatus::Review =>
                {
                    return;
                }
                Ok(CoreEvent::ChatItem(item)) => {
                    let Ok(ChatContent::Permission(asked)) =
                        ChatContent::try_from(&item)
                    else {
                        continue;
                    };
                    if asked.outcome.is_none() {
                        allow(client, &item, &asked).await;
                    }
                }
                _ => {}
            }
        }
    })
    .await
    .expect("the team finished in time");
}

/// Allows any permission any agent asks for until discussion `chat`
/// records a speech that `wanted` accepts; that speech.
async fn until_speech(
    client: &CoreClient,
    events: &mut mpsc::UnboundedReceiver<RpcNotification>,
    chat: &ConversationId,
    wanted: impl Fn(&Speech) -> bool,
) -> Speech {
    tokio::time::timeout(TEAM_TASK, async {
        loop {
            let notification = events.recv().await.expect("core connected");
            let Ok(CoreEvent::ChatItem(item)) =
                CoreEvent::try_from(notification)
            else {
                continue;
            };
            match ChatContent::try_from(&item) {
                Ok(ChatContent::Speech(speech))
                    if item.conversation_id == *chat && wanted(&speech) =>
                {
                    return speech;
                }
                Ok(ChatContent::Permission(asked))
                    if asked.outcome.is_none() =>
                {
                    allow(client, &item, &asked).await;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("the speech came in time")
}

/// The first 100 chat items of `chat`.
async fn items_of(client: &CoreClient, chat: &ConversationId) -> Vec<ChatItem> {
    client
        .call(ListChatItems {
            conversation_id: chat.clone(),
            after: None,
            before: None,
            limit: 100,
        })
        .await
        .expect("items")
}

/// A codex speaker called `name`, arguing for `role`.
fn speaker(name: &str, role: &str) -> Speaker {
    Speaker {
        id: String::new(),
        name: name.to_owned(),
        agent_id: "codex-acp".to_owned(),
        options: serde_json::json!({}),
        role: role.to_owned(),
        conversation_id: None,
    }
}

/// A codex team member called `name`, doing `role`.
fn member(name: &str, role: &str, read_only: bool) -> TeamMember {
    TeamMember {
        id: String::new(),
        name: name.to_owned(),
        profile_id: None,
        agent_id: "codex-acp".to_owned(),
        options: serde_json::json!({}),
        role: role.to_owned(),
        read_only,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn codex_keeps_todos_through_helm_mcp() {
    // `RUST_LOG=helm_core=info` shows the session's lifecycle.
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_test_writer()
        .try_init();
    let home = std::env::temp_dir()
        .join(format!("helm-live-mcp-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    let work = home.join("work");
    std::fs::create_dir_all(&work).expect("work dir");
    let paths = HelmPaths::new(&home);
    let daemon = Server::bind(&paths.daemon_socket(), "test")
        .await
        .expect("daemon binds");
    let (stop_daemon, daemon_stopped) = oneshot::channel::<()>();
    let daemon_served = tokio::spawn(daemon.run(async {
        let _ = daemon_stopped.await;
    }));
    let core = CoreServer::bind(&paths, "test")
        .await
        .expect("core binds")
        .mcp_command(env!("CARGO_BIN_EXE_helm"));
    let store = Store::open(&paths.database()).await.expect("store opens");
    let (stop_core, core_stopped) = oneshot::channel::<()>();
    let core_served = tokio::spawn(core.run(store, async {
        let _ = core_stopped.await;
    }));

    let endpoint: CoreEndpoint = serde_json::from_slice(
        &std::fs::read(paths.core_file()).expect("core.json"),
    )
    .expect("parses");
    let (client, mut events) =
        CoreClient::connect(&endpoint, ClientKind::Desktop)
            .await
            .expect("connects");
    let project = client
        .call(NewProject {
            path: work.clone(),
            name: "work".into(),
            color: None,
        })
        .await
        .expect("project");
    let chat = client
        .call(
            NewConversation::builder()
                .kind(ConversationKind::Chat)
                .project_id(project.id.clone())
                .agent_id("codex-acp")
                .build(),
        )
        .await
        .expect("chat");
    let (end, _) = turn(
        &client,
        &mut events,
        &chat.id,
        "Call the todo_add tool of the helm MCP server once: title \"Ship\", \
         one item \"Write the notes\" for the user. Do nothing else, then \
         reply with the word todo-ok.",
    )
    .await;
    assert_eq!(end.stop_reason, StopReason::EndTurn, "{end:?}");

    let groups = client
        .call(ListTodos {
            conversation_id: chat.id.clone(),
        })
        .await
        .expect("to-dos");
    let group = groups.first().expect("codex added a group");
    assert_eq!(group.title, "Ship");
    let item = group.items.first().expect("an item");
    assert_eq!(item.text, "Write the notes");
    assert_eq!(item.owner, TodoOwner::User);

    // 5.4b: a command run through Helm's terminal, its output read back;
    // 42 is only printed if a shell ran it.
    let (end, reply) = turn(
        &client,
        &mut events,
        &chat.id,
        "Call the terminal_run tool of the helm MCP server once with the \
         command: echo term-ok-$((40+2)) . Then reply with exactly the line \
         it printed, nothing else.",
    )
    .await;
    assert_eq!(end.stop_reason, StopReason::EndTurn, "{end:?}");
    assert!(reply.contains("term-ok-42"), "reply: {reply:?}");

    // 5.4c: a chat started as a profile follows its role; the brief goes
    // to the agent but never into the chat.
    let profile = client
        .call(
            SaveProfile::builder()
                .name("Fruit")
                .instructions(
                    "End every reply with the exact token PINEAPPLE-7 on its \
                     own line.",
                )
                .agent_id("codex-acp")
                .build(),
        )
        .await
        .expect("profile saved");
    let mut new = NewConversation::builder()
        .kind(ConversationKind::Chat)
        .agent_id("codex-acp")
        .profile_id(profile.id)
        .build();
    new.project_id = Some(project.id.clone());
    let as_profile = client.call(new).await.expect("chat as profile");
    let asked = "Reply with one short greeting.";
    let (end, reply) = turn(&client, &mut events, &as_profile.id, asked).await;
    assert_eq!(end.stop_reason, StopReason::EndTurn, "{end:?}");
    assert!(reply.contains("PINEAPPLE-7"), "reply: {reply:?}");
    let items = client
        .call(ListChatItems {
            conversation_id: as_profile.id,
            after: None,
            before: None,
            limit: 100,
        })
        .await
        .expect("items");
    let said: Vec<String> = items
        .iter()
        .filter_map(|item| match ChatContent::try_from(item) {
            Ok(ChatContent::UserMessage { text, .. }) => Some(text),
            _ => None,
        })
        .collect();
    assert_eq!(said, [asked]);

    // 5.4e: a plain chat delegates a read-only subtask; its result comes
    // back as a message and the chat goes on with it.
    let mut new = NewConversation::builder()
        .kind(ConversationKind::Chat)
        .agent_id("codex-acp")
        .build();
    new.project_id = Some(project.id);
    let parent = client.call(new).await.expect("parent chat");
    let (end, _) = turn(
        &client,
        &mut events,
        &parent.id,
        "Call the agent_dispatch tool of the helm MCP server once with \
         agent_id \"codex-acp\", ref \"mango\" and instruction \"Reply with \
         exactly the word MANGO-31 and nothing else.\" Then end your turn \
         without waiting. When the delegation result comes back, reply \
         with: GOT <the word the subtask replied>.",
    )
    .await;
    assert_eq!(end.stop_reason, StopReason::EndTurn, "{end:?}");
    // The result arrives as the next message and starts the next turn.
    let (end, reply) = turn_end(&client, &mut events, &parent.id).await;
    assert_eq!(end.stop_reason, StopReason::EndTurn, "{end:?}");
    assert!(reply.contains("GOT MANGO-31"), "reply: {reply:?}");
    let calls = client
        .call(ListAgentCalls {
            parent_id: parent.id.clone(),
        })
        .await
        .expect("calls");
    let [call] = calls.as_slice() else {
        panic!("one delegation: {calls:?}");
    };
    assert_eq!(call.state, CallState::Completed, "{call:?}");
    assert!(call.read_only && call.delivered);
    assert!(
        call.result
            .as_deref()
            .is_some_and(|r| r.contains("MANGO-31")),
        "{call:?}"
    );
    let items = client
        .call(ListChatItems {
            conversation_id: parent.id,
            after: None,
            before: None,
            limit: 200,
        })
        .await
        .expect("items");
    assert!(items.iter().any(|item| matches!(
        ChatContent::try_from(item),
        Ok(ChatContent::UserMessage { text, .. })
            if CallResult::read_all(&text).is_some()
    )));

    // 5.4f: a team carries out a task in its worktree: the leader hands
    // the writer the change and the checker the check, then finishes.
    let repo = home.join("repo");
    std::fs::create_dir_all(&repo).expect("repo dir");
    std::fs::write(repo.join("README.md"), "team test\n").expect("readme");
    for args in [
        &["init", "-q", "-b", "main"][..],
        &["add", "."],
        &[
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-qm",
            "start",
        ],
    ] {
        let status = std::process::Command::new("git")
            .args(args)
            .current_dir(&repo)
            .status()
            .expect("git runs");
        assert!(status.success(), "git {args:?}");
    }
    let repo_project = client
        .call(NewProject {
            path: repo,
            name: "repo".into(),
            color: None,
        })
        .await
        .expect("project");
    let team = client
        .call(
            SaveTeam::builder()
                .name("Pair")
                .instructions("Keep every change as small as asked.")
                .leader(member("Lead", "plans and hands out work", true))
                .members(vec![
                    member("Writer", "creates and edits files", false),
                    member("Checker", "reads files and confirms them", true),
                ])
                .build(),
        )
        .await
        .expect("team saved");
    let task = client
        .call(
            NewTask::builder()
                .project_id(repo_project.id)
                .title("Add team.txt")
                .body(
                    "Create a file team.txt in the repository root whose only \
                     content is the line TEAM-OK. Hand the Writer the change, \
                     then hand the Checker a check that team.txt holds \
                     exactly TEAM-OK, then call team_finish.",
                )
                .agent_id("codex-acp")
                .team_id(Some(team.id.clone()))
                .build(),
        )
        .await
        .expect("task");
    client
        .call(StartTask {
            id: task.id.clone(),
            mode: StartMode::Direct,
        })
        .await
        .expect("task starts");
    until_review(&client, &mut events, &task.id).await;
    let run = client
        .call(GetTeamRun {
            task_id: task.id.clone(),
        })
        .await
        .expect("run")
        .expect("the task has a run");
    assert_eq!(run.state, TeamRunState::Review, "{run:?}");
    assert!(run.summary.is_some());
    let works = client
        .call(ListAgentCalls {
            parent_id: run.conversation_id.clone(),
        })
        .await
        .expect("works");
    let done = |name: &str| {
        works.iter().any(|work| {
            work.call_ref.starts_with(name)
                && work.state == CallState::Completed
        })
    };
    assert!(done("Writer") && done("Checker"), "{works:?}");
    let store = Store::open(&paths.database()).await.expect("store");
    let leader = store
        .conversation(&run.conversation_id)
        .await
        .expect("read")
        .expect("the leader");
    let worktree = leader.worktree.expect("a worktree");
    let written = std::fs::read_to_string(
        std::path::Path::new(&worktree).join("team.txt"),
    )
    .expect("the writer made team.txt");
    assert_eq!(written.trim(), "TEAM-OK");

    // 5.4g: two members and a chair talk a topic over in one round; the
    // chair sums it up. Then an `@` asks one member alone.
    let discussion = client
        .call(
            NewDiscussion::builder()
                .members(vec![
                    speaker("Ann", "prefers tabs"),
                    speaker("Bo", "prefers spaces"),
                ])
                .chair(speaker("Chair", "keeps it fair"))
                .max_rounds(1)
                .build(),
        )
        .await
        .expect("discussion");
    client
        .call(
            SendMessage::builder()
                .conversation_id(discussion.id.clone())
                .text(
                    "Tabs or spaces for indentation? One short paragraph each.",
                )
                .build(),
        )
        .await
        .expect("cycle starts");
    // A word after the only round started comes too late for it: one
    // more cycle takes it up, so two summaries come.
    until_speech(&client, &mut events, &discussion.id, |s| s.round == Some(1))
        .await;
    client
        .call(
            SendMessage::builder()
                .conversation_id(discussion.id.clone())
                .text("Also say which one you would pick for YAML files.")
                .build(),
        )
        .await
        .expect("late word");
    for _ in 0..2 {
        let summary =
            until_speech(&client, &mut events, &discussion.id, |s| s.summary)
                .await;
        assert_eq!(summary.name, "Chair");
        assert!(!summary.text.trim().is_empty());
    }
    let items = items_of(&client, &discussion.id).await;
    let mut spoke: Vec<String> = items
        .iter()
        .filter_map(|item| match ChatContent::try_from(item) {
            Ok(ChatContent::Speech(s)) if s.round == Some(1) => Some(s.name),
            _ => None,
        })
        .collect();
    spoke.sort();
    assert_eq!(spoke, ["Ann", "Ann", "Bo", "Bo"]);
    client
        .call(
            SendMessage::builder()
                .conversation_id(discussion.id.clone())
                .text(
                    "@Ann reply with exactly the word ANN-OK and nothing else.",
                )
                .build(),
        )
        .await
        .expect("asked");
    let answer = until_speech(&client, &mut events, &discussion.id, |s| {
        s.round.is_none() && !s.summary
    })
    .await;
    assert_eq!(answer.name, "Ann");
    assert!(answer.text.contains("ANN-OK"), "{answer:?}");

    // Cancelling a cycle while its members answer stops it: the
    // discussion and every speaker rest, and no speech comes after.
    client
        .call(
            SendMessage::builder()
                .conversation_id(discussion.id.clone())
                .text("80 or 100 columns per line? Think it through carefully.")
                .build(),
        )
        .await
        .expect("third cycle starts");
    tokio::time::timeout(TURN, async {
        loop {
            let notification = events.recv().await.expect("core connected");
            if let Ok(CoreEvent::ChatItem(item)) =
                CoreEvent::try_from(notification)
                && item.conversation_id != discussion.id
                && item.kind == "user_message"
            {
                return;
            }
        }
    })
    .await
    .expect("a member got its prompt");
    client
        .call(CancelTurn {
            conversation_id: discussion.id.clone(),
        })
        .await
        .expect("cancelled");
    let speeches = |items: &[ChatItem]| {
        items.iter().filter(|item| item.kind == "speech").count()
    };
    let before = speeches(&items_of(&client, &discussion.id).await);
    tokio::time::timeout(TURN, async {
        loop {
            let all = client
                .call(ListConversations { project_id: None })
                .await
                .expect("conversations");
            let busy = all.iter().any(|c| {
                (c.id == discussion.id
                    || c.parent_id.as_ref() == Some(&discussion.id))
                    && c.status.is_busy()
            });
            if !busy {
                return;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    })
    .await
    .expect("everyone rests after the cancel");
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(
        speeches(&items_of(&client, &discussion.id).await),
        before,
        "no speech after the cancel"
    );

    let _ = stop_core.send(());
    core_served.await.expect("core stops");
    let _ = stop_daemon.send(());
    daemon_served.await.expect("daemon stops");
    let _ = std::fs::remove_dir_all(&home);
}
