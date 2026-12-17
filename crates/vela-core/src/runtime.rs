//! The runtime seam.
//!
//! Vela drives one agent harness at a time through [`Runtime`]. The engine
//! holds `Option<Arc<dyn Runtime>>` and never names a concrete adapter; the
//! runtime-neutral IR it consumes is [`crate::event::AgentEvent`],
//! [`crate::transcript::Transcript`] and the payloads re-exported here.
//!
//! This module owns three things:
//!
//! * [`RuntimeId`] — the harness identifier carried by [`crate::session::SessionSummary`]
//!   and persisted settings, so a merged session list can group by runtime.
//! * [`RuntimeCapabilities`] — the manifest Settings/UI gate controls on.
//! * [`Runtime`] + [`RuntimeError`] + [`RuntimeFuture`] — the operations the
//!   engine issues.
//!
//! The trait is object-safe: async methods return a boxed future so the engine
//! can hold `Arc<dyn Runtime>`. It is deliberately not a general-purpose
//! runtime API: every method below is called by the engine today.

use std::future::Future;
use std::pin::Pin;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::event::PermissionRequest;
use crate::session::{OPENCODE_RUNTIME_ID, SessionSummary, SessionUsage};

pub mod providers;
pub mod types;

pub use providers::{
    Condition, ConditionOp, Credential, Environment, FieldKind, FieldOption, KeyMethod,
    OAuthAttempt, OAuthMethod, OAuthStatus, ProviderField, ProviderIntegration,
};
pub use types::{
    AgentInfo, CommandKind, CommandOption, FormField, FormKind, FormOption, FormRequest, InboxItem,
    ModelInfo, PermissionReply, PromptFile, PromptMention,
};

/// Boxed future returned by every asynchronous [`Runtime`] operation.
pub type RuntimeFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Result of a [`Runtime`] operation.
///
/// The seam carries a message-shaped error instead of an adapter error enum so
/// the engine's existing user-facing strings and logging stay identical.
/// [`RuntimeError::Unsupported`] lets the UI separate "this runtime cannot do
/// that" from a transport failure; [`RuntimeError::Conflict`] identifies a
/// stale/competing state transition (for example steering an inbox item that is
/// no longer pending).
pub type RuntimeResult<T> = Result<T, RuntimeError>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RuntimeError {
    /// A transport/protocol/authentication failure.
    Message(String),
    /// The connected runtime does not implement the requested operation.
    Unsupported(String),
    /// The runtime rejected a state transition because the resource changed.
    Conflict(String),
}

impl RuntimeError {
    pub fn new(message: impl Into<String>) -> Self {
        Self::Message(message.into())
    }

    /// Build an unsupported-operation error. The message is the user-facing
    /// explanation, so adapters should name the operation.
    pub fn unsupported(message: impl Into<String>) -> Self {
        Self::Unsupported(message.into())
    }

    /// Build a conflict/stale-state error.
    pub fn conflict(message: impl Into<String>) -> Self {
        Self::Conflict(message.into())
    }

    pub fn is_unsupported(&self) -> bool {
        matches!(self, Self::Unsupported(_))
    }

    pub fn is_conflict(&self) -> bool {
        matches!(self, Self::Conflict(_))
    }
}

impl std::fmt::Display for RuntimeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Message(message) | Self::Unsupported(message) | Self::Conflict(message) => {
                f.write_str(message)
            }
        }
    }
}

impl std::error::Error for RuntimeError {}

impl From<String> for RuntimeError {
    fn from(message: String) -> Self {
        Self::new(message)
    }
}

impl From<&str> for RuntimeError {
    fn from(message: &str) -> Self {
        Self::new(message)
    }
}

/// The harness a session belongs to.
///
/// Both variants are selectable and registered by the engine registry. Session
/// ids stay runtime-local: nothing keys state by a composite id yet.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RuntimeId {
    #[default]
    OpenCode,
    DeepSeek,
}

impl RuntimeId {
    pub const ALL: [RuntimeId; 2] = [RuntimeId::OpenCode, RuntimeId::DeepSeek];

