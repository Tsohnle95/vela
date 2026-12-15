//! Supervised `dsh --profile web` child process.
//!
//! DSH prints its authenticated URL on stdout once the web listener is ready:
//!
//! ```text
//! dsh web: http://127.0.0.1:PORT/?token=…
//! ```
//!
//! [`DshProcess`] spawns the child, waits for that line, keeps a bounded stderr
//! tail for diagnostics, and terminates the child with `SIGTERM`.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::task::JoinHandle;
use url::Url;

use crate::error::DshError;

/// Host, port, and launch token parsed from the readiness line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DshEndpoint {
    /// The URL exactly as printed, including `/?token=…`.
    pub url: Url,
    /// The one-shot launch token used by `/connect`.
    pub token: String,
}

impl DshEndpoint {
    /// Origin plus root path, without the launch token query.
    pub fn base_url(&self) -> Url {
        let mut base = self.url.clone();
        base.set_query(None);
        base.set_fragment(None);
        base
    }

    /// The mux WebSocket URL (`/api/remote.mux`).
    pub fn ws_mux_url(&self) -> Result<Url, DshError> {
        let mut url = self.base_url();
        let scheme = match url.scheme() {
            "http" => "ws",
            "https" => "wss",
            other => {
                return Err(DshError::protocol(format!(
                    "readiness URL has unsupported scheme {other:?}"
                )));
            }
        };
        url.set_scheme(scheme)
            .map_err(|_| DshError::protocol("could not build the mux WebSocket URL"))?;
        url.set_path("/api/remote.mux");
        url.set_query(None);
        Ok(url)
    }
}

impl std::fmt::Display for DshEndpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.url.as_str())
    }
}

/// Configuration for [`DshProcess::spawn`].
#[derive(Clone, Debug)]
pub struct DshProcessConfig {
    /// `dsh` launcher or a path to one.
    pub binary: PathBuf,
    /// `--profile` value. DSH's web profile is `web`.
    pub profile: String,
    /// `--port`; `0` lets the OS choose.
    pub port: u16,
    /// Extra arguments appended after the fixed launch arguments.
    pub extra_args: Vec<OsString>,
    /// Extra environment variables for the child.
    pub env: Vec<(OsString, OsString)>,
    /// Optional child working directory.
    pub working_directory: Option<PathBuf>,
    /// How long to wait for the readiness line.
    pub readiness_timeout: Duration,
    /// Maximum bytes retained from stderr for early-exit diagnostics.
    pub stderr_tail_bytes: usize,
    /// How long `SIGTERM` gets before `SIGKILL`.
    pub shutdown_timeout: Duration,
}

impl Default for DshProcessConfig {
    fn default() -> Self {
        let binary = std::env::var_os("VELA_DSH_BINARY")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("dsh"));
        Self {
            binary,
            profile: "web".to_string(),
            port: 0,
            extra_args: Vec::new(),
            env: Vec::new(),
            working_directory: None,
            readiness_timeout: Duration::from_secs(60),
            stderr_tail_bytes: 64 * 1024,
            shutdown_timeout: Duration::from_secs(5),
        }
    }
}

impl DshProcessConfig {
    pub fn new(binary: impl Into<PathBuf>) -> Self {
        Self {
            binary: binary.into(),
            ..Self::default()
        }
    }

    pub fn port(mut self, port: u16) -> Self {
        self.port = port;
        self
    }

    pub fn env(mut self, key: impl Into<OsString>, value: impl Into<OsString>) -> Self {
        self.env.push((key.into(), value.into()));
        self
    }

    pub fn working_directory(mut self, directory: impl Into<PathBuf>) -> Self {
        self.working_directory = Some(directory.into());
        self
    }

    pub fn readiness_timeout(mut self, timeout: Duration) -> Self {
        self.readiness_timeout = timeout;
        self
    }

    pub fn stderr_tail_bytes(mut self, bytes: usize) -> Self {
        self.stderr_tail_bytes = bytes;
        self
    }

    pub fn shutdown_timeout(mut self, timeout: Duration) -> Self {
        self.shutdown_timeout = timeout;
        self
    }
}

/// A running DSH web process.
pub struct DshProcess {
    child: Child,
    endpoint: DshEndpoint,
    stderr: Arc<Mutex<StderrTail>>,
    stderr_task: Option<JoinHandle<()>>,
    stdout_task: Option<JoinHandle<()>>,
    shutdown_timeout: Duration,
    exited: bool,
}

