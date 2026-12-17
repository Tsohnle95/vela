//! Delegated-agent records embedded in transcript text.
//!
//! OpenCode emits both `<subagent ...>` completion tags and older
//! `agent=...`/`prompt=...` notices. Vela turns a resolvable record into the
//! same clickable card shape as a task tool so a child session can be reopened.

use vela_core::session::SessionSummary;
use vela_core::transcript::{Block, BlockKind, ToolStatus};
use vela_opencode::client::AgentInfo;

/// Walk `parent_id` links to the top-level conversation for `session`.
/// Missing summaries and cycles stop at the last resolvable id.
pub(crate) fn root_session_id(sessions: &[SessionSummary], session: &str) -> String {
    let mut current = session.to_owned();
    let mut seen = std::collections::HashSet::new();
    while seen.insert(current.clone()) {
        let Some(parent) = sessions
            .iter()
            .find(|candidate| candidate.id == current)
            .and_then(|candidate| candidate.parent_id.clone())
        else {
            break;
        };
        if parent.is_empty() || parent == current {
            break;
        }
        current = parent;
    }
    current
}

/// Immediate child sessions of `root`, newest first with a stable id tie-break.
pub(crate) fn session_children(sessions: &[SessionSummary], root: &str) -> Vec<SessionSummary> {
    let mut children = sessions
        .iter()
        .filter(|session| session.parent_id.as_deref() == Some(root))
        .cloned()
        .collect::<Vec<_>>();
    children.sort_by(|left, right| {
        right
            .updated_at
            .cmp(&left.updated_at)
            .then_with(|| left.id.cmp(&right.id))
    });
    children
}

/// Environment section shown at the top of the subagent switcher menu.
/// Returns the workspace basename and a home-abbreviated directory path.
pub(crate) fn environment_label(
    directory: &str,
    home: Option<&str>,
) -> (String, String) {
    let cleaned = directory.trim_end_matches(['/', '\\']);
    let name = if cleaned.is_empty() {
        "Workspace".to_owned()
    } else {
        cleaned
            .rsplit(['/', '\\'])
            .find(|part| !part.is_empty())
            .unwrap_or(cleaned)
            .to_owned()
    };
    let home = home.map(|home| home.trim_end_matches(['/', '\\']));
    let path = match home {
        Some(home) if !home.is_empty() && cleaned == home => "~".to_owned(),
        Some(home)
            if !home.is_empty()
                && cleaned
                    .strip_prefix(home)
                    .is_some_and(|rest| rest.starts_with('/')) =>
        {
            format!(
                "~{}",
                cleaned.strip_prefix(home).unwrap_or_default()
            )
        }
        _ => cleaned.to_owned(),
    };
    (name, path)
}

/// Compact elapsed duration (`24s`, `1m 05s`, `1h 02m`) shared by the rows
/// and the hover-tooltip duration.
pub(crate) fn format_subagent_duration(duration_ms: i64) -> String {
    let seconds = (duration_ms.max(0) / 1000) as u64;
    let hours = seconds / 3600;
    let minutes = (seconds % 3600) / 60;
    let secs = seconds % 60;
    if hours > 0 {
        format!("{hours}h {minutes:02}m")
    } else if minutes > 0 {
        format!("{minutes}m {secs:02}s")
    } else {
        format!("{secs}s")
    }
}

/// Compact token figure matching the tooltip badge (`92.1K`, `1.4M`).
pub(crate) fn format_subagent_tokens(value: u64) -> String {
    if value >= 1_000_000 {
        let scaled = value as f64 / 1_000_000.;
        if value >= 10_000_000 {
            format!("{scaled:.0}M")
        } else {
            format!("{scaled:.1}M")
        }
    } else if value >= 1_000 {
        let scaled = value as f64 / 1_000.;
        if value >= 100_000 {
            format!("{scaled:.0}K")
        } else {
            format!("{scaled:.1}K")
        }
    } else {
        value.to_string()
    }
}

/// Right-aligned metadata in a subagent row: live elapsed time while working,
/// or relative age for a settled child.
pub(crate) fn subagent_status_meta(running: bool, timestamp_ms: i64, now_ms: i64) -> String {
    if timestamp_ms <= 0 {
        return String::new();
    }
    let elapsed = (now_ms - timestamp_ms).max(0);
    if running {
        return format_subagent_duration(elapsed);
    }
    let seconds = (elapsed / 1000) as u64;
    if seconds < 60 {
        format!("{seconds}s ago")
    } else if seconds < 3600 {
        format!("{}m ago", seconds / 60)
    } else if seconds < 86_400 {
        format!("{}h ago", seconds / 3600)
    } else {
        format!("{}d ago", seconds / 86_400)
    }
}

