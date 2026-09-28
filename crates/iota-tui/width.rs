//! Display-column math (G4-2, docs/text-units.org TU-7).
//!
//! `CursorMarker.column` on the wire is a char-scalar count — the documented
//! render-coordinate approximation of a grapheme column (see `docs/tui.org`
//! G4-2). How many terminal cells that many chars actually occupies is
//! terminal knowledge, not editor knowledge, and the answer here is exactly
//! the painter's: the text goes through ratatui's `Paragraph`, whose line
//! truncator keeps one symbol per extended grapheme cluster, sized by the
//! cluster's string width — combining marks add nothing, CJK and emoji
//! sequences take two, a `\t` (nothing expands tabs yet, a noted G-4 gap) or
//! other control keeps the single cell `unicode-width` gives it — and drops
//! only zero-width clusters. Summing per-scalar widths instead put the caret
//! up to six cells right of a ZWJ emoji family. The conversion — and its
//! inverse, for mapping a mouse click's screen column back to a char column —
//! lives here, client-side, rather than on the wire. `render_text` keeps
//! style-span edges on cluster boundaries so the painter never splits a
//! cluster these sums count whole.

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// The cells one cluster paints: its string width, as the painter sizes it.
fn cluster_width(cluster: &str) -> usize {
    cluster.width()
}

/// The display width, in terminal cells, of the first `char_col` chars of
/// `text`. A column inside a cluster counts the whole cluster — the caret
/// sits after the glyph it would split. Saturates into `u16` (a terminal row
/// is never wider than that).
pub(crate) fn display_column(text: &str, char_col: u64) -> u16 {
    let take = usize::try_from(char_col).unwrap_or(usize::MAX);
    let mut seen = 0usize;
    let mut width = 0usize;
    for cluster in text.graphemes(true) {
        if seen >= take {
            break;
        }
        width = width.saturating_add(cluster_width(cluster));
        seen += cluster.chars().count();
    }
    u16::try_from(width).unwrap_or(u16::MAX)
}

/// The inverse of [`display_column`]: the char column of the cluster whose
/// cell span contains `display_x`, for mapping a mouse click's screen column
/// back to a char column. Any cell of a cluster targets the cluster's first
/// char, so a click never lands inside one. A cluster with no cells (a lone
/// combining mark, a control) is never the target — the click lands on the
/// next cluster that paints. Past the line's total display width, returns the
/// line's total char count (the end-of-line position).
pub(crate) fn char_column_at(text: &str, display_x: u16) -> u64 {
    let display_x = usize::from(display_x);
    let mut cell = 0usize;
    let mut col = 0u64;
    for cluster in text.graphemes(true) {
        let width = cluster_width(cluster);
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
        assert_eq!(display_column("hello", 3), 3);
        assert_eq!(char_column_at("hello", 3), 3);
    }

    #[test]
    fn cjk_chars_are_double_wide() {
        let text = "日本語";
        // First two chars = 4 cells.
        assert_eq!(display_column(text, 2), 4);
        // Cell 3 is the second half of "本" (cells 2..4) → char index 1.
        assert_eq!(char_column_at(text, 3), 1);
    }

    #[test]
    fn combining_mark_adds_no_width() {
        // "e" + COMBINING ACUTE ACCENT + "llo"
        let text = "e\u{0301}llo";
        // Chars [e, ◌́] occupy 1 cell.
        assert_eq!(display_column(text, 2), 1);
        // Cell 1 is "l" — the char after the cluster.
        assert_eq!(char_column_at(text, 1), 2);
        // Cell 0 is the cluster's first char, never the mark.
        assert_eq!(char_column_at(text, 0), 0);
    }

    #[test]
    fn a_column_inside_a_cluster_counts_the_whole_cluster() {
        // The caret after "e" but before its mark paints after the glyph.
        assert_eq!(display_column("e\u{0301}x", 1), 1);
        let family = "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}";
        assert_eq!(display_column(family, 1), 2);
        assert_eq!(display_column(family, 5), 2);
    }

    #[test]
    fn zwj_family_is_one_two_cell_symbol() {
        let text = "a\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}b";
        // "a" (1) + the family (2) = 3 cells before "b".
        assert_eq!(display_column(text, 6), 3);
        assert_eq!(display_column(text, 7), 4);
        // Either cell of the family targets its first char.
        assert_eq!(char_column_at(text, 1), 1);
        assert_eq!(char_column_at(text, 2), 1);
        assert_eq!(char_column_at(text, 3), 6);
    }

    #[test]
    fn tab_is_treated_as_width_one() {
        // `Paragraph` keeps the raw tab as a one-cell symbol.
        assert_eq!(display_column("\ta", 1), 1);
        assert_eq!(display_column("\ta", 2), 2);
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
            assert_eq!(display_column(&row.text, total), row.cells, "{}", row.label);
            // Width accrues cluster by cluster: at a boundary it is the sum of
            // the clusters before it, and every column inside a cluster reads
            // as the boundary after it.
            let clusters: Vec<&str> = row.text.graphemes(true).collect();
            let mut cells = 0u16;
            for (i, start) in row.boundaries.iter().enumerate() {
                assert_eq!(
                    display_column(&row.text, *start),
                    cells,
                    "{}: at {start}",
                    row.label
                );
                if let Some(cluster) = clusters.get(i) {
                    let after = cells + cluster.width() as u16;
                    for inside in start + 1..row.boundaries[i + 1] {
                        assert_eq!(
                            display_column(&row.text, inside),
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
                let col = char_column_at(&row.text, x);
                assert!(
                    row.boundaries.contains(&col),
                    "{}: cell {x} → column {col}",
                    row.label
                );
                assert!(
                    display_column(&row.text, col) <= x,
                    "{}: cell {x}",
                    row.label
                );
            }
            assert_eq!(
                char_column_at(&row.text, row.cells),
                total,
                "{}: past the end",
                row.label
            );
        }
    }
}
