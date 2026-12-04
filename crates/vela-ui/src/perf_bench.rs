//! Native session-switch and scroll benchmark (feature `perf-bench`).
//!
//! This is a measurement harness, not product behaviour. It is only compiled
//! with the `perf-bench` feature and only does anything when `VELA_PERF_OUT` is
//! set; without that variable the app never installs the [`PerfBench`] global,
//! so [`record_render`] is a single `try_global` miss.
//!
//! Signposts from the app shell:
//! * `app.rs`: `mod perf_bench;` next to `transcript_native_bench`.
//! * `app.rs`: `perf_bench::record_render(self, cx);` beside the existing
//!   transcript-bench render hook.
//!
//! Everything else lives here. See `scripts/bench-perf.sh` and
//! `docs/performance/methodology.md`.

use super::*;
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Instant;

use gpui::profiler::{FrameTiming, FrameTimingCollector};
use gpui::{BackgroundExecutor, Entity, FollowMode};
use serde_json::{Value, json};

const DEFAULT_CADENCE_MS: u64 = 100;
const DEFAULT_SWITCHES: usize = 100;
const DEFAULT_WARMUPS: usize = 1;
const DEFAULT_SCROLL_FRAMES: usize = 120;
const DEFAULT_SCROLL_DELTA: f32 = 48.0;
const DEFAULT_TARGET_HZ: f64 = 120.0;

/// One synthetic session in the plan.
#[derive(Clone, Debug)]
pub struct BenchSession {
    pub id: String,
    pub messages: usize,
    pub blocks: usize,
}

#[derive(Clone, Debug)]
pub struct BenchPlan {
    pub switches: Vec<BenchSession>,
    pub massive: BenchSession,
}

#[derive(Clone)]
struct RenderMark {
    at: Instant,
    session: String,
    first_block: String,
    blocks: usize,
}

struct PerfBench {
    marks: Rc<RefCell<Vec<RenderMark>>>,
}

impl gpui::Global for PerfBench {}

/// Render signpost. Records the rendered revision per frame; inert unless the
/// benchmark installed its global.
pub(super) fn record_render(app: &VelaApp, cx: &App) {
    let Some(bench) = cx.try_global::<PerfBench>() else {
        return;
    };
    let (first_block, blocks) = match app.blocks.first() {
        Some(block) => (block.id.to_string(), app.blocks.len()),
        None => (String::new(), 0),
    };
    bench.marks.borrow_mut().push(RenderMark {
        at: Instant::now(),
        session: app.active_id.clone().unwrap_or_default(),
        first_block,
        blocks,
    });
}

#[derive(Clone)]
struct Config {
    out: PathBuf,
    cadence: Duration,
    switches: usize,
    warmups: usize,
    scroll_frames: usize,
    scroll_delta: Pixels,
    target_hz: f64,
}

impl Config {
    fn from_env() -> Option<Self> {
        let out = PathBuf::from(std::env::var_os("VELA_PERF_OUT")?);
        let number = |name: &str, default: usize| -> usize {
            std::env::var(name)
                .ok()
                .and_then(|value| value.parse().ok())
                .unwrap_or(default)
        };
        let target_hz = std::env::var("VELA_PERF_TARGET_HZ")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(DEFAULT_TARGET_HZ);
        let scroll_delta = std::env::var("VELA_PERF_SCROLL_DELTA")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(DEFAULT_SCROLL_DELTA);
        Some(Self {
            out,
            cadence: Duration::from_millis(
                number("VELA_PERF_CADENCE_MS", DEFAULT_CADENCE_MS as usize) as u64,
            ),
            switches: number("VELA_PERF_SWITCHES", DEFAULT_SWITCHES).max(2),
            warmups: number("VELA_PERF_WARMUPS", DEFAULT_WARMUPS),
            scroll_frames: number("VELA_PERF_SCROLL_FRAMES", DEFAULT_SCROLL_FRAMES).max(1),
            scroll_delta: px(scroll_delta),
            target_hz,
        })
    }
}

