//! Account directories (`docs/specs/M5-accounts.md` §3.2): each account
//! gets its own configuration directory whose shared parts (session
//! history, skills, settings) link back to the user's own, so a
//! conversation can move between accounts and still `session/load`.

use std::io::ErrorKind;
use std::path::Path;

use base64::Engine;

/// What a Claude account shares with the user's own directory, linked.
const CLAUDE_SHARED_DIRS: [&str; 14] = [
    "projects",
    "file-history",
    "todos",
    "plans",
    "shell-snapshots",
    "session-env",
    "paste-cache",
    "tasks",
    "transcripts",
    "skills",
    "plugins",
    "agents",
    "commands",
    "output-styles",
];
/// Claude's prompt history, a shared file.
const CLAUDE_HISTORY: &str = "history.jsonl";
/// Folders Codex creates lazily that must exist in the user's directory
/// before linking, or the account would grow its own copy.
/// `shortcut:` only the session folders; add others once Codex is seen
/// creating them inside an account first.
const CODEX_SHARED_DIRS: [&str; 2] = ["sessions", "archived_sessions"];

/// One account directory and the user's own directory it shares with.
pub struct AccountHome<'a> {
    home: &'a Path,
    user_home: &'a Path,
}

impl<'a> AccountHome<'a> {
    /// The account directory `home`, sharing with `user_home`.
    pub fn new(home: &'a Path, user_home: &'a Path) -> Self {
        Self { home, user_home }
    }

    /// Links `name` in the account to the same name in the user's
    /// directory, unless the account already has an entry of that name.
    fn link(&self, name: &str) -> std::io::Result<()> {
        let entry = self.home.join(name);
        if entry.symlink_metadata().is_ok() {
            return Ok(());
        }
        std::os::unix::fs::symlink(self.user_home.join(name), &entry)
            .inspect_err(|error| {
                tracing::warn!("linking {} failed: {}", entry.display(), error);
            })
    }

    /// Creates both directories; the user's may not exist yet when the
    /// agent never ran outside Helm.
    fn create(&self) -> std::io::Result<()> {
        std::fs::create_dir_all(self.home)?;
        std::fs::create_dir_all(self.user_home)
    }

