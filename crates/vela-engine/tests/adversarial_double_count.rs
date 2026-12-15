//! Adversarial probes for the Vela-scoped token ledger.
//!
//! Each test tries to make one runtime message contribute tokens twice (or to
//! make a durable row vanish between writes). The ledger is public API, so the
//! live/reconcile/restart observations can be reproduced without a live
//! OpenCode runtime by driving the same `record*` entry points the engine uses:
//!
//! * live `message.updated`  -> `record_windowed` / `record_in_bounds`
//! * close-time reconcile    -> `record_in_bounds` over the closed bounds
//! * restart                 -> `UsageLedger::load` of the on-disk JSONL
//!
//! The last test drives a real `Engine` against a seeded profile to cover the
//! restart/reap path (`Engine::spawn`), which needs no runtime connection.

use std::io::Write;
use std::sync::{Arc, Mutex};

use vela_core::session::SessionUsage;
use vela_engine::usage_ledger::{LEDGER_FILE, USAGE_DIR, WINDOWS_FILE};
use vela_engine::{Engine, EngineConfig, UsageLedger, UsageRow, UsageSnapshot};

fn row(session: &str, message: &str, created_at_ms: i64) -> UsageRow {
    UsageRow {
        session_id: session.to_string(),
        parent_session_id: None,
        message_id: message.to_string(),
        provider: "anthropic".to_string(),
        model: "claude".to_string(),
        agent: "build".to_string(),
        created_at_ms,
        recorded_at_ms: created_at_ms + 5,
        input: 100,
        output: 20,
        reasoning: 10,
        cache_read: 900,
        cache_write: 50,
        cost: Some(0.01),
        finish: Some("stop".to_string()),
    }
}

fn reobserved(mut row: UsageRow, recorded_at_ms: i64) -> UsageRow {
    // Same message, later observation: the engine stamps `recorded_at_ms` with
    // the current time on every observation, so this is what a replay looks
    // like to `UsageLedger::record`.
    row.recorded_at_ms = recorded_at_ms;
    row
}

fn ledger_lines(directory: &std::path::Path) -> Vec<String> {
    std::fs::read_to_string(directory.join(USAGE_DIR).join(LEDGER_FILE))
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect()
}

/// Attack 1 + 2 + 8 (ledger model): the same message seen live three times and
/// then again three times by close-time reconcile is one row.
#[test]
fn live_replay_and_reconcile_count_once() {
    let directory = tempfile::tempdir().unwrap();
    let mut ledger = UsageLedger::load(Some(directory.path()));
    let window = ledger.open_window("ses_a", None, 1_000);

    // Live `message.updated` x3 (SSE duplicate / reconnect replay).
    assert!(ledger.record_windowed(reobserved(row("ses_a", "msg_1", 1_500), 2_000), &window));
    for tick in 1..3 {
        assert!(!ledger.record_windowed(reobserved(row("ses_a", "msg_1", 1_500), 2_000 + tick), &window));
    }
    // Duplicate SSE must not be new spend.
    assert_eq!(ledger.rows().len(), 1);
    assert_eq!(ledger.totals().total, 1_080);

    // Close-time reconcile re-reads the same message from history x3.
    let closed = ledger.close_window("ses_a", 3_000).unwrap();
    for tick in 0..3 {
        assert!(!ledger.record_in_bounds(
            reobserved(row("ses_a", "msg_1", 1_500), 4_000 + tick),
            closed.opened_at_ms,
            closed.closed_at_ms.unwrap(),
        ));
    }
    assert_eq!(ledger.rows().len(), 1);
    assert_eq!(ledger.totals().messages, 1);
    assert_eq!(ledger.totals().total, 1_080);
    assert_eq!(ledger.totals().prompt, 1_050);

    // Unchanged re-observations append nothing: the log holds exactly one line
    // and reload folds the same row with the last value.
    assert_eq!(ledger_lines(directory.path()).len(), 1);
    let reloaded = UsageLedger::load(Some(directory.path()));
    assert_eq!(reloaded.rows().len(), 1);
    assert_eq!(reloaded.totals(), ledger.totals());
}

