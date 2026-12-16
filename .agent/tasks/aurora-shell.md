# Aurora shell — a second selectable interface theme

## Goal
A new selectable **interface theme** that reproduces the reference screenshot
(`Screenshot 2026-10-27 at 9.47.56 PM.png`) with Vela's own branding. Selecting it swaps
both the palette and the **shell layout**; the existing Codex shell stays default.

## Reference measurements (1155×775 crop)
- Outer backdrop: horizontal gradient `#240F97` (left) → `#280FA7` (right); slightly
  brighter top corners.
- Floating panel: x 24…1100, y 8…757 → 1076×749, radius ~12, 1px lighter edge.
- Sidebar: x 24…250 (226 wide), bg `#272450`; main surface `#342E60`.
- Search field: y 53…76 (23 tall), bg `#333458`, radius 7, magnifier + `⌘K` hint.
- Nav rows (New thread / Active agents / Pull requests): 23 px tall, 13 px text.
- Section header ("storefront"): 10.5 px medium, muted, with a `+` on the right.
- Session rows: 22 px, 11.5 px text, 4 px circle bullet, hover `#353467`.
- Sidebar footer: "Vela · <runtime>" 11 px, sparkle glyph at right.
- Empty state: centered at 50%/42%, 21 px semibold greeting, 12.5 px muted subtitle.
- Composer: x 361…1002 (641 wide), y 695…726, bg `#22224B`, radius 8, `+` left,
  placeholder "Type / for commands", round submit right.
- Composer footer row y 737…755 on panel colour: left empty (branch pills are excluded),
  right cluster: "Auto-accept edits" pill, model name, "Effort" + value.
- Top-right icon cluster: two 16 px icon buttons at x 1060…1100, y 24…40.

## Required mapping (Vela logic, reference styling)
- Left panel top section = the user's **saved projects**; bottom section = **recent
  sessions** (existing grouping/dropdown logic, new visual style).
- No GitHub branch pills, no "storefront/main" buttons, no command-code branding:
  sidebar footer reads "Vela · OpenCode|DeepSeek".
- Rail is removed: **files** button sits right of the left-panel toggle; **terminal,
  browser, changes** join the top-right cluster next to the right-panel toggle.
- Everything else (session actions, menus, composer menus, model/effort picker) keeps
  its logic, only restyled.

## Acceptance
- Selectable in Settings → Appearance as a distinct theme; switching applies palette and
  shell, and does not leak state into the Codex shell.
- Rendered geometry tests assert the panel inset, sidebar width, composer width/position,
  empty-state centre, and top-right cluster placement within 1 px of the ratios above at
  1155×775.
- A paired capture against the reference settles pixel parity.
