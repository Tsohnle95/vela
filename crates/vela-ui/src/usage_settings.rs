//! Settings > Usage.
//!
//! This page is a view over the engine's Vela-scoped token ledger. It never
//! estimates: every number below is an integer sum of the rows the engine
//! returned, and the cost is whatever the runtime reported.
//!
//! The ledger query API has no range-filtered aggregate, so a finite range is
//! applied to `usage_rows()` here and the surviving rows are folded. That is
//! the same fold the engine performs, over the same rows, and it keeps the
//! summary, chart, and tables consistent with one another. When the range is
//! "all", the rows are not filtered at all. Rows dated after the load time are
//! excluded as clock-skew artifacts and disclosed separately, so the totals,
//! chart, and tables always describe the same row set. Displayed costs are
//! integer display units summed after each row is rounded once, so visible
//! parts add up to the visible total.
//!
//! The page deliberately presents two different quantities:
//!
//! - **Generated** — the text the user got. It is the hero number.
//! - **Context re-read** — the prompt the provider re-read for every step.
//!   It is shown smaller, with its three parts, and never added to generated
//!   under a "total" headline. A one-line reply can re-read a large context
//!   because each agent step re-sends the conversation.
use super::*;

use std::collections::BTreeMap;

use vela_engine::usage_ledger::{
    DayBoundary, Totals, Unattributed, UsageRow, UNKNOWN_GROUP_LABEL,
};

const DAY_MS: i64 = 86_400_000;
const CHART_HEIGHT: f32 = 124.;
const CHART_MAX_DAYS: i64 = 370;

const SUBTITLE: &str = "Only turns Vela drove are counted.";
const TOKEN_UNIT: &str = "A token is the unit the provider counts and bills; it is not a word.";

/// How the runtime relates `tokens.reasoning` to `tokens.output`.
///
/// VERIFIED DISJOINT in `crates/vela-engine/tests/usage_proof.rs` (ignored
/// end-to-end proof against a controlled provider), which pins the mapping
/// `output = completion_tokens - reasoning_tokens` and
/// `reasoning = reasoning_tokens`. A real-session audit agrees: 5 of 19
/// messages have `reasoning > output` (2,709 vs 336; 3,759 vs 249), and the
/// session totals are reasoning 11,967 / output 10,054.
///
/// Generated text is therefore `output + reasoning`. [`generated_tokens`] is
/// the only expression that encodes this; the hero sub-line says
/// "includes N reasoning" accordingly, because reasoning is already inside the
/// hero value. `Included` is kept so a future provider change is a one-line
/// flip; if the runtime ever starts folding reasoning into output, select it
/// and the sub-line becomes "of which N reasoning".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReasoningRelation {
    #[allow(dead_code)]
    Included,
    Disjoint,
}

const REASONING_RELATION: ReasoningRelation = ReasoningRelation::Disjoint;

/// Generated text: the tokens the user actually received.
///
/// This is the single definition. Every hero, table, and chart value comes
/// through here so the page can never drift from the documented relation.
pub(crate) fn generated_tokens(output: u64, reasoning: u64) -> u64 {
    match REASONING_RELATION {
        ReasoningRelation::Included => output,
        ReasoningRelation::Disjoint => output.saturating_add(reasoning),
    }
}

/// Context re-read: the provider prompt, cache traffic included.
///
/// `input` excludes cache read/write, so all three parts belong here. `output`
/// and `reasoning` never do.
pub(crate) fn context_tokens(input: u64, cache_read: u64, cache_write: u64) -> u64 {
    input.saturating_add(cache_read).saturating_add(cache_write)
}

pub(crate) fn generated_of(totals: &Totals) -> u64 {
    generated_tokens(totals.output, totals.reasoning)
}

pub(crate) fn context_of(totals: &Totals) -> u64 {
    context_tokens(totals.input, totals.cache_read, totals.cache_write)
}

/// Cache warmth: the share of the re-read context that the provider served
/// from cache. A cold cache means the whole conversation was re-sent as fresh
/// input, which is the real explanation for a tiny reply re-reading 70k.
const COLD_CACHE_PERCENT: f64 = 25.0;
/// Do not call a short first call "cold": the insight is only useful once the
/// re-sent conversation is large enough to matter.
const COLD_CACHE_MIN_CONTEXT: u64 = 1_000;

pub(crate) fn cache_share_percent(totals: &Totals) -> Option<f64> {
    let context = context_of(totals);
    (context > 0).then(|| totals.cache_read as f64 * 100.0 / context as f64)
}

pub(crate) fn cache_is_cold(totals: &Totals) -> bool {
    let context = context_of(totals);
    context >= COLD_CACHE_MIN_CONTEXT
        && cache_share_percent(totals).is_some_and(|percent| percent < COLD_CACHE_PERCENT)
}

/// The cache-share sentence for a raw context/cache pair. The Usage page and
/// the agent-panel popup share this definition so both surfaces use the same
/// "cached" share of context, never a share of a generated+context sum.
pub(crate) fn cache_warmth_text(context: u64, cache_read: u64) -> String {
    if context == 0 {
        return "Cache share not recorded".to_string();
    }
    let percent = cache_read as f64 * 100.0 / context as f64;
    if context >= COLD_CACHE_MIN_CONTEXT && percent < COLD_CACHE_PERCENT {
        format!("{percent:.1}% cached · context was re-sent uncached")
    } else {
        format!("{percent:.1}% cached")
    }
}

fn cache_warmth_line(totals: &Totals) -> String {
    cache_warmth_text(context_of(totals), totals.cache_read)
}

/// The hero's supporting line, worded according to the documented relation.
fn reasoning_subline(totals: &Totals) -> String {
    if totals.reasoning == 0 {
        return "No reasoning reported".to_string();
    }
    match REASONING_RELATION {
        ReasoningRelation::Included => {
            format!("of which {} reasoning", format_tokens(totals.reasoning))
        }
        ReasoningRelation::Disjoint => {
            format!("includes {} reasoning", format_tokens(totals.reasoning))
        }
    }
}

/// Visible copy for the unattributable figure.
///
/// The engine computes this value as
/// `max((latest cumulative snapshot - baseline) - sum of recorded rows, 0)`,
/// so it is whatever the runtime reported for a Vela-driven session that has
/// no message row to attach to. That is not only hidden title/summary calls:
/// spend from another client on the same session between Vela turns lands here
/// too, and so does spend after Vela's window if a terminal event was ever
/// missed. The page cannot split those apart, so the copy must not claim to.
const UNATTRIBUTED_LABEL: &str = "Unaccounted usage";

const UNATTRIBUTED_RECORDED_DETAIL: &str = "Runtime-reported spend during sessions Vela drove that has no message to attach to. It can include hidden title and summary calls, and spend from other clients on the same session between Vela turns; Vela cannot split those apart. It is not any agent's tokens and is excluded from the headline summary totals. It is computed from lifetime session snapshots, so it is not range-scoped even when a range is selected.";

const UNATTRIBUTED_NOT_RECORDED_DETAIL: &str = "No runtime session snapshot and Vela-drive baseline have both been received for the sessions in this ledger yet, so there is no unaccounted-usage figure to report. It stays unknown here, never zero.";

/// Detail copy when at least one driven session is measured but at least one
/// other driven session has neither a baseline nor a snapshot. The measured
/// figure is a lower bound; saying so is the whole point of this disclosure.
const UNATTRIBUTED_PARTIAL_DETAIL: &str = "Runtime-reported spend during Vela-driven sessions that are fully measured. Not every driven session is measured yet, so this figure is incomplete: it is a lower bound, and the unmeasured sessions' spend is not represented. It is computed from lifetime session snapshots, so it is not range-scoped even when a range is selected.";

fn unattributed_partial_disclosure(uncovered: usize, driven: usize) -> String {
    format!(
        "{uncovered} of {driven} driven sessions have no baseline/snapshot yet; their spend is not in the unaccounted figure."
    )
}

/// A clock-skewed row is not dashboard data: its future date would otherwise
/// drag the chart window forward and hide every real day. The page excludes it
/// and says so, so the totals, bars, and tables still describe one row set.
fn future_rows_notice(count: usize) -> String {
    format!("{count} row(s) dated in the future are excluded; check your system clock.")
}

fn unattributed_detail(unattributed: &Option<UnattributedTotal>) -> &'static str {
    if unattributed.is_some() {
        UNATTRIBUTED_RECORDED_DETAIL
    } else {
        UNATTRIBUTED_NOT_RECORDED_DETAIL
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum UsageRange {
    Days7,
    #[default]
    Days30,
    Days90,
    All,
}

impl UsageRange {
    const fn days(self) -> Option<i64> {
        match self {
            Self::Days7 => Some(7),
            Self::Days30 => Some(30),
            Self::Days90 => Some(90),
            Self::All => None,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Days7 => "7 days",
            Self::Days30 => "30 days",
            Self::Days90 => "90 days",
            Self::All => "All",
        }
    }

    /// First millisecond inside the window. A "7 day" window is today plus the
    /// six previous UTC calendar days, matching the chart's seven bars.
    fn cutoff_ms(self, now_ms: i64) -> Option<i64> {
        self.days()
            .map(|days| day_start_ms(now_ms) - (days - 1) * DAY_MS)
    }

    fn detail(self) -> &'static str {
        match self {
            Self::Days7 => "Today and the six previous UTC calendar days.",
            Self::Days30 => "Today and the 29 previous UTC calendar days.",
            Self::Days90 => "Today and the 89 previous UTC calendar days.",
            Self::All => "Every recorded call in the ledger.",
        }
    }
}

pub(crate) fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or_default()
}

fn day_start_ms(at_ms: i64) -> i64 {
    at_ms.div_euclid(DAY_MS) * DAY_MS
}

