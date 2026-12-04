# Make the agent panel instant

Status: ACTIVE
Owner: lead (orchestrator). Implementation: `switch-tuner` (app.rs, persist.rs),
`scroll-tuner` (transcript_view.rs, transcript_row_cache.rs, scroll.rs).

## Goal

- Switching between large sessions at >=10 switches/second lands every switch
  with correct content and no dropped frames.
- A 1,000-message transcript opens and scrolls instantly.

## Measured baseline (2026-12-03, release, `scripts/bench-perf.sh`)

6 sessions x 400 messages (1,600 blocks), massive 1,000 messages (4,009 blocks).

- switch input->commit p50 10.23 / p95 11.85 ms
- switch input->frame  p50 14.33 / p95 15.83 / max 25.14 ms
- missed switches 1 (sample 0 only: `landed:false`, `input_ms:0.0`)
- stale content 0, unmapped 0; frame draw p50 1.49 / p95 10.40 ms
- scroll top/middle/bottom p50 ~6.9 ms, 0 dropped frames at ~144.6 Hz
- massive open: commit 71.79 ms, first correct frame 84.50 ms

## Hypotheses under test

1. Duplicate 1,600-block projection per switch (`app.rs` `show_session` sets
   `revision = u64::MAX`; `refresh_active` re-projects).
2. Blocking settings write on the GPUI thread per switch (`persist.rs`).
3. Scroll: unconditional `cx.notify()` per scroll event, per-turn rail rebuild,
   and whole-session row-cache invalidation on hover/image.

## Invariants

- Keep stable block/row ids and list splicing semantics.
- No blocking disk/network on the GPUI thread.
- Settings persistence stays engine-owned.
- Instrumentation must stay inert without its env vars.

## Verification

`VELA_PERF_OUT=/tmp/vela-perf.json bash scripts/bench-perf.sh` plus
`cargo test -p vela-ui` and `bash scripts/verify.sh`.
