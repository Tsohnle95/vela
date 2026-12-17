use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use serde_json::Value;
use tokio::sync::{broadcast, mpsc};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use vela_core::document::ExternalChange;
use vela_core::event::{
    AgentEvent, InboxInput, InboxInputKind, PermissionRequest, TodoItem,
};
use vela_core::runtime::{
    AgentInfo, CommandOption, FormRequest, InboxItem, ModelInfo, PermissionReply, PromptFile,
    ProviderIntegration, RuntimeId,
};
use vela_core::session::SessionSummary;
use vela_core::transcript::{Message, Role, Transcript};
use vela_core::warm::WarmEntry;

use crate::persist::{Settings, TangentBoundary};
use crate::runtime_registry::{
    ActiveRuntime, RuntimeConnection, RuntimeRegistry, RuntimeShutdown,
};
use crate::store::{SessionView, Store};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnectionState {
    Connecting,
    Ready,
    Disconnected,
    Error,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SassLogLevel {
    Info,
    Warning,
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SassLine {
    pub time_ms: u64,
    pub level: SassLogLevel,
    pub message: String,
}
pub(crate) fn sass_log_time() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u64::MAX as u128) as u64
}

/// Deliberately has no Debug implementation: this request owns a credential.
pub struct ProviderKeyConnection {
    pub request_id: u64,
    pub session_id: String,
    pub directory: String,
    pub integration_id: String,
    pub key: String,
    pub label: String,
    pub answers: serde_json::Map<String, Value>,
}

pub struct ProviderCredentialRemoval {
    pub request_id: u64,
    pub session_id: String,
    pub directory: String,
    pub integration_id: String,
    pub credential_id: String,
}

#[derive(Clone, Debug)]
pub enum EngineUpdate {
    WorkspaceFiles {
        directory: String,
        generation: u64,
        changes: Arc<Vec<crate::observation::ObservedFile>>,
        tree_changed: bool,
        git_changed: bool,
        error: Option<String>,
    },
    Previews,
    PreviewFinished {
        request_id: u64,
        session_id: Option<String>,
        result: Result<Option<crate::preview::PreviewServer>, String>,
    },
    RuntimeFinished {
        request_id: u64,
        result: Result<crate::runtime::RuntimeResult, String>,
    },
    RuntimeInfo {
        request_id: u64,
        cli_version: Option<String>,
        capabilities: crate::runtime::RuntimeCapabilities,
    },
    /// Capability manifest for the selected harness, pushed whenever the
    /// selection changes or connects. Settings/UI gates must not wait for a
    /// Settings probe, and a disconnected selection publishes the neutral
    /// manifest instead of the previously connected runtime's.
    RuntimeCapabilities {
        capabilities: crate::runtime::RuntimeCapabilities,
    },
    /// Probed DeepSeek Harness CLI version. `None` means the CLI is not on
    /// Vela's PATH (or did not report a version); it is not a runtime error.
    HarnessInfo {
        request_id: u64,
        version: Option<String>,
    },
    SettingsApplied {
        error: Option<String>,
    },
    Connection,
    Sessions,
    WorkspaceOpened {
        directory: String,
        result: Result<String, String>,
    },
    /// A project was opened without creating an OpenCode session. File and
    /// editor operations work against this transient workspace view; the first
    /// prompt promotes it to a real session.
    DraftWorkspaceOpened {
        id: String,
        directory: String,
    },
    Session(String),
    SessionRemoved(String),
    SessionDeleteFinished {
        request_id: u64,
        session_id: String,
        error: Option<String>,
    },
    Permissions,
    PermissionAsked(PermissionRequest),
    Todo(String),
    TerminalData {
        id: String,
        data: Arc<Vec<u8>>,
    },
    TerminalExit {
        id: String,
        code: Option<i32>,
    },
    Directory {
        request_id: u64,
        rel: String,
        entries: Vec<crate::files::FileEntry>,
        error: Option<String>,
    },
    EntryResolved {
        request_id: u64,
        path: Option<std::path::PathBuf>,
        error: Option<String>,
    },
    EntryRemoved {
        request: crate::files::RemoveEntryRequest,
        error: Option<String>,
    },
    EntriesImported {
        request: crate::imports::Request,
        outcomes: Vec<crate::imports::Outcome>,
        error: Option<String>,
    },
    EntryDetached {
        request: crate::detach::Request,
        path: Option<std::path::PathBuf>,
        error: Option<String>,
    },
    EntryRenamed {
        request: crate::files::RenameEntryRequest,
        new_rel: Option<String>,
        snapshots: Vec<crate::files::RenameSnapshot>,
        error: Option<String>,
    },
    EntryCreated {
        request: crate::files::CreateEntryRequest,
        rel: Option<String>,
        error: Option<String>,
    },
    FileContent {
        request_id: u64,
        rel: String,
        content: Option<String>,
        deleted: bool,
        error: Option<String>,
    },
    FileSaved {
        request_id: u64,
        rel: String,
        error: Option<String>,
        conflict: Option<ExternalChange>,
    },
    Recovery {
        session_id: String,
        records: Vec<crate::recovery::RecoveryRecord>,
    },
    RecoveryFailed {
        session_id: String,
        error: String,
    },
    GitStatus {
        request_id: u64,
        entries: Vec<crate::git::GitEntry>,
        error: Option<String>,
    },
    GitDiff {
        request_id: u64,
        rel: String,
        content: Option<String>,
        full: Option<String>,
        error: Option<String>,
    },
    Catalog {
        session_id: String,
        models: Vec<ModelInfo>,
        agents: Vec<AgentInfo>,
        default_model: Option<ModelInfo>,
        error: Option<String>,
    },
    ProviderUsage {
        request_id: u64,
        results: Vec<crate::provider_usage::ProviderUsageResult>,
    },
    Providers {
        request_id: u64,
        session_id: String,
        providers: Vec<ProviderIntegration>,
        error: Option<String>,
    },
    ProviderConnected {
        request_id: u64,
        session_id: String,
        integration_id: String,
        error: Option<String>,
    },
    ProviderCredentialRemoved {
        request_id: u64,
        session_id: String,
        integration_id: String,
        credential_id: String,
        error: Option<String>,
    },
    ProviderOAuth {
        flow_id: u64,
        session_id: String,
        integration_id: String,
        state: crate::ProviderOAuthState,
    },
    Selection {
        session_id: String,
        model: Option<ModelInfo>,
        agent: Option<String>,
    },
    Inbox {
        session_id: String,
        items: Vec<InboxItem>,
        error: Option<String>,
    },
    Forms {
        session_id: String,
        forms: Vec<FormRequest>,
        error: Option<String>,
    },
    FormFinished {
        request_id: u64,
        session_id: String,
        form_id: String,
        error: Option<String>,
    },
    LocalQueue(String),
    SessionSettled {
        session_id: String,
        stalled: bool,
    },
    RevertFinished {
        request_id: u64,
        session_id: String,
        error: Option<String>,
    },
    RevertStaged {
        session_id: String,
    },
    /// Confirmation for `BeginTangent`. `boundary` is the boundary now in
    /// force: a repeated Begin reports the existing anchor rather than moving
    /// it mid-tangent. `error` is set only for a rejected Begin.
    TangentStarted {
        request_id: u64,
        session_id: String,
        boundary: Option<TangentBoundary>,
        error: Option<String>,
    },
    /// The tangent boundary changed without a request completing, as on
    /// success/failure of the recovery performed when a session is opened.
    /// `boundary: None` means the main transcript is no longer filtered.
    TangentChanged {
        session_id: String,
        boundary: Option<TangentBoundary>,
    },
    /// `EndTangent` completed (or was rejected). The side conversation is in
    /// the runtime's history only when `error` is set; the boundary is then
    /// retained for a retry.
    TangentFinished {
        request_id: u64,
        session_id: String,
        error: Option<String>,
    },
    SlashCommandFinished {
        request_id: u64,
        session_id: String,
        error: Option<String>,
    },
    CommandCatalog {
        session_id: String,
        commands: Vec<CommandOption>,
        error: Option<String>,
    },
    References {
        request_id: u64,
        session_id: String,
        files: Vec<String>,
        error: Option<String>,
    },
    Validation {
        request_id: u64,
        session_id: String,
        path: String,
        diagnostics: Vec<crate::validation::Diagnostic>,
        error: Option<String>,
    },
    Sass {
        session_id: String,
        state: crate::SassWatchState,
    },
    AppUpdate {
        request_id: u64,
        status: crate::app_update::AppUpdateStatus,
    },
    Error(String),
}

#[derive(Clone, Debug)]
pub struct EngineConfig {
    pub warm_sessions: usize,
    pub warm_bytes: usize,
    pub data_dir: Option<PathBuf>,
    pub service_file: Option<PathBuf>,
    pub opencode_binary: Option<PathBuf>,
    /// DeepSeek Harness launcher. Defaults to PATH/`VELA_DSH_BINARY`.
    pub dsh_binary: Option<PathBuf>,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            warm_sessions: 6,
            warm_bytes: 96 * 1024 * 1024,
            data_dir: None,
            service_file: None,
            opencode_binary: None,
            dsh_binary: None,
        }
    }
}

/// An open request whose authoritative HTTP snapshot is still in flight.
/// Transcript events continue publishing while HTTP is pending. A bounded copy
/// allows replay against an older successful response; on overflow keep the
/// live transcript instead of installing an unreconcilable response.
struct SessionLoad {
    generation: uuid::Uuid,
    events: Option<Vec<AgentEvent>>,
    // Local sends bypass the runtime event stream. Remember their position
    // in that stream while the older history request is in flight.
    submissions: Vec<(usize, String)>,
    event_bytes: usize,
}

impl SessionLoad {
    fn new(generation: uuid::Uuid) -> Self {
        Self { generation, events: Some(Vec::new()), submissions: Vec::new(), event_bytes: 0 }
    }

    fn record(&mut self, event: &AgentEvent, wire: &Value) {
        fn bytes(value: &Value) -> usize {
            std::mem::size_of::<Value>() + match value {
                Value::String(text) => text.len(),
                Value::Array(items) => items.iter().map(bytes).sum(),
                Value::Object(items) => items.iter().map(|(key, value)| key.len() + bytes(value)).sum(),
                _ => 0,
            }
        }
        let Some(events) = &mut self.events else { return; };
        self.event_bytes = self.event_bytes.saturating_add(bytes(wire));
        if events.len() >= 4096 || self.event_bytes > 8 * 1024 * 1024 {
            self.events = None;
        } else {
            events.push(event.clone());
        }
    }
}

fn pending_submissions(
    live: &Transcript,
    history: &Transcript,
    submissions: Vec<(usize, String)>,
) -> Vec<(usize, vela_core::transcript::Message)> {
    use vela_core::transcript::Role;
    let mut canonical = history.messages().iter()
        .filter(|m| m.role == Role::User && live.message(&m.id).is_none())
        .collect::<Vec<_>>();
    submissions.into_iter().filter_map(|(offset, id)| {
        // A canonical live event may already have replaced this local ID.
        let local = live.message(&id)?;
        let text = local.parts.first()?.kind.text();
        if let Some(index) = canonical.iter().position(|m| {
            m.created_at >= local.created_at && m.parts.first().is_some_and(|p| p.kind.text() == text)
        }) {
            canonical.remove(index);
            return None;
        }
        Some((offset, local.clone()))
    }).collect()
}

fn restore_submission(transcript: &mut Transcript, message: vela_core::transcript::Message) {
    let text = message.parts[0].kind.text().to_owned();
    transcript.upsert_local_user(message.id, text, message.created_at, message.attachments);
}

#[test]
fn late_history_keeps_the_first_prompt_and_attachments_once() {
    use vela_core::transcript::{Message, Role};
    let mut live = Transcript::new();
    live.upsert_local_user("local:new".into(), "repeat".into(), 10, vec!["note.txt".into()]);
    let mut snapshot = Transcript::new();
    snapshot.hydrate(vec![Message::text("older", Role::User, 1, "repeat")]);
    let sent = vec![(0, "local:new".to_owned())];
    let pending = pending_submissions(&live, &snapshot, sent.clone());
    assert_eq!(pending.len(), 1);
    restore_submission(&mut snapshot, pending[0].1.clone());
    assert_eq!(snapshot.messages()[1].attachments, ["note.txt"]);
    snapshot.hydrate(vec![Message::text("server", Role::User, 11, "repeat")]);
    assert!(pending_submissions(&live, &snapshot, sent).is_empty());
}

fn history_already_settled(
    event: &AgentEvent,
    completed: &HashMap<&str, &vela_core::transcript::Message>,
) -> bool {
    match event {
        AgentEvent::StepStarted { message_id, .. }
        | AgentEvent::StepEnded { message_id, .. }
        | AgentEvent::StepFailed { message_id, .. } => completed.contains_key(message_id.as_str()),
        AgentEvent::TextStarted { message_id, part_id, .. }
        | AgentEvent::TextDelta { message_id, part_id, .. }
        | AgentEvent::TextEnded { message_id, part_id, .. }
        | AgentEvent::ReasoningStarted { message_id, part_id, .. }
        | AgentEvent::ReasoningDelta { message_id, part_id, .. }
        | AgentEvent::ReasoningEnded { message_id, part_id, .. } => completed
            .get(message_id.as_str())
            .is_some_and(|message| message.part(part_id).is_some()),
        // A tool can finish after its assistant prose is settled.
        _ => false,
    }
}

/// Match prefixes only for parts that changed by append during this load.
/// The live value supplies the baseline without copying it on every delta.
fn history_delta_overlap(
    events: &[AgentEvent],
    live: &Transcript,
    history: &Transcript,
) -> HashMap<(String, String), usize> {
    let mut appends = HashMap::<(&str, &str), String>::new();
    let mut replaced_messages = HashSet::new();
    let mut replaced_parts = HashSet::new();
    for event in events {
        match event {
            AgentEvent::TextDelta { message_id, part_id, delta, .. }
            | AgentEvent::ReasoningDelta { message_id, part_id, delta, .. } => {
                appends.entry((message_id, part_id)).or_default().push_str(delta);
            }
            AgentEvent::MessageUpsert { message, .. } => {
                replaced_messages.insert(message.id.as_str());
            }
            AgentEvent::MessageRemoved { message_id, .. } => {
                replaced_messages.insert(message_id.as_str());
            }
            AgentEvent::PartUpsert { message_id, part, .. } => {
                replaced_parts.insert((message_id.as_str(), part.id.as_str()));
            }
            AgentEvent::TextEnded { message_id, part_id, .. }
            | AgentEvent::ReasoningEnded { message_id, part_id, .. } => {
                replaced_parts.insert((message_id.as_str(), part_id.as_str()));
            }
            _ => {}
        }
    }
    appends
        .into_iter()
        .filter_map(|((message_id, part_id), appended)| {
            if replaced_messages.contains(message_id)
                || replaced_parts.contains(&(message_id, part_id))
            {
                return None;
            }
            let live_part = live.message(message_id)?.part(part_id)?;
            let history_part = history.message(message_id)?.part(part_id)?;
            let baseline = live_part.kind.text().strip_suffix(&appended)?;
            let overlap = history_part.kind.text().strip_prefix(baseline)?;
            (!overlap.is_empty() && appended.starts_with(overlap))
                .then(|| ((message_id.to_owned(), part_id.to_owned()), overlap.len()))
        })
        .collect()
}

/// One connected harness. The engine stores the seam trait object and never
/// names a concrete adapter type; [`RuntimeRegistry`] is the only place that
/// turns a selection into one.
struct Inner {
    settings: RwLock<Settings>,
    settings_writer: crate::persist::SettingsWriter,
    /// Wall-clock millis at engine spawn. A persisted tangent boundary older
    /// than this was written by a previous process (the app quit or crashed
    /// mid-tangent) and must be recovered when its session is opened.
    started_at: i64,
    message_queues: std::sync::Mutex<crate::message_queue::MessageQueues>,
    inbox_tracker: std::sync::Mutex<crate::inbox_tracker::InboxTracker>,
    store: RwLock<Store>,
    updates: broadcast::Sender<EngineUpdate>,
    commands: mpsc::UnboundedSender<Command>,
    cancel: CancellationToken,
    stopped: CancellationToken,
    observations: crate::observation::ObservationPool,
    #[cfg(unix)]
    preview_processes: crate::preview::ProcessGroups,
    config: EngineConfig,
    terminals:
        std::sync::Mutex<std::collections::HashMap<String, Arc<vela_terminal::pty::PtySession>>>,
    sass_watches: std::sync::Mutex<crate::sass_state::Watches>,
    session_loads: std::sync::Mutex<HashMap<String, SessionLoad>>,
    forms: std::sync::Mutex<HashMap<String, Vec<FormRequest>>>,
    validation_cancels: std::sync::Mutex<HashMap<u64, CancellationToken>>,
    /// Vela-scoped usage: rows, cumulative snapshots, and open drive windows.
    usage_ledger: std::sync::Mutex<crate::usage_ledger::UsageLedger>,
}

#[derive(Clone)]
pub struct Engine {
    inner: Arc<Inner>,
}

#[derive(Clone, Debug)]
pub struct TerminalCommand {
    pub id: String,
    pub cwd: String,
    pub program: String,
    pub args: Vec<String>,
    pub envs: Vec<(String, String)>,
    pub cols: u16,
    pub rows: u16,
}

enum Command {
    RetainEditorWorkspace {
        session_id: String,
        directory: String,
    },
    ReleaseEditorWorkspace(String),
    WriteDocument(vela_core::document::FileRequest),
    ReadDocument {
        request_id: u64,
        key: vela_core::document::DocumentKey,
    },
    LoadRecovery {
        session_id: String,
    },
    AcknowledgeRecovery {
        session_id: String,
        record_id: String,
    },
    TogglePreview {
        request_id: u64,
        session_id: String,
        entry: Option<String>,
    },
    StopPreview {
        request_id: u64,
        server_id: Option<String>,
    },
    ManageRuntime {
        request_id: u64,
        action: crate::runtime::RuntimeAction,
    },
    RuntimeFinished {
        request_id: u64,
        result: Result<crate::runtime::RuntimeSync, String>,
    },
    ReconnectFinished {
        attempt: u64,
        result: Result<(RuntimeConnection, PathBuf), String>,
    },
    LoadRuntimeInfo(u64),
    LoadHarnessInfo(u64),
    /// Tear down the active runtime and reconnect the same `Settings`
    /// selection. Never rewrites settings.
    Reconnect,
    ApplySettings(Settings),
    /// Recency bookkeeping from a session switch; coalesced in the background.
    RecordSession(String),
    SaveWindowSize(crate::window_state::WindowSize),
    OpenDirectory(String),
    OpenDraftWorkspace(String),
    CloseDraftWorkspace(String),
    OpenFileWorkspace {
        file: String,
        reply: tokio::sync::oneshot::Sender<Result<crate::FileWorkspace, String>>,
    },
    OpenById(String),
    RefreshSessions,
    DeleteSession {
        request_id: u64,
        session_id: String,
    },
    SessionDeletionFinished {
        request_id: u64,
        session_id: String,
        error: Option<String>,
    },
    Loaded {
        session_id: String,
        generation: uuid::Uuid,
        result: Result<(SessionSummary, Value), String>,
    },
    Prompt {
        tangent: bool,
        session_id: String,
        text: String,
        files: Vec<PromptFile>,
        delivery: Option<String>,
        retry: Option<(String, String)>,
    },
    RemoveQueued {
        directory: String,
        session_id: String,
        id: String,
    },
    ReorderQueued {
        directory: String,
        session_id: String,
        from: String,
        to: String,
    },
    RetryQueued {
        directory: String,
        session_id: String,
        id: String,
    },
    Interrupt(String),
    RevertSession {
        request_id: u64,
        session_id: String,
        message_id: String,
    },
    CommitRevert {
        request_id: u64,
        session_id: String,
    },
    ClearRevert {
        request_id: u64,
        session_id: String,
    },
    BeginTangent {
        request_id: u64,
        session_id: String,
        boundary_message_id: String,
    },
    EndTangent {
        request_id: u64,
        session_id: String,
    },
    /// Async result of an `EndTangent` revert, folded back into the command
    /// loop so the persisted boundary and the request completion are ordered
    /// with Begin/End instead of racing them.
    TangentRevertFinished {
        request_id: u64,
        session_id: String,
        boundary_message_id: String,
        error: Option<String>,
    },
    /// Async result of the recovery revert performed before a session opens.
    TangentRecoveryFinished {
        session_id: String,
        boundary_message_id: Option<String>,
        error: Option<String>,
    },
    Slash {
        request_id: u64,
        session_id: String,
        name: String,
        args: String,
    },
    RefreshCommands {
        session_id: String,
    },
    FindReferences {
        request_id: u64,
        session_id: String,
        query: String,
    },
    Validate {
        request_id: u64,
        session_id: String,
        path: String,
        content: String,
    },
    CheckAppUpdate {
        request_id: u64,
    },
    ValidateScss {
        request_id: u64,
        session_id: String,
        path: String,
        content: String,
    },
    CancelValidation {
        request_id: u64,
    },
    ReplyPermission {
        session_id: String,
        request_id: String,
        reply: PermissionReply,
    },
    RefreshPermissions,
    Close(String),
    SetDraft {
        session_id: String,
        draft: String,
    },
    SetScroll {
        session_id: String,
        top: f32,
        stick: bool,
    },
    StartTerminal {
        id: String,
        cwd: String,
        cols: u16,
        rows: u16,
    },
    TerminalExec(TerminalCommand),
    TerminalInput {
        id: String,
        bytes: Vec<u8>,
    },
    TerminalResize {
        id: String,
        cols: u16,
        rows: u16,
    },
    StopTerminal(String),
    ListDir {
        request_id: u64,
        session_id: String,
        rel: String,
    },
    CreateEntry(crate::files::CreateEntryRequest),
    ImportExternal(crate::imports::Request),
    DetachEntry(crate::detach::Request),
    ResolveEntry {
        request_id: u64,
        session: String,
        workspace: String,
        rel: String,
        directory: bool,
    },
    RemoveEntry(crate::files::RemoveEntryRequest),
    RenameEntry(crate::files::RenameEntryRequest),
    ReadFile {
        request_id: u64,
        session_id: String,
        rel: String,
    },
    WriteFile {
        request_id: u64,
        session_id: String,
        rel: String,
        content: String,
        expected: String,
        overwrite: bool,
    },
    GitStatus {
        request_id: u64,
        session_id: String,
    },
    GitDiff {
        request_id: u64,
        session_id: String,
        rel: String,
    },
    LoadCatalog {
        session_id: String,
    },
    LoadCatalogForDirectory {
        directory: String,
    },
    LoadProviderUsage {
        request_id: u64,
    },
    LoadProviders {
        request_id: u64,
        session_id: String,
    },
    ConnectProviderKey(ProviderKeyConnection),
    RemoveProviderCredential(ProviderCredentialRemoval),
    StartProviderOAuth(crate::ProviderOAuthRequest),
    ProviderOAuthCode {
        flow_id: u64,
        code: String,
    },
    CancelProviderOAuth(u64),
    ProviderOAuthFinished(u64),
    SwitchModel {
        session_id: String,
        model: ModelInfo,
    },
    SwitchAgent {
        session_id: String,
        agent_id: String,
    },
    RefreshInbox {
        session_id: String,
    },
    RefreshForms {
        session_id: String,
    },
    ReplyForm {
        request_id: u64,
        session_id: String,
        form_session_id: String,
        form_id: String,
        answers: serde_json::Map<String, Value>,
    },
    CancelForm {
        request_id: u64,
        session_id: String,
        form_session_id: String,
        form_id: String,
    },
    CancelInbox {
        session_id: String,
        inbox_id: String,
    },
    SteerInbox {
        session_id: String,
        inbox_id: String,
    },
    SassWatch {
        session_id: String,
        enabled: bool,
        reply: Option<tokio::sync::oneshot::Sender<Result<crate::SassWatchState, String>>>,
    },
    Shutdown,
    TranscriptEvent(AgentEvent),
}

/// Result of one spawned connection worker. `attempt` invalidates results from
/// a superseded harness selection or an older reconnect round.
struct ConnectionAttempt {
    attempt: u64,
    result: Result<RuntimeConnection, String>,
}

impl Engine {
    pub fn spawn(config: EngineConfig, runtime: &tokio::runtime::Handle) -> Self {
        let (updates, _) = broadcast::channel(1_024);
        let (commands, command_rx) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let observations = crate::observation::ObservationPool::new(updates.clone());
        let sass_watches =
            std::sync::Mutex::new(crate::sass_state::Watches::load(config.data_dir.as_deref()));
        let settings = Settings::load(config.data_dir.as_deref());
        // Persistence is coalesced in the background: the engine keeps the
        // authoritative copy and a switch burst collapses into one write.
        let settings_writer = crate::persist::SettingsWriter::spawn(
            runtime,
            config.data_dir.clone(),
            cancel.clone(),
            {
                let updates = updates.clone();
                move |error| {
                    let _ = updates.send(EngineUpdate::SettingsApplied { error });
                }
            },
        );
        let mut usage_ledger = crate::usage_ledger::UsageLedger::load(config.data_dir.as_deref());
        // A window persisted by a crashed/quit process is reaped rather than
        // reconciled: the gap may have been driven by another client, and only
        // Vela-dispatched turns may produce rows. Already-recorded rows stay,
        // and the (session, message) key guarantees replay cannot duplicate one.
        let recovered = usage_ledger.reap_recovered_windows(now());
        for window in &recovered {
            warn!(
                session = %window.session_id,
                opened_at = window.opened_at_ms,
                "reaped an in-flight usage window from a previous process; its unfetched tail is not recorded"
            );
        }
        let inner = Arc::new(Inner {
            settings: RwLock::new(settings),
            settings_writer,
            started_at: now(),
            message_queues: std::sync::Mutex::new(crate::message_queue::MessageQueues::load(
                config.data_dir.as_deref(),
            )),
            inbox_tracker: std::sync::Mutex::new(crate::inbox_tracker::InboxTracker::default()),
            store: RwLock::new(Store::new(config.warm_sessions, config.warm_bytes)),
            updates,
            commands: commands.clone(),
            cancel: cancel.clone(),
            stopped: CancellationToken::new(),
            observations,
            #[cfg(unix)]
            preview_processes: crate::preview::ProcessGroups::load(config.data_dir.as_deref()),
            config,
            terminals: std::sync::Mutex::new(std::collections::HashMap::new()),
            sass_watches,
            session_loads: std::sync::Mutex::new(HashMap::new()),
            forms: std::sync::Mutex::new(HashMap::new()),
            validation_cancels: std::sync::Mutex::new(HashMap::new()),
            usage_ledger: std::sync::Mutex::new(usage_ledger),
        });
        let engine = Self {
            inner: inner.clone(),
        };
        runtime.spawn(async move {
            let _stopped = inner.stopped.clone().drop_guard();
            run(inner, command_rx).await;
        });
        engine
    }

