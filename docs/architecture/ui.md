# GPUI presentation layer (`vela-ui`)

**Owns:** the native window and render tree, VelaApp state, shell/layout,
simultaneous agent panels, session sidebar, transcript/composer presentation,
Markdown rendering, settings/provider surfaces, terminal and browser chrome,
native text input, focus/keyboard routing, toasts, and accessibility semantics.

**Does not own:** network/disk/PTY work, transcript projection, service
discovery, durable persistence formats, file recovery, terminal escape
interpretation, or WebView policy. Those are engine/core/adapter/platform
responsibilities. Known UI persistence debt is listed below.

The editor/explorer surface is large enough to have its own owner:
[editor.md](editor.md).

## Entry points

| Entry point | Responsibility |
|---|---|
| `vela_ui::run` | creates the GPUI application/window and mounts `VelaApp` |
| `VelaApp` (`app.rs`) | central UI state, engine subscriptions, actions, render orchestration |
| `impl Render for VelaApp` | shell composition and panel/window layout |
| `EngineUpdate` handling | pulls engine snapshots and updates UI-owned state |
| `scripts/run-parity.sh` | isolated QA launch used for visual checks |

`app.rs` is a large composition root. Prefer a focused helper module when
adding behavior; do not grow the central match/render path unless the behavior
is genuinely shell-wide.

## Shell and panel map

`crisp.rs` implements the Crisp interface, saved as `crisp`.
Midnight supplies its reference dark surfaces. Other color themes retain
their palettes. The 226px navigation pane becomes a drawer when docking it
would leave less than 340px of workspace. Sidebar widths are window-local.
Opening a session preserves the chosen width. Fresh launches start at the
shell default. The fixed footer retains Settings even in an empty Files view.
The adjacent Files/Sessions switch follows the active sidebar view. Terminal,
Changes and Browser use the same actions as the other shells' activity rail.
The title opens the session context menu. Split acts on the active editor.
Closing a breadcrumb in a split removes that pane and keeps its documents.
Closing the primary pane promotes the next editor with its view state.
The final pane uses the standard document close and unsaved-change flow.

The 40px header overlays a standalone conversation with a 48px list inset.
A second row brings these values to 72px and 80px when less than 425px
remains beside a docked sidebar or 560px with the sidebar hidden or overlaid.
The Files switch adds 85px to the breakpoint and Pages adds another 85px. Below
330px the group switch gets a separate row. The strip uses 36px above the
editor or browser, including in the native web view offset. Group counts,
selection and closing reference the document workspace and browser tab
registry directly. Tabs live in memory for the current Vela process.
Pages appears only while browser tabs exist. Control plus, minus and zero
adjust or reset zoom for the active page, including while WebKit owns focus.
Dragging a file onto another editor exchanges visible selections. A drop on
the terminal hides the tray and targets the final editor split, creating one
if needed. The PTY remains alive and receives no input from the drop.
Editors, terminals, tiled panels and child sessions reserve the header row.
When the side-by-side layout would leave less than 280px for the editor,
Crisp stacks the agent below it. The terminal height is capped for that
layout. The native browser uses the same reduced height and full column
width. Widening the window restores the preferred panel widths.
The normal transcript, streaming, selection and composer paths remain shared.
The plus control opens the attachment chooser directly. The model menu
consumes wheel events at the card boundary, including at the ends of the list. Model text yields to the effort and send controls. Crisp opens
the model or effort list directly and returns focus to the invoking button.
Settings search filters navigation labels and keywords locally.

All three interfaces use Vela Sans for UI and agent prose, with 14px chat
text, 22.75px leading and 20px composer lines in the expanding composer.
Source editor, terminal and inline code retain their monospace fonts.
The static Vela Sans faces come from the bundled Inter variable font.
Run `python3 scripts/crisp-fonts.py` with FontTools 4.59.1 to regenerate
them. Their license is `crates/vela-ui/assets/inter-OFL.txt`. For an isolated
macOS Metal preview set `VELA_CRISP_PREVIEW` to an output PNG path and run
`cargo test -p vela-ui crisp_metal_preview -- --ignored`. Optional
`VELA_CRISP_WIDTH`, `VELA_CRISP_MENU` and `VELA_CRISP_LONG` select a width, open the menu and fill the input.
Set `VELA_CRISP_VIEW` to `empty`, `files`, `split`, `pages`, `terminal`, `picker`, `plus`, `appearance`, `providers`,
`voice`, `model`, `harnesses`, `servers` or `about` to inspect a specific view.

