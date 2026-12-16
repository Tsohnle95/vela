//! Document-word completion for the native source editor.
//!
//! This is a bounded LSP-style word provider: identifiers are collected from
//! the active buffer, ranked by prefix match, frequency and length, and the
//! current word range is replaced on acceptance. Script files add local member
//! completion (`this.`/object-literal keys) and language keywords.

use std::collections::HashMap;
use std::ops::Range;

pub(super) const MAX_COMPLETIONS: usize = 8;

/// One completion row. `insert` replaces the completion range and `caret` is
/// the byte offset inside `insert` where the caret lands afterwards. Flat
/// completions keep `insert == label` and put the caret at the end.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct CompletionItem {
    pub label: String,
    pub insert: String,
    pub caret: usize,
    /// True for an Emmet abbreviation suggestion: the label is the whole
    /// abbreviation and acceptance expands it instead of leaving the label.
    pub emmet: bool,
}

impl CompletionItem {
    fn flat(label: impl Into<String>) -> Self {
        let label = label.into();
        let caret = label.len();
        Self {
            insert: label.clone(),
            label,
            caret,
            emmet: false,
        }
    }

    fn snippet(label: impl Into<String>, insert: impl Into<String>, caret: usize) -> Self {
        let insert = insert.into();
        let caret = caret.min(insert.len());
        Self {
            label: label.into(),
            insert,
            caret,
            emmet: false,
        }
    }

    fn emmet(label: impl Into<String>, insert: impl Into<String>, caret: usize) -> Self {
        let mut item = Self::snippet(label, insert, caret);
        item.emmet = true;
        item
    }

    #[cfg(test)]
    pub(super) fn as_str(&self) -> &str {
        &self.label
    }
}

impl PartialEq<str> for CompletionItem {
    fn eq(&self, other: &str) -> bool {
        self.label == other
    }
}

/// A workspace file or directory offered inside path-bearing attribute values
/// and CSS `url(...)`. `rel` is relative to the workspace root with `/`
/// separators.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct WorkspacePath {
    pub rel: String,
    pub is_dir: bool,
}

impl WorkspacePath {
    pub(super) fn new(rel: impl Into<String>, is_dir: bool) -> Self {
        Self {
            rel: rel.into(),
            is_dir,
        }
    }
}

fn word_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

fn language_extra(rel: &str, ch: char) -> bool {
    let extension = rel.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    match extension.as_str() {
        "css" | "scss" | "less" => ch == '-' || (extension == "scss" && ch == '$') || (extension == "less" && ch == '@'),
        "html" | "htm" | "xml" => matches!(ch, '-' | ':' | '.'),
        _ => false,
    }
}

fn word_char_for(ch: char, rel: &str) -> bool {
    word_char(ch) || language_extra(rel, ch)
}

pub(super) fn word_range_at_lang(text: &str, caret: usize, rel: &str) -> Range<usize> {
    word_range_with(text, caret, |ch| word_char_for(ch, rel))
}

fn word_range_with(text: &str, caret: usize, word: impl Fn(char) -> bool) -> Range<usize> {
    let mut caret = caret.min(text.len());
    while caret > 0 && !text.is_char_boundary(caret) {
        caret -= 1;
    }
    let mut start = caret;
    while start > 0 {
        let ch = text[..start].chars().next_back().expect("non-empty prefix");
        if !word(ch) {
            break;
        }
        start -= ch.len_utf8();
    }
    let mut end = caret;
    while end < text.len() {
        let ch = text[end..].chars().next().expect("non-empty suffix");
        if !word(ch) {
            break;
        }
        end += ch.len_utf8();
    }
    start..end
}

/// Full identifier around the caret. The caret may be inside the word; the
/// returned range still covers the trailing characters so accepting a candidate
/// replaces the whole identifier rather than duplicating its suffix.
pub(super) fn word_range_at(text: &str, caret: usize) -> Range<usize> {
    word_range_with(text, caret, word_char)
}

/// Rank unique document identifiers for `prefix`. Starts-with matches outrank
/// contains matches; frequency, shorter labels and case-insensitive spelling
/// break ties. Numbers and one-character words are ignored.
#[cfg(test)]
pub(super) fn completions(text: &str, prefix: &str, limit: usize) -> Vec<String> {
    completions_with(text, prefix, limit, word_char)
}

#[cfg(test)]
pub(super) fn completions_lang(
    text: &str,
    prefix: &str,
    limit: usize,
    rel: &str,
) -> Vec<String> {
    completions_with(text, prefix, limit, |ch| word_char_for(ch, rel))
}

const CSS_PROPERTIES: &[&str] = &[
    "accent-color", "align-content", "align-items", "align-self", "all", "animation",
    "animation-delay", "animation-direction", "animation-duration", "animation-fill-mode",
    "animation-iteration-count", "animation-name", "animation-play-state",
    "animation-timing-function", "appearance", "aspect-ratio", "backdrop-filter",
    "backface-visibility", "background", "background-attachment", "background-clip",
    "background-color", "background-image", "background-origin", "background-position",
    "background-repeat", "background-size", "block-size", "border", "border-bottom",
    "border-bottom-color", "border-bottom-left-radius", "border-bottom-right-radius",
    "border-bottom-style", "border-bottom-width", "border-collapse", "border-color",
    "border-image", "border-left", "border-left-color", "border-left-style",
    "border-left-width", "border-radius", "border-right", "border-right-color",
    "border-right-style", "border-right-width", "border-spacing", "border-style",
    "border-top", "border-top-color", "border-top-left-radius",
    "border-top-right-radius", "border-top-style", "border-top-width", "border-width",
    "bottom", "box-shadow", "box-sizing", "break-after", "break-before", "break-inside",
    "caption-side", "caret-color", "clear", "clip", "clip-path", "color", "column-count",
    "column-gap", "column-rule", "column-rule-color", "column-rule-style",
    "column-rule-width", "column-span", "column-width", "columns", "contain", "content",
    "counter-increment", "counter-reset", "cursor", "direction", "display", "empty-cells",
    "filter", "flex", "flex-basis", "flex-direction", "flex-flow", "flex-grow",
    "flex-shrink", "flex-wrap", "float", "font", "font-family", "font-feature-settings",
    "font-kerning", "font-size", "font-stretch", "font-style", "font-variant",
    "font-weight", "gap", "grid", "grid-area", "grid-auto-columns", "grid-auto-flow",
    "grid-auto-rows", "grid-column", "grid-column-end", "grid-column-start", "grid-row",
    "grid-row-end", "grid-row-start", "grid-template", "grid-template-areas",
    "grid-template-columns", "grid-template-rows", "height", "hyphens", "inline-size",
    "inset", "inset-block", "inset-inline", "isolation", "justify-content",
    "justify-items", "justify-self", "left", "letter-spacing", "line-height",
    "list-style", "list-style-image", "list-style-position", "list-style-type", "margin",
    "margin-block", "margin-bottom", "margin-inline", "margin-left", "margin-right",
    "margin-top", "mask", "max-height", "max-width", "min-height", "min-width",
    "mix-blend-mode", "object-fit", "object-position", "opacity", "order", "outline",
    "outline-color", "outline-offset", "outline-style", "outline-width", "overflow",
    "overflow-wrap", "overflow-x", "overflow-y", "padding", "padding-block",
    "padding-bottom", "padding-inline", "padding-left", "padding-right", "padding-top",
    "perspective", "perspective-origin", "place-content", "place-items", "place-self",
    "pointer-events", "position", "quotes", "resize", "right", "rotate", "row-gap",
    "scale", "scroll-behavior", "scroll-margin", "scroll-padding", "scroll-snap-align",
    "scroll-snap-type", "table-layout", "text-align", "text-decoration",
    "text-decoration-color", "text-decoration-line", "text-decoration-style",
    "text-indent", "text-overflow", "text-rendering", "text-shadow", "text-transform",
    "top", "touch-action", "transform", "transform-origin", "transform-style",
    "transition", "transition-delay", "transition-duration", "transition-property",
    "transition-timing-function", "translate", "unicode-bidi", "user-select",
    "vertical-align", "visibility", "white-space", "width", "will-change", "word-break",
    "word-spacing", "word-wrap", "writing-mode", "z-index",
];

const CSS_AT_RULES: &[&str] = &[
    "charset", "container", "counter-style", "font-face", "font-feature-values",
    "import", "keyframes", "layer", "media", "namespace", "page", "property", "scope",
    "starting-style", "supports", "viewport",
];

const CSS_MATH_FUNCTIONS: &[&str] = &[
    "var(", "calc(", "min(", "max(", "clamp(", "env(", "attr(", "minmax(", "repeat(",
    "fit-content(",
];

const CSS_COLOR_FUNCTIONS: &[&str] = &[
    "var(", "calc(", "env(", "rgb(", "rgba(", "hsl(", "hsla(", "hwb(", "lab(", "lch(",
    "oklab(", "oklch(", "color(", "color-mix(",
];

const CSS_IMAGE_FUNCTIONS: &[&str] = &[
    "var(", "url(", "image-set(", "cross-fade(", "element(", "paint(",
    "linear-gradient(", "radial-gradient(", "conic-gradient(",
    "repeating-linear-gradient(", "repeating-radial-gradient(",
    "repeating-conic-gradient(", "counter(", "counters(",
];

const CSS_FILTER_FUNCTIONS: &[&str] = &[
    "var(", "blur(", "brightness(", "contrast(", "drop-shadow(", "grayscale(",
    "hue-rotate(", "invert(", "opacity(", "saturate(", "sepia(",
];

const CSS_TRANSFORM_FUNCTIONS: &[&str] = &[
    "var(", "matrix(", "matrix3d(", "perspective(", "rotate(", "rotate3d(", "scale(",
    "scale3d(", "skew(", "translate(", "translate3d(",
];

const CSS_EASING_FUNCTIONS: &[&str] = &[
    "var(", "cubic-bezier(", "steps(", "linear(",
];