    pub fn subscribe(&self) -> broadcast::Receiver<EngineUpdate> {
        self.inner.updates.subscribe()
    }

    pub fn sessions(&self) -> Vec<SessionSummary> {
        self.read(|store| store.sessions_sorted())
    }

    pub fn connection(&self) -> ConnectionState {
        self.read(|store| store.connection)
    }

    pub fn view(&self, id: &str) -> Option<Arc<SessionView>> {
        self.read(|store| store.view(id))
    }

    /// Authoritative tombstone for reconciliation after missed invalidations.
    /// Absence from a paged session list alone never establishes deletion.
    pub fn session_is_retired(&self, id: &str) -> bool {
        self.read(|store| store.retired_sessions.contains(id))
    }

    pub fn active_view(&self) -> Option<Arc<SessionView>> {
        self.read(|store| store.active_view())
    }

    pub fn active_session(&self) -> Option<String> {
        self.read(|store| store.active_session.clone())
    }

    pub fn permissions(&self, session_id: &str) -> Vec<PermissionRequest> {
        self.read(|store| {
            store
                .permissions
                .get(session_id)
                .cloned()
                .unwrap_or_default()
        })
    }

    pub fn all_permissions(&self) -> Vec<PermissionRequest> {
        self.read(|store| store.permissions.values().flatten().cloned().collect())
    }

    pub fn todos(&self, session_id: &str) -> Vec<TodoItem> {
        self.read(|store| store.todos.get(session_id).cloned().unwrap_or_default())
    }

    pub fn usage(&self, session_id: &str) -> Option<vela_core::session::SessionUsage> {
        self.read(|store| store.usage.get(session_id).copied())
    }

    // ---- Vela-scoped usage ledger -----------------------------------------
    //
    // These read the durable ledger, not `store.usage` (the runtime's
    // cumulative snapshot). Totals are folded from rows on every read.

    pub fn usage_rows(&self) -> Vec<crate::usage_ledger::UsageRow> {
        self.inner
            .usage_ledger
            .lock()
            .expect("usage ledger lock")
            .rows()
            .to_vec()
    }

    pub fn usage_totals(&self) -> crate::usage_ledger::Totals {
        self.inner
            .usage_ledger
            .lock()
            .expect("usage ledger lock")
            .totals()
    }

    pub fn usage_totals_by_day(
        &self,
        boundary: crate::usage_ledger::DayBoundary,
    ) -> Vec<crate::usage_ledger::DayTotals> {
        self.inner
            .usage_ledger
            .lock()
            .expect("usage ledger lock")
            .totals_by_day(boundary)
    }

    pub fn usage_totals_by_provider(&self) -> Vec<crate::usage_ledger::GroupTotals> {
        self.inner
            .usage_ledger
            .lock()
            .expect("usage ledger lock")
            .totals_by_provider()
    }

    pub fn usage_totals_by_model(&self) -> Vec<crate::usage_ledger::GroupTotals> {
        self.inner
            .usage_ledger
            .lock()
            .expect("usage ledger lock")
            .totals_by_model()
    }

    pub fn usage_totals_by_agent(&self) -> Vec<crate::usage_ledger::GroupTotals> {
        self.inner
            .usage_ledger
            .lock()
            .expect("usage ledger lock")
            .totals_by_agent()
    }

    pub fn usage_totals_by_session(&self) -> Vec<crate::usage_ledger::SessionTotals> {
        self.inner
            .usage_ledger
            .lock()
            .expect("usage ledger lock")
            .totals_by_session()
    }

    /// Per-agent totals for one session. Child sessions are included only when
    /// `include_descendants` explicitly asks for the rollup.
    pub fn usage_totals_by_agent_for(
        &self,
        session_id: &str,
        include_descendants: bool,
    ) -> Vec<crate::usage_ledger::GroupTotals> {
        self.inner
            .usage_ledger
            .lock()
            .expect("usage ledger lock")
            .totals_by_agent_for(session_id, include_descendants)
    }

    /// Unattributable internal spend =
    /// `latest cumulative snapshot - first-window baseline - recorded rows`.
    /// Pre-Vela standalone spend sits at or below the baseline, so it never
    /// appears here. `None` until a baseline exists: unknown, never a guess.
    pub fn usage_unattributed(&self, session_id: &str) -> Option<crate::usage_ledger::Unattributed> {
        self.inner
            .usage_ledger
            .lock()
            .expect("usage ledger lock")
            .unattributed(session_id)
    }

    /// Exact driven/measured session coverage for the unattributable figure.
    /// The UI uses both counts so a measured subtotal is never presented as a
    /// complete answer.
    pub fn usage_unattributable_coverage(
        &self,
    ) -> crate::usage_ledger::UnattributableCoverage {
        self.inner
            .usage_ledger
            .lock()
            .expect("usage ledger lock")
            .unattributable_coverage()
    }

    pub fn usage_open_windows(&self) -> Vec<crate::usage_ledger::DriveWindow> {
        self.inner
            .usage_ledger
            .lock()
            .expect("usage ledger lock")
            .open_windows()
    }

    pub fn usage_ledger_warnings(&self) -> Vec<String> {
        self.inner
            .usage_ledger
            .lock()
            .expect("usage ledger lock")
            .warnings()
            .to_vec()
    }

    pub fn endpoint(&self) -> Option<String> {
        self.read(|store| store.endpoint.clone())
    }

    pub fn last_error(&self) -> Option<String> {
        self.read(|store| store.last_error.clone())
    }

    pub fn open_views(&self) -> usize {
        self.read(|store| store.views.len())
    }

    pub fn open_session_ids(&self) -> Vec<String> {
        self.read(|store| store.views.keys().cloned().collect())
    }

    pub fn warm_len(&self) -> usize {
        self.read(|store| store.warm.len())
    }

    pub fn retained_bytes(&self) -> usize {
        self.read(|store| store.warm.retained_bytes())
    }

    pub fn protocol_drift(&self) -> Vec<(String, u64)> {
        self.read(|store| {
            let mut drift: Vec<_> = store
                .protocol_drift
                .iter()
                .map(|(event, count)| (event.clone(), *count))
                .collect();
            drift.sort();
            drift
        })
    }

    pub fn settings(&self) -> Settings {
        self.inner
            .settings
            .read()
            .expect("settings lock")
            .clone()
    }

    pub fn warm_limits(&self) -> (usize, usize) {
        self.read(|store| (store.warm.limit(), store.warm.byte_budget()))
    }

    /// Persist preferences and hand the normalized snapshot to the engine so
    /// warm-cache limits and `settings()` agree with the Settings UI immediately
    /// instead of only after the next launch.
    pub fn apply_settings(&self, settings: Settings) {
        self.send(Command::ApplySettings(settings));
    }

    /// Tear down the active runtime and reconnect the same selection without
    /// touching `Settings`. Safe while a connect is already in flight (the
    /// request is folded into it) and while disconnected (it retries). A
    /// failed attempt publishes `Disconnected` with the runtime's error, so a
    /// later call can retry again.
    pub fn reconnect(&self) {
        self.send(Command::Reconnect);
    }

    /// Record the active session without blocking the caller on the settings
    /// file. The engine owns the authoritative copy and coalesces the write.
    pub fn record_session(&self, session_id: impl Into<String>) {
        self.send(Command::RecordSession(session_id.into()));
    }

    pub fn data_dir(&self) -> Option<PathBuf> {
        self.inner.config.data_dir.clone()
    }

    pub fn save_window_size(&self, size: crate::window_state::WindowSize) {
        self.send(Command::SaveWindowSize(size));
    }

    pub fn load_runtime_info(&self, request_id: u64) {
        self.send(Command::LoadRuntimeInfo(request_id));
    }

    /// Probe the DeepSeek Harness CLI off the render thread.
    pub fn load_harness_info(&self, request_id: u64) {
        self.send(Command::LoadHarnessInfo(request_id));
    }

    pub fn manage_runtime(&self, request_id: u64, action: crate::runtime::RuntimeAction) {
        self.send(Command::ManageRuntime { request_id, action });
    }

    pub fn preview_servers(&self) -> Vec<crate::preview::PreviewServer> {
        self.read(|store| store.preview_servers.clone())
    }

    pub fn toggle_preview(&self, request_id: u64, session_id: String, entry: Option<String>) {
        self.send(Command::TogglePreview {
            request_id,
            session_id,
            entry,
        });
    }

    pub fn stop_preview(&self, request_id: u64, server_id: Option<String>) {
        self.send(Command::StopPreview {
            request_id,
            server_id,
        });
    }

    pub fn open_directory(&self, directory: impl Into<String>) {
        self.send(Command::OpenDirectory(directory.into()));
    }

    pub fn open_draft_workspace(&self, directory: impl Into<String>) {
        self.send(Command::OpenDraftWorkspace(directory.into()));
    }

    pub fn close_draft_workspace(&self, id: impl Into<String>) {
        self.send(Command::CloseDraftWorkspace(id.into()));
    }
    /// Create the selected file's conversation without changing active context.
    /// The caller activates the returned session only if its request is current.
    pub async fn open_file_workspace(
        &self,
        file: impl Into<String>,
    ) -> Result<crate::FileWorkspace, String> {
        let (reply, receiver) = tokio::sync::oneshot::channel();
        self.send(Command::OpenFileWorkspace {
            file: file.into(),
            reply,
        });
        receiver
            .await
            .map_err(|_| "Vela stopped before opening the file workspace".to_owned())?
    }

    pub fn open_session(&self, session_id: impl Into<String>) {
        self.send(Command::OpenById(session_id.into()));
    }

    pub fn refresh_sessions(&self) {
        self.send(Command::RefreshSessions);
    }

    pub fn prompt(&self, session_id: impl Into<String>, text: impl Into<String>) {
        self.send(Command::Prompt {
            tangent: false,
            session_id: session_id.into(),
            text: text.into(),
            files: Vec::new(),
            delivery: None,
            retry: None,
        });
    }

    /// Queue a follow-up while the current run is still active.
    pub fn queue_prompt(&self, session_id: impl Into<String>, text: impl Into<String>) {
        self.send(Command::Prompt {
            tangent: false,
            session_id: session_id.into(),
            text: text.into(),
            files: Vec::new(),
            delivery: Some("queue".into()),
            retry: None,
        });
    }

    /// Send the complete staged prompt in one request, including file-only prompts.
    pub fn prompt_with_files(
        &self,
        session_id: impl Into<String>,
        text: impl Into<String>,
        files: Vec<PromptFile>,
        queued: bool,
    ) {
        self.prompt_with_behavior(
            session_id,
            text,
            files,
            queued.then_some(crate::message_queue::FollowUpBehavior::Queue),
        );
    }

    pub fn prompt_with_behavior(
        &self,
        session_id: impl Into<String>,
        text: impl Into<String>,
        files: Vec<PromptFile>,
        delivery: Option<crate::message_queue::FollowUpBehavior>,
    ) {
        self.send(Command::Prompt {
            tangent: false,
            session_id: session_id.into(),
            text: text.into(),
            files,
            delivery: delivery.map(|behavior| behavior.as_str().into()),
            retry: None,
        });
    }

    pub fn local_queue(
        &self,
        directory: &str,
        session_id: &str,
    ) -> Vec<crate::message_queue::QueuedPrompt> {
        self.inner
            .message_queues
            .lock()
            .expect("message queue lock")
            .list(directory, session_id)
    }

    pub fn remove_queued(&self, directory: String, session_id: String, id: String) {
        self.send(Command::RemoveQueued {
            directory,
            session_id,
            id,
        });
    }

    pub fn reorder_queued(&self, directory: String, session_id: String, from: String, to: String) {
        self.send(Command::ReorderQueued {
            directory,
            session_id,
            from,
            to,
        });
    }

    pub fn retry_queued(&self, directory: String, session_id: String, id: String) {
        self.send(Command::RetryQueued {
            directory,
            session_id,
            id,
        });
    }

    pub fn interrupt(&self, session_id: impl Into<String>) {
        self.send(Command::Interrupt(session_id.into()));
    }

    pub fn revert_session(
        &self,
        request_id: u64,
        session_id: impl Into<String>,
        message_id: impl Into<String>,
    ) {
        self.send(Command::RevertSession {
            request_id,
            session_id: session_id.into(),
            message_id: message_id.into(),
        });
    }

    pub fn commit_revert(&self, request_id: u64, session_id: impl Into<String>) {
        self.send(Command::CommitRevert {
            request_id,
            session_id: session_id.into(),
        });
    }

    pub fn clear_revert(&self, request_id: u64, session_id: impl Into<String>) {
        self.send(Command::ClearRevert {
            request_id,
            session_id: session_id.into(),
        });
    }

    /// Start a tangent at `boundary_message_id`. Prompts then go to the same
    /// session; ending the tangent reverts the runtime's history to this id.
    pub fn begin_tangent(
        &self,
        request_id: u64,
        session_id: impl Into<String>,
        boundary_message_id: impl Into<String>,
    ) {
        self.send(Command::BeginTangent {
            request_id,
            session_id: session_id.into(),
            boundary_message_id: boundary_message_id.into(),
        });
    }

    /// Only explicitly submitted side prompts can authorize tangent cleanup.
    pub fn prompt_tangent(&self, session_id: String, text: String) {
        self.send(Command::Prompt {
            tangent: true, session_id, text, files: Vec::new(), delivery: None, retry: None,
        });
    }

    /// Remove only verified tangent messages. Always preserve working tree edits.
    pub fn end_tangent(&self, request_id: u64, session_id: impl Into<String>, _files: bool) {
        self.send(Command::EndTangent {
            request_id,
            session_id: session_id.into(),
        });
    }

    /// The tangent boundary the main transcript must filter after, if any.
    /// The UI hides messages following this id while a tangent is live.
    pub fn tangent(&self, session_id: &str) -> Option<TangentBoundary> {
        self.inner.tangent(session_id)
    }

    pub fn run_slash_command(
        &self,
        request_id: u64,
        session_id: impl Into<String>,
        name: impl Into<String>,
        args: impl Into<String>,
    ) {
        self.send(Command::Slash {
            request_id,
            session_id: session_id.into(),
            name: name.into(),
            args: args.into(),
        });
    }

    pub fn refresh_commands(&self, session_id: impl Into<String>) {
        self.send(Command::RefreshCommands {
            session_id: session_id.into(),
        });
    }

    pub fn find_references(
        &self,
        request_id: u64,
        session_id: impl Into<String>,
        query: impl Into<String>,
    ) {
        self.send(Command::FindReferences {
            request_id,
            session_id: session_id.into(),
            query: query.into(),
        });
    }

    pub fn validate_document(
        &self,
        request_id: u64,
        session_id: impl Into<String>,
        path: impl Into<String>,
        content: impl Into<String>,
    ) {
        self.send(Command::Validate {
            request_id,
            session_id: session_id.into(),
            path: path.into(),
            content: content.into(),
        });
    }

    /// Check the latest published GitHub release without leaving the UI thread.
    pub fn check_app_update(&self, request_id: u64) {
        self.send(Command::CheckAppUpdate { request_id });
    }

    pub fn validate_scss(
        &self,
        request_id: u64,
        session_id: impl Into<String>,
        path: impl Into<String>,
        content: impl Into<String>,
    ) {
        self.send(Command::ValidateScss {
            request_id,
            session_id: session_id.into(),
            path: path.into(),
            content: content.into(),
        });
    }

    pub fn cancel_validation(&self, request_id: u64) {
        self.send(Command::CancelValidation { request_id });
    }

    pub fn reply_permission(
        &self,
        session_id: impl Into<String>,
        request_id: impl Into<String>,
        reply: PermissionReply,
    ) {
        self.send(Command::ReplyPermission {
            session_id: session_id.into(),
            request_id: request_id.into(),
            reply,
        });
    }

    pub fn refresh_permissions(&self) {
        self.send(Command::RefreshPermissions);
    }

    pub fn delete_session(&self, request_id: u64, session_id: impl Into<String>) {
        self.send(Command::DeleteSession {
            request_id,
            session_id: session_id.into(),
        });
    }

    pub fn close_session(&self, session_id: impl Into<String>) {
        self.send(Command::Close(session_id.into()));
    }

    pub fn set_draft(&self, session_id: impl Into<String>, draft: impl Into<String>) {
        self.send(Command::SetDraft {
            session_id: session_id.into(),
            draft: draft.into(),
        });
    }

    pub fn set_scroll(&self, session_id: impl Into<String>, top: f32, stick_to_bottom: bool) {
        self.send(Command::SetScroll {
            session_id: session_id.into(),
            top,
            stick: stick_to_bottom,
        });
    }

    pub fn list_dir(&self, request_id: u64, session_id: impl Into<String>, rel: impl Into<String>) {
        self.send(Command::ListDir {
            request_id,
            session_id: session_id.into(),
            rel: rel.into(),
        });
    }

    pub fn resolve_entry(&self, request_id: u64, session: String, workspace: String, rel: String) {
        self.send(Command::ResolveEntry {
            request_id,
            session,
            workspace,
            rel,
            directory: false,
        });
    }
    pub fn resolve_terminal_directory(
        &self,
        request_id: u64,
        session: String,
        workspace: String,
        rel: String,
    ) {
        self.send(Command::ResolveEntry {
            request_id,
            session,
            workspace,
            rel,
            directory: true,
        });
    }
    pub fn remove_entry(&self, request: crate::files::RemoveEntryRequest) {
        self.send(Command::RemoveEntry(request));
    }
    pub fn rename_entry(&self, request: crate::files::RenameEntryRequest) {
        self.send(Command::RenameEntry(request));
    }

    pub fn create_entry(&self, request: crate::files::CreateEntryRequest) {
        self.send(Command::CreateEntry(request));
    }

    pub fn read_file(
        &self,
        request_id: u64,
        session_id: impl Into<String>,
        rel: impl Into<String>,
    ) {
        self.send(Command::ReadFile {
            request_id,
            session_id: session_id.into(),
            rel: rel.into(),
        });
    }

    pub fn write_file(
        &self,
        request_id: u64,
        session_id: impl Into<String>,
        rel: impl Into<String>,
        content: impl Into<String>,
        expected: impl Into<String>,
        overwrite: bool,
    ) {
        self.send(Command::WriteFile {
            request_id,
            session_id: session_id.into(),
            rel: rel.into(),
            content: content.into(),
            expected: expected.into(),
            overwrite,
        });
    }

    pub fn retain_editor_workspace(&self, session_id: String, directory: String) {
        self.send(Command::RetainEditorWorkspace {
            session_id,
            directory,
        });
    }

    pub fn release_editor_workspace(&self, directory: String) {
        self.send(Command::ReleaseEditorWorkspace(directory));
    }

    pub fn write_document(&self, request: vela_core::document::FileRequest) {
        self.send(Command::WriteDocument(request));
    }

    pub fn read_document(&self, request_id: u64, key: vela_core::document::DocumentKey) {
        self.send(Command::ReadDocument { request_id, key });
    }
    pub fn load_recovery(&self, session_id: impl Into<String>) {
        self.send(Command::LoadRecovery {
            session_id: session_id.into(),
        });
    }
    pub fn acknowledge_recovery(
        &self,
        session_id: impl Into<String>,
        record_id: impl Into<String>,
    ) {
        self.send(Command::AcknowledgeRecovery {
            session_id: session_id.into(),
            record_id: record_id.into(),
        });
    }

    pub fn git_status(&self, request_id: u64, session_id: impl Into<String>) {
        self.send(Command::GitStatus {
            request_id,
            session_id: session_id.into(),
        });
    }

    pub fn git_diff(&self, request_id: u64, session_id: impl Into<String>, rel: impl Into<String>) {
        self.send(Command::GitDiff {
            request_id,
            session_id: session_id.into(),
            rel: rel.into(),
        });
    }

    pub fn start_terminal(
        &self,
        id: impl Into<String>,
        cwd: impl Into<String>,
        cols: u16,
        rows: u16,
    ) {
        self.send(Command::StartTerminal {
            id: id.into(),
            cwd: cwd.into(),
            cols,
            rows,
        });
    }

    pub fn start_terminal_command(&self, command: TerminalCommand) {
        self.send(Command::TerminalExec(command));
    }

    pub fn terminal_input(&self, id: impl Into<String>, bytes: Vec<u8>) {
        self.send(Command::TerminalInput {
            id: id.into(),
            bytes,
        });
    }

    pub fn terminal_resize(&self, id: impl Into<String>, cols: u16, rows: u16) {
        self.send(Command::TerminalResize {
            id: id.into(),
            cols,
            rows,
        });
    }

    pub fn stop_terminal(&self, id: impl Into<String>) {
        self.send(Command::StopTerminal(id.into()));
    }

    pub fn has_terminal(&self, id: &str) -> bool {
        self.inner
            .terminals
            .lock()
            .map(|terminals| terminals.contains_key(id))
            .unwrap_or(false)
    }

    pub fn import_external(&self, request: crate::imports::Request) {
        self.send(Command::ImportExternal(request));
    }
    pub fn detach_entry(&self, request: crate::detach::Request) {
        self.send(Command::DetachEntry(request));
    }

    pub fn load_catalog(&self, session_id: impl Into<String>) {
        self.send(Command::LoadCatalog {
            session_id: session_id.into(),
        });
    }

    pub fn load_catalog_for_directory(&self, directory: impl Into<String>) {
        self.send(Command::LoadCatalogForDirectory {
            directory: directory.into(),
        });
    }

    pub fn load_provider_usage(&self, request_id: u64) {
        self.send(Command::LoadProviderUsage { request_id });
    }

    pub fn load_providers(&self, request_id: u64, session_id: impl Into<String>) {
        self.send(Command::LoadProviders {
            request_id,
            session_id: session_id.into(),
        });
    }

    pub fn connect_provider_key(&self, request: ProviderKeyConnection) {
        self.send(Command::ConnectProviderKey(request));
    }

    pub fn remove_provider_credential(&self, request: ProviderCredentialRemoval) {
        self.send(Command::RemoveProviderCredential(request));
    }
    pub fn start_provider_oauth(&self, request: crate::ProviderOAuthRequest) {
        self.send(Command::StartProviderOAuth(request));
    }
    pub fn complete_provider_oauth(&self, flow_id: u64, code: String) {
        self.send(Command::ProviderOAuthCode { flow_id, code });
    }
    pub fn cancel_provider_oauth(&self, flow_id: u64) {
        self.send(Command::CancelProviderOAuth(flow_id));
    }

    pub fn switch_model(&self, session_id: impl Into<String>, model: ModelInfo) {
        self.send(Command::SwitchModel {
            session_id: session_id.into(),
            model,
        });
    }

    pub fn switch_agent(&self, session_id: impl Into<String>, agent_id: impl Into<String>) {
        self.send(Command::SwitchAgent {
            session_id: session_id.into(),
            agent_id: agent_id.into(),
        });
    }

    pub fn refresh_inbox(&self, session_id: impl Into<String>) {
        self.send(Command::RefreshInbox {
            session_id: session_id.into(),
        });
    }

    pub fn cancel_inbox(&self, session_id: impl Into<String>, inbox_id: impl Into<String>) {
        self.send(Command::CancelInbox {
            session_id: session_id.into(),
            inbox_id: inbox_id.into(),
        });
    }

    pub fn steer_inbox(&self, session_id: impl Into<String>, inbox_id: impl Into<String>) {
        self.send(Command::SteerInbox {
            session_id: session_id.into(),
            inbox_id: inbox_id.into(),
        });
    }

    pub fn refresh_forms(&self, session_id: impl Into<String>) {
        self.send(Command::RefreshForms {
            session_id: session_id.into(),
        });
    }

    pub fn reply_form(
        &self,
        request_id: u64,
        session_id: impl Into<String>,
        form_session_id: impl Into<String>,
        form_id: impl Into<String>,
        answers: serde_json::Map<String, Value>,
    ) {
        self.send(Command::ReplyForm {
            request_id,
            session_id: session_id.into(),
            form_session_id: form_session_id.into(),
            form_id: form_id.into(),
            answers,
        });
    }

    pub fn cancel_form(
        &self,
        request_id: u64,
        session_id: impl Into<String>,
        form_session_id: impl Into<String>,
        form_id: impl Into<String>,
    ) {
        self.send(Command::CancelForm {
            request_id,
            session_id: session_id.into(),
            form_session_id: form_session_id.into(),
            form_id: form_id.into(),
        });
    }

    pub fn forms(&self, session_id: &str) -> Vec<FormRequest> {
        self.inner
            .forms
            .lock()
            .expect("forms lock")
            .get(session_id)
            .cloned()
            .unwrap_or_default()
    }

    pub fn set_sass_watch(&self, session_id: impl Into<String>, enabled: bool) {
        self.send(Command::SassWatch {
            session_id: session_id.into(),
            enabled,
            reply: None,
        });
    }

    pub async fn update_sass_watch(&self, session_id: String, enabled: bool) -> Result<crate::SassWatchState, String> {
        let (reply, receiver) = tokio::sync::oneshot::channel();
        self.send(Command::SassWatch { session_id, enabled, reply: Some(reply) });
        receiver.await.map_err(|_| "Vela stopped before updating Sass watching".to_owned())?
    }

    pub fn sass_watch_enabled(&self, session_id: &str) -> bool {
        self.inner
            .sass_watches
            .lock()
            .expect("sass watches lock")
            .enabled(session_id)
    }
    pub fn sass_watch_lines(&self, session_id: &str) -> Vec<SassLine> {
        self.inner
            .sass_watches
            .lock()
            .expect("sass watches lock")
            .lines(session_id)
    }
    pub fn sass_watch_state(&self, session_id: &str) -> crate::SassWatchState {
        self.inner
            .sass_watches
            .lock()
            .expect("sass watches lock")
            .state(session_id)
    }

    pub fn selection(&self, session_id: &str) -> (Option<ModelInfo>, Option<String>) {
        self.read(|store| {
            store
                .views
                .get(session_id)
                .map(|view| view.selection())
                .unwrap_or((None, None))
        })
    }

    pub fn shutdown(&self) {
        self.inner.cancel.cancel();
        self.inner.observations.close();
        kill_all_terminals(&self.inner);
        #[cfg(unix)]
        self.inner.preview_processes.close();
        self.send(Command::Shutdown);
    }

    pub async fn shutdown_and_wait(&self) {
        self.shutdown();
        self.inner.stopped.cancelled().await;
        // Cancellation ends the coalescing window; wait for the final write so
        // quitting right after a switch never loses it.
        self.inner.settings_writer.flushed().await;
    }

    pub fn observation_is_current(&self, directory: &str, generation: u64) -> bool {
        self.inner.observations.is_current(directory, generation)
    }

