//! Live engine-level proof against the installed DeepSeek Harness.
//!
//! This test drives the real product path end to end:
//!
//! ```text
//! isolated settings.json { harness: "deepseek" }
//!   -> Engine::spawn -> RuntimeRegistry::connect -> dsh --profile web
//!   -> authenticated mux + session list
//!   -> Engine::shutdown_and_wait -> child reaped
//! ```
//!
//! It is ignored by default and additionally requires `VELA_DSH_LIVE=1`; the
//! ordinary `cargo test` never launches the host. The engine deliberately
//! shares the user's real `~/.dsh` (explicitly approved for this test) while
//! every Vela-owned byte lives under `/tmp/vela-dsh-live/`. The test never
//! creates a session, never sends a prompt and never reads credentials: a
//! prompt would spend tokens and mutate the user's session store.
//!
//! Run with:
//!
//! ```sh
//! export PATH="$HOME/.cargo/bin:$PATH"
//! source scripts/build-env.sh
//! VELA_DSH_LIVE=1 cargo test -p vela-engine --test dsh_live -- --ignored --nocapture
//! ```

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime};

use serde_json::json;
use tokio::sync::broadcast;
use vela_core::runtime::{RuntimeCapabilities, RuntimeId};
use vela_engine::{ConnectionState, Engine, EngineConfig, EngineUpdate};

const LIVE_ENV: &str = "VELA_DSH_LIVE";
const SCRATCH_ROOT: &str = "/tmp/vela-dsh-live";
/// Exact argv fragment the adapter uses, and the fragment the task asks us to
/// prove is gone after teardown.
const DSH_WEB_MATCH: &str = "profile web --no-open --port 0";

struct Step {
    name: &'static str,
    /// `Some(true)` passed, `Some(false)` failed, `None` was deliberately
    /// skipped (for example the token-spending prompt step).
    ok: Option<bool>,
    detail: String,
}

#[derive(Default)]
struct Report {
    steps: Vec<Step>,
    connect_ms: Option<u128>,
    shutdown_ms: Option<u128>,
    version: Option<String>,
    sessions: Option<usize>,
    opencode_hits: usize,
    leftovers: Vec<String>,
    web_profile_before: bool,
    web_profile_after: bool,
    web_profile_mtime_changed: bool,
}

impl Report {
    fn pass(&mut self, name: &'static str, detail: impl Into<String>) {
        self.steps.push(Step {
            name,
            ok: Some(true),
            detail: detail.into(),
        });
    }

    fn fail(&mut self, name: &'static str, detail: impl Into<String>) {
        self.steps.push(Step {
            name,
            ok: Some(false),
            detail: detail.into(),
        });
    }

    fn skip(&mut self, name: &'static str, detail: impl Into<String>) {
        self.steps.push(Step {
            name,
            ok: None,
            detail: detail.into(),
        });
    }

    fn failures(&self) -> Vec<&Step> {
        self.steps
            .iter()
            .filter(|step| step.ok == Some(false))
            .collect()
    }

