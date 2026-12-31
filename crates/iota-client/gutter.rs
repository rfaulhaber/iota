//! What a line's hints ask for beside and beneath its text (docs/display.org
//! DV-5, DV-6), decided once for every client that draws them.

use iota_protocol::{LineHint, StyleId};

/// The style whose background covers the line's whole width. If the line has
/// two, the last wins.
pub fn fill_of(hints: &[LineHint]) -> Option<StyleId> {
    hints.iter().rev().find_map(|hint| match hint {
        LineHint::Fill(style) => Some(*style),
        LineHint::Sign(_) => None,
    })
}