    pub fn observed_files(&self, directory: &str) -> Arc<Vec<crate::observation::ObservedFile>> {
        self.inner.observations.snapshot(directory)
    }

    fn send(&self, command: Command) {
        let _ = self.inner.commands.send(command);
    }

    fn read<R>(&self, read: impl FnOnce(&Store) -> R) -> R {
        let store = self.inner.store.read().expect("store lock");
        read(&store)
    }
}

async fn run(inner: Arc<Inner>, mut commands: mpsc::UnboundedReceiver<Command>) {
    let changed = inner.clone();
    let previews = crate::preview::PreviewManager::new(
        crate::preview::PreviewProgram::discover(),
        inner.cancel.child_token(),
        move |servers| {
            changed.store.write().expect("store lock").preview_servers = servers;
            changed.emit(EngineUpdate::Previews);
        },
    );
    #[cfg(unix)]
    let previews = previews.with_processes(inner.preview_processes.clone());
    // An orphan from a killed instance must never keep a strict preview port.
    // Reap recorded children before the command loop can start a new preview.
    #[cfg(unix)]
    previews.reap_recorded().await;
    let program = inner
        .config
        .opencode_binary
        .clone()
        .unwrap_or_else(|| PathBuf::from(crate::runtime::executable()));
    let dsh_program = inner
        .config
        .dsh_binary
        .clone()
        .unwrap_or_else(crate::harness::executable);
    let registry = RuntimeRegistry::new(program.clone(), dsh_program);
    let (connect_tx, mut connect_rx) = mpsc::channel(1);
    let mut connect_cancel = inner.cancel.child_token();

    let mut client: Option<ActiveRuntime> = None;
    let mut service_file = inner
        .config
        .service_file
        .clone()
        .unwrap_or_else(vela_opencode::service::service_file);
    let mut runtime_operation = None;
    let mut session_deletions = HashMap::new();
    // EndTangent revert in flight, keyed by session. The request id makes a
    // superseded completion inert.
    let mut tangent_reverts: HashMap<String, u64> = HashMap::new();
    // Startup recovery in flight, and sessions whose one automatic recovery
    // attempt this process already made (a failed revert is retried by an
    // explicit EndTangent or the next launch, not by every open loop).
    let mut tangent_recoveries: HashSet<String> = HashSet::new();
    let mut tangent_recovery_attempted: HashSet<String> = HashSet::new();
    // Startup connects the persisted harness selection, not a hard-coded
    // adapter. A selection without a factory starts explicitly disconnected.
    let selected = inner.active_runtime();
    let mut connection_attempt = 0u64;
    let mut connecting = false;
    if registry.supports(selected) {
        connection_attempt = connection_attempt.wrapping_add(1);
        spawn_connect(
            registry.clone(),
            selected,
            service_file.clone(),
            connection_attempt,
            connect_tx.clone(),
            connect_cancel.clone(),
        );
        connecting = true;
    } else {
        publish_unavailable(&inner, &registry, selected);
    }
    let mut reconnecting = false;
    let mut reconnect_attempt = 0u64;
    let mut event_cancel = inner.cancel.child_token();
    // The concrete adapter behind the trait object, when its teardown owns OS
    // resources (DSH child/mux). Taken and awaited before the next connect.
    let mut runtime_shutdown: Option<RuntimeShutdown> = None;
    let mut oauth_flows: HashMap<u64, crate::provider_oauth::Lease> = HashMap::new();
    let mut events: Option<mpsc::Receiver<Value>> = None;
    let mut pending: Vec<Value> = Vec::new();
    let instance = uuid::Uuid::new_v4().to_string();
    let mut stream_log = vela_core::run_log::EventLog::new(instance.clone());
    let mut stream_journal = crate::stream_journal::StreamJournal::new(
        inner.config.data_dir.clone().or_else(crate::persist::default_data_dir), instance,
    );
    let mut seeded_sessions = HashSet::new();
    let mut flush = tokio::time::interval(Duration::from_millis(40));
    flush.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut settlement = tokio::time::interval(Duration::from_secs(1));
    settlement.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut stream_activity: HashMap<String, Instant> = HashMap::new();

    loop {
        tokio::select! {
            biased;
            _ = inner.cancel.cancelled() => break,
            command = commands.recv() => {
                let Some(command) = command else { break };
                match command {
                    Command::TranscriptEvent(event) => {
                        let Some(session) = event.session_id().map(str::to_owned) else { continue; };
                        if inner.read(|store| store.retired_sessions.contains(&session)) || stream_journal.is_failed() { continue; }
                        seed_stream_session(&inner, &session, &mut seeded_sessions, &mut stream_log);
                        let raw = serde_json::json!({});
                        let Some(accepted) = stream_log.append_normalized(&raw, event, now()) else { continue; };
                        if !persist_stream_log(&inner, &mut stream_log, &mut stream_journal).await { continue; }
                        if let Some(view) = inner.read_view(&session) {
                            view.update_transcript(|transcript| transcript.apply(&accepted.event));
                            inner.emit(EngineUpdate::Session(session));
                        }
                    }
                    Command::RetainEditorWorkspace {session_id,directory} => {
                        if inner.read_view(&session_id).is_some_and(|view|view.summary().directory==directory) {
                            if let Err(error)=inner.observations.retain_editor(&session_id,&directory) {set_error(&inner,&error);}
                        } else {set_error(&inner,"The workspace changed before opening this editor");}
                    }
                    Command::ReleaseEditorWorkspace(directory) => inner.observations.release_editor(&directory),
                    Command::WriteDocument(request) => {
                        let request_id=request.id;let rel=request.key.rel.clone();let directory=request.key.directory.clone();
                        if std::path::Path::new(&rel).is_absolute() {
                            let content=request.text.clone();let expected=request.expected.clone();let overwrite=request.overwrite;
                            let inner=inner.clone();let path=rel.clone();
                            tokio::spawn(async move {
                                let result=tokio::task::spawn_blocking(move||crate::files::write_standalone(&path,&content,&expected,overwrite)).await;
                                let result=match result {Ok(result)=>result,Err(error)=>return inner.emit(EngineUpdate::FileSaved{request_id,rel,error:Some(error.to_string()),conflict:None})};
                                let conflict=match &result {
                                    Err(crate::files::FileError::Changed(_))=>crate::files::read_standalone(&rel).ok().map(|content|ExternalChange{content:Some(content),..Default::default()}),
                                    _=>None,
                                };
                                inner.emit(EngineUpdate::FileSaved{request_id,rel,error:result.err().map(|error|error.to_string()),conflict});
                            });
                        } else if let Err(error)=inner.observations.submit_editor(&directory,move |workspace| {
                            write_file_update(workspace,request.id,request.key.rel,request.text,request.expected,request.overwrite)
                        }) {
                            inner.emit(EngineUpdate::FileSaved {request_id,rel,error:Some(error),conflict:None});
                        }
                    }
                    Command::ReadDocument {request_id,key} => {
                        let rel=key.rel.clone();
                        if std::path::Path::new(&rel).is_absolute() {
                            let inner=inner.clone();let path=rel.clone();
                            tokio::spawn(async move {
                                let result=tokio::task::spawn_blocking(move||crate::files::read_standalone(&path)).await;
                                let deleted=matches!(&result,Ok(Err(crate::files::FileError::Io(error))) if error.kind()==std::io::ErrorKind::NotFound);
                                let result=result.map_err(|error|error.to_string()).and_then(|result|result.map_err(|error|error.to_string()));
                                inner.emit(EngineUpdate::FileContent {
                                    request_id,
                                    rel,
                                    content:result.as_ref().ok().cloned(),
                                    deleted,
                                    error:if deleted{None}else{result.err()},
                                });
                            });
                        } else if let Err(error)=inner.observations.submit_editor(&key.directory,move |workspace| {
                            read_file_update(workspace, request_id, key.rel)
                        }) {
                            inner.emit(EngineUpdate::FileContent {request_id,rel,content:None,deleted:false,error:Some(error)});
                        }
                    }
                    Command::LoadRecovery { session_id } => {
                        spawn_load_recovery(&inner, session_id);
                    }
                    Command::AcknowledgeRecovery { session_id, record_id } => {
                        let Some(root) = session_directory(&inner, &session_id) else {
                            inner.emit(EngineUpdate::RecoveryFailed { session_id, error: "This session has no workspace directory".into() });
                            continue;
                        };
                        let inner = inner.clone();
                        tokio::spawn(async move {
                            let result = tokio::task::spawn_blocking(move || crate::recovery::acknowledge(&root, &record_id))
                                .await
                                .map_err(|error| error.to_string())
                                .and_then(|result| result.map_err(|error| error.to_string()));
                            match result {
                                Ok(()) => spawn_load_recovery(&inner, session_id),
                                Err(error) => inner.emit(EngineUpdate::RecoveryFailed { session_id, error }),
                            }
                        });
                    }
                    Command::TogglePreview { request_id, session_id, entry } => {
                        let Some(root) = inner.read_view(&session_id).map(|view|PathBuf::from(view.summary().directory)) else {
                            inner.emit(EngineUpdate::PreviewFinished { request_id, session_id:Some(session_id), result:Err("Open a workspace to start a Vite preview".into()) });
                            continue;
                        };
                        // Register the scope before launching the worker, so a
                        // queued close also cancels startup that has not run yet.
                        let scope=previews.workspace_scope(&session_id).await;
                        let previews=previews.clone();let inner=inner.clone();
                        tokio::spawn(async move {
                            let result=previews.toggle_in_scope(session_id.clone(),root,entry,scope).await;
                            inner.emit(EngineUpdate::PreviewFinished { request_id,session_id:Some(session_id),result });
                        });
                    }
                    Command::StopPreview { request_id, server_id } => {
                        let previews=previews.clone();let inner=inner.clone();
                        tokio::spawn(async move {
                            if let Some(id)=server_id { previews.stop(&id).await; } else { previews.stop_all().await; }
                            inner.emit(EngineUpdate::PreviewFinished { request_id,session_id:None,result:Ok(None) });
                        });
                    }
                    Command::ManageRuntime { request_id, action } => {
                        if runtime_operation.is_some() {
                            inner.emit(EngineUpdate::RuntimeFinished { request_id, result: Err("A runtime update or sync is already in progress.".into()) });
                            continue;
                        }
                        runtime_operation = Some(request_id);
                        let inner = inner.clone();
                        let registry = registry.clone();
                        let runtime = inner.active_runtime();
                        let file = service_file.clone();
                        tokio::spawn(async move {
                            let result = tokio::select! {
                                _ = inner.cancel.cancelled() => return,
                                result = registry.manage(runtime, action, file) => result,
                            };
                            let _ = inner.commands.send(Command::RuntimeFinished { request_id, result });
                        });
                    }
                    Command::RuntimeFinished { request_id, result } => {
                        if runtime_operation != Some(request_id) { continue; }
                        runtime_operation = None;
                        reconnecting = false;
                        let selected = inner.active_runtime();
                        let result = result.and_then(|synced| {
                            service_file = synced.service_file;
                            // Sync produced an OpenCode endpoint. Construct and
                            // install its adapter only when OpenCode is still
                            // the selected runtime; otherwise the sync result is
                            // reported without silently connecting OpenCode.
                            let connected = if selected.is_opencode() {
                                Some(registry.connect_adapter(selected, &synced.endpoint)?)
                            } else {
                                None
                            };
                            if let Some(connected) = connected {
                                // This fresh discovery supersedes older
                                // connection and reconnect work.
                                reconnect_attempt = reconnect_attempt.wrapping_add(1);
                                connection_attempt = connection_attempt.wrapping_add(1);
                                connect_cancel.cancel();
                                connect_cancel = inner.cancel.child_token();
                                connecting = false;
                                event_cancel.cancel();
                                event_cancel = inner.cancel.child_token();
                                pending.clear();
                                for lease in oauth_flows.values() { lease.cancel.cancel(); }
                                oauth_flows.clear();
                                runtime_shutdown = None;
                                events = Some(connected.event_stream(event_cancel.clone()));
                                client = Some(connected.clone());
                                connected_to(&inner, connected, Some(&synced.endpoint));
                            }
                            Ok(crate::runtime::RuntimeResult {
                                version: synced.version, previous_version: synced.previous_version, cli_updated: synced.cli_updated,
                            })
                        });
                        inner.emit(EngineUpdate::RuntimeFinished { request_id, result });
                    }
                    Command::ReconnectFinished { attempt, result } => {
                        if attempt != reconnect_attempt { continue; }
                        reconnecting = false;
                        match result {
                            Ok((RuntimeConnection { runtime: connected, endpoint, shutdown }, file)) => {
                                info!(
                                    runtime = connected.id().id(),
                                    url = ?endpoint.as_ref().map(|endpoint| endpoint.url.as_str()),
                                    "reconnected to runtime"
                                );
                                // A reconnect must not resurrect a window that
                                // was opened before the disconnect: its terminal
                                // event may be in the lost stream tail.
                                close_usage_windows_on_disconnect(&inner);
                                event_cancel.cancel();
                                event_cancel = inner.cancel.child_token();
                                pending.clear();
                                if let Some(previous) = runtime_shutdown.take() {
                                    previous.shutdown().await;
                                }
                                runtime_shutdown = shutdown;
                                events = Some(connected.event_stream(event_cancel.clone()));
                                client = Some(connected.clone());
                                service_file = file;
                                connected_to(&inner, connected, endpoint.as_ref());
                            }
                            Err(error) => {
                                let mut store = inner.store.write().expect("store lock");
                                if store.connection != ConnectionState::Ready {
                                    store.connection = ConnectionState::Error;
                                    store.last_error = Some(error);
                                    drop(store);
                                    inner.emit(EngineUpdate::Connection);
                                }
                            }
                        }
                    }
                    Command::LoadRuntimeInfo(request_id) => {
                        let inner = inner.clone();
                        let program = program.clone();
                        let registry = registry.clone();
                        let active = client.clone();
                        let runtime = inner.active_runtime();
                        tokio::spawn(async move {
                            let cli_version = crate::runtime::installed_version_at(&program).await;
                            let tui = cli_version
                                .as_deref()
                                .and_then(vela_opencode::service::normalized_version)
                                .is_some_and(|version| version.split('.').next() == Some("2"));
                            // The selection may have changed while the CLI probe
                            // ran. Never answer an old selection with another
                            // adapter's manifest.
                            let current = inner.active_runtime();
                            let capabilities = if current == runtime {
                                active
                                    .as_ref()
                                    .filter(|active| active.id() == runtime)
                                    .map_or_else(|| registry.capabilities(runtime, tui), |active| active.capabilities(tui))
                            } else {
                                registry.capabilities(current, tui)
                            };
                            inner.emit(EngineUpdate::RuntimeInfo {
                                request_id,
                                cli_version,
                                capabilities,
                            });
                        });
                    }
                    Command::LoadHarnessInfo(request_id) => {
                        let inner = inner.clone();
                        tokio::spawn(async move {
                            let version = crate::harness::installed_version().await;
                            inner.emit(EngineUpdate::HarnessInfo { request_id, version });
                        });
                    }
                    Command::Reconnect => {
                        // A connect for this selection is already in flight.
                        // Tearing it down to start an identical one would open a
                        // second stream for no benefit, so fold the request in.
                        if connecting {
                            continue;
                        }
                        let selected = inner.active_runtime();
                        // Same teardown order as a harness switch: invalidate
                        // connect/reconnect workers, stop the event stream,
                        // drop buffered frames, await the old adapter's
                        // shutdown, then replace the published endpoint. Only
                        // the selection is preserved; Settings is untouched.
                        connection_attempt = connection_attempt.wrapping_add(1);
                        reconnect_attempt = reconnect_attempt.wrapping_add(1);
                        reconnecting = false;
                        connect_cancel.cancel();
                        connect_cancel = inner.cancel.child_token();
                        event_cancel.cancel();
                        event_cancel = inner.cancel.child_token();
                        events = None;
                        pending.clear();
                        for lease in oauth_flows.values() { lease.cancel.cancel(); }
                        oauth_flows.clear();
                        // Reap an owned child/mux before the same selection is
                        // constructed again. Taking it makes a second call a
                        // no-op instead of a double shutdown.
                        if let Some(previous) = runtime_shutdown.take() {
                            previous.shutdown().await;
                        }
                        client = None;
                        close_usage_windows_on_disconnect(&inner);
                        let supported = registry.supports(selected);
                        {
                            let mut store = inner.store.write().expect("store lock");
                            store.endpoint = None;
                            store.last_error = (!supported)
                                .then(|| RuntimeRegistry::unavailable_message(selected));
                            store.connection = if supported {
                                ConnectionState::Connecting
                            } else {
                                ConnectionState::Disconnected
                            };
                        }
                        inner.emit(EngineUpdate::Connection);
                        inner.emit(EngineUpdate::RuntimeCapabilities {
                            capabilities: registry.capabilities(selected, false),
                        });
                        if supported {
                            connection_attempt = connection_attempt.wrapping_add(1);
                            spawn_connect(
                                registry.clone(),
                                selected,
                                service_file.clone(),
                                connection_attempt,
                                connect_tx.clone(),
                                connect_cancel.clone(),
                            );
                            connecting = true;
                        }
                        info!(runtime = selected.id(), "runtime reconnect requested");
                    }
                    Command::ApplySettings(settings) => {
                        let settings = settings.normalized();
                        let previous = inner.active_runtime();
                        *inner.settings.write().expect("settings lock") = settings.clone();
                        {
                            let mut store = inner.store.write().expect("store lock");
                            store
                                .warm
                                .set_limits(settings.warm_sessions, settings.warm_bytes);
                        }
                        inner.settings_writer.apply(settings);
                        let selected = inner.active_runtime();
                        if selected == previous { continue; }
                        // Teardown order matters: invalidate connection and
                        // reconnect workers first, stop the old event stream,
                        // drop buffered frames and the adapter, then detach the
                        // published endpoint before publishing the new state.
                        connection_attempt = connection_attempt.wrapping_add(1);
                        reconnect_attempt = reconnect_attempt.wrapping_add(1);
                        reconnecting = false;
                        connecting = false;
                        connect_cancel.cancel();
                        connect_cancel = inner.cancel.child_token();
                        event_cancel.cancel();
                        event_cancel = inner.cancel.child_token();
                        events = None;
                        pending.clear();
                        for lease in oauth_flows.values() { lease.cancel.cancel(); }
                        oauth_flows.clear();
                        // The old adapter may own a child/mux: reap it before
                        // the new selection starts connecting.
                        if let Some(previous) = runtime_shutdown.take() {
                            previous.shutdown().await;
                        }
                        client = None;
                        close_usage_windows_on_disconnect(&inner);
                        let supported = registry.supports(selected);
                        {
                            let mut store = inner.store.write().expect("store lock");
                            store.endpoint = None;
                            store.last_error = (!supported)
                                .then(|| RuntimeRegistry::unavailable_message(selected));
                            store.connection = if supported {
                                ConnectionState::Connecting
                            } else {
                                ConnectionState::Disconnected
                            };
                        }
                        inner.emit(EngineUpdate::Connection);
                        inner.emit(EngineUpdate::RuntimeCapabilities {
                            capabilities: registry.capabilities(selected, false),
                        });
                        if supported {
                            connection_attempt = connection_attempt.wrapping_add(1);
                            spawn_connect(
                                registry.clone(),
                                selected,
                                service_file.clone(),
                                connection_attempt,
                                connect_tx.clone(),
                                connect_cancel.clone(),
                            );
                            connecting = true;
                        }
                        info!(runtime = selected.id(), "harness selection changed");
                    }
                    Command::RecordSession(session_id) => {
                        let settings = {
                            let mut settings = inner.settings.write().expect("settings lock");
                            settings.record_session(&session_id);
                            settings.clone()
                        };
                        inner.settings_writer.queue(settings);
                    }
                    Command::SaveWindowSize(size) => {
                        if let Some(directory) = inner.config.data_dir.clone() {
                            match tokio::task::spawn_blocking(move || size.save(&directory)).await {
                                Ok(Ok(())) => {},
                                Ok(Err(error)) => tracing::warn!(%error, "could not save session window dimensions"),
                                Err(error) => tracing::warn!(%error, "session window persistence task failed"),
                            }
                        }
                    }
                    Command::StartProviderOAuth(request) => {
                        let flow_id = request.flow_id;
                        if oauth_flows.contains_key(&flow_id) { continue; }
                        let workspace_matches = inner.read_view(&request.session_id).is_some_and(|view| view.summary().directory == request.directory);
                        if let Some(active) = client.clone().filter(|_| workspace_matches) {
                            let commands = inner.commands.clone();
                            let lease = crate::provider_oauth::spawn(active, request, inner.cancel.child_token(), inner.updates.clone(), move || {
                                let _ = commands.send(Command::ProviderOAuthFinished(flow_id));
                            });
                            oauth_flows.insert(flow_id, lease);
                        } else {
                            inner.emit(EngineUpdate::ProviderOAuth { flow_id, session_id: request.session_id, integration_id: request.integration_id,
                                state: crate::ProviderOAuthState::Failed(if workspace_matches { not_connected(&inner) } else { "The workspace changed before starting provider authorization.".to_owned() }) });
                        }
                    }
                    Command::ProviderOAuthCode { flow_id, code } => {
                        if let Some(lease) = oauth_flows.get(&flow_id) { let _ = lease.code.send(code); }
                    }
                    Command::CancelProviderOAuth(flow_id) => {
                        if let Some(lease) = oauth_flows.get(&flow_id) { lease.cancel.cancel(); }
                    }
                    Command::ProviderOAuthFinished(flow_id) => { oauth_flows.remove(&flow_id); }
                    Command::SassWatch { session_id, enabled, reply } => {
                        let result = update_sass_watch(&inner, &session_id, enabled);
                        if let Some(reply) = reply {
                            let result = result.map(|()| inner.sass_watches.lock().expect("sass watches lock").state(&session_id));
                            let _ = reply.send(result);
                        }
                    }
                    Command::Shutdown => {
                        kill_all_terminals(&inner);
                        break;
                    }
                    Command::RefreshInbox { session_id } => {
                        if let Some(active) = client.clone() {
                            spawn_inbox_refresh(&inner, active, session_id);
                        }
                    }
                    Command::RefreshForms { session_id } => {
                        if let Some(active) = client.clone() {
                            spawn_forms_refresh(&inner, active, session_id);
                        }
                    }
                    Command::RefreshCommands { session_id } => {
                        let Some(active) = client.clone() else {
                            inner.emit(EngineUpdate::CommandCatalog { session_id, commands: Vec::new(), error: Some(format!("{}.", not_connected(&inner))) });
                            continue;
                        };
                        let Some(directory) = session_directory(&inner, &session_id).and_then(|path| path.to_str().map(str::to_owned)) else {
                            inner.emit(EngineUpdate::CommandCatalog { session_id, commands: Vec::new(), error: Some("This session has no workspace directory".into()) });
                            continue;
                        };
                        let inner = inner.clone();
                        tokio::spawn(async move {
                            match active.command_catalog(&directory).await {
                                Ok(commands) => inner.emit(EngineUpdate::CommandCatalog { session_id, commands, error: None }),
                                Err(error) => inner.emit(EngineUpdate::CommandCatalog { session_id, commands: Vec::new(), error: Some(error.to_string()) }),
                            }
                        });
                    }
                    Command::FindReferences { request_id, session_id, query } => {
                        let Some(active) = client.clone() else {
                            inner.emit(EngineUpdate::References { request_id, session_id, files: Vec::new(), error: Some(format!("{}.", not_connected(&inner))) });
                            continue;
                        };
                        let Some(directory) = session_directory(&inner, &session_id).and_then(|path| path.to_str().map(str::to_owned)) else {
                            inner.emit(EngineUpdate::References { request_id, session_id, files: Vec::new(), error: Some("This session has no workspace directory".into()) });
                            continue;
                        };
                        let inner = inner.clone();
                        tokio::spawn(async move {
                            match active.find_files(&directory, &query).await {
                                Ok(files) => inner.emit(EngineUpdate::References { request_id, session_id, files, error: None }),
                                Err(error) => inner.emit(EngineUpdate::References { request_id, session_id, files: Vec::new(), error: Some(error.to_string()) }),
                            }
                        });
                    }
                    Command::Validate { request_id, session_id, path, content } => {
                        let cancel = CancellationToken::new();
                        inner
                            .validation_cancels
                            .lock()
                            .expect("validation cancels lock")
                            .insert(request_id, cancel.clone());
                        let inner = inner.clone();
                        tokio::spawn(async move {
                            let result =
                                crate::validation::validate(&path, &content, &cancel).await;
                            inner
                                .validation_cancels
                                .lock()
                                .expect("validation cancels lock")
                                .remove(&request_id);
                            match result {
                                Ok(diagnostics) => inner.emit(EngineUpdate::Validation { request_id, session_id, path, diagnostics, error: None }),
                                Err(error) => inner.emit(EngineUpdate::Validation { request_id, session_id, path, diagnostics: Vec::new(), error: Some(error) }),
                            }
                        });
                    }
                    Command::CheckAppUpdate { request_id } => {
                        let inner = inner.clone();
                        tokio::spawn(async move {
                            let status =
                                crate::app_update::check_release(env!("CARGO_PKG_VERSION")).await;
                            inner.emit(EngineUpdate::AppUpdate { request_id, status });
                        });
                    }
                    Command::ValidateScss { request_id, session_id, path, content } => {
                        let Some(root) = session_directory(&inner, &session_id) else {
                            inner.emit(EngineUpdate::Validation {
                                request_id,
                                session_id,
                                path,
                                diagnostics: Vec::new(),
                                error: Some("This session has no workspace directory".into()),
                            });
                            continue;
                        };
                        let cancel = CancellationToken::new();
                        inner
                            .validation_cancels
                            .lock()
                            .expect("validation cancels lock")
                            .insert(request_id, cancel.clone());
                        let inner = inner.clone();
                        tokio::spawn(async move {
                            let source = if std::path::Path::new(&path).is_absolute() {
                                std::path::PathBuf::from(&path)
                            } else {
                                root.join(&path)
                            };
                            let result = match crate::sass_compiler::Program::discover() {
                                Ok(program) => {
                                    program
                                        .validate_with_cancel(&root, &source, &content, &cancel)
                                        .await
                                }
                                Err(error) => Err(error),
                            };
                            inner
                                .validation_cancels
                                .lock()
                                .expect("validation cancels lock")
                                .remove(&request_id);
                            match result {
                                Ok(diagnostics) => inner.emit(EngineUpdate::Validation {
                                    request_id,
                                    session_id,
                                    path,
                                    diagnostics,
                                    error: None,
                                }),
                                Err(error) => inner.emit(EngineUpdate::Validation {
                                    request_id,
                                    session_id,
                                    path,
                                    diagnostics: Vec::new(),
                                    error: Some(error),
                                }),
                            }
                        });
                    }
                    Command::CancelValidation { request_id } => {
                        if let Some(cancel) = inner
                            .validation_cancels
                            .lock()
                            .expect("validation cancels lock")
                            .remove(&request_id)
                        {
                            cancel.cancel();
                        }
                    }
                    Command::ReplyForm { request_id, session_id, form_session_id, form_id, answers } => {
                        let known = inner.forms.lock().expect("forms lock").get(&session_id).is_some_and(|forms| forms.iter().any(|form| form.id == form_id && form.session_id == form_session_id));
                        if !known {
                            inner.emit(EngineUpdate::FormFinished { request_id, session_id, form_id, error: Some("form does not belong to the active workspace session".into()) });
                            continue;
                        }
                        let Some(directory) = session_directory(&inner, &session_id).and_then(|path| path.to_str().map(str::to_owned)) else {
                            inner.emit(EngineUpdate::FormFinished { request_id, session_id, form_id, error: Some("This session has no workspace directory".into()) });
                            continue;
                        };
                        if let Some(active) = client.clone() {
                            let inner = inner.clone();
                            tokio::spawn(async move {
                                let header = (form_session_id != session_id).then_some(directory.as_str());
                                let result = active.reply_form(&form_session_id, &form_id, answers, header).await;
                                match result {
                                    Ok(()) => {
                                        inner.emit(EngineUpdate::FormFinished { request_id, session_id: session_id.clone(), form_id, error: None });
                                        spawn_forms_refresh(&inner, active, session_id);
                                    }
                                    Err(error) => inner.emit(EngineUpdate::FormFinished { request_id, session_id, form_id, error: Some(error.to_string()) }),
                                }
                            });
                        } else {
                            inner.emit(EngineUpdate::FormFinished { request_id, session_id, form_id, error: Some(format!("{}.", not_connected(&inner))) });
                        }
                    }
                    Command::CancelForm { request_id, session_id, form_session_id, form_id } => {
                        let known = inner.forms.lock().expect("forms lock").get(&session_id).is_some_and(|forms| forms.iter().any(|form| form.id == form_id && form.session_id == form_session_id));
                        if !known {
                            inner.emit(EngineUpdate::FormFinished { request_id, session_id, form_id, error: Some("form does not belong to the active workspace session".into()) });
                            continue;
                        }
                        let Some(directory) = session_directory(&inner, &session_id).and_then(|path| path.to_str().map(str::to_owned)) else {
                            inner.emit(EngineUpdate::FormFinished { request_id, session_id, form_id, error: Some("This session has no workspace directory".into()) });
                            continue;
                        };
                        if let Some(active) = client.clone() {
                            let inner = inner.clone();
                            tokio::spawn(async move {
                                let header = (form_session_id != session_id).then_some(directory.as_str());
                                let result = active.cancel_form(&form_session_id, &form_id, header).await;
                                match result {
                                    Ok(()) => {
                                        inner.emit(EngineUpdate::FormFinished { request_id, session_id: session_id.clone(), form_id, error: None });
                                        spawn_forms_refresh(&inner, active, session_id);
                                    }
                                    Err(error) => inner.emit(EngineUpdate::FormFinished { request_id, session_id, form_id, error: Some(error.to_string()) }),
                                }
                            });
                        } else {
                            inner.emit(EngineUpdate::FormFinished { request_id, session_id, form_id, error: Some(format!("{}.", not_connected(&inner))) });
                        }
                    }
                    Command::CancelInbox { session_id, inbox_id } => {
                        if let Some(active) = client.clone() {
                            let _ = inner
                                .inbox_tracker
                                .lock()
                                .expect("inbox tracker lock")
                                .begin_refresh(&session_id);
                            if inner
                                .inbox_tracker
                                .lock()
                                .expect("inbox tracker lock")
                                .dismiss(&session_id, &inbox_id)
                            {
                                publish_inbox_snapshot(&inner, &session_id);
                            }
                            let inner = inner.clone();
                            tokio::spawn(async move {
                                match active.cancel_inbox(&session_id, &inbox_id).await {
                                    Ok(()) => spawn_inbox_refresh(&inner, active, session_id),
                                    Err(error) if error.is_conflict() => {
                                        spawn_inbox_refresh(
                                            &inner,
                                            active.clone(),
                                            session_id.clone(),
                                        );
                                        rehydrate_inbox_session(&inner, active, session_id);
                                    }
                                    Err(error) => {
                                        if inner
                                            .inbox_tracker
                                            .lock()
                                            .expect("inbox tracker lock")
                                            .restore_visible(&session_id, &inbox_id)
                                        {
                                            publish_inbox_snapshot(&inner, &session_id);
                                        }
                                        set_error(&inner, &error.to_string());
                                    }
                                }
                            });
                        }
                    }
                    Command::SteerInbox { session_id, inbox_id } => {
                        if let Some(active) = client.clone() {
                            let _ = inner
                                .inbox_tracker
                                .lock()
                                .expect("inbox tracker lock")
                                .begin_refresh(&session_id);
                            if inner
                                .inbox_tracker
                                .lock()
                                .expect("inbox tracker lock")
                                .dismiss(&session_id, &inbox_id)
                            {
                                // The UI removes the chip optimistically and
                                // the tracker keeps its delivery metadata, so a
                                // refresh racing the PATCH cannot re-add it.
                                publish_inbox_snapshot(&inner, &session_id);
                            }
                            let inner = inner.clone();
                            tokio::spawn(async move {
                                match active.steer_inbox(&session_id, &inbox_id).await {
                                    Ok(()) => spawn_inbox_refresh(&inner, active, session_id),
                                    Err(error) if error.is_conflict() => {
                                        // The item was already delivered,
                                        // cancelled or moved to steer. Refresh
                                        // the stale chip and recover the
                                        // authoritative row instead of showing
                                        // a false failure.
                                        spawn_inbox_refresh(
                                            &inner,
                                            active.clone(),
                                            session_id.clone(),
                                        );
                                        rehydrate_inbox_session(&inner, active, session_id);
                                    }
                                    Err(error) => {
                                        let message =
                                            format!("Queued prompt could not be sent: {error}");
                                        if inner
                                            .inbox_tracker
                                            .lock()
                                            .expect("inbox tracker lock")
                                            .restore_visible(&session_id, &inbox_id)
                                        {
                                            publish_inbox_snapshot(&inner, &session_id);
                                        }
                                        spawn_inbox_refresh(
                                            &inner,
                                            active,
                                            session_id.clone(),
                                        );
                                        let _ = inner.commands.send(Command::TranscriptEvent(AgentEvent::Notice {
                                                    session_id: session_id.clone(),
                                                    text: message.clone(),
                                                    error: true,
                                                    at: now(),
                                                }));
                                        inner.emit(EngineUpdate::Session(session_id.clone()));
                                        set_error(&inner, &message);
                                    }
                                }
                            });
                        }
                    }
                    Command::LoadCatalog { session_id } => {
                        if let Some(active) = client.clone() {
                            spawn_catalog(&inner, active, session_id);
                        }
                    }
                    Command::LoadCatalogForDirectory { directory } => {
                        if let Some(active) = client.clone() {
                            spawn_global_catalog(&inner, active, directory);
                        }
                    }
                    Command::LoadProviderUsage { request_id } => {
                        let inner = inner.clone();
                        tokio::spawn(async move {
                            let results = tokio::task::spawn_blocking(
                                crate::provider_usage::read_default_provider_usage_snapshot,
                            )
                            .await
                            .unwrap_or_default();
                            inner.emit(EngineUpdate::ProviderUsage {
                                request_id,
                                results,
                            });
                        });
                    }
                    Command::ConnectProviderKey(request) => {
                        let inner = inner.clone();
                        let active = client.clone();
                        let workspace_matches = inner.read_view(&request.session_id).is_some_and(|view| view.summary().directory == request.directory);
                        tokio::spawn(async move {
                            let error = match (active, workspace_matches) {
                                (Some(active), true) => active.connect_provider_key(&request.directory, &request.integration_id, request.key, request.label, request.answers).await.err().map(|e| e.to_string()),
                                (None, _) => Some(not_connected(&inner)),
                                (_, false) => Some("The workspace changed before connecting the provider.".into()),
                            };
                            inner.emit(EngineUpdate::ProviderConnected { request_id: request.request_id, session_id: request.session_id, integration_id: request.integration_id, error });
                        });
                    }
                    Command::RemoveProviderCredential(request) => {
                        let inner = inner.clone();
                        let active = client.clone();
                        let workspace_matches = inner.read_view(&request.session_id).is_some_and(|view| view.summary().directory == request.directory);
                        tokio::spawn(async move {
                            let error = match (active, workspace_matches) {
                                (Some(active), true) => active.remove_provider_credential(&request.directory, &request.integration_id, &request.credential_id).await.err().map(|e| e.to_string()),
                                (None, _) => Some(not_connected(&inner)),
                                (_, false) => Some("The workspace changed before removing the provider credential.".into()),
                            };
                            inner.emit(EngineUpdate::ProviderCredentialRemoved { request_id: request.request_id, session_id: request.session_id, integration_id: request.integration_id, credential_id: request.credential_id, error });
                        });
                    }
                    Command::LoadProviders { request_id, session_id } => {
                        let inner = inner.clone();
                        let active = client.clone();
                        let directory = inner.read_view(&session_id).map(|view| view.summary().directory).filter(|d| !d.is_empty());
                        tokio::spawn(async move {
                            let result = match (active, directory) {
                                (Some(active), Some(directory)) => active.list_provider_integrations(&directory).await.map_err(|e| e.to_string()),
                                (None, _) => Err(not_connected(&inner)),
                                (_, None) => Err("Open a workspace to connect model providers.".to_owned()),
                            };
                            let (providers, error) = match result { Ok(providers) => (providers, None), Err(error) => (Vec::new(), Some(error)) };
                            inner.emit(EngineUpdate::Providers { request_id, session_id, providers, error });
                        });
                    }
                    Command::SwitchModel { session_id, model } => {
                        if let Some(active) = client.clone() {
                            let inner = inner.clone();
                            let chosen = model.clone();
                            tokio::spawn(async move {
                                match active.switch_model(&session_id, &chosen).await {
                                    Ok(()) => {
                                        if let Some(view) = inner.read_view(&session_id) {
                                            view.set_selection(Some(chosen.clone()), None);
                                        }
                                        inner.emit(EngineUpdate::Selection {
                                            session_id,
                                            model: Some(chosen),
                                            agent: None,
                                        });
                                    }
                                    Err(error) => set_error(&inner, &error.to_string()),
                                }
                            });
                        }
                    }
                    Command::SwitchAgent { session_id, agent_id } => {
                        if let Some(active) = client.clone() {
                            let inner = inner.clone();
                            let chosen = agent_id.clone();
                            tokio::spawn(async move {
                                match active.switch_agent(&session_id, &chosen).await {
                                    Ok(()) => {
                                        if let Some(view) = inner.read_view(&session_id) {
                                            view.set_agent(chosen.clone());
                                        }
                                        inner.emit(EngineUpdate::Selection {
                                            session_id,
                                            model: None,
                                            agent: Some(chosen),
                                        });
                                    }
                                    Err(error) => set_error(&inner, &error.to_string()),
                                }
                            });
                        }
                    }
                    Command::StartTerminal { id, cwd, cols, rows } => {
                        start_terminal(&inner, id, cwd, cols, rows);
                    }
                    Command::TerminalExec(command) => {
                        start_terminal_command(&inner, command);
                    }
                    Command::TerminalInput { id, bytes } => {
                        if bytes.len()>vela_terminal::input::MAX_INPUT_BYTES {
                            set_error(&inner,"invalid or oversized terminal input");continue;
                        }
                        let session = inner
                            .terminals
                            .lock()
                            .ok()
                            .and_then(|terminals| terminals.get(&id).cloned());
                        if let Some(session) = session
                            && let Err(error) = session.write(&bytes)
                        {
                            set_error(&inner, &format!("Terminal input failed: {error}"));
                        }
                    }
                    Command::TerminalResize { id, cols, rows } => {
                        let session = inner
                            .terminals
                            .lock()
                            .ok()
                            .and_then(|terminals| terminals.get(&id).cloned());
                        if let Some(session) = session {
                            let _ = session.resize(cols, rows);
                        }
                    }
                    Command::StopTerminal(id) => {
                        if let Ok(mut terminals) = inner.terminals.lock()
                            && let Some(session) = terminals.remove(&id)
                        {
                            session.kill();
                        }
                    }
                    Command::ListDir { request_id, session_id, rel } => {
                        spawn_file_job(&inner, session_id, move |root| {
                            let result = crate::files::list_dir(&root, &rel);
                            match result {
                                Ok(entries) => EngineUpdate::Directory {
                                    request_id,
                                    rel,
                                    entries,
                                    error: None,
                                },
                                Err(error) => EngineUpdate::Directory {
                                    request_id,
                                    rel,
                                    entries: Vec::new(),
                                    error: Some(error.to_string()),
                                },
                            }
                        });
                    }
                    Command::DetachEntry(request) => {
                        let valid_owner=inner.read_view(&request.session).is_some_and(|view|view.summary().directory==request.workspace);
                        if !valid_owner {inner.emit(EngineUpdate::EntryDetached {request,path:None,error:Some("The workspace changed before detaching this entry.".into())});continue;}
                        let job_request=request.clone();
                        let result=inner.observations.submit(&request.session,&request.workspace,move|workspace| {
                            let result=workspace.detach_entry(&job_request.rel);
                            EngineUpdate::EntryDetached {request:job_request,path:result.as_ref().ok().cloned(),error:result.err().map(|error|error.to_string())}
                        });
                        if let Err(error)=result {inner.emit(EngineUpdate::EntryDetached {request,path:None,error:Some(error)});}
                    }
                    Command::ImportExternal(request) => {
                        let valid_owner=inner.read_view(&request.session).is_some_and(|view|view.summary().directory==request.workspace);
                        if !valid_owner {inner.emit(EngineUpdate::EntriesImported{request,outcomes:Vec::new(),error:Some("The workspace changed before importing these entries.".into())});continue;}
                        let job_request=request.clone();
                        let result=inner.observations.submit(&request.session,&request.workspace,move|workspace| {
                            let result=workspace.import_external(&job_request.parent,&job_request.sources);
                            EngineUpdate::EntriesImported {request:job_request,outcomes:result.as_ref().ok().cloned().unwrap_or_default(),error:result.err().map(|error|error.to_string())}
                        });
                        if let Err(error)=result {inner.emit(EngineUpdate::EntriesImported {request,outcomes:Vec::new(),error:Some(error)});}
                    }
                    Command::ResolveEntry {request_id,session,workspace,rel,directory} => {
                        let valid_owner=inner.read_view(&session).is_some_and(|view|view.summary().directory==workspace);
                        if !valid_owner {inner.emit(EngineUpdate::EntryResolved {request_id,path:None,error:Some("The workspace changed before revealing this entry.".into())});continue;}
                        let result=inner.observations.submit(&session,&workspace,move|workspace| {
                            let result=crate::files::resolve_entry(workspace.root(),&rel).and_then(|path| {
                                if directory && !path.is_dir() {Err(crate::files::FileError::Invalid("terminal path is not a directory".into()))}else{Ok(path)}
                            });
                            EngineUpdate::EntryResolved {request_id,path:result.as_ref().ok().cloned(),error:result.err().map(|error|error.to_string())}
                        });
                        if let Err(error)=result {inner.emit(EngineUpdate::EntryResolved {request_id,path:None,error:Some(error)});}
                    }
                    Command::RemoveEntry(request) => {
                        let valid_owner = inner.read_view(&request.session).is_some_and(|view| view.summary().directory == request.workspace);
                        if !valid_owner {
                            inner.emit(EngineUpdate::EntryRemoved {request,error:Some("The workspace changed before removing this entry.".into())}); continue;
                        }
                        let job_request=request.clone();
                        let result=inner.observations.submit(&request.session,&request.workspace,move |workspace| {
                            let error=workspace.remove_entry(&job_request.rel).err().map(|error|error.to_string());
                            EngineUpdate::EntryRemoved {request:job_request,error}
                        });
                        if let Err(error)=result {inner.emit(EngineUpdate::EntryRemoved {request,error:Some(error)});}
                    }
                    Command::RenameEntry(request) => {
                        let valid_owner = inner.read_view(&request.session).is_some_and(|view| view.summary().directory == request.workspace);
                        if !valid_owner {
                            inner.emit(EngineUpdate::EntryRenamed { request, new_rel: None, snapshots: Vec::new(), error: Some("The workspace changed before renaming this entry.".into()) });
                            continue;
                        }
                        let job_request = request.clone();
                        let result = inner.observations.submit(&request.session, &request.workspace, move |workspace| {
                            match workspace.relocate_entry(&job_request.rel, &job_request.name, job_request.target_parent.as_deref()) {
                                Ok((new_rel,snapshots))=>EngineUpdate::EntryRenamed {request:job_request,new_rel:Some(new_rel),snapshots,error:None},
                                Err(error)=>EngineUpdate::EntryRenamed {request:job_request,new_rel:None,snapshots:Vec::new(),error:Some(error.to_string())},
                            }
                        });
                        if let Err(error) = result { inner.emit(EngineUpdate::EntryRenamed { request, new_rel: None, snapshots: Vec::new(), error: Some(error) }); }
                    }
                    Command::CreateEntry(request) => {
                        let valid_owner = inner.read_view(&request.session).is_some_and(|view| view.summary().directory == request.workspace);
                        if !valid_owner {
                            inner.emit(EngineUpdate::EntryCreated { request, rel: None, error: Some("The workspace changed before creating this entry.".into()) });
                            continue;
                        }
                        let job_request = request.clone();
                        let result = inner.observations.submit(&request.session, &request.workspace, move |workspace| {
                            let result = workspace.create_entry(&job_request.parent, &job_request.name, job_request.is_dir);
                            EngineUpdate::EntryCreated { request: job_request, rel: result.as_ref().ok().cloned(), error: result.err().map(|error| error.to_string()) }
                        });
                        if let Err(error) = result { inner.emit(EngineUpdate::EntryCreated { request, rel: None, error: Some(error) }); }
                    }
                    Command::ReadFile { request_id, session_id, rel } => {
                        spawn_workspace_job(&inner, session_id, move |workspace| {
                            read_file_update(workspace, request_id, rel)
                        });
                    }
                    Command::WriteFile { request_id, session_id, rel, content, expected, overwrite } => {
                        spawn_workspace_job(&inner, session_id, move |workspace| {
                            write_file_update(workspace,request_id,rel,content,expected,overwrite)
                        });
                    }
                    Command::GitStatus { request_id, session_id } => {
                        spawn_file_job(&inner, session_id, move |root| {
                            let result = crate::git::status(&root, "");
                            match result {
                                Ok(entries) => EngineUpdate::GitStatus {
                                    request_id,
                                    entries,
                                    error: None,
                                },
                                Err(error) => EngineUpdate::GitStatus {
                                    request_id,
                                    entries: Vec::new(),
                                    error: Some(error.to_string()),
                                },
                            }
                        });
                    }
                    Command::GitDiff { request_id, session_id, rel } => {
                        spawn_file_job(&inner, session_id, move |root| {
                            let result = crate::git::diff(&root, &rel);
                            let full = std::fs::read_to_string(root.join(&rel)).ok();
                            EngineUpdate::GitDiff {
                                request_id,
                                rel,
                                content: result.as_ref().ok().cloned(),
                                full,
                                error: result.err().map(|error| error.to_string()),
                            }
                        });
                    }
                    Command::OpenDirectory(directory) => {
                        tracing::debug!(%directory, "open directory command");
                        if let Some(active) = client.clone() {
                            spawn_open_directory(&inner, active, directory);
                        } else {
                            set_error(&inner, &not_connected(&inner));
                        }
                    }
                    Command::OpenDraftWorkspace(directory) => {
                        let id = format!("draft_{}", uuid::Uuid::new_v4());
                        let runtime = inner
                            .settings
                            .read()
                            .expect("settings lock")
                            .active_runtime();
                        let summary = SessionSummary {
                            id: id.clone(),
                            title: "New session".into(),
                            directory: directory.clone(),
                            updated_at: 0,
                            parent_id: None,
                            agent: None,
                            runtime,
                        };
                        inner
                            .store
                            .write()
                            .expect("store lock")
                            .insert_workspace_view(Arc::new(SessionView::new(summary)));
                        inner.emit(EngineUpdate::DraftWorkspaceOpened { id, directory });
                    }
                    Command::CloseDraftWorkspace(id) => {
                        inner.store.write().expect("store lock").remove_view(&id);
                    }
                    Command::OpenFileWorkspace { file, reply } => {
                        if let Some(active) = client.clone() {
                            spawn_open_file_workspace(&inner, active, file, reply);
                        } else { let _ = reply.send(Err(not_connected(&inner))); }
                    }
                    Command::OpenById(id) => {
                        if inner.read(|store| store.retired_sessions.contains(&id)) { continue; }
                        // A boundary written by a previous process means the
                        // app quit or crashed mid-tangent. Complete the revert
                        // before the transcript is read so the side conversation
                        // never appears in the reopened session.
                        if inner.stale_tangent(&id).is_some()
                            && !tangent_recovery_attempted.contains(&id)
                        {
                            if tangent_recoveries.contains(&id) { continue; }
                            let Some(active) = client.clone() else {
                                // Nothing to revert through yet. Open normally so
                                // the cached view is usable, then say the tangent
                                // could not be restored; the boundary stays and a
                                // later open (once connected) recovers it.
                                open_session_now(&inner, client.clone(), id.clone(), false);
                                set_error(
                                    &inner,
                                    &format!("Could not restore the main conversation: {}.", not_connected(&inner)),
                                );
                                continue;
                            };
                            tangent_recoveries.insert(id.clone());
                            spawn_tangent_recovery(inner.clone(), active, id);
                            continue;
                        }
                        open_session_now(&inner, client.clone(), id, false);
                    }
                    Command::DeleteSession { request_id, session_id } => {
                        if session_deletions.contains_key(&session_id) {
                            inner.emit(EngineUpdate::SessionDeleteFinished { request_id, session_id, error: Some("Session deletion is already in progress.".into()) });
                            continue;
                        }
                        session_deletions.insert(session_id.clone(), request_id);
                        let inner = inner.clone();
                        let active = client.clone();
                        tokio::spawn(async move {
                            let error = if inner.read(|store| store.retired_sessions.contains(&session_id)) { None }
                            else if let Some(active) = active { active.delete_session(&session_id).await.err().map(|error| error.to_string()) }
                            else { Some(format!("{}.", not_connected(&inner))) };
                            let _ = inner.commands.send(Command::SessionDeletionFinished { request_id, session_id, error });
                        });
                    }
                    Command::SessionDeletionFinished { request_id, session_id, error } => {
                        if session_deletions.get(&session_id) != Some(&request_id) { continue; }
                        session_deletions.remove(&session_id);
                        if error.is_none() {
                            // A deleted session can never be opened again, so a
                            // lingering tangent boundary would retry a revert
                            // forever on the next launches.
                            store_tangent(&inner, &session_id, None);
                            retire_session(&inner, &session_id);
                            if let Err(error) = stream_journal.remove_session(session_id.clone()).await { set_error(&inner, &error); }
                            seeded_sessions.remove(&session_id);
                            stream_log.retire_session(&session_id);
                            stream_activity.remove(&session_id);
                        }
                        inner.emit(EngineUpdate::SessionDeleteFinished { request_id, session_id, error });
                    }
                    Command::RefreshSessions => {
                        if let Some(active) = client.clone() {
                            spawn_refresh_sessions(&inner, active);
                        }
                    }
                    Command::Loaded { session_id, generation, result } => {
                        // Include wire events already received since the last
                        // cadence tick before taking this load's journal.
                        flush_pending(&inner, &mut pending, &mut client, &mut stream_activity, &mut stream_log, &mut stream_journal, &mut seeded_sessions).await;
                        if inner.read(|store| store.retired_sessions.contains(&session_id)) {
                            inner.session_loads.lock().expect("session loads lock").remove(&session_id);
                            continue;
                        }
                        let pending_events = {
                            let mut loads = inner.session_loads.lock().expect("session loads lock");
                            match loads.get(&session_id) {
                                Some(load) if load.generation == generation => {
                                    loads.remove(&session_id).and_then(|load| load.events.map(|events| (events, load.submissions)))
                                }
                                _ => continue,
                            }
                        };
                        match result {
                            Ok((summary, messages)) => {
                                {
                                    let mut store = inner.store.write().expect("store lock");
                                    store.last_error = None;
                                }
                                let view = ensure_view(&inner, summary);
                                let Some((pending_events, submissions)) = pending_events else {
                                    tracing::warn!(session = %session_id, "skipping history replacement after live replay limit");
                                    inner.emit(EngineUpdate::Session(session_id));
                                    continue;
                                };
                                let hydrated = Transcript::from_messages_json(&messages);
                                let todos = vela_core::transcript::replay_todos_json(&messages);
                                let count = hydrated.messages().len();
                                let live_todos = pending_events.iter().any(|event| matches!(event, AgentEvent::TodoUpdated { .. }));
                                let completed = hydrated.messages().iter().filter(|message| {
                                    message.completed_at.is_some() || message.finish.is_some() || message.error.is_some()
                                }).map(|message| (message.id.as_str(), message)).collect::<HashMap<_, _>>();
                                let mut reconciled = view.transcript_clone();
                                {
                                    let transcript = &mut reconciled;
                                    let mut overlap = history_delta_overlap(&pending_events, transcript, &hydrated);
                                    let replay = pending_submissions(transcript, &hydrated, submissions);
                                    let mut replay = replay.into_iter().peekable();
                                    transcript.hydrate(hydrated.messages().to_vec());
                                    // Apply live events captured while this
                                    // snapshot was in flight, preserving their
                                    // order against the older replay.
                                    for (offset, mut event) in pending_events.into_iter().enumerate() {
                                        while let Some((_, message)) = replay.next_if(|(at, _)| *at <= offset) {
                                            restore_submission(transcript, message);
                                        }
                                        if history_already_settled(&event, &completed) {
                                            continue;
                                        }
                                        if let AgentEvent::TextDelta { message_id, part_id, delta, .. }
                                        | AgentEvent::ReasoningDelta { message_id, part_id, delta, .. } = &mut event
                                            && let Some(remaining) = overlap.get_mut(&(message_id.clone(), part_id.clone()))
                                        {
                                            let covered = (*remaining).min(delta.len());
                                            *remaining -= covered;
                                            if covered == delta.len() {
                                                continue;
                                            }
                                            delta.drain(..covered);
                                        }
                                        transcript.apply(&event);
                                    }
                                    for (_, message) in replay {
                                        restore_submission(transcript, message);
                                    }
                                }
                                stream_log.record_snapshot(&session_id, reconciled.messages().to_vec(), reconciled.phase());
                                if !persist_stream_log(&inner, &mut stream_log, &mut stream_journal).await { continue; }
                                seeded_sessions.insert(session_id.clone());
                                view.update_transcript(|transcript| *transcript = reconciled);
                                // Source replays the latest todowrite result with
                                // the transcript, so a reopened session keeps its
                                // todo dock without waiting for a new event.
                                if !live_todos {
                                    let mut store = inner.store.write().expect("store lock");
                                    store.todos.insert(session_id.clone(), todos);
                                }
                                tracing::debug!(session = %session_id, messages = count, "hydrated session");
                                evict_views(&inner);
                                inner.emit(EngineUpdate::Session(session_id));
                            }
                            Err(error) => {
                                set_error(&inner, &error);
                                let _ = inner.commands.send(Command::TranscriptEvent(AgentEvent::Notice {
                                            session_id: session_id.clone(),
                                            text: format!("Could not load conversation: {error}"),
                                            error: true,
                                            at: now(),
                                        }));
                                inner.emit(EngineUpdate::Session(session_id));
                            }
                        }
                    }
                    Command::RemoveQueued { directory, session_id, id } => {
                        let result = inner.message_queues.lock().expect("message queue lock")
                            .remove(&directory, &session_id, &id);
                        if let Err(error) = result { set_error(&inner, &format!("Could not save queued messages: {error}")); }
                        inner.emit(EngineUpdate::LocalQueue(session_id));
                    }
                    Command::ReorderQueued { directory, session_id, from, to } => {
                        let result = inner.message_queues.lock().expect("message queue lock")
                            .reorder(&directory, &session_id, &from, &to);
                        if let Err(error) = result { set_error(&inner, &format!("Could not save queued messages: {error}")); }
                        inner.emit(EngineUpdate::LocalQueue(session_id));
                    }
                    Command::RetryQueued { directory, session_id, id } => {
                        if inner.read(|store| store.retired_sessions.contains(&session_id)) { continue; }
                        if inner.tangent(&session_id).is_some() { continue; }
                        let item = inner.message_queues.lock().expect("message queue lock")
                            .claim(&directory, &session_id, &id);
                        if let Some(item) = item {
                            let _ = inner.commands.send(Command::Prompt {
                                tangent: false,
                                session_id: session_id.clone(), text: item.text, files: item.files,
                                delivery: None, retry: Some((directory, id)),
                            });
                            inner.emit(EngineUpdate::LocalQueue(session_id));
                        }
                    }
                    Command::Prompt { tangent, session_id, text, files, delivery, retry } => {
                        if inner.read(|store| store.retired_sessions.contains(&session_id)) { continue; }
                        if tangent {
                            let Some(mut boundary) = inner.tangent(&session_id) else { continue; };
                            if tangent_reverts.contains_key(&session_id) || tangent_recoveries.contains(&session_id) {
                                set_error(&inner, "Wait for tangent cleanup to finish.");
                                continue;
                            }
                            boundary.prompt_hashes.push(tangent_hash(&text));
                            store_tangent(&inner, &session_id, Some(boundary));
                        } else if inner.tangent(&session_id).is_some() {
                            set_error(&inner, "End the tangent before sending a main conversation prompt.");
                            continue;
                        }
                        // OpenCode promotes "steer" inbox items ahead of queued
                        // next-turn prompts and defaults an omitted delivery to
                        // steer. Never let a normal composer send jump an
                        // existing queue when there is no active turn to steer
                        // into (or when the UI state was stale). Explicit local
                        // "Send now" retries keep their requested delivery.
                        let delivery = effective_prompt_delivery(
                            &inner,
                            &session_id,
                            delivery,
                            retry.is_some(),
                        );
                        let directory = retry.as_ref().map(|(directory, _)| directory.clone())
                            .or_else(|| inner.read_view(&session_id).map(|view| view.summary().directory));
                        // The drive window opens here: Vela is the client that
                        // dispatched this prompt. Nothing outside it will be
                        // recorded for this session.
                        let usage_opened_at = now();
                        let usage_parent = inner.read(|store| {
                            store.sessions.iter()
                                .find(|session| session.id == session_id)
                                .and_then(|session| session.parent_id.clone())
                        });
                        // A new user turn proves the previous turn ended. Close
                        // that window before opening the next one, without
                        // reconciling: reconcile bounds would then include the
                        // gap between turns, which is not attributable spend.
                        // Without this a lost idle/terminal event would leave the
                        // old window open and absorb the new turn's tail.
                        let usage_previous = {
                            let mut ledger =
                                inner.usage_ledger.lock().expect("usage ledger lock");
                            ledger.close_window_for_new_prompt(&session_id, usage_opened_at)
                        };
                        if let Some(window) = usage_previous {
                            debug!(
                                session = %window.session_id,
                                opened_at = window.opened_at_ms,
                                closed_at = usage_opened_at,
                                "closed the previous usage window on a new prompt; its tail is not reconciled"
                            );
                        }
                        // Baseline the session's cumulative counters the first
                        // time Vela drives it: everything already in them came
                        // from standalone OpenCode, not from Vela. The known
                        // snapshot is used when Vela has seen one; otherwise a
                        // client fetch runs off this thread (never on GPUI).
                        let usage_known = inner.read(|store| store.usage.get(&session_id).copied());
                        let usage_fetch_baseline = {
                            let mut ledger =
                                inner.usage_ledger.lock().expect("usage ledger lock");
                            let first_window = !ledger.has_baseline(&session_id);
                            ledger.open_window(&session_id, usage_parent, usage_opened_at);
                            if first_window
                                && let Some(usage) = usage_known
                            {
                                ledger.set_baseline(crate::usage_ledger::UsageSnapshot {
                                    session_id: session_id.clone(),
                                    received_at_ms: usage_opened_at,
                                    usage,
                                });
                            }
                            first_window && usage_known.is_none()
                        };
                        if usage_fetch_baseline
                            && let Some(active) = client.clone()
                        {
                            spawn_usage_baseline(
                                &inner,
                                active,
                                session_id.clone(),
                                usage_opened_at,
                            );
                        }
                        // Vela appends immediate and steer prompts optimistically;
                        // canonical replay reconciles the row by text. A queued
                        // prompt stays out of the transcript until the runtime
                        // actually delivers it as a canonical user message.
                        if delivery.as_deref() != Some("queue")
                            && let Some(view) = inner.read_view(&session_id)
                        {
                            seed_stream_session(&inner, &session_id, &mut seeded_sessions, &mut stream_log);
                            let local_id = format!("local:{}", uuid::Uuid::new_v4());
                            let attachments = files
                                .iter()
                                .filter_map(|file| {
                                    file.name.clone().or_else(|| {
                                        std::path::Path::new(&file.path)
                                            .file_name()
                                            .map(|name| name.to_string_lossy().into_owned())
                                    })
                                })
                                .collect::<Vec<_>>();
                            if let Some(load) = inner.session_loads.lock().expect("session loads lock").get_mut(&session_id)
                                && let Some(events) = &load.events
                            {
                                load.submissions.push((events.len(), local_id.clone()));
                            }
                            let record = stream_log.record_local_user(&session_id, local_id, text.clone(), now(), attachments);
                            if !persist_stream_log(&inner, &mut stream_log, &mut stream_journal).await { continue; }
                            view.update_transcript(|transcript| record.apply_to(transcript));
                            inner.emit(EngineUpdate::Session(session_id.clone()));
                        }
                        let pending_input = crate::inbox_tracker::input_for_prompt(
                            &text,
                            &files,
                            delivery.as_deref(),
                        );
                        // Register a provisional queued prompt until the
                        // runtime returns its inbox ID or emits `enqueued`.
                        let local_token = if delivery.as_deref() == Some("queue") {
                            Some(
                                inner
                                    .inbox_tracker
                                    .lock()
                                    .expect("inbox tracker lock")
                                    .record_local(&session_id, pending_input.clone()),
                            )
                        } else {
                            None
                        };
                        {
                            let active = client.clone();
                            let inner = inner.clone();
                            let session_id = session_id.clone();
                            let pending_input = pending_input.clone();
                            tokio::spawn(async move {
                                let result = match &active {
                                    Some(active) => active.prompt(&session_id, &text, &files, delivery.as_deref())
                                        .await.map_err(|error| error.to_string()),
                                    None => Err(not_connected(&inner)),
                                };
                                match result {
                                    Ok(value) => {
                                        let mut inbox_updated = false;
                                        if let Some(token) = local_token {
                                            inner
                                                .inbox_tracker
                                                .lock()
                                                .expect("inbox tracker lock")
                                                .discard_local(&session_id, token);
                                        }
                                        if let Some(inbox_id) = crate::inbox_tracker::response_inbox_id(&value) {
                                            inner
                                                .inbox_tracker
                                                .lock()
                                                .expect("inbox tracker lock")
                                                .record_response(&session_id, &inbox_id, pending_input);
                                            inbox_updated = true;
                                        }
                                        if inner
                                            .inbox_tracker
                                            .lock()
                                            .expect("inbox tracker lock")
                                            .reconcile_prompt(&session_id, &text, delivery.as_deref())
                                        {
                                            inbox_updated = true;
                                        }
                                        if inbox_updated || delivery.is_some() {
                                            publish_inbox_snapshot(&inner, &session_id);
                                        }
                                        if let Some((directory, id)) = &retry {
                                            let saved = inner.message_queues.lock().expect("message queue lock")
                                                .remove(directory, &session_id, id);
                                            if let Err(error) = saved { set_error(&inner, &format!("Could not save queued messages: {error}")); }
                                            inner.emit(EngineUpdate::LocalQueue(session_id.clone()));
                                        }
                                        if delivery.is_some()
                                            && let Some(active) = active.clone()
                                        {
                                            spawn_inbox_refresh(&inner, active, session_id);
                                        }
                                    }
                                    Err(error) => {
                                        if let Some(token) = local_token {
                                            inner
                                                .inbox_tracker
                                                .lock()
                                                .expect("inbox tracker lock")
                                                .discard_local(&session_id, token);
                                        }
                                        // A transport error can arrive after the
                                        // runtime admitted the prompt and emitted
                                        // `session.inbox.enqueued`. Treat an
                                        // observed matching pending input as
                                        // acceptance instead of also creating a
                                        // durable local-recovery duplicate.
                                        let accepted_pending = inner
                                            .inbox_tracker
                                            .lock()
                                            .expect("inbox tracker lock")
                                            .has_pending_matching(
                                                &session_id,
                                                &text,
                                                &pending_input.attachments,
                                            );
                                        if accepted_pending {
                                            if let Some((directory, id)) = &retry {
                                                let saved = inner.message_queues.lock().expect("message queue lock")
                                                    .remove(directory, &session_id, id);
                                                if let Err(error) = saved { set_error(&inner, &format!("Could not save queued messages: {error}")); }
                                                inner.emit(EngineUpdate::LocalQueue(session_id.clone()));
                                            }
                                            if delivery.is_some() {
                                                publish_inbox_snapshot(&inner, &session_id);
                                                if let Some(active) = active.clone() {
                                                    spawn_inbox_refresh(&inner, active, session_id);
                                                }
                                            }
                                            return;
                                        }
                                        let retired = inner.read(|store| store.retired_sessions.contains(&session_id));
                                        if let Some((directory, id)) = &retry {
                                            let saved = if retired {
                                                inner.message_queues.lock().expect("message queue lock")
                                                    .remove(directory, &session_id, id)
                                            } else {
                                                inner.message_queues.lock().expect("message queue lock")
                                                    .retry_failed(directory, &session_id, id, now())
                                            };
                                            if let Err(error) = saved { set_error(&inner, &format!("Could not save queued messages: {error}")); }
                                            inner.emit(EngineUpdate::LocalQueue(session_id.clone()));
                                        } else if matches!(delivery.as_deref(), Some("queue" | "steer"))
                                            && let Some(directory) = directory
                                            && !retired
                                        {
                                            // A rejected queue or steer prompt must stay recoverable.
                                            let saved = inner.message_queues.lock().expect("message queue lock")
                                                .enqueue(&directory, &session_id, text.clone(), files, now());
                                            if let Err(error) = saved { set_error(&inner, &format!("Queued locally in memory, but could not save: {error}")); }
                                            inner.emit(EngineUpdate::LocalQueue(session_id.clone()));
                                        }
                                        let _ = inner.commands.send(Command::TranscriptEvent(AgentEvent::Notice {
                                                    session_id: session_id.clone(),
                                                    text: format!("Prompt failed: {error}"),
                                                    error: true,
                                                    at: now(),
                                                }));
                                        inner.emit(EngineUpdate::Session(session_id.clone()));
                                        set_error(&inner, &error);
                                        // No turn started, so close only the
                                        // window this dispatch opened.
                                        inner.usage_ledger.lock().expect("usage ledger lock")
                                            .close_window_opened_at(&session_id, usage_opened_at, now());
                                    }
                                }
                            });
                        }
                    }
                    Command::Interrupt(session_id) => {
                        if let Some(active) = client.clone() {
                            let inner = inner.clone();
                            tokio::spawn(async move {
                                if let Err(error) = active.interrupt(&session_id).await {
                                    set_error(&inner, &error.to_string());
                                }
                            });
                        }
                    }
                    Command::RevertSession { request_id, session_id, message_id } => {
                        let Some(active) = client.clone() else {
                            inner.emit(EngineUpdate::RevertFinished { request_id, session_id, error: Some(format!("{}.", not_connected(&inner))) });
                            continue;
                        };
                        let inner = inner.clone();
                        tokio::spawn(async move {
                            let mut staged = false;
                            let result = async {
                                active.stage_revert(&session_id, &message_id, true).await.map_err(|error| error.to_string())?;
                                staged = true;
                                active.commit_revert(&session_id).await.map_err(|error| error.to_string())
                            }.await;
                            match result {
                                Ok(()) => {
                                    inner.emit(EngineUpdate::RevertFinished { request_id, session_id: session_id.clone(), error: None });
                                    spawn_open(&inner, active, session_id);
                                }
                                Err(error) => {
                                    if staged {
                                        inner.emit(EngineUpdate::RevertStaged { session_id: session_id.clone() });
                                    }
                                    inner.emit(EngineUpdate::RevertFinished { request_id, session_id, error: Some(error) });
                                }
                            }
                        });
                    }
                    Command::CommitRevert { request_id, session_id } => {
                        let Some(active) = client.clone() else {
                            inner.emit(EngineUpdate::RevertFinished { request_id, session_id, error: Some(format!("{}.", not_connected(&inner))) });
                            continue;
                        };
                        let inner = inner.clone();
                        tokio::spawn(async move {
                            match active.commit_revert(&session_id).await {
                                Ok(()) => {
                                    inner.emit(EngineUpdate::RevertFinished { request_id, session_id: session_id.clone(), error: None });
                                    spawn_open(&inner, active, session_id);
                                }
                                Err(error) => inner.emit(EngineUpdate::RevertFinished { request_id, session_id, error: Some(error.to_string()) }),
                            }
                        });
                    }
                    Command::ClearRevert { request_id, session_id } => {
                        let Some(active) = client.clone() else {
                            inner.emit(EngineUpdate::RevertFinished { request_id, session_id, error: Some(format!("{}.", not_connected(&inner))) });
                            continue;
                        };
                        let inner = inner.clone();
                        tokio::spawn(async move {
                            let error = active.clear_revert(&session_id).await.err().map(|error| error.to_string());
                            inner.emit(EngineUpdate::RevertFinished { request_id, session_id, error });
                        });
                    }
                    Command::BeginTangent { request_id, session_id, boundary_message_id } => {
                        if inner.read(|store| store.retired_sessions.contains(&session_id)) { continue; }
                        if inner.active_runtime() != RuntimeId::OpenCode {
                            inner.emit(EngineUpdate::TangentStarted {
                                request_id,
                                session_id,
                                boundary: None,
                                error: Some("This runtime cannot remove tangent messages from history.".into()),
                            });
                            continue;
                        }
                        if tangent_recoveries.contains(&session_id) {
                            inner.emit(EngineUpdate::TangentStarted {
                                request_id,
                                session_id,
                                boundary: None,
                                error: Some("The previous tangent is still being restored. Try again when it finishes.".into()),
                            });
                            continue;
                        }
                        // Idempotent: an existing boundary stays the anchor. A
                        // second Begin must never move it mid-tangent, or the
                        // messages already sent would escape the revert.
                        if let Some(boundary) = inner.tangent(&session_id) {
                            inner.emit(EngineUpdate::TangentStarted {
                                request_id,
                                session_id,
                                boundary: Some(boundary),
                                error: None,
                            });
                            continue;
                        }
                        if boundary_message_id.trim().is_empty() || !inner.read_view(&session_id).is_some_and(|view| {
                            !view.phase().is_active() && view.with_transcript(|t| t.messages().last()
                                .is_some_and(|m| m.id == boundary_message_id && !m.id.starts_with("local:")))
                        }) {
                            inner.emit(EngineUpdate::TangentStarted {
                                request_id,
                                session_id,
                                boundary: None,
                                error: Some("The conversation changed. Wait for the latest response and retry.".into()),
                            });
                            continue;
                        }
                        let boundary = TangentBoundary {
                            prompt_hashes: Vec::new(),
                            session_id: session_id.clone(),
                            boundary_message_id,
                            started_at: now(),
                            files: false,
                        };
                        store_tangent(&inner, &session_id, Some(boundary.clone()));
                        info!(session = %session_id, boundary = %boundary.boundary_message_id, "tangent started");
                        inner.emit(EngineUpdate::TangentStarted {
                            request_id,
                            session_id,
                            boundary: Some(boundary),
                            error: None,
                        });
                    }
                    Command::EndTangent { request_id, session_id } => {
                        if tangent_recoveries.contains(&session_id) {
                            inner.emit(EngineUpdate::TangentFinished {
                                request_id,
                                session_id,
                                error: Some("The previous tangent is still being restored. Try again when it finishes.".into()),
                            });
                            continue;
                        }
                        // Idempotent: nothing to discard is already the desired
                        // end state, so report success without touching history.
                        let Some(boundary) = inner.tangent(&session_id) else {
                            inner.emit(EngineUpdate::TangentFinished { request_id, session_id, error: None });
                            continue;
                        };
                        if tangent_reverts.contains_key(&session_id) {
                            inner.emit(EngineUpdate::TangentFinished {
                                request_id,
                                session_id,
                                error: Some("A tangent revert is already in progress.".into()),
                            });
                            continue;
                        }
                        // Busy policy: reject rather than revert mid-stream. A
                        // revert while the runtime is producing a turn would
                        // tear history out from under the stream; the boundary
                        // is kept so the caller can retry once the session is
                        // idle (the UI can disable the control from `phase()`).
                        if inner.read_view(&session_id).is_some_and(|view| view.phase().is_active()) {
                            inner.emit(EngineUpdate::TangentFinished {
                                request_id,
                                session_id,
                                error: Some("The session is busy. End the tangent when the current turn finishes.".into()),
                            });
                            continue;
                        }
                        let Some(active) = client.clone() else {
                            inner.emit(EngineUpdate::TangentFinished {
                                request_id,
                                session_id,
                                error: Some(format!("{}.", not_connected(&inner))),
                            });
                            continue;
                        };
                        if boundary.prompt_hashes.is_empty() {
                            clear_tangent(&inner, &session_id, &boundary.boundary_message_id);
                            inner.emit(EngineUpdate::TangentFinished { request_id, session_id, error: None });
                            continue;
                        }
                        tangent_reverts.insert(session_id.clone(), request_id);
                        let inner = inner.clone();
                        tokio::spawn(async move {
                            let error = revert_tangent(&active, &boundary, false).await.err();
                            let boundary_message_id = boundary.boundary_message_id;
                            let _ = inner.commands.send(Command::TangentRevertFinished {
                                request_id,
                                session_id,
                                boundary_message_id,
                                error,
                            });
                        });
                    }
                    Command::TangentRevertFinished { request_id, session_id, boundary_message_id, error } => {
                        if tangent_reverts.get(&session_id) != Some(&request_id) { continue; }
                        tangent_reverts.remove(&session_id);
                        match error {
                            // Keep the boundary: the side conversation is still
                            // in history and the caller can retry EndTangent.
                            Some(error) => {
                                inner.emit(EngineUpdate::TangentFinished { request_id, session_id, error: Some(error) });
                            }
                            None => {
                                clear_tangent(&inner, &session_id, &boundary_message_id);
                                info!(session = %session_id, "tangent ended; runtime history reverted");
                                inner.emit(EngineUpdate::TangentFinished { request_id, session_id: session_id.clone(), error: None });
                                if let Some(active) = client.clone() {
                                    spawn_open(&inner, active, session_id);
                                }
                            }
                        }
                    }
                    Command::TangentRecoveryFinished { session_id, boundary_message_id, error } => {
                        tangent_recoveries.remove(&session_id);
                        // One automatic attempt per launch. A failure keeps the
                        // boundary for an explicit retry or the next launch
                        // instead of looping on every open.
                        tangent_recovery_attempted.insert(session_id.clone());
                        match (error, boundary_message_id) {
                            (Some(error), _) => {
                                set_error(&inner, &format!("Could not restore the main conversation: {error}"));
                                if let Some(boundary) = inner.tangent(&session_id) {
                                    inner.emit(EngineUpdate::TangentChanged { session_id: session_id.clone(), boundary: Some(boundary) });
                                }
                            }
                            (None, Some(boundary_message_id)) => {
                                clear_tangent(&inner, &session_id, &boundary_message_id);
                                info!(session = %session_id, "recovered an unfinished tangent");
                            }
                            (None, None) => {}
                        }
                        open_session_now(&inner, client.clone(), session_id, true);
                    }
                    Command::Slash { request_id, session_id, name, args } => {
                        let Some(active) = client.clone() else {
                            inner.emit(EngineUpdate::SlashCommandFinished { request_id, session_id, error: Some(format!("{}.", not_connected(&inner))) });
                            continue;
                        };
                        let Some(directory) = session_directory(&inner, &session_id).and_then(|path| path.to_str().map(str::to_owned)) else {
                            inner.emit(EngineUpdate::SlashCommandFinished { request_id, session_id, error: Some("This session has no workspace directory".into()) });
                            continue;
                        };
                        let inner = inner.clone();
                        tokio::spawn(async move {
                            let result = if matches!(name.as_str(), "compact" | "compress") {
                                active.compact(&session_id).await.map_err(|error| error.to_string())
                            } else {
                                let skills = active.list_skills(&directory).await.ok();
                                let skill = skills.and_then(|value| {
                                    value
                                        .get("data")
                                        .and_then(Value::as_array)
                                        .or_else(|| value.as_array())
                                        .and_then(|rows| {
                                            rows.iter().find_map(|row| {
                                                let id = row.get("id").and_then(Value::as_str);
                                                let skill_name = row.get("name").and_then(Value::as_str);
                                                (skill_name == Some(name.as_str()) || id == Some(name.as_str()))
                                                    .then(|| id.unwrap_or(name.as_str()).to_owned())
                                            })
                                        })
                                });
                                if let Some(skill) = skill {
                                    active.activate_skill(&session_id, &skill).await.map_err(|error| error.to_string())
                                } else {
                                    active.run_command(&session_id, &name, &args).await.map_err(|error| error.to_string())
                                }
                            };
                            inner.emit(EngineUpdate::SlashCommandFinished { request_id, session_id, error: result.err() });
                        });
                    }
                    Command::ReplyPermission { session_id, request_id, reply } => {
                        if let Some(active) = client.clone() {
                            let inner = inner.clone();
                            tokio::spawn(async move {
                                if let Err(error) = active
                                    .reply_permission(&session_id, &request_id, reply)
                                    .await
                                {
                                    set_error(&inner, &error.to_string());
                                }
                            });
                        }
                    }
                    Command::RefreshPermissions => {
                        if let Some(active) = client.clone() {
                            spawn_refresh_permissions(&inner, active);
                        }
                    }
                    Command::Close(session_id) => {
                        inner.session_loads.lock().expect("session loads lock").remove(&session_id);
                        inner.sass_watches.lock().expect("sass watches lock").unregister(&session_id);
                        stream_activity.remove(&session_id);
                        previews.stop_workspace(&session_id).await;
                        for lease in oauth_flows.values().filter(|lease| lease.session_id == session_id) { lease.cancel.cancel(); }
                        close_to_warm(&inner, &session_id);
                        inner.emit(EngineUpdate::Sessions);
                    }
                    Command::SetDraft { session_id, draft } => {
                        if let Some(view) = inner.read_view(&session_id) {
                            view.set_draft(draft);
                        }
                    }
                    Command::SetScroll { session_id, top, stick } => {
                        if let Some(view) = inner.read_view(&session_id) {
                            view.set_scroll(top, stick);
                        }
                    }
                }
            }
            connection = connect_rx.recv(), if connecting => {
                match connection {
                    Some(ConnectionAttempt { attempt, result }) if attempt == connection_attempt => {
                        connecting = false;
                        match result {
                            Ok(RuntimeConnection { runtime: connected, endpoint, shutdown }) => {
                                info!(
                                    runtime = connected.id().id(),
                                    url = ?endpoint.as_ref().map(|endpoint| endpoint.url.as_str()),
                                    "connected to runtime"
                                );
                                reconnecting = false;
                                reconnect_attempt = reconnect_attempt.wrapping_add(1);
                                event_cancel.cancel();
                                event_cancel = inner.cancel.child_token();
                                pending.clear();
                                runtime_shutdown = shutdown;
                                events = Some(connected.event_stream(event_cancel.clone()));
                                client = Some(connected.clone());
                                connected_to(&inner, connected, endpoint.as_ref());
                            }
                            Err(error) => {
                                let mut store = inner.store.write().expect("store lock");
                                store.connection = ConnectionState::Disconnected;
                                store.last_error = Some(error);
                                store.endpoint = None;
                                drop(store);
                                inner.emit(EngineUpdate::Connection);
                            }
                        }
                    }
                    // A result from a superseded selection: never install it.
                    Some(_) => continue,
                    None => {
                        connecting = false;
                        let mut store = inner.store.write().expect("store lock");
                        store.connection = ConnectionState::Error;
                        store.last_error = Some(format!(
                            "Could not connect to {}",
                            inner.active_runtime().label()
                        ));
                        drop(store);
                        inner.emit(EngineUpdate::Connection);
                    }
                }
            }
            _ = flush.tick(), if !pending.is_empty() => {
                flush_pending(&inner, &mut pending, &mut client, &mut stream_activity, &mut stream_log, &mut stream_journal, &mut seeded_sessions).await;
            }
            raw = next_event(&mut events) => {
                if let Some(raw) = raw {
                    if raw
                        .get("type")
                        .and_then(Value::as_str)
                        .is_some_and(|kind| kind == "server.disconnected")
                    {
                        if !reconnecting {
                            reconnecting = true;
                            reconnect_attempt = reconnect_attempt.wrapping_add(1);
                            let attempt = reconnect_attempt;
                            {
                                let mut store = inner.store.write().expect("store lock");
                                store.connection = ConnectionState::Connecting;
                                store.last_error = None;
                                drop(store);
                            }
                            inner.emit(EngineUpdate::Connection);
                            close_usage_windows_on_disconnect(&inner);
                            spawn_reconnect(
                                inner.clone(),
                                attempt,
                                registry.clone(),
                                inner.active_runtime(),
                                service_file.clone(),
                                connect_cancel.child_token(),
                            );
                        }
                        continue;
                    }
                    pending.push(raw);
                } else {
                    // The stream ended without an explicit `server.disconnected`
                    // frame. Treat it like a disconnect for usage scope: a lost
                    // terminal event must not leave a window open.
                    close_usage_windows_on_disconnect(&inner);
                    events = None;
                }
            }
            _ = settlement.tick() => {
                close_stale_usage_windows(&inner);
                if let Some(id) = inner.read(|store| store.active_session.clone())
                    && let Some(view) = inner.read_view(&id)
                {
                    let last = stream_activity.entry(id.clone()).or_insert_with(Instant::now);
                    let quiet_ms = last.elapsed().as_millis().min(u64::MAX as u128) as u64;
                    let at = now();
                    let mut settled = view.transcript_clone();
                    let result = settled.settle_quiet(quiet_ms, at);
                    if let Some(stalled) = result {
                        stream_log.record_quiet_settlement(&id, quiet_ms, at);
                        if !persist_stream_log(&inner, &mut stream_log, &mut stream_journal).await { continue; }
                        view.update_transcript(|transcript| *transcript = settled);
                        inner.emit(EngineUpdate::SessionSettled { session_id: id, stalled });
                    }
                }
            }
        }
    }
    kill_all_terminals(&inner);
    previews.stop_all().await;
    flush_pending(&inner, &mut pending, &mut client, &mut stream_activity, &mut stream_log, &mut stream_journal, &mut seeded_sessions).await;
    // Reap an owned runtime child (DSH) before the process exits. Bounded by
    // the adapter's own SIGTERM timeout.
    if let Some(handle) = runtime_shutdown.take() {
        handle.shutdown().await;
    }
    if let Err(error) = stream_journal.sync().await { set_error(&inner, &error); }
    info!("engine stopped");
}

