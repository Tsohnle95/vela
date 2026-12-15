//! A local fake of DSH's authenticated web API.
//!
//! It implements only the contract surface this crate consumes: `/connect`
//! cookie minting and peer lifetime, `POST /api/<endpoint>` envelopes, and the
//! `/api/remote.mux` multiplexed WebSocket.

// Each integration test compiles this module on its own and uses a different
// subset of the fixture surface.
#![allow(dead_code)]

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Query, State};
use axum::http::header::{AUTHORIZATION, CONTENT_TYPE, COOKIE, ORIGIN, SET_COOKIE};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use url::Url;

const TEST_TOKEN: &str = "test-launch-token";
const COOKIE_NAME: &str = "dsh-auth-test";

/// One captured unary RPC.
#[derive(Debug, Clone)]
pub struct RpcRecord {
    pub endpoint: String,
    pub method: String,
    pub rpc_id: String,
    pub args: Value,
    pub has_cookie: bool,
    pub has_authorization: bool,
    pub has_host: bool,
    pub content_type: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct Behavior {
    /// Close the socket right after the first `session/follow` snapshot.
    pub close_first_follow_socket: bool,
    /// Send a durable event after a `session/follow` snapshot.
    pub follow_event_after_snapshot: bool,
    /// Use the full fixture history as the `session/follow` snapshot.
    pub rich_follow_snapshot: bool,
    /// Extra durable events (`event` payloads) sent after the snapshot.
    pub follow_events: Vec<Value>,
    /// Assistant presentation frames sent after the snapshot.
    pub assistant_stream_frames: Vec<Value>,
    /// Forward `api-session/status` and `api-session/error` emissions.
    pub forwarded_session_events: bool,
    /// Always answer `session/list` with 401 (used to test status mapping).
    pub always_unauthorized: bool,
    /// Number of sessions `session/list` exposes. `None` keeps the single
    /// `session-fake` fixture; `Some(n)` exposes `session-1..session-n`.
    pub session_count: Option<usize>,
}

#[derive(Debug, Clone, Default)]
struct Peer {
    socket: bool,
}

#[derive(Default)]
struct FakeState {
    peers: Mutex<HashMap<String, Peer>>,
    connect_count: AtomicUsize,
    rpc_count: AtomicUsize,
    ws_open_count: AtomicUsize,
    ws_origin_present: AtomicBool,
    follow_snapshot_count: AtomicUsize,
    socket_closed_count: AtomicUsize,
    unauthorized_count: AtomicUsize,
    next_peer: AtomicUsize,
    requests: Mutex<Vec<RpcRecord>>,
    event_results: Mutex<Vec<Value>>,
    behavior: Mutex<Behavior>,
    opens: Mutex<Vec<OpenRecord>>,
    /// Streams currently open on the server, per endpoint. This is the
    /// server's own view, so tests do not need adapter internals to prove that
    /// `session/list` opens no follow streams.
    streams_open: Mutex<HashMap<String, usize>>,
    /// Total streams ever opened, per endpoint.
    streams_opened: Mutex<HashMap<String, usize>>,
}

impl FakeState {
    fn stream_opened(&self, endpoint: &str) {
        *self
            .streams_open
            .lock()
            .unwrap()
            .entry(endpoint.to_string())
            .or_insert(0) += 1;
        *self
            .streams_opened
            .lock()
            .unwrap()
            .entry(endpoint.to_string())
            .or_insert(0) += 1;
    }