/// Attack 6: partial usage observed live, final usage observed by reconcile.
/// One row, final value, both in memory and after a reload.
#[test]
fn rewrite_partial_to_final_keeps_one_row() {
    let directory = tempfile::tempdir().unwrap();
    let mut ledger = UsageLedger::load(Some(directory.path()));
    let window = ledger.open_window("ses_a", None, 1_000);

    let mut partial = row("ses_a", "msg_1", 1_500);
    partial.input = 0;
    partial.output = 5;
    partial.cache_read = 0;
    partial.cache_write = 0;
    partial.cost = Some(0.0);
    partial.finish = None;
    assert!(ledger.record_windowed(partial, &window));
    // 0 input + 5 output + 10 reasoning: the partial row is genuinely partial.
    assert_eq!(ledger.totals().total, 15);

    assert!(!ledger.record_windowed(row("ses_a", "msg_1", 1_500), &window));
    assert_eq!(ledger.rows().len(), 1);
    assert_eq!(ledger.totals().total, 1_080);
    assert_eq!(ledger.totals().cost, 0.01);

    let reloaded = UsageLedger::load(Some(directory.path()));
    assert_eq!(reloaded.rows().len(), 1, "rewrite duplicated the row");
    assert_eq!(reloaded.totals().total, 1_080, "load did not take the last line");
    assert_eq!(reloaded.rows()[0].finish.as_deref(), Some("stop"));
}

/// Attack 7: a torn final line must be ignored, and the row must still be
/// recordable afterwards without duplicating or corrupting the ledger.
///
/// Guarantee: load drops the torn fragment before any append, so the next row
/// starts on a clean line and survives a reload.
#[test]
fn torn_tail_is_repaired_before_append() {
    let directory = tempfile::tempdir().unwrap();
    let usage = directory.path().join(USAGE_DIR);
    std::fs::create_dir_all(&usage).unwrap();
    let first = serde_json::to_string(&row("ses_a", "msg_1", 1_500)).unwrap();
    let second = serde_json::to_string(&row("ses_a", "msg_2", 1_600)).unwrap();
    // A crash mid-append: no trailing newline and a truncated record.
    std::fs::write(
        usage.join(LEDGER_FILE),
        format!("{first}\n{second}\n{{\"session_id\":\"ses_a\",\"mess"),
    )
    .unwrap();

    let mut ledger = UsageLedger::load(Some(directory.path()));
    assert_eq!(ledger.rows().len(), 2);
    assert!(!ledger.warnings().is_empty());

    // Record a brand-new message after the torn tail.
    let window = ledger.open_window("ses_a", None, 1_000);
    assert!(ledger.record_windowed(row("ses_a", "msg_3", 1_700), &window));
    assert_eq!(ledger.rows().len(), 3);
    assert_eq!(ledger.totals().total, 3 * 1_080);

    let reloaded = UsageLedger::load(Some(directory.path()));
    assert_eq!(
        reloaded.rows().len(),
        3,
        "new row appended after a torn tail was lost; lines: {:?}",
        ledger_lines(directory.path())
    );
    assert_eq!(reloaded.totals().total, 3 * 1_080);
}

/// Attack 8: concurrent observers of one key cannot append two live rows.
#[test]
fn concurrent_record_of_one_key_stays_one_row() {
    let directory = tempfile::tempdir().unwrap();
    let ledger = Arc::new(Mutex::new(UsageLedger::load(Some(directory.path()))));
    let window = ledger.lock().unwrap().open_window("ses_a", None, 1_000);
    let mut handles = Vec::new();
    for tick in 0..8i64 {
        let ledger = ledger.clone();
        let window = window.clone();
        handles.push(std::thread::spawn(move || {
            let mut item = row("ses_a", "msg_1", 1_500);
            item.output = 20 + tick as u64;
            let mut guard = ledger.lock().unwrap();
            guard.record_windowed(reobserved(item, 2_000 + tick), &window)
        }));
    }
    let created = handles.into_iter().map(|handle| handle.join().unwrap()).filter(|new| *new).count();
    assert_eq!(created, 1, "two threads both claimed to create the row");
    {
        let guard = ledger.lock().unwrap();
        assert_eq!(guard.rows().len(), 1);
    }
    let reloaded = UsageLedger::load(Some(directory.path()));
    assert_eq!(reloaded.rows().len(), 1, "racing appends produced two rows");
    // Whichever observation won, the log's last line is the in-memory row.
    let last = ledger_lines(directory.path()).pop().unwrap();
    let on_disk: UsageRow = serde_json::from_str(&last).unwrap();
    assert_eq!(on_disk, reloaded.rows()[0]);
}

