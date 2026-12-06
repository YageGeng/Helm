//! The core's side of helm-mcp (`docs/specs/M5-agents.md` §2.1): the
//! token each conversation's MCP process connects with, and the stdio
//! server entry put into every ACP session.
//!
//! A token is `<conversation id>.<signature>`. The signing key lives in
//! `~/.helm/mcp.key`, so tokens outlive a core restart: the daemon keeps
//! agents, and their MCP processes, running across one.

use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;

use agent_client_protocol::v1::schema::{
    EnvVariable, McpServer, McpServerStdio,
};
use blake2::{Blake2s256, Digest};
use helm_protocol::model::ConversationId;
use helm_protocol::{HOME_ENV, HelmPaths, MCP_TOKEN_ENV};

/// Bytes of the signing key.
const KEY_BYTES: usize = 32;

/// Signs and checks MCP tokens, and says how to start helm-mcp.
pub(crate) struct McpKey {
    key: [u8; KEY_BYTES],
    /// Helm's home, passed on so the MCP process finds the core.
    home: PathBuf,
    /// The `helm` executable whose `mcp` subcommand serves the tools.
    command: PathBuf,
}

impl McpKey {
    /// Reads the key under `paths`, creating it on first use; helm-mcp is
    /// started as `command mcp`.
    pub(crate) fn load(
        paths: &HelmPaths,
        command: PathBuf,
    ) -> std::io::Result<Self> {
        let file = paths.mcp_key();
        let mut key = [0u8; KEY_BYTES];
        match std::fs::File::open(&file) {
            Ok(mut existing) => existing.read_exact(&mut key)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                getrandom::fill(&mut key).map_err(std::io::Error::other)?;
                // create_new: two cores racing keep the first key.
                let mut created = std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(&file)?;
                created.write_all(&key)?;
                created.sync_all()?;
                tracing::info!("created the MCP key {}", file.display());
            }
            Err(error) => {
                tracing::warn!(
                    "reading the MCP key {} failed: {}",
                    file.display(),
                    error
                );
                return Err(error);
            }
        }
        Ok(Self {
            key,
            home: paths.home().to_owned(),
            command,
        })
    }

    /// The same key, starting helm-mcp as `command mcp`.
    pub(crate) fn with_command(self, command: PathBuf) -> Self {
        Self { command, ..self }
    }

    /// The signature of `id`'s tokens.
    fn signature(&self, id: &str) -> String {
        hex::encode(
            Blake2s256::new()
                .chain_update(self.key)
                .chain_update(id.as_bytes())
                .finalize(),
        )
    }

    /// The token `id`'s MCP process connects with.
    pub(crate) fn token(&self, id: &ConversationId) -> String {
        format!("{}.{}", id, self.signature(&id.0))
    }

    /// The conversation `token` was signed for; `None` when it was not
    /// signed with this key.
    pub(crate) fn conversation(&self, token: &str) -> Option<ConversationId> {
        let (id, signature) = token.rsplit_once('.')?;
        crate::tokens_match(&self.signature(id), signature)
            .then(|| ConversationId(id.to_owned()))
    }

    /// The stdio server entry for `id`'s ACP session.
    pub(crate) fn server(&self, id: &ConversationId) -> McpServer {
        McpServer::Stdio(
            McpServerStdio::new("helm", &self.command)
                .args(vec!["mcp".to_owned()])
                .env(vec![
                    EnvVariable::new(
                        HOME_ENV,
                        self.home.to_string_lossy().into_owned(),
                    ),
                    EnvVariable::new(MCP_TOKEN_ENV, self.token(id)),
                ]),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_name_their_conversation_and_resist_tampering() {
        let home = std::env::temp_dir()
            .join(format!("helm-mcp-key-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&home).unwrap();
        let paths = HelmPaths::new(&home);
        let key = McpKey::load(&paths, "helm".into()).unwrap();
        let chat = ConversationId("chat-1".into());
        let token = key.token(&chat);
        assert_eq!(key.conversation(&token), Some(chat.clone()));

        // Another conversation's id under this signature is refused.
        let (_, signature) = token.rsplit_once('.').unwrap();
        assert_eq!(key.conversation(&format!("chat-2.{signature}")), None);
        assert_eq!(key.conversation("chat-1"), None);

        // The key is kept: a new core signs the same.
        let reloaded = McpKey::load(&paths, "helm".into()).unwrap();
        assert_eq!(reloaded.conversation(&token), Some(chat));
        std::fs::remove_dir_all(&home).unwrap();
    }
}