    fn stream_closed(&self, endpoint: &str) {
        let mut open = self.streams_open.lock().unwrap();
        let count = open.entry(endpoint.to_string()).or_insert(0);
        *count = count.saturating_sub(1);
    }
}

#[derive(Debug, Clone)]
pub struct OpenRecord {
    pub endpoint: String,
    pub stream_id: String,
    pub args: Value,
}

/// A running fake DSH server. Dropping it aborts the listener.
pub struct FakeDsh {
    pub base: Url,
    pub token: &'static str,
    state: Arc<FakeState>,
    task: JoinHandle<()>,
}

impl Drop for FakeDsh {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl FakeDsh {
    pub async fn start() -> Self {
        let state = Arc::new(FakeState::default());
        let app = Router::new()
            .route("/connect", get(connect))
            .route("/api/remote.mux", get(ws_upgrade))
            .route("/api/{*endpoint}", post(rpc))
            .with_state(state.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind fake");
        let address = listener.local_addr().expect("local addr");
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Self {
            base: Url::parse(&format!("http://{address}/")).expect("base url"),
            token: TEST_TOKEN,
            state,
            task,
        }
    }

    pub fn connect_count(&self) -> usize {
        self.state.connect_count.load(Ordering::SeqCst)
    }

    pub fn ws_open_count(&self) -> usize {
        self.state.ws_open_count.load(Ordering::SeqCst)
    }

    pub fn socket_closed_count(&self) -> usize {
        self.state.socket_closed_count.load(Ordering::SeqCst)
    }

    pub fn unauthorized_count(&self) -> usize {
        self.state.unauthorized_count.load(Ordering::SeqCst)
    }

    pub fn origin_present_on_upgrade(&self) -> bool {
        self.state.ws_origin_present.load(Ordering::SeqCst)
    }

    pub fn requests(&self) -> Vec<RpcRecord> {
        self.state.requests.lock().unwrap().clone()
    }

    pub fn event_results(&self) -> Vec<Value> {
        self.state.event_results.lock().unwrap().clone()
    }

    pub fn opens(&self) -> Vec<OpenRecord> {
        self.state.opens.lock().unwrap().clone()
    }

    /// Streams of `endpoint` the server currently has open.
    pub fn open_stream_count(&self, endpoint: &str) -> usize {
        self.state
            .streams_open
            .lock()
            .unwrap()
            .get(endpoint)
            .copied()
            .unwrap_or(0)
    }

    /// Streams of `endpoint` the server has ever opened.
    pub fn opened_stream_count(&self, endpoint: &str) -> usize {
        self.state
            .streams_opened
            .lock()
            .unwrap()
            .get(endpoint)
            .copied()
            .unwrap_or(0)
    }

    pub fn behavior(&self) -> std::sync::MutexGuard<'_, Behavior> {
        self.state.behavior.lock().unwrap()
    }

