//! Text units (docs/text-units.org): the Unicode scalar and the extended
//! grapheme cluster, and boundary stepping in either over a [`TextStore`].
//!
//! The cluster is the editing unit, the thing one horizontal step or one
//! single-character delete counts in (TU-1, TU-2). The scalar is kept
//! alongside for the few callers that must count code points (TU-6). The
//! wire's column unit is a separate axis and is not touched here (review pin
//! I4).
//!
//! Stepping runs `unicode_segmentation::GraphemeCursor` over one chunk of the
//! caret's *line*. Every line break the store recognizes (LF; CRLF, kept
//! whole; a lone CR) is a break on both sides for UAX #29 (GB4/GB5), so no
//! cluster crosses a line and a line is a self-contained string for the rules.
//! The controls that end no line — VT, FF, NEL, LS, PS — are clusters of
//! their own inside one. The chunk starts as a bounded window around the
//! offset and doubles toward the line's ends whenever the cursor asks for
//! more, restarting fresh each time. This is because the crate's handling of
//! a *second* chunk has holes (a `Prepend` before a control at the chunk
//! boundary decides "no break" without looking across it, and a
//! regional-indicator count is taken twice after pre-context), and a single
//! chunk that reaches the line start never enters that code. A step therefore
//! reads a window of its line; only a run of regional indicators, whose
//! parity rule looks back to the run's start, pulls in the whole run.

use unicode_segmentation::{GraphemeCursor, GraphemeIncomplete, UnicodeSegmentation};

use crate::textstore::TextStore;

/// The unit a horizontal step or a single-character delete counts in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TextUnit {
    /// One Unicode scalar value (a `char`).
    Char,
    /// One extended grapheme cluster (UAX #29), the default.
    #[default]
    Grapheme,
}

/// Which way a scan runs from its starting offset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Forward,
    Backward,
}

/// Half the first window handed to the cursor, in bytes; doubled on demand.
const WINDOW: usize = 128;

/// The clusters of `text`, in order: the string-side twin of the buffer
/// stepping below, for prompt lines and recorded insert text (TU-5).
pub fn graphemes(text: &str) -> impl Iterator<Item = &str> {
    UnicodeSegmentation::graphemes(text, true)
}

/// The first boundary in `unit` strictly after `offset`, or `None` at (or
/// past) the end. Defined on an offset inside a scalar: the enclosing scalar's
/// end under `Char`, the enclosing cluster's under `Grapheme`.
pub fn next_boundary(store: &dyn TextStore, offset: usize, unit: TextUnit) -> Option<usize> {
    if offset >= store.len_bytes() {
        return None;
    }
    match unit {
        TextUnit::Char => Some(ceil_char_boundary(store, offset + 1)),
        // The cursor starts on a scalar boundary; from inside a scalar its
        // floor is one, and the next boundary after the floor lies past the
        // scalar, hence past `offset`.
        TextUnit::Grapheme => {
            let start = floor_char_boundary(store, offset);
            LineCursor::containing(store, start).next()
        }
    }
}

/// The last boundary in `unit` strictly before `offset`, or `None` at 0 (and
/// past the end).
pub fn prev_boundary(store: &dyn TextStore, offset: usize, unit: TextUnit) -> Option<usize> {
    if offset == 0 || offset > store.len_bytes() {
        return None;
    }
    match unit {
        TextUnit::Char => Some(floor_char_boundary(store, offset - 1)),
        // From inside a scalar the ceiling is the next scalar boundary; the
        // cluster boundary before it is before `offset` too.
        TextUnit::Grapheme => {
            let start = ceil_char_boundary(store, offset);
            let cursor = LineCursor::containing(store, start);
            if start == cursor.line_start {
                // The boundary before a line start is the start of the
                // previous line's ending, which is a cluster of its own; the
                // cursor over that line, at its end, finds it.
                let line = store.byte_to_line(start).checked_sub(1)?;
                return LineCursor::at_line(store, line, start).prev();
            }
            cursor.prev()
        }
    }
}

