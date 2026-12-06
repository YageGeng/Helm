//! helm-mcp: the MCP server Helm gives every agent session
//! (`docs/specs/M5-agents.md` §2). The agent starts it over stdio as
//! `helm mcp`; each tool call becomes one `mcp.*` request to the core,
//! made with the conversation's own token.

use std::fmt;

use helm_client::CoreClient;
use helm_protocol::HelmPaths;
use helm_protocol::core::{
    AddTodos, ClientKind, CommandOutput, CoreEndpoint, CoreMethod,
    McpCheckTodo, McpListTodos, McpTools, ReadCommand, RunCommand, StopCommand,
    TodoCheck,
};
use helm_protocol::todo::{TodoGroup, TodoOwner};
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, ContentBlock};
use rmcp::{ServiceExt, tool, tool_handler, tool_router};

/// The tools of one conversation, reaching the core with its token.
#[derive(Clone)]
pub struct HelmTools {
    paths: HelmPaths,
    token: String,
    /// Only the tool sets the core gave this conversation.
    tool_router: ToolRouter<Self>,
}

/// To-do groups as an agent reads them: titles, items and their ids.
struct TodoText<'a>(&'a [TodoGroup]);

impl fmt::Display for TodoText<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0.is_empty() {
            return f.write_str("No to-dos.");
        }
        for group in self.0 {
            writeln!(f, "## {} (group {})", group.title, group.id)?;
            for item in &group.items {
                let mark = if item.done { "x" } else { " " };
                let owner = match item.owner {
                    TodoOwner::User => "user",
                    TodoOwner::Agent => "agent",
                };
                writeln!(
                    f,
                    "- [{mark}] {} ({owner}, item {})",
                    item.text, item.id
                )?;
            }
        }
        Ok(())
    }
}

/// A command's state and output as an agent reads it.
struct CommandText<'a>(&'a CommandOutput);

impl fmt::Display for CommandText<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let command = self.0;
        writeln!(f, "terminal {} in {}", command.terminal_id, command.cwd)?;
        writeln!(f, "$ {}", command.command)?;
        match (command.running, command.exit_code) {
            (true, _) => writeln!(f, "still running")?,
            (false, Some(code)) => writeln!(f, "exited with code {code}")?,
            (false, None) => writeln!(f, "stopped")?,
        }
        if command.truncated {
            writeln!(f, "[earlier output left out]")?;
        }
        f.write_str(&command.output)
    }
}

#[tool_router]
impl HelmTools {
    /// Asks the core for `method`'s result, over a connection made for
    /// this call: the core may have restarted since the last one.
    async fn call<M: CoreMethod>(
        &self,
        method: M,
    ) -> Result<M::Result, String> {
        let endpoint = std::fs::read(self.paths.core_file())
            .map_err(|error| format!("Helm is not running: {error}"))
            .and_then(|bytes| {
                serde_json::from_slice::<CoreEndpoint>(&bytes)
                    .map_err(|error| format!("unreadable core.json: {error}"))
            })?;
        let endpoint = CoreEndpoint {
            token: self.token.clone(),
            ..endpoint
        };
        let (client, _) = CoreClient::connect(&endpoint, ClientKind::Mcp)
            .await
            .map_err(|error| format!("cannot reach Helm: {error}"))?;
        client.call(method).await.map_err(|error| error.to_string())
    }

    /// `method`'s answer as a tool result: `text` of what the core
    /// returned, or why it refused.
    async fn answer<M: CoreMethod>(
        &self,
        method: M,
        text: impl FnOnce(M::Result) -> String,
    ) -> CallToolResult {
        let name = M::NAME;
        match self.call(method).await {
            Ok(result) => {
                CallToolResult::success(vec![ContentBlock::text(text(result))])
            }
            Err(error) => {
                tracing::warn!("{} failed: {}", name, error);
                CallToolResult::error(vec![ContentBlock::text(error)])
            }
        }
    }

