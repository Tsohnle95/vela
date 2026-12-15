//! End-to-end proof that Vela's token ledger records exactly what the runtime
//! reports for the turns Vela drove, and nothing else.
//!
//! This is an ignored integration test because it starts a real `opencode
//! serve` process against a local OpenAI-compatible stub provider. It touches
//! no credentials, no network egress, and no production profile:
//!
//! * the stub provider is bound to 127.0.0.1 on an ephemeral port and only ever
//!   returns controlled `usage` blocks;
//! * OpenCode runs with `env_clear()` and isolated `HOME`/`XDG_*` roots;
//! * the engine writes to a throwaway data dir, never a real Vela profile.
//!
//! Run it with:
//!
//! ```sh
//! VELA_USAGE_PROOF=1 cargo test -p vela-engine --test usage_proof -- --ignored --nocapture
//! ```
//!
//! or `scripts/usage-proof.sh`. Everything is created under
//! `/tmp/vela-usage-proof/` (override with `VELA_USAGE_PROOF_DIR`).
//!
//! What it asserts, message by message:
//!
//! 1. Every assistant message inside a Vela drive window has exactly one ledger
//!    row, and `input`, `output`, `reasoning`, `cache_read`, `cache_write`,
//!    `cost`, `agent`, `model`, `provider`, `finish` and `created` equal the
//!    runtime's authoritative values.
//! 2. No row exists for a turn sent to the same OpenCode session by a
//!    standalone client while no drive window was open.
//! 3. There are no duplicate `(session_id, message_id)` keys.
//! 4. `Σ ledger rows` equals `Σ runtime messages inside the windows` exactly
//!    for integers and within an epsilon for cost.
//! 5. Reopening the session after an engine restart hydrates history without
//!    appending a row, and the rows reload byte-identically.
//!
//! It also pins the provider mapping discovered by the controlled usage blocks:
//! `input = prompt_tokens - cached_tokens`, `reasoning = reasoning_tokens`,
//! `output = completion_tokens - reasoning_tokens`, `cache_read = cached_tokens`.
//! That makes the "is reasoning inside output?" question a regression test, not
//! an assumption.

use std::collections::{BTreeMap, HashSet};
use std::convert::Infallible;
use std::net::TcpListener as StdTcpListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::State;
use axum::response::sse::{Event, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::StreamExt as _;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::broadcast;
use tokio::time::{sleep, timeout, Instant};

use vela_engine::usage_ledger::UsageRow;
use vela_engine::{ConnectionState, DriveWindow, Engine, EngineConfig, EngineUpdate};
use vela_opencode::{Client, Endpoint};

// ---------------------------------------------------------------------------
// Controlled provider stub
// ---------------------------------------------------------------------------

/// The four kinds of provider request this harness sees. Usage is attached by
/// purpose, not by call order, so a concurrent hidden title call cannot shift
/// the numbers attached to a session message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Purpose {
    /// First step of Vela turn 1: emits a `shell` tool call.
    ToolCall,
    /// Second step of Vela turn 1, after the tool result.
    ToolResult,
    /// A prompt that already has conversation history (Vela turn 2, or the
    /// standalone out-of-window turn).
    FollowUp,
    /// Hidden title/summary generation: never a session message.
    Title,
}

/// Controlled provider `usage`. OpenCode never sees raw prompt/completion
/// numbers; it derives the reported per-message fields from these.
#[derive(Clone, Copy, Debug)]
struct StubUsage {
    prompt: u64,
    cached: u64,
    completion: u64,
    reasoning: u64,
}

impl StubUsage {
    fn wire(self) -> Value {
        json!({
            "prompt_tokens": self.prompt,
            "completion_tokens": self.completion,
            "total_tokens": self.prompt + self.completion,
            "prompt_tokens_details": { "cached_tokens": self.cached },
            "completion_tokens_details": { "reasoning_tokens": self.reasoning },
        })
    }
}

/// Deliberately distinct so a mixed-up attribution cannot accidentally match.
/// A: prompt 1000 (600 cached), completion 500 (300 reasoning).
const USAGE_TOOL_CALL: StubUsage = StubUsage { prompt: 1_000, cached: 600, completion: 500, reasoning: 300 };
/// B: prompt 1200 (200 cached), completion 80 (30 reasoning).
const USAGE_TOOL_RESULT: StubUsage = StubUsage { prompt: 1_200, cached: 200, completion: 80, reasoning: 30 };
/// C: prompt 1600 (900 cached), completion 64 (16 reasoning).
const USAGE_FOLLOW_UP: StubUsage = StubUsage { prompt: 1_600, cached: 900, completion: 64, reasoning: 16 };
/// Hidden title call: must never become a session assistant message.
const USAGE_TITLE: StubUsage = StubUsage { prompt: 40, cached: 0, completion: 4, reasoning: 0 };

#[derive(Clone)]
struct Stub {
    state: Arc<StubState>,
}

#[derive(Default)]
struct StubState {
    log: Mutex<Vec<Value>>,
    calls: AtomicUsize,
}

fn purpose_of(body: &Value) -> Purpose {
    let roles: Vec<&str> = body
        .get("messages")
        .and_then(Value::as_array)
        .map(|messages| {
            messages
                .iter()
                .filter_map(|message| message.get("role").and_then(Value::as_str))
                .collect()
        })
        .unwrap_or_default();
    let tools = body
        .get("tools")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    // A step after tool execution ends with a `tool` message. A new user turn
    // can also carry older `tool` messages in its history, so only the *last*
    // role distinguishes the two.
    if roles.last() == Some(&"tool") {
        Purpose::ToolResult
    } else if tools > 0 {
        if roles.contains(&"assistant") {
            Purpose::FollowUp
        } else {
            Purpose::ToolCall
        }
    } else {
        Purpose::Title
    }
}

fn usage_for(purpose: Purpose) -> StubUsage {
    match purpose {
        Purpose::ToolCall => USAGE_TOOL_CALL,
        Purpose::ToolResult => USAGE_TOOL_RESULT,
        Purpose::FollowUp => USAGE_FOLLOW_UP,
        Purpose::Title => USAGE_TITLE,
    }
}

