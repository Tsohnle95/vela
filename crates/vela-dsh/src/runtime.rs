//! `vela_core::runtime::Runtime` implementation for DeepSeek Harness.
//!
//! # Shape
//!
//! One [`DshRuntime`] owns exactly one `dsh --profile web` child, one
//! authenticated [`DshConnection`], one [`Mux`] WebSocket, and the task fan-out
//! that turns DSH streams into the raw frames the engine's OpenCode-shaped
//! parser consumes:
//!
//! * the `$events` stream carries ready/status/error emissions and approval
//!   waterfalls; it is per-runtime, never per-session;
//! * one `session/follow` stream per *observed* session carries snapshots and
//!   durable events. Reads such as `session/list` never subscribe; opening a
//!   session (`load_messages`) or prompting one does, and re-opening reuses
//!   the live stream instead of adding another;
//! * [`crate::translate`] projects both onto the engine's IR vocabulary.
//!
//! Every other trait method is a typed unary RPC or an explicit
//! [`RuntimeError::Unsupported`] failure. The message keeps the stable
//! `unsupported:` prefix so logs and user-facing text stay unchanged.

use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::{broadcast, mpsc, watch};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use vela_core::event::PermissionRequest;
use vela_core::runtime::{
    AgentInfo, CommandOption, FormRequest, InboxItem, ModelInfo, OAuthAttempt, OAuthStatus,
    PermissionReply, PromptFile, ProviderIntegration, Runtime, RuntimeCapabilities, RuntimeError,
    RuntimeFuture, RuntimeId, RuntimeResult,
};
use vela_core::session::{SessionSummary, SessionUsage};

use crate::connection::DshConnection;
use crate::error::DshError;
use crate::follow::FollowFrame;
use crate::mux::{EventsStreamItem, Mux, MuxConfig};
use crate::process::{DshProcess, DshProcessConfig};
use crate::translate::{
    Translator, content_text, envelope, messages_from_events, now_millis,
    selected_model_selection, usage_from_events,
};
use crate::types::{
    EventsFrame, FollowSnapshot, ModelCatalog, ModelCatalogModel, ModelSelection,
    RemoteEventOutcome, SessionAddress, SessionCreateRequest, SessionEvent, SessionEventsRequest,
    SessionFollowRequest, SessionListRequest, SessionPromptRequest, SessionSelectModelRequest,
    SessionSummary as SessionWireSummary, SubagentMode,
};

/// Canonical prefix of an unsupported-operation [`RuntimeError`].
pub const UNSUPPORTED_PREFIX: &str = "unsupported:";

/// Build the one error shape used for every operation this runtime does not
/// implement.
pub fn unsupported(method: &str) -> RuntimeError {
    RuntimeError::unsupported(format!(
        "{UNSUPPORTED_PREFIX} {method} is not available on the DeepSeek Harness runtime"
    ))
}

/// True when `error` was produced by [`unsupported`].
pub fn is_unsupported(error: &RuntimeError) -> bool {
    error.is_unsupported()
}

fn unsupported_result<T>(method: &str) -> RuntimeResult<T> {
    Err(unsupported(method))
}

impl From<DshError> for RuntimeError {
    fn from(error: DshError) -> Self {
        let conflict = matches!(&error, DshError::Conflict { .. });
        let message = error.to_string();
        if conflict {
            Self::conflict(message)
        } else {
            Self::new(message)
        }
    }
}

const HISTORY_PAGE_MESSAGES: u64 = 200;
const HISTORY_MAX_PAGES: usize = 50;
/// How long `load_messages` waits for a fresh follow's opening snapshot before
/// falling back to a paged `session/events` read.
const FOLLOW_SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(10);

/// DeepSeek Harness runtime adapter.
pub struct DshRuntime {
    inner: Arc<Inner>,
}

struct Inner {
    connection: DshConnection,
    mux: Mux,
    process: StdMutex<Option<DshProcess>>,
    cancel: CancellationToken,
    events: broadcast::Sender<Value>,
    /// Frames emitted before the engine subscribed to [`DshRuntime::event_stream`].
    early: StdMutex<Vec<Value>>,
    follows: StdMutex<Follows>,
    approvals: StdMutex<Approvals>,
    pump: StdMutex<Option<JoinHandle<()>>>,
}

/// Session addressing and subscription state.
///
/// `addresses` is metadata learned from reads (`session/list`, `session/get`
/// and `api-session/added`); it never opens a stream. `observed` holds the one
/// live follow per session the engine actually looked at, so the cost scales
/// with visible panels rather than with session history.
#[derive(Default)]
struct Follows {
    addresses: HashMap<String, SessionAddress>,
    observed: HashMap<String, Arc<ObservedFollow>>,
}

/// One live `session/follow` stream.
struct ObservedFollow {
    /// Per-session cancellation; explicit closes and runtime teardown cancel it.
    cancel: CancellationToken,
    opening: Arc<Opening>,
    /// The stream task, kept so teardown can wait for its stream to be dropped
    /// (and the host cancel to be queued) before closing the mux.
    task: StdMutex<Option<JoinHandle<()>>>,
}

impl Default for ObservedFollow {
    fn default() -> Self {
        Self {
            cancel: CancellationToken::new(),
            opening: Arc::new(Opening::default()),
            task: StdMutex::new(None),
        }
    }
}

/// The follow stream's opening snapshot, published once for hydrating readers.
///
/// Reconnect snapshots are still translated (the translator deduplicates by
/// sequence), but the slot keeps the first snapshot: hydration after a re-open
/// re-reads `session/events` rather than replaying an older snapshot.
struct Opening {
    /// A watch channel rather than a `Notify`: every waiter observes every
    /// publish/close, with no lost-wakeup window between checking and sleeping.
    state: watch::Sender<OpeningState>,
}

#[derive(Clone, Default)]
struct OpeningState {
    snapshot: Option<FollowSnapshot>,
    closed: bool,
}

impl Default for Opening {
    fn default() -> Self {
        Self {
            state: watch::channel(OpeningState::default()).0,
        }
    }
}

impl Opening {
    fn publish(&self, snapshot: FollowSnapshot) {
        self.state.send_modify(|state| {
            if state.snapshot.is_none() {
                state.snapshot = Some(snapshot);
            }
        });
    }

