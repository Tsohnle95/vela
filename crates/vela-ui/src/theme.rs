use gpui::{Rgba, rgb};

/// Vela's default Daybreak appearance, taken from the original appearance
/// profile. Tokens keep the product's light paper surfaces, blue
/// signal, and hairline dividers.
#[derive(Clone, Copy)]
pub struct Theme {
    pub dark: bool,
    pub shell: vela_core::appearance::Shell,
    /// Surface tokens for the floating `aurora` shell. The Codex shell never
    /// reads them, so every other appearance merely carries fallbacks.
    pub aurora: AuroraColors,
    kitty: bool,
    paper: bool,
    pub bg: Rgba,
    pub top: Rgba,
    pub rail: Rgba,
    pub panel: Rgba,
    pub agent: Rgba,
    pub editor: Rgba,
    pub inset: Rgba,
    pub compose: Rgba,
    pub elevated: Rgba,
    pub selected: Rgba,
    pub text: Rgba,
    pub dim: Rgba,
    pub faint: Rgba,
    pub accent: Rgba,
    pub send_ink: Rgba,
    pub accent_soft: Rgba,
    pub green: Rgba,
    pub red: Rgba,
    pub yellow: Rgba,
    pub border: Rgba,
    pub border_soft: Rgba,
    pub border_strong: Rgba,
    pub user_bubble: Rgba,
    pub code_bg: Rgba,
    /// Token colors for editor and code-fence syntax highlighting, resolved
    /// from the active appearance's `syntax*` palette keys.
    pub syntax: SyntaxPalette,
}

/// Aurora reuses the active appearance's tokens. These are the derived
/// surfaces the edge-to-edge shell paints; there is no aurora-only palette.
#[derive(Clone, Copy, Debug)]
pub struct AuroraColors {
    pub panel: Rgba,
    pub sidebar: Rgba,
    pub search: Rgba,
    pub composer: Rgba,
    pub hover: Rgba,
    pub edge: Rgba,
    pub placeholder: Rgba,
    pub auto_accept: Rgba,
    pub submit: Rgba,
}

/// One resolved color per syntax token class. Vela's editor and Markdown code
/// fences share this palette so both surfaces match the active appearance.
#[derive(Clone, Copy)]
pub struct SyntaxPalette {
    pub keyword: Rgba,
    pub function: Rgba,
    pub string: Rgba,
    pub comment: Rgba,
    pub number: Rgba,
    pub variable: Rgba,
    pub attribute: Rgba,
    pub ty: Rgba,
    pub constant: Rgba,
    pub operator: Rgba,
    pub punctuation: Rgba,
    pub tag: Rgba,
    pub tag_punctuation: Rgba,
    pub decorator: Rgba,
    pub namespace: Rgba,
    pub regexp: Rgba,
}

thread_local! { static ACTIVE_APPEARANCE: std::cell::RefCell<String> = std::cell::RefCell::new("daybreak".into()); }
thread_local! { static ACTIVE_SHELL: std::cell::Cell<vela_core::appearance::Shell> = const { std::cell::Cell::new(vela_core::appearance::Shell::Codex) }; }

pub fn set_appearance(id: &str) {
    ACTIVE_APPEARANCE
        .with(|active| *active.borrow_mut() = vela_core::appearance::profile(id).id.clone());
}

pub fn set_shell(shell: vela_core::appearance::Shell) {
    ACTIVE_SHELL.with(|active| active.set(shell));
}

pub fn shell() -> vela_core::appearance::Shell {
    ACTIVE_SHELL.with(std::cell::Cell::get)
}

impl Default for Theme {
    fn default() -> Self {
        ACTIVE_APPEARANCE
            .with(|active| Self::from_profile(vela_core::appearance::profile(&active.borrow())))
    }
}

