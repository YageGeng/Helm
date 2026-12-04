//! The daemon's protocol: one JSON object per line over a unix socket.
//!
//! ```jsonc
//! {"id": 1, "method": "spawn", "params": {...}}          // request
//! {"id": 1, "result": {...}}                              // reply
//! {"id": 1, "error": {"code": "process_not_found", ...}}  // failed reply
//! {"event": "output", "process_id": "...", ...}           // event, no id
//! ```
//!
//! Each params type implements [`DaemonMethod`], which names its result
//! type, so a client gets typed results without one function per method.

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use typed_builder::TypedBuilder;

/// Version of the core ↔ daemon protocol; `hello` refuses others.
pub const DAEMON_PROTOCOL_VERSION: u32 = 1;

/// Longest line either side accepts; a longer one closes the connection.
pub const MAX_LINE_BYTES: usize = 16 * 1024 * 1024;

/// Identifier the daemon gives a hosted process.
#[derive(
    Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct ProcessId(pub String);

impl fmt::Display for ProcessId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// How a process is started.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TypedBuilder)]
pub struct Launch {
    /// Program to run, resolved through `PATH`.
    #[builder(setter(into))]
    pub command: String,
    /// Arguments after the program.
    #[builder(default)]
    pub args: Vec<String>,
    /// Working directory.
    #[builder(setter(into))]
    pub cwd: PathBuf,
    /// Variables added to the daemon's environment.
    #[builder(default)]
    pub env: BTreeMap<String, String>,
    /// Variables removed from the daemon's environment before `env` is
    /// applied.
    #[builder(default)]
    pub unset_env: Vec<String>,
    /// Who the process belongs to (`conversation:<id>`), so the core can
    /// match processes back after a restart.
    #[builder(default, setter(strip_option, into))]
    pub owner: Option<String>,
}

/// Whether a process talks through plain pipes or a pseudo-terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Io {
    /// stdin/stdout/stderr pipes: agents speaking ACP.
    Pipe,
    /// A pseudo-terminal of this size: shells.
    Pty {
        /// Columns.
        cols: u16,
        /// Rows.
        rows: u16,
    },
}

/// The two kinds of [`Io`], without a terminal's size.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IoKind {
    /// Plain pipes.
    Pipe,
    /// A pseudo-terminal.
    Pty,
}

impl From<Io> for IoKind {
    fn from(io: Io) -> Self {
        match io {
            Io::Pipe => IoKind::Pipe,
            Io::Pty { .. } => IoKind::Pty,
        }
    }
}

/// How a process ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExitStatus {
    /// Exit code, when it exited on its own.
    pub code: Option<i32>,
    /// Signal number, when a signal ended it.
    pub signal: Option<i32>,
}

/// What the daemon knows about one hosted process.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TypedBuilder)]
pub struct ProcessInfo {
    /// The process.
    pub process_id: ProcessId,
    /// Pipes or a pseudo-terminal.
    pub io: IoKind,
    /// Who it belongs to, from [`Launch::owner`].
    #[builder(default)]
    pub owner: Option<String>,
    /// How it ended; `None` while it runs.
    #[builder(default)]
    pub exit: Option<ExitStatus>,
}

/// A request params type and the result it answers with.
pub trait DaemonMethod: Into<DaemonRequest> {
    /// What a successful reply carries.
    type Result: DeserializeOwned + Serialize;
}

/// Every request the daemon serves, tagged by its method name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "method", content = "params", rename_all = "snake_case")]
pub enum DaemonRequest {
    /// Version handshake.
    Hello(Hello),
    /// Start a process.
    Spawn(Spawn),
    /// Send input to a process.
    Write(Write),
    /// Resize a pseudo-terminal.
    Resize(Resize),
    /// Stop a process.
    Kill(Kill),
    /// Fetch a process's buffered output.
    Attach(Attach),
    /// List every hosted process.
    List(List),
    /// Forget an exited process and free its buffers.
    Release(Release),
}

