//! Runs the real `codex-acp` inside the daemon and talks ACP to it through
//! [`DaemonLines`], across a reconnect like a restarting core's.
//!
//! Needs the network (npx fetches the adapter) and a local Codex login.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::schema::{
    ContentBlock, InitializeRequest, LoadSessionRequest, NewSessionRequest,
    PromptRequest, RequestPermissionOutcome, RequestPermissionRequest,
    RequestPermissionResponse, SessionId, SessionNotification, SessionUpdate,
    StopReason, TextContent,
};
use helm_agents::{AgentAdapter, CodexAdapter, DaemonLines};
use helm_client::DaemonClient;
use helm_daemon::Server;
use helm_protocol::daemon::{Attach, DaemonEvent, Io, Kill, ProcessId, Spawn};
use tokio::sync::{mpsc, oneshot};

/// Longest one ACP turn may take.
const TURN: Duration = Duration::from_secs(180);

/// One core-side connection: a daemon client whose output events for the
/// agent are routed into the ACP transport.
struct CoreConnection {
    client: Arc<DaemonClient>,
    output: mpsc::UnboundedReceiver<String>,
}

impl CoreConnection {
    /// Connects to the daemon and routes `process_id`'s output from
    /// `from_offset` on; earlier output belongs to a previous connection.
    async fn open(
        socket: &Path,
        process_id: impl Fn() -> Option<ProcessId> + Send + 'static,
        from_offset: impl Fn() -> u64 + Send + 'static,
    ) -> Self {
        let (client, mut events) = DaemonClient::connect(socket)
            .await
            .expect("test setup failed");
        let (route, output) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Some(event) = events.recv().await {
                if let DaemonEvent::Output {
                    process_id: id,
                    offset,
                    data,
                } = event
                    && Some(id) == process_id()
                    && offset >= from_offset()
                    && route.send(data).is_err()
                {
                    break;
                }
            }
        });
        Self {
            client: Arc::new(client),
            output,
        }
    }

    /// Hands the routed output to an ACP transport for `process_id`.
    fn lines(&mut self, process_id: ProcessId) -> DaemonLines {
        let (_, empty) = mpsc::unbounded_channel();
        let output = std::mem::replace(&mut self.output, empty);
        DaemonLines::new(Arc::clone(&self.client), process_id, output)
    }
}

