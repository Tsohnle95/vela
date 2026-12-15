//! Fractional inline layout for Markdown prose and codespans. Syntax stays in Markdown;
//! this element only shapes, wraps and paints the resulting styled text.
use gpui::{
    App, AvailableSpace, BorderStyle, Bounds, CursorStyle, Edges, Element, ElementId,
    GlobalElementId, Hitbox, HitboxBehavior, InspectorElementId, LayoutId, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, Point, Rgba, ShapedLine, SharedString,
    Size, Style, TextAlign, TextRun, Window, fill, point, prelude::*, px, quad, size,
    transparent_black,
};
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    ops::Range,
    rc::Rc,
    time::{Duration, Instant},
};
use unicode_segmentation::UnicodeSegmentation;

/// A selection gesture reported by an inline flow. `text` accompanies the
/// initial press so the owner can copy exactly the rendered characters.
#[derive(Clone)]
pub(crate) enum SelectionChange {
    Start {
        index: usize,
        text: SharedString,
        click_count: usize,
        shift: bool,
    },
    Extend {
        index: usize,
    },
    End,
}

pub(crate) type SelectionHandler = Rc<dyn Fn(SelectionChange, &mut Window, &mut App)>;

/// Optional browser-style text selection for a single inline flow. `drag` is
/// shared by every flow in one user document so a drag can cross segments.
#[derive(Clone)]
pub(crate) struct SelectionBinding {
    pub range: Option<Range<usize>>,
    pub fill: Rgba,
    pub drag: Rc<Cell<bool>>,
    pub on_change: SelectionHandler,
}

pub(super) struct InlineFlow {
    id: SharedString,
    text: SharedString,
    runs: Vec<TextRun>,
    code: Vec<Range<usize>>,
    links: Vec<(Range<usize>, String)>,
    code_background: Rgba,
    selection: Option<SelectionBinding>,
    stream_fade: Option<bool>,
    previous_text: Option<SharedString>,
}
impl InlineFlow {
    pub fn new(
        id: SharedString,
        text: SharedString,
        runs: Vec<TextRun>,
        code: Vec<Range<usize>>,
        links: Vec<(Range<usize>, String)>,
        code_background: Rgba,
        selection: Option<SelectionBinding>,
    ) -> Self {
        Self {
            id,
            text,
            runs,
            code,
            links,
            code_background,
            selection,
            stream_fade: None,
            previous_text: None,
        }
    }

    pub(super) fn with_stream_fade(mut self, streaming: Option<bool>) -> Self {
        self.stream_fade = streaming;
        self
    }
}

/// Map a window-space pointer to the nearest byte boundary in the flow text.
fn index_at(
    layout: &FlowLayout,
    text: &str,
    bounds: Bounds<Pixels>,
    position: Point<Pixels>,
) -> usize {
    if layout.placed.is_empty() {
        return 0;
    }
    let local_y = position.y - bounds.origin.y;
    let line_height = layout.line_height.max(px(1.));
    let last_row = layout
        .placed
        .iter()
        .map(|piece| piece.row)
        .max()
        .unwrap_or(0);
    if local_y >= line_height * (last_row + 1) as f32 {
        return text.len();
    }
    if local_y < px(0.) {
        return 0;
    }
    let row = (f32::from(local_y) / f32::from(line_height)).floor() as usize;
    let mut pieces = layout
        .placed
        .iter()
        .filter(|piece| piece.row == row)
        .peekable();
    let Some(first) = pieces.peek().copied() else {
        // An empty visual row: snap to the first piece that follows it.
        return layout
            .placed
            .iter()
            .find(|piece| piece.row > row)
            .map_or(text.len(), |piece| piece.piece.range.start);
    };
    let local_x = position.x - bounds.origin.x;
    if local_x <= first.position.x + first.piece.left {
        return first.piece.range.start;
    }
    let mut last: Option<&Placed> = None;
    for piece in pieces {
        let text_x = piece.position.x + piece.piece.left;
        if local_x <= text_x + piece.piece.line.width() {
            let index = piece
                .piece
                .line
                .closest_index_for_x((local_x - text_x).max(px(0.)));
            return (piece.piece.range.start + index).min(piece.piece.range.end);
        }
        last = Some(piece);
    }
    last.map_or(0, |piece| piece.piece.range.end)
}

fn paint_selection(
    selection: &SelectionBinding,
    layout: &FlowLayout,
    bounds: Bounds<Pixels>,
    window: &mut Window,
) {
    let Some(range) = &selection.range else {
        return;
    };
    if range.is_empty() {
        return;
    }
    for placed in &layout.placed {
        let start = range.start.max(placed.piece.range.start);
        let end = range.end.min(placed.piece.range.end);
        if start >= end {
            continue;
        }
        let left = placed
            .piece
            .line
            .x_for_index(start - placed.piece.range.start);
        let right = placed
            .piece
            .line
            .x_for_index(end - placed.piece.range.start);
        if right <= left {
            continue;
        }
        let origin = bounds.origin + placed.position + point(placed.piece.left, px(0.));
        window.paint_quad(fill(
            Bounds::new(
                point(origin.x + left, bounds.origin.y + placed.position.y),
                size(right - left, layout.line_height),
            ),
            selection.fill,
        ));
    }
}
const CODE_PAD: Pixels = px(5.);

#[derive(Clone)]
struct Piece {
    // GPUI's shaped line embeds a large decoration buffer. Layout positions
    // and reused prefix atoms all share the one shaped result.
    line: Rc<ShapedLine>,
    run: Rc<TextRun>,
    range: Range<usize>,
    code: Option<usize>,
    left: Pixels,
    right: Pixels,
}
impl Piece {
    fn width(&self) -> Pixels {
        self.left + self.line.width() + self.right
    }

    fn space(&self) -> bool {
        self.line.text.bytes().all(|byte| matches!(byte, b' ' | b'\t' | b'\r'))
    }

