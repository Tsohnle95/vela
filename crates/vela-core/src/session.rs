use serde::{Deserialize, Serialize};

use crate::runtime::RuntimeId;

/// Stable id of the default runtime. Kept explicit so provider adapters can be
/// added without leaking runtime details into the transcript.
pub const OPENCODE_RUNTIME_ID: &str = "opencode";

/// Live view capacity shared by the desktop panel grid and engine retention.
pub const MAX_SIMULTANEOUS_PANELS: usize = 8;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionSummary {
    pub id: String,
    pub title: String,
    pub directory: String,
    #[serde(default)]
    pub updated_at: i64,
    #[serde(default)]
    pub parent_id: Option<String>,
    #[serde(default)]
    pub agent: Option<String>,
    /// Harness this session belongs to. Defaults to OpenCode so persisted and
    /// previously-constructed summaries keep their exact serialized shape.
    #[serde(default, skip_serializing_if = "RuntimeId::is_opencode")]
    pub runtime: RuntimeId,
}

impl SessionSummary {
    pub fn display_title(&self) -> &str {
        if self.title.trim().is_empty() {
            "Untitled session"
        } else {
            &self.title
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum SessionPhase {
    #[default]
    Idle,
    Busy,
    Retry,
    Error,
}

impl SessionPhase {
    pub fn is_active(self) -> bool {
        matches!(self, Self::Busy | Self::Retry)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SessionUsage {
    #[serde(default)]
    pub cost: f64,
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub reasoning_tokens: u64,
    #[serde(default)]
    pub cache_read_tokens: u64,
    #[serde(default)]
    pub cache_write_tokens: u64,
}

impl SessionUsage {
    pub fn total_tokens(&self) -> u64 {
        self.input_tokens
            .saturating_add(self.output_tokens)
            .saturating_add(self.reasoning_tokens)
            .saturating_add(self.cache_read_tokens)
            .saturating_add(self.cache_write_tokens)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn summary(runtime: RuntimeId) -> SessionSummary {
        SessionSummary {
            id: "ses_1".into(),
            title: "Fix the build".into(),
            directory: "/repo".into(),
            updated_at: 9,
            parent_id: None,
            agent: Some("build".into()),
            runtime,
        }
    }

    #[test]
    fn opencode_summaries_keep_their_persisted_json_shape() {
        let value = serde_json::to_value(summary(RuntimeId::OpenCode)).unwrap();
        assert!(
            value.get("runtime").is_none(),
            "OpenCode summaries keep their persisted shape without a runtime field"
        );
        let decoded: SessionSummary = serde_json::from_value(value).unwrap();
        assert_eq!(decoded.runtime, RuntimeId::OpenCode);
    }

    #[test]
    fn a_second_runtime_is_discoverable_on_the_summary() {
        let value = serde_json::to_value(summary(RuntimeId::DeepSeek)).unwrap();
        assert_eq!(value["runtime"], "deepseek");
        let decoded: SessionSummary = serde_json::from_value(value).unwrap();
        assert_eq!(decoded.runtime, RuntimeId::DeepSeek);
        assert_eq!(RuntimeId::from_id(decoded.runtime.id()), Some(decoded.runtime));
        assert_eq!(String::from("opencode"), RuntimeId::OpenCode.id());
    }
}