/// Duration recorded for a child's task tool or subagent tag in `blocks`.
pub(crate) fn subagent_duration_ms(
    blocks: &[Block],
    child_id: &str,
    now_ms: i64,
) -> Option<i64> {
    for block in blocks {
        let matches = match block.kind {
            BlockKind::Tool => {
                block.child_session_id.as_deref() == Some(child_id)
                    && (is_task_tool(&block.detail) || block.child_session_id.is_some())
            }
            BlockKind::System => parse_tag(&block.text)
                .is_some_and(|reference| reference.id == child_id),
            _ => false,
        };
        if !matches || block.created_at <= 0 {
            continue;
        }
        let end = block
            .completed_at
            .filter(|completed| *completed > 0)
            .unwrap_or(now_ms);
        let duration = end.saturating_sub(block.created_at);
        if duration > 0 {
            return Some(duration);
        }
    }
    None
}

/// Fallback duration from a child transcript's first start to its last end.
pub(crate) fn transcript_duration_ms(blocks: &[Block]) -> Option<i64> {
    let mut start = i64::MAX;
    let mut end = i64::MIN;
    for block in blocks {
        if block.created_at <= 0 {
            continue;
        }
        start = start.min(block.created_at);
        end = end.max(
            block
                .completed_at
                .filter(|completed| *completed > 0)
                .unwrap_or(block.created_at),
        );
    }
    (start < end).then_some(end - start)
}

/// Status wording in the hover tooltip (`completed · continuable`).
pub(crate) fn subagent_status_line(running: bool, failed: bool) -> &'static str {
    if failed {
        "failed · continuable"
    } else if running {
        "working · continuable"
    } else {
        "completed · continuable"
    }
}

/// Whether a specific child row in the switcher is still working.
pub(crate) fn child_processing(
    blocks: &[Block],
    child_id: &str,
    active_session: &str,
    active_busy: bool,
    view_busy: bool,
    panel_busy: bool,
) -> bool {
    if view_busy || panel_busy {
        return true;
    }
    if active_session == child_id && active_busy {
        return true;
    }
    blocks.iter().any(|block| match block.kind {
        BlockKind::Tool => {
            block.child_session_id.as_deref() == Some(child_id)
                && matches!(block.status, ToolStatus::Running | ToolStatus::Streaming)
        }
        BlockKind::System => parse_tag(&block.text).is_some_and(|reference| {
            reference.id == child_id
                && (reference.state.is_empty()
                    || reference.state.eq_ignore_ascii_case("running"))
        }),
        _ => false,
    })
}