impl Theme {
    pub fn from_profile(profile: &vela_core::appearance::Appearance) -> Self {
        // Appearances that predate the syntax palette would render every
        // token black. Fall back to the scheme's default palette (Midnight for
        // dark, Daybreak for light) so every theme has a coherent, vibrant
        // set of code colours instead of flat ink.
        let scheme_default =
            vela_core::appearance::profile(if profile.scheme == "dark" {
                "midnight"
            } else {
                "daybreak"
            });
        let c = |key: &str| {
            color(
                profile
                    .colors
                    .get(key)
                    .or_else(|| scheme_default.colors.get(key))
                    .map(String::as_str)
                    .unwrap_or("#000000"),
            )
        };
        let accent = c("accent");
        let aurora = AuroraColors {
            panel: c("pane"),
            sidebar: c("rail"),
            search: c("tab"),
            composer: c("compose"),
            hover: c("selected"),
            edge: c("lineStrong"),
            placeholder: c("faint"),
            auto_accept: c("lineSoft"),
            submit: c("selected"),
        };
        // `syntaxTagPunctuation` is optional: appearances that predate the
        // dedicated HTML tag-bracket token keep their generic punctuation
        // color instead of falling back to black.
        let tag_punctuation = profile
            .colors
            .get("syntaxTagPunctuation")
            .map_or_else(|| c("syntaxPunctuation"), |value| color(value));
        let syntax = SyntaxPalette {
            keyword: c("syntaxKeyword"),
            function: c("syntaxFunction"),
            string: c("syntaxString"),
            comment: c("syntaxComment"),
            number: c("syntaxNumber"),
            variable: c("syntaxVariable"),
            attribute: c("syntaxAttribute"),
            ty: c("syntaxType"),
            constant: c("syntaxConstant"),
            operator: c("syntaxOperator"),
            punctuation: c("syntaxPunctuation"),
            tag: c("syntaxTag"),
            tag_punctuation,
            decorator: c("syntaxDecorator"),
            namespace: c("syntaxNamespace"),
            regexp: c("syntaxRegexp"),
        };
        let mut theme = Self {
            dark: profile.scheme == "dark",
            shell: shell(),
            aurora,
            kitty: profile.id == "kitty",
            paper: profile.id == "paper",
            bg: c("base"),
            top: c("top"),
            rail: c("rail"),
            panel: c("pane"),
            agent: c("agent"),
            editor: c("editor"),
            inset: c("tab"),
            compose: c("compose"),
            elevated: c("card"),
            selected: c("selected"),
            text: c("ink"),
            dim: c("muted"),
            faint: c("faint"),
            accent,
            send_ink: c("sendInk"),
            accent_soft: Rgba { a: 0.10, ..accent },
            green: c("good"),
            red: c("danger"),
            // `yellow` is UI chrome (warnings, favorites, conflict banners).
            // It historically aliased `syntaxString`; `warning` preserves that
            // value now that syntax follows VS Code's Default Modern palettes.
            yellow: profile
                .colors
                .get("warning")
                .map_or_else(|| c("syntaxString"), |value| color(value)),
            border: c("line"),
            border_soft: c("lineSoft"),
            border_strong: c("lineStrong"),
            user_bubble: c("user"),
            code_bg: c("console"),
            syntax,
        };
        if theme.is_crisp() && profile.id == "midnight" {
            theme.panel = rgb(0x212123);
            theme.bg = theme.panel;
            theme.agent = rgb(0x19191b);
            theme.compose = rgb(0x343436);
            theme.elevated = rgb(0x2d2d30);
            theme.selected = rgb(0x323234);
            theme.text = rgb(0xf7f7f8);
            theme.dim = rgb(0xd3d3d6);
            theme.faint = rgb(0x969699);
            theme.user_bubble = rgb(0x183e75);
        }
        theme
    }

    pub fn is_crisp(&self) -> bool {
        self.shell == vela_core::appearance::Shell::Crisp
    }
    pub fn is_kitty(&self) -> bool {
        self.kitty
    }

    pub fn is_aurora(&self) -> bool {
        self.shell == vela_core::appearance::Shell::Aurora
    }