// Every exact token figure the Usage UI prints goes through `format_tokens`.
// In tests it records each rendered string so a fixture can prove a removed
// combined figure is not present in the actual text, rather than only probing
// a selector that may never have existed.
#[cfg(test)]
thread_local! {
    static RENDERED_USAGE_TEXT: std::cell::RefCell<Vec<String>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Record one visible usage string for the anti-combination render test.
#[cfg(test)]
pub(crate) fn record_rendered_text(text: &str) {
    RENDERED_USAGE_TEXT.with(|log| log.borrow_mut().push(text.to_string()));
}

/// Drain the strings recorded by [`format_tokens`] and
/// [`record_rendered_text`] since the previous call.
#[cfg(test)]
pub(crate) fn take_rendered_text() -> Vec<String> {
    RENDERED_USAGE_TEXT.with(|log| std::mem::take(&mut *log.borrow_mut()))
}

/// Insert thousands separators into an exact integer. No abbreviation, no
/// rounding, no locale-dependent digits.
///
/// This is the one formatter for every exact token figure the Usage UI prints;
/// in tests it records the rendered string for the anti-combination test.
pub(crate) fn format_tokens(value: u64) -> String {
    let digits = value.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    #[cfg(test)]
    record_rendered_text(&out);
    out
}

/// The runtime reports a cost number, not a currency. Six decimals keep small
/// per-call costs visible without implying a symbol or an exchange rate.
///
/// Six decimals are the normal case, but a genuinely nonzero cost must never
/// render as `0.000000`: a measured value that looks like zero is the same
/// "absent vs zero" lie the rest of this page avoids. When six decimals would
/// erase every significant digit, the formatter falls back to the smallest
/// precision that shows one (e.g. `0.0000004`).
#[cfg(test)]
pub(crate) fn format_cost(value: f64) -> String {
    format_cost_with(value, cost_decimals_for(value))
}

/// Render at one precision. A report picks a single precision across its
/// summary, table cells, and totals so cells do not each round differently.
/// The page itself renders from integer units; this remains the test oracle
/// for the adaptive-precision rule.
#[cfg(test)]
pub(crate) fn format_cost_with(value: f64, decimals: usize) -> String {
    if value == 0.0 {
        return format!("{:.decimals$}", 0.0);
    }
    format!("{value:.decimals$}")
}

/// Round one row's cost to a report's display unit, `10^-decimals`, as an
/// integer. Costs are rendered by summing these units, so visible parts always
/// add up to the visible total instead of each being rounded independently.
pub(crate) fn cost_units(value: f64, decimals: usize) -> u128 {
    if !value.is_finite() || value <= 0.0 {
        return 0;
    }
    let scale = 10f64.powi(decimals as i32);
    (value * scale).round().max(0.0) as u128
}

/// Render an exact integer count of display units. This is deliberately not a
/// float format: `0.000001 + 0.000001` must render as the same text as the sum
/// of the two cells, including the last digit.
pub(crate) fn format_cost_units(units: u128, decimals: usize) -> String {
    let scale = 10u128.pow(decimals as u32);
    let whole = units / scale;
    let fraction = units % scale;
    if decimals == 0 {
        return whole.to_string();
    }
    format!("{whole}.{fraction:0width$}", width = decimals)
}

/// Visible copy for a cost that no row carried at all.
///
/// `UsageRow.cost` is `Option<f64>`: a missing field is `None` and a genuine
/// `0.0` (a free model) is `Some(0.0)`. Only the former is absent, so this copy
/// is selected by presence, never by whether the rounded value is zero.
pub(crate) const COST_NOT_REPORTED: &str = "not reported";

/// How many rows in this report had no cost field, for the cost card. A
/// reported `0.0` is not in this count.
pub(crate) fn cost_missing_notice(count: u64) -> String {
    if count == 1 {
        "1 row did not report a cost.".to_string()
    } else {
        format!("{count} rows did not report a cost.")
    }
}

/// Render a displayed cost. `reported == false` means no row in this aggregate
/// carried a cost at all, so the cell says "not reported". A reported row whose
/// rounded value is zero still renders `0.000000`: zero is a measurement, not
/// an absence.
pub(crate) fn format_reported_cost(units: u128, decimals: usize, reported: bool) -> String {
    if reported {
        format_cost_units(units, decimals)
    } else {
        COST_NOT_REPORTED.to_string()
    }
}

/// Smallest precision that does not round a nonzero value to zero. `6` is the
/// floor; 18 is enough to show every significant digit an `f64` can carry.
pub(crate) fn cost_decimals_for(value: f64) -> usize {
    if value == 0.0 || !value.is_finite() {
        return 6;
    }
    (6..=18)
        .find(|&decimals| {
            format!("{value:.decimals$}")
                .parse::<f64>()
                .is_ok_and(|rounded| rounded != 0.0)
        })
        .unwrap_or(18)
}

/// "as of HH:MM" for the load time. UTC, matching the UTC day buckets the page
/// charts; the aria label carries the timezone so the visible copy stays short.
pub(crate) fn format_clock(loaded_at_ms: i64) -> String {
    let minutes_into_day = loaded_at_ms.rem_euclid(DAY_MS) / 60_000;
    format!("{:02}:{:02}", minutes_into_day / 60, minutes_into_day % 60)
}

pub(crate) fn format_as_of(loaded_at_ms: i64) -> String {
    format!("as of {}", format_clock(loaded_at_ms))
}

fn truncate_warning(warning: &str) -> String {
    const MAX_CHARS: usize = 180;
    let mut chars = warning.chars();
    let head: String = chars.by_ref().take(MAX_CHARS).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct DaySlot {
    pub(crate) day: String,
    pub(crate) totals: Totals,
}

#[derive(Clone, Debug)]
pub(crate) struct GroupRow {
    pub(crate) key: String,
    pub(crate) totals: Totals,
    /// The row's displayed cost, as exact `10^-cost_decimals` units.
    pub(crate) cost_units: u128,
    /// At least one row in this group reported a cost. A group with a reported
    /// zero renders `0.000000`; a group with no reported cost says "not
    /// reported".
    pub(crate) cost_reported: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct SessionRow {
    pub(crate) session_id: String,
    pub(crate) parent_session_id: Option<String>,
    pub(crate) totals: Totals,
    /// The row's displayed cost, as exact `10^-cost_decimals` units.
    pub(crate) cost_units: u128,
    /// At least one row in this session reported a cost.
    pub(crate) cost_reported: bool,
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct UnattributedTotal {
    pub(crate) tokens: u64,
    pub(crate) cost: f64,
    pub(crate) sessions: usize,
}

/// How many driven sessions have a complete unattributable answer, out of every
/// session Vela has driven. `measured > 0 && uncovered > 0` is partial coverage:
/// the number is real for the measured sessions but is not the whole answer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Coverage {
    pub(crate) measured: usize,
    pub(crate) driven: usize,
}

impl Coverage {
    fn uncovered(self) -> usize {
        self.driven.saturating_sub(self.measured)
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Report {
    pub(crate) totals: Totals,
    pub(crate) days: Vec<DaySlot>,
    pub(crate) providers: Vec<GroupRow>,
    pub(crate) models: Vec<GroupRow>,
    pub(crate) agents: Vec<GroupRow>,
    pub(crate) sessions: Vec<SessionRow>,
    pub(crate) unattributed: Option<UnattributedTotal>,
    pub(crate) coverage: Coverage,
    pub(crate) has_any_rows: bool,
    pub(crate) row_count: usize,
    /// Rows dated after the report's load time. They are clock-skew artifacts,
    /// not dashboard data, so they are excluded from every figure and counted
    /// here for the visible notice.
    pub(crate) future_rows: usize,
    pub(crate) chart_truncated: bool,
    pub(crate) range: UsageRange,
    /// Load-time ledger warnings. A non-empty list is shown as a banner because
    /// skipped lines mean every number below may be understated.
    pub(crate) ledger_warnings: Vec<String>,
    /// Wall clock at load. The page renders "as of HH:MM" so a stale snapshot
    /// cannot be mistaken for a live one.
    pub(crate) loaded_at_ms: i64,
    /// One cost precision for every cell and total in this report, chosen so a
    /// nonzero cost is never displayed as zero and every cell rounds at the
    /// same precision instead of independently.
    pub(crate) cost_decimals: usize,
    /// The displayed total cost, as the exact sum of each row's rounded
    /// `10^-cost_decimals` units. It is what every visible part adds up to.
    pub(crate) cost_units: u128,
}

impl Report {
    /// A measured figure exists, but at least one driven session is not
    /// measured yet, so the figure is a lower bound rather than the answer.
    pub(crate) fn has_partial_coverage(&self) -> bool {
        self.unattributed.is_some()
            && self.coverage.measured > 0
            && self.coverage.uncovered() > 0
    }

    /// At least one row reported a cost. A report with no reported rows says
    /// "not reported" instead of claiming a measured zero.
    pub(crate) fn cost_reported(&self) -> bool {
        self.totals.messages > self.totals.cost_missing
    }

    /// Rows in this report whose payload carried no cost field.
    pub(crate) fn cost_missing(&self) -> u64 {
        self.totals.cost_missing
    }

    fn load(engine: &Engine, range: UsageRange, now_ms: i64) -> Self {
        let rows = engine.usage_rows();
        // Coverage walks every durable driven session, not just the sessions
        // with a row or an open window, so the denominator cannot miss a
        // driven session whose window already closed.
        let coverage = engine.usage_unattributable_coverage();
        let warnings = engine.usage_ledger_warnings();
        Self::build_with_coverage(
            rows,
            coverage.sessions,
            Coverage {
                measured: coverage.measured_sessions,
                driven: coverage.driven_sessions,
            },
            warnings,
            range,
            now_ms,
        )
    }

    #[cfg(test)]
    fn build(
        rows: Vec<UsageRow>,
        unattributed: Vec<Unattributed>,
        range: UsageRange,
        now_ms: i64,
    ) -> Self {
        let coverage = Coverage {
            measured: unattributed.len(),
            driven: unattributed.len(),
        };
        Self::build_with_coverage(rows, unattributed, coverage, Vec::new(), range, now_ms)
    }

    fn build_with_coverage(
        rows: Vec<UsageRow>,
        unattributed: Vec<Unattributed>,
        coverage: Coverage,
        ledger_warnings: Vec<String>,
        range: UsageRange,
        now_ms: i64,
    ) -> Self {
        let has_any_rows = !rows.is_empty();
        let cutoff = range.cutoff_ms(now_ms);
        // A future-dated row is a clock-skew artifact. Counting it would slide
        // the day-slot window past today and hide every real bar, so it is
        // excluded everywhere and disclosed separately instead.
        let is_future = |row: &UsageRow| row.created_at_ms > now_ms;
        let future_rows = rows
            .iter()
            .filter(|row| cutoff.is_none_or(|start| row.created_at_ms >= start))
            .filter(|row| is_future(row))
            .count();
        let in_range: Vec<&UsageRow> = rows
            .iter()
            .filter(|row| cutoff.is_none_or(|start| row.created_at_ms >= start))
            .filter(|row| !is_future(row))
            .collect();
        let totals = fold(in_range.iter().copied());

        let unattributed = if unattributed.is_empty() {
            None
        } else {
            Some(unattributed.into_iter().fold(
                UnattributedTotal::default(),
                |mut total, item| {
                    total.tokens = total.tokens.saturating_add(item.unattributed_tokens);
                    total.cost += item.unattributed_cost;
                    total.sessions += 1;
                    total
                },
            ))
        };

        // One display unit for the whole report. Each individual reported cost
        // is kept nonzero at this precision, so visible parts add up to the
        // visible total exactly. A row with no cost is not a zero: it is
        // excluded from the sum and counted separately.
        let mut cost_decimals = 6;
        for value in in_range
            .iter()
            .filter_map(|row| row.cost)
            .chain(unattributed.iter().map(|total| total.cost))
        {
            cost_decimals = cost_decimals.max(cost_decimals_for(value));
        }
        let total_cost_units = in_range
            .iter()
            .filter_map(|row| row.cost)
            .map(|cost| cost_units(cost, cost_decimals))
            .fold(0u128, u128::saturating_add);

        let day_map = group_days(&in_range);
        let (days, chart_truncated) = day_slots(range, now_ms, &day_map);

        let mut sessions: Vec<SessionRow> = {
            let mut map: BTreeMap<String, (Option<String>, Totals, u128, bool)> = BTreeMap::new();
            for row in &in_range {
                let entry = map.entry(row.session_id.clone()).or_insert_with(|| {
                    (row.parent_session_id.clone(), Totals::default(), 0, false)
                });
                if entry.0.is_none() {
                    entry.0 = row.parent_session_id.clone();
                }
                push_total(&mut entry.1, row);
                if let Some(cost) = row.cost {
                    entry.2 = entry.2.saturating_add(cost_units(cost, cost_decimals));
                    entry.3 = true;
                }
            }
            map.into_iter()
                .map(
                    |(session_id, (parent_session_id, totals, cost_units, cost_reported))| {
                        SessionRow {
                            session_id,
                            parent_session_id,
                            totals,
                            cost_units,
                            cost_reported,
                        }
                    },
                )
                .collect()
        };
        // Sorted by generated text (the hero metric), then by context as a
        // tie-break. Cost is never the sort key, so a giant context cannot push
        // a tiny generated row above real output.
        sessions.sort_by(|left, right| {
            generated_of(&right.totals)
                .cmp(&generated_of(&left.totals))
                .then_with(|| context_of(&right.totals).cmp(&context_of(&left.totals)))
                .then_with(|| left.session_id.cmp(&right.session_id))
        });

        let providers = group_rows(
            &in_range,
            |row| {
                row.provider_group()
                    .unwrap_or(UNKNOWN_GROUP_LABEL)
                    .to_string()
            },
            cost_decimals,
        );
        let models = group_rows(
            &in_range,
            |row| row.model_group().unwrap_or(UNKNOWN_GROUP_LABEL).to_string(),
            cost_decimals,
        );
        let agents = group_rows(
            &in_range,
            |row| row.agent_group().unwrap_or(UNKNOWN_GROUP_LABEL).to_string(),
            cost_decimals,
        );

        Self {
            totals,
            days,
            providers,
            models,
            agents,
            sessions,
            unattributed,
            coverage,
            has_any_rows,
            row_count: in_range.len(),
            future_rows,
            chart_truncated,
            range,
            ledger_warnings,
            loaded_at_ms: now_ms,
            cost_decimals,
            cost_units: total_cost_units,
        }
    }
}

fn push_total(totals: &mut Totals, row: &UsageRow) {
    // One fold definition, shared with the engine: token sums plus the rule
    // that only a reported cost enters `cost` and an absent one is counted.
    totals.push(row);
}

fn fold<'a>(rows: impl Iterator<Item = &'a UsageRow>) -> Totals {
    let mut totals = Totals::default();
    for row in rows {
        push_total(&mut totals, row);
    }
    totals
}

fn group_days(rows: &[&UsageRow]) -> BTreeMap<String, Totals> {
    let boundary = DayBoundary::utc();
    let mut map: BTreeMap<String, Totals> = BTreeMap::new();
    for row in rows {
        push_total(
            map.entry(boundary.day_key(row.created_at_ms)).or_default(),
            row,
        );
    }
    map
}

/// One slot per UTC calendar day in the window, zero days included so the chart
/// has a baseline tick instead of a gap. Future-dated rows are already excluded
/// by `Report::build`, so the window can never run past today.
fn day_slots(
    range: UsageRange,
    now_ms: i64,
    totals: &BTreeMap<String, Totals>,
) -> (Vec<DaySlot>, bool) {
    let boundary = DayBoundary::utc();
    let today = day_start_ms(now_ms);
    let latest = totals
        .keys()
        .next_back()
        .map(|day| day_start_from_key(day))
        .unwrap_or(today);
    let end = today.max(latest);
    let start = match range.days() {
        // A finite window starts at its cutoff, not a fixed number of days
        // before a future end, so "7 days" never silently grows backwards.
        Some(days) => today - (days - 1) * DAY_MS,
        None => totals
            .keys()
            .next()
            .map(|day| day_start_from_key(day))
            .unwrap_or(end),
    };
    let mut count = (end - start).div_euclid(DAY_MS) + 1;
    let truncated = count > CHART_MAX_DAYS;
    if truncated {
        count = CHART_MAX_DAYS;
    }
    let start = end - (count - 1) * DAY_MS;
    let days = (0..count)
        .map(|offset| {
            let day = boundary.day_key(start + offset * DAY_MS);
            let slot = totals.get(&day).copied().unwrap_or_default();
            DaySlot { day, totals: slot }
        })
        .collect();
    (days, truncated)
}

/// Convert a `YYYY-MM-DD` key back to its UTC midnight. Only used for "all",
/// where the first recorded day comes from the engine's own day key rather
/// than from a local date calculation.
fn day_start_from_key(day: &str) -> i64 {
    let mut parts = day.split('-');
    let (Some(year), Some(month), Some(day)) = (parts.next(), parts.next(), parts.next()) else {
        return 0;
    };
    let (Ok(year), Ok(month), Ok(day)) = (
        year.parse::<i64>(),
        month.parse::<u32>(),
        day.parse::<u32>(),
    ) else {
        return 0;
    };
    days_from_civil(year, month, day) * DAY_MS
}

/// Howard Hinnant's `days_from_civil`, the inverse of the engine's civil date
/// conversion. Used only to find the first bucket of the "all" chart.
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let yoe = year - era * 400;
    let month = i64::from(month);
    let doy = (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn group_rows(
    rows: &[&UsageRow],
    key: impl Fn(&UsageRow) -> String,
    cost_decimals: usize,
) -> Vec<GroupRow> {
    let mut map: BTreeMap<String, (Totals, u128, bool)> = BTreeMap::new();
    for row in rows {
        let entry = map.entry(key(row)).or_default();
        push_total(&mut entry.0, row);
        if let Some(cost) = row.cost {
            entry.1 = entry.1.saturating_add(cost_units(cost, cost_decimals));
            entry.2 = true;
        }
    }
    let mut groups: Vec<GroupRow> = map
        .into_iter()
        .map(|(key, (totals, cost_units, cost_reported))| GroupRow {
            key,
            totals,
            cost_units,
            cost_reported,
        })
        .collect();
    groups.sort_by(|left, right| {
        generated_of(&right.totals)
            .cmp(&generated_of(&left.totals))
            .then_with(|| context_of(&right.totals).cmp(&context_of(&left.totals)))
            .then_with(|| left.key.cmp(&right.key))
    });
    groups
}

// ---- page state -----------------------------------------------------------

/// Which daily series the one chart is showing. Each series is scaled to its
/// own maximum, so a large context never flattens generated bars to nothing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ChartSeries {
    #[default]
    Generated,
    Context,
}

impl ChartSeries {
    fn label(self) -> &'static str {
        match self {
            Self::Generated => "Generated",
            Self::Context => "Context re-read",
        }
    }

    fn value(self, totals: &Totals) -> u64 {
        match self {
            Self::Generated => generated_of(totals),
            Self::Context => context_of(totals),
        }
    }
}

#[derive(Default)]
pub(crate) struct UsageSettingsState {
    pub(crate) range: UsageRange,
    pub(crate) report: Option<Report>,
    /// Whether the page was visible on the previous frame, so entering the tab
    /// re-reads the ledger.
    pub(crate) visible: bool,
    /// The provider/model/agent/session tables and unattributable card live
    /// behind this disclosure so the default view stays quiet.
    pub(crate) details_open: bool,
    pub(crate) chart_series: ChartSeries,
    hovered_day: Option<String>,
}

impl VelaApp {
    pub(super) fn refresh_usage_report(&mut self) {
        self.usage_settings.report = Some(Report::load(
            &self.engine,
            self.usage_settings.range,
            now_ms(),
        ));
        self.usage_settings.hovered_day = None;
    }

    pub(super) fn refresh_usage(&mut self, cx: &mut Context<Self>) {
        self.refresh_usage_report();
        cx.notify();
    }

    pub(super) fn set_usage_range(&mut self, range: UsageRange, cx: &mut Context<Self>) {
        if self.usage_settings.range == range {
            return;
        }
        self.usage_settings.range = range;
        self.refresh_usage_report();
        cx.notify();
    }

    pub(super) fn render_settings_usage(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = Theme::default();
        let range_control = self.usage_range_card(cx);

        let harness_note = (self.active_harness() != vela_engine::harness::Harness::OpenCode)
            .then(|| self.usage_harness_note());

        let body = {
            let report = self.usage_settings.report.clone();
            let mut body = div()
                .w_full()
                .min_w_0()
                .flex()
                .flex_col()
                .child(range_control);
            if let Some(note) = harness_note {
                body = body.child(note);
            }
            // Load-time corruption is independent of the range, so the banner
            // is rendered before the per-range branch: an empty window must not
            // hide the fact that skipped lines may have put spend outside it.
            if let Some(warnings) = report
                .as_ref()
                .map(|report| report.ledger_warnings.as_slice())
                .filter(|warnings| !warnings.is_empty())
            {
                body = body.child(usage_ledger_warnings_banner(warnings, &theme));
            }
            // Future rows are excluded before any figure is folded, so the
            // notice belongs above the per-range branch: an otherwise empty
            // range still has to explain where those rows went.
            if let Some(count) = report
                .as_ref()
                .map(|report| report.future_rows)
                .filter(|count| *count > 0)
            {
                body = body.child(usage_future_rows_notice(count, &theme));
            }
            match report {
                Some(report) if !report.has_any_rows => body.child(usage_empty_state()),
                Some(report) if report.row_count == 0 => {
                    let empty = div()
                        .id("usage-range-empty")
                        .debug_selector(|| "usage-range-empty".into())
                        .mt(px(20.))
                        .w_full()
                        .min_w_0()
                        .child(crate::settings::callout(
                            "No usage in this range",
                            format!(
                                "No recorded call falls inside the selected window ({}). Choose a wider range or All.",
                                report.range.detail()
                            ),
                        ))
                        .into_any_element();
                    // Unaccounted usage is lifetime-scoped, not range-scoped, so
                    // it must stay reachable even when the window has no rows.
                    // Keep it behind Details: the empty default view must not
                    // promote the term or its number before its definition.
                    let mut page = body.child(empty);
                    if report.coverage.driven > 0 || report.unattributed.is_some() {
                        page = page.child(self.usage_details(&report, &theme, cx, false));
                    }
                    page
                }
                // One screen, top to bottom: hero generated text, the smaller
                // context row, cost, and one chart. There is no combined total
                // anywhere; the tables and unaccounted usage stay behind
                // Details.
                Some(report) => {
                    let mut page = body
                        .child(usage_hero_card(&report, &theme))
                        .child(usage_context_card(&report, &theme))
                        .child(usage_cost_card(&report, &theme));
                    if report.has_partial_coverage() {
                        page = page.child(usage_partial_coverage_notice(&report, &theme));
                    }
                    page.child(self.usage_chart_card(&report, &theme, cx))
                        .child(self.usage_details(&report, &theme, cx, true))
                }
                None => body.child(usage_empty_state()),
            }
        };

        // The one-line scope note now lives under the chart instead of in the
        // page header, so it sits beside the data it qualifies.
        self.render_settings_body("Token usage", "", body.into_any_element(), window, cx)
    }

    /// The range selector shares one compact bar with the freshness stamp and
    /// Refresh, so it costs a single line instead of a card of its own.
    fn usage_range_card(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::default();
        let as_of = self.usage_settings.report.as_ref().map(|report| {
            let clock = format_clock(report.loaded_at_ms);
            let text = format_as_of(report.loaded_at_ms);
            let aria = format!("Usage report loaded at {clock} UTC");
            div()
                .id("usage-as-of")
                .debug_selector(|| "usage-as-of".into())
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap(px(4.))
                .child(
                    div()
                        .id("usage-as-of-time")
                        .debug_selector(move || format!("usage-as-of-{clock}"))
                        .text_size(px(10.))
                        .text_color(theme.faint)
                        .role(Role::Status)
                        .aria_label(aria)
                        .child(text),
                )
                .child(
                    div()
                        .text_size(px(8.5))
                        .text_color(theme.faint)
                        .child("UTC"),
                )
        });
        let refresh = div()
            .id("usage-refresh")
            .debug_selector(|| "usage-refresh".into())
            .role(Role::Button)
            .aria_label("Refresh usage")
            .flex_shrink_0()
            .px(px(10.))
            .py(px(5.))
            .border_1()
            .border_color(theme.border_strong)
            .rounded(px(999.))
            .bg(theme.inset)
            .text_size(px(10.))
            .text_color(theme.text)
            .cursor_pointer()
            .hover(|style| style.text_color(theme.accent).border_color(theme.accent))
            .on_click(cx.listener(|this, _, _, cx| this.refresh_usage(cx)))
            .child("Refresh");
        let refresh = crate::scroll::focus_control(
            "usage-refresh",
            self.settings_scroll.clone(),
            true,
            refresh,
        );

        let ranges = [UsageRange::Days7, UsageRange::Days30, UsageRange::Days90, UsageRange::All]
            .into_iter()
            .map(|range| self.usage_range_pill(range, cx))
            .collect::<Vec<_>>();

        div()
            .id("usage-range-card")
            .debug_selector(|| "usage-range-card".into())
            .w_full()
            .min_w_0()
            .child(settings_list(
                div()
                    .w_full()
                    .min_w_0()
                    .px(px(14.))
                    .py(px(9.))
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_size(px(9.))
                            .font_weight(FontWeight::BOLD)
                            .text_color(theme.faint)
                            .child(crate::typography::TrackedText::new("RANGE", px(0.54))),
                    )
                    .child(
                        div()
                            .id("usage-range-group")
                            .debug_selector(|| "usage-range-group".into())
                            .role(Role::RadioGroup)
                            .aria_label("Usage range")
                            .flex_shrink_0()
                            .flex()
                            .gap(px(4.))
                            .children(ranges),
                    )
                    .child(div().flex_1())
                    .when_some(as_of, |row, as_of| row.child(as_of))
                    .child(refresh),
            ))
            .into_any_element()
    }

    fn usage_range_pill(&self, range: UsageRange, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::default();
        let selected = self.usage_settings.range == range;
        let selector = match range {
            UsageRange::Days7 => "usage-range-7",
            UsageRange::Days30 => "usage-range-30",
            UsageRange::Days90 => "usage-range-90",
            UsageRange::All => "usage-range-all",
        };
        let pill = div()
            .id(SharedString::from(selector))
            .debug_selector(move || selector.to_owned())
            .role(Role::RadioButton)
            .aria_label(range.label())
            .aria_selected(selected)
            .flex_shrink_0()
            .px(px(10.))
            .h(px(26.))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(7.))
            .border_1()
            .border_color(if selected { theme.accent } else { theme.border })
            .bg(if selected { theme.selected } else { theme.inset })
            .text_size(px(10.5))
            .font_weight(if selected {
                FontWeight::BOLD
            } else {
                FontWeight::MEDIUM
            })
            .text_color(if selected { theme.accent } else { theme.dim })
            .cursor_pointer()
            .hover(|style| style.text_color(theme.accent).border_color(theme.accent))
            .on_click(cx.listener(move |this, _, _, cx| this.set_usage_range(range, cx)))
            .child(range.label());
        pill.into_any_element()
    }

    fn set_usage_chart_series(&mut self, series: ChartSeries, cx: &mut Context<Self>) {
        if self.usage_settings.chart_series == series {
            return;
        }
        self.usage_settings.chart_series = series;
        self.usage_settings.hovered_day = None;
        cx.notify();
    }

    fn toggle_usage_details(&mut self, cx: &mut Context<Self>) {
        self.usage_settings.details_open = !self.usage_settings.details_open;
        cx.notify();
    }

    fn usage_harness_note(&self) -> AnyElement {
        let theme = Theme::default();
        let text = self.usage_harness_note_text();
        let note = div()
            .id("usage-harness-note")
            .debug_selector(|| "usage-harness-note".into())
            .mt(px(12.))
            .w_full()
            .min_w_0()
            .px(px(18.))
            .py(px(14.))
            .rounded(px(12.))
            .border_1()
            .border_color(theme.border)
            .bg(theme.panel)
            .flex()
            .items_center()
            .gap(px(18.))
            .child(crate::settings::badge("Harness"))
            .child(
                div()
                    .id("usage-harness-note-text")
                    .flex_1()
                    .min_w_0()
                    .text_size(px(10.5))
                    .line_height(relative(1.5))
                    .text_color(theme.dim)
                    .whitespace_normal()
                    .role(Role::Label)
                    .aria_label(text.clone())
                    .child(text),
            );
        note.into_any_element()
    }

    fn usage_harness_note_text(&self) -> String {
        format!(
            "{} is selected, and it has no ledger rows yet: its runtime adapter is not connected, so it reports no usage. Any rows below come from OpenCode sessions Vela drove.",
            self.active_harness().label()
        )
    }

    fn usage_chart_card(
        &self,
        report: &Report,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let series = self.usage_settings.chart_series;
        // Each series is scaled to its own maximum. A shared scale would flatten
        // a 1,400-token reply beside a 72,000-token context, which is exactly
        // the visual lie this page must avoid; the caption says so.
        let maximum = report
            .days
            .iter()
            .map(|day| series.value(&day.totals))
            .max()
            .unwrap_or(0);
        let hover = self.usage_settings.hovered_day.as_deref().and_then(|day| {
            report
                .days
                .iter()
                .find(|slot| slot.day == day)
                .map(|slot| (slot.day.clone(), series.value(&slot.totals)))
        });
        let caption = hover
            .map(|(day, value)| {
                format!(
                    "{day} · {} {}",
                    format_tokens(value),
                    match series {
                        ChartSeries::Generated => "generated tokens",
                        ChartSeries::Context => "context re-read tokens",
                    }
                )
            })
            .unwrap_or_else(|| "Hover a bar for its exact date and count.".to_string());

        let slot_count = report.days.len();
        let label_step = slot_count.div_ceil(7).max(1);
        let bars = report
            .days
            .iter()
            .enumerate()
            .map(|(index, slot)| {
                let day = slot.day.clone();
                let value = series.value(&slot.totals);
                let bar_height = if value == 0 || maximum == 0 {
                    2.
                } else {
                    2. + (CHART_HEIGHT - 2.) * (value as f32 / maximum as f32)
                };
                let aria = format!(
                    "{}: {} {}",
                    day,
                    format_tokens(value),
                    match series {
                        ChartSeries::Generated => "generated tokens",
                        ChartSeries::Context => "context re-read tokens",
                    }
                );
                let label_selector = format!("usage-day-{day}");
                let bar_id = SharedString::from(format!("usage-bar-{day}"));
                let hover_day = day.clone();
                let aria_label = aria.clone();
                let tick = index.is_multiple_of(label_step) || index + 1 == slot_count;
                let tick_label = if tick {
                    Some(day.get(5..).unwrap_or(&day).to_string())
                } else {
                    None
                };
                div()
                    .id(SharedString::from(format!("usage-day-{day}")))
                    .debug_selector(move || label_selector.clone())
                    .flex_1()
                    .min_w_0()
                    .h(px(CHART_HEIGHT + 40.))
                    .flex()
                    .flex_col()
                    .justify_end()
                    .items_center()
                    .gap(px(3.))
                    .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                        this.set_usage_hover(&hover_day, *hovered, cx)
                    }))
                    .child(
                        div()
                            .id(bar_id)
                            .w_full()
                            .min_w_0()
                            .h(px(bar_height))
                            .rounded_t(px(2.))
                            .bg(if value == 0 {
                                theme.border_strong
                            } else {
                                match series {
                                    ChartSeries::Generated => theme.accent,
                                    ChartSeries::Context => theme.dim,
                                }
                            })
                            .role(Role::Image)
                            .aria_label(aria_label),
                    )
                    .child(
                        div()
                            .h(px(14.))
                            .text_size(px(8.5))
                            .text_color(theme.faint)
                            .when_some(tick_label, |label, text| label.child(text)),
                    )
            })
            .collect::<Vec<_>>();

        let mut card = div()
            .id("usage-chart")
            .debug_selector(|| "usage-chart".into())
            .w_full()
            .min_w_0()
            .child(settings_list(
                div()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .w_full()
                            .min_w_0()
                            .px(px(18.))
                            .pt(px(13.))
                            .pb(px(8.))
                            .flex()
                            .items_center()
                            .gap(px(18.))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .child(
                                        div()
                                            .text_size(px(12.))
                                            .font_weight(FontWeight::BOLD)
                                            .child(match series {
                                                ChartSeries::Generated => "Generated per day",
                                                ChartSeries::Context => "Context re-read per day",
                                            }),
                                    )
                                    .child(
                                        div()
                                            .mt(px(3.))
                                            .text_size(px(9.5))
                                            .text_color(theme.faint)
                                            .whitespace_normal()
                                            .child("UTC calendar days. The two series are scaled separately and are never stacked."),
                                    ),
                            )
                            .child(
                                div()
                                    .id("usage-chart-series")
                                    .debug_selector(|| "usage-chart-series".into())
                                    .flex_shrink_0()
                                    .flex()
                                    .gap(px(4.))
                                    .child(self.usage_chart_series_pill(ChartSeries::Generated, cx))
                                    .child(self.usage_chart_series_pill(ChartSeries::Context, cx)),
                            ),
                    )
                    .child(
                        div()
                            .w_full()
                            .min_w_0()
                            .px(px(18.))
                            .pb(px(6.))
                            .flex()
                            .items_end()
                            .gap(px(2.))
                            .children(bars),
                    )
                    .child(
                        div()
                            .id("usage-chart-hover")
                            .debug_selector(|| "usage-chart-hover".into())
                            .w_full()
                            .min_w_0()
                            .px(px(18.))
                            .pb(px(10.))
                            .text_size(px(9.5))
                            .text_color(theme.dim)
                            .role(Role::Status)
                            .aria_label(caption.clone())
                            .child(caption),
                    )
                    // The page's scope note sits under the chart rather than in
                    // the header, beside the data it qualifies.
                    .child(
                        div()
                            .id("usage-scope-note")
                            .debug_selector(|| "usage-scope-note".into())
                            .w_full()
                            .min_w_0()
                            .px(px(18.))
                            .pb(px(12.))
                            .text_size(px(9.5))
                            .text_color(theme.faint)
                            .child(SUBTITLE),
                    ),
            ));
        if report.chart_truncated {
            card = card.child(
                div()
                    .px(px(18.))
                    .pb(px(10.))
                    .text_size(px(9.5))
                    .text_color(theme.faint)
                    .whitespace_normal()
                    .child(format!(
                        "The chart shows the last {CHART_MAX_DAYS} days. The numbers above cover every recorded day."
                    )),
            );
        }
        card.into_any_element()
    }

    fn usage_chart_series_pill(
        &self,
        series: ChartSeries,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = Theme::default();
        let selected = self.usage_settings.chart_series == series;
        let selector = match series {
            ChartSeries::Generated => "usage-chart-series-generated",
            ChartSeries::Context => "usage-chart-series-context",
        };
        div()
            .id(SharedString::from(selector))
            .debug_selector(move || selector.to_owned())
            .role(Role::RadioButton)
            .aria_label(series.label())
            .aria_selected(selected)
            .px(px(9.))
            .h(px(24.))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(6.))
            .border_1()
            .border_color(if selected { theme.accent } else { theme.border })
            .bg(if selected { theme.selected } else { theme.inset })
            .text_size(px(10.))
            .font_weight(FontWeight::MEDIUM)
            .text_color(if selected { theme.accent } else { theme.dim })
            .cursor_pointer()
            .hover(|style| style.text_color(theme.accent).border_color(theme.accent))
            .on_click(cx.listener(move |this, _, _, cx| this.set_usage_chart_series(series, cx)))
            .child(series.label())
            .into_any_element()
    }

    fn set_usage_hover(&mut self, day: &str, hovered: bool, cx: &mut Context<Self>) {
        let changed = if hovered {
            self.usage_settings.hovered_day.as_deref() != Some(day)
        } else {
            self.usage_settings.hovered_day.as_deref() == Some(day)
        };
        if !changed {
            return;
        }
        self.usage_settings.hovered_day = hovered.then(|| day.to_string());
        cx.notify();
    }

    /// Progressive disclosure: the tables and the unaccounted-usage card are
    /// one click away, so the default page is only the two figures, cost, and
    /// one chart. An empty range passes `breakdowns = false` and keeps only the
    /// lifetime-scoped unaccounted card reachable.
    fn usage_details(
        &self,
        report: &Report,
        theme: &Theme,
        cx: &mut Context<Self>,
        breakdowns: bool,
    ) -> AnyElement {
        let open = self.usage_settings.details_open;
        let toggle = div()
            .id("usage-details-toggle")
            .debug_selector(|| "usage-details-toggle".into())
            .role(Role::Button)
            .aria_label(if open {
                "Hide usage details"
            } else {
                "Show usage details"
            })
            .aria_expanded(open)
            .w_full()
            .min_w_0()
            .px(px(18.))
            .py(px(13.))
            .flex()
            .items_center()
            .gap(px(18.))
            .cursor_pointer()
            .hover(|style| style.bg(theme.inset))
            .on_click(cx.listener(|this, _, _, cx| this.toggle_usage_details(cx)))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .text_size(px(12.5))
                            .font_weight(FontWeight::BOLD)
                            .child("Details"),
                    )
                    .child(
                        div()
                            .mt(px(2.))
                            .text_size(px(10.))
                            .text_color(theme.faint)
                            .whitespace_normal()
                            .child(if breakdowns {
                                "Provider, model, agent, and session tables, plus unaccounted usage and its definition."
                            } else {
                                "Unaccounted usage is lifetime-scoped, so it remains available even when this range has no rows."
                            }),
                    ),
            )
            .child(crate::settings::badge(if open {
                "Hide details"
            } else {
                "Show details"
            }));
        let toggle = crate::scroll::focus_control(
            "usage-details-toggle",
            self.settings_scroll.clone(),
            true,
            toggle,
        );

        let mut section = div()
            .id("usage-details")
            .debug_selector(|| "usage-details".into())
            .mt(px(12.))
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .child(settings_list(toggle));
        if open {
            let mut content = div()
                .mt(px(12.))
                .w_full()
                .min_w_0()
                .flex()
                .flex_col()
                .child(self.usage_unattributed_card(report, theme));
            if breakdowns {
                content = content.child(div().mt(px(12.)).child(self.usage_breakdowns(report, theme)));
            }
            section = section.child(content);
        }
        section.into_any_element()
    }

    fn usage_breakdowns(&self, report: &Report, theme: &Theme) -> AnyElement {
        let providers = report
            .providers
            .iter()
            .map(|group| {
                TableRow::group(
                    group.key.clone(),
                    &group.totals,
                    group.cost_units,
                    group.cost_reported,
                    None,
                    report.cost_decimals,
                )
            })
            .collect();
        let models = report
            .models
            .iter()
            .map(|group| {
                TableRow::group(
                    group.key.clone(),
                    &group.totals,
                    group.cost_units,
                    group.cost_reported,
                    None,
                    report.cost_decimals,
                )
            })
            .collect();
        let agents = report
            .agents
            .iter()
            .map(|group| {
                TableRow::group(
                    group.key.clone(),
                    &group.totals,
                    group.cost_units,
                    group.cost_reported,
                    None,
                    report.cost_decimals,
                )
            })
            .collect();
        let sessions = report
            .sessions
            .iter()
            .map(|session| {
                let title = self
                    .sessions
                    .iter()
                    .find(|summary| summary.id == session.session_id)
                    .map(|summary| summary.display_title().to_string());
                let detail = title
                    .as_ref()
                    .filter(|title| *title != &session.session_id)
                    .map(|_| session.session_id.clone());
                let mut row = TableRow::group(
                    title.unwrap_or_else(|| session.session_id.clone()),
                    &session.totals,
                    session.cost_units,
                    session.cost_reported,
                    Some(SessionTag {
                        detail,
                        child: session.parent_session_id.is_some(),
                    }),
                    report.cost_decimals,
                );
                row.scope = Some("Recorded through Vela");
                row
            })
            .collect();

        let mut tables = div()
            .id("usage-breakdowns")
            .debug_selector(|| "usage-breakdowns".into())
            .w_full()
            .min_w_0()
            .flex()
            .flex_col();
        for (selector, title, detail, rows) in [
            (
                "usage-provider-table",
                "By provider",
                "Exact generated text and context re-read recorded for that provider. The two are separate columns and are never added together.",
                providers,
            ),
            (
                "usage-model-table",
                "By model",
                "Exact generated text and context re-read recorded for that model. The two are separate columns and are never added together.",
                models,
            ),
            (
                "usage-agent-table",
                "By agent",
                "Exact generated text and context re-read reported for that agent. The two are separate columns and are never added together.",
                agents,
            ),
            (
                "usage-session-table",
                "By session",
                "Every row is recorded through Vela only: it starts when Vela first drove the session, not when the session started, so it is not a session-lifetime total. Unaccounted usage is not included. Child sessions are subagent sessions.",
                sessions,
            ),
        ] {
            tables = tables.child(usage_table(selector, title, detail, rows, theme));
        }
        tables.into_any_element()
    }

    fn usage_unattributed_card(&self, report: &Report, theme: &Theme) -> AnyElement {
        let coverage = report.coverage;
        let uncovered = coverage.uncovered();
        let partial = report.unattributed.is_some() && coverage.measured > 0 && uncovered > 0;
        let measured = report.unattributed.filter(|_| coverage.measured > 0);
        let value = match measured {
            Some(total) => {
                // A measured snapshot always reports a cost number. A free
                // model's `0.0` is therefore a reported zero, not "missing";
                // only the no-snapshot case below is "not recorded".
                let cost = format_cost_units(
                    cost_units(total.cost, report.cost_decimals),
                    report.cost_decimals,
                );
                let cost_phrase = format!("{cost} cost");
                let sessions = if partial {
                    format!(
                        "{cost_phrase} · {} of {} driven sessions measured",
                        total.sessions, coverage.driven
                    )
                } else {
                    format!(
                        "{cost_phrase} · {} {}",
                        total.sessions,
                        if total.sessions == 1 {
                            "session"
                        } else {
                            "sessions"
                        }
                    )
                };
                div()
                    .flex_shrink_0()
                    .flex()
                    .flex_col()
                    .items_end()
                    .gap(px(2.))
                    .child(
                        div()
                            .debug_selector({
                                let selector = format!(
                                    "usage-unattributed-tokens-value-{}",
                                    format_tokens(total.tokens)
                                );
                                move || selector.clone()
                            })
                            .text_size(px(13.))
                            .font_weight(FontWeight::BOLD)
                            .text_color(theme.text)
                            .child(format_tokens(total.tokens)),
                    )
                    .child(div().text_size(px(10.)).text_color(theme.dim).child(sessions))
                    .into_any_element()
            }
            None => div()
                .id("usage-unattributed-not-recorded")
                .debug_selector(|| "usage-unattributed-not-recorded".into())
                .flex_shrink_0()
                .child(crate::settings::badge("Not recorded"))
                .into_any_element(),
        };
        let detail = if partial {
            UNATTRIBUTED_PARTIAL_DETAIL
        } else {
            unattributed_detail(&measured)
        };
        let mut card = div()
            .flex()
            .flex_col()
            .child(setting_row(UNATTRIBUTED_LABEL, detail, value));
        if partial {
            let disclosure = unattributed_partial_disclosure(uncovered, coverage.driven);
            let aria = disclosure.clone();
            card = card.child(
                div()
                    .id("usage-unattributed-partial-coverage")
                    .debug_selector(|| "usage-unattributed-partial-coverage".into())
                    .w_full()
                    .min_w_0()
                    .px(px(18.))
                    .pb(px(12.))
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(crate::settings::badge("Partial coverage"))
                    .child(
                        div()
                            .id("usage-unattributed-partial-coverage-text")
                            .debug_selector(move || {
                                format!(
                                    "usage-unattributed-partial-coverage-{uncovered}-of-{}",
                                    coverage.driven
                                )
                            })
                            .flex_1()
                            .min_w_0()
                            .text_size(px(10.))
                            .text_color(theme.red)
                            .whitespace_normal()
                            .role(Role::Status)
                            .aria_label(aria)
                            .child(disclosure),
                    ),
            );
        }
        div()
            .id("usage-unattributed")
            .debug_selector(|| "usage-unattributed".into())
            .w_full()
            .min_w_0()
            .child(settings_list(card))
            .into_any_element()
    }
}

