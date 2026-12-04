//! The core over its real WebSocket, through `CoreClient`.

use std::os::unix::fs::PermissionsExt;

use helm_client::{CoreClient, CoreClientError};
use helm_core::{CoreError, CoreServer};
use helm_protocol::HelmPaths;
use helm_protocol::core::{
    ClientKind, CoreEndpoint, ListConversations, ListProjects, RpcError,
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
