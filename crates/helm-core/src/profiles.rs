//! "My agents" (`docs/specs/M5-agents.md` §3): saved agents with a name,
//! a role and settings, which chats start from.

use std::fmt;

use helm_agents::find_adapter;
use helm_protocol::core::{CoreEvent, RpcError, SaveProfile};
use helm_protocol::model::NewConversation;
use helm_protocol::profile::{
    AgentProfile, MAX_PROFILE_DESCRIPTION, MAX_PROFILE_INSTRUCTIONS,
    MAX_PROFILE_NAME, ProfileId,
};
use helm_protocol::team::Team;
use helm_store::{Store, now_ms};
use tokio::sync::{Mutex, broadcast};

use crate::teams::Lead;

/// Reads, checks and saves profiles, one save at a time.
pub(crate) struct Profiles {
    store: Store,
    events: broadcast::Sender<CoreEvent>,
    /// A save checks the names in use, then writes: two at once could
    /// both take one name.
    saving: Mutex<()>,
}

/// What a conversation tells its agent before the first message
/// (§3.3, §5.3): ACP has no system prompt. Empty without a profile or
/// delegation.
pub(crate) struct Brief<'a> {
    /// The profile it runs as.
    pub(crate) profile: Option<&'a AgentProfile>,
    /// It may delegate (§5.1).
    pub(crate) delegates: bool,
    /// It leads this team's run on its task (§6.2).
    pub(crate) leads: Option<&'a Team>,
}

impl fmt::Display for Brief<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(profile) = self.profile {
            writeln!(
                f,
                "You are \"{}\", an agent the user set up in Helm. Follow this \
                 role for the whole conversation.",
                profile.name
            )?;
            let role = profile.instructions.trim();
            if !role.is_empty() {
                writeln!(f, "\n{role}")?;
            }
            if profile.read_only {
                writeln!(
                    f,
                    "\nThis conversation is read-only: do not change files and \
                     do not run commands that change anything."
                )?;
            }
        }
        if self.delegates {
            writeln!(
                f,
                "\nYou can hand subtasks to other agents with the helm MCP \
                 tools: agent_list shows whom, agent_dispatch hands one a \
                 subtask and returns at once, and its result comes back to you \
                 as a message after your turn. When the user @-mentions an \
                 agent, find it with agent_list and delegate to it; do not \
                 answer for it."
            )?;
        }
        if let Some(team) = self.leads {
            write!(f, "{}", Lead(team))?;
        }
        Ok(())
    }
}

/// `options` with `agent_id`'s read-only settings on top when
/// `read_only`; as they are for an agent without such settings.
pub(crate) fn locked_options(
    mut options: serde_json::Value,
    agent_id: &str,
    read_only: bool,
) -> serde_json::Value {
    if read_only
        && let Some(adapter) = find_adapter(agent_id)
        && let (Some(options), Some(serde_json::Value::Object(locked))) =
            (options.as_object_mut(), adapter.read_only_options())
    {
        options.extend(locked);
    }
    options
}

/// `text` trimmed; refused when longer than `most` characters, or empty
/// when `needed`.
pub(crate) fn checked(
    text: &str,
    most: usize,
    needed: bool,
    what: &str,
) -> Result<String, RpcError> {
    let text = text.trim();
    let count = text.chars().count();
    if count > most || (needed && count == 0) {
        let least = usize::from(needed);
        return Err(RpcError::refused(format!(
            "{what} must have {least} to {most} characters"
        )));
    }
    Ok(text.to_owned())
}

impl Profiles {
    /// Saves through `store` and tells `events`.
    pub(crate) fn new(
        store: Store,
        events: broadcast::Sender<CoreEvent>,
    ) -> Self {
        Self {
            store,
            events,
            saving: Mutex::new(()),
        }
    }

    /// The profile `id`, refused when there is none.
    async fn existing(&self, id: &ProfileId) -> Result<AgentProfile, RpcError> {
        self.store.profile(id).await?.ok_or_else(|| {
            RpcError::new(RpcError::NOT_FOUND, format!("no profile {id}"))
        })
    }