/// Runs the switch benchmark, then the scroll benchmark, in one native window
/// and writes a single JSON report to `VELA_PERF_OUT`.
pub fn run_native_perf_bench(engine: Engine, plan: BenchPlan) {
    assert!(
        plan.switches.len() >= 2,
        "the switch benchmark needs at least two sessions"
    );
    let config = match Config::from_env() {
        Some(config) => config,
        None => {
            eprintln!("vela perf: VELA_PERF_OUT is not set; nothing to do");
            return;
        }
    };
    let settings = engine.settings();
    let appearance = settings.appearance.clone();
    theme::set_appearance(&settings.appearance);
    let marks = Rc::new(RefCell::new(Vec::new()));
    let config_for_window = config.clone();
    let plan_for_window = plan.clone();
    gpui_platform::application().with_assets(IconAssets).run(move |cx| {
        cx.set_global(PerfBench {
            marks: marks.clone(),
        });
        cx.set_reduce_motion(false);
        let _ = cx.text_system().add_fonts(vec![
            std::borrow::Cow::Borrowed(CODICON_FONT),
            std::borrow::Cow::Borrowed(OPENCODE_INTER_FONT),
        ]);
        theme::initialize_source_font(cx);
        let dimensions = size(px(1680.), px(1050.));
        let bounds = Bounds::centered(None, dimensions, cx);
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(gpui::TitlebarOptions {
                    title: Some("Vela performance benchmark".into()),
                    ..Default::default()
                }),
                ..Default::default()
            },
            move |window, cx| {
                let first = plan_for_window.switches[0].id.clone();
                let view = cx.new(|cx| {
                    let mut app =
                        VelaApp::new(engine, settings, None, Default::default(), cx);
                    app.bootstrapped = true;
                    app.loading = false;
                    app.workspace_closed = false;
                    app.agent_mode = false;
                    app.open_session(first, cx);
                    app.refresh_active();
                    app.refresh_panel_snapshots();
                    app
                });
                let owner = view.clone();
                let config = config_for_window.clone();
                let plan = plan_for_window.clone();
                window
                    .spawn(cx, async move |cx| {
                        let timer = cx.background_executor().clone();
                        timer.timer(Duration::from_millis(900)).await;
                        let report = run_bench(cx, &owner, &plan, &config, &timer).await;
                        let mut report = match report {
                            Ok(report) => report,
                            Err(error) => {
                                json!({"schema":"vela-perf/1", "error": error})
                            }
                        };
                        if let Value::Object(object) = &mut report {
                            object.insert("generated_unix_ms".into(), json!(now_unix_ms()));
                            object.insert("git".into(), git_environment());
                            object.insert(
                                "build".into(),
                                json!({"profile":"release", "feature":"perf-bench"}),
                            );
                            object.insert(
                                "environment".into(),
                                json!({
                                    "window_width": 1680,
                                    "window_height": 1050,
                                    "reduced_motion": false,
                                    "target_hz": config.target_hz,
                                    "font": "opencode-inter",
                                    "appearance": appearance,
                                    "os": std::env::consts::OS,
                                }),
                            );
                        }
                        write_report(&config.out, &report);
                        cx.update_root(|_, _, cx| cx.quit()).ok();
                    })
                    .detach();
                view
            },
        )
        .expect("open the native performance benchmark window");
        cx.activate(true);
    });
    println!(
        "vela perf: wrote {}",
        config.out.display()
    );
}