| Area | Modules | Responsibility |
|---|---|---|
| Shell/theme | `theme.rs`, `surface.rs`, `icons.rs`, `typography.rs`, `pixel_art.rs` | tokens, rounded/clipped surfaces, original vector glyphs, shell chrome |
| Panels | `panel_layout.rs`, `panels.rs` | 1–8 panel grid geometry, activation, per-panel composer/scroll snapshots |
| Sidebar | `session_sidebar.rs` | pinned/recent sessions, project history, filtering, context menus |
| Settings | `settings.rs`, `model_settings.rs`, `preview_settings.rs` | shared Settings layout, appearance/model/preview sections |
| Window/lifecycle | `window_state.rs`, `close.rs`, `workspace_close.rs`, `platform_quit.rs` | window-size measurement/restore request, dirty-close/quit coordination |
| Platform | `platform_menu.rs`, `platform_prompt.rs`, `platform_quit.rs` | AppKit menus, file/folder panels, native termination |
| Feedback | `toasts.rs`, `shimmer.rs`, `focus.rs`, `scroll.rs` | transient feedback, running shimmer, focus outlines, auto-scroll |
| Input | `input.rs`, `multiple_selection.rs` | native text input/IME ranges, clipboard, undo, multi-select, bounded multiline scrolling |

Default, Aurora and Crisp share state and commands. Retired shell preferences
resolve to Default. Each starts with a 226px navigation pane. Project folders
start collapsed. Dragging a project onto a sibling moves it to that position
in the saved workspace list. The session context menu displays and copies its ID.

Panels retain independent session, transcript, composer, focus, scroll, forms,
permissions, and revert state. Same-root panels intentionally have separate
activation scopes, document buffers, tabs, selection/undo, and split groups;
never share editor panes merely because two panels point at the same directory.
Agent Mode gives the tiled grid the workspace beside the rail. The grid rows
divide the height available below the tabs, and each virtual transcript fills
the space above its panel's composer and interaction docks.

## Agent conversation surfaces

“Go off on a tangent” opens a local preview. The selected row supplies an
excerpt only. Until the first side prompt, the main transcript stays complete
and Back or End closes the sheet without an engine command. On first send,
capture the latest idle main message, even when the selected row is older.
Split the two views after that message and preserve the main composer draft
while the tangent is active. Only trim side rows after confirmed cleanup.

| Area | Modules | Responsibility |
|---|---|---|
| Transcript | `transcript_view.rs`, `transcript_viewport.rs`, `turn_anchor.rs` | shared virtualized rows, chronological activity, actions, copy/undo/edit, revert docks, reading and follow state |
| Tools | `tool_view.rs` | summaries, expandable input/output, shell/patch bodies, files, nested calls, copy, status |
| Markdown | `markdown_view.rs`, `inline_flow.rs`, `markdown_images.rs`, `math.rs`, `math_layout.rs` | native block/inline layout, tables, code, links, images, structured display math, accessible text |
| Composer | `composer.rs`, `attachments.rs`, `model_picker.rs`, `slash_args.rs` | prompt input, model/strength pickers, attachments, `@` refs, slash commands |
| Queue | `inbox.rs` | runtime inbox + durable local queue, steer/cancel/edit/retry/reorder |
| Forms | `forms.rs` | pending form dock; answers survive periodic refresh |
| Providers | `providers.rs`, `provider_oauth.rs`, `provider_usage.rs`, `provider_validation.rs` | credential forms, OAuth state, usage cards, field validation |
| Subagents | `subagent.rs` | child-session presentation and navigation |

