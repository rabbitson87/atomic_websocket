//! What a client of this library does when the server lets it go.
//!
//! The server lets a client go when it has heard nothing from it for its
//! `client_timeout_seconds` (a kitchen screen whose program froze, or whose
//! PC went to sleep), and tells it so. The client dials again at once, if
//! its connection had lasted two retry periods. The server sends the same
//! notice to a connection it replaces with a newer one under the same client
//! id; a connection younger than that is left to the checker, so that two
//! clients with one id do not take the server from each other as fast as
//! they can dial.
//!
//! The servers here look at their clients every second.

#![cfg(all(feature = "native-db", feature = "bebop"))]

mod common;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use atomic_websocket::client_sender::ServerOptions;
use atomic_websocket::common::make_atomic_message;
use atomic_websocket::connection_store::{ConnectionStore, NativeDbConnectionStore};
use atomic_websocket::external::native_db::{Builder, Models};
use atomic_websocket::schema::{Category, Ping};
use atomic_websocket::server_sender::{
    get_internal_connect, ClientOptions, ServerSender, ServerSenderTrait,
};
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

type Socket = SplitSink<WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>, Message>;

/// A server that lets a client go after `client_timeout_seconds` without a
/// word, and looks every second. With `answers_pings` off it answers no
/// ping, so a client of this library hears nothing after its first ping and
/// says nothing more. The third value is the server; it runs while the
/// caller holds it.
async fn start_server(
    client_timeout_seconds: u64,
    answers_pings: bool,
) -> (u16, RwClientSenders, impl Sized) {
    let port = find_available_port().await;
    let senders = create_test_rw_client_senders();
    let options = ServerOptions {
        use_ping: answers_pings,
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

/// A websocket of the test's own, not this library's client. It names
/// itself with a ping and then only reads. The count is of the disconnect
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
/// address saved and kept, a look every `retry_seconds`.
async fn connect_kitchen_screen(
    port: u16,
    retry_seconds: u64,
) -> (RwServerSender, Arc<dyn ConnectionStore>, ClientOptions) {
    let store = make_store();
    let options = ClientOptions {
        use_ping: true,
        retry_seconds,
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
        options.clone(),
        sender.clone(),
    )
    .await;
    store
        .set_server_connect_info(&format!("ws://127.0.0.1:{port}"), &port.to_string())
        .await;
    client
        .get_internal_connect(None, store.clone())
        .await
        .expect("connect");
    // The checker it spawned holds what it needs; the handle is not wanted.
    std::mem::forget(client);
    (sender, store, options)
}

/// Waits up to `limit` for the server to hold `count` clients.
async fn holds(senders: &RwClientSenders, count: usize, limit: Duration) -> bool {
    let deadline = Instant::now() + limit;
    while Instant::now() < deadline {
        if senders.len() == count {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    senders.len() == count
}

/// Waits up to `limit` for the client's connection to be over.
async fn ended(sender: &RwServerSender, limit: Duration) -> bool {
    let deadline = Instant::now() + limit;
    while Instant::now() < deadline {
        if !sender.read().await.is_try_connect {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    false
}

/// Waits up to `limit` for the client to have registered connection number
/// `number`.
async fn connection_number(sender: &RwServerSender, number: u64, limit: Duration) -> bool {
    let deadline = Instant::now() + limit;
    while Instant::now() < deadline {
        if sender.read().await.connection() >= number {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    false
}

/// The client said nothing after its first ping, and the server let it go
/// after seven seconds of that and told it so (the server looks every
/// second, and counts in whole seconds: 7 to 9 seconds after the ping). The
/// client is back at once. Left to its checker it would dial no sooner than
/// two retry periods (six seconds here) after the notice: 13 seconds or more
/// after the first connection.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_the_server_lets_go_dials_again_at_once() {
    let (port, senders, _server) = start_server(7, false).await;
    let (sender, _store, _options) = connect_kitchen_screen(port, 3).await;
    assert!(
        connection_number(&sender, 1, Duration::from_secs(5)).await,
        "the client connected"
    );
    let first = Instant::now();

    assert!(
        connection_number(&sender, 2, Duration::from_secs(15)).await,
        "the client dialed again"
    );
    let between = first.elapsed();
    assert!(
        between >= Duration::from_millis(6500),
        "the second connection came {between:?} after the first: before the server let it go"
    );
    assert!(
        between <= Duration::from_secs(11),
        "the second connection came {between:?} after the first: not at once after the notice"
    );
    assert!(
        holds(&senders, 1, Duration::from_secs(3)).await,
        "the client is on the server again"
    );
}

/// Another connection takes the client's id a moment after the client
/// connected. The client is told it is let go, and leaves the id to the
/// other connection: it does not dial again at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_young_connection_that_is_replaced_does_not_dial_again_at_once() {
    let (port, senders, _server) = start_server(30, true).await;
    // Four seconds: its next ping, four seconds after the first pong, comes
    // well after the second and a half this test watches.
    let (sender, store, _options) = connect_kitchen_screen(port, 4).await;
    assert!(
        holds(&senders, 1, Duration::from_secs(5)).await,
        "the client connected"
    );
    let id = store.get_client_id().await;

    let (_socket, disconnects) = named_socket(port, &id).await;
    assert!(
        ended(&sender, Duration::from_secs(3)).await,
        "the client's connection is over"
    );
    tokio::time::sleep(Duration::from_millis(1500)).await;

    assert_eq!(
        disconnects.load(Ordering::SeqCst),
        0,
        "the other connection was not replaced"
    );
    assert_eq!(
        sender.read().await.connection(),
        1,
        "the client did not dial again"
    );
}

/// What the checker does right after a wake: it calls the connection dead
/// and drops it, while the frames the server sent during the sleep, read in
/// the same moment, say the server was heard from just now. The dial that
/// follows has to go out, not be turned away as already connected.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dial_after_the_connection_was_dropped_goes_out_however_recently_heard() {
    let (port, senders, _server) = start_server(30, true).await;
    let (sender, store, options) = connect_kitchen_screen(port, 2).await;
    assert!(
        holds(&senders, 1, Duration::from_secs(5)).await,
        "the client connected"
    );

    sender.write().await.drop_connection();
    assert!(
        ended(&sender, Duration::from_secs(3)).await,
        "the dropped connection is over"
    );
    sender.write_received_times().await;
    get_internal_connect(None, store, sender.clone(), options)
        .await
        .expect("connect");

    let deadline = Instant::now() + Duration::from_millis(1500);
    while sender.read().await.connection() < 2 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        sender.read().await.connection(),
        2,
        "the client dialed again"
    );
    assert!(
        holds(&senders, 1, Duration::from_secs(3)).await,
        "and is on the server"
    );
}

/// A connection this end dropped stays dropped, even when the server's
/// answer to its goodbye is a notice: the one that dropped it decides what
/// comes next.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_connection_this_end_dropped_is_not_dialed_again_on_the_notice() {
    let (port, senders, _server) = start_server(30, true).await;
    let (sender, _store, _options) = connect_kitchen_screen(port, 2).await;
    assert!(
        holds(&senders, 1, Duration::from_secs(5)).await,
        "the client connected"
    );
    // Older than two retry periods, so that only the drop keeps it from
    // dialing again.
    tokio::time::sleep(Duration::from_millis(4500)).await;

    sender.write().await.drop_connection();
    assert!(
        ended(&sender, Duration::from_secs(3)).await,
        "the dropped connection is over"
    );
    tokio::time::sleep(Duration::from_millis(1500)).await;

    assert_eq!(
        sender.read().await.connection(),
        1,
        "the client did not dial again"
    );
}