    fn close(&self) {
        self.state.send_modify(|state| state.closed = true);
    }

    /// Wait for the opening snapshot. `None` means the stream ended first.
    async fn snapshot(&self) -> Option<FollowSnapshot> {
        let mut state = self.state.subscribe();
        loop {
            {
                let current = state.borrow_and_update();
                if let Some(snapshot) = current.snapshot.clone() {
                    return Some(snapshot);
                }
                if current.closed {
                    return None;
                }
            }
            if state.changed().await.is_err() {
                return None;
            }
        }
    }
}

/// Result of [`Inner::ensure_follow`].
struct FollowHandle {
    follow: Arc<ObservedFollow>,
    /// `true` when this call created the stream, so its opening snapshot is a
    /// valid hydration backfill cut. Re-opens reuse the stream and re-read
    /// history through `session/events`.
    opened: bool,
}

#[derive(Default)]
struct Approvals {
    client_id: Option<String>,
    pending: Vec<PermissionRequest>,
}

impl Drop for DshRuntime {
    fn drop(&mut self) {
        // Stops every stream task; `DshProcess`'s own drop reaps the child.
        self.inner.cancel.cancel();
    }
}

impl DshRuntime {
    /// Spawn `dsh --profile web --no-open --port 0` against the user's default
    /// DSH profile (the shared `~/.dsh` root), authenticate, and open the mux.
    pub async fn connect() -> Result<Self, RuntimeError> {
        Self::connect_with(DshProcessConfig::default()).await
    }

    /// Spawn a configured child. Readiness failures keep the child's bounded
    /// stderr tail in the message (`DshError::EarlyExit`).
    pub async fn connect_with(config: DshProcessConfig) -> Result<Self, RuntimeError> {
        let process = DshProcess::spawn(config).await.map_err(|error| {
            RuntimeError::new(format!("DeepSeek Harness did not become ready: {error}"))
        })?;
        let connection = DshConnection::from_endpoint(process.endpoint())
            .map_err(|error| RuntimeError::new(format!("DeepSeek Harness endpoint failed: {error}")))?;
        let runtime = Self::attach(connection).await?;
        *runtime
            .inner
            .process
            .lock()
            .expect("dsh process slot") = Some(process);
        Ok(runtime)
    }

    /// Attach to an already-reachable DSH endpoint. This is the test seam used
    /// by the in-process fake server; production uses [`Self::connect`].
    pub async fn attach(connection: DshConnection) -> Result<Self, RuntimeError> {
        connection.ensure_authenticated().await.map_err(|error| {
            RuntimeError::new(format!("DeepSeek Harness authentication failed: {error}"))
        })?;
        let mux = Mux::connect(connection.clone(), MuxConfig::default());
        let (events, _) = broadcast::channel(4096);
        let inner = Arc::new(Inner {
            connection,
            mux,
            process: StdMutex::new(None),
            cancel: CancellationToken::new(),
            events,
            early: StdMutex::new(Vec::new()),
            follows: StdMutex::new(Follows::default()),
            approvals: StdMutex::new(Approvals::default()),
            pump: StdMutex::new(None),
        });
        let pump = tokio::spawn(pump(inner.clone()));
        *inner.pump.lock().expect("pump slot") = Some(pump);
        Ok(Self { inner })
    }

    /// Stop following one session. The next `load_messages`/`prompt` for it
    /// starts a fresh stream.
    ///
    /// The runtime-neutral [`Runtime`] trait has no close hook yet, so the
    /// engine cannot call this through the seam; runtime teardown cancels every
    /// stream. Exposed on the concrete adapter for the eventual close path and
    /// for tests.
    pub fn close_session(&self, session_id: &str) {
        self.inner.release_follow(session_id);
    }

    /// Clean teardown: stop stream tasks (cancelling every follow), close the
    /// mux, then `SIGTERM` the child and wait for it. Idempotent.
    pub async fn shutdown(&self) -> Result<(), RuntimeError> {
        self.inner.cancel.cancel();
        // Cancel per-session follows and let each task drop its host stream
        // before the mux shuts down, so the host observes an explicit cancel
        // rather than only a dead socket.
        let tasks = self.inner.cancel_follows();
        for task in tasks {
            let _ = tokio::time::timeout(Duration::from_secs(1), task).await;
        }
        self.inner.mux.shutdown().await;
        if let Some(task) = self.inner.pump.lock().expect("pump slot").take() {
            task.abort();
        }
        let process = self
            .inner
            .process
            .lock()
            .expect("dsh process slot")
            .take();
        if let Some(mut process) = process {
            process
                .shutdown()
                .await
                .map_err(|error| RuntimeError::new(format!("DeepSeek Harness shutdown failed: {error}")))?;
        }
        Ok(())
    }

    /// Child's bounded stderr tail, useful for diagnostics before shutdown.
    pub fn stderr_tail(&self) -> String {
        self.inner
            .process
            .lock()
            .expect("dsh process slot")
            .as_ref()
            .map(DshProcess::stderr_tail)
            .unwrap_or_default()
    }

    /// Child pid, when this runtime spawned one (tests and diagnostics).
    pub fn pid(&self) -> Option<u32> {
        self.inner
            .process
            .lock()
            .expect("dsh process slot")
            .as_ref()
            .and_then(DshProcess::pid)
    }

    async fn history(&self, session_id: &str) -> RuntimeResult<Vec<SessionEvent>> {
        let address = self.inner.address_for(session_id);
        let mut collected: Vec<SessionEvent> = Vec::new();
        let mut before: Option<i64> = None;
        for _ in 0..HISTORY_MAX_PAGES {
            let request = SessionEventsRequest {
                address: address.clone(),
                through_seq: None,
                before_seq: before,
                max_messages: Some(HISTORY_PAGE_MESSAGES),
                turn_window: None,
            };
            let page = self
                .inner
                .connection
                .session_events(&request)
                .await
                .map_err(RuntimeError::from)?;
            let mut page_events: Vec<SessionEvent> = page
                .records
                .into_iter()
                .filter_map(|record| record.event)
                .collect();
            let first = page_events.iter().map(|event| event.seq).min();
            page_events.append(&mut collected);
            collected = page_events;
            if !page.has_more {
                break;
            }
            match first {
                Some(seq) if before != Some(seq) => before = Some(seq),
                _ => break,
            }
        }
        Ok(collected)
    }
}

