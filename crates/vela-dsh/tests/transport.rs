//! Integration tests against the in-process fake DSH server.

mod common;

use std::time::Duration;

use common::{FakeDsh, RpcRecord};
use serde_json::{Value, json};
use vela_dsh::{
    DshConnection, DshError, EventsFrame, EventsStreamItem, FollowFrame, Mux, MuxConfig, MuxEvent,
    RemoteEventOutcome, Stream, StreamError, StreamFrame,
};

fn connection(fake: &FakeDsh) -> DshConnection {
    DshConnection::new(fake.base.clone(), fake.token).expect("connection")
}

fn fast_mux(connection: DshConnection) -> Mux {
    Mux::connect(
        connection,
        MuxConfig {
            heartbeat_interval: Duration::from_millis(200),
            max_missed_heartbeats: 4,
            reconnect_initial: Duration::from_millis(20),
            reconnect_max: Duration::from_millis(200),
            channel_capacity: 32,
        },
    )
}

fn request_for(records: &[RpcRecord], endpoint: &str) -> RpcRecord {
    records
        .iter()
        .rev()
        .find(|record| record.endpoint == endpoint)
        .unwrap_or_else(|| panic!("no {endpoint} request in {records:?}"))
        .clone()
}

#[tokio::test]
async fn connect_cookie_and_unary_envelope() {
    let fake = FakeDsh::start().await;
    let connection = connection(&fake);

    let value = connection.session_list().await.expect("session list");
    assert_eq!(value.items.len(), 1);
    assert_eq!(value.items[0].session_id, "session-fake");
    assert_eq!(fake.connect_count(), 1);

    let record = request_for(&fake.requests(), "session/list");
    assert_eq!(record.method, "session/list");
    assert!(!record.rpc_id.is_empty());
    assert_eq!(record.args, json!({ "_request": {} }));
    assert!(record.has_cookie, "the API cookie must be sent");
    assert!(
        !record.has_authorization,
        "DSH uses no Authorization header"
    );
    assert!(record.has_host, "the browser-trust fence requires Host");
    assert_eq!(record.content_type.as_deref(), Some("application/json"));
}

#[tokio::test]
async fn typed_unary_endpoints_use_their_descriptor_wrappers() {
    let fake = FakeDsh::start().await;
    let connection = connection(&fake);

    let created = connection
        .session_create(&vela_dsh::SessionCreateRequest {
            cwd: Some("/tmp".into()),
            ..Default::default()
        })
        .await
        .expect("create");
    assert_eq!(created.session_id, "session-created");
    assert_eq!(
        request_for(&fake.requests(), "session/create").args,
        json!({ "request": { "cwd": "/tmp" } })
    );

    let state = connection
        .session_state("session-created")
        .await
        .expect("state");
    assert!(state.active);
    assert!(!state.running);
    assert_eq!(
        request_for(&fake.requests(), "session/state").args,
        json!({ "request": { "sessionId": "session-created" } })
    );

    let catalog = connection
        .session_model_catalog()
        .await
        .expect("model catalog");
    assert_eq!(catalog.default_selection.provider, "deepseek-official");
    assert_eq!(
        request_for(&fake.requests(), "session/modelCatalog").args,
        json!({})
    );

    let accepted = connection
        .session_prompt(&vela_dsh::SessionPromptRequest {
            request_id: "r1".into(),
            session_id: "session-created".into(),
            mode: vela_dsh::PromptMode::Queue,
            content: vec![vela_dsh::PromptContent::text("hello")],
            client_time_zone: Some("UTC".into()),
        })
        .await
        .expect("prompt");
    assert!(accepted.accepted);

    let cancelled = connection
        .session_cancel("session-created")
        .await
        .expect("cancel");
    assert!(cancelled.accepted);
    assert_eq!(
        request_for(&fake.requests(), "session/prompt").args,
        json!({ "request": {
            "requestId": "r1",
            "sessionId": "session-created",
            "mode": "queue",
            "content": [{ "type": "text", "text": "hello" }],
            "clientTimeZone": "UTC"
        }})
    );
}

async fn collect_stream(mut stream: Stream) -> (Vec<Value>, bool) {
    let mut items = Vec::new();
    while let Some(frame) = stream.recv().await {
        match frame {
            StreamFrame::Item(value) => items.push(value),
            StreamFrame::End => return (items, true),
            StreamFrame::Error(error) => panic!("unexpected stream error: {error}"),
            StreamFrame::Disconnected { .. } | StreamFrame::Reconnected => {}
        }
    }
    (items, false)
}

