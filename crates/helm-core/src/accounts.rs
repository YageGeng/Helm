//! Agent accounts (`docs/specs/M5-accounts.md` §3.1–3.3, 3.8): their rows,
//! their configuration directories and the terminal that signs them in.

use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::Arc;

use helm_agents::{AgentAdapter, find_adapter};
use helm_protocol::HelmPaths;
use helm_protocol::core::{
    Ack, AddAccount, CoreEvent, DeleteAccount, LoginAccount, LoginEnded,
    LoginOutcome, RenameAccount, RpcError, SetConversationAccount,
    TerminalOpened,
};
use helm_protocol::model::{Account, AccountId, Conversation};
use helm_store::{Store, now_ms};
use tokio::sync::broadcast;

use crate::quotas::Quotas;
use crate::session::Sessions;
use crate::terminals::Terminals;

/// Size a login terminal starts at; the panel resizes it once shown.
const LOGIN_TERMINAL: (u16, u16) = (80, 24);

/// The accounts service behind the `account.*` methods.
pub(crate) struct Accounts {
    paths: HelmPaths,
    store: Store,
    events: broadcast::Sender<CoreEvent>,
    sessions: Arc<Sessions>,
    quotas: Arc<Quotas>,
}

impl Accounts {
    /// Accounts kept in `store`, their directories under `paths`.
    pub(crate) fn new(
        paths: HelmPaths,
        store: Store,
        events: broadcast::Sender<CoreEvent>,
        sessions: Arc<Sessions>,
        quotas: Arc<Quotas>,
    ) -> Self {
        Self {
            paths,
            store,
            events,
            sessions,
            quotas,
        }
    }

