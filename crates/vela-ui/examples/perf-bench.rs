//! Native session-switch and transcript-scroll benchmark.
//!
//! Run through `scripts/bench-perf.sh`, which builds release, sets the
//! disposable environment, and prints the compact summary. The engine, HTTP
//! fixture, profile and workspace are all synthetic and temporary.
//!
//! Env:
//!   VELA_PERF_OUT            report path (required)
//!   VELA_PERF_CADENCE_MS     switch cadence, default 100 (10 switches/s)
//!   VELA_PERF_SWITCHES       measured switches, default 100
//!   VELA_PERF_WARMUPS        warmup cycles over all sessions, default 1
//!   VELA_PERF_SCROLL_FRAMES  wheel frames per region, default 120
//!   VELA_PERF_SCROLL_DELTA   pixels per wheel frame, default 48
//!   VELA_PERF_TARGET_HZ      dropped-frame reference, default 120

#[path = "support/perf_fixture.rs"]
#[allow(dead_code)]
mod fixture;

use vela_ui::{BenchPlan, BenchSession, run_native_perf_bench};

const SWITCH_SESSIONS: usize = 6;
const SWITCH_MESSAGES: usize = 400;
const MASSIVE_MESSAGES: usize = 1_000;
const MASSIVE_LONG_FENCES: usize = 8;

fn main() {
    let mut specs = Vec::new();
    for index in 0..SWITCH_SESSIONS {
        specs.push(fixture::SessionSpec::new(
            &format!("ses_switch_{index}"),
            SWITCH_MESSAGES,
            0,
            true,
        ));
    }
    specs.push(fixture::SessionSpec::new(
        "ses_massive",
        MASSIVE_MESSAGES,
        MASSIVE_LONG_FENCES,
        false,
    ));

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .worker_threads(4)
        .build()
        .unwrap();
    let fixture = runtime.block_on(fixture::Fixture::start(&specs));

    let switches = specs
        .iter()
        .filter(|spec| spec.id != "ses_massive")
        .map(|spec| BenchSession {
            id: spec.id.clone(),
            messages: spec.messages,
            blocks: fixture.expected_blocks[&spec.id],
        })
        .collect::<Vec<_>>();
    let massive_spec = specs.iter().find(|spec| spec.id == "ses_massive").unwrap();
    let massive = BenchSession {
        id: massive_spec.id.clone(),
        messages: massive_spec.messages,
        blocks: fixture.expected_blocks[&massive_spec.id],
    };
    for session in switches.iter().chain(std::iter::once(&massive)) {
        eprintln!(
            "vela perf fixture: {} messages, {} blocks",
            session.messages, session.blocks
        );
    }

    run_native_perf_bench(
        fixture.engine.clone(),
        BenchPlan { switches, massive },
    );

    runtime.block_on(fixture.engine.shutdown_and_wait());
}
