use std::convert::Infallible;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::{Path, Query, State};
use axum::response::IntoResponse;
use axum::response::sse::{Event, Sse};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use serde_json::{Value, json};
use tokio::sync::broadcast;

use vela_core::runtime::RuntimeCapabilities;
use vela_core::transcript::BlockKind;
use vela_engine::{Engine, EngineConfig, EngineUpdate, Settings};

#[derive(Clone)]
struct HarnessState {
    streams: Arc<AtomicUsize>,
    /// Streams whose client connection is still open. The SSE body drops this
    /// guard when Vela tears the old stream down.
    active_streams: Arc<AtomicUsize>,
    /// `(stream id, raw frame)` for every frame delivered to an SSE body.
    frames: Arc<Mutex<Vec<(usize, String)>>>,
    /// Optional delay on `/api/info`, used to hold a connect in flight.
    info_delay_ms: Arc<AtomicUsize>,
    sessions: Arc<AtomicUsize>,
    session_requests: Arc<AtomicUsize>,
    message_requests: Arc<AtomicUsize>,
    location_forms_requests: Arc<AtomicUsize>,
    /// Session-scoped requests that used an ID OpenCode rejects.
    invalid_session_requests: Arc<Mutex<Vec<String>>>,
    /// `/api/model` request count. The first response is the partial catalog
    /// OpenCode serves while a directory's provider list is warming up.
    model_calls: Arc<AtomicUsize>,
    events: broadcast::Sender<Value>,
}

impl HarnessState {
    fn new() -> Self {
        let (events, _) = broadcast::channel(64);
        Self {
            streams: Arc::default(),
            active_streams: Arc::default(),
            frames: Arc::default(),
            info_delay_ms: Arc::default(),
            sessions: Arc::default(),
            session_requests: Arc::default(),
            message_requests: Arc::default(),
            location_forms_requests: Arc::default(),
            invalid_session_requests: Arc::default(),
            model_calls: Arc::default(),
            events,
        }
    }
}

struct StreamGuard {
    id: usize,
    receiver: broadcast::Receiver<Value>,
    active: Arc<AtomicUsize>,
    frames: Arc<Mutex<Vec<(usize, String)>>>,
}

impl Drop for StreamGuard {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::SeqCst);
    }
}

async fn harness_info(State(state): State<HarnessState>) -> Json<Value> {
    let delay = state.info_delay_ms.load(Ordering::SeqCst) as u64;
    if delay > 0 {
        tokio::time::sleep(Duration::from_millis(delay)).await;
    }
    Json(json!({"version":"2.1.4","pid":4242}))
}

async fn harness_sessions(State(state): State<HarnessState>) -> Json<Value> {
    state.sessions.fetch_add(1, Ordering::SeqCst);
    // One stable session makes "the reconnect preserves the session list"
    // observable instead of asserting on an always-empty inventory.
    Json(json!({"data":[harness_session_json("ses_persisted")],"cursor":{}}))
}

fn harness_session_json(id: &str) -> Value {
    json!({
        "id": id,
        "title":"Persisted session",
        "projectID":"proj",
        "model":{"modelID":"mock-model","providerID":"mock"},
        "cost":0,
        "tokens":{"input":0,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},
        "time":{"created":1,"updated":2},
        "location":{"directory":"/workspace"}
    })
}

fn harness_invalid_session(state: &HarnessState, route: &str, id: &str) -> axum::response::Response {
    state
        .invalid_session_requests
        .lock()
        .unwrap()
        .push(format!("{route} {id}"));
    (
        axum::http::StatusCode::BAD_REQUEST,
        Json(json!({
            "_tag": "InvalidRequestError",
            "message": "Expected a string starting with \"ses\"\n at [\"sessionID\"]",
            "kind": "Params"
        })),
    )
        .into_response()
}

async fn harness_session(
    Path(id): Path<String>,
    State(state): State<HarnessState>,
) -> axum::response::Response {
    if !id.starts_with("ses") {
        return harness_invalid_session(&state, "session", &id);
    }
    state.session_requests.fetch_add(1, Ordering::SeqCst);
    Json(json!({ "data": harness_session_json(&id) })).into_response()
}

async fn harness_messages(
    Path(id): Path<String>,
    State(state): State<HarnessState>,
) -> axum::response::Response {
    if !id.starts_with("ses") {
        return harness_invalid_session(&state, "messages", &id);
    }
    state.message_requests.fetch_add(1, Ordering::SeqCst);
    Json(json!({ "data": [], "cursor": {} })).into_response()
}

async fn harness_forms(
    Path(id): Path<String>,
    State(state): State<HarnessState>,
) -> axum::response::Response {
    if !id.starts_with("ses") {
        return harness_invalid_session(&state, "forms", &id);
    }
    Json(json!({ "data": [] })).into_response()
}

async fn harness_inbox(
    Path(id): Path<String>,
    State(state): State<HarnessState>,
) -> axum::response::Response {
    if !id.starts_with("ses") {
        return harness_invalid_session(&state, "inbox", &id);
    }
    Json(json!({ "data": [] })).into_response()
}

async fn harness_location_forms(State(state): State<HarnessState>) -> Json<Value> {
    state.location_forms_requests.fetch_add(1, Ordering::SeqCst);
    Json(json!({ "data": [] }))
}

async fn harness_permissions() -> Json<Value> {
    Json(json!([]))
}

async fn harness_models(State(state): State<HarnessState>) -> Json<Value> {
    let call = state.model_calls.fetch_add(1, Ordering::SeqCst) + 1;
    let mut models = vec![json!({
        "id": "deepseek-v4.1-flash-free",
        "providerID": "opencode",
        "name": "DeepSeek V4.1 Flash Free"
    })];
    if call > 1 {
        models.push(json!({
            "id": "deepseek-v4.1-flash",
            "providerID": "opencode-go",
            "name": "DeepSeek V4.1 Flash"
        }));
    }
    Json(json!({ "data": models }))
}

async fn harness_default_model() -> Json<Value> {
    Json(json!({ "data": null }))
}

async fn harness_agents() -> Json<Value> {
    Json(json!({ "data": [{ "id": "build", "name": "Build" }] }))
}

async fn harness_event_stream(
    State(state): State<HarnessState>,
) -> Sse<impl futures_util::Stream<Item = Result<Event, Infallible>>> {
    // Subscribe before recording the connection so a test can send as soon as
    // it observes the stream count.
    state.active_streams.fetch_add(1, Ordering::SeqCst);
    let guard = StreamGuard {
        id: state.streams.fetch_add(1, Ordering::SeqCst) + 1,
        receiver: state.events.subscribe(),
        active: state.active_streams.clone(),
        frames: state.frames.clone(),
    };
    let stream = futures_util::stream::unfold(guard, |mut guard| async move {
        loop {
            match guard.receiver.recv().await {
                Ok(value) => {
                    let raw = value.to_string();
                    guard.frames.lock().unwrap().push((guard.id, raw.clone()));
                    return Some((Ok(Event::default().data(raw)), guard));
                }
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(_) => return None,
            }
        }
    });
    Sse::new(stream)
}

async fn start_harness_server(
    state: HarnessState,
) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
    let app = Router::new()
        .route("/api/info", get(harness_info))
        .route("/api/session", get(harness_sessions))
        .route("/api/session/{id}", get(harness_session))
        .route("/api/session/{id}/message", get(harness_messages))
        .route("/api/session/{id}/form", get(harness_forms))
        .route("/api/session/{id}/inbox", get(harness_inbox))
        .route("/api/form", get(harness_location_forms))
        .route("/api/permission/request", get(harness_permissions))
        .route("/api/event", get(harness_event_stream))
        .route("/api/model", get(harness_models))
        .route("/api/model/default", get(harness_default_model))
        .route("/api/agent", get(harness_agents))
        .with_state(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (address, server)
}

fn spawn_harness_engine(
    root: &std::path::Path,
    address: std::net::SocketAddr,
    harness: Option<&str>,
) -> Engine {
    std::fs::create_dir(root.join("opencode")).unwrap();
    let service_file = root.join("opencode/service.json");
    write_service_registration(&service_file, address);
    let fake_cli = root.join("opencode-fixture");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(
            &fake_cli,
            "#!/bin/sh\nsleep 0.1\nprintf 'opencode v2.1.4\\n'\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake_cli, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    if let Some(harness) = harness {
        std::fs::write(
            root.join("settings.json"),
            json!({"harness": harness}).to_string(),
        )
        .unwrap();
    }
    Engine::spawn(
        EngineConfig {
            data_dir: Some(root.to_path_buf()),
            service_file: Some(service_file),
            opencode_binary: Some(fake_cli),
            // Engine tests never launch a real DSH child: the missing path
            // exercises the explicit spawn-failure state deterministically.
            dsh_binary: Some(root.join("missing-dsh")),
            ..Default::default()
        },
        &tokio::runtime::Handle::current(),
    )
}

async fn probe_capabilities(engine: &Engine, request_id: u64) -> RuntimeCapabilities {
    let mut updates = engine.subscribe();
    engine.load_runtime_info(request_id);
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Ok(EngineUpdate::RuntimeInfo {
                request_id: responded,
                capabilities,
                ..
            }) = updates.recv().await
                && responded == request_id
            {
                return capabilities;
            }
        }
    })
    .await
    .expect("runtime info response")
}

async fn pushed_capabilities(
    updates: &mut broadcast::Receiver<EngineUpdate>,
) -> RuntimeCapabilities {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(EngineUpdate::RuntimeCapabilities { capabilities }) = updates.recv().await {
                return capabilities;
            }
        }
    })
    .await
    .expect("pushed runtime capabilities")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn default_harness_connects_opencode_and_reports_its_manifest() {
    let state = HarnessState::new();
    let (address, server) = start_harness_server(state.clone()).await;
    let temp = tempfile::tempdir().unwrap();
    let engine = spawn_harness_engine(temp.path(), address, None);
    wait_for(Duration::from_secs(10), || {
        engine.connection() == vela_engine::ConnectionState::Ready
            && state.streams.load(Ordering::SeqCst) == 1
            && state.sessions.load(Ordering::SeqCst) >= 1
    })
    .await;
    assert_eq!(engine.settings().harness, "opencode");
    assert_eq!(
        probe_capabilities(&engine, 70).await,
        RuntimeCapabilities::opencode(true),
        "the default selection publishes the connected OpenCode manifest"
    );
    engine.shutdown_and_wait().await;
    server.abort();
}


/// OpenCode's per-directory provider catalog warms asynchronously: the first
/// `/api/model` response can omit subscription providers. One load must poll
/// through that partial snapshot and publish only the settled catalog.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn catalog_load_waits_out_opencode_provider_warmup() {
    let state = HarnessState::new();
    let (address, server) = start_harness_server(state.clone()).await;
    let temp = tempfile::tempdir().unwrap();
    let engine = spawn_harness_engine(temp.path(), address, None);
    wait_for(Duration::from_secs(10), || {
        engine.connection() == vela_engine::ConnectionState::Ready
            && state.streams.load(Ordering::SeqCst) == 1
            && engine
                .sessions()
                .iter()
                .any(|session| session.id == "ses_persisted")
    })
    .await;
    engine.open_session("ses_persisted");
    wait_for(Duration::from_secs(5), || {
        engine.view("ses_persisted").is_some()
    })
    .await;

    let mut updates = engine.subscribe();
    engine.load_catalog("ses_persisted");
    let (models, error) = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(EngineUpdate::Catalog { models, error, .. }) = updates.recv().await {
                break (models, error);
            }
        }
    })
    .await
    .expect("the catalog update arrives");
    assert!(error.is_none(), "{error:?}");
    assert!(
        state.model_calls.load(Ordering::SeqCst) >= 3,
        "the load must poll through the partial snapshot and confirm the settled one"
    );
    assert!(
        models.iter().any(|model| {
            model.provider_id == "opencode-go" && model.id == "deepseek-v4.1-flash"
        }),
        "the settled catalog includes the OpenCode Go subscription model, not the warmed-up partial list: {:?}",
        models
            .iter()
            .map(|model| format!("{}::{}", model.provider_id, model.id))
            .collect::<Vec<_>>()
    );
    assert!(
        models
            .iter()
            .any(|model| model.id == "deepseek-v4.1-flash-free")
    );
    engine.shutdown_and_wait().await;
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unconnectable_dsh_selection_is_explicitly_disconnected_with_its_own_manifest() {
    let state = HarnessState::new();
    let (address, server) = start_harness_server(state.clone()).await;
    let temp = tempfile::tempdir().unwrap();
    let engine = spawn_harness_engine(temp.path(), address, Some("deepseek"));
    wait_for(Duration::from_secs(10), || {
        engine.connection() == vela_engine::ConnectionState::Disconnected
    })
    .await;
    let error = engine.last_error().expect("a disconnected reason is published");
    assert!(
        error.contains("DeepSeek Harness"),
        "the failure names the selected runtime, not OpenCode: {error}"
    );
    assert_eq!(
        state.streams.load(Ordering::SeqCst),
        0,
        "no OpenCode stream may be opened for a DSH selection"
    );
    assert_eq!(
        state.sessions.load(Ordering::SeqCst),
        0,
        "OpenCode discovery must not run for a DSH selection"
    );
    assert_eq!(engine.endpoint(), None);
    let capabilities = probe_capabilities(&engine, 71).await;
    assert_eq!(
        capabilities,
        RuntimeCapabilities::deepseek(),
        "the disconnected DSH selection publishes its own manifest"
    );
    assert!(!capabilities.attachments && !capabilities.commands && !capabilities.agents);
    assert!(!capabilities.provider_credentials && !capabilities.tui);
    assert_ne!(capabilities, RuntimeCapabilities::opencode(false));
    engine.shutdown_and_wait().await;
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn switching_harness_stops_the_old_stream_and_reconnects_the_selection() {
    let state = HarnessState::new();
    let (address, server) = start_harness_server(state.clone()).await;
    let temp = tempfile::tempdir().unwrap();
    let engine = spawn_harness_engine(temp.path(), address, None);
    wait_for(Duration::from_secs(10), || {
        engine.connection() == vela_engine::ConnectionState::Ready
            && state.streams.load(Ordering::SeqCst) == 1
    })
    .await;

    let mut updates = engine.subscribe();
    engine.open_draft_workspace("/tmp/vela-test");
    let session = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Ok(EngineUpdate::DraftWorkspaceOpened { id, .. }) = updates.recv().await {
                break id;
            }
        }
    })
    .await
    .expect("draft workspace opened");
    state
        .events
        .send(json!({"type":"session.text.delta","data":{
            "sessionID":session,"assistantMessageID":"m1","ordinal":0,"delta":"before switch"
        }}))
        .unwrap();
    wait_for(Duration::from_secs(5), || {
        engine.view(&session).is_some_and(|view| {
            view.blocks()
                .iter()
                .any(|block| block.text.as_ref().contains("before switch"))
        })
    })
    .await;

    let mut settings = engine.settings();
    settings.harness = "deepseek".into();
    engine.apply_settings(settings);
    wait_for(Duration::from_secs(5), || {
        engine.connection() == vela_engine::ConnectionState::Disconnected
    })
    .await;
    assert_eq!(
        pushed_capabilities(&mut updates).await,
        RuntimeCapabilities::deepseek(),
        "the switch pushes the selected runtime's manifest"
    );
    assert_eq!(
        probe_capabilities(&engine, 72).await,
        RuntimeCapabilities::deepseek()
    );
    assert!(
        engine
            .last_error()
            .is_some_and(|error| error.contains("DeepSeek Harness")),
        "the failed DSH connect is reported as a DSH failure"
    );

    // A frame emitted after the switch must never reach the store: the old
    // adapter's receiver and any buffered frames are gone. Target the open
    // draft view so a leak would land in an observable transcript.
    let _ = state.events.send(json!({"type":"session.text.delta","data":{
        "sessionID":session,"assistantMessageID":"m2","ordinal":0,"delta":"must not arrive"
    }}));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        engine.view(&session).is_some_and(|view| {
            view.blocks()
                .iter()
                .all(|block| !block.text.as_ref().contains("must not arrive"))
        }),
        "no event from the previous adapter reaches the store"
    );
    assert!(
        !engine
            .sessions()
            .iter()
            .any(|item| item.id == "ses_leaked"),
        "the previous adapter cannot create sessions after the switch"
    );
    assert_eq!(state.streams.load(Ordering::SeqCst), 1);

    let mut settings = engine.settings();
    settings.harness = "opencode".into();
    engine.apply_settings(settings);
    wait_for(Duration::from_secs(15), || {
        engine.connection() == vela_engine::ConnectionState::Ready
            && state.streams.load(Ordering::SeqCst) == 2
    })
    .await;
    assert_eq!(
        pushed_capabilities(&mut updates).await,
        RuntimeCapabilities::opencode(false),
        "reconnecting the selected runtime restores its manifest"
    );
    state
        .events
        .send(json!({"type":"session.text.delta","data":{
            "sessionID":session,"assistantMessageID":"m3","ordinal":0,"delta":"after reconnect"
        }}))
        .unwrap();
    wait_for(Duration::from_secs(5), || {
        engine.view(&session).is_some_and(|view| {
            view.blocks()
                .iter()
                .any(|block| block.text.as_ref().contains("after reconnect"))
        })
    })
    .await;
    assert_eq!(
        state.streams.load(Ordering::SeqCst),
        2,
        "a harness switch opens exactly one replacement stream"
    );
    assert_eq!(
        probe_capabilities(&engine, 73).await,
        RuntimeCapabilities::opencode(true)
    );
    engine.shutdown_and_wait().await;
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reconnect_preserves_selection_sessions_and_settings_on_disk() {
    let state = HarnessState::new();
    let (address, server) = start_harness_server(state.clone()).await;
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("settings.json"),
        json!({
            "harness": "opencode",
            "pinned_sessions": ["ses_persisted"],
            "recent_sessions": ["ses_recent"],
            "warm_sessions": 9
        })
        .to_string(),
    )
    .unwrap();
    let engine = spawn_harness_engine(temp.path(), address, None);
    wait_for(Duration::from_secs(10), || {
        engine.connection() == vela_engine::ConnectionState::Ready
            && engine
                .sessions()
                .iter()
                .any(|session| session.id == "ses_persisted")
    })
    .await;

    let settings_path = temp.path().join("settings.json");
    let bytes_before = std::fs::read(&settings_path).unwrap();
    let settings_before = engine.settings();
    let session_count_before = engine.sessions().len();

    engine.reconnect();
    wait_for(Duration::from_secs(15), || {
        engine.connection() == vela_engine::ConnectionState::Ready
            && state.streams.load(Ordering::SeqCst) == 2
            && state.sessions.load(Ordering::SeqCst) >= 2
    })
    .await;

    let settings_after = engine.settings();
    assert_eq!(settings_after.harness, "opencode");
    assert_eq!(settings_after.harness, settings_before.harness);
    assert_eq!(settings_after.warm_sessions, settings_before.warm_sessions);
    assert_eq!(settings_after.pinned_sessions, settings_before.pinned_sessions);
    assert_eq!(settings_after.recent_sessions, settings_before.recent_sessions);
    assert_eq!(
        std::fs::read(&settings_path).unwrap(),
        bytes_before,
        "reconnect keeps the on-disk Settings document unchanged"
    );
    assert_eq!(
        engine.sessions().len(),
        session_count_before,
        "reconnect refreshes but does not drop the session inventory"
    );
    assert!(
        engine
            .sessions()
            .iter()
            .any(|session| session.id == "ses_persisted"),
        "the selected harness's session list survives the reconnect"
    );
    engine.shutdown_and_wait().await;
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reconnect_opens_exactly_one_new_stream_and_drops_the_old_one() {
    let state = HarnessState::new();
    let (address, server) = start_harness_server(state.clone()).await;
    let temp = tempfile::tempdir().unwrap();
    let engine = spawn_harness_engine(temp.path(), address, None);
    wait_for(Duration::from_secs(10), || {
        engine.connection() == vela_engine::ConnectionState::Ready
            && state.streams.load(Ordering::SeqCst) == 1
            && state.active_streams.load(Ordering::SeqCst) == 1
    })
    .await;

    let mut updates = engine.subscribe();
    engine.open_draft_workspace("/tmp/vela-reconnect");
    let session = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Ok(EngineUpdate::DraftWorkspaceOpened { id, .. }) = updates.recv().await {
                break id;
            }
        }
    })
    .await
    .expect("draft workspace opened");
    state
        .events
        .send(json!({"type":"session.text.delta","data":{
            "sessionID":session,"assistantMessageID":"m1","ordinal":0,"delta":"before reconnect"
        }}))
        .unwrap();
    wait_for(Duration::from_secs(5), || {
        engine.view(&session).is_some_and(|view| {
            view.blocks()
                .iter()
                .any(|block| block.text.as_ref().contains("before reconnect"))
        })
    })
    .await;

    engine.reconnect();
    wait_for(Duration::from_secs(15), || {
        engine.connection() == vela_engine::ConnectionState::Ready
            && state.streams.load(Ordering::SeqCst) == 2
            && state.active_streams.load(Ordering::SeqCst) == 1
    })
    .await;
    assert_eq!(
        state.streams.load(Ordering::SeqCst),
        2,
        "reconnect opens exactly one replacement stream"
    );
    assert_eq!(
        state.active_streams.load(Ordering::SeqCst),
        1,
        "the previous SSE body was dropped"
    );

    let frame = "only the replacement stream sees this";
    state
        .events
        .send(json!({"type":"session.text.delta","data":{
            "sessionID":session,"assistantMessageID":"m2","ordinal":0,"delta":frame
        }}))
        .unwrap();
    wait_for(Duration::from_secs(5), || {
        engine.view(&session).is_some_and(|view| {
            view.blocks()
                .iter()
                .any(|block| block.text.as_ref().contains(frame))
        })
    })
    .await;
    let delivered = state
        .frames
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, raw)| raw.contains(frame))
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(delivered.len(), 1, "the replacement frame is not duplicated");
    assert_eq!(
        delivered[0].0, 2,
        "the old stream receives no frames after the reconnect"
    );
    engine.shutdown_and_wait().await;
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reconnect_to_unconnectable_dsh_stays_disconnected_and_is_retryable() {
    let state = HarnessState::new();
    let (address, server) = start_harness_server(state.clone()).await;
    let temp = tempfile::tempdir().unwrap();
    // The engine's configured DSH path is `<root>/missing-dsh`. A script there
    // that exits before readiness makes the failure real but slow enough to
    // observe Connecting, and the readiness path reaps the child.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let fake_dsh = temp.path().join("missing-dsh");
        std::fs::write(&fake_dsh, "#!/bin/sh\nsleep 0.5\nexit 1\n").unwrap();
        std::fs::set_permissions(&fake_dsh, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let settings_path = temp.path().join("settings.json");
    let engine = spawn_harness_engine(temp.path(), address, Some("deepseek"));
    wait_for(Duration::from_secs(10), || {
        engine.connection() == vela_engine::ConnectionState::Disconnected
    })
    .await;
    let bytes_before = std::fs::read(&settings_path).unwrap();
    let mut updates = engine.subscribe();

    // Returns whether the retry published Connecting before its terminal state.
    async fn reconnect_cycle(
        engine: &Engine,
        updates: &mut broadcast::Receiver<EngineUpdate>,
    ) -> bool {
        engine.reconnect();
        let mut saw_connecting = false;
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if matches!(updates.recv().await, Ok(EngineUpdate::Connection)) {
                    match engine.connection() {
                        vela_engine::ConnectionState::Connecting => saw_connecting = true,
                        vela_engine::ConnectionState::Disconnected if saw_connecting => break,
                        _ => {}
                    }
                }
            }
        })
        .await
        .expect("reconnect reaches a terminal state");
        saw_connecting
    }

    // A first retry publishes Connecting and then the same terminal state.
    assert!(
        reconnect_cycle(&engine, &mut updates).await,
        "a retry publishes Connecting before the terminal state"
    );
    assert!(
        engine
            .last_error()
            .is_some_and(|error| error.contains("DeepSeek Harness")),
        "a failed reconnect keeps the runtime-named error"
    );
    assert_eq!(engine.settings().harness, "deepseek");
    assert_eq!(
        std::fs::read(&settings_path).unwrap(),
        bytes_before,
        "retrying an unconnectable DSH must not rewrite Settings"
    );
    assert_eq!(
        state.streams.load(Ordering::SeqCst),
        0,
        "no OpenCode stream may open for a DSH selection"
    );

    // The failure is retryable: a second reconnect runs the same cycle.
    assert!(
        reconnect_cycle(&engine, &mut updates).await,
        "a second retry is still possible"
    );
    assert_eq!(
        engine.connection(),
        vela_engine::ConnectionState::Disconnected
    );
    assert!(
        engine
            .last_error()
            .is_some_and(|error| error.contains("DeepSeek Harness"))
    );
    // The fixture points at a missing binary, so spawn fails before any child
    // exists; repeated retries therefore cannot leave an orphan behind.
    assert_eq!(state.active_streams.load(Ordering::SeqCst), 0);
    engine.shutdown_and_wait().await;
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn double_reconnect_coalesces_into_one_new_stream() {
    let state = HarnessState::new();
    let (address, server) = start_harness_server(state.clone()).await;
    let temp = tempfile::tempdir().unwrap();
    let engine = spawn_harness_engine(temp.path(), address, None);
    wait_for(Duration::from_secs(10), || {
        engine.connection() == vela_engine::ConnectionState::Ready
            && state.streams.load(Ordering::SeqCst) == 1
    })
    .await;
    let settings_before = engine.settings();

    // Hold the replacement connect in `/api/info` so the second request is
    // guaranteed to arrive while the first one is still connecting.
    state.info_delay_ms.store(500, Ordering::SeqCst);
    engine.reconnect();
    engine.reconnect();
    wait_for(Duration::from_secs(15), || {
        engine.connection() == vela_engine::ConnectionState::Ready
            && state.streams.load(Ordering::SeqCst) == 2
            && state.active_streams.load(Ordering::SeqCst) == 1
    })
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        state.streams.load(Ordering::SeqCst),
        2,
        "the second request must not tear down and re-open the replacement stream"
    );
    assert_eq!(state.active_streams.load(Ordering::SeqCst), 1);
    assert_eq!(engine.settings().harness, settings_before.harness);
    engine.shutdown_and_wait().await;
    server.abort();
}

