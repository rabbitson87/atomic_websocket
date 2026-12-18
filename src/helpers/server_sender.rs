//! Client-side server connection management for atomic_websocket.
//!
//! This module provides functionality for managing connections to WebSocket servers,
//! including message sending, connection status tracking, and automatic reconnection.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
#[cfg(feature = "bebop")]
use bebop::Record;
use tokio::sync::mpsc::{self, Receiver, Sender};
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;

#[cfg(feature = "bebop")]
use crate::generated::schema::Data;
#[cfg(all(test, feature = "bebop"))]
use crate::generated::schema::ServerConnectInfo;
#[cfg(test)]
use crate::Settings;
use crate::{
    helpers::{
        connection_store::ConnectionStore,
        get_internal_websocket::wrap_get_internal_websocket,
        get_outer_websocket::wrap_get_outer_websocket, metrics::Metrics,
    },
    log_debug, log_error, AtomicWebsocketType,
};

use crate::helpers::traits::date_time::now;

use super::{
    internal_client::ClientOptions, retry::ExponentialBackoff,
    types::RwServerSender,
};

/// Extracts the port from a stored server address.
///
/// Accepts both the full WebSocket URL form the library persists
/// (`ws://10.0.0.5:16250`) and a bare `host:port`, and returns `""` when the
/// address carries no port at all. Anything that is not a run of ASCII digits
/// is rejected rather than passed through, because the value is persisted and
/// later fed straight back to `ScanManager` and the reconnect path — a
/// malformed port there is silently sticky (see `RwServerSender::add`).
pub(crate) fn parse_port(server_address: &str) -> &str {
    server_address
        .trim_end_matches('/')
        .rsplit_once(':')
        .map(|(_, port)| valid_port(port))
        .unwrap_or("")
}

/// Normalizes a stored server address into something `connect_async` accepts.
///
/// The address persisted in `ServerConnectInfo` is handed straight to
/// `tokio_tungstenite::connect_async`, which needs a full WebSocket URL.
/// `ScanManager` already produces `ws://ip:port`, but an address that reached
/// storage another way — a bare IP typed into a host app's "server IP" field,
/// or a record written by an older build — has no scheme, and `connect_async`
/// then fails at URL-parse time. That failure happens *before* any
/// `send_status` call, so the client emits neither `Connected` nor
/// `Disconnected`: it simply never connects, and every host-side retry loop
/// waiting on a status transition waits forever. Normalizing here means each
/// consumer no longer has to remember to format the address itself.
pub(crate) fn to_ws_url(server_address: &str, port: &str) -> String {
    if server_address.contains("://") {
        return server_address.to_owned();
    }
    // Already carries its own port ("10.0.0.5:16250") — only the scheme is missing.
    if !parse_port(server_address).is_empty() {
        return format!("ws://{server_address}");
    }
    match valid_port(port) {
        "" => format!("ws://{server_address}"),
        port => format!("ws://{server_address}:{port}"),
    }
}

#[test]
fn test_to_ws_url() {
    // The regression this was written for: a bare IP with the port held separately.
    assert_eq!(to_ws_url("192.168.2.135", "16250"), "ws://192.168.2.135:16250");
    assert_eq!(to_ws_url("192.168.2.135:16250", "16250"), "ws://192.168.2.135:16250");
    // Already a URL — left exactly as-is, including a non-ws scheme.
    assert_eq!(to_ws_url("ws://192.168.2.135:16250", "16250"), "ws://192.168.2.135:16250");
    assert_eq!(to_ws_url("wss://example.com:443", ""), "wss://example.com:443");
    // No usable port anywhere: still yields a parseable URL rather than a bare host.
    assert_eq!(to_ws_url("192.168.2.135", ""), "ws://192.168.2.135");
    assert_eq!(to_ws_url("192.168.2.135", "//192.168.2.135"), "ws://192.168.2.135");
}

/// Returns `port` if it is a plain run of ASCII digits, `""` otherwise.
pub(crate) fn valid_port(port: &str) -> &str {
    if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) {
        port
    } else {
        ""
    }
}

#[test]
fn test_parse_port() {
    // The regression this was written for: the scheme's colon used to win.
    assert_eq!(parse_port("ws://192.168.2.135:16250"), "16250");
    assert_eq!(parse_port("wss://example.com:443/"), "443");
    assert_eq!(parse_port("192.168.2.135:16250"), "16250");
    assert_eq!(parse_port("ws://[::1]:16250"), "16250");
    // No port present — must yield "", never the host.
    assert_eq!(parse_port("ws://192.168.2.135"), "");
    assert_eq!(parse_port("192.168.2.135"), "");
    assert_eq!(parse_port("ws://192.168.2.135:"), "");
    assert_eq!(parse_port(""), "");
}

/// Represents the current status of a server connection.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum SenderStatus {
    /// Connection initialization started
    Start,
    /// Actively attempting to connect for the first time
    Connecting,
    /// Successfully connected to the server
    Connected,
    /// Disconnected from the server
    Disconnected,
    /// Lost connection, automatically attempting to reconnect
    Reconnecting,
}

/// Manages a connection to a WebSocket server from the client side.
///
/// Handles message sending, connection status updates, and reconnection logic.
pub struct ServerSender {
    /// Channel for sending messages to the server
    sx: Option<mpsc::Sender<Message>>,
    /// Ends the current connection when cancelled. Set with `sx`, taken
    /// with it.
    stop: Option<CancellationToken>,
    /// Persistence for connection-identity state (client ID, server connect info)
    pub connection_store: Arc<dyn ConnectionStore>,
    /// Reference to self for recursive operations
    pub server_sender: Option<RwServerSender>,
    /// Server IP address or WebSocket URL
    pub server_ip: String,
    /// Timestamp of the last received message
    pub server_received_times: i64,
    /// Timestamp at which the current connection was registered (0 before
    /// the first one).
    ///
    /// `server_received_times` belongs to whichever connection last heard
    /// from the server. Right after a reconnect that is still the old one,
    /// so the checker also needs to know how young the connection it is
    /// judging is.
    pub connected_at: i64,
    /// The number of the connection registered by the last
    /// [`add`](Self::add): 1 for the first, one more for each after it,
    /// never reused while the process runs. 0 before the first.
    ///
    /// `connected_at` is in whole seconds, so two connections made in one
    /// second share it; this number they do not.
    /// [`ServerSenderTrait::send_to`] takes it, so that a message meant for
    /// one connection never goes out on the one that replaced it. Read it
    /// with [`connection`](Self::connection); only `add` moves it.
    connection: u64,
    /// Pings queued on the current connection and pongs that came back on
    /// it. See [`delivery_mark`](Self::delivery_mark).
    traffic: Arc<ConnectionTraffic>,
    /// When the server was last heard from and when the current connection
    /// was registered, on a clock that does not move when the wall clock is
    /// set. Read through [`heard_ago`](Self::heard_ago) and
    /// [`registered_ago`](Self::registered_ago).
    heard_instant: Option<Instant>,
    registered_instant: Option<Instant>,
    /// How many dials have failed in a row on a client that keeps its address
    /// (`use_keep_ip`). Back to zero with every connection that is made.
    ///
    /// Such a client goes on dialing the address it has; this count is how
    /// it knows when that has stopped being enough and discovery, if it is
    /// on, should look for the server somewhere else.
    pub failed_dials: u32,
    /// Channel for sending connection status updates
    status_tx: Sender<SenderStatus>,
    /// Channel for receiving connection status updates (consumed once)
    status_rx: Option<Receiver<SenderStatus>>,
    /// Channel for sending received message data
    handle_message_tx: Sender<Vec<u8>>,
    /// Channel for receiving message data (consumed once)
    handle_message_rx: Option<Receiver<Vec<u8>>>,
    /// Connection configuration options
    pub options: ClientOptions,
    /// Whether a connection attempt is currently in progress
    pub is_try_connect: bool,
    /// Whether a local-network scan is currently in progress.
    ///
    /// Single-flight guard for discovery: `is_try_connect` only becomes true once
    /// `handle_websocket` starts (after a connection is established), so it cannot
    /// prevent overlapping scans while `ScanManager` is still searching. Without a
    /// dedicated flag, every repeated `get_internal_connect`/`scan_and_connect`
    /// call would start another scan, each holding a subnet's worth of in-flight
    /// sockets and exhausting ephemeral ports.
    pub is_scanning: bool,
    /// Metrics counters for observability
    pub metrics: Arc<Metrics>,
    /// Spillover buffer: stores messages when handler channel is full (non-blocking)
    spillover: std::sync::Mutex<VecDeque<Vec<u8>>>,
}

