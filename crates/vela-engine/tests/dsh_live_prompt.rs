//! Live proof that one real prompt flows through the engine into a transcript.
//!
//! Opt in with `VELA_DSH_LIVE_PROMPT=1`; ignored by default so `cargo test`
//! never launches the host. The test drives the real product path:
//!
//! ```text
//! isolated settings.json { harness: "deepseek" }
//!   -> Engine::spawn -> DSH runtime (dsh --profile web, shared ~/.dsh)
//!   -> open_directory -> session/create
//!   -> one prompt: "Reply with the single word: ok"
//!   -> assistant text + turn end + usage in the engine transcript
//!   -> Engine::shutdown_and_wait -> child reaped
//! ```
//!
//! Exactly one model turn is spent. The session it creates is intentionally
//! left in `~/.dsh` (approved); every Vela-owned byte lives under
//! `/tmp/vela-dsh-prompt/` and is removed, with the throwaway workspace, on
//! success and failure. The test never reads credentials or another session.
//!
//! Run with:
//!
//! ```sh
//! export PATH="$HOME/.cargo/bin:$PATH"
//! source scripts/build-env.sh
//! VELA_DSH_LIVE_PROMPT=1 cargo test -p vela-engine --test dsh_live_prompt \
//!   -- --ignored --nocapture
//! ```

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use serde_json::json;
use tokio::sync::broadcast;
use vela_core::runtime::ModelInfo;
use vela_core::session::{SessionPhase, SessionUsage};
use vela_core::transcript::{MessageUsage, PartKind, Role};
use vela_engine::{ConnectionState, Engine, EngineConfig, EngineUpdate};

const LIVE_ENV: &str = "VELA_DSH_LIVE_PROMPT";
const PROMPT: &str = "Reply with the single word: ok";
const SCRATCH_ROOT: &str = "/tmp/vela-dsh-prompt";
const COMMAND: &str = "VELA_DSH_LIVE_PROMPT=1 cargo test -p vela-engine --test dsh_live_prompt -- --ignored --nocapture";
/// Exact argv fragment the adapter uses; the teardown check must find none of
/// these after shutdown.
const DSH_WEB_MATCH: &str = "profile web --no-open --port 0";

const READY_TIMEOUT: Duration = Duration::from_secs(180);
const CREATE_TIMEOUT: Duration = Duration::from_secs(90);
const LOAD_TIMEOUT: Duration = Duration::from_secs(90);
const CATALOG_TIMEOUT: Duration = Duration::from_secs(90);
const TURN_TIMEOUT: Duration = Duration::from_secs(180);
const POLL: Duration = Duration::from_millis(50);

struct Step {
    ok: bool,
    name: &'static str,
    detail: String,
}

#[derive(Default)]
struct Report {
    steps: Vec<Step>,
    dsh_version: Option<String>,
    connect_ms: Option<u128>,
    first_text_ms: Option<u128>,
    turn_end_ms: Option<u128>,
    session_id: Option<String>,
    assistant_text: Option<String>,
    assistant_model: Option<String>,
    assistant_provider: Option<String>,
    message_usage: Option<MessageUsage>,
    engine_usage: Option<SessionUsage>,
    default_model: Option<ModelInfo>,
    saw_busy: bool,
    saw_streaming_text: bool,
    saw_settled_update: bool,
    permission_events: usize,
    protocol_drift: Vec<(String, u64)>,
    shutdown_ms: Option<u128>,
    leftovers: Vec<String>,
    preexisting: Vec<String>,
    last_error: Option<String>,
    notices: Vec<String>,
    catalog_error: Option<String>,
    prompt_error: Option<String>,
}

impl Report {
    fn pass(&mut self, name: &'static str, detail: impl Into<String>) {
        self.steps.push(Step { ok: true, name, detail: detail.into() });
    }

    fn fail(&mut self, name: &'static str, detail: impl Into<String>) {
        self.steps.push(Step { ok: false, name, detail: detail.into() });
    }

