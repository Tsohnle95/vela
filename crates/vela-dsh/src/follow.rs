//! Typed `session/follow` stream.

use serde_json::{Value, json};

use crate::error::{DshError, RemoteError};
use crate::mux::{Mux, Stream, StreamFrame};
use crate::types::{AssistantStreamFrame, FollowSnapshot, SessionEvent, SessionFollowRequest};

/// One typed frame from `session/follow`.
#[derive(Clone, Debug)]
pub enum FollowFrame {
    /// Opening/resume snapshot. After a reconnect this is the authoritative
    /// re-sync point: history is lossless, transient assistant chunks are not.
    Snapshot(FollowSnapshot),
    /// One durable session event.
    Event(SessionEvent),
    /// A transient assistant presentation frame (cursorless).
    AssistantStream(AssistantStreamFrame),
    /// A frame shape newer than this crate; the raw JSON is preserved.
    Unknown(Value),
    Disconnected {
        reason: String,
    },
    Reconnected,
    Error(RemoteError),
    End,
}

/// A typed follow stream. Drop or [`Self::cancel`] cancels it on the host.
pub struct FollowStream {
    stream: Stream,
}

impl std::fmt::Debug for FollowStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FollowStream")
            .field("id", &self.stream.id())
            .finish()
    }
}

impl FollowStream {
    pub fn id(&self) -> &str {
        self.stream.id()
    }

    pub async fn recv(&mut self) -> Option<FollowFrame> {
        Some(FollowFrame::from_stream_frame(self.stream.recv().await?))
    }

    pub fn cancel(&mut self) {
        self.stream.cancel();
    }
}

impl FollowFrame {
    fn from_stream_frame(frame: StreamFrame) -> Self {
        match frame {
            StreamFrame::Item(value) => Self::from_value(value),
            StreamFrame::Error(error) => Self::Error(error),
            StreamFrame::End => Self::End,
            StreamFrame::Disconnected { reason } => Self::Disconnected { reason },
            StreamFrame::Reconnected => Self::Reconnected,
        }
    }

    fn from_value(value: Value) -> Self {
        match value.get("type").and_then(Value::as_str) {
            Some("snapshot") => serde_json::from_value::<FollowSnapshot>(value.clone())
                .map(Self::Snapshot)
                .unwrap_or(Self::Unknown(value)),
            Some("event") => value
                .get("event")
                .cloned()
                .and_then(|event| serde_json::from_value::<SessionEvent>(event).ok())
                .map(Self::Event)
                .unwrap_or(Self::Unknown(value)),
            Some("assistant-stream") => value
                .get("frame")
                .cloned()
                .map(AssistantStreamFrame::from_value)
                .map(Self::AssistantStream)
                .unwrap_or(Self::Unknown(value)),
            _ => Self::Unknown(value),
        }
    }
}

impl Mux {
    /// Follow one ordinary session. `assistant_stream` requests DSH's
    /// process-local assistant chunks in addition to durable events.
    pub fn follow(
        &self,
        session_id: impl Into<String>,
        assistant_stream: bool,
    ) -> Result<FollowStream, DshError> {
        self.follow_with(
            SessionFollowRequest::for_session(session_id).with_assistant_stream(assistant_stream),
        )
    }

    /// Follow with an explicitly built request (custom page budget, subagent
    /// address, or activation).
    pub fn follow_with(&self, request: SessionFollowRequest) -> Result<FollowStream, DshError> {
        let args = json!({ "request": request });
        self.open("session/follow", args).map(FollowStream::new)
    }
}

impl FollowStream {
    fn new(stream: Stream) -> Self {
        Self { stream }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_frame_parses_known_events_and_unknown_frames() {
        let value = json!({
            "type": "snapshot",
            "header": {
                "version": 4,
                "id": "session-1",
                "createdAt": 1,
                "isSeeded": false
            },
            "cursor": 2,
            "records": [{
                "type": "event",
                "event": {
                    "type": "permission/preset",
                    "seq": 0,
                    "time": 1,
                    "data": { "preset": "workspace-write" }
                }
            }],
            "hasMore": false,
            "projections": { "asOfSeq": 2, "values": {} }
        });
        match FollowFrame::from_value(value) {
            FollowFrame::Snapshot(snapshot) => {
                assert_eq!(snapshot.header.id, "session-1");
                assert_eq!(snapshot.records.len(), 1);
                assert_eq!(
                    snapshot.records[0]
                        .event
                        .as_ref()
                        .expect("event")
                        .event_type,
                    "permission/preset"
                );
            }
            other => panic!("expected snapshot, got {other:?}"),
        }

        let unknown = json!({ "type": "future-frame", "x": 1 });
        assert!(matches!(
            FollowFrame::from_value(unknown.clone()),
            FollowFrame::Unknown(value) if value == unknown
        ));
    }

    #[test]
    fn live_event_frame_parses() {
        let frame = FollowFrame::from_value(json!({
            "type": "event",
            "event": { "type": "turn/start", "seq": 7, "time": 8, "data": { "turn": 1 } }
        }));
        match frame {
            FollowFrame::Event(event) => {
                assert_eq!(event.event_type, "turn/start");
                assert_eq!(event.seq, 7);
                assert_eq!(event.data["turn"], 1);
            }
            other => panic!("expected event, got {other:?}"),
        }
    }

    #[test]
    fn assistant_stream_frame_parses() {
        let frame = FollowFrame::from_value(json!({
            "type": "assistant-stream",
            "frame": {
                "type": "start",
                "attemptId": "a",
                "revision": 1,
                "startedAfterSeq": 2,
                "turn": 1,
                "step": 1
            }
        }));
        assert!(matches!(
            frame,
            FollowFrame::AssistantStream(AssistantStreamFrame::Start { .. })
        ));
    }
}
