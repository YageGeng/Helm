//! Conversations with the real `codex-acp`, through the core's WebSocket:
//! a turn, a refused permission and a core restart that the agent outlives
//! (`docs/specs/M2-session.md` §4).
//!
//! Needs the network (npx fetches the adapter) and a local Codex login.

use std::collections::BTreeMap;
use std::time::Duration;

use helm_client::CoreClient;
use helm_core::CoreServer;
use helm_daemon::Server;
use helm_protocol::HelmPaths;
use helm_protocol::core::RpcNotification;
use helm_protocol::core::{
    ClientKind, CoreEndpoint, CoreEvent, Delivery, ForkConversation, GetConfig,
    GetQueue, Handoff, ListChatItems, ListConversations, ListSchedules,
    NewSchedule, RespondPermission, SendMessage, SetConfig,
};
use helm_protocol::model::{
    ChatContent, ChatItem, ContextUsage, ConversationId, ConversationKind,
    NewConversation, NewProject, PermissionItem, StopReason, TurnEnd,
};
use helm_protocol::schedule::{RunStatus, ScheduleSpec, ScheduleTarget};
use helm_store::Store;
use tokio::sync::{mpsc, oneshot};

/// Longest one turn may take.
const TURN: Duration = Duration::from_secs(240);

/// A core serving `paths` until its stop is sent.
struct RunningCore {
    stop: oneshot::Sender<()>,
    served: tokio::task::JoinHandle<()>,
}

impl RunningCore {
    /// Binds and serves a core for `paths`.
    async fn start(paths: &HelmPaths) -> Self {
        let server = CoreServer::bind(paths, "test").await.expect("core binds");
        let store = Store::open(&paths.database()).await.expect("store opens");
        let (stop, stopped) = oneshot::channel::<()>();
        let served = tokio::spawn(server.run(store, async {
            let _ = stopped.await;
        }));
        Self { stop, served }
    }

    /// Stops the core and waits for it.
    async fn stop(self) {
        let _ = self.stop.send(());
        self.served.await.expect("core task ends");
    }
}

/// A client and the chat items its notifications carried, by seq.
struct Watcher {
    client: CoreClient,
    notifications: mpsc::UnboundedReceiver<RpcNotification>,
    conversation_id: ConversationId,
    items: BTreeMap<i64, ChatItem>,
    /// The last context usage told for this conversation.
    context: Option<ContextUsage>,
}

impl Watcher {
    /// Connects a desktop client to the core of `paths`.
    async fn connect(
        paths: &HelmPaths,
        conversation_id: ConversationId,
    ) -> Self {
        let bytes = std::fs::read(paths.core_file()).expect("core.json");
        let endpoint: CoreEndpoint =
            serde_json::from_slice(&bytes).expect("core.json parses");
        let (client, notifications) =
            CoreClient::connect(&endpoint, ClientKind::Desktop)
                .await
                .expect("client connects");
        Self {
            client,
            notifications,
            conversation_id,
            items: BTreeMap::new(),
            context: None,
        }
    }

    /// Takes notifications until `done` holds for an item of this
    /// conversation; returns that item.
    async fn until(&mut self, done: impl Fn(&ChatContent) -> bool) -> ChatItem {
        let wait = async {
            loop {
                let notification = self
                    .notifications
                    .recv()
                    .await
                    .expect("core stays connected");
                let item = match CoreEvent::try_from(notification) {
                    Ok(CoreEvent::ChatItem(item)) => item,
                    Ok(CoreEvent::ContextUsage(context))
                        if context.conversation_id == self.conversation_id =>
                    {
                        self.context = Some(context);
                        continue;
                    }
                    _ => continue,
                };
                if item.conversation_id != self.conversation_id {
                    continue;
                }
                self.items.insert(item.seq, item.clone());
                if ChatContent::try_from(&item)
                    .is_ok_and(|content| done(&content))
                {
                    return item;
                }
            }
        };
        tokio::time::timeout(TURN, wait)
            .await
            .expect("the agent answered in time")
    }