    fn edge_pad(&self) -> Pixels {
        if self.code.is_some() { CODE_PAD } else { px(0.) }
    }
}
#[derive(Clone)]
struct Atom {
    source: Range<usize>,
    pieces: Rc<[Piece]>,
    newline: bool,
}
#[derive(Clone)]
struct Placed {
    piece: Piece,
    position: Point<Pixels>,
    row: usize,
}
#[derive(Default, Clone)]
pub(super) struct FlowLayout {
    placed: Vec<Placed>,
    size: Size<Pixels>,
    baseline: Pixels,
    line_height: Pixels,
}
#[derive(Default)]
struct LinkState {
    down: Rc<Cell<Option<usize>>>,
}

// In the desktop recording short spans brighten together over ~16 frames
// at 120 Hz. Only split unusually large publications, never queue ordinary
// token deltas behind earlier animation frames.
const FADE_DURATION: Duration = Duration::from_millis(133);
const BURST_STEP: Duration = Duration::from_millis(40);
const BURST_STEPS: usize = 3;
const SPAN_CHARS: usize = 20;

#[derive(Default)]
struct StreamFade {
    source: SharedString,
    /// Each range ends at the next range's start, or at the end of source.
    starts: Vec<(usize, Instant)>,
}

impl StreamFade {
    fn update(&mut self, source: &SharedString, now: Instant) {
        self.starts.retain(|&(_, start)| now < start + FADE_DURATION);
        if self.source == *source {
            return;
        }
        let Some(tail) = source.strip_prefix(self.source.as_ref()) else {
            // A corrected snapshot or Markdown reinterpretation is authoritative.
            self.starts.clear();
            self.source = source.clone();
            return;
        };
        let offset = self.source.len();
        let start = self.starts.last().map_or(now, |&(_, at)| at.max(now));
        self.starts.push((offset, start));
        // Bound both work and latency even if a provider publishes a whole
        // paragraph at once. Keep each grapheme cluster on one clock.
        let steps = tail.graphemes(true).take(SPAN_CHARS * BURST_STEPS + 1)
            .count().saturating_sub(1) / SPAN_CHARS;
        if steps > 0 {
            let latest = now + BURST_STEP * BURST_STEPS as u32;
            let interval = BURST_STEP.min((latest - start) / steps as u32);
            let mut breaks = tail.grapheme_indices(true);
            for slot in 1..=steps {
                let target = tail.len() * slot / (steps + 1);
                if let Some((index, _)) = breaks.find(|&(i, _)| i >= target) {
                    self.starts.push((offset + index, start + interval * slot as u32));
                }
            }
        }
        self.source = source.clone();
    }

    fn opacity(&self, offset: usize, now: Instant) -> f32 {
        let index = self.starts.partition_point(|&(start, _)| start <= offset);
        let Some(&(_, start)) = index.checked_sub(1).and_then(|i| self.starts.get(i)) else {
            return 1.;
        };
        (now.saturating_duration_since(start).as_secs_f32() / FADE_DURATION.as_secs_f32()).min(1.)
    }

    fn affects(&self, piece: &Piece) -> bool {
        self.starts.first().is_some_and(|&(start, _)| piece.range.end > start)
    }
}

#[test]
fn streamed_spans_fade_together_and_keep_partial_word_arrivals() {
    let now = Instant::now();
    let mut fade = StreamFade::default();
    fade.update(&"The first vis".into(), now);
    let later = now + Duration::from_millis(67);
    fade.update(&"The first visual".into(), later);
    assert!((fade.opacity(0, later) - 0.5).abs() < 0.01);
    assert_eq!(fade.opacity(0, later), fade.opacity(12, later));
    assert_eq!(fade.opacity(13, later), 0.);
    fade.update(&"The first visual".into(), now + FADE_DURATION);
    assert_eq!(fade.opacity(0, now + FADE_DURATION), 1.);
    assert!(fade.opacity(13, now + FADE_DURATION) < 1.);
    fade.update(&"Corrected".into(), now + FADE_DURATION);
    assert!(fade.starts.is_empty());
}

#[test]
fn large_unicode_bursts_catch_up_without_replaying_the_prefix() {
    let now = Instant::now();
    let mut fade = StreamFade::default();
    fade.update(&"Already visible ".into(), now);
    let later = now + Duration::from_secs(1);
    let text: SharedString = format!("Already visible {}", "👩🏽‍💻e\u{301} ".repeat(200)).into();
    fade.update(&text, later);
    assert_eq!(fade.opacity(0, later), 1.);
    assert_eq!(fade.starts.len(), BURST_STEPS + 1);
    for &(at, _) in &fade.starts {
        assert!(text.grapheme_indices(true).any(|(i, _)| i == at));
    }
    let halfway = later + BURST_STEP * 2;
    assert!(fade.opacity(16, halfway) > 0.);
    assert_eq!(fade.opacity(text.len() - 1, halfway), 0.);
    let settled = later + BURST_STEP * BURST_STEPS as u32 + FADE_DURATION;
    fade.update(&text, settled);
    assert!(fade.starts.is_empty());
    assert_eq!(fade.opacity(text.len() - 1, settled), 1.);
}

#[test]
fn unchanged_style_extends_through_a_growing_text_run() {
    let old = TextRun { len: 12, ..Default::default() };
    let mut next = TextRun { len: 21, ..old.clone() };
    assert_eq!(shared_style_prefix(std::slice::from_ref(&next), std::slice::from_ref(&old)), 12);
    next.color = gpui::red();
    assert_eq!(shared_style_prefix(&[next], &[old]), 0);
}

fn pieces(
    text: &str,
    runs: &[TextRun],
    run_ends: &[usize],
    codes: &[Range<usize>],
    range: Range<usize>,
    font_size: Pixels,
    window: &Window,
) -> Vec<Piece> {
    let mut result = Vec::new();
    if range.is_empty() {
        return result;
    }
    let first_run = run_ends.partition_point(|end| *end <= range.start);
    let mut offset = first_run.checked_sub(1).map_or(0, |index| run_ends[index]);
    for (run, &run_end) in runs[first_run..].iter().zip(&run_ends[first_run..]) {
        if offset >= range.end {
            break;
        }
        let start = range.start.max(offset);
        let end = range.end.min(run_end);
        offset = run_end;
        if start >= end {
            continue;
        }
        let index = codes.partition_point(|code| code.end <= start);
        let code = codes.get(index)
            .filter(|code| code.start <= start && end <= code.end)
            .map(|_| index);
        let mut run = run.clone();
        run.len = end - start;
        run.background_color = None;
        let line = window.text_system().shape_line(
            SharedString::from(text[start..end].to_owned()),
            if code.is_some() {
                font_size * 0.875
            } else {
                font_size
            },
            std::slice::from_ref(&run),
            None,
        );
        result.push(Piece {
            line: Rc::new(line),
            run: Rc::new(run),
            range: start..end,
            code,
            left: if code.is_some_and(|index| codes[index].start == start) {
                CODE_PAD
            } else {
                px(0.)
            },
            right: if code.is_some_and(|index| codes[index].end == end) {
                CODE_PAD
            } else {
                px(0.)
            },
        });
    }
    result
}

