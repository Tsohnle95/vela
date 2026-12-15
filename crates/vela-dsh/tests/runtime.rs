//! Trait-level tests for the DeepSeek Harness `Runtime` adapter.
//!
//! Every test attaches to the in-process fake DSH server; the real `dsh`
//! binary is only touched by the ignored smoke test in `smoke.rs`.

mod common;

use std::collections::HashSet;
use std::time::{Duration, Instant};

use common::FakeDsh;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use vela_core::event::{AgentEvent, parse_event};
use vela_core::runtime::{PermissionReply, PromptFile, Runtime, RuntimeId};
use vela_core::session::SessionUsage;
use vela_dsh::{DshConnection, DshRuntime, is_unsupported};

async fn attach(fake: &FakeDsh) -> DshRuntime {
    let connection = DshConnection::new(fake.base.clone(), fake.token).expect("connection");
    DshRuntime::attach(connection).await.expect("runtime")
}

async fn wait_for(
    events: &mut mpsc::Receiver<Value>,
    budget: Duration,
    mut done: impl FnMut(&Value) -> bool,
) -> Vec<Value> {
    let started = Instant::now();
    let mut seen = Vec::new();
    while started.elapsed() < budget {
        let remaining = budget.saturating_sub(started.elapsed());
        match tokio::time::timeout(remaining, events.recv()).await {
            Ok(Some(value)) => {
                let hit = done(&value);
                seen.push(value);
                if hit {
                    return seen;
                }
            }
            _ => break,
        }
    }
    panic!("event stream deadline expired; saw {seen:#?}");
}

fn kinds(values: &[Value]) -> HashSet<String> {
    values
        .iter()
        .filter_map(|value| value.get("type").and_then(Value::as_str))
        .map(str::to_string)
        .collect()
}

fn recorded(fake: &FakeDsh, endpoint: &str) -> Value {
    fake.requests()
        .into_iter()
        .rev()
        .find(|record| record.endpoint == endpoint)
        .unwrap_or_else(|| panic!("no {endpoint} request recorded"))
        .args
}