struct SessionTag {
    detail: Option<String>,
    child: bool,
}

struct TableRow {
    name: String,
    detail: Option<String>,
    child: bool,
    /// Session rows carry "Recorded through Vela" so a Vela-window count is
    /// never mistaken for the runtime's session-lifetime total.
    scope: Option<&'static str>,
    generated: String,
    reasoning: String,
    context: String,
    input: String,
    cache_read: String,
    cache_write: String,
    cost: String,
    calls: String,
}

impl TableRow {
    fn group(
        name: String,
        totals: &Totals,
        cost_units: u128,
        cost_reported: bool,
        tag: Option<SessionTag>,
        cost_decimals: usize,
    ) -> Self {
        let (detail, child) = tag
            .map(|tag| (tag.detail, tag.child))
            .unwrap_or((None, false));
        Self {
            name,
            detail,
            child,
            scope: None,
            generated: format_tokens(generated_of(totals)),
            reasoning: format_tokens(totals.reasoning),
            context: format_tokens(context_of(totals)),
            input: format_tokens(totals.input),
            cache_read: format_tokens(totals.cache_read),
            cache_write: format_tokens(totals.cache_write),
            cost: format_reported_cost(cost_units, cost_decimals, cost_reported),
            calls: format_tokens(totals.messages),
        }
    }
}

/// The hero. Generated text is the only large number on the page; reasoning is
/// a supporting line, never a second bar or a second hero.
fn usage_hero_card(report: &Report, theme: &Theme) -> AnyElement {
    let totals = &report.totals;
    let generated = generated_of(totals);
    let generated_selector = format!("usage-hero-generated-value-{}", format_tokens(generated));
    let reasoning = if totals.reasoning == 0 {
        div()
            .debug_selector(|| "usage-hero-reasoning-none".into())
            .text_size(px(10.5))
            .text_color(theme.dim)
            .child("No reasoning reported")
            .into_any_element()
    } else {
        let selector = format!(
            "usage-hero-reasoning-value-{}",
            format_tokens(totals.reasoning)
        );
        div()
            .debug_selector(move || selector.clone())
            .text_size(px(10.5))
            .text_color(theme.dim)
            .child(reasoning_subline(totals))
            .into_any_element()
    };
    div()
        .id("usage-hero")
        .debug_selector(|| "usage-hero".into())
        .mt(px(12.))
        .w_full()
        .min_w_0()
        .child(settings_list(
            div()
                .w_full()
                .min_w_0()
                .px(px(22.))
                .pt(px(20.))
                .pb(px(16.))
                .flex()
                .flex_col()
                .child(
                    div()
                        .text_size(px(9.5))
                        .font_weight(FontWeight::BOLD)
                        .text_color(theme.faint)
                        .child(crate::typography::TrackedText::new(
                            "GENERATED TOKENS",
                            px(0.54),
                        )),
                )
                .child(
                    div()
                        .debug_selector(move || generated_selector.clone())
                        .mt(px(4.))
                        .text_size(px(44.))
                        .font_weight(FontWeight::BOLD)
                        .line_height(relative(1.05))
                        .text_color(theme.text)
                        .child(format_tokens(generated)),
                )
                .child(
                    div()
                        .mt(px(5.))
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(px(10.))
                        .child(reasoning)
                        .child(
                            div()
                                .text_size(px(9.5))
                                .text_color(theme.faint)
                                .child("The text you got."),
                        ),
                )
                .child(
                    div()
                        .mt(px(7.))
                        .text_size(px(9.5))
                        .text_color(theme.faint)
                        .child(format!("{} · Vela-driven turns", report.range.label())),
                )
                .child(
                    div()
                        .id("usage-token-unit")
                        .debug_selector(|| "usage-token-unit".into())
                        .mt(px(2.))
                        .text_size(px(9.5))
                        .text_color(theme.faint)
                        .whitespace_normal()
                        .child(TOKEN_UNIT),
                ),
        ))
        .into_any_element()
}

