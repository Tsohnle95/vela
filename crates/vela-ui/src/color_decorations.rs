//! CSS colour literals and a self-contained VS Code-style colour picker.
//!
//! The editor integration point is deliberately small: [`detect_color_literals`]
//! returns byte ranges over the original document, and [`ColorPicker`] emits the
//! exact CSS text that should replace one of those ranges. Nothing in this
//! module depends on the editor's buffer, layout, or event loop.

use crate::theme::{self, Theme};
use gpui::prelude::*;
use gpui::{
    App, Bounds, Context, CursorStyle, EventEmitter, FocusHandle, Focusable, KeyDownEvent,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, Render, Role, SharedString,
    Window, div, fill, linear_color_stop, linear_gradient, point, px, size,
};
use std::{cell::Cell, ops::Range, rc::Rc};

/// File extensions that can contain CSS colour literals.
pub fn is_color_document(file_extension: &str) -> bool {
    let extension = file_extension
        .trim()
        .trim_start_matches('.')
        .to_ascii_lowercase();
    matches!(
        extension.as_str(),
        "css" | "scss" | "sass" | "less" | "html" | "htm" | "xhtml"
    )
}

/// The output syntax offered by the picker footer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColorFormat {
    Hex,
    Rgb,
    Hsl,
}

impl ColorFormat {
    pub fn label(self) -> &'static str {
        match self {
            Self::Hex => "Hex",
            Self::Rgb => "RGB",
            Self::Hsl => "HSL",
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::Hex => Self::Rgb,
            Self::Rgb => Self::Hsl,
            Self::Hsl => Self::Hex,
        }
    }

    fn for_literal(text: &str) -> Self {
        let text = text.trim_start().to_ascii_lowercase();
        if text.starts_with("rgba") || text.starts_with("rgb") {
            Self::Rgb
        } else if text.starts_with("hsla") || text.starts_with("hsl") {
            Self::Hsl
        } else {
            Self::Hex
        }
    }
}

/// A concrete sRGB colour with an alpha channel in the range `0.0..=1.0`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ColorValue {
    pub red: u8,
    pub green: u8,
    pub blue: u8,
    pub alpha: f32,
}

impl ColorValue {
    pub const fn new(red: u8, green: u8, blue: u8, alpha: f32) -> Self {
        Self {
            red,
            green,
            blue,
            alpha,
        }
    }

    /// Parse `#rgb`, `#rgba`, `#rrggbb`, or `#rrggbbaa` (the `#` is optional).
    /// Only complete, valid hex literals are accepted.
    pub fn from_hex(text: &str) -> Option<Self> {
        let digits = text.strip_prefix('#').unwrap_or(text);
        let bytes = digits.as_bytes();
        if !bytes.iter().all(u8::is_ascii_hexdigit) {
            return None;
        }
        let nibble = |byte: u8| -> u8 {
            match byte {
                b'0'..=b'9' => byte - b'0',
                b'a'..=b'f' => byte - b'a' + 10,
                b'A'..=b'F' => byte - b'A' + 10,
                _ => 0,
            }
        };
        let pair = |hi: u8, lo: u8| (nibble(hi) << 4) | nibble(lo);
        match bytes.len() {
            3 => Some(Self::new(
                nibble(bytes[0]) * 17,
                nibble(bytes[1]) * 17,
                nibble(bytes[2]) * 17,
                1.0,
            )),
            4 => Some(Self::new(
                nibble(bytes[0]) * 17,
                nibble(bytes[1]) * 17,
                nibble(bytes[2]) * 17,
                nibble(bytes[3]) as f32 / 15.0,
            )),
            6 => Some(Self::new(
                pair(bytes[0], bytes[1]),
                pair(bytes[2], bytes[3]),
                pair(bytes[4], bytes[5]),
                1.0,
            )),
            8 => Some(Self::new(
                pair(bytes[0], bytes[1]),
                pair(bytes[2], bytes[3]),
                pair(bytes[4], bytes[5]),
                pair(bytes[6], bytes[7]) as f32 / 255.0,
            )),
            _ => None,
        }
    }

    /// Six hex digits for opaque colours, eight when alpha is present.
    pub fn to_hex(self) -> String {
        let alpha = (self.alpha.clamp(0.0, 1.0) * 255.0).round() as u8;
        if alpha == 255 {
            format!("#{:02x}{:02x}{:02x}", self.red, self.green, self.blue)
        } else {
            format!(
                "#{:02x}{:02x}{:02x}{:02x}",
                self.red, self.green, self.blue, alpha
            )
        }
    }

    /// Hex digits without the leading `#`, as shown by the picker field.
    pub fn hex_digits(self) -> String {
        self.to_hex().trim_start_matches('#').to_owned()
    }

    /// Render the colour in the requested CSS syntax.
    pub fn to_css(self, format: ColorFormat) -> String {
        match format {
            ColorFormat::Hex => self.to_hex(),
            ColorFormat::Rgb => {
                if self.alpha >= 1.0 {
                    format!("rgb({}, {}, {})", self.red, self.green, self.blue)
                } else {
                    format!(
                        "rgba({}, {}, {}, {})",
                        self.red,
                        self.green,
                        self.blue,
                        format_alpha(self.alpha)
                    )
                }
            }
            ColorFormat::Hsl => {
                let (hue, saturation, lightness) = rgb_to_hsl(self);
                if self.alpha >= 1.0 {
                    format!(
                        "hsl({}, {}%, {}%)",
                        hue.round() as i32,
                        saturation.round() as i32,
                        lightness.round() as i32
                    )
                } else {
                    format!(
                        "hsla({}, {}%, {}%, {})",
                        hue.round() as i32,
                        saturation.round() as i32,
                        lightness.round() as i32,
                        format_alpha(self.alpha)
                    )
                }
            }
        }
    }

    pub fn to_hsv(self) -> Hsv {
        rgb_to_hsv(self)
    }

    pub fn to_rgba(self) -> gpui::Rgba {
        theme::rgba(self.red, self.green, self.blue, self.alpha)
    }

    fn from_hsv(hue: f32, saturation: f32, value: f32, alpha: f32) -> Self {
        let (red, green, blue) = hsv_to_rgb(hue, saturation, value);
        Self::new(red, green, blue, alpha)
    }
}

fn format_alpha(alpha: f32) -> String {
    let mut text = format!("{:.2}", alpha.clamp(0.0, 1.0));
    while text.ends_with('0') {
        text.pop();
    }
    if text.ends_with('.') {
        text.pop();
    }
    if text.is_empty() {
        "0".to_owned()
    } else {
        text
    }
}

/// HSV coordinates. Hue is in degrees; saturation and value are `0.0..=1.0`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Hsv {
    pub hue: f32,
    pub saturation: f32,
    pub value: f32,
}

impl Hsv {
    pub fn to_color(self, alpha: f32) -> ColorValue {
        ColorValue::from_hsv(self.hue, self.saturation, self.value, alpha)
    }
}

fn rgb_to_hsv(color: ColorValue) -> Hsv {
    let red = color.red as f32 / 255.0;
    let green = color.green as f32 / 255.0;
    let blue = color.blue as f32 / 255.0;
    let max = red.max(green).max(blue);
    let min = red.min(green).min(blue);
    let delta = max - min;
    let hue = if delta == 0.0 {
        0.0
    } else if max == red {
        60.0 * (((green - blue) / delta) % 6.0)
    } else if max == green {
        60.0 * ((blue - red) / delta + 2.0)
    } else {
        60.0 * ((red - green) / delta + 4.0)
    }
    .rem_euclid(360.0);
    Hsv {
        hue,
        saturation: if max == 0.0 { 0.0 } else { delta / max },
        value: max,
    }
}

fn hsv_to_rgb(hue: f32, saturation: f32, value: f32) -> (u8, u8, u8) {
    let hue = hue.rem_euclid(360.0);
    let saturation = saturation.clamp(0.0, 1.0);
    let value = value.clamp(0.0, 1.0);
    let chroma = value * saturation;
    let x = chroma * (1.0 - ((hue / 60.0) % 2.0 - 1.0).abs());
    let offset = value - chroma;
    let (red, green, blue) = match hue {
        h if h < 60.0 => (chroma, x, 0.0),
        h if h < 120.0 => (x, chroma, 0.0),
        h if h < 180.0 => (0.0, chroma, x),
        h if h < 240.0 => (0.0, x, chroma),
        h if h < 300.0 => (x, 0.0, chroma),
        _ => (chroma, 0.0, x),
    };
    let to_byte = |channel: f32| ((channel + offset).clamp(0.0, 1.0) * 255.0).round() as u8;
    (to_byte(red), to_byte(green), to_byte(blue))
}

fn rgb_to_hsl(color: ColorValue) -> (f32, f32, f32) {
    let red = color.red as f32 / 255.0;
    let green = color.green as f32 / 255.0;
    let blue = color.blue as f32 / 255.0;
    let max = red.max(green).max(blue);
    let min = red.min(green).min(blue);
    let delta = max - min;
    let lightness = (max + min) / 2.0;
    let hue = if delta == 0.0 {
        0.0
    } else if max == red {
        60.0 * (((green - blue) / delta) % 6.0)
    } else if max == green {
        60.0 * ((blue - red) / delta + 2.0)
    } else {
        60.0 * ((red - green) / delta + 4.0)
    }
    .rem_euclid(360.0);
    let saturation = if delta == 0.0 {
        0.0
    } else {
        delta / (1.0 - (2.0 * lightness - 1.0).abs())
    };
    (hue, saturation * 100.0, lightness * 100.0)
}

