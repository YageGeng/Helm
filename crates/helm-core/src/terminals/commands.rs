//! Commands agents run through helm-mcp (`docs/specs/M5-agents.md`
//! §2.3): each in its own terminal of the conversation's folder, its
//! output kept for `terminal_read`.
//!
//! `shortcut:` the output lives in the core's memory only, so a core
//! restart forgets it; keep it in the store if agents need to read a
//! command again after a restart.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use helm_protocol::core::{CommandOutput, RpcError};
use helm_protocol::daemon::{Kill, Launch, ProcessId};
use helm_protocol::model::ConversationId;

use super::Terminals;

/// Most bytes of output kept per command; older output is dropped.
const KEPT_BYTES: usize = 64 * 1024;
/// Most commands kept per conversation; the oldest ended one goes first.
const KEPT_PER_CONVERSATION: usize = 10;
/// Most commands kept in all: conversations come and go, the core stays.
const KEPT_IN_ALL: usize = 100;
/// Longest command, in characters.
const MAX_COMMAND: usize = 4000;
/// How long `terminal_run` waits for first output before answering.
const FIRST_OUTPUT: Duration = Duration::from_millis(1500);
/// Characters of output returned when no tail is asked for.
const DEFAULT_TAIL: usize = 8000;
/// The fewest and most characters a tail may ask for.
const TAIL_RANGE: (usize, usize) = (200, 50_000);
/// The terminal's size: wide enough that tools do not wrap their lines.
const COLUMNS: u16 = 160;
const ROWS: u16 = 40;

/// What a command printed and how it ended.
#[derive(Debug, Default)]
pub(crate) struct CommandLog {
    output: String,
    /// Whether output was dropped from the front.
    truncated: bool,
    /// `None` while it runs, then its exit code (`None` when killed).
    ended: Option<Option<i32>>,
}

impl CommandLog {
    /// Appends `data`, dropping the oldest output past [`KEPT_BYTES`] in
    /// whole lines, so no escape sequence is cut in half.
    pub(crate) fn push(&mut self, data: &str) {
        self.output.push_str(data);
        if self.output.len() > KEPT_BYTES {
            let over = self.output.len() - KEPT_BYTES;
            // Up to the end of the line the limit falls in; all of it when
            // that line has no end yet.
            // Searched as bytes: `over` may fall inside a character,
            // while a newline byte always starts one.
            let cut = self
                .output
                .bytes()
                .skip(over)
                .position(|byte| byte == b'\n')
                .map_or(self.output.len(), |at| over + at + 1);
            self.output.drain(..cut);
            self.truncated = true;
        }
    }

    /// Notes that it ended with `code`.
    pub(crate) fn exited(&mut self, code: Option<i32>) {
        self.ended = Some(code);
    }
}

/// A command an agent ran; a clone shares its log.
#[derive(Clone)]
pub(crate) struct Kept {
    conversation_id: ConversationId,
    terminal_id: String,
    command: String,
    cwd: String,
    log: Arc<Mutex<CommandLog>>,
}

impl Kept {
    /// Its state with the last `tail` characters of output, terminal
    /// escapes removed.
    fn output(&self, tail: usize) -> CommandOutput {
        let log = Terminals::lock(&self.log);
        let plain = plain_text(&log.output);
        let skip = plain.chars().count().saturating_sub(tail);
        CommandOutput {
            terminal_id: self.terminal_id.clone(),
            command: self.command.clone(),
            cwd: self.cwd.clone(),
            running: log.ended.is_none(),
            exit_code: log.ended.flatten(),
            output: plain.chars().skip(skip).collect(),
            truncated: log.truncated || skip > 0,
        }
    }
}

/// `text` without terminal escapes (colours, cursor moves, titles) and
/// with `\r\n` as `\n`; a lone `\r` rewrites its line, so only what
/// follows the last one is kept.
fn plain_text(text: &str) -> String {
    let mut plain = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\u{1b}' => match chars.next() {
                // CSI: parameters, then one final byte in @..~.
                Some('[') => {
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                // OSC: ends with BEL or ESC \.
                Some(']') => {
                    while let Some(c) = chars.next() {
                        if c == '\u{7}' {
                            break;
                        }
                        if c == '\u{1b}' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                // Two-character escapes such as ESC = or ESC (B.
                Some('(' | ')') => {
                    chars.next();
                }
                _ => {}
            },
            '\r' if chars.peek() == Some(&'\n') => {}
            '\r' => {
                let line = plain.rfind('\n').map_or(0, |at| at + 1);
                plain.truncate(line);
            }
            '\u{7}' | '\u{8}' => {}
            c => plain.push(c),
        }
    }
    plain
}

/// Drops the oldest ended `commands` that `counted` picks while more
/// than `most` of them are kept; running ones stay.
fn forget_ended(
    commands: &mut Vec<Kept>,
    counted: impl Fn(&Kept) -> bool,
    most: usize,
) {
    let mut over = commands
        .iter()
        .filter(|kept| counted(kept))
        .count()
        .saturating_sub(most);
    commands.retain(|kept| {
        let drop = over > 0
            && counted(kept)
            && Terminals::lock(&kept.log).ended.is_some();
        over -= usize::from(drop);
        !drop
    });
}

impl Terminals {
    /// The command `terminal_id` that `conversation_id`'s agent ran;
    /// another conversation's is as unknown as one never run.
    fn kept(
        &self,
        conversation_id: &ConversationId,
        terminal_id: &str,
    ) -> Result<Kept, RpcError> {
        Self::lock(&self.commands)
            .iter()
            .find(|kept| {
                kept.terminal_id == terminal_id
                    && kept.conversation_id == *conversation_id
            })
            .cloned()
            .ok_or_else(|| {
                RpcError::refused(format!("no terminal {terminal_id}"))
            })
    }