fn snapshot(session: &str, received_at_ms: i64, cost: f64) -> UsageSnapshot {
    UsageSnapshot {
        session_id: session.to_string(),
        received_at_ms,
        usage: SessionUsage {
            cost,
            input_tokens: 7_000,
            output_tokens: 1_500,
            reasoning_tokens: 0,
            cache_read_tokens: 500,
            cache_write_tokens: 0,
        },
    }
}

/// Attack 4 + 5: a window left open by a crash is reaped, never reconciled, so
/// relaunching cannot re-record the messages it already holds.
#[tokio::test]
async fn restart_mid_window_reaps_without_duplicating_rows() {
    let temp = tempfile::tempdir().unwrap();
    let usage = temp.path().join(USAGE_DIR);
    std::fs::create_dir_all(&usage).unwrap();

    // Ledger as a crash leaves it: msg_1 recorded then rewritten with a larger
    // input, msg_2 recorded, and a window still open for the session.
    let mut file = std::fs::File::create(usage.join(LEDGER_FILE)).unwrap();
    writeln!(file, "{}", serde_json::to_string(&row("ses_a", "msg_1", 1_500)).unwrap()).unwrap();
    let mut rewrite = row("ses_a", "msg_1", 1_500);
    rewrite.input = 400;
    rewrite.recorded_at_ms = 2_600;
    writeln!(file, "{}", serde_json::to_string(&rewrite).unwrap()).unwrap();
    writeln!(file, "{}", serde_json::to_string(&row("ses_a", "msg_2", 1_600)).unwrap()).unwrap();
    drop(file);
    std::fs::write(
        usage.join(WINDOWS_FILE),
        serde_json::to_vec(&serde_json::json!({
            "windows": [{
                "session_id": "ses_a",
                "parent_session_id": null,
                "opened_at_ms": 1_000,
                "closed_at_ms": null,
                "recovered": false
            }],
            "driven": ["ses_a"],
            "baselines": [{
                "session_id": "ses_a",
                "received_at_ms": 1_000,
                "cost": 0.40,
                "input_tokens": 5_000,
                "output_tokens": 1_000
            }]
        }))
        .unwrap(),
    )
    .unwrap();
    let mut file = std::fs::File::create(usage.join("snapshots.jsonl")).unwrap();
    writeln!(file, "{}", serde_json::to_string(&snapshot("ses_a", 2_000, 0.50)).unwrap()).unwrap();
    drop(file);

    let engine = Engine::spawn(
        EngineConfig {
            data_dir: Some(temp.path().to_path_buf()),
            ..Default::default()
        },
        &tokio::runtime::Handle::current(),
    );

    // Rewrite wins on load: 1_380 + 1_080, still exactly two rows.
    let rows = engine.usage_rows();
    assert_eq!(rows.len(), 2, "restart duplicated rows: {rows:?}");
    assert_eq!(rows[0].input, 400, "last ledger line did not win");
    assert_eq!(engine.usage_totals().total, 1_380 + 1_080);
    assert!(engine.usage_open_windows().is_empty(), "stale window was not reaped");

    // Reaping must not re-baseline or re-absorb pre-Vela spend:
    // 9_000 snapshot - 6_000 baseline - 2_460 rows.
    let unattributed = engine.usage_unattributed("ses_a").unwrap();
    assert_eq!(unattributed.baseline_total_tokens, 6_000);
    assert_eq!(unattributed.recorded_total_tokens, 2_460);
    assert_eq!(unattributed.unattributed_tokens, 540);

    let windows: serde_json::Value =
        serde_json::from_slice(&std::fs::read(usage.join(WINDOWS_FILE)).unwrap()).unwrap();
    assert_eq!(windows["windows"].as_array().unwrap().len(), 0);

    // A second relaunch of the same reaped profile is a no-op for the ledger.
    let lines_before = ledger_lines(temp.path()).len();
    engine.shutdown_and_wait().await;
    let again = Engine::spawn(
        EngineConfig {
            data_dir: Some(temp.path().to_path_buf()),
            ..Default::default()
        },
        &tokio::runtime::Handle::current(),
    );
    assert_eq!(again.usage_rows().len(), 2, "second relaunch invented rows");
    assert_eq!(again.usage_totals().total, 2_460);
    assert_eq!(ledger_lines(temp.path()).len(), lines_before, "relaunch appended rows");
    again.shutdown_and_wait().await;
}

