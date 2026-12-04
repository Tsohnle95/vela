//! Rendered one-time mobile pairing QR.
//!
//! Source renders `qrcode.toDataURL(...)` into an `<img>`. Native encodes the
//! same `vela://connect` URL with the pure-Rust `qrcode` encoder and paints the
//! module matrix on a canvas, keeping a quiet zone so phones can lock on.
use super::*;

/// QR modules in row-major order plus the matrix width.
pub(super) fn modules(data: &str) -> Option<(usize, Vec<bool>)> {
    let code = qrcode::QrCode::new(data.as_bytes()).ok()?;
    let width = code.width();
    let modules = code
        .to_colors()
        .into_iter()
        .map(|color| color == qrcode::Color::Dark)
        .collect();
    Some((width, modules))
}

pub(super) fn render(data: &str, size: f32, dark: gpui::Rgba) -> AnyElement {
    let Some((width, modules)) = modules(data) else {
        return div().size(px(size)).into_any_element();
    };
    let margin = 2usize;
    let cells = (width + margin * 2) as f32;
    div()
        .debug_selector(|| "mobile-pairing-qr".into())
        .flex_none()
        .size(px(size))
        .child(gpui::canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            window.paint_quad(gpui::fill(
                bounds,
                gpui::Rgba {
                    r: 1.,
                    g: 1.,
                    b: 1.,
                    a: 1.,
                },
            ));
            let cell = bounds.size.width.as_f32() / cells;
            let mut path = gpui::PathBuilder::fill();
            for row in 0..width {
                for column in 0..width {
                    if !modules[row * width + column] {
                        continue;
                    }
                    let x = bounds.origin.x + px(cell * (column + margin) as f32);
                    let y = bounds.origin.y + px(cell * (row + margin) as f32);
                    path.move_to(point(x, y));
                    path.line_to(point(x + px(cell), y));
                    path.line_to(point(x + px(cell), y + px(cell)));
                    path.line_to(point(x, y + px(cell)));
                    path.close();
                }
            }
            if let Ok(path) = path.build() {
                window.paint_path(path, dark);
            }
        },
    )
        .size_full())
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pairing_urls_encode_a_square_module_matrix() {
        let (width, modules) = modules("vela://connect?v=2&p=fixture").expect("qr matrix");
        assert!(width >= 21, "a pairing URL needs a real QR version");
        assert_eq!(modules.len(), width * width);
        assert!(
            modules.iter().filter(|module| **module).count() > 20,
            "the matrix carries finder patterns and data"
        );
    }

    #[test]
    fn oversized_payloads_fail_gracefully() {
        let huge = "x".repeat(10_000);
        assert!(modules(&huge).is_none());
    }
}