Rendering invariants:

- Focused and inactive panels share a row projector and renderer. Prose stays
  in source order when tools or reasoning arrive. Details expand in place and
  answer footers follow message completion.
  Each work sequence between explanations has one compact disclosure line from
  its first activity, keyed by that activity for its lifetime. Reasoning and
  tools share that sequence across internal step/message boundaries. Default
  text is human (Read files, Edited files, Ran checks). Expanded work shows
  compact tool entries with workspace-relative paths and individual input/output
  disclosure. Internal thought headers and commentary copy footers stay out of
  mixed tool lists. Reasoning-only sequences can still be inspected. Headers and
  leaves stay siblings while collapsed; disclosure reveals existing leaf identities.
  A settled turn with commentary and routine tool activity can fold the work
  behind a single elapsed-time disclosure. Its trailing answer remains visible.
  An open detail retains its place, and failed, interrupted, or consequential
  work stays surfaced. OpenCode and DSH identify completion at settlement.
  Explicit live reasoning shows Thinking before the first summary characters
  arrive. After a tool completes, this line sits below its stable disclosure.
  New calls appear below earlier completed work. Adjacent finished calls
  collapse together again after settlement. Parallel subagent cards keep
  their positions as individual agents finish. Running tool glyphs rotate
  every 700 ms unless reduced motion is enabled.
  Work headers have 21 px line boxes, 16 px between primary rows and 12 px
  between expanded details. Collapsed leaves keep a constant zero-height
  revision while hidden output changes.
  Single-choice forms render numbered, focusable options. A required choice must
  still be available after a form refresh before its answer can be submitted.
  In a focused workspace, clicking a successful read or edit filename in
  expanded work opens the existing editor preview. Panel tiles keep their
  disclosure behavior. The link checks session and directory at click time
  and only passes workspace-relative paths to the editor.
  The active summary paints one shaped label. Its highlight follows a
  three-second cycle for short labels. A delayed wake replaces frame
  requests during the quiet interval. Changing the caption preserves the sweep
  position. Completed summaries and reduced motion use a static label.
  Successful local work folds; failures, warnings, delegates and consequential
  operations stay surfaced. Distinct unresolved delegates never merge by
  matching descriptions; ambiguous navigation waits for runtime identity.
- Lists splice by stable row identity and invalidate only changed measurements.
  Prose rows and delegated agents have independent native view boundaries.
  Reuse uses actual list-measured sizes, retains them when temporarily offscreen,
  and invalidates on source/Markdown revision, UI interaction, explicit remeasure
  or layout/theme changes. A growing answer tail remains naturally measured.
  While a turn reservation is active, the final row uses natural measurement:
  its native list box includes borrowed space, which must never become a
  cached content height after more content arrives.
  The focused transcript reserves a fixed, symmetric scrollbar gutter.
  The header timer and menu occupy space outside the scroll range.
  Overflow changes thumb visibility without moving or rewrapping the text.
  Wheel and thumb share the padded scroll range. Scrolling preserves settled
  row measurements, and the idle return-to-bottom animation runs on native
  window frames. GPUI applies both discrete wheel ticks and precise scrolling
  during input dispatch. When the list leaves tail follow, the receiving panel
  records that intent immediately so a simultaneous stream update preserves
  the reading position. Edge detection and the return-to-bottom button update
  after GPUI releases its borrow of the list.
  A reader keeps their row and pixel offset where possible. Follow uses GPUI's
  native tail mode. A matching newly observed canonical prompt anchors the
  beginning of the turn near the top even when its reply grows past the
  viewport. A reservation supplies the missing space for a short reply.
  Readers can scroll freely or jump to the latest output to resume following.
  The prompt and answer column aligns with the composer card in wide panels.
  The response footer offers direct Markdown copy and the message menu.
  Copy feedback belongs to a single panel instance and answer.
  The right-aligned prompt bubble uses the current theme’s accent as a tint.
  Its action button sits outside the text and appears on hover or focus.
  Optimistic queue rows cannot start the anchor. Removing or editing a queued prompt disarms pending matches
  for that text in its session, including ambiguous identical queued entries.
  Matching is best effort without a runtime request identifier.