#[tokio::test]
async fn one_socket_multiplexes_two_streams() {
    let fake = FakeDsh::start().await;
    let mux = fast_mux(connection(&fake));

    let a = mux.open("test/two", json!({ "tag": "a" })).expect("open a");
    let b = mux.open("test/two", json!({ "tag": "b" })).expect("open b");
    let (a_items, a_ended) = collect_stream(a).await;
    let (b_items, b_ended) = collect_stream(b).await;

    assert!(a_ended && b_ended);
    assert_eq!(a_items.len(), 2);
    assert_eq!(b_items.len(), 2);
    assert!(a_items.iter().all(|item| item["stream"] == "a"));
    assert!(b_items.iter().all(|item| item["stream"] == "b"));
    assert_eq!(a_items[0]["n"], 1);
    assert_eq!(a_items[1]["n"], 2);
    assert_eq!(fake.ws_open_count(), 1, "all streams share one socket");
    let opens = fake.opens();
    assert_eq!(opens.len(), 2);
    assert_ne!(opens[0].stream_id, opens[1].stream_id);
    assert_eq!(opens[0].args["tag"], "a");

    mux.shutdown().await;
}

#[tokio::test]
async fn error_frame_is_surfaced_and_terminates_the_stream() {
    let fake = FakeDsh::start().await;
    let mux = fast_mux(connection(&fake));
    let mut stream = mux.open("test/error", json!({})).expect("open");

    match stream.recv().await {
        Some(StreamFrame::Error(StreamError { code, message, .. })) => {
            assert_eq!(code, "session/test-error");
            assert_eq!(message, "the host refused this stream");
        }
        other => panic!("expected error frame, got {other:?}"),
    }
    assert!(stream.recv().await.is_none(), "an error frame is terminal");
    mux.shutdown().await;
}

#[tokio::test]
async fn reconnect_reconnects_and_follow_replays_a_snapshot() {
    let fake = FakeDsh::start().await;
    {
        let mut behavior = fake.behavior();
        behavior.close_first_follow_socket = true;
        behavior.follow_event_after_snapshot = true;
    }
    let mux = fast_mux(connection(&fake));
    let mut lifecycle = mux.subscribe();
    let mut follow = mux.follow("session-1", true).expect("follow");

    let mut saw_first_snapshot = false;
    let mut saw_event = false;
    let mut saw_disconnected = false;
    let mut saw_reconnected = false;
    let mut saw_second_snapshot = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    while !(saw_second_snapshot && saw_disconnected && saw_reconnected) {
        let frame = tokio::time::timeout_at(deadline, follow.recv())
            .await
            .expect("follow timed out");
        match frame {
            Some(FollowFrame::Snapshot(snapshot)) => {
                assert_eq!(snapshot.header.id, "session-1");
                assert_eq!(snapshot.records.len(), 1);
                assert!(
                    snapshot.assistant_stream.is_some(),
                    "assistantStream baseline must be preserved"
                );
                if !saw_first_snapshot {
                    saw_first_snapshot = true;
                } else {
                    saw_second_snapshot = true;
                }
            }
            Some(FollowFrame::Event(event)) => {
                assert_eq!(event.event_type, "turn/start");
                assert_eq!(event.seq, 2);
                saw_event = true;
            }
            Some(FollowFrame::Disconnected { .. }) => saw_disconnected = true,
            Some(FollowFrame::Reconnected) => saw_reconnected = true,
            Some(FollowFrame::Unknown(value)) => panic!("unexpected unknown frame: {value}"),
            Some(FollowFrame::AssistantStream(frame)) => {
                panic!("unexpected assistant stream frame: {frame:?}")
            }
            Some(FollowFrame::Error(error)) => panic!("unexpected error: {error}"),
            Some(FollowFrame::End) => panic!("follow ended unexpectedly"),
            None => panic!("follow channel closed"),
        }
    }
    assert!(saw_first_snapshot && saw_event);
    assert!(fake.ws_open_count() >= 2, "a fresh socket was opened");
    let follow_opens = fake
        .opens()
        .into_iter()
        .filter(|open| open.endpoint == "session/follow")
        .collect::<Vec<_>>();
    assert!(
        follow_opens.len() >= 2,
        "the follow stream was reopened after the socket loss"
    );
    assert_eq!(
        follow_opens[0].args["request"]["address"]["sessionId"],
        "session-1"
    );
    assert_eq!(follow_opens[0].args["request"]["assistantStream"], true);

    let mut global = Vec::new();
    let global_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        match tokio::time::timeout_at(global_deadline, lifecycle.recv()).await {
            Ok(Ok(event)) => {
                global.push(event.clone());
                if matches!(event, MuxEvent::Reconnected) {
                    break;
                }
            }
            Ok(Err(error)) => panic!("lifecycle lagged: {error}"),
            Err(_) => break,
        }
    }
    assert!(
        global
            .iter()
            .any(|event| matches!(event, MuxEvent::Disconnected { .. })),
        "global Disconnected event missing: {global:?}"
    );
    assert!(
        global
            .iter()
            .any(|event| matches!(event, MuxEvent::Reconnected)),
        "global Reconnected event missing: {global:?}"
    );

    mux.shutdown().await;
}

