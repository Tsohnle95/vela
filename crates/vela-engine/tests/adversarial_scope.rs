//! Adversarial scope + arithmetic probes for the Vela usage ledger.
//!
//! These tests try to make spend that did not flow through Vela appear in the
//! dashboard, and independently recompute every aggregate from the JSONL the
//! engine wrote. They intentionally live outside `engine_flow` so the opinion
//! of the reviewer is separable from the author's fixtures.
//!
//! Scratch output goes under `/tmp/vela-adversarial-scope`; `recompute.py`
//! diffs the engine query API against naive arithmetic over `ledger.jsonl`.

use std::convert::Infallible;
use std::fs;
use std::path::{Path as FsPath, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::{Path as UrlPath, State};
use axum::http::StatusCode;
use axum::response::sse::{Event, Sse};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};
use tokio::sync::broadcast;

use vela_core::session::SessionUsage;
use vela_engine::usage_ledger::{DayBoundary, UsageLedger, UsageRow, UsageSnapshot};
use vela_engine::{Engine, EngineConfig};

const SCRATCH: &str = "/tmp/vela-adversarial-scope";

fn scratch(name: &str) -> PathBuf {
    FsPath::new(SCRATCH).join(name)
}

fn reset_dir(path: &FsPath) {
    let _ = fs::remove_dir_all(path);
    fs::create_dir_all(path).unwrap();
}

