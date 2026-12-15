//! One WebSocket task owning `/api/remote.mux`.
//!
//! The task multiplexes every logical stream over a single socket, demultiplexes
//! `item` frames into per-`streamId` bounded channels, surfaces `error`/`end`,
//! sends application heartbeats, and reconnects by re-running `/connect` and
//! reopening streams. Reopened streams receive [`StreamFrame::Reconnected`]
//! before their fresh opening snapshot.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio::sync::{broadcast, mpsc};
use tokio::task::JoinHandle;
use tokio::time::{Instant, MissedTickBehavior};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::http::header::COOKIE;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

use crate::connection::DshConnection;
use crate::error::{DshError, RemoteError};
use crate::types::EventsFrame;

type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// Reconnect and heartbeat tuning.
#[derive(Clone, Debug)]
pub struct MuxConfig {
    /// Application ping cadence. The DSH host also pings on this cadence.
    pub heartbeat_interval: Duration,
    /// Terminate after this many consecutive missed pongs / silent intervals.
    pub max_missed_heartbeats: u32,
    /// First reconnect delay.
    pub reconnect_initial: Duration,
    /// Exponential backoff cap.
    pub reconnect_max: Duration,
    /// Per-stream `mpsc` capacity. A full channel fails that logical stream
    /// rather than stalling the whole mux.
    pub channel_capacity: usize,
}

impl Default for MuxConfig {
    fn default() -> Self {
        Self {
            heartbeat_interval: Duration::from_secs(2),
            max_missed_heartbeats: 2,
            reconnect_initial: Duration::from_millis(100),
            reconnect_max: Duration::from_secs(5),
            channel_capacity: 256,
        }
    }
}

/// Connection-level mux events.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MuxEvent {
    Connected,
    Reconnected,
    Disconnected { reason: String },
    Closed,
}

/// Frames delivered by one logical stream.
#[derive(Clone, Debug)]
pub enum StreamFrame {
    Item(Value),
    Error(RemoteError),
    End,
    /// The socket was lost. The stream will be reopened after a fresh
    /// `/connect`; its next item is normally a fresh `session/follow` snapshot.
    Disconnected {
        reason: String,
    },
    /// The stream was reopened; callers should expect a fresh snapshot.
    Reconnected,
}

/// One logical multiplexed stream.
pub struct Stream {
    id: String,
    rx: mpsc::Receiver<StreamFrame>,
    commands: mpsc::UnboundedSender<Command>,
    cancel_sent: bool,
}

impl std::fmt::Debug for Stream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Stream").field("id", &self.id).finish()
    }
}

impl Stream {
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Receive the next frame. `None` means the mux is gone.
    pub async fn recv(&mut self) -> Option<StreamFrame> {
        self.rx.recv().await
    }

    /// Cancel the stream on the host. Idempotent; [`Drop`] also cancels.
    pub fn cancel(&mut self) {
        if self.cancel_sent {
            return;
        }
        self.cancel_sent = true;
        let _ = self.commands.send(Command::Cancel {
            id: self.id.clone(),
        });
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        self.cancel();
    }
}

/// The mux handle. Clone it freely; all clones share one socket owner.
#[derive(Clone)]
pub struct Mux {
    inner: Arc<MuxInner>,
}

struct MuxInner {
    commands: mpsc::UnboundedSender<Command>,
    events: broadcast::Sender<MuxEvent>,
    join: StdMutex<Option<JoinHandle<()>>>,
    next_id: AtomicU64,
    channel_capacity: usize,
}

impl Drop for MuxInner {
    fn drop(&mut self) {
        let _ = self.commands.send(Command::Shutdown);
        if let Ok(mut join) = self.join.lock()
            && let Some(task) = join.take()
        {
            task.abort();
        }
    }
}

impl Mux {
    /// Start the mux supervisor. It connects immediately and reconnects on loss.
    pub fn connect(connection: DshConnection, config: MuxConfig) -> Self {
        let (commands, command_rx) = mpsc::unbounded_channel();
        let (events, _) = broadcast::channel(64);
        let supervisor_events = events.clone();
        let channel_capacity = config.channel_capacity.max(1);
        let task = tokio::spawn(supervise(connection, command_rx, supervisor_events, config));
        Self {
            inner: Arc::new(MuxInner {
                commands,
                events,
                join: StdMutex::new(Some(task)),
                next_id: AtomicU64::new(0),
                channel_capacity,
            }),
        }
    }

