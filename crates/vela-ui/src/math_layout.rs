//! Structured native layout for display math. Source renders KaTeX HTML; this
//! module parses the same TeX subset into an AST and lays it out with native
//! boxes: stacked fractions, radicals, script sizing and offsets, big-operator
//! limits, matrices with column alignment, stretched delimiters, accents,
//! braces, boxes and TeX atom spacing. Inline math still renders through
//! [`crate::math`] as math-font text runs.
use super::*;
use crate::math::MATH_FONT;

/// KaTeX renders `.katex` at `1.21em` of the surrounding prose and uses a
/// `1.2` line box; the Markdown body is 14px in Source and native.
const BASE_SIZE: f32 = 14.0 * 1.21;
const LINE: f32 = 1.2;
const SCRIPT_SCALE: f32 = 0.7;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Family {
    Math,
    Sans,
    Mono,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct MathStyle {
    weight: FontWeight,
    italic: bool,
    family: Family,
    color: Option<gpui::Rgba>,
}

impl Default for MathStyle {
    fn default() -> Self {
        Self {
            weight: FontWeight::NORMAL,
            italic: false,
            family: Family::Math,
            color: None,
        }
    }
}

impl MathStyle {
    fn font(&self) -> Font {
        match self.family {
            Family::Math => Font {
                family: MATH_FONT.into(),
                ..theme::agent_font()
            },
            Family::Sans => theme::agent_font(),
            Family::Mono => theme::source_editor_font(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ColumnAlign {
    Start,
    Center,
    End,
}

#[derive(Clone, Debug, PartialEq)]
enum MathNode {
    Row(Vec<MathNode>),
    Text(String),
    /// A log-like operator name (`\log`, `\lim`) rendered upright with operator
    /// spacing and, for limit operators, above/below scripts.
    Operator(String),
    Space(f32),
    Frac {
        num: Box<MathNode>,
        den: Box<MathNode>,
        bar: bool,
    },
    Sqrt {
        index: Option<Box<MathNode>>,
        body: Box<MathNode>,
    },
    Script {
        base: Box<MathNode>,
        sup: Option<Box<MathNode>>,
        sub: Option<Box<MathNode>>,
    },
    Limits {
        base: Box<MathNode>,
        upper: Option<Box<MathNode>>,
        lower: Option<Box<MathNode>>,
    },
    Delimited {
        left: String,
        right: String,
        body: Box<MathNode>,
    },
    Matrix {
        rows: Vec<Vec<MathNode>>,
        left: String,
        right: String,
        align: Vec<ColumnAlign>,
    },
    Accent {
        body: Box<MathNode>,
        mark: &'static str,
        above: bool,
    },
    Overline {
        body: Box<MathNode>,
        above: bool,
    },
    Brace {
        body: Box<MathNode>,
        upper: Option<Box<MathNode>>,
        lower: Option<Box<MathNode>>,
        over: bool,
    },
    Boxed {
        body: Box<MathNode>,
    },
    Cancel {
        body: Box<MathNode>,
    },
    Sized {
        body: Box<MathNode>,
        scale: f32,
    },
    Styled {
        body: Box<MathNode>,
        style: MathStyle,
    },
    Phantom {
        body: Box<MathNode>,
    },
    Stack {
        rows: Vec<MathNode>,
    },
}

/// TeX atom classes drive the inter-atom spacing table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Class {
    Ord,
    Op,
    Bin,
    Rel,
    Open,
    Close,
    Punct,
    Inner,
}

impl Class {
    fn index(self) -> usize {
        self as usize
    }
}

/// TeXbook chapter 18 spacing table in mu: 1 = thin (3mu), 2 = medium (4mu),
/// 3 = thick (5mu). Explicit `\,`-style spaces are separate nodes.
const SPACING: [[u8; 8]; 8] = [
    /* Ord   */ [0, 1, 2, 3, 0, 0, 0, 1],
    /* Op    */ [1, 1, 2, 3, 0, 0, 0, 1],
    /* Bin   */ [2, 2, 0, 0, 2, 0, 2, 2],
    /* Rel   */ [3, 3, 0, 0, 3, 0, 3, 3],
    /* Open  */ [0, 0, 0, 0, 0, 0, 0, 0],
    /* Close */ [0, 1, 2, 3, 0, 0, 0, 1],
    /* Punct */ [1, 1, 0, 1, 1, 1, 1, 1],
    /* Inner */ [1, 1, 2, 3, 1, 0, 2, 1],
];

const MU_PER_EM: f32 = 18.0;

pub(super) fn block(tex: &str, key: &str, theme: &Theme) -> AnyElement {
    let id = format!("math-block:{key}");
    let debug = id.clone();
    let spoken = crate::math::render(tex);
    let node = parse(tex);
    let mut renderer = Renderer {
        theme,
        key,
        counts: std::collections::HashMap::new(),
    };
    let body = renderer.node(&node, BASE_SIZE, &MathStyle::default());
    div()
        .id(SharedString::from(id))
        .debug_selector(move || debug.clone())
        .role(gpui::Role::Math)
        .aria_label(SharedString::from(format!("Math: {spoken}")))
        .aria_description(SharedString::from(format!("TeX: {tex}")))
        .w_full()
        .min_w_0()
        .flex()
        .justify_center()
        .py(px(BASE_SIZE))
        .text_color(theme.text)
        .font(MathStyle::default().font())
        .text_size(px(BASE_SIZE))
        .line_height(px(BASE_SIZE * LINE))
        .child(body)
        .into_any_element()
}

// ---------------------------------------------------------------------------
// Parser
// ---------------------------------------------------------------------------

fn parse(tex: &str) -> MathNode {
    let mut parser = Parser {
        chars: tex.chars().collect(),
        index: 0,
    };
    parser.row(Stop::End)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Stop {
    End,
    Brace,
    Bracket,
    Right,
    Cell,
}

struct Parser {
    chars: Vec<char>,
    index: usize,
}

impl Parser {
    fn peek(&self) -> Option<char> {
        self.chars.get(self.index).copied()
    }

    fn peek_at(&self, offset: usize) -> Option<char> {
        self.chars.get(self.index + offset).copied()
    }

    fn bump(&mut self) -> Option<char> {
        let ch = self.peek();
        if ch.is_some() {
            self.index += 1;
        }
        ch
    }

    fn skip_space(&mut self) {
        while self.peek().is_some_and(char::is_whitespace) {
            self.index += 1;
        }
    }

    fn at_end(&self) -> bool {
        self.index >= self.chars.len()
    }

    fn starts_command(&self, name: &str) -> bool {
        if self.peek() != Some('\\') {
            return false;
        }
        let mut index = self.index + 1;
        for expected in name.chars() {
            if self.chars.get(index) != Some(&expected) {
                return false;
            }
            index += 1;
        }
        !self.chars.get(index).is_some_and(|ch| ch.is_alphabetic())
    }

    fn command_name(&mut self) -> String {
        if self.peek() == Some('\\') {
            self.index += 1;
        }
        self.command_letters()
    }

    fn command_letters(&mut self) -> String {
        if self.peek().is_some_and(char::is_alphabetic) {
            let start = self.index;
            while self.peek().is_some_and(char::is_alphabetic) {
                self.index += 1;
            }
            return self.chars[start..self.index].iter().collect();
        }
        match self.bump() {
            Some(ch) => ch.to_string(),
            None => String::new(),
        }
    }

    fn row(&mut self, stop: Stop) -> MathNode {
        let mut items: Vec<MathNode> = Vec::new();
        loop {
            self.skip_space();
            if self.at_end() {
                break;
            }
            match stop {
                Stop::Brace if self.peek() == Some('}') => break,
                Stop::Bracket if self.peek() == Some(']') => break,
                Stop::Right if self.starts_command("right") => break,
                Stop::Cell
                    if self.peek() == Some('&')
                        || self.starts_command("end")
                        || (self.peek() == Some('\\') && self.peek_at(1) == Some('\\')) =>
                {
                    break;
                }
                _ => {}
            }
            match self.peek() {
                Some('^') => {
                    self.index += 1;
                    let argument = self.argument();
                    attach_script(&mut items, true, argument);
                }
                Some('_') => {
                    self.index += 1;
                    let argument = self.argument();
                    attach_script(&mut items, false, argument);
                }
                Some('}') | Some(']') => break,
                _ => {
                    let atom = self.atom();
                    push_atom(&mut items, atom);
                }
            }
        }
        let mut items = space_atoms(items);
        if items.len() == 1 {
            return items.pop().unwrap();
        }
        MathNode::Row(items)
    }

    fn atom(&mut self) -> MathNode {
        let Some(ch) = self.peek() else {
            return MathNode::Row(Vec::new());
        };
        match ch {
            '{' => {
                self.index += 1;
                let body = self.row(Stop::Brace);
                if self.peek() == Some('}') {
                    self.index += 1;
                }
                body
            }
            '}' | ']' => {
                self.index += 1;
                MathNode::Text(ch.to_string())
            }
            '\\' => self.command(),
            '~' => {
                self.index += 1;
                MathNode::Space(0.333)
            }
            '\'' => {
                self.index += 1;
                MathNode::Text("′".into())
            }
            '&' => {
                self.index += 1;
                MathNode::Text("&".into())
            }
            _ => {
                self.index += 1;
                MathNode::Text(ch.to_string())
            }
        }
    }

    fn argument(&mut self) -> MathNode {
        self.skip_space();
        if self.at_end() {
            return MathNode::Row(Vec::new());
        }
        self.atom()
    }

    fn optional_bracket(&mut self) -> Option<MathNode> {
        self.skip_space();
        if self.peek() != Some('[') {
            return None;
        }
        self.index += 1;
        let body = self.row(Stop::Bracket);
        if self.peek() == Some(']') {
            self.index += 1;
        }
        Some(body)
    }

    /// Read a braced argument as literal text. `\text` keeps its spaces, and
    /// nested braces stay visible instead of re-entering math mode.
    fn argument_text(&mut self) -> String {
        self.skip_space();
        if self.peek() != Some('{') {
            return self.atom_text();
        }
        self.index += 1;
        let mut raw = String::new();
        let mut depth = 1usize;
        while let Some(ch) = self.bump() {
            match ch {
                '{' => {
                    depth += 1;
                    raw.push(ch);
                }
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                    raw.push(ch);
                }
                '\\' => match self.bump() {
                    Some('{') | Some('}') | Some('$') | Some('%') | Some('&') | Some('#')
                    | Some('_') | Some(' ') | Some('\\') => {
                        raw.push(self.chars[self.index - 1]);
                    }
                    Some(other) => {
                        raw.push('\\');
                        raw.push(other);
                    }
                    None => raw.push('\\'),
                },
                other => raw.push(other),
            }
        }
        raw
    }

    fn atom_text(&mut self) -> String {
        match self.bump() {
            Some(ch) => ch.to_string(),
            None => String::new(),
        }
    }

    /// Read a braced argument without interpreting it, preserving `\\` row
    /// separators for `\substack`.
    fn raw_argument(&mut self) -> String {
        self.skip_space();
        if self.peek() != Some('{') {
            return self.atom_text();
        }
        self.index += 1;
        let start = self.index;
        let mut depth = 1usize;
        while self.index < self.chars.len() {
            match self.chars[self.index] {
                '\\' => {
                    self.index += 1;
                    if self.index < self.chars.len() {
                        self.index += 1;
                    }
                }
                '{' => {
                    depth += 1;
                    self.index += 1;
                }
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        let raw = self.chars[start..self.index].iter().collect();
                        self.index += 1;
                        return raw;
                    }
                    self.index += 1;
                }
                _ => self.index += 1,
            }
        }
        self.chars[start..].iter().collect()
    }

    fn command(&mut self) -> MathNode {
        self.index += 1;
        let Some(first) = self.peek() else {
            return MathNode::Text("\\".into());
        };
        if !first.is_alphabetic() {
            self.index += 1;
            return match first {
                ' ' => MathNode::Space(0.333),
                ',' => MathNode::Space(3.0 / MU_PER_EM),
                ':' | '>' => MathNode::Space(4.0 / MU_PER_EM),
                ';' => MathNode::Space(5.0 / MU_PER_EM),
                '!' => MathNode::Space(0.0),
                '\\' => MathNode::Space(0.5),
                '{' => MathNode::Text("{".into()),
                '}' => MathNode::Text("}".into()),
                '|' => MathNode::Text("‖".into()),
                '$' | '%' | '&' | '#' | '_' => MathNode::Text(first.to_string()),
                other => MathNode::Text(other.to_string()),
            };
        }
        let start = self.index;
        while self.peek().is_some_and(char::is_alphabetic) {
            self.index += 1;
        }
        let name: String = self.chars[start..self.index].iter().collect();
        match name.as_str() {
            "frac" | "dfrac" | "tfrac" => {
                let num = self.argument();
                let den = self.argument();
                MathNode::Frac {
                    num: Box::new(num),
                    den: Box::new(den),
                    bar: true,
                }
            }
            "binom" | "dbinom" | "tbinom" => {
                let num = self.argument();
                let den = self.argument();
                MathNode::Frac {
                    num: Box::new(num),
                    den: Box::new(den),
                    bar: false,
                }
            }
            "overset" | "stackrel" => {
                let upper = self.argument();
                let base = self.argument();
                MathNode::Limits {
                    base: Box::new(base),
                    upper: Some(Box::new(upper)),
                    lower: None,
                }
            }
            "underset" => {
                let lower = self.argument();
                let base = self.argument();
                MathNode::Limits {
                    base: Box::new(base),
                    upper: None,
                    lower: Some(Box::new(lower)),
                }
            }
            "substack" => {
                let raw = self.raw_argument();
                let rows = raw
                    .split("\\\\")
                    .map(str::trim)
                    .filter(|row| !row.is_empty())
                    .map(parse)
                    .collect();
                MathNode::Stack { rows }
            }
            "boldsymbol" | "bm" | "pmb" => MathNode::Styled {
                body: Box::new(self.argument()),
                style: MathStyle {
                    weight: FontWeight::BOLD,
                    italic: true,
                    ..MathStyle::default()
                },
            },
            "begin" => self.environment(),
            "end" => {
                let _ = self.argument_text();
                MathNode::Row(Vec::new())
            }
            "hat" | "widehat" => self.accent("ˆ", true),
            "bar" => self.accent("¯", true),
            "vec" | "overrightarrow" => self.accent("→", true),
            "overleftarrow" => self.accent("←", true),
            "overleftrightarrow" => self.accent("↔", true),
            "underrightarrow" => self.accent("→", false),
            "underleftarrow" => self.accent("←", false),
            "dot" => self.accent("˙", true),
            "ddot" => self.accent("¨", true),
            "tilde" | "widetilde" => self.accent("˜", true),
            "overline" => MathNode::Overline {
                body: Box::new(self.argument()),
                above: true,
            },
            "underline" => MathNode::Overline {
                body: Box::new(self.argument()),
                above: false,
            },
            "overbrace" => MathNode::Brace {
                body: Box::new(self.argument()),
                upper: None,
                lower: None,
                over: true,
            },
            "underbrace" => MathNode::Brace {
                body: Box::new(self.argument()),
                upper: None,
                lower: None,
                over: false,
            },
            "hspace" | "hspace*" | "mspace" => {
                if self.peek() == Some('*') {
                    self.index += 1;
                }
                let amount = self.argument_text();
                MathNode::Space(length_em(&amount))
            }
            "sqrt" => {
                let index = self.optional_bracket();
                let body = self.argument();
                MathNode::Sqrt {
                    index: index.map(Box::new),
                    body: Box::new(body),
                }
            }
            "log" | "ln" | "exp" | "sin" | "cos" | "tan" | "sec" | "csc" | "cot"
            | "arcsin" | "arccos" | "arctan" | "sinh" | "cosh" | "tanh" | "lim"
            | "max" | "min" | "sup" | "inf" | "det" | "gcd" | "Pr" => {
                MathNode::Operator(name)
            }
            "operatorname" => MathNode::Operator(self.argument_text()),
            "displaystyle" | "textstyle" | "scriptstyle" | "scriptscriptstyle" => {
                MathNode::Row(Vec::new())
            }
            "phantom" | "hphantom" | "vphantom" => MathNode::Phantom {
                body: Box::new(self.argument()),
            },
            "boxed" | "fbox" | "framebox" => MathNode::Boxed {
                body: Box::new(self.argument()),
            },
            "cancel" | "bcancel" | "xcancel" | "sout" => MathNode::Cancel {
                body: Box::new(self.argument()),
            },
            "big" | "Big" | "bigg" | "Bigg" | "bigl" | "bigr" | "Bigl" | "Bigr"
            | "biggl" | "biggr" | "Biggl" | "Biggr" | "bigm" | "Bigm" | "middle" => {
                let scale = match name.as_str() {
                    "big" | "bigl" | "bigr" | "bigm" => 1.25,
                    "Big" | "Bigl" | "Bigr" | "Bigm" => 1.55,
                    "bigg" | "biggl" | "biggr" => 1.9,
                    _ => 2.3,
                };
                let delimiter = self.delimiter();
                if matches!(name.as_str(), "middle") {
                    MathNode::Text(delimiter)
                } else {
                    MathNode::Sized {
                        body: Box::new(MathNode::Text(delimiter)),
                        scale,
                    }
                }
            }
            "mathbin" | "mathrel" | "mathop" | "mathord" | "mathopen" | "mathclose"
            | "mathpunct" | "mathinner" | "hbox" => self.argument(),
            "href" => {
                let _ = self.raw_argument();
                self.argument()
            }
            "url" => MathNode::Text(self.raw_argument()),
            "pmod" => {
                let argument = self.argument();
                MathNode::Row(vec![
                    MathNode::Space(0.5),
                    MathNode::Text("(mod ".into()),
                    argument,
                    MathNode::Text(")".into()),
                ])
            }
            "bmod" | "mod" => MathNode::Text(" mod ".into()),
            "textcolor" => {
                let color = self.argument_text();
                MathNode::Styled {
                    body: Box::new(self.argument()),
                    style: MathStyle {
                        color: named_color(&color),
                        ..MathStyle::default()
                    },
                }
            }
            "colorbox" => {
                let _ = self.argument_text();
                self.argument()
            }
            "fcolorbox" => {
                let _ = self.argument_text();
                let _ = self.argument_text();
                self.argument()
            }
            "color" => {
                let _ = self.argument_text();
                MathNode::Row(Vec::new())
            }
            "mathbb" => MathNode::Text(crate::math::blackboard(&self.argument_text())),
            "mathcal" => MathNode::Text(script_alphabet(&self.argument_text())),
            "text" | "textnormal" | "emph" | "textbf" | "textit" | "textsf" | "texttt" => {
                let style = MathStyle {
                    weight: if name == "textbf" {
                        FontWeight::BOLD
                    } else {
                        FontWeight::NORMAL
                    },
                    italic: matches!(name.as_str(), "textit" | "emph"),
                    family: match name.as_str() {
                        "textsf" => Family::Sans,
                        "texttt" => Family::Mono,
                        _ => Family::Math,
                    },
                    color: None,
                };
                MathNode::Styled {
                    body: Box::new(MathNode::Text(self.argument_text())),
                    style,
                }
            }
            "mathrm" | "mathbf" | "mathit" => {
                let style = MathStyle {
                    weight: if name == "mathbf" {
                        FontWeight::BOLD
                    } else {
                        FontWeight::NORMAL
                    },
                    italic: name == "mathit",
                    ..MathStyle::default()
                };
                MathNode::Styled {
                    body: Box::new(self.argument()),
                    style,
                }
            }
            "left" => self.delimited(),
            "right" => {
                let _ = self.delimiter();
                MathNode::Row(Vec::new())
            }
            "quad" => MathNode::Space(1.0),
            "qquad" => MathNode::Space(2.0),
            "hline" => MathNode::Row(Vec::new()),
            "cline" => {
                let _ = self.argument_text();
                MathNode::Row(Vec::new())
            }
            _ => MathNode::Text(
                crate::math::symbol(&name)
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("\\{name}")),
            ),
        }
    }

    fn accent(&mut self, mark: &'static str, above: bool) -> MathNode {
        MathNode::Accent {
            body: Box::new(self.argument()),
            mark,
            above,
        }
    }

    fn delimited(&mut self) -> MathNode {
        let left = self.delimiter();
        let body = self.row(Stop::Right);
        let mut right = String::new();
        if self.starts_command("right") {
            let _ = self.command_name();
            right = self.delimiter();
        }
        MathNode::Delimited {
            left,
            right,
            body: Box::new(body),
        }
    }

    fn delimiter(&mut self) -> String {
        self.skip_space();
        match self.peek() {
            Some('\\') => {
                self.index += 1;
                let name = self.command_letters();
                match name.as_str() {
                    "{" => "{".into(),
                    "}" => "}".into(),
                    "|" => "‖".into(),
                    "langle" => "⟨".into(),
                    "rangle" => "⟩".into(),
                    "lfloor" => "⌊".into(),
                    "rfloor" => "⌋".into(),
                    "lceil" => "⌈".into(),
                    "rceil" => "⌉".into(),
                    "vert" | "lvert" | "rvert" => "|".into(),
                    "Vert" | "lVert" | "rVert" => "‖".into(),
                    "uparrow" => "↑".into(),
                    "downarrow" => "↓".into(),
                    "updownarrow" => "↕".into(),
                    "backslash" => "\\".into(),
                    "." => String::new(),
                    other => crate::math::symbol(other)
                        .map(str::to_owned)
                        .unwrap_or_else(|| other.to_owned()),
                }
            }
            Some('.') => {
                self.index += 1;
                String::new()
            }
            Some(ch) => {
                self.index += 1;
                ch.to_string()
            }
            None => String::new(),
        }
    }

    fn environment(&mut self) -> MathNode {
        let name = self.argument_text();
        let spec = if matches!(
            name.as_str(),
            "array" | "alignat" | "alignedat" | "array*"
        ) {
            Some(self.argument_text())
        } else {
            None
        };
        let mut rows: Vec<Vec<MathNode>> = Vec::new();
        let mut cells: Vec<MathNode> = Vec::new();
        loop {
            self.skip_space();
            if self.at_end() {
                break;
            }
            if self.starts_command("end") {
                let _ = self.command_name();
                let _ = self.argument_text();
                if !cells.is_empty() || rows.is_empty() {
                    rows.push(std::mem::take(&mut cells));
                }
                break;
            }
            if self.peek() == Some('\\') && self.peek_at(1) == Some('\\') {
                self.index += 2;
                skip_row_spacing(&mut self.index, &self.chars);
                rows.push(std::mem::take(&mut cells));
                continue;
            }
            let cell = self.row(Stop::Cell);
            cells.push(cell);
            self.skip_space();
            if self.peek() == Some('&') {
                self.index += 1;
                continue;
            }
            if self.peek() == Some('\\') && self.peek_at(1) == Some('\\') {
                self.index += 2;
                skip_row_spacing(&mut self.index, &self.chars);
                rows.push(std::mem::take(&mut cells));
                continue;
            }
            if self.starts_command("end") {
                continue;
            }
            if !self.at_end() {
                self.index += 1;
            }
        }
        let (left, right, align) =
            environment_style(&name, spec.as_deref(), rows.iter().map(Vec::len).max().unwrap_or(1));
        MathNode::Matrix {
            rows,
            left,
            right,
            align,
        }
    }
}

fn skip_row_spacing(index: &mut usize, chars: &[char]) {
    let mut probe = *index;
    while chars.get(probe).is_some_and(|ch| ch.is_whitespace()) {
        probe += 1;
    }
    if chars.get(probe) == Some(&'[') {
        let mut cursor = probe + 1;
        while let Some(ch) = chars.get(cursor) {
            cursor += 1;
            if *ch == ']' {
                *index = cursor;
                return;
            }
        }
    }
}

fn environment_style(
    name: &str,
    spec: Option<&str>,
    columns: usize,
) -> (String, String, Vec<ColumnAlign>) {
    let columns = columns.max(1);
    let (left, right) = match name {
        "pmatrix" => ("(", ")"),
        "bmatrix" => ("[", "]"),
        "vmatrix" => ("|", "|"),
        "Bmatrix" => ("{", "}"),
        "cases" => ("{", ""),
        _ => ("", ""),
    };
    let align = match name {
        "aligned" | "align" | "alignedat" | "alignat" | "split" => (0..columns)
            .map(|column| {
                if column % 2 == 0 {
                    ColumnAlign::End
                } else {
                    ColumnAlign::Start
                }
            })
            .collect(),
        "cases" => vec![ColumnAlign::Start; columns],
        "array" | "array*" => {
            let spec = spec.unwrap_or("");
            (0..columns)
                .map(|column| match spec.chars().nth(column) {
                    Some('l') => ColumnAlign::Start,
                    Some('r') => ColumnAlign::End,
                    _ => ColumnAlign::Center,
                })
                .collect()
        }
        _ => vec![ColumnAlign::Center; columns],
    };
    (left.to_owned(), right.to_owned(), align)
}

fn push_atom(items: &mut Vec<MathNode>, atom: MathNode) {
    if let MathNode::Row(nodes) = &atom
        && nodes.is_empty()
    {
        return;
    }
    items.push(atom);
}

fn attach_script(items: &mut Vec<MathNode>, superscript: bool, argument: MathNode) {
    let Some(last) = items.pop() else {
        let node = if superscript {
            MathNode::Script {
                base: Box::new(MathNode::Row(Vec::new())),
                sup: Some(Box::new(argument)),
                sub: None,
            }
        } else {
            MathNode::Script {
                base: Box::new(MathNode::Row(Vec::new())),
                sup: None,
                sub: Some(Box::new(argument)),
            }
        };
        items.push(node);
        return;
    };
    match last {
        MathNode::Script { base, sup, sub } => {
            if superscript {
                if sup.is_none() {
                    items.push(MathNode::Script {
                        base,
                        sup: Some(Box::new(argument)),
                        sub,
                    });
                } else {
                    items.push(MathNode::Script {
                        base: Box::new(MathNode::Script {
                            base,
                            sup,
                            sub,
                        }),
                        sup: Some(Box::new(argument)),
                        sub: None,
                    });
                }
            } else if sub.is_none() {
                items.push(MathNode::Script {
                    base,
                    sup,
                    sub: Some(Box::new(argument)),
                });
            } else {
                items.push(MathNode::Script {
                    base: Box::new(MathNode::Script {
                        base,
                        sup,
                        sub,
                    }),
                    sup: None,
                    sub: Some(Box::new(argument)),
                });
            }
        }
        MathNode::Limits { base, upper, lower } => {
            let mut upper = upper;
            let mut lower = lower;
            if superscript {
                upper = Some(Box::new(argument));
            } else {
                lower = Some(Box::new(argument));
            }
            items.push(MathNode::Limits {
                base,
                upper,
                lower,
            });
        }
        MathNode::Brace {
            body,
            upper,
            lower,
            over,
        } => {
            let mut upper = upper;
            let mut lower = lower;
            if superscript {
                upper = Some(Box::new(argument));
            } else {
                lower = Some(Box::new(argument));
            }
            items.push(MathNode::Brace {
                body,
                upper,
                lower,
                over,
            });
        }
        other => {
            let base = Box::new(other);
            if superscript {
                items.push(script_or_limits(base, Some(argument), None));
            } else {
                items.push(script_or_limits(base, None, Some(argument)));
            }
        }
    }
}

fn script_or_limits(
    base: Box<MathNode>,
    sup: Option<MathNode>,
    sub: Option<MathNode>,
) -> MathNode {
    if takes_limits(&base) {
        MathNode::Limits {
            base,
            upper: sup.map(Box::new),
            lower: sub.map(Box::new),
        }
    } else {
        MathNode::Script {
            base,
            sup: sup.map(Box::new),
            sub: sub.map(Box::new),
        }
    }
}

fn takes_limits(node: &MathNode) -> bool {
    match node {
        MathNode::Text(glyph) => matches!(
            glyph.as_str(),
            "∑" | "∏" | "∐" | "⋃" | "⋂" | "⋁" | "⋀" | "⨁" | "⨂" | "⨀" | "⨄" | "⨆"
        ),
        MathNode::Operator(name) => matches!(
            name.as_str(),
            "lim" | "max" | "min" | "sup" | "inf" | "det" | "gcd" | "Pr" | "argmax"
                | "argmin"
        ),
        MathNode::Styled { body, .. } => takes_limits(body),
        MathNode::Sized { body, .. } => takes_limits(body),
        _ => false,
    }
}

fn space_atoms(items: Vec<MathNode>) -> Vec<MathNode> {
    let mut out: Vec<MathNode> = Vec::with_capacity(items.len() * 2);
    let mut previous: Option<Class> = None;
    let mut last_was_space = false;
    for item in items {
        let is_space = matches!(item, MathNode::Space(_));
        let mut class = class_of(&item);
        if class == Class::Bin
            && matches!(
                previous,
                None | Some(Class::Open)
                    | Some(Class::Bin)
                    | Some(Class::Rel)
                    | Some(Class::Op)
                    | Some(Class::Punct)
            )
        {
            class = Class::Ord;
        }
        if let Some(previous) = previous
            && !is_space
            && !last_was_space
        {
            let em = match SPACING[previous.index()][class.index()] {
                1 => 3.0 / MU_PER_EM,
                2 => 4.0 / MU_PER_EM,
                3 => 5.0 / MU_PER_EM,
                _ => 0.0,
            };
            if em > 0.0 {
                out.push(MathNode::Space(em));
            }
        }
        out.push(item);
        if !is_space {
            previous = Some(class);
        }
        last_was_space = is_space;
    }
    while matches!(out.first(), Some(MathNode::Space(_))) {
        out.remove(0);
    }
    while matches!(out.last(), Some(MathNode::Space(_))) {
        out.pop();
    }
    out
}

fn class_of(node: &MathNode) -> Class {
    match node {
        MathNode::Text(text) => classify_text(text),
        MathNode::Operator(_) => Class::Op,
        MathNode::Frac { .. } => Class::Inner,
        MathNode::Sqrt { .. } => Class::Ord,
        MathNode::Script { base, .. } => class_of(base),
        MathNode::Limits { .. } => Class::Op,
        MathNode::Delimited { .. } => Class::Inner,
        MathNode::Matrix { .. } => Class::Inner,
        MathNode::Accent { .. } => Class::Ord,
        MathNode::Overline { .. } => Class::Ord,
        MathNode::Brace { .. } => Class::Ord,
        MathNode::Boxed { .. } => Class::Ord,
        MathNode::Cancel { .. } => Class::Ord,
        MathNode::Sized { body, .. } => class_of(body),
        MathNode::Styled { body, .. } => class_of(body),
        MathNode::Phantom { body } => class_of(body),
        MathNode::Stack { .. } => Class::Inner,
        MathNode::Space(_) => Class::Ord,
        MathNode::Row(nodes) => nodes
            .iter()
            .map(class_of)
            .find(|class| *class != Class::Ord)
            .unwrap_or(Class::Ord),
    }
}

fn classify_text(text: &str) -> Class {
    let Some(symbol) = text.chars().find(|ch| !ch.is_whitespace()) else {
        return Class::Ord;
    };
    if matches!(
        symbol,
        '=' | '<'
            | '>'
            | '≤'
            | '≥'
            | '≠'
            | '≈'
            | '≡'
            | '∼'
            | '≃'
            | '≅'
            | '∝'
            | '∈'
            | '∉'
            | '∋'
            | '⊂'
            | '⊃'
            | '⊆'
            | '⊇'
            | '→'
            | '←'
            | '↔'
            | '⇒'
            | '⇐'
            | '⇔'
            | '↦'
            | '∣'
            | '∥'
            | '⊥'
            | '≪'
            | '≫'
            | '≺'
            | '≻'
            | '≼'
            | '≽'
            | '⊢'
            | '⊨'
            | ':'
    ) {
        return Class::Rel;
    }
    if matches!(
        symbol,
        '+' | '-'
            | '−'
            | '±'
            | '∓'
            | '×'
            | '·'
            | '÷'
            | '∗'
            | '∘'
            | '∪'
            | '∩'
            | '∧'
            | '∨'
            | '⊕'
            | '⊗'
            | '⊙'
            | '⊎'
            | '⊔'
            | '⊓'
            | '⋆'
            | '†'
            | '‡'
    ) {
        return Class::Bin;
    }
    if matches!(
        symbol,
        '∑' | '∏' | '∐' | '∫' | '∬' | '∭' | '∮' | '∯' | '⋃' | '⋂' | '⨁' | '⨂' | '⨀'
            | '⋁' | '⋀' | '⨄' | '⨆'
    ) {
        return Class::Op;
    }
    if matches!(symbol, '(' | '[' | '{' | '⟨' | '⌊' | '⌈') {
        return Class::Open;
    }
    if matches!(symbol, ')' | ']' | '}' | '⟩' | '⌋' | '⌉') {
        return Class::Close;
    }
    if matches!(symbol, ',' | ';') {
        return Class::Punct;
    }
    Class::Ord
}

fn length_em(amount: &str) -> f32 {
    let number = amount
        .chars()
        .take_while(|ch| ch.is_ascii_digit() || *ch == '.')
        .collect::<String>();
    let value: f32 = number.parse().unwrap_or(1.0);
    let unit: String = amount.chars().skip(number.chars().count()).collect();
    let em = match unit.trim() {
        "em" => value,
        "ex" => value * 0.5,
        "pt" => value / 10.0,
        "mm" => value * 0.28,
        "cm" => value * 2.8,
        "mu" => value / MU_PER_EM,
        _ => value,
    };
    em.clamp(0.0, 8.0)
}

fn script_alphabet(value: &str) -> String {
    value
        .chars()
        .map(|ch| match ch {
            'A' => '𝒜',
            'B' => 'ℬ',
            'C' => '𝒞',
            'D' => '𝒟',
            'E' => 'ℰ',
            'F' => 'ℱ',
            'G' => '𝒢',
            'H' => 'ℋ',
            'I' => 'ℐ',
            'J' => '𝒥',
            'K' => '𝒦',
            'L' => 'ℒ',
            'M' => 'ℳ',
            'N' => '𝒩',
            'O' => '𝒪',
            'P' => '𝒫',
            'Q' => '𝒬',
            'R' => 'ℛ',
            'S' => '𝒮',
            'T' => '𝒯',
            'U' => '𝒰',
            'V' => '𝒱',
            'W' => '𝒲',
            'X' => '𝒳',
            'Y' => '𝒴',
            'Z' => '𝒵',
            'a' => '𝒶',
            'b' => '𝒷',
            'c' => '𝒸',
            'd' => '𝒹',
            'e' => 'ℯ',
            'f' => '𝒻',
            'g' => 'ℊ',
            'h' => '𝒽',
            'i' => '𝒾',
            'j' => '𝒿',
            'k' => '𝓀',
            'l' => '𝓁',
            'm' => '𝓂',
            'n' => '𝓃',
            'o' => 'ℴ',
            'p' => '𝓅',
            'q' => '𝓆',
            'r' => '𝓇',
            's' => '𝓈',
            't' => '𝓉',
            'u' => '𝓊',
            'v' => '𝓋',
            'w' => '𝓌',
            'x' => '𝓍',
            'y' => '𝓎',
            'z' => '𝓏',
            other => other,
        })
        .collect()
}

fn named_color(name: &str) -> Option<gpui::Rgba> {
    let rgba = |r: u8, g: u8, b: u8| gpui::Rgba {
        r: r as f32 / 255.0,
        g: g as f32 / 255.0,
        b: b as f32 / 255.0,
        a: 1.0,
    };
    Some(match name.trim().to_ascii_lowercase().as_str() {
        "red" => rgba(0xCC, 0x33, 0x33),
        "green" => rgba(0x2E, 0x7D, 0x32),
        "blue" => rgba(0x1E, 0x5A, 0xA8),
        "orange" => rgba(0xC7, 0x6A, 0x12),
        "purple" => rgba(0x7B, 0x3F, 0xA0),
        "brown" => rgba(0x8B, 0x5A, 0x2B),
        "cyan" => rgba(0x00, 0x8B, 0x8B),
        "magenta" => rgba(0xB0, 0x2A, 0x8A),
        "yellow" => rgba(0xB8, 0x86, 0x0B),
        "pink" => rgba(0xC2, 0x4A, 0x7A),
        "teal" => rgba(0x00, 0x7D, 0x78),
        "violet" => rgba(0x6A, 0x3F, 0xB5),
        "gray" | "grey" => rgba(0x80, 0x80, 0x80),
        _ => return None,
    })
}

// ---------------------------------------------------------------------------
// Renderer
// ---------------------------------------------------------------------------

struct Renderer<'a> {
    theme: &'a Theme,
    key: &'a str,
    counts: std::collections::HashMap<&'static str, usize>,
}

