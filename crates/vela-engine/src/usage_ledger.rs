//! Durable, Vela-scoped token ledger.
//!
//! The ledger answers "what did this machine spend through Vela?" with rows the
//! runtime reported for assistant messages, never with estimates. Three rules
//! shape it:
//!
//! 1. A row exists only for an assistant message whose `time.created` falls
//!    inside a drive window. Windows are opened by the engine when Vela itself
//!    dispatches a prompt, so OpenCode usage from other clients is excluded.
//! 2. Rows are keyed by `(session_id, message_id)`. Replay, reconnect, or a
//!    re-read after a stream gap updates the same row instead of appending a
//!    second one.
//! 3. There are no stored aggregates. Every total in this module is folded from
//!    the in-memory row set on demand, so a total cannot drift from its rows.
//!
//! A row lands as one `write_all` of its JSON line plus the terminator, on a
//! handle opened with `O_APPEND` semantics. Load repairs a torn tail before
//! anything can append: an unparsable fragment is truncated once, while a
//! complete row that lost only its newline is terminated and kept. A crash can
//! therefore lose at most the row that was being written; it can never merge
//! that fragment with the next row and lose both.
//!
//! `session.usage.updated` snapshots are cumulative session counters. They are
//! stored with their receipt time only to expose `unattributed` spend (hidden
//! title/summary calls that consume tokens without a message row). They are
//! never summed and never attributed to an agent.
//!
//! A session's counters also include spend from before Vela ever drove it
//! (standalone OpenCode use). Vela therefore captures a `baseline` snapshot
//! when the session's first drive window opens, and `unattributed` only looks
//! at the cumulative delta above that baseline. Without a baseline the answer
//! is unknown, never a zero and never the whole session total.

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use vela_core::session::SessionUsage;

/// Directory under the Vela profile that owns ledger state.
pub const USAGE_DIR: &str = "usage";
pub const LEDGER_FILE: &str = "ledger.jsonl";
pub const SNAPSHOT_FILE: &str = "snapshots.jsonl";
pub const WINDOWS_FILE: &str = "windows.json";

/// Label the query API returns for spend that has no message row. Internal
/// title/summary calls are real money, but they are not any agent's tokens.
pub const UNATTRIBUTED_LABEL: &str = "unattributable";

/// Stable machine marker for the absent (`None`) bucket. Kept for callers that
/// need a non-empty sentinel, but it is never a grouping key: group by
/// [`UsageRow::provider_group`] (and its model/agent siblings), which returns
/// `None` for absence, so a real `"unknown"` value keeps its own bucket.
pub const UNKNOWN_GROUP: &str = "unknown";

/// Display label for the absent (`None`) bucket. Deliberately not the literal
/// `"unknown"`: a real provider/model/agent named `unknown` is a different
/// bucket and must remain visually distinct from "not reported".
pub const UNKNOWN_GROUP_LABEL: &str = "Unknown (not reported)";

/// Maximum age of a drive window before the engine's periodic tick closes it.
///
/// A terminal/idle notification can be lost. Without an age backstop the
/// window would stay open until the process exits, and every later message in
/// that session would be attributed to Vela. Thirty minutes is far longer than
/// any real turn, so the backstop only fires when the terminal signal is gone.
pub const WINDOW_MAX_AGE_MS: i64 = 30 * 60 * 1_000;

/// Trim a reported label. `None` means "not reported": empty and
/// whitespace-only values are absent, never a real group name.
fn group_key(value: &str) -> Option<&str> {
    let trimmed = value.trim();
    (!trimmed.is_empty()).then_some(trimmed)
}

/// One assistant message's reported usage, attributed to a Vela-driven turn.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UsageRow {
    pub session_id: String,
    /// Immediate OpenCode parent session for subagent rows.
    #[serde(default)]
    pub parent_session_id: Option<String>,
    pub message_id: String,
    #[serde(default)]
    pub provider: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub agent: String,
    /// Assistant `time.created` in unix milliseconds.
    pub created_at_ms: i64,
    /// When Vela wrote the row, in unix milliseconds.
    pub recorded_at_ms: i64,
    #[serde(default)]
    pub input: u64,
    #[serde(default)]
    pub output: u64,
    #[serde(default)]
    pub reasoning: u64,
    #[serde(default)]
    pub cache_read: u64,
    #[serde(default)]
    pub cache_write: u64,
    /// Runtime-reported cost, presence preserved. `None` means the payload had
    /// no `cost` field; `Some(0.0)` is a real reported zero (a free model).
    /// Serialized with the field omitted when absent so a reader can tell the
    /// two apart; a legacy line that carries `cost: 0.0` loads as
    /// `Some(0.0)`, never as absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost: Option<f64>,
    #[serde(default)]
    pub finish: Option<String>,
}

impl UsageRow {
    pub fn key(&self) -> (&str, &str) {
        (&self.session_id, &self.message_id)
    }

    /// True when both rows describe the same runtime report. `recorded_at_ms`
    /// is Vela's local write stamp, not observed usage: an SSE replay that only
    /// updates the stamp must not append another line.
    fn same_reported_usage(&self, other: &Self) -> bool {
        self.session_id == other.session_id
            && self.parent_session_id == other.parent_session_id
            && self.message_id == other.message_id
            && self.provider == other.provider
            && self.model == other.model
            && self.agent == other.agent
            && self.created_at_ms == other.created_at_ms
            && self.input == other.input
            && self.output == other.output
            && self.reasoning == other.reasoning
            && self.cache_read == other.cache_read
            && self.cache_write == other.cache_write
            && self.cost == other.cost
            && self.finish == other.finish
    }

    /// Provider prompt tokens, cache traffic included. `input` alone
    /// understates a cached prompt, so callers must use this for prompt totals.
    pub fn prompt_tokens(&self) -> u64 {
        self.input
            .saturating_add(self.cache_read)
            .saturating_add(self.cache_write)
    }

    pub fn total_tokens(&self) -> u64 {
        self.prompt_tokens()
            .saturating_add(self.output)
            .saturating_add(self.reasoning)
    }

    /// Grouping key for the provider: trimmed, or `None` when not reported.
    /// Absence is `None` rather than a sentinel string so a real `"unknown"`
    /// value cannot merge with it.
    pub fn provider_group(&self) -> Option<&str> {
        group_key(&self.provider)
    }

    /// Display label for the provider. Only for rendering: grouping must use
    /// [`Self::provider_group`] so a literal `"unknown"` stays distinct.
    pub fn provider_key(&self) -> &str {
        self.provider_group().unwrap_or(UNKNOWN_GROUP_LABEL)
    }

    pub fn model_group(&self) -> Option<&str> {
        group_key(&self.model)
    }

    pub fn model_key(&self) -> &str {
        self.model_group().unwrap_or(UNKNOWN_GROUP_LABEL)
    }

    pub fn agent_group(&self) -> Option<&str> {
        group_key(&self.agent)
    }

    pub fn agent_key(&self) -> &str {
        self.agent_group().unwrap_or(UNKNOWN_GROUP_LABEL)
    }
}

/// A folded total. Always derived from rows; never persisted as a counter.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Totals {
    pub messages: u64,
    pub input: u64,
    pub output: u64,
    pub reasoning: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    /// `input + cache_read + cache_write`.
    pub prompt: u64,
    /// `prompt + output + reasoning`.
    pub total: u64,
    /// Sum of the rows that reported a cost. Rows without one contribute
    /// nothing and are counted in [`Self::cost_missing`], so this is never a
    /// silent zero for an unreported call.
    pub cost: f64,
    /// Rows with no reported cost. They are excluded from `cost`; the UI uses
    /// this count to say how many rows did not report one.
    #[serde(default)]
    pub cost_missing: u64,
}

