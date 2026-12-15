//! Runtime payloads that are not wire-shaped.
//!
//! These types used to be owned by the OpenCode adapter (`vela-opencode`) even
//! though the engine and the UI consumed them directly. They live here so a
//! second runtime can produce the same vocabulary without the engine importing
//! an adapter. Field names and derives are unchanged; `vela-opencode`
//! re-exports every one of them so existing import paths keep compiling.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Permission decision sent back to the runtime.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PermissionReply {
    Allow,
    AllowAlways,
    Deny,
}

impl PermissionReply {
    pub fn decision(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::AllowAlways => "always",
            Self::Deny => "deny",
        }
    }
}

/// An attachment Vela submits with a prompt.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PromptFile {
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mention: Option<PromptMention>,
}

/// A `@path` mention inside composed prompt text.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PromptMention {
    pub start: usize,
    pub end: usize,
    pub text: String,
}

#[derive(Clone, Debug)]
pub struct ModelInfo {
    pub id: String,
    pub provider_id: String,
    pub name: String,
    pub context_limit: Option<u64>,
    pub variant: Option<String>,
    pub variants: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct AgentInfo {
    pub id: String,
    pub name: String,
}

/// One queued prompt as reported by the runtime's inbox.
#[derive(Clone, Debug)]
pub struct InboxItem {
    pub id: String,
    pub session_id: String,
    pub text: String,
    pub delivery: String,
    pub kind: String,
    pub attachment_count: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CommandKind {
    Builtin,
    Command,
    Skill,
}

/// One composer command/skill entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandOption {
    pub name: String,
    pub description: Option<String>,
    pub kind: CommandKind,
}

#[derive(Clone, Debug, PartialEq)]
pub struct FormOption {
    pub value: String,
    pub label: String,
    pub description: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum FormKind {
    Text,
    Number,
    Integer,
    Boolean,
    MultiSelect,
    External,
}

#[derive(Clone, Debug, PartialEq)]
pub struct FormField {
    pub key: String,
    pub title: Option<String>,
    pub description: Option<String>,
    pub required: bool,
    pub kind: FormKind,
    pub placeholder: Option<String>,
    pub url: Option<String>,
    pub options: Vec<FormOption>,
    pub default: Option<Value>,
}

/// A pending agent question the UI must answer before the turn continues.
#[derive(Clone, Debug, PartialEq)]
pub struct FormRequest {
    pub id: String,
    pub session_id: String,
    pub title: String,
    pub fields: Vec<FormField>,
}