    /// The groups the core kept, or why it refused, as a tool result.
    async fn todos<M: CoreMethod<Result = Vec<TodoGroup>>>(
        &self,
        method: M,
    ) -> CallToolResult {
        self.answer(method, |groups| TodoText(&groups).to_string())
            .await
    }

    #[tool(
        description = "Run a shell command in a new terminal of this conversation's folder. Returns the terminal id and what it printed in the first 1.5 seconds; read the rest with terminal_read.",
        annotations(read_only_hint = false, destructive_hint = true)
    )]
    async fn terminal_run(
        &self,
        Parameters(run): Parameters<RunCommand>,
    ) -> CallToolResult {
        self.answer(run, |output| CommandText(&output).to_string())
            .await
    }

    #[tool(
        description = "Read what a command started with terminal_run printed, whether it still runs, and its exit code.",
        annotations(read_only_hint = true)
    )]
    async fn terminal_read(
        &self,
        Parameters(read): Parameters<ReadCommand>,
    ) -> CallToolResult {
        self.answer(read, |output| CommandText(&output).to_string())
            .await
    }

    #[tool(
        description = "Stop a command started with terminal_run.",
        annotations(read_only_hint = false, idempotent_hint = true)
    )]
    async fn terminal_stop(
        &self,
        Parameters(stop): Parameters<StopCommand>,
    ) -> CallToolResult {
        let id = stop.id.clone();
        self.answer(stop, move |_| format!("terminal {id} stopped"))
            .await
    }

    #[tool(
        description = "List this conversation's to-do groups for the user and for you, with their ids.",
        annotations(read_only_hint = true)
    )]
    async fn todo_list(&self) -> CallToolResult {
        self.todos(McpListTodos {}).await
    }

    #[tool(
        description = "Record to-dos in this conversation's to-do panel, which the user sees and ticks off: what the user has to do (owner user, the default) or what you will do (owner agent). Items join an open group with the same title; items it already has are skipped.",
        annotations(read_only_hint = false, idempotent_hint = true)
    )]
    async fn todo_add(
        &self,
        Parameters(add): Parameters<AddTodos>,
    ) -> CallToolResult {
        self.todos(add).await
    }

    #[tool(
        description = "Tick off a to-do item, or every item of a group when no item is given; done false opens it again.",
        annotations(read_only_hint = false, idempotent_hint = true)
    )]
    async fn todo_check(
        &self,
        Parameters(check): Parameters<TodoCheck>,
    ) -> CallToolResult {
        self.todos(McpCheckTodo { check }).await
    }
}

#[tool_handler(router = self.tool_router, name = "helm")]
impl rmcp::ServerHandler for HelmTools {}

impl HelmTools {
    /// The tools the core gives the conversation of `token`; all of them
    /// when the core cannot say, as it refuses what was not given anyway.
    pub async fn new(paths: HelmPaths, token: String) -> Self {
        let mut tools = Self {
            paths,
            token,
            tool_router: Self::tool_router(),
        };
        match tools.call(McpTools {}).await {
            Ok(sets) => {
                if !sets.todos {
                    for name in ["todo_list", "todo_add", "todo_check"] {
                        tools.tool_router.remove_route(name);
                    }
                }
                if !sets.commands {
                    for name in ["terminal_run", "terminal_stop"] {
                        tools.tool_router.remove_route(name);
                    }
                }
                tracing::info!("serving tool sets {:?}", sets);
            }
            Err(error) => {
                tracing::warn!(
                    "cannot read the tool sets, serving all: {}",
                    error
                );
            }
        }
        tools
    }

    /// Serves MCP on stdin and stdout until the agent closes them.
    pub async fn serve_stdio(self) -> std::io::Result<()> {
        let running = self
            .serve(rmcp::transport::stdio())
            .await
            .map_err(std::io::Error::other)?;
        let reason = running.waiting().await.map_err(std::io::Error::other)?;
        tracing::info!("MCP session ended: {:?}", reason);
        Ok(())
    }
}