#[tokio::test]
async fn unauthorized_after_socket_close_forces_a_fresh_connect() {
    let fake = FakeDsh::start().await;
    let connection = connection(&fake);
    let mux = fast_mux(connection.clone());
    let mut follow = mux.follow("session-1", false).expect("follow");
    assert!(matches!(
        follow.recv().await,
        Some(FollowFrame::Snapshot(_))
    ));

    mux.shutdown().await;
    fake.wait_for_socket_close().await;
    assert_eq!(fake.connect_count(), 1);

    let list = connection.session_list().await.expect("reauth then list");
    assert_eq!(list.items[0].session_id, "session-fake");
    assert_eq!(
        fake.connect_count(),
        2,
        "the 401 must force a fresh /connect"
    );
    assert_eq!(
        fake.unauthorized_count(),
        1,
        "the stale cookie must be rejected exactly once"
    );
}

#[tokio::test]
async fn events_stream_carries_ready_and_waterfall_and_answers() {
    let fake = FakeDsh::start().await;
    let connection = connection(&fake);
    let mux = fast_mux(connection.clone());
    let mut events = mux.events().expect("events");

    let client_id = match events.recv().await {
        Some(EventsStreamItem::Frame(EventsFrame::Ready { client_id, .. })) => client_id,
        other => panic!("expected ready frame, got {other:?}"),
    };
    assert_eq!(client_id, "client-1");
    let event_id = match events.recv().await {
        Some(EventsStreamItem::Frame(EventsFrame::Waterfall {
            event_id,
            agent_id,
            request,
            ..
        })) => {
            assert_eq!(agent_id, "session-fake");
            assert_eq!(request["toolName"], "bash");
            event_id
        }
        other => panic!("expected waterfall frame, got {other:?}"),
    };

    connection
        .answer_event_parts(
            client_id,
            event_id.clone(),
            RemoteEventOutcome::result(json!({ "approved": true })),
        )
        .await
        .expect("answer event");
    let results = fake.event_results();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0]["eventId"], event_id);
    assert_eq!(results[0]["outcome"]["kind"], "result");
    assert_eq!(results[0]["outcome"]["value"]["approved"], true);
    assert!(!fake.requests().last().expect("recorded").has_authorization);

    mux.shutdown().await;
}

#[tokio::test]
async fn rpc_surfaces_gateway_failures_from_the_envelope() {
    let fake = FakeDsh::start().await;
    let connection = connection(&fake);
    // The fake returns a `gateway/arguments-invalid` result when `_request` is
    // missing; calling the raw endpoint without the wrapper exercises envelope
    // failure mapping rather than HTTP failure mapping.
    match connection.rpc_value("session/list", json!({})).await {
        Err(DshError::Gateway { code, .. }) => assert_eq!(code, "gateway/arguments-invalid"),
        other => panic!("expected Gateway failure, got {other:?}"),
    }
}

#[tokio::test]
async fn unknown_json_frames_do_not_fail_a_follow_stream() {
    let fake = FakeDsh::start().await;
    let mux = fast_mux(connection(&fake));
    // `test/unknown` is not session/follow, so exercise the generic stream
    // path: unknown item payloads remain JSON values, and the stream ends.
    let mut stream = mux.open("test/unknown", json!({})).expect("open");
    match stream.recv().await {
        Some(StreamFrame::Item(value)) => assert_eq!(value["type"], "future-frame"),
        other => panic!("expected raw item, got {other:?}"),
    }
    assert!(matches!(stream.recv().await, Some(StreamFrame::End)));
    mux.shutdown().await;
}

#[tokio::test]
async fn mux_does_not_send_origin_on_upgrade() {
    let fake = FakeDsh::start().await;
    let mux = fast_mux(connection(&fake));
    let mut follow = mux.follow("session-1", false).expect("follow");
    let _ = follow.recv().await;
    assert!(!fake.origin_present_on_upgrade());
    mux.shutdown().await;
}

#[tokio::test]
async fn mux_shutdown_is_prompt_and_closes_the_socket() {
    let fake = FakeDsh::start().await;
    let mux = fast_mux(connection(&fake));
    let _follow = mux.follow("session-1", false).expect("follow");
    tokio::time::timeout(Duration::from_secs(2), mux.shutdown())
        .await
        .expect("shutdown must not hang");
    fake.wait_for_socket_close().await;
}
