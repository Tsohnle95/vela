//! Static reference glyphs, filename precedence and palette. Geometry comes
//! from FileIcons/TreeFileGlyph; these are vector assets, not font substitutes.
use gpui::{Rgba, SharedString, Svg, prelude::*};
use serde_json::Value;
use std::sync::OnceLock;

/// Explorer language-glyph box. Both interfaces paint this size so a file row
/// keeps the same geometry in each shell.
pub(crate) const GLYPH_SIZE: f32 = 14.;

fn catalog() -> &'static Value {
    static CATALOG: OnceLock<Value> = OnceLock::new();
    CATALOG.get_or_init(|| {
        serde_json::from_str(include_str!("../assets/tree-icons.json"))
            .expect("bundled reference file icons")
    })
}

pub(crate) fn asset(path: &str) -> Option<&'static [u8]> {
    if let Some(name) = path
        .strip_prefix("file-tabs/")
        .and_then(|name| name.strip_suffix(".svg"))
    {
        return catalog()["tab_glyphs"][name].as_str().map(str::as_bytes);
    }
    let name = path.strip_prefix("tree-icons/")?.strip_suffix(".svg")?;
    catalog()["glyphs"][name].as_str().map(str::as_bytes)
}

pub(crate) fn paths() -> Vec<SharedString> {
    catalog()["glyphs"]
        .as_object()
        .expect("reference glyph map")
        .keys()
        .map(|name| format!("tree-icons/{name}.svg").into())
        .chain(
            catalog()["tab_glyphs"]
                .as_object()
                .expect("reference tab glyphs")
                .keys()
                .map(|name| SharedString::from(format!("file-tabs/{name}.svg"))),
        )
        .collect()
}

fn name(file: &str) -> &'static str {
    let base = file.rsplit('/').next().unwrap_or(file).to_lowercase();
    let catalog = catalog();
    if let Some(name) = catalog["exact"][&base].as_str() {
        return name;
    }
    for rule in catalog["contains"]
        .as_array()
        .expect("reference filename rules")
    {
        if base.contains(rule[0].as_str().expect("filename needle")) {
            return rule[1].as_str().expect("filename glyph");
        }
    }
    let extension = base.rsplit('.').next().unwrap_or(&base);
    catalog["extensions"][extension]
        .as_str()
        .unwrap_or("default")
}

/// The Explorer's language logos (`TreeFileGlyph` in the reference).
pub(crate) fn glyph(file: &str) -> Svg {
    let name = name(file);
    let palette = catalog()["colors"][name].as_str().unwrap_or("gray");
    let color = catalog()["palette"][palette]
        .as_str()
        .expect("icon palette color");
    gpui::svg()
        .path(format!("tree-icons/{name}.svg"))
        .size(gpui::px(GLYPH_SIZE))
        .flex_shrink_0()
        .text_color(crate::theme::color(color))
}

/// The reference `FileIcons.tsx` `FILE_GLYPHS` kind for one file name.
///
/// The Changes tree and its section headers paint the outline sheet glyphs from
/// `file-tabs/` (`FileIcon`), not the Explorer's language logos. Selection is by
/// extension first, then by bare name, then `generic`.
pub(crate) fn file_icon_kind(file: &str) -> &'static str {
    let base = file.rsplit('/').next().unwrap_or(file).to_lowercase();
    let extension = base.rsplit('.').next().unwrap_or(&base);
    let catalog = catalog();
    catalog["tab_rules"][extension]
        .as_str()
        .or_else(|| catalog["tab_rules"][&base].as_str())
        .unwrap_or("generic")
}

/// Asset path for the reference Changes-screen file glyph.
pub(crate) fn file_icon_path(file: &str) -> SharedString {
    format!("file-tabs/{}.svg", file_icon_kind(file)).into()
}

/// A Changes-screen file glyph that inherits the surrounding row colour, like
/// the reference's `currentColor` stroke.
pub(crate) fn file_icon(file: &str, diameter: f32, color: Rgba) -> Svg {
    gpui::svg()
        .path(file_icon_path(file))
        .size(gpui::px(diameter))
        .flex_shrink_0()
        .text_color(color)
}

pub(crate) fn tab_glyph(file: &str) -> Svg {
    gpui::svg()
        .path(file_icon_path(file))
        .size(gpui::px(13.))
        .flex_shrink_0()
        .text_color(crate::theme::Theme::default().faint)
}

#[cfg(test)]
mod tests {
    use super::{asset, file_icon_kind, file_icon_path, name};