fn run_ends(runs: &[TextRun]) -> Vec<usize> {
    runs.iter().scan(0, |end, run| {
        *end += run.len;
        Some(*end)
    }).collect()
}

fn shared_style_prefix(runs: &[TextRun], previous: &[TextRun]) -> usize {
    let mut bytes = 0;
    for (current, old) in runs.iter().zip(previous) {
        if current == old {
            bytes += current.len;
            continue;
        }
        let mut overlap = current.clone();
        overlap.len = old.len;
        if overlap == *old {
            bytes += current.len.min(old.len);
        }
        break;
    }
    bytes
}

/// Growing a code span can move its trailing padding. All complete atoms
/// strictly before that edge still have identical metrics and code indices.
fn shared_code_prefix(current: &[Range<usize>], previous: &[Range<usize>]) -> usize {
    let common = current.iter().zip(previous).take_while(|(a, b)| a == b).count();
    match (current.get(common), previous.get(common)) {
        (Some(a), Some(b)) if a.start == b.start => a.end.min(b.end).saturating_sub(1),
        (Some(a), Some(b)) => a.start.min(b.start),
        (Some(a), None) | (None, Some(a)) => a.start,
        (None, None) => usize::MAX,
    }
}

fn atoms(
    text: &str,
    runs: &[TextRun],
    run_ends: &[usize],
    codes: &[Range<usize>],
    font_size: Pixels,
    window: &Window,
    previous: Option<&FlowInput>,
) -> Vec<Atom> {
    // Markdown can revise an unclosed style or a Unicode break as text
    // arrives. Reuse shapes only for identical styled bytes with the same
    // actual break range, after running the line breaker on the new source.
    let previous = previous.filter(|prior| {
        prior.font_size == font_size && text.starts_with(prior.text.as_ref())
    });
    let shared = previous.map_or(0, |prior| {
        shared_style_prefix(runs, &prior.runs).min(shared_code_prefix(codes, &prior.code))
    });
    let mut start = 0;
    unicode_linebreak::linebreaks(text)
        .enumerate()
        .map(|(index, (end, _))| {
            let source = start..end;
            if end <= shared
                && let Some(atom) = previous.and_then(|prior| prior.atoms.get(index))
                && atom.source == source
            {
                start = end;
                return atom.clone();
            }
            let newline = text[start..end].ends_with('\n');
            let content_end = if newline { end - 1 } else { end };
            // Break spaces do not make a fitting word overflow its line.
            // Keep them separate so a boundary space can be discarded without
            // splitting the word or moving it with its inline-code padding.
            let trimmed = start
                + text[start..content_end]
                    .trim_end_matches([' ', '\t', '\r'])
                    .len();
            let mut shaped = pieces(text, runs, run_ends, codes, start..trimmed, font_size, window);
            shaped.extend(pieces(
                text,
                runs,
                run_ends,
                codes,
                trimmed..content_end,
                font_size,
                window,
            ));
            let atom = Atom {
                source,
                pieces: shaped.into(),
                newline,
            };
            start = end;
            atom
        })
        .collect()
}
struct FlowInput {
    text: SharedString,
    runs: Vec<TextRun>,
    run_ends: Vec<usize>,
    code: Vec<Range<usize>>,
    atoms: Vec<Atom>,
    font_size: Pixels,
    line_height: Pixels,
    baseline: Pixels,
}

// Rows can be redrawn by the caret, header indicators, or another panel's
// stream. Reuse unchanged geometry without retaining any selection or handlers.
#[derive(Default)]
struct FlowCache {
    entries: HashMap<(gpui::WindowId, GlobalElementId), (u64, Rc<CachedFlow>)>,
    clock: u64,
    weight: usize,
}
#[derive(Default)]
struct FlowCacheStore(RefCell<FlowCache>);
impl gpui::Global for FlowCacheStore {}

type WidthLayout = Option<(Pixels, Rc<FlowLayout>)>;

struct CachedFlow {
    input: FlowInput,
    base_run: TextRun,
    scale: f32,
    width: Pixels,
    weight: usize,
    layouts: RefCell<[WidthLayout; 2]>,
}

impl CachedFlow {
    fn matches(&self, element: &InlineFlow, base_run: &TextRun, font: Pixels, line: Pixels, scale: f32) -> bool {
        self.input.text == element.text
            && self.input.runs == element.runs
            && self.input.code == element.code
            && self.input.font_size == font
            && self.input.line_height == line
            && self.base_run == *base_run
            && self.scale == scale
    }
}
impl FlowInput {
    #[cfg(test)]
    fn new(
        text: &SharedString,
        runs: &[TextRun],
        code: &[Range<usize>],
        font_size: Pixels,
        line_height: Pixels,
        baseline: Pixels,
        window: &Window,
    ) -> Self {
        Self::refresh(text, runs, code, (font_size, line_height, baseline), window, None)
    }

