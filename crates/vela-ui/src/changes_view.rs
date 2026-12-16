//! Context-owned review. Inventory and visible text diffs run off the UI thread.
use crate::{
    preformatted::PreformattedText,
    theme::{self, Theme},
    typography::TrackedText,
};
use gpui::{prelude::*, *};
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeSet, HashMap},
    ops::Range,
    rc::Rc,
    sync::Arc,
};
use vela_engine::{
    changes::{LineDiff, LineKind, Review, tree_rows},
    observation::{Baseline, ObservedFile},
    git::{ChangeKind, ReviewIndex},
};

pub(crate) enum Event {
    Changed,
    Close,
    Open(String),
}

// Reference metrics from `_changes.scss` / `default-options.ts`. These are the
// acceptance contract; tests assert the rendered geometry against them.
pub(crate) const TOOLBAR_HEIGHT: f32 = 39.;
pub(crate) const TOOLBAR_PAD_X: f32 = 10.;
pub(crate) const TOOLBAR_PAD_Y: f32 = 7.;
pub(crate) const TOOLBAR_GAP: f32 = 6.;
pub(crate) const TITLE_SIZE: f32 = 13.;
pub(crate) const COUNT_MIN_WIDTH: f32 = 20.;
pub(crate) const COUNT_PAD_X: f32 = 7.;
pub(crate) const COUNT_PAD_Y: f32 = 1.;
pub(crate) const COUNT_SIZE: f32 = 10.;
pub(crate) const ACTION_HEIGHT: f32 = 24.;
pub(crate) const ACTION_PAD_X: f32 = 8.;
pub(crate) const ACTION_RADIUS: f32 = 8.;
pub(crate) const ACTION_SIZE: f32 = 11.;
pub(crate) const ACTION_GAP: f32 = 4.;
pub(crate) const ACTION_ICON: f32 = 16.;
pub(crate) const ACTION_CLOSE_WIDTH: f32 = 32.;
pub(crate) const TREE_WIDTH: f32 = 220.;
pub(crate) const TREE_PAD_TOP: f32 = 6.;
pub(crate) const TREE_PAD_X: f32 = 4.;
pub(crate) const TREE_PAD_BOTTOM: f32 = 10.;
pub(crate) const TREE_ROW_HEIGHT: f32 = 24.;
pub(crate) const TREE_ROW_GAP: f32 = 6.;
pub(crate) const TREE_ROW_PAD_X: f32 = 6.;
pub(crate) const TREE_ROW_RADIUS: f32 = 8.;
pub(crate) const TREE_ROW_SIZE: f32 = 12.5;
pub(crate) const TREE_INDENT_START: f32 = 8.;
pub(crate) const TREE_INDENT_STEP: f32 = 12.;
pub(crate) const TREE_GLYPH: f32 = 14.;
pub(crate) const TREE_CHEVRON: f32 = 16.;
pub(crate) const HEADER_HEIGHT: f32 = 35.;
pub(crate) const HEADER_PAD_X: f32 = 10.;
pub(crate) const HEADER_GAP: f32 = 8.;
pub(crate) const HEADER_TOGGLE_GAP: f32 = 6.;
pub(crate) const HEADER_GLYPH: f32 = 15.;
pub(crate) const HEADER_SIZE: f32 = 12.5;
pub(crate) const STATUS_SIZE: f32 = 10.;
pub(crate) const STATUS_TRACKING: f32 = 0.04; // em
pub(crate) const STATS_SIZE: f32 = 11.;
pub(crate) const STATS_GAP: f32 = 6.;
pub(crate) const CLEAR_SIZE: f32 = 22.;
pub(crate) const PENDING_HEIGHT: f32 = 180.;
pub(crate) const UNAVAILABLE_PAD_X: f32 = 12.;
pub(crate) const UNAVAILABLE_PAD_Y: f32 = 14.;
pub(crate) const UNAVAILABLE_SIZE: f32 = 12.;
pub(crate) const UNAVAILABLE_LINE_HEIGHT: f32 = 1.5; // multiple of the font size
pub(crate) const DIFF_FONT_SIZE: f32 = 12.;
pub(crate) const DIFF_LINE_HEIGHT: f32 = 24.;
pub(crate) const DIFF_TAB_SIZE: usize = 2;
pub(crate) const DIFF_BAR_WIDTH: f32 = 2.;
pub(crate) const DIFF_GUTTER_CH: f32 = 3.; // content width
pub(crate) const DIFF_GUTTER_PAD_LEFT_CH: f32 = 2.;
pub(crate) const DIFF_GUTTER_PAD_RIGHT_CH: f32 = 1.;
pub(crate) const DIFF_CONTENT_PAD_CH: f32 = 1.;
/// Pierre generates its patch with four context lines per hunk and renders a
/// band for every unchanged region longer than the collapse threshold.
pub(crate) const DIFF_CONTEXT: usize = 4;
pub(crate) const DIFF_COLLAPSED_THRESHOLD: usize = 1;
pub(crate) const DIFF_EXPANSION: usize = 20;
pub(crate) const BAND_HEIGHT: f32 = 24.;
pub(crate) const BAND_CHEVRON_COLUMN: f32 = 32.;
pub(crate) const BAND_FONT_SIZE: f32 = 12.;
/// The reference reserves the browser scrollbar's width at the diff column's
/// right edge; GPUI scrollbars overlay instead, so reserve the strip directly.
pub(crate) const SCROLLBAR_GUTTER: f32 = 8.;

pub(crate) const EMPTY_NO_WORKSPACE: &str = "Open a workspace to review changes.";
pub(crate) const EMPTY_NO_CHANGES: &str = "No changes yet. Files the agent edits appear here.";
pub(crate) const UNAVAILABLE_TEXT: &str =
    "Pre-change content wasn't observed for this file, so a diff isn't available.";
pub(crate) const EOF_MARKER: &str = "\\ No newline at end of file";

/// `--bg-hover: rgba(13,13,13,.07)` laid over the surface underneath.
const BG_HOVER_WEIGHT: f32 = 0.07;

fn bg_hover(theme: &Theme) -> Rgba {
    theme.text.opacity(BG_HOVER_WEIGHT)
}

fn bg_active(theme: &Theme) -> Rgba {
    theme.text.opacity(0.16)
}

/// `color-mix(in srgb, accent 84%, white)` — the reference `--accent-hover`.
fn accent_hover(theme: &Theme) -> Rgba {
    mix(theme.accent, theme::color("#ffffff"), 0.84)
}

fn mix(over: Rgba, under: Rgba, weight: f32) -> Rgba {
    Rgba {
        r: over.r * weight + under.r * (1. - weight),
        g: over.g * weight + under.g * (1. - weight),
        b: over.b * weight + under.b * (1. - weight),
        a: over.a * weight + under.a * (1. - weight),
    }
}

fn srgb_to_linear(channel: f32) -> f32 {
    if channel <= 0.04045 {
        channel / 12.92
    } else {
        ((channel + 0.055) / 1.055).powf(2.4)
    }
}

fn linear_to_srgb(channel: f32) -> f32 {
    if channel <= 0.003_130_8 {
        12.92 * channel
    } else {
        1.055 * channel.powf(1. / 2.4) - 0.055
    }
}

/// The reference `_changes.scss` bridges Pierre's diff tints onto Vela's own
/// palette, and Pierre mixes them in `lab`; OKLab reproduces the captured tints
/// (`#eff5ef` added, `#fff0ec` removed) exactly.
fn oklab_mix(over: Rgba, under: Rgba, weight: f32) -> Rgba {
    let lab = |color: Rgba| {
        let (r, g, b) = (
            srgb_to_linear(color.r),
            srgb_to_linear(color.g),
            srgb_to_linear(color.b),
        );
        let l = 0.412_221_47 * r + 0.536_332_55 * g + 0.051_445_99 * b;
        let m = 0.211_903_5 * r + 0.680_699_5 * g + 0.107_396_96 * b;
        let s = 0.088_302_46 * r + 0.281_718_84 * g + 0.629_978_7 * b;
        let (l, m, s) = (l.cbrt(), m.cbrt(), s.cbrt());
        [
            0.210_454_26 * l + 0.793_617_8 * m - 0.004_072_047 * s,
            1.977_998_5 * l - 2.428_592_2 * m + 0.450_593_7 * s,
            0.025_904_037 * l + 0.782_771_77 * m - 0.808_675_77 * s,
        ]
    };
    let mix = lab(over);
    let base = lab(under);
    let [l, a, b] = [
        mix[0] * weight + base[0] * (1. - weight),
        mix[1] * weight + base[1] * (1. - weight),
        mix[2] * weight + base[2] * (1. - weight),
    ];
    let l_ = l + 0.396_337_78 * a + 0.215_803_76 * b;
    let m_ = l - 0.105_561_346 * a - 0.063_854_17 * b;
    let s_ = l - 0.089_484_18 * a - 1.291_485_5 * b;
    let (l, m, s) = (l_ * l_ * l_, m_ * m_ * m_, s_ * s_ * s_);
    let r = 4.076_741_7 * l - 3.307_711_6 * m + 0.230_969_94 * s;
    let g = -1.268_438 * l + 2.609_757_4 * m - 0.341_319_38 * s;
    let b = -0.004_196_086_3 * l - 0.703_418_6 * m + 1.707_614_7 * s;
    Rgba {
        r: linear_to_srgb(r).clamp(0., 1.),
        g: linear_to_srgb(g).clamp(0., 1.),
        b: linear_to_srgb(b).clamp(0., 1.),
        a: over.a * weight + under.a * (1. - weight),
    }
}

/// The reference's `--syntax-diff-add`/`--syntax-diff-delete` resolve to the
/// appearance's `good`/`danger` tokens, which `Theme` exposes as green/red.
fn diff_add(theme: &Theme) -> Rgba {
    theme.green
}

fn diff_delete(theme: &Theme) -> Rgba {
    theme.red
}

/// Eight percent of the diff base over the editor surface, mixed in OKLab.
fn row_tint(kind: LineKind, theme: &Theme) -> Rgba {
    match kind {
        LineKind::Added => oklab_mix(diff_add(theme), theme.editor, 0.08),
        LineKind::Removed => oklab_mix(diff_delete(theme), theme.editor, 0.08),
        LineKind::Equal => theme.editor,
    }
}

/// `--diffs-fg-number`: 65% foreground over the diff background, in OKLab.
fn number_color(kind: LineKind, theme: &Theme) -> Rgba {
    match kind {
        LineKind::Added => diff_add(theme),
        LineKind::Removed => diff_delete(theme),
        LineKind::Equal => oklab_mix(theme.text, theme.editor, 0.65),
    }
}

/// `--diffs-bg-separator`: the theme mixes the editor surface with the diff
/// mixer (white) — invisible on the light surface and a raised strip in dark.
fn band_surface(theme: &Theme) -> Rgba {
    if theme.is_crisp() { return theme.text.opacity(0.035); }
    oklab_mix(
        theme::color("#ffffff"),
        theme.editor,
        if theme.dark { 0.15 } else { 0.04 },
    )
}

/// The reference bridges Shiki token slots onto Vela's palette for this
/// surface, so keyword/type are the accent (not Shiki's default hue).
fn token_color(token: crate::syntax::SyntaxToken, theme: &Theme) -> Rgba {
    use crate::syntax::SyntaxToken;
    match token {
        SyntaxToken::Keyword | SyntaxToken::Type | SyntaxToken::Function => theme.accent,
        SyntaxToken::String | SyntaxToken::Tag => theme.green,
        SyntaxToken::Number => theme.yellow,
        SyntaxToken::Comment => theme.faint,
        SyntaxToken::Property | SyntaxToken::Attribute => theme.text,
        SyntaxToken::TagPunctuation => theme.syntax.tag_punctuation,
        SyntaxToken::Added => theme.green,
        SyntaxToken::Removed => theme.red,
        SyntaxToken::Ansi(style) => style.foreground.map(gpui::rgb).unwrap_or(theme.text),
    }
}

fn status_label(file: &ObservedFile) -> &'static str {
    if file.deleted {
        "Deleted"
    } else if matches!(file.baseline, Baseline::Unknown) {
        "Observed"
    } else if matches!(file.baseline, Baseline::Known { existed: false, .. }) {
        "Added"
    } else {
        "Modified"
    }
}

/// Diff lines only lack a trailing newline when they are the final line of a
/// side, matching unified-diff EOF markers.
fn missing_final_newline(text: &str) -> bool {
    !text.is_empty() && !text.ends_with('\n')
}

fn display_text(text: &str) -> &str {
    text.strip_suffix('\n')
        .unwrap_or(text)
        .strip_suffix('\r')
        .unwrap_or(text.strip_suffix('\n').unwrap_or(text))
}

/// Preserve the reference's `tab-size: 2` by expanding tabs before shaping, so
/// every glyph run shares one advance table.
fn expand_tabs(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut column = 0usize;
    for character in text.chars() {
        if character == '\t' {
            let spaces = DIFF_TAB_SIZE - column % DIFF_TAB_SIZE;
            output.extend(std::iter::repeat_n(' ', spaces));
            column += spaces;
        } else {
            output.push(character);
            column += 1;
        }
    }
    output
}

/// Split a full-file diff into the hunks the reference renders: four context
/// lines around each change, merged when the gap is at most twice that. Every
/// remaining unchanged region longer than the collapse threshold becomes a
/// band.
fn diff_bands(data: &LineDiff) -> Vec<Band> {
    let len = data.lines.len();
    let mut hunks: Vec<Range<usize>> = Vec::new();
    let mut index = 0;
    while index < len {
        if data.lines[index].kind == LineKind::Equal {
            index += 1;
            continue;
        }
        let start = index;
        while index < len && data.lines[index].kind != LineKind::Equal {
            index += 1;
        }
        let start = start.saturating_sub(DIFF_CONTEXT);
        let end = (index + DIFF_CONTEXT).min(len);
        if let Some(last) = hunks.last_mut()
            && start <= last.end
        {
            last.end = last.end.max(end);
            continue;
        }
        hunks.push(start..end);
    }
    let Some(first) = hunks.first() else {
        return Vec::new();
    };
    let mut bands = Vec::new();
    if first.start > DIFF_COLLAPSED_THRESHOLD {
        bands.push(Band {
            lines: 0..first.start,
            kind: BandKind::Leading,
        });
    }
    for pair in hunks.windows(2) {
        let start = pair[0].end;
        let end = pair[1].start;
        if end - start > DIFF_COLLAPSED_THRESHOLD {
            bands.push(Band {
                lines: start..end,
                kind: BandKind::Interior,
            });
        }
    }
    let last = hunks.last().expect("at least one hunk").end;
    if len - last > DIFF_COLLAPSED_THRESHOLD {
        bands.push(Band {
            lines: last..len,
            kind: BandKind::Trailing,
        });
    }
    bands
}

fn band_label(hidden: usize) -> String {
    format!(
        "{hidden} unmodified line{}",
        if hidden == 1 { "" } else { "s" }
    )
}

fn line_number(line: &vela_engine::changes::DiffLine) -> Option<usize> {
    line.new.or(line.old)
}

fn diff_line_aria(kind: LineKind, old: Option<usize>, new: Option<usize>, text: &str) -> String {
    let line = new.or(old).map(|line| line.to_string()).unwrap_or_default();
    let prefix = match kind {
        LineKind::Added => "Added line",
        LineKind::Removed => "Removed line",
        LineKind::Equal => "Line",
    };
    let content = if text.chars().count() > 160 {
        format!("{}…", text.chars().take(160).collect::<String>())
    } else {
        text.to_string()
    };
    if content.is_empty() {
        format!("{prefix} {line}")
    } else {
        format!("{prefix} {line}: {content}")
    }
}