#[tokio::test]
async fn active_harness_defaults_to_opencode_and_persists_through_engine_settings() {
    let temp = tempfile::tempdir().unwrap();
    let engine = Engine::spawn(
        EngineConfig {
            data_dir: Some(temp.path().to_path_buf()),
            ..Default::default()
        },
        &tokio::runtime::Handle::current(),
    );
    assert_eq!(engine.settings().harness, "opencode");

    let mut updates = engine.subscribe();
    let mut settings = engine.settings();
    settings.harness = "deepseek".into();
    engine.apply_settings(settings);
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if matches!(updates.recv().await, Ok(EngineUpdate::SettingsApplied { .. })) {
                break;
            }
        }
    })
    .await
    .expect("harness selection persists");

    // The engine snapshot survives the handoff and the disk copy reloads into
    // a fresh settings snapshot, so a relaunch keeps the selection.
    assert_eq!(engine.settings().harness, "deepseek");
    let reloaded = Settings::load(Some(temp.path()));
    assert_eq!(reloaded.harness, "deepseek");
    engine.shutdown_and_wait().await;
}

#[derive(Clone)]
struct RestartState {
    sessions: Arc<AtomicUsize>,
    permissions: Arc<AtomicUsize>,
    events: Arc<AtomicUsize>,
    disconnect: broadcast::Sender<()>,
}

impl RestartState {
    fn new() -> Self {
        let (disconnect, _) = broadcast::channel(1);
        Self {
            sessions: Arc::default(),
            permissions: Arc::default(),
            events: Arc::default(),
            disconnect,
        }
    }
}

async fn restart_info() -> Json<Value> {
    Json(json!({"version":"2.1.4","pid":4242}))
}

async fn restart_sessions(State(state): State<RestartState>) -> Json<Value> {
    state.sessions.fetch_add(1, Ordering::SeqCst);
    Json(json!({"data":[],"cursor":{}}))
}

async fn restart_permissions(State(state): State<RestartState>) -> Json<Value> {
    state.permissions.fetch_add(1, Ordering::SeqCst);
    Json(json!([]))
}

async fn restart_events(
    State(state): State<RestartState>,
) -> Sse<impl futures_util::Stream<Item = Result<Event, Infallible>>> {
    state.events.fetch_add(1, Ordering::SeqCst);
    let receiver = state.disconnect.subscribe();
    let stream = futures_util::stream::unfold(receiver, |mut receiver| async move {
        loop {
            match receiver.recv().await {
                Ok(()) | Err(broadcast::error::RecvError::Closed) => return None,
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
            }
        }
    });
    Sse::new(stream)
}

async fn start_restart_server(state: RestartState) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
    let app = Router::new()
        .route("/api/info", get(restart_info))
        .route("/api/session", get(restart_sessions))
        .route("/api/permission/request", get(restart_permissions))
        .route("/api/event", get(restart_events))
        .with_state(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (address, server)
}

fn write_service_registration(path: &std::path::Path, address: std::net::SocketAddr) {
    std::fs::write(
        path,
        serde_json::to_vec(&json!({
            "url": format!("http://{address}"),
            "pid": 4242,
            "version": "2.1.4"
        }))
        .unwrap(),
    )
    .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn engine_reconnects_after_service_moves_ports_and_rehydrates() {
    let first = RestartState::new();
    let second = RestartState::new();
    let (first_address, first_server) = start_restart_server(first.clone()).await;
    let (second_address, second_server) = start_restart_server(second.clone()).await;

    let temp = tempfile::tempdir().unwrap();
    std::fs::create_dir(temp.path().join("opencode")).unwrap();
    let service_file = temp.path().join("opencode/service.json");
    write_service_registration(&service_file, first_address);

    let fake_cli = temp.path().join("opencode-fixture");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(&fake_cli, "#!/bin/sh\nsleep 0.1\nprintf 'opencode v2.1.4\\n'\n")
            .unwrap();
        std::fs::set_permissions(&fake_cli, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let engine = Engine::spawn(
        EngineConfig {
            data_dir: Some(temp.path().to_path_buf()),
            service_file: Some(service_file.clone()),
            opencode_binary: Some(fake_cli),
            ..Default::default()
        },
        &tokio::runtime::Handle::current(),
    );
    wait_for(Duration::from_secs(10), || {
        engine.connection() == vela_engine::ConnectionState::Ready
            && first.sessions.load(Ordering::SeqCst) >= 1
            && first.permissions.load(Ordering::SeqCst) >= 1
    })
    .await;
    assert_eq!(first.events.load(Ordering::SeqCst), 1);

    write_service_registration(&service_file, second_address);
    first.disconnect.send(()).unwrap();
    first_server.abort();
    wait_for(Duration::from_secs(15), || {
        engine.connection() == vela_engine::ConnectionState::Ready
            && second.sessions.load(Ordering::SeqCst) >= 1
            && second.permissions.load(Ordering::SeqCst) >= 1
            && second.events.load(Ordering::SeqCst) >= 1
    })
    .await;
    assert_eq!(
        second.events.load(Ordering::SeqCst),
        1,
        "the replaced client opens exactly one replacement event stream"
    );

    // A second outage at the same endpoint also re-discovers and rehydrates
    // instead of only retrying the old transport forever.
    second.disconnect.send(()).unwrap();
    wait_for(Duration::from_secs(15), || {
        engine.connection() == vela_engine::ConnectionState::Ready
            && second.sessions.load(Ordering::SeqCst) >= 2
            && second.permissions.load(Ordering::SeqCst) >= 2
            && second.events.load(Ordering::SeqCst) >= 2
    })
    .await;

    engine.shutdown_and_wait().await;
    second_server.abort();
}

#[tokio::test]
async fn canonical_history_client_accepts_raw_arrays_and_continuation_pages() {
    async fn history(
        Path(id): Path<String>,
        Query(query): Query<std::collections::HashMap<String, String>>,
    ) -> Json<Value> {
        if id == "raw" {
            assert_eq!(query.get("order").map(String::as_str), Some("asc"));
            return Json(json!([{"info":{"id":"raw-message","role":"user"},"parts":[]}]));
        }
        match query.get("cursor").map(String::as_str) {
            None => {
                assert_eq!(query.get("order").map(String::as_str), Some("asc"));
                Json(json!({"data":[{"id":"first"}], "cursor":{"next":"next 🌍 & page"}}))
            }
            Some("next 🌍 & page") => {
                assert!(!query.contains_key("order"));
                Json(json!({"data":[{"id":"second"}], "cursor":{"next":""}}))
            }
            other => panic!("unexpected continuation: {other:?}"),
        }
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            Router::new().route("/api/session/{id}/message", get(history)),
        )
        .await
        .unwrap();
    });
    let client = vela_opencode::Client::new(vela_opencode::Endpoint {
        url: format!("http://{address}"),
        auth: None,
        version: None,
        pid: None,
    })
    .unwrap();
    assert_eq!(
        client.load_messages("raw").await.unwrap()[0]["info"]["id"],
        "raw-message"
    );
    assert_eq!(
        client.load_messages("paged").await.unwrap(),
        json!([{"id":"first"},{"id":"second"}])
    );
    server.abort();
}

#[tokio::test]
async fn draft_workspace_opens_without_a_session_and_supports_file_creation() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().to_path_buf();
    let engine = Engine::spawn(
        EngineConfig {
            data_dir: Some(temp.path().to_path_buf()),
            ..Default::default()
        },
        &tokio::runtime::Handle::current(),
    );
    let mut updates = engine.subscribe();
    engine.open_draft_workspace(root.to_string_lossy().into_owned());
    let draft_id = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(EngineUpdate::DraftWorkspaceOpened { id, directory }) = updates.recv().await {
                assert_eq!(directory, root.to_string_lossy());
                return id;
            }
        }
    })
    .await
    .expect("draft workspace opens");
    assert!(
        engine.sessions().is_empty(),
        "opening a draft workspace must not add a session"
    );
    assert!(engine.view(&draft_id).is_some());

    let request = vela_engine::files::CreateEntryRequest {
        id: 7,
        session: draft_id.clone(),
        workspace: root.to_string_lossy().into_owned(),
        parent: String::new(),
        name: "index.html".into(),
        is_dir: false,
    };
    engine.create_entry(request.clone());
    let (rel, error) = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(EngineUpdate::EntryCreated {
                request: done,
                rel,
                error,
            }) = updates.recv().await
                && done.id == request.id
            {
                return (rel, error);
            }
        }
    })
    .await
    .expect("entry creation finishes");
    assert_eq!(rel.as_deref(), Some("index.html"));
    assert_eq!(error, None);
    assert!(root.join("index.html").is_file());
    assert!(
        engine.sessions().is_empty(),
        "file creation in a draft workspace must not create a session"
    );
    engine.shutdown_and_wait().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn runtime_update_rehydrates_real_sessions_without_querying_draft_ids() {
    let state = HarnessState::new();
    let (address, server) = start_harness_server(state.clone()).await;
    let temp = tempfile::tempdir().unwrap();
    let engine = spawn_harness_engine(temp.path(), address, None);
    wait_for(Duration::from_secs(10), || {
        engine.connection() == vela_engine::ConnectionState::Ready
            && state.streams.load(Ordering::SeqCst) == 1
            && engine
                .sessions()
                .iter()
                .any(|session| session.id == "ses_persisted")
    })
    .await;
    let mut updates = engine.subscribe();
    let mut errors = engine.subscribe();

    engine.open_session("ses_persisted");
    wait_for(Duration::from_secs(5), || {
        engine.view("ses_persisted").is_some()
            && state.message_requests.load(Ordering::SeqCst) >= 1
    })
    .await;

    engine.open_draft_workspace("/tmp/vela-update-draft");
    let draft = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match updates.recv().await {
                Ok(EngineUpdate::DraftWorkspaceOpened { id, .. }) => break id,
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => panic!("engine updates closed"),
            }
        }
    })
    .await
    .expect("draft workspace opens");
    engine.set_draft(draft.clone(), "keep this draft");
    state
        .events
        .send(json!({"type":"session.text.delta","data":{
            "sessionID":draft,"assistantMessageID":"draft-note","ordinal":0,
            "delta":"draft survives update"
        }}))
        .unwrap();
    wait_for(Duration::from_secs(5), || {
        engine.view(&draft).is_some_and(|view| {
            view.blocks()
                .iter()
                .any(|block| block.text.as_ref().contains("draft survives update"))
        })
    })
    .await;

    state.invalid_session_requests.lock().unwrap().clear();
    let messages_before = state.message_requests.load(Ordering::SeqCst);
    engine.manage_runtime(301, vela_engine::runtime::RuntimeAction::Update);
    let result = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match updates.recv().await {
                Ok(EngineUpdate::RuntimeFinished {
                    request_id: 301,
                    result,
                }) => break result,
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => panic!("engine updates closed"),
            }
        }
    })
    .await
    .expect("runtime update finishes");
    assert!(result.is_ok(), "runtime update failed: {result:?}");
    wait_for(Duration::from_secs(5), || {
        state.streams.load(Ordering::SeqCst) == 2
            && state.message_requests.load(Ordering::SeqCst) > messages_before
    })
    .await;

    // A recovered transport's server.connected rematerializes open views too.
    let before_rematerialize = state.message_requests.load(Ordering::SeqCst);
    state
        .events
        .send(json!({"type": "server.connected", "data": {}}))
        .unwrap();
    wait_for(Duration::from_secs(5), || {
        state.message_requests.load(Ordering::SeqCst) > before_rematerialize
    })
    .await;

    // UI polling of forms/inbox for an active draft must stay local too.
    engine.refresh_forms(draft.clone());
    engine.refresh_inbox(draft.clone());
    wait_for(Duration::from_secs(5), || {
        state.location_forms_requests.load(Ordering::SeqCst) >= 1
    })
    .await;
    tokio::time::sleep(Duration::from_millis(150)).await;

    let invalid = state.invalid_session_requests.lock().unwrap().clone();
    assert!(
        invalid.is_empty(),
        "draft IDs are local-only and must not reach OpenCode: {invalid:?}"
    );
    assert_eq!(
        state.streams.load(Ordering::SeqCst),
        2,
        "the update installs one replacement event stream"
    );
    assert!(engine.view(&draft).is_some(), "draft survives the update");
    let draft_view = engine.view(&draft).unwrap();
    assert_eq!(draft_view.draft(), "keep this draft");
    assert!(
        draft_view
            .blocks()
            .iter()
            .any(|block| block.text.as_ref().contains("draft survives update")),
        "the draft transcript survives the update"
    );
    let mut emitted_errors = Vec::new();
    while let Ok(update) = errors.try_recv() {
        if let EngineUpdate::Error(message) = update {
            emitted_errors.push(message);
        }
    }
    assert!(emitted_errors.is_empty(), "unexpected error updates: {emitted_errors:?}");
    assert_eq!(engine.last_error(), None);
    engine.shutdown_and_wait().await;
    server.abort();
}

#[tokio::test]
async fn settings_handoff_persists_and_updates_engine_warm_limits() {
    let temp = tempfile::tempdir().unwrap();
    let engine = Engine::spawn(
        EngineConfig {
            data_dir: Some(temp.path().to_path_buf()),
            ..Default::default()
        },
        &tokio::runtime::Handle::current(),
    );
    let mut updates = engine.subscribe();
    let mut settings = engine.settings();
    settings.appearance = "midnight".into();
    settings.shell = "crisp".into();
    settings.warm_sessions = 3;
    settings.warm_bytes = 9 * 1024 * 1024;
    settings.favorite_models.insert("provider:model".into());
    engine.apply_settings(settings.clone());
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if matches!(updates.recv().await, Ok(EngineUpdate::SettingsApplied { .. })) {
                break;
            }
        }
    })
    .await
    .expect("settings handoff finishes");

    assert_eq!(engine.settings().appearance, "midnight");
    assert_eq!(engine.settings().shell, "crisp");
    assert_eq!(engine.warm_limits(), (3, 9 * 1024 * 1024));
    let loaded = Settings::load(Some(temp.path()));
    assert_eq!(loaded.appearance, "midnight");
    assert_eq!(loaded.warm_sessions, 3);
    assert!(loaded.favorite_models.contains("provider:model"));

    let mut clamped = engine.settings();
    clamped.warm_sessions = 0;
    clamped.warm_bytes = 1;
    engine.apply_settings(clamped);
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if matches!(updates.recv().await, Ok(EngineUpdate::SettingsApplied { .. })) {
                break;
            }
        }
    })
    .await
    .expect("clamped handoff finishes");
    assert_eq!(engine.warm_limits(), (6, 96 * 1024 * 1024));
    assert_eq!(Settings::load(Some(temp.path())).warm_sessions, 6);
    engine.shutdown_and_wait().await;
}

#[derive(Clone)]
struct TestState {
    events: broadcast::Sender<Value>,
    prompts: Arc<Mutex<Vec<Value>>>,
    prompts_to_fail: Arc<AtomicUsize>,
    replies: Arc<Mutex<Vec<Value>>>,
    message_requests: Arc<AtomicUsize>,
    block_next_history: Arc<AtomicBool>,
    history_with_live_prefix: Arc<AtomicBool>,
    fail_blocked_history: Arc<AtomicBool>,
    history_release: Arc<tokio::sync::Notify>,
    session_deletes: Arc<Mutex<Vec<String>>>,
    deletes_to_fail: Arc<AtomicUsize>,
    switches: Arc<Mutex<Vec<(String, Value)>>>,
    inbox_actions: Arc<Mutex<Vec<(String, Value)>>>,
    inbox_requests: Arc<AtomicUsize>,
    inbox_available: Arc<AtomicBool>,
    steer_to_fail: Arc<AtomicBool>,
    steer_to_conflict: Arc<AtomicBool>,
    provider_keys: Arc<Mutex<Vec<Value>>>,
    provider_removals: Arc<Mutex<Vec<String>>>,
    created_workspaces: Arc<Mutex<Vec<String>>>,
    revert_stages: Arc<Mutex<Vec<Value>>>,
    revert_commits: Arc<AtomicUsize>,
    revert_clears: Arc<AtomicUsize>,
    revert_fail_commit: Arc<AtomicBool>,
    forms: Arc<Mutex<Vec<Value>>>,
    location_forms: Arc<Mutex<Vec<Value>>>,
    form_replies: Arc<Mutex<Vec<Value>>>,
    form_cancels: Arc<Mutex<Vec<String>>>,
    compacts: Arc<AtomicUsize>,
    commands: Arc<Mutex<Vec<Value>>>,
    skill_activations: Arc<Mutex<Vec<String>>>,
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn end_to_end_replay_stream_prompt_and_permission() {
    let (events, _) = broadcast::channel(64);
    let state = TestState {
        events,
        prompts: Arc::default(),
        prompts_to_fail: Arc::default(),
        replies: Arc::default(),
        message_requests: Arc::default(),
        block_next_history: Arc::default(),
        history_with_live_prefix: Arc::default(),
        fail_blocked_history: Arc::default(),
        history_release: Arc::default(),
        session_deletes: Arc::default(),
        deletes_to_fail: Arc::new(AtomicUsize::new(1)),
        switches: Arc::default(),
        inbox_actions: Arc::default(),
        inbox_requests: Arc::default(),
        inbox_available: Arc::default(),
        steer_to_fail: Arc::default(),
        steer_to_conflict: Arc::default(),
        provider_keys: Arc::default(),
        provider_removals: Arc::default(),
        created_workspaces: Arc::default(),
        revert_stages: Arc::default(),
        revert_commits: Arc::default(),
        revert_clears: Arc::default(),
        revert_fail_commit: Arc::default(),
        forms: Arc::new(Mutex::new(vec![json!({
            "id":"form_fixture",
            "title":"Fixture form",
            "fields":[
                {"key":"name","type":"string","title":"Name","required":true},
                {"key":"targets","type":"multiselect","options":[{"value":"a","label":"A"}]},
                {"key":"enabled","type":"boolean","default":false}
            ]
        })])),
        form_replies: Arc::default(),
        form_cancels: Arc::default(),
        location_forms: Arc::new(Mutex::new(vec![json!({
            "id":"form_global",
            "sessionID":"global",
            "title":"Location form",
            "fields":[{"key":"choice","type":"string","required":true}]
        })])),
        compacts: Arc::default(),
        commands: Arc::default(),
        skill_activations: Arc::default(),
    };
    let app = Router::new()
        .route("/api/info", get(info))
        .route("/api/session", get(sessions).post(create_workspace))
        .route("/api/session/{id}", get(session).delete(remove_session))
        .route("/api/session/{id}/message", get(messages))
        .route("/api/session/{id}/prompt", post(prompt))
        .route("/api/session/{id}/interrupt", post(interrupt))
        .route("/api/session/{id}/revert/stage", post(stage_revert))
        .route("/api/session/{id}/revert/commit", post(commit_revert))
        .route("/api/session/{id}/revert", delete(clear_revert))
        .route("/api/session/{id}/form", get(list_forms))
        .route("/api/form", get(list_location_forms))
        .route("/api/session/{id}/form/{fid}/reply", post(reply_form))
        .route("/api/session/{id}/form/{fid}", delete(cancel_form))
        .route("/api/session/{id}/compact", post(compact_session))
        .route("/api/session/{id}/command", post(run_command))
        .route("/api/skill", get(list_skills))
        .route("/api/command", get(list_commands))
        .route("/api/fs/find", get(find_files))
        .route(
            "/api/experimental/session/{id}/skill",
            post(activate_skill),
        )
        .route("/api/session/{id}/permission/{rid}/reply", post(reply))
        .route("/api/permission/request", get(permissions))
        .route("/api/model", get(models))
        .route("/api/model/default", get(default_model))
        .route("/api/agent", get(agents))
        .route("/api/integration", get(integrations))
        .route("/api/credential/{id}", delete(remove_provider_credential))
        .route(
            "/api/integration/{id}/connect/key",
            post(connect_provider_key),
        )
        .route("/api/session/{id}/model", post(switch_model))
        .route("/api/session/{id}/agent", post(switch_agent))
        .route("/api/session/{id}/inbox", get(inbox))
        .route(
            "/api/session/{id}/inbox/{iid}",
            delete(cancel_inbox).patch(steer_inbox),
        )
        .route("/api/event", get(event_stream))
        .with_state(state.clone());

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let temp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all("/tmp/vela-test").unwrap();
    std::fs::write("/tmp/vela-test/README.md", "# test\n").unwrap();
    std::fs::create_dir(temp.path().join("opencode")).unwrap();
    let service_file = temp.path().join("opencode/service.json");
    std::fs::write(
        &service_file,
        serde_json::to_vec(&json!({
            "url": format!("http://{address}"),
            "pid": 4242,
            "version": "2.1.4"
        }))
        .unwrap(),
    )
    .unwrap();

    let fake_cli = temp.path().join("opencode-fixture");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(
            &fake_cli,
            "#!/bin/sh\nsleep 0.1\nprintf 'opencode v2.1.4\\n'\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake_cli, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let config = EngineConfig {
        warm_sessions: 2,
        warm_bytes: 8 * 1024 * 1024,
        data_dir: Some(temp.path().to_path_buf()),
        service_file: Some(service_file),
        opencode_binary: Some(fake_cli),
        dsh_binary: Some(temp.path().join("missing-dsh")),
    };
    let engine = Engine::spawn(config, &tokio::runtime::Handle::current());
    let mut updates = engine.subscribe();
    wait_for(Duration::from_secs(10), || {
        engine.connection() == vela_engine::ConnectionState::Ready
    })
    .await;

    // Initial list must arrive from the engine, not just from a UI poll.
    let mut saw_sessions = false;
    for _ in 0..50 {
        if let Ok(update) = updates.try_recv()
            && matches!(update, EngineUpdate::Sessions)
        {
            saw_sessions = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(saw_sessions, "engine should publish the session index");

    engine.open_session("ses_test");
    wait_for(Duration::from_secs(5), || {
        engine
            .view("ses_test")
            .is_some_and(|view| view.blocks().len() >= 2)
    })
    .await;
    let view = engine.view("ses_test").unwrap();
    let blocks = view.blocks();
    assert_eq!(blocks[0].text.as_ref(), "hello from replay");
    assert_eq!(blocks[1].text.as_ref(), "assistant replay");
    // The reopened transcript also seeds Source's replayed todo list.
    let todos = engine.todos("ses_test");
    assert_eq!(
        todos
            .iter()
            .map(|todo| (todo.content.as_str(), todo.status.as_str()))
            .collect::<Vec<_>>(),
        vec![("Replay todos", "completed"), ("Show dock", "in_progress")]
    );
    assert_eq!(todos[0].id, "t1");
    assert_eq!(todos[0].priority, "high");

    // Standalone external documents read outside the workspace root without
    // creating workspace recovery beside the file.
    let external = temp.path().join("standalone 界 🌍.txt");
    std::fs::write(&external, "outside bytes\n").unwrap();
    let mut external_updates = engine.subscribe();
    engine.read_document(
        7001,
        vela_core::document::DocumentKey::in_workspace(
            "standalone-scope".into(),
            temp.path().to_string_lossy().into_owned(),
            external.to_string_lossy().into_owned(),
        ),
    );
    let external_content = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let EngineUpdate::FileContent {
                request_id: 7001,
                content,
                error,
                ..
            } = external_updates.recv().await.unwrap()
            {
                break (content, error);
            }
        }
    })
    .await
    .expect("standalone read did not complete");
    assert_eq!(external_content.0.as_deref(), Some("outside bytes\n"));
    assert_eq!(external_content.1, None);
    assert!(!temp.path().join(".vela-recovery").exists());

