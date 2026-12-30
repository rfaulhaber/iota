//! Display-column math (G4-2, docs/text-units.org TU-7).
//!
//! `CursorMarker.column` on the wire is a char-scalar count — the documented
//! render-coordinate approximation of a grapheme column (see `docs/tui.org`
//! G4-2). How many terminal cells that many chars actually occupies is
//! terminal knowledge, not editor knowledge, and the answer here is exactly
//! the painter's: the text goes through ratatui's `Paragraph`, whose line
//! truncator keeps one symbol per extended grapheme cluster, sized by the
//! cluster's string width — combining marks add nothing, CJK and emoji
//! sequences take two — and drops only zero-width clusters. Summing
//! per-scalar widths instead put the caret up to six cells right of a ZWJ
//! emoji family. `Paragraph` would hand a control character to the terminal
//! as it is, so what reaches it is not always the text ([`painted`]): a
//! control is spelled out (`^[`, `<9b>`) and takes the cells of its spelling,
//! and `\t` is expanded to the next stop of the client's tab width
//! (docs/documentation_and_polish.org DP-15), so a tab's cells depend on the
//! column it starts at, and every function here takes the tab width to agree
//! with that expansion. The conversion — and its inverse, for mapping a mouse
//! click's screen column back to a char column — lives here, client-side,
//! rather than on the wire. `render_text` keeps style-span edges on cluster
//! boundaries so the painter never splits a cluster these sums count whole.

use std::borrow::Cow;

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// The cells one cluster paints when it starts at display column `col`: a
/// tab reaches the next multiple of `tab_width`, anything else the string
/// width of what [`painted`] writes for it. A `tab_width` of 0 is treated as
/// 1 (every column is a stop) so the math never divides by zero; the flag
/// clamps to 1..16 long before this.
pub(crate) fn cluster_width(cluster: &str, col: usize, tab_width: u16) -> usize {
    if cluster == "\t" {
        let stop = usize::from(tab_width.max(1));
        stop - col % stop
    } else {
        iota_client::printable(cluster).width()
    }
}

/// What the painter writes for a cluster [`cluster_width`] sized at `width`
/// cells: a tab as that many blanks, a line ending as one (`Paragraph` drops a
/// bare `\n` and writes a CR LF pair through to the terminal), a control
/// character spelled out.
pub(crate) fn painted(cluster: &str, width: usize) -> Cow<'_, str> {
    match cluster {
        "\t" => Cow::Owned(" ".repeat(width)),
        "\n" | "\r\n" => Cow::Borrowed(" "),
        _ => iota_client::printable(cluster),
    }
}

/// A whole line as it may be written to the terminal: every cluster
/// [`painted`], tab stops counted from the line's start.
pub(crate) fn painted_line(line: &str, tab_width: u16) -> String {
    let mut out = String::with_capacity(line.len());
    let mut col = 0usize;
    for cluster in line.graphemes(true) {
        let width = cluster_width(cluster, col, tab_width);
        out.push_str(&painted(cluster, width));
        col += width;
    }
    out
}

/// The display width, in terminal cells, of the first `char_col` chars of
/// `text`, with tabs expanded to stops of `tab_width`. A column inside a
/// cluster counts the whole cluster — the caret sits after the glyph it
/// would split. Saturates into `u16` (a terminal row is never wider than
/// that).
pub(crate) fn display_column(text: &str, char_col: u64, tab_width: u16) -> u16 {
    let take = usize::try_from(char_col).unwrap_or(usize::MAX);
    let mut seen = 0usize;
    let mut width = 0usize;
    for cluster in text.graphemes(true) {
        if seen >= take {
            break;
        }
        width = width.saturating_add(cluster_width(cluster, width, tab_width));
        seen += cluster.chars().count();
    }
    u16::try_from(width).unwrap_or(u16::MAX)
}