    fn print(&self) {
        println!("[dsh-live] ---- steps ----");
        for step in &self.steps {
            println!(
                "[dsh-live] {} {}: {}",
                match step.ok {
                    Some(true) => "PASS",
                    Some(false) => "FAIL",
                    None => "SKIP",
                },
                step.name,
                step.detail
            );
        }
        println!("[dsh-live] ---- summary ----");
        println!(
            "[dsh-live] connect latency: {}",
            self.connect_ms
                .map(|ms| format!("{ms} ms"))
                .unwrap_or_else(|| "not reached".into())
        );
        println!(
            "[dsh-live] shutdown latency: {}",
            self.shutdown_ms
                .map(|ms| format!("{ms} ms"))
                .unwrap_or_else(|| "not reached".into())
        );
        println!(
            "[dsh-live] DSH version reported: {}",
            self.version.as_deref().unwrap_or("<none>")
        );
        println!(
            "[dsh-live] sessions listed: {}",
            self.sessions
                .map(|n| n.to_string())
                .unwrap_or_else(|| "not reached".into())
        );
        println!(
            "[dsh-live] ~/.dsh/profiles/web before={} after={} mtime_changed={}",
            self.web_profile_before, self.web_profile_after, self.web_profile_mtime_changed
        );
        println!(
            "[dsh-live] OpenCode service connections observed: {}",
            self.opencode_hits
        );
        if self.leftovers.is_empty() {
            println!("[dsh-live] dsh --profile web child after shutdown: none");
        } else {
            println!(
                "[dsh-live] dsh --profile web child after shutdown: {}",
                self.leftovers.join(" | ")
            );
        }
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

    /// Explicit teardown so the caller can inspect the child-less state.
    async fn finish(&mut self) -> Duration {
        let Some(engine) = self.engine.take() else {
            return Duration::ZERO;
        };
        let started = Instant::now();
        match tokio::time::timeout(Duration::from_secs(30), engine.shutdown_and_wait()).await {
            Ok(()) => {}
            Err(_) => eprintln!("[dsh-live] engine shutdown timed out after 30s"),
        }
        started.elapsed()
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        if let Some(engine) = self.engine.take() {
            engine.shutdown();
            // The original runtime's worker threads drive teardown while this
            // helper thread waits, so this is safe from inside async Drop.
            let _ = std::thread::spawn(move || {
                let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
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
        // Best effort: remove only the empty scratch root, never `~/.dsh`.
        let _ = std::fs::remove_dir(SCRATCH_ROOT);
    }
}

fn live_requested() -> bool {
    std::env::var(LIVE_ENV).as_deref() == Ok("1")
}

/// Resolve the launcher exactly like `vela_engine::harness`: `VELA_DSH_BINARY`
/// first, then `PATH` and the Homebrew fallbacks.
fn resolve_dsh() -> Result<PathBuf, String> {
    if let Some(path) = std::env::var_os("VELA_DSH_BINARY") {
        let path = PathBuf::from(path);
        if path.is_file() {
            return Ok(path);
        }
        return Err(format!(
            "VELA_DSH_BINARY={} does not point at an executable file",
            path.display()
        ));
    }
    let found = vela_engine::harness::executable();
    if found.is_file() {
        return Ok(found);
    }
    Err(format!(
        "no dsh launcher found (looked for {}); install DeepSeek Harness or set VELA_DSH_BINARY",
        found.display()
    ))
}

fn profile_state(home: &Path) -> (bool, Option<SystemTime>) {
    match std::fs::metadata(home.join(".dsh").join("profiles").join("web")) {
        Ok(metadata) => (true, metadata.modified().ok()),
        Err(_) => (false, None),
    }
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
        // pgrep exits 1 when nothing matched.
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
    timeout: Duration,
) -> Result<u128, String> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        match engine.connection() {
            ConnectionState::Ready => return Ok(started.elapsed().as_millis()),
            ConnectionState::Disconnected | ConnectionState::Error => {
                return Err(format!(
                    "engine reported {:?}: {}",
                    engine.connection(),
                    engine
                        .last_error()
                        .unwrap_or_else(|| "<no error text>".into())
                ));
            }
            ConnectionState::Connecting => {}
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return Err(format!(
                "timed out after {timeout:?} waiting for ConnectionState::Ready (state={:?}, last_error={:?})",
                engine.connection(),
                engine.last_error()
            ));
        }
        match tokio::time::timeout_at(deadline, updates.recv()).await {
            Ok(Ok(_)) => {}
            Ok(Err(broadcast::error::RecvError::Lagged(_))) => {}
            Ok(Err(broadcast::error::RecvError::Closed)) => {
                return Err("engine update channel closed while connecting".into());
            }
            Err(_) => {
                return Err(format!(
                    "timed out after {timeout:?} waiting for ConnectionState::Ready (state={:?}, last_error={:?})",
                    engine.connection(),
                    engine.last_error()
                ));
            }
        }
    }
}

async fn runtime_info(
    engine: &Engine,
    updates: &mut broadcast::Receiver<EngineUpdate>,
    request_id: u64,
) -> Result<(Option<String>, RuntimeCapabilities), String> {
    engine.load_runtime_info(request_id);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        match tokio::time::timeout_at(deadline, updates.recv()).await {
            Ok(Ok(EngineUpdate::RuntimeInfo {
                request_id: answered,
                cli_version,
                capabilities,
            })) if answered == request_id => return Ok((cli_version, capabilities)),
            Ok(Ok(_)) | Ok(Err(broadcast::error::RecvError::Lagged(_))) => {}
            Ok(Err(broadcast::error::RecvError::Closed)) => {
                return Err("engine update channel closed during runtime info".into());
            }
            Err(_) => return Err("timed out waiting for RuntimeInfo".into()),
        }
    }
}

async fn harness_info(
    engine: &Engine,
    updates: &mut broadcast::Receiver<EngineUpdate>,
    request_id: u64,
) -> Result<Option<String>, String> {
    engine.load_harness_info(request_id);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        match tokio::time::timeout_at(deadline, updates.recv()).await {
            Ok(Ok(EngineUpdate::HarnessInfo {
                request_id: answered,
                version,
            })) if answered == request_id => return Ok(version),
            Ok(Ok(_)) | Ok(Err(broadcast::error::RecvError::Lagged(_))) => {}
            Ok(Err(broadcast::error::RecvError::Closed)) => {
                return Err("engine update channel closed during harness info".into());
            }
            Err(_) => return Err("timed out waiting for HarnessInfo".into()),
        }
    }
}

