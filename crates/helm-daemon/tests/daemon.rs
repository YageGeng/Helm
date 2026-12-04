//! End-to-end tests of the daemon over its socket, through `DaemonClient`.

use std::path::PathBuf;
use std::time::Duration;

use helm_client::{ClientError, DaemonClient};
use helm_daemon::{ServeError, Server};
use helm_protocol::daemon::{
    Attach, DaemonErrorCode, DaemonEvent, ExitStatus, Io, Kill, Launch, List,
    MAX_LINE_BYTES, Outcome, ProcessId, Release, ReplyLine, Spawn, Write,
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::{mpsc, oneshot};

/// Longest any single wait in these tests may take.
const WAIT: Duration = Duration::from_secs(10);

/// A daemon serving a socket in its own temporary directory.
struct TestDaemon {
    socket: PathBuf,
    stop: Option<oneshot::Sender<()>>,
    served: tokio::task::JoinHandle<()>,
}

impl TestDaemon {
    /// Starts a daemon in a fresh directory named after the test.
    async fn start(name: &str) -> Self {
        let dir = std::env::temp_dir()
            .join(format!("helm-daemon-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let socket = dir.join("daemon.sock");
        let server = Server::bind(&socket, "test")
            .await
            .expect("test setup failed");
        let (stop, stopped) = oneshot::channel();
        let served = tokio::spawn(server.run(async {
            let _ = stopped.await;
        }));
        Self {
            socket,
            stop: Some(stop),
            served,
        }
    }

    /// Connects a new client.
    async fn client(
        &self,
    ) -> (DaemonClient, mpsc::UnboundedReceiver<DaemonEvent>) {
        DaemonClient::connect(&self.socket)
            .await
            .expect("test setup failed")
    }

    /// Stops the daemon and waits until it has cleaned up.
    async fn stop(mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        let _ = self.served.await;
    }
}

/// Starts `sh -c script` in `/tmp`.
fn shell(script: &str, io: Io) -> Spawn {
    Spawn {
        launch: Launch::builder()
            .command("sh")
            .args(vec!["-c".into(), script.into()])
            .cwd("/tmp")
            .owner("test")
            .build(),
        io,
    }
}

/// Collects a process's output until it exits, checking that offsets are
/// contiguous.
async fn output_until_exit(
    events: &mut mpsc::UnboundedReceiver<DaemonEvent>,
    process_id: &ProcessId,
) -> (String, ExitStatus) {
    let mut text = String::new();
    loop {
        let event = tokio::time::timeout(WAIT, events.recv())
            .await
            .expect("timed out waiting for an event")
            .expect("event stream closed");
        match event {
            DaemonEvent::Output {
                process_id: id,
                offset,
                data,
            } if &id == process_id => {
                assert_eq!(offset, text.len() as u64, "offsets are contiguous");
                text.push_str(&data);
            }
            DaemonEvent::Exit {
                process_id: id,
                status,
            } if &id == process_id => return (text, status),
            _ => {}
        }
    }
}

#[tokio::test]
async fn pipe_process_echoes_input_and_exits() {
    let daemon = TestDaemon::start("pipe").await;
    let (client, mut events) = daemon.client().await;

    let process_id = client
        .call(shell("head -n 1", Io::Pipe))
        .await
        .unwrap()
        .process_id;
    client
        .call(Write {
            process_id: process_id.clone(),
            data: "你好 helm\n".into(),
        })
        .await
        .unwrap();

    let (text, status) = output_until_exit(&mut events, &process_id).await;
    assert_eq!(text, "你好 helm\n");
    assert_eq!(status.code, Some(0));
    daemon.stop().await;
}

#[tokio::test]
async fn pty_process_reports_output_and_exit() {
    let daemon = TestDaemon::start("pty").await;
    let (client, mut events) = daemon.client().await;

    let process_id = client
        .call(shell(
            "printf 'hi 中文'; exit 3",
            Io::Pty { cols: 80, rows: 24 },
        ))
        .await
        .unwrap()
        .process_id;

    let (text, status) = output_until_exit(&mut events, &process_id).await;
    assert_eq!(text, "hi 中文");
    assert_eq!(status.code, Some(3));
    daemon.stop().await;
}

#[tokio::test]
async fn a_new_client_reattaches_to_a_running_process() {
    let daemon = TestDaemon::start("attach").await;
    let (first, mut first_events) = daemon.client().await;
    let process_id = first
        .call(shell(
            "echo before; read line; echo \"got $line\"",
            Io::Pipe,
        ))
        .await
        .unwrap()
        .process_id;
    // Wait for the first line, then go away like a restarting core.
    loop {
        if let Some(DaemonEvent::Output { .. }) = first_events.recv().await {
            break;
        }
    }
    drop((first, first_events));

    let (second, mut events) = daemon.client().await;
    let attached = second
        .call(Attach {
            process_id: process_id.clone(),
        })
        .await
        .unwrap();
    assert_eq!(attached.buffer, "before\n");
    assert_eq!((attached.buffer_start, attached.end_offset), (0, 7));
    assert_eq!(attached.info.exit, None);
    assert_eq!(attached.info.owner.as_deref(), Some("test"));

    second
        .call(Write {
            process_id: process_id.clone(),
            data: "again\n".into(),
        })
        .await
        .unwrap();
    let event = tokio::time::timeout(WAIT, events.recv()).await.unwrap();
    assert_eq!(
        event,
        Some(DaemonEvent::Output {
            process_id: process_id.clone(),
            offset: attached.end_offset,
            data: "got again\n".into(),
        })
    );
    daemon.stop().await;
}

#[tokio::test]
async fn kill_escalates_to_sigkill_and_release_frees_the_process() {
    let daemon = TestDaemon::start("kill").await;
    let (client, mut events) = daemon.client().await;
    let process_id = client
        .call(shell("trap '' TERM; echo ready; sleep 30", Io::Pipe))
        .await
        .unwrap()
        .process_id;
    loop {
        if let Some(DaemonEvent::Output { .. }) = events.recv().await {
            break;
        }
    }

    let release = client
        .call(Release {
            process_id: process_id.clone(),
        })
        .await;
    assert!(matches!(
        release,
        Err(ClientError::Daemon(error))
            if error.code == DaemonErrorCode::ProcessRunning
    ));

    client
        .call(Kill {
            process_id: process_id.clone(),
            force: false,
        })
        .await
        .unwrap();
    let (_, status) = output_until_exit(&mut events, &process_id).await;
    assert_eq!(
        status.signal,
        Some(9),
        "SIGTERM was ignored, SIGKILL ended it"
    );

    client
        .call(Release {
            process_id: process_id.clone(),
        })
        .await
        .unwrap();
    let list = client.call(List {}).await.unwrap();
    assert!(list.processes.is_empty());
    daemon.stop().await;
}

#[tokio::test]
async fn second_daemon_yields_and_stale_socket_is_replaced() {
    let daemon = TestDaemon::start("claim").await;
    let socket = daemon.socket.clone();
    assert!(matches!(
        Server::bind(&socket, "test").await,
        Err(ServeError::AlreadyRunning(_))
    ));
    daemon.stop().await;

    // Leave a socket file nobody listens on, as a crashed daemon would.
    drop(std::os::unix::net::UnixListener::bind(&socket).unwrap());
    assert!(socket.exists());
    let server = Server::bind(&socket, "test").await.unwrap();
    drop(server);
}

#[tokio::test]
async fn pty_exit_is_reported_while_a_background_job_holds_the_terminal() {
    let daemon = TestDaemon::start("pty-background").await;
    let (client, mut events) = daemon.client().await;
    // The background job ignores the hangup, so it keeps the terminal open
    // after the shell exits.
    let process_id = client
        .call(shell(
            "trap '' HUP; sleep 30 & echo \"job $!\"; exit 3",
            Io::Pty { cols: 80, rows: 24 },
        ))
        .await
        .unwrap()
        .process_id;

    let (text, status) = output_until_exit(&mut events, &process_id).await;
    assert_eq!(status.code, Some(3));
    client
        .call(Release {
            process_id: process_id.clone(),
        })
        .await
        .unwrap();
    // Clean up the job the test left behind.
    if let Some(pid) = text.trim().strip_prefix("job ") {
        let _ = std::process::Command::new("kill").arg(pid).status();
    }
    daemon.stop().await;
}

#[tokio::test]
async fn invalid_json_is_answered_and_an_overlong_line_drops_the_client() {
    let daemon = TestDaemon::start("bad-lines").await;
    let stream = UnixStream::connect(&daemon.socket).await.unwrap();
    let (read, mut write) = stream.into_split();
    let mut lines = BufReader::new(read).lines();

    write
        .write_all(b"{\"id\": 7, \"method\": 1}\n")
        .await
        .unwrap();
    let line = tokio::time::timeout(WAIT, lines.next_line())
        .await
        .expect("timed out waiting for a reply")
        .unwrap()
        .expect("connection closed");
    let reply: ReplyLine = serde_json::from_str(&line).unwrap();
    assert_eq!(reply.id, 7);
    assert!(matches!(
        reply.outcome,
        Outcome::Error(error) if error.code == DaemonErrorCode::InvalidRequest
    ));

    // The daemon may hang up before taking all of it.
    let _ = write.write_all(&vec![b'x'; MAX_LINE_BYTES + 1]).await;
    let end = tokio::time::timeout(WAIT, lines.next_line())
        .await
        .expect("timed out waiting for the daemon to hang up");
    assert!(matches!(end, Ok(None) | Err(_)), "got {end:?}");
    daemon.stop().await;
}
