//! How Helm starts and talks to coding agents.
//!
//! Every agent is reached over ACP, Claude Code and Codex included (through
//! their ACP adapters, as Zed does). An [`AgentAdapter`] only covers what
//! ACP does not: where the ACP command comes from and how a launch is
//! isolated per account. Agents run inside the daemon; [`DaemonLines`]
//! carries their ACP traffic through it.

mod home;
mod quota;
mod transport;

use std::path::{Path, PathBuf};

use helm_protocol::daemon::Launch;
use helm_protocol::model::QuotaWindow;

pub use home::AccountHome;
pub use quota::{QuotaRequest, UsageLimit};
pub use transport::DaemonLines;

/// How an agent keeps accounts apart (`docs/specs/M5-accounts.md` §3.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AccountSupport {
    /// The variable that points the agent at a configuration directory.
    pub env: &'static str,
    /// Its default configuration directory, under the user's home.
    pub folder: &'static str,
    /// The command that signs in, program first.
    pub login: &'static [&'static str],
}

/// What Helm needs to know about one kind of agent beyond ACP itself.
pub trait AgentAdapter: Send + Sync {
    /// Stable identifier, also used as the ACP registry id.
    fn id(&self) -> &'static str;

    /// What the user sees it called.
    fn name(&self) -> &'static str;

    /// The program its launch runs; the agent is available when it is on
    /// `PATH`.
    fn program(&self) -> &'static str;

    /// Whether [`Self::program`] is on `PATH`. `shortcut:` presence only,
    /// no version or sign-in check; add those when an agent's old builds
    /// lack ACP.
    fn available(&self) -> bool {
        std::env::var_os("PATH").is_some_and(|path| {
            std::env::split_paths(&path)
                .any(|dir| dir.join(self.program()).is_file())
        })
    }

    /// Builds the command that starts the agent's ACP server in `cwd`.
    ///
    /// `account_home` is the isolated configuration directory of the
    /// account to run as; `None` uses the agent's own default login.
    fn launch(&self, cwd: &Path, account_home: Option<&Path>) -> Launch;

    /// How the agent keeps accounts apart; `None` when Helm cannot run it
    /// as more than the user's own login.
    fn accounts(&self) -> Option<&'static AccountSupport> {
        None
    }

    /// The user's own configuration directory: the agent's variable when
    /// set, else its folder under `os_home`.
    fn user_home(&self, os_home: &Path) -> Option<PathBuf> {
        let support = self.accounts()?;
        match std::env::var_os(support.env) {
            Some(dir) if !dir.is_empty() => Some(PathBuf::from(dir)),
            _ => Some(os_home.join(support.folder)),
        }
    }

    /// Creates the account directory `home` and links what all accounts
    /// share back to `user_home`; safe to run again before every launch.
    fn prepare_home(
        &self,
        home: &Path,
        _user_home: &Path,
    ) -> std::io::Result<()> {
        std::fs::create_dir_all(home)
    }

    /// Who is signed in to the account in `home`, if anyone.
    fn account_email(&self, _home: &Path) -> Option<String> {
        None
    }

    /// The terminal command that signs the account in `home` in.
    fn login(&self, home: &Path) -> Option<Launch> {
        let support = self.accounts()?;
        let (program, args) = support.login.split_first()?;
        tracing::info!("{} login runs in {}", self.id(), home.display());
        Some(
            Launch::builder()
                .command(*program)
                .args(args.iter().map(|arg| (*arg).to_owned()).collect())
                .cwd(home)
                .env(
                    [(support.env.to_owned(), home.display().to_string())]
                        .into(),
                )
                .build(),
        )
    }

    /// The request reading the quota of the account in `home`, from its
    /// own credential file; `None` when it has no token to ask with.
    fn quota_request(&self, _home: &Path) -> Option<QuotaRequest> {
        None
    }

    /// The quota windows in the usage endpoint's reply `body`.
    fn parse_quota(&self, _body: &serde_json::Value) -> Vec<QuotaWindow> {
        Vec::new()
    }

    /// Whether a failed prompt's error `data` says the quota is used up.
    fn usage_limit(&self, _data: &serde_json::Value) -> Option<UsageLimit> {
        None
    }

    /// Whether the session settings `options`, as a conversation keeps
    /// them, keep the agent from changing files; Helm's own tools then
    /// refuse to run commands for it.
    fn read_only(&self, _options: &serde_json::Value) -> bool {
        false
    }

    /// The settings that put the agent in its read-only mode; `None`
    /// when it has none, so a read-only profile cannot run on it.
    fn read_only_options(&self) -> Option<serde_json::Value> {
        None
    }
}

/// Every agent Helm can run.
pub const ADAPTERS: &[&dyn AgentAdapter] = &[
    &ClaudeAdapter,
    &CodexAdapter,
    &CliAdapter::GEMINI,
    &CliAdapter::OPENCODE,
    &CliAdapter::CURSOR,
];

