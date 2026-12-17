//! What keeps a client in the server's table: what the client sent, and not
//! what the server sent to it.
//!
//! A kitchen screen whose program is frozen, or whose PC went to sleep, stops
//! sending. Its socket stays open and takes what the server writes into its
//! buffer for minutes. Up to 0.9.9 every message the server queued for a
//! client counted as hearing from it, so a server with something to tell the
//! screen (an order, the list of tables it serves) kept it in the table for
//! as long as it went on writing.
//!
//! The servers here look at their clients every second.

#![cfg(all(feature = "native-db", feature = "bebop"))]

mod common;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use atomic_websocket::client_sender::{ClientSendersTrait, ServerOptions};
use atomic_websocket::common::make_atomic_message;
use atomic_websocket::connection_store::{ConnectionStore, NativeDbConnectionStore};
use atomic_websocket::external::native_db::{Builder, Models};
use atomic_websocket::schema::{Category, Ping};
use atomic_websocket::server_sender::{ClientOptions, ServerSender, ServerSenderTrait};
use atomic_websocket::types::{RwClientSenders, RwServerSender, DB};
use atomic_websocket::{AtomicWebsocket, AtomicWebsocketType};
use bebop::Record;
use futures_util::stream::SplitSink;
use futures_util::{SinkExt, StreamExt};
use tokio::sync::{Mutex, RwLock};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

use common::{create_test_rw_client_senders, find_available_port};

/// The protocol's ping category.
const PING: u16 = 10000;
/// A category of the application's own.
const NOTE: u16 = 100;

type Socket = SplitSink<WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>, Message>;

/// A server that lets a client go after `client_timeout_seconds` without a
/// word, and looks every second. The third value is the server; it runs
/// while the caller holds it.
async fn start_server(client_timeout_seconds: u64) -> (u16, RwClientSenders, impl Sized) {
    let port = find_available_port().await;
    let senders = create_test_rw_client_senders();
    let options = ServerOptions {
        client_timeout_seconds,
        client_check_interval_secs: 1,
        ..Default::default()
    };
    let server = AtomicWebsocket::get_internal_server_with_client_senders(
        format!("127.0.0.1:{port}"),
        options,
        senders.clone(),
    )
    .await
    .expect("server");
    (port, senders, server)
}

fn ping(peer: &str) -> Message {
    let mut datas = Vec::new();
    Ping {
        peer,
        activations: 0,
    }
    .serialize(&mut datas)
    .expect("ping");
    make_atomic_message(PING, datas)
}

fn note() -> Message {
    make_atomic_message(NOTE, vec![1])
}

/// A websocket of the test's own, not this library's client: it sends only
/// what the test sends. It names itself with a ping, and from then on reads
/// everything the server writes to it. The count is of the disconnect
/// notices among what it read.
async fn named_socket(port: u16, name: &str) -> (Socket, Arc<AtomicUsize>) {
    let (ws, _) = tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{port}"))
        .await
        .expect("connect");
    let (mut socket, mut read) = ws.split();
    socket.send(ping(name)).await.expect("first ping");
    let disconnects = Arc::new(AtomicUsize::new(0));
    let counted = disconnects.clone();
    tokio::spawn(async move {
        while let Some(Ok(message)) = read.next().await {
            let data = message.into_data();
            if data.len() >= 2
                && u16::from_le_bytes([data[0], data[1]]) == Category::Disconnect as u16
            {
                counted.fetch_add(1, Ordering::SeqCst);
            }
        }
    });
    (socket, disconnects)
}

async fn registered(senders: &RwClientSenders, name: &str) -> bool {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if senders.is_active(name).await {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    false
}

fn make_store() -> Arc<dyn ConnectionStore> {
    let mut models = Models::new();
    models
        .define::<atomic_websocket::Settings>()
        .expect("Settings model");
    let models: &'static Models = Box::leak(Box::new(models));
    let db: DB = Arc::new(Mutex::new(
        Builder::new()
            .create_in_memory(models)
            .expect("in-memory db"),
    ));
    Arc::new(NativeDbConnectionStore::new(db))
}

/// A client of this library set up as a kitchen screen is: the server's
/// address saved and kept, a look every `retry_seconds` (one here).
async fn connect_kitchen_screen(port: u16) -> RwServerSender {
    let store = make_store();
    let options = ClientOptions {
        use_ping: true,
        retry_seconds: 1,
        use_keep_ip: true,
        atomic_websocket_type: AtomicWebsocketType::Internal,
        ..Default::default()
    };
    let mut sender: RwServerSender = Arc::new(RwLock::new(ServerSender::new(
        store.clone(),
        String::new(),
        options.clone(),
    )));
    sender.regist(sender.clone()).await;
    let client = AtomicWebsocket::get_internal_client_with_server_sender(
        store.clone(),
        options,
        sender.clone(),
    )
    .await;
    store
        .set_server_connect_info(&format!("ws://127.0.0.1:{port}"), &port.to_string())
        .await;
    client
        .get_internal_connect(None, store)
        .await
        .expect("connect");
    // The checker it spawned holds what it needs; the handle is not wanted.
    std::mem::forget(client);
    sender
}

/// The client named itself and said nothing more. The server goes on
/// writing to it, and its socket goes on taking the writes: it is let go all
/// the same.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_that_went_quiet_is_let_go_while_the_server_writes_to_it() {
    let (port, senders, _server) = start_server(1).await;
    let (_socket, _) = named_socket(port, "kitchen").await;
    assert!(
        registered(&senders, "kitchen").await,
        "the server took the client in"
    );

    let started = Instant::now();
    while senders.is_active("kitchen").await && started.elapsed() < Duration::from_secs(5) {
        senders.send("kitchen", note()).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert!(
        !senders.is_active("kitchen").await,
        "still in the table after {:?} of writes without a word back",
        started.elapsed()
    );
}

/// And the other way: a client that keeps sending is kept, whatever it
/// sends. A ping is not the only word that counts.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_that_keeps_sending_is_kept_without_a_ping() {
    let (port, senders, _server) = start_server(1).await;
    let (mut socket, _) = named_socket(port, "kitchen").await;
    assert!(
        registered(&senders, "kitchen").await,
        "the server took the client in"
    );

    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(4) {
        socket.send(note()).await.expect("the server reads");
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(
            senders.is_active("kitchen").await,
            "let go after {:?} while it was sending",
            started.elapsed()
        );
    }
}

/// A client that is let go is told so, once, on its connection.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_that_is_let_go_is_told_so() {
    let (port, senders, _server) = start_server(1).await;
    let (_socket, disconnects) = named_socket(port, "kitchen").await;
    assert!(
        registered(&senders, "kitchen").await,
        "the server took the client in"
    );

    let deadline = Instant::now() + Duration::from_secs(5);
    while senders.is_active("kitchen").await && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(!senders.is_active("kitchen").await, "let go");

    let deadline = Instant::now() + Duration::from_secs(3);
    while disconnects.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        disconnects.load(Ordering::SeqCst),
        1,
        "the disconnect notices the client read"
    );
}

/// A client of this library is kept while the server writes to it all the
/// time. It never goes quiet long enough for its checker to ping; the ping
/// it sends `retry_seconds` after each pong is what the server hears.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_of_this_library_is_kept_while_the_server_writes_to_it() {
    let (port, senders, _server) = start_server(3).await;
    let _client = connect_kitchen_screen(port).await;
    let deadline = Instant::now() + Duration::from_secs(5);
    while senders.is_empty() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(senders.len(), 1, "the client connected");

    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(8) {
        senders.send_all(note()).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(senders.len(), 1, "let go after {:?}", started.elapsed());
    }
}