#[tokio::test]
async fn sessions_list_hydrate_create_prompt_cancel_and_usage() {
    let fake = FakeDsh::start().await;
    fake.behavior().rich_follow_snapshot = true;
    let runtime = attach(&fake).await;

    let sessions = runtime.list_sessions(None).await.expect("list");
    assert_eq!(sessions.len(), 1);
    let session = &sessions[0];
    assert_eq!(session.id, "session-fake");
    assert_eq!(session.title, "Fake session");
    assert_eq!(session.directory, "/tmp");
    assert_eq!(session.updated_at, 1);
    assert_eq!(session.runtime, RuntimeId::DeepSeek);
    assert_eq!(recorded(&fake, "session/list"), json!({ "_request": {} }));

    let one = runtime.get_session("session-fake").await.expect("get");
    assert_eq!(one.id, "session-fake");
    assert!(runtime.get_session("missing").await.is_err());

    let created = runtime.create_session("/work").await.expect("create");
    assert_eq!(created.id, "session-created");
    assert_eq!(created.directory, "/work");
    assert_eq!(created.runtime, RuntimeId::DeepSeek);
    assert_eq!(
        recorded(&fake, "session/create"),
        json!({ "request": { "cwd": "/work" } })
    );

    let messages = runtime
        .load_messages("session-fake")
        .await
        .expect("load messages");
    let messages = messages.as_array().expect("message array");
    assert_eq!(messages.len(), 2, "one user row and one assistant step");
    let hydrated = vela_core::transcript::Transcript::from_messages_json(&Value::Array(
        messages.clone(),
    ));
    assert_eq!(hydrated.messages().len(), 2);
    assert_eq!(hydrated.messages()[0].parts[0].kind.text(), "hello");
    let assistant = &hydrated.messages()[1];
    assert_eq!(assistant.parts[0].kind.text(), "Hi there");
    let tool = assistant
        .parts
        .iter()
        .find_map(|part| match &part.kind {
            vela_core::transcript::PartKind::Tool(tool) => Some(tool),
            _ => None,
        })
        .expect("tool card");
    assert_eq!(tool.call_id, "call-1");
    assert_eq!(tool.output, "file.txt");
    // Opening is what subscribes: hydration came from the follow snapshot, and
    // the address carries the session kind the host stream needs.
    let follows = fake
        .opens()
        .into_iter()
        .filter(|open| open.endpoint == "session/follow")
        .collect::<Vec<_>>();
    assert_eq!(follows.len(), 1);
    assert_eq!(follows[0].args["request"]["address"]["kind"], "session");
    assert_eq!(
        follows[0].args["request"]["address"]["sessionId"],
        "session-fake"
    );

    let inbox = runtime.list_inbox("session-fake").await.expect("inbox");
    assert_eq!(inbox.len(), 1);
    assert_eq!(inbox[0].text, "queued message");
    assert_eq!(inbox[0].delivery, "queued");

    let usage = runtime
        .session_usage("session-fake")
        .await
        .expect("usage")
        .expect("usage present");
    assert_eq!(
        usage,
        SessionUsage {
            cost: 0.0,
            input_tokens: 10,
            output_tokens: 5,
            reasoning_tokens: 2,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
        }
    );

    let models = runtime.list_models("/tmp").await.expect("models");
    assert_eq!(models.len(), 1);
    assert_eq!(models[0].provider_id, "deepseek-official");
    assert_eq!(models[0].id, "deepseek-flash");
    assert_eq!(models[0].variants, vec!["high"]);

    let default = runtime
        .default_model("/tmp")
        .await
        .expect("default model")
        .expect("default present");
    assert_eq!(default.id, "deepseek-flash");
    assert_eq!(default.variant.as_deref(), Some("high"));

    let selected = runtime
        .selected_model("session-fake")
        .await
        .expect("selected model")
        .expect("selection present");
    assert_eq!(selected.id, "deepseek-flash");
    assert_eq!(selected.variant.as_deref(), Some("high"));

    runtime
        .switch_model("session-fake", &selected)
        .await
        .expect("switch model");
    assert_eq!(
        recorded(&fake, "session/selectModel")["request"],
        json!({
            "sessionId": "session-fake",
            "provider": "deepseek-official",
            "model": "deepseek-flash",
            "reasoningEffort": "high"
        })
    );

    let accepted = runtime
        .prompt("session-fake", "hello", &[], None)
        .await
        .expect("prompt");
    assert_eq!(accepted["accepted"], true);
    assert_eq!(
        recorded(&fake, "session/prompt")["request"]["content"],
        json!([{ "type": "text", "text": "hello" }])
    );
    assert_eq!(
        recorded(&fake, "session/prompt")["request"]["mode"],
        "queue"
    );

    runtime.interrupt("session-fake").await.expect("cancel");
    assert_eq!(
        recorded(&fake, "session/cancel")["request"],
        json!({ "sessionId": "session-fake" })
    );

    assert!(
        runtime
            .prompt(
                "session-fake",
                "hello",
                &[PromptFile {
                    path: "/tmp/a.txt".into(),
                    name: None,
                    mention: None,
                }],
                None,
            )
            .await
            .is_unsupported_error()
    );
    assert!(
        runtime
            .prompt("session-fake", "steer", &[], Some("steer"))
            .await
            .is_unsupported_error()
    );

    runtime.shutdown().await.expect("shutdown");
}

trait UnsupportedAssertion {
    fn is_unsupported_error(&self) -> bool;
}

impl<T> UnsupportedAssertion for Result<T, vela_core::runtime::RuntimeError> {
    fn is_unsupported_error(&self) -> bool {
        match self {
            Err(error) => is_unsupported(error),
            Ok(_) => false,
        }
    }
}

