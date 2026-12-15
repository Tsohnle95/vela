//! Errors for the DSH transport.
//!
//! HTTP status codes and Remote failure envelopes are mapped to distinct
//! variants so callers can make policy decisions (retry, re-authenticate, or
//! surface a tool failure) without string matching.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// A stable failure carried by a Remote stream `error` frame or by a unary
/// `result.ok == false` envelope.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RemoteError {
    pub code: String,
    pub message: String,
    /// Remote failures always carry a JSON-object `details`; defaulting keeps
    /// us tolerant of an omitted field.
    #[serde(default)]
    pub details: Value,
}

impl RemoteError {
    pub fn new(code: impl Into<String>, message: impl Into<String>, details: Value) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            details,
        }
    }
}

impl std::fmt::Display for RemoteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for RemoteError {}

/// The failure carried by a stream `error` frame (same shape as a unary
/// Remote failure).
pub type StreamError = RemoteError;

/// Every failure the transport can produce.
#[derive(Debug, thiserror::Error)]
pub enum DshError {
    /// The child process could not be spawned.
    #[error("failed to spawn dsh: {0}")]
    Spawn(String),

    /// The child exited before printing its readiness line.
    #[error("dsh exited before becoming ready (status {status:?}); stderr tail:\n{stderr}")]
    EarlyExit { status: Option<i32>, stderr: String },

    /// The child stayed alive but never printed a readiness line.
    #[error("timed out waiting for dsh readiness after {0:?}")]
    ReadinessTimeout(Duration),

    /// `/api/...` rejected the request because the peer no longer exists.
    #[error("unauthenticated: {message}")]
    Unauthenticated { message: String },

    /// The browser-trust fence rejected the request (`Host`/`Origin`).
    #[error("forbidden by the DSH browser-trust fence: {message}")]
    Fence { message: String },

    /// `/api/<endpoint>` has no registered Remote method.
    #[error("unknown DSH endpoint: {endpoint}")]
    NotFound { endpoint: String },

    /// A mux socket was refused because this peer already owns one.
    #[error("DSH peer already owns a mux socket: {message}")]
    Conflict { message: String },

    /// The Host answered successfully at the HTTP level but the Remote method
    /// failed, or the HTTP layer returned a 5xx.
    #[error("DSH gateway error {code}: {message}")]
    Gateway {
        code: String,
        message: String,
        details: Value,
    },

    /// A network, child-process, or socket-level failure.
    #[error("DSH transport error: {0}")]
    Transport(String),

    /// A WebSocket protocol or framing failure.
    #[error("DSH websocket error: {0}")]
    WebSocket(String),

    /// A frame or envelope was malformed, or a typed payload did not match.
    #[error("DSH protocol error: {0}")]
    Protocol(String),

    /// The mux was shut down (or its supervisor ended) before a command ran.
    #[error("DSH mux is closed")]
    Closed,
}

impl DshError {
    pub(crate) fn unauthenticated(message: impl Into<String>) -> Self {
        Self::Unauthenticated {
            message: message.into(),
        }
    }

    pub(crate) fn fence(message: impl Into<String>) -> Self {
        Self::Fence {
            message: message.into(),
        }
    }

    pub(crate) fn transport(message: impl Into<String>) -> Self {
        Self::Transport(message.into())
    }

    pub(crate) fn protocol(message: impl Into<String>) -> Self {
        Self::Protocol(message.into())
    }

    /// Map a non-success HTTP response to the closest semantic variant.
    pub(crate) fn from_http_status(status: u16, endpoint: &str, body: &str) -> Self {
        let body = truncate(body.trim(), 512);
        match status {
            401 => Self::unauthenticated(if body.is_empty() {
                "peer is gone; /connect is required".to_string()
            } else {
                body
            }),
            403 => Self::fence(if body.is_empty() {
                "browser-trust fence rejected the request".to_string()
            } else {
                body
            }),
            404 => Self::NotFound {
                endpoint: endpoint.to_string(),
            },
            409 => Self::Conflict {
                message: if body.is_empty() {
                    "another socket owns this peer".to_string()
                } else {
                    body
                },
            },
            415 => Self::protocol(format!(
                "{endpoint} rejected the request content type{}{body}",
                if body.is_empty() { "" } else { ": " }
            )),
            400 => Self::protocol(format!(
                "{endpoint} rejected the request{}{body}",
                if body.is_empty() { "" } else { ": " }
            )),
            _ => Self::Gateway {
                code: format!("http/{status}"),
                message: if body.is_empty() {
                    format!("{endpoint} returned HTTP {status}")
                } else {
                    body
                },
                details: Value::Object(Default::default()),
            },
        }
    }
}

fn truncate(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_mapping_is_semantic() {
        assert!(matches!(
            DshError::from_http_status(401, "session/list", ""),
            DshError::Unauthenticated { .. }
        ));
        assert!(matches!(
            DshError::from_http_status(403, "session/list", ""),
            DshError::Fence { .. }
        ));
        assert!(matches!(
            DshError::from_http_status(404, "session/nope", ""),
            DshError::NotFound { .. }
        ));
        assert!(matches!(
            DshError::from_http_status(409, "$events", ""),
            DshError::Conflict { .. }
        ));
        assert!(matches!(
            DshError::from_http_status(500, "session/list", "boom"),
            DshError::Gateway { .. }
        ));
    }

    #[test]
    fn truncation_is_utf8_safe() {
        let text = "abcdefghij…";
        assert!(truncate("abcdefghij", 5).ends_with('…'));
        assert!(truncate(text, 4).len() <= 8);
    }
}
