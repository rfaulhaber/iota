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

use iota_client::wrap::{Cell, break_rows};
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

/// The clusters of a line as `iota_client::wrap` breaks them into rows: each
/// with the cells it paints, a tab with those that are left to its stop. A row
/// may break after a blank or a tab.
pub(crate) fn cells(text: &str, tab_width: u16) -> Vec<Cell> {
    let mut col = 0usize;
    text.graphemes(true)
        .map(|cluster| {
            let width = cluster_width(cluster, col, tab_width);
            col += width;
            Cell {
                width: u16::try_from(width).unwrap_or(u16::MAX),
                space: matches!(cluster, " " | "\t"),
            }
        })
        .collect()
}

/// Where a row starts in its line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct RowStart {
    pub byte: usize,
    pub char_col: u64,
    /// Counted from the start of the line, as its tab stops are.
    pub display_col: usize,
}

/// Where each row of `text` starts in a window `width` cells wide. Never empty.
pub(crate) fn row_starts(text: &str, width: u16, tab_width: u16) -> Vec<RowStart> {
    let cells = cells(text, tab_width);
    let breaks = break_rows(&cells, width);
    let mut starts = Vec::with_capacity(breaks.len());
    let mut breaks = breaks.into_iter().peekable();
    let mut at = RowStart::default();
    for (index, (cluster, cell)) in text.graphemes(true).zip(&cells).enumerate() {
        if breaks.next_if_eq(&index).is_some() {
            starts.push(at);
        }
        if breaks.peek().is_none() {
            break;
        }
        at.byte += cluster.len();
        at.char_col += cluster.chars().count() as u64;
        at.display_col += usize::from(cell.width);
    }
    if starts.is_empty() {
        starts.push(at);
    }
    starts
}

/// The index in `starts` of the row that shows the char column `char_col`.
pub(crate) fn row_of(starts: &[RowStart], char_col: u64) -> usize {
    starts
        .partition_point(|start| start.char_col <= char_col)
        .saturating_sub(1)
}

/// The text of one row of a line, and where that starts.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Row<'a> {
    pub text: &'a str,
    pub start: RowStart,
    /// Whether the line goes on in a row below.
    goes_on: bool,
}

impl<'a> Row<'a> {
    /// A line that is all in one row.
    pub fn whole(line: &'a str) -> Self {
        Row {
            text: line,
            start: RowStart::default(),
            goes_on: false,
        }
    }

    /// The row at `index` of `line`, whose rows begin at `starts`.
    pub fn nth(line: &'a str, starts: &[RowStart], index: usize) -> Self {
        let start = starts.get(index).copied().unwrap_or_default();
        let end = starts.get(index + 1).map(|next| next.byte);
        Row {
            text: line
                .get(start.byte..end.unwrap_or(line.len()))
                .unwrap_or(""),
            start,
            goes_on: end.is_some(),
        }
    }

    /// The cells of the row before the char column `char_col` of its line,
    /// with tabs expanded to stops of `tab_width`. A column inside a cluster
    /// counts the whole cluster — the caret sits after the glyph it would
    /// split. Saturates into `u16` (a terminal row is never wider than that).
    pub fn cell_of(&self, char_col: u64, tab_width: u16) -> u16 {
        let mut seen = self.start.char_col;
        let mut col = self.start.display_col;
        for cluster in self.text.graphemes(true) {
            if seen >= char_col {
                break;
            }
            col = col.saturating_add(cluster_width(cluster, col, tab_width));
            seen += cluster.chars().count() as u64;
        }
        u16::try_from(col - self.start.display_col).unwrap_or(u16::MAX)
    }

    /// The inverse of [`cell_of`](Row::cell_of): the char column of the cluster
    /// whose cell span contains cell `x` of the row, for mapping a mouse click's
    /// screen column back to a char column. Any cell of a cluster targets the
    /// cluster's first char, so a click never lands inside one — every cell of
    /// an expanded tab or a spelled-out control targets it. A cluster with no
    /// cells (a lone combining mark) is never the target — the click lands on
    /// the next cluster that paints. Past the row's end, returns the line's
    /// total char count (the end-of-line position), or where the line goes on
    /// below, the last column that is still on this row.
    pub fn char_col_at(&self, x: u16, tab_width: u16) -> u64 {
        let x = self.start.display_col + usize::from(x);
        let mut col = self.start.display_col;
        let mut char_col = self.start.char_col;
        let mut last = char_col;
        for cluster in self.text.graphemes(true) {
            let width = cluster_width(cluster, col, tab_width);
            if x < col + width {
                return char_col;
            }
            if width > 0 {
                last = char_col;
            }
            col += width;
            char_col += cluster.chars().count() as u64;
        }
        if self.goes_on { last } else { char_col }
    }
}

