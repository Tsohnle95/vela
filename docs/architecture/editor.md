# Editor, explorer, and workspace review

**Owns:** the native source editor view, tabs/editor groups, file explorer,
workspace file mutations, observed-change review, Git status/diff presentation,
and bounded local language tooling.

**Does not own:** buffer/history truth (`vela-core::document`/`text`), file I/O
and recovery (`vela-engine`), the archived Electron implementation, or a
language server. Current Source uses Monaco workers; native implements bounded
local providers and deliberately does not embed Monaco or an external LSP.

## Ownership split

| Layer | Owner | Truth |
|---|---|---|
| Document buffer, tabs, dirty/conflict state | `vela-core::document::Documents` | text, baseline, requested save, relocation/removal transactions |
| Text editing primitives | `vela-core::text::TextBuffer` | UTF-8 text, UTF-16 platform ranges, grapheme selection, undo/redo |
| Editor view | `vela-ui::editor::CodeEditor` | focus, caret/selection geometry, scroll, folds, completion/menu UI |
| Image documents | `image_view.rs`, `markdown_images.rs` | read-only file-backed image tabs, workspace-relative Markdown image resolution |
| Pane layout | `editor_groups.rs`, `tabs.rs` | which document is active in each group; preview/pinned presentation |
| File tree | `explorer*.rs` | expanded/selected rows, lazy directory loads, create/rename/remove/drop requests |
| Filesystem | `vela-engine::files`, `observation`, `recovery`, `imports`, `detach`, `trash` | confinement, watches, atomic writes, recovery, external changes |
| Changes review | `changes_view.rs`, `engine::changes`, `git.rs` | context-scoped observed changes; read-only Git status/diff |

A document key is activation-scoped: `{ workspace, directory, rel }`, where
`workspace` is a UI context identity rather than a physical root. Two panels
pointing at the same directory get separate activation scopes, so their buffers,
tabs, selection, and undo history are independent. A session view borrows the
documents from its own scope.

## Editor behavior

- One logical line is wrapped and virtualized; only visible lines are painted.
- A render never rescans the document: per-frame analyses (occurrences, matching
  pair, signature help, hover) are cached by buffer revision plus caret/index, and
  syntax/bracket spans are bucketed per line so scrolling is O(visible lines).
- Native input supports Unicode, selection, clipboard, undo/redo, composition
  ranges, and platform UTF-16 accessibility ranges. OS IME sessions remain a
  live-validation gap.
- Multi-cursor, occurrence selection, add-cursor-above/below, line-end cursors,
  selection growth, and simultaneous typing/deletion are supported with
  Monaco-derived tests.
- Crisp pins files on open. Its Files strip includes secondary groups and
  focuses an existing pane when possible. Breadcrumb close collapses a split
  while retaining its open buffers. Tab close uses the document coordinator.
- Preview tabs become pinned on a text edit, including undo back to the
  original text. Selection movement alone does not pin.
- Closing a dirty document requires the close/save coordinator; closing a tab
  does not silently destroy its buffer.
- Saves are automatic. An edit arms an 800 ms quiet-period timer per document
  (`AUTOSAVE_IDLE` in `app.rs`); rapid typing coalesces into one write, and
  active-document, tab/group, panel/session, workspace, and quit transitions
  flush pending edits immediately. `⌘S` remains an explicit save. Writes stay
  ordered compare-and-write transactions; a conflict pauses automatic saves
  and exposes reload/merge/overwrite controls until the user resolves it.
- Editor groups support up to four panes, source-shaped 2-column/2×2 layouts,
  draggable dividers, tab moves, and next-unassigned-tab targeting.
- `emmet.rs` suggestions join the normal completion popup while an eligible HTML
  or CSS/SCSS/Less abbreviation is typed (including `!` in HTML). The Emmet item
  ranks first, acceptance replaces the whole abbreviation with the same
  flattened text/caret as Tab/Enter expansion, and the provider stays out of
  start tags, script bodies, comments, CSS values, selectors and plaintext.
  Tab/Enter expansion still applies when no completion popup is open.

## Image documents

`image_view.rs` owns the read-only image document in the editor area. Image tabs
use the normal `Documents` key/preview/pin/split lifecycle, but hold no text
buffer: `open_document_tab` skips `engine.read_document` for the image
extensions GPUI's loader decodes (`.png`, `.jpg`, `.jpeg`, `.gif`, `.webp`,
`.bmp`, `.ico`, `.tif`, `.tiff`, `.svg`, `.pnm`). The composer thumbnail
classifier shares this list. The viewer loads through GPUI's asynchronous
`ImageAssetLoader` (the same loader as inline Markdown images), fits the image
inside the pane without upscaling, and ends in an explicit loading or error
state. It has no editing, save, undo, or conflict semantics; focus goes to the
viewer instead of a `CodeEditor`. The rename unloaded-tab reload skips image
tabs.