    /// `mcp.terminal_run`: `command` in the shell in `cwd`, for
    /// `conversation_id`'s agent; what it printed in the first moment.
    pub(crate) async fn run_command(
        &self,
        conversation_id: &ConversationId,
        cwd: &Path,
        command: &str,
    ) -> Result<CommandOutput, RpcError> {
        let command = command.trim();
        if command.is_empty() || command.chars().count() > MAX_COMMAND {
            return Err(RpcError::refused(format!(
                "a command has 1 to {MAX_COMMAND} characters"
            )));
        }
        let running = Self::lock(&self.commands)
            .iter()
            .filter(|kept| {
                kept.conversation_id == *conversation_id
                    && Self::lock(&kept.log).ended.is_none()
            })
            .count();
        if running >= KEPT_PER_CONVERSATION {
            return Err(RpcError::refused(format!(
                "{running} commands still run; stop one first"
            )));
        }
        let shell =
            std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".to_owned());
        let mut launch = Launch::builder()
            .command(shell)
            .args(vec!["-c".to_owned(), command.to_owned()])
            .cwd(cwd)
            .build();
        // Plain output reads better to an agent.
        launch.env.insert("NO_COLOR".to_owned(), "1".to_owned());
        let log = Arc::new(Mutex::new(CommandLog::default()));
        tracing::info!(
            "{} runs a command in {}",
            conversation_id,
            cwd.display()
        );
        let (opened, exit) = self
            .run(launch, COLUMNS, ROWS, Some(Arc::clone(&log)))
            .await?;
        let kept = Kept {
            conversation_id: conversation_id.clone(),
            terminal_id: opened.terminal_id,
            command: command.to_owned(),
            cwd: opened.cwd,
            log,
        };
        // Wait for a quick command to finish, or show what a long one
        // printed so far.
        let _ = tokio::time::timeout(FIRST_OUTPUT, exit).await;
        let output = kept.output(DEFAULT_TAIL);
        let mut commands = Self::lock(&self.commands);
        commands.push(kept);
        // Forget the oldest ended commands past this conversation's
        // limit, then past the limit of all.
        forget_ended(
            &mut commands,
            |kept| kept.conversation_id == *conversation_id,
            KEPT_PER_CONVERSATION,
        );
        forget_ended(&mut commands, |_| true, KEPT_IN_ALL);
        Ok(output)
    }

    /// `mcp.terminal_read`: what the command printed so far.
    pub(crate) fn read_command(
        &self,
        conversation_id: &ConversationId,
        terminal_id: &str,
        tail: Option<usize>,
    ) -> Result<CommandOutput, RpcError> {
        let (fewest, most) = TAIL_RANGE;
        let tail = tail.unwrap_or(DEFAULT_TAIL).clamp(fewest, most);
        Ok(self.kept(conversation_id, terminal_id)?.output(tail))
    }

    /// `mcp.terminal_stop`: ends the command; nothing to do once it
    /// ended.
    pub(crate) async fn stop_command(
        &self,
        conversation_id: &ConversationId,
        terminal_id: &str,
    ) -> Result<(), RpcError> {
        let kept = self.kept(conversation_id, terminal_id)?;
        if Self::lock(&kept.log).ended.is_some() {
            return Ok(());
        }
        tracing::info!(
            "{} stops its command {}",
            conversation_id,
            kept.terminal_id
        );
        let client = self.sessions.daemon().await?.client();
        client
            .call(Kill {
                process_id: ProcessId(kept.terminal_id),
                force: false,
            })
            .await
            .map_err(|error| Self::failed("stopping a command", error))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_are_dropped_and_carriage_returns_rewrite_lines() {
        let raw = "\u{1b}[1;32mok\u{1b}[0m\r\n\u{1b}]0;title\u{7}50%\r100%\r\ndone\u{1b}(B";
        assert_eq!(plain_text(raw), "ok\n100%\ndone");
    }

    /// A kept command of `conversation`, ended or still running.
    fn kept(conversation: &str, id: &str, ended: bool) -> Kept {
        let mut log = CommandLog::default();
        if ended {
            log.exited(Some(0));
        }
        Kept {
            conversation_id: ConversationId(conversation.into()),
            terminal_id: id.into(),
            command: "true".into(),
            cwd: "/".into(),
            log: Arc::new(Mutex::new(log)),
        }
    }

    #[test]
    fn the_oldest_ended_commands_are_forgotten_first() {
        let mut commands = vec![
            kept("a", "1", false),
            kept("a", "2", true),
            kept("b", "3", true),
            kept("a", "4", true),
            kept("a", "5", true),
        ];
        // Of a's four, two may stay: its oldest ended ones go, the
        // running one stays.
        forget_ended(&mut commands, |k| k.conversation_id.0 == "a", 2);
        let ids = |commands: &[Kept]| {
            commands
                .iter()
                .map(|k| k.terminal_id.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(&commands), ["1", "3", "5"]);
        // Of all three, one may stay, but a running one cannot go.
        forget_ended(&mut commands, |_| true, 1);
        assert_eq!(ids(&commands), ["1"]);
    }

    #[test]
    fn the_log_keeps_its_end_in_whole_lines() {
        let mut log = CommandLog::default();
        // 16 bytes, the é at bytes 9 and 10; the limit falls on byte 10,
        // inside the é and the colour escape's line.
        log.push("\u{1b}[31mold é\u{1b}[0m\n");
        log.push(&"a".repeat(KEPT_BYTES - 14));
        log.push("\né tail");
        assert!(log.truncated);
        assert!(log.output.len() <= KEPT_BYTES);
        assert!(log.output.starts_with('a'));
        assert!(log.output.ends_with("é tail"));
    }
}
