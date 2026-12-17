use super::*;
use serde_json::json;
use std::time::Instant;

use super::transcript_fixture as fixture;

#[gpui::test]
#[ignore = "release stress measurement; run with --release --ignored --nocapture"]
fn streamed_transcript_release_stress(cx: &mut gpui::TestAppContext) {
    const HISTORY: usize = 1_600;
    const BURSTS: usize = 40;
    const DELTAS: usize = 10;
    const DELTA: &str = " a **streamed** word";
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let count = std::env::var("VELA_STRESS_PANELS").ok()
        .map(|count| count.parse::<usize>().expect("numeric panel count")).unwrap_or(1);
    assert!(matches!(count, 1 | 8));
    let ids = (0..count).map(|index| format!("ses_stress_{index}")).collect::<Vec<_>>();
    let fixture = runtime.block_on(fixture::Fixture::stress(ids.clone(), HISTORY));
    let app_ids = ids.clone();
    let engine = fixture.engine.clone();
    let (app, cx) = cx.add_window_view(move |_, cx| {
        let settings = engine.settings();
        let mut app = VelaApp::new(engine, settings, None, Default::default(), cx);
        app.bootstrapped = true;
        app.loading = false;
        app.workspace_closed = false;
        app.agent_mode = count > 1;
        for id in &app_ids {
            app.panels.open(crate::panels::PanelState::new(id, id)).unwrap();
            app.ensure_panel_input(id, cx);
        }
        app.panels.activate(&app_ids[0]);
        app.active_id = Some(app_ids[0].clone());
        app.refresh_active();
        app.refresh_panel_snapshots();
        app
    });
    let dimensions = size(px(1680.), px(1050.));
    cx.simulate_resize(dimensions);
    let draw = |cx: &mut gpui::VisualTestContext| {
        cx.draw(point(px(0.), px(0.)), dimensions, |_, _| app.clone().into_any_element());
    };
    for _ in 0..3 {
        cx.run_until_parked();
        draw(cx);
    }
    assert!(app.read_with(cx, |app, _| ids.iter().all(|id| app.list_for(id)
        .is_some_and(|list| list.viewport_bounds().size.height > px(0.)))));
    cx.update(|window, cx| app.update(cx, |app, cx| window.focus(&app.composer_focus, cx)));
    for id in &ids {
        fixture.send("session.step.started", json!({"sessionID":id,"assistantMessageID":"stress-live"}));
    }
    let views = ids.iter().map(|id| fixture.engine.view(id).unwrap()).collect::<Vec<_>>();
    let has_source = |len: usize| views.iter().all(|view| {
        view.presentation().blocks.iter().any(|block| block.part_id.as_ref() == "stress-line"
            && block.text.len() == len)
    });
    let mut publication = Vec::new();
    let mut ui_pump = Vec::new();
    let mut draw_samples = Vec::new();
    let mut end_to_draw = Vec::new();
    let mut input = Vec::new();
    for burst in 1..=BURSTS {
        let started = Instant::now();
        for id in &ids {
            for _ in 0..DELTAS {
                fixture.send("session.text.delta", json!({"sessionID":id,
                    "assistantMessageID":"stress-live","partID":"stress-line","ordinal":0,"delta":DELTA}));
            }
        }
        // The first Markdown segment discards initial leading whitespace.
        runtime.block_on(fixture::wait_for(|| {
            has_source(burst * DELTAS * DELTA.len()) || has_source(burst * DELTAS * DELTA.len() - 1)
        }));
        publication.push(started.elapsed());
        let pump_start = Instant::now();
        cx.run_until_parked();
        ui_pump.push(pump_start.elapsed());
        let draw_start = Instant::now();
        draw(cx);
        draw_samples.push(draw_start.elapsed());
        end_to_draw.push(started.elapsed());
        let input_start = Instant::now();
        cx.simulate_keystrokes("x");
        draw(cx);
        input.push(input_start.elapsed());
        assert_eq!(app.read_with(cx, |app, _| app.composer.len()), burst);
        // Ten deltas each 100ms per session when the renderer keeps pace.
        std::thread::sleep(std::time::Duration::from_millis(100).saturating_sub(started.elapsed()));
    }
    for view in &views {
        view.with_transcript(|source| {
            let message = source.message("stress-live").unwrap();
            assert_eq!(message.part("stress-line").unwrap().kind.text(), DELTA.repeat(BURSTS * DELTAS));
        });
    }
    let text = format!("{}\n\n```text\n{}```\n\n| Field | Value |\n| --- | --- |\n{}",
        "a long paragraph ".repeat(4_096), "long fenced output\n".repeat(8_192),
        "| fixture | wide table cell data |\n".repeat(512));
    let output = "0123456789abcdef".repeat(65_536);
    let edge_started = Instant::now();
    for id in &ids {
        fixture.send("session.text.ended", json!({"sessionID":id,"assistantMessageID":"stress-live",
            "partID":"stress-line","ordinal":0,"text":text}));
        fixture.send("session.tool.input.started", json!({"sessionID":id,"assistantMessageID":"stress-live",
            "id":"stress-output","name":"bash"}));
        fixture.send("session.tool.success", json!({"sessionID":id,"assistantMessageID":"stress-live",
            "id":"stress-output","content":[{"type":"text","text":output}]}));
        fixture.send("session.execution.succeeded", json!({"sessionID":id}));
    }
    runtime.block_on(fixture::wait_for(|| views.iter().all(|view| {
        let snapshot = view.presentation();
        !snapshot.phase.is_active() && snapshot.blocks.iter().any(|block| block.output.len() == output.len())
    })));
    let edge_publication = edge_started.elapsed();
    cx.run_until_parked();
    draw(cx);
    let edge_drawn = edge_started.elapsed();
    let scale = cx.update(|window, _| window.scale_factor());
    let report = |label: &str, mut samples: Vec<Duration>| {
        samples.sort_unstable();
        let percentile = |fraction: f64| samples[((samples.len() - 1) as f64 * fraction).round() as usize]
            .as_secs_f64() * 1_000.;
        eprintln!("{label}: p50={:.3} ms p95={:.3} ms max={:.3} ms",
            percentile(0.50), percentile(0.95), percentile(1.0));
    };
    eprintln!("panels={count}, history={HISTORY}/panel, 1680x1050 at {scale}x, {BURSTS} x {DELTAS} deltas/panel");
    report("SSE + publication", publication);
    report("GPUI scheduler/update drain", ui_pump);
    report("GPUI layout + record draw", draw_samples);
    report("SSE + publication + GPUI draw", end_to_draw);
    report("synthetic composer input + draw", input);
    eprintln!("long Markdown + 1 MiB tool per panel: publication={edge_publication:?}, through draw={edge_drawn:?}");
    runtime.block_on(fixture.engine.shutdown_and_wait());
}