async fn run_bench(
    cx: &mut gpui::AsyncWindowContext,
    owner: &Entity<VelaApp>,
    plan: &BenchPlan,
    config: &Config,
    timer: &BackgroundExecutor,
) -> Result<Value, String> {
    let first = plan.switches[0].id.clone();
    wait_viewport(cx, owner, &first, timer).await?;

    // Warm every switch session once through the same `reopen_session` path a
    // sidebar click uses, so the measured phase exercises warm promotion and
    // retained rendering only.
    for _ in 0..config.warmups {
        for session in &plan.switches {
            let started = Instant::now();
            let id = session.id.clone();
            cx.update_root(|_, _, cx| {
                owner.update(cx, |app, cx| app.reopen_session(id, cx))
            })
            .map_err(|error| format!("warmup update failed: {error}"))?;
            wait_correct(cx, &session.id, session.blocks, started, timer, Duration::from_secs(15))
                .await?;
            timer.timer(Duration::from_millis(120)).await;
        }
    }
    // Settle on the first session before beginning the measured cadence.
    let reset_started = Instant::now();
    let reset_id = first.clone();
    cx.update_root(|_, _, cx| owner.update(cx, |app, cx| app.reopen_session(reset_id, cx)))
        .map_err(|error| format!("reset update failed: {error}"))?;
    wait_correct(cx, &first, plan.switches[0].blocks, reset_started, timer, Duration::from_secs(15))
        .await?;
    timer.timer(Duration::from_millis(200)).await;

    gpui::profiler::set_frame_trace_enabled(true);
    let mut collector = FrameTimingCollector::new();
    let mut frames: Vec<FrameTiming> = Vec::new();

    // ---- switch benchmark -------------------------------------------------
    let switch_started = Instant::now();
    let mut inputs: Vec<(String, Instant)> = Vec::with_capacity(config.switches);
    // The settle above leaves `plan.switches[0]` active, so selecting it first
    // is a no-op: no transcript is installed, nothing renders, and the sample
    // reads as a missed switch. Rotate past it so every measured input is a
    // real switch; the cadence and count are unchanged.
    for index in 0..config.switches {
        let deadline = switch_started + config.cadence * index as u32;
        sleep_until(timer, deadline).await;
        let session = plan.switches[(index + 1) % plan.switches.len()].id.clone();
        let input = Instant::now();
        let target = session.clone();
        cx.update_root(|_, _, cx| {
            owner.update(cx, |app, cx| app.reopen_session(target, cx))
        })
        .map_err(|error| format!("switch update failed: {error}"))?;
        inputs.push((session, input));
    }
    let last = inputs.last().map(|(_, at)| *at).unwrap();
    let last_session = plan.switches[config.switches % plan.switches.len()].clone();
    wait_correct(
        cx,
        &last_session.id,
        last_session.blocks,
        last,
        timer,
        Duration::from_secs(2),
    )
    .await
    .ok();
    timer.timer(Duration::from_millis(250)).await;
    frames.extend(collector.collect_unseen());
    let switch_phase_end = Instant::now();
    let marks = read_marks(cx);
    let switch_report = analyze_switches(
        &inputs,
        &marks,
        &frames,
        &plan.switches,
        switch_phase_end,
        config,
    );

    // ---- scroll benchmark -------------------------------------------------
    let switch_frames = frames.len();
    let open_started = Instant::now();
    let massive = plan.massive.id.clone();
    cx.update_root(|_, _, cx| {
        let target = massive.clone();
        owner.update(cx, |app, cx| app.reopen_session(target, cx))
    })
    .map_err(|error| format!("massive open update failed: {error}"))?;
    let open_mark = wait_correct(
        cx,
        &plan.massive.id,
        plan.massive.blocks,
        open_started,
        timer,
        Duration::from_secs(20),
    )
    .await?;
    // Capture the frame that contained the first correct render.
    let mut open_frame_end = None;
    let open_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < open_deadline {
        frames.extend(collector.collect_unseen());
        if let Some(frame) = frame_containing(&frames, open_mark.at) {
            open_frame_end = Some(frame.draw_end);
            break;
        }
        timer.timer(Duration::from_millis(3)).await;
    }
    let open_commit_ms = ms(open_mark.at.duration_since(open_started));
    let open_frame_ms = open_frame_end.map(|end| ms(end.duration_since(open_started)));
    timer.timer(Duration::from_millis(120)).await;

    let rows = cx
        .update_root(|_, _, cx| owner.read(cx).transcript_rows.len())
        .map_err(|error| format!("transcript rows failed: {error}"))?;
    let regions = [
        ("top", 0usize, config.scroll_delta),
        ("middle", rows / 2, config.scroll_delta),
        ("bottom", rows.saturating_sub(2), -config.scroll_delta),
    ];
    let mut region_reports = Vec::new();
    for (name, item_ix, delta) in regions {
        position_transcript(cx, owner, &plan.massive.id, item_ix).await?;
        timer.timer(Duration::from_millis(120)).await;
        // Wait for the repositioning frame so the region window only contains
        // wheel-driven frames.
        let position_started = Instant::now();
        loop {
            frames.extend(collector.collect_unseen());
            if frames
                .iter()
                .filter(|frame| frame.draw_start >= position_started)
                .count()
                >= 2
            {
                break;
            }
            timer.timer(Duration::from_millis(3)).await;
        }
        let region_started = Instant::now();
        let sent = Rc::new(Cell::new(0usize));
        let remaining = sent.clone();
        cx.update_root(|_, window, cx| {
            dispatch_wheel(
                window,
                cx,
                owner.clone(),
                delta,
                config.scroll_frames,
                remaining,
            )
        })
        .map_err(|error| format!("wheel dispatch failed: {error}"))?;
        let region_deadline =
            Instant::now() + Duration::from_millis(config.scroll_frames as u64 * 40 + 2_000);
        loop {
            frames.extend(collector.collect_unseen());
            let drawn = frames
                .iter()
                .filter(|frame| frame.draw_start >= region_started)
                .count();
            if sent.get() >= config.scroll_frames && drawn >= config.scroll_frames {
                break;
            }
            if Instant::now() > region_deadline {
                break;
            }
            timer.timer(Duration::from_millis(3)).await;
        }
        timer.timer(Duration::from_millis(40)).await;
        frames.extend(collector.collect_unseen());
        let region_frames: Vec<FrameTiming> = frames
            .iter()
            .filter(|frame| frame.draw_start >= region_started)
            .take(config.scroll_frames)
            .copied()
            .collect();
        region_reports.push(region_report(
            name,
            item_ix,
            delta,
            f32::from(config.scroll_delta),
            region_started,
            &region_frames,
            config.target_hz,
            sent.get(),
        ));
    }
    gpui::profiler::set_frame_trace_enabled(false);

    Ok(json!({
        "schema": "vela-perf/1",
        "fixture": {
            "switch_sessions": plan.switches.iter().map(|session| json!({
                "id": session.id, "messages": session.messages, "blocks": session.blocks,
            })).collect::<Vec<_>>(),
            "massive": {
                "id": plan.massive.id,
                "messages": plan.massive.messages,
                "blocks": plan.massive.blocks,
            },
            "cadence_ms": config.cadence.as_secs_f64() * 1000.0,
            "switch_warmup_cycles": config.warmups,
            "scroll_frames_per_region": config.scroll_frames,
            "scroll_delta_px": config.scroll_delta,
        },
        "switch": switch_report,
        "scroll": {
            "open": {
                "input_to_commit_ms": open_commit_ms,
                "input_to_correct_frame_ms": open_frame_ms,
                "frame_mapped": open_frame_end.is_some(),
                "session": plan.massive.id,
                "messages": plan.massive.messages,
                "blocks": plan.massive.blocks,
            },
            "rows": rows,
            "regions": region_reports,
        },
        "frames_recorded": frames.len(),
        "switch_phase_frames": switch_frames,
    }))
}