impl Totals {
    /// Fold one row into these totals. Costs are summed only where reported.
    pub fn push(&mut self, row: &UsageRow) {
        self.messages = self.messages.saturating_add(1);
        self.input = self.input.saturating_add(row.input);
        self.output = self.output.saturating_add(row.output);
        self.reasoning = self.reasoning.saturating_add(row.reasoning);
        self.cache_read = self.cache_read.saturating_add(row.cache_read);
        self.cache_write = self.cache_write.saturating_add(row.cache_write);
        self.prompt = self.prompt.saturating_add(row.prompt_tokens());
        self.total = self.total.saturating_add(row.total_tokens());
        match row.cost {
            Some(cost) => self.cost += cost,
            None => self.cost_missing = self.cost_missing.saturating_add(1),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GroupTotals {
    /// Trimmed reported value, or `None` when the runtime omitted it.
    /// `Some("unknown")` is a real value and a different bucket from `None`.
    pub key: Option<String>,
    pub totals: Totals,
}

impl GroupTotals {
    /// Stable display label for the bucket. The absent bucket renders as
    /// [`UNKNOWN_GROUP_LABEL`], which can never equal a literal `"unknown"`
    /// value, so display does not reintroduce the grouping collision.
    pub fn label(&self) -> &str {
        self.key.as_deref().unwrap_or(UNKNOWN_GROUP_LABEL)
    }

    /// True only for the "runtime did not report this dimension" bucket.
    pub fn is_absent(&self) -> bool {
        self.key.is_none()
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionTotals {
    pub session_id: String,
    pub parent_session_id: Option<String>,
    pub totals: Totals,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DayTotals {
    /// `YYYY-MM-DD` in the requested boundary.
    pub day: String,
    pub totals: Totals,
}

/// Explicit day boundary. Local time is never guessed: the caller passes its
/// UTC offset so a report cannot silently shift by an hour or a day.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DayBoundary {
    offset_minutes: i32,
}

impl DayBoundary {
    pub const fn utc() -> Self {
        Self { offset_minutes: 0 }
    }

    /// `offset_minutes` is the zone offset east of UTC (e.g. `-360` for
    /// UTC-6). Real offsets stay inside ±14h; clamp defensively.
    pub const fn offset_minutes(offset_minutes: i32) -> Self {
        let clamped = if offset_minutes > 840 {
            840
        } else if offset_minutes < -840 {
            -840
        } else {
            offset_minutes
        };
        Self {
            offset_minutes: clamped,
        }
    }

    pub const fn offset(self) -> i32 {
        self.offset_minutes
    }

    pub fn day_key(self, at_ms: i64) -> String {
        let shifted = at_ms.saturating_add(i64::from(self.offset_minutes) * 60_000);
        let days = shifted.div_euclid(86_400_000);
        let (year, month, day) = civil_from_days(days);
        if year < 0 {
            format!("-{:04}-{month:02}-{day:02}", -year)
        } else {
            format!("{year:04}-{month:02}-{day:02}")
        }
    }
}

/// Howard Hinnant's `civil_from_days`: day count since 1970-01-01 to a date.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if month <= 2 { year + 1 } else { year }, month, day)
}

/// A drive window is the turn Vela itself started. Rows outside every window
/// are not Vela spend and are never recorded.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DriveWindow {
    pub session_id: String,
    #[serde(default)]
    pub parent_session_id: Option<String>,
    /// Receipt time of the prompt dispatch, which is also this window's turn
    /// identity.
    ///
    /// The engine cannot record the runtime's user-message id here: the runtime
    /// assigns it when it accepts the prompt, and no terminal event carries an
    /// execution or message identity. The runtime does stamp every event with
    /// its emission time, so a terminal stamped before this instant belongs to
    /// an earlier turn. See [`UsageLedger::close_window_for_terminal`].
    pub opened_at_ms: i64,
    /// Receipt time of the idle/terminal event that closed the turn.
    #[serde(default)]
    pub closed_at_ms: Option<i64>,
    /// True for a window restored after a restart. Such a window is reaped at
    /// startup, not reconciled: the gap may have been driven by another client,
    /// and the product rule forbids absorbing it.
    #[serde(default)]
    pub recovered: bool,
}

impl DriveWindow {
    /// Inclusive bounds. `time.created` in milliseconds is compared directly;
    /// the runtime and Vela share the system clock.
    pub fn contains(&self, at_ms: i64) -> bool {
        at_ms >= self.opened_at_ms && self.closed_at_ms.is_none_or(|end| at_ms <= end)
    }
}

/// What a terminal event did to a session's drive window.
#[derive(Clone, Debug, PartialEq)]
pub enum TerminalClose {
    /// The terminal belongs to the window's turn; the window is closed and the
    /// caller should reconcile its bounds.
    Closed(DriveWindow),
    /// The terminal was stamped before the window opened, so it proves an
    /// *earlier* turn ended. The window stays open.
    Stale,
    /// No window is open for that session.
    NoWindow,
}

/// Cumulative `session.usage.updated` counters with the time Vela received
/// them. Also reused as the first-window baseline, where `received_at_ms` is
/// the window-open capture time rather than a runtime receipt time. This is
/// session-level truth, not per-call truth.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UsageSnapshot {
    pub session_id: String,
    pub received_at_ms: i64,
    #[serde(flatten)]
    pub usage: SessionUsage,
}

/// The derived internal-spend answer for one session.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Unattributed {
    pub session_id: String,
    pub snapshot_at_ms: i64,
    /// `attribution` is [`UNATTRIBUTED_LABEL`]; this is not agent spend.
    pub attribution: String,
    /// Capture time of the baseline (the first window's open).
    pub baseline_at_ms: i64,
    /// Cumulative totals captured when the first drive window opened. Spend at
    /// or below this line happened before Vela drove the session and is never
    /// reported as Vela unattributable spend.
    pub baseline_total_tokens: u64,
    pub baseline_cost: f64,
    pub snapshot_total_tokens: u64,
    pub snapshot_cost: f64,
    pub recorded_total_tokens: u64,
    pub recorded_cost: f64,
    /// `max(snapshot - baseline - rows, 0)`. Hidden title/summary calls have no
    /// message row, so a positive value is expected, not an error.
    pub unattributed_tokens: u64,
    pub unattributed_cost: f64,
}

/// Exact coverage of the unattributable figure.
///
/// `driven_sessions` is every session Vela has driven, including a session
/// whose window has closed and whose rows were never recorded. A session is
/// measured only when both a drive baseline and a cumulative snapshot exist.
/// Reporting both counts lets a caller disclose partial coverage instead of
/// presenting a measured subtotal as the complete answer.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct UnattributableCoverage {
    pub driven_sessions: usize,
    pub measured_sessions: usize,
    /// One derived answer per measured session, ordered by session id.
    pub sessions: Vec<Unattributed>,
}

#[derive(Default)]
struct Windows {
    path: Option<PathBuf>,
    open: BTreeMap<String, DriveWindow>,
    /// Sessions Vela has ever driven (or recorded a row for). Snapshots from
    /// any other session belong to standalone OpenCode use and must never be
    /// reported as Vela unattributable spend.
    driven: std::collections::BTreeSet<String>,
    /// Cumulative usage captured when a session's first drive window opened.
    /// Persisted next to the windows so a restart does not re-baseline (and
    /// therefore does not re-absorb pre-Vela spend).
    baselines: BTreeMap<String, UsageSnapshot>,
}

#[derive(Default, Serialize, Deserialize)]
struct WindowsFile {
    #[serde(default)]
    windows: Vec<DriveWindow>,
    #[serde(default)]
    driven: Vec<String>,
    #[serde(default)]
    baselines: Vec<UsageSnapshot>,
}

impl Windows {
    fn load(path: Option<PathBuf>) -> Self {
        let mut windows = Self {
            path,
            ..Self::default()
        };
        let Some(path) = windows.path.as_deref() else {
            return windows;
        };
        let Ok(text) = fs::read_to_string(path) else {
            return windows;
        };
        let Ok(file) = serde_json::from_str::<WindowsFile>(&text) else {
            // A malformed window file must not take the engine down; the
            // idempotency key still keeps any re-recorded row single.
            tracing::warn!(path = %path.display(), "ignoring unreadable usage window file");
            return windows;
        };
        for session_id in file.driven {
            windows.driven.insert(session_id);
        }
        for baseline in file.baselines {
            // The first persisted baseline for a session is authoritative; a
            // later duplicate (from a concurrent append) must not move it.
            windows
                .baselines
                .entry(baseline.session_id.clone())
                .or_insert(baseline);
        }
        for mut window in file.windows {
            window.recovered = true;
            windows.driven.insert(window.session_id.clone());
            windows.open.insert(window.session_id.clone(), window);
        }
        windows
    }

    fn persist(&self) {
        let Some(path) = self.path.as_deref() else {
            return;
        };
        let file = WindowsFile {
            windows: self.open.values().cloned().collect(),
            driven: self.driven.iter().cloned().collect(),
            baselines: self.baselines.values().cloned().collect(),
        };
        if let Err(error) = write_atomic(path, &file) {
            tracing::warn!(path = %path.display(), %error, "could not persist usage windows");
        }
    }
}

/// Rows, snapshots, and window bounds. Mutated only from the engine actor
/// thread (or a reconcile task that owns the same mutex), never from UI code.
#[derive(Default)]
pub struct UsageLedger {
    ledger_path: Option<PathBuf>,
    snapshot_path: Option<PathBuf>,
    rows: Vec<UsageRow>,
    index: HashMap<(String, String), usize>,
    snapshots: HashMap<String, UsageSnapshot>,
    windows: Windows,
    warnings: Vec<String>,
}

impl UsageLedger {
    /// In-memory only; used by tests and by profiles without a data dir.
    pub fn new() -> Self {
        Self::default()
    }

    /// Load the profile's ledger. `None` keeps everything in memory, matching
    /// how other engine stores treat a caller that has no profile.
    pub fn load(directory: Option<&Path>) -> Self {
        let Some(directory) = directory else {
            return Self::new();
        };
        let root = directory.join(USAGE_DIR);
        let mut ledger = Self {
            ledger_path: Some(root.join(LEDGER_FILE)),
            snapshot_path: Some(root.join(SNAPSHOT_FILE)),
            windows: Windows::load(Some(root.join(WINDOWS_FILE))),
            ..Self::default()
        };
        ledger.read_rows();
        ledger.read_snapshots();
        ledger
    }

    /// Problems noticed while loading or appending. Never raised into UI state;
    /// the engine logs them.
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    pub fn rows(&self) -> &[UsageRow] {
        &self.rows
    }

