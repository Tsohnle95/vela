//! Read-only image documents shown in the editor area.

use super::*;
use gpui::{ImageSource, StyledImage};

/// Image file extensions supported by GPUI's native image loader. Keep this
/// list aligned with the decoder formats (including SVG) rather than the
/// composer's old extension list.
pub(super) fn is_image_path(rel: &str) -> bool {
    Path::new(rel)
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            matches!(
                extension.to_ascii_lowercase().as_str(),
                "png"
                    | "jpg"
                    | "jpeg"
                    | "gif"
                    | "webp"
                    | "bmp"
                    | "ico"
                    | "tif"
                    | "tiff"
                    | "svg"
                    | "pnm"
            )
        })
}

/// The path the image loader should read. Workspace files are addressed by
/// their relative key; standalone files by the absolute path the document
/// convention already uses for text.
pub(super) fn absolute_path(key: &DocumentKey) -> PathBuf {
    let rel = Path::new(&key.rel);
    if rel.is_absolute() {
        rel.to_path_buf()
    } else {
        Path::new(&key.directory).join(rel)
    }
}

fn panel_message(
    selector: &'static str,
    title: &'static str,
    detail: String,
    color: gpui::Rgba,
    theme: &Theme,
) -> AnyElement {
    div()
        .debug_selector(move || selector.into())
        .flex_1()
        .min_h_0()
        .w_full()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap(px(5.))
        .px(px(24.))
        .text_center()
        .child(
            div()
                .text_size(px(13.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.text)
                .child(title),
        )
        .child(div().text_size(px(11.)).text_color(color).child(detail))
        .into_any_element()
}

/// A read-only document surface for a file-backed image. Loads through the
/// same asynchronous GPUI asset loader as inline Markdown images, so the UI
/// thread never reads the file.
pub(super) fn render_image_document(
    key: &DocumentKey,
    focus: &gpui::FocusHandle,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let theme = Theme::default();
    let name = key
        .rel
        .rsplit('/')
        .next()
        .filter(|name| !name.is_empty())
        .unwrap_or(&key.rel)
        .to_owned();
    let source = ImageSource::from(absolute_path(key));
    let resolved = markdown_images::resolve(&source, window, cx);
    let body = match resolved {
        None => panel_message(
            "image-viewer-loading",
            "Loading image…",
            name.clone(),
            theme.faint,
            &theme,
        ),
        Some(Err(())) => panel_message(
            "image-viewer-error",
            "Could not load image",
            format!("{name} is missing, unreadable, or not a decodable image."),
            theme.dim,
            &theme,
        ),
        Some(Ok(image)) => {
            let natural = image.size(0);
            let width = natural.width.0.max(0);
            let height = natural.height.0.max(0);
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_h_0()
                .w_full()
                .child(
                    div()
                        .flex_1()
                        .min_h_0()
                        .w_full()
                        .p(px(18.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            div()
                                .debug_selector(|| "image-viewer-image".into())
                                .size_full()
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(
                                    gpui::img(image)
                                        .size_full()
                                        .object_fit(gpui::ObjectFit::ScaleDown),
                                ),
                        ),
                )
                .child(
                    div()
                        .debug_selector(|| "image-viewer-meta".into())
                        .h(px(28.))
                        .flex_shrink_0()
                        .px(px(12.))
                        .flex()
                        .items_center()
                        .justify_end()
                        .gap(px(8.))
                        .text_size(px(10.5))
                        .text_color(theme.faint)
                        .child(SharedString::from(name.clone()))
                        .child(SharedString::from(format!("{width} × {height}"))),
                )
                .into_any_element()
        }
    };
    div()
        .id(SharedString::from(format!(
            "image-viewer:{}:{}",
            key.workspace, key.rel
        )))
        .debug_selector(|| "image-viewer".into())
        .track_focus(focus)
        .role(Role::Group)
        .aria_label(format!("Image preview: {name}"))
        .size_full()
        .min_h_0()
        .w_full()
        .flex()
        .flex_col()
        .bg(theme.editor)
        .child(body)
        .into_any_element()
}

impl VelaApp {
    /// A Markdown image has no document identity of its own; open its local
    /// file path in the calling session's document workspace. Relative paths
    /// resolve against that session's workspace, never the process cwd.
    pub(super) fn open_markdown_image(
        &mut self,
        session: &str,
        uri: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(directory) = self.session_workspace_root(session) else {
            return;
        };
        let Some(path) = markdown_images::local_path(uri, Some(&directory)) else {
            return;
        };
        let Some(workspace) = self.document_scopes.get(session).cloned() else {
            return;
        };
        let directory_text = directory.to_string_lossy().into_owned();
        let rel = match path.strip_prefix(&directory) {
            Ok(relative) if !relative.as_os_str().is_empty() => {
                let Some(relative) = relative.to_str() else {
                    return;
                };
                relative.replace(std::path::MAIN_SEPARATOR, "/")
            }
            _ => path.to_string_lossy().into_owned(),
        };
        let key = DocumentKey::in_workspace(workspace, directory_text, rel);
        self.open_document_tab(key, false, window, cx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use gpui::{TestAppContext, VisualTestContext};

    const PIXEL_PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";

    #[test]
    fn image_classifier_covers_gpui_decoders_case_insensitively() {
        for name in [
            "a.png", "a.JPG", "a.jpeg", "a.gif", "a.webp", "a.bmp", "a.ico", "a.tif", "a.tiff",
            "a.svg", "a.pnm",
        ] {
            assert!(is_image_path(name), "{name} should be an image");
        }
        for name in ["a.txt", "a.rs", "a.png.txt", "png", ""] {
            assert!(!is_image_path(name), "{name} should stay a text document");
        }
    }

    struct ImageViewFixture {
        key: DocumentKey,
        focus: gpui::FocusHandle,
    }

    impl Render for ImageViewFixture {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            render_image_document(&self.key, &self.focus, window, cx)
        }
    }

    fn draw_fixture(view: &gpui::Entity<ImageViewFixture>, cx: &mut VisualTestContext) {
        cx.draw(point(px(0.), px(0.)), size(px(800.), px(600.)), |_, _| {
            view.clone().into_any_element()
        });
    }

    #[gpui::test]
    fn image_document_loads_a_real_local_file(cx: &mut TestAppContext) {
        let directory = tempfile::tempdir().unwrap();
        let png = STANDARD.decode(PIXEL_PNG).unwrap();
        std::fs::write(directory.path().join("pixel.png"), png).unwrap();
        let key = DocumentKey::in_workspace(
            "workspace".into(),
            directory.path().to_string_lossy().into_owned(),
            "pixel.png".into(),
        );
        let (view, cx) = cx.add_window_view(|_, cx| ImageViewFixture {
            key,
            focus: cx.focus_handle(),
        });
        cx.simulate_resize(size(px(800.), px(600.)));
        draw_fixture(&view, cx);
        for _ in 0..8 {
            cx.run_until_parked();
            draw_fixture(&view, cx);
        }
        assert!(cx.debug_bounds("image-viewer").is_some());
        assert!(cx.debug_bounds("image-viewer-image").is_some());
        assert!(cx.debug_bounds("image-viewer-meta").is_some());
        assert!(cx.debug_bounds("image-viewer-loading").is_none());
        assert!(cx.debug_bounds("image-viewer-error").is_none());
    }

    #[gpui::test]
    fn image_document_missing_file_reaches_a_finite_error_state(cx: &mut TestAppContext) {
        let directory = tempfile::tempdir().unwrap();
        let key = DocumentKey::in_workspace(
            "workspace".into(),
            directory.path().to_string_lossy().into_owned(),
            "missing.png".into(),
        );
        let (view, cx) = cx.add_window_view(|_, cx| ImageViewFixture {
            key,
            focus: cx.focus_handle(),
        });
        cx.simulate_resize(size(px(800.), px(600.)));
        draw_fixture(&view, cx);
        for _ in 0..8 {
            cx.run_until_parked();
            draw_fixture(&view, cx);
        }
        assert!(cx.debug_bounds("image-viewer-error").is_some());
        assert!(cx.debug_bounds("image-viewer-loading").is_none());
        assert!(cx.debug_bounds("image-viewer-image").is_none());
    }
}
