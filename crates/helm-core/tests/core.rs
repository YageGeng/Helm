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
        let paths = HelmPaths::new(home);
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