fn hsl_to_rgb(hue: f32, saturation: f32, lightness: f32) -> (u8, u8, u8) {
    let hue = hue.rem_euclid(360.0);
    let saturation = saturation.clamp(0.0, 1.0);
    let lightness = lightness.clamp(0.0, 1.0);
    let chroma = (1.0 - (2.0 * lightness - 1.0).abs()) * saturation;
    let x = chroma * (1.0 - ((hue / 60.0) % 2.0 - 1.0).abs());
    let offset = lightness - chroma / 2.0;
    let (red, green, blue) = match hue {
        h if h < 60.0 => (chroma, x, 0.0),
        h if h < 120.0 => (x, chroma, 0.0),
        h if h < 180.0 => (0.0, chroma, x),
        h if h < 240.0 => (0.0, x, chroma),
        h if h < 300.0 => (x, 0.0, chroma),
        _ => (chroma, 0.0, x),
    };
    let to_byte = |channel: f32| ((channel + offset).clamp(0.0, 1.0) * 255.0).round() as u8;
    (to_byte(red), to_byte(green), to_byte(blue))
}

/// A detected colour literal and the byte range it occupies in the document.
#[derive(Clone, Debug, PartialEq)]
pub struct ColorLiteral {
    pub range: Range<usize>,
    pub value: ColorValue,
}

/// Detect colour literals in `text`, gated by the document's file extension.
///
/// Ranges are byte offsets into `text` and are returned in document order.
pub fn detect_color_literals(text: &str, file_extension: &str) -> Vec<ColorLiteral> {
    if !is_color_document(file_extension) {
        return Vec::new();
    }
    let mut regions = Vec::new();
    if is_html_extension(file_extension) {
        regions = html_color_regions(text);
    } else {
        regions.push(0..text.len());
    }
    let blocked = blocked_mask(text, &regions);
    let mut literals = Vec::new();
    let bytes = text.as_bytes();
    let mut offset = 0;
    while offset < bytes.len() {
        if blocked[offset] {
            offset += 1;
            continue;
        }
        match bytes[offset] {
            b'#' => {
                if !boundary_before(text, offset) {
                    offset += 1;
                    continue;
                }
                let mut end = offset + 1;
                while end < bytes.len() && bytes[end].is_ascii_hexdigit() {
                    end += 1;
                }
                let digits = end - offset - 1;
                if matches!(digits, 3 | 4 | 6 | 8)
                    && boundary_after(text, end)
                    && let Some(value) = ColorValue::from_hex(&text[offset..end])
                {
                    literals.push(ColorLiteral {
                        range: offset..end,
                        value,
                    });
                    offset = end;
                    continue;
                }
                offset = end.max(offset + 1);
            }
            byte if byte.is_ascii_alphabetic() => {
                if !boundary_before(text, offset) {
                    offset += 1;
                    continue;
                }
                let mut end = offset;
                while end < bytes.len() && is_ascii_ident_byte(bytes[end]) {
                    end += 1;
                }
                let name = &text[offset..end];
                if end < bytes.len() && bytes[end] == b'(' {
                    let function = if name.eq_ignore_ascii_case("rgba") {
                        Some("rgba")
                    } else if name.eq_ignore_ascii_case("rgb") {
                        Some("rgb")
                    } else if name.eq_ignore_ascii_case("hsla") {
                        Some("hsla")
                    } else if name.eq_ignore_ascii_case("hsl") {
                        Some("hsl")
                    } else {
                        None
                    };
                    if let Some(function) = function
                        && let Some((close, value)) =
                            parse_color_function(text, end, end, function, &blocked)
                    {
                        literals.push(ColorLiteral {
                            range: offset..close + 1,
                            value,
                        });
                        offset = close + 1;
                        continue;
                    }
                }
                if boundary_before(text, offset)
                    && let Some(value) = named_color(name)
                {
                    literals.push(ColorLiteral {
                        range: offset..end,
                        value,
                    });
                }
                offset = end.max(offset + 1);
            }
            _ => offset += 1,
        }
    }
    literals
}

/// The literal under a byte offset, if any. Useful for editor hit testing.
pub fn color_literal_at(literals: &[ColorLiteral], offset: usize) -> Option<&ColorLiteral> {
    literals
        .iter()
        .find(|literal| literal.range.start <= offset && offset < literal.range.end)
}

fn is_html_extension(file_extension: &str) -> bool {
    matches!(
        file_extension
            .trim()
            .trim_start_matches('.')
            .to_ascii_lowercase()
            .as_str(),
        "html" | "htm" | "xhtml"
    )
}

fn is_ascii_ident_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-'
}

fn is_ident_char(character: char) -> bool {
    character.is_alphanumeric() || character == '_' || character == '-'
}

fn boundary_before(text: &str, offset: usize) -> bool {
    text[..offset]
        .chars()
        .next_back()
        .is_none_or(|character| !is_ident_char(character))
}

fn boundary_after(text: &str, offset: usize) -> bool {
    text[offset..]
        .chars()
        .next()
        .is_none_or(|character| !is_ident_char(character))
}

fn blocked_mask(text: &str, regions: &[Range<usize>]) -> Vec<bool> {
    let mut blocked = vec![true; text.len()];
    for region in regions {
        for slot in &mut blocked[region.clone()] {
            *slot = false;
        }
        mark_excluded(text, region, &mut blocked);
    }
    blocked
}

fn mark_excluded(text: &str, region: &Range<usize>, blocked: &mut [bool]) {
    let bytes = text.as_bytes();
    let start = region.start;
    let end = region.end;
    let mut offset = start;
    while offset < end {
        match bytes[offset] {
            b'/' if offset + 1 < end && bytes[offset + 1] == b'*' => {
                let close = text[offset + 2..end]
                    .find("*/")
                    .map(|relative| offset + 2 + relative + 2)
                    .unwrap_or(end);
                block(blocked, offset, close);
                offset = close;
            }
            b'/' if offset + 1 < end && bytes[offset + 1] == b'/' => {
                let close = text[offset..end]
                    .find('\n')
                    .map(|relative| offset + relative)
                    .unwrap_or(end);
                block(blocked, offset, close);
                offset = close;
            }
            b'"' | b'\'' => {
                let quote = bytes[offset];
                let mut cursor = offset + 1;
                while cursor < end {
                    if bytes[cursor] == b'\\' {
                        cursor = (cursor + 2).min(end);
                    } else if bytes[cursor] == quote {
                        cursor += 1;
                        break;
                    } else {
                        cursor += 1;
                    }
                }
                block(blocked, offset, cursor);
                offset = cursor;
            }
            b'u' | b'U'
                if boundary_before(text, offset)
                    && offset + 4 <= end
                    && text[offset + 1..offset + 4].eq_ignore_ascii_case("rl(") =>
            {
                let mut cursor = offset + 4;
                let mut quote = None;
                let mut depth = 0i32;
                while cursor < end {
                    let byte = bytes[cursor];
                    if let Some(active) = quote {
                        if byte == active {
                            quote = None;
                        }
                    } else if byte == b'"' || byte == b'\'' {
                        quote = Some(byte);
                    } else if byte == b'(' {
                        depth += 1;
                    } else if byte == b')' {
                        if depth == 0 {
                            cursor += 1;
                            break;
                        }
                        depth -= 1;
                    }
                    cursor += 1;
                }
                block(blocked, offset, cursor);
                offset = cursor;
            }
            _ => offset += 1,
        }
    }
}

fn block(blocked: &mut [bool], start: usize, end: usize) {
    for slot in &mut blocked[start..end] {
        *slot = true;
    }
}

fn parse_color_function(
    text: &str,
    open: usize,
    after_name: usize,
    function: &str,
    blocked: &[bool],
) -> Option<(usize, ColorValue)> {
    let bytes = text.as_bytes();
    let mut cursor = after_name + 1;
    let mut depth = 0i32;
    let mut close = None;
    while cursor < bytes.len() {
        if blocked[cursor] {
            return None;
        }
        match bytes[cursor] {
            b'(' => depth += 1,
            b')' => {
                if depth == 0 {
                    close = Some(cursor);
                    break;
                }
                depth -= 1;
            }
            b';' | b'{' | b'}' => return None,
            _ => {}
        }
        cursor += 1;
    }
    let close = close?;
    if !boundary_after(text, close + 1) {
        return None;
    }
    let body = text[open + 1..close].trim();
    let value = parse_color_arguments(function, body)?;
    Some((close, value))
}