impl ServerSender {
    /// Creates a new ServerSender instance.
    ///
    /// # Arguments
    ///
    /// * `connection_store` - Persistence for connection-identity state (client ID, server connect info)
    /// * `server_ip` - Server IP address or WebSocket URL
    /// * `options` - Connection configuration options
    ///
    /// # Returns
    ///
    /// A new ServerSender instance
    pub fn new(
        connection_store: Arc<dyn ConnectionStore>,
        server_ip: String,
        options: ClientOptions,
    ) -> Self {
        let (status_tx, status_rx) = mpsc::channel(options.status_buffer_size);
        let (handle_message_tx, handle_message_rx) = mpsc::channel(options.handler_buffer_size);

        Self {
            sx: None,
            stop: None,
            connection_store,
            server_sender: None,
            server_ip,
            server_received_times: 0,
            connected_at: 0,
            connection: 0,
            traffic: Arc::default(),
            heard_instant: None,
            registered_instant: None,
            failed_dials: 0,
            status_tx,
            status_rx: Some(status_rx),
            handle_message_tx,
            handle_message_rx: Some(handle_message_rx),
            options,
            is_try_connect: false,
            is_scanning: false,
            metrics: Arc::new(Metrics::new()),
            spillover: std::sync::Mutex::new(VecDeque::new()),
        }
    }

    /// Gets the receiver for connection status updates.
    ///
    /// Returns `None` if the receiver has already been taken by a previous call.
    ///
    /// # Returns
    ///
    /// `Some(Receiver)` on the first call, `None` on subsequent calls
    pub fn get_status_receiver(&mut self) -> Option<Receiver<SenderStatus>> {
        self.status_rx.take()
    }

    /// Gets the receiver for incoming messages.
    ///
    /// Returns `None` if the receiver has already been taken by a previous call.
    ///
    /// # Returns
    ///
    /// `Some(Receiver)` on the first call, `None` on subsequent calls
    pub fn get_handle_message_receiver(&mut self) -> Option<Receiver<Vec<u8>>> {
        self.handle_message_rx.take()
    }

    /// Registers a reference to self for recursive operations.
    ///
    /// # Arguments
    ///
    /// * `server_sender` - Reference to this server sender wrapped in RwLock
    pub fn regist(&mut self, server_sender: RwServerSender) {
        self.server_sender = Some(server_sender);
    }

    /// Drops the current message sender and tells the connection to end.
    ///
    /// The connection is told through its stop signal, not through a message
    /// in its own queue. A message has to be taken off the queue and written
    /// to the socket before the connection acts on it — which a connection
    /// whose socket has stopped taking writes never gets round to, and which
    /// a build without `bebop` could not recognise when it did. The
    /// connection's writer sends the server its goodbye itself, if the
    /// socket will still take one.
    fn sx_drop(&mut self) {
        self.sx = None;
        if let Some(stop) = self.stop.take() {
            stop.cancel();
        }
    }

    /// The signal that ends the connection registered by the last
    /// [`add`](Self::add). Already cancelled when there is none — a
    /// connection that asks after it has been dropped is to end at once.
    pub(crate) fn stop_signal(&self) -> CancellationToken {
        self.stop.clone().unwrap_or_else(|| {
            let ended = CancellationToken::new();
            ended.cancel();
            ended
        })
    }

    /// Sets a new message sender and server IP.
    ///
    /// # Arguments
    ///
    /// * `sx` - New message sender channel
    /// * `server_ip` - Server IP address or WebSocket URL
    pub fn add(&mut self, sx: mpsc::Sender<Message>, server_ip: &str) {
        self.add_with_traffic(sx, server_ip, Arc::default());
    }

    /// [`add`](Self::add), for a connection whose traffic was counted from
    /// before it was registered (its first ping).
    pub(crate) fn add_with_traffic(
        &mut self,
        sx: mpsc::Sender<Message>,
        server_ip: &str,
        traffic: Arc<ConnectionTraffic>,
    ) {
        self.sx_drop();
        self.sx = Some(sx);
        self.stop = Some(CancellationToken::new());
        self.server_ip = server_ip.into();
        self.connected_at = now().timestamp();
        self.connection += 1;
        self.traffic = traffic;
        self.registered_instant = Some(Instant::now());
        self.failed_dials = 0;
    }

    /// The number of the registered connection (see the field).
    pub fn connection(&self) -> u64 {
        self.connection
    }

    /// Read right after [`ServerSenderTrait::send_to`] took a message on
    /// `connection`: how many pings had been queued on it by then. `None`
    /// when `connection` is no longer the registered one (the mark would be
    /// another connection's). Pass it to [`delivered`](Self::delivered).
    pub fn delivery_mark(&self, connection: u64) -> Option<u64> {
        self.is_live(connection)
            .then(|| self.traffic.pings.load(Ordering::SeqCst))
    }

    /// Whether `connection` is the registered one and has not been dropped.
    pub(crate) fn is_live(&self, connection: u64) -> bool {
        self.connection == connection && self.sx.is_some()
    }

    /// Whether the server has read a message that connection `connection`
    /// took when [`delivery_mark`](Self::delivery_mark) read `mark`.
    ///
    /// A connection is one ordered stream, and the server answers every ping
    /// with one pong, in order, on that connection (0.9.9 servers; an older
    /// server sends the pong to whichever connection has the client's id,
    /// so after a reconnect it can land on the new one). Every ping queued
    /// before the message was counted in `mark` before it was queued; so
    /// once more than `mark` pongs have come back, one of them answers a ping
    /// queued after the message, and the server read that ping after the
    /// message.
    ///
    /// `false` once the connection has been dropped or another registered:
    /// what it had not confirmed may never have arrived. Never `true` for a
    /// client that does not ping (`use_ping` off, or a build without
    /// `bebop`), or against a server that does not answer pings.
    pub fn delivered(&self, connection: u64, mark: u64) -> bool {
        self.is_live(connection) && self.traffic.pongs.load(Ordering::SeqCst) > mark
    }

    /// Records that the server was heard from just now.
    pub fn mark_heard(&mut self) {
        self.server_received_times = now().timestamp();
        self.heard_instant = Some(Instant::now());
    }

    /// How long since the server was last heard from, on any connection;
    /// `None` if it never has been (`server_received_times` is 0).
    ///
    /// The wall-clock stamp alone goes wrong when the clock is set back: a
    /// stamp from before reads as "just now" until the clock catches up, and
    /// a dead link passes for a live one all that time. So the longer of two
    /// readings counts: the monotonic one when the wall clock went back, the
    /// wall-clock one when the stamp itself was moved back (a caller standing
    /// for an hour of silence).
    pub fn heard_ago(&self) -> Option<Duration> {
        if self.server_received_times <= 0 {
            return None;
        }
        Some(longer(wall_clock_ago(self.server_received_times), self.heard_instant))
    }

    /// How long ago the current connection was registered; `None` before the
    /// first. Read like [`heard_ago`](Self::heard_ago).
    pub fn registered_ago(&self) -> Option<Duration> {
        if self.connected_at <= 0 {
            return None;
        }
        // A stamp in the clock's future with nothing to check it against
        // was set by hand; believed, it would read as "just made" until the
        // clock caught up, so it is not believed.
        if self.registered_instant.is_none() && self.connected_at > now().timestamp() {
            return None;
        }
        Some(longer(wall_clock_ago(self.connected_at), self.registered_instant))
    }

    /// Ends the current connection and keeps the server address.
    ///
    /// What [`remove_ip`](Self::remove_ip) does to the connection, without
    /// what it does to the address: for a connection that has gone silent on
    /// a client that is meant to dial the same server again.
    pub fn drop_connection(&mut self) {
        self.sx_drop();
    }