/// Attack 7 (durability): a complete row written without its trailing newline
/// (crash between the row write and the newline write in the old two-call
/// `append_line`) must not swallow the next record.
///
/// Guarantee: load terminates the complete tail row instead of truncating it,
/// so both durable rows survive and the next record starts on its own line.
#[test]
fn unterminated_tail_does_not_merge_next_row() {
    let directory = tempfile::tempdir().unwrap();
    let usage = directory.path().join(USAGE_DIR);
    std::fs::create_dir_all(&usage).unwrap();
    let first = serde_json::to_string(&row("ses_a", "msg_1", 1_500)).unwrap();
    let second = serde_json::to_string(&row("ses_a", "msg_2", 1_600)).unwrap();
    // `append_line` writes the row and then the newline in two calls; a crash
    // between them leaves exactly this.
    std::fs::write(usage.join(LEDGER_FILE), format!("{first}\n{second}")).unwrap();

    let mut ledger = UsageLedger::load(Some(directory.path()));
    assert_eq!(ledger.rows().len(), 2, "unterminated tail row was dropped");
    let window = ledger.open_window("ses_a", None, 1_000);
    assert!(ledger.record_windowed(row("ses_a", "msg_3", 1_700), &window));
    assert_eq!(ledger.rows().len(), 3);

    let reloaded = UsageLedger::load(Some(directory.path()));
    assert_eq!(
        reloaded.rows().len(),
        3,
        "row appended after an unterminated tail was lost; lines: {:?}",
        ledger_lines(directory.path())
    );
}

/// The truncation repair happens once. A second load of the already-repaired
/// file must not shave off another valid row.
#[test]
fn torn_tail_repair_is_idempotent_across_loads() {
    let directory = tempfile::tempdir().unwrap();
    let usage = directory.path().join(USAGE_DIR);
    std::fs::create_dir_all(&usage).unwrap();
    let first = serde_json::to_string(&row("ses_a", "msg_1", 1_500)).unwrap();
    let second = serde_json::to_string(&row("ses_a", "msg_2", 1_600)).unwrap();
    let ledger_path = usage.join(LEDGER_FILE);
    std::fs::write(
        &ledger_path,
        format!("{first}\n{second}\n{{\"session_id\":\"ses_a\",\"mess"),
    )
    .unwrap();

    let once = UsageLedger::load(Some(directory.path()));
    assert_eq!(once.rows().len(), 2);
    let repaired = std::fs::read(&ledger_path).unwrap();
    assert!(
        repaired.ends_with(b"\n"),
        "a repaired ledger must end on a line boundary"
    );

    let twice = UsageLedger::load(Some(directory.path()));
    assert_eq!(twice.rows().len(), 2, "second load lost a repaired row");
    assert_eq!(
        std::fs::read(&ledger_path).unwrap(),
        repaired,
        "second load truncated an already-repaired ledger"
    );
    assert_eq!(twice.totals(), once.totals());
}

