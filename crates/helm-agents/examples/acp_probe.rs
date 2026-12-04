//! M0 probe: starts one agent over ACP, prints what it advertises, sends one
//! prompt and prints every session update.
//!
//! Permission requests are always rejected, so the probe never lets the agent
//! change files.
//!
//! ```bash
//! cargo run -p helm-agents --example acp_probe -- claude "Reply with: pong"
//! cargo run -p helm-agents --example acp_probe -- codex "Reply with: pong"
//! ```

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::ConnectionTo;
use agent_client_protocol::v1::schema::{
    ContentBlock, InitializeRequest, NewSessionRequest, PermissionOptionKind,
    PromptRequest, RequestPermissionOutcome, RequestPermissionRequest,
    RequestPermissionResponse, SelectedPermissionOutcome, SessionNotification,
    TextContent,
};
use agent_client_protocol::{AcpAgent, AcpAgentConfig, Agent};
use anyhow::{Context, bail};
use helm_agents::{AgentAdapter, ClaudeAdapter, CodexAdapter};

/// Longest slice of an update printed per line.
const PREVIEW: usize = 400;

/// Prints a labelled value as pretty JSON.
fn print_json(label: &str, value: &impl serde::Serialize) {
    let json = serde_json::to_string_pretty(value)
        .unwrap_or_else(|error| format!("<unserializable: {error}>"));
    println!("== {label}\n{json}");
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter("info")
        .with_writer(std::io::stderr)
        .init();

    let mut args = std::env::args().skip(1);
    let agent_name = args
        .next()
        .context("usage: acp_probe <claude|codex> <prompt>")?;
    let prompt = args.next().unwrap_or_else(|| "Reply with: pong".to_owned());
    let adapter: Box<dyn AgentAdapter> = match agent_name.as_str() {
        "claude" => Box::new(ClaudeAdapter),
        "codex" => Box::new(CodexAdapter),
        other => bail!("unknown agent {other}"),
    };

    // An empty scratch directory, so the agent has nothing to touch.
    let cwd = std::env::temp_dir().join("helm-acp-probe");
    std::fs::create_dir_all(&cwd)?;

    // The probe spawns the agent itself instead of through the daemon.
    let launch = adapter.launch(&cwd, None);
    let agent = AcpAgent::new(
        AcpAgentConfig::new(&launch.command)
            .args(&launch.args)
            .envs(launch.env),
    );
    agent_client_protocol::Client
        .v1()
        .on_receive_notification(
            async move |notification: SessionNotification, _cx| {
                let json = serde_json::to_string(&notification.update)
                    .unwrap_or_default();
                let preview: String = json.chars().take(PREVIEW).collect();
                println!("-- update {preview}");
                Ok(())
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .on_receive_request(
            async move |request: RequestPermissionRequest,
                        responder,
                        _connection| {
                print_json("permission request (rejecting)", &request);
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
        .connect_with(agent, |connection: ConnectionTo<Agent>| async move {
            let init = connection
                .send_request(InitializeRequest::new(ProtocolVersion::V1))
                .block_task()
                .await?;
            print_json("initialize", &init);

            let session = connection
                .send_request(NewSessionRequest::new(cwd.clone()))
                .block_task()
                .await?;
            print_json("new session", &session);

            let response = connection
                .send_request(PromptRequest::new(
                    session.session_id.clone(),
                    vec![ContentBlock::Text(TextContent::new(prompt))],
                ))
                .block_task()
                .await?;
            print_json("prompt response", &response);
            Ok(())
        })
        .await?;
    Ok(())
}