#[tokio::test]
async fn follow_snapshot_translates_into_engine_events() {
    let fake = FakeDsh::start().await;
    fake.behavior().rich_follow_snapshot = true;
    let runtime = attach(&fake).await;
    let mut events = runtime.event_stream(CancellationToken::new());

    // Only observing a session subscribes; the opening snapshot is translated.
    let _ = runtime
        .load_messages("session-fake")
        .await
        .expect("open session");
    let seen = wait_for(&mut events, Duration::from_secs(5), |value| {
        value["type"] == "todo.updated"
    })
    .await;
    let seen_kinds = kinds(&seen);
    for kind in [
        "server.connected",
        "message.updated",
        "session.tool.called",
        "session.tool.success",
        "session.execution.succeeded",
        "session.idle",
        "session.renamed",
        "todo.updated",
        "session.usage.updated",
    ] {
        assert!(seen_kinds.contains(kind), "missing {kind}: {seen:#?}");
    }

    let parsed = seen.iter().filter_map(parse_event).collect::<Vec<_>>();
    let user = parsed.iter().find_map(|event| match event {
        AgentEvent::MessageUpsert { message, .. } if message.id == "message-user" => Some(message),
        _ => None,
    });
    let user = user.expect("user row");
    assert_eq!(user.parts[0].kind.text(), "hello");

    let assistant = parsed
        .iter()
        .find_map(|event| match event {
            AgentEvent::MessageUpsert { message, .. } if message.id.starts_with("dsh:") => {
                Some(message)
            }
            _ => None,
        })
        .expect("assistant step row");
    assert_eq!(assistant.parts[0].kind.text(), "Hi there");
    assert!(matches!(
        assistant.parts[1].kind,
        vela_core::transcript::PartKind::Reasoning { .. }
    ));
    assert!(matches!(
        assistant.parts[2].kind,
        vela_core::transcript::PartKind::Tool(_)
    ));
    let usage = assistant.usage.as_ref().expect("usage");
    assert_eq!(usage.input, 10);
    assert_eq!(usage.output, 5);

    assert!(parsed.iter().any(|event| matches!(
        event,
        AgentEvent::ToolCalled { call_id, .. } if call_id == "call-1"
    )));
    assert!(parsed.iter().any(|event| matches!(
        event,
        AgentEvent::ToolFinished {
            call_id,
            success: true,
            output,
            ..
        } if call_id == "call-1" && output == "file.txt"
    )));
    assert!(parsed.iter().any(|event| matches!(
        event,
        AgentEvent::SessionRenamed { title, .. } if title == "Fake session"
    )));
    assert!(parsed.iter().any(|event| matches!(
        event,
        AgentEvent::TodoUpdated { todos, .. } if todos[0].content == "Ship it"
    )));

    runtime.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn live_follow_events_and_assistant_chunks_translate() {
    let fake = FakeDsh::start().await;
    {
        let mut behavior = fake.behavior();
        behavior.follow_events = vec![json!({
            "type": "user/message",
            "seq": 2,
            "time": 30,
            "data": {
                "id": "message-live",
                "role": "user",
                "content": [{ "type": "text", "text": "live prompt" }]
            }
        })];
        behavior.assistant_stream_frames = vec![
            json!({
                "type": "start",
                "attemptId": "attempt-1",
                "revision": 1,
                "startedAfterSeq": 1,
                "turn": 2,
                "step": 1
            }),
            json!({
                "type": "chunk",
                "attemptId": "attempt-1",
                "revision": 1,
                "index": 0,
                "time": 31,
                "chunk": { "type": "text-delta", "index": 0, "text": "streamed" }
            }),
        ];
    }
    let runtime = attach(&fake).await;
    let mut events = runtime.event_stream(CancellationToken::new());
    let _ = runtime
        .load_messages("session-fake")
        .await
        .expect("open session");

    let seen = wait_for(&mut events, Duration::from_secs(5), |value| {
        value["type"] == "session.text.delta" && value["data"]["delta"] == "streamed"
    })
    .await;
    let parsed = seen.iter().filter_map(parse_event).collect::<Vec<_>>();
    assert!(parsed.iter().any(|event| matches!(
        event,
        AgentEvent::TextDelta { delta, .. } if delta == "streamed"
    )));
    assert!(parsed.iter().any(|event| matches!(
        event,
        AgentEvent::MessageUpsert { message, .. } if message.id == "message-live"
    )));

    runtime.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn forwarded_status_and_error_become_session_events() {
    let fake = FakeDsh::start().await;
    fake.behavior().forwarded_session_events = true;
    let runtime = attach(&fake).await;
    let mut events = runtime.event_stream(CancellationToken::new());

    let seen = wait_for(&mut events, Duration::from_secs(5), |value| {
        value["type"] == "session.error"
    })
    .await;
    let parsed = seen.iter().filter_map(parse_event).collect::<Vec<_>>();
    assert!(parsed.iter().any(|event| matches!(
        event,
        AgentEvent::SessionStatus {
            phase: vela_core::session::SessionPhase::Busy,
            ..
        }
    )));
    assert!(parsed.iter().any(|event| matches!(
        event,
        AgentEvent::ExecutionFailed { message, .. } if message.contains("agent blew up")
    )));

    runtime.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn approval_waterfall_round_trips_through_events_result() {
    let fake = FakeDsh::start().await;
    let runtime = attach(&fake).await;
    let mut events = runtime.event_stream(CancellationToken::new());

    let seen = wait_for(&mut events, Duration::from_secs(5), |value| {
        value["type"] == "permission.asked"
    })
    .await;
    let requested = seen
        .last()
        .expect("permission frame")
        .get("data")
        .expect("data");
    assert_eq!(requested["sessionID"], "session-fake");
    assert_eq!(requested["request"]["id"], "event-1");
    assert_eq!(requested["request"]["action"], "bash");
    assert_eq!(requested["request"]["resources"][0], "call-1");
    assert_eq!(requested["request"]["message"], "run ls");

    let pending = runtime.list_permissions(None).await.expect("permissions");
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].id, "event-1");

    runtime
        .reply_permission("session-fake", "event-1", PermissionReply::Allow)
        .await
        .expect("reply");
    let results = fake.event_results();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0]["eventId"], "event-1");
    assert_eq!(results[0]["outcome"]["kind"], "result");
    assert_eq!(results[0]["outcome"]["value"], "allowed-once");
    assert!(
        runtime
            .list_permissions(None)
            .await
            .expect("permissions")
            .is_empty()
    );

    let replied = wait_for(&mut events, Duration::from_secs(5), |value| {
        value["type"] == "permission.replied"
    })
    .await;
    assert!(replied.iter().any(|value| {
        value["type"] == "permission.replied" && value["data"]["requestID"] == "event-1"
    }));
    assert!(parsed_has_permission_replied(&replied));

    assert!(
        runtime
            .reply_permission("session-fake", "missing", PermissionReply::Deny)
            .await
            .is_err()
    );

    runtime.shutdown().await.expect("shutdown");
}

