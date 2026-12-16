//! App-owned Vite previews. Project tools remain child processes; the app shell,
//! lifecycle, readiness checks and inventory are owned by the native engine.
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::AsyncReadExt,
    process::{Child, Command},
    sync::Mutex,
};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviewServer {
    pub id: String,
    pub workspace_id: String,
    pub directory: String,
    pub entry: String,
    pub url: String,
    pub port: u16,
}

/// Source sorts preview inventories with `localeCompare`, which is
/// case-insensitive and locale-aware. macOS keeps that behavior through
/// Foundation; other platforms fall back to Unicode case folding. Case variants
/// of the same text are ordered lowercase-first, matching JavaScript's default
/// collation in common locales.
fn locale_primary(left: &str, right: &str) -> std::cmp::Ordering {
    #[cfg(target_os = "macos")]
    {
        use objc2_foundation::NSString;
        NSString::from_str(left)
            .localizedCaseInsensitiveCompare(&NSString::from_str(right))
            .into()
    }
    #[cfg(not(target_os = "macos"))]
    {
        left.to_lowercase().cmp(&right.to_lowercase())
    }
}

fn case_tiebreak(left: &str, right: &str) -> std::cmp::Ordering {
    for (left, right) in left.chars().zip(right.chars()) {
        if left == right {
            continue;
        }
        if left.to_lowercase().eq(right.to_lowercase()) {
            return if left.is_lowercase() {
                std::cmp::Ordering::Less
            } else {
                std::cmp::Ordering::Greater
            };
        }
        break;
    }
    std::cmp::Ordering::Equal
}

fn preview_order(left: &str, right: &str) -> std::cmp::Ordering {
    locale_primary(left, right)
        .then_with(|| case_tiebreak(left, right))
        .then_with(|| left.cmp(right))
}

fn sort_servers(servers: &mut [PreviewServer]) {
    servers.sort_by(|left, right| {
        preview_order(&left.directory, &right.directory)
            .then_with(|| preview_order(&left.entry, &right.entry))
    });
}

#[derive(Clone)]
pub struct PreviewProgram {
    pub executable: PathBuf,
    pub arguments: Vec<OsString>,
}
impl PreviewProgram {
    pub fn discover() -> Result<Self, String> {
        let node_override = std::env::var_os("VELA_PREVIEW_NODE");
        let vite_override = std::env::var_os("VELA_PREVIEW_VITE");
        let candidates = super::preview_tools::bundled_root()
            .into_iter()
            .map(|root| {
                (
                    root.join("node/bin/node"),
                    root.join("node_modules/vite/bin/vite.js"),
                )
            })
            .chain([
                (
                    super::preview_tools::node(),
                    super::preview_tools::vite(),
                ),
                (
                    super::preview_tools::legacy_node(),
                    super::preview_tools::legacy_vite(),
                ),
            ]);
        for (node, vite) in candidates {
            let node = node_override.as_ref().map(PathBuf::from).unwrap_or(node);
            let vite = vite_override.as_ref().map(PathBuf::from).unwrap_or(vite);
            // The child runs in the preview target (`current_dir`), not in
            // this process's current directory. Resolve possible relative tool
            // paths here so the is_file checks and the spawn name the same file
            // instead of failing at spawn with "No such file or directory".
            let node = std::path::absolute(&node).unwrap_or(node);
            let vite = std::path::absolute(&vite).unwrap_or(vite);
            if node.is_file() && vite.is_file() {
                return Ok(Self {
                    executable: node,
                    arguments: vec![vite.into_os_string()],
                });
            }
        }
        Err("Vela's Vite preview tools are missing. Run scripts/setup-preview-toolchain.sh and rebuild the app.".into())
    }

