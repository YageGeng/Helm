//! Token use per turn (`docs/specs/M5-accounts.md` §3.1) and its
//! summaries (`docs/specs/M5-overview-schedules.md` §2.1).

use helm_protocol::model::{ConversationId, TurnUsage, UsageSummary};

use crate::{Store, StoreError, logged};

impl Store {
    /// Records one turn's token use; the agent and account are the
    /// conversation's as the turn ends.
    pub async fn record_usage(
        &self,
        usage: &TurnUsage,
    ) -> Result<(), StoreError> {
        logged(
            "recording usage",
            sqlx::query(
                "INSERT INTO usage
                     (conversation_id, account_id, agent_id, model,
                      input_tokens, output_tokens, cached_tokens,
                      cost_micros, at)
                 SELECT id, account_id, agent_id, ?, ?, ?, ?, ?, ?
                 FROM conversations WHERE id = ?",
            )
            .bind(&usage.model)
            .bind(usage.input_tokens)
            .bind(usage.output_tokens)
            .bind(usage.cached_tokens)
            .bind(usage.cost_micros)
            .bind(usage.at)
            .bind(&usage.conversation_id)
            .execute(&self.pool)
            .await,
        )?;
        Ok(())
    }

    /// A conversation's turns' token use, oldest first.
    pub async fn usage_of(
        &self,
        conversation_id: &ConversationId,
    ) -> Result<Vec<TurnUsage>, StoreError> {
        logged(
            "reading usage",
            sqlx::query_as(
                "SELECT conversation_id, account_id, model, input_tokens,
                        output_tokens,
                        cached_tokens, cost_micros, at
                 FROM usage WHERE conversation_id = ? ORDER BY at, id",
            )
            .bind(conversation_id)
            .fetch_all(&self.pool)
            .await,
        )
    }

    /// Token use of the last `days` local days (today included), of
    /// `agent_id` or every agent. Days follow this machine's time zone.
    pub async fn usage_summary(
        &self,
        days: u32,
        agent_id: Option<&str>,
    ) -> Result<UsageSummary, StoreError> {
        let range = UsageRange {
            since: format!("-{} days", days.saturating_sub(1)),
            agent_id,
        };
        let pool = &self.pool;
        let totals =
            range.query(format!("{SCOPED} SELECT {TOTALS} FROM scoped"));
        let days_sql = format!(
            "{SCOPED}, days(day) AS (
                 SELECT date('now', 'localtime', ?1)
                 UNION ALL SELECT date(day, '+1 day') FROM days
                 WHERE day < date('now', 'localtime'))
             SELECT day, {TOTALS} FROM days
             LEFT JOIN scoped ON {LOCAL_DAY} = day
             GROUP BY day ORDER BY day"
        );
        let models = format!(
            "{SCOPED} SELECT agent_id, model, {TOTALS} FROM scoped
             GROUP BY agent_id, model {MOST}"
        );
        let accounts = format!(
            "{SCOPED} SELECT agent_id, account_id, {TOTALS} FROM scoped
             GROUP BY agent_id, account_id {MOST}"
        );
        let summary = UsageSummary {
            totals: logged("summing usage", totals.fetch_one(pool).await)?,
            days: logged(
                "summing usage per day",
                range.query(days_sql).fetch_all(pool).await,
            )?,
            models: logged(
                "summing usage per model",
                range.query(models).fetch_all(pool).await,
            )?,
            accounts: logged(
                "summing usage per account",
                range.query(accounts).fetch_all(pool).await,
            )?,
        };
        tracing::debug!(
            "usage of {} days ({:?}): {} turns",
            days,
            agent_id,
            summary.totals.turns
        );
        Ok(summary)
    }
}

/// Which turns a usage summary covers: `since` is how far back its
/// first day is (`-6 days`), `agent_id` the agent or every one.
struct UsageRange<'a> {
    since: String,
    agent_id: Option<&'a str>,
}

impl<'a> UsageRange<'a> {
    /// `sql`, built from this file's literals only, with the range bound
    /// as [`SCOPED`] expects.
    fn query<'q, T>(
        &'q self,
        sql: String,
    ) -> sqlx::query::QueryAs<'q, sqlx::Sqlite, T, sqlx::sqlite::SqliteArguments>
    where
        T: for<'r> sqlx::FromRow<'r, sqlx::sqlite::SqliteRow>,
    {
        sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(&self.since)
            .bind(self.agent_id)
    }
}

/// A turn's local day, `YYYY-MM-DD`.
const LOCAL_DAY: &str = "date(at / 1000, 'unixepoch', 'localtime')";

/// The turns in range: `?1` is how far back the first day is (`-6 days`),
/// `?2` the agent or NULL for all.
const SCOPED: &str = "WITH scoped AS (
    SELECT * FROM usage
    WHERE date(at / 1000, 'unixepoch', 'localtime')
          >= date('now', 'localtime', ?1)
      AND (?2 IS NULL OR agent_id = ?2))";

/// The `UsageTotals` columns; `COUNT(at)` so a day without turns counts
/// none.
const TOTALS: &str = "COUNT(at) AS turns,
    COALESCE(SUM(input_tokens), 0) AS input_tokens,
    COALESCE(SUM(output_tokens), 0) AS output_tokens,
    COALESCE(SUM(cached_tokens), 0) AS cached_tokens,
    SUM(cost_micros) AS cost_micros,
    COUNT(cost_micros) AS priced_turns";

/// Most tokens first.
const MOST: &str = "ORDER BY SUM(input_tokens) + SUM(output_tokens) DESC";