- Streaming Markdown fences stay plain until settled. Newly appended prose
  fades in over 133 ms on the native frame clock. A short span brightens
  together. Large bursts stagger up to four groups over at most 120 ms.
  Plain prose reuses shaped glyphs, including when a delta extends the last
  word. An in-flight fade can finish when the
  answer settles. Opacity changes paint only, leaving wrapping, selection,
  and scroll geometry intact. Inline code shares the prose fade. Reduced motion,
  replayed prose and fenced code paint immediately.
- Display math is a structured native layout, not a styled string. `math_layout.rs` parses the TeX subset into an AST and lays out stacked fractions with spanning rules, radicals, script sizing and offsets, operator limits, stretched delimiters, matrix/aligned grids, accents and braces, with the display block exposed as an accessible `Role::Math` node (readable label plus TeX description). Inline math stays a math-font run inside the inline flow.
- Inline layout reuses unchanged shaped runs in the same window and element.
  All panel widths use the same native type scale and block spacing. Lists
  reserve a marker column, and quotes use a single leading inset. Inline paths
  stay together when they fit a line. Longer tokens break at Unicode break
  opportunities, then grapheme boundaries, with padding on each visual line.
  Tables share available space equally subject to cell minima, with a single
  header rule and a horizontal viewport when the minimum widths exceed the pane.
  Appends reuse the already-shaped prefix only when the bytes, style, and
  recomputed line-break boundaries still match. The derived cache is bounded
  independently of source and parser retention; offscreen glyphs are not painted.
  Probes with no inline width defer text wrapping until layout supplies a
  positive width.
  Oversized plain ASCII runs use native wrapping while preserving their full
  text. Repeated plain table cells share intrinsic measurements within a table.
  When a large plain assistant table's intrinsic columns fit, it keeps its
  full height and materializes only the visible rows. Wrapped, rich and
  selectable tables retain their general renderer, because selectable prose
  binds every painted run to its projected segment index.
- Adjacent session invalidations are batched in a bounded foreground update.
  Each visible panel reads the latest engine snapshot; other events and lag
  recovery retain their delivery order.
  The session-owned viewport reuses row identifiers and updates measurements
  directly when the row sequence is unchanged or changes only at the end.
- External Markdown links open only credential-free HTTPS; other schemes stay
  in-app.
- Non-link local Markdown images open as read-only image documents (file-backed
  raster or SVG) in the editor area. Relative image URLs resolve from the
  session workspace root; absolute paths and `file:` URLs stay direct, and
  `http(s)` images remain blocked by the Source CSP. Link-wrapped images keep
  the credential-free HTTPS external-link behavior. Image loading uses GPUI's
  asynchronous asset loader (no GPUI-thread file read), and a missing or
  undecodable file ends in an explicit error state.
- Running/tool status must use the shared transcript semantics, not local
  guesses.
- Disclosure, code controls, keyboard navigation, selection, and scroll intent
  belong to their panel. Background updates do not activate or scroll another
  panel. Explicit latest navigation resumes following. Closing a panel records
  its workspace distance-from-bottom. Opening reserves that distance for the
  new session and applies it once its list has measured scrollable content.
  Explicit scroll intent supersedes a pending restore.
  User wheel/scrollbar or End navigation back to the actual live edge resumes
  that panel's following; passive geometry changes cannot resume it. Edge
  detection includes list padding so a one-pixel upward scroll releases follow.

## Terminal and browser chrome

- The terminal tray uses 13px monospace text on 19px rows and 13px UI labels.
  Both the tray and the embedded TUI publish their painted font size, cell
  advance and line height with the grid bounds. Selection, scrolling and IME
  placement use those metrics.