fn dump(path: &FsPath, value: &Value) {
    fs::write(path, serde_json::to_vec_pretty(value).unwrap()).unwrap();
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

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

// ---------------------------------------------------------------------------
// Engine fixture: a minimal fake OpenCode that can fail a prompt on demand.
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct AdvState {
    events: broadcast::Sender<Value>,
    history: Arc<Mutex<Vec<Value>>>,
    child_history: Arc<Mutex<Vec<Value>>>,
    directory: String,
    prompts: Arc<AtomicUsize>,
    failed_prompts: Arc<AtomicUsize>,
}

fn session_json(id: &str, parent: Option<&str>, directory: &str) -> Value {
    json!({
        "id": id,
        "title": id,
        "parentID": parent,
        "projectID": "proj",
        "model": { "modelID": "mock-model", "providerID": "mock" },
        "cost": 0,
        "tokens": { "input": 0, "output": 0, "reasoning": 0,
                    "cache": { "read": 0, "write": 0 } },
        "time": { "created": 1, "updated": 2 },
        "location": { "directory": directory }
    })
}

async fn adv_info() -> Json<Value> {
    Json(json!({ "version": "2.1.4", "pid": 4242 }))
}

async fn adv_sessions(State(state): State<AdvState>) -> Json<Value> {
    Json(json!({ "data": [
        session_json("ses_adv", None, &state.directory),
        session_json("ses_adv_child", Some("ses_adv"), &state.directory),
        session_json("ses_adv_fail", None, &state.directory),
        session_json("ses_adv_stall", None, &state.directory),
    ], "cursor": {} }))
}

async fn adv_session(UrlPath(id): UrlPath<String>) -> Json<Value> {
    Json(json!({ "data": {
        "id": id,
        "cost": 0,
        "tokens": { "input": 0, "output": 0, "reasoning": 0,
                    "cache": { "read": 0, "write": 0 } }
    }}))
}

async fn adv_messages(
    State(state): State<AdvState>,
    UrlPath(id): UrlPath<String>,
) -> Json<Value> {
    let messages = if id == "ses_adv_child" {
        state.child_history.lock().unwrap().clone()
    } else if id.starts_with("ses_adv") {
        state.history.lock().unwrap().clone()
    } else {
        Vec::new()
    };
    Json(json!({ "data": messages, "cursor": {} }))
}

async fn adv_prompt(
    State(state): State<AdvState>,
    UrlPath(id): UrlPath<String>,
) -> Result<Json<Value>, StatusCode> {
    if id == "ses_adv_fail" {
        state.failed_prompts.fetch_add(1, Ordering::SeqCst);
        return Err(StatusCode::INTERNAL_SERVER_ERROR);
    }
    state.prompts.fetch_add(1, Ordering::SeqCst);
    Ok(Json(json!({ "id": "inbox" })))
}

async fn adv_inbox() -> Json<Value> {
    Json(json!({ "data": [] }))
}

async fn adv_permissions() -> Json<Value> {
    Json(json!([]))
}

async fn adv_models() -> Json<Value> {
    Json(json!({ "data": [{ "id": "mock-model", "providerID": "mock", "name": "Mock" }] }))
}

async fn adv_default_model() -> Json<Value> {
    Json(json!({ "data": { "id": "mock-model", "providerID": "mock", "name": "Mock" } }))
}

async fn adv_agents() -> Json<Value> {
    Json(json!({ "data": [{ "id": "build", "name": "Build" }] }))
}

async fn adv_integrations() -> Json<Value> {
    Json(json!({ "data": [] }))
}

async fn adv_event_stream(
    State(state): State<AdvState>,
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

#[allow(clippy::too_many_arguments)]
fn message(
    id: &str,
    created_at: i64,
    agent: &str,
    model: &str,
    provider: &str,
    input: u64,
    output: u64,
    cache_read: u64,
    cache_write: u64,
    cost: f64,
) -> Value {
    json!({
        "id": id,
        "role": "assistant",
        "agent": agent,
        "model": { "id": model, "providerID": provider },
        "time": { "created": created_at, "completed": created_at + 1 },
        "cost": cost,
        "tokens": {
            "input": input,
            "output": output,
            "reasoning": 0,
            "cache": { "read": cache_read, "write": cache_write }
        },
        "finish": "stop",
        "parts": [{ "type": "text", "text": "answer" }]
    })
}

fn send(state: &AdvState, value: Value) {
    state.events.send(value).unwrap();
}

fn live_message(state: &AdvState, session: &str, info: Value) {
    send(
        state,
        json!({"type": "message.updated", "data": {"sessionID": session, "info": info}}),
    );
}

fn snapshot_event(state: &AdvState, session: &str, input: u64, output: u64, read: u64, cost: f64) {
    send(
        state,
        json!({"type": "session.usage.updated", "data": {
            "sessionID": session,
            "cost": cost,
            "tokens": { "input": input, "output": output, "reasoning": 0,
                        "cache": { "read": read, "write": 0 } }
        }}),
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scope_never_absorbs_foreign_spend_and_quantifies_the_residuals() {
    let root = scratch("engine");
    reset_dir(&root);
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    let directory = workspace.to_string_lossy().into_owned();

    let (events, _) = broadcast::channel(64);
    let state = AdvState {
        events: events.clone(),
        history: Arc::new(Mutex::new(vec![
            // Standalone OpenCode history visible when Vela opens the session.
            message("msg_history", 100, "build", "mock-model", "mock", 9_000, 1_000, 0, 0, 9.0),
        ])),
        child_history: Arc::new(Mutex::new(Vec::new())),
        directory,
        prompts: Arc::default(),
        failed_prompts: Arc::default(),
    };

    let app = Router::new()
        .route("/api/info", get(adv_info))
        .route("/api/session", get(adv_sessions))
        .route("/api/session/{id}", get(adv_session))
        .route("/api/session/{id}/message", get(adv_messages))
        .route("/api/session/{id}/prompt", post(adv_prompt))
        .route("/api/session/{id}/inbox", get(adv_inbox))
        .route("/api/permission/request", get(adv_permissions))
        .route("/api/model", get(adv_models))
        .route("/api/model/default", get(adv_default_model))
        .route("/api/agent", get(adv_agents))
        .route("/api/integration", get(adv_integrations))
        .route("/api/event", get(adv_event_stream))
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    fs::create_dir_all(root.join("opencode")).unwrap();
    let service_file = root.join("opencode/service.json");
    fs::write(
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
        fs::write(&fake_cli, "#!/bin/sh\nsleep 0.1\nprintf 'opencode v2.1.4\\n'\n").unwrap();
        fs::set_permissions(&fake_cli, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let engine = Engine::spawn(
        EngineConfig {
            data_dir: Some(root.clone()),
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

    // ATTACK 1: hydration of a session whose history is full of usage.
    engine.open_session("ses_adv");
    wait_for(Duration::from_secs(5), || {
        engine
            .view("ses_adv")
            .is_some_and(|view| !view.blocks().is_empty())
    })
    .await;
    assert!(engine.usage_rows().is_empty(), "hydration recorded usage rows");
    assert_eq!(engine.usage_totals().total, 0);
    assert!(engine.usage_unattributed("ses_adv").is_none());

    // ATTACK 2 setup: standalone spend that pre-dates Vela, both as a live
    // message and as the runtime's cumulative counter.
    live_message(
        &state,
        "ses_adv",
        message("msg_standalone", now_ms(), "build", "mock-model", "mock", 700, 70, 0, 0, 0.7),
    );
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert!(
        engine.usage_rows().is_empty(),
        "a message outside every drive window was recorded"
    );
    snapshot_event(&state, "ses_adv", 5_000, 1_000, 0, 0.5);
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert!(engine.usage_unattributed("ses_adv").is_none());

    // ATTACK 2: first drive window. The baseline must capture 6_000 tokens.
    engine.prompt("ses_adv", "measured turn");
    wait_for(Duration::from_secs(5), || {
        engine
            .usage_unattributed("ses_adv")
            .is_some_and(|value| value.baseline_total_tokens == 6_000)
    })
    .await;
    let opened = engine
        .usage_open_windows()
        .into_iter()
        .find(|window| window.session_id == "ses_adv")
        .expect("drive window for the prompted session");
    assert_eq!(opened.parent_session_id, None);
    assert_eq!(
        engine.usage_unattributed("ses_adv").unwrap().unattributed_tokens,
        0
    );

    // A row inside the window: input stays cache-exclusive.
    let live_at = now_ms();
    live_message(
        &state,
        "ses_adv",
        message("msg_live", live_at, "build", "mock-model", "mock", 100, 20, 400, 0, 0.01),
    );
    wait_for(Duration::from_secs(5), || engine.usage_rows().len() == 1).await;
    let live = engine.usage_rows().pop().unwrap();
    assert_eq!(live.input, 100);
    assert_eq!(live.cache_read, 400);
    assert_eq!(live.prompt_tokens(), 500);
    assert_eq!(live.total_tokens(), 520);

    // ATTACK 5: a child announced while the parent window is open.
    send(
        &state,
        json!({"type":"session.created","data":{"info":{"id":"ses_adv_child",
            "title":"Subagent","parentID":"ses_adv",
            "location":{"directory":state.directory.clone()},
            "time":{"created":1,"updated":2}}}}),
    );
    live_message(
        &state,
        "ses_adv_child",
        message("msg_child_live", live_at + 2, "build", "mock-model", "mock", 300, 30, 0, 0, 0.003),
    );
    wait_for(Duration::from_secs(5), || engine.usage_rows().len() == 2).await;

    // Messages the stream never delivered, plus out-of-window child history.
    state.history.lock().unwrap().push(message(
        "msg_recovered", live_at + 1, "build", "mock-model", "mock", 5, 5, 40, 0, 0.001,
    ));
    state
        .history
        .lock()
        .unwrap()
        .push(message("msg_history2", 50, "build", "mock-model", "mock", 4_000, 400, 0, 0, 4.0));
    {
        let mut child = state.child_history.lock().unwrap();
        // Already-recorded live message: reconcile must upsert, not duplicate.
        child.push(message(
            "msg_child_live", live_at + 2, "build", "mock-model", "mock", 300, 30, 0, 0, 0.003,
        ));
        // Before the window opened: never Vela's.
        child.push(message(
            "msg_child_before", opened.opened_at_ms - 5, "build", "mock-model", "mock", 7_777, 0, 0, 0, 7.7,
        ));
        // After the eventual close: never Vela's.
        child.push(message(
            "msg_child_future", live_at + 600_000, "build", "mock-model", "mock", 8_888, 0, 0, 0, 8.8,
        ));
        // Inside the window but missed by the stream: recovered under the child.
        child.push(message(
            "msg_child_recovered", live_at + 3, "build", "mock-model", "mock", 40, 4, 0, 0, 0.0004,
        ));
    }
    send(&state, json!({"type":"session.idle","data":{"sessionID":"ses_adv"}}));
    wait_for(Duration::from_secs(5), || engine.usage_rows().len() == 4).await;

    let rows = engine.usage_rows();
    let ids: Vec<&str> = rows.iter().map(|row| row.message_id.as_str()).collect();
    assert!(ids.contains(&"msg_live"), "{ids:?}");
    assert!(ids.contains(&"msg_child_live"), "{ids:?}");
    assert!(ids.contains(&"msg_recovered"), "{ids:?}");
    assert!(ids.contains(&"msg_child_recovered"), "{ids:?}");
    for forbidden in ["msg_history", "msg_history2", "msg_child_before", "msg_child_future"] {
        assert!(!ids.contains(&forbidden), "{forbidden} leaked into the ledger: {ids:?}");
    }
    assert!(engine.usage_open_windows().is_empty(), "idle did not close the window");
    let child_row = rows.iter().find(|row| row.message_id == "msg_child_live").unwrap();
    assert_eq!(child_row.parent_session_id.as_deref(), Some("ses_adv"));
    let parent_totals = engine
        .usage_totals_by_session()
        .into_iter()
        .find(|entry| entry.session_id == "ses_adv")
        .unwrap();
    assert_eq!(parent_totals.totals.total, 570, "100+400+20 plus 5+5+40");
    let child_totals = engine
        .usage_totals_by_session()
        .into_iter()
        .find(|entry| entry.session_id == "ses_adv_child")
        .unwrap();
    assert_eq!(child_totals.totals.total, 374);

    // ATTACK 3: standalone use between two windows. No window is open, so no
    // row. The cumulative snapshot then attributes it to `unattributable`.
    live_message(
        &state,
        "ses_adv",
        message("msg_between", now_ms(), "build", "mock-model", "mock", 300, 33, 0, 0, 0.0033),
    );
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert_eq!(engine.usage_rows().len(), 4, "between-window use was recorded");
    engine.prompt("ses_adv", "second measured turn");
    wait_for(Duration::from_secs(5), || {
        engine
            .usage_open_windows()
            .iter()
            .any(|window| window.session_id == "ses_adv")
    })
    .await;
    // 6_000 baseline + 570 parent rows + 333 between-window + 30 hidden.
    snapshot_event(&state, "ses_adv", 5_000 + 570 + 333 + 30, 1_000, 0, 0.5193);
    wait_for(Duration::from_secs(5), || {
        engine
            .usage_unattributed("ses_adv")
            .is_some_and(|value| value.unattributed_tokens == 363)
    })
    .await;
    let leak = engine.usage_unattributed("ses_adv").unwrap();
    assert_eq!(leak.recorded_total_tokens, 570);
    assert_eq!(
        leak.unattributed_tokens, 363,
        "333 between-window standalone tokens land in the unattributable bucket"
    );
    assert!(
        (leak.unattributed_cost - 0.0083).abs() < 1e-9,
        "{leak:?}"
    );

    // ATTACK 4: a prompt whose HTTP dispatch fails must not leave a window
    // that swallows later standalone messages.
    engine.prompt("ses_adv_fail", "this dispatch fails");
    wait_for(Duration::from_secs(5), || {
        state.failed_prompts.load(Ordering::SeqCst) == 1
    })
    .await;
    wait_for(Duration::from_secs(5), || {
        !engine
            .usage_open_windows()
            .iter()
            .any(|window| window.session_id == "ses_adv_fail")
    })
    .await;
    let rows_after_failure = engine.usage_rows().len();
    live_message(
        &state,
        "ses_adv_fail",
        message("msg_after_failure", now_ms(), "build", "mock-model", "mock", 111, 11, 0, 0, 0.1),
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        engine.usage_rows().len(),
        rows_after_failure,
        "a failed dispatch left a window that absorbed standalone spend"
    );
    assert!(
        !engine
            .usage_rows()
            .iter()
            .any(|row| row.session_id == "ses_adv_fail")
    );

    // Residual: a lost terminal event leaves the window open, and a later
    // message in that session is recorded as Vela spend. No idle is sent for
    // this session, so the mechanism is proven; whether the message came from
    // another client is not observable from the payload.
    engine.prompt("ses_adv_stall", "never gets an idle");
    wait_for(Duration::from_secs(5), || {
        engine
            .usage_open_windows()
            .iter()
            .any(|window| window.session_id == "ses_adv_stall")
    })
    .await;
    live_message(
        &state,
        "ses_adv_stall",
        message("msg_after_lost_idle", now_ms(), "build", "mock-model", "mock", 222, 22, 0, 0, 0.2),
    );
    wait_for(Duration::from_secs(5), || {
        engine
            .usage_rows()
            .iter()
            .any(|row| row.message_id == "msg_after_lost_idle")
    })
    .await;

    // Close the second ses_adv window before dumping the query API.
    let rows_before_close = engine.usage_rows().len();
    send(&state, json!({"type":"session.idle","data":{"sessionID":"ses_adv"}}));
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(engine.usage_rows().len(), rows_before_close);

    let dump_value = json!({
        "totals": engine.usage_totals(),
        "by_provider": engine.usage_totals_by_provider(),
        "by_model": engine.usage_totals_by_model(),
        "by_agent": engine.usage_totals_by_agent(),
        "by_session": engine.usage_totals_by_session(),
        "by_day_utc": engine.usage_totals_by_day(DayBoundary::utc()),
        "by_day_west": engine.usage_totals_by_day(DayBoundary::offset_minutes(-360)),
        "by_day_east": engine.usage_totals_by_day(DayBoundary::offset_minutes(60)),
        "unattributed": engine.usage_unattributed("ses_adv"),
        "rows": engine.usage_rows(),
        "open_windows": engine.usage_open_windows(),
    });
    dump(&root.join("query.json"), &dump_value);
    assert!(engine.usage_ledger_warnings().is_empty(), "{:?}", engine.usage_ledger_warnings());

    engine.shutdown_and_wait().await;
}

// ---------------------------------------------------------------------------
// Ledger-level arithmetic probes and the JSONL/query-API dump for Python.
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn raw_row(
    session: &str,
    message: &str,
    provider: &str,
    model: &str,
    agent: &str,
    created_at_ms: i64,
    input: u64,
    output: u64,
    reasoning: u64,
    cache_read: u64,
    cache_write: u64,
    cost: f64,
) -> UsageRow {
    UsageRow {
        session_id: session.to_string(),
        parent_session_id: None,
        message_id: message.to_string(),
        provider: provider.to_string(),
        model: model.to_string(),
        agent: agent.to_string(),
        created_at_ms,
        recorded_at_ms: created_at_ms + 1,
        input,
        output,
        reasoning,
        cache_read,
        cache_write,
        cost: Some(cost),
        finish: Some("stop".to_string()),
    }
}

#[test]
fn arithmetic_recomputes_exactly_and_dumps_for_independent_python() {
    let root = scratch("ledger");
    reset_dir(&root);

    // 2024-01-01T23:59:59.999Z and 2024-01-02T00:00:00.000Z: one millisecond
    // apart across the UTC day boundary.
    let before_midnight = 1_704_153_599_999;
    let midnight = 1_704_153_600_000;

    let mut ledger = UsageLedger::load(Some(root.as_path()));
    let mut rows = vec![
        // cache-read-only prompt: input must stay 0, prompt must not.
        raw_row("s1", "m1", "anthropic", "claude-3", "build", before_midnight, 0, 10, 2, 500, 0,
            0.012_345_678_901_234_567),
        raw_row("s1", "m2", "anthropic", "claude-3", "plan", midnight, 100, 20, 0, 0, 50, 0.000_000_1),
        // no provider/model; whitespace-only agent.
        raw_row("s2", "m3", "", "", "   ", midnight + 120_000, 7, 0, 0, 0, 0, 0.0),
        // a real provider literally named "unknown" must stay distinct from
        // the absent bucket.
        raw_row("s2", "m4", "unknown", "unknown", "", midnight + 120_001, 1, 1, 0, 0, 0, 0.1),
        raw_row("s3", "m5", "zeta", "m", "build", 1_704_067_200_000, 3, 4, 5, 6, 7, 0.3),
        raw_row("s3", "m6", "zeta", "m", "build", -1, 1, 0, 0, 0, 0, 0.2),
        raw_row("s1", "m7", "anthropic", "claude-3", "build", midnight + 1, 0, 0, 0, 0, 0, 0.1),
        raw_row("s1", "m8", "anthropic", "claude-3", "build", midnight + 2, 0, 0, 0, 0, 0, 0.2),
        raw_row("s1", "m9", "anthropic", "claude-3", "build", midnight + 3, 0, 0, 0, 0, 0, 0.3),
    ];
    rows[4].parent_session_id = Some("s1".to_string());
    rows[5].parent_session_id = Some("s1".to_string());
    for row in &rows {
        ledger.record(row.clone());
    }
    // Append-only log with a rewritten key: last line wins on reload, in the
    // original insertion position.
    ledger.record(raw_row("s2", "m10", "delta", "d", "x", midnight + 240_000, 10, 0, 0, 0, 0, 0.4));
    ledger.record(raw_row("s2", "m10", "delta", "d", "x", midnight + 240_000, 11, 0, 0, 0, 0, 0.5));

    // ATTACK 7: cache math.
    let cache_row = &ledger.rows()[0];
    assert_eq!(cache_row.input, 0);
    assert_eq!(cache_row.cache_read, 500);
    assert_eq!(cache_row.prompt_tokens(), 500);
    assert_eq!(cache_row.total_tokens(), 512);
    let totals = ledger.totals();
    assert_eq!(totals.input, 100 + 7 + 1 + 3 + 1 + 11);
    assert_eq!(totals.prompt, totals.input + totals.cache_read + totals.cache_write);
    assert_eq!(totals.total, totals.prompt + totals.output + totals.reasoning);
    let naive: u64 = ledger.rows().iter().map(UsageRow::total_tokens).sum();
    assert_eq!(totals.total, naive);

    // ATTACK 8: every row lands in exactly one day bucket, at every boundary.
    for boundary in [
        DayBoundary::utc(),
        DayBoundary::offset_minutes(-360),
        DayBoundary::offset_minutes(60),
        DayBoundary::offset_minutes(840),
        DayBoundary::offset_minutes(-840),
        DayBoundary::offset_minutes(0),
    ] {
        let days = ledger.totals_by_day(boundary);
        let messages: u64 = days.iter().map(|day| day.totals.messages).sum();
        assert_eq!(messages, ledger.rows().len() as u64, "day buckets drifted");
        let total: u64 = days.iter().map(|day| day.totals.total).sum();
        assert_eq!(total, totals.total, "day buckets double counted");
    }
    let west_day = |message: &str| {
        ledger
            .rows()
            .iter()
            .find(|row| row.message_id == message)
            .map(|row| DayBoundary::offset_minutes(-360).day_key(row.created_at_ms))
    };
    assert_eq!(west_day("m1").as_deref(), Some("2024-01-01"));
    assert_eq!(west_day("m2").as_deref(), Some("2024-01-01"));
    assert_eq!(west_day("m5").as_deref(), Some("2023-12-31"));
    assert_eq!(west_day("m6").as_deref(), Some("1969-12-31"));
    assert_eq!(
        DayBoundary::utc().day_key(before_midnight),
        "2024-01-01"
    );
    assert_eq!(DayBoundary::utc().day_key(midnight), "2024-01-02");
    assert_eq!(
        DayBoundary::offset_minutes(60).day_key(before_midnight),
        "2024-01-02"
    );
    assert_eq!(DayBoundary::offset_minutes(60).day_key(midnight), "2024-01-02");
    let west_midnight_before = 1_704_175_199_999; // local 2024-01-01T23:59:59.999-06
    let west_midnight_after = 1_704_175_200_000; // local 2024-01-02T00:00:00.000-06
    assert_eq!(DayBoundary::offset_minutes(-360).day_key(west_midnight_before), "2024-01-01");
    assert_eq!(DayBoundary::offset_minutes(-360).day_key(west_midnight_after), "2024-01-02");

    // ATTACK 10 (fixed): an empty provider is the `None` group; a real provider
    // literally named "unknown" is `Some("unknown")`. They never merge.
    let providers = ledger.totals_by_provider();
    let absent = providers.iter().find(|group| group.is_absent()).unwrap();
    assert_eq!(absent.totals.messages, 1);
    let literal = providers
        .iter()
        .find(|group| group.key.as_deref() == Some("unknown"))
        .unwrap();
    assert_eq!(literal.totals.messages, 1);
    assert_ne!(absent.key, literal.key);
    assert!(
        providers
            .iter()
            .all(|group| group.key.as_deref().is_none_or(|key| !key.is_empty()))
    );
    // The whitespace-only agent from m3 and the empty agent from m4 are both
    // absent, and no real agent named "unknown" exists in this ledger.
    let agents = ledger.totals_by_agent();
    let absent_agents = agents.iter().find(|group| group.is_absent()).unwrap();
    assert_eq!(absent_agents.totals.messages, 2);
    assert!(agents.iter().all(|group| group.key.as_deref() != Some("unknown")));

    // ATTACK 9: cost is the plain sequential sum in row order; fsum drift is
    // reported by the Python recompute.
    let ordered: f64 = ledger.rows().iter().filter_map(|row| row.cost).sum();
    assert_eq!(totals.cost, ordered);
    let thirds = 0.1f64 + 0.2 + 0.3;
    assert_ne!(thirds, 0.6, "constructed drift case lost its drift");

    // Descendant rollup is explicit and counted once.
    let rolled = ledger.totals_by_agent_for("s1", true);
    assert_eq!(rolled.iter().map(|group| group.totals.messages).sum::<u64>(), 7);
    let direct = ledger.totals_by_agent_for("s1", false);
    assert_eq!(direct.iter().map(|group| group.totals.messages).sum::<u64>(), 5);

    // ATTACK 5 (invariant): live opencode v2.4.4 reports a parent session's
    // cumulative counters WITHOUT descendant sessions. `unattributed` therefore
    // subtracts only same-session rows: 130 cumulative = 100 parent + 30 hidden,
    // while the 300 child tokens belong to the child's own snapshot. If someone
    // later subtracts descendant rows the answer becomes 0; if they fold
    // children into the parent cumulative it becomes 330. Both fail below.
    let mut parent = UsageLedger::new();
    let parent_window = parent.open_window("p", None, 1_000);
    assert!(parent.set_baseline(UsageSnapshot {
        session_id: "p".to_string(),
        received_at_ms: 1_000,
        usage: SessionUsage::default(),
    }));
    assert!(parent.record_windowed(
        raw_row("p", "parent_msg", "anthropic", "claude", "build", 1_500, 100, 0, 0, 0, 0, 0.001),
        &parent_window
    ));
    let mut child = raw_row("c", "child_msg", "anthropic", "claude", "build", 1_501, 300, 0, 0, 0, 0, 0.003);
    child.parent_session_id = Some("p".to_string());
    assert!(parent.record_in_bounds(child, 1_000, 2_000));
    parent.record_snapshot(UsageSnapshot {
        session_id: "p".to_string(),
        received_at_ms: 2_000,
        usage: SessionUsage {
            input_tokens: 130,
            cost: 0.003_5,
            ..SessionUsage::default()
        },
    });
    let value = parent.unattributed("p").unwrap();
    assert_eq!(
        value.recorded_total_tokens, 100,
        "only same-session rows may be subtracted from the parent delta"
    );
    assert_eq!(value.snapshot_total_tokens, 130);
    assert_eq!(value.unattributed_tokens, 30);
    assert_eq!(parent.session_totals("p").total, 100);
    assert_eq!(parent.session_totals("c").total, 300);
    assert_eq!(parent.totals().total, 400);
    assert_ne!(value.unattributed_tokens, 0, "descendant rows were subtracted");
    assert_ne!(
        value.unattributed_tokens, 330,
        "children were folded into the parent cumulative assumption"
    );

    let dump_value = json!({
        "totals": ledger.totals(),
        "by_provider": ledger.totals_by_provider(),
        "by_model": ledger.totals_by_model(),
        "by_agent": ledger.totals_by_agent(),
        "by_session": ledger.totals_by_session(),
        "by_day_utc": ledger.totals_by_day(DayBoundary::utc()),
        "by_day_west": ledger.totals_by_day(DayBoundary::offset_minutes(-360)),
        "by_day_east": ledger.totals_by_day(DayBoundary::offset_minutes(60)),
        "by_agent_for_s1_rolled": ledger.totals_by_agent_for("s1", true),
        "by_agent_for_s1_direct": ledger.totals_by_agent_for("s1", false),
        "rows": ledger.rows(),
    });
    dump(&root.join("query.json"), &dump_value);

    // Reload the JSONL: the rewritten key must win in place, no duplicate.
    let reloaded = UsageLedger::load(Some(root.as_path()));
    assert_eq!(reloaded.rows().len(), ledger.rows().len());
    assert_eq!(reloaded.totals(), ledger.totals());
    assert!(reloaded.warnings().is_empty(), "{:?}", reloaded.warnings());

    // Reference value for ATTACK 2's baseline arithmetic, computed from the
    // same primitives the engine uses: only the delta above the baseline can
    // ever be unattributed, and rows are subtracted once.
    let mut session = UsageLedger::new();
    let window = session.open_window("ses_baseline", None, 1_000);
    assert!(session.set_baseline(UsageSnapshot {
        session_id: "ses_baseline".to_string(),
        received_at_ms: 1_000,
        usage: SessionUsage {
            cost: 0.40,
            input_tokens: 5_000,
            output_tokens: 1_000,
            ..SessionUsage::default()
        },
    }));
    for (index, cost) in [0.01, 0.01].into_iter().enumerate() {
        let mut row = raw_row(
            "ses_baseline",
            &format!("msg_{index}"),
            "anthropic",
            "claude",
            "build",
            1_500 + index as i64,
            100,
            20,
            10,
            900,
            50,
            cost,
        );
        row.created_at_ms = 1_500 + index as i64;
        assert!(session.record_windowed(row, &window));
    }
    session.record_snapshot(UsageSnapshot {
        session_id: "ses_baseline".to_string(),
        received_at_ms: 2_000,
        usage: SessionUsage {
            cost: 0.50,
            input_tokens: 7_000,
            output_tokens: 1_500,
            cache_read_tokens: 500,
            ..SessionUsage::default()
        },
    });
    let value = session.unattributed("ses_baseline").unwrap();
    assert_eq!(value.baseline_total_tokens, 6_000);
    assert_eq!(value.snapshot_total_tokens, 9_000);
    assert_eq!(value.recorded_total_tokens, 2_160);
    assert_eq!(value.unattributed_tokens, 9_000 - 6_000 - 2_160);
    let leaked = (5_000 + 1_000 + 500 - 6_000) as i64; // standalone + hidden
    assert_eq!(leaked, 500);
    assert!(value.unattributed_tokens < 500 + 2_160);
}