/// Context re-read sits below the hero and is visibly smaller. Its label and
/// decoding sentence are readable body copy, not faint 9px eyebrow text: this
/// is the sentence that explains why 69,826 is not 2,428.
fn usage_context_card(report: &Report, theme: &Theme) -> AnyElement {
    let totals = &report.totals;
    let context = context_of(totals);
    let context_selector = format!("usage-context-value-{}", format_tokens(context));
    let components = [
        ("usage-context-input-value", "Uncached input", totals.input),
        ("usage-context-cache-read-value", "Cache read", totals.cache_read),
        ("usage-context-cache-write-value", "Cache write", totals.cache_write),
    ];
    div()
        .id("usage-context")
        .debug_selector(|| "usage-context".into())
        .mt(px(12.))
        .w_full()
        .min_w_0()
        .child(settings_list(
            div()
                .w_full()
                .min_w_0()
                .px(px(22.))
                .pt(px(16.))
                .pb(px(15.))
                .flex()
                .flex_col()
                .child(
                    div()
                        .text_size(px(11.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.text)
                        .child("Context re-read"),
                )
                .child(
                    div()
                        .id("usage-context-explanation")
                        .debug_selector(|| "usage-context-explanation".into())
                        .mt(px(2.))
                        .text_size(px(11.5))
                        .line_height(relative(1.45))
                        .text_color(theme.dim)
                        .whitespace_normal()
                        .child("Not generated: every step re-sends the whole conversation, so a short reply can re-read a lot."),
                )
                .child(
                    div()
                        .debug_selector(move || context_selector.clone())
                        .mt(px(7.))
                        .text_size(px(18.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.dim)
                        .child(format_tokens(context)),
                )
                .child({
                    let warmth = cache_warmth_line(totals);
                    let selector = format!(
                        "usage-cache-warmth-{}",
                        cache_share_percent(totals)
                            .map(|percent| format!("{percent:.1}"))
                            .unwrap_or_else(|| "none".to_string())
                    );
                    div()
                        .id("usage-cache-warmth")
                        .debug_selector(move || selector.clone())
                        .mt(px(4.))
                        .text_size(px(9.5))
                        .text_color(if cache_is_cold(totals) {
                            theme.yellow
                        } else {
                            theme.faint
                        })
                        .whitespace_normal()
                        .child(warmth)
                })
                .child(
                    div()
                        .mt(px(13.))
                        .w_full()
                        .min_w_0()
                        .flex()
                        .flex_wrap()
                        .gap(px(28.))
                        .children(components.into_iter().map(|(selector, label, value)| {
                            let value_selector = format!("{selector}-{}", format_tokens(value));
                            div()
                                .flex()
                                .flex_col()
                                .min_w_0()
                                .child(
                                    div()
                                        .text_size(px(9.5))
                                        .text_color(theme.faint)
                                        .child(label),
                                )
                                .child(
                                    div()
                                        .debug_selector(move || value_selector.clone())
                                        .mt(px(1.))
                                        .text_size(px(12.5))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(theme.text)
                                        .child(format_tokens(value)),
                                )
                        })),
                ),
        ))
        .into_any_element()
}

/// Cost is reported and unitless. The displayed total is the exact sum of the
/// rounded reported row costs, never a separately rounded aggregate, so the
/// visible table cells always add up to it. A reported `0.0` renders
/// `0.000000`; only a report where no row carried a cost says "not reported".
/// Rows without a cost are excluded from the sum and counted in a visible line.
fn usage_cost_card(report: &Report, theme: &Theme) -> AnyElement {
    let cost = format_reported_cost(
        report.cost_units,
        report.cost_decimals,
        report.cost_reported(),
    );
    let cost_selector = format!("usage-cost-value-{cost}");
    let missing = report.cost_missing();
    let mut labels = div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .child(
            div()
                .text_size(px(11.5))
                .font_weight(FontWeight::BOLD)
                .child("Cost (reported)"),
        )
        .child(
            div()
                .mt(px(2.))
                .text_size(px(9.5))
                .text_color(theme.faint)
                .whitespace_normal()
                .child("Unitless value, not a currency. Sums only rows that reported a cost; excludes unaccounted usage."),
        );
    if missing > 0 {
        labels = labels.child(
            div()
                .id("usage-cost-missing")
                .debug_selector(move || format!("usage-cost-missing-{missing}"))
                .mt(px(2.))
                .text_size(px(9.5))
                .text_color(theme.yellow)
                .whitespace_normal()
                .role(Role::Status)
                .child(cost_missing_notice(missing)),
        );
    }
    div()
        .id("usage-cost")
        .debug_selector(|| "usage-cost".into())
        .mt(px(12.))
        .w_full()
        .min_w_0()
        .child(settings_list(
            div()
                .w_full()
                .min_w_0()
                .px(px(22.))
                .py(px(14.))
                .flex()
                .flex_col()
                .child(
                    div()
                        .w_full()
                        .min_w_0()
                        .flex()
                        .items_center()
                        .gap(px(18.))
                        .child(labels)
                        .child(
                            div()
                                .debug_selector(move || cost_selector.clone())
                                .flex_shrink_0()
                                .text_size(px(17.))
                                .font_weight(FontWeight::BOLD)
                                .text_color(theme.text)
                                .child(cost),
                        ),
                )
        ))
        .into_any_element()
}

/// Future-dated rows never enter the totals, chart, or tables. The notice is
/// the only place they are mentioned, and it says why they are absent.
fn usage_future_rows_notice(count: usize, theme: &Theme) -> AnyElement {
    let text = future_rows_notice(count);
    div()
        .id("usage-future-rows-notice")
        .debug_selector(move || format!("usage-future-rows-notice-{count}"))
        .mt(px(12.))
        .w_full()
        .min_w_0()
        .px(px(18.))
        .py(px(11.))
        .rounded(px(10.))
        .border_1()
        .border_color(theme.yellow)
        .bg(theme.inset)
        .flex()
        .items_center()
        .gap(px(8.))
        .child(crate::settings::badge("Future rows"))
        .child(
            div()
                .id("usage-future-rows-text")
                .flex_1()
                .min_w_0()
                .text_size(px(10.))
                .text_color(theme.dim)
                .whitespace_normal()
                .role(Role::Status)
                .aria_label(text.clone())
                .child(text),
        )
        .into_any_element()
}

/// A compact honesty line. The full measured figure and its explanation live
/// in Details; partial coverage must still be visible without opening it.
fn usage_partial_coverage_notice(report: &Report, theme: &Theme) -> AnyElement {
    let coverage = report.coverage;
    let uncovered = coverage.uncovered();
    div()
        .id("usage-partial-coverage-notice")
        .debug_selector(move || {
            format!(
                "usage-partial-coverage-notice-{uncovered}-of-{}",
                coverage.driven
            )
        })
        .mt(px(12.))
        .w_full()
        .min_w_0()
        .px(px(18.))
        .py(px(11.))
        .rounded(px(10.))
        .border_1()
        .border_color(theme.border)
        .bg(theme.inset)
        .flex()
        .items_center()
        .gap(px(8.))
        .child(crate::settings::badge("Partial coverage"))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(px(9.5))
                .text_color(theme.dim)
                .whitespace_normal()
                .child(format!(
                    "{} Open Details for the measured figure.",
                    unattributed_partial_disclosure(uncovered, coverage.driven)
                )),
        )
        .into_any_element()
}

fn usage_table(
    selector: &'static str,
    title: &'static str,
    detail: &'static str,
    rows: Vec<TableRow>,
    theme: &Theme,
) -> AnyElement {
    let columns = [
        ("GENERATED", 118.),
        ("CONTEXT RE-READ", 188.),
        ("COST", 84.),
        ("CALLS", 50.),
    ];
    let header = {
        let mut header = div()
            .w_full()
            .min_w_0()
            .px(px(18.))
            .py(px(7.))
            .border_t_1()
            .border_b_1()
            .border_color(theme.border)
            .bg(theme.inset)
            .flex()
            .items_center()
            .gap(px(10.))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(px(9.))
                    .font_weight(FontWeight::BOLD)
                    .text_color(theme.faint)
                    .child("NAME"),
            );
        for (label, width) in columns {
            header = header.child(
                div()
                    .w(px(width))
                    .flex_shrink_0()
                    .text_size(px(9.))
                    .font_weight(FontWeight::BOLD)
                    .text_color(theme.faint)
                    .text_right()
                    .child(label),
            );
        }
        header
    };

    let mut body = div().flex().flex_col();
    for (index, row) in rows.into_iter().enumerate() {
        let name = div()
            .flex_1()
            .min_w_0()
            .flex()
            .items_center()
            .gap(px(6.))
            .child(
                div()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .overflow_hidden()
                            .text_size(px(11.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.text)
                            .child(row.name),
                    )
                    .when_some(row.detail, |cell, detail| {
                        cell.child(
                            div()
                                .overflow_hidden()
                                .text_size(px(9.))
                                .text_color(theme.faint)
                                .child(detail),
                        )
                    })
                    .when_some(row.scope, |cell, scope| {
                        let selector = format!("{selector}-scope");
                        cell.child(
                            div()
                                .debug_selector(move || selector.clone())
                                .text_size(px(8.))
                                .text_color(theme.faint)
                                .child(scope),
                        )
                    }),
            )
            .when(row.child, |cell| {
                let selector = format!("{selector}-child");
                cell.child(
                    div()
                        .debug_selector(move || selector.clone())
                        .child(crate::settings::badge("Child")),
                )
            });

        let generated_selector = format!(
            "{selector}-row-{index}-generated-{}",
            row.generated
        );
        let mut generated_cell = div()
            .debug_selector(move || generated_selector.clone())
            .w(px(118.))
            .flex_shrink_0()
            .flex()
            .flex_col()
            .items_end()
            .child(
                div()
                    .text_size(px(10.5))
                    .font_weight(FontWeight::BOLD)
                    .text_color(theme.text)
                    .child(row.generated.clone()),
            );
        if row.reasoning != "0" {
            generated_cell = generated_cell.child(
                div()
                    .text_size(px(8.))
                    .text_color(theme.faint)
                    .child(format!("of which {} reasoning", row.reasoning)),
            );
        }

        let context_selector = format!("{selector}-row-{index}-context-{}", row.context);
        let input_selector = format!("{selector}-row-{index}-input-{}", row.input);
        let read_selector = format!(
            "{selector}-row-{index}-cache-read-{}",
            row.cache_read
        );
        let write_selector = format!(
            "{selector}-row-{index}-cache-write-{}",
            row.cache_write
        );
        let context_cell = div()
            .debug_selector(move || context_selector.clone())
            .w(px(188.))
            .flex_shrink_0()
            .flex()
            .flex_col()
            .items_end()
            .child(
                div()
                    .text_size(px(10.5))
                    .font_weight(FontWeight::BOLD)
                    .text_color(theme.text)
                    .child(row.context),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(5.))
                    .child(
                        div()
                            .debug_selector(move || input_selector.clone())
                            .text_size(px(8.))
                            .text_color(theme.faint)
                            .child(format!("in {}", row.input)),
                    )
                    .child(
                        div()
                            .debug_selector(move || read_selector.clone())
                            .text_size(px(8.))
                            .text_color(theme.faint)
                            .child(format!("read {}", row.cache_read)),
                    )
                    .child(
                        div()
                            .debug_selector(move || write_selector.clone())
                            .text_size(px(8.))
                            .text_color(theme.faint)
                            .child(format!("write {}", row.cache_write)),
                    ),
            );

        let cost_selector = format!("{selector}-row-{index}-cost-{}", row.cost);
        let calls_selector = format!("{selector}-row-{index}-calls-{}", row.calls);
        let line = div()
            .debug_selector({
                let selector = format!("{selector}-row-{index}");
                move || selector.clone()
            })
            .w_full()
            .min_w_0()
            .px(px(18.))
            .py(px(8.))
            .border_b_1()
            .border_color(theme.border_soft)
            .flex()
            .items_center()
            .gap(px(10.))
            .child(name)
            .child(generated_cell)
            .child(context_cell)
            .child(
                div()
                    .debug_selector(move || cost_selector.clone())
                    .w(px(84.))
                    .flex_shrink_0()
                    .text_size(px(10.5))
                    .text_color(theme.text)
                    .text_right()
                    .child(row.cost),
            )
            .child(
                div()
                    .debug_selector(move || calls_selector.clone())
                    .w(px(50.))
                    .flex_shrink_0()
                    .text_size(px(10.5))
                    .text_color(theme.dim)
                    .text_right()
                    .child(row.calls),
            );
        body = body.child(line);
    }

    div()
        .debug_selector(move || selector.to_owned())
        .w_full()
        .min_w_0()
        .mb(px(12.))
        .child(settings_list(
            div()
                .flex()
                .flex_col()
                .child(
                    div()
                        .px(px(18.))
                        .pt(px(14.))
                        .pb(px(9.))
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .text_size(px(12.))
                                .font_weight(FontWeight::BOLD)
                                .child(title),
                        )
                        .child(
                            div()
                                .mt(px(3.))
                                .text_size(px(10.))
                                .text_color(theme.faint)
                                .whitespace_normal()
                                .child(detail),
                        ),
                )
                .child(header)
                .child(body),
        ))
        .into_any_element()
}

fn usage_ledger_warnings_banner(warnings: &[String], theme: &Theme) -> AnyElement {
    let count = warnings.len();
    let headline = format!("{count} ledger line(s) could not be read; totals may be understated");
    let first = truncate_warning(&warnings[0]);
    let aria = headline.clone();
    div()
        .id("usage-ledger-warnings")
        .debug_selector(|| "usage-ledger-warnings".into())
        .mt(px(12.))
        .w_full()
        .min_w_0()
        .px(px(18.))
        .py(px(14.))
        .rounded(px(12.))
        .border_1()
        .border_color(theme.red)
        .bg(theme.inset)
        .flex()
        .items_start()
        .gap(px(12.))
        .child(crate::settings::badge("Ledger warning"))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(3.))
                .child(
                    div()
                        .id("usage-ledger-warnings-count")
                        .debug_selector(move || format!("usage-ledger-warnings-count-{count}"))
                        .text_size(px(11.5))
                        .font_weight(FontWeight::BOLD)
                        .text_color(theme.red)
                        .whitespace_normal()
                        .role(Role::Status)
                        .aria_label(aria)
                        .child(headline),
                )
                .child(
                    div()
                        .debug_selector(|| "usage-ledger-warnings-first".into())
                        .text_size(px(10.))
                        .text_color(theme.dim)
                        .whitespace_normal()
                        .child(first),
                ),
        )
        .into_any_element()
}

