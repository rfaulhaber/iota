//! The gutter beside a window's text, and what a line's hints draw in it and
//! beneath the text (docs/display.org DV-5, DV-6). Decided once, in cells, so
//! every client leaves the same room and draws the same hint of several.

use iota_protocol::{LineHint, StyleId, StyledSpan};

use crate::ViewState;

/// The gutter's width in a window of `rows` rows from line `first_line`, each
/// `width` cells: the line numbers, right-aligned, and one last cell for signs.
/// At least 4 cells (vim's `numberwidth=4` look), more only when a line in the
/// window has a number that needs them, and none in a window that would be left
/// without a cell of text.
pub fn gutter_cells(view: &ViewState, first_line: u64, rows: u16, width: u16) -> u16 {
    let end = first_line.saturating_add(u64::from(rows));
    let last_present = view.lines.range(first_line..end).next_back();
    let digits = last_present.map_or(1, |(&line, _)| digit_count(line + 1));
    let gutter = (digits + 1).max(4);
    if width > gutter { gutter } else { 0 }
}

/// The number of decimal digits in `n` (`n >= 1`: line numbers are 1-based).
fn digit_count(mut n: u64) -> u16 {
    let mut digits = 1u16;
    while n >= 10 {
        n /= 10;
        digits += 1;
    }
    digits
}

/// The text for the gutter's last cell. If the line has two, the last wins.
pub fn sign_of(hints: &[LineHint]) -> Option<&StyledSpan> {
    hints.iter().rev().find_map(|hint| match hint {
        LineHint::Sign(sign) => Some(sign),
        LineHint::Fill(_) => None,
    })
}

/// The style whose background covers the line's whole width. If the line has
/// two, the last wins.
pub fn fill_of(hints: &[LineHint]) -> Option<StyleId> {
    hints.iter().rev().find_map(|hint| match hint {
        LineHint::Fill(style) => Some(*style),
        LineHint::Sign(_) => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A view that has been sent `lines`, all empty.
    fn view(lines: std::ops::Range<u64>) -> ViewState {
        ViewState {
            lines: lines.map(|line| (line, vec![])).collect(),
            ..ViewState::default()
        }
    }

    #[test]
    fn the_gutter_widens_with_the_largest_number_in_the_window() {
        assert_eq!(gutter_cells(&view(0..1), 0, 24, 80), 4);
        assert_eq!(gutter_cells(&view(0..999), 990, 24, 80), 4);
        assert_eq!(gutter_cells(&view(0..1000), 990, 24, 80), 5);
        assert_eq!(gutter_cells(&view(0..10_000), 9_990, 24, 80), 6);
        // Only the lines the window shows count.
        assert_eq!(gutter_cells(&view(0..10_000), 0, 24, 80), 4);
        // Nothing sent yet, and no row to show it in.
        assert_eq!(gutter_cells(&view(0..0), 0, 24, 80), 4);
        assert_eq!(gutter_cells(&view(0..10_000), 5_000, 0, 80), 4);
    }

    #[test]
    fn a_window_with_no_cell_to_spare_has_no_gutter() {
        assert_eq!(gutter_cells(&view(0..1), 0, 24, 5), 4);
        for width in 0..=4 {
            assert_eq!(gutter_cells(&view(0..1), 0, 24, width), 0, "{width}");
        }
        assert_eq!(gutter_cells(&view(0..1000), 990, 24, 5), 0);
    }

    #[test]
    fn the_last_of_two_hints_wins() {
        let sign = |text: &str| StyledSpan {
            text: text.to_owned(),
            style: StyleId(1),
        };
        let hints = [
            LineHint::Fill(StyleId(2)),
            LineHint::Sign(sign("a")),
            LineHint::Fill(StyleId(3)),
            LineHint::Sign(sign("b")),
        ];
        assert_eq!(fill_of(&hints), Some(StyleId(3)));
        assert_eq!(sign_of(&hints), Some(&sign("b")));
        assert_eq!(fill_of(&hints[1..2]), None);
        assert_eq!(sign_of(&hints[..1]), None);
    }
}