fn analyze_switches(
    inputs: &[(String, Instant)],
    marks: &[RenderMark],
    frames: &[FrameTiming],
    plan: &[BenchSession],
    phase_end: Instant,
    config: &Config,
) -> Value {
    let origin = inputs[0].1;
    let mut samples = Vec::with_capacity(inputs.len());
    let mut missed = 0usize;
    let mut stale_total = 0usize;
    let mut unmapped = 0usize;
    for (index, (session, started)) in inputs.iter().enumerate() {
        let end = inputs
            .get(index + 1)
            .map(|(_, at)| *at)
            .unwrap_or(phase_end);
        let blocks = plan
            .iter()
            .find(|candidate| &candidate.id == session)
            .map(|candidate| candidate.blocks)
            .unwrap_or(0);
        let mut commit: Option<Instant> = None;
        for mark in marks
            .iter()
            .filter(|mark| mark.at >= *started && mark.at < end)
        {
            let correct = mark.session == *session
                && mark.blocks == blocks
                && mark.first_block.starts_with(session.as_str());
            if commit.is_none() {
                if correct {
                    commit = Some(mark.at);
                }
            } else if !correct {
                // Destination content was replaced again before the next input;
                // counted as stale below through the frame window.
            }
        }
        // A frame whose draw completed after the input but before the first
        // correct render presented the previous transcript: a user-visible
        // wrong/missing frame. Frames overlapping the commit render the
        // destination and are not stale.
        let stale = frames
            .iter()
            .filter(|frame| frame.draw_end >= *started && frame.draw_end < commit.unwrap_or(end))
            .count();
        stale_total += stale;
        let frame_end = commit.and_then(|at| frame_containing(frames, at).map(|frame| frame.draw_end));
        if commit.is_some() && frame_end.is_none() {
            unmapped += 1;
        }
        if commit.is_none() {
            missed += 1;
        }
        samples.push(json!({
            "index": index,
            "session": session,
            "input_ms": ms(started.duration_since(origin)),
            "input_cadence_ms": if index == 0 { 0.0 } else {
                ms(started.duration_since(inputs[index - 1].1))
            },
            "landed": commit.is_some(),
            "commit_ms": commit.map(|at| ms(at.duration_since(*started))),
            "frame_end_ms": frame_end.map(|end| ms(end.duration_since(*started))),
            "blocks": blocks,
            "stale_frames": stale,
        }));
    }
    let commit_times: Vec<f64> = samples
        .iter()
        .filter_map(|sample| sample["commit_ms"].as_f64())
        .collect();
    let frame_times: Vec<f64> = samples
        .iter()
        .filter_map(|sample| sample["frame_end_ms"].as_f64())
        .collect();
    let cadences: Vec<f64> = samples
        .iter()
        .skip(1)
        .filter_map(|sample| sample["input_cadence_ms"].as_f64())
        .collect();
    let measured_frames: Vec<FrameTiming> = frames
        .iter()
        .filter(|frame| frame.draw_start >= inputs[0].1 && frame.draw_start <= phase_end)
        .copied()
        .collect();
    let draws: Vec<f64> = measured_frames
        .iter()
        .map(|frame| ms(frame.draw_duration()))
        .collect();
    json!({
        "cadence_ms": config.cadence.as_secs_f64() * 1000.0,
        "count": samples.len(),
        "sessions": plan.iter().map(|session| session.id.clone()).collect::<Vec<_>>(),
        "samples": samples,
        "input_to_commit_ms": stats(&commit_times),
        "input_to_correct_frame_ms": stats(&frame_times),
        "input_cadence_ms": stats(&cadences),
        "missed_switches": missed,
        "stale_content_frames": stale_total,
        "unmapped_commits": unmapped,
        "frame_draw_ms": stats(&draws),
        "frames": measured_frames.len(),
    })
}