    /// The command-line token that proves a recorded pid is still a preview
    /// process Vela launched. For the bundled toolchain that is `vite.js`;
    /// the guard refuses to signal a pid whose command line no longer shows it
    /// (the pid was reused by an unrelated process).
    #[cfg(unix)]
    fn entry_point(&self) -> String {
        self.arguments
            .first()
            .map(|argument| argument.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.executable.to_string_lossy().into_owned())
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Target {
    directory: PathBuf,
    entry: String,
}
fn html_file(path: &Path) -> bool {
    path.extension().is_some_and(|extension| {
        extension.eq_ignore_ascii_case("html") || extension.eq_ignore_ascii_case("htm")
    })
}

/// Directories Vela never treats as a user project. `.git`, dependency trees,
/// build output and Vela's own recovery store are absolute exclusions; they
/// can never be a preview target even when they contain an `index.html`.
/// `archive/` is the repository's read-only Electron reference tree: it is
/// history, not something a user runs, so discovery never descends into it and
/// an explicit request inside it is refused instead of spawning a doomed Vite.
const EXCLUDED_DIRECTORIES: &[&str] = &[
    ".git",
    "node_modules",
    "target",
    "build-junk",
    ".vela-recovery",
    "archive",
];

fn excluded_directory(name: &OsStr) -> bool {
    EXCLUDED_DIRECTORIES
        .iter()
        .any(|excluded| name == OsStr::new(excluded))
}

/// One `.gitignore` line, evaluated relative to the directory that declared it.
/// Vela implements the subset that can exclude a preview target: comments,
/// negation, trailing-slash directory rules, `*`, `?`, `**` and anchored
/// patterns. Ignored directories are pruned before any HTML is considered, and
/// ignored HTML files are not offered.
#[derive(Clone, Debug, PartialEq, Eq)]
struct IgnoreRule {
    /// Directory (relative to the workspace root) holding the `.gitignore`.
    base: PathBuf,
    pattern: String,
    anchored: bool,
    dir_only: bool,
    negated: bool,
}

impl IgnoreRule {
    fn parse(base: &Path, line: &str) -> Option<Self> {
        let line = line.trim_end();
        if line.is_empty() || line.starts_with('#') {
            return None;
        }
        let (negated, line) = match line.strip_prefix('!') {
            Some(line) => (true, line),
            None => (false, line),
        };
        let dir_only = line.ends_with('/');
        let line = line.trim_end_matches('/');
        let leading_slash = line.starts_with('/');
        let pattern = line.strip_prefix('/').unwrap_or(line);
        if pattern.is_empty() {
            return None;
        }
        Some(Self {
            base: base.to_owned(),
            anchored: leading_slash || pattern.contains('/'),
            pattern: pattern.to_owned(),
            dir_only,
            negated,
        })
    }

    fn matches(&self, relative: &Path, is_dir: bool) -> bool {
        if self.dir_only && !is_dir {
            return false;
        }
        let Ok(local) = relative.strip_prefix(&self.base) else {
            return false;
        };
        if local.as_os_str().is_empty() {
            return false;
        }
        if self.anchored {
            let pattern = self.pattern.split('/').collect::<Vec<_>>();
            let path = local
                .components()
                .map(|component| component.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>();
            glob_path(&pattern, &path)
        } else {
            local.components().any(|component| {
                glob_component(
                    &self.pattern,
                    &component.as_os_str().to_string_lossy(),
                )
            })
        }
    }
}

fn glob_component(pattern: &str, text: &str) -> bool {
    fn matches(pattern: &[u8], text: &[u8]) -> bool {
        match pattern.split_first() {
            None => text.is_empty(),
            Some((b'*', rest)) => matches(rest, text) || (!text.is_empty() && matches(pattern, &text[1..])),
            Some((b'?', rest)) => !text.is_empty() && matches(rest, &text[1..]),
            Some((byte, rest)) => text.first() == Some(byte) && matches(rest, &text[1..]),
        }
    }
    matches(pattern.as_bytes(), text.as_bytes())
}

/// Git treats a `**` component as any number of directory components.
fn glob_path(pattern: &[&str], path: &[String]) -> bool {
    match pattern.split_first() {
        None => path.is_empty(),
        Some((part, rest)) if *part == "**" => {
            glob_path(rest, path) || (!path.is_empty() && glob_path(pattern, &path[1..]))
        }
        Some((part, rest)) => match path.split_first() {
            Some((first, remaining)) => glob_component(part, first) && glob_path(rest, remaining),
            None => false,
        },
    }
}

#[derive(Clone, Debug, Default)]
struct IgnoreRules(Vec<IgnoreRule>);

impl IgnoreRules {
    fn push_file(&mut self, directory: &Path, base: &Path) {
        let Ok(text) = std::fs::read_to_string(directory.join(".gitignore")) else {
            return;
        };
        for line in text.lines() {
            if let Some(rule) = IgnoreRule::parse(base, line) {
                self.0.push(rule);
            }
        }
    }

    fn matched(&self, relative: &Path, is_dir: bool) -> bool {
        let mut ignored = false;
        for rule in &self.0 {
            if rule.matches(relative, is_dir) {
                ignored = !rule.negated;
            }
        }
        ignored
    }
}

fn relative_label(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .into_owned()
}

/// Returns the workspace-relative path that makes `page` a non-project page:
/// an excluded directory name or a `.gitignore` match anywhere below the root.
fn excluded_target(root: &Path, page: &Path) -> Option<String> {
    let relative = page.strip_prefix(root).ok()?.to_owned();
    let mut rules = IgnoreRules::default();
    rules.push_file(root, Path::new(""));
    let components = relative.components().collect::<Vec<_>>();
    let (_, directories) = components.split_last()?;
    let mut relative_directory = PathBuf::new();
    let mut directory = root.to_owned();
    for component in directories {
        relative_directory.push(component.as_os_str());
        if excluded_directory(component.as_os_str())
            || rules.matched(&relative_directory, true)
        {
            return Some(relative_directory.to_string_lossy().into_owned());
        }
        directory.push(component.as_os_str());
        rules.push_file(&directory, &relative_directory);
    }
    if rules.matched(&relative, false) {
        return Some(relative.to_string_lossy().into_owned());
    }
    None
}

fn target(root: &Path, requested: Option<&str>) -> Result<Target, String> {
    let root = crate::files::confine(root, "").map_err(|error| error.to_string())?;
    match requested {
        Some(requested) => {
            let page =
                crate::files::confine(&root, requested).map_err(|error| error.to_string())?;
            if !page.is_file() || !html_file(&page) {
                return Err("the Vite preview target must be an existing HTML file".into());
            }
            if let Some(directory) = excluded_target(&root, &page) {
                return Err(format!(
                    "{directory} is not a user project directory, so Vela will not serve {}. Git metadata, dependencies, build output, the read-only archive reference tree and .gitignored paths are never preview targets.",
                    relative_label(&root, &page)
                ));
            }
            target_for(&root, &page)
        }
        None => {
            // Only the workspace root page is selected without searching. Any
            // deeper choice comes from project-aware discovery below; when
            // nothing legitimate exists the toggle fails instead of starting
            // a server the user never asked for.
            if root.join("index.html").is_file() {
                return Ok(Target {
                    directory: root,
                    entry: String::new(),
                });
            }
            let page = find_html(&root).ok_or_else(|| {
                "No HTML page was found in a user project directory. Open an HTML file and try again.".to_owned()
            })?;
            target_for(&root, &page)
        }
    }
}

fn target_for(root: &Path, page: &Path) -> Result<Target, String> {
    let name = page
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or("the HTML entry name is not valid Unicode")?;
    Ok(Target {
        directory: page.parent().unwrap_or(root).to_owned(),
        entry: if name.eq_ignore_ascii_case("index.html") {
            String::new()
        } else {
            name.to_owned()
        },
    })
}

/// Discovery order: `index.html` pages first (matching the reference), then
/// proximity to the workspace root (depth), then a stable locale path order.
/// Alphabetical order is never the primary key, so a shallow real project wins
/// over a deeper one regardless of its name.
const HTML_SCAN_DEPTH: usize = 6;

struct Candidate {
    path: PathBuf,
    depth: usize,
    index: bool,
}

fn find_html(root: &Path) -> Option<PathBuf> {
    let mut rules = IgnoreRules::default();
    rules.push_file(root, Path::new(""));
    let mut candidates = Vec::new();
    collect_html(root, root, 0, &rules, &mut candidates);
    candidates.sort_by(|left, right| {
        (!left.index)
            .cmp(&(!right.index))
            .then_with(|| left.depth.cmp(&right.depth))
            .then_with(|| {
                preview_order(
                    &relative_label(root, &left.path),
                    &relative_label(root, &right.path),
                )
            })
    });
    candidates
        .into_iter()
        .next()
        .map(|candidate| candidate.path)
}

fn collect_html(
    root: &Path,
    directory: &Path,
    depth: usize,
    rules: &IgnoreRules,
    candidates: &mut Vec<Candidate>,
) {
    if depth > HTML_SCAN_DEPTH {
        return;
    }
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    let mut entries = entries.filter_map(Result::ok).collect::<Vec<_>>();
    // Traversal order only keeps discovery deterministic; the ranking above
    // decides the target by proximity, never by this order.
    entries.sort_by(|left, right| {
        preview_order(
            &left.file_name().to_string_lossy(),
            &right.file_name().to_string_lossy(),
        )
    });
    let mut descend = Vec::new();
    for entry in entries {
        let name = entry.file_name();
        let label = name.to_string_lossy().into_owned();
        if label.starts_with('.') {
            continue;
        }
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        let relative = path.strip_prefix(root).unwrap_or(&path).to_owned();
        if kind.is_dir() {
            if excluded_directory(name.as_os_str()) || rules.matched(&relative, true) {
                continue;
            }
            descend.push((path, relative));
        } else if kind.is_file() && html_file(&path) && !rules.matched(&relative, false) {
            candidates.push(Candidate {
                index: label.eq_ignore_ascii_case("index.html"),
                depth,
                path,
            });
        }
    }
    for (path, relative) in descend {
        let mut nested = rules.clone();
        nested.push_file(&path, &relative);
        collect_html(root, &path, depth + 1, &nested, candidates);
    }
}

struct Lease {
    server: PreviewServer,
    generation: uuid::Uuid,
    cancel: CancellationToken,
    /// App-owned process group (the child is its own group leader), so a stop
    /// signals Vite and every helper it spawned.
    #[cfg(unix)]
    group: i32,
}
#[derive(Default)]
struct State {
    servers: HashMap<String, Lease>,
    workspaces: HashMap<String, CancellationToken>,
    ports: HashSet<u16>,
}
struct Inner {
    state: Mutex<State>,
    program: Result<PreviewProgram, String>,
    cancel: CancellationToken,
    changed: Box<dyn Fn(Vec<PreviewServer>) + Send + Sync>,
    first_port: u16,
    ready_timeout: Duration,
    #[cfg(unix)]
    processes: ProcessGroups,
}
#[derive(Clone)]
pub struct PreviewManager(Arc<Inner>);
impl PreviewManager {
    pub fn new(
        program: Result<PreviewProgram, String>,
        cancel: CancellationToken,
        changed: impl Fn(Vec<PreviewServer>) + Send + Sync + 'static,
    ) -> Self {
        Self(Arc::new(Inner {
            state: Mutex::default(),
            program,
            cancel,
            changed: Box::new(changed),
            first_port: 5199,
            ready_timeout: Duration::from_secs(15),
            #[cfg(unix)]
            processes: ProcessGroups::default(),
        }))
    }
    #[cfg(unix)]
    pub(crate) fn with_processes(mut self, processes: ProcessGroups) -> Self {
        Arc::get_mut(&mut self.0)
            .expect("preview manager has not been shared")
            .processes = processes;
        self
    }
    pub async fn list(&self) -> Vec<PreviewServer> {
        let state = self.0.state.lock().await;
        let mut servers = state
            .servers
            .values()
            .map(|lease| lease.server.clone())
            .collect::<Vec<_>>();
        sort_servers(&mut servers);
        servers
    }
    /// Cancels a lease and, on Unix, signals its whole process group so the
    /// strict port is released even when a Vite helper ignores SIGTERM.
    fn release(&self, lease: &Lease) {
        lease.cancel.cancel();
        #[cfg(unix)]
        self.0.processes.kill(lease.group);
    }
    async fn notify(&self) {
        (self.0.changed)(self.list().await);
    }
    pub async fn stop(&self, id: &str) {
        let mut state = self.0.state.lock().await;
        if let Some(lease) = state.servers.remove(id) {
            state.ports.remove(&lease.server.port);
            self.release(&lease);
        }
        drop(state);
        self.notify().await;
    }
    pub async fn stop_workspace(&self, workspace: &str) {
        let mut state = self.0.state.lock().await;
        if let Some(scope) = state.workspaces.remove(workspace) {
            scope.cancel();
        }
        let ids = state
            .servers
            .iter()
            .filter(|(_, lease)| lease.server.workspace_id == workspace)
            .map(|(id, _)| id.clone())
            .collect::<Vec<_>>();
        for id in ids {
            if let Some(lease) = state.servers.remove(&id) {
                state.ports.remove(&lease.server.port);
                self.release(&lease);
            }
        }
        drop(state);
        self.notify().await;
    }
    /// Stops every preview. This is the "Stop all servers" action and the
    /// engine's shutdown path; the process registry stays open so a later
    /// toggle can spawn again.
    pub async fn stop_all(&self) {
        let mut state = self.0.state.lock().await;
        for (_, scope) in state.workspaces.drain() {
            scope.cancel();
        }
        for (_, lease) in state.servers.drain() {
            self.release(&lease);
        }
        state.ports.clear();
        drop(state);
        self.notify().await;
    }
    /// Reaps preview children left behind by a previous app instance. Runs once
    /// at engine startup, before any command can start a new preview, so an
    /// orphan can never keep a strict port busy for this instance.
    #[cfg(unix)]
    pub(crate) async fn reap_recorded(&self) {
        let processes = self.0.processes.clone();
        let _ = tokio::task::spawn_blocking(move || processes.reap()).await;
    }
    #[cfg(unix)]
    fn forget_child(&self, group: i32) {
        self.0.processes.forget(group);
    }
    #[cfg(all(test, unix))]
    fn recorded_pids(&self) -> Vec<i32> {
        self.0
            .processes
            .recorded()
            .iter()
            .map(|child| child.pid)
            .collect()
    }
    async fn remove(&self, id: &str, generation: uuid::Uuid) {
        let mut state = self.0.state.lock().await;
        if state
            .servers
            .get(id)
            .is_some_and(|lease| lease.generation == generation)
            && let Some(lease) = state.servers.remove(id)
        {
            state.ports.remove(&lease.server.port);
        }
        drop(state);
        self.notify().await;
    }
    pub async fn toggle(
        &self,
        workspace: String,
        root: PathBuf,
        requested: Option<String>,
    ) -> Result<Option<PreviewServer>, String> {
        let scope = self.workspace_scope(&workspace).await;
        self.toggle_in_scope(workspace, root, requested, scope)
            .await
    }

    pub(crate) async fn workspace_scope(&self, workspace: &str) -> CancellationToken {
        let mut state = self.0.state.lock().await;
        state
            .workspaces
            .entry(workspace.to_owned())
            .or_insert_with(|| self.0.cancel.child_token())
            .clone()
    }

    pub(crate) async fn toggle_in_scope(
        &self,
        workspace: String,
        root: PathBuf,
        requested: Option<String>,
        scope: CancellationToken,
    ) -> Result<Option<PreviewServer>, String> {
        let target = tokio::select! {
            _ = scope.cancelled() => return Err("Vite preview canceled because the workspace closed".into()),
            result = tokio::task::spawn_blocking(move || target(&root,requested.as_deref())) => result.map_err(|error|error.to_string())??,
        };
        let id = serde_json::to_string(&(&workspace, &target.directory, &target.entry))
            .map_err(|error| error.to_string())?;
        let mut state = self.0.state.lock().await;
        if scope.is_cancelled() {
            return Err("Vite preview canceled because the workspace closed".into());
        }
        if let Some(previous) = state.servers.remove(&id) {
            state.ports.remove(&previous.server.port);
            self.release(&previous);
            drop(state);
            self.notify().await;
            return Ok(None);
        }
        let program = self.0.program.as_ref().map_err(Clone::clone)?;
        // The command-line token a startup reap must still find before it
        // signals a recorded pid: the Vite entry point (`vite.js` for the
        // bundled toolchain, the fixture script in tests).
        #[cfg(unix)]
        let entry_point = program.entry_point();
        let mut port = None;
        for offset in 0..20 {
            let Some(candidate) = self.0.first_port.checked_add(offset) else {
                break;
            };
            if state.ports.contains(&candidate) {
                continue;
            }
            if let Ok(listener) =
                tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, candidate)).await
            {
                port = Some(
                    listener
                        .local_addr()
                        .map_err(|error| error.to_string())?
                        .port(),
                );
                break;
            }
        }
        let port = port.ok_or("no free port for the Vite preview server")?;
        let mut command = Command::new(&program.executable);
        command
            .args(&program.arguments)
            .arg("serve")
            .arg(&target.directory)
            .args([
                "--port",
                &port.to_string(),
                "--strictPort",
                "--host",
                "127.0.0.1",
            ])
            .current_dir(&target.directory)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        {
            command.process_group(0);
        }
        #[cfg(unix)]
        let child = self.0.processes.spawn(&mut command, &entry_point);
        #[cfg(not(unix))]
        let child = command.spawn().map(OwnedChild::new);
        let mut child = child.map_err(|error| format!("Could not start Vite: {error}"))?;
        let stderr = child.child.stderr.take().expect("stderr is piped");
        let tail = Arc::new(std::sync::Mutex::new(VecDeque::<u8>::new()));
        let reader_tail = tail.clone();
        let reader = tokio::spawn(async move {
            let mut stderr = stderr;
            let mut buffer = [0; 1024];
            while let Ok(count) = stderr.read(&mut buffer).await {
                if count == 0 {
                    break;
                }
                let mut tail = reader_tail.lock().expect("preview diagnostics lock");
                tail.extend(&buffer[..count]);
                while tail.len() > 4000 {
                    tail.pop_front();
                }
            }
        });
        let mut url = url::Url::parse(&format!("http://127.0.0.1:{port}/")).expect("loopback URL");
        if !target.entry.is_empty() {
            url.path_segments_mut()
                .expect("HTTP URL has segments")
                .clear()
                .push(&target.entry);
        }
        let server = PreviewServer {
            id: id.clone(),
            workspace_id: workspace,
            directory: target.directory.to_string_lossy().into_owned(),
            entry: target.entry,
            url: url.into(),
            port,
        };
        let generation = uuid::Uuid::new_v4();
        let cancel = scope.child_token();
        #[cfg(unix)]
        let group = child.group;
        state.ports.insert(port);
        state.servers.insert(
            id.clone(),
            Lease {
                server: server.clone(),
                generation,
                cancel: cancel.clone(),
                #[cfg(unix)]
                group,
            },
        );
        drop(state);
        self.notify().await;
        let ready = tokio::select! {
            biased;
            _ = cancel.cancelled() => Err("Vite preview canceled".into()),
            status = child.child.wait() => Err(format!("Vite preview server exited{} before becoming ready", match status { Ok(status)=>format!(" with {status}"),Err(error)=>format!(": {error}") })),
            result = wait_ready(&server.url,self.0.ready_timeout) => result,
        };
        if let Err(error) = ready {
            child.terminate().await;
            finish_reader(reader).await;
            #[cfg(unix)]
            self.forget_child(group);
            self.remove(&id, generation).await;
            let bytes = tail
                .lock()
                .expect("preview diagnostics lock")
                .iter()
                .copied()
                .collect::<Vec<_>>();
            let detail = diagnostics(&String::from_utf8_lossy(&bytes));
            // A failed start is reported for its own target only: the message
            // names the directory so the UI can attach it to that toggle, and
            // the lease removal above never touches a sibling preview.
            let label = if server.entry.is_empty() {
                server.directory.clone()
            } else {
                format!("{}/{}", server.directory, server.entry)
            };
            return Err(if detail.is_empty() {
                format!("Vite could not serve {label}: {error}")
            } else {
                format!("Vite could not serve {label}: {error}: {detail}")
            });
        }
        let manager = self.clone();
        tokio::spawn(async move {
            tokio::select! {
                _ = cancel.cancelled() => child.terminate().await,
                _ = child.child.wait() => {},
            }
            drop(child);
            finish_reader(reader).await;
            #[cfg(unix)]
            manager.forget_child(group);
            manager.remove(&id, generation).await;
        });
        Ok(Some(server))
    }
}

async fn finish_reader(mut reader: tokio::task::JoinHandle<()>) {
    if tokio::time::timeout(Duration::from_millis(500), &mut reader)
        .await
        .is_err()
    {
        reader.abort();
    }
}

async fn wait_ready(address: &str, timeout: Duration) -> Result<(), String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(1))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|error| error.to_string())?;
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if let Ok(response) = client.get(address).send().await {
            let status = response.status().as_u16();
            if (200..400).contains(&status) {
                return Ok(());
            }
            let path = url::Url::parse(address)
                .map_err(|error| error.to_string())?
                .path()
                .to_owned();
            return Err(if status == 404 {
                format!(
                    "Vite is running, but no page was found at {path}. Open an HTML file and try again, or add index.html at the workspace root."
                )
            } else {
                format!("Vite returned HTTP {status} while loading {path}")
            });
        }
        if tokio::time::Instant::now() >= deadline {
            return Err("Vite preview server did not become ready".into());
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
}
fn diagnostics(value: &str) -> String {
    let mut output = String::new();
    let mut escape = false;
    for character in value.chars() {
        if character == '\u{1b}' {
            escape = true;
        } else if escape {
            if character.is_ascii_alphabetic() {
                escape = false;
            }
        } else {
            output.push(character);
        }
    }
    output.trim().to_owned()
}
struct OwnedChild {
    child: Child,
    #[cfg(unix)]
    group: i32,
    #[cfg(unix)]
    processes: ProcessGroups,
}
impl OwnedChild {
    #[cfg(not(unix))]
    fn new(child: Child) -> Self {
        Self { child }
    }
    async fn terminate(&mut self) {
        #[cfg(unix)]
        {
            // SAFETY: this is a fresh, app-owned process group established at
            // spawn; a negative ID signals that group, never the app's group.
            unsafe {
                libc::kill(-self.group, libc::SIGTERM);
            }
            if tokio::time::timeout(Duration::from_secs(2), self.child.wait())
                .await
                .is_ok()
            {
                return;
            }
        }
        let _ = self.child.kill().await;
    }
}
#[cfg(unix)]
impl Drop for OwnedChild {
    fn drop(&mut self) {
        // SAFETY: clean up any remaining app-owned Vite helpers as well when a
        // worker is canceled or the parent exits before graceful termination.
        unsafe {
            libc::kill(-self.group, libc::SIGKILL);
        }
        if let Some(processes) = self
            .processes
            .0
            .lock()
            .expect("preview process lock")
            .as_mut()
        {
            processes.live.remove(&self.group);
        }
    }
}