const CSS_MEDIA_FEATURES: &[&str] = &[
    "width", "min-width", "max-width", "height", "min-height", "max-height",
    "aspect-ratio", "min-aspect-ratio", "max-aspect-ratio", "orientation",
    "resolution", "min-resolution", "max-resolution", "color", "color-gamut",
    "hover", "any-hover", "pointer", "any-pointer", "prefers-color-scheme",
    "prefers-reduced-motion", "prefers-contrast", "forced-colors", "display-mode",
    "scripting", "update", "overflow-block", "overflow-inline", "grid", "monochrome",
    "scan",
];

fn media_feature_values(feature: &str) -> &'static [&'static str] {
    match feature.trim().to_ascii_lowercase().as_str() {
        "orientation" => &["portrait", "landscape"],
        "hover" | "any-hover" => &["none", "hover"],
        "pointer" | "any-pointer" => &["none", "coarse", "fine"],
        "prefers-color-scheme" => &["light", "dark"],
        "prefers-reduced-motion" => &["no-preference", "reduce"],
        "prefers-contrast" => &["no-preference", "more", "less", "custom"],
        "forced-colors" => &["none", "active"],
        "display-mode" => &[
            "browser",
            "fullscreen",
            "standalone",
            "minimal-ui",
            "picture-in-picture",
        ],
        "scripting" => &["none", "initial-only", "enabled"],
        "update" => &["none", "slow", "fast"],
        "overflow-block" => &["none", "scroll", "paged"],
        "overflow-inline" => &["none", "scroll"],
        "color-gamut" => &["srgb", "p3", "rec2020"],
        "scan" => &["interlace", "progressive"],
        "grid" => &["0", "1"],
        _ => &[],
    }
}

fn css_conditional_candidates(before: &str) -> Option<Vec<String>> {
    if let Some(start) = before.rfind("@media")
        && !before[start..].contains('{')
        && let Some(open) = before[start..].rfind('(')
    {
        let segment = &before[start + open + 1..];
        if segment.contains(')') {
            return None;
        }
        if let Some(colon) = segment.rfind(':') {
            return Some(
                media_feature_values(segment[..colon].trim())
                    .iter()
                    .map(|item| (*item).to_owned())
                    .collect(),
            );
        }
        return Some(
            CSS_MEDIA_FEATURES
                .iter()
                .map(|item| (*item).to_owned())
                .collect(),
        );
    }
    if let Some(start) = before.rfind("@supports")
        && !before[start..].contains('{')
        && let Some(open) = before[start..].rfind('(')
    {
        let segment = &before[start + open + 1..];
        if segment.contains(')') {
            return None;
        }
        if let Some(colon) = segment.rfind(':') {
            let property = segment[..colon].trim();
            let specific = css_property_values(property);
            let functions = css_property_functions(property);
            return Some(if specific.is_empty() {
                functions
                    .iter()
                    .chain(CSS_VALUES.iter())
                    .map(|item| (*item).to_owned())
                    .collect()
            } else {
                specific
                    .iter()
                    .chain(functions.iter())
                    .map(|item| (*item).to_owned())
                    .collect()
            });
        }
        return Some(
            CSS_PROPERTIES
                .iter()
                .map(|item| (*item).to_owned())
                .collect(),
        );
    }
    None
}

fn css_custom_properties(text: &str) -> Vec<String> {
    let masked = crate::object_keys::mask_strings(&crate::semantic::mask_comments(text));
    let mut seen = std::collections::HashSet::new();
    let mut found = Vec::new();
    let mut index = 0usize;
    while let Some(offset) = masked[index..].find("--") {
        let start = index + offset;
        let boundary = masked[..start]
            .chars()
            .next_back()
            .is_none_or(|ch| !(ch.is_alphanumeric() || matches!(ch, '_' | '-')));
        let mut end = start + 2;
        while end < masked.len() {
            let ch = masked[end..].chars().next().unwrap_or('\0');
            if ch.is_alphanumeric() || matches!(ch, '_' | '-') {
                end += ch.len_utf8();
            } else {
                break;
            }
        }
        let name = &masked[start..end];
        if boundary
            && end > start + 2
            && masked[end..].trim_start().starts_with(':')
            && seen.insert(name.to_ascii_lowercase())
        {
            found.push(name.to_owned());
        }
        index = end.max(start + 2);
    }
    found
}

fn css_property_functions(property: &str) -> &'static [&'static str] {
    match property.to_ascii_lowercase().as_str() {
        "color" | "background-color" | "border-color" | "border-top-color"
        | "border-right-color" | "border-bottom-color" | "border-left-color"
        | "outline-color" | "text-decoration-color" | "caret-color" | "fill" | "stroke" => {
            CSS_COLOR_FUNCTIONS
        }
        "background" | "background-image" | "border-image" | "content" | "cursor"
        | "list-style-image" | "mask" => CSS_IMAGE_FUNCTIONS,
        "filter" | "backdrop-filter" => CSS_FILTER_FUNCTIONS,
        "transform" | "translate" | "scale" | "rotate" => CSS_TRANSFORM_FUNCTIONS,
        "animation-timing-function" | "transition-timing-function" => CSS_EASING_FUNCTIONS,
        _ => CSS_MATH_FUNCTIONS,
    }
}

const CSS_VALUES: &[&str] = &[
    "absolute", "all", "auto", "baseline", "block", "block-end", "block-start", "bold",
    "border-box", "both", "bottom", "break-word", "center", "clip", "collapse",
    "column", "column-reverse", "contain", "content-box", "cover", "crisp-edges",
    "currentColor", "dashed", "default", "disc", "dotted", "double", "ease", "ease-in",
    "ease-in-out", "ease-out", "end", "fill", "fixed", "flex", "flex-end", "flex-start",
    "grid", "groove", "hidden", "inherit", "initial", "inline", "inline-block",
    "inline-flex", "inline-grid", "inset", "italic", "justify", "left", "line-through",
    "linear", "lowercase", "max-content", "min-content", "none", "normal", "no-repeat",
    "nowrap", "oblique", "outset", "overlay", "pointer", "relative", "repeat",
    "repeat-x", "repeat-y", "reverse", "ridge", "right", "row", "row-reverse",
    "scale-down", "scroll", "solid", "space-around", "space-between", "space-evenly",
    "static", "sticky", "stretch", "text", "transparent", "underline", "unset",
    "uppercase", "visible", "wrap", "wrap-reverse",
];

fn css_property_values(property: &str) -> &'static [&'static str] {
    match property.to_ascii_lowercase().as_str() {
        "align-content" | "justify-content" => &[
            "normal", "start", "end", "left", "right", "center", "flex-start",
            "flex-end", "space-between", "space-around", "space-evenly", "stretch",
        ],
        "align-items" | "align-self" | "justify-items" | "justify-self" => &[
            "auto", "normal", "stretch", "start", "end", "center", "baseline",
            "flex-start", "flex-end", "self-start", "self-end",
        ],
        "animation-direction" => &["normal", "reverse", "alternate", "alternate-reverse"],
        "animation-fill-mode" => &["none", "forwards", "backwards", "both"],
        "background-repeat" => &["repeat", "repeat-x", "repeat-y", "no-repeat", "space", "round"],
        "background-size" => &["auto", "cover", "contain"],
        "border-style" | "border-top-style" | "border-right-style"
        | "border-bottom-style" | "border-left-style" | "outline-style" => &[
            "none", "hidden", "solid", "dashed", "dotted", "double", "groove", "ridge",
            "inset", "outset",
        ],
        "box-sizing" => &["content-box", "border-box"],
        "cursor" => &[
            "auto", "default", "pointer", "text", "move", "not-allowed", "wait", "help",
            "crosshair", "grab", "grabbing", "zoom-in", "zoom-out", "col-resize",
            "row-resize", "n-resize", "e-resize", "s-resize", "w-resize",
        ],
        "display" => &[
            "block", "inline", "inline-block", "flex", "inline-flex", "grid",
            "inline-grid", "none", "contents", "flow-root", "table", "table-cell",
            "table-row", "list-item",
        ],
        "flex-direction" => &["row", "row-reverse", "column", "column-reverse"],
        "flex-wrap" => &["nowrap", "wrap", "wrap-reverse"],
        "font-style" => &["normal", "italic", "oblique"],
        "font-weight" => &[
            "normal", "bold", "bolder", "lighter", "100", "200", "300", "400", "500",
            "600", "700", "800", "900",
        ],
        "grid-auto-flow" => &["row", "column", "dense", "row dense", "column dense"],
        "list-style" | "list-style-type" => &[
            "none", "disc", "circle", "square", "decimal", "lower-alpha", "upper-alpha",
            "lower-roman", "upper-roman", "lower-greek", "decimal-leading-zero",
        ],
        "mix-blend-mode" => &[
            "normal", "multiply", "screen", "overlay", "darken", "lighten",
            "color-dodge", "color-burn", "hard-light", "soft-light", "difference",
            "exclusion", "hue", "saturation", "color", "luminosity",
        ],
        "object-fit" => &["fill", "contain", "cover", "none", "scale-down"],
        "overflow" | "overflow-x" | "overflow-y" => &[
            "visible", "hidden", "clip", "scroll", "auto",
        ],
        "pointer-events" => &["auto", "none"],
        "position" => &["static", "relative", "absolute", "fixed", "sticky"],
        "resize" => &["none", "both", "horizontal", "vertical"],
        "text-align" => &["left", "right", "center", "justify", "start", "end"],
        "text-decoration" | "text-decoration-line" => &[
            "none", "underline", "overline", "line-through", "underline overline",
            "underline line-through",
        ],
        "text-transform" => &["none", "capitalize", "uppercase", "lowercase", "full-width"],
        "transition-timing-function" => &[
            "ease", "linear", "ease-in", "ease-out", "ease-in-out", "step-start",
            "step-end",
        ],
        "user-select" => &["auto", "text", "none", "contain", "all"],
        "visibility" => &["visible", "hidden", "collapse"],
        "white-space" => &[
            "normal", "nowrap", "pre", "pre-wrap", "pre-line", "break-spaces",
        ],
        "word-break" => &["normal", "break-all", "keep-all", "break-word"],
        "writing-mode" => &["horizontal-tb", "vertical-rl", "vertical-lr"],
        _ => &[],
    }
}