    /// Subscribe to connection-level lifecycle events.
    pub fn subscribe(&self) -> broadcast::Receiver<MuxEvent> {
        self.inner.events.subscribe()
    }

    /// Open one Remote stream. `args` is the method's named-argument object;
    /// the mux wraps it in the wire `payload.args`.
    pub fn open(&self, endpoint: impl Into<String>, args: Value) -> Result<Stream, DshError> {
        let id = format!(
            "s{}",
            self.inner.next_id.fetch_add(1, Ordering::Relaxed) + 1
        );
        let capacity = self.capacity();
        let (tx, rx) = mpsc::channel(capacity);
        self.inner
            .commands
            .send(Command::Open {
                id: id.clone(),
                endpoint: endpoint.into(),
                args,
                tx,
            })
            .map_err(|_| DshError::Closed)?;
        Ok(Stream {
            id,
            rx,
            commands: self.inner.commands.clone(),
            cancel_sent: false,
        })
    }

    /// Open the `$events` stream (approvals and questions).
    pub fn events(&self) -> Result<EventsStream, DshError> {
        // DSH's `$events` endpoint requires an empty named-argument object.
        self.open("$events", json!({})).map(EventsStream::new)
    }

    fn capacity(&self) -> usize {
        self.inner.channel_capacity
    }

    /// Stop the supervisor and close the socket. Safe to call more than once.
    pub async fn shutdown(&self) {
        let _ = self.inner.commands.send(Command::Shutdown);
        let task = self.inner.join.lock().ok().and_then(|mut join| join.take());
        if let Some(task) = task {
            let _ = task.await;
        }
    }
}

enum Command {
    Open {
        id: String,
        endpoint: String,
        args: Value,
        tx: mpsc::Sender<StreamFrame>,
    },
    Cancel {
        id: String,
    },
    Shutdown,
}

struct StreamState {
    endpoint: String,
    args: Value,
    tx: mpsc::Sender<StreamFrame>,
    opened_generation: Option<u64>,
}

/// Typed `$events` stream wrapper.
pub struct EventsStream {
    stream: Stream,
}

/// Items yielded by [`EventsStream`].
#[derive(Clone, Debug)]
pub enum EventsStreamItem {
    Frame(EventsFrame),
    Disconnected { reason: String },
    Reconnected,
    Error(RemoteError),
    End,
}

impl EventsStream {
    fn new(stream: Stream) -> Self {
        Self { stream }
    }

    pub fn id(&self) -> &str {
        self.stream.id()
    }

    pub async fn recv(&mut self) -> Option<EventsStreamItem> {
        Some(match self.stream.recv().await? {
            StreamFrame::Item(value) => EventsStreamItem::Frame(EventsFrame::from_value(value)),
            StreamFrame::Error(error) => EventsStreamItem::Error(error),
            StreamFrame::End => EventsStreamItem::End,
            StreamFrame::Disconnected { reason } => EventsStreamItem::Disconnected { reason },
            StreamFrame::Reconnected => EventsStreamItem::Reconnected,
        })
    }

    pub fn cancel(&mut self) {
        self.stream.cancel();
    }
}

