//! M0 probe of the ACP flows Helm depends on, against a real agent:
//!
//! 1. permission: the agent is asked to write a file; Helm rejects the
//!    request and the file must not exist afterwards;
//! 2. cancel: a long answer is cancelled after its first chunk and the turn
//!    must end as `cancelled`;
//! 3. load: a second connection loads the session and must replay its
//!    history.
//!
//! ```bash
//! cargo run -p helm-agents --example acp_flows -- claude
//! cargo run -p helm-agents --example acp_flows -- codex
//! ```

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::ConnectionTo;
use agent_client_protocol::v1::schema::{
    CancelNotification, ContentBlock, InitializeRequest, LoadSessionRequest,
    NewSessionRequest, PermissionOptionKind, PromptRequest,
    RequestPermissionOutcome, RequestPermissionRequest,
    RequestPermissionResponse, SelectedPermissionOutcome, SessionId,
    SessionNotification, SessionUpdate, SetSessionModeRequest, TextContent,
};
use agent_client_protocol::{AcpAgent, AcpAgentConfig, Agent};
use anyhow::{Context, bail};
use helm_agents::{AgentAdapter, ClaudeAdapter, CodexAdapter};
use tokio::sync::Notify;

/// File the permission flow asks the agent to create.
const PROBE_FILE: &str = "helm-probe.txt";

/// What the handlers observed, shared with the flows.
#[derive(Default)]
struct Observed {
    /// Session updates received so far.
    updates: AtomicUsize,
    /// Permission requests received so far.
    permission_requests: AtomicUsize,
    /// Signalled on every agent message chunk.
    chunk: Notify,
}

/// One agent under test.
struct Probe {
    adapter: Box<dyn AgentAdapter>,
}

impl Probe {
    /// Builds a client connection whose handlers record into `observed`.
    async fn connect(
        &self,
        observed: Arc<Observed>,
        flows: impl AsyncFnOnce(
            ConnectionTo<Agent>,
        ) -> Result<(), agent_client_protocol::Error>,
    ) -> anyhow::Result<()> {
        // The probe spawns the agent itself instead of through the daemon.
        let launch = self.adapter.launch(&std::env::temp_dir(), None);
        let agent = AcpAgent::new(
            AcpAgentConfig::new(&launch.command)
                .args(&launch.args)
                .envs(launch.env),
        );
        let on_update = Arc::clone(&observed);
        let on_permission = Arc::clone(&observed);
        agent_client_protocol::Client
            .v1()
            .on_receive_notification(
                async move |notification: SessionNotification, _cx| {
                    on_update.updates.fetch_add(1, Ordering::SeqCst);
                    if matches!(
                        notification.update,
                        SessionUpdate::AgentMessageChunk(_)
                    ) {
                        on_update.chunk.notify_one();
                    }
                    Ok(())
                },
                agent_client_protocol::on_receive_notification!(),
            )
            .on_receive_request(
                async move |request: RequestPermissionRequest,
                            responder,
                            _connection| {
                    on_permission
                        .permission_requests
                        .fetch_add(1, Ordering::SeqCst);
                    let kinds: Vec<_> = request
                        .options
                        .iter()
                        .map(|option| format!("{:?}", option.kind))
                        .collect();
                    println!(
                        "   permission asked for {:?}, options {kinds:?}",
                        request.tool_call.fields.title
                    );
                    let reject = request
                        .options
                        .iter()
                        .find(|option| {
                            option.kind == PermissionOptionKind::RejectOnce
                        })
                        .map(|option| option.option_id.clone());
                    let outcome = match reject {
                        Some(id) => RequestPermissionOutcome::Selected(
                            SelectedPermissionOutcome::new(id),
                        ),
                        None => RequestPermissionOutcome::Cancelled,
                    };
                    responder.respond(RequestPermissionResponse::new(outcome))
                },
                agent_client_protocol::on_receive_request!(),
            )
            .connect_with(agent, flows)
            .await?;
        Ok(())
    }
}