/// One preview child recorded on disk. The `entry` is the Vite entry point
/// Vela launched; a startup reap compares it with the live command line so a
/// recycled pid is never signalled.
#[cfg(unix)]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct RecordedChild {
    pid: i32,
    entry: String,
}

#[cfg(unix)]
#[derive(Serialize, Deserialize)]
struct RecordedFile {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    children: Vec<RecordedChild>,
}

#[cfg(unix)]
const RECORD_FILE: &str = "preview-processes.json";

#[cfg(unix)]
#[derive(Default)]
struct ProcessState {
    live: HashSet<i32>,
    recorded: Vec<RecordedChild>,
    path: Option<PathBuf>,
}

#[cfg(unix)]
impl ProcessState {
    /// Best-effort: a preview must still start when the ledger cannot be
    /// written; the process-group kill still covers this instance's shutdown.
    fn save(&self) {
        let Some(path) = &self.path else {
            return;
        };
        let Some(directory) = path.parent() else {
            return;
        };
        if let Err(error) = std::fs::create_dir_all(directory) {
            tracing::warn!(error = %error, "could not create the preview state directory");
            return;
        }
        let bytes = match serde_json::to_vec(&RecordedFile {
            version: 1,
            children: self.recorded.clone(),
        }) {
            Ok(bytes) => bytes,
            Err(error) => {
                tracing::warn!(error = %error, "could not encode preview children");
                return;
            }
        };
        let temporary = directory.join(format!(
            ".preview-processes-{}.tmp",
            uuid::Uuid::new_v4()
        ));
        if let Err(error) = std::fs::write(&temporary, bytes)
            .and_then(|()| std::fs::rename(&temporary, path))
        {
            tracing::warn!(error = %error, "could not record preview children");
            let _ = std::fs::remove_file(&temporary);
        }
    }
}