async fn supervise(
    connection: DshConnection,
    mut commands: mpsc::UnboundedReceiver<Command>,
    events: broadcast::Sender<MuxEvent>,
    config: MuxConfig,
) {
    let mut streams: HashMap<String, StreamState> = HashMap::new();
    let mut generation = 0u64;
    let mut ever_connected = false;
    let mut disconnected_announced = false;
    let mut attempt = 0u32;

    loop {
        let mut socket = match connect_socket(&connection).await {
            Ok(socket) => socket,
            Err(error) => {
                let reason = error.to_string();
                if !disconnected_announced {
                    let _ = events.send(MuxEvent::Disconnected {
                        reason: reason.clone(),
                    });
                    announce_streams(&mut streams, &reason);
                    disconnected_announced = true;
                }
                if wait_backoff(&mut commands, &mut streams, backoff_delay(&config, attempt)).await
                {
                    let _ = events.send(MuxEvent::Closed);
                    return;
                }
                attempt = attempt.saturating_add(1);
                continue;
            }
        };

        generation = generation.saturating_add(1);
        attempt = 0;
        // A retry after a failed first connection is also a reconnect from the
        // caller's perspective: it already saw `Disconnected`.
        let reconnected = ever_connected || disconnected_announced;
        ever_connected = true;
        let _ = events.send(if reconnected {
            MuxEvent::Reconnected
        } else {
            MuxEvent::Connected
        });

        let exit = match open_all(&mut socket, &mut streams, generation, reconnected).await {
            Ok(()) => {
                run_socket(
                    &mut socket,
                    &mut commands,
                    &mut streams,
                    &config,
                    generation,
                )
                .await
            }
            Err(reason) => SocketExit::Lost(reason),
        };

        match exit {
            SocketExit::Shutdown => {
                let _ = socket.close(None).await;
                let _ = events.send(MuxEvent::Closed);
                return;
            }
            SocketExit::Lost(reason) => {
                let _ = socket.close(None).await;
                let _ = events.send(MuxEvent::Disconnected {
                    reason: reason.clone(),
                });
                disconnect_streams(&mut streams, &reason);
                disconnected_announced = true;
                if wait_backoff(&mut commands, &mut streams, backoff_delay(&config, attempt)).await
                {
                    let _ = events.send(MuxEvent::Closed);
                    return;
                }
                attempt = attempt.saturating_add(1);
            }
        }
    }
}

enum SocketExit {
    Shutdown,
    Lost(String),
}

async fn open_all(
    socket: &mut Ws,
    streams: &mut HashMap<String, StreamState>,
    generation: u64,
    reconnected: bool,
) -> Result<(), String> {
    let mut remove = Vec::new();
    for (id, state) in streams.iter_mut() {
        if state.tx.is_closed() {
            remove.push(id.clone());
            continue;
        }
        if reconnected {
            let _ = state.tx.try_send(StreamFrame::Reconnected);
        }
        if state.opened_generation != Some(generation) {
            send_open(socket, id, &state.endpoint, &state.args).await?;
            state.opened_generation = Some(generation);
        }
    }
    for id in remove {
        streams.remove(&id);
    }
    Ok(())
}

async fn run_socket(
    socket: &mut Ws,
    commands: &mut mpsc::UnboundedReceiver<Command>,
    streams: &mut HashMap<String, StreamState>,
    config: &MuxConfig,
    generation: u64,
) -> SocketExit {
    let period = config.heartbeat_interval.max(Duration::from_millis(1));
    let mut heartbeat = tokio::time::interval_at(Instant::now() + period, period);
    heartbeat.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut awaiting_pong = false;
    let mut missed = 0u32;

    loop {
        tokio::select! {
            command = commands.recv() => {
                match command {
                    None | Some(Command::Shutdown) => return SocketExit::Shutdown,
                    Some(Command::Open { id, endpoint, args, tx }) => {
                        if tx.is_closed() {
                            continue;
                        }
                        if let Err(reason) = send_open(socket, &id, &endpoint, &args).await {
                            return SocketExit::Lost(reason);
                        }
                        streams.insert(id, StreamState {
                            endpoint,
                            args,
                            tx,
                            opened_generation: Some(generation),
                        });
                    }
                    Some(Command::Cancel { id }) => {
                        if streams.remove(&id).is_none() {
                            continue;
                        }
                        if let Err(reason) = send_json(
                            socket,
                            &json!({ "type": "cancel", "streamId": id }),
                        ).await {
                            return SocketExit::Lost(reason);
                        }
                    }
                }
            }

            message = socket.next() => {
                awaiting_pong = false;
                missed = 0;
                match message {
                    None => return SocketExit::Lost("mux socket ended".to_string()),
                    Some(Err(error)) => return SocketExit::Lost(format!("mux socket error: {error}")),
                    Some(Ok(Message::Ping(payload))) => {
                        if let Err(reason) = send_message(socket, Message::Pong(payload)).await {
                            return SocketExit::Lost(reason);
                        }
                    }
                    Some(Ok(Message::Pong(_))) => {}
                    Some(Ok(Message::Close(frame))) => {
                        return SocketExit::Lost(match frame {
                            Some(frame) => format!(
                                "server closed the mux socket ({:?}: {})",
                                frame.code, frame.reason
                            ),
                            None => "server closed the mux socket".to_string(),
                        });
                    }
                    Some(Ok(Message::Binary(_))) => {
                        return SocketExit::Lost(
                            "binary frames are not part of the Remote stream protocol".to_string(),
                        );
                    }
                    Some(Ok(Message::Text(text))) => {
                        if let Some(reason) = handle_server_text(socket, &text, streams).await {
                            return SocketExit::Lost(reason);
                        }
                    }
                    Some(Ok(Message::Frame(_))) => {}
                }
            }

            _ = heartbeat.tick() => {
                if awaiting_pong {
                    missed = missed.saturating_add(1);
                    if missed >= config.max_missed_heartbeats {
                        return SocketExit::Lost("heartbeat timeout (missed pongs)".to_string());
                    }
                }
                if let Err(reason) = send_message(socket, Message::Ping(Vec::new().into())).await {
                    return SocketExit::Lost(reason);
                }
                awaiting_pong = true;
            }
        }
    }
}