#[gpui::test]
fn delayed_image_height_change_keeps_the_reading_anchor(cx: &mut gpui::TestAppContext) {
    const SESSION: &str = "ses_stream";
    const FIRST: &str = "conversation-row:ses_stream:text:first-prose#0";
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let fixture = runtime.block_on(fixture::Fixture::start());
    let engine = fixture.engine.clone();
    let (app, cx) = cx.add_window_view(move |_, cx| {
        let settings = engine.settings();
        let mut app = VelaApp::new(engine, settings, None, Default::default(), cx);
        app.bootstrapped = true;
        app.loading = false;
        app.active_id = Some(SESSION.into());
        app.panels.open(crate::panels::PanelState::new(SESSION, SESSION)).unwrap();
        app.stick = false;
        app.refresh_active();
        app.refresh_panel_snapshots();
        app
    });
    let viewport = size(px(1400.), px(1160.));
    cx.simulate_resize(viewport);
    let draw = |cx: &mut gpui::VisualTestContext| {
        cx.draw(point(px(0.), px(0.)), viewport, |_, _| app.clone().into_any_element());
    };
    let step = |cx: &mut gpui::VisualTestContext, kind: &str, fields: serde_json::Value| {
        let view = fixture.engine.view(SESSION).unwrap();
        let rev = view.presentation().revision;
        let mut data = fields.as_object().unwrap().clone();
        data.insert("sessionID".into(), json!(SESSION));
        data.insert("assistantMessageID".into(), json!("layout-turn"));
        runtime.block_on(async {
            fixture.send(kind, data.into());
            fixture::wait_for(|| view.presentation().revision > rev).await;
        });
        cx.run_until_parked();
        draw(cx);
    };
    let prompt = (0..7)
        .map(|line| format!("Fixture requirement {}: hold the reading anchor.", line + 1))
        .collect::<Vec<_>>()
        .join("\n\n");
    runtime.block_on(async {
        fixture.user_arrived(SESSION, "anchor-prompt", &prompt, crate::browser_downloads::now_ms());
        fixture::wait_for(|| fixture.engine.view(SESSION).unwrap().presentation().blocks
            .iter().any(|block| block.message_id.as_ref() == "anchor-prompt")).await;
    });
    draw(cx);
    step(cx, "session.step.started", json!({}));
    step(cx, "session.text.delta", json!({
        "partID":"first-prose","ordinal":0,"delta":"I will show the illustration."
    }));
    let first = cx.debug_bounds(FIRST).expect("the opening prose is painted");
    let image = "data:image/svg+xml,%3Csvg%20xmlns=%22http://www.w3.org/2000/svg%22%20width=%22320%22%20height=%22180%22%3E%3Crect%20width=%22320%22%20height=%22180%22%20fill=%22%23c33%22/%3E%3C/svg%3E";
    runtime.block_on(async {
        fixture.send("message.updated", json!({
            "sessionID":SESSION,"id":"illustration","type":"assistant","finish":"stop",
            "time":{"created":3,"completed":4},
            "content":[{"id":"image-prose","type":"text","text":format!("![Fixture image]({image})")}]
        }));
        fixture::wait_for(|| fixture.engine.view(SESSION).unwrap().presentation().blocks
            .iter().any(|block| block.part_id.as_ref() == "image-prose")).await;
    });
    app.update(cx, |app, _| app.refresh_active());
    draw(cx);
    let selector = "conversation-row:ses_stream:text:image-prose#0";
    let unresolved = cx.debug_bounds(selector).expect("the image row is realized");
    for _ in 0..4 {
        cx.run_until_parked();
        draw(cx);
    }
    let resolved = cx.debug_bounds(selector).expect("the image row is still realized");
    assert!(
        resolved.size.height > unresolved.size.height + px(50.),
        "the delayed image must really change the row height: {unresolved:?} -> {resolved:?}"
    );
    let scale = cx.update(|window, _| window.scale_factor());
    let drift = f32::from(cx.debug_bounds(FIRST).unwrap().top() - first.top()).abs() * scale;
    assert!(
        drift <= 1.,
        "a delayed image displaced the reading anchor by {drift} physical pixels"
    );
}