    // Revert stages with files, commits, then reloads the authoritative history.
    let before_revert_history = state.message_requests.load(Ordering::SeqCst);
    let mut revert_updates = engine.subscribe();
    engine.revert_session(7002, "ses_test", "user-1");
    let revert_error = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let EngineUpdate::RevertFinished {
                request_id: 7002,
                error,
                ..
            } = revert_updates.recv().await.unwrap()
            {
                break error;
            }
        }
    })
    .await
    .expect("revert did not finish");
    assert_eq!(revert_error, None);
    assert_eq!(state.revert_commits.load(Ordering::SeqCst), 1);
    assert_eq!(state.revert_clears.load(Ordering::SeqCst), 0);
    assert_eq!(
        state.revert_stages.lock().unwrap()[0],
        json!({"messageID":"user-1","files":true})
    );
    wait_for(Duration::from_secs(3), || {
        state.message_requests.load(Ordering::SeqCst) > before_revert_history
    })
    .await;

    // A commit failure retains the staged boundary and announces it so the UI
    // can offer Commit undo/Discard instead of silently clearing the stage.
    state.revert_fail_commit.store(true, Ordering::SeqCst);
    let mut revert_failure_updates = engine.subscribe();
    engine.revert_session(7003, "ses_test", "user-2");
    let (revert_failure, staged_seen) = tokio::time::timeout(Duration::from_secs(5), async {
        let mut staged_seen = false;
        loop {
            match revert_failure_updates.recv().await.unwrap() {
                EngineUpdate::RevertStaged { session_id } if session_id == "ses_test" => {
                    staged_seen = true;
                }
                EngineUpdate::RevertFinished {
                    request_id: 7003,
                    error,
                    ..
                } => break (error, staged_seen),
                _ => {}
            }
        }
    })
    .await
    .expect("failed revert did not finish");
    assert!(revert_failure.is_some());
    assert!(staged_seen);
    assert_eq!(state.revert_clears.load(Ordering::SeqCst), 0);
    state.revert_fail_commit.store(false, Ordering::SeqCst);

    // Commit undo consumes the retained stage without clearing it first.
    let mut commit_updates = engine.subscribe();
    engine.commit_revert(7004, "ses_test");
    let commit_error = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let EngineUpdate::RevertFinished {
                request_id: 7004,
                error,
                ..
            } = commit_updates.recv().await.unwrap()
            {
                break error;
            }
        }
    })
    .await
    .expect("staged revert commit did not finish");
    assert_eq!(commit_error, None);
    assert_eq!(state.revert_clears.load(Ordering::SeqCst), 0);

    // Discard remains available for a staged boundary and clears it explicitly.
    state.revert_fail_commit.store(true, Ordering::SeqCst);
    let mut discard_stage_updates = engine.subscribe();
    engine.revert_session(7005, "ses_test", "user-3");
    let discard_stage_error = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let EngineUpdate::RevertFinished {
                request_id: 7005,
                error,
                ..
            } = discard_stage_updates.recv().await.unwrap()
            {
                break error;
            }
        }
    })
    .await
    .expect("discard setup revert did not finish");
    assert!(discard_stage_error.is_some());
    state.revert_fail_commit.store(false, Ordering::SeqCst);
    let mut discard_updates = engine.subscribe();
    engine.clear_revert(7006, "ses_test");
    let discard_error = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let EngineUpdate::RevertFinished {
                request_id: 7006,
                error,
                ..
            } = discard_updates.recv().await.unwrap()
            {
                break error;
            }
        }
    })
    .await
    .expect("staged revert discard did not finish");
    assert_eq!(discard_error, None);
    assert_eq!(state.revert_clears.load(Ordering::SeqCst), 1);

    // Pending forms are normalized from the session endpoint and replies use the
    // exact `answer` object expected by the runtime.
    let mut form_updates = engine.subscribe();
    engine.refresh_forms("ses_test");
    let forms = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let EngineUpdate::Forms {
                session_id,
                forms,
                error,
            } = form_updates.recv().await.unwrap()
                && session_id == "ses_test"
            {
                break (forms, error);
            }
        }
    })
    .await
    .expect("forms refresh did not finish");
    assert_eq!(forms.1, None);
    assert_eq!(forms.0.len(), 2);
    assert_eq!(forms.0[0].fields[0].key, "name");
    assert!(forms.0[0].fields[0].required);
    assert_eq!(forms.0[0].fields[1].options[0].value, "a");
    assert_eq!(forms.0[0].fields[2].default, Some(json!(false)));
    assert_eq!(forms.0[1].id, "form_global");
    assert_eq!(forms.0[1].session_id, "global");

    let answers = json!({"name":"api","targets":["a"],"enabled":true})
        .as_object()
        .unwrap()
        .clone();
    engine.reply_form(7004, "ses_test", "ses_test", "form_fixture", answers);
    let form_finished = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let EngineUpdate::FormFinished {
                request_id: 7004,
                error,
                ..
            } = form_updates.recv().await.unwrap()
            {
                break error;
            }
        }
    })
    .await
    .expect("form reply did not finish");
    assert_eq!(form_finished, None);
    wait_for(Duration::from_secs(3), || {
        state.form_replies.lock().unwrap().len() == 1
    })
    .await;
    let reply = state.form_replies.lock().unwrap()[0].clone();
    assert_eq!(reply["formID"], "form_fixture");
    assert_eq!(
        reply["body"],
        json!({"answer":{"name":"api","targets":["a"],"enabled":true}})
    );
    assert_eq!(reply["directory"], Value::Null);

    // Location-global forms are attributed as global and replies carry the
    // encoded owning directory header.
    let global_answers = json!({"choice":"yes"}).as_object().unwrap().clone();
    engine.reply_form(7006, "ses_test", "global", "form_global", global_answers);
    let global_finished = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let EngineUpdate::FormFinished {
                request_id: 7006,
                error,
                ..
            } = form_updates.recv().await.unwrap()
            {
                break error;
            }
        }
    })
    .await
    .expect("global form reply did not finish");
    assert_eq!(global_finished, None);
    wait_for(Duration::from_secs(3), || {
        state.form_replies.lock().unwrap().len() == 2
    })
    .await;
    let global_reply = state.form_replies.lock().unwrap()[1].clone();
    assert_eq!(global_reply["formID"], "form_global");
    assert_eq!(
        global_reply["directory"],
        "%2Ftmp%2Fvela-test"
    );

    // Slash commands route built-ins, runtime commands and skills separately.
    let mut slash_updates = engine.subscribe();
    engine.run_slash_command(7007, "ses_test", "compact", "");
    engine.run_slash_command(7008, "ses_test", "deploy", "prod");
    engine.run_slash_command(7009, "ses_test", "review", "");
    let mut finished = [false; 3];
    tokio::time::timeout(Duration::from_secs(5), async {
        while finished.iter().any(|done| !done) {
            if let EngineUpdate::SlashCommandFinished {
                request_id,
                error,
                ..
            } = slash_updates.recv().await.unwrap()
            {
                assert_eq!(error, None);
                if (7007..=7009).contains(&request_id) {
                    finished[(request_id - 7007) as usize] = true;
                }
            }
        }
    })
    .await
    .expect("slash commands did not finish");
    assert_eq!(state.compacts.load(Ordering::SeqCst), 1);
    wait_for(Duration::from_secs(3), || {
        state.commands.lock().unwrap().len() == 1
            && state.skill_activations.lock().unwrap().len() == 1
    })
    .await;
    assert_eq!(
        state.commands.lock().unwrap()[0],
        json!({"name":"deploy","text":"prod"})
    );
    assert_eq!(
        state.skill_activations.lock().unwrap().as_slice(),
        ["skill_review"]
    );

    let mut catalog_updates = engine.subscribe();
    engine.refresh_commands("ses_test");
    let catalog = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let EngineUpdate::CommandCatalog {
                session_id,
                commands,
                error,
            } = catalog_updates.recv().await.unwrap()
                && session_id == "ses_test"
            {
                break (commands, error);
            }
        }
    })
    .await
    .expect("command catalog did not finish");
    assert_eq!(catalog.1, None);
    let names = catalog
        .0
        .iter()
        .map(|item| item.name.as_str())
        .collect::<Vec<_>>();
    assert_eq!(names, ["compact", "compress", "deploy", "review"]);

    let mut reference_updates = engine.subscribe();
    engine.find_references(7010, "ses_test", "ma");
    let references = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let EngineUpdate::References {
                request_id: 7010,
                files,
                error,
                ..
            } = reference_updates.recv().await.unwrap()
            {
                break (files, error);
            }
        }
    })
    .await
    .expect("reference search did not finish");
    assert_eq!(references.1, None);
    assert_eq!(references.0, ["src/main.rs", "README.md"]);

    engine.cancel_form(7005, "ses_test", "ses_test", "form_fixture");
    let cancel_finished = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let EngineUpdate::FormFinished {
                request_id: 7005,
                error,
                ..
            } = form_updates.recv().await.unwrap()
            {
                break error;
            }
        }
    })
    .await
    .expect("form cancel did not finish");
    assert_eq!(cancel_finished, None);
    wait_for(Duration::from_secs(3), || {
        state.form_cancels.lock().unwrap().as_slice() == ["form_fixture"]
    })
    .await;

    // Live delta updates must append to the authoritative replay part.
    state
        .events
        .send(json!({
            "type": "session.text.delta",
            "data": {
                "sessionID": "ses_test",
                "assistantMessageID": "msg_a",
                "ordinal": 0,
                "delta": " + live"
            }
        }))
        .unwrap();
    wait_for(Duration::from_secs(5), || {
        engine.view("ses_test").is_some_and(|view| {
            view.blocks()
                .iter()
                .any(|block| block.text.contains("+ live"))
        })
    })
    .await;

    engine.queue_prompt("ses_test", "ship it");
    wait_for(Duration::from_secs(5), || {
        state.prompts.lock().unwrap().len() == 1
    })
    .await;
    let sent = state.prompts.lock().unwrap()[0].clone();
    assert_eq!(sent["text"], "ship it");
    assert_eq!(sent["delivery"], "queue");
    assert!(
        engine.view("ses_test").is_some_and(|view| {
            view.blocks().iter().all(|block| {
                block.text.as_ref() != "ship it" || !block.message_id.starts_with("local:")
            })
        }),
        "a queued prompt must not appear in the transcript before runtime delivery"
    );
    // Settle the queued item through the real inbox lifecycle so the later
    // immediate-prompt assertion has no pending queue to join.
    state
        .events
        .send(json!({
            "type": "session.inbox.enqueued",
            "data": {
                "sessionID": "ses_test",
                "inboxID": "ship-inbox",
                "delivery": "queue",
                "item": {
                    "id": "ship-inbox",
                    "type": "user",
                    "delivery": "queue",
                    "payload": { "text": "ship it" }
                }
            }
        }))
        .unwrap();
    state
        .events
        .send(json!({
            "type": "session.inbox.delivered",
            "data": { "sessionID": "ses_test", "inboxID": "ship-inbox" }
        }))
        .unwrap();
    wait_for(Duration::from_secs(5), || {
        engine.view("ses_test").is_some_and(|view| {
            view.blocks().iter().any(|block| {
                block.kind == BlockKind::User
                    && block.message_id.as_ref() == "ship-inbox"
                    && block.text.as_ref() == "ship it"
            })
        })
    })
    .await;

    engine.prompt("ses_test", "send now");
    wait_for(Duration::from_secs(5), || {
        state.prompts.lock().unwrap().len() == 2
    })
    .await;
    let immediate = state.prompts.lock().unwrap()[1].clone();
    assert_eq!(immediate["text"], "send now");
    assert!(immediate.get("delivery").is_none());
    wait_for(Duration::from_secs(5), || {
        engine.view("ses_test").is_some_and(|view| {
            view.blocks().iter().any(|block| {
                block.kind == BlockKind::User
                    && block.message_id.starts_with("local:")
                    && block.text.as_ref() == "send now"
            })
        })
    })
    .await;

    // Staged paths must survive both immediate file-only delivery and queueing.
    let attached = temp.path().join("Unicode 🌍.png");
    std::fs::write(&attached, b"disposable attachment").unwrap();
    let attached_uri = url::Url::from_file_path(&attached).unwrap().to_string();
    for queued in [false, true] {
        let expected_count = if queued { 4 } else { 3 };
        engine.prompt_with_files(
            "ses_test",
            "",
            vec![vela_opencode::PromptFile {
                path: attached.to_string_lossy().into_owned(),
                name: None,
                mention: None,
            }],
            queued,
        );
        wait_for(Duration::from_secs(5), || {
            state.prompts.lock().unwrap().len() == expected_count
        })
        .await;
        let sent = state.prompts.lock().unwrap()[expected_count - 1].clone();
        assert_eq!(sent["text"], "");
        assert_eq!(sent["files"][0]["uri"], attached_uri);
        assert_eq!(sent["files"][0]["name"], "Unicode 🌍.png");
        assert!(sent["files"][0].get("path").is_none());
        assert_eq!(
            sent.get("delivery").and_then(Value::as_str),
            queued.then_some("queue")
        );
    }
    // Settle the file-only queued prompt through the inbox lifecycle so the
    // later recovery prompts run without a pending queue ahead of them.
    let before = state.inbox_requests.load(Ordering::SeqCst);
    state
        .events
        .send(json!({
            "type": "session.inbox.enqueued",
            "data": {
                "sessionID": "ses_test",
                "inboxID": "queued-files",
                "delivery": "queue",
                "item": {
                    "id": "queued-files",
                    "type": "user",
                    "delivery": "queue",
                    "payload": { "text": "" }
                }
            }
        }))
        .unwrap();
    state
        .events
        .send(json!({
            "type": "session.inbox.cancelled",
            "data": { "sessionID": "ses_test", "inboxID": "queued-files" }
        }))
        .unwrap();
    wait_for(Duration::from_secs(5), || {
        state.inbox_requests.load(Ordering::SeqCst) > before
    })
    .await;

    // Failed queue delivery must recover the complete prompt durably, with no
    // cross-workspace leakage, then remove it only after a successful retry.
    state.prompts_to_fail.store(1, Ordering::SeqCst);
    engine.prompt_with_files(
        "ses_test",
        "Recover this\n🌍",
        vec![vela_opencode::PromptFile {
            path: attached.to_string_lossy().into_owned(),
            name: None,
            mention: None,
        }],
        true,
    );
    wait_for(Duration::from_secs(5), || {
        !engine.local_queue("/tmp/vela-test", "ses_test").is_empty()
    })
    .await;
    let recovered = engine.local_queue("/tmp/vela-test", "ses_test");
    assert_eq!(recovered[0].text, "Recover this\n🌍");
    assert_eq!(recovered[0].files[0].path, attached.to_string_lossy());
    assert!(engine.local_queue("/other", "ses_test").is_empty());
    let disk = std::fs::read_to_string(temp.path().join("message-queues.json")).unwrap();
    assert!(disk.contains("Unicode 🌍.png"));
    let count = state.prompts.lock().unwrap().len();
    state.prompts_to_fail.store(1, Ordering::SeqCst);
    engine.retry_queued(
        "/tmp/vela-test".into(),
        "ses_test".into(),
        recovered[0].id.clone(),
    );
    wait_for(Duration::from_secs(5), || {
        state.prompts.lock().unwrap().len() == count + 1
            && !engine.local_queue("/tmp/vela-test", "ses_test").is_empty()
    })
    .await;
    let retry_id = engine.local_queue("/tmp/vela-test", "ses_test")[0]
        .id
        .clone();
    assert_eq!(
        engine.local_queue("/tmp/vela-test", "ses_test")[0].files[0].path,
        recovered[0].files[0].path
    );
    engine.retry_queued("/tmp/vela-test".into(), "ses_test".into(), retry_id);
    wait_for(Duration::from_secs(5), || {
        state.prompts.lock().unwrap().len() == count + 2
            && engine.local_queue("/tmp/vela-test", "ses_test").is_empty()
    })
    .await;
    let retry = state.prompts.lock().unwrap().last().unwrap().clone();
    assert_eq!(retry["text"], "Recover this\n🌍");
    assert_eq!(retry["files"][0]["uri"], attached_uri);
    assert!(retry.get("delivery").is_none());

    // Failed steer delivery must also fall back to the durable local queue and
    // retry as a normal immediate prompt.
    state.prompts_to_fail.store(1, Ordering::SeqCst);
    let steer_count = state.prompts.lock().unwrap().len();
    engine.prompt_with_behavior(
        "ses_test",
        "Steer recovery",
        vec![vela_opencode::PromptFile {
            path: attached.to_string_lossy().into_owned(),
            name: None,
            mention: None,
        }],
        Some(vela_engine::message_queue::FollowUpBehavior::Steer),
    );
    wait_for(Duration::from_secs(5), || {
        state.prompts.lock().unwrap().len() == steer_count + 1
            && !engine.local_queue("/tmp/vela-test", "ses_test").is_empty()
    })
    .await;
    let steer = state.prompts.lock().unwrap().last().unwrap().clone();
    assert_eq!(steer["text"], "Steer recovery");
    assert_eq!(steer["delivery"], "steer");
    let steered = engine.local_queue("/tmp/vela-test", "ses_test");
    assert_eq!(steered.len(), 1);
    assert_eq!(steered[0].text, "Steer recovery");
    assert_eq!(steered[0].files[0].path, attached.to_string_lossy());
    state.prompts_to_fail.store(1, Ordering::SeqCst);
    engine.retry_queued(
        "/tmp/vela-test".into(),
        "ses_test".into(),
        steered[0].id.clone(),
    );
    wait_for(Duration::from_secs(5), || {
        state.prompts.lock().unwrap().len() == steer_count + 2
            && !engine.local_queue("/tmp/vela-test", "ses_test").is_empty()
    })
    .await;
    let steered_retry_id = engine.local_queue("/tmp/vela-test", "ses_test")[0]
        .id
        .clone();
    engine.retry_queued(
        "/tmp/vela-test".into(),
        "ses_test".into(),
        steered_retry_id,
    );
    wait_for(Duration::from_secs(5), || {
        state.prompts.lock().unwrap().len() == steer_count + 3
            && engine.local_queue("/tmp/vela-test", "ses_test").is_empty()
    })
    .await;
    let steer_retry = state.prompts.lock().unwrap().last().unwrap().clone();
    assert_eq!(steer_retry["text"], "Steer recovery");
    assert_eq!(steer_retry["files"][0]["uri"], attached_uri);
    assert!(steer_retry.get("delivery").is_none());

    // Current V2 execution lifecycle events may arrive before any step event.
    // They must drive the public view used by the composer's Send/Stop state.
    for (event_type, expected) in [
        (
            "session.execution.succeeded",
            vela_core::session::SessionPhase::Idle,
        ),
        (
            "session.execution.started",
            vela_core::session::SessionPhase::Busy,
        ),
        (
            // A stop ends the turn normally; the session returns to idle
            // rather than flagging an error state in the UI.
            "session.execution.interrupted",
            vela_core::session::SessionPhase::Idle,
        ),
        (
            "session.execution.succeeded",
            vela_core::session::SessionPhase::Idle,
        ),
    ] {
        state
            .events
            .send(json!({"type": event_type, "data": {"sessionID":"ses_test"}}))
            .unwrap();
        wait_for(Duration::from_secs(5), || {
            engine
                .view("ses_test")
                .is_some_and(|view| view.phase() == expected)
        })
        .await;
    }

    // Retry and failure records must reach the same retained transcript used
    // by the UI, and clear both the retry notice and Stop state on failure.
    for (kind, data) in [
        (
            "session.step.started",
            json!({"sessionID":"ses_test","assistantMessageID":"lifecycle"}),
        ),
        (
            "session.text.delta",
            json!({"sessionID":"ses_test","assistantMessageID":"lifecycle","ordinal":0,"delta":"Partial response"}),
        ),
        (
            "session.retry.scheduled",
            json!({"sessionID":"ses_test","assistantMessageID":"lifecycle","attempt":2,"at":9999999999999i64,
            "error":{"code":"provider.limit","message":"Try later"}}),
        ),
    ] {
        state.events.send(json!({"type":kind,"data":data})).unwrap();
    }
    wait_for(Duration::from_secs(5), || {
        engine.view("ses_test").unwrap().phase() == vela_core::session::SessionPhase::Retry
    })
    .await;
    let view = engine.view("ses_test").unwrap();
    view.with_transcript(|transcript| {
        let retry = transcript
            .message("lifecycle")
            .unwrap()
            .retry
            .as_ref()
            .unwrap();
        assert_eq!(retry.next, Some(9999999999999));
        assert_eq!(retry.message, "[PROVIDER.LIMIT] Try later");
    });
    state.events.send(json!({"type":"session.step.failed","data":{"sessionID":"ses_test","assistantMessageID":"lifecycle",
        "error":{"code":"provider.failed","message":"Failure fixture"}}})).unwrap();
    wait_for(Duration::from_secs(5), || {
        view.phase() == vela_core::session::SessionPhase::Error
    })
    .await;
    view.with_transcript(|transcript| {
        let message = transcript.message("lifecycle").unwrap();
        assert!(message.retry.is_none());
        assert!(message.completed_at.is_some());
        assert_eq!(
            message.error.as_deref(),
            Some("[PROVIDER.FAILED] Failure fixture")
        );
    });
    let blocks = view.blocks();
    assert!(
        !blocks
            .iter()
            .any(|block| block.kind == vela_core::transcript::BlockKind::Retry)
    );
    assert!(blocks.iter().any(
        |block| block.kind == vela_core::transcript::BlockKind::Error
            && block.text.as_ref() == "[PROVIDER.FAILED] Failure fixture"
    ));
    state
        .events
        .send(json!({"type":"session.execution.succeeded","data":{"sessionID":"ses_test"}}))
        .unwrap();
    wait_for(Duration::from_secs(5), || {
        view.phase() == vela_core::session::SessionPhase::Idle
    })
    .await;

    state.events.send(json!({"type":"session.step.started","data":{"sessionID":"ses_test","assistantMessageID":"idle-settlement"}})).unwrap();
    state.events.send(json!({"type":"session.text.delta","data":{"sessionID":"ses_test","assistantMessageID":"idle-settlement","ordinal":0,"delta":"Quiet incomplete response"}})).unwrap();
    state.events.send(json!({"type":"session.status","data":{"sessionID":"ses_test","status":{"type":"idle"}}})).unwrap();
    wait_for(Duration::from_secs(5), || {
        view.with_transcript(|transcript| {
            transcript
                .message("idle-settlement")
                .is_some_and(|message| message.completed_at.is_some())
        })
    })
    .await;
    assert_eq!(view.phase(), vela_core::session::SessionPhase::Idle);

    let mut permission_events = engine.subscribe();
    state
        .events
        .send(json!({
            "type": "permission.asked",
            "data": {
                "id": "req_1",
                "sessionID": "ses_test",
                "action": "bash",
                "resources": ["git status"]
            }
        }))
        .unwrap();
    wait_for(Duration::from_secs(5), || {
        engine.permissions("ses_test").len() == 1
    })
    .await;
    let mut new_requests = 0;
    wait_for(Duration::from_secs(5), || {
        while let Ok(update) = permission_events.try_recv() {
            if let EngineUpdate::PermissionAsked(request) = update {
                assert_eq!(request.id, "req_1");
                assert_eq!(request.session_id, "ses_test");
                new_requests += 1;
            }
        }
        new_requests == 1
    })
    .await;
    state
        .events
        .send(json!({"type":"permission.asked", "data": {
            "id":"req_1", "sessionID":"ses_test", "action":"bash", "resources":["updated duplicate"]
        }}))
        .unwrap();
    wait_for(Duration::from_secs(5), || {
        engine
            .permissions("ses_test")
            .first()
            .is_some_and(|request| request.resources == ["updated duplicate"])
    })
    .await;
    while let Ok(update) = permission_events.try_recv() {
        assert!(
            !matches!(update, EngineUpdate::PermissionAsked(_)),
            "a repeated pending request must not trigger automatic approval twice"
        );
    }

    engine.reply_permission(
        "ses_test",
        "req_1",
        vela_opencode::client::PermissionReply::Allow,
    );
    wait_for(Duration::from_secs(5), || {
        state.replies.lock().unwrap().len() == 1
    })
    .await;
    assert_eq!(state.replies.lock().unwrap()[0]["decision"], "allow");

    // A terminal execution event immediately clears busy state.
    state
        .events
        .send(json!({
            "type": "session.execution.succeeded",
            "data": { "sessionID": "ses_test" }
        }))
        .unwrap();
    wait_for(Duration::from_secs(5), || {
        engine
            .view("ses_test")
            .is_some_and(|view| view.phase() == vela_core::session::SessionPhase::Idle)
    })
    .await;

    // Warm navigation: closing retains the transcript, and reopening promotes
    // it synchronously. Background terminal events must update the warm copy,
    // not reopen a closed view.
    let loaded = engine.view("ses_test").expect("loaded view");
    assert!(loaded.blocks().len() >= 2);
    engine.close_session("ses_test");
    wait_for(Duration::from_secs(5), || engine.view("ses_test").is_none()).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        engine.view("ses_test").is_none(),
        "a warm session must not be reopened by background events"
    );
    engine.open_session("ses_test");
    wait_for(Duration::from_secs(2), || {
        engine
            .view("ses_test")
            .is_some_and(|view| view.blocks().len() >= 2)
    })
    .await;
    let promoted = engine.view("ses_test").unwrap();
    assert!(
        promoted
            .blocks()
            .iter()
            .any(|block| block.text.contains("assistant replay"))
    );
    let requests_before = state.message_requests.load(Ordering::SeqCst);
    engine.open_session("ses_test");
    wait_for(Duration::from_secs(2), || {
        engine
            .view("ses_test")
            .is_some_and(|view| view.blocks().len() >= 2)
    })
    .await;
    let promoted = engine.view("ses_test").unwrap();
    assert!(
        promoted
            .blocks()
            .iter()
            .any(|block| block.text.contains("assistant replay"))
    );
    // Reconciliation may run, but it must not be required for the retained
    // transcript to be visible.
    let _ = requests_before;

    // Confined file access through the engine command boundary.
    let mut listing_updates = engine.subscribe();
    engine.list_dir(1, "ses_test", "");
    wait_for(Duration::from_secs(5), || {
        std::fs::read_to_string("/tmp/vela-test/README.md").is_ok()
    })
    .await;
    let mut listed = false;
    for _ in 0..50 {
        if let Ok(EngineUpdate::Directory { entries, .. }) = listing_updates.try_recv() {
            listed = entries.iter().any(|entry| entry.name == "README.md");
            if listed {
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(listed, "file listing should include README.md");
    engine.read_file(2, "ses_test", "README.md");
    wait_for(Duration::from_secs(5), || {
        let mut found = false;
        while let Ok(update) = updates.try_recv() {
            if let EngineUpdate::FileContent { content, .. } = update
                && content.as_deref() == Some("# test\n")
            {
                found = true;
            }
        }
        found
    })
    .await;
    // Create operations acknowledge scope failures and collisions, not just success.
    let create_sandbox = tempfile::tempdir_in("/tmp/vela-test").unwrap();
    let parent = create_sandbox
        .path()
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    let mut create_updates = engine.subscribe();
    for (id, request_parent, name, is_dir, workspace, succeeds) in [
        (
            8000,
            parent.clone(),
            "new folder",
            true,
            "/tmp/vela-test",
            true,
        ),
        (
            8001,
            format!("{parent}/new folder"),
            "界🌍.txt",
            false,
            "/tmp/vela-test",
            true,
        ),
        (
            8002,
            format!("{parent}/new folder"),
            "界🌍.txt",
            false,
            "/tmp/vela-test",
            false,
        ),
        (
            8003,
            parent.clone(),
            "wrong-scope.txt",
            false,
            "/tmp/other-workspace",
            false,
        ),
    ] {
        engine.create_entry(vela_engine::files::CreateEntryRequest {
            id,
            session: "ses_test".into(),
            workspace: workspace.into(),
            parent: request_parent,
            name: name.into(),
            is_dir,
        });
        let (rel, error) = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if let EngineUpdate::EntryCreated {
                    request,
                    rel,
                    error,
                } = create_updates.recv().await.unwrap()
                    && request.id == id
                {
                    break (rel, error);
                }
            }
        })
        .await
        .expect("create operation never acknowledged");
        assert_eq!(error.is_none(), succeeds, "{id}: {error:?}");
        assert_eq!(rel.is_some(), succeeds);
        if id == 8001 {
            std::fs::write(
                create_sandbox.path().join("new folder/界🌍.txt"),
                "retain existing source",
            )
            .unwrap();
        }
    }
    assert_eq!(
        std::fs::read_to_string(create_sandbox.path().join("new folder/界🌍.txt")).unwrap(),
        "retain existing source"
    );
    assert!(!create_sandbox.path().join("wrong-scope.txt").exists());
    let mut rename_updates = engine.subscribe();
    let old = format!("{parent}/new folder/界🌍.txt");
    let renamed = format!("{parent}/new folder/renamed.txt");
    std::fs::write(
        create_sandbox.path().join("new folder/occupied.txt"),
        "do not replace",
    )
    .unwrap();
    let mut rename_read = engine.subscribe();
    engine.read_file(8099, "ses_test", old.clone());
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let EngineUpdate::FileContent {
                request_id: 8099,
                content,
                ..
            } = rename_read.recv().await.unwrap()
            {
                assert_eq!(content.as_deref(), Some("retain existing source"));
                break;
            }
        }
    })
    .await
    .unwrap();
    for (id, rel, name, workspace, succeeds) in [
        (8100, old.clone(), "renamed.txt", "/tmp/vela-test", true),
        (
            8101,
            renamed.clone(),
            "occupied.txt",
            "/tmp/vela-test",
            false,
        ),
        (
            8102,
            renamed.clone(),
            "wrong.txt",
            "/tmp/other-workspace",
            false,
        ),
        (
            8103,
            format!("{parent}/new folder"),
            "moved folder",
            "/tmp/vela-test",
            true,
        ),
    ] {
        engine.rename_entry(vela_engine::files::RenameEntryRequest {
            id,
            target_parent: None,
            session: "ses_test".into(),
            workspace: workspace.into(),
            rel,
            name: name.into(),
        });
        let (new_rel, snapshots, error) = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if let EngineUpdate::EntryRenamed {
                    request,
                    new_rel,
                    snapshots,
                    error,
                } = rename_updates.recv().await.unwrap()
                    && request.id == id
                {
                    break (new_rel, snapshots, error);
                }
            }
        })
        .await
        .expect("rename operation never acknowledged");
        assert_eq!(error.is_none(), succeeds, "{id}: {error:?}");
        assert_eq!(new_rel.is_some(), succeeds);
        if id == 8100 || id == 8103 {
            assert_eq!(snapshots.len(), 1);
            assert!(snapshots[0].source_unchanged);
            assert_eq!(
                snapshots[0].change.content.as_deref(),
                Some("retain existing source")
            );
        }
    }
    assert_eq!(
        std::fs::read_to_string(create_sandbox.path().join("moved folder/renamed.txt")).unwrap(),
        "retain existing source"
    );
    assert_eq!(
        std::fs::read_to_string(create_sandbox.path().join("moved folder/occupied.txt")).unwrap(),
        "do not replace"
    );
    assert!(!create_sandbox.path().join("new folder").exists());

    for (id, rel, destination, scope, succeeds) in [
        (
            8200,
            format!("{parent}/moved folder/renamed.txt"),
            parent.clone(),
            "/tmp/vela-test",
            true,
        ),
        (
            8201,
            format!("{parent}/renamed.txt"),
            parent.clone(),
            "/tmp/vela-test",
            false,
        ),
        (
            8202,
            format!("{parent}/renamed.txt"),
            format!("{parent}/moved folder"),
            "/tmp/other-workspace",
            false,
        ),
        (
            8203,
            format!("{parent}/renamed.txt"),
            format!("{parent}/moved folder"),
            "/tmp/vela-test",
            true,
        ),
    ] {
        engine.rename_entry(vela_engine::files::RenameEntryRequest {
            id,
            target_parent: Some(destination),
            session: "ses_test".into(),
            workspace: scope.into(),
            rel,
            name: "ignored-for-move".into(),
        });
        let (new_rel, snapshots, error) = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if let EngineUpdate::EntryRenamed {
                    request,
                    new_rel,
                    snapshots,
                    error,
                } = rename_updates.recv().await.unwrap()
                    && request.id == id
                {
                    break (new_rel, snapshots, error);
                }
            }
        })
        .await
        .expect("move operation never acknowledged");
        assert_eq!(error.is_none(), succeeds, "{id}: {error:?}");
        assert_eq!(new_rel.is_some(), succeeds);
        if succeeds {
            assert_eq!(snapshots.len(), 1);
            assert!(snapshots[0].source_unchanged);
        }
    }
    assert_eq!(
        std::fs::read_to_string(create_sandbox.path().join("moved folder/renamed.txt")).unwrap(),
        "retain existing source"
    );

    let mut remove_updates = engine.subscribe();
    for (id, rel, scope) in [
        (
            8300,
            format!("{parent}/moved folder/renamed.txt"),
            "/tmp/other-workspace",
        ),
        (8301, format!("{parent}/missing.txt"), "/tmp/vela-test"),
        (8302, String::new(), "/tmp/vela-test"),
    ] {
        engine.remove_entry(vela_engine::files::RemoveEntryRequest {
            id,
            batch: id,
            session: "ses_test".into(),
            workspace: scope.into(),
            rel,
        });
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if let EngineUpdate::EntryRemoved { request, error } =
                    remove_updates.recv().await.unwrap()
                    && request.id == id
                {
                    assert!(error.is_some());
                    break;
                }
            }
        })
        .await
        .expect("failed Trash request never acknowledged");
    }
    assert_eq!(
        std::fs::read_to_string(create_sandbox.path().join("moved folder/renamed.txt")).unwrap(),
        "retain existing source"
    );

    let mut reveal_updates = engine.subscribe();
    for (id, rel, scope, success) in [
        (
            8400,
            format!("{parent}/moved folder/renamed.txt"),
            "/tmp/vela-test",
            true,
        ),
        (8401, String::new(), "/tmp/vela-test", true),
        (
            8402,
            format!("{parent}/missing.txt"),
            "/tmp/vela-test",
            false,
        ),
        (
            8403,
            format!("{parent}/moved folder/renamed.txt"),
            "/tmp/other-workspace",
            false,
        ),
        (8404, "../outside".into(), "/tmp/vela-test", false),
    ] {
        engine.resolve_entry(id, "ses_test".into(), scope.into(), rel.clone());
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if let EngineUpdate::EntryResolved {
                    request_id,
                    path,
                    error,
                } = reveal_updates.recv().await.unwrap()
                    && request_id == id
                {
                    assert_eq!(error.is_none(), success, "{id}: {error:?}");
                    if success {
                        assert_eq!(
                            path,
                            Some(
                                std::fs::canonicalize(std::path::Path::new(scope).join(&rel))
                                    .unwrap()
                            )
                        );
                    } else {
                        assert!(path.is_none());
                    }
                    break;
                }
            }
        })
        .await
        .expect("reveal path request never acknowledged");
    }

    for (id, rel, success) in [
        (8500, format!("{parent}/moved folder"), true),
        (8501, format!("{parent}/moved folder/renamed.txt"), false),
        (8502, "../outside".into(), false),
    ] {
        engine.resolve_terminal_directory(id, "ses_test".into(), "/tmp/vela-test".into(), rel);
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if let EngineUpdate::EntryResolved {
                    request_id,
                    path,
                    error,
                } = reveal_updates.recv().await.unwrap()
                    && request_id == id
                {
                    assert_eq!(error.is_none(), success);
                    assert_eq!(path.is_some(), success);
                    break;
                }
            }
        })
        .await
        .expect("terminal directory request never acknowledged");
    }

    let mut detach_updates = engine.subscribe();
    for (id, rel, scope) in [
        (
            8700,
            format!("{parent}/moved folder/renamed.txt"),
            "/tmp/other-workspace",
        ),
        (8701, format!("{parent}/missing"), "/tmp/vela-test"),
        (8702, String::new(), "/tmp/vela-test"),
    ] {
        engine.detach_entry(vela_engine::detach::Request {
            id,
            session: "ses_test".into(),
            workspace: scope.into(),
            rel,
        });
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if let EngineUpdate::EntryDetached {
                    request,
                    path,
                    error,
                } = detach_updates.recv().await.unwrap()
                    && request.id == id
                {
                    assert!(error.is_some());
                    assert!(path.is_none());
                    break;
                }
            }
        })
        .await
        .expect("failed detach request never acknowledged");
    }
    assert_eq!(
        std::fs::read_to_string(create_sandbox.path().join("moved folder/renamed.txt")).unwrap(),
        "retain existing source"
    );
    let external_import = tempfile::tempdir().unwrap();
    std::fs::write(
        external_import.path().join("imported.txt"),
        "external source preserved",
    )
    .unwrap();
    let mut import_updates = engine.subscribe();
    for (id, scope, success) in [
        (8600, "/tmp/other-workspace", false),
        (8601, "/tmp/vela-test", true),
    ] {
        engine.import_external(vela_engine::imports::Request {
            id,
            session: "ses_test".into(),
            workspace: scope.into(),
            parent: parent.clone(),
            sources: vec![external_import.path().join("imported.txt")],
        });
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let EngineUpdate::EntriesImported {
                    request,
                    outcomes,
                    error,
                } = import_updates.recv().await.unwrap()
                    && request.id == id
                {
                    assert_eq!(error.is_none(), success, "{id}: {error:?}");
                    if success {
                        assert_eq!(outcomes.len(), 1);
                        assert!(outcomes[0].imported);
                        assert_eq!(outcomes[0].files, [format!("{parent}/imported.txt")]);
                    } else {
                        assert!(outcomes.is_empty());
                    }
                    break;
                }
            }
        })
        .await
        .expect("import request did not acknowledge");
    }
    assert_eq!(
        std::fs::read_to_string(create_sandbox.path().join("imported.txt")).unwrap(),
        "external source preserved"
    );
    assert_eq!(
        std::fs::read_to_string(external_import.path().join("imported.txt")).unwrap(),
        "external source preserved"
    );

    engine.write_file(3, "ses_test", "README.md", "# updated\n", "# test\n", false);
    wait_for(Duration::from_secs(5), || {
        std::fs::read_to_string("/tmp/vela-test/README.md")
            .is_ok_and(|content| content == "# updated\n")
    })
    .await;

    // Queue chips: list, cancel, and steer all round-trip through the engine.
    state.inbox_available.store(true, Ordering::SeqCst);
    engine.refresh_inbox("ses_test");
    wait_for(Duration::from_secs(5), || {
        let mut seen = false;
        while let Ok(update) = updates.try_recv() {
            if let EngineUpdate::Inbox { items, .. } = update
                && items.iter().any(|item| item.id == "inbox-1")
            {
                seen = true;
            }
        }
        seen
    })
    .await;
    let mut steer_updates = engine.subscribe();
    let before_steer_refresh = state.inbox_requests.load(Ordering::SeqCst);
    engine.steer_inbox("ses_test", "inbox-1");
    wait_for(Duration::from_secs(5), || {
        state
            .inbox_actions
            .lock()
            .unwrap()
            .iter()
            .any(|(kind, value)| kind == "steer" && value["delivery"] == "steer")
            && state.inbox_requests.load(Ordering::SeqCst) > before_steer_refresh
    })
    .await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    while let Ok(update) = steer_updates.try_recv() {
        if let EngineUpdate::Inbox {
            items,
            error: None,
            ..
        } = update
        {
            assert!(
                !items.iter().any(|item| item.id == "inbox-1"),
                "a steered item must not reappear in the queue from a follow-up refresh: {items:?}"
            );
        }
    }
    // A 409 means the queued item already left the pending queue (delivered,
    // cancelled, or already steer). Recover the inbox/history instead of
    // surfacing a false failure notice/toast.
    let before_actions = state.inbox_actions.lock().unwrap().len();
    let before_history = state.message_requests.load(Ordering::SeqCst);
    let mut conflict_updates = engine.subscribe();
    state.steer_to_conflict.store(true, Ordering::SeqCst);
    engine.steer_inbox("ses_test", "inbox-1");
    wait_for(Duration::from_secs(5), || {
        state.inbox_actions.lock().unwrap().len() > before_actions
            && state.message_requests.load(Ordering::SeqCst) > before_history
    })
    .await;
    state.steer_to_conflict.store(false, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(50)).await;
    while let Ok(update) = conflict_updates.try_recv() {
        assert!(
            !matches!(
                update,
                EngineUpdate::Error(ref message)
                    if message.contains("Queued prompt could not be sent")
            ),
            "a stale steer conflict must not surface as an engine error"
        );
    }
    assert!(
        engine.view("ses_test").is_some_and(|view| {
            view.blocks().iter().all(|block| {
                !(block.kind == BlockKind::System
                    && block.text.contains("Queued prompt could not be sent"))
            })
        }),
        "a stale steer conflict must not add a transcript failure notice"
    );
    state.steer_to_fail.store(true, Ordering::SeqCst);
    let mut restore_updates = engine.subscribe();
    engine.steer_inbox("ses_test", "inbox-1");
    wait_for(Duration::from_secs(5), || {
        engine.view("ses_test").is_some_and(|view| {
            view.blocks().iter().any(|block| {
                block.kind == BlockKind::System
                    && block.text.contains("Queued prompt could not be sent")
            })
        })
    })
    .await;
    let mut restored = false;
    for _ in 0..100 {
        while let Ok(update) = restore_updates.try_recv() {
            if let EngineUpdate::Inbox {
                items,
                error: None,
                ..
            } = update
                && items.iter().any(|item| item.id == "inbox-1")
            {
                restored = true;
            }
        }
        if restored {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        restored,
        "a failed steer must restore the pending queue chip"
    );
    state.steer_to_fail.store(false, Ordering::SeqCst);
    engine.cancel_inbox("ses_test", "inbox-1");
    wait_for(Duration::from_secs(5), || {
        state
            .inbox_actions
            .lock()
            .unwrap()
            .iter()
            .any(|(kind, _)| kind == "cancel")
    })
    .await;

    // Catalog and selection commands use the nested `location[directory]`
    // query shape and report the chosen model/agent back to the UI.
    engine.load_catalog("ses_test");
    let mut catalog_seen = false;
    let mut model = None;
    for _ in 0..50 {
        if let Ok(EngineUpdate::Catalog {
            models,
            agents,
            default_model,
            ..
        }) = updates.try_recv()
            && !models.is_empty()
            && !agents.is_empty()
        {
            let selected =
                default_model.expect("session selection should supersede the runtime default");
            assert_eq!(selected.id, "mock-model");
            assert_eq!(selected.name, "Mock Model");
            assert_eq!(selected.variant.as_deref(), Some("high"));
            assert_eq!(selected.context_limit, Some(100000));
            assert_eq!(
                models.len(),
                1,
                "disabled and incomplete catalog rows are excluded"
            );
            assert_eq!(selected.variants, ["low", "high"]);
            model = Some(selected);
            catalog_seen = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(catalog_seen, "catalog should include a model and agent");
    engine.load_providers(81, "ses_test");
    let mut provider_catalog_seen = false;
    for _ in 0..50 {
        if let Ok(EngineUpdate::Providers {
            request_id,
            session_id,
            providers,
            error,
        }) = updates.try_recv()
        {
            assert_eq!(request_id, 81);
            assert_eq!(session_id, "ses_test");
            assert!(error.is_none(), "{error:?}");
            assert_eq!(providers.len(), 2);
            assert_eq!(providers[0].id, "opencode-go");
            assert!(!providers[0].connected());
            assert!(providers[1].connected());
            assert!(!format!("{providers:?}").contains("not-public"));
            provider_catalog_seen = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        provider_catalog_seen,
        "provider data must arrive with its request and session identity"
    );
    for (request_id, directory, key, expected_calls, succeeds) in [
        (82, "/wrong-workspace", "must-not-send", 0, false),
        (83, "/tmp/vela-test", "fixture-test-key", 1, true),
        (84, "/tmp/vela-test", "reject-secret-fixture", 2, false),
    ] {
        engine.connect_provider_key(vela_engine::ProviderKeyConnection {
            request_id,
            session_id: "ses_test".into(),
            directory: directory.into(),
            integration_id: "openai".into(),
            key: key.into(),
            label: "Fixture".into(),
            answers: json!({"region":"eu"}).as_object().unwrap().clone(),
        });
        let mut completion = None;
        wait_for(Duration::from_secs(5), || {
            while let Ok(update) = updates.try_recv() {
                if let EngineUpdate::ProviderConnected {
                    request_id: returned,
                    session_id,
                    integration_id,
                    error,
                } = update
                    && returned == request_id
                {
                    assert_eq!(session_id, "ses_test");
                    assert_eq!(integration_id, "openai");
                    completion = Some(error);
                }
            }
            completion.is_some()
        })
        .await;
        let error = completion.unwrap();
        assert_eq!(error.is_none(), succeeds);
        if request_id == 84 {
            assert!(
                error
                    .as_deref()
                    .is_some_and(|error| error.contains("HTTP 400") && !error.contains(key)),
                "credential error body must be redacted"
            );
        }
        assert_eq!(state.provider_keys.lock().unwrap().len(), expected_calls);
    }
    let connected = state.provider_keys.lock().unwrap()[0].clone();
    assert_eq!(connected["key"], "fixture-test-key");
    assert_eq!(connected["label"], "Fixture");
    assert_eq!(connected["answer"]["region"], "eu");
    for (request_id, directory, credential, succeeds, expected_calls) in [
        (85, "/wrong-workspace", "credential-1", false, 0),
        (86, "/tmp/vela-test", "not-in-catalog", false, 0),
        (87, "/tmp/vela-test", "credential-1", true, 1),
    ] {
        engine.remove_provider_credential(vela_engine::ProviderCredentialRemoval {
            request_id,
            session_id: "ses_test".into(),
            directory: directory.into(),
            integration_id: "openai".into(),
            credential_id: credential.into(),
        });
        let mut completion = None;
        wait_for(Duration::from_secs(5), || {
            while let Ok(update) = updates.try_recv() {
                if let EngineUpdate::ProviderCredentialRemoved {
                    request_id: returned,
                    session_id,
                    integration_id,
                    credential_id,
                    error,
                } = update
                    && returned == request_id
                {
                    assert_eq!(session_id, "ses_test");
                    assert_eq!(integration_id, "openai");
                    assert_eq!(credential_id, credential);
                    completion = Some(error);
                }
            }
            completion.is_some()
        })
        .await;
        assert_eq!(completion.unwrap().is_none(), succeeds);
        assert_eq!(
            state.provider_removals.lock().unwrap().len(),
            expected_calls
        );
    }
    engine.start_provider_oauth(vela_engine::ProviderOAuthRequest {
        flow_id: 88,
        session_id: "ses_test".into(),
        directory: "/wrong-workspace".into(),
        integration_id: "openai".into(),
        method_id: "must-not-start".into(),
    });
    let mut rejected_oauth_scope = false;
    wait_for(Duration::from_secs(5), || {
        while let Ok(update) = updates.try_recv() {
            if let EngineUpdate::ProviderOAuth {
                flow_id: 88,
                state: vela_engine::ProviderOAuthState::Failed(message),
                ..
            } = update
            {
                assert!(message.contains("workspace changed"));
                rejected_oauth_scope = true;
            }
        }
        rejected_oauth_scope
    })
    .await;
    let model = model.unwrap();
    engine.switch_model("ses_test", model.clone());
    wait_for(Duration::from_secs(5), || {
        let mut found = false;
        while let Ok(update) = updates.try_recv() {
            if let EngineUpdate::Selection { model, .. } = update
                && model.is_some_and(|model| model.id == "mock-model")
            {
                found = true;
            }
        }
        found
    })
    .await;
    let mut automatic = model.clone();
    automatic.variant = None;
    engine.switch_model("ses_test", automatic);
    wait_for(Duration::from_secs(5), || {
        engine
            .view("ses_test")
            .and_then(|view| view.selection().0)
            .is_some_and(|selected| {
                selected.variant.is_none() && selected.variants == ["low", "high"]
            })
    })
    .await;
    assert!(
        state
            .switches
            .lock()
            .unwrap()
            .iter()
            .any(|(kind, body)| kind == "model" && body.pointer("/model/variant").is_none())
    );
    engine.switch_model("ses_test", model);
    wait_for(Duration::from_secs(5), || {
        engine
            .view("ses_test")
            .and_then(|view| view.selection().0)
            .is_some_and(|selected| selected.variant.as_deref() == Some("high"))
    })
    .await;
    engine.switch_agent("ses_test", "build");
    wait_for(Duration::from_secs(5), || {
        let mut found = false;
        while let Ok(update) = updates.try_recv() {
            if let EngineUpdate::Selection { agent, .. } = update
                && agent.as_deref() == Some("build")
            {
                found = true;
            }
        }
        found
    })
    .await;
    assert!(
        state
            .switches
            .lock()
            .unwrap()
            .iter()
            .any(|(kind, body)| kind == "model"
                && body.pointer("/model/variant").and_then(Value::as_str) == Some("high"))
    );
    assert!(
        state
            .switches
            .lock()
            .unwrap()
            .iter()
            .any(|(kind, _)| kind == "agent")
    );

    let mut rejected = engine.view("ses_test").unwrap().selection().0.unwrap();
    rejected.id = "reject-selection".into();
    engine.switch_model("ses_test", rejected);
    let mut rejection_seen = false;
    wait_for(Duration::from_secs(5), || {
        while let Ok(update) = updates.try_recv() {
            if let EngineUpdate::Error(message) = update {
                rejection_seen |= message.contains("Deliberate model rejection");
            }
        }
        rejection_seen
    })
    .await;
    let retained = engine.view("ses_test").unwrap().selection().0.unwrap();
    assert_eq!(retained.id, "mock-model");
    assert_eq!(retained.variant.as_deref(), Some("high"));

    // Native Sass watcher: saved SCSS compiles with pinned bundled Dart Sass.
    let scss = std::path::Path::new("/tmp/vela-test/sass_probe.scss");
    let css = std::path::Path::new("/tmp/vela-test/sass_probe.css");
    let _ = std::fs::remove_file(css);
    std::fs::write(scss, "$ink: #123456;\n.probe { color: $ink; }\n").unwrap();
    engine.set_sass_watch("ses_test", true);
    wait_for(Duration::from_secs(20), || {
        std::fs::read_to_string(css)
            .map(|content| content.contains("color: #123456"))
            .unwrap_or(false)
    })
    .await;
    assert!(engine.sass_watch_enabled("ses_test"));
    // Disabling or closing another context must leave the owner running.
    let mut sass_updates = engine.subscribe();
    engine.set_sass_watch("not-the-sass-owner", false);
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let EngineUpdate::Sass {
                session_id,
                state,
            } = sass_updates.recv().await.unwrap()
                && session_id == "not-the-sass-owner" && !state.enabled
            {
                break;
            }
        }
    })
    .await
    .unwrap();
    assert!(engine.sass_watch_enabled("ses_test"));
    engine.close_session("not-the-sass-owner");
    engine.set_sass_watch("ses_test", false);
    wait_for(Duration::from_secs(3), || {
        !engine.sass_watch_enabled("ses_test")
    })
    .await;
    let _ = std::fs::remove_file(scss);
    let _ = std::fs::remove_file(css);

    // Real compiler workers share a canonical root and keep other roots alive.
    let sass_roots = tempfile::tempdir().unwrap();
    let first_root = sass_roots.path().join("one");
    let second_root = sass_roots.path().join("two");
    for root in [&first_root, &second_root] {
        std::fs::create_dir(root).unwrap();
        std::fs::write(root.join("entry.scss"), ".first { color: #123456; }").unwrap();
    }
    let nested = first_root.join("nested");
    std::fs::create_dir(&nested).unwrap();
    std::fs::write(nested.join("_ink.scss"), "$ink: #112233;").unwrap();
    std::fs::write(nested.join("main.scss"), "@import 'ink'; .nested { color: $ink; }").unwrap();
    let first_owner = open_test_workspace(&engine, &first_root).await;
    let shared_owner = open_test_workspace(&engine, &first_root).await;
    let other_owner = open_test_workspace(&engine, &second_root).await;
    let started = engine.update_sass_watch(first_owner.clone(), true).await.unwrap();
    assert!(started.enabled);
    assert_eq!(started.status, vela_engine::SassStatus::Starting);
    assert_eq!(started.directory, first_root.canonicalize().unwrap().to_string_lossy());
    assert!(engine.update_sass_watch("missing-sass-context".into(), true).await.is_err());
    engine.set_sass_watch(other_owner.clone(), true);
    wait_for(Duration::from_secs(20), || {
        first_root.join("entry.css").is_file() && second_root.join("entry.css").is_file()
            && std::fs::read_to_string(nested.join("main.css")).is_ok_and(|css| css.contains("#112233"))
    }).await;
    std::fs::write(nested.join("_ink.scss"), "$ink: #445566;").unwrap();
    wait_for(Duration::from_secs(20), || std::fs::read_to_string(nested.join("main.css")).is_ok_and(|css| css.contains("#445566"))).await;
    assert!(!nested.join("_ink.css").exists());
    std::fs::remove_file(nested.join("_ink.scss")).unwrap();
    wait_for(Duration::from_secs(20), || engine.sass_watch_lines(&shared_owner).iter().any(|line| line.level == vela_engine::SassLogLevel::Error && line.message.contains("nested/main.scss"))).await;
    assert_eq!(engine.sass_watch_state(&shared_owner).status, vela_engine::SassStatus::Error);
    assert!(engine.sass_watch_state(&shared_owner).error.is_some());
    assert!(std::fs::read_to_string(nested.join("main.css")).unwrap().contains("#445566"));
    std::fs::write(nested.join("_ink.scss"), "$ink: #778899;").unwrap();
    wait_for(Duration::from_secs(20), || std::fs::read_to_string(nested.join("main.css")).is_ok_and(|css| css.contains("#778899"))).await;
    wait_for(Duration::from_secs(3), || engine.sass_watch_state(&shared_owner).status == vela_engine::SassStatus::On).await;
    assert!(engine.sass_watch_state(&shared_owner).error.is_none());
    // Config-only changes redirect real compiler output and create relative
    // source maps; removing the config restores sibling output without a save.
    let sibling_modified = std::fs::metadata(first_root.join("entry.css")).unwrap().modified().unwrap();
    std::fs::write(first_root.join("vela-sass.json"), "{entries:{'entry.scss':'compiled/entry.min.css'},style:'compressed',sourceMap:true}").unwrap();
    wait_for(Duration::from_secs(20), || first_root.join("compiled/entry.min.css.map").is_file()
        && std::fs::read_to_string(first_root.join("compiled/entry.min.css")).is_ok_and(|css| css.starts_with(".first{color:#123456}") && css.contains("sourceMappingURL=entry.min.css.map"))).await;
    let map: Value = serde_json::from_str(&std::fs::read_to_string(first_root.join("compiled/entry.min.css.map")).unwrap()).unwrap();
    assert!(map["sources"].as_array().unwrap().iter().any(|source| source == "../entry.scss"));
    std::fs::remove_file(first_root.join("vela-sass.json")).unwrap();
    wait_for(Duration::from_secs(20), || std::fs::metadata(first_root.join("entry.css")).unwrap().modified().unwrap() != sibling_modified).await;
    assert!(engine.sass_watch_enabled(&shared_owner));
    engine.close_session(first_owner.clone());
    wait_for(Duration::from_secs(3), || engine.view(&first_owner).is_none()).await;
    assert!(engine.sass_watch_enabled(&shared_owner));
    assert!(engine.sass_watch_enabled(&other_owner));
    for root in [&first_root, &second_root] {
        std::fs::write(root.join("entry.scss"), "@warn 'migration warning';\n.second { color: #654321; }").unwrap();
    }
    wait_for(Duration::from_secs(20), || {
        [&first_root, &second_root].iter().all(|root| {
            std::fs::read_to_string(root.join("entry.css")).is_ok_and(|css| css.contains("#654321"))
        })
    }).await;
    assert!(engine.sass_watch_lines(&shared_owner).iter().any(|line| line.message.contains("entry.scss → entry.css")));
    wait_for(Duration::from_secs(3), || engine.sass_watch_lines(&shared_owner).iter().any(|line| {
        line.level == vela_engine::SassLogLevel::Warning && line.message.contains("migration warning") && line.time_ms > 0
    })).await;
    assert_eq!(engine.sass_watch_state(&shared_owner).status, vela_engine::SassStatus::On);

    let stopped = engine.update_sass_watch(shared_owner.clone(), false).await.unwrap();
    assert!(!stopped.enabled);
    assert_eq!(stopped.status, vela_engine::SassStatus::Off);
    wait_for(Duration::from_secs(3), || !engine.sass_watch_enabled(&shared_owner)).await;
    assert!(engine.sass_watch_enabled(&other_owner));
    engine.close_session(shared_owner.clone());
    engine.close_session(other_owner.clone());
    wait_for(Duration::from_secs(3), || !engine.sass_watch_enabled(&other_owner)).await;
    // Explicit close unregisters resources, while the enabled folder preference
    // survives and starts a fresh worker when its context is reopened.
    engine.open_session(other_owner.clone());
    wait_for(Duration::from_secs(3), || engine.sass_watch_enabled(&other_owner)).await;
    engine.close_session(other_owner.clone());
    wait_for(Duration::from_secs(3), || !engine.sass_watch_enabled(&other_owner)).await;
    engine.open_session("ses_test");
    wait_for(Duration::from_secs(3), || engine.active_session().as_deref() == Some("ses_test")).await;

    // A selected file prepares its canonical parent without stealing active
    // context. Reject bad targets before creating any runtime conversation.
    let file_root = tempfile::tempdir().unwrap();
    let selected = file_root.path().join("界 🌍.txt");
    std::fs::write(&selected, "selected bytes stay on disk\n").unwrap();
    let before_file_open = state.created_workspaces.lock().unwrap().len();
    for invalid in ["relative.txt".to_owned(), file_root.path().to_string_lossy().into_owned(), file_root.path().join("missing.txt").to_string_lossy().into_owned()] {
        assert!(engine.open_file_workspace(invalid).await.is_err());
    }
    assert_eq!(state.created_workspaces.lock().unwrap().len(), before_file_open);
    let opened = engine.open_file_workspace(selected.to_string_lossy().into_owned()).await.unwrap();
    assert_eq!(opened.path, "界 🌍.txt");
    assert_eq!(opened.directory, file_root.path().canonicalize().unwrap().to_string_lossy());
    assert_eq!(state.created_workspaces.lock().unwrap().len(), before_file_open + 1);
    assert_eq!(engine.active_session().as_deref(), Some("ses_test"));
    assert!(engine.view(&opened.session_id).is_none());
    // Editor access must not wait behind a slow conversation replay.
    state.block_next_history.store(true, Ordering::SeqCst);
    let file_history_requests = state.message_requests.load(Ordering::SeqCst);
    let mut file_updates = engine.subscribe();
    engine.open_session(opened.session_id.clone());
    wait_for(Duration::from_secs(3), || state.message_requests.load(Ordering::SeqCst) > file_history_requests).await;
    engine.read_file(12001, opened.session_id.clone(), opened.path.clone());
    let (content, error) = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match file_updates.recv().await.unwrap() {
                EngineUpdate::FileContent { request_id: 12001, content, error, .. } => break (content, error),
                EngineUpdate::Error(error) => panic!("selected-file read failed before history replay: {error}"),
                _ => {}
            }
        }
    }).await.unwrap();
    // Missing files are deleted tabs, not an error or a permanently loading editor.
    engine.read_file(12002, opened.session_id.clone(), "removed.txt");
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let EngineUpdate::FileContent { request_id: 12002, deleted, content, error, .. } = file_updates.recv().await.unwrap() {
                assert!(deleted); assert!(content.is_none()); assert!(error.is_none()); break;
            }
        }
    }).await.unwrap();
    state.history_release.notify_one();
    assert!(error.is_none(), "file access waited for history ownership: {error:?}");
    assert_eq!(content.as_deref(), Some("selected bytes stay on disk\n"));
    engine.close_session(opened.session_id.clone());
    wait_for(Duration::from_secs(3), || engine.view(&opened.session_id).is_none()).await;
    engine.open_session("ses_test");
    wait_for(Duration::from_secs(3), || engine.active_session().as_deref() == Some("ses_test")).await;

    // Native PTY wiring: output flows through the engine and input reaches the
    // shell. `6*7` in the command means a literal "42" proves execution.
    engine.start_terminal(
        "term_test",
        temp.path().to_string_lossy().to_string(),
        80,
        24,
    );
    let mut terminal_bytes = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while tokio::time::Instant::now() < deadline && terminal_bytes.is_empty() {
        if let Ok(EngineUpdate::TerminalData { id, data }) = updates.try_recv()
            && id == "term_test"
        {
            terminal_bytes.extend_from_slice(&data);
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        !terminal_bytes.is_empty(),
        "terminal should produce a prompt"
    );
    let mut input_errors = engine.subscribe();
    engine.terminal_input(
        "term_test",
        vec![b'x'; vela_terminal::input::MAX_INPUT_BYTES + 1],
    );
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let EngineUpdate::Error(error) = input_errors.recv().await.unwrap()
                && error == "invalid or oversized terminal input"
            {
                break;
            }
        }
    })
    .await
    .expect("oversized terminal input was not rejected");
    assert!(engine.has_terminal("term_test"));
    engine.terminal_input("term_test", b"echo $((6*7))\n".to_vec());
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut matched = false;
    while tokio::time::Instant::now() < deadline && !matched {
        if let Ok(EngineUpdate::TerminalData { id, data }) = updates.try_recv()
            && id == "term_test"
        {
            terminal_bytes.extend_from_slice(&data);
            matched = terminal_bytes.windows(2).any(|window| window == b"42");
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let mut duplicate_updates = engine.subscribe();
    engine.start_terminal(
        "term_test",
        temp.path().to_string_lossy().to_string(),
        80,
        24,
    );
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let EngineUpdate::Error(error) = duplicate_updates.recv().await.unwrap()
                && error == "terminal already exists or is unavailable"
            {
                break;
            }
        }
    })
    .await
    .expect("duplicate terminal ID was not rejected");
    assert!(
        engine.has_terminal("term_test"),
        "duplicate start must retain the original PTY"
    );
    engine.stop_terminal("term_test");
    assert!(
        matched,
        "terminal command output should round-trip through the engine"
    );

    // The process can exit before its reader thread drains the final write.
    // Require the full burst and computed sentinel before the exit event.
    let mut reused_updates = engine.subscribe();
    engine.start_terminal(
        "term_test",
        temp.path().to_string_lossy().to_string(),
        80,
        24,
    );
    engine.terminal_input(
        "term_test",
        b"printf 'REUSED:%d\\n' $((8*9)); exit 29\n".to_vec(),
    );
    let (reused_bytes, reused_code) = tokio::time::timeout(Duration::from_secs(10), async {
        let mut bytes = Vec::new();
        loop {
            match reused_updates.recv().await.unwrap() {
                EngineUpdate::TerminalData { id, data } if id == "term_test" => {
                    bytes.extend_from_slice(&data)
                }
                EngineUpdate::TerminalExit { id, code } if id == "term_test" => {
                    break (bytes, code);
                }
                _ => {}
            }
        }
    })
    .await
    .expect("replacement terminal was lost to retired cleanup");
    assert_eq!(reused_code, Some(29));
    assert!(reused_bytes.windows(9).any(|window| window == b"REUSED:72"));
    let mut final_updates = engine.subscribe();
    engine.start_terminal(
        "term_final_output",
        temp.path().to_string_lossy().to_string(),
        80,
        24,
    );
    engine.terminal_input("term_final_output",b"stty -echo; python3 -c 'import sys;sys.stdout.write(\"\".join(chr(65+i%26) for i in range(180000))+\"FINAL:%d\"%(6*7))'; exit 23\n".to_vec());
    let (final_bytes, final_code) = tokio::time::timeout(Duration::from_secs(10), async {
        let mut bytes = Vec::new();
        loop {
            match final_updates.recv().await.unwrap() {
                EngineUpdate::TerminalData { id, data } if id == "term_final_output" => {
                    bytes.extend_from_slice(&data)
                }
                EngineUpdate::TerminalExit { id, code } if id == "term_final_output" => {
                    break (bytes, code);
                }
                _ => {}
            }
        }
    })
    .await
    .expect("final-output terminal never announced exit");
    assert_eq!(final_code, Some(23));
    let expected: Vec<u8> = (0..180000).map(|i| b'A' + (i % 26) as u8).collect();
    assert!(
        final_bytes
            .windows(expected.len())
            .any(|window| window == expected),
        "exit overtook the complete terminal output burst"
    );
    assert!(final_bytes.windows(8).any(|window| window == b"FINAL:42"));
    assert!(!engine.has_terminal("term_final_output"));

    // Resizes must be serialized by the engine rather than racing background
    // writes or touching the UI's settings snapshot. The final request wins.
    let final_size = vela_engine::window_state::WindowSize::new(921., 641.).unwrap();
    for width in 900..921 {
        engine.save_window_size(
            vela_engine::window_state::WindowSize::new(f64::from(width), 640.).unwrap(),
        );
    }
    engine.save_window_size(final_size);
    wait_for(Duration::from_secs(5), || {
        vela_engine::window_state::WindowSize::load(temp.path()) == Some(final_size)
    })
    .await;

    // A runtime rebind keeps the same retained view, draft, scroll and model,
    // rematerializes messages, and refuses an overlapping service operation.
    engine.set_draft("ses_test", "unfinished draft 🌍");
    engine.set_scroll("ses_test", 123., false);
    let retained = engine.view("ses_test").unwrap();
    let previous_selection = retained.selection();
    let requests_before = state.message_requests.load(Ordering::SeqCst);
    engine.manage_runtime(901, vela_engine::runtime::RuntimeAction::Sync);
    engine.manage_runtime(902, vela_engine::runtime::RuntimeAction::Update);
    let mut runtime_results = std::collections::HashMap::new();
    wait_for(Duration::from_secs(5), || {
        while let Ok(update) = updates.try_recv() {
            if let EngineUpdate::RuntimeFinished { request_id, result } = update {
                runtime_results.insert(request_id, result);
            }
        }
        runtime_results.len() == 2
    })
    .await;
    assert_eq!(
        runtime_results.remove(&901).unwrap().unwrap().version,
        "2.1.4"
    );
    assert!(
        runtime_results
            .remove(&902)
            .unwrap()
            .unwrap_err()
            .contains("already in progress")
    );
    wait_for(Duration::from_secs(5), || {
        state.message_requests.load(Ordering::SeqCst) > requests_before
    })
    .await;
    assert!(Arc::ptr_eq(&retained, &engine.view("ses_test").unwrap()));
    assert_eq!(retained.draft(), "unfinished draft 🌍");
    assert_eq!(retained.scroll(), (123., false));
    assert_eq!(
        retained.selection().0.map(|model| model.id),
        previous_selection.0.map(|model| model.id)
    );

    // Editor authority follows its workspace, independently of the transcript
    // warm cache. A background save must keep the captured root and must not
    // silently reopen the session or authorize an unrelated workspace.
    use vela_core::document::{DocumentKey, Documents};
    let root = std::path::Path::new("/tmp/vela-test");
    std::fs::write(root.join("background-save.txt"), "background disk\n").unwrap();
    let key = DocumentKey::in_workspace("retained-editor-context".into(), "/tmp/vela-test".into(), "background-save.txt".into());
    let mut documents = Documents::default();
    documents.open(1, key.clone(), true);
    documents.finish_load(1, &key.rel, Some("background disk\n".into()));
    documents.edit(&key, |buffer| buffer.insert("edited "));
    let request = documents.save(951, "ses_test".into(), &key).unwrap();
    engine.retain_editor_workspace("ses_test".into(), key.directory.clone());
    engine.close_session("ses_test");
    wait_for(Duration::from_secs(3), || engine.view("ses_test").is_none()).await;
    engine.write_document(request);
    let mut saved = None;
    wait_for(Duration::from_secs(5), || {
        while let Ok(update) = updates.try_recv() {
            if let EngineUpdate::FileSaved {
                request_id: 951,
                error,
                ..
            } = update
            {
                saved = Some(error);
            }
        }
        saved.is_some()
    })
    .await;
    assert!(saved.unwrap().is_none());
    assert_eq!(
        std::fs::read_to_string(root.join(&key.rel)).unwrap(),
        "edited background disk\n"
    );
    assert!(engine.view("ses_test").is_none());
    documents.finish_save(951, &key.rel, true);
    std::fs::write(root.join(&key.rel), "external while warm\n").unwrap();
    engine.read_document(952, key.clone());
    let mut read = None;
    wait_for(Duration::from_secs(5), || {
        while let Ok(update) = updates.try_recv() {
            if let EngineUpdate::FileContent {
                request_id: 952,
                content,
                error,
                ..
            } = update
            {
                assert!(error.is_none());
                read = content;
            }
        }
        read.is_some()
    })
    .await;
    assert_eq!(read.as_deref(), Some("external while warm\n"));
    assert!(engine.view("ses_test").is_none());
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("file.txt"), "unrelated disk").unwrap();
    let other = DocumentKey::new(
        outside.path().to_string_lossy().into_owned(),
        "file.txt".into(),
    );
    documents.open(2, other.clone(), true);
    documents.finish_load(2, "file.txt", Some("unrelated disk".into()));
    documents.edit(&other, |buffer| buffer.insert("forged "));
    engine.write_document(documents.save(953, "ses_test".into(), &other).unwrap());
    let mut rejected = false;
    wait_for(Duration::from_secs(3), || {
        while let Ok(update) = updates.try_recv() {
            if let EngineUpdate::FileSaved {
                request_id: 953,
                error,
                ..
            } = update
            {
                rejected = error.is_some();
            }
        }
        rejected
    })
    .await;
    assert_eq!(
        std::fs::read_to_string(outside.path().join("file.txt")).unwrap(),
        "unrelated disk"
    );
    engine.release_editor_workspace(key.directory.clone());
    documents.edit(&key, |buffer| buffer.insert("late "));
    engine.write_document(documents.save(954, "ses_test".into(), &key).unwrap());
    let mut released = false;
    wait_for(Duration::from_secs(3), || {
        while let Ok(update) = updates.try_recv() {
            if let EngineUpdate::FileSaved {
                request_id: 954,
                error,
                ..
            } = update
            {
                released = error.is_some();
            }
        }
        released
    })
    .await;
    assert_eq!(
        std::fs::read_to_string(root.join(&key.rel)).unwrap(),
        "external while warm\n"
    );
    // Opening another folder must publish an explicit navigation completion.
    // A normal Session update also describes background stream changes, so the
    // UI cannot use it to decide which workspace the user just requested.
    let mut navigation = engine.subscribe();
    // Simulate switching to a fresh session and submitting before the first
    // history snapshot arrives. The live answer must stay after its prompt.
    state.block_next_history.store(true, Ordering::SeqCst);
    let before_open = state.message_requests.load(Ordering::SeqCst);
    for name in ["first-workspace", "second-workspace"] {
        let directory = temp.path().join(name);
        std::fs::create_dir(&directory).unwrap();
        let directory = directory.to_string_lossy().to_string();
        engine.open_directory(directory.clone());
        let id = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if let EngineUpdate::WorkspaceOpened {
                    directory: opened,
                    result,
                } = navigation.recv().await.unwrap()
                    && opened == directory
                {
                    break result.unwrap();
                }
            }
        })
        .await
        .expect("workspace navigation never completed");
        assert_eq!(engine.active_session().as_deref(), Some(id.as_str()));
        assert_eq!(engine.view(&id).unwrap().summary().directory, directory);
        if name == "first-workspace" {
            wait_for(Duration::from_secs(3), || {
                state.message_requests.load(Ordering::SeqCst) > before_open
            }).await;
            let view = engine.view(&id).unwrap();
            engine.prompt(id.clone(), "first prompt before history");
            let visible = |text: &str| view.presentation().blocks.iter().any(|b| b.text.as_ref() == text);
            wait_for(Duration::from_secs(3), || visible("first prompt before history")).await;
            state.events.send(json!({"type":"session.text.delta", "data":{
                "sessionID":id, "assistantMessageID":"first-answer",
                "partID":"first-answer-text", "ordinal":0, "delta":"reply before history"
            }})).unwrap();
            wait_for(Duration::from_secs(3), || visible("reply before history")).await;
            state.history_release.notify_one();
            wait_for(Duration::from_secs(3), || visible("hello from replay")).await;
            let presentation = view.presentation();
            let exchange = presentation.blocks.iter().map(|b| b.text.as_ref())
                .filter(|text| text.ends_with("before history")).collect::<Vec<_>>();
            assert_eq!(exchange, ["first prompt before history", "reply before history"]);
        }
    }
    // A live event that arrives while the authoritative replay request is in
    // flight must be replayed after hydration. Otherwise the older HTTP
    // snapshot replaces newer source and the stream silently truncates.
    let previous_active = engine.active_session().unwrap();
    engine.open_session("ses_test");
    wait_for(Duration::from_secs(3), || engine.view("ses_test").is_some()).await;
    engine.close_session("ses_test");
    wait_for(Duration::from_secs(3), || engine.view("ses_test").is_none()).await;
    state.history_with_live_prefix.store(true, Ordering::SeqCst);
    state.block_next_history.store(true, Ordering::SeqCst);
    let pending_history = state.message_requests.load(Ordering::SeqCst);
    engine.open_session("ses_test");
    wait_for(Duration::from_secs(3), || {
        state.message_requests.load(Ordering::SeqCst) > pending_history
    })
    .await;
    state
        .events
        .send(json!({"type":"session.text.delta", "data":{
            "sessionID":"ses_test","assistantMessageID":"hydrate-live",
            "partID":"hydrate-live-text","ordinal":0,"delta":"live during load"
        }}))
        .unwrap();
    let published_live = || {
        engine.view("ses_test").is_some_and(|view| {
            view.presentation().blocks.iter().any(|block| {
                block.text.as_ref() == "live during load"
            })
        })
    };
    wait_for(Duration::from_secs(5), published_live).await;
    let live_revision = engine.view("ses_test").unwrap().presentation().revision;
    state.history_release.notify_one();
    wait_for(Duration::from_secs(5), || {
        engine.view("ses_test").unwrap().presentation().revision > live_revision
    })
    .await;
    assert!(published_live(), "history overlap duplicated or truncated live text");

    engine.close_session("ses_test");
    wait_for(Duration::from_secs(3), || engine.view("ses_test").is_none()).await;
    state.fail_blocked_history.store(true, Ordering::SeqCst);
    state.block_next_history.store(true, Ordering::SeqCst);
    let failed_history = state.message_requests.load(Ordering::SeqCst);
    engine.open_session("ses_test");
    wait_for(Duration::from_secs(3), || {
        state.message_requests.load(Ordering::SeqCst) > failed_history
    })
    .await;
    state.events.send(json!({"type":"session.text.delta", "data":{
        "sessionID":"ses_test","assistantMessageID":"hydrate-live",
        "partID":"hydrate-live-text","ordinal":0,"delta":" survives failure"
    }})).unwrap();
    let published_after_failure = || {
        engine.view("ses_test").is_some_and(|view| view.presentation().blocks.iter()
            .any(|block| block.text.as_ref() == "live during load survives failure"))
    };
    wait_for(Duration::from_secs(5), published_after_failure).await;
    state.history_release.notify_one();
    wait_for(Duration::from_secs(5), || {
        engine.view("ses_test").is_some_and(|view| view.presentation().blocks.iter()
            .any(|block| block.text.contains("Could not load conversation")))
    })
    .await;
    assert!(published_after_failure(), "failed history discarded published text");
    // Restore the navigation target the deletion checks below expect.
    engine.open_session(previous_active.clone());
    wait_for(Duration::from_secs(3), || {
        engine.active_session().as_deref() == Some(previous_active.as_str())
    })
    .await;

    let deleted_active = engine.active_session().unwrap();
    let mut delete_updates = engine.subscribe();
    engine.delete_session(9000, "ses_test");
    let failed = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let EngineUpdate::SessionDeleteFinished {
                request_id: 9000,
                error,
                ..
            } = delete_updates.recv().await.unwrap()
            {
                break error;
            }
        }
    })
    .await
    .unwrap();
    assert!(failed.is_some());
    assert!(
        engine
            .sessions()
            .iter()
            .any(|summary| summary.id == "ses_test")
    );
    assert_eq!(
        engine.active_session().as_deref(),
        Some(deleted_active.as_str())
    );

    // Hold an actual replay response in flight while deletion is acknowledged.
    engine.open_session("ses_test");
    wait_for(Duration::from_secs(3), || engine.view("ses_test").is_some()).await;
    engine.set_sass_watch("ses_test", true);
    wait_for(Duration::from_secs(3), || engine.sass_watch_enabled("ses_test")).await;
    engine.close_session("ses_test");
    wait_for(Duration::from_secs(3), || engine.view("ses_test").is_none()).await;
    assert!(!engine.sass_watch_enabled("ses_test"));
    // A history response already in flight must not reopen a closed context
    // or restart its persisted Sass watcher after unregistering it.
    state.block_next_history.store(true, Ordering::SeqCst);
    let closing_requests = state.message_requests.load(Ordering::SeqCst);
    engine.open_session("ses_test");
    wait_for(Duration::from_secs(3), || state.message_requests.load(Ordering::SeqCst) > closing_requests).await;
    engine.close_session("ses_test");
    wait_for(Duration::from_secs(3), || engine.view("ses_test").is_none()).await;
    state.history_release.notify_one();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(engine.view("ses_test").is_none(), "late history reopened a closed context");
    assert!(!engine.sass_watch_enabled("ses_test"), "late history restarted a closed Sass owner");
    state.block_next_history.store(true, Ordering::SeqCst);
    let requests = state.message_requests.load(Ordering::SeqCst);
    engine.open_session("ses_test");
    wait_for(Duration::from_secs(3), || {
        state.message_requests.load(Ordering::SeqCst) > requests
    })
    .await;
    engine.delete_session(9001, "ses_test");
    let succeeded = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let EngineUpdate::SessionDeleteFinished {
                request_id: 9001,
                error,
                ..
            } = delete_updates.recv().await.unwrap()
            {
                break error;
            }
        }
    })
    .await
    .unwrap();
    assert!(succeeded.is_none());
    assert!(engine.view("ses_test").is_none());
    assert_eq!(
        *state.session_deletes.lock().unwrap(),
        ["ses_test", "ses_test"]
    );
    state.history_release.notify_one();
    engine.open_session(deleted_active.clone());
    wait_for(Duration::from_secs(3), || {
        engine.active_session().as_deref() == Some(deleted_active.as_str())
    })
    .await;
    // Runtime deletion must clear active/warm ownership. Late history and
    // stale inventory must never resurrect a session that was deleted.
    state
        .events
        .send(json!({"type":"session.deleted", "data":{"sessionID":deleted_active}}))
        .unwrap();
    wait_for(Duration::from_secs(3), || {
        engine.active_session().is_none()
            && engine.view(&deleted_active).is_none()
            && !engine
                .sessions()
                .iter()
                .any(|summary| summary.id == deleted_active || summary.id == "ses_test")
    })
    .await;
    let prompts_before_retired_action = state.prompts.lock().unwrap().len();
    engine.prompt("ses_test", "stale UI action must never reach runtime");
    engine.queue_prompt(deleted_active.clone(), "stale queued action");
    engine.open_session(deleted_active.clone());
    engine.open_session("ses_test");
    engine.refresh_sessions();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        state.prompts.lock().unwrap().len(),
        prompts_before_retired_action
    );
    assert!(engine.active_session().is_none());
    assert!(engine.view(&deleted_active).is_none());
    assert!(engine.view("ses_test").is_none());
    assert!(
        !engine
            .sessions()
            .iter()
            .any(|summary| summary.id == "ses_test")
    );

    tokio::time::timeout(Duration::from_secs(3), engine.shutdown_and_wait())
        .await
        .expect("engine did not finish application shutdown");
}