Markdown local image URLs resolve against the session workspace root
(`MarkdownUi.workspace_root`, attached by the transcript row's session), in
addition to absolute paths and `file:` URLs; `http(s)` images remain blocked by
the Source CSP. Clicking a non-link local image opens the same image document;
link-wrapped images retain the credential-free HTTPS external-link policy.
Data-URI enlargement, tool-file thumbnails and image diffs are not in this
slice. SVG opens as an image by default, so editing its source is not available
from this path.

## Language tooling modules

| Concern | Modules |
|---|---|
| Syntax/grammar/folding | `syntax.rs` (tokens + shared token palette; the editor resolves its language like Source's `languageForPath` and buckets spans per line), `brackets.rs`, `inline_code.rs` |
| Diagnostics | `diagnostics.rs`, `semantic.rs`, `object_types.rs`, `member_access.rs`, duplicate validators (`calls`, `class_members`, `destructuring`, `enums`, `export_duplicates`, `import_duplicates`, `interfaces`, `object_keys`, `switch_cases`, `type_*`) |
| Completion/editing aids | `completion.rs`, `emmet.rs`, `auto_import.rs`, `code_actions.rs` |
| Navigation/understanding | `hover.rs`, `signature.rs`, `symbols.rs`, `rename.rs`, `highlights.rs` |
| Formatting | `formatting.rs` |
| Find/replace | `vela-core::search`, editor find UI |
| Validation | `vela-engine::validation` (W3C HTML/CSS), `preview` Sass diagnostics |

These are bounded, local implementations. Do not describe them as Monaco or a
full language server. Source's Monaco worker set remains the reference; the
parity matrix records unsupported diagnostics/completion/folding cases.

## Explorer and file mutations

- The explorer renders a lazy, virtualized tree with source-derived glyphs,
  selection/status dots, and per-workspace expanded/scroll state.
- Reads use session-relative paths and the engine's confined resolver.
- Rename, remove, and detach initiate a document-prefix reservation in
  `Documents` before the engine mutation, then reconcile open tabs/documents on
  the result. Import sends its bounded engine command directly without a
  document reservation. Drag-to-folder uses the rename path.
- Removal uses OS Trash or a recoverable transaction; never permanent deletion
  as a fallback.
- External single-file tabs use absolute-path `read_standalone`/`write_standalone`
  and deliberately bypass workspace confinement and recovery; do not describe
  them as workspace-confined saves.
- External drops are captured with their originating workspace; asynchronous
  results cannot retarget another workspace.
- Dirty descendants block or coordinate folder rename/removal; Save All and
  relocation states are explicit.

## Changes and Git

Changes opens on the full review. Selecting a file isolates its diff, expands
it and scrolls to the start. All files returns to the overview. Crisp uses
a horizontal tab row with a Files tree for long or ambiguous paths. Above
32 files the virtual tree handles navigation and only the selected tab stays
mounted. In a narrow panel the tree replaces the diff until selection.

The workspace prepares up to four sections in the background before the
panel opens. Reopening resets navigation and wrap while retaining text and
pending jobs. Git refresh keeps matching rows visible during revalidation
and invalidates them on a new baseline. The virtual list requests remaining
diffs during prepaint. Only requested lines need syntax spans, and full-file
width measurement runs only for unwrapped sections.

For Git workspaces the review compares the saved working tree with the last
commit, including staged and unstaged edits, deletions and nonignored new
files. An unborn repository starts from an empty tree. Renames are presented
as deletion and addition. The review does not stage, commit or discard edits.
Plain folders use the first opened contents or the pre-write snapshot when
available. Subsequent saves keep that baseline while the workspace is attached.
A watcher event with no earlier snapshot cannot reconstruct the old text.

Crisp split dividers start below each 40px breadcrumb. The full resize target
and keyboard splitter remain available.

## Invariants

- UI renders from `Documents`; async reads/writes carry request/document
  identity and stale responses are rejected.
- No filesystem I/O on the GPUI thread.
- Image tabs have no text buffer: never pass them through the UTF-8 document
  reader, autosave, validation, or reload loops; image loads stay on GPUI's
  asynchronous asset loader.
- Clean external changes may reload; dirty external changes must preserve local
  text and expose conflict controls.
- Rename/removal/workspace close must not resurrect stale paths through
  in-flight I/O.
- Same-root panels keep separate activation scopes, buffers, tabs, selection,
  and undo history.
- Syntax/language behavior must remain deterministic and bounded; no unbounded
  file scans or worker-thread leaks.

## Tests

```sh
cargo test -p vela-ui editor
cargo test -p vela-ui explorer
cargo test -p vela-ui changes
cargo test -p vela-ui image
cargo test -p vela-core document
cargo test -p vela-engine files
cargo test -p vela-engine observation
cargo test -p vela-engine recovery
```

Inline editor tests cover navigation, selection, multi-cursor, folding,
formatting, completion, diagnostics, quick fixes, Emmet, symbols, rename,
brackets, and rendered viewport regressions. Explorer tests cover lazy rows,
selection, create/rename/remove/import/detach, collisions, dirty descendants,
and async workspace ownership. Engine tests cover confinement, observation
generation, rename/remove transactions, recovery, and conflict behavior.

## Neighboring owners

- Documents/text/search primitives: [core.md](core.md)
- File/observation/recovery engine: [engine.md](engine.md)
- Shell/panel/focus integration: [ui.md](ui.md)
- Reference behavior: `archive/vela-electron/src/renderer/src/` (read-only)
- Feature status and remaining Monaco gaps:
  [feature parity matrix](../migration/feature-parity-matrix.md)
