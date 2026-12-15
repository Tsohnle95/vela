//! Native opt-in benchmark. The engine and OpenCode wire fixture are disposable.
#[path = "../../vela-engine/tests/support/streaming_publication.rs"]
#[allow(dead_code)]
mod fixture;

use serde_json::json;
use std::{sync::{Arc, Mutex}, time::{Duration, Instant}};
use vela_ui::{LiveProbe, run_native_transcript_bench};

#[derive(Clone, Copy)]
enum Payload {
    Ordinary,
    Paragraph,
    Fence,
    Table,
    Tool,
    Combined,
    Garden,
    Layout,
    Cadence,
}

impl Payload {
    fn parse(value: &str) -> Self {
        match value {
            "ordinary" => Self::Ordinary,
            "paragraph" => Self::Paragraph,
            "fence" => Self::Fence,
            "table" => Self::Table,
            "tool" => Self::Tool,
            "garden" => Self::Garden,
            "layout" => Self::Layout,
            "cadence" => Self::Cadence,
            "combined" => Self::Combined,
            _ => panic!("use ordinary, paragraph, fence, table, tool, combined, garden, layout, or cadence"),
        }
    }

    fn source(self) -> String {
        let paragraph = || "a long paragraph ".repeat(4_096);
        let fence = || format!("```text\n{}```", "long fenced output\n".repeat(8_192));
        let table = || format!("| Field | Value |\n| --- | --- |\n{}",
            "| fixture | wide table cell data |\n".repeat(512));
        match self {
            Self::Ordinary | Self::Tool => "The streamed answer has finished.".into(),
            Self::Paragraph => paragraph(),
            Self::Fence => fence(),
            Self::Table => table(),
            Self::Garden | Self::Layout | Self::Cadence => unreachable!("timed sequence"),
            Self::Combined => [paragraph(), fence(), table()].join("\n\n"),
        }
    }
}

fn main() {
    let mut args = std::env::args().skip(1);
    let count: usize = args.next().unwrap_or_else(|| "1".into()).parse().unwrap();
    assert!(matches!(count, 1 | 8), "use one or eight panels");
    let mode = args.next().unwrap_or_else(|| "combined".into());
    let payload = Payload::parse(&mode);
    let streaming_count = args.next().map_or(count, |value| value.parse().unwrap());
    assert!((1..=count).contains(&streaming_count), "streaming panels must fit in the window");
    eprintln!("workload: {mode}, {streaming_count}/{count} panels streaming");
    let timed = matches!(payload, Payload::Garden | Payload::Layout | Payload::Cadence);
    let ids = if timed {
        vec![String::from("ses_stream")]
    } else {
        (0..count).map(|index| format!("ses_stress_{index}")).collect()
    };
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().worker_threads(2).build().unwrap();
    if timed { assert_eq!(count, 1); }
    let history = if timed { 0 } else { 1_600 };
    let fixture = Arc::new(runtime.block_on(fixture::Fixture::stress(ids.clone(), history)));
    let probes = Arc::new(Mutex::new(Vec::new()));
    let (start, started) = tokio::sync::oneshot::channel();
    let (finished, done) = tokio::sync::oneshot::channel();
    let sender = fixture.clone();
    let marks = probes.clone();
    let sessions = ids[..streaming_count].to_vec();
    let visual_check = std::env::var_os("VELA_TRANSCRIPT_VISUAL_CHECK").is_some();
    let producer = runtime.spawn(async move {
        const DELTA: &str = "a **streamed** word ";
        started.await.unwrap();
        if timed {
            if matches!(payload, Payload::Cadence) {
                cadence_turn(&sender, &sessions[0]).await;
            } else if matches!(payload, Payload::Layout) {
                layout_turn(&sender, &sessions[0]).await;
            } else {
                garden_turn(&sender, &sessions[0]).await;
            }
            finished.send(()).ok();
            return;
        }
        for id in &sessions {
            if visual_check {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as i64;
                sender.user_arrived(id, "visual-check", "Show the changes and run the workspace checks.", now);
            }
            sender.send("session.step.started", json!({"sessionID":id,"assistantMessageID":"stress-live"}));
        }
        let mut pace = tokio::time::interval(Duration::from_millis(100));
        for burst in 1..=40 {
            pace.tick().await;
            marks.lock().unwrap().push(LiveProbe {
                started: Instant::now(), source_bytes: burst * 10 * DELTA.len() - 1, tool_bytes: 0,
            });
            for id in &sessions {
                for _ in 0..10 {
                    sender.send("session.text.delta", json!({"sessionID":id,"assistantMessageID":"stress-live",
                        "partID":"stress-line","ordinal":0,"delta":DELTA}));
                }
            }
        }
        pace.tick().await;
        let text = payload.source();
        let output = if matches!(payload, Payload::Combined | Payload::Tool) {
            "0123456789abcdef".repeat(65_536)
        } else {
            "Done".into()
        };
        marks.lock().unwrap().push(LiveProbe {
            started: Instant::now(), source_bytes: 0, tool_bytes: output.len(),
        });
        for id in &sessions {
            sender.send("session.text.ended", json!({"sessionID":id,"assistantMessageID":"stress-live",
                "partID":"stress-line","ordinal":0,"text":text}));
            sender.send("session.tool.input.started", json!({"sessionID":id,"assistantMessageID":"stress-live",
                "id":"stress-output","name":"bash"}));
            sender.send("session.tool.success", json!({"sessionID":id,"assistantMessageID":"stress-live",
                "id":"stress-output","content":[{"type":"text","text":output}]}));
            sender.send("session.execution.succeeded", json!({"sessionID":id}));
        }
        fixture::wait_for(|| sessions.iter().all(|id| {
            let snapshot = sender.engine.view(id).unwrap().presentation();
            !snapshot.phase.is_active() && snapshot.blocks.iter().any(|block| block.output.len() == output.len())
        })).await;
        finished.send(()).ok();
    });
    run_native_transcript_bench(
        fixture.engine.clone(), ids, streaming_count, probes, start, done,
        matches!(payload, Payload::Tool),
    );
    runtime.block_on(async {
        producer.await.unwrap();
        fixture.engine.shutdown_and_wait().await;
    });
}

