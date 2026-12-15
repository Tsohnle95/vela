//! Editor group layout for up to four simultaneous source panes.
//!
//! Mirrors the reference editor grid: two groups sit side by side, three use a
//! full-width second row, and four use a 2x2 grid. Percent cells keep the
//! layout deterministic and testable; dividers adjust the shared X/Y weights.

pub(super) const MAX_EDITOR_GROUPS: usize = 4;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct GroupCell {
    /// Percent of the group area, 0..100.
    pub left: f32,
    pub top: f32,
    pub width: f32,
    pub height: f32,
}

/// Percent geometry for each group. Splits clamp in the caller, so cells stay
/// fractional even when a resize hits its minimum.
pub(super) fn group_cells(count: usize, split_x: f32, split_y: f32) -> Vec<GroupCell> {
    let x = split_x.clamp(0.1, 0.9) * 100.;
    let y = split_y.clamp(0.1, 0.9) * 100.;
    match count {
        0 | 1 => vec![GroupCell {
            left: 0.,
            top: 0.,
            width: 100.,
            height: 100.,
        }],
        2 => vec![
            GroupCell {
                left: 0.,
                top: 0.,
                width: x,
                height: 100.,
            },
            GroupCell {
                left: x,
                top: 0.,
                width: 100. - x,
                height: 100.,
            },
        ],
        3 => vec![
            GroupCell {
                left: 0.,
                top: 0.,
                width: x,
                height: y,
            },
            GroupCell {
                left: x,
                top: 0.,
                width: 100. - x,
                height: y,
            },
            GroupCell {
                left: 0.,
                top: y,
                width: 100.,
                height: 100. - y,
            },
        ],
        _ => vec![
            GroupCell {
                left: 0.,
                top: 0.,
                width: x,
                height: y,
            },
            GroupCell {
                left: x,
                top: 0.,
                width: 100. - x,
                height: y,
            },
            GroupCell {
                left: 0.,
                top: y,
                width: x,
                height: 100. - y,
            },
            GroupCell {
                left: x,
                top: y,
                width: 100. - x,
                height: 100. - y,
            },
        ],
    }
}

/// How long a group's focus flash stays at full strength before fading.
pub(super) const FOCUS_FLASH_HOLD: std::time::Duration = std::time::Duration::from_millis(1000);
/// The fade tail after the hold. The tint is gone after this window.
pub(super) const FOCUS_FLASH_FADE: std::time::Duration = std::time::Duration::from_millis(250);

/// Opacity of the transient "this group gained focus" header tint. `None` once
/// the flash is over, so the caller can stop rendering and cancel its timer.
pub(super) fn focus_flash_opacity(elapsed: std::time::Duration) -> Option<f32> {
    if elapsed >= FOCUS_FLASH_HOLD + FOCUS_FLASH_FADE {
        return None;
    }
    if elapsed <= FOCUS_FLASH_HOLD {
        return Some(1.);
    }
    let faded = (elapsed - FOCUS_FLASH_HOLD).as_secs_f32() / FOCUS_FLASH_FADE.as_secs_f32();
    Some((1. - faded).clamp(0., 1.))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grid_geometry_matches_the_reference_shapes() {
        assert_eq!(group_cells(1, 0.5, 0.5).len(), 1);
        let two = group_cells(2, 0.5, 0.5);
        assert_eq!(two.len(), 2);
        assert!((two[0].width - 50.).abs() < 1e-4);
        assert!((two[1].left - 50.).abs() < 1e-4);
        assert!((two.iter().map(|cell| cell.width).sum::<f32>() - 100.).abs() < 1e-4);

        let three = group_cells(3, 0.4, 0.6);
        assert_eq!(three.len(), 3);
        assert!((three[0].width - 40.).abs() < 1e-4);
        assert!((three[1].left - 40.).abs() < 1e-4);
        assert!((three[1].width - 60.).abs() < 1e-4);
        assert!((three[2].top - 60.).abs() < 1e-4);
        assert_eq!(three[2].width, 100., "the third group spans the full row");

        let four = group_cells(4, 0.55, 0.45);
        assert_eq!(four.len(), 4);
        assert!((four[3].left - 55.).abs() < 1e-4);
        assert!((four[3].top - 45.).abs() < 1e-4);
        assert!((four[3].width - 45.).abs() < 1e-4);
        assert!((four[3].height - 55.).abs() < 1e-4);
        assert_eq!(group_cells(0, 0.5, 0.5).len(), 1);
    }

    #[test]
    fn focus_flash_holds_then_fades_then_disappears() {
        use std::time::Duration;
        assert_eq!(focus_flash_opacity(Duration::ZERO), Some(1.));
        assert_eq!(focus_flash_opacity(FOCUS_FLASH_HOLD), Some(1.));
        let midpoint = FOCUS_FLASH_HOLD + FOCUS_FLASH_FADE / 2;
        let opacity = focus_flash_opacity(midpoint).expect("still fading");
        assert!((opacity - 0.5).abs() < 1e-3);
        assert_eq!(focus_flash_opacity(FOCUS_FLASH_HOLD + FOCUS_FLASH_FADE), None);
        assert_eq!(
            focus_flash_opacity(FOCUS_FLASH_HOLD + FOCUS_FLASH_FADE * 2),
            None
        );
    }
}
