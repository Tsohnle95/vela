//! Palette data copied from Vela's `appearances.ts`.
use serde::Deserialize;
use std::{collections::HashMap, sync::OnceLock};

/// The interface shell, persisted in settings independently of the color
/// theme. Aurora reuses the active palette; it is not a palette of its own.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Shell {
    #[default]
    Codex,
    Aurora,
    Crisp,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Appearance {
    pub id: String,
    pub name: String,
    pub description: String,
    pub scheme: String,
    pub colors: HashMap<String, String>,
}

pub fn profiles() -> &'static [Appearance] {
    static PROFILES: OnceLock<Vec<Appearance>> = OnceLock::new();
    PROFILES.get_or_init(|| {
        serde_json::from_str(include_str!("appearances.json")).expect("bundled Vela palettes")
    })
}
pub fn profile(id: &str) -> &'static Appearance {
    profiles()
        .iter()
        .find(|p| p.id == id)
        .unwrap_or(&profiles()[0])
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn preserves_all_original_palettes_and_required_tokens() {
        assert_eq!(profiles().len(), 15);
        let mut ids = std::collections::HashSet::new();
        for profile in profiles() {
            assert!(ids.insert(&profile.id));
            for key in [
                "base",
                "top",
                "pane",
                "editor",
                "agent",
                "rail",
                "tab",
                "console",
                "ink",
                "muted",
                "faint",
                "line",
                "lineStrong",
                "accent",
                "good",
                "danger",
                "compose",
                "user",
                "card",
                "sendInk",
            ] {
                assert!(!profile.colors[key].is_empty(), "{}: {key}", profile.id);
            }
        }
        assert_eq!(profile("midnight").name, "Midnight");
        assert_eq!(profile("unknown-old-setting").id, "daybreak");
    }

    /// Midnight's syntax palette is VS Code's Default Dark Modern theme
    /// (`theme-defaults/themes/dark_modern.json` including `dark_plus.json`).
    /// Scope mapping: tag → `entity.name.tag`, attribute →
    /// `entity.other.attribute-name`, tagPunctuation →
    /// `punctuation.definition.tag`, string → `string`, comment → `comment`,
    /// keyword → `keyword`, number → `constant.numeric`, function →
    /// `entity.name.function`, type/namespace → `entity.name.type` /
    /// `entity.name.namespace`, variable → `variable`, constant →
    /// `variable.other.constant`, operator → `keyword.operator`, regexp →
    /// `string.regexp`, decorator → `entity.name.function.decorator`.
    /// Generic punctuation is a shared slot with no explicit scope in the
    /// supplied mapping, so it keeps Default Modern's default ink and HTML tag
    /// brackets use their own `syntaxTagPunctuation` token. `warning` keeps
    /// the old `syntaxString` value so the UI chrome that borrowed it does not
    /// shift with the syntax palette.
    #[test]
    fn midnight_pins_default_modern_dark_syntax() {
        let midnight = profile("midnight");
        for (token, expected) in [
            ("syntaxKeyword", "#569cd6"),
            ("syntaxFunction", "#dcdcaa"),
            ("syntaxString", "#ce9178"),
            ("syntaxComment", "#6a9955"),
            ("syntaxNumber", "#b5cea8"),
            ("syntaxVariable", "#9cdcfe"),
            ("syntaxAttribute", "#9cdcfe"),
            ("syntaxType", "#4ec9b0"),
            ("syntaxConstant", "#4fc1ff"),
            ("syntaxOperator", "#d4d4d4"),
            ("syntaxPunctuation", "#d4d4d4"),
            ("syntaxTag", "#569cd6"),
            ("syntaxTagPunctuation", "#808080"),
            ("syntaxDecorator", "#dcdcaa"),
            ("syntaxNamespace", "#4ec9b0"),
            ("syntaxRegexp", "#d16969"),
            ("warning", "#5ecc71"),
        ] {
            assert_eq!(midnight.colors[token], expected, "midnight {token}");
        }
    }

    /// Daybreak is the reference `codex` profile; only the composer surface had
    /// drifted from `appearances.ts:82`. The other tokens already matched.
    #[test]
    fn daybreak_pins_reference_codex_composer_surface() {
        assert_eq!(profile("daybreak").colors["compose"], "#ffffff");
    }

    /// Daybreak is the vibrant light palette: blue tags and attributes rather
    /// than VS Code Light Modern's maroon, which reads as rust on white. The
    /// scheme is deliberately colourful (purple attributes, red strings) while
    /// keeping every token distinct and readable on a white surface.
    #[test]
    fn daybreak_pins_the_vibrant_light_syntax() {
        let daybreak = profile("daybreak");
        for (token, expected) in [
            ("syntaxKeyword", "#0550ae"),
            ("syntaxFunction", "#8250df"),
            ("syntaxString", "#cf222e"),
            ("syntaxComment", "#6e7781"),
            ("syntaxNumber", "#0550ae"),
            ("syntaxVariable", "#953800"),
            ("syntaxAttribute", "#8250df"),
            ("syntaxType", "#953800"),
            ("syntaxConstant", "#0550ae"),
            ("syntaxOperator", "#24292f"),
            ("syntaxPunctuation", "#24292f"),
            ("syntaxTag", "#0550ae"),
            ("syntaxTagPunctuation", "#0550ae"),
            ("syntaxDecorator", "#8250df"),
            ("syntaxNamespace", "#953800"),
            ("syntaxRegexp", "#cf222e"),
        ] {
            assert_eq!(daybreak.colors[token], expected, "daybreak {token}");
        }
        for (token, value) in &daybreak.colors {
            if !token.starts_with("syntax") {
                continue;
            }
            assert!(
                !["#800000", "#e50000", "#a31515"].contains(&value.to_ascii_lowercase().as_str()),
                "daybreak {token} is VS Code's maroon, which reads as rust: {value}"
            );
        }
    }

    /// Both Default Modern palettes must expose every syntax slot the UI
    /// resolves, so a missing key cannot silently fall back to black.
    #[test]
    fn default_modern_palettes_define_every_syntax_token() {
        for id in ["midnight", "daybreak"] {
            let appearance = profile(id);
            for token in [
                "syntaxKeyword",
                "syntaxFunction",
                "syntaxString",
                "syntaxComment",
                "syntaxNumber",
                "syntaxVariable",
                "syntaxAttribute",
                "syntaxType",
                "syntaxConstant",
                "syntaxOperator",
                "syntaxPunctuation",
                "syntaxTag",
                "syntaxTagPunctuation",
                "syntaxDecorator",
                "syntaxNamespace",
                "syntaxRegexp",
            ] {
                assert!(
                    appearance.colors.get(token).is_some_and(|value| !value.is_empty()),
                    "{id} is missing {token}"
                );
            }
        }
    }

    #[test]
    fn every_theme_paints_the_rail_and_titlebar_the_same() {
        // The activity rail and the window's title bar are one continuous
        // surface. Eleven palettes had drifted a shade darker on the rail,
        // which reads as a broken theme rather than a deliberate panel.
        for appearance in profiles() {
            let colors = &appearance.colors;
            assert_eq!(
                colors.get("top"),
                colors.get("rail"),
                "{} paints a rail different from its titlebar",
                appearance.id
            );
        }
    }
}