/// Publish the explicit, non-fatal state for a selection with no factory.
fn publish_unavailable(inner: &Arc<Inner>, registry: &RuntimeRegistry, runtime: RuntimeId) {
    {
        let mut store = inner.store.write().expect("store lock");
        store.connection = ConnectionState::Disconnected;
        store.last_error = Some(RuntimeRegistry::unavailable_message(runtime));
        store.endpoint = None;
    }
    inner.emit(EngineUpdate::Connection);
    inner.emit(EngineUpdate::RuntimeCapabilities {
        capabilities: registry.capabilities(runtime, false),
    });
}

fn connected_to(
    inner: &Arc<Inner>,
    client: ActiveRuntime,
    endpoint: Option<&vela_opencode::Endpoint>,
) {
    let capabilities = client.capabilities(false);
    {
        let mut store = inner.store.write().expect("store lock");
        store.connection = ConnectionState::Ready;
        store.last_error = None;
        store.endpoint = endpoint.map(|endpoint| endpoint.url.clone());
    }
    inner.emit(EngineUpdate::Connection);
    // Follow the connected adapter's manifest immediately instead of waiting
    // for a Settings probe (which only refreshes the `tui` capability).
    inner.emit(EngineUpdate::RuntimeCapabilities { capabilities });
    spawn_refresh_sessions(inner, client.clone());
    spawn_refresh_permissions(inner, client.clone());
    for id in inner.read(|store| store.views.keys().cloned().collect::<Vec<_>>()) {
        if is_draft_session(&id) {
            continue;
        }
        spawn_open(inner, client.clone(), id);
    }
}