    /// Prepares a Claude account: the shared folders and history linked,
    /// `settings.json` copied, `CLAUDE.md` importing the user's.
    pub fn prepare_claude(&self) -> std::io::Result<()> {
        self.create()?;
        for name in CLAUDE_SHARED_DIRS {
            std::fs::create_dir_all(self.user_home.join(name))?;
            self.link(name)?;
        }
        // Appending nothing creates the file without touching its content.
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.user_home.join(CLAUDE_HISTORY))?;
        self.link(CLAUDE_HISTORY)?;
        // A copy, so the account may change its own settings.
        let settings = self.home.join("settings.json");
        let user_settings = self.user_home.join("settings.json");
        if !settings.exists() && user_settings.is_file() {
            std::fs::copy(&user_settings, &settings)?;
        }
        let memory = self.home.join("CLAUDE.md");
        let user_memory = self.user_home.join("CLAUDE.md");
        if !memory.exists() && user_memory.is_file() {
            std::fs::write(&memory, format!("@{}\n", user_memory.display()))?;
        }
        tracing::info!("prepared Claude account home {}", self.home.display());
        Ok(())
    }

    /// Prepares a Codex account: everything of the user's directory
    /// linked except its login and SQLite side files.
    pub fn prepare_codex(&self) -> std::io::Result<()> {
        self.create()?;
        for name in CODEX_SHARED_DIRS {
            std::fs::create_dir_all(self.user_home.join(name))?;
        }
        for entry in std::fs::read_dir(self.user_home)? {
            let name = entry?.file_name();
            let Some(name) = name.to_str() else {
                tracing::warn!("skipping a non UTF-8 entry of the Codex home");
                continue;
            };
            let own = name == "auth.json"
                || [".lock", "-wal", "-shm", "-journal"]
                    .iter()
                    .any(|suffix| name.ends_with(suffix));
            if !own {
                self.link(name)?;
            }
        }
        tracing::info!("prepared Codex account home {}", self.home.display());
        Ok(())
    }

    /// Reads `file` in `home` as JSON; `None` when missing or broken.
    pub(crate) fn json(home: &Path, file: &str) -> Option<serde_json::Value> {
        let path = home.join(file);
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == ErrorKind::NotFound => return None,
            Err(error) => {
                tracing::warn!("reading {} failed: {}", path.display(), error);
                return None;
            }
        };
        serde_json::from_slice(&bytes)
            .inspect_err(|error| {
                tracing::warn!("{} is not JSON: {}", path.display(), error);
            })
            .ok()
    }

    /// Who is signed in to the Claude account in `home`:
    /// `.claude.json`'s `oauthAccount.emailAddress`.
    pub fn claude_email(home: &Path) -> Option<String> {
        Self::json(home, ".claude.json")?
            .pointer("/oauthAccount/emailAddress")?
            .as_str()
            .map(str::to_owned)
    }

    /// Who is signed in to the Codex account in `home`: the `email` claim
    /// of `auth.json`'s `tokens.id_token`, a JWT read without checking its
    /// signature (the agent checked it when signing in).
    pub fn codex_email(home: &Path) -> Option<String> {
        let auth = Self::json(home, "auth.json")?;
        let token = auth.pointer("/tokens/id_token")?.as_str()?;
        let payload = token.split('.').nth(1)?;
        let bytes =
            base64::engine::general_purpose::URL_SAFE_NO_PAD_INDIFFERENT
                .decode(payload)
                .inspect_err(|error| {
                    tracing::warn!(
                        "the Codex id token is not base64: {}",
                        error
                    );
                })
                .ok()?;
        let claims: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
        claims.get("email")?.as_str().map(str::to_owned)
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    /// A fresh temporary directory named after the test, holding a fake
    /// user directory and an account directory.
    fn dirs(name: &str) -> (PathBuf, PathBuf) {
        let root = std::env::temp_dir()
            .join(format!("helm-home-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        (root.join("user"), root.join("accounts").join("a1"))
    }

    #[test]
    fn claude_home_links_shared_parts_and_imports_memory() {
        let (user, home) = dirs("claude");
        std::fs::create_dir_all(user.join("projects")).unwrap();
        std::fs::write(user.join("settings.json"), "{\"theme\":\"dark\"}")
            .unwrap();
        std::fs::write(user.join("CLAUDE.md"), "be brief").unwrap();
        std::fs::write(user.join(".credentials.json"), "{}").unwrap();

        AccountHome::new(&home, &user).prepare_claude().unwrap();
        // Running again before each launch changes nothing.
        AccountHome::new(&home, &user).prepare_claude().unwrap();

        for name in CLAUDE_SHARED_DIRS.iter().chain([&CLAUDE_HISTORY]) {
            assert_eq!(
                std::fs::read_link(home.join(name)).unwrap(),
                user.join(name),
                "{name} links back"
            );
            assert!(home.join(name).exists(), "{name} resolves");
        }
        let settings = home.join("settings.json");
        assert!(!settings.symlink_metadata().unwrap().is_symlink());
        assert_eq!(
            std::fs::read_to_string(settings).unwrap(),
            "{\"theme\":\"dark\"}"
        );
        assert_eq!(
            std::fs::read_to_string(home.join("CLAUDE.md")).unwrap(),
            format!("@{}\n", user.join("CLAUDE.md").display())
        );
        assert!(!home.join(".credentials.json").exists(), "login not shared");
    }

    #[test]
    fn codex_home_links_all_but_login_and_sqlite_side_files() {
        let (user, home) = dirs("codex");
        std::fs::create_dir_all(&user).unwrap();
        for file in [
            "config.toml",
            "history.jsonl",
            "auth.json",
            "state.sqlite",
            "state.sqlite-wal",
            "state.sqlite-shm",
            "logs.sqlite-journal",
            "update.lock",
        ] {
            std::fs::write(user.join(file), "").unwrap();
        }

        AccountHome::new(&home, &user).prepare_codex().unwrap();
        AccountHome::new(&home, &user).prepare_codex().unwrap();

        let mut linked: Vec<String> = std::fs::read_dir(&home)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        linked.sort();
        assert_eq!(
            linked,
            [
                "archived_sessions",
                "config.toml",
                "history.jsonl",
                "sessions",
                "state.sqlite"
            ]
        );
        assert_eq!(
            std::fs::read_link(home.join("sessions")).unwrap(),
            user.join("sessions")
        );
        assert!(home.join("sessions").is_dir(), "created before linking");
    }

    #[test]
    fn claude_identity_comes_from_its_oauth_account() {
        let (_, home) = dirs("claude-email");
        std::fs::create_dir_all(&home).unwrap();
        assert_eq!(AccountHome::claude_email(&home), None);
        std::fs::write(
            home.join(".claude.json"),
            r#"{"oauthAccount":{"emailAddress":"dev@example.invalid"}}"#,
        )
        .unwrap();
        assert_eq!(
            AccountHome::claude_email(&home).as_deref(),
            Some("dev@example.invalid")
        );
        std::fs::write(home.join(".claude.json"), r#"{"numStartups":3}"#)
            .unwrap();
        assert_eq!(AccountHome::claude_email(&home), None);
    }

    #[test]
    fn codex_identity_comes_from_its_id_token() {
        let (_, home) = dirs("codex-email");
        std::fs::create_dir_all(&home).unwrap();
        let encode = |json: &str| {
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(json)
        };
        let token = format!(
            "{}.{}.signature",
            encode(r#"{"alg":"RS256"}"#),
            encode(r#"{"email":"dev@example.invalid","sub":"x"}"#)
        );
        std::fs::write(
            home.join("auth.json"),
            serde_json::json!({"tokens": {"id_token": token}}).to_string(),
        )
        .unwrap();
        assert_eq!(
            AccountHome::codex_email(&home).as_deref(),
            Some("dev@example.invalid")
        );
        std::fs::write(home.join("auth.json"), r#"{"OPENAI_API_KEY":null}"#)
            .unwrap();
        assert_eq!(AccountHome::codex_email(&home), None);
        std::fs::write(
            home.join("auth.json"),
            r#"{"tokens":{"id_token":"a.!!!.c"}}"#,
        )
        .unwrap();
        assert_eq!(AccountHome::codex_email(&home), None);
    }
}