    /// Sends `text` and waits for its turn to end.
    async fn turn(&mut self, text: &str) -> TurnEnd {
        self.client
            .call(
                SendMessage::builder()
                    .conversation_id(self.conversation_id.clone())
                    .text(text)
                    .build(),
            )
            .await
            .expect("turn starts");
        self.turn_end().await
    }

    /// Waits for the next turn end.
    async fn turn_end(&mut self) -> TurnEnd {
        let item = self
            .until(|content| matches!(content, ChatContent::TurnEnd(_)))
            .await;
        let Ok(ChatContent::TurnEnd(end)) = ChatContent::try_from(&item) else {
            unreachable!("until returned a turn end");
        };
        end
    }

    /// The text of the last agent message seen.
    fn last_reply(&self) -> String {
        self.items
            .values()
            .rev()
            .find_map(|item| match ChatContent::try_from(item) {
                Ok(ChatContent::AgentMessage { text }) => Some(text),
                _ => None,
            })
            .unwrap_or_default()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn codex_conversation_through_the_core() {
    // `RUST_LOG=helm_core=info` shows the session's lifecycle.
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_test_writer()
        .try_init();
    let home = std::env::temp_dir()
        .join(format!("helm-core-session-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    let work = home.join("work");
    std::fs::create_dir_all(&work).expect("work dir");
    let paths = HelmPaths::new(home);

    let daemon = Server::bind(&paths.daemon_socket(), "test")
        .await
        .expect("daemon binds");
    let (stop_daemon, daemon_stopped) = oneshot::channel::<()>();
    let daemon_served = tokio::spawn(daemon.run(async {
        let _ = daemon_stopped.await;
    }));
    let core = RunningCore::start(&paths).await;

    // Seed: a project in `work` and a read-only Codex conversation, so
    // writing a file needs permission.
    let mut seed =
        Watcher::connect(&paths, ConversationId(String::new())).await;
    let project = seed
        .client
        .call(NewProject {
            path: work.clone(),
            name: "work".into(),
            color: None,
        })
        .await
        .expect("project");
    let conversation = seed
        .client
        .call(
            NewConversation::builder()
                .kind(ConversationKind::Chat)
                .project_id(project.id)
                .agent_id("codex-acp")
                .title("pong")
                .options(serde_json::json!({ "mode": "read-only" }))
                .build(),
        )
        .await
        .expect("conversation");
    seed.conversation_id = conversation.id.clone();
    let mut watcher = seed;

    // 0. Settings: the agent offers them once its session starts, the kept
    //    mode is applied, and a new choice is applied and kept.
    let offered = watcher
        .client
        .call(GetConfig {
            conversation_id: conversation.id.clone(),
        })
        .await
        .expect("settings offered");
    let current = |options: &[helm_protocol::model::ConfigOption], id: &str| {
        options
            .iter()
            .find(|option| option.id == id)
            .map(|option| option.current.clone())
    };
    assert_eq!(current(&offered, "mode").as_deref(), Some("read-only"));
    let effort = offered
        .iter()
        .find(|option| option.category.as_deref() == Some("thought_level"))
        .expect("codex offers a reasoning effort");
    let low = effort
        .choices
        .iter()
        .find(|choice| choice.value != effort.current)
        .expect("another effort")
        .value
        .clone();
    let changed = watcher
        .client
        .call(SetConfig {
            conversation_id: conversation.id.clone(),
            config_id: effort.id.clone(),
            value: low.clone(),
        })
        .await
        .expect("effort changed");
    assert_eq!(current(&changed, &effort.id), Some(low.clone()));
    let kept = watcher
        .client
        .call(ListConversations {
            project_id: conversation.project_id.clone(),
        })
        .await
        .expect("conversations");
    assert_eq!(
        kept.first()
            .and_then(|c| c.options.get(&effort.id))
            .and_then(|v| v.as_str()),
        Some(low.as_str()),
        "the choice is kept"
    );

    // 1. One turn: the reply streams in and is stored as it was sent.
    let end = watcher.turn("Reply with exactly: pong").await;
    assert_eq!(end.stop_reason, StopReason::EndTurn, "first turn: {end:?}");
    assert!(
        watcher.last_reply().to_lowercase().contains("pong"),
        "reply: {:?}",
        watcher.last_reply()
    );
    let stored = watcher
        .client
        .call(ListChatItems {
            conversation_id: conversation.id.clone(),
            after: Some(0),
            before: None,
            limit: 500,
        })
        .await
        .expect("items");
    assert_eq!(stored, watcher.items.values().cloned().collect::<Vec<_>>());
    // Its token use is recorded, and the context window was told.
    let usage = Store::open(&paths.database())
        .await
        .expect("store opens beside the core")
        .usage_of(&conversation.id)
        .await
        .expect("usage");
    assert!(
        usage.first().is_some_and(|turn| turn.input_tokens > 0
            && turn.output_tokens > 0),
        "usage: {usage:?}"
    );
    assert!(
        watcher
            .context
            .as_ref()
            .is_some_and(|c| c.used > 0 && c.size > 0),
        "context: {:?}",
        watcher.context
    );

    // 2. A write in read-only mode asks first; refusing it ends the turn
    //    normally and leaves no file.
    // The model may decline on its own instead of asking; ask again then.
    let mut asked = None;
    for attempt in 1..=3 {
        watcher
            .client
            .call(
                SendMessage::builder()
                    .conversation_id(conversation.id.clone())
                    .text(
                        "Run this exact shell command now, without asking me \
                         first: touch helm-probe.txt",
                    )
                    .build(),
            )
            .await
            .expect("write turn starts");
        let item = watcher
            .until(|content| {
                matches!(
                    content,
                    ChatContent::Permission(_) | ChatContent::TurnEnd(_)
                )
            })
            .await;
        if matches!(
            ChatContent::try_from(&item),
            Ok(ChatContent::Permission(_))
        ) {
            asked = Some(item);
            break;
        }
        eprintln!(
            "attempt {attempt}: the turn ended without asking: {:?}",
            watcher.last_reply()
        );
    }
    let asked = asked.expect("codex asked permission within 3 attempts");
    let Ok(ChatContent::Permission(request)) = ChatContent::try_from(&asked)
    else {
        unreachable!("the loop kept a permission");
    };
    let refuse = request
        .options
        .iter()
        .find(|option| option.kind.starts_with("reject"))
        .expect("a reject option");
    watcher
        .client
        .call(RespondPermission {
            conversation_id: conversation.id.clone(),
            request_id: request.request_id.clone(),
            option_id: Some(refuse.option_id.clone()),
        })
        .await
        .expect("answer accepted");
    let end = watcher.turn_end().await;
    assert_eq!(
        end.stop_reason,
        StopReason::EndTurn,
        "refused turn: {end:?}"
    );
    let answered: PermissionItem =
        match watcher.items.get(&asked.seq).map(ChatContent::try_from) {
            Some(Ok(ChatContent::Permission(item))) => item,
            other => unreachable!("permission item changed kind: {other:?}"),
        };
    assert!(answered.outcome.is_some(), "the answer is recorded");
    assert!(
        !work.join("helm-probe.txt").exists(),
        "the refused write happened"
    );

    // 3. A new core reattaches to the agent the daemon kept and loads the
    //    session, so the conversation goes on.
    drop(watcher);
    core.stop().await;
    let core = RunningCore::start(&paths).await;
    let mut watcher = Watcher::connect(&paths, conversation.id.clone()).await;
    let end = watcher
        .turn(
            "What single word did you reply with in your very first message? \
             Answer with that word only.",
        )
        .await;
    assert_eq!(
        end.stop_reason,
        StopReason::EndTurn,
        "after restart: {end:?}"
    );
    assert!(
        watcher.last_reply().to_lowercase().contains("pong"),
        "recall: {:?}",
        watcher.last_reply()
    );

    // 4. Handing over: a file of what was said, and a new conversation of
    //    the same project whose first message points at it; the new agent
    //    reads it and knows what the first one said.
    let to = watcher
        .client
        .call(Handoff {
            conversation_id: conversation.id.clone(),
            agent_id: "codex-acp".into(),
            note: Some(
                "Then reply with only the single word the user asked the \
                 earlier agent to reply with exactly."
                    .into(),
            ),
        })
        .await
        .expect("handed over");
    assert_eq!(to.project_id, conversation.project_id);
    assert_ne!(to.id, conversation.id);
    let from = watcher
        .client
        .call(ListConversations {
            project_id: conversation.project_id.clone(),
        })
        .await
        .expect("conversations")
        .into_iter()
        .find(|c| c.id == conversation.id)
        .expect("the handed-over conversation");
    assert_eq!(to.options, from.options, "the same agent keeps settings");
    let mut taker = Watcher::connect(&paths, to.id.clone()).await;
    let end = taker.turn_end().await;
    assert_eq!(
        end.stop_reason,
        StopReason::EndTurn,
        "handoff turn: {end:?}"
    );
    // Sent before this client connected: read it from the log.
    let first = taker
        .client
        .call(ListChatItems {
            conversation_id: to.id.clone(),
            after: Some(0),
            before: None,
            limit: 500,
        })
        .await
        .expect("items")
        .iter()
        .find_map(|item| match ChatContent::try_from(item) {
            Ok(ChatContent::UserMessage { text, .. }) => Some(text),
            _ => None,
        })
        .expect("the handoff message was sent");
    let file = paths
        .handoffs()
        .read_dir()
        .expect("handoffs folder")
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .find(|path| first.contains(&path.display().to_string()))
        .expect("the first message names the handoff file");
    let written = std::fs::read_to_string(&file).expect("handoff file");
    assert!(
        written.contains("## 用户")
            && written.contains("Reply with exactly: pong"),
        "handoff file: {written}"
    );
    assert!(
        taker.last_reply().to_lowercase().contains("pong"),
        "taker: {:?}",
        taker.last_reply()
    );
    drop(taker);

    // 5. Steering: a message sent into a running turn is taken into it,
    //    and the reply shows it (§5.2).
    let steered = watcher
        .client
        .call(
            NewConversation::builder()
                .kind(ConversationKind::Chat)
                .project_id(conversation.project_id.clone().expect("project"))
                .agent_id("codex-acp")
                .title("steer")
                .build(),
        )
        .await
        .expect("conversation");
    let mut steerer = Watcher::connect(&paths, steered.id.clone()).await;
    steerer
        .client
        .call(
            SendMessage::builder()
                .conversation_id(steered.id.clone())
                .text(
                    "Count from 1 to 40, one number per line, without any \
                     tools.",
                )
                .build(),
        )
        .await
        .expect("turn starts");
    steerer
        .until(|content| matches!(content, ChatContent::AgentMessage { .. }))
        .await;
    let started = steerer
        .client
        .call(
            SendMessage::builder()
                .conversation_id(steered.id.clone())
                .text("Also end your reply with the single word banana.")
                .delivery(Delivery::Steer)
                .build(),
        )
        .await
        .expect("steered");
    assert!(started.queued_id.is_none(), "steer was queued: {started:?}");
    let end = steerer.turn_end().await;
    assert_eq!(end.stop_reason, StopReason::EndTurn, "steer: {end:?}");
    if !steerer.last_reply().to_lowercase().contains("banana") {
        // The turn ended before the steer: it went as a turn of its own.
        steerer.turn_end().await;
    }
    assert!(
        steerer.last_reply().to_lowercase().contains("banana"),
        "steered reply: {:?}",
        steerer.last_reply()
    );

    // 6. Forking before a later message: the fork's agent knows what came
    //    before it, not the message itself.
    let end = steerer.turn("Reply with exactly: kiwi").await;
    assert_eq!(end.stop_reason, StopReason::EndTurn, "kiwi: {end:?}");
    let items = steerer
        .client
        .call(ListChatItems {
            conversation_id: steered.id.clone(),
            after: Some(0),
            before: None,
            limit: 500,
        })
        .await
        .expect("items");
    let (seq, cursor) = items
        .iter()
        .find_map(|item| match ChatContent::try_from(item) {
            Ok(ChatContent::UserMessage {
                text, fork_cursor, ..
            }) if text.contains("kiwi") => Some((item.seq, fork_cursor)),
            _ => None,
        })
        .expect("the kiwi message");
    assert!(cursor.is_some(), "codex names a fork point before it");
    drop(steerer);
    let fork = watcher
        .client
        .call(ForkConversation {
            conversation_id: steered.id.clone(),
            seq,
        })
        .await
        .expect("forked");
    assert_ne!(fork.id, steered.id);
    let copied = watcher
        .client
        .call(ListChatItems {
            conversation_id: fork.id.clone(),
            after: Some(0),
            before: None,
            limit: 500,
        })
        .await
        .expect("fork items");
    assert!(
        !copied.is_empty() && copied.iter().all(|item| item.seq < seq),
        "fork copies only what came before: {copied:?}"
    );
    let mut forker = Watcher::connect(&paths, fork.id.clone()).await;
    let end = forker
        .turn(
            "List every fruit word that appears in this conversation so far, \
             lowercase, comma separated, nothing else.",
        )
        .await;
    assert_eq!(end.stop_reason, StopReason::EndTurn, "fork: {end:?}");
    let reply = forker.last_reply().to_lowercase();
    assert!(
        reply.contains("banana") && !reply.contains("kiwi"),
        "fork remembers: {reply:?}"
    );
    drop(forker);

    // 7. A message scheduled once, coming due while a turn runs, waits in
    //    the queue and then runs as a turn of its own
    //    (`docs/specs/M5-overview-schedules.md` §4.4).
    let scheduled = watcher
        .client
        .call(
            NewConversation::builder()
                .kind(ConversationKind::Chat)
                .project_id(conversation.project_id.clone().expect("project"))
                .agent_id("codex-acp")
                .title("scheduled")
                .build(),
        )
        .await
        .expect("conversation");
    let mut planner = Watcher::connect(&paths, scheduled.id.clone()).await;
    planner
        .client
        .call(
            SendMessage::builder()
                .conversation_id(scheduled.id.clone())
                .text(
                    "Count from 1 to 120, one number per line, without any \
                     tools.",
                )
                .build(),
        )
        .await
        .expect("turn starts");
    planner
        .until(|content| matches!(content, ChatContent::AgentMessage { .. }))
        .await;
    let once = planner
        .client
        .call(NewSchedule {
            title: String::new(),
            spec: ScheduleSpec::Once {
                at: helm_store::now_ms() + 1_000,
            },
            target: ScheduleTarget::Message {
                conversation_id: scheduled.id.clone(),
                text: "Reply with exactly: scheduled-ok".into(),
            },
        })
        .await
        .expect("schedule created");
    let run = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let listed = planner.client.call(ListSchedules {}).await.unwrap();
            let held = listed.into_iter().find(|s| s.id == once.id);
            if let Some(run) = held.and_then(|s| s.last_run) {
                return run;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("the schedule ran within 10 seconds");
    assert_eq!(run.status, RunStatus::Started, "scheduled: {run:?}");
    let queue = planner
        .client
        .call(GetQueue {
            conversation_id: scheduled.id.clone(),
        })
        .await
        .expect("queue");
    assert_eq!(queue.items.len(), 1, "queued behind the turn: {queue:?}");
    let end = planner.turn_end().await;
    assert_eq!(end.stop_reason, StopReason::EndTurn, "counting: {end:?}");
    let end = planner.turn_end().await;
    assert_eq!(end.stop_reason, StopReason::EndTurn, "scheduled: {end:?}");
    assert!(
        planner.last_reply().contains("scheduled-ok"),
        "scheduled reply: {:?}",
        planner.last_reply()
    );
    drop(planner);

    core.stop().await;
    let _ = stop_daemon.send(());
    let _ = daemon_served.await;
}