fn byte_column(text: &str, char_column: usize) -> usize {
    text.char_indices()
        .nth(char_column)
        .map(|(index, _)| index)
        .unwrap_or(text.len())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BandKind {
    /// Unchanged lines before the first hunk: expands upward, from the hunk.
    Leading,
    /// Unchanged lines between two hunks: expands from both ends.
    Interior,
    /// Unchanged lines after the last hunk: expands downward, from the hunk.
    Trailing,
}

#[derive(Clone, Debug)]
struct Band {
    /// Diff-line indices hidden by this band.
    lines: Range<usize>,
    kind: BandKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Row {
    Header(String),
    Pending(String),
    Unknown(String),
    Band(String, usize),
    Line(String, usize),
}

impl Row {
    fn path(&self) -> &str {
        match self {
            Row::Header(path)
            | Row::Pending(path)
            | Row::Unknown(path)
            | Row::Band(path, _)
            | Row::Line(path, _) => path,
        }
    }
}

struct LineView {
    /// Source line with tabs expanded to the reference tab stops.
    display: SharedString,
    /// Syntax spans, already in display coordinates.
    spans: Vec<crate::syntax::Span>,
}

struct ViewDiff {
    data: Arc<LineDiff>,
    language: Option<&'static str>,
    views: RefCell<HashMap<usize, Rc<LineView>>>,
    /// Collapsed unchanged regions, in file order.
    bands: Vec<Band>,
    /// Widest shaped line at 12px mono; the horizontal extent when wrap is off.
    width: Cell<Option<Pixels>>,
}

impl ViewDiff {
    // GPUI only asks for visible rows and a small overscan. Never tokenize
    // thousands of folded lines to show a single replacement.
    fn line(&self, index: usize) -> Option<Rc<LineView>> {
        let line = self.data.lines.get(index)?;
        Some(self.views.borrow_mut().entry(index).or_insert_with(|| {
            let display = expand_tabs(display_text(&line.text));
            let spans = self.language
                .map(|language| crate::syntax::highlight(language, &display))
                .unwrap_or_default();
            Rc::new(LineView { display: display.into(), spans })
        }).clone())
    }

    // Only unwrapped sections need a horizontal extent. Measure once, away
    // from paint, and publish only if this revision is still mounted.
    fn horizontal_extent(self: &Rc<Self>, cx: &mut Context<ChangesView>) -> Pixels {
        if let Some(width) = self.width.get() {
            return width;
        }
        self.width.set(Some(px(0.)));
        let owner = Rc::downgrade(self);
        let data = self.data.clone();
        let system = cx.text_system().clone();
        let font = theme::source_editor_font();
        let color = Theme::default().text.into();
        let work = cx.background_executor().spawn(async move {
            let system = WindowTextSystem::new(system);
            let mut width = px(0.);
            for line in &data.lines {
                let display = expand_tabs(display_text(&line.text));
                if display.is_empty() { continue; }
                let run = TextRun {
                    len: display.len(),
                    font: font.clone(),
                    color,
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                };
                width = width.max(system.shape_line(display.into(), px(DIFF_FONT_SIZE), &[run], None).width());
            }
            width
        });
        cx.spawn(async move |view, cx| {
            let width = work.await;
            if let Some(diff) = owner.upgrade() {
                diff.width.set(Some(width));
                let _ = view.update(cx, |_, cx| cx.notify());
            }
        }).detach();
        px(0.)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct DiffPoint {
    path: String,
    line: usize,
    /// Byte offset inside the line's display text (newline excluded).
    column: usize,
}

#[derive(Clone, Debug)]
struct OrderedSelection {
    start: DiffPoint,
    end: DiffPoint,
    start_row: usize,
    /// Inclusive final row; a cursor at column zero of a later line folds back
    /// to a full selection of the previous line, matching editor selection.
    end_row: usize,
}

#[derive(Default)]
struct DiffSelection {
    anchor: Option<DiffPoint>,
    cursor: Option<DiffPoint>,
    dragging: bool,
}

type LineGeometry = Rc<RefCell<HashMap<(String, usize), Bounds<Pixels>>>>;

/// Test-only record of what the last painted frame actually used. Mirrors the
/// editor's painted-run probe so colour/font assertions stay rendered facts.
#[cfg(test)]
#[derive(Default)]
struct Painted {
    runs: Vec<(SharedString, Rgba, Option<Rgba>)>,
    rows: Vec<(LineKind, Rgba)>,
    labels: Vec<String>,
    bands: Vec<(String, Rgba)>,
    /// File-glyph assets the tree and section headers painted: asset path,
    /// diameter and ink.
    icons: Vec<(SharedString, f32, Rgba)>,
    /// Band chevron inks, so hover darkening is a painted fact.
    chevrons: Vec<(String, Rgba)>,
    empty: Option<String>,
}

#[cfg(test)]
impl Painted {
    fn clear(&mut self) {
        self.runs.clear();
        self.rows.clear();
        self.labels.clear();
        self.bands.clear();
        self.icons.clear();
        self.chevrons.clear();
        self.empty = None;
    }
}

/// The reference `title` attribute on tree rows: the full relative path.
struct PathTooltip {
    path: SharedString,
}

impl Render for PathTooltip {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::default();
        div()
            .max_w(px(420.))
            .px(px(8.))
            .py(px(4.))
            .rounded(px(6.))
            .bg(theme.text)
            .text_color(theme.editor)
            .text_size(px(11.))
            .child(self.path.clone())
    }
}

#[derive(Clone, Copy)]
struct ActionStyle {
    active: bool,
    danger: bool,
    close: bool,
    pressed: Option<bool>,
}

impl ActionStyle {
    fn plain() -> Self {
        Self {
            active: false,
            danger: false,
            close: false,
            pressed: None,
        }
    }

    fn toggled(active: bool) -> Self {
        Self {
            active,
            danger: false,
            close: false,
            pressed: Some(active),
        }
    }

    fn danger() -> Self {
        Self {
            active: false,
            danger: true,
            close: false,
            pressed: None,
        }
    }

    fn close() -> Self {
        Self {
            active: false,
            danger: false,
            close: true,
            pressed: None,
        }
    }
}

pub(crate) struct ChangesView {
    pub directory: String,
    review: Review,
    git: Option<ReviewIndex>,
    scanning: bool,
    rescan: bool,
    scan_failed: bool,
    tabs: ScrollHandle,
    show_tree: bool,
    width: f32,
    collapsed_dirs: BTreeSet<String>,
    collapsed_sections: BTreeSet<String>,
    selected: Option<String>,
    wrap: bool,
    diffs: HashMap<String, Rc<ViewDiff>>,
    pending: HashMap<String, uuid::Uuid>,
    /// Sections whose cached diff no longer matches the observed content. The
    /// stale rows stay in the list until the replacement lands, so an edit never
    /// collapses the section and throws the scroll anchor to its header.
    stale: BTreeSet<String>,
    /// The band under the pointer; drives the chevron's hover ink.
    hovered_band: Option<(String, usize)>,
    /// The diff row under the pointer; drives the reference hover tint.
    hovered_row: Option<(String, usize)>,
    /// Sections whose baseline can never produce a diff; render unavailable.
    unavailable: BTreeSet<String>,
    /// Per-section revealed band lines (front, back) keyed by band order.
    expanded: HashMap<String, Vec<(usize, usize)>>,
    rows: Vec<Row>,
    list: ListState,
    tree_list: ListState,
    tree_rows: Vec<vela_engine::changes::TreeRow>,
    focuses: HashMap<String, FocusHandle>,
    section_horizontal: HashMap<String, ScrollHandle>,
    selection: DiffSelection,
    ordered_selection: Option<OrderedSelection>,
    line_geometry: LineGeometry,
    char_width: Pixels,
    content_pad: Pixels,
    focus: FocusHandle,
    #[cfg(test)]
    painted: Painted,
}

impl EventEmitter<Event> for ChangesView {}

impl ChangesView {
    pub fn new(directory: String, seed: &[ObservedFile], cx: &mut Context<Self>) -> Self {
        let mut review = Review::default();
        review.receive(seed);
        let mut view = Self {
            directory,
            review,
            git: None,
            scanning: false,
            rescan: false,
            scan_failed: false,
            tabs: ScrollHandle::new(),
            show_tree: false,
            width: 900.,
            collapsed_dirs: BTreeSet::new(),
            collapsed_sections: BTreeSet::new(),
            selected: None,
            wrap: true,
            diffs: HashMap::new(),
            pending: HashMap::new(),
            stale: BTreeSet::new(),
            hovered_band: None,
            hovered_row: None,
            unavailable: BTreeSet::new(),
            expanded: HashMap::new(),
            rows: Vec::new(),
            list: ListState::new(0, ListAlignment::Top, px(600.)),
            tree_list: ListState::new(0, ListAlignment::Top, px(120.)),
            tree_rows: Vec::new(),
            focuses: HashMap::new(),
            section_horizontal: HashMap::new(),
            selection: DiffSelection::default(),
            ordered_selection: None,
            line_geometry: Rc::new(RefCell::new(HashMap::new())),
            char_width: px(7.),
            content_pad: px(7.),
            focus: cx.focus_handle().tab_stop(true),
            #[cfg(test)]
            painted: Painted::default(),
        };
        view.rebuild();
        view
    }

    /// Reopen with fresh presentation state. The workspace owns the text
    /// and in-flight work, which stay valid across a panel toggle.
    pub fn reset_transient(&mut self, cx: &mut Context<Self>) {
        self.show_tree = false;
        self.tabs = ScrollHandle::new();
        self.collapsed_dirs.clear();
        self.collapsed_sections.clear();
        self.selected = None;
        self.wrap = true;
        self.hovered_band = None;
        self.hovered_row = None;
        self.unavailable.clear();
        self.expanded.clear();
        self.section_horizontal.clear();
        self.clear_selection();
        self.line_geometry.borrow_mut().clear();
        self.rebuild();
        self.prime(cx);
        self.list.scroll_to(ListOffset::default());
        self.tree_list.scroll_to(ListOffset::default());
        cx.notify();
    }

    pub fn set_width(&mut self, width: f32) {
        self.width = width;
    }

    /// Prime a bounded first screen even when the panel is closed. Further
    /// sections are requested by the virtual list as they become visible.
    fn prime(&mut self, cx: &mut Context<Self>) {
        let paths = self.rows.iter().filter_map(|row| match row {
            Row::Header(path) if !self.collapsed_sections.contains(path)
                && !self.unavailable.contains(path) => Some(path.clone()),
            _ => None,
        }).take(4).collect::<Vec<_>>();
        for path in paths {
            self.compute(path, cx);
        }
    }

    pub fn warm(&mut self, cx: &mut Context<Self>) {
        self.prime(cx);
        self.refresh_index(cx);
    }

    // Opening the view joins a warm-up already underway. Watcher events
    // and explicit refreshes still request a follow-up scan.
    pub fn ensure_index(&mut self, cx: &mut Context<Self>) {
        if !self.scanning {
            self.refresh_index(cx);
        }
    }

    pub fn refresh_index(&mut self, cx: &mut Context<Self>) {
        if self.scanning {
            self.rescan = true;
            return;
        }
        self.scanning = true;
        let root = std::path::PathBuf::from(&self.directory);
        let job = cx.background_executor().spawn(async move {
            vela_engine::git::review_index(&root)
        });
        cx.spawn(async move |owner, cx| {
            let result = job.await;
            let _ = owner.update(cx, |view, cx| {
                view.scanning = false;
                let rescan = std::mem::take(&mut view.rescan);
                view.scan_failed = result.is_err();
                if let Ok(index) = result {
                    if view.git.is_some() || index.is_some() {
                        // Preserve mounted rows and scroll anchors until fresh text is ready.
                        // A change of revision invalidates the baseline itself.
                        if let (Some(old), Some(new)) = (&view.git, &index)
                            && old.head == new.head
                        {
                            view.diffs.retain(|path, _| new.paths.contains_key(path)
                                && new.paths.get(path) == old.paths.get(path));
                        } else {
                            view.diffs.clear();
                        }
                        view.git = index;
                        view.pending.clear();
                        view.stale = view.diffs.keys().cloned().collect();
                        view.unavailable.clear();
                        view.clear_selection();
                        view.rebuild();
                    }
                    view.prime(cx);
                    cx.emit(Event::Changed);
                }
                if rescan {
                    view.refresh_index(cx);
                }
                cx.notify();
            });
        }).detach();
        cx.notify();
    }

    fn paths(&self) -> Vec<String> {
        match &self.git {
            Some(index) => index.paths.keys().cloned().collect(),
            None => self.review.files().map(|f| f.rel.clone()).collect(),
        }
    }

    fn status(&self, path: &str) -> Option<&'static str> {
        if let Some(index) = &self.git {
            Some(match index.paths.get(path)? {
                ChangeKind::Added => "Added",
                ChangeKind::Modified => "Modified",
                ChangeKind::Deleted => "Deleted",
            })
        } else {
            self.review.get(path).map(status_label)
        }
    }

    fn overview(&mut self, cx: &mut Context<Self>) {
        self.selected = None;
        self.show_tree = false;
        self.collapsed_sections.clear();
        self.clear_selection();
        self.rebuild();
        self.list.scroll_to(ListOffset::default());
        cx.notify();
    }

    pub fn receive(&mut self, changes: &[ObservedFile], cx: &mut Context<Self>) {
        self.review.receive(changes);
        if self.git.is_some() || changes.is_empty() {
            return;
        }
        for change in changes {
            if self.review.get(&change.rel).is_none() {
                // The file left the review (reverted to its baseline or was
                // dismissed), so its cached rows must disappear with it.
                self.diffs.remove(&change.rel);
                self.pending.remove(&change.rel);
                self.unavailable.remove(&change.rel);
                self.section_horizontal.remove(&change.rel);
                self.stale.remove(&change.rel);
            } else {
                // Keep the previous rows mounted until the replacement diff is
                // ready: collapsing the section here would move the list.
                self.unavailable.remove(&change.rel);
                self.pending.remove(&change.rel);
                self.stale.insert(change.rel.clone());
            }
        }
        self.clear_selection();
        self.rebuild();
        self.prime(cx);
        cx.emit(Event::Changed);
        cx.notify();
    }

    pub fn relocate(&mut self, from: &str, to: &str, cx: &mut Context<Self>) {
        self.review.relocate(from, to);
        self.diffs.clear();
        self.pending.clear();
        self.stale.clear();
        self.unavailable.clear();
        self.expanded.clear();
        self.section_horizontal.clear();
        self.clear_selection();
        self.rebuild();
        self.prime(cx);
        cx.emit(Event::Changed);
        cx.notify();
    }

    pub fn hide(&mut self, prefix: String, cx: &mut Context<Self>) {
        self.review.hide(prefix);
        self.rebuild();
        cx.emit(Event::Changed);
        cx.notify();
    }

    pub fn unhide(&mut self, path: &str, cx: &mut Context<Self>) {
        self.review.unhide(path);
        self.rebuild();
        cx.emit(Event::Changed);
        cx.notify();
    }

    pub fn summary(&self) -> Vec<vela_engine::GitEntry> {
        self.paths().into_iter().filter_map(|path| {
            let label = self.status(&path)?;
            Some(vela_engine::GitEntry {
                code: match label { "Added" => "A", "Deleted" => "D", _ => "M" }.into(),
                label: label.into(), staged: false, path,
            })
        }).collect()
    }

    pub fn reveal(&mut self, path: String, cx: &mut Context<Self>) {
        self.show_tree = false;
        self.clear_selection();
        if let Some(index) = self.paths().iter().position(|p| p == &path) {
            self.tabs.scroll_to_item(index);
        }
        self.selected = Some(path.clone());
        self.collapsed_sections.remove(&path);
        self.rebuild();
        self.scroll_to_section(&path);
        self.prime(cx);
        cx.notify();
    }

    fn scroll_to_section(&mut self, path: &str) {
        if let Some(index) = self
            .rows
            .iter()
            .position(|row| matches!(row, Row::Header(candidate) if candidate == path))
        {
            self.list.scroll_to(ListOffset {
                item_ix: index,
                offset_in_item: px(0.),
            });
        }
    }

    fn focus_handle(&mut self, id: &str, cx: &mut Context<Self>) -> FocusHandle {
        self.focuses
            .entry(id.to_owned())
            .or_insert_with(|| cx.focus_handle().tab_stop(true))
            .clone()
    }

    fn band_reveal(kind: BandKind, len: usize, front: usize, back: usize) -> (usize, usize) {
        match kind {
            BandKind::Leading => (0, back.max(front).min(len)),
            BandKind::Trailing => (front.max(back).min(len), 0),
            BandKind::Interior => {
                let front = front.min(len);
                (front, back.min(len - front))
            }
        }
    }

    fn push_diff_rows(
        rows: &mut Vec<Row>,
        path: &str,
        diff: &ViewDiff,
        revealed: &[(usize, usize)],
    ) {
        let mut cursor = 0usize;
        for (band_index, band) in diff.bands.iter().enumerate() {
            for line in cursor..band.lines.start {
                rows.push(Row::Line(path.to_owned(), line));
            }
            let (front, back) = revealed.get(band_index).copied().unwrap_or((0, 0));
            let len = band.lines.len();
            let (front, back) = Self::band_reveal(band.kind, len, front, back);
            for line in band.lines.start..band.lines.start + front {
                rows.push(Row::Line(path.to_owned(), line));
            }
            if len > front + back {
                rows.push(Row::Band(path.to_owned(), band_index));
            }
            for line in band.lines.end - back..band.lines.end {
                rows.push(Row::Line(path.to_owned(), line));
            }
            cursor = band.lines.end;
        }
        for line in cursor..diff.data.lines.len() {
            rows.push(Row::Line(path.to_owned(), line));
        }
    }

    fn rebuild(&mut self) {
        let paths = self.paths();
        if self.selected.as_ref().is_some_and(|path| !paths.contains(path)) {
            self.selected = None;
        }
        let tree = tree_rows(
            paths.iter().map(String::as_str),
            &self.collapsed_dirs,
        );
        let common = tree
            .iter()
            .zip(&self.tree_rows)
            .take_while(|(a, b)| a == b)
            .count();
        if common != tree.len() || common != self.tree_rows.len() {
            self.tree_list
                .splice(common..self.tree_rows.len(), tree.len() - common);
            self.tree_rows = tree;
        }
        self.rebuild_rows(paths);
    }

    // Diff completion changes line rows only. Avoid rebuilding and sorting
    // the entire file tree for every worker that completes.
    fn rebuild_rows(&mut self, paths: Vec<String>) {
        let offset = self.list.logical_scroll_top();
        let anchor = self.rows.get(offset.item_ix).cloned();
        let mut rows = Vec::new();
        for path in paths {
            if self.selected.as_ref().is_some_and(|selected| selected != &path) { continue; }
            rows.push(Row::Header(path.clone()));
            if self.collapsed_sections.contains(&path) {
                continue;
            }
            if self.status(&path) == Some("Observed") || self.unavailable.contains(&path) {
                rows.push(Row::Unknown(path.clone()));
            } else if let Some(diff) = self.diffs.get(&path) {
                Self::push_diff_rows(
                    &mut rows,
                    &path,
                    diff,
                    self.expanded.get(&path).map(Vec::as_slice).unwrap_or(&[]),
                );
            } else {
                rows.push(Row::Pending(path.clone()));
            }
        }
        self.list.splice(0..self.rows.len(), rows.len());
        let position = Self::anchor_position(&rows, anchor.as_ref(), offset.item_ix);
        if let Some(item_ix) = position {
            self.list.scroll_to(ListOffset {
                item_ix,
                offset_in_item: offset.offset_in_item,
            });
        }
        self.rows = rows;
        self.refresh_selection();
    }

    /// Follow the row the user was looking at into the rebuilt list. An update
    /// must never scroll the diff column on its own: the exact row wins, then
    /// the nearest line of the same section, then that section's header, and
    /// finally the old row index so a vanished section cannot move the list.
    fn anchor_position(rows: &[Row], anchor: Option<&Row>, fallback: usize) -> Option<usize> {
        if rows.is_empty() {
            return None;
        }
        let Some(anchor) = anchor else {
            return Some(fallback.min(rows.len() - 1));
        };
        if let Some(index) = rows.iter().position(|row| row == anchor) {
            return Some(index);
        }
        let path = anchor.path();
        let section = rows
            .iter()
            .enumerate()
            .filter(|(_, row)| row.path() == path);
        match anchor {
            Row::Line(_, line) => {
                let mut nearest: Option<(usize, usize)> = None;
                for (index, row) in section {
                    let Row::Line(_, candidate) = row else {
                        continue;
                    };
                    let distance = candidate.abs_diff(*line);
                    if nearest.is_none_or(|(_, best)| distance < best) {
                        nearest = Some((index, distance));
                    }
                }
                nearest.map(|(index, _)| index)
            }
            Row::Band(_, band) => {
                let mut nearest: Option<(usize, usize)> = None;
                for (index, row) in section {
                    let Row::Band(_, candidate) = row else {
                        continue;
                    };
                    let distance = candidate.abs_diff(*band);
                    if nearest.is_none_or(|(_, best)| distance < best) {
                        nearest = Some((index, distance));
                    }
                }
                nearest.map(|(index, _)| index)
            }
            Row::Header(_) | Row::Pending(_) | Row::Unknown(_) => None,
        }
        .or_else(|| {
            rows.iter()
                .position(|row| matches!(row, Row::Header(candidate) if candidate == path))
        })
        .or(Some(fallback.min(rows.len() - 1)))
    }

    /// Register the token synchronously. Disk access and diffing run off-thread.
    fn compute(&mut self, path: String, cx: &mut Context<Self>) {
        if self.status(&path).is_none() || self.pending.contains_key(&path)
            || (self.diffs.contains_key(&path) && !self.stale.contains(&path))
        {
            return;
        }
        let git = self.git.as_ref().and_then(|index| {
            Some((self.directory.clone(), index.head.clone(), *index.paths.get(&path)?))
        });
        let observed = if git.is_none() { self.review.get(&path).cloned() } else { None };
        let rel = path.clone();
        let token = uuid::Uuid::new_v4();
        self.pending.insert(path.clone(), token);
        let language = crate::editor::editor_language(&path);
        let work = cx.background_executor().spawn(async move {
            let (before, after): (Arc<str>, Arc<str>) = if let Some((root, head, kind)) = git {
                let (old, new) = vela_engine::git::review_text(
                    std::path::Path::new(&root), head.as_deref(), &rel, kind,
                )?;
                (old.into(), new.into())
            } else {
                let file = observed?;
                let Baseline::Known { content, .. } = file.baseline else { return None; };
                (content, if file.deleted { Arc::from("") } else { file.content? })
            };
            let data = vela_engine::changes::line_diff(&before, &after);
            let bands = diff_bands(&data);
            Some((data, bands))
        });
        cx.spawn(async move |owner, cx| {
            let diff = work.await;
            let _ = owner.update(cx, |view, cx| {
                if view.pending.get(&path) != Some(&token) {
                    return;
                }
                view.pending.remove(&path);
                view.stale.remove(&path);
                let Some((data, bands)) = diff else {
                    view.mark_unavailable(path, cx);
                    return;
                };
                view.diffs.insert(path, Rc::new(ViewDiff {
                    data: Arc::new(data),
                    bands,
                    language,
                    views: RefCell::default(),
                    width: Cell::new(None),
                }));
                view.rebuild_rows(view.paths());
                cx.notify();
            });
        })
        .detach();
    }

    fn mark_unavailable(&mut self, path: String, cx: &mut Context<Self>) {
        self.stale.remove(&path);
        self.diffs.remove(&path);
        if !self.unavailable.insert(path) {
            return;
        }
        self.rebuild_rows(self.paths());
        cx.notify();
    }

    fn toggle_section(&mut self, path: String, cx: &mut Context<Self>) {
        if path.is_empty() {
            return;
        }
        if !self.collapsed_sections.remove(&path) {
            self.collapsed_sections.insert(path);
        }
        self.rebuild();
        cx.notify();
    }

    fn set_wrap(&mut self, wrap: bool, cx: &mut Context<Self>) {
        if self.wrap == wrap {
            return;
        }
        self.wrap = wrap;
        for handle in self.section_horizontal.values() {
            handle.set_offset(point(px(0.), px(0.)));
        }
        // Wrapping changes row heights, not the anchor: keep the current row.
        let offset = self.list.logical_scroll_top();
        self.list.splice(0..self.rows.len(), self.rows.len());
        self.list.scroll_to(offset);
        cx.notify();
    }

    fn hidden_lines(&self, path: &str, band_index: usize) -> usize {
        let Some(diff) = self.diffs.get(path) else {
            return 0;
        };
        let Some(band) = diff.bands.get(band_index) else {
            return 0;
        };
        let len = band.lines.len();
        let (front, back) = self
            .expanded
            .get(path)
            .and_then(|revealed| revealed.get(band_index))
            .copied()
            .unwrap_or((0, 0));
        let (front, back) = Self::band_reveal(band.kind, len, front, back);
        len - front - back
    }

    fn expand_band(&mut self, path: String, band_index: usize, cx: &mut Context<Self>) {
        let Some(diff) = self.diffs.get(&path).cloned() else {
            return;
        };
        let Some(band) = diff.bands.get(band_index) else {
            return;
        };
        let len = band.lines.len();
        let entry = self
            .expanded
            .entry(path)
            .or_insert_with(|| vec![(0, 0); diff.bands.len()]);
        if entry.len() < diff.bands.len() {
            entry.resize(diff.bands.len(), (0, 0));
        }
        let (front, back) = entry[band_index];
        let (front, back) = match band.kind {
            BandKind::Leading => {
                let revealed = back.max(front);
                (
                    0,
                    (revealed + DIFF_EXPANSION.min(len.saturating_sub(revealed))).min(len),
                )
            }
            BandKind::Trailing => {
                let revealed = front.max(back);
                (
                    (revealed + DIFF_EXPANSION.min(len.saturating_sub(revealed))).min(len),
                    0,
                )
            }
            BandKind::Interior => {
                let front = (front + DIFF_EXPANSION).min(len);
                let back = (back + DIFF_EXPANSION).min(len - front);
                (front, back)
            }
        };
        entry[band_index] = (front, back);
        self.rebuild();
        cx.notify();
    }

    fn dismiss(&mut self, path: &str, cx: &mut Context<Self>) {
        if let Some(index) = &mut self.git { index.paths.remove(path); }
        self.review.dismiss(path);
        self.diffs.remove(path);
        self.pending.remove(path);
        self.stale.remove(path);
        self.unavailable.remove(path);
        self.expanded.remove(path);
        self.section_horizontal.remove(path);
        self.collapsed_sections.remove(path);
        if self.selected.as_deref() == Some(path) {
            self.selected = None;
        }
        self.clear_selection();
        self.rebuild();
        self.prime(cx);
        cx.emit(Event::Changed);
        cx.notify();
    }

    fn scroll(&mut self, path: &str) -> ScrollHandle {
        self.section_horizontal
            .entry(path.to_owned())
            .or_default()
            .clone()
    }

    fn action_button(
        &mut self,
        id: String,
        label: String,
        style: ActionStyle,
        action: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = Theme::default();
        let ActionStyle {
            active,
            danger,
            close: close_icon,
            pressed,
        } = style;
        let refresh = id == "change-refresh";
        let browse = id == "change-browse";
        let focus = self.focus_handle(&id, cx);
        #[cfg(test)]
        self.painted.labels.push(label.clone());
        let action = Arc::new(action);
        let key_action = action.clone();
        let click_focus = focus.clone();
        let selector = id.clone();
        let aria = label.clone();
        let mut button = div()
            .id(SharedString::from(id))
            .debug_selector(move || selector.clone())
            .role(accesskit::Role::Button)
            .aria_label(aria)
            .aria_selected(active)
            .when_some(pressed, |button, pressed| {
                button.aria_toggled(if pressed {
                    accesskit::Toggled::True
                } else {
                    accesskit::Toggled::False
                })
            })
            .track_focus(&focus)
            .h(px(ACTION_HEIGHT))
            .rounded(px(ACTION_RADIUS))
            .flex()
            .items_center()
            .justify_center()
            .gap(px(ACTION_GAP))
            .flex_shrink_0()
            .text_size(px(ACTION_SIZE))
            .cursor_pointer()
            .text_color(if active { theme.accent } else { theme.dim })
            .hover(move |style| {
                style
                    .bg(bg_hover(&theme))
                    .text_color(if danger {
                        theme.red
                    } else if active {
                        theme.accent
                    } else {
                        theme.text
                    })
            })
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |view, _, window, cx| {
                    window.focus(&click_focus, cx);
                    action(view, window, cx);
                    cx.stop_propagation();
                }),
            )
            .on_key_down(cx.listener(move |view, event: &KeyDownEvent, window, cx| {
                if ["enter", "space"].contains(&event.keystroke.key.as_str()) {
                    key_action(view, window, cx);
                    cx.stop_propagation();
                }
            }));
        if theme.is_crisp() {
            button = button.h(px(27.)).text_size(px(12.5))
                .when(active, |b| b.bg(theme.selected).text_color(theme.text));
        }
        button = if browse {
            button.w(px(28.)).child(crate::icons::inherited_glyph("panel-left", 15.))
        } else if refresh {
            button.w(px(28.)).child(crate::icons::inherited_glyph("refresh", 15.))
        } else if close_icon {
            button.w(px(ACTION_CLOSE_WIDTH))
        } else {
            button.px(px(ACTION_PAD_X)).child(label)
        };
        if close_icon {
            button = button.child(crate::icons::inherited_glyph("close", ACTION_ICON));
        }
        button.into_any_element()
    }

    fn crisp_toolbar(&mut self, count: usize, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::default();
        let source = if self.scan_failed {
            "Refresh failed"
        } else if self.scanning {
            "Checking…"
        } else if let Some(index) = &self.git {
            if index.head.is_some() { "Since last commit" } else { "No commits yet" }
        } else {
            "This workspace session"
        };
        let mut bar = div().id("changes-toolbar").debug_selector(|| "changes-toolbar".into())
            .role(accesskit::Role::Toolbar).aria_label("Changes")
            .h(px(42.)).flex_shrink_0().px(px(10.)).flex().items_center().gap(px(4.))
            .child(div().pl(px(4.)).text_size(px(14.)).font_weight(FontWeight::MEDIUM).child("Changes"))
            .child(div().px(px(5.)).text_size(px(12.)).text_color(theme.dim).child(count.to_string()))
            .when(self.width >= 500. || self.scan_failed, |bar| bar.child(
                div().min_w_0().truncate().text_size(px(12.)).text_color(if self.scan_failed { theme.yellow } else { theme.faint }).child(source)
            ))
            .child(div().flex_1());
        if count > 0 {
            if count > 1 && self.width >= 590. && self.selected.is_none() {
                let folded = self.collapsed_sections.len() >= count && self.paths().iter().all(|p| self.collapsed_sections.contains(p));
                bar = bar.child(self.action_button("change-collapse-all".into(),
                    if folded { "Expand all" } else { "Collapse all" }.into(), ActionStyle::plain(),
                    move |view, _, cx| {
                        view.collapsed_sections = if folded { BTreeSet::new() } else { view.paths().into_iter().collect() };
                        view.rebuild();
                        cx.notify();
                    }, cx));
            }
            bar = bar.child(self.action_button("change-wrap".into(), "Wrap".into(),
                ActionStyle::toggled(self.wrap), |view, _, cx| view.set_wrap(!view.wrap, cx), cx));
        }
        bar.child(self.action_button("change-refresh".into(), "Refresh changes".into(),
                ActionStyle::plain(), |view, _, cx| view.refresh_index(cx), cx))
            .child(self.action_button("change-close".into(), "Close changes view".into(),
                ActionStyle::close(), |_, _, cx| cx.emit(Event::Close), cx))
            .into_any_element()
    }

    fn crisp_tabs(&mut self, paths: &[String], cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::default();
        let mut bar = div().id("change-tabs").role(accesskit::Role::TabList)
            .aria_label("Changed files").h(px(38.)).w_full().min_w_0().flex_shrink_0()
            .flex().items_center().gap(px(4.)).px(px(10.));
        let all = self.selected.is_none() && !self.show_tree;
        bar = bar.child(self.action_button("change-all".into(), "All files".into(),
            ActionStyle::toggled(all), |view, _, cx| view.overview(cx), cx));
        let mut strip = div().id("changed-file-tabs").flex_1().min_w_0().flex()
            .items_center().gap(px(3.)).overflow_x_scroll().track_scroll(&self.tabs);
        // Large inventories keep a virtualized tree instead of mounting thousands of tabs.
        let tab_width = ((self.width - 121.) / paths.len().max(1) as f32).clamp(82., 190.);
        for path in paths {
            if paths.len() > 32 && Some(path) != self.selected.as_ref() { continue; }
            let selected = Some(path) == self.selected.as_ref() && !self.show_tree;
            let name = path.rsplit('/').next().unwrap_or(path);
            let selector = format!("change-tab-{path}");
            let focus = self.focus_handle(&selector, cx);
            let click = path.clone();
            let tooltip: SharedString = path.clone().into();
            let key = path.clone();
            strip = strip.child(div().id(SharedString::from(selector.clone()))
                .debug_selector(move || selector.clone()).role(accesskit::Role::Tab)
                .aria_label(path.clone()).aria_selected(selected).track_focus(&focus)
                .flex_shrink_0().h(px(28.)).max_w(px(tab_width)).px(px(if tab_width < 100. { 5. } else { 9. })).rounded(px(8.))
                .flex().items_center().gap(px(6.)).text_size(px(13.)).cursor_pointer()
                .text_color(if selected { theme.text } else { theme.dim })
                .when(selected, |tab| tab.bg(theme.selected))
                .hover(|s| s.bg(theme.selected).text_color(theme.text))
                .on_click(cx.listener(move |view, _, window, cx| {
                    window.focus(&focus, cx);
                    view.reveal(click.clone(), cx);
                }))
                .on_key_down(cx.listener(move |view, event: &KeyDownEvent, _, cx| {
                    if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                        view.reveal(key.clone(), cx);
                        cx.stop_propagation();
                    }
                }))
                .tooltip(move |_, cx| { let path = tooltip.clone(); cx.new(|_| PathTooltip { path }).into() })
                .when(tab_width >= 110., |tab| tab.child(crate::tree_icons::tab_glyph(name)))
                .child(div().min_w_0().truncate().child(name.to_owned())));
        }
        bar.child(strip)
            .when(paths.len() > 1, |bar| bar.child(self.action_button("change-browse".into(),
                "Browse changed files".into(), ActionStyle::toggled(self.show_tree), |view, _, cx| {
                    view.show_tree = !view.show_tree;
                    cx.notify();
                }, cx)))
            .into_any_element()
    }

    fn render_toolbar(
        &mut self,
        count: usize,
        all_collapsed: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = Theme::default();
        let mut toolbar = div()
            .id("changes-toolbar")
            .debug_selector(|| "changes-toolbar".into())
            .role(accesskit::Role::Toolbar)
            .aria_label("Changes")
            .h(px(TOOLBAR_HEIGHT))
            .flex()
            .items_center()
            .gap(px(TOOLBAR_GAP))
            .px(px(TOOLBAR_PAD_X))
            .py(px(TOOLBAR_PAD_Y))
            .border_b_1()
            .border_color(theme.border)
            .child(
                div()
                    .id("changes-title")
                    .debug_selector(|| "changes-title".into())
                    .text_size(px(TITLE_SIZE))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.text)
                    .child("Changes"),
            )
            .child(
                div()
                    .id("changes-count")
                    .debug_selector(|| "changes-count".into())
                    .min_w(px(COUNT_MIN_WIDTH))
                    .px(px(COUNT_PAD_X))
                    .py(px(COUNT_PAD_Y))
                    .rounded(px(999.))
                    .bg(bg_active(&theme))
                    .text_color(accent_hover(&theme))
                    .text_size(px(COUNT_SIZE))
                    .line_height(px(COUNT_SIZE * 1.2))
                    .font_weight(FontWeight::BOLD)
                    .text_center()
                    .child(count.to_string()),
            )
            .child(div().flex_1());
        if self.selected.is_some() {
            toolbar = toolbar.child(self.action_button("change-all".into(), "All files".into(),
                ActionStyle::plain(), |view, _, cx| view.overview(cx), cx));
        }
        if count > 0 {
            toolbar = toolbar
                .child(self.action_button(
                    "change-collapse-all".into(),
                    if all_collapsed {
                        "Expand all".into()
                    } else {
                        "Collapse all".into()
                    },
                    ActionStyle::plain(),
                    move |view, _, cx| {
                        view.collapsed_sections = if all_collapsed {
                            BTreeSet::new()
                        } else {
                            view.paths().into_iter().collect()
                        };
                        view.rebuild();
                        cx.notify();
                    },
                    cx,
                ))
                .child(self.action_button(
                    "change-wrap".into(),
                    "Wrap".into(),
                    ActionStyle::toggled(self.wrap),
                    move |view, _, cx| {
                        let wrap = !view.wrap;
                        view.set_wrap(wrap, cx);
                    },
                    cx,
                ))
                .child(self.action_button(
                    "change-clear-all".into(),
                    "Clear all".into(),
                    ActionStyle::danger(),
                    move |view, _, cx| {
                        if let Some(index) = &mut view.git { index.paths.clear(); }
                        view.review.clear();
                        view.diffs.clear();
                        view.pending.clear();
                        view.unavailable.clear();
                        view.expanded.clear();
                        view.section_horizontal.clear();
                        view.selected = None;
                        view.clear_selection();
                        view.rebuild();
                        cx.emit(Event::Changed);
                        cx.notify();
                    },
                    cx,
                ));
        }
        toolbar
            .child(self.action_button(
                "change-close".into(),
                "Close changes view".into(),
                ActionStyle::close(),
                move |_, _, cx| cx.emit(Event::Close),
                cx,
            ))
            .into_any_element()
    }

    fn render_tree_row(&mut self, index: usize, cx: &mut Context<Self>) -> AnyElement {
        let Some(row) = self.tree_rows.get(index).cloned() else {
            return div().into_any_element();
        };
        let theme = Theme::default();
        let directory = row.directory;
        let open = !self.collapsed_dirs.contains(&row.path);
        let active = !directory && self.selected.as_deref() == Some(&row.path);
        let id = format!("change-tree-{}", row.path);
        let focus = self.focus_handle(&id, cx);
        let selector = id.clone();
        let aria_path = row.path.clone();
        let click_path = row.path.clone();
        let tooltip_path: SharedString = row.path.clone().into();
        let label_id = format!("change-tree-label-{}", row.path);
        let label_selector = label_id.clone();
        let mut element = div()
            .id(SharedString::from(id))
            .debug_selector(move || selector.clone())
            .role(accesskit::Role::Button)
            .aria_label(aria_path)
            .aria_selected(active)
            .aria_expanded(directory && open)
            .track_focus(&focus)
            .w_full()
            .h(px(if theme.is_crisp() { 30. } else { TREE_ROW_HEIGHT }))
            .pl(px(TREE_INDENT_START + row.depth as f32 * TREE_INDENT_STEP))
            .pr(px(TREE_ROW_PAD_X))
            .rounded(px(TREE_ROW_RADIUS))
            .flex()
            .items_center()
            .gap(px(TREE_ROW_GAP))
            .text_size(px(TREE_ROW_SIZE))
            .cursor_pointer()
            .text_color(if directory { theme.dim } else { theme.text })
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |view, _, window, cx| {
                    window.focus(&focus, cx);
                    if directory {
                        if !view.collapsed_dirs.remove(&click_path) {
                            view.collapsed_dirs.insert(click_path.clone());
                        }
                        view.rebuild();
                        cx.notify();
                    } else {
                        view.reveal(click_path.clone(), cx);
                    }
                    cx.stop_propagation();
                }),
            )
            .tooltip(move |_, cx| {
                let path = tooltip_path.clone();
                cx.new(|_| PathTooltip { path }).into()
            });
        element = if active {
            element
                .bg(bg_active(&theme))
                .text_color(accent_hover(&theme))
        } else {
            element.hover(move |style| style.bg(bg_hover(&theme)))
        };
        if directory {
            element = element
                .child(crate::icons::glyph(
                    if open { "chevron-down" } else { "chevron-right" },
                    TREE_CHEVRON,
                    theme.faint,
                ))
                .child(
                    div()
                        .id(SharedString::from(label_id))
                        .debug_selector(move || label_selector.clone())
                        .min_w_0()
                        .truncate()
                        .child(row.label),
                );
        } else {
            let glyph_color = if active {
                accent_hover(&theme)
            } else {
                theme.text
            };
            #[cfg(test)]
            self.painted.icons.push((
                crate::tree_icons::file_icon_path(&row.label),
                TREE_GLYPH,
                glyph_color,
            ));
            element = element
                .child(crate::tree_icons::file_icon(
                    &row.label,
                    TREE_GLYPH,
                    glyph_color,
                ))
                .child(
                    div()
                        .id(SharedString::from(label_id))
                        .debug_selector(move || label_selector.clone())
                        .min_w_0()
                        .truncate()
                        .child(row.label),
                );
        }
        element.into_any_element()
    }

    fn render_section_header(
        &mut self,
        path: &str,
        sticky: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = Theme::default();
        let path = path.to_owned();
        let Some(label) = self.status(&path) else {
            return div().into_any_element();
        };
        let collapsed = self.collapsed_sections.contains(&path);
        let stats = self
            .diffs
            .get(&path)
            .map(|diff| (diff.data.additions, diff.data.deletions));
        let name = path.rsplit('/').next().unwrap_or(&path).to_owned();
        let directory = path
            .rsplit_once('/')
            .map(|(directory, _)| directory.to_owned())
            .unwrap_or_default();
        let status = if theme.is_crisp() { label.to_owned() } else { label.to_ascii_uppercase() };
        let section_id = if sticky {
            format!("change-sticky-{path}")
        } else {
            format!("change-section-{path}")
        };
        let section_selector = section_id.clone();
        let collapser = if sticky {
            format!("sticky-collapse-{path}")
        } else {
            format!("collapse-{path}")
        };
        let toggle_focus = self.focus_handle(&collapser, cx);
        let status_id = format!("change-status-{path}");
        let status_selector = status_id.clone();
        let open_id = if sticky {
            format!("change-sticky-open-{path}")
        } else {
            format!("change-open-{path}")
        };
        let open_selector = open_id.clone();
        let line_name = name.clone();
        let toggle_path = path.clone();
        let key_path = path.clone();
        let open_path = path.clone();
        let open_focus = self.focus_handle(&open_id, cx);
        let mut header = div()
            .id(SharedString::from(section_id))
            .debug_selector(move || section_selector.clone())
            .role(accesskit::Role::Group)
            .aria_label(path.clone())
            .w_full()
            .h(px(HEADER_HEIGHT))
            .flex()
            .items_center()
            .gap(px(HEADER_GAP))
            .px(px(HEADER_PAD_X))
            .when(!theme.is_crisp(), |header| header.border_b_1().border_color(theme.border))
            .bg(theme.editor)
            .when(theme.is_crisp(), |header| header.rounded(px(8.)).hover(|s| s.bg(theme.inset)))
            .cursor_pointer()
            .track_focus(&toggle_focus)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |view, _, window, cx| {
                    window.focus(&toggle_focus, cx);
                    view.toggle_section(toggle_path.clone(), cx);
                    cx.stop_propagation();
                }),
            )
            .on_key_down(cx.listener(move |view, event: &KeyDownEvent, _, cx| {
                if ["enter", "space"].contains(&event.keystroke.key.as_str()) {
                    view.toggle_section(key_path.clone(), cx);
                    cx.stop_propagation();
                }
            }))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(HEADER_TOGGLE_GAP))
                    .flex_1()
                    .min_w_0()
                    .text_size(px(if theme.is_crisp() { 13. } else { HEADER_SIZE }))
                    .text_color(theme.text)
                    .child(crate::icons::glyph(
                        if collapsed {
                            "chevron-right"
                        } else {
                            "chevron-down"
                        },
                        ACTION_ICON,
                        theme.faint,
                    ))
                    .child({
                        #[cfg(test)]
                        self.painted.icons.push((
                            crate::tree_icons::file_icon_path(&name),
                            HEADER_GLYPH,
                            theme.text,
                        ));
                        crate::tree_icons::file_icon(&name, HEADER_GLYPH, theme.text)
                    })
                    .child(
                        div()
                            .flex()
                            .items_baseline()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .when(!directory.is_empty() && (!theme.is_crisp() || self.width > 450.), |line| {
                                line.child(
                                    div()
                                        .when(theme.is_crisp(), |dir| dir.max_w(px(150.)).truncate())
                                        .flex_shrink_0()
                                        .text_color(theme.faint)
                                        .child(format!("{directory}/")),
                                )
                            })
                            .child(
                                div()
                                    .id(SharedString::from(open_id))
                                    .debug_selector(move || open_selector.clone())
                                    .min_w_0()
                                    .truncate()
                                    .text_color(theme.text)
                                    .when(label != "Deleted", |link| link
                                        .cursor_pointer()
                                        .hover(move |style| {
                                            style
                                                .text_color(accent_hover(&theme))
                                                .underline()
                                        })
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(move |view, _, window, cx| {
                                                window.focus(&open_focus, cx);
                                                view.open_file(open_path.clone(), cx);
                                                cx.stop_propagation();
                                            }),
                                        )
                                    )
                                    .child(line_name),
                            ),
                    ),
            )
            .child(
                div()
                    .id(SharedString::from(status_id))
                    .debug_selector(move || status_selector.clone())
                    .flex_shrink_0()
                    .text_size(px(STATUS_SIZE))
                    .text_color(theme.faint)
                    .child(TrackedText::new(
                        status,
                        px(STATUS_SIZE * STATUS_TRACKING),
                    )),
            );
        if let Some((additions, deletions)) = stats {
            let stats_id = format!("change-stats-{path}");
            let stats_selector = stats_id.clone();
            let add_id = format!("change-additions-{path}");
            let add_selector = add_id.clone();
            let delete_id = format!("change-deletions-{path}");
            let delete_selector = delete_id.clone();
            header = header.child(
                div()
                    .id(SharedString::from(stats_id))
                    .debug_selector(move || stats_selector.clone())
                    .flex()
                    .items_center()
                    .gap(px(STATS_GAP))
                    .flex_shrink_0()
                    .font(theme::source_editor_font())
                    .text_size(px(STATS_SIZE))
                    .child(
                        div()
                            .id(SharedString::from(add_id))
                            .debug_selector(move || add_selector.clone())
                            .flex_shrink_0()
                            .text_color(if theme.is_crisp() { theme.green } else { theme.text })
                            .child(format!("+{additions}")),
                    )
                    .child(
                        div()
                            .id(SharedString::from(delete_id))
                            .debug_selector(move || delete_selector.clone())
                            .flex_shrink_0()
                            .text_color(if theme.is_crisp() { theme.red } else { theme.text })
                            .child(format!("-{deletions}")),
                    ),
            );
        }
        let clear_id = if sticky {
            format!("sticky-clear-{path}")
        } else {
            format!("clear-{path}")
        };
        if self.git.is_none() || !theme.is_crisp() {
            header = header.child(self.clear_button(clear_id, path.clone(), cx));
        }
        header.into_any_element()
    }

    fn clear_button(&mut self, id: String, path: String, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::default();
        let focus = self.focus_handle(&id, cx);
        let selector = id.clone();
        let click_focus = focus.clone();
        let click_path = path.clone();
        div()
            .id(SharedString::from(id))
            .debug_selector(move || selector.clone())
            .role(accesskit::Role::Button)
            .aria_label(format!("Clear {path}"))
            .track_focus(&focus)
            .size(px(CLEAR_SIZE))
            .flex()
            .items_center()
            .justify_center()
            .flex_shrink_0()
            .rounded(px(ACTION_RADIUS))
            .text_color(theme.faint)
            .cursor_pointer()
            .hover(move |style| style.bg(bg_hover(&theme)).text_color(theme.text))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |view, _, window, cx| {
                    window.focus(&click_focus, cx);
                    view.dismiss(&click_path, cx);
                    cx.stop_propagation();
                }),
            )
            .on_key_down(cx.listener(move |view, event: &KeyDownEvent, _, cx| {
                if ["enter", "space"].contains(&event.keystroke.key.as_str()) {
                    view.dismiss(&path, cx);
                    cx.stop_propagation();
                }
            }))
            .child(crate::icons::inherited_glyph("close", ACTION_ICON))
            .into_any_element()
    }

    fn open_file(&mut self, path: String, cx: &mut Context<Self>) {
        cx.emit(Event::Open(path));
    }

    /// Index of the section header that should stick above the visible diff.
    /// The real header supplies the sticky top while it is fully visible;
    /// this returns a header only once its row has scrolled under the top.
    fn sticky_section_index(&self) -> Option<usize> {
        if self.rows.is_empty() {
            return None;
        }
        let top = self.list.logical_scroll_top();
        Self::sticky_index_for(&self.rows, top.item_ix, top.offset_in_item)
    }

    fn sticky_index_for(rows: &[Row], top: usize, offset_in_item: Pixels) -> Option<usize> {
        if rows.is_empty() {
            return None;
        }
        let index = top.min(rows.len() - 1);
        if let Row::Header(_) = rows[index] {
            return (offset_in_item > px(0.5)).then_some(index);
        }
        (0..=index)
            .rev()
            .find(|row| matches!(rows[*row], Row::Header(_)))
    }

    fn refresh_selection(&mut self) {
        self.ordered_selection = None;
        let (Some(anchor), Some(cursor)) =
            (self.selection.anchor.clone(), self.selection.cursor.clone())
        else {
            return;
        };
        let (Some(mut start_row), Some(mut end_row)) =
            (self.row_index(&anchor), self.row_index(&cursor))
        else {
            return;
        };
        let (mut start, mut end) = (anchor, cursor);
        if start_row > end_row || (start_row == end_row && start.column > end.column) {
            std::mem::swap(&mut start, &mut end);
            std::mem::swap(&mut start_row, &mut end_row);
        }
        if end.column == 0 && end_row > start_row {
            end_row -= 1;
            end.column = usize::MAX;
        }
        self.ordered_selection = Some(OrderedSelection {
            start,
            end,
            start_row,
            end_row,
        });
    }

    fn row_index(&self, point: &DiffPoint) -> Option<usize> {
        self.rows.iter().position(|row| {
            matches!(row, Row::Line(path, line) if path == &point.path && *line == point.line)
        })
    }

    fn line_display(&self, path: &str, line: usize) -> Option<SharedString> {
        self.diffs
            .get(path)
            .and_then(|diff| diff.line(line))
            .map(|view| view.display.clone())
    }

    fn selection_column(&self, path: &str, line: usize, x: Pixels) -> usize {
        let Some(bounds) = self
            .line_geometry
            .borrow()
            .get(&(path.to_owned(), line))
            .copied()
        else {
            return 0;
        };
        let Some(display) = self.line_display(path, line) else {
            return 0;
        };
        let chars = display.chars().count();
        let local = (x - bounds.left()).max(px(0.));
        let column = ((f32::from(local) / f32::from(self.char_width)) + 0.5).max(0.) as usize;
        byte_column(&display, column.min(chars))
    }

    fn begin_diff_selection(
        &mut self,
        path: String,
        line: usize,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.focus, cx);
        let point = DiffPoint {
            column: self.selection_column(&path, line, event.position.x),
            path,
            line,
        };
        if event.modifiers.shift && self.selection.anchor.is_some() {
            self.selection.cursor = Some(point);
        } else {
            self.selection.anchor = Some(point.clone());
            self.selection.cursor = Some(point);
        }
        self.selection.dragging = true;
        self.refresh_selection();
        cx.notify();
    }

    fn update_diff_selection(&mut self, path: String, line: usize, x: Pixels) {
        if !self.selection.dragging || self.selection.anchor.is_none() {
            return;
        }
        self.selection.cursor = Some(DiffPoint {
            column: self.selection_column(&path, line, x),
            path,
            line,
        });
        self.refresh_selection();
    }

    fn finish_diff_selection(&mut self) {
        self.selection.dragging = false;
    }

    fn line_selection(&self, row: usize, len: usize) -> Option<Range<usize>> {
        let ordered = self.ordered_selection.as_ref()?;
        if row < ordered.start_row || row > ordered.end_row {
            return None;
        }
        let start = if row == ordered.start_row {
            ordered.start.column.min(len)
        } else {
            0
        };
        let end = if row == ordered.end_row {
            ordered.end.column.min(len)
        } else {
            len
        };
        (end > start).then_some(start..end)
    }

    fn selection_text(&self) -> Option<String> {
        let ordered = self.ordered_selection.as_ref()?;
        let mut text = String::new();
        for row in ordered.start_row..=ordered.end_row {
            let Some(Row::Line(path, line)) = self.rows.get(row) else {
                continue;
            };
            let Some(display) = self.line_display(path, *line) else {
                continue;
            };
            let Some(range) = self.line_selection(row, display.len()) else {
                continue;
            };
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&display[range]);
        }
        (!text.is_empty()).then_some(text)
    }

    fn copy_selection(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(text) = self.selection_text() else {
            return false;
        };
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        true
    }

    fn clear_selection(&mut self) {
        self.selection = DiffSelection::default();
        self.ordered_selection = None;
    }

    fn render_row(&mut self, index: usize, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::default();
        let Some(row) = self.rows.get(index).cloned() else {
            return div().into_any_element();
        };
        // List rows are requested during prepaint, after Render has returned.
        // Start the worker here so an idle window needs no second input event.
        if (matches!(row, Row::Pending(_)) || self.stale.contains(row.path()))
            && !self.collapsed_sections.contains(row.path())
            && !self.pending.contains_key(row.path())
        {
            self.compute(row.path().to_owned(), cx);
        }
        match row {
            Row::Header(path) => self.render_section_header(&path, false, cx),
            Row::Pending(path) => {
                div()
                    .id(SharedString::from(format!("change-pending-{path}")))
                    .debug_selector({
                        let selector = format!("change-pending-{path}");
                        move || selector.clone()
                    })
                    .w_full()
                    .h(px(PENDING_HEIGHT))
                    .border_b_1()
                    .border_color(theme.border)
                    .into_any_element()
            }
            Row::Unknown(path) => div()
                .id(SharedString::from(format!("change-unavailable-row-{path}")))
                .debug_selector({
                    let selector = format!("change-unavailable-row-{path}");
                    move || selector.clone()
                })
                .w_full()
                .px(px(UNAVAILABLE_PAD_X))
                .py(px(UNAVAILABLE_PAD_Y))
                .border_b_1()
                .border_color(theme.border)
                .text_size(px(UNAVAILABLE_SIZE))
                .line_height(px(UNAVAILABLE_SIZE * UNAVAILABLE_LINE_HEIGHT))
                .text_color(theme.faint)
                .child(
                    div()
                        .id(SharedString::from(format!("change-unavailable-{path}")))
                        .debug_selector({
                            let selector = format!("change-unavailable-{path}");
                            move || selector.clone()
                        })
                        .child(if self.git.is_some() {
                            "Preview unavailable. This file may be binary, too large, or no longer accessible."
                        } else { UNAVAILABLE_TEXT }),
                )
                .into_any_element(),
            Row::Band(path, band_index) => {
                let last = !matches!(
                    self.rows.get(index + 1),
                    Some(Row::Line(next, _)) | Some(Row::Band(next, _)) if next == &path
                );
                self.render_band(&path, band_index, last, cx)
            }
            Row::Line(path, line_index) => {
                let last = !matches!(
                    self.rows.get(index + 1),
                    Some(Row::Line(next, _)) if next == &path
                );
                self.render_diff_line(index, &path, line_index, last, cx)
            }
        }
    }

    fn render_band(
        &mut self,
        path: &str,
        band_index: usize,
        last: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = Theme::default();
        let Some(diff) = self.diffs.get(path).cloned() else {
            return div().into_any_element();
        };
        let Some(band) = diff.bands.get(band_index) else {
            return div().into_any_element();
        };
        let hidden = self.hidden_lines(path, band_index);
        let label = band_label(hidden);
        let color = number_color(LineKind::Equal, &theme);
        #[cfg(test)]
        self.painted.bands.push((label.clone(), color));
        let id = format!("change-band-{path}-{band_index}");
        let selector = id.clone();
        let focus = self.focus_handle(&id, cx);
        let click_focus = focus.clone();
        let click_path = path.to_owned();
        let key_path = path.to_owned();
        let hover_path = path.to_owned();
        let label_id = format!("change-band-label-{path}-{band_index}");
        let label_selector = label_id.clone();
        // The reference darkens the band chevron under the pointer.
        let hovered = self
            .hovered_band
            .as_ref()
            .is_some_and(|(hovered_path, index)| hovered_path == path && *index == band_index);
        let chevron_color = if hovered { theme.text } else { color };
        #[cfg(test)]
        self.painted
            .chevrons
            .push((format!("{path}-{band_index}"), chevron_color));
        let chevron = crate::icons::glyph("chevron-down", ACTION_ICON, chevron_color);
        let chevron = if band.kind == BandKind::Leading {
            chevron.with_transformation(gpui::Transformation::rotate(gpui::percentage(0.5)))
        } else {
            chevron
        };
        div()
            .id(SharedString::from(id))
            .debug_selector(move || selector.clone())
            .role(accesskit::Role::Button)
            .aria_label(label.clone())
            .aria_expanded(false)
            .track_focus(&focus)
            .w_full()
            .h(px(BAND_HEIGHT))
            .flex()
            .items_center()
            .cursor_pointer()
            .bg(band_surface(&theme))
            .when(last && !theme.is_crisp(), |row| row.border_b_1().border_color(theme.border))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |view, _, window, cx| {
                    window.focus(&click_focus, cx);
                    view.expand_band(click_path.clone(), band_index, cx);
                    cx.stop_propagation();
                }),
            )
            .on_key_down(cx.listener(move |view, event: &KeyDownEvent, _, cx| {
                if ["enter", "space"].contains(&event.keystroke.key.as_str()) {
                    view.expand_band(key_path.clone(), band_index, cx);
                    cx.stop_propagation();
                }
            }))
            .on_hover(cx.listener(move |view, is_hovered: &bool, _, cx| {
                let key = (hover_path.clone(), band_index);
                let changed = if *is_hovered {
                    let changed = view.hovered_band.as_ref() != Some(&key);
                    view.hovered_band = Some(key);
                    changed
                } else if view.hovered_band.as_ref() == Some(&key) {
                    view.hovered_band = None;
                    true
                } else {
                    false
                };
                if changed {
                    cx.notify();
                }
            }))
            .child(
                div()
                    .w(px(BAND_CHEVRON_COLUMN))
                    .h_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .when(!theme.is_crisp(), |band| band.border_r_2().border_color(theme.editor))
                    .child(chevron),
            )
            .child(
                div()
                    .id(SharedString::from(label_id))
                    .debug_selector(move || label_selector.clone())
                    .pl(self.char_width)
                    .font(theme::ui_font())
                    .text_size(px(BAND_FONT_SIZE))
                    .text_color(color)
                    .hover(|style| style.underline())
                    .child(label),
            )
            .into_any_element()
    }

    fn render_diff_line(
        &mut self,
        row: usize,
        path: &str,
        line_index: usize,
        last: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = Theme::default();
        let Some(diff) = self.diffs.get(path).cloned() else {
            return div().into_any_element();
        };
        let Some(line) = diff.data.lines.get(line_index) else {
            return div().into_any_element();
        };
        let Some(line_view) = diff.line(line_index) else {
            return div().into_any_element();
        };
        let font = theme::source_editor_font();
        let display = line_view.display.clone();
        let text = display.to_string();
        let selection = self.line_selection(row, display.len());
        let selected_line = selection.is_some();
        let base = row_tint(line.kind, &theme);
        // The reference's `lineHoverHighlight: "both"` tints the number column
        // and the content together: `--bg-hover` laid over the row's own tint.
        let hovered = self
            .hovered_row
            .as_ref()
            .is_some_and(|(hovered_path, index)| hovered_path == path && *index == line_index);
        let background = if selected_line {
            mix(theme.accent, base, 0.18)
        } else if hovered {
            mix(theme.text, base, BG_HOVER_WEIGHT)
        } else {
            base
        };
        let gutter_width = self.char_width
            * (DIFF_GUTTER_CH + DIFF_GUTTER_PAD_LEFT_CH + DIFF_GUTTER_PAD_RIGHT_CH);
        let wrap = self.wrap;
        let emphasis = line.emphasis.as_ref().filter(|r| theme.is_crisp() && !r.is_empty()).map(|range| {
            // The engine reports source bytes. The shaped display expands tabs.
            let byte = |offset| expand_tabs(&line.text[..offset]).len();
            let tint = if line.kind == LineKind::Added { theme.green } else { theme.red };
            (byte(range.start)..byte(range.end), tint.opacity(0.22))
        });
        let runs = if text.is_empty() {
            Vec::new()
        } else {
            line_runs(
                &text,
                &line_view.spans,
                selection.clone(),
                emphasis,
                &theme,
                &font,
            )
        };
        #[cfg(test)]
        {
            self.painted.rows.push((line.kind, background));
            for run in &runs {
                self.painted.runs.push((
                    run.font.family.clone(),
                    Rgba::from(run.color),
                    run.background_color.map(Rgba::from),
                ));
            }
        }
        let content = if text.is_empty() {
            PreformattedText::new("", wrap).into_any_element()
        } else {
            PreformattedText::with_runs(display.clone(), wrap, runs).into_any_element()
        };
        let geometry = self.line_geometry.clone();
        let geometry_path = path.to_owned();
        let geometry_line = line_index;
        let handle = self.scroll(path);
        let row_id = format!("change-line-{path}-{line_index}");
        let row_selector = row_id.clone();
        let content_selector = format!("change-line-content-{path}-{line_index}");
        let content_debug = content_selector.clone();
        let gutter_id = format!("change-gutter-{path}-{line_index}");
        let gutter_selector = gutter_id.clone();
        let bar_id = format!("change-bar-{path}-{line_index}");
        let bar_selector = bar_id.clone();
        let row_aria = diff_line_aria(line.kind, line.old, line.new, &text);
        let number = line_number(line)
            .map(|number| number.to_string())
            .unwrap_or_default();
        let gutter_color = if selected_line {
            theme.accent
        } else {
            number_color(line.kind, &theme)
        };
        let bar_color = match line.kind {
            LineKind::Added => diff_add(&theme),
            LineKind::Removed => diff_delete(&theme),
            LineKind::Equal => theme.editor,
        };
        let down_path = path.to_owned();
        let move_path = path.to_owned();
        let hover_path = path.to_owned();
        let inner_width = if wrap {
            px(0.)
        } else {
            diff.horizontal_extent(cx) + gutter_width + self.content_pad * 2.
        };
        let content_column = div()
            .id(SharedString::from(content_selector))
            .debug_selector(move || content_debug.clone())
            .relative()
            .flex_1()
            .min_w_0()
            .pl(px(f32::from(self.content_pad)))
            .pr(px(f32::from(self.content_pad)))
            .text_color(theme.text)
            .flex()
            .flex_col()
            .child(content)
            .when(missing_final_newline(&line.text), |column| {
                column.child(
                    div()
                        .h(px(DIFF_LINE_HEIGHT))
                        .line_height(px(DIFF_LINE_HEIGHT))
                        .opacity(0.6)
                        .text_color(theme.text)
                        .child(EOF_MARKER),
                )
            })
            .child(
                gpui::canvas(
                    move |bounds, _, _| {
                        geometry
                            .borrow_mut()
                            .insert((geometry_path.clone(), geometry_line), bounds);
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .size_full(),
            );
        let inner = div()
            .w_full()
            .min_w(inner_width)
            .min_h(px(DIFF_LINE_HEIGHT))
            .flex()
            .bg(background)
            .font(font)
            .text_size(px(DIFF_FONT_SIZE))
            .line_height(px(DIFF_LINE_HEIGHT))
            .child(
                div()
                    .id(SharedString::from(gutter_id))
                    .debug_selector(move || gutter_selector.clone())
                    .relative()
                    .w(gutter_width)
                    .flex_shrink_0()
                    .pl(self.char_width * DIFF_GUTTER_PAD_LEFT_CH)
                    .pr(self.char_width * DIFF_GUTTER_PAD_RIGHT_CH)
                    .text_right()
                    .text_color(gutter_color)
                    .child(number)
                    .when(line.kind != LineKind::Equal, |cell| {
                        cell.child(
                            div()
                                .id(SharedString::from(bar_id))
                                .debug_selector(move || bar_selector.clone())
                                .absolute()
                                .left_0()
                                .top_0()
                                .bottom_0()
                                .w(px(DIFF_BAR_WIDTH))
                                .bg(bar_color),
                        )
                    }),
            )
            .child(content_column);
        div()
            .id(SharedString::from(row_id))
            .debug_selector(move || row_selector.clone())
            .role(accesskit::Role::Label)
            .aria_label(SharedString::from(row_aria))
            .w_full()
            .min_w_0()
            .overflow_x_scroll()
            .track_scroll(&handle)
            .when(last && !theme.is_crisp(), |row| {
                row.border_b_1().border_color(theme.border)
            })
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |view, event: &MouseDownEvent, window, cx| {
                    view.begin_diff_selection(
                        down_path.clone(),
                        line_index,
                        event,
                        window,
                        cx,
                    );
                    cx.stop_propagation();
                }),
            )
            .on_mouse_move(cx.listener(move |view, event: &MouseMoveEvent, _, cx| {
                if event.pressed_button == Some(MouseButton::Left) {
                    view.update_diff_selection(
                        move_path.clone(),
                        line_index,
                        event.position.x,
                    );
                    cx.notify();
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|view, _, _, cx| {
                    view.finish_diff_selection();
                    cx.notify();
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|view, _, _, cx| {
                    view.finish_diff_selection();
                    cx.notify();
                }),
            )
            .on_hover(cx.listener(move |view, is_hovered: &bool, _, cx| {
                let key = (hover_path.clone(), line_index);
                let changed = if *is_hovered {
                    let changed = view.hovered_row.as_ref() != Some(&key);
                    view.hovered_row = Some(key);
                    changed
                } else if view.hovered_row.as_ref() == Some(&key) {
                    view.hovered_row = None;
                    true
                } else {
                    false
                };
                if changed {
                    cx.notify();
                }
            }))
            .child(inner)
            .into_any_element()
    }

    fn render_empty(&mut self, copy: &'static str) -> AnyElement {
        #[cfg(test)]
        {
            self.painted.empty = Some(copy.to_owned());
        }
        let theme = Theme::default();
        div()
            .id("changes-empty")
            .debug_selector(|| "changes-empty".into())
            .flex_1()
            .min_h_0()
            .flex()
            .items_center()
            .justify_center()
            .p(px(24.))
            .text_size(px(13.))
            .text_center()
            .text_color(theme.faint)
            .child(copy)
            .into_any_element()
    }
}

impl Render for ChangesView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        #[cfg(test)]
        self.painted.clear();
        let theme = Theme::default();
        let font = theme::source_editor_font();
        self.char_width = window
            .text_system()
            .shape_line(
                "0".into(),
                px(DIFF_FONT_SIZE),
                &[TextRun {
                    len: 1,
                    font: font.clone(),
                    color: theme.text.into(),
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                }],
                None,
            )
            .width()
            .max(px(1.));
        self.content_pad = self.char_width * DIFF_CONTENT_PAD_CH;
        let paths = self.paths();
        let count = paths.len();
        let all_collapsed = count > 0
            && paths.iter().all(|path| self.collapsed_sections.contains(path));
        let crisp = theme.is_crisp();
        let toolbar = if crisp { self.crisp_toolbar(count, cx) } else { self.render_toolbar(count, all_collapsed, cx) };
        let tabs = (crisp && count > 1).then(|| self.crisp_tabs(&paths, cx));
        let browse = crisp && self.show_tree && count > 1;
        let tree_only = browse && self.width < 570.;
        let list_entity = cx.entity();
        let tree_entity = cx.entity();
        let tree = div()
            .id("changes-tree-column")
            .debug_selector(|| "changes-tree".into())
            .role(accesskit::Role::Navigation)
            .aria_label("Changed files")
            .when(tree_only, |tree| tree.w_full())
            .when(!tree_only, |tree| tree.w(px(TREE_WIDTH)))
            .flex_shrink_0()
            .min_h_0()
            .pt(px(TREE_PAD_TOP))
            .px(px(TREE_PAD_X))
            .pb(px(TREE_PAD_BOTTOM))
            .when(!crisp, |tree| tree.border_r_1().border_color(theme.border))
            .child(
                div()
                    .id("changes-tree-rows")
                    .debug_selector(|| "changes-tree-rows".into())
                    .size_full()
                    .child(
                        list(self.tree_list.clone(), move |index, _, cx| {
                            tree_entity.update(cx, |view, cx| view.render_tree_row(index, cx))
                        })
                        .size_full(),
                    ),
            );
        let sticky = self
            .sticky_section_index()
            .and_then(|index| match self.rows.get(index) {
                Some(Row::Header(path)) => Some(path.clone()),
                _ => None,
            })
            .map(|path| self.render_section_header(&path, true, cx));
        let body = if count == 0 {
            let copy = if self.scan_failed {
                "Could not refresh changes. Try refreshing again."
            } else if self.scanning {
                "Checking workspace…"
            } else if self.git.is_some() {
                "Your working tree is clean."
            } else if crisp {
                "No changes yet. Saved edits will appear here."
            } else if self.directory.is_empty() {
                EMPTY_NO_WORKSPACE
            } else {
                EMPTY_NO_CHANGES
            };
            self.render_empty(copy)
        } else if tree_only {
            tree.flex_1().into_any_element()
        } else {
            div()
                .flex_1()
                .min_h_0()
                .min_w_0()
                .flex()
                .when(!crisp || browse, |row| row.child(tree))
                .when(crisp, |row| row.px(px(8.)))
                .child(
                    div()
                        .id("changes-diffs")
                        .debug_selector(|| "changes-diffs".into())
                        .relative()
                        .flex_1()
                        .min_w_0()
                        .min_h_0()
                        .pr(px(SCROLLBAR_GUTTER))
                        .child({
                            let state = self.list.clone();
                            div()
                                .id("changes-diff-scroll")
                                .size_full()
                                .min_w_0()
                                .min_h_0()
                                .overflow_hidden()
                                .child(
                                    list(state, move |index, _, cx| {
                                        list_entity.update(cx, |view, cx| view.render_row(index, cx))
                                    })
                                    .size_full(),
                                )
                        })
                        .when_some(sticky, |pane, sticky| {
                            pane.child(
                                div()
                                    .absolute()
                                    .top_0()
                                    .left_0()
                                    .right_0()
                                    .pr(px(SCROLLBAR_GUTTER))
                                    .child(sticky),
                            )
                        }),
                )
                .into_any_element()
        };
        div()
            .id("observed-changes-view")
            .role(accesskit::Role::Region)
            .aria_label("Changes")
            .size_full()
            .min_h_0()
            .min_w_0()
            .flex()
            .flex_col()
            .bg(theme.editor)
            .track_focus(&self.focus)
            .on_action(cx.listener(|view, _: &crate::input::Copy, _, cx| {
                view.copy_selection(cx);
            }))
            .child(toolbar)
            .children(tabs)
            .child(body)
    }
}