async fn next_event(events: &mut Option<mpsc::Receiver<Value>>) -> Option<Value> {
    match events {
        Some(receiver) => receiver.recv().await,
        None => std::future::pending().await,
    }
}

fn effective_prompt_delivery(
    inner: &Arc<Inner>,
    session_id: &str,
    delivery: Option<String>,
    retry: bool,
) -> Option<String> {
    let pending_queue = inner
        .inbox_tracker
        .lock()
        .expect("inbox tracker lock")
        .has_queued_inputs(session_id);
    let active = inner
        .read_view(session_id)
        .is_some_and(|view| view.phase().is_active());
    prompt_delivery_with_pending_queue(delivery, pending_queue, active, retry)
}

fn prompt_delivery_with_pending_queue(
    delivery: Option<String>,
    pending_queue: bool,
    active: bool,
    retry: bool,
) -> Option<String> {
    if retry || !pending_queue {
        return delivery;
    }
    match delivery.as_deref() {
        Some("steer") if active => delivery,
        Some("steer") => Some("queue".into()),
        Some(_) => delivery,
        None => Some("queue".into()),
    }
}

fn inbox_delivery_message_event(
    session_id: &str,
    inbox_id: &str,
    input: &InboxInput,
    at: i64,
) -> Option<AgentEvent> {
    let message = match input.kind {
        InboxInputKind::User => {
            if input.text.is_empty() && input.attachments.is_empty() {
                return None;
            }
            let mut message = Message::text(inbox_id.to_string(), Role::User, at, input.text.clone());
            message.attachments = input.attachments.clone();
            message
        }
        InboxInputKind::Synthetic => {
            if input.text.trim().is_empty() {
                return None;
            }
            Message::text(inbox_id.to_string(), Role::System, at, input.text.clone())
        }
        InboxInputKind::Other => return None,
    };
    Some(AgentEvent::MessageUpsert {
        session_id: session_id.to_string(),
        message,
    })
}