const HTML_TAGS: &[&str] = &[
    "a", "abbr", "address", "article", "aside", "audio", "b", "blockquote", "body", "br",
    "button", "canvas", "caption", "code", "col", "colgroup", "datalist", "dd", "del",
    "details", "dfn", "div", "dialog", "dl", "dt", "em", "embed", "fieldset",
    "figcaption", "figure", "footer", "form", "h1", "h2", "h3", "h4", "h5", "h6",
    "head", "header", "html", "i", "iframe", "img", "input", "ins", "kbd", "label",
    "legend", "li", "link", "main", "map", "mark", "menu", "meta", "meter", "nav",
    "noscript", "object", "ol", "optgroup", "option", "output", "p", "picture", "pre",
    "progress", "q", "rp", "rt", "ruby", "s", "samp", "script", "section", "select",
    "small", "source", "span", "strong", "style", "sub", "summary", "sup", "svg",
    "table", "tbody", "td", "template", "textarea", "tfoot", "th", "thead", "time",
    "title", "tr", "track", "u", "ul", "var", "video", "wbr",
];

// Common attributes first so an empty prefix inside a tag (`<link `) surfaces
// the ones authors reach for before the long tail of element-specific ones.
const HTML_ATTRIBUTES: &[&str] = &[
    "class", "id", "style", "href", "src", "rel", "type", "media", "alt", "title",
    "width", "height", "name", "value", "target", "placeholder", "action", "method",
    "preload", "crossorigin", "loading", "srcset", "sizes", "integrity",
    "referrerpolicy", "hreflang", "as", "accept", "aria-hidden", "aria-label",
    "autocomplete", "autofocus", "checked", "cols", "colspan", "content", "controls",
    "datetime", "decoding", "default", "dir", "disabled", "download", "draggable",
    "enctype", "for", "form", "headers", "hidden", "ismap", "lang", "loop", "max",
    "maxlength", "min", "multiple", "muted", "novalidate", "pattern", "poster",
    "readonly", "required", "role", "rows", "rowspan", "scope", "selected", "size",
    "spellcheck", "step", "tabindex", "usemap", "wrap",
];

const HTML_VOID_TAGS: &[&str] = &[
    "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "param",
    "source", "track", "wbr",
];

fn html_tag_name(content: &str) -> Option<&str> {
    let content = content.trim_start_matches('/').trim_start();
    let name = content
        .split(|ch: char| ch.is_whitespace() || matches!(ch, '/' | '>'))
        .next()?;
    (!name.is_empty()).then_some(name)
}

fn html_unclosed_tag(text: &str) -> Option<String> {
    let mut stack = Vec::<String>::new();
    let mut index = 0usize;
    while let Some(offset) = text[index..].find('<') {
        let start = index + offset;
        if text[start..].starts_with("<!--") {
            let Some(close) = text[start + 4..].find("-->") else {
                break;
            };
            index = start + 4 + close + 3;
            continue;
        }
        let Some(close) = text[start..].find('>') else {
            break;
        };
        let end = start + close;
        let content = &text[start + 1..end];
        if content.starts_with(['!', '?']) {
            index = end + 1;
            continue;
        }
        if content.starts_with('/') {
            let Some(name) = html_tag_name(content) else {
                index = end + 1;
                continue;
            };
            let name = name.to_ascii_lowercase();
            if let Some(position) = stack.iter().rposition(|tag| *tag == name) {
                stack.truncate(position);
            }
        } else if !content.ends_with('/')
            && let Some(name) = html_tag_name(content)
        {
            let name = name.to_ascii_lowercase();
            if !HTML_VOID_TAGS.contains(&name.as_str()) {
                stack.push(name);
            }
        }
        index = end + 1;
    }
    stack.pop()
}

/// True when `caret` sits in a start tag whose `>` has not been typed yet, so
/// a space should offer attributes. Closing tags, declarations, prose text
/// after a closed tag, and HTML comments are not start tags.
/// Extensions where an inline HTML tag is legitimate content: markup files and
/// Markdown (inline HTML / MDX). Dictionary words must not win inside `<tag`.
fn tag_completion_language(extension: &str) -> bool {
    matches!(
        extension,
        "html" | "htm" | "xml" | "md" | "markdown" | "mdx"
    )
}

/// True when the caret is typing a start tag's name or attributes, so only tag
/// and attribute completions apply (never document words).
fn in_html_tag_context(text: &str, caret: usize, extension: &str) -> bool {
    tag_completion_language(extension) && html_caret_inside_tag(text, caret)
}

/// Where a caret sits within an unclosed start tag: between the element name
/// and any attribute value, so an element or attribute name can be completed
/// here. The exact label is still useful (accepting it inserts `></tag>` or
/// `=""`), unlike a word already typed in prose.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct HtmlTagCaret {
    /// The current token is a non-empty attribute name preceded by
    /// whitespace, so `=` typed here finishes that name.
    pub attribute_name: bool,
}

/// `Some` when the caret is inside an unclosed start tag and not inside a
/// quoted or unquoted attribute value; `None` in prose, comments, closing
/// tags, and values. Shared by completion filtering and HTML pair typing.
pub(super) fn html_tag_caret(text: &str, caret: usize) -> Option<HtmlTagCaret> {
    let caret = caret.min(text.len());
    if !html_caret_inside_tag(text, caret) {
        return None;
    }
    let before = &text[..caret];
    let tag = before.rfind('<')?;
    let content = &before[tag + 1..];
    let mut quote = None;
    let mut token_start = 0;
    for (index, ch) in content.char_indices() {
        match quote {
            Some(open) => {
                if ch == open {
                    quote = None;
                }
            }
            None if ch == '"' || ch == '\'' => quote = Some(ch),
            None if ch.is_whitespace() => token_start = index + ch.len_utf8(),
            None => {}
        }
    }
    if quote.is_some() {
        return None;
    }
    let token = &content[token_start..];
    if token.contains('=') {
        return None;
    }
    Some(HtmlTagCaret {
        attribute_name: token_start > 0 && !token.is_empty(),
    })
}

/// Extension-gated [`html_tag_caret`]: only markup and Markdown inline HTML
/// keep the fully typed element/attribute item in the popup.
pub(super) fn in_html_name_context(text: &str, caret: usize, rel: &str) -> bool {
    let extension = rel.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    in_html_tag_context(text, caret, &extension) && html_tag_caret(text, caret).is_some()
}

pub(super) fn html_caret_inside_tag(text: &str, caret: usize) -> bool {
    let caret = caret.min(text.len());
    let before = &text[..caret];
    let Some(tag) = before.rfind('<') else {
        return false;
    };
    if before[tag..].contains('>') {
        return false;
    }
    if before[..tag]
        .rfind("<!--")
        .is_some_and(|open| !before[open..].contains("-->"))
    {
        return false;
    }
    let raw = &before[tag + 1..];
    if raw.starts_with(['/', '!', '?']) {
        return false;
    }
    html_tag_name(raw)
        .is_some_and(|name| name.chars().next().is_some_and(|ch| ch.is_ascii_alphabetic()))
}

/// True when the caret is inside an open HTML comment.
fn html_comment_at(text: &str, caret: usize) -> bool {
    let before = &text[..caret.min(text.len())];
    before
        .rfind("<!--")
        .is_some_and(|open| !before[open + 4..].contains("-->"))
}

/// True inside an unclosed doctype/processing-instruction declaration, which
/// is not a tag name and must not receive an Emmet suggestion.
fn html_declaration_at(text: &str, caret: usize) -> bool {
    let before = &text[..caret.min(text.len())];
    let Some(open) = before.rfind('<') else {
        return false;
    };
    let rest = &before[open + 1..];
    rest.starts_with(['!', '?']) && !rest.contains('>')
}

/// True while caret is inside an HTML script element body, where an HTML
/// abbreviation is not valid.
pub(super) fn inside_script_tag(text: &str, caret: usize) -> bool {
    let before = &text[..caret.min(text.len())];
    let Some(open) = before.rfind("<script") else {
        return false;
    };
    before.rfind("</script>").is_none_or(|close| close < open)
}

/// True when the last significant character before the caret was blanked by
/// the shared comment masker (CSS block comments and SCSS/Less line comments).
fn css_comment_at(text: &str, caret: usize) -> bool {
    let caret = caret.min(text.len());
    let Some((last_index, _)) = text[..caret]
        .char_indices()
        .rev()
        .find(|(_, ch)| !ch.is_whitespace())
    else {
        return false;
    };
    let masked = crate::semantic::mask_comments(text);
    masked[last_index..]
        .chars()
        .next()
        .is_some_and(char::is_whitespace)
}

/// True when the caret types a CSS declaration's property name: inside a rule
/// block and before the declaration's colon. Selectors, declaration values,
/// at-rules and conditional queries keep their existing semantic completion.
fn css_declaration_name_context(text: &str, caret: usize) -> bool {
    let before = &text[..caret.min(text.len())];
    let statement = before
        .rsplit([';', '{', '}'])
        .next()
        .unwrap_or_default()
        .trim_start();
    if statement.starts_with('@') || css_conditional_candidates(before).is_some() {
        return false;
    }
    let open = before.rfind('{').map_or(0, |index| index + 1);
    let close = before.rfind('}').map_or(0, |index| index + 1);
    if open <= close {
        return false;
    }
    let colon = before.rfind(':').map_or(0, |index| index + 1);
    let semicolon = before.rfind(';').map_or(0, |index| index + 1);
    !(colon > semicolon && colon > open)
}

struct EmmetCandidate {
    range: Range<usize>,
    item: CompletionItem,
}

fn push_candidate_start(starts: &mut Vec<usize>, line_len: usize, start: usize) {
    if start <= line_len && !starts.contains(&start) {
        starts.push(start);
    }
}