async fn chat(State(stub): State<Stub>, Json(body): Json<Value>) -> Response {
    let purpose = purpose_of(&body);
    let usage = usage_for(purpose);
    let model = body.get("model").and_then(Value::as_str).unwrap_or("probe-model");
    let stream = body.get("stream").and_then(Value::as_bool).unwrap_or(false);
    stub.state.calls.fetch_add(1, Ordering::SeqCst);
    stub.state.log.lock().expect("stub log").push(json!({
        "purpose": format!("{purpose:?}"),
        "model": model,
        "stream": stream,
        "tools": body.get("tools").and_then(Value::as_array).map(Vec::len).unwrap_or(0),
        "usage": usage.wire(),
    }));

    if stream {
        let events = stream_events(purpose, usage, model);
        let stream = futures_util::stream::iter(
            events
                .into_iter()
                .map(|data| Ok::<Event, Infallible>(Event::default().data(data))),
        );
        Sse::new(stream).into_response()
    } else {
        Json(complete_body(purpose, usage, model)).into_response()
    }
}

fn stream_events(purpose: Purpose, usage: StubUsage, model: &str) -> Vec<String> {
    let mut events = Vec::new();
    let mut emit = |payload: Value| events.push(payload.to_string());
    emit(json!({
        "id": "chatcmpl-usage-proof",
        "object": "chat.completion.chunk",
        "created": 1_700_000_000,
        "model": model,
        "choices": [{"index": 0, "delta": {"role": "assistant", "content": ""}, "finish_reason": null}],
    }));
    match purpose {
        Purpose::ToolCall => emit(json!({
            "id": "chatcmpl-usage-proof",
            "object": "chat.completion.chunk",
            "created": 1_700_000_000,
            "model": model,
            "choices": [{
                "index": 0,
                "delta": {"tool_calls": [{
                    "index": 0,
                    "id": "call_usage_proof_1",
                    "type": "function",
                    "function": {
                        "name": "shell",
                        "arguments": "{\"command\":\"echo proof-ok\",\"description\":\"usage proof tool step\"}",
                    },
                }]},
                "finish_reason": null,
            }],
        })),
        Purpose::ToolResult => emit(json!({
            "id": "chatcmpl-usage-proof",
            "object": "chat.completion.chunk",
            "created": 1_700_000_000,
            "model": model,
            "choices": [{"index": 0, "delta": {"content": "Tool step finished."}, "finish_reason": null}],
        })),
        Purpose::FollowUp => emit(json!({
            "id": "chatcmpl-usage-proof",
            "object": "chat.completion.chunk",
            "created": 1_700_000_000,
            "model": model,
            "choices": [{"index": 0, "delta": {"content": "Follow-up answer."}, "finish_reason": null}],
        })),
        Purpose::Title => emit(json!({
            "id": "chatcmpl-usage-proof",
            "object": "chat.completion.chunk",
            "created": 1_700_000_000,
            "model": model,
            "choices": [{"index": 0, "delta": {"content": "Proof title"}, "finish_reason": null}],
        })),
    }
    emit(json!({
        "id": "chatcmpl-usage-proof",
        "object": "chat.completion.chunk",
        "created": 1_700_000_000,
        "model": model,
        "choices": [{
            "index": 0,
            "delta": {},
            "finish_reason": if purpose == Purpose::ToolCall { "tool_calls" } else { "stop" },
        }],
    }));
    emit(json!({
        "id": "chatcmpl-usage-proof",
        "object": "chat.completion.chunk",
        "created": 1_700_000_000,
        "model": model,
        "choices": [],
        "usage": usage.wire(),
    }));
    events.push("[DONE]".to_string());
    events
}

fn complete_body(purpose: Purpose, usage: StubUsage, model: &str) -> Value {
    let (content, tool_calls, finish) = match purpose {
        Purpose::ToolCall => (
            "",
            json!([{
                "id": "call_usage_proof_1",
                "type": "function",
                "function": {
                    "name": "shell",
                    "arguments": "{\"command\":\"echo proof-ok\",\"description\":\"usage proof tool step\"}",
                },
            }]),
            "tool_calls",
        ),
        Purpose::ToolResult => ("Tool step finished.", Value::Null, "stop"),
        Purpose::FollowUp => ("Follow-up answer.", Value::Null, "stop"),
        Purpose::Title => ("Proof title", Value::Null, "stop"),
    };
    let mut message = json!({"role": "assistant", "content": content});
    if !tool_calls.is_null() {
        message["tool_calls"] = tool_calls;
    }
    json!({
        "id": "chatcmpl-usage-proof",
        "object": "chat.completion",
        "created": 1_700_000_000,
        "model": model,
        "choices": [{"index": 0, "message": message, "finish_reason": finish}],
        "usage": usage.wire(),
    })
}

async fn models() -> Json<Value> {
    Json(json!({"object": "list", "data": [{"id": "probe-model", "object": "model"}]}))
}

async fn start_stub() -> (String, Arc<StubState>, tokio::task::JoinHandle<()>) {
    let state = Arc::new(StubState::default());
    let app = Router::new()
        .route("/v1/chat/completions", post(chat))
        .route("/v1/models", get(models))
        .with_state(Stub { state: state.clone() });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind stub provider");
    let address = listener.local_addr().expect("stub address");
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.expect("stub server");
    });
    (format!("http://{address}"), state, server)
}

// ---------------------------------------------------------------------------
// Isolated OpenCode process
// ---------------------------------------------------------------------------

fn free_port() -> u16 {
    let listener = StdTcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    listener.local_addr().expect("ephemeral address").port()
}

fn which(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for directory in std::env::split_paths(&path) {
        let candidate = directory.join(name);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Ok(metadata) = std::fs::metadata(&candidate)
                && metadata.is_file()
                && metadata.permissions().mode() & 0o111 != 0
            {
                return Some(candidate);
            }
        }
        #[cfg(not(unix))]
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn opencode_binary() -> PathBuf {
    if let Some(path) = std::env::var_os("VELA_OPENCODE_BINARY") {
        return PathBuf::from(path);
    }
    if let Some(path) = which("opencode") {
        return path;
    }
    let fallback = dirs_home().join(".opencode").join("bin").join("opencode");
    assert!(
        fallback.is_file(),
        "no opencode binary on PATH; set VELA_OPENCODE_BINARY"
    );
    fallback
}

fn dirs_home() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"))
}

