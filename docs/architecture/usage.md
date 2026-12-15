# Token usage accounting

Canonical owner for how Vela counts tokens: the ledger, the scope rule, and
every known way a number can be wrong. The UI that renders it is
`crates/vela-ui/src/usage_settings.rs`; the implementation is
`crates/vela-engine/src/usage_ledger.rs` with its wiring in `engine.rs`.

## Scope rule

The dashboard measures **only tokens that flowed through Vela**. OpenCode used
standalone — before, after, or between Vela turns — is out of scope, even in a
session Vela also drives.

This is enforced structurally, not by convention:

- A **drive window** opens when Vela dispatches a prompt and closes on a
  terminal event, a new prompt for the same session, a runtime disconnect, or
  the 30-minute age backstop.
- Terminal closure is **turn-scoped**. Idle, inactive `session.status`, and
  `execution.succeeded/failed` name a session but no execution or message, so
  the runtime's own emission stamp (`created`) is the turn identity. A terminal
  stamped **before** the window opened belongs to an earlier turn — it can
  still be queued in the SSE stream when the new prompt opens — and is ignored
  instead of closing the window. New-prompt, disconnect, and age closures are
  not turn-ambiguous and stay unconditional.
- A row is recorded only for an assistant message whose `time.created` falls
  inside a window.
- Hydrating or opening a session for viewing never records.

## Source of truth

Per-call numbers come from **assistant messages** returned by the runtime:
`tokens{input, output, reasoning, cache{read, write}}`, `cost`, `agent`, and
`model{id, providerID}`.

- `tokens.input` **excludes** cache read/write. The provider prompt total is
  `input + cache.read + cache.write`.
- `session.usage.updated` is a **cumulative session snapshot**. It is never
  summed and never used for per-call attribution. It is used only for the
  unattributable figure.
- Parent session counters **exclude** child sessions; children are separate
  sessions linked by `parent_id`.

## Ledger

Append-only JSONL at `<data dir>/usage/ledger.jsonl`, one row per line, loaded
into memory at engine start.

- Idempotent key `(session_id, message_id)`. Replay, reconnect and reconcile
  update the same row.
- Only a meaningful change appends a line (tokens, cost, finish, agent, model,
  provider, parent, created time). The local receipt stamp is not compared, so
  re-observations do not rewrite.
- On load a torn tail is repaired before anything appends: a partial line is
  truncated to the last valid newline, and a complete row missing only its
  newline is terminated rather than discarded.
- One write per row with append semantics, so concurrent appends cannot
  interleave inside a row.

## Unattributable spend

```
unattributed = max((latest_cumulative − baseline) − Σ rows, 0)
```

The baseline is the cumulative snapshot captured when a session's **first**
window opens, and it is never overwritten. It is what keeps pre-Vela spend out.

This figure can include hidden title/summary calls **and** spend from other
clients on the same session between Vela turns. Vela cannot split those apart,
so it is reported separately, excluded from headline totals, and never
attributed to an agent.

## Known limits

- A crash during the single in-flight append loses that one row. Earlier rows
  are never corrupted, and the next row can never merge with the fragment.
- No per-row fsync: a power loss can drop a suffix of recent rows.
- Load-time tail repair is not safe against a second process writing the same
  ledger. Vela's engine is single-process; sharing one profile between two
  instances is unsupported.
- On disconnect, windows close **without** reconcile. Genuine Vela spend in the
  interrupted turn's tail is deliberately left unrecorded rather than risk
  importing another client's spend.
- A lost terminal event with no new prompt and no disconnect can record later
  same-session messages until the 30-minute backstop. Bounded, not eliminated:
  the live payload cannot say which client produced a message.
- Terminal scoping is time-based, not identity-based, because the wire carries
  no execution/message identity on a terminal. Two residuals follow: a terminal
  stamped in the same millisecond the window opened is treated as current, and
  a *later*-stamped terminal from another client's turn on the same session
  still closes Vela's window early. A runtime whose clock lags Vela's by more
  than a turn would have its real terminals ignored; its messages would already
  fall outside `opened_at_ms` under the same rule.
- There is no backfill. Rows begin when the ledger begins; earlier dates are
  "not recorded", never zero.

## Dashboard display contracts

- **Coverage is explicit.** The unattributable card is measured over all
  sessions Vela has driven (`UsageLedger::unattributable_coverage`,
  `Engine::usage_unattributable_coverage`). When some driven sessions have no
  baseline/snapshot the card shows the measured value plus
  `N of M driven sessions have no baseline/snapshot yet; their spend is not in the unaccounted figure`
  and a partial-coverage detail; it never presents the subtotal as
  complete, and it never claims the recorded rows or the hero are understated.
  With no measured session it shows "Not recorded", never zero.
  Unaccounted usage is lifetime-scoped, so an empty range still exposes the
  card behind Details rather than making the figure unreachable.
- **One row set everywhere.** Totals, daily buckets, and all four tables are
  folded from the same range-filtered rows. Rows dated after the load time are
  clock-skew artifacts: they are excluded before any fold and disclosed with
  `N row(s) dated in the future are excluded; check your system clock.` Day
  slots end at today, so a future date can never extend the window or hide the
  real bars.
- **Damaged ledgers are disclosed.** `Engine::usage_ledger_warnings` is read at
  report load. A non-empty list renders a banner above the summary —
  `N ledger line(s) could not be read; totals may be understated` plus the first
  warning, truncated — in every range, including an empty one. Numbers are
  still shown; the banner never suppresses them.
- **Freshness is visible.** The range card renders `as of HH:MM` (UTC) from the
  report's load stamp. Entering the Usage tab reloads the report, so a page left
  open across midnight does not keep yesterday's window. There is no polling.
- **Costs never hide real spend.** Costs normally render with six decimals. A
  report chooses one precision across its summary, table cells, and totals,
  raised only when needed so a nonzero cost cannot render as `0.000000` (for
  example `0.0000004`); because the precision is shared, cells do not round
  independently at different scales. `UsageRow.cost` is `Option<f64>`, so
  presence survives to disk: a missing field is `None` and renders
  `not reported`, while a present `0.0` (a free model) is a reported zero and
  renders `0.000000`. The JSONL omits `cost` when absent; a legacy line that
  carries `cost: 0.0` loads as `Some(0.0)`, never as absence. Rows without a
  cost are excluded from the cost sum and counted, and the cost card states
  how many rows did not report one. The agent-panel popup still reads the
  cumulative `SessionUsage.cost` as a plain `f64` and keeps its conservative
  "not reported" copy for zero.
- **Absent attribution is its own bucket.** Grouping uses
  `UsageRow::provider_group` / `model_group` / `agent_group`. Absence renders as
  `Unknown (not reported)`; a literal provider/model/agent named `unknown`
  keeps a separate row.

## Verification

```sh
cargo test -p vela-engine --lib usage
cargo test -p vela-engine --test engine_flow
cargo test -p vela-engine --test adversarial_double_count
cargo test -p vela-engine --test adversarial_scope
cargo test -p vela-ui usage_settings
```