async fn open_test_workspace(engine: &Engine, root: &std::path::Path) -> String {
    let directory = root.to_string_lossy().into_owned();
    let mut updates = engine.subscribe();
    engine.open_directory(directory.clone());
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let EngineUpdate::WorkspaceOpened { directory: opened, result } = updates.recv().await.unwrap()
                && opened == directory { break result.unwrap(); }
        }
    }).await.expect("fixture workspace did not open")
}

async fn wait_for(timeout: Duration, mut condition: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + timeout;
    while tokio::time::Instant::now() < deadline {
        if condition() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("condition not met within {timeout:?}");
}

async fn info() -> Json<Value> {
    Json(json!({ "version": "2.1.4", "pid": 4242 }))
}

async fn sessions() -> Json<Value> {
    Json(json!({ "data": [session_json()], "cursor": {} }))
}

async fn session(Path(id): Path<String>, State(state): State<TestState>) -> Json<Value> {
    let mut summary = session_json();
    if let Some(index) = id
        .strip_prefix("ses_workspace_")
        .and_then(|n| n.parse::<usize>().ok())
    {
        summary["id"] = json!(id);
        summary["location"]["directory"] = json!(state.created_workspaces.lock().unwrap()[index]);
    }
    Json(json!({ "data": summary }))
}

async fn remove_session(
    Path(id): Path<String>,
    State(state): State<TestState>,
) -> impl IntoResponse {
    state.session_deletes.lock().unwrap().push(id);
    if state
        .deletes_to_fail
        .try_update(Ordering::SeqCst, Ordering::SeqCst, |count| {
            count.checked_sub(1)
        })
        .is_ok()
    {
        (
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"message":"Deliberate delete rejection"})),
        )
    } else {
        (axum::http::StatusCode::NO_CONTENT, Json(Value::Null))
    }
}