impl Renderer<'_> {
    fn selector(&mut self, kind: &'static str) -> String {
        let count = self.counts.entry(kind).or_insert(0);
        let selector = format!("{kind}:{}:{count}", self.key);
        *count += 1;
        selector
    }

    fn text(&self, text: &str, size: f32, style: &MathStyle) -> AnyElement {
        if text.is_empty() {
            return div().h(px(0.)).into_any_element();
        }
        let mut element = div()
            .flex_none()
            .whitespace_nowrap()
            .text_size(px(size))
            .line_height(px(size * LINE))
            .font(style.font());
        if style.weight != FontWeight::NORMAL {
            element = element.font_weight(style.weight);
        }
        if style.italic {
            element = element.italic();
        }
        if let Some(color) = style.color {
            element = element.text_color(color);
        }
        let text = if text.contains(' ') {
            text.replace(' ', "\u{00A0}")
        } else {
            text.to_owned()
        };
        element
            .child(SharedString::from(text))
            .into_any_element()
    }

    fn node(&mut self, node: &MathNode, size: f32, style: &MathStyle) -> AnyElement {
        match node {
            MathNode::Row(items) => {
                if items.is_empty() {
                    return div().h(px(0.)).into_any_element();
                }
                let mut row = div().flex().items_center().flex_none();
                for item in items {
                    row = row.child(self.node(item, size, style));
                }
                row.into_any_element()
            }
            MathNode::Text(text) => self.text(text, size, style),
            MathNode::Operator(name) => self.text(name, size, style),
            MathNode::Space(em) => div()
                .flex_none()
                .w(px((size * em).max(0.)))
                .h(px(1.))
                .into_any_element(),
            MathNode::Frac { num, den, bar } => self.fraction(num, den, *bar, size, style),
            MathNode::Sqrt { index, body } => self.sqrt(index.as_deref(), body, size, style),
            MathNode::Script { base, sup, sub } => {
                self.script(base, sup.as_deref(), sub.as_deref(), size, style)
            }
            MathNode::Limits { base, upper, lower } => {
                self.limits(base, upper.as_deref(), lower.as_deref(), size, style)
            }
            MathNode::Delimited { left, right, body } => {
                self.delimited(left, right, body, size, style)
            }
            MathNode::Matrix {
                rows,
                left,
                right,
                align,
            } => self.matrix(rows, left, right, align, size, style),
            MathNode::Accent { body, mark, above } => {
                self.accent(body, mark, *above, size, style)
            }
            MathNode::Overline { body, above } => {
                let mut wrapper = div().flex_none().border_color(self.theme.text);
                wrapper = if *above {
                    wrapper.border_t(px(1.5)).pt(px(size * 0.08))
                } else {
                    wrapper.border_b(px(1.5)).pb(px(size * 0.08))
                };
                let selector = self.selector("math-overline");
                wrapper
                    .debug_selector(move || selector.clone())
                    .child(self.node(body, size, style))
                    .into_any_element()
            }
            MathNode::Brace {
                body,
                upper,
                lower,
                over,
            } => self.brace(body, upper.as_deref(), lower.as_deref(), *over, size, style),
            MathNode::Boxed { body } => {
                let selector = self.selector("math-box");
                div()
                    .debug_selector(move || selector.clone())
                    .flex_none()
                    .border_1()
                    .border_color(self.theme.text.opacity(0.55))
                    .px(px(size * 0.28))
                    .py(px(size * 0.08))
                    .child(self.node(body, size, style))
                    .into_any_element()
            }
            MathNode::Cancel { body } => self.cancel(body, size, style),
            MathNode::Sized { body, scale } => self.node(body, size * scale, style),
            MathNode::Styled { body, style: inner } => self.node(body, size, inner),
            MathNode::Phantom { body } => div()
                .flex_none()
                .opacity(0.)
                .child(self.node(body, size, style))
                .into_any_element(),
            MathNode::Stack { rows } => {
                let selector = self.selector("math-stack");
                let mut column = div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .flex_none()
                    .debug_selector(move || selector.clone());
                for row in rows {
                    column = column.child(self.node(row, size, style));
                }
                column.into_any_element()
            }
        }
    }

    fn fraction(
        &mut self,
        num: &MathNode,
        den: &MathNode,
        bar: bool,
        size: f32,
        style: &MathStyle,
    ) -> AnyElement {
        let selector = self.selector("math-frac");
        let mut column = div().flex().flex_col().items_center().flex_none();
        column = column.child(
            div()
                .pb(px(size * 0.12))
                .child(self.node(num, size, style)),
        );
        if bar {
            let rule = self.selector("math-rule");
            column = column.child(
                div()
                    .debug_selector(move || rule.clone())
                    .self_stretch()
                    .h(px((size * 0.05).max(1.)))
                    .bg(self.theme.text.opacity(0.85)),
            );
        }
        column = column.child(
            div()
                .pt(px(size * 0.12))
                .child(self.node(den, size, style)),
        );
        if bar {
            column
                .debug_selector(move || selector.clone())
                .into_any_element()
        } else {
            let paren = size * 1.6;
            div()
                .debug_selector(move || selector.clone())
                .flex()
                .items_center()
                .flex_none()
                .child(self.text("(", paren, style))
                .child(column)
                .child(self.text(")", paren, style))
                .into_any_element()
        }
    }

    fn sqrt(
        &mut self,
        index: Option<&MathNode>,
        body: &MathNode,
        size: f32,
        style: &MathStyle,
    ) -> AnyElement {
        let selector = self.selector("math-sqrt");
        let class = height_class(body);
        let radical = match class {
            0 => size * 1.3,
            1 => size * 2.0,
            _ => size * 2.8,
        };
        let mut row = div()
            .debug_selector(move || selector.clone())
            .flex()
            .items_center()
            .flex_none();
        if let Some(index) = index {
            let index_selector = self.selector("math-root-index");
            row = row.child(
                div()
                    .debug_selector(move || index_selector.clone())
                    .flex_none()
                    .relative()
                    .top(px(-size * 0.62))
                    .mr(px(-size * 0.16))
                    .child(self.node(index, size * 0.62, style)),
            );
        }
        row = row.child(self.text("√", radical, style));
        row.child(
            div()
                .border_t(px(1.5))
                .border_color(self.theme.text)
                .pt(px(size * 0.06))
                .child(self.node(body, size, style)),
        )
        .into_any_element()
    }

    fn script(
        &mut self,
        base: &MathNode,
        sup: Option<&MathNode>,
        sub: Option<&MathNode>,
        size: f32,
        style: &MathStyle,
    ) -> AnyElement {
        let selector = self.selector("math-script");
        let mut column = div().flex().flex_col().items_start().flex_none();
        if let Some(sup) = sup {
            column = column.child(self.node(sup, size * SCRIPT_SCALE, style));
        }
        if let Some(sub) = sub {
            column = column.child(self.node(sub, size * SCRIPT_SCALE, style));
        }
        let offset = match (sup.is_some(), sub.is_some()) {
            (true, false) => -0.24,
            (false, true) => 0.16,
            _ => 0.0,
        };
        let column = div()
            .flex_none()
            .relative()
            .top(px(size * offset))
            .ml(px(size * 0.03))
            .child(column);
        div()
            .debug_selector(move || selector.clone())
            .flex()
            .items_center()
            .flex_none()
            .child(self.node(base, size, style))
            .child(column)
            .into_any_element()
    }

    fn limits(
        &mut self,
        base: &MathNode,
        upper: Option<&MathNode>,
        lower: Option<&MathNode>,
        size: f32,
        style: &MathStyle,
    ) -> AnyElement {
        let selector = self.selector("math-limits");
        let op_size = if is_large_operator(base) {
            size * 1.55
        } else {
            size
        };
        let mut column = div()
            .debug_selector(move || selector.clone())
            .flex()
            .flex_col()
            .items_center()
            .flex_none();
        if let Some(upper) = upper {
            column = column.child(self.node(upper, size * SCRIPT_SCALE, style));
        }
        column = column.child(self.node(base, op_size, style));
        if let Some(lower) = lower {
            column = column.child(self.node(lower, size * SCRIPT_SCALE, style));
        }
        column.into_any_element()
    }

    fn delimiter_size(&self, body: &MathNode, size: f32) -> f32 {
        if let MathNode::Matrix { rows, .. } = body {
            let rows = rows.len().max(1) as f32;
            return size * (0.8 + 0.75 * rows).clamp(1.1, 3.6);
        }
        size * match height_class(body) {
            0 => 1.15,
            1 => 1.7,
            _ => 2.4,
        }
    }

    fn delimited(
        &mut self,
        left: &str,
        right: &str,
        body: &MathNode,
        size: f32,
        style: &MathStyle,
    ) -> AnyElement {
        let selector = self.selector("math-delim");
        let delimiter = self.delimiter_size(body, size);
        let mut row = div()
            .debug_selector(move || selector.clone())
            .flex()
            .items_center()
            .flex_none();
        if !left.is_empty() {
            row = row.child(self.text(left, delimiter, style));
        }
        row = row.child(self.node(body, size, style));
        if !right.is_empty() {
            row = row.child(self.text(right, delimiter, style));
        }
        row.into_any_element()
    }

    fn matrix(
        &mut self,
        rows: &[Vec<MathNode>],
        left: &str,
        right: &str,
        align: &[ColumnAlign],
        size: f32,
        style: &MathStyle,
    ) -> AnyElement {
        let selector = self.selector("math-matrix");
        let columns = rows.iter().map(Vec::len).max().unwrap_or(0).max(1);
        let mut grid = div()
            .grid()
            .grid_cols_min_content(columns as u16)
            .items_center()
            .flex_none();
        for row in rows {
            for index in 0..columns {
                let alignment = align.get(index).copied().unwrap_or(ColumnAlign::Center);
                let mut cell = div()
                    .flex()
                    .items_center()
                    .px(px(size * 0.38))
                    .py(px(size * 0.16));
                cell = match alignment {
                    ColumnAlign::Start => cell.justify_start(),
                    ColumnAlign::Center => cell.justify_center(),
                    ColumnAlign::End => cell.justify_end(),
                };
                if let Some(node) = row.get(index) {
                    cell = cell.child(self.node(node, size, style));
                }
                grid = grid.child(cell);
            }
        }
        let delimiter = self.delimiter_size(
            &MathNode::Matrix {
                rows: rows.to_vec(),
                left: left.to_owned(),
                right: right.to_owned(),
                align: align.to_vec(),
            },
            size,
        );
        let mut outer = div()
            .debug_selector(move || selector.clone())
            .flex()
            .items_center()
            .flex_none();
        if !left.is_empty() {
            outer = outer.child(self.text(left, delimiter, style));
        }
        outer = outer.child(grid);
        if !right.is_empty() {
            outer = outer.child(self.text(right, delimiter, style));
        }
        outer.into_any_element()
    }

    fn accent(
        &mut self,
        body: &MathNode,
        mark: &'static str,
        above: bool,
        size: f32,
        style: &MathStyle,
    ) -> AnyElement {
        let selector = self.selector("math-accent");
        let mut overlay = div()
            .absolute()
            .left_0()
            .w_full()
            .text_center()
            .text_size(px(size * 0.9))
            .line_height(px(size * 1.08))
            .font(style.font())
            .text_color(self.theme.text)
            .child(SharedString::from(mark.to_owned()));
        overlay = if above {
            overlay.top(px(-size * 0.66))
        } else {
            overlay.bottom(px(-size * 0.66))
        };
        div()
            .debug_selector(move || selector.clone())
            .relative()
            .flex_none()
            .child(self.node(body, size, style))
            .child(overlay)
            .into_any_element()
    }

    fn brace(
        &mut self,
        body: &MathNode,
        upper: Option<&MathNode>,
        lower: Option<&MathNode>,
        over: bool,
        size: f32,
        style: &MathStyle,
    ) -> AnyElement {
        let selector = self.selector("math-brace");
        let color = self.theme.text;
        let brace = brace_canvas(over, size * 0.42, color);
        let mut column = div()
            .debug_selector(move || selector.clone())
            .flex()
            .flex_col()
            .items_center()
            .flex_none();
        if over {
            if let Some(upper) = upper {
                column = column.child(self.node(upper, size * SCRIPT_SCALE, style));
            }
            column = column.child(brace);
            column = column.child(self.node(body, size, style));
            if let Some(lower) = lower {
                column = column.child(self.node(lower, size * SCRIPT_SCALE, style));
            }
        } else {
            if let Some(upper) = upper {
                column = column.child(self.node(upper, size * SCRIPT_SCALE, style));
            }
            column = column.child(self.node(body, size, style));
            column = column.child(brace);
            if let Some(lower) = lower {
                column = column.child(self.node(lower, size * SCRIPT_SCALE, style));
            }
        }
        column.into_any_element()
    }

    fn cancel(&mut self, body: &MathNode, size: f32, style: &MathStyle) -> AnyElement {
        let selector = self.selector("math-cancel");
        let color = self.theme.text;
        div()
            .debug_selector(move || selector.clone())
            .relative()
            .flex_none()
            .child(self.node(body, size, style))
            .child(
                gpui::canvas(
                    |_, _, _| (),
                    move |bounds, _, window, _| {
                        let mut path = gpui::PathBuilder::stroke(px(1.2));
                        path.move_to(bounds.bottom_left());
                        path.line_to(bounds.top_right());
                        if let Ok(path) = path.build() {
                            window.paint_path(path, color);
                        }
                    },
                )
                .absolute()
                .top_0()
                .left_0()
                .w_full()
                .h_full(),
            )
            .into_any_element()
    }
}