/// Wait for one completed engine `list_sessions` pass. The engine emits
/// `Sessions` on success and a `Could not list sessions` error otherwise.
async fn wait_sessions(
    engine: &Engine,
    updates: &mut broadcast::Receiver<EngineUpdate>,
    timeout: Duration,
) -> Result<usize, String> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        match tokio::time::timeout_at(deadline, updates.recv()).await {
            Ok(Ok(EngineUpdate::Sessions)) => return Ok(engine.sessions().len()),
            Ok(Ok(EngineUpdate::Error(message))) if message.contains("list sessions") => {
                return Err(message);
            }
            Ok(Ok(_)) | Ok(Err(broadcast::error::RecvError::Lagged(_))) => {}
            Ok(Err(broadcast::error::RecvError::Closed)) => {
                return Err("engine update channel closed while listing sessions".into());
            }
            Err(_) => {
                return Err(format!(
                    "timed out after {timeout:?} waiting for the engine session list"
                ));
            }
        }
    }
}

async fn drive() -> Report {
    let mut report = Report::default();

    // --- preconditions -----------------------------------------------------
    let dsh = match resolve_dsh() {
        Ok(path) => path,
        Err(error) => {
            report.fail("preconditions", error);
            return report;
        }
    };
    let Some(home) = dirs::home_dir() else {
        report.fail("preconditions", "could not resolve the home directory");
        return report;
    };
    if !home.join(".dsh").is_dir() {
        report.fail(
            "preconditions",
            format!(
                "no DSH profile at {}/.dsh; run `dsh --version` once to create it",
                home.display()
            ),
        );
        return report;
    }
    // The engine's DSH child inherits the environment. `DSH_HOME` is allowed
    // only when it is the real `~/.dsh` root this test was asked to exercise;
    // any other value would silently swap in an isolated profile.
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
                    "DSH_HOME={} is not the real profile {}; unset it or point it at the user's ~/.dsh",
                    configured.display(),
                    expected.display()
                ),
            );
            return report;
        }
    }
    if std::env::var_os("DSH_AGENTS_HOME").is_some() {
        report.fail(
            "preconditions",
            "DSH_AGENTS_HOME is set; this live test must use the real ~/.dsh agent discovery",
        );
        return report;
    }

    let (web_profile_before, web_mtime_before) = profile_state(&home);
    report.web_profile_before = web_profile_before;

    // --- isolated Vela data dir + settings selection -----------------------
    if let Err(error) = std::fs::create_dir_all(SCRATCH_ROOT) {
        report.fail(
            "isolated data dir",
            format!("could not create {SCRATCH_ROOT}: {error}"),
        );
        return report;
    }
    let temp = match tempfile::Builder::new()
        .prefix("run-")
        .tempdir_in(SCRATCH_ROOT)
    {
        Ok(temp) => temp,
        Err(error) => {
            report.fail(
                "isolated data dir",
                format!("could not create a scratch profile under {SCRATCH_ROOT}: {error}"),
            );
            return report;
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
        return report;
    }
    report.pass(
        "settings selection",
        format!("{}/settings.json sets harness=deepseek", data_dir.display()),
    );

    // A poisoned OpenCode registration: any OpenCode discovery or connection
    // would hit this listener and be counted.
    let listener = match tokio::net::TcpListener::bind(("127.0.0.1", 0)).await {
        Ok(listener) => listener,
        Err(error) => {
            report.fail(
                "OpenCode isolation",
                format!("could not bind the OpenCode probe listener: {error}"),
            );
            return report;
        }
    };
    let address = match listener.local_addr() {
        Ok(address) => address,
        Err(error) => {
            report.fail(
                "OpenCode isolation",
                format!("listener has no address: {error}"),
            );
            return report;
        }
    };
    let hits = Arc::new(AtomicUsize::new(0));
    let accept_hits = hits.clone();
    let accept_task = tokio::spawn(async move {
        while listener.accept().await.is_ok() {
            accept_hits.fetch_add(1, Ordering::SeqCst);
        }
    });
    let service_file = data_dir.join("opencode").join("service.json");
    if let Some(parent) = service_file.parent()
        && let Err(error) = std::fs::create_dir_all(parent)
    {
        report.fail(
            "OpenCode isolation",
            format!("could not create the service file directory: {error}"),
        );
        accept_task.abort();
        return report;
    }
    if let Err(error) = std::fs::write(
        &service_file,
        json!({
            "url": format!("http://{address}"),
            "pid": std::process::id(),
            "version": "2.1.4"
        })
        .to_string(),
    ) {
        report.fail(
            "OpenCode isolation",
            format!("could not write the service registration: {error}"),
        );
        accept_task.abort();
        return report;
    }

    // --- spawn + connect ---------------------------------------------------
    let started = Instant::now();
    let engine = Engine::spawn(
        EngineConfig {
            data_dir: Some(data_dir.clone()),
            service_file: Some(service_file),
            // Nothing named `opencode` may be launched by the version probe.
            opencode_binary: Some(data_dir.join("missing-opencode")),
            dsh_binary: Some(dsh.clone()),
            ..Default::default()
        },
        &tokio::runtime::Handle::current(),
    );
    let mut live = Live {
        engine: Some(engine),
        temp: Some(temp),
    };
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

    let connected = match wait_ready(engine, &mut updates, started, Duration::from_secs(150)).await
    {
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
            true
        }
        Err(error) => {
            report.fail("connect", error);
            false
        }
    };

    if connected {
        // --- capabilities --------------------------------------------------
        match runtime_info(engine, &mut updates, 9001).await {
            Ok((cli_version, capabilities)) => {
                let expected = RuntimeCapabilities::deepseek();
                let enabled =
                    capabilities.models && capabilities.permissions && capabilities.session_resume;
                let disabled = !capabilities.tui
                    && !capabilities.steering
                    && !capabilities.provider_credentials
                    && !capabilities.attachments
                    && !capabilities.commands
                    && !capabilities.agents
                    && !capabilities.session_fork;
                if capabilities == expected && enabled && disabled {
                    report.pass(
                        "capabilities",
                        format!(
                            "DSH manifest: models/permissions/session_resume=true; tui/steering/provider_credentials=false ({capabilities:?})"
                        ),
                    );
                } else {
                    report.fail(
                        "capabilities",
                        format!(
                            "expected {expected:?}, got {capabilities:?} (enabled={enabled}, disabled={disabled})"
                        ),
                    );
                }
                if let Some(version) = cli_version {
                    report.pass(
                        "runtime info",
                        format!("OpenCode CLI probe (OpenCode is not selected): {version}"),
                    );
                }
            }
            Err(error) => report.fail("capabilities", error),
        }

        // --- DSH version (engine Settings probe) ---------------------------
        match harness_info(engine, &mut updates, 9002).await {
            Ok(Some(version)) => {
                report.version = Some(version.clone());
                let direct = vela_engine::harness::installed_version_at(&dsh).await;
                if direct.as_deref() == Some(version.as_str()) {
                    report.pass(
                        "dsh version",
                        format!("engine reported {version} (matches `dsh --version`)"),
                    );
                } else {
                    report.fail(
                        "dsh version",
                        format!(
                            "engine reported {version:?} but {} reported {direct:?}",
                            dsh.display()
                        ),
                    );
                }
            }
            Ok(None) => report.fail(
                "dsh version",
                format!(
                    "engine reported no DSH version; `dsh --version` via {}",
                    dsh.display()
                ),
            ),
            Err(error) => report.fail("dsh version", error),
        }

        // --- engine-level list_sessions ------------------------------------
        // The connect path already issued one list. Drain any updates it left
        // behind, then issue an explicit refresh so a pass cannot come from a
        // stale notification.
        while updates.try_recv().is_ok() {}
        engine.refresh_sessions();
        match wait_sessions(engine, &mut updates, Duration::from_secs(60)).await {
            Ok(count) => {
                report.sessions = Some(count);
                let sessions = engine.sessions();
                let wrong_runtime: Vec<_> = sessions
                    .iter()
                    .filter(|session| session.runtime != RuntimeId::DeepSeek)
                    .map(|session| format!("{}={:?}", session.id, session.runtime))
                    .collect();
                if let Some(error) = engine.last_error() {
                    report.fail(
                        "list_sessions",
                        format!(
                            "returned {count} session(s) but the engine last_error is {error:?}"
                        ),
                    );
                } else if !wrong_runtime.is_empty() {
                    report.fail(
                        "list_sessions",
                        format!(
                            "returned {count} session(s) with non-DeepSeek runtime tags: {}",
                            wrong_runtime.join(", ")
                        ),
                    );
                } else if engine.endpoint().is_some() {
                    report.fail(
                        "list_sessions",
                        format!(
                            "returned {count} session(s) but the engine published an OpenCode endpoint {:?}",
                            engine.endpoint()
                        ),
                    );
                } else {
                    report.pass(
                        "list_sessions",
                        format!(
                            "engine listed {count} session(s) without error; all tagged deepseek; no OpenCode endpoint"
                        ),
                    );
                }
            }
            Err(error) => report.fail("list_sessions", error),
        }

        // --- prompt / events (deliberately skipped) -----------------------
        report.skip(
            "create/prompt/events",
            "a real prompt would spend tokens and add a session to ~/.dsh; connect/list/teardown is the requested proof",
        );

        // Prove the teardown detector is not vacuous: the exact child must be
        // visible now, then absent after `shutdown_and_wait`.
        let live_pids = dsh_web_pids();
        if live_pids.len() == 1 {
            report.pass(
                "teardown detector",
                format!("connected child detected before shutdown: {}", live_pids[0]),
            );
        } else {
            report.fail(
                "teardown detector",
                format!(
                    "expected exactly one connected dsh child before shutdown, found {}: {}",
                    live_pids.len(),
                    if live_pids.is_empty() {
                        "<none>".to_string()
                    } else {
                        live_pids.join(" | ")
                    }
                ),
            );
        }

        // Capture before teardown: DSH publishes no OpenCode endpoint.
        if engine.endpoint().is_some() {
            report.fail(
                "OpenCode isolation",
                format!(
                    "engine exposed an OpenCode endpoint {:?}",
                    engine.endpoint()
                ),
            );
        }
    }

    // --- teardown ----------------------------------------------------------
    let shutdown = live.finish().await;
    report.shutdown_ms = Some(shutdown.as_millis());
    let leftover = dsh_web_pids();
    report.leftovers = leftover.clone();
    if leftover.is_empty() {
        report.pass(
            "teardown",
            format!(
                "shutdown_and_wait returned in {} ms; no matching dsh child",
                shutdown.as_millis()
            ),
        );
    } else {
        report.fail(
            "teardown",
            format!(
                "shutdown_and_wait returned in {} ms but dsh children remain: {}",
                shutdown.as_millis(),
                leftover.join(" | ")
            ),
        );
    }

    accept_task.abort();
    report.opencode_hits = hits.load(Ordering::SeqCst);
    if report.opencode_hits == 0 {
        report.pass(
            "OpenCode isolation",
            "the poisoned OpenCode service registration received 0 connections",
        );
    } else {
        report.fail(
            "OpenCode isolation",
            format!(
                "the engine contacted the OpenCode service {} time(s) despite harness=deepseek",
                report.opencode_hits
            ),
        );
    }

    let (web_profile_after, web_mtime_after) = profile_state(&home);
    report.web_profile_after = web_profile_after;
    report.web_profile_mtime_changed = web_mtime_before != web_mtime_after;
    report.pass(
        "~/.dsh profile observation",
        format!(
            "profiles/web before={} after={} (mtime_changed={})",
            web_profile_before, web_profile_after, report.web_profile_mtime_changed
        ),
    );

    report
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "launches the installed dsh against ~/.dsh; set VELA_DSH_LIVE=1 to run"]
async fn engine_settings_select_real_dsh_and_tear_down_cleanly() {
    if !live_requested() {
        eprintln!(
            "[dsh-live] skipped: set {LIVE_ENV}=1 and run with --ignored to exercise the real DSH engine path"
        );
        return;
    }
    let report = drive().await;
    report.print();
    let failures = report.failures();
    assert!(
        failures.is_empty(),
        "[dsh-live] {} step(s) failed:\n{}",
        failures.len(),
        failures
            .iter()
            .map(|step| format!("  - {}: {}", step.name, step.detail))
            .collect::<Vec<_>>()
            .join("\n")
    );
}