impl Inner {
    fn emit(&self, value: Value) {
        if self.events.receiver_count() == 0 {
            let mut early = self.early.lock().expect("early event buffer");
            if early.len() >= 256 {
                early.remove(0);
            }
            early.push(value);
        } else {
            let _ = self.events.send(value);
        }
    }

    fn address_for(&self, session_id: &str) -> SessionAddress {
        self.follows
            .lock()
            .expect("follow registry")
            .addresses
            .get(session_id)
            .cloned()
            .unwrap_or_else(|| SessionAddress::session(session_id))
    }

    /// Record an address learned from a read. This is bookkeeping only; it
    /// never opens a follow stream.
    fn remember_address(&self, address: SessionAddress) {
        let session_id = address_id(&address).to_string();
        self.follows
            .lock()
            .expect("follow registry")
            .addresses
            .insert(session_id, address);
    }

    /// Subscribe to one session's durable stream, or reuse the live one.
    ///
    /// `None` means the runtime is already shutting down. The caller decides
    /// whether to wait for the opening snapshot; a session that is already
    /// observed returns `opened: false` and no second stream is opened.
    fn ensure_follow(self: &Arc<Self>, address: SessionAddress) -> Option<FollowHandle> {
        if self.cancel.is_cancelled() {
            return None;
        }
        let session_id = address_id(&address).to_string();
        let follow = {
            let mut follows = self.follows.lock().expect("follow registry");
            if let Some(existing) = follows.observed.get(&session_id) {
                return Some(FollowHandle {
                    follow: existing.clone(),
                    opened: false,
                });
            }
            let follow = Arc::new(ObservedFollow::default());
            follows.addresses.insert(session_id.clone(), address.clone());
            follows.observed.insert(session_id.clone(), follow.clone());
            follow
        };
        let inner = self.clone();
        let task_follow = follow.clone();
        let task_session = session_id.clone();
        let task = tokio::spawn(async move {
            follow_loop(
                inner.clone(),
                task_session.clone(),
                address,
                task_follow.clone(),
            )
            .await;
            task_follow.opening.close();
            let mut follows = inner.follows.lock().expect("follow registry");
            // Only remove our own entry: a close followed by a re-open may
            // already have installed a replacement stream.
            if follows
                .observed
                .get(&task_session)
                .is_some_and(|current| Arc::ptr_eq(current, &task_follow))
            {
                follows.observed.remove(&task_session);
            }
        });
        *follow.task.lock().expect("follow task") = Some(task);
        Some(FollowHandle {
            follow,
            opened: true,
        })
    }

    /// Stop observing one session. Cancels its stream immediately; the session
    /// address is kept so a subagent re-open still follows the right address.
    fn release_follow(&self, session_id: &str) {
        let follow = self
            .follows
            .lock()
            .expect("follow registry")
            .observed
            .remove(session_id);
        if let Some(follow) = follow {
            follow.opening.close();
            follow.cancel.cancel();
            if let Some(task) = follow.task.lock().expect("follow task").take() {
                task.abort();
            }
        }
    }

    /// Cancel every follow stream and hand back their tasks so teardown can
    /// wait for them to drop their host streams before the mux closes.
    fn cancel_follows(&self) -> Vec<JoinHandle<()>> {
        let mut follows = self.follows.lock().expect("follow registry");
        follows.addresses.clear();
        let observed = follows
            .observed
            .drain()
            .map(|(_, follow)| follow)
            .collect::<Vec<_>>();
        drop(follows);
        let mut tasks = Vec::with_capacity(observed.len());
        for follow in observed {
            follow.opening.close();
            follow.cancel.cancel();
            if let Some(task) = follow.task.lock().expect("follow task").take() {
                tasks.push(task);
            }
        }
        tasks
    }
}

fn address_id(address: &SessionAddress) -> &str {
    match address {
        SessionAddress::Session { session_id } => session_id,
        SessionAddress::Subagent {
            child_session_id, ..
        } => child_session_id,
    }
}

fn address_for_summary(summary: &SessionWireSummary) -> Option<SessionAddress> {
    if summary.origin.as_deref() == Some("subagent") {
        let parent = summary.parent_session_id.clone()?;
        Some(SessionAddress::Subagent {
            parent_session_id: parent,
            child_session_id: summary.session_id.clone(),
            mode: SubagentMode::Unknown,
        })
    } else {
        Some(SessionAddress::session(summary.session_id.clone()))
    }
}