/// Exercise the same streamed Markdown in a side panel and in Agent Mode.
async fn layout_turn(fixture: &fixture::Fixture, session: &str) {
    let send = |kind: &str, message: &str, mut data: serde_json::Value| {
        data["assistantMessageID"] = json!(message);
        data["sessionID"] = json!(session);
        fixture.send(kind, data);
    };
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap();
    fixture.user_arrived(session, "request", "Check the latency threshold and run the tests.", now.as_millis() as i64);
    send("session.step.started", "check", json!({}));
    send("session.text.ended", "check", json!({"ordinal":0,"text":"I’ll check the rule and run the regression test."}));
    send("session.tool.input.started", "check", json!({"id":"test","name":"bash"}));
    send("session.tool.called", "check", json!({"id":"test","input":{"command":"npm test -- src/telemetry.test.ts"}}));
    tokio::time::sleep(Duration::from_millis(800)).await;
    send("session.tool.success", "check", json!({"id":"test","content":[{"type":"text","text":"3 tests passed"}]}));
    send("session.step.ended", "check", json!({"finish":"tool-calls"}));
    send("session.step.started", "final", json!({}));
    let answer = concat!(
        "## Latency checks\n\n**Three tests passed.** The threshold now follows the live average.\n\n",
        "- Updated `src/telemetry.test.ts` to check the boundary.\n",
        "- Ran `npm_config_cache=/tmp/fixture-cache npx vitest run` locally.\n\n",
        "### Results\n\n| Signal | Status |\n| --- | --- |\n| 100 ms | Healthy |\n| 110 ms | Degraded |\n\n",
        "> A signal above the average is flagged.\n\n",
        "```js\nconst degraded = latency > average;\n```\n\n",
        "1. Keep the existing fallback.\n2. Check the next reading."
    );
    let mut remaining = answer.chars();
    while !remaining.as_str().is_empty() {
        let delta: String = remaining.by_ref().take(13).collect();
        send("session.text.delta", "final", json!({"ordinal":0,"delta":delta}));
        tokio::time::sleep(Duration::from_millis(90)).await;
    }
    send("session.text.ended", "final", json!({"ordinal":0,"text":answer}));
    send("session.step.ended", "final", json!({"finish":"stop"}));
    tokio::time::sleep(Duration::from_secs(3)).await;
}