#[gpui::test]
fn live_overflow_does_not_move_transcript_or_composer_sideways(cx: &mut gpui::TestAppContext) {
    const SESSION: &str = "ses_stream";
    const PROSE: &str = "label:steady-prose#0:0";
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let fixture = runtime.block_on(fixture::Fixture::start());
    let engine = fixture.engine.clone();
    let (app, cx) = cx.add_window_view(move |_, cx| {
        let settings = engine.settings();
        let mut app = VelaApp::new(engine, settings, None, Default::default(), cx);
        app.bootstrapped = true;
        app.loading = false;
        app.active_id = Some(SESSION.into());
        app.panels.open(crate::panels::PanelState::new(SESSION, SESSION)).unwrap();
        app.stick = false;
        app.refresh_active();
        app
    });
    let dimensions = size(px(1200.), px(480.));
    cx.simulate_resize(dimensions);
    let draw = |cx: &mut gpui::VisualTestContext| {
        for _ in 0..3 {
            cx.run_until_parked();
            cx.draw(point(px(0.), px(0.)), dimensions, |_, _| app.clone().into_any_element());
        }
    };
    let send = |kind, fields| {
        let view = fixture.engine.view(SESSION).unwrap();
        let revision = view.presentation().revision;
        let mut data: serde_json::Map<String, serde_json::Value> = fields;
        data.insert("sessionID".into(), json!(SESSION));
        data.insert("assistantMessageID".into(), json!("width-turn"));
        runtime.block_on(async {
            fixture.send(kind, data.into());
            fixture::wait_for(|| view.presentation().revision > revision).await;
        });
    };
    let fields = |value: serde_json::Value| value.as_object().unwrap().clone();
    send("session.text.delta", fields(json!({
        "partID":"steady-prose", "ordinal":0, "delta":"Earlier prose stays in place."
    })));
    draw(cx);
    let prose = cx.debug_bounds(PROSE).expect("initial prose");
    let composer = cx.debug_bounds("composer-add").expect("composer");
    let viewport = app.read_with(cx, |app, _| {
        assert_eq!(app.transcript_list.max_offset_for_scrollbar().y, px(0.));
        app.transcript_list.viewport_bounds()
    });
    for _ in 0..3 {
        send("session.text.delta", fields(json!({
            "partID":"variable-prose", "ordinal":1,
            "delta": " This growing response crosses the viewport boundary.".repeat(80)
        })));
        draw(cx);
        app.read_with(cx, |app, _| {
            assert!(app.transcript_list.max_offset_for_scrollbar().y > px(0.));
            let current = app.transcript_list.viewport_bounds();
            assert_eq!((current.left(), current.size.width), (viewport.left(), viewport.size.width));
        });
        let current = cx.debug_bounds(PROSE).expect("prose remains visible");
        assert_eq!((current.left(), current.size.width), (prose.left(), prose.size.width));
        assert_eq!(cx.debug_bounds("composer-add").unwrap().left(), composer.left());
        send("session.text.ended", fields(json!({
            "partID":"variable-prose", "ordinal":1, "text":"Short final text."
        })));
        draw(cx);
        app.read_with(cx, |app, _| {
            assert_eq!(app.transcript_list.max_offset_for_scrollbar().y, px(0.));
            let current = app.transcript_list.viewport_bounds();
            assert_eq!((current.left(), current.size.width), (viewport.left(), viewport.size.width));
        });
        assert_eq!(cx.debug_bounds("composer-add").unwrap().left(), composer.left());
    }
    runtime.block_on(fixture.engine.shutdown_and_wait());
}