/// Whether the subagent switcher should animate its perimeter spinner.
/// Only active subagent work counts: a busy child session, a busy active child
/// conversation, a running delegated task tool row, or a running subagent tag.
/// A busy parent conversation by itself never animates the pill, even when it
/// has a historical list of child sessions.
pub(crate) fn subagent_processing(
    blocks: &[Block],
    active_is_child: bool,
    active_busy: bool,
    child_busy: bool,
) -> bool {
    if child_busy || (active_is_child && active_busy) {
        return true;
    }
    blocks.iter().any(|block| match block.kind {
        BlockKind::Tool => {
            (is_task_tool(&block.detail) || block.child_session_id.is_some())
                && matches!(block.status, ToolStatus::Running | ToolStatus::Streaming)
        }
        BlockKind::System => parse_tag(&block.text).is_some_and(|reference| {
            reference.state.is_empty() || reference.state.eq_ignore_ascii_case("running")
        }),
        _ => false,
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SubagentRef {
    pub id: String,
    pub agent: String,
    pub description: String,
    pub state: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ToolDispatch {
    pub agent: String,
    pub description: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Tone {
    Working,
    Complete,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Card {
    pub child_id: String,
    pub title: String,
    pub agent: String,
    pub description: String,
    pub state: String,
    pub tone: Tone,
}

fn attribute(attributes: &str, name: &str) -> String {
    let lower = attributes.to_ascii_lowercase();
    let needle = format!("{}=\"", name.to_ascii_lowercase());
    let Some(start) = lower.find(&needle).map(|index| index + needle.len()) else {
        return String::new();
    };
    let Some(length) = attributes[start..].find('"') else {
        return String::new();
    };
    attributes[start..start + length].to_string()
}

/// Parse the current `<subagent id="..." agent="..." ...>` record.
pub(crate) fn parse_tag(text: &str) -> Option<SubagentRef> {
    let lower = text.to_ascii_lowercase();
    let start = lower.find("<subagent")?;
    let after = start + "<subagent".len();
    let boundary = text[after..].chars().next()?;
    if !(boundary.is_whitespace() || boundary == '>' || boundary == '/') {
        return None;
    }
    let close = text[after..].find('>')? + after;
    let id = attribute(&text[after..close], "id");
    if id.is_empty() {
        return None;
    }
    let attributes = &text[after..close];
    Some(SubagentRef {
        id,
        agent: attribute(attributes, "agent"),
        description: attribute(attributes, "description"),
        state: attribute(attributes, "state"),
    })
}

/// Parse the legacy two-line `agent=...` / `prompt=...` dispatch notice.
pub(crate) fn parse_legacy(text: &str) -> Option<SubagentRef> {
    let mut agent = String::new();
    let mut prompt = String::new();
    for line in text.lines() {
        let line = line.trim_start();
        if agent.is_empty()
            && let Some(value) = assignment(line, "agent")
        {
            agent = value
                .split_whitespace()
                .next()
                .unwrap_or_default()
                .to_string();
            continue;
        }
        if prompt.is_empty()
            && let Some(value) = assignment(line, "prompt")
        {
            prompt = value.trim().to_string();
        }
    }
    if agent.is_empty() {
        return None;
    }
    Some(SubagentRef {
        id: String::new(),
        agent,
        description: prompt,
        state: String::new(),
    })
}

fn assignment<'a>(line: &'a str, name: &str) -> Option<&'a str> {
    let rest = line.get(..name.len())?;
    if !rest.eq_ignore_ascii_case(name) {
        return None;
    }
    let rest = line[name.len()..].trim_start();
    rest.strip_prefix('=').map(str::trim_start)
}

pub(crate) fn parse(text: &str) -> Option<SubagentRef> {
    parse_tag(text).or_else(|| parse_legacy(text))
}

fn dispatch_signature(agent: &str, description: &str) -> Option<String> {
    let agent = agent.trim().to_ascii_lowercase();
    let description = description
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase();
    if agent.is_empty() && description.is_empty() {
        None
    } else {
        Some(format!("dispatch:{agent}:{description}"))
    }
}

pub(crate) fn ref_dispatch_signature(reference: &SubagentRef) -> Option<String> {
    dispatch_signature(&reference.agent, &reference.description)
}

pub(crate) fn is_task_tool(name: &str) -> bool {
    let key = name
        .to_ascii_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect::<String>();
    key == "task" || key == "subagent"
}

/// A task tool's requested agent and the human description used for child
/// session matching.
pub(crate) fn tool_dispatch(name: &str, input: &str) -> Option<ToolDispatch> {
    if !is_task_tool(name) {
        return None;
    }
    let input = serde_json::from_str::<serde_json::Value>(input).ok()?;
    let text = |names: &[&str]| {
        names
            .iter()
            .find_map(|name| input.get(*name).and_then(serde_json::Value::as_str))
            .unwrap_or("")
    };
    let agent = text(&["agent", "subagent_type"]).to_string();
    let description = text(&["description"]);
    let description = if description.is_empty() {
        text(&["prompt"]).trim().to_string()
    } else {
        description.to_string()
    };
    Some(ToolDispatch { agent, description })
}

/// A `task`/`subagent` tool's dispatch identity, used to collapse the generic
/// tool row and its later synthetic completion record into one card.
pub(crate) fn tool_dispatch_signature(name: &str, input: &str) -> Option<String> {
    let dispatch = tool_dispatch(name, input)?;
    dispatch_signature(&dispatch.agent, &dispatch.description)
}

/// Apply a synthetic completion state to an existing task tool snapshot.
pub(crate) fn settled_status(current: ToolStatus, state: &str) -> ToolStatus {
    match state.to_ascii_lowercase().as_str() {
        "failed" | "error" | "cancelled" => ToolStatus::Failed,
        "complete" | "completed" | "success" => ToolStatus::Success,
        _ => current,
    }
}

/// Build the card for a non-synthetic task tool. The card still renders when
/// no child session can be resolved; it is just not clickable, matching Vela.
pub(crate) fn tool_card(
    explicit_child: &str,
    name: &str,
    input: &str,
    status: ToolStatus,
    sessions: &[SessionSummary],
    agents: &[AgentInfo],
    parent: &str,
) -> Option<Card> {
    let dispatch = tool_dispatch(name, input)?;
    let child_id = if explicit_child.is_empty() {
        match_child(sessions, parent, &dispatch.agent, &dispatch.description)
    } else {
        explicit_child.to_string()
    };
    let resolved = sessions.iter().find(|session| session.id == child_id);
    let requested = configured_agent(agents, &dispatch.agent)
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| dispatch.agent.clone());
    let agent = requested;
    let title = resolved
        .map(|session| session.title.trim())
        .filter(|title| !title.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            if agent.is_empty() {
                "Subagent".into()
            } else {
                title_case(&agent)
            }
        });
    let description = if dispatch.description.is_empty() {
        child_id.clone()
    } else {
        dispatch.description
    };
    let (state, tone) = match status {
        ToolStatus::Running | ToolStatus::Streaming => ("running", Tone::Working),
        ToolStatus::Failed => ("failed", Tone::Failed),
        _ => ("completed", Tone::Complete),
    };
    Some(Card {
        child_id,
        title,
        agent: if agent.is_empty() {
            "Agent".into()
        } else {
            agent
        },
        description,
        state: state.into(),
        tone,
    })
}

/// Source's internal system reminders are prompt scaffolding, never transcript
/// content. Hide them before they become rows.
pub(crate) fn is_internal_reminder(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    let Some(start) = lower.find("<system-reminder") else {
        return false;
    };
    let after = start + "<system-reminder".len();
    let boundary = text[after..].chars().next();
    if !boundary.is_some_and(|c| c.is_whitespace() || c == '>') {
        return false;
    }
    let Some(close) = text[after..].find('>') else {
        return false;
    };
    lower[after + close + 1..].contains("</system-reminder>")
}

fn match_child(
    sessions: &[SessionSummary],
    parent: &str,
    agent: &str,
    description: &str,
) -> String {
    if parent.is_empty() {
        return String::new();
    }
    let mut candidates = sessions
        .iter()
        .filter(|session| session.parent_id.as_deref() == Some(parent))
        .collect::<Vec<_>>();
    if !description.is_empty() {
        let described = candidates
            .iter()
            .copied()
            .filter(|session| session.title.starts_with(description))
            .collect::<Vec<_>>();
        if !described.is_empty() {
            candidates = described;
        } else if agent.is_empty() {
            return String::new();
        }
    }
    if !agent.is_empty() {
        let key = agent.to_ascii_lowercase();
        let mention = format!("@{agent}");
        let by_agent = candidates
            .iter()
            .copied()
            .filter(|session| {
                session
                    .agent
                    .as_deref()
                    .is_some_and(|name| name.to_ascii_lowercase() == key)
                    || session.title.contains(&mention)
            })
            .collect::<Vec<_>>();
        if by_agent.is_empty() {
            return String::new();
        }
        candidates = by_agent;
    }
    // A description/agent is a hint, not a dispatch ID. Choosing the newest
    // updated session makes an unresolved row switch children as parallel
    // workers finish. Wait for explicit metadata when the hint is ambiguous.
    match candidates.as_slice() {
        [session] => session.id.clone(),
        _ => String::new(),
    }
}

/// Explicit ids always resolve; legacy notices match a child under the active
/// parent by description and agent only when that identifies a unique child.
pub(crate) fn child_id(
    reference: &SubagentRef,
    sessions: &[SessionSummary],
    parent: &str,
) -> String {
    if !reference.id.is_empty() {
        return reference.id.clone();
    }
    let description = reference.description.chars().take(60).collect::<String>();
    match_child(sessions, parent, &reference.agent, &description)
}

fn title_case(value: &str) -> String {
    let mut chars = value.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

fn configured_agent(agents: &[AgentInfo], name: &str) -> Option<String> {
    if name.is_empty() {
        return None;
    }
    let key = name.to_ascii_lowercase();
    agents
        .iter()
        .find(|agent| {
            agent.id.to_ascii_lowercase() == key || agent.name.to_ascii_lowercase() == key
        })
        .map(|agent| agent.name.clone())
}

/// Build the delegated-agent card for a resolvable record. Unresolved records
/// stay in the ordinary session-event presentation, matching Vela.
pub(crate) fn card(
    reference: &SubagentRef,
    sessions: &[SessionSummary],
    agents: &[AgentInfo],
    parent: &str,
) -> Option<Card> {
    let child_id = child_id(reference, sessions, parent);
    if child_id.is_empty() {
        return None;
    }
    let resolved = sessions.iter().find(|session| session.id == child_id);
    let agent = resolved
        .and_then(|session| session.agent.as_deref())
        .and_then(|name| configured_agent(agents, name))
        .or_else(|| configured_agent(agents, &reference.agent))
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| reference.agent.clone());
    let title = resolved
        .map(|session| session.title.trim())
        .filter(|title| !title.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            if !reference.id.is_empty() {
                if reference.description.is_empty() {
                    "Subagent".into()
                } else {
                    reference.description.clone()
                }
            } else if agent.is_empty() {
                "Subagent".into()
            } else {
                title_case(&agent)
            }
        });
    let description = if reference.description.chars().count() > 100 {
        format!(
            "{}…",
            reference.description.chars().take(100).collect::<String>()
        )
    } else {
        reference.description.clone()
    };
    let state = if reference.state.is_empty() {
        "running".into()
    } else {
        reference.state.clone()
    };
    let lower = state.to_ascii_lowercase();
    let tone = if lower == "error" || lower == "cancelled" || lower == "failed" {
        Tone::Failed
    } else if lower.is_empty() || lower == "running" {
        Tone::Working
    } else {
        Tone::Complete
    };
    Some(Card {
        child_id,
        title,
        agent: if agent.is_empty() {
            "Agent".into()
        } else {
            agent
        },
        description,
        state,
        tone,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(id: &str, title: &str, agent: Option<&str>, updated: i64) -> SessionSummary {
        SessionSummary {
            id: id.into(),
            title: title.into(),
            directory: "/workspace".into(),
            updated_at: updated,
            parent_id: Some("parent".into()),
            agent: agent.map(str::to_string),
            runtime: vela_core::runtime::RuntimeId::OpenCode,
        }
    }

    #[test]
    fn tag_parsing_requires_an_id_and_reads_case_insensitive_attributes() {
        let tag = parse_tag(
            "<SUBAGENT ID=\"ses_child\" Agent=\"build\" description=\"Run the tests\" state=\"completed\">\n</SUBAGENT>",
        )
        .unwrap();
        assert_eq!(
            tag,
            SubagentRef {
                id: "ses_child".into(),
                agent: "build".into(),
                description: "Run the tests".into(),
                state: "completed".into(),
            }
        );
        assert!(parse_tag("<subagent agent=\"build\"></subagent>").is_none());
        assert!(parse_tag("<subagents id=\"ses\">").is_none());
    }

    #[test]
    fn legacy_dispatch_parses_agent_and_prompt_lines() {
        let legacy =
            parse_legacy("agent=build\r\nprompt=Run the test suite and report failures\r\n")
                .unwrap();
        assert_eq!(legacy.agent, "build");
        assert_eq!(legacy.description, "Run the test suite and report failures");
        assert_eq!(legacy.id, "");
        assert!(parse_legacy("prompt=Missing agent").is_none());
    }

    #[test]
    fn explicit_child_ids_win_over_session_matching() {
        let reference = SubagentRef {
            id: "ses_explicit".into(),
            agent: String::new(),
            description: String::new(),
            state: String::new(),
        };
        assert_eq!(
            child_id(
                &reference,
                &[session("ses_other", "Other", None, 5)],
                "parent"
            ),
            "ses_explicit"
        );
    }

    #[test]
    fn legacy_child_matching_filters_parent_description_and_agent() {
        let reference = SubagentRef {
            id: String::new(),
            agent: "build".into(),
            description: "Run the tests".into(),
            state: String::new(),
        };
        let sessions = vec![
            session("older", "Run the tests first", Some("build"), 100),
            session("newer", "Run the tests again", Some("build"), 200),
            session("wrong-agent", "Run the tests", Some("plan"), 300),
            SessionSummary {
                parent_id: Some("elsewhere".into()),
                ..session("foreign", "Run the tests", Some("build"), 400)
            },
        ];
        assert_eq!(child_id(&reference, &sessions, "parent"), "");
        assert_eq!(child_id(&reference, &sessions[..1], "parent"), "older");
        assert_eq!(child_id(&reference, &sessions, ""), "");
        let unknown = SubagentRef {
            agent: "review".into(),
            ..reference
        };
        assert_eq!(child_id(&unknown, &sessions, "parent"), "");
    }

    #[test]
    fn dispatch_signatures_match_tool_inputs_to_completion_records() {
        let reference = SubagentRef {
            id: "ses_child".into(),
            agent: "Build".into(),
            description: "Run   the tests".into(),
            state: "completed".into(),
        };
        let signature = ref_dispatch_signature(&reference).unwrap();
        assert_eq!(
            tool_dispatch_signature(
                "subagent",
                r#"{"agent":"build","description":"Run the tests"}"#
            )
            .as_deref(),
            Some(signature.as_str())
        );
        assert_eq!(
            tool_dispatch_signature(
                "task",
                r#"{"subagent_type":"build","prompt":"Run   the tests"}"#
            )
            .as_deref(),
            Some(signature.as_str())
        );
        assert!(tool_dispatch_signature("bash", r#"{"agent":"build"}"#).is_none());
        assert!(tool_dispatch_signature("task", "{").is_none());
    }

    #[test]
    fn ambiguous_parallel_children_do_not_change_target_on_completion() {
        let mut sessions = vec![
            session("first", "Inspect parser", Some("build"), 10),
            session("second", "Inspect parser", Some("build"), 20),
        ];
        let reference = SubagentRef {
            id: String::new(),
            agent: "build".into(),
            description: "Inspect parser".into(),
            state: "running".into(),
        };
        assert!(child_id(&reference, &sessions, "parent").is_empty());
        sessions[0].updated_at = 500;
        assert!(child_id(&reference, &sessions, "parent").is_empty());
        let explicit = SubagentRef {
            id: "second".into(),
            ..reference
        };
        assert_eq!(child_id(&explicit, &sessions, "parent"), "second");
    }

    #[test]
    fn task_tool_cards_prefer_metadata_and_fall_back_to_child_matching() {
        let agents = vec![
            AgentInfo {
                id: "build".into(),
                name: "Builder".into(),
            },
            AgentInfo {
                id: "review".into(),
                name: "Reviewer".into(),
            },
        ];
        let sessions = vec![
            session("ses_meta", "Metadata child", Some("review"), 10),
            session("ses_match", "Run the tests now", Some("build"), 20),
        ];
        let by_metadata = tool_card(
            "ses_meta",
            "task",
            r#"{"agent":"build","description":"Run the tests"}"#,
            ToolStatus::Running,
            &sessions,
            &agents,
            "parent",
        )
        .unwrap();
        assert_eq!(by_metadata.child_id, "ses_meta");
        assert_eq!(by_metadata.title, "Metadata child");
        assert_eq!(by_metadata.agent, "Builder");
        assert_eq!(by_metadata.tone, Tone::Working);

        let by_match = tool_card(
            "",
            "subagent",
            r#"{"subagent_type":"build","prompt":"Run the tests"}"#,
            ToolStatus::Success,
            &sessions,
            &agents,
            "parent",
        )
        .unwrap();
        assert_eq!(by_match.child_id, "ses_match");
        assert_eq!(by_match.title, "Run the tests now");
        assert_eq!(by_match.description, "Run the tests");
        assert_eq!(by_match.tone, Tone::Complete);
    }

    #[test]
    fn task_tool_cards_without_a_child_stay_visible_but_unlinked() {
        let card = tool_card(
            "",
            "task",
            r#"{"agent":"build","description":"Unknown child"}"#,
            ToolStatus::Failed,
            &[],
            &[],
            "parent",
        )
        .unwrap();
        assert_eq!(card.child_id, "");
        assert_eq!(card.title, "Build");
        assert_eq!(card.description, "Unknown child");
        assert_eq!(card.tone, Tone::Failed);
        assert!(
            tool_card(
                "",
                "bash",
                r#"{"command":"pwd"}"#,
                ToolStatus::Running,
                &[],
                &[],
                "parent"
            )
            .is_none()
        );
    }

    #[test]
    fn settled_task_status_prefers_terminal_synthetic_states() {
        assert_eq!(
            settled_status(ToolStatus::Running, "completed"),
            ToolStatus::Success
        );
        assert_eq!(
            settled_status(ToolStatus::Running, "cancelled"),
            ToolStatus::Failed
        );
        assert_eq!(
            settled_status(ToolStatus::Success, "running"),
            ToolStatus::Success
        );
    }

    #[test]
    fn card_prefers_resolved_titles_and_configured_agent_names() {
        let reference = SubagentRef {
            id: "ses_child".into(),
            agent: "build".into(),
            description: "Inspect the renderer".into(),
            state: "completed".into(),
        };
        let agents = vec![AgentInfo {
            id: "build".into(),
            name: "Builder".into(),
        }];
        let resolved_card = card(
            &reference,
            &[session(
                "ses_child",
                "Inspect the renderer",
                Some("build"),
                1,
            )],
            &agents,
            "parent",
        )
        .unwrap();
        assert_eq!(resolved_card.title, "Inspect the renderer");
        assert_eq!(resolved_card.agent, "Builder");
        assert_eq!(resolved_card.description, "Inspect the renderer");
        assert_eq!(resolved_card.tone, Tone::Complete);

        let stale = card(&reference, &[], &agents, "parent").unwrap();
        assert_eq!(stale.title, "Inspect the renderer");
        assert_eq!(stale.agent, "Builder");
        assert_eq!(stale.state, "completed");
    }

    #[test]
    fn unresolved_records_do_not_become_cards() {
        let reference = SubagentRef {
            id: String::new(),
            agent: "build".into(),
            description: "Unknown child".into(),
            state: String::new(),
        };
        assert!(card(&reference, &[], &[], "parent").is_none());
    }

    #[test]
    fn internal_system_reminders_are_hidden() {
        assert!(is_internal_reminder(
            "<system-reminder>\nprivate context\n</system-reminder>"
        ));
        assert!(is_internal_reminder(
            "<SYSTEM-REMINDER source=\"x\">\nprivate\n</SYSTEM-REMINDER>"
        ));
        assert!(!is_internal_reminder("<system-reminder>unterminated"));
        assert!(!is_internal_reminder(
            "<system-reminders>no</system-reminders>"
        ));
        assert!(!is_internal_reminder("ordinary text"));
    }

    #[test]
    fn subagent_family_resolves_root_and_sorted_children() {
        let root = SessionSummary {
            parent_id: None,
            ..session("root", "Root", None, 1)
        };
        let first = SessionSummary {
            parent_id: Some("root".into()),
            ..session("older", "Older", Some("build"), 10)
        };
        let second = SessionSummary {
            parent_id: Some("root".into()),
            ..session("newer", "Newer", Some("review"), 20)
        };
        let grandchild = SessionSummary {
            parent_id: Some("older".into()),
            ..session("grandchild", "Grandchild", Some("build"), 30)
        };
        let sessions = vec![root, first, second, grandchild];
        assert_eq!(root_session_id(&sessions, "grandchild"), "root");
        assert_eq!(root_session_id(&sessions, "root"), "root");
        assert_eq!(root_session_id(&sessions, "missing"), "missing");
        let children = session_children(&sessions, "root");
        assert_eq!(
            children
                .iter()
                .map(|child| child.id.as_str())
                .collect::<Vec<_>>(),
            ["newer", "older"]
        );
    }

    #[test]
    fn environment_label_abbreviates_home_and_keeps_basename() {
        assert_eq!(
            environment_label("/Users/me/code-repositories/parakeet-keyboard", Some("/Users/me")),
            (
                "parakeet-keyboard".to_owned(),
                "~/code-repositories/parakeet-keyboard".to_owned()
            )
        );
        assert_eq!(
            environment_label("/Users/me/", Some("/Users/me")),
            ("me".to_owned(), "~".to_owned())
        );
        assert_eq!(
            environment_label("/workspace", Some("/Users/me")),
            ("workspace".to_owned(), "/workspace".to_owned())
        );
        assert_eq!(
            environment_label("", None),
            ("Workspace".to_owned(), String::new())
        );
    }

    #[test]
    fn subagent_status_meta_formats_working_elapsed_and_settled_age() {
        let now = 1_000_000_000_i64;
        assert_eq!(subagent_status_meta(true, now - 22_000, now), "22s");
        assert_eq!(subagent_status_meta(true, now - 65_000, now), "1m 05s");
        assert_eq!(subagent_status_meta(false, now - 60_000, now), "1m ago");
        assert_eq!(subagent_status_meta(false, now - 3_600_000, now), "1h ago");
        assert_eq!(subagent_status_meta(false, now - 86_400_000, now), "1d ago");
        assert_eq!(subagent_status_meta(true, 0, now), "");
    }

    #[test]
    fn tooltip_tokens_and_durations_use_compact_labels() {
        assert_eq!(format_subagent_tokens(999), "999");
        assert_eq!(format_subagent_tokens(92_100), "92.1K");
        assert_eq!(format_subagent_tokens(250_000), "250K");
        assert_eq!(format_subagent_tokens(1_400_000), "1.4M");
        assert_eq!(format_subagent_duration(24_000), "24s");
        assert_eq!(format_subagent_duration(65_000), "1m 05s");
        assert_eq!(format_subagent_duration(3_725_000), "1h 02m");
        assert_eq!(subagent_status_line(false, false), "completed · continuable");
        assert_eq!(subagent_status_line(true, false), "working · continuable");
        assert_eq!(subagent_status_line(false, true), "failed · continuable");
    }

    #[test]
    fn child_duration_reads_task_blocks_and_transcript_spans() {
        let mut tool = Block {
            id: "tool".into(),
            message_id: "msg".into(),
            part_id: "part".into(),
            kind: BlockKind::Tool,
            text: "".into(),
            detail: "task".into(),
            output: "".into(),
            progress: "".into(),
            interrupted: false,
            status: ToolStatus::Success,
            streaming: false,
            agent: None,
            model: None,
            created_at: 10_000,
            completed_at: Some(34_000),
            child_session_id: Some("child".into()),
            files: Vec::new(),
            sub_calls: Vec::new(),
            attachments: Vec::new(),
        };
        assert_eq!(
            subagent_duration_ms(&[tool.clone()], "child", 100_000),
            Some(24_000)
        );
        assert_eq!(subagent_duration_ms(&[tool.clone()], "other", 100_000), None);
        tool.completed_at = None;
        tool.status = ToolStatus::Running;
        assert_eq!(
            subagent_duration_ms(&[tool], "child", 30_000),
            Some(20_000)
        );
        let first = Block {
            id: "a".into(),
            message_id: "m".into(),
            part_id: "a".into(),
            kind: BlockKind::User,
            text: "hello".into(),
            detail: "".into(),
            output: "".into(),
            progress: "".into(),
            interrupted: false,
            status: ToolStatus::None,
            streaming: false,
            agent: None,
            model: None,
            created_at: 5_000,
            completed_at: None,
            child_session_id: None,
            files: Vec::new(),
            sub_calls: Vec::new(),
            attachments: Vec::new(),
        };
        let mut second = first.clone();
        second.id = "b".into();
        second.created_at = 12_000;
        second.completed_at = Some(29_000);
        assert_eq!(transcript_duration_ms(&[first, second]), Some(24_000));
    }

    #[test]
    fn child_processing_prefers_per_child_phases_and_running_tags() {
        let mut block = Block {
            id: "system".into(),
            message_id: "msg".into(),
            part_id: "part".into(),
            kind: BlockKind::System,
            text: "<subagent id=\"child\" state=\"running\"></subagent>".into(),
            detail: "".into(),
            output: "".into(),
            progress: "".into(),
            interrupted: false,
            status: ToolStatus::None,
            streaming: false,
            agent: None,
            model: None,
            created_at: 0,
            completed_at: None,
            child_session_id: None,
            files: Vec::new(),
            sub_calls: Vec::new(),
            attachments: Vec::new(),
        };
        assert!(child_processing(
            &[block.clone()],
            "child",
            "root",
            false,
            false,
            false
        ));
        assert!(!child_processing(
            &[block.clone()],
            "other",
            "root",
            false,
            false,
            false
        ));
        assert!(child_processing(
            &[],
            "child",
            "child",
            true,
            false,
            false
        ));
        assert!(child_processing(
            &[],
            "child",
            "root",
            false,
            true,
            false
        ));
        assert!(child_processing(
            &[],
            "child",
            "root",
            false,
            false,
            true
        ));
        block.text = "<subagent id=\"child\" state=\"completed\"></subagent>".into();
        assert!(!child_processing(
            &[block],
            "child",
            "root",
            false,
            false,
            false
        ));
    }

    #[test]
    fn subagent_processing_detects_busy_phases_and_running_dispatch() {
        assert!(!subagent_processing(&[], false, false, false));
        assert!(subagent_processing(&[], false, false, true));
        assert!(
            !subagent_processing(&[], false, true, false),
            "a busy parent conversation with historical children is not active subagent work"
        );
        assert!(subagent_processing(&[], true, true, false));
        let mut tool = Block {
            id: "tool".into(),
            message_id: "msg".into(),
            part_id: "part".into(),
            kind: BlockKind::Tool,
            text: "{\"agent\":\"build\",\"description\":\"Work\"}".into(),
            detail: "task".into(),
            output: "".into(),
            progress: "".into(),
            interrupted: false,
            status: ToolStatus::Running,
            streaming: false,
            agent: None,
            model: None,
            created_at: 0,
            completed_at: None,
            child_session_id: None,
            files: Vec::new(),
            sub_calls: Vec::new(),
            attachments: Vec::new(),
        };
        assert!(subagent_processing(&[tool.clone()], false, false, false));
        tool.status = ToolStatus::Success;
        assert!(!subagent_processing(&[tool], false, false, false));
        let running_tag = Block {
            kind: BlockKind::System,
            detail: "".into(),
            text: "<subagent id=\"child\" state=\"running\"></subagent>".into(),
            status: ToolStatus::None,
            ..Block {
                id: "system".into(),
                message_id: "msg".into(),
                part_id: "part".into(),
                kind: BlockKind::System,
                text: "".into(),
                detail: "".into(),
                output: "".into(),
                progress: "".into(),
                interrupted: false,
                status: ToolStatus::None,
                streaming: false,
                agent: None,
                model: None,
                created_at: 0,
                completed_at: None,
                child_session_id: None,
                files: Vec::new(),
                sub_calls: Vec::new(),
                attachments: Vec::new(),
            }
        };
        assert!(subagent_processing(&[running_tag], false, false, false));
    }
}