    fn refresh(
        text: &SharedString,
        runs: &[TextRun],
        code: &[Range<usize>],
        (font_size, line_height, baseline): (Pixels, Pixels, Pixels),
        window: &Window,
        previous: Option<&Self>,
    ) -> Self {
        let ends = run_ends(runs);
        debug_assert!(code.windows(2).all(|pair| pair[0].end <= pair[1].start));
        let atoms = atoms(text, runs, &ends, code, font_size, window, previous);
        Self {
            text: text.clone(),
            runs: runs.to_vec(),
            run_ends: ends,
            code: code.to_vec(),
            atoms,
            font_size,
            line_height,
            baseline,
        }
    }
}
fn intrinsic_width(input: &FlowInput) -> Pixels {
    let (mut advance, mut ink_end, mut maximum) = (px(0.), px(0.), px(0.));
    for atom in &input.atoms {
        for piece in atom.pieces.iter() {
            advance += piece.width();
            if piece.code.is_some()
                || input.text[piece.range.clone()]
                    .chars()
                    .any(|ch| !ch.is_whitespace())
            {
                ink_end = advance;
            }
        }
        if atom.newline {
            maximum = maximum.max(ink_end);
            advance = px(0.);
            ink_end = px(0.);
        }
    }
    maximum.max(ink_end)
}
// Prefer whitespace over the Unicode break opportunities within a path or
// identifier. If the token is wider than the column, keep those opportunities.
fn same_code_token(left: &Atom, right: &Atom) -> bool {
    let (Some(a), Some(b)) = (left.pieces.last(), right.pieces.first()) else {
        return false;
    };
    !left.newline && a.code.is_some() && a.code == b.code && !a.space()
}

// Measure to the last visible character. A code span gets padding at both
// edges of each visual line, including lines that end midway through the span.
fn word_width(atoms: &[Atom], at_start: bool) -> Pixels {
    let mut advance = px(0.);
    let mut end = px(0.);
    for piece in atoms.iter().flat_map(|atom| atom.pieces.iter()) {
        if at_start && advance == px(0.) {
            advance += piece.edge_pad() - piece.left;
        }
        advance += piece.width();
        if !piece.space() {
            end = advance + piece.edge_pad() - piece.right;
        }
    }
    end
}

/// A single font-size measurement would miss both the smaller code font
/// and the padding on either side of each wrapped fragment.
pub(super) fn code_cell_widths(
    text: SharedString,
    runs: &[TextRun],
    code: &[Range<usize>],
    font_size: Pixels,
    window: &Window,
) -> (f32, f32) {
    let input = FlowInput::refresh(&text, runs, code, (font_size, px(0.), px(0.)), window, None);
    let minimum = input.atoms.iter()
        .map(|atom| word_width(std::slice::from_ref(atom), true))
        .fold(px(0.), Pixels::max);
    (minimum.into(), intrinsic_width(&input).into())
}

// Walk the existing glyph advances once. Reshape at visual line boundaries,
// not once per character of a long path, URL or generated identifier.
fn split_oversized(input: &FlowInput, piece: &Piece, width: Pixels, window: &Window) -> Vec<Piece> {
    let available = (width - piece.edge_pad() * 2.).max(px(1.));
    if piece.line.width() <= available {
        return vec![piece.clone()];
    }
    let mut output = Vec::new();
    let mut emit = |start, end| {
        output.extend(pieces(
            &input.text, &input.runs, &input.run_ends, &input.code,
            piece.range.start + start..piece.range.start + end, input.font_size, window,
        ));
    };
    let mut glyphs = piece.line.runs.iter().flat_map(|run| &run.glyphs).peekable();
    let mut start = 0;
    let mut left = px(0.);
    let mut previous = px(0.);
    for (index, cluster) in piece.line.text.grapheme_indices(true) {
        let end = index + cluster.len();
        while glyphs.peek().is_some_and(|glyph| glyph.index < end) {
            glyphs.next();
        }
        let right = glyphs.peek().map_or(piece.line.width(), |glyph| glyph.position.x);
        if index > start && right - left > available {
            emit(start, index);
            start = index;
            left = previous;
        }
        previous = right;
    }
    emit(start, piece.range.len());
    output
}

#[derive(Default)]
struct LineCursor {
    x: Pixels,
    row: usize,
    maximum: Pixels,
}

impl LineCursor {
    fn newline(&mut self, layout: &mut FlowLayout) {
        // Discard the soft break space before closing a code background.
        // Keep the source ranges intact for selection and clipboard copy.
        while layout.placed.last().is_some_and(|p| p.row == self.row && p.piece.space()) {
            layout.placed.pop();
        }
        if let Some(last) = layout.placed.last_mut().filter(|p| p.row == self.row) {
            last.piece.right = last.piece.edge_pad();
            self.maximum = self.maximum.max(last.position.x + last.piece.width());
        }
        self.row += 1;
        self.x = px(0.);
    }

    fn place(&mut self, layout: &mut FlowLayout, mut piece: Piece, width: Pixels) {
        let overflows = self.x + piece.left + piece.line.width() + piece.edge_pad() > width;
        if piece.space() && (self.x == px(0.) || overflows) {
            return;
        }
        if self.x > px(0.) && overflows {
            self.newline(layout);
        }
        if self.x == px(0.) {
            piece.left = piece.edge_pad();
        }
        let position = point(self.x, layout.line_height * self.row as f32);
        self.x += piece.width();
        layout.placed.push(Placed { piece, position, row: self.row });
    }
}