async fn create_workspace(State(state): State<TestState>, Json(body): Json<Value>) -> Json<Value> {
    let mut workspaces = state.created_workspaces.lock().unwrap();
    let id = format!("ses_workspace_{}", workspaces.len());
    let directory = body["location"]["directory"].as_str().unwrap().to_string();
    workspaces.push(directory.clone());
    let mut summary = session_json();
    summary["id"] = json!(id);
    summary["location"]["directory"] = json!(directory);
    Json(json!({ "data": summary }))
}

fn session_json() -> Value {
    json!({
        "id": "ses_test",
        "title": "Test session",
        "projectID": "proj",
        "model": { "modelID": "mock-model", "providerID": "mock", "variant": "high" },
        "cost": 0,
        "tokens": { "input": 0, "output": 0, "reasoning": 0, "cache": { "read": 0, "write": 0 } },
        "time": { "created": 1, "updated": 2 },
        "location": { "directory": "/tmp/vela-test" }
    })
}

async fn models() -> Json<Value> {
    Json(json!({ "data": [
            { "id": "mock-model", "providerID": "mock", "name": "Mock Model", "limit": { "context": 100000 }, "variants":[{"id":"low"}, "high"] },
            { "id": "disabled", "providerID": "mock", "enabled":false },
            { "id":"missing-provider" }
        ] }))
}