    /// Upsert by `(session_id, message_id)`. Returns `true` only when the key
    /// was not present before, so callers can distinguish new spend from replay.
    /// Recording a row marks the session Vela-driven: only Vela-scoped paths
    /// can produce a row.
    /// A row whose reported values changed is rewritten in place and appended
    /// to the log (the log is append-only; the last line for a key wins on
    /// load). A re-observation that only moves `recorded_at_ms` appends
    /// nothing: every SSE update would otherwise add a full line.
    pub fn record(&mut self, row: UsageRow) -> bool {
        let key = (row.session_id.clone(), row.message_id.clone());
        if let Some(&slot) = self.index.get(&key) {
            if !self.rows[slot].same_reported_usage(&row) {
                self.rows[slot] = row.clone();
                self.append_row(&row);
            }
            return false;
        }
        self.windows.driven.insert(row.session_id.clone());
        self.index.insert(key, self.rows.len());
        self.rows.push(row.clone());
        self.append_row(&row);
        true
    }

    /// Record only when the row is inside `window` for the same session. This is
    /// the live path's guard; scoping is decided by the engine owning the
    /// window, the ledger only refuses the obvious mistake.
    pub fn record_windowed(&mut self, row: UsageRow, window: &DriveWindow) -> bool {
        if row.session_id != window.session_id || !window.contains(row.created_at_ms) {
            return false;
        }
        self.record(row)
    }

    /// Record only inside explicit bounds. Used when reconciling a descendant
    /// session that was produced by the ancestor turn recorded in `window`.
    pub fn record_in_bounds(&mut self, row: UsageRow, start_ms: i64, end_ms: i64) -> bool {
        if row.created_at_ms < start_ms || row.created_at_ms > end_ms {
            return false;
        }
        self.record(row)
    }

    // ---- drive windows -----------------------------------------------------

    pub fn open_window(
        &mut self,
        session_id: &str,
        parent_session_id: Option<String>,
        at_ms: i64,
    ) -> DriveWindow {
        let window = self
            .windows
            .open
            .entry(session_id.to_string())
            .or_insert_with(|| DriveWindow {
                session_id: session_id.to_string(),
                parent_session_id: parent_session_id.clone(),
                opened_at_ms: at_ms,
                closed_at_ms: None,
                recovered: false,
            });
        // Defensive: if a caller did not close the previous window first, keep
        // the earliest open bound rather than pretending the turn restarted.
        // The engine's prompt path closes it explicitly (without reconcile)
        // because a new user turn proves the prior turn ended.
        window.opened_at_ms = window.opened_at_ms.min(at_ms);
        if window.parent_session_id.is_none() {
            window.parent_session_id = parent_session_id;
        }
        window.recovered = false;
        self.windows.driven.insert(session_id.to_string());
        let window = window.clone();
        self.windows.persist();
        window
    }

    pub fn window(&self, session_id: &str) -> Option<&DriveWindow> {
        self.windows.open.get(session_id)
    }

    pub fn open_windows(&self) -> Vec<DriveWindow> {
        self.windows.open.values().cloned().collect()
    }

    /// Close only when the terminal belongs to the window's turn.
    ///
    /// Terminal events (`idle`, an inactive `session.status`, and
    /// `execution.succeeded/failed`) are session-scoped on the wire: they name
    /// the session and their emission time, never an execution or message id.
    /// A terminal can therefore arrive *after* a later window opened, because
    /// the previous client's event was still queued in the SSE stream (observed:
    /// a standalone turn's `execution.succeeded` was stamped 15 ms before the
    /// new window opened and processed 23 ms after it). Closing on that event
    /// ends the new turn before its assistant message exists, and the reconcile
    /// finds nothing to record.
    ///
    /// The rule is turn-scoped: ignore a terminal whose runtime stamp predates
    /// `opened_at_ms`. `at_ms` is the receipt time used for `closed_at_ms`, so
    /// reconcile bounds stay conservative. New-prompt, disconnect, and age
    /// closures do not go through this check: they are not session-ambiguous.
    pub fn close_window_for_terminal(
        &mut self,
        session_id: &str,
        terminal_at_ms: i64,
        at_ms: i64,
    ) -> TerminalClose {
        let Some(window) = self.windows.open.get(session_id) else {
            return TerminalClose::NoWindow;
        };
        if terminal_at_ms < window.opened_at_ms {
            return TerminalClose::Stale;
        }
        match self.close_window(session_id, at_ms) {
            Some(window) => TerminalClose::Closed(window),
            None => TerminalClose::NoWindow,
        }
    }

    /// Close and return the window. Nothing is recorded here: the engine
    /// reconciles the closed bounds by re-reading the session.
    pub fn close_window(&mut self, session_id: &str, at_ms: i64) -> Option<DriveWindow> {
        let mut window = self.windows.open.remove(session_id)?;
        window.closed_at_ms = Some(at_ms.max(window.opened_at_ms));
        self.windows.persist();
        Some(window)
    }

    /// Close only the window opened by a specific dispatch, so a failed prompt
    /// cannot close a newer turn's window.
    pub fn close_window_opened_at(
        &mut self,
        session_id: &str,
        opened_at_ms: i64,
        at_ms: i64,
    ) -> Option<DriveWindow> {
        let current = self.windows.open.get(session_id)?;
        if current.opened_at_ms != opened_at_ms {
            return None;
        }
        self.close_window(session_id, at_ms)
    }

    /// Close a window superseded by a new prompt. A new user turn proves the
    /// previous turn ended, so the window must not stay open and absorb spend
    /// after the new dispatch. Callers deliberately do not reconcile: the
    /// reconcile bounds would include time the previous turn no longer owns.
    pub fn close_window_for_new_prompt(
        &mut self,
        session_id: &str,
        at_ms: i64,
    ) -> Option<DriveWindow> {
        self.close_window(session_id, at_ms)
    }

    /// Close every open window without reconciling. Used when the runtime
    /// disconnects: terminal events may have been lost, and only a close keeps
    /// later same-session use out of Vela's scope.
    pub fn close_all_windows(&mut self, at_ms: i64) -> Vec<DriveWindow> {
        let sessions: Vec<String> = self.windows.open.keys().cloned().collect();
        self.close_windows(sessions, at_ms)
    }

    /// Age backstop for a lost terminal event. Closes every window whose age
    /// exceeds `max_age_ms`, without reconciling. The engine passes
    /// [`WINDOW_MAX_AGE_MS`]; tests pass a short bound.
    pub fn close_stale_windows(&mut self, at_ms: i64, max_age_ms: i64) -> Vec<DriveWindow> {
        let sessions: Vec<String> = self
            .windows
            .open
            .values()
            .filter(|window| at_ms.saturating_sub(window.opened_at_ms) > max_age_ms)
            .map(|window| window.session_id.clone())
            .collect();
        self.close_windows(sessions, at_ms)
    }

    fn close_windows(&mut self, sessions: Vec<String>, at_ms: i64) -> Vec<DriveWindow> {
        let mut closed = Vec::with_capacity(sessions.len());
        for session_id in sessions {
            if let Some(window) = self.close_window(&session_id, at_ms) {
                closed.push(window);
            }
        }
        closed
    }

    /// Windows restored from disk at startup. The engine reaps them before it
    /// can record anything, so a crash mid-turn cannot let an old window absorb
    /// spend that happened while Vela was not the driver.
    pub fn recovered_windows(&self) -> Vec<DriveWindow> {
        self.windows
            .open
            .values()
            .filter(|window| window.recovered)
            .cloned()
            .collect()
    }

    pub fn reap_recovered_windows(&mut self, at_ms: i64) -> Vec<DriveWindow> {
        let mut recovered = self.recovered_windows();
        for window in &mut recovered {
            window.closed_at_ms = Some(at_ms.max(window.opened_at_ms));
            self.windows.open.remove(&window.session_id);
        }
        if !recovered.is_empty() {
            self.windows.persist();
        }
        recovered
    }

    // ---- cumulative snapshots ---------------------------------------------

    /// Store a cumulative session snapshot. Deliberately not merged into rows:
    /// the snapshot is a session total, not per-call attribution.
    pub fn record_snapshot(&mut self, snapshot: UsageSnapshot) {
        let replace = self
            .snapshots
            .get(&snapshot.session_id)
            .is_none_or(|current| current.received_at_ms <= snapshot.received_at_ms);
        if replace {
            self.snapshots
                .insert(snapshot.session_id.clone(), snapshot.clone());
        }
        self.append_snapshot(&snapshot);
    }

    pub fn snapshot(&self, session_id: &str) -> Option<&UsageSnapshot> {
        self.snapshots.get(session_id)
    }

    // ---- baselines ---------------------------------------------------------

    /// Cumulative usage captured when the session's first drive window opened.
    pub fn baseline(&self, session_id: &str) -> Option<&UsageSnapshot> {
        self.windows.baselines.get(session_id)
    }

    pub fn has_baseline(&self, session_id: &str) -> bool {
        self.windows.baselines.contains_key(session_id)
    }

