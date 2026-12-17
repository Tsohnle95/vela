//! `vela_core::runtime::Runtime` implementation for the OpenCode adapter.
//!
//! Every method is pure delegation: it forwards to the inherent [`Client`]
//! method with the same arguments and converts the adapter error into the
//! seam's message-shaped [`RuntimeError`]. No sequencing, caching or state
//! lives here.

use serde_json::Value;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use vela_core::event::PermissionRequest;
use vela_core::runtime::{
    AgentInfo, CommandOption, FormRequest, InboxItem, ModelInfo, PermissionReply, PromptFile,
    OAuthAttempt, OAuthStatus, ProviderIntegration, Runtime, RuntimeCapabilities, RuntimeError,
    RuntimeFuture, RuntimeId, RuntimeResult,
};
use vela_core::session::{SessionSummary, SessionUsage};

use crate::client::{Client, OpencodeError};

impl From<OpencodeError> for RuntimeError {
    fn from(error: OpencodeError) -> Self {
        let conflict = matches!(&error, OpencodeError::Status { status: 409, .. });
        let message = error.to_string();
        if conflict {
            Self::conflict(message)
        } else {
            Self::new(message)
        }
    }
}

impl Runtime for Client {
    fn id(&self) -> RuntimeId {
        RuntimeId::OpenCode
    }

    fn capabilities(&self, tui: bool) -> RuntimeCapabilities {
        RuntimeCapabilities::opencode(tui)
    }

    fn event_stream(&self, cancel: CancellationToken) -> mpsc::Receiver<Value> {
        crate::stream::spawn_event_stream(self.clone(), cancel)
    }