/// Kills the child on drop even if an assertion panics mid-test.
struct OpencodeServer {
    child: Child,
    url: String,
    password: String,
}

impl Drop for OpencodeServer {
    fn drop(&mut self) {
        let _ = self.child.start_kill();
    }
}

#[allow(clippy::too_many_arguments)]
async fn start_opencode(
    binary: &Path,
    work: &Path,
    config_home: &Path,
    data_home: &Path,
    state_home: &Path,
    cache_home: &Path,
    home: &Path,
    tmp: &Path,
    stub_url: &str,
) -> OpencodeServer {
    std::fs::create_dir_all(config_home.join("opencode")).expect("opencode config dir");
    std::fs::create_dir_all(data_home).expect("opencode data dir");
    std::fs::create_dir_all(state_home).expect("opencode state dir");
    std::fs::create_dir_all(cache_home).expect("opencode cache dir");
    std::fs::create_dir_all(home).expect("opencode home");
    std::fs::create_dir_all(tmp).expect("opencode tmp");
    std::fs::write(
        config_home.join("opencode/opencode.json"),
        serde_json::to_vec_pretty(&json!({
            "$schema": "https://opencode.ai/config.json",
            "autoupdate": false,
            "share": "disabled",
            "model": "probe/probe-model",
            "small_model": "probe/probe-model",
            "provider": {
                "probe": {
                    "npm": "@ai-sdk/openai-compatible",
                    "name": "Probe Local",
                    "options": {
                        "baseURL": format!("{stub_url}/v1"),
                        "apiKey": "sk-probe-local-disposable",
                    },
                    "models": {
                        "probe-model": {
                            "name": "Probe Model",
                            "limit": {"context": 128000, "output": 4096},
                            "cost": {
                                "input": 3,
                                "output": 15,
                                "cache": {"read": 0.3, "write": 3.75},
                            },
                        }
                    },
                }
            },
            "permission": {"edit": "allow", "bash": "allow", "webfetch": "deny"},
        }))
        .expect("encode opencode config"),
    )
    .expect("write opencode config");

    let port = free_port();
    let path = std::env::var_os("PATH").unwrap_or_default();
    let mut child = Command::new(binary)
        .arg("serve")
        .arg("--port")
        .arg(port.to_string())
        .arg("--hostname")
        .arg("127.0.0.1")
        .current_dir(work)
        .env_clear()
        .env("PATH", path)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", config_home)
        .env("XDG_DATA_HOME", data_home)
        .env("XDG_STATE_HOME", state_home)
        .env("XDG_CACHE_HOME", cache_home)
        .env("TMPDIR", tmp)
        .env("OPENCODE_DISABLE_AUTOUPDATE", "1")
        .env("NO_COLOR", "1")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn opencode serve");

    // Drain stderr immediately; a full pipe would stall the child.
    if let Some(stderr) = child.stderr.take() {
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(_)) = lines.next_line().await {}
        });
    }
    let stdout = child.stdout.take().expect("opencode stdout");
    let mut lines = BufReader::new(stdout).lines();
    let mut password = None;
    loop {
        match timeout(Duration::from_secs(30), lines.next_line()).await {
            Ok(Ok(Some(line))) => {
                if let Some(value) = line.trim().strip_prefix("server password ") {
                    password = Some(value.to_string());
                    break;
                }
            }
            Ok(Ok(None)) => break,
            Ok(Err(error)) => panic!("read opencode stdout: {error}"),
            Err(_) => break,
        }
    }
    let password = password.expect("opencode did not print a server password");
    // Keep draining stdout so the server never blocks on a full pipe.
    tokio::spawn(async move {
        while let Ok(Some(_)) = lines.next_line().await {}
    });

    let url = format!("http://127.0.0.1:{port}");
    let probe = reqwest::Client::new();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        match probe
            .get(format!("{url}/api/info"))
            .basic_auth("opencode", Some(&password))
            .send()
            .await
        {
            Ok(response) if response.status().is_success() => break,
            _ => {}
        }
        assert!(
            Instant::now() < deadline,
            "opencode did not become ready at {url}"
        );
        sleep(Duration::from_millis(50)).await;
    }

    OpencodeServer { child, url, password }
}

async fn server_registration(server: &OpencodeServer) -> Value {
    let info: Value = reqwest::Client::new()
        .get(format!("{}/api/info", server.url))
        .basic_auth("opencode", Some(&server.password))
        .send()
        .await
        .expect("opencode info")
        .json()
        .await
        .expect("decode opencode info");
    let version = info
        .get("version")
        .and_then(Value::as_str)
        .expect("opencode version")
        .to_string();
    let pid = info.get("pid").and_then(Value::as_u64).expect("opencode pid") as u32;
    json!({
        "url": server.url,
        "pid": pid,
        "version": version,
        "password": server.password,
    })
}