async fn default_model() -> Json<Value> {
    Json(
        json!({ "data": { "id": "default-model", "providerID": "mock", "name": "Default Model" } }),
    )
}

async fn integrations(
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Json<Value> {
    assert_eq!(
        query.get("location[directory]").map(String::as_str),
        Some("/tmp/vela-test")
    );
    Json(json!({"data": [
        {"id":"openai", "name":"OpenAI", "methods":[{"type":"key","form":[]}],
            "connections":[{"type":"credential","id":"credential-1","label":"Fixture", "value":"not-public"}]},
        {"id":"opencode-go", "name":"OpenCode Go", "methods":[], "connections":[]},
        {"id":"unlisted", "name":"Unsupported"}
    ]}))
}

async fn connect_provider_key(
    Path(id): Path<String>,
    Query(query): Query<std::collections::HashMap<String, String>>,
    State(state): State<TestState>,
    Json(body): Json<Value>,
) -> axum::response::Response {
    assert_eq!(id, "openai");
    assert_eq!(
        query.get("location[directory]").map(String::as_str),
        Some("/tmp/vela-test")
    );
    state.provider_keys.lock().unwrap().push(body.clone());
    if body["key"] == "reject-secret-fixture" {
        (
            axum::http::StatusCode::BAD_REQUEST,
            Json(json!({"message":"echoed reject-secret-fixture must not reach the UI"})),
        )
            .into_response()
    } else {
        axum::http::StatusCode::NO_CONTENT.into_response()
    }
}

async fn remove_provider_credential(
    Path(id): Path<String>,
    State(state): State<TestState>,
) -> axum::http::StatusCode {
    state.provider_removals.lock().unwrap().push(id);
    axum::http::StatusCode::NO_CONTENT
}

async fn agents() -> Json<Value> {
    Json(json!({ "data": [ { "id": "build", "name": "Build" } ] }))
}

async fn switch_model(
    State(state): State<TestState>,
    Path(_id): Path<String>,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    let rejected = body.pointer("/model/id").and_then(Value::as_str) == Some("reject-selection");
    state.switches.lock().unwrap().push(("model".into(), body));
    if rejected {
        (
            axum::http::StatusCode::BAD_REQUEST,
            Json(json!({"message":"Deliberate model rejection"})),
        )
    } else {
        (axum::http::StatusCode::OK, Json(json!({})))
    }
}

async fn switch_agent(
    State(state): State<TestState>,
    Path(_id): Path<String>,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    state.switches.lock().unwrap().push(("agent".into(), body));
    Json(json!({}))
}

async fn inbox(State(state): State<TestState>) -> Json<Value> {
    state.inbox_requests.fetch_add(1, Ordering::SeqCst);
    if !state.inbox_available.load(Ordering::SeqCst) {
        return Json(json!({ "data": [] }));
    }
    Json(json!({
        "data": [{
            "id": "inbox-1",
            "sessionID": "ses_test",
            "time": { "created": 1 },
            "type": "user",
            "payload": { "text": "queued follow-up" },
            "delivery": "queue"
        }]
    }))
}

async fn cancel_inbox(
    State(state): State<TestState>,
    Path((_id, iid)): Path<(String, String)>,
) -> impl IntoResponse {
    state
        .inbox_actions
        .lock()
        .unwrap()
        .push(("cancel".into(), json!({ "id": iid })));
    Json(json!({}))
}

async fn steer_inbox(
    State(state): State<TestState>,
    Path((_id, iid)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> axum::response::Response {
    state
        .inbox_actions
        .lock()
        .unwrap()
        .push(("steer".into(), body));
    if state.steer_to_conflict.load(Ordering::SeqCst) {
        return (
            axum::http::StatusCode::CONFLICT,
            Json(json!({
                "tag": "ConflictError",
                "message": format!("Pending input cannot change to steer: {iid}"),
                "resource": iid
            })),
        )
            .into_response();
    }
    if state.steer_to_fail.load(Ordering::SeqCst) {
        return (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "steer failed" })),
        )
            .into_response();
    }
    Json(json!({ "id": iid })).into_response()
}

async fn messages(State(state): State<TestState>) -> impl IntoResponse {
    let blocked = state.block_next_history.swap(false, Ordering::SeqCst);
    let with_live_prefix = blocked && state.history_with_live_prefix.swap(false, Ordering::SeqCst);
    let fail = blocked && state.fail_blocked_history.swap(false, Ordering::SeqCst);
    state.message_requests.fetch_add(1, Ordering::SeqCst);
    if blocked {
        state.history_release.notified().await;
    }
    if fail {
        return (axum::http::StatusCode::SERVICE_UNAVAILABLE, Json(json!({
            "message": "Disposable history failure"
        })));
    }
    let mut response = json!({
        "data": [
            { "id": "msg_u", "type": "user", "time": { "created": 1 }, "text": "hello from replay" },
            { "id": "msg_a", "type": "assistant", "agent": "build", "model": { "id": "demo" },
              "time": { "created": 2, "completed": 3 }, "finish": "stop",
              "content": [
                  { "type": "text", "text": "assistant replay" },
                  { "type": "tool", "id": "prt_todo", "callID": "call_todo", "tool": "todowrite",
                    "state": { "status": "completed", "metadata": { "todos": [
                        { "id": "t1", "content": "Replay todos", "status": "completed", "priority": "high" },
                        { "id": "t2", "content": "Show dock", "status": "in_progress" }
                    ] } } }
              ] }
        ],
        "cursor": {}
    });
    if with_live_prefix {
        response["data"].as_array_mut().unwrap().push(json!({
            "id": "hydrate-live", "type": "assistant", "time": { "created": 4 },
            "content": [{ "type": "text", "id": "hydrate-live-text", "text": "live during" }]
        }));
    }
    (axum::http::StatusCode::OK, Json(response))
}

