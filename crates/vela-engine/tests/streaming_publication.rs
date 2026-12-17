#[path = "support/streaming_publication.rs"]
mod fixture;

use fixture::{Fixture, wait_for};
use serde_json::json;
use std::sync::Arc;
use tokio::sync::broadcast;
use vela_core::{session::SessionPhase, transcript::BlockKind};
use vela_engine::EngineUpdate;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ten_thousand_wire_deltas_are_batched_deduplicated_and_replay_from_disk() {
    let fixture = Fixture::start().await;
    let view = fixture.engine.view("ses_stream").unwrap();
    let mut updates = fixture.engine.subscribe();
    let started = std::time::Instant::now();
    fixture.send_identified("start", "session.step.started", json!({"sessionID":"ses_stream","assistantMessageID":"live"}));
    for batch in 0..100 {
        for item in 0..100 {
            let id = format!("token-{}", batch * 100 + item);
            let data = json!({"sessionID":"ses_stream","assistantMessageID":"live","ordinal":0,"delta":"x"});
            fixture.send_identified(&id, "session.text.delta", data.clone());
            if item % 10 == 0 { fixture.send_identified(&id, "session.text.delta", data); }
        }
        // Advance at acknowledged publication boundaries rather than racing
        // the fixture's finite SSE buffer against machine/disk scheduling.
        // Every frame still contains 100 deltas plus duplicate deliveries.
        let expected = (batch + 1) * 100;
        wait_for(|| view.presentation().blocks.iter().any(|block|
            block.message_id.as_ref() == "live" && block.text.len() >= expected)).await;
        if batch % 25 == 24 { eprintln!("stream publication: {expected} deltas in {:?}", started.elapsed()); }
    }
    fixture.send_identified("end", "session.step.ended", json!({"sessionID":"ses_stream","assistantMessageID":"live","finish":"stop"}));
    wait_for(|| view.presentation().phase == SessionPhase::Idle && view.presentation().blocks.iter()
        .any(|block| block.message_id.as_ref() == "live" && block.text.len() == 10_000)).await;
    let mut publications = 0;
    while let Ok(update) = updates.try_recv() {
        publications += usize::from(matches!(update, EngineUpdate::Session(ref id) if id == "ses_stream"));
    }
    assert!(publications > 1 && publications < 200, "10k tokens must publish at frame cadence, got {publications}");
    let path = fixture.journal_path("ses_stream");
    let records = vela_engine::stream_journal::read_records(&path).unwrap();
    let wire = records.iter().filter_map(|record| match record {
        vela_core::run_log::RunRecord::Event(event) => Some(event), _ => None,
    }).collect::<Vec<_>>();
    assert_eq!(wire.len(), 10_002);
    assert!(wire.iter().all(|event| event.run_id == wire[0].run_id));
    let mut replay = vela_engine::stream_journal::replay_file(&path, "ses_stream").unwrap();
    let replayed = replay.blocks();
    let snapshot = view.presentation();
    assert_eq!(replayed.len(), snapshot.blocks.len());
    for (restored, published) in replayed.iter().zip(snapshot.blocks.iter()) {
        assert_eq!(restored.id, published.id);
        assert_eq!(restored.text, published.text);
        assert_eq!(restored.status, published.status);
        assert_eq!(restored.streaming, published.streaming);
    }
    assert_eq!(replay.phase(), snapshot.phase);
    fixture.engine.shutdown_and_wait().await;
}