    /// Stable id persisted in settings and carried by session summaries.
    pub const fn id(self) -> &'static str {
        match self {
            RuntimeId::OpenCode => OPENCODE_RUNTIME_ID,
            RuntimeId::DeepSeek => "deepseek",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|runtime| runtime.id() == id)
    }

    pub const fn label(self) -> &'static str {
        match self {
            RuntimeId::OpenCode => "OpenCode",
            RuntimeId::DeepSeek => "DeepSeek Harness",
        }
    }

    /// True for the default runtime; used to keep the serialized session shape
    /// unchanged for OpenCode summaries.
    pub const fn is_opencode(&self) -> bool {
        matches!(self, RuntimeId::OpenCode)
    }
}

/// Capabilities reported by the connected runtime.
///
/// Each registered runtime has its own manifest; Settings and the composer gate
/// controls from the selected runtime's manifest, including while it is
/// disconnected. Keeping this explicit also lets Settings gate controls that a
/// runtime disables (notably steering).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RuntimeCapabilities {
    pub attachments: bool,
    pub commands: bool,
    pub models: bool,
    pub agents: bool,
    pub permissions: bool,
    pub provider_credentials: bool,
    pub session_fork: bool,
    pub session_resume: bool,
    pub steering: bool,
    /// Per-chip `Send now` for items in the runtime-owned inbox. Independent of
    /// `steering`, which gates the follow-up steering preference.
    pub inbox_steer: bool,
    /// Per-chip Edit and Remove for items in the runtime-owned inbox.
    /// Independent of `steering`, which gates the follow-up steering
    /// preference.
    pub inbox_cancel: bool,
    pub tui: bool,
}

/// True when `text` is a `<background-result kind="subagent" ...>` envelope.
///
/// Harnesses forward subagent completion notices through the same inbox/queue
/// channel as user prompts. Those envelopes are internal control traffic and
/// must never surface as queued messages. Only the leading opening tag counts:
/// unrelated prose that mentions the tag later is preserved. Other
/// `background-result` kinds stay visible.
pub fn is_subagent_background_result(text: &str) -> bool {
    const TAG: &[u8] = b"<background-result";
    let trimmed = text.trim_start_matches(|c: char| c.is_ascii_whitespace());
    let bytes = trimmed.as_bytes();
    if bytes.len() <= TAG.len() || !bytes[..TAG.len()].eq_ignore_ascii_case(TAG) {
        return false;
    }
    match bytes[TAG.len()] {
        b if b.is_ascii_whitespace() => {}
        b'>' | b'/' => return false,
        _ => return false,
    }
    let Some(close) = trimmed[TAG.len()..].find('>') else {
        return false;
    };
    let attrs = &trimmed[TAG.len()..TAG.len() + close];
    let bytes = attrs.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        while index < bytes.len()
            && (bytes[index].is_ascii_whitespace() || bytes[index] == b'/')
        {
            index += 1;
        }
        let name_start = index;
        while index < bytes.len()
            && (bytes[index].is_ascii_alphanumeric() || matches!(bytes[index], b'-' | b'_'))
        {
            index += 1;
        }
        if name_start == index {
            index += 1;
            continue;
        }
        let name = &attrs[name_start..index];
        while index < bytes.len() && bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        if index >= bytes.len() || bytes[index] != b'=' {
            continue;
        }
        index += 1;
        while index < bytes.len() && bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        let value = if index < bytes.len() && matches!(bytes[index], b'"' | b'\'') {
            let quote = bytes[index];
            index += 1;
            let start = index;
            while index < bytes.len() && bytes[index] != quote {
                index += 1;
            }
            let value = &attrs[start..index];
            if index < bytes.len() {
                index += 1;
            }
            value
        } else {
            let start = index;
            while index < bytes.len()
                && !bytes[index].is_ascii_whitespace()
                && bytes[index] != b'/'
            {
                index += 1;
            }
            &attrs[start..index]
        };
        if name.eq_ignore_ascii_case("kind") {
            return value.eq_ignore_ascii_case("subagent");
        }
    }
    false
}

