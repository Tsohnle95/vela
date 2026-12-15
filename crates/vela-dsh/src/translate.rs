//! Adapter-boundary translation from DSH session frames to Vela's IR wire shape.
//!
//! # Why this module exists (adapter-boundary debt)
//!
//! The engine consumes [`vela_core::event::AgentEvent`] through an
//! **OpenCode-shaped envelope parser** (`EventEnvelope` → `parse_envelope`).
//! Changing that parser is out of scope for this slice, so this adapter owns a
//! one-way projection from DSH's event vocabulary onto the OpenCode-shaped
//! frames the parser already understands.
//!
//! The proper fix is a `parse_event` method on the [`vela_core::runtime::Runtime`]
//! seam: every adapter would then produce its native event type and the engine
//! would ask the adapter to normalize. Until that seam exists this translation
//! is the single place where DSH names, payloads and identifiers are rewritten;
//! the rest of the adapter is transport.
//!
//! Translation table (DSH merge-extensible session event → emitted envelope):
//!
//! | DSH event | Emitted OpenCode-shaped envelope |
//! | --- | --- |
//! | `turn/start` | `session.execution.started` |
//! | `turn/end` (`completed`/`max-tokens`) | `session.execution.succeeded` + `session.idle` |
//! | `turn/end` (`aborted`/`interrupted`/`forked`) | `session.execution.interrupted` + `session.idle` |
//! | `turn/end` (`error`/`blocked`) | `session.execution.failed` + `session.idle` |
//! | `user/message` | `message.updated` (user row) |
//! | `assistant/message` | `message.updated` (assistant row + text/reasoning/tool parts) |
//! | `assistant/message` usage | `session.usage.updated` (cumulative) |
//! | `tool/call` | `session.tool.called` |
//! | `tool/result` | `session.tool.success` / `session.tool.failed` |
//! | `llm/retry` | `session.retry.scheduled` |
//! | `session/title` | `session.renamed` |
//! | `todo/write` | `todo.updated` |
//! | `compaction/start` | `session.compaction.started` |
//! | `compaction/summary` | `session.compaction.ended` |
//! | `compaction/end` with `error` | `session.compaction.failed` |
//! | assistant-stream `text-delta` / `reasoning-delta` | `session.text.delta` / `session.reasoning.delta` |
//! | assistant-stream `tool-call-delta` | `session.tool.input.started` + `.delta` |
//! | assistant-stream `block-end` (tool-call) | `session.tool.input.ended` |
//!
//! `$events` forwarded frames (approvals and session status) are translated by
//! [`DshRuntime`](crate::DshRuntime) itself because they are connection-scoped
//! rather than session-scoped.
//!
//! Identifiers: DSH does not put a message id on `tool/call`, so one assistant
//! message is keyed by its `(turn, step)` position ([`step_message_id`]). Live
//! tool events and the settled assistant message therefore share one stable id,
//! and a reconnect snapshot rebuilds the exact same rows.

use std::collections::{HashMap, HashSet};

use serde_json::{Value, json};
use vela_core::session::SessionUsage;

use crate::types::{AssistantStreamFrame, FollowSnapshot, SessionEvent};

/// Stable id shared by a step's assistant message and its tool cards.
pub(crate) fn step_message_id(session_id: &str, turn: u64, step: u64) -> String {
    format!("dsh:{session_id}:{turn}:{step}")
}

pub(crate) fn now_millis() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

pub(crate) fn envelope(kind: &str, at: i64, data: Value) -> Value {
    json!({ "type": kind, "created": at, "data": data })
}

fn number(value: &Value, key: &str) -> u64 {
    value.get(key).and_then(Value::as_u64).unwrap_or(0)
}

fn string<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
}