    /// Removes the current server IP and drops the connection.
    pub fn remove_ip(&mut self) {
        if !self.server_ip.is_empty() {
            self.sx_drop();
            self.server_ip = "".into();
        }
        // The count belongs to the address that has just gone.
        self.failed_dials = 0;
    }

    /// Sends a connection status update.
    ///
    /// Uses `try_send` since status updates are idempotent —
    /// dropping a redundant status update is acceptable.
    ///
    /// # Arguments
    ///
    /// * `status` - The connection status to send
    ///
    /// # Returns
    ///
    /// `true` if the status was sent, `false` if the channel was full
    pub fn send_status(&self, status: SenderStatus) -> bool {
        if self.status_tx.try_send(status).is_err() {
            log_debug!("Status channel full, dropping status update");
            self.metrics.inc_messages_dropped();
            return false;
        }
        true
    }

    /// Forwards received message data to the application (non-blocking).
    ///
    /// Uses `try_send` to avoid blocking the WebSocket read loop.
    /// If the handler channel is full, messages are buffered in a spillover
    /// queue and drained on subsequent calls. Messages are dropped only
    /// when the spillover buffer also reaches its cap.
    ///
    /// # Arguments
    ///
    /// * `data` - Binary message data
    pub fn send_handle_message(&self, data: Vec<u8>) {
        // Single lock guard for both drain and send (reduces lock contention)
        let mut spillover = self.spillover.lock().unwrap_or_else(|e| e.into_inner());

        // Step 1: drain any previously buffered messages first (ordering)
        while let Some(data) = spillover.front().cloned() {
            match self.handle_message_tx.try_send(data) {
                Ok(()) => {
                    spillover.pop_front();
                }
                Err(_) => break,
            }
        }

        // Step 2: attempt direct send or buffer
        if spillover.is_empty() {
            match self.handle_message_tx.try_send(data) {
                Ok(()) => (),
                Err(tokio::sync::mpsc::error::TrySendError::Full(data)) => {
                    if spillover.len() < self.options.spillover_buffer_size {
                        spillover.push_back(data);
                    } else {
                        self.metrics.inc_messages_dropped();
                    }
                }
                Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                    log_error!("Handle message channel closed");
                }
            }
        } else {
            // Spillover is non-empty — queue to maintain message ordering
            if spillover.len() < self.options.spillover_buffer_size {
                spillover.push_back(data);
            } else {
                self.metrics.inc_messages_dropped();
            }
        }
    }

    /// Drains buffered spillover messages into the handler channel (test-only).
    #[cfg(test)]
    fn drain_spillover(&self) {
        let mut spillover = self.spillover.lock().unwrap_or_else(|e| e.into_inner());
        while let Some(data) = spillover.front().cloned() {
            match self.handle_message_tx.try_send(data) {
                Ok(()) => {
                    spillover.pop_front();
                }
                Err(_) => break,
            }
        }
    }
}

/// Trait defining operations for server connection management.
///
/// This trait defines the interface for managing WebSocket server connections,
/// allowing for different implementations and thread-safe access.
#[async_trait]
pub trait ServerSenderTrait {
    /// Sets a new message sender and server IP.
    async fn add(&self, sx: mpsc::Sender<Message>, server_ip: &str);

    /// Sends a connection status update.
    async fn send_status(&self, status: SenderStatus);

    /// Forwards received message data to the application.
    #[cfg(feature = "bebop")]
    async fn send_handle_message(&self, data: Data<'_>);

    /// Forwards received message data to the application (raw bytes version).
    #[cfg(not(feature = "bebop"))]
    async fn send_handle_message(&self, data: Vec<u8>);

    /// Gets the receiver for connection status updates.
    async fn get_status_receiver(&self) -> Option<Receiver<SenderStatus>>;

    /// Gets the receiver for incoming messages.
    async fn get_handle_message_receiver(&self) -> Option<Receiver<Vec<u8>>>;

    /// Sends a message to the connected server.
    async fn send(&self, message: Message);

    /// Sends a message on one connection only: the one numbered
    /// `connection` (see [`ServerSender::connection`]). Returns whether that
    /// connection's queue took it, which [`send`](Self::send) does not say.
    ///
    /// `false` when that connection is not the one registered when this is
    /// called (it was dropped, or another replaced it), and when its queue
    /// would not take the message. `true` means the message is in that
    /// connection's queue, behind everything queued before it, the
    /// connection's first ping included; not that the server has read it,
    /// and not that the connection was still the registered one by then: a
    /// send that waits for room in a full queue can find the connection
    /// replaced when it gets in. It never reaches any other connection.
    ///
    /// New in 0.9.9 as a required method: an implementation of this trait
    /// outside the crate, if there is one, has to add it.
    async fn send_to(&self, message: Message, connection: u64) -> bool;

    /// Registers a reference to self for recursive operations.
    async fn regist(&mut self, server_sender: RwServerSender);

    /// Checks if the current server IP is valid, its connection open, and
    /// the server recently heard from.
    async fn is_valid_server_ip(&self) -> bool;

    /// Removes the current server IP and drops the connection.
    async fn remove_ip(&self);

    /// Removes the server IP if it matches the specified one.
    async fn remove_ip_if_valid_server_ip(&self, server_ip: &str);

    /// Updates the timestamp of the last received message.
    async fn write_received_times(&self);

    /// Checks if a connection to the specified server IP is needed.
    async fn is_need_connect(&self) -> bool;
}

/// Pings queued on one connection and pongs that came back on it.
#[derive(Debug, Default)]
pub(crate) struct ConnectionTraffic {
    pings: AtomicU64,
    pongs: AtomicU64,
}

impl ConnectionTraffic {
    /// Counted before the ping is queued, never after: a ping counted late
    /// could be ahead of a message whose mark did not include it, and its
    /// pong would then vouch for a message the server had not read.
    pub(crate) fn ping_queued(&self) {
        self.pings.fetch_add(1, Ordering::SeqCst);
    }

    pub(crate) fn pong_received(&self) {
        self.pongs.fetch_add(1, Ordering::SeqCst);
    }
}

/// Whether a message is a ping: its category, the first two bytes.
#[cfg(feature = "bebop")]
fn is_ping(message: &Message) -> bool {
    let data: &[u8] = match message {
        Message::Binary(bytes) => bytes,
        _ => return false,
    };
    data.len() >= 2
        && u16::from_le_bytes([data[0], data[1]]) == crate::schema::Category::Ping as u16
}

#[cfg(not(feature = "bebop"))]
fn is_ping(_message: &Message) -> bool {
    false
}

/// Time since a wall-clock stamp, in seconds; nothing for one in the future.
fn wall_clock_ago(stamp: i64) -> Duration {
    Duration::from_secs((now().timestamp() - stamp).max(0) as u64)
}

/// The longer of a wall-clock reading and a monotonic one, when there is one.
fn longer(wall_clock: Duration, since: Option<Instant>) -> Duration {
    since.map_or(wall_clock, |at| wall_clock.max(at.elapsed()))
}

/// Registers a connection — what [`ServerSenderTrait::add`] does — and
/// returns the signal that ends it and the connection's number.
///
/// Sender, signal, number and address are set under one lock, so what is
/// handed back belongs to this sender.
pub(crate) async fn register_connection(
    server_sender: &RwServerSender,
    sx: mpsc::Sender<Message>,
    server_ip: &str,
    traffic: Arc<ConnectionTraffic>,
) -> (CancellationToken, u64) {
    // Update in-memory state
    let (connection_store, stop, connection) = {
        let mut guard = server_sender.write().await;
        guard.add_with_traffic(sx, server_ip, traffic);
        (guard.connection_store.clone(), guard.stop_signal(), guard.connection)
    };

    log_debug!("set start server_ip: {:?}", server_ip);

    // Persist to database (set_server_connect_info handles upsert internally)
    //
    // `server_ip` arrives here as a full WebSocket URL — "ws://10.0.0.5:16250"
    // — from `ScanManager` and from every caller that formats it that way.
    // Splitting the whole string on ':' and taking index 1 therefore yielded
    // "//10.0.0.5", the *host*, because the scheme's own colon matches first.
    // That bogus port was persisted, deliberately preserved by
    // `clear_server_ip` on disconnect, and handed back as `connect_port` on
    // every subsequent reconnect and `ScanManager::new` — so one successful
    // connection was enough to poison reconnection for good.
    //
    // Take the last colon-separated segment instead, and only accept it if it
    // actually looks like a port, so a URL without one ("ws://10.0.0.5")
    // stores "" rather than "//10.0.0.5" all over again.
    let port = parse_port(server_ip);
    connection_store.set_server_connect_info(server_ip, port).await;
    (stop, connection)
}

/// Implementation of ServerSenderTrait for thread-safe server sender.
///
/// This implementation wraps a ServerSender instance with read-write locks
/// to provide thread-safe access.
#[async_trait]
impl ServerSenderTrait for RwServerSender {
    /// Sets a new message sender and server IP, also updating the database.
    async fn add(&self, sx: mpsc::Sender<Message>, server_ip: &str) {
        let _ = register_connection(self, sx, server_ip, Arc::default()).await;
    }