#[tokio::test]
async fn all_eight_open_panels_keep_publishing_with_the_default_warm_limit() {
    let ids = (0..vela_core::session::MAX_SIMULTANEOUS_PANELS)
        .map(|index| format!("ses_panel_{index}")).collect::<Vec<_>>();
    let fixture = Fixture::stress(ids.clone(), 0).await;
    for id in &ids {
        fixture.finish_text(id, "All visible panels stay live");
    }
    wait_for(|| ids.iter().all(|id| fixture.engine.view(id).is_some_and(|view| {
        view.presentation().blocks.iter().any(|block| block.text.as_ref() == "All visible panels stay live")
    }))).await;
    assert_eq!(fixture.engine.open_views(), ids.len());
    fixture.engine.shutdown_and_wait().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn lagged_subscriber_reads_final_atomic_snapshot_and_retirement_without_another_event() {
    let fixture = Fixture::start().await;
    let view = fixture.engine.view("ses_stream").unwrap();
    let original = view.presentation();
    let mut slow = fixture.engine.subscribe();
    fixture.overflow_notifications("ses_stream");
    let final_text = "Final **Markdown** response 🌍";
    // Send the settling events explicitly without a trailing execution event,
    // so the wait predicate below cannot be satisfied before the last source
    // mutation has been applied.
    fixture.send(
        "session.step.started",
        json!({"sessionID":"ses_stream","assistantMessageID":"live"}),
    );
    fixture.send(
        "session.text.delta",
        json!({"sessionID":"ses_stream","assistantMessageID":"live","ordinal":0,"delta":final_text}),
    );
    fixture.send(
        "session.step.ended",
        json!({"sessionID":"ses_stream","assistantMessageID":"live","finish":"stop"}),
    );
    wait_for(|| {
        let snapshot = view.presentation();
        snapshot.phase == SessionPhase::Idle
            && snapshot.blocks.iter().any(|block| {
                block.kind == BlockKind::Assistant && block.text.as_ref() == final_text
            })
    })
    .await;

    assert!(
        matches!(
            slow.try_recv(),
            Err(broadcast::error::TryRecvError::Lagged(_))
        ),
        "the fixture must actually overflow a real subscriber"
    );
    // No more source events are sent. Pull the canonical revision immediately,
    // as a UI must do on Lagged rather than waiting for one more notification.
    let final_snapshot = view.presentation();
    assert!(final_snapshot.revision > original.revision);
    assert_eq!(final_snapshot.revision, final_snapshot.markdown.revision);
    assert_eq!(final_snapshot.revision, view.transcript_revision());
    assert_eq!(final_snapshot.phase, SessionPhase::Idle);
    let final_block = final_snapshot
        .blocks
        .iter()
        .find(|block| block.kind == BlockKind::Assistant && block.text.as_ref() == final_text)
        .unwrap();
    assert!(!final_block.streaming);
    assert!(final_block.completed_at.is_some());
    assert!(final_snapshot.markdown.find(final_text, false).is_some());
    assert!(
        original
            .blocks
            .iter()
            .zip(final_snapshot.blocks.iter())
            .all(|(previous, current)| {
                previous.id == current.id && previous.text == current.text
            }),
        "the previous revision must remain an immutable prefix of the new source"
    );
    assert!(final_snapshot.blocks.len() > original.blocks.len());
    tokio::task::yield_now().await;
    assert!(
        Arc::ptr_eq(&final_snapshot, &view.presentation()),
        "the final revision is already published without another event"
    );

    let mut deletion = fixture.engine.subscribe();
    fixture.send("session.deleted", json!({"sessionID":"ses_stream"}));
    fixture.overflow_notifications("ses_noise");
    fixture.finish_text("ses_noise", "Noise stream finished");
    wait_for(|| {
        fixture.engine.session_is_retired("ses_stream")
            && fixture.engine.view("ses_noise").is_some_and(|view| {
                view.presentation()
                    .blocks
                    .iter()
                    .any(|block| block.text.as_ref() == "Noise stream finished")
            })
    })
    .await;
    assert!(matches!(
        deletion.try_recv(),
        Err(broadcast::error::TryRecvError::Lagged(_))
    ));
    while let Ok(update) = deletion.try_recv() {
        assert!(
            !matches!(update, EngineUpdate::SessionRemoved(ref id) if id == "ses_stream"),
            "deletion must have fallen out of the retained notification buffer"
        );
    }
    assert!(fixture.engine.session_is_retired("ses_stream"));
    assert!(fixture.engine.view("ses_stream").is_none());
    assert!(
        !fixture
            .engine
            .sessions()
            .iter()
            .any(|session| session.id == "ses_stream")
    );
    fixture.engine.shutdown_and_wait().await;
}

#[tokio::test]
async fn authoritative_text_replaces_markdown_boundaries_live_and_on_replay() {
    let fixture = Fixture::start().await;
    let session = "ses_stream";
    let view = fixture.engine.view(session).unwrap();
    let part = "corrected-text";
    let draft = "a\n\ndraft";
    let corrected = "a revised 🌍 answer";
    let data = json!({"sessionID":session,"assistantMessageID":"correction","partID":part});
    let mut delta = data.clone();
    delta["delta"] = json!(draft);
    fixture.send_identified("draft", "session.text.delta", delta);
    wait_for(|| view.presentation().blocks.iter().filter(|b| b.part_id.as_ref() == part).count() == 2).await;
    let snapshot = view.presentation();
    let first_id = snapshot.blocks.iter().find(|b| b.part_id.as_ref() == part).unwrap().id.clone();

    let mut end = data;
    end["text"] = json!(corrected);
    fixture.send_identified("corrected", "session.text.ended", end);
    wait_for(|| view.presentation().blocks.iter().any(|b| {
        b.part_id.as_ref() == part && !b.streaming
    })).await;
    let check = |blocks: &[vela_core::transcript::Block]| {
        let mut matching = blocks.iter().filter(|b| b.part_id.as_ref() == part);
        let first = matching.next().unwrap();
        assert_eq!(first.text.as_ref(), corrected);
        assert_eq!(first.id, first_id);
        assert!(!first.streaming);
        assert!(matching.next().is_none());
    };
    check(&view.presentation().blocks);
    fixture.engine.shutdown_and_wait().await;
    let mut replay = vela_engine::stream_journal::replay_file(&fixture.journal_path(session), session).unwrap();
    check(replay.blocks());
}

#[tokio::test]
async fn parallel_calls_keep_start_order_when_results_arrive_in_reverse() {
    use vela_core::transcript::{Block, ToolStatus};

    let fixture = Fixture::start().await;
    let session = "ses_stream";
    let view = fixture.engine.view(session).unwrap();
    let send = |kind: &str, mut data: serde_json::Value| {
        data["sessionID"] = json!(session);
        data["assistantMessageID"] = json!("parallel");
        fixture.send(kind, data);
    };
    send("session.text.ended", json!({"partID":"comment","text":"Checking both files."}));
    for id in ["first", "second"] {
        send("session.tool.input.started", json!({"id":id,"name":"read"}));
        send("session.tool.called", json!({"id":id,"input":{"file":id}}));
    }
    let finish = |id: &str| {
        send("session.tool.success", json!({"id":id,"content":[{"type":"text","text":id}]}));
    };
    finish("second");
    wait_for(|| {
        let snapshot = view.presentation();
        let status = |id: &str| snapshot.blocks.iter()
            .find(|b| b.part_id.as_ref() == id).map(|b| &b.status);
        status("first") == Some(&ToolStatus::Running)
            && status("second") == Some(&ToolStatus::Success)
    }).await;
    finish("first");
    send("session.text.ended", json!({"partID":"answer","ordinal":1,"text":"Both files checked."}));
    wait_for(|| view.presentation().blocks.iter().any(|b| b.part_id.as_ref() == "answer")).await;

    let verify = |blocks: &[Block]| {
        let rows: Vec<_> = blocks.iter().filter(|b| b.message_id.as_ref() == "parallel").collect();
        let ids: Vec<_> = rows.iter().map(|b| b.part_id.as_ref()).collect();
        assert_eq!(ids, ["comment", "first", "second", "answer"]);
        for row in &rows[1..3] {
            assert_eq!(row.status, ToolStatus::Success);
            assert_eq!(row.output, row.part_id);
        }
    };
    verify(&view.presentation().blocks);
    fixture.engine.shutdown_and_wait().await;
    let mut replay = vela_engine::stream_journal::replay_file(&fixture.journal_path(session), session).unwrap();
    verify(replay.blocks());
}

#[tokio::test]
async fn interrupt_settles_pending_call_without_losing_finished_sibling_on_replay() {
    use vela_core::transcript::{Block, ToolStatus};
    let fixture = Fixture::start().await;
    let session = "ses_stream";
    let view = fixture.engine.view(session).unwrap();
    for id in ["completed", "pending"] {
        fixture.send("session.tool.called", json!({"sessionID":session,
            "assistantMessageID":"interrupted", "id":id, "input":{"filePath":"notes.md"}}));
    }
    fixture.send("session.tool.success", json!({"sessionID":session,
        "assistantMessageID":"interrupted", "id":"completed", "content":[{"type":"text","text":"found"}]}));
    wait_for(|| view.presentation().blocks.iter().any(|b|
        b.part_id.as_ref() == "pending" && b.status == ToolStatus::Running)).await;
    fixture.send("session.execution.interrupted", json!({"sessionID":session}));
    // The phase is already idle while tools stream, so wait on the call
    // actually settling; a stop must not leave it running.
    wait_for(|| {
        view.presentation()
            .blocks
            .iter()
            .any(|b| b.part_id.as_ref() == "pending" && b.interrupted)
    })
    .await;
    assert_eq!(view.presentation().phase, SessionPhase::Idle);
    let check = |blocks: &[Block]| {
        let completed = blocks.iter().find(|b| b.part_id.as_ref() == "completed").unwrap();
        let pending = blocks.iter().find(|b| b.part_id.as_ref() == "pending").unwrap();
        assert_eq!(completed.status, ToolStatus::Success);
        assert_eq!(completed.output.as_ref(), "found");
        assert_eq!(pending.status, ToolStatus::Failed);
        assert!(pending.interrupted && !pending.streaming);
    };
    check(&view.presentation().blocks);
    fixture.engine.shutdown_and_wait().await;
    let mut replay = vela_engine::stream_journal::replay_file(&fixture.journal_path(session), session).unwrap();
    check(replay.blocks());
}

#[tokio::test]
async fn reasoning_sections_and_corrected_answer_follow_the_same_clock_on_replay() {
    use vela_core::transcript::Block;

    let fixture = Fixture::start().await;
    let session = "ses_stream";
    let view = fixture.engine.view(session).unwrap();
    let epoch = 1_800_000_000_000;
    let send = |offset, kind, mut data: serde_json::Value| {
        data["sessionID"] = json!(session);
        data["assistantMessageID"] = json!("garden");
        fixture.send_at(&format!("garden-{offset}"), kind, epoch + offset, data);
    };
    send(0, "session.step.started", json!({}));
    send(10, "session.reasoning.delta", json!({"ordinal":0,"delta":"Count entries."}));
    send(20, "session.reasoning.ended", json!({"ordinal":0,"text":"Count entries."}));
    send(30, "session.reasoning.delta", json!({"ordinal":1,"delta":"Check names."}));
    send(40, "session.reasoning.ended", json!({"ordinal":1,"text":"Check names."}));
    send(50, "session.text.delta", json!({"ordinal":0,"delta":"Two herbs."}));
    wait_for(|| view.presentation().blocks.iter().any(|b| b.text.as_ref() == "Two herbs." && b.streaming)).await;
    send(60, "session.text.ended", json!({"ordinal":0,"text":"Three herbs."}));
    send(70, "session.step.ended", json!({"finish":"stop"}));
    wait_for(|| view.presentation().blocks.iter().any(|b| b.message_id.as_ref() == "garden"
        && b.completed_at == Some(epoch + 70))).await;
    let check = |blocks: &[Block]| {
        let rows = blocks.iter().filter(|b| b.message_id.as_ref() == "garden")
            .map(|b| (&b.kind, b.text.as_ref(), b.streaming)).collect::<Vec<_>>();
        assert_eq!(rows, [
            (&BlockKind::Reasoning, "Count entries.", false),
            (&BlockKind::Reasoning, "Check names.", false),
            (&BlockKind::Assistant, "Three herbs.", false),
        ]);
    };
    check(&view.presentation().blocks);
    fixture.engine.shutdown_and_wait().await;
    let mut replay = vela_engine::stream_journal::replay_file(&fixture.journal_path(session), session).unwrap();
    check(replay.blocks());
}

#[tokio::test]
async fn inbox_enqueue_then_delivery_creates_one_canonical_row_without_message_updated() {
    let fixture = Fixture::start().await;
    let session = "ses_stream";
    let view = fixture.engine.view(session).unwrap();
    let before = fixture.inbox_requests();
    fixture.send_identified(
        "inbox-enqueue",
        "session.inbox.enqueued",
        json!({
            "sessionID": session,
            "inboxID": "msg_queued",
            "delivery": "queue",
            "item": {
                "id": "msg_queued",
                "sessionID": session,
                "time": {"created": 1},
                "type": "user",
                "delivery": "queue",
                "payload": {
                    "text": "queued follow-up",
                    "files": [{"name": "shot.png", "mime": "image/png"}]
                }
            }
        }),
    );
    wait_for(|| fixture.inbox_requests() > before).await;
    assert!(
        !view
            .presentation()
            .blocks
            .iter()
            .any(|block| block.text.as_ref() == "queued follow-up"),
        "enqueue alone must not create a visible chat row"
    );

    let before = fixture.inbox_requests();
    fixture.deliver_inbox(session, "msg_queued", "queued follow-up", 5_000);
    wait_for(|| {
        view.presentation().blocks.iter().any(|block| {
            block.kind == BlockKind::User
                && block.message_id.as_ref() == "msg_queued"
                && block.text.as_ref() == "queued follow-up"
        })
    })
    .await;
    wait_for(|| fixture.inbox_requests() > before).await;
    let delivered = view
        .presentation()
        .blocks
        .iter()
        .filter(|block| block.kind == BlockKind::User && block.text.as_ref() == "queued follow-up")
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(delivered.len(), 1, "delivery must create exactly one user row");
    assert_eq!(delivered[0].message_id.as_ref(), "msg_queued");
    assert_eq!(
        delivered[0]
            .attachments
            .iter()
            .map(AsRef::as_ref)
            .collect::<Vec<_>>(),
        ["shot.png"]
    );
    assert!(
        delivered[0].message_id.as_ref().starts_with("msg_"),
        "queued delivery must not leave an optimistic local row"
    );

    // A later authoritative history read carries the same message ID; it
    // must reconcile rather than duplicate or lose the row.
    let before_requests = fixture.message_requests();
    let before_revision = view.transcript_revision();
    fixture.send("server.connected", json!({}));
    wait_for(|| {
        fixture.message_requests() > before_requests
            && view.transcript_revision() > before_revision
    })
    .await;
    assert_eq!(
        view.presentation()
            .blocks
            .iter()
            .filter(|block| block.kind == BlockKind::User && block.message_id.as_ref() == "msg_queued")
            .count(),
        1,
        "history hydration must reconcile the delivered row by ID"
    );

    // Subagent completion envelopes travel through the same inbox channel but
    // never become visible rows.
    fixture.send(
        "session.inbox.enqueued",
        json!({
            "sessionID": session,
            "inboxID": "msg_background",
            "delivery": "queue",
            "item": {
                "id": "msg_background",
                "type": "user",
                "payload": {
                    "text": "<background-result kind=\"subagent\" sessionID=\"ses_child\">done</background-result>"
                }
            }
        }),
    );
    fixture.send(
        "session.inbox.delivered",
        json!({"sessionID": session, "inboxID": "msg_background"}),
    );
    fixture.finish_text(session, "After queued delivery");
    wait_for(|| {
        view.presentation()
            .blocks
            .iter()
            .any(|block| block.text.as_ref() == "After queued delivery")
    })
    .await;
    assert!(
        !view
            .presentation()
            .blocks
            .iter()
            .any(|block| block.message_id.as_ref() == "msg_background"
                || block.text.contains("<background-result")),
        "subagent background results must not be materialized"
    );

    fixture.engine.shutdown_and_wait().await;
    let mut replay = vela_engine::stream_journal::replay_file(
        &fixture.journal_path(session),
        session,
    )
    .unwrap();
    let replayed = replay
        .blocks()
        .iter()
        .filter(|block| block.kind == BlockKind::User && block.message_id.as_ref() == "msg_queued")
        .count();
    assert_eq!(replayed, 1, "delivered queued row must replay from the journal");
}

#[tokio::test]
async fn queued_prompt_survives_missing_enqueue_event_and_snapshot_metadata() {
    let fixture = Fixture::start().await;
    let session = "ses_stream";
    let view = fixture.engine.view(session).unwrap();
    let mut updates = fixture.engine.subscribe();
    let before = fixture.inbox_requests();
    fixture.engine.queue_prompt(session, "queued through Vela");
    wait_for(|| fixture.prompts.lock().unwrap().len() == 1).await;
    let mut queued_id = None;
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if let Ok(EngineUpdate::Inbox { items, .. }) = updates.recv().await
                && let Some(item) = items
                    .into_iter()
                    .find(|item| item.text == "queued through Vela")
            {
                queued_id = Some(item.id);
                break;
            }
        }
    })
    .await
    .expect("inbox snapshot publishes the queued item");
    let queued_id = queued_id.unwrap();
    assert!(fixture.inbox_requests() > before);
    assert!(
        !view
            .presentation()
            .blocks
            .iter()
            .any(|block| block.text.as_ref() == "queued through Vela"),
        "queued submission must not write an optimistic row"
    );
    fixture.deliver_inbox(session, &queued_id, "queued through Vela", 6_000);
    wait_for(|| {
        view.presentation().blocks.iter().any(|block| {
            block.kind == BlockKind::User
                && block.message_id.as_ref() == queued_id
                && block.text.as_ref() == "queued through Vela"
        })
    })
    .await;
    assert!(
        view.presentation().blocks.iter().all(|block| {
            block.text.as_ref() != "queued through Vela" || !block.message_id.starts_with("local:")
        })
    );
    fixture.engine.shutdown_and_wait().await;
}

