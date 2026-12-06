//! "My agents" (`docs/specs/M5-agents.md` §3.1).

use helm_protocol::profile::{AgentProfile, ProfileId};
use sqlx::types::Json;

use crate::{Store, StoreError, logged, now_ms};

impl Store {
    /// Every profile, in use ones first, then by name.
    pub async fn list_profiles(&self) -> Result<Vec<AgentProfile>, StoreError> {
        logged(
            "listing profiles",
            sqlx::query_as(
                "SELECT * FROM agent_profiles
                 ORDER BY archived_at IS NOT NULL, name COLLATE NOCASE",
            )
            .fetch_all(&self.pool)
            .await,
        )
    }

    /// The profile `id`, if any.
    pub async fn profile(
        &self,
        id: &ProfileId,
    ) -> Result<Option<AgentProfile>, StoreError> {
        logged(
            "reading a profile",
            sqlx::query_as("SELECT * FROM agent_profiles WHERE id = ?")
                .bind(id)
                .fetch_optional(&self.pool)
                .await,
        )
    }

    /// Whether a profile in use other than `except` is called `name`,
    /// ignoring case.
    pub async fn profile_name_taken(
        &self,
        name: &str,
        except: Option<&ProfileId>,
    ) -> Result<bool, StoreError> {
        let taken: Option<i64> = logged(
            "checking a profile name",
            sqlx::query_scalar(
                "SELECT 1 FROM agent_profiles
                 WHERE name = ? COLLATE NOCASE AND archived_at IS NULL
                   AND (? IS NULL OR id != ?)",
            )
            .bind(name)
            .bind(except)
            .bind(except)
            .fetch_optional(&self.pool)
            .await,
        )?;
        Ok(taken.is_some())
    }

    /// Writes `profile` as given, new or replacing the one with its id;
    /// its change time is stamped.
    pub async fn save_profile(
        &self,
        profile: &AgentProfile,
    ) -> Result<AgentProfile, StoreError> {
        let saved: AgentProfile = logged(
            "saving a profile",
            sqlx::query_as(
                "INSERT INTO agent_profiles
                     (id, name, description, instructions, agent_id,
                      options, read_only, callable, pinned, created_at,
                      updated_at, archived_at)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                 ON CONFLICT (id) DO UPDATE SET
                     name = excluded.name,
                     description = excluded.description,
                     instructions = excluded.instructions,
                     agent_id = excluded.agent_id,
                     options = excluded.options,
                     read_only = excluded.read_only,
                     callable = excluded.callable,
                     pinned = excluded.pinned,
                     updated_at = excluded.updated_at,
                     archived_at = excluded.archived_at
                 RETURNING *",
            )
            .bind(&profile.id)
            .bind(&profile.name)
            .bind(&profile.description)
            .bind(&profile.instructions)
            .bind(&profile.agent_id)
            .bind(Json(&profile.options))
            .bind(profile.read_only)
            .bind(profile.callable.as_ref().map(Json))
            .bind(profile.pinned)
            .bind(profile.created_at)
            .bind(now_ms())
            .bind(profile.archived_at)
            .fetch_one(&self.pool)
            .await,
        )?;
        tracing::info!("saved profile {} ({})", saved.id, saved.name);
        Ok(saved)
    }
}