fn arrange(input: &FlowInput, width: Pixels, window: &Window) -> FlowLayout {
    let width = width.max(px(1.));
    let mut layout = FlowLayout {
        baseline: input.baseline,
        line_height: input.line_height,
        ..Default::default()
    };
    let mut cursor = LineCursor::default();
    for token in input.atoms.chunk_by(same_code_token) {
        if token.len() > 1 && cursor.x > px(0.)
            && cursor.x + word_width(token, false) > width
            && word_width(token, true) <= width
        {
            cursor.newline(&mut layout);
        }
        for atom in token {
            let word = std::slice::from_ref(atom);
            if cursor.x > px(0.) && cursor.x + word_width(word, false) > width {
                cursor.newline(&mut layout);
            }
            for piece in atom.pieces.iter() {
                if piece.line.width() + piece.edge_pad() * 2. > width && !piece.space() {
                    for fragment in split_oversized(input, piece, width, window) {
                        cursor.place(&mut layout, fragment, width);
                    }
                } else {
                    cursor.place(&mut layout, piece.clone(), width);
                }
            }
            if atom.newline {
                cursor.newline(&mut layout);
            }
        }
    }
    layout.size = size(
        cursor.maximum.max(cursor.x).min(width),
        input.line_height * (cursor.row + 1) as f32,
    );
    layout
}
impl IntoElement for InlineFlow {
    type Element = Self;
    fn into_element(self) -> Self {
        self
    }
}
impl Element for InlineFlow {
    type RequestLayoutState = Rc<RefCell<Rc<FlowLayout>>>;
    type PrepaintState = Option<Hitbox>;
    fn id(&self) -> Option<ElementId> {
        Some(self.id.clone().into())
    }
    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }
    fn request_layout(
        &mut self,
        id: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let style = window.text_style();
        let font_size = style.font_size.to_pixels(window.rem_size());
        let line_height = style
            .line_height
            .to_pixels(style.font_size, window.rem_size());
        let scale = window.scale_factor();
        let base_run = style.to_run(1);
        let key = id.map(|id| (window.window_handle().window_id(), id.clone()));
        let previous = key.as_ref().and_then(|key| {
            let mut cache = cx.try_global::<FlowCacheStore>()?.0.borrow_mut();
            cache.clock += 1;
            let clock = cache.clock;
            let (seen, entry) = cache.entries.get_mut(key)?;
            *seen = clock;
            Some(entry.clone())
        });
        if self.stream_fade == Some(true) {
            // A virtual row can leave the window and lose its animation
            // state. On return only its previously unseen suffix should fade.
            self.previous_text = previous.as_ref().map(|entry| entry.input.text.clone());
        }
        let cached = previous.as_ref()
            .filter(|entry| entry.matches(self, &base_run, font_size, line_height, scale)).cloned();
        let entry = cached.unwrap_or_else(|| {
            let base = window.text_system().shape_line("M".into(), font_size, std::slice::from_ref(&base_run), None);
            let previous = previous.as_ref().filter(|entry| entry.scale == scale);
            let input = FlowInput::refresh(
                &self.text, &self.runs, &self.code,
                (font_size, line_height, (line_height - base.ascent - base.descent) / 2. + base.ascent),
                window, previous.map(|entry| &entry.input),
            );
            let width = intrinsic_width(&input);
            let weight = input.text.len() + input.atoms.iter().map(|atom| 48
                + atom.pieces.len() * (std::mem::size_of::<ShapedLine>() + 192)).sum::<usize>();
            let entry = Rc::new(CachedFlow { input, base_run, scale, width, weight, layouts: Default::default() });
            // This cache is panel/window-local by ID and has a fixed admission
            // budget. One exceptional payload cannot displace the whole cache.
            const BUDGET: usize = 32 * 1024 * 1024;
            if let Some(key) = key
                && weight <= BUDGET / 8
            {
                if !cx.has_global::<FlowCacheStore>() { cx.set_global(FlowCacheStore::default()); }
                let mut cache = cx.global::<FlowCacheStore>().0.borrow_mut();
                if let Some((_, old)) = cache.entries.remove(&key) { cache.weight -= old.weight; }
                while cache.weight + weight > BUDGET || cache.entries.len() >= 1024 {
                    let Some(oldest) = cache.entries.iter()
                        .min_by_key(|(_, (seen, _))| *seen).map(|(key, _)| key.clone()) else { break; };
                    if let Some((_, old)) = cache.entries.remove(&oldest) { cache.weight -= old.weight; }
                }
                cache.clock += 1;
                let clock = cache.clock;
                cache.entries.insert(key, (clock, entry.clone()));
                cache.weight += weight;
            }
            entry
        });
        let measured = Rc::new(RefCell::new(Rc::new(FlowLayout::default())));
        let output = measured.clone();
        let intrinsic_width = entry.width;
        let layout =
            window.request_measured_layout(Style::default(), move |known, available, window, _| {
                let width = known.width.unwrap_or(match available.width {
                    AvailableSpace::Definite(width) => width,
                    _ => intrinsic_width,
                });
                // Flex probes with no inline space cannot paint any glyphs.
                // Defer wrapping until the parent supplies a positive width.
                if width <= px(0.) {
                    *output.borrow_mut() = Rc::new(FlowLayout::default());
                    return size(px(0.), entry.input.line_height);
                }
                let layout_width = width.max(px(1.));
                let mut cached = entry.layouts.borrow_mut();
                let layout = match cached.iter().position(|slot| slot.as_ref().is_some_and(|(previous, _)| *previous == layout_width)) {
                    Some(index) => {
                        cached.swap(0, index);
                        cached[0].as_ref().unwrap().1.clone()
                    }
                    None => {
                        let layout = Rc::new(arrange(&entry.input, layout_width, window));
                        let base_pieces = entry.input.atoms.iter().map(|atom| atom.pieces.len()).sum::<usize>();
                        // Very narrow columns can split unbreakable tokens
                        // into new shapes. Keep regular intrinsic and fitted
                        // layouts, but only one when they have extra pieces.
                        if layout.placed.len() <= base_pieces.saturating_mul(2) {
                            cached[1] = if layout.placed.len() <= base_pieces {
                                cached[0].take().filter(|(_, previous)| previous.placed.len() <= base_pieces)
                            } else { None };
                            cached[0] = Some((layout_width, layout.clone()));
                        }
                        layout
                    }
                };
                // A wrapped shrink-to-fit box keeps its available width;
                // its final short line must not shrink the box a second time.
                let size = size(intrinsic_width.min(width), layout.size.height);
                *output.borrow_mut() = layout;
                size
            });
        (layout, measured)
    }
    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        window: &mut Window,
        _: &mut App,
    ) -> Self::PrepaintState {
        (!self.links.is_empty() || self.selection.is_some())
            .then(|| window.insert_hitbox(bounds, HitboxBehavior::Normal))
    }
    fn paint(
        &mut self,
        global_id: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        state: &mut Self::RequestLayoutState,
        hitbox: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let layout = state.borrow();
        let clip = window.content_mask().bounds;
        // A single paragraph can exceed the entire viewport. Keep full
        // measurement and selection geometry; emit glyphs only near the clip.
        let above = clip.top() - bounds.top() - layout.line_height * 2.;
        let below = clip.bottom() - bounds.top() + layout.line_height;
        let from = layout.placed.partition_point(|placed| placed.position.y < above);
        let to = layout.placed.partition_point(|placed| placed.position.y <= below).max(from);
        let visible = &layout.placed[from..to];
        let mut backgrounds: Vec<(usize, usize, Bounds<Pixels>)> = Vec::new();
        let mut links = Vec::new();
        for placed in visible {
            let line = &placed.piece.line;
            let origin = bounds.origin + placed.position;
            if let Some(code) = placed.piece.code {
                let box_bounds = Bounds::new(
                    point(origin.x, origin.y + layout.baseline - line.ascent - px(1.)),
                    size(placed.piece.width(), line.ascent + line.descent + px(2.)),
                );
                if let Some((previous_row, previous_code, previous)) = backgrounds.last_mut()
                    && *previous_row == placed.row
                    && *previous_code == code
                {
                    previous.size.width = box_bounds.right() - previous.left();
                } else {
                    backgrounds.push((placed.row, code, box_bounds));
                }
            }
            for (index, (range, _)) in self.links.iter().enumerate() {
                if range.start < placed.piece.range.end && placed.piece.range.start < range.end {
                    links.push((
                        index,
                        Bounds::new(origin, size(placed.piece.width(), layout.line_height)),
                    ));
                }
            }
        }
        let now = Instant::now();
        let fade = if let Some(streaming) = self.stream_fade
            && !cx.reduce_motion()
            && let Some(id) = global_id
        {
            window.with_element_state(id, |state: Option<Option<Rc<RefCell<StreamFade>>>>, _| {
                let state = state.flatten().or_else(|| streaming.then(|| {
                    Rc::new(RefCell::new(StreamFade {
                        source: self.previous_text.take().unwrap_or_default(),
                        starts: Vec::new(),
                    }))
                }));
                let state = state.filter(|fade| {
                    let mut fade = fade.borrow_mut();
                    fade.update(&self.text, now);
                    streaming || !fade.starts.is_empty()
                });
                (state.clone(), state)
            })
        } else {
            None
        };
        let fade = fade.as_ref().map(|state| state.borrow());
        for (_, code, background) in backgrounds {
            let mut fill = self.code_background;
            if let Some(fade) = &fade {
                fill.a *= fade.opacity(self.code[code].start, now);
            }
            window.paint_quad(quad(
                background,
                px(4.),
                fill,
                Edges::all(px(0.)),
                transparent_black(),
                BorderStyle::Solid,
            ));
        }
        if let Some(selection) = &self.selection {
            paint_selection(selection, &layout, bounds, window);
        }
        let mut needs_frame = false;
        for placed in visible {
            let line = &placed.piece.line;
            let natural_baseline =
                (layout.line_height - line.ascent - line.descent) / 2. + line.ascent;
            let origin = bounds.origin
                + placed.position
                + point(placed.piece.left, layout.baseline - natural_baseline);
            let piece = &placed.piece;
            let faded;
            let line = if let Some(fade) = fade.as_ref().filter(|fade| fade.affects(piece)) {
                needs_frame = true;
                // A delta can continue the last word. Use the cached glyph
                // cluster offsets so old letters never blink or change shape.
                if piece.run.underline.is_none() && piece.run.strikethrough.is_none() {
                    let baseline = origin + point(px(0.), natural_baseline);
                    window.paint_layer(Bounds::new(origin, size(line.width(), layout.line_height)), |window| {
                        for run in &line.runs {
                            for glyph in &run.glyphs {
                                let at = baseline + glyph.position;
                                if glyph.is_emoji {
                                    let _ = window.paint_emoji(at, run.font_id, glyph.id, line.font_size);
                                } else {
                                    let mut color = piece.run.color;
                                    color.a *= fade.opacity(piece.range.start + glyph.index, now);
                                    let _ = window.paint_glyph(at, run.font_id, glyph.id, line.font_size, color);
                                }
                            }
                        }
                    });
                    continue;
                }
                // GPUI owns underline and strike placement for decorated runs.
                let opacity = fade.opacity(piece.range.start, now);
                let mut run = (*piece.run).clone();
                run.color.a *= opacity;
                if let Some(underline) = &mut run.underline
                    && let Some(color) = &mut underline.color
                {
                    color.a *= opacity;
                }
                if let Some(strikethrough) = &mut run.strikethrough
                    && let Some(color) = &mut strikethrough.color
                {
                    color.a *= opacity;
                }
                faded = window.text_system().shape_line(
                    line.text.clone(), line.font_size, &[run], None,
                );
                &faded
            } else {
                line.as_ref()
            };
            let _ = line.paint(
                origin,
                layout.line_height,
                TextAlign::Left,
                None,
                window,
                cx,
            );
        }
        if needs_frame {
            window.request_animation_frame();
        }
        let selection_layout = self.selection.as_ref().map(|_| layout.clone());
        let selection_text = self.text.clone();
        drop(layout);
        if let Some(hitbox) = hitbox {
            if links
                .iter()
                .any(|(_, bounds)| bounds.contains(&window.mouse_position()))
            {
                window.set_cursor_style(CursorStyle::PointingHand, hitbox);
            } else if self.selection.is_some() && hitbox.is_hovered(window) {
                window.set_cursor_style(CursorStyle::IBeam, hitbox);
            }
            let urls = self
                .links
                .iter()
                .map(|(_, url)| url.clone())
                .collect::<Vec<_>>();
            window.with_element_state::<LinkState, _>(
                global_id.expect("inline flow has an id"),
                |state, window| {
                    let state = state.unwrap_or_default();
                    let down = state.down.clone();
                    let hitbox = hitbox.clone();
                    let down_links = links.clone();
                    window.on_mouse_event(move |event: &MouseDownEvent, phase, window, _| {
                        if phase.bubble()
                            && event.button == MouseButton::Left
                            && hitbox.is_hovered(window)
                        {
                            down.set(
                                down_links
                                    .iter()
                                    .find(|(_, bounds)| bounds.contains(&event.position))
                                    .map(|(index, _)| *index),
                            );
                            window.refresh();
                        }
                    });
                    let down = state.down.clone();
                    window.on_mouse_event(move |event: &MouseUpEvent, phase, window, cx| {
                        if phase.bubble() && event.button == MouseButton::Left {
                            let previous = down.take();
                            if let Some(index) = previous
                                && links.iter().any(|(link, bounds)| {
                                    *link == index && bounds.contains(&event.position)
                                })
                            {
                                if let Some(url) = vela_browser::safe_external_url(&urls[index]) {
                                    cx.open_url(&url);
                                }
                                window.refresh();
                            }
                        }
                    });
                    ((), state)
                },
            );
        }
        if let (Some(selection), Some(hitbox), Some(layout)) = (self.selection.clone(), hitbox.clone(), selection_layout) {
            let text = selection_text;
            let down_hitbox = hitbox.clone();
            let down_text = text.clone();
            let down_layout = layout.clone();
            let down_selection = selection.clone();
            let down_drag = selection.drag.clone();
            window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
                if phase.bubble()
                    && event.button == MouseButton::Left
                    && down_hitbox.is_hovered(window)
                {
                    let index = index_at(&down_layout, &down_text, bounds, event.position);
                    (down_selection.on_change)(
                        SelectionChange::Start {
                            index,
                            text: down_text.clone(),
                            click_count: event.click_count,
                            shift: event.modifiers.shift,
                        },
                        window,
                        cx,
                    );
                    down_drag.set(true);
                    window.refresh();
                }
            });
            let move_text = text.clone();
            let move_layout = layout.clone();
            let move_selection = selection.clone();
            let move_drag = selection.drag.clone();
            window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
                if phase.bubble()
                    && move_drag.get()
                    && event.pressed_button == Some(MouseButton::Left)
                    && event.position.y >= bounds.top()
                    && event.position.y <= bounds.bottom()
                {
                    let index = index_at(&move_layout, &move_text, bounds, event.position);
                    (move_selection.on_change)(SelectionChange::Extend { index }, window, cx);
                    window.refresh();
                }
            });
            let up_selection = selection.clone();
            window.on_mouse_event(move |event: &MouseUpEvent, phase, window, cx| {
                if phase.bubble()
                    && event.button == MouseButton::Left
                    && selection.drag.replace(false)
                {
                    (up_selection.on_change)(SelectionChange::End, window, cx);
                    window.refresh();
                }
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{TestAppContext, black};
    #[gpui::test]
    fn trailing_code_space_does_not_push_a_fitting_word_to_the_next_line(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();
        cx.update(|window,_| {
            let text:SharedString="Before inline code".into();
            let code=7..text.len();
            let run=|len,font|TextRun {len,font,color:black(),background_color:None,underline:None,strikethrough:None};
            let runs=vec![run(7,crate::theme::agent_font()),run(text.len()-7,crate::theme::source_editor_font())];
            let ends = run_ends(&runs);
            let width_of=|range|pieces(&text,&runs,&ends,std::slice::from_ref(&code),range,px(14.),window).iter().fold(px(0.),|sum,piece|sum+piece.width());
            let width=width_of(0..7)+width_of(7..13)+CODE_PAD+px(1.);
            let input = FlowInput::new(&text, &runs, std::slice::from_ref(&code), px(14.), px(22.75), px(16.), window);
            let layout=arrange(&input,width,window);
            assert_eq!(layout.placed.iter().find(|piece|piece.piece.code.is_some()).unwrap().row,0,"the code word fits when its trailing break space is excluded");
            assert!(layout.placed.iter().any(|piece|piece.row==1&&text[piece.piece.range.clone()].contains("code")));
        });
    }

    #[gpui::test]
    fn inline_code_uses_its_own_size_padding_and_unicode_safe_wrapping(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();
        cx.update(|window, _| {
            let code = "literal **code** 👩‍💻";
            let text: SharedString = format!("Before {code} after\n\nlast").into();
            let code_range = 7..7 + code.len();
            let font = crate::theme::agent_font();
            let run = |len, font| TextRun {
                len,
                font,
                color: black(),
                background_color: None,
                underline: None,
                strikethrough: None,
            };
            let runs = vec![
                run(7, font.clone()),
                run(code.len(), crate::theme::source_editor_font()),
                run(text.len() - code_range.end, font),
            ];
            let input = FlowInput::new(
                &text, &runs, std::slice::from_ref(&code_range), px(14.), px(22.75), px(16.), window,
            );
            let wide = arrange(&input, px(2000.), window);
            assert_eq!(
                wide.size.height,
                px(22.75 * 3.),
                "explicit blank lines must survive"
            );
            assert!(
                wide.placed
                    .iter()
                    .filter(|piece| piece.piece.code.is_some())
                    .all(|piece| piece.piece.line.font_size == px(12.25))
            );
            assert!(
                wide.placed
                    .iter()
                    .filter(|piece| piece.piece.code.is_none())
                    .all(|piece| piece.piece.line.font_size == px(14.))
            );
            let padding = wide
                .placed
                .iter()
                .filter(|piece| piece.piece.code.is_some())
                .fold(px(0.), |sum, piece| {
                    sum + piece.piece.left + piece.piece.right
                });
            assert_eq!(padding, px(10.));
            let narrow = arrange(&input, px(45.), window);
            assert!(narrow.size.height > wide.size.height);
            let actual = narrow
                .placed
                .iter()
                .map(|placed| &text[placed.piece.range.clone()])
                .collect::<String>();
            let nonspace = |text: &str| {
                text.chars()
                    .filter(|ch| !ch.is_whitespace())
                    .collect::<String>()
            };
            assert_eq!(
                nonspace(&actual),
                nonspace(&text),
                "reflow must not drop or duplicate source text"
            );
            assert!(
                narrow
                    .placed
                    .iter()
                    .any(|piece| piece.piece.line.text.as_ref() == "👩‍💻")
            );
        });
    }

    #[gpui::test]
    fn path_and_command_preserve_bytes_and_fit_each_visual_line(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();
        cx.update(|window, _| {
            let lead = "Updated ";
            let path = "src/lib/telemetry.test.ts";
            let command = "npm_config_cache=/tmp/fixture-cache npx vitest run";
            let text: SharedString = format!("{lead}{path}: {command} 👩‍💻 e\u{301}.").into();
            let start = lead.len() + path.len() + 2;
            let codes = [lead.len()..lead.len() + path.len(), start..start + command.len()];
            let plain = |len| TextRun { len, font: crate::theme::agent_font(), ..Default::default() };
            let code = |len| TextRun { len, font: crate::theme::markdown_code_font(), ..Default::default() };
            let runs = [
                plain(lead.len()), code(path.len()), plain(2), code(command.len()),
                plain(text.len() - codes[1].end),
            ];
            let input = FlowInput::new(&text, &runs, &codes, px(14.5), px(22.75), px(16.), window);
            let wide = arrange(&input, px(3000.), window);
            let path_width = wide.placed.iter()
                .filter(|p| p.piece.range.start >= lead.len() && p.piece.range.end < start)
                .fold(px(0.), |width, p| width + p.piece.width());
            let compact: String = text.split_whitespace().collect();
            for width in 48..=830 {
                let width = px(width as f32);
                let layout = arrange(&input, width, window);
                let mut rendered = String::new();
                let mut path_row = None;
                for placed in &layout.placed {
                    let piece = &placed.piece;
                    assert!(placed.position.x + piece.width() <= width + px(0.01), "{width:?} {:?}", piece.line.text);
                    rendered.push_str(&text[piece.range.clone()]);
                    if width >= path_width && piece.code == Some(0) {
                        assert_eq!(*path_row.get_or_insert(placed.row), placed.row, "split path at {width:?}");
                    }
                }
                assert_eq!(rendered.split_whitespace().collect::<String>(), compact);
                for line in layout.placed.chunk_by(|a, b| a.row == b.row) {
                    let first = &line.first().unwrap().piece;
                    let last = &line.last().unwrap().piece;
                    assert!(!last.space(), "trailing break space at {width:?}");
                    assert_eq!(first.left, first.edge_pad());
                    assert_eq!(last.right, last.edge_pad());
                }
            }
        });
    }

    #[gpui::test]
    fn growing_inline_code_reuses_prefix_and_moves_padding(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();
        cx.update(|window, _| {
            let build = |code: &str, prior: Option<&FlowInput>| {
                let text: SharedString = format!("Run {code}").into();
                let runs = [
                    TextRun { len: 4, font: crate::theme::agent_font(), ..Default::default() },
                    TextRun { len: code.len(), font: crate::theme::markdown_code_font(), ..Default::default() },
                ];
                FlowInput::refresh(&text, &runs, std::slice::from_ref(&(4..text.len())),
                    (px(14.5), px(22.75), px(16.)), window, prior)
            };
            let prior = build("npm test", None);
            let warm = build("npm test -- src/telemetry.test.ts", Some(&prior));
            let cold = build("npm test -- src/telemetry.test.ts", None);
            assert!(Rc::ptr_eq(&prior.atoms[1].pieces, &warm.atoms[1].pieces));
            for width in [95., 155., 210., 280., 540.] {
                let metrics = |input| arrange(input, px(width), window).placed.into_iter().map(|p| {
                    (p.piece.range, p.position, p.piece.left, p.piece.right)
                }).collect::<Vec<_>>();
                assert_eq!(metrics(&warm), metrics(&cold));
            }
        });
    }

    #[gpui::test]
    fn pointer_hit_testing_maps_rows_and_columns_to_byte_boundaries(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();
        cx.update(|window, _| {
            let text: SharedString = "hello world".into();
            let run = |len| TextRun {
                len,
                font: crate::theme::agent_font(),
                color: black(),
                background_color: None,
                underline: None,
                strikethrough: None,
            };
            let runs = vec![run(text.len())];
            let input = FlowInput::new(&text, &runs, &[], px(14.), px(22.), px(16.), window);
            let layout = arrange(&input, px(500.), window);
            let bounds = Bounds::new(point(px(10.), px(20.)), layout.size);
            assert_eq!(
                index_at(&layout, &text, bounds, point(px(10.), px(30.))),
                0,
                "the left edge selects the first byte"
            );
            let last = layout.placed.last().unwrap();
            let after = last.position.x + last.piece.left + last.piece.line.width() + px(20.);
            assert_eq!(
                index_at(&layout, &text, bounds, point(px(10.) + after, px(30.))),
                text.len(),
                "past the final glyph selects the end"
            );
            let first = layout.placed[0].clone();
            let middle = first.position.x + first.piece.left + first.piece.line.width() / 2.;
            let index = index_at(&layout, &text, bounds, point(px(10.) + middle, px(30.)));
            assert!(
                index > 0 && index < text.len(),
                "a mid-word pointer resolves inside the text: {index}"
            );
            assert!(
                index_at(&layout, &text, bounds, point(px(10.), px(100.))) == text.len(),
                "below the last row selects the end"
            );
        });
    }
    #[gpui::test]
    fn append_reuse_matches_cold_layout_at_unicode_and_style_boundaries(cx: &mut TestAppContext) {
        let cx = cx.add_empty_window();
        cx.update(|window, _| {
            let previous: SharedString = "Lead café ".into();
            let next: SharedString = "Lead café 👩‍💻 and 中文.".into();
            let run = |len, font| TextRun { len, font, color: black(), ..Default::default() };
            let lead = run(5, crate::theme::agent_font());
            let old_runs = [lead.clone(), run(previous.len() - 5, crate::theme::agent_font())];
            let new_runs = [lead, run(next.len() - 5, crate::theme::source_editor_font())];
            let geometry = (px(14.), px(22.75), px(16.));
            let old = FlowInput::refresh(&previous, &old_runs, &[], geometry, window, None);
            let warm = FlowInput::refresh(&next, &new_runs, &[], geometry, window, Some(&old));
            let cold = FlowInput::refresh(&next, &new_runs, &[], geometry, window, None);
            let warm = arrange(&warm, px(60.), window);
            let cold = arrange(&cold, px(60.), window);
            let placements = |layout: &FlowLayout| layout.placed.iter().map(|placed| {
                (placed.piece.range.clone(), placed.piece.width(), placed.position)
            }).collect::<Vec<_>>();
            assert_eq!(warm.size, cold.size);
            assert_eq!(placements(&warm), placements(&cold));
        });
    }
}