async fn wait_for_inbox_update(
    updates: &mut broadcast::Receiver<EngineUpdate>,
    session: &str,
    predicate: impl Fn(&[vela_core::runtime::InboxItem]) -> bool,
) -> Vec<vela_core::runtime::InboxItem> {
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            match updates.recv().await {
                Ok(EngineUpdate::Inbox {
                    session_id,
                    items,
                    error: None,
                }) if session_id == session && predicate(&items) => return items,
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => panic!("engine updates closed"),
            }
        }
    })
    .await
    .expect("inbox update did not arrive")
}

#[tokio::test]
async fn delivered_item_cannot_resurrect_from_a_stale_inbox_snapshot() {
    let fixture = Fixture::start().await;
    let session = "ses_stream";
    let view = fixture.engine.view(session).unwrap();
    let mut updates = fixture.engine.subscribe();
    fixture.enqueue_inbox(session, "msg_once", "delivered once", "queue");
    wait_for_inbox_update(&mut updates, session, |items| {
        items.iter().any(|item| item.id == "msg_once")
    })
    .await;

    fixture.deliver_inbox(session, "msg_once", "delivered once", 9_000);
    wait_for(|| {
        view.presentation().blocks.iter().any(|block| {
            block.kind == BlockKind::User
                && block.message_id.as_ref() == "msg_once"
                && block.text.as_ref() == "delivered once"
        })
    })
    .await;
    wait_for_inbox_update(&mut updates, session, |items| {
        !items.iter().any(|item| item.id == "msg_once")
    })
    .await;

    // A stale list response still containing the delivered inbox ID must be
    // filtered by the terminal tombstone rather than re-adding the chip.
    fixture.put_inbox_item(
        session,
        json!({
            "id": "msg_once",
            "sessionID": session,
            "time": {"created": 1},
            "type": "user",
            "delivery": "queue",
            "payload": {"text": "delivered once"},
        }),
    );
    while updates.try_recv().is_ok() {}
    let before = fixture.inbox_requests();
    fixture.engine.refresh_inbox(session);
    wait_for(|| fixture.inbox_requests() > before).await;
    let items = wait_for_inbox_update(&mut updates, session, |_| true).await;
    assert!(
        items.is_empty(),
        "stale inbox snapshot resurrected a delivered chip: {items:?}"
    );
    assert!(
        view.presentation()
            .blocks
            .iter()
            .filter(|block| block.kind == BlockKind::User && block.message_id.as_ref() == "msg_once")
            .count()
            == 1,
        "stale snapshot handling must not duplicate the canonical row"
    );
    fixture.engine.shutdown_and_wait().await;
}

