//! helm-mcp: the MCP server Helm gives every agent session
//! (`docs/specs/M5-agents.md` §2). The agent starts it over stdio as
//! `helm mcp`; each tool call becomes one `mcp.*` request to the core,
//! made with the conversation's own token.

use std::fmt;

use helm_client::CoreClient;
use helm_protocol::HelmPaths;
use helm_protocol::core::{
    AddTodos, AgentDispatch, ClientKind, CommandOutput, CoreEndpoint,
    CoreMethod, McpAgentStatus, McpCancelCall, McpCheckTodo, McpListAgents,
    McpListTodos, McpTeamRoster, McpTools, ReadCommand, RunCommand,
    StopCommand, TeamDispatch, TeamFinish, TodoCheck,
};
use helm_protocol::delegation::{AgentCall, CallState, CallTarget};
use helm_protocol::team::{TeamRoster, TeamRunState};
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

/// Whom a conversation may delegate to, as an agent reads it.
struct TargetText<'a>(&'a [CallTarget]);

impl fmt::Display for TargetText<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0.is_empty() {
            return f.write_str("No one to delegate to.");
        }
        for target in self.0 {
            let mode = if target.read_only {
                "read-only"
            } else {
                "can write"
            };
            match &target.profile_id {
                Some(id) => write!(f, "- {} (profile_id {id}", target.name)?,
                None => write!(
                    f,
                    "- {} (agent_id {}",
                    target.name, target.agent_id
                )?,
            }
            writeln!(f, ", {mode}): {}", target.description)?;
        }
        Ok(())
    }
}

/// Delegations as an agent reads them.
struct CallText<'a>(&'a [AgentCall]);

impl fmt::Display for CallText<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0.is_empty() {
            return f.write_str("No delegations.");
        }
        for call in self.0 {
            let state = match call.state {
                CallState::Queued => "queued",
                CallState::Running => "running",
                CallState::Completed => "completed",
                CallState::Failed => "failed",
                CallState::Cancelled => "cancelled",
            };
            writeln!(
                f,
                "## {} (call {}, ref {}, {state})",
                call.instruction.lines().next().unwrap_or_default(),
                call.id,
                call.call_ref
            )?;
            if let Some(result) = &call.result {
                writeln!(f, "{result}")?;
            }
            if let Some(error) = &call.error {
                writeln!(f, "error: {error}")?;
            }
        }
        Ok(())
    }
}

/// A team run as its leader and members read it.
struct RosterText<'a>(&'a TeamRoster);

impl fmt::Display for RosterText<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let TeamRoster { team, run, works } = self.0;
        let state = match run.state {
            TeamRunState::Running => "running",
            TeamRunState::Review => "finished, waiting for the user",
            TeamRunState::Cancelled => "cancelled",
        };
        writeln!(f, "# Team {} ({state})", team.name)?;
        writeln!(f, "Leader: {}", team.leader.name)?;
        for member in &team.members {
            let mode = if member.read_only {
                "read-only"
            } else {
                "can write"
            };
            writeln!(
                f,
                "- member_id {}: {}, {mode}: {}",
                member.id, member.name, member.role
            )?;
        }
        writeln!(f, "\n# Works")?;
        write!(f, "{}", CallText(works))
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
        description = "List the agents this conversation may delegate subtasks to: saved profiles and agents called as they are.",
        annotations(read_only_hint = true)
    )]
    async fn agent_list(&self) -> CallToolResult {
        self.answer(McpListAgents {}, |targets| {
            TargetText(&targets).to_string()
        })
        .await
    }

    #[tool(
        description = "Delegate a subtask to a profile or an agent from agent_list. Returns at once; the child works on its own and its result comes back to you as a message after your turn ends. Give the child everything it needs in the instruction: it sees nothing else.",
        annotations(read_only_hint = false)
    )]
    async fn agent_dispatch(
        &self,
        Parameters(dispatch): Parameters<AgentDispatch>,
    ) -> CallToolResult {
        self.answer(dispatch, |call| {
            format!(
                "delegated as call {} ({:?}); the result comes back after your turn",
                call.id, call.state
            )
        })
        .await
    }

    #[tool(
        description = "List the subtasks this conversation delegated, with their state and results. Results read here are not sent to you again.",
        annotations(read_only_hint = true)
    )]
    async fn agent_status(&self) -> CallToolResult {
        self.answer(McpAgentStatus {}, |calls| CallText(&calls).to_string())
            .await
    }

    #[tool(
        description = "Cancel a subtask this conversation delegated.",
        annotations(read_only_hint = false, idempotent_hint = true)
    )]
    async fn agent_cancel(
        &self,
        Parameters(cancel): Parameters<McpCancelCall>,
    ) -> CallToolResult {
        self.answer(cancel, |call| {
            format!("call {} is {:?}", call.id, call.state)
        })
        .await
    }

    #[tool(
        description = "Show the team this conversation works in: its leader, its members with their member_id and role, and every work handed out so far with its state and result.",
        annotations(read_only_hint = true)
    )]
    async fn team_roster(&self) -> CallToolResult {
        self.answer(McpTeamRoster {}, |roster| RosterText(&roster).to_string())
            .await
    }

    #[tool(
        description = "As the team's leader, hand a member a work. Returns at once; the member does one work at a time and only one member writes at a time, and the result comes back to you as a message after your turn ends. Give the member everything it needs in the instruction: it sees nothing else of the task. To try a failed work again, pass its call id as retry_of.",
        annotations(read_only_hint = false)
    )]
    async fn team_dispatch(
        &self,
        Parameters(dispatch): Parameters<TeamDispatch>,
    ) -> CallToolResult {
        self.answer(dispatch, |call| {
            format!(
                "handed out as call {} ({}, {:?}); the result comes back after your turn",
                call.id, call.call_ref, call.state
            )
        })
        .await
    }

    #[tool(
        description = "As the team's leader, hand the finished task to the user for review, with a summary of what the team did. Refused while a work is queued or running, or a failed one was not tried again.",
        annotations(read_only_hint = false)
    )]
    async fn team_finish(
        &self,
        Parameters(finish): Parameters<TeamFinish>,
    ) -> CallToolResult {
        self.answer(finish, |_| {
            "the task is waiting for the user's review; you are done".to_owned()
        })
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
                if !sets.delegation {
                    for name in [
                        "agent_list",
                        "agent_dispatch",
                        "agent_status",
                        "agent_cancel",
                    ] {
                        tools.tool_router.remove_route(name);
                    }
                }
                if !sets.team {
                    tools.tool_router.remove_route("team_roster");
                }
                if !sets.team_lead {
                    for name in ["team_dispatch", "team_finish"] {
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