/// The adapter whose [`AgentAdapter::id`] is `id`.
pub fn find_adapter(id: &str) -> Option<&'static dyn AgentAdapter> {
    ADAPTERS.iter().copied().find(|adapter| adapter.id() == id)
}

/// Claude Code, through `@agentclientprotocol/claude-agent-acp`.
pub struct ClaudeAdapter;

impl AgentAdapter for ClaudeAdapter {
    fn id(&self) -> &'static str {
        "claude-acp"
    }

    fn name(&self) -> &'static str {
        "Claude Code"
    }

    fn program(&self) -> &'static str {
        "npx"
    }

    fn launch(&self, cwd: &Path, account_home: Option<&Path>) -> Launch {
        // shortcut: runs the pinned adapter through npx; replace with
        // registry-managed installs (as Zed does) in M2.
        tracing::info!(
            "launching Claude ACP adapter in {} with account home {:?}",
            cwd.display(),
            account_home
        );
        Launch::builder()
            .command("npx")
            .args(vec![
                "-y".into(),
                "@agentclientprotocol/claude-agent-acp@0.114.0".into(),
            ])
            .cwd(cwd)
            .env(
                account_home
                    .map(|home| {
                        (
                            "CLAUDE_CONFIG_DIR".to_owned(),
                            home.display().to_string(),
                        )
                    })
                    .into_iter()
                    .collect(),
            )
            .build()
    }

    fn accounts(&self) -> Option<&'static AccountSupport> {
        Some(&AccountSupport {
            env: "CLAUDE_CONFIG_DIR",
            folder: ".claude",
            login: &["claude", "auth", "login"],
        })
    }

    fn prepare_home(
        &self,
        home: &Path,
        user_home: &Path,
    ) -> std::io::Result<()> {
        AccountHome::new(home, user_home).prepare_claude()
    }

    fn account_email(&self, home: &Path) -> Option<String> {
        AccountHome::claude_email(home)
    }

    fn quota_request(&self, home: &Path) -> Option<QuotaRequest> {
        QuotaRequest::claude(home)
    }

    fn parse_quota(&self, body: &serde_json::Value) -> Vec<QuotaWindow> {
        quota::claude_windows(body)
    }

    fn usage_limit(&self, data: &serde_json::Value) -> Option<UsageLimit> {
        UsageLimit::claude(data)
    }

    fn read_only(&self, options: &serde_json::Value) -> bool {
        options.get("mode").and_then(serde_json::Value::as_str) == Some("plan")
    }

    fn read_only_options(&self) -> Option<serde_json::Value> {
        Some(serde_json::json!({ "mode": "plan" }))
    }
}

/// Codex, through `@agentclientprotocol/codex-acp`.
pub struct CodexAdapter;

impl AgentAdapter for CodexAdapter {
    fn id(&self) -> &'static str {
        "codex-acp"
    }

    fn name(&self) -> &'static str {
        "Codex"
    }

    fn program(&self) -> &'static str {
        "npx"
    }

    fn launch(&self, cwd: &Path, account_home: Option<&Path>) -> Launch {
        // shortcut: same npx launch as Claude; registry installs come in M2.
        tracing::info!(
            "launching Codex ACP adapter in {} with account home {:?}",
            cwd.display(),
            account_home
        );
        Launch::builder()
            .command("npx")
            .args(vec![
                "-y".into(),
                "@agentclientprotocol/codex-acp@2.13.0".into(),
            ])
            .cwd(cwd)
            .env(
                account_home
                    .map(|home| {
                        ("CODEX_HOME".to_owned(), home.display().to_string())
                    })
                    .into_iter()
                    .collect(),
            )
            .build()
    }

    fn accounts(&self) -> Option<&'static AccountSupport> {
        Some(&AccountSupport {
            env: "CODEX_HOME",
            folder: ".codex",
            login: &["codex", "login"],
        })
    }

    fn prepare_home(
        &self,
        home: &Path,
        user_home: &Path,
    ) -> std::io::Result<()> {
        AccountHome::new(home, user_home).prepare_codex()
    }

    fn account_email(&self, home: &Path) -> Option<String> {
        AccountHome::codex_email(home)
    }

    fn quota_request(&self, home: &Path) -> Option<QuotaRequest> {
        QuotaRequest::codex(home)
    }

    fn parse_quota(&self, body: &serde_json::Value) -> Vec<QuotaWindow> {
        quota::codex_windows(body)
    }

    fn usage_limit(&self, data: &serde_json::Value) -> Option<UsageLimit> {
        UsageLimit::codex(data)
    }

    fn read_only(&self, options: &serde_json::Value) -> bool {
        let said =
            |key: &str| options.get(key).and_then(serde_json::Value::as_str);
        said("mode") == Some("read-only")
            || said("collaboration_mode") == Some("plan")
    }

    fn read_only_options(&self) -> Option<serde_json::Value> {
        Some(serde_json::json!({ "mode": "read-only" }))
    }
}

