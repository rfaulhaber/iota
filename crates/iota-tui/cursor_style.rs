//! Maps the client's cached [`CursorStyle`] (P4-25) to crossterm's terminal
//! cursor-shape command. The server's Lua layer decides the shape *and* the
//! mode policy (e.g. vim: insert → bar, normal → block). This module only
//! translates the wire values into terminal escapes.

use crossterm::cursor::SetCursorStyle;
use iota_protocol::{CursorShape, CursorStyle};

/// The crossterm cursor style for a protocol [`CursorStyle`], preserving the
/// blink flag the server sent (whether to blink is paradigm policy and is not
/// decided here).
pub fn to_crossterm(style: CursorStyle) -> SetCursorStyle {
    match (style.shape, style.blink) {
        (CursorShape::Block, true) => SetCursorStyle::BlinkingBlock,
        (CursorShape::Block, false) => SetCursorStyle::SteadyBlock,
        (CursorShape::Underline, true) => SetCursorStyle::BlinkingUnderScore,
        (CursorShape::Underline, false) => SetCursorStyle::SteadyUnderScore,
        (CursorShape::Bar, true) => SetCursorStyle::BlinkingBar,
        (CursorShape::Bar, false) => SetCursorStyle::SteadyBar,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // `SetCursorStyle` has no `Debug`/`PartialEq` (it's a terminal command,
    // not a data type), but it does implement `Display` by writing its ANSI
    // escape. Comparing that string is the only way to assert the mapping.
    #[test]
    fn maps_every_shape_and_blink_combination_to_the_matching_escape() {
        let cases = [
            (CursorShape::Block, true, "\x1b[1 q"),
            (CursorShape::Block, false, "\x1b[2 q"),
            (CursorShape::Underline, true, "\x1b[3 q"),
            (CursorShape::Underline, false, "\x1b[4 q"),
            (CursorShape::Bar, true, "\x1b[5 q"),
            (CursorShape::Bar, false, "\x1b[6 q"),
        ];
        for (shape, blink, expected) in cases {
            let style = CursorStyle { shape, blink };
            assert_eq!(to_crossterm(style).to_string(), expected);
        }
    }
}