async fn flush_pending(
    inner: &Arc<Inner>,
    pending: &mut Vec<Value>,
    client: &mut Option<ActiveRuntime>,
    stream_activity: &mut HashMap<String, Instant>,
    stream_log: &mut vela_core::run_log::EventLog,
    stream_journal: &mut crate::stream_journal::StreamJournal,
    seeded_sessions: &mut HashSet<String>,
) {
    let batch = std::mem::take(pending);
    if stream_journal.is_failed() { return; }
    // Sessions synthesized from live events belong to the runtime that sent
    // them; summaries delivered by the runtime are tagged by the adapter.
    let runtime_id = client.as_ref().map(|active| active.id()).unwrap_or_default();
    let mut normalized = Vec::with_capacity(batch.len());
    let mut inbox_refresh = HashSet::new();
    let mut inbox_rehydrate = HashSet::new();
    let mut inbox_changed = HashSet::new();
    for raw in batch {
        let Some(envelope) = vela_core::event::EventEnvelope::parse_at(&raw, now()) else { continue; };
        let event = vela_core::event::parse_envelope(&envelope);
        if envelope.event_type.starts_with("session.inbox.")
            && let Some(session_id) = event
                .session_id()
                .map(str::to_owned)
                .or_else(|| {
                    raw.pointer("/data/sessionID")
                        .and_then(Value::as_str)
                        .filter(|id| !id.is_empty())
                        .map(str::to_owned)
                })
        {
            // Any in-flight list request now predates this inbox event.
            let _ = inner
                .inbox_tracker
                .lock()
                .expect("inbox tracker lock")
                .begin_refresh(&session_id);
            inbox_refresh.insert(session_id);
        }
        let Some(session) = event.session_id().map(str::to_owned) else {
            if let Some(event) = stream_log.append_normalized(&raw, event, envelope.created) { normalized.push((raw, event.event)); }
            continue;
        };
        if inner.read(|store| store.retired_sessions.contains(&session)) { continue; }
        let event = match event {
            AgentEvent::InboxEnqueued {
                session_id,
                inbox_id,
                input,
                ..
            } => {
                if let Some(input) = input {
                    inner
                        .inbox_tracker
                        .lock()
                        .expect("inbox tracker lock")
                        .record_enqueued(&session_id, &inbox_id, input);
                    inbox_changed.insert(session_id);
                }
                continue;
            }
            AgentEvent::InboxCancelled {
                session_id,
                inbox_id,
                ..
            } => {
                inner
                    .inbox_tracker
                    .lock()
                    .expect("inbox tracker lock")
                    .cancel(&session_id, &inbox_id);
                inbox_changed.insert(session_id);
                continue;
            }
            AgentEvent::InboxDelivered {
                session_id,
                inbox_id,
                input,
                at,
            } => {
                let resolved = inner
                    .inbox_tracker
                    .lock()
                    .expect("inbox tracker lock")
                    .take_delivered(&session_id, &inbox_id, input);
                let input = match resolved {
                    crate::inbox_tracker::DeliveryResolution::Input(input) => input,
                    crate::inbox_tracker::DeliveryResolution::AlreadyHandled => continue,
                    crate::inbox_tracker::DeliveryResolution::Unknown => {
                        // The runtime may have admitted the item before this
                        // stream started and dropped it before an inbox
                        // snapshot reached us. Re-read authoritative history.
                        inbox_rehydrate.insert(session_id);
                        continue;
                    }
                };
                inbox_changed.insert(session_id.clone());
                if input.kind == InboxInputKind::User
                    && let Ok(removed) = inner
                        .message_queues
                        .lock()
                        .expect("message queue lock")
                        .remove_matching_delivery(
                            &session_id,
                            &input.text,
                            input.attachments.len(),
                        )
                    && removed
                {
                    inner.emit(EngineUpdate::LocalQueue(session_id.clone()));
                }
                if vela_core::runtime::is_subagent_background_result(&input.text) {
                    continue;
                }
                let Some(delivery_event) =
                    inbox_delivery_message_event(&session_id, &inbox_id, &input, at)
                else {
                    continue;
                };
                delivery_event
            }
            other => other,
        };
        seed_stream_session(inner, &session, seeded_sessions, stream_log);
        if let Some(event) = stream_log.append_normalized(&raw, event, envelope.created) { normalized.push((raw, event.event)); }
    }
    if !persist_stream_log(inner, stream_log, stream_journal).await { return; }
    let mut touched = HashSet::new();
    let mut sessions_changed = false;
    let mut permissions_changed = false;
    let mut rematerialize = false;
    for (raw, event) in normalized {
        // A finished run drains the runtime inbox, so refresh the queue strip
        // even when the runtime does not publish its own inbox event.
        if turn_terminal_at(&event).is_some()
            && let Some(session_id) = event.session_id()
        {
            inbox_refresh.insert(session_id.to_string());
        }
        if event
            .session_id()
            .is_some_and(|id| inner.read(|store| store.retired_sessions.contains(id)))
        {
            continue;
        }
        if let AgentEvent::ToolCalled {
            session_id, input, ..
        } = &event
            && let Some(root) = session_directory(inner, session_id)
        {
            let input = serde_json::from_str::<Value>(input).unwrap_or(Value::Null);
            let paths = tool_input_file_paths(&input);
            if !paths.is_empty() {
                inner.observations.capture_baselines(
                    session_id,
                    &root.to_string_lossy(),
                    paths,
                );
            }
        }
        match &event {
            AgentEvent::ServerConnected => rematerialize = true,
            AgentEvent::SessionCreated { session } => {
                let mut store = inner.store.write().expect("store lock");
                store.upsert_summary(session.clone());
                sessions_changed = true;
            }
            AgentEvent::SessionRenamed {
                id,
                title,
                updated_at,
            } => {
                let mut store = inner.store.write().expect("store lock");
                if let Some(summary) = store.sessions.iter_mut().find(|item| &item.id == id) {
                    summary.title = title.clone();
                    summary.updated_at = *updated_at;
                }
                sessions_changed = true;
            }
            AgentEvent::SessionDeleted { id } => {
                retire_session(inner, id);
                if let Err(error) = stream_journal.remove_session(id.clone()).await { set_error(inner, &error); }
                seeded_sessions.remove(id);
                stream_log.retire_session(id);
                stream_activity.remove(id);
                touched.remove(id);
                continue;
            }
            AgentEvent::PermissionAsked { request } => {
                let mut store = inner.store.write().expect("store lock");
                let entries = store
                    .permissions
                    .entry(request.session_id.clone())
                    .or_default();
                let new_request = !entries.iter().any(|item| item.id == request.id);
                entries.retain(|item| item.id != request.id);
                entries.push(request.clone());
                drop(store);
                if new_request {
                    inner.emit(EngineUpdate::PermissionAsked(request.clone()));
                }
                permissions_changed = true;
            }
            AgentEvent::PermissionReplied {
                session_id,
                request_id,
                ..
            } => {
                let mut store = inner.store.write().expect("store lock");
                if let Some(entries) = store.permissions.get_mut(session_id) {
                    entries.retain(|item| &item.id != request_id);
                }
                permissions_changed = true;
            }
            AgentEvent::TodoUpdated { session_id, todos } => {
                let mut store = inner.store.write().expect("store lock");
                store.todos.insert(session_id.clone(), todos.clone());
                drop(store);
                inner.emit(EngineUpdate::Todo(session_id.clone()));
            }
            AgentEvent::UsageUpdated { session_id, usage } => {
                {
                    let mut store = inner.store.write().expect("store lock");
                    store.usage.insert(session_id.clone(), *usage);
                }
                // Cumulative session snapshot, never a delta: it is stored with
                // its receipt time only to expose unattributable internal spend.
                inner.usage_ledger.lock().expect("usage ledger lock").record_snapshot(
                    crate::usage_ledger::UsageSnapshot {
                        session_id: session_id.clone(),
                        received_at_ms: now(),
                        usage: *usage,
                    },
                );
            }
            AgentEvent::Unknown { event_type } => {
                let mut store = inner.store.write().expect("store lock");
                *store.protocol_drift.entry(event_type.clone()).or_default() += 1;
            }
            _ => {}
        }
        record_live_usage(inner, &event);
        if let Some(terminal_at) = turn_terminal_at(&event)
            && let Some(session_id) = event.session_id()
        {
            match close_usage_window_for_terminal(inner, session_id, terminal_at) {
                crate::usage_ledger::TerminalClose::Closed(window) => {
                    // Reconcile from the runtime's own history: reconnects do
                    // not replay missed events, so the close is the recovery
                    // point.
                    if let Some(active) = client.clone() {
                        spawn_usage_reconcile(inner, active, window);
                    }
                }
                crate::usage_ledger::TerminalClose::Stale => debug!(
                    session = %session_id,
                    terminal_at,
                    "ignored a terminal stamped before the open drive window; it belongs to an earlier turn"
                ),
                crate::usage_ledger::TerminalClose::NoWindow => {}
            }
        }
        if let Some(session_id) = event.session_id()
            && !matches!(
                event,
                AgentEvent::PermissionAsked { .. } | AgentEvent::PermissionReplied { .. }
            )
        {
            {
                let mut loads = inner.session_loads.lock().expect("session loads lock");
                if let Some(load) = loads.get_mut(session_id) {
                    load.record(&event, &raw);
                }
            }
            let summary = inner.read(|store| {
                store
                    .sessions
                    .iter()
                    .find(|item| item.id == session_id)
                    .cloned()
            });
            let view = match inner.read_view(session_id) {
                Some(view) => Some(view),
                None => {
                    // A closed session lives in the warm cache. Background
                    // events update that retained transcript instead of
                    // silently reopening a panel the user closed.
                    let mut store = inner.store.write().expect("store lock");
                    if let Some(entry) = store.warm.get(session_id) {
                        entry.transcript.apply(&event);
                        None
                    } else if store.active_session.as_deref() == Some(session_id) {
                        let summary = summary.unwrap_or_else(|| SessionSummary {
                            id: session_id.to_string(),
                            title: "Background session".into(),
                            directory: String::new(),
                            updated_at: 0,
                            parent_id: None,
                            agent: None,
                            runtime: runtime_id,
                        });
                        let view = Arc::new(SessionView::new(summary));
                        store.views.insert(session_id.to_string(), view.clone());
                        store.upsert_summary(view.summary());
                        Some(view)
                    } else {
                        // Subagent/background sessions are not displayed; their
                        // authoritative history remains in OpenCode.
                        None
                    }
                }
            };
            if let Some(view) = view {
                let changed = view.update_transcript(|transcript| transcript.apply(&event));
                if changed {
                    stream_activity.insert(session_id.to_owned(), Instant::now());
                }
                touched.insert(session_id.to_string());
                view.touch();
            }
        }
    }
    for session_id in inbox_changed {
        if inner.read(|store| store.retired_sessions.contains(&session_id)) {
            continue;
        }
        let items = inner
            .inbox_tracker
            .lock()
            .expect("inbox tracker lock")
            .visible_items(&session_id);
        inner.emit(EngineUpdate::Inbox {
            session_id,
            items,
            error: None,
        });
    }
    if let Some(active) = client.clone() {
        for session_id in inbox_refresh.drain() {
            spawn_inbox_refresh(inner, active.clone(), session_id);
        }
        for session_id in inbox_rehydrate.drain() {
            rehydrate_inbox_session(inner, active.clone(), session_id);
        }
    }
    evict_views(inner);
    for id in touched {
        inner.emit(EngineUpdate::Session(id));
    }
    if sessions_changed {
        inner.emit(EngineUpdate::Sessions);
    }
    if permissions_changed {
        inner.emit(EngineUpdate::Permissions);
    }
    if rematerialize && let Some(client) = client.clone() {
        {
            let mut store = inner.store.write().expect("store lock");
            if store.connection != ConnectionState::Ready {
                store.connection = ConnectionState::Ready;
                store.last_error = None;
                drop(store);
                inner.emit(EngineUpdate::Connection);
            }
        }
        let ids = inner.read(|store| store.views.keys().cloned().collect::<Vec<_>>());
        for id in ids {
            if is_draft_session(&id) {
                continue;
            }
            spawn_open(inner, client.clone(), id);
        }
    }
}

async fn persist_stream_log(
    inner: &Arc<Inner>,
    log: &mut vela_core::run_log::EventLog,
    journal: &mut crate::stream_journal::StreamJournal,
) -> bool {
    match journal.append(log.drain_records()).await {
        Ok(()) => true,
        Err(error) => { set_error(inner, &error); false }
    }
}

// ---- usage ledger wiring -------------------------------------------------
//
// Rows are recorded from two places only: a live `message.updated` that
// reports usage while the session's drive window is open (or while an ancestor
// session is driving, for subagents), and the reconcile re-read that runs when
// the window closes. Session hydration (`spawn_open`, `Command::Loaded`) never
// records: viewing a session is not driving it.

fn usage_parent(inner: &Arc<Inner>, session_id: &str) -> Option<String> {
    inner.read(|store| {
        store
            .sessions
            .iter()
            .find(|session| session.id == session_id)
            .and_then(|session| session.parent_id.clone())
    })
}

/// `session_id` followed by its runtime ancestors. Bounded so a malformed
/// parent cycle cannot loop. Used to attribute a child session's messages to
/// the parent's open drive window.
fn usage_ancestors(inner: &Arc<Inner>, session_id: &str) -> Vec<String> {
    let sessions = inner.read(|store| store.sessions.clone());
    let mut chain = vec![session_id.to_string()];
    let mut cursor = session_id.to_string();
    for _ in 0..64 {
        let Some(parent) = sessions
            .iter()
            .find(|session| session.id == cursor)
            .and_then(|session| session.parent_id.clone())
        else {
            break;
        };
        if chain.iter().any(|id| id == &parent) {
            break;
        }
        chain.push(parent.clone());
        cursor = parent;
    }
    chain
}

/// The window that owns this session's live messages: either its own drive
/// window, or the window of an ancestor Vela is currently driving. Subagent
/// sessions never get a window of their own; the parent's turn produced them.
fn usage_open_window_for(
    inner: &Arc<Inner>,
    session_id: &str,
) -> Option<crate::usage_ledger::DriveWindow> {
    let (direct, open) = {
        let ledger = inner.usage_ledger.lock().expect("usage ledger lock");
        (ledger.window(session_id).cloned(), ledger.open_windows())
    };
    if direct.is_some() {
        return direct;
    }
    if open.is_empty() {
        return None;
    }
    let ancestors = usage_ancestors(inner, session_id);
    open.into_iter()
        .find(|window| window.session_id != session_id && ancestors.contains(&window.session_id))
}

/// Offer a runtime terminal to the session's open drive window.
///
/// The ledger decides whether the terminal belongs to that window's turn; the
/// engine only supplies the runtime's emission stamp and the receipt time. A
/// stale terminal must not close the window, because the window's own turn has
/// not ended yet.
fn close_usage_window_for_terminal(
    inner: &Arc<Inner>,
    session_id: &str,
    terminal_at_ms: i64,
) -> crate::usage_ledger::TerminalClose {
    inner
        .usage_ledger
        .lock()
        .expect("usage ledger lock")
        .close_window_for_terminal(session_id, terminal_at_ms, now())
}

/// Close every open drive window without reconciling.
///
/// A runtime disconnect can drop the terminal event for a turn in flight. The
/// conservative scope choice is to close the window: leaving it open would
/// record later same-session messages as Vela spend. The price is that the
/// turn's unfetched tail is not recorded, which is stated in the warning.
/// Disconnect closes are not turn-scoped: every event the runtime could still
/// send is gone with the connection.
fn close_usage_windows_on_disconnect(inner: &Arc<Inner>) {
    let closed = inner
        .usage_ledger
        .lock()
        .expect("usage ledger lock")
        .close_all_windows(now());
    if !closed.is_empty() {
        warn!(
            windows = closed.len(),
            sessions = ?closed.iter().map(|window| window.session_id.as_str()).collect::<Vec<_>>(),
            "runtime disconnected with open usage windows; closed without reconcile, so each turn's tail may be unrecorded"
        );
    }
}

/// Age backstop for a lost terminal event, run from the periodic settlement
/// tick. Closes windows older than [`crate::usage_ledger::WINDOW_MAX_AGE_MS`]
/// without reconciling and warns that the tail may be unrecorded.
fn close_stale_usage_windows(inner: &Arc<Inner>) {
    let at = now();
    let closed = inner
        .usage_ledger
        .lock()
        .expect("usage ledger lock")
        .close_stale_windows(at, crate::usage_ledger::WINDOW_MAX_AGE_MS);
    for window in &closed {
        warn!(
            session = %window.session_id,
            opened_at = window.opened_at_ms,
            age_ms = at.saturating_sub(window.opened_at_ms),
            "closed a stale usage window without reconcile; its terminal event was lost, so the tail may be unrecorded"
        );
    }
}

fn usage_row(
    session_id: &str,
    parent_session_id: Option<String>,
    message: &vela_core::transcript::Message,
    usage: &vela_core::transcript::MessageUsage,
) -> crate::usage_ledger::UsageRow {
    crate::usage_ledger::UsageRow {
        session_id: session_id.to_string(),
        parent_session_id,
        message_id: message.id.clone(),
        provider: usage.provider.clone().unwrap_or_default(),
        model: message.model.clone().unwrap_or_default(),
        agent: message.agent.clone().unwrap_or_default(),
        created_at_ms: message.created_at,
        recorded_at_ms: now(),
        input: usage.input,
        output: usage.output,
        reasoning: usage.reasoning,
        cache_read: usage.cache_read,
        cache_write: usage.cache_write,
        cost: usage.cost,
        finish: message.finish.clone(),
    }
}

/// A turn reaches a terminal state when the runtime reports idle/failure, and
/// the runtime's emission stamp is the only turn identity it carries. This is
/// the only place a drive window can close on an event, and it goes through
/// [`crate::usage_ledger::UsageLedger::close_window_for_terminal`], which
/// refuses a terminal stamped before the window opened.
fn turn_terminal_at(event: &AgentEvent) -> Option<i64> {
    match event {
        AgentEvent::Idle { at, .. } => Some(*at),
        AgentEvent::SessionStatus { phase, at, .. } if !phase.is_active() => Some(*at),
        AgentEvent::ExecutionSucceeded { at, .. } | AgentEvent::ExecutionFailed { at, .. } => {
            Some(*at)
        }
        _ => None,
    }
}

fn record_live_usage(inner: &Arc<Inner>, event: &AgentEvent) {
    let AgentEvent::MessageUpsert { session_id, message } = event else {
        return;
    };
    if message.role != vela_core::transcript::Role::Assistant {
        return;
    }
    let Some(usage) = message.usage.as_ref() else {
        return;
    };
    // Read the parent and the owning window before taking the ledger lock:
    // never nest store inside it.
    let Some(window) = usage_open_window_for(inner, session_id) else {
        return;
    };
    let parent = usage_parent(inner, session_id);
    let row = usage_row(session_id, parent, message, usage);
    let mut ledger = inner.usage_ledger.lock().expect("usage ledger lock");
    if row.session_id == window.session_id {
        ledger.record_windowed(row, &window);
    } else {
        // A subagent session's message: the parent's drive window owns it.
        // The child session does not get its own window, so scope the row to
        // the parent's open bounds instead of requiring session equality.
        let end = window.closed_at_ms.unwrap_or_else(now);
        ledger.record_in_bounds(row, window.opened_at_ms, end);
    }
}

/// Child sessions produced by a Vela-driven turn. Their rows are recorded under
/// the child session id with `parent_session_id` pointing at the parent; they
/// are folded into parent totals only by an explicit rollup.
fn usage_descendants_in(sessions: &[SessionSummary], root: &str) -> Vec<(String, Option<String>)> {
    let mut found: Vec<(String, Option<String>)> = Vec::new();
    let mut frontier = vec![root.to_string()];
    while let Some(parent) = frontier.pop() {
        for session in sessions {
            if session.parent_id.as_deref() != Some(parent.as_str()) {
                continue;
            }
            if found.iter().any(|(id, _)| id == &session.id) {
                continue;
            }
            found.push((session.id.clone(), Some(parent.clone())));
            frontier.push(session.id.clone());
        }
    }
    found
}

/// Descendants discovered when the window closes. The live store only knows
/// child sessions the runtime already announced; a turn can create children
/// that are missing from it (no `session.created` reached Vela). Refresh the
/// inventory first so reconciliation sees them, merging rather than replacing
/// so directory-scoped state and retired ids are not disturbed.
async fn usage_descendants_at_close(
    inner: &Arc<Inner>,
    client: &ActiveRuntime,
    root: &str,
) -> Vec<(String, Option<String>)> {
    let mut sessions = inner.read(|store| store.sessions.clone());
    match client.list_sessions(None).await {
        Ok(listed) => {
            for session in listed {
                match sessions
                    .iter_mut()
                    .find(|existing| existing.id == session.id)
                {
                    Some(existing) => {
                        if existing.parent_id.is_none() {
                            existing.parent_id = session.parent_id;
                        }
                    }
                    None => sessions.push(session),
                }
            }
        }
        Err(error) => {
            warn!(%error, "usage reconcile could not refresh the session inventory");
        }
    }
    usage_descendants_in(&sessions, root)
}