fn parse_color_arguments(function: &str, body: &str) -> Option<ColorValue> {
    if body.is_empty() {
        return None;
    }
    let (channels_text, slash_alpha) = match body.split_once('/') {
        Some((channels, alpha)) => {
            if alpha.contains('/') {
                return None;
            }
            (channels.trim(), Some(alpha.trim()))
        }
        None => (body, None),
    };
    if channels_text.is_empty() {
        return None;
    }
    let comma_syntax = channels_text.contains(',');
    let channels = if comma_syntax {
        channels_text.split(',').map(str::trim).collect::<Vec<_>>()
    } else {
        channels_text.split_whitespace().collect::<Vec<_>>()
    };
    if channels.iter().any(|channel| channel.is_empty()) {
        return None;
    }
    let alpha_from_fourth = if comma_syntax && slash_alpha.is_none() && channels.len() == 4 {
        Some(channels[3])
    } else {
        None
    };
    let channel_count = if alpha_from_fourth.is_some() {
        3
    } else {
        channels.len()
    };
    if channel_count != 3 {
        return None;
    }
    let alpha = match (slash_alpha, alpha_from_fourth) {
        (Some(alpha), _) => parse_alpha(alpha)?,
        (None, Some(alpha)) => parse_alpha(alpha)?,
        (None, None) => 1.0,
    };
    if function.eq_ignore_ascii_case("rgb") || function.eq_ignore_ascii_case("rgba") {
        let red = parse_rgb_channel(channels[0])?;
        let green = parse_rgb_channel(channels[1])?;
        let blue = parse_rgb_channel(channels[2])?;
        Some(ColorValue::new(red, green, blue, alpha))
    } else {
        let hue = parse_hue(channels[0])?;
        let saturation = parse_percentage(channels[1])?;
        let lightness = parse_percentage(channels[2])?;
        let (red, green, blue) = hsl_to_rgb(hue, saturation, lightness);
        Some(ColorValue::new(red, green, blue, alpha))
    }
}

fn parse_rgb_channel(text: &str) -> Option<u8> {
    if let Some(percent) = text.strip_suffix('%') {
        let value: f32 = percent.trim().parse().ok()?;
        if !value.is_finite() {
            return None;
        }
        Some(((value / 100.0).clamp(0.0, 1.0) * 255.0).round() as u8)
    } else {
        let value: f32 = text.parse().ok()?;
        if !value.is_finite() {
            return None;
        }
        Some(value.clamp(0.0, 255.0).round() as u8)
    }
}

fn parse_percentage(text: &str) -> Option<f32> {
    let value = if let Some(percent) = text.strip_suffix('%') {
        percent.trim().parse::<f32>().ok()?
    } else {
        text.parse::<f32>().ok()?
    };
    if !value.is_finite() {
        return None;
    }
    Some((value / 100.0).clamp(0.0, 1.0))
}

fn parse_alpha(text: &str) -> Option<f32> {
    let value = if let Some(percent) = text.strip_suffix('%') {
        percent.trim().parse::<f32>().ok()? / 100.0
    } else {
        text.parse::<f32>().ok()?
    };
    if !value.is_finite() {
        return None;
    }
    Some(value.clamp(0.0, 1.0))
}

fn parse_hue(text: &str) -> Option<f32> {
    let lower = text.to_ascii_lowercase();
    let (number, factor) = if let Some(number) = lower.strip_suffix("deg") {
        (number, 1.0)
    } else if let Some(number) = lower.strip_suffix("grad") {
        (number, 0.9)
    } else if let Some(number) = lower.strip_suffix("rad") {
        (number, 180.0 / std::f32::consts::PI)
    } else if let Some(number) = lower.strip_suffix("turn") {
        (number, 360.0)
    } else {
        (lower.as_str(), 1.0)
    };
    let value: f32 = number.trim().parse().ok()?;
    if !value.is_finite() {
        return None;
    }
    Some((value * factor).rem_euclid(360.0))
}

fn named_color(name: &str) -> Option<ColorValue> {
    let lower = name.to_ascii_lowercase();
    NAMED_COLORS
        .iter()
        .find(|(candidate, _)| *candidate == lower)
        .and_then(|(_, rgb)| ColorValue::from_hex(rgb))
}

fn html_color_regions(text: &str) -> Vec<Range<usize>> {
    let bytes = text.as_bytes();
    let mut regions = Vec::new();
    let mut offset = 0;
    while offset < bytes.len() {
        if bytes[offset] != b'<' {
            offset += 1;
            continue;
        }
        if text[offset..].starts_with("<!--") {
            offset = text[offset + 4..]
                .find("-->")
                .map(|relative| offset + 4 + relative + 3)
                .unwrap_or(bytes.len());
            continue;
        }
        let tag_start = offset;
        let mut cursor = offset + 1;
        let mut quote = None;
        while cursor < bytes.len() {
            let byte = bytes[cursor];
            if let Some(active) = quote {
                if byte == active {
                    quote = None;
                }
            } else if byte == b'"' || byte == b'\'' {
                quote = Some(byte);
            } else if byte == b'>' {
                break;
            }
            cursor += 1;
        }
        if cursor >= bytes.len() {
            break;
        }
        let tag = &text[tag_start..cursor + 1];
        let after_bracket = tag[1..].trim_start();
        if after_bracket.starts_with('/') || after_bracket.starts_with('!') {
            offset = cursor + 1;
            continue;
        }
        let name_end = after_bracket
            .find(|character: char| {
                character.is_ascii_whitespace() || character == '/' || character == '>'
            })
            .unwrap_or(after_bracket.len());
        let name = &after_bracket[..name_end];
        if name.eq_ignore_ascii_case("style") {
            let content_start = cursor + 1;
            if let Some(close) = find_style_close(text, content_start) {
                regions.push(content_start..close);
                offset = text[close..]
                    .find('>')
                    .map(|relative| close + relative + 1)
                    .unwrap_or(bytes.len());
            } else {
                break;
            }
            continue;
        }
        if name.eq_ignore_ascii_case("script") {
            if let Some(close) = find_element_close(text, cursor + 1, "script") {
                offset = text[close..]
                    .find('>')
                    .map(|relative| close + relative + 1)
                    .unwrap_or(bytes.len());
            } else {
                break;
            }
            continue;
        }
        if let Some((value_start, value_end)) = style_attribute(tag) {
            regions.push(tag_start + value_start..tag_start + value_end);
        }
        offset = cursor + 1;
    }
    regions
}

fn find_style_close(text: &str, from: usize) -> Option<usize> {
    find_element_close(text, from, "style")
}

fn find_element_close(text: &str, from: usize, element: &str) -> Option<usize> {
    let haystack = text[from..].to_ascii_lowercase();
    let needle = format!("</{element}");
    let mut search = 0;
    while let Some(relative) = haystack[search..].find(&needle) {
        let start = from + search + relative;
        let after = start + needle.len();
        if text[after..]
            .chars()
            .next()
            .is_none_or(|character| character.is_ascii_whitespace() || character == '>')
        {
            return Some(start);
        }
        search += relative + needle.len();
    }
    None
}

fn style_attribute(tag: &str) -> Option<(usize, usize)> {
    let lower = tag.to_ascii_lowercase();
    let bytes = tag.as_bytes();
    let mut search = 0;
    while let Some(relative) = lower[search..].find("style") {
        let start = search + relative;
        let after_name = start + "style".len();
        let before_ok = tag[..start]
            .chars()
            .next_back()
            .is_none_or(|character| !is_ident_char(character));
        let after_ok = tag[after_name..]
            .chars()
            .next()
            .is_none_or(|character| !is_ident_char(character));
        if before_ok && after_ok {
            let mut cursor = after_name;
            while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
                cursor += 1;
            }
            if cursor < bytes.len() && bytes[cursor] == b'=' {
                cursor += 1;
                while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
                    cursor += 1;
                }
                if cursor < bytes.len() && (bytes[cursor] == b'"' || bytes[cursor] == b'\'') {
                    let quote = bytes[cursor];
                    let value_start = cursor + 1;
                    let value_end = tag[value_start..]
                        .find(quote as char)
                        .map(|relative| value_start + relative)
                        .unwrap_or(tag.len());
                    return Some((value_start, value_end));
                }
                let value_start = cursor;
                let mut value_end = cursor;
                while value_end < bytes.len()
                    && !bytes[value_end].is_ascii_whitespace()
                    && bytes[value_end] != b'>'
                    && bytes[value_end] != b'/'
                {
                    value_end += 1;
                }
                if value_end > value_start {
                    return Some((value_start, value_end));
                }
            }
        }
        search = after_name;
    }
    None
}