/// Build gap-free glyph runs for one display line. Every run uses the same font
/// so the reference mono stack never changes family mid-line; only colour and
/// the selection background vary.
fn line_runs(
    display: &str,
    spans: &[crate::syntax::Span],
    selection: Option<Range<usize>>,
    emphasis: Option<(Range<usize>, Rgba)>,
    theme: &Theme,
    font: &Font,
) -> Vec<TextRun> {
    let len = display.len();
    let mut cuts = vec![0, len];
    for span in spans {
        if span.start < span.end && span.end <= len {
            cuts.push(span.start);
            cuts.push(span.end);
        }
    }
    if let Some(selection) = &selection {
        cuts.push(selection.start.min(len));
        cuts.push(selection.end.min(len));
    }
    if let Some((range, _)) = &emphasis {
        cuts.extend([range.start.min(len), range.end.min(len)]);
    }
    cuts.sort_unstable();
    cuts.dedup();
    let mut runs = Vec::new();
    for pair in cuts.windows(2) {
        let (start, end) = (pair[0], pair[1]);
        if start >= end {
            continue;
        }
        let color = spans
            .iter()
            .find(|span| span.start <= start && span.end >= end)
            .map(|span| token_color(span.token, theme))
            .unwrap_or(theme.text);
        let selected = selection
            .as_ref()
            .is_some_and(|range| start >= range.start && end <= range.end);
        runs.push(TextRun {
            len: end - start,
            font: font.clone(),
            color: color.into(),
            background_color: if selected {
                Some(theme.accent.opacity(0.2).into())
            } else {
                emphasis.as_ref().filter(|(range, _)| range.contains(&start))
                    .map(|(_, color)| (*color).into())
            },
            underline: None,
            strikethrough: None,
        });
    }
    runs
}

