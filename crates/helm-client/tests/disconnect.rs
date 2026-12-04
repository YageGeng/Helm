//! A call made after the daemon closes the connection must fail rather
//! than wait forever.

use std::time::Duration;

use futures::{SinkExt, StreamExt};
use helm_client::{ClientError, DaemonClient};
use helm_protocol::daemon::{
    DAEMON_PROTOCOL_VERSION, HelloResult, List, Outcome, ReplyLine, RequestLine,
};
use tokio::net::UnixListener;
use tokio_util::codec::{FramedRead, FramedWrite, LinesCodec};

#[tokio::test]
async fn call_after_peer_closes_returns_disconnected() {
    let dir = std::env::temp_dir().join(format!(
        "helm-client-test-{}-disconnect",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("test setup failed");
    let socket = dir.join("daemon.sock");
    let listener = UnixListener::bind(&socket).expect("test setup failed");

    // A fake daemon: answers the handshake, then hangs up.
    let peer = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept failed");
        let (read, write) = stream.into_split();
        let mut lines = FramedRead::new(read, LinesCodec::new());
        let mut sink = FramedWrite::new(write, LinesCodec::new());
        let line = lines
            .next()
            .await
            .expect("no hello")
            .expect("bad hello line");
        let hello: RequestLine =
            serde_json::from_str(&line).expect("hello is not a request");
        let reply = ReplyLine {
            id: hello.id,
            outcome: Outcome::Result(
                serde_json::to_value(HelloResult {
                    version: "fake".into(),
                    pid: 1,
                    protocol_version: DAEMON_PROTOCOL_VERSION,
                })
                .expect("encode failed"),
            ),
        };
        sink.send(serde_json::to_string(&reply).expect("encode failed"))
            .await
            .expect("reply failed");
    });

    let (client, _events) = DaemonClient::connect(&socket)
        .await
        .expect("handshake failed");
    peer.await.expect("fake daemon failed");
    // Let the reader see the close first: the call must then find the
    // table closed, the case that used to hang.
    tokio::time::sleep(Duration::from_millis(200)).await;

    let result =
        tokio::time::timeout(Duration::from_secs(5), client.call(List {}))
            .await
            .expect("call hung after the connection closed");
    assert!(matches!(result, Err(ClientError::Disconnected)));
    let _ = std::fs::remove_dir_all(&dir);
}