async fn handle_server_text(
    socket: &mut Ws,
    text: &str,
    streams: &mut HashMap<String, StreamState>,
) -> Option<String> {
    let value: Value = match serde_json::from_str(text) {
        Ok(value) => value,
        // Unknown JSON must not tear down the socket; a malformed frame from
        // the host is ignored until the next heartbeat/drop.
        Err(_) => return None,
    };
    let kind = value.get("type").and_then(Value::as_str)?;
    let stream_id = value.get("streamId").and_then(Value::as_str);
    match kind {
        "item" => {
            let stream_id = stream_id?;
            let state = streams.get_mut(stream_id)?;
            let item = value.get("value").cloned().unwrap_or(Value::Null);
            if !deliver(state, StreamFrame::Item(item)) {
                streams.remove(stream_id);
                let _ =
                    send_json(socket, &json!({ "type": "cancel", "streamId": stream_id })).await;
            }
        }
        "error" => {
            let stream_id = stream_id?;
            let error = parse_stream_error(&value);
            if let Some(state) = streams.remove(stream_id) {
                let _ = state.tx.try_send(StreamFrame::Error(error));
            }
        }
        "end" => {
            let stream_id = stream_id?;
            if let Some(state) = streams.remove(stream_id) {
                let _ = state.tx.try_send(StreamFrame::End);
            }
        }
        // Forward-compatible: ignore frame types this crate does not know.
        _ => {}
    }
    None
}

fn parse_stream_error(value: &Value) -> RemoteError {
    serde_json::from_value(value.get("error").cloned().unwrap_or(Value::Null)).unwrap_or_else(
        |_| RemoteError::new("protocol/invalid-error", "invalid error frame", json!({})),
    )
}

fn deliver(state: &mut StreamState, frame: StreamFrame) -> bool {
    match state.tx.try_send(frame) {
        Ok(()) => true,
        Err(mpsc::error::TrySendError::Full(_)) => {
            let _ = state.tx.try_send(StreamFrame::Error(RemoteError::new(
                "transport/stream-overflow",
                "stream consumer fell too far behind; the host stream was cancelled",
                json!({}),
            )));
            false
        }
        Err(mpsc::error::TrySendError::Closed(_)) => false,
    }
}

fn announce_streams(streams: &mut HashMap<String, StreamState>, reason: &str) {
    for state in streams.values_mut() {
        let _ = state.tx.try_send(StreamFrame::Disconnected {
            reason: reason.to_string(),
        });
    }
}

fn disconnect_streams(streams: &mut HashMap<String, StreamState>, reason: &str) {
    for state in streams.values_mut() {
        state.opened_generation = None;
        let _ = state.tx.try_send(StreamFrame::Disconnected {
            reason: reason.to_string(),
        });
    }
}