    fn list_sessions<'a>(
        &'a self,
        directory: Option<&'a str>,
    ) -> RuntimeFuture<'a, RuntimeResult<Vec<SessionSummary>>> {
        Box::pin(async move {
            Client::list_sessions(self, directory)
                .await
                .map_err(RuntimeError::from)
        })
    }

    fn get_session<'a>(
        &'a self,
        session_id: &'a str,
    ) -> RuntimeFuture<'a, RuntimeResult<SessionSummary>> {
        Box::pin(async move {
            Client::get_session(self, session_id)
                .await
                .map_err(RuntimeError::from)
        })
    }

    fn create_session<'a>(
        &'a self,
        directory: &'a str,
    ) -> RuntimeFuture<'a, RuntimeResult<SessionSummary>> {
        Box::pin(async move {
            Client::create_session(self, directory)
                .await
                .map_err(RuntimeError::from)
        })
    }

    fn delete_session<'a>(&'a self, session_id: &'a str) -> RuntimeFuture<'a, RuntimeResult<()>> {
        Box::pin(async move {
            Client::delete_session(self, session_id)
                .await
                .map_err(RuntimeError::from)
        })
    }

    fn load_messages<'a>(&'a self, session_id: &'a str) -> RuntimeFuture<'a, RuntimeResult<Value>> {
        Box::pin(async move {
            Client::load_messages(self, session_id)
                .await
                .map_err(RuntimeError::from)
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
            Client::prompt(self, session_id, text, files, delivery)
                .await
                .map_err(RuntimeError::from)
        })
    }

    fn interrupt<'a>(&'a self, session_id: &'a str) -> RuntimeFuture<'a, RuntimeResult<()>> {
        Box::pin(async move {
            Client::interrupt(self, session_id)
                .await
                .map_err(RuntimeError::from)
        })
    }

    fn compact<'a>(&'a self, session_id: &'a str) -> RuntimeFuture<'a, RuntimeResult<()>> {
        Box::pin(async move {
            Client::compact(self, session_id)
                .await
                .map_err(RuntimeError::from)
        })
    }

    fn run_command<'a>(
        &'a self,
        session_id: &'a str,
        name: &'a str,
        text: &'a str,
    ) -> RuntimeFuture<'a, RuntimeResult<()>> {
        Box::pin(async move {
            Client::run_command(self, session_id, name, text)
                .await
                .map_err(RuntimeError::from)
        })
    }

    fn list_skills<'a>(&'a self, directory: &'a str) -> RuntimeFuture<'a, RuntimeResult<Value>> {
        Box::pin(async move {
            Client::list_skills(self, directory)
                .await
                .map_err(RuntimeError::from)
        })
    }

    fn activate_skill<'a>(
        &'a self,
        session_id: &'a str,
        skill_id: &'a str,
    ) -> RuntimeFuture<'a, RuntimeResult<()>> {
        Box::pin(async move {
            Client::activate_skill(self, session_id, skill_id)
                .await
                .map_err(RuntimeError::from)
        })
    }

    fn command_catalog<'a>(
        &'a self,
        directory: &'a str,
    ) -> RuntimeFuture<'a, RuntimeResult<Vec<CommandOption>>> {
        Box::pin(async move {
            Client::command_catalog(self, directory)
                .await
                .map_err(RuntimeError::from)
        })
    }

    fn find_files<'a>(
        &'a self,
        directory: &'a str,
        query: &'a str,
    ) -> RuntimeFuture<'a, RuntimeResult<Vec<String>>> {
        Box::pin(async move {
            Client::find_files(self, directory, query)
                .await
                .map_err(RuntimeError::from)
        })
    }

    fn list_inbox<'a>(
        &'a self,
        session_id: &'a str,
    ) -> RuntimeFuture<'a, RuntimeResult<Vec<InboxItem>>> {
        Box::pin(async move {
            Client::list_inbox(self, session_id)
                .await
                .map_err(RuntimeError::from)
        })
    }

    fn cancel_inbox<'a>(
        &'a self,
        session_id: &'a str,
        inbox_id: &'a str,
    ) -> RuntimeFuture<'a, RuntimeResult<()>> {
        Box::pin(async move {
            Client::cancel_inbox(self, session_id, inbox_id)
                .await
                .map_err(RuntimeError::from)
        })
    }

    fn steer_inbox<'a>(
        &'a self,
        session_id: &'a str,
        inbox_id: &'a str,
    ) -> RuntimeFuture<'a, RuntimeResult<()>> {
        Box::pin(async move {
            Client::steer_inbox(self, session_id, inbox_id)
                .await
                .map_err(RuntimeError::from)
        })
    }

    fn list_permissions<'a>(
        &'a self,
        directory: Option<&'a str>,
    ) -> RuntimeFuture<'a, RuntimeResult<Vec<PermissionRequest>>> {
        Box::pin(async move {
            Client::list_permissions(self, directory)
                .await
                .map_err(RuntimeError::from)
        })
    }

    fn reply_permission<'a>(
        &'a self,
        session_id: &'a str,
        request_id: &'a str,
        reply: PermissionReply,
    ) -> RuntimeFuture<'a, RuntimeResult<()>> {
        Box::pin(async move {
            Client::reply_permission(self, session_id, request_id, reply)
                .await
                .map_err(RuntimeError::from)
        })
    }

    fn list_models<'a>(
        &'a self,
        directory: &'a str,
    ) -> RuntimeFuture<'a, RuntimeResult<Vec<ModelInfo>>> {
        Box::pin(async move {
            Client::list_models(self, directory)
                .await
                .map_err(RuntimeError::from)
        })
    }

    fn default_model<'a>(
        &'a self,
        directory: &'a str,
    ) -> RuntimeFuture<'a, RuntimeResult<Option<ModelInfo>>> {
        Box::pin(async move {
            Client::default_model(self, directory)
                .await
                .map_err(RuntimeError::from)
        })
    }

    fn selected_model<'a>(
        &'a self,
        session_id: &'a str,
    ) -> RuntimeFuture<'a, RuntimeResult<Option<ModelInfo>>> {
        Box::pin(async move {
            Client::selected_model(self, session_id)
                .await
                .map_err(RuntimeError::from)
        })
    }

    fn switch_model<'a>(
        &'a self,
        session_id: &'a str,
        model: &'a ModelInfo,
    ) -> RuntimeFuture<'a, RuntimeResult<()>> {
        Box::pin(async move {
            Client::switch_model(self, session_id, model)
                .await
                .map_err(RuntimeError::from)
        })
    }

    fn list_agents<'a>(
        &'a self,
        directory: &'a str,
    ) -> RuntimeFuture<'a, RuntimeResult<Vec<AgentInfo>>> {
        Box::pin(async move {
            Client::list_agents(self, directory)
                .await
                .map_err(RuntimeError::from)
        })
    }

    fn switch_agent<'a>(
        &'a self,
        session_id: &'a str,
        agent_id: &'a str,
    ) -> RuntimeFuture<'a, RuntimeResult<()>> {
        Box::pin(async move {
            Client::switch_agent(self, session_id, agent_id)
                .await
                .map_err(RuntimeError::from)
        })
    }

    fn list_forms<'a>(
        &'a self,
        session_id: &'a str,
    ) -> RuntimeFuture<'a, RuntimeResult<Vec<FormRequest>>> {
        Box::pin(async move {
            Client::list_forms(self, session_id)
                .await
                .map_err(RuntimeError::from)
        })
    }

    fn list_location_forms<'a>(
        &'a self,
        directory: &'a str,
    ) -> RuntimeFuture<'a, RuntimeResult<Vec<FormRequest>>> {
        Box::pin(async move {
            Client::list_location_forms(self, directory)
                .await
                .map_err(RuntimeError::from)
        })
    }

    fn reply_form<'a>(
        &'a self,
        session_id: &'a str,
        form_id: &'a str,
        answers: serde_json::Map<String, Value>,
        directory: Option<&'a str>,
    ) -> RuntimeFuture<'a, RuntimeResult<()>> {
        Box::pin(async move {
            Client::reply_form(self, session_id, form_id, answers, directory)
                .await
                .map_err(RuntimeError::from)
        })
    }

    fn cancel_form<'a>(
        &'a self,
        session_id: &'a str,
        form_id: &'a str,
        directory: Option<&'a str>,
    ) -> RuntimeFuture<'a, RuntimeResult<()>> {
        Box::pin(async move {
            Client::cancel_form(self, session_id, form_id, directory)
                .await
                .map_err(RuntimeError::from)
        })
    }

    fn session_usage<'a>(
        &'a self,
        session_id: &'a str,
    ) -> RuntimeFuture<'a, RuntimeResult<Option<SessionUsage>>> {
        Box::pin(async move {
            Client::session_usage(self, session_id)
                .await
                .map_err(RuntimeError::from)
        })
    }

    fn stage_revert<'a>(
        &'a self,
        session_id: &'a str,
        message_id: &'a str,
        files: bool,
    ) -> RuntimeFuture<'a, RuntimeResult<Value>> {
        Box::pin(async move {
            Client::stage_revert(self, session_id, message_id, files)
                .await
                .map_err(RuntimeError::from)
        })
    }

    fn commit_revert<'a>(&'a self, session_id: &'a str) -> RuntimeFuture<'a, RuntimeResult<()>> {
        Box::pin(async move {
            Client::commit_revert(self, session_id)
                .await
                .map_err(RuntimeError::from)
        })
    }

    fn clear_revert<'a>(&'a self, session_id: &'a str) -> RuntimeFuture<'a, RuntimeResult<()>> {
        Box::pin(async move {
            Client::clear_revert(self, session_id)
                .await
                .map_err(RuntimeError::from)
        })
    }

    fn list_provider_integrations<'a>(
        &'a self,
        directory: &'a str,
    ) -> RuntimeFuture<'a, RuntimeResult<Vec<ProviderIntegration>>> {
        Box::pin(async move {
            Client::list_provider_integrations(self, directory)
                .await
                .map_err(RuntimeError::from)
        })
    }

    fn connect_provider_key<'a>(
        &'a self,
        directory: &'a str,
        integration: &'a str,
        key: String,
        label: String,
        answers: serde_json::Map<String, Value>,
    ) -> RuntimeFuture<'a, RuntimeResult<()>> {
        Box::pin(async move {
            Client::connect_provider_key(self, directory, integration, key, label, answers)
                .await
                .map_err(RuntimeError::from)
        })
    }

    fn remove_provider_credential<'a>(
        &'a self,
        directory: &'a str,
        integration: &'a str,
        credential: &'a str,
    ) -> RuntimeFuture<'a, RuntimeResult<()>> {
        Box::pin(async move {
            Client::remove_provider_credential(self, directory, integration, credential)
                .await
                .map_err(RuntimeError::from)
        })
    }

    fn start_provider_oauth<'a>(
        &'a self,
        directory: &'a str,
        integration: &'a str,
        method: &'a str,
    ) -> RuntimeFuture<'a, RuntimeResult<OAuthAttempt>> {
        Box::pin(async move {
            Client::start_provider_oauth(self, directory, integration, method)
                .await
                .map_err(RuntimeError::from)
        })
    }

    fn poll_provider_oauth<'a>(
        &'a self,
        directory: &'a str,
        integration: &'a str,
        attempt: &'a str,
    ) -> RuntimeFuture<'a, RuntimeResult<OAuthStatus>> {
        Box::pin(async move {
            Client::poll_provider_oauth(self, directory, integration, attempt)
                .await
                .map_err(RuntimeError::from)
        })
    }

    fn complete_provider_oauth<'a>(
        &'a self,
        directory: &'a str,
        integration: &'a str,
        attempt: &'a str,
        code: String,
    ) -> RuntimeFuture<'a, RuntimeResult<()>> {
        Box::pin(async move {
            Client::complete_provider_oauth(self, directory, integration, attempt, code)
                .await
                .map_err(RuntimeError::from)
        })
    }

    fn cancel_provider_oauth<'a>(
        &'a self,
        directory: &'a str,
        integration: &'a str,
        attempt: &'a str,
    ) -> RuntimeFuture<'a, RuntimeResult<()>> {
        Box::pin(async move {
            Client::cancel_provider_oauth(self, directory, integration, attempt)
                .await
                .map_err(RuntimeError::from)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn http_conflict_maps_to_runtime_conflict() {
        let error = RuntimeError::from(OpencodeError::Status {
            status: 409,
            body: r#"{"tag":"ConflictError","message":"Pending input cannot change to steer"}"#
                .into(),
        });
        assert!(error.is_conflict());
        assert!(error.to_string().contains("HTTP 409"));
        assert!(!RuntimeError::from(OpencodeError::Status {
            status: 500,
            body: "boom".into(),
        })
        .is_conflict());
    }
}