    /// Persist the first window's baseline. A second or later window must not
    /// move it, so this returns `false` when one already exists.
    pub fn set_baseline(&mut self, snapshot: UsageSnapshot) -> bool {
        if self.windows.baselines.contains_key(&snapshot.session_id) {
            return false;
        }
        self.windows
            .baselines
            .insert(snapshot.session_id.clone(), snapshot);
        self.windows.persist();
        true
    }

    /// `None` when no baseline or no snapshot was received, or when Vela never
    /// drove the session: unknown, never zero, and never standalone OpenCode
    /// spend. `Some` with zero tokens is a real answer (nothing above the
    /// baseline has gone unrecorded yet).
    pub fn unattributed(&self, session_id: &str) -> Option<Unattributed> {
        if !self.windows.driven.contains(session_id) {
            return None;
        }
        let baseline = self.windows.baselines.get(session_id)?;
        let snapshot = self.snapshots.get(session_id)?;
        // INVARIANT: the runtime's cumulative `session.usage.updated` counters
        // for a parent session EXCLUDE descendant (subagent) sessions. This was
        // verified against live opencode v2.4.4. Therefore `recorded` must
        // subtract only rows whose `session_id` is exactly `session_id`:
        // child rows are reported by the child session's own snapshot and are
        // never part of the parent's delta. If a future runtime folds children
        // into the parent cumulative, this subtraction becomes wrong in both
        // directions -- child spend would surface as parent "unattributable"
        // unless child rows are added back to `recorded`, or would be subtracted
        // twice if descendants are folded into `session_totals`. The test
        // `unattributed_subtracts_only_same_session_rows` pins this invariant.
        let recorded = self.session_totals(session_id);
        let baseline_total = baseline.usage.total_tokens();
        let snapshot_total = snapshot.usage.total_tokens();
        // A snapshot received before the baseline describes pre-drive spend
        // only; it cannot contain new Vela spend.
        let after_baseline = snapshot.received_at_ms >= baseline.received_at_ms;
        let driven_total = if after_baseline {
            snapshot_total.saturating_sub(baseline_total)
        } else {
            0
        };
        let driven_cost = if after_baseline {
            (snapshot.usage.cost - baseline.usage.cost).max(0.0)
        } else {
            0.0
        };
        Some(Unattributed {
            session_id: session_id.to_string(),
            snapshot_at_ms: snapshot.received_at_ms,
            attribution: UNATTRIBUTED_LABEL.to_string(),
            baseline_at_ms: baseline.received_at_ms,
            baseline_total_tokens: baseline_total,
            baseline_cost: baseline.usage.cost,
            snapshot_total_tokens: snapshot_total,
            snapshot_cost: snapshot.usage.cost,
            recorded_total_tokens: recorded.total,
            recorded_cost: recorded.cost,
            unattributed_tokens: driven_total.saturating_sub(recorded.total),
            unattributed_cost: (driven_cost - recorded.cost).max(0.0),
        })
    }

    /// Every driven session plus the subset with a complete unattributable
    /// answer. Enumerating rows or open windows would miss a driven session
    /// whose window has closed and whose rows were never recorded, so this
    /// walks the durable `driven` set: the denominator is exact.
    pub fn unattributable_coverage(&self) -> UnattributableCoverage {
        let mut coverage = UnattributableCoverage {
            driven_sessions: self.windows.driven.len(),
            ..UnattributableCoverage::default()
        };
        for session_id in &self.windows.driven {
            if let Some(answer) = self.unattributed(session_id) {
                coverage.measured_sessions += 1;
                coverage.sessions.push(answer);
            }
        }
        coverage
    }

    // ---- query API ---------------------------------------------------------

    pub fn totals(&self) -> Totals {
        fold(self.rows.iter())
    }

    pub fn totals_by_session(&self) -> Vec<SessionTotals> {
        let mut map: BTreeMap<String, (Option<String>, Totals)> = BTreeMap::new();
        for row in &self.rows {
            let entry = map
                .entry(row.session_id.clone())
                .or_insert_with(|| (row.parent_session_id.clone(), Totals::default()));
            if entry.0.is_none() {
                entry.0 = row.parent_session_id.clone();
            }
            entry.1.push(row);
        }
        map.into_iter()
            .map(|(session_id, (parent_session_id, totals))| SessionTotals {
                session_id,
                parent_session_id,
                totals,
            })
            .collect()
    }

    pub fn session_totals(&self, session_id: &str) -> Totals {
        fold(self.rows.iter().filter(|row| row.session_id == session_id))
    }

    pub fn totals_by_provider(&self) -> Vec<GroupTotals> {
        group_by(&self.rows, |row| row.provider_group().map(str::to_string))
    }

    pub fn totals_by_model(&self) -> Vec<GroupTotals> {
        group_by(&self.rows, |row| row.model_group().map(str::to_string))
    }

    /// Global agent totals. Subagent rows are their own agents; folding them
    /// into a parent is an explicit choice in [`Self::totals_by_agent_for`].
    pub fn totals_by_agent(&self) -> Vec<GroupTotals> {
        group_by(&self.rows, |row| row.agent_group().map(str::to_string))
    }

    /// Per-agent totals scoped to one session. `include_descendants` is the
    /// explicit rollup: without it, a child session's spend never lands in the
    /// parent's per-agent totals.
    pub fn totals_by_agent_for(
        &self,
        session_id: &str,
        include_descendants: bool,
    ) -> Vec<GroupTotals> {
        let scope = if include_descendants {
            self.session_tree(session_id)
        } else {
            let mut set = std::collections::HashSet::new();
            set.insert(session_id.to_string());
            set
        };
        let mut map: BTreeMap<Option<String>, Totals> = BTreeMap::new();
        for row in self
            .rows
            .iter()
            .filter(|row| scope.contains(row.session_id.as_str()))
        {
            map.entry(row.agent_group().map(str::to_string))
                .or_default()
                .push(row);
        }
        map.into_iter()
            .map(|(key, totals)| GroupTotals { key, totals })
            .collect()
    }

    pub fn totals_by_day(&self, boundary: DayBoundary) -> Vec<DayTotals> {
        let mut map: BTreeMap<String, Totals> = BTreeMap::new();
        for row in &self.rows {
            map.entry(boundary.day_key(row.created_at_ms))
                .or_default()
                .push(row);
        }
        map.into_iter()
            .map(|(day, totals)| DayTotals { day, totals })
            .collect()
    }

    /// Sessions whose ancestry reaches `session_id`, including itself. Built
    /// from recorded rows, so it can only roll up spend already in the ledger.
    fn session_tree(&self, session_id: &str) -> std::collections::HashSet<String> {
        let parents: HashMap<&str, &str> = self
            .rows
            .iter()
            .filter_map(|row| {
                row.parent_session_id
                    .as_deref()
                    .map(|parent| (row.session_id.as_str(), parent))
            })
            .collect();
        let mut scope = std::collections::HashSet::new();
        scope.insert(session_id.to_string());
        for candidate in self.rows.iter().map(|row| row.session_id.as_str()) {
            let mut cursor = candidate;
            // The depth guard keeps a malformed parent cycle from looping.
            for _ in 0..64 {
                if cursor == session_id {
                    scope.insert(candidate.to_string());
                    break;
                }
                let Some(parent) = parents.get(cursor) else {
                    break;
                };
                cursor = parent;
            }
        }
        scope
    }

    // ---- persistence -------------------------------------------------------

    fn read_rows(&mut self) {
        let Some(path) = self.ledger_path.clone() else {
            return;
        };
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
            Err(error) => {
                self.warnings
                    .push(format!("could not read {}: {error}", path.display()));
                return;
            }
        };
        let total = text.split_inclusive('\n').count();
        // Byte offset just past the last newline-terminated line that parsed
        // (or was blank). Everything after it is at best an unterminated tail.
        let mut trusted_end = 0usize;
        let mut offset = 0usize;
        let mut final_line_valid = true;
        for (number, segment) in text.split_inclusive('\n').enumerate() {
            let terminated = segment.ends_with('\n');
            let line = segment.strip_suffix('\n').unwrap_or(segment);
            let line = line.strip_suffix('\r').unwrap_or(line);
            offset += segment.len();
            if line.trim().is_empty() {
                final_line_valid = true;
                if terminated {
                    trusted_end = offset;
                }
                continue;
            }
            match serde_json::from_str::<UsageRow>(line) {
                Ok(row) => {
                    final_line_valid = true;
                    if terminated {
                        trusted_end = offset;
                    }
                    let key = (row.session_id.clone(), row.message_id.clone());
                    self.windows.driven.insert(row.session_id.clone());
                    if let Some(&slot) = self.index.get(&key) {
                        self.rows[slot] = row;
                    } else {
                        self.index.insert(key, self.rows.len());
                        self.rows.push(row);
                    }
                }
                Err(error) => {
                    final_line_valid = false;
                    // An interrupted append leaves a torn final line. Skip it;
                    // never fail the load on one bad record.
                    let torn = !text.ends_with('\n') && number + 1 == total;
                    self.warnings.push(if torn {
                        format!("skipped torn final ledger line {number}: {error}")
                    } else {
                        format!("skipped unreadable ledger line {number}: {error}")
                    });
                }
            }
        }