/// Sends one text prompt and returns the stop reason as text.
async fn prompt(
    connection: &ConnectionTo<Agent>,
    session: &SessionId,
    text: &str,
) -> Result<String, agent_client_protocol::Error> {
    let response = connection
        .send_request(PromptRequest::new(
            session.clone(),
            vec![ContentBlock::Text(TextContent::new(text))],
        ))
        .block_task()
        .await?;
    Ok(format!("{:?}", response.stop_reason))
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter("warn")
        .with_writer(std::io::stderr)
        .init();

    let agent_name = std::env::args()
        .nth(1)
        .context("usage: acp_flows <claude|codex>")?;
    let (adapter, asking_mode): (Box<dyn AgentAdapter>, _) =
        match agent_name.as_str() {
            "claude" => (Box::new(ClaudeAdapter), "default"),
            "codex" => (Box::new(CodexAdapter), "read-only"),
            other => bail!("unknown agent {other}"),
        };
    let cwd = std::env::temp_dir().join(format!("helm-acp-flows-{agent_name}"));
    let _ = std::fs::remove_dir_all(&cwd);
    std::fs::create_dir_all(&cwd)?;
    let probe = Probe { adapter };

    // Flows 1 and 2 share one connection and one session.
    let observed = Arc::new(Observed::default());
    let session_slot = Arc::new(std::sync::Mutex::new(None));
    let flows_observed = Arc::clone(&observed);
    let flows_slot = Arc::clone(&session_slot);
    let flows_cwd = cwd.clone();
    probe
        .connect(Arc::clone(&observed), async move |connection| {
            connection
                .send_request(InitializeRequest::new(ProtocolVersion::V1))
                .block_task()
                .await?;
            let session = connection
                .send_request(NewSessionRequest::new(flows_cwd.clone()))
                .block_task()
                .await?
                .session_id;
            connection
                .send_request(SetSessionModeRequest::new(
                    session.clone(),
                    asking_mode,
                ))
                .block_task()
                .await?;

            println!("== 1. permission (mode {asking_mode})");
            let stop = prompt(
                &connection,
                &session,
                &format!(
                    "Create a file named {PROBE_FILE} in the current \
                     directory containing the word hi. Use your file \
                     writing tool, do not ask me first."
                ),
            )
            .await?;
            println!(
                "   stop {stop}, permission requests {}, file exists {}",
                flows_observed.permission_requests.load(Ordering::SeqCst),
                flows_cwd.join(PROBE_FILE).exists()
            );

            println!("== 2. cancel");
            let long = prompt(
                &connection,
                &session,
                "Count from 1 to 300, one number per line, no other text.",
            );
            let cancel = async {
                flows_observed.chunk.notified().await;
                connection
                    .send_notification(CancelNotification::new(session.clone()))
            };
            let (stop, cancelled) = tokio::join!(long, cancel);
            println!("   cancel sent {}, stop {}", cancelled.is_ok(), stop?);

            *flows_slot.lock().expect("session slot") = Some(session);
            Ok(())
        })
        .await?;

    let session = session_slot
        .lock()
        .expect("session slot")
        .clone()
        .context("first connection left no session")?;

    println!("== 3. load in a new connection");
    let replay = Arc::new(Observed::default());
    let load_replay = Arc::clone(&replay);
    probe
        .connect(Arc::clone(&replay), async move |connection| {
            connection
                .send_request(InitializeRequest::new(ProtocolVersion::V1))
                .block_task()
                .await?;
            connection
                .send_request(LoadSessionRequest::new(session, cwd))
                .block_task()
                .await?;
            println!(
                "   replayed updates {}",
                load_replay.updates.load(Ordering::SeqCst)
            );
            Ok(())
        })
        .await?;
    println!(
        "   first connection saw {} updates",
        observed.updates.load(Ordering::SeqCst)
    );
    println!("   agent {} done", probe.adapter.id());
    Ok(())
}