impl RuntimeCapabilities {
    pub const fn opencode(tui: bool) -> Self {
        Self {
            attachments: true,
            commands: true,
            models: true,
            agents: true,
            permissions: true,
            provider_credentials: true,
            session_fork: true,
            session_resume: true,
            steering: false,
            inbox_steer: true,
            inbox_cancel: true,
            tui,
        }
    }

    /// Manifest for the DeepSeek Harness runtime.
    ///
    /// Models, approvals and session resume exist; composer attachments,
    /// slash commands, agent presets, steering, runtime-inbox actions, TUI and
    /// provider-credential editing do not (yet).
    pub const fn deepseek() -> Self {
        Self {
            attachments: false,
            commands: false,
            models: true,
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

    /// No capability is available.
    ///
    /// Published for a harness selection that has no connected adapter, so UI
    /// gates never inherit another runtime's manifest while disconnected.
    pub const fn neutral() -> Self {
        Self {
            attachments: false,
            commands: false,
            models: false,
            agents: false,
            permissions: false,
            provider_credentials: false,
            session_fork: false,
            session_resume: false,
            steering: false,
            inbox_steer: false,
            inbox_cancel: false,
            tui: false,
        }
    }

    /// Manifest for a selection, whether or not it is connected.
    ///
    /// The engine registry uses the connected adapter's manifest once one
    /// exists; this is the fallback Settings and the UI see before then.
    pub const fn for_runtime(runtime: RuntimeId, tui: bool) -> Self {
        match runtime {
            RuntimeId::OpenCode => Self::opencode(tui),
            RuntimeId::DeepSeek => Self::deepseek(),
        }
    }
}

impl Default for RuntimeCapabilities {
    /// Vela's default harness is OpenCode, but callers that know the selection
    /// must use [`RuntimeCapabilities::for_runtime`] instead of relying on this.
    fn default() -> Self {
        Self::opencode(false)
    }
}

/// One connected harness.
///
/// Implementations are pure transport adapters: they translate runtime traffic
/// into the payloads above and never touch Vela state. The engine owns
/// sequencing, store mutation and `EngineUpdate` publication.
pub trait Runtime: Send + Sync + 'static {
    /// Identity of this runtime, carried by every session summary it produces.
    fn id(&self) -> RuntimeId;

    /// Capability manifest Vela publishes for this runtime. `tui` reports the
    /// installed CLI's terminal-UI support as probed by the engine.
    fn capabilities(&self, tui: bool) -> RuntimeCapabilities;

    /// Subscribe to the runtime's event stream. The receiver is bounded and
    /// stays open until `cancel` fires; frames are passed through unparsed.
    fn event_stream(&self, cancel: CancellationToken) -> mpsc::Receiver<Value>;

    fn list_sessions<'a>(
        &'a self,
        directory: Option<&'a str>,
    ) -> RuntimeFuture<'a, RuntimeResult<Vec<SessionSummary>>>;