/// The inverse of [`display_column`]: the char column of the cluster whose
/// cell span contains `display_x`, for mapping a mouse click's screen column
/// back to a char column. Any cell of a cluster targets the cluster's first
/// char, so a click never lands inside one — every cell of an expanded tab
/// or a spelled-out control targets it. A cluster with no cells (a lone
/// combining mark) is never the target — the click lands on the next cluster
/// that paints. Past the line's total display width, returns the line's total
/// char count (the end-of-line position).
pub(crate) fn char_column_at(text: &str, display_x: u16, tab_width: u16) -> u64 {
    let display_x = usize::from(display_x);
    let mut cell = 0usize;
    let mut col = 0u64;
    for cluster in text.graphemes(true) {
        let width = cluster_width(cluster, cell, tab_width);
        if display_x < cell + width {
            return col;
        }
        cell += width;
        col += cluster.chars().count() as u64;
    }
    text.chars().count() as u64
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn ascii_is_identity() {
        assert_eq!(display_column("hello", 3, 8), 3);
        assert_eq!(char_column_at("hello", 3, 8), 3);
    }

    #[test]
    fn cjk_chars_are_double_wide() {
        let text = "日本語";
        // First two chars = 4 cells.
        assert_eq!(display_column(text, 2, 8), 4);
        // Cell 3 is the second half of "本" (cells 2..4) → char index 1.
        assert_eq!(char_column_at(text, 3, 8), 1);
    }

    #[test]
    fn combining_mark_adds_no_width() {
        // "e" + COMBINING ACUTE ACCENT + "llo"
        let text = "e\u{0301}llo";
        // Chars [e, ◌́] occupy 1 cell.
        assert_eq!(display_column(text, 2, 8), 1);
        // Cell 1 is "l" — the char after the cluster.
        assert_eq!(char_column_at(text, 1, 8), 2);
        // Cell 0 is the cluster's first char, never the mark.
        assert_eq!(char_column_at(text, 0, 8), 0);
    }

    #[test]
    fn a_column_inside_a_cluster_counts_the_whole_cluster() {
        // The caret after "e" but before its mark paints after the glyph.
        assert_eq!(display_column("e\u{0301}x", 1, 8), 1);
        let family = "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}";
        assert_eq!(display_column(family, 1, 8), 2);
        assert_eq!(display_column(family, 5, 8), 2);
    }

    #[test]
    fn zwj_family_is_one_two_cell_symbol() {
        let text = "a\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}b";
        // "a" (1) + the family (2) = 3 cells before "b".
        assert_eq!(display_column(text, 6, 8), 3);
        assert_eq!(display_column(text, 7, 8), 4);
        // Either cell of the family targets its first char.
        assert_eq!(char_column_at(text, 1, 8), 1);
        assert_eq!(char_column_at(text, 2, 8), 1);
        assert_eq!(char_column_at(text, 3, 8), 6);
    }

    #[test]
    fn a_tab_reaches_the_next_stop() {
        // A leading tab spans a whole stop; one after "ab" only the rest of
        // it. Columns are counted from the line start, not from the stop.
        assert_eq!(display_column("\ta", 1, 8), 8);
        assert_eq!(display_column("\ta", 2, 8), 9);
        assert_eq!(display_column("ab\tc", 3, 8), 8);
        assert_eq!(display_column("ab\tc", 4, 8), 9);
        assert_eq!(display_column("\ta", 1, 4), 4);
        assert_eq!(display_column("ab\tc", 3, 4), 4);
        assert_eq!(display_column("abcd\tc", 5, 4), 8);
        // Two tabs in a row land on consecutive stops.
        assert_eq!(display_column("\t\tx", 2, 4), 8);
        assert_eq!(display_column("\t\tx", 3, 4), 9);
    }

    #[test]
    fn every_cell_of_a_tab_targets_the_tab() {
        // Cells 0..8 are the leading tab; cell 8 is "a".
        for x in 0..8 {
            assert_eq!(char_column_at("\ta", x, 8), 0, "cell {x}");
        }
        assert_eq!(char_column_at("\ta", 8, 8), 1);
        // "ab" then a tab filling cells 2..4 at width 4, then "c" at 4.
        assert_eq!(char_column_at("ab\tc", 2, 4), 2);
        assert_eq!(char_column_at("ab\tc", 3, 4), 2);
        assert_eq!(char_column_at("ab\tc", 4, 4), 3);
        assert_eq!(char_column_at("ab\tc", 9, 4), 4);
    }

    #[test]
    fn a_wide_cluster_after_a_tab_starts_at_the_stop() {
        // The tab's width depends on where it starts, and the cluster after
        // it on where the tab ends: "日" occupies cells 8..10.
        assert_eq!(display_column("\t日x", 2, 8), 10);
        assert_eq!(char_column_at("\t日x", 9, 8), 1);
        assert_eq!(char_column_at("\t日x", 10, 8), 2);
    }

    #[test]
    fn a_control_takes_the_cells_of_its_spelling() {
        // "a", ESC as `^[`, DEL as `^?`, CSI as `<9b>`, "b".
        let text = "a\x1b\x7f\u{9b}b";
        assert_eq!(display_column(text, 1, 8), 1);
        assert_eq!(display_column(text, 2, 8), 3);
        assert_eq!(display_column(text, 3, 8), 5);
        assert_eq!(display_column(text, 4, 8), 9);
        assert_eq!(display_column(text, 5, 8), 10);
        for (cells, column) in [(1..3, 1), (3..5, 2), (5..9, 3), (9..10, 4)] {
            for x in cells {
                assert_eq!(char_column_at(text, x, 8), column, "cell {x}");
            }
        }
        // The next tab stop counts from the spelling's end.
        assert_eq!(display_column("\x1b\tx", 2, 8), 8);
    }

    #[test]
    fn a_painted_line_is_as_wide_as_the_column_math_says() {
        let text = "a\tb\x1b[2J\x07\u{85}c\r\nd\ne\r日";
        let painted = painted_line(text, 8);
        assert!(!painted.chars().any(char::is_control), "{painted:?}");
        assert_eq!(painted, "a       b^[[2J^G<85>c d e^M日");
        assert_eq!(
            display_column(&painted, u64::MAX, 8),
            display_column(text, u64::MAX, 8)
        );
    }

    #[test]
    fn empty_string() {
        assert_eq!(display_column("", 0, 8), 0);
        assert_eq!(display_column("", 5, 8), 0);
        assert_eq!(char_column_at("", 0, 8), 0);
        assert_eq!(char_column_at("", 5, 8), 0);
    }

    #[test]
    fn past_end_clamps_to_char_count() {
        assert_eq!(char_column_at("abc", 100, 8), 3);
        assert_eq!(display_column("abc", 100, 8), 3);
    }

    /// One row of the shared fixture (docs/text-units.org TU-8).
    struct Row {
        label: String,
        text: String,
        /// Scalar indices where clusters start, then the scalar count.
        boundaries: Vec<u64>,
        cells: u16,
    }

    fn rows() -> Vec<Row> {
        include_str!("../../tests/fixtures/graphemes.tsv")
            .lines()
            .map(|line| line.trim_end_matches('\r'))
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .map(|line| {
                let mut fields = line.split('\t');
                let label = fields.next().unwrap().to_owned();
                let text = fields
                    .next()
                    .unwrap()
                    .split_whitespace()
                    .map(|hex| char::from_u32(u32::from_str_radix(hex, 16).unwrap()).unwrap())
                    .collect();
                let boundaries = fields
                    .next()
                    .unwrap()
                    .split_whitespace()
                    .map(|n| n.parse().unwrap())
                    .collect();
                let cells = fields.next().unwrap().parse().unwrap();
                Row {
                    label,
                    text,
                    boundaries,
                    cells,
                }
            })
            .collect()
    }

    #[test]
    fn fixture_rows_paint_their_cells_and_clicks_land_on_cluster_starts() {
        let rows = rows();
        assert!(rows.len() > 15, "fixture loaded");
        for row in &rows {
            let total = *row.boundaries.last().unwrap();
            assert_eq!(
                display_column(&row.text, total, 8),
                row.cells,
                "{}",
                row.label
            );
            // Width accrues cluster by cluster: at a boundary it is the sum of
            // the clusters before it, and every column inside a cluster reads
            // as the boundary after it.
            let clusters: Vec<&str> = row.text.graphemes(true).collect();
            let mut cells = 0u16;
            for (i, start) in row.boundaries.iter().enumerate() {
                assert_eq!(
                    display_column(&row.text, *start, 8),
                    cells,
                    "{}: at {start}",
                    row.label
                );
                if let Some(cluster) = clusters.get(i) {
                    let after = cells + cluster_width(cluster, usize::from(cells), 8) as u16;
                    for inside in start + 1..row.boundaries[i + 1] {
                        assert_eq!(
                            display_column(&row.text, inside, 8),
                            after,
                            "{}: inside {inside}",
                            row.label
                        );
                    }
                    cells = after;
                }
            }
            // Every painted cell maps back to the start of the cluster that
            // paints it; past the end, to the end.
            for x in 0..row.cells {
                let col = char_column_at(&row.text, x, 8);
                assert!(
                    row.boundaries.contains(&col),
                    "{}: cell {x} → column {col}",
                    row.label
                );
                assert!(
                    display_column(&row.text, col, 8) <= x,
                    "{}: cell {x}",
                    row.label
                );
            }
            assert_eq!(
                char_column_at(&row.text, row.cells, 8),
                total,
                "{}: past the end",
                row.label
            );
        }
    }
}