#[tokio::test]
async fn delivery_clears_the_queue_even_when_the_followup_inbox_refresh_fails() {
    let fixture = Fixture::start().await;
    let session = "ses_stream";
    let view = fixture.engine.view(session).unwrap();
    let mut updates = fixture.engine.subscribe();
    fixture.enqueue_inbox(session, "msg_fail_refresh", "still delivered", "queue");
    wait_for_inbox_update(&mut updates, session, |items| {
        items.iter().any(|item| item.id == "msg_fail_refresh")
    })
    .await;

    fixture.fail_inbox(true);
    fixture.deliver_inbox(session, "msg_fail_refresh", "still delivered", 9_100);
    wait_for(|| {
        view.presentation().blocks.iter().any(|block| {
            block.kind == BlockKind::User && block.message_id.as_ref() == "msg_fail_refresh"
        })
    })
    .await;
    let items = wait_for_inbox_update(&mut updates, session, |items| {
        !items.iter().any(|item| item.id == "msg_fail_refresh")
    })
    .await;
    assert!(items.is_empty());
    fixture.engine.shutdown_and_wait().await;
}

#[tokio::test]
async fn wrapped_inbox_lifecycle_events_drive_queue_updates_and_refreshes() {
    let fixture = Fixture::start().await;
    let session = "ses_stream";
    let view = fixture.engine.view(session).unwrap();
    let mut updates = fixture.engine.subscribe();
    fixture.send_raw(json!({
        "payload": {
            "type": "session.inbox.enqueued.1",
            "data": {
                "sessionID": session,
                "inboxID": "msg_wrapped",
                "delivery": "queue",
                "item": {
                    "id": "msg_wrapped",
                    "type": "user",
                    "payload": {"text": "wrapped event"}
                }
            }
        }
    }));
    wait_for_inbox_update(&mut updates, session, |items| {
        items.iter().any(|item| item.id == "msg_wrapped")
    })
    .await;

    let before = fixture.inbox_requests();
    fixture.send_raw(json!({
        "event": "session.inbox.delivered.2",
        "properties": {"sessionID": session, "inboxID": "msg_wrapped"}
    }));
    wait_for(|| {
        view.presentation().blocks.iter().any(|block| {
            block.kind == BlockKind::User
                && block.message_id.as_ref() == "msg_wrapped"
                && block.text.as_ref() == "wrapped event"
        })
    })
    .await;
    wait_for(|| fixture.inbox_requests() > before).await;
    let items = wait_for_inbox_update(&mut updates, session, |items| {
        !items.iter().any(|item| item.id == "msg_wrapped")
    })
    .await;
    assert!(items.is_empty());
    fixture.engine.shutdown_and_wait().await;
}