/// Declares each params type's result and its place in [`DaemonRequest`].
macro_rules! daemon_methods {
    ($($params:ident => $result:ty),* $(,)?) => {$(
        impl From<$params> for DaemonRequest {
            fn from(params: $params) -> Self {
                DaemonRequest::$params(params)
            }
        }

        impl DaemonMethod for $params {
            type Result = $result;
        }
    )*};
}

daemon_methods! {
    Hello => HelloResult,
    Spawn => Spawned,
    Write => Ack,
    Resize => Ack,
    Kill => Ack,
    Attach => Attached,
    List => ProcessList,
    Release => Ack,
}

/// Params of `hello`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello {
    /// Protocol version the client speaks.
    pub protocol_version: u32,
}

/// Result of `hello`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HelloResult {
    /// Helm's version.
    pub version: String,
    /// The daemon's process id.
    pub pid: u32,
    /// Protocol version the daemon speaks.
    pub protocol_version: u32,
}

/// Params of `spawn`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Spawn {
    /// What to run.
    pub launch: Launch,
    /// Pipes or a pseudo-terminal.
    pub io: Io,
}

/// Result of `spawn`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Spawned {
    /// The new process.
    pub process_id: ProcessId,
}

/// Params of `write`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Write {
    /// Target process.
    pub process_id: ProcessId,
    /// Bytes for its stdin, or keys for its terminal.
    pub data: String,
}

/// Params of `resize`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resize {
    /// Target process; must run in a pseudo-terminal.
    pub process_id: ProcessId,
    /// Columns.
    pub cols: u16,
    /// Rows.
    pub rows: u16,
}

/// Params of `kill`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Kill {
    /// Target process.
    pub process_id: ProcessId,
    /// Send SIGKILL at once instead of SIGTERM with a SIGKILL fallback.
    #[serde(default)]
    pub force: bool,
}

/// Params of `attach`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attach {
    /// Target process.
    pub process_id: ProcessId,
}

/// Params of `list`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct List {}

/// Params of `release`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Release {
    /// Target process; must have exited.
    pub process_id: ProcessId,
}

/// Result of methods that only confirm.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ack {}

/// Result of `attach`: the process and the output still buffered.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TypedBuilder)]
pub struct Attached {
    /// The process.
    #[serde(flatten)]
    pub info: ProcessInfo,
    /// Buffered stdout (or terminal output).
    pub buffer: String,
    /// Offset of `buffer`'s first byte since the process started.
    pub buffer_start: u64,
    /// Offset just past `buffer`; the next `output` event starts here.
    pub end_offset: u64,
    /// Buffered stderr; pipes only.
    #[builder(default)]
    pub stderr: Option<String>,
}

/// Result of `list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessList {
    /// Every hosted process, running or exited and not yet released.
    pub processes: Vec<ProcessInfo>,
}

/// A request line: an id and the request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestLine {
    /// Chosen by the client; the reply carries it back.
    pub id: u64,
    /// The request.
    #[serde(flatten)]
    pub request: DaemonRequest,
}

/// A reply's outcome.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// The method's result, as JSON until the client knows its type.
    Result(serde_json::Value),
    /// Why the request failed.
    Error(DaemonError),
}

/// A reply line.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReplyLine {
    /// The request's id.
    pub id: u64,
    /// Result or error.
    #[serde(flatten)]
    pub outcome: Outcome,
}

/// Something that happened to a process; sent to every connected client.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum DaemonEvent {
    /// The process wrote to stdout or its terminal.
    Output {
        /// The process.
        process_id: ProcessId,
        /// Offset of `data`'s first byte since the process started.
        offset: u64,
        /// Whole UTF-8 characters; a split character waits for the rest.
        data: String,
    },
    /// The process wrote to stderr; pipes only.
    Stderr {
        /// The process.
        process_id: ProcessId,
        /// Whole UTF-8 characters.
        data: String,
    },
    /// The process ended.
    Exit {
        /// The process.
        process_id: ProcessId,
        /// How it ended.
        status: ExitStatus,
    },
}