async fn prompt(
    State(state): State<TestState>,
    Path(_id): Path<String>,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    state.prompts.lock().unwrap().push(body);
    if state
        .prompts_to_fail
        .try_update(Ordering::SeqCst, Ordering::SeqCst, |count| {
            count.checked_sub(1)
        })
        .is_ok()
    {
        return (
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"message":"Disposable prompt failure"})),
        )
            .into_response();
    }
    Json(json!({})).into_response()
}

async fn interrupt(Path(_id): Path<String>) -> impl IntoResponse {
    Json(json!({}))
}

async fn stage_revert(
    State(state): State<TestState>,
    Path(_id): Path<String>,
    Json(body): Json<Value>,
) -> Json<Value> {
    state.revert_stages.lock().unwrap().push(body.clone());
    Json(json!({
        "data": {
            "messageID": body.get("messageID").cloned().unwrap_or(Value::Null),
            "files": []
        }
    }))
}

async fn commit_revert(State(state): State<TestState>, Path(_id): Path<String>) -> impl IntoResponse {
    state.revert_commits.fetch_add(1, Ordering::SeqCst);
    if state.revert_fail_commit.load(Ordering::SeqCst) {
        (
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"message":"Disposable revert commit failure"})),
        )
            .into_response()
    } else {
        axum::http::StatusCode::NO_CONTENT.into_response()
    }
}

async fn clear_revert(State(state): State<TestState>, Path(_id): Path<String>) -> impl IntoResponse {
    state.revert_clears.fetch_add(1, Ordering::SeqCst);
    axum::http::StatusCode::NO_CONTENT
}

async fn list_forms(State(state): State<TestState>, Path(_id): Path<String>) -> Json<Value> {
    Json(json!({ "data": state.forms.lock().unwrap().clone() }))
}

async fn list_location_forms(State(state): State<TestState>) -> Json<Value> {
    Json(json!({ "data": state.location_forms.lock().unwrap().clone() }))
}

async fn reply_form(
    State(state): State<TestState>,
    Path((_id, form_id)): Path<(String, String)>,
    headers: axum::http::HeaderMap,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    state.form_replies.lock().unwrap().push(json!({
        "formID": form_id,
        "body": body,
        "directory": headers.get("x-opencode-directory").and_then(|value| value.to_str().ok())
    }));
    axum::http::StatusCode::NO_CONTENT
}

async fn cancel_form(
    State(state): State<TestState>,
    Path((_id, form_id)): Path<(String, String)>,
) -> impl IntoResponse {
    state.form_cancels.lock().unwrap().push(form_id);
    axum::http::StatusCode::NO_CONTENT
}

async fn compact_session(
    State(state): State<TestState>,
    Path(_id): Path<String>,
) -> impl IntoResponse {
    state.compacts.fetch_add(1, Ordering::SeqCst);
    Json(json!({"data":{"compaction":{"status":"running"}}}))
}

async fn run_command(
    State(state): State<TestState>,
    Path(_id): Path<String>,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    state.commands.lock().unwrap().push(body);
    axum::http::StatusCode::NO_CONTENT
}

async fn list_skills(_: axum::extract::Query<std::collections::HashMap<String, String>>) -> Json<Value> {
    Json(json!({"data":[{"id":"skill_review","name":"review","description":"Review code"}]}))
}

async fn list_commands(
    _: axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Json<Value> {
    Json(json!({"data":[{"name":"deploy","description":"Deploy the app"}]}))
}

async fn find_files(
    _: axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Json<Value> {
    Json(json!({"data":[
        {"path":"src/main.rs","type":"file"},
        {"path":".vela-recovery/secret","type":"file"},
        {"path":"README.md","type":"file"}
    ]}))
}

async fn activate_skill(
    State(state): State<TestState>,
    Path(_id): Path<String>,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    state
        .skill_activations
        .lock()
        .unwrap()
        .push(body["id"].as_str().unwrap_or_default().to_owned());
    axum::http::StatusCode::NO_CONTENT
}

async fn permissions() -> Json<Value> {
    Json(json!([]))
}

async fn reply(
    State(state): State<TestState>,
    Path((_id, _rid)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    state.replies.lock().unwrap().push(body);
    Json(json!({}))
}

async fn event_stream(
    State(state): State<TestState>,
) -> Sse<impl futures_util::Stream<Item = Result<Event, Infallible>>> {
    let receiver = state.events.subscribe();
    let stream = futures_util::stream::unfold(receiver, |mut receiver| async move {
        loop {
            match receiver.recv().await {
                Ok(value) => {
                    return Some((Ok(Event::default().data(value.to_string())), receiver));
                }
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(_) => return None,
            }
        }
    });
    Sse::new(stream)
}

// ---- Vela-scoped usage ledger --------------------------------------------

#[derive(Clone)]
struct UsageState {
    events: broadcast::Sender<Value>,
    history: Arc<Mutex<Vec<Value>>>,
    child_history: Arc<Mutex<Vec<Value>>>,
    late_child_history: Arc<Mutex<Vec<Value>>>,
    discover_late_child: Arc<AtomicBool>,
    prompts: Arc<AtomicUsize>,
    directory: String,
}

fn usage_session_json(directory: &str) -> Value {
    json!({
        "id": "ses_usage",
        "title": "Usage session",
        "projectID": "proj",
        "model": { "modelID": "mock-model", "providerID": "mock" },
        "cost": 0,
        "tokens": { "input": 0, "output": 0, "reasoning": 0, "cache": { "read": 0, "write": 0 } },
        "time": { "created": 1, "updated": 2 },
        "location": { "directory": directory }
    })
}

fn usage_child_session_json(directory: &str, id: &str, parent: &str) -> Value {
    json!({
        "id": id,
        "title": "Subagent session",
        "parentID": parent,
        "projectID": "proj",
        "model": { "modelID": "mock-model", "providerID": "mock" },
        "time": { "created": 2, "updated": 3 },
        "location": { "directory": directory }
    })
}

async fn usage_info() -> Json<Value> {
    Json(json!({ "version": "2.1.4", "pid": 4242 }))
}

async fn usage_sessions(State(state): State<UsageState>) -> Json<Value> {
    let mut sessions = vec![
        usage_session_json(&state.directory),
        usage_child_session_json(&state.directory, "ses_usage_child", "ses_usage"),
    ];
    if state.discover_late_child.load(Ordering::SeqCst) {
        sessions.push(usage_child_session_json(
            &state.directory,
            "ses_usage_late",
            "ses_usage",
        ));
    }
    Json(json!({ "data": sessions, "cursor": {} }))
}

async fn usage_session(State(state): State<UsageState>) -> Json<Value> {
    Json(json!({ "data": usage_session_json(&state.directory) }))
}

async fn usage_messages(
    State(state): State<UsageState>,
    Path(id): Path<String>,
) -> Json<Value> {
    let messages = match id.as_str() {
        "ses_usage_child" => state.child_history.lock().unwrap().clone(),
        "ses_usage_late" => state.late_child_history.lock().unwrap().clone(),
        _ => state.history.lock().unwrap().clone(),
    };
    Json(json!({ "data": messages, "cursor": {} }))
}

async fn usage_prompt(State(state): State<UsageState>, Json(_body): Json<Value>) -> impl IntoResponse {
    state.prompts.fetch_add(1, Ordering::SeqCst);
    Json(json!({ "id": "inbox" }))
}

async fn usage_inbox() -> Json<Value> {
    Json(json!({ "data": [] }))
}

async fn usage_permissions() -> Json<Value> {
    Json(json!([]))
}

async fn usage_models() -> Json<Value> {
    Json(json!({ "data": [{ "id": "mock-model", "providerID": "mock", "name": "Mock" }] }))
}

async fn usage_default_model() -> Json<Value> {
    Json(json!({ "data": { "id": "mock-model", "providerID": "mock", "name": "Mock" } }))
}

async fn usage_agents() -> Json<Value> {
    Json(json!({ "data": [{ "id": "build", "name": "Build" }] }))
}

async fn usage_integrations() -> Json<Value> {
    Json(json!({ "data": [] }))
}

async fn usage_event_stream(
    State(state): State<UsageState>,
) -> Sse<impl futures_util::Stream<Item = Result<Event, Infallible>>> {
    let receiver = state.events.subscribe();
    let stream = futures_util::stream::unfold(receiver, |mut receiver| async move {
        loop {
            match receiver.recv().await {
                Ok(value) => return Some((Ok(Event::default().data(value.to_string())), receiver)),
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(_) => return None,
            }
        }
    });
    Sse::new(stream)
}

fn usage_now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

async fn wait_for_window(engine: &Engine, session_id: &str) -> vela_engine::DriveWindow {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(window) = engine
            .usage_open_windows()
            .into_iter()
            .find(|window| window.session_id == session_id)
        {
            return window;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "no drive window for {session_id}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn usage_message(id: &str, created_at: i64, input: u64, output: u64, cost: f64) -> Value {
    json!({
        "id": id,
        "role": "assistant",
        "agent": "build",
        "model": { "id": "mock-model", "providerID": "mock" },
        "time": { "created": created_at, "completed": created_at + 1 },
        "cost": cost,
        "tokens": {
            "input": input,
            "output": output,
            "reasoning": 0,
            "cache": { "read": 0, "write": 0 }
        },
        "finish": "stop",
        "parts": [{ "type": "text", "text": "answer" }]
    })
}

/// Shared fixture for the usage-ledger engine tests: a fake OpenCode that
/// streams from `state.events` and answers the history, prompt, and session
/// routes the engine needs while a drive window is open.
async fn spawn_usage_engine(root: &std::path::Path, state: &UsageState) -> Engine {
    let app = Router::new()
        .route("/api/info", get(usage_info))
        .route("/api/session", get(usage_sessions))
        .route("/api/session/{id}", get(usage_session))
        .route("/api/session/{id}/message", get(usage_messages))
        .route("/api/session/{id}/prompt", post(usage_prompt))
        .route("/api/session/{id}/inbox", get(usage_inbox))
        .route("/api/permission/request", get(usage_permissions))
        .route("/api/model", get(usage_models))
        .route("/api/model/default", get(usage_default_model))
        .route("/api/agent", get(usage_agents))
        .route("/api/integration", get(usage_integrations))
        .route("/api/event", get(usage_event_stream))
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    std::fs::create_dir(root.join("opencode")).unwrap();
    let service_file = root.join("opencode/service.json");
    std::fs::write(
        &service_file,
        serde_json::to_vec(&json!({
            "url": format!("http://{address}"),
            "pid": 4242,
            "version": "2.1.4"
        }))
        .unwrap(),
    )
    .unwrap();
    let fake_cli = root.join("opencode-fixture");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(&fake_cli, "#!/bin/sh\nsleep 0.1\nprintf 'opencode v2.1.4\\n'\n").unwrap();
        std::fs::set_permissions(&fake_cli, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let engine = Engine::spawn(
        EngineConfig {
            data_dir: Some(root.to_path_buf()),
            service_file: Some(service_file),
            opencode_binary: Some(fake_cli),
            ..Default::default()
        },
        &tokio::runtime::Handle::current(),
    );
    wait_for(Duration::from_secs(10), || {
        engine.connection() == vela_engine::ConnectionState::Ready
    })
    .await;
    engine
}

/// A terminal event stamped by the runtime when it was emitted, not when Vela
/// processed it.
fn usage_terminal(state: &UsageState, session: &str, kind: &str, created: i64) {
    state
        .events
        .send(json!({
            "created": created,
            "type": kind,
            "data": { "sessionID": session }
        }))
        .unwrap();
}

/// A terminal event can belong to a turn that ended before Vela opened a new
/// window: it is emitted by another client, stays queued in the SSE batch, and
/// is processed after the prompt. Closing on it would end the new turn before
/// its assistant message exists, and the reconcile would find nothing to
/// record. Turn-scoped closure keeps the window open for its own turn.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn usage_stale_terminal_does_not_close_a_newer_window() {
    let (events, _) = broadcast::channel(64);
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let directory = workspace.to_string_lossy().into_owned();
    let state = UsageState {
        events: events.clone(),
        history: Arc::new(Mutex::new(Vec::new())),
        child_history: Arc::new(Mutex::new(Vec::new())),
        late_child_history: Arc::new(Mutex::new(Vec::new())),
        discover_late_child: Arc::new(AtomicBool::new(false)),
        prompts: Arc::default(),
        directory,
    };
    let engine = spawn_usage_engine(temp.path(), &state).await;

    engine.prompt("ses_usage", "turn after another client's terminal");
    wait_for(Duration::from_secs(5), || {
        state.prompts.load(Ordering::SeqCst) == 1
    })
    .await;
    let window = wait_for_window(&engine, "ses_usage").await;

    // Standalone turn's `execution.succeeded`, emitted 15 ms before this window
    // opened and delivered afterwards. It proves an earlier turn ended.
    usage_terminal(
        &state,
        "ses_usage",
        "session.execution.succeeded",
        window.opened_at_ms - 15,
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        engine
            .usage_open_windows()
            .iter()
            .any(|open| open.session_id == "ses_usage"),
        "a terminal stamped before the window opened closed it: {:?}",
        engine.usage_open_windows()
    );

    // The window's own message, created after that stale terminal: recorded.
    let live_at = usage_now_ms();
    state
        .events
        .send(json!({"type":"message.updated","data":{
            "sessionID":"ses_usage",
            "info": usage_message("msg_current_turn", live_at, 100, 20, 0.01)
        }}))
        .unwrap();
    wait_for(Duration::from_secs(5), || engine.usage_rows().len() == 1).await;
    assert_eq!(engine.usage_rows()[0].message_id, "msg_current_turn");
    assert!(
        engine
            .usage_open_windows()
            .iter()
            .any(|open| open.session_id == "ses_usage"),
        "recording the message must not depend on a closed window"
    );

    // The current turn's own terminal is stamped after the open: it closes.
    usage_terminal(&state, "ses_usage", "session.idle", usage_now_ms());
    wait_for(Duration::from_secs(5), || {
        engine
            .usage_open_windows()
            .iter()
            .all(|open| open.session_id != "ses_usage")
    })
    .await;
    assert_eq!(
        engine.usage_rows().len(),
        1,
        "the reconcile after the real close must not duplicate the row"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn usage_ledger_records_only_vela_driven_turns() {
    let (events, _) = broadcast::channel(64);
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let directory = workspace.to_string_lossy().into_owned();
    let history = Arc::new(Mutex::new(vec![
        // Hydration history from a standalone OpenCode run: viewing it must
        // never produce ledger rows.
        usage_message("msg_history", 100, 9_000, 1_000, 9.0),
    ]));
    let state = UsageState {
        events: events.clone(),
        history: history.clone(),
        child_history: Arc::new(Mutex::new(Vec::new())),
        late_child_history: Arc::new(Mutex::new(Vec::new())),
        discover_late_child: Arc::new(AtomicBool::new(false)),
        prompts: Arc::default(),
        directory: directory.clone(),
    };
    let engine = spawn_usage_engine(temp.path(), &state).await;

    // Hydration must not record, even though the replayed assistant message
    // carries tokens and a cost.
    engine.open_session("ses_usage");
    wait_for(Duration::from_secs(5), || {
        engine.view("ses_usage").is_some_and(|view| !view.blocks().is_empty())
    })
    .await;
    assert!(engine.usage_rows().is_empty(), "hydration recorded usage rows");

    // A live message with no drive window is standalone OpenCode spend.
    let standalone_at = usage_now_ms();
    state
        .events
        .send(json!({"type":"message.updated","data":{
            "sessionID":"ses_usage",
            "info": usage_message("msg_standalone", standalone_at, 700, 70, 0.7)
        }}))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert!(
        engine.usage_rows().is_empty(),
        "a message outside every drive window was recorded"
    );

    // Cumulative snapshot: real session truth, never per-message attribution.
    // Until Vela drives the session it is not Vela spend, so unattributed stays
    // unknown rather than reporting the whole snapshot.
    state
        .events
        .send(json!({"type":"session.usage.updated","data":{
            "sessionID":"ses_usage",
            "cost": 0.5,
            "tokens": { "input": 5_000, "output": 1_000, "reasoning": 0,
                        "cache": { "read": 0, "write": 0 } }
        }}))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(engine.usage_rows().is_empty());
    assert!(
        engine.usage_unattributed("ses_usage").is_none(),
        "an undriven session must not report unattributed spend"
    );

    // Vela dispatches the prompt: the drive window opens and the cumulative
    // 6_000 tokens from the standalone run are captured as the baseline.
    engine.prompt("ses_usage", "measure this turn");
    wait_for(Duration::from_secs(5), || {
        state.prompts.load(Ordering::SeqCst) == 1
    })
    .await;
    let at_window_open = engine.usage_unattributed("ses_usage").unwrap();
    assert_eq!(
        at_window_open.baseline_total_tokens, 6_000,
        "the first window must baseline the pre-Vela session total"
    );
    assert_eq!(at_window_open.unattributed_tokens, 0);

    let live_at = usage_now_ms();
    state
        .events
        .send(json!({"type":"message.updated","data":{
            "sessionID":"ses_usage",
            "info": usage_message("msg_live", live_at, 100, 20, 0.01)
        }}))
        .unwrap();
    wait_for(Duration::from_secs(5), || engine.usage_rows().len() == 1).await;
    let live = &engine.usage_rows()[0];
    assert_eq!(live.message_id, "msg_live");
    assert_eq!(live.input, 100, "input must stay cache-exclusive");
    assert_eq!(live.provider, "mock");
    assert_eq!(live.agent, "build");
    assert_eq!(live.model, "mock-model");

    // A subagent announced while the parent's window is open: its live message
    // is recorded under the child, still scoped to the parent's window.
    state
        .events
        .send(json!({"type":"session.created","data":{"info":{
            "id":"ses_usage_child",
            "title":"Subagent",
            "parentID":"ses_usage",
            "location":{"directory": directory.clone()},
            "time":{"created":1,"updated":2}
        }}}))
        .unwrap();
    state
        .events
        .send(json!({"type":"message.updated","data":{
            "sessionID":"ses_usage_child",
            "info": usage_message("msg_child_live", live_at + 2, 300, 30, 0.003)
        }}))
        .unwrap();
    wait_for(Duration::from_secs(5), || engine.usage_rows().len() == 2).await;
    let child_live = engine
        .usage_rows()
        .into_iter()
        .find(|row| row.message_id == "msg_child_live")
        .unwrap();
    assert_eq!(child_live.session_id, "ses_usage_child");
    assert_eq!(child_live.parent_session_id.as_deref(), Some("ses_usage"));

    // Add messages the stream never delivered. The idle reconcile must recover
    // them from GET .../message for the parent, the announced child, and a child
    // that only exists in the runtime inventory at close time.
    let mut recovered = usage_message("msg_recovered", live_at + 1, 5, 5, 0.001);
    recovered["tokens"]["cache"]["read"] = json!(40);
    history
        .lock()
        .unwrap()
        .push(usage_message("msg_history2", 50, 4_000, 400, 4.0));
    history.lock().unwrap().push(recovered);
    {
        let mut child = state.child_history.lock().unwrap();
        child.push(usage_message("msg_child_live", live_at + 2, 300, 30, 0.003));
        child.push(usage_message("msg_child_recovered", live_at + 3, 40, 4, 0.0004));
    }
    state
        .late_child_history
        .lock()
        .unwrap()
        .push(usage_message("msg_late_child", live_at + 4, 50, 5, 0.0005));
    state.discover_late_child.store(true, Ordering::SeqCst);
    state
        .events
        .send(json!({"type":"session.idle","data":{"sessionID":"ses_usage"}}))
        .unwrap();
    wait_for(Duration::from_secs(5), || engine.usage_rows().len() == 5).await;
    let mut ids = engine
        .usage_rows()
        .into_iter()
        .map(|row| row.message_id)
        .collect::<Vec<_>>();
    ids.sort();
    assert_eq!(
        ids,
        [
            "msg_child_live",
            "msg_child_recovered",
            "msg_late_child",
            "msg_live",
            "msg_recovered"
        ]
    );
    let rows = engine.usage_rows();
    assert_eq!(
        rows.iter().filter(|row| row.session_id == "ses_usage").count(),
        2
    );
    assert_eq!(
        rows.iter().filter(|row| row.session_id == "ses_usage_child").count(),
        2
    );
    for row in rows
        .iter()
        .filter(|row| row.session_id != "ses_usage")
    {
        assert_eq!(
            row.parent_session_id.as_deref(),
            Some("ses_usage"),
            "descendant rows must keep their parent link"
        );
    }
    let recovered_row = rows
        .iter()
        .find(|row| row.message_id == "msg_recovered")
        .unwrap();
    assert_eq!(recovered_row.cache_read, 40);
    assert_eq!(recovered_row.prompt_tokens(), 5 + 40);
    // The hydration-only history rows (created before the window) stayed out.
    assert!(rows.iter().all(|row| row.message_id != "msg_history"
        && row.message_id != "msg_history2"));

    // Replaying the closed window changes nothing.
    state
        .events
        .send(json!({"type":"message.updated","data":{
            "sessionID":"ses_usage",
            "info": usage_message("msg_live", live_at, 100, 20, 0.01)
        }}))
        .unwrap();
    state
        .events
        .send(json!({"type":"session.idle","data":{"sessionID":"ses_usage"}}))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(engine.usage_rows().len(), 5, "replay appended duplicate rows");

    // A later cumulative snapshot: 6_200 tokens (0.53) total. The delta above
    // the 6_000 baseline is 200 tokens; parent rows account for 170 of them, so
    // exactly 30 tokens / 0.019 are unattributed.
    state
        .events
        .send(json!({"type":"session.usage.updated","data":{
            "sessionID":"ses_usage",
            "cost": 0.53,
            "tokens": { "input": 5_105, "output": 1_055, "reasoning": 0,
                        "cache": { "read": 40, "write": 0 } }
        }}))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let totals = engine.usage_totals();
    assert_eq!(totals.messages, 5);
    let unattributed = engine.usage_unattributed("ses_usage").unwrap();
    assert_eq!(unattributed.baseline_total_tokens, 6_000);
    assert_eq!(unattributed.snapshot_total_tokens, 6_200);
    assert_eq!(unattributed.recorded_total_tokens, 170);
    assert_eq!(unattributed.unattributed_tokens, 30);
    assert!((unattributed.unattributed_cost - 0.019).abs() < 1e-9);

    // Defect 1: a new prompt closes the previous window for that session. The
    // close is not reconciled, so a late message from the prior turn (created
    // inside its old bounds but before the new dispatch) is not recorded.
    engine.prompt("ses_usage", "second turn");
    wait_for(Duration::from_secs(5), || {
        state.prompts.load(Ordering::SeqCst) == 2
    })
    .await;
    let second_window = wait_for_window(&engine, "ses_usage").await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    engine.prompt("ses_usage", "third turn");
    wait_for(Duration::from_secs(5), || {
        state.prompts.load(Ordering::SeqCst) == 3
    })
    .await;
    let third_window = wait_for_window(&engine, "ses_usage").await;
    assert!(
        third_window.opened_at_ms > second_window.opened_at_ms,
        "the new prompt must open a new window: {second_window:?} {third_window:?}"
    );
    let rows_before_closed_tail = engine.usage_rows().len();
    state
        .events
        .send(json!({"type":"message.updated","data":{
            "sessionID":"ses_usage",
            "info": usage_message("msg_after_previous_close", second_window.opened_at_ms + 1, 12, 3, 0.001)
        }}))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        engine.usage_rows().len(),
        rows_before_closed_tail,
        "a message from the closed window was recorded"
    );
    assert!(engine.usage_rows().iter().all(|row| row.message_id != "msg_after_previous_close"));

    // Defect 1: a runtime disconnect closes every window without reconcile,
    // and a reconnect must not silently reopen one. A message after reconnect
    // is therefore standalone use, not Vela spend.
    state
        .events
        .send(json!({"type":"server.disconnected"}))
        .unwrap();
    wait_for(Duration::from_secs(5), || engine.usage_open_windows().is_empty()).await;
    wait_for(Duration::from_secs(10), || {
        engine.connection() == vela_engine::ConnectionState::Ready
    })
    .await;
    let rows_before_reconnect = engine.usage_rows().len();
    state
        .events
        .send(json!({"type":"message.updated","data":{
            "sessionID":"ses_usage",
            "info": usage_message("msg_after_reconnect", usage_now_ms(), 44, 4, 0.002)
        }}))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        engine.usage_rows().len(),
        rows_before_reconnect,
        "a reconnect reopened or leaked a drive window"
    );
    assert!(engine.usage_rows().iter().all(|row| row.message_id != "msg_after_reconnect"));
    assert!(engine.usage_open_windows().is_empty());

    // A window left open at shutdown is reaped on the next launch: no rows are
    // invented for the gap, and the window cannot absorb later standalone use.
    // A later window must not reset the baseline either.
    engine.prompt("ses_usage", "interrupted by shutdown");
    wait_for(Duration::from_secs(5), || {
        state.prompts.load(Ordering::SeqCst) == 4
    })
    .await;
    engine.shutdown_and_wait().await;
    let reloaded = Engine::spawn(
        EngineConfig {
            data_dir: Some(temp.path().to_path_buf()),
            ..Default::default()
        },
        &tokio::runtime::Handle::current(),
    );
    assert_eq!(reloaded.usage_rows().len(), 5);
    assert_eq!(reloaded.usage_totals().total, totals.total);
    assert!(reloaded.usage_open_windows().is_empty(), "stale window was restored");
    assert_eq!(reloaded.usage_rows().len(), 5, "restart invented rows");
    // The baseline and latest snapshot survived the restart: the same 30
    // tokens remain unattributed instead of the snapshot being re-baselined.
    let reloaded_unattributed = reloaded.usage_unattributed("ses_usage").unwrap();
    assert_eq!(reloaded_unattributed.baseline_total_tokens, 6_000);
    assert_eq!(reloaded_unattributed.unattributed_tokens, 30);
    reloaded.shutdown_and_wait().await;
}

// ---- Tangent conversations -------------------------------------------------
//
// A tangent is not a second runtime session: its prompts go to the parent
// session and ending it reverts the runtime's history to the boundary message.
// These tests exercise that primitive (stage + commit), the persisted boundary
// recovery on open, the busy guard, and idempotency.

#[derive(Clone)]
struct TangentState {
    side: Arc<Mutex<Vec<Value>>>,
    events: broadcast::Sender<Value>,
    stages: Arc<Mutex<Vec<Value>>>,
    commits: Arc<AtomicUsize>,
    clears: Arc<AtomicUsize>,
    fail_commit: Arc<AtomicBool>,
    history_requests: Arc<AtomicUsize>,
}

impl TangentState {
    fn new() -> Self {
        let (events, _) = broadcast::channel(64);
        Self {
            events,
            side: Arc::default(),
            stages: Arc::default(),
            commits: Arc::default(),
            clears: Arc::default(),
            fail_commit: Arc::default(),
            history_requests: Arc::default(),
        }
    }
}

async fn start_tangent_server(
    state: TangentState,
) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
    let app = Router::new()
        .route("/api/info", get(info))
        .route("/api/session", get(tangent_sessions))
        .route("/api/session/{id}", get(tangent_session))
        .route("/api/session/{id}/message", get(tangent_messages))
        .route("/api/session/{id}/prompt", post(tangent_prompt))
        .route("/api/session/{id}/revert/stage", post(tangent_stage_revert))
        .route("/api/session/{id}/revert/commit", post(tangent_commit_revert))
        .route("/api/session/{id}/revert", delete(tangent_clear_revert))
        .route("/api/permission/request", get(harness_permissions))
        .route("/api/event", get(tangent_event_stream))
        .with_state(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (address, server)
}

fn spawn_tangent_engine(root: &std::path::Path, address: std::net::SocketAddr) -> Engine {
    // `create_dir_all`: a second engine reuses the profile after the restart
    // leg of the recovery test.
    std::fs::create_dir_all(root.join("opencode")).unwrap();
    let service_file = root.join("opencode/service.json");
    write_service_registration(&service_file, address);
    let fake_cli = root.join("opencode-fixture");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(
            &fake_cli,
            "#!/bin/sh\nsleep 0.1\nprintf 'opencode v2.1.4\\n'\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake_cli, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    Engine::spawn(
        EngineConfig {
            data_dir: Some(root.to_path_buf()),
            service_file: Some(service_file),
            opencode_binary: Some(fake_cli),
            dsh_binary: Some(root.join("missing-dsh")),
            ..Default::default()
        },
        &tokio::runtime::Handle::current(),
    )
}

fn tangent_session_json() -> Value {
    json!({
        "id": "ses_tangent",
        "title": "Tangent parent",
        "projectID": "proj",
        "model": { "modelID": "mock-model", "providerID": "mock" },
        "cost": 0,
        "tokens": { "input": 0, "output": 0, "reasoning": 0, "cache": { "read": 0, "write": 0 } },
        "time": { "created": 1, "updated": 2 },
        "location": { "directory": "/tmp/vela-tangent" }
    })
}

async fn tangent_sessions() -> Json<Value> {
    Json(json!({ "data": [tangent_session_json()], "cursor": {} }))
}

async fn tangent_session(Path(id): Path<String>) -> Json<Value> {
    let mut summary = tangent_session_json();
    summary["id"] = json!(id);
    Json(json!({ "data": summary }))
}

async fn tangent_prompt(State(state): State<TangentState>, Json(body): Json<Value>) -> Json<Value> {
    let mut side = state.side.lock().unwrap();
    let i = side.len();
    side.push(json!({"id":format!("side_{i}"),"type":"user","text":body["text"]}));
    side.push(json!({"id":format!("reply_{i}"),"type":"assistant","finish":"stop",
        "content":[{"type":"text","text":"Side answer"}]}));
    Json(json!({"id":"inbox"}))
}

async fn side_question(engine: &Engine, state: &TangentState) {
    let previous = state.side.lock().unwrap().len();
    engine.prompt_tangent("ses_tangent".into(), "Side question".into());
    wait_for(Duration::from_secs(5), || state.side.lock().unwrap().len() > previous).await;
}

async fn tangent_messages(State(state): State<TangentState>) -> Json<Value> {
    state.history_requests.fetch_add(1, Ordering::SeqCst);
    let mut history = json!({
        "data": [
            { "id": "msg_u", "type": "user", "time": { "created": 1 }, "text": "main question" },
            { "id": "msg_a", "type": "assistant", "agent": "build",
              "model": { "id": "demo" }, "time": { "created": 2, "completed": 3 },
              "finish": "stop",
              "content": [{ "type": "text", "text": "main answer" }] }
        ],
        "cursor": {}
    });
    history["data"].as_array_mut().unwrap().extend(state.side.lock().unwrap().clone());
    Json(history)
}

async fn tangent_stage_revert(
    State(state): State<TangentState>,
    Path(_id): Path<String>,
    Json(body): Json<Value>,
) -> Json<Value> {
    state.stages.lock().unwrap().push(body.clone());
    Json(json!({
        "data": { "messageID": body.get("messageID").cloned().unwrap_or(Value::Null), "files": [] }
    }))
}

async fn tangent_commit_revert(
    State(state): State<TangentState>,
    Path(_id): Path<String>,
) -> impl IntoResponse {
    state.commits.fetch_add(1, Ordering::SeqCst);
    if state.fail_commit.load(Ordering::SeqCst) {
        (
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"message":"Disposable tangent commit failure"})),
        )
            .into_response()
    } else {
        assert_eq!(state.stages.lock().unwrap().last().unwrap()["messageID"], "side_0");
        state.side.lock().unwrap().clear();
        axum::http::StatusCode::NO_CONTENT.into_response()
    }
}

async fn tangent_clear_revert(
    State(state): State<TangentState>,
    Path(_id): Path<String>,
) -> impl IntoResponse {
    state.clears.fetch_add(1, Ordering::SeqCst);
    axum::http::StatusCode::NO_CONTENT
}

async fn tangent_event_stream(
    State(state): State<TangentState>,
) -> Sse<impl futures_util::Stream<Item = Result<Event, Infallible>>> {
    let receiver = state.events.subscribe();
    let stream = futures_util::stream::unfold(receiver, |mut receiver| async move {
        loop {
            match receiver.recv().await {
                Ok(value) => return Some((Ok(Event::default().data(value.to_string())), receiver)),
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(_) => return None,
            }
        }
    });
    Sse::new(stream)
}

async fn tangent_started(
    updates: &mut broadcast::Receiver<EngineUpdate>,
    request_id: u64,
) -> (Option<vela_engine::TangentBoundary>, Option<String>) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(EngineUpdate::TangentStarted {
                request_id: responded,
                boundary,
                error,
                ..
            }) = updates.recv().await
                && responded == request_id
            {
                return (boundary, error);
            }
        }
    })
    .await
    .expect("tangent begin did not finish")
}

