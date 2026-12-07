//! The core over its real WebSocket, through `CoreClient`.

use std::os::unix::fs::PermissionsExt;

use helm_client::{CoreClient, CoreClientError};
use helm_core::{CoreError, CoreServer};
use helm_protocol::HelmPaths;
use helm_protocol::core::{
    ClientKind, CoreEndpoint, GetQueue, ListConversations, ListProjects,
    MarkRead, RpcError, Unqueue,
};
use helm_protocol::model::{ConversationKind, NewConversation, NewProject};
use helm_store::Store;
use tokio::sync::oneshot;

/// A core serving a fresh home named after the test.
struct TestCore {
    paths: HelmPaths,
    stop: oneshot::Sender<()>,
    served: tokio::task::JoinHandle<()>,
}

impl TestCore {
    /// Starts a core in a new temporary home.
    async fn start(name: &str) -> Self {
        let home = std::env::temp_dir()
            .join(format!("helm-core-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        Self::serve(HelmPaths::new(home)).await
    }

    /// Starts a core in `paths`' home as it is, for a restart.
    async fn serve(paths: HelmPaths) -> Self {
        let server =
            CoreServer::bind(&paths, "test").await.expect("core binds");
        let store = Store::open(&paths.database()).await.expect("store opens");
        let (stop, stopped) = oneshot::channel::<()>();
        let served = tokio::spawn(server.run(store, async {
            let _ = stopped.await;
        }));
        Self {
            paths,
            stop,
            served,
        }
    }

    /// What `core.json` says.
    fn endpoint(&self) -> CoreEndpoint {
        let bytes =
            std::fs::read(self.paths.core_file()).expect("core.json exists");
        serde_json::from_slice(&bytes).expect("core.json parses")
    }

    /// Stops the core and waits until it has cleaned up.
    async fn stop(self) {
        let _ = self.stop.send(());
        self.served.await.expect("core task ends");
    }
}

#[tokio::test]
async fn endpoint_file_is_private_and_removed_on_exit() {
    let core = TestCore::start("endpoint").await;
    let file = core.paths.core_file();
    let mode = std::fs::metadata(&file).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    assert_eq!(core.endpoint().pid, std::process::id());
    assert_eq!(core.endpoint().token.len(), 64);

    // A second core sees the first one and stands down.
    let second = CoreServer::bind(&core.paths, "test").await;
    assert!(matches!(second, Err(CoreError::AlreadyRunning(_))));

    core.stop().await;
    assert!(!file.exists());
}

#[tokio::test]
async fn a_wrong_token_is_refused() {
    let core = TestCore::start("token").await;
    let mut endpoint = core.endpoint();
    endpoint.token = "0".repeat(64);
    let refused = CoreClient::connect(&endpoint, ClientKind::Desktop).await;
    assert!(matches!(refused, Err(CoreClientError::Connect(_))));
    core.stop().await;
}

#[tokio::test]
async fn requests_before_the_handshake_are_refused() {
    use futures::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;

    let core = TestCore::start("handshake").await;
    let endpoint = core.endpoint();
    let mut request = format!("ws://127.0.0.1:{}/", endpoint.port)
        .into_client_request()
        .unwrap();
    request.headers_mut().insert(
        "authorization",
        format!("Bearer {}", endpoint.token).parse().unwrap(),
    );
    let (mut socket, _) =
        tokio_tungstenite::connect_async(request).await.unwrap();
    socket
        .send(Message::text(
            r#"{"jsonrpc":"2.0","id":1,"method":"project.list","params":{}}"#,
        ))
        .await
        .unwrap();
    let Some(Ok(Message::Text(reply))) = socket.next().await else {
        unreachable!("the core answers with text");
    };
    let reply: serde_json::Value = serde_json::from_str(&reply).unwrap();
    assert_eq!(reply["id"], 1);
    assert_eq!(reply["error"]["code"], RpcError::HANDSHAKE_REQUIRED);
    core.stop().await;
}

#[tokio::test]
async fn projects_and_conversations_round_trip() {
    let core = TestCore::start("rpc").await;
    let (client, _notifications) =
        CoreClient::connect(&core.endpoint(), ClientKind::Desktop)
            .await
            .unwrap();
    assert_eq!(client.core().version, "test");

    let project = client
        .call(NewProject {
            path: "/work/helm".into(),
            name: "helm".into(),
            color: Some("blue".into()),
        })
        .await
        .unwrap();
    let projects = client.call(ListProjects {}).await.unwrap();
    assert_eq!(projects, vec![project.clone()]);

    let conversation = client
        .call(
            NewConversation::builder()
                .kind(ConversationKind::Chat)
                .project_id(project.id.clone())
                .agent_id("codex-acp")
                .title("修复分页")
                .build(),
        )
        .await
        .unwrap();
    let listed = client
        .call(ListConversations {
            project_id: Some(project.id.clone()),
        })
        .await
        .unwrap();
    assert_eq!(listed, vec![conversation]);

    // A duplicate path is a store error, reported as an RPC error.
    let duplicate = client
        .call(NewProject {
            path: "/work/helm".into(),
            name: "again".into(),
            color: None,
        })
        .await;
    assert!(matches!(
        duplicate,
        Err(CoreClientError::Rpc(error))
            if error.code == RpcError::INTERNAL_ERROR
    ));
    core.stop().await;
}

/// Accounts through the RPCs, without any login: `account.add` only
/// creates the row and an empty directory, so nothing here reads or links
/// a real agent configuration.
#[tokio::test]
async fn accounts_are_added_renamed_assigned_and_deleted() {
    use helm_protocol::core::{
        AddAccount, CancelResume, CoreEvent, DeleteAccount, ListAccounts,
        ListQuotas, RefreshQuotas, RenameAccount, SetConversationAccount,
    };

    let core = TestCore::start("accounts").await;
    let (client, mut notifications) =
        CoreClient::connect(&core.endpoint(), ClientKind::Desktop)
            .await
            .unwrap();

    let account = client
        .call(AddAccount {
            agent_id: "codex-acp".into(),
            label: " 工作号 ".into(),
        })
        .await
        .unwrap();
    assert_eq!(account.label, "工作号");
    assert_eq!(account.email, None);
    assert_eq!(
        account.home_dir,
        core.paths
            .accounts_dir()
            .join("codex-acp")
            .join(&account.id.0)
    );
    assert!(account.home_dir.is_dir());
    assert_eq!(
        std::fs::read_dir(&account.home_dir).unwrap().count(),
        0,
        "nothing is linked before a login or launch"
    );
    let mode = std::fs::metadata(core.paths.accounts_dir())
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o700);
    // Every change is told with the whole list.
    let told = loop {
        let notification = notifications.recv().await.expect("notified");
        if let Ok(CoreEvent::AccountsChanged(all)) =
            CoreEvent::try_from(notification)
        {
            break all;
        }
    };
    assert_eq!(told, vec![account.clone()]);

    // Agents without accounts and blank names are refused.
    for (agent_id, label) in [("gemini", "x"), ("codex-acp", "  ")] {
        let refused = client
            .call(AddAccount {
                agent_id: agent_id.into(),
                label: label.into(),
            })
            .await;
        assert!(matches!(
            refused,
            Err(CoreClientError::Rpc(error))
                if error.code == RpcError::INVALID_PARAMS
        ));
    }

    let renamed = client
        .call(RenameAccount {
            account_id: account.id.clone(),
            label: "个人号".into(),
        })
        .await
        .unwrap();
    assert_eq!(renamed.label, "个人号");

    // Without a credential file the quota is never asked for, so no
    // request leaves and there is no reading.
    assert!(client.call(RefreshQuotas {}).await.unwrap().is_empty());
    assert!(client.call(ListQuotas {}).await.unwrap().is_empty());

    let codex = client
        .call(
            NewConversation::builder()
                .kind(ConversationKind::Chat)
                .agent_id("codex-acp")
                .build(),
        )
        .await
        .unwrap();
    let assigned = client
        .call(SetConversationAccount {
            conversation_id: codex.id.clone(),
            account_id: Some(account.id.clone()),
        })
        .await
        .unwrap();
    assert_eq!(assigned.account_id, Some(account.id.clone()));
    assert!(assigned.account_pinned, "a chosen account is not moved off");
    // Nothing waits to go on, so cancelling does nothing.
    client
        .call(CancelResume {
            conversation_id: codex.id.clone(),
        })
        .await
        .unwrap();
    // Another agent's conversation cannot run as it.
    let claude = client
        .call(
            NewConversation::builder()
                .kind(ConversationKind::Chat)
                .agent_id("claude-acp")
                .build(),
        )
        .await
        .unwrap();
    let refused = client
        .call(SetConversationAccount {
            conversation_id: claude.id,
            account_id: Some(account.id.clone()),
        })
        .await;
    assert!(matches!(
        refused,
        Err(CoreClientError::Rpc(error))
            if error.code == RpcError::INVALID_PARAMS
    ));

    client
        .call(DeleteAccount {
            account_id: account.id.clone(),
        })
        .await
        .unwrap();
    assert!(client.call(ListAccounts {}).await.unwrap().is_empty());
    assert!(!account.home_dir.exists());
    let freed = client
        .call(ListConversations { project_id: None })
        .await
        .unwrap()
        .into_iter()
        .find(|c| c.id == codex.id)
        .unwrap();
    assert_eq!(freed.account_id, None);
    core.stop().await;
}

/// A queue and an unread mark kept in the store are served without any
/// agent: as after a core restart, before the session starts again.
#[tokio::test]
async fn a_kept_queue_and_unread_mark_need_no_session() {
    let core = TestCore::start("kept").await;
    let (client, _notifications) =
        CoreClient::connect(&core.endpoint(), ClientKind::Desktop)
            .await
            .unwrap();
    let chat = client
        .call(
            NewConversation::builder()
                .kind(ConversationKind::Chat)
                .agent_id("codex-acp")
                .build(),
        )
        .await
        .unwrap();
    let store = Store::open(&core.paths.database()).await.unwrap();
    let kept = serde_json::json!({ "entries": [{
        "id": "q1",
        "message": { "text": "later", "images": [] },
        "urgent": false,
    }] });
    store
        .set_conversation_queue(&chat.id, Some(&kept))
        .await
        .unwrap();
    store.set_conversation_unread(&chat.id, true).await.unwrap();

    let get = || GetQueue {
        conversation_id: chat.id.clone(),
    };
    let queue = client.call(get()).await.unwrap();
    assert!(queue.held, "its turn died: it waits for the user");
    assert_eq!(queue.items.len(), 1);
    assert_eq!(queue.items[0].text, "later");
    client
        .call(Unqueue {
            conversation_id: chat.id.clone(),
            queued_id: "q1".into(),
        })
        .await
        .unwrap();
    assert!(client.call(get()).await.unwrap().items.is_empty());
    assert_eq!(
        store
            .conversation_queue::<serde_json::Value>(&chat.id)
            .await
            .unwrap(),
        None
    );

    // A queue that no longer reads is dropped, not kept forever.
    let unreadable = serde_json::json!({ "entries": "not a list" });
    store
        .set_conversation_queue(&chat.id, Some(&unreadable))
        .await
        .unwrap();
    assert!(client.call(get()).await.unwrap().items.is_empty());
    assert_eq!(
        store
            .conversation_queue::<serde_json::Value>(&chat.id)
            .await
            .unwrap(),
        None
    );

    client
        .call(MarkRead {
            conversation_id: chat.id.clone(),
        })
        .await
        .unwrap();
    let read = store.conversation(&chat.id).await.unwrap().unwrap();
    assert!(!read.unread);
    core.stop().await;
}

#[tokio::test]
async fn schedules_are_checked_run_skipped_and_run_when_due() {
    use helm_protocol::core::{
        DeleteSchedule, ListScheduleRuns, ListSchedules, MarkScheduleSeen,
        NewSchedule, RunSchedule, UpdateSchedule,
    };
    use helm_protocol::model::ConversationStatus;
    use helm_protocol::schedule::{RunStatus, ScheduleSpec, ScheduleTarget};

    let core = TestCore::start("schedules").await;
    let (client, _notifications) =
        CoreClient::connect(&core.endpoint(), ClientKind::Desktop)
            .await
            .unwrap();
    let store = Store::open(&core.paths.database()).await.unwrap();
    let new_chat = |agent: &str| ScheduleTarget::NewChat {
        agent_id: agent.into(),
        project_id: None,
        text: "Daily report\nwith details".into(),
        options: serde_json::json!({}),
    };
    let schedule = |spec, target| NewSchedule {
        title: String::new(),
        spec,
        target,
    };
    let chat = client
        .call(
            NewConversation::builder()
                .kind(ConversationKind::Chat)
                .agent_id("codex-acp")
                .build(),
        )
        .await
        .unwrap();
    let message = ScheduleTarget::Message {
        conversation_id: chat.id.clone(),
        text: "later".into(),
    };
    let now = helm_store::now_ms();

    // Refused: what cannot run.
    for (spec, target) in [
        (ScheduleSpec::Manual, new_chat("no-such-agent")),
        (ScheduleSpec::Hourly { every: 5 }, new_chat("codex-acp")),
        (ScheduleSpec::Manual, message.clone()),
        (
            ScheduleSpec::Once {
                at: now - 3_600_000,
            },
            message.clone(),
        ),
    ] {
        let refused = client.call(schedule(spec.clone(), target)).await;
        assert!(refused.is_err(), "{spec:?} is refused");
    }

    // Manual: the title is the text's first line, and nothing is planned.
    let manual = client
        .call(schedule(ScheduleSpec::Manual, new_chat("codex-acp")))
        .await
        .unwrap();
    assert_eq!(manual.title, "Daily report");
    assert_eq!(manual.next_run_at, None);

    // Run now opens a chat; no daemon runs here, so its agent cannot
    // start and the run fails, the chat kept.
    let run = client
        .call(RunSchedule {
            id: manual.id.clone(),
        })
        .await
        .unwrap();
    let opened = run.conversation_id.clone().expect("a chat was opened");
    assert_eq!(run.status, RunStatus::Failed);
    assert!(run.error.is_some());
    let opened_chat = store.conversation(&opened).await.unwrap().unwrap();
    assert_eq!(opened_chat.title, "Daily report");

    // While that chat is busy, the next run is skipped.
    store
        .set_conversation_status(&opened, ConversationStatus::Running)
        .await
        .unwrap();
    let skipped = client
        .call(RunSchedule {
            id: manual.id.clone(),
        })
        .await
        .unwrap();
    assert_eq!(skipped.status, RunStatus::Skipped);
    assert_eq!(skipped.conversation_id, Some(opened));

    let history = client
        .call(ListScheduleRuns {
            id: manual.id.clone(),
            before: None,
            limit: 10,
        })
        .await
        .unwrap();
    assert_eq!(
        history.iter().map(|run| run.status).collect::<Vec<_>>(),
        [RunStatus::Skipped, RunStatus::Failed]
    );
    client
        .call(MarkScheduleSeen {
            id: manual.id.clone(),
        })
        .await
        .unwrap();
    let listed = client.call(ListSchedules {}).await.unwrap();
    assert!(listed[0].last_run.as_ref().unwrap().seen);

    // A Once comes due by itself, runs once and plans nothing more.
    let once = client
        .call(schedule(
            ScheduleSpec::Once {
                at: helm_store::now_ms() + 500,
            },
            message,
        ))
        .await
        .unwrap();
    assert_eq!(once.title, "later");
    let ran = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let held = store.existing_schedule(&once.id).await.unwrap();
            if held.last_run.is_some() {
                return held;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the Once ran within 10 seconds");
    assert_eq!(ran.next_run_at, None);
    let run = ran.last_run.unwrap();
    assert!(
        run.started_at >= run.due_at && run.due_at == once.next_run_at.unwrap()
    );
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let runs = store.schedule_runs(&once.id, i64::MAX, 10).await.unwrap();
    assert_eq!(runs.len(), 1, "a due run happens once");

    // A run one-off paused and resumed stays done, and a new title alone
    // (the editor sends its unchanged spec along) is taken; empty, the
    // title is the text's first line again.
    for enabled in [false, true] {
        let toggled = client
            .call(
                UpdateSchedule::builder()
                    .id(once.id.clone())
                    .enabled(enabled)
                    .build(),
            )
            .await
            .unwrap();
        assert_eq!(toggled.next_run_at, None, "enabled {enabled}");
    }
    let renamed = client
        .call(
            UpdateSchedule::builder()
                .id(once.id.clone())
                .title(String::new())
                .spec(ran.spec.clone())
                .build(),
        )
        .await
        .expect("a past one-off can be renamed");
    assert_eq!(renamed.title, "later");
    assert_eq!(renamed.next_run_at, None);
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let runs = store.schedule_runs(&once.id, i64::MAX, 10).await.unwrap();
    assert_eq!(runs.len(), 1, "resuming did not run it again");

    // Pausing drops the plan; a new spec on a paused one keeps none.
    let daily = client
        .call(schedule(
            ScheduleSpec::Hourly { every: 1 },
            new_chat("codex-acp"),
        ))
        .await
        .unwrap();
    assert!(daily.next_run_at.unwrap() > helm_store::now_ms());
    let paused = client
        .call(
            UpdateSchedule::builder()
                .id(daily.id.clone())
                .enabled(false)
                .build(),
        )
        .await
        .unwrap();
    assert_eq!(paused.next_run_at, None);
    let resumed = client
        .call(
            UpdateSchedule::builder()
                .id(daily.id.clone())
                .enabled(true)
                .build(),
        )
        .await
        .unwrap();
    assert_eq!(resumed.next_run_at, daily.next_run_at);

    client
        .call(DeleteSchedule {
            id: daily.id.clone(),
        })
        .await
        .unwrap();
    client
        .call(DeleteSchedule { id: daily.id })
        .await
        .unwrap_err();
    assert_eq!(client.call(ListSchedules {}).await.unwrap().len(), 2);
    core.stop().await;
}

#[tokio::test]
async fn profiles_are_checked_archived_and_start_chats() {
    use helm_protocol::core::{ArchiveProfile, ListProfiles, SaveProfile};

    let core = TestCore::start("profiles").await;
    let (client, _events) =
        CoreClient::connect(&core.endpoint(), ClientKind::Desktop)
            .await
            .unwrap();
    let reviewer = client
        .call(
            SaveProfile::builder()
                .name("Reviewer")
                .description("Reads diffs")
                .instructions("Review carefully.")
                .agent_id("codex-acp")
                .options(serde_json::json!({ "model": "gpt-5" }))
                .read_only(true)
                .build(),
        )
        .await
        .unwrap();
    assert!(reviewer.read_only);

    // Every check of §3.2 refuses, and writes nothing.
    let refused = |save: SaveProfile| {
        let client = &client;
        async move { client.call(save).await.unwrap_err().to_string() }
    };
    let same_name = refused(
        SaveProfile::builder()
            .name(" reviewer ")
            .agent_id("codex-acp")
            .build(),
    )
    .await;
    assert!(same_name.contains("already called"), "{same_name}");
    let unknown =
        refused(SaveProfile::builder().name("X").agent_id("nobody").build())
            .await;
    assert!(unknown.contains("unknown agent"), "{unknown}");
    let no_mode = refused(
        SaveProfile::builder()
            .name("X")
            .agent_id("gemini")
            .read_only(true)
            .build(),
    )
    .await;
    assert!(no_mode.contains("no read-only mode"), "{no_mode}");
    let mut itself = SaveProfile::builder()
        .name("Reviewer")
        .agent_id("codex-acp")
        .callable(Some(vec![reviewer.id.clone()]))
        .build();
    itself.id = Some(reviewer.id.clone());
    let itself = refused(itself).await;
    assert!(itself.contains("itself"), "{itself}");
    let empty = refused(
        SaveProfile::builder()
            .name("  ")
            .agent_id("codex-acp")
            .build(),
    )
    .await;
    assert!(empty.contains("1 to 60"), "{empty}");
    assert_eq!(client.call(ListProfiles {}).await.unwrap().len(), 1);

    // A chat started as it takes its agent and settings, read-only on top.
    let mut new = NewConversation::builder()
        .kind(ConversationKind::Chat)
        .agent_id("claude-acp")
        .profile_id(reviewer.id.clone())
        .build();
    new.options = serde_json::json!({ "model": "ignored" });
    let chat = client.call(new.clone()).await.unwrap();
    assert_eq!(chat.agent_id, "codex-acp");
    assert_eq!(chat.profile_id.as_ref(), Some(&reviewer.id));
    assert_eq!(
        chat.options,
        serde_json::json!({ "model": "gpt-5", "mode": "read-only" })
    );

    // Archived: kept by its chats, starts no new one, frees its name.
    let archived = client
        .call(ArchiveProfile {
            id: reviewer.id.clone(),
        })
        .await
        .unwrap();
    assert!(archived.archived_at.is_some());
    let late = client.call(new).await.unwrap_err().to_string();
    assert!(late.contains("archived"), "{late}");
    let callee = refused(
        SaveProfile::builder()
            .name("Lead")
            .agent_id("codex-acp")
            .callable(Some(vec![reviewer.id.clone()]))
            .build(),
    )
    .await;
    assert!(callee.contains("archived"), "{callee}");
    client
        .call(
            SaveProfile::builder()
                .name("Reviewer")
                .agent_id("codex-acp")
                .build(),
        )
        .await
        .unwrap();
    assert_eq!(client.call(ListProfiles {}).await.unwrap().len(), 2);
    core.stop().await;
}

#[tokio::test]
async fn settings_are_kept_and_a_broken_file_is_left_alone() {
    use helm_protocol::settings::{
        GeneralSettings, GetSettings, SetSettings, SettingsState,
    };

    let core = TestCore::start("settings").await;
    let (client, _events) =
        CoreClient::connect(&core.endpoint(), ClientKind::Desktop)
            .await
            .unwrap();
    let state = client.call(GetSettings {}).await.unwrap();
    assert_eq!(state, SettingsState::default(), "no file: the defaults");
    let general = GeneralSettings {
        language: Some("en".into()),
        palette: Some("nord".into()),
        appearance: Some("dark".into()),
        default_agent: Some("codex-acp".into()),
    };
    let set_general = |general: GeneralSettings| SetSettings {
        general: Some(general),
        ..SetSettings::default()
    };
    for wrong in [
        GeneralSettings {
            default_agent: Some("nobody".into()),
            ..general.clone()
        },
        GeneralSettings {
            language: Some(String::new()),
            ..general.clone()
        },
    ] {
        client
            .call(set_general(wrong))
            .await
            .expect_err("a wrong setting is refused");
    }
    let saved = client.call(set_general(general.clone())).await.unwrap();
    assert_eq!(saved.settings.general, general);

    // A restart reads them back.
    let paths = core.paths.clone();
    drop(client);
    core.stop().await;
    let core = TestCore::serve(paths.clone()).await;
    let (client, _events) =
        CoreClient::connect(&core.endpoint(), ClientKind::Desktop)
            .await
            .unwrap();
    let state = client.call(GetSettings {}).await.unwrap();
    assert_eq!(state.settings.general, general);
    assert_eq!(state.problem, None);

    // A file that does not parse: the defaults, a problem, and saving is
    // refused so the file stays for the user to fix.
    drop(client);
    core.stop().await;
    std::fs::write(paths.config_file(), "{ not json").unwrap();
    let core = TestCore::serve(paths.clone()).await;
    let (client, _events) =
        CoreClient::connect(&core.endpoint(), ClientKind::Desktop)
            .await
            .unwrap();
    let state = client.call(GetSettings {}).await.unwrap();
    assert_eq!(state.settings, Default::default());
    assert!(state.problem.is_some());
    client
        .call(set_general(general))
        .await
        .expect_err("not saved over a broken file");
    assert_eq!(
        std::fs::read_to_string(paths.config_file()).unwrap(),
        "{ not json"
    );
    drop(client);
    core.stop().await;
    let _ = std::fs::remove_dir_all(paths.home());
}

#[tokio::test]
async fn conversation_rules_and_worktree_folders_are_checked() {
    use helm_protocol::core::{
        ArchiveConversation, DeleteConversation, ListArchived,
        UnarchiveConversation,
    };
    use helm_protocol::settings::{
        ChatSettings, SetSettings, WorktreeSettings,
    };

    let core = TestCore::start("conversation-rules").await;
    let (client, _events) =
        CoreClient::connect(&core.endpoint(), ClientKind::Desktop)
            .await
            .unwrap();
    let home = core.paths.home().to_path_buf();
    let shop = home.join("shop");
    let project = client
        .call(NewProject {
            path: shop.clone(),
            name: "shop".into(),
            color: None,
        })
        .await
        .unwrap();

    // Auto-archiving waits at least a day.
    let chat = |days| SetSettings {
        chat: Some(ChatSettings {
            auto_title: false,
            auto_archive_days: days,
        }),
        ..SetSettings::default()
    };
    client.call(chat(Some(0))).await.expect_err("zero days");
    let saved = client.call(chat(Some(30))).await.unwrap();
    assert_eq!(saved.settings.chat.auto_archive_days, Some(30));
    assert!(!saved.settings.chat.auto_title);

    // A worktree folder is absolute, outside every project, and made.
    let worktree = |root: &str| SetSettings {
        worktree: Some(WorktreeSettings {
            root: Some(root.into()),
            auto_clean: true,
        }),
        ..SetSettings::default()
    };
    let relative = client.call(worktree("trees")).await.expect_err("relative");
    assert!(relative.to_string().contains("绝对路径"), "{relative}");
    let sneaky = home.join("other/../shop/trees");
    client
        .call(worktree(&sneaky.to_string_lossy()))
        .await
        .expect_err("`..` into a project");
    let inside = shop.join("trees");
    let inside = client
        .call(worktree(&inside.to_string_lossy()))
        .await
        .expect_err("inside a project");
    assert!(inside.to_string().contains("shop"), "{inside}");
    let outside = home.join("trees");
    let saved = client
        .call(worktree(&outside.to_string_lossy()))
        .await
        .unwrap();
    assert_eq!(saved.settings.worktree.root.as_deref(), Some(&*outside));
    assert!(outside.is_dir(), "the folder is made");

    // Archived: out of the list, in the archive; only then deletable.
    let conversation = client
        .call(
            NewConversation::builder()
                .kind(ConversationKind::Chat)
                .project_id(project.id.clone())
                .agent_id("codex-acp")
                .build(),
        )
        .await
        .unwrap();
    let id = conversation.id.clone();
    let listed = || ListConversations {
        project_id: Some(project.id.clone()),
    };
    let refused = client
        .call(DeleteConversation {
            conversation_id: id.clone(),
        })
        .await
        .expect_err("not archived yet");
    assert!(refused.to_string().contains("归档"), "{refused}");
    let archived = client
        .call(ArchiveConversation {
            conversation_id: id.clone(),
        })
        .await
        .unwrap();
    assert!(archived.archived_at.is_some());
    assert!(client.call(listed()).await.unwrap().is_empty());
    let held = client.call(ListArchived {}).await.unwrap();
    assert_eq!(held.len(), 1);
    let back = client
        .call(UnarchiveConversation {
            conversation_id: id.clone(),
        })
        .await
        .unwrap();
    assert_eq!(back.archived_at, None);
    assert_eq!(client.call(listed()).await.unwrap().len(), 1);
    client
        .call(ArchiveConversation {
            conversation_id: id.clone(),
        })
        .await
        .unwrap();
    client
        .call(DeleteConversation {
            conversation_id: id.clone(),
        })
        .await
        .unwrap();
    assert!(client.call(ListArchived {}).await.unwrap().is_empty());

    drop(client);
    core.stop().await;
    let _ = std::fs::remove_dir_all(home);
}