/// An Emmet abbreviation suggestion at caret, when this document context is
/// eligible and the abbreviation expands. The range always covers the whole
/// abbreviation (including punctuation such as '!', '>' and '%').
fn emmet_candidate(text: &str, caret: usize, rel: &str) -> Option<EmmetCandidate> {
    let caret = caret.min(text.len());
    if !text.is_char_boundary(caret) {
        return None;
    }
    let language = crate::emmet::language_for_path(rel);
    match language {
        "html" => {
            if html_caret_inside_tag(text, caret)
                || html_comment_at(text, caret)
                || html_declaration_at(text, caret)
                || inside_script_tag(text, caret)
            {
                return None;
            }
        }
        "css" | "scss" | "sass" | "less" => {
            if css_comment_at(text, caret) || !css_declaration_name_context(text, caret) {
                return None;
            }
        }
        _ => return None,
    }
    let line_start = text[..caret].rfind('\n').map_or(0, |index| index + 1);
    let line_before = &text[line_start..caret];
    let raw_start = crate::emmet::emmet_abbreviation_start(line_before);
    let mut starts = Vec::new();
    push_candidate_start(&mut starts, line_before.len(), raw_start);
    if language == "html" {
        // A completed tag is not part of the abbreviation: '<div>p' and
        // '<div class="x">p' suggest 'p', not 'div>p' or '>p'.
        let after_tag = raw_start > 0 && line_before[..raw_start].ends_with('<');
        if after_tag {
            starts.clear();
            if let Some(close) = line_before[raw_start..].find('>') {
                push_candidate_start(&mut starts, line_before.len(), raw_start + close + 1);
            }
        }
        for (index, ch) in line_before[raw_start..].char_indices() {
            if ch == '>' {
                push_candidate_start(&mut starts, line_before.len(), raw_start + index + 1);
            }
        }
    }
    for start in starts {
        let before_caret = &line_before[start..];
        let Some(expansion) = crate::emmet::emmet_expansion_at(before_caret, language) else {
            continue;
        };
        let range_start = line_start + start + expansion.start;
        if range_start >= caret {
            continue;
        }
        let insertion = crate::emmet::emmet_insertion(&expansion.snippet);
        return Some(EmmetCandidate {
            range: range_start..caret,
            item: CompletionItem::emmet(expansion.abbr, insertion.text, insertion.caret),
        });
    }
    None
}

/// True when an Emmet suggestion is offered at the caret. Shared by the popup
/// provider and the quick-suggestion trigger so both agree on eligible
/// characters and contexts.
pub(super) fn emmet_suggestion_at(text: &str, caret: usize, rel: &str) -> bool {
    emmet_candidate(text, caret, rel).is_some()
}

fn html_void_attributes(name: &str) -> &'static [&'static str] {
    match name.to_ascii_lowercase().as_str() {
        "area" => &["href", "alt"],
        "base" => &["href"],
        "col" => &["span"],
        "embed" => &["src", "type"],
        "img" => &["src", "alt"],
        "input" => &["type", "name"],
        "link" => &["href", "rel"],
        "meta" => &["name", "content"],
        "param" => &["name", "value"],
        "source" => &["src", "type"],
        "track" => &["src", "kind"],
        _ => &[],
    }
}

/// Tag-name completion: void elements carry their common attributes as empty
/// quoted values with the caret in the first value; containers get an empty
/// body with the caret between the tags.
fn html_tag_item(name: &str) -> CompletionItem {
    if HTML_VOID_TAGS
        .iter()
        .any(|void| void.eq_ignore_ascii_case(name))
    {
        let mut insert = String::from(name);
        let mut caret = None;
        for attribute in html_void_attributes(name) {
            insert.push(' ');
            insert.push_str(attribute);
            insert.push('=');
            insert.push('"');
            if caret.is_none() {
                caret = Some(insert.len());
            }
            insert.push('"');
        }
        insert.push('>');
        let caret = caret.unwrap_or(insert.len());
        return CompletionItem::snippet(name, insert, caret);
    }
    CompletionItem::snippet(name, format!("{name}></{name}>"), name.len() + 1)
}

fn html_attribute_item(name: &str) -> CompletionItem {
    let insert = format!("{name}=\"\"");
    CompletionItem::snippet(name, insert, name.len() + 2)
}

fn path_attribute(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "src"
            | "href"
            | "srcset"
            | "poster"
            | "action"
            | "formaction"
            | "cite"
            | "data"
            | "background"
    )
}

/// Start of the path value prefix currently being typed, when the caret is in
/// a path-bearing HTML attribute value or a CSS `url(...)`.
fn path_value_start(text: &str, caret: usize, rel: &str) -> Option<usize> {
    let caret = caret.min(text.len());
    let before = &text[..caret];
    let extension = rel.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    match extension.as_str() {
        "html" | "htm" | "xml" => {
            let tag = before.rfind('<')?;
            if before[tag..].contains('>') {
                return None;
            }
            let content = &before[tag + 1..];
            let attribute = html_attribute_value_context(content)?;
            if !path_attribute(attribute) {
                return None;
            }
            let equals = content.rfind('=')?;
            let after = &content[equals + 1..];
            let mut value = if after.starts_with('"') || after.starts_with('\'') {
                equals + 2
            } else {
                equals + 1
            };
            if attribute.eq_ignore_ascii_case("srcset")
                && let Some(comma) = content[value..].rfind(',')
            {
                value += comma + 1;
                while let Some(ch) = content[value..].chars().next() {
                    if !ch.is_whitespace() {
                        break;
                    }
                    value += ch.len_utf8();
                }
            }
            Some(tag + 1 + value)
        }
        "css" | "scss" | "less" => {
            let open = before.to_ascii_lowercase().rfind("url(")?;
            if before[open + 4..].contains(')') {
                return None;
            }
            let mut start = open + 4;
            if before[start..].starts_with(['"', '\'']) {
                start += 1;
            }
            while let Some(ch) = before[start..].chars().next() {
                if !ch.is_whitespace() {
                    break;
                }
                start += ch.len_utf8();
            }
            Some(start)
        }
        _ => None,
    }
}

/// Completion range for the current context: the typed path value prefix when
/// the caret is in a path value, an eligible Emmet abbreviation, otherwise the
/// language word range.
pub(super) fn completion_range_at(text: &str, caret: usize, rel: &str) -> Range<usize> {
    let caret = caret.min(text.len());
    path_value_start(text, caret, rel).map_or_else(
        || {
            emmet_candidate(text, caret, rel).map_or_else(
                || word_range_at_lang(text, caret, rel),
                |candidate| candidate.range,
            )
        },
        |start| start..caret,
    )
}

fn relative_workspace_path(doc_dir: &str, target: &str, is_dir: bool) -> Option<String> {
    let target = target.trim_matches('/');
    if target.is_empty() {
        return None;
    }
    let document = doc_dir
        .split('/')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>();
    let target_parts = target
        .split('/')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>();
    let common = document
        .iter()
        .zip(&target_parts)
        .take_while(|(left, right)| left == right)
        .count();
    if common == document.len() && common == target_parts.len() {
        return None;
    }
    let mut relative = "../".repeat(document.len() - common);
    let rest = target_parts[common..].join("/");
    if rest.is_empty() {
        return is_dir.then_some(relative);
    }
    relative.push_str(&rest);
    if is_dir {
        relative.push('/');
    }
    Some(relative)
}

fn path_candidates(
    paths: &[WorkspacePath],
    doc_rel: &str,
    prefix: &str,
    limit: usize,
) -> Vec<CompletionItem> {
    let doc_dir = doc_rel.rsplit_once('/').map_or("", |(dir, _)| dir);
    let prefix_lower = prefix.to_lowercase();
    let mut candidates = paths
        .iter()
        .filter(|path| path.rel != doc_rel)
        .filter_map(|path| {
            let relative = relative_workspace_path(doc_dir, &path.rel, path.is_dir)?;
            let lower = relative.to_lowercase();
            let suffix = lower.strip_prefix("../").unwrap_or(&lower);
            (lower.starts_with(&prefix_lower)
                || (!prefix_lower.starts_with('.') && suffix.starts_with(&prefix_lower)))
            .then_some((path.is_dir, relative))
        })
        .collect::<Vec<_>>();
    candidates.sort_by(|left, right| {
        right
            .0
            .cmp(&left.0)
            .then_with(|| left.1.to_lowercase().cmp(&right.1.to_lowercase()))
            .then_with(|| left.1.cmp(&right.1))
    });
    candidates
        .into_iter()
        .take(limit)
        .map(|(_, relative)| CompletionItem::flat(relative))
        .collect()
}

fn html_semantic_items(text: &str, caret: usize) -> Vec<CompletionItem> {
    let caret = caret.min(text.len());
    let before = &text[..caret];
    let Some(tag) = before.rfind('<') else {
        return Vec::new();
    };
    if before[tag..].contains('>') {
        if !before.ends_with('>') {
            return Vec::new();
        }
        let content = &before[tag + 1..before.len() - 1];
        if content.starts_with(['/', '!', '?']) || content.ends_with('/') {
            return Vec::new();
        }
        let Some(name) = html_tag_name(content) else {
            return Vec::new();
        };
        if HTML_VOID_TAGS
            .iter()
            .any(|void| void.eq_ignore_ascii_case(name))
        {
            return Vec::new();
        }
        return vec![CompletionItem::flat(format!("</{name}>"))];
    }
    let raw = &before[tag + 1..];
    if raw.starts_with('/') && !raw.contains('>') {
        if let Some(unclosed) = html_unclosed_tag(&before[..tag]) {
            return vec![CompletionItem::flat(format!("{unclosed}>"))];
        }
        return HTML_TAGS
            .iter()
            .map(|item| CompletionItem::flat(format!("{item}>")))
            .collect();
    }
    let content = raw.trim_start_matches('/');
    if let Some(attribute) = html_attribute_value_context(content) {
        return html_attribute_values(attribute)
            .iter()
            .map(|item| CompletionItem::flat(*item))
            .collect();
    }
    if content.chars().any(char::is_whitespace) {
        return HTML_ATTRIBUTES.iter().map(|item| html_attribute_item(item)).collect();
    }
    HTML_TAGS.iter().map(|item| html_tag_item(item)).collect()
}