/// Capture the first window's baseline from the runtime when Vela has not seen
/// a cumulative snapshot yet. Runs on the Tokio runtime, never on GPUI; the
/// window is already open, so rows recorded while this is in flight stay in
/// the ledger and the baseline remains the conservative (possibly later)
/// cumulative value.
fn spawn_usage_baseline(
    inner: &Arc<Inner>,
    client: ActiveRuntime,
    session_id: String,
    captured_at_ms: i64,
) {
    let inner = inner.clone();
    tokio::spawn(async move {
        match client.session_usage(&session_id).await {
            Ok(Some(usage)) => {
                let mut ledger = inner.usage_ledger.lock().expect("usage ledger lock");
                ledger.set_baseline(crate::usage_ledger::UsageSnapshot {
                    session_id,
                    received_at_ms: captured_at_ms,
                    usage,
                });
            }
            Ok(None) => {
                debug!(session = %session_id, "runtime reported no baseline usage");
            }
            Err(error) => {
                warn!(session = %session_id, %error, "usage baseline fetch failed");
            }
        }
    });
}

fn spawn_usage_reconcile(
    inner: &Arc<Inner>,
    client: ActiveRuntime,
    window: crate::usage_ledger::DriveWindow,
) {
    let inner = inner.clone();
    tokio::spawn(async move {
        reconcile_usage_window(&inner, &client, &window).await;
    });
}

/// Re-read the closed window's session (and its descendants) once and upsert
/// every assistant message that reports usage inside the window bounds. This is
/// the recovery point for stream gaps and for messages whose live event raced
/// the close; the `(session, message)` key keeps it idempotent.
async fn reconcile_usage_window(
    inner: &Arc<Inner>,
    client: &ActiveRuntime,
    window: &crate::usage_ledger::DriveWindow,
) {
    let end = window.closed_at_ms.unwrap_or_else(now);
    let mut targets = vec![(window.session_id.clone(), usage_parent(inner, &window.session_id))];
    targets.extend(usage_descendants_at_close(inner, client, &window.session_id).await);
    for (session_id, parent) in targets {
        let value = match client.load_messages(&session_id).await {
            Ok(value) => value,
            Err(error) => {
                warn!(session = %session_id, %error, "usage reconcile could not re-read session");
                continue;
            }
        };
        let messages = value.as_array().cloned().unwrap_or_default();
        let mut added = 0usize;
        {
            let mut ledger = inner.usage_ledger.lock().expect("usage ledger lock");
            for raw in messages {
                let Some(message) = vela_core::transcript::message_from_json(&raw) else {
                    continue;
                };
                if message.role != vela_core::transcript::Role::Assistant {
                    continue;
                }
                let Some(usage) = message.usage.as_ref() else {
                    continue;
                };
                let row = usage_row(&session_id, parent.clone(), &message, usage);
                if ledger.record_in_bounds(row, window.opened_at_ms, end) {
                    added += 1;
                }
            }
        }
        if added > 0 {
            debug!(session = %session_id, rows = added, "usage reconcile recovered missed messages");
        }
    }
}

fn seed_stream_session(
    inner: &Arc<Inner>, session: &str, seeded: &mut HashSet<String>,
    log: &mut vela_core::run_log::EventLog,
) {
    if !seeded.insert(session.to_owned()) { return; }
    if let Some(view) = inner.read_view(session) {
        view.with_transcript(|transcript| { log.record_snapshot(session, transcript.messages().to_vec(), transcript.phase()); });
    } else {
        let mut store = inner.store.write().expect("store lock");
        if let Some(entry) = store.warm.get(session) {
            log.record_snapshot(session, entry.transcript.messages().to_vec(), entry.transcript.phase());
        }
    }
}

impl Inner {
    /// The persisted harness selection. Both startup and every harness change
    /// read the runtime here rather than assuming OpenCode.
    fn active_runtime(&self) -> RuntimeId {
        self.settings
            .read()
            .expect("settings lock")
            .active_runtime()
    }

    fn read<R>(&self, read: impl FnOnce(&Store) -> R) -> R {
        let store = self.store.read().expect("store lock");
        read(&store)
    }

    fn read_view(&self, id: &str) -> Option<Arc<SessionView>> {
        self.store
            .read()
            .expect("store lock")
            .views
            .get(id)
            .cloned()
    }

    /// Boundary of the tangent currently open on `id`, if any. Settings are
    /// authoritative so a warm/evicted view can never hold a stale copy.
    fn tangent(&self, id: &str) -> Option<TangentBoundary> {
        self.settings
            .read()
            .expect("settings lock")
            .tangents
            .get(id)
            .cloned()
    }

    /// A boundary persisted before this process started. Live tangents are
    /// excluded: their boundary must not be reverted just because the user
    /// reopened the session.
    fn stale_tangent(&self, id: &str) -> Option<TangentBoundary> {
        self.tangent(id)
            .filter(|boundary| boundary.started_at < self.started_at)
    }

    fn emit(&self, update: EngineUpdate) {
        // Prepare derived Markdown once per published batch, never in a UI getter.
        let session = match &update {
            EngineUpdate::Session(id) => Some(id.as_str()),
            EngineUpdate::SessionSettled { session_id, .. } => Some(session_id.as_str()),
            _ => None,
        };
        if let Some(view) = session.and_then(|id| self.read_view(id)) {
            view.prepare_markdown();
        }
        let _ = self.updates.send(update);
    }
}

fn update_sass_watch(inner: &Arc<Inner>, session_id: &str, enabled: bool) -> Result<(), String> {
    if !enabled {
        let mut watches = inner.sass_watches.lock().expect("sass watches lock");
        let updates = watches.disable(session_id);
        if updates.is_empty() { inner.emit(watches.snapshot(session_id)); }
        for update in updates { inner.emit(update); }
        if watches.registered(session_id) && let Err(error) = watches.set_preference(session_id, false) {
            for update in watches.fail(session_id, error.clone()) { inner.emit(update); }
            return Err(error);
        }
        return Ok(());
    }
    let directory = inner.read_view(session_id).map(|view| view.summary().directory)
        .ok_or_else(|| "Open a session to watch Sass files".to_owned());
    let root = match directory.and_then(|directory| sass_root(&directory)) {
        Ok(root) => root,
        Err(error) => {
            emit_sass_failure(inner, session_id, error.clone());
            return Err(error);
        }
    };
    let worker = {
        let mut watches = inner.sass_watches.lock().expect("sass watches lock");
        watches.register(session_id, root);
        if let Err(error) = watches.set_preference(session_id, true) {
            for update in watches.fail(session_id, error.clone()) { inner.emit(update); }
            return Err(error);
        }
        let worker = watches.start(session_id, &inner.cancel);
        if let Some(worker) = &worker {
            let lines = watches.lines(session_id);
            for update in watches.publish(worker, lines) { inner.emit(update); }
        } else { inner.emit(watches.snapshot(session_id)); }
        worker
    };
    if let Some(worker) = worker { spawn_sass_watch(inner.clone(), worker); }
    Ok(())
}

fn register_sass_context(inner: &Arc<Inner>, summary: &SessionSummary) {
    if let Ok(root) = sass_root(&summary.directory) {
        let mut watches = inner.sass_watches.lock().expect("sass watches lock");
        let fresh = watches.register(&summary.id, root);
        let worker = match if fresh {
            watches.configured(&summary.id)
        } else {
            Ok(false)
        } {
            Ok(true) if fresh => watches.start(&summary.id, &inner.cancel),
            Ok(true) => None,
            Ok(false) => None,
            Err(error) => {
                for update in watches.fail(&summary.id, error) {
                    inner.emit(update);
                }
                return;
            }
        };
        inner.emit(watches.snapshot(&summary.id));
        drop(watches);
        if let Some(worker) = worker {
            spawn_sass_watch(inner.clone(), worker);
        }
    }
}

fn ensure_view(inner: &Arc<Inner>, summary: SessionSummary) -> Arc<SessionView> {
    register_sass_context(inner, &summary);

    if !summary.directory.is_empty()
        && let Err(error) = inner.observations.attach(&summary.id, &summary.directory)
        && !inner.cancel.is_cancelled()
    {
        tracing::warn!(%error, "could not attach workspace observation");
    }
    if let Some(view) = inner.read_view(&summary.id) {
        view.set_summary(summary);
        view.touch();
        return view;
    }
    let warmed = {
        inner
            .store
            .write()
            .expect("store lock")
            .warm
            .remove(&summary.id)
    };
    if let Some(entry) = warmed {
        let view = Arc::new(SessionView::from_warm(entry));
        view.set_summary(summary.clone());
        inner
            .store
            .write()
            .expect("store lock")
            .insert_view(view.clone());
        return view;
    }
    let view = Arc::new(SessionView::new(summary.clone()));
    let mut store = inner.store.write().expect("store lock");
    store.insert_view(view.clone());
    store.upsert_summary(summary);
    view
}

fn close_to_warm(inner: &Arc<Inner>, id: &str) {
    inner
        .session_loads
        .lock()
        .expect("session loads lock")
        .remove(id);
    inner.observations.detach(id);
    // Remove the view under the lock, but clone its transcript outside it:
    // a large close must not stall UI reads that take the global store lock.
    let Some(view) = inner
        .store
        .write()
        .expect("store lock")
        .views
        .remove(id)
    else {
        return;
    };
    let transcript = view.transcript_clone();
    let entry = WarmEntry::new(view.summary(), transcript)
        .with_draft(view.draft())
        .with_scroll(view.scroll());
    let mut store = inner.store.write().expect("store lock");
    // A reopen that won the race owns the live view and its active ownership;
    // do not shadow it in warm or clear the new activation.
    if store.views.contains_key(id) {
        return;
    }
    store.warm.insert(entry);
    if store.active_session.as_deref() == Some(id) {
        store.active_session = None;
    }
}

fn retire_session(inner: &Arc<Inner>, id: &str) {
    {
        let mut store = inner.store.write().expect("store lock");
        if store.retired_sessions.contains(id) {
            return;
        }
        store.retire_session(id);
    }
    inner.observations.detach(id);
    inner.forms.lock().expect("forms lock").remove(id);
    inner.inbox_tracker.lock().expect("inbox tracker lock").retire(id);
    inner.emit(EngineUpdate::SessionRemoved(id.to_owned()));
    inner.emit(EngineUpdate::Sessions);
    inner.emit(EngineUpdate::Permissions);
    // Run the actor's preview/OAuth close cleanup without retaining deleted
    // conversation state in the warm cache.
    let _ = inner.commands.send(Command::Close(id.to_owned()));
}

fn evict_views(inner: &Arc<Inner>) {
    // The closed-session cache setting must never evict a visible panel.
    // Keep the historical navigation allowance above the live UI capacity.
    let limit = inner.config.warm_sessions.saturating_add(1)
        .max(vela_core::session::MAX_SIMULTANEOUS_PANELS);
    loop {
        let victim = {
            let store = inner.store.read().expect("store lock");
            if store.views.len() <= limit {
                None
            } else {
                store
                    .views
                    .iter()
                    .filter(|(id, _)| store.active_session.as_deref() != Some(id.as_str()))
                    .min_by_key(|(_, view)| view.last_used())
                    .map(|(id, _)| id.clone())
            }
        };
        let Some(id) = victim else { break };
        close_to_warm(inner, &id);
    }
}

/// Warm navigation: a retained view is promoted and shown immediately. Network
/// reconciliation happens in the background and never gates the first frame.
fn open_session_now(
    inner: &Arc<Inner>,
    client: Option<ActiveRuntime>,
    id: String,
    reconcile: bool,
) {
    if let Some(view) = inner.read_view(&id) {
        view.touch();
        {
            let mut store = inner.store.write().expect("store lock");
            store.active_session = Some(id.clone());
        }
        inner.emit(EngineUpdate::Session(id.clone()));
        // Recovery cleared a boundary the view may already have read into its
        // transcript, so that caller forces a re-read instead of trusting the
        // warm frame. Ordinary warm navigation stays network-free.
        if reconcile && let Some(active) = client {
            spawn_open(inner, active, id.clone());
        }
        if let Some(view) = inner.read_view(&id) {
            register_sass_context(inner, &view.summary());
        }
        evict_views(inner);
        return;
    }
    let warmed = inner.store.write().expect("store lock").warm.remove(&id);
    let promoted = warmed.map(|entry| {
        // Deriving a warm Markdown snapshot must not hold the global store.
        let view = std::sync::Arc::new(SessionView::from_warm(entry));
        inner.store.write().expect("store lock").insert_view(view.clone());
        view
    });
    if promoted.is_none() {
        let summary = inner.read(|store| {
            store.sessions.iter().find(|item| item.id == id).cloned()
        });
        if let Some(summary) = summary {
            let view = std::sync::Arc::new(SessionView::new(summary));
            let mut store = inner.store.write().expect("store lock");
            store.insert_view(view);
        }
    }
    inner.emit(EngineUpdate::Session(id.clone()));
    if let Some(active) = client {
        spawn_open(inner, active, id.clone());
    } else {
        set_error(inner, &not_connected(inner));
    }
    if let Some(view) = inner.read_view(&id) {
        register_sass_context(inner, &view.summary());
    }
    evict_views(inner);
}

/// Record or clear a tangent boundary and persist it through the same coalesced
/// settings writer as the other session-keyed runtime state.
fn store_tangent(inner: &Arc<Inner>, session_id: &str, boundary: Option<TangentBoundary>) {
    let snapshot = {
        let mut settings = inner.settings.write().expect("settings lock");
        match boundary {
            Some(boundary) => {
                settings.tangents.insert(session_id.to_owned(), boundary);
            }
            None => {
                settings.tangents.remove(session_id);
            }
        }
        settings.clone()
    };
    inner.settings_writer.queue(snapshot);
}

/// Clear the boundary only if it is still the one the caller reverted. A newer
/// Begin (which cannot replace an existing boundary, but may race a recovery)
/// keeps its own anchor. Emits the transcript-filter change on success.
fn clear_tangent(inner: &Arc<Inner>, session_id: &str, boundary_message_id: &str) {
    let snapshot = {
        let mut settings = inner.settings.write().expect("settings lock");
        let matches = settings
            .tangents
            .get(session_id)
            .is_some_and(|boundary| boundary.boundary_message_id == boundary_message_id);
        if !matches {
            return;
        }
        settings.tangents.remove(session_id);
        settings.clone()
    };
    inner.settings_writer.queue(snapshot);
    inner.emit(EngineUpdate::TangentChanged {
        session_id: session_id.to_owned(),
        boundary: None,
    });
}

fn tangent_hash(text: &str) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

// Revert is inclusive. Validate the entire suffix against explicit sends before
// touching the runtime. A cached projection can be stale or contain local IDs.
async fn revert_tangent(
    client: &ActiveRuntime,
    boundary: &TangentBoundary,
    recovering: bool,
) -> Result<(), String> {
    use vela_core::transcript::{Role, message_from_json};
    let session = &boundary.session_id;
    let history = client.load_messages(session).await.map_err(|e| e.to_string())?;
    let unsafe_history = "Could not verify the tangent messages. Conversation history was left intact.";
    let items = history.get("data").or_else(|| history.get("messages")).unwrap_or(&history)
        .as_array().ok_or(unsafe_history)?;
    fn id(item: &Value) -> Option<&str> {
        item.get("info").unwrap_or(item).get("id")?.as_str()
    }
    let index = items.iter().rposition(|item| id(item) == Some(&boundary.boundary_message_id))
        .ok_or(unsafe_history)?;
    let tail = &items[index + 1..];
    // The app may have quit after commit but before saving the cleared
    // marker. During live use a send could still be in flight.
    if recovering && tail.is_empty() {
        return Ok(());
    }
    let first = tail.first().and_then(message_from_json).ok_or(unsafe_history)?;
    if first.role != Role::User || first.id.is_empty() || first.id.starts_with("local:")
        || items[..=index].iter().any(|m| id(m) == Some(&first.id))
    {
        return Err(unsafe_history.into());
    }
    let mut expected = boundary.prompt_hashes.iter();
    for item in tail {
        let info = item.get("info").unwrap_or(item);
        match info.get("type").or_else(|| info.get("role")).and_then(Value::as_str) {
            Some("user") => {
                let message = message_from_json(item).ok_or(unsafe_history)?;
                let text = message.parts.iter().map(|part| part.kind.text()).collect::<String>();
                if !message.attachments.is_empty() || expected.next() != Some(&tangent_hash(&text)) {
                    return Err(unsafe_history.into());
                }
            }
            Some("assistant" | "agent-switched" | "model-switched") => {}
            _ => return Err(unsafe_history.into()),
        }
    }
    if expected.next().is_some() { return Err(unsafe_history.into()); }
    let staged = client.stage_revert(session, &first.id, false).await.map_err(|e| e.to_string())?;
    if staged.get("data").unwrap_or(&staged).get("messageID").and_then(Value::as_str)
        .is_some_and(|target| target != first.id)
    {
        let _ = client.clear_revert(session).await;
        return Err(unsafe_history.into());
    }
    client.commit_revert(session).await.map_err(|e| e.to_string())
}

fn spawn_tangent_recovery(inner: Arc<Inner>, client: ActiveRuntime, session_id: String) {
    tokio::spawn(async move {
        let Some(boundary) = inner.tangent(&session_id) else {
            let _ = inner.commands.send(Command::TangentRecoveryFinished {
                session_id,
                boundary_message_id: None,
                error: None,
            });
            return;
        };
        let error = revert_tangent(&client, &boundary, true).await.err();
        let _ = inner.commands.send(Command::TangentRecoveryFinished {
            session_id,
            boundary_message_id: Some(boundary.boundary_message_id),
            error,
        });
    });
}

fn spawn_open(inner: &Arc<Inner>, client: ActiveRuntime, session_id: String) {
    if is_draft_session(&session_id) {
        return;
    }
    let generation = uuid::Uuid::new_v4();
    inner
        .session_loads
        .lock()
        .expect("session loads lock")
        .insert(session_id.clone(), SessionLoad::new(generation));
    if let Some(view) = inner.read_view(&session_id) {
        view.touch();
    }
    let inner = inner.clone();
    tokio::spawn(async move {
        let result = async {
            let summary = client
                .get_session(&session_id)
                .await
                .map_err(|e| e.to_string())?;
            let messages = client
                .load_messages(&session_id)
                .await
                .map_err(|e| e.to_string())?;
            Ok((summary, messages))
        }
        .await;
        let _ = inner.commands.send(Command::Loaded {
            session_id,
            generation,
            result,
        });
    });
}

fn spawn_open_directory(inner: &Arc<Inner>, client: ActiveRuntime, directory: String) {
    let inner = inner.clone();
    tokio::spawn(async move {
        match client.create_session(&directory).await {
            Ok(summary) => {
                tracing::debug!(session = %summary.id, "created session");
                let session_id = summary.id.clone();
                let generation = uuid::Uuid::new_v4();
                inner
                    .session_loads
                    .lock()
                    .expect("session loads lock")
                    .insert(session_id.clone(), SessionLoad::new(generation));
                ensure_view(&inner, summary);
                inner.emit(EngineUpdate::WorkspaceOpened {
                    directory: directory.clone(),
                    result: Ok(session_id.clone()),
                });
                inner.emit(EngineUpdate::Sessions);
                let result = async {
                    let messages = client
                        .load_messages(&session_id)
                        .await
                        .map_err(|e| e.to_string())?;
                    let summary = client
                        .get_session(&session_id)
                        .await
                        .map_err(|e| e.to_string())?;
                    Ok((summary, messages))
                }
                .await;
                let _ = inner.commands.send(Command::Loaded {
                    session_id,
                    generation,
                    result,
                });
            }
            Err(error) => {
                tracing::warn!(%error, "create session failed");
                set_error(&inner, &format!("Could not open workspace: {error}"));
                inner.emit(EngineUpdate::WorkspaceOpened {
                    directory,
                    result: Err(error.to_string()),
                });
            }
        }
    });
}

/// File-path fields used by tool inputs, matching Source's recursive
/// `collectFilePaths`: `filePath`, `file_path` and `path`, with HTTP values
/// skipped. Order is retained and exact duplicates are removed.
fn tool_input_file_paths(input: &Value) -> Vec<String> {
    fn walk(value: &Value, paths: &mut Vec<String>, seen: &mut HashSet<String>) {
        match value {
            Value::Array(items) => {
                for item in items {
                    walk(item, paths, seen);
                }
            }
            Value::Object(fields) => {
                for (key, value) in fields {
                    if matches!(key.as_str(), "filePath" | "file_path" | "path")
                        && let Some(path) = value.as_str()
                    {
                        if !path.starts_with("http") && seen.insert(path.to_owned()) {
                            paths.push(path.to_owned());
                        }
                        continue;
                    }
                    walk(value, paths, seen);
                }
            }
            _ => {}
        }
    }
    let mut paths = Vec::new();
    walk(input, &mut paths, &mut HashSet::new());
    paths
}

fn is_draft_session(session_id: &str) -> bool {
    session_id.starts_with("draft_")
}

fn session_directory(inner: &Arc<Inner>, session_id: &str) -> Option<PathBuf> {
    inner
        .read_view(session_id)
        .map(|view| PathBuf::from(view.summary().directory))
        .or_else(|| {
            inner.read(|store| {
                store
                    .sessions
                    .iter()
                    .find(|session| session.id == session_id)
                    .map(|session| PathBuf::from(&session.directory))
            })
        })
        .filter(|root| !root.as_os_str().is_empty())
}

fn spawn_load_recovery(inner: &Arc<Inner>, session_id: String) {
    let Some(root) = session_directory(inner, &session_id) else {
        inner.emit(EngineUpdate::RecoveryFailed {
            session_id,
            error: "This session has no workspace directory".into(),
        });
        return;
    };
    let inner = inner.clone();
    tokio::spawn(async move {
        let result = tokio::task::spawn_blocking(move || crate::recovery::records(&root))
            .await
            .map_err(|error| error.to_string())
            .and_then(|result| result.map_err(|error| error.to_string()));
        match result {
            Ok(records) => inner.emit(EngineUpdate::Recovery { session_id, records }),
            Err(error) => inner.emit(EngineUpdate::RecoveryFailed { session_id, error }),
        }
    });
}

fn spawn_open_file_workspace(
    inner: &Arc<Inner>,
    client: ActiveRuntime,
    file: String,
    reply: tokio::sync::oneshot::Sender<Result<crate::FileWorkspace, String>>,
) {
    let inner = inner.clone();
    tokio::spawn(async move {
        if reply.is_closed() || inner.cancel.is_cancelled() {
            return;
        }
        let target =
            match tokio::task::spawn_blocking(move || crate::file_workspace::resolve(&file))
                .await
                .map_err(|error| error.to_string())
                .and_then(|result| result)
            {
                Ok(target) => target,
                Err(error) => {
                    let _ = reply.send(Err(error));
                    return;
                }
            };
        if reply.is_closed() || inner.cancel.is_cancelled() {
            return;
        }
        match client.create_session(&target.directory).await {
            Ok(mut summary) => {
                summary.directory = target.directory.clone();
                let session_id = summary.id.clone();
                // Keep this as an inventory entry until the frontend accepts
                // the captured request. No observer, Sass, terminal or active
                // view can be stolen by an obsolete file-dialog completion.
                inner
                    .store
                    .write()
                    .expect("store lock")
                    .upsert_summary(summary);
                inner.emit(EngineUpdate::Sessions);
                let _ = reply.send(Ok(crate::FileWorkspace {
                    session_id,
                    directory: target.directory,
                    path: target.path,
                }));
            }
            Err(error) => {
                let _ = reply.send(Err(error.to_string()));
            }
        }
    });
}

fn spawn_refresh_sessions(inner: &Arc<Inner>, client: ActiveRuntime) {
    let inner = inner.clone();
    tokio::spawn(async move {
        match client.list_sessions(None).await {
            Ok(mut sessions) => {
                sessions.sort_by_key(|left| std::cmp::Reverse(left.updated_at));
                {
                    let mut store = inner.store.write().expect("store lock");
                    sessions.retain(|session| !store.retired_sessions.contains(&session.id));
                    store.sessions = sessions;
                }
                inner.emit(EngineUpdate::Sessions);
            }
            Err(error) => set_error(&inner, &format!("Could not list sessions: {error}")),
        }
    });
}

fn spawn_refresh_permissions(inner: &Arc<Inner>, client: ActiveRuntime) {
    let inner = inner.clone();
    tokio::spawn(async move {
        match client.list_permissions(None).await {
            Ok(permissions) => {
                let mut grouped: std::collections::HashMap<String, Vec<PermissionRequest>> =
                    std::collections::HashMap::new();
                for request in permissions {
                    grouped
                        .entry(request.session_id.clone())
                        .or_default()
                        .push(request);
                }
                {
                    let mut store = inner.store.write().expect("store lock");
                    grouped.retain(|id, _| !store.retired_sessions.contains(id));
                    store.permissions = grouped;
                }
                inner.emit(EngineUpdate::Permissions);
            }
            Err(error) => debug!(%error, "permission refresh failed"),
        }
    });
}

/// Keep re-resolving the selected runtime's registration until a healthy
/// service returns. A stopped daemon may be restarted much later; the engine
/// stays connected to the window and rehydrates when the new endpoint appears
/// instead of giving up after one timeout.
fn spawn_reconnect(
    inner: Arc<Inner>,
    attempt: u64,
    registry: RuntimeRegistry,
    runtime: RuntimeId,
    service_file: PathBuf,
    cancel: CancellationToken,
) {
    tokio::spawn(async move {
        loop {
            if inner.cancel.is_cancelled() || cancel.is_cancelled() {
                return;
            }
            if let Some(result) = registry.reconnect(runtime, &service_file).await {
                if cancel.is_cancelled() {
                    return;
                }
                let result = result
                    .map(|connection| (connection, service_file.clone()))
                    .map_err(|error| {
                        format!("Could not reconnect to {}: {error}", runtime.label())
                    });
                let _ = inner
                    .commands
                    .send(Command::ReconnectFinished { attempt, result });
                return;
            }
            tokio::select! {
                _ = cancel.cancelled() => return,
                _ = tokio::time::sleep(Duration::from_millis(500)) => {}
            }
        }
    });
}