    /// The adapter of `agent_id` if it supports accounts.
    fn adapter(agent_id: &str) -> Result<&'static dyn AgentAdapter, RpcError> {
        find_adapter(agent_id)
            .filter(|adapter| adapter.accounts().is_some())
            .ok_or_else(|| {
                tracing::warn!("agent {} has no accounts", agent_id);
                RpcError::new(
                    RpcError::INVALID_PARAMS,
                    format!("agent {agent_id} does not support accounts"),
                )
            })
    }

    /// Creates `account`'s directory and links its shared parts to the
    /// user's own directory; run before every login and launch.
    pub(crate) fn prepare_home(
        adapter: &dyn AgentAdapter,
        account: &Account,
    ) -> std::io::Result<()> {
        let user_home = std::env::home_dir()
            .and_then(|os_home| adapter.user_home(&os_home))
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "the user's home directory is unknown",
                )
            })?;
        adapter.prepare_home(&account.home_dir, &user_home)
    }

    /// One account, or `NOT_FOUND`.
    async fn existing(&self, id: &AccountId) -> Result<Account, RpcError> {
        self.store.account(id).await?.ok_or_else(|| {
            tracing::warn!("account {} not found", id);
            RpcError::new(RpcError::NOT_FOUND, format!("account {id}"))
        })
    }

    /// A label trimmed, or `INVALID_PARAMS` when blank.
    fn label(label: &str) -> Result<String, RpcError> {
        let label = label.trim();
        if label.is_empty() {
            return Err(RpcError::new(
                RpcError::INVALID_PARAMS,
                "an account needs a name",
            ));
        }
        Ok(label.to_owned())
    }

    /// Tells clients every account as it now stands.
    async fn notify(&self) {
        self.sessions.notify_accounts().await;
    }

    /// `account.list`.
    pub(crate) async fn list(&self) -> Result<Vec<Account>, RpcError> {
        Ok(self.store.list_accounts().await?)
    }

    /// `account.add`: the row and an empty, private directory; the shared
    /// links are made when it first logs in or runs.
    pub(crate) async fn add(
        &self,
        add: AddAccount,
    ) -> Result<Account, RpcError> {
        Self::adapter(&add.agent_id)?;
        let label = Self::label(&add.label)?;
        let id = AccountId::random();
        let accounts_dir = self.paths.accounts_dir();
        let home_dir = accounts_dir.join(&add.agent_id).join(&id.0);
        std::fs::create_dir_all(&home_dir)
            .and_then(|()| {
                // Account directories hold credentials.
                std::fs::set_permissions(
                    &accounts_dir,
                    std::fs::Permissions::from_mode(0o700),
                )
            })
            .map_err(|error| {
                tracing::error!(
                    "creating {} failed: {}",
                    home_dir.display(),
                    error
                );
                RpcError::new(RpcError::INTERNAL_ERROR, error.to_string())
            })?;
        let account = Account::builder()
            .id(id)
            .agent_id(add.agent_id)
            .label(label)
            .home_dir(home_dir)
            .created_at(now_ms())
            .build();
        self.store.create_account(&account).await?;
        self.notify().await;
        Ok(account)
    }

    /// `account.login`: prepares the directory and opens a terminal
    /// running the agent's login as the account; once it exits, the
    /// identity it left decides what happens to the account (§3.3).
    pub(crate) async fn login(
        self: &Arc<Self>,
        terminals: &Terminals,
        login: LoginAccount,
    ) -> Result<TerminalOpened, RpcError> {
        let account = self.existing(&login.account_id).await?;
        let adapter = Self::adapter(&account.agent_id)?;
        Self::prepare_home(adapter, &account).map_err(|error| {
            tracing::error!(
                "preparing the home of account {} failed: {}",
                account.id,
                error
            );
            RpcError::new(RpcError::INTERNAL_ERROR, error.to_string())
        })?;
        let launch = adapter.login(&account.home_dir).ok_or_else(|| {
            RpcError::new(RpcError::INVALID_PARAMS, "no login command")
        })?;
        let (cols, rows) = LOGIN_TERMINAL;
        let (opened, exit) = terminals.run(launch, cols, rows).await?;
        tracing::info!(
            "login of account {} runs in terminal {}",
            account.id,
            opened.terminal_id
        );
        let accounts = Arc::clone(self);
        tokio::spawn(async move {
            let code = exit.await.ok().flatten();
            tracing::info!(
                "login of account {} exited with {:?}",
                account.id,
                code
            );
            accounts.finish_login(&account.id).await;
        });
        Ok(opened)
    }

    /// Reads who signed in to `id` and keeps, updates or removes it.
    async fn finish_login(&self, id: &AccountId) {
        let account = match self.store.account(id).await {
            Ok(Some(account)) => account,
            Ok(None) => {
                tracing::info!("account {} was deleted during its login", id);
                return;
            }
            Err(error) => {
                tracing::error!("reading account {} failed: {}", id, error);
                return;
            }
        };
        let email = find_adapter(&account.agent_id)
            .and_then(|adapter| adapter.account_email(&account.home_dir));
        let accounts = match self.store.list_accounts().await {
            Ok(accounts) => accounts,
            Err(error) => {
                tracing::error!("listing accounts failed: {}", error);
                return;
            }
        };
        let outcome = LoginCheck {
            account: &account,
            accounts: &accounts,
        }
        .outcome(email);
        tracing::debug!("login of account {} ended: {:?}", id, outcome);
        tracing::info!("login of account {} ended", id);
        let applied = match &outcome {
            LoginOutcome::SignedIn { email } => self
                .store
                .set_account_email(id, Some(email))
                .await
                .map_err(RpcError::from),
            LoginOutcome::Unchanged => Ok(()),
            LoginOutcome::NotSignedIn | LoginOutcome::Duplicate { .. } => {
                self.remove(&account).await.map_err(|error| {
                    tracing::warn!("removing account {} failed: {}", id, error);
                    error
                })
            }
        };
        if let Err(error) = applied {
            tracing::error!("applying the login of {} failed: {}", id, error);
        }
        self.notify().await;
        let signed_in = matches!(outcome, LoginOutcome::SignedIn { .. });
        let _ = self.events.send(CoreEvent::LoginEnded(LoginEnded {
            account_id: id.clone(),
            outcome,
        }));
        // A fresh login has a fresh token: read its quota at once.
        if signed_in {
            self.quotas.refresh(&account).await;
        }
    }

    /// `account.rename`.
    pub(crate) async fn rename(
        &self,
        rename: RenameAccount,
    ) -> Result<Account, RpcError> {
        let label = Self::label(&rename.label)?;
        let account = self
            .store
            .rename_account(&rename.account_id, &label)
            .await?;
        self.notify().await;
        Ok(account)
    }

    /// `account.delete`: stops the agents running as it, then removes it.
    pub(crate) async fn delete(
        &self,
        delete: DeleteAccount,
    ) -> Result<Ack, RpcError> {
        let account = self.existing(&delete.account_id).await?;
        for conversation_id in
            self.store.conversations_on_account(&account.id).await?
        {
            tracing::info!(
                "stopping {} before deleting account {}",
                conversation_id,
                account.id
            );
            self.sessions.stop(&conversation_id).await;
        }
        self.remove(&account).await?;
        self.notify().await;
        Ok(Ack {})
    }

    /// Deletes `account`'s row and directory. The directory's links are
    /// removed, never followed into the user's own directory.
    async fn remove(&self, account: &Account) -> Result<(), RpcError> {
        self.store.delete_account(&account.id).await?;
        self.quotas.forget(&account.id);
        let home: PathBuf = account.home_dir.clone();
        // Only ever delete under Helm's own accounts folder.
        if !home.starts_with(self.paths.accounts_dir()) {
            tracing::warn!(
                "kept {}: not under the accounts folder",
                home.display()
            );
            return Ok(());
        }
        match std::fs::remove_dir_all(&home) {
            Ok(()) => tracing::info!("removed {}", home.display()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                tracing::warn!("removing {} failed: {}", home.display(), error);
            }
        }
        Ok(())
    }

    /// `conversation.set_account`: the agent runs as the account from its
    /// next start, so an idle session is stopped; refused during a turn.
    pub(crate) async fn set_conversation_account(
        &self,
        set: SetConversationAccount,
    ) -> Result<Conversation, RpcError> {
        let id = &set.conversation_id;
        let conversation =
            self.store.conversation(id).await?.ok_or_else(|| {
                RpcError::new(RpcError::NOT_FOUND, format!("conversation {id}"))
            })?;
        if let Some(account_id) = &set.account_id {
            let account = self.existing(account_id).await?;
            if account.agent_id != conversation.agent_id {
                tracing::warn!(
                    "account {} is for {}, not {}",
                    account_id,
                    account.agent_id,
                    conversation.agent_id
                );
                return Err(RpcError::new(
                    RpcError::INVALID_PARAMS,
                    format!("account {account_id} is for another agent"),
                ));
            }
        }
        if conversation.status.is_busy() {
            return Err(RpcError::new(
                RpcError::CONVERSATION_BUSY,
                "cannot switch accounts during a turn",
            ));
        }
        self.store
            .set_conversation_account(
                id,
                set.account_id.as_ref(),
                set.account_id.is_some(),
            )
            .await?;
        self.sessions.stop(id).await;
        let changed = self.store.conversation(id).await?.ok_or_else(|| {
            RpcError::new(RpcError::NOT_FOUND, format!("conversation {id}"))
        })?;
        let _ = self
            .events
            .send(CoreEvent::ConversationChanged(changed.clone()));
        Ok(changed)
    }
}