/// The display width, in terminal cells, of the first `char_col` chars of
/// `text`, by the rules of [`Row::cell_of`].
pub(crate) fn display_column(text: &str, char_col: u64, tab_width: u16) -> u16 {
    Row::whole(text).cell_of(char_col, tab_width)
}

/// The inverse of [`display_column`], by the rules of [`Row::char_col_at`].
pub(crate) fn char_column_at(text: &str, display_x: u16, tab_width: u16) -> u64 {
    Row::whole(text).char_col_at(display_x, tab_width)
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

    /// The texts of the rows of `line` in a window `width` cells wide.
    fn wrapped(line: &str, width: u16) -> Vec<&str> {
        let starts = row_starts(line, width, 8);
        (0..starts.len())
            .map(|row| Row::nth(line, &starts, row).text)
            .collect()
    }

    #[test]
    fn cells_are_what_a_wrapped_line_is_broken_by() {
        let cell = |width, space| Cell { width, space };
        assert_eq!(
            cells("a 日e\u{301}\t\x1b\u{a0}", 8),
            [
                cell(1, false),
                cell(1, true),
                cell(2, false),
                cell(1, false),
                cell(3, true),
                cell(2, false),
                cell(1, false),
            ]
        );
        assert_eq!(cells("", 8), []);
    }

    #[test]
    fn a_wrapped_line_breaks_between_words_and_clusters() {
        assert_eq!(
            wrapped("hello brave new world", 10),
            ["hello ", "brave new ", "world"]
        );
        // A wide character that does not fit the last cell moves down whole.
        assert_eq!(wrapped("a日本語", 4), ["a日", "本語"]);
        let family = "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}";
        let line = format!("abc{family}e\u{301}");
        assert_eq!(wrapped(&line, 4), ["abc", &format!("{family}e\u{301}")]);
        // The spelling of a control stays together too.
        assert_eq!(wrapped("abc\x1bd", 4), ["abc", "\x1bd"]);
        assert_eq!(wrapped("日本", 1), ["日", "本"]);
        assert_eq!(wrapped("", 4), [""]);
        assert_eq!(wrapped("ab", 0), ["a", "b"]);
    }

    #[test]
    fn a_wrapped_row_starts_where_the_one_above_ends() {
        let line = "e\u{301}日 \tab";
        let starts = row_starts(line, 4, 8);
        let at = |byte, char_col, display_col| RowStart {
            byte,
            char_col,
            display_col,
        };
        // The blank fits the first row and the tab hangs from it.
        assert_eq!(starts, [at(0, 0, 0), at(8, 5, 8)]);
        for (char_col, row) in [(0, 0), (4, 0), (5, 1), (6, 1), (99, 1)] {
            assert_eq!(row_of(&starts, char_col), row, "column {char_col}");
        }
    }

    #[test]
    fn a_column_of_a_wrapped_row_and_its_cell_map_back_and_forth() {
        let line = "hello brave new\tworld";
        let starts = row_starts(line, 12, 8);
        let row = |index| Row::nth(line, &starts, index);
        // "hello brave " and "new\tworld": the tab ends at column 16, the
        // second row's cell 4.
        assert_eq!((row(0).text, row(1).text), ("hello brave ", "new\tworld"));
        for (char_col, cell) in [(12, 0), (14, 2), (15, 3), (16, 4), (21, 9), (99, 9)] {
            assert_eq!(row(1).cell_of(char_col, 8), cell, "column {char_col}");
        }
        for (cell, char_col) in [(0, 12), (2, 14), (3, 15), (4, 16), (8, 20), (9, 21)] {
            assert_eq!(row(1).char_col_at(cell, 8), char_col, "cell {cell}");
        }
        // Right of a row that goes on is the last column that is still on it.
        let starts = row_starts("ab日 cdefgh", 6, 8);
        let row = Row::nth("ab日 cdefgh", &starts, 0);
        assert_eq!(row.text, "ab日 ");
        assert_eq!((row.char_col_at(4, 8), row.char_col_at(5, 8)), (3, 3));
        // A mark without a cell is no place for it.
        let starts = row_starts("ab\u{200b}日", 3, 8);
        assert_eq!(starts.len(), 2);
        let row = Row::nth("ab\u{200b}日", &starts, 0);
        assert_eq!(row.char_col_at(2, 8), 1);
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
    struct FixtureRow {
        label: String,
        text: String,
        /// Scalar indices where clusters start, then the scalar count.
        boundaries: Vec<u64>,
        cells: u16,
    }

    fn rows() -> Vec<FixtureRow> {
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
                FixtureRow {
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