fn region_report(
    name: &str,
    item_ix: usize,
    delta: Pixels,
    delta_px: f32,
    started: Instant,
    frames: &[FrameTiming],
    target_hz: f64,
    dispatched: usize,
) -> Value {
    let mut intervals = Vec::with_capacity(frames.len());
    let mut previous = started;
    for frame in frames {
        intervals.push(ms(frame.draw_start.duration_since(previous)));
        previous = frame.draw_start;
    }
    let draws: Vec<f64> = frames
        .iter()
        .map(|frame| ms(frame.draw_duration()))
        .collect();
    let (dropped, slow, observed_hz) = dropped_frames(&intervals, target_hz);
    json!({
        "name": name,
        "start_item": item_ix,
        "wheel_delta_px": delta_px,
        "direction": if f32::from(delta) >= 0.0 { "down" } else { "up" },
        "dispatched": dispatched,
        "frames": frames.len(),
        "intervals_ms": intervals,
        "interval_ms": stats(&intervals),
        "frame_draw_ms": stats(&draws),
        "dropped_frames_target_hz": dropped,
        "slow_frames": slow,
        "observed_frame_hz": observed_hz,
    })
}

fn dropped_frames(intervals: &[f64], target_hz: f64) -> (u64, usize, f64) {
    if intervals.is_empty() || target_hz <= 0.0 {
        return (0, 0, 0.0);
    }
    let period = 1000.0 / target_hz;
    let mut dropped = 0u64;
    let mut slow = 0usize;
    for interval in intervals {
        let slots = (interval / period).round().max(1.0) as u64;
        dropped += slots.saturating_sub(1);
        if *interval > period * 1.5 {
            slow += 1;
        }
    }
    let mut sorted = intervals.to_vec();
    sorted.sort_by(f64::total_cmp);
    let median = sorted[sorted.len() / 2];
    let observed_hz = if median > 0.0 { 1000.0 / median } else { 0.0 };
    (dropped, slow, observed_hz)
}

fn stats(values: &[f64]) -> Value {
    if values.is_empty() {
        return json!({"count": 0});
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let pick = |quantile: f64| -> f64 {
        let index = ((sorted.len() - 1) as f64 * quantile).round() as usize;
        sorted[index]
    };
    json!({
        "count": sorted.len(),
        "p50_ms": pick(0.50),
        "p95_ms": pick(0.95),
        "p99_ms": pick(0.99),
        "max_ms": sorted[sorted.len() - 1],
    })
}

fn ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

fn frame_containing(frames: &[FrameTiming], at: Instant) -> Option<&FrameTiming> {
    frames
        .iter()
        .find(|frame| frame.draw_start <= at && at <= frame.draw_end)
        .or_else(|| {
            frames
                .iter()
                .filter(|frame| frame.draw_start >= at)
                .min_by_key(|frame| frame.draw_start)
        })
}

fn read_marks(cx: &mut gpui::AsyncWindowContext) -> Vec<RenderMark> {
    cx.update_root(|_, _, cx| {
        cx.try_global::<PerfBench>()
            .map(|bench| bench.marks.borrow().clone())
            .unwrap_or_default()
    })
    .unwrap_or_default()
}

async fn wait_viewport(
    cx: &mut gpui::AsyncWindowContext,
    owner: &Entity<VelaApp>,
    session: &str,
    timer: &BackgroundExecutor,
) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let ready = cx
            .update_root(|_, _, cx| {
                owner.read(cx).list_for(session).is_some_and(|list| {
                    let bounds = list.viewport_bounds();
                    bounds.size.width > px(0.) && bounds.size.height > px(0.)
                })
            })
            .unwrap_or(false);
        if ready {
            return Ok(());
        }
        if Instant::now() > deadline {
            return Err(format!("transcript viewport for {session} did not lay out"));
        }
        timer.timer(Duration::from_millis(10)).await;
    }
}