/// The decision a finished login leads to, from the identity found in
/// the account's directory and the agent's other accounts.
struct LoginCheck<'a> {
    account: &'a Account,
    accounts: &'a [Account],
}

impl LoginCheck<'_> {
    /// What to do with the account given who is signed in to it.
    fn outcome(&self, email: Option<String>) -> LoginOutcome {
        let Some(email) = email else {
            // A failed re-login leaves the earlier login in place.
            return match self.account.email {
                Some(_) => LoginOutcome::Unchanged,
                None => LoginOutcome::NotSignedIn,
            };
        };
        let taken = self.accounts.iter().any(|other| {
            other.id != self.account.id
                && other.agent_id == self.account.agent_id
                && other
                    .email
                    .as_deref()
                    .is_some_and(|known| known.eq_ignore_ascii_case(&email))
        });
        // shortcut: only a new account is dropped as a duplicate; a
        // re-login into someone already listed keeps both, the user
        // deletes one.
        if taken && self.account.email.is_none() {
            LoginOutcome::Duplicate { email }
        } else {
            LoginOutcome::SignedIn { email }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A codex account signed in as `email`.
    fn account(id: &str, email: Option<&str>) -> Account {
        Account::builder()
            .id(AccountId(id.to_owned()))
            .agent_id("codex-acp")
            .label(id)
            .email(email.map(str::to_owned))
            .home_dir(PathBuf::from("/tmp/x"))
            .created_at(0)
            .build()
    }

    #[test]
    fn a_login_without_identity_drops_only_a_new_account() {
        let new = account("new", None);
        let old = account("old", Some("a@example.invalid"));
        let all = [new.clone(), old.clone()];
        let check = |account| LoginCheck {
            account,
            accounts: &all,
        };
        assert_eq!(check(&new).outcome(None), LoginOutcome::NotSignedIn);
        assert_eq!(check(&old).outcome(None), LoginOutcome::Unchanged);
    }

    #[test]
    fn a_new_account_of_someone_listed_is_a_duplicate() {
        let new = account("new", None);
        let old = account("old", Some("A@example.invalid"));
        let mut claude = account("claude", Some("b@example.invalid"));
        claude.agent_id = "claude-acp".to_owned();
        let all = [new.clone(), old.clone(), claude];
        let check = LoginCheck {
            account: &new,
            accounts: &all,
        };
        assert_eq!(
            check.outcome(Some("a@example.invalid".to_owned())),
            LoginOutcome::Duplicate {
                email: "a@example.invalid".to_owned()
            }
        );
        // The same person on another agent is no duplicate.
        assert_eq!(
            check.outcome(Some("b@example.invalid".to_owned())),
            LoginOutcome::SignedIn {
                email: "b@example.invalid".to_owned()
            }
        );
        // Re-logging the listed account as itself keeps it.
        let again = LoginCheck {
            account: &old,
            accounts: &all,
        };
        assert_eq!(
            again.outcome(Some("a@example.invalid".to_owned())),
            LoginOutcome::SignedIn {
                email: "a@example.invalid".to_owned()
            }
        );
    }
}