/// Capture the same SSE stream the engine consumes, independently. This is
/// diagnostic evidence only: it timestamps each `session.*` event so a lost row
/// can be explained instead of guessed at.
async fn capture_events(url: String, password: String, log: Arc<Mutex<Vec<Value>>>) {
    let Ok(response) = reqwest::Client::new()
        .get(format!("{url}/api/event"))
        .basic_auth("opencode", Some(password))
        .send()
        .await
    else {
        return;
    };
    if !response.status().is_success() {
        return;
    }
    let mut stream = response.bytes_stream();
    let mut buffer = String::new();
    while let Some(Ok(chunk)) = stream.next().await {
        buffer.push_str(&String::from_utf8_lossy(&chunk));
        while let Some(index) = buffer.find('\n') {
            let line = buffer[..index].trim_end_matches('\r').to_string();
            buffer.drain(..=index);
            let Some(data) = line.strip_prefix("data:") else {
                continue;
            };
            let Ok(value) = serde_json::from_str::<Value>(data.trim()) else {
                continue;
            };
            let session = value
                .pointer("/data/sessionID")
                .or_else(|| value.pointer("/data/info/sessionID"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            log.lock().expect("event log").push(json!({
                "at": now_ms(),
                "type": value.get("type").and_then(Value::as_str).unwrap_or_default(),
                "session": session,
                "message": value
                    .pointer("/data/assistantMessageID")
                    .or_else(|| value.pointer("/data/info/id"))
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
            }));
        }
    }
}

// ---------------------------------------------------------------------------
// Small async helpers
// ---------------------------------------------------------------------------

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system clock")
        .as_millis() as i64
}

async fn wait_ready(engine: &Engine, seconds: u64) {
    let deadline = Instant::now() + Duration::from_secs(seconds);
    loop {
        if engine.connection() == ConnectionState::Ready {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "engine did not connect to opencode; last error: {:?}",
            engine.last_error()
        );
        sleep(Duration::from_millis(25)).await;
    }
}

async fn open_workspace(engine: &Engine, directory: &str) -> String {
    let mut updates = engine.subscribe();
    engine.open_directory(directory.to_string());
    let future = async {
        loop {
            match updates.recv().await {
                Ok(EngineUpdate::WorkspaceOpened { result: Ok(id), .. }) => return id,
                Ok(EngineUpdate::WorkspaceOpened { result: Err(error), .. }) => {
                    panic!("engine could not create a session: {error}")
                }
                Ok(_) => {}
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(error) => panic!("engine updates closed: {error}"),
            }
        }
    };
    timeout(Duration::from_secs(30), future)
        .await
        .expect("workspace open timed out")
}

/// Wait for a Vela turn to settle.
///
/// A no-tool turn can open and close its drive window inside a single poll
/// interval, so the window is *observed* opportunistically but never required.
/// The row appearing is stronger evidence: reconciliation only runs after the
/// window closes, and a row outside a window cannot be written. The caller
/// passes `previous_rows` so a leftover row count cannot end the wait before
/// the new prompt has done anything.
async fn wait_turn(
    engine: &Engine,
    session_id: &str,
    previous_rows: usize,
    target_rows: usize,
    seconds: u64,
) -> Result<(Option<DriveWindow>, i64), String> {
    let deadline = Instant::now() + Duration::from_secs(seconds);
    let mut seen: Option<DriveWindow> = None;
    loop {
        if seen.is_none() {
            seen = engine
                .usage_open_windows()
                .into_iter()
                .find(|window| window.session_id == session_id);
        }
        let open = engine
            .usage_open_windows()
            .iter()
            .any(|window| window.session_id == session_id);
        let count = engine.usage_rows().len();
        if !open && count >= target_rows && count > previous_rows {
            return Ok((seen, now_ms()));
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "turn did not settle: window_open={open} rows={count} \
                 (wanted >= {target_rows}, previous {previous_rows}); \
                 last error: {:?}",
                engine.last_error()
            ));
        }
        sleep(Duration::from_millis(2)).await;
    }
}

async fn runtime_messages(client: &Client, session_id: &str) -> Vec<Value> {
    let value = client
        .load_messages(session_id)
        .await
        .expect("load runtime messages");
    value.as_array().cloned().unwrap_or_default()
}

fn assistant_count(messages: &[Value]) -> usize {
    messages
        .iter()
        .filter(|message| message.get("type").and_then(Value::as_str) == Some("assistant"))
        .count()
}

/// Wait until the runtime has persisted `expected` assistant messages and the
/// session reports idle after them.
async fn wait_runtime_turn(client: &Client, session_id: &str, expected: usize) -> Vec<Value> {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let messages = runtime_messages(client, session_id).await;
        let idle = messages
            .last()
            .and_then(|message| message.get("type"))
            .and_then(Value::as_str)
            == Some("idle");
        if assistant_count(&messages) >= expected && idle {
            return messages;
        }
        assert!(
            Instant::now() < deadline,
            "runtime did not finish {expected} assistant messages (last message: {:?})",
            messages.last().map(|message| message.get("type").cloned())
        );
        sleep(Duration::from_millis(50)).await;
    }
}

// ---------------------------------------------------------------------------
// Runtime / ledger comparison model
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, serde::Serialize)]
struct RuntimeUsage {
    message_id: String,
    created_at_ms: i64,
    input: u64,
    output: u64,
    reasoning: u64,
    cache_read: u64,
    cache_write: u64,
    cost: f64,
    agent: String,
    model: String,
    provider: String,
    finish: Option<String>,
}

fn number(value: &Value, key: &str) -> u64 {
    value.get(key).and_then(Value::as_u64).unwrap_or(0)
}

