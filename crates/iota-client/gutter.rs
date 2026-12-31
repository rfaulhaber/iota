//! What is around a window's text: the gutter beside it, what a line's hints
//! draw there and beneath the text, and the window's label (docs/display.org
//! DV-5 to DV-7, DV-10). Decided once, in cells, so every client leaves the
//! same room, draws the same hint of several and calls a window the same.

use std::borrow::Cow;

use iota_protocol::{LineHint, StyleId, StyledSpan, ViewHint};
use unicode_segmentation::UnicodeSegmentation;

use crate::layout::is_cell_grid;
use crate::width::{cluster_width, painted};
use crate::{ViewState, printable_line};

/// The gutter's width in a window of `rows` rows from line `first_line`, each
/// `width` cells: the line numbers, right-aligned, and one last cell for signs.
/// With numbers at least 4 cells (vim's `numberwidth=4` look), more only when a
/// line in the window has a number that needs them; without, the signs' cell
/// alone. None in a window that would be left without a cell of text, nor in a
/// cell grid, whose first column is the window's.
pub fn gutter_cells(view: &ViewState, first_line: u64, rows: u16, width: u16) -> u16 {
    if is_cell_grid(view) {
        return 0;
    }
    let gutter = if has_line_numbers(view) {
        let end = first_line.saturating_add(u64::from(rows));
        let last_present = view.lines.range(first_line..end).next_back();
        let digits = last_present.map_or(1, |(&line, _)| digit_count(line + 1));
        (digits + 1).max(4)
    } else {
        1
    };
    if width > gutter { gutter } else { 0 }
}

/// Whether the gutter shows line numbers.
pub fn has_line_numbers(view: &ViewState) -> bool {
    !view.hints.contains(&ViewHint::NoLineNumbers)
}

/// What to call a window that shows `view`: the name its content was given,
/// else the last component of its path, else `[scratch]`. On one line and with
/// no control character, whatever named it.
pub fn view_label(view: &ViewState) -> Cow<'_, str> {
    let file_name = || {
        let path = view.path.as_deref()?;
        path.rsplit('/').next().filter(|name| !name.is_empty())
    };
    let label = view.name.as_deref().or_else(file_name);
    printable_line(label.unwrap_or("[scratch]"))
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

/// What the gutter's last cell shows beside a line with these `hints`: always
/// one cell of text, and `None` only without a sign. Of two signs the last wins.
/// A longer one is cut to its first cell, a control character spelled out as a
/// terminal is given it. One that begins with anything but a cell of text is a
/// blank in its style: a wider character would cover the text beside it.
pub fn sign_cell(hints: &[LineHint]) -> Option<StyledSpan> {
    let sign = hints.iter().rev().find_map(|hint| match hint {
        LineHint::Sign(sign) => Some(sign),
        LineHint::Fill(_) => None,
    })?;
    let first = sign.text.graphemes(true).next().unwrap_or_default();
    let first = painted(first, 1);
    let cell = first.graphemes(true).next();
    let cell = cell.filter(|cluster| cluster_width(cluster, 0, 1) == 1);
    Some(StyledSpan {
        text: cell.unwrap_or(" ").to_owned(),
        style: sign.style,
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
    fn without_line_numbers_only_the_signs_cell_is_left() {
        let mut view = view(0..10_000);
        view.hints = vec![ViewHint::NoLineNumbers];
        assert_eq!(gutter_cells(&view, 9_990, 24, 80), 1);
        assert_eq!(gutter_cells(&view, 9_990, 24, 2), 1);
        assert_eq!(gutter_cells(&view, 9_990, 24, 1), 0);
        assert_eq!(gutter_cells(&view, 9_990, 24, 0), 0);
    }

    #[test]
    fn a_cell_grid_has_no_gutter() {
        let mut view = view(0..10_000);
        for others in [&[][..], &[ViewHint::NoLineNumbers], &[ViewHint::Wrap]] {
            view.hints = [others, &[ViewHint::CellGrid]].concat();
            assert_eq!(gutter_cells(&view, 9_990, 24, 80), 0, "{others:?}");
        }
    }

    #[test]
    fn a_window_is_labeled_by_its_name_then_its_path() {
        let label = |name: Option<&str>, path: Option<&str>| {
            let view = ViewState {
                name: name.map(str::to_owned),
                path: path.map(str::to_owned),
                ..ViewState::default()
            };
            view_label(&view).into_owned()
        };
        assert_eq!(label(None, Some("/tmp/example.txt")), "example.txt");
        assert_eq!(label(None, Some("relative/name.lua")), "name.lua");
        assert_eq!(label(None, Some("no_slashes.rs")), "no_slashes.rs");
        assert_eq!(label(None, Some("trailing/")), "[scratch]");
        assert_eq!(label(None, None), "[scratch]");
        // A name is not a path: all of it shows.
        assert_eq!(label(Some("git: iota"), Some("/tmp/a.txt")), "git: iota");
        assert_eq!(label(Some("log: src/lib.rs"), None), "log: src/lib.rs");
        assert_eq!(label(Some("a\nb\u{1b}"), None), "a b^[");
        assert_eq!(label(None, Some("/tmp/a\nb\u{1b}")), "a b^[");
    }

    #[test]
    fn the_last_of_two_hints_wins() {
        let hints = [
            LineHint::Fill(StyleId(2)),
            LineHint::Sign(sign("a")),
            LineHint::Fill(StyleId(3)),
            LineHint::Sign(sign("b")),
        ];
        assert_eq!(fill_of(&hints), Some(StyleId(3)));
        assert_eq!(sign_cell(&hints), Some(sign("b")));
        assert_eq!(fill_of(&hints[1..2]), None);
        assert_eq!(sign_cell(&hints[..1]), None);
    }

    fn sign(text: &str) -> StyledSpan {
        StyledSpan {
            text: text.to_owned(),
            style: StyleId(1),
        }
    }

    #[test]
    fn a_sign_is_one_cell() {
        for (text, shown) in [
            ("+", "+"),
            ("~>", "~"),
            ("e\u{301}x", "e\u{301}"),
            // Spelled out, and cut there.
            ("\u{1b}[", "^"),
            ("\u{9b}", "<"),
            // A blank, of whatever kind.
            ("", " "),
            (" ", " "),
            ("\t", " "),
            ("\n", " "),
            ("\r\n", " "),
            ("\u{200b}", " "),
            ("\u{301}", " "),
            // Wider than the cell there is for it.
            ("漢", " "),
            ("\u{1f44d}\u{1f3fb}", " "),
        ] {
            assert_eq!(
                sign_cell(&[LineHint::Sign(sign(text))]),
                Some(sign(shown)),
                "{text:?}"
            );
        }
        assert_eq!(sign_cell(&[]), None);
    }
}