/// A file whose rows all parse must be left byte-for-byte alone on load. This
/// is the counterweight to the repair: it may only act on a bad tail.
#[test]
fn valid_ledger_is_never_truncated() {
    let directory = tempfile::tempdir().unwrap();
    {
        let mut ledger = UsageLedger::load(Some(directory.path()));
        ledger.record(row("ses_a", "msg_1", 1_500));
        ledger.record(row("ses_a", "msg_2", 1_600));
        // A meaningful rewrite appends a third line, also valid.
        let mut rewritten = row("ses_a", "msg_2", 1_600);
        rewritten.input = 400;
        rewritten.recorded_at_ms = 2_000;
        assert!(!ledger.record(rewritten));
    }
    let ledger_path = directory.path().join(USAGE_DIR).join(LEDGER_FILE);
    let before = std::fs::read(&ledger_path).unwrap();
    assert!(before.ends_with(b"\n"));

    let reloaded = UsageLedger::load(Some(directory.path()));
    assert_eq!(reloaded.rows().len(), 2);
    assert_eq!(reloaded.rows()[1].input, 400, "last line must still win");
    assert_eq!(
        std::fs::read(&ledger_path).unwrap(),
        before,
        "a valid ledger was rewritten or truncated on load"
    );
}

/// The engine stamps `recorded_at_ms` on every observation. A replay that
/// changes only that local stamp is the same row: it must not append a line.
#[test]
fn unchanged_rewrite_appends_nothing() {
    let directory = tempfile::tempdir().unwrap();
    let mut ledger = UsageLedger::load(Some(directory.path()));
    let window = ledger.open_window("ses_a", None, 1_000);
    let original = row("ses_a", "msg_1", 1_500);
    assert!(ledger.record_windowed(original.clone(), &window));
    assert_eq!(ledger_lines(directory.path()).len(), 1);

    for tick in 1..=3 {
        assert!(!ledger.record_windowed(
            reobserved(original.clone(), 2_000 + tick),
            &window
        ));
    }
    assert_eq!(
        ledger_lines(directory.path()).len(),
        1,
        "an unchanged re-observation appended a line"
    );
    assert_eq!(ledger.rows()[0], original, "the stored row moved on a no-op");
    assert_eq!(ledger.rows().len(), 1);

    let reloaded = UsageLedger::load(Some(directory.path()));
    assert_eq!(reloaded.rows(), ledger.rows());
    assert_eq!(reloaded.totals(), ledger.totals());
}

/// Each meaningful field change still appends, and load keeps last-wins.
#[test]
fn changed_rewrite_appends_and_last_wins() {
    let directory = tempfile::tempdir().unwrap();
    let mut ledger = UsageLedger::load(Some(directory.path()));
    let window = ledger.open_window("ses_a", None, 1_000);
    assert!(ledger.record_windowed(row("ses_a", "msg_1", 1_500), &window));
    assert_eq!(ledger_lines(directory.path()).len(), 1);

    let mutations: [fn(&mut UsageRow); 7] = [
        |item| item.input += 1,
        |item| item.cost = Some(item.cost.unwrap_or_default() + 0.001),
        |item| item.cost = None,
        |item| item.finish = Some("tool_use".to_string()),
        |item| item.agent = "plan".to_string(),
        |item| item.model = "claude-next".to_string(),
        |item| item.provider = "openai".to_string(),
    ];
    let mut expected_lines = 1;
    for mutate in mutations {
        let mut next = ledger.rows()[0].clone();
        mutate(&mut next);
        next.recorded_at_ms += 1;
        assert!(
            !ledger.record_windowed(next.clone(), &window),
            "a rewrite must not claim to be new spend"
        );
        expected_lines += 1;
        assert_eq!(
            ledger_lines(directory.path()).len(),
            expected_lines,
            "a changed row did not append"
        );
        assert_eq!(ledger.rows().len(), 1);
    }

    let expected = ledger.rows()[0].clone();
    let reloaded = UsageLedger::load(Some(directory.path()));
    assert_eq!(reloaded.rows().len(), 1, "rewrite duplicated the row");
    assert_eq!(reloaded.rows()[0], expected, "load did not take the last line");
    assert_eq!(reloaded.rows()[0].provider, "openai");
    assert_eq!(reloaded.rows()[0].model, "claude-next");
    assert_eq!(reloaded.rows()[0].agent, "plan");
    assert_eq!(reloaded.rows()[0].finish.as_deref(), Some("tool_use"));
}