        // Repair the tail before any row can be appended. Without this a torn
        // fragment is concatenated with the next row and both become
        // unparsable, silently losing spend that was already durable.
        let repair = if text.is_empty() {
            TailRepair::None
        } else if text.ends_with('\n') {
            if final_line_valid {
                TailRepair::None
            } else {
                TailRepair::Truncate(trusted_end)
            }
        } else if final_line_valid {
            // A complete row that lost only its terminator is preserved by
            // terminating it; truncating would discard real spend.
            TailRepair::Terminate
        } else {
            TailRepair::Truncate(trusted_end)
        };
        if let Err(error) = apply_tail_repair(&path, repair) {
            self.warnings.push(format!(
                "could not repair ledger tail {}: {error}",
                path.display()
            ));
        }
    }

    fn read_snapshots(&mut self) {
        let Some(path) = self.snapshot_path.clone() else {
            return;
        };
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
            Err(error) => {
                self.warnings
                    .push(format!("could not read {}: {error}", path.display()));
                return;
            }
        };
        for (number, line) in text.lines().enumerate() {
            if line.trim().is_empty() {
                continue;
            }
            match serde_json::from_str::<UsageSnapshot>(line) {
                Ok(snapshot) => {
                    let newer = self
                        .snapshots
                        .get(&snapshot.session_id)
                        .is_none_or(|current| current.received_at_ms <= snapshot.received_at_ms);
                    if newer {
                        self.snapshots
                            .insert(snapshot.session_id.clone(), snapshot);
                    }
                }
                Err(error) => self
                    .warnings
                    .push(format!("skipped unreadable snapshot line {number}: {error}")),
            }
        }
    }

    fn append_row(&mut self, row: &UsageRow) {
        let Some(path) = self.ledger_path.clone() else {
            return;
        };
        match serde_json::to_string(row) {
            Ok(line) => {
                if let Err(error) = append_line(&path, &line) {
                    self.warnings
                        .push(format!("could not append {}: {error}", path.display()));
                }
            }
            Err(error) => self
                .warnings
                .push(format!("could not encode usage row: {error}")),
        }
    }

    fn append_snapshot(&mut self, snapshot: &UsageSnapshot) {
        let Some(path) = self.snapshot_path.clone() else {
            return;
        };
        match serde_json::to_string(snapshot) {
            Ok(line) => {
                if let Err(error) = append_line(&path, &line) {
                    self.warnings.push(format!(
                        "could not append {}: {error}",
                        path.display()
                    ));
                }
            }
            Err(error) => self
                .warnings
                .push(format!("could not encode usage snapshot: {error}")),
        }
    }
}

fn fold<'a>(rows: impl Iterator<Item = &'a UsageRow>) -> Totals {
    let mut totals = Totals::default();
    for row in rows {
        totals.push(row);
    }
    totals
}

fn group_by(
    rows: &[UsageRow],
    key: impl Fn(&UsageRow) -> Option<String>,
) -> Vec<GroupTotals> {
    let mut map: BTreeMap<Option<String>, Totals> = BTreeMap::new();
    for row in rows {
        map.entry(key(row)).or_default().push(row);
    }
    map.into_iter()
        .map(|(key, totals)| GroupTotals { key, totals })
        .collect()
}

/// Tail repair decided by [`UsageLedger::read_rows`]. A torn fragment is
/// dropped once; a complete row missing only its terminator is kept.
enum TailRepair {
    None,
    /// Append the missing line terminator.
    Terminate,
    /// Truncate the file to the given byte offset.
    Truncate(usize),
}

fn apply_tail_repair(path: &Path, repair: TailRepair) -> std::io::Result<()> {
    match repair {
        TailRepair::None => Ok(()),
        TailRepair::Terminate => {
            let mut file = OpenOptions::new().append(true).open(path)?;
            file.write_all(b"\n")?;
            file.flush()
        }
        TailRepair::Truncate(end) => {
            let file = OpenOptions::new().read(true).write(true).open(path)?;
            file.set_len(end as u64)
        }
    }
}

fn append_line(path: &Path, line: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    // One `write_all` for the row and its terminator. A crash can then lose at
    // most this one record; it can never leave a fragment that merges with the
    // next record. `append(true)` opens with `O_APPEND` on Unix, so concurrent
    // appenders cannot interleave inside this write.
    let mut record = Vec::with_capacity(line.len() + 1);
    record.extend_from_slice(line.as_bytes());
    record.push(b'\n');
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    file.write_all(&record)?;
    file.flush()
}

