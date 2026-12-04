//! Deterministic synthetic sessions for the native performance benchmark.
//!
//! Everything here is disposable: a temp profile, a loopback HTTP fixture, a
//! stub `opencode` executable and a temp workspace. No production profile,
//! database or OpenCode installation is read or written.
//!
//! The message mix is fixed: every assistant reply carries reasoning, prose, a
//! tight list, a fenced code block, a GFM table, a markdown image reference and
//! a completed tool call. That yields one block for the user message and seven
//! for the assistant reply, so block counts are predictable and content is
//! identical across runs.

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::sse::{Event, Sse};
use axum::routing::{get, post};
use axum::serve::ListenerExt;
use axum::{Json, Router};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast;
use vela_core::transcript::Transcript;
use vela_engine::{ConnectionState, Engine, EngineConfig};

/// 1x1 transparent PNG. Exercises the real markdown image path without network.
const IMAGE_URI: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";

#[derive(Clone, Debug)]
pub struct SessionSpec {
    pub id: String,
    /// Total messages. Must be even; half user, half assistant.
    pub messages: usize,
    /// Extra long fenced code blocks spread across the assistant replies.
    pub long_fences: usize,
    /// Hydrate through the engine before the benchmark starts (warm switches).
    pub preload: bool,
}

impl SessionSpec {
    pub fn new(id: &str, messages: usize, long_fences: usize, preload: bool) -> Self {
        assert!(messages >= 2 && messages % 2 == 0, "even message count");
        Self {
            id: id.to_string(),
            messages,
            long_fences,
            preload,
        }
    }
}

fn long_fence(index: usize) -> String {
    let body = (0..160)
        .map(|line| format!("line {line:03}: synthetic trailing output for iteration {index}"))
        .collect::<Vec<_>>()
        .join("\n");
    format!("```text\n{body}\n```")
}

fn rows(spec: &SessionSpec) -> Vec<Value> {
    let pairs = spec.messages / 2;
    let long_every = if spec.long_fences == 0 {
        0
    } else {
        (pairs / spec.long_fences).max(1)
    };
    let mut out = Vec::with_capacity(spec.messages);
    let mut at = 1_700_000_000_000_i64;
    for index in 0..pairs {
        out.push(json!({
            "id": format!("{}-u{index}", spec.id),
            "type": "user",
            "time": {"created": at},
            "text": format!("Review iteration {index} and report the layout regression in `src/layout.rs`."),
        }));
        at += 1_000;
        let mut content = vec![
            json!({
                "id": format!("{}-a{index}-r", spec.id),
                "type": "reasoning",
                "text": format!("Iteration {index}: inspect the call sites.\n\n- confirm the block layout\n- run the focused test"),
            }),
            json!({
                "id": format!("{}-a{index}-p", spec.id),
                "type": "text",
                "text": format!("Iteration {index} changed the **layout** path and the `inline` flow."),
            }),
            json!({
                "id": format!("{}-a{index}-l", spec.id),
                "type": "text",
                "text": "- check the call sites\n- run the focused test\n- compare the reference\n- record the result",
            }),
            json!({
                "id": format!("{}-a{index}-c", spec.id),
                "type": "text",
                "text": format!("```rust\nfn iteration_{index}() -> usize {{\n    {index}\n}}\n```"),
            }),
            json!({
                "id": format!("{}-a{index}-t", spec.id),
                "type": "text",
                "text": format!("| Field | Value |\n| --- | --- |\n| iteration | {index} |\n| session | {} |", spec.id),
            }),
            json!({
                "id": format!("{}-a{index}-m", spec.id),
                "type": "text",
                "text": format!("![iteration diagram]({IMAGE_URI}) reference {index}"),
            }),
            json!({
                "id": format!("{}-a{index}-x", spec.id),
                "type": "tool",
                "callID": format!("{}-call-{index}", spec.id),
                "tool": "bash",
                "state": {
                    "status": "completed",
                    "input": {"command": format!("cargo test -p vela-core iteration_{index}")},
                    "content": [{"type": "text", "text": format!("test result: ok. {index} passed; 0 failed")}],
                },
            }),
        ];
        if long_every > 0 && index % long_every == 0 {
            content.push(json!({
                "id": format!("{}-a{index}-f", spec.id),
                "type": "text",
                "text": long_fence(index),
            }));
        }
        out.push(json!({
            "id": format!("{}-a{index}", spec.id),
            "type": "assistant",
            "time": {"created": at, "completed": at + 500},
            "finish": "stop",
            "agent": "build",
            "model": {"id": "fixture/model"},
            "content": content,
        }));
        at += 1_000;
    }
    out
}

#[derive(Clone)]
struct ServerState {
    events: broadcast::Sender<Value>,
    directory: String,
    ids: Vec<String>,
    bodies: Arc<HashMap<String, Vec<Value>>>,
}

fn summary(id: &str, directory: &str) -> Value {
    json!({
        "id": id, "title": format!("Synthetic {id}"), "projectID": "fixture",
        "time": {"created": 1, "updated": 2}, "location": {"directory": directory}
    })
}

async fn info() -> Json<Value> {
    Json(json!({"version": "2.1.4", "pid": 4242}))
}

