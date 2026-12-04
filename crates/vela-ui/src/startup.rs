//! Opt-in startup timing for launch benchmarks.
//!
//! Set `VELA_STARTUP_OUT` to a file path before launch. The first drawn frame
//! writes a JSON document with millisecond offsets from `init()`. Set
//! `VELA_STARTUP_TAG` to label a run (for example `direct` or `dock`).
//!
//! Instrumentation is inert unless `VELA_STARTUP_OUT` is present. Marks are
//! recorded once on startup paths. The render path's steady-state cost is one
//! relaxed atomic load that short-circuits after the first frame.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

struct State {
    started: Instant,
    started_cpu: Duration,
    started_unix_ms: u128,
    output: PathBuf,
    tag: String,
    marks: Vec<(&'static str, Duration, Duration)>,
}

static STATE: OnceLock<Mutex<State>> = OnceLock::new();
static ENABLED: AtomicBool = AtomicBool::new(false);
static FIRST_FRAME_WRITTEN: AtomicBool = AtomicBool::new(false);
static FIRST_RENDER_MARKED: AtomicBool = AtomicBool::new(false);
static READY_WRITTEN: AtomicBool = AtomicBool::new(false);
static MENUS_WRITTEN: AtomicBool = AtomicBool::new(false);

/// Start the clock and read the opt-in environment. Call this first in `main`.
pub fn init() {
    let Some(output) = std::env::var_os("VELA_STARTUP_OUT").map(PathBuf::from) else {
        return;
    };
    let state = State {
        started: Instant::now(),
        started_cpu: process_cpu(),
        started_unix_ms: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis(),
        output,
        tag: std::env::var("VELA_STARTUP_TAG").unwrap_or_default(),
        marks: Vec::new(),
    };
    let _ = STATE.set(Mutex::new(state));
    ENABLED.store(true, Ordering::Relaxed);
}

/// Record a named mark relative to the startup clock.
pub fn mark(name: &'static str) {
    if !ENABLED.load(Ordering::Relaxed) {
        return;
    }
    let Some(state) = STATE.get() else {
        return;
    };
    let mut state = state.lock().expect("startup trace lock");
    let elapsed = state.started.elapsed();
    let cpu = process_cpu().saturating_sub(state.started_cpu);
    state.marks.push((name, elapsed, cpu));
}

/// Process user+system CPU time, used to compare startup work when the machine
/// is busy and wall-clock samples are noisy.
#[cfg(unix)]
fn process_cpu() -> Duration {
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::zeroed();
    // SAFETY: getrusage initializes the supplied rusage and RUSAGE_SELF is a
    // valid `who` value on every supported target.
    if unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) } != 0 {
        return Duration::ZERO;
    }
    // SAFETY: getrusage returned success, so the value was initialized.
    let usage = unsafe { usage.assume_init() };
    let seconds = u64::try_from(usage.ru_utime.tv_sec).unwrap_or_default()
        + u64::try_from(usage.ru_stime.tv_sec).unwrap_or_default();
    let micros = u64::try_from(usage.ru_utime.tv_usec).unwrap_or_default()
        + u64::try_from(usage.ru_stime.tv_usec).unwrap_or_default();
    Duration::from_secs(seconds) + Duration::from_micros(micros)
}

#[cfg(not(unix))]
fn process_cpu() -> Duration {
    Duration::ZERO
}

/// Record a mark only the first time this process reaches it.
pub fn mark_once(name: &'static str, seen: &AtomicBool) {
    if seen.swap(true, Ordering::Relaxed) {
        return;
    }
    mark(name);
}

/// Mark the first `Render::render` entry without affecting later frames.
pub fn mark_first_render() {
    mark_once("first_render", &FIRST_RENDER_MARKED);
}

/// Write the first-frame document. Safe to call more than once.
pub fn finish_first_frame() {
    if !ENABLED.load(Ordering::Relaxed) || FIRST_FRAME_WRITTEN.swap(true, Ordering::Relaxed) {
        return;
    }
    write_document("first_frame", None);
}

/// Write the deferred-menu document next to the first-frame document.
pub fn finish_menus() {
    if !ENABLED.load(Ordering::Relaxed) || MENUS_WRITTEN.swap(true, Ordering::Relaxed) {
        return;
    }
    write_document("menus", None);
}

/// Write the connection-ready document next to the first-frame document.
pub fn finish_connection_ready() {
    if !ENABLED.load(Ordering::Relaxed) || READY_WRITTEN.swap(true, Ordering::Relaxed) {
        return;
    }
    let ready_ms = STATE
        .get()
        .map(|state| state.lock().expect("startup trace lock").started.elapsed())
        .unwrap_or_default();
    write_document("connection_ready", Some(ready_ms));
}

fn write_document(event: &str, ready: Option<Duration>) {
    let Some(state) = STATE.get() else {
        return;
    };
    let (json, output) = {
        let state = state.lock().expect("startup trace lock");
        let marks = state
            .marks
            .iter()
            .map(|(name, elapsed, cpu)| {
                serde_json::json!({
                    "name": name,
                    "ms": elapsed.as_secs_f64() * 1000.0,
                    "cpu_ms": cpu.as_secs_f64() * 1000.0,
                })
            })
            .collect::<Vec<_>>();
        let elapsed_cpu = process_cpu().saturating_sub(state.started_cpu);
        let mut document = serde_json::json!({
            "event": event,
            "tag": state.tag,
            "pid": std::process::id(),
            "started_unix_ms": state.started_unix_ms,
            "elapsed_ms": state.started.elapsed().as_secs_f64() * 1000.0,
            "elapsed_cpu_ms": elapsed_cpu.as_secs_f64() * 1000.0,
            "marks": marks,
        });
        if let Some(ready) = ready {
            document["connection_ready_ms"] = serde_json::json!(ready.as_secs_f64() * 1000.0);
        }
        (document.to_string(), state.output.clone())
    };
    let output = if event == "first_frame" {
        output
    } else {
        output.with_extension(format!(
            "{}{event}",
            output
                .extension()
                .and_then(|extension| extension.to_str())
                .map(|extension| format!("{extension}."))
                .unwrap_or_default()
        ))
    };
    // Keep the write off the UI thread and out of the measured frame.
    std::thread::spawn(move || {
        let temporary = output.with_extension(format!("tmp.{}", std::process::id()));
        if std::fs::write(&temporary, json).is_ok() {
            let _ = std::fs::rename(&temporary, &output);
        }
    });
}