    fn get_session<'a>(
        &'a self,
        session_id: &'a str,
    ) -> RuntimeFuture<'a, RuntimeResult<SessionSummary>>;

    fn create_session<'a>(
        &'a self,
        directory: &'a str,
    ) -> RuntimeFuture<'a, RuntimeResult<SessionSummary>>;

    fn delete_session<'a>(&'a self, session_id: &'a str) -> RuntimeFuture<'a, RuntimeResult<()>>;

    /// Full persisted conversation, used to hydrate the transcript.
    fn load_messages<'a>(&'a self, session_id: &'a str) -> RuntimeFuture<'a, RuntimeResult<Value>>;

    fn prompt<'a>(
        &'a self,
        session_id: &'a str,
        text: &'a str,
        files: &'a [PromptFile],
        delivery: Option<&'a str>,
    ) -> RuntimeFuture<'a, RuntimeResult<Value>>;

    fn interrupt<'a>(&'a self, session_id: &'a str) -> RuntimeFuture<'a, RuntimeResult<()>>;

    fn compact<'a>(&'a self, session_id: &'a str) -> RuntimeFuture<'a, RuntimeResult<()>>;

    fn run_command<'a>(
        &'a self,
        session_id: &'a str,
        name: &'a str,
        text: &'a str,
    ) -> RuntimeFuture<'a, RuntimeResult<()>>;

    fn list_skills<'a>(&'a self, directory: &'a str) -> RuntimeFuture<'a, RuntimeResult<Value>>;

    fn activate_skill<'a>(
        &'a self,
        session_id: &'a str,
        skill_id: &'a str,
    ) -> RuntimeFuture<'a, RuntimeResult<()>>;

    fn command_catalog<'a>(
        &'a self,
        directory: &'a str,
    ) -> RuntimeFuture<'a, RuntimeResult<Vec<CommandOption>>>;

    fn find_files<'a>(
        &'a self,
        directory: &'a str,
        query: &'a str,
    ) -> RuntimeFuture<'a, RuntimeResult<Vec<String>>>;

    fn list_inbox<'a>(
        &'a self,
        session_id: &'a str,
    ) -> RuntimeFuture<'a, RuntimeResult<Vec<InboxItem>>>;

    fn cancel_inbox<'a>(
        &'a self,
        session_id: &'a str,
        inbox_id: &'a str,
    ) -> RuntimeFuture<'a, RuntimeResult<()>>;

    fn steer_inbox<'a>(
        &'a self,
        session_id: &'a str,
        inbox_id: &'a str,
    ) -> RuntimeFuture<'a, RuntimeResult<()>>;

    fn list_permissions<'a>(
        &'a self,
        directory: Option<&'a str>,
    ) -> RuntimeFuture<'a, RuntimeResult<Vec<PermissionRequest>>>;

    fn reply_permission<'a>(
        &'a self,
        session_id: &'a str,
        request_id: &'a str,
        reply: PermissionReply,
    ) -> RuntimeFuture<'a, RuntimeResult<()>>;

    fn list_models<'a>(
        &'a self,
        directory: &'a str,
    ) -> RuntimeFuture<'a, RuntimeResult<Vec<ModelInfo>>>;

    fn default_model<'a>(
        &'a self,
        directory: &'a str,
    ) -> RuntimeFuture<'a, RuntimeResult<Option<ModelInfo>>>;

    fn selected_model<'a>(
        &'a self,
        session_id: &'a str,
    ) -> RuntimeFuture<'a, RuntimeResult<Option<ModelInfo>>>;

    fn switch_model<'a>(
        &'a self,
        session_id: &'a str,
        model: &'a ModelInfo,
    ) -> RuntimeFuture<'a, RuntimeResult<()>>;

    fn list_agents<'a>(
        &'a self,
        directory: &'a str,
    ) -> RuntimeFuture<'a, RuntimeResult<Vec<AgentInfo>>>;

    fn switch_agent<'a>(
        &'a self,
        session_id: &'a str,
        agent_id: &'a str,
    ) -> RuntimeFuture<'a, RuntimeResult<()>>;

    fn list_forms<'a>(
        &'a self,
        session_id: &'a str,
    ) -> RuntimeFuture<'a, RuntimeResult<Vec<FormRequest>>>;

    fn list_location_forms<'a>(
        &'a self,
        directory: &'a str,
    ) -> RuntimeFuture<'a, RuntimeResult<Vec<FormRequest>>>;

    fn reply_form<'a>(
        &'a self,
        session_id: &'a str,
        form_id: &'a str,
        answers: serde_json::Map<String, Value>,
        directory: Option<&'a str>,
    ) -> RuntimeFuture<'a, RuntimeResult<()>>;

    fn cancel_form<'a>(
        &'a self,
        session_id: &'a str,
        form_id: &'a str,
        directory: Option<&'a str>,
    ) -> RuntimeFuture<'a, RuntimeResult<()>>;

    /// Cumulative session counters from the runtime's session record. `None`
    /// means the runtime does not report tokens for this session.
    fn session_usage<'a>(
        &'a self,
        session_id: &'a str,
    ) -> RuntimeFuture<'a, RuntimeResult<Option<SessionUsage>>>;

    fn stage_revert<'a>(
        &'a self,
        session_id: &'a str,
        message_id: &'a str,
        files: bool,
    ) -> RuntimeFuture<'a, RuntimeResult<Value>>;

    fn commit_revert<'a>(&'a self, session_id: &'a str) -> RuntimeFuture<'a, RuntimeResult<()>>;

    fn clear_revert<'a>(&'a self, session_id: &'a str) -> RuntimeFuture<'a, RuntimeResult<()>>;

    fn list_provider_integrations<'a>(
        &'a self,
        directory: &'a str,
    ) -> RuntimeFuture<'a, RuntimeResult<Vec<ProviderIntegration>>>;

    fn connect_provider_key<'a>(
        &'a self,
        directory: &'a str,
        integration: &'a str,
        key: String,
        label: String,
        answers: serde_json::Map<String, Value>,
    ) -> RuntimeFuture<'a, RuntimeResult<()>>;

    fn remove_provider_credential<'a>(
        &'a self,
        directory: &'a str,
        integration: &'a str,
        credential: &'a str,
    ) -> RuntimeFuture<'a, RuntimeResult<()>>;

    fn start_provider_oauth<'a>(
        &'a self,
        directory: &'a str,
        integration: &'a str,
        method: &'a str,
    ) -> RuntimeFuture<'a, RuntimeResult<OAuthAttempt>>;

    fn poll_provider_oauth<'a>(
        &'a self,
        directory: &'a str,
        integration: &'a str,
        attempt: &'a str,
    ) -> RuntimeFuture<'a, RuntimeResult<OAuthStatus>>;

    fn complete_provider_oauth<'a>(
        &'a self,
        directory: &'a str,
        integration: &'a str,
        attempt: &'a str,
        code: String,
    ) -> RuntimeFuture<'a, RuntimeResult<()>>;

    fn cancel_provider_oauth<'a>(
        &'a self,
        directory: &'a str,
        integration: &'a str,
        attempt: &'a str,
    ) -> RuntimeFuture<'a, RuntimeResult<()>>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subagent_background_results_are_recognized_only_as_leading_envelopes() {
        assert!(is_subagent_background_result(
            r#"<background-result kind="subagent" sessionID="ses_1" state="completed">done</background-result>"#
        ));
        assert!(is_subagent_background_result(
            "  \n<BACKGROUND-RESULT sessionID=\"ses_1\" KIND = 'Subagent'>\nbody"
        ));
        assert!(is_subagent_background_result(
            "<background-result kind=subagent>body"
        ));
        assert!(!is_subagent_background_result(
            r#"<background-result kind="background" sessionID="ses_1">summarized</background-result>"#
        ));
        assert!(!is_subagent_background_result(
            r#"<background-result kind="command">done</background-result>"#
        ));
        assert!(!is_subagent_background_result(
            "Please inspect <background-result kind=\"subagent\"> later"
        ));
        assert!(!is_subagent_background_result("plain queued prompt"));
        assert!(!is_subagent_background_result(
            "<background-results kind=\"subagent\">"
        ));
        assert!(!is_subagent_background_result(
            "<background-result data-kind=\"subagent\">"
        ));
    }

    #[test]
    fn runtime_inbox_action_capabilities_are_distinct_from_steering() {
        let opencode = RuntimeCapabilities::opencode(true);
        assert!(opencode.inbox_steer);
        assert!(opencode.inbox_cancel);
        assert!(
            !opencode.steering,
            "the follow-up steering preference stays gated off for OpenCode"
        );
        assert!(RuntimeCapabilities::default().inbox_steer);
        assert!(RuntimeCapabilities::default().inbox_cancel);

        let deepseek = RuntimeCapabilities::deepseek();
        assert!(!deepseek.inbox_steer);
        assert!(!deepseek.inbox_cancel);
        assert!(!RuntimeCapabilities::neutral().inbox_steer);
        assert!(!RuntimeCapabilities::neutral().inbox_cancel);

        assert_eq!(
            RuntimeCapabilities::for_runtime(RuntimeId::OpenCode, false),
            RuntimeCapabilities::opencode(false)
        );
        assert_eq!(
            RuntimeCapabilities::for_runtime(RuntimeId::DeepSeek, true),
            RuntimeCapabilities::deepseek()
        );
    }
}