#[tokio::test]
async fn canonical_delivery_reconciles_a_local_recovery_duplicate() {
    let fixture = Fixture::start_with_workspace().await;
    let session = "ses_stream";
    let directory = fixture
        .engine
        .view(session)
        .unwrap()
        .summary()
        .directory
        .clone();
    let view = fixture.engine.view(session).unwrap();
    // This text is rejected by the fixture prompt endpoint, creating durable
    // local recovery for an ambiguous failure.
    fixture
        .engine
        .prompt_with_behavior(
            session,
            "recover queued prompt",
            Vec::new(),
            Some(vela_engine::message_queue::FollowUpBehavior::Queue),
        );
    wait_for(|| !fixture.engine.local_queue(&directory, session).is_empty()).await;
    assert_eq!(
        fixture.engine.local_queue(&directory, session)[0].text,
        "recover queued prompt"
    );

    // The runtime later confirms that exact prompt was accepted and delivered:
    // canonical truth supersedes the local fallback duplicate.
    fixture.enqueue_inbox(session, "msg_recovered", "recover queued prompt", "queue");
    fixture.deliver_inbox(session, "msg_recovered", "recover queued prompt", 9_200);
    wait_for(|| {
        view.presentation().blocks.iter().any(|block| {
            block.kind == BlockKind::User && block.message_id.as_ref() == "msg_recovered"
        })
    })
    .await;
    wait_for(|| fixture.engine.local_queue(&directory, session).is_empty()).await;
    fixture.engine.shutdown_and_wait().await;
}