fn usage_empty_state() -> AnyElement {
    let theme = Theme::default();
    div()
        .id("usage-empty-state")
        .debug_selector(|| "usage-empty-state".into())
        .mt(px(20.))
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .child(crate::settings::callout(
            "No usage recorded yet",
            "This ledger reports message-level rows for turns Vela drove. Start a turn in a session Vela drives and its reported usage will appear here; sessions Vela never drove are not counted.",
        ))
        .child(
            div()
                .mt(px(8.))
                .mx(px(2.))
                .text_size(px(9.5))
                .text_color(theme.faint)
                .whitespace_normal()
                .child("Nothing below is shown as zero: there is no recorded call to total."),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use vela_core::session::SessionUsage;
    use vela_engine::usage_ledger::{UsageRow, UsageSnapshot};

    fn row(
        session: &str,
        message: &str,
        created_at_ms: i64,
        totals: (u64, u64, u64, u64, u64),
        cost: f64,
    ) -> UsageRow {
        UsageRow {
            session_id: session.to_string(),
            parent_session_id: None,
            message_id: message.to_string(),
            provider: "anthropic".to_string(),
            model: "claude-sonnet".to_string(),
            agent: "build".to_string(),
            created_at_ms,
            recorded_at_ms: created_at_ms + 1,
            input: totals.0,
            output: totals.1,
            reasoning: totals.2,
            cache_read: totals.3,
            cache_write: totals.4,
            cost: Some(cost),
            finish: Some("stop".to_string()),
        }
    }

    /// A row whose runtime payload carried no `cost` field. Serialized through
    /// `UsageRow`, the field is omitted entirely, so a reload sees `None`.
    fn costless_row(
        session: &str,
        message: &str,
        created_at_ms: i64,
        totals: (u64, u64, u64, u64, u64),
    ) -> UsageRow {
        let mut row = row(session, message, created_at_ms, totals, 0.0);
        row.cost = None;
        row
    }

    struct Fixture {
        _data: Option<tempfile::TempDir>,
        engine: Engine,
        runtime: tokio::runtime::Runtime,
    }

    impl Fixture {
        fn spawn(rows: &[UsageRow], snapshots: &[UsageSnapshot]) -> Self {
            Self::spawn_with_baselines(rows, snapshots, &[])
        }

        fn spawn_with_baselines(
            rows: &[UsageRow],
            snapshots: &[UsageSnapshot],
            baselines: &[UsageSnapshot],
        ) -> Self {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let (directory, data_dir) = if rows.is_empty() && snapshots.is_empty() {
                (None, None)
            } else {
                let directory = tempfile::tempdir().unwrap();
                let usage = directory.path().join(vela_engine::usage_ledger::USAGE_DIR);
                fs::create_dir_all(&usage).unwrap();
                let ledger = rows
                    .iter()
                    .map(|row| serde_json::to_string(row).unwrap())
                    .collect::<Vec<_>>()
                    .join("\n");
                fs::write(usage.join(vela_engine::usage_ledger::LEDGER_FILE), ledger).unwrap();
                let snapshot_text = snapshots
                    .iter()
                    .map(|snapshot| serde_json::to_string(snapshot).unwrap())
                    .collect::<Vec<_>>()
                    .join("\n");
                fs::write(
                    usage.join(vela_engine::usage_ledger::SNAPSHOT_FILE),
                    snapshot_text,
                )
                .unwrap();
                // `unattributed` only looks above the drive baseline captured
                // when Vela first drove the session. Write that baseline the
                // same way the engine persists it.
                if !baselines.is_empty() {
                    let windows = serde_json::json!({
                        "windows": [],
                        "driven": rows
                            .iter()
                            .map(|row| row.session_id.clone())
                            .collect::<Vec<_>>(),
                        "baselines": baselines,
                    });
                    fs::write(
                        usage.join(vela_engine::usage_ledger::WINDOWS_FILE),
                        serde_json::to_vec_pretty(&windows).unwrap(),
                    )
                    .unwrap();
                }
                let data_dir = Some(directory.path().to_path_buf());
                (Some(directory), data_dir)
            };
            let engine = Engine::spawn(
                vela_engine::EngineConfig {
                    data_dir,
                    ..Default::default()
                },
                runtime.handle(),
            );
            Self {
                _data: directory,
                engine,
                runtime,
            }
        }

        fn settings(&self) -> Settings {
            self.engine.settings()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let engine = self.engine.clone();
            self.runtime.block_on(engine.shutdown_and_wait());
        }
    }

    #[gpui::test]
    fn usage_settings_open_from_the_nav_and_render_the_summary(cx: &mut gpui::TestAppContext) {
        let fixture = Fixture::spawn(&[row("ses_1", "msg_1", now_ms() - 1_000, (10, 5, 2, 100, 7), 0.25)], &[]);
        let settings = fixture.settings();
        let pending = Rc::new(RefCell::new(PendingOpenPaths::default()));
        let engine = fixture.engine.clone();
        let (app, cx) =
            cx.add_window_view(move |_, cx| VelaApp::new(engine, settings, None, pending, cx));
        cx.simulate_resize(size(px(1200.), px(2400.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(1200.), px(2400.)), |_, _| {
                app.clone().into_any_element()
            });
        };
        app.update(cx, |app, _| {
            app.settings_open = true;
            app.settings_section = SettingsSection::Appearance;
        });
        draw(cx);
        let nav = cx
            .debug_bounds("settings-nav-Usage")
            .expect("Usage is listed in the Settings sidebar");
        cx.simulate_click(nav.center(), gpui::Modifiers::default());
        draw(cx);
        assert_eq!(
            app.read_with(cx, |app, _| app.settings_section),
            SettingsSection::Usage
        );
        assert!(cx.debug_bounds("usage-range-card").is_some());
        assert!(cx.debug_bounds("usage-hero").is_some());
        assert!(cx.debug_bounds("usage-context").is_some());
        assert!(cx.debug_bounds("usage-cost").is_some());
        assert!(cx.debug_bounds("usage-chart").is_some());
        assert!(
            cx.debug_bounds("usage-provider-table").is_none(),
            "the tables stay behind Details by default"
        );
        assert!(cx.debug_bounds("usage-details").is_some());
        assert!(cx.debug_bounds("usage-empty-state").is_none());

        let details = cx
            .debug_bounds("usage-details-toggle")
            .expect("Details is an operable disclosure");
        cx.simulate_click(details.center(), gpui::Modifiers::default());
        draw(cx);
        assert!(cx.debug_bounds("usage-provider-table").is_some());
        assert!(cx.debug_bounds("usage-model-table").is_some());
        assert!(cx.debug_bounds("usage-agent-table").is_some());
        assert!(cx.debug_bounds("usage-session-table").is_some());
        assert!(cx.debug_bounds("usage-unattributed").is_some());
    }

    #[gpui::test]
    fn hero_and_context_render_exact_grouped_integers(cx: &mut gpui::TestAppContext) {
        // output 200,000 + reasoning 100,000 = generated 300,000.
        // input 1,000,000 + cache read 10,000,000 + cache write 1,045,678 =
        // context 12,045,678. They must never be shown as one 12,345,678 total.
        let fixture = Fixture::spawn(
            &[row(
                "ses_1",
                "msg_1",
                now_ms() - 1_000,
                (1_000_000, 200_000, 100_000, 10_000_000, 1_045_678),
                0.5,
            )],
            &[],
        );
        let settings = fixture.settings();
        let pending = Rc::new(RefCell::new(PendingOpenPaths::default()));
        let engine = fixture.engine.clone();
        let (app, cx) =
            cx.add_window_view(move |_, cx| VelaApp::new(engine, settings, None, pending, cx));
        cx.simulate_resize(size(px(1200.), px(2400.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(1200.), px(2400.)), |_, _| {
                app.clone().into_any_element()
            });
        };
        app.update(cx, |app, _| {
            app.settings_open = true;
            app.settings_section = SettingsSection::Usage;
        });
        draw(cx);
        assert!(
            cx.debug_bounds("usage-hero-generated-value-300,000").is_some(),
            "the hero is exactly output + reasoning"
        );
        assert!(
            cx.debug_bounds("usage-hero-reasoning-value-100,000").is_some(),
            "reasoning is a supporting line on the hero"
        );
        assert!(
            cx.debug_bounds("usage-context-value-12,045,678").is_some(),
            "context re-read is exactly input + cache read + cache write"
        );
        assert!(
            cx.debug_bounds("usage-context-input-value-1,000,000").is_some()
        );
        assert!(
            cx.debug_bounds("usage-context-cache-read-value-10,000,000").is_some()
        );
        assert!(
            cx.debug_bounds("usage-context-cache-write-value-1,045,678").is_some()
        );
        assert!(
            cx.debug_bounds("usage-context-explanation").is_some(),
            "the readable sentence that decodes the context figure is present"
        );
        assert_eq!(format_tokens(12_345_678), "12,345,678");
        assert_eq!(format_tokens(999), "999");
        assert_eq!(format_tokens(1_000), "1,000");
        assert_eq!(format_tokens(u64::MAX), "18,446,744,073,709,551,615");
        assert_eq!(format_cost(0.012345), "0.012345");
    }

    #[test]
    fn unattributable_copy_names_every_source_and_the_exclusion() {
        let recorded = unattributed_detail(&Some(UnattributedTotal {
            tokens: 333,
            cost: 0.0,
            sessions: 1,
        }));
        for needle in [
            "no message",
            "hidden",
            "title",
            "summary",
            "other clients",
            "same session between Vela turns",
            "cannot split",
            "not any agent's tokens",
            "excluded from the headline summary totals",
            "lifetime session snapshots",
            "not range-scoped",
        ] {
            assert!(
                recorded.contains(needle),
                "the unattributable copy must mention {needle:?}: {recorded}"
            );
        }
        assert!(
            !recorded.contains("such as hidden title and summary calls"),
            "the copy must not narrow the value to hidden title/summary calls: {recorded}"
        );

        let missing = unattributed_detail(&None);
        assert!(missing.contains("have both been received"));
        assert!(missing.contains("never zero"));
        assert_eq!(UNATTRIBUTED_LABEL, "Unaccounted usage");
    }

    #[gpui::test]
    fn usage_summary_total_excludes_unattributable_spend(cx: &mut gpui::TestAppContext) {
        let now = now_ms();
        let fixture = Fixture::spawn_with_baselines(
            &[row("ses_1", "msg_1", now - 1_000, (0, 10, 0, 0, 0), 0.01)],
            &[UsageSnapshot {
                session_id: "ses_1".to_string(),
                received_at_ms: now,
                usage: SessionUsage {
                    cost: 0.02,
                    input_tokens: 5_000,
                    output_tokens: 1_000,
                    ..SessionUsage::default()
                },
            }],
            &[UsageSnapshot {
                session_id: "ses_1".to_string(),
                received_at_ms: now - 2_000,
                usage: SessionUsage::default(),
            }],
        );
        let settings = fixture.settings();
        let pending = Rc::new(RefCell::new(PendingOpenPaths::default()));
        let engine = fixture.engine.clone();
        let (app, cx) =
            cx.add_window_view(move |_, cx| VelaApp::new(engine, settings, None, pending, cx));
        cx.simulate_resize(size(px(1200.), px(2400.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(1200.), px(2400.)), |_, _| {
                app.clone().into_any_element()
            });
        };
        app.update(cx, |app, _| {
            app.settings_open = true;
            app.settings_section = SettingsSection::Usage;
        });
        draw(cx);
        let (generated, unattributed) = app.read_with(cx, |app, _| {
            let report = app.usage_settings.report.as_ref().unwrap();
            (generated_of(&report.totals), report.unattributed)
        });
        assert_eq!(
            generated, 10,
            "only the recorded message row is in generated text"
        );
        assert!(
            unattributed.is_some_and(|total| total.tokens == 5_990),
            "the engine reports the unattributable delta: {unattributed:?}"
        );
        assert!(
            cx.debug_bounds("usage-hero-generated-value-10").is_some(),
            "the hero renders the recorded row, not the unattributable figure"
        );
        assert!(
            cx.debug_bounds("usage-hero-generated-value-5,990").is_none(),
            "unattributable spend must not be folded into generated text"
        );
        // The unattributable number itself lives behind Details.
        let details = cx.debug_bounds("usage-details-toggle").unwrap();
        cx.simulate_click(details.center(), gpui::Modifiers::default());
        draw(cx);
        assert!(cx.debug_bounds("usage-unattributed-tokens-value-5,990").is_some());
    }

    #[gpui::test]
    fn usage_range_filter_excludes_rows_outside_the_window(cx: &mut gpui::TestAppContext) {
        let now = now_ms();
        let fixture = Fixture::spawn(
            &[
                row("ses_1", "recent", now - 2 * DAY_MS, (10, 5, 0, 0, 0), 0.1),
                row("ses_1", "ten_days", now - 10 * DAY_MS, (100, 20, 0, 0, 0), 0.2),
                row("ses_1", "forty_days", now - 40 * DAY_MS, (1_000, 300, 0, 0, 0), 0.3),
            ],
            &[],
        );
        let settings = fixture.settings();
        let pending = Rc::new(RefCell::new(PendingOpenPaths::default()));
        let engine = fixture.engine.clone();
        let (app, cx) =
            cx.add_window_view(move |_, cx| VelaApp::new(engine, settings, None, pending, cx));
        cx.simulate_resize(size(px(1200.), px(2400.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(1200.), px(2400.)), |_, _| {
                app.clone().into_any_element()
            });
        };
        app.update(cx, |app, _| {
            app.settings_open = true;
            app.settings_section = SettingsSection::Usage;
        });
        draw(cx);
        // Default 30 days: only the recent and ten-day rows.
        // Generated 5 + 20 = 25; context 10 + 100 = 110.
        let (range, generated, context, days) = app.read_with(cx, |app, _| {
            let report = app.usage_settings.report.as_ref().unwrap();
            (
                report.range,
                generated_of(&report.totals),
                context_of(&report.totals),
                report.days.len(),
            )
        });
        assert_eq!(range, UsageRange::Days30);
        assert_eq!(generated, 25);
        assert_eq!(context, 110);
        assert_eq!(days, 30, "a 30 day window has one slot per day");
        assert!(cx.debug_bounds("usage-hero-generated-value-25").is_some());
        assert!(cx.debug_bounds("usage-context-value-110").is_some());

        let seven = cx.debug_bounds("usage-range-7").expect("7 day control");
        cx.simulate_click(seven.center(), gpui::Modifiers::default());
        draw(cx);
        let (generated, context) = app.read_with(cx, |app, _| {
            let report = app.usage_settings.report.as_ref().unwrap();
            (generated_of(&report.totals), context_of(&report.totals))
        });
        assert_eq!(generated, 5);
        assert_eq!(context, 10);

        let all = cx.debug_bounds("usage-range-all").expect("all control");
        cx.simulate_click(all.center(), gpui::Modifiers::default());
        draw(cx);
        let (range, generated, context) = app.read_with(cx, |app, _| {
            let report = app.usage_settings.report.as_ref().unwrap();
            (
                report.range,
                generated_of(&report.totals),
                context_of(&report.totals),
            )
        });
        assert_eq!(range, UsageRange::All);
        assert_eq!(generated, 325);
        assert_eq!(context, 1_110);
    }

    #[gpui::test]
    fn usage_unattributable_renders_recorded_number_or_not_recorded(
        cx: &mut gpui::TestAppContext,
    ) {
        let now = now_ms();
        let recorded = Fixture::spawn_with_baselines(
            &[row("ses_1", "msg_1", now - 1_000, (10, 0, 0, 0, 0), 0.01)],
            &[UsageSnapshot {
                session_id: "ses_1".to_string(),
                received_at_ms: now,
                usage: SessionUsage {
                    cost: 0.02,
                    input_tokens: 5_000,
                    output_tokens: 1_000,
                    ..SessionUsage::default()
                },
            }],
            &[UsageSnapshot {
                session_id: "ses_1".to_string(),
                received_at_ms: now - 2_000,
                usage: SessionUsage::default(),
            }],
        );
        let settings = recorded.settings();
        let pending = Rc::new(RefCell::new(PendingOpenPaths::default()));
        let engine = recorded.engine.clone();
        let (app, cx) =
            cx.add_window_view(move |_, cx| VelaApp::new(engine, settings, None, pending, cx));
        cx.simulate_resize(size(px(1200.), px(2400.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(1200.), px(2400.)), |_, _| {
                app.clone().into_any_element()
            });
        };
        app.update(cx, |app, _| {
            app.settings_open = true;
            app.settings_section = SettingsSection::Usage;
        });
        draw(cx);
        // Snapshot has 6,000 tokens; the one row has 10, so 5,990 have no
        // message to attach to.
        let unattributed = app.read_with(cx, |app, _| {
            app.usage_settings
                .report
                .as_ref()
                .unwrap()
                .unattributed
        });
        assert!(
            unattributed.is_some_and(|total| total.tokens == 5_990),
            "the engine reports the recorded unattributable delta: {unattributed:?}"
        );
        let details = cx.debug_bounds("usage-details-toggle").unwrap();
        cx.simulate_click(details.center(), gpui::Modifiers::default());
        draw(cx);
        assert!(
            cx.debug_bounds("usage-unattributed-tokens-value-5,990")
                .is_some(),
            "recorded unattributable spend is rendered exactly: {unattributed:?}"
        );
        assert!(cx.debug_bounds("usage-unattributed-not-recorded").is_none());

        // A second ledger with rows but no snapshot must say "not recorded".
        drop(recorded);
        let plain = Fixture::spawn(
            &[row("ses_1", "msg_1", now - 1_000, (10, 0, 0, 0, 0), 0.01)],
            &[],
        );
        let settings = plain.settings();
        let pending = Rc::new(RefCell::new(PendingOpenPaths::default()));
        let engine = plain.engine.clone();
        let (app, cx) =
            cx.add_window_view(move |_, cx| VelaApp::new(engine, settings, None, pending, cx));
        cx.simulate_resize(size(px(1200.), px(2400.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(1200.), px(2400.)), |_, _| {
                app.clone().into_any_element()
            });
        };
        app.update(cx, |app, _| {
            app.settings_open = true;
            app.settings_section = SettingsSection::Usage;
        });
        draw(cx);
        let details = cx.debug_bounds("usage-details-toggle").unwrap();
        cx.simulate_click(details.center(), gpui::Modifiers::default());
        draw(cx);
        assert!(cx.debug_bounds("usage-unattributed-not-recorded").is_some());
        assert!(
            cx.debug_bounds("usage-unattributed-tokens-value-0").is_none(),
            "a missing snapshot is never rendered as zero"
        );
    }

    #[gpui::test]
    fn empty_ledger_renders_the_empty_state_not_zeros(cx: &mut gpui::TestAppContext) {
        let fixture = Fixture::spawn(&[], &[]);
        let settings = fixture.settings();
        let pending = Rc::new(RefCell::new(PendingOpenPaths::default()));
        let engine = fixture.engine.clone();
        let (app, cx) =
            cx.add_window_view(move |_, cx| VelaApp::new(engine, settings, None, pending, cx));
        cx.simulate_resize(size(px(1200.), px(2400.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(1200.), px(2400.)), |_, _| {
                app.clone().into_any_element()
            });
        };
        app.update(cx, |app, _| {
            app.settings_open = true;
            app.settings_section = SettingsSection::Usage;
        });
        draw(cx);
        assert!(cx.debug_bounds("usage-empty-state").is_some());
        assert!(cx.debug_bounds("usage-range-card").is_some());
        assert!(cx.debug_bounds("usage-hero").is_none());
        assert!(cx.debug_bounds("usage-context").is_none());
        assert!(cx.debug_bounds("usage-cost").is_none());
        assert!(cx.debug_bounds("usage-chart").is_none());
        assert!(cx.debug_bounds("usage-breakdowns").is_none());
        assert!(cx.debug_bounds("usage-unattributed").is_none());
        assert!(
            cx.debug_bounds("usage-hero-generated-value-0").is_none(),
            "empty ledgers do not render a fake zero hero"
        );
    }

    #[gpui::test]
    fn subagent_sessions_are_marked_as_children(cx: &mut gpui::TestAppContext) {
        let now = now_ms();
        let mut child = row("ses_child", "msg_1", now - 1_000, (5, 0, 0, 0, 0), 0.01);
        child.parent_session_id = Some("ses_parent".to_string());
        let fixture = Fixture::spawn(
            &[
                row("ses_parent", "msg_1", now - 2_000, (10, 0, 0, 0, 0), 0.02),
                child,
            ],
            &[],
        );
        let settings = fixture.settings();
        let pending = Rc::new(RefCell::new(PendingOpenPaths::default()));
        let engine = fixture.engine.clone();
        let (app, cx) =
            cx.add_window_view(move |_, cx| VelaApp::new(engine, settings, None, pending, cx));
        cx.simulate_resize(size(px(1200.), px(2400.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(1200.), px(2400.)), |_, _| {
                app.clone().into_any_element()
            });
        };
        app.update(cx, |app, _| {
            app.settings_open = true;
            app.settings_section = SettingsSection::Usage;
        });
        draw(cx);
        let details = cx.debug_bounds("usage-details-toggle").unwrap();
        cx.simulate_click(details.center(), gpui::Modifiers::default());
        draw(cx);
        assert!(cx.debug_bounds("usage-session-table-row-0").is_some());
        assert!(cx.debug_bounds("usage-session-table-row-1").is_some());
        assert!(
            cx.debug_bounds("usage-session-table-child").is_some(),
            "the subagent session is marked as a child"
        );
        assert!(
            cx.debug_bounds("usage-session-table-scope").is_some(),
            "session rows say they are recorded through Vela, not session-lifetime"
        );
    }

    #[gpui::test]
    fn a_selected_harness_without_rows_is_called_out(cx: &mut gpui::TestAppContext) {
        let fixture = Fixture::spawn(&[], &[]);
        let settings = fixture.settings();
        let pending = Rc::new(RefCell::new(PendingOpenPaths::default()));
        let engine = fixture.engine.clone();
        let (app, cx) =
            cx.add_window_view(move |_, cx| VelaApp::new(engine, settings, None, pending, cx));
        cx.simulate_resize(size(px(1200.), px(2400.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(1200.), px(2400.)), |_, _| {
                app.clone().into_any_element()
            });
        };
        app.update(cx, |app, _| {
            app.settings_open = true;
            app.settings_section = SettingsSection::Usage;
            app.settings.harness = "deepseek".to_string();
        });
        draw(cx);
        assert!(
            cx.debug_bounds("usage-harness-note").is_some(),
            "a selected harness with no ledger rows says so"
        );
        assert!(cx.debug_bounds("usage-empty-state").is_some());
    }

    #[test]
    fn day_keys_round_trip_through_the_all_range_chart() {
        let boundary = DayBoundary::utc();
        for at in [0, 1_704_151_800_000, 1_796_363_738_000, 4_102_444_800_000] {
            let key = boundary.day_key(at);
            assert_eq!(day_start_from_key(&key), day_start_ms(at), "{key}");
        }
    }

    // ---- adversarial review: dashboard honesty -----------------------------

    /// 2026-01-15T12:00:00Z. A fixed "now" keeps day buckets independent of the
    /// wall clock the tests happen to run at.
    const FIXED_NOW: i64 = 1_768_478_400_000;

    #[test]
    fn generated_and_context_are_folded_consistently_and_never_combined() {
        let rows = vec![
            // Day of "now": anthropic / claude-sonnet / build.
            row(
                "ses_a",
                "msg_a",
                FIXED_NOW - 2 * 3_600_000,
                (1_000, 200, 50, 3_000, 40),
                0.125,
            ),
            // Five days back: missing provider/agent, model literally "unknown".
            {
                let mut row = row(
                    "ses_a",
                    "msg_b",
                    FIXED_NOW - 5 * DAY_MS,
                    (500, 100, 0, 1_000, 0),
                    0.0625,
                );
                row.provider = String::new();
                row.model = "unknown".to_string();
                row.agent = String::new();
                row
            },
            // First day of the 30-day window (Dec 17 2025 12:00 UTC): a child.
            {
                let mut row = row(
                    "ses_child",
                    "msg_c",
                    FIXED_NOW - 29 * DAY_MS,
                    (2_000, 400, 100, 0, 500),
                    0.25,
                );
                row.parent_session_id = Some("ses_a".to_string());
                row
            },
            // One day outside the window (Dec 16 2025 12:00 UTC).
            row(
                "ses_a",
                "msg_out",
                FIXED_NOW - 30 * DAY_MS,
                (9_999, 9_999, 0, 0, 0),
                9.0,
            ),
        ];
        let report = Report::build(rows, Vec::new(), UsageRange::Days30, FIXED_NOW);

        // Generated per in-range row: 250 + 100 + 500 = 850.
        // Context per in-range row: 4,040 + 1,500 + 2,500 = 8,040.
        // The out-of-range 19,998 is not included anywhere.
        assert_eq!(generated_of(&report.totals), 850);
        assert_eq!(context_of(&report.totals), 8_040);
        assert_eq!(report.totals.messages, 3);
        assert_eq!(report.row_count, 3);

        let day_generated: u64 = report
            .days
            .iter()
            .map(|day| generated_of(&day.totals))
            .sum();
        let day_context: u64 = report.days.iter().map(|day| context_of(&day.totals)).sum();
        let day_calls: u64 = report.days.iter().map(|day| day.totals.messages).sum();
        let provider_generated: u64 = report
            .providers
            .iter()
            .map(|g| generated_of(&g.totals))
            .sum();
        let provider_context: u64 = report
            .providers
            .iter()
            .map(|g| context_of(&g.totals))
            .sum();
        let model_generated: u64 = report
            .models
            .iter()
            .map(|g| generated_of(&g.totals))
            .sum();
        let model_context: u64 = report.models.iter().map(|g| context_of(&g.totals)).sum();
        let agent_generated: u64 = report
            .agents
            .iter()
            .map(|g| generated_of(&g.totals))
            .sum();
        let agent_context: u64 = report.agents.iter().map(|g| context_of(&g.totals)).sum();
        let session_generated: u64 = report
            .sessions
            .iter()
            .map(|s| generated_of(&s.totals))
            .sum();
        let session_context: u64 = report.sessions.iter().map(|s| context_of(&s.totals)).sum();

        assert_eq!(report.days.len(), 30);
        assert_eq!(day_generated, 850, "sum of daily generated bars");
        assert_eq!(day_context, 8_040, "sum of daily context bars");
        assert_eq!(provider_generated, 850);
        assert_eq!(provider_context, 8_040);
        assert_eq!(model_generated, 850);
        assert_eq!(model_context, 8_040);
        assert_eq!(agent_generated, 850);
        assert_eq!(agent_context, 8_040);
        assert_eq!(session_generated, 850, "parent + child, each row once");
        assert_eq!(session_context, 8_040);
        assert_eq!(day_calls, 3);
        // The parent is not a rollup of the child: its row is the parent's own
        // recorded rows, so generated 350 and context 5,540 are what the page
        // shows.
        let parent = report
            .sessions
            .iter()
            .find(|session| session.session_id == "ses_a")
            .unwrap();
        assert_eq!(generated_of(&parent.totals), 350);
        assert_eq!(context_of(&parent.totals), 5_540);
        // Sorted by generated text, not by context: the child generated more.
        assert_eq!(report.sessions[0].session_id, "ses_child");
        // Missing provider/agent and the literal model name "unknown" collapse.
        assert_eq!(report.providers.len(), 2);
        assert_eq!(report.models.len(), 2);
        assert_eq!(report.agents.len(), 2);
    }

    #[test]
    fn a_row_exactly_at_the_cutoff_is_in_range_and_in_one_day_bucket() {
        let cutoff = UsageRange::Days30.cutoff_ms(FIXED_NOW).unwrap();
        let rows = vec![
            row("ses_1", "at_cutoff", cutoff, (7, 3, 0, 0, 0), 0.0),
            row("ses_1", "one_ms_before", cutoff - 1, (1_000, 1_000, 0, 0, 0), 0.0),
        ];
        let report = Report::build(rows, Vec::new(), UsageRange::Days30, FIXED_NOW);
        assert_eq!(
            generated_of(&report.totals),
            3,
            "the range start is inclusive"
        );
        assert_eq!(context_of(&report.totals), 7);
        assert_eq!(report.row_count, 1);
        assert_eq!(
            report
                .days
                .iter()
                .map(|day| generated_of(&day.totals))
                .sum::<u64>(),
            3
        );
        assert_eq!(
            report
                .days
                .iter()
                .map(|day| context_of(&day.totals))
                .sum::<u64>(),
            7
        );
        assert_eq!(
            report
                .days
                .iter()
                .filter(|day| day.totals.messages > 0)
                .count(),
            1,
            "a boundary row lands in exactly one UTC day bucket"
        );
        assert_eq!(DayBoundary::utc().day_key(cutoff), "2025-12-17");
        assert_eq!(report.days[0].day, "2025-12-17");
    }

    #[test]
    fn future_dated_rows_are_excluded_and_disclosed() {
        let future_at = FIXED_NOW + 3 * DAY_MS;
        let rows = vec![
            row("ses_1", "past", FIXED_NOW - 3_600_000, (10, 6, 0, 0, 0), 0.0),
            // Runtime clock skew / a clock correction: created_at is tomorrow.
            row("ses_1", "future", future_at, (500, 40, 0, 0, 0), 0.0),
        ];
        let report = Report::build(rows, Vec::new(), UsageRange::Days7, FIXED_NOW);
        assert_eq!(
            report.future_rows, 1,
            "the future-dated row is identified and excluded"
        );
        assert_eq!(
            generated_of(&report.totals),
            6,
            "only the past row's generated text remains"
        );
        assert_eq!(context_of(&report.totals), 10);
        assert_eq!(report.row_count, 1);
        assert_eq!(
            future_rows_notice(report.future_rows),
            "1 row(s) dated in the future are excluded; check your system clock."
        );
        let day_generated: u64 = report
            .days
            .iter()
            .map(|day| generated_of(&day.totals))
            .sum();
        let day_context: u64 = report.days.iter().map(|day| context_of(&day.totals)).sum();
        assert_eq!(
            day_generated,
            generated_of(&report.totals),
            "excluded rows are in no chart bucket, so the bars sum to the hero"
        );
        assert_eq!(day_context, context_of(&report.totals));
        let today_key = DayBoundary::utc().day_key(FIXED_NOW);
        let future_day = DayBoundary::utc().day_key(future_at);
        assert!(
            report.days.iter().all(|slot| slot.day.as_str() <= today_key.as_str()),
            "no bar is dated after today"
        );
        assert!(
            report.days.iter().all(|slot| slot.day != future_day),
            "the future row has no bar"
        );
        assert!(!report.chart_truncated, "a normal 7-day window is not truncated");
    }

    // Regression guard (was a defect proof until the engine's
    // `UNKNOWN_GROUP_LABEL` fix landed): absence renders as
    // "Unknown (not reported)", a literal "unknown" keeps its own bucket.
    #[test]
    fn a_provider_literally_named_unknown_is_distinguishable_from_missing_attribution() {
        let mut missing = row("ses_1", "msg_1", FIXED_NOW - 1_000, (10, 0, 0, 0, 0), 0.0);
        missing.provider = String::new();
        let mut literal = row("ses_1", "msg_2", FIXED_NOW - 2_000, (20, 0, 0, 0, 0), 0.0);
        literal.provider = "unknown".to_string();
        let report = Report::build(
            vec![missing, literal],
            Vec::new(),
            UsageRange::All,
            FIXED_NOW,
        );
        let keys: Vec<&str> = report.providers.iter().map(|g| g.key.as_str()).collect();
        assert_eq!(keys.len(), 2, "{keys:?}");
        assert!(keys.contains(&"unknown"), "{keys:?}");
        assert!(keys.contains(&"Unknown (not reported)"), "{keys:?}");
    }

    #[test]
    fn defect_partial_unattributable_coverage_is_rendered_as_a_measured_zero() {
        // Regression guard for the original defect: ses_1 has a baseline and
        // snapshot with a measured delta of 0; ses_2 has a row but neither, so
        // its unattributable spend is unknown. The aggregate stays a measured
        // zero for ses_1 (never a guess for ses_2), and coverage records that
        // one of the two driven sessions is unmeasured. The rendered card must
        // add the exact disclosure; that is asserted in
        // `partial_coverage_renders_the_measured_value_plus_an_exact_disclosure`.
        let baseline = UsageSnapshot {
            session_id: "ses_1".to_string(),
            received_at_ms: FIXED_NOW - 2_000,
            usage: SessionUsage {
                input_tokens: 1_000,
                ..SessionUsage::default()
            },
        };
        let snapshot = UsageSnapshot {
            session_id: "ses_1".to_string(),
            received_at_ms: FIXED_NOW - 1_000,
            usage: SessionUsage {
                input_tokens: 1_010,
                ..SessionUsage::default()
            },
        };
        let fixture = Fixture::spawn_with_baselines(
            &[
                row("ses_1", "msg_1", FIXED_NOW - 3_000, (10, 0, 0, 0, 0), 0.0),
                row("ses_2", "msg_2", FIXED_NOW - 2_000, (500, 0, 0, 0, 0), 0.0),
            ],
            &[snapshot],
            &[baseline],
        );
        let report = Report::load(&fixture.engine, UsageRange::All, FIXED_NOW);
        assert_eq!(report.sessions.len(), 2);
        assert_eq!(context_of(&report.totals), 510);
        assert_eq!(
            report.coverage,
            Coverage {
                measured: 1,
                driven: 2,
            },
            "the denominator is every driven session, not only measured ones"
        );
        assert_eq!(report.coverage.uncovered(), 1);
        let unattributed = report.unattributed.expect("ses_1 is measured");
        assert_eq!(unattributed.tokens, 0);
        assert_eq!(unattributed.sessions, 1, "only one of two sessions measured");
        assert_eq!(
            format_cost_units(
                cost_units(unattributed.cost, report.cost_decimals),
                report.cost_decimals
            ),
            "0.000000",
            "a measured snapshot's zero cost is a reported zero, not absence"
        );
    }

    #[test]
    fn a_nonzero_cost_never_renders_as_zero_and_rows_add_up_to_the_total() {
        // Six decimals stay the normal case.
        assert_eq!(format_cost(0.012345), "0.012345");
        assert_eq!(format_cost(0.0000012), "0.000001");
        // A value that six decimals would erase keeps a nonzero digit.
        assert_eq!(format_cost(0.0000004), "0.0000004");
        assert_ne!(format_cost(4e-7), "0.000000");
        // Presence, not the rounded value, decides the label: an aggregate
        // that reported only zeros still renders a real zero.
        assert_eq!(format_reported_cost(0, 6, true), "0.000000");
        assert_eq!(format_reported_cost(0, 6, false), COST_NOT_REPORTED);
        assert_eq!(format_reported_cost(1, 6, true), "0.000001");

        // A displayed 4e-7 cell is the one that needs the fallback precision.
        let tiny = Report::build(
            vec![row(
                "ses_1",
                "msg_1",
                FIXED_NOW - 1_000,
                (0, 0, 0, 0, 0),
                0.0000004,
            )],
            Vec::new(),
            UsageRange::All,
            FIXED_NOW,
        );
        assert_eq!(tiny.cost_decimals, 7, "the tiny cell raises the precision");
        assert_eq!(
            format_cost_units(tiny.cost_units, tiny.cost_decimals),
            "0.0000004"
        );

        // One report-wide precision: the visible session rows add up to the
        // visible total instead of each cell rounding on its own.
        let rows = (0..3)
            .map(|index| {
                row(
                    &format!("ses_{index}"),
                    "msg_1",
                    FIXED_NOW - 1_000 - index,
                    (0, 0, 0, 0, 0),
                    0.0000004,
                )
            })
            .collect::<Vec<_>>();
        let report = Report::build(rows, Vec::new(), UsageRange::All, FIXED_NOW);
        assert_eq!(report.cost_decimals, 7);
        let rendered_total = format_cost_units(report.cost_units, report.cost_decimals);
        assert_eq!(rendered_total, "0.0000012");
        let rendered_rows: u128 = report
            .sessions
            .iter()
            .map(|session| session.cost_units)
            .sum();
        assert_eq!(
            rendered_rows, report.cost_units,
            "the rendered session rows sum to the rendered total"
        );
    }

    // ---- honesty fixes: coverage, warnings, staleness, adaptive cost -------

    #[gpui::test]
    fn partial_coverage_renders_the_measured_value_plus_an_exact_disclosure(
        cx: &mut gpui::TestAppContext,
    ) {
        let baseline = UsageSnapshot {
            session_id: "ses_1".to_string(),
            received_at_ms: FIXED_NOW - 2_000,
            usage: SessionUsage {
                input_tokens: 1_000,
                ..SessionUsage::default()
            },
        };
        let snapshot = UsageSnapshot {
            session_id: "ses_1".to_string(),
            received_at_ms: FIXED_NOW - 1_000,
            usage: SessionUsage {
                input_tokens: 1_010,
                ..SessionUsage::default()
            },
        };
        let fixture = Fixture::spawn_with_baselines(
            &[
                row("ses_1", "msg_1", FIXED_NOW - 3_000, (10, 0, 0, 0, 0), 0.0),
                row("ses_2", "msg_2", FIXED_NOW - 2_000, (500, 0, 0, 0, 0), 0.0),
            ],
            &[snapshot],
            &[baseline],
        );
        let settings = fixture.settings();
        let pending = Rc::new(RefCell::new(PendingOpenPaths::default()));
        let engine = fixture.engine.clone();
        let (app, cx) =
            cx.add_window_view(move |_, cx| VelaApp::new(engine, settings, None, pending, cx));
        cx.simulate_resize(size(px(1200.), px(2400.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(1200.), px(2400.)), |_, _| {
                app.clone().into_any_element()
            });
        };
        app.update(cx, |app, _| {
            app.settings_open = true;
            app.settings_section = SettingsSection::Usage;
            // The fixture rows are dated at FIXED_NOW, far outside the default
            // 30-day window; All keeps them on the summary page.
            app.usage_settings.range = UsageRange::All;
        });
        draw(cx);
        assert_eq!(
            app.read_with(cx, |app, _| app.usage_settings.report.as_ref().unwrap().coverage),
            Coverage {
                measured: 1,
                driven: 2,
            }
        );
        assert!(
            cx.debug_bounds("usage-partial-coverage-notice-1-of-2").is_some(),
            "partial coverage is visible without opening Details"
        );
        let details = cx.debug_bounds("usage-details-toggle").unwrap();
        cx.simulate_click(details.center(), gpui::Modifiers::default());
        draw(cx);
        assert!(
            cx.debug_bounds("usage-unattributed-tokens-value-0").is_some(),
            "the measured zero for ses_1 is still shown"
        );
        assert!(
            cx.debug_bounds("usage-unattributed-partial-coverage").is_some(),
            "partial coverage must be disclosed, not rendered as complete"
        );
        assert!(
            cx.debug_bounds("usage-unattributed-partial-coverage-1-of-2")
                .is_some(),
            "the disclosure carries the exact uncovered and driven counts"
        );
        assert!(cx.debug_bounds("usage-unattributed-not-recorded").is_none());
        assert_eq!(
            unattributed_partial_disclosure(1, 2),
            "1 of 2 driven sessions have no baseline/snapshot yet; their spend is not in the unaccounted figure."
        );
    }

    #[gpui::test]
    fn literal_unknown_and_absent_provider_render_as_two_rows(cx: &mut gpui::TestAppContext) {
        let now = now_ms();
        let mut missing = row("ses_1", "msg_1", now - 1_000, (10, 0, 0, 0, 0), 0.0);
        missing.provider = String::new();
        let mut literal = row("ses_1", "msg_2", now - 2_000, (20, 0, 0, 0, 0), 0.0);
        literal.provider = "unknown".to_string();
        let fixture = Fixture::spawn(&[missing, literal], &[]);
        let settings = fixture.settings();
        let pending = Rc::new(RefCell::new(PendingOpenPaths::default()));
        let engine = fixture.engine.clone();
        let (app, cx) =
            cx.add_window_view(move |_, cx| VelaApp::new(engine, settings, None, pending, cx));
        cx.simulate_resize(size(px(1200.), px(2400.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(1200.), px(2400.)), |_, _| {
                app.clone().into_any_element()
            });
        };
        app.update(cx, |app, _| {
            app.settings_open = true;
            app.settings_section = SettingsSection::Usage;
        });
        draw(cx);
        let keys = app.read_with(cx, |app, _| {
            app.usage_settings
                .report
                .as_ref()
                .unwrap()
                .providers
                .iter()
                .map(|group| group.key.clone())
                .collect::<Vec<_>>()
        });
        assert_eq!(keys.len(), 2, "{keys:?}");
        assert!(keys.contains(&"unknown".to_string()), "{keys:?}");
        assert!(
            keys.contains(&"Unknown (not reported)".to_string()),
            "{keys:?}"
        );
        let details = cx.debug_bounds("usage-details-toggle").unwrap();
        cx.simulate_click(details.center(), gpui::Modifiers::default());
        draw(cx);
        assert!(cx.debug_bounds("usage-provider-table-row-0").is_some());
        assert!(cx.debug_bounds("usage-provider-table-row-1").is_some());
        assert!(
            cx.debug_bounds("usage-provider-table-row-2").is_none(),
            "absence and a literal unknown are exactly two rows"
        );
    }

    #[gpui::test]
    fn ledger_warnings_render_a_banner_above_the_numbers_in_every_range(
        cx: &mut gpui::TestAppContext,
    ) {
        // Ten days old: visible in the default 30 day window, absent from 7.
        let fixture = Fixture::spawn(
            &[row(
                "ses_1",
                "msg_1",
                now_ms() - 10 * DAY_MS,
                (10, 5, 0, 0, 0),
                0.25,
            )],
            &[],
        );
        let settings = fixture.settings();
        let pending = Rc::new(RefCell::new(PendingOpenPaths::default()));
        let engine = fixture.engine.clone();
        let (app, cx) =
            cx.add_window_view(move |_, cx| VelaApp::new(engine, settings, None, pending, cx));
        cx.simulate_resize(size(px(1200.), px(2400.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(1200.), px(2400.)), |_, _| {
                app.clone().into_any_element()
            });
        };
        app.update(cx, |app, _| {
            app.settings_open = true;
            app.settings_section = SettingsSection::Usage;
        });
        draw(cx);
        let warnings = vec![
            "skipped unreadable ledger line 4: expected value at line 1 column 1".to_string(),
        ];
        app.update(cx, |app, _| {
            app.usage_settings
                .report
                .as_mut()
                .unwrap()
                .ledger_warnings = warnings.clone();
        });
        draw(cx);
        assert!(cx.debug_bounds("usage-ledger-warnings").is_some());
        assert!(
            cx.debug_bounds("usage-ledger-warnings-count-1").is_some(),
            "the banner count is exact"
        );
        assert!(cx.debug_bounds("usage-ledger-warnings-first").is_some());
        assert!(
            cx.debug_bounds("usage-hero").is_some(),
            "a warning never hides the recorded numbers"
        );
        assert!(cx.debug_bounds("usage-hero-generated-value-5").is_some());

        // The same warning stays visible for an empty range, where the summary
        // itself is replaced by the range-empty callout.
        app.update(cx, |app, _| {
            let mut report = Report::load(&app.engine, UsageRange::Days7, now_ms());
            report.ledger_warnings = warnings.clone();
            app.usage_settings.range = UsageRange::Days7;
            app.usage_settings.report = Some(report);
        });
        draw(cx);
        assert!(cx.debug_bounds("usage-range-empty").is_some());
        assert!(
            cx.debug_bounds("usage-ledger-warnings").is_some(),
            "an empty range must not suppress a damaged-ledger banner"
        );
        assert!(cx.debug_bounds("usage-hero").is_none());
    }

    #[gpui::test]
    fn an_empty_range_keeps_lifetime_unaccounted_usage_reachable_behind_details(
        cx: &mut gpui::TestAppContext,
    ) {
        let now = now_ms();
        // The only row is ten days old, so the 7-day window has no rows. The
        // session is still driven and measured, so its unaccounted spend exists
        // even though the range is empty.
        let fixture = Fixture::spawn_with_baselines(
            &[row("ses_1", "msg_1", now - 10 * DAY_MS, (10, 0, 0, 0, 0), 0.01)],
            &[UsageSnapshot {
                session_id: "ses_1".to_string(),
                received_at_ms: now,
                usage: SessionUsage {
                    cost: 0.02,
                    input_tokens: 5_000,
                    ..SessionUsage::default()
                },
            }],
            &[UsageSnapshot {
                session_id: "ses_1".to_string(),
                received_at_ms: now - 11 * DAY_MS,
                usage: SessionUsage::default(),
            }],
        );
        let settings = fixture.settings();
        let pending = Rc::new(RefCell::new(PendingOpenPaths::default()));
        let engine = fixture.engine.clone();
        let (app, cx) =
            cx.add_window_view(move |_, cx| VelaApp::new(engine, settings, None, pending, cx));
        cx.simulate_resize(size(px(1200.), px(2400.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(1200.), px(2400.)), |_, _| {
                app.clone().into_any_element()
            });
        };
        app.update(cx, |app, _| {
            app.settings_open = true;
            app.settings_section = SettingsSection::Usage;
            app.usage_settings.range = UsageRange::Days7;
        });
        draw(cx);
        assert!(cx.debug_bounds("usage-range-empty").is_some());
        assert!(
            cx.debug_bounds("usage-unattributed-tokens-value-4,990")
                .is_none(),
            "unaccounted usage is not promoted into the empty default view"
        );
        assert!(
            cx.debug_bounds("usage-details-toggle").is_some(),
            "Details stays available so lifetime unaccounted usage is reachable"
        );
        let details = cx.debug_bounds("usage-details-toggle").unwrap();
        cx.simulate_click(details.center(), gpui::Modifiers::default());
        draw(cx);
        assert!(
            cx.debug_bounds("usage-unattributed").is_some(),
            "the unaccounted card is reachable from an empty range"
        );
        assert!(
            cx.debug_bounds("usage-unattributed-tokens-value-4,990")
                .is_some(),
            "the lifetime-scoped figure is shown behind Details"
        );
        assert!(
            cx.debug_bounds("usage-breakdowns").is_none(),
            "an empty range does not advertise empty provider/model/agent tables"
        );
    }

    #[gpui::test]
    fn as_of_time_updates_when_the_usage_tab_reloads(cx: &mut gpui::TestAppContext) {
        let fixture = Fixture::spawn(
            &[row("ses_1", "msg_1", now_ms() - 1_000, (10, 0, 0, 0, 0), 0.0)],
            &[],
        );
        let settings = fixture.settings();
        let pending = Rc::new(RefCell::new(PendingOpenPaths::default()));
        let engine = fixture.engine.clone();
        let (app, cx) =
            cx.add_window_view(move |_, cx| VelaApp::new(engine, settings, None, pending, cx));
        cx.simulate_resize(size(px(1200.), px(2400.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(1200.), px(2400.)), |_, _| {
                app.clone().into_any_element()
            });
        };
        app.update(cx, |app, _| {
            app.settings_open = true;
            app.settings_section = SettingsSection::Usage;
        });
        draw(cx);
        assert!(cx.debug_bounds("usage-as-of").is_some());
        // Freeze the loaded stamp to a fixed time so the reload is observable.
        app.update(cx, |app, _| {
            app.usage_settings.report.as_mut().unwrap().loaded_at_ms = FIXED_NOW;
        });
        draw(cx);
        let fixed_selector: &'static str =
            Box::leak(format!("usage-as-of-{}", format_clock(FIXED_NOW)).into_boxed_str());
        assert!(
            cx.debug_bounds(fixed_selector).is_some(),
            "the indicator follows the report's load time"
        );

        // Leaving and re-entering the tab reloads; no polling loop involved.
        app.update(cx, |app, _| {
            app.settings_section = SettingsSection::Appearance;
        });
        draw(cx);
        app.update(cx, |app, _| {
            app.settings_section = SettingsSection::Usage;
        });
        draw(cx);
        let loaded_at = app.read_with(cx, |app, _| {
            app.usage_settings.report.as_ref().unwrap().loaded_at_ms
        });
        assert_ne!(loaded_at, FIXED_NOW, "tab re-entry reloads the report");
        let reload_selector: &'static str =
            Box::leak(format!("usage-as-of-{}", format_clock(loaded_at)).into_boxed_str());
        assert!(
            cx.debug_bounds(reload_selector).is_some(),
            "the as-of indicator shows the reload time"
        );
    }

    #[gpui::test]
    fn a_sub_micro_nonzero_cost_renders_nonzero(cx: &mut gpui::TestAppContext) {
        let fixture = Fixture::spawn(
            &[row(
                "ses_1",
                "msg_1",
                now_ms() - 1_000,
                (10, 0, 0, 0, 0),
                0.0000004,
            )],
            &[],
        );
        let settings = fixture.settings();
        let pending = Rc::new(RefCell::new(PendingOpenPaths::default()));
        let engine = fixture.engine.clone();
        let (app, cx) =
            cx.add_window_view(move |_, cx| VelaApp::new(engine, settings, None, pending, cx));
        cx.simulate_resize(size(px(1200.), px(2400.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(1200.), px(2400.)), |_, _| {
                app.clone().into_any_element()
            });
        };
        app.update(cx, |app, _| {
            app.settings_open = true;
            app.settings_section = SettingsSection::Usage;
        });
        draw(cx);
        assert_eq!(
            app.read_with(cx, |app, _| {
                app.usage_settings.report.as_ref().unwrap().cost_decimals
            }),
            7
        );
        assert!(
            cx.debug_bounds("usage-cost-value-0.0000004").is_some(),
            "a genuinely nonzero cost is never rendered as 0.000000"
        );
        assert!(cx.debug_bounds("usage-cost-value-0.000000").is_none());
    }

    #[gpui::test]
    fn a_reported_zero_cost_renders_a_measured_zero(cx: &mut gpui::TestAppContext) {
        // The free-model case: every row reports `cost: 0.0`. That is a
        // measurement, so it renders `0.000000`, never "not reported".
        let fixture = Fixture::spawn(
            &[row("ses_1", "msg_1", now_ms() - 1_000, (10, 0, 0, 0, 0), 0.0)],
            &[],
        );
        let settings = fixture.settings();
        let pending = Rc::new(RefCell::new(PendingOpenPaths::default()));
        let engine = fixture.engine.clone();
        let (app, cx) =
            cx.add_window_view(move |_, cx| VelaApp::new(engine, settings, None, pending, cx));
        cx.simulate_resize(size(px(1200.), px(2400.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(1200.), px(2400.)), |_, _| {
                app.clone().into_any_element()
            });
        };
        app.update(cx, |app, _| {
            app.settings_open = true;
            app.settings_section = SettingsSection::Usage;
        });
        draw(cx);
        assert!(
            cx.debug_bounds("usage-cost-value-0.000000").is_some(),
            "a reported zero is displayed as a real 0.000000"
        );
        assert!(
            cx.debug_bounds("usage-cost-value-not reported").is_none(),
            "a reported zero is not relabelled as unreported"
        );
        assert!(
            cx.debug_bounds("usage-cost-missing-1").is_none(),
            "a reported zero is not counted as a missing cost"
        );
        let details = cx.debug_bounds("usage-details-toggle").unwrap();
        cx.simulate_click(details.center(), gpui::Modifiers::default());
        draw(cx);
        assert!(
            cx.debug_bounds("usage-provider-table-row-0-cost-0.000000")
                .is_some(),
            "a table cell for a reported zero shows 0.000000"
        );
        assert!(
            cx.debug_bounds("usage-provider-table-row-0-cost-not reported")
                .is_none()
        );
    }

    #[gpui::test]
    fn an_absent_cost_renders_not_reported_and_is_counted(cx: &mut gpui::TestAppContext) {
        // The fixture row is written with no `cost` field at all, so it loads
        // as `None`. The page must say "not reported", exclude it from the
        // sum, and state how many rows lacked a cost.
        let fixture = Fixture::spawn(
            &[costless_row(
                "ses_1",
                "msg_1",
                now_ms() - 1_000,
                (10, 0, 0, 0, 0),
            )],
            &[],
        );
        let settings = fixture.settings();
        let pending = Rc::new(RefCell::new(PendingOpenPaths::default()));
        let engine = fixture.engine.clone();
        let (app, cx) =
            cx.add_window_view(move |_, cx| VelaApp::new(engine, settings, None, pending, cx));
        cx.simulate_resize(size(px(1200.), px(2400.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(1200.), px(2400.)), |_, _| {
                app.clone().into_any_element()
            });
        };
        app.update(cx, |app, _| {
            app.settings_open = true;
            app.settings_section = SettingsSection::Usage;
        });
        draw(cx);
        assert!(
            cx.debug_bounds("usage-cost-value-not reported").is_some(),
            "the summary cost says not reported"
        );
        assert!(
            cx.debug_bounds("usage-cost-value-0.000000").is_none(),
            "an absent cost is never rendered as an exact zero"
        );
        assert!(
            cx.debug_bounds("usage-cost-missing-1").is_some(),
            "the card states that one row did not report a cost"
        );
        let details = cx.debug_bounds("usage-details-toggle").unwrap();
        cx.simulate_click(details.center(), gpui::Modifiers::default());
        draw(cx);
        assert!(
            cx.debug_bounds("usage-provider-table-row-0-cost-not reported")
                .is_some(),
            "a table cell with no cost says not reported"
        );
        assert!(
            cx.debug_bounds("usage-provider-table-row-0-cost-0.000000")
                .is_none()
        );
    }

    #[test]
    fn mixed_reported_zero_absent_and_tiny_costs_add_up_and_count_the_gap() {
        // Three rows, three facts: a reported zero, no report at all, and a
        // sub-micro reported cost. The displayed total is the sum of the
        // displayed reported cells; the absent row is excluded and counted.
        let mut zero = row("ses_zero", "msg_1", FIXED_NOW - 1_000, (0, 20, 0, 0, 0), 0.0);
        zero.provider = "zero".to_string();
        let mut absent = costless_row(
            "ses_absent",
            "msg_1",
            FIXED_NOW - 2_000,
            (0, 10, 0, 0, 0),
        );
        absent.provider = "absent".to_string();
        let mut tiny = row(
            "ses_tiny",
            "msg_1",
            FIXED_NOW - 3_000,
            (0, 30, 0, 0, 0),
            0.0000006,
        );
        tiny.provider = "tiny".to_string();
        let report = Report::build(
            vec![zero, absent, tiny],
            Vec::new(),
            UsageRange::All,
            FIXED_NOW,
        );

        assert_eq!(report.row_count, 3);
        assert_eq!(report.cost_missing(), 1);
        assert!(report.cost_reported());
        assert_eq!(report.cost_decimals, 6);
        assert_eq!(report.totals.cost, 0.000_000_6, "only reported costs sum");

        // The displayed total (1 unit) is the sum of the displayed reported
        // cells: 0.000000 + 0.000001, with the absent cell excluded.
        assert_eq!(
            format_reported_cost(
                report.cost_units,
                report.cost_decimals,
                report.cost_reported()
            ),
            "0.000001"
        );
        let displayed: Vec<String> = report
            .providers
            .iter()
            .map(|group| {
                format_reported_cost(
                    group.cost_units,
                    report.cost_decimals,
                    group.cost_reported,
                )
            })
            .collect();
        assert_eq!(
            displayed,
            vec![
                "0.000001".to_string(),
                "0.000000".to_string(),
                COST_NOT_REPORTED.to_string(),
            ],
            "tiny, reported zero, absent (groups sort by generated desc)"
        );
        let sum_units: u128 = report.providers.iter().map(|group| group.cost_units).sum();
        assert_eq!(
            sum_units, report.cost_units,
            "the displayed reported cells add up to the displayed total"
        );
        assert_eq!(cost_missing_notice(1), "1 row did not report a cost.");
        assert_eq!(
            cost_missing_notice(3),
            "3 rows did not report a cost."
        );
    }

    #[gpui::test]
    fn future_dated_row_is_excluded_with_a_visible_notice(cx: &mut gpui::TestAppContext) {
        let now = now_ms();
        let future_at = now + 3 * DAY_MS;
        let fixture = Fixture::spawn(
            &[
                row("ses_1", "past", now - 3_600_000, (10, 6, 0, 0, 0), 0.0),
                row("ses_1", "future", future_at, (500, 40, 0, 0, 0), 0.0),
            ],
            &[],
        );
        let settings = fixture.settings();
        let pending = Rc::new(RefCell::new(PendingOpenPaths::default()));
        let engine = fixture.engine.clone();
        let (app, cx) =
            cx.add_window_view(move |_, cx| VelaApp::new(engine, settings, None, pending, cx));
        cx.simulate_resize(size(px(1200.), px(2400.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(1200.), px(2400.)), |_, _| {
                app.clone().into_any_element()
            });
        };
        app.update(cx, |app, _| {
            app.settings_open = true;
            app.settings_section = SettingsSection::Usage;
        });
        draw(cx);
        let (generated, context) = app.read_with(cx, |app, _| {
            let report = app.usage_settings.report.as_ref().unwrap();
            (generated_of(&report.totals), context_of(&report.totals))
        });
        assert_eq!(generated, 6);
        assert_eq!(context, 10);
        assert!(
            cx.debug_bounds("usage-hero-generated-value-6").is_some(),
            "the hero counts only the past row"
        );
        let future_day = DayBoundary::utc().day_key(future_at);
        let bar = format!("usage-day-{future_day}");
        let bar: &'static str = Box::leak(bar.into_boxed_str());
        assert!(
            cx.debug_bounds(bar).is_none(),
            "the future-dated row has no chart bar"
        );
        assert!(
            cx.debug_bounds("usage-future-rows-notice-1").is_some(),
            "the excluded row is disclosed on the page"
        );
    }

    // ---- semantic contract: generated vs context ---------------------------

    fn totals_of(input: u64, output: u64, reasoning: u64, read: u64, write: u64) -> Totals {
        let mut totals = Totals::default();
        totals.messages = 1;
        totals.input = input;
        totals.output = output;
        totals.reasoning = reasoning;
        totals.cache_read = read;
        totals.cache_write = write;
        totals.prompt = context_tokens(input, read, write);
        totals.total = totals
            .prompt
            .saturating_add(output)
            .saturating_add(reasoning);
        totals
    }

    #[test]
    fn generated_is_output_plus_disjoint_reasoning() {
        // From the forensic audit: reasoning 11,967 and output 10,054 are
        // disjoint session totals, so generated text is their sum.
        assert_eq!(generated_tokens(10_054, 11_967), 22_021);
        assert_eq!(generated_tokens(336, 2_709), 3_045);
        assert_eq!(
            reasoning_subline(&totals_of(5_932, 10_054, 11_967, 60_288, 0)),
            "includes 11,967 reasoning"
        );
        assert_eq!(
            reasoning_subline(&totals_of(5_932, 10_054, 0, 60_288, 0)),
            "No reasoning reported"
        );
    }

    #[test]
    fn context_is_input_plus_both_cache_directions_only() {
        // Audit counterexample: input 5,932 with cache_read 60,288.
        assert_eq!(context_tokens(5_932, 60_288, 0), 66_220);
        assert_eq!(context_tokens(5_932, 60_288, 1_234), 67_454);
        // Generated tokens never leak into context, even when the context is
        // small and the reply is large.
        assert_eq!(context_tokens(10, 0, 0), 10);
    }

    #[test]
    fn cache_warmth_reports_the_share_and_calls_a_cold_context_uncached() {
        // The real story: 69,826 context, only 1,792 served from cache.
        let cold = totals_of(68_034, 336, 2_709, 1_792, 0);
        assert_eq!(context_of(&cold), 69_826);
        assert_eq!(cache_share_percent(&cold), Some(1_792.0 * 100.0 / 69_826.0));
        assert!(cache_is_cold(&cold));
        assert_eq!(
            cache_warmth_line(&cold),
            "2.6% cached · context was re-sent uncached"
        );

        // The previous call cached 89% of its context: no cold warning.
        let warm = totals_of(7_220, 240, 0, 59_000, 0);
        assert_eq!(context_of(&warm), 66_220);
        assert!(!cache_is_cold(&warm));
        assert_eq!(cache_warmth_line(&warm), "89.1% cached");
    }

    #[gpui::test]
    fn rendered_semantics_come_from_the_two_definitions(cx: &mut gpui::TestAppContext) {
        // output 336 + reasoning 2,709 = generated 3,045.
        // input 68,034 + cache read 1,792 = context 69,826 (2.6% cached).
        let fixture = Fixture::spawn(
            &[row(
                "ses_story",
                "msg_story",
                now_ms() - 1_000,
                (68_034, 336, 2_709, 1_792, 0),
                0.0731,
            )],
            &[],
        );
        let settings = fixture.settings();
        let pending = Rc::new(RefCell::new(PendingOpenPaths::default()));
        let engine = fixture.engine.clone();
        let (app, cx) =
            cx.add_window_view(move |_, cx| VelaApp::new(engine, settings, None, pending, cx));
        cx.simulate_resize(size(px(1200.), px(2400.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(1200.), px(2400.)), |_, _| {
                app.clone().into_any_element()
            });
        };
        app.update(cx, |app, _| {
            app.settings_open = true;
            app.settings_section = SettingsSection::Usage;
        });
        draw(cx);
        assert!(
            cx.debug_bounds("usage-hero-generated-value-3,045").is_some(),
            "hero = output + reasoning"
        );
        assert!(cx.debug_bounds("usage-hero-reasoning-value-2,709").is_some());
        assert!(
            cx.debug_bounds("usage-context-value-69,826").is_some(),
            "context = input + cache read + cache write"
        );
        assert!(
            cx.debug_bounds("usage-cache-warmth-2.6").is_some(),
            "cache warmth is shown as a share of the re-read context"
        );
        assert!(
            cx.debug_bounds("usage-context-explanation").is_some(),
            "the readable decoding sentence is rendered"
        );
    }

    #[gpui::test]
    fn rendered_real_fixture_has_2428_and_69826_but_no_combined_text_anywhere(
        cx: &mut gpui::TestAppContext,
    ) {
        // The audit fixture: output 1,415 + reasoning 1,013 = 2,428 generated;
        // input 68,034 + cache read 1,792 = 69,826 context; 2.6% cached.
        let fixture = Fixture::spawn(
            &[row(
                "ses_real",
                "msg_real",
                now_ms() - 1_000,
                (68_034, 1_415, 1_013, 1_792, 0),
                0.0731,
            )],
            &[],
        );
        let settings = fixture.settings();
        let pending = Rc::new(RefCell::new(PendingOpenPaths::default()));
        let engine = fixture.engine.clone();
        let (app, cx) =
            cx.add_window_view(move |_, cx| VelaApp::new(engine, settings, None, pending, cx));
        cx.simulate_resize(size(px(1200.), px(2400.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(1200.), px(2400.)), |_, _| {
                app.clone().into_any_element()
            });
        };
        app.update(cx, |app, _| {
            app.settings_open = true;
            app.settings_section = SettingsSection::Usage;
        });
        // The page records every exact token string it renders; discard the
        // setup noise, draw, then inspect the strings the fixture actually saw.
        let _ = take_rendered_text();
        draw(cx);
        let page_text = take_rendered_text();
        assert!(
            cx.debug_bounds("usage-hero-generated-value-2,428").is_some(),
            "the hero is output + reasoning for the real fixture"
        );
        assert!(
            cx.debug_bounds("usage-hero-reasoning-value-1,013").is_some(),
            "reasoning is a supporting 'includes' line outside the hero value"
        );
        assert!(
            cx.debug_bounds("usage-context-value-69,826").is_some(),
            "context re-read is input + cache read for the real fixture"
        );
        assert!(cx.debug_bounds("usage-cache-warmth-2.6").is_some());
        assert!(cx.debug_bounds("usage-token-unit").is_some());
        assert!(cx.debug_bounds("usage-scope-note").is_some());

        let combined = app.read_with(cx, |app, _| {
            let report = app.usage_settings.report.as_ref().unwrap();
            format_tokens(generated_of(&report.totals) + context_of(&report.totals))
        });
        assert_eq!(combined, "72,254", "the fixture's combined total is 72,254");
        assert!(
            page_text.iter().any(|text| text == "2,428")
                && page_text.iter().any(|text| text == "69,826"),
            "the two rendered figures are in the captured text: {page_text:?}"
        );
        assert!(
            page_text.iter().all(|text| !text.contains(&combined)),
            "no rendered page text contains generated + context: {page_text:?}"
        );
        assert!(
            page_text.iter().all(|text| text != "72.3k"),
            "neither the exact nor the compact combined figure is rendered: {page_text:?}"
        );

        // The agent-panel popup must show the same two figures, the cache share
        // against context, and no combined total or "Total tokens" label.
        let _ = take_rendered_text();
        app.update(cx, |app, _| {
            app.settings_open = false;
            app.bootstrapped = true;
            app.loading = false;
            app.workspace_closed = false;
            app.active_id = Some("ses_real".into());
            app.usage = Some(SessionUsage {
                input_tokens: 68_034,
                output_tokens: 1_415,
                reasoning_tokens: 1_013,
                cache_read_tokens: 1_792,
                cache_write_tokens: 0,
                cost: 0.0731,
            });
            app.selected_model = Some(ModelInfo {
                id: "claude".into(),
                provider_id: "anthropic".into(),
                name: "Claude".into(),
                context_limit: Some(100_000),
                variant: None,
                variants: Vec::new(),
            });
            app.usage_open = true;
        });
        draw(cx);
        let popup_text = take_rendered_text();
        assert!(
            cx.debug_bounds("usage-popup-generated-value-2,428").is_some(),
            "the popup's dominant value is generated text"
        );
        assert!(
            cx.debug_bounds("usage-popup-context-value-69,826").is_some(),
            "the popup shows context re-read separately"
        );
        assert!(
            cx.debug_bounds("usage-popup-cache-1,792 · 2.6% cached · context was re-sent uncached")
                .is_some(),
            "the popup's cache share is cache_read / context, worded like Settings"
        );
        assert!(
            cx.debug_bounds("usage-popup-row-Total tokens").is_none(),
            "the popup no longer renders a 'Total tokens' label"
        );
        assert!(
            popup_text.iter().all(|text| !text.contains("Total tokens")),
            "no rendered popup label is 'Total tokens': {popup_text:?}"
        );
        assert!(
            cx.debug_bounds("usage-popup-generated-value-72,254").is_none()
                && cx.debug_bounds("usage-popup-context-value-72,254").is_none(),
            "the popup's two value selectors never carry the combined figure"
        );
        assert!(
            popup_text.iter().all(|text| !text.contains(&combined)),
            "no rendered popup text contains generated + context: {popup_text:?}"
        );
        assert!(
            popup_text.iter().all(|text| text != "72.3k"),
            "neither the exact nor the compact combined figure is rendered: {popup_text:?}"
        );
    }

    #[gpui::test]
    fn details_tables_carry_the_same_exact_numbers(cx: &mut gpui::TestAppContext) {
        let fixture = Fixture::spawn(
            &[row(
                "ses_1",
                "msg_1",
                now_ms() - 1_000,
                (68_034, 336, 2_709, 1_792, 0),
                0.0731,
            )],
            &[],
        );
        let settings = fixture.settings();
        let pending = Rc::new(RefCell::new(PendingOpenPaths::default()));
        let engine = fixture.engine.clone();
        let (app, cx) =
            cx.add_window_view(move |_, cx| VelaApp::new(engine, settings, None, pending, cx));
        cx.simulate_resize(size(px(1200.), px(2400.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(1200.), px(2400.)), |_, _| {
                app.clone().into_any_element()
            });
        };
        app.update(cx, |app, _| {
            app.settings_open = true;
            app.settings_section = SettingsSection::Usage;
        });
        draw(cx);
        let details = cx.debug_bounds("usage-details-toggle").unwrap();
        cx.simulate_click(details.center(), gpui::Modifiers::default());
        draw(cx);
        assert!(
            cx.debug_bounds("usage-provider-table-row-0-generated-3,045")
                .is_some()
        );
        assert!(
            cx.debug_bounds("usage-provider-table-row-0-context-69,826")
                .is_some()
        );
        assert!(
            cx.debug_bounds("usage-provider-table-row-0-input-68,034")
                .is_some()
        );
        assert!(
            cx.debug_bounds("usage-provider-table-row-0-cache-read-1,792")
                .is_some()
        );
        assert!(
            cx.debug_bounds("usage-provider-table-row-0-cache-write-0")
                .is_some()
        );
        assert!(
            cx.debug_bounds("usage-session-table-scope").is_some(),
            "every session row is marked recorded through Vela"
        );
    }

    #[gpui::test]
    fn chart_series_toggle_changes_the_one_chart(cx: &mut gpui::TestAppContext) {
        let fixture = Fixture::spawn(
            &[row(
                "ses_1",
                "msg_1",
                now_ms() - 1_000,
                (68_034, 336, 2_709, 1_792, 0),
                0.0731,
            )],
            &[],
        );
        let settings = fixture.settings();
        let pending = Rc::new(RefCell::new(PendingOpenPaths::default()));
        let engine = fixture.engine.clone();
        let (app, cx) =
            cx.add_window_view(move |_, cx| VelaApp::new(engine, settings, None, pending, cx));
        cx.simulate_resize(size(px(1200.), px(2400.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(1200.), px(2400.)), |_, _| {
                app.clone().into_any_element()
            });
        };
        app.update(cx, |app, _| {
            app.settings_open = true;
            app.settings_section = SettingsSection::Usage;
        });
        draw(cx);
        assert_eq!(
            app.read_with(cx, |app, _| app.usage_settings.chart_series),
            ChartSeries::Generated
        );
        let context = cx
            .debug_bounds("usage-chart-series-context")
            .expect("context series control");
        cx.simulate_click(context.center(), gpui::Modifiers::default());
        draw(cx);
        assert_eq!(
            app.read_with(cx, |app, _| app.usage_settings.chart_series),
            ChartSeries::Context
        );
        assert!(cx.debug_bounds("usage-chart").is_some());
        assert!(
            cx.debug_bounds("usage-chart-series-generated").is_some(),
            "the generated series remains one click away"
        );
    }

    // ---- adversarial audit v2: independent oracles -------------------------
    //
    // These fixtures deliberately use awkward rows: input 0, a cache-only row
    // (input 0, output 0, reasoning 0), reasoning > output, absent
    // provider/model/agent, a row exactly at the window start, a row 1 ms
    // before it, a future-dated row, and a row far outside the window. The
    // expected sums below are written out by hand; no page helper is used as
    // the oracle for the hero or the context figure.

    #[test]
    fn adversarial_fixture_has_one_row_set_and_exact_honest_sums() {
        let cutoff = UsageRange::Days7.cutoff_ms(FIXED_NOW).unwrap();
        // 2026-01-09T00:00:00Z
        assert_eq!(DayBoundary::utc().day_key(cutoff), "2026-01-09");

        let mut cache_only = row(
            "ses_child",
            "cache_only",
            FIXED_NOW - 3_600_000,
            (0, 0, 0, 700, 300),
            0.0,
        );
        cache_only.parent_session_id = Some("ses_parent".to_string());
        cache_only.provider.clear();
        cache_only.model.clear();
        cache_only.agent.clear();
        let mut child = row(
            "ses_child",
            "child_real",
            FIXED_NOW - 3_500_000,
            (3, 2, 1, 4, 5),
            0.0,
        );
        child.parent_session_id = Some("ses_parent".to_string());

        let rows = vec![
            // Exactly at the window start: reasoning (9) > output (5), input 0.
            row("ses_parent", "at_start", cutoff, (0, 5, 9, 0, 0), 0.0),
            // One millisecond before the window: must appear in no figure.
            row(
                "ses_parent",
                "one_ms_before",
                cutoff - 1,
                (900_000, 900_000, 900_000, 900_000, 900_000),
                9.0,
            ),
            cache_only,
            child,
            // Future-dated in the ledger: excluded as a clock-skew artifact.
            row(
                "ses_parent",
                "future",
                FIXED_NOW + 3 * DAY_MS,
                (6, 7, 8, 9, 10),
                0.0,
            ),
        ];
        let report = Report::build(rows, Vec::new(), UsageRange::Days7, FIXED_NOW);

        // Hand-computed oracle for the three counted rows (A/C/D). The
        // future-dated E is excluded before any figure is folded:
        // generated = A(5+9) + C(0+0) + D(2+1)                = 17
        // input     = A 0    + C 0    + D 3                   = 3
        // cache_read= A 0    + C 700  + D 4                   = 704
        // cache_wr  = A 0    + C 300  + D 5                   = 305
        // context   = 3 + 704 + 305                           = 1,012
        assert_eq!(report.future_rows, 1, "E is disclosed as excluded");
        assert_eq!(report.row_count, 3, "three rows are inside the window");
        assert_eq!(report.totals.messages, 3);
        assert_eq!(report.totals.output + report.totals.reasoning, 17);
        assert_eq!(report.totals.input, 3);
        assert_eq!(report.totals.cache_read, 704);
        assert_eq!(report.totals.cache_write, 305);
        assert_eq!(
            report.totals.input + report.totals.cache_read + report.totals.cache_write,
            1_012
        );
        assert_eq!(report.totals.cost, 0.0, "the out-of-range 9.0 is excluded");
        assert_eq!(generated_of(&report.totals), 17);
        assert_eq!(context_of(&report.totals), 1_012);

        // Every table and the chart must fold this exact same three-row set.
        // Sum raw fields, not the page's helpers, so the oracle is independent.
        let provider_generated: u64 = report
            .providers
            .iter()
            .map(|g| g.totals.output + g.totals.reasoning)
            .sum();
        let provider_context: u64 = report
            .providers
            .iter()
            .map(|g| g.totals.input + g.totals.cache_read + g.totals.cache_write)
            .sum();
        let model_generated: u64 = report
            .models
            .iter()
            .map(|g| g.totals.output + g.totals.reasoning)
            .sum();
        let model_context: u64 = report
            .models
            .iter()
            .map(|g| g.totals.input + g.totals.cache_read + g.totals.cache_write)
            .sum();
        let agent_generated: u64 = report
            .agents
            .iter()
            .map(|g| g.totals.output + g.totals.reasoning)
            .sum();
        let agent_context: u64 = report
            .agents
            .iter()
            .map(|g| g.totals.input + g.totals.cache_read + g.totals.cache_write)
            .sum();
        let session_generated: u64 = report
            .sessions
            .iter()
            .map(|s| s.totals.output + s.totals.reasoning)
            .sum();
        let session_context: u64 = report
            .sessions
            .iter()
            .map(|s| s.totals.input + s.totals.cache_read + s.totals.cache_write)
            .sum();
        let day_generated: u64 = report
            .days
            .iter()
            .map(|d| d.totals.output + d.totals.reasoning)
            .sum();
        let day_context: u64 = report
            .days
            .iter()
            .map(|d| d.totals.input + d.totals.cache_read + d.totals.cache_write)
            .sum();

        for (label, generated, context) in [
            ("provider", provider_generated, provider_context),
            ("model", model_generated, model_context),
            ("agent", agent_generated, agent_context),
            ("session", session_generated, session_context),
            ("day", day_generated, day_context),
        ] {
            assert_eq!(generated, 17, "{label} generated must equal the hero");
            assert_eq!(context, 1_012, "{label} context must equal context card");
        }

        // The parent session row excludes its child rows; it is not a rollup.
        let parent = report
            .sessions
            .iter()
            .find(|s| s.session_id == "ses_parent")
            .unwrap();
        assert_eq!(parent.totals.output + parent.totals.reasoning, 14);
        assert_eq!(
            parent.totals.input + parent.totals.cache_read + parent.totals.cache_write,
            0
        );
        let child = report
            .sessions
            .iter()
            .find(|s| s.session_id == "ses_child")
            .unwrap();
        assert_eq!(child.totals.output + child.totals.reasoning, 3);
        assert_eq!(
            child.totals.input + child.totals.cache_read + child.totals.cache_write,
            1_012
        );
        assert_eq!(
            (parent.totals.output + parent.totals.reasoning)
                + (child.totals.output + child.totals.reasoning),
            17,
            "parent + child are each counted once, never parent-over-child"
        );

        // Absent attribution is one bucket, and the literal label stays distinct.
        let unknown = report
            .providers
            .iter()
            .find(|g| g.key == UNKNOWN_GROUP_LABEL)
            .expect("absent provider is labelled as not reported");
        assert_eq!(unknown.totals.output + unknown.totals.reasoning, 0);
        assert_eq!(
            unknown.totals.input + unknown.totals.cache_read + unknown.totals.cache_write,
            1_000
        );
        assert_eq!(report.providers.len(), 2);
        assert_eq!(report.models.len(), 2);
        assert_eq!(report.agents.len(), 2);
    }

    #[gpui::test]
    fn adversarial_rendered_page_matches_the_independent_fixture(cx: &mut gpui::TestAppContext) {
        let now = now_ms();
        let mut cache_only = row(
            "ses_child",
            "cache_only",
            now - 3_600_000,
            (0, 0, 0, 700, 300),
            0.0,
        );
        cache_only.parent_session_id = Some("ses_parent".to_string());
        cache_only.provider.clear();
        cache_only.model.clear();
        cache_only.agent.clear();
        let mut child = row("ses_child", "child_real", now - 3_500_000, (3, 2, 1, 4, 5), 0.0);
        child.parent_session_id = Some("ses_parent".to_string());
        let fixture = Fixture::spawn(
            &[
                // reasoning 9 > output 5 and input 0: still exactly 14 generated.
                row("ses_parent", "msg_a", now - 3_600_000, (0, 5, 9, 0, 0), 0.0),
                cache_only,
                child,
                // Future-dated: excluded as a clock-skew artifact.
                row("ses_parent", "msg_e", now + 3 * DAY_MS, (6, 7, 8, 9, 10), 0.0),
                // Outside the default 30-day window; its 9-digit values must not leak.
                row(
                    "ses_parent",
                    "outside",
                    now - 40 * DAY_MS,
                    (900_000, 900_000, 900_000, 900_000, 900_000),
                    9.0,
                ),
            ],
            &[],
        );
        let settings = fixture.settings();
        let pending = Rc::new(RefCell::new(PendingOpenPaths::default()));
        let engine = fixture.engine.clone();
        let (app, cx) =
            cx.add_window_view(move |_, cx| VelaApp::new(engine, settings, None, pending, cx));
        cx.simulate_resize(size(px(1200.), px(2400.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(1200.), px(2400.)), |_, _| {
                app.clone().into_any_element()
            });
        };
        app.update(cx, |app, _| {
            app.settings_open = true;
            app.settings_section = SettingsSection::Usage;
        });
        let _ = take_rendered_text();
        draw(cx);
        let rendered = take_rendered_text();

        // Hero is exactly output + reasoning (17), never the future or 900k
        // excluded rows.
        assert!(cx.debug_bounds("usage-hero-generated-value-17").is_some());
        assert!(cx.debug_bounds("usage-hero-reasoning-value-10").is_some());
        assert!(cx.debug_bounds("usage-hero-generated-value-900,014").is_none());
        // Context is exactly input + cache read + cache write (1,012).
        assert!(cx.debug_bounds("usage-context-value-1,012").is_some());
        assert!(cx.debug_bounds("usage-context-input-value-3").is_some());
        assert!(cx.debug_bounds("usage-context-cache-read-value-704").is_some());
        assert!(cx.debug_bounds("usage-context-cache-write-value-305").is_some());
        // Cache share is against context (704 / 1,012 = 69.6%), not generated.
        assert!(cx.debug_bounds("usage-cache-warmth-69.6").is_some());
        assert!(
            cx.debug_bounds("usage-future-rows-notice-1").is_some(),
            "the excluded future-dated row is disclosed"
        );
        let combined = format_tokens(17 + 1_012);
        assert_eq!(combined, "1,029");
        assert!(
            rendered.iter().all(|text| !text.contains(&combined)),
            "the page never renders generated + context: {rendered:?}"
        );

        let details = cx.debug_bounds("usage-details-toggle").unwrap();
        cx.simulate_click(details.center(), gpui::Modifiers::default());
        draw(cx);
        // Provider table: anthropic 17/12, absent attribution 0/1,000.
        assert!(
            cx.debug_bounds("usage-provider-table-row-0-generated-17")
                .is_some()
        );
        assert!(
            cx.debug_bounds("usage-provider-table-row-0-context-12")
                .is_some()
        );
        assert!(
            cx.debug_bounds("usage-provider-table-row-0-input-3")
                .is_some()
        );
        assert!(
            cx.debug_bounds("usage-provider-table-row-1-generated-0")
                .is_some()
        );
        assert!(
            cx.debug_bounds("usage-provider-table-row-1-context-1,000")
                .is_some()
        );
        // Session table: parent 14/0, child 3/1,012; the child is flagged and
        // every session row says it is Vela-window usage, not lifetime usage.
        assert!(
            cx.debug_bounds("usage-session-table-row-0-generated-14")
                .is_some()
        );
        assert!(
            cx.debug_bounds("usage-session-table-row-0-context-0")
                .is_some()
        );
        assert!(
            cx.debug_bounds("usage-session-table-row-1-generated-3")
                .is_some()
        );
        assert!(
            cx.debug_bounds("usage-session-table-row-1-context-1,012")
                .is_some()
        );
        assert!(
            cx.debug_bounds("usage-session-table-child").is_some(),
            "the subagent row carries the Child badge"
        );
        assert!(cx.debug_bounds("usage-session-table-scope").is_some());
    }

    #[test]
    fn adversarial_cache_share_is_measured_against_context_at_the_exact_threshold() {
        // 50,000 cache-read of a 100,000 context = 50.0%. Against generated
        // (50,000) it would have read 100%; against context it is 50%.
        let warm = totals_of(50_000, 40_000, 10_000, 50_000, 0);
        assert_eq!(generated_of(&warm), 50_000);
        assert_eq!(context_of(&warm), 100_000);
        assert_eq!(cache_share_percent(&warm), Some(50.0));
        assert!(!cache_is_cold(&warm));
        assert_eq!(cache_warmth_line(&warm), "50.0% cached");

        // Exactly 25.0% is not below the trigger: no warning.
        let at_threshold = totals_of(750, 0, 0, 250, 0);
        assert_eq!(context_of(&at_threshold), 1_000);
        assert_eq!(cache_share_percent(&at_threshold), Some(25.0));
        assert!(!cache_is_cold(&at_threshold));
        assert_eq!(cache_warmth_line(&at_threshold), "25.0% cached");

        // One token colder (24.9%) and the warning branch fires.
        let below = totals_of(751, 0, 0, 249, 0);
        assert_eq!(cache_share_percent(&below), Some(24.9));
        assert!(cache_is_cold(&below));
        assert_eq!(
            cache_warmth_line(&below),
            "24.9% cached · context was re-sent uncached"
        );

        // A short call is below the 1,000-token floor: no cold warning yet.
        let short = totals_of(999, 0, 0, 0, 0);
        assert_eq!(cache_share_percent(&short), Some(0.0));
        assert!(!cache_is_cold(&short));
        assert_eq!(cache_warmth_line(&short), "0.0% cached");

        // Cache-write-only context has zero read share and is called cold.
        let written = totals_of(0, 0, 0, 0, 1_000);
        assert_eq!(context_of(&written), 1_000);
        assert_eq!(cache_share_percent(&written), Some(0.0));
        assert!(cache_is_cold(&written));
        assert_eq!(
            cache_warmth_line(&written),
            "0.0% cached · context was re-sent uncached"
        );

        // No context at all: "not recorded", never 0.0%.
        let empty = Totals::default();
        assert_eq!(cache_share_percent(&empty), None);
        assert!(!cache_is_cold(&empty));
        assert_eq!(cache_warmth_line(&empty), "Cache share not recorded");
    }

    // Regression guard (was a defect proof): visible parts add up to the
    // visible total because each row is rounded once to the report's display
    // unit and the total is the integer sum of those units. Two 0.0000006
    // rows now render 0.000001 + 0.000001 against a 0.000002 total.
    #[test]
    fn cost_rows_add_up_when_each_row_is_rounded_once() {
        let mut first = row("ses_a", "msg_a", FIXED_NOW - 1_000, (0, 0, 0, 0, 0), 0.0000006);
        first.provider = "provider_a".to_string();
        first.model = "model_a".to_string();
        let mut second = row("ses_b", "msg_b", FIXED_NOW - 2_000, (0, 0, 0, 0, 0), 0.0000006);
        second.provider = "provider_b".to_string();
        second.model = "model_b".to_string();
        let report = Report::build(
            vec![first, second],
            Vec::new(),
            UsageRange::All,
            FIXED_NOW,
        );

        assert_eq!(
            report.cost_decimals, 6,
            "0.0000006 is still visible at six decimals"
        );
        let rendered_total = format_cost_units(report.cost_units, report.cost_decimals);
        assert_eq!(
            rendered_total, "0.000002",
            "the displayed total is the sum of the displayed cells"
        );

        let rendered_parts: Vec<String> = report
            .providers
            .iter()
            .map(|group| format_cost_units(group.cost_units, report.cost_decimals))
            .collect();
        assert_eq!(
            rendered_parts,
            vec!["0.000001".to_string(), "0.000001".to_string()],
            "each provider cell is nonzero and visible"
        );

        let parts_units: u128 = report.providers.iter().map(|group| group.cost_units).sum();
        assert_eq!(
            parts_units, report.cost_units,
            "visible provider rows must add up to the visible total cost"
        );
        let parts_sum: f64 = rendered_parts
            .iter()
            .map(|part| part.parse::<f64>().unwrap())
            .sum();
        assert_eq!(parts_sum, rendered_total.parse::<f64>().unwrap());
    }

    // Regression guard (was a defect proof): a far-future row is excluded from
    // the dashboard before any figure is folded, so the 7-day chart stays on
    // today and every bar belongs to the selected window.
    #[test]
    fn far_future_row_is_excluded_so_the_chart_agrees_with_the_hero() {
        let rows = vec![
            row("ses_1", "today", FIXED_NOW - 3_600_000, (10, 6, 0, 0, 0), 0.0),
            row(
                "ses_1",
                "far_future",
                FIXED_NOW + 400 * DAY_MS,
                (500, 40, 0, 0, 0),
                0.0,
            ),
        ];
        let report = Report::build(rows, Vec::new(), UsageRange::Days7, FIXED_NOW);

        assert_eq!(report.future_rows, 1, "the row dated 400 days ahead is excluded");
        assert_eq!(
            generated_of(&report.totals),
            6,
            "the hero counts only the in-window row"
        );
        assert_eq!(context_of(&report.totals), 10);
        assert!(
            !report.chart_truncated,
            "excluding the future row keeps the 7-day chart at 7 slots"
        );
        assert_eq!(report.days.len(), 7);

        let today_key = DayBoundary::utc().day_key(FIXED_NOW);
        assert!(
            report
                .days
                .iter()
                .all(|slot| slot.day.as_str() <= today_key.as_str()),
            "no bar is dated after today"
        );
        assert_eq!(
            report.days.last().unwrap().day,
            today_key,
            "the chart ends today, not 400 days ahead"
        );

        let bar_generated: u64 = report
            .days
            .iter()
            .map(|slot| slot.totals.output + slot.totals.reasoning)
            .sum();
        let bar_context: u64 = report
            .days
            .iter()
            .map(|slot| slot.totals.input + slot.totals.cache_read + slot.totals.cache_write)
            .sum();
        assert_eq!(bar_generated, 6);
        assert_eq!(bar_context, 10);
        assert_eq!(
            bar_generated,
            generated_of(&report.totals),
            "chart bars must agree with the hero for the same range"
        );
        assert_eq!(bar_context, context_of(&report.totals));
        assert_eq!(
            future_rows_notice(report.future_rows),
            "1 row(s) dated in the future are excluded; check your system clock."
        );
    }

    // Regression guard (was a defect proof): reasoning is already inside the
    // hero value, so the sub-line says "includes", matching the tables' "of
    // which" relation. For the real fixture (output 1,415, reasoning 1,013,
    // generated 2,428) the page reads "2,428" with "includes 1,013 reasoning"
    // beneath it, never an invitation to add up to 3,441.
    #[test]
    fn hero_presents_included_reasoning_as_included() {
        let totals = totals_of(68_034, 1_415, 1_013, 1_792, 0);
        assert_eq!(generated_of(&totals), 2_428, "the hero value is correct");
        assert_eq!(
            context_of(&totals),
            69_826,
            "the real fixture's context is input + cache read"
        );
        assert_eq!(
            cache_warmth_line(&totals),
            "2.6% cached · context was re-sent uncached"
        );
        assert_eq!(
            reasoning_subline(&totals),
            "includes 1,013 reasoning",
            "reasoning is already inside the 2,428, so it cannot be 'plus'; \
             the tables use 'of which' for the same relation"
        );
    }
}