- **Terminal:** `terminal_state.rs` owns an ordered per-workspace tab set;
  `terminal_tray.rs` owns drag/snap/hide geometry; `terminal_input.rs`,
  `terminal_selection.rs`, and `terminal_composition.rs` own key encoding,
  selection/copy, and IME isolation. The emulator/PTY live in
  `vela-terminal`; the engine relays bytes. Do not move escape parsing into
  GPUI.
- **Agent TUI:** `agent_tui.rs` owns the agent panel's session-keyed GUI/TUI
  mode and a dedicated embedded terminal registry. It is independent of the
  tray tab set, runs the runtime CLI with the session/theme contract, and
  reuses the shared grid, selection, clipboard and IME helpers. Persisted
  `Settings::agent_panel_modes` is the source of truth; switching to GUI,
  closing a panel or process exit stops the embedded PTY.
- **Browser:** `browser_downloads.rs` owns bounded persisted download history;
  `BrowserHost` in `vela-browser` owns WKWebView tabs. The native chrome owns
  address/history/loading/title, downloads shelf, and focus routing. No JS
  bridge or page-to-engine command surface exists.

Both surfaces are live-validation-sensitive: passing rendered unit tests does
not establish WKWebView isolation, IME behavior, or terminal/TUI appearance.

## Settings and provider state

Settings is an engine-owned persisted snapshot rendered by native controls.
The preferred path is an explicit apply command plus the engine's success/error.
Provider forms are typed by the catalog and validated before submission. OAuth
leases and credential removal are engine-owned; never infer success from a
local click.

Known persistence debt: the UI currently calls `Settings::save` after updating
recent-session bookmarks and writes `browser-downloads.json` synchronously on
the GPUI thread. These are existing exceptions, not the target architecture. Do
not extend them; move new persistence behind engine commands and blocking work
off the render thread.

Runtime capabilities gate controls that the connected runtime does not
advertise (for example steering, commands, attachments, agents, or TUI).
Unsupported controls must be disabled or absent, not silently fail.

## Input, focus, and accessibility

- Native text fields use the shared `input.rs` path for selections, clipboard,
  undo/redo, platform composition ranges, and UTF-16 accessibility ranges.
- Focus outlines are CSS-compatible and must remain visible outside the
  control border box.
- Interactive controls need roles, labels, expanded/selected/disabled state,
  and Enter/Space activation where applicable. Transcript tables, lists,
  images, code, explorer directories, and toolbar buttons have explicit
  semantics.
- Keyboard routing must not be intercepted by the native composer/address field
  when the guest WebView or terminal owns input.
- Accessibility acceptance is incomplete; live VoiceOver/platform focus remains
  in the parity matrix.

## Cross-boundary flows

| UI action | Engine/adapter path | State returned |
|---|---|---|
| Send/queue prompt | engine command → OpenCode client → SSE → core projection | `Session` update + transcript snapshot |
| Open/reopen session | engine open/promote warm → paged history | `Sessions`/`Session` |
| Edit/save file | `Documents` → engine file command → recovery/watcher | `FileSaved`/conflict/directory update |
| Apply settings | engine apply → normalize + atomic save | `SettingsApplied` |
| Connect provider | typed form → engine OAuth/key lease → client | provider/update events |
| Terminal key | engine → PTY → relay → emulator | `TerminalData` |
| Browser navigate | `BrowserHost` → WKWebView | browser events + native state |

## Tests

```sh
cargo test -p vela-ui
```

Inline tests cover text input, focus, panels, transcript/tool rows, Markdown
tables/links/images, composer/pickers, queue, forms, providers, settings,
terminal encoding/selection/composition, browser URL policy/downloads, and
rendered geometry regressions. These are behavioral/rendered tests, not live
window, VoiceOver, WKWebView, IME, or visual-parity acceptance.

## Neighboring owners

- Domain projection and Markdown boundaries: [core.md](core.md)
- Engine commands/state: [engine.md](engine.md)
- Editor/explorer/details: [editor.md](editor.md)
- Browser/terminal protocol crates: see `crates/vela-browser` and
  `crates/vela-terminal`
- Isolated launch/capture procedure: [development.md](../development.md)