impl DshProcess {
    /// Spawn `dsh --profile web --no-open --port N` and wait for readiness.
    pub async fn spawn(config: DshProcessConfig) -> Result<Self, DshError> {
        let DshProcessConfig {
            binary,
            profile,
            port,
            extra_args,
            env,
            working_directory,
            readiness_timeout,
            stderr_tail_bytes,
            shutdown_timeout,
        } = config;

        let mut command = Command::new(&binary);
        command
            .arg("--profile")
            .arg(&profile)
            .arg("--no-open")
            .arg("--port")
            .arg(port.to_string())
            .args(&extra_args)
            .envs(env)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let Some(directory) = working_directory {
            command.current_dir(directory);
        }

        let mut child = command
            .spawn()
            .map_err(|error| DshError::Spawn(format!("{}: {error}", binary.to_string_lossy())))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| DshError::Spawn("child stdout was not captured".into()))?;
        let stderr_pipe = child
            .stderr
            .take()
            .ok_or_else(|| DshError::Spawn("child stderr was not captured".into()))?;

        let stderr = Arc::new(Mutex::new(StderrTail::new(stderr_tail_bytes)));
        let stderr_task = tokio::spawn(read_stderr(stderr.clone(), stderr_pipe));

        let mut lines = BufReader::new(stdout).lines();
        let deadline = tokio::time::Instant::now() + readiness_timeout;
        let endpoint = loop {
            match tokio::time::timeout_at(deadline, lines.next_line()).await {
                Err(_) => {
                    terminate(&mut child).await;
                    abort(stderr_task);
                    return Err(DshError::ReadinessTimeout(readiness_timeout));
                }
                Ok(Err(error)) => {
                    terminate(&mut child).await;
                    abort(stderr_task);
                    return Err(DshError::transport(format!(
                        "reading dsh stdout failed: {error}"
                    )));
                }
                Ok(Ok(Some(line))) => {
                    if let Some(endpoint) = parse_readiness_line(&line) {
                        break endpoint;
                    }
                }
                Ok(Ok(None)) => {
                    let status = match child.try_wait().ok().flatten() {
                        Some(status) => Some(status),
                        None => terminate(&mut child).await,
                    };
                    // Let the stderr pump observe EOF, but never hang the
                    // readiness path on a child that closed only stdout.
                    let mut task = stderr_task;
                    let _ = tokio::time::timeout(Duration::from_millis(250), &mut task).await;
                    task.abort();
                    let tail = stderr.lock().map(|tail| tail.render()).unwrap_or_default();
                    return Err(DshError::EarlyExit {
                        status: status.and_then(|status| status.code()),
                        stderr: tail,
                    });
                }
            }
        };

        // Keep draining stdout after readiness so a chatty child can never
        // block on a full pipe.
        let stdout_task =
            tokio::spawn(async move { while let Ok(Some(_)) = lines.next_line().await {} });

        Ok(Self {
            child,
            endpoint,
            stderr,
            stderr_task: Some(stderr_task),
            stdout_task: Some(stdout_task),
            shutdown_timeout,
            exited: false,
        })
    }

    /// Spawn with [`DshProcessConfig::default`].
    pub async fn spawn_default() -> Result<Self, DshError> {
        Self::spawn(DshProcessConfig::default()).await
    }

    pub fn endpoint(&self) -> &DshEndpoint {
        &self.endpoint
    }

    pub fn pid(&self) -> Option<u32> {
        self.child.id()
    }

    pub fn stderr_tail(&self) -> String {
        self.stderr
            .lock()
            .map(|tail| tail.render())
            .unwrap_or_default()
    }

    /// Kill the child with `SIGTERM` and wait, escalating to `SIGKILL` after
    /// the configured timeout.
    pub async fn shutdown(&mut self) -> Result<(), DshError> {
        if self.exited {
            return Ok(());
        }
        if let Some(pid) = self.child.id() {
            // SAFETY: `kill(2)` with SIGTERM only signals the child PID we
            // spawned. This is the documented macOS/POSIX process lifecycle.
            unsafe {
                libc::kill(pid as libc::pid_t, libc::SIGTERM);
            }
        }
        match tokio::time::timeout(self.shutdown_timeout, self.child.wait()).await {
            Ok(Ok(_)) => {}
            Ok(Err(error)) => {
                return Err(DshError::transport(format!(
                    "waiting for dsh shutdown failed: {error}"
                )));
            }
            Err(_) => {
                let _ = self.child.start_kill();
                let _ = self.child.wait().await;
            }
        }
        self.exited = true;
        self.finish_tasks().await;
        Ok(())
    }

    /// Wait for the child to exit on its own.
    pub async fn wait(&mut self) -> Result<std::process::ExitStatus, DshError> {
        let status = self
            .child
            .wait()
            .await
            .map_err(|error| DshError::transport(format!("waiting for dsh failed: {error}")))?;
        self.exited = true;
        self.finish_tasks().await;
        Ok(status)
    }

    async fn finish_tasks(&mut self) {
        if let Some(mut task) = self.stderr_task.take()
            && tokio::time::timeout(Duration::from_millis(250), &mut task)
                .await
                .is_err()
        {
            task.abort();
        }
        if let Some(task) = self.stdout_task.take() {
            task.abort();
        }
    }
}