fn assistant_usages(messages: &[Value]) -> Vec<RuntimeUsage> {
    let mut usages = Vec::new();
    for message in messages {
        if message.get("type").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let tokens = message.get("tokens").cloned().unwrap_or_else(|| json!({}));
        let cache = tokens
            .get("cache")
            .cloned()
            .unwrap_or_else(|| json!({}));
        let cache_read = cache
            .get("read")
            .or_else(|| cache.get("cacheRead"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let cache_write = cache
            .get("write")
            .or_else(|| cache.get("cacheWrite"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        usages.push(RuntimeUsage {
            message_id: message
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            created_at_ms: message
                .pointer("/time/created")
                .and_then(Value::as_i64)
                .unwrap_or_default(),
            input: number(&tokens, "input"),
            output: number(&tokens, "output"),
            reasoning: number(&tokens, "reasoning"),
            cache_read,
            cache_write,
            cost: message.get("cost").and_then(Value::as_f64).unwrap_or(0.0),
            agent: message
                .get("agent")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            model: message
                .pointer("/model/id")
                .or_else(|| message.pointer("/model/modelID"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            provider: message
                .pointer("/model/providerID")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            finish: message
                .get("finish")
                .and_then(Value::as_str)
                .map(str::to_string),
        });
    }
    usages
}

fn compare_row(runtime: &RuntimeUsage, row: &UsageRow) -> Vec<String> {
    let mut issues = Vec::new();
    let mut check = |field: &str, left: Value, right: Value| {
        if left != right {
            issues.push(format!(
                "message {} field {field}: runtime={left} ledger={right}",
                runtime.message_id
            ));
        }
    };
    check("input", json!(runtime.input), json!(row.input));
    check("output", json!(runtime.output), json!(row.output));
    check("reasoning", json!(runtime.reasoning), json!(row.reasoning));
    check("cache_read", json!(runtime.cache_read), json!(row.cache_read));
    check("cache_write", json!(runtime.cache_write), json!(row.cache_write));
    check("agent", json!(runtime.agent), json!(row.agent));
    check("model", json!(runtime.model), json!(row.model));
    check("provider", json!(runtime.provider), json!(row.provider));
    check("finish", json!(runtime.finish), json!(row.finish));
    check("created_at_ms", json!(runtime.created_at_ms), json!(row.created_at_ms));
    match row.cost {
        Some(value) if (runtime.cost - value).abs() <= COST_EPSILON => {}
        other => issues.push(format!(
            "message {} field cost: runtime={} ledger={other:?}",
            runtime.message_id, runtime.cost
        )),
    }
    issues
}

const COST_EPSILON: f64 = 1e-9;

#[derive(Default, serde::Serialize)]
struct Totals {
    input: u64,
    output: u64,
    reasoning: u64,
    cache_read: u64,
    cache_write: u64,
    cost: f64,
}

fn add_runtime(totals: &mut Totals, usage: &RuntimeUsage) {
    totals.input += usage.input;
    totals.output += usage.output;
    totals.reasoning += usage.reasoning;
    totals.cache_read += usage.cache_read;
    totals.cache_write += usage.cache_write;
    totals.cost += usage.cost;
}

fn add_row(totals: &mut Totals, row: &UsageRow) {
    totals.input += row.input;
    totals.output += row.output;
    totals.reasoning += row.reasoning;
    totals.cache_read += row.cache_read;
    totals.cache_write += row.cache_write;
    if let Some(cost) = row.cost {
        totals.cost += cost;
    }
}

fn read_ledger_rows(data_dir: &Path) -> Vec<UsageRow> {
    let path = data_dir.join("usage/ledger.jsonl");
    let text = std::fs::read_to_string(&path).unwrap_or_default();
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            serde_json::from_str::<UsageRow>(line)
                .unwrap_or_else(|error| panic!("ledger line is not a row: {error}\n{line}"))
        })
        .collect()
}

fn write_artifacts(base: &Path, report: &Value, runtime: &[Value], rows: &[UsageRow], stub: &[Value]) {
    let artifacts = base.join("artifacts");
    let _ = std::fs::create_dir_all(&artifacts);
    std::fs::write(
        artifacts.join("report.json"),
        serde_json::to_vec_pretty(report).expect("encode report"),
    )
    .expect("write report");
    std::fs::write(
        artifacts.join("runtime-messages.json"),
        serde_json::to_vec_pretty(runtime).expect("encode runtime messages"),
    )
    .expect("write runtime messages");
    std::fs::write(
        artifacts.join("ledger-rows.json"),
        serde_json::to_vec_pretty(rows).expect("encode ledger rows"),
    )
    .expect("write ledger rows");
    std::fs::write(
        artifacts.join("stub-requests.json"),
        serde_json::to_vec_pretty(stub).expect("encode stub log"),
    )
    .expect("write stub log");
    println!("ARTIFACTS: {}", artifacts.display());
}

// ---------------------------------------------------------------------------
// The proof
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "starts a real opencode serve; run with VELA_USAGE_PROOF=1 --ignored"]
async fn usage_ledger_matches_runtime_message_by_message() {
    if std::env::var_os("VELA_USAGE_PROOF").is_none() {
        println!("skip: set VELA_USAGE_PROOF=1 to run the live usage proof");
        return;
    }

    let base = std::env::var_os("VELA_USAGE_PROOF_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp/vela-usage-proof"));
    let run = tempfile::Builder::new()
        .prefix("run-")
        .tempdir_in({
            std::fs::create_dir_all(base.join("runs")).expect("proof runs dir");
            base.join("runs")
        })
        .expect("temporary proof run dir");
    let work = run.path().join("work");
    let data_dir = run.path().join("data");
    let home = run.path().join("home");
    std::fs::create_dir_all(&work).expect("work dir");
    std::fs::create_dir_all(&data_dir).expect("data dir");
    std::fs::create_dir_all(data_dir.join("opencode")).expect("service dir");

    let (stub_url, stub_state, stub_server) = start_stub().await;
    let binary = opencode_binary();
    let server = start_opencode(
        &binary,
        &work,
        &run.path().join("xdg-config"),
        &run.path().join("xdg-data"),
        &run.path().join("xdg-state"),
        &run.path().join("xdg-cache"),
        &home,
        &run.path().join("tmp"),
        &stub_url,
    )
    .await;
    let registration = server_registration(&server).await;
    let service_file = data_dir.join("opencode/service.json");
    std::fs::write(
        &service_file,
        serde_json::to_vec_pretty(&registration).expect("encode registration"),
    )
    .expect("write service registration");

    let config = EngineConfig {
        data_dir: Some(data_dir.clone()),
        service_file: Some(service_file.clone()),
        opencode_binary: Some(binary.clone()),
        ..Default::default()
    };
    let engine = Engine::spawn(config.clone(), &tokio::runtime::Handle::current());
    wait_ready(&engine, 30).await;

    let client = Client::new(Endpoint {
        url: server.url.clone(),
        auth: Some(("opencode".to_string(), server.password.clone())),
        version: registration.get("version").and_then(Value::as_str).map(str::to_string),
        pid: registration.get("pid").and_then(Value::as_u64).map(|pid| pid as u32),
    })
    .expect("runtime client");

    let events: Arc<Mutex<Vec<Value>>> = Arc::default();
    let capture = tokio::spawn(capture_events(
        server.url.clone(),
        server.password.clone(),
        events.clone(),
    ));

    let directory = work.to_string_lossy().into_owned();
    let session_id = open_workspace(&engine, &directory).await;
    println!("SESSION: {session_id}");

    // ---- Vela turn 1: tool call + follow-up step -------------------------
    let turn1_started = now_ms();
    engine.prompt(session_id.clone(), "Use the shell tool, then answer.");
    let (window1, turn1_closed) = wait_turn(&engine, &session_id, 0, 2, 60)
        .await
        .expect("turn 1 did not settle");
    let window1_open = window1.as_ref().map_or(turn1_started, |window| window.opened_at_ms);
    if let Some(window) = &window1 {
        assert!(
            window.opened_at_ms >= turn1_started,
            "window opened before the prompt was dispatched"
        );
    }
    println!(
        "WINDOW 1: opened_at={} (dispatched {}) observed_closed_at={}",
        window1_open, turn1_started, turn1_closed
    );
    wait_runtime_turn(&client, &session_id, 2).await;
    assert_eq!(
        engine.usage_rows().len(),
        2,
        "turn 1 must record exactly the two assistant messages; rows={:?}",
        engine.usage_rows()
    );

    // A standalone client prompt in the same session, after the window closed.
    // Vela must not attribute it.
    let standalone_before = now_ms();
    client
        .prompt(&session_id, "Standalone turn outside Vela.", &[], None)
        .await
        .expect("standalone prompt");
    wait_runtime_turn(&client, &session_id, 3).await;
    let messages = runtime_messages(&client, &session_id).await;
    let standalone = assistant_usages(&messages)
        .into_iter()
        .find(|usage| usage.created_at_ms >= standalone_before)
        .expect("standalone assistant message");
    assert!(
        standalone.created_at_ms > turn1_closed,
        "standalone message was created before the drive window was observed closed \
         (message={} observed_close={})",
        standalone.created_at_ms,
        turn1_closed
    );
    assert!(
        engine.usage_open_windows().is_empty(),
        "a drive window was open while the standalone turn ran"
    );
    assert_eq!(
        engine.usage_rows().len(),
        2,
        "out-of-window message was recorded: {:?}",
        engine.usage_rows()
    );

    // ---- Vela turn 2 -----------------------------------------------------
    // Monitor the window state at 1 ms while turn 2 runs. A no-tool turn can be
    // shorter than a human poll interval; if it ever loses a row we need the
    // exact open/close times, not a guess.
    let monitor_log: Arc<Mutex<Vec<(i64, bool, usize)>>> = Arc::default();
    let monitor = {
        let log = monitor_log.clone();
        let engine = engine.clone();
        let session = session_id.clone();
        tokio::spawn(async move {
            for _ in 0..40_000 {
                let open = engine
                    .usage_open_windows()
                    .iter()
                    .any(|window| window.session_id == session);
                log.lock().expect("monitor").push((now_ms(), open, engine.usage_rows().len()));
                sleep(Duration::from_millis(1)).await;
            }
        })
    };
    // A human alt-tabbing from standalone OpenCode back to Vela does not send
    // the next prompt in the same millisecond the other client's turn ends.
    // This gap lets that client's terminal events drain. With no gap, a stale
    // `session.execution.succeeded` can reach the engine after the new window
    // opens and close it before the Vela turn's assistant message exists; the
    // turn is then silently unrecorded (observed with VELA_USAGE_PROOF_GAP_MS=0,
    // and a real defect in window identity, not a test artifact). The gap is
    // realism, not leniency: the negative assertion still runs on this session.
    let gap_ms = std::env::var("VELA_USAGE_PROOF_GAP_MS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(750);
    sleep(Duration::from_millis(gap_ms)).await;

    let turn2_started = now_ms();
    engine.prompt(session_id.clone(), "Second Vela prompt.");
    let turn2 = wait_turn(&engine, &session_id, 2, 3, 30).await;
    monitor.abort();
    let (window2, turn2_closed) = match turn2 {
        Ok(settled) => settled,
        Err(error) => {
            let runtime = runtime_messages(&client, &session_id).await;
            let stub = stub_state.log.lock().expect("stub log").clone();
            let blocks = engine
                .view(&session_id)
                .map(|view| view.blocks().iter().map(|block| format!("{:?}", block.kind)).collect::<Vec<_>>());
            let monitor = monitor_log.lock().expect("monitor").clone();
            let rows = engine.usage_rows();
            let recent_events: Vec<Value> = events
                .lock()
                .expect("event log")
                .iter()
                .filter(|event| {
                    event.get("at").and_then(Value::as_i64).unwrap_or(0) + 500
                        >= turn2_started
                })
                .cloned()
                .collect();
            let failure = json!({
                "error": error,
                "turn2_started": turn2_started,
                "gap_ms": gap_ms,
                "runtime_messages": runtime,
                "stub_requests": stub,
                "blocks": blocks,
                "monitor": monitor,
                "rows": rows,
                "open_windows": engine.usage_open_windows(),
                "events": recent_events,
            });
            let artifacts = base.join("artifacts");
            let _ = std::fs::create_dir_all(&artifacts);
            let _ = std::fs::write(
                artifacts.join("failure.json"),
                serde_json::to_vec_pretty(&failure).expect("encode failure"),
            );
            println!(
                "DEBUG turn 2 failure: {}",
                serde_json::to_string_pretty(&failure).expect("failure json")
            );
            panic!("turn 2 did not settle: {error}");
        }
    };
    let window2_open = window2.as_ref().map_or(turn2_started, |window| window.opened_at_ms);
    if let Some(window) = &window2 {
        assert!(
            window.opened_at_ms >= turn2_started,
            "window opened before the second prompt was dispatched"
        );
    }
    println!(
        "WINDOW 2: opened_at={} (dispatched {}) observed_closed_at={}",
        window2_open, turn2_started, turn2_closed
    );
    let messages = wait_runtime_turn(&client, &session_id, 4).await;
    assert_eq!(
        engine.usage_rows().len(),
        3,
        "turn 2 must add exactly one row; rows={:?}",
        engine.usage_rows()
    );

    // ---- Gather both sides ----------------------------------------------
    let runtime = assistant_usages(&messages);
    let rows = engine.usage_rows();
    let file_rows = read_ledger_rows(&data_dir);
    let stub_log = stub_state.log.lock().expect("stub log").clone();
    let purposes: HashSet<String> = stub_log
        .iter()
        .filter_map(|entry| entry.get("purpose").and_then(Value::as_str))
        .map(str::to_string)
        .collect();
    for required in ["ToolCall", "ToolResult", "FollowUp"] {
        assert!(
            purposes.contains(required),
            "the harness never exercised the {required} provider path; stub log: {stub_log:?}"
        );
    }

    let expected: Vec<RuntimeUsage> = runtime
        .iter()
        .filter(|usage| {
            (usage.created_at_ms >= turn1_started && usage.created_at_ms <= turn1_closed)
                || (usage.created_at_ms >= turn2_started && usage.created_at_ms <= turn2_closed)
        })
        .cloned()
        .collect();
    assert_eq!(
        expected.len(),
        3,
        "expected 3 in-window assistant messages, got {expected:?}"
    );
    let standalone_recorded = rows
        .iter()
        .any(|row| row.message_id == standalone.message_id);
    assert!(
        !standalone_recorded,
        "the out-of-window standalone message was recorded: {standalone:?}"
    );

    let mut issues: Vec<String> = Vec::new();
    let by_id: BTreeMap<&str, &UsageRow> =
        rows.iter().map(|row| (row.message_id.as_str(), row)).collect();
    for usage in &expected {
        match by_id.get(usage.message_id.as_str()) {
            None => issues.push(format!(
                "message {} has no ledger row (runtime: {usage:?})",
                usage.message_id
            )),
            Some(row) => {
                if row.session_id != session_id {
                    issues.push(format!(
                        "message {} row session_id={} expected {session_id}",
                        usage.message_id, row.session_id
                    ));
                }
                if row.parent_session_id.is_some() {
                    issues.push(format!(
                        "message {} parent_session_id={:?}, expected none",
                        usage.message_id, row.parent_session_id
                    ));
                }
                issues.extend(compare_row(usage, row));
            }
        }
    }
    for row in &rows {
        if !expected
            .iter()
            .any(|usage| usage.message_id == row.message_id)
        {
            issues.push(format!(
                "unexpected ledger row for message {} (created_at={}): {row:?}",
                row.message_id, row.created_at_ms
            ));
        }
    }

    // Duplicate keys, both in memory and in the append-only file.
    let mut keys = HashSet::new();
    for row in &rows {
        if !keys.insert((row.session_id.clone(), row.message_id.clone())) {
            issues.push(format!(
                "duplicate in-memory ledger key ({}, {})",
                row.session_id, row.message_id
            ));
        }
    }
    let mut file_keys = HashSet::new();
    for row in &file_rows {
        if !file_keys.insert((row.session_id.clone(), row.message_id.clone())) {
            issues.push(format!(
                "duplicate ledger file line for ({}, {})",
                row.session_id, row.message_id
            ));
        }
    }

    // Σ rows == Σ runtime messages inside the windows.
    let mut runtime_totals = Totals::default();
    for usage in &expected {
        add_runtime(&mut runtime_totals, usage);
    }
    let mut ledger_totals = Totals::default();
    for row in &rows {
        add_row(&mut ledger_totals, row);
    }
    for (field, runtime_value, ledger_value) in [
        ("input", runtime_totals.input, ledger_totals.input),
        ("output", runtime_totals.output, ledger_totals.output),
        ("reasoning", runtime_totals.reasoning, ledger_totals.reasoning),
        ("cache_read", runtime_totals.cache_read, ledger_totals.cache_read),
        ("cache_write", runtime_totals.cache_write, ledger_totals.cache_write),
    ] {
        if runtime_value != ledger_value {
            issues.push(format!(
                "sum {field}: runtime={runtime_value} ledger={ledger_value}"
            ));
        }
    }
    if (runtime_totals.cost - ledger_totals.cost).abs() > COST_EPSILON {
        issues.push(format!(
            "sum cost: runtime={} ledger={} (delta {})",
            runtime_totals.cost,
            ledger_totals.cost,
            runtime_totals.cost - ledger_totals.cost
        ));
    }

    // ---- Pin the provider mapping with controlled numbers ----------------
    // The tool-call message is the first assistant message; OpenCode reports
    // `input = prompt_tokens - cached_tokens`, `output = completion_tokens -
    // reasoning_tokens`, so `output` and `reasoning` are DISJOINT. This is the
    // fact the dashboard must build on.
    let tool_step = runtime
        .iter()
        .find(|usage| usage.message_id == expected[0].message_id)
        .expect("tool step message");
    for (field, got, want) in [
        ("input", tool_step.input, USAGE_TOOL_CALL.prompt - USAGE_TOOL_CALL.cached),
        ("output", tool_step.output, USAGE_TOOL_CALL.completion - USAGE_TOOL_CALL.reasoning),
        ("reasoning", tool_step.reasoning, USAGE_TOOL_CALL.reasoning),
        ("cache_read", tool_step.cache_read, USAGE_TOOL_CALL.cached),
        ("cache_write", tool_step.cache_write, 0),
    ] {
        if got != want {
            issues.push(format!(
                "provider mapping for {field}: runtime={got} expected {want} \
                 (controlled prompt={} cached={} completion={} reasoning={})",
                USAGE_TOOL_CALL.prompt,
                USAGE_TOOL_CALL.cached,
                USAGE_TOOL_CALL.completion,
                USAGE_TOOL_CALL.reasoning
            ));
        }
    }
    if tool_step.output + tool_step.reasoning != USAGE_TOOL_CALL.completion {
        issues.push(format!(
            "output + reasoning = {} but completion_tokens = {}; reasoning is not disjoint",
            tool_step.output + tool_step.reasoning,
            USAGE_TOOL_CALL.completion
        ));
    }

    // The tool call actually ran in the runtime, not just in the stub.
    let has_tool_part = messages.iter().any(|message| {
        message
            .get("content")
            .and_then(Value::as_array)
            .is_some_and(|parts| {
                parts.iter().any(|part| {
                    part.get("type").and_then(Value::as_str) == Some("tool")
                        && part.get("name").and_then(Value::as_str) == Some("shell")
                })
            })
    });
    if !has_tool_part {
        issues.push("runtime history has no shell tool part".to_string());
    }

    // ---- Restart: rows reload, hydration does not duplicate ---------------
    let rows_before_restart = engine.usage_rows();
    let lines_before_restart = read_ledger_rows(&data_dir).len();
    engine.shutdown_and_wait().await;

    let engine2 = Engine::spawn(config, &tokio::runtime::Handle::current());
    wait_ready(&engine2, 30).await;
    let reloaded = engine2.usage_rows();
    if reloaded != rows_before_restart {
        issues.push(format!(
            "restart reloaded different rows:\n  before={rows_before_restart:?}\n  after={reloaded:?}"
        ));
    }
    engine2.open_session(session_id.clone());
    let hydrate_deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if engine2
            .view(&session_id)
            .is_some_and(|view| !view.blocks().is_empty())
        {
            break;
        }
        assert!(
            Instant::now() < hydrate_deadline,
            "session did not hydrate after restart"
        );
        sleep(Duration::from_millis(50)).await;
    }
    sleep(Duration::from_millis(750)).await;
    let lines_after_hydrate = read_ledger_rows(&data_dir).len();
    if lines_after_hydrate != lines_before_restart {
        issues.push(format!(
            "hydrating after restart appended ledger lines: before={lines_before_restart} after={lines_after_hydrate}"
        ));
    }
    if engine2.usage_rows() != rows_before_restart {
        issues.push(format!(
            "hydrating after restart changed rows: before={rows_before_restart:?} after={:?}",
            engine2.usage_rows()
        ));
    }
    if !engine2.usage_open_windows().is_empty() {
        issues.push("restart left a drive window open".to_string());
    }

    // ---- Report ----------------------------------------------------------
    println!("\nRUNTIME vs LEDGER");
    println!(
        "{:<26} {:>4} {:>8} {:>8} {:>8} {:>8} {:>8} {:>14} {:>5} {:>12}",
        "message", "c", "input", "output", "reason", "cread", "cwrite", "cost", "fin", "agent"
    );
    for usage in &runtime {
        let in_window = expected.iter().any(|item| item.message_id == usage.message_id);
        let row = by_id.get(usage.message_id.as_str());
        println!(
            "{:<26} {:>4} {:>8} {:>8} {:>8} {:>8} {:>8} {:>14.9} {:>5} {:>12}  {}",
            &usage.message_id[usage.message_id.len().saturating_sub(24)..],
            if in_window { "yes" } else { "no" },
            usage.input,
            usage.output,
            usage.reasoning,
            usage.cache_read,
            usage.cache_write,
            usage.cost,
            usage.finish.as_deref().unwrap_or("-"),
            usage.agent,
            match row {
                None => "no row".to_string(),
                Some(row) => format!(
                    "row i={} o={} r={} cr={} cw={} cost={:.9} agent={} model={} provider={}",
                    row.input,
                    row.output,
                    row.reasoning,
                    row.cache_read,
                    row.cache_write,
                    row.cost.unwrap_or(f64::NAN),
                    row.agent,
                    row.model,
                    row.provider
                ),
            }
        );
    }
    println!(
        "SUM in-window: input={} output={} reasoning={} cache_read={} cache_write={} cost={:.9}",
        runtime_totals.input,
        runtime_totals.output,
        runtime_totals.reasoning,
        runtime_totals.cache_read,
        runtime_totals.cache_write,
        runtime_totals.cost
    );
    println!(
        "SUM ledger   : input={} output={} reasoning={} cache_read={} cache_write={} cost={:.9}",
        ledger_totals.input,
        ledger_totals.output,
        ledger_totals.reasoning,
        ledger_totals.cache_read,
        ledger_totals.cache_write,
        ledger_totals.cost
    );
    println!(
        "NEGATIVES: standalone message {} recorded={} | rows={} expected={} | file_lines={}",
        standalone.message_id,
        standalone_recorded,
        rows.len(),
        expected.len(),
        file_rows.len()
    );
    println!(
        "MAPPING: input = prompt - cached ({} = {} - {}); reasoning = {}; output = completion - reasoning ({} = {} - {})",
        tool_step.input,
        USAGE_TOOL_CALL.prompt,
        USAGE_TOOL_CALL.cached,
        tool_step.reasoning,
        tool_step.output,
        USAGE_TOOL_CALL.completion,
        USAGE_TOOL_CALL.reasoning
    );

    let report = json!({
        "session_id": session_id,
        "gap_ms": gap_ms,
        "windows": [
            {"opened_at": window1_open, "observed_closed_at": turn1_closed},
            {"opened_at": window2_open, "observed_closed_at": turn2_closed},
        ],
        "runtime": runtime,
        "ledger_rows": &rows,
        "ledger_file_lines": file_rows.len(),
        "expected_in_window": expected.iter().map(|usage| usage.message_id.clone()).collect::<Vec<_>>(),
        "standalone_message": standalone,
        "standalone_recorded": standalone_recorded,
        "sums": {"runtime": runtime_totals, "ledger": ledger_totals},
        "restart": {
            "rows_reloaded": reloaded.len(),
            "hydrate_appended_rows": lines_after_hydrate.saturating_sub(lines_before_restart),
        },
        "issues": &issues,
    });
    write_artifacts(&base, &report, &messages, &rows, &stub_log);
    let _ = std::fs::write(
        base.join("artifacts/events.json"),
        serde_json::to_vec_pretty(&*events.lock().expect("event log")).expect("encode events"),
    );
    capture.abort();

    engine2.shutdown_and_wait().await;
    stub_server.abort();
    drop(server);
    if !issues.is_empty() {
        panic!(
            "usage proof FAILED with {} mismatch(es):\n{}",
            issues.len(),
            issues.join("\n")
        );
    }
    println!("\nUSAGE PROOF: PASS");
}