fn html_attribute_values(attribute: &str) -> &'static [&'static str] {
    match attribute.to_ascii_lowercase().as_str() {
        "autocomplete" => &[
            "off", "on", "name", "email", "username", "new-password", "current-password",
            "one-time-code", "organization", "street-address", "address-line1",
            "address-line2", "address-level1", "address-level2", "postal-code",
            "country", "cc-name", "cc-number", "cc-exp", "cc-csc", "bday", "tel",
            "url", "photo",
        ],
        "contenteditable" => &["true", "false", "plaintext-only"],
        "crossorigin" => &["anonymous", "use-credentials"],
        "decoding" => &["sync", "async", "auto"],
        "dir" => &["ltr", "rtl", "auto"],
        "draggable" => &["true", "false"],
        "enctype" => &[
            "application/x-www-form-urlencoded",
            "multipart/form-data",
            "text/plain",
        ],
        "inputmode" => &["none", "text", "decimal", "numeric", "tel", "search", "email", "url"],
        "loading" => &["eager", "lazy"],
        "method" => &["get", "post", "dialog"],
        "rel" => &[
            "stylesheet", "preload", "icon", "noopener", "noreferrer", "canonical",
            "alternate", "author", "bookmark", "external", "help", "license", "manifest",
            "modulepreload", "next", "nofollow", "opener", "pingback", "preconnect",
            "prefetch", "prerender", "prev", "search", "tag",
        ],
        "scope" => &["row", "col", "rowgroup", "colgroup"],
        "shape" => &["rect", "circle", "poly", "default"],
        "spellcheck" => &["true", "false"],
        "target" => &["_self", "_blank", "_parent", "_top"],
        "translate" => &["yes", "no"],
        "type" => &[
            "button", "checkbox", "color", "date", "datetime-local", "email", "file",
            "hidden", "image", "month", "number", "password", "radio", "range", "reset",
            "search", "submit", "tel", "text", "time", "url", "week",
        ],
        "wrap" => &["soft", "hard"],
        _ => &[],
    }
}

fn html_attribute_value_context(content: &str) -> Option<&str> {
    let equals = content.rfind('=')?;
    let after = &content[equals + 1..];
    let inside = if let Some(rest) = after.strip_prefix('"') {
        !rest.contains('"')
    } else if let Some(rest) = after.strip_prefix('\'') {
        !rest.contains('\'')
    } else {
        !after.chars().any(char::is_whitespace)
    };
    if !inside {
        return None;
    }
    let before = content[..equals].trim_end();
    let attribute = before
        .rsplit(|ch: char| ch.is_whitespace() || ch == '<')
        .next()
        .unwrap_or_default();
    (!attribute.is_empty()).then_some(attribute)
}

const JS_KEYWORDS: &[&str] = &[
    "async", "await", "break", "case", "catch", "class", "const", "continue", "debugger",
    "default", "delete", "do", "else", "export", "extends", "false", "finally", "for",
    "from", "function", "if", "import", "in", "instanceof", "let", "new", "null", "of",
    "return", "static", "super", "switch", "this", "throw", "true", "try", "typeof",
    "undefined", "var", "void", "while", "yield",
];

const TS_KEYWORDS: &[&str] = &[
    "abstract", "any", "as", "asserts", "bigint", "boolean", "declare", "enum",
    "implements", "infer", "interface", "is", "keyof", "never", "number", "object",
    "override", "private", "protected", "public", "readonly", "satisfies", "string",
    "symbol", "type", "unique", "unknown",
];

fn script_extension(rel: &str) -> Option<&str> {
    let extension = rel.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    match extension.as_str() {
        "js" | "mjs" | "cjs" | "jsx" => Some("js"),
        "ts" | "tsx" | "mts" | "cts" => Some("ts"),
        _ => None,
    }
}

/// Keywords rank after document words so locals keep the top of the popup.
fn keyword_candidates(rel: &str) -> Vec<String> {
    match script_extension(rel) {
        Some("js") => JS_KEYWORDS.iter().map(|item| (*item).to_owned()).collect(),
        Some("ts") => JS_KEYWORDS
            .iter()
            .chain(TS_KEYWORDS.iter())
            .map(|item| (*item).to_owned())
            .collect(),
        _ => Vec::new(),
    }
}

/// Members after `this.` (class members declared above the caret) and after a
/// local object-literal binding. Type-checked member lists stay out of scope.
fn member_candidates(text: &str, caret: usize, rel: &str) -> Vec<String> {
    if script_extension(rel).is_none() {
        return Vec::new();
    }
    let caret = caret.min(text.len());
    let before = text[..caret].trim_end();
    let Some(head) = before.strip_suffix('.') else {
        return Vec::new();
    };
    let start = head
        .rfind(|ch: char| !(ch.is_alphanumeric() || ch == '_' || ch == '$' || ch == '#'))
        .map_or(0, |index| index + 1);
    let ident = &head[start..];
    if ident.is_empty() {
        return Vec::new();
    }
    if ident == "this" {
        return class_members(head);
    }
    object_literal_keys(text, head, ident)
}

fn class_members(prefix: &str) -> Vec<String> {
    let Some(class_at) = prefix.rfind("class ") else {
        return Vec::new();
    };
    let Some(open) = prefix[class_at..].find('{').map(|index| class_at + index) else {
        return Vec::new();
    };
    let body = &prefix[open + 1..];
    let chars = body.chars().collect::<Vec<_>>();
    let modifiers = [
        "static", "async", "get", "set", "public", "private", "protected", "readonly",
        "override", "declare", "abstract", "accessor",
    ];
    let mut members = Vec::new();
    let mut depth = 0usize;
    let mut index = 0usize;
    let mut at_statement_start = true;
    while index < chars.len() {
        let ch = chars[index];
        if ch == '{' || ch == '(' || ch == '[' {
            depth += 1;
            index += 1;
            continue;
        }
        if ch == '}' || ch == ')' || ch == ']' {
            depth = depth.saturating_sub(1);
            at_statement_start = depth == 0;
            index += 1;
            continue;
        }
        if depth == 0 && (ch == ';' || ch == ',') {
            at_statement_start = true;
            index += 1;
            continue;
        }
        if depth > 0 || !at_statement_start {
            index += 1;
            continue;
        }
        if ch.is_whitespace() {
            index += 1;
            continue;
        }
        // Read an identifier (methods and fields may start with `#`).
        let name_start = index;
        let mut name_end = index;
        let mut name = String::new();
        if ch == '#' {
            name.push(ch);
            name_end += 1;
        }
        while name_end < chars.len()
            && (chars[name_end].is_alphanumeric() || chars[name_end] == '_' || chars[name_end] == '$')
        {
            name.push(chars[name_end]);
            name_end += 1;
        }
        if name.is_empty() || name == "#" {
            at_statement_start = false;
            index = name_end.max(name_start + 1);
            continue;
        }
        let next = chars[name_end..]
            .iter()
            .find(|ch| !ch.is_whitespace())
            .copied();
        if modifiers.contains(&name.as_str()) {
            // Keep scanning the same statement for the real member name.
            index = name_end;
            continue;
        }
        if matches!(next, Some('(' | ':' | '=' | '?' | '!' | '<' | ';' | '{')) {
            members.push(name);
        }
        at_statement_start = false;
        index = name_end;
    }
    members
}

fn object_literal_keys(text: &str, prefix: &str, ident: &str) -> Vec<String> {
    let bindings = ["const ", "let ", "var "];
    let mut binding_at = None;
    for declaration in bindings {
        let needle = format!("{declaration}{ident}");
        if let Some(index) = prefix.rfind(&needle)
            && binding_at.is_none_or(|current| index > current)
        {
            binding_at = Some(index);
        }
    }
    let Some(binding_at) = binding_at else {
        return Vec::new();
    };
    let after = &text[binding_at..];
    let Some(equals) = after.find('=') else {
        return Vec::new();
    };
    let Some(open) = after[equals..].find('{').map(|index| equals + index) else {
        return Vec::new();
    };
    let chars = after.chars().collect::<Vec<_>>();
    let open = after[..open].chars().count();
    let mut depth = 0usize;
    let mut keys = Vec::new();
    let mut index = open;
    while index < chars.len() {
        let ch = chars[index];
        if ch == '{' || ch == '[' || ch == '(' {
            depth += 1;
            index += 1;
            continue;
        }
        if ch == '}' || ch == ']' || ch == ')' {
            depth = depth.saturating_sub(1);
            if depth == 0 {
                break;
            }
            index += 1;
            continue;
        }
        if depth != 1 {
            index += 1;
            continue;
        }
        if ch == '"' || ch == '\'' {
            let quote = ch;
            let mut end = index + 1;
            let mut key = String::new();
            while end < chars.len() && chars[end] != quote {
                key.push(chars[end]);
                end += 1;
            }
            let after_quote = if end < chars.len() { end + 1 } else { end };
            let next = chars[after_quote..]
                .iter()
                .find(|ch| !ch.is_whitespace())
                .copied();
            if next == Some(':') {
                keys.push(key);
            }
            index = after_quote;
            continue;
        }
        if ch.is_alphabetic() || ch == '_' || ch == '$' {
            let mut end = index;
            let mut key = String::new();
            while end < chars.len()
                && (chars[end].is_alphanumeric() || chars[end] == '_' || chars[end] == '$')
            {
                key.push(chars[end]);
                end += 1;
            }
            let next = chars[end..].iter().find(|ch| !ch.is_whitespace()).copied();
            if matches!(next, Some(':') | Some(',') | Some('}')) {
                keys.push(key);
            }
            index = end;
            continue;
        }
        index += 1;
    }
    keys
}

fn semantic_candidates(text: &str, caret: usize, rel: &str) -> Vec<CompletionItem> {
    let extension = rel.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    if matches!(extension.as_str(), "html" | "htm" | "xml") {
        return html_semantic_items(text, caret);
    }
    // Markdown carries inline HTML; inside an unclosed tag the tag/attribute
    // vocabulary is the only useful completion.
    if matches!(extension.as_str(), "md" | "markdown" | "mdx")
        && html_caret_inside_tag(text, caret)
    {
        return html_semantic_items(text, caret);
    }
    semantic_labels(text, caret, rel)
        .into_iter()
        .map(CompletionItem::flat)
        .collect()
}

