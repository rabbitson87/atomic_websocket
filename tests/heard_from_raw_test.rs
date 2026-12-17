//! Without `bebop`: what the client sends keeps it in the server's table, as
//! in the `bebop` build (see `heard_from_test.rs`). This build has no ping,
//! so a client that keeps sending is kept by that alone.

#![cfg(not(feature = "bebop"))]

mod common;

use std::time::{Duration, Instant};

use atomic_websocket::client_sender::ServerOptions;
use atomic_websocket::AtomicWebsocket;
use futures_util::{SinkExt, StreamExt};
use tokio_tungstenite::tungstenite::{Bytes, Message};

use common::{create_test_rw_client_senders, find_available_port};

/// The server lets a client go after one second without a word, and looks
/// every second; the client sends every 200 ms for four seconds.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_bebop_a_client_that_keeps_sending_is_kept() {
    let port = find_available_port().await;
    let senders = create_test_rw_client_senders();
    let options = ServerOptions {
        client_timeout_seconds: 1,
        client_check_interval_secs: 1,
        ..Default::default()
    };
    let _server = AtomicWebsocket::get_internal_server_with_client_senders(
        format!("127.0.0.1:{port}"),
        options,
        senders.clone(),
    )
    .await
    .expect("server");

    let (ws, _) = tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{port}"))
        .await
        .expect("connect");
    let (mut socket, mut read) = ws.split();
    tokio::spawn(async move { while let Some(Ok(_)) = read.next().await {} });

    let deadline = Instant::now() + Duration::from_secs(5);
    while senders.is_empty() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(senders.len(), 1, "the server took the client in");

    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(4) {
        socket
            .send(Message::Binary(Bytes::from_static(b"note")))
            .await
            .expect("the server reads");
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(
            senders.len(),
            1,
            "let go after {:?} while it was sending",
            started.elapsed()
        );
    }
}