    pub fn small_shadow(&self) -> Vec<gpui::BoxShadow> {
        vec![
            gpui::BoxShadow::new(
                gpui::px(0.),
                gpui::px(1.),
                rgba(0, 0, 0, if self.kitty { 0.30 } else { 0.18 }).into(),
            )
            .blur_radius(gpui::px(2.)),
            gpui::BoxShadow {
                offset: gpui::point(gpui::px(0.), gpui::px(1.)),
                blur_radius: gpui::px(0.),
                spread_radius: gpui::px(0.),
                inset: true,
                color: if self.kitty {
                    rgba(231, 231, 238, 0.05).into()
                } else {
                    rgba(255, 255, 255, 0.03).into()
                },
            },
        ]
    }

    pub fn medium_shadow(&self) -> Vec<gpui::BoxShadow> {
        let (ink, first, y, blur, second) = if self.kitty {
            ((0, 0, 0), 0.24, 14., 36., 0.32)
        } else if self.paper {
            ((67, 48, 33), 0.08, 16., 38., 0.10)
        } else {
            ((0, 0, 0), 0.10, 10., 30., 0.18)
        };
        vec![
            gpui::BoxShadow::new(
                gpui::px(0.),
                gpui::px(2.),
                rgba(ink.0, ink.1, ink.2, first).into(),
            )
            .blur_radius(gpui::px(8.)),
            gpui::BoxShadow::new(
                gpui::px(0.),
                gpui::px(y),
                rgba(ink.0, ink.1, ink.2, second).into(),
            )
            .blur_radius(gpui::px(blur)),
        ]
    }

    pub fn large_shadow(&self) -> Vec<gpui::BoxShadow> {
        let (ink, first, y, blur, second) = if self.kitty {
            ((0, 0, 0), 0.22, 12., 30., 0.28)
        } else if self.paper {
            ((67, 48, 33), 0.06, 12., 28., 0.08)
        } else {
            ((0, 0, 0), 0.07, 10., 24., 0.09)
        };
        vec![
            gpui::BoxShadow::new(
                gpui::px(0.),
                gpui::px(2.),
                rgba(ink.0, ink.1, ink.2, first).into(),
            )
            .blur_radius(gpui::px(6.)),
            gpui::BoxShadow::new(
                gpui::px(0.),
                gpui::px(y),
                rgba(ink.0, ink.1, ink.2, second).into(),
            )
            .blur_radius(gpui::px(blur)),
        ]
    }
}

pub fn color(value: &str) -> Rgba {
    if let Some(value) = value.strip_prefix('#') {
        return rgb(u32::from_str_radix(value, 16).unwrap_or(0));
    }
    if let Some(values) = value
        .strip_prefix("rgba(")
        .and_then(|s| s.strip_suffix(')'))
    {
        let channels = values
            .split(',')
            .filter_map(|v| v.trim().parse::<f32>().ok())
            .collect::<Vec<_>>();
        if let [r, g, b, a] = channels.as_slice() {
            return rgba(*r as u8, *g as u8, *b as u8, *a);
        }
    }
    rgba(0, 0, 0, 0.)
}

pub fn rgba(r: u8, g: u8, b: u8, a: f32) -> Rgba {
    Rgba {
        r: r as f32 / 255.0,
        g: g as f32 / 255.0,
        b: b as f32 / 255.0,
        a,
    }
}