fn semantic_labels(text: &str, caret: usize, rel: &str) -> Vec<String> {
    let extension = rel.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    let caret = caret.min(text.len());
    let before = &text[..caret];
    match extension.as_str() {
        "js" | "mjs" | "cjs" | "jsx" | "ts" | "tsx" | "mts" | "cts" => {
            member_candidates(text, caret, rel)
        }
        "css" | "scss" | "less" => {
            let statement = before
                .rsplit([';', '{', '}'])
                .next()
                .unwrap_or_default()
                .trim_start();
            if let Some(at_rule) = statement.strip_prefix('@')
                && !at_rule.contains(char::is_whitespace)
                && !at_rule.contains(':')
            {
                return CSS_AT_RULES
                    .iter()
                    .map(|item| (*item).to_owned())
                    .collect();
            }
            if let Some(items) = css_conditional_candidates(before) {
                return items;
            }
            let open = before.rfind('{').map_or(0, |index| index + 1);
            let close = before.rfind('}').map_or(0, |index| index + 1);
            if open <= close {
                return Vec::new();
            }
            let colon = before.rfind(':').map_or(0, |index| index + 1);
            let semicolon = before.rfind(';').map_or(0, |index| index + 1);
            let values = colon > semicolon && colon > open;
            let custom = css_custom_properties(text);
            if values {
                let property = before[..colon - 1]
                    .rsplit([';', '{'])
                    .next()
                    .unwrap_or_default()
                    .trim();
                let specific = css_property_values(property);
                let functions = css_property_functions(property);
                let mut candidates = if specific.is_empty() {
                    functions
                        .iter()
                        .chain(CSS_VALUES.iter())
                        .map(|item| (*item).to_owned())
                        .collect::<Vec<_>>()
                } else {
                    specific
                        .iter()
                        .chain(functions.iter())
                        .map(|item| (*item).to_owned())
                        .collect()
                };
                let in_var = before
                    .rfind("var(")
                    .is_some_and(|start| before.rfind(')').is_none_or(|close| start > close));
                if in_var {
                    custom.into_iter().chain(candidates).collect()
                } else {
                    candidates.extend(custom);
                    candidates
                }
            } else {
                let mut candidates = CSS_PROPERTIES
                    .iter()
                    .map(|item| (*item).to_owned())
                    .collect::<Vec<_>>();
                candidates.extend(custom);
                candidates
            }
        }
        _ => Vec::new(),
    }
}

/// Language-aware completion: CSS properties/values and HTML tags/attributes
/// from the bounded worker-equivalent sets, followed by document words.
#[cfg(test)]
pub(super) fn completions_at(
    text: &str,
    caret: usize,
    prefix: &str,
    limit: usize,
    rel: &str,
) -> Vec<CompletionItem> {
    completions_at_with_paths(text, caret, prefix, limit, rel, &[])
}

/// Same as [`completions_at`], but path-bearing attribute values and CSS
/// `url(...)` are completed from the workspace snapshot instead of words.
pub(super) fn completions_at_with_paths(
    text: &str,
    caret: usize,
    prefix: &str,
    limit: usize,
    rel: &str,
    workspace_paths: &[WorkspacePath],
) -> Vec<CompletionItem> {
    if limit == 0 {
        return Vec::new();
    }
    if path_value_start(text, caret, rel).is_some() {
        return path_candidates(workspace_paths, rel, prefix, limit);
    }
    let extension = rel.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    let html_value = matches!(extension.as_str(), "html" | "htm" | "xml") && {
        let before = &text[..caret.min(text.len())];
        before.rfind('<').is_some_and(|tag| {
            !before[tag..].contains('>')
                && html_attribute_value_context(&before[tag + 1..]).is_some()
        })
    };
    let prefix_lower = prefix.to_lowercase();
    let caret_at_field = text
        .get(..caret.min(text.len()))
        .is_some_and(|head| head.trim_end().ends_with('.'));
    let in_tag = in_html_tag_context(
        text,
        caret,
        &extension,
    );
    // In an element or attribute *name* the exact item is still useful
    // (`<a` → `a></a>`, `<div class` → `class=""`), unlike a word you have
    // already typed in prose or a value.
    let in_name = in_tag && html_tag_caret(text, caret).is_some();
    let mut candidates = Vec::new();
    if let Some(candidate) = emmet_candidate(text, caret, rel)
        && (prefix_lower.is_empty()
            || candidate.item.label.to_lowercase().starts_with(&prefix_lower))
    {
        candidates.push(candidate.item);
    }
    candidates.extend(semantic_candidates(text, caret, rel));
    if !html_value && !in_tag {
        candidates.extend(
            completions_with(text, prefix, limit, |ch| word_char_for(ch, rel))
                .into_iter()
                .map(CompletionItem::flat),
        );
        if !caret_at_field {
            candidates.extend(keyword_candidates(rel).into_iter().map(CompletionItem::flat));
        }
    }
    let mut seen = std::collections::HashSet::new();
    candidates
        .into_iter()
        .filter(|item| seen.insert(item.label.to_lowercase()))
        .filter(|item| {
            prefix_lower.is_empty() || item.label.to_lowercase().starts_with(&prefix_lower)
        })
        // Never offer the word already under the caret, except the element
        // or attribute being typed in a tag name, or an Emmet abbreviation
        // (whose label is the abbreviation that acceptance expands).
        .filter(|item| {
            prefix.is_empty()
                || in_name
                || item.emmet
                || !item.label.eq_ignore_ascii_case(prefix)
        })
        .take(limit)
        .collect()
}