/// Any line the daemon sends.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum DaemonLine {
    /// A reply to one request.
    Reply(ReplyLine),
    /// An event.
    Event(DaemonEvent),
}

/// Why a request failed, as a code callers can branch on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DaemonErrorCode {
    /// `hello` with a protocol version the daemon does not speak.
    ProtocolMismatch,
    /// A line that is not a known request.
    InvalidRequest,
    /// No process has this id.
    ProcessNotFound,
    /// `release` of a process that still runs.
    ProcessRunning,
    /// `resize` of a process without a terminal.
    NotPty,
    /// The process could not be started.
    SpawnFailed,
    /// Reading from or writing to the process failed.
    Io,
}

/// A failed request: a code and a message for logs.
#[derive(
    Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error,
)]
#[error("{code:?}: {message}")]
pub struct DaemonError {
    /// What went wrong.
    pub code: DaemonErrorCode,
    /// Details for logs; not shown to users as is.
    pub message: String,
}

impl DaemonError {
    /// Builds an error with a code and message.
    pub fn new(code: DaemonErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn request_line_has_method_and_params_beside_the_id() {
        let line = RequestLine {
            id: 7,
            request: Kill {
                process_id: ProcessId("p1".into()),
                force: true,
            }
            .into(),
        };
        let value = serde_json::to_value(&line).unwrap();
        assert_eq!(
            value,
            json!({"id": 7, "method": "kill",
                   "params": {"process_id": "p1", "force": true}})
        );
        assert_eq!(serde_json::from_value::<RequestLine>(value).unwrap(), line);
    }

    #[test]
    fn list_takes_empty_params() {
        let line: RequestLine = serde_json::from_value(
            json!({"id": 1, "method": "list", "params": {}}),
        )
        .unwrap();
        assert_eq!(line.request, DaemonRequest::List(List {}));
    }

    #[test]
    fn spawn_carries_io_kind_and_size() {
        let spawn = Spawn {
            launch: Launch::builder().command("sh").cwd("/tmp").build(),
            io: Io::Pty { cols: 80, rows: 24 },
        };
        let value = serde_json::to_value(&spawn).unwrap();
        assert_eq!(value["io"], json!({"kind": "pty", "cols": 80, "rows": 24}));
        assert_eq!(serde_json::from_value::<Spawn>(value).unwrap(), spawn);
    }

    #[test]
    fn daemon_lines_tell_replies_from_events() {
        let reply: DaemonLine = serde_json::from_value(
            json!({"id": 3, "error": {"code": "process_not_found",
                                      "message": "p9"}}),
        )
        .unwrap();
        assert_eq!(
            reply,
            DaemonLine::Reply(ReplyLine {
                id: 3,
                outcome: Outcome::Error(DaemonError::new(
                    DaemonErrorCode::ProcessNotFound,
                    "p9"
                )),
            })
        );

        let event: DaemonLine = serde_json::from_value(
            json!({"event": "output", "process_id": "p1",
                   "offset": 5, "data": "hi"}),
        )
        .unwrap();
        assert_eq!(
            event,
            DaemonLine::Event(DaemonEvent::Output {
                process_id: ProcessId("p1".into()),
                offset: 5,
                data: "hi".into(),
            })
        );
    }

    #[test]
    fn attached_flattens_the_process_info() {
        let attached = Attached::builder()
            .info(
                ProcessInfo::builder()
                    .process_id(ProcessId("p1".into()))
                    .io(IoKind::Pipe)
                    .build(),
            )
            .buffer("abc".into())
            .buffer_start(10)
            .end_offset(13)
            .build();
        let value = serde_json::to_value(&attached).unwrap();
        assert_eq!(value["process_id"], "p1");
        assert_eq!(value["end_offset"], 13);
        assert_eq!(
            serde_json::from_value::<Attached>(value).unwrap(),
            attached
        );
    }
}