    /// Gets the receiver for connection status updates.
    async fn get_status_receiver(&self) -> Option<Receiver<SenderStatus>> {
        self.write().await.get_status_receiver()
    }

    /// Gets the receiver for incoming messages.
    async fn get_handle_message_receiver(&self) -> Option<Receiver<Vec<u8>>> {
        self.write().await.get_handle_message_receiver()
    }

    /// Sends a connection status update.
    ///
    /// The underlying `ServerSender::send_status` returns a `bool` indicating
    /// whether the status was sent, but the trait discards it since status
    /// updates are idempotent and dropping a redundant one is acceptable.
    async fn send_status(&self, status: SenderStatus) {
        self.read().await.send_status(status);
    }

    /// Forwards received message data to the application (non-blocking with spillover).
    #[cfg(feature = "bebop")]
    async fn send_handle_message(&self, data: Data<'_>) {
        let mut buf = Vec::with_capacity(256);
        if let Err(e) = data.serialize(&mut buf) {
            log_error!("Failed to serialize Data: {:?}", e);
            return;
        }
        let guard = self.read().await;
        guard.metrics.inc_messages_received();
        guard.send_handle_message(buf);
    }

    /// Forwards received message data to the application (non-blocking with spillover).
    #[cfg(not(feature = "bebop"))]
    async fn send_handle_message(&self, data: Vec<u8>) {
        let guard = self.read().await;
        guard.metrics.inc_messages_received();
        guard.send_handle_message(data);
    }

    /// Sends a message to the connected server.
    async fn send(&self, message: Message) {
        let _ = send_message(self, message, None).await;
    }

    async fn send_to(&self, message: Message, connection: u64) -> bool {
        send_message(self, message, Some(connection)).await
    }

    /// Registers a reference to self for recursive operations.
    async fn regist(&mut self, server_sender: RwServerSender) {
        self.write().await.regist(server_sender);
    }

    /// Checks if the current server IP is valid, its connection open, and
    /// the server recently heard from.
    ///
    /// Also needs a connection that is registered and still open. One that
    /// has ended or been dropped is not valid, however recently the server
    /// was heard from: a client that wakes reads what the server sent while
    /// it was asleep, all in one moment, and that alone would pass a
    /// connection the checker has just taken down for alive — and the dial
    /// that follows would be turned away as already connected.
    async fn is_valid_server_ip(&self) -> bool {
        let guard = self.read().await;
        let window = Duration::from_secs(guard.options.retry_seconds.max(1) * 2);
        !guard.server_ip.is_empty()
            && guard.sx.as_ref().is_some_and(|sx| !sx.is_closed())
            && guard.heard_ago().is_some_and(|ago| ago < window)
    }

    /// Removes the current server IP and drops the connection.
    async fn remove_ip(&self) {
        self.write().await.remove_ip();
    }

    /// Removes the server IP and clears persisted connection info.
    ///
    /// Delegates to the `ConnectionStore`, which handles both the bebop
    /// (clear `server_ip`, keep `port`) and non-bebop (remove entirely)
    /// storage encodings.
    async fn remove_ip_if_valid_server_ip(&self, server_ip: &str) {
        let connection_store = self.read().await.connection_store.clone();
        self.remove_ip().await;
        connection_store.clear_server_ip(server_ip).await;
    }

    /// Updates the timestamp of the last received message.
    async fn write_received_times(&self) {
        self.write().await.mark_heard();
    }