/// The full CSS named-colour table plus the `transparent` keyword.
const NAMED_COLORS: &[(&str, &str)] = &[
    ("aliceblue", "#f0f8ff"),
    ("antiquewhite", "#faebd7"),
    ("aqua", "#00ffff"),
    ("aquamarine", "#7fffd4"),
    ("azure", "#f0ffff"),
    ("beige", "#f5f5dc"),
    ("bisque", "#ffe4c4"),
    ("black", "#000000"),
    ("blanchedalmond", "#ffebcd"),
    ("blue", "#0000ff"),
    ("blueviolet", "#8a2be2"),
    ("brown", "#a52a2a"),
    ("burlywood", "#deb887"),
    ("cadetblue", "#5f9ea0"),
    ("chartreuse", "#7fff00"),
    ("chocolate", "#d2691e"),
    ("coral", "#ff7f50"),
    ("cornflowerblue", "#6495ed"),
    ("cornsilk", "#fff8dc"),
    ("crimson", "#dc143c"),
    ("cyan", "#00ffff"),
    ("darkblue", "#00008b"),
    ("darkcyan", "#008b8b"),
    ("darkgoldenrod", "#b8860b"),
    ("darkgray", "#a9a9a9"),
    ("darkgreen", "#006400"),
    ("darkgrey", "#a9a9a9"),
    ("darkkhaki", "#bdb76b"),
    ("darkmagenta", "#8b008b"),
    ("darkolivegreen", "#556b2f"),
    ("darkorange", "#ff8c00"),
    ("darkorchid", "#9932cc"),
    ("darkred", "#8b0000"),
    ("darksalmon", "#e9967a"),
    ("darkseagreen", "#8fbc8f"),
    ("darkslateblue", "#483d8b"),
    ("darkslategray", "#2f4f4f"),
    ("darkslategrey", "#2f4f4f"),
    ("darkturquoise", "#00ced1"),
    ("darkviolet", "#9400d3"),
    ("deeppink", "#ff1493"),
    ("deepskyblue", "#00bfff"),
    ("dimgray", "#696969"),
    ("dimgrey", "#696969"),
    ("dodgerblue", "#1e90ff"),
    ("firebrick", "#b22222"),
    ("floralwhite", "#fffaf0"),
    ("forestgreen", "#228b22"),
    ("fuchsia", "#ff00ff"),
    ("gainsboro", "#dcdcdc"),
    ("ghostwhite", "#f8f8ff"),
    ("gold", "#ffd700"),
    ("goldenrod", "#daa520"),
    ("gray", "#808080"),
    ("green", "#008000"),
    ("greenyellow", "#adff2f"),
    ("grey", "#808080"),
    ("honeydew", "#f0fff0"),
    ("hotpink", "#ff69b4"),
    ("indianred", "#cd5c5c"),
    ("indigo", "#4b0082"),
    ("ivory", "#fffff0"),
    ("khaki", "#f0e68c"),
    ("lavender", "#e6e6fa"),
    ("lavenderblush", "#fff0f5"),
    ("lawngreen", "#7cfc00"),
    ("lemonchiffon", "#fffacd"),
    ("lightblue", "#add8e6"),
    ("lightcoral", "#f08080"),
    ("lightcyan", "#e0ffff"),
    ("lightgoldenrodyellow", "#fafad2"),
    ("lightgray", "#d3d3d3"),
    ("lightgreen", "#90ee90"),
    ("lightgrey", "#d3d3d3"),
    ("lightpink", "#ffb6c1"),
    ("lightsalmon", "#ffa07a"),
    ("lightseagreen", "#20b2aa"),
    ("lightskyblue", "#87cefa"),
    ("lightslategray", "#778899"),
    ("lightslategrey", "#778899"),
    ("lightsteelblue", "#b0c4de"),
    ("lightyellow", "#ffffe0"),
    ("lime", "#00ff00"),
    ("limegreen", "#32cd32"),
    ("linen", "#faf0e6"),
    ("magenta", "#ff00ff"),
    ("maroon", "#800000"),
    ("mediumaquamarine", "#66cdaa"),
    ("mediumblue", "#0000cd"),
    ("mediumorchid", "#ba55d3"),
    ("mediumpurple", "#9370db"),
    ("mediumseagreen", "#3cb371"),
    ("mediumslateblue", "#7b68ee"),
    ("mediumspringgreen", "#00fa9a"),
    ("mediumturquoise", "#48d1cc"),
    ("mediumvioletred", "#c71585"),
    ("midnightblue", "#191970"),
    ("mintcream", "#f5fffa"),
    ("mistyrose", "#ffe4e1"),
    ("moccasin", "#ffe4b5"),
    ("navajowhite", "#ffdead"),
    ("navy", "#000080"),
    ("oldlace", "#fdf5e6"),
    ("olive", "#808000"),
    ("olivedrab", "#6b8e23"),
    ("orange", "#ffa500"),
    ("orangered", "#ff4500"),
    ("orchid", "#da70d6"),
    ("palegoldenrod", "#eee8aa"),
    ("palegreen", "#98fb98"),
    ("paleturquoise", "#afeeee"),
    ("palevioletred", "#db7093"),
    ("papayawhip", "#ffefd5"),
    ("peachpuff", "#ffdab9"),
    ("peru", "#cd853f"),
    ("pink", "#ffc0cb"),
    ("plum", "#dda0dd"),
    ("powderblue", "#b0e0e6"),
    ("purple", "#800080"),
    ("rebeccapurple", "#663399"),
    ("red", "#ff0000"),
    ("rosybrown", "#bc8f8f"),
    ("royalblue", "#4169e1"),
    ("saddlebrown", "#8b4513"),
    ("salmon", "#fa8072"),
    ("sandybrown", "#f4a460"),
    ("seagreen", "#2e8b57"),
    ("seashell", "#fff5ee"),
    ("sienna", "#a0522d"),
    ("silver", "#c0c0c0"),
    ("skyblue", "#87ceeb"),
    ("slateblue", "#6a5acd"),
    ("slategray", "#708090"),
    ("slategrey", "#708090"),
    ("snow", "#fffafa"),
    ("springgreen", "#00ff7f"),
    ("steelblue", "#4682b4"),
    ("tan", "#d2b48c"),
    ("teal", "#008080"),
    ("thistle", "#d8bfd8"),
    ("tomato", "#ff6347"),
    ("transparent", "#00000000"),
    ("turquoise", "#40e0d0"),
    ("violet", "#ee82ee"),
    ("wheat", "#f5deb3"),
    ("white", "#ffffff"),
    ("whitesmoke", "#f5f5f5"),
    ("yellow", "#ffff00"),
    ("yellowgreen", "#9acd32"),
];

const PANEL_WIDTH: f32 = 230.0;
const CONTENT_WIDTH: f32 = 200.0;
const SV_WIDTH: f32 = 200.0;
const SV_HEIGHT: f32 = 130.0;
const STRIP_HEIGHT: f32 = 12.0;
const THUMB_HEIGHT: f32 = 16.0;

const PRESETS: [[&str; 8]; 3] = [
    [
        "#000000", "#333333", "#555555", "#777777", "#999999", "#bbbbbb", "#dddddd", "#ffffff",
    ],
    [
        "#ff0000", "#ff7700", "#ffcc00", "#33cc33", "#00cccc", "#3366ff", "#7a3cff", "#ff33cc",
    ],
    [
        "#007acc", "#3178c6", "#dea584", "#f7df1e", "#61dafb", "#42b883", "#2ea44f", "#8b5cf6",
    ],
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DragTarget {
    SaturationValue,
    Hue,
    Alpha,
}

/// Events emitted by the colour picker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ColorPickerEvent {
    /// The exact CSS text to substitute for the literal's range.
    ColorChanged { text: String },
    /// The interaction was cancelled; the caller should restore the original.
    ColorCancelled,
}

/// A VS Code-style colour picker popup.
pub struct ColorPicker {
    original_text: String,
    color: ColorValue,
    hue: f32,
    saturation: f32,
    value: f32,
    alpha: f32,
    format: ColorFormat,
    hex_text: String,
    hex_selected: bool,
    hex_invalid: bool,
    focus: FocusHandle,
    drag: Option<DragTarget>,
    sv_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    hue_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    alpha_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    cancelled: bool,
    confirmed: bool,
}

impl ColorPicker {
    /// Open the picker for `original_text` (the literal being replaced).
    /// The initial output format is inferred from the literal.
    pub fn new(
        original_text: impl Into<String>,
        color: ColorValue,
        cx: &mut Context<Self>,
    ) -> Self {
        let original_text = original_text.into();
        let format = ColorFormat::for_literal(&original_text);
        Self::with_format(original_text, color, format, cx)
    }

    pub fn with_format(
        original_text: impl Into<String>,
        color: ColorValue,
        format: ColorFormat,
        cx: &mut Context<Self>,
    ) -> Self {
        let original_text = original_text.into();
        let hsv = color.to_hsv();
        let hue = if hsv.saturation == 0.0 { 0.0 } else { hsv.hue };
        Self {
            original_text,
            color,
            hue,
            saturation: hsv.saturation,
            value: hsv.value,
            alpha: color.alpha,
            format,
            hex_text: color.hex_digits(),
            hex_selected: true,
            hex_invalid: false,
            focus: cx.focus_handle().tab_stop(true),
            drag: None,
            sv_bounds: Rc::new(Cell::new(None)),
            hue_bounds: Rc::new(Cell::new(None)),
            alpha_bounds: Rc::new(Cell::new(None)),
            cancelled: false,
            confirmed: false,
        }
    }

    pub fn original_text(&self) -> &str {
        &self.original_text
    }

    pub fn color(&self) -> ColorValue {
        self.color
    }

    pub fn format(&self) -> ColorFormat {
        self.format
    }

    /// The CSS text that would currently replace the literal.
    pub fn css_text(&self) -> String {
        self.color.to_css(self.format)
    }

    pub fn hex_input(&self) -> &str {
        &self.hex_text
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled
    }

    /// Whether the last event was a confirmation (Enter, the check button, or
    /// a click outside the popup) rather than a live colour change. Callers
    /// keep the popup open for live changes and close it once confirmed.
    pub fn is_confirmed(&self) -> bool {
        self.confirmed
    }

    pub fn focus(&self, window: &mut Window, cx: &mut App) {
        window.focus(&self.focus, cx);
    }

    /// Emit `ColorCancelled`; the caller restores [`Self::original_text`].
    pub fn cancel(&mut self, cx: &mut Context<Self>) {
        if self.cancelled {
            return;
        }
        self.cancelled = true;
        self.confirmed = false;
        self.drag = None;
        cx.emit(ColorPickerEvent::ColorCancelled);
        cx.notify();
    }