#[test]
fn inbox_events_and_run_completion_refresh_the_queue_snapshot() {
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let fixture = runtime.block_on(fixture::Fixture::start_with_workspace());
    // Inbox events tell the engine the runtime queue changed.
    let before = fixture.inbox_requests();
    fixture.send(
        "session.inbox.delivered",
        json!({"sessionID":"ses_noise","inboxID":"inbox-1"}),
    );
    runtime.block_on(fixture::wait_for(|| fixture.inbox_requests() > before));
    // A finished run drains the queue even without a runtime inbox event.
    let before = fixture.inbox_requests();
    fixture.send("session.idle", json!({"sessionID":"ses_noise"}));
    runtime.block_on(fixture::wait_for(|| fixture.inbox_requests() > before));
    runtime.block_on(fixture.engine.shutdown_and_wait());
}

#[gpui::test]
fn queued_follow_up_prompt_stays_out_of_the_transcript(cx: &mut gpui::TestAppContext) {
    const SESSION: &str = "ses_noise";
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let fixture = runtime.block_on(fixture::Fixture::start_with_workspace());
    let engine = fixture.engine.clone();
    let (app, cx) = cx.add_window_view(move |_, cx| {
        let settings = engine.settings();
        let mut app = VelaApp::new(engine, settings, None, Default::default(), cx);
        app.bootstrapped = true;
        app.loading = false;
        app.workspace_closed = false;
        app.sidebar_tab = SidebarTab::Sessions;
        app.active_id = Some(SESSION.into());
        app.panels.open(crate::panels::PanelState::new(SESSION, SESSION)).unwrap();
        app.panels.activate(SESSION);
        app.settings.follow_up_behavior = vela_engine::message_queue::FollowUpBehavior::Queue;
        app.refresh_active();
        app
    });
    let draw = |cx: &mut gpui::VisualTestContext| {
        for _ in 0..3 {
            cx.draw(point(px(0.), px(0.)), size(px(1200.), px(800.)), |_, _| {
                app.clone().into_any_element()
            });
            cx.run_until_parked();
        }
    };
    runtime.block_on(async {
        fixture.send("session.execution.started", json!({"sessionID":SESSION}));
        fixture::wait_for(|| fixture.engine.view(SESSION).unwrap().phase().is_active()).await;
    });
    // Reading history must not hide or prematurely surface a queued prompt.
    app.update(cx, |app, cx| {
        app.stick = false;
        app.transcript_list.scroll_to(gpui::ListOffset::default());
        cx.notify();
    });
    draw(cx);
    let prompt = (0..12).map(|line| format!("queued follow-up line {line}")).collect::<Vec<_>>().join("\n");
    cx.update(|window, cx| app.update(cx, |app, cx| {
        assert!(app.phase.is_active());
        app.composer = prompt.clone();
        app.send(window, cx);
    }));
    runtime.block_on(fixture::wait_for(|| fixture.prompts.lock().unwrap().len() == 1));
    assert_eq!(fixture.prompts.lock().unwrap()[0]["delivery"], "queue");
    let toasts = app.read_with(cx, |app, cx| app.toasts.read(cx).texts());
    assert!(
        toasts.is_empty(),
        "a queued prompt stays in the queue strip without popping up a toast: {toasts:?}"
    );
    cx.run_until_parked();
    app.update(cx, |app, _| app.refresh_active());
    draw(cx);
    let local_prompt_ids = app.read_with(cx, |app, _| {
        app.blocks
            .iter()
            .filter(|block| {
                block.message_id.starts_with("local:") && block.text.as_ref() == prompt
            })
            .map(|block| block.message_id.to_string())
            .collect::<Vec<_>>()
    });
    let rendered_local_rows = local_prompt_ids
        .iter()
        .filter(|message| {
            let bubble_selector: &'static str =
                Box::leak(format!("bubble:user:{message}:text:0#0").into_boxed_str());
            let row_selector: &'static str =
                Box::leak(format!("conversation-row:{SESSION}:user:{message}").into_boxed_str());
            cx.debug_bounds(bubble_selector).is_some()
                || cx.debug_bounds(row_selector).is_some()
        })
        .cloned()
        .collect::<Vec<_>>();
    assert!(
        local_prompt_ids.is_empty() && rendered_local_rows.is_empty(),
        "a queued prompt must not have an optimistic local transcript block or row: blocks={local_prompt_ids:?} rows={rendered_local_rows:?}"
    );
    app.read_with(cx, |app, _| {
        assert!(
            !app.blocks.iter().any(|block| block.text.as_ref() == prompt),
            "a queued prompt must stay out of the transcript until canonical delivery"
        );
    });
    // The queued prompt must remain visible in the queue surface instead.
    let deadline = Instant::now() + std::time::Duration::from_secs(10);
    loop {
        cx.run_until_parked();
        if app.read_with(cx, |app, _| {
            app.inbox.iter().any(|item| item.text == prompt)
        }) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the queued prompt never appeared in the engine inbox snapshot"
        );
        runtime.block_on(async {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        });
    }
    draw(cx);
    let queued_id = app
        .read_with(cx, |app, _| {
            app.inbox
                .iter()
                .find(|item| item.text == prompt)
                .map(|item| item.id.clone())
        })
        .expect("queued prompt is present in the engine inbox snapshot");
    let preview_selector: &'static str =
        Box::leak(format!("queue-preview-{queued_id}").into_boxed_str());
    assert!(
        cx.debug_bounds("queued-message-list").is_some(),
        "the queue strip must be rendered"
    );
    assert!(
        cx.debug_bounds(preview_selector).is_some(),
        "the queued prompt row must be rendered in the queue strip"
    );
    // Canonical runtime delivery (session.inbox.delivered) creates the
    // transcript row and drains the queue strip; the runtime emits no
    // message.updated for this path. Delivery must clear the chip from the
    // lifecycle event even when the follow-up inbox HTTP refresh fails.
    fixture.fail_inbox(true);
    fixture.deliver_inbox(
        SESSION,
        &queued_id,
        &prompt,
        crate::browser_downloads::now_ms() + 1,
    );
    runtime.block_on(fixture::wait_for(|| {
        fixture.engine.view(SESSION).is_some_and(|view| {
            view.presentation().blocks.iter().any(|block| {
                block.message_id.as_ref() == queued_id
                    && block.text.as_ref() == prompt
            })
        })
    }));
    let deadline = Instant::now() + std::time::Duration::from_secs(10);
    loop {
        cx.run_until_parked();
        if app.read_with(cx, |app, _| {
            app.blocks.iter().any(|block| {
                block.message_id.as_ref() == queued_id && block.text.as_ref() == prompt
            }) && !app.inbox.iter().any(|item| item.id == queued_id)
        }) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "queued delivery did not update the transcript and queue strip"
        );
        runtime.block_on(async {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        });
    }
    app.update(cx, |app, _| app.refresh_active());
    draw(cx);
    app.read_with(cx, |app, _| {
        assert!(
            app.blocks.iter().any(|block| {
                block.message_id.as_ref() == queued_id && block.text.as_ref() == prompt
            }),
            "canonical delivery creates the queued prompt's transcript row"
        );
        assert!(
            !app.blocks.iter().any(|block| {
                block.message_id.starts_with("local:") && block.text.as_ref() == prompt
            }),
            "canonical delivery needs no optimistic row to replace for a queued prompt"
        );
    });
    let row_selector: &'static str =
        Box::leak(format!("conversation-row:{SESSION}:user:{queued_id}").into_boxed_str());
    let bubble_selector: &'static str =
        Box::leak(format!("bubble:user:{queued_id}:text:0#0").into_boxed_str());
    let canonical_row = cx
        .debug_bounds(row_selector)
        .or_else(|| cx.debug_bounds(bubble_selector));
    assert!(
        canonical_row.is_some(),
        "the canonical queued prompt row must render after delivery"
    );
    assert!(
        cx.debug_bounds(preview_selector).is_none(),
        "delivered queued prompt must leave the queue strip"
    );
    runtime.block_on(fixture.engine.shutdown_and_wait());
}