/// Runs one ACP connection over `lines`, collecting the agent's reply
/// text, and returns what `flow` returns.
async fn acp<R: Send + 'static>(
    lines: DaemonLines,
    reply: Arc<Mutex<String>>,
    flow: impl AsyncFnOnce(
        agent_client_protocol::v1::ConnectionTo<agent_client_protocol::Agent>,
    ) -> Result<R, agent_client_protocol::Error>,
) -> R {
    agent_client_protocol::Client
        .v1()
        .on_receive_notification(
            async move |notification: SessionNotification, _cx| {
                if let SessionUpdate::AgentMessageChunk(chunk) =
                    notification.update
                    && let ContentBlock::Text(text) = chunk.content
                {
                    reply
                        .lock()
                        .expect("test setup failed")
                        .push_str(&text.text);
                }
                Ok(())
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .on_receive_request(
            async move |_: RequestPermissionRequest, responder, _connection| {
                // The prompts here need no tools; refuse anything else.
                responder.respond(RequestPermissionResponse::new(
                    RequestPermissionOutcome::Cancelled,
                ))
            },
            agent_client_protocol::on_receive_request!(),
        )
        .connect_with(lines.into_lines(), flow)
        .await
        .expect("test setup failed")
}

/// Sends one text prompt and returns its stop reason.
async fn prompt(
    connection: &agent_client_protocol::v1::ConnectionTo<
        agent_client_protocol::Agent,
    >,
    session: &SessionId,
    text: &str,
) -> Result<StopReason, agent_client_protocol::Error> {
    Ok(connection
        .send_request(PromptRequest::new(
            session.clone(),
            vec![ContentBlock::Text(TextContent::new(text))],
        ))
        .block_task()
        .await?
        .stop_reason)
}

#[tokio::test(flavor = "multi_thread")]
async fn codex_acp_survives_a_core_reconnect() {
    let dir = std::env::temp_dir()
        .join(format!("helm-codex-over-daemon-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let cwd: PathBuf = dir.join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    let socket = dir.join("daemon.sock");
    let server = Server::bind(&socket, "test").await.unwrap();
    let (stop, stopped) = oneshot::channel::<()>();
    let served = tokio::spawn(server.run(async {
        let _ = stopped.await;
    }));

    // First core connection: start codex-acp and run one turn.
    let process_slot: Arc<Mutex<Option<ProcessId>>> = Arc::default();
    let route_slot = Arc::clone(&process_slot);
    let mut first = CoreConnection::open(
        &socket,
        move || route_slot.lock().unwrap().clone(),
        || 0,
    )
    .await;
    let process_id = first
        .client
        .call(Spawn {
            launch: CodexAdapter.launch(&cwd, None),
            io: Io::Pipe,
        })
        .await
        .unwrap()
        .process_id;
    *process_slot.lock().unwrap() = Some(process_id.clone());

    let reply = Arc::new(Mutex::new(String::new()));
    let first_cwd = cwd.clone();
    let (session, stop_reason) = tokio::time::timeout(
        TURN,
        acp(
            first.lines(process_id.clone()),
            Arc::clone(&reply),
            async move |connection| {
                connection
                    .send_request(InitializeRequest::new(ProtocolVersion::V1))
                    .block_task()
                    .await?;
                let session = connection
                    .send_request(NewSessionRequest::new(first_cwd))
                    .block_task()
                    .await?
                    .session_id;
                let stop =
                    prompt(&connection, &session, "Reply with exactly: pong")
                        .await?;
                Ok((session, stop))
            },
        ),
    )
    .await
    .expect("first turn timed out");
    assert_eq!(stop_reason, StopReason::EndTurn);
    assert!(
        reply.lock().unwrap().to_lowercase().contains("pong"),
        "first reply: {:?}",
        reply.lock().unwrap()
    );
    drop(first);

    // Second core connection: reattach to the same process and continue.
    let attached_slot = Arc::new(Mutex::new(u64::MAX));
    let route_offset = Arc::clone(&attached_slot);
    let route_id = process_id.clone();
    let mut second = CoreConnection::open(
        &socket,
        move || Some(route_id.clone()),
        move || *route_offset.lock().unwrap(),
    )
    .await;
    let attached = second
        .client
        .call(Attach {
            process_id: process_id.clone(),
        })
        .await
        .unwrap();
    assert_eq!(attached.info.exit, None, "codex-acp outlived the core");
    *attached_slot.lock().unwrap() = attached.end_offset;

    let reply = Arc::new(Mutex::new(String::new()));
    let second_cwd = cwd.clone();
    let stop_reason = tokio::time::timeout(
        TURN,
        acp(
            second.lines(process_id.clone()),
            Arc::clone(&reply),
            async move |connection| {
                connection
                    .send_request(InitializeRequest::new(ProtocolVersion::V1))
                    .block_task()
                    .await?;
                connection
                    .send_request(LoadSessionRequest::new(
                        session.clone(),
                        second_cwd,
                    ))
                    .block_task()
                    .await?;
                prompt(
                    &connection,
                    &session,
                    "What single word did you reply with in your previous \
                     message? Answer with that word only.",
                )
                .await
            },
        ),
    )
    .await
    .expect("second turn timed out");
    assert_eq!(stop_reason, StopReason::EndTurn);
    // The loaded history is replayed too, so look at the end of the text.
    let text = reply.lock().unwrap().to_lowercase();
    assert!(text.trim_end().ends_with("pong"), "second reply: {text:?}");

    second
        .client
        .call(Kill {
            process_id,
            force: false,
        })
        .await
        .unwrap();
    let _ = stop.send(());
    let _ = served.await;
}