pub const FONT_UI: &str = "Vela Sans";
pub const CHAT_SIZE: f32 = 14.;
pub const CHAT_LEADING: f32 = 22.75;
pub const FONT_MONO: &str = "Menlo";
thread_local! {static SOURCE_FONT: std::cell::Cell<&'static str> = const {std::cell::Cell::new(FONT_MONO)};}

pub fn initialize_source_font(cx: &gpui::App) {
    // Chromium's ui-monospace resolves to the system mono family on macOS.
    // Select the family through GPUI's actual font loader; PostScript-name
    // requests for the private system face can silently return a serif font.
    #[cfg(target_os = "macos")]
    {
        // Terminal ships public SF Mono faces on macOS. Load the installed fonts
        // locally; never redistribute Apple's font files with the application.
        let fonts = ["Regular", "RegularItalic", "Bold", "BoldItalic"].into_iter()
        .filter_map(|face|std::fs::read(format!("/System/Applications/Utilities/Terminal.app/Contents/Resources/Fonts/SF-Mono-{face}.otf")).ok())
        .map(std::borrow::Cow::Owned).collect::<Vec<_>>();
        if !fonts.is_empty() {
            let _ = cx.text_system().add_fonts(fonts);
        }
        for name in ["SF Mono", FONT_MONO] {
            let id = cx.text_system().resolve_font(&gpui::font(name));
            if cx
                .text_system()
                .get_font_for_id(id)
                .is_some_and(|font| font.family.as_ref() == name)
            {
                SOURCE_FONT.with(|font| font.set(name));
                tracing::debug!(family = name, "selected source editor font");
                break;
            }
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = cx;
}

pub fn source_font() -> &'static str {
    SOURCE_FONT.with(std::cell::Cell::get)
}

pub fn ui_font() -> gpui::Font {
    gpui::Font {
        fallbacks: Some(gpui::FontFallbacks::from_fonts(
            [
                // CoreText otherwise recursively chooses compact UI emoji
                // through Helvetica before reaching the browser's emoji face.
                "Apple Color Emoji",
                "Segoe UI",
                "Helvetica",
                "Arial",
                "Segoe UI Emoji",
                "Segoe UI Symbol",
            ]
            .into_iter()
            .map(str::to_owned)
            .collect(),
        )),
        ..gpui::font(FONT_UI)
    }
}

/// Static Inter instances keep Markdown shaping and inherited UI text on
/// the same face, including bold and medium runs.
pub fn agent_font() -> gpui::Font {
    ui_font()
}

pub fn source_editor_font() -> gpui::Font {
    gpui::Font {
        fallbacks: Some(gpui::FontFallbacks::from_fonts(
            ["Apple Color Emoji", "Menlo", "Consolas", "Liberation Mono"]
                .into_iter()
                .map(str::to_owned)
                .collect(),
        )),
        ..gpui::font(source_font())
    }
}

/// The reference Markdown CSS resolves its monospace fallback to Menlo on
/// macOS (7.5256348px per character at 12.5px), independently of the editor.
pub fn markdown_code_font() -> gpui::Font {
    gpui::Font {
        family: FONT_MONO.into(),
        ..source_editor_font()
    }
}

pub const TITLEBAR_HEIGHT: f32 = 44.0;
pub const RAIL_WIDTH: f32 = 50.0;
pub const SIDEBAR_WIDTH: f32 = 230.0;
pub const AGENT_WIDTH: f32 = 325.0;
pub const PANEL_RADIUS: f32 = 16.0;

/// Aurora's reference interior geometry. The shell is edge-to-edge, so only
/// the sidebar width, header rows and composer stay fixed at 1155x775.
pub const AURORA_SIDEBAR_WIDTH: f32 = 226.0;
pub const AURORA_HEADER_HEIGHT: f32 = 45.0;
/// Native traffic lights occupy the window's top-left 80×40 strip. The sidebar
/// header reserves it; when the sidebar is hidden the main surface must too.
pub const AURORA_TRAFFIC_LIGHT_INSET: f32 = 80.0;
pub const AURORA_SEARCH_HEIGHT: f32 = 23.0;
pub const AURORA_NAV_ROW_HEIGHT: f32 = 23.0;
pub const AURORA_SESSION_ROW_HEIGHT: f32 = 22.0;
pub const AURORA_COMPOSER_WIDTH: f32 = 641.0;
pub const AURORA_COMPOSER_HEIGHT: f32 = 31.0;
pub const AURORA_COMPOSER_FOOTER_HEIGHT: f32 = 18.0;
/// Five 20px hit areas with 12px glyphs, 4px between pills (24px
/// centre-to-centre) and an 8px inset from the window's right edge. The
/// reference cluster is vertically centred at y 21.5 (button top 11.5) in the
/// edge-to-edge window.
pub const AURORA_TOP_RIGHT_ICON: f32 = 20.0;
pub const AURORA_TOP_RIGHT_GLYPH: f32 = 12.0;
pub const AURORA_TOP_RIGHT_GAP: f32 = 4.0;
pub const AURORA_TOP_RIGHT_INSET: f32 = 8.0;
pub const AURORA_TOP_RIGHT_TOP: f32 = 11.5;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn appearances_without_a_syntax_palette_inherit_their_scheme_default() {
        // Thirteen appearances predate the syntax palette. They must resolve to
        // their scheme's vibrant default rather than rendering every token
        // black, which made the editor look stale on those themes.
        for appearance in vela_core::appearance::profiles() {
            if appearance.colors.contains_key("syntaxTag") {
                continue;
            }
            let theme = Theme::from_profile(appearance);
            let expected = if appearance.scheme == "dark" {
                gpui::rgb(0x569cd6)
            } else {
                gpui::rgb(0x0550ae)
            };
            assert_eq!(
                theme.syntax.tag, expected,
                "{} must inherit its scheme's tag colour",
                appearance.id
            );

        }
    }

    /// Aurora is an interface: its surfaces follow whichever color theme is
    /// active, so Midnight and Daybreak produce genuinely different shells.
    #[test]
    fn aurora_surfaces_follow_the_active_color_theme() {
        set_shell(vela_core::appearance::Shell::Aurora);
        let midnight = Theme::from_profile(vela_core::appearance::profile("midnight"));
        assert!(midnight.is_aurora());
        assert_eq!(midnight.aurora.panel, color("#1d1d1d"));
        assert_eq!(midnight.aurora.sidebar, color("#242424"));
        assert_eq!(midnight.aurora.search, color("#303030"));
        assert_eq!(midnight.aurora.composer, color("#363636"));
        assert_eq!(midnight.aurora.hover, color("#303030"));
        assert_eq!(midnight.aurora.edge, color("rgba(255,255,255,.20)"));
        assert_eq!(midnight.aurora.placeholder, color("#afafaf"));
        assert_eq!(midnight.accent, color("#63a8f8"));

        let daybreak = Theme::from_profile(vela_core::appearance::profile("daybreak"));
        assert_eq!(daybreak.aurora.panel, color("#fcfcfc"));
        assert_eq!(daybreak.aurora.sidebar, color("#f4f4f4"));
        assert_eq!(daybreak.aurora.search, color("#f3f3f3"));
        assert_eq!(daybreak.aurora.composer, color("#ffffff"));
        assert_eq!(daybreak.accent, color("#3a83f7"));

        set_shell(vela_core::appearance::Shell::Codex);
        let codex = Theme::from_profile(vela_core::appearance::profile("midnight"));
        assert!(!codex.is_aurora());
    }

    /// Panel and section dividers paint `Theme::border`; the reference tokens
    /// are `--border`, `--border-subtle` and `--border-strong`
    /// (`archive/vela-electron/src/renderer/src/theme.tsx:165-167`).
    #[test]
    fn divider_tokens_match_reference_hairlines() {
        let light = Theme::from_profile(vela_core::appearance::profile("daybreak"));
        assert_eq!(
            light.border,
            rgba(0, 0, 0, 0.10),
            "Source --border is rgba(0,0,0,.10) in light"
        );
        assert_eq!(
            light.border_soft,
            rgba(0, 0, 0, 0.05),
            "Source --border-subtle is rgba(0,0,0,.05) in light"
        );
        assert_eq!(
            light.border_strong,
            rgba(0, 0, 0, 0.15),
            "Source --border-strong is rgba(0,0,0,.15) in light"
        );

        let dark = Theme::from_profile(vela_core::appearance::profile("midnight"));
        assert_eq!(
            dark.border,
            rgba(255, 255, 255, 0.15),
            "Source --border is rgba(255,255,255,.15) in dark"
        );
        assert_eq!(
            dark.border_soft,
            rgba(255, 255, 255, 0.05),
            "Source --border-subtle is rgba(255,255,255,.05) in dark"
        );
        assert_eq!(
            dark.border_strong,
            rgba(255, 255, 255, 0.20),
            "Source --border-strong is rgba(255,255,255,.20) in dark"
        );
    }
}