#[cfg(test)]
mod tests {
    use super::{
        BAND_CHEVRON_COLUMN, BAND_HEIGHT, BG_HOVER_WEIGHT, Baseline, ChangesView,
        DIFF_FONT_SIZE, DIFF_LINE_HEIGHT, EMPTY_NO_CHANGES, EMPTY_NO_WORKSPACE, HEADER_GLYPH,
        LineKind, ObservedFile, Row, SCROLLBAR_GUTTER, TREE_GLYPH, UNAVAILABLE_TEXT,
        accent_hover, band_label, diff_line_aria, line_number, missing_final_newline, mix,
        number_color,
    };
    use crate::theme::{self, Theme};
    use gpui::{
        Entity, Font, FontWeight, IntoElement, Modifiers, MouseButton, TestAppContext, TextRun,
        VisualTestContext, point, px, size,
    };
    use std::{cell::RefCell, rc::Rc};

    fn file(path: String) -> ObservedFile {
        ObservedFile {
            rel: path,
            baseline: Baseline::Known {
                content: "before\n".into(),
                existed: true,
            },
            content: Some("after\n".into()),
            deleted: false,
            moved_from: None,
            write_id: None,
        }
    }

    fn changed(path: &str, before: &str, after: &str) -> ObservedFile {
        ObservedFile {
            rel: path.into(),
            baseline: Baseline::Known {
                content: before.into(),
                existed: true,
            },
            content: Some(after.into()),
            deleted: false,
            moved_from: None,
            write_id: None,
        }
    }