    pub async fn wait_for_socket_close(&self) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while self.socket_closed_count() == 0 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for the fake socket to close"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

async fn connect(
    State(state): State<Arc<FakeState>>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    state.connect_count.fetch_add(1, Ordering::SeqCst);
    if query.get("token").map(String::as_str) != Some(TEST_TOKEN) {
        return (StatusCode::UNAUTHORIZED, "bad token").into_response();
    }
    if query.get("interactions").map(String::as_str) != Some("answer") {
        return (StatusCode::BAD_REQUEST, "bad interactions").into_response();
    }
    if !headers.contains_key("host") {
        return (StatusCode::FORBIDDEN, "missing host").into_response();
    }
    let id = state.next_peer.fetch_add(1, Ordering::SeqCst) + 1;
    let peer = format!("peer-{id}");
    state
        .peers
        .lock()
        .unwrap()
        .insert(peer.clone(), Peer::default());
    let cookie =
        format!("{COOKIE_NAME}={peer}; Max-Age=2592000; Path=/; HttpOnly; SameSite=Strict");
    let mut response = (StatusCode::FOUND, "").into_response();
    response.headers_mut().insert(
        SET_COOKIE,
        HeaderValue::from_str(&cookie).expect("cookie header"),
    );
    response.headers_mut().insert(
        axum::http::header::LOCATION,
        HeaderValue::from_static("./api/remote.mux"),
    );
    response
}

async fn rpc(
    State(state): State<Arc<FakeState>>,
    Path(endpoint): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    state.rpc_count.fetch_add(1, Ordering::SeqCst);
    let Some(peer) = peer_from_headers(&headers) else {
        state.unauthorized_count.fetch_add(1, Ordering::SeqCst);
        return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    };
    if !state.peers.lock().unwrap().contains_key(&peer) {
        state.unauthorized_count.fetch_add(1, Ordering::SeqCst);
        return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    }
    let content_type = headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    if content_type
        .as_deref()
        .map(|value| value.split(';').next().unwrap_or("").trim())
        != Some("application/json")
    {
        return (StatusCode::UNSUPPORTED_MEDIA_TYPE, "content type").into_response();
    }
    let envelope: Value = match serde_json::from_slice(&body) {
        Ok(value) => value,
        Err(_) => return (StatusCode::BAD_REQUEST, "bad json").into_response(),
    };
    let method = envelope
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let rpc_id = envelope
        .get("rpcId")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let args = envelope
        .get("payload")
        .and_then(|payload| payload.get("args"))
        .cloned()
        .unwrap_or(Value::Null);
    state.requests.lock().unwrap().push(RpcRecord {
        endpoint: endpoint.clone(),
        method: method.clone(),
        rpc_id: rpc_id.clone(),
        args: args.clone(),
        has_cookie: headers.contains_key(COOKIE),
        has_authorization: headers.contains_key(AUTHORIZATION),
        has_host: headers.contains_key("host"),
        content_type,
    });
    if envelope.get("type").and_then(Value::as_str) != Some("client-request") {
        return (StatusCode::BAD_REQUEST, "not a client-request envelope").into_response();
    }
    if method != endpoint {
        return (StatusCode::BAD_REQUEST, "method does not match endpoint").into_response();
    }
    if state.behavior.lock().unwrap().always_unauthorized && endpoint == "session/list" {
        return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    }

    let result = match endpoint.as_str() {
        "session/list" => {
            if !args.get("_request").is_some() {
                json!({
                    "ok": false,
                    "error": { "code": "gateway/arguments-invalid", "message": "missing _request", "details": {} }
                })
            } else {
                json!({ "ok": true, "value": { "items": session_items(&state) } })
            }
        }
        "session/create" => {
            if !args
                .get("request")
                .and_then(|request| request.get("cwd"))
                .is_some()
            {
                json!({
                    "ok": false,
                    "error": { "code": "gateway/arguments-invalid", "message": "missing request", "details": {} }
                })
            } else {
                json!({ "ok": true, "value": { "sessionId": "session-created" } })
            }
        }
        "session/prompt" => json!({ "ok": true, "value": { "accepted": true } }),
        "session/cancel" => json!({ "ok": true, "value": { "accepted": true } }),
        "session/modelCatalog" => json!({
            "ok": true,
            "value": {
                "default": { "provider": "deepseek-official", "model": "deepseek-flash" },
                "routableProviders": ["deepseek-official"],
                "groups": [{
                    "id": "deepseek-official",
                    "name": "DeepSeek",
                    "models": [{
                        "id": "deepseek-flash",
                        "name": "DeepSeek Flash",
                        "reasoning": {
                            "efforts": [{ "id": "high", "name": "High" }],
                            "defaultEffort": "high"
                        }
                    }]
                }],
                "failures": []
            }
        }),
        "session/state" => json!({
            "ok": true,
            "value": {
                "cursor": 1,
                "active": true,
                "running": false,
                "queue": [{
                    "id": "queue-1",
                    "placement": "queued",
                    "content": [{ "type": "text", "text": "queued message" }]
                }],
                "pendingInput": []
            }
        }),
        "session/events" => {
            if args.pointer("/request/address").is_none() {
                json!({
                    "ok": false,
                    "error": { "code": "gateway/arguments-invalid", "message": "missing address", "details": {} }
                })
            } else {
                json!({
                    "ok": true,
                    "value": {
                        "cursor": 8,
                        "records": fake_session_events()
                            .into_iter()
                            .map(|event| json!({ "type": "event", "event": event }))
                            .collect::<Vec<_>>(),
                        "hasMore": false
                    }
                })
            }
        }
        "session/selectModel" => json!({
            "ok": true,
            "value": { "selected": {
                "provider": args.pointer("/request/provider").and_then(Value::as_str).unwrap_or("deepseek-official"),
                "model": args.pointer("/request/model").and_then(Value::as_str).unwrap_or("deepseek-flash")
            } }
        }),
        "$events/result" => {
            state.event_results.lock().unwrap().push(args.clone());
            json!({ "ok": true, "value": null })
        }
        _ => return (StatusCode::NOT_FOUND, "not found").into_response(),
    };
    Json(json!({
        "type": "server-response",
        "rpcId": rpc_id,
        "result": result,
    }))
    .into_response()
}

async fn ws_upgrade(
    State(state): State<Arc<FakeState>>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    state
        .ws_origin_present
        .store(headers.contains_key(ORIGIN), Ordering::SeqCst);
    let Some(peer) = peer_from_headers(&headers) else {
        return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    };
    {
        let mut peers = state.peers.lock().unwrap();
        let Some(record) = peers.get_mut(&peer) else {
            return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
        };
        if record.socket {
            return (StatusCode::CONFLICT, "conflict").into_response();
        }
        record.socket = true;
    }
    let state = state.clone();
    upgrade
        .on_upgrade(move |socket| handle_socket(state, peer, socket))
        .into_response()
}

async fn handle_socket(state: Arc<FakeState>, peer: String, mut socket: WebSocket) {
    state.ws_open_count.fetch_add(1, Ordering::SeqCst);
    // This socket's logical streams: stream id -> endpoint. Socket loss closes
    // every one of them, exactly as the host does.
    let mut open_streams: HashMap<String, String> = HashMap::new();
    let mut should_close = false;
    while !should_close {
        let message = socket.recv().await;
        let Some(Ok(message)) = message else {
            break;
        };
        match message {
            Message::Text(text) => {
                let Ok(value) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };
                let kind = value.get("type").and_then(Value::as_str).unwrap_or("");
                let stream_id = value
                    .get("streamId")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                match kind {
                    "open" => {
                        let endpoint = value
                            .get("endpoint")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        let args = value
                            .get("payload")
                            .and_then(|payload| payload.get("args"))
                            .cloned()
                            .unwrap_or(Value::Null);
                        state.opens.lock().unwrap().push(OpenRecord {
                            endpoint: endpoint.clone(),
                            stream_id: stream_id.clone(),
                            args: args.clone(),
                        });
                        if open_streams
                            .insert(stream_id.clone(), endpoint.clone())
                            .is_none()
                        {
                            state.stream_opened(&endpoint);
                        }
                        if handle_open(&state, &mut socket, &stream_id, &endpoint, &args).await {
                            should_close = true;
                        }
                    }
                    "cancel" | "end" => {
                        if let Some(endpoint) = open_streams.remove(&stream_id) {
                            state.stream_closed(&endpoint);
                        }
                    }
                    "item" => {
                        // The client sends no uplink for these endpoints.
                    }
                    _ => {}
                }
            }
            Message::Ping(payload) => {
                let _ = socket.send(Message::Pong(payload)).await;
            }
            Message::Close(_) => break,
            _ => {}
        }
    }
    let _ = socket.send(Message::Close(None)).await;
    for endpoint in open_streams.values() {
        state.stream_closed(endpoint);
    }
    state.peers.lock().unwrap().remove(&peer);
    state.socket_closed_count.fetch_add(1, Ordering::SeqCst);
}

/// `session/list` items. `session_count = Some(n)` makes the list scale to
/// `n` sessions so a test can prove that listing opens no follow streams.
fn session_items(state: &FakeState) -> Vec<Value> {
    match state.behavior.lock().unwrap().session_count {
        Some(count) => (1..=count)
            .map(|index| {
                json!({
                    "sessionId": format!("session-{index}"),
                    "updatedAt": index as i64,
                    "running": false,
                    "blank": true,
                    "agentAvailable": true,
                    "cwd": "/tmp",
                    "projections": {
                        "kind": "sequenced",
                        "asOfSeq": 7,
                        "values": { "title": format!("Session {index}") }
                    }
                })
            })
            .collect(),
        None => vec![json!({
            "sessionId": "session-fake",
            "updatedAt": 1,
            "running": false,
            "blank": true,
            "agentAvailable": true,
            "cwd": "/tmp",
            "projections": {
                "kind": "sequenced",
                "asOfSeq": 7,
                "values": { "title": "Fake session" }
            }
        })],
    }
}

/// Deterministic fixture history shared by `session/events` and the rich
/// `session/follow` snapshot.
pub fn fake_session_events() -> Vec<Value> {
    vec![
        json!({ "type": "turn/start", "seq": 0, "time": 10, "data": { "turn": 1 } }),
        json!({
            "type": "user/message",
            "seq": 1,
            "time": 11,
            "data": {
                "id": "message-user",
                "role": "user",
                "source": { "kind": "user" },
                "content": [{ "type": "text", "text": "hello" }]
            },
            "surfaceOp": "append"
        }),
        json!({
            "type": "tool/call",
            "seq": 2,
            "time": 12,
            "data": {
                "turn": 1,
                "step": 1,
                "callId": "call-1",
                "name": "bash",
                "arguments": "{\"command\":\"ls\"}"
            }
        }),
        json!({
            "type": "assistant/message",
            "seq": 3,
            "time": 13,
            "data": {
                "turn": 1,
                "step": 1,
                "message": {
                    "id": "message-assistant",
                    "role": "assistant",
                    "source": { "kind": "model", "provider": "deepseek-official", "model": "deepseek-flash" },
                    "content": [
                        { "type": "text", "text": "Hi there" },
                        { "type": "reasoning", "text": "thinking" },
                        { "type": "tool-call", "id": "call-1", "name": "bash", "arguments": "{\"command\":\"ls\"}" }
                    ]
                },
                "stream": [],
                "usage": { "inputTokens": 10, "outputTokens": 5, "reasoningTokens": 2 },
                "surfaceOp": "append"
            }
        }),
        json!({
            "type": "tool/result",
            "seq": 4,
            "time": 14,
            "data": {
                "turn": 1,
                "step": 1,
                "message": {
                    "id": "message-tool",
                    "role": "tool",
                    "source": { "kind": "tool", "callId": "call-1" },
                    "toolCallId": "call-1",
                    "content": [{ "type": "text", "text": "file.txt" }]
                },
                "surfaceOp": "append"
            }
        }),
        json!({
            "type": "turn/end",
            "seq": 5,
            "time": 15,
            "data": { "turn": 1, "reason": { "kind": "completed" } }
        }),
        json!({
            "type": "session/title",
            "seq": 6,
            "time": 16,
            "data": { "title": "Fake session", "messageSeqs": [1], "source": { "kind": "fallback" } }
        }),
        json!({
            "type": "todo/write",
            "seq": 7,
            "time": 17,
            "data": { "todos": [{ "content": "Ship it", "status": "in_progress" }] }
        }),
        json!({
            "type": "model/selection",
            "seq": 8,
            "time": 18,
            "data": { "provider": "deepseek-official", "model": "deepseek-flash", "reasoningEffort": "high" }
        }),
    ]
}

async fn handle_open(
    state: &Arc<FakeState>,
    socket: &mut WebSocket,
    stream_id: &str,
    endpoint: &str,
    args: &Value,
) -> bool {
    match endpoint {
        "session/follow" => {
            let session_id = args
                .get("request")
                .and_then(|request| request.get("address"))
                .and_then(|address| address.get("sessionId"))
                .and_then(Value::as_str)
                .unwrap_or("session-unknown");
            let assistant = args
                .get("request")
                .and_then(|request| request.get("assistantStream"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let rich = state.behavior.lock().unwrap().rich_follow_snapshot;
            let records = if rich {
                fake_session_events()
                    .into_iter()
                    .map(|event| json!({ "type": "event", "event": event }))
                    .collect::<Vec<_>>()
            } else {
                vec![json!({
                    "type": "event",
                    "event": {
                        "type": "permission/preset",
                        "seq": 0,
                        "time": 1,
                        "data": { "preset": "workspace-write" }
                    }
                })]
            };
            let mut snapshot = json!({
                "type": "snapshot",
                "header": {
                    "version": 4,
                    "id": session_id,
                    "createdAt": 1,
                    "isSeeded": false,
                    "cwd": "/tmp"
                },
                "cursor": 2,
                "records": records,
                "hasMore": false,
                "projections": {
                    "asOfSeq": 2,
                    "values": { "title": if rich { "Fake session" } else { "" } }
                }
            });
            if assistant {
                snapshot["assistantStream"] = json!({ "revision": 0 });
            }
            send_item(state, socket, stream_id, snapshot).await;
            let (follow_events, assistant_frames) = {
                let behavior = state.behavior.lock().unwrap();
                (
                    behavior.follow_events.clone(),
                    behavior.assistant_stream_frames.clone(),
                )
            };
            for event in follow_events {
                send_item(
                    state,
                    socket,
                    stream_id,
                    json!({ "type": "event", "event": event }),
                )
                .await;
            }
            for frame in assistant_frames {
                send_item(
                    state,
                    socket,
                    stream_id,
                    json!({ "type": "assistant-stream", "frame": frame }),
                )
                .await;
            }
            let snapshot_number = state.follow_snapshot_count.fetch_add(1, Ordering::SeqCst) + 1;
            if state.behavior.lock().unwrap().follow_event_after_snapshot {
                send_item(
                    state,
                    socket,
                    stream_id,
                    json!({
                        "type": "event",
                        "event": {
                            "type": "turn/start",
                            "seq": 2,
                            "time": 2,
                            "data": { "turn": 1 }
                        }
                    }),
                )
                .await;
            }
            if snapshot_number == 1 && state.behavior.lock().unwrap().close_first_follow_socket {
                let _ = socket.send(Message::Close(None)).await;
                return true;
            }
            false
        }
        "test/two" => {
            let tag = args.get("tag").cloned().unwrap_or(Value::Null);
            for n in 1..=2 {
                send_item(
                    state,
                    socket,
                    stream_id,
                    json!({ "stream": tag.clone(), "n": n }),
                )
                .await;
            }
            send(socket, json!({ "type": "end", "streamId": stream_id })).await;
            false
        }
        "test/error" => {
            send(
                socket,
                json!({
                    "type": "error",
                    "streamId": stream_id,
                    "error": {
                        "code": "session/test-error",
                        "message": "the host refused this stream",
                        "details": { "why": "test" }
                    }
                }),
            )
            .await;
            false
        }
        "test/unknown" => {
            send_item(
                state,
                socket,
                stream_id,
                json!({ "type": "future-frame", "x": 1 }),
            )
            .await;
            send(socket, json!({ "type": "end", "streamId": stream_id })).await;
            false
        }
        "$events" => {
            send_item(
                state,
                socket,
                stream_id,
                json!({
                    "type": "ready",
                    "clientId": "client-1",
                    "host": { "name": "fake" }
                }),
            )
            .await;
            send_item(
                state,
                socket,
                stream_id,
                json!({
                    "type": "waterfall",
                    "event": "approval/request",
                    "eventId": "event-1",
                    "agentId": "session-fake",
                    "request": { "toolName": "bash", "callId": "call-1", "reason": "run ls" }
                }),
            )
            .await;
            if state.behavior.lock().unwrap().forwarded_session_events {
                send_item(
                    state,
                    socket,
                    stream_id,
                    json!({
                        "type": "emit",
                        "event": "api-session/status",
                        "args": ["session-fake", true]
                    }),
                )
                .await;
                send_item(
                    state,
                    socket,
                    stream_id,
                    json!({
                        "type": "emit",
                        "event": "api-session/error",
                        "args": ["session-fake", "agent blew up"]
                    }),
                )
                .await;
            }
            false
        }
        _ => {
            send(socket, json!({ "type": "end", "streamId": stream_id })).await;
            false
        }
    }
}

async fn send_item(_state: &Arc<FakeState>, socket: &mut WebSocket, stream_id: &str, value: Value) {
    send(
        socket,
        json!({ "type": "item", "streamId": stream_id, "value": value }),
    )
    .await;
}

async fn send(socket: &mut WebSocket, value: Value) {
    let text = serde_json::to_string(&value).expect("frame json");
    let _ = socket.send(Message::Text(text.into())).await;
}

fn peer_from_headers(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get(COOKIE)?.to_str().ok()?;
    for segment in raw.split(';') {
        if let Some((name, value)) = segment.trim().split_once('=')
            && name == COOKIE_NAME
        {
            return Some(value.trim().to_string());
        }
    }
    None
}
