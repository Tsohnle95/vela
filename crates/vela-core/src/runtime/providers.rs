//! Credential-free provider catalog vocabulary.
//!
//! Only public connection identifiers and labels are represented; submitted
//! credentials never enter these types or their `Debug` output. Moved verbatim
//! from `vela-opencode::providers` so the runtime seam and the UI can name them
//! without importing the adapter.

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ProviderIntegration {
    pub id: String,
    pub name: String,
    pub key_method: Option<KeyMethod>,
    pub credentials: Vec<Credential>,
    pub environment: Environment,
    pub oauth: Vec<OAuthMethod>,
}

impl ProviderIntegration {
    pub fn connected(&self) -> bool {
        !self.credentials.is_empty() || !self.environment.connected.is_empty()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct KeyMethod {
    pub label: Option<String>,
    pub fields: Vec<ProviderField>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Credential {
    pub id: String,
    pub label: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Environment {
    pub names: Vec<String>,
    pub connected: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct OAuthMethod {
    pub id: String,
    pub label: String,
}

#[derive(Clone, PartialEq)]
pub struct OAuthAttempt {
    pub id: String,
    pub url: String,
    pub instructions: String,
    pub code: bool,
}

impl std::fmt::Debug for OAuthAttempt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OAuthAttempt")
            .field("code", &self.code)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum OAuthStatus {
    Pending,
    Complete,
    Expired,
    Failed,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum FieldKind {
    String,
    Number,
    Integer,
    Boolean,
    Multiselect,
    External,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProviderField {
    pub key: String,
    #[serde(rename = "type")]
    pub kind: FieldKind,
    pub title: Option<String>,
    pub description: Option<String>,
    pub required: Option<bool>,
    pub placeholder: Option<String>,
    pub url: Option<String>,
    pub minimum: Option<f64>,
    pub maximum: Option<f64>,
    pub min_length: Option<i64>,
    pub max_length: Option<i64>,
    pub pattern: Option<String>,
    pub min_items: Option<i64>,
    pub max_items: Option<i64>,
    #[serde(default)]
    pub when: Vec<Condition>,
    pub options: Option<Vec<FieldOption>>,
    pub default: Option<Value>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct FieldOption {
    pub value: String,
    pub label: String,
    pub description: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Condition {
    pub key: String,
    pub op: ConditionOp,
    pub value: Value,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum ConditionOp {
    Eq,
    Neq,
}
