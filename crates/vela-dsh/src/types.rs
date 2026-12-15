//! Typed payloads for the DSH Remote endpoints this crate wraps.
//!
//! Wire payloads are deliberately conservative: fields DSH owns and this crate
//! does not need yet stay as [`serde_json::Value`], so an added or unknown field
//! never fails a whole frame. Endpoint argument objects are wrapped exactly as
//! DSH's generated Remote descriptors expect (`_request` for `session/list`,
//! `request` for the other session methods).

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::connection::DshConnection;
use crate::error::DshError;

// ---------------------------------------------------------------------------
// session/list
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionListRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionListValue {
    #[serde(default)]
    pub items: Vec<SessionSummary>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionSummary {
    #[serde(default)]
    pub agent_available: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format_status: Option<String>,
    pub session_id: String,
    #[serde(default)]
    pub updated_at: i64,
    #[serde(default)]
    pub running: bool,
    #[serde(default)]
    pub blank: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub projections: Option<Value>,
}

// ---------------------------------------------------------------------------
// session/create
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionCreateRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_preset: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionCreateValue {
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_preset: Option<String>,
}

// ---------------------------------------------------------------------------
// session/prompt
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PromptMode {
    Queue,
    Steer,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum PromptContent {
    Text {
        text: String,
    },
    Image {
        #[serde(rename = "mediaType")]
        media_type: String,
        data: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
    },
    File {
        #[serde(rename = "receiptId")]
        receipt_id: String,
    },
}

impl PromptContent {
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text { text: text.into() }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionPromptRequest {
    pub request_id: String,
    pub session_id: String,
    pub mode: PromptMode,
    pub content: Vec<PromptContent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_time_zone: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionPromptValue {
    #[serde(default)]
    pub accepted: bool,
}

// ---------------------------------------------------------------------------
// session/cancel
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionCancelRequest {
    pub session_id: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionCancelValue {
    #[serde(default)]
    pub accepted: bool,
}

// ---------------------------------------------------------------------------
// session/state
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionStateRequest {
    pub session_id: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionState {
    #[serde(default)]
    pub cursor: i64,
    #[serde(default)]
    pub active: bool,
    #[serde(default)]
    pub running: bool,
    #[serde(default)]
    pub queue: Option<Vec<SessionQueueItem>>,
    #[serde(default)]
    pub pending_input: Vec<SessionPendingInput>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionQueueItem {
    pub id: String,
    pub placement: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rpc_id: Option<String>,
    #[serde(default)]
    pub content: Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SessionPendingInput {
    Approval,
    Question,
    Other,
    #[serde(other)]
    Unknown,
}

// ---------------------------------------------------------------------------
// session/events
// ---------------------------------------------------------------------------

/// One message-aligned backwards history page request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionEventsRequest {
    pub address: SessionAddress,
    /// Inclusive log cut. Omission reads the current log end.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub through_seq: Option<i64>,
    /// Exclusive backwards cursor: the next page ends before this event seq.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_seq: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_messages: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_window: Option<TurnWindow>,
}

impl SessionEventsRequest {
    pub fn for_session(session_id: impl Into<String>) -> Self {
        Self {
            address: SessionAddress::session(session_id),
            through_seq: None,
            before_seq: None,
            max_messages: None,
            turn_window: None,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionEventsPage {
    /// Inclusive cut the page was read at.
    #[serde(default)]
    pub cursor: i64,
    #[serde(default)]
    pub records: Vec<SessionEventEntry>,
    #[serde(default)]
    pub has_more: bool,
}

// ---------------------------------------------------------------------------
// session/selectModel
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionSelectModelRequest {
    pub session_id: String,
    pub provider: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionSelectModelValue {
    #[serde(default)]
    pub selected: ModelSelection,
}

// ---------------------------------------------------------------------------
// session/modelCatalog
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelCatalog {
    #[serde(rename = "default", default)]
    pub default_selection: ModelSelection,
    #[serde(default)]
    pub routable_providers: Vec<String>,
    #[serde(default)]
    pub groups: Vec<ModelProviderGroup>,
    #[serde(default)]
    pub failures: Vec<ModelCatalogFailure>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelSelection {
    #[serde(default)]
    pub provider: String,
    #[serde(default)]
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelProviderGroup {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub models: Vec<ModelCatalogModel>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelCatalogModel {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<ModelReasoning>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub badge: Option<Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelReasoning {
    #[serde(default)]
    pub efforts: Vec<ModelReasoningEffort>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_effort: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelReasoningEffort {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelCatalogFailure {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub message: String,
}

// ---------------------------------------------------------------------------
// session/follow
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum SessionAddress {
    Session {
        #[serde(rename = "sessionId")]
        session_id: String,
    },
    Subagent {
        #[serde(rename = "parentSessionId")]
        parent_session_id: String,
        #[serde(rename = "childSessionId")]
        child_session_id: String,
        mode: SubagentMode,
    },
}

impl SessionAddress {
    pub fn session(session_id: impl Into<String>) -> Self {
        Self::Session {
            session_id: session_id.into(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SubagentMode {
    OneShot,
    Continuable,
    Unknown,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnWindow {
    pub min_messages: u64,
    pub min_turns: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionFollowRequest {
    pub address: SessionAddress,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activate: Option<bool>,
    // DSH declares `assistantStream` as the literal true; an explicit false
    // must be omitted rather than sent.
    #[serde(default, skip_serializing_if = "is_none_or_false")]
    pub assistant_stream: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_messages: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_window: Option<TurnWindow>,
}

fn is_none_or_false(value: &Option<bool>) -> bool {
    !matches!(value, Some(true))
}

impl SessionFollowRequest {
    pub fn for_session(session_id: impl Into<String>) -> Self {
        Self {
            address: SessionAddress::session(session_id),
            activate: None,
            assistant_stream: None,
            max_messages: None,
            turn_window: None,
        }
    }

    pub fn with_assistant_stream(mut self, enabled: bool) -> Self {
        // DSH declares `assistantStream` as the literal true; passing false is
        // not part of the wire contract, so omission is the off switch.
        self.assistant_stream = enabled.then_some(true);
        self
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionWireHeader {
    #[serde(default)]
    pub version: u64,
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub created_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_session: Option<String>,
    #[serde(default)]
    pub is_seeded: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delegation_depth: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_preset: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionEvent {
    #[serde(rename = "type")]
    pub event_type: String,
    #[serde(default)]
    pub seq: i64,
    #[serde(default)]
    pub time: i64,
    #[serde(default)]
    pub data: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ignorable: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_event_seqs: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub surface_op: Option<Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionEventEntry {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event: Option<SessionEvent>,
    #[serde(flatten, default)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FollowSnapshot {
    #[serde(default)]
    pub header: SessionWireHeader,
    #[serde(default)]
    pub cursor: i64,
    #[serde(default)]
    pub records: Vec<SessionEventEntry>,
    #[serde(default)]
    pub has_more: bool,
    #[serde(default)]
    pub projections: Value,
    #[serde(default, rename = "assistantStream")]
    pub assistant_stream: Option<Value>,
}

/// Process-local assistant presentation frames carried by `session/follow`
/// when `assistantStream` is requested.
#[derive(Debug, Clone, PartialEq)]
pub enum AssistantStreamFrame {
    Start {
        attempt_id: String,
        revision: u64,
        started_after_seq: i64,
        turn: u64,
        step: u64,
    },
    Chunk {
        attempt_id: String,
        revision: u64,
        index: u64,
        time: i64,
        chunk: Value,
    },
    End {
        attempt_id: String,
        revision: u64,
        index: u64,
        outcome: AssistantStreamOutcome,
    },
    /// A frame DSH added after this crate was written. The raw value is kept so
    /// callers can forward or inspect it.
    Unknown(Value),
}

impl AssistantStreamFrame {
    /// Parse one `assistant-stream.frame` object, degrading unknown shapes to
    /// [`AssistantStreamFrame::Unknown`].
    pub fn from_value(value: Value) -> Self {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct StartFields {
            attempt_id: String,
            revision: u64,
            started_after_seq: i64,
            turn: u64,
            step: u64,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct ChunkFields {
            attempt_id: String,
            revision: u64,
            index: u64,
            time: i64,
            chunk: Value,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct EndFields {
            attempt_id: String,
            revision: u64,
            index: u64,
            outcome: AssistantStreamOutcome,
        }

        match value.get("type").and_then(Value::as_str) {
            Some("start") => serde_json::from_value::<StartFields>(value.clone())
                .map(|fields| Self::Start {
                    attempt_id: fields.attempt_id,
                    revision: fields.revision,
                    started_after_seq: fields.started_after_seq,
                    turn: fields.turn,
                    step: fields.step,
                })
                .unwrap_or(Self::Unknown(value)),
            Some("chunk") => serde_json::from_value::<ChunkFields>(value.clone())
                .map(|fields| Self::Chunk {
                    attempt_id: fields.attempt_id,
                    revision: fields.revision,
                    index: fields.index,
                    time: fields.time,
                    chunk: fields.chunk,
                })
                .unwrap_or(Self::Unknown(value)),
            Some("end") => serde_json::from_value::<EndFields>(value.clone())
                .map(|fields| Self::End {
                    attempt_id: fields.attempt_id,
                    revision: fields.revision,
                    index: fields.index,
                    outcome: fields.outcome,
                })
                .unwrap_or(Self::Unknown(value)),
            _ => Self::Unknown(value),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum AssistantStreamOutcome {
    Committed {
        #[serde(rename = "eventType")]
        event_type: String,
        seq: i64,
    },
    Abandoned,
    #[serde(other)]
    Unknown,
}

// ---------------------------------------------------------------------------
// $events (approvals and questions)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteEventResult {
    pub client_id: String,
    pub event_id: String,
    pub outcome: RemoteEventOutcome,
}

impl RemoteEventResult {
    pub fn new(
        client_id: impl Into<String>,
        event_id: impl Into<String>,
        outcome: RemoteEventOutcome,
    ) -> Self {
        Self {
            client_id: client_id.into(),
            event_id: event_id.into(),
            outcome,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum RemoteEventOutcome {
    Result {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value: Option<Value>,
    },
    Rejected {
        error: RemoteEventRejection,
    },
    Next,
}

impl RemoteEventOutcome {
    pub fn result(value: Value) -> Self {
        Self::Result { value: Some(value) }
    }

    pub fn rejected(name: impl Into<String>, message: impl Into<String>) -> Self {
        Self::Rejected {
            error: RemoteEventRejection {
                name: name.into(),
                message: message.into(),
                code: None,
                details: None,
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RemoteEventRejection {
    pub name: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
}

/// Frames carried by the `$events` stream.
#[derive(Debug, Clone, PartialEq)]
pub enum EventsFrame {
    /// Proves the Host event source is ready and supplies the `clientId` that
    /// every answer must echo.
    Ready {
        client_id: String,
        host: Option<Value>,
    },
    /// A non-waterfall forwarded event.
    Emit { event: String, args: Value },
    /// A waterfall (approval or question) that must be answered with
    /// [`DshConnection::answer_event`].
    Waterfall {
        event: String,
        event_id: String,
        agent_id: String,
        request: Value,
    },
    /// A frame shape newer than this crate.
    Unknown(Value),
}

impl EventsFrame {
    pub fn from_value(value: Value) -> Self {
        let client_id = || {
            value
                .get("clientId")
                .and_then(Value::as_str)
                .map(str::to_string)
        };
        match value.get("type").and_then(Value::as_str) {
            Some("ready") => match client_id() {
                Some(client_id) => Self::Ready {
                    client_id,
                    host: value.get("host").cloned(),
                },
                None => Self::Unknown(value),
            },
            Some("emit") => match value.get("event").and_then(Value::as_str) {
                Some(event) => Self::Emit {
                    event: event.to_string(),
                    args: value.get("args").cloned().unwrap_or(Value::Null),
                },
                None => Self::Unknown(value),
            },
            Some("waterfall") => {
                let event_id = value
                    .get("eventId")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let agent_id = value
                    .get("agentId")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                match (event_id, agent_id) {
                    (Some(event_id), Some(agent_id)) => Self::Waterfall {
                        event: value
                            .get("event")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        event_id,
                        agent_id,
                        request: value.get("request").cloned().unwrap_or(Value::Null),
                    },
                    _ => Self::Unknown(value),
                }
            }
            _ => Self::Unknown(value),
        }
    }
}

// ---------------------------------------------------------------------------
// Convenience unary methods
// ---------------------------------------------------------------------------

impl DshConnection {
    /// `session/list`. DSH names this parameter `_request`, even though it is
    /// an empty reserved object.
    pub async fn session_list(&self) -> Result<SessionListValue, DshError> {
        self.session_list_with(&SessionListRequest::default()).await
    }

    pub async fn session_list_with(
        &self,
        request: &SessionListRequest,
    ) -> Result<SessionListValue, DshError> {
        self.rpc("session/list", &json!({ "_request": request }))
            .await
    }

    pub async fn session_create(
        &self,
        request: &SessionCreateRequest,
    ) -> Result<SessionCreateValue, DshError> {
        self.rpc("session/create", &json!({ "request": request }))
            .await
    }

    pub async fn session_prompt(
        &self,
        request: &SessionPromptRequest,
    ) -> Result<SessionPromptValue, DshError> {
        self.rpc("session/prompt", &json!({ "request": request }))
            .await
    }

    pub async fn session_cancel(
        &self,
        session_id: impl Into<String>,
    ) -> Result<SessionCancelValue, DshError> {
        self.rpc(
            "session/cancel",
            &json!({ "request": SessionCancelRequest { session_id: session_id.into() } }),
        )
        .await
    }

    pub async fn session_model_catalog(&self) -> Result<ModelCatalog, DshError> {
        self.rpc("session/modelCatalog", &json!({})).await
    }

    /// `session/events`: one cold-safe, message-aligned history page.
    pub async fn session_events(
        &self,
        request: &SessionEventsRequest,
    ) -> Result<SessionEventsPage, DshError> {
        self.rpc("session/events", &json!({ "request": request }))
            .await
    }

    /// `session/selectModel`: select the route a resumed Session runs next.
    pub async fn session_select_model(
        &self,
        request: &SessionSelectModelRequest,
    ) -> Result<SessionSelectModelValue, DshError> {
        self.rpc("session/selectModel", &json!({ "request": request }))
            .await
    }

    pub async fn session_state(
        &self,
        session_id: impl Into<String>,
    ) -> Result<SessionState, DshError> {
        self.rpc(
            "session/state",
            &json!({ "request": SessionStateRequest { session_id: session_id.into() } }),
        )
        .await
    }

    /// Answer one `$events` waterfall (approval or question).
    pub async fn answer_event(&self, result: &RemoteEventResult) -> Result<(), DshError> {
        let args = serde_json::to_value(result).map_err(|error| {
            DshError::protocol(format!("serializing event result failed: {error}"))
        })?;
        self.rpc_value("$events/result", args).await?;
        Ok(())
    }

    pub async fn answer_event_parts(
        &self,
        client_id: impl Into<String>,
        event_id: impl Into<String>,
        outcome: RemoteEventOutcome,
    ) -> Result<(), DshError> {
        self.answer_event(&RemoteEventResult::new(client_id, event_id, outcome))
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_uses_the_reserved_underscore_request_wrapper() {
        let wire = json!({ "_request": SessionListRequest::default() });
        assert_eq!(wire, json!({ "_request": {} }));
    }

    #[test]
    fn follow_omits_false_assistant_stream() {
        let off = SessionFollowRequest::for_session("s").with_assistant_stream(false);
        assert_eq!(
            serde_json::to_value(&off).unwrap()["assistantStream"],
            Value::Null
        );
        assert!(
            !serde_json::to_value(&off)
                .unwrap()
                .as_object()
                .unwrap()
                .contains_key("assistantStream")
        );

        let on = SessionFollowRequest::for_session("s").with_assistant_stream(true);
        assert_eq!(
            serde_json::to_value(&on).unwrap()["assistantStream"],
            Value::Bool(true)
        );
    }

    #[test]
    fn prompt_content_round_trips() {
        let content = vec![
            PromptContent::text("hi"),
            PromptContent::Image {
                media_type: "image/png".into(),
                data: "AAAA".into(),
                name: None,
            },
        ];
        let value = serde_json::to_value(&content).unwrap();
        assert_eq!(value[0]["type"], "text");
        assert_eq!(value[1]["type"], "image");
        assert_eq!(value[1]["mediaType"], "image/png");
    }

    #[test]
    fn unknown_assistant_frame_degrades_to_raw_value() {
        let frame = json!({ "type": "future-frame", "x": 1 });
        assert_eq!(
            AssistantStreamFrame::from_value(frame.clone()),
            AssistantStreamFrame::Unknown(frame)
        );
    }

    #[test]
    fn known_assistant_chunk_parses() {
        let frame = json!({
            "type": "chunk",
            "attemptId": "a",
            "revision": 1,
            "index": 2,
            "time": 3,
            "chunk": { "type": "text-delta", "index": 0, "text": "hi" }
        });
        match AssistantStreamFrame::from_value(frame) {
            AssistantStreamFrame::Chunk {
                attempt_id,
                index,
                chunk,
                ..
            } => {
                assert_eq!(attempt_id, "a");
                assert_eq!(index, 2);
                assert_eq!(chunk["text"], "hi");
            }
            other => panic!("expected chunk, got {other:?}"),
        }
    }

    #[test]
    fn event_result_wire_shape() {
        let result = RemoteEventResult::new(
            "c",
            "e",
            RemoteEventOutcome::result(json!({ "approved": true })),
        );
        assert_eq!(
            serde_json::to_value(&result).unwrap(),
            json!({
                "clientId": "c",
                "eventId": "e",
                "outcome": { "kind": "result", "value": { "approved": true } }
            })
        );
        assert_eq!(
            serde_json::to_value(RemoteEventResult::new("c", "e", RemoteEventOutcome::Next))
                .unwrap()["outcome"],
            json!({ "kind": "next" })
        );
    }

    #[test]
    fn events_waterfall_keeps_opaque_request() {
        let frame = EventsFrame::from_value(json!({
            "type": "waterfall",
            "event": "approval",
            "eventId": "e1",
            "agentId": "a1",
            "request": { "toolName": "bash" }
        }));
        match frame {
            EventsFrame::Waterfall {
                event_id,
                agent_id,
                request,
                ..
            } => {
                assert_eq!(event_id, "e1");
                assert_eq!(agent_id, "a1");
                assert_eq!(request["toolName"], "bash");
            }
            other => panic!("expected waterfall, got {other:?}"),
        }
    }
}
