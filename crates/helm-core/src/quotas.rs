//! Account quotas (`docs/specs/M5-accounts.md` §3.4): every five minutes
//! the core asks each agent's usage endpoint about each Helm-managed
//! account that has a token, and keeps the readings in memory only.
//!
//! `shortcut:` the user's own (default) login is never polled, so Helm
//! never reads the user's own credentials; poll it once the user opts in.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use helm_agents::{AgentAdapter, QuotaRequest, find_adapter};
use helm_protocol::HelmPaths;
use helm_protocol::core::CoreEvent;
use helm_protocol::model::{Account, AccountId, AccountQuota};
use helm_store::{Store, now_ms};
use tokio::sync::broadcast;

/// How often every account's quota is read.
const POLL_EVERY: Duration = Duration::from_secs(5 * 60);
/// How long one usage request may take.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

/// The quota service behind `account.quotas` and `account.quota_refresh`.
pub(crate) struct Quotas {
    paths: HelmPaths,
    store: Store,
    events: broadcast::Sender<CoreEvent>,
    http: reqwest::Client,
    /// The last reading of each polled account.
    readings: Mutex<HashMap<AccountId, AccountQuota>>,
}

impl Quotas {
    /// Quotas of the accounts kept in `store`, their homes under `paths`.
    pub(crate) fn new(
        paths: HelmPaths,
        store: Store,
        events: broadcast::Sender<CoreEvent>,
    ) -> Self {
        Self {
            paths,
            store,
            events,
            http: reqwest::Client::new(),
            readings: Mutex::new(HashMap::new()),
        }
    }

    /// Reads every account's quota now and then every [`POLL_EVERY`],
    /// until the returned task is aborted.
    pub(crate) fn poll(
        self: &std::sync::Arc<Self>,
    ) -> tokio::task::JoinHandle<()> {
        let quotas = std::sync::Arc::clone(self);
        tokio::spawn(async move {
            let mut every = tokio::time::interval(POLL_EVERY);
            every.set_missed_tick_behavior(
                tokio::time::MissedTickBehavior::Delay,
            );
            loop {
                every.tick().await;
                quotas.refresh_all().await;
            }
        })
    }

    /// `account.quotas`: the last reading of every polled account.
    pub(crate) fn list(&self) -> Vec<AccountQuota> {
        self.readings
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .cloned()
            .collect()
    }

    /// Forgets `id`'s reading once the account is gone.
    pub(crate) fn forget(&self, id: &AccountId) {
        self.readings
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(id);
    }

    /// `account.quota_refresh` and the periodic poll: reads every account
    /// that has a token, then returns every reading.
    pub(crate) async fn refresh_all(&self) -> Vec<AccountQuota> {
        match self.store.list_accounts().await {
            Ok(accounts) => {
                tracing::debug!(
                    "reading the quota of {} accounts",
                    accounts.len()
                );
                for account in &accounts {
                    self.refresh(account).await;
                }
            }
            Err(error) => {
                tracing::warn!("listing accounts for quotas failed: {}", error);
            }
        }
        self.list()
    }

    /// Reads `account`'s quota if it is polled and has a token, keeps the
    /// reading and tells clients; sends nothing otherwise.
    pub(crate) async fn refresh(&self, account: &Account) {
        let accounts_dir = self.paths.accounts_dir();
        let Some(poll) = QuotaPoll::new(account, &accounts_dir) else {
            return;
        };
        let Some(request) = poll.request() else {
            return;
        };
        tracing::info!(
            "reading the quota of account {} from {}",
            account.id,
            request.url
        );
        let reply = self.send(request).await;
        let reading = poll.reading(reply, now_ms());
        match &reading.error {
            Some(error) => tracing::warn!(
                "reading the quota of account {} failed: {}",
                account.id,
                error
            ),
            None => tracing::info!(
                "account {} has {} quota windows",
                account.id,
                reading.windows.len()
            ),
        }
        self.readings
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(account.id.clone(), reading.clone());
        let _ = self.events.send(CoreEvent::AccountQuota(reading));
    }