    /// Checks if a new connection attempt is needed.
    ///
    /// Returns true when no connection task is currently running (`is_try_connect == false`).
    /// The `is_try_connect` flag is set to true when `handle_websocket` begins and
    /// reset to false when it exits, providing reliable duplicate-connection prevention
    /// regardless of whether the server IP has changed.
    async fn is_need_connect(&self) -> bool {
        !self.read().await.is_try_connect
    }
}

/// What [`ServerSenderTrait::send`] and [`ServerSenderTrait::send_to`] do:
/// sends on the connection that is registered, or with `only` set, on that
/// connection and no other. Returns whether a connection's queue took the
/// message.
///
/// Extracts needed data under a brief read lock, then retries with
/// exponential backoff outside the lock to avoid blocking other operations.
async fn send_message(this: &RwServerSender, message: Message, only: Option<u64>) -> bool {
    {
        // Phase 1: Brief read lock to clone needed data. The connection is
        // checked under the same lock its sender is taken under, so a
        // connection registered in between cannot be the one used.
        let (sender, status_tx, options, server_sender_ref, connection_store, server_ip, metrics) = {
            let guard = this.read().await;
            if only.is_some_and(|connection| connection != guard.connection) {
                return false;
            }
            let Some(sx) = guard.sx.as_ref() else {
                return false;
            };
            if is_ping(&message) {
                guard.traffic.ping_queued();
            }
            (
                sx.clone(),
                guard.status_tx.clone(),
                guard.options.clone(),
                guard.server_sender.clone(),
                guard.connection_store.clone(),
                guard.server_ip.clone(),
                guard.metrics.clone(),
            )
        }; // Read lock released

        // Phase 2: Compute retry limit
        let limit_count = match options.retry_seconds > 5 {
            true => 5,
            false => match options.retry_seconds {
                0 | 1 => 1,
                _ => (options.retry_seconds - 1) as u32,
            },
        };

        // Phase 3: Retry loop — NO LOCK HELD
        // Uses cooperative blocking (no timeout) so that under backpressure the
        // sender waits for the channel to drain instead of prematurely declaring
        // the connection dead.  send().await returns Err only when the receiver
        // half is dropped (channel closed), which is the real disconnection signal.
        let mut backoff = ExponentialBackoff::new(50, 1, limit_count);
        loop {
            match sender.send(message.clone()).await {
                Ok(_) => {
                    metrics.inc_messages_sent();
                    return true;
                }
                Err(e) => {
                    log_error!(
                        "Send error (channel closed, attempt {}): {:?}",
                        backoff.count() + 1,
                        e
                    );
                    if !backoff.wait().await {
                        metrics.inc_send_errors();
                        // A send that was waiting on a connection which has
                        // since been dropped or replaced fails here too. That
                        // connection's end has been dealt with by whoever
                        // ended it; reporting it again would put
                        // `Disconnected` after the replacement's `Connected`.
                        let still_registered = this
                            .read()
                            .await
                            .sx
                            .as_ref()
                            .is_some_and(|current| current.same_channel(&sender));
                        if !still_registered {
                            return false;
                        }
                        // Retries exhausted: notify disconnection + spawn reconnection
                        let _ = status_tx.try_send(SenderStatus::Disconnected);
                        if let Some(ref ss) = server_sender_ref {
                            match options.atomic_websocket_type {
                                AtomicWebsocketType::Internal => {
                                    tokio::spawn(wrap_get_internal_websocket(
                                        connection_store,
                                        ss.clone(),
                                        server_ip,
                                        options,
                                    ));
                                }
                                AtomicWebsocketType::External => {
                                    tokio::spawn(wrap_get_outer_websocket(
                                        connection_store,
                                        ss.clone(),
                                        options,
                                    ));
                                }
                            }
                        }
                        return false;
                    }
                }
            }
        }
    }
}

/// Tests deserialization of server connection information.
#[cfg(feature = "bebop")]
#[test]
fn get_sercer_connect_info() {
    let binary: Vec<u8> = vec![0, 0, 0, 0, 5, 0, 0, 0, 49, 54, 50, 53, 48];
    let data = ServerConnectInfo::deserialize(&binary).unwrap();

    println!("{:?}", data);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::helpers::connection_store::NativeDbConnectionStore;

    #[cfg(not(feature = "native-db"))]
    use std::sync::Arc;

    #[cfg(not(feature = "native-db"))]
    use tokio::sync::{Mutex, RwLock};

    #[cfg(not(feature = "native-db"))]
    use crate::helpers::types::InMemoryStorage;

    /// Test helper name kept as `create_test_db` for minimal diff against the
    /// many call sites below, but it now returns a ready-to-use
    /// `Arc<dyn ConnectionStore>` (wrapping an in-memory `DB`) rather than a
    /// raw `DB`, matching `ServerSender::new`'s current signature.
    #[cfg(not(feature = "native-db"))]
    fn create_test_db() -> Arc<dyn ConnectionStore> {
        Arc::new(NativeDbConnectionStore::new(Arc::new(Mutex::new(
            InMemoryStorage::new(),
        ))))
    }

    #[cfg(not(feature = "native-db"))]
    fn create_test_options() -> ClientOptions {
        ClientOptions::default()
    }

    #[cfg(feature = "native-db")]
    use std::sync::Arc;

    #[cfg(feature = "native-db")]
    use tokio::sync::Mutex;

    /// Test helper name kept as `create_test_db_native` for minimal diff
    /// against the many call sites below, but it now returns a ready-to-use
    /// `Arc<dyn ConnectionStore>` (wrapping a real redb-backed `DB`) rather
    /// than a raw `DB`, matching `ServerSender::new`'s current signature.
    #[cfg(feature = "native-db")]
    fn create_test_db_native() -> Arc<dyn ConnectionStore> {
        use native_db::{Builder, Models};
        let mut models = Models::new();
        models.define::<Settings>().unwrap();
        let models: &'static Models = Box::leak(Box::new(models));
        let temp = tempfile::NamedTempFile::new().unwrap();
        let db = Arc::new(Mutex::new(
            Builder::new().create(models, temp.path()).unwrap(),
        ));
        Arc::new(NativeDbConnectionStore::new(db))
    }

    #[cfg(feature = "native-db")]
    fn create_test_options_native() -> ClientOptions {
        ClientOptions::default()
    }

    // ========================================================================
    // ServerSender 기본 동작 테스트
    // ========================================================================

    #[cfg(not(feature = "native-db"))]
    #[test]
    fn test_server_sender_new() {
        let db = create_test_db();
        let sender = ServerSender::new(db, "127.0.0.1:9000".to_string(), create_test_options());

        assert!(sender.sx.is_none());
        assert_eq!(sender.server_ip, "127.0.0.1:9000");
        assert_eq!(sender.server_received_times, 0);
        assert!(!sender.is_try_connect);
        assert!(sender.server_sender.is_none());
        assert!(sender.status_rx.is_some());
        assert!(sender.handle_message_rx.is_some());
    }

    #[cfg(not(feature = "native-db"))]
    #[test]
    fn test_server_sender_get_status_receiver() {
        let db = create_test_db();
        let mut sender = ServerSender::new(db, "".to_string(), create_test_options());

        // First call returns Some
        let rx = sender.get_status_receiver();
        assert!(rx.is_some());
        assert!(sender.status_rx.is_none());
    }

    #[cfg(not(feature = "native-db"))]
    #[test]
    fn test_server_sender_get_status_receiver_double_call_returns_none() {
        let db = create_test_db();
        let mut sender = ServerSender::new(db, "".to_string(), create_test_options());

        let _rx1 = sender.get_status_receiver();
        let rx2 = sender.get_status_receiver();
        assert!(rx2.is_none(), "Second call should return None");
    }

    #[cfg(not(feature = "native-db"))]
    #[test]
    fn test_server_sender_get_handle_message_receiver() {
        let db = create_test_db();
        let mut sender = ServerSender::new(db, "".to_string(), create_test_options());

        // First call returns Some
        let rx = sender.get_handle_message_receiver();
        assert!(rx.is_some());
        assert!(sender.handle_message_rx.is_none());
    }

    #[cfg(not(feature = "native-db"))]
    #[test]
    fn test_server_sender_get_handle_message_receiver_double_call_returns_none() {
        let db = create_test_db();
        let mut sender = ServerSender::new(db, "".to_string(), create_test_options());

        let _rx1 = sender.get_handle_message_receiver();
        let rx2 = sender.get_handle_message_receiver();
        assert!(rx2.is_none(), "Second call should return None");
    }

    #[cfg(not(feature = "native-db"))]
    #[test]
    fn test_server_sender_regist() {
        let db = create_test_db();
        let mut sender = ServerSender::new(db.clone(), "".to_string(), create_test_options());

        assert!(sender.server_sender.is_none());

        let rw_sender = Arc::new(RwLock::new(ServerSender::new(
            db,
            "".to_string(),
            create_test_options(),
        )));
        sender.regist(rw_sender);

        assert!(sender.server_sender.is_some());
    }

    #[cfg(not(feature = "native-db"))]
    #[test]
    fn test_server_sender_add_updates_state() {
        let db = create_test_db();
        let mut sender = ServerSender::new(db, "".to_string(), create_test_options());

        assert!(sender.sx.is_none());
        assert_eq!(sender.server_ip, "");

        let (tx, _rx) = mpsc::channel(8);
        sender.add(tx, "192.168.1.100:9000");

        assert!(sender.sx.is_some());
        assert_eq!(sender.server_ip, "192.168.1.100:9000");
    }

    #[cfg(not(feature = "native-db"))]
    #[tokio::test]
    async fn test_server_sender_remove_ip_clears_state() {
        let db = create_test_db();
        let mut sender =
            ServerSender::new(db, "192.168.1.100:9000".to_string(), create_test_options());

        let (tx, _rx) = mpsc::channel(8);
        sender.add(tx, "192.168.1.100:9000");

        assert!(!sender.server_ip.is_empty());

        sender.remove_ip();

        assert!(sender.server_ip.is_empty());
        assert!(sender.sx.is_none());
    }

    #[cfg(not(feature = "native-db"))]
    #[test]
    fn test_server_sender_remove_ip_empty_no_panic() {
        let db = create_test_db();
        let mut sender = ServerSender::new(db, "".to_string(), create_test_options());

        // 빈 상태에서 remove_ip 호출해도 패닉 없음
        sender.remove_ip();
        assert!(sender.server_ip.is_empty());
    }

    /// What the checker does to a silent connection on a client that keeps
    /// its address: the connection is told to end, the address stays.
    #[cfg(feature = "native-db")]
    #[tokio::test]
    async fn drop_connection_ends_the_connection_and_keeps_the_address() {
        let mut sender = ServerSender::new(
            create_test_db_native(),
            "".to_string(),
            create_test_options_native(),
        );
        let (tx, mut rx) = mpsc::channel(8);
        sender.add(tx, "ws://192.168.1.100:9000");
        let stop = sender.stop_signal();
        assert!(!stop.is_cancelled(), "a connection just registered is not over");

        sender.drop_connection();

        assert!(sender.sx.is_none(), "nothing can be sent on it any more");
        assert_eq!(sender.server_ip, "ws://192.168.1.100:9000");
        // The signal is how the connection learns it is over. Not a message
        // in its queue: a connection that cannot write never reads its queue.
        assert!(stop.is_cancelled());
        assert!(rx.try_recv().is_err(), "nothing is queued for the connection");
    }

    /// A connection is valid only while it is registered and open, however
    /// recently the server was heard from: a client that wakes reads what
    /// the server sent while it slept, all in one moment.
    #[cfg(feature = "native-db")]
    #[tokio::test]
    async fn a_connection_that_is_over_is_not_valid_however_recently_heard() {
        let sender: RwServerSender = Arc::new(tokio::sync::RwLock::new(ServerSender::new(
            create_test_db_native(),
            "".to_string(),
            create_test_options_native(),
        )));

        let (tx, rx) = mpsc::channel(8);
        sender.write().await.add(tx, "ws://192.168.1.100:9000");
        sender.write_received_times().await;
        assert!(sender.is_valid_server_ip().await, "open and heard from");

        drop(rx);
        sender.write_received_times().await;
        assert!(!sender.is_valid_server_ip().await, "its connection ended");

        let (tx, _rx) = mpsc::channel(8);
        sender.write().await.add(tx, "ws://192.168.1.100:9000");
        sender.write_received_times().await;
        assert!(sender.is_valid_server_ip().await, "a new connection");

        sender.write().await.drop_connection();
        sender.write_received_times().await;
        assert!(!sender.is_valid_server_ip().await, "dropped");
    }

    /// The same signal ends the connection whichever way it is dropped.
    #[cfg(feature = "native-db")]
    #[tokio::test]
    async fn every_way_of_dropping_a_connection_stops_it() {
        let mut sender = ServerSender::new(
            create_test_db_native(),
            "".to_string(),
            create_test_options_native(),
        );

        let (tx, _rx) = mpsc::channel(8);
        sender.add(tx, "ws://192.168.1.100:9000");
        let forgotten = sender.stop_signal();
        sender.remove_ip();
        assert!(forgotten.is_cancelled(), "remove_ip");

        let (tx, _rx) = mpsc::channel(8);
        sender.add(tx, "ws://192.168.1.100:9000");
        let replaced = sender.stop_signal();
        let (tx, _rx) = mpsc::channel(8);
        sender.add(tx, "ws://192.168.1.100:9000");
        assert!(replaced.is_cancelled(), "a newer connection");
        assert!(!sender.stop_signal().is_cancelled(), "the newer one goes on");
    }

    /// A connection that asks for its signal after it was dropped has to end
    /// at once, not wait for a signal nobody holds any more.
    #[cfg(feature = "native-db")]
    #[tokio::test]
    async fn the_signal_of_a_connection_that_is_gone_is_already_given() {
        let sender = ServerSender::new(
            create_test_db_native(),
            "".to_string(),
            create_test_options_native(),
        );
        assert!(sender.stop_signal().is_cancelled());
    }

    /// The count of failed dials belongs to an address; it goes when the
    /// address does.
    #[cfg(feature = "native-db")]
    #[tokio::test]
    async fn forgetting_the_address_forgets_how_often_it_failed() {
        let mut sender = ServerSender::new(
            create_test_db_native(),
            "ws://192.168.1.100:9000".to_string(),
            create_test_options_native(),
        );
        sender.failed_dials = 7;
        sender.remove_ip();
        assert_eq!(sender.failed_dials, 0);
    }

    #[cfg(feature = "native-db")]
    #[tokio::test]
    async fn drop_connection_without_a_connection_does_nothing() {
        let mut sender = ServerSender::new(
            create_test_db_native(),
            "ws://192.168.1.100:9000".to_string(),
            create_test_options_native(),
        );
        sender.drop_connection();
        assert_eq!(sender.server_ip, "ws://192.168.1.100:9000");
    }

    /// The checker judges a connection's silence from when it was made, so
    /// that has to be recorded when it is.
    #[cfg(feature = "native-db")]
    #[tokio::test]
    async fn add_records_when_the_connection_was_made() {
        let mut sender = ServerSender::new(
            create_test_db_native(),
            "".to_string(),
            create_test_options_native(),
        );
        assert_eq!(sender.connected_at, 0, "no connection yet");

        let before = now().timestamp();
        let (tx, _rx) = mpsc::channel(8);
        sender.add(tx, "ws://192.168.1.100:9000");

        assert!(sender.connected_at >= before);
        assert!(sender.connected_at <= now().timestamp());
    }

    #[cfg(not(feature = "native-db"))]
    #[tokio::test]
    async fn test_server_sender_send_status() {
        let db = create_test_db();
        let mut sender = ServerSender::new(db, "".to_string(), create_test_options());

        let mut rx = sender.get_status_receiver().expect("receiver");

        // 상태 전송
        sender.send_status(SenderStatus::Connected);

        // 수신 확인
        let status = rx.recv().await;
        assert!(status.is_some());
        assert_eq!(status.unwrap(), SenderStatus::Connected);
    }

    #[cfg(not(feature = "native-db"))]
    #[tokio::test]
    async fn test_server_sender_send_handle_message() {
        let db = create_test_db();
        let mut sender = ServerSender::new(db, "".to_string(), create_test_options());

        let mut rx = sender.get_handle_message_receiver().expect("receiver");

        // 메시지 전송 (now synchronous)
        sender.send_handle_message(vec![1, 2, 3, 4, 5]);

        // 수신 확인
        let data = rx.recv().await;
        assert!(data.is_some());
        assert_eq!(data.unwrap(), vec![1, 2, 3, 4, 5]);
    }

    // ========================================================================
    // Spillover buffer 테스트
    // ========================================================================

    /// 채널이 가득 찰 때 spillover buffer에 저장되는지 확인
    #[cfg(not(feature = "native-db"))]
    #[tokio::test]
    async fn test_spillover_stores_when_channel_full() {
        let db = create_test_db();
        let mut options = create_test_options();
        options.handler_buffer_size = 2; // 작은 채널로 빠르게 가득 차게 함
        options.spillover_buffer_size = 10;
        let mut sender = ServerSender::new(db, "".to_string(), options);

        let mut rx = sender.get_handle_message_receiver().expect("receiver");

        // 채널 용량(2)을 채움
        sender.send_handle_message(vec![1]);
        sender.send_handle_message(vec![2]);

        // 3번째부터는 spillover에 저장되어야 함
        sender.send_handle_message(vec![3]);
        sender.send_handle_message(vec![4]);
        sender.send_handle_message(vec![5]);

        // spillover에 3개 저장되었는지 확인
        let spillover_len = sender.spillover.lock().unwrap().len();
        assert_eq!(spillover_len, 3, "spillover에 3개 메시지가 저장되어야 함");

        // 채널에서 1개 읽으면 spillover drain이 가능해짐
        let msg = rx.recv().await.unwrap();
        assert_eq!(msg, vec![1]);

        // 다음 send_handle_message 호출 시 drain 시도
        sender.send_handle_message(vec![6]);

        // drain 후 spillover 확인 (채널 1칸 비었으므로 1개 drain + 새 메시지 1개 추가)
        let spillover_len = sender.spillover.lock().unwrap().len();
        assert!(
            spillover_len <= 3,
            "drain 후 spillover는 3 이하여야 함, actual: {}",
            spillover_len
        );

        // 전체 메시지 순서 보장: 2, 3, 4, 5, 6 순으로 수신
        let msg = rx.recv().await.unwrap();
        assert_eq!(msg, vec![2]);
    }

    /// spillover buffer cap 초과 시 메시지 drop 확인
    #[cfg(not(feature = "native-db"))]
    #[test]
    fn test_spillover_drops_when_cap_exceeded() {
        let db = create_test_db();
        let mut options = create_test_options();
        options.handler_buffer_size = 1;
        options.spillover_buffer_size = 3; // spillover cap = 3
        let mut sender = ServerSender::new(db, "".to_string(), options);

        let _rx = sender.get_handle_message_receiver().expect("receiver");

        // 채널 1칸 채움
        sender.send_handle_message(vec![1]);

        // spillover 3칸 채움
        sender.send_handle_message(vec![2]);
        sender.send_handle_message(vec![3]);
        sender.send_handle_message(vec![4]);

        assert_eq!(sender.spillover.lock().unwrap().len(), 3);

        // cap 초과 → drop되어야 함
        sender.send_handle_message(vec![5]);
        sender.send_handle_message(vec![6]);

        // spillover 크기는 여전히 3 (cap)
        assert_eq!(sender.spillover.lock().unwrap().len(), 3);

        // drop된 메시지 수 확인 (metrics)
        let snapshot = sender.metrics.snapshot();
        assert_eq!(
            snapshot.messages_dropped, 2,
            "cap 초과로 2개 메시지가 drop되어야 함"
        );
    }

    /// spillover drain 후 모든 메시지가 올바른 순서로 수신되는지 확인
    #[cfg(not(feature = "native-db"))]
    #[tokio::test]
    async fn test_spillover_drain_preserves_order() {
        let db = create_test_db();
        let mut options = create_test_options();
        options.handler_buffer_size = 2;
        options.spillover_buffer_size = 100;
        let mut sender = ServerSender::new(db, "".to_string(), options);

        let mut rx = sender.get_handle_message_receiver().expect("receiver");

        // 채널(2) + spillover에 메시지 적재
        for i in 1..=6u8 {
            sender.send_handle_message(vec![i]);
        }

        // 채널: [1, 2], spillover: [3, 4, 5, 6]
        assert_eq!(sender.spillover.lock().unwrap().len(), 4);

        // 채널에서 모두 빼면서 drain 유도
        let mut received = Vec::new();
        // 채널에서 2개 읽기
        received.push(rx.recv().await.unwrap());
        received.push(rx.recv().await.unwrap());

        // drain 유도: 새 메시지 전송 시 spillover drain 시도
        sender.send_handle_message(vec![7]);

        // 남은 메시지 모두 수신
        while let Ok(msg) = rx.try_recv() {
            received.push(msg);
        }

        // 순서 확인: 1, 2, 3, ... 순서가 보장되어야 함
        for i in 0..received.len().saturating_sub(1) {
            assert!(
                received[i] <= received[i + 1],
                "순서 위반: {:?} 다음에 {:?}",
                received[i],
                received[i + 1]
            );
        }
    }

    /// spillover buffer가 비어있을 때 drain이 무해한지 확인
    #[cfg(not(feature = "native-db"))]
    #[test]
    fn test_spillover_drain_empty_is_noop() {
        let db = create_test_db();
        let sender = ServerSender::new(db, "".to_string(), create_test_options());

        // 빈 상태에서 drain 호출 — 패닉 없어야 함
        sender.drain_spillover();
        assert_eq!(sender.spillover.lock().unwrap().len(), 0);
    }

    // ========================================================================
    // Spillover buffer 테스트 (native-db)
    // ========================================================================

    /// [native-db] 채널이 가득 찰 때 spillover buffer에 저장되는지 확인
    #[cfg(feature = "native-db")]
    #[tokio::test]
    async fn test_spillover_stores_when_channel_full_native_db() {
        let db = create_test_db_native();
        let mut options = create_test_options_native();
        options.handler_buffer_size = 2;
        options.spillover_buffer_size = 10;
        let mut sender = ServerSender::new(db, "".to_string(), options);

        let mut rx = sender.get_handle_message_receiver().expect("receiver");

        // 채널 용량(2)을 채움
        sender.send_handle_message(vec![1]);
        sender.send_handle_message(vec![2]);

        // 3번째부터는 spillover에 저장되어야 함
        sender.send_handle_message(vec![3]);
        sender.send_handle_message(vec![4]);
        sender.send_handle_message(vec![5]);

        let spillover_len = sender.spillover.lock().unwrap().len();
        assert_eq!(spillover_len, 3, "spillover에 3개 메시지가 저장되어야 함");

        // 채널에서 1개 읽으면 spillover drain이 가능해짐
        let msg = rx.recv().await.unwrap();
        assert_eq!(msg, vec![1]);

        // drain 유도
        sender.send_handle_message(vec![6]);

        let spillover_len = sender.spillover.lock().unwrap().len();
        assert!(
            spillover_len <= 3,
            "drain 후 spillover는 3 이하여야 함, actual: {}",
            spillover_len
        );

        let msg = rx.recv().await.unwrap();
        assert_eq!(msg, vec![2]);
    }

    /// [native-db] spillover buffer cap 초과 시 메시지 drop 확인
    #[cfg(feature = "native-db")]
    #[test]
    fn test_spillover_drops_when_cap_exceeded_native_db() {
        let db = create_test_db_native();
        let mut options = create_test_options_native();
        options.handler_buffer_size = 1;
        options.spillover_buffer_size = 3;
        let mut sender = ServerSender::new(db, "".to_string(), options);

        let _rx = sender.get_handle_message_receiver().expect("receiver");

        // 채널 1칸 + spillover 3칸 채움
        sender.send_handle_message(vec![1]);
        sender.send_handle_message(vec![2]);
        sender.send_handle_message(vec![3]);
        sender.send_handle_message(vec![4]);

        assert_eq!(sender.spillover.lock().unwrap().len(), 3);

        // cap 초과 → drop
        sender.send_handle_message(vec![5]);
        sender.send_handle_message(vec![6]);

        assert_eq!(sender.spillover.lock().unwrap().len(), 3);

        let snapshot = sender.metrics.snapshot();
        assert_eq!(
            snapshot.messages_dropped, 2,
            "cap 초과로 2개 메시지가 drop되어야 함"
        );
    }

    /// [native-db] spillover drain 후 메시지 순서 보장 확인
    #[cfg(feature = "native-db")]
    #[tokio::test]
    async fn test_spillover_drain_preserves_order_native_db() {
        let db = create_test_db_native();
        let mut options = create_test_options_native();
        options.handler_buffer_size = 2;
        options.spillover_buffer_size = 100;
        let mut sender = ServerSender::new(db, "".to_string(), options);

        let mut rx = sender.get_handle_message_receiver().expect("receiver");

        for i in 1..=6u8 {
            sender.send_handle_message(vec![i]);
        }

        assert_eq!(sender.spillover.lock().unwrap().len(), 4);

        let mut received = Vec::new();
        received.push(rx.recv().await.unwrap());
        received.push(rx.recv().await.unwrap());

        // drain 유도
        sender.send_handle_message(vec![7]);

        while let Ok(msg) = rx.try_recv() {
            received.push(msg);
        }

        for i in 0..received.len().saturating_sub(1) {
            assert!(
                received[i] <= received[i + 1],
                "순서 위반: {:?} 다음에 {:?}",
                received[i],
                received[i + 1]
            );
        }
    }

    /// [native-db] spillover buffer 빈 상태에서 drain 안전성 확인
    #[cfg(feature = "native-db")]
    #[test]
    fn test_spillover_drain_empty_is_noop_native_db() {
        let db = create_test_db_native();
        let sender = ServerSender::new(db, "".to_string(), create_test_options_native());

        sender.drain_spillover();
        assert_eq!(sender.spillover.lock().unwrap().len(), 0);
    }

    // ========================================================================
    // Spillover 완전 복구 테스트 — 채널 막힘 → spillover 저장 → 소비자 재개 → 전부 수신
    // ========================================================================

    /// 채널 가득 참 → spillover 저장 → 소비자가 읽기 시작 → spillover drain → 모든 메시지 수신 확인
    #[cfg(not(feature = "native-db"))]
    #[tokio::test]
    async fn test_spillover_full_recovery_all_messages_received() {
        let db = create_test_db();
        let mut options = create_test_options();
        options.handler_buffer_size = 3;
        options.spillover_buffer_size = 100;
        let mut sender = ServerSender::new(db, "".to_string(), options);

        let mut rx = sender.get_handle_message_receiver().expect("receiver");

        let total_messages = 20u8;

        // Phase 1: 소비자 없이 메시지 대량 전송 → 채널(3) 초과분은 spillover에 저장
        for i in 1..=total_messages {
            sender.send_handle_message(vec![i]);
        }

        // 채널에 3개, spillover에 17개
        assert_eq!(sender.spillover.lock().unwrap().len(), 17);
        assert_eq!(
            sender.metrics.snapshot().messages_dropped,
            0,
            "drop 없어야 함"
        );

        // Phase 2: 소비자가 읽기 시작 — 읽을 때마다 drain 유도를 위해 send_handle_message 호출
        let mut received = Vec::new();

        // 채널에서 먼저 읽기
        while let Ok(msg) = rx.try_recv() {
            received.push(msg[0]);
        }

        // drain 유도: 소비자가 읽어서 채널에 빈 공간 생김 → drain_spillover
        // drain은 send_handle_message 호출 시 발생하므로, 반복적으로 읽고 drain
        loop {
            sender.drain_spillover();

            let mut drained_any = false;
            while let Ok(msg) = rx.try_recv() {
                received.push(msg[0]);
                drained_any = true;
            }

            let remaining = sender.spillover.lock().unwrap().len();
            if remaining == 0 && !drained_any {
                break;
            }
        }

        // Phase 3: 검증 — 모든 메시지가 순서대로 수신됨
        assert_eq!(
            received.len(),
            total_messages as usize,
            "전체 {}개 메시지 모두 수신되어야 함, actual: {}",
            total_messages,
            received.len()
        );

        let expected: Vec<u8> = (1..=total_messages).collect();
        assert_eq!(
            received, expected,
            "메시지 순서가 1..={} 이어야 함",
            total_messages
        );

        // spillover 완전히 비었는지 확인
        assert_eq!(
            sender.spillover.lock().unwrap().len(),
            0,
            "spillover 완전 drain"
        );
        assert_eq!(sender.metrics.snapshot().messages_dropped, 0, "drop 없음");
    }

    /// [native-db] 채널 가득 참 → spillover 저장 → 소비자 재개 → 모든 메시지 수신 확인
    #[cfg(feature = "native-db")]
    #[tokio::test]
    async fn test_spillover_full_recovery_all_messages_received_native_db() {
        let db = create_test_db_native();
        let mut options = create_test_options_native();
        options.handler_buffer_size = 3;
        options.spillover_buffer_size = 100;
        let mut sender = ServerSender::new(db, "".to_string(), options);

        let mut rx = sender.get_handle_message_receiver().expect("receiver");

        let total_messages = 20u8;

        // Phase 1: 소비자 없이 메시지 대량 전송
        for i in 1..=total_messages {
            sender.send_handle_message(vec![i]);
        }

        assert_eq!(sender.spillover.lock().unwrap().len(), 17);
        assert_eq!(sender.metrics.snapshot().messages_dropped, 0);

        // Phase 2: 소비자 재개 — 읽고 drain 반복
        let mut received = Vec::new();

        while let Ok(msg) = rx.try_recv() {
            received.push(msg[0]);
        }

        loop {
            sender.drain_spillover();

            let mut drained_any = false;
            while let Ok(msg) = rx.try_recv() {
                received.push(msg[0]);
                drained_any = true;
            }

            let remaining = sender.spillover.lock().unwrap().len();
            if remaining == 0 && !drained_any {
                break;
            }
        }

        // Phase 3: 검증
        assert_eq!(received.len(), total_messages as usize);

        let expected: Vec<u8> = (1..=total_messages).collect();
        assert_eq!(received, expected);

        assert_eq!(sender.spillover.lock().unwrap().len(), 0);
        assert_eq!(sender.metrics.snapshot().messages_dropped, 0);
    }

    // ========================================================================
    // SenderStatus 테스트
    // ========================================================================

    #[test]
    fn test_sender_status_equality() {
        assert_eq!(SenderStatus::Start, SenderStatus::Start);
        assert_eq!(SenderStatus::Connected, SenderStatus::Connected);
        assert_eq!(SenderStatus::Disconnected, SenderStatus::Disconnected);

        assert_ne!(SenderStatus::Start, SenderStatus::Connected);
        assert_ne!(SenderStatus::Connected, SenderStatus::Disconnected);
    }

    #[test]
    fn test_sender_status_clone() {
        let status = SenderStatus::Connected;
        let cloned = status.clone();
        assert_eq!(status, cloned);
    }

    #[test]
    fn test_sender_status_debug() {
        let status = SenderStatus::Disconnected;
        let debug_str = format!("{:?}", status);
        assert!(debug_str.contains("Disconnected"));
    }

    // ========================================================================
    // ServerSenderTrait (RwServerSender) 테스트
    // ========================================================================

    #[cfg(not(feature = "native-db"))]
    fn create_rw_server_sender() -> RwServerSender {
        let db = create_test_db();
        Arc::new(RwLock::new(ServerSender::new(
            db,
            "".to_string(),
            create_test_options(),
        )))
    }

    #[cfg(not(feature = "native-db"))]
    #[tokio::test]
    async fn test_trait_is_valid_server_ip_empty() {
        let sender = create_rw_server_sender();

        // 빈 server_ip는 유효하지 않음
        assert!(!sender.is_valid_server_ip().await);
    }

    #[cfg(not(feature = "native-db"))]
    #[tokio::test]
    async fn test_trait_is_valid_server_ip_with_recent_activity() {
        let sender = create_rw_server_sender();

        // A registered connection, still open.
        let (tx, _rx) = mpsc::channel(8);
        sender.write().await.add(tx, "192.168.1.100:9000");

        // 활동 시간 업데이트
        sender.write_received_times().await;

        // 유효한 상태
        assert!(sender.is_valid_server_ip().await);
    }

    #[cfg(not(feature = "native-db"))]
    #[tokio::test]
    async fn test_trait_is_valid_server_ip_with_old_activity() {
        let sender = create_rw_server_sender();

        // A registered connection, still open: only the age counts here.
        let (tx, _rx) = mpsc::channel(8);
        sender.write().await.add(tx, "192.168.1.100:9000");
        {
            let mut guard = sender.write().await;
            // Heard from an hour ago, longer than retry_seconds * 2.
            guard.server_received_times = now().timestamp() - 3600;
        }

        // 활동이 오래되어 유효하지 않음
        assert!(!sender.is_valid_server_ip().await);
    }

    #[cfg(not(feature = "native-db"))]
    #[tokio::test]
    async fn test_trait_is_need_connect_not_trying() {
        let sender = create_rw_server_sender();

        {
            let mut guard = sender.write().await;
            guard.server_ip = "192.168.1.100:9000".to_string();
            guard.is_try_connect = false;
        }

        // is_try_connect가 false면 연결 필요 (IP가 달라도 같아도)
        assert!(sender.is_need_connect().await);
        assert!(sender.is_need_connect().await);
    }

    #[cfg(not(feature = "native-db"))]
    #[tokio::test]
    async fn test_trait_is_need_connect_already_trying() {
        let sender = create_rw_server_sender();

        {
            let mut guard = sender.write().await;
            guard.server_ip = "192.168.1.100:9000".to_string();
            guard.is_try_connect = true; // 이미 연결 시도 중
        }

        // is_try_connect가 true면 연결 불필요 (IP가 달라도 같아도)
        assert!(!sender.is_need_connect().await);
        assert!(!sender.is_need_connect().await);
    }

    #[cfg(not(feature = "native-db"))]
    #[tokio::test]
    async fn test_trait_write_received_times_updates_timestamp() {
        let sender = create_rw_server_sender();

        // 초기값 확인
        {
            let guard = sender.read().await;
            assert_eq!(guard.server_received_times, 0);
        }

        // 시간 업데이트
        sender.write_received_times().await;

        // 현재 시간으로 업데이트됨
        {
            let guard = sender.read().await;
            assert!(guard.server_received_times > 0);

            let now_ts = now().timestamp();
            assert!((guard.server_received_times - now_ts).abs() <= 1);
        }
    }

    #[cfg(not(feature = "native-db"))]
    #[tokio::test]
    async fn test_trait_remove_ip() {
        let sender = create_rw_server_sender();

        {
            let mut guard = sender.write().await;
            guard.server_ip = "192.168.1.100:9000".to_string();
        }

        sender.remove_ip().await;

        {
            let guard = sender.read().await;
            assert!(guard.server_ip.is_empty());
        }
    }

    #[cfg(not(feature = "native-db"))]
    #[tokio::test]
    async fn test_trait_send_status_through_rwlock() {
        let sender = create_rw_server_sender();

        let mut rx = sender.get_status_receiver().await.expect("receiver");

        sender.send_status(SenderStatus::Start).await;

        let status = rx.recv().await;
        assert!(status.is_some());
        assert_eq!(status.unwrap(), SenderStatus::Start);
    }
}