    /// Common extensions and the glyph each one must resolve to. This is the
    /// snapshot that keeps a mis-keyed catalog entry (like the archived HTML
    /// hash) from silently reaching the explorer again.
    const COMMON_EXTENSION_GLYPHS: &[(&str, &str)] = &[
        ("index.html", "html"),
        ("about.HTML", "html"),
        ("styles/app.css", "css"),
        ("styles/app.scss", "sass"),
        ("src/main.js", "javascript"),
        ("src/app.ts", "typescript"),
        ("src/App.tsx", "react"),
        ("data.json", "json"),
        ("tsconfig.json", "typescript"),
        ("package.json", "npm"),
        ("README.md", "markdown"),
        ("docs/guide.markdown", "markdown"),
        ("assets/logo.png", "image"),
        ("assets/photo.jpg", "image"),
        ("assets/icon.svg", "svg"),
        ("fonts/inter.woff2", "font"),
        ("fonts/inter.ttf", "font"),
        ("src/lib.rs", "rust"),
        ("notes.txt", "text"),
        ("Dockerfile", "docker"),
        ("vite.config.ts", "vite"),
        (".gitignore", "git"),
        ("Makefile", "default"),
    ];

    fn glyph_svg(file: &str) -> &'static str {
        let name = name(file);
        let bytes = asset(&format!("tree-icons/{name}.svg"))
            .unwrap_or_else(|| panic!("{file} resolves to the unbound glyph {name}"));
        std::str::from_utf8(bytes).expect("glyph is text")
    }

    #[test]
    fn html_resolves_to_a_sheet_with_brackets_not_the_archived_hash() {
        assert_eq!(name("index.html"), "html");
        assert_eq!(name("about.HTML"), "html");
        let svg = glyph_svg("index.html");
        assert!(
            svg.starts_with("<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 16 16\">"),
            "the html glyph keeps the catalog's 16-unit wrapper: {svg}"
        );
        assert!(
            !svg.contains("M10.48 3.76"),
            "the archived hash path must never paint an HTML row: {svg}"
        );
        assert!(svg.contains("class=\"bg\""), "document sheet background");
        assert_eq!(
            svg.matches("A 0.650 0.650").count(),
            4,
            "the sheet carries two rounded angle brackets: {svg}"
        );
    }

    #[test]
    fn common_extensions_resolve_to_their_dedicated_glyph() {
        for (file, expected) in COMMON_EXTENSION_GLYPHS {
            assert_eq!(&name(file), expected, "{file} glyph mapping");
        }
    }

    #[test]
    fn common_extension_glyphs_are_bundled_sixteen_unit_vectors() {
        for (file, expected) in COMMON_EXTENSION_GLYPHS {
            let svg = glyph_svg(file);
            assert!(
                svg.contains("viewBox=\"0 0 16 16\""),
                "{file} must resolve to a 16-unit vector, got {expected}"
            );
            assert!(
                svg.contains("fill=\"currentColor\""),
                "{file} glyph must inherit the row colour"
            );
        }
    }

    #[test]
    fn changes_file_glyphs_use_the_reference_outline_assets() {
        assert_eq!(file_icon_kind("src/app.ts"), "code");
        assert_eq!(file_icon_path("src/app.ts"), "file-tabs/code.svg");
        assert_eq!(
            file_icon_path("docs/untracked.md"),
            "file-tabs/markdown.svg"
        );
        assert_eq!(file_icon_path("README.md"), "file-tabs/markdown.svg");
        assert_eq!(file_icon_path("package.json"), "file-tabs/json.svg");
        assert_eq!(file_icon_path("scripts/build.sh"), "file-tabs/shell.svg");
        assert_eq!(file_icon_path("tsconfig.json"), "file-tabs/json.svg");
        assert_eq!(file_icon_path(".gitignore"), "file-tabs/text.svg");
    }

    #[test]
    fn unknown_files_fall_back_to_the_generic_sheet_not_a_letter_badge() {
        assert_eq!(file_icon_kind("Makefile"), "generic");
        assert_eq!(file_icon_path("Makefile"), "file-tabs/generic.svg");
        assert_eq!(file_icon_path("src/data.weird"), "file-tabs/generic.svg");
        assert_eq!(file_icon_path(""), "file-tabs/generic.svg");
        for file in ["Makefile", "src/data.weird", ""] {
            let path = file_icon_path(file);
            assert!(
                path.starts_with("file-tabs/") && path.ends_with(".svg"),
                "{file} must resolve to a bundled glyph asset, got {path}"
            );
        }
    }

    #[test]
    fn changes_file_glyph_paths_resolve_to_bundled_svg_bytes() {
        for file in ["src/app.ts", "docs/untracked.md", "Makefile"] {
            let path = file_icon_path(file);
            let bytes = asset(path.as_ref()).expect("bundled glyph asset");
            let svg = std::str::from_utf8(bytes).expect("glyph is text");
            assert!(
                svg.contains("<svg"),
                "{file} resolved to {} which is not an SVG",
                path
            );
        }
    }

    #[test]
    fn every_reference_glyph_kind_is_bundled() {
        let catalog: serde_json::Value =
            serde_json::from_str(include_str!("../assets/tree-icons.json")).expect("catalog");
        for file in [
            "src/app.ts",
            "docs/untracked.md",
            "Makefile",
            "a.json",
            "a.png",
        ] {
            let path = file_icon_path(file);
            assert!(
                catalog["tab_glyphs"][file_icon_kind(file)].is_string(),
                "{path} is not in the bundled tab glyph catalog"
            );
        }
    }
}