/// Connect the selected runtime, retrying service startup failures. Results
/// carry the selection `attempt` so a superseded harness can never install a
/// late connection.
fn spawn_connect(
    registry: RuntimeRegistry,
    runtime: RuntimeId,
    service_file: PathBuf,
    attempt: u64,
    tx: mpsc::Sender<ConnectionAttempt>,
    cancel: CancellationToken,
) {
    tokio::spawn(async move {
        let Some(factory) = crate::runtime_registry::factory(runtime) else {
            let _ = tx
                .send(ConnectionAttempt {
                    attempt,
                    result: Err(RuntimeRegistry::unavailable_message(runtime)),
                })
                .await;
            return;
        };
        loop {
            if cancel.is_cancelled() {
                return;
            }
            let result = tokio::select! {
                _ = cancel.cancelled() => return,
                result = registry.connect(runtime, &service_file) => result,
            };
            match result {
                Ok(connection) => {
                    let _ = tx.send(ConnectionAttempt{ attempt, result: Ok(connection) }).await;
                    return;
                }
                // DSH owns its child: a spawn/auth failure is a terminal,
                // user-visible disconnected state instead of an infinite retry.
                Err(error) if !factory.retries_connect() => {
                    let _ = tx.send(ConnectionAttempt { attempt, result: Err(error) }).await;
                    return;
                }
                Err(error) if !cancel.is_cancelled() => {
                    warn!(runtime = runtime.id(), %error, "runtime connection failed; retrying");
                }
                Err(_) => return,
            }
            tokio::select! {
                _ = cancel.cancelled() => return,
                _ = tokio::time::sleep(Duration::from_secs(2)) => {}
            }
        }
    });
}

fn rehydrate_inbox_session(inner: &Arc<Inner>, client: ActiveRuntime, session_id: String) {
    if inner.read_view(&session_id).is_some() {
        spawn_open(inner, client, session_id);
    } else {
        // A retained closed session must not keep a stale transcript missing
        // the delivered row; the next open rehydrates history.
        inner
            .store
            .write()
            .expect("store lock")
            .warm
            .remove(&session_id);
    }
}

fn publish_inbox_snapshot(inner: &Arc<Inner>, session_id: &str) {
    if is_draft_session(session_id) {
        return;
    }
    let items = inner
        .inbox_tracker
        .lock()
        .expect("inbox tracker lock")
        .visible_items(session_id);
    inner.emit(EngineUpdate::Inbox {
        session_id: session_id.to_string(),
        items,
        error: None,
    });
}

fn spawn_inbox_refresh(inner: &Arc<Inner>, client: ActiveRuntime, session_id: String) {
    if is_draft_session(&session_id) {
        return;
    }
    let generation = inner
        .inbox_tracker
        .lock()
        .expect("inbox tracker lock")
        .begin_refresh(&session_id);
    let inner = inner.clone();
    tokio::spawn(async move {
        match client.list_inbox(&session_id).await {
            Ok(items) => {
                let published = inner
                    .inbox_tracker
                    .lock()
                    .expect("inbox tracker lock")
                    .apply_snapshot(&session_id, generation, &items);
                if let Some(items) = published {
                    inner.emit(EngineUpdate::Inbox {
                        session_id,
                        items,
                        error: None,
                    });
                }
            }
            Err(error) => {
                let (current, items) = {
                    let tracker = inner
                        .inbox_tracker
                        .lock()
                        .expect("inbox tracker lock");
                    (
                        tracker.current_refresh(&session_id, generation),
                        tracker.visible_items(&session_id),
                    )
                };
                if current {
                    inner.emit(EngineUpdate::Inbox {
                        session_id,
                        items,
                        error: Some(error.to_string()),
                    });
                }
            }
        }
    });
}

fn spawn_forms_refresh(inner: &Arc<Inner>, client: ActiveRuntime, session_id: String) {
    let directory = session_directory(inner, &session_id).and_then(|path| path.to_str().map(str::to_owned));
    let draft = is_draft_session(&session_id);
    let inner = inner.clone();
    tokio::spawn(async move {
        let session_forms = if draft {
            Ok(Vec::new())
        } else {
            client.list_forms(&session_id).await
        };
        let location_forms = match directory.as_deref() {
            Some(directory) => client.list_location_forms(directory).await,
            None => Ok(Vec::new()),
        };
        let mut forms = Vec::new();
        let mut error = None;
        match session_forms {
            Ok(rows) => forms = rows,
            Err(failure) => error = Some(failure.to_string()),
        }
        match location_forms {
            Ok(rows) => {
                for form in rows {
                    if !forms.iter().any(|existing| existing.id == form.id) {
                        forms.push(form);
                    }
                }
            }
            Err(failure) => {
                if error.is_none() {
                    error = Some(failure.to_string());
                }
            }
        }
        if error.is_some() && forms.is_empty() {
            let cached = inner
                .forms
                .lock()
                .expect("forms lock")
                .get(&session_id)
                .cloned()
                .unwrap_or_default();
            inner.emit(EngineUpdate::Forms {
                session_id,
                forms: cached,
                error,
            });
            return;
        }
        inner
            .forms
            .lock()
            .expect("forms lock")
            .insert(session_id.clone(), forms.clone());
        inner.emit(EngineUpdate::Forms {
            session_id,
            forms,
            error,
        });
    });
}

fn sass_root(directory: &str) -> Result<String, String> {
    let root = std::fs::canonicalize(directory).map_err(|error| error.to_string())?;
    if !root.is_dir() {
        return Err("Sass workspace is not a directory".into());
    }
    root.to_str()
        .map(str::to_owned)
        .ok_or_else(|| "Sass workspace path is not valid Unicode".into())
}

fn spawn_sass_watch(inner: Arc<Inner>, worker: crate::sass_state::Lease) {
    tokio::spawn(async move {
        let program = crate::sass_compiler::Program::discover();
        let mut seen = None;
        let Some(mut lines) = inner
            .sass_watches
            .lock()
            .expect("sass watches lock")
            .worker_lines(&worker)
        else {
            return;
        };
        let root = PathBuf::from(&worker.root);
        let mut changes =
            match tokio::task::spawn_blocking(move || crate::sass_watch::Changes::start(&root))
                .await
                .map_err(|error| error.to_string())
                .and_then(|result| result)
            {
                Ok(changes) => changes,
                Err(error) => {
                    lines.push(SassLine {
                        time_ms: crate::engine::sass_log_time(),
                        level: crate::SassLogLevel::Error,
                        message: error.clone(),
                    });
                    fail_sass_worker(&inner, &worker, &mut lines, error);
                    return;
                }
            };
        tokio::select! {
            _ = worker.cancel.cancelled() => return,
            _ = tokio::time::sleep(Duration::from_millis(150)) => {},
        }
        loop {
            tokio::select! {
                _ = worker.cancel.cancelled() => break,
                _ = sass_pass(&inner, &worker, &program, &mut seen, &mut lines) => {},
            }
            loop {
                match changes.next(&worker.cancel).await {
                    None => {
                        if !worker.cancel.is_cancelled() {
                            fail_sass_worker(
                                &inner,
                                &worker,
                                &mut lines,
                                "Sass file watcher stopped".into(),
                            );
                        }
                        return;
                    }
                    Some(Ok(())) => break,
                    Some(Err(error)) => {
                        lines.push(SassLine {
                            time_ms: crate::engine::sass_log_time(),
                            level: crate::SassLogLevel::Error,
                            message: error.clone(),
                        });
                        finish_sass_lines(&inner, &worker, &mut lines, Some(error));
                    }
                }
            }
        }
    });
}
async fn sass_pass(
    inner: &Arc<Inner>,
    worker: &crate::sass_state::Lease,
    program: &Result<crate::sass_compiler::Program, String>,
    seen: &mut Option<crate::sass_sources::Inventory>,
    lines: &mut Vec<SassLine>,
) {
    let root = PathBuf::from(&worker.root);
    let scan_root = root.clone();
    let scanned = tokio::task::spawn_blocking(move || crate::sass_sources::scan(&scan_root)).await;
    let inventory = match scanned
        .map_err(|error| error.to_string())
        .and_then(|result| result)
    {
        Ok(inventory) => inventory,
        Err(error) => {
            if !lines
                .last()
                .is_some_and(|line| line.level == crate::SassLogLevel::Error && line.message == error)
            {
                lines.push(SassLine {
                    time_ms: crate::engine::sass_log_time(),
                    level: crate::SassLogLevel::Error,
                    message: error.clone(),
                });
                finish_sass_lines(inner, worker, lines, Some(error));
            }
            *seen = None;
            return;
        }
    };
    if seen.as_ref() == Some(&inventory) {
        return;
    }
    tracing::debug!(root = %worker.root, entries = inventory.entries.len(), "compiling Sass inventory");
    let result = match program {
        Ok(program) => program.compile(&root, &worker.cancel).await,
        Err(error) => Err(error.clone()),
    };
    match result {
        Ok(batch) => {
            let pass_inner = inner.clone();
            let pass_worker = worker.clone();
            let pass_lines = lines.clone();
            match tokio::task::spawn_blocking(move || {
                install_sass_batch(&pass_inner, &pass_worker, batch, pass_lines)
            })
            .await
            {
                Ok(next) => *lines = next,
                Err(error) => {
                    let error = format!("Sass output worker failed: {error}");
                    lines.push(SassLine {
                        time_ms: crate::engine::sass_log_time(),
                        level: crate::SassLogLevel::Error,
                        message: error.clone(),
                    });
                    finish_sass_lines(inner, worker, lines, Some(error));
                }
            }
        }
        Err(error) => {
            lines.push(SassLine {
                time_ms: crate::engine::sass_log_time(),
                level: crate::SassLogLevel::Error,
                message: error.clone(),
            });
            finish_sass_lines(inner, worker, lines, Some(error));
        }
    }
    *seen = Some(inventory);
}
fn install_sass_batch(
    inner: &Arc<Inner>,
    worker: &crate::sass_state::Lease,
    batch: crate::sass_compiler::Batch,
    mut lines: Vec<SassLine>,
) -> Vec<SassLine> {
    let root = PathBuf::from(&worker.root);
    lines.push(SassLine {
        time_ms: crate::engine::sass_log_time(),
        level: crate::SassLogLevel::Info,
        message: format!(
            "{}: compiling {} CSS output{}",
            batch.convention,
            batch.outputs.len(),
            if batch.outputs.len() == 1 { "" } else { "s" }
        ),
    });
    let mut first_error = None;
    for output in batch.outputs {
        if worker.cancel.is_cancelled() {
            break;
        }
        for warning in output.warnings {
            lines.push(SassLine {
                time_ms: crate::engine::sass_log_time(),
                level: crate::SassLogLevel::Warning,
                message: warning,
            });
            crate::sass_state::limit_lines(&mut lines);
        }
        let source = output
            .source
            .strip_prefix(&root)
            .unwrap_or(&output.source)
            .display();
        let result = if let Some(error) = output.error {
            Err(error)
        } else if let Some(css) = output.css {
            let write = worker.write_gate.lock().expect("Sass output gate");
            if !inner
                .sass_watches
                .lock()
                .expect("sass watches lock")
                .live(worker)
            {
                break;
            }
            let result = (|| {
                if let Some(map) = output.source_map {
                    let mut path = output.output.as_os_str().to_owned();
                    path.push(".map");
                    crate::sass_output::write_map(
                        &root,
                        &PathBuf::from(path),
                        &map,
                        &worker.cancel,
                    )?;
                }
                crate::sass_output::write_css(&root, &output.output, &css, &worker.cancel)
            })();
            drop(write);
            result
        } else {
            Err("Sass compiler returned no CSS".into())
        };
        if let Err(error) = &result {
            first_error.get_or_insert_with(|| error.clone());
        }
        lines.push(match result {
            Ok(()) => SassLine {
                time_ms: crate::engine::sass_log_time(),
                level: crate::SassLogLevel::Info,
                message: format!(
                    "{source} → {}",
                    output
                        .output
                        .strip_prefix(&root)
                        .unwrap_or(&output.output)
                        .display()
                ),
            },
            Err(error) => SassLine {
                time_ms: crate::engine::sass_log_time(),
                level: crate::SassLogLevel::Error,
                message: format!("{source}: {error}"),
            },
        });
        crate::sass_state::limit_lines(&mut lines);
    }
    // Prior error logs remain visible, but a successful pass clears status.
    finish_sass_lines(inner, worker, &mut lines, first_error);
    lines
}

fn emit_sass_failure(inner: &Arc<Inner>, session: &str, error: String) {
    let mut watches = inner.sass_watches.lock().expect("sass watches lock");
    for update in watches.fail(session, error) {
        inner.emit(update);
    }
}
fn fail_sass_worker(
    inner: &Arc<Inner>,
    worker: &crate::sass_state::Lease,
    lines: &mut Vec<SassLine>,
    error: String,
) {
    crate::sass_state::limit_lines(lines);
    let mut watches = inner.sass_watches.lock().expect("sass watches lock");
    for update in watches.failed_worker(worker, lines.clone(), error) {
        inner.emit(update);
    }
}
fn finish_sass_lines(
    inner: &Arc<Inner>,
    worker: &crate::sass_state::Lease,
    lines: &mut Vec<SassLine>,
    error: Option<String>,
) {
    crate::sass_state::limit_lines(lines);
    let mut watches = inner.sass_watches.lock().expect("sass watches lock");
    for update in watches.finish(worker, lines.clone(), error) {
        inner.emit(update);
    }
}

fn spawn_catalog(inner: &Arc<Inner>, client: ActiveRuntime, session_id: String) {
    let inner = inner.clone();
    tokio::spawn(async move {
        let Some(directory) = inner
            .read_view(&session_id)
            .map(|view| view.summary().directory)
            .filter(|directory| !directory.is_empty())
        else {
            return;
        };
        let draft = is_draft_session(&session_id);
        let selected_client = client.clone();
        let selected_session = session_id.clone();
        let selected = async move {
            if draft {
                Ok(None)
            } else {
                selected_client.selected_model(&selected_session).await
            }
        };
        let (catalog, selected_model) = tokio::join!(catalog_snapshot(&client, &directory), selected);
        let (models, default_model, selected_model) = match (catalog, selected_model) {
            (Ok((models, default_model)), Ok(selected_model)) => {
                (models, default_model, selected_model)
            }
            (catalog, selected_model) => {
                let error = catalog
                    .err()
                    .or_else(|| selected_model.err())
                    .map(|error| error.to_string());
                inner.emit(EngineUpdate::Catalog {
                    session_id,
                    models: Vec::new(),
                    agents: Vec::new(),
                    default_model: None,
                    error,
                });
                return;
            }
        };
        let agents = client.list_agents(&directory).await.unwrap_or_default();
        let default_model = selected_model.or(default_model).map(|selection| {
            if let Some(catalog) = models.iter().find(|model| {
                model.id == selection.id && model.provider_id == selection.provider_id
            }) {
                let mut catalog = catalog.clone();
                catalog.variant = selection.variant;
                catalog
            } else {
                selection
            }
        });
        inner.emit(EngineUpdate::Catalog {
            session_id,
            models,
            agents,
            default_model,
            error: None,
        });
    });
}

fn spawn_global_catalog(inner: &Arc<Inner>, client: ActiveRuntime, directory: String) {
    let inner = inner.clone();
    tokio::spawn(async move {
        let (catalog, agents) = tokio::join!(
            catalog_snapshot(&client, &directory),
            client.list_agents(&directory)
        );
        match catalog {
            Ok((models, default_model)) => {
                inner.emit(EngineUpdate::Catalog {
                    session_id: String::new(),
                    models,
                    agents: agents.unwrap_or_default(),
                    default_model,
                    error: None,
                });
            }
            Err(error) => {
                let error = Some(error.to_string());
                inner.emit(EngineUpdate::Catalog {
                    session_id: String::new(),
                    models: Vec::new(),
                    agents: Vec::new(),
                    default_model: None,
                    error,
                });
            }
        }
    });
}

/// How many `/api/model` polls one catalog load may make while OpenCode's
/// per-directory provider catalog warms up.
const CATALOG_SETTLE_ATTEMPTS: usize = 10;
const CATALOG_SETTLE_DELAY: Duration = Duration::from_millis(60);

/// Model identity, provider and capabilities, in an order-independent form.
fn catalog_signature(models: &[ModelInfo]) -> Vec<String> {
    let mut signature: Vec<String> = models
        .iter()
        .map(|model| {
            format!(
                "{}::{}::{}::{:?}::{:?}::{:?}",
                model.provider_id,
                model.id,
                model.name,
                model.context_limit,
                model.variant,
                model.variants,
            )
        })
        .collect();
    signature.sort();
    signature
}

/// OpenCode builds each location's provider/model catalog asynchronously: the
/// first `/api/model` for an unseen directory answers `data: []`, then can
/// expose intermediate provider sets (for example only `opencode`/`openai`)
/// before the subscription providers appear. Poll a bounded number of times
/// until two consecutive non-empty snapshots agree, so Vela does not freeze a
/// warm-up snapshot into its only catalog. If the catalog never settles (or is
/// legitimately empty) the latest snapshot is returned after the cap.
async fn settled_models(
    client: &ActiveRuntime,
    directory: &str,
) -> vela_core::runtime::RuntimeResult<Vec<ModelInfo>> {
    let mut previous = None;
    let mut latest = Vec::new();
    for attempt in 0..CATALOG_SETTLE_ATTEMPTS {
        latest = client.list_models(directory).await?;
        if !latest.is_empty() {
            let signature = catalog_signature(&latest);
            if previous.as_ref() == Some(&signature) {
                return Ok(latest);
            }
            previous = Some(signature);
        }
        if attempt + 1 < CATALOG_SETTLE_ATTEMPTS {
            tokio::time::sleep(CATALOG_SETTLE_DELAY).await;
        }
    }
    Ok(latest)
}

/// Read the catalog's default only after the provider list has settled:
/// `/api/model/default` also answers `data: null` while the same warm-up is
/// in flight, and pairing that early answer with the full model list would
/// leave a fresh picker without a selected model.
async fn catalog_snapshot(
    client: &ActiveRuntime,
    directory: &str,
) -> vela_core::runtime::RuntimeResult<(Vec<ModelInfo>, Option<ModelInfo>)> {
    let models = settled_models(client, directory).await?;
    let default_model = client.default_model(directory).await?;
    Ok((models, default_model))
}

fn spawn_file_job(
    inner: &Arc<Inner>,
    session_id: String,
    job: impl FnOnce(std::path::PathBuf) -> EngineUpdate + Send + 'static,
) {
    let root = inner
        .read_view(&session_id)
        .map(|view| view.summary().directory)
        .filter(|directory| !directory.is_empty());
    let Some(root) = root else {
        set_error(inner, "This session has no workspace directory");
        return;
    };
    if let Err(error) = inner.observations.attach(&session_id, &root) {
        set_error(inner, &error);
        return;
    }
    let inner = inner.clone();
    tokio::task::spawn_blocking(move || {
        inner.emit(job(PathBuf::from(root)));
    });
}

fn write_file_update(
    workspace: &mut crate::observation::Workspace,
    request_id: u64,
    rel: String,
    content: String,
    expected: String,
    overwrite: bool,
) -> EngineUpdate {
    let result = workspace.write_file(&rel, &content, &expected, overwrite, request_id);
    let conflict = if matches!(&result, Err(crate::files::FileError::Changed(_))) {
        match crate::files::read_file(workspace.root(), &rel) {
            Ok(content) => Some(ExternalChange {
                content: Some(content),
                ..Default::default()
            }),
            Err(crate::files::FileError::Io(error))
                if error.kind() == std::io::ErrorKind::NotFound =>
            {
                Some(ExternalChange {
                    deleted: true,
                    ..Default::default()
                })
            }
            Err(error) => Some(ExternalChange {
                read_error: Some(error.to_string()),
                ..Default::default()
            }),
        }
    } else {
        None
    };
    EngineUpdate::FileSaved {
        request_id,
        rel,
        conflict,
        error: result.err().map(|error| error.to_string()),
    }
}

fn read_file_update(workspace: &mut crate::observation::Workspace, request_id: u64, rel: String) -> EngineUpdate {
    let result = workspace.read_file(&rel);
    let deleted = workspace.root().is_dir() && matches!(&result, Err(crate::files::FileError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound);
    EngineUpdate::FileContent {
        request_id, rel, deleted,
        content: result.as_ref().ok().cloned(),
        error: if deleted { None } else { result.err().map(|error| error.to_string()) },
    }
}

fn spawn_workspace_job(
    inner: &Arc<Inner>,
    session_id: String,
    job: impl FnOnce(&mut crate::observation::Workspace) -> EngineUpdate + Send + 'static,
) {
    let root = inner
        .read_view(&session_id)
        .map(|view| view.summary().directory)
        .filter(|directory| !directory.is_empty());
    let Some(root) = root else {
        inner.emit(EngineUpdate::Error(
            "This session has no workspace directory".into(),
        ));
        return;
    };
    if let Err(error) = inner.observations.submit(&session_id, &root, job) {
        set_error(inner, &error);
    }
}

fn start_terminal(inner: &Arc<Inner>, id: String, cwd: String, cols: u16, rows: u16) {
    start_terminal_with(inner, id, cwd, cols, rows, None);
}

struct ProcessCommand {
    program: String,
    args: Vec<String>,
    envs: Vec<(String, String)>,
}

fn start_terminal_command(inner: &Arc<Inner>, command: TerminalCommand) {
    start_terminal_with(
        inner,
        command.id,
        command.cwd,
        command.cols,
        command.rows,
        Some(ProcessCommand {
            program: command.program,
            args: command.args,
            envs: command.envs,
        }),
    );
}

fn start_terminal_with(
    inner: &Arc<Inner>,
    id: String,
    cwd: String,
    cols: u16,
    rows: u16,
    command: Option<ProcessCommand>,
) {
    if inner
        .terminals
        .lock()
        .map(|terminals| terminals.contains_key(&id))
        .unwrap_or(true)
    {
        set_error(inner, "terminal already exists or is unavailable");
        return;
    }
    let spawned = match command {
        Some(command) => vela_terminal::pty::spawn_command(
            &cwd,
            &command.program,
            &command.args,
            &command.envs,
            cols,
            rows,
        ),
        None => vela_terminal::pty::spawn(&cwd, cols, rows),
    };
    match spawned {
        Ok(spawned) => {
            let owner = Arc::downgrade(&spawned.session);
            if let Ok(mut terminals) = inner.terminals.lock() {
                if inner.cancel.is_cancelled() {
                    spawned.session.kill();
                    return;
                }
                terminals.insert(id.clone(), spawned.session);
            } else {
                spawned.session.kill();
                set_error(inner, "terminal registry unavailable");
                return;
            }
            let inner = inner.clone();
            tokio::spawn(async move {
                let code = crate::terminal_relay::relay(
                    spawned.output,
                    spawned.exit,
                    inner.cancel.clone(),
                    |bytes| {
                        if let Ok(terminals) = inner.terminals.lock()
                            && terminals.get(&id).is_some_and(|session| {
                                std::sync::Weak::ptr_eq(&Arc::downgrade(session), &owner)
                            })
                        {
                            inner.emit(EngineUpdate::TerminalData {
                                id: id.clone(),
                                data: Arc::new(bytes),
                            });
                        }
                    },
                )
                .await;
                if let Ok(mut terminals) = inner.terminals.lock()
                    && terminals.get(&id).is_some_and(|session| {
                        std::sync::Weak::ptr_eq(&Arc::downgrade(session), &owner)
                    })
                {
                    terminals.remove(&id);
                    inner.emit(EngineUpdate::TerminalExit { id, code });
                }
            });
        }
        Err(error) => {
            set_error(
                inner,
                &format!("Could not start terminal in {cwd}: {error}"),
            );
            inner.emit(EngineUpdate::TerminalExit { id, code: None });
        }
    }
}

fn kill_all_terminals(inner: &Arc<Inner>) {
    if let Ok(mut terminals) = inner.terminals.lock() {
        for (_, session) in terminals.drain() {
            session.kill();
        }
    }
}

/// Truthful disconnected error for command paths that raced the gate. It names
/// the selected harness instead of always claiming OpenCode.
fn not_connected(inner: &Inner) -> String {
    match inner.active_runtime() {
        RuntimeId::OpenCode => "OpenCode is not connected".to_owned(),
        runtime => RuntimeRegistry::unavailable_message(runtime),
    }
}

fn set_error(inner: &Arc<Inner>, message: &str) {
    warn!(%message, "engine error");
    {
        let mut store = inner.store.write().expect("store lock");
        store.last_error = Some(message.to_string());
    }
    inner.emit(EngineUpdate::Error(message.to_string()));
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tool_input_path_tests {
    use super::{prompt_delivery_with_pending_queue, tool_input_file_paths};
    use serde_json::json;

    #[test]
    fn pending_queue_prevents_new_prompts_from_steering_ahead() {
        assert_eq!(
            prompt_delivery_with_pending_queue(None, true, false, false).as_deref(),
            Some("queue")
        );
        assert_eq!(
            prompt_delivery_with_pending_queue(Some("steer".into()), true, false, false)
                .as_deref(),
            Some("queue")
        );
        assert_eq!(
            prompt_delivery_with_pending_queue(Some("steer".into()), true, true, false)
                .as_deref(),
            Some("steer"),
            "an explicit steer during a live turn keeps steering semantics"
        );
        assert_eq!(
            prompt_delivery_with_pending_queue(Some("steer".into()), true, false, true)
                .as_deref(),
            Some("steer"),
            "local recovery Send now retries keep their explicit delivery"
        );
        assert_eq!(
            prompt_delivery_with_pending_queue(None, false, false, false),
            None
        );
        assert_eq!(
            prompt_delivery_with_pending_queue(Some("queue".into()), true, false, false)
                .as_deref(),
            Some("queue")
        );
    }

    #[test]
    fn tool_input_paths_cover_common_keys_nested_arrays_and_http_values() {
        let input = json!({
            "filePath": "src/app.ts",
            "path": "src/app.ts",
            "nested": {
                "file_path": "src/lib.rs",
                "path": "https://example.com/ignored",
            },
            "edits": [
                { "filePath": "/tmp/absolute.ts" },
                { "file_path": "src/other.ts" },
            ],
            "command": "npm test",
        });
        let mut paths = tool_input_file_paths(&input);
        paths.sort();
        assert_eq!(
            paths,
            vec![
                "/tmp/absolute.ts".to_string(),
                "src/app.ts".to_string(),
                "src/lib.rs".to_string(),
                "src/other.ts".to_string(),
            ]
        );
    }

    #[test]
    fn tool_input_paths_keep_first_occurrence_and_ignore_non_objects() {
        let input = json!([
            { "path": "a.ts" },
            { "path": "b.ts" },
            { "path": "a.ts" },
            null,
            "path",
        ]);
        assert_eq!(
            tool_input_file_paths(&input),
            vec!["a.ts".to_string(), "b.ts".to_string()]
        );
        assert!(tool_input_file_paths(&json!(null)).is_empty());
    }
}
