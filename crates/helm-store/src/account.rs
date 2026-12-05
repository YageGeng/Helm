//! Agent accounts (`docs/specs/M5-accounts.md` §3.1).

use helm_protocol::model::{Account, AccountId, ConversationId};

use crate::{Store, StoreError, logged, now_ms};

impl Store {
    /// Adds `account` as given; the core chooses its id and directory.
    pub async fn create_account(
        &self,
        account: &Account,
    ) -> Result<(), StoreError> {
        let home_dir = account.home_dir.to_str().ok_or_else(|| {
            StoreError::InvalidPath(account.home_dir.display().to_string())
        })?;
        logged(
            "creating an account",
            sqlx::query(
                "INSERT INTO accounts
                     (id, agent_id, label, email, home_dir, limited_until,
                      last_used_at, created_at)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(&account.id)
            .bind(&account.agent_id)
            .bind(&account.label)
            .bind(&account.email)
            .bind(home_dir)
            .bind(account.limited_until)
            .bind(account.last_used_at)
            .bind(account.created_at)
            .execute(&self.pool)
            .await,
        )?;
        tracing::info!(
            "created {} account {} in {}",
            account.agent_id,
            account.id,
            home_dir
        );
        Ok(())
    }

    /// Every account, by agent then age.
    pub async fn list_accounts(&self) -> Result<Vec<Account>, StoreError> {
        logged(
            "listing accounts",
            sqlx::query_as(
                "SELECT * FROM accounts ORDER BY agent_id, created_at, id",
            )
            .fetch_all(&self.pool)
            .await,
        )
    }

    /// One account, if it exists.
    pub async fn account(
        &self,
        id: &AccountId,
    ) -> Result<Option<Account>, StoreError> {
        logged(
            "reading an account",
            sqlx::query_as("SELECT * FROM accounts WHERE id = ?")
                .bind(id)
                .fetch_optional(&self.pool)
                .await,
        )
    }

    /// Renames an account.
    pub async fn rename_account(
        &self,
        id: &AccountId,
        label: &str,
    ) -> Result<Account, StoreError> {
        tracing::info!("renaming account {}", id);
        logged(
            "renaming an account",
            sqlx::query_as(
                "UPDATE accounts SET label = ? WHERE id = ? RETURNING *",
            )
            .bind(label)
            .bind(id)
            .fetch_optional(&self.pool)
            .await,
        )?
        .ok_or_else(|| StoreError::NotFound(format!("account {id}")))
    }

    /// Records who is signed in to an account.
    pub async fn set_account_email(
        &self,
        id: &AccountId,
        email: Option<&str>,
    ) -> Result<(), StoreError> {
        tracing::info!("account {} signed in: {}", id, email.is_some());
        let result = logged(
            "setting an account's email",
            sqlx::query("UPDATE accounts SET email = ? WHERE id = ?")
                .bind(email)
                .bind(id)
                .execute(&self.pool)
                .await,
        )?;
        if result.rows_affected() == 0 {
            tracing::warn!("account {} not found to set its email", id);
            return Err(StoreError::NotFound(format!("account {id}")));
        }
        Ok(())
    }

    /// Marks an account's quota used up until `until`, Unix milliseconds.
    pub async fn set_account_limited(
        &self,
        id: &AccountId,
        until: i64,
    ) -> Result<(), StoreError> {
        tracing::info!("account {} is limited until {}", id, until);
        self.update_account(id, "limited_until = ?", until).await
    }

    /// Records that an agent starts as an account now.
    pub async fn set_account_used(
        &self,
        id: &AccountId,
    ) -> Result<(), StoreError> {
        self.update_account(id, "last_used_at = ?", now_ms()).await
    }

    /// Sets one column of account `id`; `assignment` is a literal here.
    async fn update_account(
        &self,
        id: &AccountId,
        assignment: &'static str,
        value: i64,
    ) -> Result<(), StoreError> {
        let sql = format!("UPDATE accounts SET {assignment} WHERE id = ?");
        let result = logged(
            "updating an account",
            sqlx::query(sqlx::AssertSqlSafe(sql))
                .bind(value)
                .bind(id)
                .execute(&self.pool)
                .await,
        )?;
        if result.rows_affected() == 0 {
            tracing::warn!("account {} not found for an update", id);
            return Err(StoreError::NotFound(format!("account {id}")));
        }
        Ok(())
    }

    /// The conversations set to run as an account.
    pub async fn conversations_on_account(
        &self,
        id: &AccountId,
    ) -> Result<Vec<ConversationId>, StoreError> {
        logged(
            "listing an account's conversations",
            sqlx::query_scalar(
                "SELECT id FROM conversations WHERE account_id = ?",
            )
            .bind(id)
            .fetch_all(&self.pool)
            .await,
        )
    }

    /// Removes an account; its conversations go back to the default login.
    pub async fn delete_account(
        &self,
        id: &AccountId,
    ) -> Result<(), StoreError> {
        let mut transaction =
            logged("starting a transaction", self.pool.begin().await)?;
        // No foreign key does this (see migration 0004).
        logged(
            "clearing an account's conversations",
            sqlx::query(
                "UPDATE conversations SET account_id = NULL
                 WHERE account_id = ?",
            )
            .bind(id)
            .execute(&mut *transaction)
            .await,
        )?;
        let result = logged(
            "deleting an account",
            sqlx::query("DELETE FROM accounts WHERE id = ?")
                .bind(id)
                .execute(&mut *transaction)
                .await,
        )?;
        if result.rows_affected() == 0 {
            tracing::warn!("account {} not found to delete", id);
            return Err(StoreError::NotFound(format!("account {id}")));
        }
        logged("committing", transaction.commit().await)?;
        tracing::info!("deleted account {}", id);
        Ok(())
    }
}
