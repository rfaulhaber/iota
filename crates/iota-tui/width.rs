//! Display-column math (G4-2).
//!
//! `CursorMarker.column` on the wire is a char-scalar count — the documented
//! render-coordinate approximation of a grapheme column (see `docs/tui.org`
//! G4-2). How many terminal cells that many chars actually occupies is
//! terminal knowledge, not editor knowledge: combining marks paint into the
//! previous cell (0 width), CJK and most emoji are double-wide, and control
//! characters (notably `\t` — nothing expands tabs yet, a noted G-4 gap) are
//! counted as the single glyph cell ratatui paints for the raw char. So the
//! conversion — and its inverse, for
//! mapping a mouse click's screen column back to a char column — lives here,
//! client-side, over `unicode-width`, rather than on the wire.

use unicode_width::UnicodeWidthChar;

/// The display width, in terminal cells, of the first `char_col` chars of
/// `text`. Saturates into `u16` (a terminal row is never wider than that).
pub(crate) fn display_column(text: &str, char_col: u64) -> u16 {
    let take = usize::try_from(char_col).unwrap_or(usize::MAX);
    let width: usize = text
        .chars()
        .take(take)
        .map(|c| UnicodeWidthChar::width(c).unwrap_or(1))
        .sum();
    u16::try_from(width).unwrap_or(u16::MAX)
}

/// The inverse of [`display_column`]: the char index whose cell span contains
/// `display_x`, for mapping a mouse click's screen column back to a char
/// column. A wide char's span covers more than one cell, so clicking either
/// cell of e.g. a CJK character targets that character. Zero-width chars
/// (combining marks) have an empty span and are never the target of a click —
/// the click lands on the next char with a nonzero span instead. Past the
/// line's total display width, returns the line's total char count (the
/// end-of-line position).
pub(crate) fn char_column_at(text: &str, display_x: u16) -> u64 {
    let display_x = usize::from(display_x);
    let mut cell = 0usize;
    for (index, c) in text.chars().enumerate() {
        let width = UnicodeWidthChar::width(c).unwrap_or(1);
        if display_x < cell + width {
            return index as u64;
        }
        cell += width;
    }
    text.chars().count() as u64
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn ascii_is_identity() {
        assert_eq!(display_column("hello", 3), 3);
        assert_eq!(char_column_at("hello", 3), 3);
    }

    #[test]
    fn cjk_chars_are_double_wide() {
        let text = "日本語";
        // First two chars ("日本") occupy 4 cells.
        assert_eq!(display_column(text, 2), 4);
        // Column 3 falls inside "本"'s span [2, 4) — the second char.
        assert_eq!(char_column_at(text, 3), 1);
    }

    #[test]
    fn combining_mark_adds_no_width() {
        // 'e' + COMBINING ACUTE ACCENT + "llo": the mark paints into 'e''s
        // cell, contributing 0 to the display width.
        let text = "e\u{0301}llo";
        assert_eq!(display_column(text, 2), 1);
        // Column 1 has no span of its own (the mark's span is empty at
        // display column 1) — it belongs to the next char with real width,
        // the first 'l' (char index 2).
        assert_eq!(char_column_at(text, 1), 2);
    }

    #[test]
    fn tab_is_treated_as_width_one() {
        // Nothing expands tabs yet (a noted G-4 gap); until something does,
        // width 1 tracks how ratatui paints the raw char.
        assert_eq!(display_column("\ta", 1), 1);
        assert_eq!(char_column_at("\ta", 1), 1);
    }

    #[test]
    fn empty_string() {
        assert_eq!(display_column("", 0), 0);
        assert_eq!(display_column("", 5), 0);
        assert_eq!(char_column_at("", 0), 0);
        assert_eq!(char_column_at("", 5), 0);
    }

    #[test]
    fn past_end_clamps_to_char_count() {
        assert_eq!(char_column_at("abc", 100), 3);
        assert_eq!(display_column("abc", 100), 3);
    }
}