fn summary_from_wire(summary: SessionWireSummary) -> SessionSummary {
    let title = summary
        .projections
        .as_ref()
        .and_then(|projections| projections.pointer("/values/title"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    SessionSummary {
        id: summary.session_id,
        title,
        directory: summary.cwd.unwrap_or_default(),
        updated_at: summary.updated_at,
        parent_id: summary.parent_session_id,
        agent: None,
        runtime: RuntimeId::DeepSeek,
    }
}

async fn follow_loop(
    inner: Arc<Inner>,
    session_id: String,
    address: SessionAddress,
    follow: Arc<ObservedFollow>,
) {
    let mut request =
        SessionFollowRequest::for_session(session_id.clone()).with_assistant_stream(true);
    request.address = address;
    let mut stream = match inner.mux.follow_with(request) {
        Ok(stream) => stream,
        Err(_) => return,
    };
    let mut translator = Translator::new(session_id);
    loop {
        let frame = tokio::select! {
            _ = inner.cancel.cancelled() => break,
            _ = follow.cancel.cancelled() => break,
            frame = stream.recv() => frame,
        };
        let Some(frame) = frame else {
            break;
        };
        match frame {
            FollowFrame::Snapshot(snapshot) => {
                // Publish the backfill before translating it: a hydration
                // waiting on this stream sees exactly the state the live
                // translator starts from, and later frames continue from it.
                follow.opening.publish(snapshot.clone());
                for value in translator.snapshot(&snapshot) {
                    inner.emit(value);
                }
            }
            FollowFrame::Event(event) => {
                for value in translator.event(&event) {
                    inner.emit(value);
                }
            }
            FollowFrame::AssistantStream(frame) => {
                for value in translator.assistant_stream(&frame) {
                    inner.emit(value);
                }
            }
            FollowFrame::Disconnected { .. } => translator.disconnected(),
            FollowFrame::Reconnected | FollowFrame::Unknown(_) => {}
            // A host error is terminal for this address; reopening would spin.
            FollowFrame::Error(_) | FollowFrame::End => break,
        }
    }
    // Send the host cancel now rather than relying on the stream's drop so the
    // cancel queues before a concurrent mux shutdown.
    stream.cancel();
}

async fn pump(inner: Arc<Inner>) {
    inner.emit(envelope("server.connected", now_millis(), json!({})));
    let mut backoff = Duration::from_millis(100);
    loop {
        if inner.cancel.is_cancelled() {
            return;
        }
        let mut events = match inner.mux.events() {
            Ok(events) => events,
            Err(_) => {
                if sleep_or_cancel(&inner.cancel, backoff).await {
                    return;
                }
                backoff = (backoff * 2).min(Duration::from_secs(5));
                continue;
            }
        };
        backoff = Duration::from_millis(100);
        loop {
            let item = tokio::select! {
                _ = inner.cancel.cancelled() => return,
                item = events.recv() => item,
            };
            let Some(item) = item else {
                break;
            };
            match item {
                EventsStreamItem::Frame(EventsFrame::Ready { client_id, .. }) => {
                    inner.approvals.lock().expect("approval state").client_id =
                        Some(client_id);
                }
                EventsStreamItem::Frame(EventsFrame::Waterfall {
                    event,
                    event_id,
                    agent_id,
                    request,
                }) => {
                    if event == "approval/request" {
                        forward_approval(&inner, event_id, agent_id, request);
                    } else if event == "user-questions/request" {
                        // Forms are not implemented, so fail this waterfall
                        // closed instead of leaving the asking tool blocked.
                        let client = inner
                            .approvals
                            .lock()
                            .expect("approval state")
                            .client_id
                            .clone();
                        if let Some(client_id) = client {
                            let _ = inner
                                .connection
                                .answer_event_parts(
                                    client_id,
                                    event_id,
                                    RemoteEventOutcome::rejected(
                                        "unsupported",
                                        "Vela's DeepSeek Harness adapter does not support forms",
                                    ),
                                )
                                .await;
                        }
                    }
                }
                EventsStreamItem::Frame(EventsFrame::Emit { event, args }) => {
                    forward_emit(&inner, &event, &args);
                }
                EventsStreamItem::Frame(_) => {}
                EventsStreamItem::Reconnected => {
                    inner.emit(envelope("server.connected", now_millis(), json!({})));
                }
                EventsStreamItem::Disconnected { .. } => {}
                EventsStreamItem::Error(_) | EventsStreamItem::End => break,
            }
        }
        if sleep_or_cancel(&inner.cancel, backoff).await {
            return;
        }
    }
}

async fn sleep_or_cancel(cancel: &CancellationToken, duration: Duration) -> bool {
    tokio::select! {
        _ = cancel.cancelled() => true,
        _ = tokio::time::sleep(duration) => false,
    }
}

fn forward_approval(inner: &Arc<Inner>, event_id: String, agent_id: String, request: Value) {
    let action = request
        .get("toolName")
        .and_then(Value::as_str)
        .unwrap_or("approval")
        .to_string();
    let message = request
        .get("reason")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| {
            request
                .pointer("/displayReason/en")
                .and_then(Value::as_str)
                .map(str::to_string)
        });
    let resources = request
        .get("callId")
        .and_then(Value::as_str)
        .map(|call_id| vec![call_id.to_string()])
        .unwrap_or_default();
    let permission = PermissionRequest {
        id: event_id.clone(),
        session_id: agent_id.clone(),
        action,
        resources,
        message,
    };
    {
        let mut approvals = inner.approvals.lock().expect("approval state");
        approvals.pending.retain(|item| item.id != event_id);
        approvals.pending.push(permission.clone());
    }
    inner.emit(envelope(
        "permission.asked",
        now_millis(),
        json!({ "sessionID": agent_id, "request": permission }),
    ));
}

fn forward_emit(inner: &Arc<Inner>, event: &str, args: &Value) {
    let at = now_millis();
    match event {
        "api-session/status" => {
            let Some(session_id) = args.get(0).and_then(Value::as_str) else {
                return;
            };
            let running = args.get(1).and_then(Value::as_bool).unwrap_or(false);
            inner.emit(envelope(
                "session.status",
                at,
                json!({
                    "sessionID": session_id,
                    "status": { "type": if running { "busy" } else { "idle" } },
                }),
            ));
        }
        "api-session/error" => {
            let Some(session_id) = args.get(0).and_then(Value::as_str) else {
                return;
            };
            let message = args.get(1).and_then(Value::as_str).unwrap_or("Agent error");
            inner.emit(envelope(
                "session.error",
                at,
                json!({ "sessionID": session_id, "error": { "message": message } }),
            ));
        }
        "api-session/added" => {
            let Some(summary) = args.get(0) else {
                return;
            };
            let wire: SessionWireSummary = match serde_json::from_value(summary.clone()) {
                Ok(wire) => wire,
                Err(_) => return,
            };
            // A host announcement is a read: remember how to address the
            // session (notably its subagent parent), but do not subscribe to
            // it. Session creation must stay O(1), not O(history).
            if let Some(address) = address_for_summary(&wire) {
                inner.remember_address(address);
            }
        }
        // `api-session/removed` only means the Host dropped its live registry
        // entry; the persisted Session still exists, so it is not a delete.
        _ => {}
    }
}

fn model_info(
    provider_id: &str,
    model: &ModelCatalogModel,
    selection: Option<&ModelSelection>,
) -> ModelInfo {
    let variants = model
        .reasoning
        .as_ref()
        .map(|reasoning| {
            reasoning
                .efforts
                .iter()
                .map(|effort| effort.id.clone())
                .collect()
        })
        .unwrap_or_default();
    let variant = selection
        .and_then(|selection| selection.reasoning_effort.clone())
        .or_else(|| {
            model
                .reasoning
                .as_ref()
                .and_then(|reasoning| reasoning.default_effort.clone())
        });
    ModelInfo {
        id: model.id.clone(),
        provider_id: provider_id.to_string(),
        name: model.name.clone(),
        context_limit: None,
        variant,
        variants,
    }
}

fn find_model(catalog: &ModelCatalog, selection: &ModelSelection) -> Option<ModelInfo> {
    catalog.groups.iter().find_map(|group| {
        if group.id != selection.provider {
            return None;
        }
        group
            .models
            .iter()
            .find(|model| model.id == selection.model)
            .map(|model| model_info(&group.id, model, Some(selection)))
    })
}

fn models_from_catalog(catalog: &ModelCatalog) -> Vec<ModelInfo> {
    catalog
        .groups
        .iter()
        .flat_map(|group| {
            group
                .models
                .iter()
                .map(|model| model_info(&group.id, model, None))
        })
        .collect()
}

fn session_state_inbox(state: crate::types::SessionState, session_id: &str) -> Vec<InboxItem> {
    state
        .queue
        .unwrap_or_default()
        .into_iter()
        .filter_map(|item| {
            let text = content_text(Some(&item.content));
            if vela_core::runtime::is_subagent_background_result(&text) {
                return None;
            }
            let attachments = item
                .content
                .as_array()
                .map(|blocks| {
                    blocks
                        .iter()
                        .filter(|block| block.get("type").and_then(Value::as_str) != Some("text"))
                        .count()
                })
                .unwrap_or(0);
            Some(InboxItem {
                id: item.id,
                session_id: session_id.to_string(),
                text,
                delivery: item.placement,
                kind: "queued".to_string(),
                attachment_count: attachments,
            })
        })
        .collect()
}

impl Runtime for DshRuntime {
    fn id(&self) -> RuntimeId {
        RuntimeId::DeepSeek
    }

    fn capabilities(&self, _tui: bool) -> RuntimeCapabilities {
        RuntimeCapabilities {
            // Session prompt content supports text only in this slice; file
            // receipts would need the Host upload endpoint.
            attachments: false,
            // No command/skill/file-search endpoints are wrapped yet.
            commands: false,
            models: true,
            // DSH exposes no agent/preset roster through the wrapped API.
            agents: false,
            permissions: true,
            provider_credentials: false,
            session_fork: false,
            session_resume: true,
            steering: false,
            inbox_steer: false,
            inbox_cancel: false,
            tui: false,
        }
    }

    fn event_stream(&self, cancel: CancellationToken) -> mpsc::Receiver<Value> {
        let (tx, rx) = mpsc::channel(2048);
        let mut subscription = self.inner.events.subscribe();
        let early = {
            let mut early = self.inner.early.lock().expect("early event buffer");
            std::mem::take(&mut *early)
        };
        let inner_cancel = self.inner.cancel.clone();
        tokio::spawn(async move {
            for value in early {
                if tx.send(value).await.is_err() {
                    return;
                }
            }
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    _ = inner_cancel.cancelled() => break,
                    item = subscription.recv() => match item {
                        Ok(value) => {
                            if tx.send(value).await.is_err() {
                                break;
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        });
        rx
    }

    fn list_sessions<'a>(
        &'a self,
        directory: Option<&'a str>,
    ) -> RuntimeFuture<'a, RuntimeResult<Vec<SessionSummary>>> {
        Box::pin(async move {
            let value = self
                .inner
                .connection
                .session_list_with(&SessionListRequest::default())
                .await
                .map_err(RuntimeError::from)?;
            let mut items = value.items;
            if let Some(directory) = directory.filter(|directory| !directory.is_empty()) {
                // DSH's `session/list` is profile-wide; Vela scopes the list to
                // the active workspace.
                items.retain(|item| item.cwd.as_deref() == Some(directory));
            }
            let mut sessions = Vec::with_capacity(items.len());
            for item in items {
                // Listing is a read: remember addresses only. Subscribing here
                // used to open one follow stream per session ever created.
                if let Some(address) = address_for_summary(&item) {
                    self.inner.remember_address(address);
                }
                sessions.push(summary_from_wire(item));
            }
            Ok(sessions)
        })
    }

    fn get_session<'a>(
        &'a self,
        session_id: &'a str,
    ) -> RuntimeFuture<'a, RuntimeResult<SessionSummary>> {
        Box::pin(async move {
            let value = self
                .inner
                .connection
                .session_list_with(&SessionListRequest::default())
                .await
                .map_err(RuntimeError::from)?;
            let found = value
                .items
                .into_iter()
                .find(|item| item.session_id == session_id);
            match found {
                Some(item) => {
                    if let Some(address) = address_for_summary(&item) {
                        self.inner.remember_address(address);
                    }
                    Ok(summary_from_wire(item))
                }
                None => Err(RuntimeError::new(format!(
                    "DeepSeek Harness session {session_id} was not found"
                ))),
            }
        })
    }

    fn create_session<'a>(
        &'a self,
        directory: &'a str,
    ) -> RuntimeFuture<'a, RuntimeResult<SessionSummary>> {
        Box::pin(async move {
            let created = self
                .inner
                .connection
                .session_create(&SessionCreateRequest {
                    cwd: Some(directory.to_string()),
                    ..SessionCreateRequest::default()
                })
                .await
                .map_err(RuntimeError::from)?;
            // Creation is not observation: the engine opens the session (and
            // thereby subscribes) only when it actually shows or drives it.
            self.inner
                .remember_address(SessionAddress::session(created.session_id.clone()));
            Ok(SessionSummary {
                id: created.session_id,
                title: String::new(),
                directory: directory.to_string(),
                updated_at: now_millis(),
                parent_id: None,
                agent: created.agent_preset,
                runtime: RuntimeId::DeepSeek,
            })
        })
    }

    fn delete_session<'a>(&'a self, _session_id: &'a str) -> RuntimeFuture<'a, RuntimeResult<()>> {
        Box::pin(async move { unsupported_result("delete_session") })
    }

    fn load_messages<'a>(&'a self, session_id: &'a str) -> RuntimeFuture<'a, RuntimeResult<Value>> {
        Box::pin(async move {
            // Opening a session is what opens its follow stream. A fresh
            // stream's opening snapshot is the backfill cut: it covers every
            // durable event up to the live cursor, so an event emitted between
            // the history read and the first live frame cannot be lost.
            let address = self.inner.address_for(session_id);
            let follow = self.inner.ensure_follow(address);
            let backfill = match follow {
                Some(handle) if handle.opened => {
                    tokio::time::timeout(FOLLOW_SNAPSHOT_TIMEOUT, handle.follow.opening.snapshot())
                        .await
                        .ok()
                        .flatten()
                }
                // Already observing: the stream's original snapshot may predate
                // events this process has delivered, so re-read history.
                _ => None,
            };
            let events = match backfill {
                // `hasMore` means the snapshot is a recent window only; keep
                // the paged read so hydration still covers the full history.
                Some(snapshot) if !snapshot.has_more => snapshot
                    .records
                    .into_iter()
                    .filter_map(|record| record.event)
                    .collect::<Vec<_>>(),
                _ => self.history(session_id).await?,
            };
            Ok(messages_from_events(session_id, &events))
        })
    }

    fn prompt<'a>(
        &'a self,
        session_id: &'a str,
        text: &'a str,
        files: &'a [PromptFile],
        delivery: Option<&'a str>,
    ) -> RuntimeFuture<'a, RuntimeResult<Value>> {
        Box::pin(async move {
            if !files.is_empty() {
                return unsupported_result("prompt with attachments");
            }
            if delivery.is_some_and(|delivery| delivery != "queue") {
                return unsupported_result("prompt steering");
            }
            let accepted = self
                .inner
                .connection
                .session_prompt(&SessionPromptRequest {
                    request_id: uuid::Uuid::new_v4().to_string(),
                    session_id: session_id.to_string(),
                    mode: crate::types::PromptMode::Queue,
                    content: vec![crate::types::PromptContent::text(text)],
                    client_time_zone: None,
                })
                .await
                .map_err(RuntimeError::from)?;
            // Prompting is an explicit observe path: the turn's live frames
            // must be followed even if hydration happened elsewhere. An
            // already-observed session reuses its stream.
            let _ = self
                .inner
                .ensure_follow(SessionAddress::session(session_id));
            Ok(json!({ "accepted": accepted.accepted }))
        })
    }

    fn interrupt<'a>(&'a self, session_id: &'a str) -> RuntimeFuture<'a, RuntimeResult<()>> {
        Box::pin(async move {
            self.inner
                .connection
                .session_cancel(session_id.to_string())
                .await
                .map_err(RuntimeError::from)?;
            Ok(())
        })
    }

    fn compact<'a>(&'a self, _session_id: &'a str) -> RuntimeFuture<'a, RuntimeResult<()>> {
        Box::pin(async move { unsupported_result("compact") })
    }

    fn run_command<'a>(
        &'a self,
        _session_id: &'a str,
        _name: &'a str,
        _text: &'a str,
    ) -> RuntimeFuture<'a, RuntimeResult<()>> {
        Box::pin(async move { unsupported_result("run_command") })
    }

    fn list_skills<'a>(&'a self, _directory: &'a str) -> RuntimeFuture<'a, RuntimeResult<Value>> {
        Box::pin(async move { unsupported_result("list_skills") })
    }

    fn activate_skill<'a>(
        &'a self,
        _session_id: &'a str,
        _skill_id: &'a str,
    ) -> RuntimeFuture<'a, RuntimeResult<()>> {
        Box::pin(async move { unsupported_result("activate_skill") })
    }

    fn command_catalog<'a>(
        &'a self,
        _directory: &'a str,
    ) -> RuntimeFuture<'a, RuntimeResult<Vec<CommandOption>>> {
        Box::pin(async move { unsupported_result("command_catalog") })
    }

    fn find_files<'a>(
        &'a self,
        _directory: &'a str,
        _query: &'a str,
    ) -> RuntimeFuture<'a, RuntimeResult<Vec<String>>> {
        Box::pin(async move { unsupported_result("find_files") })
    }

    fn list_inbox<'a>(
        &'a self,
        session_id: &'a str,
    ) -> RuntimeFuture<'a, RuntimeResult<Vec<InboxItem>>> {
        Box::pin(async move {
            let state = self
                .inner
                .connection
                .session_state(session_id.to_string())
                .await
                .map_err(RuntimeError::from)?;
            Ok(session_state_inbox(state, session_id))
        })
    }

    fn cancel_inbox<'a>(
        &'a self,
        _session_id: &'a str,
        _inbox_id: &'a str,
    ) -> RuntimeFuture<'a, RuntimeResult<()>> {
        Box::pin(async move { unsupported_result("cancel_inbox") })
    }

    fn steer_inbox<'a>(
        &'a self,
        _session_id: &'a str,
        _inbox_id: &'a str,
    ) -> RuntimeFuture<'a, RuntimeResult<()>> {
        Box::pin(async move { unsupported_result("steer_inbox") })
    }

    fn list_permissions<'a>(
        &'a self,
        _directory: Option<&'a str>,
    ) -> RuntimeFuture<'a, RuntimeResult<Vec<PermissionRequest>>> {
        Box::pin(async move {
            Ok(self
                .inner
                .approvals
                .lock()
                .expect("approval state")
                .pending
                .clone())
        })
    }

    fn reply_permission<'a>(
        &'a self,
        session_id: &'a str,
        request_id: &'a str,
        reply: PermissionReply,
    ) -> RuntimeFuture<'a, RuntimeResult<()>> {
        Box::pin(async move {
            let (client_id, known) = {
                let approvals = self.inner.approvals.lock().expect("approval state");
                (
                    approvals.client_id.clone(),
                    approvals.pending.iter().any(|item| item.id == request_id),
                )
            };
            if !known {
                return Err(RuntimeError::new(format!(
                    "DeepSeek Harness approval {request_id} is no longer pending"
                )));
            }
            let client_id = client_id.ok_or_else(|| {
                RuntimeError::new("the DeepSeek Harness approval channel is not ready")
            })?;
            // DSH's approval vocabulary is closed and one-shot: `always` has no
            // wire equivalent, so an "always" answer is a single grant here.
            let outcome = match reply {
                PermissionReply::Allow | PermissionReply::AllowAlways => "allowed-once",
                PermissionReply::Deny => "rejected",
            };
            self.inner
                .connection
                .answer_event_parts(
                    client_id,
                    request_id.to_string(),
                    RemoteEventOutcome::result(Value::String(outcome.to_string())),
                )
                .await
                .map_err(RuntimeError::from)?;
            self.inner
                .approvals
                .lock()
                .expect("approval state")
                .pending
                .retain(|item| item.id != request_id);
            self.inner.emit(envelope(
                "permission.replied",
                now_millis(),
                json!({
                    "sessionID": session_id,
                    "requestID": request_id,
                    "reply": reply.decision(),
                }),
            ));
            Ok(())
        })
    }

    fn list_models<'a>(
        &'a self,
        _directory: &'a str,
    ) -> RuntimeFuture<'a, RuntimeResult<Vec<ModelInfo>>> {
        Box::pin(async move {
            let catalog = self
                .inner
                .connection
                .session_model_catalog()
                .await
                .map_err(RuntimeError::from)?;
            Ok(models_from_catalog(&catalog))
        })
    }

    fn default_model<'a>(
        &'a self,
        _directory: &'a str,
    ) -> RuntimeFuture<'a, RuntimeResult<Option<ModelInfo>>> {
        Box::pin(async move {
            let catalog = self
                .inner
                .connection
                .session_model_catalog()
                .await
                .map_err(RuntimeError::from)?;
            let selection = &catalog.default_selection;
            if selection.provider.is_empty() || selection.model.is_empty() {
                return Ok(None);
            }
            Ok(Some(find_model(&catalog, selection).unwrap_or_else(|| {
                ModelInfo {
                    id: selection.model.clone(),
                    provider_id: selection.provider.clone(),
                    name: selection.model.clone(),
                    context_limit: None,
                    variant: selection.reasoning_effort.clone(),
                    variants: Vec::new(),
                }
            })))
        })
    }

    fn selected_model<'a>(
        &'a self,
        session_id: &'a str,
    ) -> RuntimeFuture<'a, RuntimeResult<Option<ModelInfo>>> {
        Box::pin(async move {
            let events = self.history(session_id).await?;
            let Some((provider, model, effort)) = selected_model_selection(&events) else {
                return Ok(None);
            };
            let selection = ModelSelection {
                provider: provider.clone(),
                model: model.clone(),
                reasoning_effort: effort,
            };
            let catalog = self
                .inner
                .connection
                .session_model_catalog()
                .await
                .map_err(RuntimeError::from)?;
            Ok(Some(find_model(&catalog, &selection).unwrap_or_else(|| {
                ModelInfo {
                    id: model,
                    provider_id: provider,
                    name: String::new(),
                    context_limit: None,
                    variant: selection.reasoning_effort,
                    variants: Vec::new(),
                }
            })))
        })
    }

    fn switch_model<'a>(
        &'a self,
        session_id: &'a str,
        model: &'a ModelInfo,
    ) -> RuntimeFuture<'a, RuntimeResult<()>> {
        Box::pin(async move {
            self.inner
                .connection
                .session_select_model(&SessionSelectModelRequest {
                    session_id: session_id.to_string(),
                    provider: model.provider_id.clone(),
                    model: model.id.clone(),
                    reasoning_effort: model.variant.clone(),
                })
                .await
                .map_err(RuntimeError::from)?;
            Ok(())
        })
    }

    fn list_agents<'a>(
        &'a self,
        _directory: &'a str,
    ) -> RuntimeFuture<'a, RuntimeResult<Vec<AgentInfo>>> {
        Box::pin(async move { Ok(Vec::new()) })
    }

    fn switch_agent<'a>(
        &'a self,
        _session_id: &'a str,
        _agent_id: &'a str,
    ) -> RuntimeFuture<'a, RuntimeResult<()>> {
        Box::pin(async move { unsupported_result("switch_agent") })
    }

    fn list_forms<'a>(
        &'a self,
        _session_id: &'a str,
    ) -> RuntimeFuture<'a, RuntimeResult<Vec<FormRequest>>> {
        Box::pin(async move { unsupported_result("list_forms") })
    }

    fn list_location_forms<'a>(
        &'a self,
        _directory: &'a str,
    ) -> RuntimeFuture<'a, RuntimeResult<Vec<FormRequest>>> {
        Box::pin(async move { unsupported_result("list_location_forms") })
    }

    fn reply_form<'a>(
        &'a self,
        _session_id: &'a str,
        _form_id: &'a str,
        _answers: serde_json::Map<String, Value>,
        _directory: Option<&'a str>,
    ) -> RuntimeFuture<'a, RuntimeResult<()>> {
        Box::pin(async move { unsupported_result("reply_form") })
    }

    fn cancel_form<'a>(
        &'a self,
        _session_id: &'a str,
        _form_id: &'a str,
        _directory: Option<&'a str>,
    ) -> RuntimeFuture<'a, RuntimeResult<()>> {
        Box::pin(async move { unsupported_result("cancel_form") })
    }

    fn session_usage<'a>(
        &'a self,
        session_id: &'a str,
    ) -> RuntimeFuture<'a, RuntimeResult<Option<SessionUsage>>> {
        Box::pin(async move {
            let events = self.history(session_id).await?;
            Ok(Some(usage_from_events(&events)))
        })
    }

    fn stage_revert<'a>(
        &'a self,
        _session_id: &'a str,
        _message_id: &'a str,
        _files: bool,
    ) -> RuntimeFuture<'a, RuntimeResult<Value>> {
        Box::pin(async move { unsupported_result("stage_revert") })
    }

    fn commit_revert<'a>(&'a self, _session_id: &'a str) -> RuntimeFuture<'a, RuntimeResult<()>> {
        Box::pin(async move { unsupported_result("commit_revert") })
    }

    fn clear_revert<'a>(&'a self, _session_id: &'a str) -> RuntimeFuture<'a, RuntimeResult<()>> {
        Box::pin(async move { unsupported_result("clear_revert") })
    }

    fn list_provider_integrations<'a>(
        &'a self,
        _directory: &'a str,
    ) -> RuntimeFuture<'a, RuntimeResult<Vec<ProviderIntegration>>> {
        Box::pin(async move { unsupported_result("list_provider_integrations") })
    }

    fn connect_provider_key<'a>(
        &'a self,
        _directory: &'a str,
        _integration: &'a str,
        _key: String,
        _label: String,
        _answers: serde_json::Map<String, Value>,
    ) -> RuntimeFuture<'a, RuntimeResult<()>> {
        Box::pin(async move { unsupported_result("connect_provider_key") })
    }

    fn remove_provider_credential<'a>(
        &'a self,
        _directory: &'a str,
        _integration: &'a str,
        _credential: &'a str,
    ) -> RuntimeFuture<'a, RuntimeResult<()>> {
        Box::pin(async move { unsupported_result("remove_provider_credential") })
    }

    fn start_provider_oauth<'a>(
        &'a self,
        _directory: &'a str,
        _integration: &'a str,
        _method: &'a str,
    ) -> RuntimeFuture<'a, RuntimeResult<OAuthAttempt>> {
        Box::pin(async move { unsupported_result("start_provider_oauth") })
    }

    fn poll_provider_oauth<'a>(
        &'a self,
        _directory: &'a str,
        _integration: &'a str,
        _attempt: &'a str,
    ) -> RuntimeFuture<'a, RuntimeResult<OAuthStatus>> {
        Box::pin(async move { unsupported_result("poll_provider_oauth") })
    }

    fn complete_provider_oauth<'a>(
        &'a self,
        _directory: &'a str,
        _integration: &'a str,
        _attempt: &'a str,
        _code: String,
    ) -> RuntimeFuture<'a, RuntimeResult<()>> {
        Box::pin(async move { unsupported_result("complete_provider_oauth") })
    }

    fn cancel_provider_oauth<'a>(
        &'a self,
        _directory: &'a str,
        _integration: &'a str,
        _attempt: &'a str,
    ) -> RuntimeFuture<'a, RuntimeResult<()>> {
        Box::pin(async move { unsupported_result("cancel_provider_oauth") })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn unsupported_errors_share_a_classifiable_prefix() {
        let error = unsupported("list_forms");
        assert!(is_unsupported(&error));
        assert!(error.to_string().starts_with(UNSUPPORTED_PREFIX));
        assert!(!is_unsupported(&RuntimeError::new("boom")));
    }

    #[test]
    fn session_summary_maps_title_directory_parent_and_runtime() {
        let wire: SessionWireSummary = serde_json::from_value(json!({
            "sessionId": "s1",
            "updatedAt": 42,
            "running": true,
            "blank": false,
            "parentSessionId": "p1",
            "cwd": "/repo",
            "projections": { "kind": "sequenced", "asOfSeq": 2, "values": { "title": "Fix it" } }
        }))
        .expect("wire summary");
        let summary = summary_from_wire(wire);
        assert_eq!(summary.id, "s1");
        assert_eq!(summary.title, "Fix it");
        assert_eq!(summary.directory, "/repo");
        assert_eq!(summary.updated_at, 42);
        assert_eq!(summary.parent_id.as_deref(), Some("p1"));
        assert_eq!(summary.runtime, RuntimeId::DeepSeek);
    }

    #[test]
    fn catalog_maps_providers_models_and_reasoning_efforts() {
        let catalog = crate::types::ModelCatalog {
            default_selection: crate::types::ModelSelection {
                provider: "p".into(),
                model: "m".into(),
                reasoning_effort: None,
            },
            groups: vec![crate::types::ModelProviderGroup {
                id: "p".into(),
                name: "Provider".into(),
                models: vec![crate::types::ModelCatalogModel {
                    id: "m".into(),
                    name: "Model".into(),
                    reasoning: Some(crate::types::ModelReasoning {
                        efforts: vec![crate::types::ModelReasoningEffort {
                            id: "high".into(),
                            name: "High".into(),
                            description: None,
                        }],
                        default_effort: Some("high".into()),
                    }),
                    ..Default::default()
                }],
            }],
            ..Default::default()
        };
        let models = models_from_catalog(&catalog);
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].provider_id, "p");
        assert_eq!(models[0].id, "m");
        assert_eq!(models[0].variants, vec!["high"]);
        assert_eq!(models[0].variant.as_deref(), Some("high"));
    }

    #[test]
    fn inbox_maps_queue_content_and_attachment_count() {
        let state = crate::types::SessionState {
            queue: Some(vec![crate::types::SessionQueueItem {
                id: "q1".into(),
                placement: "queued".into(),
                rpc_id: None,
                content: json!([
                    { "type": "text", "text": "hello" },
                    { "type": "image", "mediaType": "image/png" }
                ]),
            }]),
            ..Default::default()
        };
        let items = session_state_inbox(state, "s1");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].text, "hello");
        assert_eq!(items[0].attachment_count, 1);
        assert_eq!(items[0].delivery, "queued");
    }

    #[test]
    fn inbox_hides_subagent_background_results_but_keeps_other_queue_items() {
        let queue_item = |id: &str, text: &str| crate::types::SessionQueueItem {
            id: id.into(),
            placement: "queued".into(),
            rpc_id: None,
            content: json!([{ "type": "text", "text": text }]),
        };
        let state = crate::types::SessionState {
            queue: Some(vec![
                queue_item(
                    "q-sub",
                    "<background-result kind=\"subagent\" sessionID=\"ses_child\" state=\"completed\">done</background-result>",
                ),
                queue_item(
                    "q-bg",
                    "<background-result kind=\"background\">summary</background-result>",
                ),
                queue_item("q-user", "hello"),
            ]),
            ..Default::default()
        };
        let items = session_state_inbox(state, "s1");
        assert_eq!(
            items.iter().map(|item| item.id.as_str()).collect::<Vec<_>>(),
            ["q-bg", "q-user"]
        );
    }
}
