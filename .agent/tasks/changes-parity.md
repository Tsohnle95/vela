# Changes screen parity contract

Source: archived Electron `ChangesView.tsx` + `_changes.scss` + `changes-view-model.ts`
+ `default-options.ts` (read-only reference). Acceptance: side-by-side indistinguishable.

## Structure
toolbar (39px) | body: tree 220px + diffs column (all sections, sticky headers)

## Toolbar
- flex, gap 6px, padding 7px 10px, border-bottom 1px, height 39
- title "Changes" 13px/600 text
- count pill: min-width 20, padding 1px 7px, radius 999, bg-active, accent-hover, 10px/700
- actions: height 24, padding 0 8, radius 8, transparent, 11px, gap 4, icon 16
  hover bg-hover + text; .on accent; .danger:hover red; close 32px wide
- order: Collapse all/Expand all, Wrap (aria-pressed), Clear all, Close

## Tree
- flex 0 0 220px, overflow-y auto, padding 6px 4px 10px, border-right 1px
- rows: height 24, gap 6, padding 0 6, radius 8, font 12.5
  inline padding-left = 8 + depth*12
  hover bg-hover; active bg-active + accent-hover; directory text-dim
- chevron 16 faint, rotate 90 when open, 120ms; file glyph 14x14; label ellipsis
- no status, no counts in tree

## Sections
- border-bottom 1px; header sticky top 0, flex gap 8, padding 6px 10px,
  height 35, bg editor-surface, border-bottom 1px
- toggle: flex gap 6, flex 1, min-width 0, 12.5px, left aligned
- path: directory text-faint, name text (hover accent + underline), ellipsis
- status: 10px, text-transform uppercase, letter-spacing .04em, text-faint
- stats: 11px mono, gap 6, additions green base, deletions red base
- clear: 22x22, radius 8, faint, icon 16
- body: pending = 180px blank; unavailable = padding 14px 12px, 12px/1.5 faint,
  text "Pre-change content wasn't observed for this file, so a diff isn't available."

## Diff
- mono 12px, line-height 24, tab-size 2
- gutters: number cell min 3ch, right aligned, padding-left 2ch, padding-right 1ch,
  no divider; added/removed 2px bar at the left of the number column
- additions #0dbe4e, deletions #ff2e3f (dark #5ecc71/#ff6762)
- added rows ~#ecfaf1, removed ~#ffeef0 (dark #1e2620/#2a1e1e); context number ~#626262
- syntax tokens: comment faint, string green, keyword/type accent, constant yellow,
  property/variable text, operator/punctuation dim
- NO hunk headers, NO collapsed context, whole file; NO word-level emphasis
- wrap ON by default (pre-wrap, break-word); off = per-file horizontal scroll
- EOF marker "\ No newline at end of file", opacity .6
- selection uses accent at .2 alpha; accent number foreground

## Empty states
- session: "No changes yet. Files the agent edits appear here."
- no workspace: "Open a workspace to review changes."
- toolbar shows count 0; Expand/Wrap/Clear hidden

## Behaviour
- tree click: select + expand section + scrollIntoView (does not open editor)
- header toggle expand/collapse; filename click: open preview + close the view
- actions: expand-all label flips to Expand all only when every section collapsed
- wrap toggles all instantly; clear-all and per-file clear remove from the observed map only
- no staging/revert/commit/branch/refresh/context menu/drag
- no Escape-to-close, no arrow-key tree nav; native button focus only
- open/close via rail; close resets wrap/expand/selection/scroll

## Fonts
UI: system SF stack, 13px. Mono: SFMono-Regular, Menlo, Monaco, Consolas.
**Never switch font family mid-line** (current bug: Menlo vs SF Mono on selected/emphasised runs).

## Colours (Daybreak)
text #0d0d0d, dim #5d5d5d, faint #8f8f8f, border rgba(0,0,0,.10), editor #fff,
accent #3a83f7, accent-hover #5a97f8, bg-hover rgba(13,13,13,.07),
bg-active rgba(13,13,13,.16), green #3a843f, red #d92d20.