/// An agent whose own CLI serves ACP: a program and its arguments.
pub struct CliAdapter {
    id: &'static str,
    name: &'static str,
    program: &'static str,
    args: &'static [&'static str],
    env: &'static [(&'static str, &'static str)],
}

impl CliAdapter {
    /// Gemini CLI.
    pub const GEMINI: Self = Self {
        id: "gemini",
        name: "Gemini",
        program: "gemini",
        args: &["--acp", "--skip-trust"],
        env: &[],
    };
    /// OpenCode, without its self-update.
    pub const OPENCODE: Self = Self {
        id: "opencode",
        name: "OpenCode",
        program: "opencode",
        args: &["acp"],
        env: &[("OPENCODE_DISABLE_AUTOUPDATE", "1")],
    };
    /// Cursor's agent CLI.
    pub const CURSOR: Self = Self {
        id: "cursor",
        name: "Cursor",
        program: "cursor-agent",
        args: &["acp"],
        env: &[],
    };
}

impl AgentAdapter for CliAdapter {
    fn id(&self) -> &'static str {
        self.id
    }

    fn name(&self) -> &'static str {
        self.name
    }

    fn program(&self) -> &'static str {
        self.program
    }

    fn launch(&self, cwd: &Path, account_home: Option<&Path>) -> Launch {
        // shortcut: these agents run on their default login; isolate
        // accounts once each one's config variable is known.
        if account_home.is_some() {
            tracing::warn!("{} ignores account homes for now", self.id);
        }
        tracing::info!("launching {} in {}", self.name, cwd.display());
        Launch::builder()
            .command(self.program)
            .args(self.args.iter().map(|arg| (*arg).to_owned()).collect())
            .cwd(cwd)
            .env(
                self.env
                    .iter()
                    .map(|(key, value)| {
                        ((*key).to_owned(), (*value).to_owned())
                    })
                    .collect(),
            )
            .build()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_home_goes_into_the_agents_own_variable() {
        let cwd = Path::new("/tmp");
        let home = Path::new("/tmp/helm-account");
        let claude = ClaudeAdapter.launch(cwd, Some(home));
        let codex = CodexAdapter.launch(cwd, Some(home));
        assert_eq!(
            claude.env.get("CLAUDE_CONFIG_DIR").map(String::as_str),
            Some("/tmp/helm-account")
        );
        assert_eq!(
            codex.env.get("CODEX_HOME").map(String::as_str),
            Some("/tmp/helm-account")
        );
        assert!(ClaudeAdapter.launch(cwd, None).env.is_empty());
    }

    #[test]
    fn login_runs_as_the_account_and_only_where_supported() {
        let home = Path::new("/tmp/helm-account");
        let codex = CodexAdapter.login(home).unwrap();
        assert_eq!(
            (codex.command.as_str(), codex.args.as_slice()),
            ("codex", ["login".to_owned()].as_slice())
        );
        assert_eq!(
            codex.env.get("CODEX_HOME").map(String::as_str),
            Some("/tmp/helm-account")
        );
        let claude = ClaudeAdapter.login(home).unwrap();
        assert_eq!(claude.args, ["auth", "login"]);
        assert_eq!(
            claude.env.get("CLAUDE_CONFIG_DIR").map(String::as_str),
            Some("/tmp/helm-account")
        );
        assert!(CliAdapter::GEMINI.login(home).is_none());
        assert!(CliAdapter::GEMINI.user_home(Path::new("/home/x")).is_none());
    }

    #[test]
    fn cli_agents_launch_their_own_acp_command() {
        let cwd = Path::new("/tmp");
        let gemini = CliAdapter::GEMINI.launch(cwd, None);
        assert_eq!(gemini.command, "gemini");
        assert_eq!(gemini.args, ["--acp", "--skip-trust"]);
        let opencode = CliAdapter::OPENCODE.launch(cwd, None);
        assert_eq!(opencode.args, ["acp"]);
        assert_eq!(
            opencode
                .env
                .get("OPENCODE_DISABLE_AUTOUPDATE")
                .map(String::as_str),
            Some("1")
        );
        assert_eq!(
            CliAdapter::CURSOR.launch(cwd, None).command,
            "cursor-agent"
        );
        assert!(find_adapter("cursor").is_some());
        let ids: std::collections::HashSet<_> =
            ADAPTERS.iter().map(|a| a.id()).collect();
        assert_eq!(ids.len(), ADAPTERS.len(), "ids are unique");
    }
}