/// Whether `offset` is a boundary in `unit`. Both ends are; anything past the
/// end is not.
pub fn is_boundary(store: &dyn TextStore, offset: usize, unit: TextUnit) -> bool {
    if offset > store.len_bytes() || !store.is_char_boundary(offset) {
        return false;
    }
    match unit {
        TextUnit::Char => true,
        TextUnit::Grapheme if between_ascii(store, offset) => true,
        TextUnit::Grapheme => {
            let cursor = LineCursor::containing(store, offset);
            // A line start follows a control (or is the text's start).
            offset == cursor.line_start || cursor.at_boundary()
        }
    }
}

/// Whether two ASCII characters other than a CRLF meet at `offset`, which
/// always breaks: nothing in ASCII extends a cluster. Read off the store's
/// chunk, it spares most offsets of most text a segmentation. False when the
/// two lie in different chunks, for the full rule to decide.
fn between_ascii(store: &dyn TextStore, offset: usize) -> bool {
    let (chunk, start) = store.chunk_at_byte(offset);
    let chunk = chunk.as_bytes();
    let at = offset - start;
    let (Some(&before), Some(&after)) =
        (at.checked_sub(1).and_then(|i| chunk.get(i)), chunk.get(at))
    else {
        return false;
    };
    before.is_ascii() && after.is_ascii() && (before, after) != (b'\r', b'\n')
}

/// The nearest boundary in `unit` at or before `offset` (0 when there is
/// none), after clamping `offset` to the end.
pub fn snap_to_boundary(store: &dyn TextStore, offset: usize, unit: TextUnit) -> usize {
    let offset = offset.min(store.len_bytes());
    if is_boundary(store, offset, unit) {
        offset
    } else {
        prev_boundary(store, offset, unit).unwrap_or(0)
    }
}

/// The first scalar strictly to one side of `from` that `wanted` accepts,
/// nearest first, as its offset. Reads the store a chunk at a time, so a scan
/// over a whole file costs a pass over its text.
pub fn find_char(
    store: &dyn TextStore,
    from: usize,
    direction: Direction,
    mut wanted: impl FnMut(usize, char) -> bool,
) -> Option<usize> {
    let len = store.len_bytes();
    let from = from.min(len);
    match direction {
        Direction::Forward => {
            let mut at = ceil_char_boundary(store, (from + 1).min(len));
            while at < len {
                let (chunk, start) = store.chunk_at_byte(at);
                let rest = chunk.get(at - start..).filter(|rest| !rest.is_empty())?;
                for (i, c) in rest.char_indices() {
                    if wanted(at + i, c) {
                        return Some(at + i);
                    }
                }
                at += rest.len();
            }
            None
        }
        Direction::Backward => {
            // A scalar that starts before `from` counts even where `from`
            // lies inside it.
            let mut end = ceil_char_boundary(store, from);
            while end > 0 {
                let (chunk, start) = store.chunk_at_byte(end - 1);
                let rest = chunk.get(..end - start)?;
                for (i, c) in rest.char_indices().rev() {
                    if wanted(start + i, c) {
                        return Some(start + i);
                    }
                }
                end = start;
            }
            None
        }
    }
}

/// The last scalar boundary at or before `offset` (which must be `<= len`).
fn floor_char_boundary(store: &dyn TextStore, mut offset: usize) -> usize {
    while offset > 0 && !store.is_char_boundary(offset) {
        offset -= 1;
    }
    offset
}

/// The first scalar boundary at or after `offset` (the end at the latest).
fn ceil_char_boundary(store: &dyn TextStore, mut offset: usize) -> usize {
    let len = store.len_bytes();
    while offset < len && !store.is_char_boundary(offset) {
        offset += 1;
    }
    offset
}

/// A `GraphemeCursor` at `offset`, over the line `line_start..line_end`
/// treated as the whole string (see the module doc for why that is exact).
struct LineCursor<'a> {
    store: &'a dyn TextStore,
    line_start: usize,
    line_end: usize,
    /// Absolute; a scalar boundary within `line_start..=line_end`.
    offset: usize,
}

impl<'a> LineCursor<'a> {
    /// The cursor at `offset`, over the line containing it. An offset at a
    /// line start belongs to the line starting there; the text's end belongs
    /// to the last line.
    fn containing(store: &'a dyn TextStore, offset: usize) -> Self {
        Self::at_line(store, store.byte_to_line(offset), offset)
    }