    /// Writes `profile` and tells every client.
    async fn write(
        &self,
        profile: &AgentProfile,
    ) -> Result<AgentProfile, RpcError> {
        let saved = self.store.save_profile(profile).await?;
        let _ = self.events.send(CoreEvent::ProfileChanged(saved.clone()));
        Ok(saved)
    }

    /// `profile.save`: a new profile, or the profile `save.id` changed,
    /// once its fields pass the checks of §3.2.
    pub(crate) async fn save(
        &self,
        save: SaveProfile,
    ) -> Result<AgentProfile, RpcError> {
        let name = checked(&save.name, MAX_PROFILE_NAME, true, "a name")?;
        let description = checked(
            &save.description,
            MAX_PROFILE_DESCRIPTION,
            false,
            "a description",
        )?;
        let instructions = checked(
            &save.instructions,
            MAX_PROFILE_INSTRUCTIONS,
            false,
            "the role",
        )?;
        let adapter = find_adapter(&save.agent_id).ok_or_else(|| {
            RpcError::refused(format!("unknown agent {}", save.agent_id))
        })?;
        if save.read_only && adapter.read_only_options().is_none() {
            return Err(RpcError::refused(format!(
                "{} has no read-only mode",
                save.agent_id
            )));
        }
        if !save.options.is_object() {
            return Err(RpcError::refused("options must be an object"));
        }
        let _saving = self.saving.lock().await;
        let earlier = match &save.id {
            Some(id) => Some(self.existing(id).await?),
            None => None,
        };
        for callee in save.callable.iter().flatten() {
            if save.id.as_ref() == Some(callee) {
                return Err(RpcError::refused(
                    "an agent cannot delegate to itself",
                ));
            }
            if self.existing(callee).await?.archived_at.is_some() {
                return Err(RpcError::refused(format!(
                    "profile {callee} is archived"
                )));
            }
        }
        if self
            .store
            .profile_name_taken(&name, save.id.as_ref())
            .await?
        {
            return Err(RpcError::refused(format!(
                "an agent is already called {name}"
            )));
        }
        let now = now_ms();
        let profile = AgentProfile::builder()
            .id(save.id.unwrap_or_else(ProfileId::random))
            .name(name)
            .description(description)
            .instructions(instructions)
            .agent_id(save.agent_id)
            .options(save.options)
            .read_only(save.read_only)
            .callable(save.callable)
            .pinned(save.pinned)
            .created_at(earlier.as_ref().map_or(now, |p| p.created_at))
            .updated_at(now)
            .archived_at(earlier.and_then(|p| p.archived_at))
            .build();
        tracing::info!("saving profile {} ({})", profile.id, profile.name);
        self.write(&profile).await
    }

    /// `profile.archive`: it starts no new chats; the old ones keep it.
    pub(crate) async fn archive(
        &self,
        id: &ProfileId,
    ) -> Result<AgentProfile, RpcError> {
        let _saving = self.saving.lock().await;
        let mut profile = self.existing(id).await?;
        if profile.archived_at.is_some() {
            return Ok(profile);
        }
        profile.archived_at = Some(now_ms());
        profile.pinned = false;
        tracing::info!("archiving profile {} ({})", profile.id, profile.name);
        self.write(&profile).await
    }

    /// `new` as its profile says: the profile's agent and settings, its
    /// read-only mode on top. Without a profile it is kept as it is.
    pub(crate) async fn started(
        &self,
        mut new: NewConversation,
    ) -> Result<NewConversation, RpcError> {
        let Some(id) = &new.profile_id else {
            return Ok(new);
        };
        let profile = self.existing(id).await?;
        if profile.archived_at.is_some() {
            return Err(RpcError::refused(format!(
                "{} is archived",
                profile.name
            )));
        }
        let options = locked_options(
            profile.options,
            &profile.agent_id,
            profile.read_only,
        );
        tracing::info!(
            "starting a conversation as profile {} ({})",
            profile.id,
            profile.name
        );
        new.agent_id = profile.agent_id;
        new.options = options;
        Ok(new)
    }
}