impl Drop for DshProcess {
    fn drop(&mut self) {
        if !self.exited {
            let _ = self.child.start_kill();
        }
        if let Some(task) = self.stdout_task.take() {
            task.abort();
        }
        if let Some(task) = self.stderr_task.take() {
            task.abort();
        }
    }
}

/// Parse the readiness line emitted by `dsh web`.
///
/// Accepts any prefix before `dsh web: ` so logging wrappers do not break
/// readiness detection.
pub fn parse_readiness_line(line: &str) -> Option<DshEndpoint> {
    let (_, printed) = line.split_once("dsh web: ")?;
    let printed = printed.trim();
    let url = Url::parse(printed).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    let token = url
        .query_pairs()
        .find(|(name, _)| name == "token")
        .map(|(_, value)| value.into_owned())?;
    if token.is_empty() {
        return None;
    }
    Some(DshEndpoint { url, token })
}

async fn read_stderr(tail: Arc<Mutex<StderrTail>>, pipe: tokio::process::ChildStderr) {
    let mut lines = BufReader::new(pipe).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        if let Ok(mut tail) = tail.lock() {
            tail.push(&line);
        }
    }
}

async fn terminate(child: &mut Child) -> Option<std::process::ExitStatus> {
    if let Some(pid) = child.id() {
        // SAFETY: same as `shutdown`; this path only runs before the process
        // has been reaped.
        unsafe {
            libc::kill(pid as libc::pid_t, libc::SIGTERM);
        }
    }
    match tokio::time::timeout(Duration::from_secs(2), child.wait()).await {
        Ok(Ok(status)) => Some(status),
        Ok(Err(_)) | Err(_) => {
            let _ = child.start_kill();
            child.wait().await.ok()
        }
    }
}

fn abort(task: JoinHandle<()>) {
    task.abort();
    // Do not await: the caller is already returning an error and the task owns
    // only a pipe reader.
}

struct StderrTail {
    lines: VecDeque<String>,
    bytes: usize,
    limit: usize,
}

impl StderrTail {
    fn new(limit: usize) -> Self {
        Self {
            lines: VecDeque::new(),
            bytes: 0,
            limit: limit.max(1),
        }
    }

    fn push(&mut self, line: &str) {
        let mut line = line.to_string();
        if line.len() > self.limit {
            let keep = self.limit.saturating_sub(3).max(1);
            let mut start = line.len() - keep;
            while !line.is_char_boundary(start) {
                start += 1;
            }
            line = format!("…{}", &line[start..]);
        }
        self.bytes += line.len() + 1;
        self.lines.push_back(line);
        while self.bytes > self.limit {
            match self.lines.pop_front() {
                Some(removed) => self.bytes -= removed.len() + 1,
                None => break,
            }
        }
    }

    fn render(&self) -> String {
        self.lines.iter().cloned().collect::<Vec<_>>().join("\n")
    }
}

/// Serializable form for callers that persist the endpoint (the token is a
/// process secret; do not log it).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DshEndpointWire {
    pub url: String,
    pub token: String,
}

impl From<&DshEndpoint> for DshEndpointWire {
    fn from(endpoint: &DshEndpoint) -> Self {
        Self {
            url: endpoint.url.to_string(),
            token: endpoint.token.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_verified_readiness_line() {
        let endpoint = parse_readiness_line(
            "dsh web: http://127.0.0.1:50214/?token=dRroWdXeSQqc-4w5kICqXNFpuQ-0VE3njoXCZcySpwg",
        )
        .expect("readiness");
        assert_eq!(endpoint.url.host_str(), Some("127.0.0.1"));
        assert_eq!(endpoint.url.port(), Some(50214));
        assert_eq!(
            endpoint.token,
            "dRroWdXeSQqc-4w5kICqXNFpuQ-0VE3njoXCZcySpwg"
        );
        assert_eq!(endpoint.base_url().as_str(), "http://127.0.0.1:50214/");
        assert_eq!(
            endpoint.ws_mux_url().expect("ws url").as_str(),
            "ws://127.0.0.1:50214/api/remote.mux"
        );
    }

    #[test]
    fn rejects_lines_without_a_token() {
        assert!(parse_readiness_line("dsh web: http://127.0.0.1:1/").is_none());
        assert!(parse_readiness_line("not the readiness line").is_none());
        assert!(parse_readiness_line("dsh web: not a url").is_none());
    }

    #[test]
    fn stderr_tail_is_bounded() {
        let mut tail = StderrTail::new(8);
        tail.push("aaaa");
        tail.push("bbbb");
        tail.push("cccc");
        let rendered = tail.render();
        assert!(rendered.len() <= 9);
        assert!(rendered.ends_with("cccc"));
    }
}