    fn at_line(store: &'a dyn TextStore, line: usize, offset: usize) -> Self {
        let line_start = store.line_to_byte(line);
        let line_end = if line + 1 < store.len_lines() {
            store.line_to_byte(line + 1)
        } else {
            store.len_bytes()
        };
        Self {
            store,
            line_start,
            line_end,
            offset: offset.clamp(line_start, line_end),
        }
    }

    fn next(self) -> Option<usize> {
        self.resolve(|cursor, chunk, chunk_start| cursor.next_boundary(chunk, chunk_start))?
            .map(|rel| rel + self.line_start)
    }

    fn prev(self) -> Option<usize> {
        self.resolve(|cursor, chunk, chunk_start| cursor.prev_boundary(chunk, chunk_start))?
            .map(|rel| rel + self.line_start)
    }

    fn at_boundary(self) -> bool {
        self.resolve(|cursor, chunk, chunk_start| cursor.is_boundary(chunk, chunk_start))
            .unwrap_or(false)
    }

    /// Run `query` on a fresh cursor over a window of the line around the
    /// offset, doubling the window toward the line's ends until the cursor
    /// stops asking for text it was not given. Offsets in and out of the query
    /// are relative to the line start. `None` only for a cursor placed off a
    /// scalar boundary, which the callers never do.
    fn resolve<T>(
        &self,
        mut query: impl FnMut(&mut GraphemeCursor, &str, usize) -> Result<T, GraphemeIncomplete>,
    ) -> Option<T> {
        let len = self.line_end - self.line_start;
        let rel = self.offset - self.line_start;
        let mut radius = WINDOW;
        loop {
            let lo = floor_char_boundary(
                self.store,
                self.offset.saturating_sub(radius).max(self.line_start),
            );
            let hi = ceil_char_boundary(
                self.store,
                self.offset.saturating_add(radius).min(self.line_end),
            );
            let chunk = self.store.slice(lo..hi);
            let mut cursor = GraphemeCursor::new(rel, len, true);
            match query(&mut cursor, &chunk, lo - self.line_start) {
                Ok(answer) => return Some(answer),
                Err(GraphemeIncomplete::InvalidOffset) => return None,
                // The crate asks for more text, before or after the window.
                // With the whole line given it never asks, so this is the
                // guard against a store that disagrees with itself.
                Err(_) if lo == self.line_start && hi == self.line_end => return None,
                Err(_) => radius = radius.saturating_mul(2),
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::textstore::RopeyStore;

    /// One row of the shared fixture (docs/text-units.org TU-8): the text
    /// and the byte offsets where its clusters start plus its length. (The
    /// cells column is the TUI's to check.)
    struct Row {
        label: String,
        text: String,
        boundaries: Vec<usize>,
    }

    fn rows() -> Vec<Row> {
        include_str!("../../tests/fixtures/graphemes.tsv")
            .lines()
            .map(|line| line.trim_end_matches('\r'))
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .map(|line| {
                let mut fields = line.split('\t');
                let label = fields.next().unwrap().to_owned();
                let text: String = fields
                    .next()
                    .unwrap()
                    .split_whitespace()
                    .map(|hex| char::from_u32(u32::from_str_radix(hex, 16).unwrap()).unwrap())
                    .collect();
                // Scalar indices in the file; byte offsets for the store.
                let byte_of_scalar: Vec<usize> = text
                    .char_indices()
                    .map(|(byte, _)| byte)
                    .chain(std::iter::once(text.len()))
                    .collect();
                let boundaries = fields
                    .next()
                    .unwrap()
                    .split_whitespace()
                    .map(|n| byte_of_scalar[n.parse::<usize>().unwrap()])
                    .collect();
                Row {
                    label,
                    text,
                    boundaries,
                }
            })
            .collect()
    }

    /// Boundaries from `from` forward, stopping at `stop` (inclusive).
    fn forward_to(store: &dyn TextStore, from: usize, stop: usize, unit: TextUnit) -> Vec<usize> {
        let mut out = vec![from];
        let mut at = from;
        while at < stop {
            match next_boundary(store, at, unit) {
                Some(next) => {
                    out.push(next);
                    at = next;
                }
                None => break,
            }
        }
        out
    }

    /// Boundaries from `from` backward down to `stop` (inclusive), ascending.
    fn backward_to(store: &dyn TextStore, from: usize, stop: usize, unit: TextUnit) -> Vec<usize> {
        let mut out = vec![from];
        let mut at = from;
        while at > stop {
            match prev_boundary(store, at, unit) {
                Some(prev) => {
                    out.push(prev);
                    at = prev;
                }
                None => break,
            }
        }
        out.reverse();
        out
    }

    fn forward(store: &dyn TextStore, from: usize, unit: TextUnit) -> Vec<usize> {
        forward_to(store, from, usize::MAX, unit)
    }

    fn backward(store: &dyn TextStore, from: usize, unit: TextUnit) -> Vec<usize> {
        backward_to(store, from, 0, unit)
    }

    /// The crate's own answer for `text`, as byte offsets plus the end.
    fn oracle(text: &str) -> Vec<usize> {
        text.grapheme_indices(true)
            .map(|(byte, _)| byte)
            .chain(std::iter::once(text.len()))
            .collect()
    }

    /// Every query the module answers, over `lo..=hi` of `store`, against
    /// `expected` (the boundaries in that range, ascending, ends included).
    fn check_region(store: &dyn TextStore, lo: usize, hi: usize, expected: &[usize], what: &str) {
        assert_eq!(
            forward_to(store, lo, hi, TextUnit::Grapheme),
            expected,
            "{what}: forward"
        );
        assert_eq!(
            backward_to(store, hi, lo, TextUnit::Grapheme),
            expected,
            "{what}: backward"
        );
        let mut floor = lo;
        for offset in lo..=hi {
            if expected.contains(&offset) {
                floor = offset;
            }
            let boundary = is_boundary(store, offset, TextUnit::Grapheme);
            assert_eq!(
                boundary,
                expected.contains(&offset),
                "{what}: is_boundary({offset})"
            );
            assert_eq!(
                snap_to_boundary(store, offset, TextUnit::Grapheme),
                floor,
                "{what}: snap({offset})"
            );
        }
    }

    #[test]
    fn fixture_rows_alone() {
        let rows = rows();
        assert!(rows.len() > 15, "fixture loaded");
        for row in &rows {
            let store = RopeyStore::from_text(&row.text);
            assert_eq!(
                oracle(&row.text),
                row.boundaries,
                "{}: the crate agrees",
                row.label
            );
            check_region(&store, 0, row.text.len(), &row.boundaries, &row.label);
        }
    }

    #[test]
    fn fixture_rows_between_lines_across_leaves() {
        // A newline on each side breaks on both sides (GB4/GB5), so a row's
        // clusters are the same in context as alone — including rows that
        // begin with a mark or a joiner, which a letter would absorb. The
        // padding spans several rope leaves, so `prev_boundary` at a line
        // start and the line lookup run against a multi-leaf store.
        for row in rows() {
            for n in (900..1100).step_by(7) {
                let prefix = format!("{}\n", "a".repeat(n));
                let text = format!("{prefix}{}\n{}", row.text, "b".repeat(n));
                let store = RopeyStore::from_text(&text);
                let lo = prefix.len();
                let hi = lo + row.text.len();
                let expected: Vec<usize> = row.boundaries.iter().map(|b| lo + b).collect();
                check_region(&store, lo, hi, &expected, &format!("{} at {n}", row.label));
                // Stepping back over the line break lands on the newline
                // that ends the previous line, one cluster of its own.
                assert_eq!(prev_boundary(&store, lo, TextUnit::Grapheme), Some(lo - 1));
                assert_eq!(next_boundary(&store, lo - 1, TextUnit::Grapheme), Some(lo));
            }
        }
    }

    #[test]
    fn fixture_rows_inside_one_long_line_across_window_edges() {
        // On one line the row sits at every distance from the window's first
        // edge, so the doubling restart is exercised; a row that begins with
        // an extender attaches to the padding here, so the crate over the
        // whole line is the oracle rather than the row's own column.
        for row in rows() {
            for n in (0..300).step_by(3) {
                let prefix = "a".repeat(n);
                let text = format!("{prefix}{}{}", row.text, "b".repeat(300));
                let store = RopeyStore::from_text(&text);
                let lo = n;
                let hi = n + row.text.len();
                let expected: Vec<usize> = oracle(&text)
                    .into_iter()
                    .filter(|b| (lo..=hi).contains(b))
                    .collect();
                // `lo` itself may not be a boundary (an extender attached to
                // the padding); walk from the boundary at or before it.
                let from = snap_to_boundary(&store, lo, TextUnit::Grapheme);
                let expected: Vec<usize> = std::iter::once(from)
                    .chain(expected.into_iter().filter(|b| *b > from))
                    .collect();
                check_region(
                    &store,
                    from,
                    hi,
                    &expected,
                    &format!("{} at {n}", row.label),
                );
            }
        }
    }

    #[test]
    fn prepend_before_a_control_and_before_a_flag_at_every_window_edge() {
        // The two cases the crate's second-chunk handling gets wrong: a
        // Prepend (U+0600) before a newline must still break (GB5), and a
        // Prepend before a flag pair must not double-count the indicators.
        for n in 0..300 {
            let text = format!("{}\u{600}\n{}", "a".repeat(n), "b".repeat(3000));
            let store = RopeyStore::from_text(&text);
            let after_prepend = n + 2;
            assert!(
                is_boundary(&store, after_prepend, TextUnit::Grapheme),
                "n={n}"
            );
            assert_eq!(
                snap_to_boundary(&store, after_prepend, TextUnit::Grapheme),
                after_prepend,
                "n={n}"
            );
            assert_eq!(
                next_boundary(&store, n, TextUnit::Grapheme),
                Some(after_prepend),
                "n={n}"
            );

            let text = format!(
                "{}\u{600}\u{1F1FA}\u{1F1F8}{}",
                "a".repeat(n),
                "b".repeat(3000)
            );
            let store = RopeyStore::from_text(&text);
            let cluster_end = n + 2 + 8;
            assert_eq!(
                next_boundary(&store, n, TextUnit::Grapheme),
                Some(cluster_end),
                "n={n}"
            );
            assert!(!is_boundary(&store, n + 2 + 4, TextUnit::Grapheme), "n={n}");
            assert_eq!(
                prev_boundary(&store, cluster_end, TextUnit::Grapheme),
                Some(n),
                "n={n}"
            );
        }
    }

    #[test]
    fn long_mixed_text_agrees_with_the_crate_across_many_leaves() {
        let joined: String = rows()
            .iter()
            .map(|row| row.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let text = std::iter::repeat_n(joined.as_str(), 64)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.len() > 8 * 1024);
        let store = RopeyStore::from_text(&text);
        let expected = oracle(&text);
        assert_eq!(forward(&store, 0, TextUnit::Grapheme), expected);
        assert_eq!(backward(&store, text.len(), TextUnit::Grapheme), expected);
        for offset in 0..=text.len() {
            if text.is_char_boundary(offset) {
                assert_eq!(
                    is_boundary(&store, offset, TextUnit::Grapheme),
                    expected.binary_search(&offset).is_ok(),
                    "is_boundary({offset})"
                );
            }
        }
    }

    #[test]
    fn a_regional_indicator_run_longer_than_the_window_keeps_its_parity() {
        // Parity needs the run's start: the window has to grow to it.
        for count in [299usize, 300, 301] {
            let run: String = std::iter::repeat_n('\u{1F1FA}', count).collect();
            let text = format!("x{run}y");
            let store = RopeyStore::from_text(&text);
            let expected = oracle(&text);
            assert_eq!(
                forward(&store, 0, TextUnit::Grapheme),
                expected,
                "count {count}"
            );
            assert_eq!(
                backward(&store, text.len(), TextUnit::Grapheme),
                expected,
                "count {count}"
            );
            // Inside the run every second indicator starts a flag.
            let mid = 1 + 4 * 150;
            assert_eq!(
                is_boundary(&store, mid, TextUnit::Grapheme),
                expected.contains(&mid)
            );
        }
    }

    #[test]
    fn char_unit_steps_one_scalar() {
        let store = RopeyStore::from_text("e\u{301}x");
        assert_eq!(next_boundary(&store, 0, TextUnit::Char), Some(1));
        assert_eq!(next_boundary(&store, 1, TextUnit::Char), Some(3));
        assert_eq!(prev_boundary(&store, 3, TextUnit::Char), Some(1));
        assert_eq!(prev_boundary(&store, 1, TextUnit::Char), Some(0));
        assert!(is_boundary(&store, 1, TextUnit::Char));
        assert!(!is_boundary(&store, 1, TextUnit::Grapheme));
    }

    #[test]
    fn offsets_inside_a_scalar_step_to_its_edges() {
        let store = RopeyStore::from_text("e\u{301}x");
        // Byte 2 is inside the mark (bytes 1..3).
        assert_eq!(next_boundary(&store, 2, TextUnit::Char), Some(3));
        assert_eq!(prev_boundary(&store, 2, TextUnit::Char), Some(1));
        assert_eq!(next_boundary(&store, 2, TextUnit::Grapheme), Some(3));
        assert_eq!(prev_boundary(&store, 2, TextUnit::Grapheme), Some(0));
        assert!(!is_boundary(&store, 2, TextUnit::Char));
        assert!(!is_boundary(&store, 2, TextUnit::Grapheme));
        assert_eq!(snap_to_boundary(&store, 2, TextUnit::Grapheme), 0);
        assert_eq!(snap_to_boundary(&store, 2, TextUnit::Char), 1);
    }

    #[test]
    fn the_ends_and_out_of_range() {
        let store = RopeyStore::from_text("ab");
        for unit in [TextUnit::Char, TextUnit::Grapheme] {
            assert_eq!(next_boundary(&store, 2, unit), None);
            assert_eq!(next_boundary(&store, 9, unit), None);
            assert_eq!(prev_boundary(&store, 0, unit), None);
            assert_eq!(prev_boundary(&store, 9, unit), None);
            assert!(is_boundary(&store, 0, unit));
            assert!(is_boundary(&store, 2, unit));
            assert!(!is_boundary(&store, 3, unit));
            assert_eq!(snap_to_boundary(&store, 9, unit), 2);
        }
        let empty = RopeyStore::from_text("");
        assert_eq!(next_boundary(&empty, 0, TextUnit::Grapheme), None);
        assert_eq!(prev_boundary(&empty, 0, TextUnit::Grapheme), None);
        assert!(is_boundary(&empty, 0, TextUnit::Grapheme));
        assert_eq!(snap_to_boundary(&empty, 0, TextUnit::Grapheme), 0);
    }

    #[test]
    fn line_breaks_are_boundaries_and_crlf_is_one_cluster() {
        let store = RopeyStore::from_text("a\r\nb\n\nc");
        // "a" | "\r\n" | "b" | "\n" | "\n" | "c"
        assert_eq!(
            forward(&store, 0, TextUnit::Grapheme),
            vec![0, 1, 3, 4, 5, 6, 7]
        );
        assert_eq!(
            backward(&store, 7, TextUnit::Grapheme),
            vec![0, 1, 3, 4, 5, 6, 7]
        );
        assert_eq!(prev_boundary(&store, 3, TextUnit::Char), Some(2));
        assert_eq!(next_boundary(&store, 1, TextUnit::Char), Some(2));
        assert!(!is_boundary(&store, 2, TextUnit::Grapheme));
        assert_eq!(snap_to_boundary(&store, 2, TextUnit::Grapheme), 1);
        // A mark at a line start is its own cluster: the break follows the
        // newline whatever comes next.
        let store = RopeyStore::from_text("a\n\u{301}b");
        assert_eq!(forward(&store, 0, TextUnit::Grapheme), vec![0, 1, 2, 4, 5]);
        assert!(is_boundary(&store, 2, TextUnit::Grapheme));
    }

    #[test]
    fn graphemes_splits_clusters_whole() {
        let family = "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}";
        let text = format!("a{family}e\u{301}");
        let parts: Vec<&str> = graphemes(&text).collect();
        assert_eq!(parts, vec!["a", family, "e\u{301}"]);
        assert_eq!(graphemes("").count(), 0);
    }

    #[test]
    fn controls_that_end_no_line_are_clusters_inside_one() {
        for control in ["\u{b}", "\u{c}", "\u{85}", "\u{2028}", "\u{2029}"] {
            let text = format!("a{control}e\u{301}\rb");
            let store = RopeyStore::from_text(&text);
            assert_eq!(store.len_lines(), 2, "{control:?}: only the CR ends a line");
            assert_eq!(forward(&store, 0, TextUnit::Grapheme), oracle(&text));
            assert_eq!(
                backward(&store, text.len(), TextUnit::Grapheme),
                oracle(&text)
            );
        }
    }
}