    /// Emit the current text and leave the popup under the caller's control.
    pub fn commit(&mut self, cx: &mut Context<Self>) {
        self.cancelled = false;
        self.confirmed = true;
        self.emit_changed(cx);
    }

    fn emit_changed(&mut self, cx: &mut Context<Self>) {
        let text = self.css_text();
        cx.emit(ColorPickerEvent::ColorChanged { text });
        cx.notify();
    }

    fn adopt_color(&mut self, color: ColorValue) {
        let hsv = color.to_hsv();
        if hsv.saturation > 0.0 {
            self.hue = hsv.hue;
        }
        self.saturation = hsv.saturation;
        self.value = hsv.value;
        self.alpha = color.alpha;
        self.color = color;
    }

    fn refresh_hex(&mut self) {
        self.hex_text = self.color.hex_digits();
        self.hex_invalid = false;
    }

    fn set_from_hsv(&mut self, cx: &mut Context<Self>) {
        self.color = ColorValue::from_hsv(self.hue, self.saturation, self.value, self.alpha);
        self.refresh_hex();
        self.emit_changed(cx);
    }

    fn on_sv_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.focus, cx);
        self.hex_selected = false;
        self.drag = Some(DragTarget::SaturationValue);
        if let Some(bounds) = self.sv_bounds.get() {
            self.set_sv_position(event.position, bounds, cx);
        }
    }

    fn on_hue_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.focus, cx);
        self.hex_selected = false;
        self.drag = Some(DragTarget::Hue);
        if let Some(bounds) = self.hue_bounds.get() {
            self.set_hue_position(event.position, bounds, cx);
        }
    }

    fn on_alpha_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.focus, cx);
        self.hex_selected = false;
        self.drag = Some(DragTarget::Alpha);
        if let Some(bounds) = self.alpha_bounds.get() {
            self.set_alpha_position(event.position, bounds, cx);
        }
    }

    fn drag_to(
        &mut self,
        target: DragTarget,
        position: gpui::Point<Pixels>,
        cx: &mut Context<Self>,
    ) {
        match target {
            DragTarget::SaturationValue => {
                if let Some(bounds) = self.sv_bounds.get() {
                    self.set_sv_position(position, bounds, cx);
                }
            }
            DragTarget::Hue => {
                if let Some(bounds) = self.hue_bounds.get() {
                    self.set_hue_position(position, bounds, cx);
                }
            }
            DragTarget::Alpha => {
                if let Some(bounds) = self.alpha_bounds.get() {
                    self.set_alpha_position(position, bounds, cx);
                }
            }
        }
    }

    fn set_sv_position(
        &mut self,
        position: gpui::Point<Pixels>,
        bounds: Bounds<Pixels>,
        cx: &mut Context<Self>,
    ) {
        let width = f32::from(bounds.size.width).max(1.0);
        let height = f32::from(bounds.size.height).max(1.0);
        let x = (f32::from(position.x - bounds.origin.x) / width).clamp(0.0, 1.0);
        let y = (f32::from(position.y - bounds.origin.y) / height).clamp(0.0, 1.0);
        self.saturation = x;
        self.value = 1.0 - y;
        self.set_from_hsv(cx);
    }

    fn set_hue_position(
        &mut self,
        position: gpui::Point<Pixels>,
        bounds: Bounds<Pixels>,
        cx: &mut Context<Self>,
    ) {
        let width = f32::from(bounds.size.width).max(1.0);
        let x = (f32::from(position.x - bounds.origin.x) / width).clamp(0.0, 1.0);
        self.hue = (x * 360.0).rem_euclid(360.0);
        self.set_from_hsv(cx);
    }

    fn set_alpha_position(
        &mut self,
        position: gpui::Point<Pixels>,
        bounds: Bounds<Pixels>,
        cx: &mut Context<Self>,
    ) {
        let width = f32::from(bounds.size.width).max(1.0);
        let x = (f32::from(position.x - bounds.origin.x) / width).clamp(0.0, 1.0);
        self.alpha = x;
        self.color = ColorValue::from_hsv(self.hue, self.saturation, self.value, self.alpha);
        self.refresh_hex();
        self.emit_changed(cx);
    }

    fn handle_key(&mut self, event: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        match event.keystroke.key.as_str() {
            "escape" => {
                self.cancel(cx);
                cx.stop_propagation();
            }
            "enter" => {
                self.commit(cx);
                cx.stop_propagation();
            }
            "left" | "right" | "up" | "down" => {
                let step = if event.keystroke.modifiers.shift {
                    0.05
                } else {
                    0.01
                };
                match event.keystroke.key.as_str() {
                    "left" => self.saturation = (self.saturation - step).clamp(0.0, 1.0),
                    "right" => self.saturation = (self.saturation + step).clamp(0.0, 1.0),
                    "up" => self.value = (self.value + step).clamp(0.0, 1.0),
                    "down" => self.value = (self.value - step).clamp(0.0, 1.0),
                    _ => {}
                }
                self.set_from_hsv(cx);
                cx.stop_propagation();
            }
            "backspace" => {
                if self.hex_selected {
                    self.hex_text.clear();
                    self.hex_selected = false;
                } else {
                    self.hex_text.pop();
                }
                self.sync_hex(cx);
                cx.stop_propagation();
            }
            _ => {
                let Some(character) = event
                    .keystroke
                    .key_char
                    .as_deref()
                    .and_then(|text| text.chars().next())
                else {
                    return;
                };
                if character == '#' {
                    self.hex_selected = false;
                    self.hex_text.clear();
                    self.hex_invalid = false;
                    cx.notify();
                    cx.stop_propagation();
                } else if character.is_ascii_hexdigit() {
                    if self.hex_selected {
                        self.hex_text.clear();
                        self.hex_selected = false;
                    }
                    if self.hex_text.len() < 8 {
                        self.hex_text.push(character.to_ascii_lowercase());
                    }
                    self.sync_hex(cx);
                    cx.stop_propagation();
                }
            }
        }
    }

    fn sync_hex(&mut self, cx: &mut Context<Self>) {
        match parse_picker_hex(&self.hex_text) {
            Some(color) => {
                self.adopt_color(color);
                self.hex_invalid = false;
                self.emit_changed(cx);
            }
            None => {
                self.hex_invalid = !self.hex_text.is_empty();
                cx.notify();
            }
        }
    }

    fn drag_observer(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let weak = cx.weak_entity();
        gpui::canvas(
            |_, _, _| {},
            move |_, _, window, _| {
                let movement = weak.clone();
                window.on_mouse_event(move |event: &MouseMoveEvent, phase, _, cx| {
                    if !phase.capture() {
                        return;
                    }
                    let Some(target) = movement
                        .read_with(cx, |picker, _| picker.drag)
                        .ok()
                        .flatten()
                    else {
                        return;
                    };
                    if event.pressed_button != Some(MouseButton::Left) {
                        let _ = movement.update(cx, |picker, cx| {
                            if picker.drag.take().is_some() {
                                cx.notify();
                            }
                        });
                        return;
                    }
                    let _ = movement
                        .update(cx, |picker, cx| picker.drag_to(target, event.position, cx));
                });
                let release = weak.clone();
                window.on_mouse_event(move |_: &MouseUpEvent, phase, _, cx| {
                    if !phase.capture() {
                        return;
                    }
                    let _ = release.update(cx, |picker, cx| {
                        if picker.drag.take().is_some() {
                            cx.notify();
                        }
                    });
                });
            },
        )
        .absolute()
        .inset_0()
        .into_any_element()
    }
}

impl Focusable for ColorPicker {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl EventEmitter<ColorPickerEvent> for ColorPicker {}

impl Render for ColorPicker {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::default();
        let hue_color = ColorValue::from_hsv(self.hue, 1.0, 1.0, 1.0).to_rgba();
        let sv_x = (self.saturation * SV_WIDTH - 6.5).clamp(0.0, SV_WIDTH - 13.0);
        let sv_y = ((1.0 - self.value) * SV_HEIGHT - 6.5).clamp(0.0, SV_HEIGHT - 13.0);
        let hue_x = ((self.hue.rem_euclid(360.0) / 360.0) * (CONTENT_WIDTH - 4.0))
            .clamp(0.0, CONTENT_WIDTH - 4.0);
        let alpha_x = (self.alpha * (CONTENT_WIDTH - 4.0)).clamp(0.0, CONTENT_WIDTH - 4.0);