    fn note(&mut self, name: &'static str, detail: impl Into<String>) {
        self.steps.push(Step { ok: true, name, detail: format!("NOTE {}", detail.into()) });
    }

    fn failures(&self) -> Vec<&Step> {
        self.steps.iter().filter(|step| !step.ok).collect()
    }

    fn print(&self) {
        println!("[dsh-prompt] ---- steps ----");
        for step in &self.steps {
            println!(
                "[dsh-prompt] {} {}: {}",
                if step.ok { "PASS" } else { "FAIL" },
                step.name,
                step.detail
            );
        }
        println!("[dsh-prompt] ---- evidence ----");
        println!("[dsh-prompt] command: {COMMAND}");
        println!(
            "[dsh-prompt] dsh version: {}",
            self.dsh_version.as_deref().unwrap_or("<unknown>")
        );
        println!(
            "[dsh-prompt] connect latency: {}",
            self.connect_ms.map(|ms| format!("{ms} ms")).unwrap_or_else(|| "not reached".into())
        );
        println!(
            "[dsh-prompt] prompt -> first assistant text: {}",
            self.first_text_ms.map(|ms| format!("{ms} ms")).unwrap_or_else(|| "not reached".into())
        );
        println!(
            "[dsh-prompt] prompt -> turn end: {}",
            self.turn_end_ms.map(|ms| format!("{ms} ms")).unwrap_or_else(|| "not reached".into())
        );
        println!(
            "[dsh-prompt] session id: {}",
            self.session_id.as_deref().unwrap_or("<none>")
        );
        println!(
            "[dsh-prompt] assistant text: {:?}",
            self.assistant_text.as_deref().unwrap_or("<none>")
        );
        println!(
            "[dsh-prompt] assistant model/provider: {:?} / {:?}",
            self.assistant_model.as_deref(),
            self.assistant_provider.as_deref()
        );
        println!(
            "[dsh-prompt] profile default model (engine catalog): {}",
            self.default_model
                .as_ref()
                .map(|model| format!("{}/{}", model.provider_id, model.id))
                .unwrap_or_else(|| "<none>".into())
        );
        match &self.engine_usage {
            Some(usage) => println!(
                "[dsh-prompt] usage Vela observed: input={} output={} reasoning={} cache_read={} cache_write={} cost={} total={}",
                usage.input_tokens,
                usage.output_tokens,
                usage.reasoning_tokens,
                usage.cache_read_tokens,
                usage.cache_write_tokens,
                usage.cost,
                usage.total_tokens()
            ),
            None => println!("[dsh-prompt] usage Vela observed: <none>"),
        }
        if let Some(usage) = &self.message_usage {
            println!(
                "[dsh-prompt] assistant message usage: input={} output={} reasoning={} cache_read={} cache_write={} provider={:?} cost={:?}",
                usage.input,
                usage.output,
                usage.reasoning,
                usage.cache_read,
                usage.cache_write,
                usage.provider,
                usage.cost
            );
        }
        println!(
            "[dsh-prompt] transcript phase observed Busy={} streaming_text={} SessionSettled={} permissions={}",
            self.saw_busy, self.saw_streaming_text, self.saw_settled_update, self.permission_events
        );
        println!(
            "[dsh-prompt] protocol drift: {}",
            if self.protocol_drift.is_empty() {
                "<none>".to_string()
            } else {
                self.protocol_drift
                    .iter()
                    .map(|(kind, count)| format!("{kind}={count}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            }
        );
        if !self.notices.is_empty() {
            println!("[dsh-prompt] notices: {}", self.notices.join(" | "));
        }
        if let Some(error) = &self.prompt_error {
            println!("[dsh-prompt] prompt error: {error}");
        }
        if let Some(error) = &self.catalog_error {
            println!("[dsh-prompt] catalog error: {error}");
        }
        if let Some(error) = &self.last_error {
            println!("[dsh-prompt] engine last_error: {error}");
        }
        println!(
            "[dsh-prompt] shutdown latency: {}",
            self.shutdown_ms.map(|ms| format!("{ms} ms")).unwrap_or_else(|| "not reached".into())
        );
        println!(
            "[dsh-prompt] dsh children before={:?} after={:?}",
            self.preexisting, self.leftovers
        );
    }
}

/// Owns the engine and the isolated `/tmp` tree so both are cleaned up even if
/// an assertion panics. `Engine::shutdown` is synchronous; the wait runs on a
/// helper thread so a panicking test cannot leak the `dsh` child.
struct Live {
    engine: Option<Engine>,
    temp: Option<tempfile::TempDir>,
}

impl Live {
    fn engine(&self) -> &Engine {
        self.engine.as_ref().expect("live engine")
    }

    async fn finish(&mut self) -> Duration {
        let Some(engine) = self.engine.take() else {
            return Duration::ZERO;
        };
        let started = Instant::now();
        match tokio::time::timeout(Duration::from_secs(30), engine.shutdown_and_wait()).await {
            Ok(()) => {}
            Err(_) => eprintln!("[dsh-prompt] engine shutdown timed out after 30s"),
        }
        started.elapsed()
    }

    fn cleanup_scratch(&mut self) -> Result<(), String> {
        drop(self.temp.take());
        match std::fs::remove_dir_all(SCRATCH_ROOT) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(format!("could not remove {SCRATCH_ROOT}: {error}")),
        }
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        if let Some(engine) = self.engine.take() {
            engine.shutdown();
            let _ = std::thread::spawn(move || {
                let Ok(runtime) = tokio::runtime::Builder::new_current_thread().enable_all().build()
                else {
                    return;
                };
                let _ = runtime.block_on(tokio::time::timeout(
                    Duration::from_secs(20),
                    engine.shutdown_and_wait(),
                ));
            })
            .join();
        }
        drop(self.temp.take());
        // Best effort and scoped to the constant scratch root: never `~/.dsh`.
        let _ = std::fs::remove_dir_all(SCRATCH_ROOT);
    }
}

fn live_requested() -> bool {
    std::env::var(LIVE_ENV).as_deref() == Ok("1")
}

/// Resolve the launcher from `PATH` exactly as asked (the engine also accepts
/// `VELA_DSH_BINARY`; this test deliberately ignores that override).
fn dsh_from_path() -> Result<PathBuf, String> {
    let path = std::env::var_os("PATH").ok_or_else(|| "PATH is not set".to_string())?;
    for directory in std::env::split_paths(&path) {
        let candidate = directory.join("dsh");
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    Err("no `dsh` executable on PATH; install DeepSeek Harness".into())
}

fn profile_state(home: &Path) -> bool {
    home.join(".dsh").is_dir()
}

/// PIDs whose argv still contains the exact DSH web launch fragment. `pgrep`
/// itself and this test process are excluded, and each PID is re-checked with
/// `ps` so a shell wrapper that merely mentions the pattern is not reported.
fn dsh_web_pids() -> Vec<String> {
    let output = match Command::new("pgrep").arg("-f").arg(DSH_WEB_MATCH).output() {
        Ok(output) => output,
        Err(error) => return vec![format!("pgrep failed: {error}")],
    };
    if !output.status.success() {
        return Vec::new();
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    stdout
        .lines()
        .filter_map(|line| line.trim().parse::<u32>().ok())
        .filter(|pid| *pid != std::process::id())
        .filter_map(|pid| {
            let ps = Command::new("ps")
                .arg("-p")
                .arg(pid.to_string())
                .arg("-o")
                .arg("command=")
                .output()
                .ok()?;
            let command = String::from_utf8_lossy(&ps.stdout).trim().to_string();
            if command.is_empty()
                || command.contains("pgrep")
                || command.starts_with("ps ")
                || !command.contains(DSH_WEB_MATCH)
            {
                None
            } else {
                Some(format!("{pid}: {command}"))
            }
        })
        .collect()
}

async fn wait_ready(
    engine: &Engine,
    updates: &mut broadcast::Receiver<EngineUpdate>,
    started: Instant,
) -> Result<u128, String> {
    let deadline = tokio::time::Instant::now() + READY_TIMEOUT;
    loop {
        match engine.connection() {
            ConnectionState::Ready => return Ok(started.elapsed().as_millis()),
            ConnectionState::Disconnected | ConnectionState::Error => {
                return Err(format!(
                    "engine reported {:?}: {}",
                    engine.connection(),
                    engine.last_error().unwrap_or_else(|| "<no error text>".into())
                ));
            }
            ConnectionState::Connecting => {}
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!(
                "timed out after {READY_TIMEOUT:?} waiting for Ready (state={:?}, last_error={:?})",
                engine.connection(),
                engine.last_error()
            ));
        }
        match tokio::time::timeout_at(deadline, updates.recv()).await {
            Ok(Ok(_)) | Ok(Err(broadcast::error::RecvError::Lagged(_))) => {}
            Ok(Err(broadcast::error::RecvError::Closed)) => {
                return Err("engine update channel closed while connecting".into());
            }
            Err(_) => {
                return Err(format!(
                    "timed out after {READY_TIMEOUT:?} waiting for Ready (state={:?}, last_error={:?})",
                    engine.connection(),
                    engine.last_error()
                ));
            }
        }
    }
}

async fn wait_workspace_opened(
    updates: &mut broadcast::Receiver<EngineUpdate>,
    directory: &str,
) -> Result<String, String> {
    let deadline = tokio::time::Instant::now() + CREATE_TIMEOUT;
    loop {
        match tokio::time::timeout_at(deadline, updates.recv()).await {
            Ok(Ok(EngineUpdate::WorkspaceOpened { directory: opened, result }))
                if opened == directory =>
            {
                return result;
            }
            Ok(Ok(EngineUpdate::Error(message))) => {
                return Err(format!("engine error while creating the session: {message}"));
            }
            Ok(Ok(_)) | Ok(Err(broadcast::error::RecvError::Lagged(_))) => {}
            Ok(Err(broadcast::error::RecvError::Closed)) => {
                return Err("engine update channel closed while creating the session".into());
            }
            Err(_) => {
                return Err(format!(
                    "timed out after {CREATE_TIMEOUT:?} waiting for WorkspaceOpened"
                ));
            }
        }
    }
}

async fn wait_loaded(
    updates: &mut broadcast::Receiver<EngineUpdate>,
    session_id: &str,
) -> Result<(), String> {
    let deadline = tokio::time::Instant::now() + LOAD_TIMEOUT;
    loop {
        match tokio::time::timeout_at(deadline, updates.recv()).await {
            Ok(Ok(EngineUpdate::Session(id))) if id == session_id => return Ok(()),
            Ok(Ok(_)) | Ok(Err(broadcast::error::RecvError::Lagged(_))) => {}
            Ok(Err(broadcast::error::RecvError::Closed)) => {
                return Err("engine update channel closed while loading the session".into());
            }
            Err(_) => {
                return Err(format!(
                    "timed out after {LOAD_TIMEOUT:?} waiting for the session hydration update"
                ));
            }
        }
    }
}

async fn wait_catalog(
    updates: &mut broadcast::Receiver<EngineUpdate>,
    session_id: &str,
) -> Result<Option<ModelInfo>, String> {
    let deadline = tokio::time::Instant::now() + CATALOG_TIMEOUT;
    loop {
        match tokio::time::timeout_at(deadline, updates.recv()).await {
            Ok(Ok(EngineUpdate::Catalog { session_id: id, default_model, error, .. }))
                if id == session_id =>
            {
                if let Some(error) = error {
                    return Err(error);
                }
                return Ok(default_model);
            }
            Ok(Ok(_)) | Ok(Err(broadcast::error::RecvError::Lagged(_))) => {}
            Ok(Err(broadcast::error::RecvError::Closed)) => {
                return Err("engine update channel closed while loading the model catalog".into());
            }
            Err(_) => {
                return Err(format!(
                    "timed out after {CATALOG_TIMEOUT:?} waiting for the model catalog"
                ));
            }
        }
    }
}

#[derive(Clone, Default)]
struct Snapshot {
    text: String,
    model: Option<String>,
    provider: Option<String>,
    usage: Option<MessageUsage>,
    completed: bool,
    finish: Option<String>,
    error: Option<String>,
    phase: SessionPhase,
    streaming_text: bool,
}

fn snapshot(engine: &Engine, session_id: &str) -> Option<Snapshot> {
    let view = engine.view(session_id)?;
    Some(view.with_transcript(|transcript| {
        let mut snapshot = Snapshot { phase: transcript.phase(), ..Snapshot::default() };
        for message in transcript.messages() {
            if message.role == Role::Assistant {
                let mut text = String::new();
                let mut streaming = false;
                for part in &message.parts {
                    if let PartKind::Text { text: part_text, streaming: is_streaming } = &part.kind {
                        text.push_str(part_text);
                        if *is_streaming && !part_text.is_empty() {
                            streaming = true;
                        }
                    }
                }
                if !text.trim().is_empty() {
                    snapshot.text = text;
                    snapshot.model = message.model.clone();
                    snapshot.provider =
                        message.usage.as_deref().and_then(|usage| usage.provider.clone());
                    snapshot.usage = message.usage.as_deref().cloned();
                    snapshot.completed = message.completed_at.is_some();
                    snapshot.finish = message.finish.clone();
                    snapshot.error = message.error.clone();
                    snapshot.streaming_text = streaming;
                }
            }
        }
        snapshot
    }))
}

fn notices(engine: &Engine, session_id: &str) -> Vec<String> {
    let Some(view) = engine.view(session_id) else {
        return Vec::new();
    };
    view.with_transcript(|transcript| {
        transcript
            .messages()
            .iter()
            .filter(|message| message.role == Role::System)
            .flat_map(|message| message.parts.iter())
            .filter_map(|part| match &part.kind {
                PartKind::Text { text, .. } => Some(text.clone()),
                _ => None,
            })
            .filter(|text| !text.trim().is_empty())
            .collect()
    })
}

fn has_ok(text: &str) -> bool {
    text.to_lowercase().contains("ok")
}

/// Wait for the assistant text, the turn terminal state, and a usage record.
/// Returns the times at which the first text and the terminal state were
/// observed. `report` accumulates the evidence.
async fn wait_turn(
    engine: &Engine,
    updates: &mut broadcast::Receiver<EngineUpdate>,
    session_id: &str,
    prompt_at: Instant,
    report: &mut Report,
) -> Result<(), String> {
    let deadline = tokio::time::Instant::now() + TURN_TIMEOUT;
    let mut first_text: Option<Instant> = None;
    let mut turn_end: Option<Instant> = None;
    let mut saw_assistant = false;
    let mut error_seen: Option<String> = None;

    loop {
        if let Some(snapshot) = snapshot(engine, session_id) {
            if snapshot.phase == SessionPhase::Busy {
                report.saw_busy = true;
            }
            if snapshot.streaming_text {
                report.saw_streaming_text = true;
            }
            if first_text.is_none() && !snapshot.text.trim().is_empty() {
                first_text = Some(Instant::now());
                report.first_text_ms = Some(prompt_at.elapsed().as_millis());
            }
            if has_ok(&snapshot.text) {
                saw_assistant = true;
                report.assistant_text = Some(snapshot.text.clone());
                report.assistant_model = snapshot.model.clone();
                report.assistant_provider = snapshot.provider.clone();
                report.message_usage = snapshot.usage.clone();
                if snapshot.completed
                    && snapshot.finish.is_some()
                    && snapshot.phase == SessionPhase::Idle
                    && turn_end.is_none()
                {
                    turn_end = Some(Instant::now());
                    report.turn_end_ms = Some(prompt_at.elapsed().as_millis());
                }
                if let Some(error) = snapshot.error.clone() {
                    error_seen = Some(error);
                }
            }
            if snapshot.phase == SessionPhase::Error {
                error_seen.get_or_insert_with(|| {
                    format!(
                        "transcript phase Error (assistant error={:?}, finish={:?})",
                        snapshot.error, snapshot.finish
                    )
                });
            }
        }

        if let Some(usage) = engine.usage(session_id) {
            report.engine_usage = Some(usage);
        }

        if saw_assistant && turn_end.is_some() && report.engine_usage.is_some_and(|u| u.total_tokens() > 0) {
            return Ok(());
        }
        if let Some(error) = error_seen {
            return Err(error);
        }
        if tokio::time::Instant::now() >= deadline {
            let state = snapshot(engine, session_id);
            return Err(format!(
                "timed out after {TURN_TIMEOUT:?} (assistant_ok={saw_assistant}, turn_end={}, usage={:?}, phase={:?}, text={:?}, last_error={:?})",
                turn_end.is_some(),
                report.engine_usage,
                state.as_ref().map(|snapshot| snapshot.phase),
                state.as_ref().map(|snapshot| snapshot.text.clone()),
                engine.last_error()
            ));
        }

        match tokio::time::timeout(POLL, updates.recv()).await {
            Ok(Ok(EngineUpdate::SessionSettled { .. })) => report.saw_settled_update = true,
            Ok(Ok(EngineUpdate::PermissionAsked(_))) => report.permission_events += 1,
            Ok(Ok(EngineUpdate::Error(message))) => {
                report.last_error.get_or_insert_with(|| message.clone());
            }
            Ok(Ok(_)) | Ok(Err(broadcast::error::RecvError::Lagged(_))) => {}
            Ok(Err(broadcast::error::RecvError::Closed)) => {
                return Err("engine update channel closed while waiting for the turn".into());
            }
            Err(_) => {}
        }
    }
}

async fn drive(report: &mut Report) -> bool {
    // --- preconditions -----------------------------------------------------
    let dsh = match dsh_from_path() {
        Ok(path) => path,
        Err(error) => {
            report.fail("preconditions", error);
            return false;
        }
    };
    let Some(home) = dirs::home_dir() else {
        report.fail("preconditions", "could not resolve the home directory");
        return false;
    };
    if !profile_state(&home) {
        report.fail(
            "preconditions",
            format!(
                "no DSH profile at {}/.dsh; run `dsh --version` once to create it",
                home.display()
            ),
        );
        return false;
    }
    // The engine's DSH child inherits the environment. The task requires the
    // shared `~/.dsh`, so refuse any other `DSH_HOME` and any agent override.
    if let Some(value) = std::env::var_os("DSH_HOME") {
        let configured = PathBuf::from(value);
        let expected = home.join(".dsh");
        let same = match (
            std::fs::canonicalize(&configured),
            std::fs::canonicalize(&expected),
        ) {
            (Ok(configured), Ok(expected)) => configured == expected,
            _ => configured == expected,
        };
        if !same {
            report.fail(
                "preconditions",
                format!(
                    "DSH_HOME={} is not the shared profile {}; unset it",
                    configured.display(),
                    expected.display()
                ),
            );
            return false;
        }
    }
    if std::env::var_os("DSH_AGENTS_HOME").is_some() {
        report.fail(
            "preconditions",
            "DSH_AGENTS_HOME is set; this live test must use the shared ~/.dsh discovery",
        );
        return false;
    }
    report.dsh_version = vela_engine::harness::installed_version_at(&dsh).await;
    report.preexisting = dsh_web_pids();
    report.pass(
        "preconditions",
        format!(
            "dsh={} version={:?} shared_profile={}/.dsh preexisting_web_children={:?}",
            dsh.display(),
            report.dsh_version,
            home.display(),
            report.preexisting
        ),
    );

    // --- isolated Vela data dir + settings selection -----------------------
    if let Err(error) = std::fs::remove_dir_all(SCRATCH_ROOT)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        report.fail(
            "isolated data dir",
            format!("could not clear {SCRATCH_ROOT}: {error}"),
        );
        return false;
    }
    let workspace = PathBuf::from(SCRATCH_ROOT).join("workspace");
    if let Err(error) = std::fs::create_dir_all(&workspace) {
        report.fail(
            "isolated data dir",
            format!("could not create the workspace {}: {error}", workspace.display()),
        );
        return false;
    }
    let temp = match tempfile::Builder::new()
        .prefix("data-")
        .tempdir_in(SCRATCH_ROOT)
    {
        Ok(temp) => temp,
        Err(error) => {
            report.fail(
                "isolated data dir",
                format!("could not create a scratch profile under {SCRATCH_ROOT}: {error}"),
            );
            return false;
        }
    };
    let data_dir = temp.path().to_path_buf();
    if let Err(error) = std::fs::write(
        data_dir.join("settings.json"),
        json!({"schema_version": 3, "harness": "deepseek"}).to_string(),
    ) {
        report.fail(
            "settings selection",
            format!("could not write settings.json: {error}"),
        );
        return false;
    }
    report.pass(
        "settings selection",
        format!("{}/settings.json sets harness=deepseek", data_dir.display()),
    );

    // --- spawn + connect ---------------------------------------------------
    let started = Instant::now();
    let engine = Engine::spawn(
        EngineConfig {
            data_dir: Some(data_dir.clone()),
            // Nothing named `opencode` may be launched by a probe.
            opencode_binary: Some(data_dir.join("missing-opencode")),
            dsh_binary: Some(dsh.clone()),
            ..Default::default()
        },
        &tokio::runtime::Handle::current(),
    );
    let mut live = Live { engine: Some(engine), temp: Some(temp) };
    let engine = live.engine();
    let mut updates = engine.subscribe();

    if engine.settings().harness != "deepseek" {
        report.fail(
            "settings selection",
            format!(
                "engine loaded harness={:?}, expected \"deepseek\"",
                engine.settings().harness
            ),
        );
    }

    match wait_ready(engine, &mut updates, started).await {
        Ok(ms) => {
            report.connect_ms = Some(ms);
            report.pass(
                "connect",
                format!(
                    "ConnectionState::Ready in {ms} ms (endpoint={:?}, last_error={:?})",
                    engine.endpoint(),
                    engine.last_error()
                ),
            );
        }
        Err(error) => {
            report.fail("connect", error);
            report.protocol_drift = engine.protocol_drift();
            report.last_error = engine.last_error();
            let shutdown = live.finish().await;
            report.shutdown_ms = Some(shutdown.as_millis());
            report.leftovers = dsh_web_pids();
            return false;
        }
    }

    // --- session create + hydrate -----------------------------------------
    let directory = workspace.to_string_lossy().to_string();
    engine.open_directory(directory.clone());
    let session_id = match wait_workspace_opened(&mut updates, &directory).await {
        Ok(id) => id,
        Err(error) => {
            report.fail("session create", error);
            report.protocol_drift = engine.protocol_drift();
            report.last_error = engine.last_error();
            let shutdown = live.finish().await;
            report.shutdown_ms = Some(shutdown.as_millis());
            report.leftovers = dsh_web_pids();
            return false;
        }
    };
    report.session_id = Some(session_id.clone());
    report.pass(
        "session create",
        format!("session/create cwd={directory} -> {session_id}"),
    );

    match wait_loaded(&mut updates, &session_id).await {
        Ok(()) => {
            if let Some(error) = engine.last_error() {
                report.fail(
                    "session hydrate",
                    format!("history hydration failed before the prompt: {error}"),
                );
                report.protocol_drift = engine.protocol_drift();
                report.last_error = engine.last_error();
                let shutdown = live.finish().await;
                report.shutdown_ms = Some(shutdown.as_millis());
                report.leftovers = dsh_web_pids();
                return false;
            }
            report.pass("session hydrate", "engine loaded the empty session transcript");
        }
        Err(error) => {
            report.fail("session hydrate", error);
            report.protocol_drift = engine.protocol_drift();
            report.last_error = engine.last_error();
            let shutdown = live.finish().await;
            report.shutdown_ms = Some(shutdown.as_millis());
            report.leftovers = dsh_web_pids();
            return false;
        }
    }

    // --- profile default model (read-only catalog probe) -------------------
    engine.load_catalog(session_id.clone());
    match wait_catalog(&mut updates, &session_id).await {
        Ok(default_model) => {
            report.default_model = default_model;
            report.pass(
                "model catalog",
                format!(
                    "profile default model: {}",
                    report
                        .default_model
                        .as_ref()
                        .map(|model| format!("{}/{}", model.provider_id, model.id))
                        .unwrap_or_else(|| "<none>".into())
                ),
            );
        }
        Err(error) => {
            report.catalog_error = Some(error.clone());
            report.note("model catalog", format!("could not read the default model: {error}"));
        }
    }

    // --- exactly one prompt ------------------------------------------------
    let prompt_at = Instant::now();
    engine.prompt(session_id.clone(), PROMPT);
    report.pass(
        "prompt",
        format!("sent exactly one prompt: {PROMPT:?} (no tools, no attachments)"),
    );

    let wait_result = wait_turn(engine, &mut updates, &session_id, prompt_at, report).await;
    report.notices = notices(engine, &session_id);
    report.permission_events += engine.permissions(&session_id).len();
    report.protocol_drift = engine.protocol_drift();
    report.last_error = engine.last_error();

    match wait_result {
        Ok(()) => {
            report.pass(
                "turn",
                format!(
                    "assistant text, terminal state and usage observed in {} ms",
                    report.turn_end_ms.unwrap_or_default()
                ),
            );
        }
        Err(error) => {
            report.prompt_error = Some(error.clone());
            report.fail("turn", error);
        }
    }

    // The transcript assertion is deliberately explicit: the engine's exposed
    // conversation must contain the assistant's answer.
    let transcript_text = report.assistant_text.clone();
    if transcript_text.as_deref().is_some_and(has_ok) {
        report.pass(
            "transcript assertion",
            format!("engine transcript contains assistant text {transcript_text:?}"),
        );
    } else {
        report.fail(
            "transcript assertion",
            format!("engine transcript has no assistant text containing \"ok\" (got {transcript_text:?})"),
        );
    }

    // --- teardown ----------------------------------------------------------
    let shutdown = live.finish().await;
    report.shutdown_ms = Some(shutdown.as_millis());
    let after = dsh_web_pids();
    let new_children: Vec<_> = after
        .iter()
        .filter(|child| !report.preexisting.contains(child))
        .cloned()
        .collect();
    report.leftovers = after;
    if new_children.is_empty() {
        report.pass(
            "teardown",
            format!(
                "shutdown_and_wait returned in {} ms; no new dsh --profile web child",
                shutdown.as_millis()
            ),
        );
    } else {
        report.fail(
            "teardown",
            format!(
                "shutdown_and_wait returned in {} ms but dsh children remain: {}",
                shutdown.as_millis(),
                new_children.join(" | ")
            ),
        );
    }

    match live.cleanup_scratch() {
        Ok(()) => report.pass("cleanup", format!("removed {SCRATCH_ROOT} and its workspace")),
        Err(error) => report.fail("cleanup", error),
    }

    report.failures().is_empty()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "spends one real DSH turn; set VELA_DSH_LIVE_PROMPT=1 to run"]
async fn one_real_prompt_reaches_the_engine_transcript() {
    if !live_requested() {
        eprintln!(
            "[dsh-prompt] skipped: set {LIVE_ENV}=1 and run with --ignored to spend one real turn"
        );
        return;
    }
    let mut report = Report::default();
    let _ = drive(&mut report).await;
    report.print();
    let failures = report.failures();
    assert!(
        failures.is_empty(),
        "[dsh-prompt] {} step(s) failed:\n{}",
        failures.len(),
        failures
            .iter()
            .map(|step| format!("  - {}: {}", step.name, step.detail))
            .collect::<Vec<_>>()
            .join("\n")
    );
}