#[tokio::test]
async fn prompt_error_reuses_observed_pending_inbox_instead_of_local_duplicate() {
    let fixture = Fixture::start_with_workspace().await;
    let session = "ses_stream";
    let directory = fixture
        .engine
        .view(session)
        .unwrap()
        .summary()
        .directory
        .clone();
    let mut updates = fixture.engine.subscribe();
    // The fixture rejects this queued prompt with 503, but its enqueue event is
    // observed first just like a transport failure after server admission.
    fixture.enqueue_inbox(session, "msg_accepted", "recover queued prompt", "queue");
    wait_for_inbox_update(&mut updates, session, |items| {
        items.iter().any(|item| item.id == "msg_accepted")
    })
    .await;
    fixture
        .engine
        .prompt_with_behavior(
            session,
            "recover queued prompt",
            Vec::new(),
            Some(vela_engine::message_queue::FollowUpBehavior::Queue),
        );
    wait_for(|| fixture.prompts.lock().unwrap().len() == 1).await;
    tokio::time::sleep(std::time::Duration::from_millis(80)).await;
    assert!(
        fixture.engine.local_queue(&directory, session).is_empty(),
        "observed pending inbox input must not also become local recovery"
    );
    assert!(
        fixture
            .engine
            .view(session)
            .unwrap()
            .presentation()
            .blocks
            .iter()
            .all(|block| !block.text.contains("Prompt failed")),
        "an accepted prompt must not emit a false failure notice"
    );
    fixture.engine.shutdown_and_wait().await;
}