async fn wait_backoff(
    commands: &mut mpsc::UnboundedReceiver<Command>,
    streams: &mut HashMap<String, StreamState>,
    delay: Duration,
) -> bool {
    let sleep = tokio::time::sleep(delay);
    tokio::pin!(sleep);
    loop {
        tokio::select! {
            _ = &mut sleep => return false,
            command = commands.recv() => match command {
                None | Some(Command::Shutdown) => return true,
                Some(Command::Open { id, endpoint, args, tx }) => {
                    if !tx.is_closed() {
                        streams.insert(id, StreamState {
                            endpoint,
                            args,
                            tx,
                            opened_generation: None,
                        });
                    }
                }
                Some(Command::Cancel { id }) => {
                    streams.remove(&id);
                }
            }
        }
    }
}

fn backoff_delay(config: &MuxConfig, attempt: u32) -> Duration {
    let initial = config.reconnect_initial.max(Duration::from_millis(1));
    let max = config.reconnect_max.max(initial);
    let factor = 1u32.checked_shl(attempt.min(16)).unwrap_or(u32::MAX);
    initial.saturating_mul(factor).min(max)
}

async fn connect_socket(connection: &DshConnection) -> Result<Ws, DshError> {
    // A fresh /connect is mandatory for every socket: closing the previous
    // socket deleted its peer, and a peer owns at most one socket.
    let cookie = connection.authenticate().await?;
    let url = connection.ws_mux_url()?;
    let uri: tokio_tungstenite::tungstenite::http::Uri = url
        .as_str()
        .parse()
        .map_err(|error| DshError::protocol(format!("invalid mux URL: {error}")))?;
    let mut request = uri
        .into_client_request()
        .map_err(|error| DshError::protocol(format!("building mux request failed: {error}")))?;
    request.headers_mut().insert(
        COOKIE,
        HeaderValue::from_str(&cookie)
            .map_err(|error| DshError::protocol(format!("invalid cookie value: {error}")))?,
    );
    // Deliberately no `Origin`: DSH's fence accepts an absent Origin and
    // rejects a mismatched one.

    let result = tokio::time::timeout(
        Duration::from_secs(10),
        tokio_tungstenite::connect_async(request),
    )
    .await;
    match result {
        Err(_) => Err(DshError::transport("mux WebSocket handshake timed out")),
        Ok(Ok((socket, _response))) => Ok(socket),
        Ok(Err(error)) => {
            let mapped = map_handshake_error(error);
            if matches!(
                mapped,
                DshError::Unauthenticated { .. } | DshError::Conflict { .. }
            ) {
                connection.invalidate_auth().await;
            }
            Err(mapped)
        }
    }
}

fn map_handshake_error(error: tokio_tungstenite::tungstenite::Error) -> DshError {
    use tokio_tungstenite::tungstenite::Error;
    match error {
        Error::Http(response) => {
            let status = response.status().as_u16();
            let body = response
                .body()
                .as_ref()
                .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
                .unwrap_or_default();
            DshError::from_http_status(status, "/api/remote.mux", &body)
        }
        Error::Url(error) => DshError::protocol(format!("mux URL was rejected: {error}")),
        other => DshError::WebSocket(other.to_string()),
    }
}

async fn send_open(
    socket: &mut Ws,
    stream_id: &str,
    endpoint: &str,
    args: &Value,
) -> Result<(), String> {
    send_json(
        socket,
        &json!({
            "type": "open",
            "streamId": stream_id,
            "endpoint": endpoint,
            "payload": { "args": args },
        }),
    )
    .await
}

async fn send_json(socket: &mut Ws, value: &Value) -> Result<(), String> {
    let text = serde_json::to_string(value)
        .map_err(|error| format!("serializing a mux frame failed: {error}"))?;
    send_message(socket, Message::Text(text.into())).await
}

async fn send_message(socket: &mut Ws, message: Message) -> Result<(), String> {
    socket
        .send(message)
        .await
        .map_err(|error| format!("writing a mux frame failed: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_is_bounded() {
        let config = MuxConfig {
            reconnect_initial: Duration::from_millis(100),
            reconnect_max: Duration::from_secs(1),
            ..MuxConfig::default()
        };
        assert_eq!(backoff_delay(&config, 0), Duration::from_millis(100));
        assert_eq!(backoff_delay(&config, 1), Duration::from_millis(200));
        assert_eq!(backoff_delay(&config, 10), Duration::from_secs(1));
        assert_eq!(backoff_delay(&config, u32::MAX), Duration::from_secs(1));
    }
}