/// Synthetic checkpoints matching the commentary, calls and final table in the reference recording.
async fn garden_turn(fixture: &fixture::Fixture, session: &str) {
    let send = |kind: &str, message: &str, mut data: serde_json::Value| {
        data["assistantMessageID"] = json!(message);
        data["sessionID"] = json!(session);
        fixture.send(kind, data);
    };
    let pause = || tokio::time::sleep(Duration::from_secs(2));
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as i64;
    fixture.user_arrived(session, "request", "Check the garden notes and summarize the results.", now);
    for (message, prose, call) in [
        ("inventory", "I’ll count the herbs and check their names.", "list"),
        ("search", "Three herbs. I’ll check for basil and rosemary.", "search"),
    ] {
        send("session.step.started", message, json!({}));
        send("session.text.ended", message, json!({"ordinal":0,"text":prose}));
        send("session.tool.input.started", message, json!({"id":call,"name":"read"}));
        send("session.tool.called", message, json!({"id":call,"input":{"filePath":"garden.md"}}));
        pause().await;
        send("session.tool.success", message, json!({"id":call,"content":[{"type":"text","text":"Basil, mint, thyme"}]}));
        send("session.step.ended", message, json!({"finish":"tool-calls"}));
        pause().await;
    }
    fixture.forms.lock().unwrap().push(json!({"id":"garden-question","title":"Garden question",
        "fields":[{"key":"source","type":"string","title":"Which notes should I use?","required":true,
            "options":[{"value":"today","label":"Use today's garden notes"},{"value":"all","label":"Use all notes"}]},
            {"key":"details","type":"string","title":"Additional instructions","required":false}]}));
    fixture.engine.refresh_forms(session);
    fixture::wait_for(|| !fixture.engine.forms(session).is_empty()).await;
    pause().await;
    fixture.forms.lock().unwrap().clear();
    fixture.engine.refresh_forms(session);
    fixture::wait_for(|| fixture.engine.forms(session).is_empty()).await;
    send("session.step.started", "final", json!({}));
    send("session.reasoning.started", "final", json!({"ordinal":0}));
    pause().await;
    send("session.reasoning.ended", "final", json!({"ordinal":0,"text":"Checked the inventory."}));
    let chunks = [
        "## Garden check complete\n\n", "| Herb | Next step |\n| --- | --- |\n",
        "| Basil | Harvest |\n", "| Mint | Water |\n", "| Thyme | Move into the sun |\n",
        "\n- Basil matched on line two.\n", "- Rosemary was absent.\n",
    ];
    for chunk in chunks {
        send("session.text.delta", "final", json!({"ordinal":0,"delta":chunk}));
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    send("session.text.ended", "final", json!({"ordinal":0,"text":chunks.concat()}));
    send("session.step.ended", "final", json!({"finish":"stop"}));
    pause().await;
}

/// Synthetic SSE replay of the desktop clip. Commands are display data only.
async fn cadence_turn(fixture: &fixture::Fixture, session: &str) {
    let send = |kind: &str, message: &str, mut data: serde_json::Value| {
        data["assistantMessageID"] = json!(message);
        data["sessionID"] = json!(session);
        fixture.send(kind, data);
    };
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap();
    fixture.user_arrived(session, "request", "Review the compact layout and check the fix.", now.as_millis() as i64);
    let pause = |ms| tokio::time::sleep(Duration::from_millis(ms));
    send("session.step.started", "review", json!({}));
    let spans = [
        "The first visual ", "pass caught a ", "real problem in ", "the compact layouts. ",
        "The message field ", "could push the send button past the edge ",
        "of its panel. ", "I’ll fix that ", "and check all 20 ", "again at several ", "window sizes.",
    ];
    for span in spans {
        send("session.text.delta", "review", json!({"ordinal":0,"delta":span}));
        pause(145).await;
    }
    send("session.text.ended", "review", json!({"ordinal":0,"text":spans.concat()}));
    for (id, name, input) in [
        ("search", "grep", json!({"pattern":"layout","path":"src"})),
        ("file", "read", json!({"filePath":"designs.js"})),
    ] {
        send("session.tool.input.started", "review", json!({"id":id,"name":name}));
        send("session.tool.called", "review", json!({"id":id,"input":input}));
        pause(400).await;
        send("session.tool.success", "review", json!({"id":id,"content":[]}));
    }
    send("session.step.ended", "review", json!({"finish":"tool-calls"}));
    send("session.step.started", "check", json!({}));
    send("session.reasoning.started", "check", json!({"ordinal":0}));
    pause(2400).await;
    send("session.reasoning.ended", "check", json!({"ordinal":0,"text":"Checked the layout."}));
    send("session.tool.input.started", "check", json!({"id":"test","name":"bash"}));
    send("session.tool.called", "check", json!({"id":"test","input":{"command":"node check-layout.js"}}));
    pause(2000).await;
    send("session.tool.success", "check", json!({"id":"test","content":[]}));
    send("session.step.ended", "check", json!({"finish":"tool-calls"}));
    pause(1200).await;
    send("session.step.started", "final", json!({}));
    send("session.text.delta", "final", json!({"ordinal":0,"delta":"The send button fits at every tested width."}));
    pause(500).await;
    send("session.step.ended", "final", json!({"finish":"stop"}));
    pause(1300).await;
}