#[tokio::test]
async fn unresolved_delivery_rehydrates_authoritative_history() {
    let fixture = Fixture::start().await;
    let session = "ses_stream";
    let view = fixture.engine.view(session).unwrap();
    fixture.deliver_inbox(session, "msg_history_only", "delivered before connect", 7_000);
    wait_for(|| {
        view.presentation().blocks.iter().any(|block| {
            block.kind == BlockKind::User
                && block.message_id.as_ref() == "msg_history_only"
                && block.text.as_ref() == "delivered before connect"
        })
    })
    .await;
    fixture.engine.shutdown_and_wait().await;
}

#[tokio::test]
async fn idle_or_stale_prompt_joins_existing_queue_instead_of_steering_ahead() {
    let fixture = Fixture::start().await;
    let session = "ses_stream";
    let view = fixture.engine.view(session).unwrap();
    let before = fixture.inbox_requests();
    fixture.enqueue_inbox(session, "msg_old", "older queued prompt", "queue");
    wait_for(|| fixture.inbox_requests() > before).await;

    let mut updates = fixture.engine.subscribe();
    fixture.engine.prompt(session, "new prompt after queue");
    wait_for(|| fixture.prompts.lock().unwrap().len() == 1).await;
    assert_eq!(
        fixture.prompts.lock().unwrap()[0]["delivery"], "queue",
        "a normal send must join an existing queue instead of steering ahead"
    );
    let mut new_id = None;
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if let Ok(EngineUpdate::Inbox { items, .. }) = updates.recv().await
                && let Some(item) = items
                    .into_iter()
                    .find(|item| item.text == "new prompt after queue")
            {
                new_id = Some(item.id);
                break;
            }
        }
    })
    .await
    .expect("inbox snapshot publishes the newly queued prompt");
    let new_id = new_id.unwrap();
    assert!(
        !view
            .presentation()
            .blocks
            .iter()
            .any(|block| block.text.as_ref() == "new prompt after queue"),
        "the newly queued prompt must not appear before older queued work delivers"
    );

    fixture.deliver_inbox(session, "msg_old", "older queued prompt", 8_000);
    wait_for(|| {
        view.presentation().blocks.iter().any(|block| {
            block.kind == BlockKind::User && block.message_id.as_ref() == "msg_old"
        })
    })
    .await;
    assert!(
        !view
            .presentation()
            .blocks
            .iter()
            .any(|block| block.text.as_ref() == "new prompt after queue"),
        "older queued work must deliver before the newer queued prompt"
    );
    fixture.deliver_inbox(session, &new_id, "new prompt after queue", 8_001);
    wait_for(|| {
        view.presentation().blocks.iter().any(|block| {
            block.kind == BlockKind::User
                && block.message_id.as_ref() == new_id
                && block.text.as_ref() == "new prompt after queue"
        })
    })
    .await;

    // A stale "busy" UI should not let an idle session steer ahead of parked
    // queued items either.
    let before = fixture.inbox_requests();
    fixture.enqueue_inbox(session, "msg_parked", "parked queued prompt", "queue");
    wait_for(|| fixture.inbox_requests() > before).await;
    fixture.engine.prompt_with_behavior(
        session,
        "send while idle",
        Vec::new(),
        Some(vela_engine::message_queue::FollowUpBehavior::Steer),
    );
    wait_for(|| fixture.prompts.lock().unwrap().len() == 2).await;
    assert_eq!(
        fixture.prompts.lock().unwrap()[1]["delivery"], "queue",
        "an idle steer request must queue behind parked pending work"
    );

    // During a live turn, explicit Steer remains real steering.
    fixture.send("session.execution.started", json!({"sessionID": session}));
    wait_for(|| view.phase().is_active()).await;
    fixture.engine.prompt_with_behavior(
        session,
        "steer the live turn",
        Vec::new(),
        Some(vela_engine::message_queue::FollowUpBehavior::Steer),
    );
    wait_for(|| fixture.prompts.lock().unwrap().len() == 3).await;
    assert_eq!(
        fixture.prompts.lock().unwrap()[2]["delivery"], "steer",
        "explicit steering during a live turn keeps steering semantics"
    );

    fixture.engine.shutdown_and_wait().await;
}