        let sv_bounds = self.sv_bounds.clone();
        let sv = div()
            .id("color-picker-sv")
            .debug_selector(|| "color-picker-sv".into())
            .relative()
            .w(px(SV_WIDTH))
            .h(px(SV_HEIGHT))
            .rounded(px(7.0))
            .border_1()
            .border_color(theme.border)
            .overflow_hidden()
            .bg(hue_color)
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_sv_mouse_down))
            .child(div().absolute().inset_0().bg(linear_gradient(
                90.0,
                linear_color_stop(theme::rgba(255, 255, 255, 1.0), 0.0),
                linear_color_stop(theme::rgba(255, 255, 255, 0.0), 1.0),
            )))
            .child(div().absolute().inset_0().bg(linear_gradient(
                180.0,
                linear_color_stop(theme::rgba(0, 0, 0, 0.0), 0.0),
                linear_color_stop(theme::rgba(0, 0, 0, 1.0), 1.0),
            )))
            .child(
                div()
                    .id("color-picker-sv-cursor")
                    .debug_selector(|| "color-picker-sv-cursor".into())
                    .absolute()
                    .left(px(sv_x))
                    .top(px(sv_y))
                    .size(px(13.0))
                    .rounded(px(999.0))
                    .border_2()
                    .border_color(theme::rgba(255, 255, 255, 0.95))
                    .shadow(theme.small_shadow()),
            )
            .child(
                gpui::canvas(
                    move |bounds, _, _| sv_bounds.set(Some(bounds)),
                    |_, _, _, _| {},
                )
                .absolute()
                .inset_0(),
            );

        let hue_bounds = self.hue_bounds.clone();
        let hue = div()
            .relative()
            .w(px(CONTENT_WIDTH))
            .h(px(THUMB_HEIGHT))
            .child(
                div()
                    .id("color-picker-hue")
                    .debug_selector(|| "color-picker-hue".into())
                    .absolute()
                    .top(px(2.0))
                    .w_full()
                    .h(px(STRIP_HEIGHT))
                    .rounded(px(6.0))
                    .overflow_hidden()
                    .on_mouse_down(MouseButton::Left, cx.listener(Self::on_hue_mouse_down))
                    .child(
                        gpui::canvas(
                            move |bounds, _, _| hue_bounds.set(Some(bounds)),
                            |bounds, _, window, _| paint_hue_strip(bounds, window),
                        )
                        .absolute()
                        .inset_0(),
                    ),
            )
            .child(
                div()
                    .id("color-picker-hue-thumb")
                    .debug_selector(|| "color-picker-hue-thumb".into())
                    .absolute()
                    .left(px(hue_x))
                    .top(px(2.0))
                    .w(px(4.0))
                    .h(px(STRIP_HEIGHT))
                    .rounded(px(2.0))
                    .bg(theme.elevated)
                    .border_1()
                    .border_color(theme.border_strong)
                    .shadow(theme.small_shadow()),
            );

        let alpha_bounds = self.alpha_bounds.clone();
        let alpha_color = theme::rgba(self.color.red, self.color.green, self.color.blue, 1.0);
        let alpha = div()
            .relative()
            .w(px(CONTENT_WIDTH))
            .h(px(THUMB_HEIGHT))
            .child(
                div()
                    .id("color-picker-alpha")
                    .debug_selector(|| "color-picker-alpha".into())
                    .absolute()
                    .top(px(2.0))
                    .w_full()
                    .h(px(STRIP_HEIGHT))
                    .rounded(px(6.0))
                    .overflow_hidden()
                    .on_mouse_down(MouseButton::Left, cx.listener(Self::on_alpha_mouse_down))
                    .child(
                        gpui::canvas(
                            move |bounds, _, _| alpha_bounds.set(Some(bounds)),
                            move |bounds, _, window, _| paint_checkerboard(bounds, &theme, window),
                        )
                        .absolute()
                        .inset_0(),
                    )
                    .child(div().absolute().inset_0().bg(linear_gradient(
                        90.0,
                        linear_color_stop(alpha_color.opacity(0.0), 0.0),
                        linear_color_stop(alpha_color, 1.0),
                    ))),
            )
            .child(
                div()
                    .id("color-picker-alpha-thumb")
                    .debug_selector(|| "color-picker-alpha-thumb".into())
                    .absolute()
                    .left(px(alpha_x))
                    .top(px(2.0))
                    .w(px(4.0))
                    .h(px(STRIP_HEIGHT))
                    .rounded(px(2.0))
                    .bg(theme.elevated)
                    .border_1()
                    .border_color(theme.border_strong)
                    .shadow(theme.small_shadow()),
            );

        let hex = div()
            .id("color-picker-hex")
            .debug_selector(|| "color-picker-hex".into())
            .w(px(CONTENT_WIDTH))
            .h(px(27.0))
            .flex()
            .items_center()
            .rounded(px(6.0))
            .border_1()
            .border_color(if self.hex_invalid {
                theme.red
            } else if self.hex_selected {
                theme.accent
            } else {
                theme.border
            })
            .bg(theme.inset)
            .cursor(CursorStyle::IBeam)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|picker, _, window, cx| {
                    picker.hex_selected = true;
                    window.focus(&picker.focus, cx);
                    cx.notify();
                }),
            )
            .child(
                div()
                    .pl(px(8.0))
                    .pr(px(2.0))
                    .text_size(px(11.0))
                    .text_color(theme.faint)
                    .child("#"),
            )
            .child(
                div()
                    .flex_1()
                    .text_size(px(11.0))
                    .font_family(theme::FONT_MONO)
                    .text_color(if self.hex_invalid {
                        theme.red
                    } else {
                        theme.text
                    })
                    .child(SharedString::from(self.hex_text.clone())),
            );

        let mut preset_rows = div().w(px(CONTENT_WIDTH)).flex().flex_col().gap(px(6.0));
        for (row_index, row) in PRESETS.iter().enumerate() {
            let mut preset_row = div().flex().flex_row().gap(px(6.0)).justify_center();
            for (column, hex_code) in row.iter().enumerate() {
                let color = ColorValue::from_hex(hex_code).expect("static preset colour");
                let selected = color == self.color;
                preset_row = preset_row.child(
                    div()
                        .id(("color-picker-preset", row_index * 8 + column))
                        .role(Role::Button)
                        .aria_label(format!("Use {hex_code}"))
                        .size(px(16.0))
                        .rounded(px(4.0))
                        .bg(color.to_rgba())
                        .border_1()
                        .border_color(if selected {
                            theme.text
                        } else {
                            theme.border_soft
                        })
                        .cursor_pointer()
                        .hover(|style| style.border_color(theme.text))
                        .on_click(cx.listener(move |picker, _, _, cx| {
                            picker.adopt_color(color);
                            picker.refresh_hex();
                            picker.hex_selected = false;
                            picker.emit_changed(cx);
                        })),
                );
            }
            preset_rows = preset_rows.child(preset_row);
        }

        let format_label = format!("{} \u{25be}", self.format.label());
        let footer = div()
            .w(px(CONTENT_WIDTH))
            .h(px(24.0))
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .child(
                div()
                    .id("color-picker-format")
                    .debug_selector(|| "color-picker-format".into())
                    .role(Role::Button)
                    .aria_label("Change colour format")
                    .h(px(22.0))
                    .px(px(7.0))
                    .flex()
                    .items_center()
                    .rounded(px(5.0))
                    .border_1()
                    .border_color(theme.border_soft)
                    .bg(theme.inset)
                    .text_size(px(10.5))
                    .text_color(theme.dim)
                    .cursor_pointer()
                    .hover(|style| style.bg(theme.selected).text_color(theme.text))
                    .on_click(cx.listener(|picker, _, _, cx| {
                        picker.format = picker.format.next();
                        picker.emit_changed(cx);
                    }))
                    .child(format_label),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(5.0))
                    .child(
                        div()
                            .id("color-picker-cancel")
                            .debug_selector(|| "color-picker-cancel".into())
                            .role(Role::Button)
                            .aria_label("Cancel colour edit")
                            .size(px(22.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(5.0))
                            .text_size(px(14.0))
                            .text_color(theme.dim)
                            .cursor_pointer()
                            .hover(|style| style.bg(theme.inset).text_color(theme.text))
                            .on_click(cx.listener(|picker, _, _, cx| picker.cancel(cx)))
                            .child("\u{00d7}"),
                    )
                    .child(
                        div()
                            .id("color-picker-confirm")
                            .debug_selector(|| "color-picker-confirm".into())
                            .role(Role::Button)
                            .aria_label("Apply colour")
                            .size(px(22.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(5.0))
                            .bg(theme.accent)
                            .text_size(px(13.0))
                            .text_color(theme.send_ink)
                            .cursor_pointer()
                            .hover(|style| style.opacity(0.85))
                            .on_click(cx.listener(|picker, _, _, cx| picker.commit(cx)))
                            .child("\u{2713}"),
                    ),
            );

        div()
            .id("color-picker")
            .debug_selector(|| "color-picker-panel".into())
            .role(Role::Region)
            .aria_label("Colour picker")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::handle_key))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|picker, _, window, cx| {
                    window.focus(&picker.focus, cx);
                    // The picker is mounted inside the editor; keep its clicks
                    // from also resolving to a caret placement there.
                    cx.stop_propagation();
                }),
            )
            // VS Code commits when the popup loses the interaction; only
            // Escape and the explicit close button restore the original.
            .on_mouse_down_out(cx.listener(|picker, _, _, cx| picker.commit(cx)))
            .w(px(PANEL_WIDTH))
            .flex()
            .flex_col()
            .items_center()
            .gap(px(8.0))
            .p(px(10.0))
            .rounded(px(8.0))
            .border_1()
            .border_color(theme.border_strong)
            .bg(theme.elevated)
            .shadow(theme.small_shadow())
            .font_family(theme::FONT_UI)
            .text_color(theme.text)
            .child(sv)
            .child(hue)
            .child(alpha)
            .child(hex)
            .child(preset_rows)
            .child(footer)
            .child(self.drag_observer(cx))
    }
}

fn parse_picker_hex(text: &str) -> Option<ColorValue> {
    let digits = text.strip_prefix('#').unwrap_or(text);
    if matches!(digits.len(), 3 | 6 | 8) {
        ColorValue::from_hex(digits)
    } else {
        None
    }
}

