//! Transport client for DeepSeek Harness's local web API.
//!
//! This crate owns the external-dependency slice of running DSH as a second
//! runtime: process lifecycle, `/connect` cookie authentication, unary Remote
//! calls, the multiplexed WebSocket carrier, reconnect, and typed session
//! payloads. It intentionally does not depend on `vela-engine` or any UI crate.
//!
//! ```no_run
//! # async fn run() -> Result<(), vela_dsh::DshError> {
//! use vela_dsh::{DshConnection, DshProcess, Mux};
//!
//! let mut process = DshProcess::spawn_default().await?;
//! let connection = DshConnection::from_endpoint(process.endpoint())?;
//! let list = connection.session_list().await?;
//! let mux = Mux::connect(connection.clone(), Default::default());
//! let mut follow = mux.follow("session-id", true)?;
//! while let Some(frame) = follow.recv().await {
//!     // Handle snapshot / event / assistant-stream / reconnect frames.
//!     let _ = frame;
//! }
//! process.shutdown().await?;
//! # Ok(())
//! # }
//! ```

pub mod connection;
pub mod error;
pub mod follow;
pub mod mux;
pub mod process;
pub mod runtime;
pub mod translate;
pub mod types;

pub use connection::DshConnection;
pub use error::{DshError, RemoteError, StreamError};
pub use follow::{FollowFrame, FollowStream};
pub use mux::{EventsStream, EventsStreamItem, Mux, MuxConfig, MuxEvent, Stream, StreamFrame};
pub use process::{
    DshEndpoint, DshEndpointWire, DshProcess, DshProcessConfig, parse_readiness_line,
};
pub use runtime::{DshRuntime, is_unsupported, unsupported};
pub use types::{
    AssistantStreamFrame, AssistantStreamOutcome, EventsFrame, FollowSnapshot, ModelCatalog,
    ModelCatalogFailure, ModelCatalogModel, ModelProviderGroup, ModelReasoning,
    ModelReasoningEffort, ModelSelection, PromptContent, PromptMode, RemoteEventOutcome,
    RemoteEventRejection, RemoteEventResult, SessionAddress, SessionCancelRequest,
    SessionCancelValue, SessionCreateRequest, SessionCreateValue, SessionEvent, SessionEventEntry,
    SessionEventsPage, SessionEventsRequest, SessionFollowRequest, SessionListRequest,
    SessionListValue, SessionPendingInput, SessionPromptRequest, SessionPromptValue,
    SessionQueueItem, SessionSelectModelRequest, SessionSelectModelValue, SessionState,
    SessionStateRequest, SessionSummary, SessionWireHeader, SubagentMode, TurnWindow,
};