fn write_atomic<T: Serialize>(path: &Path, value: &T) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let temporary = path.with_extension("json.tmp");
    fs::write(&temporary, serde_json::to_vec_pretty(value)?)?;
    fs::rename(&temporary, path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn row(session: &str, message: &str, created_at_ms: i64) -> UsageRow {
        UsageRow {
            session_id: session.to_string(),
            parent_session_id: None,
            message_id: message.to_string(),
            provider: "anthropic".to_string(),
            model: "claude".to_string(),
            agent: "build".to_string(),
            created_at_ms,
            recorded_at_ms: created_at_ms + 5,
            input: 100,
            output: 20,
            reasoning: 10,
            cache_read: 900,
            cache_write: 50,
            cost: Some(0.01),
            finish: Some("stop".to_string()),
        }
    }

    fn zero_snapshot(session: &str, received_at_ms: i64) -> UsageSnapshot {
        UsageSnapshot {
            session_id: session.to_string(),
            received_at_ms,
            usage: SessionUsage::default(),
        }
    }

    #[test]
    fn reingesting_the_same_message_and_window_keeps_totals() {
        let mut ledger = UsageLedger::new();
        let first = row("ses_1", "msg_1", 1_500);
        assert!(ledger.record(first.clone()));
        // Replay of the same message (live then reconcile) is not new spend.
        assert!(!ledger.record(first.clone()));
        assert!(!ledger.record(first));
        assert_eq!(ledger.rows().len(), 1);

        let before = ledger.totals();
        let window = ledger.open_window("ses_1", None, 1_000);
        let replay = vec![
            row("ses_1", "msg_1", 1_500),
            row("ses_1", "msg_2", 1_600),
        ];
        for item in &replay {
            ledger.record_windowed(item.clone(), &window);
        }
        let once = ledger.totals();
        // A whole window ingested a second time changes nothing.
        for item in &replay {
            ledger.record_windowed(item.clone(), &window);
        }
        assert_eq!(ledger.totals(), once);
        assert_eq!(once.messages, 2);
        assert_eq!(ledger.rows().len(), 2);
        assert!(before.messages <= once.messages);
    }

    #[test]
    fn messages_outside_a_drive_window_are_excluded() {
        let mut ledger = UsageLedger::new();
        // The engine only records with a window in hand. No window means a
        // standalone OpenCode turn in the same session is never Vela spend.
        let window = ledger.open_window("ses_1", None, 1_000);
        assert!(!ledger.record_windowed(row("ses_1", "before", 500), &window));
        assert!(ledger.record_windowed(row("ses_1", "inside", 1_500), &window));
        let closed = ledger.close_window("ses_1", 2_000).unwrap();
        assert_eq!(closed.closed_at_ms, Some(2_000));
        assert!(!ledger.record_in_bounds(row("ses_1", "after", 2_500), 1_000, 2_000));
        // Outside every window: the engine has no window to pass here.
        assert!(ledger.window("ses_1").is_none());
        assert_eq!(ledger.rows().len(), 1);
        assert_eq!(ledger.rows()[0].message_id, "inside");
    }

    #[test]
    fn cache_tokens_do_not_inflate_input() {
        let mut ledger = UsageLedger::new();
        ledger.record(row("ses_1", "msg_1", 1_500));
        let totals = ledger.totals();
        assert_eq!(totals.input, 100, "input must stay cache-exclusive");
        assert_eq!(totals.cache_read, 900);
        assert_eq!(totals.cache_write, 50);
        assert_eq!(totals.prompt, 100 + 900 + 50);
        assert_eq!(totals.total, (100 + 900 + 50) + 20 + 10);
        assert_eq!(ledger.rows()[0].prompt_tokens(), 1_050);
    }

    #[test]
    fn subagent_rows_stay_with_the_child_unless_rolled_up() {
        let mut ledger = UsageLedger::new();
        ledger.record(row("ses_parent", "msg_1", 1_500));
        let mut child = row("ses_child", "msg_1", 1_600);
        child.parent_session_id = Some("ses_parent".to_string());
        child.agent = "build".to_string();
        ledger.record(child.clone());
        let mut grandchild = row("ses_grandchild", "msg_1", 1_700);
        grandchild.parent_session_id = Some("ses_child".to_string());
        ledger.record(grandchild);

        assert_eq!(ledger.totals_by_session().len(), 3);
        let child_totals = ledger
            .totals_by_session()
            .into_iter()
            .find(|totals| totals.session_id == "ses_child")
            .unwrap();
        assert_eq!(child_totals.parent_session_id.as_deref(), Some("ses_parent"));

        let parent_only = ledger.totals_by_agent_for("ses_parent", false);
        assert_eq!(parent_only.len(), 1);
        assert_eq!(parent_only[0].totals.messages, 1);
        assert_eq!(parent_only[0].totals.total, 1_080);

        // Only the explicit rollup folds the descendants in.
        let rolled = ledger.totals_by_agent_for("ses_parent", true);
        assert_eq!(rolled.len(), 1);
        assert_eq!(rolled[0].totals.messages, 3);
        assert_eq!(rolled[0].totals.total, 3 * 1_080);
    }

    #[test]
    fn unattributed_is_unknown_without_a_baseline() {
        let mut ledger = UsageLedger::new();
        // No session state at all: unknown, not zero.
        assert!(ledger.unattributed("ses_1").is_none());

        ledger.open_window("ses_1", None, 1_000);
        ledger.record(row("ses_1", "msg_1", 1_500)); // 1_080 tokens
        ledger.record_snapshot(UsageSnapshot {
            session_id: "ses_1".to_string(),
            received_at_ms: 2_000,
            usage: SessionUsage {
                cost: 0.5,
                input_tokens: 5_000,
                output_tokens: 1_000,
                ..SessionUsage::default()
            },
        });
        // Rows make the session driven, but with no baseline the cumulative
        // total could contain any amount of pre-Vela standalone spend. Report
        // unknown rather than inventing unattributable spend.
        assert!(ledger.unattributed("ses_1").is_none());
    }

    #[test]
    fn unattributable_coverage_counts_driven_sessions_without_rows() {
        let mut ledger = UsageLedger::new();
        let measured = ledger.open_window("ses_measured", None, 1_000);
        assert!(ledger.set_baseline(UsageSnapshot {
            session_id: "ses_measured".to_string(),
            received_at_ms: 1_000,
            usage: SessionUsage::default(),
        }));
        ledger.record_windowed(row("ses_measured", "msg_1", 1_500), &measured);
        ledger.record_snapshot(UsageSnapshot {
            session_id: "ses_measured".to_string(),
            received_at_ms: 2_000,
            usage: SessionUsage {
                input_tokens: 6_000,
                ..SessionUsage::default()
            },
        });
        // Vela drove this session but no row, baseline, or snapshot exists.
        ledger.open_window("ses_unmeasured", None, 1_000);
        // A standalone session's snapshot must not join the denominator.
        ledger.record_snapshot(UsageSnapshot {
            session_id: "ses_standalone".to_string(),
            received_at_ms: 2_000,
            usage: SessionUsage {
                input_tokens: 9_000,
                ..SessionUsage::default()
            },
        });

        let coverage = ledger.unattributable_coverage();
        assert_eq!(coverage.driven_sessions, 2);
        assert_eq!(coverage.measured_sessions, 1);
        assert_eq!(coverage.sessions.len(), 1);
        assert_eq!(coverage.sessions[0].session_id, "ses_measured");
        assert_eq!(coverage.sessions[0].unattributed_tokens, 4_920);
    }

    #[test]
    fn unattributed_excludes_pre_baseline_standalone_spend() {
        let mut ledger = UsageLedger::new();
        let window = ledger.open_window("ses_1", None, 1_000);
        // Standalone OpenCode already spent 6_000 tokens (0.40) in this
        // session before Vela drove it. The baseline captures exactly that.
        assert!(ledger.set_baseline(UsageSnapshot {
            session_id: "ses_1".to_string(),
            received_at_ms: 1_000,
            usage: SessionUsage {
                cost: 0.40,
                input_tokens: 5_000,
                output_tokens: 1_000,
                ..SessionUsage::default()
            },
        }));
        // Two Vela rows inside the window: 1_080 tokens and 0.01 each.
        ledger.record_windowed(row("ses_1", "msg_1", 1_500), &window);
        ledger.record_windowed(row("ses_1", "msg_2", 1_600), &window);
        // The runtime reports 9_000 tokens / 0.50 cumulative: 3_000 tokens
        // (0.10) above the baseline, of which 2_160 tokens (0.02) are rows.
        ledger.record_snapshot(UsageSnapshot {
            session_id: "ses_1".to_string(),
            received_at_ms: 2_000,
            usage: SessionUsage {
                cost: 0.50,
                input_tokens: 7_000,
                output_tokens: 1_500,
                cache_read_tokens: 500,
                ..SessionUsage::default()
            },
        });

        let value = ledger.unattributed("ses_1").unwrap();
        assert_eq!(value.attribution, UNATTRIBUTED_LABEL);
        assert_eq!(value.baseline_at_ms, 1_000);
        assert_eq!(value.baseline_total_tokens, 6_000);
        assert_eq!(value.baseline_cost, 0.40);
        assert_eq!(value.snapshot_total_tokens, 9_000);
        assert_eq!(value.recorded_total_tokens, 2_160);
        assert_eq!(value.recorded_cost, 0.02);
        // 9_000 - 6_000 - 2_160. The pre-baseline 6_000 never leaks in.
        assert_eq!(value.unattributed_tokens, 840);
        assert!((value.unattributed_cost - 0.08).abs() < 1e-9);
        assert!(
            value.unattributed_tokens < value.snapshot_total_tokens - value.recorded_total_tokens
        );

        // A snapshot that is not larger than the baseline can never go
        // negative, even when rows already exist above it.
        ledger.record_snapshot(zero_snapshot("ses_1", 3_000));
        assert_eq!(ledger.unattributed("ses_1").unwrap().unattributed_tokens, 0);
    }

    #[test]
    fn later_windows_do_not_reset_the_baseline() {
        let mut ledger = UsageLedger::new();
        let first = ledger.open_window("ses_1", None, 1_000);
        assert!(ledger.set_baseline(UsageSnapshot {
            session_id: "ses_1".to_string(),
            received_at_ms: 1_000,
            usage: SessionUsage {
                cost: 0.40,
                input_tokens: 5_000,
                output_tokens: 1_000,
                ..SessionUsage::default()
            },
        }));
        ledger.record_windowed(row("ses_1", "msg_1", 1_500), &first);
        assert_eq!(ledger.close_window("ses_1", 2_000).unwrap().closed_at_ms, Some(2_000));

        // The second turn opens a new window. A newer snapshot must not move
        // the baseline: the original 6_000 stays excluded.
        ledger.open_window("ses_1", None, 3_000);
        assert!(!ledger.set_baseline(UsageSnapshot {
            session_id: "ses_1".to_string(),
            received_at_ms: 3_000,
            usage: SessionUsage {
                cost: 0.90,
                input_tokens: 8_000,
                output_tokens: 1_500,
                ..SessionUsage::default()
            },
        }));
        assert_eq!(
            ledger.baseline("ses_1").unwrap().usage.total_tokens(),
            6_000
        );

        // Latest cumulative 9_500, delta 3_500, one row 1_080 => 2_420.
        ledger.record_snapshot(UsageSnapshot {
            session_id: "ses_1".to_string(),
            received_at_ms: 4_000,
            usage: SessionUsage {
                cost: 0.50,
                input_tokens: 7_000,
                output_tokens: 1_500,
                cache_read_tokens: 1_000,
                ..SessionUsage::default()
            },
        });
        assert_eq!(
            ledger.unattributed("ses_1").unwrap().unattributed_tokens,
            2_420
        );
    }

    #[test]
    fn baseline_survives_a_reload() {
        let directory = tempfile::tempdir().unwrap();
        {
            let mut ledger = UsageLedger::load(Some(directory.path()));
            ledger.open_window("ses_1", None, 1_000);
            ledger.set_baseline(UsageSnapshot {
                session_id: "ses_1".to_string(),
                received_at_ms: 1_000,
                usage: SessionUsage {
                    cost: 0.40,
                    input_tokens: 5_000,
                    output_tokens: 1_000,
                    ..SessionUsage::default()
                },
            });
            ledger.record_snapshot(UsageSnapshot {
                session_id: "ses_1".to_string(),
                received_at_ms: 2_000,
                usage: SessionUsage {
                    cost: 0.50,
                    input_tokens: 6_000,
                    output_tokens: 1_000,
                    ..SessionUsage::default()
                },
            });
        }

        let mut reloaded = UsageLedger::load(Some(directory.path()));
        let baseline = reloaded.baseline("ses_1").unwrap();
        assert_eq!(baseline.usage.total_tokens(), 6_000);
        assert_eq!(baseline.usage.cost, 0.40);
        // No rows were recorded, so all 1_000 tokens above the restored
        // baseline are still unattributed. A restart did not re-baseline.
        assert_eq!(
            reloaded.unattributed("ses_1").unwrap().unattributed_tokens,
            1_000
        );
        // A later window in the reloaded process cannot overwrite it.
        assert!(!reloaded.set_baseline(UsageSnapshot {
            session_id: "ses_1".to_string(),
            received_at_ms: 9_000,
            usage: SessionUsage {
                input_tokens: 9_000,
                ..SessionUsage::default()
            },
        }));
        assert_eq!(
            reloaded.baseline("ses_1").unwrap().usage.total_tokens(),
            6_000
        );
    }

    #[test]
    fn standalone_sessions_never_report_unattributed_spend() {
        let mut ledger = UsageLedger::new();
        // OpenCode used directly against the same runtime: a cumulative
        // snapshot exists, but Vela never drove the session.
        ledger.record_snapshot(UsageSnapshot {
            session_id: "ses_standalone".to_string(),
            received_at_ms: 2_000,
            usage: SessionUsage {
                input_tokens: 999,
                ..SessionUsage::default()
            },
        });
        assert!(ledger.unattributed("ses_standalone").is_none());

        // Once Vela drives it, the pre-drive 999 tokens are baselined out:
        // they are not Vela spend, and no later snapshot has arrived yet.
        ledger.open_window("ses_standalone", None, 3_000);
        assert!(ledger.unattributed("ses_standalone").is_none());
        ledger.set_baseline(UsageSnapshot {
            session_id: "ses_standalone".to_string(),
            received_at_ms: 3_000,
            usage: SessionUsage {
                input_tokens: 999,
                ..SessionUsage::default()
            },
        });
        let value = ledger.unattributed("ses_standalone").unwrap();
        assert_eq!(value.baseline_total_tokens, 999);
        assert_eq!(value.unattributed_tokens, 0);
        assert_eq!(value.attribution, UNATTRIBUTED_LABEL);
    }

    #[test]
    fn empty_provider_model_and_agent_group_as_absent() {
        let mut ledger = UsageLedger::new();
        let mut item = row("ses_1", "msg_1", 1_500);
        item.provider.clear();
        item.model.clear();
        item.agent.clear();
        ledger.record(item);

        for groups in [
            ledger.totals_by_provider(),
            ledger.totals_by_model(),
            ledger.totals_by_agent(),
            ledger.totals_by_agent_for("ses_1", false),
        ] {
            assert_eq!(groups.len(), 1);
            assert_eq!(groups[0].key, None, "absence must not be a sentinel string");
            assert!(groups[0].is_absent());
            assert_eq!(groups[0].label(), UNKNOWN_GROUP_LABEL);
        }
        assert_eq!(ledger.rows()[0].provider_key(), UNKNOWN_GROUP_LABEL);
        assert_eq!(ledger.rows()[0].provider_group(), None);
        assert_eq!(ledger.rows()[0].model_group(), None);
        assert_eq!(ledger.rows()[0].agent_group(), None);
    }

    #[test]
    fn labels_are_trimmed_and_a_literal_unknown_is_not_absent() {
        let mut ledger = UsageLedger::new();
        let mut spaced = row("ses_1", "msg_spaced", 1_500);
        spaced.provider = " anthropic ".to_string();
        spaced.model = " claude ".to_string();
        spaced.agent = " build ".to_string();
        ledger.record(spaced);
        let mut plain = row("ses_1", "msg_plain", 1_600);
        plain.provider = "anthropic".to_string();
        plain.model = "claude".to_string();
        plain.agent = "build".to_string();
        ledger.record(plain);

        let providers = ledger.totals_by_provider();
        assert_eq!(providers.len(), 1, "trimmed labels must share a bucket");
        assert_eq!(providers[0].key.as_deref(), Some("anthropic"));
        assert_eq!(providers[0].totals.messages, 2);
        assert_eq!(ledger.totals_by_model()[0].key.as_deref(), Some("claude"));
        assert_eq!(ledger.totals_by_agent()[0].key.as_deref(), Some("build"));

        let mut blank = row("ses_1", "msg_blank", 1_700);
        blank.provider = "   ".to_string();
        blank.model = "\t".to_string();
        blank.agent = " ".to_string();
        ledger.record(blank);
        let mut literal = row("ses_1", "msg_literal", 1_800);
        literal.provider = "unknown".to_string();
        literal.model = "unknown".to_string();
        literal.agent = "unknown".to_string();
        ledger.record(literal);

        let providers = ledger.totals_by_provider();
        assert_eq!(providers.len(), 3, "{providers:?}");
        let absent = providers.iter().find(|group| group.is_absent()).unwrap();
        assert_eq!(absent.totals.messages, 1, "whitespace-only must be absent");
        let real_unknown = providers
            .iter()
            .find(|group| group.key.as_deref() == Some("unknown"))
            .unwrap();
        assert_eq!(real_unknown.totals.messages, 1);
        assert_ne!(
            real_unknown.label(),
            absent.label(),
            "absent attribution must render distinctly from a real 'unknown'"
        );
    }

    #[test]
    fn a_terminal_stamped_before_the_window_does_not_close_it() {
        let mut ledger = UsageLedger::new();
        let opened = ledger.open_window("ses_1", None, 1_006);
        assert_eq!(opened.opened_at_ms, 1_006);

        // A previous client's terminal emitted before this window opened but
        // processed afterwards. It must stay open, and its turn's message must
        // be recordable.
        let outcome = ledger.close_window_for_terminal("ses_1", 991, 1_029);
        assert_eq!(outcome, TerminalClose::Stale);
        let open = ledger
            .window("ses_1")
            .expect("stale terminal closed the window")
            .clone();
        assert_eq!(open.opened_at_ms, 1_006);
        assert_eq!(open.closed_at_ms, None);
        assert!(ledger.record_windowed(row("ses_1", "current_turn", 1_033), &open));
        assert_eq!(ledger.rows().len(), 1);

        // The current turn's own terminal is stamped after the open and closes.
        let outcome = ledger.close_window_for_terminal("ses_1", 1_094, 1_100);
        let TerminalClose::Closed(closed) = outcome else {
            panic!("a current-turn terminal did not close: {outcome:?}");
        };
        assert_eq!(closed.closed_at_ms, Some(1_100));
        assert!(ledger.window("ses_1").is_none());
        assert!(!ledger.record_windowed(row("ses_1", "after_close", 1_101), &closed));
    }

    #[test]
    fn a_window_that_is_not_open_reports_no_window() {
        let mut ledger = UsageLedger::new();
        assert_eq!(
            ledger.close_window_for_terminal("ses_absent", 2_000, 2_000),
            TerminalClose::NoWindow
        );
    }

    #[test]
    fn a_new_prompt_closes_the_previous_window_without_reconcile() {
        let mut ledger = UsageLedger::new();
        let first = ledger.open_window("ses_1", None, 1_000);
        assert!(ledger.record_windowed(row("ses_1", "before", 1_500), &first));
        let closed = ledger
            .close_window_for_new_prompt("ses_1", 2_000)
            .expect("previous window was open");
        assert_eq!(closed.closed_at_ms, Some(2_000));

        let second = ledger.open_window("ses_1", None, 2_000);
        // A late message from the previous turn (created before the new
        // dispatch) is outside the new window and is not recorded.
        assert!(!ledger.record_windowed(row("ses_1", "late_previous", 1_999), &second));
        assert!(ledger.record_windowed(row("ses_1", "new_turn", 2_000), &second));
        assert_eq!(ledger.rows().len(), 2);
        assert!(ledger.rows().iter().all(|row| row.message_id != "late_previous"));
    }

    #[test]
    fn close_all_windows_stops_recording_after_disconnect() {
        let mut ledger = UsageLedger::new();
        let window = ledger.open_window("ses_1", None, 1_000);
        assert!(ledger.record_windowed(row("ses_1", "before", 1_500), &window));
        let closed = ledger.close_all_windows(2_000);
        assert_eq!(closed.len(), 1);
        assert_eq!(closed[0].closed_at_ms, Some(2_000));
        assert!(ledger.open_windows().is_empty());
        assert!(ledger.window("ses_1").is_none());
        // No window exists, so the live path has nothing to record against.
        assert_eq!(ledger.rows().len(), 1);
    }

    #[test]
    fn stale_windows_close_on_the_age_backstop() {
        let mut ledger = UsageLedger::new();
        ledger.open_window("ses_old", None, 1_000);
        ledger.open_window("ses_young", None, 5_000);
        // Exactly at the bound is not yet stale.
        let closed = ledger.close_stale_windows(6_000, 1_000);
        assert_eq!(closed.len(), 1);
        assert_eq!(closed[0].session_id, "ses_old");
        assert_eq!(closed[0].closed_at_ms, Some(6_000));
        assert!(ledger.window("ses_young").is_some());
        // One millisecond past the bound closes the rest.
        let closed = ledger.close_stale_windows(6_001, 1_000);
        assert_eq!(closed.len(), 1);
        assert_eq!(closed[0].session_id, "ses_young");
        assert!(ledger.open_windows().is_empty());
    }

    #[test]
    fn unattributed_subtracts_only_same_session_rows() {
        let mut ledger = UsageLedger::new();
        let window = ledger.open_window("p", None, 1_000);
        assert!(ledger.set_baseline(zero_snapshot("p", 1_000)));
        let mut parent = row("p", "parent_msg", 1_500);
        parent.input = 100;
        parent.cache_read = 0;
        parent.cache_write = 0;
        parent.output = 0;
        parent.reasoning = 0;
        parent.cost = Some(0.001);
        assert!(ledger.record_windowed(parent, &window));
        let mut child = row("c", "child_msg", 1_501);
        child.parent_session_id = Some("p".to_string());
        child.input = 300;
        child.cache_read = 0;
        child.cache_write = 0;
        child.output = 0;
        child.reasoning = 0;
        child.cost = Some(0.003);
        assert!(ledger.record_in_bounds(child, 1_000, 2_000));

        // live opencode v2.4.4: a parent's cumulative counters exclude child
        // sessions. 130 = 100 parent tokens + 30 hidden title/summary tokens.
        ledger.record_snapshot(UsageSnapshot {
            session_id: "p".to_string(),
            received_at_ms: 2_000,
            usage: SessionUsage {
                input_tokens: 130,
                cost: 0.003_5,
                ..SessionUsage::default()
            },
        });

        let value = ledger.unattributed("p").unwrap();
        assert_eq!(
            value.recorded_total_tokens, 100,
            "only same-session rows may be subtracted from the parent delta"
        );
        assert_eq!(value.unattributed_tokens, 30);
        assert_eq!(ledger.session_totals("p").total, 100);
        assert_eq!(ledger.session_totals("c").total, 300);
        assert_eq!(ledger.totals().total, 400);
        // Guard against the inverse mistake: subtracting descendants (400) or
        // folding children into the parent cumulative (430) changes the answer.
        assert_ne!(value.unattributed_tokens, 0);
        assert_ne!(value.unattributed_tokens, 330);
    }

    #[test]
    fn cost_keeps_the_runtime_reported_f64() {
        let mut ledger = UsageLedger::new();
        let mut item = row("ses_1", "msg_1", 1_500);
        item.cost = Some(0.012_345_678_901);
        ledger.record(item);
        assert_eq!(ledger.rows()[0].cost, Some(0.012_345_678_901));
        assert_eq!(ledger.totals().cost, 0.012_345_678_901);
        // Sub-cent values are not rounded on the way in or out.
        assert_ne!(ledger.rows()[0].cost, Some(0.01));
    }

    #[test]
    fn a_legacy_zero_cost_line_loads_as_a_reported_zero() {
        let directory = tempfile::tempdir().unwrap();
        let usage = directory.path().join(USAGE_DIR);
        fs::create_dir_all(&usage).unwrap();
        // Hand-written to look like a row produced before presence existed: a
        // concrete `cost: 0.0`, not a missing field.
        let mut legacy = serde_json::to_value(row("ses_1", "msg_legacy", 1_500)).unwrap();
        legacy["cost"] = serde_json::json!(0.0);
        fs::write(
            usage.join(LEDGER_FILE),
            format!("{}\n", serde_json::to_string(&legacy).unwrap()),
        )
        .unwrap();

        let ledger = UsageLedger::load(Some(directory.path()));
        assert_eq!(ledger.rows().len(), 1);
        assert_eq!(
            ledger.rows()[0].cost,
            Some(0.0),
            "an on-disk cost: 0.0 is a reported zero, not absence"
        );
        assert_eq!(ledger.totals().cost, 0.0);
        assert_eq!(ledger.totals().cost_missing, 0);
        assert!(ledger.warnings().is_empty(), "{:?}", ledger.warnings());
    }

    #[test]
    fn absent_cost_is_omitted_on_disk_and_counted_not_summed() {
        let directory = tempfile::tempdir().unwrap();
        let mut reported = row("ses_1", "msg_reported", 1_500);
        reported.cost = Some(0.0);
        let mut absent = row("ses_1", "msg_absent", 1_600);
        absent.cost = None;
        let mut tiny = row("ses_1", "msg_tiny", 1_700);
        tiny.cost = Some(0.000_000_6);

        let reported_line = serde_json::to_string(&reported).unwrap();
        assert!(
            reported_line.contains("\"cost\":0.0"),
            "a reported zero keeps its field: {reported_line}"
        );
        let absent_line = serde_json::to_string(&absent).unwrap();
        assert!(
            !absent_line.contains("\"cost\""),
            "an absent cost is written as an omitted field: {absent_line}"
        );

        let mut ledger = UsageLedger::load(Some(directory.path()));
        for item in [reported, absent, tiny] {
            ledger.record(item);
        }
        let totals = ledger.totals();
        assert_eq!(totals.messages, 3);
        assert_eq!(totals.cost, 0.000_000_6);
        assert_eq!(totals.cost_missing, 1, "the absent row is counted");

        let reloaded = UsageLedger::load(Some(directory.path()));
        assert_eq!(reloaded.rows()[1].cost, None);
        assert_eq!(reloaded.totals().cost_missing, 1);
        assert_eq!(reloaded.totals().cost, 0.000_000_6);
    }

    #[test]
    fn torn_final_jsonl_line_is_skipped_on_load() {
        let directory = tempfile::tempdir().unwrap();
        let usage = directory.path().join(USAGE_DIR);
        fs::create_dir_all(&usage).unwrap();
        let first = serde_json::to_string(&row("ses_1", "msg_1", 1_500)).unwrap();
        let second = serde_json::to_string(&row("ses_1", "msg_2", 1_600)).unwrap();
        fs::write(
            usage.join(LEDGER_FILE),
            format!("{first}\n{second}\n{{\"session_id\":\"ses_1\",\"mess"),
        )
        .unwrap();

        let ledger = UsageLedger::load(Some(directory.path()));
        assert_eq!(ledger.rows().len(), 2);
        assert!(!ledger.warnings().is_empty());
        assert_eq!(ledger.totals().messages, 2);
    }

    #[test]
    fn totals_equal_a_naive_recomputation_from_the_same_rows() {
        let mut ledger = UsageLedger::new();
        for index in 0..25i64 {
            let mut item = row(
                if index % 2 == 0 { "ses_1" } else { "ses_2" },
                &format!("msg_{index}"),
                1_000 + index,
            );
            item.input = 10 + index as u64;
            item.output = 5;
            item.reasoning = 2;
            item.cache_read = 100 * index as u64;
            item.cache_write = 7;
            item.cost = Some(0.001 * index as f64);
            ledger.record(item);
        }
        // Independent arithmetic over the rows the ledger exposes.
        let (mut input, mut output, mut reasoning, mut cache_read, mut cache_write) =
            (0u64, 0u64, 0u64, 0u64, 0u64);
        let mut cost = 0.0f64;
        let mut cost_missing = 0u64;
        for item in ledger.rows() {
            input += item.input;
            output += item.output;
            reasoning += item.reasoning;
            cache_read += item.cache_read;
            cache_write += item.cache_write;
            match item.cost {
                Some(value) => cost += value,
                None => cost_missing += 1,
            }
        }
        let totals = ledger.totals();
        assert_eq!(totals.messages, ledger.rows().len() as u64);
        assert_eq!(totals.input, input);
        assert_eq!(totals.output, output);
        assert_eq!(totals.reasoning, reasoning);
        assert_eq!(totals.cache_read, cache_read);
        assert_eq!(totals.cache_write, cache_write);
        assert_eq!(totals.prompt, input + cache_read + cache_write);
        assert_eq!(totals.total, input + cache_read + cache_write + output + reasoning);
        assert!((totals.cost - cost).abs() < f64::EPSILON);
        assert_eq!(totals.cost_missing, cost_missing);
    }

    #[test]
    fn day_totals_use_an_explicit_boundary() {
        let mut ledger = UsageLedger::new();
        // 2024-01-01T23:30:00Z.
        let at_ms = 1_704_151_800_000;
        ledger.record(row("ses_1", "msg_1", at_ms));

        let utc = ledger.totals_by_day(DayBoundary::utc());
        assert_eq!(utc.len(), 1);
        assert_eq!(utc[0].day, "2024-01-01");
        assert_eq!(utc[0].totals.messages, 1);

        let east = ledger.totals_by_day(DayBoundary::offset_minutes(60));
        assert_eq!(east[0].day, "2024-01-02");
        let west = ledger.totals_by_day(DayBoundary::offset_minutes(-360));
        assert_eq!(west[0].day, "2024-01-01");
    }

    #[test]
    fn rows_snapshots_and_windows_survive_a_reload() {
        let directory = tempfile::tempdir().unwrap();
        {
            let mut ledger = UsageLedger::load(Some(directory.path()));
            ledger.record(row("ses_1", "msg_1", 1_500));
            ledger.record_snapshot(UsageSnapshot {
                session_id: "ses_1".to_string(),
                received_at_ms: 2_000,
                usage: SessionUsage {
                    output_tokens: 7,
                    ..SessionUsage::default()
                },
            });
            ledger.open_window("ses_2", Some("ses_1".to_string()), 1_200);
        }
        let mut reloaded = UsageLedger::load(Some(directory.path()));
        assert_eq!(reloaded.rows().len(), 1);
        assert_eq!(reloaded.totals().total, 1_080);
        assert_eq!(reloaded.snapshot("ses_1").unwrap().usage.output_tokens, 7);
        let recovered = reloaded.recovered_windows();
        assert_eq!(recovered.len(), 1);
        assert_eq!(recovered[0].session_id, "ses_2");
        assert_eq!(recovered[0].parent_session_id.as_deref(), Some("ses_1"));
        // Reaping a crash-left window never invents rows.
        assert_eq!(reloaded.reap_recovered_windows(9_999).len(), 1);
        assert!(reloaded.open_windows().is_empty());
        assert_eq!(reloaded.rows().len(), 1);
        assert_eq!(UsageLedger::load(Some(directory.path())).recovered_windows().len(), 0);
    }
}