fn completions_with(
    text: &str,
    prefix: &str,
    limit: usize,
    word: impl Fn(char) -> bool,
) -> Vec<String> {
    if limit == 0 {
        return Vec::new();
    }
    let prefix_lower = prefix.to_lowercase();
    let mut words = HashMap::<String, (usize, String)>::new();
    for word in text.split(|ch: char| !word(ch)) {
        if word.chars().count() < 2 || word.chars().all(|ch| ch.is_numeric()) {
            continue;
        }
        let lower = word.to_lowercase();
        words
            .entry(lower)
            .and_modify(|(count, _)| *count += 1)
            .or_insert((1, word.to_owned()));
    }
    let mut ranked = words
        .into_iter()
        .filter_map(|(lower, (count, spelling))| {
            (prefix_lower.is_empty() || lower.starts_with(&prefix_lower))
                .then_some((count, spelling))
        })
        .collect::<Vec<_>>();
    ranked.sort_by(|left, right| {
        right
            .0
            .cmp(&left.0)
            .then_with(|| left.1.len().cmp(&right.1.len()))
            .then_with(|| left.1.to_lowercase().cmp(&right.1.to_lowercase()))
            .then_with(|| left.1.cmp(&right.1))
    });
    ranked
        .into_iter()
        .take(limit)
        .map(|(_, spelling)| spelling)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn script_keywords_and_local_members_complete() {
        let keyword = "fun";
        let items = completions_at(keyword, keyword.len(), "fun", 8, "x.ts");
        assert_eq!(items.first().map(CompletionItem::as_str), Some("function"));

        let js = "con";
        let items = completions_at(js, js.len(), "con", 8, "x.js");
        assert_eq!(items.first().map(CompletionItem::as_str), Some("const"));

        // Type-only keywords stay out of plain JavaScript.
        let js_type = "inter";
        let items = completions_at(js_type, js_type.len(), "inter", 8, "x.js");
        assert!(!items.iter().any(|item| item == "interface"));

        let ts_type = "inter";
        let items = completions_at(ts_type, ts_type.len(), "inter", 8, "x.ts");
        assert!(items.iter().any(|item| item == "interface"), "{items:?}");

        // `this.` lists the class members declared above the caret.
        let class = "class Panel {\n  count = 0;\n  static total = 0;\n  get label() { return 'x'; }\n  render() { this. }\n}\n";
        let caret = class.find("this.").unwrap() + "this.".len();
        assert_eq!(
            member_candidates(class, caret, "x.ts"),
            vec!["count".to_string(), "total".to_string(), "label".to_string(), "render".to_string()]
        );

        // A local object literal supplies its keys after the dot.
        let object = "const settings = {\n  theme: \"dark\",\n  'font-size': 12,\n  size: 1,\n};\nsettings.\n";
        let caret = object.find("settings.\n").unwrap() + "settings.".len();
        assert_eq!(
            member_candidates(object, caret, "x.ts"),
            vec!["theme".to_string(), "font-size".to_string(), "size".to_string()]
        );

        // Unknown receivers contribute no members and field access never offers
        // keywords; the generic document-word provider still applies.
        let other = "const value = 1;\nother.";
        let caret = other.len();
        assert!(member_candidates(other, caret, "x.ts").is_empty());
        let items = completions_at(other, caret, "", 8, "x.ts");
        assert!(
            !items.iter().any(|item| item == "await"),
            "keywords stay out of field access: {items:?}"
        );
    }

    #[test]
    fn css_and_html_semantic_completions_precede_document_words() {
        let css = ".x {\n  dis";
        let items = completions_at(css, css.len(), "dis", 8, "x.css");
        assert_eq!(items.first().map(CompletionItem::as_str), Some("display"));

        let value = ".x {\n  display: f";
        let items = completions_at(value, value.len(), "f", 8, "x.css");
        assert_eq!(items.first().map(CompletionItem::as_str), Some("flex"));

        let tag = "<di";
        let items = completions_at(tag, tag.len(), "di", 8, "x.html");
        assert_eq!(items.first().map(CompletionItem::as_str), Some("div"));

        let attribute = "<div cla";
        let items = completions_at(attribute, attribute.len(), "cla", 8, "x.html");
        assert_eq!(items.first().map(CompletionItem::as_str), Some("class"));
        assert_eq!(
            items.iter().filter(|item| *item == "class").count(),
            1,
            "semantic and document-word candidates deduplicate"
        );
    }

    #[test]
    fn fully_typed_html_names_keep_their_completion_and_values_filter() {
        // The exact element/attribute typed so far is still offered: accepting
        // it inserts the snippet, unlike a word already typed in prose.
        for (source, prefix) in [("<div", "div"), ("<div class", "class")] {
            let items = completions_at(source, source.len(), prefix, 8, "x.html");
            assert_eq!(
                items.first().map(CompletionItem::as_str),
                Some(prefix),
                "{source}: {items:?}"
            );
        }
        let prose = "div class div class";
        let items = completions_at(prose, prose.len(), "class", 8, "x.txt");
        assert!(
            items.iter().all(|item| item != "class"),
            "prose still drops the word under the caret: {items:?}"
        );

        // After an opening quote the value list is caret-relative and filters
        // on the typed value prefix.
        let value = "<input type=\"em";
        let items = completions_at(value, value.len(), "em", 8, "x.html");
        assert_eq!(items.first().map(CompletionItem::as_str), Some("email"));
        assert!(items.iter().all(|item| item != "style"), "{items:?}");

        // A quoted value that is already closed is no longer a value context.
        let closed = "<input type=\"email\" ";
        let items = completions_at(closed, closed.len(), "", 8, "x.html");
        assert!(items.iter().any(|item| item == "class"), "{items:?}");
    }

    #[test]
    fn css_value_functions_complete_before_generic_values() {
        for (source, prefix, expected) in [
            (".x { color: rg", "rg", "rgb("),
            (".x { width: ca", "ca", "calc("),
            (".x { background: lin", "lin", "linear-gradient("),
            (".x { filter: bl", "bl", "blur("),
            (".x { transform: tr", "tr", "translate("),
        ] {
            let items = completions_at(source, source.len(), prefix, 8, "x.css");
            assert_eq!(
                items.first().map(CompletionItem::as_str),
                Some(expected),
                "{source}"
            );
        }

        let display = ".x { display: f";
        let items = completions_at(display, display.len(), "f", 8, "x.css");
        assert_eq!(
            items.first().map(CompletionItem::as_str),
            Some("flex"),
            "property-specific keywords still precede functions"
        );
    }

    #[test]
    fn css_custom_properties_complete_from_the_current_document() {
        let text = ":root { --brand-color: #fff; --space: 1rem; }\n\
                    .x { /* --fake: no */ content: \"--string: no\"; }\n\
                    .y { color: var(--br";
        assert_eq!(
            css_custom_properties(text),
            vec!["--brand-color".to_owned(), "--space".to_owned()]
        );

        let items = completions_at(text, text.len(), "--br", 8, "x.css");
        assert_eq!(
            items.first().map(CompletionItem::as_str),
            Some("--brand-color")
        );

        let var = ".x { --brand: red; --space: 1rem; color: var(";
        let items = completions_at(var, var.len(), "", 8, "x.css");
        assert_eq!(items.first().map(CompletionItem::as_str), Some("--brand"));

        let property = ".x { --brand: red; --space: 1rem; --sp";
        let items = completions_at(property, property.len(), "--sp", 8, "x.css");
        assert_eq!(items.first().map(CompletionItem::as_str), Some("--space"));
    }

    #[test]
    fn css_media_features_and_supports_conditions_complete() {
        for (source, prefix, expected) in [
            ("@media (min-w", "min-w", "min-width"),
            ("@media (orientation: l", "l", "landscape"),
            ("@media (prefers-color-scheme: d", "d", "dark"),
            ("@media (hover: n", "n", "none"),
            ("@supports (disp", "disp", "display"),
            ("@supports (display: f", "f", "flex"),
        ] {
            let items = completions_at(source, source.len(), prefix, 8, "x.css");
            assert_eq!(
                items.first().map(CompletionItem::as_str),
                Some(expected),
                "{source}"
            );
        }
    }

    #[test]
    fn css_at_rule_completions_follow_the_statement_context() {
        for (source, prefix, expected) in [
            ("@med", "med", "media"),
            ("@sup", "sup", "supports"),
            ("@font-f", "font-f", "font-face"),
            ("@keyfr", "keyfr", "keyframes"),
            ("@start", "start", "starting-style"),
        ] {
            let items = completions_at(source, source.len(), prefix, 8, "x.css");
            assert_eq!(
                items.first().map(CompletionItem::as_str),
                Some(expected),
                "{source}"
            );
        }

        let inside = "@media (min-width: 10";
        let items = completions_at(inside, inside.len(), "10", 8, "x.css");
        assert!(
            !items.iter().any(|item| item == "media"),
            "media feature values do not fall back to at-rule names"
        );

        let declaration = ".x { dis";
        let items = completions_at(declaration, declaration.len(), "dis", 8, "x.css");
        assert_eq!(items.first().map(CompletionItem::as_str), Some("display"));
    }

    #[test]
    fn css_property_values_follow_the_declaration_name() {
        for (source, prefix, expected) in [
            (".x { display: f", "f", "flex"),
            (".x { position: r", "r", "relative"),
            (".x { cursor: po", "po", "pointer"),
            (".x { overflow: h", "h", "hidden"),
            (".x { font-weight: b", "b", "bold"),
            (".x { grid-auto-flow: c", "c", "column"),
            (".x { text-transform: up", "up", "uppercase"),
        ] {
            let items = completions_at(source, source.len(), prefix, 8, "x.css");
            assert_eq!(
                items.first().map(CompletionItem::as_str),
                Some(expected),
                "{source}"
            );
        }

        let generic = ".x { color: tr";
        let items = completions_at(generic, generic.len(), "tr", 8, "x.css");
        assert_eq!(items.first().map(CompletionItem::as_str), Some("transparent"));

        for (source, prefix, expected) in [
            (".x { aspec", "aspec", "aspect-ratio"),
            (".x { grid-auto-f", "grid-auto-f", "grid-auto-flow"),
            (".x { pointer-e", "pointer-e", "pointer-events"),
            (".x { scroll-snap-t", "scroll-snap-t", "scroll-snap-type"),
        ] {
            let items = completions_at(source, source.len(), prefix, 8, "x.css");
            assert_eq!(
                items.first().map(CompletionItem::as_str),
                Some(expected),
                "{source}"
            );
        }
    }

    #[test]
    fn html_closing_tag_completion_uses_the_unclosed_ancestor() {
        let nested = "<section><div></di";
        let items = completions_at(nested, nested.len(), "di", 8, "x.html");
        assert_eq!(items.first().map(CompletionItem::as_str), Some("div>"));

        let span = "<div><span></sp";
        let items = completions_at(span, span.len(), "sp", 8, "x.html");
        assert_eq!(items.first().map(CompletionItem::as_str), Some("span>"));

        let self_closing = "<div/><span></sp";
        let items = completions_at(self_closing, self_closing.len(), "sp", 8, "x.html");
        assert_eq!(items.first().map(CompletionItem::as_str), Some("span>"));

        let no_ancestor = "</";
        let items = completions_at(no_ancestor, no_ancestor.len(), "", 8, "x.html");
        assert_eq!(items.first().map(CompletionItem::as_str), Some("a>"));

        let started = "<div>";
        let items = completions_at(started, started.len(), "", 8, "x.html");
        assert_eq!(items.first().map(CompletionItem::as_str), Some("</div>"));

        let void = "<img>";
        let items = completions_at(void, void.len(), "", 8, "x.html");
        assert!(!items.iter().any(|item| item == "</img>"));

        let self_closing = "<div/>";
        let items = completions_at(self_closing, self_closing.len(), "", 8, "x.html");
        assert!(!items.iter().any(|item| item == "</div>"));
    }

    #[test]
    fn html_attribute_value_completions_follow_the_attribute_context() {
        let input_type = "<input type=\"te";
        let items = completions_at(input_type, input_type.len(), "te", 8, "x.html");
        assert_eq!(items.first().map(CompletionItem::as_str), Some("tel"));
        assert!(items.iter().any(|item| item == "text"));

        let target = "<a target=\"_b";
        let items = completions_at(target, target.len(), "_b", 8, "x.html");
        assert_eq!(items.first().map(CompletionItem::as_str), Some("_blank"));

        let rel = "<link rel=\"sty";
        let items = completions_at(rel, rel.len(), "sty", 8, "x.html");
        assert_eq!(items.first().map(CompletionItem::as_str), Some("stylesheet"));

        let method = "<form method='p";
        let items = completions_at(method, method.len(), "p", 8, "x.html");
        assert_eq!(items.first().map(CompletionItem::as_str), Some("post"));

        let complete = "<input type=\"text\"";
        let items = completions_at(complete, complete.len(), "ty", 8, "x.html");
        assert_eq!(items.first().map(CompletionItem::as_str), Some("type"));

        let tag = "<inp";
        let items = completions_at(tag, tag.len(), "inp", 8, "x.html");
        assert_eq!(items.first().map(CompletionItem::as_str), Some("input"));
    }

    #[test]
    fn a_typed_tag_name_offers_elements_not_document_words() {
        // Regression: typing `<a` offered the document's words ("and",
        // "Alberta") instead of the anchor element.
        let text = "<p>Full stack AI chatbot and Alberta. application</p>\n<a";
        let caret = text.len();
        let items = completions_at(text, caret, "a", 8, "x.html");
        assert_eq!(
            items.first().map(CompletionItem::as_str),
            Some("a"),
            "the anchor element must win: {items:?}"
        );
        for word in ["and", "Alberta", "application"] {
            assert!(
                !items.iter().any(|item| item == word),
                "document word {word} leaked into tag completion: {items:?}"
            );
        }
        assert!(
            items.iter().any(|item| item == "abbr") && items.iter().any(|item| item == "article"),
            "tag names starting with the prefix must be offered: {items:?}"
        );
    }

    #[test]
    fn markdown_inline_html_offers_elements_inside_a_tag() {
        // Markdown documents carry inline HTML; inside `<a` the tag vocabulary
        // applies, while prose words win outside a tag.
        let text = "Full stack AI chatbot, Alberta and agents.\n<a";
        let items = completions_at(text, text.len(), "a", 8, "README.md");
        assert_eq!(
            items.first().map(CompletionItem::as_str),
            Some("a"),
            "the anchor element must win in Markdown: {items:?}"
        );
        assert!(
            !items.iter().any(|item| item == "Alberta" || item == "and"),
            "document words leaked into a Markdown tag: {items:?}"
        );

        let prose = "Alberta and agents";
        let items = completions_at(prose, prose.len(), "a", 8, "README.md");
        assert!(
            items.iter().any(|item| item == "Alberta"),
            "prose word completion still works outside tags: {items:?}"
        );
    }

    #[test]
    fn html_empty_prefix_completions_cover_tags_attributes_and_values() {
        let bare = "<link ";
        let items = completions_at(bare, bare.len(), "", 8, "x.html");
        for expected in ["rel", "href", "type", "media"] {
            assert!(
                items.iter().any(|item| item == expected),
                "{expected} missing from {items:?}"
            );
        }

        let equals = "<link rel=";
        let items = completions_at(equals, equals.len(), "", 8, "x.html");
        for expected in ["stylesheet", "preload", "icon"] {
            assert!(
                items.iter().any(|item| item == expected),
                "{expected} missing from {items:?}"
            );
        }

        let quoted = "<link rel=\"";
        let items = completions_at(quoted, quoted.len(), "", 8, "x.html");
        assert!(
            items.iter().any(|item| item == "stylesheet"),
            "stylesheet missing from {items:?}"
        );

        let tag = "<li";
        let items = completions_at(tag, tag.len(), "li", 8, "x.html");
        assert!(
            items.iter().any(|item| item == "link"),
            "tag names missing from {items:?}"
        );
        assert_eq!(
            items.first().map(CompletionItem::as_str),
            Some("li"),
            "the element being typed is offered so accepting it closes the tag: {items:?}"
        );
    }

    #[test]
    fn path_completions_are_relative_to_the_open_document() {
        let paths = [
            WorkspacePath::new("css", true),
            WorkspacePath::new("css/styles.css", false),
            WorkspacePath::new("images", true),
            WorkspacePath::new("images/hero.png", false),
            WorkspacePath::new("index.html", false),
            WorkspacePath::new("pages", true),
            WorkspacePath::new("pages/about.html", false),
        ];

        let src = "<img src=\"im";
        let items =
            completions_at_with_paths(src, src.len(), "im", 8, "index.html", &paths);
        assert_eq!(
            items.first().map(CompletionItem::as_str),
            Some("images/"),
            "directories sort before files"
        );
        assert!(
            items.iter().any(|item| item == "images/hero.png"),
            "{items:?}"
        );

        let href = "<link href=\"cs";
        let items =
            completions_at_with_paths(href, href.len(), "cs", 8, "index.html", &paths);
        assert!(
            items.iter().any(|item| item == "css/styles.css"),
            "{items:?}"
        );

        let nested = "<img src=\"../im";
        let items = completions_at_with_paths(
            nested,
            nested.len(),
            "../im",
            8,
            "pages/about.html",
            &paths,
        );
        assert!(
            items.iter().any(|item| item == "../images/hero.png"),
            "{items:?}"
        );

        let bare = "<img src=\"im";
        let items = completions_at_with_paths(
            bare,
            bare.len(),
            "im",
            8,
            "pages/about.html",
            &paths,
        );
        assert!(
            items.iter().any(|item| item == "../images/hero.png"),
            "typed basename still offers the relative path: {items:?}"
        );

        let css = ".x { background: url(im";
        let items = completions_at_with_paths(css, css.len(), "im", 8, "styles.css", &paths);
        assert!(
            items.iter().any(|item| item == "images/hero.png"),
            "{items:?}"
        );

        let alt = "<img alt=\"";
        let items = completions_at_with_paths(alt, alt.len(), "", 8, "index.html", &paths);
        assert!(items.is_empty(), "alt is not path-bearing: {items:?}");
    }

    #[test]
    fn language_word_ranges_keep_css_and_markup_punctuation() {
        assert_eq!(word_range_at_lang("background-color", 10, "x.css"), 0..16);
        assert_eq!(word_range_at_lang("background-color", 12, "x.ts"), 11..16);
        assert_eq!(word_range_at_lang("aria-label", 4, "x.html"), 0..10);
        assert_eq!(word_range_at_lang("$brand-color", 6, "x.scss"), 0..12);
        let text = "background-color: red; border-color: blue;";
        assert!(completions_lang(text, "background-", 8, "x.css").contains(&"background-color".into()));
        assert!(!completions(text, "background-", 8).contains(&"background-color".into()));
    }

    #[test]
    fn word_ranges_cover_the_whole_identifier_around_the_caret() {
        let text = "alpha beta_gamma delta";
        assert_eq!(word_range_at(text, 2), 0..5);
        assert_eq!(word_range_at(text, 0), 0..5);
        assert_eq!(word_range_at(text, 5), 0..5);
        assert_eq!(word_range_at(text, 6), 6..16);
        assert_eq!(word_range_at(text, 10), 6..16);
        assert_eq!(word_range_at(text, 16), 6..16);
        assert_eq!(word_range_at(text, 17), 17..22);
        assert_eq!(word_range_at("café au lait", 2), 0..5);
        assert_eq!(word_range_at("café au lait", 5), 0..5);
    }

    #[test]
    fn completion_filters_and_ranks_document_words() {
        let text = "alpha beta alpha gamma alphabet beta2 42 café";
        assert_eq!(
            completions(text, "al", MAX_COMPLETIONS),
            vec!["alpha".to_owned(), "alphabet".to_owned()]
        );
        assert_eq!(
            completions(text, "bet", MAX_COMPLETIONS),
            vec!["beta".to_owned(), "beta2".to_owned()]
        );
        assert_eq!(completions(text, "caf", MAX_COMPLETIONS), vec!["café"]);
        assert!(completions(text, "zzz", MAX_COMPLETIONS).is_empty());
        assert!(completions(text, "42", MAX_COMPLETIONS).is_empty());
        assert!(completions(text, "a", 0).is_empty());

        let all = completions(text, "", MAX_COMPLETIONS);
        assert_eq!(all[0], "alpha", "frequency wins for empty prefixes");
        assert!(all.contains(&"beta".to_owned()));
        assert_eq!(completions(text, "", 2).len(), 2);
    }

    #[test]
    fn duplicate_case_variants_keep_the_first_spelling_and_count() {
        let text = "Value value VALUE value";
        let items = completions(text, "val", MAX_COMPLETIONS);
        assert_eq!(items, vec!["Value".to_owned()]);
    }

    #[test]
    fn emmet_suggestions_are_context_scoped_and_cover_the_whole_abbreviation() {
        assert!(emmet_suggestion_at("!", 1, "page.html"));
        let items = completions_at("!", 1, "!", 8, "page.html");
        assert_eq!(items.first().map(CompletionItem::as_str), Some("!"));
        assert!(items[0].emmet);
        let expansion = crate::emmet::emmet_expansion_at("!", "html").unwrap();
        let insertion = crate::emmet::emmet_insertion(&expansion.snippet);
        assert_eq!(items[0].insert, insertion.text);
        assert_eq!(items[0].caret, insertion.caret);
        assert_eq!(completion_range_at("!", 1, "page.html"), 0..1);

        // The range covers the punctuation, not just the trailing identifier.
        let list = "ul>li*3";
        assert_eq!(
            completion_range_at(list, list.len(), "page.html"),
            0..list.len()
        );
        let items = completions_at(list, list.len(), list, 8, "page.html");
        assert_eq!(items.first().map(CompletionItem::as_str), Some(list));
        assert!(items[0].emmet);
        assert_eq!(
            items[0].insert,
            "<ul>\n\t<li></li>\n\t<li></li>\n\t<li></li>\n</ul>"
        );

        // A document word with the abbreviation's label must not duplicate the
        // expanding suggestion.
        let items = completions_at("div", 3, "div", 8, "page.html");
        assert_eq!(items.first().map(CompletionItem::as_str), Some("div"));
        assert!(items[0].emmet);
        assert_eq!(items.iter().filter(|item| *item == "div").count(), 1);

        // CSS shorthands are offered while typing a declaration name, and the
        // range includes unit punctuation.
        let css = ".x { m10";
        assert_eq!(completion_range_at(css, css.len(), "x.css"), 5..8);
        let items = completions_at(css, css.len(), "m10", 8, "x.css");
        assert_eq!(items.first().map(CompletionItem::as_str), Some("m10"));
        assert!(items[0].emmet);
        assert_eq!(items[0].insert, "margin: 10px;");
        assert_eq!(items[0].caret, "margin: 10px;".len());

        let width = ".x { w50%";
        assert_eq!(
            completion_range_at(width, width.len(), "x.scss"),
            5..width.len()
        );
        let items = completions_at(width, width.len(), "w50%", 8, "x.scss");
        assert_eq!(items.first().map(CompletionItem::as_str), Some("w50%"));
        assert!(items[0].emmet);

        // Start tags, attribute values, script bodies, comments, selectors,
        // CSS values and plaintext keep their existing completion (or none).
        for (text, rel) in [
            ("<di", "page.html"),
            ("<div cla", "page.html"),
            ("<input type=\"em", "page.html"),
            ("<script>\n!", "page.html"),
            ("<!-- !", "page.html"),
            ("!", "page.txt"),
            (".m10", "x.css"),
            (".x { display: m10", "x.css"),
            (".x { /* m10", "x.css"),
            ("@media (min-width: m10", "x.css"),
        ] {
            assert!(
                !emmet_suggestion_at(text, text.len(), rel),
                "{text:?} ({rel})"
            );
        }

        // Typing after a completed tag starts a fresh abbreviation instead of
        // treating the already-open tag as an abbreviation chain.
        let after_tag = "<div>p";
        let items = completions_at(after_tag, after_tag.len(), "p", 8, "page.html");
        assert_eq!(items.first().map(CompletionItem::as_str), Some("p"));
        assert!(items[0].emmet);
        assert_eq!(items[0].insert, "<p></p>");

        // Existing HTML tag completion still owns the start-tag context: no
        // duplicate Emmet item and no doubled opening bracket.
        let items = completions_at("<di", 3, "di", 8, "page.html");
        assert_eq!(items.first().map(CompletionItem::as_str), Some("div"));
        assert!(items.iter().all(|item| !item.emmet), "{items:?}");
    }
}