async fn tangent_finished(
    updates: &mut broadcast::Receiver<EngineUpdate>,
    request_id: u64,
) -> Option<String> {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(EngineUpdate::TangentFinished {
                request_id: responded,
                error,
                ..
            }) = updates.recv().await
                && responded == request_id
            {
                return error;
            }
        }
    })
    .await
    .expect("tangent end did not finish")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tangent_revert_discards_side_conversation_and_retries_failures() {
    let state = TangentState::new();
    let (address, server) = start_tangent_server(state.clone()).await;
    let temp = tempfile::tempdir().unwrap();
    let engine = spawn_tangent_engine(temp.path(), address);
    wait_for(Duration::from_secs(10), || {
        engine.connection() == vela_engine::ConnectionState::Ready
    })
    .await;

    engine.open_session("ses_tangent");
    wait_for(Duration::from_secs(5), || {
        engine
            .view("ses_tangent")
            .is_some_and(|view| view.blocks().len() >= 2)
    })
    .await;
    let mut updates = engine.subscribe();

    // Begin records the persisted boundary and confirms it.
    engine.begin_tangent(41, "ses_tangent", "msg_a");
    let (boundary, error) = tangent_started(&mut updates, 41).await;
    assert_eq!(error, None);
    let boundary = boundary.expect("begin confirms a boundary");
    assert_eq!(boundary.session_id, "ses_tangent");
    assert_eq!(boundary.boundary_message_id, "msg_a");
    assert!(!boundary.files, "a tangent keeps file edits by default");
    assert_eq!(engine.tangent("ses_tangent"), Some(boundary.clone()));
    assert_eq!(
        engine.settings().tangents.get("ses_tangent"),
        Some(&boundary),
        "the boundary is part of the persisted engine state"
    );

    // A second Begin reports the existing boundary instead of moving it.
    engine.begin_tangent(42, "ses_tangent", "msg_u");
    let (existing, error) = tangent_started(&mut updates, 42).await;
    assert_eq!(error, None);
    assert_eq!(
        existing.expect("existing boundary").boundary_message_id,
        "msg_a",
        "Begin must not move the revert anchor mid-tangent"
    );

    // Browsing without a submission never stages a revert.
    engine.end_tangent(420, "ses_tangent", false);
    assert_eq!(tangent_finished(&mut updates, 420).await, None);
    assert!(state.stages.lock().unwrap().is_empty());
    assert_eq!(state.commits.load(Ordering::SeqCst), 0);
    engine.begin_tangent(421, "ses_tangent", "msg_u");
    assert!(tangent_started(&mut updates, 421).await.1.is_some());
    engine.begin_tangent(422, "ses_tangent", "msg_a");
    assert!(tangent_started(&mut updates, 422).await.1.is_none());
    side_question(&engine, &state).await;
    side_question(&engine, &state).await;
    state.side.lock().unwrap().push(json!({"id":"foreign","type":"user","text":"main prompt"}));
    engine.end_tangent(423, "ses_tangent", false);
    assert!(tangent_finished(&mut updates, 423).await.is_some());
    assert!(state.stages.lock().unwrap().is_empty());
    state.side.lock().unwrap().pop();
    // The runtime removes the targeted user message and everything after it.
    let history_before = state.history_requests.load(Ordering::SeqCst);
    engine.end_tangent(43, "ses_tangent", false);
    assert_eq!(tangent_finished(&mut updates, 43).await, None);
    assert_eq!(
        state.stages.lock().unwrap().as_slice(),
        &[json!({"messageID":"side_0","files":false})]
    );
    assert_eq!(state.commits.load(Ordering::SeqCst), 1);
    assert_eq!(state.clears.load(Ordering::SeqCst), 0, "End reverts, never clears");
    assert_eq!(engine.tangent("ses_tangent"), None);
    wait_for(Duration::from_secs(3), || {
        state.history_requests.load(Ordering::SeqCst) >= history_before + 2
            && engine.view("ses_tangent").is_some_and(|view| view.blocks().len() == 2)
    })
    .await;
    assert_eq!(
        engine.view("ses_tangent").map(|view| view.blocks().len()),
        Some(2),
        "the reopened transcript is re-read from the runtime"
    );

    // End without a boundary is a success no-op.
    engine.end_tangent(44, "ses_tangent", true);
    assert_eq!(tangent_finished(&mut updates, 44).await, None);
    assert_eq!(
        state.stages.lock().unwrap().len(),
        1,
        "a no-op End must not issue a stage"
    );
    assert_eq!(state.commits.load(Ordering::SeqCst), 1);

    // A failed commit keeps the boundary so the side conversation stays
    // retryable, and reports the error.
    engine.begin_tangent(45, "ses_tangent", "msg_a");
    assert!(tangent_started(&mut updates, 45).await.1.is_none());
    side_question(&engine, &state).await;
    state.fail_commit.store(true, Ordering::SeqCst);
    engine.end_tangent(46, "ses_tangent", false);
    let failure = tangent_finished(&mut updates, 46).await;
    assert!(failure.is_some(), "a failed commit is reported");
    assert_eq!(
        engine.tangent("ses_tangent").map(|boundary| boundary.boundary_message_id),
        Some("msg_a".into()),
        "a failed commit must not clear the boundary"
    );
    state.fail_commit.store(false, Ordering::SeqCst);

    // Retrying the same End succeeds and finally clears the boundary.
    engine.end_tangent(47, "ses_tangent", false);
    assert_eq!(tangent_finished(&mut updates, 47).await, None);
    assert_eq!(engine.tangent("ses_tangent"), None);
    assert_eq!(state.stages.lock().unwrap().len(), 3);
    assert_eq!(state.commits.load(Ordering::SeqCst), 3);

    // Busy policy: End is rejected while a turn is active, and the boundary is
    // kept for the retry after idle.
    wait_for(Duration::from_secs(5), || engine.view("ses_tangent").is_some_and(|view| view.blocks().len() == 2)).await;
    engine.begin_tangent(48, "ses_tangent", "msg_a");
    assert!(tangent_started(&mut updates, 48).await.1.is_none());
    state
        .events
        .send(json!({"type":"session.status","data":{
            "sessionID":"ses_tangent","status":{"type":"busy"}
        }}))
        .unwrap();
    wait_for(Duration::from_secs(5), || {
        engine
            .view("ses_tangent")
            .is_some_and(|view| view.phase().is_active())
    })
    .await;
    let commits_before_busy_end = state.commits.load(Ordering::SeqCst);
    engine.end_tangent(49, "ses_tangent", false);
    let busy_error = tangent_finished(&mut updates, 49).await.expect("busy End is rejected");
    assert!(busy_error.contains("busy"), "the rejection is explicit: {busy_error}");
    assert_eq!(state.commits.load(Ordering::SeqCst), commits_before_busy_end);
    assert!(engine.tangent("ses_tangent").is_some(), "the boundary survives a rejected End");

    state
        .events
        .send(json!({"type":"session.status","data":{
            "sessionID":"ses_tangent","status":{"type":"idle"}
        }}))
        .unwrap();
    wait_for(Duration::from_secs(5), || {
        engine
            .view("ses_tangent")
            .is_some_and(|view| !view.phase().is_active())
    })
    .await;
    engine.end_tangent(50, "ses_tangent", false);
    assert_eq!(tangent_finished(&mut updates, 50).await, None);
    assert_eq!(engine.tangent("ses_tangent"), None);

    engine.shutdown_and_wait().await;
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn persisted_tangent_boundary_reverts_on_open_after_restart() {
    let state = TangentState::new();
    let (address, server) = start_tangent_server(state.clone()).await;
    let temp = tempfile::tempdir().unwrap();

    let first = spawn_tangent_engine(temp.path(), address);
    wait_for(Duration::from_secs(10), || {
        first.connection() == vela_engine::ConnectionState::Ready
    })
    .await;
    first.open_session("ses_tangent");
    wait_for(Duration::from_secs(5), || {
        first
            .view("ses_tangent")
            .is_some_and(|view| view.blocks().len() >= 2)
    })
    .await;
    let mut updates = first.subscribe();
    first.begin_tangent(51, "ses_tangent", "msg_a");
    assert!(tangent_started(&mut updates, 51).await.1.is_none());
    side_question(&first, &state).await;
    first.shutdown_and_wait().await;

    // The boundary survived the restart, and the new process knows it predates
    // itself and therefore must be completed before history is read.
    let persisted = Settings::load(Some(temp.path()));
    let boundary = persisted
        .tangents
        .get("ses_tangent")
        .expect("tangent boundary survived restart");
    assert_eq!(boundary.boundary_message_id, "msg_a");
    assert!(!boundary.files);

    let second = spawn_tangent_engine(temp.path(), address);
    wait_for(Duration::from_secs(10), || {
        second.connection() == vela_engine::ConnectionState::Ready
    })
    .await;
    assert_eq!(
        second
            .tangent("ses_tangent")
            .map(|boundary| boundary.boundary_message_id),
        Some("msg_a".into())
    );
    let history_before = state.history_requests.load(Ordering::SeqCst);
    second.open_session("ses_tangent");
    wait_for(Duration::from_secs(5), || {
        state.commits.load(Ordering::SeqCst) == 1
    })
    .await;
    assert_eq!(
        state.stages.lock().unwrap().as_slice(),
        &[json!({"messageID":"side_0","files":false})],
        "recovery reverts through the same stage+commit path as End"
    );
    wait_for(Duration::from_secs(5), || {
        state.history_requests.load(Ordering::SeqCst) > history_before
    })
    .await;
    wait_for(Duration::from_secs(5), || {
        second.tangent("ses_tangent").is_none()
    })
    .await;
    second.shutdown_and_wait().await;

    // The cleared boundary is persisted too: a third launch has nothing to do.
    assert!(
        !Settings::load(Some(temp.path()))
            .tangents
            .contains_key("ses_tangent")
    );

    // Simulate an exit between a successful commit and the settings write.
    persisted.save(Some(temp.path())).unwrap();
    let third = spawn_tangent_engine(temp.path(), address);
    wait_for(Duration::from_secs(10), || {
        third.connection() == vela_engine::ConnectionState::Ready
    })
    .await;
    assert!(third.tangent("ses_tangent").is_some());
    third.open_session("ses_tangent");
    wait_for(Duration::from_secs(5), || {
        third.tangent("ses_tangent").is_none()
            && third.view("ses_tangent").is_some_and(|view| view.blocks().len() == 2)
    })
    .await;
    assert_eq!(state.stages.lock().unwrap().len(), 1);
    assert_eq!(state.commits.load(Ordering::SeqCst), 1);
    third.shutdown_and_wait().await;
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failed_tangent_recovery_keeps_the_boundary_and_surfaces_an_error() {
    let state = TangentState::new();
    state.fail_commit.store(true, Ordering::SeqCst);
    let (address, server) = start_tangent_server(state.clone()).await;
    let temp = tempfile::tempdir().unwrap();
    state.side.lock().unwrap().push(json!({"id":"side_0","type":"user","text":"Side question"}));
    // A profile written by a previous process: the boundary predates this
    // engine, so opening the session must attempt recovery on its own.
    std::fs::write(
        temp.path().join("settings.json"),
        json!({"tangents": {"ses_tangent": {
            "session_id": "ses_tangent",
            "boundary_message_id": "msg_a",
            "prompt_hashes": ["a3e6d8ef0dc8afbd04bedb6b8ca363ed2b14bd85d1be93ca79a472b434b72765"],
            "started_at": 1,
            "files": false
        }}})
        .to_string(),
    )
    .unwrap();

    let engine = spawn_tangent_engine(temp.path(), address);
    wait_for(Duration::from_secs(10), || {
        engine.connection() == vela_engine::ConnectionState::Ready
    })
    .await;
    let mut recovery_updates = engine.subscribe();
    engine.open_session("ses_tangent");
    wait_for(Duration::from_secs(5), || {
        state.commits.load(Ordering::SeqCst) == 1
    })
    .await;
    // The stored `last_error` is cleared by the successful reopen that follows
    // the failed revert, so observe the explicit error update instead.
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(EngineUpdate::Error(message)) = recovery_updates.recv().await
                && message.contains("Could not restore the main conversation")
            {
                break;
            }
        }
    })
    .await
    .expect("a failed recovery surfaces an error update");
    assert_eq!(
        engine
            .tangent("ses_tangent")
            .map(|boundary| boundary.boundary_message_id),
        Some("msg_a".into()),
        "a failed recovery must never clear the boundary"
    );

    // The retained boundary is retryable, and the retry clears it.
    state.fail_commit.store(false, Ordering::SeqCst);
    let mut updates = engine.subscribe();
    engine.end_tangent(52, "ses_tangent", false);
    assert_eq!(tangent_finished(&mut updates, 52).await, None);
    assert_eq!(engine.tangent("ses_tangent"), None);
    assert_eq!(state.commits.load(Ordering::SeqCst), 2);
    engine.shutdown_and_wait().await;
    server.abort();
}