fn parsed_has_permission_replied(values: &[Value]) -> bool {
    values.iter().filter_map(parse_event).any(|event| {
        matches!(
            event,
            AgentEvent::PermissionReplied { request_id, .. } if request_id == "event-1"
        )
    })
}

#[tokio::test]
async fn unsupported_operations_and_capabilities_are_honest() {
    let fake = FakeDsh::start().await;
    let runtime = attach(&fake).await;

    let capabilities = runtime.capabilities(true);
    assert!(capabilities.models);
    assert!(capabilities.permissions);
    assert!(capabilities.session_resume);
    assert!(!capabilities.attachments);
    assert!(!capabilities.commands);
    assert!(!capabilities.agents);
    assert!(!capabilities.provider_credentials);
    assert!(!capabilities.session_fork);
    assert!(!capabilities.steering);
    assert!(!capabilities.tui, "the tui probe cannot enable DSH's TUI");

    macro_rules! assert_unsupported {
        ($future:expr) => {
            let error = $future.await.expect_err("must be unsupported");
            assert!(is_unsupported(&error), "{error}");
            assert!(error.to_string().starts_with("unsupported:"));
        };
    }

    assert_unsupported!(runtime.delete_session("s"));
    assert_unsupported!(runtime.compact("s"));
    assert_unsupported!(runtime.run_command("s", "cmd", "text"));
    assert_unsupported!(runtime.list_skills("/tmp"));
    assert_unsupported!(runtime.activate_skill("s", "skill"));
    assert_unsupported!(runtime.command_catalog("/tmp"));
    assert_unsupported!(runtime.find_files("/tmp", "q"));
    assert_unsupported!(runtime.cancel_inbox("s", "i"));
    assert_unsupported!(runtime.steer_inbox("s", "i"));
    assert_unsupported!(runtime.switch_agent("s", "a"));
    assert_unsupported!(runtime.list_forms("s"));
    assert_unsupported!(runtime.list_location_forms("/tmp"));
    assert_unsupported!(runtime.reply_form(
        "s",
        "f",
        serde_json::Map::new(),
        None
    ));
    assert_unsupported!(runtime.cancel_form("s", "f", None));
    assert_unsupported!(runtime.stage_revert("s", "m", true));
    assert_unsupported!(runtime.commit_revert("s"));
    assert_unsupported!(runtime.clear_revert("s"));
    assert_unsupported!(runtime.list_provider_integrations("/tmp"));
    assert_unsupported!(runtime.connect_provider_key(
        "/tmp",
        "i",
        "key".into(),
        "label".into(),
        serde_json::Map::new()
    ));
    assert_unsupported!(runtime.remove_provider_credential("/tmp", "i", "c"));
    assert_unsupported!(runtime.start_provider_oauth("/tmp", "i", "m"));
    assert_unsupported!(runtime.poll_provider_oauth("/tmp", "i", "a"));
    assert_unsupported!(runtime.complete_provider_oauth("/tmp", "i", "a", "c".into()));
    assert_unsupported!(runtime.cancel_provider_oauth("/tmp", "i", "a"));
    assert!(runtime.list_agents("/tmp").await.expect("agents").is_empty());

    runtime.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn usage_round_trip_reports_tokens_and_zero_cost() {
    let fake = FakeDsh::start().await;
    let runtime = attach(&fake).await;
    let usage = runtime
        .session_usage("session-fake")
        .await
        .expect("usage")
        .expect("usage present");
    assert_eq!(
        usage,
        SessionUsage {
            cost: 0.0,
            input_tokens: 10,
            output_tokens: 5,
            reasoning_tokens: 2,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
        }
    );
    runtime.shutdown().await.expect("shutdown");
}

#[cfg(unix)]
fn script(name: &str, body: &str) -> std::path::PathBuf {
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;

    let dir = std::env::temp_dir().join(format!("vela-dsh-runtime-{}-{name}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let path = dir.join("fake-dsh");
    let mut file = std::fs::File::create(&path).expect("script");
    file.write_all(b"#!/bin/sh\n").expect("shebang");
    file.write_all(body.as_bytes()).expect("body");
    drop(file);
    let mut permissions = std::fs::metadata(&path).expect("metadata").permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&path, permissions).expect("chmod");
    path
}

#[cfg(unix)]
#[tokio::test]
async fn connect_with_spawns_the_child_and_shutdown_sigterms_it() {
    let fake = FakeDsh::start().await;
    let readiness = format!(
        "echo 'dsh web: {}/?token={}'\nexec sleep 30\n",
        fake.base.as_str().trim_end_matches('/'),
        fake.token
    );
    let binary = script("lifecycle", &readiness);
    let config = vela_dsh::DshProcessConfig::new(&binary)
        .readiness_timeout(Duration::from_secs(2))
        .shutdown_timeout(Duration::from_secs(2));
    let runtime = DshRuntime::connect_with(config).await.expect("connect");
    assert_eq!(runtime.id(), RuntimeId::DeepSeek);
    let pid = runtime.pid().expect("spawned pid");
    assert_eq!(
        runtime.list_sessions(None).await.expect("list").len(),
        1,
        "the spawned child must be the fake server"
    );

    tokio::time::timeout(Duration::from_secs(4), runtime.shutdown())
        .await
        .expect("shutdown must not hang")
        .expect("shutdown result");
    // `shutdown` waits for the child, so it is reaped and signal 0 fails.
    assert_eq!(
        // SAFETY: signal 0 only probes an already-reaped child pid we spawned.
        unsafe { libc::kill(pid as libc::pid_t, 0) },
        -1,
        "the child must have exited"
    );
    let _ = std::fs::remove_dir_all(binary.parent().expect("script dir"));
}

#[cfg(unix)]
#[tokio::test]
async fn readiness_failure_keeps_the_stderr_tail() {
    let binary = script(
        "readiness-failure",
        "echo 'fatal: profile web failed' >&2\nexit 3\n",
    );
    let config = vela_dsh::DshProcessConfig::new(&binary)
        .readiness_timeout(Duration::from_secs(2));
    let error = match DshRuntime::connect_with(config).await {
        Ok(_) => panic!("the fake child never becomes ready"),
        Err(error) => error,
    };
    let text = error.to_string();
    assert!(text.contains("fatal: profile web failed"), "{text}");
    let _ = std::fs::remove_dir_all(binary.parent().expect("script dir"));
}

/// Wait until the fake server reports `expected` open streams for `endpoint`.
async fn wait_for_stream_count(
    fake: &FakeDsh,
    endpoint: &str,
    expected: usize,
    budget: Duration,
) {
    let started = Instant::now();
    loop {
        let active = fake.open_stream_count(endpoint);
        if active == expected {
            return;
        }
        assert!(
            started.elapsed() < budget,
            "expected {expected} open {endpoint} stream(s), saw {active}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn listing_100_sessions_opens_zero_follow_streams() {
    let fake = FakeDsh::start().await;
    fake.behavior().session_count = Some(100);
    let runtime = attach(&fake).await;

    let listed = runtime.list_sessions(None).await.expect("list");
    assert_eq!(listed.len(), 100);

    // The read must not have subscribed to anything. Assert on the server's
    // own open/most-recently-opened counts, not on adapter bookkeeping.
    let started = Instant::now();
    while started.elapsed() < Duration::from_millis(200) {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(fake.open_stream_count("session/follow"), 0);
    assert_eq!(
        fake.opened_stream_count("session/follow"),
        0,
        "listing 100 sessions must never open a follow stream"
    );
    // The per-runtime `$events` pump is still the one expected subscription.
    wait_for_stream_count(&fake, "$events", 1, Duration::from_secs(2)).await;

    runtime.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn opening_a_session_opens_one_follow_stream_and_reopening_reuses_it() {
    let fake = FakeDsh::start().await;
    let runtime = attach(&fake).await;
    let _ = runtime.list_sessions(None).await.expect("list");
    assert_eq!(fake.opened_stream_count("session/follow"), 0);

    let history = runtime
        .load_messages("session-fake")
        .await
        .expect("open session");
    assert!(history.is_array());
    assert_eq!(fake.open_stream_count("session/follow"), 1);
    assert_eq!(fake.opened_stream_count("session/follow"), 1);

    let reopened = runtime
        .load_messages("session-fake")
        .await
        .expect("reopen session");
    assert!(reopened.is_array());
    assert_eq!(
        fake.open_stream_count("session/follow"),
        1,
        "re-opening must reuse the live stream"
    );
    assert_eq!(
        fake.opened_stream_count("session/follow"),
        1,
        "re-opening must not open a second stream"
    );

    let follows = fake
        .opens()
        .into_iter()
        .filter(|open| open.endpoint == "session/follow")
        .collect::<Vec<_>>();
    assert_eq!(follows.len(), 1);
    assert_eq!(
        follows[0].args["request"]["address"]["sessionId"],
        "session-fake"
    );

    runtime.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn opening_a_second_session_opens_a_second_follow_stream() {
    let fake = FakeDsh::start().await;
    fake.behavior().session_count = Some(2);
    let runtime = attach(&fake).await;
    let _ = runtime.list_sessions(None).await.expect("list");
    assert_eq!(fake.opened_stream_count("session/follow"), 0);

    let _ = runtime.load_messages("session-1").await.expect("open one");
    assert_eq!(fake.open_stream_count("session/follow"), 1);
    let _ = runtime.load_messages("session-2").await.expect("open two");
    assert_eq!(fake.open_stream_count("session/follow"), 2);
    assert_eq!(fake.opened_stream_count("session/follow"), 2);

    runtime.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn shutdown_closes_every_follow_stream() {
    let fake = FakeDsh::start().await;
    fake.behavior().session_count = Some(2);
    let runtime = attach(&fake).await;
    let _ = runtime.load_messages("session-1").await.expect("open one");
    let _ = runtime.load_messages("session-2").await.expect("open two");
    assert_eq!(fake.open_stream_count("session/follow"), 2);

    runtime.shutdown().await.expect("shutdown");
    fake.wait_for_socket_close().await;
    assert_eq!(
        fake.open_stream_count("session/follow"),
        0,
        "the server must see every follow stream closed"
    );
    assert_eq!(fake.open_stream_count("$events"), 0);
}

#[tokio::test]
async fn follow_opened_after_history_backfills_the_snapshot_before_live_events() {
    let fake = FakeDsh::start().await;
    {
        let mut behavior = fake.behavior();
        behavior.rich_follow_snapshot = true;
        behavior.follow_events = vec![
            // The snapshot already ends at seq 8, so this replayed event sits
            // exactly on the seam and must not be delivered twice.
            json!({
                "type": "user/message",
                "seq": 8,
                "time": 18,
                "data": {
                    "id": "message-duplicate",
                    "role": "user",
                    "content": [{ "type": "text", "text": "replayed" }]
                }
            }),
            // The first genuinely new event after the backfill cut.
            json!({
                "type": "user/message",
                "seq": 9,
                "time": 19,
                "data": {
                    "id": "message-live",
                    "role": "user",
                    "content": [{ "type": "text", "text": "fresh" }]
                }
            }),
        ];
    }
    let runtime = attach(&fake).await;
    let mut events = runtime.event_stream(CancellationToken::new());

    let history = runtime
        .load_messages("session-fake")
        .await
        .expect("open session with history");
    assert_eq!(
        history.as_array().expect("message array").len(),
        2,
        "the opening snapshot supplies the hydrated history"
    );

    let seen = wait_for(&mut events, Duration::from_secs(5), |value| {
        value["type"] == "message.updated" && value["data"]["info"]["id"] == "message-live"
    })
    .await;
    let parsed = seen.iter().filter_map(parse_event).collect::<Vec<_>>();
    let position = |id: &str| {
        seen.iter().position(|value| {
            value["type"] == "message.updated" && value["data"]["info"]["id"] == id
        })
    };
    let user = position("message-user").expect("snapshot user row");
    let live = position("message-live").expect("live row after the snapshot");
    assert!(
        user < live,
        "the snapshot backfill must be delivered before live events"
    );

    let upserts = |id: &str| {
        parsed
            .iter()
            .filter(|event| matches!(event, AgentEvent::MessageUpsert { message, .. } if message.id == id))
            .count()
    };
    assert_eq!(upserts("message-user"), 1, "backfill delivered exactly once");
    assert_eq!(upserts("message-live"), 1, "live event delivered exactly once");
    assert!(
        !seen.iter().any(|value| {
            value["type"] == "message.updated" && value["data"]["info"]["id"] == "message-duplicate"
        }),
        "an event already covered by the snapshot must be suppressed at the seam"
    );
    assert_eq!(fake.opened_stream_count("session/follow"), 1);

    runtime.shutdown().await.expect("shutdown");
}

#[tokio::test]
async fn closing_a_session_cancels_its_follow_stream() {
    let fake = FakeDsh::start().await;
    let runtime = attach(&fake).await;
    let _ = runtime
        .load_messages("session-fake")
        .await
        .expect("open session");
    assert_eq!(fake.open_stream_count("session/follow"), 1);

    // The explicit close hook: the host sees the stream cancelled, not merely
    // abandoned when the whole runtime goes away.
    runtime.close_session("session-fake");
    wait_for_stream_count(&fake, "session/follow", 0, Duration::from_secs(2)).await;
    assert_eq!(fake.opened_stream_count("session/follow"), 1);

    // Opening again after an explicit close starts a fresh stream.
    let _ = runtime
        .load_messages("session-fake")
        .await
        .expect("reopen closed session");
    assert_eq!(fake.open_stream_count("session/follow"), 1);
    assert_eq!(fake.opened_stream_count("session/follow"), 2);

    runtime.shutdown().await.expect("shutdown");
}