#[cfg(unix)]
fn process_alive(pid: i32) -> bool {
    if pid <= 1 {
        return false;
    }
    // SAFETY: signal 0 only probes existence; it delivers nothing.
    if unsafe { libc::kill(pid, 0) } == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(unix)]
fn command_line_matches(pid: i32, entry: &str) -> bool {
    if entry.is_empty() {
        return false;
    }
    std::process::Command::new("/bin/ps")
        .args(["-p", &pid.to_string(), "-o", "command="])
        .output()
        .is_ok_and(|output| {
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains(entry)
        })
}

/// Signals an app-owned process group immediately. A strict port must be free
/// before a replacement instance can bind it, so shutdown never waits for a
/// graceful Vite exit.
#[cfg(unix)]
fn kill_group(group: i32) {
    if group <= 1 {
        return;
    }
    // SAFETY: the group id was established by `process_group(0)` on an
    // app-owned child; a negative id signals that group, never the app's own.
    unsafe {
        libc::kill(-group, libc::SIGKILL);
    }
    if process_alive(group) {
        // The leader is not a group leader only after its group collapsed;
        // the pid still names our child, and it is safe to signal directly.
        unsafe {
            libc::kill(group, libc::SIGKILL);
        }
    }
}

/// AppKit can exit without returning from GPUI's application loop. Keep child
/// ownership outside the async actor so its quit hook can terminate process
/// groups synchronously, within GPUI's 200ms shutdown allowance. Registration
/// and closing share one lock: a concurrent spawn cannot escape shutdown.
///
/// The same lock owns the persisted child ledger. Every spawn records its pid
/// and entry point before it can become ready; every normal exit forgets it.
/// A crashed or SIGKILLed app leaves the ledger behind, and the next instance
/// reaps it at startup.
#[cfg(unix)]
#[derive(Clone)]
pub(crate) struct ProcessGroups(Arc<std::sync::Mutex<Option<ProcessState>>>);