#[gpui::test]
fn idle_composer_send_with_pending_queue_joins_behind_existing_messages(cx: &mut gpui::TestAppContext) {
    const SESSION: &str = "ses_noise";
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let fixture = runtime.block_on(fixture::Fixture::start_with_workspace());
    let engine = fixture.engine.clone();
    let (app, cx) = cx.add_window_view(move |_, cx| {
        let settings = engine.settings();
        let mut app = VelaApp::new(engine, settings, None, Default::default(), cx);
        app.bootstrapped = true;
        app.loading = false;
        app.workspace_closed = false;
        app.active_id = Some(SESSION.into());
        app.panels
            .open(crate::panels::PanelState::new(SESSION, SESSION))
            .unwrap();
        app.panels.activate(SESSION);
        app.settings.follow_up_behavior =
            vela_engine::message_queue::FollowUpBehavior::Steer;
        app.inbox = vec![InboxItem {
            id: "msg_already_queued".into(),
            session_id: SESSION.into(),
            text: "older queued prompt".into(),
            delivery: "queue".into(),
            kind: "queued".into(),
            attachment_count: 0,
        }];
        app.refresh_active();
        app
    });
    cx.update(|window, cx| {
        app.update(cx, |app, cx| {
            assert!(!app.phase.is_active(), "the session has no live turn to steer");
            app.composer = "new prompt that must wait its turn".into();
            app.send(window, cx);
        });
    });
    runtime.block_on(fixture::wait_for(|| {
        fixture.prompts.lock().unwrap().len() == 1
    }));
    let sent = fixture.prompts.lock().unwrap()[0].clone();
    assert_eq!(
        sent["text"], "new prompt that must wait its turn"
    );
    assert_eq!(
        sent["delivery"], "queue",
        "sending while queued messages exist must queue behind them, not steer ahead"
    );
    runtime.block_on(fixture::wait_for(|| {
        !fixture
            .engine
            .view(SESSION)
            .unwrap()
            .presentation()
            .blocks
            .iter()
            .any(|block| {
                block.message_id.starts_with("local:")
                    && block.text.as_ref() == "new prompt that must wait its turn"
            })
    }));
    runtime.block_on(fixture.engine.shutdown_and_wait());
}