fn brace_canvas(over: bool, height: f32, color: gpui::Rgba) -> AnyElement {
    gpui::canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            let width = bounds.size.width.as_f32();
            let height = bounds.size.height.as_f32().max(1.);
            let origin = bounds.origin;
            let point = |x: f32, y: f32| {
                let y = if over { y } else { height - y };
                origin + gpui::point(px(x), px(y))
            };
            let mut path = gpui::PathBuilder::stroke(px(1.2));
            path.move_to(point(0., height));
            path.cubic_bezier_to(
                point(width * 0.25, 0.),
                point(0., 0.),
                point(width * 0.1, 0.),
            );
            path.line_to(point(width * 0.44, 0.));
            path.cubic_bezier_to(
                point(width * 0.5, height * 0.62),
                point(width * 0.48, 0.),
                point(width * 0.5, height * 0.2),
            );
            path.cubic_bezier_to(
                point(width * 0.56, 0.),
                point(width * 0.5, height * 0.2),
                point(width * 0.52, 0.),
            );
            path.line_to(point(width * 0.75, 0.));
            path.cubic_bezier_to(
                point(width, height),
                point(width * 0.9, 0.),
                point(width, 0.),
            );
            if let Ok(path) = path.build() {
                window.paint_path(path, color);
            }
        },
    )
    .flex_none()
    .self_stretch()
    .h(px(height))
    .into_any_element()
}