#[cfg(unix)]
impl Default for ProcessGroups {
    fn default() -> Self {
        Self(Arc::new(std::sync::Mutex::new(Some(ProcessState::default()))))
    }
}

#[cfg(unix)]
impl ProcessGroups {
    /// Loads the previous instance's child ledger, then leaves reaping to the
    /// engine's runtime thread once startup begins.
    pub(crate) fn load(directory: Option<&Path>) -> Self {
        let mut state = ProcessState::default();
        if let Some(directory) = directory {
            let path = directory.join(RECORD_FILE);
            state.recorded = std::fs::read(&path)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<RecordedFile>(&bytes).ok())
                .filter(|file| file.version == 1)
                .map(|file| file.children)
                .unwrap_or_default();
            state.path = Some(path);
        }
        Self(Arc::new(std::sync::Mutex::new(Some(state))))
    }

    fn spawn(&self, command: &mut Command, entry: &str) -> std::io::Result<OwnedChild> {
        let mut state = self.0.lock().expect("preview process lock");
        let processes = state.as_mut().ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::Interrupted, "Vela is shutting down")
        })?;
        let child = command.spawn()?;
        let group = child
            .id()
            .and_then(|id| i32::try_from(id).ok())
            .expect("new child has a process ID");
        processes.live.insert(group);
        processes.recorded.push(RecordedChild {
            pid: group,
            entry: entry.to_owned(),
        });
        processes.save();
        Ok(OwnedChild {
            child,
            group,
            processes: self.clone(),
        })
    }

    /// Kills one app-owned group now; the owning worker still waits and
    /// cleans its ledger entry afterwards.
    fn kill(&self, group: i32) {
        kill_group(group);
    }

    fn forget(&self, pid: i32) {
        let mut state = self.0.lock().expect("preview process lock");
        let Some(processes) = state.as_mut() else {
            return;
        };
        processes.recorded.retain(|child| child.pid != pid);
        processes.save();
    }

    /// Reaps children left by a previous app instance. Only a live pid whose
    /// command line still contains the recorded preview entry point is
    /// signalled; a dead pid or a reused one is just forgotten. Runs before
    /// this instance can start a preview, so a recorded orphan can never hold
    /// its strict port.
    pub(crate) fn reap(&self) {
        let mut state = self.0.lock().expect("preview process lock");
        let Some(processes) = state.as_mut() else {
            return;
        };
        for child in std::mem::take(&mut processes.recorded) {
            if !process_alive(child.pid) || !command_line_matches(child.pid, &child.entry) {
                continue;
            }
            tracing::warn!(
                pid = child.pid,
                entry = %child.entry,
                "reaping a preview server left behind by a previous Vela instance"
            );
            kill_group(child.pid);
        }
        processes.save();
    }

    /// Terminates every live group and clears the ledger. Called from the quit
    /// hook; after this no spawn can escape shutdown.
    pub(crate) fn close(&self) {
        if let Some(processes) = self.0.lock().expect("preview process lock").take() {
            for group in &processes.live {
                // Every group was established by process_group(0) on an
                // app-owned child; kill_group never signals the app's group.
                kill_group(*group);
            }
            if let Some(path) = &processes.path {
                let _ = std::fs::remove_file(path);
            }
        }
    }

    #[cfg(test)]
    fn recorded(&self) -> Vec<RecordedChild> {
        self.0
            .lock()
            .expect("preview process lock")
            .as_ref()
            .map(|processes| processes.recorded.clone())
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn preview_server(directory: &str, entry: &str) -> PreviewServer {
        PreviewServer {
            id: format!("{directory}:{entry}"),
            workspace_id: "ws".into(),
            directory: directory.into(),
            entry: entry.into(),
            url: "http://127.0.0.1:1/".into(),
            port: 1,
        }
    }

    #[test]
    fn preview_servers_sort_with_locale_compare_and_lowercase_case_tiebreaks() {
        assert_eq!(preview_order("a", "B"), std::cmp::Ordering::Less);
        assert_eq!(
            preview_order("Alpha", "alpha"),
            std::cmp::Ordering::Greater
        );
        let mut servers = vec![
            preview_server("/w/zeta", "z.html"),
            preview_server("/w/Alpha", "b.html"),
            preview_server("/w/alpha", "a.html"),
            preview_server("/w/beta", "a.html"),
            preview_server("/w/docs", "zeta.html"),
            preview_server("/w/docs", "Alpha.html"),
            preview_server("/w/docs", "beta.html"),
        ];
        sort_servers(&mut servers);
        assert_eq!(
            servers
                .iter()
                .map(|server| (server.directory.as_str(), server.entry.as_str()))
                .collect::<Vec<_>>(),
            vec![
                ("/w/alpha", "a.html"),
                ("/w/Alpha", "b.html"),
                ("/w/beta", "a.html"),
                ("/w/docs", "Alpha.html"),
                ("/w/docs", "beta.html"),
                ("/w/docs", "zeta.html"),
                ("/w/zeta", "z.html"),
            ]
        );
        let sorted = servers.clone();
        sort_servers(&mut servers);
        assert_eq!(servers, sorted, "sorting is stable and idempotent");
    }

    #[test]
    fn html_entry_search_uses_locale_case_insensitive_order() {
        let temp = tempfile::tempdir().unwrap();
        let canonical = temp.path().canonicalize().unwrap();
        let root = canonical.as_path();
        fs::write(root.join("Zeta.html"), "uppercase").unwrap();
        fs::write(root.join("alpha.html"), "lowercase").unwrap();
        fs::write(root.join("beta.html"), "middle").unwrap();
        assert_eq!(
            target(root, None).unwrap(),
            Target {
                directory: root.to_owned(),
                entry: "alpha.html".into()
            }
        );

        for name in ["Zeta.html", "alpha.html", "beta.html"] {
            fs::remove_file(root.join(name)).unwrap();
        }
        fs::create_dir_all(root.join("Zoo")).unwrap();
        fs::create_dir_all(root.join("alpha")).unwrap();
        fs::write(root.join("Zoo/page.html"), "uppercase directory").unwrap();
        fs::write(root.join("alpha/page.html"), "lowercase directory").unwrap();
        assert_eq!(
            target(root, None).unwrap(),
            Target {
                directory: root.join("alpha"),
                entry: "page.html".into()
            }
        );
    }

    #[test]
    fn html_targets_match_reference_search_depth_entries_and_confinement() {
        let temp = tempfile::tempdir().unwrap();
        let canonical = temp.path().canonicalize().unwrap();
        let root = canonical.as_path();
        fs::create_dir_all(root.join("docs")).unwrap();
        fs::create_dir_all(root.join(".hidden")).unwrap();
        fs::create_dir_all(root.join("node_modules")).unwrap();
        fs::write(root.join(".hidden/index.html"), "hidden").unwrap();
        fs::write(root.join("node_modules/index.html"), "dependency").unwrap();
        fs::write(root.join("about.htm"), "fallback").unwrap();
        assert_eq!(target(root, None).unwrap().entry, "about.htm");
        fs::write(root.join("docs/index.html"), "nested index").unwrap();
        assert_eq!(
            target(root, None).unwrap(),
            Target {
                directory: root.join("docs"),
                entry: String::new()
            }
        );
        fs::write(root.join("index.html"), "root index").unwrap();
        assert_eq!(
            target(root, None).unwrap(),
            Target {
                directory: root.to_owned(),
                entry: String::new()
            }
        );
        fs::write(root.join("docs/My demo 🌍.html"), "Unicode entry").unwrap();
        assert_eq!(
            target(root, Some("docs/My demo 🌍.html")).unwrap(),
            Target {
                directory: root.join("docs"),
                entry: "My demo 🌍.html".into()
            }
        );
        fs::write(root.join("text.txt"), "not HTML").unwrap();
        for invalid in [
            "../outside.html",
            "/absolute.html",
            "docs/../index.html",
            "text.txt",
            "",
        ] {
            assert!(
                target(root, Some(invalid)).is_err(),
                "must reject {invalid}"
            );
        }
        fs::remove_file(root.join("index.html")).unwrap();
        fs::remove_file(root.join("docs/index.html")).unwrap();
        let mut deepest = root.to_owned();
        for _ in 0..7 {
            deepest = deepest.join("deep");
            fs::create_dir(&deepest).unwrap();
        }
        fs::write(deepest.join("index.html"), "beyond scan depth").unwrap();
        assert_eq!(target(root, None).unwrap().entry, "about.htm");
    }

    /// Preview tests run in parallel. Allocating each manager's own high,
    /// non-ephemeral port range keeps one test from stealing another's
    /// just-released ephemeral port between Vela's bind and Vite's bind.
    #[cfg(unix)]
    fn next_port() -> u16 {
        use std::sync::atomic::{AtomicU16, Ordering};
        static NEXT: AtomicU16 = AtomicU16::new(21_000);
        NEXT.fetch_add(32, Ordering::Relaxed)
    }

    #[cfg(unix)]
    fn fixture(root: &Path, timeout: Duration) -> PreviewManager {
        let script = root.join("fixture-server.py");
        fs::write(
            &script,
            r#"import http.server, pathlib, signal, subprocess, sys, time
root = pathlib.Path.cwd()
if (root / 'ignore-terminate').exists(): signal.signal(signal.SIGTERM, signal.SIG_IGN)
if (root / 'spawn-helper').exists():
    subprocess.Popen([sys.executable, '-c', '''import http.server, pathlib, signal
signal.signal(signal.SIGTERM, signal.SIG_IGN)
server = http.server.ThreadingHTTPServer(('127.0.0.1', 0), http.server.SimpleHTTPRequestHandler)
pathlib.Path('helper-port').write_text(str(server.server_port))
server.serve_forever()
'''], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
if (root / 'delay-start').exists(): time.sleep(30)
class Handler(http.server.SimpleHTTPRequestHandler):
    def log_message(self, *args): pass
    def do_GET(self):
        if (root / 'reject-ready').exists(): self.send_error(404); return
        super().do_GET()
port = int(sys.argv[sys.argv.index('--port') + 1])
http.server.ThreadingHTTPServer(('127.0.0.1', port), Handler).serve_forever()
"#,
        )
        .unwrap();
        let mut manager = PreviewManager::new(
            Ok(PreviewProgram {
                executable: "/usr/bin/python3".into(),
                arguments: vec![script.into_os_string()],
            }),
            CancellationToken::new(),
            |_| {},
        );
        let inner = Arc::get_mut(&mut manager.0).unwrap();
        inner.first_port = next_port();
        inner.ready_timeout = timeout;
        manager
    }

    #[cfg(unix)]
    async fn closed(port: u16) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while tokio::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port))
            .await
            .is_ok()
        {
            assert!(
                tokio::time::Instant::now() < deadline,
                "app-owned preview port must be released"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn previews_serve_encoded_entries_toggle_independently_and_release_ports() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::write(root.join("index.html"), "root preview").unwrap();
        fs::write(root.join("My demo 🌍.html"), "Unicode preview").unwrap();
        let manager = fixture(root, Duration::from_secs(3));
        let first = manager
            .toggle("ws".into(), root.to_owned(), None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            reqwest::get(&first.url)
                .await
                .unwrap()
                .text()
                .await
                .unwrap(),
            "root preview"
        );
        let second = manager
            .toggle("ws".into(), root.to_owned(), Some("My demo 🌍.html".into()))
            .await
            .unwrap()
            .unwrap();
        assert!(second.url.ends_with("/My%20demo%20%F0%9F%8C%8D.html"));
        assert_ne!(first.port, second.port);
        assert_eq!(
            reqwest::get(&second.url)
                .await
                .unwrap()
                .text()
                .await
                .unwrap(),
            "Unicode preview"
        );
        assert_eq!(manager.list().await.len(), 2);
        manager.stop(&first.id).await;
        closed(first.port).await;
        assert_eq!(manager.list().await.len(), 1);
        assert!(
            manager
                .toggle("ws".into(), root.to_owned(), Some("My demo 🌍.html".into()))
                .await
                .unwrap()
                .is_none()
        );
        closed(second.port).await;
        assert!(manager.list().await.is_empty());

        // A closed workspace cancels pending startup, and its late cleanup must
        // not remove a newer lease with the same stable server ID.
        fs::write(root.join("delay-start"), "").unwrap();
        let background = manager.clone();
        let directory = root.to_owned();
        let pending =
            tokio::spawn(async move { background.toggle("ws".into(), directory, None).await });
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        let pending_pid = loop {
            if !manager.list().await.is_empty() {
                break *manager
                    .recorded_pids()
                    .last()
                    .expect("pending child is recorded");
            }
            assert!(tokio::time::Instant::now() < deadline);
            tokio::task::yield_now().await;
        };
        manager.stop_workspace("ws").await;
        fs::remove_file(root.join("delay-start")).unwrap();
        let replacement = manager
            .toggle("ws".into(), root.to_owned(), None)
            .await
            .unwrap()
            .unwrap();
        assert!(pending.await.unwrap().unwrap_err().contains("canceled"));
        // The replacement may reuse the freed strict port, so assert the
        // canceled child process itself died rather than its old port.
        gone(pending_pid).await;
        assert_eq!(manager.list().await[0].id, replacement.id);
        manager.stop_all().await;
        closed(replacement.port).await;
        assert!(manager.list().await.is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn application_quit_kills_preview_and_helpers_without_polling_async_cleanup() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::write(root.join("index.html"), "quit fixture").unwrap();
        fs::write(root.join("ignore-terminate"), "").unwrap();
        fs::write(root.join("spawn-helper"), "").unwrap();
        let processes = ProcessGroups::default();
        let manager = fixture(root, Duration::from_secs(3)).with_processes(processes.clone());
        let running = manager
            .toggle("ws".into(), root.to_owned(), None)
            .await
            .unwrap()
            .unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        let helper_port: u16 = loop {
            if let Ok(port) = fs::read_to_string(root.join("helper-port"))
                && let Ok(port) = port.parse()
            {
                break port;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "preview helper did not start"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        // Do not yield to Tokio after closing. AppKit's short quit allowance
        // cannot depend on the engine actor or a graceful SIGTERM being polled.
        processes.close();
        let deadline = std::time::Instant::now() + Duration::from_millis(150);
        loop {
            let parent =
                std::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, running.port));
            let helper = std::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, helper_port));
            if parent.is_err() && helper.is_err() {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "owned preview survived application quit"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        let error = manager
            .toggle("another".into(), root.to_owned(), None)
            .await
            .unwrap_err();
        assert!(
            error.contains("shutting down"),
            "late spawn escaped quit: {error}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn preview_readiness_failures_exit_diagnostics_and_shutdown_clean_up_children() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::write(root.join("index.html"), "preview").unwrap();
        fs::write(root.join("reject-ready"), "").unwrap();
        let manager = fixture(root, Duration::from_secs(3));
        let failure = manager
            .toggle("ws".into(), root.to_owned(), None)
            .await
            .unwrap_err();
        assert!(failure.contains("no page was found at /"), "{failure}");
        assert!(manager.list().await.is_empty());
        fs::remove_file(root.join("reject-ready")).unwrap();
        fs::write(root.join("delay-start"), "").unwrap();
        let manager = fixture(root, Duration::from_millis(100));
        let began = tokio::time::Instant::now();
        assert!(
            manager
                .toggle("ws".into(), root.to_owned(), None)
                .await
                .unwrap_err()
                .contains("did not become ready")
        );
        assert!(began.elapsed() < Duration::from_secs(2));
        assert!(manager.list().await.is_empty());
        fs::remove_file(root.join("delay-start")).unwrap();
        let executable = root.join("failure-cli");
        fs::write(
            &executable,
            "#!/bin/sh\nprintf '\\033[31mDeliberate Vite fixture failure\\033[0m' >&2\nexit 7\n",
        )
        .unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        let mut manager = PreviewManager::new(
            Ok(PreviewProgram {
                executable,
                arguments: Vec::new(),
            }),
            CancellationToken::new(),
            |_| {},
        );
        Arc::get_mut(&mut manager.0).unwrap().first_port = next_port();
        let failure = manager
            .toggle("ws".into(), root.to_owned(), None)
            .await
            .unwrap_err();
        assert!(
            failure.contains("Deliberate Vite fixture failure"),
            "{failure}"
        );
        assert!(!failure.contains('\u{1b}'));
        assert!(manager.list().await.is_empty());
        let manager = fixture(root, Duration::from_secs(3));
        let running = manager
            .toggle("ws".into(), root.to_owned(), None)
            .await
            .unwrap()
            .unwrap();
        manager.0.cancel.cancel();
        closed(running.port).await;
    }

    #[test]
    fn discovery_never_offers_reference_dependency_build_or_gitignored_directories() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        for directory in [
            ".git",
            "node_modules/pkg",
            "target/debug",
            "build-junk/vela-target",
            ".vela-recovery",
            "archive/vela-electron/chat-comparison",
        ] {
            let directory = root.join(directory);
            fs::create_dir_all(&directory).unwrap();
            fs::write(directory.join("index.html"), "not a user project").unwrap();
        }
        fs::create_dir_all(root.join("compiled")).unwrap();
        fs::write(root.join("compiled/index.html"), "gitignored output").unwrap();
        fs::write(root.join(".gitignore"), "compiled/\n").unwrap();
        fs::create_dir_all(root.join("projects/portfolio")).unwrap();
        fs::write(root.join("projects/portfolio/index.html"), "real project").unwrap();
        assert_eq!(
            target(&root, None).unwrap(),
            Target {
                directory: root.join("projects/portfolio"),
                entry: String::new()
            }
        );
        // Proximity to the workspace root decides between project pages, not
        // alphabetical order: `zeta` is shallowest even though `aaa` sorts
        // first and both are index pages.
        fs::create_dir_all(root.join("aaa/nested")).unwrap();
        fs::write(root.join("aaa/nested/index.html"), "deeper page").unwrap();
        fs::create_dir_all(root.join("zeta")).unwrap();
        fs::write(root.join("zeta/index.html"), "nearest page").unwrap();
        assert_eq!(
            target(&root, None).unwrap(),
            Target {
                directory: root.join("zeta"),
                entry: String::new()
            }
        );
        // An explicit request for a reference/build page fails for that target
        // instead of spawning Vite in a directory with no installed toolchain.
        for requested in [
            "archive/vela-electron/chat-comparison/index.html",
            "node_modules/pkg/index.html",
            "target/debug/index.html",
            "build-junk/vela-target/index.html",
            "compiled/index.html",
        ] {
            let error = target(&root, Some(requested)).unwrap_err();
            assert!(
                error.contains("is not a user project directory"),
                "{requested}: {error}"
            );
        }
        fs::remove_file(root.join(".gitignore")).unwrap();
        fs::remove_dir_all(root.join("compiled")).unwrap();
        fs::remove_dir_all(root.join("aaa")).unwrap();
        fs::remove_dir_all(root.join("zeta")).unwrap();
        fs::write(root.join("no-target.txt"), "no HTML here").unwrap();
        fs::remove_dir_all(root.join("projects")).unwrap();
        let error = target(&root, None).unwrap_err();
        assert!(error.contains("No HTML page was found"), "{error}");
    }

    #[cfg(unix)]
    async fn gone(pid: i32) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while process_alive(pid) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "preview child {pid} survived shutdown"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn one_failing_target_reports_its_own_error_and_a_sibling_keeps_serving() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        for directory in ["broken", "working"] {
            fs::create_dir_all(root.join(directory)).unwrap();
            fs::write(root.join(directory).join("index.html"), directory).unwrap();
        }
        fs::write(root.join("broken/reject-ready"), "").unwrap();
        let manager = fixture(root, Duration::from_secs(3));
        let error = manager
            .toggle(
                "ws".into(),
                root.to_owned(),
                Some("broken/index.html".into()),
            )
            .await
            .unwrap_err();
        assert!(error.contains("no page was found at /"), "{error}");
        assert!(error.contains("broken"), "the error names its target: {error}");
        assert!(!error.contains("working"), "the error is target-scoped: {error}");
        assert!(manager.list().await.is_empty());
        let sibling = manager
            .toggle(
                "ws".into(),
                root.to_owned(),
                Some("working/index.html".into()),
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            reqwest::get(&sibling.url)
                .await
                .unwrap()
                .text()
                .await
                .unwrap(),
            "working"
        );
        // A second failure of the broken target must not disturb the sibling.
        assert!(
            manager
                .toggle(
                    "ws".into(),
                    root.to_owned(),
                    Some("broken/index.html".into())
                )
                .await
                .is_err()
        );
        assert_eq!(manager.list().await.len(), 1);
        assert_eq!(
            reqwest::get(&sibling.url)
                .await
                .unwrap()
                .text()
                .await
                .unwrap(),
            "working"
        );
        manager.stop_all().await;
        closed(sibling.port).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stop_stop_workspace_and_stop_all_kill_the_preview_process_group() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::write(root.join("index.html"), "kill fixture").unwrap();
        // Ignore SIGTERM so only killing the whole process group works.
        fs::write(root.join("ignore-terminate"), "").unwrap();
        let manager = fixture(root, Duration::from_secs(3));

        let running = manager
            .toggle("ws".into(), root.to_owned(), None)
            .await
            .unwrap()
            .unwrap();
        let pid = *manager.recorded_pids().last().expect("child is recorded");
        manager.stop(&running.id).await;
        gone(pid).await;

        manager
            .toggle("ws".into(), root.to_owned(), None)
            .await
            .unwrap()
            .unwrap();
        let pid = *manager.recorded_pids().last().expect("child is recorded");
        manager.stop_workspace("ws").await;
        gone(pid).await;

        let running = manager
            .toggle("ws".into(), root.to_owned(), None)
            .await
            .unwrap()
            .unwrap();
        let pid = *manager.recorded_pids().last().expect("child is recorded");
        manager.stop_all().await;
        gone(pid).await;
        closed(running.port).await;

        // The application-quit path signals the registry synchronously.
        let running = manager
            .toggle("ws".into(), root.to_owned(), None)
            .await
            .unwrap()
            .unwrap();
        let pid = *manager.recorded_pids().last().expect("child is recorded");
        manager.0.processes.close();
        gone(pid).await;
        closed(running.port).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn startup_reap_kills_recorded_preview_children_and_ignores_reused_pids() {
        let temp = tempfile::tempdir().unwrap();
        let data = temp.path().join("data");
        fs::create_dir_all(&data).unwrap();
        let entry = temp.path().join("fixture-vite.js");
        fs::write(&entry, "// command-line token for the fake preview").unwrap();
        let entry = entry.to_string_lossy().into_owned();
        let spawn_fake = |marker: &str| {
            std::process::Command::new("/usr/bin/python3")
                .args(["-c", "import time; time.sleep(60)"])
                .arg(marker)
                .spawn()
                .unwrap()
        };
        let mut reaped = spawn_fake(&entry);
        let mut reused = spawn_fake("unrelated-long-running-command");
        let reaped_pid = i32::try_from(reaped.id()).unwrap();
        let reused_pid = i32::try_from(reused.id()).unwrap();
        fs::write(
            data.join(RECORD_FILE),
            serde_json::to_vec(&serde_json::json!({
                "version": 1,
                "children": [
                    { "pid": reaped_pid, "entry": entry },
                    { "pid": reused_pid, "entry": "/old/vite/bin/vite.js" },
                ]
            }))
            .unwrap(),
        )
        .unwrap();

        let manager = PreviewManager::new(
            Ok(PreviewProgram {
                executable: PathBuf::from("/usr/bin/true"),
                arguments: Vec::new(),
            }),
            CancellationToken::new(),
            |_| {},
        )
        .with_processes(ProcessGroups::load(Some(&data)));
        manager.reap_recorded().await;

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let status = loop {
            if let Some(status) = reaped.try_wait().unwrap() {
                break status;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "startup reaping did not kill the recorded preview child"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        assert!(!status.success(), "the recorded child was signalled");
        gone(reaped_pid).await;
        assert!(
            reused.try_wait().unwrap().is_none(),
            "a reused pid must not be killed"
        );
        let saved: serde_json::Value =
            serde_json::from_slice(&fs::read(data.join(RECORD_FILE)).unwrap()).unwrap();
        assert_eq!(
            saved["children"].as_array().unwrap().len(),
            0,
            "handled records are forgotten"
        );
        // SAFETY: test-owned fake process created above.
        unsafe {
            libc::kill(reused_pid, libc::SIGKILL);
        }
        let _ = reused.wait();
    }

    /// Discovery runs against the app process current directory, but the Vite
    /// child gets `current_dir(target.directory)`. A relative tool root (or
    /// override) therefore passed the is_file checks and then turned into the
    /// raw spawn error "Could not start Vite: No such file or directory".
    #[cfg(unix)]
    #[tokio::test]
    async fn relative_preview_tool_paths_resolve_before_the_child_changes_directory() {
        use std::os::unix::fs::PermissionsExt;
        struct Restore(&'static str, Option<OsString>);
        impl Drop for Restore {
            fn drop(&mut self) {
                match &self.1 {
                    Some(value) => unsafe { std::env::set_var(self.0, value) },
                    None => unsafe { std::env::remove_var(self.0) },
                }
            }
        }
        static ENV: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let cwd = std::env::current_dir().unwrap();
        let temp = tempfile::tempdir_in(&cwd).unwrap();
        let root = temp.path();
        let workspace = root.join("site");
        fs::create_dir_all(&workspace).unwrap();
        fs::write(workspace.join("index.html"), "relative preview").unwrap();
        let node = root.join("preview/toolchain/node/bin/node");
        fs::create_dir_all(node.parent().unwrap()).unwrap();
        let vite = root.join("preview/deps/node_modules/vite/bin/vite.js");
        fs::create_dir_all(vite.parent().unwrap()).unwrap();
        fs::write(&vite, "placeholder vite entry").unwrap();
        let server = root.join("fake-vite.py");
        fs::write(
            &server,
            "import http.server, sys\nport = int(sys.argv[sys.argv.index('--port') + 1])\nclass Handler(http.server.SimpleHTTPRequestHandler):\n    def log_message(self, *args): pass\nhttp.server.ThreadingHTTPServer(('127.0.0.1', port), Handler).serve_forever()\n",
        )
        .unwrap();
        fs::write(
            &node,
            format!("#!/bin/sh\nexec /usr/bin/python3 '{}' \"$@\"\n", server.display()),
        )
        .unwrap();
        fs::set_permissions(&node, fs::Permissions::from_mode(0o755)).unwrap();
        let relative = root.strip_prefix(&cwd).unwrap().join("preview");
        let program = {
            let _env = ENV.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let _node_restore = Restore("VELA_PREVIEW_NODE", std::env::var_os("VELA_PREVIEW_NODE"));
            let _vite_restore = Restore("VELA_PREVIEW_VITE", std::env::var_os("VELA_PREVIEW_VITE"));
            let _root_restore = Restore("VELA_PREVIEW_ROOT", std::env::var_os("VELA_PREVIEW_ROOT"));
            unsafe {
                std::env::remove_var("VELA_PREVIEW_NODE");
                std::env::remove_var("VELA_PREVIEW_VITE");
                std::env::set_var("VELA_PREVIEW_ROOT", &relative);
            }
            let program = PreviewProgram::discover().expect("relative preview toolchain root");
            assert!(
                program.executable.is_absolute(),
                "discovery must resolve the node path before Vela runs the child in its target: {:?}",
                program.executable
            );
            assert!(Path::new(&program.arguments[0]).is_absolute());
            program
        };
        let mut manager = PreviewManager::new(Ok(program), CancellationToken::new(), |_| {});
        Arc::get_mut(&mut manager.0).unwrap().first_port = next_port();
        let started = manager
            .toggle("ws".into(), workspace.clone(), None)
            .await
            .expect("relative preview tool paths must spawn");
        let started = started.unwrap();
        assert_eq!(
            reqwest::get(&started.url).await.unwrap().text().await.unwrap(),
            "relative preview"
        );
        manager.stop_all().await;
    }
}