async fn wait_correct(
    cx: &mut gpui::AsyncWindowContext,
    session: &str,
    blocks: usize,
    since: Instant,
    timer: &BackgroundExecutor,
    timeout: Duration,
) -> Result<RenderMark, String> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(mark) = find_correct(cx, session, blocks, since) {
            return Ok(mark);
        }
        if Instant::now() > deadline {
            return Err(format!(
                "session {session} did not render {blocks} blocks after {:?}",
                timeout
            ));
        }
        timer.timer(Duration::from_millis(3)).await;
    }
}

fn find_correct(
    cx: &mut gpui::AsyncWindowContext,
    session: &str,
    blocks: usize,
    since: Instant,
) -> Option<RenderMark> {
    cx.update_root(|_, _, cx| {
        let bench = cx.try_global::<PerfBench>()?;
        let marks = bench.marks.borrow();
        marks
            .iter()
            .find(|mark| {
                mark.at >= since
                    && mark.session == session
                    && mark.blocks == blocks
                    && mark.first_block.starts_with(session)
            })
            .cloned()
    })
    .ok()
    .flatten()
}

async fn position_transcript(
    cx: &mut gpui::AsyncWindowContext,
    owner: &Entity<VelaApp>,
    session: &str,
    item_ix: usize,
) -> Result<(), String> {
    let session = session.to_string();
    cx.update_root(|_, _, cx| {
        owner.update(cx, |app, cx| {
            app.stop_conversation_follow(&session);
            let list = app.transcript_list.clone();
            list.set_follow_mode(FollowMode::Normal);
            list.scroll_to(ListOffset {
                item_ix,
                offset_in_item: px(0.),
            });
            cx.notify();
        })
    })
    .map_err(|error| format!("transcript positioning failed: {error}"))
}

/// One wheel event per drawn frame, matching a display-rate trackpad stream.
/// `on_next_frame` callbacks run before the frame's draw, so the event is part
/// of the frame it is counted against.
fn dispatch_wheel(
    window: &mut Window,
    cx: &mut App,
    owner: Entity<VelaApp>,
    delta: Pixels,
    total: usize,
    sent: Rc<Cell<usize>>,
) {
    let position = owner.read(cx).transcript_list.viewport_bounds().center();
    window.dispatch_event(
        gpui::PlatformInput::ScrollWheel(gpui::ScrollWheelEvent {
            position,
            delta: gpui::ScrollDelta::Pixels(point(px(0.), delta)),
            ..Default::default()
        }),
        cx,
    );
    let next = sent.get() + 1;
    sent.set(next);
    if next < total {
        window.on_next_frame(move |window, cx| {
            dispatch_wheel(window, cx, owner, delta, total, sent);
        });
    }
}

async fn sleep_until(timer: &BackgroundExecutor, at: Instant) {
    let now = Instant::now();
    if at > now {
        timer.timer(at - now).await;
    }
}

fn write_report(path: &Path, report: &Value) {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        let _ = std::fs::create_dir_all(parent);
    }
    match serde_json::to_vec_pretty(report) {
        Ok(body) => {
            if let Err(error) = std::fs::write(path, body) {
                eprintln!("vela perf: could not write {}: {error}", path.display());
            }
        }
        Err(error) => eprintln!("vela perf: could not encode report: {error}"),
    }
}

fn now_unix_ms() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or_default()
}

fn git_environment() -> Value {
    json!({
        "head": std::env::var("VELA_PERF_GIT_HEAD").unwrap_or_else(|_| "unknown".into()),
        "dirty_files": std::env::var("VELA_PERF_GIT_DIRTY")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(0),
        "dirty": std::env::var("VELA_PERF_GIT_DIRTY")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .is_some_and(|count| count > 0),
    })
}