fn is_large_operator(node: &MathNode) -> bool {
    match node {
        MathNode::Text(glyph) => glyph.chars().any(|ch| {
            matches!(
                ch,
                '∑' | '∏' | '∐' | '∫' | '∬' | '∭' | '∮' | '∯' | '⋃' | '⋂' | '⨁' | '⨂'
                    | '⨀' | '⋁' | '⋀' | '⨄' | '⨆'
            )
        }),
        MathNode::Styled { body, .. } | MathNode::Sized { body, .. } => is_large_operator(body),
        _ => false,
    }
}

fn height_class(node: &MathNode) -> u8 {
    match node {
        MathNode::Frac { .. }
        | MathNode::Limits { .. }
        | MathNode::Matrix { .. }
        | MathNode::Stack { .. } => 2,
        MathNode::Sqrt { body, .. } => height_class(body).saturating_add(1),
        MathNode::Script { base, sup, sub } => {
            let inner = sup
                .as_deref()
                .map(height_class)
                .unwrap_or(0)
                .max(sub.as_deref().map(height_class).unwrap_or(0));
            height_class(base).max(inner).saturating_add(1).min(2)
        }
        MathNode::Row(items) => items.iter().map(height_class).max().unwrap_or(0),
        MathNode::Delimited { body, .. } => height_class(body),
        MathNode::Styled { body, .. }
        | MathNode::Sized { body, .. }
        | MathNode::Phantom { body }
        | MathNode::Cancel { body }
        | MathNode::Accent { body, .. }
        | MathNode::Overline { body, .. }
        | MathNode::Brace { body, .. }
        | MathNode::Boxed { body } => height_class(body),
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(value: &str) -> MathNode {
        MathNode::Text(value.to_owned())
    }

    fn is_gap(node: &MathNode, mu: f32) -> bool {
        matches!(node, MathNode::Space(em) if (em - mu / MU_PER_EM).abs() < 1e-5)
    }

    #[test]
    fn fractions_and_scripts_build_a_layout_tree() {
        let node = parse(r"\frac{a+1}{b^2}");
        let MathNode::Frac { num, den, bar } = &node else {
            panic!("expected a fraction: {node:?}");
        };
        assert!(bar);
        assert!(matches!(num.as_ref(), MathNode::Row(_)));
        assert!(matches!(den.as_ref(), MathNode::Script { sup: Some(_), .. }));
    }

    #[test]
    fn scripts_attach_to_the_middle_of_a_row() {
        let node = parse("x_i^2 + y");
        let MathNode::Row(items) = &node else {
            panic!("expected a row: {node:?}");
        };
        let MathNode::Script { base, sup, sub } = &items[0] else {
            panic!("expected a script: {items:?}");
        };
        assert_eq!(base.as_ref(), &text("x"));
        assert_eq!(sub.as_deref(), Some(&text("i")));
        assert_eq!(sup.as_deref(), Some(&text("2")));
        assert!(is_gap(&items[1], 4.), "binary operator medium space");
        assert_eq!(items[2], text("+"));
    }

    #[test]
    fn roots_keep_the_optional_index() {
        let node = parse(r"\sqrt[3]{x+1}");
        let MathNode::Sqrt { index, body } = &node else {
            panic!("expected a root: {node:?}");
        };
        assert_eq!(index.as_deref(), Some(&text("3")));
        assert!(matches!(body.as_ref(), MathNode::Row(_)));
    }

    #[test]
    fn matrices_split_rows_cells_and_alignment() {
        let node = parse(r"\begin{pmatrix} a & b \\ c & d \end{pmatrix}");
        let MathNode::Matrix {
            rows,
            left,
            right,
            align,
        } = &node
        else {
            panic!("expected a matrix: {node:?}");
        };
        assert_eq!(left, "(");
        assert_eq!(right, ")");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].len(), 2);
        assert_eq!(rows[0][1], text("b"));
        assert_eq!(align.len(), 2);
    }

    #[test]
    fn aligned_environments_alternate_column_alignment() {
        let node = parse(r"\begin{aligned} a &= b \\ c &= d \end{aligned}");
        let MathNode::Matrix { align, left, .. } = &node else {
            panic!("expected a matrix: {node:?}");
        };
        assert!(left.is_empty());
        assert_eq!(align, &vec![ColumnAlign::End, ColumnAlign::Start]);
    }

    #[test]
    fn tex_spacing_follows_the_atom_class_table() {
        let node = parse("a + b = c");
        let MathNode::Row(items) = &node else {
            panic!("expected a row: {node:?}");
        };
        assert_eq!(items.len(), 9);
        assert!(is_gap(&items[1], 4.), "binary operator medium space");
        assert!(is_gap(&items[3], 4.), "binary operator medium space");
        assert!(is_gap(&items[5], 5.), "relation thick space");
        assert!(is_gap(&items[7], 5.), "relation thick space");
    }

    #[test]
    fn explicit_tex_spacing_survives() {
        let node = parse(r"a\,b");
        let MathNode::Row(items) = &node else {
            panic!("expected a row: {node:?}");
        };
        assert_eq!(items.len(), 3);
        assert!(is_gap(&items[1], 3.));
    }

    #[test]
    fn delimited_content_stretches_the_delimiters() {
        let node = parse(r"\left( \frac{a}{b} \right)");
        let MathNode::Delimited { left, right, body } = &node else {
            panic!("expected delimited content: {node:?}");
        };
        assert_eq!(left, "(");
        assert_eq!(right, ")");
        assert!(matches!(body.as_ref(), MathNode::Frac { .. }));
        assert_eq!(height_class(body), 2);
    }

    #[test]
    fn limit_operators_stack_their_scripts() {
        let node = parse(r"\sum_{i=1}^{n} i");
        let MathNode::Row(items) = &node else {
            panic!("expected a row: {node:?}");
        };
        let MathNode::Limits { upper, lower, .. } = &items[0] else {
            panic!("expected limits: {items:?}");
        };
        assert!(upper.is_some());
        assert!(lower.is_some());
        assert!(is_gap(&items[1], 3.), "operator to ordinary thin space");
    }

    #[test]
    fn integral_scripts_stay_beside_the_operator() {
        let node = parse(r"\int_0^1 f");
        let MathNode::Row(items) = &node else {
            panic!("expected a row: {node:?}");
        };
        assert!(matches!(items[0], MathNode::Script { .. }));
    }

    #[test]
    fn overbrace_keeps_its_script_above_the_body() {
        let node = parse(r"\overbrace{a+b}^{n}");
        let MathNode::Brace { upper, over, .. } = &node else {
            panic!("expected a brace: {node:?}");
        };
        assert!(over);
        assert_eq!(upper.as_deref(), Some(&text("n")));
    }

    #[test]
    fn accents_and_boxes_are_structured() {
        let node = parse(r"\hat{x} \boxed{y} \cancel{z}");
        let MathNode::Row(items) = &node else {
            panic!("expected a row: {node:?}");
        };
        assert!(matches!(items[0], MathNode::Accent { above: true, .. }));
        assert!(matches!(items[1], MathNode::Boxed { .. }));
        assert!(matches!(items[2], MathNode::Cancel { .. }));
    }

    #[test]
    fn text_groups_keep_their_spaces() {
        let node = parse(r"\text{hello world}");
        let MathNode::Styled { body, style } = &node else {
            panic!("expected styled text: {node:?}");
        };
        assert_eq!(body.as_ref(), &text("hello world"));
        assert_eq!(style.weight, FontWeight::NORMAL);
    }

    #[test]
    fn unknown_commands_stay_readable() {
        let node = parse(r"\notacommand{x}");
        assert_eq!(node, MathNode::Row(vec![text(r"\notacommand"), text("x")]));
    }

    #[test]
    fn empty_and_unbalanced_input_does_not_loop() {
        for source in ["", "{", "}", r"\frac{a}", r"\left(", r"\begin{pmatrix} a"] {
            let _ = parse(source);
        }
    }

    struct MathFixture {
        tex: &'static str,
    }

    impl Render for MathFixture {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
                .w(px(640.))
                .font(theme::agent_font())
                .text_size(px(14.))
                .child(block(self.tex, "layout", &Theme::default()))
        }
    }

    #[gpui::test]
    fn display_math_lays_out_fractions_and_radicals(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| MathFixture {
            tex: r"\frac{a+b}{c} + \sqrt[3]{x+1}",
        });
        cx.simulate_resize(size(px(640.), px(400.)));
        cx.draw(point(px(0.), px(0.)), size(px(640.), px(400.)), |_, _| {
            view.into_any_element()
        });
        let fraction = cx
            .debug_bounds("math-frac:layout:0")
            .expect("fraction lays out");
        let rule = cx
            .debug_bounds("math-rule:layout:0")
            .expect("fraction rule paints");
        let root = cx
            .debug_bounds("math-sqrt:layout:0")
            .expect("radical lays out");
        let index = cx
            .debug_bounds("math-root-index:layout:0")
            .expect("root index lays out");
        assert!(
            fraction.size.height > px(30.),
            "a stacked fraction is taller than one line: {fraction:?}"
        );
        assert!(
            rule.origin.y > fraction.origin.y
                && rule.origin.y < fraction.origin.y + fraction.size.height,
            "the fraction rule sits between numerator and denominator"
        );
        assert!(
            rule.size.width >= fraction.size.width - px(1.),
            "the fraction rule spans the wider of numerator and denominator"
        );
        assert!(
            index.origin.y < root.origin.y + px(4.),
            "the root index rises above the radicand"
        );
    }

    #[gpui::test]
    fn display_math_lays_out_scripts_and_limits(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| MathFixture {
            tex: r"x_i^2 + \sum_{n=1}^{\infty} n",
        });
        cx.simulate_resize(size(px(640.), px(400.)));
        cx.draw(point(px(0.), px(0.)), size(px(640.), px(400.)), |_, _| {
            view.into_any_element()
        });
        let script = cx
            .debug_bounds("math-script:layout:0")
            .expect("script lays out");
        let limits = cx
            .debug_bounds("math-limits:layout:0")
            .expect("limits lay out");
        assert!(
            script.size.height > px(20.),
            "sup/sub stack taller than the base line: {script:?}"
        );
        assert!(
            limits.size.height > px(40.),
            "big-operator limits add height above and below: {limits:?}"
        );
    }

    #[gpui::test]
    fn display_math_lays_out_matrix_rows(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| MathFixture {
            tex: r"\begin{pmatrix} a & b \\ c & d \end{pmatrix}",
        });
        cx.simulate_resize(size(px(640.), px(400.)));
        cx.draw(point(px(0.), px(0.)), size(px(640.), px(400.)), |_, _| {
            view.into_any_element()
        });
        let matrix = cx
            .debug_bounds("math-matrix:layout:0")
            .expect("matrix lays out");
        assert!(matrix.size.width > px(20.));
        assert!(
            matrix.size.height > px(40.),
            "two matrix rows stack: {matrix:?}"
        );
    }
}