async fn sessions(State(state): State<ServerState>) -> Json<Value> {
    let rows: Vec<_> = state
        .ids
        .iter()
        .map(|id| summary(id, &state.directory))
        .collect();
    Json(json!({"data": rows, "cursor": {}}))
}

async fn session(Path(id): Path<String>, State(state): State<ServerState>) -> Json<Value> {
    Json(json!({"data": summary(&id, &state.directory)}))
}

async fn messages(Path(id): Path<String>, State(state): State<ServerState>) -> Json<Value> {
    let entries = state.bodies.get(&id).cloned().unwrap_or_default();
    Json(json!({"data": entries, "cursor": {}}))
}

async fn prompt(Json(body): Json<Value>) -> (StatusCode, Json<Value>) {
    let _ = body;
    (StatusCode::OK, Json(json!({"id": "fixture-inbox"})))
}

async fn permissions() -> Json<Value> {
    Json(json!([]))
}

async fn inbox() -> Json<Value> {
    Json(json!([]))
}

async fn forms() -> Json<Value> {
    Json(json!([]))
}

async fn event_stream(
    State(state): State<ServerState>,
) -> Sse<impl futures_util::Stream<Item = Result<Event, Infallible>>> {
    let stream = futures_util::stream::unfold(state.events.subscribe(), |mut receiver| async move {
        receiver
            .recv()
            .await
            .ok()
            .map(|value| (Ok(Event::default().data(value.to_string())), receiver))
    });
    Sse::new(stream)
}

pub struct Fixture {
    pub engine: Engine,
    pub expected_blocks: HashMap<String, usize>,
    pub session_ids: Vec<String>,
    server: tokio::task::JoinHandle<()>,
    _profile: tempfile::TempDir,
}

impl Fixture {
    pub async fn start(specs: &[SessionSpec]) -> Self {
        assert!(!specs.is_empty(), "at least one synthetic session");
        let profile = tempfile::tempdir().unwrap();
        let workspace = profile.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let ids = specs.iter().map(|spec| spec.id.clone()).collect::<Vec<_>>();
        let mut bodies = HashMap::new();
        let mut expected_blocks = HashMap::new();
        for spec in specs {
            let entries = rows(spec);
            let mut transcript = Transcript::from_messages_json(&json!({"data": entries.clone()}));
            let blocks = transcript.blocks().len();
            let messages = transcript.messages().len();
            assert_eq!(messages, spec.messages, "fixture message count");
            let per_pair = (blocks - spec.messages / 2) / (spec.messages / 2);
            assert_eq!(per_pair, 7, "assistant blocks per reply: session {}", spec.id);
            expected_blocks.insert(spec.id.clone(), blocks);
            bodies.insert(spec.id.clone(), entries);
        }
        let (events, _) = broadcast::channel(4_096);
        let state = ServerState {
            events: events.clone(),
            directory: workspace.to_string_lossy().into_owned(),
            ids: ids.clone(),
            bodies: Arc::new(bodies),
        };
        let app = Router::new()
            .route("/api/info", get(info))
            .route("/api/session", get(sessions))
            .route("/api/session/{id}", get(session))
            .route("/api/session/{id}/message", get(messages))
            .route("/api/session/{id}/prompt", post(prompt))
            .route("/api/session/{id}/inbox", get(inbox))
            .route("/api/session/{id}/form", get(forms))
            .route("/api/form", get(permissions))
            .route("/api/permission/request", get(permissions))
            .route("/api/event", get(event_stream))
            .with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let listener =
                listener.tap_io(|socket| socket.set_nodelay(true).expect("fixture TCP_NODELAY"));
            axum::serve(listener, app).await.unwrap()
        });
        let service_file = profile.path().join("service.json");
        std::fs::write(
            &service_file,
            serde_json::to_vec(&json!({
                "url": format!("http://{address}"), "pid": 4242, "version": "2.1.4"
            }))
            .unwrap(),
        )
        .unwrap();
        let executable = profile.path().join("opencode-fixture");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::write(&executable, "#!/bin/sh\nprintf 'opencode v2.1.4\\n'\n").unwrap();
            std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700))
                .unwrap();
        }
        let engine = Engine::spawn(
            EngineConfig {
                data_dir: Some(profile.path().join("profile")),
                service_file: Some(service_file),
                opencode_binary: Some(executable),
                ..Default::default()
            },
            &tokio::runtime::Handle::current(),
        );
        wait_for(|| {
            engine.connection() == ConnectionState::Ready
                && engine.sessions().len() == ids.len()
                && events.receiver_count() > 0
        })
        .await;
        for spec in specs.iter().filter(|spec| spec.preload) {
            let id = spec.id.clone();
            let expected = expected_blocks[&id];
            engine.open_session(id.clone());
            wait_for(|| {
                engine
                    .view(&id)
                    .is_some_and(|view| view.presentation().blocks.len() == expected)
            })
            .await;
        }
        Self {
            engine,
            expected_blocks,
            session_ids: ids,
            server,
            _profile: profile,
        }
    }

    pub fn session_count(&self, id: &str) -> usize {
        self.engine
            .view(id)
            .map(|view| view.presentation().blocks.len())
            .unwrap_or_default()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.engine.shutdown();
        self.server.abort();
    }
}

pub async fn wait_for(mut predicate: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(30), async {
        while !predicate() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("synthetic fixture did not reach its expected state");
}