    /// Sends `request` and reads its JSON reply; the error says why not,
    /// without the request's headers.
    async fn send(
        &self,
        request: QuotaRequest,
    ) -> Result<serde_json::Value, String> {
        let mut builder = self.http.get(request.url).timeout(REQUEST_TIMEOUT);
        for (name, value) in request.headers {
            builder = builder.header(name, value);
        }
        let reply = builder
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(|error| error.without_url().to_string())?;
        reply
            .json()
            .await
            .map_err(|error| error.without_url().to_string())
    }
}

/// One account about to be polled, with its adapter.
struct QuotaPoll<'a> {
    account: &'a Account,
    adapter: &'static dyn AgentAdapter,
}

impl<'a> QuotaPoll<'a> {
    /// `account`, when Helm manages it: its home is under `accounts_dir`
    /// and its agent is known.
    fn new(account: &'a Account, accounts_dir: &Path) -> Option<Self> {
        if !account.home_dir.starts_with(accounts_dir) {
            tracing::warn!(
                "not polling account {}: its home is not Helm's",
                account.id
            );
            return None;
        }
        Some(Self {
            account,
            adapter: find_adapter(&account.agent_id)?,
        })
    }

    /// The request for its quota; `None` without a token.
    fn request(&self) -> Option<QuotaRequest> {
        self.adapter.quota_request(&self.account.home_dir)
    }

    /// The reading `reply` makes, taken at `now`.
    fn reading(
        &self,
        reply: Result<serde_json::Value, String>,
        now: i64,
    ) -> AccountQuota {
        let reading = AccountQuota::builder()
            .account_id(self.account.id.clone())
            .checked_at(now);
        match reply {
            Ok(body) => {
                let windows = self.adapter.parse_quota(&body);
                // A reply with no window we know is as good as none.
                let error = windows
                    .is_empty()
                    .then(|| "the reply has no quota windows".to_owned());
                reading.windows(windows).error(error).build()
            }
            Err(error) => reading.error(Some(error)).build(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    /// A codex account whose home is `home`.
    fn account(home: PathBuf) -> Account {
        Account::builder()
            .id(AccountId("a1".to_owned()))
            .agent_id("codex-acp")
            .label("a1")
            .home_dir(home)
            .created_at(0)
            .build()
    }

    #[test]
    fn only_helm_accounts_with_a_token_are_polled() {
        let root = std::env::temp_dir()
            .join(format!("helm-quota-poll-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let accounts_dir = root.join("accounts");
        let home = accounts_dir.join("codex-acp").join("a1");
        std::fs::create_dir_all(&home).unwrap();

        let outside = account(root.join("elsewhere"));
        assert!(QuotaPoll::new(&outside, &accounts_dir).is_none());

        let managed = account(home.clone());
        let poll = QuotaPoll::new(&managed, &accounts_dir).unwrap();
        assert!(poll.request().is_none(), "no credential file, no request");
        std::fs::write(
            home.join("auth.json"),
            r#"{"tokens":{"access_token":"test-token"}}"#,
        )
        .unwrap();
        assert!(poll.request().is_some());
    }

    #[test]
    fn a_reply_or_an_error_becomes_a_reading() {
        let managed = account(PathBuf::from("/tmp/helm/accounts/codex-acp/a1"));
        let poll =
            QuotaPoll::new(&managed, Path::new("/tmp/helm/accounts")).unwrap();
        let body = serde_json::json!({"rate_limit": {
            "primary_window": {"used_percent": 10, "limit_window_seconds": 18_000}
        }});
        let read = poll.reading(Ok(body), 7);
        assert_eq!(read.account_id, managed.id);
        assert_eq!(read.checked_at, 7);
        assert_eq!(read.windows.len(), 1);
        assert_eq!(read.error, None);

        let empty = poll.reading(Ok(serde_json::json!({})), 7);
        assert!(empty.windows.is_empty() && empty.error.is_some());

        let failed = poll.reading(Err("HTTP status 401".to_owned()), 7);
        assert!(failed.windows.is_empty());
        assert_eq!(failed.error.as_deref(), Some("HTTP status 401"));
    }
}