    fn unknown(path: &str) -> ObservedFile {
        ObservedFile {
            rel: path.into(),
            baseline: Baseline::Unknown,
            content: Some("observed\n".into()),
            deleted: false,
            moved_from: None,
            write_id: None,
        }
    }

    fn view_of<'a>(
        files: &[ObservedFile],
        cx: &'a mut TestAppContext,
    ) -> (Entity<ChangesView>, &'a mut VisualTestContext) {
        cx.add_window_view(|_, cx| ChangesView::new("/fixture".into(), files, cx))
    }

    fn draw_at(
        cx: &mut VisualTestContext,
        view: &Entity<ChangesView>,
        size: gpui::Size<gpui::Pixels>,
    ) {
        cx.draw(point(px(0.), px(0.)), size, |_, _| {
            view.clone().into_any_element()
        });
    }

    fn settle(cx: &mut VisualTestContext, view: &Entity<ChangesView>, size: gpui::Size<gpui::Pixels>) {
        for _ in 0..4 {
            draw_at(cx, view, size);
            cx.run_until_parked();
        }
    }

    fn shaped_width(
        cx: &mut VisualTestContext,
        text: &str,
        font_size: f32,
        weight: FontWeight,
    ) -> f32 {
        let theme = Theme::default();
        cx.update(|window, _| {
            let run = TextRun {
                len: text.len(),
                font: Font {
                    weight,
                    ..Font::default()
                },
                color: theme.text.into(),
                background_color: None,
                underline: None,
                strikethrough: None,
            };
            f32::from(
                window
                    .text_system()
                    .shape_line(
                        text.to_owned().into(),
                        px(font_size),
                        &[run],
                        None,
                    )
                    .width(),
            )
        })
    }

    fn shaped_width_with(
        cx: &mut VisualTestContext,
        text: &str,
        font_size: f32,
        font: Font,
    ) -> f32 {
        let theme = Theme::default();
        cx.update(|window, _| {
            let run = TextRun {
                len: text.len(),
                font,
                color: theme.text.into(),
                background_color: None,
                underline: None,
                strikethrough: None,
            };
            f32::from(
                window
                    .text_system()
                    .shape_line(text.to_owned().into(), px(font_size), &[run], None)
                    .width(),
            )
        })
    }

    fn mono_width(cx: &mut VisualTestContext, text: &str, font_size: f32) -> f32 {
        let theme = Theme::default();
        cx.update(|window, _| {
            let run = TextRun {
                len: text.len(),
                font: theme::source_editor_font(),
                color: theme.text.into(),
                background_color: None,
                underline: None,
                strikethrough: None,
            };
            f32::from(
                window
                    .text_system()
                    .shape_line(text.to_owned().into(), px(font_size), &[run], None)
                    .width(),
            )
        })
    }

    fn assert_close(actual: f32, expected: f32, tolerance: f32, what: &str) {
        assert!(
            (actual - expected).abs() <= tolerance,
            "{what}: rendered {actual} vs expected {expected}"
        );
    }

    fn leak(text: String) -> &'static str {
        Box::leak(text.into_boxed_str())
    }

    fn find_line(view: &ChangesView, path: &str, kind: LineKind, nth: usize) -> usize {
        let diff = &view.diffs[path];
        view.rows
            .iter()
            .enumerate()
            .filter_map(|(index, row)| match row {
                Row::Line(candidate, line) if candidate == path => {
                    (diff.data.lines[*line].kind == kind).then_some(index)
                }
                _ => None,
            })
            .nth(nth)
            .expect("requested diff line is rendered")
    }

    #[test]
    fn diff_line_aria_labels_distinguish_add_remove_and_context() {
        assert_eq!(
            diff_line_aria(LineKind::Added, None, Some(4), "new"),
            "Added line 4: new"
        );
        assert_eq!(
            diff_line_aria(LineKind::Removed, Some(9), None, "old"),
            "Removed line 9: old"
        );
        assert_eq!(
            diff_line_aria(LineKind::Equal, Some(3), Some(3), "same"),
            "Line 3: same"
        );
        assert_eq!(diff_line_aria(LineKind::Equal, None, None, ""), "Line ");
        let long = "x".repeat(200);
        let label = diff_line_aria(LineKind::Added, None, Some(1), &long);
        assert!(label.ends_with('…'));
        assert_eq!(
            label.chars().count(),
            "Added line 1: ".chars().count() + 161
        );
    }

    #[gpui::test]
    fn toolbar_matches_reference_metrics(cx: &mut TestAppContext) {
        let files = vec![file("a.txt".into()), file("b.txt".into())];
        let (view, cx) = view_of(&files, cx);
        cx.simulate_resize(size(px(900.), px(600.)));
        settle(cx, &view, size(px(900.), px(600.)));

        let toolbar = cx.debug_bounds("changes-toolbar").expect("toolbar renders");
        assert_close(f32::from(toolbar.size.height), 39., 1., "toolbar height");

        let title = cx.debug_bounds("changes-title").expect("title renders");
        let expected = shaped_width(cx, "Changes", 13., FontWeight::SEMIBOLD);
        assert_close(f32::from(title.size.width), expected, 1., "title font size");

        let action = cx
            .debug_bounds("change-collapse-all")
            .expect("collapse action renders");
        assert_close(f32::from(action.size.height), 24., 0.5, "action height");
        assert!(
            cx.debug_bounds("change-copy-selection").is_none(),
            "the reference has no Copy action"
        );

        let pill = cx.debug_bounds("changes-count").expect("count pill renders");
        assert_close(f32::from(pill.size.width), 20., 1., "count pill min width");
        assert_close(f32::from(pill.size.height), 14., 1., "count pill height");
    }

    #[gpui::test]
    fn tree_matches_reference_metrics(cx: &mut TestAppContext) {
        let files = vec![
            file("a.txt".into()),
            file("dir/b.txt".into()),
            file("dir/sub/c.txt".into()),
        ];
        let (view, cx) = view_of(&files, cx);
        cx.simulate_resize(size(px(900.), px(600.)));
        settle(cx, &view, size(px(900.), px(600.)));

        let tree = cx.debug_bounds("changes-tree").expect("tree renders");
        assert_close(f32::from(tree.size.width), 220., 0.5, "tree width");

        let row = cx
            .debug_bounds("change-tree-a.txt")
            .expect("tree row renders");
        assert_close(f32::from(row.size.height), 24., 0.5, "tree row height");
        let label = cx
            .debug_bounds("change-tree-label-a.txt")
            .expect("tree label renders");
        let expected = shaped_width(cx, "a.txt", 12.5, FontWeight::NORMAL);
        assert_close(f32::from(label.size.width), expected, 1., "tree row font");

        let depth0 = cx.debug_bounds("change-tree-label-a.txt").unwrap();
        let depth1 = cx.debug_bounds("change-tree-label-dir/b.txt").unwrap();
        let depth2 = cx.debug_bounds("change-tree-label-dir/sub/c.txt").unwrap();
        assert_close(
            f32::from(depth1.left() - depth0.left()),
            12.,
            0.5,
            "indent depth 0 -> 1",
        );
        assert_close(
            f32::from(depth2.left() - depth1.left()),
            12.,
            0.5,
            "indent depth 1 -> 2",
        );
        let nested = cx
            .debug_bounds("change-tree-label-dir/b.txt")
            .expect("nested tree label renders");
        let expected = shaped_width(cx, "b.txt", 12.5, FontWeight::NORMAL);
        assert_close(
            f32::from(nested.size.width),
            expected,
            1.,
            "the tree shows the filename only",
        );
    }

    #[gpui::test]
    fn section_header_matches_reference_metrics_and_sticks(cx: &mut TestAppContext) {
        let before = (0..40)
            .map(|index| format!("old line {index}\n"))
            .collect::<String>();
        let after = (0..40)
            .map(|index| format!("new line {index}\n"))
            .collect::<String>();
        let files = vec![changed("src/app.ts", &before, &after)];
        let (view, cx) = view_of(&files, cx);
        cx.simulate_resize(size(px(900.), px(400.)));
        settle(cx, &view, size(px(900.), px(400.)));

        let header = cx
            .debug_bounds("change-section-src/app.ts")
            .expect("section header renders");
        assert_close(f32::from(header.size.height), 35., 1., "header height");

        let status = cx
            .debug_bounds("change-status-src/app.ts")
            .expect("status renders");
        let expected = shaped_width(cx, "MODIFIED", 10., FontWeight::NORMAL)
            + 0.4 * "MODIFIED".chars().count() as f32;
        assert_close(
            f32::from(status.size.width),
            expected,
            1.5,
            "status uppercase tracking",
        );

        assert!(
            cx.debug_bounds("change-additions-src/app.ts").is_some(),
            "stats appear once the diff is computed"
        );
        assert!(cx.debug_bounds("change-deletions-src/app.ts").is_some());

        // Scroll deep into the body: the header must stay pinned at the top of
        // the diffs column while the body scrolls under it.
        let top = view.read_with(cx, |view, _| {
            view.rows
                .iter()
                .position(|row| matches!(row, Row::Line(path, _) if path == "src/app.ts"))
                .unwrap()
                + 20
        });
        view.update(cx, |view, cx| {
            view.list.scroll_to(gpui::ListOffset {
                item_ix: top,
                offset_in_item: px(0.),
            });
            cx.notify();
        });
        settle(cx, &view, size(px(900.), px(400.)));
        let pane = cx.debug_bounds("changes-diffs").expect("diff column renders");
        let sticky = cx
            .debug_bounds("change-sticky-src/app.ts")
            .expect("the section header above the viewport stays visible");
        assert_close(
            f32::from(sticky.top() - pane.top()),
            0.,
            0.5,
            "sticky header pins to the column top",
        );
        assert_close(
            f32::from(sticky.size.height),
            35.,
            1.,
            "sticky header height",
        );
        assert_close(
            f32::from(pane.right() - sticky.right()),
            SCROLLBAR_GUTTER,
            1.,
            "sticky header ends on the content edge",
        );
    }

    #[gpui::test]
    fn diff_rows_match_reference_metrics(cx: &mut TestAppContext) {
        let before = "const answer = \"one\";\nkeep\n";
        let after = "const answer = \"forty two\";\nkeep\nadded\n";
        let files = vec![changed("src/app.ts", before, after)];
        let (view, cx) = view_of(&files, cx);
        cx.simulate_resize(size(px(900.), px(500.)));
        settle(cx, &view, size(px(900.), px(500.)));

        let (context_row, added_row, removed_row) = view.read_with(cx, |view, _| {
            (
                find_line(view, "src/app.ts", LineKind::Equal, 0),
                find_line(view, "src/app.ts", LineKind::Added, 0),
                find_line(view, "src/app.ts", LineKind::Removed, 0),
            )
        });
        let context_index = view.read_with(cx, |view, _| match &view.rows[context_row] {
            Row::Line(_, line) => *line,
            _ => unreachable!(),
        });
        let added_index = view.read_with(cx, |view, _| match &view.rows[added_row] {
            Row::Line(_, line) => *line,
            _ => unreachable!(),
        });
        let removed_index = view.read_with(cx, |view, _| match &view.rows[removed_row] {
            Row::Line(_, line) => *line,
            _ => unreachable!(),
        });

        let line = cx
            .debug_bounds(leak(format!(
                "change-line-src/app.ts-{context_index}"
            )))
            .expect("context line renders");
        assert_close(
            f32::from(line.size.height),
            DIFF_LINE_HEIGHT,
            0.5,
            "diff line height",
        );

        let char_width = mono_width(cx, "0", DIFF_FONT_SIZE);
        let gutter = cx
            .debug_bounds(leak(format!(
                "change-gutter-src/app.ts-{context_index}"
            )))
            .expect("gutter renders");
        assert!(
            f32::from(gutter.size.width) >= char_width * 3.,
            "gutter is at least 3ch: {} vs {char_width}",
            f32::from(gutter.size.width)
        );

        let add_bar = cx
            .debug_bounds(leak(format!("change-bar-src/app.ts-{added_index}")))
            .expect("added line has a bar");
        assert_close(f32::from(add_bar.size.width), 2., 0.01, "add bar width");
        let remove_bar = cx
            .debug_bounds(leak(format!("change-bar-src/app.ts-{removed_index}")))
            .expect("removed line has a bar");
        assert_close(
            f32::from(remove_bar.size.width),
            2.,
            0.01,
            "remove bar width",
        );
        assert!(
            cx.debug_bounds(leak(format!("change-bar-src/app.ts-{context_index}")))
                .is_none(),
            "context lines carry no bar"
        );

        let theme = Theme::default();
        view.read_with(cx, |view, _| {
            let tinted = |kind: LineKind| {
                view.painted
                    .rows
                    .iter()
                    .filter(|(painted, _)| *painted == kind)
                    .map(|(_, color)| *color)
                    .collect::<Vec<_>>()
            };
            let added = tinted(LineKind::Added);
            let removed = tinted(LineKind::Removed);
            let context = tinted(LineKind::Equal);
            assert!(!added.is_empty() && !removed.is_empty() && !context.is_empty());
            assert!(
                added.iter().all(|color| *color != theme.editor),
                "added rows are tinted: {added:?}"
            );
            assert!(
                removed.iter().all(|color| *color != theme.editor),
                "removed rows are tinted"
            );
            assert!(
                context.iter().all(|color| *color == theme.editor),
                "context rows stay on the editor surface"
            );

            assert!(
                !view.painted.runs.is_empty(),
                "diff lines paint glyph runs"
            );
            let families = view
                .painted
                .runs
                .iter()
                .map(|(family, _, _)| family.clone())
                .collect::<Vec<_>>();
            assert!(
                families.windows(2).all(|pair| pair[0] == pair[1]),
                "one mono family for the whole diff: {families:?}"
            );
            let colors = view
                .painted
                .runs
                .iter()
                .map(|(_, color, _)| *color)
                .collect::<Vec<_>>();
            let accent = gpui::Rgba::from(gpui::Hsla::from(theme.accent));
            let green = gpui::Rgba::from(gpui::Hsla::from(theme.green));
            assert_ne!(accent, green);
            assert!(
                colors.contains(&accent),
                "keyword/type tokens use the accent: {colors:?}"
            );
            assert!(
                colors.contains(&green),
                "string tokens use green"
            );
            assert!(
                view.painted.runs.iter().all(|(_, _, background)| background.is_none()),
                "no intraline/word emphasis spans are painted"
            );
        });
    }

    #[gpui::test]
    fn empty_states_match_reference_copy(cx: &mut TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, cx| ChangesView::new(String::new(), &[], cx));
        cx.simulate_resize(size(px(900.), px(400.)));
        settle(cx, &view, size(px(900.), px(400.)));
        view.read_with(cx, |view, _| {
            assert_eq!(view.painted.empty.as_deref(), Some(EMPTY_NO_WORKSPACE));
        });
        assert!(cx.debug_bounds("changes-tree").is_none());
        assert!(cx.debug_bounds("change-wrap").is_none());
        assert!(cx.debug_bounds("change-collapse-all").is_none());
        assert!(cx.debug_bounds("change-clear-all").is_none());
        assert!(cx.debug_bounds("change-close").is_some());
        let pill = cx.debug_bounds("changes-count").unwrap();
        assert_close(f32::from(pill.size.width), 20., 1., "empty count pill");

        let (view, cx) = cx.add_window_view(|_, cx| ChangesView::new("/fixture".into(), &[], cx));
        cx.simulate_resize(size(px(900.), px(400.)));
        settle(cx, &view, size(px(900.), px(400.)));
        view.read_with(cx, |view, _| {
            assert_eq!(view.painted.empty.as_deref(), Some(EMPTY_NO_CHANGES));
        });
    }

    #[gpui::test]
    fn pending_body_reserves_space_and_first_free_paint_dispatches_work(cx: &mut TestAppContext) {
        let files = [file("a.txt".into())];
        // Hold a slot so the test executor cannot complete the diff before
        // we inspect the placeholder, even if resize triggers a draw.
        let (view, cx) = cx.add_window_view(|_, cx| {
            let mut view = ChangesView::new("/fixture".into(), &files, cx);
            view.pending.insert("a.txt".into(), uuid::Uuid::new_v4());
            view
        });
        let bounds = size(px(900.), px(400.));
        cx.simulate_resize(bounds);
        draw_at(cx, &view, bounds);
        let pending = cx.debug_bounds("change-pending-a.txt").unwrap();
        assert_close(f32::from(pending.size.height), 180., 0.5, "pending height");
        view.update(cx, |view, cx| {
            view.pending.remove("a.txt");
            cx.notify();
        });
        draw_at(cx, &view, bounds);
        cx.run_until_parked();
        assert!(view.read_with(cx, |view, _| view.diffs.contains_key("a.txt")));
        draw_at(cx, &view, bounds);
        assert!(cx.debug_bounds("change-pending-a.txt").is_none());
    }

    #[gpui::test]
    fn unavailable_state_matches_reference_copy_and_padding(cx: &mut TestAppContext) {
        let files = vec![unknown("observed.txt")];
        let (view, cx) = view_of(&files, cx);
        cx.simulate_resize(size(px(900.), px(400.)));
        settle(cx, &view, size(px(900.), px(400.)));
        let row = cx
            .debug_bounds("change-unavailable-row-observed.txt")
            .expect("unavailable body renders");
        let text = cx
            .debug_bounds("change-unavailable-observed.txt")
            .expect("unavailable copy renders");
        assert_close(
            f32::from(text.left() - row.left()),
            12.,
            0.5,
            "unavailable horizontal padding",
        );
        assert_close(
            f32::from(text.top() - row.top()),
            14.,
            0.5,
            "unavailable vertical padding",
        );
        assert_eq!(
            UNAVAILABLE_TEXT,
            "Pre-change content wasn't observed for this file, so a diff isn't available."
        );
        assert!(
            cx.debug_bounds("change-pending-observed.txt").is_none(),
            "an unavailable section is never left pending"
        );
        assert!(
            cx.debug_bounds("change-stats-observed.txt").is_none(),
            "unavailable sections carry no stats"
        );
    }

    #[gpui::test]
    fn filename_click_opens_the_file_without_toggling(cx: &mut TestAppContext) {
        use super::Event;
        let files = vec![file("a.txt".into()), file("b.txt".into())];
        let (view, cx) = view_of(&files, cx);
        cx.simulate_resize(size(px(900.), px(600.)));
        settle(cx, &view, size(px(900.), px(600.)));
        let opened = Rc::new(RefCell::new(Vec::<String>::new()));
        let sink = opened.clone();
        view.update(cx, |_, cx| {
            let this = cx.entity();
            cx.subscribe(&this, move |_: &mut ChangesView, _, event: &Event, _| {
                if let Event::Open(path) = event {
                    sink.borrow_mut().push(path.clone());
                }
            })
            .detach();
        });
        let position = cx
            .debug_bounds("change-open-a.txt")
            .expect("filename renders")
            .center();
        cx.simulate_click(position, Modifiers::default());
        assert_eq!(*opened.borrow(), vec!["a.txt".to_string()]);
        assert!(
            !view.read_with(cx, |view, _| view
                .collapsed_sections
                .contains("a.txt")),
            "the filename click opens instead of toggling"
        );
    }

    #[gpui::test]
    fn tree_click_selects_expands_and_scrolls_its_section(cx: &mut TestAppContext) {
        let before = (0..30)
            .map(|index| format!("old line {index}\n"))
            .collect::<String>();
        let after = (0..30)
            .map(|index| format!("new line {index}\n"))
            .collect::<String>();
        let files = vec![changed("a.txt", &before, &after), changed("b.txt", &before, &after)];
        let (view, cx) = view_of(&files, cx);
        cx.simulate_resize(size(px(900.), px(400.)));
        settle(cx, &view, size(px(900.), px(400.)));
        view.update(cx, |view, cx| {
            view.collapsed_sections.insert("b.txt".into());
            view.rebuild();
            view.list.scroll_to(gpui::ListOffset::default());
            cx.notify();
        });
        settle(cx, &view, size(px(900.), px(400.)));
        let position = cx
            .debug_bounds("change-tree-b.txt")
            .expect("b.txt tree row renders")
            .center();
        cx.simulate_click(position, Modifiers::default());
        settle(cx, &view, size(px(900.), px(400.)));
        view.read_with(cx, |view, _| {
            assert_eq!(view.selected.as_deref(), Some("b.txt"));
            assert!(!view.collapsed_sections.contains("b.txt"));
            let header = view
                .rows
                .iter()
                .position(|row| matches!(row, Row::Header(path) if path == "b.txt"))
                .unwrap();
            assert_eq!(
                view.list.logical_scroll_top().item_ix,
                header,
                "the selected section is scrolled to the top"
            );
        });
    }

    #[gpui::test]
    fn large_folded_file_open_and_reopen(cx: &mut TestAppContext) {
        let before = (0..12000).map(|n| format!("<div class=\"row\">Row {n}</div>\n")).collect::<String>();
        let after = before.replace("Row 6000", "Edited");
        let (view, cx) = view_of(&[changed("page.html", &before, &after)], cx);
        let bounds = size(px(900.), px(500.));
        for phase in ["initial", "reopen"] {
            let start = std::time::Instant::now();
            view.update(cx, |view, cx| view.reset_transient(cx));
            for frame in 1..=5 {
                draw_at(cx, &view, bounds);
                if cx.debug_bounds("change-line-page.html-6000").is_some() {
                    eprintln!("{phase} frame {frame}, {:?}", start.elapsed());
                    assert!(frame <= if phase == "initial" { 2 } else { 1 });
                    view.read_with(cx, |view, _| {
                        let diff = &view.diffs["page.html"];
                        assert!(diff.views.borrow().len() < 100);
                        assert!(diff.width.get().is_none());
                    });
                    break;
                }
                assert!(frame < 5);
                cx.run_until_parked();
            }
        }
    }

    #[gpui::test]
    fn git_refresh_discovers_existing_edits_and_drops_a_committed_selection(cx: &mut TestAppContext) {
        let root = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            assert!(std::process::Command::new("git").current_dir(root.path())
                .args(["-c", "user.name=Fixture", "-c", "user.email=test@example.com",
                    "-c", "commit.gpgsign=false", "-c", "core.hooksPath=/dev/null"])
                .args(args).status().unwrap().success());
        };
        git(&["init", "-q"]);
        let file = root.path().join("page.html");
        std::fs::write(&file, "first\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "initial"]);
        std::fs::write(&file, "second\n").unwrap();
        let (view, cx) = cx.add_window_view(|_, cx| {
            ChangesView::new(root.path().to_string_lossy().into_owned(), &[], cx)
        });
        let bounds = size(px(900.), px(500.));
        cx.simulate_resize(bounds);
        view.update(cx, |view, cx| view.warm(cx));
        cx.run_until_parked();
        let start = std::time::Instant::now();
        view.update(cx, |view, cx| {
            view.ensure_index(cx);
            view.reset_transient(cx);
        });
        draw_at(cx, &view, bounds);
        assert!(cx.debug_bounds("change-line-page.html-0").is_some());
        eprintln!("Git warm open frame 1, {:?}", start.elapsed());
        settle(cx, &view, bounds);
        view.update(cx, |view, cx| {
            assert_eq!(view.paths(), ["page.html"]);
            assert_eq!(view.diffs["page.html"].data.additions, 1);
            assert_eq!(view.diffs["page.html"].data.deletions, 1);
            view.reveal("page.html".into(), cx);
        });
        git(&["commit", "-qam", "saved"]);
        view.update(cx, |view, cx| view.refresh_index(cx));
        settle(cx, &view, bounds);
        view.read_with(cx, |view, _| {
            assert!(view.selected.is_none());
            assert!(view.rows.is_empty());
        });
    }

    #[gpui::test]
    fn crisp_tab_isolates_short_diffs_and_all_restores_the_overview(cx: &mut TestAppContext) {
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) { theme::set_shell(vela_core::appearance::Shell::Codex); }
        }
        let _reset = Reset;
        theme::set_shell(vela_core::appearance::Shell::Crisp);
        let files = [changed("a.txt", "first", "one"), changed("b.txt", "second", "two")];
        let (view, cx) = view_of(&files, cx);
        let viewport = size(px(360.), px(650.));
        cx.simulate_resize(viewport);
        view.update(cx, |view, _| view.set_width(360.));
        settle(cx, &view, viewport);
        let b = cx.debug_bounds("change-tab-b.txt").unwrap();
        cx.simulate_click(b.center(), Modifiers::default());
        settle(cx, &view, viewport);
        assert!(cx.debug_bounds("change-section-a.txt").is_none());
        assert!(cx.debug_bounds("change-section-b.txt").is_some());
        view.update(cx, |view, cx| view.receive(&[changed("a.txt", "first", "another")], cx));
        settle(cx, &view, viewport);
        assert!(cx.debug_bounds("change-section-a.txt").is_none());
        let all = cx.debug_bounds("change-all").unwrap();
        cx.simulate_click(all.center(), Modifiers::default());
        settle(cx, &view, viewport);
        assert!(cx.debug_bounds("change-section-a.txt").is_some());
        assert!(cx.debug_bounds("change-section-b.txt").is_some());
    }

    #[gpui::test]
    fn wrap_toggles_every_section(cx: &mut TestAppContext) {
        let long = format!("{}\n", "long source ".repeat(80));
        let files = vec![
            changed("a-long.txt", "before\n", &long),
            changed("b-long.txt", "before\n", &long),
        ];
        let (view, cx) = view_of(&files, cx);
        cx.simulate_resize(size(px(900.), px(400.)));
        settle(cx, &view, size(px(900.), px(400.)));
        let wrap = cx.debug_bounds("change-wrap").unwrap().center();
        cx.simulate_click(wrap, Modifiers::default());
        settle(cx, &view, size(px(900.), px(400.)));
        view.read_with(cx, |view, _| {
            assert!(!view.wrap);
            for path in ["a-long.txt", "b-long.txt"] {
                let handle = view.section_horizontal.get(path).expect("section scroller");
                assert!(
                    handle.max_offset().x > px(1000.),
                    "{path} scrolls horizontally when wrap is off"
                );
            }
        });
    }

    #[gpui::test]
    fn expand_all_label_flips_when_every_section_is_collapsed(cx: &mut TestAppContext) {
        let files = vec![file("a.txt".into()), file("b.txt".into())];
        let (view, cx) = view_of(&files, cx);
        cx.simulate_resize(size(px(900.), px(400.)));
        settle(cx, &view, size(px(900.), px(400.)));
        let collapse = cx.debug_bounds("change-collapse-all").unwrap().center();
        cx.simulate_click(collapse, Modifiers::default());
        settle(cx, &view, size(px(900.), px(400.)));
        view.read_with(cx, |view, _| {
            assert!(view.painted.labels.iter().any(|label| label == "Expand all"));
            assert_eq!(view.collapsed_sections.len(), 2);
        });
        let expand = cx.debug_bounds("change-collapse-all").unwrap().center();
        cx.simulate_click(expand, Modifiers::default());
        settle(cx, &view, size(px(900.), px(400.)));
        assert!(view.read_with(cx, |view, _| view.collapsed_sections.is_empty()));
    }

    #[gpui::test]
    fn reset_transient_matches_source_remount_defaults(cx: &mut TestAppContext) {
        let files = vec![file("src/a.txt".into()), file("src/b.txt".into())];
        let (view, cx) = view_of(&files, cx);
        view.update(cx, |view, cx| {
            view.collapsed_dirs.insert("src".into());
            view.collapsed_sections.insert("src/a.txt".into());
            view.selected = Some("src/a.txt".into());
            view.wrap = false;
            view.unavailable.insert("src/a.txt".into());
            view.list.scroll_to(gpui::ListOffset {
                item_ix: 1,
                offset_in_item: px(0.),
            });
            view.tree_list.scroll_to(gpui::ListOffset {
                item_ix: 1,
                offset_in_item: px(0.),
            });

            view.reset_transient(cx);

            assert!(view.collapsed_dirs.is_empty());
            assert!(view.collapsed_sections.is_empty());
            assert!(view.selected.is_none());
            assert!(view.wrap, "Source remounts with line wrap enabled");
            assert_eq!(view.pending.len() + view.diffs.len(), files.len());
            assert!(view.unavailable.is_empty());
            assert!(view.ordered_selection.is_none());
            assert_eq!(view.list.logical_scroll_top().item_ix, 0);
            assert_eq!(view.tree_list.logical_scroll_top().item_ix, 0);
        });
    }

    #[gpui::test]
    fn large_review_only_diffs_visible_sections_and_tree_reveal_reaches_the_last_file(
        cx: &mut TestAppContext,
    ) {
        let files = (0..1200)
            .map(|index| file(format!("src/file-{index:04}.txt")))
            .collect::<Vec<_>>();
        let (view, cx) = view_of(&files, cx);
        let window = size(px(1000.), px(350.));
        cx.simulate_resize(window);
        settle(cx, &view, window);
        let cached = view.read_with(cx, |view, _| view.diffs.len());
        assert!(
            cached > 0 && cached < 30,
            "opening review computed {cached} diffs for 1200 files"
        );
        assert!(
            view.read_with(cx, |view, _| view.focuses.len()) < 150,
            "tree mounted offscreen controls"
        );
        let sticky_target = "src/file-0600.txt";
        let sticky_line = view.read_with(cx, |view, _| {
            view.rows
                .iter()
                .position(|row| matches!(row, Row::Header(path) if path == sticky_target))
                .expect("target section exists")
        });
        view.update(cx, |view, cx| {
            view.list.scroll_to(gpui::ListOffset {
                item_ix: sticky_line,
                offset_in_item: px(20.),
            });
            cx.notify();
        });
        settle(cx, &view, window);
        assert!(
            cx.debug_bounds("change-sticky-src/file-0600.txt").is_some(),
            "the section header above the viewport must stay visible"
        );
        view.update(cx, |view, cx| view.reveal("src/file-1199.txt".into(), cx));
        settle(cx, &view, window);
        assert!(view.read_with(cx, |view, _| view
            .diffs
            .contains_key("src/file-1199.txt")));
        let position = cx
            .debug_bounds("clear-src/file-1199.txt")
            .expect("last file header must be rendered")
            .center();
        cx.simulate_click(position, Modifiers::default());
        draw_at(cx, &view, window);
        assert!(view.read_with(cx, |view, _| view
            .review
            .get("src/file-1199.txt")
            .is_none()));
        // A subsequent actual event can reintroduce a locally cleared path.
        view.update(cx, |view, cx| {
            view.receive(&[file("src/file-1199.txt".into())], cx)
        });
        assert!(view.read_with(cx, |view, _| view
            .review
            .get("src/file-1199.txt")
            .is_some()));
    }

    #[gpui::test]
    fn wrap_toggle_exposes_real_horizontal_scroll_and_releases_it_when_wrapped(
        cx: &mut TestAppContext,
    ) {
        let mut changed = file("long.txt".into());
        changed.content = Some(format!("\t{}界🌍\n", "long source ".repeat(100)).into());
        let (view, cx) = view_of(&[changed], cx);
        let window = size(px(900.), px(320.));
        cx.simulate_resize(window);
        settle(cx, &view, window);
        let button = cx.debug_bounds("change-wrap").unwrap().center();
        cx.simulate_click(button, Modifiers::default());
        settle(cx, &view, window);
        let handle = view.read_with(cx, |view, _| {
            view.section_horizontal
                .get("long.txt")
                .cloned()
                .expect("section scroller is mounted")
        });
        assert!(
            handle.max_offset().x > px(1000.),
            "long line must be reachable: {:?}",
            handle.max_offset()
        );
        handle.set_offset(point(-handle.max_offset().x, px(0.)));
        draw_at(cx, &view, window);
        assert!(handle.offset().x < px(-1000.));
        cx.simulate_click(button, Modifiers::default());
        settle(cx, &view, window);
        assert_eq!(handle.max_offset().x, px(0.));
        assert_eq!(handle.offset().x, px(0.));
    }

    #[gpui::test]
    fn sections_keep_independent_horizontal_offsets(cx: &mut TestAppContext) {
        let mut first = file("a-long.txt".into());
        first.content = Some(format!("{}\n", "a".repeat(400)).into());
        let mut second = file("b-long.txt".into());
        second.content = Some(format!("{}\n", "b".repeat(400)).into());
        let (view, cx) = view_of(&[first, second], cx);
        let window = size(px(900.), px(500.));
        cx.simulate_resize(window);
        settle(cx, &view, window);
        let wrap = cx.debug_bounds("change-wrap").unwrap().center();
        cx.simulate_click(wrap, Modifiers::default());
        settle(cx, &view, window);
        let (first_handle, second_handle) = view.read_with(cx, |view, _| {
            (
                view.section_horizontal
                    .get("a-long.txt")
                    .cloned()
                    .expect("first section scroller"),
                view.section_horizontal
                    .get("b-long.txt")
                    .cloned()
                    .expect("second section scroller"),
            )
        });
        assert!(first_handle.max_offset().x > px(1000.));
        assert!(second_handle.max_offset().x > px(1000.));
        first_handle.set_offset(point(-first_handle.max_offset().x, px(0.)));
        draw_at(cx, &view, window);
        assert!(first_handle.offset().x < px(-1000.));
        assert_eq!(second_handle.offset().x, px(0.));
        second_handle.set_offset(point(-second_handle.max_offset().x * 0.5, px(0.)));
        draw_at(cx, &view, window);
        assert!(second_handle.offset().x < px(-500.));
        assert!(first_handle.offset().x < px(-1000.));
    }

    #[gpui::test]
    fn collapsed_context_band_matches_reference(cx: &mut TestAppContext) {
        let before = (0..12)
            .map(|index| format!("line {}\n", index + 1))
            .collect::<String>();
        let after = before.replace("line 8\n", "line eight\n");
        let files = vec![changed("src/app.ts", &before, &after)];
        let (view, cx) = view_of(&files, cx);
        let window = size(px(900.), px(500.));
        cx.simulate_resize(window);
        settle(cx, &view, window);

        // Four context lines precede the hunk, so the leading three collapse.
        view.read_with(cx, |view, _| {
            assert_eq!(view.rows[1], Row::Band("src/app.ts".into(), 0));
            assert_eq!(view.hidden_lines("src/app.ts", 0), 3);
            assert_eq!(band_label(3), "3 unmodified lines");
        });
        let band = cx
            .debug_bounds("change-band-src/app.ts-0")
            .expect("collapsed context band renders");
        assert_close(f32::from(band.size.height), BAND_HEIGHT, 0.5, "band height");
        let label = cx
            .debug_bounds("change-band-label-src/app.ts-0")
            .expect("band label renders");
        let char_width = view.read_with(cx, |view, _| f32::from(view.char_width));
        assert_close(
            f32::from(label.left() - band.left()),
            BAND_CHEVRON_COLUMN,
            1.,
            "band chevron column",
        );
        let text = shaped_width_with(cx, "3 unmodified lines", 12., theme::ui_font());
        assert_close(
            f32::from(label.size.width) - char_width,
            text,
            1.,
            "band label metrics",
        );
        let theme = Theme::default();
        view.read_with(cx, |view, _| {
            assert!(
                view.painted
                    .bands
                    .iter()
                    .any(|(copy, color)| copy == "3 unmodified lines"
                        && *color == number_color(LineKind::Equal, &theme)),
                "the band uses the reference numbering colour"
            );
        });

        // Expanding reveals the lines adjacent to the hunk and drops the band.
        let position = band.center();
        cx.simulate_click(position, Modifiers::default());
        settle(cx, &view, window);
        assert!(cx.debug_bounds("change-band-src/app.ts-0").is_none());
        view.read_with(cx, |view, _| {
            assert_eq!(view.rows[1], Row::Line("src/app.ts".into(), 0));
            assert_eq!(view.rows[2], Row::Line("src/app.ts".into(), 1));
            assert_eq!(view.rows[3], Row::Line("src/app.ts".into(), 2));
            assert_eq!(view.hidden_lines("src/app.ts", 0), 0);
        });
    }

    #[gpui::test]
    fn one_line_context_regions_stay_visible_without_a_band(cx: &mut TestAppContext) {
        let before = (0..6)
            .map(|index| format!("line {}\n", index + 1))
            .collect::<String>();
        let after = before.replace("line 6\n", "line six\n");
        let files = vec![changed("a.txt", &before, &after)];
        let (view, cx) = view_of(&files, cx);
        let window = size(px(900.), px(400.));
        cx.simulate_resize(window);
        settle(cx, &view, window);
        assert!(cx.debug_bounds("change-band-a.txt-0").is_none());
        view.read_with(cx, |view, _| {
            assert_eq!(view.rows[1], Row::Line("a.txt".into(), 0));
        });
    }

    #[gpui::test]
    fn trailing_band_expands_from_the_change_outward(cx: &mut TestAppContext) {
        let before = (0..30)
            .map(|index| format!("line {}\n", index + 1))
            .collect::<String>();
        let after = before.replace("line 2\n", "line two\n");
        let files = vec![changed("a.txt", &before, &after)];
        let (view, cx) = view_of(&files, cx);
        let window = size(px(900.), px(500.));
        cx.simulate_resize(window);
        settle(cx, &view, window);
        view.read_with(cx, |view, _| {
            assert_eq!(view.hidden_lines("a.txt", 0), 24);
            assert!(matches!(
                view.rows.last(),
                Some(Row::Band(path, 0)) if path == "a.txt"
            ));
        });
        let band = cx.debug_bounds("change-band-a.txt-0").expect("trailing band");
        cx.simulate_click(band.center(), Modifiers::default());
        settle(cx, &view, window);
        view.read_with(cx, |view, _| {
            assert_eq!(view.hidden_lines("a.txt", 0), 4);
            assert_eq!(band_label(4), "4 unmodified lines");
        });
    }

    #[gpui::test]
    fn scrollbar_gutter_reserves_the_reference_width(cx: &mut TestAppContext) {
        let files = vec![file("a.txt".into())];
        let (view, cx) = view_of(&files, cx);
        let window = size(px(900.), px(500.));
        cx.simulate_resize(window);
        settle(cx, &view, window);
        let pane = cx.debug_bounds("changes-diffs").expect("diff column renders");
        let header = cx
            .debug_bounds("change-section-a.txt")
            .expect("header renders");
        assert_close(
            f32::from(pane.right() - header.right()),
            SCROLLBAR_GUTTER,
            1.,
            "reserved scrollbar gutter",
        );
    }

    #[test]
    fn grouped_line_numbers_use_one_reference_column() {
        let diff = vela_engine::changes::line_diff("a\nb\nc\n", "x\na\nb\nc\n");
        let added = &diff.lines[0];
        assert_eq!(added.kind, LineKind::Added);
        assert_eq!(line_number(added), Some(1));
        let context = &diff.lines[1];
        assert_eq!(context.kind, LineKind::Equal);
        assert_eq!(context.old, Some(1));
        assert_eq!(context.new, Some(2));
        assert_eq!(line_number(context), Some(2), "context shows the new number");
        let removed = vela_engine::changes::line_diff("a\nb\n", "a\n");
        let deleted = &removed.lines[1];
        assert_eq!(deleted.kind, LineKind::Removed);
        assert_eq!(line_number(deleted), Some(2), "deletions show the old number");
    }

    #[gpui::test]
    fn drag_selection_copies_only_the_selected_characters(cx: &mut TestAppContext) {
        let mut changed = file("select.txt".into());
        changed.baseline = Baseline::Known {
            content: "abcXYZ\n".into(),
            existed: true,
        };
        changed.content = Some("abcdef\n".into());
        let (view, cx) = view_of(&[changed], cx);
        let window = size(px(900.), px(320.));
        cx.simulate_resize(window);
        settle(cx, &view, window);
        let added_line = view.read_with(cx, |view, _| {
            let diff = &view.diffs["select.txt"];
            view.rows
                .iter()
                .find_map(|row| match row {
                    Row::Line(path, line) if path == "select.txt" => {
                        (diff.data.lines[*line].kind == LineKind::Added).then_some(*line)
                    }
                    _ => None,
                })
                .expect("added line is present")
        });
        let selector: &'static str =
            Box::leak(format!("change-line-content-select.txt-{added_line}").into_boxed_str());
        let content = cx.debug_bounds(selector).expect("line content is rendered");
        let char_width = view.read_with(cx, |view, _| view.char_width);
        let pad = view.read_with(cx, |view, _| view.content_pad);
        let y = content.center().y;
        let start = point(content.left() + pad + char_width * 1.2, y);
        let end = point(content.left() + pad + char_width * 4.2, y);
        cx.simulate_event(gpui::MouseDownEvent {
            position: start,
            button: MouseButton::Left,
            click_count: 1,
            ..Default::default()
        });
        draw_at(cx, &view, window);
        cx.simulate_event(gpui::MouseMoveEvent {
            position: end,
            pressed_button: Some(MouseButton::Left),
            ..Default::default()
        });
        draw_at(cx, &view, window);
        cx.simulate_event(gpui::MouseUpEvent {
            position: end,
            button: MouseButton::Left,
            ..Default::default()
        });
        draw_at(cx, &view, window);
        assert_eq!(
            view.read_with(cx, |view, _| view.selection_text()),
            Some("bcd".into())
        );
        assert!(
            cx.debug_bounds("change-copy-selection").is_none(),
            "the toolbar never grows a Copy action"
        );
    }

    #[gpui::test]
    fn stale_diff_jobs_cannot_replace_newer_file_state_and_controls_clear_without_mutating_content(
        cx: &mut TestAppContext,
    ) {
        let seed = vec![file("a.txt".into())];
        let (view, cx) = view_of(&seed, cx);
        view.update(cx, |view, cx| {
            view.compute("a.txt".into(), cx);
            let mut next = file("a.txt".into());
            next.content = Some("newer\nsecond\n".into());
            view.receive(&[next], cx);
            view.compute("a.txt".into(), cx);
        });
        cx.run_until_parked();
        assert_eq!(
            view.read_with(cx, |view, _| view.diffs["a.txt"].data.additions),
            2
        );
        let window = size(px(900.), px(400.));
        cx.simulate_resize(window);
        settle(cx, &view, window);
        let collapse = cx.debug_bounds("change-collapse-all").unwrap().center();
        cx.simulate_click(collapse, Modifiers::default());
        draw_at(cx, &view, window);
        assert!(view.read_with(cx, |view, _| {
            view.rows.iter().all(|row| matches!(row, Row::Header(_)))
        }));
        let wrap = cx.debug_bounds("change-wrap").unwrap().center();
        cx.simulate_click(wrap, Modifiers::default());
        draw_at(cx, &view, window);
        assert!(!view.read_with(cx, |view, _| view.wrap));
        let clear = cx.debug_bounds("change-clear-all").unwrap().center();
        cx.simulate_click(clear, Modifiers::default());
        draw_at(cx, &view, window);
        assert!(view.read_with(cx, |view, _| view
            .review
            .files()
            .next()
            .is_none()));
        assert_eq!(seed[0].content.as_deref(), Some("after\n"));
    }

    #[test]
    fn diff_eof_marker_only_applies_to_lines_without_trailing_newline() {
        assert!(missing_final_newline("last line"));
        assert!(missing_final_newline("last line\r"));
        assert!(!missing_final_newline("line\n"));
        assert!(!missing_final_newline("line\r\n"));
        assert!(!missing_final_newline(""));
    }

    #[test]
    fn sticky_header_follows_the_section_above_the_viewport() {
        let rows = vec![
            Row::Header("a.txt".into()),
            Row::Line("a.txt".into(), 0),
            Row::Pending("b.txt".into()),
            Row::Header("b.txt".into()),
            Row::Line("b.txt".into(), 0),
        ];
        assert_eq!(ChangesView::sticky_index_for(&rows, 0, px(0.)), None);
        assert_eq!(
            ChangesView::sticky_index_for(&rows, 0, px(2.)),
            Some(0),
            "a partially scrolled header stays pinned"
        );
        assert_eq!(ChangesView::sticky_index_for(&rows, 1, px(0.)), Some(0));
        assert_eq!(ChangesView::sticky_index_for(&rows, 2, px(0.)), Some(0));
        assert_eq!(ChangesView::sticky_index_for(&rows, 3, px(0.)), None);
        assert_eq!(ChangesView::sticky_index_for(&rows, 4, px(0.)), Some(3));
        assert_eq!(ChangesView::sticky_index_for(&[], 0, px(0.)), None);
    }

    #[gpui::test]
    fn changes_tree_and_headers_paint_the_reference_file_glyphs(cx: &mut TestAppContext) {
        let files = vec![
            changed("src/app.ts", "a\nb\nc\nd\n", "a\nb\nX\nd\n"),
            changed(
                "docs/notes.md",
                "one\ntwo\nthree\nfour\n",
                "one\ntwo\nT\nfour\n",
            ),
        ];
        let (view, cx) = view_of(&files, cx);
        let window = size(px(900.), px(400.));
        cx.simulate_resize(window);
        settle(cx, &view, window);
        let theme = Theme::default();
        let icons = view.read_with(cx, |view, _| view.painted.icons.clone());
        assert!(
            icons.contains(&("file-tabs/code.svg".into(), TREE_GLYPH, theme.text)),
            "the tree paints the reference TypeScript sheet glyph in the row ink: {icons:?}"
        );
        assert!(
            icons.contains(&("file-tabs/markdown.svg".into(), TREE_GLYPH, theme.text)),
            "the tree paints the reference Markdown sheet glyph: {icons:?}"
        );
        assert!(
            icons.contains(&("file-tabs/code.svg".into(), HEADER_GLYPH, theme.text)),
            "the section header paints the 15px TypeScript glyph: {icons:?}"
        );
        assert!(
            icons.contains(&("file-tabs/markdown.svg".into(), HEADER_GLYPH, theme.text)),
            "the section header paints the 15px Markdown glyph: {icons:?}"
        );
        assert!(
            icons
                .iter()
                .all(|(path, _, _)| path.starts_with("file-tabs/")),
            "the Changes screen never falls back to a language logo: {icons:?}"
        );
        assert!(
            view.read_with(cx, |view, _| view
                .painted
                .labels
                .iter()
                .all(|label| label != "TS")),
            "no letter badge is painted in place of the file glyph"
        );

        // The active row hands its accent ink to the glyph, matching
        // `currentColor` in the reference.
        let row = cx
            .debug_bounds("change-tree-src/app.ts")
            .expect("app.ts tree row");
        cx.simulate_click(row.center(), Modifiers::default());
        settle(cx, &view, window);
        let icons = view.read_with(cx, |view, _| view.painted.icons.clone());
        assert!(
            icons.contains(&(
                "file-tabs/code.svg".into(),
                TREE_GLYPH,
                accent_hover(&theme)
            )),
            "the selected tree row tints its file glyph with the row colour: {icons:?}"
        );
    }

    #[gpui::test]
    fn updates_keep_the_diff_scroll_anchor_instead_of_jumping_to_a_section(
        cx: &mut TestAppContext,
    ) {
        let before = (0..60)
            .map(|index| format!("old line {index}\n"))
            .collect::<String>();
        let after = (0..60)
            .map(|index| format!("new line {index}\n"))
            .collect::<String>();
        let files = vec![
            changed("a.txt", &before, &after),
            changed("b.txt", &before, &after),
        ];
        let (view, cx) = view_of(&files, cx);
        let window = size(px(900.), px(400.));
        cx.simulate_resize(window);
        settle(cx, &view, window);
        let target = view.read_with(cx, |view, _| {
            view.rows
                .iter()
                .position(
                    |row| matches!(row, Row::Line(path, line) if path == "a.txt" && *line == 10),
                )
                .expect("anchored diff line")
        });
        view.update(cx, |view, _| {
            view.list.scroll_to(gpui::ListOffset {
                item_ix: target,
                offset_in_item: px(6.),
            });
        });
        settle(cx, &view, window);
        let start = view.read_with(cx, |view, _| view.list.logical_scroll_top());
        assert_eq!(start.item_ix, target, "the list honours an explicit anchor");
        let anchored = view.read_with(cx, |view, _| view.rows.get(target).cloned());
        assert!(matches!(anchored, Some(Row::Line(ref path, 10)) if path == "a.txt"));

        // A brand-new change arrives while the user is mid-file.
        view.update(cx, |view, cx| {
            view.receive(&[changed("z/added.ts", "before\n", "after\n")], cx)
        });
        settle(cx, &view, window);
        let settled = view.read_with(cx, |view, _| view.list.logical_scroll_top());
        assert_eq!(
            settled.item_ix, start.item_ix,
            "a new change must not move the diff scroll anchor"
        );
        assert_eq!(settled.offset_in_item, start.offset_in_item);
        assert_eq!(
            view.read_with(cx, |view, _| view.rows.get(settled.item_ix).cloned()),
            anchored,
            "the same diff line stays under the viewport top"
        );

        // An edit to the file the user is reading keeps the anchor too: the
        // stale rows stay mounted until the replacement diff lands.
        let mut edited = files[0].clone();
        edited.content = Some(
            (0..60)
                .map(|index| format!("edited line {index}\n"))
                .collect::<String>()
                .into(),
        );
        view.update(cx, |view, cx| {
            view.receive(std::slice::from_ref(&edited), cx)
        });
        settle(cx, &view, window);
        let settled = view.read_with(cx, |view, _| view.list.logical_scroll_top());
        assert_eq!(
            settled.item_ix, start.item_ix,
            "an edit must not yank the list to the edited section header"
        );
        assert!(
            matches!(
                view.read_with(cx, |view, _| view.rows.get(settled.item_ix).cloned()),
                Some(Row::Line(ref path, _)) if path == "a.txt"
            ),
            "the viewport top stays inside the anchored section"
        );
    }

    #[gpui::test]
    fn hovering_a_diff_row_tints_it_and_darkens_the_band_chevron(cx: &mut TestAppContext) {
        let before = (1..=20)
            .map(|index| format!("line {index}\n"))
            .collect::<String>();
        let after = before.replace("line 19\n", "line nineteen\n");
        let (view, cx) = view_of(&[changed("a.txt", &before, &after)], cx);
        let window = size(px(900.), px(400.));
        cx.simulate_resize(window);
        settle(cx, &view, window);
        let theme = Theme::default();
        let band = cx
            .debug_bounds("change-band-a.txt-0")
            .expect("the unchanged head collapses into a band");
        assert_eq!(
            view.read_with(cx, |view, _| view.painted.chevrons.clone()),
            vec![("a.txt-0".to_string(), number_color(LineKind::Equal, &theme))],
            "the band chevron starts faint"
        );
        cx.simulate_mouse_move(band.center(), None, Modifiers::default());
        settle(cx, &view, window);
        assert_eq!(
            view.read_with(cx, |view, _| view.hovered_band.clone()),
            Some(("a.txt".to_string(), 0)),
            "hovering the band is tracked"
        );
        assert_eq!(
            view.read_with(cx, |view, _| view.painted.chevrons.clone()),
            vec![("a.txt-0".to_string(), theme.text)],
            "the band chevron darkens under the pointer"
        );
        assert_eq!(
            cx.debug_bounds("change-band-a.txt-0")
                .expect("band stays mounted")
                .size,
            band.size,
            "the chevron hover state causes no layout shift"
        );

        let context = view.read_with(cx, |view, _| {
            let diff = &view.diffs["a.txt"];
            view.rows
                .iter()
                .find_map(|row| match row {
                    Row::Line(path, line)
                        if path == "a.txt" && diff.data.lines[*line].kind == LineKind::Equal =>
                    {
                        Some(*line)
                    }
                    _ => None,
                })
                .expect("a context line is rendered")
        });
        let selector = leak(format!("change-line-content-a.txt-{context}"));
        let line = cx.debug_bounds(selector).expect("context line renders");
        let hover = mix(theme.text, theme.editor, BG_HOVER_WEIGHT);
        cx.simulate_mouse_move(line.center(), None, Modifiers::default());
        settle(cx, &view, window);
        let painted = view.read_with(cx, |view, _| view.painted.rows.clone());
        assert!(
            painted
                .iter()
                .any(|(kind, color)| *kind == LineKind::Equal && *color == hover),
            "the hovered context row is tinted with the theme hover token: {painted:?}"
        );
        assert_eq!(
            cx.debug_bounds(selector).expect("line stays mounted").size,
            line.size,
            "the row tint is a background only: no layout shift"
        );
        assert_eq!(
            view.read_with(cx, |view, _| view.hovered_band.clone()),
            None,
            "leaving the band clears its chevron state"
        );
    }
}