/// Join the text blocks of a DSH content array.
pub(crate) fn content_text(content: Option<&Value>) -> String {
    content
        .and_then(Value::as_array)
        .map(|blocks| {
            blocks
                .iter()
                .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
                .filter_map(|block| block.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

/// DSH keeps tool arguments as the raw model JSON string.
fn arguments_value(arguments: Option<&Value>) -> Value {
    match arguments {
        Some(Value::String(raw)) => serde_json::from_str(raw).unwrap_or_else(|_| Value::String(raw.clone())),
        Some(value) => value.clone(),
        None => Value::Object(Default::default()),
    }
}

/// DSH `TokenUsage` → the OpenCode-shaped `tokens` block the parser reads.
fn tokens_json(usage: &Value) -> Value {
    let count = |key: &str| usage.get(key).and_then(Value::as_u64).unwrap_or(0);
    json!({
        "input": count("inputTokens"),
        "output": count("outputTokens"),
        "reasoning": count("reasoningTokens"),
        "cache": {
            "read": count("cacheReadTokens"),
            "write": count("cacheWriteTokens"),
        },
    })
}

fn add_usage(total: &mut SessionUsage, usage: &Value) {
    let count = |key: &str| usage.get(key).and_then(Value::as_u64).unwrap_or(0);
    total.input_tokens = total.input_tokens.saturating_add(count("inputTokens"));
    total.output_tokens = total.output_tokens.saturating_add(count("outputTokens"));
    total.reasoning_tokens = total.reasoning_tokens.saturating_add(count("reasoningTokens"));
    total.cache_read_tokens = total.cache_read_tokens.saturating_add(count("cacheReadTokens"));
    total.cache_write_tokens = total.cache_write_tokens.saturating_add(count("cacheWriteTokens"));
}

fn cumulative_tokens(usage: &SessionUsage) -> Value {
    json!({
        "input": usage.input_tokens,
        "output": usage.output_tokens,
        "reasoning": usage.reasoning_tokens,
        "cache": {
            "read": usage.cache_read_tokens,
            "write": usage.cache_write_tokens,
        },
    })
}

// ---------------------------------------------------------------------------
// Live translator
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct LiveCall {
    call_id: String,
    name: String,
    arguments: Value,
}

#[derive(Clone, Debug)]
struct LiveResult {
    content: Value,
    is_error: bool,
    error: Option<Value>,
}

#[derive(Default)]
struct ActiveStream {
    message_id: String,
    tool_inputs: HashSet<String>,
}

/// Per-`session/follow` translator. One instance follows one session address for
/// the lifetime of its stream task; `last_seq` deduplicates reconnect snapshots.
pub(crate) struct Translator {
    session_id: String,
    last_seq: i64,
    stream: Option<ActiveStream>,
    calls: HashMap<(u64, u64), Vec<LiveCall>>,
    results: HashMap<(u64, u64), HashMap<String, LiveResult>>,
    usage: SessionUsage,
    compacted: HashSet<String>,
}

impl Translator {
    pub(crate) fn new(session_id: impl Into<String>) -> Self {
        Self {
            session_id: session_id.into(),
            last_seq: -1,
            stream: None,
            calls: HashMap::new(),
            results: HashMap::new(),
            usage: SessionUsage::default(),
            compacted: HashSet::new(),
        }
    }

    /// Translate one durable event. Frames already covered by a reconnect
    /// snapshot are suppressed.
    pub(crate) fn event(&mut self, event: &SessionEvent) -> Vec<Value> {
        if event.seq <= self.last_seq {
            return Vec::new();
        }
        self.last_seq = event.seq;
        let at = event.time;
        match event.event_type.as_str() {
            "user/message" => self.user_message(event, at),
            "assistant/message" => self.assistant_message(event, at),
            "tool/call" => self.tool_call(event, at),
            "tool/result" => self.tool_result(event, at),
            "turn/start" => vec![envelope(
                "session.execution.started",
                at,
                json!({ "sessionID": self.session_id }),
            )],
            "turn/end" => self.turn_end(event, at),
            "llm/retry" => self.retry(event, at),
            "session/title" => self.title(event, at),
            "todo/write" => self.todos(event, at),
            "compaction/start" => vec![envelope(
                "session.compaction.started",
                at,
                json!({ "sessionID": self.session_id }),
            )],
            "compaction/summary" => {
                let id = string(&event.data, "compactionId").unwrap_or_default();
                self.compacted.insert(id.to_string());
                let text = content_text(event.data.get("summary"));
                vec![envelope(
                    "session.compaction.ended",
                    at,
                    json!({ "sessionID": self.session_id, "summary": text }),
                )]
            }
            "compaction/end" => {
                let id = string(&event.data, "compactionId").unwrap_or_default();
                let already = self.compacted.remove(id);
                match event.data.get("error").and_then(Value::as_str) {
                    Some(error) => vec![envelope(
                        "session.compaction.failed",
                        at,
                        json!({ "sessionID": self.session_id, "error": { "message": error } }),
                    )],
                    None if already => Vec::new(),
                    None => vec![envelope(
                        "session.compaction.ended",
                        at,
                        json!({ "sessionID": self.session_id, "summary": "Context compacted" }),
                    )],
                }
            }
            // `approval/asked`/`approval/decided` are durable audit records. The
            // live prompt comes from the `$events` waterfall (see runtime.rs), so
            // translating the audit pair here would render the same request twice.
            _ => Vec::new(),
        }
    }

    /// Translate one opening/resume snapshot, then its durable records in order.
    ///
    /// The session title is not synthesized from `projections.title`: a title
    /// change is itself a durable `session/title` event, and `session/list`
    /// supplies the projected title for sessions whose title event is outside
    /// the opening window.
    pub(crate) fn snapshot(&mut self, snapshot: &FollowSnapshot) -> Vec<Value> {
        let mut out = Vec::new();
        for record in &snapshot.records {
            let Some(event) = record.event.as_ref() else {
                continue;
            };
            out.extend(self.event(event));
        }
        out
    }

    /// Translate one process-local assistant presentation frame. The settled
    /// `assistant/message` replaces these parts wholesale, so streaming here
    /// cannot double the final text.
    pub(crate) fn assistant_stream(&mut self, frame: &AssistantStreamFrame) -> Vec<Value> {
        match frame {
            AssistantStreamFrame::Start { turn, step, .. } => {
                self.stream = Some(ActiveStream {
                    message_id: step_message_id(&self.session_id, *turn, *step),
                    tool_inputs: HashSet::new(),
                });
                Vec::new()
            }
            AssistantStreamFrame::Chunk { time, chunk, .. } => {
                let Some(active) = self.stream.as_mut() else {
                    return Vec::new();
                };
                let message_id = active.message_id.clone();
                match chunk.get("type").and_then(Value::as_str) {
                    Some("text-delta") => {
                        let ordinal = number(chunk, "index");
                        vec![envelope(
                            "session.text.delta",
                            *time,
                            json!({
                                "sessionID": self.session_id,
                                "assistantMessageID": message_id,
                                "partID": format!("{message_id}:text:{ordinal}"),
                                "ordinal": ordinal,
                                "delta": string(chunk, "text").unwrap_or_default(),
                            }),
                        )]
                    }
                    Some("reasoning-delta") => {
                        let ordinal = number(chunk, "index");
                        vec![envelope(
                            "session.reasoning.delta",
                            *time,
                            json!({
                                "sessionID": self.session_id,
                                "assistantMessageID": message_id,
                                "partID": format!("{message_id}:reasoning:{ordinal}"),
                                "ordinal": ordinal,
                                "delta": string(chunk, "text").unwrap_or_default(),
                            }),
                        )]
                    }
                    Some("tool-call-delta") => {
                        let call_id = string(chunk, "id").unwrap_or_default().to_string();
                        let mut out = Vec::new();
                        if active.tool_inputs.insert(call_id.clone()) {
                            out.push(envelope(
                                "session.tool.input.started",
                                *time,
                                json!({
                                    "sessionID": self.session_id,
                                    "assistantMessageID": message_id,
                                    "id": call_id,
                                    "name": string(chunk, "name").unwrap_or_default(),
                                }),
                            ));
                        }
                        out.push(envelope(
                            "session.tool.input.delta",
                            *time,
                            json!({
                                "sessionID": self.session_id,
                                "assistantMessageID": message_id,
                                "id": call_id,
                                "delta": string(chunk, "argumentsDelta").unwrap_or_default(),
                            }),
                        ));
                        out
                    }
                    Some("block-end") => {
                        let block = chunk.get("block").cloned().unwrap_or(Value::Null);
                        if block.get("type").and_then(Value::as_str) == Some("tool-call") {
                            let call_id = string(&block, "id").unwrap_or_default().to_string();
                            vec![envelope(
                                "session.tool.input.ended",
                                *time,
                                json!({
                                    "sessionID": self.session_id,
                                    "assistantMessageID": message_id,
                                    "id": call_id,
                                    "text": string(&block, "arguments").unwrap_or_default(),
                                }),
                            )]
                        } else {
                            Vec::new()
                        }
                    }
                    _ => Vec::new(),
                }
            }
            AssistantStreamFrame::End { .. } => {
                self.stream = None;
                Vec::new()
            }
            AssistantStreamFrame::Unknown(_) => Vec::new(),
        }
    }

    pub(crate) fn disconnected(&mut self) {
        self.stream = None;
    }

    fn user_message(&self, event: &SessionEvent, at: i64) -> Vec<Value> {
        let data = &event.data;
        let id = string(data, "id")
            .map(str::to_string)
            .unwrap_or_else(|| format!("dsh-user-{}", event.seq));
        let text = content_text(data.get("content"));
        vec![envelope(
            "message.updated",
            at,
            json!({
                "sessionID": self.session_id,
                "info": {
                    "id": id,
                    "role": "user",
                    "time": { "created": at },
                    "text": text,
                },
            }),
        )]
    }

    fn assistant_message(&mut self, event: &SessionEvent, at: i64) -> Vec<Value> {
        let data = &event.data;
        let turn = number(data, "turn");
        let step = number(data, "step");
        let message_id = step_message_id(&self.session_id, turn, step);
        let message = data.get("message").cloned().unwrap_or(Value::Null);
        let content = message
            .get("content")
            .filter(|content| content.is_array())
            .cloned()
            .unwrap_or_else(|| json!([]));

        let mut parts = Vec::new();
        let mut text_ordinal = 0u64;
        let mut reasoning_ordinal = 0u64;
        let mut content_calls = Vec::new();
        for block in content.as_array().into_iter().flatten() {
            match block.get("type").and_then(Value::as_str) {
                Some("text") => {
                    parts.push(json!({
                        "type": "text",
                        "id": format!("{message_id}:text:{text_ordinal}"),
                        "text": string(block, "text").unwrap_or_default(),
                    }));
                    text_ordinal += 1;
                }
                Some("reasoning") => {
                    parts.push(json!({
                        "type": "reasoning",
                        "id": format!("{message_id}:reasoning:{reasoning_ordinal}"),
                        "text": string(block, "text").unwrap_or_default(),
                    }));
                    reasoning_ordinal += 1;
                }
                Some("tool-call") => {
                    let call_id = string(block, "id").unwrap_or_default().to_string();
                    content_calls.push(LiveCall {
                        call_id,
                        name: string(block, "name").unwrap_or_default().to_string(),
                        arguments: arguments_value(block.get("arguments")),
                    });
                }
                _ => {}
            }
        }

        let key = (turn, step);
        let stored = self.calls.get(&key).cloned().unwrap_or_default();
        for call in content_calls {
            if !stored.iter().any(|existing| existing.call_id == call.call_id) {
                self.calls.entry(key).or_default().push(call);
            }
        }
        let results = self.results.get(&key);
        for call in self.calls.get(&key).into_iter().flatten() {
            let result = results.and_then(|results| results.get(&call.call_id));
            parts.push(tool_part(call, result));
        }

        let has_tools = self.calls.get(&key).is_some_and(|calls| !calls.is_empty());
        let model = message.get("source");
        let provider = model
            .and_then(|source| string(source, "provider"))
            .unwrap_or_default();
        let model_id = model
            .and_then(|source| string(source, "model"))
            .unwrap_or_default();

        let mut info = json!({
            "id": message_id,
            "role": "assistant",
            "time": { "created": at, "completed": at },
            "content": parts,
            "model": { "id": model_id, "providerID": provider },
            "finish": if has_tools { "tool-calls" } else { "stop" },
        });
        let mut out = Vec::new();
        if let Some(usage) = data.get("usage").filter(|usage| usage.is_object()) {
            add_usage(&mut self.usage, usage);
            info["tokens"] = tokens_json(usage);
            out.push(envelope(
                "message.updated",
                at,
                json!({ "sessionID": self.session_id, "info": info }),
            ));
            out.push(envelope(
                "session.usage.updated",
                at,
                json!({
                    "sessionID": self.session_id,
                    "cost": self.usage.cost,
                    "tokens": cumulative_tokens(&self.usage),
                }),
            ));
        } else {
            out.push(envelope(
                "message.updated",
                at,
                json!({ "sessionID": self.session_id, "info": info }),
            ));
        }
        if data
            .get("interrupted")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            // `message_from_json` reads the marker off the info block.
            if let Some(info) = out
                .first_mut()
                .and_then(|value| value.get_mut("data"))
                .and_then(|data| data.get_mut("info"))
            {
                info["interrupted"] = Value::Bool(true);
            }
        }
        out
    }

    fn tool_call(&mut self, event: &SessionEvent, at: i64) -> Vec<Value> {
        let data = &event.data;
        let turn = number(data, "turn");
        let step = number(data, "step");
        let call_id = string(data, "callId")
            .or_else(|| string(data, "id"))
            .unwrap_or_default()
            .to_string();
        let name = string(data, "name").unwrap_or_default().to_string();
        let arguments = arguments_value(data.get("arguments"));
        let calls = self.calls.entry((turn, step)).or_default();
        if !calls.iter().any(|call| call.call_id == call_id) {
            calls.push(LiveCall {
                call_id: call_id.clone(),
                name: name.clone(),
                arguments: arguments.clone(),
            });
        }
        vec![envelope(
            "session.tool.called",
            at,
            json!({
                "sessionID": self.session_id,
                "assistantMessageID": step_message_id(&self.session_id, turn, step),
                "id": call_id,
                "name": name,
                "input": arguments,
            }),
        )]
    }

    fn tool_result(&mut self, event: &SessionEvent, at: i64) -> Vec<Value> {
        let data = &event.data;
        let turn = number(data, "turn");
        let step = number(data, "step");
        let message = data.get("message").cloned().unwrap_or(Value::Null);
        let call_id = string(&message, "toolCallId")
            .or_else(|| message.pointer("/source/callId").and_then(Value::as_str))
            .or_else(|| string(data, "callId"))
            .unwrap_or_default()
            .to_string();
        let content = message
            .get("content")
            .filter(|content| content.is_array())
            .cloned()
            .unwrap_or_else(|| json!([]));
        let is_error = message
            .get("isError")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || data.get("error").is_some_and(|error| !error.is_null());
        let error = data.get("error").map(|error| {
            json!({
                "message": string(error, "reason")
                    .or_else(|| string(error, "message"))
                    .or_else(|| string(error, "code"))
                    .unwrap_or("Tool failed"),
                "code": string(error, "code"),
            })
        });
        self.results
            .entry((turn, step))
            .or_default()
            .insert(
                call_id.clone(),
                LiveResult {
                    content: content.clone(),
                    is_error,
                    error: error.clone(),
                },
            );
        let kind = if is_error {
            "session.tool.failed"
        } else {
            "session.tool.success"
        };
        let mut payload = json!({
            "sessionID": self.session_id,
            "assistantMessageID": step_message_id(&self.session_id, turn, step),
            "id": call_id,
            "content": content,
        });
        if let Some(error) = error {
            payload["error"] = error;
        }
        vec![envelope(kind, at, payload)]
    }

    fn turn_end(&self, event: &SessionEvent, at: i64) -> Vec<Value> {
        let reason = event.data.get("reason").cloned().unwrap_or(Value::Null);
        let kind = reason
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("completed");
        let mut out = Vec::new();
        match kind {
            "completed" | "max-tokens" => out.push(envelope(
                "session.execution.succeeded",
                at,
                json!({ "sessionID": self.session_id }),
            )),
            "aborted" | "interrupted" | "forked" => out.push(envelope(
                "session.execution.interrupted",
                at,
                json!({ "sessionID": self.session_id }),
            )),
            "error" | "blocked" => {
                let failure = reason.get("error").cloned().unwrap_or_else(|| {
                    json!({
                        "message": if kind == "blocked" { "Turn blocked" } else { "Turn failed" },
                    })
                });
                out.push(envelope(
                    "session.execution.failed",
                    at,
                    json!({ "sessionID": self.session_id, "error": failure }),
                ));
            }
            _ => {}
        }
        out.push(envelope(
            "session.idle",
            at,
            json!({ "sessionID": self.session_id }),
        ));
        out
    }

    fn retry(&self, event: &SessionEvent, at: i64) -> Vec<Value> {
        let data = &event.data;
        let turn = number(data, "turn");
        let step = number(data, "step");
        let delay = data.get("delayMs").and_then(Value::as_i64).unwrap_or(0);
        vec![envelope(
            "session.retry.scheduled",
            at,
            json!({
                "sessionID": self.session_id,
                "assistantMessageID": step_message_id(&self.session_id, turn, step),
                "attempt": data.get("retry").and_then(Value::as_u64).unwrap_or(1),
                "error": data.get("failure").cloned().unwrap_or(Value::Null),
                "at": at.saturating_add(delay),
            }),
        )]
    }

    fn title(&self, event: &SessionEvent, at: i64) -> Vec<Value> {
        let Some(title) = string(&event.data, "title") else {
            return Vec::new();
        };
        vec![envelope(
            "session.renamed",
            at,
            json!({
                "sessionID": self.session_id,
                "id": self.session_id,
                "title": title,
            }),
        )]
    }

    fn todos(&self, event: &SessionEvent, at: i64) -> Vec<Value> {
        let todos = event
            .data
            .get("todos")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .enumerate()
                    .map(|(index, item)| {
                        json!({
                            "id": format!("dsh-todo-{index}"),
                            "content": string(item, "content").unwrap_or_default(),
                            "status": string(item, "status").unwrap_or("pending"),
                            "priority": "",
                        })
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        vec![envelope(
            "todo.updated",
            at,
            json!({ "sessionID": self.session_id, "todos": todos }),
        )]
    }
}

fn tool_part(call: &LiveCall, result: Option<&LiveResult>) -> Value {
    let status = match result {
        Some(result) if result.is_error => "error",
        Some(_) => "completed",
        None => "running",
    };
    let mut state = json!({
        "status": status,
        "input": call.arguments,
        "content": result.map(|result| result.content.clone()).unwrap_or_else(|| json!([])),
    });
    if let Some(error) = result.and_then(|result| result.error.clone()) {
        state["error"] = error;
    }
    json!({
        "type": "tool",
        "id": call.call_id,
        "callID": call.call_id,
        "name": call.name,
        "state": state,
    })
}

// ---------------------------------------------------------------------------
// History projection (session/events -> OpenCode-shaped messages)
// ---------------------------------------------------------------------------

#[derive(Debug)]
enum HistoryPart {
    Text(String),
    Reasoning(String),
    Tool(String),
}

#[derive(Debug, Default)]
struct HistoryCall {
    call_id: String,
    name: String,
    arguments: String,
    result: Option<LiveResult>,
}

#[derive(Debug)]
struct StepBuild {
    turn: u64,
    id: String,
    created: i64,
    completed: Option<i64>,
    parts: Vec<HistoryPart>,
    calls: HashMap<String, HistoryCall>,
    call_order: Vec<String>,
    usage: Option<Value>,
    model: Option<(String, String)>,
    interrupted: bool,
}

enum Entry {
    User(Value),
    Step(Box<StepBuild>),
}

impl StepBuild {
    fn call_mut(&mut self, call_id: &str) -> &mut HistoryCall {
        if !self.calls.contains_key(call_id) {
            self.call_order.push(call_id.to_string());
        }
        self.calls
            .entry(call_id.to_string())
            .or_insert_with(|| HistoryCall {
                call_id: call_id.to_string(),
                ..HistoryCall::default()
            })
    }

    fn has_tool_part(&self, call_id: &str) -> bool {
        self.parts
            .iter()
            .any(|part| matches!(part, HistoryPart::Tool(id) if id == call_id))
    }

    fn finish(self) -> Value {
        let mut parts = Vec::new();
        let mut text_ordinal = 0u64;
        let mut reasoning_ordinal = 0u64;
        let mut placed = HashSet::new();
        for part in self.parts {
            match part {
                HistoryPart::Text(text) => {
                    parts.push(json!({
                        "type": "text",
                        "id": format!("{}:text:{text_ordinal}", self.id),
                        "text": text,
                    }));
                    text_ordinal += 1;
                }
                HistoryPart::Reasoning(text) => {
                    parts.push(json!({
                        "type": "reasoning",
                        "id": format!("{}:reasoning:{reasoning_ordinal}", self.id),
                        "text": text,
                    }));
                    reasoning_ordinal += 1;
                }
                HistoryPart::Tool(call_id) => {
                    if !placed.insert(call_id.clone()) {
                        continue;
                    }
                    let Some(call) = self.calls.get(&call_id) else {
                        continue;
                    };
                    let arguments = arguments_value(Some(&Value::String(call.arguments.clone())));
                    let live = LiveCall {
                        call_id: call.call_id.clone(),
                        name: call.name.clone(),
                        arguments,
                    };
                    parts.push(tool_part(&live, call.result.as_ref()));
                }
            }
        }
        // Tool calls whose settlement never named them (an interrupted stream)
        // still get a card, after the assembled content.
        for call_id in &self.call_order {
            if !placed.insert(call_id.clone()) {
                continue;
            }
            let Some(call) = self.calls.get(call_id) else {
                continue;
            };
            let arguments = arguments_value(Some(&Value::String(call.arguments.clone())));
            let live = LiveCall {
                call_id: call.call_id.clone(),
                name: call.name.clone(),
                arguments,
            };
            parts.push(tool_part(&live, call.result.as_ref()));
        }
        let has_tools = !self.calls.is_empty();
        let mut info = json!({
            "id": self.id,
            "role": "assistant",
            "time": {
                "created": self.created,
                "completed": self.completed.unwrap_or(self.created),
            },
            "content": parts,
            "finish": if has_tools { "tool-calls" } else { "stop" },
        });
        if let Some((provider, model)) = self.model {
            info["model"] = json!({ "id": model, "providerID": provider });
        }
        if let Some(usage) = self.usage {
            info["tokens"] = tokens_json(&usage);
        }
        if self.interrupted {
            info["interrupted"] = Value::Bool(true);
        }
        json!({ "info": info, "parts": parts })
    }
}

/// Project one cold history page into the OpenCode-shaped message array the
/// engine hydrates from.
pub(crate) fn messages_from_events(session_id: &str, events: &[SessionEvent]) -> Value {
    let mut entries: Vec<Entry> = Vec::new();
    let mut steps: HashMap<(u64, u64), usize> = HashMap::new();

    fn ensure_step<'a>(
        entries: &'a mut Vec<Entry>,
        steps: &mut HashMap<(u64, u64), usize>,
        session_id: &str,
        turn: u64,
        step: u64,
        at: i64,
    ) -> &'a mut StepBuild {
        let index = *steps.entry((turn, step)).or_insert_with(|| {
            entries.push(Entry::Step(Box::new(StepBuild {
                turn,
                id: step_message_id(session_id, turn, step),
                created: at,
                completed: None,
                parts: Vec::new(),
                calls: HashMap::new(),
                call_order: Vec::new(),
                usage: None,
                model: None,
                interrupted: false,
            })));
            entries.len() - 1
        });
        match &mut entries[index] {
            Entry::Step(step) => step.as_mut(),
            Entry::User(_) => unreachable!("step index pointed at a user row"),
        }
    }

    for event in events {
        let at = event.time;
        let data = &event.data;
        match event.event_type.as_str() {
            "user/message" => {
                let id = string(data, "id")
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("dsh-user-{}", event.seq));
                let text = content_text(data.get("content"));
                entries.push(Entry::User(json!({
                    "info": {
                        "id": id,
                        "role": "user",
                        "time": { "created": at },
                        "text": text,
                    },
                    "parts": [{ "type": "text", "id": format!("{id}:text:0"), "text": text }],
                })));
            }
            "assistant/message" => {
                let turn = number(data, "turn");
                let step = number(data, "step");
                let build = ensure_step(&mut entries, &mut steps, session_id, turn, step, at);
                build.completed = Some(at);
                if let Some(usage) = data.get("usage").filter(|usage| usage.is_object()) {
                    build.usage = Some(usage.clone());
                }
                if let Some(message) = data.get("message") {
                    if let Some(source) = message.get("source") {
                        let provider = string(source, "provider").unwrap_or_default().to_string();
                        let model = string(source, "model").unwrap_or_default().to_string();
                        if !provider.is_empty() || !model.is_empty() {
                            build.model = Some((provider, model));
                        }
                    }
                    for block in message
                        .get("content")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                    {
                        match block.get("type").and_then(Value::as_str) {
                            Some("text") => build.parts.push(HistoryPart::Text(
                                string(block, "text").unwrap_or_default().to_string(),
                            )),
                            Some("reasoning") => build.parts.push(HistoryPart::Reasoning(
                                string(block, "text").unwrap_or_default().to_string(),
                            )),
                            Some("tool-call") => {
                                let call_id = string(block, "id").unwrap_or_default().to_string();
                                let call = build.call_mut(&call_id);
                                call.name = string(block, "name").unwrap_or_default().to_string();
                                call.arguments = string(block, "arguments")
                                    .unwrap_or_default()
                                    .to_string();
                                if !build.has_tool_part(&call_id) {
                                    build.parts.push(HistoryPart::Tool(call_id));
                                }
                            }
                            _ => {}
                        }
                    }
                }
                build.interrupted = data
                    .get("interrupted")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
            }
            "tool/call" => {
                let turn = number(data, "turn");
                let step = number(data, "step");
                let call_id = string(data, "callId")
                    .or_else(|| string(data, "id"))
                    .unwrap_or_default()
                    .to_string();
                let name = string(data, "name").unwrap_or_default().to_string();
                let arguments = data
                    .get("arguments")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let build = ensure_step(&mut entries, &mut steps, session_id, turn, step, at);
                let call = build.call_mut(&call_id);
                call.name = name;
                call.arguments = arguments;
            }
            "tool/result" => {
                let turn = number(data, "turn");
                let step = number(data, "step");
                let message = data.get("message").cloned().unwrap_or(Value::Null);
                let call_id = string(&message, "toolCallId")
                    .or_else(|| message.pointer("/source/callId").and_then(Value::as_str))
                    .or_else(|| string(data, "callId"))
                    .unwrap_or_default()
                    .to_string();
                let is_error = message
                    .get("isError")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                    || data.get("error").is_some_and(|error| !error.is_null());
                let content = message
                    .get("content")
                    .filter(|content| content.is_array())
                    .cloned()
                    .unwrap_or_else(|| json!([]));
                let error = data.get("error").map(|error| {
                    json!({
                        "message": string(error, "reason")
                            .or_else(|| string(error, "message"))
                            .or_else(|| string(error, "code"))
                            .unwrap_or("Tool failed"),
                        "code": string(error, "code"),
                    })
                });
                let build = ensure_step(&mut entries, &mut steps, session_id, turn, step, at);
                let call = build.call_mut(&call_id);
                call.result = Some(LiveResult {
                    content,
                    is_error,
                    error,
                });
            }
            "turn/end" => {
                let turn = number(data, "turn");
                for entry in &mut entries {
                    if let Entry::Step(step) = entry && step.turn == turn {
                        let pending = step.calls.values().any(|call| call.result.is_none());
                        if matches!(data.pointer("/reason/kind").and_then(Value::as_str),
                            Some("aborted" | "interrupted" | "forked"))
                            && (step.completed.is_none() || pending)
                        {
                            step.interrupted = true;
                            step.completed = Some(at);
                        }
                        step.completed.get_or_insert(at);
                    }
                }
            }
            _ => {}
        }
    }

    Value::Array(
        entries
            .into_iter()
            .map(|entry| match entry {
                Entry::User(value) => value,
                Entry::Step(build) => (*build).finish(),
            })
            .collect(),
    )
}

/// Cumulative token counters folded from the session log.
///
/// DSH's web API does not expose a per-session cost/token counter, and its
/// `assistant/message` usage carries no price. Tokens are summed from history;
/// `cost` stays zero because DSH reports no cost field (see the adapter report).
pub(crate) fn usage_from_events(events: &[SessionEvent]) -> SessionUsage {
    let mut usage = SessionUsage::default();
    for event in events {
        if event.event_type != "assistant/message" {
            continue;
        }
        if let Some(tokens) = event.data.get("usage").filter(|usage| usage.is_object()) {
            add_usage(&mut usage, tokens);
        }
    }
    usage
}

/// Latest durable model selection (`model/selection`) in the log.
pub(crate) fn selected_model_selection(events: &[SessionEvent]) -> Option<(String, String, Option<String>)> {
    events.iter().rev().find_map(|event| {
        if event.event_type != "model/selection" {
            return None;
        }
        let provider = string(&event.data, "provider")?.to_string();
        let model = string(&event.data, "model")?.to_string();
        Some((
            provider,
            model,
            string(&event.data, "reasoningEffort").map(str::to_string),
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use vela_core::event::{AgentEvent, parse_event};

    fn event(kind: &str, seq: i64, data: Value) -> SessionEvent {
        SessionEvent {
            event_type: kind.to_string(),
            seq,
            time: 1_000 + seq,
            data,
            ..SessionEvent::default()
        }
    }

    fn parsed(frames: &[Value]) -> Vec<AgentEvent> {
        frames
            .iter()
            .map(|frame| parse_event(frame).expect("translatable envelope"))
            .collect()
    }

    #[test]
    fn user_message_becomes_a_user_row() {
        let mut translator = Translator::new("s1");
        let frames = translator.event(&event(
            "user/message",
            1,
            json!({
                "id": "m-user",
                "role": "user",
                "content": [{ "type": "text", "text": "hello" }],
            }),
        ));
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0]["type"], "message.updated");
        assert_eq!(frames[0]["created"], 1_001);
        match &parsed(&frames)[0] {
            AgentEvent::MessageUpsert { session_id, message } => {
                assert_eq!(session_id, "s1");
                assert_eq!(message.id, "m-user");
                assert_eq!(message.parts[0].kind.text(), "hello");
            }
            other => panic!("expected user row, got {other:?}"),
        }
    }

    #[test]
    fn assistant_message_carries_text_reasoning_and_usage() {
        let mut translator = Translator::new("s1");
        let frames = translator.event(&event(
            "assistant/message",
            3,
            json!({
                "turn": 1,
                "step": 1,
                "message": {
                    "id": "m-assistant",
                    "role": "assistant",
                    "content": [
                        { "type": "text", "text": "answer" },
                        { "type": "reasoning", "text": "plan" },
                    ],
                    "source": { "kind": "model", "provider": "deepseek", "model": "flash" },
                },
                "stream": [],
                "usage": { "inputTokens": 10, "outputTokens": 4, "reasoningTokens": 2 },
            }),
        ));
        assert_eq!(frames.len(), 2, "message + cumulative usage");
        assert_eq!(frames[1]["type"], "session.usage.updated");
        let events = parsed(&frames);
        match &events[0] {
            AgentEvent::MessageUpsert { message, .. } => {
                assert_eq!(message.id, step_message_id("s1", 1, 1));
                assert_eq!(message.parts.len(), 2);
                assert!(matches!(
                    message.parts[0].kind,
                    vela_core::transcript::PartKind::Text { .. }
                ));
                assert!(matches!(
                    message.parts[1].kind,
                    vela_core::transcript::PartKind::Reasoning { .. }
                ));
                let usage = message.usage.as_ref().expect("usage");
                assert_eq!(usage.input, 10);
                assert_eq!(usage.output, 4);
                assert_eq!(usage.reasoning, 2);
            }
            other => panic!("expected assistant row, got {other:?}"),
        }
        match &events[1] {
            AgentEvent::UsageUpdated { usage, .. } => {
                assert_eq!(usage.input_tokens, 10);
                assert_eq!(usage.output_tokens, 4);
            }
            other => panic!("expected usage update, got {other:?}"),
        }
    }

    #[test]
    fn tool_call_and_result_share_the_step_message() {
        let mut translator = Translator::new("s1");
        let called = translator.event(&event(
            "tool/call",
            2,
            json!({
                "turn": 1, "step": 1, "callId": "call-1", "name": "bash",
                "arguments": "{\"command\":\"ls\"}",
            }),
        ));
        let finished = translator.event(&event(
            "tool/result",
            4,
            json!({
                "turn": 1,
                "step": 1,
                "message": {
                    "id": "m-tool",
                    "role": "tool",
                    "toolCallId": "call-1",
                    "content": [{ "type": "text", "text": "file.txt" }],
                },
            }),
        ));
        let events = parsed(&[called.clone(), finished.clone()].concat());
        match &events[0] {
            AgentEvent::ToolCalled {
                message_id,
                call_id,
                input,
                ..
            } => {
                assert_eq!(message_id, &step_message_id("s1", 1, 1));
                assert_eq!(call_id, "call-1");
                assert!(input.contains("\"command\""));
            }
            other => panic!("expected tool call, got {other:?}"),
        }
        match &events[1] {
            AgentEvent::ToolFinished {
                call_id,
                success,
                output,
                ..
            } => {
                assert_eq!(call_id, "call-1");
                assert!(success);
                assert_eq!(output, "file.txt");
            }
            other => panic!("expected tool result, got {other:?}"),
        }
    }

    #[test]
    fn interrupted_tool_recovers_the_same_status_across_follow_and_cold_history() {
        use vela_core::transcript::{BlockKind, ToolStatus, Transcript};
        let events = [
            event("tool/call", 1, json!({"turn":1,"step":1,"callId":"pending","name":"read"})),
            event("turn/end", 2, json!({"turn":1,"reason":{"kind":"aborted"}})),
        ];
        let mut translator = Translator::new("s1");
        let mut live = Transcript::new();
        for update in parsed(&translator.event(&events[0])) {
            live.apply(&update);
        }
        translator.disconnected();
        assert!(translator.event(&events[0]).is_empty());
        for update in parsed(&translator.event(&events[1])) {
            live.apply(&update);
        }
        let mut history = Transcript::from_messages_json(&messages_from_events("s1", &events));
        for transcript in [&mut live, &mut history] {
            let mut tools = transcript.blocks().iter().filter(|b| b.kind == BlockKind::Tool);
            let tool = tools.next().unwrap();
            assert_eq!(tool.part_id.as_ref(), "pending");
            assert!(tool.interrupted);
            assert!(!tool.streaming);
            assert_eq!(tool.status, ToolStatus::Failed);
            assert_eq!(tool.output.as_ref(), "Interrupted");
            assert_eq!(tool.completed_at, Some(events[1].time));
            assert!(tools.next().is_none());
        }
    }

    #[test]
    fn turn_end_variants_map_to_terminal_events() {
        let mut translator = Translator::new("s1");
        let completed = translator.event(&event(
            "turn/end",
            5,
            json!({ "turn": 1, "reason": { "kind": "completed" } }),
        ));
        assert_eq!(
            parsed(&completed)
                .iter()
                .filter(|event| matches!(event, AgentEvent::ExecutionSucceeded { .. }))
                .count(),
            1
        );
        assert!(matches!(
            parsed(&completed).last(),
            Some(AgentEvent::Idle { .. })
        ));

        let failed = translator.event(&event(
            "turn/end",
            6,
            json!({
                "turn": 2,
                "reason": { "kind": "error", "error": { "message": "boom", "code": "E_BOOM" } },
            }),
        ));
        match &parsed(&failed)[0] {
            AgentEvent::ExecutionFailed { message, .. } => assert!(message.contains("boom")),
            other => panic!("expected failure, got {other:?}"),
        }

        let aborted = translator.event(&event(
            "turn/end",
            7,
            json!({ "turn": 3, "reason": { "kind": "aborted", "reason": { "kind": "user" } } }),
        ));
        assert!(matches!(
            parsed(&aborted)[0],
            AgentEvent::Execution {
                outcome: vela_core::event::ExecutionOutcome::Interrupted,
                ..
            }
        ));
    }

    #[test]
    fn retry_title_and_todos_translate() {
        let mut translator = Translator::new("s1");
        let retry = translator.event(&event(
            "llm/retry",
            1,
            json!({
                "turn": 1, "step": 1, "retry": 2, "delayMs": 500,
                "failure": { "message": "rate limited" },
            }),
        ));
        match &parsed(&retry)[0] {
            AgentEvent::RetryScheduled {
                attempt, message, next, ..
            } => {
                assert_eq!(*attempt, 2);
                assert!(message.contains("rate limited"));
                assert_eq!(*next, Some(1_501));
            }
            other => panic!("expected retry, got {other:?}"),
        }

        let title = translator.event(&event(
            "session/title",
            2,
            json!({ "title": "Fix the build" }),
        ));
        match &parsed(&title)[0] {
            AgentEvent::SessionRenamed { id, title, .. } => {
                assert_eq!(id, "s1");
                assert_eq!(title, "Fix the build");
            }
            other => panic!("expected rename, got {other:?}"),
        }

        let todos = translator.event(&event(
            "todo/write",
            3,
            json!({ "todos": [{ "content": "one", "status": "in_progress" }] }),
        ));
        match &parsed(&todos)[0] {
            AgentEvent::TodoUpdated { todos, .. } => {
                assert_eq!(todos.len(), 1);
                assert_eq!(todos[0].content, "one");
                assert_eq!(todos[0].status, "in_progress");
            }
            other => panic!("expected todos, got {other:?}"),
        }
    }

    #[test]
    fn assistant_stream_chunks_are_expanded_to_live_deltas() {
        let mut translator = Translator::new("s1");
        assert!(
            translator
                .assistant_stream(&AssistantStreamFrame::Start {
                    attempt_id: "a1".into(),
                    revision: 1,
                    started_after_seq: 0,
                    turn: 1,
                    step: 2,
                })
                .is_empty()
        );
        let text = translator.assistant_stream(&AssistantStreamFrame::Chunk {
            attempt_id: "a1".into(),
            revision: 1,
            index: 0,
            time: 10,
            chunk: json!({ "type": "text-delta", "index": 0, "text": "hi" }),
        });
        match &parsed(&text)[0] {
            AgentEvent::TextDelta {
                message_id,
                delta,
                ..
            } => {
                assert_eq!(message_id, &step_message_id("s1", 1, 2));
                assert_eq!(delta, "hi");
            }
            other => panic!("expected text delta, got {other:?}"),
        }
        let tool = translator.assistant_stream(&AssistantStreamFrame::Chunk {
            attempt_id: "a1".into(),
            revision: 1,
            index: 1,
            time: 11,
            chunk: json!({
                "type": "tool-call-delta", "index": 1, "id": "call-1",
                "name": "bash", "argumentsDelta": "{\"command\":",
            }),
        });
        assert_eq!(tool.len(), 2, "started + delta");
        let types = tool
            .iter()
            .map(|frame| frame["type"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            types,
            vec!["session.tool.input.started", "session.tool.input.delta"]
        );
        assert!(
            translator
                .assistant_stream(&AssistantStreamFrame::End {
                    attempt_id: "a1".into(),
                    revision: 1,
                    index: 2,
                    outcome: crate::types::AssistantStreamOutcome::Unknown,
                })
                .is_empty()
        );
    }

    #[test]
    fn reconnect_snapshot_deduplicates_seen_sequences() {
        let mut translator = Translator::new("s1");
        let first = translator.event(&event(
            "user/message",
            1,
            json!({ "id": "m1", "content": [{ "type": "text", "text": "hello" }] }),
        ));
        assert_eq!(first.len(), 1);
        let replay = translator.event(&event(
            "user/message",
            1,
            json!({ "id": "m1", "content": [{ "type": "text", "text": "hello" }] }),
        ));
        assert!(replay.is_empty());
        let next = translator.event(&event(
            "user/message",
            2,
            json!({ "id": "m2", "content": [{ "type": "text", "text": "again" }] }),
        ));
        assert_eq!(next.len(), 1);
    }

    #[test]
    fn history_projection_builds_messages_and_tool_parts() {
        let events = vec![
            event(
                "user/message",
                0,
                json!({ "id": "m-user", "content": [{ "type": "text", "text": "go" }] }),
            ),
            event(
                "tool/call",
                1,
                json!({
                    "turn": 1, "step": 1, "callId": "call-1", "name": "bash",
                    "arguments": "{\"command\":\"ls\"}",
                }),
            ),
            event(
                "assistant/message",
                2,
                json!({
                    "turn": 1, "step": 1,
                    "message": {
                        "id": "m-a", "role": "assistant",
                        "content": [
                            { "type": "text", "text": "done" },
                            { "type": "tool-call", "id": "call-1", "name": "bash", "arguments": "{\"command\":\"ls\"}" },
                        ],
                        "source": { "kind": "model", "provider": "deepseek", "model": "flash" },
                    },
                    "usage": { "inputTokens": 7, "outputTokens": 3 },
                }),
            ),
            event(
                "tool/result",
                3,
                json!({
                    "turn": 1, "step": 1,
                    "message": {
                        "id": "m-t", "role": "tool", "toolCallId": "call-1",
                        "content": [{ "type": "text", "text": "file.txt" }],
                    },
                }),
            ),
            event("turn/end", 4, json!({ "turn": 1, "reason": { "kind": "completed" } })),
        ];
        let value = messages_from_events("s1", &events);
        let messages = vela_core::transcript::Transcript::from_messages_json(&value);
        assert_eq!(messages.messages().len(), 2, "user + one assistant step");
        let assistant = &messages.messages()[1];
        assert_eq!(assistant.id, step_message_id("s1", 1, 1));
        assert_eq!(assistant.parts.len(), 2, "text + tool card");
        assert!(assistant.usage.is_some());
        match &assistant.parts[1].kind {
            vela_core::transcript::PartKind::Tool(tool) => {
                assert_eq!(tool.call_id, "call-1");
                assert_eq!(tool.output, "file.txt");
            }
            other => panic!("expected tool part, got {other:?}"),
        }

        let usage = usage_from_events(&events);
        assert_eq!(usage.input_tokens, 7);
        assert_eq!(usage.output_tokens, 3);
        assert_eq!(usage.cost, 0.0);
    }

    #[test]
    fn selected_model_reads_the_latest_durable_selection() {
        let events = vec![
            event(
                "model/selection",
                0,
                json!({ "provider": "a", "model": "one" }),
            ),
            event(
                "model/selection",
                1,
                json!({ "provider": "b", "model": "two", "reasoningEffort": "high" }),
            ),
        ];
        assert_eq!(
            selected_model_selection(&events),
            Some(("b".into(), "two".into(), Some("high".into())))
        );
    }
}
