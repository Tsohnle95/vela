//! Native source editor. Workspace documents own text and history; each view owns
//! focus, selection geometry and a virtualized list of wrapped logical lines.
use crate::{
    color_decorations::{
        ColorLiteral, ColorPicker, ColorPickerEvent, ColorValue, detect_color_literals,
    },
    input::{Copy, Cut, Paste, Redo, SelectAll, Undo},
    theme::{self, Theme},
};
use gpui::{prelude::*, *};
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet, HashMap},
    ops::Range,
    rc::Rc,
    time::Duration,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};
use unicode_segmentation::UnicodeSegmentation;
use vela_core::{
    document::{DocumentKey, Documents},
    text::TextBuffer,
};

/// Files above this size keep plain text coloring so an edit never stalls on a
/// full-file tokenizer pass.
const HIGHLIGHT_LIMIT: usize = 2_000_000;

const LINE_HEIGHT: f32 = 20.;

/// Code font size. This is also the CSS `em` the inline colour swatch is
/// expressed in, so it is the single source of the square's pixel size.
const CODE_FONT_SIZE: f32 = 13.;

/// Air between the right-aligned line number and the first code glyph. Monaco
/// keeps roughly ten; four made a short line read as "1 console.log(...)".
const LINE_NUMBER_RIGHT_PAD: gpui::Pixels = px(12.);
static EDITOR_INSTANCE: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FoldRange {
    /// First logical line of the fold.
    start: usize,
    /// Last logical line hidden by the fold (the starting line stays visible).
    end: usize,
}

fn line_indent_width(line: &str) -> usize {
    let mut width = 0;
    for ch in line.chars() {
        match ch {
            ' ' => width += 1,
            '\t' => width += 4,
            _ => break,
        }
    }
    width
}

/// VS Code's `editor.guides.bracketPairs: "active"`: one rule for the bracket
/// pair enclosing the caret, anchored at the opening tag's `<` column.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ActiveBracketGuide {
    /// Byte range of the pair. `close_end` is just past the closing `>`.
    open_start: usize,
    close_end: usize,
    /// Opening tag line and `<` byte column within that line.
    open_line: usize,
    open_col: usize,
    /// Line holding the closing tag.
    close_line: usize,
    /// The rule's pixel x, resolved once from a line that actually contains
    /// text. Blank lines and lines shorter than the guide column have no
    /// glyph to measure, and deriving x from them put the rule at column zero
    /// — a stray stub at the left edge and a gap in the real guide.
    x: std::cell::Cell<Option<gpui::Pixels>>,
}

#[cfg(test)]
#[derive(Clone, Debug, PartialEq)]
struct PaintedBracketGuide {
    line: usize,
    column: usize,
    x: f32,
    /// Visual rows the rule covers. A wrapped container line guides all of
    /// them, so the active guide never stops at its first row.
    rows: usize,
    height: f32,
}

/// One visual row's text paint, recorded by the test build so a rendered test
/// can assert the origins text was actually painted at.
#[cfg(test)]
#[derive(Clone, Debug)]
struct PaintedTextRow {
    line: usize,
    start: usize,
    x: f32,
    y: f32,
}

/// Tags that never open a container, whether or not they self-close.
const VOID_TAGS: &[&str] = &[
    "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "param", "source",
    "track", "wbr",
];

/// Byte index just past the next `>` (or end of text), ignoring `>` that sits
/// inside a quoted attribute value. Returns whether the tag was self-closing.
fn scan_tag_end(text: &str, from: usize) -> (usize, bool) {
    let bytes = text.as_bytes();
    let mut quote = None;
    let mut i = from;
    while i < bytes.len() {
        let byte = bytes[i];
        match quote {
            Some(open) => {
                if byte == open {
                    quote = None;
                }
            }
            None => match byte {
                b'"' | b'\'' => quote = Some(byte),
                b'>' => {
                    let mut before = i;
                    while before > from && bytes[before - 1].is_ascii_whitespace() {
                        before -= 1;
                    }
                    return (i + 1, before > from && bytes[before - 1] == b'/');
                }
                _ => {}
            },
        }
        i += 1;
    }
    (bytes.len(), false)
}

/// Tag-name bytes: letters, digits, `-`, `_`, `:`, and `.`.
fn scan_tag_name(bytes: &[u8], from: usize) -> usize {
    let mut i = from;
    while i < bytes.len()
        && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'-' | b'_' | b':' | b'.'))
    {
        i += 1;
    }
    i
}

fn is_markup_document(rel: &str) -> bool {
    matches!(
        rel.rsplit('.')
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase()
            .as_str(),
        "html" | "htm" | "xml"
    )
}

fn line_and_column(text: &str, offset: usize) -> (usize, usize) {
    let offset = offset.min(text.len());
    let line_start = text[..offset].rfind('\n').map_or(0, |index| index + 1);
    (
        text[..offset].bytes().filter(|byte| *byte == b'\n').count(),
        offset - line_start,
    )
}

/// Light HTML/XML scanner for the active bracket pair. It returns the innermost
/// element whose opening tag starts at or before `caret` and whose matching
/// closing tag ends at or after it.
///
/// Comments, CDATA, declarations and processing instructions are opaque.
/// Quoted attribute values may contain `>`; void and self-closing tags never
/// open a container; a closing tag pops to the nearest same-name open tag,
/// discarding mismatched opens. Unclosed elements have no pair and therefore
/// never produce a guide.
fn active_element_guide(text: &str, caret: usize) -> Option<ActiveBracketGuide> {
    let bytes = text.as_bytes();
    let mut stack: Vec<(String, usize)> = Vec::new();
    let mut best: Option<(usize, usize, usize)> = None;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] != b'<' || i + 1 >= bytes.len() {
            i += 1;
            continue;
        }
        match bytes[i + 1] {
            b'!' => {
                if text[i..].starts_with("<!--") {
                    i = text[i + 4..]
                        .find("-->")
                        .map_or(bytes.len(), |offset| i + 4 + offset + 3);
                } else if text[i..].starts_with("<![CDATA[") {
                    i = text[i + 9..]
                        .find("]]>")
                        .map_or(bytes.len(), |offset| i + 9 + offset + 3);
                } else {
                    i = scan_tag_end(text, i + 2).0;
                }
            }
            b'?' => i = scan_tag_end(text, i + 2).0,
            b'/' => {
                let close_start = i;
                let name_start = i + 2;
                let name_end = scan_tag_name(bytes, name_start);
                let close_end = scan_tag_end(text, name_end).0;
                if name_end > name_start {
                    let name = text[name_start..name_end].to_ascii_lowercase();
                    if let Some(position) = stack.iter().rposition(|(open, _)| *open == name) {
                        let (_, open_start) = stack[position].clone();
                        stack.truncate(position);
                        if caret >= open_start
                            && caret <= close_end
                            && best.is_none_or(|(best_start, _, _)| open_start > best_start)
                        {
                            best = Some((open_start, close_start, close_end));
                        }
                    }
                }
                i = close_end.max(i + 1);
            }
            byte if byte.is_ascii_alphabetic() => {
                let name_start = i + 1;
                let name_end = scan_tag_name(bytes, name_start);
                if name_end == name_start {
                    i += 1;
                    continue;
                }
                let name = text[name_start..name_end].to_ascii_lowercase();
                let (tag_end, self_closing) = scan_tag_end(text, name_end);
                if !self_closing && !VOID_TAGS.contains(&name.as_str()) {
                    stack.push((name, i));
                }
                i = tag_end.max(i + 1);
            }
            _ => i += 1,
        }
    }
    let (open_start, close_start, close_end) = best?;
    let (open_line, open_col) = line_and_column(text, open_start);
    let (close_line, _) = line_and_column(text, close_start);
    Some(ActiveBracketGuide {
        open_start,
        close_end,
        open_line,
        open_col,
        close_line,
        x: std::cell::Cell::new(None),
    })
}

/// Pixel x of `columns` monospace columns. Used when a line has no glyph at or
/// past the guide column (a blank line inside a container), where measuring the
/// line itself yields zero and would put the rule at the left edge.
fn measure_columns(columns: usize, window: &mut Window) -> gpui::Pixels {
    if columns == 0 {
        return px(0.);
    }
    let style = window.text_style();
    let font_size = style.font_size.to_pixels(window.rem_size());
    let width = window
        .text_system()
        .shape_line(
            " ".into(),
            font_size,
            &[style.to_run(1)],
            None,
        )
        .width();
    width * columns as f32
}

/// Keep the caret on the same code position after indentation changes. The
/// formatter only edits whitespace, so mapping the old line and the column
/// relative to its first non-space character is sufficient.
fn remap_caret(old: &str, new: &str, caret: usize) -> usize {
    let caret = caret.min(old.len());
    let old_start = old[..caret].rfind('\n').map_or(0, |index| index + 1);
    let old_line = &old[old_start..caret];
    let old_lead = old_line.len() - old_line.trim_start().len();
    let old_relative = old_line.len().saturating_sub(old_lead);
    let line = old[..caret].bytes().filter(|byte| *byte == b'\n').count();
    let new_start = if line == 0 {
        0
    } else {
        new.match_indices('\n')
            .nth(line - 1)
            .map_or(new.len(), |(index, _)| index + 1)
    };
    let new_end = new[new_start..]
        .find('\n')
        .map_or(new.len(), |index| new_start + index);
    let new_line = &new[new_start..new_end];
    let new_lead = new_line.len() - new_line.trim_start().len();
    (new_start + new_lead + old_relative).min(new_end)
}

fn indentation_fold_ranges(text: &str) -> Vec<FoldRange> {
    let lines = text.split('\n').collect::<Vec<_>>();
    let indents = lines
        .iter()
        .map(|line| line_indent_width(line))
        .collect::<Vec<_>>();
    let mut ranges = Vec::new();
    for start in 0..lines.len() {
        if lines[start].trim().is_empty() {
            continue;
        }
        let base = indents[start];
        let mut next = start + 1;
        while next < lines.len() && lines[next].trim().is_empty() {
            next += 1;
        }
        if next >= lines.len() || indents[next] <= base {
            continue;
        }
        let mut end = start;
        let mut line = start + 1;
        while line < lines.len() {
            if lines[line].trim().is_empty() {
                line += 1;
                continue;
            }
            if indents[line] > base {
                end = line;
                line += 1;
            } else {
                break;
            }
        }
        if end > start {
            ranges.push(FoldRange { start, end });
        }
    }
    ranges
}

fn brace_fold_ranges(text: &str) -> Vec<FoldRange> {
    let mut ranges = Vec::new();
    let mut stack = Vec::<(char, usize)>::new();
    let mut line = 0usize;
    let mut in_line_comment = false;
    let mut in_block_comment = false;
    let mut quote = None;
    let mut escaped = false;
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\n' {
            line += 1;
            in_line_comment = false;
        }
        if in_line_comment {
            continue;
        }
        if in_block_comment {
            if ch == '*' && chars.peek() == Some(&'/') {
                chars.next();
                in_block_comment = false;
            }
            continue;
        }
        if let Some(active) = quote {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == active {
                quote = None;
            }
            continue;
        }
        if ch == '/' {
            match chars.peek() {
                Some('/') => {
                    chars.next();
                    in_line_comment = true;
                    continue;
                }
                Some('*') => {
                    chars.next();
                    in_block_comment = true;
                    continue;
                }
                _ => {}
            }
        }
        match ch {
            '"' | '\'' | '`' => quote = Some(ch),
            '{' | '[' | '(' => stack.push((ch, line)),
            '}' | ']' | ')' => {
                let Some((open, start)) = stack.pop() else {
                    continue;
                };
                let matches = matches!((open, ch), ('{', '}') | ('[', ']') | ('(', ')'));
                if matches && line > start {
                    ranges.push(FoldRange { start, end: line });
                }
            }
            _ => {}
        }
    }
    ranges
}

const MARKUP_VOID: &[&str] = &[
    "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "param", "source",
    "track", "wbr",
];

fn tag_end(text: &str) -> Option<usize> {
    let mut quote = None;
    let mut escaped = false;
    for (index, ch) in text.char_indices() {
        if let Some(active) = quote {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == active {
                quote = None;
            }
            continue;
        }
        match ch {
            '"' | '\'' => quote = Some(ch),
            '>' => return Some(index),
            _ => {}
        }
    }
    None
}

/// HTML/XML element folds. Opening tags push a stack entry; matching closing
/// tags fold through the closing line. Comments, raw script/style content,
/// self-closing tags and void elements are ignored.
fn markup_fold_ranges(text: &str) -> Vec<FoldRange> {
    let mut stack = Vec::<(String, usize)>::new();
    let mut ranges = Vec::new();
    let mut in_comment = false;
    let mut raw: Option<String> = None;
    for (line_number, line) in text.split('\n').enumerate() {
        let mut rest = line;
        loop {
            if in_comment {
                if let Some(end) = rest.find("-->") {
                    rest = &rest[end + 3..];
                    in_comment = false;
                    continue;
                }
                break;
            }
            if let Some(tag) = raw.clone() {
                let close = format!("</{tag}");
                let lower = rest.to_ascii_lowercase();
                let Some(position) = lower.find(&close) else {
                    break;
                };
                rest = &rest[position + close.len()..];
                if let Some(end) = rest.find('>') {
                    rest = &rest[end + 1..];
                    if stack.last().is_some_and(|(open, _)| *open == tag)
                        && let Some((_, start)) = stack.pop()
                        && line_number > start
                    {
                        ranges.push(FoldRange {
                            start,
                            end: line_number,
                        });
                    }
                    raw = None;
                    continue;
                }
                break;
            }
            let Some(open) = rest.find('<') else {
                break;
            };
            rest = &rest[open..];
            if rest.starts_with("<!--") {
                rest = &rest[4..];
                in_comment = true;
                continue;
            }
            if rest.starts_with("<!") || rest.starts_with("<?") {
                if let Some(end) = tag_end(rest) {
                    rest = &rest[end + 1..];
                    continue;
                }
                break;
            }
            let closing = rest.starts_with("</");
            let mut signature = &rest[if closing { 2 } else { 1 }..];
            signature = signature.trim_start();
            let name_len = signature
                .char_indices()
                .take_while(|(_, ch)| ch.is_ascii_alphanumeric() || matches!(ch, '-' | ':' | '_'))
                .map(|(index, ch)| index + ch.len_utf8())
                .last()
                .unwrap_or(0);
            if name_len == 0 {
                rest = &rest[1..];
                continue;
            }
            let name = signature[..name_len].to_ascii_lowercase();
            let Some(end) = tag_end(rest) else {
                break;
            };
            let inner = &rest[..end];
            let self_closing = inner.trim_end().ends_with('/');
            rest = &rest[end + 1..];
            if closing {
                if stack.last().is_some_and(|(open, _)| *open == name)
                    && let Some((_, start)) = stack.pop()
                    && line_number > start
                {
                    ranges.push(FoldRange {
                        start,
                        end: line_number,
                    });
                }
                continue;
            }
            if self_closing || MARKUP_VOID.contains(&name.as_str()) {
                continue;
            }
            stack.push((name.clone(), line_number));
            if matches!(name.as_str(), "script" | "style") {
                raw = Some(name);
            }
        }
    }
    ranges
}

/// Comment-marker folds used by JavaScript/TypeScript, CSS/SCSS, shell and
/// similar languages (`// #region`, `/* #region */`, `#region`). Starts and
/// ends are matched with a stack so nested regions fold independently.
fn region_fold_ranges(text: &str) -> Vec<FoldRange> {
    fn marker(line: &str) -> Option<bool> {
        let trimmed = line.trim();
        let content = trimmed
            .strip_prefix("//")
            .or_else(|| trimmed.strip_prefix("/*"))
            .or_else(|| trimmed.strip_prefix("<!--"))
            .or_else(|| trimmed.strip_prefix('#'))
            .or_else(|| trimmed.strip_prefix('*'))
            .unwrap_or(trimmed)
            .trim();
        let content = content
            .strip_suffix("*/")
            .or_else(|| content.strip_suffix("-->"))
            .unwrap_or(content)
            .trim();
        let lower = content.to_lowercase();
        let lower = lower.strip_prefix('#').unwrap_or(&lower).trim();
        if lower.starts_with("endregion") {
            Some(false)
        } else if lower.starts_with("region") {
            Some(true)
        } else {
            None
        }
    }

    let mut stack = Vec::new();
    let mut ranges = Vec::new();
    for (line, content) in text.split('\n').enumerate() {
        match marker(content) {
            Some(true) => stack.push(line),
            Some(false) => {
                if let Some(start) = stack.pop()
                    && line > start
                {
                    ranges.push(FoldRange { start, end: line });
                }
            }
            None => {}
        }
    }
    ranges
}

/// Multi-line block-comment folds emitted by Source's bundled language
/// providers. Only a comment whose opener starts its line creates the range;
/// single-line comments do not fold.
fn block_comment_fold_ranges(
    text: &str,
    block: Option<(&'static str, &'static str)>,
) -> Vec<FoldRange> {
    let Some((open, close)) = block else {
        return Vec::new();
    };
    let lines = text.split('\n').collect::<Vec<_>>();
    let mut ranges = Vec::new();
    let mut line = 0;
    while line < lines.len() {
        let Some(after_open) = lines[line].trim_start().strip_prefix(open) else {
            line += 1;
            continue;
        };
        if after_open.contains(close) {
            line += 1;
            continue;
        }
        let end = (line + 1..lines.len()).find(|end| lines[*end].contains(close));
        if let Some(end) = end {
            ranges.push(FoldRange { start: line, end });
            line = end + 1;
        } else {
            line += 1;
        }
    }
    ranges
}

/// Source's bundled language workers only classify comment folds for
/// JavaScript/TypeScript, JSON, CSS-family and HTML-family documents. Other
/// languages use indentation folding and must not invent comment ranges from
/// their block-comment tokens.
fn comment_fold_language(rel: &str) -> bool {
    let extension = rel.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    matches!(
        extension.as_str(),
        "js" | "mjs"
            | "cjs"
            | "jsx"
            | "ts"
            | "mts"
            | "cts"
            | "tsx"
            | "json"
            | "jsonc"
            | "css"
            | "scss"
            | "less"
            | "html"
            | "htm"
            | "xml"
            | "svg"
    )
}

fn block_comment_fold_ranges_for(rel: &str, text: &str) -> Vec<FoldRange> {
    if !comment_fold_language(rel) {
        return Vec::new();
    }
    block_comment_fold_ranges(text, comment_config(rel).block)
}

/// Runs of own-line `//` comments fold as one `Comment` span, like
/// TypeScript's outlining collector (`FoldingRangeKind.Comment`). A single
/// comment line and a comment trailing code never fold.
fn line_comment_fold_ranges(text: &str, marker: Option<&'static str>) -> Vec<FoldRange> {
    let Some(marker) = marker else {
        return Vec::new();
    };
    let lines = text.split('\n').collect::<Vec<_>>();
    let mut ranges = Vec::new();
    let mut run_start: Option<usize> = None;
    for (index, line) in lines.iter().enumerate() {
        if line.trim_start().starts_with(marker) {
            run_start.get_or_insert(index);
            continue;
        }
        if let Some(start) = run_start.take()
            && index > start + 1
        {
            ranges.push(FoldRange { start, end: index - 1 });
        }
    }
    if let Some(start) = run_start
        && lines.len() > start + 1
    {
        ranges.push(FoldRange {
            start,
            end: lines.len() - 1,
        });
    }
    ranges
}

fn line_comment_fold_ranges_for(rel: &str, text: &str) -> Vec<FoldRange> {
    if !comment_fold_language(rel) {
        return Vec::new();
    }
    line_comment_fold_ranges(text, comment_config(rel).line)
}

/// Consecutive `import` declarations fold as one `Imports` span, matching
/// TypeScript's outlining collector. Only the JavaScript/TypeScript family has
/// an import graph; a lone declaration never folds.
fn import_fold_ranges(rel: &str, text: &str) -> Vec<FoldRange> {
    let extension = rel.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    if !matches!(
        extension.as_str(),
        "js" | "mjs" | "cjs" | "jsx" | "ts" | "mts" | "cts" | "tsx"
    ) {
        return Vec::new();
    }
    let lines = text.split('\n').collect::<Vec<_>>();
    let starts_import = |line: &str| {
        let trimmed = line.trim_start();
        let Some(rest) = trimmed.strip_prefix("import") else {
            return false;
        };
        matches!(
            rest.chars().next(),
            Some(' ') | Some('{') | Some('"') | Some('\'') | Some('*')
        )
    };
    // An import statement ends on the first line where its brackets balance
    // and the statement is terminated, so multi-line specifier lists group
    // with the statements around them.
    let end_of_import = |start: usize| {
        let mut depth = 0i32;
        for (offset, line) in lines[start..].iter().enumerate() {
            for character in line.chars() {
                match character {
                    '{' | '(' | '[' => depth += 1,
                    '}' | ')' | ']' => depth -= 1,
                    _ => {}
                }
            }
            let trimmed = line.trim_end();
            if depth <= 0
                && (trimmed.ends_with(';')
                    || trimmed.ends_with('"')
                    || trimmed.ends_with('\''))
            {
                return start + offset;
            }
        }
        start
    };

    let mut ranges = Vec::new();
    let mut run_start: Option<usize> = None;
    let mut run_end = 0usize;
    let mut index = 0;
    while index < lines.len() {
        if starts_import(lines[index]) {
            let end = end_of_import(index);
            run_start.get_or_insert(index);
            run_end = end;
            index = end + 1;
            continue;
        }
        if !lines[index].trim().is_empty()
            && let Some(start) = run_start.take()
            && run_end > start
        {
            ranges.push(FoldRange { start, end: run_end });
        }
        index += 1;
    }
    if let Some(start) = run_start
        && run_end > start
    {
        ranges.push(FoldRange { start, end: run_end });
    }
    ranges
}

#[cfg(test)]
fn fold_ranges_for(text: &str) -> Vec<FoldRange> {
    fold_ranges_for_language("", text)
}

fn fold_ranges_for_language(rel: &str, text: &str) -> Vec<FoldRange> {
    let mut by_start = BTreeMap::<usize, usize>::new();
    for range in indentation_fold_ranges(text)
        .into_iter()
        .chain(brace_fold_ranges(text))
        .chain(region_fold_ranges(text))
        .chain(markup_fold_ranges(text))
        .chain(block_comment_fold_ranges_for(rel, text))
        .chain(line_comment_fold_ranges_for(rel, text))
        .chain(import_fold_ranges(rel, text))
    {
        by_start
            .entry(range.start)
            .and_modify(|end| *end = (*end).max(range.end))
            .or_insert(range.end);
    }
    by_start
        .into_iter()
        .map(|(start, end)| FoldRange { start, end })
        .collect()
}

fn visible_lines_after_folds(
    count: usize,
    folds: &[FoldRange],
    folded: &BTreeSet<usize>,
) -> Vec<usize> {
    let mut hidden = BTreeSet::new();
    for range in folds.iter().filter(|range| folded.contains(&range.start)) {
        for line in range.start + 1..=range.end.min(count.saturating_sub(1)) {
            hidden.insert(line);
        }
    }
    (0..count).filter(|line| !hidden.contains(line)).collect()
}

/// Regions containing `line`, innermost first. This mirrors Monaco's
/// `getAllRegionsAtLine` ordering; the first entry is `getRegionAtLine`.
fn fold_region_starts_at_line(folds: &[FoldRange], line: usize) -> Vec<usize> {
    let mut starts = folds
        .iter()
        .filter(|range| range.start <= line && line <= range.end)
        .map(|range| range.start)
        .collect::<Vec<_>>();
    starts.sort_unstable_by(|left, right| right.cmp(left));
    starts
}

/// Child regions contained by the region starting at `start`.
fn fold_regions_inside(folds: &[FoldRange], start: usize) -> Vec<usize> {
    let Some(region) = folds.iter().find(|range| range.start == start) else {
        return Vec::new();
    };
    folds
        .iter()
        .filter(|range| range.start > region.start && range.end <= region.end)
        .map(|range| range.start)
        .collect()
}

/// Monaco's `setCollapseStateForRest` filter: keep regions that neither
/// contain nor are contained by any blocked region.
fn fold_regions_except(folds: &[FoldRange], blocked: &[usize]) -> Vec<usize> {
    let blocked = blocked
        .iter()
        .filter_map(|start| folds.iter().find(|range| range.start == *start))
        .collect::<Vec<_>>();
    folds
        .iter()
        .filter(|range| {
            blocked.iter().all(|blocked| {
                !(blocked.start <= range.start && range.end <= blocked.end)
                    && !(range.start <= blocked.start && blocked.end <= range.end)
            })
        })
        .map(|range| range.start)
        .collect()
}

pub struct Edited;
pub struct SaveRequested;
pub struct OpenSymbol {
    pub key: DocumentKey,
    pub offset: usize,
}
pub struct CodeEditor {
    pub key: DocumentKey,
    instance: u64,
    documents: Rc<RefCell<Documents>>,
    focus: FocusHandle,
    /// Per-view selection overlay. The document buffer (and its text) is
    /// shared by every group showing the file, while the caret and selection
    /// belong to one pane. Every buffer read/write is bracketed by
    /// [`Self::restore_view_selection`] and [`Self::store_view_selection`].
    ///
    /// A lone editor leaves this off and simply mirrors the buffer, so direct
    /// buffer edits still move its caret. The app turns it on for every pane
    /// it owns, because two panes may show one document.
    per_view_selection: bool,
    view_anchor: std::cell::Cell<usize>,
    view_caret: std::cell::Cell<usize>,
    caret: gpui::Entity<SmoothCaret>,
    wheel_motion: crate::scroll::WheelMotion,
    last_scroll_top: gpui::ListOffset,
    list: ListState,
    starts: Vec<usize>,
    revision: Option<u64>,
    workspace_revision: u64,
    painted: std::rc::Rc<std::cell::RefCell<BTreeMap<usize, PaintedLine>>>,
    /// Shaped visual rows per logical line. Prepaint reads through this so a
    /// repaint on the same geometry reuses every row layout instead of
    /// reshaping each row.
    row_cache: Rc<RefCell<RowLayoutCache>>,
    /// Test-only count of rows shaped from scratch, so a rendered test can
    /// prove a repaint on the same geometry reuses the cache. Per-editor, not
    /// a global: tests run in parallel.
    #[cfg(test)]
    row_shapes: std::cell::Cell<usize>,
    bounds: Option<Bounds<Pixels>>,
    /// Test-only stand-in for a pane offset: painted line origins and the
    /// editor's recorded bounds are shifted together so a test can prove the
    /// row-hit path does not depend on a global y coordinate.
    #[cfg(test)]
    test_origin: Point<Pixels>,
    folds: Vec<FoldRange>,
    folded: BTreeSet<usize>,
    visible_lines: Vec<usize>,
    extra_cursors: Vec<Range<usize>>,
    completion_open: bool,
    completion_items: Vec<crate::completion::CompletionItem>,
    completion_selected: usize,
    workspace_paths: Vec<crate::completion::WorkspacePath>,
    completion_range: Range<usize>,
    completion_prefix: String,
    completion_generation: u64,
    diagnostics: Vec<crate::diagnostics::Diagnostic>,
    validation_diagnostics: Vec<crate::diagnostics::Diagnostic>,
    validation_revision: Option<u64>,
    symbols_open: bool,
    symbols_title: String,
    symbols: Vec<crate::symbols::SymbolLocation>,
    symbols_all: Vec<crate::symbols::SymbolLocation>,
    symbols_filter_active: bool,
    symbols_filter: Entity<crate::input::TextInput>,
    _symbols_filter_subscription: Subscription,
    symbol_selected: usize,
    workspace_symbols_open: bool,
    workspace_symbols_query: String,
    workspace_symbols_title: String,
    workspace_symbols_references: bool,
    workspace_symbols_filter_active: bool,
    workspace_symbols_filter: Entity<crate::input::TextInput>,
    _workspace_symbols_filter_subscription: Subscription,
    workspace_symbols: Vec<crate::symbols::WorkspaceSymbol>,
    workspace_symbol_selected: usize,
    hover_popup: Option<(crate::hover::Hover, Point<Pixels>)>,
    occurrences: Vec<Range<usize>>,
    brackets: Vec<Range<usize>>,
    bracket_colors: Vec<(Range<usize>, usize)>,
    /// Bracket colours bucketed by line so painting a line never scans the file.
    bracket_lines: LineBracketColors,
    /// Per-frame analysis caches. Scrolling re-renders without changing the
    /// buffer or caret, so these must not rescan the document every frame.
    occurrences_key: Option<(u64, usize, bool)>,
    brackets_key: Option<(u64, usize)>,
    signature_key: Option<(u64, usize, bool)>,
    signature_cache: Option<crate::signature::SignatureHelp>,
    hover_key: Option<(u64, usize)>,
    hover_cache: Option<Option<crate::hover::Hover>>,
    /// Active bracket-pair guide, recomputed only when the caret or revision
    /// changes. Scrolling re-renders without touching it.
    active_bracket_key: Option<(u64, usize)>,
    active_bracket_guide: Option<ActiveBracketGuide>,
    /// Test-only count of active-guide scans, so the cache test can prove a
    /// settled frame does not rescan. Not a global: tests run in parallel.
    #[cfg(test)]
    active_guide_scan_count: usize,
    /// Active-guide rules painted by the last frame. Rendered tests use this to
    /// prove the pair extent and that no persistent indentation guides remain.
    #[cfg(test)]
    painted_guides: Rc<RefCell<Vec<PaintedBracketGuide>>>,
    /// Visual row text origins painted by the last frame, for tests that prove
    /// continuation rows never restart at the text origin.
    #[cfg(test)]
    painted_rows: Rc<RefCell<Vec<PaintedTextRow>>>,
    aria_text: SharedString,
    syntax_language: Option<&'static str>,
    syntax_spans: std::sync::Arc<Vec<crate::syntax::Span>>,
    /// Spans bucketed per logical line so painting a line never scans the file.
    syntax_lines: LineSpans,
    /// Colors of the most recently painted line. The rendered tests use this to
    /// prove syntax highlighting actually reaches the glyph runs.
    last_painted_runs: Vec<gpui::Rgba>,
    /// CSS colour literals for the current buffer revision. Refreshed by the
    /// revision-keyed sync pass, never by a per-line paint.
    color_literals: Vec<ColorLiteral>,
    /// Screen-space swatch rectangles recorded by the most recent paint. Mouse
    /// handling tests this list before resolving a caret.
    color_swatches: Rc<RefCell<Vec<ColorSwatch>>>,
    color_picker: Option<ColorPickerSession>,
    color_restore_focus: bool,
    color_closed_focus: Option<FocusHandle>,
    rename_open: bool,
    rename_input: Entity<crate::input::TextInput>,
    rename_original: String,
    rename_targets: Vec<crate::rename::RenameFile>,
    rename_anchor: usize,
    rename_error: Option<String>,
    _rename_subscription: Subscription,
    code_actions_open: bool,
    code_actions: Vec<crate::code_actions::CodeAction>,
    code_action_selected: usize,
    selecting: bool,
    /// Logical line the current drag anchored on. A drag that reaches the
    /// gutter extends line-wise from this line, not from a gutter column.
    drag_anchor_line: Option<usize>,
    /// The pointer is over a row's gutter (left of its text origin). The root
    /// element paints this as the arrow cursor instead of the I-beam.
    gutter_hover: bool,
    reveal_caret: bool,
    find_open: bool,
    replace_open: bool,
    find_query: Entity<crate::input::TextInput>,
    replacement: Entity<crate::input::TextInput>,
    find_options: vela_core::search::Options,
    find_pattern: Option<vela_core::search::Pattern>,
    find_scope: Option<Range<usize>>,
    find_matches: vela_core::search::Highlights,
    find_error: Option<String>,
    find_revision: Option<u64>,
    find_anchor: usize,
    goto_open: bool,
    goto_input: Entity<crate::input::TextInput>,
    _goto_subscription: Subscription,
    palette_open: bool,
    context_menu: Option<Point<Pixels>>,
    palette_query: Entity<crate::input::TextInput>,
    palette_selected: usize,
    _palette_subscription: Subscription,
    k_chord: bool,
    _find_subscription: Subscription,
    blur_subscription: Option<Subscription>,
}
/// One visual (soft-wrapped) row of a logical line. `start..end` is the display
/// text this row carries, so the row shapes and paints exactly its own bytes.
/// Every hit-test and overlay maps through this range instead of through a
/// single unwrapped layout.
#[derive(Clone)]
struct PaintedRow {
    start: usize,
    end: usize,
    /// Row-local shaped layout; `layout.len()` is `end - start`.
    layout: Arc<WrappedLine>,
    /// Window-space origin of this row's first glyph cell. Continuation rows
    /// include the logical line's hanging indent, so they never restart at the
    /// text origin.
    origin: Point<Pixels>,
}

#[derive(Clone)]
struct PaintedLine {
    start: usize,
    end: usize,
    origin: Point<Pixels>,
    /// Whole-logical-line wrapped layout: the source of the row split points,
    /// the measured height, and the indentation width reused by continuation
    /// rows. Rows paint themselves; this layout is never painted directly.
    layout: Arc<WrappedLine>,
    rows: Vec<PaintedRow>,
    // Expanded tabs have several display byte offsets for one source byte.
    mapping: Vec<(usize, usize)>,
}

/// A window-space point resolved against the painted rows. `gutter` is true
/// when the point is left of the row's text origin, i.e. over the line-number
/// lane, and `x`/`y` are relative to the line's own origin.
struct LineHit {
    line: usize,
    x: Pixels,
    y: Pixels,
    gutter: bool,
}

/// How a left click on a row should be interpreted: a gutter press selects the
/// whole logical line, while a press over the code places a text caret.
enum RowClick {
    Gutter,
    Text(usize),
}

/// Swatch geometry for one detected colour literal, in window coordinates.
#[derive(Clone, Debug)]
struct ColorSwatch {
    range: Range<usize>,
    /// The painted square itself.
    bounds: Bounds<Pixels>,
    /// The whole reserved inline run: square plus both `0.2em` margins. It
    /// starts where the value glyph would sit without the decoration and ends
    /// at the literal's first glyph.
    #[cfg(test)]
    reserved: Bounds<Pixels>,
    /// Code font size (`em`) the square was sized from.
    #[cfg(test)]
    font_size: Pixels,
    /// Border width and corner radius actually painted, recorded so tests can
    /// assert the real square instead of a parallel constant.
    #[cfg(test)]
    border: f32,
    #[cfg(test)]
    radius: f32,
}

/// The colour picker popup that owns one literal until it commits or cancels.
/// The picker stays mounted for the whole session; live changes are written
/// through the buffer's marked-text transaction so the drag collapses into a
/// single undo step.
struct ColorPickerSession {
    picker: Entity<ColorPicker>,
    picker_id: EntityId,
    range: Range<usize>,
    original: String,
    focus: FocusHandle,
    anchor: Point<Pixels>,
    anchor_offset: usize,
    caret_offset: usize,
    revision: u64,
    _subscription: Subscription,
}

/// VS Code's `.colorpicker-color-decoration` is an inline element:
/// `0.8em` square, `1px` border, `0.2em` horizontal margins. It therefore
/// reserves `1.2em` of inline width and pushes the value text to its right
/// instead of shrinking into the whitespace before it.
const SWATCH_SIZE_EM: f32 = 0.8;
const SWATCH_MARGIN_EM: f32 = 0.2;
const SWATCH_BORDER: f32 = 1.0;
const SWATCH_RADIUS: f32 = 1.0;
const SWATCH_CHECKER_CELL: f32 = 3.0;
/// Conservative panel height used only to decide above/below placement.
const PICKER_ESTIMATED_HEIGHT: f32 = 330.0;
const PICKER_PANEL_WIDTH: f32 = 230.0;
impl PaintedLine {
    fn source_index(&self, display: usize) -> usize {
        self.start
            + self
                .mapping
                .iter()
                .rev()
                .find(|(d, _)| *d <= display)
                .map(|(_, s)| *s)
                .unwrap_or(0)
    }
    fn display_index(&self, source: usize) -> usize {
        self.mapping
            .iter()
            .find(|(_, s)| self.start + *s >= source)
            .map(|(d, _)| *d)
            .unwrap_or(self.layout.len())
    }
    /// Display range of the inline placeholder run that precedes `source`.
    ///
    /// `source` must start a colour literal that `display_line` inserted a
    /// placeholder for. Every placeholder index names the literal's offset, and
    /// so does the literal's own first glyph; the first mapped offset past the
    /// literal therefore lands one display position after that glyph.
    fn placeholder(&self, source: usize) -> Option<Range<usize>> {
        let start = self.display_index(source);
        let local = source.checked_sub(self.start)?;
        let glyph = self
            .mapping
            .iter()
            .find(|(_, mapped)| *mapped > local)
            .map(|(display, _)| display.saturating_sub(1))
            .unwrap_or(self.layout.len())
            .max(start);
        (glyph > start).then_some(start..glyph)
    }
    /// Visual row carrying `display`. A soft break belongs to the row that
    /// starts there, so a caret at the break paints at the next row's origin
    /// instead of at the previous row's right edge.
    fn row_index_for_display(&self, display: usize) -> usize {
        self.rows
            .iter()
            .position(|row| display < row.end)
            .unwrap_or_else(|| self.rows.len().saturating_sub(1))
    }
    /// Visual row owning a y offset from the line's origin.
    fn row_index_for_y(&self, y: Pixels) -> usize {
        ((y.max(px(0.)) / px(LINE_HEIGHT)) as usize).min(self.rows.len().saturating_sub(1))
    }
    /// Window-space position of a display offset. The row's own origin already
    /// carries its hanging indent and y offset.
    fn position(&self, display: usize) -> Option<Point<Pixels>> {
        let row = self.rows.get(self.row_index_for_display(display))?;
        let local = display.saturating_sub(row.start).min(row.end - row.start);
        row.layout
            .position_for_index(local, px(LINE_HEIGHT))
            .map(|position| row.origin + position)
    }
    /// Window-space x span the source `range` occupies on `row`, or `None`
    /// when the range does not touch the row. A selection spanning a soft wrap
    /// yields one span per row, each starting at that row's own origin.
    fn range_on_row(&self, row: &PaintedRow, range: &Range<usize>) -> Option<(Pixels, Pixels)> {
        // Resolve the source range through the display map first: the reserved
        // placeholder run belongs to the literal's first byte, so a selection
        // that includes that byte paints the run as one continuous span.
        let start = self.display_index(range.start).clamp(row.start, row.end);
        let end = self.display_index(range.end).clamp(row.start, row.end);
        if start >= end {
            return None;
        }
        let layout = &row.layout.unwrapped_layout;
        let left = row.origin.x + layout.x_for_index(start - row.start);
        let right = row.origin.x + layout.x_for_index(end - row.start);
        Some((left, right))
    }
    /// Resolves a point relative to the line's origin to the display offset
    /// under it. `x` left of a continuation row's indent clamps to that row's
    /// first character; x past a row's last glyph clamps to that row's end.
    fn display_at(&self, x: Pixels, y: Pixels) -> usize {
        let Some(row) = self.rows.get(self.row_index_for_y(y)) else {
            return 0;
        };
        let x_local = x - (row.origin.x - self.origin.x);
        if x_local < px(0.) {
            return row.start;
        }
        row.start + row.layout.unwrapped_layout.closest_index_for_x(x_local)
    }
}

/// Shaped visual rows for one logical line. The row split comes from GPUI's
/// `wrap_boundaries`; each row is shaped on its own byte range so the editor
/// can paint it at its own x. Cached per line so scrolling, caret blinking and
/// repainting never re-shape the line or any of its rows.
struct CachedLineRows {
    /// Whole-line wrapped layout the rows were split from. Kept here so a
    /// cached line does not need a fresh shape just to paint its guide.
    whole: Arc<WrappedLine>,
    rows: Vec<CachedRow>,
}

struct CachedRow {
    start: usize,
    end: usize,
    /// Offset from the logical line's text origin. Continuation rows carry the
    /// line's own leading indentation (VS Code's `wrappingIndent: "same"`).
    x: Pixels,
    layout: Arc<WrappedLine>,
}

/// The geometry a cached row layout was shaped under. The split points and the
/// hanging indent both come from the wrap width, and the glyph advances from
/// the font size, so a change to either invalidates every cached row.
#[derive(Clone, Copy, PartialEq, Eq)]
struct RowCacheKey {
    wrap_width: u32,
    font_size: u32,
}

/// Row layouts for the visible lines, keyed by logical line index. Guarded by
/// a revision/width/font key plus a hash of the line's styled runs, so a
/// theme or syntax-color change cannot leave stale decoration colors behind.
#[derive(Default)]
struct RowLayoutCache {
    key: Option<RowCacheKey>,
    lines: HashMap<usize, (u64, Arc<CachedLineRows>)>,
}

/// Bound on cached lines. Only on-screen lines are ever inserted, so this is
/// reached only by scrolling through a very tall file; dropping the map then
/// costs one frame of shaping, never correctness.
const ROW_CACHE_LINES: usize = 4096;

impl RowLayoutCache {
    fn get(&mut self, key: RowCacheKey, line: usize, runs_key: u64) -> Option<Arc<CachedLineRows>> {
        if self.key != Some(key) {
            self.key = Some(key);
            self.lines.clear();
        }
        match self.lines.get(&line) {
            Some((cached, rows)) if *cached == runs_key => Some(rows.clone()),
            _ => None,
        }
    }

    fn insert(
        &mut self,
        key: RowCacheKey,
        line: usize,
        runs_key: u64,
        rows: Arc<CachedLineRows>,
    ) -> Arc<CachedLineRows> {
        if self.key != Some(key) {
            self.key = Some(key);
            self.lines.clear();
        }
        if self.lines.len() >= ROW_CACHE_LINES && !self.lines.contains_key(&line) {
            self.lines.clear();
        }
        self.lines.insert(line, (runs_key, rows.clone()));
        rows
    }
}

fn quick_suggestion_trigger(rel: &str, typed: char, text: &str, caret: usize) -> bool {
    if typed.is_alphanumeric() || matches!(typed, '_' | '$' | '.') {
        return true;
    }
    let extension = rel.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    let triggered = match extension.as_str() {
        "css" | "scss" | "less" => typed == '-',
        "html" | "htm" | "xml" => {
            // `<` starts a tag wherever it appears; the attribute/value
            // triggers only count inside an unclosed start tag, so prose
            // (`a = b`, a quoted sentence) does not pop the list.
            typed == '<'
                || (matches!(typed, '-' | ':' | ' ' | '=' | '"' | '\'' | '>')
                    && crate::completion::html_caret_inside_tag(text, caret))
        }
        _ => false,
    };
    // An Emmet abbreviation can end in punctuation no semantic trigger knows
    // ('!', '}', '%', ...). Ask the competitor the popup uses about the exact
    // caret context instead of enabling every punctuation keystroke.
    triggered || crate::completion::emmet_suggestion_at(text, caret, rel)
}

fn quick_suggestion_in_comment(text: &str, caret: usize) -> bool {
    let comments = crate::semantic::mask_comments(text);
    let caret = caret.min(text.len());
    text[caret..].chars().next().is_some_and(|ch| !ch.is_whitespace())
        && comments[caret..]
            .chars()
            .next()
            .is_some_and(char::is_whitespace)
}

const CARET_FRAME: Duration = Duration::from_millis(16);
const CARET_HOLD_FRAMES: u32 = 33;
const CARET_FADE_STEP: f32 = 16.0 / 140.0;

/// Monaco's `cursorBlinking: smooth` fades the caret instead of hard-toggling.
/// Opacity fades over ~140 ms after each ~530 ms hold; typing resets it fully
/// visible for the next hold.
struct SmoothCaret {
    opacity: f32,
    target: f32,
    remaining: u32,
    running: bool,
    generation: u64,
}

impl SmoothCaret {
    fn new(_: &mut Context<Self>) -> Self {
        Self {
            opacity: 1.,
            target: 1.,
            remaining: CARET_HOLD_FRAMES,
            running: false,
            generation: 0,
        }
    }

    fn tick(&mut self) {
        if self.remaining == 0 {
            self.target = if self.target > 0.5 { 0. } else { 1. };
            self.remaining = CARET_HOLD_FRAMES;
        } else {
            self.remaining -= 1;
        }
        if self.opacity < self.target {
            self.opacity = (self.opacity + CARET_FADE_STEP).min(self.target);
        } else if self.opacity > self.target {
            self.opacity = (self.opacity - CARET_FADE_STEP).max(self.target);
        }
    }

    fn update_state(&mut self, focused: bool, cx: &mut Context<Self>) {
        if !focused {
            if self.running {
                self.running = false;
                self.generation = self.generation.wrapping_add(1);
            }
            if self.opacity < 1. || self.target < 1. {
                self.opacity = 1.;
                self.target = 1.;
                self.remaining = CARET_HOLD_FRAMES;
                cx.notify();
            }
            return;
        }
        if self.running {
            return;
        }
        self.running = true;
        self.opacity = 1.;
        self.target = 1.;
        self.remaining = CARET_HOLD_FRAMES;
        self.generation = self.generation.wrapping_add(1);
        let generation = self.generation;
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(CARET_FRAME).await;
                let keep = this
                    .update(cx, |caret, cx| {
                        if !caret.running || caret.generation != generation {
                            return false;
                        }
                        caret.tick();
                        cx.notify();
                        true
                    })
                    .unwrap_or(false);
                if !keep {
                    break;
                }
            }
        })
        .detach();
        cx.notify();
    }

    fn reset_values(&mut self) {
        self.opacity = 1.;
        self.target = 1.;
        self.remaining = CARET_HOLD_FRAMES;
    }

    fn reset(&mut self, cx: &mut Context<Self>) {
        self.reset_values();
        cx.notify();
    }

    fn opacity(&self) -> f32 {
        self.opacity
    }
}

fn comment_auto_close(rel: &str, text: &str, caret: usize) -> bool {
    let extension = rel.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    if !matches!(extension.as_str(), "js" | "mjs" | "cjs" | "jsx" | "ts" | "tsx") {
        return false;
    }
    if !text[..caret].ends_with("/*") {
        return false;
    }
    let strings = crate::object_keys::mask_strings(text);
    let caret = caret.min(text.len());
    !(text[caret..].chars().next().is_some_and(|ch| !ch.is_whitespace())
        && strings[caret..]
            .chars()
            .next()
            .is_some_and(char::is_whitespace))
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct CommentConfig {
    line: Option<&'static str>,
    block: Option<(&'static str, &'static str)>,
}

/// Monaco's bundled language configurations for the file types Vela opens.
/// Languages without a line-comment token (CSS, HTML/XML, Markdown) fall back
/// to a block comment when `Cmd+/` is pressed, exactly like Monaco's
/// `toggleLineComment` command.
fn comment_config(rel: &str) -> CommentConfig {
    let extension = rel.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    let slash = CommentConfig {
        line: Some("//"),
        block: Some(("/*", "*/")),
    };
    match extension.as_str() {
        "js" | "mjs" | "cjs" | "jsx" | "ts" | "mts" | "cts" | "tsx" | "json" | "jsonc"
        | "java" | "c" | "h" | "cc" | "cpp" | "cxx" | "hpp" | "cs" | "go" | "rs" | "swift"
        | "kt" | "kts" | "scala" => slash,
        "php" => slash,
        "css" => CommentConfig {
            line: None,
            block: Some(("/*", "*/")),
        },
        "scss" | "less" => slash,
        "html" | "htm" | "xml" | "svg" | "md" | "markdown" => CommentConfig {
            line: None,
            block: Some(("<!--", "-->")),
        },
        "py" | "pyi" | "sh" | "bash" | "zsh" | "fish" | "yaml" | "yml" | "toml"
        | "dockerfile" | "makefile" => CommentConfig {
            line: Some("#"),
            block: None,
        },
        "ini" | "cfg" | "conf" => CommentConfig {
            line: Some(";"),
            block: None,
        },
        "sql" => CommentConfig {
            line: Some("--"),
            block: Some(("/*", "*/")),
        },
        "rb" => CommentConfig {
            line: Some("#"),
            block: None,
        },
        _ => CommentConfig::default(),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct CommentToggle {
    edits: Vec<(Range<usize>, String)>,
    selection: Range<usize>,
}

fn comment_toggle_for(
    rel: &str,
    text: &str,
    selected: Range<usize>,
    block_only: bool,
) -> Option<CommentToggle> {
    let config = comment_config(rel);
    let selected = normalize_range(text, selected);
    if !block_only && let Some(line) = config.line {
        return Some(toggle_line_comments(text, selected, line));
    }
    let (start, end) = config.block?;
    toggle_block_comment(text, selected, start, end)
}

fn normalize_range(text: &str, selected: Range<usize>) -> Range<usize> {
    let start = selected.start.min(text.len());
    let end = selected.end.min(text.len()).max(start);
    start..end
}

/// (line start, content end) for the line containing `offset`.
fn comment_line_bounds(text: &str, offset: usize) -> (usize, usize) {
    let offset = offset.min(text.len());
    let start = text[..offset].rfind('\n').map_or(0, |index| index + 1);
    let end = text[start..]
        .find('\n')
        .map_or(text.len(), |index| start + index);
    (start, end)
}

fn comment_line_spans(text: &str, selected: Range<usize>) -> Vec<(usize, usize)> {
    let Range { start, end } = normalize_range(text, selected);
    let (start_line, _) = comment_line_bounds(text, start);
    let end_probe = if end > start && (end == text.len() || text.as_bytes().get(end) == Some(&b'\n'))
    {
        end.saturating_sub(1)
    } else {
        end
    };
    let (end_line, _) = comment_line_bounds(text, end_probe);
    let mut spans = Vec::new();
    let mut cursor = start_line;
    loop {
        let (line_start, line_end) = comment_line_bounds(text, cursor);
        spans.push((line_start, line_end));
        if line_start >= end_line {
            break;
        }
        cursor = line_end + 1;
    }
    spans
}

fn comment_first_non_whitespace(text: &str, line_start: usize, line_end: usize) -> usize {
    text[line_start..line_end]
        .char_indices()
        .find(|(_, ch)| !ch.is_whitespace())
        .map_or(line_end, |(index, _)| line_start + index)
}

fn comment_visual_column(line: &str, offset: usize, tab_size: usize) -> usize {
    let mut column = 0usize;
    for ch in line[..offset.min(line.len())].chars() {
        column = if ch == '\t' {
            column + (tab_size - column % tab_size)
        } else {
            column + 1
        };
    }
    column
}

fn comment_offset_at_column(line: &str, target: usize, tab_size: usize) -> usize {
    let mut column = 0usize;
    for (index, ch) in line.char_indices() {
        if column >= target {
            return index;
        }
        let next = if ch == '\t' {
            column + (tab_size - column % tab_size)
        } else {
            column + 1
        };
        if next > target {
            return index;
        }
        column = next;
        if column == target {
            return index + ch.len_utf8();
        }
    }
    line.len()
}

fn toggle_line_comments(text: &str, selected: Range<usize>, token: &str) -> CommentToggle {
    let collapsed = selected.start == selected.end;
    let caret_at_eol = collapsed && {
        let (_, end) = comment_line_bounds(text, selected.start);
        selected.start == end
    };
    let spans = comment_line_spans(text, selected.clone());
    let candidates = spans
        .iter()
        .copied()
        .filter(|(start, end)| !text[*start..*end].trim().is_empty())
        .collect::<Vec<_>>();
    let all_whitespace = candidates.is_empty();
    let remove = !all_whitespace
        && candidates.iter().all(|(start, end)| {
            let first = comment_first_non_whitespace(text, *start, *end);
            text[first..*end].starts_with(token)
        });

    let target_lines = if remove || !all_whitespace {
        candidates
    } else {
        spans.clone()
    };
    let columns = target_lines
        .iter()
        .map(|(start, end)| {
            let first = if remove || !all_whitespace {
                comment_first_non_whitespace(text, *start, *end)
            } else {
                *end
            };
            let line = &text[*start..*end];
            comment_visual_column(line, first - *start, 2)
        })
        .collect::<Vec<_>>();
    let target_column = columns
        .iter()
        .copied()
        .min()
        .map_or(0, |column| column - column % 2);

    let mut edits = Vec::new();
    for ((line_start, line_end), column) in target_lines.iter().zip(columns.iter()) {
        if remove {
            let first = comment_first_non_whitespace(text, *line_start, *line_end);
            let mut end = first + token.len();
            if text.as_bytes().get(end) == Some(&b' ') {
                end += 1;
            }
            edits.push((first..end, String::new()));
        } else {
            let offset = if *column == target_column && !all_whitespace {
                comment_first_non_whitespace(text, *line_start, *line_end)
            } else {
                let line = &text[*line_start..*line_end];
                *line_start + comment_offset_at_column(line, target_column, 2)
            };
            edits.push((offset..offset, format!("{token} ")));
        }
    }
    let selection = map_comment_range(text, selected, &edits, caret_at_eol);
    CommentToggle { edits, selection }
}

fn toggle_block_comment(
    text: &str,
    selected: Range<usize>,
    start_token: &str,
    end_token: &str,
) -> Option<CommentToggle> {
    let (start_line, start_end) = comment_line_bounds(text, selected.start);
    let end_probe = if selected.end > selected.start
        && (selected.end == text.len() || text.as_bytes().get(selected.end) == Some(&b'\n'))
    {
        selected.end.saturating_sub(1)
    } else {
        selected.end
    };
    let (end_line, end_end) = comment_line_bounds(text, end_probe);

    let start_line_text = &text[start_line..start_end];
    let relative_start = selected.start.saturating_sub(start_line);
    let start_search_end = (relative_start + start_token.len()).min(start_line_text.len());
    let start_index = start_line_text[..start_search_end].rfind(start_token);
    let end_line_text = &text[end_line..end_end];
    let relative_end = selected.end.saturating_sub(end_line).min(end_line_text.len());
    let end_search_start = relative_end.saturating_sub(end_token.len());
    let end_index = end_line_text[end_search_start..]
        .find(end_token)
        .map(|index| end_search_start + index);

    if let (Some(start_index), Some(end_index)) = (start_index, end_index) {
        let start_offset = start_line + start_index;
        let end_offset = end_line + end_index;
        if start_offset + start_token.len() <= end_offset {
            let mut start_delete_end = start_offset + start_token.len();
            if text.as_bytes().get(start_delete_end) == Some(&b' ') {
                start_delete_end += 1;
            }
            let mut end_delete_start = end_offset;
            if end_delete_start > 0 && text.as_bytes().get(end_delete_start - 1) == Some(&b' ') {
                end_delete_start -= 1;
            }
            let edits = vec![
                (start_offset..start_delete_end, String::new()),
                (end_delete_start..end_offset + end_token.len(), String::new()),
            ];
            let selection = map_comment_range(text, selected, &edits, false);
            return Some(CommentToggle { edits, selection });
        }
    }

    let wrap_start = comment_first_non_whitespace(text, start_line, start_end);
    let wrap_end = end_end;
    let edits = if wrap_start == wrap_end {
        vec![(wrap_start..wrap_end, format!("{start_token}  {end_token}"))]
    } else {
        vec![
            (wrap_start..wrap_start, format!("{start_token} ")),
            (wrap_end..wrap_end, format!(" {end_token}")),
        ]
    };
    let selection = if wrap_start == wrap_end {
        let caret = wrap_start + start_token.len() + 1;
        caret..caret
    } else {
        let mapped_start = map_comment_offset(text, wrap_start, &edits, false)
            + start_token.len()
            + 1;
        let mapped_end = map_comment_offset(text, wrap_end, &edits, false);
        mapped_start..mapped_end
    };
    Some(CommentToggle { edits, selection })
}

/// Literal find matches for Monaco's multi-cursor commands. A collapsed
/// invocation expands to the word and forces case-sensitive whole-word
/// matching; a non-empty selection uses the Find widget's case/whole-word
/// options, matching `MultiCursorSession.create`.
fn find_occurrences(
    text: &str,
    needle: &str,
    match_case: bool,
    whole_word: bool,
) -> Vec<Range<usize>> {
    if needle.is_empty() {
        return Vec::new();
    }
    let mut ranges = Vec::new();
    let mut cursor = 0usize;
    while cursor <= text.len() {
        let Some(found) = find_literal(&text[cursor..], needle, match_case) else {
            break;
        };
        let start = cursor + found;
        let end = start + needle.len();
        if !whole_word || occurrence_is_whole_word(text, start, end) {
            ranges.push(start..end);
        }
        let next = end.max(start + text[start..].chars().next().map_or(1, char::len_utf8));
        if next <= cursor {
            break;
        }
        cursor = next;
    }
    ranges
}

fn find_literal(haystack: &str, needle: &str, match_case: bool) -> Option<usize> {
    if match_case || !needle.is_ascii() {
        return haystack.find(needle);
    }
    let haystack = haystack.as_bytes();
    let needle = needle.as_bytes();
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    (0..=haystack.len() - needle.len())
        .find(|start| haystack[*start..*start + needle.len()].eq_ignore_ascii_case(needle))
}

/// Monaco's Add Selection to Previous Find Match searches backwards from the
/// earliest current selection start without wrapping.
fn previous_occurrence(
    text: &str,
    ranges: &[Range<usize>],
    needle: &str,
) -> Option<Range<usize>> {
    if needle.is_empty() {
        return None;
    }
    let start = ranges.iter().map(|range| range.start).min()?;
    text[..start]
        .rfind(needle)
        .map(|found| found..found + needle.len())
}

/// Monaco's Move Last Selection to Next Find Match searches forwards from the
/// latest current selection end without wrapping.
fn next_occurrence_after(
    text: &str,
    ranges: &[Range<usize>],
    needle: &str,
) -> Option<Range<usize>> {
    if needle.is_empty() {
        return None;
    }
    let end = ranges.iter().map(|range| range.end).max()?;
    text.get(end..)
        .and_then(|tail| tail.find(needle))
        .map(|found| end + found..end + found + needle.len())
}

fn occurrence_is_whole_word(text: &str, start: usize, end: usize) -> bool {
    let word = |ch: char| ch.is_alphanumeric() || ch == '_';
    !text[..start].chars().next_back().is_some_and(word)
        && !text[end..].chars().next().is_some_and(word)
}

/// Translate an offset one logical line up/down at the same grapheme column,
/// matching the editor's ordinary vertical caret movement.
fn translate_line_offset(text: &str, offset: usize, up: bool) -> Option<usize> {
    let offset = offset.min(text.len());
    let line_start = text[..offset].rfind('\n').map_or(0, |index| index + 1);
    let column = text[line_start..offset].graphemes(true).count();
    let (target_start, target_end) = if up {
        if line_start == 0 {
            return None;
        }
        let target_end = line_start - 1;
        let target_start = text[..target_end].rfind('\n').map_or(0, |index| index + 1);
        (target_start, target_end)
    } else {
        let line_end = text[line_start..]
            .find('\n')
            .map_or(text.len(), |index| line_start + index);
        if line_end >= text.len() {
            return None;
        }
        let target_start = line_end + 1;
        let target_end = text[target_start..]
            .find('\n')
            .map_or(text.len(), |index| target_start + index);
        (target_start, target_end)
    };
    let line = &text[target_start..target_end];
    let column = line
        .grapheme_indices(true)
        .nth(column)
        .map(|(index, _)| index)
        .unwrap_or(line.len());
    Some(target_start + column)
}

fn map_comment_range(
    text: &str,
    selected: Range<usize>,
    edits: &[(Range<usize>, String)],
    shift_equality: bool,
) -> Range<usize> {
    let start = map_comment_offset(text, selected.start, edits, shift_equality);
    let end = map_comment_offset(text, selected.end, edits, shift_equality);
    start..end.max(start)
}

fn map_comment_offset(
    _text: &str,
    offset: usize,
    edits: &[(Range<usize>, String)],
    shift_equality: bool,
) -> usize {
    let mut delta = 0i64;
    for (range, replacement) in edits {
        if range.is_empty() {
            if offset > range.start || (shift_equality && offset == range.start) {
                delta += replacement.len() as i64;
            }
        } else if offset >= range.end {
            delta -= (range.end - range.start) as i64;
        } else if offset > range.start {
            return (range.start as i64 + delta).max(0) as usize;
        }
    }
    (offset as i64 + delta).max(0) as usize
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PairAction {
    Insert(char),
    Skip,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum QuoteRule {
    Always,
    NotString,
    NotStringOrComment,
    Never,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PairPolicy {
    parens: bool,
    brackets: bool,
    braces: bool,
    angle: bool,
    surround_angle: bool,
    /// HTML/XML attribute typing: `=` completes an attribute name with `=""`,
    /// and quotes pair only between attributes (not in prose or values).
    html_tag: bool,
    double_quote: QuoteRule,
    single_quote: QuoteRule,
    backtick: QuoteRule,
}

fn auto_pair_policy(rel: &str) -> PairPolicy {
    let extension = rel.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    let all = PairPolicy {
        parens: true,
        brackets: true,
        braces: true,
        angle: false,
        surround_angle: false,
        html_tag: false,
        double_quote: QuoteRule::Always,
        single_quote: QuoteRule::Always,
        backtick: QuoteRule::Never,
    };
    match extension.as_str() {
        "js" | "mjs" | "cjs" | "jsx" | "ts" | "tsx" | "typescript" | "javascript" => PairPolicy {
            double_quote: QuoteRule::NotString,
            single_quote: QuoteRule::NotStringOrComment,
            backtick: QuoteRule::NotStringOrComment,
            ..all
        },
        "json" => PairPolicy {
            parens: false,
            brackets: true,
            braces: true,
            angle: false,
            surround_angle: false,
            html_tag: false,
            double_quote: QuoteRule::NotString,
            single_quote: QuoteRule::Never,
            backtick: QuoteRule::Never,
        },
        "html" | "htm" | "xml" => PairPolicy {
            angle: false,
            surround_angle: true,
            html_tag: true,
            ..all
        },
        "css" | "scss" | "less" => PairPolicy {
            double_quote: QuoteRule::NotStringOrComment,
            single_quote: QuoteRule::NotStringOrComment,
            ..all
        },
        "md" | "markdown" => PairPolicy {
            angle: true,
            surround_angle: false,
            double_quote: QuoteRule::Never,
            single_quote: QuoteRule::Never,
            backtick: QuoteRule::Never,
            ..all
        },
        "py" | "python" => PairPolicy {
            double_quote: QuoteRule::NotString,
            single_quote: QuoteRule::NotStringOrComment,
            ..all
        },
        "sh" | "bash" | "zsh" | "shell" | "shellscript" => PairPolicy {
            backtick: QuoteRule::Always,
            ..all
        },
        _ => all,
    }
}

fn pair_context(text: &str, caret: usize) -> (bool, bool) {
    let comments = crate::semantic::mask_comments(text);
    let strings = crate::object_keys::mask_strings(text);
    let caret = caret.min(text.len());
    let original = text[caret..].chars().next();
    let hidden_in_string = strings[caret..].chars().next();
    let inside_string = original.is_some_and(|ch| !ch.is_whitespace())
        && hidden_in_string.is_some_and(char::is_whitespace);
    let hidden_in_comment = comments[caret..].chars().next();
    let inside_comment = !inside_string
        && original.is_some_and(|ch| !ch.is_whitespace())
        && hidden_in_comment.is_some_and(char::is_whitespace);
    (inside_string, inside_comment)
}

fn quote_allowed(rule: QuoteRule, inside_string: bool, inside_comment: bool) -> bool {
    match rule {
        QuoteRule::Always => true,
        QuoteRule::NotString => !inside_string,
        QuoteRule::NotStringOrComment => !inside_string && !inside_comment,
        QuoteRule::Never => false,
    }
}

fn pair_close_for_angle(typed: char, policy: PairPolicy, angle: bool) -> Option<char> {
    match typed {
        '(' if policy.parens => Some(')'),
        '[' if policy.brackets => Some(']'),
        '{' if policy.braces => Some('}'),
        '<' if angle => Some('>'),
        _ => None,
    }
}

fn pair_close_for(typed: char, policy: PairPolicy) -> Option<char> {
    pair_close_for_angle(typed, policy, policy.angle)
}

fn surround_close_for(typed: char, policy: PairPolicy) -> Option<char> {
    match typed {
        '\'' if policy.single_quote != QuoteRule::Never => Some('\''),
        '"' if policy.double_quote != QuoteRule::Never => Some('"'),
        '`' if policy.backtick != QuoteRule::Never => Some('`'),
        _ => pair_close_for_angle(typed, policy, policy.surround_angle),
    }
}

fn auto_pair_action(
    typed: char,
    text: &str,
    caret: usize,
    policy: PairPolicy,
    inside_string: bool,
    inside_comment: bool,
) -> Option<PairAction> {
    let close = match typed {
        ')' if policy.parens => return (text[caret..].starts_with(')')).then_some(PairAction::Skip),
        ']' if policy.brackets => return (text[caret..].starts_with(']')).then_some(PairAction::Skip),
        '}' if policy.braces => return (text[caret..].starts_with('}')).then_some(PairAction::Skip),
        '>' if policy.angle => return (text[caret..].starts_with('>')).then_some(PairAction::Skip),
        '\'' | '"' | '`' => {
            let rule = match typed {
                '\'' => policy.single_quote,
                '"' => policy.double_quote,
                _ => policy.backtick,
            };
            if !quote_allowed(rule, inside_string, inside_comment) {
                return text[caret..]
                    .starts_with(typed)
                    .then_some(PairAction::Skip);
            }
            typed
        }
        _ => pair_close_for(typed, policy)?,
    };
    if text[caret..].starts_with(close) {
        return Some(PairAction::Skip);
    }
    if matches!(typed, '\'' | '"' | '`')
        && text[..caret]
            .chars()
            .next_back()
            .is_some_and(char::is_alphanumeric)
    {
        return None;
    }
    Some(PairAction::Insert(close))
}

fn auto_pair_erase(text: &str, caret: usize, angle: bool) -> Option<std::ops::Range<usize>> {
    let previous = text[..caret].chars().next_back()?;
    let next = text[caret..].chars().next()?;
    let paired = matches!(
        (previous, next),
        ('(', ')') | ('[', ']') | ('{', '}') | ('"', '"') | ('\'', '\'') | ('`', '`')
    ) || (angle && (previous, next) == ('<', '>'));
    paired.then(|| caret - previous.len_utf8()..caret + next.len_utf8())
}

/// One keystroke's VS Code-style HTML typing rule.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HtmlTypingAction {
    /// `=` after an attribute name: insert `=""` with the caret between the
    /// quotes (no duplication, no second `=`).
    AttributeEquals,
    /// Insert the typed quote plus its pair with the caret between.
    Pair(char),
    /// Type over the matching quote already at the caret instead of doubling.
    Skip,
    /// Insert the character plainly (prose, attribute values, after `\`).
    Plain,
}

fn is_html_name_char(ch: char) -> bool {
    ch.is_alphanumeric() || matches!(ch, '-' | '_' | ':' | '.')
}

/// `=` completes the attribute name with `=""`; quotes pair only between
/// attributes and step over an existing closing quote. Prose, values and
/// comments get a plain character, and nothing pairs after an escape.
fn html_typing_action(typed: char, text: &str, caret: usize) -> HtmlTypingAction {
    let caret = caret.min(text.len());
    if typed == '=' {
        let Some(context) = crate::completion::html_tag_caret(text, caret) else {
            return HtmlTypingAction::Plain;
        };
        let previous = text[..caret].chars().next_back();
        return if context.attribute_name
            && previous.is_some_and(is_html_name_char)
            && !matches!(text[caret..].chars().next(), Some('"' | '\''))
        {
            HtmlTypingAction::AttributeEquals
        } else {
            HtmlTypingAction::Plain
        };
    }
    if !matches!(typed, '"' | '\'') {
        return HtmlTypingAction::Plain;
    }
    let escaped = text[..caret].ends_with('\\');
    if !escaped && text[caret..].starts_with(typed) {
        return HtmlTypingAction::Skip;
    }
    if !escaped && crate::completion::html_tag_caret(text, caret).is_some() {
        HtmlTypingAction::Pair(typed)
    } else {
        HtmlTypingAction::Plain
    }
}

fn html_open_tag(line: &str) -> bool {
    let Some(start) = line.rfind('<') else {
        return false;
    };
    let tag = &line[start..];
    tag.ends_with('>')
        && !tag.starts_with("</")
        && !tag.starts_with("<!")
        && !tag.trim_end_matches('>').trim_end().ends_with('/')
}

fn enter_indent(rel: &str, text: &str, caret: usize) -> Option<String> {
    let extension = rel.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    if matches!(extension.as_str(), "md" | "markdown" | "yaml" | "yml") {
        return None;
    }
    let caret = caret.min(text.len());
    let line_start = text[..caret].rfind('\n').map_or(0, |index| index + 1);
    let line = &text[line_start..caret];
    let base = &line[..line.len() - line.trim_start().len()];
    let code = line.trim_end().trim_start();
    let python = matches!(extension.as_str(), "py" | "python");
    let html = matches!(extension.as_str(), "html" | "htm" | "xml");
    let opens = code.ends_with(['{', '[', '('])
        || (python && code.ends_with(':'))
        || (html && html_open_tag(code));
    let next = text[caret..].chars().find(|ch| !ch.is_whitespace());
    let closes = matches!(next, Some('}' | ']' | ')'))
        || (html && text[caret..].trim_start().starts_with("</"));
    let step = format!("{base}  ");
    match (opens, closes) {
        (true, true) => Some(format!("\n{step}\n{base}")),
        (true, false) => Some(format!("\n{step}")),
        (false, true) => Some(format!("\n{base}")),
        (false, false) => None,
    }
}

/// Monaco's Go to Line parser: `line`, `line,col`, `line:col` and `line#col`.
/// Non-positive line numbers count back from the end (`-1` is the last line).
fn parse_goto_line(value: &str, line_count: usize) -> Option<(usize, usize)> {
    let value = value.trim();
    let value = value.strip_prefix(':').unwrap_or(value).trim();
    if value.is_empty() {
        return None;
    }
    let numbers = value
        .split([',', ':', '#'])
        .filter_map(|part| part.trim().parse::<i64>().ok())
        .collect::<Vec<_>>();
    let raw = *numbers.first()?;
    let line = if raw > 0 {
        raw
    } else {
        line_count as i64 + 1 + raw
    };
    if line <= 0 || line > line_count as i64 {
        return None;
    }
    let column = numbers.get(1).copied().filter(|value| *value > 0).unwrap_or(1);
    Some((line as usize, column as usize))
}

fn goto_line_offset(text: &str, value: &str) -> Option<usize> {
    let line_count = text.bytes().filter(|byte| *byte == b'\n').count() + 1;
    let (line, column) = parse_goto_line(value, line_count)?;
    let line_start = if line == 1 {
        0
    } else {
        text.match_indices('\n').nth(line - 2).map(|(index, _)| index + 1)?
    };
    let line_end = text[line_start..]
        .find('\n')
        .map_or(text.len(), |offset| line_start + offset);
    let line_text = &text[line_start..line_end];
    Some(
        line_text
            .grapheme_indices(true)
            .nth(column - 1)
            .map(|(index, _)| line_start + index)
            .unwrap_or(line_end),
    )
}

const PALETTE_COMMANDS: &[&str] = &[
    "Format Document",
    "Format Selection",
    "Find",
    "Replace",
    "Fold",
    "Unfold",
    "Toggle Fold",
    "Fold Recursively",
    "Unfold Recursively",
    "Toggle Fold Recursively",
    "Fold All",
    "Unfold All",
    "Fold All Block Comments",
    "Fold All Regions",
    "Unfold All Regions",
    "Fold All Except Selected",
    "Unfold All Except Selected",
    "Go to Line/Column",
    "Toggle Line Comment",
    "Toggle Block Comment",
    "Select All Occurrences",
    "Add Selection to Next Find Match",
    "Add Selection to Previous Find Match",
    "Move Last Selection to Next Find Match",
    "Move Last Selection to Previous Find Match",
    "Expand Line Selection",
    "Add Cursor Above",
    "Add Cursor Below",
    "Add Cursors to Line Ends",
    "Add Cursors to Top",
    "Add Cursors to Bottom",
    "Move Line Up",
    "Move Line Down",
    "Copy Line Up",
    "Copy Line Down",
    "Join Lines",
    "Indent Line",
    "Outdent Line",
    "Insert Line Above",
    "Insert Line Below",
    "Delete Line",
    "Trim Trailing Whitespace",
    "Go to Bracket",
    "Go to Next Problem",
    "Go to Previous Problem",
    "Sort Lines Ascending",
    "Sort Lines Descending",
    "Reverse Lines",
    "Delete Duplicate Lines",
    "Transform to Uppercase",
    "Transform to Lowercase",
    "Transform to Title Case",
    "Transform to Snake Case",
    "Transform to Camel Case",
    "Transform to Pascal Case",
    "Transform to Kebab Case",
    "Transpose Characters",
    "Duplicate Selection",
    "Select to Bracket",
    "Remove Brackets",
];

fn palette_matches(query: &str) -> Vec<&'static str> {
    let query = query.trim().to_lowercase();
    PALETTE_COMMANDS
        .iter()
        .copied()
        .filter(|command| query.is_empty() || command.to_lowercase().contains(&query))
        .collect()
}

fn line_block_for(
    text: &str,
    selected: Range<usize>,
    whole_doc_for_empty: bool,
) -> Option<(usize, usize, bool)> {
    let selected = normalize_range(text, selected);
    if selected.is_empty() && whole_doc_for_empty {
        let mut count = text.split('\n').count();
        if text.ends_with('\n') {
            count = count.saturating_sub(1);
        }
        return Some((0, count.saturating_sub(1), true));
    }
    let start = text[..selected.start]
        .bytes()
        .filter(|byte| *byte == b'\n')
        .count();
    let mut end = text[..selected.end]
        .bytes()
        .filter(|byte| *byte == b'\n')
        .count();
    if selected.end > selected.start
        && text.as_bytes().get(selected.end - 1) == Some(&b'\n')
    {
        end = end.saturating_sub(1);
    }
    (start <= end).then_some((start, end, false))
}

fn sort_lines_at(
    text: &str,
    selected: Range<usize>,
    descending: bool,
) -> Option<(String, Range<usize>)> {
    let (start, end, _) = line_block_for(text, selected.clone(), true)?;
    let mut lines = text.split('\n').map(str::to_owned).collect::<Vec<_>>();
    if end >= lines.len() {
        return None;
    }
    let mut block = lines[start..=end].to_vec();
    block.sort();
    if descending {
        block.reverse();
    }
    if block == lines[start..=end] {
        return None;
    }
    lines.splice(start..=end, block);
    Some((lines.join("\n"), selected))
}

fn reverse_lines_at(
    text: &str,
    selected: Range<usize>,
) -> Option<(String, Range<usize>)> {
    let (start, end, _) = line_block_for(text, selected.clone(), true)?;
    let mut lines = text.split('\n').map(str::to_owned).collect::<Vec<_>>();
    if end >= lines.len() {
        return None;
    }
    let mut block = lines[start..=end].to_vec();
    block.reverse();
    if block == lines[start..=end] {
        return None;
    }
    lines.splice(start..=end, block);
    Some((lines.join("\n"), selected))
}

fn delete_duplicate_lines_at(
    text: &str,
    selected: Range<usize>,
) -> Option<(String, Range<usize>)> {
    let (start, end, whole) = line_block_for(text, selected.clone(), true)?;
    let mut lines = text.split('\n').map(str::to_owned).collect::<Vec<_>>();
    if end >= lines.len() {
        return None;
    }
    let mut seen = std::collections::HashSet::new();
    let block = lines[start..=end]
        .iter()
        .filter(|line| seen.insert((*line).clone()))
        .cloned()
        .collect::<Vec<_>>();
    if block.len() == end - start + 1 {
        return None;
    }
    lines.splice(start..=end, block);
    let joined = lines.join("\n");
    let selection = if whole {
        let caret = selected.start.min(joined.len());
        caret..caret
    } else {
        let start_offset = line_start_offset(&joined, start)?;
        let last = start + seen.len().saturating_sub(1);
        let end_offset = line_end_offset(&joined, last)?;
        start_offset..end_offset
    };
    Some((joined, selection))
}

fn map_replacement_range(
    range: Range<usize>,
    edits: &[(Range<usize>, String)],
) -> Range<usize> {
    let start = map_replacement_offset(range.start, edits);
    let end = map_replacement_offset(range.end, edits);
    start..end.max(start)
}

fn map_replacement_offset(offset: usize, edits: &[(Range<usize>, String)]) -> usize {
    let mut delta = 0i64;
    for (range, replacement) in edits {
        if offset >= range.end {
            delta += replacement.len() as i64 - (range.end - range.start) as i64;
        } else if offset > range.start {
            return (range.start as i64 + delta + (offset - range.start) as i64)
                .min(range.start as i64 + delta + replacement.len() as i64)
                .max(0) as usize;
        }
    }
    (offset as i64 + delta).max(0) as usize
}

fn spaces_to_next_tab_stop(text: &str, offset: usize) -> String {
    let offset = offset.min(text.len());
    let line_start = text[..offset].rfind('\n').map_or(0, |index| index + 1);
    let mut column = 0usize;
    for ch in text[line_start..offset].chars() {
        column = if ch == '\t' {
            column + (2 - column % 2)
        } else {
            column + 1
        };
    }
    " ".repeat(2 - column % 2)
}

fn filter_symbols(
    symbols: &[crate::symbols::SymbolLocation],
    query: &str,
) -> Vec<crate::symbols::SymbolLocation> {
    let query = query.trim().to_lowercase();
    symbols
        .iter()
        .filter(|symbol| query.is_empty() || symbol.preview.to_lowercase().contains(&query))
        .cloned()
        .collect()
}

fn remove_brackets_at(
    text: &str,
    selected: Range<usize>,
) -> Option<(String, Range<usize>)> {
    let selected = normalize_range(text, selected);
    let position = if selected.is_empty() {
        selected.start
    } else {
        selected.end
    };
    let (open, close) = crate::brackets::remove_target(text, position)?;
    let edits = vec![(open, String::new()), (close, String::new())];
    let selection = map_comment_range(text, selected, &edits, false);
    let mut removed = text.to_owned();
    for (range, _) in edits.iter().rev() {
        removed.replace_range(range.clone(), "");
    }
    Some((removed, selection))
}

fn duplicate_selection_at(
    text: &str,
    selected: Range<usize>,
) -> Option<(String, Range<usize>)> {
    let selected = normalize_range(text, selected);
    if selected.is_empty() {
        return copy_line_block(text, selected, true);
    }
    let value = &text[selected.clone()];
    if value.is_empty() {
        return None;
    }
    let at = selected.end;
    let duplicated = format!("{}{}{}", &text[..at], value, &text[at..]);
    Some((duplicated, at..at + value.len()))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CaseStyle {
    Upper,
    Lower,
    Title,
    Snake,
    Camel,
    Pascal,
    Kebab,
}

fn title_case(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut upper = true;
    for ch in value.chars() {
        if ch.is_alphanumeric() {
            if upper {
                out.extend(ch.to_uppercase());
            } else {
                out.extend(ch.to_lowercase());
            }
            upper = false;
        } else {
            out.push(ch);
            upper = ch != '\'';
        }
    }
    out
}

/// Monaco's `AbstractCaseAction` word boundary used by Camel/Pascal Case.
fn case_words(value: &str) -> Vec<&str> {
    value
        .split(|ch: char| matches!(ch, '_' | '-') || ch.is_whitespace())
        .collect()
}

fn capitalize_case_word(word: &str) -> String {
    let mut chars = word.chars();
    let Some(first) = chars.next() else {
        return String::new();
    };
    let mut out = String::new();
    out.extend(first.to_uppercase());
    out.push_str(chars.as_str());
    out
}

fn lowercase_camel_head(word: &str) -> String {
    let mut chars = word.chars();
    let Some(first) = chars.next() else {
        return String::new();
    };
    if !first.is_uppercase() {
        return word.to_owned();
    }
    let Some(second) = chars.next() else {
        return word.to_owned();
    };
    if second.is_uppercase() {
        return word.to_owned();
    }
    let mut out = String::new();
    out.extend(first.to_lowercase());
    out.extend(second.to_lowercase());
    out.push_str(chars.as_str());
    out
}

fn camel_case(value: &str) -> String {
    let mut words = case_words(value).into_iter();
    let mut out = words
        .next()
        .map(lowercase_camel_head)
        .unwrap_or_default();
    for word in words {
        out.push_str(&capitalize_case_word(word));
    }
    out
}

fn pascal_case(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for segment in value.split_inclusive('.') {
        for word in case_words(segment) {
            out.push_str(&capitalize_case_word(word));
        }
    }
    out
}

fn separate_case_boundaries(value: &str, separator: char) -> String {
    let chars = value.chars().collect::<Vec<_>>();
    let mut out = String::with_capacity(value.len() + chars.len() / 4);
    for (index, ch) in chars.iter().copied().enumerate() {
        if index > 0 {
            let previous = chars[index - 1];
            let lower_upper = previous.is_lowercase() && ch.is_uppercase();
            let acronym_boundary = ch.is_uppercase()
                && chars
                    .get(index + 1)
                    .is_some_and(|next| next.is_lowercase())
                && (previous.is_uppercase() || previous.is_numeric());
            if lower_upper || acronym_boundary {
                out.push(separator);
            }
        }
        out.push(ch);
    }
    out
}

fn replace_underscore_boundaries(value: &str) -> String {
    let chars = value.chars().collect::<Vec<_>>();
    let mut out = String::with_capacity(value.len());
    let mut index = 0;
    while index < chars.len() {
        if index + 2 < chars.len()
            && !chars[index].is_whitespace()
            && chars[index + 1] == '_'
            && !chars[index + 2].is_whitespace()
        {
            out.push(chars[index]);
            out.push('-');
            out.push(chars[index + 2]);
            index += 3;
        } else {
            out.push(chars[index]);
            index += 1;
        }
    }
    out
}

fn snake_case(value: &str) -> String {
    separate_case_boundaries(value, '_').to_lowercase()
}

fn kebab_case(value: &str) -> String {
    separate_case_boundaries(&replace_underscore_boundaries(value), '-').to_lowercase()
}

fn apply_case_style(value: &str, style: CaseStyle) -> String {
    match style {
        CaseStyle::Upper => value.to_uppercase(),
        CaseStyle::Lower => value.to_lowercase(),
        CaseStyle::Title => title_case(value),
        CaseStyle::Snake => snake_case(value),
        CaseStyle::Camel => camel_case(value),
        CaseStyle::Pascal => pascal_case(value),
        CaseStyle::Kebab => kebab_case(value),
    }
}

fn transpose_at(text: &str, caret: usize) -> Option<(Range<usize>, String, usize)> {
    let caret = caret.min(text.len());
    let line_start = text[..caret].rfind('\n').map_or(0, |index| index + 1);
    let line_end = text[line_start..]
        .find('\n')
        .map_or(text.len(), |offset| line_start + offset);
    if caret == line_end {
        if line_end >= text.len() {
            return None;
        }
        let start = caret.saturating_sub(1).max(line_start);
        let end = line_end + 1;
        let reversed = text[start..end].chars().rev().collect::<String>();
        Some((start..end, reversed, end))
    } else {
        let start = caret.saturating_sub(1).max(line_start);
        let end = (caret + 1).min(line_end);
        let reversed = text[start..end].chars().rev().collect::<String>();
        Some((start..end, reversed, end))
    }
}

fn diagnostic_target(
    text: &str,
    caret: usize,
    diagnostics: &[crate::diagnostics::Diagnostic],
    forward: bool,
) -> Option<usize> {
    let mut offsets = diagnostics
        .iter()
        .filter_map(|diagnostic| {
            goto_line_offset(
                text,
                &format!("{}:{}", diagnostic.line.max(1), diagnostic.column.max(1)),
            )
        })
        .collect::<Vec<_>>();
    offsets.sort_unstable();
    offsets.dedup();
    if offsets.is_empty() {
        return None;
    }
    let index = if forward {
        offsets
            .iter()
            .position(|offset| *offset > caret)
            .unwrap_or(0)
    } else {
        offsets
            .iter()
            .rposition(|offset| *offset < caret)
            .unwrap_or(offsets.len() - 1)
    };
    offsets.get(index).copied()
}

fn line_column_at(text: &str, offset: usize) -> (usize, usize) {
    let offset = offset.min(text.len());
    let line_start = text[..offset].rfind('\n').map_or(0, |index| index + 1);
    let line = text[..offset].bytes().filter(|byte| *byte == b'\n').count() + 1;
    let column = text[line_start..offset].graphemes(true).count() + 1;
    (line, column)
}

/// Monaco's Join Lines whitespace rule: drop the following line's indent,
/// insert one space unless either side already has whitespace, and ignore
/// blank lines.
type ShiftEdits = Vec<(Range<usize>, String)>;

fn string_ranges(text: &str) -> Vec<Range<usize>> {
    let masked = crate::semantic::mask_comments(text);
    let mut ranges = Vec::new();
    let mut quote = None;
    let mut start = 0usize;
    let mut escaped = false;
    for (index, ch) in masked.char_indices() {
        if let Some(active) = quote {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == active {
                quote = None;
                ranges.push(start..index + ch.len_utf8());
            }
        } else if matches!(ch, '"' | '\'' | '`') {
            quote = Some(ch);
            start = index;
        }
    }
    if quote.is_some() {
        ranges.push(start..masked.len());
    }
    ranges
}

fn trim_trailing_whitespace_at(
    text: &str,
    caret: usize,
    rel: &str,
) -> Option<(String, usize)> {
    let caret = caret.min(text.len());
    let caret_line = text[..caret].bytes().filter(|byte| *byte == b'\n').count();
    let caret_line_start = text[..caret].rfind('\n').map_or(0, |index| index + 1);
    let caret_column = caret - caret_line_start;
    let strings = string_ranges(text);
    let extension = rel.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    let regexes = if matches!(extension.as_str(), "js" | "mjs" | "cjs" | "jsx" | "ts" | "tsx") {
        crate::syntax::regex_ranges(text)
    } else {
        Vec::new()
    };
    let mut edits = Vec::new();
    let mut line_start = 0usize;
    for (line, content) in text.split('\n').enumerate() {
        let line_end = line_start + content.len();
        if !content.is_empty() {
            let trailing = content.trim_end_matches([' ', '\t']).len();
            if trailing < content.len() {
                let trailing_start = line_start + trailing;
                let protected = strings
                    .iter()
                    .chain(regexes.iter())
                    .any(|range| range.start < trailing_start && trailing_start < range.end);
                if !protected {
                    let mut from = trailing_start;
                    if line == caret_line {
                        if caret_column == content.len() {
                            line_start = line_end + 1;
                            continue;
                        }
                        from = from.max(line_start + caret_column);
                    }
                    if from < line_end {
                        edits.push((from..line_end, String::new()));
                    }
                }
            }
        }
        line_start = line_end + 1;
    }
    if edits.is_empty() {
        return None;
    }
    let caret = shift_line_offset(caret, &edits, false);
    let mut trimmed = text.to_owned();
    for (range, _) in edits.iter().rev() {
        trimmed.replace_range(range.clone(), "");
    }
    Some((trimmed, caret))
}

fn delete_all_edits(
    text: &str,
    ranges: &[Range<usize>],
    left: bool,
) -> Option<(ShiftEdits, Vec<usize>)> {
    let mut deletions = Vec::new();
    let mut targets = Vec::with_capacity(ranges.len());
    for range in ranges {
        let range = normalize_range(text, range.clone());
        let line_start = text[..range.start].rfind('\n').map_or(0, |index| index + 1);
        let line_end = text[line_start..]
            .find('\n')
            .map_or(text.len(), |offset| line_start + offset);
        let (start, end, target) = if left {
            if range.is_empty() {
                if range.start == line_start {
                    if line_start == 0 {
                        targets.push(range.start);
                        continue;
                    }
                    (line_start - 1, line_start, line_start - 1)
                } else {
                    (line_start, range.start, line_start)
                }
            } else {
                (line_start, range.end, line_start)
            }
        } else if range.is_empty() {
            if range.start == line_end {
                if line_end >= text.len() {
                    targets.push(range.start);
                    continue;
                }
                (range.start, line_end + 1, range.start)
            } else {
                (range.start, line_end, range.start)
            }
        } else {
            (range.start, range.end, range.start)
        };
        deletions.push(start..end);
        targets.push(target);
    }
    if deletions.is_empty() {
        return None;
    }
    deletions.sort_by_key(|range| range.start);
    let mut merged: Vec<Range<usize>> = Vec::new();
    for range in deletions {
        if let Some(last) = merged.last_mut()
            && range.start <= last.end
        {
            last.end = last.end.max(range.end);
        } else {
            merged.push(range);
        }
    }
    let edits = merged
        .iter()
        .cloned()
        .map(|range| (range, String::new()))
        .collect::<Vec<_>>();
    let mapped = targets
        .into_iter()
        .map(|target| shift_line_offset(target, &edits, false))
        .collect();
    Some((edits, mapped))
}

fn shift_line_edits(
    text: &str,
    ranges: &[Range<usize>],
    outdent: bool,
) -> Option<(ShiftEdits, Vec<Range<usize>>)> {
    let mut lines = BTreeSet::new();
    for range in ranges {
        let range = normalize_range(text, range.clone());
        let start_line = text[..range.start]
            .bytes()
            .filter(|byte| *byte == b'\n')
            .count();
        let mut end_line = text[..range.end]
            .bytes()
            .filter(|byte| *byte == b'\n')
            .count();
        if range.end > range.start
            && text.as_bytes().get(range.end - 1) == Some(&b'\n')
        {
            end_line = end_line.saturating_sub(1);
        }
        for line in start_line..=end_line {
            lines.insert(line);
        }
    }
    let multi_line = lines.len() > 1;
    let mut edits = Vec::new();
    for line in lines {
        let start = line_start_offset(text, line)?;
        let end = line_end_offset(text, line)?;
        if outdent {
            let line_text = &text[start..end];
            let remove = if line_text.starts_with('\t') {
                1
            } else {
                line_text.bytes().take_while(|byte| *byte == b' ').take(2).count()
            };
            if remove > 0 {
                edits.push((start..start + remove, String::new()));
            }
        } else if !(multi_line && end == start) {
            edits.push((start..start, "  ".to_owned()));
        }
    }
    if edits.is_empty() {
        return None;
    }
    let mapped = ranges
        .iter()
        .map(|range| {
            let range = normalize_range(text, range.clone());
            let empty = range.is_empty();
            let start = shift_line_offset(range.start, &edits, empty);
            let end = shift_line_offset(range.end, &edits, empty);
            start..end.max(start)
        })
        .collect();
    Some((edits, mapped))
}

fn shift_line_offset(
    offset: usize,
    edits: &[(Range<usize>, String)],
    shift_equality: bool,
) -> usize {
    let mut delta = 0i64;
    for (range, replacement) in edits {
        if range.is_empty() {
            if offset > range.start || (shift_equality && offset == range.start) {
                delta += replacement.len() as i64;
            }
        } else if offset >= range.end {
            delta -= (range.end - range.start) as i64;
        } else if offset > range.start {
            return (range.start as i64 + delta).max(0) as usize;
        }
    }
    (offset as i64 + delta).max(0) as usize
}

fn join_lines_at(
    text: &str,
    selected: Range<usize>,
) -> Option<(String, Range<usize>)> {
    let selected = normalize_range(text, selected);
    let start_line = text[..selected.start]
        .bytes()
        .filter(|byte| *byte == b'\n')
        .count();
    let selection_end_line = text[..selected.end]
        .bytes()
        .filter(|byte| *byte == b'\n')
        .count();
    let single_line = start_line == selection_end_line;
    let line_count = text.bytes().filter(|byte| *byte == b'\n').count() + 1;
    let end_line = if single_line {
        if start_line + 1 >= line_count {
            return None;
        }
        start_line + 1
    } else {
        selection_end_line
    };
    if start_line >= end_line || end_line >= line_count {
        return None;
    }
    let start = line_start_offset(text, start_line)?;
    let end = line_end_offset(text, end_line)?;
    let mut joined = text
        [line_start_offset(text, start_line)?..line_end_offset(text, start_line)?]
        .to_owned();
    let mut column_delta = 0usize;
    for line in start_line + 1..=end_line {
        let line_start = line_start_offset(text, line)?;
        let line_end = line_end_offset(text, line)?;
        let line_text = &text[line_start..line_end];
        let Some(first) = line_text.find(|ch: char| !ch.is_whitespace()) else {
            column_delta = 0;
            continue;
        };
        let mut insert_space = !joined.is_empty();
        if insert_space
            && joined
                .chars()
                .next_back()
                .is_some_and(|ch| matches!(ch, ' ' | '\t'))
        {
            insert_space = false;
            joined = format!("{} ", joined.trim_end());
        }
        let without_indent = &line_text[first..];
        if insert_space {
            joined.push(' ');
        }
        joined.push_str(without_indent);
        column_delta = without_indent.len() + usize::from(insert_space);
    }
    let result = format!("{}{}{}", &text[..start], joined, &text[end..]);
    let selection = if selected.start == selected.end {
        let offset = start + joined.len().saturating_sub(column_delta);
        offset..offset
    } else if single_line {
        selected
    } else {
        let end_line_start = line_start_offset(text, selection_end_line)?;
        let end_line_end = line_end_offset(text, selection_end_line)?;
        let tail = text[end_line_start..end_line_end]
            .len()
            .saturating_sub(selected.end.saturating_sub(end_line_start));
        let end = start + joined.len().saturating_sub(tail);
        selected.start..end.max(selected.start)
    };
    Some((result, selection))
}

fn line_indent_after(rel: &str, line: &str) -> String {
    let base = &line[..line.len() - line.trim_start().len()];
    let code = line.trim_end();
    let extension = rel.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    let python = matches!(extension.as_str(), "py" | "python");
    let html = matches!(extension.as_str(), "html" | "htm" | "xml");
    let opens = code.ends_with(['{', '[', '('])
        || (python && code.ends_with(':'))
        || (html && html_open_tag(code));
    if opens {
        format!("{base}  ")
    } else {
        base.to_owned()
    }
}

fn insert_line_at(text: &str, caret: usize, before: bool, rel: &str) -> (String, usize) {
    let caret = caret.min(text.len());
    let line_start = text[..caret].rfind('\n').map_or(0, |index| index + 1);
    let line_end = text[line_start..]
        .find('\n')
        .map_or(text.len(), |offset| line_start + offset);
    let line = &text[line_start..line_end];
    if before {
        if line_start == 0 {
            (format!("\n{text}"), 0)
        } else {
            let previous_start = text[..line_start - 1]
                .rfind('\n')
                .map_or(0, |index| index + 1);
            let previous = &text[previous_start..line_start - 1];
            let indent = line_indent_after(rel, previous);
            let inserted = format!("{indent}\n");
            (
                format!(
                    "{}{}{}",
                    &text[..line_start],
                    inserted,
                    &text[line_start..]
                ),
                line_start + indent.len(),
            )
        }
    } else {
        let indent = line_indent_after(rel, line);
        let inserted = format!("\n{indent}");
        (
            format!("{}{}{}", &text[..line_end], inserted, &text[line_end..]),
            line_end + inserted.len(),
        )
    }
}

fn delete_lines_at(
    text: &str,
    selected: Range<usize>,
    caret: usize,
) -> Option<(String, usize)> {
    if text.is_empty() {
        return None;
    }
    let selected = normalize_range(text, selected);
    let start_line = text[..selected.start]
        .bytes()
        .filter(|byte| *byte == b'\n')
        .count();
    let mut end_line = text[..selected.end]
        .bytes()
        .filter(|byte| *byte == b'\n')
        .count();
    if selected.end > selected.start
        && text.as_bytes().get(selected.end - 1) == Some(&b'\n')
    {
        end_line = end_line.saturating_sub(1);
    }
    if start_line > end_line {
        return None;
    }
    let line_count = text.bytes().filter(|byte| *byte == b'\n').count() + 1;
    let start = line_start_offset(text, start_line)?;
    if end_line + 1 < line_count {
        let next_start = line_start_offset(text, end_line + 1)?;
        let next_end = line_end_offset(text, end_line + 1)?;
        let (_, column) = line_column_at(text, caret.min(text.len()));
        let next_line = &text[next_start..next_end];
        let offset = next_line
            .grapheme_indices(true)
            .nth(column.saturating_sub(1))
            .map(|(index, _)| index)
            .unwrap_or(next_line.len());
        Some((
            format!("{}{}", &text[..start], &text[next_start..]),
            start + offset,
        ))
    } else if start_line == 0 {
        Some((String::new(), 0))
    } else {
        let previous_end = line_end_offset(text, start_line - 1)?;
        Some((text[..previous_end].to_owned(), previous_end))
    }
}

fn line_start_offset(text: &str, line: usize) -> Option<usize> {
    if line == 0 {
        Some(0)
    } else {
        text.match_indices('\n')
            .nth(line - 1)
            .map(|(index, _)| index + 1)
    }
}

fn expand_line_range(text: &str, range: Range<usize>) -> Range<usize> {
    let start_offset = range.start.min(text.len());
    let end_offset = range.end.min(text.len());
    let start = text[..start_offset]
        .rfind('\n')
        .map_or(0, |index| index + 1);
    let end = text[end_offset..]
        .find('\n')
        .map_or(text.len(), |index| end_offset + index + 1);
    start..end.max(start)
}

fn line_end_offset(text: &str, line: usize) -> Option<usize> {
    let start = line_start_offset(text, line)?;
    Some(
        text[start..]
            .find('\n')
            .map_or(text.len(), |offset| start + offset),
    )
}

fn line_grapheme_offset(
    text: &str,
    starts: &[usize],
    line: usize,
    column: usize,
    text_len: usize,
) -> usize {
    let start = starts[line];
    let end = starts.get(line + 1).map_or(text_len, |next| next - 1);
    text[start..end]
        .grapheme_indices(true)
        .nth(column)
        .map_or(end, |(offset, _)| start + offset)
}

/// Monaco's Add Cursors to Top/Bottom actions: replicate the primary
/// selection's start/end columns on every line from the current line to the
/// requested document edge.
fn line_edge_cursor_targets(
    text: &str,
    starts: &[usize],
    primary: Range<usize>,
    bottom: bool,
) -> Vec<Range<usize>> {
    let start_line = starts
        .partition_point(|start| *start <= primary.start)
        .saturating_sub(1);
    let end_line = starts
        .partition_point(|start| *start <= primary.end)
        .saturating_sub(1);
    let start_column = text[starts[start_line]..primary.start]
        .graphemes(true)
        .count();
    let end_column = text[starts[end_line]..primary.end]
        .graphemes(true)
        .count();
    let lines = if bottom {
        (start_line..starts.len()).collect::<Vec<_>>()
    } else {
        (0..=start_line).rev().collect::<Vec<_>>()
    };
    lines
        .into_iter()
        .map(|line| {
            let start =
                line_grapheme_offset(text, starts, line, start_column, text.len());
            let end = line_grapheme_offset(text, starts, line, end_column, text.len());
            start.min(end)..start.max(end)
        })
        .collect()
}

/// Monaco's Add Cursors to Line Ends (`Shift+Alt+I`): replace every non-empty
/// selection with a cursor at the end of each covered line, plus the exact
/// selection end when it sits past the final line's first column.
fn line_end_cursor_targets(
    starts: &[usize],
    text_len: usize,
    ranges: &[Range<usize>],
) -> Vec<usize> {
    let mut targets = Vec::new();
    for range in ranges.iter().filter(|range| !range.is_empty()) {
        let start_line = starts
            .partition_point(|start| *start <= range.start)
            .saturating_sub(1);
        let end_line = starts
            .partition_point(|start| *start <= range.end)
            .saturating_sub(1);
        if start_line >= starts.len() || end_line >= starts.len() {
            continue;
        }
        for line in start_line..end_line {
            targets.push(starts.get(line + 1).map_or(text_len, |start| start - 1));
        }
        if range.end > starts[end_line] {
            targets.push(range.end);
        }
    }
    let mut seen = BTreeSet::new();
    targets.retain(|target| seen.insert(*target));
    targets
}

/// Monaco's Copy Line Up/Down (`CopyLinesCommand`). Copy-down inserts the
/// source block before the first selected line and moves the selection with
/// it; copy-up inserts after the last selected line and leaves the selection
/// on the original block, as Monaco's own tests require.
fn copy_line_block(
    text: &str,
    selected: Range<usize>,
    down: bool,
) -> Option<(String, Range<usize>)> {
    let selected = normalize_range(text, selected);
    let lines = text.split('\n').collect::<Vec<_>>();
    let start_line = text[..selected.start]
        .bytes()
        .filter(|byte| *byte == b'\n')
        .count();
    let mut end_line = text[..selected.end]
        .bytes()
        .filter(|byte| *byte == b'\n')
        .count();
    if selected.end > selected.start
        && text.as_bytes().get(selected.end - 1) == Some(&b'\n')
    {
        end_line = end_line.saturating_sub(1);
    }
    if start_line > end_line || end_line >= lines.len() {
        return None;
    }
    let source = lines[start_line..=end_line].join("\n");
    if down {
        let position = line_start_offset(text, start_line)?;
        let inserted = source.len() + 1;
        let moved = format!(
            "{}{}\n{}",
            &text[..position],
            source,
            &text[position..]
        );
        let start = (selected.start + inserted).min(moved.len());
        let end = (selected.end + inserted).min(moved.len());
        Some((moved, start..end))
    } else {
        let position = line_end_offset(text, end_line)?;
        let moved = format!(
            "{}\n{}{}",
            &text[..position],
            source,
            &text[position..]
        );
        Some((moved, selected))
    }
}

/// Monaco's Move Line Up/Down: move the caret's line or the selected line
/// block one line, preserving the block bytes and shifting its selection.
/// Context-sensitive re-indentation on the move remains a separate Monaco
/// behavior.
fn reindent_line(line: &str, delta: isize) -> (String, usize, usize) {
    let old_prefix = line.len() - line.trim_start().len();
    let prefix = if delta >= 0 {
        format!("{}{}", &line[..old_prefix], " ".repeat(delta as usize))
    } else {
        line[..old_prefix]
            .chars()
            .take((old_prefix as isize + delta).max(0) as usize)
            .collect()
    };
    (
        format!("{prefix}{}", &line[old_prefix..]),
        old_prefix,
        prefix.len(),
    )
}

fn move_line_block(
    text: &str,
    selected: Range<usize>,
    down: bool,
    rel: &str,
) -> Option<(String, Range<usize>)> {
    let selected = normalize_range(text, selected);
    let lines = text.split('\n').map(str::to_owned).collect::<Vec<_>>();
    let start_line = text[..selected.start]
        .bytes()
        .filter(|byte| *byte == b'\n')
        .count();
    let mut end_line = text[..selected.end]
        .bytes()
        .filter(|byte| *byte == b'\n')
        .count();
    if selected.end > selected.start
        && text.as_bytes().get(selected.end - 1) == Some(&b'\n')
    {
        end_line = end_line.saturating_sub(1);
    }
    if start_line > end_line || end_line >= lines.len() {
        return None;
    }
    if down {
        if end_line + 1 >= lines.len() {
            return None;
        }
    } else if start_line == 0 {
        return None;
    }
    let block_len = end_line - start_line + 1;
    let desired = if down {
        line_indent_after(rel, &lines[end_line + 1])
    } else if start_line == 1 {
        String::new()
    } else {
        line_indent_after(rel, &lines[start_line - 2])
    };
    let first_prefix = lines[start_line].len() - lines[start_line].trim_start().len();
    let delta = desired.len() as isize - first_prefix as isize;
    let mut prefixes = Vec::with_capacity(block_len);
    let mut moved = Vec::with_capacity(block_len);
    for (index, line) in lines[start_line..=end_line].iter().enumerate() {
        if index == 0 {
            moved.push(format!("{desired}{}", line.trim_start()));
            prefixes.push((first_prefix, desired.len()));
        } else {
            let (line, old_prefix, new_prefix) = reindent_line(line, delta);
            moved.push(line);
            prefixes.push((old_prefix, new_prefix));
        }
    }
    let mut new_lines = lines.clone();
    if down {
        new_lines.splice(
            start_line..=end_line + 1,
            std::iter::once(lines[end_line + 1].clone()).chain(moved),
        );
    } else {
        new_lines.splice(
            start_line - 1..=end_line,
            moved
                .into_iter()
                .chain(std::iter::once(lines[start_line - 1].clone())),
        );
    }
    let moved_text = new_lines.join("\n");
    let map = |offset: usize, is_end: bool| {
        let line = text[..offset].bytes().filter(|byte| *byte == b'\n').count();
        let line_start = text[..offset].rfind('\n').map_or(0, |index| index + 1);
        let column = offset - line_start;
        let (new_line, new_column) = if line >= start_line && line <= end_line {
            let index = line - start_line;
            let (old_prefix, new_prefix) = prefixes[index];
            (
                if down {
                    start_line + index + 1
                } else {
                    start_line - 1 + index
                },
                if column <= old_prefix {
                    column.min(new_prefix)
                } else {
                    column - old_prefix + new_prefix
                },
            )
        } else if is_end && column == 0 && line == end_line + 1 {
            (
                if down {
                    start_line + block_len + 1
                } else {
                    start_line - 1 + block_len
                },
                0,
            )
        } else if down && line == end_line + 1 {
            (start_line, column)
        } else if !down && line == start_line - 1 {
            (end_line, column)
        } else {
            (line, column)
        };
        let start = line_start_offset(&moved_text, new_line).unwrap_or(moved_text.len());
        let end = line_end_offset(&moved_text, new_line).unwrap_or(moved_text.len());
        (start + new_column.min(end.saturating_sub(start))).min(moved_text.len())
    };
    let start = map(selected.start, false);
    let end = map(selected.end, true);
    Some((moved_text, start..end.max(start)))
}

fn workspace_fingerprint(documents: &Documents, key: &DocumentKey) -> u64 {
    let mut hash = 0xcbf29ce484222325u64;
    for tab in documents.tabs(&key.workspace) {
        let Some(document) = documents.get(&tab.key) else {
            continue;
        };
        hash ^= document.buffer.revision();
        hash = hash.wrapping_mul(0x100000001b3);
        for byte in tab.key.rel.bytes() {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x100000001b3);
        }
    }
    hash
}

impl EventEmitter<Edited> for CodeEditor {}
impl EventEmitter<SaveRequested> for CodeEditor {}
impl Focusable for CodeEditor {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}
impl CodeEditor {
    pub fn new(
        key: DocumentKey,
        documents: Rc<RefCell<Documents>>,
        cx: &mut Context<Self>,
    ) -> Self {
        let syntax_language = editor_language(&key.rel);
        let find_query = cx.new(|cx| crate::input::TextInput::new(false, "Find", cx));
        let replacement = cx.new(|cx| crate::input::TextInput::new(false, "Replace", cx));
        let rename_input = cx.new(|cx| crate::input::TextInput::new(false, "New name", cx));
        let rename_subscription =
            cx.subscribe(&rename_input, |this, _, _: &crate::input::Changed, cx| {
                this.rename_error = None;
                cx.notify();
            });
        let subscription = cx.subscribe(&find_query, |this, _, _: &crate::input::Changed, cx| {
            this.compile_find(cx);
            this.select_find(this.find_anchor, false, cx);
        });
        let goto_input = cx.new(|cx| crate::input::TextInput::new(false, "Go to line", cx));
        let goto_subscription =
            cx.subscribe(&goto_input, |_this, _, _: &crate::input::Changed, cx| {
                cx.notify();
            });
        let palette_query =
            cx.new(|cx| crate::input::TextInput::new(false, "Type a command", cx));
        let palette_subscription =
            cx.subscribe(&palette_query, |this, _, _: &crate::input::Changed, cx| {
                this.palette_selected = 0;
                cx.notify();
            });
        let symbols_filter =
            cx.new(|cx| crate::input::TextInput::new(false, "Filter symbols", cx));
        let symbols_filter_subscription =
            cx.subscribe(&symbols_filter, |this, _, _: &crate::input::Changed, cx| {
                this.refresh_symbol_filter(cx);
                cx.notify();
            });
        let workspace_symbols_filter =
            cx.new(|cx| crate::input::TextInput::new(false, "Filter workspace symbols", cx));
        let workspace_symbols_filter_subscription = cx.subscribe(
            &workspace_symbols_filter,
            |this, _, _: &crate::input::Changed, cx| {
                this.refresh_workspace_symbols_filter(cx);
                cx.notify();
            },
        );
        // A split copy starts where the visible caret already is, then keeps
        // its own selection while both panes share the buffer.
        let (view_anchor, view_caret) = documents
            .borrow()
            .get(&key)
            .map(|document| (document.buffer.anchor(), document.buffer.caret()))
            .unwrap_or((0, 0));
        Self {
            key,
            instance: EDITOR_INSTANCE.fetch_add(1, Ordering::Relaxed),
            documents,
            focus: cx.focus_handle(),
            per_view_selection: false,
            view_anchor: std::cell::Cell::new(view_anchor),
            view_caret: std::cell::Cell::new(view_caret),
            caret: cx.new(SmoothCaret::new),
            wheel_motion: crate::scroll::WheelMotion::default(),
            last_scroll_top: gpui::ListOffset {
                item_ix: 0,
                offset_in_item: px(0.),
            },
            list: ListState::new(0, ListAlignment::Top, px(400.)),
            starts: vec![0],
            revision: None,
            workspace_revision: 0,
            painted: Default::default(),
            row_cache: Rc::new(RefCell::new(RowLayoutCache::default())),
            #[cfg(test)]
            row_shapes: std::cell::Cell::new(0),
            bounds: None,
            folds: Vec::new(),
            folded: BTreeSet::new(),
            visible_lines: Vec::new(),
            extra_cursors: Vec::new(),
            completion_open: false,
            completion_items: Vec::new(),
            completion_selected: 0,
            workspace_paths: Vec::new(),
            completion_range: 0..0,
            completion_prefix: String::new(),
            completion_generation: 0,
            diagnostics: Vec::new(),
            validation_diagnostics: Vec::new(),
            validation_revision: None,
            symbols_open: false,
            symbols_title: String::new(),
            symbols: Vec::new(),
            symbols_all: Vec::new(),
            symbols_filter_active: false,
            symbols_filter,
            _symbols_filter_subscription: symbols_filter_subscription,
            symbol_selected: 0,
            workspace_symbols_open: false,
            workspace_symbols_query: String::new(),
            workspace_symbols_title: String::new(),
            workspace_symbols_references: false,
            workspace_symbols_filter_active: false,
            workspace_symbols_filter,
            _workspace_symbols_filter_subscription: workspace_symbols_filter_subscription,
            workspace_symbols: Vec::new(),
            workspace_symbol_selected: 0,
            hover_popup: None,
            occurrences: Vec::new(),
            brackets: Vec::new(),
            bracket_colors: Vec::new(),
            bracket_lines: std::sync::Arc::new(Vec::new()),
            occurrences_key: None,
            brackets_key: None,
            signature_key: None,
            signature_cache: None,
            hover_key: None,
            hover_cache: None,
            active_bracket_key: None,
            active_bracket_guide: None,
            #[cfg(test)]
            active_guide_scan_count: 0,
            #[cfg(test)]
            painted_guides: Rc::new(RefCell::new(Vec::new())),
            #[cfg(test)]
            painted_rows: Rc::new(RefCell::new(Vec::new())),
            aria_text: SharedString::default(),
            syntax_language,
            syntax_spans: std::sync::Arc::new(Vec::new()),
            syntax_lines: std::sync::Arc::new(Vec::new()),
            last_painted_runs: Vec::new(),
            color_literals: Vec::new(),
            color_swatches: Rc::new(RefCell::new(Vec::new())),
            color_picker: None,
            color_restore_focus: false,
            color_closed_focus: None,
            rename_open: false,
            rename_input,
            rename_original: String::new(),
            rename_targets: Vec::new(),
            rename_anchor: 0,
            rename_error: None,
            _rename_subscription: rename_subscription,
            code_actions_open: false,
            code_actions: Vec::new(),
            code_action_selected: 0,
            selecting: false,
            drag_anchor_line: None,
            gutter_hover: false,
            #[cfg(test)]
            test_origin: Point::default(),
            reveal_caret: false,
            find_open: false,
            replace_open: false,
            find_query,
            replacement,
            find_options: Default::default(),
            find_pattern: None,
            find_scope: None,
            find_matches: Default::default(),
            find_error: None,
            find_revision: None,
            find_anchor: 0,
            goto_open: false,
            goto_input,
            _goto_subscription: goto_subscription,
            palette_open: false,
            context_menu: None,
            palette_query,
            palette_selected: 0,
            _palette_subscription: palette_subscription,
            k_chord: false,
            _find_subscription: subscription,
            blur_subscription: None,
        }
    }
    fn compile_find(&mut self, cx: &mut Context<Self>) {
        let query = self.find_query.read(cx).buffer.text();
        match vela_core::search::Pattern::new_in(query, self.find_options, self.find_scope.clone())
        {
            Ok(pattern) => {
                self.find_pattern = Some(pattern);
                self.find_error = None;
            }
            Err(error) => {
                self.find_pattern = None;
                self.find_error = Some(error);
            }
        }
        self.find_revision = None;
        self.refresh_find();
        cx.notify();
    }
    fn refresh_find(&mut self) {
        if !self.find_open {
            return;
        }
        let revision = self.read(|buffer| buffer.revision());
        if self.find_revision == revision {
            return;
        }
        self.find_matches = self
            .read(|buffer| {
                self.find_pattern
                    .as_ref()
                    .map(|pattern| pattern.highlights(buffer.text()))
                    .unwrap_or_default()
            })
            .unwrap_or_default();
        self.find_revision = revision;
    }
    fn select_find(&mut self, from: usize, previous: bool, cx: &mut Context<Self>) {
        let range = self
            .read(|buffer| {
                self.find_pattern.as_ref().and_then(|pattern| {
                    if previous {
                        pattern.previous(buffer.text(), from)
                    } else {
                        pattern.next(buffer.text(), from)
                    }
                })
            })
            .flatten();
        if let Some(range) = range {
            self.documents
                .borrow_mut()
                .edit(&self.key, |buffer| buffer.select(range.start, range.end));
            self.store_view_selection();
            self.reveal_caret = true;
        }
        cx.notify();
    }
    fn apply_find_range(&mut self, range: Option<Range<usize>>, cx: &mut Context<Self>) {
        if let Some(range) = range {
            self.documents
                .borrow_mut()
                .edit(&self.key, |buffer| buffer.select(range.start, range.end));
            self.store_view_selection();
            self.reveal_caret = true;
        }
        cx.notify();
    }
    fn open_find(&mut self, replace: bool, window: &mut Window, cx: &mut Context<Self>) {
        let (selection, seed) = self
            .read(|buffer| {
                (
                    buffer.selection().start,
                    buffer.text()[buffer.selection()].to_owned(),
                )
            })
            .unwrap_or_default();
        self.find_anchor = selection;
        self.find_open = true;
        self.find_scope = None;
        self.replace_open |= replace;
        if !seed.is_empty() {
            self.find_query
                .update(cx, |input, cx| input.set_text(seed, cx));
        }
        self.find_query
            .update(cx, |input, _| input.buffer.select_all());
        self.compile_find(cx);
        self.select_find(self.find_anchor, false, cx);
        window.focus(&self.find_query.focus_handle(cx), cx);
    }
    fn close_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.find_open = false;
        self.find_matches = Default::default();
        window.focus(&self.focus, cx);
        cx.notify();
    }
    fn open_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.palette_open = true;
        self.palette_selected = 0;
        self.palette_query.update(cx, |input, cx| {
            input.set_text(String::new(), cx);
            input.buffer.select(0, 0);
        });
        self.close_completion(cx);
        window.focus(&self.palette_query.focus_handle(cx), cx);
        cx.notify();
    }
    fn close_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.palette_open = false;
        window.focus(&self.focus, cx);
        cx.notify();
    }
    fn palette_items(&self, cx: &App) -> Vec<&'static str> {
        let query = self.palette_query.read(cx).buffer.text();
        palette_matches(query)
    }
    fn execute_palette(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let items = self.palette_items(cx);
        let Some(command) = items.get(index).copied() else {
            return;
        };
        self.palette_open = false;
        window.focus(&self.focus, cx);
        match command {
            "Format Document" => self.format_document(cx),
            "Format Selection" => self.format_selection(cx),
            "Find" => self.open_find(false, window, cx),
            "Replace" => self.open_find(true, window, cx),
            "Fold" => self.fold_at_selection(false, cx),
            "Unfold" => self.unfold_at_selection(false, cx),
            "Toggle Fold" => self.toggle_fold_at_selection(false, cx),
            "Fold Recursively" => self.fold_at_selection(true, cx),
            "Unfold Recursively" => self.unfold_at_selection(true, cx),
            "Toggle Fold Recursively" => self.toggle_fold_at_selection(true, cx),
            "Fold All" => self.fold_all(cx),
            "Unfold All" => self.unfold_all(cx),
            "Fold All Block Comments" => self.fold_all_block_comments(cx),
            "Fold All Regions" => self.set_all_regions(true, cx),
            "Unfold All Regions" => self.set_all_regions(false, cx),
            "Fold All Except Selected" => self.set_all_except_selection(true, cx),
            "Unfold All Except Selected" => self.set_all_except_selection(false, cx),
            "Go to Line/Column" => self.open_goto_line(window, cx),
            "Toggle Line Comment" => self.toggle_comment(false, cx),
            "Toggle Block Comment" => self.toggle_comment(true, cx),
            "Select All Occurrences" => self.select_all_occurrences(cx),
            "Add Selection to Next Find Match" => self.add_next_occurrence(cx),
            "Add Selection to Previous Find Match" => self.add_previous_occurrence(cx),
            "Move Last Selection to Next Find Match" => {
                self.move_selection_to_next_find_match(cx)
            }
            "Move Last Selection to Previous Find Match" => {
                self.move_selection_to_previous_find_match(cx)
            }
            "Expand Line Selection" => self.expand_line_selection(cx),
            "Add Cursor Above" => self.add_cursor_line(true, cx),
            "Add Cursor Below" => self.add_cursor_line(false, cx),
            "Add Cursors to Line Ends" => self.add_cursors_to_line_ends(cx),
            "Add Cursors to Top" => self.add_cursors_to_edge(false, cx),
            "Add Cursors to Bottom" => self.add_cursors_to_edge(true, cx),
            "Move Line Up" => self.move_lines(false, cx),
            "Move Line Down" => self.move_lines(true, cx),
            "Copy Line Up" => self.copy_lines(false, cx),
            "Copy Line Down" => self.copy_lines(true, cx),
            "Join Lines" => self.join_lines(cx),
            "Indent Line" => self.shift_lines(false, cx),
            "Outdent Line" => self.shift_lines(true, cx),
            "Insert Line Above" => self.insert_line(true, cx),
            "Insert Line Below" => self.insert_line(false, cx),
            "Delete Line" => self.delete_selected_lines(cx),
            "Trim Trailing Whitespace" => self.trim_trailing_whitespace(cx),
            "Go to Bracket" => self.go_to_bracket(cx),
            "Go to Next Problem" => self.go_to_problem(true, cx),
            "Go to Previous Problem" => self.go_to_problem(false, cx),
            "Sort Lines Ascending" => self.apply_line_transform(
                |text, selection| sort_lines_at(text, selection, false),
                cx,
            ),
            "Sort Lines Descending" => self.apply_line_transform(
                |text, selection| sort_lines_at(text, selection, true),
                cx,
            ),
            "Reverse Lines" => self.apply_line_transform(reverse_lines_at, cx),
            "Delete Duplicate Lines" => {
                self.apply_line_transform(delete_duplicate_lines_at, cx)
            }
            "Transform to Uppercase" => {
                self.transform_selection_case(CaseStyle::Upper, cx)
            }
            "Transform to Lowercase" => {
                self.transform_selection_case(CaseStyle::Lower, cx)
            }
            "Transform to Title Case" => {
                self.transform_selection_case(CaseStyle::Title, cx)
            }
            "Transform to Snake Case" => {
                self.transform_selection_case(CaseStyle::Snake, cx)
            }
            "Transform to Camel Case" => {
                self.transform_selection_case(CaseStyle::Camel, cx)
            }
            "Transform to Pascal Case" => {
                self.transform_selection_case(CaseStyle::Pascal, cx)
            }
            "Transform to Kebab Case" => {
                self.transform_selection_case(CaseStyle::Kebab, cx)
            }
            "Transpose Characters" => self.transpose_characters(cx),
            "Duplicate Selection" => self.duplicate_selection(cx),
            "Select to Bracket" => self.select_to_bracket(cx),
            "Remove Brackets" => self.remove_brackets(cx),
            _ => {}
        }
        cx.notify();
    }
    fn transform_selection_case(&mut self, style: CaseStyle, cx: &mut Context<Self>) {
        let Some((text, primary)) = self.documents.borrow().get(&self.key).map(|document| {
            (
                document.buffer.text().to_owned(),
                self.view_selection(),
            )
        }) else {
            return;
        };
        let ranges = self.selection_ranges();
        let primary_index = ranges
            .iter()
            .position(|range| *range == primary)
            .unwrap_or(0);
        let mut edits = Vec::new();
        for range in &ranges {
            let range = if range.is_empty() {
                let caret = range.start;
                let Some((start, end)) = text
                    .unicode_word_indices()
                    .find(|(start, word)| *start <= caret && caret <= start + word.len())
                    .map(|(start, word)| (start, start + word.len()))
                else {
                    continue;
                };
                start..end
            } else {
                range.clone()
            };
            let value = &text[range.clone()];
            let transformed = apply_case_style(value, style);
            if transformed != value {
                edits.push((range, transformed));
            }
        }
        if edits.is_empty() {
            return;
        }
        let mapped = ranges
            .iter()
            .map(|range| map_replacement_range(range.clone(), &edits))
            .collect::<Vec<_>>();
        let selected = mapped
            .get(primary_index)
            .cloned()
            .unwrap_or(primary);
        self.edit(
            move |buffer| {
                buffer.replace_many_with(&edits, 0);
                buffer.select(selected.start, selected.end);
            },
            cx,
        );
        self.extra_cursors = mapped
            .into_iter()
            .enumerate()
            .filter(|(index, _)| *index != primary_index)
            .map(|(_, range)| range)
            .collect();
        self.extra_cursors.sort_by_key(|range| range.start);
        cx.notify();
    }
    fn tab_indent(&mut self, outdent: bool, cx: &mut Context<Self>) {
        if outdent {
            self.shift_lines(true, cx);
            return;
        }
        let Some((text, selection)) = self.documents.borrow().get(&self.key).map(|document| {
            (
                document.buffer.text().to_owned(),
                self.view_selection(),
            )
        }) else {
            return;
        };
        if !selection.is_empty() {
            let start_line = text[..selection.start]
                .bytes()
                .filter(|byte| *byte == b'\n')
                .count();
            let end_line = text[..selection.end]
                .bytes()
                .filter(|byte| *byte == b'\n')
                .count();
            let line_start = text[..selection.start]
                .rfind('\n')
                .map_or(0, |index| index + 1);
            let line_end = text[line_start..]
                .find('\n')
                .map_or(text.len(), |offset| line_start + offset);
            let whole_line = start_line != end_line
                || (selection.start <= line_start && selection.end >= line_end);
            if whole_line {
                self.shift_lines(false, cx);
                return;
            }
        }
        let spaces = spaces_to_next_tab_stop(&text, selection.start);
        self.edit(
            move |buffer| {
                buffer.replace(selection.clone(), &spaces);
                let caret = selection.start + spaces.len();
                buffer.select(caret, caret);
            },
            cx,
        );
    }
    fn duplicate_selection(&mut self, cx: &mut Context<Self>) {
        let Some((text, selection)) = self.documents.borrow().get(&self.key).map(|document| {
            (
                document.buffer.text().to_owned(),
                self.view_selection(),
            )
        }) else {
            return;
        };
        let Some((duplicated, selected)) = duplicate_selection_at(&text, selection) else {
            return;
        };
        self.edit(
            move |buffer| {
                let length = buffer.text().len();
                buffer.replace(0..length, &duplicated);
                buffer.select(selected.start, selected.end);
            },
            cx,
        );
        self.extra_cursors.clear();
        cx.notify();
    }
    fn remove_brackets(&mut self, cx: &mut Context<Self>) {
        let Some((text, selection)) = self.documents.borrow().get(&self.key).map(|document| {
            (
                document.buffer.text().to_owned(),
                self.view_selection(),
            )
        }) else {
            return;
        };
        let Some((removed, selected)) = remove_brackets_at(&text, selection) else {
            return;
        };
        self.edit(
            move |buffer| {
                let length = buffer.text().len();
                buffer.replace(0..length, &removed);
                buffer.select(selected.start, selected.end);
            },
            cx,
        );
        self.extra_cursors.clear();
        cx.notify();
    }
    fn select_to_bracket(&mut self, cx: &mut Context<Self>) {
        let Some((text, selection)) = self.documents.borrow().get(&self.key).map(|document| {
            (
                document.buffer.text().to_owned(),
                self.view_selection(),
            )
        }) else {
            return;
        };
        let Some((open, close)) = crate::brackets::select_target(&text, selection.start) else {
            return;
        };
        let selected = open.start..close.end;
        self.restore_view_selection();
        self.documents.borrow_mut().edit(&self.key, |buffer| {
            buffer.select(selected.start, selected.end);
        });
        self.store_view_selection();
        self.extra_cursors.clear();
        self.reveal_caret = true;
        cx.notify();
    }
    fn transpose_characters(&mut self, cx: &mut Context<Self>) {
        let Some((text, selection)) = self.documents.borrow().get(&self.key).map(|document| {
            (
                document.buffer.text().to_owned(),
                self.view_selection(),
            )
        }) else {
            return;
        };
        if !selection.is_empty() {
            return;
        }
        let Some((range, replacement, caret)) = transpose_at(&text, selection.start) else {
            return;
        };
        self.edit(
            move |buffer| {
                buffer.replace(range, &replacement);
                buffer.select(caret, caret);
            },
            cx,
        );
        self.extra_cursors.clear();
        cx.notify();
    }
    fn apply_line_transform(
        &mut self,
        transform: impl FnOnce(&str, Range<usize>) -> Option<(String, Range<usize>)>,
        cx: &mut Context<Self>,
    ) {
        let Some((text, selection)) = self.documents.borrow().get(&self.key).map(|document| {
            (
                document.buffer.text().to_owned(),
                self.view_selection(),
            )
        }) else {
            return;
        };
        let Some((changed, selected)) = transform(&text, selection) else {
            return;
        };
        self.edit(
            move |buffer| {
                let length = buffer.text().len();
                buffer.replace(0..length, &changed);
                buffer.select(selected.start, selected.end);
            },
            cx,
        );
        self.extra_cursors.clear();
        cx.notify();
    }
    fn on_palette_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let items = self.palette_items(cx);
        match event.keystroke.key.as_str() {
            "escape" => self.close_palette(window, cx),
            "up" => {
                if !items.is_empty() {
                    self.palette_selected =
                        (self.palette_selected + items.len() - 1) % items.len();
                    cx.notify();
                }
            }
            "down" => {
                if !items.is_empty() {
                    self.palette_selected = (self.palette_selected + 1) % items.len();
                    cx.notify();
                }
            }
            "enter" => self.execute_palette(self.palette_selected, window, cx),
            _ => return,
        }
        cx.stop_propagation();
    }
    fn render_palette(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::default();
        let items = self.palette_items(cx);
        let left = self
            .bounds
            .map(|bounds| ((f32::from(bounds.size.width) - 440.) / 2.).max(8.))
            .unwrap_or(12.);
        let mut menu = div()
            .id("editor-command-palette")
            .debug_selector(|| "editor-command-palette".into())
            .role(Role::Group)
            .aria_label("Command palette")
            .absolute()
            .left(px(left))
            .top(px(10.))
            .w(px(440.))
            .max_h(px(300.))
            .overflow_hidden()
            .p(px(6.))
            .rounded(px(8.))
            .border_1()
            .border_color(theme.border_strong)
            .bg(theme.panel)
            .shadow(vec![gpui::BoxShadow {
                inset: false,
                offset: point(px(0.), px(4.)),
                blur_radius: px(14.),
                spread_radius: px(0.),
                color: theme::rgba(0, 0, 0, 0.22).into(),
            }])
            .flex()
            .flex_col()
            .gap(px(2.))
            .child(self.palette_query.clone());
        if items.is_empty() {
            menu = menu.child(
                div()
                    .px(px(8.))
                    .py(px(6.))
                    .text_size(px(11.))
                    .text_color(theme.dim)
                    .child("No matching commands"),
            );
        }
        for (index, command) in items.iter().enumerate() {
            let selected = index == self.palette_selected;
            let id = format!("editor-palette-{index}");
            let selector = id.clone();
            menu = menu.child(
                div()
                    .id(SharedString::from(id))
                    .debug_selector(move || selector.clone())
                    .role(Role::ListBoxOption)
                    .aria_label(SharedString::from(*command))
                    .aria_selected(selected)
                    .px(px(8.))
                    .py(px(5.))
                    .rounded(px(4.))
                    .text_size(px(11.5))
                    .text_color(if selected { theme.text } else { theme.dim })
                    .when(selected, |row| row.bg(theme.selected))
                    .cursor_pointer()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |editor, _, window, cx| {
                            editor.execute_palette(index, window, cx);
                            cx.stop_propagation();
                        }),
                    )
                    .child(SharedString::from(*command)),
            );
        }
        menu.on_key_down(cx.listener(Self::on_palette_key))
            .into_any_element()
    }
    fn render_context_menu(&self, window: &Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let point = self.context_menu?;
        let theme = Theme::default();
        let width = 214.;
        let root = self.bounds;
        let max_x = root
            .map(|bounds| f32::from(bounds.size.width) - width)
            .unwrap_or(f32::from(window.viewport_size().width) - width);
        let max_y = root
            .map(|bounds| f32::from(bounds.size.height) - 250.)
            .unwrap_or(f32::from(window.viewport_size().height) - 250.);
        let left = f32::from(point.x).min(max_x).max(0.);
        let top = f32::from(point.y).min(max_y).max(0.);
        let item = |label: &'static str, selector: &'static str| {
            div()
                .id(SharedString::from(selector))
                .debug_selector(move || selector.into())
                .role(Role::MenuItem)
                .aria_label(label)
                .h(px(27.))
                .px(px(8.))
                .rounded(px(5.))
                .flex()
                .items_center()
                .text_size(px(12.))
                .text_color(theme.text)
                .cursor_pointer()
                .hover(|style| style.bg(theme.selected))
                .child(label)
        };
        let separator = || {
            div()
                .mx(px(6.))
                .my(px(3.))
                .h(px(1.))
                .bg(theme.border)
        };
        Some(
            div()
                .id("editor-context-menu")
                .debug_selector(|| "editor-context-menu".into())
                .role(Role::Menu)
                .aria_label("Editor actions")
                .absolute()
                .left(px(left))
                .top(px(top))
                .w(px(width))
                .p(px(4.))
                .rounded(px(8.))
                .border_1()
                .border_color(theme.border_strong)
                .bg(theme.panel)
                .shadow(theme.large_shadow())
                .flex()
                .flex_col()
                .gap(px(1.))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
                .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                    this.context_menu = None;
                    cx.notify();
                }))
                .child(
                    item("Format Document", "editor-format-document")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.context_menu = None;
                            this.format_document(cx);
                        })),
                )
                .child(
                    item("Format Selection", "editor-format-selection")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.context_menu = None;
                            this.format_selection(cx);
                        })),
                )
                .child(separator())
                .child(
                    item("Cut", "editor-context-cut")
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.context_menu = None;
                            this.menu_key("x", false, window, cx);
                        })),
                )
                .child(
                    item("Copy", "editor-context-copy")
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.context_menu = None;
                            this.menu_key("c", false, window, cx);
                        })),
                )
                .child(
                    item("Paste", "editor-context-paste")
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.context_menu = None;
                            this.menu_key("v", false, window, cx);
                        })),
                )
                .child(
                    item("Select All", "editor-context-select-all")
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.context_menu = None;
                            this.menu_key("a", false, window, cx);
                        })),
                )
                .child(separator())
                .child(
                    item("Go to Line/Column…", "editor-context-goto")
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.context_menu = None;
                            this.open_goto_line(window, cx);
                        })),
                )
                .child(
                    item("Command Palette…", "editor-context-palette")
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.context_menu = None;
                            this.open_palette(window, cx);
                        })),
                )
                .into_any_element(),
        )
    }

    fn open_goto_line(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.goto_open = true;
        self.goto_input.update(cx, |input, cx| {
            input.set_text(String::new(), cx);
            input.buffer.select(0, 0);
        });
        window.focus(&self.goto_input.focus_handle(cx), cx);
        cx.notify();
    }
    fn close_goto_line(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.goto_open = false;
        window.focus(&self.focus, cx);
        cx.notify();
    }
    fn submit_goto_line(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let value = self.goto_input.read(cx).buffer.text().to_owned();
        let Some(offset) = self
            .read(|buffer| goto_line_offset(buffer.text(), &value))
            .flatten()
        else {
            cx.notify();
            return;
        };
        self.restore_view_selection();
        self.documents.borrow_mut().edit(&self.key, |buffer| {
            buffer.select(offset, offset);
        });
        self.store_view_selection();
        self.reveal_caret = true;
        self.close_goto_line(window, cx);
    }
    fn on_goto_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        match event.keystroke.key.as_str() {
            "escape" => self.close_goto_line(window, cx),
            "enter" => self.submit_goto_line(window, cx),
            _ => return,
        }
        cx.stop_propagation();
    }
    fn render_goto_line(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::default();
        let value = self.goto_input.read(cx).buffer.text().to_owned();
        let text = self
            .read(|buffer| buffer.text().to_owned())
            .unwrap_or_default();
        let line_count = text.bytes().filter(|byte| *byte == b'\n').count() + 1;
        let (current_line, current_column) = self
            .read(|buffer| line_column_at(buffer.text(), buffer.caret()))
            .unwrap_or((1, 1));
        let status = match parse_goto_line(&value, line_count) {
            Some((line, column)) => {
                let line_start = if line == 1 {
                    0
                } else {
                    text.match_indices('\n')
                        .nth(line - 2)
                        .map_or(0, |(index, _)| index + 1)
                };
                let line_end = text[line_start..]
                    .find('\n')
                    .map_or(text.len(), |offset| line_start + offset);
                let max_column = text[line_start..line_end].graphemes(true).count() + 1;
                if column <= max_column {
                    format!("Go to line {line} and character {column}.")
                } else {
                    format!("Go to line {line}.")
                }
            }
            None if line_count > 1 => format!(
                "Current Line: {current_line}, Character: {current_column}. Type a line number between 1 and {line_count} to navigate to."
            ),
            None => format!(
                "Current Line: {current_line}, Character: {current_column}. Type a line number to navigate to."
            ),
        };
        let left = self
            .bounds
            .map(|bounds| ((f32::from(bounds.size.width) - 360.) / 2.).max(8.))
            .unwrap_or(12.);
        let input = self.goto_input.clone();
        div()
            .id("editor-goto-line")
            .debug_selector(|| "editor-goto-line".into())
            .role(Role::Group)
            .aria_label(SharedString::from(status.clone()))
            .absolute()
            .left(px(left))
            .top(px(10.))
            .w(px(360.))
            .p(px(6.))
            .rounded(px(8.))
            .border_1()
            .border_color(theme.border_strong)
            .bg(theme.panel)
            .shadow(vec![gpui::BoxShadow {
                inset: false,
                offset: point(px(0.), px(4.)),
                blur_radius: px(14.),
                spread_radius: px(0.),
                color: theme::rgba(0, 0, 0, 0.22).into(),
            }])
            .flex()
            .flex_col()
            .gap(px(4.))
            .child(input)
            .child(
                div()
                    .id("editor-goto-status")
                    .debug_selector(|| "editor-goto-status".into())
                    .role(Role::Label)
                    .aria_label(SharedString::from(status.clone()))
                    .text_size(px(10.5))
                    .text_color(theme.dim)
                    .child(SharedString::from(status)),
            )
            .on_key_down(cx.listener(Self::on_goto_key))
            .into_any_element()
    }
    fn next_find(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        let range = self
            .read(|buffer| {
                self.find_pattern
                    .as_ref()
                    .and_then(|pattern| pattern.next_after(buffer.text(), &buffer.selection()))
            })
            .flatten();
        self.apply_find_range(range, cx);
    }
    fn previous_find(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        let from = self.read(|buffer| buffer.selection().start).unwrap_or(0);
        self.select_find(from, true, cx);
    }
    fn toggle_case(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.find_options.match_case = !self.find_options.match_case;
        self.compile_find(cx);
        self.select_find(self.find_anchor, false, cx);
    }
    fn toggle_word(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.find_options.whole_word = !self.find_options.whole_word;
        self.compile_find(cx);
        self.select_find(self.find_anchor, false, cx);
    }
    fn toggle_regex(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.find_options.regex = !self.find_options.regex;
        self.compile_find(cx);
        self.select_find(self.find_anchor, false, cx);
    }
    fn toggle_preserve_case(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.find_options.preserve_case = !self.find_options.preserve_case;
        self.compile_find(cx);
        self.select_find(self.find_anchor, false, cx);
    }
    fn toggle_scope(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        if self.find_scope.is_some() {
            self.find_scope = None;
        } else {
            let Some(selection) = self
                .read(|buffer| buffer.selection())
                .filter(|range| !range.is_empty())
            else {
                return;
            };
            self.find_scope = Some(selection);
        }
        self.compile_find(cx);
        self.select_find(self.find_anchor, false, cx);
    }
    fn toggle_replace(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.replace_open = !self.replace_open;
        cx.notify();
    }
    fn replace_one(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        let replacement = self.replacement.read(cx).buffer.text().to_owned();
        let range = self
            .read(|buffer| {
                let selection = buffer.selection();
                self.find_pattern.as_ref().and_then(|pattern| {
                    pattern
                        .matches(buffer.text())
                        .find(|range| *range == selection)
                })
            })
            .flatten();
        if let Some(range) = range {
            let replacement = self
                .read(|buffer| {
                    self.find_pattern
                        .as_ref()
                        .map(|pattern| pattern.expand(buffer.text(), &range, &replacement))
                })
                .flatten()
                .unwrap_or(replacement);
            let next = range.start + replacement.len();
            self.edit(|buffer| buffer.replace(range, &replacement), cx);
            self.refresh_find();
            self.select_find(next, false, cx);
        } else {
            // Monaco selects the next match on the first Replace when the
            // selection no longer sits on a match. Only a subsequent click edits.
            let from = self.read(|buffer| buffer.selection().start).unwrap_or(0);
            self.select_find(from, false, cx);
        }
    }
    fn replace_all(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        let replacement = self.replacement.read(cx).buffer.text().to_owned();
        let result = self
            .read(|buffer| {
                self.find_pattern
                    .as_ref()
                    .map(|pattern| pattern.replace_all(buffer.text(), &replacement))
            })
            .flatten();
        if let Some((text, count)) = result
            && count > 0
        {
            self.edit(|buffer| buffer.replace(0..buffer.text().len(), &text), cx);
            self.refresh_find();
        }
    }
    fn on_find_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let modifiers = event.keystroke.modifiers;
        let replace_focused = self.replacement.focus_handle(cx).is_focused(window);
        match event.keystroke.key.as_str() {
            "escape" => self.close_find(window, cx),
            "enter" if modifiers.platform && (modifiers.alt || replace_focused) => {
                self.replace_all(window, cx);
            }
            "enter" if replace_focused && !modifiers.shift => self.replace_one(window, cx),
            "1" if modifiers.platform && modifiers.shift => self.replace_one(window, cx),
            "enter" if modifiers.shift => self.previous_find(window, cx),
            "enter" => self.next_find(window, cx),
            "r" if modifiers.alt => self.toggle_regex(window, cx),
            "c" if modifiers.alt => self.toggle_preserve_case(window, cx),
            "l" if modifiers.alt => self.toggle_scope(window, cx),
            _ => return,
        }
        cx.stop_propagation();
    }
    fn render_find(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::default();
        let selection = self.read(|buffer| buffer.selection());
        let current = self
            .find_matches
            .ranges
            .iter()
            .position(|range| Some(range) == selection.as_ref())
            .map(|index| index + 1);
        let count = self.find_matches.ranges.len();
        let status = if let Some(error) = &self.find_error {
            error.clone()
        } else if count == 0 {
            "No results".into()
        } else {
            format!(
                "{} of {}{}",
                current.map(|n| n.to_string()).unwrap_or_else(|| "—".into()),
                count,
                if self.find_matches.more { "+" } else { "" }
            )
        };
        let query = self.find_query.clone();
        let replacement = self.replacement.clone();
        let button = |id: &'static str,
                      label: &'static str,
                      text: &'static str,
                      active: bool,
                      action: fn(&mut Self, &mut Window, &mut Context<Self>)| {
            div()
                .id(id)
                .debug_selector(move || id.to_owned())
                .role(Role::Button)
                .aria_label(label)
                .tab_index(0)
                .px(px(6.))
                .py(px(3.))
                .rounded(px(3.))
                .cursor_pointer()
                .bg(if active {
                    theme.accent.opacity(0.2)
                } else {
                    theme.text.opacity(0.)
                })
                .hover(|style| style.bg(theme.text.opacity(0.08)))
                .on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default())
                .on_click(cx.listener(move |this, _, window, cx| action(this, window, cx)))
                .child(text)
                .into_any_element()
        };
        let mut panel = div()
            .id("editor-find")
            .role(Role::Group)
            .aria_label("Find and Replace")
            .absolute()
            .top(px(8.))
            .right(px(8.))
            .w(px(460.))
            .max_w(relative(0.95))
            .p(px(6.))
            .rounded(px(5.))
            .border_1()
            .border_color(theme.border_strong)
            .bg(theme.elevated)
            .text_size(px(12.))
            .line_height(px(18.))
            .flex()
            .flex_col()
            .gap(px(4.))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(3.))
                    .child(button(
                        "find-toggle-replace",
                        "Toggle Replace",
                        "↕",
                        self.replace_open,
                        Self::toggle_replace,
                    ))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .p(px(4.))
                            .border_1()
                            .border_color(theme.border)
                            .bg(theme.inset)
                            .child(query),
                    )
                    .child(button(
                        "find-case",
                        "Match Case",
                        "Aa",
                        self.find_options.match_case,
                        Self::toggle_case,
                    ))
                    .child(button(
                        "find-word",
                        "Match Whole Word",
                        "ab",
                        self.find_options.whole_word,
                        Self::toggle_word,
                    ))
                    .child(button(
                        "find-regex",
                        "Use Regular Expression",
                        ".*",
                        self.find_options.regex,
                        Self::toggle_regex,
                    ))
                    .child(button(
                        "find-preserve-case",
                        "Preserve Case",
                        "AB",
                        self.find_options.preserve_case,
                        Self::toggle_preserve_case,
                    ))
                    .child(button(
                        "find-scope",
                        "Find in Selection",
                        "▭",
                        self.find_scope.is_some(),
                        Self::toggle_scope,
                    ))
                    .child(button(
                        "find-previous",
                        "Previous Match",
                        "↑",
                        false,
                        Self::previous_find,
                    ))
                    .child(button(
                        "find-next",
                        "Next Match",
                        "↓",
                        false,
                        Self::next_find,
                    ))
                    .child(button(
                        "find-close",
                        "Close Find",
                        "×",
                        false,
                        Self::close_find,
                    )),
            );
        if self.replace_open {
            panel = panel.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .p(px(4.))
                            .border_1()
                            .border_color(theme.border)
                            .bg(theme.inset)
                            .child(replacement),
                    )
                    .child(button(
                        "replace-one",
                        "Replace",
                        "Replace",
                        false,
                        Self::replace_one,
                    ))
                    .child(button(
                        "replace-all",
                        "Replace All",
                        "All",
                        false,
                        Self::replace_all,
                    )),
            );
        }
        panel
            .child(
                div()
                    .id("find-status")
                    .role(Role::Label)
                    .aria_label(SharedString::from(status.clone()))
                    .text_color(theme.dim)
                    .child(status),
            )
            .on_key_down(cx.listener(Self::on_find_key))
            .into_any_element()
    }
    /// Adopt the shared buffer's current caret as this view's selection.
    /// Direct buffer edits (recovery, tests) publish their caret this way.
    #[cfg(test)]
    pub fn adopt_shared_selection(&mut self) {
        self.store_view_selection();
    }
    /// Show one document in more than one pane: from now on this editor keeps
    /// its own caret/selection instead of mirroring the shared buffer.
    pub fn set_per_view_selection(&mut self, enabled: bool) {
        if enabled && !self.per_view_selection {
            self.store_view_selection();
        }
        self.per_view_selection = enabled;
    }
    /// Copy this view's caret/selection onto the shared buffer before reading
    /// it. Silent: rendering another pane must not end the typing undo group.
    /// A lone editor instead adopts the buffer's selection, so direct buffer
    /// edits (reload, recovery, tests) still move its caret.
    pub fn restore_view_selection(&self) {
        if !self.per_view_selection {
            self.store_view_selection();
            return;
        }
        let Ok(mut documents) = self.documents.try_borrow_mut() else {
            return;
        };
        if documents.get(&self.key).is_some() {
            let (anchor, caret) = (self.view_anchor.get(), self.view_caret.get());
            documents.edit(&self.key, |buffer| buffer.select_silent(anchor, caret));
        }
    }
    /// Adopt the shared buffer's caret after an operation on this view.
    fn store_view_selection(&self) {
        if let Some(document) = self.documents.borrow().get(&self.key) {
            self.view_anchor.set(document.buffer.anchor());
            self.view_caret.set(document.buffer.caret());
        }
    }
    fn view_selection(&self) -> Range<usize> {
        let anchor = self.view_anchor.get();
        let caret = self.view_caret.get();
        anchor.min(caret)..anchor.max(caret)
    }
    fn view_caret(&self) -> usize {
        self.view_caret.get()
    }
    fn read<R>(&self, f: impl FnOnce(&TextBuffer) -> R) -> Option<R> {
        self.restore_view_selection();
        self.documents.borrow().get(&self.key).map(|d| f(&d.buffer))
    }
    fn edit(&mut self, f: impl FnOnce(&mut TextBuffer), cx: &mut Context<Self>) {
        self.restore_view_selection();
        self.documents.borrow_mut().edit(&self.key, f);
        self.store_view_selection();
        self.caret.update(cx, |caret, cx| caret.reset(cx));
        self.sync_lines();
        self.reveal_caret = true;
        cx.emit(Edited);
        cx.notify();
    }
    fn format_selection(&mut self, cx: &mut Context<Self>) {
        let Some((text, primary)) = self.documents.borrow().get(&self.key).map(|document| {
            (
                document.buffer.text().to_owned(),
                self.view_selection(),
            )
        }) else {
            return;
        };
        let ranges = self.selection_ranges();
        let mut merged = ranges
            .iter()
            .map(|range| crate::formatting::line_range(&text, range.clone()))
            .collect::<Vec<_>>();
        merged.sort_by_key(|range| range.start);
        let mut merged_ranges: Vec<std::ops::Range<usize>> = Vec::new();
        for range in merged {
            if let Some(last) = merged_ranges.last_mut()
                && range.start <= last.end
            {
                last.end = last.end.max(range.end);
            } else {
                merged_ranges.push(range);
            }
        }
        let edits = merged_ranges
            .iter()
            .filter_map(|range| {
                crate::formatting::selection_edit(&self.key.rel, &text, range.clone())
            })
            .collect::<Vec<_>>();
        if edits.is_empty()
            || edits
                .iter()
                .all(|edit| edit.text == text[edit.range.clone()])
        {
            return;
        }
        let mut starts = Vec::with_capacity(edits.len());
        let mut delta = 0i64;
        for edit in &edits {
            starts.push((edit.range.start as i64 + delta) as usize);
            delta += edit.text.len() as i64 - (edit.range.end - edit.range.start) as i64;
        }
        let mut final_ranges = Vec::with_capacity(ranges.len());
        for original in &ranges {
            let found = edits.iter().enumerate().find(|(_, edit)| {
                edit.range.start <= original.start && original.start <= edit.range.end
            });
            if let Some((index, edit)) = found {
                let old = &text[edit.range.clone()];
                let start = starts[index];
                let relative_start = original
                    .start
                    .saturating_sub(edit.range.start)
                    .min(old.len());
                let relative_end = original.end.saturating_sub(edit.range.start).min(old.len());
                let mapped_start = start + remap_caret(old, &edit.text, relative_start);
                let mapped_end = if original.is_empty() {
                    mapped_start
                } else {
                    start + remap_caret(old, &edit.text, relative_end)
                };
                final_ranges.push(mapped_start..mapped_end);
            } else {
                let mut offset = original.start as i64;
                for edit in &edits {
                    if edit.range.end <= original.start {
                        offset +=
                            edit.text.len() as i64 - (edit.range.end - edit.range.start) as i64;
                    }
                }
                let offset = offset.clamp(0, text.len() as i64) as usize;
                final_ranges.push(offset..offset);
            }
        }
        if final_ranges.is_empty() {
            return;
        }
        let primary_index = ranges
            .iter()
            .position(|range| range == &primary)
            .unwrap_or(0)
            .min(final_ranges.len() - 1);
        let selected = final_ranges[primary_index].clone();
        let mut extra = final_ranges
            .iter()
            .enumerate()
            .filter(|(index, _)| *index != primary_index)
            .map(|(_, range)| range.clone())
            .filter(|range| range != &selected)
            .collect::<Vec<_>>();
        extra.sort_by_key(|range| range.start);
        extra.dedup();
        let edits = edits
            .into_iter()
            .map(|edit| (edit.range, edit.text))
            .collect::<Vec<_>>();
        self.edit(
            move |buffer| {
                buffer.replace_many_with(&edits, 0);
                buffer.select(selected.start, selected.end);
            },
            cx,
        );
        self.extra_cursors = extra;
    }
    fn format_document(&mut self, cx: &mut Context<Self>) {
        let Some((text, caret)) = self
            .documents
            .borrow()
            .get(&self.key)
            .map(|document| (document.buffer.text().to_owned(), self.view_caret()))
        else {
            return;
        };
        let Some(formatted) = crate::formatting::document(&self.key.rel, &text) else {
            return;
        };
        let caret = remap_caret(&text, &formatted, caret);
        self.edit(
            move |buffer| {
                let length = buffer.text().len();
                buffer.replace(0..length, &formatted);
                buffer.select(caret, caret);
            },
            cx,
        );
    }
    fn toggle_comment(&mut self, block_only: bool, cx: &mut Context<Self>) {
        let Some((text, selection)) = self.documents.borrow().get(&self.key).map(|document| {
            (
                document.buffer.text().to_owned(),
                self.view_selection(),
            )
        }) else {
            return;
        };
        let Some(toggle) =
            comment_toggle_for(&self.key.rel, &text, selection, block_only)
        else {
            return;
        };
        if toggle.edits.is_empty() {
            return;
        }
        let CommentToggle { edits, selection } = toggle;
        self.edit(
            move |buffer| {
                buffer.replace_many_with(&edits, 0);
                buffer.select(selection.start, selection.end);
            },
            cx,
        );
    }
    fn shift_lines(&mut self, outdent: bool, cx: &mut Context<Self>) {
        let Some((text, primary)) = self.documents.borrow().get(&self.key).map(|document| {
            (
                document.buffer.text().to_owned(),
                self.view_selection(),
            )
        }) else {
            return;
        };
        let ranges = self.selection_ranges();
        let primary_index = ranges
            .iter()
            .position(|range| *range == primary)
            .unwrap_or(0);
        let Some((edits, mapped)) = shift_line_edits(&text, &ranges, outdent) else {
            return;
        };
        let selected = mapped
            .get(primary_index)
            .cloned()
            .unwrap_or(primary.clone());
        self.edit(
            move |buffer| {
                buffer.replace_many_with(&edits, 0);
                buffer.select(selected.start, selected.end);
            },
            cx,
        );
        self.extra_cursors = mapped
            .into_iter()
            .enumerate()
            .filter(|(index, _)| *index != primary_index)
            .map(|(_, range)| range)
            .collect();
        self.extra_cursors.sort_by_key(|range| range.start);
        cx.notify();
    }
    fn go_to_problem(&mut self, forward: bool, cx: &mut Context<Self>) {
        let Some((text, caret)) = self.documents.borrow().get(&self.key).map(|document| {
            (
                document.buffer.text().to_owned(),
                self.view_caret(),
            )
        }) else {
            return;
        };
        let Some(target) = diagnostic_target(&text, caret, &self.diagnostics, forward) else {
            return;
        };
        self.restore_view_selection();
        self.documents.borrow_mut().edit(&self.key, |buffer| {
            buffer.select(target, target);
        });
        self.store_view_selection();
        self.extra_cursors.clear();
        self.reveal_caret = true;
        cx.notify();
    }
    fn go_to_bracket(&mut self, cx: &mut Context<Self>) {
        let Some((text, selection)) = self.documents.borrow().get(&self.key).map(|document| {
            (
                document.buffer.text().to_owned(),
                self.view_selection(),
            )
        }) else {
            return;
        };
        let Some(target) = crate::brackets::jump_target(&text, selection.start) else {
            return;
        };
        self.restore_view_selection();
        self.documents.borrow_mut().edit(&self.key, |buffer| {
            buffer.select(target, target);
        });
        self.store_view_selection();
        self.extra_cursors.clear();
        self.reveal_caret = true;
        cx.notify();
    }
    fn delete_all(&mut self, left: bool, cx: &mut Context<Self>) {
        let Some(text) = self.read(|buffer| buffer.text().to_owned()) else {
            return;
        };
        let primary = self.read(|buffer| buffer.selection()).unwrap_or_default();
        let ranges = self.selection_ranges();
        let primary_index = ranges
            .iter()
            .position(|range| *range == primary)
            .unwrap_or(0);
        let Some((edits, mapped)) = delete_all_edits(&text, &ranges, left) else {
            return;
        };
        let target = mapped
            .get(primary_index)
            .copied()
            .unwrap_or(primary.start);
        self.edit(
            move |buffer| {
                buffer.replace_many_with(&edits, 0);
                buffer.select(target, target);
            },
            cx,
        );
        self.extra_cursors = mapped
            .into_iter()
            .enumerate()
            .filter(|(index, _)| *index != primary_index)
            .map(|(_, target)| target..target)
            .collect();
        self.extra_cursors.sort_by_key(|range| range.start);
        cx.notify();
    }
    fn trim_trailing_whitespace(&mut self, cx: &mut Context<Self>) {
        let Some((text, caret)) = self.documents.borrow().get(&self.key).map(|document| {
            (
                document.buffer.text().to_owned(),
                self.view_caret(),
            )
        }) else {
            return;
        };
        let Some((trimmed, caret)) = trim_trailing_whitespace_at(&text, caret, &self.key.rel)
        else {
            return;
        };
        self.edit(
            move |buffer| {
                let length = buffer.text().len();
                buffer.replace(0..length, &trimmed);
                buffer.select(caret, caret);
            },
            cx,
        );
    }
    fn join_lines(&mut self, cx: &mut Context<Self>) {
        let Some((text, selection)) = self.documents.borrow().get(&self.key).map(|document| {
            (
                document.buffer.text().to_owned(),
                self.view_selection(),
            )
        }) else {
            return;
        };
        let Some((joined, selected)) = join_lines_at(&text, selection.clone()) else {
            return;
        };
        if joined == text && selected == selection {
            return;
        }
        self.edit(
            move |buffer| {
                let length = buffer.text().len();
                buffer.replace(0..length, &joined);
                buffer.select(selected.start, selected.end);
            },
            cx,
        );
    }
    fn insert_line(&mut self, before: bool, cx: &mut Context<Self>) {
        let Some((text, caret)) = self.documents.borrow().get(&self.key).map(|document| {
            (
                document.buffer.text().to_owned(),
                self.view_caret(),
            )
        }) else {
            return;
        };
        let (inserted, caret) = insert_line_at(&text, caret, before, &self.key.rel);
        self.edit(
            move |buffer| {
                let length = buffer.text().len();
                buffer.replace(0..length, &inserted);
                buffer.select(caret, caret);
            },
            cx,
        );
    }
    fn delete_selected_lines(&mut self, cx: &mut Context<Self>) {
        let Some((text, selection, caret)) =
            self.documents.borrow().get(&self.key).map(|document| {
                (
                    document.buffer.text().to_owned(),
                    self.view_selection(),
                    self.view_caret(),
                )
            })
        else {
            return;
        };
        let Some((deleted, caret)) = delete_lines_at(&text, selection, caret) else {
            return;
        };
        self.edit(
            move |buffer| {
                let length = buffer.text().len();
                buffer.replace(0..length, &deleted);
                buffer.select(caret, caret);
            },
            cx,
        );
    }
    fn copy_lines(&mut self, down: bool, cx: &mut Context<Self>) {
        let Some((text, selection)) = self.documents.borrow().get(&self.key).map(|document| {
            (
                document.buffer.text().to_owned(),
                self.view_selection(),
            )
        }) else {
            return;
        };
        let Some((copied, selected)) = copy_line_block(&text, selection, down) else {
            return;
        };
        if copied == text {
            return;
        }
        self.edit(
            move |buffer| {
                let length = buffer.text().len();
                buffer.replace(0..length, &copied);
                buffer.select(selected.start, selected.end);
            },
            cx,
        );
    }
    fn move_lines(&mut self, down: bool, cx: &mut Context<Self>) {
        let Some((text, selection)) = self.documents.borrow().get(&self.key).map(|document| {
            (
                document.buffer.text().to_owned(),
                self.view_selection(),
            )
        }) else {
            return;
        };
        let Some((moved, selected)) = move_line_block(&text, selection, down, &self.key.rel) else {
            return;
        };
        if moved == text {
            return;
        }
        self.edit(
            move |buffer| {
                let length = buffer.text().len();
                buffer.replace(0..length, &moved);
                buffer.select(selected.start, selected.end);
            },
            cx,
        );
    }
    fn sync_lines(&mut self) {
        let (own_revision, fingerprint) = {
            let documents = self.documents.borrow();
            let Some(document) = documents.get(&self.key) else {
                return;
            };
            (
                document.buffer.revision(),
                workspace_fingerprint(&documents, &self.key),
            )
        };
        let own_changed = self.revision != Some(own_revision);
        let workspace_changed = self.workspace_revision != fingerprint;
        if !own_changed && !workspace_changed {
            return;
        }
        if !own_changed {
            let diagnostics = {
                let documents = self.documents.borrow();
                let Some(document) = documents.get(&self.key) else {
                    return;
                };
                let text = document.buffer.text();
                let mut diagnostics = crate::diagnostics::language_diagnostics(&self.key.rel, text);
                let files = documents
                    .tabs(&self.key.workspace)
                    .iter()
                    .filter_map(|tab| {
                        documents
                            .get(&tab.key)
                            .map(|document| (tab.key.clone(), document.buffer.text().to_owned()))
                    })
                    .collect::<Vec<_>>();
                diagnostics.extend(crate::auto_import::diagnostics(&self.key, text, &files));
                if self.validation_revision == Some(own_revision) {
                    diagnostics.extend(self.validation_diagnostics.iter().cloned());
                }
                diagnostics
            };
            self.diagnostics = diagnostics;
            self.workspace_revision = fingerprint;
            return;
        }
        let (
            starts,
            folds,
            bracket_colors,
            syntax_spans,
            syntax_lines,
            bracket_lines,
            aria_text,
            revision,
            diagnostics,
            color_literals,
        ) = {
            let documents = self.documents.borrow();
            let Some(document) = documents.get(&self.key) else {
                return;
            };
            let buffer = &document.buffer;
            let text = buffer.text();
            let mut starts = vec![0];
            starts.extend(
                text.bytes()
                    .enumerate()
                    .filter_map(|(i, b)| (b == b'\n').then_some(i + 1)),
            );
            let mut diagnostics = crate::diagnostics::language_diagnostics(&self.key.rel, text);
            let files = documents
                .tabs(&self.key.workspace)
                .iter()
                .filter_map(|tab| {
                    documents
                        .get(&tab.key)
                        .map(|document| (tab.key.clone(), document.buffer.text().to_owned()))
                })
                .collect::<Vec<_>>();
            diagnostics.extend(crate::auto_import::diagnostics(&self.key, text, &files));
            if self.validation_revision == Some(buffer.revision()) {
                diagnostics.extend(self.validation_diagnostics.iter().cloned());
            } else {
                self.validation_diagnostics.clear();
                self.validation_revision = None;
            }
            // Bounded: skip highlighting pathological documents rather than
            // stalling an edit behind a full-file tokenizer pass.
            let syntax_spans = match self.syntax_language {
                Some(language) if text.len() <= HIGHLIGHT_LIMIT => {
                    crate::syntax::highlight(language, text)
                }
                _ => Vec::new(),
            };
            let mut syntax_lines = (0..starts.len())
                .map(|_| std::sync::Arc::new(Vec::new()))
                .collect::<Vec<_>>();
            for span in &syntax_spans {
                let first = starts
                    .partition_point(|start| *start <= span.start)
                    .saturating_sub(1);
                let last = starts
                    .partition_point(|start| *start < span.end.max(span.start + 1))
                    .saturating_sub(1)
                    .min(starts.len().saturating_sub(1));
                if let Some(range) = syntax_lines.get_mut(first..=last) {
                    for bucket in range {
                        std::sync::Arc::make_mut(bucket).push(*span);
                    }
                }
            }
            let bracket_colors = crate::brackets::colorized(text);
            let mut bracket_lines = (0..starts.len())
                .map(|_| std::sync::Arc::new(Vec::new()))
                .collect::<Vec<_>>();
            for color in &bracket_colors {
                let line = starts
                    .partition_point(|start| *start <= color.0.start)
                    .saturating_sub(1);
                if let Some(bucket) = bracket_lines.get_mut(line) {
                    std::sync::Arc::make_mut(bucket).push(color.clone());
                }
            }
            // Colour literals are cached under the same revision key as syntax
            // spans, so painting a line never scans the document. The detector
            // gates unsupported extensions and masks comments, strings and
            // `url(...)` itself.
            let color_literals =
                detect_color_literals(text, self.key.rel.rsplit('.').next().unwrap_or(""));
            (
                starts,
                fold_ranges_for_language(&self.key.rel, text),
                bracket_colors,
                std::sync::Arc::new(syntax_spans),
                std::sync::Arc::new(syntax_lines),
                std::sync::Arc::new(bracket_lines),
                SharedString::from(text.to_owned()),
                buffer.revision(),
                diagnostics,
                color_literals,
            )
        };
        let reset = self.revision.is_none();
        self.starts = starts;
        self.folds = folds;
        self.bracket_colors = bracket_colors;
        self.bracket_lines = bracket_lines;
        self.syntax_spans = syntax_spans;
        self.syntax_lines = syntax_lines;
        self.aria_text = aria_text;
        self.diagnostics = diagnostics;
        self.color_literals = color_literals;
        self.folded
            .retain(|start| self.folds.iter().any(|range| range.start == *start));
        self.rebuild_visible_lines(reset);
        self.revision = Some(revision);
        self.workspace_revision = fingerprint;
    }

    fn rebuild_visible_lines(&mut self, reset: bool) {
        let visible = visible_lines_after_folds(self.starts.len(), &self.folds, &self.folded);
        let old_len = self.visible_lines.len();
        if reset {
            self.list
                .reset_with_uniform_height(visible.len(), px(LINE_HEIGHT));
        } else if visible != self.visible_lines {
            let common = self
                .visible_lines
                .iter()
                .zip(&visible)
                .take_while(|(left, right)| left == right)
                .count();
            self.list
                .splice(common..old_len, visible.len().saturating_sub(common));
            self.list = self.list.clone().with_uniform_item_height(px(LINE_HEIGHT));
        }
        self.visible_lines = visible;
        self.painted.borrow_mut().clear();
    }

    fn toggle_fold(&mut self, line: usize, cx: &mut Context<Self>) {
        let Some(start) = fold_region_starts_at_line(&self.folds, line)
            .first()
            .copied()
        else {
            return;
        };
        if !self.folded.remove(&start) {
            self.folded.insert(start);
        }
        self.rebuild_visible_lines(false);
        cx.notify();
    }

    fn unfold_line(&mut self, line: usize) -> bool {
        let mut changed = false;
        for range in &self.folds {
            if range.start <= line && line <= range.end && self.folded.remove(&range.start) {
                changed = true;
            }
        }
        if changed {
            self.rebuild_visible_lines(false);
        }
        changed
    }

    fn selected_lines(&self) -> Vec<usize> {
        self.selection_ranges()
            .into_iter()
            .map(|range| {
                self.starts
                    .partition_point(|start| *start <= range.start)
                    .saturating_sub(1)
            })
            .collect()
    }

    fn apply_fold_states(&mut self, states: BTreeMap<usize, bool>, cx: &mut Context<Self>) {
        if states.is_empty() {
            return;
        }
        let mut changed = false;
        for (start, collapsed) in states {
            changed |= if collapsed {
                self.folded.insert(start)
            } else {
                self.folded.remove(&start)
            };
        }
        if changed {
            self.rebuild_visible_lines(false);
            cx.notify();
        }
    }

    /// Monaco's `editor.fold`: with no arguments, fold the innermost
    /// uncollapsed region at each selection start, or its first uncollapsed
    /// parent. Recursive folding targets the innermost region and all of its
    /// descendants.
    fn fold_at_selection(&mut self, recursive: bool, cx: &mut Context<Self>) {
        let lines = self.selected_lines();
        let mut states = BTreeMap::new();
        for line in lines {
            let regions = fold_region_starts_at_line(&self.folds, line);
            let target = if recursive {
                regions.first().copied()
            } else {
                regions
                    .into_iter()
                    .find(|start| !self.folded.contains(start))
            };
            let Some(start) = target else {
                continue;
            };
            states.entry(start).or_insert(true);
            if recursive {
                for child in fold_regions_inside(&self.folds, start) {
                    states.entry(child).or_insert(true);
                }
            }
        }
        self.apply_fold_states(states, cx);
    }

    /// Monaco's `editor.unfold` behavior: unfold the innermost collapsed
    /// region at each selection start, or its first collapsed parent.
    fn unfold_at_selection(&mut self, recursive: bool, cx: &mut Context<Self>) {
        let lines = self.selected_lines();
        let mut states = BTreeMap::new();
        for line in lines {
            let Some(start) = fold_region_starts_at_line(&self.folds, line)
                .into_iter()
                .find(|start| self.folded.contains(start))
            else {
                continue;
            };
            states.insert(start, false);
            if recursive {
                for child in fold_regions_inside(&self.folds, start) {
                    if self.folded.contains(&child) {
                        states.insert(child, false);
                    }
                }
            }
        }
        self.apply_fold_states(states, cx);
    }

    /// Monaco's `editor.toggleFold`: toggle the innermost region at each
    /// selection start. Recursive toggling applies the same target state to
    /// every descendant.
    fn toggle_fold_at_selection(&mut self, recursive: bool, cx: &mut Context<Self>) {
        let lines = self.selected_lines();
        let mut states = BTreeMap::new();
        for line in lines {
            let Some(start) = fold_region_starts_at_line(&self.folds, line)
                .first()
                .copied()
            else {
                continue;
            };
            let collapse = !self.folded.contains(&start);
            states.entry(start).or_insert(collapse);
            if recursive {
                for child in fold_regions_inside(&self.folds, start) {
                    states.entry(child).or_insert(collapse);
                }
            }
        }
        self.apply_fold_states(states, cx);
    }

    fn fold_all(&mut self, cx: &mut Context<Self>) {
        let states = self
            .folds
            .iter()
            .map(|range| (range.start, true))
            .collect();
        self.apply_fold_states(states, cx);
    }

    fn unfold_all(&mut self, cx: &mut Context<Self>) {
        if self.folded.is_empty() {
            return;
        }
        self.folded.clear();
        self.rebuild_visible_lines(false);
        cx.notify();
    }

    /// Monaco's `editor.foldAllBlockComments`: fold every multi-line block
    /// comment range emitted for the current language.
    fn fold_all_block_comments(&mut self, cx: &mut Context<Self>) {
        let Some(text) = self.read(|buffer| buffer.text().to_owned()) else {
            return;
        };
        let states = block_comment_fold_ranges_for(&self.key.rel, &text)
            .into_iter()
            .map(|range| (range.start, true))
            .collect();
        self.apply_fold_states(states, cx);
    }

    /// Monaco's Fold/Unfold All Regions actions for `#region` markers.
    fn set_all_regions(&mut self, collapse: bool, cx: &mut Context<Self>) {
        let Some(text) = self.read(|buffer| buffer.text().to_owned()) else {
            return;
        };
        let states = region_fold_ranges(&text)
            .into_iter()
            .map(|range| (range.start, collapse))
            .collect();
        self.apply_fold_states(states, cx);
    }

    /// Monaco's Fold/Unfold All Except Selected: leave the innermost region at
    /// each selection start (and its ancestors/descendants) untouched.
    fn set_all_except_selection(&mut self, collapse: bool, cx: &mut Context<Self>) {
        let blocked = self
            .selected_lines()
            .into_iter()
            .filter_map(|line| {
                fold_region_starts_at_line(&self.folds, line)
                    .first()
                    .copied()
            })
            .collect::<Vec<_>>();
        let states = fold_regions_except(&self.folds, &blocked)
            .into_iter()
            .map(|start| (start, collapse))
            .collect();
        self.apply_fold_states(states, cx);
    }

    fn selection_ranges(&self) -> Vec<Range<usize>> {
        let primary = self.read(|buffer| buffer.selection()).unwrap_or_default();
        let mut ranges = self.extra_cursors.clone();
        ranges.push(primary);
        ranges.sort_by_key(|range| range.start);
        ranges.dedup();
        ranges
    }

    fn clear_multi_cursor(&mut self) {
        self.extra_cursors.clear();
    }

    /// Monaco's `editor.action.insertCursorAbove/Below`: duplicate every
    /// selection one logical line up or down at the same grapheme column.
    fn add_cursor_line(&mut self, up: bool, cx: &mut Context<Self>) {
        let Some(text) = self.read(|buffer| buffer.text().to_owned()) else {
            return;
        };
        let ranges = self.selection_ranges();
        if ranges.is_empty() {
            return;
        }
        let mut additions = Vec::new();
        for range in &ranges {
            let (Some(start), Some(end)) = (
                translate_line_offset(&text, range.start, up),
                translate_line_offset(&text, range.end, up),
            ) else {
                continue;
            };
            let target = start..end.max(start);
            if target != *range
                && !ranges.contains(&target)
                && !additions.contains(&target)
            {
                additions.push(target);
            }
        }
        if additions.is_empty() {
            return;
        }
        self.extra_cursors.extend(additions);
        self.extra_cursors.sort_by_key(|range| range.start);
        self.extra_cursors.dedup();
        self.reveal_caret = true;
        cx.notify();
    }

    /// Monaco's `editor.action.insertCursorAtEndOfEachLineSelected`
    /// (`Shift+Alt+I`): replace non-empty selections with cursors at the end
    /// of every covered line.
    fn add_cursors_to_line_ends(&mut self, cx: &mut Context<Self>) {
        let Some(text_len) = self.read(|buffer| buffer.text().len()) else {
            return;
        };
        let targets = line_end_cursor_targets(&self.starts, text_len, &self.selection_ranges());
        let Some(primary) = targets.first().copied() else {
            return;
        };
        self.edit(|buffer| buffer.select(primary, primary), cx);
        self.extra_cursors = targets[1..]
            .iter()
            .map(|target| *target..*target)
            .collect();
        self.reveal_caret = true;
        cx.notify();
    }

    /// Monaco's Add Cursors to Bottom/Top actions. They have no default key
    /// binding and are exposed through the command palette.
    fn add_cursors_to_edge(&mut self, bottom: bool, cx: &mut Context<Self>) {
        let Some((text, primary)) = self.read(|buffer| {
            (buffer.text().to_owned(), buffer.selection())
        }) else {
            return;
        };
        let targets = line_edge_cursor_targets(&text, &self.starts, primary, bottom);
        let Some(first) = targets.first() else {
            return;
        };
        let first = first.clone();
        self.edit(
            |buffer| buffer.select(first.start, first.end),
            cx,
        );
        self.extra_cursors = targets[1..].to_vec();
        self.reveal_caret = true;
        cx.notify();
    }

    /// Monaco's `editor.action.selectHighlights` (`Cmd+Shift+L`). A collapsed
    /// caret uses the word under it with case-sensitive whole-word matching; a
    /// non-empty selection follows the Find widget's case/whole-word options.
    fn select_all_occurrences(&mut self, cx: &mut Context<Self>) {
        let mut primary = self.read(|buffer| buffer.selection()).unwrap_or_default();
        let collapsed_word = primary.is_empty();
        if collapsed_word {
            let Some((start, end)) = self
                .read(|buffer| {
                    let caret = buffer.caret();
                    buffer
                        .text()
                        .unicode_word_indices()
                        .find(|(start, word)| *start <= caret && caret <= start + word.len())
                        .map(|(start, word)| (start, start + word.len()))
                })
                .flatten()
            else {
                return;
            };
            primary = start..end;
        }
        if primary.is_empty() {
            return;
        }
        let Some((text, needle)) = self.read(|buffer| {
            (
                buffer.text().to_owned(),
                buffer.text()[primary.clone()].to_owned(),
            )
        }) else {
            return;
        };
        let (match_case, whole_word) = if collapsed_word {
            (true, true)
        } else {
            (
                self.find_options.match_case,
                self.find_options.whole_word,
            )
        };
        let matches = find_occurrences(&text, &needle, match_case, whole_word);
        if matches.is_empty() {
            return;
        }
        let primary_match = matches
            .iter()
            .find(|range| range.start < primary.end && primary.start < range.end)
            .cloned()
            .unwrap_or_else(|| matches[0].clone());
        let mut extras = matches
            .iter()
            .filter(|range| **range != primary_match)
            .cloned()
            .collect::<Vec<_>>();
        extras.sort_by_key(|range| range.start);
        self.restore_view_selection();
        self.documents.borrow_mut().edit(&self.key, |buffer| {
            buffer.select(primary_match.start, primary_match.end);
        });
        self.store_view_selection();
        self.extra_cursors = extras;
        self.reveal_caret = true;
        cx.notify();
    }

    /// Monaco's `expandLineSelection` (`Cmd+L`): grow each selection to
    /// whole logical lines, adding one line per invocation and ending at the
    /// document end on the last line.
    fn expand_line_selection(&mut self, cx: &mut Context<Self>) {
        let Some((text, primary)) = self.read(|buffer| {
            (buffer.text().to_owned(), buffer.selection())
        }) else {
            return;
        };
        let primary = expand_line_range(&text, primary);
        let mut extras = self
            .extra_cursors
            .iter()
            .cloned()
            .map(|range| expand_line_range(&text, range))
            .filter(|range| range != &primary)
            .collect::<Vec<_>>();
        extras.sort_by_key(|range| range.start);
        extras.dedup();
        self.edit(|buffer| buffer.select(primary.start, primary.end), cx);
        self.extra_cursors = extras;
        self.reveal_caret = true;
        cx.notify();
    }

    fn add_next_occurrence(&mut self, cx: &mut Context<Self>) {
        let primary = self.read(|buffer| buffer.selection()).unwrap_or_default();
        if primary.is_empty() {
            let Some((start, end)) = self
                .read(|buffer| {
                    let caret = buffer.caret();
                    buffer
                        .text()
                        .unicode_word_indices()
                        .find(|(start, word)| *start <= caret && caret <= start + word.len())
                        .map(|(start, word)| (start, start + word.len()))
                })
                .flatten()
            else {
                return;
            };
            self.documents
                .borrow_mut()
                .edit(&self.key, |buffer| buffer.select(start, end));
            self.store_view_selection();
            cx.notify();
            return;
        }
        let Some((text, needle)) = self.read(|buffer| {
            (
                buffer.text().to_owned(),
                buffer.text()[buffer.selection()].to_owned(),
            )
        }) else {
            return;
        };
        if needle.is_empty() {
            return;
        }
        let ranges = self.selection_ranges();
        if let Some(range) = next_occurrence_after(&text, &ranges, &needle)
            && !ranges.contains(&range)
        {
            self.extra_cursors.push(range);
            self.extra_cursors.sort_by_key(|range| range.start);
            cx.notify();
        }
    }

    fn add_previous_occurrence(&mut self, cx: &mut Context<Self>) {
        let primary = self.read(|buffer| buffer.selection()).unwrap_or_default();
        if primary.is_empty() {
            let Some((start, end)) = self
                .read(|buffer| {
                    let caret = buffer.caret();
                    buffer
                        .text()
                        .unicode_word_indices()
                        .find(|(start, word)| *start <= caret && caret <= start + word.len())
                        .map(|(start, word)| (start, start + word.len()))
                })
                .flatten()
            else {
                return;
            };
            self.documents
                .borrow_mut()
                .edit(&self.key, |buffer| buffer.select(start, end));
            self.store_view_selection();
            cx.notify();
            return;
        }
        let Some((text, needle)) = self.read(|buffer| {
            (
                buffer.text().to_owned(),
                buffer.text()[primary.clone()].to_owned(),
            )
        }) else {
            return;
        };
        if needle.is_empty() {
            return;
        }
        let ranges = self.selection_ranges();
        let Some(range) = previous_occurrence(&text, &ranges, &needle) else {
            return;
        };
        if !ranges.contains(&range) {
            self.extra_cursors.push(range);
            self.extra_cursors.sort_by_key(|range| range.start);
            cx.notify();
        }
    }

    fn move_selection_to_next_find_match(&mut self, cx: &mut Context<Self>) {
        let primary = self.read(|buffer| buffer.selection()).unwrap_or_default();
        if primary.is_empty() {
            let Some((start, end)) = self
                .read(|buffer| {
                    let caret = buffer.caret();
                    buffer
                        .text()
                        .unicode_word_indices()
                        .find(|(start, word)| *start <= caret && caret <= start + word.len())
                        .map(|(start, word)| (start, start + word.len()))
                })
                .flatten()
            else {
                return;
            };
            self.documents
                .borrow_mut()
                .edit(&self.key, |buffer| buffer.select(start, end));
            self.store_view_selection();
            cx.notify();
            return;
        }
        let Some((text, needle)) = self.read(|buffer| {
            (
                buffer.text().to_owned(),
                buffer.text()[primary.clone()].to_owned(),
            )
        }) else {
            return;
        };
        let ranges = self.selection_ranges();
        let Some(moving) = ranges.iter().max_by_key(|range| range.start).cloned() else {
            return;
        };
        let Some(next) = next_occurrence_after(&text, &ranges, &needle) else {
            return;
        };
        let mut remaining = ranges
            .iter()
            .filter(|range| **range != moving)
            .cloned()
            .collect::<Vec<_>>();
        remaining.push(next.clone());
        remaining.sort_by_key(|range| range.start);
        if moving == primary {
            self.edit(
                |buffer| buffer.select(next.start, next.end),
                cx,
            );
            self.extra_cursors = remaining
                .into_iter()
                .filter(|range| *range != next)
                .collect();
        } else {
            self.extra_cursors = remaining
                .into_iter()
                .filter(|range| *range != primary)
                .collect();
            cx.notify();
        }
    }

    fn move_selection_to_previous_find_match(&mut self, cx: &mut Context<Self>) {
        let primary = self.read(|buffer| buffer.selection()).unwrap_or_default();
        if primary.is_empty() {
            let Some((start, end)) = self
                .read(|buffer| {
                    let caret = buffer.caret();
                    buffer
                        .text()
                        .unicode_word_indices()
                        .find(|(start, word)| *start <= caret && caret <= start + word.len())
                        .map(|(start, word)| (start, start + word.len()))
                })
                .flatten()
            else {
                return;
            };
            self.documents
                .borrow_mut()
                .edit(&self.key, |buffer| buffer.select(start, end));
            self.store_view_selection();
            cx.notify();
            return;
        }
        let Some((text, needle)) = self.read(|buffer| {
            (
                buffer.text().to_owned(),
                buffer.text()[primary.clone()].to_owned(),
            )
        }) else {
            return;
        };
        let ranges = self.selection_ranges();
        let Some(moving) = ranges.iter().min_by_key(|range| range.start).cloned() else {
            return;
        };
        let Some(previous) = previous_occurrence(&text, &ranges, &needle) else {
            return;
        };
        let mut remaining = ranges
            .iter()
            .filter(|range| **range != moving)
            .cloned()
            .collect::<Vec<_>>();
        remaining.push(previous.clone());
        remaining.sort_by_key(|range| range.start);
        if moving == primary {
            self.edit(
                |buffer| buffer.select(previous.start, previous.end),
                cx,
            );
            self.extra_cursors = remaining
                .into_iter()
                .filter(|range| *range != previous)
                .collect();
        } else {
            self.extra_cursors = remaining
                .into_iter()
                .filter(|range| *range != primary)
                .collect();
            cx.notify();
        }
    }

    fn multi_replace(&mut self, text: &str, cx: &mut Context<Self>) {
        let primary = self.read(|buffer| buffer.selection()).unwrap_or_default();
        let ranges = self.selection_ranges();
        if ranges.len() < 2 {
            return;
        }
        let primary_index = ranges
            .iter()
            .position(|range| *range == primary)
            .unwrap_or(0);
        let mut positions = Vec::new();
        self.restore_view_selection();
        self.documents.borrow_mut().edit(&self.key, |buffer| {
            positions = buffer.replace_many(&ranges, text, primary_index);
        });
        self.store_view_selection();
        self.extra_cursors = positions
            .iter()
            .enumerate()
            .filter(|(index, _)| *index != primary_index)
            .map(|(_, position)| *position..*position)
            .collect();
        self.extra_cursors.sort_by_key(|range| range.start);
        cx.notify();
    }

    fn multi_erase(&mut self, forward: bool, cx: &mut Context<Self>) {
        let Some(text) = self.read(|buffer| buffer.text().to_owned()) else {
            return;
        };
        let primary = self.read(|buffer| buffer.selection()).unwrap_or_default();
        let mut ranges = Vec::new();
        for range in self.selection_ranges() {
            if !range.is_empty() {
                ranges.push(range);
                continue;
            }
            let offset = range.start;
            if forward {
                let end = text
                    .get(offset..)
                    .and_then(|tail| tail.graphemes(true).next())
                    .map(|grapheme| offset + grapheme.len())
                    .unwrap_or(offset);
                if end > offset {
                    ranges.push(offset..end);
                }
            } else {
                let start = text
                    .get(..offset)
                    .and_then(|head| head.graphemes(true).next_back())
                    .map(|grapheme| offset - grapheme.len())
                    .unwrap_or(offset);
                if start < offset {
                    ranges.push(start..offset);
                }
            }
        }
        if ranges.is_empty() {
            return;
        }
        ranges.sort_by_key(|range| range.start);
        let mut unique = Vec::new();
        let mut last_end = 0;
        for range in ranges {
            if range.start >= last_end {
                last_end = range.end;
                unique.push(range);
            }
        }
        let primary_index = unique
            .iter()
            .position(|range| *range == primary || range.contains(&primary.start))
            .unwrap_or(0);
        let mut positions = Vec::new();
        self.restore_view_selection();
        self.documents.borrow_mut().edit(&self.key, |buffer| {
            positions = buffer.replace_many(&unique, "", primary_index);
        });
        self.store_view_selection();
        self.extra_cursors = positions
            .iter()
            .enumerate()
            .filter(|(index, _)| *index != primary_index)
            .map(|(_, position)| *position..*position)
            .collect();
        self.extra_cursors.sort_by_key(|range| range.start);
        cx.notify();
    }
    /// Resolves a click on `line_index` to the nearest source index on that
    /// line, in the first visual row's x-space. A click past the last glyph
    /// clamps to the row's end instead of spilling into another line.
    #[cfg(test)]
    fn click_line(&self, line_index: usize, x_local: Pixels) -> usize {
        let painted = self.painted.borrow();
        let Some(line) = painted.get(&line_index) else {
            return self.starts.get(line_index).copied().unwrap_or(0);
        };
        let Some(row) = line.rows.first() else {
            return line.start;
        };
        let display = row.layout.unwrapped_layout.closest_index_for_x(x_local.max(px(0.)));
        Self::line_source_index(line, row.start + display)
    }
    /// Resolves a window-space point against the row that owns `line_index`,
    /// using only that row's own painted origin. The row identity comes from
    /// the caller, so no vertical offset can select a different line.
    fn click_line_at(&self, line_index: usize, position: Point<Pixels>) -> usize {
        let painted = self.painted.borrow();
        let Some(line) = painted.get(&line_index) else {
            return self.starts.get(line_index).copied().unwrap_or(0);
        };
        let display = line.display_at(
            (position.x - line.origin.x).max(px(0.)),
            position.y - line.origin.y,
        );
        Self::line_source_index(line, display)
    }
    /// Classifies a left click on a row. Anything left of the row's text origin
    /// is the gutter and never resolves to a text column; the row identity
    /// still comes from the caller.
    fn row_click(&self, line_index: usize, position: Point<Pixels>) -> RowClick {
        let painted = self.painted.borrow();
        let gutter = match painted.get(&line_index) {
            Some(line) => position.x < line.origin.x,
            None => return RowClick::Text(self.starts.get(line_index).copied().unwrap_or(0)),
        };
        drop(painted);
        if gutter {
            RowClick::Gutter
        } else {
            RowClick::Text(self.click_line_at(line_index, position))
        }
    }
    /// Logical line bounds, excluding the trailing newline.
    fn line_bounds(&self, line_index: usize) -> (usize, usize) {
        let start = self.starts.get(line_index).copied().unwrap_or(0);
        let end = match self.starts.get(line_index + 1) {
            Some(next) => next.saturating_sub(1),
            None => self.read(|buffer| buffer.text().len()).unwrap_or(start),
        };
        (start, end.max(start))
    }
    fn line_of_offset(&self, offset: usize) -> usize {
        self.starts
            .partition_point(|start| *start <= offset)
            .saturating_sub(1)
    }
    #[cfg(test)]
    fn set_test_origin(&mut self, origin: Point<Pixels>) {
        self.test_origin = origin;
    }
    fn line_source_index(line: &PaintedLine, display: usize) -> usize {
        line.source_index(display.min(line.layout.len()))
            .min(line.end)
    }
    /// Visual rows for `line`, reusing the cached shapes while the buffer
    /// revision, wrap width, font size and this line's styled runs are
    /// unchanged. Returning `Arc` keeps a repaint allocation-free.
    #[allow(clippy::too_many_arguments)]
    fn visual_rows(
        &self,
        line: usize,
        text: &SharedString,
        runs: &[TextRun],
        fallback: &TextRun,
        key: RowCacheKey,
        wrap_width: Pixels,
        text_system: &WindowTextSystem,
        font_size: Pixels,
    ) -> Arc<CachedLineRows> {
        let runs_key = shaped_line_key(text, runs);
        let cached = self.row_cache.borrow_mut().get(key, line, runs_key);
        if let Some(rows) = cached {
            return rows;
        }
        let (wrap_width, hanging) =
            wrap_metrics(text, wrap_width, font_size, text_system, fallback);
        let rows = Arc::new(shape_visual_rows(
            text, runs, fallback, wrap_width, hanging, text_system, font_size,
        ));
        #[cfg(test)]
        self.row_shapes
            .set(self.row_shapes.get() + rows.rows.len());
        self.row_cache
            .borrow_mut()
            .insert(key, line, runs_key, rows)
    }
    /// Resolves a window-space point against the painted rows. `x` is clamped
    /// at the row's text origin, while `gutter` records whether the point was
    /// left of it, i.e. over the line-number lane rather than the code.
    fn line_hit(&self, position: Point<Pixels>) -> Option<LineHit> {
        self.line_hit_within_bands(position, true)
    }
    /// The same hit test, optionally restricted to the painted line bands.
    /// A point past the last painted line otherwise clamps to the nearest
    /// line, which is right for clicks in the padding below the document but
    /// wrong for arrow navigation: there it must mean "that row is not
    /// painted yet", not "the caret is still on the last visible line".
    fn line_hit_within_bands(&self, position: Point<Pixels>, clamp: bool) -> Option<LineHit> {
        let painted = self.painted.borrow();
        // Paint bounds and mouse positions are both window-space in GPUI, but
        // anchor both to the editor's own origin before comparing so a pane
        // offset is never mistaken for a text row.
        let origin = self
            .bounds
            .map(|bounds| bounds.origin)
            .unwrap_or_else(|| point(px(0.), px(0.)));
        let position = point(position.x - origin.x, position.y - origin.y);
        let line_top = |line: &PaintedLine| line.origin.y - origin.y;
        let height = |line: &PaintedLine| px(LINE_HEIGHT) * line.rows.len().max(1) as f32;
        let distance = |line: &PaintedLine| {
            let top = line_top(line);
            let bottom = top + height(line);
            if position.y < top {
                top - position.y
            } else if position.y >= bottom {
                position.y - bottom
            } else {
                px(0.)
            }
        };
        // A wrapped line's band can be taller than the list's uniform row
        // stride, so prefer the line whose band actually contains the click.
        let (line_index, line) = painted
            .iter()
            .filter(|(_, line)| {
                let top = line_top(line);
                position.y >= top && position.y < top + height(line)
            })
            .max_by(|(_, left), (_, right)| {
                left.origin
                    .y
                    .partial_cmp(&right.origin.y)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .or_else(|| {
                clamp.then(|| {
                    painted.iter().min_by(|(_, left), (_, right)| {
                        distance(left)
                            .partial_cmp(&distance(right))
                            .unwrap_or(std::cmp::Ordering::Equal)
                    })
                })?
            })?;
        let text_x = line.origin.x - origin.x;
        let line_height = height(line);
        Some(LineHit {
            line: *line_index,
            x: (position.x - text_x).max(px(0.)),
            y: (position.y - line_top(line))
                .max(px(0.))
                .min((line_height - px(1.)).max(px(0.))),
            gutter: position.x < text_x,
        })
    }
    fn index_at(&self, position: Point<Pixels>) -> usize {
        let Some(hit) = self.line_hit(position) else {
            return 0;
        };
        let painted = self.painted.borrow();
        let Some(line) = painted.get(&hit.line) else {
            return 0;
        };
        let display = line.display_at(hit.x, hit.y);
        Self::line_source_index(line, display)
    }
    /// Resolves a window point only when it lies inside a painted line band.
    /// Arrow navigation uses this instead of `index_at` so a target row just
    /// below the viewport is not silently clamped back onto the caret's line.
    fn index_at_painted(&self, position: Point<Pixels>) -> Option<usize> {
        let hit = self.line_hit_within_bands(position, false)?;
        let painted = self.painted.borrow();
        let line = painted.get(&hit.line)?;
        Some(Self::line_source_index(line, line.display_at(hit.x, hit.y)))
    }
    /// Shared left-click behavior: caret placement plus the focus/menu state
    /// resets that used to live only on the editor root. Row handlers and the
    /// root handler both go through this so a click inside a textured row
    /// behaves exactly like a click on the editor background.
    fn begin_left_click(
        &mut self,
        index: usize,
        click_count: usize,
        shift: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.restore_view_selection();
        self.context_menu = None;
        window.focus(&self.focus, cx);
        self.hover_popup = None;
        self.close_completion(cx);
        self.close_symbols(cx);
        self.close_workspace_symbols(cx);
        self.close_code_actions(cx);
        self.clear_multi_cursor();
        self.selecting = true;
        self.drag_anchor_line = Some(self.line_of_offset(index));
        self.edit(
            |b| {
                if click_count >= 3 {
                    b.move_to(index, false);
                    b.line_edge(false, false, false);
                    b.line_edge(true, false, true);
                } else if click_count == 2 {
                    // Monaco expands the run under the pointer: a word, a
                    // whitespace run, or a punctuation run. Jumping to the
                    // previous word start made a double-click beside a word
                    // highlight that word instead of the run under the cursor.
                    let range = double_click_range(b.text(), index);
                    b.select(range.start, range.end);
                } else {
                    b.move_to(index, shift);
                }
            },
            cx,
        );
    }
    /// VS Code's gutter press: the logical line becomes the selection, so the
    /// caret never sits at a gutter column.
    fn begin_gutter_click(
        &mut self,
        line_index: usize,
        shift: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.restore_view_selection();
        self.context_menu = None;
        window.focus(&self.focus, cx);
        self.hover_popup = None;
        self.close_completion(cx);
        self.close_symbols(cx);
        self.close_workspace_symbols(cx);
        self.close_code_actions(cx);
        self.clear_multi_cursor();
        self.selecting = true;
        self.drag_anchor_line = Some(line_index);
        let anchor_line = if shift {
            let anchor = self
                .read(|buffer| {
                    let selection = buffer.selection();
                    if buffer.reversed() {
                        selection.end
                    } else {
                        selection.start
                    }
                })
                .unwrap_or(0);
            self.line_of_offset(anchor)
        } else {
            line_index
        };
        let (start, _) = self.line_bounds(anchor_line.min(line_index));
        let (_, end) = self.line_bounds(anchor_line.max(line_index));
        self.edit(|buffer| buffer.select(start, end), cx);
    }
    /// Extends an active drag. Points left of a row's text origin select whole
    /// lines from the drag's anchor line, so a selection dragged out of the
    /// code never collapses to column zero in the gutter.
    fn extend_drag(&mut self, position: Point<Pixels>, cx: &mut Context<Self>) {
        self.restore_view_selection();
        if let Some(hit) = self.line_hit(position)
            && hit.gutter
        {
            let anchor_line = self.drag_anchor_line.unwrap_or(hit.line);
            let (start, _) = self.line_bounds(anchor_line.min(hit.line));
            let (_, end) = self.line_bounds(anchor_line.max(hit.line));
            self.edit(|buffer| buffer.select(start, end), cx);
            return;
        }
        let index = self.index_at(position);
        self.edit(|buffer| buffer.move_to(index, true), cx);
    }
    /// Tracks whether the pointer is over a gutter row. The render pass turns
    /// this into the arrow cursor; leaving the editor restores the I-beam.
    fn update_pointer(&mut self, position: Point<Pixels>, cx: &mut Context<Self>) {
        let gutter = self
            .line_hit(position)
            .map(|hit| hit.gutter)
            .unwrap_or(false);
        if gutter != self.gutter_hover {
            self.gutter_hover = gutter;
            cx.notify();
        }
    }
    /// Cursor style the root element paints: the gutter is not text.
    fn cursor_style(&self) -> CursorStyle {
        if self.gutter_hover {
            CursorStyle::Arrow
        } else {
            CursorStyle::IBeam
        }
    }
    fn begin_right_click(
        &mut self,
        index: usize,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.restore_view_selection();
        let inside_selection = self
            .read(|buffer| {
                let selection = buffer.selection();
                !selection.is_empty()
                    && selection.start <= index
                    && index <= selection.end
            })
            .unwrap_or(false);
        if !inside_selection {
            self.edit(|b| b.move_to(index, false), cx);
        }
        self.context_menu = Some(
            self.bounds
                .map(|bounds| position - bounds.origin)
                .unwrap_or(position),
        );
        window.focus(&self.focus, cx);
        cx.notify();
    }
    /// The colour literal whose swatch contains `position`, if any. The list
    /// is recorded by the most recent paint, so a hit test never needs layout.
    fn color_swatch_at(&self, position: Point<Pixels>) -> Option<Range<usize>> {
        self.color_swatches
            .borrow()
            .iter()
            .find(|swatch| swatch.bounds.contains(&position))
            .map(|swatch| swatch.range.clone())
    }

    /// Mount the picker for one literal, anchored at its first glyph and
    /// clamped inside the editor's own bounds.
    fn open_color_picker(
        &mut self,
        range: Range<usize>,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(literal) = self
            .color_literals
            .iter()
            .find(|literal| literal.range == range)
            .cloned()
        else {
            return;
        };
        let Some(original) = self
            .read(|buffer| buffer.text().get(range.clone()).map(str::to_owned))
            .flatten()
        else {
            return;
        };
        let Some(revision) = self.read(|buffer| buffer.revision()) else {
            return;
        };
        let (selection, reversed, caret) = self
            .read(|buffer| (buffer.selection(), buffer.reversed(), buffer.caret()))
            .unwrap_or((0..0, false, 0));
        let (anchor_offset, caret_offset) = if reversed {
            (selection.end, caret)
        } else {
            (selection.start, caret)
        };
        let anchor = self
            .color_swatches
            .borrow()
            .iter()
            .find(|swatch| swatch.range == range)
            .map(|swatch| point(swatch.bounds.right(), swatch.bounds.top()))
            .unwrap_or(position);
        // A second swatch commits the previous session first.
        self.close_color_picker(cx);
        let picker = cx.new(|cx| ColorPicker::new(original.clone(), literal.value, cx));
        let picker_id = picker.entity_id();
        let picker_focus = picker.read(cx).focus_handle(cx);
        let subscription = cx.subscribe(
            &picker,
            |this, emitter, event: &ColorPickerEvent, cx| {
                this.on_color_picker_event(emitter.entity_id(), event, cx);
            },
        );
        picker.update(cx, |picker, cx| picker.focus(window, cx));
        self.color_picker = Some(ColorPickerSession {
            picker,
            picker_id,
            range,
            original,
            focus: picker_focus,
            anchor,
            anchor_offset,
            caret_offset,
            revision,
            _subscription: subscription,
        });
        self.color_restore_focus = false;
        cx.notify();
    }

    /// Write the picker's current text over the session range. The edit goes
    /// through [`TextBuffer::mark`], which keeps one composition snapshot for
    /// the whole session so unrelated changes still land as separate undos.
    fn apply_color_text(&mut self, text: &str, cx: &mut Context<Self>) {
        let Some(range) = self.color_picker.as_ref().map(|session| session.range.clone()) else {
            return;
        };
        if self
            .read(|buffer| range.end > buffer.text().len())
            .unwrap_or(true)
        {
            self.close_color_picker(cx);
            return;
        }
        let (anchor_offset, caret_offset) = {
            let session = self.color_picker.as_ref().expect("picker session");
            (
                shift_color_offset(session.anchor_offset, &range, text.len()),
                shift_color_offset(session.caret_offset, &range, text.len()),
            )
        };
        let start = range.start;
        let new_range = start..start + text.len();
        let new_text = text.to_owned();
        self.edit(
            move |buffer| {
                buffer.mark(range, &new_text, None);
                buffer.marked = None;
                buffer.select(anchor_offset, caret_offset);
            },
            cx,
        );
        let revision = self.read(|buffer| buffer.revision()).unwrap_or_default();
        if let Some(session) = self.color_picker.as_mut() {
            session.range = new_range;
            session.anchor_offset = anchor_offset;
            session.caret_offset = caret_offset;
            session.revision = revision;
        }
    }

    /// Put the literal's original text back without ending the session, so the
    /// caller can then close it as one transaction.
    fn restore_color_original(&mut self, cx: &mut Context<Self>) {
        let Some((range, original)) = self
            .color_picker
            .as_ref()
            .map(|session| (session.range.clone(), session.original.clone()))
        else {
            return;
        };
        if self
            .read(|buffer| range.end > buffer.text().len())
            .unwrap_or(true)
        {
            return;
        }
        let (anchor_offset, caret_offset) = {
            let session = self.color_picker.as_ref().expect("picker session");
            (
                shift_color_offset(session.anchor_offset, &range, original.len()),
                shift_color_offset(session.caret_offset, &range, original.len()),
            )
        };
        let start = range.start;
        let restored = original.clone();
        self.edit(
            move |buffer| {
                buffer.mark(range, &restored, None);
                buffer.marked = None;
                buffer.select(anchor_offset, caret_offset);
            },
            cx,
        );
        let revision = self.read(|buffer| buffer.revision()).unwrap_or_default();
        if let Some(session) = self.color_picker.as_mut() {
            session.range = start..start + original.len();
            session.anchor_offset = anchor_offset;
            session.caret_offset = caret_offset;
            session.revision = revision;
        }
    }

    /// Close the popup, committing the marked-text transaction as one undo
    /// step (the whole picker drag) instead of one per colour change.
    fn close_color_picker(&mut self, cx: &mut Context<Self>) {
        let Some(session) = self.color_picker.take() else {
            return;
        };
        self.color_closed_focus = Some(session.focus.clone());
        drop(session);
        self.documents
            .borrow_mut()
            .edit(&self.key, TextBuffer::unmark);
        self.color_restore_focus = true;
        cx.notify();
    }

    fn on_color_picker_event(
        &mut self,
        source: EntityId,
        event: &ColorPickerEvent,
        cx: &mut Context<Self>,
    ) {
        if self
            .color_picker
            .as_ref()
            .is_none_or(|session| session.picker_id != source)
        {
            return;
        }
        match event {
            ColorPickerEvent::ColorChanged { text } => {
                let confirmed = self
                    .color_picker
                    .as_ref()
                    .is_some_and(|session| session.picker.read(cx).is_confirmed());
                self.apply_color_text(text, cx);
                if confirmed {
                    self.close_color_picker(cx);
                }
            }
            ColorPickerEvent::ColorCancelled => {
                self.restore_color_original(cx);
                self.close_color_picker(cx);
            }
        }
    }

    /// Commit the popup when a change that the picker did not make lands in
    /// the buffer (external reload, another view editing the same document,
    /// typing after the editor regained focus).
    fn reconcile_color_picker(&mut self, cx: &mut Context<Self>) {
        let Some(revision) = self.read(|buffer| buffer.revision()) else {
            return;
        };
        if self
            .color_picker
            .as_ref()
            .is_some_and(|session| session.revision != revision)
        {
            self.close_color_picker(cx);
        }
    }

    fn render_color_picker(&self) -> Option<AnyElement> {
        let session = self.color_picker.as_ref()?;
        let editor = self.bounds?;
        let width = f32::from(editor.size.width);
        let height = f32::from(editor.size.height);
        let local = session.anchor - editor.origin;
        let left = f32::from(local.x).clamp(8.0, (width - PICKER_PANEL_WIDTH - 8.0).max(8.0));
        let bottom_limit = (height - PICKER_ESTIMATED_HEIGHT - 8.0).max(8.0);
        let below = f32::from(local.y) + 18.0;
        let top = if below <= bottom_limit {
            below
        } else {
            f32::from(local.y) - PICKER_ESTIMATED_HEIGHT - 8.0
        }
        .clamp(8.0, bottom_limit);
        let picker = session.picker.clone();
        Some(
            div()
                .id("editor-color-picker")
                .debug_selector(|| "editor-color-picker".into())
                .absolute()
                .left(px(left))
                .top(px(top))
                .child(picker)
                .into_any_element(),
        )
    }

    fn position_at(&self, index: usize) -> Option<Point<Pixels>> {
        let painted = self.painted.borrow();
        let line = painted
            .values()
            .find(|line| index >= line.start && index <= line.end)?;
        line.position(line.display_index(index))
    }
    /// The list rows the viewport can show, in list-item space. This comes
    /// from the list's scroll state and the viewport height, never from the
    /// painted map: a row inserted by the edit that requested the reveal has
    /// not been painted yet.
    fn visible_row_range(&self) -> Option<Range<usize>> {
        let bounds = self.bounds?;
        let scroll = self.list.logical_scroll_top();
        // Rows start below the list's 10px top inset (the list padding in
        // `render`); a partially scrolled first row exposes one extra row.
        let usable = (f32::from(bounds.size.height) - 10. + f32::from(scroll.offset_in_item))
            .max(LINE_HEIGHT);
        let rows = ((usable / LINE_HEIGHT).ceil() as usize).max(1);
        // A wrapped logical line is several visual rows tall while still
        // counting as one list item; take the extra rows already painted in
        // this window out of the estimate so it does not claim lines below
        // the actual viewport are visible. Unpainted (new) lines have no
        // entry here and keep the old estimate.
        let painted = self.painted.borrow();
        let extra: usize = (scroll.item_ix..scroll.item_ix + rows)
            .filter_map(|line| painted.get(&line))
            .map(|line| line.rows.len().saturating_sub(1))
            .sum();
        let rows = rows.saturating_sub(extra).max(1);
        Some(scroll.item_ix..scroll.item_ix + rows)
    }
    fn menu_key(&mut self, key: &str, shift: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.on_key(
            &KeyDownEvent {
                keystroke: Keystroke {
                    key: key.into(),
                    key_char: None,
                    modifiers: Modifiers {
                        platform: true,
                        shift,
                        ..Default::default()
                    },
                },
                is_held: false,
                prefer_character_input: false,
            },
            window,
            cx,
        );
    }
    fn close_completion(&mut self, cx: &mut Context<Self>) {
        if self.completion_open {
            self.completion_open = false;
            self.completion_items.clear();
            self.completion_selected = 0;
            cx.notify();
        }
    }

    pub fn set_workspace_paths(
        &mut self,
        paths: Vec<crate::completion::WorkspacePath>,
        _cx: &mut Context<Self>,
    ) {
        self.workspace_paths = paths;
    }

    fn open_completion(&mut self, cx: &mut Context<Self>) {
        if !self.extra_cursors.is_empty() {
            return;
        }
        let Some((text, caret, marked)) = self.read(|buffer| {
            (
                buffer.text().to_owned(),
                buffer.caret(),
                buffer.marked.is_some(),
            )
        }) else {
            return;
        };
        if marked {
            return;
        }
        let range = crate::completion::completion_range_at(&text, caret, &self.key.rel);
        let prefix = text[range.start..caret].to_owned();
        let current = text[range.clone()].to_owned();
        let mut items = crate::completion::completions_at_with_paths(
            &text,
            caret,
            &prefix,
            crate::completion::MAX_COMPLETIONS,
            &self.key.rel,
            &self.workspace_paths,
        );
        // A fully typed element or attribute name still has a useful item:
        // accepting it inserts `></tag>` or `=""`, unlike a prose word.
        if prefix == current
            && !crate::completion::in_html_name_context(&text, caret, &self.key.rel)
        {
            // Emmet's label is the abbreviation being typed; accepting it
            // expands that same text instead of echoing the label.
            items.retain(|item| item.emmet || item.label != current);
        }
        if items.is_empty() {
            self.close_completion(cx);
            return;
        }
        self.completion_range = range;
        self.completion_prefix = prefix;
        self.completion_items = items;
        self.completion_selected = 0;
        self.completion_open = true;
        cx.notify();
    }

    fn schedule_quick_suggestion(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.completion_open {
            return;
        }
        let Some(text) = self.read(|buffer| buffer.text().to_owned()) else {
            return;
        };
        let Some(caret) = self.read(|buffer| buffer.caret()) else {
            return;
        };
        let Some(typed) = text[..caret].chars().next_back() else {
            return;
        };
        if !quick_suggestion_trigger(&self.key.rel, typed, &text, caret)
            || quick_suggestion_in_comment(&text, caret)
        {
            return;
        }
        let generation = self.completion_generation;
        cx.spawn_in(window, async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(25))
                .await;
            let _ = this.update(cx, |editor, cx| {
                if editor.completion_generation != generation || editor.completion_open {
                    return;
                }
                // The buffer must still be exactly what was typed when the
                // timer was scheduled; a later edit or caret move wins.
                let unchanged = editor
                    .read(|buffer| {
                        buffer.caret() == caret && buffer.text() == text.as_str()
                    })
                    .unwrap_or(false);
                if unchanged {
                    editor.open_completion(cx);
                }
            });
        })
        .detach();
    }

    fn refresh_completion(&mut self, cx: &mut Context<Self>) {
        if !self.completion_open {
            return;
        }
        let Some((text, caret, marked)) = self.read(|buffer| {
            (
                buffer.text().to_owned(),
                buffer.caret(),
                buffer.marked.is_some(),
            )
        }) else {
            self.close_completion(cx);
            return;
        };
        if marked {
            self.close_completion(cx);
            return;
        }
        let range = crate::completion::completion_range_at(&text, caret, &self.key.rel);
        if caret < range.start || caret > range.end {
            self.close_completion(cx);
            return;
        }
        let prefix = text[range.start..caret].to_owned();
        let current = text[range.clone()].to_owned();
        let mut items = crate::completion::completions_at_with_paths(
            &text,
            caret,
            &prefix,
            crate::completion::MAX_COMPLETIONS,
            &self.key.rel,
            &self.workspace_paths,
        );
        if prefix == current
            && !crate::completion::in_html_name_context(&text, caret, &self.key.rel)
        {
            // Emmet's label is the abbreviation being typed; accepting it
            // expands that same text instead of echoing the label.
            items.retain(|item| item.emmet || item.label != current);
        }
        if items.is_empty() {
            self.close_completion(cx);
            return;
        }
        self.completion_range = range;
        self.completion_prefix = prefix;
        self.completion_items = items;
        self.completion_selected = self
            .completion_selected
            .min(self.completion_items.len().saturating_sub(1));
        cx.notify();
    }

    fn move_completion(&mut self, delta: isize, cx: &mut Context<Self>) {
        if !self.completion_open || self.completion_items.is_empty() {
            return;
        }
        let len = self.completion_items.len() as isize;
        self.completion_selected =
            ((self.completion_selected as isize + delta).rem_euclid(len)) as usize;
        cx.notify();
    }

    fn accept_completion(&mut self, cx: &mut Context<Self>) -> bool {
        if !self.completion_open {
            return false;
        }
        let Some(item) = self.completion_items.get(self.completion_selected).cloned() else {
            self.close_completion(cx);
            return false;
        };
        let Some(text) = self.read(|buffer| buffer.text().to_owned()) else {
            self.close_completion(cx);
            return false;
        };
        let range = self.completion_range.clone();
        if range.end > text.len()
            || text[range.start..range.start + self.completion_prefix.len()]
                != self.completion_prefix
        {
            self.close_completion(cx);
            return false;
        }
        let caret = range.start + item.caret;
        self.edit(
            move |buffer| {
                buffer.replace(range, &item.insert);
                buffer.select(caret, caret);
            },
            cx,
        );
        self.close_completion(cx);
        true
    }

    fn close_symbols(&mut self, cx: &mut Context<Self>) {
        if self.symbols_open {
            self.symbols_open = false;
            self.symbols.clear();
            self.symbols_all.clear();
            self.symbols_filter_active = false;
            self.symbol_selected = 0;
            cx.notify();
        }
    }

    fn refresh_symbol_filter(&mut self, cx: &App) {
        if !self.symbols_filter_active {
            return;
        }
        let query = self.symbols_filter.read(cx).buffer.text();
        self.symbols = filter_symbols(&self.symbols_all, query);
        self.symbol_selected = 0;
    }

    fn open_document_symbols(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.close_completion(cx);
        self.close_workspace_symbols(cx);
        let Some(text) = self.read(|buffer| buffer.text().to_owned()) else {
            return;
        };
        self.symbols_all = crate::symbols::declarations(&text)
            .into_iter()
            .map(|declaration| declaration.location)
            .collect();
        self.symbols = self.symbols_all.clone();
        self.symbols_title = "Symbols".into();
        self.symbols_filter_active = true;
        self.symbol_selected = 0;
        self.symbols_open = true;
        self.symbols_filter.update(cx, |input, cx| {
            input.set_text(String::new(), cx);
            input.buffer.select(0, 0);
        });
        window.focus(&self.symbols_filter.focus_handle(cx), cx);
        cx.notify();
    }

    fn jump_to_symbol(&mut self, location: crate::symbols::SymbolLocation, cx: &mut Context<Self>) {
        let offset = location.offset;
        self.edit(move |buffer| buffer.select(offset, offset), cx);
        self.close_symbols(cx);
    }

    fn query_symbols(&mut self, references: bool, cx: &mut Context<Self>) {
        self.close_completion(cx);
        let Some((text, caret)) = self.read(|buffer| (buffer.text().to_owned(), buffer.caret()))
        else {
            return;
        };
        let Some((_, word)) = crate::symbols::word_at(&text, caret) else {
            return;
        };
        if references {
            let files = self.workspace_files();
            let found = crate::symbols::workspace_references(&files, &word, 100);
            self.close_symbols(cx);
            self.workspace_symbols_title = format!("References for {word}");
            self.workspace_symbols_references = true;
            self.workspace_symbols_query = word;
            self.workspace_symbols = found;
            self.workspace_symbols_filter_active = false;
            self.workspace_symbol_selected = 0;
            self.workspace_symbols_open = true;
            cx.notify();
            return;
        }
        let locations = crate::symbols::definitions(&text, &word);
        if locations.is_empty() {
            let matches = crate::symbols::workspace_definitions(&self.workspace_files(), &word);
            if matches.len() == 1 {
                self.close_symbols(cx);
                self.close_workspace_symbols(cx);
                cx.emit(OpenSymbol {
                    key: matches[0].key.clone(),
                    offset: matches[0].location.offset,
                });
                return;
            }
            if matches.len() > 1 {
                self.close_symbols(cx);
                self.workspace_symbols = matches;
                self.workspace_symbols_query = word.clone();
                self.workspace_symbols_title.clear();
                self.workspace_symbols_references = false;
                self.workspace_symbols_filter_active = false;
                self.workspace_symbol_selected = 0;
                self.workspace_symbols_open = true;
                cx.notify();
                return;
            }
        }
        if !references && locations.len() == 1 {
            self.jump_to_symbol(locations[0].clone(), cx);
            return;
        }
        self.close_workspace_symbols(cx);
        self.symbols_title = format!(
            "{} for {word}",
            if references {
                "References"
            } else {
                "Definitions"
            }
        );
        self.symbols = locations;
        self.symbols_all.clear();
        self.symbols_filter_active = false;
        self.symbol_selected = 0;
        self.symbols_open = true;
        cx.notify();
    }

    fn close_code_actions(&mut self, cx: &mut Context<Self>) {
        if self.code_actions_open {
            self.code_actions_open = false;
            self.code_actions.clear();
            self.code_action_selected = 0;
            cx.notify();
        }
    }

    fn open_code_actions(&mut self, cx: &mut Context<Self>) {
        self.close_completion(cx);
        self.close_symbols(cx);
        let Some((text, caret)) = self.read(|buffer| (buffer.text().to_owned(), buffer.caret()))
        else {
            return;
        };
        let line = text[..caret.min(text.len())]
            .bytes()
            .filter(|byte| *byte == b'\n')
            .count()
            + 1;
        let files = self.workspace_files();
        let actions = crate::code_actions::actions_with_files(
            &self.key,
            &text,
            &self.diagnostics,
            line,
            &files,
        );
        if actions.is_empty() {
            self.close_code_actions(cx);
            return;
        }
        self.code_actions = actions;
        self.code_action_selected = 0;
        self.code_actions_open = true;
        cx.notify();
    }

    fn apply_code_action(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(action) = self.code_actions.get(index).cloned() else {
            return;
        };
        self.code_actions_open = false;
        self.code_actions.clear();
        self.code_action_selected = 0;
        self.edit(
            move |buffer| buffer.replace(action.range, &action.replacement),
            cx,
        );
    }

    fn render_code_actions(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::default();
        let mut menu = div()
            .id("editor-code-actions")
            .debug_selector(|| "editor-code-actions".into())
            .role(Role::Menu)
            .aria_label("Quick Fixes")
            .absolute()
            .left(px(12.))
            .top(px(12.))
            .w(px(300.))
            .p(px(5.))
            .rounded(px(7.))
            .border_1()
            .border_color(theme.border_strong)
            .bg(theme.panel)
            .shadow(vec![gpui::BoxShadow {
                inset: false,
                offset: point(px(0.), px(4.)),
                blur_radius: px(14.),
                spread_radius: px(0.),
                color: theme::rgba(0, 0, 0, 0.22).into(),
            }])
            .flex()
            .flex_col()
            .gap(px(2.))
            .child(
                div()
                    .px(px(7.))
                    .py(px(3.))
                    .text_size(px(9.5))
                    .font_weight(FontWeight::BOLD)
                    .text_color(theme.faint)
                    .child("QUICK FIXES"),
            );
        for (index, action) in self.code_actions.iter().enumerate() {
            let selected = index == self.code_action_selected;
            let id = format!("editor-code-action-{index}");
            let selector = id.clone();
            let title = action.title.clone();
            menu = menu.child(
                div()
                    .id(SharedString::from(id))
                    .debug_selector(move || selector.clone())
                    .role(Role::ListBoxOption)
                    .aria_label(SharedString::from(title.clone()))
                    .aria_selected(selected)
                    .px(px(8.))
                    .py(px(4.))
                    .rounded(px(4.))
                    .text_size(px(11.))
                    .text_color(if selected { theme.text } else { theme.dim })
                    .when(selected, |row| row.bg(theme.selected))
                    .cursor_pointer()
                    .hover(|style| style.bg(theme.inset).text_color(theme.text))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |editor, _, _, cx| {
                            editor.apply_code_action(index, cx);
                            cx.stop_propagation();
                        }),
                    )
                    .child(SharedString::from(title)),
            );
        }
        menu.into_any_element()
    }

    fn open_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.close_completion(cx);
        self.close_symbols(cx);
        self.close_workspace_symbols(cx);
        self.close_code_actions(cx);
        let Some((text, caret)) = self.read(|buffer| (buffer.text().to_owned(), buffer.caret()))
        else {
            return;
        };
        let Some((_, word)) = crate::symbols::word_at(&text, caret) else {
            return;
        };
        let files = self.workspace_files();
        let (targets, error) = match crate::rename::occurrences(&files, &word) {
            Ok(targets) => (targets, None),
            Err(crate::rename::RenameError::NoSymbol) => return,
            Err(error) => (Vec::new(), Some(error.message())),
        };
        self.rename_open = true;
        self.rename_original = word.clone();
        self.rename_anchor = caret;
        self.rename_targets = targets;
        self.rename_error = error;
        self.rename_input
            .update(cx, |input, cx| input.set_text(word, cx));
        self.rename_input
            .update(cx, |input, _| input.buffer.select_all());
        window.focus(&self.rename_input.focus_handle(cx), cx);
        cx.notify();
    }

    fn close_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.rename_open {
            self.rename_open = false;
            self.rename_targets.clear();
            self.rename_original.clear();
            self.rename_error = None;
            window.focus(&self.focus, cx);
            cx.notify();
        }
    }

    fn commit_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.rename_open {
            return;
        }
        let new_name = self.rename_input.read(cx).buffer.text().to_owned();
        let files = self.workspace_files();
        let targets = match crate::rename::plan(&files, &self.rename_original, &new_name) {
            Ok(targets) => targets,
            Err(error) => {
                self.rename_error = Some(error.message());
                cx.notify();
                return;
            }
        };
        let active_key = self.key.clone();
        for (key, ranges) in &targets {
            if *key != active_key {
                self.documents.borrow_mut().edit(key, |buffer| {
                    buffer.replace_many(ranges, &new_name, 0);
                });
            }
        }
        let active_ranges = targets
            .iter()
            .find(|(key, _)| *key == active_key)
            .map(|(_, ranges)| ranges.clone())
            .unwrap_or_default();
        if !active_ranges.is_empty() {
            let primary = active_ranges
                .iter()
                .position(|range| range.start >= self.rename_anchor)
                .unwrap_or(active_ranges.len() - 1);
            let name = new_name.clone();
            self.edit(
                move |buffer| {
                    let positions = buffer.replace_many(&active_ranges, &name, primary);
                    let caret = positions[primary];
                    buffer.select(caret, caret);
                },
                cx,
            );
        }
        self.rename_open = false;
        self.rename_targets.clear();
        self.rename_original.clear();
        self.rename_error = None;
        window.focus(&self.focus, cx);
        cx.notify();
    }

    fn render_rename(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::default();
        let occurrences = self
            .rename_targets
            .iter()
            .map(|(_, ranges)| ranges.len())
            .sum::<usize>();
        let files = self.rename_targets.len();
        let summary = self.rename_error.clone().unwrap_or_else(|| {
            format!(
                "{occurrences} occurrence{} in {files} document{}",
                if occurrences == 1 { "" } else { "s" },
                if files == 1 { "" } else { "s" }
            )
        });
        let summary_color = if self.rename_error.is_some() {
            theme.red
        } else {
            theme.faint
        };
        let input = self.rename_input.clone();
        div()
            .id("editor-rename")
            .debug_selector(|| "editor-rename".into())
            .role(Role::Group)
            .aria_label(SharedString::from(format!(
                "Rename {}",
                self.rename_original
            )))
            .absolute()
            .left(px(12.))
            .top(px(12.))
            .w(px(420.))
            .p(px(8.))
            .rounded(px(7.))
            .border_1()
            .border_color(theme.border_strong)
            .bg(theme.elevated)
            .flex()
            .flex_col()
            .gap(px(6.))
            .shadow(vec![gpui::BoxShadow {
                inset: false,
                offset: point(px(0.), px(4.)),
                blur_radius: px(14.),
                spread_radius: px(0.),
                color: theme::rgba(0, 0, 0, 0.22).into(),
            }])
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if this.rename_input.read(cx).buffer.marked.is_some() {
                    return;
                }
                match event.keystroke.key.as_str() {
                    "enter" => {
                        this.commit_rename(window, cx);
                        cx.stop_propagation();
                    }
                    "escape" => {
                        this.close_rename(window, cx);
                        cx.stop_propagation();
                    }
                    _ => {}
                }
            }))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(10.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.dim)
                            .child(SharedString::from(format!(
                                "Rename {}",
                                self.rename_original
                            ))),
                    )
                    .child(
                        div()
                            .id("editor-rename-cancel")
                            .debug_selector(|| "editor-rename-cancel".into())
                            .role(Role::Button)
                            .aria_label("Cancel rename")
                            .px(px(6.))
                            .py(px(2.))
                            .rounded(px(4.))
                            .text_size(px(11.))
                            .text_color(theme.faint)
                            .cursor_pointer()
                            .hover(|style| style.bg(theme.selected).text_color(theme.text))
                            .on_click(
                                cx.listener(|this, _, window, cx| this.close_rename(window, cx)),
                            )
                            .child("×"),
                    ),
            )
            .child(
                div()
                    .id("editor-rename-input")
                    .debug_selector(|| "editor-rename-input".into())
                    .p(px(4.))
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.inset)
                    .child(input),
            )
            .child(
                div()
                    .id("editor-rename-summary")
                    .debug_selector(|| "editor-rename-summary".into())
                    .text_size(px(9.5))
                    .text_color(summary_color)
                    .whitespace_normal()
                    .child(SharedString::from(summary)),
            )
            .into_any_element()
    }

    pub fn set_validation_diagnostics(
        &mut self,
        diagnostics: Vec<crate::diagnostics::Diagnostic>,
        cx: &mut Context<Self>,
    ) {
        let revision = self
            .documents
            .borrow()
            .get(&self.key)
            .map(|document| document.buffer.revision());
        self.validation_diagnostics = diagnostics;
        self.validation_revision = revision;
        self.diagnostics
            .retain(|diagnostic| diagnostic.kind != crate::diagnostics::DiagnosticKind::Validation);
        if self.validation_revision == revision {
            self.diagnostics
                .extend(self.validation_diagnostics.iter().cloned());
        }
        cx.notify();
    }

    pub fn select_offset(&mut self, offset: usize, cx: &mut Context<Self>) {
        self.edit(move |buffer| buffer.select(offset, offset), cx);
    }

    /// Test-only view into this pane's scroll offset, so a split test can
    /// prove one group's scroll did not move the other.
    #[cfg(test)]
    pub fn scroll_offset_for_test(&self) -> gpui::ListOffset {
        self.list.logical_scroll_top()
    }

    /// Test-only view of this pane's own caret and selection.
    #[cfg(test)]
    pub fn view_state_for_test(&self) -> (usize, std::ops::Range<usize>) {
        (self.view_caret(), self.view_selection())
    }

    /// Test-only check that the shared buffer already carries `needle`.
    #[cfg(test)]
    pub fn buffer_contains_for_test(&self, needle: &str) -> bool {
        self.documents
            .borrow()
            .get(&self.key)
            .is_some_and(|document| document.buffer.text().contains(needle))
    }

    fn close_workspace_symbols(&mut self, cx: &mut Context<Self>) {
        if self.workspace_symbols_open {
            self.workspace_symbols_open = false;
            self.workspace_symbols.clear();
            self.workspace_symbols_title.clear();
            self.workspace_symbols_references = false;
            self.workspace_symbols_filter_active = false;
            self.workspace_symbol_selected = 0;
            cx.notify();
        }
    }

    fn workspace_files(&self) -> Vec<(DocumentKey, String)> {
        let documents = self.documents.borrow();
        documents
            .tabs(&self.key.workspace)
            .iter()
            .filter_map(|tab| {
                documents
                    .get(&tab.key)
                    .map(|document| (tab.key.clone(), document.buffer.text().to_owned()))
            })
            .collect()
    }

    fn refresh_workspace_symbols_filter(&mut self, cx: &App) {
        if !self.workspace_symbols_filter_active {
            return;
        }
        let query = self.workspace_symbols_filter.read(cx).buffer.text();
        let files = self.workspace_files();
        self.workspace_symbols = crate::symbols::workspace_symbols(&files, query, 100);
        self.workspace_symbols_query = query.to_owned();
        self.workspace_symbol_selected = 0;
    }

    fn open_workspace_symbols(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.close_completion(cx);
        self.close_symbols(cx);
        let query = self
            .read(|buffer| crate::symbols::word_at(buffer.text(), buffer.caret()))
            .flatten()
            .map(|(_, word)| word)
            .unwrap_or_default();
        let files = self.workspace_files();
        self.workspace_symbols = crate::symbols::workspace_symbols(&files, &query, 100);
        self.workspace_symbols_query = query.clone();
        self.workspace_symbols_title.clear();
        self.workspace_symbols_references = false;
        self.workspace_symbols_filter_active = true;
        self.workspace_symbol_selected = 0;
        self.workspace_symbols_open = true;
        self.workspace_symbols_filter.update(cx, |input, cx| {
            input.set_text(query, cx);
            input.buffer.select_all();
        });
        window.focus(&self.workspace_symbols_filter.focus_handle(cx), cx);
        cx.notify();
    }

    fn jump_workspace_symbol(&mut self, cx: &mut Context<Self>) {
        let Some(symbol) = self
            .workspace_symbols
            .get(self.workspace_symbol_selected)
            .cloned()
        else {
            return;
        };
        self.close_workspace_symbols(cx);
        cx.emit(OpenSymbol {
            key: symbol.key,
            offset: symbol.location.offset,
        });
    }

    fn render_workspace_symbols(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::default();
        let title = if !self.workspace_symbols_title.is_empty() {
            self.workspace_symbols_title.clone()
        } else if self.workspace_symbols_query.is_empty() {
            "Workspace symbols".to_owned()
        } else {
            format!("Workspace symbols · {}", self.workspace_symbols_query)
        };
        let mut panel = div()
            .id("editor-workspace-symbols")
            .debug_selector(|| "editor-workspace-symbols".into())
            .role(Role::ListBox)
            .aria_label(SharedString::from(title.clone()))
            .absolute()
            .left(px(12.))
            .right(px(12.))
            .top(px(12.))
            .max_h(px(260.))
            .overflow_hidden()
            .rounded(px(8.))
            .border_1()
            .border_color(theme.border_strong)
            .bg(theme.panel)
            .p(px(5.))
            .shadow(vec![gpui::BoxShadow {
                inset: false,
                offset: point(px(0.), px(4.)),
                blur_radius: px(14.),
                spread_radius: px(0.),
                color: theme::rgba(0, 0, 0, 0.22).into(),
            }])
            .flex()
            .flex_col()
            .gap(px(1.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .px(px(7.))
                    .py(px(3.))
                    .child(
                        div()
                            .text_size(px(10.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.dim)
                            .child(SharedString::from(title)),
                    )
                    .child(
                        div()
                            .id("editor-workspace-symbols-close")
                            .role(Role::Button)
                            .aria_label("Close workspace symbols")
                            .size(px(16.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(3.))
                            .text_size(px(12.))
                            .text_color(theme.faint)
                            .cursor_pointer()
                            .hover(|style| style.bg(theme.selected).text_color(theme.text))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|editor, _, _, cx| {
                                    editor.close_workspace_symbols(cx);
                                    cx.stop_propagation();
                                }),
                            )
                            .child("×"),
                    ),
            );
        if self.workspace_symbols_filter_active {
            panel = panel.child(self.workspace_symbols_filter.clone());
        }
        if self.workspace_symbols.is_empty() {
            let empty = if self.workspace_symbols_references {
                "No references in open documents."
            } else {
                "No workspace symbols in open documents."
            };
            panel = panel.child(
                div()
                    .id("editor-workspace-symbols-empty")
                    .debug_selector(|| "editor-workspace-symbols-empty".into())
                    .px(px(8.))
                    .py(px(8.))
                    .text_size(px(11.))
                    .text_color(theme.faint)
                    .child(empty),
            );
        }
        for (index, symbol) in self.workspace_symbols.iter().enumerate() {
            let selected = index == self.workspace_symbol_selected;
            let id = format!("editor-workspace-symbol-{index}");
            let selector = id.clone();
            panel = panel.child(
                div()
                    .id(SharedString::from(id))
                    .debug_selector(move || selector.clone())
                    .role(Role::ListBoxOption)
                    .aria_label(format!(
                        "{} {}:{}",
                        symbol.name, symbol.key.rel, symbol.location.line
                    ))
                    .aria_selected(selected)
                    .px(px(8.))
                    .py(px(4.))
                    .rounded(px(4.))
                    .text_size(px(11.))
                    .text_color(if selected { theme.text } else { theme.dim })
                    .when(selected, |row| row.bg(theme.selected))
                    .cursor_pointer()
                    .hover(|style| style.bg(theme.inset).text_color(theme.text))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |editor, _, _, cx| {
                            editor.workspace_symbol_selected = index;
                            editor.jump_workspace_symbol(cx);
                            cx.stop_propagation();
                        }),
                    )
                    .child(SharedString::from(if self.workspace_symbols_references {
                        format!(
                            "{}:{}  {}",
                            symbol.key.rel, symbol.location.line, symbol.location.preview
                        )
                    } else {
                        format!(
                            "{}  {}:{}",
                            symbol.name, symbol.key.rel, symbol.location.line
                        )
                    })),
            );
        }
        panel.into_any_element()
    }

    fn render_symbols(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::default();
        let mut panel = div()
            .id("editor-symbol-panel")
            .debug_selector(|| "editor-symbol-panel".into())
            .role(Role::ListBox)
            .aria_label(SharedString::from(self.symbols_title.clone()))
            .absolute()
            .left(px(12.))
            .top(px(12.))
            .w(px(380.))
            .max_h(px(230.))
            .overflow_hidden()
            .rounded(px(8.))
            .border_1()
            .border_color(theme.border_strong)
            .bg(theme.panel)
            .p(px(5.))
            .shadow(vec![gpui::BoxShadow {
                inset: false,
                offset: point(px(0.), px(4.)),
                blur_radius: px(14.),
                spread_radius: px(0.),
                color: theme::rgba(0, 0, 0, 0.22).into(),
            }])
            .flex()
            .flex_col()
            .gap(px(1.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .px(px(7.))
                    .py(px(3.))
                    .child(
                        div()
                            .text_size(px(10.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.dim)
                            .child(SharedString::from(self.symbols_title.clone())),
                    )
                    .child(
                        div()
                            .id("editor-symbols-close")
                            .role(Role::Button)
                            .aria_label("Close symbol results")
                            .size(px(16.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(3.))
                            .text_size(px(12.))
                            .text_color(theme.faint)
                            .cursor_pointer()
                            .hover(|style| style.bg(theme.selected).text_color(theme.text))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|editor, _, _, cx| {
                                    editor.close_symbols(cx);
                                    cx.stop_propagation();
                                }),
                            )
                            .child("×"),
                    ),
            );
        if self.symbols_filter_active {
            panel = panel.child(self.symbols_filter.clone());
        }
        if self.symbols.is_empty() {
            panel = panel.child(
                div()
                    .id("editor-symbols-empty")
                    .debug_selector(|| "editor-symbols-empty".into())
                    .px(px(8.))
                    .py(px(8.))
                    .text_size(px(11.))
                    .text_color(theme.faint)
                    .child("No matching symbols in this document."),
            );
        }
        for (index, location) in self.symbols.iter().enumerate() {
            let selected = index == self.symbol_selected;
            let id = format!("editor-symbol-{index}");
            let selector = id.clone();
            let value = location.clone();
            panel = panel.child(
                div()
                    .id(SharedString::from(id))
                    .debug_selector(move || selector.clone())
                    .role(Role::ListBoxOption)
                    .aria_label(format!(
                        "{}:{} {}",
                        location.line, location.column, location.preview
                    ))
                    .aria_selected(selected)
                    .px(px(8.))
                    .py(px(4.))
                    .rounded(px(4.))
                    .text_size(px(11.))
                    .text_color(if selected { theme.text } else { theme.dim })
                    .when(selected, |row| row.bg(theme.selected))
                    .cursor_pointer()
                    .hover(|style| style.bg(theme.inset).text_color(theme.text))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |editor, _, _, cx| {
                            editor.symbol_selected = index;
                            editor.jump_to_symbol(value.clone(), cx);
                            cx.stop_propagation();
                        }),
                    )
                    .child(SharedString::from(format!(
                        "{}:{}  {}",
                        location.line, location.column, location.preview
                    ))),
            );
        }
        panel.into_any_element()
    }

    fn render_completion(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::default();
        let caret = self.read(|buffer| buffer.caret()).unwrap_or(0);
        let anchor = self.position_at(caret).zip(self.bounds).map(|(position, bounds)| {
            let local = position - bounds.origin;
            (f32::from(local.x), f32::from(local.y), bounds)
        });
        let (left, top) = anchor.map_or((12., None), |(x, y, bounds)| {
            let height = 190.;
            let top = if y + LINE_HEIGHT + 2. + height <= f32::from(bounds.size.height) {
                y + LINE_HEIGHT + 2.
            } else {
                (y - height - 2.).max(8.)
            };
            (x.max(8.).min((f32::from(bounds.size.width) - 232.).max(8.)), Some(top))
        });
        let mut menu = div()
            .id("editor-completion")
            .debug_selector(|| "editor-completion".into())
            .role(Role::ListBox)
            .aria_label("Completions")
            .absolute()
            .left(px(left))
            .when_some(top, |menu, top| menu.top(px(top)))
            .when(top.is_none(), |menu| {
                menu.bottom(px(12.))
            })
            .w(px(224.))
            .max_h(px(190.))
            .overflow_hidden()
            .rounded(px(8.))
            .border_1()
            .border_color(theme.border_strong)
            .bg(theme.panel)
            .p(px(4.))
            .shadow(vec![gpui::BoxShadow {
                inset: false,
                offset: point(px(0.), px(4.)),
                blur_radius: px(14.),
                spread_radius: px(0.),
                color: theme::rgba(0, 0, 0, 0.22).into(),
            }])
            .flex()
            .flex_col()
            .gap(px(1.));
        for (index, item) in self.completion_items.iter().enumerate() {
            let selected = index == self.completion_selected;
            let id = format!("editor-completion-{index}");
            let selector = id.clone();
            let label = item.label.clone();
            menu = menu.child(
                div()
                    .id(SharedString::from(id))
                    .debug_selector(move || selector.clone())
                    .role(Role::ListBoxOption)
                    .aria_label(label.clone())
                    .aria_selected(selected)
                    .px(px(8.))
                    .h(px(24.))
                    .flex()
                    .items_center()
                    .rounded(px(4.))
                    .text_size(px(13.))
                    .text_color(if selected { theme.text } else { theme.dim })
                    .when(selected, |row| row.bg(theme.selected))
                    .cursor_pointer()
                    .hover(|style| style.bg(theme.inset).text_color(theme.text))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |editor, _, _, cx| {
                            editor.completion_selected = index;
                            editor.accept_completion(cx);
                            cx.stop_propagation();
                        }),
                    )
                    .child(SharedString::from(label)),
            );
        }
        menu.into_any_element()
    }

    fn try_emmet_expansion(&mut self, cx: &mut Context<Self>) -> bool {
        if !self.extra_cursors.is_empty() {
            return false;
        }
        let Some((text, selection, marked)) = self.read(|buffer| {
            (
                buffer.text().to_owned(),
                buffer.selection(),
                buffer.marked.is_some(),
            )
        }) else {
            return false;
        };
        if marked || !selection.is_empty() {
            return false;
        }
        let language = crate::emmet::language_for_path(&self.key.rel);
        if language == "plaintext" {
            return false;
        }
        if language == "html" && crate::completion::inside_script_tag(&text, selection.start) {
            return false;
        }
        let line_start = text[..selection.start]
            .rfind('\n')
            .map(|index| index + 1)
            .unwrap_or(0);
        let Some(expansion) =
            crate::emmet::emmet_expansion_at(&text[line_start..selection.start], language)
        else {
            return false;
        };
        let insertion = crate::emmet::emmet_insertion(&expansion.snippet);
        let range_start = line_start + expansion.start;
        let range_end = selection.start;
        let caret = range_start + insertion.caret;
        let inserted = insertion.text;
        self.edit(
            move |buffer| {
                buffer.replace(range_start..range_end, &inserted);
                buffer.select(caret, caret);
            },
            cx,
        );
        true
    }

    fn on_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.restore_view_selection();
        if self.context_menu.is_some() && event.keystroke.key == "escape" {
            self.context_menu = None;
            cx.notify();
            cx.stop_propagation();
            return;
        }
        // Key events with no key name are cancellation/replay artifacts, not
        // user input: they must not invalidate a pending suggestion timer.
        if !event.keystroke.key.is_empty() {
            self.completion_generation = self.completion_generation.wrapping_add(1);
        }
        if self.hover_popup.take().is_some() {
            cx.notify();
        }
        let key = &event.keystroke;
        let command = key.modifiers.platform || key.modifiers.control;
        let shift = key.modifiers.shift;
        let alt = key.modifiers.alt;
        if key.key == "f1" {
            self.open_palette(window, cx);
            cx.stop_propagation();
            return;
        }
        if cfg!(target_os = "macos")
            && key.key == "k"
            && key.modifiers.control
            && !key.modifiers.platform
            && !shift
            && !alt
        {
            self.delete_all(false, cx);
            cx.stop_propagation();
            return;
        }
        if cfg!(target_os = "macos")
            && key.key == "backspace"
            && key.modifiers.platform
            && !key.modifiers.control
            && !shift
            && alt
        {
            self.remove_brackets(cx);
            cx.stop_propagation();
            return;
        }
        if cfg!(target_os = "macos")
            && key.key == "backspace"
            && key.modifiers.platform
            && !key.modifiers.control
            && !shift
            && !alt
        {
            self.delete_all(true, cx);
            cx.stop_propagation();
            return;
        }
        if cfg!(target_os = "macos")
            && key.key == "delete"
            && key.modifiers.platform
            && !key.modifiers.control
            && !shift
            && !alt
        {
            self.delete_all(false, cx);
            cx.stop_propagation();
            return;
        }
        if command && !shift && !alt && key.key == "k" {
            self.k_chord = true;
            cx.stop_propagation();
            return;
        }
        if self.k_chord {
            self.k_chord = false;
            if command && !shift && !alt && key.key == "f" {
                self.format_selection(cx);
                cx.stop_propagation();
                return;
            }
            if command && !shift && !alt && key.key == "x" {
                self.trim_trailing_whitespace(cx);
                cx.stop_propagation();
                return;
            }
            if command && !shift && !alt && key.key == "l" {
                self.toggle_fold_at_selection(false, cx);
                cx.stop_propagation();
                return;
            }
            if command && !shift && !alt && key.key == "d" {
                self.move_selection_to_next_find_match(cx);
                cx.stop_propagation();
                return;
            }
            if command && shift && !alt && key.key == "l" {
                self.toggle_fold_at_selection(true, cx);
                cx.stop_propagation();
                return;
            }
            if command
                && !shift
                && !alt
                && matches!(key.key.as_str(), "0" | "digit0")
            {
                self.fold_all(cx);
                cx.stop_propagation();
                return;
            }
            if command && !shift && !alt && key.key == "j" {
                self.unfold_all(cx);
                cx.stop_propagation();
                return;
            }
            if command
                && !shift
                && !alt
                && matches!(key.key.as_str(), "/" | "slash")
            {
                self.fold_all_block_comments(cx);
                cx.stop_propagation();
                return;
            }
            if command
                && !shift
                && !alt
                && matches!(key.key.as_str(), "8" | "digit8")
            {
                self.set_all_regions(true, cx);
                cx.stop_propagation();
                return;
            }
            if command
                && !shift
                && !alt
                && matches!(key.key.as_str(), "9" | "digit9")
            {
                self.set_all_regions(false, cx);
                cx.stop_propagation();
                return;
            }
            if command
                && !shift
                && !alt
                && matches!(key.key.as_str(), "-" | "minus")
            {
                self.set_all_except_selection(true, cx);
                cx.stop_propagation();
                return;
            }
            if command
                && !shift
                && !alt
                && matches!(key.key.as_str(), "=" | "equal")
            {
                self.set_all_except_selection(false, cx);
                cx.stop_propagation();
                return;
            }
            if command && !shift && !alt && matches!(key.key.as_str(), "[" | "bracketleft") {
                self.fold_at_selection(true, cx);
                cx.stop_propagation();
                return;
            }
            if command && !shift && !alt && matches!(key.key.as_str(), "]" | "bracketright") {
                self.unfold_at_selection(true, cx);
                cx.stop_propagation();
                return;
            }
            if key.key == "escape" {
                cx.stop_propagation();
                return;
            }
        }
        if command && alt && !shift && matches!(key.key.as_str(), "[" | "bracketleft") {
            self.fold_at_selection(false, cx);
            cx.stop_propagation();
            return;
        }
        if command && alt && !shift && matches!(key.key.as_str(), "]" | "bracketright") {
            self.unfold_at_selection(false, cx);
            cx.stop_propagation();
            return;
        }
        if alt && shift && key.key == "f" {
            self.format_document(cx);
            cx.stop_propagation();
            return;
        }
        if command && !shift && !alt && key.key == "/" {
            self.toggle_comment(false, cx);
            cx.stop_propagation();
            return;
        }
        if alt && shift && key.key == "a" {
            self.toggle_comment(true, cx);
            cx.stop_propagation();
            return;
        }
        if alt && shift && key.key == "i" {
            self.add_cursors_to_line_ends(cx);
            cx.stop_propagation();
            return;
        }
        if command && !shift && !alt && matches!(key.key.as_str(), "]" | "bracketright") {
            self.shift_lines(false, cx);
            cx.stop_propagation();
            return;
        }
        if command && !shift && !alt && matches!(key.key.as_str(), "[" | "bracketleft") {
            self.shift_lines(true, cx);
            cx.stop_propagation();
            return;
        }
        if command && shift && !alt && matches!(key.key.as_str(), "\\" | "backslash") {
            self.go_to_bracket(cx);
            cx.stop_propagation();
            return;
        }
        if command && shift && !alt && key.key == "k" {
            self.delete_selected_lines(cx);
            cx.stop_propagation();
            return;
        }
        if command && shift && !alt && key.key == "enter" {
            self.insert_line(true, cx);
            cx.stop_propagation();
            return;
        }
        if command && !shift && !alt && key.key == "enter" {
            self.insert_line(false, cx);
            cx.stop_propagation();
            return;
        }
        if command && key.key == "f" && !shift {
            self.open_find(key.modifiers.alt, window, cx);
            cx.stop_propagation();
            return;
        }
        if key.key == "g"
            && key.modifiers.control
            && !shift
            && !alt
            && (!cfg!(target_os = "macos") || !key.modifiers.platform)
        {
            self.open_goto_line(window, cx);
            cx.stop_propagation();
            return;
        }
        if cfg!(target_os = "macos")
            && key.key == "j"
            && key.modifiers.control
            && !key.modifiers.platform
            && !shift
            && !alt
        {
            self.join_lines(cx);
            cx.stop_propagation();
            return;
        }
        if alt && shift && !command && matches!(key.key.as_str(), "up" | "down") {
            self.copy_lines(key.key == "down", cx);
            cx.stop_propagation();
            return;
        }
        if alt && !command && !shift && matches!(key.key.as_str(), "up" | "down") {
            self.move_lines(key.key == "down", cx);
            cx.stop_propagation();
            return;
        }
        if key.key == "f8" && !command && !alt {
            self.go_to_problem(!shift, cx);
            cx.stop_propagation();
            return;
        }
        if (command && key.key == "g") || key.key == "f3" {
            if !self.find_open {
                self.open_find(false, window, cx);
            }
            if shift {
                self.previous_find(window, cx);
            } else {
                self.next_find(window, cx);
            }
            cx.stop_propagation();
            return;
        }
        if self.find_open && key.key == "escape" {
            self.close_find(window, cx);
            cx.stop_propagation();
            return;
        }
        if command && key.key == "." {
            self.open_code_actions(cx);
            cx.stop_propagation();
            return;
        }
        if self.code_actions_open {
            match key.key.as_str() {
                "escape" => {
                    self.close_code_actions(cx);
                    cx.stop_propagation();
                    return;
                }
                "up" => {
                    if !self.code_actions.is_empty() {
                        self.code_action_selected =
                            (self.code_action_selected + self.code_actions.len() - 1)
                                % self.code_actions.len();
                        cx.notify();
                    }
                    cx.stop_propagation();
                    return;
                }
                "down" => {
                    if !self.code_actions.is_empty() {
                        self.code_action_selected =
                            (self.code_action_selected + 1) % self.code_actions.len();
                        cx.notify();
                    }
                    cx.stop_propagation();
                    return;
                }
                "enter" | "tab" if !shift => {
                    self.apply_code_action(self.code_action_selected, cx);
                    cx.stop_propagation();
                    return;
                }
                _ => self.close_code_actions(cx),
            }
        }
        if key.modifiers.control && key.key == "space" {
            self.open_completion(cx);
            cx.stop_propagation();
            return;
        }
        if self.completion_open {
            match key.key.as_str() {
                "escape" => {
                    self.close_completion(cx);
                    cx.stop_propagation();
                    return;
                }
                "up" => {
                    self.move_completion(-1, cx);
                    cx.stop_propagation();
                    return;
                }
                "down" => {
                    self.move_completion(1, cx);
                    cx.stop_propagation();
                    return;
                }
                "enter" | "tab" if !shift => {
                    self.accept_completion(cx);
                    cx.stop_propagation();
                    return;
                }
                _ => {}
            }
        }
        if key.key == "f2" && !command {
            self.open_rename(window, cx);
            cx.stop_propagation();
            return;
        }
        if key.key == "f12" && !command {
            self.query_symbols(shift, cx);
            cx.stop_propagation();
            return;
        }
        if command && shift && !alt && key.key == "o" {
            self.open_document_symbols(window, cx);
            cx.stop_propagation();
            return;
        }
        if command && key.key == "t" && !shift {
            self.open_workspace_symbols(window, cx);
            cx.stop_propagation();
            return;
        }
        if self.workspace_symbols_open {
            match key.key.as_str() {
                "escape" => {
                    self.close_workspace_symbols(cx);
                    window.focus(&self.focus, cx);
                    cx.stop_propagation();
                    return;
                }
                "up" => {
                    if !self.workspace_symbols.is_empty() {
                        self.workspace_symbol_selected =
                            (self.workspace_symbol_selected + self.workspace_symbols.len() - 1)
                                % self.workspace_symbols.len();
                        cx.notify();
                    }
                    cx.stop_propagation();
                    return;
                }
                "down" => {
                    if !self.workspace_symbols.is_empty() {
                        self.workspace_symbol_selected =
                            (self.workspace_symbol_selected + 1) % self.workspace_symbols.len();
                        cx.notify();
                    }
                    cx.stop_propagation();
                    return;
                }
                "enter" | "tab" if !shift => {
                    self.jump_workspace_symbol(cx);
                    window.focus(&self.focus, cx);
                    cx.stop_propagation();
                    return;
                }
                _ => {}
            }
        }
        if self.symbols_open {
            match key.key.as_str() {
                "escape" => {
                    self.close_symbols(cx);
                    window.focus(&self.focus, cx);
                    cx.stop_propagation();
                    return;
                }
                "up" => {
                    if !self.symbols.is_empty() {
                        self.symbol_selected =
                            (self.symbol_selected + self.symbols.len() - 1) % self.symbols.len();
                        cx.notify();
                    }
                    cx.stop_propagation();
                    return;
                }
                "down" => {
                    if !self.symbols.is_empty() {
                        self.symbol_selected = (self.symbol_selected + 1) % self.symbols.len();
                        cx.notify();
                    }
                    cx.stop_propagation();
                    return;
                }
                "enter" | "tab" if !shift => {
                    if let Some(location) = self.symbols.get(self.symbol_selected).cloned() {
                        self.jump_to_symbol(location, cx);
                        window.focus(&self.focus, cx);
                    }
                    cx.stop_propagation();
                    return;
                }
                _ => {}
            }
        }
        if key.key == "escape" && !self.extra_cursors.is_empty() {
            self.clear_multi_cursor();
            cx.notify();
            cx.stop_propagation();
            return;
        }
        if command && !shift && !alt && key.key == "l" {
            self.expand_line_selection(cx);
            cx.stop_propagation();
            return;
        }
        if command && shift && !alt && key.key == "l" {
            self.select_all_occurrences(cx);
            cx.stop_propagation();
            return;
        }
        if command
            && alt
            && !shift
            && matches!(key.key.as_str(), "up" | "down")
        {
            self.add_cursor_line(key.key == "up", cx);
            cx.stop_propagation();
            return;
        }
        if command && key.key == "d" && !shift {
            self.add_next_occurrence(cx);
            cx.stop_propagation();
            return;
        }
        if matches!(key.key.as_str(), "backspace" | "delete") && !self.extra_cursors.is_empty() {
            self.multi_erase(key.key == "delete", cx);
            cx.stop_propagation();
            return;
        }
        if !command
            && !shift
            && matches!(key.key.as_str(), "tab" | "enter")
            && self.try_emmet_expansion(cx)
        {
            cx.stop_propagation();
            return;
        }
        if !command && !alt && key.key == "tab" {
            self.tab_indent(shift, cx);
            cx.stop_propagation();
            return;
        }
        if !command && !self.extra_cursors.is_empty() {
            match key.key.as_str() {
                "enter" => {
                    self.multi_replace("\n", cx);
                    cx.stop_propagation();
                    return;
                }
                "tab" => {
                    self.multi_replace("  ", cx);
                    cx.stop_propagation();
                    return;
                }
                _ => {}
            }
        }
        if self.completion_open
            && matches!(
                key.key.as_str(),
                "left" | "right" | "home" | "end" | "pageup" | "pagedown"
            )
        {
            self.close_completion(cx);
        }
        if self.symbols_open
            && matches!(
                key.key.as_str(),
                "left" | "right" | "home" | "end" | "pageup" | "pagedown"
            )
        {
            self.close_symbols(cx);
        }
        if matches!(
            key.key.as_str(),
            "left" | "right" | "up" | "down" | "home" | "end" | "pageup" | "pagedown"
        ) || (command && matches!(key.key.as_str(), "a" | "v" | "x" | "z" | "y"))
        {
            self.clear_multi_cursor();
        }
        if command && key.key == "s" {
            cx.emit(SaveRequested);
            cx.stop_propagation();
            return;
        }
        match (key.key.as_str(), command) {
            ("a", true) => self.edit(|b| b.select_all(), cx),
            ("c" | "x", true) => {
                if let Some(text) = self
                    .read(|b| b.text()[b.selection()].to_owned())
                    .filter(|s| !s.is_empty())
                {
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                    if key.key == "x" {
                        self.edit(|b| b.insert(""), cx);
                    }
                }
            }
            ("v", true) => {
                if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                    self.edit(|b| b.insert(&text), cx);
                }
            }
            ("z", true) if shift => self.edit(TextBuffer::redo, cx),
            ("z", true) => self.edit(TextBuffer::undo, cx),
            ("y", true) => self.edit(TextBuffer::redo, cx),
            ("left" | "right", _) => self.edit(
                |b| {
                    if key.modifiers.platform {
                        b.line_edge(key.key == "right", false, shift);
                    } else {
                        b.horizontal(
                            key.key == "right",
                            shift,
                            key.modifiers.alt || key.modifiers.control,
                        );
                    }
                },
                cx,
            ),
            ("up" | "down", _) => {
                let down = key.key == "down";
                if command {
                    self.edit(|b| b.line_edge(down, true, shift), cx);
                } else {
                    let pos = self
                        .read(|b| b.caret())
                        .and_then(|index| self.position_at(index));
                    if let Some(pos) = pos {
                        let point = point(
                            pos.x,
                            pos.y
                                + px(if down {
                                    LINE_HEIGHT * 1.5
                                } else {
                                    -LINE_HEIGHT * 0.5
                                }),
                        );
                        if let Some(target) = self.index_at_painted(point) {
                            self.edit(|b| b.move_to(target, shift), cx);
                        } else {
                            // The target row is not painted (it is just below
                            // the viewport); a logical-line move and the
                            // reveal pass will bring it into view.
                            self.edit(|b| b.vertical(down, shift), cx);
                        }
                    } else {
                        self.edit(|b| b.vertical(down, shift), cx);
                    }
                }
            }
            ("home" | "end", _) => self.edit(|b| b.line_edge(key.key == "end", command, shift), cx),
            ("pageup" | "pagedown", _) => {
                let down = key.key == "pagedown";
                let height = self.bounds.map(|b| b.size.height).unwrap_or(px(400.));
                self.list.scroll_by(if down { height } else { -height });
                if let Some(pos) = self.read(|b| b.caret()).and_then(|i| self.position_at(i)) {
                    let target =
                        self.index_at(point(pos.x, pos.y + if down { height } else { -height }));
                    self.edit(|b| b.move_to(target, shift), cx);
                }
            }
            ("backspace" | "delete", _) => {
                let rel = self.key.rel.clone();
                self.edit(
                move |b| {
                    let forward = key.key == "delete";
                    if !forward
                        && !key.modifiers.platform
                        && !key.modifiers.alt
                        && !key.modifiers.control
                        && b.selection().is_empty()
                    {
                        let caret = b.selection().start;
                        let erase = {
                            let current = b.text();
                            auto_pair_erase(current, caret, auto_pair_policy(&rel).angle)
                        };
                        if let Some(range) = erase {
                            b.replace(range, "");
                            return;
                        }
                    }
                    if b.selection().is_empty() {
                        if key.modifiers.platform {
                            b.line_edge(forward, false, true);
                        } else if key.modifiers.alt || key.modifiers.control {
                            b.horizontal(forward, true, true);
                        }
                    }
                    if key.modifiers.platform || key.modifiers.alt || key.modifiers.control {
                        b.erase(forward);
                    } else {
                        b.erase_typed(forward);
                    }
                },
                cx,
            )
            }
            ("enter", false) => {
                let rel = self.key.rel.clone();
                self.edit(
                    move |b| {
                        let caret = b.selection().start;
                        let insertion = enter_indent(&rel, b.text(), caret).unwrap_or_else(|| {
                            let start = b.text()[..caret]
                                .rfind('\n')
                                .map(|i| i + 1)
                                .unwrap_or(0);
                            let indent = b.text()[start..caret]
                                .chars()
                                .take_while(|c| *c == ' ' || *c == '\t')
                                .collect::<String>();
                            format!("\n{indent}")
                        });
                        let blank_line = insertion.matches('\n').count() >= 2;
                        let last_line = insertion.rsplit('\n').next().unwrap_or("").len();
                        b.enter_typed(&insertion);
                        if blank_line {
                            b.move_to(caret + insertion.len() - 1 - last_line, false);
                        }
                    },
                    cx,
                )
            }
            ("tab", false) => self.edit(|b| b.insert("  "), cx),
            _ => return, // Printable text and composition belong to the OS handler.
        }
        if matches!(key.key.as_str(), "backspace" | "delete") {
            self.refresh_completion(cx);
        }
        cx.stop_propagation();
    }
    fn scroll_editor(
        &mut self,
        event: &ScrollWheelEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let native = self.list.logical_scroll_top();
        let native_pixels = self.list.offset_for_item(native.item_ix) + native.offset_in_item;
        let previous_pixels =
            self.list.offset_for_item(self.last_scroll_top.item_ix) + self.last_scroll_top.offset_in_item;
        let native_moved = native_pixels != previous_pixels;
        // Precise input (trackpads) and reduced motion scroll exactly like the
        // native list: the applied movement lands in the same frame.
        let immediate = matches!(event.delta, ScrollDelta::Pixels(_)) || cx.reduce_motion();
        let delta = if native_moved {
            if !immediate {
                // Discrete wheel ticks are eased; roll back the native step first.
                self.list.scroll_to(self.last_scroll_top);
            }
            f32::from(native_pixels - previous_pixels)
        } else {
            let delta = -f32::from(event.delta.pixel_delta(px(LINE_HEIGHT * 3.)).y);
            if delta == 0. {
                return;
            }
            if immediate {
                self.list.scroll_by(px(delta));
            }
            delta
        };
        if delta == 0. {
            return;
        }
        if immediate {
            cx.stop_propagation();
            return;
        }
        let now = cx.background_executor().now();
        if let Some(token) = self.wheel_motion.queue(px(delta), now) {
            Self::animate_editor_wheel(cx.weak_entity(), token, window);
        }
        cx.stop_propagation();
    }

    /// Discrete wheel ticks ease across native window frames, so motion lands on
    /// the same cadence as the display instead of a drifting background timer.
    fn animate_editor_wheel(owner: gpui::WeakEntity<Self>, token: std::rc::Rc<()>, window: &Window) {
        window.on_next_frame(move |window, cx| {
            let keep = owner
                .update(cx, |editor, cx| {
                    let now = cx.background_executor().now();
                    let Some(step) = editor.wheel_motion.advance(&token, now) else {
                        return false;
                    };
                    editor.list.scroll_by(step);
                    if editor.wheel_motion.is_running() {
                        Self::animate_editor_wheel(owner.clone(), token.clone(), window);
                    }
                    cx.notify();
                    true
                })
                .unwrap_or(false);
            let _ = keep;
        });
    }
}

impl gpui::EventEmitter<OpenSymbol> for CodeEditor {}

impl EntityInputHandler for CodeEditor {
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        actual: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        self.read(|b| {
            let range = b.byte_range(range);
            *actual = Some(b.utf16_range(range.clone()));
            b.text()[range].to_owned()
        })
    }
    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        self.read(|b| UTF16Selection {
            range: b.utf16_range(b.selection()),
            reversed: b.reversed(),
        })
    }
    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        self.read(|b| b.marked.clone().map(|r| b.utf16_range(r)))
            .flatten()
    }
    fn unmark_text(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.edit(TextBuffer::unmark, cx);
    }
    fn replace_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let refresh_completion = range.is_none();
        self.completion_generation = self.completion_generation.wrapping_add(1);
        if refresh_completion && !self.extra_cursors.is_empty() {
            self.multi_replace(text, cx);
            return;
        }
        let rel = self.key.rel.clone();
        let policy = auto_pair_policy(&rel);
        self.edit(
            move |b| {
                let typed_input = range.is_none();
                let range = range
                    .map(|r| b.byte_range(r))
                    .or(b.marked.clone())
                    .unwrap_or(b.selection());
                if typed_input && text.chars().count() == 1 {
                    let typed = text.chars().next().unwrap_or('\0');
                    let selection = b.selection();
                    if !selection.is_empty()
                        && let Some(close) = surround_close_for(typed, policy)
                    {
                        let selected = b.text()[selection.clone()].to_owned();
                        b.replace(selection.clone(), &format!("{typed}{selected}{close}"));
                        let start = selection.start + typed.len_utf8();
                        b.select(start, start + selected.len());
                        return;
                    }
                    let caret = b.selection().start;
                    if selection.is_empty()
                        && policy.html_tag
                        && matches!(typed, '=' | '"' | '\'')
                    {
                        let action = html_typing_action(typed, b.text(), caret);
                        match action {
                            HtmlTypingAction::AttributeEquals => {
                                b.insert("=\"\"");
                                b.move_to(caret + 2, false);
                            }
                            HtmlTypingAction::Pair(close) => {
                                b.insert(&format!("{typed}{close}"));
                                b.move_to(caret + typed.len_utf8(), false);
                            }
                            HtmlTypingAction::Skip => {
                                b.move_to(caret + typed.len_utf8(), false);
                            }
                            HtmlTypingAction::Plain => b.type_text(range, text),
                        }
                        return;
                    }
                    let action = {
                        let current = b.text();
                        if typed == '*' && comment_auto_close(&rel, current, caret) {
                            b.replace(range, "* */");
                            b.move_to(caret + 1, false);
                            return;
                        }
                        let (inside_string, inside_comment) = pair_context(current, caret);
                        auto_pair_action(
                            typed,
                            current,
                            caret,
                            policy,
                            inside_string,
                            inside_comment,
                        )
                    };
                    match action {
                        Some(PairAction::Insert(close)) => {
                            b.insert(&format!("{typed}{close}"));
                            b.move_to(caret + typed.len_utf8(), false);
                        }
                        Some(PairAction::Skip) => {
                            b.move_to(caret + typed.len_utf8(), false);
                        }
                        None => b.type_text(range, text),
                    }
                } else {
                    b.type_text(range, text);
                }
            },
            cx,
        );
        if refresh_completion {
            self.refresh_completion(cx);
            self.schedule_quick_suggestion(window, cx);
        }
    }
    fn replace_and_mark_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        text: &str,
        selection: Option<Range<usize>>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.clear_multi_cursor();
        self.edit(
            |b| {
                let range = range
                    .map(|r| b.byte_range(r))
                    .or(b.marked.clone())
                    .unwrap_or(b.selection());
                b.mark(range, text, selection);
            },
            cx,
        );
    }
    fn bounds_for_range(
        &mut self,
        range: Range<usize>,
        _: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let range = self.read(|b| b.byte_range(range))?;
        let start = self.position_at(range.start)?;
        let end = self.position_at(range.end).unwrap_or(start);
        Some(Bounds::new(
            start,
            size(
                if start.y == end.y {
                    (end.x - start.x).max(px(1.))
                } else {
                    px(1.)
                },
                px(LINE_HEIGHT),
            ),
        ))
    }
    fn character_index_for_point(
        &mut self,
        point: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        let index = self.index_at(point);
        self.read(|b| b.to_utf16(index))
    }
}

/// Map a document path to the tokenizer Source's editor would use for it.
/// Mirrors `languageForPath` in the reference `monaco.ts`, resolved against the
/// tokenizers this crate actually implements; unknown paths stay plain.
pub(super) fn editor_language(rel: &str) -> Option<&'static str> {
    let base = rel.rsplit('/').next().unwrap_or(rel).to_ascii_lowercase();
    if base == "dockerfile" {
        return Some("dockerfile");
    }
    let extension = base.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    Some(match extension.as_str() {
        "ts" | "tsx" | "mts" | "cts" => "typescript",
        "js" | "jsx" | "mjs" | "cjs" => "javascript",
        "json" | "jsonc" => "json",
        "css" => "css",
        "scss" | "sass" | "less" => "sass",
        "html" | "htm" | "vue" | "svelte" => "html",
        "md" | "markdown" => "markdown",
        "py" => "python",
        "rb" => "ruby",
        "go" => "go",
        "rs" => "rust",
        "java" => "java",
        "c" | "h" => "c",
        "cpp" | "cc" | "hpp" => "cpp",
        "cs" => "csharp",
        "php" => "php",
        "swift" => "swift",
        "kt" | "kts" => "kotlin",
        "sh" | "bash" | "zsh" | "fish" => "bash",
        "yml" | "yaml" => "yaml",
        "toml" => "toml",
        "ini" => "ini",
        "xml" => "html",
        "sql" => "sql",
        "graphql" => "graphql",
        "diff" => "diff",
        "lua" => "lua",
        "r" => "r",
        "scala" => "scala",
        "dart" => "dart",
        "ex" | "exs" => "elixir",
        "hs" => "haskell",
        "clj" => "clojure",
        "jl" => "julia",
        "ml" | "mli" => "ocaml",
        "erl" => "erlang",
        "elm" => "elm",
        "zig" => "zig",
        "proto" => "protobuf",
        _ => return None,
    })
}

/// Build gap-free glyph runs for one display line: bracket colorization wins,
/// then syntax token colors, then the theme's plain text color.
fn line_text_runs(
    text_len: usize,
    mapping: &[(usize, usize)],
    start: usize,
    end: usize,
    brackets: &[(Range<usize>, usize)],
    spans: &[crate::syntax::Span],
    theme: &Theme,
) -> Vec<(usize, usize, gpui::Rgba)> {
    let display_of = |local: usize| -> usize {
        mapping
            .iter()
            .find(|(_, source)| *source >= local)
            .map(|(display, _)| *display)
            .unwrap_or(text_len)
    };
    let mut bounds = vec![0usize];
    let bracket_runs = bracket_display_runs(text_len, mapping, start, end, brackets);
    for (offset, len, depth) in &bracket_runs {
        if depth.is_some() {
            bounds.push(*offset);
            bounds.push((offset + len).min(text_len));
        }
    }
    for span in spans {
        if span.end <= start || span.start >= end {
            continue;
        }
        let from = span.start.max(start) - start;
        let to = span.end.min(end) - start;
        let from = display_of(from).min(text_len);
        let to = display_of(to).min(text_len);
        if from < to {
            bounds.push(from);
            bounds.push(to);
        }
    }
    bounds.push(text_len);
    bounds.sort_unstable();
    bounds.dedup();
    let color_at = |position: usize| -> gpui::Rgba {
        if let Some((_, _, Some(depth))) = bracket_runs
            .iter()
            .find(|(offset, len, depth)| depth.is_some() && position >= *offset && position < offset + len)
        {
            return bracket_color(*depth);
        }
        for span in spans {
            if span.end <= start || span.start >= end {
                continue;
            }
            let from = display_of(span.start.max(start) - start);
            let to = display_of(span.end.min(end) - start);
            if position >= from && position < to {
                return crate::syntax::color(span.token, theme);
            }
        }
        theme.text
    };
    let mut runs: Vec<(usize, usize, gpui::Rgba)> = Vec::new();
    for pair in bounds.windows(2) {
        let (from, to) = (pair[0], pair[1]);
        if to <= from {
            continue;
        }
        let color = color_at(from);
        match runs.last_mut() {
            Some((offset, len, last)) if *last == color && *offset + *len == from => {
                *len += to - from;
            }
            _ => runs.push((from, to - from, color)),
        }
    }
    runs
}

/// Slice gap-free styled runs to the byte range one visual row carries. The
/// shaper expects runs that cover exactly the text it is given, so a partial
/// row would otherwise log and drop styling.
fn row_runs(runs: &[TextRun], start: usize, end: usize, fallback: &TextRun) -> Vec<TextRun> {
    let mut sliced = Vec::with_capacity(runs.len().min(8));
    let mut cursor = 0usize;
    for run in runs {
        let run_end = cursor + run.len;
        let from = cursor.max(start);
        let to = run_end.min(end);
        if from < to {
            let mut run = run.clone();
            run.len = to - from;
            sliced.push(run);
        }
        cursor = run_end;
    }
    let covered = sliced.iter().map(|run| run.len).sum::<usize>();
    if covered != end.saturating_sub(start) {
        let mut run = fallback.clone();
        run.len = end.saturating_sub(start);
        return vec![run];
    }
    sliced
}

/// Identity of the text and style a cached row was shaped from. A line's rows
/// are reusable only while its own bytes, fonts and decoration colors are
/// unchanged, so the key is content-addressed rather than revision-based: a
/// placeholder frame before a document loads cannot leave rows behind, and an
/// edit on another line never invalidates this one.
fn shaped_line_key(text: &str, runs: &[TextRun]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut hasher);
    for run in runs {
        run.len.hash(&mut hasher);
        run.font.family.as_ref().hash(&mut hasher);
        for channel in [run.color.h, run.color.s, run.color.l, run.color.a] {
            channel.to_bits().hash(&mut hasher);
        }
    }
    hasher.finish()
}

/// Wrapping column and hanging indent for one logical line.
///
/// The indent is taken out of the wrap column: continuation rows are painted at
/// that indent, so shaping every row to the narrower column keeps each row's
/// right edge at the wrap column instead of letting indented text run past the
/// pane and get clipped. Row 0 therefore wraps a little earlier than it
/// strictly could; that is what VS Code does with `wrappingIndent: "same"`.
///
/// Tabs are already expanded to spaces by the display text, so the indent is a
/// plain prefix. The indent is capped at four fifths of the pane so a
/// pathological indentation cannot collapse the column to one glyph per row;
/// `hanging + column` never exceeds the pane's wrap width either way.
fn wrap_metrics(
    text: &str,
    wrap_width: Pixels,
    font_size: Pixels,
    text_system: &WindowTextSystem,
    run: &TextRun,
) -> (Pixels, Pixels) {
    let indent = text
        .bytes()
        .take_while(|byte| *byte == b' ' || *byte == b'\t')
        .count();
    if indent == 0 {
        return (wrap_width, px(0.));
    }
    let mut run = run.clone();
    run.len = indent;
    let measured = text_system
        .shape_line(SharedString::new(&text[..indent]), font_size, &[run], None)
        .width();
    let hanging = measured.min(wrap_width * 0.8);
    ((wrap_width - hanging).max(px(1.)), hanging)
}

/// Split one logical line's shaped text into the visual rows implied by
/// `wrap_boundaries`, shaping each row on its own byte range. The first row
/// keeps the text origin; every continuation row starts at the logical line's
/// leading indentation, exactly like VS Code's default `wrappingIndent`.
fn shape_visual_rows(
    text: &SharedString,
    runs: &[TextRun],
    fallback: &TextRun,
    wrap_width: Pixels,
    hanging: Pixels,
    text_system: &WindowTextSystem,
    font_size: Pixels,
) -> CachedLineRows {
    let whole = text_system
        .shape_text(text.clone(), font_size, runs, Some(wrap_width), None)
        .unwrap_or_default()
        .into_iter()
        .next()
        .unwrap_or_default();
    let len = text.len();
    let mut starts = Vec::with_capacity(whole.wrap_boundaries.len() + 2);
    starts.push(0usize);
    for boundary in &whole.wrap_boundaries {
        let Some(run) = whole.runs().get(boundary.run_ix) else {
            continue;
        };
        let Some(glyph) = run.glyphs.get(boundary.glyph_ix) else {
            continue;
        };
        let index = glyph.index.min(len);
        if index > *starts.last().unwrap() {
            starts.push(index);
        }
    }
    if *starts.last().unwrap() < len {
        starts.push(len);
    }
    let mut rows = Vec::with_capacity(starts.len().saturating_sub(1));
    for (index, pair) in starts.windows(2).enumerate() {
        let (start, end) = (pair[0], pair[1]);
        let row_text = SharedString::new(&text[start..end]);
        let row_runs = row_runs(runs, start, end, fallback);
        let layout = text_system
            .shape_text(row_text, font_size, &row_runs, None, None)
            .unwrap_or_default()
            .into_iter()
            .next()
            .unwrap_or_default();
        rows.push(CachedRow {
            start,
            end,
            x: if index == 0 { px(0.) } else { hanging },
            layout: Arc::new(layout),
        });
    }
    if rows.is_empty() {
        // An empty line still owns one (empty) row so caret placement and
        // hit-testing never index into an empty vector.
        let layout = text_system
            .shape_text(
                text.clone(),
                font_size,
                std::slice::from_ref(fallback),
                None,
                None,
            )
            .unwrap_or_default()
            .into_iter()
            .next()
            .unwrap_or_default();
        rows.push(CachedRow {
            start: 0,
            end: 0,
            x: px(0.),
            layout: Arc::new(layout),
        });
    }
    CachedLineRows {
        whole: Arc::new(whole),
        rows,
    }
}

/// Per-line caches keyed by logical line index.
type LineSpans = std::sync::Arc<Vec<std::sync::Arc<Vec<crate::syntax::Span>>>>;
type LineBracketColors = std::sync::Arc<Vec<std::sync::Arc<Vec<(Range<usize>, usize)>>>>;

struct CodeLine {
    index: usize,
    editor: Entity<CodeEditor>,
    text: SharedString,
    start: usize,
    mapping: Vec<(usize, usize)>,
    end: usize,
}
impl IntoElement for CodeLine {
    type Element = Self;
    fn into_element(self) -> Self {
        self
    }
}
impl Element for CodeLine {
    type RequestLayoutState = ();
    type PrepaintState = PaintedLine;
    fn id(&self) -> Option<ElementId> {
        None
    }
    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }
    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        _: &mut App,
    ) -> (LayoutId, ()) {
        let text = self.text.clone();
        let style = window.text_style();
        let run = style.to_run(text.len());
        let font_size = style.font_size.to_pixels(window.rem_size());
        let id =
            window.request_measured_layout(Style::default(), move |known, available, window, _| {
                let width = known
                    .width
                    .or(match available.width {
                        AvailableSpace::Definite(w) => Some(w),
                        _ => None,
                    })
                    .unwrap_or(px(400.));
                let (wrap_width, _) = wrap_metrics(
                    &text,
                    (width - px(12.)).max(px(1.)),
                    font_size,
                    window.text_system(),
                    &run,
                );
                let shaped = window
                    .text_system()
                    .shape_text(
                        text.clone(),
                        font_size,
                        std::slice::from_ref(&run),
                        Some(wrap_width),
                        None,
                    )
                    .unwrap_or_default();
                let height = shaped
                    .first()
                    .map(|l| l.size(px(LINE_HEIGHT)).height)
                    .unwrap_or(px(LINE_HEIGHT));
                size(width, height.max(px(LINE_HEIGHT)))
            });
        (id, ())
    }
    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) -> PaintedLine {
        let style = window.text_style();
        let theme = Theme::default();
        let (colors, syntax) = {
            let editor = self.editor.read(cx);
            (
                editor
                    .bracket_lines
                    .get(self.index)
                    .cloned()
                    .unwrap_or_default(),
                editor
                    .syntax_lines
                    .get(self.index)
                    .cloned()
                    .unwrap_or_default(),
            )
        };
        let segments = line_text_runs(
            self.text.len(),
            &self.mapping,
            self.start,
            self.end,
            &colors,
            &syntax,
            &theme,
        );
        let mut runs = Vec::new();
        for (_, len, color) in &segments {
            if *len == 0 {
                continue;
            }
            let mut run = style.to_run(*len);
            run.color = (*color).into();
            runs.push(run);
        }
        if runs.is_empty() {
            let mut run = style.to_run(self.text.len());
            run.color = theme.text.into();
            runs.push(run);
        }
        #[cfg(test)]
        {
            let painted_colors = segments.iter().map(|(_, _, color)| *color).collect::<Vec<_>>();
            self.editor.update(cx, |editor, _| {
                editor.last_painted_runs.extend(painted_colors);
            });
        }
        let font_size = style.font_size.to_pixels(window.rem_size());
        // The pane's wrap column. Each line narrows it by its own indentation
        // inside `visual_rows`, so the cache key stays pane-wide.
        let wrap_width = (bounds.size.width - px(12.)).max(px(1.));
        // One styled run covering the whole line is the fallback for text
        // whose run slicing loses coverage; it keeps the shaper silent.
        let mut fallback = style.to_run(self.text.len());
        fallback.color = theme.text.into();
        let text_system = window.text_system().clone();
        let (layout, rows) = {
            let editor = self.editor.read(cx);
            let key = RowCacheKey {
                wrap_width: f32::from(wrap_width).to_bits(),
                font_size: f32::from(font_size).to_bits(),
            };
            let rows = editor.visual_rows(
                self.index,
                &self.text,
                &runs,
                &fallback,
                key,
                wrap_width,
                &text_system,
                font_size,
            );
            (rows.whole.clone(), rows)
        };

        #[cfg(test)]
        let origin = bounds.origin + self.editor.read(cx).test_origin;
        #[cfg(not(test))]
        let origin = bounds.origin;

        let rows = rows
            .rows
            .iter()
            .enumerate()
            .map(|(index, row)| PaintedRow {
                start: row.start,
                end: row.end,
                origin: point(
                    origin.x + row.x,
                    origin.y + px(LINE_HEIGHT) * index as f32,
                ),
                layout: row.layout.clone(),
            })
            .collect();

        PaintedLine {
            start: self.start,
            end: self.end,
            origin,
            layout,
            rows,
            mapping: self.mapping.clone(),
        }
    }
    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _: &mut (),
        line: &mut PaintedLine,
        window: &mut Window,
        cx: &mut App,
    ) {
        let editor = self.editor.read(cx);
        let focus = editor.focus.clone();
        let state = editor.read(|b| {
            (
                b.selection(),
                b.caret(),
                b.marked.clone(),
                editor.extra_cursors.clone(),
                editor.occurrences.clone(),
                editor.brackets.clone(),
                editor.caret.read(cx).opacity(),
            )
        });
        let theme = Theme::default();
        // VS Code's active bracket-pair guide: one rule at the opening tag's
        // `<` column. It starts on the line *below* the opening tag — the tag's
        // own row has no segment — and runs down to the closing tag, where the
        // last segment stops at the tag rather than the row's bottom. Painting
        // the opening row made the rule read as one line too early, and a full
        // closing row made it read as one line too late.
        let active_guide = editor
            .active_bracket_guide
            .as_ref()
            .filter(|guide| {
                guide.open_line < guide.close_line
                    && guide.open_line < self.index
                    && self.index <= guide.close_line
            });
        if let Some(guide) = active_guide {
            let measured_col = line
                .mapping
                .iter()
                .find(|(_, source)| *source >= guide.open_col)
                .map(|(display, _)| *display);
            let x = match guide.x.get() {
                Some(x) => x,
                None => {
                    let x = match measured_col {
                        Some(display_col) => {
                            line.layout.unwrapped_layout.x_for_index(display_col)
                        }
                        // No glyph at or past the guide column on this line.
                        // Measure the column itself instead of falling back to
                        // the line's (zero) width.
                        None => measure_columns(guide.open_col, window),
                    };
                    if measured_col.is_some() || self.index == guide.open_line {
                        guide.x.set(Some(x));
                    }
                    x
                }
            };
            // The rule spans every visual row of a wrapped container line, so
            // a wrapped opening tag keeps one continuous guide instead of a
            // stub on its first row only. On the closing tag's line it stops at
            // the tag's own row centre: VS Code's guide ends at the closing
            // bracket, not at the bottom of that row (which reads as one line
            // past the tag).
            let height = if self.index == guide.close_line {
                px(LINE_HEIGHT / 2.0)
            } else {
                px(LINE_HEIGHT) * line.rows.len().max(1) as f32
            };
            window.paint_quad(fill(
                Bounds::new(line.origin + point(x, px(0.)), size(px(1.), height)),
                theme.faint.opacity(0.6),
            ));
            #[cfg(test)]
            editor.painted_guides.borrow_mut().push(PaintedBracketGuide {
                line: self.index,
                column: guide.open_col,
                x: f32::from(x),
                rows: line.rows.len(),
                height: f32::from(height),
            });
        }
        if let Some((selection, caret, marked, extras, occurrences, brackets, caret_opacity)) = state {
            for row in &line.rows {
                let source_start = line.source_index(row.start);
                let source_end = line.source_index(row.end);
                let first = editor
                    .find_matches
                    .ranges
                    .partition_point(|range| range.end <= source_start);
                for found in editor.find_matches.ranges[first..]
                    .iter()
                    .take_while(|range| range.start < source_end)
                {
                    paint_row_range(window, line, row, found, theme.accent.opacity(0.22));
                }
                for bracket in &brackets {
                    paint_row_range(window, line, row, bracket, theme.accent.opacity(0.24));
                }
                for occurrence in &occurrences {
                    paint_row_range(window, line, row, occurrence, theme.accent.opacity(0.13));
                }
                paint_row_range(window, line, row, &selection, editor_selection_fill(&theme));
                for extra in &extras {
                    paint_row_range(window, line, row, extra, editor_selection_fill(&theme));
                }
            }
            if let Some(marked) = marked {
                // The IME underline follows each row's own origin, so marked
                // text on a continuation row sits at the hanging indent.
                for row in &line.rows {
                    let Some((left, right)) = line.range_on_row(row, &marked) else {
                        continue;
                    };
                    window.paint_quad(fill(
                        Bounds::new(
                            point(left, row.origin.y + px(LINE_HEIGHT - 1.)),
                            size((right - left).max(px(2.)), px(1.)),
                        ),
                        theme.text,
                    ));
                }
            }
            // Rows paint their own shaped text at their own origin, so a
            // continuation row starts at the line's indentation and never at
            // column zero of the pane.
            #[cfg(test)]
            let painted_rows = editor.painted_rows.clone();
            for row in &line.rows {
                #[cfg(test)]
                painted_rows.borrow_mut().push(PaintedTextRow {
                    line: self.index,
                    start: row.start,
                    x: f32::from(row.origin.x),
                    y: f32::from(row.origin.y),
                });
                let _ = row.layout.paint(
                    row.origin,
                    px(LINE_HEIGHT),
                    TextAlign::Left,
                    None,
                    window,
                    cx,
                );
            }
            // Colour swatches are inline elements: this line's display text
            // already carries a reserved placeholder run before each literal,
            // so the square sits in its own space and the value starts after
            // it. Nothing is shrunk or overlaid on the text before the literal.
            // Geometry is recorded here for the next mouse-down hit test.
            let editor = self.editor.read(cx);
            let style = window.text_style();
            let font_size = style.font_size.to_pixels(window.rem_size());
            let mut swatches = editor.color_swatches.borrow_mut();
            for literal in &editor.color_literals {
                if literal.range.start < self.start || literal.range.start >= self.end {
                    continue;
                }
                let Some(reserved) = line.placeholder(literal.range.start) else {
                    continue;
                };
                let Some(row) = line.rows.get(line.row_index_for_display(reserved.start)) else {
                    continue;
                };
                // A placeholder is a short space run, so it normally sits whole
                // inside one wrapped row; clip defensively if a break split it.
                let from = reserved.start.max(row.start) - row.start;
                let to = reserved.end.min(row.end).saturating_sub(row.start);
                if to <= from {
                    continue;
                }
                let layout = &row.layout.unwrapped_layout;
                let left = row.origin.x + layout.x_for_index(from);
                let span = (layout.x_for_index(to) - layout.x_for_index(from)).max(px(0.));
                // Exactly `0.8em`, centred in the reserved run whose total is
                // `1.2em`; the remaining `0.2em` on each side is the margin.
                let square = (font_size * SWATCH_SIZE_EM).min(span);
                let top = row.origin.y + px((LINE_HEIGHT - f32::from(square)) * 0.5);
                let bounds = Bounds::new(
                    point(left + (span - square) * 0.5, top),
                    gpui::size(square, square),
                );
                paint_color_swatch(window, bounds, literal.value, &theme);
                swatches.push(ColorSwatch {
                    range: literal.range.clone(),
                    bounds,
                    #[cfg(test)]
                    reserved: Bounds::new(
                        point(left, row.origin.y),
                        gpui::size(span, px(LINE_HEIGHT)),
                    ),
                    #[cfg(test)]
                    font_size,
                    #[cfg(test)]
                    border: SWATCH_BORDER,
                    #[cfg(test)]
                    radius: SWATCH_RADIUS,
                });
            }
            drop(swatches);
            if focus.is_focused(window) && caret_opacity > 0.01 {
                let primary = selection.is_empty().then_some(caret);
                for caret in primary.into_iter().chain(
                    extras
                        .iter()
                        .filter(|range| range.is_empty())
                        .map(|range| range.start),
                ) {
                    if caret < line.start || caret > line.end {
                        continue;
                    }
                    if let Some(position) = line.position(line.display_index(caret)) {
                        window.paint_quad(fill(
                            Bounds::new(position, size(px(1.), px(LINE_HEIGHT))),
                            theme.text.opacity(caret_opacity),
                        ));
                    }
                }
            }
        }
        let painted = self.editor.read(cx).painted.clone();
        painted.borrow_mut().insert(self.index, line.clone());
    }
}
/// Paint the part of `range` that falls on one visual row, at that row's own
/// origin. A range spanning a soft wrap paints one segment per row.
fn paint_row_range(
    window: &mut Window,
    line: &PaintedLine,
    row: &PaintedRow,
    range: &Range<usize>,
    color: gpui::Rgba,
) {
    let Some((left, right)) = line.range_on_row(row, range) else {
        return;
    };
    window.paint_quad(fill(
        Bounds::new(
            point(left, row.origin.y),
            size((right - left).max(px(1.)), px(LINE_HEIGHT)),
        ),
        color,
    ));
}

/// Move a stored caret/anchor offset across a replacement of `range` with
/// `new_length` bytes. Offsets that were outside stay outside.
fn shift_color_offset(offset: usize, range: &Range<usize>, new_length: usize) -> usize {
    if offset <= range.start {
        offset
    } else if offset >= range.end {
        offset - range.end + range.start + new_length
    } else {
        range.start + new_length
    }
}

/// True when a point is inside the swatch's rounded silhouette. Used to skip
/// checkerboard cells that would poke past the rounded corners.
fn swatch_cell_visible(center_x: f32, center_y: f32, size: f32, radius: f32) -> bool {
    let half = size / 2.0;
    let dx = ((center_x - half).abs() - (half - radius)).max(0.0);
    let dy = ((center_y - half).abs() - (half - radius)).max(0.0);
    dx * dx + dy * dy <= radius * radius
}

/// Paint a VS Code-style inline colour swatch: a `0.8em` square with a `1px`
/// border and a `1px` corner radius. Translucent colours get a checkerboard
/// underneath, clipped to the square. The value text was already shifted right
/// by the reserved placeholder run, so nothing is painted over.
fn paint_color_swatch(
    window: &mut Window,
    bounds: Bounds<Pixels>,
    color: ColorValue,
    theme: &Theme,
) {
    let radius = px(SWATCH_RADIUS);
    if color.alpha < 0.999 {
        window.paint_quad(fill(bounds, theme.inset).corner_radii(radius));
        let swatch_size = f32::from(bounds.size.width);
        let cells = (swatch_size / SWATCH_CHECKER_CELL).ceil() as usize;
        for row in 0..cells {
            for column in 0..cells {
                if (row + column) % 2 == 0 {
                    continue;
                }
                let x = column as f32 * SWATCH_CHECKER_CELL;
                let y = row as f32 * SWATCH_CHECKER_CELL;
                let cell_width = (swatch_size - x).min(SWATCH_CHECKER_CELL);
                let cell_height = (swatch_size - y).min(SWATCH_CHECKER_CELL);
                if !swatch_cell_visible(
                    x + cell_width / 2.0,
                    y + cell_height / 2.0,
                    swatch_size,
                    SWATCH_RADIUS,
                ) {
                    continue;
                }
                window.paint_quad(fill(
                    Bounds::new(
                        bounds.origin + point(px(x), px(y)),
                        size(px(cell_width), px(cell_height)),
                    ),
                    theme.border_soft,
                ));
            }
        }
    }
    window.paint_quad(fill(bounds, color.to_rgba()).corner_radii(radius));
    window.paint_quad(
        outline(bounds, theme.border, BorderStyle::Solid)
            .border_widths(px(SWATCH_BORDER))
            .corner_radii(radius),
    );
}

const BRACKET_COLORS: [u32; 3] = [0xffd700, 0xda70d6, 0x179fff];

/// Source's Monaco appearance maps both `editor.lineHighlightBackground` and
/// `editor.selectionBackground` to the active profile's `selected` color.
fn editor_selection_fill(theme: &Theme) -> gpui::Rgba {
    theme.selected
}

fn bracket_color(depth: usize) -> gpui::Rgba {
    gpui::rgb(BRACKET_COLORS[depth % BRACKET_COLORS.len()])
}

/// Split a single display line into default/colored runs. Bracket spans are
/// source-order byte ranges from `brackets::colorized`; tabs in the display
/// text are already expanded, so spans map through the line's source mapping.
fn bracket_display_runs(
    text_len: usize,
    mapping: &[(usize, usize)],
    start: usize,
    end: usize,
    colors: &[(Range<usize>, usize)],
) -> Vec<(usize, usize, Option<usize>)> {
    let mut segments = Vec::new();
    let mut cursor = 0usize;
    for (range, depth) in colors {
        paint_probe::note_bracket_scan();
        if range.start < start || range.start >= end {
            continue;
        }
        let local = range.start - start;
        let Some(display) = mapping
            .iter()
            .find(|(_, source)| *source >= local)
            .map(|(display, _)| *display)
        else {
            continue;
        };
        let end = display + 1;
        if end > text_len || display < cursor {
            continue;
        }
        if display > cursor {
            segments.push((cursor, display - cursor, None));
        }
        segments.push((display, 1, Some(*depth)));
        cursor = end;
    }
    if cursor < text_len {
        segments.push((cursor, text_len - cursor, None));
    }
    segments
}

/// Character class a double-click that starts on `c` expands over. Newlines
/// never join a run, so no double-click selection crosses a line break.
fn double_click_class(c: char) -> u8 {
    if c == '\n' || c == '\r' {
        0
    } else if c.is_whitespace() {
        1
    } else if c.is_alphanumeric() || c == '_' {
        2
    } else {
        3
    }
}

/// The range a double-click at `index` selects: the word, the contiguous
/// whitespace run, or the punctuation run under the pointer, matching
/// Monaco's word helper. Runs never cross a newline, and every offset is
/// snapped to a char boundary so non-ASCII text cannot split a character.
fn double_click_range(text: &str, index: usize) -> Range<usize> {
    let mut index = index.min(text.len());
    while !text.is_char_boundary(index) {
        index -= 1;
    }
    // At the end of a line (or on its newline) measure from the line's last
    // character, so a double-click past the final glyph still selects text.
    let mut anchor = index;
    if anchor == text.len() || matches!(text[anchor..].chars().next(), Some('\n' | '\r')) {
        let Some(prev) = text[..anchor].chars().next_back() else {
            return index..index;
        };
        if prev == '\n' || prev == '\r' {
            return index..index;
        }
        anchor -= prev.len_utf8();
    }
    let ch = text[anchor..].chars().next().expect("anchored on a char");
    let class = double_click_class(ch);
    let same = |c: char| double_click_class(c) == class;
    let mut start = anchor;
    for (offset, c) in text[..anchor].char_indices().rev() {
        if !same(c) {
            break;
        }
        start = offset;
    }
    let tail = anchor + ch.len_utf8();
    let mut end = tail;
    for (offset, c) in text[tail..].char_indices() {
        if !same(c) {
            break;
        }
        end = tail + offset + c.len_utf8();
    }
    start..end
}

/// Display text for one logical line and its display→source map.
///
/// Tabs expand to spaces, and every colour literal that starts on the line is
/// preceded by `placeholder`: an inline run of spaces wide enough for the
/// swatch square plus its margins. Each placeholder display index maps to the
/// literal's source offset, so a caret anywhere in the run resolves to the
/// start of the literal, and the reserved width shifts the value text right
/// without ever covering what precedes it.
///
/// The placeholder exists only in the display text. Copy, save, find, folding
/// and formatting all read the source buffer through the editor's own
/// offsets, so it can never leak into them.
fn display_line(
    text: &str,
    base: usize,
    literals: &[Range<usize>],
    placeholder: &str,
) -> (SharedString, Vec<(usize, usize)>) {
    let mut display = String::with_capacity(text.len() + literals.len() * placeholder.len());
    let mut mapping = Vec::with_capacity(display.capacity() + 1);
    let mut column = 0;
    for (source, c) in text.char_indices() {
        if literals.iter().any(|range| range.start == base + source) {
            for _ in 0..placeholder.len() {
                mapping.push((display.len(), source));
                display.push(' ');
            }
            column += placeholder.len();
        }
        if c == '\t' {
            let spaces = 2 - column % 2;
            for _ in 0..spaces {
                mapping.push((display.len(), source));
                display.push(' ');
            }
            column += spaces;
        } else {
            mapping.push((display.len(), source));
            display.push(c);
            column += 1;
        }
    }
    mapping.push((display.len(), text.len()));
    (display.into(), mapping)
}

/// Expand tabs only. Used by layout tests and plain text measurement, where no
/// colour decorations are involved.
#[cfg(test)]
fn expand_tabs(text: &str) -> (SharedString, Vec<(usize, usize)>) {
    display_line(text, 0, &[], "")
}

/// Inline run reserved for one colour swatch: the `0.8em` square plus both
/// `0.2em` margins, rounded up to whole spaces. The advance comes from the
/// text system at the code font size, so the reservation scales with the font
/// and is never a magic pixel width.
fn swatch_placeholder(
    font_size: Pixels,
    text_system: &WindowTextSystem,
    run: &TextRun,
) -> String {
    let reserved = font_size * (SWATCH_SIZE_EM + SWATCH_MARGIN_EM * 2.0);
    let advance = text_system
        .shape_line(" ".into(), font_size, std::slice::from_ref(run), None)
        .width();
    let columns = if advance > px(0.) {
        // The ratio is exact for the usual monospace `0.6em` space, so absorb
        // float noise before rounding up instead of reserving a whole extra
        // space.
        ((reserved / advance - 0.001).ceil() as usize).max(1)
    } else {
        2
    };
    " ".repeat(columns)
}
impl Render for CodeEditor {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.last_painted_runs.clear();
        #[cfg(test)]
        self.painted_guides.borrow_mut().clear();
        #[cfg(test)]
        self.painted_rows.borrow_mut().clear();
        if self.blur_subscription.is_none() {
            self.blur_subscription = Some(cx.on_blur(&self.focus, window, |editor, _, cx| {
                editor.k_chord = false;
                editor.edit(TextBuffer::break_undo_group, cx)
            }));
        }
        if std::mem::take(&mut self.color_restore_focus) {
            let focus = self.focus.clone();
            let closed_focus = self.color_closed_focus.take();
            window.defer(cx, move |window, cx| {
                // Only reclaim focus when the popup's own handle went away; a
                // click that landed on another control must keep it.
                let current = window.focused(cx);
                if current.is_none() || current == closed_focus {
                    window.focus(&focus, cx);
                }
            });
        }
        let focused = self.focus.is_focused(window) && window.is_window_active();
        self.caret.update(cx, |caret, cx| caret.update_state(focused, cx));
        self.last_scroll_top = self.list.logical_scroll_top();
        self.sync_lines();
        // An edit the picker did not make (external reload, another view on
        // the same buffer) commits and closes the popup.
        self.reconcile_color_picker(cx);
        self.refresh_find();
        let (revision, caret, selection_empty) = self
            .read(|buffer| {
                (
                    buffer.revision(),
                    buffer.caret(),
                    buffer.selection().is_empty(),
                )
            })
            .unwrap_or((0, 0, true));
        if self.occurrences_key != Some((revision, caret, selection_empty)) {
            self.occurrences = if selection_empty {
                self.read(|buffer| {
                    crate::highlights::word_occurrences(
                        buffer.text(),
                        buffer.caret(),
                        crate::highlights::MAX_OCCURRENCES,
                    )
                })
                .unwrap_or_default()
            } else {
                Vec::new()
            };
            self.occurrences_key = Some((revision, caret, selection_empty));
            note_text_scan();
        }
        if self.brackets_key != Some((revision, caret)) {
            self.brackets = self
                .read(|buffer| {
                    crate::brackets::matching_pair(buffer.text(), buffer.caret())
                        .map(|(open, close)| vec![open, close])
                        .unwrap_or_default()
                })
                .unwrap_or_default();
            self.brackets_key = Some((revision, caret));
            note_text_scan();
        }
        if self.active_bracket_key != Some((revision, caret)) {
            self.active_bracket_guide = if is_markup_document(&self.key.rel) {
                self.read(|buffer| active_element_guide(buffer.text(), buffer.caret()))
                    .flatten()
            } else {
                None
            };
            self.active_bracket_key = Some((revision, caret));
            #[cfg(test)]
            {
                self.active_guide_scan_count += 1;
            }
        }
        let find_panel = self.find_open.then(|| self.render_find(cx));
        let goto_panel = self.goto_open.then(|| self.render_goto_line(cx));
        let palette_panel = self.palette_open.then(|| self.render_palette(cx));
        let context_menu = self.render_context_menu(window, cx);
        let completion = self.completion_open.then(|| self.render_completion(cx));
        let symbols_panel = self.symbols_open.then(|| self.render_symbols(cx));
        let workspace_symbols_panel = self
            .workspace_symbols_open
            .then(|| self.render_workspace_symbols(cx));
        let code_actions_panel = self.code_actions_open.then(|| self.render_code_actions(cx));
        let rename_panel = self.rename_open.then(|| self.render_rename(cx));
        let hover_panel = self.hover_popup.as_ref().map(|(hover, position)| {
            let theme = Theme::default();
            div()
                .id("editor-hover")
                .debug_selector(|| "editor-hover".into())
                .role(Role::Label)
                .aria_label(SharedString::from(format!(
                    "{}: {}",
                    hover.word, hover.detail
                )))
                .absolute()
                .left(position.x + px(12.))
                .top(position.y + px(18.))
                .max_w(px(360.))
                .p(px(8.))
                .rounded(px(6.))
                .border_1()
                .border_color(theme.border_strong)
                .bg(theme.panel)
                .shadow(vec![gpui::BoxShadow {
                    inset: false,
                    offset: point(px(0.), px(4.)),
                    blur_radius: px(12.),
                    spread_radius: px(0.),
                    color: theme::rgba(0, 0, 0, 0.22).into(),
                }])
                .flex()
                .flex_col()
                .gap(px(2.))
                .child(
                    div()
                        .text_size(px(11.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.text)
                        .child(SharedString::from(format!(
                            "{} · {}",
                            hover.kind, hover.word
                        ))),
                )
                .child(
                    div()
                        .text_size(px(10.5))
                        .font_family(theme::FONT_MONO)
                        .text_color(theme.dim)
                        .child(SharedString::from(hover.signature.clone())),
                )
                .child(
                    div()
                        .text_size(px(9.5))
                        .text_color(theme.faint)
                        .child(SharedString::from(hover.detail.clone())),
                )
        });
        let signature_gated =
            self.completion_open || self.symbols_open || self.workspace_symbols_open;
        if self.signature_key != Some((revision, caret, signature_gated)) {
            self.signature_cache = if signature_gated {
                None
            } else {
                self.read(|buffer| crate::signature::signature_help(buffer.text(), buffer.caret()))
                    .flatten()
            };
            self.signature_key = Some((revision, caret, signature_gated));
            note_text_scan();
        }
        let signature_help = self.signature_cache.clone();
        let signature_panel = signature_help.map(|signature| {
            let theme = Theme::default();
            let active = signature
                .active_label()
                .map(|parameter| format!("Parameter {}: {parameter}", signature.active + 1))
                .unwrap_or_else(|| "No parameters".into());
            div()
                .id("editor-signature-help")
                .debug_selector(|| "editor-signature-help".into())
                .role(Role::Label)
                .aria_label(SharedString::from(format!(
                    "{} — {active}",
                    signature.label()
                )))
                .absolute()
                .left(px(12.))
                .bottom(px(12.))
                .max_w(px(420.))
                .p(px(8.))
                .rounded(px(6.))
                .border_1()
                .border_color(theme.border_strong)
                .bg(theme.panel)
                .shadow(vec![gpui::BoxShadow {
                    inset: false,
                    offset: point(px(0.), px(4.)),
                    blur_radius: px(12.),
                    spread_radius: px(0.),
                    color: theme::rgba(0, 0, 0, 0.22).into(),
                }])
                .flex()
                .flex_col()
                .gap(px(2.))
                .child(
                    div()
                        .text_size(px(10.5))
                        .font_family(theme::FONT_MONO)
                        .text_color(theme.text)
                        .child(SharedString::from(signature.label())),
                )
                .child(
                    div()
                        .id("editor-signature-active")
                        .debug_selector(|| "editor-signature-active".into())
                        .text_size(px(9.5))
                        .text_color(theme.dim)
                        .child(SharedString::from(active)),
                )
        });
        let color_picker_panel = self.render_color_picker();
        let digit_width = f32::from(
            window
                .text_system()
                .shape_line(
                    "0".into(),
                    px(13.),
                    &[TextRun {
                        len: 1,
                        font: theme::source_editor_font(),
                        color: Theme::default().text.into(),
                        background_color: None,
                        underline: None,
                        strikethrough: None,
                    }],
                    None,
                )
                .width(),
        );
        // Monaco reserves at least three digit cells plus the 16px folding
        // lane. Four-digit files grow that lane without moving the caret math.
        let number_width =
            (self.starts.len().to_string().len().max(3) as f32 * digit_width).ceil();
        // Folding lane + number cells + the right breathing room Monaco keeps
        // between the number and the code. Without the extra cell the last
        // digit wraps at three-digit line counts.
        let gutter = number_width + 22.;
        if self.reveal_caret
            && let Some(caret) = self.read(|b| b.caret())
        {
            let line = self
                .starts
                .partition_point(|s| *s <= caret)
                .saturating_sub(1);
            if !self.visible_lines.contains(&line) {
                self.unfold_line(line);
            }
            let visible_index = self
                .visible_lines
                .iter()
                .position(|visible| *visible == line)
                .unwrap_or_else(|| line.min(self.visible_lines.len().saturating_sub(1)));
            // Visibility is a property of the list's scroll state, not of the
            // painted map. An edit that inserts a line has not painted it yet
            // when reveal runs, so the map would misread a visible caret as
            // off-screen and yank it to the top.
            if let Some(viewport) = self.visible_row_range() {
                if visible_index < viewport.start {
                    // Above the viewport: align the caret line to the top.
                    self.list.scroll_to(ListOffset {
                        item_ix: visible_index,
                        offset_in_item: px(0.),
                    });
                } else if visible_index >= viewport.end {
                    // Below the viewport: make the caret line the last visible
                    // row. Top-aligning a caret that moved down by one line is
                    // the jump the user sees after Enter on the last row.
                    let rows = viewport.end - viewport.start;
                    self.list.scroll_to(ListOffset {
                        item_ix: visible_index.saturating_sub(rows.saturating_sub(1)),
                        offset_in_item: px(0.),
                    });
                }
            } else if self.position_at(caret).is_none() {
                // The list has not laid out yet, so the viewport is unknown.
                // Keep the first-frame reveal that opening a file at a
                // restored caret relies on.
                self.list.scroll_to(ListOffset {
                    item_ix: visible_index,
                    offset_in_item: px(0.),
                });
            }
        }
        self.painted.borrow_mut().clear();
        self.color_swatches.borrow_mut().clear();
        let entity = cx.entity();
        let input = entity.clone();
        let painted = entity.clone();
        let weak = cx.weak_entity();
        // One placeholder measurement per frame, shared by every visible row.
        let swatch_run = Rc::new(RefCell::new(None::<(u32, SharedString)>));
        let label = SharedString::from(format!("Source editor: {}", self.key.rel));
        let instance = self.instance;
        div()
            .id(SharedString::from(format!(
                "native-code-editor-{}",
                self.instance
            )))
            .debug_selector(move || format!("native-code-editor-{instance}"))
            .size_full()
            .min_h_0()
            .relative()
            .overflow_hidden()
            .bg(Theme::default().editor)
            .font(theme::source_editor_font())
            .font_weight(FontWeight::NORMAL)
            .text_size(px(CODE_FONT_SIZE))
            .line_height(px(LINE_HEIGHT))
            .role(Role::MultilineTextInput)
            .aria_label(label)
            .aria_value(self.aria_text.clone())
            .tab_stop(true)
            .track_focus(&self.focus)
            .cursor(self.cursor_style())
            .on_key_down(cx.listener(Self::on_key))
            .on_action(cx.listener(|this, _: &Cut, w, cx| this.menu_key("x", false, w, cx)))
            .on_action(cx.listener(|this, _: &Copy, w, cx| this.menu_key("c", false, w, cx)))
            .on_action(cx.listener(|this, _: &Paste, w, cx| this.menu_key("v", false, w, cx)))
            .on_action(cx.listener(|this, _: &SelectAll, w, cx| this.menu_key("a", false, w, cx)))
            .on_action(cx.listener(|this, _: &Undo, w, cx| this.menu_key("z", false, w, cx)))
            .on_action(cx.listener(|this, _: &Redo, w, cx| this.menu_key("z", true, w, cx)))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, event: &MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    let index = this.index_at(event.position);
                    this.begin_right_click(index, event.position, window, cx);
                }),
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, window, cx| {
                    if let Some(range) = this.color_swatch_at(event.position) {
                        this.open_color_picker(range, event.position, window, cx);
                        cx.stop_propagation();
                        return;
                    }
                    let index = this.index_at(event.position);
                    this.begin_left_click(
                        index,
                        event.click_count,
                        event.modifiers.shift,
                        window,
                        cx,
                    );
                    cx.stop_propagation();
                }),
            )
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _, cx| {
                this.update_pointer(event.position, cx);
                if this.selecting {
                    this.extend_drag(event.position, cx);
                } else if !this.gutter_hover
                    && !this.completion_open
                    && !this.symbols_open
                    && !this.workspace_symbols_open
                {
                    let index = this.index_at(event.position);
                    let revision = this.read(|buffer| buffer.revision()).unwrap_or(0);
                    if this.hover_key != Some((revision, index)) {
                        this.hover_cache = Some(this
                            .read(|buffer| crate::hover::hover_at(buffer.text(), index))
                            .flatten());
                        this.hover_key = Some((revision, index));
                        note_text_scan();
                    }
                    let hover = this.hover_cache.clone().flatten();
                    if let Some(hover) = hover {
                        this.hover_popup = Some((hover, event.position));
                        cx.notify();
                    } else if this.hover_popup.take().is_some() {
                        cx.notify();
                    }
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, _| this.selecting = false),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _, _, _| this.selecting = false),
            )
            .on_mouse_exit(cx.listener(|this, _, _, cx| {
                if this.gutter_hover {
                    this.gutter_hover = false;
                    cx.notify();
                }
            }))
            .on_a11y_action(AccessibleAction::SetValue, move |data, _, cx| {
                if let Some(accesskit::ActionData::Value(text)) = data {
                    let _ = weak.update(cx, |this, cx| {
                        this.edit(
                            |b| {
                                b.select_all();
                                b.insert(text);
                            },
                            cx,
                        )
                    });
                }
            })
            .child(
                div()
                    .size_full()
                    .on_scroll_wheel(cx.listener(Self::scroll_editor))
                    .child(list(self.list.clone(), move |index, window, cx| {
                    let editor = entity.read(cx);
                    let logical = editor.visible_lines.get(index).copied().unwrap_or(index);
                    let start = editor.starts.get(logical).copied().unwrap_or(0);
                    let source = editor
                        .read(|b| {
                            let end = editor
                                .starts
                                .get(logical + 1)
                                .map(|i| i - 1)
                                .unwrap_or(b.text().len());
                            (b.text()[start..end].to_owned(), end)
                        })
                        .unwrap_or_default();
                    // The display text reserves one inline placeholder run per
                    // colour literal on this line. The run's width is measured
                    // from the text system at the code style active for these
                    // rows, then reused for every row of the frame.
                    let style = window.text_style();
                    let font_size = style.font_size.to_pixels(window.rem_size());
                    let placeholder = {
                        let mut cached = swatch_run.borrow_mut();
                        let key = f32::from(font_size).to_bits();
                        match cached.as_ref() {
                            Some((cached_key, text)) if *cached_key == key => text.clone(),
                            _ => {
                                let text: SharedString = swatch_placeholder(
                                    font_size,
                                    window.text_system(),
                                    &style.to_run(1),
                                )
                                .into();
                                *cached = Some((key, text.clone()));
                                text
                            }
                        }
                    };
                    let literal_ranges = editor
                        .color_literals
                        .iter()
                        .filter(|literal| {
                            literal.range.start >= start && literal.range.start < source.1
                        })
                        .map(|literal| literal.range.clone())
                        .collect::<Vec<_>>();
                    let (text, mapping) =
                        display_line(&source.0, start, &literal_ranges, &placeholder);
                    let foldable = editor.folds.iter().find(|range| range.start == logical);
                    let folded = editor.folded.contains(&logical);
                    let line_error = editor
                        .diagnostics
                        .iter()
                        .any(|diagnostic| diagnostic.line == logical + 1 && !diagnostic.is_warning());
                    let line_warning = editor
                        .diagnostics
                        .iter()
                        .any(|diagnostic| diagnostic.line == logical + 1 && diagnostic.is_warning());
                    let fold_entity = entity.clone();
                    let current_line = editor
                        .read(|buffer| buffer.caret())
                        .map(|caret| {
                            editor
                                .starts
                                .partition_point(|start| *start <= caret)
                                .saturating_sub(1)
                        })
                        == Some(logical);
                    let row_selector = format!("editor-row-{logical}");
                    let left_entity = entity.clone();
                    let right_entity = entity.clone();
                    let row = div()
                        .id(SharedString::from(format!("editor-row-{logical}")))
                        .debug_selector(move || row_selector.clone())
                        .relative()
                        // The row owns the click, so the logical line comes
                        // from the row's identity rather than from a global y
                        // coordinate that can drift when the editor is
                        // embedded at a non-zero pane offset.
                        .on_mouse_down(MouseButton::Left, move |event, window, cx| {
                            left_entity.update(cx, |editor, cx| {
                                // A swatch is an inline control: it opens the
                                // picker instead of placing the caret. Clicks in
                                // the rest of the placeholder fall through to the
                                // normal hit test, which resolves to the literal.
                                if let Some(range) = editor.color_swatch_at(event.position) {
                                    editor.open_color_picker(range, event.position, window, cx);
                                    return;
                                }
                                match editor.row_click(logical, event.position) {
                                    RowClick::Gutter => editor.begin_gutter_click(
                                        logical,
                                        event.modifiers.shift,
                                        window,
                                        cx,
                                    ),
                                    RowClick::Text(index) => editor.begin_left_click(
                                        index,
                                        event.click_count,
                                        event.modifiers.shift,
                                        window,
                                        cx,
                                    ),
                                }
                            });
                            cx.stop_propagation();
                        })
                        .on_mouse_down(MouseButton::Right, move |event, window, cx| {
                            right_entity.update(cx, |editor, cx| {
                                let index = editor.click_line_at(logical, event.position);
                                editor.begin_right_click(index, event.position, window, cx);
                            });
                            cx.stop_propagation();
                        })
                        .when(line_error, |row| {
                            let selector = format!("editor-error-marker-{logical}");
                            row.child(
                                div()
                                    .id(SharedString::from(format!(
                                        "editor-error-marker-{logical}"
                                    )))
                                    .debug_selector(move || selector.clone())
                                    .absolute()
                                    .left_0()
                                    .top_0()
                                    .bottom_0()
                                    .w(px(2.))
                                    .bg(Theme::default().red),
                            )
                        })
                        .when(!line_error && line_warning, |row| {
                            let selector = format!("editor-warning-marker-{logical}");
                            row.child(
                                div()
                                    .id(SharedString::from(format!(
                                        "editor-warning-marker-{logical}"
                                    )))
                                    .debug_selector(move || selector.clone())
                                    .absolute()
                                    .left_0()
                                    .top_0()
                                    .bottom_0()
                                    .w(px(2.))
                                    .bg(Theme::default().yellow),
                            )
                        })
                        .flex()
                        .w_full()
                        .child(
                            div()
                                .w(px(gutter))
                                .flex_shrink_0()
                                .flex()
                                .items_center()
                                .when(current_line, |gutter| {
                                    gutter.bg(Theme::default().selected.opacity(0.22))
                                })
                                .child(
                                    div()
                                        .w(px(16.))
                                        .flex_shrink_0()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .when_some(foldable, |lane, _| {
                                            let selector = format!("editor-fold-{logical}");
                                            lane.child(
                                                div()
                                                    .id(SharedString::from(format!(
                                                        "editor-fold-{logical}"
                                                    )))
                                                    .debug_selector(move || selector.clone())
                                                    .role(Role::Button)
                                                    .aria_label(if folded {
                                                        "Expand folded lines"
                                                    } else {
                                                        "Collapse lines"
                                                    })
                                                    .size(px(16.))
                                                    .flex()
                                                    .items_center()
                                                    .justify_center()
                                                    .rounded(px(3.))
                                                    .text_size(px(11.))
                                                    .text_color(Theme::default().faint)
                                                    .cursor_pointer()
                                                    .hover(|style| {
                                                        style
                                                            .bg(Theme::default().inset)
                                                            .text_color(Theme::default().text)
                                                    })
                                                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                                        cx.stop_propagation()
                                                    })
                                                    .on_click(move |_, _, cx| {
                                                        fold_entity.update(cx, |editor, cx| {
                                                            editor.toggle_fold(logical, cx)
                                                        });
                                                    })
                                                    .child(if folded { "›" } else { "⌄" }),
                                            )
                                        }),
                                )
                                .child({
                                    let number_selector =
                                        format!("editor-current-line-number-{logical}");
                                    let number = div()
                                        .id(SharedString::from(format!(
                                            "editor-line-number-{logical}"
                                        )))
                                        .flex_1()
                                        .min_w_0()
                                        .pr(LINE_NUMBER_RIGHT_PAD)
                                        .whitespace_nowrap()
                                        .text_right()
                                        .text_size(px(13.))
                                        .text_color(if current_line {
                                            Theme::default().dim
                                        } else {
                                            Theme::default().faint
                                        })
                                        .child(SharedString::from((logical + 1).to_string()));
                                    number.when(current_line, |number| {
                                        number
                                            .debug_selector(move || number_selector.clone())
                                            .font_weight(FontWeight::MEDIUM)
                                    })
                                }),
                        )
                        .child({
                            let selector = format!("editor-line-{logical}");
                            div()
                                .id(SharedString::from(format!("editor-line-{logical}")))
                                .debug_selector(move || selector.clone())
                                .flex_1()
                                .min_w_0()
                                .child(CodeLine {
                                    editor: entity.clone(),
                                    index: logical,
                                    text,
                                    start,
                                    end: source.1,
                                    mapping,
                                })
                        });
                    row.into_any_element()
                })
                .size_full()
                .pt(px(10.))
                .pb(px(20.))),
            )
            .child(
                canvas(
                    move |bounds, _, cx| {
                        input.update(cx, |editor, _| {
                            #[cfg(test)]
                            let bounds = Bounds {
                                origin: bounds.origin + editor.test_origin,
                                ..bounds
                            };
                            editor.bounds = Some(bounds);
                        });
                    },
                    move |bounds, _, window, cx| {
                        let focus = painted.read(cx).focus.clone();
                        painted.update(cx, |editor, cx| {
                            if editor.reveal_caret
                                && let Some(position) = editor
                                    .read(|b| b.caret())
                                    .and_then(|i| editor.position_at(i))
                            {
                                let offset = if position.y < bounds.top() {
                                    position.y - bounds.top()
                                } else if position.y + px(LINE_HEIGHT) > bounds.bottom() {
                                    position.y + px(LINE_HEIGHT) - bounds.bottom()
                                } else {
                                    px(0.)
                                };
                                if offset == px(0.) {
                                    editor.reveal_caret = false;
                                } else {
                                    editor.list.scroll_by(offset);
                                    cx.notify();
                                }
                            }
                        });
                        window.handle_input(
                            &focus,
                            ElementInputHandler::new(bounds, painted.clone()),
                            cx,
                        );
                    },
                )
                .absolute()
                .top_0()
                .left_0()
                .size_full(),
            )
            .when_some(find_panel, |editor, panel| editor.child(panel))
            .when_some(goto_panel, |editor, panel| editor.child(panel))
            .when_some(palette_panel, |editor, panel| editor.child(panel))
            .when_some(context_menu, |editor, menu| editor.child(menu))
            .when_some(completion, |editor, popup| editor.child(popup))
            .when_some(symbols_panel, |editor, panel| editor.child(panel))
            .when_some(workspace_symbols_panel, |editor, panel| editor.child(panel))
            .when_some(rename_panel, |editor, panel| editor.child(panel))
            .when_some(code_actions_panel, |editor, panel| editor.child(panel))
            .when_some(hover_panel, |editor, panel| editor.child(panel))
            .when_some(signature_panel, |editor, panel| editor.child(panel))
            .when_some(color_picker_panel, |editor, panel| editor.child(panel))
    }
}

#[cfg(test)]
mod paint_probe {
    use std::sync::atomic::{AtomicUsize, Ordering};

    pub(super) static TEXT_SCANS: AtomicUsize = AtomicUsize::new(0);
    pub(super) static BRACKET_SCANS: AtomicUsize = AtomicUsize::new(0);


    pub(super) fn note_text_scan() {
        TEXT_SCANS.fetch_add(1, Ordering::Relaxed);
    }

    pub(super) fn note_bracket_scan() {
        BRACKET_SCANS.fetch_add(1, Ordering::Relaxed);
    }

    pub(super) fn reset() {
        TEXT_SCANS.store(0, Ordering::Relaxed);
        BRACKET_SCANS.store(0, Ordering::Relaxed);
    }


    pub(super) fn counts() -> (usize, usize) {
        (
            TEXT_SCANS.load(Ordering::Relaxed),
            BRACKET_SCANS.load(Ordering::Relaxed),
        )
    }
}

#[cfg(not(test))]
mod paint_probe {
    pub(super) fn note_text_scan() {}
    pub(super) fn note_bracket_scan() {}

}

fn note_text_scan() {
    paint_probe::note_text_scan();
}

#[cfg(test)]
mod tests {
    use super::{
        CARET_FRAME, CARET_HOLD_FRAMES, CaseStyle, FoldRange, PairAction, QuoteRule, SmoothCaret,
        apply_case_style, auto_pair_action, auto_pair_erase, auto_pair_policy, bracket_display_runs,
        comment_auto_close, comment_config, comment_toggle_for, editor_selection_fill,
        copy_line_block, delete_all_edits, delete_lines_at, diagnostic_target, enter_indent,
        expand_tabs, find_occurrences, goto_line_offset, insert_line_at, join_lines_at,
        delete_duplicate_lines_at, duplicate_selection_at, filter_symbols, move_line_block,
        line_end_cursor_targets, line_edge_cursor_targets,
        html_typing_action, pair_context, palette_matches, parse_goto_line, remove_brackets_at,
        reverse_lines_at, HtmlTypingAction,
        previous_occurrence, next_occurrence_after,
        shift_line_edits, sort_lines_at, spaces_to_next_tab_stop, title_case,
        translate_line_offset, transpose_at,
        trim_trailing_whitespace_at,
        quick_suggestion_in_comment, quick_suggestion_trigger, surround_close_for,
        fold_ranges_for, fold_ranges_for_language, fold_regions_except,
        visible_lines_after_folds,
    };
    use super::CodeEditor;
    use super::{
        ActiveBracketGuide, CODE_FONT_SIZE, ColorSwatch, PaintedBracketGuide, SWATCH_MARGIN_EM,
        SWATCH_SIZE_EM,
    };
    use crate::theme::Theme;
    use gpui::{
        AppContext, Bounds, Entity, IntoElement, Modifiers, MouseButton, Pixels, Size,
        TestAppContext, VisualTestContext, point, px, size,
    };
    use std::{
        cell::RefCell,
        collections::BTreeSet,
        ops::Range,
        rc::Rc,
    };
    use vela_core::document::{DocumentKey, Documents};

    /// The diagnostics product data a test can assert on, independent of how
    /// (or whether) the editor paints them.
    #[derive(Clone, Debug, PartialEq, Eq)]
    struct TestDiagnostic {
        line: usize,
        column: usize,
        message: String,
        severity: TestSeverity,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum TestSeverity {
        Error,
        Warning,
    }

    #[cfg(test)]
    impl CodeEditor {
        fn test_diagnostics(&self) -> Vec<TestDiagnostic> {
            self.diagnostics
                .iter()
                .map(|diagnostic| TestDiagnostic {
                    line: diagnostic.line,
                    column: diagnostic.column,
                    message: diagnostic.message.clone(),
                    severity: if diagnostic.is_warning() {
                        TestSeverity::Warning
                    } else {
                        TestSeverity::Error
                    },
                })
                .collect()
        }
    }

    fn diagnostics_of(
        editor: &gpui::Entity<CodeEditor>,
        cx: &mut gpui::VisualTestContext,
    ) -> Vec<TestDiagnostic> {
        editor.read_with(cx, |editor, _| editor.test_diagnostics())
    }

    fn assert_no_diagnostics(
        editor: &gpui::Entity<CodeEditor>,
        cx: &mut gpui::VisualTestContext,
        label: &str,
    ) {
        let diagnostics = diagnostics_of(editor, cx);
        assert!(
            diagnostics.is_empty(),
            "{label}: expected no diagnostics, got {diagnostics:#?}"
        );
    }

    fn assert_diagnostics(
        editor: &gpui::Entity<CodeEditor>,
        cx: &mut gpui::VisualTestContext,
        label: &str,
        expected: &[(usize, usize, &str, TestSeverity)],
    ) {
        let diagnostics = diagnostics_of(editor, cx);
        assert_eq!(
            diagnostics.len(),
            expected.len(),
            "{label}: expected {expected:#?}, got {diagnostics:#?}"
        );
        for (diagnostic, (line, column, message, severity)) in diagnostics.iter().zip(expected) {
            assert_eq!(
                (
                    diagnostic.line,
                    diagnostic.column,
                    diagnostic.message.as_str(),
                    diagnostic.severity,
                ),
                (*line, *column, *message, *severity),
                "{label}: {diagnostics:#?}"
            );
        }
    }

    #[test]
    fn fold_ranges_follow_indentation_and_hide_only_nested_bodies() {
        let text = "fn main() {\n  let a = 1;\n  if a {\n    work();\n  }\n}\ntail";
        let folds = fold_ranges_for(text);
        assert_eq!(
            folds,
            vec![
                FoldRange { start: 0, end: 5 },
                FoldRange { start: 2, end: 4 }
            ]
        );
        let all = (0..7).collect::<Vec<_>>();
        assert_eq!(visible_lines_after_folds(7, &folds, &BTreeSet::new()), all);
        assert_eq!(
            visible_lines_after_folds(7, &folds, &BTreeSet::from([0])),
            vec![0, 6]
        );
        assert_eq!(
            visible_lines_after_folds(7, &folds, &BTreeSet::from([0, 2])),
            vec![0, 6]
        );
        assert_eq!(
            visible_lines_after_folds(7, &folds, &BTreeSet::from([2])),
            vec![0, 1, 2, 5, 6]
        );
    }

    #[test]
    fn fold_categories_cover_line_comments_and_import_runs() {
        // Consecutive own-line comments fold as one Comment span.
        let comments = "// first\n// second\nconst a = 1;\n// one\n// two\n// three\ntail";
        let folds = fold_ranges_for_language("x.ts", comments);
        assert!(folds.contains(&FoldRange { start: 0, end: 1 }));
        assert!(folds.contains(&FoldRange { start: 3, end: 5 }));
        assert!(
            !fold_ranges_for_language("x.ts", "// lone\ncode")
                .iter()
                .any(|range| range.start == 0),
            "a single comment line does not fold"
        );
        assert!(
            !fold_ranges_for_language("x.ts", "const a = 1; // note\nconst b = 2; // note")
                .iter()
                .any(|range| range.start == 0),
            "comments trailing code never start a run"
        );
        assert!(
            !fold_ranges_for_language("x.css", "a { color: red; }\n// not a comment\n// still")
                .iter()
                .any(|range| range.start == 1),
            "CSS has no line-comment provider"
        );

        // Consecutive import declarations fold as one Imports span, including a
        // multi-line specifier list.
        let imports = "import a from \"a\";\nimport {\n  b,\n  c\n} from \"bc\";\n\nconst x = 1;\ntail";
        let folds = fold_ranges_for_language("x.ts", imports);
        assert!(
            folds
                .iter()
                .any(|range| range.start == 0 && range.end >= 4),
            "import run did not fold: {folds:?}"
        );
        assert!(
            !fold_ranges_for_language("x.ts", "import a from \"a\";\ncode")
                .iter()
                .any(|range| range.start == 0),
            "a lone import does not fold"
        );
        assert!(
            !fold_ranges_for_language("x.py", "import a\nimport b")
                .iter()
                .any(|range| range.start == 0),
            "languages without an import graph never gain import folds"
        );
    }

    #[test]
    fn fold_categories_cover_block_comments_regions_and_except_selection() {
        let comments = "/* header\n * body\n */\nconst a = 1;\n// #region group\nconst b = 2;\n// #endregion\ntail";
        let folds = fold_ranges_for_language("x.ts", comments);
        assert!(folds.contains(&FoldRange { start: 0, end: 2 }));
        assert!(folds.contains(&FoldRange { start: 4, end: 6 }));
        let plain = "/* one\ntwo\n*/";
        assert!(
            !fold_ranges_for(plain).iter().any(|range| range.start == 0),
            "comment folds require the file language configuration"
        );
        assert!(
            fold_ranges_for_language("x.ts", plain).contains(&FoldRange { start: 0, end: 2 })
        );

        let css = "/* one\ntwo\n*/\n.a { color: red; }";
        assert!(
            fold_ranges_for_language("x.css", css).contains(&FoldRange { start: 0, end: 2 })
        );
        let html = "<!-- one\ntwo\n-->\n<div>\nx\n</div>";
        let html_folds = fold_ranges_for_language("page.html", html);
        assert!(html_folds.contains(&FoldRange { start: 0, end: 2 }));
        assert!(html_folds.contains(&FoldRange { start: 3, end: 5 }));
        assert!(
            !fold_ranges_for_language("x.py", "/* one\ntwo\n*/")
                .iter()
                .any(|range| range.start == 0),
            "languages without block comments never gain comment folds"
        );
        assert!(
            !fold_ranges_for_language("note.md", "<!-- one\ntwo\n-->")
                .iter()
                .any(|range| range.start == 0),
            "languages without a comment-folding provider stay unfurled"
        );

        let folds = vec![
            FoldRange { start: 0, end: 10 },
            FoldRange { start: 2, end: 4 },
            FoldRange { start: 6, end: 8 },
        ];
        assert_eq!(
            fold_regions_except(&folds, &[2]),
            vec![6],
            "selected regions and their ancestors are excluded, but siblings remain"
        );
        assert_eq!(
            fold_regions_except(&folds, &[]),
            vec![0, 2, 6],
            "no selected region leaves every fold eligible"
        );
    }

    #[test]
    fn markup_folding_matches_tags_and_ignores_comments_raw_text_and_voids() {
        let html = "<div class=\"a > b\">\n  <section>\n    <br>\n  </section>\n</div>\ntail";
        let folds = fold_ranges_for(html);
        assert!(folds.contains(&FoldRange { start: 0, end: 4 }));
        assert!(folds.contains(&FoldRange { start: 1, end: 3 }));

        let commented = "<!-- <div>\n</div> -->\n<p>\nx\n</p>";
        let folds = fold_ranges_for(commented);
        assert!(folds.contains(&FoldRange { start: 2, end: 4 }));
        assert!(!folds.iter().any(|range| range.start == 0));

        let script = "<script>\nif (a < b) {}\n</script>\n<div>\nx\n</div>";
        let folds = fold_ranges_for(script);
        assert!(folds.contains(&FoldRange { start: 0, end: 2 }));
        assert!(folds.contains(&FoldRange { start: 3, end: 5 }));
        assert!(!folds.iter().any(|range| range.start == 1));

        let uppercase = "<DIV>\nx\n</div>";
        assert!(fold_ranges_for(uppercase).contains(&FoldRange { start: 0, end: 2 }));

        assert!(
            !fold_ranges_for("<img src=\"x\">\ntext")
                .iter()
                .any(|range| range.start == 0)
        );
        assert!(
            !fold_ranges_for("<div>\nunclosed")
                .iter()
                .any(|range| range.start == 0)
        );
    }

    #[test]
    fn region_markers_fold_nested_language_blocks() {
        let text = "// #region outer\n// #region inner\nconst a = 1;\n// #endregion\nconst b = 2;\n// #endregion\ntail";
        let folds = fold_ranges_for(text);
        assert!(folds.contains(&FoldRange { start: 0, end: 5 }));
        assert!(folds.contains(&FoldRange { start: 1, end: 3 }));

        let css = "/* #region styles */\n.a { color: red; }\n/* #endregion */\ntail";
        assert!(
            fold_ranges_for(css).contains(&FoldRange { start: 0, end: 2 }),
            "CSS block-comment regions fold"
        );

        let hash = "#region setup\nwork\n# endregion\ntail";
        assert!(fold_ranges_for(hash).contains(&FoldRange { start: 0, end: 2 }));

        let unclosed = "// #region open\nwork\ntail";
        assert!(
            !fold_ranges_for(unclosed)
                .iter()
                .any(|range| range.start == 0),
            "an unmatched region start does not fold"
        );
        let extra_end = "work\n// #endregion\ntail";
        assert!(
            !fold_ranges_for(extra_end)
                .iter()
                .any(|range| range.start == 0)
        );
    }

    #[test]
    fn brace_folding_ignores_strings_comments_and_merges_with_indentation() {
        let text = "let s = \"{\";\n// }\n/* { */\nfunction f() {\nconst x = 1;\n}\nafter";
        let folds = fold_ranges_for(text);
        assert_eq!(folds, vec![FoldRange { start: 3, end: 5 }]);
        let unindented = ".a {\ncolor: red;\n.b {\ndisplay:block;\n}\n}\nafter";
        let folds = fold_ranges_for(unindented);
        assert_eq!(
            folds,
            vec![
                FoldRange { start: 0, end: 5 },
                FoldRange { start: 2, end: 4 }
            ]
        );
    }
    #[test]
    fn fold_command_targets_follow_monaco_inner_to_parent_rules() {
        use super::*;
        let folds = vec![FoldRange { start: 0, end: 5 }, FoldRange { start: 2, end: 4 }];
        assert_eq!(fold_region_starts_at_line(&folds, 1), vec![0]);
        assert_eq!(
            fold_region_starts_at_line(&folds, 3),
            vec![2, 0],
            "the innermost containing region comes first"
        );
        assert!(fold_region_starts_at_line(&folds, 6).is_empty());
        assert_eq!(fold_regions_inside(&folds, 0), vec![2]);
        assert!(fold_regions_inside(&folds, 2).is_empty());

        let fold_commands = palette_matches("fold");
        for command in [
            "Fold",
            "Unfold",
            "Toggle Fold",
            "Fold Recursively",
            "Unfold Recursively",
            "Toggle Fold Recursively",
            "Fold All",
            "Unfold All",
            "Fold All Block Comments",
            "Fold All Regions",
            "Unfold All Regions",
            "Fold All Except Selected",
            "Unfold All Except Selected",
        ] {
            assert!(fold_commands.contains(&command), "{command}");
        }
    }

    #[gpui::test]
    fn fold_controls_collapse_bodies_and_caret_reveal_expands_them(cx: &mut gpui::TestAppContext) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "folds.js".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents.borrow_mut().finish_load(
            1,
            &key.rel,
            Some("fn main() {\n  let a = 1;\n  if a {\n    work();\n  }\n}\ntail".into()),
        );
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        cx.simulate_resize(size(px(675.), px(320.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            for _ in 0..4 {
                cx.draw(point(px(0.), px(0.)), size(px(675.), px(320.)), |_, _| {
                    editor.clone().into_any_element()
                });
            }
        };
        draw(cx);
        assert_eq!(
            editor.read_with(cx, |editor, _| editor.visible_lines.clone()),
            (0..7).collect::<Vec<_>>()
        );
        let fold = cx.debug_bounds("editor-fold-0").expect("fold control");
        cx.simulate_click(fold.center(), Modifiers::default());
        draw(cx);
        editor.read_with(cx, |editor, _| {
            assert!(editor.folded.contains(&0));
            assert_eq!(editor.visible_lines, vec![0, 6]);
        });
        assert!(cx.debug_bounds("editor-row-1").is_none());
        assert!(cx.debug_bounds("editor-row-5").is_none());
        assert!(cx.debug_bounds("editor-row-6").is_some());

        let caret = editor.read_with(cx, |editor, _| editor.starts[3] + 2);
        retained
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(caret, caret));
        editor.update(cx, |editor, cx| {
            editor.reveal_caret = true;
            cx.notify();
        });
        draw(cx);
        editor.read_with(cx, |editor, _| {
            assert!(!editor.folded.contains(&0));
            assert!(!editor.folded.contains(&2));
            assert!(editor.visible_lines.contains(&3));
        });
    }

    #[gpui::test]
    fn fold_commands_follow_monaco_key_bindings_and_selection_lines(
        cx: &mut gpui::TestAppContext,
    ) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "folds.js".into());
        let source = "fn main() {\n  let a = 1;\n  if a {\n    work();\n  }\n}\ntail";
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some(source.into()));
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        cx.simulate_resize(size(px(675.), px(320.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            for _ in 0..4 {
                cx.draw(point(px(0.), px(0.)), size(px(675.), px(320.)), |_, _| {
                    editor.clone().into_any_element()
                });
            }
        };
        let place = |offset: usize, cx: &mut gpui::VisualTestContext| {
            retained
                .borrow_mut()
                .edit(&key, |buffer| buffer.select(offset, offset));
            draw(cx);
        };
        let folded = |cx: &gpui::VisualTestContext| {
            editor.read_with(cx, |editor, _| editor.folded.clone())
        };
        let visible = |cx: &gpui::VisualTestContext| {
            editor.read_with(cx, |editor, _| editor.visible_lines.clone())
        };

        place(source.find("let a").unwrap(), cx);
        cx.simulate_keystrokes("cmd-alt-[");
        draw(cx);
        assert_eq!(folded(cx), BTreeSet::from([0]));
        assert_eq!(visible(cx), vec![0, 6]);

        cx.simulate_keystrokes("cmd-alt-]");
        draw(cx);
        assert!(folded(cx).is_empty());
        assert_eq!(visible(cx), (0..7).collect::<Vec<_>>());

        place(source.find("work").unwrap(), cx);
        cx.simulate_keystrokes("cmd-alt-[");
        draw(cx);
        assert_eq!(folded(cx), BTreeSet::from([2]));
        assert_eq!(visible(cx), vec![0, 1, 2, 5, 6]);

        cx.simulate_keystrokes("cmd-alt-[");
        draw(cx);
        assert_eq!(
            folded(cx),
            BTreeSet::from([0, 2]),
            "folding an already collapsed inner region targets its first uncollapsed parent"
        );
        assert_eq!(visible(cx), vec![0, 6]);

        cx.simulate_keystrokes("cmd-alt-]");
        draw(cx);
        assert_eq!(
            folded(cx),
            BTreeSet::from([0]),
            "unfold targets the innermost collapsed region"
        );
        cx.simulate_keystrokes("cmd-alt-]");
        draw(cx);
        assert!(folded(cx).is_empty());

        cx.simulate_keystrokes("cmd-k");
        cx.simulate_keystrokes("cmd-l");
        draw(cx);
        assert_eq!(folded(cx), BTreeSet::from([2]));
        cx.simulate_keystrokes("cmd-k");
        cx.simulate_keystrokes("cmd-l");
        draw(cx);
        assert!(folded(cx).is_empty());

        place(source.find("let a").unwrap(), cx);
        cx.simulate_keystrokes("cmd-k");
        cx.simulate_keystrokes("shift-cmd-l");
        draw(cx);
        assert_eq!(folded(cx), BTreeSet::from([0, 2]));
        cx.simulate_keystrokes("cmd-k");
        cx.simulate_keystrokes("shift-cmd-l");
        draw(cx);
        assert!(folded(cx).is_empty());

        cx.simulate_keystrokes("cmd-k");
        cx.simulate_keystrokes("cmd-[");
        draw(cx);
        assert_eq!(folded(cx), BTreeSet::from([0, 2]));
        cx.simulate_keystrokes("cmd-k");
        cx.simulate_keystrokes("cmd-]");
        draw(cx);
        assert!(folded(cx).is_empty());

        cx.simulate_keystrokes("cmd-k");
        cx.simulate_keystrokes("cmd-0");
        draw(cx);
        assert_eq!(folded(cx), BTreeSet::from([0, 2]));
        assert_eq!(visible(cx), vec![0, 6]);
        cx.simulate_keystrokes("cmd-k");
        cx.simulate_keystrokes("cmd-j");
        draw(cx);
        assert!(folded(cx).is_empty());

        place(source.find("let a").unwrap(), cx);
        let inner = source.find("work").unwrap();
        editor.update(cx, |editor, _| {
            editor.extra_cursors = std::iter::once(inner..inner).collect();
        });
        cx.simulate_keystrokes("cmd-alt-[");
        draw(cx);
        assert_eq!(
            folded(cx),
            BTreeSet::from([0, 2]),
            "each cursor folds the region at its own selection start line"
        );
        editor.update(cx, |editor, _| editor.extra_cursors.clear());
        cx.simulate_keystrokes("cmd-k");
        cx.simulate_keystrokes("cmd-]");
        draw(cx);
        assert!(folded(cx).is_empty());

        cx.simulate_keystrokes("f1");
        draw(cx);
        editor.update_in(cx, |editor, _window, cx| {
            editor
                .palette_query
                .update(cx, |input, cx| input.set_text("fold all".into(), cx));
        });
        draw(cx);
        editor.read_with(cx, |editor, cx| {
            assert_eq!(editor.palette_items(cx).first(), Some(&"Fold All"));
        });
        cx.simulate_keystrokes("enter");
        draw(cx);
        assert_eq!(folded(cx), BTreeSet::from([0, 2]));

        cx.simulate_keystrokes("f1");
        draw(cx);
        editor.update_in(cx, |editor, _window, cx| {
            editor
                .palette_query
                .update(cx, |input, cx| input.set_text("unfold all".into(), cx));
        });
        draw(cx);
        editor.read_with(cx, |editor, cx| {
            assert_eq!(editor.palette_items(cx).first(), Some(&"Unfold All"));
        });
        cx.simulate_keystrokes("enter");
        draw(cx);
        assert!(folded(cx).is_empty());
    }

    #[gpui::test]
    fn fold_category_commands_follow_source_targets(cx: &mut gpui::TestAppContext) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "categories.js".into());
        let source = "/* header\n * comment\n */\nconst a = 1;\nfunction outer() {\n  const b = 2;\n}\n// #region group\n  const c = 3;\n// #endregion\ntail";
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some(source.into()));
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        cx.simulate_resize(size(px(675.), px(360.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            for _ in 0..4 {
                cx.draw(point(px(0.), px(0.)), size(px(675.), px(360.)), |_, _| {
                    editor.clone().into_any_element()
                });
            }
        };
        let folded = |cx: &gpui::VisualTestContext| {
            editor.read_with(cx, |editor, _| editor.folded.clone())
        };
        let place = |offset: usize, cx: &mut gpui::VisualTestContext| {
            retained
                .borrow_mut()
                .edit(&key, |buffer| buffer.select(offset, offset));
            draw(cx);
        };
        draw(cx);
        assert!(folded(cx).is_empty());

        cx.simulate_keystrokes("cmd-k");
        cx.simulate_keystrokes("cmd-/");
        draw(cx);
        assert_eq!(folded(cx), BTreeSet::from([0]));

        cx.simulate_keystrokes("cmd-k");
        cx.simulate_keystrokes("cmd-j");
        draw(cx);
        assert!(folded(cx).is_empty());

        cx.simulate_keystrokes("cmd-k");
        cx.simulate_keystrokes("cmd-8");
        draw(cx);
        assert_eq!(folded(cx), BTreeSet::from([7]));
        cx.simulate_keystrokes("cmd-k");
        cx.simulate_keystrokes("cmd-9");
        draw(cx);
        assert!(folded(cx).is_empty());

        cx.simulate_keystrokes("cmd-k");
        cx.simulate_keystrokes("cmd-0");
        draw(cx);
        assert_eq!(folded(cx), BTreeSet::from([0, 4, 7]));

        place(source.find("const b").unwrap(), cx);
        cx.simulate_keystrokes("cmd-k");
        cx.simulate_keystrokes("cmd-=");
        draw(cx);
        assert_eq!(
            folded(cx),
            BTreeSet::from([4]),
            "unfold all except selected leaves the caret region folded"
        );
        cx.simulate_keystrokes("cmd-k");
        cx.simulate_keystrokes("cmd--");
        draw(cx);
        assert_eq!(
            folded(cx),
            BTreeSet::from([0, 4, 7]),
            "fold all except selected folds every unrelated region"
        );

        cx.simulate_keystrokes("cmd-k");
        cx.simulate_keystrokes("cmd-j");
        draw(cx);
        cx.simulate_keystrokes("f1");
        draw(cx);
        editor.update_in(cx, |editor, _window, cx| {
            editor
                .palette_query
                .update(cx, |input, cx| input.set_text("block comments".into(), cx));
        });
        draw(cx);
        editor.read_with(cx, |editor, cx| {
            assert_eq!(editor.palette_items(cx), vec!["Fold All Block Comments"]);
        });
        cx.simulate_keystrokes("enter");
        draw(cx);
        assert_eq!(folded(cx), BTreeSet::from([0]));
    }

    #[gpui::test]
    fn format_document_reindents_typescript_and_undoes_as_one_edit(cx: &mut gpui::TestAppContext) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "format.ts".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents.borrow_mut().finish_load(
            1,
            &key.rel,
            Some("function run() {\nreturn 1;\n}\n".into()),
        );
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        cx.simulate_keystrokes("shift-alt-f");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "function run() {\n  return 1;\n}\n"
        );
        cx.simulate_keystrokes("cmd-z");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "function run() {\nreturn 1;\n}\n"
        );
    }

    #[gpui::test]
    fn format_selection_reindents_only_selected_lines_and_undoes_as_one_edit(
        cx: &mut gpui::TestAppContext,
    ) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "selection.ts".into());
        let source = "function run() {\nconst a = 1;\nconst b = 2;\nreturn a + b;\n}\n";
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some(source.into()));
        let start = source.find("const a").unwrap();
        let end = source.find("return").unwrap();
        documents
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(start, end));
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        cx.simulate_keystrokes("cmd-k");
        cx.simulate_keystrokes("cmd-f");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "function run() {\n  const a = 1;\n  const b = 2;\nreturn a + b;\n}\n"
        );
        cx.simulate_keystrokes("cmd-z");
        draw(cx);
        assert_eq!(retained.borrow().get(&key).unwrap().buffer.text(), source);
    }

    #[gpui::test]
    fn format_selection_with_a_caret_formats_the_current_line(cx: &mut gpui::TestAppContext) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "caret.ts".into());
        let source = "function run() {\nconst a = 1;\nreturn a;\n}\n";
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some(source.into()));
        let caret = source.find("const a").unwrap() + 3;
        documents
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(caret, caret));
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        cx.simulate_keystrokes("cmd-k");
        cx.simulate_keystrokes("cmd-f");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "function run() {\n  const a = 1;\nreturn a;\n}\n"
        );
    }

    #[gpui::test]
    fn format_selection_formats_all_cursors_as_one_undo(cx: &mut gpui::TestAppContext) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "multi-format.ts".into());
        let source = "function run() {\nconst a = 1;\nconst b = 2;\nreturn a + b;\n}\n";
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some(source.into()));
        let first = source.find("const a").unwrap()..source.find("\nconst b").unwrap();
        let second = source.find("const b").unwrap()..source.find("\nreturn").unwrap();
        documents
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(first.start, first.end));
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        cx.simulate_resize(size(px(675.), px(300.)));
        editor.update(cx, |editor, _| editor.extra_cursors = vec![second.clone()]);
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        cx.simulate_keystrokes("cmd-k");
        cx.simulate_keystrokes("cmd-f");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "function run() {\n  const a = 1;\n  const b = 2;\nreturn a + b;\n}\n"
        );
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.selection_ranges().len(), 2);
            assert_eq!(editor.extra_cursors.len(), 1);
        });
        cx.simulate_keystrokes("cmd-z");
        draw(cx);
        assert_eq!(retained.borrow().get(&key).unwrap().buffer.text(), source);
    }

    #[gpui::test]
    fn format_selection_merges_same_line_cursors_without_losing_them(
        cx: &mut gpui::TestAppContext,
    ) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "same-line.ts".into());
        let source = "const a=1,b=2;\n";
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some(source.into()));
        let primary = source.find('a').unwrap();
        let secondary = source.find('b').unwrap();
        documents
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(primary, primary));
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        cx.simulate_resize(size(px(675.), px(300.)));
        editor.update(cx, |editor, _| {
            editor.extra_cursors = std::iter::once(secondary..secondary).collect()
        });
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        cx.simulate_keystrokes("cmd-k");
        cx.simulate_keystrokes("cmd-f");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "const a = 1, b = 2;\n"
        );
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.selection_ranges().len(), 2);
            assert_eq!(editor.extra_cursors.len(), 1);
        });
        cx.simulate_keystrokes("cmd-z");
        draw(cx);
        assert_eq!(retained.borrow().get(&key).unwrap().buffer.text(), source);
    }

    #[gpui::test]
    fn format_document_indents_tsx_and_undoes_as_one_edit(cx: &mut gpui::TestAppContext) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "component.tsx".into());
        let source = "function App(){\nreturn (\n<div>\n<span>Hi</span>\n</div>\n);\n}\n";
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some(source.into()));
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        cx.simulate_keystrokes("shift-alt-f");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "function App() {\n  return (\n    <div>\n      <span>Hi</span>\n    </div>\n  );\n}\n"
        );
        cx.simulate_keystrokes("cmd-z");
        draw(cx);
        assert_eq!(retained.borrow().get(&key).unwrap().buffer.text(), source);
    }

    #[gpui::test]
    fn format_selection_reindents_tsx_against_surrounding_jsx(cx: &mut gpui::TestAppContext) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "range.tsx".into());
        let source = "function App() {\nreturn (\n<div>\n<span>Hi</span>\n</div>\n);\n}\n";
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some(source.into()));
        let start = source.find("<div>").unwrap();
        let end = source.find("</div>").unwrap() + "</div>".len();
        documents
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(start, end));
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        cx.simulate_keystrokes("cmd-k");
        cx.simulate_keystrokes("cmd-f");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "function App() {\nreturn (\n    <div>\n      <span>Hi</span>\n    </div>\n);\n}\n"
        );
        cx.simulate_keystrokes("cmd-z");
        draw(cx);
        assert_eq!(retained.borrow().get(&key).unwrap().buffer.text(), source);
    }

    #[gpui::test]
    fn format_selection_reindents_html_against_parent_depth(cx: &mut gpui::TestAppContext) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "page.html".into());
        let source = "<html>\n<body>\n<div>\n<span>hi</span>\n</div>\n</body>\n</html>\n";
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some(source.into()));
        let start = source.find("<div>").unwrap();
        let end = source.find("</div>").unwrap() + "</div>".len();
        documents
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(start, end));
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        cx.simulate_keystrokes("cmd-k");
        cx.simulate_keystrokes("cmd-f");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "<html>\n<body>\n    <div>\n      <span>hi</span>\n    </div>\n</body>\n</html>\n"
        );
        cx.simulate_keystrokes("cmd-z");
        draw(cx);
        assert_eq!(retained.borrow().get(&key).unwrap().buffer.text(), source);
    }

    #[gpui::test]
    fn multi_cursor_adds_occurrences_types_and_undoes_as_one_step(cx: &mut gpui::TestAppContext) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "multi.txt".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some("foo foo foo\n".into()));
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        let press = |cx: &mut gpui::VisualTestContext, key: &str| {
            cx.simulate_keystrokes(key);
        };
        retained
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(0, 3));
        draw(cx);
        press(cx, "cmd-d");
        press(cx, "cmd-d");
        draw(cx);
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.selection_ranges(), vec![0..3, 4..7, 8..11]);
            assert_eq!(editor.extra_cursors, vec![4..7, 8..11]);
        });
        editor.update_in(cx, |editor, window, cx| {
            editor.replace_text_in_range(None, "x", window, cx)
        });
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "x x x\n"
        );
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.extra_cursors, vec![3..3, 5..5]);
            assert!(editor.selection_ranges()[0].is_empty());
        });
        press(cx, "cmd-z");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "foo foo foo\n"
        );
        editor.read_with(cx, |editor, _| assert!(editor.extra_cursors.is_empty()));
    }

    #[gpui::test]
    fn multi_cursor_select_all_occurrences_uses_find_options_and_one_undo_step(
        cx: &mut gpui::TestAppContext,
    ) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "select-all.txt".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some("foo foo Foo\n".into()));
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        retained
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(0, 3));
        draw(cx);
        cx.simulate_keystrokes("cmd-shift-l");
        draw(cx);
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.selection_ranges(), vec![0..3, 4..7, 8..11]);
            assert_eq!(editor.extra_cursors, vec![4..7, 8..11]);
        });
        editor.update_in(cx, |editor, window, cx| {
            editor.replace_text_in_range(None, "x", window, cx)
        });
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "x x x\n"
        );
        cx.simulate_keystrokes("cmd-z");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "foo foo Foo\n"
        );
    }

    #[gpui::test]
    fn multi_cursor_select_all_from_collapsed_caret_is_case_sensitive_whole_word(
        cx: &mut gpui::TestAppContext,
    ) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "select-word.txt".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some("Foo foo foobar foo\n".into()));
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        retained
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(5, 5));
        draw(cx);
        cx.simulate_keystrokes("cmd-shift-l");
        draw(cx);
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.selection_ranges(), vec![4..7, 15..18]);
            assert_eq!(editor.extra_cursors, vec![15..18]);
        });
    }

    #[test]
    fn previous_find_match_searches_before_the_earliest_selection_without_wrapping() {
        let text = "foo foo foo foo";
        let one =
            |range: std::ops::Range<usize>| std::iter::once(range).collect::<Vec<_>>();
        assert_eq!(previous_occurrence(text, &one(4..7), "foo"), Some(0..3));
        assert_eq!(previous_occurrence(text, &one(8..11), "foo"), Some(4..7));
        assert_eq!(
            previous_occurrence(text, &[8..11, 4..7], "foo"),
            Some(0..3),
            "the earliest current selection bounds the backward search"
        );
        assert_eq!(previous_occurrence(text, &one(0..3), "foo"), None);
        assert_eq!(previous_occurrence(text, &[], "foo"), None);
        assert_eq!(previous_occurrence(text, &one(4..7), ""), None);
        assert!(
            palette_matches("previous find match")
                .contains(&"Add Selection to Previous Find Match")
        );
    }

    #[test]
    fn next_find_match_search_uses_the_latest_selection_without_wrapping() {
        let text = "foo foo foo foo";
        let one =
            |range: std::ops::Range<usize>| std::iter::once(range).collect::<Vec<_>>();
        assert_eq!(next_occurrence_after(text, &one(0..3), "foo"), Some(4..7));
        assert_eq!(
            next_occurrence_after(text, &[4..7, 8..11], "foo"),
            Some(12..15),
            "the latest selection end bounds the forward search"
        );
        assert_eq!(next_occurrence_after(text, &one(12..15), "foo"), None);
        assert_eq!(next_occurrence_after(text, &[], "foo"), None);
        assert_eq!(next_occurrence_after(text, &one(0..3), ""), None);
        assert!(palette_matches("add selection to next").contains(
            &"Add Selection to Next Find Match"
        ));
        assert!(palette_matches("move last selection to next").contains(
            &"Move Last Selection to Next Find Match"
        ));
        assert!(palette_matches("move last selection to previous").contains(
            &"Move Last Selection to Previous Find Match"
        ));
    }

    #[test]
    fn add_cursors_to_line_ends_matches_monaco_selection_rules() {
        let text = "alpha\nbeta\ngamma\n";
        let starts = [0, 6, 11, 17];
        let one =
            |range: std::ops::Range<usize>| std::iter::once(range).collect::<Vec<_>>();
        assert_eq!(
            line_end_cursor_targets(&starts, text.len(), &one(2..2)),
            Vec::<usize>::new(),
            "collapsed selections produce no cursors"
        );
        assert_eq!(
            line_end_cursor_targets(&starts, text.len(), &one(2..4)),
            vec![4],
            "a single-line selection collapses to its end column"
        );
        assert_eq!(
            line_end_cursor_targets(&starts, text.len(), &one(0..6)),
            vec![5],
            "an end column of 1 does not add a cursor on the final line"
        );
        assert_eq!(
            line_end_cursor_targets(&starts, text.len(), &one(1..16)),
            vec![5, 10, 16]
        );
        assert_eq!(
            line_end_cursor_targets(&starts, text.len(), &one(0..8)),
            vec![5, 8]
        );
        assert_eq!(
            line_end_cursor_targets(&starts, text.len(), &[2..4, 6..11]),
            vec![4, 10]
        );
        assert!(palette_matches("line ends").contains(&"Add Cursors to Line Ends"));
    }

    #[gpui::test]
    fn expand_line_selection_shortcut_grows_whole_lines_for_all_cursors(
        cx: &mut gpui::TestAppContext,
    ) {
        use super::*;
        assert_eq!(expand_line_range("one\ntwo\nthree", 1..1), 0..4);
        assert_eq!(expand_line_range("one\ntwo\nthree", 0..4), 0..8);
        assert_eq!(expand_line_range("one\ntwo\nthree", 0..8), 0..13);
        assert_eq!(expand_line_range("one\ntwo\nthree", 5..10), 4..13);

        let key = DocumentKey::new("/fixture".into(), "expand-line.txt".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some("one\ntwo\nthree".into()));
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        retained
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(1, 1));
        draw(cx);
        cx.simulate_keystrokes("cmd-l");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.selection(),
            0..4
        );
        cx.simulate_keystrokes("cmd-l");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.selection(),
            0..8
        );
        cx.simulate_keystrokes("cmd-l");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.selection(),
            0..13
        );

        retained
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(5, 10));
        editor.update(cx, |editor, _| {
            editor.extra_cursors = std::iter::once(9..9).collect();
        });
        draw(cx);
        cx.simulate_keystrokes("cmd-l");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.selection(),
            4..13
        );
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.extra_cursors, vec![8..13]);
        });
    }

    #[gpui::test]
    fn add_selection_to_previous_find_match_palette_expands_leftward(
        cx: &mut gpui::TestAppContext,
    ) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "previous-match.txt".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some("foo foo foo".into()));
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        let palette = |cx: &mut gpui::VisualTestContext| {
            cx.simulate_keystrokes("f1");
            draw(cx);
            editor.update_in(cx, |editor, _window, cx| {
                editor.palette_query.update(cx, |input, cx| {
                    input.set_text("previous find match".into(), cx)
                });
            });
            draw(cx);
            cx.simulate_keystrokes("enter");
            draw(cx);
        };

        retained
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(8, 11));
        draw(cx);
        palette(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.selection(),
            8..11
        );
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.extra_cursors, vec![4..7]);
        });

        palette(cx);
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.extra_cursors, vec![0..3, 4..7]);
        });

        palette(cx);
        editor.read_with(cx, |editor, _| {
            assert_eq!(
                editor.extra_cursors,
                vec![0..3, 4..7],
                "the backward search does not wrap"
            );
        });

        editor.update(cx, |editor, _| editor.extra_cursors.clear());
        retained
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(9, 9));
        draw(cx);
        palette(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.selection(),
            8..11,
            "a collapsed caret first selects its word"
        );
        editor.read_with(cx, |editor, _| assert!(editor.extra_cursors.is_empty()));
    }

    #[gpui::test]
    fn add_selection_to_next_find_match_palette_expands_rightward(
        cx: &mut gpui::TestAppContext,
    ) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "next-match.txt".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some("foo foo foo foo".into()));
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        let palette = |cx: &mut gpui::VisualTestContext| {
            cx.simulate_keystrokes("f1");
            draw(cx);
            editor.update_in(cx, |editor, _window, cx| {
                editor.palette_query.update(cx, |input, cx| {
                    input.set_text("add selection to next".into(), cx)
                });
            });
            draw(cx);
            cx.simulate_keystrokes("enter");
            draw(cx);
        };

        retained
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(0, 3));
        draw(cx);
        palette(cx);
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.extra_cursors, vec![4..7]);
        });
        palette(cx);
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.extra_cursors, vec![4..7, 8..11]);
        });
        palette(cx);
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.extra_cursors, vec![4..7, 8..11, 12..15]);
        });
        palette(cx);
        editor.read_with(cx, |editor, _| {
            assert_eq!(
                editor.extra_cursors,
                vec![4..7, 8..11, 12..15],
                "the forward search does not wrap"
            );
        });

        editor.update(cx, |editor, _| editor.extra_cursors.clear());
        retained
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(5, 5));
        draw(cx);
        palette(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.selection(),
            4..7,
            "a collapsed caret first selects its word"
        );
        editor.read_with(cx, |editor, _| assert!(editor.extra_cursors.is_empty()));
        palette(cx);
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.extra_cursors, vec![8..11]);
        });
    }

    #[gpui::test]
    fn move_last_selection_to_find_match_shortcuts_and_palette(
        cx: &mut gpui::TestAppContext,
    ) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "move-match.txt".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some("foo foo foo foo".into()));
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        let extras =
            |range: std::ops::Range<usize>| std::iter::once(range).collect::<Vec<_>>();
        let palette = |query: &str, cx: &mut gpui::VisualTestContext| {
            cx.simulate_keystrokes("f1");
            draw(cx);
            editor.update_in(cx, |editor, _window, cx| {
                editor
                    .palette_query
                    .update(cx, |input, cx| input.set_text(query.into(), cx));
            });
            draw(cx);
            cx.simulate_keystrokes("enter");
            draw(cx);
        };

        retained
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(0, 3));
        editor.update(cx, |editor, _| editor.extra_cursors = extras(4..7));
        draw(cx);
        cx.simulate_keystrokes("cmd-k");
        cx.simulate_keystrokes("cmd-d");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.selection(),
            0..3
        );
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.extra_cursors, vec![8..11]);
        });

        cx.simulate_keystrokes("cmd-k");
        cx.simulate_keystrokes("cmd-d");
        draw(cx);
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.extra_cursors, vec![12..15]);
        });

        editor.update(cx, |editor, _| editor.extra_cursors.clear());
        retained
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(0, 3));
        draw(cx);
        cx.simulate_keystrokes("cmd-k");
        cx.simulate_keystrokes("cmd-d");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.selection(),
            4..7,
            "a lone primary selection moves itself"
        );
        editor.read_with(cx, |editor, _| assert!(editor.extra_cursors.is_empty()));

        retained
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(8, 11));
        draw(cx);
        palette("move last selection to previous", cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.selection(),
            4..7
        );
        editor.read_with(cx, |editor, _| assert!(editor.extra_cursors.is_empty()));

        retained
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(4, 7));
        editor.update(cx, |editor, _| editor.extra_cursors = extras(8..11));
        draw(cx);
        palette("move last selection to previous", cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.selection(),
            0..3
        );
        editor.read_with(cx, |editor, _| {
            assert_eq!(
                editor.extra_cursors,
                vec![8..11],
                "moving the earliest primary preserves later selections"
            );
        });

        editor.update(cx, |editor, _| editor.extra_cursors.clear());
        retained
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(5, 5));
        draw(cx);
        cx.simulate_keystrokes("cmd-k");
        cx.simulate_keystrokes("cmd-d");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.selection(),
            4..7,
            "a collapsed caret first selects its word"
        );
    }

    #[gpui::test]
    fn add_cursors_to_line_ends_shortcut_replaces_selections_with_line_cursors(
        cx: &mut gpui::TestAppContext,
    ) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "line-ends.txt".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some("alpha\nbeta\ngamma\n".into()));
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };

        retained
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(1, 16));
        draw(cx);
        cx.simulate_keystrokes("shift-alt-i");
        draw(cx);
        assert_eq!(retained.borrow().get(&key).unwrap().buffer.caret(), 5);
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.extra_cursors, vec![10..10, 16..16]);
        });

        editor.update(cx, |editor, _| editor.extra_cursors.clear());
        retained
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(2, 4));
        draw(cx);
        cx.simulate_keystrokes("shift-alt-i");
        draw(cx);
        assert_eq!(retained.borrow().get(&key).unwrap().buffer.caret(), 4);
        editor.read_with(cx, |editor, _| assert!(editor.extra_cursors.is_empty()));

        editor.update(cx, |editor, _| editor.extra_cursors.clear());
        retained
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(6, 6));
        draw(cx);
        cx.simulate_keystrokes("shift-alt-i");
        draw(cx);
        assert_eq!(retained.borrow().get(&key).unwrap().buffer.caret(), 6);
        editor.read_with(cx, |editor, _| assert!(editor.extra_cursors.is_empty()));
    }

    #[test]
    fn add_cursors_to_top_and_bottom_replicate_primary_columns() {
        let text = "alpha\nbeta\ngamma";
        let starts = [0, 6, 11];
        assert_eq!(
            line_edge_cursor_targets(text, &starts, 2..4, true),
            vec![2..4, 8..10, 13..15]
        );
        assert_eq!(
            line_edge_cursor_targets(text, &starts, 2..4, false),
            vec![2..4],
            "the first line has no lines above it"
        );
        assert_eq!(
            line_edge_cursor_targets(text, &starts, 8..10, false),
            vec![8..10, 2..4],
            "top cursors are generated current-line first"
        );
        assert_eq!(
            line_edge_cursor_targets(text, &starts, 4..4, true),
            vec![4..4, 10..10, 15..15],
            "short lines clamp columns to the line end"
        );
        assert_eq!(
            line_edge_cursor_targets(text, &starts, 2..8, true),
            vec![2..2, 8..8, 13..13],
            "a multi-line primary replicates its column pair"
        );
        assert!(palette_matches("cursors to top").contains(&"Add Cursors to Top"));
        assert!(palette_matches("cursors to bottom").contains(&"Add Cursors to Bottom"));
    }

    #[gpui::test]
    fn add_cursors_to_top_and_bottom_palette_commands_replicate_columns(
        cx: &mut gpui::TestAppContext,
    ) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "edge-cursors.txt".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some("alpha\nbeta\ngamma".into()));
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        let palette = |query: &str, cx: &mut gpui::VisualTestContext| {
            cx.simulate_keystrokes("f1");
            draw(cx);
            editor.update_in(cx, |editor, _window, cx| {
                editor
                    .palette_query
                    .update(cx, |input, cx| input.set_text(query.into(), cx));
            });
            draw(cx);
            cx.simulate_keystrokes("enter");
            draw(cx);
        };

        retained
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(2, 4));
        draw(cx);
        palette("cursors to bottom", cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.selection(),
            2..4
        );
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.extra_cursors, vec![8..10, 13..15]);
        });

        editor.update(cx, |editor, _| editor.extra_cursors.clear());
        retained
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(8, 10));
        draw(cx);
        palette("cursors to top", cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.selection(),
            8..10
        );
        editor.read_with(cx, |editor, _| assert_eq!(editor.extra_cursors, vec![2..4]));
    }

    #[gpui::test]
    fn multi_cursor_add_above_and_below_duplicates_selections(
        cx: &mut gpui::TestAppContext,
    ) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "add-cursor.txt".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some("one\ntwo\nthree\n".into()));
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        retained
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(7, 7));
        draw(cx);
        cx.simulate_keystrokes("cmd-alt-down");
        draw(cx);
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.extra_cursors, vec![11..11]);
        });
        cx.simulate_keystrokes("cmd-alt-up");
        draw(cx);
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.selection_ranges(), vec![3..3, 7..7, 11..11]);
        });
        editor.update_in(cx, |editor, window, cx| {
            editor.replace_text_in_range(None, "X", window, cx)
        });
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "oneX\ntwoX\nthrXee\n"
        );
        cx.simulate_keystrokes("cmd-z");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "one\ntwo\nthree\n"
        );

        retained
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(4, 7));
        draw(cx);
        cx.simulate_keystrokes("cmd-alt-down");
        draw(cx);
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.extra_cursors, vec![8..11]);
        });
        editor.update_in(cx, |editor, window, cx| {
            editor.replace_text_in_range(None, "x", window, cx)
        });
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "one\nx\nxee\n"
        );
    }

    #[gpui::test]
    fn problem_navigation_shortcuts_visit_and_wrap_diagnostics(
        cx: &mut gpui::TestAppContext,
    ) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "problems.txt".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some("aaa\nbbb\nccc\n".into()));
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        editor.update(cx, |editor, cx| {
            editor.set_validation_diagnostics(
                vec![
                    crate::diagnostics::Diagnostic {
                        source: "W3C",
                        kind: crate::diagnostics::DiagnosticKind::Validation,
                        line: 1,
                        column: 2,
                        message: "first".into(),
                    },
                    crate::diagnostics::Diagnostic {
                        source: "W3C",
                        kind: crate::diagnostics::DiagnosticKind::Validation,
                        line: 3,
                        column: 2,
                        message: "second".into(),
                    },
                ],
                cx,
            );
        });
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        retained
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(0, 0));
        draw(cx);
        cx.simulate_keystrokes("f8");
        draw(cx);
        assert_eq!(retained.borrow().get(&key).unwrap().buffer.caret(), 1);
        cx.simulate_keystrokes("f8");
        draw(cx);
        assert_eq!(retained.borrow().get(&key).unwrap().buffer.caret(), 9);
        cx.simulate_keystrokes("f8");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.caret(),
            1,
            "next wraps to the first diagnostic"
        );
        cx.simulate_keystrokes("shift-f8");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.caret(),
            9,
            "previous wraps to the last diagnostic"
        );
    }

    #[gpui::test]
    fn indent_and_outdent_shortcuts_shift_lines_and_follow_the_caret(
        cx: &mut gpui::TestAppContext,
    ) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "indent.txt".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some("a\nb\nc\n".into()));
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        retained
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(0, 0));
        draw(cx);
        cx.simulate_keystrokes("cmd-]");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "  a\nb\nc\n"
        );
        assert_eq!(retained.borrow().get(&key).unwrap().buffer.caret(), 2);
        cx.simulate_keystrokes("cmd-[");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "a\nb\nc\n"
        );
        assert_eq!(retained.borrow().get(&key).unwrap().buffer.caret(), 0);

        retained
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(0, 4));
        draw(cx);
        cx.simulate_keystrokes("cmd-]");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "  a\n  b\nc\n"
        );
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.selection(),
            0..8
        );
    }

    #[gpui::test]
    fn command_palette_runs_sort_and_reverse_commands(cx: &mut gpui::TestAppContext) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "palette.txt".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents
            .borrow_mut()
            .open(1, key.clone(), true);
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some("b\na\nc\n".into()));
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        retained
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(0, 0));
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        cx.simulate_keystrokes("f1");
        draw(cx);
        editor.read_with(cx, |editor, _| assert!(editor.palette_open));
        editor.update_in(cx, |editor, _window, cx| {
            editor
                .palette_query
                .update(cx, |input, cx| input.set_text("ascending".into(), cx));
        });
        draw(cx);
        editor.read_with(cx, |editor, cx| {
            assert_eq!(editor.palette_items(cx), vec!["Sort Lines Ascending"]);
        });
        cx.simulate_keystrokes("enter");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "a\nb\nc\n"
        );

        cx.simulate_keystrokes("f1");
        draw(cx);
        editor.update_in(cx, |editor, _window, cx| {
            editor
                .palette_query
                .update(cx, |input, cx| input.set_text("reverse".into(), cx));
        });
        draw(cx);
        cx.simulate_keystrokes("enter");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "c\nb\na\n"
        );
    }

    #[gpui::test]
    fn command_palette_runs_case_and_transpose_commands(
        cx: &mut gpui::TestAppContext,
    ) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "palette-case.txt".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some("hello world".into()));
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        retained
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(0, 5));
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        cx.simulate_keystrokes("f1");
        editor.update_in(cx, |editor, _window, cx| {
            editor
                .palette_query
                .update(cx, |input, cx| input.set_text("uppercase".into(), cx));
        });
        draw(cx);
        cx.simulate_keystrokes("enter");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "HELLO world"
        );

        cx.simulate_keystrokes("f1");
        editor.update_in(cx, |editor, _window, cx| {
            editor
                .palette_query
                .update(cx, |input, cx| input.set_text("title case".into(), cx));
        });
        draw(cx);
        cx.simulate_keystrokes("enter");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "Hello world"
        );

        retained
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(6, 6));
        cx.simulate_keystrokes("f1");
        editor.update_in(cx, |editor, _window, cx| {
            editor
                .palette_query
                .update(cx, |input, cx| input.set_text("transpose".into(), cx));
        });
        draw(cx);
        cx.simulate_keystrokes("enter");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "Hellow orld"
        );
    }

    #[gpui::test]
    fn command_palette_runs_snake_camel_pascal_and_kebab_case(
        cx: &mut gpui::TestAppContext,
    ) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "palette-word-case.txt".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        let source = "HelloWorld_test value";
        documents.borrow_mut().open(1, key.clone(), true);
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some(source.into()));
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        let mut run_case = |query: &str, expected: &str| {
            retained.borrow_mut().edit(&key, |buffer| {
                let length = buffer.text().len();
                buffer.replace(0..length, source);
                buffer.select(0, source.len());
            });
            draw(cx);
            cx.simulate_keystrokes("f1");
            editor.update_in(cx, |editor, _window, cx| {
                editor
                    .palette_query
                    .update(cx, |input, cx| input.set_text(query.into(), cx));
            });
            draw(cx);
            cx.simulate_keystrokes("enter");
            draw(cx);
            assert_eq!(
                retained.borrow().get(&key).unwrap().buffer.text(),
                expected
            );
        };
        run_case("snake case", "hello_world_test value");
        run_case("camel case", "helloWorldTestValue");
        run_case("pascal case", "HelloWorldTestValue");
        run_case("kebab case", "hello-world-test value");
    }

    #[gpui::test]
    fn tab_and_shift_tab_indent_lines_and_jump_to_tab_stops(
        cx: &mut gpui::TestAppContext,
    ) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "tab.txt".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some("a\nb\n".into()));
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        retained
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(0, 4));
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        cx.simulate_keystrokes("tab");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "  a\n  b\n"
        );
        cx.simulate_keystrokes("shift-tab");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "a\nb\n"
        );

        retained.borrow_mut().edit(&key, |buffer| {
            let length = buffer.text().len();
            buffer.replace(0..length, "ab");
            buffer.select(1, 1);
        });
        draw(cx);
        cx.simulate_keystrokes("tab");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "a b"
        );
        assert_eq!(retained.borrow().get(&key).unwrap().buffer.caret(), 2);

        retained.borrow_mut().edit(&key, |buffer| {
            let length = buffer.text().len();
            buffer.replace(0..length, "ab");
            buffer.select(0, 1);
        });
        draw(cx);
        cx.simulate_keystrokes("tab");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "  b"
        );
    }

    #[gpui::test]
    fn command_palette_runs_duplicate_and_select_to_bracket(
        cx: &mut gpui::TestAppContext,
    ) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "palette-extra.txt".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some("abc\ndef".into()));
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        retained
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(0, 2));
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        cx.simulate_keystrokes("f1");
        editor.update_in(cx, |editor, _window, cx| {
            editor
                .palette_query
                .update(cx, |input, cx| input.set_text("duplicate selection".into(), cx));
        });
        draw(cx);
        cx.simulate_keystrokes("enter");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "ababc\ndef"
        );
        assert_eq!(retained.borrow().get(&key).unwrap().buffer.selection(), 2..4);

        retained.borrow_mut().edit(&key, |buffer| {
            let length = buffer.text().len();
            buffer.replace(0..length, "call(a)");
            buffer.select(4, 4);
        });
        draw(cx);
        cx.simulate_keystrokes("f1");
        editor.update_in(cx, |editor, _window, cx| {
            editor
                .palette_query
                .update(cx, |input, cx| input.set_text("select to bracket".into(), cx));
        });
        draw(cx);
        cx.simulate_keystrokes("enter");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.selection(),
            4..7
        );
    }

    #[gpui::test]
    fn go_to_symbol_in_file_filters_and_jumps(cx: &mut gpui::TestAppContext) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "symbols-in-file.ts".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        let source = "function alpha() {}\nconst beta = 1;\nclass Gamma {}";
        documents.borrow_mut().open(1, key.clone(), true);
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some(source.into()));
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        cx.simulate_keystrokes("cmd-shift-o");
        draw(cx);
        editor.read_with(cx, |editor, _| {
            assert!(editor.symbols_open);
            assert!(editor.symbols_filter_active);
            assert!(editor.symbols.len() >= 3);
        });
        for ch in ["b", "e", "t", "a"] {
            cx.simulate_keystrokes(ch);
        }
        draw(cx);
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.symbols.len(), 1);
            assert!(editor.symbols[0].preview.contains("beta"));
        });
        cx.simulate_keystrokes("enter");
        draw(cx);
        editor.read_with(cx, |editor, _| assert!(!editor.symbols_open));
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.caret(),
            source.find("beta").unwrap()
        );
    }

    #[gpui::test]
    fn workspace_symbols_filter_accepts_typing_and_jumps(cx: &mut gpui::TestAppContext) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "workspace-symbols.ts".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        let source = "function alpha() {}\nconst beta = 1;";
        documents.borrow_mut().open(1, key.clone(), true);
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some(source.into()));
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        let seen = Rc::new(std::cell::Cell::new(None::<(DocumentKey, usize)>));
        let sink = seen.clone();
        let _subscription = cx.update(|_, cx| {
            cx.subscribe(&editor, move |_, event: &OpenSymbol, _| {
                sink.set(Some((event.key.clone(), event.offset)));
            })
        });
        retained
            .borrow_mut()
            .edit(&key, |buffer| {
                let caret = source.find("beta").unwrap() + 1;
                buffer.select(caret, caret);
            });
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        cx.simulate_keystrokes("cmd-t");
        draw(cx);
        editor.read_with(cx, |editor, _| {
            assert!(editor.workspace_symbols_open);
            assert!(editor.workspace_symbols_filter_active);
        });
        for ch in ["a", "l", "p", "h", "a"] {
            cx.simulate_keystrokes(ch);
        }
        draw(cx);
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.workspace_symbols.len(), 1);
            assert_eq!(editor.workspace_symbols[0].name, "alpha");
        });
        cx.simulate_keystrokes("enter");
        draw(cx);
        editor.read_with(cx, |editor, _| assert!(!editor.workspace_symbols_open));
        assert_eq!(
            seen.take(),
            Some((key, source.find("alpha").unwrap()))
        );
    }

    #[gpui::test]
    fn remove_brackets_shortcut_deletes_the_matching_pair(cx: &mut gpui::TestAppContext) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "remove-brackets.txt".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some("call(a)".into()));
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        retained
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(5, 5));
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        cx.simulate_keystrokes("cmd-alt-backspace");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "calla"
        );
        assert_eq!(retained.borrow().get(&key).unwrap().buffer.caret(), 4);
    }

    #[gpui::test]
    fn go_to_bracket_shortcut_jumps_to_partner_and_next_bracket(
        cx: &mut gpui::TestAppContext,
    ) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "brackets.txt".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some("call(a[b]{c})".into()));
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        retained
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(4, 4));
        draw(cx);
        cx.simulate_keystrokes("cmd-shift-\\");
        draw(cx);
        assert_eq!(retained.borrow().get(&key).unwrap().buffer.caret(), 12);
        cx.simulate_keystrokes("cmd-shift-\\");
        draw(cx);
        assert_eq!(retained.borrow().get(&key).unwrap().buffer.caret(), 4);

        retained
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(0, 0));
        draw(cx);
        cx.simulate_keystrokes("cmd-shift-\\");
        draw(cx);
        assert_eq!(retained.borrow().get(&key).unwrap().buffer.caret(), 4);
        cx.simulate_keystrokes("cmd-shift-\\");
        draw(cx);
        assert_eq!(retained.borrow().get(&key).unwrap().buffer.caret(), 12);
    }

    #[gpui::test]
    fn delete_all_shortcuts_follow_line_boundaries(cx: &mut gpui::TestAppContext) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "delete-all.txt".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents
            .borrow_mut()
            .open(1, key.clone(), true);
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some("abc\ndef".into()));
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        retained
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(1, 1));
        draw(cx);
        cx.simulate_keystrokes("cmd-backspace");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "bc\ndef"
        );
        assert_eq!(retained.borrow().get(&key).unwrap().buffer.caret(), 0);

        cx.simulate_keystrokes("cmd-z");
        draw(cx);
        retained
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(3, 3));
        draw(cx);
        cx.simulate_keystrokes("ctrl-k");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "abcdef"
        );
        assert_eq!(retained.borrow().get(&key).unwrap().buffer.caret(), 3);

        cx.simulate_keystrokes("cmd-z");
        draw(cx);
        retained
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(4, 4));
        draw(cx);
        cx.simulate_keystrokes("cmd-backspace");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "abcdef"
        );
        assert_eq!(retained.borrow().get(&key).unwrap().buffer.caret(), 3);

        cx.simulate_keystrokes("cmd-z");
        draw(cx);
        retained
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(3, 3));
        draw(cx);
        cx.simulate_keystrokes("cmd-delete");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "abcdef"
        );
        assert_eq!(retained.borrow().get(&key).unwrap().buffer.caret(), 3);
    }

    #[gpui::test]
    fn trim_trailing_whitespace_chord_skips_regex_literals(
        cx: &mut gpui::TestAppContext,
    ) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "trim-regex.ts".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents.borrow_mut().finish_load(
            1,
            &key.rel,
            Some("const re = /abc  \nconst x = 1  ".into()),
        );
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        retained
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(0, 0));
        draw(cx);
        cx.simulate_keystrokes("cmd-k");
        cx.simulate_keystrokes("cmd-x");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "const re = /abc  \nconst x = 1"
        );
        assert_eq!(retained.borrow().get(&key).unwrap().buffer.caret(), 0);
    }

    #[gpui::test]
    fn trim_trailing_whitespace_chord_trims_the_document(
        cx: &mut gpui::TestAppContext,
    ) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "trim.txt".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some("a  \nb\t\nc  ".into()));
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        retained
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(0, 0));
        draw(cx);
        cx.simulate_keystrokes("cmd-k");
        cx.simulate_keystrokes("cmd-x");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "a\nb\nc"
        );
        assert_eq!(retained.borrow().get(&key).unwrap().buffer.caret(), 0);
    }

    #[gpui::test]
    fn join_lines_shortcut_joins_and_moves_the_caret(cx: &mut gpui::TestAppContext) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "join.txt".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some("hello\nworld".into()));
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        retained
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(1, 1));
        draw(cx);
        cx.simulate_keystrokes("ctrl-j");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "hello world"
        );
        assert_eq!(retained.borrow().get(&key).unwrap().buffer.caret(), 5);

        cx.simulate_keystrokes("ctrl-j");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "hello world",
            "joining on the last line is a no-op"
        );
    }

    #[gpui::test]
    fn insert_line_auto_indents_after_opening_lines(cx: &mut gpui::TestAppContext) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "indent-insert.ts".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some("  if (ok) {\n  x\n}".into()));
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        retained
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(11, 11));
        draw(cx);
        cx.simulate_keystrokes("cmd-enter");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "  if (ok) {\n    \n  x\n}"
        );
        assert_eq!(retained.borrow().get(&key).unwrap().buffer.caret(), 16);
    }

    #[gpui::test]
    fn move_line_reindents_into_the_destination_context(
        cx: &mut gpui::TestAppContext,
    ) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "indent-move.ts".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some("if (x) {\n}\nb\nc\n".into()));
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        retained
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(11, 11));
        draw(cx);
        cx.simulate_keystrokes("alt-up");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "if (x) {\n  b\n}\nc\n"
        );
        assert_eq!(retained.borrow().get(&key).unwrap().buffer.caret(), 9);
    }

    #[gpui::test]
    fn insert_and_delete_line_shortcuts_use_monaco_bindings(
        cx: &mut gpui::TestAppContext,
    ) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "lines.txt".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some("a\nb\nc\n".into()));
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        retained
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(2, 2));
        draw(cx);
        cx.simulate_keystrokes("cmd-enter");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "a\nb\n\nc\n"
        );
        assert_eq!(retained.borrow().get(&key).unwrap().buffer.caret(), 4);

        cx.simulate_keystrokes("cmd-z");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "a\nb\nc\n"
        );
        cx.simulate_keystrokes("cmd-shift-enter");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "a\n\nb\nc\n"
        );
        assert_eq!(retained.borrow().get(&key).unwrap().buffer.caret(), 2);

        cx.simulate_keystrokes("cmd-shift-k");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "a\nb\nc\n"
        );
        cx.simulate_keystrokes("cmd-shift-k");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "a\nc\n"
        );
        assert_eq!(retained.borrow().get(&key).unwrap().buffer.caret(), 2);
    }

    #[gpui::test]
    fn copy_line_shortcuts_duplicate_around_the_caret_line(
        cx: &mut gpui::TestAppContext,
    ) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "copy.txt".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some("first\nsecond\n".into()));
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        retained
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(2, 2));
        draw(cx);
        cx.simulate_keystrokes("shift-alt-down");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "first\nfirst\nsecond\n"
        );
        assert_eq!(retained.borrow().get(&key).unwrap().buffer.caret(), 8);

        cx.simulate_keystrokes("shift-alt-up");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "first\nfirst\nfirst\nsecond\n"
        );
        assert_eq!(retained.borrow().get(&key).unwrap().buffer.caret(), 8);
    }

    #[gpui::test]
    fn move_line_shortcuts_reorder_the_caret_line_and_follow_it(
        cx: &mut gpui::TestAppContext,
    ) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "move.txt".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some("a\nb\nc\n".into()));
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        retained
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(2, 2));
        draw(cx);
        cx.simulate_keystrokes("alt-down");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "a\nc\nb\n"
        );
        assert_eq!(retained.borrow().get(&key).unwrap().buffer.caret(), 4);

        cx.simulate_keystrokes("alt-up");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "a\nb\nc\n"
        );
        assert_eq!(retained.borrow().get(&key).unwrap().buffer.caret(), 2);

        cx.simulate_keystrokes("alt-up");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "b\na\nc\n"
        );
        assert_eq!(retained.borrow().get(&key).unwrap().buffer.caret(), 0);

        retained
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(4, 5));
        draw(cx);
        cx.simulate_keystrokes("alt-up");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "b\nc\na\n"
        );
        let selection = retained.borrow().get(&key).unwrap().buffer.selection();
        assert_eq!(selection, 2..3);
    }

    #[gpui::test]
    fn goto_line_shortcut_opens_moves_caret_and_escape_closes(
        cx: &mut gpui::TestAppContext,
    ) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "goto.txt".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents.borrow_mut().finish_load(
            1,
            &key.rel,
            Some("line 1\nline 2\nline 3\nline 4\nline 5\n".into()),
        );
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        cx.simulate_keystrokes("ctrl-g");
        draw(cx);
        editor.read_with(cx, |editor, _| assert!(editor.goto_open));

        editor.update_in(cx, |editor, _window, cx| {
            editor
                .goto_input
                .update(cx, |input, cx| input.set_text("3:6".into(), cx));
        });
        draw(cx);
        cx.simulate_keystrokes("enter");
        draw(cx);
        editor.read_with(cx, |editor, _| assert!(!editor.goto_open));
        assert_eq!(retained.borrow().get(&key).unwrap().buffer.caret(), 19);

        cx.simulate_keystrokes("ctrl-g");
        draw(cx);
        editor.read_with(cx, |editor, _| assert!(editor.goto_open));
        cx.simulate_keystrokes("escape");
        draw(cx);
        editor.read_with(cx, |editor, _| assert!(!editor.goto_open));
    }

    #[gpui::test]
    fn multi_cursor_backspace_deletes_all_selections_and_escape_clears_extras(
        cx: &mut gpui::TestAppContext,
    ) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "multi-delete.txt".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some("foo foo foo\n".into()));
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        let press = |cx: &mut gpui::VisualTestContext, key: &str| {
            cx.simulate_keystrokes(key);
        };
        retained
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(0, 3));
        draw(cx);
        press(cx, "cmd-d");
        press(cx, "cmd-d");
        press(cx, "backspace");
        draw(cx);
        assert_eq!(retained.borrow().get(&key).unwrap().buffer.text(), "  \n");
        press(cx, "cmd-z");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "foo foo foo\n"
        );
        press(cx, "cmd-d");
        press(cx, "escape");
        draw(cx);
        editor.read_with(cx, |editor, _| {
            assert!(editor.extra_cursors.is_empty());
            assert_eq!(editor.selection_ranges(), vec![0..3]);
        });
    }

    #[gpui::test]
    fn workspace_references_are_file_qualified_and_jump_across_documents(
        cx: &mut gpui::TestAppContext,
    ) {
        use super::*;
        let a = DocumentKey::new("/fixture".into(), "a.js".into());
        let b = DocumentKey::new("/fixture".into(), "b.js".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, a.clone(), true);
        documents
            .borrow_mut()
            .finish_load(1, &a.rel, Some("function foo() {}\nfoo();\n".into()));
        documents.borrow_mut().open(2, b.clone(), true);
        documents
            .borrow_mut()
            .finish_load(2, &b.rel, Some("foo();\n".into()));
        documents.borrow_mut().activate(&a);
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(a.clone(), documents.clone(), cx);
            window.focus(&editor.focus, cx);
            editor
        });
        documents
            .borrow_mut()
            .edit(&a, |buffer| buffer.select(9, 9));
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        cx.simulate_keystrokes("shift-f12");
        draw(cx);
        editor.read_with(cx, |editor, _| {
            assert!(editor.workspace_symbols_open);
            assert!(editor.workspace_symbols_references);
            assert_eq!(editor.workspace_symbols_title, "References for foo");
            assert_eq!(editor.workspace_symbols.len(), 3);
            assert_eq!(editor.workspace_symbols[0].key, a);
            assert_eq!(editor.workspace_symbols[2].key, b);
        });
        assert!(cx.debug_bounds("editor-workspace-symbols").is_some());
        assert!(cx.debug_bounds("editor-workspace-symbol-0").is_some());
        assert!(cx.debug_bounds("editor-workspace-symbol-2").is_some());

        let seen = Rc::new(std::cell::Cell::new(None::<(DocumentKey, usize)>));
        let sink = seen.clone();
        let _subscription = cx.update(|_, cx| {
            cx.subscribe(&editor, move |_, event: &OpenSymbol, _| {
                sink.set(Some((event.key.clone(), event.offset)));
            })
        });
        cx.simulate_keystrokes("down down enter");
        draw(cx);
        assert_eq!(seen.take(), Some((b, 0)));
        editor.read_with(cx, |editor, _| assert!(!editor.workspace_symbols_open));
    }

    #[gpui::test]
    fn go_to_definition_falls_back_to_another_open_document(cx: &mut gpui::TestAppContext) {
        use super::*;
        let a = DocumentKey::new("/fixture".into(), "caller.js".into());
        let b = DocumentKey::new("/fixture".into(), "definition.js".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, a.clone(), true);
        documents
            .borrow_mut()
            .finish_load(1, &a.rel, Some("gamma();\n".into()));
        documents.borrow_mut().open(2, b.clone(), true);
        documents
            .borrow_mut()
            .finish_load(2, &b.rel, Some("function gamma() {}\n".into()));
        documents.borrow_mut().activate(&a);
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(a.clone(), documents.clone(), cx);
            window.focus(&editor.focus, cx);
            editor
        });
        documents
            .borrow_mut()
            .edit(&a, |buffer| buffer.select(1, 1));
        let seen = Rc::new(std::cell::Cell::new(None::<(DocumentKey, usize)>));
        let sink = seen.clone();
        let _subscription = cx.update(|_, cx| {
            cx.subscribe(&editor, move |_, event: &OpenSymbol, _| {
                sink.set(Some((event.key.clone(), event.offset)));
            })
        });
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        cx.simulate_keystrokes("f12");
        draw(cx);
        assert_eq!(seen.take(), Some((b, 9)));
        editor.read_with(cx, |editor, _| {
            assert!(!editor.symbols_open);
            assert!(!editor.workspace_symbols_open);
        });
    }

    #[gpui::test]
    fn markup_fold_control_collapses_html_elements(cx: &mut gpui::TestAppContext) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "page.html".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents.borrow_mut().finish_load(
            1,
            &key.rel,
            Some("<div>\n  <p>one</p>\n  <p>two</p>\n</div>\ntail".into()),
        );
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        let fold = cx.debug_bounds("editor-fold-0").expect("html fold control");
        cx.simulate_click(fold.center(), Modifiers::default());
        draw(cx);
        editor.read_with(cx, |editor, _| {
            assert!(editor.folded.contains(&0));
            assert_eq!(editor.visible_lines, vec![0, 4]);
        });
        assert!(cx.debug_bounds("editor-row-1").is_none());
        assert!(cx.debug_bounds("editor-row-3").is_none());
        assert!(cx.debug_bounds("editor-row-4").is_some());
    }

    #[gpui::test]
    fn workspace_symbols_search_open_documents_and_emit_cross_file_targets(
        cx: &mut gpui::TestAppContext,
    ) {
        use super::*;
        let a = DocumentKey::new("/fixture".into(), "a.js".into());
        let b = DocumentKey::new("/fixture".into(), "b.js".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, a.clone(), true);
        documents.borrow_mut().finish_load(
            1,
            &a.rel,
            Some("gamma();\nfunction alpha() {}\n".into()),
        );
        documents.borrow_mut().open(2, b.clone(), true);
        documents
            .borrow_mut()
            .finish_load(2, &b.rel, Some("function gamma() {}\n".into()));
        documents.borrow_mut().activate(&a);
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(a.clone(), documents.clone(), cx);
            window.focus(&editor.focus, cx);
            editor
        });
        documents
            .borrow_mut()
            .edit(&a, |buffer| buffer.select(1, 1));
        let seen = Rc::new(std::cell::Cell::new(None::<(DocumentKey, usize)>));
        let sink = seen.clone();
        let _subscription = cx.update(|_, cx| {
            cx.subscribe(&editor, move |_, event: &OpenSymbol, _| {
                sink.set(Some((event.key.clone(), event.offset)));
            })
        });
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        cx.simulate_keystrokes("cmd-t");
        draw(cx);
        editor.read_with(cx, |editor, _| {
            assert!(editor.workspace_symbols_open);
            assert_eq!(editor.workspace_symbols.len(), 1);
            assert_eq!(editor.workspace_symbols[0].name, "gamma");
            assert_eq!(editor.workspace_symbols[0].key, b);
        });
        assert!(cx.debug_bounds("editor-workspace-symbols").is_some());
        assert!(cx.debug_bounds("editor-workspace-symbol-0").is_some());

        cx.simulate_keystrokes("enter");
        draw(cx);
        assert_eq!(seen.take(), Some((b, 9)));
        editor.read_with(cx, |editor, _| assert!(!editor.workspace_symbols_open));
    }

    #[gpui::test]
    fn go_to_definition_and_find_references_use_document_symbols(cx: &mut gpui::TestAppContext) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "symbols.js".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some("function foo() {}\nfoo();\n".into()));
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        retained
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(19, 19));
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        cx.simulate_keystrokes("f12");
        draw(cx);
        assert_eq!(
            retained
                .borrow()
                .get(&key)
                .unwrap()
                .buffer
                .selection()
                .start,
            9
        );
        editor.read_with(cx, |editor, _| assert!(!editor.symbols_open));

        retained
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(19, 19));
        draw(cx);
        let seen = Rc::new(std::cell::Cell::new(None::<(DocumentKey, usize)>));
        let sink = seen.clone();
        let _subscription = cx.update(|_, cx| {
            cx.subscribe(&editor, move |_, event: &OpenSymbol, _| {
                sink.set(Some((event.key.clone(), event.offset)));
            })
        });
        cx.simulate_keystrokes("shift-f12");
        draw(cx);
        editor.read_with(cx, |editor, _| {
            assert!(editor.workspace_symbols_open);
            assert!(editor.workspace_symbols_references);
            assert_eq!(editor.workspace_symbols.len(), 2);
            assert_eq!(editor.workspace_symbols_title, "References for foo");
        });
        assert!(cx.debug_bounds("editor-workspace-symbols").is_some());
        assert!(cx.debug_bounds("editor-workspace-symbol-0").is_some());
        assert!(cx.debug_bounds("editor-workspace-symbol-1").is_some());
        cx.simulate_keystrokes("enter");
        draw(cx);
        assert_eq!(seen.take(), Some((key.clone(), 9)));
        editor.read_with(cx, |editor, _| {
            assert!(!editor.workspace_symbols_open);
        });
    }

    #[gpui::test]
    fn region_fold_control_collapses_language_markers(cx: &mut gpui::TestAppContext) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "region.js".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents.borrow_mut().finish_load(
            1,
            &key.rel,
            Some("// #region setup\nconst a = 1;\nconst b = 2;\n// #endregion\ntail".into()),
        );
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        assert_eq!(
            editor.read_with(cx, |editor, _| editor.visible_lines.clone()),
            (0..5).collect::<Vec<_>>()
        );
        let fold = cx
            .debug_bounds("editor-fold-0")
            .expect("region fold control");
        cx.simulate_click(fold.center(), Modifiers::default());
        draw(cx);
        editor.read_with(cx, |editor, _| {
            assert!(editor.folded.contains(&0));
            assert_eq!(editor.visible_lines, vec![0, 4]);
        });
        assert!(cx.debug_bounds("editor-row-1").is_none());
        assert!(cx.debug_bounds("editor-row-3").is_none());
        assert!(cx.debug_bounds("editor-row-4").is_some());
    }

    #[gpui::test]
    fn validation_diagnostics_render_and_clear_after_edit(cx: &mut gpui::TestAppContext) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "page.html".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some("<div>ok</div>\n".into()));
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        editor.update(cx, |editor, cx| {
            editor.set_validation_diagnostics(
                vec![crate::diagnostics::Diagnostic {
                    source: "W3C",
                    kind: crate::diagnostics::DiagnosticKind::Validation,
                    line: 1,
                    column: 1,
                    message: "Bad markup".into(),
                }],
                cx,
            )
        });
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        assert_diagnostics(
            &editor,
            cx,
            "validation_diagnostics_render_and_clear_after_edit/1",
            &[(1, 1, "Bad markup", TestSeverity::Error)],
        );
        assert!(cx.debug_bounds("editor-error-marker-0").is_some());
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.diagnostics.len(), 1);
            assert_eq!(
                editor.diagnostics[0].kind,
                crate::diagnostics::DiagnosticKind::Validation
            );
            assert_eq!(editor.diagnostics[0].source, "W3C");
        });

        retained.borrow_mut().edit(&key, |buffer| {
            buffer.select_all();
            buffer.insert("<div>fixed</div>\n");
        });
        draw(cx);
        assert!(cx.debug_bounds("editor-diagnostics-banner").is_none());
        assert_no_diagnostics(&editor, cx, "validation_diagnostics_render_and_clear_after_edit/2");
        assert!(cx.debug_bounds("editor-error-marker-0").is_none());
    }

    #[gpui::test]
    fn unused_import_diagnostics_render_and_clear_after_use(cx: &mut gpui::TestAppContext) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "imports.js".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents.borrow_mut().finish_load(
            1,
            &key.rel,
            Some("import { used, unused } from \"pkg\";\nconsole.log(used);\n".into()),
        );
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        assert_diagnostics(
            &editor,
            cx,
            "unused_import_diagnostics_render_and_clear_after_use/1",
            &[(1, 16, "Import 'unused' is declared but never used.", TestSeverity::Error)],
        );
        assert!(cx.debug_bounds("editor-error-marker-0").is_some());
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.diagnostics.len(), 1);
            assert!(editor.diagnostics[0].message.contains("Import 'unused'"));
        });

        retained.borrow_mut().edit(&key, |buffer| {
            buffer.select_all();
            buffer.insert("import { used, unused } from \"pkg\";\nconsole.log(used, unused);\n");
        });
        draw(cx);
        assert!(cx.debug_bounds("editor-diagnostics-banner").is_none());
        assert_no_diagnostics(&editor, cx, "unused_import_diagnostics_render_and_clear_after_use/2");
        assert!(cx.debug_bounds("editor-error-marker-0").is_none());
    }

    #[gpui::test]
    fn missing_return_diagnostics_render_and_clear_after_return(cx: &mut gpui::TestAppContext) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "returns.ts".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents.borrow_mut().finish_load(
            1,
            &key.rel,
            Some("function greet(): string {\n  console.log('hi');\n}\n".into()),
        );
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        assert_diagnostics(
            &editor,
            cx,
            "missing_return_diagnostics_render_and_clear_after_return/1",
            &[(1, 10, "Function returns 'string' but has no return statement.", TestSeverity::Error)],
        );
        assert!(cx.debug_bounds("editor-error-marker-0").is_some());
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.diagnostics.len(), 1);
            assert!(
                editor.diagnostics[0]
                    .message
                    .contains("no return statement")
            );
        });

        retained.borrow_mut().edit(&key, |buffer| {
            buffer.select_all();
            buffer.insert("function greet(): string {\n  return 'hi';\n}\n");
        });
        draw(cx);
        assert!(cx.debug_bounds("editor-diagnostics-banner").is_none());
        assert_no_diagnostics(&editor, cx, "missing_return_diagnostics_render_and_clear_after_return/2");
        assert!(cx.debug_bounds("editor-error-marker-0").is_none());
    }

    #[gpui::test]
    fn quick_fixes_apply_unused_parameter_and_declaration_actions(cx: &mut gpui::TestAppContext) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "quick.js".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents.borrow_mut().finish_load(
            1,
            &key.rel,
            Some("function greet(name, age) {\n  return name;\n}\n".into()),
        );
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        retained
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(0, 0));
        draw(cx);
        cx.simulate_keystrokes("cmd-.");
        draw(cx);
        assert!(cx.debug_bounds("editor-code-actions").is_some());
        assert!(cx.debug_bounds("editor-code-action-0").is_some());
        editor.read_with(cx, |editor, _| {
            assert!(editor.code_actions_open);
            assert_eq!(editor.code_actions.len(), 1);
            assert!(editor.code_actions[0].title.contains("underscore"));
        });
        cx.simulate_keystrokes("enter");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "function greet(name, _age) {\n  return name;\n}\n"
        );
        editor.read_with(cx, |editor, _| assert!(!editor.code_actions_open));
        assert!(cx.debug_bounds("editor-diagnostics-banner").is_none());
        assert_no_diagnostics(&editor, cx, "quick_fixes_apply_unused_parameter_and_declaration_actions/1");

        retained.borrow_mut().edit(&key, |buffer| {
            buffer.select_all();
            buffer.insert("const unused = 1;\nconsole.log('x');\n");
            buffer.select(0, 0);
        });
        draw(cx);
        cx.simulate_keystrokes("cmd-.");
        draw(cx);
        assert!(cx.debug_bounds("editor-code-actions").is_some());
        cx.simulate_keystrokes("enter");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "console.log('x');\n"
        );
        assert!(cx.debug_bounds("editor-diagnostics-banner").is_none());
        assert_no_diagnostics(&editor, cx, "quick_fixes_apply_unused_parameter_and_declaration_actions/2");

        retained.borrow_mut().edit(&key, |buffer| {
            buffer.select_all();
            buffer.insert("import { unused } from \"pkg\";\nconsole.log('x');\n");
            buffer.select(0, 0);
        });
        draw(cx);
        cx.simulate_keystrokes("cmd-.");
        draw(cx);
        editor.read_with(cx, |editor, _| {
            assert!(
                editor.code_actions[0]
                    .title
                    .contains("Remove unused import")
            );
        });
        cx.simulate_keystrokes("enter");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "console.log('x');\n"
        );
        assert!(cx.debug_bounds("editor-diagnostics-banner").is_none());
        assert_no_diagnostics(&editor, cx, "quick_fixes_apply_unused_parameter_and_declaration_actions/3");

        retained.borrow_mut().edit(&key, |buffer| {
            buffer.select_all();
            buffer.insert("import { used, unused } from \"pkg\";\nconsole.log(used);\n");
            buffer.select(0, 0);
        });
        draw(cx);
        cx.simulate_keystrokes("cmd-.");
        draw(cx);
        editor.read_with(cx, |editor, _| {
            assert!(
                editor.code_actions[0]
                    .title
                    .contains("Remove unused import")
            );
        });
        cx.simulate_keystrokes("enter");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "import { used } from \"pkg\";\nconsole.log(used);\n"
        );
        assert!(cx.debug_bounds("editor-diagnostics-banner").is_none());
        assert_no_diagnostics(&editor, cx, "quick_fixes_apply_unused_parameter_and_declaration_actions/4");

        retained.borrow_mut().edit(&key, |buffer| {
            buffer.select_all();
            buffer.insert("import Unused, { used } from \"pkg\";\nconsole.log(used);\n");
            buffer.select(0, 0);
        });
        draw(cx);
        cx.simulate_keystrokes("cmd-.");
        draw(cx);
        editor.read_with(cx, |editor, _| {
            assert!(
                editor.code_actions[0]
                    .title
                    .contains("Remove unused import")
            );
        });
        cx.simulate_keystrokes("enter");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "import { used } from \"pkg\";\nconsole.log(used);\n"
        );
        assert!(cx.debug_bounds("editor-diagnostics-banner").is_none());
        assert_no_diagnostics(&editor, cx, "quick_fixes_apply_unused_parameter_and_declaration_actions/5");

        retained.borrow_mut().edit(&key, |buffer| {
            buffer.select_all();
            buffer.insert("import Default, * as unusedNs from \"pkg\";\nconsole.log(Default);\n");
            buffer.select(0, 0);
        });
        draw(cx);
        cx.simulate_keystrokes("cmd-.");
        draw(cx);
        editor.read_with(cx, |editor, _| {
            assert!(
                editor.code_actions[0]
                    .title
                    .contains("Remove unused import")
            );
        });
        cx.simulate_keystrokes("enter");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "import Default from \"pkg\";\nconsole.log(Default);\n"
        );
        assert!(cx.debug_bounds("editor-diagnostics-banner").is_none());
        assert_no_diagnostics(&editor, cx, "quick_fixes_apply_unused_parameter_and_declaration_actions/6");

        retained.borrow_mut().edit(&key, |buffer| {
            buffer.select_all();
            buffer.insert("import {\n  used,\n  unused,\n} from \"pkg\";\nconsole.log(used);\n");
            let caret = buffer.text().find("unused").unwrap();
            buffer.select(caret, caret);
        });
        draw(cx);
        assert_diagnostics(
            &editor,
            cx,
            "quick_fixes_apply_unused_parameter_and_declaration_actions/7",
            &[(3, 3, "Import 'unused' is declared but never used.", TestSeverity::Error)],
        );
        cx.simulate_keystrokes("cmd-.");
        draw(cx);
        editor.read_with(cx, |editor, _| {
            assert!(
                editor.code_actions[0]
                    .title
                    .contains("Remove unused import")
            );
        });
        cx.simulate_keystrokes("enter");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "import {\n  used,\n} from \"pkg\";\nconsole.log(used);\n"
        );
        assert!(cx.debug_bounds("editor-diagnostics-banner").is_none());
        assert_no_diagnostics(&editor, cx, "quick_fixes_apply_unused_parameter_and_declaration_actions/8");

        retained.borrow_mut().edit(&key, |buffer| {
            buffer.select_all();
            buffer.insert("import {\n  used, unused\n} from \"pkg\";\nconsole.log(used);\n");
            let caret = buffer.text().find("unused").unwrap();
            buffer.select(caret, caret);
        });
        draw(cx);
        cx.simulate_keystrokes("cmd-.");
        draw(cx);
        cx.simulate_keystrokes("enter");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "import {\n  used\n} from \"pkg\";\nconsole.log(used);\n"
        );
        assert!(cx.debug_bounds("editor-diagnostics-banner").is_none());
        assert_no_diagnostics(&editor, cx, "quick_fixes_apply_unused_parameter_and_declaration_actions/9");

        retained.borrow_mut().edit(&key, |buffer| {
            buffer.select_all();
            buffer.insert(
                "import Default,\n{\n  used,\n  unused,\n} from \"pkg\";\nconsole.log(Default, used);\n",
            );
            let caret = buffer.text().find("unused").unwrap();
            buffer.select(caret, caret);
        });
        draw(cx);
        cx.simulate_keystrokes("cmd-.");
        draw(cx);
        cx.simulate_keystrokes("enter");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "import Default,\n{\n  used,\n} from \"pkg\";\nconsole.log(Default, used);\n"
        );
        assert!(cx.debug_bounds("editor-diagnostics-banner").is_none());
        assert_no_diagnostics(&editor, cx, "quick_fixes_apply_unused_parameter_and_declaration_actions/10");

        retained.borrow_mut().edit(&key, |buffer| {
            buffer.select_all();
            buffer.insert("import { used, unused }\nfrom \"pkg\";\nconsole.log(used);\n");
            let caret = buffer.text().find("unused").unwrap();
            buffer.select(caret, caret);
        });
        draw(cx);
        cx.simulate_keystrokes("cmd-.");
        draw(cx);
        cx.simulate_keystrokes("enter");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "import { used }\nfrom \"pkg\";\nconsole.log(used);\n"
        );
        assert!(cx.debug_bounds("editor-diagnostics-banner").is_none());
        assert_no_diagnostics(&editor, cx, "quick_fixes_apply_unused_parameter_and_declaration_actions/11");
    }

    #[gpui::test]
    fn unused_parameter_diagnostics_render_and_clear_after_use(cx: &mut gpui::TestAppContext) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "params.js".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents.borrow_mut().finish_load(
            1,
            &key.rel,
            Some("function greet(name, age) {\n  return name;\n}\n".into()),
        );
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        assert_diagnostics(
            &editor,
            cx,
            "unused_parameter_diagnostics_render_and_clear_after_use/1",
            &[(1, 22, "Parameter 'age' is declared but never used.", TestSeverity::Error)],
        );
        assert!(cx.debug_bounds("editor-error-marker-0").is_some());
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.diagnostics.len(), 1);
            assert!(editor.diagnostics[0].message.contains("Parameter 'age'"));
        });

        retained.borrow_mut().edit(&key, |buffer| {
            buffer.select_all();
            buffer.insert("function greet(name, age) {\n  return name + age;\n}\n");
        });
        draw(cx);
        assert!(cx.debug_bounds("editor-diagnostics-banner").is_none());
        assert_no_diagnostics(&editor, cx, "unused_parameter_diagnostics_render_and_clear_after_use/2");
        assert!(cx.debug_bounds("editor-error-marker-0").is_none());
    }

    #[gpui::test]
    fn unused_declaration_diagnostics_render_and_clear_after_use(cx: &mut gpui::TestAppContext) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "unused.js".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents.borrow_mut().finish_load(
            1,
            &key.rel,
            Some("const answer = 42;\nconsole.log('ok');\n".into()),
        );
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        assert_diagnostics(
            &editor,
            cx,
            "unused_declaration_diagnostics_render_and_clear_after_use/1",
            &[(1, 7, "Unused declaration 'answer'.", TestSeverity::Error)],
        );
        assert!(cx.debug_bounds("editor-error-marker-0").is_some());
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.diagnostics.len(), 1);
            assert!(
                editor.diagnostics[0]
                    .message
                    .contains("Unused declaration 'answer'")
            );
        });

        retained.borrow_mut().edit(&key, |buffer| {
            buffer.select_all();
            buffer.insert("const answer = 42;\nconsole.log(answer);\n");
        });
        draw(cx);
        assert!(cx.debug_bounds("editor-diagnostics-banner").is_none());
        assert_no_diagnostics(&editor, cx, "unused_declaration_diagnostics_render_and_clear_after_use/2");
        assert!(cx.debug_bounds("editor-error-marker-0").is_none());
    }

    #[gpui::test]
    fn lowercase_function_auto_import_inserts_a_named_import(cx: &mut gpui::TestAppContext) {
        use super::*;
        let app = DocumentKey::new("/fixture".into(), "lower-app.ts".into());
        let util = DocumentKey::new("/fixture".into(), "lower-util.ts".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, app.clone(), true);
        documents.borrow_mut().finish_load(
            1,
            &app.rel,
            Some("export const value = helper();\n".into()),
        );
        documents.borrow_mut().open(2, util.clone(), true);
        documents.borrow_mut().finish_load(
            2,
            &util.rel,
            Some("export function helper() { return 1; }\n".into()),
        );
        documents.borrow_mut().activate(&app);
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(app.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        retained.borrow_mut().edit(&app, |buffer| {
            let caret = buffer.text().find("helper").unwrap();
            buffer.select(caret, caret);
        });
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        assert_diagnostics(
            &editor,
            cx,
            "lowercase_function_auto_import_inserts_a_named_import/1",
            &[(1, 22, "Cannot find name 'helper'.", TestSeverity::Error)],
        );
        cx.simulate_keystrokes("cmd-.");
        draw(cx);
        cx.simulate_keystrokes("enter");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&app).unwrap().buffer.text(),
            "import { helper } from \"./lower-util\";\nexport const value = helper();\n"
        );
        assert!(cx.debug_bounds("editor-diagnostics-banner").is_none());
        assert_no_diagnostics(&editor, cx, "lowercase_function_auto_import_inserts_a_named_import/2");
    }

    #[gpui::test]
    fn duplicate_anonymous_function_type_parameter_offers_a_safe_removal(
        cx: &mut gpui::TestAppContext,
    ) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "dup-anon-type-param.ts".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents.borrow_mut().finish_load(
            1,
            &key.rel,
            Some("export const f = function <T, T>(value: T) { return value; };\n".into()),
        );
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        retained.borrow_mut().edit(&key, |buffer| {
            let caret = buffer.text().find("T, T").unwrap() + 3;
            buffer.select(caret, caret);
        });
        cx.simulate_resize(size(px(760.), px(340.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(760.), px(340.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        assert_diagnostics(
            &editor,
            cx,
            "duplicate_anonymous_function_type_parameter_offers_a_safe_removal/1",
            &[(1, 31, "Duplicate type parameter 'T' (first declared on line 1).", TestSeverity::Error)],
        );
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.diagnostics.len(), 1);
            assert!(
                editor.diagnostics[0]
                    .message
                    .contains("Duplicate type parameter 'T'")
            );
        });
        cx.simulate_keystrokes("cmd-.");
        draw(cx);
        cx.simulate_keystrokes("enter");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "export const f = function <T>(value: T) { return value; };\n"
        );
        assert!(cx.debug_bounds("editor-diagnostics-banner").is_none());
        assert_no_diagnostics(&editor, cx, "duplicate_anonymous_function_type_parameter_offers_a_safe_removal/2");
    }

    #[gpui::test]
    fn duplicate_arrow_type_parameter_offers_a_safe_removal(cx: &mut gpui::TestAppContext) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "dup-arrow-type-param.ts".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents.borrow_mut().finish_load(
            1,
            &key.rel,
            Some("export const f = <T, T>(value: T) => value;\n".into()),
        );
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        retained.borrow_mut().edit(&key, |buffer| {
            let caret = buffer.text().find("T, T").unwrap() + 3;
            buffer.select(caret, caret);
        });
        cx.simulate_resize(size(px(720.), px(340.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(720.), px(340.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        assert_diagnostics(
            &editor,
            cx,
            "duplicate_arrow_type_parameter_offers_a_safe_removal/1",
            &[(1, 22, "Duplicate type parameter 'T' (first declared on line 1).", TestSeverity::Error)],
        );
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.diagnostics.len(), 1);
            assert!(
                editor.diagnostics[0]
                    .message
                    .contains("Duplicate type parameter 'T'")
            );
        });
        cx.simulate_keystrokes("cmd-.");
        draw(cx);
        cx.simulate_keystrokes("enter");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "export const f = <T>(value: T) => value;\n"
        );
        assert!(cx.debug_bounds("editor-diagnostics-banner").is_none());
        assert_no_diagnostics(&editor, cx, "duplicate_arrow_type_parameter_offers_a_safe_removal/2");
    }

    #[gpui::test]
    fn duplicate_type_parameter_offers_a_safe_removal(cx: &mut gpui::TestAppContext) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "dup-type-param.ts".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents.borrow_mut().finish_load(
            1,
            &key.rel,
            Some("function f<T, T>(value: T) { return value; }\n".into()),
        );
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        retained.borrow_mut().edit(&key, |buffer| {
            let caret = buffer.text().find("T, T").unwrap() + 3;
            buffer.select(caret, caret);
        });
        cx.simulate_resize(size(px(720.), px(340.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(720.), px(340.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        assert_diagnostics(
            &editor,
            cx,
            "duplicate_type_parameter_offers_a_safe_removal/1",
            &[(1, 15, "Duplicate type parameter 'T' (first declared on line 1).", TestSeverity::Error)],
        );
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.diagnostics.len(), 1);
            assert!(
                editor.diagnostics[0]
                    .message
                    .contains("Duplicate type parameter 'T'")
            );
        });
        cx.simulate_keystrokes("cmd-.");
        draw(cx);
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.code_actions.len(), 1);
            assert_eq!(
                editor.code_actions[0].title,
                "Remove duplicate type parameter 'T'"
            );
        });
        cx.simulate_keystrokes("enter");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "function f<T>(value: T) { return value; }\n"
        );
        assert!(cx.debug_bounds("editor-diagnostics-banner").is_none());
        assert_no_diagnostics(&editor, cx, "duplicate_type_parameter_offers_a_safe_removal/2");
    }

    #[gpui::test]
    fn nested_object_type_property_offers_a_safe_removal(cx: &mut gpui::TestAppContext) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "dup-nested-type.ts".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents.borrow_mut().finish_load(
            1,
            &key.rel,
            Some(
                "type Options = {\n  outer: {\n    read: string;\n    write: string;\n    read: string;\n  };\n};\n"
                    .into(),
            ),
        );
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        retained.borrow_mut().edit(&key, |buffer| {
            let caret = buffer.text().rfind("read").unwrap();
            buffer.select(caret, caret);
        });
        cx.simulate_resize(size(px(760.), px(400.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(760.), px(400.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        assert_diagnostics(
            &editor,
            cx,
            "nested_object_type_property_offers_a_safe_removal/1",
            &[(5, 5, "Duplicate object type property 'read' (first declared on line 3).", TestSeverity::Error)],
        );
        assert!(cx.debug_bounds("editor-error-marker-4").is_some());
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.diagnostics.len(), 1);
            assert!(
                editor.diagnostics[0]
                    .message
                    .contains("Duplicate object type property 'read'")
            );
        });
        cx.simulate_keystrokes("cmd-.");
        draw(cx);
        cx.simulate_keystrokes("enter");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "type Options = {\n  outer: {\n    read: string;\n    write: string;\n  };\n};\n"
        );
        assert!(cx.debug_bounds("editor-diagnostics-banner").is_none());
        assert_no_diagnostics(&editor, cx, "nested_object_type_property_offers_a_safe_removal/2");
    }

    #[gpui::test]
    fn function_parameter_type_literal_offers_a_safe_removal(cx: &mut gpui::TestAppContext) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "dup-param-type.ts".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents.borrow_mut().finish_load(
            1,
            &key.rel,
            Some(
                "function f(options: {\n  read: string;\n  write: string;\n  read: string;\n}) {\n  return options;\n}\n"
                    .into(),
            ),
        );
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        retained.borrow_mut().edit(&key, |buffer| {
            let caret = buffer.text().rfind("read").unwrap();
            buffer.select(caret, caret);
        });
        cx.simulate_resize(size(px(760.), px(380.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(760.), px(380.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        assert_diagnostics(
            &editor,
            cx,
            "function_parameter_type_literal_offers_a_safe_removal/1",
            &[(4, 3, "Duplicate object type property 'read' (first declared on line 2).", TestSeverity::Error)],
        );
        assert!(cx.debug_bounds("editor-error-marker-3").is_some());
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.diagnostics.len(), 1);
            assert!(
                editor.diagnostics[0]
                    .message
                    .contains("Duplicate object type property 'read'")
            );
        });
        cx.simulate_keystrokes("cmd-.");
        draw(cx);
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.code_actions.len(), 1);
            assert_eq!(
                editor.code_actions[0].title,
                "Remove duplicate object type property 'read'"
            );
        });
        cx.simulate_keystrokes("enter");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "function f(options: {\n  read: string;\n  write: string;\n}) {\n  return options;\n}\n"
        );
        assert!(cx.debug_bounds("editor-diagnostics-banner").is_none());
        assert_no_diagnostics(&editor, cx, "function_parameter_type_literal_offers_a_safe_removal/2");
    }

    #[gpui::test]
    fn annotation_object_type_property_offers_a_safe_removal(cx: &mut gpui::TestAppContext) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "dup-annotation-type.ts".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents.borrow_mut().finish_load(
            1,
            &key.rel,
            Some(
                "const options: {\n  read: string;\n  write: string;\n  read: string;\n} = value;\nconsole.log(options);\n"
                    .into(),
            ),
        );
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        retained.borrow_mut().edit(&key, |buffer| {
            let caret = buffer.text().rfind("read").unwrap();
            buffer.select(caret, caret);
        });
        cx.simulate_resize(size(px(760.), px(380.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(760.), px(380.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        assert_diagnostics(
            &editor,
            cx,
            "annotation_object_type_property_offers_a_safe_removal/1",
            &[(4, 3, "Duplicate object type property 'read' (first declared on line 2).", TestSeverity::Error)],
        );
        assert!(cx.debug_bounds("editor-error-marker-3").is_some());
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.diagnostics.len(), 1);
            assert!(
                editor.diagnostics[0]
                    .message
                    .contains("Duplicate object type property 'read'")
            );
        });
        cx.simulate_keystrokes("cmd-.");
        draw(cx);
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.code_actions.len(), 1);
            assert_eq!(
                editor.code_actions[0].title,
                "Remove duplicate object type property 'read'"
            );
        });
        cx.simulate_keystrokes("enter");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "const options: {\n  read: string;\n  write: string;\n} = value;\nconsole.log(options);\n"
        );
        assert!(cx.debug_bounds("editor-diagnostics-banner").is_none());
        assert_no_diagnostics(&editor, cx, "annotation_object_type_property_offers_a_safe_removal/2");
    }

    #[gpui::test]
    fn duplicate_object_type_property_offers_a_safe_removal(cx: &mut gpui::TestAppContext) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "dup-type-literal.ts".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents.borrow_mut().finish_load(
            1,
            &key.rel,
            Some(
                "type Options = {\n  read: string;\n  write: string;\n  read: string;\n};\n".into(),
            ),
        );
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        retained.borrow_mut().edit(&key, |buffer| {
            let caret = buffer.text().rfind("read").unwrap();
            buffer.select(caret, caret);
        });
        cx.simulate_resize(size(px(720.), px(360.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(720.), px(360.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        assert_diagnostics(
            &editor,
            cx,
            "duplicate_object_type_property_offers_a_safe_removal/1",
            &[(4, 3, "Duplicate object type property 'read' (first declared on line 2).", TestSeverity::Error)],
        );
        assert!(cx.debug_bounds("editor-error-marker-3").is_some());
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.diagnostics.len(), 1);
            assert!(
                editor.diagnostics[0]
                    .message
                    .contains("Duplicate object type property 'read'")
            );
        });
        cx.simulate_keystrokes("cmd-.");
        draw(cx);
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.code_actions.len(), 1);
            assert_eq!(
                editor.code_actions[0].title,
                "Remove duplicate object type property 'read'"
            );
        });
        cx.simulate_keystrokes("enter");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "type Options = {\n  read: string;\n  write: string;\n};\n"
        );
        assert!(cx.debug_bounds("editor-diagnostics-banner").is_none());
        assert_no_diagnostics(&editor, cx, "duplicate_object_type_property_offers_a_safe_removal/2");
    }

    #[gpui::test]
    fn duplicate_union_member_offers_a_safe_removal(cx: &mut gpui::TestAppContext) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "dup-union.ts".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents.borrow_mut().finish_load(
            1,
            &key.rel,
            Some("type Mode = \"read\" | \"write\" | \"read\";\n".into()),
        );
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        retained.borrow_mut().edit(&key, |buffer| {
            let caret = buffer.text().rfind("\"read\"").unwrap();
            buffer.select(caret, caret);
        });
        cx.simulate_resize(size(px(720.), px(340.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(720.), px(340.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        assert_diagnostics(
            &editor,
            cx,
            "duplicate_union_member_offers_a_safe_removal/1",
            &[(1, 32, "Duplicate union member '\"read\"' (first declared on line 1).", TestSeverity::Error)],
        );
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.diagnostics.len(), 1);
            assert!(
                editor.diagnostics[0]
                    .message
                    .contains("Duplicate union member '\"read\"'")
            );
        });
        cx.simulate_keystrokes("cmd-.");
        draw(cx);
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.code_actions.len(), 1);
            assert_eq!(
                editor.code_actions[0].title,
                "Remove duplicate union member '\"read\"'"
            );
        });
        cx.simulate_keystrokes("enter");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "type Mode = \"read\" | \"write\";\n"
        );
        assert!(cx.debug_bounds("editor-diagnostics-banner").is_none());
        assert_no_diagnostics(&editor, cx, "duplicate_union_member_offers_a_safe_removal/2");
    }

    #[gpui::test]
    fn duplicate_interface_property_offers_a_safe_removal(cx: &mut gpui::TestAppContext) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "dup-interface.ts".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents.borrow_mut().finish_load(
            1,
            &key.rel,
            Some(
                "interface Reader {\n  read: string;\n  write: string;\n  read: string;\n}\n"
                    .into(),
            ),
        );
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        retained.borrow_mut().edit(&key, |buffer| {
            let caret = buffer.text().rfind("read").unwrap();
            buffer.select(caret, caret);
        });
        cx.simulate_resize(size(px(720.), px(360.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(720.), px(360.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        assert_diagnostics(
            &editor,
            cx,
            "duplicate_interface_property_offers_a_safe_removal/1",
            &[(4, 3, "Duplicate interface property 'read' (first declared on line 2).", TestSeverity::Error)],
        );
        assert!(cx.debug_bounds("editor-error-marker-3").is_some());
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.diagnostics.len(), 1);
            assert!(
                editor.diagnostics[0]
                    .message
                    .contains("Duplicate interface property 'read'")
            );
        });
        cx.simulate_keystrokes("cmd-.");
        draw(cx);
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.code_actions.len(), 1);
            assert_eq!(
                editor.code_actions[0].title,
                "Remove duplicate interface property 'read'"
            );
        });
        cx.simulate_keystrokes("enter");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "interface Reader {\n  read: string;\n  write: string;\n}\n"
        );
        assert!(cx.debug_bounds("editor-diagnostics-banner").is_none());
        assert_no_diagnostics(&editor, cx, "duplicate_interface_property_offers_a_safe_removal/2");
    }

    #[gpui::test]
    fn duplicate_enum_member_offers_a_safe_removal(cx: &mut gpui::TestAppContext) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "dup-enum.ts".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents.borrow_mut().finish_load(
            1,
            &key.rel,
            Some("enum Direction {\n  Up = 1,\n  Down = 2,\n  Up = 1,\n}\n".into()),
        );
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        retained.borrow_mut().edit(&key, |buffer| {
            let caret = buffer.text().rfind("Up").unwrap();
            buffer.select(caret, caret);
        });
        cx.simulate_resize(size(px(720.), px(360.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(720.), px(360.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        assert_diagnostics(
            &editor,
            cx,
            "duplicate_enum_member_offers_a_safe_removal/1",
            &[(4, 3, "Duplicate enum member 'Up' (first declared on line 2).", TestSeverity::Error)],
        );
        assert!(cx.debug_bounds("editor-error-marker-3").is_some());
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.diagnostics.len(), 1);
            assert!(
                editor.diagnostics[0]
                    .message
                    .contains("Duplicate enum member 'Up'")
            );
        });
        cx.simulate_keystrokes("cmd-.");
        draw(cx);
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.code_actions.len(), 1);
            assert_eq!(
                editor.code_actions[0].title,
                "Remove later duplicate enum member 'Up'"
            );
        });
        cx.simulate_keystrokes("enter");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "enum Direction {\n  Up = 1,\n  Down = 2,\n}\n"
        );
        assert!(cx.debug_bounds("editor-diagnostics-banner").is_none());
        assert_no_diagnostics(&editor, cx, "duplicate_enum_member_offers_a_safe_removal/2");
    }

    #[gpui::test]
    fn duplicate_switch_case_offers_a_safe_removal(cx: &mut gpui::TestAppContext) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "dup-switch.js".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents.borrow_mut().finish_load(
            1,
            &key.rel,
            Some("switch (value) {\n  case 1:\n  case 1:\n  case 2:\n    work();\n}\n".into()),
        );
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        retained.borrow_mut().edit(&key, |buffer| {
            let caret = buffer.text().rfind("case 1").unwrap() + 5;
            buffer.select(caret, caret);
        });
        cx.simulate_resize(size(px(720.), px(360.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(720.), px(360.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        assert_diagnostics(
            &editor,
            cx,
            "duplicate_switch_case_offers_a_safe_removal/1",
            &[(3, 8, "Duplicate switch case label '1'.", TestSeverity::Error)],
        );
        assert!(cx.debug_bounds("editor-error-marker-2").is_some());
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.diagnostics.len(), 1);
            assert!(
                editor.diagnostics[0]
                    .message
                    .contains("Duplicate switch case label '1'")
            );
        });
        cx.simulate_keystrokes("cmd-.");
        draw(cx);
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.code_actions.len(), 1);
            assert_eq!(
                editor.code_actions[0].title,
                "Remove duplicate switch case '1'"
            );
        });
        cx.simulate_keystrokes("enter");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "switch (value) {\n  case 1:\n  case 2:\n    work();\n}\n"
        );
        assert!(cx.debug_bounds("editor-diagnostics-banner").is_none());
        assert_no_diagnostics(&editor, cx, "duplicate_switch_case_offers_a_safe_removal/2");
    }

    #[gpui::test]
    fn duplicate_multiline_class_member_offers_a_safe_removal(cx: &mut gpui::TestAppContext) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "dup-multiline-class.js".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents.borrow_mut().finish_load(
            1,
            &key.rel,
            Some("class Reader {\n  read() { return 1; }\n  read() { return 2; }\n}\n".into()),
        );
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        retained.borrow_mut().edit(&key, |buffer| {
            let caret = buffer.text().rfind("read").unwrap();
            buffer.select(caret, caret);
        });
        cx.simulate_resize(size(px(720.), px(340.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(720.), px(340.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        assert_diagnostics(
            &editor,
            cx,
            "duplicate_multiline_class_member_offers_a_safe_removal/1",
            &[(3, 3, "Duplicate class member 'read'.", TestSeverity::Error)],
        );
        assert!(cx.debug_bounds("editor-error-marker-2").is_some());
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.diagnostics.len(), 1);
            assert!(
                editor.diagnostics[0]
                    .message
                    .contains("Duplicate class member 'read'")
            );
        });
        cx.simulate_keystrokes("cmd-.");
        draw(cx);
        cx.simulate_keystrokes("enter");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "class Reader {\n  read() { return 2; }\n}\n"
        );
        assert!(cx.debug_bounds("editor-diagnostics-banner").is_none());
        assert_no_diagnostics(&editor, cx, "duplicate_multiline_class_member_offers_a_safe_removal/2");
    }

    #[gpui::test]
    fn duplicate_class_expression_member_offers_a_safe_removal(cx: &mut gpui::TestAppContext) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "dup-class-expr.js".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents.borrow_mut().finish_load(
            1,
            &key.rel,
            Some(
                "const Reader = class { read() { return 1; } read() { return 2; } };\nconsole.log(Reader);\n"
                    .into(),
            ),
        );
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        retained.borrow_mut().edit(&key, |buffer| {
            let caret = buffer.text().rfind("read").unwrap();
            buffer.select(caret, caret);
        });
        cx.simulate_resize(size(px(760.), px(340.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(760.), px(340.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        assert_diagnostics(
            &editor,
            cx,
            "duplicate_class_expression_member_offers_a_safe_removal/1",
            &[(1, 45, "Duplicate class member 'read'.", TestSeverity::Error)],
        );
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.diagnostics.len(), 1);
            assert!(
                editor.diagnostics[0]
                    .message
                    .contains("Duplicate class member 'read'")
            );
        });
        cx.simulate_keystrokes("cmd-.");
        draw(cx);
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.code_actions.len(), 1);
            assert_eq!(
                editor.code_actions[0].title,
                "Remove earlier duplicate class member 'read'"
            );
        });
        cx.simulate_keystrokes("enter");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "const Reader = class { read() { return 2; } };\nconsole.log(Reader);\n"
        );
        assert!(cx.debug_bounds("editor-diagnostics-banner").is_none());
        assert_no_diagnostics(&editor, cx, "duplicate_class_expression_member_offers_a_safe_removal/2");
    }

    #[gpui::test]
    fn duplicate_class_member_diagnostic_offers_a_safe_removal(cx: &mut gpui::TestAppContext) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "dup-class.js".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents.borrow_mut().finish_load(
            1,
            &key.rel,
            Some("class Reader { read() { return 1; } read() { return 2; } }\n".into()),
        );
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        retained.borrow_mut().edit(&key, |buffer| {
            let caret = buffer.text().rfind("read").unwrap();
            buffer.select(caret, caret);
        });
        cx.simulate_resize(size(px(720.), px(320.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(720.), px(320.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        assert_diagnostics(
            &editor,
            cx,
            "duplicate_class_member_diagnostic_offers_a_safe_removal/1",
            &[(1, 37, "Duplicate class member 'read'.", TestSeverity::Error)],
        );
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.diagnostics.len(), 1);
            assert!(
                editor.diagnostics[0]
                    .message
                    .contains("Duplicate class member 'read'")
            );
        });
        cx.simulate_keystrokes("cmd-.");
        draw(cx);
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.code_actions.len(), 1);
            assert_eq!(
                editor.code_actions[0].title,
                "Remove earlier duplicate class member 'read'"
            );
        });
        cx.simulate_keystrokes("enter");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "class Reader { read() { return 2; } }\n"
        );
        assert!(cx.debug_bounds("editor-diagnostics-banner").is_none());
        assert_no_diagnostics(&editor, cx, "duplicate_class_member_diagnostic_offers_a_safe_removal/2");
    }

    #[gpui::test]
    fn duplicate_destructuring_diagnostic_offers_a_safe_removal(cx: &mut gpui::TestAppContext) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "dup-destructure.js".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents.borrow_mut().finish_load(
            1,
            &key.rel,
            Some("const { read, read } = source;\n".into()),
        );
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        retained.borrow_mut().edit(&key, |buffer| {
            let caret = buffer.text().find("read }").unwrap();
            buffer.select(caret, caret);
        });
        cx.simulate_resize(size(px(675.), px(320.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(320.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        assert_diagnostics(
            &editor,
            cx,
            "duplicate_destructuring_diagnostic_offers_a_safe_removal/1",
            &[(1, 15, "Duplicate destructuring binding 'read'.", TestSeverity::Error)],
        );
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.diagnostics.len(), 1);
            assert!(
                editor.diagnostics[0]
                    .message
                    .contains("Duplicate destructuring binding 'read'")
            );
        });
        cx.simulate_keystrokes("cmd-.");
        draw(cx);
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.code_actions.len(), 1);
            assert_eq!(
                editor.code_actions[0].title,
                "Remove duplicate destructuring binding 'read'"
            );
        });
        cx.simulate_keystrokes("enter");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "const { read } = source;\n"
        );
        assert!(cx.debug_bounds("editor-diagnostics-banner").is_none());
        assert_no_diagnostics(&editor, cx, "duplicate_destructuring_diagnostic_offers_a_safe_removal/2");
    }

    #[gpui::test]
    fn duplicate_quoted_export_diagnostic_offers_a_safe_removal(cx: &mut gpui::TestAppContext) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "dup-quoted-export.js".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents.borrow_mut().finish_load(
            1,
            &key.rel,
            Some(
                "const read = 1;\nexport { read as \"value\", read as \"value\" };\nconsole.log(read);\n"
                    .into(),
            ),
        );
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        retained.borrow_mut().edit(&key, |buffer| {
            let caret = buffer.text().rfind("\"value\"").unwrap() + 1;
            buffer.select(caret, caret);
        });
        cx.simulate_resize(size(px(760.), px(340.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(760.), px(340.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        assert_diagnostics(
            &editor,
            cx,
            "duplicate_quoted_export_diagnostic_offers_a_safe_removal/1",
            &[(2, 36, "Duplicate export name 'value'.", TestSeverity::Error)],
        );
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.diagnostics.len(), 1);
            assert!(
                editor.diagnostics[0]
                    .message
                    .contains("Duplicate export name 'value'")
            );
        });
        cx.simulate_keystrokes("cmd-.");
        draw(cx);
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.code_actions.len(), 1);
            assert_eq!(
                editor.code_actions[0].title,
                "Remove duplicate export specifier 'value'"
            );
        });
        cx.simulate_keystrokes("enter");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "const read = 1;\nexport { read as \"value\" };\nconsole.log(read);\n"
        );
        assert!(cx.debug_bounds("editor-diagnostics-banner").is_none());
        assert_no_diagnostics(&editor, cx, "duplicate_quoted_export_diagnostic_offers_a_safe_removal/2");
    }

    #[gpui::test]
    fn duplicate_export_diagnostic_offers_a_safe_removal(cx: &mut gpui::TestAppContext) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "dup-export.js".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents.borrow_mut().finish_load(
            1,
            &key.rel,
            Some("const read = 1;\nexport { read, read };\n".into()),
        );
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        retained.borrow_mut().edit(&key, |buffer| {
            let caret = buffer.text().find("read };").unwrap();
            buffer.select(caret, caret);
        });
        cx.simulate_resize(size(px(675.), px(320.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(320.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        assert_diagnostics(
            &editor,
            cx,
            "duplicate_export_diagnostic_offers_a_safe_removal/1",
            &[(2, 16, "Duplicate export name 'read'.", TestSeverity::Error)],
        );
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.diagnostics.len(), 1);
            assert!(
                editor.diagnostics[0]
                    .message
                    .contains("Duplicate export name 'read'")
            );
        });
        cx.simulate_keystrokes("cmd-.");
        draw(cx);
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.code_actions.len(), 1);
            assert_eq!(
                editor.code_actions[0].title,
                "Remove duplicate export specifier 'read'"
            );
        });
        cx.simulate_keystrokes("enter");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "const read = 1;\nexport { read };\n"
        );
        assert!(cx.debug_bounds("editor-diagnostics-banner").is_none());
        assert_no_diagnostics(&editor, cx, "duplicate_export_diagnostic_offers_a_safe_removal/2");
    }

    #[gpui::test]
    fn duplicate_quoted_import_diagnostic_offers_a_safe_removal(cx: &mut gpui::TestAppContext) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "dup-quoted-import.js".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents.borrow_mut().finish_load(
            1,
            &key.rel,
            Some(
                "import { \"a\" as read, \"a\" as read } from \"./pkg\";\nconsole.log(read);\n"
                    .into(),
            ),
        );
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        retained.borrow_mut().edit(&key, |buffer| {
            let caret = buffer.text().find("as read }").unwrap() + 3;
            buffer.select(caret, caret);
        });
        cx.simulate_resize(size(px(760.), px(340.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(760.), px(340.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        assert_diagnostics(
            &editor,
            cx,
            "duplicate_quoted_import_diagnostic_offers_a_safe_removal/1",
            &[(1, 30, "Duplicate import binding 'read'.", TestSeverity::Error)],
        );
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.diagnostics.len(), 1);
            assert!(
                editor.diagnostics[0]
                    .message
                    .contains("Duplicate import binding 'read'")
            );
        });
        cx.simulate_keystrokes("cmd-.");
        draw(cx);
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.code_actions.len(), 1);
            assert_eq!(
                editor.code_actions[0].title,
                "Remove duplicate import specifier 'read'"
            );
        });
        cx.simulate_keystrokes("enter");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "import { \"a\" as read } from \"./pkg\";\nconsole.log(read);\n"
        );
        assert!(cx.debug_bounds("editor-diagnostics-banner").is_none());
        assert_no_diagnostics(&editor, cx, "duplicate_quoted_import_diagnostic_offers_a_safe_removal/2");
    }

    #[gpui::test]
    fn duplicate_import_diagnostic_offers_a_safe_removal(cx: &mut gpui::TestAppContext) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "dup-import.js".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents.borrow_mut().finish_load(
            1,
            &key.rel,
            Some("import { read, read } from \"./io\";\nconsole.log(read);\n".into()),
        );
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        retained.borrow_mut().edit(&key, |buffer| {
            let caret = buffer.text().find("read }").unwrap();
            buffer.select(caret, caret);
        });
        cx.simulate_resize(size(px(675.), px(320.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(320.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        assert_diagnostics(
            &editor,
            cx,
            "duplicate_import_diagnostic_offers_a_safe_removal/1",
            &[(1, 16, "Duplicate import binding 'read'.", TestSeverity::Error)],
        );
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.diagnostics.len(), 1);
            assert!(
                editor.diagnostics[0]
                    .message
                    .contains("Duplicate import binding 'read'")
            );
        });
        cx.simulate_keystrokes("cmd-.");
        draw(cx);
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.code_actions.len(), 1);
            assert_eq!(
                editor.code_actions[0].title,
                "Remove duplicate import specifier 'read'"
            );
        });
        cx.simulate_keystrokes("enter");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "import { read } from \"./io\";\nconsole.log(read);\n"
        );
        assert!(cx.debug_bounds("editor-diagnostics-banner").is_none());
        assert_no_diagnostics(&editor, cx, "duplicate_import_diagnostic_offers_a_safe_removal/2");
    }

    #[gpui::test]
    fn method_duplicate_parameter_offers_a_shadow_safe_quick_fix(cx: &mut gpui::TestAppContext) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "dup-method-param.js".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents.borrow_mut().finish_load(
            1,
            &key.rel,
            Some("class A { read(value, value) { return value; } }\n".into()),
        );
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        retained.borrow_mut().edit(&key, |buffer| {
            let caret = buffer.text().find("value)").unwrap();
            buffer.select(caret, caret);
        });
        cx.simulate_resize(size(px(720.), px(340.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(720.), px(340.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        assert_diagnostics(
            &editor,
            cx,
            "method_duplicate_parameter_offers_a_shadow_safe_quick_fix/1",
            &[(1, 23, "Duplicate parameter 'value' (the later parameter wins).", TestSeverity::Error)],
        );
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.diagnostics.len(), 1);
            assert!(
                editor.diagnostics[0]
                    .message
                    .contains("Duplicate parameter 'value'")
            );
        });
        cx.simulate_keystrokes("cmd-.");
        draw(cx);
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.code_actions.len(), 1);
            assert_eq!(
                editor.code_actions[0].title,
                "Prefix earlier duplicate 'value' with underscore"
            );
        });
        cx.simulate_keystrokes("enter");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "class A { read(_value, value) { return value; } }\n"
        );
        assert!(cx.debug_bounds("editor-diagnostics-banner").is_none());
        assert_no_diagnostics(&editor, cx, "method_duplicate_parameter_offers_a_shadow_safe_quick_fix/2");
    }

    #[gpui::test]
    fn duplicate_parameter_diagnostic_offers_a_shadow_safe_quick_fix(
        cx: &mut gpui::TestAppContext,
    ) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "params-dup.js".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents.borrow_mut().finish_load(
            1,
            &key.rel,
            Some("function pick(value, value) {\n  return value;\n}\n".into()),
        );
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        retained.borrow_mut().edit(&key, |buffer| {
            let caret = buffer.text().find("value)").unwrap();
            buffer.select(caret, caret);
        });
        cx.simulate_resize(size(px(675.), px(320.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(320.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        assert_diagnostics(
            &editor,
            cx,
            "duplicate_parameter_diagnostic_offers_a_shadow_safe_quick_fix/1",
            &[(1, 22, "Duplicate parameter 'value' (the later parameter wins).", TestSeverity::Error)],
        );
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.diagnostics.len(), 1);
            assert!(
                editor.diagnostics[0]
                    .message
                    .contains("Duplicate parameter 'value'")
            );
        });
        cx.simulate_keystrokes("cmd-.");
        draw(cx);
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.code_actions.len(), 1);
            assert_eq!(
                editor.code_actions[0].title,
                "Prefix earlier duplicate 'value' with underscore"
            );
        });
        cx.simulate_keystrokes("enter");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "function pick(_value, value) {\n  return value;\n}\n"
        );
        assert!(cx.debug_bounds("editor-diagnostics-banner").is_none());
        assert_no_diagnostics(&editor, cx, "duplicate_parameter_diagnostic_offers_a_shadow_safe_quick_fix/2");
        assert!(cx.debug_bounds("editor-error-marker-0").is_none());
    }

    #[gpui::test]
    fn duplicate_object_key_diagnostic_offers_a_safe_quick_fix(cx: &mut gpui::TestAppContext) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "objects.js".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents.borrow_mut().finish_load(
            1,
            &key.rel,
            Some(
                "const options = {\n  size: 1,\n  color: 'red',\n  size: 2,\n};\nconsole.log(options);\n"
                    .into(),
            ),
        );
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        retained.borrow_mut().edit(&key, |buffer| {
            let caret = buffer.text().rfind("size").unwrap();
            buffer.select(caret, caret);
        });
        cx.simulate_resize(size(px(675.), px(320.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(320.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        assert_diagnostics(
            &editor,
            cx,
            "duplicate_object_key_diagnostic_offers_a_safe_quick_fix/1",
            &[(4, 3, "Duplicate object key 'size' (first key on line 2).", TestSeverity::Error)],
        );
        assert!(cx.debug_bounds("editor-error-marker-3").is_some());
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.diagnostics.len(), 1);
            assert!(
                editor.diagnostics[0]
                    .message
                    .contains("Duplicate object key 'size'")
            );
        });
        cx.simulate_keystrokes("cmd-.");
        draw(cx);
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.code_actions.len(), 1);
            assert_eq!(
                editor.code_actions[0].title,
                "Remove earlier duplicate key 'size'"
            );
        });
        cx.simulate_keystrokes("enter");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "const options = {\n  color: 'red',\n  size: 2,\n};\nconsole.log(options);\n"
        );
        assert!(cx.debug_bounds("editor-diagnostics-banner").is_none());
        assert_no_diagnostics(&editor, cx, "duplicate_object_key_diagnostic_offers_a_safe_quick_fix/2");
        assert!(cx.debug_bounds("editor-error-marker-3").is_none());
    }

    #[gpui::test]
    fn lowercase_arrow_auto_import_inserts_a_named_import(cx: &mut gpui::TestAppContext) {
        use super::*;
        let app = DocumentKey::new("/fixture".into(), "arrow-app.ts".into());
        let util = DocumentKey::new("/fixture".into(), "arrow-util.ts".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, app.clone(), true);
        documents.borrow_mut().finish_load(
            1,
            &app.rel,
            Some("export const value = format();\n".into()),
        );
        documents.borrow_mut().open(2, util.clone(), true);
        documents.borrow_mut().finish_load(
            2,
            &util.rel,
            Some("export const format = (value: number) => `${value}`;\n".into()),
        );
        documents.borrow_mut().activate(&app);
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(app.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        retained.borrow_mut().edit(&app, |buffer| {
            let caret = buffer.text().find("format").unwrap();
            buffer.select(caret, caret);
        });
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        assert_diagnostics(
            &editor,
            cx,
            "lowercase_arrow_auto_import_inserts_a_named_import/1",
            &[(1, 22, "Cannot find name 'format'.", TestSeverity::Error)],
        );
        cx.simulate_keystrokes("cmd-.");
        draw(cx);
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.code_actions.len(), 1);
            assert!(editor.code_actions[0].title.contains("Import 'format'"));
        });
        cx.simulate_keystrokes("enter");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&app).unwrap().buffer.text(),
            "import { format } from \"./arrow-util\";\nexport const value = format();\n"
        );
        assert!(cx.debug_bounds("editor-diagnostics-banner").is_none());
        assert_no_diagnostics(&editor, cx, "lowercase_arrow_auto_import_inserts_a_named_import/2");
    }

    #[gpui::test]
    fn auto_import_inserts_after_use_strict_and_refreshes_with_other_documents(
        cx: &mut gpui::TestAppContext,
    ) {
        use super::*;
        let app = DocumentKey::new("/fixture".into(), "strict-app.tsx".into());
        let widget = DocumentKey::new("/fixture".into(), "strict-widget.tsx".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, app.clone(), true);
        documents.borrow_mut().finish_load(
            1,
            &app.rel,
            Some("\"use strict\";\nexport const view = Widget();\n".into()),
        );
        documents.borrow_mut().open(2, widget.clone(), true);
        documents.borrow_mut().finish_load(
            2,
            &widget.rel,
            Some("export function Widget() { return null; }\n".into()),
        );
        documents.borrow_mut().activate(&app);
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(app.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        retained.borrow_mut().edit(&app, |buffer| {
            let caret = buffer.text().find("Widget").unwrap();
            buffer.select(caret, caret);
        });
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        assert_diagnostics(
            &editor,
            cx,
            "auto_import_inserts_after_use_strict_and_refreshes_with_other_documents/1",
            &[(2, 21, "Cannot find name 'Widget'.", TestSeverity::Error)],
        );
        cx.simulate_keystrokes("cmd-.");
        draw(cx);
        cx.simulate_keystrokes("enter");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&app).unwrap().buffer.text(),
            "\"use strict\";\nimport { Widget } from \"./strict-widget\";\nexport const view = Widget();\n"
        );
        assert!(cx.debug_bounds("editor-diagnostics-banner").is_none());
        assert_no_diagnostics(&editor, cx, "auto_import_inserts_after_use_strict_and_refreshes_with_other_documents/2");

        retained.borrow_mut().edit(&app, |buffer| {
            buffer.select_all();
            buffer.insert("\"use strict\";\nexport const view = Widget();\n");
        });
        draw(cx);
        assert_diagnostics(
            &editor,
            cx,
            "auto_import_inserts_after_use_strict_and_refreshes_with_other_documents/3",
            &[(2, 21, "Cannot find name 'Widget'.", TestSeverity::Error)],
        );
        retained.borrow_mut().edit(&widget, |buffer| {
            buffer.select_all();
            buffer.insert("export function Other() { return null; }\n");
        });
        draw(cx);
        assert!(cx.debug_bounds("editor-diagnostics-banner").is_none());
        assert_no_diagnostics(
            &editor,
            cx,
            "auto_import_inserts_after_use_strict_and_refreshes_with_other_documents/4",
        );
        retained.borrow_mut().edit(&widget, |buffer| {
            buffer.select_all();
            buffer.insert("export function Widget() { return null; }\n");
        });
        draw(cx);
        assert_diagnostics(
            &editor,
            cx,
            "auto_import_inserts_after_use_strict_and_refreshes_with_other_documents/5",
            &[(2, 21, "Cannot find name 'Widget'.", TestSeverity::Error)],
        );
    }

    #[gpui::test]
    fn unresolved_identifier_quick_fix_inserts_an_auto_import(cx: &mut gpui::TestAppContext) {
        use super::*;
        let app = DocumentKey::new("/fixture".into(), "app.tsx".into());
        let widget = DocumentKey::new("/fixture".into(), "widget.tsx".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, app.clone(), true);
        documents.borrow_mut().finish_load(
            1,
            &app.rel,
            Some("export const view = Widget();\n".into()),
        );
        documents.borrow_mut().open(2, widget.clone(), true);
        documents.borrow_mut().finish_load(
            2,
            &widget.rel,
            Some("export function Widget() { return null; }\n".into()),
        );
        documents.borrow_mut().activate(&app);
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(app.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        retained.borrow_mut().edit(&app, |buffer| {
            let caret = buffer.text().find("Widget").unwrap();
            buffer.select(caret, caret);
        });
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        assert_diagnostics(
            &editor,
            cx,
            "unresolved_identifier_quick_fix_inserts_an_auto_import/1",
            &[(1, 21, "Cannot find name 'Widget'.", TestSeverity::Error)],
        );
        editor.read_with(cx, |editor, _| {
            assert!(
                editor
                    .diagnostics
                    .iter()
                    .any(|diagnostic| { diagnostic.message.contains("Cannot find name 'Widget'") })
            );
        });
        cx.simulate_keystrokes("cmd-.");
        draw(cx);
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.code_actions.len(), 1);
            assert!(editor.code_actions[0].title.contains("Import 'Widget'"));
        });
        cx.simulate_keystrokes("enter");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&app).unwrap().buffer.text(),
            "import { Widget } from \"./widget\";\nexport const view = Widget();\n"
        );
        assert!(cx.debug_bounds("editor-diagnostics-banner").is_none());
        assert_no_diagnostics(&editor, cx, "unresolved_identifier_quick_fix_inserts_an_auto_import/2");
    }

    #[gpui::test]
    fn argument_count_quick_fix_fills_and_trims_calls(cx: &mut gpui::TestAppContext) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "args-fix.js".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents.borrow_mut().finish_load(
            1,
            &key.rel,
            Some("function f(a, b) { return a + b; }\nf(1);\n".into()),
        );
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        retained.borrow_mut().edit(&key, |buffer| {
            let caret = buffer.text().rfind("f(1)").unwrap();
            buffer.select(caret, caret);
        });
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        assert_diagnostics(
            &editor,
            cx,
            "argument_count_quick_fix_fills_and_trims_calls/1",
            &[(2, 1, "Function 'f' expects 2 arguments but got 1.", TestSeverity::Error)],
        );
        cx.simulate_keystrokes("cmd-.");
        draw(cx);
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.code_actions.len(), 1);
            assert_eq!(editor.code_actions[0].title, "Add 1 missing argument");
        });
        cx.simulate_keystrokes("enter");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "function f(a, b) { return a + b; }\nf(1, undefined);\n"
        );
        assert!(cx.debug_bounds("editor-diagnostics-banner").is_none());
        assert_no_diagnostics(&editor, cx, "argument_count_quick_fix_fills_and_trims_calls/2");

        retained.borrow_mut().edit(&key, |buffer| {
            buffer.select_all();
            buffer.insert("function f(a, b) { return a + b; }\nf(1, 2, 3, 4);\n");
            let caret = buffer.text().rfind("f(1, 2, 3, 4)").unwrap();
            buffer.select(caret, caret);
        });
        draw(cx);
        cx.simulate_keystrokes("cmd-.");
        draw(cx);
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.code_actions[0].title, "Remove 2 extra arguments");
        });
        cx.simulate_keystrokes("enter");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "function f(a, b) { return a + b; }\nf(1, 2);\n"
        );
        assert!(cx.debug_bounds("editor-diagnostics-banner").is_none());
        assert_no_diagnostics(&editor, cx, "argument_count_quick_fix_fills_and_trims_calls/3");
    }

    #[gpui::test]
    fn syntax_quick_fix_adds_or_removes_delimiters(cx: &mut gpui::TestAppContext) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "syntax-fix.js".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some("function f() {\n  work();\n".into()));
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        retained
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(0, 0));
        draw(cx);
        assert_diagnostics(
            &editor,
            cx,
            "syntax_quick_fix_adds_or_removes_delimiters/1",
            &[(1, 14, "Unclosed '{'", TestSeverity::Error)],
        );
        cx.simulate_keystrokes("cmd-.");
        draw(cx);
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.code_actions.len(), 1);
            assert_eq!(editor.code_actions[0].title, "Add '}'");
        });
        cx.simulate_keystrokes("enter");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "function f() {\n  work();\n}\n"
        );
        assert!(cx.debug_bounds("editor-diagnostics-banner").is_none());
        assert_no_diagnostics(&editor, cx, "syntax_quick_fix_adds_or_removes_delimiters/2");

        retained.borrow_mut().edit(&key, |buffer| {
            buffer.select_all();
            buffer.insert("export let x = 1;\n}\n");
            let caret = buffer.text().rfind('}').unwrap();
            buffer.select(caret, caret);
        });
        draw(cx);
        cx.simulate_keystrokes("cmd-.");
        draw(cx);
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.code_actions[0].title, "Remove '}'");
        });
        cx.simulate_keystrokes("enter");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "export let x = 1;\n\n"
        );
        assert!(cx.debug_bounds("editor-diagnostics-banner").is_none());
        assert_no_diagnostics(&editor, cx, "syntax_quick_fix_adds_or_removes_delimiters/3");
    }

    #[gpui::test]
    fn missing_return_quick_fix_changes_or_removes_the_annotation(cx: &mut gpui::TestAppContext) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "returns-fix.ts".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents.borrow_mut().finish_load(
            1,
            &key.rel,
            Some("export function greet(): string {\n  console.log('hi');\n}\n".into()),
        );
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        retained
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(0, 0));
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        assert_diagnostics(
            &editor,
            cx,
            "missing_return_quick_fix_changes_or_removes_the_annotation/1",
            &[(1, 17, "Function returns 'string' but has no return statement.", TestSeverity::Error)],
        );
        cx.simulate_keystrokes("cmd-.");
        draw(cx);
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.code_actions.len(), 2);
            assert!(
                editor.code_actions[0]
                    .title
                    .contains("Change return type to 'void'")
            );
            assert_eq!(
                editor.code_actions[1].title,
                "Remove return type annotation"
            );
        });
        cx.simulate_keystrokes("enter");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "export function greet(): void {\n  console.log('hi');\n}\n"
        );
        assert!(cx.debug_bounds("editor-diagnostics-banner").is_none());
        assert_no_diagnostics(&editor, cx, "missing_return_quick_fix_changes_or_removes_the_annotation/2");

        retained.borrow_mut().edit(&key, |buffer| {
            buffer.select_all();
            buffer.insert("export function greet(): string {\n  console.log('hi');\n}\n");
            buffer.select(0, 0);
        });
        draw(cx);
        cx.simulate_keystrokes("cmd-.");
        draw(cx);
        cx.simulate_keystrokes("down enter");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "export function greet() {\n  console.log('hi');\n}\n"
        );
        assert!(cx.debug_bounds("editor-diagnostics-banner").is_none());
        assert_no_diagnostics(&editor, cx, "missing_return_quick_fix_changes_or_removes_the_annotation/3");
    }

    #[gpui::test]
    fn type_mismatch_quick_fix_changes_or_removes_the_annotation(cx: &mut gpui::TestAppContext) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "types-fix.ts".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents.borrow_mut().finish_load(
            1,
            &key.rel,
            Some("export const name: string = 42;\n".into()),
        );
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        retained
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(0, 0));
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        assert_diagnostics(
            &editor,
            cx,
            "type_mismatch_quick_fix_changes_or_removes_the_annotation/1",
            &[(1, 29, "Type 'number' is not assignable to type 'string'.", TestSeverity::Error)],
        );
        cx.simulate_keystrokes("cmd-.");
        draw(cx);
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.code_actions.len(), 2);
            assert!(
                editor.code_actions[0]
                    .title
                    .contains("Change type to 'number'")
            );
            assert_eq!(editor.code_actions[1].title, "Remove type annotation");
        });
        cx.simulate_keystrokes("enter");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "export const name: number = 42;\n"
        );
        assert!(cx.debug_bounds("editor-diagnostics-banner").is_none());
        assert_no_diagnostics(&editor, cx, "type_mismatch_quick_fix_changes_or_removes_the_annotation/2");

        retained.borrow_mut().edit(&key, |buffer| {
            buffer.select_all();
            buffer.insert("export const name: string = 42;\n");
            buffer.select(0, 0);
        });
        draw(cx);
        cx.simulate_keystrokes("cmd-.");
        draw(cx);
        cx.simulate_keystrokes("down enter");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "export const name = 42;\n"
        );
        assert!(cx.debug_bounds("editor-diagnostics-banner").is_none());
        assert_no_diagnostics(&editor, cx, "type_mismatch_quick_fix_changes_or_removes_the_annotation/3");
    }

    #[gpui::test]
    fn duplicate_declaration_quick_fix_renames_the_second_declaration(
        cx: &mut gpui::TestAppContext,
    ) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "dupes-fix.js".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents.borrow_mut().finish_load(
            1,
            &key.rel,
            Some("export const value = 1;\nexport const value = 2;\n".into()),
        );
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        retained.borrow_mut().edit(&key, |buffer| {
            let caret = buffer.text().rfind("value").unwrap();
            buffer.select(caret, caret);
        });
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        assert_diagnostics(
            &editor,
            cx,
            "duplicate_declaration_quick_fix_renames_the_second_declaration/1",
            &[(2, 14, "Duplicate top-level declaration 'value' (first declared on line 1).", TestSeverity::Error)],
        );
        cx.simulate_keystrokes("cmd-.");
        draw(cx);
        editor.read_with(cx, |editor, _| {
            assert!(editor.code_actions[0].title.contains("Rename duplicate"));
        });
        cx.simulate_keystrokes("enter");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "export const value = 1;\nexport const value2 = 2;\n"
        );
        assert!(cx.debug_bounds("editor-diagnostics-banner").is_none());
        assert_no_diagnostics(&editor, cx, "duplicate_declaration_quick_fix_renames_the_second_declaration/2");
    }

    #[gpui::test]
    fn duplicate_declaration_diagnostics_render_and_clear_after_fixing(
        cx: &mut gpui::TestAppContext,
    ) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "dupes.js".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents.borrow_mut().finish_load(
            1,
            &key.rel,
            Some("const value = 1;\nconst value = 2;\n".into()),
        );
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        assert_diagnostics(
            &editor,
            cx,
            "duplicate_declaration_diagnostics_render_and_clear_after_fixing/1",
            &[(2, 7, "Duplicate top-level declaration 'value' (first declared on line 1).", TestSeverity::Error)],
        );
        assert!(cx.debug_bounds("editor-error-marker-1").is_some());
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.diagnostics.len(), 1);
            assert_eq!(editor.diagnostics[0].source, "JavaScript");
            assert!(
                editor.diagnostics[0]
                    .message
                    .contains("Duplicate top-level")
            );
            assert!(editor.diagnostics[0].message.contains("line 1"));
        });

        retained.borrow_mut().edit(&key, |buffer| {
            buffer.select_all();
            buffer.insert("const value = 1;\nconst other = value;\nconsole.log(other);\n");
        });
        draw(cx);
        assert!(cx.debug_bounds("editor-diagnostics-banner").is_none());
        assert_no_diagnostics(&editor, cx, "duplicate_declaration_diagnostics_render_and_clear_after_fixing/2");
        assert!(cx.debug_bounds("editor-error-marker-1").is_none());
    }

    #[gpui::test]
    fn typescript_literal_type_diagnostics_render_and_clear_after_fixing(
        cx: &mut gpui::TestAppContext,
    ) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "types.ts".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents.borrow_mut().finish_load(
            1,
            &key.rel,
            Some("const name: string = 42;\nname;\n".into()),
        );
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        assert_diagnostics(
            &editor,
            cx,
            "typescript_literal_type_diagnostics_render_and_clear_after_fixing/1",
            &[(1, 22, "Type 'number' is not assignable to type 'string'.", TestSeverity::Error)],
        );
        assert!(cx.debug_bounds("editor-error-marker-0").is_some());
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.diagnostics.len(), 1);
            assert_eq!(editor.diagnostics[0].source, "TypeScript");
            assert!(editor.diagnostics[0].message.contains("not assignable"));
        });

        retained.borrow_mut().edit(&key, |buffer| {
            buffer.select_all();
            buffer.insert("const name: string = \"ok\";\nname;\n");
        });
        draw(cx);
        assert!(cx.debug_bounds("editor-diagnostics-banner").is_none());
        assert_no_diagnostics(&editor, cx, "typescript_literal_type_diagnostics_render_and_clear_after_fixing/2");
        assert!(cx.debug_bounds("editor-error-marker-0").is_none());
    }

    #[gpui::test]
    fn css_lint_findings_render_a_warning_marker(cx: &mut gpui::TestAppContext) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "empty.css".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some("a {}\n".into()));
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        assert_diagnostics(
            &editor,
            cx,
            "css_lint_findings_render_a_warning_marker/1",
            &[(1, 1, "Do not use empty rulesets", TestSeverity::Warning)],
        );
        assert!(cx.debug_bounds("editor-warning-marker-0").is_some());
        assert!(
            cx.debug_bounds("editor-error-marker-0").is_none(),
            "lint findings are warnings, not errors"
        );
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.diagnostics.len(), 1);
            assert!(editor.diagnostics[0].is_warning());
            assert_eq!(editor.diagnostics[0].message, "Do not use empty rulesets");
        });

        retained.borrow_mut().edit(&key, |buffer| {
            buffer.select_all();
            buffer.insert("a { color: red; }\n");
        });
        draw(cx);
        assert!(cx.debug_bounds("editor-diagnostics-banner").is_none());
        assert_no_diagnostics(&editor, cx, "css_lint_findings_render_a_warning_marker/2");
        assert!(cx.debug_bounds("editor-warning-marker-0").is_none());
    }

    #[test]
    fn editor_language_follows_the_reference_monaco_mapping() {
        for (rel, expected) in [
            ("src/a.ts", Some("typescript")),
            ("a.tsx", Some("typescript")),
            ("a.js", Some("javascript")),
            ("a.jsx", Some("javascript")),
            ("a.json", Some("json")),
            ("a.css", Some("css")),
            ("a.scss", Some("sass")),
            ("a.html", Some("html")),
            ("a.md", Some("markdown")),
            ("a.py", Some("python")),
            ("a.rs", Some("rust")),
            ("a.toml", Some("toml")),
            ("Dockerfile", Some("dockerfile")),
            ("a.sh", Some("bash")),
            ("a.txt", None),
            ("LICENSE", None),
        ] {
            assert_eq!(super::editor_language(rel), expected, "{rel}");
        }
    }

    #[test]
    fn line_text_runs_apply_token_colors_through_expanded_tabs() {
        let text = "\tconst answer = \"x\"; // note";
        let (display, mapping) = expand_tabs(text);
        let theme = Theme::default();
        let syntax = crate::syntax::highlight("typescript", text);
        assert!(!syntax.is_empty());
        let runs = super::line_text_runs(
            display.len(),
            &mapping,
            0,
            text.len(),
            &[],
            &syntax,
            &theme,
        );
        assert_eq!(
            runs.iter().map(|(_, len, _)| *len).sum::<usize>(),
            display.len(),
            "runs cover the whole display line"
        );
        let colors = runs.iter().map(|(_, _, color)| *color).collect::<Vec<_>>();
        let keyword = crate::syntax::color(crate::syntax::SyntaxToken::Keyword, &theme);
        let string = crate::syntax::color(crate::syntax::SyntaxToken::String, &theme);
        assert!(colors.contains(&keyword), "keyword is colored: {runs:?}");
        assert!(colors.contains(&string), "string is colored: {runs:?}");
        assert!(
            colors.iter().filter(|color| **color != theme.text).count() > 1,
            "multiple token colors reach the runs: {runs:?}"
        );
    }

    #[gpui::test]
    fn rendered_editor_colors_syntax_tokens(cx: &mut gpui::TestAppContext) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "highlight.ts".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents.borrow_mut().finish_load(
            1,
            &key.rel,
            Some("const answer = \"forty two\"; // note\n".into()),
        );
        let documents_for_editor = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents_for_editor, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        cx.simulate_resize(size(px(675.), px(300.)));
        cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
            editor.clone().into_any_element()
        });
        let theme = Theme::default();
        let keyword = crate::syntax::color(crate::syntax::SyntaxToken::Keyword, &theme);
        let string = crate::syntax::color(crate::syntax::SyntaxToken::String, &theme);
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.syntax_language, Some("typescript"));
            assert!(!editor.syntax_spans.is_empty(), "spans are cached");
            assert!(
                editor.last_painted_runs.contains(&keyword),
                "keyword run painted: {:?}",
                editor.last_painted_runs
            );
            assert!(
                editor.last_painted_runs.contains(&string),
                "string run painted: {:?}",
                editor.last_painted_runs
            );
        });
    }

    #[gpui::test]
    fn json_diagnostics_render_a_line_marker_and_clear_after_fixing(cx: &mut gpui::TestAppContext) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "broken.json".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some("{\n  \"a\": ,\n}\n".into()));
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        assert_diagnostics(
            &editor,
            cx,
            "json_diagnostics_render_a_line_marker_and_clear_after_fixing/1",
            &[(2, 8, "Value expected", TestSeverity::Error)],
        );
        assert!(cx.debug_bounds("editor-error-marker-1").is_some());
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.diagnostics.len(), 1);
            assert_eq!(editor.diagnostics[0].line, 2);
        });

        retained.borrow_mut().edit(&key, |buffer| {
            buffer.select_all();
            buffer.insert("{\"a\": 1}");
        });
        draw(cx);
        assert!(cx.debug_bounds("editor-diagnostics-banner").is_none());
        assert_no_diagnostics(&editor, cx, "json_diagnostics_render_a_line_marker_and_clear_after_fixing/2");
        assert!(cx.debug_bounds("editor-error-marker-1").is_none());
    }

    #[gpui::test]
    fn javascript_diagnostics_render_and_clear_after_fixing(cx: &mut gpui::TestAppContext) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "broken.js".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents.borrow_mut().finish_load(
            1,
            &key.rel,
            Some("function f() {\n  return 1;\n".into()),
        );
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        assert_diagnostics(
            &editor,
            cx,
            "javascript_diagnostics_render_and_clear_after_fixing/1",
            &[(1, 14, "Unclosed '{'", TestSeverity::Error)],
        );
        assert!(cx.debug_bounds("editor-error-marker-0").is_some());
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.diagnostics.len(), 1);
            assert_eq!(editor.diagnostics[0].source, "JavaScript");
            assert!(editor.diagnostics[0].message.contains("Unclosed '{'"));
        });

        retained.borrow_mut().edit(&key, |buffer| {
            buffer.select_all();
            buffer.insert("function f() {}");
        });
        draw(cx);
        assert!(cx.debug_bounds("editor-diagnostics-banner").is_none());
        assert_no_diagnostics(&editor, cx, "javascript_diagnostics_render_and_clear_after_fixing/2");
        assert!(cx.debug_bounds("editor-error-marker-0").is_none());
    }

    #[gpui::test]
    fn rename_validates_and_updates_open_workspace_documents(cx: &mut gpui::TestAppContext) {
        use super::*;
        use gpui::EntityInputHandler;
        let a = DocumentKey::new("/fixture".into(), "a.js".into());
        let b = DocumentKey::new("/fixture".into(), "b.js".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, a.clone(), true);
        documents
            .borrow_mut()
            .finish_load(1, &a.rel, Some("function foo() {}\nfoo();\n".into()));
        documents.borrow_mut().open(2, b.clone(), true);
        documents
            .borrow_mut()
            .finish_load(2, &b.rel, Some("foo();\n".into()));
        documents.borrow_mut().activate(&a);
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(a.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        retained.borrow_mut().edit(&a, |buffer| buffer.select(9, 9));
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        cx.simulate_keystrokes("f2");
        draw(cx);
        let input = editor.read_with(cx, |editor, _| editor.rename_input.clone());
        editor.read_with(cx, |editor, _| {
            assert!(editor.rename_open);
            assert_eq!(editor.rename_original, "foo");
            assert_eq!(editor.rename_targets.len(), 2);
            assert_eq!(
                editor
                    .rename_targets
                    .iter()
                    .map(|(_, ranges)| ranges.len())
                    .sum::<usize>(),
                3
            );
        });
        assert!(cx.debug_bounds("editor-rename").is_some());
        assert!(cx.debug_bounds("editor-rename-input").is_some());

        input.update_in(cx, |input, window, cx| {
            input.replace_text_in_range(None, "1bad", window, cx)
        });
        draw(cx);
        cx.simulate_keystrokes("enter");
        draw(cx);
        editor.read_with(cx, |editor, _| {
            assert!(editor.rename_open);
            assert!(
                editor
                    .rename_error
                    .as_deref()
                    .is_some_and(|error| error.contains("letter"))
            );
        });
        assert_eq!(
            retained.borrow().get(&a).unwrap().buffer.text(),
            "function foo() {}\nfoo();\n"
        );

        input.update_in(cx, |input, window, cx| {
            input.buffer.select_all();
            input.replace_text_in_range(None, "bar", window, cx)
        });
        draw(cx);
        cx.simulate_keystrokes("enter");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&a).unwrap().buffer.text(),
            "function bar() {}\nbar();\n"
        );
        assert_eq!(retained.borrow().get(&b).unwrap().buffer.text(), "bar();\n");
        editor.read_with(cx, |editor, _| {
            assert!(!editor.rename_open);
            assert_eq!(editor.selection_ranges(), vec![12..12]);
        });

        cx.simulate_keystrokes("cmd-z");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&a).unwrap().buffer.text(),
            "function foo() {}\nfoo();\n"
        );
        assert_eq!(
            retained.borrow().get(&b).unwrap().buffer.text(),
            "bar();\n",
            "cross-document undo remains document-local"
        );
    }

    #[test]
    fn enter_indent_follows_braces_python_colons_and_html_tags() {
        assert_eq!(
            enter_indent("app.ts", "if (ok) {", 9).as_deref(),
            Some("\n  ")
        );
        assert_eq!(
            enter_indent("app.ts", "if (ok) {}", 9).as_deref(),
            Some("\n  \n")
        );
        assert_eq!(
            enter_indent("app.ts", "  if (ok) {}", 11).as_deref(),
            Some("\n    \n  ")
        );
        assert_eq!(
            enter_indent("app.py", "if ok:", 6).as_deref(),
            Some("\n  ")
        );
        assert_eq!(
            enter_indent("page.html", "<div>", 5).as_deref(),
            Some("\n  ")
        );
        assert_eq!(
            enter_indent("page.html", "<div></div>", 5).as_deref(),
            Some("\n  \n")
        );
        assert_eq!(enter_indent("note.md", "text", 4), None);
        assert_eq!(enter_indent("config.yaml", "key: value", 10), None);
    }

    #[gpui::test]
    fn scrolling_a_large_file_does_not_rescan_the_document(cx: &mut gpui::TestAppContext) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "large.ts".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        let text = (0..1500)
            .map(|line| {
                format!(
                    "function line{line}(value: number) {{ if (value) {{ return value * 2; }} return 0; }}\n"
                )
            })
            .collect::<String>();
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some(text.clone()));
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        cx.simulate_resize(size(px(700.), px(400.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(700.), px(400.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        for _ in 0..3 {
            draw(cx);
        }
        super::paint_probe::reset();
        for _ in 0..6 {
            cx.simulate_event(gpui::ScrollWheelEvent {
                position: point(px(300.), px(200.)),
                delta: gpui::ScrollDelta::Pixels(point(px(0.), px(-420.))),
                ..Default::default()
            });
            cx.executor().advance_clock(Duration::from_millis(16));
            cx.run_until_parked();
            draw(cx);
        }
        let (text_scans, bracket_scans) = super::paint_probe::counts();
        assert!(
            text_scans <= 2,
            "scrolling rescanned the document text {text_scans} times"
        );
        assert!(
            bracket_scans < 20_000,
            "scrolling rescanned {bracket_scans} bracket ranges; per-line bucketing regressed"
        );
        let top = editor.read_with(cx, |editor, _| editor.list.logical_scroll_top());
        assert!(top.item_ix > 0, "the probe actually scrolled: {top:?}");
        let _ = text;
    }

    fn scroll_fixture(
        cx: &mut gpui::TestAppContext,
        lines: usize,
    ) -> (
        gpui::Entity<super::CodeEditor>,
        &mut gpui::VisualTestContext,
    ) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "scroll.ts".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents.borrow_mut().finish_load(
            1,
            &key.rel,
            Some(
                (0..lines)
                    .map(|line| format!("function line{line}(value: number) {{ return value; }}\n"))
                    .collect(),
            ),
        );
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        cx.simulate_resize(size(px(600.), px(320.)));
        (editor, cx)
    }

    #[gpui::test]
    fn enter_at_last_visible_line_does_not_jump_the_viewport(cx: &mut gpui::TestAppContext) {
        use super::*;
        let (editor, cx) = scroll_fixture(cx, 200);
        let draw = |cx: &mut gpui::VisualTestContext| {
            for _ in 0..2 {
                cx.draw(point(px(0.), px(0.)), size(px(600.), px(320.)), |_, _| {
                    editor.clone().into_any_element()
                });
            }
        };
        draw(cx);
        // End of the last row the 320px viewport can paint, derived from the
        // rendered bounds rather than a hard-coded document line.
        let caret = editor.read_with(cx, |editor, _| {
            let rows =
                (f32::from(editor.bounds.expect("paint records bounds").size.height) / LINE_HEIGHT)
                    .floor() as usize;
            let line = rows - 1;
            editor.starts[line + 1].saturating_sub(1)
        });
        editor.update(cx, |editor, cx| {
            editor.edit(|buffer| buffer.select(caret, caret), cx);
        });
        draw(cx);
        let before = editor.read_with(cx, |editor, _| editor.list.logical_scroll_top());
        cx.simulate_keystrokes("enter");
        draw(cx);
        editor.read_with(cx, |editor, _| {
            let after = editor.list.logical_scroll_top();
            assert!(
                after.item_ix <= before.item_ix + 1,
                "Enter on the last visible row scrolled {before:?} -> {after:?}"
            );
            let caret = editor.read(|buffer| buffer.caret()).expect("caret");
            let position = editor.position_at(caret).expect("the inserted line painted");
            let bounds = editor.bounds.expect("paint records bounds");
            assert!(
                position.y > bounds.top() + bounds.size.height / 2.,
                "the new line was revealed at the top: {position:?} in {bounds:?}"
            );
            assert!(
                position.y + px(LINE_HEIGHT) <= bounds.bottom() + px(0.5),
                "the caret row left the viewport: {position:?} in {bounds:?}, scroll={after:?}"
            );
        });
    }

    #[gpui::test]
    fn caret_above_the_viewport_is_revealed_at_the_top(cx: &mut gpui::TestAppContext) {
        use super::*;
        let (editor, cx) = scroll_fixture(cx, 400);
        let draw = |cx: &mut gpui::VisualTestContext| {
            for _ in 0..2 {
                cx.draw(point(px(0.), px(0.)), size(px(600.), px(320.)), |_, _| {
                    editor.clone().into_any_element()
                });
            }
        };
        draw(cx);
        editor.update(cx, |editor, _| {
            editor.list.scroll_to(ListOffset {
                item_ix: 120,
                offset_in_item: px(0.),
            });
        });
        draw(cx);
        let before = editor.read_with(cx, |editor, _| editor.list.logical_scroll_top());
        assert!(before.item_ix >= 120, "the fixture scrolled down: {before:?}");
        // A restored/pasted caret above the viewport must still come back.
        editor.update(cx, |editor, cx| {
            editor.edit(|buffer| buffer.select(0, 0), cx);
        });
        draw(cx);
        editor.read_with(cx, |editor, _| {
            let after = editor.list.logical_scroll_top();
            assert_eq!(after.item_ix, 0, "revealed at the top, not scrolled short");
            let position = editor.position_at(0).expect("caret painted");
            let bounds = editor.bounds.expect("paint records bounds");
            assert!(
                position.y <= bounds.top() + px(LINE_HEIGHT),
                "the caret is not aligned with the top row: {position:?} in {bounds:?}"
            );
        });
    }

    #[gpui::test]
    fn goto_line_far_below_the_viewport_still_reveals_the_target(
        cx: &mut gpui::TestAppContext,
    ) {
        use super::*;
        let (editor, cx) = scroll_fixture(cx, 400);
        let draw = |cx: &mut gpui::VisualTestContext| {
            for _ in 0..2 {
                cx.draw(point(px(0.), px(0.)), size(px(600.), px(320.)), |_, _| {
                    editor.clone().into_any_element()
                });
            }
        };
        draw(cx);
        cx.simulate_keystrokes("ctrl-g");
        draw(cx);
        editor.update_in(cx, |editor, _window, cx| {
            editor
                .goto_input
                .update(cx, |input, cx| input.set_text("200".into(), cx));
        });
        draw(cx);
        cx.simulate_keystrokes("enter");
        draw(cx);
        editor.read_with(cx, |editor, _| {
            let top = editor.list.logical_scroll_top();
            assert!(top.item_ix > 180, "goto 200 did not scroll there: {top:?}");
            let caret = editor.read(|buffer| buffer.caret()).expect("caret");
            let position = editor.position_at(caret).expect("goto target painted");
            let bounds = editor.bounds.expect("paint records bounds");
            assert!(
                position.y >= bounds.top() && position.y + px(LINE_HEIGHT) <= bounds.bottom(),
                "goto target is not visible: {position:?} in {bounds:?}, scroll={top:?}"
            );
            assert!(
                position.y > bounds.top() + bounds.size.height / 2.,
                "a downward jump was revealed at the top: {position:?} in {bounds:?}"
            );
        });
    }

    #[gpui::test]
    fn arrow_down_between_visible_lines_does_not_scroll(cx: &mut gpui::TestAppContext) {
        use super::*;
        let (editor, cx) = scroll_fixture(cx, 200);
        let draw = |cx: &mut gpui::VisualTestContext| {
            for _ in 0..2 {
                cx.draw(point(px(0.), px(0.)), size(px(600.), px(320.)), |_, _| {
                    editor.clone().into_any_element()
                });
            }
        };
        draw(cx);
        let start = editor.read_with(cx, |editor, _| editor.starts[5]);
        editor.update(cx, |editor, cx| {
            editor.edit(|buffer| buffer.select(start, start), cx);
        });
        draw(cx);
        let before = editor.read_with(cx, |editor, _| editor.list.logical_scroll_top());
        cx.simulate_keystrokes("down");
        draw(cx);
        editor.read_with(cx, |editor, _| {
            let after = editor.list.logical_scroll_top();
            assert_eq!(
                (after.item_ix, after.offset_in_item),
                (before.item_ix, before.offset_in_item),
                "moving the caret within the viewport scrolled the list"
            );
            assert!(
                editor.read(|buffer| buffer.caret()).is_some_and(|caret| caret > start),
                "the arrow key moved the caret"
            );
        });
    }

    #[gpui::test]
    fn precise_wheel_input_scrolls_without_animation_frames(cx: &mut gpui::TestAppContext) {
        use super::*;
        let (editor, cx) = scroll_fixture(cx, 400);
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(600.), px(320.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        let before = editor.read_with(cx, |editor, _| editor.list.logical_scroll_top());
        cx.simulate_event(gpui::ScrollWheelEvent {
            position: point(px(200.), px(150.)),
            delta: gpui::ScrollDelta::Pixels(point(px(0.), px(-240.))),
            ..Default::default()
        });
        let after = editor.read_with(cx, |editor, _| editor.list.logical_scroll_top());
        assert!(
            after.item_ix > before.item_ix || after.offset_in_item > before.offset_in_item,
            "precise input lands in the same frame: {before:?} -> {after:?}"
        );
        assert!(
            !editor.read_with(cx, |editor, _| editor.wheel_motion.is_running()),
            "precise input never queues an animation"
        );
    }

    #[gpui::test]
    fn discrete_wheel_ticks_ease_on_native_frames(cx: &mut gpui::TestAppContext) {
        use super::*;
        let (editor, cx) = scroll_fixture(cx, 400);
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(600.), px(320.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        let before = editor.read_with(cx, |editor, _| editor.list.logical_scroll_top());
        cx.simulate_event(gpui::ScrollWheelEvent {
            position: point(px(200.), px(150.)),
            delta: gpui::ScrollDelta::Lines(point(0., -3.)),
            ..Default::default()
        });
        let immediate = editor.read_with(cx, |editor, _| editor.list.logical_scroll_top());
        assert_eq!(
            (immediate.item_ix, immediate.offset_in_item),
            (before.item_ix, before.offset_in_item),
            "a discrete tick is rewound before it eases"
        );
        assert!(editor.read_with(cx, |editor, _| editor.wheel_motion.is_running()));
        let mut frames = 0;
        while editor.read_with(cx, |editor, _| editor.wheel_motion.is_running()) && frames < 40 {
            cx.executor().advance_clock(Duration::from_millis(8));
            cx.update(|window, cx| {
                window.simulate_next_frame(cx);
            });
            cx.run_until_parked();
            draw(cx);
            frames += 1;
        }
        assert!(frames < 40, "the eased scroll converges");
        let after = editor.read_with(cx, |editor, _| editor.list.logical_scroll_top());
        assert!(
            after.offset_in_item > before.offset_in_item || after.item_ix > before.item_ix,
            "the tick reached its destination: {before:?} -> {after:?}"
        );
    }

    #[test]
    fn comment_auto_close_only_applies_to_javascript_family() {
        assert!(comment_auto_close("x.ts", "/*", 2));
        assert!(comment_auto_close("x.jsx", "  /*", 4));
        assert!(!comment_auto_close("x.css", "/*", 2));
        assert!(!comment_auto_close("x.ts", "\"/*\"", 3));
    }

    fn apply_comment_edits(
        text: &str,
        edits: &[(std::ops::Range<usize>, String)],
    ) -> String {
        let mut output = text.to_owned();
        for (range, replacement) in edits.iter().rev() {
            output.replace_range(range.clone(), replacement);
        }
        output
    }

    #[test]
    fn line_comment_toggle_adds_removes_and_preserves_indentation() {
        let text = "const a = 1;\nconst b = 2;\n";
        let toggle = comment_toggle_for("x.ts", text, 0..text.len(), false).unwrap();
        assert_eq!(
            toggle.edits,
            vec![
                (0..0, "// ".to_owned()),
                (13..13, "// ".to_owned()),
            ]
        );
        let commented = apply_comment_edits(text, &toggle.edits);
        assert_eq!(commented, "// const a = 1;\n// const b = 2;\n");

        let second = comment_toggle_for("x.ts", &commented, 0..commented.len(), false).unwrap();
        assert_eq!(
            apply_comment_edits(&commented, &second.edits),
            text,
            "a fully commented selection toggles back"
        );

        let mixed = "// a\nb\n";
        let add = comment_toggle_for("x.ts", mixed, 0..mixed.len(), false).unwrap();
        assert_eq!(
            apply_comment_edits(mixed, &add.edits),
            "// // a\n// b\n",
            "one uncommented line makes the whole selection add comments"
        );

        let aligned = "  a\n    b\n";
        let add = comment_toggle_for("x.ts", aligned, 0..aligned.len(), false).unwrap();
        assert_eq!(
            apply_comment_edits(aligned, &add.edits),
            "  // a\n  //   b\n",
            "comments align at the selection's minimum indent column"
        );

        let blank = "a\n\nb\n";
        let add = comment_toggle_for("x.ts", blank, 0..blank.len(), false).unwrap();
        assert_eq!(apply_comment_edits(blank, &add.edits), "// a\n\n// b\n");
    }

    #[test]
    fn multi_cursor_occurrence_matching_follows_monaco_find_options() {
        let text = "Foo foo FOO foobar foo";
        assert_eq!(
            find_occurrences(text, "foo", false, false),
            vec![0..3, 4..7, 8..11, 12..15, 19..22]
        );
        assert_eq!(
            find_occurrences(text, "foo", true, false),
            vec![4..7, 12..15, 19..22]
        );
        assert_eq!(
            find_occurrences(text, "foo", true, true),
            vec![4..7, 19..22],
            "whole-word matching excludes the foobar prefix"
        );
        assert_eq!(
            find_occurrences(text, "foo", false, true),
            vec![0..3, 4..7, 8..11, 19..22]
        );
        assert!(find_occurrences(text, "", false, false).is_empty());
    }

    #[test]
    fn diagnostic_navigation_sorts_wraps_and_moves_to_next_or_previous() {
        let diagnostics = vec![
            crate::diagnostics::Diagnostic {
                source: "W3C",
                kind: crate::diagnostics::DiagnosticKind::Validation,
                line: 1,
                column: 2,
                message: "first".into(),
            },
            crate::diagnostics::Diagnostic {
                source: "W3C",
                kind: crate::diagnostics::DiagnosticKind::Validation,
                line: 3,
                column: 2,
                message: "second".into(),
            },
        ];
        let text = "aaa\nbbb\nccc\n";
        assert_eq!(diagnostic_target(text, 0, &diagnostics, true), Some(1));
        assert_eq!(diagnostic_target(text, 1, &diagnostics, true), Some(9));
        assert_eq!(diagnostic_target(text, 9, &diagnostics, true), Some(1));
        assert_eq!(diagnostic_target(text, 1, &diagnostics, false), Some(9));
        assert_eq!(diagnostic_target(text, 9, &diagnostics, false), Some(1));
        assert_eq!(
            diagnostic_target(text, 0, &[], true),
            None,
            "no diagnostics is a no-op"
        );
    }

    #[test]
    fn command_palette_filters_and_line_transforms_match_source_commands() {
        assert_eq!(
            palette_matches("sort"),
            vec!["Sort Lines Ascending", "Sort Lines Descending"]
        );
        assert!(palette_matches("comment").contains(&"Toggle Line Comment"));
        assert!(palette_matches("zzz").is_empty());

        let text = "b\na\nc\n";
        assert_eq!(
            sort_lines_at(text, 0..0, false),
            Some(("a\nb\nc\n".into(), 0..0))
        );
        assert_eq!(
            sort_lines_at(text, 0..0, true),
            Some(("c\nb\na\n".into(), 0..0))
        );
        assert_eq!(sort_lines_at("a\nb\n", 0..0, false), None);

        let selected = "z\nb\na\n";
        assert_eq!(
            sort_lines_at(selected, 2..5, false),
            Some(("z\na\nb\n".into(), 2..5))
        );
        assert_eq!(
            reverse_lines_at(text, 0..0),
            Some(("c\na\nb\n".into(), 0..0))
        );
        assert_eq!(
            delete_duplicate_lines_at("a\nb\na\nb\n", 0..0),
            Some(("a\nb\n".into(), 0..0))
        );

        assert_eq!(title_case("hello world"), "Hello World");
        assert_eq!(title_case("don't stop"), "Don't Stop");
        assert_eq!(apply_case_style("Hello", CaseStyle::Upper), "HELLO");
        assert_eq!(apply_case_style("Hello", CaseStyle::Lower), "hello");
        assert_eq!(
            transpose_at("hello world", 6),
            Some((5..7, "w ".into(), 7))
        );
        assert_eq!(
            transpose_at("hello world\nx", 11),
            Some((10..12, "\nd".into(), 12))
        );
        assert_eq!(transpose_at("abc", 0), Some((0..1, "a".into(), 1)));
        assert_eq!(transpose_at("abc", 3), None);
        assert_eq!(
            duplicate_selection_at("abc\ndef", 0..2),
            Some(("ababc\ndef".into(), 2..4))
        );
        assert_eq!(
            duplicate_selection_at("a\nb", 0..0),
            Some(("a\na\nb".into(), 2..2))
        );
        assert_eq!(spaces_to_next_tab_stop("ab", 0), "  ");
        assert_eq!(spaces_to_next_tab_stop("ab", 1), " ");
        assert_eq!(spaces_to_next_tab_stop("ab", 2), "  ");
        assert_eq!(spaces_to_next_tab_stop("\ta", 1), "  ");
        assert_eq!(
            remove_brackets_at("call(a)", 5..5),
            Some(("calla".into(), 4..4))
        );
        assert_eq!(
            remove_brackets_at("call(a)", 0..7),
            Some(("calla".into(), 0..5))
        );
        assert_eq!(remove_brackets_at("call(a)", 0..0), None);

        let symbols = vec![
            crate::symbols::SymbolLocation {
                offset: 0,
                line: 1,
                column: 1,
                preview: "function alpha() {}".into(),
            },
            crate::symbols::SymbolLocation {
                offset: 20,
                line: 2,
                column: 1,
                preview: "const beta = 1".into(),
            },
        ];
        assert_eq!(filter_symbols(&symbols, "bet").len(), 1);
        assert_eq!(filter_symbols(&symbols, "BET")[0].preview, "const beta = 1");
        assert_eq!(filter_symbols(&symbols, "").len(), 2);
    }

    #[test]
    fn case_styles_match_monaco_word_boundaries() {
        assert_eq!(
            apply_case_style("HelloWorld", CaseStyle::Snake),
            "hello_world"
        );
        assert_eq!(
            apply_case_style("HTTPServer", CaseStyle::Snake),
            "http_server"
        );
        assert_eq!(
            apply_case_style("version2Beta", CaseStyle::Snake),
            "version2_beta"
        );

        assert_eq!(
            apply_case_style("Hello world", CaseStyle::Camel),
            "helloWorld"
        );
        assert_eq!(
            apply_case_style("hello_world-test value", CaseStyle::Camel),
            "helloWorldTestValue"
        );
        assert_eq!(
            apply_case_style("foo__bar", CaseStyle::Camel),
            "fooBar"
        );

        assert_eq!(
            apply_case_style("hello_world-test value", CaseStyle::Pascal),
            "HelloWorldTestValue"
        );
        assert_eq!(
            apply_case_style("foo.bar baz", CaseStyle::Pascal),
            "Foo.BarBaz"
        );

        assert_eq!(
            apply_case_style("HelloWorld", CaseStyle::Kebab),
            "hello-world"
        );
        assert_eq!(
            apply_case_style("HTTP_Server", CaseStyle::Kebab),
            "http-server"
        );
        assert_eq!(
            apply_case_style("myURL", CaseStyle::Kebab),
            "my-url"
        );
        assert_eq!(
            apply_case_style("foo__bar", CaseStyle::Kebab),
            "foo-_bar",
            "underscore replacement follows Source's non-overlapping regex scan"
        );
        assert_eq!(
            palette_matches("snake case"),
            vec!["Transform to Snake Case"]
        );
        assert_eq!(
            palette_matches("kebab case"),
            vec!["Transform to Kebab Case"]
        );
    }

    #[test]
    fn delete_all_left_and_right_follow_monaco_line_boundaries() {
        let apply = |left: bool, range: std::ops::Range<usize>| {
            let (edits, mapped) =
                delete_all_edits("abc\ndef", std::slice::from_ref(&range), left).unwrap();
            (apply_comment_edits("abc\ndef", &edits), mapped)
        };
        assert_eq!(apply(true, 1..1), ("bc\ndef".into(), vec![0]));
        assert_eq!(apply(true, 4..4), ("abcdef".into(), vec![3]));
        assert_eq!(apply(true, 1..6), ("f".into(), vec![0]));
        let empty = 0..0;
        assert!(delete_all_edits("abc\ndef", std::slice::from_ref(&empty), true).is_none());
        assert_eq!(apply(false, 1..1), ("a\ndef".into(), vec![1]));
        assert_eq!(apply(false, 3..3), ("abcdef".into(), vec![3]));
        assert_eq!(apply(false, 1..2), ("ac\ndef".into(), vec![1]));
        let end = 7..7;
        assert!(delete_all_edits("abc\ndef", std::slice::from_ref(&end), false).is_none());
    }

    #[test]
    fn trim_trailing_whitespace_skips_cursor_lines_and_strings() {
        assert_eq!(
            trim_trailing_whitespace_at("a  \nb\t\nc  ", 0, ".ts"),
            Some(("a\nb\nc".into(), 0))
        );
        assert_eq!(
            trim_trailing_whitespace_at("a  \nb\t\nc  ", 3, ".ts"),
            Some(("a  \nb\nc".into(), 3)),
            "the caret line is skipped when the caret sits at its end"
        );
        assert_eq!(
            trim_trailing_whitespace_at("a  \nb\t\nc  ", 2, ".ts"),
            Some(("a \nb\nc".into(), 2)),
            "trimming starts at the caret inside trailing whitespace"
        );
        assert_eq!(trim_trailing_whitespace_at("a\nb", 0, ".ts"), None);
        assert_eq!(
            trim_trailing_whitespace_at("`a  \nb`\nc  ", 0, ".ts"),
            Some(("`a  \nb`\nc".into(), 0)),
            "whitespace inside a multiline string is not trimmed"
        );
        assert_eq!(
            trim_trailing_whitespace_at("a  // note  ", 0, ".ts"),
            Some(("a  // note".into(), 0))
        );
        assert_eq!(
            trim_trailing_whitespace_at("const re = /abc  \nconst x = 1  ", 0, ".ts"),
            Some(("const re = /abc  \nconst x = 1".into(), 0)),
            "an unterminated regex protects only its own line"
        );
        assert_eq!(
            trim_trailing_whitespace_at("const re = /abc  /   ", 0, ".ts"),
            Some(("const re = /abc  /".into(), 0)),
            "whitespace after a closed regex is trimmed"
        );
        assert_eq!(
            trim_trailing_whitespace_at("a = b / 2  ", 0, ".ts"),
            Some(("a = b / 2".into(), 0)),
            "division is not treated as a regex"
        );
    }

    #[test]
    fn indent_and_outdent_shift_selected_lines_and_preserve_selection() {
        fn one(start: usize, end: usize) -> Vec<std::ops::Range<usize>> {
            std::iter::once(start..end).collect()
        }
        let (edits, mapped) = shift_line_edits("a\nb", &one(0, 0), false).unwrap();
        assert_eq!(apply_comment_edits("a\nb", &edits), "  a\nb");
        assert_eq!(mapped, vec![2..2]);

        let (edits, mapped) = shift_line_edits("a\nb", &one(0, 3), false).unwrap();
        assert_eq!(apply_comment_edits("a\nb", &edits), "  a\n  b");
        assert_eq!(mapped, vec![0..7]);

        let (edits, mapped) = shift_line_edits("a\n\nb", &one(0, 4), false).unwrap();
        assert_eq!(apply_comment_edits("a\n\nb", &edits), "  a\n\n  b");
        assert_eq!(mapped, vec![0..8]);

        let (edits, mapped) = shift_line_edits("", &one(0, 0), false).unwrap();
        assert_eq!(apply_comment_edits("", &edits), "  ");
        assert_eq!(mapped, vec![2..2]);

        let (edits, mapped) = shift_line_edits("    a\n b", &one(0, 0), true).unwrap();
        assert_eq!(apply_comment_edits("    a\n b", &edits), "  a\n b");
        assert_eq!(mapped, vec![0..0]);

        let (edits, mapped) = shift_line_edits("    a", &one(2, 2), true).unwrap();
        assert_eq!(apply_comment_edits("    a", &edits), "  a");
        assert_eq!(mapped, vec![0..0]);

        let (edits, mapped) = shift_line_edits("\ta", &one(1, 1), true).unwrap();
        assert_eq!(apply_comment_edits("\ta", &edits), "a");
        assert_eq!(mapped, vec![0..0]);

        assert!(shift_line_edits("a", &one(0, 0), true).is_none());

        let (edits, mapped) = shift_line_edits("  a\n  b", &one(0, 7), true).unwrap();
        assert_eq!(apply_comment_edits("  a\n  b", &edits), "a\nb");
        assert_eq!(mapped, vec![0..3]);
    }

    #[test]
    fn join_lines_matches_monaco_whitespace_and_caret_rules() {
        assert_eq!(
            join_lines_at("hello\nworld", 1..1),
            Some(("hello world".into(), 5..5))
        );
        assert_eq!(join_lines_at("hello\nworld", 7..7), None);
        assert_eq!(
            join_lines_at("hello   \nworld", 0..0),
            Some(("hello world".into(), 6..6))
        );
        assert_eq!(
            join_lines_at("hello\n   world", 0..0),
            Some(("hello world".into(), 5..5))
        );
        assert_eq!(
            join_lines_at("hello\n\nworld", 0..0),
            Some(("hello\nworld".into(), 5..5))
        );
        assert_eq!(
            join_lines_at("hello\nworld", 1..3),
            Some(("hello world".into(), 1..3))
        );
        assert_eq!(
            join_lines_at("a\nb\nc", 0..3),
            Some(("a b\nc".into(), 0..3))
        );
        assert_eq!(
            join_lines_at("a\nb\nc", 0..5),
            Some(("a b c".into(), 0..5))
        );
        assert_eq!(join_lines_at("a\n", 0..0), Some(("a".into(), 1..1)));
        assert_eq!(
            join_lines_at("\nworld", 0..0),
            Some(("world".into(), 0..0))
        );
    }

    #[test]
    fn insert_and_delete_line_commands_match_monaco_line_boundaries() {
        assert_eq!(
            insert_line_at("a\n  b\nc", 5, false, ".ts"),
            ("a\n  b\n  \nc".into(), 8)
        );
        assert_eq!(
            insert_line_at("a\n  b\nc", 5, true, ".ts"),
            ("a\n\n  b\nc".into(), 2)
        );
        assert_eq!(
            insert_line_at("a\nb", 0, true, ".ts"),
            ("\na\nb".into(), 0)
        );
        assert_eq!(
            insert_line_at("  if (ok) {\n  x", 11, false, "x.ts"),
            ("  if (ok) {\n    \n  x".into(), 16)
        );
        assert_eq!(
            insert_line_at("if (x) {\n  y\n}", 9, true, "x.ts"),
            ("if (x) {\n  \n  y\n}".into(), 11)
        );
        assert_eq!(
            insert_line_at("if ok:\n  x", 6, false, "x.py"),
            ("if ok:\n  \n  x".into(), 9)
        );
        assert_eq!(
            insert_line_at("  <div>\n  x", 7, false, "x.html"),
            ("  <div>\n    \n  x".into(), 12)
        );

        assert_eq!(
            delete_lines_at("a\nb\nc\n", 2..2, 2),
            Some(("a\nc\n".into(), 2))
        );
        assert_eq!(
            delete_lines_at("a\nb\nc\n", 0..0, 0),
            Some(("b\nc\n".into(), 0))
        );
        assert_eq!(
            delete_lines_at("a\nb\nc\n", 4..4, 4),
            Some(("a\nb\n".into(), 4))
        );
        assert_eq!(
            delete_lines_at("a\nb", 2..2, 2),
            Some(("a".into(), 1))
        );
        assert_eq!(
            delete_lines_at("abc", 1..1, 1),
            Some((String::new(), 0))
        );
        assert_eq!(
            delete_lines_at("a\nb\nc\n", 2..4, 2),
            Some(("a\nc\n".into(), 2))
        );
        assert_eq!(
            delete_lines_at("a\n\nb", 2..2, 2),
            Some(("a\nb".into(), 2))
        );
        assert_eq!(
            delete_lines_at("a\nb\nc\n", 2..5, 2),
            Some(("a\n".into(), 2))
        );
    }

    #[test]
    fn copy_line_block_matches_monacos_copy_up_and_down_selection_rules() {
        let text = "first\nsecond line\nthird line\nfourth line\nfifth";
        assert_eq!(
            copy_line_block(text, 0..2, true),
            Some((
                "first\nfirst\nsecond line\nthird line\nfourth line\nfifth".into(),
                6..8
            ))
        );
        assert_eq!(
            copy_line_block(text, 0..2, false),
            Some((
                "first\nfirst\nsecond line\nthird line\nfourth line\nfifth".into(),
                0..2
            )),
            "copy up keeps the cursor on the original line"
        );
        assert_eq!(
            copy_line_block(text, 28..28, false),
            Some((
                "first\nsecond line\nthird line\nthird line\nfourth line\nfifth".into(),
                28..28
            ))
        );
        assert_eq!(
            copy_line_block(text, 41..43, true),
            Some((
                "first\nsecond line\nthird line\nfourth line\nfifth\nfifth".into(),
                47..49
            ))
        );
        assert_eq!(
            copy_line_block(text, 6..31, false),
            Some((
                "first\nsecond line\nthird line\nfourth line\nsecond line\nthird line\nfourth line\nfifth".into(),
                6..31
            ))
        );
        assert_eq!(
            copy_line_block("a\n\nb", 2..2, true),
            Some(("a\n\n\nb".into(), 3..3))
        );
        assert_eq!(
            copy_line_block("a\n\nb", 2..2, false),
            Some(("a\n\n\nb".into(), 2..2))
        );
    }

    #[test]
    fn move_line_block_swaps_lines_and_tracks_the_block_selection() {
        let text = "a\nb\nc\n";
        assert_eq!(
            move_line_block(text, 2..3, true, ".ts"),
            Some(("a\nc\nb\n".into(), 4..5))
        );
        assert_eq!(
            move_line_block(text, 2..3, false, ".ts"),
            Some(("b\na\nc\n".into(), 0..1))
        );
        assert_eq!(move_line_block(text, 0..1, false, ".ts"), None);
        assert_eq!(move_line_block("a\nb\nc", 4..5, true, ".ts"), None);

        let text = "a\nb\nc\nd\n";
        assert_eq!(
            move_line_block(text, 2..6, true, ".ts"),
            Some(("a\nd\nb\nc\n".into(), 4..8))
        );
        assert_eq!(
            move_line_block(text, 2..6, false, ".ts"),
            Some(("b\nc\na\nd\n".into(), 0..4))
        );
        assert_eq!(
            move_line_block(text, 2..2, true, ".ts"),
            Some(("a\nc\nb\nd\n".into(), 4..4))
        );
        assert_eq!(
            move_line_block("a\nb", 2..3, false, ".ts"),
            Some(("b\na".into(), 0..1))
        );

        assert_eq!(
            move_line_block("a\nif (x) {\n}\n", 0..1, true, ".ts"),
            Some(("if (x) {\n  a\n}\n".into(), 9..12))
        );
        assert_eq!(
            move_line_block("if (x) {\n}\nb\nc\n", 11..14, false, ".ts"),
            Some(("if (x) {\n  b\n  c\n}\n".into(), 9..16))
        );
        assert_eq!(
            move_line_block("a\n  b\n  c\nd\n", 4..4, true, ".ts"),
            Some(("a\n  c\n  b\nd\n".into(), 8..8))
        );
        assert_eq!(
            move_line_block("a\n  b\n  c\nd\n", 2..10, true, ".ts"),
            Some(("a\nd\nb\nc\n".into(), 4..8))
        );
    }

    #[test]
    fn goto_line_parses_monaco_formats_and_counts_back_from_the_end() {
        let text = "one\ntwo\nthree\n";
        assert_eq!(parse_goto_line("2", 4), Some((2, 1)));
        assert_eq!(parse_goto_line("2:3", 4), Some((2, 3)));
        assert_eq!(parse_goto_line("2,3", 4), Some((2, 3)));
        assert_eq!(parse_goto_line("2#3", 4), Some((2, 3)));
        assert_eq!(parse_goto_line(":-1", 4), Some((4, 1)));
        assert_eq!(parse_goto_line("-2", 4), Some((3, 1)));
        assert_eq!(parse_goto_line("0", 4), None);
        assert_eq!(parse_goto_line("9", 4), None);
        assert_eq!(parse_goto_line("abc", 4), None);
        assert_eq!(goto_line_offset(text, "1:1"), Some(0));
        assert_eq!(goto_line_offset(text, "2:3"), Some(6));
        assert_eq!(goto_line_offset(text, "3:100"), Some(13));
        assert_eq!(goto_line_offset(text, ":-1"), Some(14));
    }

    #[test]
    fn add_cursor_translation_preserves_grapheme_columns() {
        let text = "one\ntwo\nthree\n";
        assert_eq!(translate_line_offset(text, 3, false), Some(7));
        assert_eq!(translate_line_offset(text, 7, false), Some(11));
        assert_eq!(translate_line_offset(text, 11, true), Some(7));
        assert_eq!(translate_line_offset(text, 4, true), Some(0));
        assert_eq!(translate_line_offset(text, 0, true), None);
        assert_eq!(
            translate_line_offset(text, 13, false),
            Some(14),
            "the trailing newline creates an empty final logical line"
        );
        assert_eq!(translate_line_offset("one\ntwo", 7, false), None);
        assert_eq!(translate_line_offset("aa\néé\n", 2, false), Some(7));
    }

    #[test]
    fn comment_toggle_uses_monaco_language_tokens_and_block_fallback() {
        assert_eq!(comment_config("x.ts").line, Some("//"));
        assert_eq!(comment_config("x.css").line, None);
        assert_eq!(comment_config("page.html").block, Some(("<!--", "-->")));
        assert_eq!(comment_config("note.md").block, Some(("<!--", "-->")));
        assert_eq!(comment_config("script.py").line, Some("#"));
        assert_eq!(comment_config("query.sql").line, Some("--"));
        assert_eq!(comment_config("note.txt"), Default::default());

        let css = "a { color: red; }\n";
        let toggle = comment_toggle_for("x.css", css, 0..css.len(), false).unwrap();
        assert_eq!(
            apply_comment_edits(css, &toggle.edits),
            "/* a { color: red; } */\n"
        );
        let closed = apply_comment_edits(css, &toggle.edits);
        let remove = comment_toggle_for("x.css", &closed, 0..closed.len(), false).unwrap();
        assert_eq!(apply_comment_edits(&closed, &remove.edits), css);

        let html = "<div></div>\n";
        let toggle = comment_toggle_for("page.html", html, 0..html.len(), false).unwrap();
        assert_eq!(
            apply_comment_edits(html, &toggle.edits),
            "<!-- <div></div> -->\n"
        );

        let js = "const a = 1;\n";
        let block = comment_toggle_for("x.ts", js, 0..js.len(), true).unwrap();
        assert_eq!(
            apply_comment_edits(js, &block.edits),
            "/* const a = 1; */\n",
            "Shift+Alt+A forces the block-comment command"
        );

        let empty = "";
        let toggle = comment_toggle_for("x.ts", empty, 0..0, true).unwrap();
        assert_eq!(
            apply_comment_edits(empty, &toggle.edits),
            "/*  */",
            "a collapsed block toggle inserts both tokens"
        );
        assert_eq!(toggle.selection, 3..3, "the caret sits inside the block");

        assert!(comment_toggle_for("note.txt", "plain", 0..5, false).is_none());
    }

    #[gpui::test]
    fn editor_auto_closes_jsdoc_comment_pair(cx: &mut gpui::TestAppContext) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "doc.ts".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents.borrow_mut().finish_load(1, &key.rel, Some(String::new()));
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        for ch in ["/", "*", "*"] {
            editor.update_in(cx, |editor, window, cx| {
                editor.replace_text_in_range(None, ch, window, cx);
            });
        }
        let document = retained.borrow();
        let buffer = &document.get(&key).unwrap().buffer;
        assert_eq!(buffer.text(), "/** */");
        assert_eq!(buffer.caret(), 3);
    }

    #[gpui::test]
    fn editor_toggles_line_comments_with_cmd_slash_and_undoes_once(
        cx: &mut gpui::TestAppContext,
    ) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "comment.ts".into());
        let source = "const a = 1;\nconst b = 2;\n";
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some(source.into()));
        documents
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(0, source.len()));
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        cx.simulate_keystrokes("cmd-/");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "// const a = 1;\n// const b = 2;\n"
        );
        cx.simulate_keystrokes("cmd-z");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            source,
            "the whole comment toggle is one undo step"
        );
    }

    #[test]
    fn editor_selection_and_line_highlight_use_profile_selected_color() {
        let theme = Theme::default();
        assert_eq!(editor_selection_fill(&theme), theme.selected);
        assert_ne!(
            editor_selection_fill(&theme),
            gpui::rgba(0x3a83f740),
            "selection no longer uses the old hard-coded accent fill"
        );
    }

    #[test]
    fn smooth_caret_fades_and_resets_visibility() {
        let mut caret = SmoothCaret {
            opacity: 1.,
            target: 1.,
            remaining: CARET_HOLD_FRAMES,
            running: false,
            generation: 0,
        };
        for _ in 0..CARET_HOLD_FRAMES {
            caret.tick();
        }
        caret.tick();
        assert!(caret.opacity() < 1.0, "the hidden phase starts fading");
        for _ in 0..16 {
            caret.tick();
        }
        assert!(caret.opacity() <= 0.01, "fade reaches transparent");
        caret.reset_values();
        assert_eq!(caret.opacity(), 1.0);
    }

    #[gpui::test]
    fn smooth_caret_timer_fades_only_while_focused(cx: &mut gpui::TestAppContext) {
        let caret = cx.new(SmoothCaret::new);
        caret.update(cx, |caret, cx| caret.update_state(true, cx));
        cx.executor().advance_clock(
            CARET_FRAME * CARET_HOLD_FRAMES + CARET_FRAME * 16,
        );
        cx.run_until_parked();
        assert!(
            caret.read_with(cx, |caret, _| caret.opacity()) < 0.5,
            "focused caret fades through its blink cycle"
        );
        caret.update(cx, |caret, cx| caret.update_state(false, cx));
        assert_eq!(
            caret.read_with(cx, |caret, _| caret.opacity()),
            1.0,
            "blur restores a steady visible caret"
        );
        cx.executor().advance_clock(CARET_FRAME * 4);
        cx.run_until_parked();
        assert_eq!(caret.read_with(cx, |caret, _| caret.opacity()), 1.0);
    }

    #[test]
    fn auto_pair_helpers_close_openings_skip_closings_and_erase_pairs() {
        assert!(matches!(
            auto_pair_action('(', "", 0, auto_pair_policy("x.ts"), false, false),
            Some(PairAction::Insert(')'))
        ));
        assert!(matches!(
            auto_pair_action('(', ")", 0, auto_pair_policy("x.ts"), false, false),
            Some(PairAction::Skip)
        ));
        assert!(matches!(
            auto_pair_action(')', ")", 0, auto_pair_policy("x.ts"), false, false),
            Some(PairAction::Skip)
        ));
        assert!(
            auto_pair_action('\'', "don", 3, auto_pair_policy("x.ts"), false, false).is_none(),
            "quotes after a word do not auto-close"
        );
        assert_eq!(auto_pair_policy("note.md").double_quote, QuoteRule::Never);
        assert_eq!(auto_pair_policy("app.ts").double_quote, QuoteRule::NotString);
        assert_eq!(
            auto_pair_policy("app.ts").single_quote,
            QuoteRule::NotStringOrComment
        );
        assert!(!auto_pair_policy("data.json").parens);
        assert!(!auto_pair_policy("page.html").angle);
        assert!(auto_pair_policy("page.html").surround_angle);
        assert!(auto_pair_policy("note.md").angle);
        assert_eq!(surround_close_for('(', auto_pair_policy("x.ts")), Some(')'));
        assert_eq!(surround_close_for('"', auto_pair_policy("x.ts")), Some('"'));
        assert_eq!(surround_close_for('"', auto_pair_policy("note.md")), None);
        assert!(
            auto_pair_action('<', "", 0, auto_pair_policy("page.html"), false, false).is_none(),
            "HTML only surrounds < >, it does not auto-close them"
        );
        assert!(matches!(
            auto_pair_action('<', "", 0, auto_pair_policy("note.md"), false, false),
            Some(PairAction::Insert('>'))
        ));
        assert_eq!(
            surround_close_for('<', auto_pair_policy("page.html")),
            Some('>')
        );
        let (inside_string, inside_comment) = pair_context("let s = \"inside\";", 10);
        assert!(inside_string && !inside_comment);
        let (inside_string, inside_comment) = pair_context("// inside comment", 5);
        assert!(!inside_string && inside_comment);
        assert_eq!(auto_pair_erase("()", 1, false), Some(0..2));
        assert_eq!(auto_pair_erase("[]", 1, false), Some(0..2));
        assert_eq!(auto_pair_erase("(a)", 2, false), None);
        assert_eq!(auto_pair_erase("<>", 1, false), None);
        assert_eq!(auto_pair_erase("<>", 1, true), Some(0..2));
    }

    #[gpui::test]
    fn editor_auto_closes_pairs_overtypes_and_removes_empty_pairs(
        cx: &mut gpui::TestAppContext,
    ) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "auto-pair.ts".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some("value".into()));
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        cx.simulate_resize(size(px(675.), px(300.)));
        editor.update_in(cx, |editor, window, cx| {
            editor.replace_text_in_range(None, "(", window, cx);
        });
        assert_eq!(retained.borrow().get(&key).unwrap().buffer.text(), "()value");
        assert_eq!(retained.borrow().get(&key).unwrap().buffer.caret(), 1);
        editor.update_in(cx, |editor, window, cx| {
            editor.replace_text_in_range(None, ")", window, cx);
        });
        assert_eq!(retained.borrow().get(&key).unwrap().buffer.text(), "()value");
        assert_eq!(retained.borrow().get(&key).unwrap().buffer.caret(), 2);
        editor.update_in(cx, |editor, window, cx| {
            editor.replace_text_in_range(None, "\"", window, cx);
        });
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "()\"\"value"
        );
        cx.simulate_keystrokes("backspace");
        assert_eq!(retained.borrow().get(&key).unwrap().buffer.text(), "()value");
    }

    #[gpui::test]
    fn editor_enter_smart_indents_between_braces(cx: &mut gpui::TestAppContext) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "indent.ts".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some("if (ok) {}".into()));
        let retained = documents.clone();
        let (_editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        retained.borrow_mut().edit(&key, |buffer| buffer.select(9, 9));
        cx.simulate_keystrokes("enter");
        let document = retained.borrow();
        let buffer = &document.get(&key).unwrap().buffer;
        assert_eq!(buffer.text(), "if (ok) {\n  \n}");
        assert_eq!(buffer.caret(), 12);
    }

    #[gpui::test]
    fn editor_wraps_selection_when_typing_an_opening_pair(cx: &mut gpui::TestAppContext) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "surround.ts".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some("value".into()));
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        retained
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(0, 5));
        editor.update_in(cx, |editor, window, cx| {
            editor.replace_text_in_range(None, "(", window, cx);
        });
        let document = retained.borrow();
        let buffer = &document.get(&key).unwrap().buffer;
        assert_eq!(buffer.text(), "(value)");
        assert_eq!(buffer.selection(), 1..6);
    }

    #[gpui::test]
    fn matching_bracket_highlight_follows_the_caret_and_skips_strings(
        cx: &mut gpui::TestAppContext,
    ) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "brackets.js".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents.borrow_mut().finish_load(
            1,
            &key.rel,
            Some("function f() {\n  return (1 + 2);\n  // )\n}\n".into()),
        );
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        cx.simulate_resize(size(px(675.), px(320.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(320.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        let text = retained
            .borrow()
            .get(&key)
            .unwrap()
            .buffer
            .text()
            .to_owned();
        let open = text.find("(1").unwrap();
        let close = text.find(");").unwrap();
        retained
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(open + 1, open + 1));
        draw(cx);
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.brackets, vec![open..open + 1, close..close + 1]);
            assert_eq!(
                editor.bracket_colors.len(),
                6,
                "structural brackets are colorized, the comment bracket is not"
            );
            let brace = text.find('{').unwrap();
            assert_eq!(
                editor
                    .bracket_colors
                    .iter()
                    .find(|(range, _)| range.start == brace)
                    .map(|(_, depth)| *depth),
                Some(0)
            );
            assert_eq!(
                editor
                    .bracket_colors
                    .iter()
                    .find(|(range, _)| range.start == open)
                    .map(|(_, depth)| *depth),
                Some(1)
            );
            let comment = text.find("// )").unwrap() + 3;
            assert!(
                !editor
                    .bracket_colors
                    .iter()
                    .any(|(range, _)| range.start == comment),
                "comment brackets never receive a depth color"
            );
        });

        retained
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(close, close));
        draw(cx);
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.brackets, vec![open..open + 1, close..close + 1]);
        });

        let comment = text.find("// )").unwrap() + 3;
        retained
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(comment, comment));
        draw(cx);
        editor.read_with(cx, |editor, _| assert!(editor.brackets.is_empty()));

        let brace_open = text.find('{').unwrap();
        let brace_close = text.rfind('}').unwrap();
        retained
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(brace_close, brace_close));
        draw(cx);
        editor.read_with(cx, |editor, _| {
            assert_eq!(
                editor.brackets,
                vec![brace_open..brace_open + 1, brace_close..brace_close + 1]
            );
        });

        retained
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(2, 2));
        draw(cx);
        editor.read_with(cx, |editor, _| assert!(editor.brackets.is_empty()));
    }

    #[gpui::test]
    fn occurrence_highlights_follow_the_caret_word_and_clear_on_selection(
        cx: &mut gpui::TestAppContext,
    ) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "highlights.js".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some("foo bar foo foo\n".into()));
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        retained
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(1, 1));
        draw(cx);
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.occurrences, vec![0..3, 8..11, 12..15]);
        });

        retained
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(5, 5));
        draw(cx);
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.occurrences, vec![4..7]);
        });

        retained
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(0, 3));
        draw(cx);
        editor.read_with(cx, |editor, _| assert!(editor.occurrences.is_empty()));
    }

    #[test]
    fn bracket_display_runs_map_source_offsets_through_tabs() {
        let text = "{\t[a]}";
        let (display, mapping) = expand_tabs(text);
        let colors = crate::brackets::colorized(text);
        let runs = bracket_display_runs(display.len(), &mapping, 0, text.len(), &colors);
        assert_eq!(
            runs.iter().map(|(_, len, _)| *len).sum::<usize>(),
            display.len(),
            "runs cover the entire display line"
        );
        assert_eq!(
            runs.iter()
                .filter(|(_, _, depth)| depth.is_some())
                .count(),
            4,
            "every structural bracket gets a colored run"
        );
        assert!(
            runs.iter().any(|(_, _, depth)| *depth == Some(0))
                && runs.iter().any(|(_, _, depth)| *depth == Some(1))
                && runs.iter().any(|(_, _, depth)| depth.is_none()),
            "outer, nested and default text runs all exist"
        );
        let first_only = bracket_display_runs(display.len(), &mapping, 0, 1, &colors);
        assert_eq!(
            first_only
                .iter()
                .filter(|(_, _, depth)| depth.is_some())
                .count(),
            1,
            "brackets from later lines are excluded"
        );
    }

    #[gpui::test]
    fn active_line_number_and_gutter_follow_the_caret(cx: &mut gpui::TestAppContext) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "active-line.txt".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents.borrow_mut().finish_load(
            1,
            &key.rel,
            Some("first\nsecond\nthird\n".into()),
        );
        let second = documents.borrow().get(&key).unwrap().buffer.text().find("second").unwrap();
        documents
            .borrow_mut()
            .edit(&key, |buffer| buffer.move_to(second, false));
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents.clone(), cx);
            window.focus(&editor.focus, cx);
            editor
        });
        cx.simulate_resize(size(px(675.), px(320.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(320.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        assert!(cx.debug_bounds("editor-current-line-number-1").is_some());
        assert!(cx.debug_bounds("editor-current-line-number-0").is_none());
        assert!(cx.debug_bounds("editor-current-line-number-2").is_none());

        let third = documents.borrow().get(&key).unwrap().buffer.text().find("third").unwrap();
        documents
            .borrow_mut()
            .edit(&key, |buffer| buffer.move_to(third, false));
        draw(cx);
        assert!(cx.debug_bounds("editor-current-line-number-2").is_some());
        assert!(cx.debug_bounds("editor-current-line-number-1").is_none());
    }

    #[gpui::test]
    fn the_line_number_is_visually_separate_from_the_code(cx: &mut gpui::TestAppContext) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "one-line.js".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents.borrow_mut().finish_load(
            1,
            &key.rel,
            Some("console.log('hello world!');\n".into()),
        );
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents.clone(), cx);
            window.focus(&editor.focus, cx);
            editor
        });
        cx.simulate_resize(size(px(675.), px(320.)));
        cx.draw(point(px(0.), px(0.)), size(px(675.), px(320.)), |_, _| {
            editor.clone().into_any_element()
        });
        let number = cx
            .debug_bounds("editor-current-line-number-0")
            .expect("line number");
        let code = cx.debug_bounds("editor-line-0").expect("code row");
        // The gutter and the code column are contiguous; the air lives inside
        // the gutter as right padding on the right-aligned number.
        assert_eq!(
            code.origin.x,
            number.origin.x + number.size.width,
            "the code column starts where the gutter ends"
        );
        assert!(
            LINE_NUMBER_RIGHT_PAD >= px(10.),
            "the number must keep at least 10px of air before the code, got {LINE_NUMBER_RIGHT_PAD:?}"
        );
    }

    fn draw_editor(cx: &mut VisualTestContext, editor: &Entity<CodeEditor>) {
        cx.draw(point(px(0.), px(0.)), size(px(675.), px(320.)), |_, _| {
            editor.clone().into_any_element()
        });
    }

    /// Focused markup editor with the caret placed at `caret`, drawn twice so
    /// the virtualized list has painted rows. Returns the retained documents so
    /// a test can move the caret and redraw.
    fn draw_markup_editor<'a>(
        cx: &'a mut TestAppContext,
        rel: &str,
        text: &str,
        caret: usize,
    ) -> (
        Entity<CodeEditor>,
        Rc<RefCell<Documents>>,
        DocumentKey,
        &'a mut VisualTestContext,
    ) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), rel.into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some(text.to_owned()));
        documents
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(caret, caret));
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        cx.simulate_resize(size(px(675.), px(320.)));
        draw_editor(cx, &editor);
        draw_editor(cx, &editor);
        (editor, retained, key, cx)
    }

    fn guide_and_paints(
        cx: &mut VisualTestContext,
        editor: &Entity<CodeEditor>,
    ) -> (Option<ActiveBracketGuide>, Vec<PaintedBracketGuide>) {
        editor.read_with(cx, |editor, _| {
            (
                editor.active_bracket_guide.clone(),
                editor.painted_guides.borrow().clone(),
            )
        })
    }

    #[test]
    fn scanner_chooses_the_innermost_element_containing_the_caret() {
        use super::*;
        let text = "<div>\n  <p>\n    inner\n  </p>\n</div>";
        let guide = active_element_guide(text, text.find("inner").unwrap()).expect("nested pair");
        assert_eq!(
            (guide.open_line, guide.close_line, guide.open_col),
            (1, 3, 2)
        );

        // Caret between elements: the enclosing body wins, not the sibling div.
        let text = "<html>\n  <body>\n    <div>x</div>\n\n  </body>\n</html>";
        let caret = text.find("\n\n").unwrap() + 1;
        let guide = active_element_guide(text, caret).expect("body pair");
        assert_eq!(
            (guide.open_line, guide.close_line, guide.open_col),
            (1, 4, 2)
        );

        // Caret at the document top level, before <html>, has no pair.
        let text = "<!doctype html>\n<html>\n  <body>\n  </body>\n</html>";
        assert!(
            active_element_guide(text, text.find("doctype").unwrap()).is_none(),
            "top-level caret must not get a guide"
        );
    }

    #[test]
    fn scanner_ignores_quoted_gt_void_tags_comments_and_mismatches() {
        use super::*;
        let text = "<div data-note=\"a > b\">\n  <span title='c > d'>\n    ok\n  </span>\n</div>";
        let guide = active_element_guide(text, text.find("ok").unwrap()).expect("span pair");
        assert_eq!(
            (guide.open_line, guide.close_line, guide.open_col),
            (1, 3, 2),
            "a > inside an attribute must not end the start tag"
        );

        // <img> is void, so the caret after it belongs to <body>.
        let text = "<body>\n  <img src=\"a.png\">\n  text\n</body>";
        let guide = active_element_guide(text, text.find("text").unwrap()).expect("body pair");
        assert_eq!((guide.open_line, guide.close_line), (0, 3));

        // Comments are opaque even when they contain tag-shaped text.
        let text = "<div>\n  <!-- <p> > -->\n  x\n</div>";
        let guide = active_element_guide(text, text.find('x').unwrap()).expect("div pair");
        assert_eq!((guide.open_line, guide.close_line), (0, 3));

        // Unclosed elements never pair, and a mismatched close must not panic
        // or spin; the enclosing same-name tag still wins.
        assert!(active_element_guide("<div>\n  <p>text\n", 11).is_none());
        let text = "<div>\n  <p>text</div>";
        let guide = active_element_guide(text, text.find("text").unwrap()).expect("div pair");
        assert_eq!((guide.open_line, guide.close_line), (0, 1));
    }

    #[gpui::test]
    fn caret_inside_nested_elements_paints_one_guide_at_the_inner_tag_column(
        cx: &mut TestAppContext,
    ) {
        let text = "<div>\n  <p>\n    inner\n  </p>\n</div>";
        let caret = text.find("inner").unwrap();
        let (editor, _, _, cx) = draw_markup_editor(cx, "index.html", text, caret);
        let (guide, paints) = guide_and_paints(cx, &editor);
        let guide = guide.expect("caret has an active pair");
        assert_eq!(
            (guide.open_line, guide.close_line, guide.open_col),
            (1, 3, 2)
        );
        assert_eq!(
            paints.len(),
            2,
            "the rule starts below the opening tag and reaches the closing tag: {paints:?}"
        );
        assert_eq!(paints[0].line, 2, "the opening tag's own row has no rule");
        assert!(paints.iter().all(|paint| paint.line <= 3));
        // The closing tag's segment stops at the row centre: painting the full
        // row made the rule look like it ran one line past `</div>`.
        let closing = paints
            .iter()
            .find(|paint| paint.line == 3)
            .expect("closing-line segment");
        assert!(
            (closing.height - 10.0).abs() < 0.01,
            "closing segment must end at the tag, got {}",
            closing.height
        );
        assert!(paints.iter().all(|paint| paint.column == 2));
        let x = paints[0].x;
        assert!(paints.iter().all(|paint| (paint.x - x).abs() < 0.01));
    }

    #[gpui::test]
    fn caret_between_elements_guides_the_enclosing_body(cx: &mut TestAppContext) {
        let text = "<html>\n  <body>\n    <div>x</div>\n\n  </body>\n</html>";
        let caret = text.find("\n\n").unwrap() + 1;
        let (editor, _, _, cx) = draw_markup_editor(cx, "index.html", text, caret);
        let (guide, paints) = guide_and_paints(cx, &editor);
        let guide = guide.expect("body pair");
        assert_eq!(
            (guide.open_line, guide.close_line, guide.open_col),
            (1, 4, 2)
        );
        assert_eq!(
            paints.len(),
            3,
            "body lines 2..=4: below the opening tag through the closing tag"
        );
        assert_eq!(paints[0].line, 2, "the opening tag's own row has no rule");
        assert!(paints.iter().all(|paint| paint.line <= 4));
    }

    #[gpui::test]
    fn a_blank_line_inside_a_container_keeps_the_guide_at_its_column(
        cx: &mut TestAppContext,
    ) {
        // Regression: a blank line has no glyph to measure, so the guide fell
        // back to the line's width (zero) and painted a stray stub at the left
        // edge while leaving a gap in the real guide.
        let text = "<html>\n  <body>\n    <div>x</div>\n\n  </body>\n</html>";
        let caret = text.find("\n\n").unwrap() + 1;
        let (editor, _documents, _key, cx) =
            draw_markup_editor(cx, "index.html", text, caret);
        let (guide, paints) = guide_and_paints(cx, &editor);
        let guide = guide.expect("body pair");
        assert_eq!(guide.open_col, 2);
        assert_eq!(
            paints.len(),
            3,
            "lines 2, the blank line 3 and the closing tag: {paints:?}"
        );
        let x = paints[0].x;
        assert!(
            x > 1.,
            "the guide must sit at its column, not the left edge: {x}"
        );
        for paint in &paints {
            assert!(
                (paint.x - x).abs() < 0.01,
                "line {} moved the guide off its column: {:?}",
                paint.line,
                paints
            );
        }
    }

    #[gpui::test]
    fn caret_outside_every_element_paints_no_guide(cx: &mut TestAppContext) {
        let text = "<!doctype html>\n<html>\n  <body>\n    <p>hi</p>\n  </body>\n</html>";
        let (editor, documents, key, cx) =
            draw_markup_editor(cx, "index.html", text, text.find("doctype").unwrap());
        let (guide, paints) = guide_and_paints(cx, &editor);
        assert!(guide.is_none());
        assert!(paints.is_empty(), "top-level caret painted {paints:?}");

        // Moving the caret into the paragraph adds the pair; moving it back to
        // the top-level doctype removes it again.
        documents.borrow_mut().edit(&key, |buffer| {
            buffer.select(text.find("hi").unwrap(), text.find("hi").unwrap())
        });
        draw_editor(cx, &editor);
        let (guide, paints) = guide_and_paints(cx, &editor);
        let guide = guide.expect("paragraph pair");
        assert_eq!((guide.open_line, guide.close_line), (3, 3));
        assert!(
            paints.is_empty(),
            "a pair that opens and closes on one line paints nothing"
        );

        documents.borrow_mut().edit(&key, |buffer| {
            buffer.select(
                text.find("doctype").unwrap(),
                text.find("doctype").unwrap(),
            )
        });
        draw_editor(cx, &editor);
        let (guide, paints) = guide_and_paints(cx, &editor);
        assert!(guide.is_none(), "moving out must clear the guide");
        assert!(paints.is_empty());
    }

    #[gpui::test]
    fn editor_paints_no_persistent_indentation_guides(cx: &mut TestAppContext) {
        // Deeply indented markup with the caret at the top level: the old
        // per-level indentation guides would paint many rules here.
        let text = "<!doctype html>\n<html>\n  <body>\n    <div>\n      <p>hi</p>\n    </div>\n  </body>\n</html>";
        let (editor, _, _, cx) =
            draw_markup_editor(cx, "index.html", text, text.find("doctype").unwrap());
        let (guide, paints) = guide_and_paints(cx, &editor);
        assert!(guide.is_none());
        assert!(
            paints.is_empty(),
            "persistent indentation guides must not be painted: {paints:?}"
        );
    }

    #[gpui::test]
    fn active_guide_scan_is_cached_between_frames(cx: &mut TestAppContext) {
        let text = "<div>\n  <p>inner</p>\n</div>";
        let (editor, documents, key, cx) =
            draw_markup_editor(cx, "index.html", text, text.find("inner").unwrap());
        draw_editor(cx, &editor);
        let settled = editor.read_with(cx, |editor, _| editor.active_guide_scan_count);
        draw_editor(cx, &editor);
        assert_eq!(
            editor.read_with(cx, |editor, _| editor.active_guide_scan_count),
            settled,
            "a frame that does not change revision or caret must not rescan"
        );

        documents
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(0, 0));
        draw_editor(cx, &editor);
        assert!(
            editor.read_with(cx, |editor, _| editor.active_guide_scan_count) > settled,
            "moving the caret must refresh the active guide"
        );
    }

    #[gpui::test]
    fn right_click_opens_the_editor_actions_menu(cx: &mut gpui::TestAppContext) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "actions.html".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents.borrow_mut().finish_load(
            1,
            &key.rel,
            Some("<div>\n<span>x</span>\n</div>\n".into()),
        );
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents.clone(), cx);
            window.focus(&editor.focus, cx);
            editor
        });
        cx.simulate_resize(size(px(675.), px(320.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(320.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        cx.simulate_mouse_down(
            point(px(100.), px(40.)),
            gpui::MouseButton::Right,
            gpui::Modifiers::default(),
        );
        draw(cx);
        assert!(cx.debug_bounds("editor-context-menu").is_some());
        assert!(cx.debug_bounds("editor-format-document").is_some());
        assert!(cx.debug_bounds("editor-context-paste").is_some());
    }

    #[gpui::test]
    fn editor_context_menu_actions_execute(cx: &mut gpui::TestAppContext) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "actions.html".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents.borrow_mut().finish_load(
            1,
            &key.rel,
            Some("<div>\n<span>x</span>\n</div>".into()),
        );
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents.clone(), cx);
            window.focus(&editor.focus, cx);
            editor
        });
        cx.simulate_resize(size(px(675.), px(320.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(320.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        let open_menu = |cx: &mut gpui::VisualTestContext, position: Point<Pixels>| {
            cx.simulate_mouse_down(
                position,
                gpui::MouseButton::Right,
                gpui::Modifiers::default(),
            );
            draw(cx);
            for selector in [
                "editor-format-document",
                "editor-format-selection",
                "editor-context-cut",
                "editor-context-copy",
                "editor-context-paste",
                "editor-context-select-all",
                "editor-context-goto",
                "editor-context-palette",
            ] {
                assert!(
                    cx.debug_bounds(selector).is_some(),
                    "missing context action {selector}"
                );
            }
        };
        let click = |cx: &mut gpui::VisualTestContext, selector: &'static str| {
            let bounds = cx.debug_bounds(selector).expect(selector);
            cx.simulate_click(bounds.center(), gpui::Modifiers::default());
            draw(cx);
        };

        let before = documents.borrow().get(&key).unwrap().buffer.text().to_owned();
        open_menu(cx, point(px(100.), px(40.)));
        click(cx, "editor-format-document");
        let formatted = documents.borrow().get(&key).unwrap().buffer.text().to_owned();
        assert_ne!(formatted, before, "Format Document did not change the buffer");
        assert!(cx.debug_bounds("editor-context-menu").is_none());

        open_menu(cx, point(px(100.), px(40.)));
        click(cx, "editor-context-select-all");
        let text = documents.borrow().get(&key).unwrap().buffer.text().to_owned();
        let selection = documents.borrow().get(&key).unwrap().buffer.selection();
        assert_eq!(selection, 0..text.len());

        open_menu(cx, point(px(100.), px(40.)));
        click(cx, "editor-context-copy");
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()).as_deref(),
            Some(text.as_str())
        );
        documents
            .borrow_mut()
            .edit(&key, |buffer| buffer.move_to(text.len(), false));
        draw(cx);
        let end = editor
            .read_with(cx, |editor, _| editor.position_at(text.len()))
            .expect("end of document position");
        open_menu(cx, end + point(px(2.), px(4.)));
        click(cx, "editor-context-paste");
        let pasted = documents.borrow().get(&key).unwrap().buffer.text().to_owned();
        assert_eq!(pasted, format!("{text}{text}"));

        open_menu(cx, point(px(100.), px(40.)));
        click(cx, "editor-context-select-all");
        open_menu(cx, point(px(100.), px(40.)));
        click(cx, "editor-context-cut");
        assert!(
            documents.borrow().get(&key).unwrap().buffer.text().is_empty(),
            "Cut did not remove the selection"
        );

        open_menu(cx, point(px(100.), px(40.)));
        click(cx, "editor-context-goto");
        editor.read_with(cx, |editor, _| assert!(editor.goto_open));

        open_menu(cx, point(px(100.), px(40.)));
        click(cx, "editor-context-palette");
        editor.read_with(cx, |editor, _| assert!(editor.palette_open));
    }

    #[gpui::test]
    fn three_digit_line_numbers_do_not_wrap(cx: &mut gpui::TestAppContext) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "long.html".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        let text = (1..=140)
            .map(|line| format!("<div class=\"row\">{line}</div>\n"))
            .collect::<String>();
        documents.borrow_mut().open(1, key.clone(), true);
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some(text.clone()));
        let caret = text.find(">100<").unwrap();
        documents
            .borrow_mut()
            .edit(&key, |buffer| buffer.move_to(caret, false));
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents.clone(), cx);
            window.focus(&editor.focus, cx);
            editor
        });
        cx.simulate_resize(size(px(675.), px(320.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(320.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        editor.update(cx, |editor, cx| {
            editor.list.scroll_to(ListOffset {
                item_ix: 94,
                offset_in_item: px(0.),
            });
            cx.notify();
        });
        cx.run_until_parked();
        draw(cx);
        let number = cx
            .debug_bounds("editor-current-line-number-99")
            .expect("three-digit current line number");
        assert!(
            f32::from(number.size.height) <= 24.,
            "line number wrapped to multiple rows: {number:?}"
        );
    }

    #[gpui::test]
    fn hover_popup_reports_inferred_declaration_type(cx: &mut gpui::TestAppContext) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "hover.js".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents.borrow_mut().finish_load(
            1,
            &key.rel,
            Some("const answer = 42;\nanswer;\n".into()),
        );
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        let line = cx.debug_bounds("editor-line-1").expect("usage line");
        cx.simulate_event(gpui::MouseMoveEvent {
            position: point(line.left() + px(2.), line.center().y),
            ..Default::default()
        });
        draw(cx);
        assert!(cx.debug_bounds("editor-hover").is_some());
        editor.read_with(cx, |editor, _| {
            let (hover, _) = editor.hover_popup.as_ref().expect("hover info");
            assert_eq!(hover.word, "answer");
            assert_eq!(hover.detail, "number · line 1");
        });

        cx.simulate_event(gpui::MouseMoveEvent {
            position: point(line.right() - px(2.), line.center().y),
            ..Default::default()
        });
        draw(cx);
        assert!(cx.debug_bounds("editor-hover").is_none());
        editor.read_with(cx, |editor, _| assert!(editor.hover_popup.is_none()));
    }

    #[gpui::test]
    fn signature_help_renders_active_parameter_inside_a_call(cx: &mut gpui::TestAppContext) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "signature.js".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        let source = "function greet(who, punctuation) {}\ngreet('hi', );\n";
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some(source.into()));
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        let caret = source.rfind(" )").unwrap() + 1;
        retained
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(caret, caret));
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        assert!(cx.debug_bounds("editor-signature-help").is_some());
        assert!(cx.debug_bounds("editor-signature-active").is_some());

        let after = source.rfind(';').unwrap() + 1;
        retained
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(after, after));
        draw(cx);
        assert!(cx.debug_bounds("editor-signature-help").is_none());
    }

    #[test]
    fn quick_suggestion_trigger_and_comment_detection_match_source_rules() {
        let prose = "alpha beta";
        for ch in ['a', 'Z', '0', '_', '$', '.'] {
            assert!(
                quick_suggestion_trigger("x.ts", ch, prose, prose.len()),
                "{ch}"
            );
        }
        for ch in [' ', '(', ')', '/', '-'] {
            assert!(
                !quick_suggestion_trigger("x.ts", ch, prose, prose.len()),
                "{ch}"
            );
        }
        assert!(quick_suggestion_trigger("x.css", '-', prose, prose.len()));
        assert!(!quick_suggestion_trigger("x.css", '>', prose, prose.len()));
        assert!(!quick_suggestion_trigger("x.ts", '-', prose, prose.len()));

        let tag = "<link ";
        for extension in ["x.html", "x.htm", "x.xml"] {
            for ch in ['-', '>', '=', '"', '\'', '<', ' '] {
                assert!(
                    quick_suggestion_trigger(extension, ch, tag, tag.len()),
                    "{extension} should trigger on {ch:?}"
                );
            }
        }
        for extension in ["x.ts", "x.css"] {
            for ch in ['=', '"', '\'', '<', ' ', '>'] {
                assert!(
                    !quick_suggestion_trigger(extension, ch, tag, tag.len()),
                    "{extension} must not trigger on {ch:?}"
                );
            }
        }
        assert!(!quick_suggestion_trigger("x.html", ' ', "alpha beta ", 11));
        assert!(!quick_suggestion_trigger("x.html", ' ', "<p>alpha ", 9));
        assert!(!quick_suggestion_trigger("x.html", ' ', "<!-- <link ", 11));
        assert!(!quick_suggestion_trigger("x.html", ' ', "</link ", 7));
        // Attribute/value triggers need an unclosed start tag: prose never
        // pops the list for `=`, quotes, `-` or a closing `>`.
        for ch in ['=', '"', '\'', '-', '>'] {
            assert!(
                !quick_suggestion_trigger("x.html", ch, "alpha beta", 10),
                "prose must not trigger on {ch:?}"
            );
        }
        assert!(quick_suggestion_trigger("x.html", '<', "alpha beta", 10));
        assert!(!quick_suggestion_trigger("x.html", '>', "<link >", 8));

        // Valid Emmet abbreviations that end in punctuation still schedule the
        // popup, but only in the same eligible contexts as the provider.
        assert!(quick_suggestion_trigger("x.html", '!', "!", 1));
        assert!(quick_suggestion_trigger("x.html", '}', "div{Hi}", 7));
        assert!(quick_suggestion_trigger("x.css", '%', ".x { w50%", 9));
        assert!(!quick_suggestion_trigger("x.html", '>', "ul>", 3));
        assert!(!quick_suggestion_trigger("x.css", '%', "w50%", 4));
        assert!(!quick_suggestion_trigger("x.html", '!', "<script>\n!", 10));
        assert!(!quick_suggestion_trigger("x.html", '!', "<!-- !", 6));

        assert!(quick_suggestion_in_comment("// value", 4));
        assert!(!quick_suggestion_in_comment("value // note", 3));
        assert!(!quick_suggestion_in_comment("\"value\"", 2));
    }

    #[test]
    fn html_typing_rules_cover_equals_quotes_and_values() {
        // `=` completes an attribute name with `=""`.
        assert_eq!(
            html_typing_action('=', "<div class", 10),
            HtmlTypingAction::AttributeEquals
        );
        assert_eq!(
            html_typing_action('=', "<input type", 11),
            HtmlTypingAction::AttributeEquals
        );
        // Not after a space, the element name, an existing value, or prose.
        for (text, caret) in [
            ("<div ", 5),
            ("<div", 4),
            ("<div class=", 11),
            ("<div class=\"flex", 16),
            ("alpha = beta", 8),
        ] {
            assert_eq!(
                html_typing_action('=', text, caret),
                HtmlTypingAction::Plain,
                "{text:?} at {caret}"
            );
        }
        // Quotes already follow: `=` stays plain instead of doubling them.
        assert_eq!(
            html_typing_action('=', "<div class\"\"", 10),
            HtmlTypingAction::Plain
        );

        // Quotes pair between attributes, not in prose, comments or values.
        assert_eq!(
            html_typing_action('"', "<div ", 5),
            HtmlTypingAction::Pair('"')
        );
        assert_eq!(
            html_typing_action('\'', "<div ", 5),
            HtmlTypingAction::Pair('\'')
        );
        assert_eq!(
            html_typing_action('"', "<p>hello ", 10),
            HtmlTypingAction::Plain
        );
        assert_eq!(
            html_typing_action('"', "<!-- ", 5),
            HtmlTypingAction::Plain
        );
        assert_eq!(
            html_typing_action('"', "<div class=\"flex", 17),
            HtmlTypingAction::Plain
        );
        // The same quote steps over the closing quote instead of doubling.
        assert_eq!(
            html_typing_action('"', "<div class=\"flex\"", 16),
            HtmlTypingAction::Skip
        );
        // Nothing pairs after an escape.
        assert_eq!(
            html_typing_action('"', "<div \\", 6),
            HtmlTypingAction::Plain
        );
    }

    #[gpui::test]
    fn typing_a_word_schedules_quick_suggestions(cx: &mut gpui::TestAppContext) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "quick.ts".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some("alpha beta\n".into()));
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        retained
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(11, 11));
        editor.update_in(cx, |editor, window, cx| {
            editor.replace_text_in_range(None, "a", window, cx);
        });
        cx.executor().advance_clock(Duration::from_millis(30));
        cx.run_until_parked();
        editor.read_with(cx, |editor, _| {
            assert!(editor.completion_open, "quick suggestions open after 25ms");
            assert!(
                editor.completion_items.iter().any(|item| item == "alpha"),
                "{:?}",
                editor.completion_items
            );
        });
    }

    #[gpui::test]
    fn typing_equals_after_an_html_attribute_opens_value_suggestions(
        cx: &mut gpui::TestAppContext,
    ) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "quick.html".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some("<link rel".into()));
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        retained
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(9, 9));
        editor.update_in(cx, |editor, window, cx| {
            editor.replace_text_in_range(None, "=", window, cx);
        });
        cx.executor().advance_clock(Duration::from_millis(30));
        cx.run_until_parked();
        editor.read_with(cx, |editor, _| {
            assert!(
                editor.completion_open,
                "value suggestions open after '=' in a tag"
            );
            assert!(
                editor
                    .completion_items
                    .iter()
                    .any(|item| item == "stylesheet"),
                "{:?}",
                editor.completion_items
            );
        });
    }

    fn html_typing_editor<'a>(
        cx: &'a mut gpui::TestAppContext,
        rel: &str,
        source: &str,
    ) -> (
        gpui::Entity<CodeEditor>,
        &'a mut VisualTestContext,
        Rc<RefCell<Documents>>,
        DocumentKey,
    ) {
        let key = DocumentKey::new("/fixture".into(), rel.into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some(source.into()));
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        retained
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(source.len(), source.len()));
        (editor, cx, retained, key)
    }

    fn draw_html_editor(editor: &gpui::Entity<CodeEditor>, cx: &mut VisualTestContext) {
        cx.draw(point(px(0.), px(0.)), size(px(675.), px(400.)), |_, _| {
            editor.clone().into_any_element()
        });
    }

    /// Type one real key event at a time and let the 25 ms suggestion debounce
    /// expire, so the popup has to stay open across keystrokes, not just appear
    /// once at the end.
    fn html_keystrokes(cx: &mut VisualTestContext, text: &str) {
        use std::time::Duration;
        for ch in text.chars() {
            cx.simulate_input(&ch.to_string());
            cx.executor().advance_clock(Duration::from_millis(30));
            cx.run_until_parked();
        }
    }

    fn html_text(documents: &Rc<RefCell<Documents>>, key: &DocumentKey) -> String {
        documents.borrow().get(key).unwrap().buffer.text().to_owned()
    }

    fn html_caret(documents: &Rc<RefCell<Documents>>, key: &DocumentKey) -> usize {
        documents.borrow().get(key).unwrap().buffer.caret()
    }

    fn html_labels(editor: &gpui::Entity<CodeEditor>, cx: &mut VisualTestContext) -> Vec<String> {
        editor.read_with(cx, |editor, _| {
            editor
                .completion_items
                .iter()
                .map(|item| item.label.clone())
                .collect()
        })
    }

    #[gpui::test]
    fn typing_html_attributes_keeps_suggestions_open_and_accepts_class(
        cx: &mut gpui::TestAppContext,
    ) {
        let (editor, cx, documents, key) = html_typing_editor(cx, "typing.html", "");
        draw_html_editor(&editor, cx);
        for ch in "<div ".chars() {
            html_keystrokes(cx, &ch.to_string());
            assert!(
                editor.read_with(cx, |editor, _| editor.completion_open),
                "suggestions stay open after {ch:?}"
            );
        }
        assert_eq!(
            html_labels(&editor, cx).first().map(String::as_str),
            Some("class")
        );
        html_keystrokes(cx, "cl");
        assert_eq!(html_text(&documents, &key), "<div cl");
        editor.read_with(cx, |editor, _| {
            assert!(editor.completion_open, "popup open after `<div cl`");
            assert_eq!(
                editor
                    .completion_items
                    .first()
                    .map(|item| item.label.as_str()),
                Some("class"),
                "{:?}",
                editor.completion_items
            );
        });
        // Accepting the attribute replaces the typed prefix and leaves the
        // caret between the inserted quotes, without duplicating `class`.
        cx.simulate_keystrokes("enter");
        assert_eq!(html_text(&documents, &key), "<div class=\"\"");
        assert_eq!(html_caret(&documents, &key), 12);
        cx.simulate_keystrokes("cmd-z");
        assert_eq!(html_text(&documents, &key), "<div cl", "one undo step");
    }

    #[gpui::test]
    fn typing_a_complete_html_attribute_keeps_the_popup_open(cx: &mut gpui::TestAppContext) {
        let (editor, cx, documents, key) = html_typing_editor(cx, "typing.html", "");
        draw_html_editor(&editor, cx);
        html_keystrokes(cx, "<div");
        assert!(
            editor.read_with(cx, |editor, _| editor.completion_open),
            "the fully typed element name still offers its snippet"
        );
        html_keystrokes(cx, " class");
        assert_eq!(html_text(&documents, &key), "<div class");
        editor.read_with(cx, |editor, _| {
            assert!(
                editor.completion_open,
                "the fully typed attribute name still offers class"
            );
            assert_eq!(
                editor
                    .completion_items
                    .first()
                    .map(|item| item.label.as_str()),
                Some("class"),
                "{:?}",
                editor.completion_items
            );
        });
        // `=` finishes the name with a quoted empty value and the caret inside.
        html_keystrokes(cx, "=");
        assert_eq!(html_text(&documents, &key), "<div class=\"\"");
        assert_eq!(html_caret(&documents, &key), 12);
        cx.simulate_keystrokes("cmd-z");
        assert_eq!(html_text(&documents, &key), "<div class", "one undo step");
    }

    #[gpui::test]
    fn typing_equals_after_an_attribute_name_inserts_quotes_and_values(
        cx: &mut gpui::TestAppContext,
    ) {
        let (editor, cx, documents, key) = html_typing_editor(cx, "typing.html", "<input type");
        draw_html_editor(&editor, cx);
        html_keystrokes(cx, "=");
        assert_eq!(html_text(&documents, &key), "<input type=\"\"");
        assert_eq!(html_caret(&documents, &key), 13);
        editor.read_with(cx, |editor, _| {
            assert!(editor.completion_open, "type values after the quote");
            let labels = editor
                .completion_items
                .iter()
                .map(|item| item.label.as_str())
                .collect::<Vec<_>>();
            assert!(labels.contains(&"email"), "{labels:?}");
        });
        // Typing a value filters the list (caret is inside `type=""`).
        html_keystrokes(cx, "em");
        editor.read_with(cx, |editor, _| {
            assert!(editor.completion_open);
            assert_eq!(
                editor
                    .completion_items
                    .first()
                    .map(|item| item.label.as_str()),
                Some("email")
            );
        });
        cx.simulate_keystrokes("cmd-z");
        assert_eq!(
            html_text(&documents, &key),
            "<input type=\"\"",
            "typing the value is its own undo group"
        );
        cx.simulate_keystrokes("cmd-z");
        assert_eq!(
            html_text(&documents, &key),
            "<input type",
            "the `=` pair is one undo step back to the pre-typing text"
        );
    }

    #[gpui::test]
    fn typing_a_quote_opens_value_suggestions_after_an_attribute(cx: &mut gpui::TestAppContext) {
        let (editor, cx, documents, key) =
            html_typing_editor(cx, "typing.html", "<a target=\"");
        draw_html_editor(&editor, cx);
        html_keystrokes(cx, "_b");
        assert!(editor.read_with(cx, |editor, _| editor.completion_open));
        assert_eq!(
            html_labels(&editor, cx).first().map(String::as_str),
            Some("_blank")
        );
        assert_eq!(html_text(&documents, &key), "<a target=\"_b");
    }

    #[gpui::test]
    fn html_quotes_pair_only_between_attributes(cx: &mut gpui::TestAppContext) {
        // A quote between attributes inserts its pair with the caret inside.
        let (_editor, cx, documents, key) = html_typing_editor(cx, "typing.html", "<div ");
        draw_html_editor(&_editor, cx);
        html_keystrokes(cx, "\"");
        assert_eq!(html_text(&documents, &key), "<div \"\"");
        assert_eq!(html_caret(&documents, &key), 6);
        cx.simulate_keystrokes("cmd-z");
        assert_eq!(html_text(&documents, &key), "<div ", "one undo step");

        // Prose gets one quote, not a pair.
        let (_editor, cx, documents, key) =
            html_typing_editor(cx, "typing.html", "<p>hello ");
        draw_html_editor(&_editor, cx);
        html_keystrokes(cx, "\"");
        assert_eq!(html_text(&documents, &key), "<p>hello \"");
        assert_eq!(html_caret(&documents, &key), 10);
        cx.simulate_keystrokes("cmd-z");
        assert_eq!(html_text(&documents, &key), "<p>hello ");

        // A comment gets one quote too.
        let (_editor, cx, documents, key) =
            html_typing_editor(cx, "typing.html", "<!-- ");
        draw_html_editor(&_editor, cx);
        html_keystrokes(cx, "\"");
        assert_eq!(html_text(&documents, &key), "<!-- \"");

        // An escape cancels auto-pairing inside a tag.
        let (_editor, cx, documents, key) = html_typing_editor(cx, "typing.html", "<div ");
        draw_html_editor(&_editor, cx);
        html_keystrokes(cx, "\\\"");
        assert_eq!(html_text(&documents, &key), "<div \\\"");
    }

    #[gpui::test]
    fn typing_a_quote_inside_a_value_closes_it_or_steps_over(cx: &mut gpui::TestAppContext) {
        // An open quoted value is not re-paired: the next quote just closes it.
        let (_editor, cx, documents, key) =
            html_typing_editor(cx, "typing.html", "<div class=\"flex");
        draw_html_editor(&_editor, cx);
        html_keystrokes(cx, "\"");
        assert_eq!(html_text(&documents, &key), "<div class=\"flex\"");
        assert_eq!(html_caret(&documents, &key), 17);
        cx.simulate_keystrokes("cmd-z");
        assert_eq!(html_text(&documents, &key), "<div class=\"flex");

        // The same quote steps over the existing closing quote instead of
        // doubling it.
        let (_editor, cx, documents, key) =
            html_typing_editor(cx, "typing.html", "<div class=\"flex\"");
        documents
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(16, 16));
        draw_html_editor(&_editor, cx);
        html_keystrokes(cx, "\"");
        assert_eq!(html_text(&documents, &key), "<div class=\"flex\"");
        assert_eq!(html_caret(&documents, &key), 17);
    }

    #[gpui::test]
    fn backspace_between_empty_html_attribute_quotes_removes_the_pair(
        cx: &mut gpui::TestAppContext,
    ) {
        let (_editor, cx, documents, key) = html_typing_editor(cx, "typing.html", "<div class");
        draw_html_editor(&_editor, cx);
        html_keystrokes(cx, "=");
        assert_eq!(html_text(&documents, &key), "<div class=\"\"");
        cx.simulate_keystrokes("backspace");
        assert_eq!(html_text(&documents, &key), "<div class=");
        cx.simulate_keystrokes("cmd-z");
        assert_eq!(html_text(&documents, &key), "<div class=\"\"");
        assert_eq!(html_caret(&documents, &key), 12);
    }

    #[gpui::test]
    fn typing_an_anchor_tag_offers_elements_not_document_words(cx: &mut gpui::TestAppContext) {
        let source = "absolute alpha\n";
        let (editor, cx, documents, key) = html_typing_editor(cx, "typing.html", source);
        draw_html_editor(&editor, cx);
        html_keystrokes(cx, "<a");

        editor.read_with(cx, |editor, _| {
            assert!(editor.completion_open);
            assert_eq!(
                editor
                    .completion_items
                    .first()
                    .map(|item| item.label.as_str()),
                Some("a"),
                "{:?}",
                editor.completion_items
            );
            assert!(
                !editor
                    .completion_items
                    .iter()
                    .any(|item| matches!(item.label.as_str(), "absolute" | "alpha")),
                "document words must not leak into a tag: {:?}",
                editor.completion_items
            );
        });
        cx.simulate_keystrokes("enter");
        assert!(html_text(&documents, &key).ends_with("<a></a>"));
        assert_eq!(html_caret(&documents, &key), source.len() + 3);
    }

    #[gpui::test]
    fn completion_popup_filters_document_words_and_accepts_with_enter(
        cx: &mut gpui::TestAppContext,
    ) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "completion.rs".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some("al beta alpha".into()));
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        retained
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(2, 2));
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        cx.simulate_keystrokes("ctrl-space");
        draw(cx);
        editor.read_with(cx, |editor, _| {
            assert!(editor.completion_open);
            assert_eq!(
                editor
                    .completion_items
                    .iter()
                    .map(|item| item.label.as_str())
                    .collect::<Vec<_>>(),
                vec!["alpha"]
            );
            assert_eq!(editor.completion_selected, 0);
        });
        let popup = cx
            .debug_bounds("editor-completion")
            .expect("completion popup");
        let row = cx.debug_bounds("editor-row-0").expect("edited line");
        assert!(
            popup.top() >= row.bottom() - px(1.)
                && popup.top() <= row.bottom() + px(LINE_HEIGHT * 2.),
            "completion popup anchors below the caret line: {popup:?} vs {row:?}"
        );
        assert!(cx.debug_bounds("editor-completion-0").is_some());

        cx.simulate_keystrokes("enter");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "alpha beta alpha"
        );
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.selection(),
            5..5
        );
        editor.read_with(cx, |editor, _| assert!(!editor.completion_open));
    }

    #[gpui::test]
    fn completion_popup_offers_css_semantic_properties(
        cx: &mut gpui::TestAppContext,
    ) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "styles.css".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        let source = ".x {\n  dis";
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some(source.into()));
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        retained
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(source.len(), source.len()));
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        cx.simulate_keystrokes("ctrl-space");
        draw(cx);
        editor.read_with(cx, |editor, _| {
            assert!(editor.completion_open);
            assert_eq!(editor.completion_items.first().map(|item| item.label.as_str()), Some("display"));
        });
    }

    #[gpui::test]
    fn completion_popup_offers_css_property_values(cx: &mut gpui::TestAppContext) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "value-complete.css".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        let source = ".x { display: f";
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some(source.into()));
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        retained
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(source.len(), source.len()));
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        cx.simulate_keystrokes("ctrl-space");
        draw(cx);
        editor.read_with(cx, |editor, _| {
            assert!(editor.completion_open);
            assert_eq!(
                editor.completion_items.first().map(|item| item.label.as_str()),
                Some("flex")
            );
        });
    }

    #[gpui::test]
    fn completion_popup_offers_css_value_functions(cx: &mut gpui::TestAppContext) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "function-complete.css".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        let source = ".x { color: rg";
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some(source.into()));
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        retained
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(source.len(), source.len()));
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        cx.simulate_keystrokes("ctrl-space");
        draw(cx);
        editor.read_with(cx, |editor, _| {
            assert!(editor.completion_open);
            assert_eq!(
                editor.completion_items.first().map(|item| item.label.as_str()),
                Some("rgb(")
            );
        });
    }

    #[gpui::test]
    fn completion_popup_offers_css_custom_properties(cx: &mut gpui::TestAppContext) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "custom-properties.css".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        let source = ":root { --brand-color: red; --space: 1rem; }\n.x { color: var(--br";
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some(source.into()));
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        retained
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(source.len(), source.len()));
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        cx.simulate_keystrokes("ctrl-space");
        draw(cx);
        editor.read_with(cx, |editor, _| {
            assert!(editor.completion_open);
            assert_eq!(
                editor.completion_items.first().map(|item| item.label.as_str()),
                Some("--brand-color")
            );
        });
        cx.simulate_keystrokes("enter");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            ":root { --brand-color: red; --space: 1rem; }\n.x { color: var(--brand-color"
        );
    }

    #[gpui::test]
    fn completion_popup_offers_css_media_features(cx: &mut gpui::TestAppContext) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "media-complete.css".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        let source = "@media (prefers-color-scheme: d";
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some(source.into()));
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        retained
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(source.len(), source.len()));
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        cx.simulate_keystrokes("ctrl-space");
        draw(cx);
        editor.read_with(cx, |editor, _| {
            assert!(editor.completion_open);
            assert_eq!(
                editor.completion_items.first().map(|item| item.label.as_str()),
                Some("dark")
            );
        });
    }

    #[gpui::test]
    fn completion_popup_offers_css_at_rules(cx: &mut gpui::TestAppContext) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "at-rule.css".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        let source = "@med";
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some(source.into()));
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        retained
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(source.len(), source.len()));
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        cx.simulate_keystrokes("ctrl-space");
        draw(cx);
        editor.read_with(cx, |editor, _| {
            assert!(editor.completion_open);
            assert_eq!(
                editor.completion_items.first().map(|item| item.label.as_str()),
                Some("media")
            );
        });
    }

    #[gpui::test]
    fn completion_popup_offers_html_closing_tags(cx: &mut gpui::TestAppContext) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "closing-tag.html".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        let source = "<div></di";
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some(source.into()));
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        retained
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(source.len(), source.len()));
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        cx.simulate_keystrokes("ctrl-space");
        draw(cx);
        editor.read_with(cx, |editor, _| {
            assert!(editor.completion_open);
            assert_eq!(
                editor.completion_items.first().map(|item| item.label.as_str()),
                Some("div>")
            );
        });
        cx.simulate_keystrokes("enter");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "<div></div>"
        );
    }

    #[gpui::test]
    fn completion_popup_offers_html_auto_close_after_start_tag(
        cx: &mut gpui::TestAppContext,
    ) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "auto-close.html".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        let source = "<div>";
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some(source.into()));
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        retained
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(source.len(), source.len()));
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        cx.simulate_keystrokes("ctrl-space");
        draw(cx);
        editor.read_with(cx, |editor, _| {
            assert!(editor.completion_open);
            assert_eq!(
                editor.completion_items.first().map(|item| item.label.as_str()),
                Some("</div>")
            );
        });
        cx.simulate_keystrokes("enter");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "<div></div>"
        );
    }

    #[gpui::test]
    fn completion_popup_offers_html_attribute_values(cx: &mut gpui::TestAppContext) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "value-complete.html".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        let source = "<link rel=\"sty";
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some(source.into()));
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        retained
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(source.len(), source.len()));
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        cx.simulate_keystrokes("ctrl-space");
        draw(cx);
        editor.read_with(cx, |editor, _| {
            assert!(editor.completion_open);
            assert_eq!(
                editor.completion_items.first().map(|item| item.label.as_str()),
                Some("stylesheet")
            );
        });
    }

    #[gpui::test]
    fn emmet_tab_expands_and_places_the_caret(cx: &mut gpui::TestAppContext) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "page.html".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some("div".into()));
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        retained
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(3, 3));
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        cx.simulate_keystrokes("tab");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "<div></div>"
        );
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.selection(),
            5..5
        );

        retained.borrow_mut().edit(&key, |buffer| {
            buffer.select_all();
            buffer.insert("ul>li*3");
        });
        editor.update(cx, |editor, cx| {
            editor.sync_lines();
            cx.notify();
        });
        draw(cx);
        cx.simulate_keystrokes("tab");
        draw(cx);
        let text = retained
            .borrow()
            .get(&key)
            .unwrap()
            .buffer
            .text()
            .to_owned();
        assert_eq!(text, "<ul>\n\t<li></li>\n\t<li></li>\n\t<li></li>\n</ul>");
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.selection(),
            text.rfind("<li>").unwrap() + 4..text.rfind("<li>").unwrap() + 4
        );
    }


    #[gpui::test]
    fn typing_emmet_doctype_opens_completion_and_accepting_expands_it(
        cx: &mut gpui::TestAppContext,
    ) {
        let (editor, cx, documents, key) = html_typing_editor(cx, "doctype.html", "");
        draw_html_editor(&editor, cx);
        html_keystrokes(cx, "!");
        assert_eq!(html_text(&documents, &key), "!", "typing must not auto-expand");
        editor.read_with(cx, |editor, _| {
            assert!(editor.completion_open, "typing ! opens the completion popup");
            assert_eq!(editor.completion_selected, 0);
            assert_eq!(
                editor.completion_items.first().map(|item| item.label.as_str()),
                Some("!")
            );
            assert!(editor.completion_items[0].emmet);
            assert_eq!(editor.completion_range, 0..1);
        });
        assert!(cx.debug_bounds("editor-completion-0").is_some());

        let expansion = crate::emmet::emmet_expansion_at("!", "html").unwrap();
        let insertion = crate::emmet::emmet_insertion(&expansion.snippet);
        cx.simulate_keystrokes("enter");
        draw_html_editor(&editor, cx);
        assert_eq!(html_text(&documents, &key), insertion.text);
        assert_eq!(html_caret(&documents, &key), insertion.caret);
        assert!(insertion.text.contains("<title>Document</title>"));
        assert!(!editor.read_with(cx, |editor, _| editor.completion_open));
    }

    #[gpui::test]
    fn emmet_doctype_is_available_from_manual_completion_and_accepts_with_tab(
        cx: &mut gpui::TestAppContext,
    ) {
        let expansion = crate::emmet::emmet_expansion_at("!", "html").unwrap();
        let insertion = crate::emmet::emmet_insertion(&expansion.snippet);
        let (text, caret, open) = accept_quick_completion(cx, "doctype-tab.html", "!", "tab");
        assert_eq!(text, insertion.text);
        assert_eq!(caret, insertion.caret);
        assert!(!open);
    }

    #[gpui::test]
    fn emmet_doctype_completion_accepts_with_a_mouse_click(cx: &mut gpui::TestAppContext) {
        let (editor, cx, documents, key) = html_typing_editor(cx, "doctype-click.html", "!");
        draw_html_editor(&editor, cx);
        cx.simulate_keystrokes("ctrl-space");
        draw_html_editor(&editor, cx);
        editor.read_with(cx, |editor, _| {
            assert!(editor.completion_open);
            assert_eq!(
                editor.completion_items.first().map(|item| item.label.as_str()),
                Some("!")
            );
            assert!(editor.completion_items[0].emmet);
        });
        let row = cx
            .debug_bounds("editor-completion-0")
            .expect("Emmet completion row");
        cx.simulate_click(row.center(), Modifiers::default());
        draw_html_editor(&editor, cx);
        let expansion = crate::emmet::emmet_expansion_at("!", "html").unwrap();
        let insertion = crate::emmet::emmet_insertion(&expansion.snippet);
        assert_eq!(html_text(&documents, &key), insertion.text);
        assert_eq!(html_caret(&documents, &key), insertion.caret);
    }

    #[gpui::test]
    fn typing_emmet_abbreviation_keeps_the_expanding_suggestion_selected(
        cx: &mut gpui::TestAppContext,
    ) {
        let (editor, cx, documents, key) = html_typing_editor(cx, "list.html", "");
        draw_html_editor(&editor, cx);
        html_keystrokes(cx, "ul>li*3");
        assert_eq!(html_text(&documents, &key), "ul>li*3");
        editor.read_with(cx, |editor, _| {
            assert!(editor.completion_open, "popup survives the abbreviation");
            assert_eq!(editor.completion_selected, 0);
            assert_eq!(
                editor.completion_items.first().map(|item| item.label.as_str()),
                Some("ul>li*3")
            );
            assert!(editor.completion_items[0].emmet);
            assert_eq!(editor.completion_range, 0..7);
        });
        cx.simulate_keystrokes("enter");
        draw_html_editor(&editor, cx);
        let expected = "<ul>\n\t<li></li>\n\t<li></li>\n\t<li></li>\n</ul>";
        assert_eq!(html_text(&documents, &key), expected);
        assert_eq!(
            html_caret(&documents, &key),
            expected.rfind("<li>").unwrap() + 4
        );
    }

    #[gpui::test]
    fn typing_css_emmet_shorthand_opens_completion_and_expands_it(
        cx: &mut gpui::TestAppContext,
    ) {
        let (editor, cx, documents, key) = html_typing_editor(cx, "shorthand.css", "");
        draw_html_editor(&editor, cx);
        html_keystrokes(cx, ".x { m10");
        assert_eq!(html_text(&documents, &key), ".x { m10}");
        editor.read_with(cx, |editor, _| {
            assert!(editor.completion_open);
            assert_eq!(editor.completion_selected, 0);
            assert_eq!(
                editor.completion_items.first().map(|item| item.label.as_str()),
                Some("m10")
            );
            assert!(editor.completion_items[0].emmet);
            assert_eq!(editor.completion_items[0].insert, "margin: 10px;");
            assert_eq!(editor.completion_range, 5..8);
        });
        cx.simulate_keystrokes("enter");
        draw_html_editor(&editor, cx);
        assert_eq!(html_text(&documents, &key), ".x { margin: 10px;}");
        assert_eq!(html_caret(&documents, &key), ".x { margin: 10px;".len());
    }

    #[gpui::test]
    fn emmet_suggestions_keep_tag_completion_and_stay_out_of_other_contexts(
        cx: &mut gpui::TestAppContext,
    ) {
        // Existing HTML tag completion still owns the start-tag context: no
        // Emmet duplicate and no doubled '<div'.
        let (editor, cx, documents, key) = html_typing_editor(cx, "snippet.html", "");
        draw_html_editor(&editor, cx);
        html_keystrokes(cx, "<di");
        editor.read_with(cx, |editor, _| {
            assert!(editor.completion_open);
            assert_eq!(
                editor.completion_items.first().map(|item| item.label.as_str()),
                Some("div")
            );
            assert!(editor.completion_items.iter().all(|item| !item.emmet));
        });
        cx.simulate_keystrokes("enter");
        draw_html_editor(&editor, cx);
        assert_eq!(html_text(&documents, &key), "<div></div>");
        assert_eq!(html_caret(&documents, &key), 5);

        // Typing after a completed tag suggests the new abbreviation only, not
        // the already-open tag as an Emmet chain.
        let (editor, cx, documents, key) = html_typing_editor(cx, "after-tag.html", "<div>");
        draw_html_editor(&editor, cx);
        html_keystrokes(cx, "p");
        editor.read_with(cx, |editor, _| {
            assert!(editor.completion_open);
            assert_eq!(
                editor.completion_items.first().map(|item| item.label.as_str()),
                Some("p")
            );
            assert!(editor.completion_items[0].emmet);
        });
        cx.simulate_keystrokes("enter");
        draw_html_editor(&editor, cx);
        assert_eq!(html_text(&documents, &key), "<div><p></p>");
        assert_eq!(html_caret(&documents, &key), 8);

        for (rel, source) in [
            ("script.html", "<script>\n"),
            ("comment.html", "<!-- "),
            ("plain.txt", ""),
        ] {
            let (editor, cx, documents, key) = html_typing_editor(cx, rel, source);
            draw_html_editor(&editor, cx);
            html_keystrokes(cx, "!");
            assert_eq!(html_text(&documents, &key), format!("{source}!"));
            assert!(
                !editor.read_with(cx, |editor, _| editor.completion_open),
                "no Emmet popup in {rel}"
            );
        }

        let (editor, cx, documents, key) =
            html_typing_editor(cx, "value.css", ".x { display: ");
        draw_html_editor(&editor, cx);
        html_keystrokes(cx, "m10");
        assert_eq!(html_text(&documents, &key), ".x { display: m10");
        editor.read_with(cx, |editor, _| {
            assert!(editor.completion_items.iter().all(|item| !item.emmet));
        });
    }

    #[gpui::test]
    fn split_editor_views_keep_independent_documents_and_refresh(cx: &mut gpui::TestAppContext) {
        use super::*;
        struct SplitProbe {
            left: gpui::Entity<CodeEditor>,
            right: gpui::Entity<CodeEditor>,
        }
        impl Render for SplitProbe {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
                    .flex()
                    .size_full()
                    .child(
                        div()
                            .id("split-left")
                            .debug_selector(|| "split-left".into())
                            .w(px(300.))
                            .h_full()
                            .child(self.left.clone()),
                    )
                    .child(
                        div()
                            .id("split-right")
                            .debug_selector(|| "split-right".into())
                            .w(px(300.))
                            .h_full()
                            .child(self.right.clone()),
                    )
            }
        }
        let left_key = DocumentKey::new("/fixture".into(), "split-left.txt".into());
        let right_key = DocumentKey::new("/fixture".into(), "split-right.txt".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, left_key.clone(), true);
        documents
            .borrow_mut()
            .finish_load(1, &left_key.rel, Some("one\ntwo\n".into()));
        documents.borrow_mut().open(2, right_key.clone(), true);
        documents
            .borrow_mut()
            .finish_load(2, &right_key.rel, Some("alpha\n".into()));
        let retained = documents.clone();
        let (probe, cx) = cx.add_window_view(|window, cx| {
            let left = cx.new(|cx| CodeEditor::new(left_key.clone(), documents.clone(), cx));
            let right = cx.new(|cx| CodeEditor::new(right_key.clone(), documents, cx));
            let left_focus = left.read(cx).focus.clone();
            window.focus(&left_focus, cx);
            SplitProbe { left, right }
        });
        cx.simulate_resize(size(px(660.), px(280.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(660.), px(280.)), |_, _| {
                probe.clone().into_any_element()
            })
        };
        draw(cx);
        assert!(cx.debug_bounds("split-left").is_some());
        assert!(cx.debug_bounds("split-right").is_some());
        let (left, right) =
            probe.read_with(cx, |probe, _| (probe.left.clone(), probe.right.clone()));
        left.update_in(cx, |editor, window, cx| {
            editor.replace_text_in_range(None, "x", window, cx)
        });
        draw(cx);
        assert_eq!(
            retained.borrow().get(&left_key).unwrap().buffer.text(),
            "xone\ntwo\n"
        );
        assert_eq!(
            retained.borrow().get(&right_key).unwrap().buffer.text(),
            "alpha\n"
        );
        right.update_in(cx, |editor, window, cx| {
            editor.replace_text_in_range(None, "y", window, cx)
        });
        draw(cx);
        assert_eq!(
            retained.borrow().get(&right_key).unwrap().buffer.text(),
            "yalpha\n"
        );
        assert_eq!(
            retained.borrow().get(&left_key).unwrap().buffer.text(),
            "xone\ntwo\n"
        );
        assert!(probe.read_with(cx, |probe, cx| {
            probe.left.read(cx).revision.is_some() && probe.right.read(cx).revision.is_some()
        }));
    }

    #[gpui::test]
    fn platform_typing_and_backspace_use_source_undo_groups(cx: &mut gpui::TestAppContext) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "undo.txt".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some(String::new()));
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        cx.simulate_resize(size(px(675.), px(500.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(500.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        for ch in "hello world".chars() {
            cx.update(|window, cx| {
                editor.update(cx, |editor, cx| {
                    editor.replace_text_in_range(None, &ch.to_string(), window, cx)
                })
            });
            draw(cx);
        }
        cx.simulate_keystrokes("cmd-z");
        draw(cx);
        assert_eq!(retained.borrow().get(&key).unwrap().buffer.text(), "hello");
        cx.simulate_keystrokes("cmd-z");
        draw(cx);
        assert_eq!(retained.borrow().get(&key).unwrap().buffer.text(), "");
        cx.simulate_keystrokes("cmd-shift-z");
        cx.simulate_keystrokes("cmd-shift-z");
        draw(cx);
        cx.simulate_keystrokes("backspace");
        cx.simulate_keystrokes("backspace");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "hello wor"
        );
        cx.simulate_keystrokes("cmd-z");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "hello world"
        );
        cx.simulate_keystrokes("enter");
        cx.update(|window, cx| {
            editor.update(cx, |editor, cx| {
                editor.replace_text_in_range(None, "tail", window, cx)
            })
        });
        draw(cx);
        cx.simulate_keystrokes("cmd-z");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "hello world"
        );
    }

    #[gpui::test]
    fn find_reveals_a_match_beyond_the_virtualized_viewport(cx: &mut gpui::TestAppContext) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "find-large.txt".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        let source = format!("{}LAST FIND 🌍", "ordinary source line\n".repeat(6000));
        documents.borrow_mut().open(1, key.clone(), true);
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some(source));
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key, documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        cx.simulate_resize(size(px(675.), px(500.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            for _ in 0..4 {
                cx.draw(point(px(0.), px(0.)), size(px(675.), px(500.)), |_, _| {
                    editor.clone().into_any_element()
                });
            }
        };
        draw(cx);
        cx.simulate_keystrokes("cmd-f");
        draw(cx);
        let query = editor.read_with(cx, |editor, _| editor.find_query.clone());
        cx.update(|window, cx| {
            query.update(cx, |input, cx| {
                input.replace_text_in_range(None, "LAST FIND 🌍", window, cx)
            })
        });
        draw(cx);
        cx.update(|window, cx| {
            assert!(
                query.focus_handle(cx).is_focused(window),
                "Find retains input focus while revealing document matches"
            );
            editor.read_with(cx, |editor, _| {
                let start = editor.read(|buffer| buffer.selection().start).unwrap();
                let position = editor
                    .position_at(start)
                    .expect("matching logical line must be painted");
                assert!(editor.bounds.unwrap().contains(&position), "{position:?}");
                assert!(
                    editor.painted.borrow().len() < 100,
                    "Find must not render the entire file"
                );
                assert_eq!(editor.find_matches.ranges.len(), 1);
            });
        });
    }
    #[gpui::test]
    fn find_inputs_navigate_replace_atomically_and_leave_find_edits_out_of_document(
        cx: &mut gpui::TestAppContext,
    ) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "find.txt".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        let original = "prefix needle 界🌍\nNeedle second\nneedle_tail\nlast needle";
        documents.borrow_mut().open(1, key.clone(), true);
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some(original.into()));
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        cx.simulate_resize(size(px(675.), px(500.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            for _ in 0..3 {
                cx.draw(point(px(0.), px(0.)), size(px(675.), px(500.)), |_, _| {
                    editor.clone().into_any_element()
                });
            }
        };
        draw(cx);
        cx.simulate_keystrokes("cmd-f");
        draw(cx);
        let query = editor.read_with(cx, |editor, _| editor.find_query.clone());
        cx.update(|window, cx| {
            query.update(cx, |input, cx| {
                input.replace_text_in_range(None, "needle", window, cx)
            })
        });
        draw(cx);
        assert_eq!(
            editor.read_with(cx, |editor, _| editor.find_matches.ranges.len()),
            4
        );
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.selection(),
            7..13
        );
        assert!(!retained.borrow().get(&key).unwrap().dirty());
        cx.simulate_keystrokes("enter");
        draw(cx);
        assert_eq!(
            editor
                .read_with(cx, |editor, _| editor
                    .read(|b| b.text()[b.selection()].to_owned()))
                .unwrap(),
            "Needle"
        );
        cx.simulate_keystrokes("shift-enter");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.selection(),
            7..13
        );
        let click_position = cx.debug_bounds("find-word").unwrap().center();
        cx.simulate_click(click_position, Modifiers::default());
        draw(cx);
        assert_eq!(
            editor.read_with(cx, |editor, _| editor.find_matches.ranges.len()),
            3
        );
        let click_position = cx.debug_bounds("find-case").unwrap().center();
        cx.simulate_click(click_position, Modifiers::default());
        draw(cx);
        assert_eq!(
            editor.read_with(cx, |editor, _| editor.find_matches.ranges.len()),
            2
        );
        let click_position = cx.debug_bounds("find-toggle-replace").unwrap().center();
        cx.simulate_click(click_position, Modifiers::default());
        draw(cx);
        // Moving the editor selection off a result must not make Replace inert.
        // Source selects the next result first, without modifying the document.
        retained
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(0, 0));
        let click_position = cx.debug_bounds("replace-one").unwrap().center();
        cx.simulate_click(click_position, Modifiers::default());
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.selection(),
            7..13
        );
        assert!(!retained.borrow().get(&key).unwrap().dirty());
        let replacement = editor.read_with(cx, |editor, _| editor.replacement.clone());
        cx.update(|window, cx| {
            replacement.update(cx, |input, cx| {
                input.replace_text_in_range(None, "changed 🌍", window, cx)
            })
        });
        draw(cx);
        cx.update(|window, cx| window.focus(&replacement.focus_handle(cx), cx));
        cx.simulate_keystrokes("enter");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "prefix changed 🌍 界🌍\nNeedle second\nneedle_tail\nlast needle"
        );
        cx.update(|_, cx| editor.update(cx, |editor, cx| editor.edit(TextBuffer::undo, cx)));
        draw(cx);
        assert_eq!(retained.borrow().get(&key).unwrap().buffer.text(), original);
        let click_position = cx.debug_bounds("replace-all").unwrap().center();
        cx.simulate_click(click_position, Modifiers::default());
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "prefix changed 🌍 界🌍\nNeedle second\nneedle_tail\nlast changed 🌍"
        );
        assert!(retained.borrow().get(&key).unwrap().dirty());
        cx.update(|window, cx| {
            editor.update(cx, |editor, cx| {
                editor.close_find(window, cx);
                editor.edit(TextBuffer::undo, cx);
            })
        });
        draw(cx);
        assert_eq!(retained.borrow().get(&key).unwrap().buffer.text(), original);
        assert!(!retained.borrow().get(&key).unwrap().dirty());
    }
    #[gpui::test]
    fn regex_find_replaces_capture_groups_with_undo(cx: &mut gpui::TestAppContext) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "regex.txt".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        let original = "a1 b2 a3";
        documents.borrow_mut().open(1, key.clone(), true);
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some(original.into()));
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        cx.simulate_resize(size(px(675.), px(500.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            for _ in 0..3 {
                cx.draw(point(px(0.), px(0.)), size(px(675.), px(500.)), |_, _| {
                    editor.clone().into_any_element()
                });
            }
        };
        draw(cx);
        cx.simulate_keystrokes("cmd-f");
        draw(cx);
        let regex = cx.debug_bounds("find-regex").unwrap().center();
        cx.simulate_click(regex, Modifiers::default());
        let query = editor.read_with(cx, |editor, _| editor.find_query.clone());
        cx.update(|window, cx| {
            query.update(cx, |input, cx| {
                input.replace_text_in_range(None, r"a(\d)", window, cx)
            })
        });
        draw(cx);
        assert_eq!(
            editor.read_with(cx, |editor, _| editor.find_matches.ranges.len()),
            2
        );
        let toggle = cx.debug_bounds("find-toggle-replace").unwrap().center();
        cx.simulate_click(toggle, Modifiers::default());
        let replacement = editor.read_with(cx, |editor, _| editor.replacement.clone());
        cx.update(|window, cx| {
            replacement.update(cx, |input, cx| {
                input.replace_text_in_range(None, "<$1>", window, cx)
            })
        });
        draw(cx);
        let all = cx.debug_bounds("replace-all").unwrap().center();
        cx.simulate_click(all, Modifiers::default());
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "<1> b2 <3>"
        );
        cx.update(|window, cx| {
            editor.update(cx, |editor, cx| {
                editor.close_find(window, cx);
                editor.edit(TextBuffer::undo, cx);
            })
        });
        draw(cx);
        assert_eq!(retained.borrow().get(&key).unwrap().buffer.text(), original);
    }

    #[::core::prelude::v1::test]
    fn expanded_tabs_preserve_unicode_source_offsets() {
        let (text, mapping) = expand_tabs("\t界\tx");
        assert_eq!(text.as_ref(), "  界 x");
        assert_eq!(
            mapping,
            vec![(0, 0), (1, 0), (2, 1), (5, 4), (6, 5), (7, 6)]
        );
    }

    #[gpui::test]
    fn document_end_reveals_last_line_without_rendering_the_whole_file(
        cx: &mut gpui::TestAppContext,
    ) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "large.txt".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        let mut lines = (1..=6000)
            .map(|i| format!("Line {i}: retained source text"))
            .collect::<Vec<_>>();
        lines[1] = "A long wrapped line with Unicode 界🌍. ".repeat(30);
        lines.push("PARITY END AT LINE 6001".into());
        let source = lines.join("\n");
        documents.borrow_mut().open(1, key.clone(), true);
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some(source.clone()));
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key, documents, cx);
            let focus = editor.focus.clone();
            window.focus(&focus, cx);
            editor
        });
        cx.simulate_resize(size(px(675.), px(700.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(700.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        cx.simulate_keystrokes("cmd-down");
        draw(cx);
        // A second frame permits a wrapped-row caret adjustment. It must not
        // walk through thousands of intervening rows to reach the endpoint.
        draw(cx);
        cx.update(|_, cx| {
            let editor = editor.read(cx);
            assert_eq!(editor.read(|b| b.caret()), Some(source.len()));
            let caret = editor
                .position_at(source.len())
                .expect("last line must be painted");
            let bounds = editor.bounds.unwrap();
            assert!(
                caret.y >= bounds.top() && caret.y + px(LINE_HEIGHT) <= bounds.bottom(),
                "caret={caret:?}, viewport={bounds:?}, scroll={:?}",
                editor.list.logical_scroll_top()
            );
            assert!(editor.list.logical_scroll_top().item_ix > 5900);
            assert!(
                editor.painted.borrow().len() < 200,
                "offscreen rows must remain virtualized"
            );
        });
    }


    fn accept_quick_completion(
        cx: &mut gpui::TestAppContext,
        rel: &str,
        source: &str,
        accept_key: &str,
    ) -> (String, usize, bool) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), rel.into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some(source.into()));
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        let caret = source.len();
        retained
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(caret, caret));
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        cx.simulate_keystrokes("ctrl-space");
        draw(cx);
        editor.read_with(cx, |editor, _| {
            assert!(editor.completion_open, "completion opened for {source:?}");
        });
        cx.simulate_keystrokes(accept_key);
        draw(cx);
        let text = retained.borrow().get(&key).unwrap().buffer.text().to_owned();
        let caret = retained
            .borrow()
            .get(&key)
            .unwrap()
            .buffer
            .selection()
            .start;
        let open = editor.read_with(cx, |editor, _| editor.completion_open);
        (text, caret, open)
    }

    #[gpui::test]
    fn html_tag_completions_insert_skeletons_with_a_usable_caret(
        cx: &mut gpui::TestAppContext,
    ) {
        let (text, caret, open) = accept_quick_completion(cx, "snippet.html", "<im", "enter");
        assert_eq!(text, "<img src=\"\" alt=\"\">");
        assert_eq!(caret, "<img src=\"".len(), "caret sits inside src quotes");
        assert!(!open, "accepting closes the popup");

        let (text, caret, _) = accept_quick_completion(cx, "snippet.html", "<di", "enter");
        assert_eq!(text, "<div></div>");
        assert_eq!(caret, "<div>".len(), "caret sits between the tags");

        let (text, caret, _) = accept_quick_completion(cx, "snippet.html", "<link re", "enter");
        assert_eq!(text, "<link rel=\"\"");
        assert_eq!(caret, "<link rel=\"".len(), "caret sits inside rel quotes");

        let (text, caret, _) = accept_quick_completion(cx, "snippet.html", "<inp", "enter");
        assert_eq!(text, "<input type=\"\" name=\"\">");
        assert_eq!(caret, "<input type=\"".len(), "caret sits inside type quotes");

        let (text, caret, open) = accept_quick_completion(cx, "snippet.html", "<im", "tab");
        assert_eq!(text, "<img src=\"\" alt=\"\">");
        assert_eq!(caret, "<img src=\"".len());
        assert!(!open, "Tab accepts and closes the popup");
    }

    fn fixture_workspace_paths() -> Vec<crate::completion::WorkspacePath> {
        vec![
            crate::completion::WorkspacePath::new("css", true),
            crate::completion::WorkspacePath::new("css/styles.css", false),
            crate::completion::WorkspacePath::new("images", true),
            crate::completion::WorkspacePath::new("images/hero.png", false),
            crate::completion::WorkspacePath::new("index.html", false),
            crate::completion::WorkspacePath::new("pages", true),
            crate::completion::WorkspacePath::new("pages/about.html", false),
        ]
    }

    #[gpui::test]
    fn path_completion_keeps_quotes_and_places_the_caret_after_the_path(
        cx: &mut gpui::TestAppContext,
    ) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "index.html".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        let source = "<img src=\"images/hero\"";
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some(source.into()));
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        editor.update(cx, |editor, cx| {
            editor.set_workspace_paths(fixture_workspace_paths(), cx)
        });
        let caret = source.len() - 1;
        retained
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(caret, caret));
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        cx.simulate_keystrokes("ctrl-space");
        draw(cx);
        editor.read_with(cx, |editor, _| {
            assert!(editor.completion_open);
            assert!(
                editor
                    .completion_items
                    .iter()
                    .any(|item| item.label == "images/hero.png"),
                "{:?}",
                editor.completion_items
            );
        });
        cx.simulate_keystrokes("enter");
        draw(cx);
        let document = retained.borrow();
        let buffer = &document.get(&key).unwrap().buffer;
        assert_eq!(buffer.text(), "<img src=\"images/hero.png\"");
        assert_eq!(buffer.selection().start, "<img src=\"images/hero.png".len());
    }

    #[gpui::test]
    fn path_completion_offers_relative_paths_from_a_nested_document(
        cx: &mut gpui::TestAppContext,
    ) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "pages/about.html".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        let source = "<img src=\"../images/h\"";
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some(source.into()));
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        editor.update(cx, |editor, cx| {
            editor.set_workspace_paths(fixture_workspace_paths(), cx)
        });
        let caret = source.len() - 1;
        retained
            .borrow_mut()
            .edit(&key, |buffer| buffer.select(caret, caret));
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        cx.simulate_keystrokes("ctrl-space");
        draw(cx);
        editor.read_with(cx, |editor, _| {
            assert!(
                editor
                    .completion_items
                    .iter()
                    .any(|item| item.label == "../images/hero.png"),
                "{:?}",
                editor.completion_items
            );
        });
        cx.simulate_keystrokes("enter");
        draw(cx);
        let document = retained.borrow();
        let buffer = &document.get(&key).unwrap().buffer;
        assert_eq!(buffer.text(), "<img src=\"../images/hero.png\"");
        assert_eq!(
            buffer.selection().start,
            "<img src=\"../images/hero.png".len()
        );
    }

    #[gpui::test]
    fn flat_script_completion_lands_at_the_end_without_a_snippet(
        cx: &mut gpui::TestAppContext,
    ) {
        let (text, caret, open) = accept_quick_completion(cx, "flat.ts", "con", "enter");
        assert_eq!(text, "const");
        assert_eq!(caret, text.len());
        assert!(!open);
    }

    #[gpui::test]
    fn completing_a_snippet_is_one_undo_step(
        cx: &mut gpui::TestAppContext,
    ) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "undo.html".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some("<im".into()));
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        retained.borrow_mut().edit(&key, |buffer| buffer.select(3, 3));
        cx.simulate_resize(size(px(675.), px(300.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(300.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        cx.simulate_keystrokes("ctrl-space");
        draw(cx);
        cx.simulate_keystrokes("enter");
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "<img src=\"\" alt=\"\">"
        );
        editor.update(cx, |editor, cx| editor.edit(TextBuffer::undo, cx));
        draw(cx);
        assert_eq!(
            retained.borrow().get(&key).unwrap().buffer.text(),
            "<im",
            "acceptance is a single undo step"
        );
    }


    fn click_below_wrapped_meta_fixture(cx: &mut gpui::TestAppContext) -> (usize, usize) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "click.html".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        let source = "<!DOCTYPE html>\n<title>Document</title>\n<meta name=\"viewport\" content=\"width=device-width, initial-scale=1.0\">\n</title>\n<p>text</p>";
        let lines = source.split('\n').collect::<Vec<_>>();
        let start = lines[..3].iter().map(|line| line.len() + 1).sum::<usize>();
        let end = start + lines[3].len();
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some(source.into()));
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key, documents, cx);
            let focus = editor.focus.clone();
            window.focus(&focus, cx);
            editor
        });
        cx.simulate_resize(size(px(600.), px(600.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(600.), px(600.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        let meta = cx.debug_bounds("editor-row-2").expect("meta row");
        let short = cx.debug_bounds("editor-row-3").expect("title close row");
        assert!(
            meta.size.height > px(LINE_HEIGHT * 1.5),
            "meta line must wrap at width 420: {meta:?}"
        );
        assert!(
            short.size.height <= px(LINE_HEIGHT + 1.),
            "closing title row must be short: {short:?}"
        );
        let click = point(short.right() - px(8.), short.center().y);
        cx.simulate_mouse_down(click, MouseButton::Left, Modifiers::default());
        cx.simulate_mouse_up(click, MouseButton::Left, Modifiers::default());
        draw(cx);
        let caret = editor.read_with(cx, |editor, _| editor.read(|b| b.caret())).unwrap();
        (caret, end)
    }

    #[gpui::test]
    fn real_mouse_click_below_a_wrapped_meta_line_lands_on_the_short_row(
        cx: &mut gpui::TestAppContext,
    ) {
        let (caret, end) = click_below_wrapped_meta_fixture(cx);
        assert_eq!(caret, end, "window-origin editor: far-right click");
    }

    #[gpui::test]
    fn far_right_click_lands_at_the_end_of_the_clicked_short_line(
        cx: &mut gpui::TestAppContext,
    ) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "click.html".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        let source = "<!DOCTYPE html>\n<title>Document</title>\n\n<link rel=\"stylesheet\">\n<p>text</p>";
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some(source.into()));
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key, documents, cx);
            let focus = editor.focus.clone();
            window.focus(&focus, cx);
            editor
        });
        cx.simulate_resize(size(px(675.), px(400.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(400.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        for (logical, selector, end) in [
            (0usize, "editor-row-0", 15usize),
            (1, "editor-row-1", 39),
            (2, "editor-row-2", 40),
            (3, "editor-row-3", 64),
            (4, "editor-row-4", 76),
        ] {
            let row = cx
                .debug_bounds(selector)
                .unwrap_or_else(|| panic!("row {logical} not painted"));
            let click = point(row.right() - px(2.), row.center().y);
            cx.simulate_click(click, Modifiers::default());
            draw(cx);
            editor.read_with(cx, |editor, _| {
                assert_eq!(
                    editor.read(|b| b.caret()),
                    Some(end),
                    "far-right click on row {logical} must land at its end"
                );
            });
        }
    }

    #[gpui::test]
    fn click_in_a_wrapped_rows_second_visual_row_stays_on_that_line(
        cx: &mut gpui::TestAppContext,
    ) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "wrapped.html".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        let long = format!("<span>{}</span>", "alpha ".repeat(80));
        let source = format!("<!DOCTYPE html>\n<title>Document</title>\n{long}\n<p>text</p>");
        let long_start = source.find("<span>").unwrap();
        let long_end = source.find("</span>").unwrap() + "</span>".len();
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some(source));
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key, documents, cx);
            let focus = editor.focus.clone();
            window.focus(&focus, cx);
            editor
        });
        cx.simulate_resize(size(px(675.), px(400.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(400.)), |_, _| {
                editor.clone().into_any_element()
            });
        };
        draw(cx);
        let row = cx
            .debug_bounds("editor-row-2")
            .expect("wrapped row is painted");
        assert!(
            row.size.height > px(LINE_HEIGHT * 1.5),
            "fixture line must wrap: {row:?}"
        );
        let click = point(
            row.left() + px(300.),
            row.top() + px(LINE_HEIGHT * 1.5),
        );
        cx.simulate_click(click, Modifiers::default());
        draw(cx);
        editor.read_with(cx, |editor, _| {
            let caret = editor.read(|b| b.caret()).unwrap();
            assert!(
                caret > long_start && caret < long_end,
                "wrapped-row click stayed on its line: caret={caret}, range={long_start}..{long_end}"
            );
        });
        // The wrapped row's band overlaps the row below it under the list's
        // uniform item height; a far-right click on that short row must still
        // resolve to the short row, not the taller row above it.
        let short_end = long_end + 1 + "<p>text</p>".len();
        let row = cx.debug_bounds("editor-row-3").expect("short row below wraps");
        let click = point(row.right() - px(2.), row.center().y);
        cx.simulate_click(click, Modifiers::default());
        draw(cx);
        editor.read_with(cx, |editor, _| {
            assert_eq!(
                editor.read(|b| b.caret()),
                Some(short_end),
                "far-right click below a wrapped row must land on the short row"
            );
        });
    }
    fn click_test_editor<'a>(
        cx: &'a mut TestAppContext,
        rel: &str,
        source: &str,
        window_size: Size<Pixels>,
    ) -> (Entity<CodeEditor>, &'a mut VisualTestContext) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), rel.into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some(source.into()));
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key, documents, cx);
            let focus = editor.focus.clone();
            window.focus(&focus, cx);
            editor
        });
        cx.simulate_resize(window_size);
        (editor, cx)
    }

    fn draw_click_test_editor(
        editor: &Entity<CodeEditor>,
        cx: &mut VisualTestContext,
        window_size: Size<Pixels>,
    ) {
        cx.draw(point(px(0.), px(0.)), window_size, |_, _| {
            editor.clone().into_any_element()
        });
    }

    #[gpui::test]
    fn click_line_resolves_the_column_and_clamps_past_the_last_glyph(
        cx: &mut gpui::TestAppContext,
    ) {
        use super::*;
        let window_size = size(px(675.), px(400.));
        let source = "<!DOCTYPE html>\n<title>Document</title>\n<p>text</p>";
        let (editor, cx) =
            click_test_editor(cx, "columns.html", source, window_size);
        draw_click_test_editor(&editor, cx, window_size);
        editor.read_with(cx, |editor, _| {
            let painted = editor.painted.borrow();
            let line = painted.get(&1).expect("title line is painted");
            assert_eq!(line.start, 16);
            assert_eq!(line.end, 39);
            assert_eq!(
                editor.click_line(1, px(0.)),
                line.start,
                "x=0 is the first column"
            );
            let mid_display = line.layout.len() / 2;
            let mid_x = line.layout.unwrapped_layout.x_for_index(mid_display);
            let mid = editor.click_line(1, mid_x);
            assert_eq!(
                mid,
                line.start + mid_display,
                "the middle glyph resolves to the middle column"
            );
            assert!(mid > line.start && mid < line.end);
            assert_eq!(
                editor.click_line(1, line.layout.width() + px(80.)),
                line.end,
                "x past the last glyph clamps to line.end"
            );
        });
    }

    #[gpui::test]
    fn far_right_click_after_a_wrapped_row_stays_on_the_short_row_at_an_offset_origin(
        cx: &mut gpui::TestAppContext,
    ) {
        use super::*;
        let window_size = size(px(600.), px(600.));
        let source = "<!DOCTYPE html>\n<title>Document</title>\n<meta name=\"viewport\" content=\"width=device-width, initial-scale=1.0\">\n</title>\n<p>text</p>";
        let end = source.rfind("</title>").unwrap() + "</title>".len();
        let (editor, cx) =
            click_test_editor(cx, "offset.html", source, window_size);
        draw_click_test_editor(&editor, cx, window_size);
        let short = cx
            .debug_bounds("editor-row-3")
            .expect("short row under the wrapped meta line");
        // The harness cannot move the editor (VisualTestContext ignores the
        // draw origin), so shift the recorded bounds and every painted origin
        // together to emulate a pane offset. Layout/hitboxes stay put, which
        // is exactly the mismatch the old global-y mapping could not survive.
        editor.update(cx, |editor, _| {
            editor.set_test_origin(point(px(31.), px(LINE_HEIGHT * 2.)));
        });
        draw_click_test_editor(&editor, cx, window_size);
        let click = point(short.right() - px(2.), short.center().y);
        let global = editor.read_with(cx, |editor, _| editor.index_at(click));
        editor.read_with(cx, |editor, _| {
            let painted = editor.painted.borrow();
            assert_eq!(painted.get(&3).map(|line| line.end), Some(end));
        });
        assert_ne!(
            global, end,
            "the offset must reproduce the old global-y mismatch for this regression test to mean anything"
        );
        assert_eq!(
            editor.read_with(cx, |editor, _| editor.click_line_at(3, click)),
            end,
            "the row-indexed path resolves the line from the row, not from the global y"
        );
        cx.simulate_click(click, Modifiers::default());
        draw_click_test_editor(&editor, cx, window_size);
        editor.read_with(cx, |editor, _| {
            assert_eq!(
                editor.read(|b| b.caret()),
                Some(end),
                "row identity, not the global y, chooses the clicked line"
            );
        });
    }

    #[gpui::test]
    fn click_right_of_the_last_line_lands_at_its_end(cx: &mut gpui::TestAppContext) {
        use super::*;
        let window_size = size(px(675.), px(400.));
        let source = "<!DOCTYPE html>\n<title>Document</title>\n<p>text</p>";
        let (editor, cx) =
            click_test_editor(cx, "last-line.html", source, window_size);
        draw_click_test_editor(&editor, cx, window_size);
        let last = cx.debug_bounds("editor-row-2").expect("last row");
        // Put the caret somewhere else so document start cannot pass by
        // accident.
        let title = cx.debug_bounds("editor-row-1").expect("title row");
        cx.simulate_click(
            point(title.left() + px(40.), title.center().y),
            Modifiers::default(),
        );
        let last_right = point(last.right() - px(2.), last.center().y);
        cx.simulate_click(last_right, Modifiers::default());
        draw_click_test_editor(&editor, cx, window_size);
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.read(|b| b.caret()), Some(source.len()));
        });
        // The empty padding below the last row must still resolve to the last
        // line's end rather than the document start.
        let below = point(last.right() - px(2.), last.bottom() + px(8.));
        cx.simulate_click(below, Modifiers::default());
        draw_click_test_editor(&editor, cx, window_size);
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.read(|b| b.caret()), Some(source.len()));
        });
    }

    /// A repaint on the same revision, width and font reuses every cached row
    /// layout instead of reshaping the line on every frame.
    #[gpui::test]
    fn cached_row_layouts_are_reused_across_repaints(cx: &mut TestAppContext) {
        use super::*;
        let window_size = size(px(600.), px(400.));
        let long = format!("    <span>{}</span>", "alpha ".repeat(60));
        let source = format!("<html>\n  <body>\n{long}\n  </body>\n</html>");
        let (editor, cx) = click_test_editor(cx, "cache.html", &source, window_size);
        draw_click_test_editor(&editor, cx, window_size);
        let shaped = editor.read_with(cx, |editor, _| editor.row_shapes.get());
        assert!(shaped > 0, "the first frame shapes every visible row");
        // A caret move repaints the editor without touching the text.
        let row = cx.debug_bounds("editor-row-2").expect("wrapped row bounds");
        let click = point(row.left() + px(40.), row.center().y);
        cx.simulate_click(click, Modifiers::default());
        draw_click_test_editor(&editor, cx, window_size);
        assert_eq!(
            editor.read_with(cx, |editor, _| editor.row_shapes.get()),
            shaped,
            "a repaint on unchanged text, width and font must reuse every row"
        );
        // A narrower pane changes the wrap width, so the rows must reshape.
        draw_click_test_editor(&editor, cx, size(px(520.), px(400.)));
        assert!(
            editor.read_with(cx, |editor, _| editor.row_shapes.get()) > shaped,
            "a new wrap width must reshape the visible rows"
        );
    }

    /// A frame painted before a document loads must not leave an empty row
    /// cached over the loaded text. Both states report revision zero, so only
    /// a content-addressed row key catches this.
    #[gpui::test]
    fn a_placeholder_frame_does_not_cache_an_empty_row_over_loaded_text(
        cx: &mut TestAppContext,
    ) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "late.html".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        let retained = documents.clone();
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            let focus = editor.focus.clone();
            window.focus(&focus, cx);
            editor
        });
        let window_size = size(px(600.), px(400.));
        cx.simulate_resize(window_size);
        // First frame: the document has not arrived, so the line is empty.
        draw_click_test_editor(&editor, cx, window_size);
        retained
            .borrow_mut()
            .finish_load(1, &key.rel, Some("<html>\n  <body>text</body>\n</html>".into()));
        draw_click_test_editor(&editor, cx, window_size);
        editor.read_with(cx, |editor, _| {
            let painted = editor.painted.borrow();
            let line = painted.get(&0).expect("the first line is painted");
            assert_eq!(line.end, "<html>".len());
            assert_eq!(line.rows[0].start, 0);
            assert_eq!(line.rows[0].end, "<html>".len());
            assert!(
                line.rows[0].layout.unwrapped_layout.width > px(0.),
                "the loaded text must shape, not reuse the empty placeholder row"
            );
        });
    }

    /// A wrapped logical line's first row keeps the text origin; every
    /// continuation row starts at the line's own leading indentation, so it
    /// never restarts at column zero of the pane.
    #[gpui::test]
    fn wrapped_rows_continue_at_the_lines_leading_indentation(cx: &mut TestAppContext) {
        use super::*;
        let window_size = size(px(600.), px(400.));
        let long = format!(
            "    <meta name=\"viewport\" content=\"{}\">",
            "width=device-width, initial-scale=1.0 ".repeat(6)
        );
        let source = format!("<html>\n  <body>\n{long}\n  </body>\n</html>");
        let (editor, cx) = click_test_editor(cx, "indent.html", &source, window_size);
        draw_click_test_editor(&editor, cx, window_size);
        let (line_origin, indent, row_origins) = editor.read_with(cx, |editor, _| {
            let painted = editor.painted.borrow();
            let line = painted.get(&2).expect("the meta line is painted");
            assert!(line.rows.len() > 1, "the fixture must wrap");
            let indent = line.rows[0].layout.unwrapped_layout.x_for_index(4);
            assert!(indent > px(0.), "four spaces must have width");
            assert_eq!(
                line.rows[0].origin.x, line.origin.x,
                "the first row keeps the line's text origin"
            );
            for (index, row) in line.rows.iter().enumerate().skip(1) {
                assert_eq!(
                    row.origin.x,
                    line.origin.x + indent,
                    "row {index} must start at the line's four-space indent"
                );
                assert_eq!(
                    row.origin.y,
                    line.origin.y + px(LINE_HEIGHT) * index as f32,
                    "row {index} sits on its own visual line"
                );
            }
            (
                line.origin.x,
                indent,
                line.rows
                    .iter()
                    .map(|row| (row.start, row.origin.x, row.origin.y))
                    .collect::<Vec<_>>(),
            )
        });
        // The paint pass itself must use those origins, not the line's.
        let painted_rows = editor.read_with(cx, |editor, _| {
            editor
                .painted_rows
                .borrow()
                .iter()
                .filter(|row| row.line == 2)
                .map(|row| (row.start, row.x, row.y))
                .collect::<Vec<_>>()
        });
        assert_eq!(
            painted_rows.len(),
            row_origins.len(),
            "every visual row painted its own text"
        );
        assert_eq!(
            painted_rows[0].1,
            f32::from(line_origin),
            "row 1 painted at the text origin"
        );
        for (index, (start, x, y)) in painted_rows.iter().enumerate() {
            assert_eq!(
                (*x, *y),
                (f32::from(row_origins[index].1), f32::from(row_origins[index].2)),
                "row {index} painted where the row model placed it"
            );
            assert_eq!(
                *start, row_origins[index].0,
                "row {index} painted its own byte range"
            );
            if index == 0 {
                continue;
            }
            assert!(
                (x - f32::from(line_origin) - f32::from(indent)).abs() < 0.5,
                "continuation row {index} must paint at the four-space indent, got {x}"
            );
            assert!(
                *start > painted_rows[index - 1].0,
                "row {index} continues after the previous row"
            );
        }
    }

    /// Continuation rows stay at or right of both their own indentation origin
    /// and an enclosing container's active guide column.
    #[gpui::test]
    fn continuation_rows_never_cross_an_enclosing_guide(cx: &mut TestAppContext) {
        let long = format!("    <meta content=\"{}\">", "viewport ".repeat(24));
        let source = format!("<html>\n  <body>\n{long}\n    text\n  </body>\n</html>");
        let caret = source.find("text").unwrap();
        let (editor, _, _, cx) = draw_markup_editor(cx, "index.html", &source, caret);
        let (guide, paints) = guide_and_paints(cx, &editor);
        let guide = guide.expect("the body pair is active");
        assert_eq!((guide.open_line, guide.open_col), (1, 2));
        let first = paints.first().expect("a rule below the opening tag");
        let guide_offset = first.x;
        editor.read_with(cx, |editor, _| {
            let painted = editor.painted.borrow();
            let line = painted.get(&2).expect("the meta line is painted");
            assert!(line.rows.len() > 1, "the fixture must wrap");
            let indent = line.rows[0].layout.unwrapped_layout.x_for_index(4);
            let indent_origin = line.origin.x + indent;
            assert!(
                f32::from(indent) > guide_offset,
                "the child's indent must sit right of the container guide"
            );
            for row in line.rows.iter().skip(1) {
                assert!(
                    row.origin.x >= indent_origin,
                    "continuation row origin must not start left of the line's indent origin"
                );
                assert!(
                    f32::from(row.origin.x - line.origin.x) >= guide_offset,
                    "continuation text must not paint left of the enclosing guide column"
                );
            }
        });
    }

    /// An indented wrapped line narrows its wrapping column by its own hanging
    /// indent, so no painted row runs past the text area's right edge and the
    /// unindented line keeps the full column.
    #[gpui::test]
    fn indented_wrap_rows_stay_inside_the_text_area(cx: &mut TestAppContext) {
        use super::*;
        let window_size = size(px(420.), px(700.));
        let body = "alpha ".repeat(60);
        let source = format!("<html>\n        {body}\n{body}\n</html>");
        let (editor, cx) = click_test_editor(cx, "narrow-indent.html", &source, window_size);
        draw_click_test_editor(&editor, cx, window_size);
        let text_right = cx
            .debug_bounds("editor-line-1")
            .expect("the code column is painted")
            .right();
        let (indented, plain) = editor.read_with(cx, |editor, _| {
            let painted = editor.painted.borrow();
            let indented = painted.get(&1).expect("the indented line is painted");
            let plain = painted.get(&2).expect("the unindented line is painted");
            assert!(indented.rows.len() > 1, "the indented line must wrap");
            assert!(plain.rows.len() > 1, "the unindented line must wrap");
            let indent = indented.rows[0].layout.unwrapped_layout.x_for_index(8);
            assert!(indent > px(0.), "eight spaces must have width");
            assert_eq!(
                indented.rows[0].origin.x, indented.origin.x,
                "row 1 keeps the text origin"
            );
            for row in indented.rows.iter().skip(1) {
                assert_eq!(
                    row.origin.x,
                    indented.origin.x + indent,
                    "continuation rows still start at the indent column"
                );
            }
            // The pane's wrap column and the indented line's narrowed column,
            // measured from the same text area the clamp below uses.
            let wrap = (text_right - indented.origin.x) - px(12.);
            assert!(wrap > indent, "the fixture needs room beside the indent");
            let mut indented_width = px(0.);
            let mut plain_width = px(0.);
            for row in &indented.rows {
                let right = row.origin.x + row.layout.unwrapped_layout.width;
                assert!(
                    right <= text_right + px(0.5),
                    "no indented row may run past the text area: {right:?} > {text_right:?}"
                );
                assert!(
                    right <= indented.origin.x + wrap + px(0.5),
                    "the indented right edge stays at the wrap column"
                );
                indented_width = indented_width.max(row.layout.unwrapped_layout.width);
            }
            for row in &plain.rows {
                let right = row.origin.x + row.layout.unwrapped_layout.width;
                assert!(
                    right <= text_right + px(0.5),
                    "no row may run past the text area: {right:?} > {text_right:?}"
                );
                plain_width = plain_width.max(row.layout.unwrapped_layout.width);
            }
            (
                (indented.rows.len(), indented_width, wrap - indent),
                (plain.rows.len(), plain_width),
            )
        });
        let (indented_rows, indented_width, narrowed) = indented;
        let (plain_rows, plain_width) = plain;
        assert!(
            indented_width <= narrowed + px(1.),
            "the indented line wraps to the narrowed column: {indented_width:?} vs {narrowed:?}"
        );
        assert!(
            indented_rows > plain_rows,
            "the narrowed column must produce more rows: {indented_rows} vs {plain_rows}"
        );
        assert!(
            plain_width > narrowed,
            "the unindented line keeps the wider column: {plain_width:?} vs {narrowed:?}"
        );
        let height = cx
            .debug_bounds("editor-row-1")
            .expect("the wrapped row is measured")
            .size
            .height;
        let expected = px(LINE_HEIGHT) * indented_rows as f32;
        assert!(
            (height - expected).abs() <= px(1.),
            "scroll height follows the narrowed row count: {height:?} vs {expected:?}"
        );
    }

    /// Caret placement and hit-testing on a continuation row resolve to that
    /// row's own bytes, at that row's own origin.
    #[gpui::test]
    fn caret_and_hit_testing_resolve_on_a_continuation_row(cx: &mut TestAppContext) {
        use super::*;
        let window_size = size(px(600.), px(400.));
        let long = format!("    <span>{}</span>", "alpha ".repeat(60));
        let source = format!("<html>\n  <body>\n{long}\n  </body>\n</html>");
        let (editor, cx) = click_test_editor(cx, "continuation.html", &source, window_size);
        draw_click_test_editor(&editor, cx, window_size);
        let (line_start, line_origin, row_start, row_end, row_origin, far_right, probe, probe_source) =
            editor.read_with(cx, |editor, _| {
                let painted = editor.painted.borrow();
                let line = painted.get(&2).expect("the span line is painted");
                assert!(line.rows.len() > 2, "the fixture needs several rows");
                let row = &line.rows[1];
                let probe = 10.min(row.end - row.start - 1);
                (
                    line.start,
                    line.origin,
                    line.source_index(row.start),
                    line.source_index(row.end),
                    row.origin,
                    point(
                        row.origin.x + row.layout.width() + px(40.),
                        row.origin.y + px(2.),
                    ),
                    point(
                        row.origin.x + row.layout.unwrapped_layout.x_for_index(probe) - px(0.1),
                        row.origin.y + px(2.),
                    ),
                    line.source_index(row.start + probe),
                )
            });
        assert!(
            row_start > line_start,
            "row 2 starts past the logical line's first column"
        );
        editor.read_with(cx, |editor, _| {
            assert_eq!(
                editor.index_at(point(row_origin.x, row_origin.y + px(2.))),
                row_start,
                "a click on a continuation row's origin resolves to its first byte"
            );
            assert_eq!(
                editor.index_at(far_right),
                row_end,
                "a far-right click on a continuation row lands at that row's end"
            );
            assert_eq!(
                editor.index_at(probe),
                probe_source,
                "a click ten glyphs into a continuation row resolves to that byte"
            );
            let caret = editor.position_at(row_start).expect("the continuation caret paints");
            assert_eq!((caret.x, caret.y), (row_origin.x, row_origin.y));
            assert!(
                caret.x >= line_origin.x + px(LINE_HEIGHT / 2.),
                "the caret on a continuation row must not paint at column zero"
            );
        });
        let row_bounds = cx.debug_bounds("editor-row-2").expect("row bounds");
        let click = point(row_bounds.right() - px(2.), row_origin.y + px(2.));
        cx.simulate_click(click, Modifiers::default());
        draw_click_test_editor(&editor, cx, window_size);
        editor.read_with(cx, |editor, _| {
            assert_eq!(
                editor.read(|b| b.caret()),
                Some(row_end),
                "a real mouse click on the far right of a continuation row lands there"
            );
        });
    }

    /// A selection crossing a soft wrap paints one span per row, each starting
    /// at that row's own origin rather than at the text origin.
    #[gpui::test]
    fn selection_across_a_wrapped_row_paints_one_span_per_row(cx: &mut TestAppContext) {
        use super::*;
        let window_size = size(px(600.), px(400.));
        let long = format!("    <span>{}</span>", "alpha ".repeat(60));
        let source = format!("<html>\n  <body>\n{long}\n  </body>\n</html>");
        let (editor, cx) = click_test_editor(cx, "selection.html", &source, window_size);
        draw_click_test_editor(&editor, cx, window_size);
        editor.read_with(cx, |editor, _| {
            let painted = editor.painted.borrow();
            let line = painted.get(&2).expect("the span line is painted");
            assert!(line.rows.len() > 2, "the fixture needs several rows");
            let start = line.source_index(line.rows[1].start);
            let end = line.source_index(line.rows[2].start + 6);
            let selection = start..end;
            let second = line
                .range_on_row(&line.rows[1], &selection)
                .expect("row 2 paints the selection");
            assert_eq!(
                second.0, line.rows[1].origin.x,
                "row 2's span starts at its hanging indent"
            );
            assert!(second.1 > second.0, "row 2's span has width");
            assert_eq!(
                line.range_on_row(&line.rows[0], &selection),
                None,
                "row 1 is outside the selection"
            );
            let third = line
                .range_on_row(&line.rows[2], &selection)
                .expect("row 3 paints the selection tail");
            assert_eq!(third.0, line.rows[2].origin.x);
            assert!(third.1 > third.0);
            let whole = line.start..line.end;
            for (index, row) in line.rows.iter().enumerate() {
                let (left, right) = line
                    .range_on_row(row, &whole)
                    .unwrap_or_else(|| panic!("row {index} paints the whole-line selection"));
                assert!(
                    left >= row.origin.x,
                    "row {index} span starts at or right of its own origin"
                );
                assert!(right > left, "row {index} span has width");
                if index > 0 {
                    assert_eq!(
                        left, row.origin.x,
                        "continuation row {index} starts at its hanging indent"
                    );
                }
            }
        });
    }

    /// The rule covers every visual row of a wrapped line inside the container
    /// instead of stopping at its first row. The opening tag's own row has no
    /// segment, matching VS Code.
    #[gpui::test]
    fn active_guide_spans_every_visual_row_of_a_wrapped_line(
        cx: &mut TestAppContext,
    ) {
        let long = format!("    {}", "alpha ".repeat(40));
        let source = format!("<html>\n  <body>\n{long}\n  </body>\n</html>");
        let caret = source.find("alpha").unwrap() + 3;
        let (editor, _, _, cx) = draw_markup_editor(cx, "index.html", &source, caret);
        let (guide, paints) = guide_and_paints(cx, &editor);
        let guide = guide.expect("the body is the innermost pair");
        assert_eq!((guide.open_line, guide.close_line), (1, 3));
        assert_eq!(
            paints.first().map(|paint| paint.line),
            Some(2),
            "the rule starts below the opening tag: {paints:?}"
        );
        let paint = paints
            .iter()
            .find(|paint| paint.line == 2)
            .expect("the wrapped content line is guided");
        editor.read_with(cx, |editor, _| {
            let painted = editor.painted.borrow();
            let line = painted.get(&2).expect("the content line is painted");
            assert!(line.rows.len() > 1, "the content line must wrap");
            assert_eq!(
                paint.rows,
                line.rows.len(),
                "the guide covers every visual row of the wrapped line"
            );
            let indent = line.rows[0].layout.unwrapped_layout.x_for_index(2);
            assert!(
                (paint.x - f32::from(indent)).abs() < 0.5,
                "the rule sits on the container column: {paint:?}"
            );
        });
    }

    #[gpui::test]
    fn double_click_on_a_row_still_selects_the_word(cx: &mut gpui::TestAppContext) {
        use super::*;
        let window_size = size(px(675.), px(400.));
        let source = "<title>Document</title>";
        let word_start = source.find("Document").unwrap();
        let word_end = word_start + "Document".len();
        let (editor, cx) =
            click_test_editor(cx, "double.html", source, window_size);
        draw_click_test_editor(&editor, cx, window_size);
        let row = cx.debug_bounds("editor-row-0").expect("title row");
        let x = editor.read_with(cx, |editor, _| {
            let painted = editor.painted.borrow();
            let line = painted.get(&0).expect("line");
            line.origin.x + line.layout.unwrapped_layout.x_for_index(word_start + 2)
        });
        let click = point(x, row.center().y);
        cx.simulate_event(gpui::MouseDownEvent {
            button: MouseButton::Left,
            position: click,
            modifiers: Modifiers::default(),
            click_count: 2,
            first_mouse: false,
        });
        cx.simulate_mouse_up(click, MouseButton::Left, Modifiers::default());
        draw_click_test_editor(&editor, cx, window_size);
        editor.read_with(cx, |editor, _| {
            assert_eq!(
                editor.read(|b| b.selection()),
                Some(word_start..word_end),
                "row handler keeps double-click word selection"
            );
        });
    }

    #[gpui::test]
    fn dragging_from_a_row_still_extends_the_selection(cx: &mut gpui::TestAppContext) {
        use super::*;
        let window_size = size(px(675.), px(400.));
        let source = "<title>Document</title>";
        let (editor, cx) =
            click_test_editor(cx, "drag.html", source, window_size);
        draw_click_test_editor(&editor, cx, window_size);
        let row = cx.debug_bounds("editor-row-0").expect("title row");
        let x_for = |index: usize| {
            editor.read_with(&*cx, |editor, _| {
                let painted = editor.painted.borrow();
                let line = painted.get(&0).expect("line");
                line.origin.x + line.layout.unwrapped_layout.x_for_index(index)
            })
        };
        let start = point(x_for(2), row.center().y);
        let end = point(x_for(12), row.center().y);
        cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::default());
        cx.simulate_mouse_move(end, Some(MouseButton::Left), Modifiers::default());
        cx.simulate_mouse_up(end, MouseButton::Left, Modifiers::default());
        draw_click_test_editor(&editor, cx, window_size);
        editor.read_with(cx, |editor, _| {
            let selection = editor.read(|b| b.selection()).expect("document");
            assert!(
                selection.start <= 2 && selection.end >= 12,
                "row mousedown must arm drag selection: {selection:?}"
            );
        });
    }


    #[gpui::test]
    fn click_on_a_line_number_selects_the_whole_line(cx: &mut gpui::TestAppContext) {
        use super::*;
        let window_size = size(px(675.), px(400.));
        let source = "line one\nline two\nline three\nline four\nline five\n";
        let line3 = source.find("line three").expect("line 3");
        let line3_end = line3 + "line three".len();
        let (editor, cx) = click_test_editor(cx, "gutter-click.txt", source, window_size);
        draw_click_test_editor(&editor, cx, window_size);
        let row = cx.debug_bounds("editor-row-2").expect("line 3 row");
        let gutter = point(row.left() + px(20.), row.center().y);
        cx.simulate_click(gutter, Modifiers::default());
        draw_click_test_editor(&editor, cx, window_size);
        editor.read_with(cx, |editor, _| {
            assert_eq!(
                editor.read(|b| b.selection()),
                Some(line3..line3_end),
                "a gutter press selects exactly the pressed logical line"
            );
            assert_eq!(
                editor.read(|b| b.caret()),
                Some(line3_end),
                "the head is the line end, not a gutter column"
            );
        });
    }

    #[gpui::test]
    fn gutter_click_caret_sits_at_the_text_origin(cx: &mut gpui::TestAppContext) {
        use super::*;
        let window_size = size(px(675.), px(400.));
        let source = "line one\nline two\nline three\nline four\n";
        let line3 = source.find("line three").expect("line 3");
        let (editor, cx) = click_test_editor(cx, "gutter-caret.txt", source, window_size);
        draw_click_test_editor(&editor, cx, window_size);
        let row = cx.debug_bounds("editor-row-2").expect("line 3 row");
        let code = cx.debug_bounds("editor-line-2").expect("line 3 code");
        cx.simulate_click(
            point(row.left() + px(20.), row.center().y),
            Modifiers::default(),
        );
        draw_click_test_editor(&editor, cx, window_size);
        let (caret, start) = editor.read_with(cx, |editor, _| {
            let selection = editor.read(|b| b.selection()).expect("document");
            let caret = editor.position_at(selection.start).expect("column zero caret");
            (caret, selection.start)
        });
        assert_eq!(start, line3, "the anchor is the line start");
        assert!(
            caret.x >= code.left(),
            "caret {caret:?} must never paint left of the text origin {code:?}"
        );
        assert!(
            (f32::from(caret.x) - f32::from(code.left())).abs() < 0.5,
            "column zero paints at the text origin: {caret:?} vs {code:?}"
        );
    }

    #[gpui::test]
    fn dragging_from_text_into_the_gutter_selects_whole_lines(cx: &mut gpui::TestAppContext) {
        use super::*;
        let window_size = size(px(675.), px(400.));
        let source = "line one\nline two\nline three\nline four\nline five\n";
        let line2 = source.find("line two").expect("line 2");
        let line4_start = source.find("line four").expect("line 4");
        let line4_end = line4_start + "line four".len();
        let (editor, cx) = click_test_editor(cx, "gutter-drag.txt", source, window_size);
        draw_click_test_editor(&editor, cx, window_size);
        let from = cx.debug_bounds("editor-line-1").expect("line 2 code");
        let to = cx.debug_bounds("editor-row-3").expect("line 4 row");
        let start = point(from.left() + px(1.), from.center().y);
        let end = point(to.left() + px(20.), to.center().y);
        cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::default());
        cx.simulate_mouse_move(end, Some(MouseButton::Left), Modifiers::default());
        cx.simulate_mouse_up(end, MouseButton::Left, Modifiers::default());
        draw_click_test_editor(&editor, cx, window_size);
        editor.read_with(cx, |editor, _| {
            assert_eq!(
                editor.read(|b| b.selection()),
                Some(line2..line4_end),
                "a drag ending in the gutter must grow line-wise to the last line's end"
            );
        });
    }

    #[gpui::test]
    fn clicking_a_gutter_fold_chevron_still_folds(cx: &mut gpui::TestAppContext) {
        use super::*;
        let window_size = size(px(675.), px(300.));
        let source = "<div>\n  <p>one</p>\n</div>\n";
        let (editor, cx) = click_test_editor(cx, "gutter-fold.html", source, window_size);
        draw_click_test_editor(&editor, cx, window_size);
        let fold = cx.debug_bounds("editor-fold-0").expect("fold chevron");
        cx.simulate_click(fold.center(), Modifiers::default());
        draw_click_test_editor(&editor, cx, window_size);
        editor.read_with(cx, |editor, _| {
            assert!(
                editor.folded.contains(&0),
                "the gutter chevron must still toggle the fold"
            );
            assert_eq!(editor.visible_lines, vec![0, 3]);
        });
    }

    #[gpui::test]
    fn pointer_over_the_gutter_uses_the_arrow_cursor(cx: &mut gpui::TestAppContext) {
        use super::*;
        let window_size = size(px(675.), px(400.));
        let source = "line one\nline two\nline three\n";
        let (editor, cx) = click_test_editor(cx, "gutter-cursor.txt", source, window_size);
        draw_click_test_editor(&editor, cx, window_size);
        let row = cx.debug_bounds("editor-row-1").expect("row");
        let gutter = point(row.left() + px(20.), row.center().y);
        cx.simulate_event(gpui::MouseMoveEvent {
            position: gutter,
            ..Default::default()
        });
        editor.read_with(cx, |editor, _| {
            assert!(editor.gutter_hover, "gutter hover is tracked");
            assert_eq!(editor.cursor_style(), CursorStyle::Arrow);
        });
        let code = cx.debug_bounds("editor-line-1").expect("code");
        cx.simulate_event(gpui::MouseMoveEvent {
            position: point(code.left() + px(10.), code.center().y),
            ..Default::default()
        });
        editor.read_with(cx, |editor, _| {
            assert!(!editor.gutter_hover, "text hover clears the gutter state");
            assert_eq!(editor.cursor_style(), CursorStyle::IBeam);
        });
    }


    fn color_editor<'a>(
        cx: &'a mut TestAppContext,
        text: &str,
    ) -> (
        Entity<CodeEditor>,
        Rc<RefCell<Documents>>,
        DocumentKey,
        &'a mut VisualTestContext,
    ) {
        let key = DocumentKey::new("/fixture".into(), "colors.css".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some(text.into()));
        let retained = documents.clone();
        let view_key = key.clone();
        let (editor, cx) = cx.add_window_view(move |window, cx| {
            let editor = CodeEditor::new(view_key, documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        cx.simulate_resize(size(px(675.), px(320.)));
        (editor, retained, key, cx)
    }

    fn draw_color_editor(editor: &Entity<CodeEditor>, cx: &mut VisualTestContext) {
        for _ in 0..3 {
            cx.draw(point(px(0.), px(0.)), size(px(675.), px(320.)), |_, _| {
                editor.clone().into_any_element()
            });
        }
    }

    fn swatch_bounds(
        editor: &Entity<CodeEditor>,
        cx: &mut VisualTestContext,
        range: std::ops::Range<usize>,
    ) -> Option<Bounds<Pixels>> {
        editor.read_with(cx, |editor, _| {
            editor
                .color_swatches
                .borrow()
                .iter()
                .find(|swatch| swatch.range == range)
                .map(|swatch| swatch.bounds)
        })
    }

    fn color_text(
        documents: &Rc<RefCell<Documents>>,
        key: &DocumentKey,
    ) -> String {
        documents
            .borrow()
            .get(key)
            .expect("document")
            .buffer
            .text()
            .to_owned()
    }

    fn swatch(
        editor: &Entity<CodeEditor>,
        cx: &mut VisualTestContext,
        range: Range<usize>,
    ) -> ColorSwatch {
        editor
            .read_with(cx, |editor, _| {
                editor
                    .color_swatches
                    .borrow()
                    .iter()
                    .find(|swatch| swatch.range == range)
                    .cloned()
            })
            .unwrap_or_else(|| panic!("no swatch for {range:?}"))
    }

    #[gpui::test]
    fn color_swatches_exist_only_for_detected_literals(cx: &mut TestAppContext) {
        let text = "a {\n  color: #ff0000;\n  /* #00ff00 */\n  border: mycolor;\n}\n";
        let (editor, _documents, _key, cx) = color_editor(cx, text);
        draw_color_editor(&editor, cx);
        let literal = text.find("#ff0000").expect("literal");
        let comment = text.find("#00ff00").expect("comment literal");
        let swatches = editor.read_with(cx, |editor, _| editor.color_swatches.borrow().clone());
        assert_eq!(swatches.len(), 1, "only the declaration literal: {swatches:?}");
        assert_eq!(swatches[0].range, literal..literal + 7);
        assert!(
            swatches.iter().all(|swatch| swatch.range.start != comment),
            "comment literals are masked"
        );
        // An inline decoration: it starts after the colon and ends before the
        // value, so the value text itself is pushed right.
        let space = editor
            .read_with(cx, |editor, _| editor.position_at(literal - 1))
            .expect("space before the literal");
        assert!(f32::from(swatches[0].bounds.left()) >= f32::from(space.x));
        assert!(f32::from(swatches[0].reserved.right()) > f32::from(swatches[0].bounds.right()));
    }

    #[gpui::test]
    fn the_inline_swatch_is_a_bordered_square_that_reserves_its_margins(
        cx: &mut TestAppContext,
    ) {
        let text = "a {\n  color: #ff0000;\n}\n";
        let (editor, _documents, _key, cx) = color_editor(cx, text);
        draw_color_editor(&editor, cx);
        let literal = text.find("#ff0000").expect("literal");
        let swatch = swatch(&editor, cx, literal..literal + 7);
        let side = f32::from(swatch.bounds.size.width);
        let height = f32::from(swatch.bounds.size.height);
        let em = f32::from(swatch.font_size);
        assert_eq!(em, CODE_FONT_SIZE, "the em comes from the code style");
        assert!((side - height).abs() < 0.01, "square, not a rectangle: {side} x {height}");
        let expected = SWATCH_SIZE_EM * em;
        assert!(
            (side - expected).abs() < 0.5,
            "0.8em square: {side} vs {expected}"
        );
        assert_eq!(swatch.border, 1.0, "1px border");
        assert_eq!(swatch.radius, 1.0, "1px corner radius");
        assert!(
            swatch.radius * 2.0 < side,
            "a corner radius, not a circle: radius {} on {side}",
            swatch.radius
        );
        let reserved = f32::from(swatch.reserved.size.width);
        let margin = SWATCH_MARGIN_EM * em;
        assert!(
            (reserved - (side + margin * 2.0)).abs() < 0.5,
            "the reserved run is the square plus both 0.2em margins: {reserved} vs {}",
            side + margin * 2.0
        );
        let left_margin = f32::from(swatch.bounds.left() - swatch.reserved.left());
        let right_margin = f32::from(swatch.reserved.right() - swatch.bounds.right());
        assert!((left_margin - margin).abs() < 0.5, "left margin {left_margin}");
        assert!((right_margin - margin).abs() < 0.5, "right margin {right_margin}");
        let top = f32::from(swatch.bounds.top() - swatch.reserved.top());
        let bottom = f32::from(swatch.reserved.bottom() - swatch.bounds.bottom());
        assert!((top - bottom).abs() < 0.5, "centred vertically: {top} vs {bottom}");
        assert!(top > 0.0 && bottom > 0.0, "the square is shorter than the line");
    }

    #[gpui::test]
    fn the_inline_swatch_shifts_the_value_by_its_reserved_advance(cx: &mut TestAppContext) {
        let text = "a {\n  color: #ff0000;\n}\n";
        let literal = text.find("#ff0000").expect("literal");
        let (reserved, value_x) = {
            let (editor, _documents, _key, cx) = color_editor(cx, text);
            draw_color_editor(&editor, cx);
            let swatch = swatch(&editor, cx, literal..literal + 7);
            (swatch.reserved, swatch.reserved.right())
        };
        // The identical text in a document without colour decorations: the
        // value glyphs sit at their undecorated position.
        let window_size = size(px(675.), px(320.));
        let (plain, cx) = click_test_editor(cx, "plain.txt", text, window_size);
        draw_click_test_editor(&plain, cx, window_size);
        let plain_x = plain
            .read_with(cx, |editor, _| editor.position_at(literal))
            .expect("value glyph without a swatch");
        let reserved_width = f32::from(reserved.size.width);
        assert!(
            f32::from(reserved.left()) > f32::from(plain_x.x) - 0.01,
            "the reserved run starts where the value used to: {} vs {plain_x:?}",
            reserved.left()
        );
        assert!(
            (f32::from(reserved.left()) - f32::from(plain_x.x)).abs() < 0.5,
            "the reserved run starts at the undecorated glyph: {} vs {plain_x:?}",
            reserved.left()
        );
        assert!(
            f32::from(value_x) - f32::from(plain_x.x) > 1.0,
            "the value moved right by the reserved advance"
        );
        assert!(
            (f32::from(value_x) - f32::from(plain_x.x) - reserved_width).abs() < 0.01,
            "the shift is exactly the reserved advance: {} vs {reserved_width}",
            f32::from(value_x) - f32::from(plain_x.x)
        );
    }

    #[gpui::test]
    fn the_inline_swatch_never_overlaps_the_property_colon(cx: &mut TestAppContext) {
        let text = "a {\n  background-color: rgb(246, 246, 246);\n  color: #eeefeb;\n}\n";
        let (editor, _documents, _key, cx) = color_editor(cx, text);
        draw_color_editor(&editor, cx);
        for (needle, len) in [("rgb(246, 246, 246)", 18), ("#eeefeb", 7)] {
            let literal = text.find(needle).expect("literal");
            let swatch = swatch(&editor, cx, literal..literal + len);
            // The space before the literal starts exactly at the colon's right
            // edge; the square must never reach left of it.
            let colon_right = editor
                .read_with(cx, |editor, _| editor.position_at(literal - 1))
                .expect("space after the colon");
            assert!(
                f32::from(swatch.bounds.left()) >= f32::from(colon_right.x),
                "swatch {needle} overlaps the colon: left {:?} < {:?}",
                swatch.bounds.left(),
                colon_right.x
            );
            assert!(
                f32::from(swatch.bounds.right()) <= f32::from(swatch.reserved.right()) + 0.01,
                "the square stays inside its reserved run"
            );
            assert!(
                f32::from(swatch.reserved.right()) - f32::from(colon_right.x) > 1.0,
                "the value no longer starts immediately after the colon"
            );
        }
    }

    #[gpui::test]
    fn clicking_the_placeholder_sets_the_caret_to_the_literal_start(cx: &mut TestAppContext) {
        let text = "a {\n  color: #ff0000;\n}\n";
        let (editor, documents, key, cx) = color_editor(cx, text);
        draw_color_editor(&editor, cx);
        documents.borrow_mut().edit(&key, |buffer| buffer.move_to(0, false));
        draw_color_editor(&editor, cx);
        let literal = text.find("#ff0000").expect("literal");
        let swatch = swatch(&editor, cx, literal..literal + 7);
        // The margin between the square's left edge and the reserved run's
        // start is placeholder space, not the picker control.
        let margin = point(swatch.bounds.left() - px(0.5), swatch.bounds.center().y);
        assert!(!swatch.bounds.contains(&margin), "the point misses the square");
        cx.simulate_click(margin, Modifiers::default());
        draw_color_editor(&editor, cx);
        editor.read_with(cx, |editor, _| {
            assert!(
                editor.color_picker.is_none(),
                "the placeholder margin must not open the picker"
            );
            assert_eq!(
                editor.read(|buffer| buffer.caret()),
                Some(literal),
                "a click inside the placeholder resolves to the literal start"
            );
        });
    }

    #[gpui::test]
    fn selection_across_the_placeholder_paints_one_span_and_copies_source_text(
        cx: &mut TestAppContext,
    ) {
        let text = "a {\n  color: #ff0000;\n}\n";
        let (editor, documents, key, cx) = color_editor(cx, text);
        draw_color_editor(&editor, cx);
        let literal = text.find("#ff0000").expect("literal");
        let swatch = swatch(&editor, cx, literal..literal + 7);
        // A real drag: press inside the placeholder's left margin (which
        // resolves to the literal's first byte) and drag past the value.
        let start = point(swatch.reserved.left() + px(0.5), swatch.bounds.center().y);
        let after_literal = editor
            .read_with(cx, |editor, _| editor.position_at(literal + 7))
            .expect("glyph after the literal");
        let end = point(after_literal.x, swatch.bounds.center().y);
        cx.simulate_event(gpui::MouseDownEvent {
            button: MouseButton::Left,
            position: start,
            modifiers: Modifiers::default(),
            click_count: 1,
            first_mouse: false,
        });
        cx.simulate_event(gpui::MouseMoveEvent {
            position: end,
            pressed_button: Some(MouseButton::Left),
            modifiers: Modifiers::default(),
        });
        cx.simulate_mouse_up(end, MouseButton::Left, Modifiers::default());
        draw_color_editor(&editor, cx);
        let selection = literal..literal + 7;
        assert_eq!(
            documents
                .borrow()
                .get(&key)
                .expect("document")
                .buffer
                .selection(),
            selection,
            "the drag anchor inside the placeholder is the literal's first byte"
        );
        let spans = editor.read_with(cx, |editor, _| {
            let painted = editor.painted.borrow();
            let line = painted.get(&1).expect("colour line");
            line.rows
                .iter()
                .filter_map(|row| line.range_on_row(row, &selection))
                .collect::<Vec<_>>()
        });
        assert_eq!(spans.len(), 1, "one continuous span across the placeholder");
        let (left, right) = spans[0];
        assert!(
            (f32::from(left) - f32::from(swatch.reserved.left())).abs() < 0.6,
            "the span starts at the reserved run, not midway through it"
        );
        assert!(
            f32::from(right) >= f32::from(swatch.reserved.right()) - 0.5,
            "the span covers the reserved run without a gap"
        );
        cx.simulate_keystrokes("cmd-c");
        draw_color_editor(&editor, cx);
        assert_eq!(
            cx.read_from_clipboard()
                .and_then(|item| item.text())
                .as_deref(),
            Some(&text[selection]),
            "copy reads source bytes; the placeholder never leaks"
        );
    }

    #[gpui::test]
    fn wrapped_rows_carry_the_placeholder_and_keep_caret_mapping(cx: &mut TestAppContext) {
        let text = "a {\n  color: #ff0000; border: 1px solid #00ff00; padding: 12px 16px 12px 16px;\n}\n";
        let (editor, _documents, _key, cx) = color_editor(cx, text);
        draw_color_editor(&editor, cx);
        cx.simulate_resize(size(px(280.), px(400.)));
        draw_color_editor(&editor, cx);
        let literal = text.find("#ff0000").expect("literal");
        let (second_origin, second_start_source) = editor.read_with(cx, |editor, _| {
            let painted = editor.painted.borrow();
            let line = painted.get(&1).expect("colour line");
            assert!(line.rows.len() >= 2, "the line wraps at 280px");
            let placeholder = line.placeholder(literal).expect("placeholder");
            assert!(
                placeholder.end <= line.rows[0].end,
                "the reserved run is part of the first wrap row"
            );
            assert!(
                line.layout.len() > line.end - line.start,
                "the display text carries the placeholder"
            );
            (
                line.rows[1].origin,
                line.source_index(line.rows[1].start),
            )
        });
        let click = point(second_origin.x + px(1.), second_origin.y + px(5.));
        cx.simulate_click(click, Modifiers::default());
        draw_color_editor(&editor, cx);
        editor.read_with(cx, |editor, _| {
            assert_eq!(
                editor.read(|buffer| buffer.caret()),
                Some(second_start_source),
                "a continuation-row click maps back through the placeholder mapping"
            );
        });
    }

    #[gpui::test]
    fn multiple_literals_on_one_line_each_reserve_their_own_space(cx: &mut TestAppContext) {
        let text = "a {\n  color: #ff0000; border-color: #00ff00;\n}\n";
        let (editor, _documents, _key, cx) = color_editor(cx, text);
        draw_color_editor(&editor, cx);
        let first = text.find("#ff0000").expect("first literal");
        let second = text.find("#00ff00").expect("second literal");
        let (a, b, display_len, source_len) = editor.read_with(cx, |editor, _| {
            let painted = editor.painted.borrow();
            let line = painted.get(&1).expect("colour line");
            (
                line.placeholder(first).expect("first placeholder"),
                line.placeholder(second).expect("second placeholder"),
                line.layout.len(),
                line.end - line.start,
            )
        });
        assert!(a.len() > 1 && b.len() > 1, "each literal reserves a run");
        assert_eq!(a.len(), b.len(), "equal literals reserve equal runs");
        assert!(b.start >= a.end, "the runs are distinct and ordered");
        assert_eq!(
            display_len,
            source_len + a.len() + b.len(),
            "exactly two placeholder runs were inserted into the display text"
        );
        let swatch_a = swatch(&editor, cx, first..first + 7);
        let swatch_b = swatch(&editor, cx, second..second + 7);
        assert!(swatch_b.reserved.left() >= swatch_a.reserved.right());
        assert!(
            (f32::from(swatch_a.reserved.size.width) - f32::from(swatch_b.reserved.size.width))
                .abs()
                < 0.01
        );
    }

    #[gpui::test]
    fn clicking_a_swatch_opens_the_picker_without_moving_the_caret(cx: &mut TestAppContext) {
        let text = "a {\n  color: #ff0000;\n}\n";
        let (editor, documents, key, cx) = color_editor(cx, text);
        draw_color_editor(&editor, cx);
        documents.borrow_mut().edit(&key, |buffer| buffer.move_to(0, false));
        draw_color_editor(&editor, cx);
        let literal = text.find("#ff0000").expect("literal");
        let swatch =
            swatch_bounds(&editor, cx, literal..literal + 7).expect("swatch geometry");
        cx.simulate_click(swatch.center(), Modifiers::default());
        draw_color_editor(&editor, cx);
        editor.read_with(cx, |editor, _| {
            assert!(editor.color_picker.is_some(), "click must open the picker");
            assert_eq!(editor.read(|buffer| buffer.caret()), Some(0), "caret must not move");
        });
        assert_eq!(color_text(&documents, &key), text);
    }

    #[gpui::test]
    fn color_changed_replaces_the_literal_and_undoes_in_one_step(cx: &mut TestAppContext) {
        let text = "a {\n  color: #ff0000;\n}\n";
        let (editor, documents, key, cx) = color_editor(cx, text);
        draw_color_editor(&editor, cx);
        let literal = text.find("#ff0000").expect("literal");
        let swatch =
            swatch_bounds(&editor, cx, literal..literal + 7).expect("swatch geometry");
        cx.simulate_click(swatch.center(), Modifiers::default());
        draw_color_editor(&editor, cx);
        // Several live changes: one per typed hex digit.
        cx.simulate_input("00ff00");
        draw_color_editor(&editor, cx);
        assert_eq!(
            color_text(&documents, &key),
            text.replacen("#ff0000", "#00ff00", 1),
            "live edit rewrites only the literal"
        );
        let expected = editor
            .read_with(cx, |editor, cx| {
                editor
                    .color_picker
                    .as_ref()
                    .map(|session| session.picker.read(cx).css_text())
            })
            .expect("picker session");
        cx.simulate_keystrokes("enter");
        draw_color_editor(&editor, cx);
        assert!(editor.read_with(cx, |editor, _| editor.color_picker.is_none()));
        assert_eq!(
            color_text(&documents, &key),
            text.replacen("#ff0000", &expected, 1)
        );
        let range_end = literal + expected.len();
        editor.read_with(cx, |editor, _| {
            let caret = editor.read(|buffer| buffer.caret()).expect("buffer");
            assert!(
                caret <= literal || caret >= range_end,
                "caret {caret} stayed outside {literal}..{range_end}"
            );
        });
        documents.borrow_mut().edit(&key, |buffer| buffer.undo());
        assert_eq!(
            color_text(&documents, &key),
            text,
            "one undo restores the original literal, not one step per hue change"
        );
    }

    #[gpui::test]
    fn escape_restores_the_original_colour_text(cx: &mut TestAppContext) {
        let text = "a {\n  color: #ff0000;\n}\n";
        let (editor, documents, key, cx) = color_editor(cx, text);
        draw_color_editor(&editor, cx);
        let literal = text.find("#ff0000").expect("literal");
        let swatch =
            swatch_bounds(&editor, cx, literal..literal + 7).expect("swatch geometry");
        cx.simulate_click(swatch.center(), Modifiers::default());
        draw_color_editor(&editor, cx);
        cx.simulate_input("0000ff");
        draw_color_editor(&editor, cx);
        assert_eq!(
            color_text(&documents, &key),
            text.replacen("#ff0000", "#0000ff", 1)
        );
        cx.simulate_keystrokes("escape");
        draw_color_editor(&editor, cx);
        assert_eq!(
            color_text(&documents, &key),
            text,
            "Escape restores original_text() over the live range"
        );
        assert!(editor.read_with(cx, |editor, _| editor.color_picker.is_none()));
    }

    #[gpui::test]
    fn clicks_outside_the_swatch_move_the_caret_normally(cx: &mut TestAppContext) {
        let text = "a {\n  color: #ff0000;\n}\n";
        let (editor, documents, key, cx) = color_editor(cx, text);
        draw_color_editor(&editor, cx);
        documents.borrow_mut().edit(&key, |buffer| buffer.move_to(0, false));
        draw_color_editor(&editor, cx);
        let literal = text.find("#ff0000").expect("literal");
        let swatch =
            swatch_bounds(&editor, cx, literal..literal + 7).expect("swatch geometry");
        let outside = point(swatch.right() + px(4.), swatch.center().y);
        cx.simulate_click(outside, Modifiers::default());
        draw_color_editor(&editor, cx);
        editor.read_with(cx, |editor, _| {
            assert!(editor.color_picker.is_none(), "click missed the swatch");
            assert_ne!(
                editor.read(|buffer| buffer.caret()),
                Some(0),
                "caret moves normally outside the swatch"
            );
        });
    }

    #[gpui::test]
    fn clicking_elsewhere_commits_and_closes_the_picker(cx: &mut TestAppContext) {
        let text = "a {\n  color: #ff0000;\n}\n";
        let (editor, documents, key, cx) = color_editor(cx, text);
        draw_color_editor(&editor, cx);
        let literal = text.find("#ff0000").expect("literal");
        let swatch =
            swatch_bounds(&editor, cx, literal..literal + 7).expect("swatch geometry");
        cx.simulate_click(swatch.center(), Modifiers::default());
        draw_color_editor(&editor, cx);
        cx.simulate_input("00ff00");
        draw_color_editor(&editor, cx);
        let line = cx.debug_bounds("editor-line-0").expect("first row");
        cx.simulate_click(point(line.left() + px(4.), line.center().y), Modifiers::default());
        draw_color_editor(&editor, cx);
        assert!(
            editor.read_with(cx, |editor, _| editor.color_picker.is_none()),
            "a click on another line dismisses the popup"
        );
        assert_eq!(
            color_text(&documents, &key),
            text.replacen("#ff0000", "#00ff00", 1),
            "dismissal commits the live colour"
        );
    }

    #[gpui::test]
    fn picker_closes_when_the_document_changes(cx: &mut TestAppContext) {
        let text = "a {\n  color: #ff0000;\n}\n";
        let (editor, documents, key, cx) = color_editor(cx, text);
        draw_color_editor(&editor, cx);
        let literal = text.find("#ff0000").expect("literal");
        let swatch =
            swatch_bounds(&editor, cx, literal..literal + 7).expect("swatch geometry");
        cx.simulate_click(swatch.center(), Modifiers::default());
        draw_color_editor(&editor, cx);
        assert!(editor.read_with(cx, |editor, _| editor.color_picker.is_some()));
        documents.borrow_mut().edit(&key, |buffer| {
            let end = buffer.text().len();
            buffer.replace(end..end, "/* external */\n");
        });
        draw_color_editor(&editor, cx);
        assert!(
            editor.read_with(cx, |editor, _| editor.color_picker.is_none()),
            "an unprompted document change closes the popup"
        );
    }

    /// The CSS layout from the report: line 40 is empty between a closing
    /// declaration at 38 and `h1 {` at 41. Arrow-down from line 40 must land
    /// on 41, not be swallowed by the viewport edge or skip further down.
    #[gpui::test]
    fn arrow_down_from_blank_line_40_advances_to_the_next_css_line(
        cx: &mut TestAppContext,
    ) {
        use super::*;
        let mut lines: Vec<String> = (0..36)
            .map(|i| format!("/* filler {i} */"))
            .collect();
        lines.push("}".into()); // line 37
        lines.push("  margin-bottom: 22px;".into()); // line 38
        lines.push(String::new()); // line 39
        lines.push(String::new()); // line 40
        lines.push("h1 {".into()); // line 41
        lines.push("  font-size: 18px;".into()); // line 42
        lines.push("  font-weight: 400;".into()); // line 43
        lines.push("}".into()); // line 44
        lines.push("}".into()); // line 45
        assert_eq!(lines[39], "", "fixture line 40 must be the blank line");
        assert_eq!(lines[40], "h1 {");
        let source = lines.join("\n");
        let window_size = size(px(675.), px(500.));
        let (editor, cx) = click_test_editor(cx, "site.css", &source, window_size);
        draw_click_test_editor(&editor, cx, window_size);
        let starts = editor.read_with(cx, |e, _| e.starts.clone());
        editor.update(cx, |e, cx| e.edit(|b| b.select(starts[39], starts[39]), cx));
        draw_click_test_editor(&editor, cx, window_size);
        editor.read_with(cx, |e, _| {
            assert_eq!(e.line_of_offset(e.read(|b| b.caret()).unwrap()), 39);
            assert!(
                !e.painted.borrow().contains_key(&40),
                "precondition: the h1 row is below the painted viewport"
            );
        });
        cx.simulate_keystrokes("down");
        draw_click_test_editor(&editor, cx, window_size);
        editor.read_with(cx, |e, _| {
            let caret = e.read(|b| b.caret()).unwrap();
            assert_eq!(
                e.line_of_offset(caret),
                40,
                "down from blank line 40 must land on `h1 {{` (line 41), not stay or skip"
            );
            assert_eq!(caret, e.starts[40]);
            let position = e.position_at(caret).expect("the h1 line is painted after reveal");
            let bounds = e.bounds.expect("paint records bounds");
            assert!(
                position.y >= bounds.top()
                    && position.y + px(LINE_HEIGHT) <= bounds.bottom() + px(0.5),
                "the revealed line sits in the viewport: {position:?} in {bounds:?}"
            );
        });
        for expected in [41usize, 42, 43, 44] {
            cx.simulate_keystrokes("down");
            draw_click_test_editor(&editor, cx, window_size);
            editor.read_with(cx, |e, _| {
                assert_eq!(
                    e.line_of_offset(e.read(|b| b.caret()).unwrap()),
                    expected,
                    "down must walk one line at a time without skipping"
                );
            });
        }
    }

    /// Wrapped rows are taller than the uniform LINE_HEIGHT stride, so the
    /// viewport's logical-line range has to subtract the extra rows that were
    /// actually painted. Otherwise a reveal decides a below-viewport caret
    /// line is visible and never scrolls it in.
    #[gpui::test]
    fn revealing_a_line_after_a_wrapped_row_actually_scrolls_it_into_view(
        cx: &mut TestAppContext,
    ) {
        use super::*;
        let mut lines: Vec<String> = (0..37).map(|i| format!("/* filler {i} */")).collect();
        lines[20] = format!("    /* {} */", "wrapped-word ".repeat(70));
        lines.push("  margin-bottom: 22px;".into());
        lines.push(String::new());
        lines.push(String::new());
        lines.push("h1 {".into());
        lines.push("  font-size: 18px;".into());
        lines.push("  font-weight: 400;".into());
        lines.push("}".into());
        lines.push("}".into());
        let source = lines.join("\n");
        let window_size = size(px(675.), px(500.));
        let (editor, cx) = click_test_editor(cx, "wrapped.css", &source, window_size);
        draw_click_test_editor(&editor, cx, window_size);
        editor.update(cx, |e, _| {
            e.list.scroll_to(ListOffset {
                item_ix: 14,
                offset_in_item: px(0.),
            });
        });
        draw_click_test_editor(&editor, cx, window_size);
        editor.read_with(cx, |e, _| {
            let painted = e.painted.borrow();
            assert!(
                painted.get(&20).is_some_and(|line| line.rows.len() > 1),
                "the fixture line must wrap"
            );
            assert!(
                !painted.contains_key(&38),
                "line 39 starts below the real viewport"
            );
        });
        let off = editor.read_with(cx, |e, _| e.starts[38]);
        editor.update(cx, |e, cx| e.edit(|b| b.select(off, off), cx));
        draw_click_test_editor(&editor, cx, window_size);
        editor.read_with(cx, |e, _| {
            let caret = e.read(|b| b.caret()).unwrap();
            assert_eq!(e.line_of_offset(caret), 38);
            assert!(
                e.painted.borrow().contains_key(&38),
                "the revealed line is painted after the scroll"
            );
            let position = e.position_at(caret).expect("the revealed caret has a painted position");
            let bounds = e.bounds.expect("paint records bounds");
            assert!(
                position.y >= bounds.top() && position.y + px(LINE_HEIGHT) <= bounds.bottom(),
                "the caret row is inside the viewport: {position:?} in {bounds:?}"
            );
        });
    }

    #[gpui::test]
    fn find_selection_and_cycling_work_in_per_view_editor(cx: &mut gpui::TestAppContext) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "find-per-view.txt".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        let source = "alpha needle beta\nneedle again\nend needle";
        documents.borrow_mut().open(1, key.clone(), true);
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some(source.into()));
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        editor.update(cx, |editor, _| editor.set_per_view_selection(true));
        cx.simulate_resize(size(px(675.), px(500.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            for _ in 0..3 {
                cx.draw(point(px(0.), px(0.)), size(px(675.), px(500.)), |_, _| {
                    editor.clone().into_any_element()
                });
            }
        };
        draw(cx);
        cx.simulate_keystrokes("cmd-f");
        draw(cx);
        let query = editor.read_with(cx, |editor, _| editor.find_query.clone());
        cx.update(|window, cx| {
            query.update(cx, |input, cx| {
                input.replace_text_in_range(None, "needle", window, cx)
            })
        });
        draw(cx);
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.find_matches.ranges, vec![6..12, 18..24, 35..41]);
            assert_eq!(
                editor.view_selection(),
                6..12,
                "typing the query must select the first match in a per-view editor"
            );
        });
        cx.simulate_keystrokes("enter");
        draw(cx);
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.view_selection(), 18..24, "Enter must advance to the next match");
        });
        cx.simulate_keystrokes("shift-enter");
        draw(cx);
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.view_selection(), 6..12, "Shift-Enter must go back");
        });
        for expected in [18..24, 35..41, 6..12] {
            cx.simulate_keystrokes("enter");
            draw(cx);
            editor.read_with(cx, |editor, _| assert_eq!(editor.view_selection(), expected));
        }
    }

    #[gpui::test]
    fn find_option_click_keeps_query_focus_and_typing(cx: &mut gpui::TestAppContext) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "find-focus.txt".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents
            .borrow_mut()
            .finish_load(1, &key.rel, Some("needle needle".into()));
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        cx.simulate_resize(size(px(675.), px(500.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            for _ in 0..3 {
                cx.draw(point(px(0.), px(0.)), size(px(675.), px(500.)), |_, _| {
                    editor.clone().into_any_element()
                });
            }
        };
        draw(cx);
        cx.simulate_keystrokes("cmd-f");
        draw(cx);
        let query = editor.read_with(cx, |editor, _| editor.find_query.clone());
        cx.update(|window, cx| {
            query.update(cx, |input, cx| {
                input.replace_text_in_range(None, "needle", window, cx)
            })
        });
        draw(cx);
        let click = cx.debug_bounds("find-case").unwrap().center();
        cx.simulate_click(click, Modifiers::default());
        draw(cx);
        assert!(editor.read_with(cx, |editor, _| editor.find_options.match_case));
        let focused = cx.update(|window, cx| query.focus_handle(cx).is_focused(window));
        assert!(focused, "clicking a find option must not move keyboard focus off the query input");
        let before = query.read_with(cx, |input, _| input.buffer.text().to_owned());
        cx.simulate_keystrokes("x");
        draw(cx);
        let after = query.read_with(cx, |input, _| input.buffer.text().to_owned());
        assert_eq!(after, format!("{before}x"), "typing after clicking a find option must still reach the Find query");
    }

    #[gpui::test]
    fn zero_width_regex_find_cycles_through_boundaries(cx: &mut gpui::TestAppContext) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "find-zero-width.txt".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents.borrow_mut().finish_load(1, &key.rel, Some("one two".into()));
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        editor.update(cx, |editor, _| editor.set_per_view_selection(true));
        cx.simulate_resize(size(px(675.), px(500.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            for _ in 0..3 {
                cx.draw(point(px(0.), px(0.)), size(px(675.), px(500.)), |_, _| {
                    editor.clone().into_any_element()
                });
            }
        };
        draw(cx);
        cx.simulate_keystrokes("cmd-f");
        draw(cx);
        let regex = cx.debug_bounds("find-regex").unwrap().center();
        cx.simulate_click(regex, Modifiers::default());
        draw(cx);
        let query = editor.read_with(cx, |editor, _| editor.find_query.clone());
        cx.update(|window, cx| {
            query.update(cx, |input, cx| {
                input.replace_text_in_range(None, r"\b", window, cx)
            })
        });
        draw(cx);
        editor.read_with(cx, |editor, _| {
            assert!(editor.find_options.regex);
            assert_eq!(editor.view_selection(), 0..0);
            assert_eq!(editor.find_matches.ranges.len(), 4);
        });
        for expected in [3..3, 4..4, 7..7, 0..0] {
            cx.simulate_keystrokes("enter");
            draw(cx);
            editor.read_with(cx, |editor, _| assert_eq!(editor.view_selection(), expected));
        }
        cx.simulate_keystrokes("shift-enter");
        draw(cx);
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.view_selection(), 7..7, "Shift-Enter wraps to the last zero-width boundary");
        });
    }

    #[gpui::test]
    fn find_match_selection_commands_keep_per_view_selection(cx: &mut gpui::TestAppContext) {
        use super::*;
        let key = DocumentKey::new("/fixture".into(), "occurrence-per-view.txt".into());
        let documents = Rc::new(RefCell::new(Documents::default()));
        documents.borrow_mut().open(1, key.clone(), true);
        documents.borrow_mut().finish_load(1, &key.rel, Some("one two one one".into()));
        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = CodeEditor::new(key.clone(), documents, cx);
            window.focus(&editor.focus, cx);
            editor
        });
        editor.update(cx, |editor, _| editor.set_per_view_selection(true));
        cx.simulate_resize(size(px(675.), px(500.)));
        let draw = |cx: &mut gpui::VisualTestContext| {
            for _ in 0..3 {
                cx.draw(point(px(0.), px(0.)), size(px(675.), px(500.)), |_, _| {
                    editor.clone().into_any_element()
                });
            }
        };
        draw(cx);
        for (name, call) in [
            ("add_next_occurrence", CodeEditor::add_next_occurrence as fn(&mut CodeEditor, &mut Context<CodeEditor>)),
            ("add_previous_occurrence", CodeEditor::add_previous_occurrence),
            ("move_selection_to_next_find_match", CodeEditor::move_selection_to_next_find_match),
            ("move_selection_to_previous_find_match", CodeEditor::move_selection_to_previous_find_match),
        ] {
            editor.update(cx, |e, cx| e.edit(|b| b.select(0, 0), cx));
            draw(cx);
            editor.update(cx, call);
            draw(cx);
            assert_eq!(
                editor.read_with(cx, |e, _| e.view_selection()),
                0..3,
                "{name} must keep the word selection in a per-view editor"
            );
        }
    }

    #[gpui::test]
    fn double_click_selects_the_whitespace_and_punctuation_runs(
        cx: &mut gpui::TestAppContext,
    ) {
        use super::*;
        let window_size = size(px(675.), px(400.));
        let source = "alpha   ===== beta;\n    \nend";
        let (editor, cx) = click_test_editor(cx, "double-runs.txt", source, window_size);
        draw_click_test_editor(&editor, cx, window_size);
        let row = cx.debug_bounds("editor-row-0").expect("first row");
        let xs = [6usize, 10, 16].map(|index| {
            point(
                editor.read_with(&*cx, |editor, _| {
                    let painted = editor.painted.borrow();
                    let line = painted.get(&0).expect("first line");
                    line.origin.x + line.layout.unwrapped_layout.x_for_index(index)
                }),
                row.center().y,
            )
        });
        for (click, expected, label) in [
            (xs[0], 5..8, "whitespace run"),
            (xs[1], 8..13, "punctuation run"),
            (xs[2], 14..18, "word"),
        ] {
            cx.simulate_event(gpui::MouseDownEvent {
                button: MouseButton::Left,
                position: click,
                modifiers: Modifiers::default(),
                click_count: 2,
                first_mouse: false,
            });
            cx.simulate_mouse_up(click, MouseButton::Left, Modifiers::default());
            draw_click_test_editor(&editor, cx, window_size);
            editor.read_with(cx, |editor, _| {
                assert_eq!(
                    editor.read(|b| b.selection()),
                    Some(expected.clone()),
                    "double-click {label} must select its own run"
                );
            });
        }
        // A whitespace-only line selects its own run without spilling across
        // the surrounding newlines.
        let blank_row = cx.debug_bounds("editor-row-1").expect("whitespace line");
        let blank_x = editor.read_with(&*cx, |editor, _| {
            let painted = editor.painted.borrow();
            let line = painted.get(&1).expect("whitespace line");
            line.origin.x + line.layout.unwrapped_layout.x_for_index(2)
        });
        let click = point(blank_x, blank_row.center().y);
        cx.simulate_event(gpui::MouseDownEvent {
            button: MouseButton::Left,
            position: click,
            modifiers: Modifiers::default(),
            click_count: 2,
            first_mouse: false,
        });
        cx.simulate_mouse_up(click, MouseButton::Left, Modifiers::default());
        draw_click_test_editor(&editor, cx, window_size);
        editor.read_with(cx, |editor, _| {
            assert_eq!(
                editor.read(|b| b.selection()),
                Some(20..24),
                "a whitespace run stops at the line's newline"
            );
        });
    }
}