fn paint_hue_strip(bounds: Bounds<Pixels>, window: &mut Window) {
    const SEGMENTS: usize = 48;
    let width = f32::from(bounds.size.width);
    for segment in 0..SEGMENTS {
        let start = width * segment as f32 / SEGMENTS as f32;
        let end = width * (segment + 1) as f32 / SEGMENTS as f32;
        let hue = segment as f32 / SEGMENTS as f32 * 360.0;
        let color = ColorValue::from_hsv(hue, 1.0, 1.0, 1.0).to_rgba();
        window.paint_quad(fill(
            Bounds::new(
                point(bounds.origin.x + px(start), bounds.origin.y),
                size(px((end - start).max(1.0) + 0.5), bounds.size.height),
            ),
            color,
        ));
    }
}

fn paint_checkerboard(bounds: Bounds<Pixels>, theme: &Theme, window: &mut Window) {
    const CELL: f32 = 6.0;
    let width = f32::from(bounds.size.width);
    let height = f32::from(bounds.size.height);
    window.paint_quad(fill(bounds, theme.inset));
    let columns = (width / CELL).ceil() as usize;
    let rows = (height / CELL).ceil() as usize;
    for row in 0..rows {
        for column in 0..columns {
            if (row + column) % 2 == 0 {
                continue;
            }
            let x = column as f32 * CELL;
            let y = row as f32 * CELL;
            window.paint_quad(fill(
                Bounds::new(
                    point(bounds.origin.x + px(x), bounds.origin.y + px(y)),
                    size(px((width - x).min(CELL)), px((height - y).min(CELL))),
                ),
                theme.border_soft,
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{Modifiers, TestAppContext, VisualTestContext};
    use std::{cell::RefCell, rc::Rc};

    fn detected(text: &str, extension: &str) -> Vec<(Range<usize>, ColorValue)> {
        detect_color_literals(text, extension)
            .into_iter()
            .map(|literal| (literal.range, literal.value))
            .collect()
    }

    #[test]
    fn detects_every_hex_form_and_rejects_invalid_runs() {
        let text = "#abc #abcd #AABBCC #aabbccdd #ff #fffff #ggg #12345 #1234567 #abcdef0";
        let literals = detected(text, "css");
        assert_eq!(literals.len(), 4, "{literals:?}");
        assert_eq!(literals[0].1, ColorValue::new(170, 187, 204, 1.0));
        assert_eq!(literals[1].1, ColorValue::new(170, 187, 204, 221.0 / 255.0));
        assert_eq!(literals[2].1, ColorValue::new(170, 187, 204, 1.0));
        assert_eq!(literals[3].1, ColorValue::new(170, 187, 204, 221.0 / 255.0));
        for (range, _) in &literals {
            assert!(text[range.clone()].starts_with('#'));
        }
    }

    #[test]
    fn detects_rgb_rgba_hsl_and_hsla_syntax_variants() {
        let text = r#"
            a { color: rgb(1, 2, 3); }
            b { color: rgba(255, 0, 10, 0.5); }
            c { color: rgb(100% 0% 0%); }
            d { color: rgb(255 0 0 / 50%); }
            e { color: rgba(255 0 0 / .5); }
            f { color: hsl(120, 100%, 50%); }
            g { color: hsla(120deg 100% 50% / 0.25); }
            h { color: hsl(0.5turn 100% 50%); }
            i { color: hsl(3.14159rad 100% 50%); }
        "#;
        let literals = detected(text, "css");
        assert_eq!(literals.len(), 9, "{literals:?}");
        assert_eq!(literals[0].1, ColorValue::new(1, 2, 3, 1.0));
        assert_eq!(literals[1].1, ColorValue::new(255, 0, 10, 0.5));
        assert_eq!(literals[2].1, ColorValue::new(255, 0, 0, 1.0));
        assert_eq!(literals[3].1, ColorValue::new(255, 0, 0, 0.5));
        assert_eq!(literals[4].1, ColorValue::new(255, 0, 0, 0.5));
        assert_eq!(literals[5].1, ColorValue::new(0, 255, 0, 1.0));
        assert_eq!(literals[6].1, ColorValue::new(0, 255, 0, 0.25));
        assert_eq!(literals[7].1, ColorValue::new(0, 255, 255, 1.0));
        assert_eq!(literals[8].1, ColorValue::new(0, 255, 255, 1.0));
    }

    #[test]
    fn named_colours_require_whole_identifiers() {
        let text = "color: gray; background: RebeccaPurple; border-color: red; mycolor: blue; red-ish: green;";
        let literals = detected(text, "css");
        let names = literals
            .iter()
            .map(|(range, _)| &text[range.clone()])
            .collect::<Vec<_>>();
        assert_eq!(
            names,
            vec!["gray", "RebeccaPurple", "red", "blue", "green"],
            "{literals:?}"
        );
        assert!(!names.contains(&"color"));
        assert_eq!(literals[0].1, ColorValue::new(128, 128, 128, 1.0));
        assert_eq!(literals[1].1, ColorValue::new(102, 51, 153, 1.0));
    }

    #[test]
    fn comments_strings_and_urls_are_skipped() {
        let text = r##"
            .a { color: red; }
            /* background: #fff; color: blue; */
            // border: 1px solid #0f0;
            .b { content: "#fff"; background: url(red.png); }
            .c { background: url(#fff); color: #abc; }
        "##;
        let literals = detected(text, "scss");
        let values = literals
            .iter()
            .map(|(range, _)| &text[range.clone()])
            .collect::<Vec<_>>();
        assert_eq!(values, vec!["red", "#abc"], "{literals:?}");
    }

    #[test]
    fn ranges_are_exact_on_a_multiline_fixture() {
        let text = ".card {\n  color: #0af;\n  background: rgb(10, 20, 30);\n  border-color: RebeccaPurple;\n}\n";
        let literals = detect_color_literals(text, "css");
        assert_eq!(literals.len(), 3);
        assert_eq!(&text[literals[0].range.clone()], "#0af");
        assert_eq!(&text[literals[1].range.clone()], "rgb(10, 20, 30)");
        assert_eq!(&text[literals[2].range.clone()], "RebeccaPurple");
        let mut sorted = literals.clone();
        sorted.sort_by_key(|literal| literal.range.start);
        assert_eq!(literals, sorted);
        assert_eq!(
            color_literal_at(&literals, literals[1].range.start + 2),
            Some(&literals[1])
        );
        assert_eq!(color_literal_at(&literals, 0), None);
    }

    #[test]
    fn html_style_attributes_and_style_blocks_only() {
        let text = r#"
            <!doctype html>
            <p>red #fff</p>
            <div style="color: #fff; background: rgb(1, 2, 3)">hello</div>
            <div data-style="color: blue">no</div>
            <style>
              .a { color: hsl(0, 100%, 50%); }
            </style>
        "#;
        let literals = detected(text, "html");
        let values = literals
            .iter()
            .map(|(range, _)| &text[range.clone()])
            .collect::<Vec<_>>();
        assert_eq!(values, vec!["#fff", "rgb(1, 2, 3)", "hsl(0, 100%, 50%)"]);
        assert!(detected(text, "txt").is_empty());
        assert!(
            !detected(text, "js")
                .iter()
                .any(|(range, _)| text[range.clone()].eq("#fff"))
        );
    }

    #[test]
    fn extension_gate_accepts_dotted_and_uppercase_names() {
        assert!(is_color_document(".CSS"));
        assert!(is_color_document("scss"));
        assert!(is_color_document("HTML"));
        assert!(!is_color_document("rs"));
        assert_eq!(detected("color: red", "rs").len(), 0);
        assert_eq!(detected("color: red", ".less").len(), 1);
    }

    #[test]
    fn hex_expansion_alpha_and_format_rendering() {
        assert_eq!(
            ColorValue::from_hex("#abc"),
            Some(ColorValue::new(0xaa, 0xbb, 0xcc, 1.0))
        );
        assert_eq!(
            ColorValue::from_hex("abcd"),
            Some(ColorValue::new(0xaa, 0xbb, 0xcc, 0xdd as f32 / 255.0))
        );
        assert_eq!(ColorValue::from_hex("#abcd").unwrap().to_hex(), "#aabbccdd");
        assert_eq!(
            ColorValue::new(255, 0, 0, 0.5).to_css(ColorFormat::Hex),
            "#ff000080"
        );
        assert_eq!(
            ColorValue::new(255, 0, 0, 0.5).to_css(ColorFormat::Rgb),
            "rgba(255, 0, 0, 0.5)"
        );
        assert_eq!(
            ColorValue::new(255, 0, 0, 0.5).to_css(ColorFormat::Hsl),
            "hsla(0, 100%, 50%, 0.5)"
        );
        assert_eq!(
            ColorValue::new(0, 128, 255, 1.0).to_css(ColorFormat::Rgb),
            "rgb(0, 128, 255)"
        );
        assert_eq!(
            ColorValue::new(0, 128, 255, 1.0).to_css(ColorFormat::Hsl),
            "hsl(210, 100%, 50%)"
        );
        assert_eq!(ColorValue::from_hex("#12345"), None);
        assert_eq!(ColorValue::from_hex("#ggg"), None);
    }

    #[test]
    fn hsv_round_trips_every_channel() {
        for (red, green, blue) in [
            (255u8, 0u8, 0u8),
            (0, 255, 0),
            (0, 0, 255),
            (18, 52, 86),
            (128, 64, 192),
            (255, 255, 255),
            (0, 0, 0),
            (127, 127, 127),
        ] {
            let original = ColorValue::new(red, green, blue, 1.0);
            let hsv = original.to_hsv();
            let round_trip = hsv.to_color(1.0);
            assert_eq!(
                (round_trip.red, round_trip.green, round_trip.blue),
                (red, green, blue),
                "round trip for {original:?} via {hsv:?}"
            );
        }
        assert_eq!(ColorValue::new(255, 0, 0, 1.0).to_hsv().hue, 0.0);
        assert_eq!(ColorValue::new(0, 255, 0, 1.0).to_hsv().hue, 120.0);
        assert_eq!(ColorValue::new(255, 255, 255, 1.0).to_hsv().saturation, 0.0);
    }

    fn open<'a>(
        cx: &'a mut TestAppContext,
        original: &str,
    ) -> (gpui::Entity<ColorPicker>, &'a mut VisualTestContext) {
        let color = ColorValue::from_hex(original).expect("fixture colour");
        let (picker, visual) = cx.add_window_view(|_, cx| ColorPicker::new(original, color, cx));
        visual.simulate_resize(size(px(420.0), px(520.0)));
        draw(visual, &picker);
        let focus = picker.read_with(visual, |picker, _| picker.focus.clone());
        visual.update(|window, cx| window.focus(&focus, cx));
        (picker, visual)
    }

    fn draw(cx: &mut VisualTestContext, picker: &gpui::Entity<ColorPicker>) {
        cx.draw(
            point(px(0.0), px(0.0)),
            size(px(420.0), px(520.0)),
            |_, _| picker.clone().into_any_element(),
        );
    }

    fn subscribe(
        picker: &gpui::Entity<ColorPicker>,
        cx: &mut VisualTestContext,
    ) -> Rc<RefCell<Vec<ColorPickerEvent>>> {
        let events = Rc::new(RefCell::new(Vec::new()));
        let sink = events.clone();
        picker.update(cx, |_, cx| {
            let this = cx.entity();
            cx.subscribe(
                &this,
                move |_: &mut ColorPicker, _, event: &ColorPickerEvent, _| {
                    sink.borrow_mut().push(event.clone());
                },
            )
            .detach();
        });
        events
    }

    fn last_changed(events: &Rc<RefCell<Vec<ColorPickerEvent>>>) -> Option<String> {
        events.borrow().iter().rev().find_map(|event| match event {
            ColorPickerEvent::ColorChanged { text } => Some(text.clone()),
            ColorPickerEvent::ColorCancelled => None,
        })
    }

    #[gpui::test]
    fn dragging_sv_square_changes_emitted_text(cx: &mut TestAppContext) {
        let (picker, cx) = open(cx, "#ff0000");
        let events = subscribe(&picker, cx);

        let sv = cx.debug_bounds("color-picker-sv").expect("sv square");
        cx.simulate_mouse_down(
            point(sv.left() + px(10.0), sv.top() + px(10.0)),
            MouseButton::Left,
            Modifiers::default(),
        );
        cx.simulate_mouse_move(
            point(sv.right() - px(0.1), sv.bottom() - px(0.1)),
            MouseButton::Left,
            Modifiers::default(),
        );
        assert_eq!(last_changed(&events).as_deref(), Some("#000000"));
        assert_eq!(
            picker.read_with(cx, |picker, _| picker.css_text()),
            "#000000"
        );
    }

    #[gpui::test]
    fn dragging_hue_strip_changes_emitted_text(cx: &mut TestAppContext) {
        let (picker, cx) = open(cx, "#ff0000");
        let events = subscribe(&picker, cx);
        let hue = cx.debug_bounds("color-picker-hue").expect("hue strip");
        let third = f32::from(hue.size.width) / 3.0;
        cx.simulate_mouse_down(
            point(hue.left() + px(third), hue.center().y),
            MouseButton::Left,
            Modifiers::default(),
        );
        assert_eq!(last_changed(&events).as_deref(), Some("#00ff00"));
    }

    #[gpui::test]
    fn dragging_alpha_strip_emits_alpha_hex(cx: &mut TestAppContext) {
        let (picker, cx) = open(cx, "#ff0000");
        let events = subscribe(&picker, cx);
        let alpha = cx.debug_bounds("color-picker-alpha").expect("alpha strip");
        cx.simulate_mouse_down(alpha.center(), MouseButton::Left, Modifiers::default());
        assert_eq!(last_changed(&events).as_deref(), Some("#ff000080"));
        assert_eq!(picker.read_with(cx, |picker, _| picker.color().alpha), 0.5);
    }

    #[gpui::test]
    fn typing_hex_updates_preview_and_invalid_input_keeps_last_colour(cx: &mut TestAppContext) {
        let (picker, cx) = open(cx, "#ff0000");
        let events = subscribe(&picker, cx);
        let field = cx.debug_bounds("color-picker-hex").expect("hex field");
        cx.simulate_click(field.center(), Modifiers::default());
        cx.simulate_input("00ff00");
        assert_eq!(
            picker.read_with(cx, |picker, _| picker.color()),
            ColorValue::new(0, 255, 0, 1.0)
        );
        assert_eq!(last_changed(&events).as_deref(), Some("#00ff00"));

        let field = cx.debug_bounds("color-picker-hex").expect("hex field");
        cx.simulate_click(field.center(), Modifiers::default());
        cx.simulate_input("12345");
        assert_eq!(
            picker.read_with(cx, |picker, _| picker.color()),
            ColorValue::new(0x11, 0x22, 0x33, 1.0),
            "a 4/5-digit hex is invalid; the last valid 3-digit colour stays"
        );
    }

    #[gpui::test]
    fn escape_cancels_and_exposes_original_text(cx: &mut TestAppContext) {
        let (picker, cx) = open(cx, "#ff0000");
        let events = subscribe(&picker, cx);
        cx.simulate_keystrokes("escape");
        assert_eq!(
            events.borrow().last(),
            Some(&ColorPickerEvent::ColorCancelled)
        );
        assert_eq!(
            picker.read_with(cx, |picker, _| picker.original_text().to_owned()),
            "#ff0000"
        );
        assert!(picker.read_with(cx, |picker, _| picker.is_cancelled()));
    }

    #[gpui::test]
    fn enter_commits_the_current_text(cx: &mut TestAppContext) {
        let (picker, cx) = open(cx, "#abc");
        let events = subscribe(&picker, cx);
        let field = cx.debug_bounds("color-picker-hex").expect("hex field");
        cx.simulate_click(field.center(), Modifiers::default());
        cx.simulate_input("123456");
        cx.simulate_keystrokes("enter");
        assert_eq!(
            last_changed(&events).as_deref(),
            Some("#123456"),
            "Enter emits the current colour"
        );
    }

    #[gpui::test]
    fn picker_lays_out_without_clipping(cx: &mut TestAppContext) {
        let (picker, cx) = open(cx, "#3366ff");
        assert_eq!(
            picker.read_with(cx, |picker, _| picker.format()),
            ColorFormat::Hex
        );
        let panel = cx.debug_bounds("color-picker-panel").expect("panel");
        assert!((f32::from(panel.size.width) - 230.0).abs() <= 1.0);
        for selector in [
            "color-picker-sv",
            "color-picker-hue",
            "color-picker-alpha",
            "color-picker-hex",
        ] {
            let bounds = cx.debug_bounds(selector).expect(selector);
            assert!(
                bounds.left() >= panel.left() - px(0.5)
                    && bounds.right() <= panel.right() + px(0.5)
                    && bounds.top() >= panel.top() - px(0.5)
                    && bounds.bottom() <= panel.bottom() + px(0.5),
                "{selector} {bounds:?} must fit inside {panel:?}"
            );
        }
        let sv = cx.debug_bounds("color-picker-sv").unwrap();
        assert!((f32::from(sv.size.width) - 200.0).abs() <= 1.0);
        assert!((f32::from(sv.size.height) - 130.0).abs() <= 1.0);
        let hue = cx.debug_bounds("color-picker-hue").unwrap();
        let alpha = cx.debug_bounds("color-picker-alpha").unwrap();
        assert!((f32::from(hue.size.height) - 12.0).abs() <= 1.0);
        assert!((f32::from(alpha.size.height) - 12.0).abs() <= 1.0);
    }

    #[gpui::test]
    fn format_toggle_cycles_and_emits_selected_syntax(cx: &mut TestAppContext) {
        let (picker, cx) = open(cx, "#ff0000");
        let events = subscribe(&picker, cx);
        let format = cx
            .debug_bounds("color-picker-format")
            .expect("format button");
        cx.simulate_click(format.center(), Modifiers::default());
        assert_eq!(
            picker.read_with(cx, |picker, _| picker.format()),
            ColorFormat::Rgb
        );
        assert_eq!(last_changed(&events).as_deref(), Some("rgb(255, 0, 0)"));
        let format = cx.debug_bounds("color-picker-format").unwrap();
        cx.simulate_click(format.center(), Modifiers::default());
        assert_eq!(last_changed(&events).as_deref(), Some("hsl(0, 100%, 50%)"));
    }
}
