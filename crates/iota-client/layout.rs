//! Where a window is scrolled to, by rows (docs/display.org DV-14, DV-15).
//! The server counts logical lines and a line can take several rows, so the
//! client keeps the exact row and tells the server the line. One set of rules
//! for every client; what a row looks like is the client's own affair.

use iota_protocol::{Place, ViewHint};

use crate::ViewState;

/// A row of the text: a logical line, and which of its rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub struct RowRef {
    pub line: u64,
    pub row: u32,
}

/// What a window looks like when it is laid out.
pub struct Geometry<'a> {
    /// The window's height, in rows of text.
    pub rows: u32,
    /// How many rows a line takes; `None` ends the walk there. A wrapped view
    /// knows only the lines the client holds, and the server keeps some around
    /// the window. An unwrapped one is sent no more than it shows, so it has to
    /// answer for the others too: [`unwrapped_rows`].
    pub row_count: &'a dyn Fn(u64) -> Option<u32>,
    /// The caret's line, and its row within that line.
    pub caret: Option<(u64, u32)>,
    /// Whether the server is told of every layout. Only a view that wraps
    /// needs it: elsewhere the server knows what a window shows.
    pub reports: bool,
}

impl Geometry<'_> {
    /// How many rows `line` takes, if [`row_count`](Geometry::row_count) has an
    /// answer for it. An empty line takes one.
    fn rows_of(&self, line: u64) -> Option<u32> {
        (self.row_count)(line).map(|rows| rows.max(1))
    }
}

/// Whether the lines of `view` are broken into rows where they are wider than
/// the window. Not in a cell grid, whose cells have their places.
pub fn wraps(view: &ViewState) -> bool {
    view.hints.contains(&ViewHint::Wrap) && !is_cell_grid(view)
}

/// Whether every character of `view` has its own cells, as in a terminal
/// (docs/display.org DV-9).
pub fn is_cell_grid(view: &ViewState) -> bool {
    view.hints.contains(&ViewHint::CellGrid)
}

/// The [`Geometry::row_count`] of an unwrapped `view` in a window of `rows`
/// rows. Every line takes one, held or not: a scroll is answered with the lines
/// of its new place. Only when the lines sent for the last place leave room in
/// the window is there no line after them, so that several turns of the wheel
/// before an answer do not run past the end. A window whose last row is the last
/// line looks like any other, so a turn from there can, until the answer.
pub fn unwrapped_rows(view: &ViewState, rows: u32) -> impl Fn(u64) -> Option<u32> + use<> {
    let bottom = view.place.top_line.saturating_add(u64::from(rows));
    let last_held = view.lines.last_key_value().map(|(&line, _)| line);
    let last_line = last_held.filter(|&line| line + 1 < bottom);
    move |line| last_line.is_none_or(|last| line <= last).then_some(1)
}

/// Call `f` with the [`Geometry`] of an unwrapped `view` in a window of `rows`
/// rows, the smaller window's when two show it. That is what the server goes by.
pub fn unwrapped<R>(view: &ViewState, rows: u32, f: impl FnOnce(&Geometry) -> R) -> R {
    f(&Geometry {
        rows,
        row_count: &unwrapped_rows(view, rows),
        caret: view.primary_cursor().map(|caret| (caret.line, 0)),
        reports: false,
    })
}

/// What the client tells the server of a window, in the terms of
/// [`ViewportMoved`](iota_protocol::ClientNotification::ViewportMoved).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Report {
    pub serial: u64,
    pub first_line: u64,
    pub line_count: u64,
    pub placement: u64,
    pub by_user: bool,
}

/// One window's position. Pure: it knows rows, not fonts.
#[derive(Debug, Clone, Copy, Default)]
pub struct WindowLayout {
    /// The first visible row: the first line, and how many of its rows are
    /// scrolled off.
    first: RowRef,
    /// The serial of the last report, `0` before the first.
    serial: u64,
    /// Whether the last render had seen every report. Until it has, what the
    /// server says of the window is out of date.
    acked: bool,
    /// The position to go back to if the server ignores the last report. `None`
    /// for a turn of the wheel, which it never does.
    fallback: Option<RowRef>,
    /// The buffer version and the placement the position was last taken from.
    version: u64,
    placement: u64,
    /// Whether the window must show the caret.
    following: bool,
    /// The first line and line count both sides know, `None` before the first
    /// report.
    known: Option<(u64, u64)>,
}

impl WindowLayout {
    /// Take the server's word for where the window is, unless a report is
    /// still on its way there: its answer is what counts. `version` is that of
    /// the text the render shows.
    pub fn on_render(&mut self, version: u64, place: &Place) {
        let answers = !self.acked;
        self.acked = self.answered_by(place);
        if !self.acked {
            return;
        }
        let (moved, edited) = (place.placement != self.placement, version != self.version);
        let fallback = self.fallback.take();
        // Whether equal numbers are of the same line: while the text is, and
        // after a turn of the wheel, which the server carries out by number.
        let comparable = !edited || (answers && fallback.is_none());
        // The server ignored the report, so its line is the one from before it,
        // even if that has the number of the reported one by now.
        if let Some(fallback) = fallback
            && (moved || edited)
        {
            self.first = fallback;
        }
        // Under the same placement it is the text that moved, and the window
        // moves with it. Another placement is a scroll to that line's start,
        // unless it is the line already on top.
        if moved && !(comparable && place.top_line == self.first.line) {
            self.first.row = 0;
        }
        self.version = version;
        self.first.line = place.top_line;
        self.placement = place.placement;
        self.following = place.following;
        if let Some((line, _)) = &mut self.known {
            *line = place.top_line;
        }
    }

    /// Whether a render of `place` has seen every report.
    pub fn answered_by(&self, place: &Place) -> bool {
        place.report == self.serial
    }

    /// Whether the window has to show the caret. A turn of the wheel ends that
    /// at once, before the server has seen it.
    pub fn follows(&self) -> bool {
        self.following
    }

    /// Fit the position to the lines as they are laid out, and show the caret
    /// if the window follows it. Returns the report to send, if one is due.
    pub fn settle(&mut self, g: &Geometry) -> Option<Report> {
        let mut from = self.first;
        self.fit(g);
        if !g.reports || !self.acked {
            return None;
        }
        let shown = (self.first.line, self.line_count(g));
        if self.known == Some(shown) {
            return None;
        }
        if self.first.line == from.line {
            from = self.first;
        }
        let report = self.report(shown, false);
        self.fallback = Some(from);
        Some(report)
    }

    /// Scroll by `rows`, towards the end of the text when positive, as far as
    /// [`Geometry::row_count`] has an answer. The report is due even when
    /// nothing moved, because a turn of the wheel ends the following.
    pub fn wheel(&mut self, rows: i64, g: &Geometry) -> Report {
        self.fit(g);
        self.first = if rows < 0 {
            up(self.first, rows.unsigned_abs(), g)
        } else {
            down(self.first, rows.unsigned_abs(), g)
        };
        self.following = false;
        self.report((self.first.line, self.line_count(g)), true)
    }

    /// The rows the window shows, from the top. Stops at the first line
    /// [`Geometry::row_count`] has no answer for, so there can be fewer than the
    /// window has room for. In an unwrapped view they can be of lines the client
    /// does not hold yet, which are painted empty.
    pub fn visible(&self, g: &Geometry) -> Vec<RowRef> {
        let room = g.rows as usize;
        let mut visible = Vec::new();
        let RowRef { mut line, mut row } = self.first;
        while visible.len() < room
            && let Some(count) = g.rows_of(line)
        {
            let rows = (row.min(count - 1)..count).map(|row| RowRef { line, row });
            visible.extend(rows.take(room - visible.len()));
            line += 1;
            row = 0;
        }
        visible
    }

    /// The first visible row.
    pub fn first(&self) -> RowRef {
        self.first
    }

    /// The first line to paint of an unwrapped `view`. While a turn of the wheel
    /// is unanswered that is where the last render was, because the lines of the
    /// new place are still to come.
    pub fn unwrapped_top(&self, view: &ViewState) -> u64 {
        if self.acked {
            self.first.line
        } else {
            view.place.top_line
        }
    }

    fn fit(&mut self, g: &Geometry) {
        if let Some(count) = g.rows_of(self.first.line) {
            self.first.row = self.first.row.min(count - 1);
        }
        if self.following && self.acked {
            self.show_caret(g);
        }
    }

    /// Scroll the least distance that puts the caret's row in the window. A
    /// caret on a line of unknown height stays out of sight: there would be
    /// nothing to paint around it.
    fn show_caret(&mut self, g: &Geometry) {
        let Some((line, row)) = g.caret else { return };
        let Some(count) = g.rows_of(line) else { return };
        if g.rows == 0 {
            return;
        }
        let caret = RowRef {
            line,
            row: row.min(count - 1),
        };
        let lowest = up(caret, u64::from(g.rows - 1), g);
        self.first = self.first.max(lowest).min(caret);
    }

    /// How many lines the window shows any row of.
    fn line_count(&self, g: &Geometry) -> u64 {
        let visible = self.visible(g);
        visible
            .last()
            .map_or(0, |last| last.line - self.first.line + 1)
    }

    fn report(&mut self, shown: (u64, u64), by_user: bool) -> Report {
        self.known = Some(shown);
        self.serial += 1;
        self.acked = false;
        self.fallback = None;
        Report {
            serial: self.serial,
            first_line: shown.0,
            line_count: shown.1,
            placement: self.placement,
            by_user,
        }
    }
}

/// The row `rows` above `from`, or the topmost one before a line of unknown
/// height.
fn up(from: RowRef, mut rows: u64, g: &Geometry) -> RowRef {
    let RowRef { mut line, mut row } = from;
    while rows > u64::from(row) {
        let above = line.checked_sub(1).and_then(|above| g.rows_of(above));
        let Some(count) = above else {
            return RowRef { line, row: 0 };
        };
        rows -= u64::from(row) + 1;
        line -= 1;
        row = count - 1;
    }
    RowRef {
        line,
        row: row - rows as u32,
    }
}

/// The row `rows` below `from`, or the last one before a line of unknown
/// height.
fn down(from: RowRef, mut rows: u64, g: &Geometry) -> RowRef {
    let RowRef { mut line, mut row } = from;
    let Some(mut count) = g.rows_of(line) else {
        return from;
    };
    while rows > u64::from(count - 1 - row) {
        let Some(below) = g.rows_of(line + 1) else {
            return RowRef {
                line,
                row: count - 1,
            };
        };
        rows -= u64::from(count - row);
        line += 1;
        row = 0;
        count = below;
    }
    RowRef {
        line,
        row: row + rows as u32,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// Every line one row high, however far down.
    const UNWRAPPED: &dyn Fn(u64) -> Option<u32> = &|_| Some(1);

    /// Lines 0 and up with these many rows; no other line is held.
    fn held(counts: &[u32]) -> impl Fn(u64) -> Option<u32> + '_ {
        |line| counts.get(usize::try_from(line).unwrap()).copied()
    }

    /// A wrapping window of `rows` rows with its caret at `caret`.
    fn window<'a>(
        rows: u32,
        row_count: &'a dyn Fn(u64) -> Option<u32>,
        caret: Option<(u64, u32)>,
    ) -> Geometry<'a> {
        Geometry {
            rows,
            row_count,
            caret,
            reports: true,
        }
    }

    fn place(top_line: u64, placement: u64, report: u64) -> Place {
        Place {
            top_line,
            placement,
            following: false,
            report,
        }
    }

    fn at(line: u64, row: u32) -> RowRef {
        RowRef { line, row }
    }

    /// A layout that rests at `first`, with every report answered.
    fn resting(first: RowRef, following: bool) -> WindowLayout {
        let mut layout = WindowLayout::default();
        layout.on_render(
            0,
            &Place {
                following,
                ..place(first.line, 0, 0)
            },
        );
        layout.first.row = first.row;
        layout
    }

    #[test]
    fn an_edit_above_keeps_the_rows_scrolled_off() {
        let mut layout = resting(at(5, 2), false);
        layout.on_render(0, &place(8, 0, 0));
        assert_eq!(layout.first(), at(8, 2));
    }

    #[test]
    fn another_clients_scroll_starts_at_the_lines_first_row() {
        let mut layout = resting(at(5, 2), false);
        layout.on_render(0, &place(8, 1, 0));
        assert_eq!(layout.first(), at(8, 0));

        // To the line that is already first, it changes nothing.
        let mut layout = resting(at(5, 2), false);
        layout.on_render(0, &place(5, 1, 0));
        assert_eq!(layout.first(), at(5, 2));
        // That placement is known from then on, so this is an edit above.
        layout.on_render(0, &place(8, 1, 0));
        assert_eq!(layout.first(), at(8, 2));
    }

    #[test]
    fn a_line_number_means_nothing_across_an_edit() {
        // Line 5 of the edited text is another one than line 5 was.
        let mut layout = resting(at(5, 2), false);
        layout.on_render(1, &place(5, 1, 0));
        assert_eq!(layout.first(), at(5, 0));
    }

    #[test]
    fn an_ignored_report_leaves_the_rows_of_the_line_before_it() {
        let row_count = held(&[1, 1, 3, 6, 1, 1, 1]);
        let g = window(4, &row_count, Some((4, 0)));
        // The version, placement and line of the answer.
        let cases = [
            ((0, 0, 3), at(3, 3), "it counted"),
            ((1, 0, 2), at(2, 1), "the text changed below"),
            ((1, 0, 6), at(6, 1), "lines were added above"),
            ((1, 0, 3), at(3, 1), "as many as lead to the same number"),
            ((0, 1, 5), at(5, 0), "the server moved the window"),
            ((0, 1, 3), at(3, 0), "and to the start of the same line"),
        ];
        for ((version, placement, line), expected, why) in cases {
            let mut layout = resting(at(2, 1), true);
            let report = layout.settle(&g).unwrap();
            assert_eq!((report.first_line, layout.first()), (3, at(3, 3)));
            layout.on_render(version, &place(line, placement, 1));
            assert_eq!(layout.first(), expected, "{why}");
        }
    }

    #[test]
    fn a_turn_of_the_wheel_keeps_its_row_across_an_edit() {
        let row_count = held(&[3; 9]);
        let g = window(4, &row_count, Some((1, 0)));
        let mut layout = resting(at(0, 0), true);
        layout.wheel(8, &g);
        assert_eq!(layout.first(), at(2, 2));
        // The server had typed a line and followed the caret before the turn
        // got there.
        layout.on_render(1, &place(2, 1, 1));
        assert_eq!(layout.first(), at(2, 2));
    }

    #[test]
    fn an_ignored_line_count_costs_no_rows() {
        let row_count = held(&[1, 1, 3, 1, 1, 1]);
        let mut layout = resting(at(2, 2), false);
        layout.settle(&window(3, &row_count, None)).unwrap();
        layout.on_render(1, &place(4, 0, 1));
        assert_eq!(layout.first(), at(4, 2));
    }

    #[test]
    fn an_unanswered_wheel_is_not_undone() {
        let counts = [3; 20];
        let row_count = held(&counts);
        // The caret is out of sight, and a render from before the first turn
        // still says to follow it.
        let g = window(4, &row_count, Some((0, 0)));
        let mut layout = resting(at(0, 0), true);
        assert_eq!(layout.wheel(4, &g).serial, 1);
        assert_eq!(layout.wheel(4, &g).serial, 2);
        assert_eq!(layout.first(), at(2, 2));

        for report in [0, 1] {
            layout.on_render(
                0,
                &Place {
                    following: true,
                    ..place(9, 7, report)
                },
            );
            assert_eq!(layout.settle(&g), None);
            assert_eq!(layout.first(), at(2, 2), "acknowledged {report}");
        }

        // The placement that passed by unanswered was never taken, so it still
        // counts as another one when the answer brings it.
        layout.on_render(0, &place(9, 7, 2));
        assert_eq!(layout.first(), at(9, 0));
    }

    #[test]
    fn the_caret_is_shown_by_the_shortest_move() {
        // A line taller than most of the windows, among short ones.
        let counts = [1, 2, 7, 1, 3];
        let row_count = held(&counts);
        let all: Vec<RowRef> = (0..)
            .zip(counts)
            .flat_map(|(line, count)| (0..count).map(move |row| at(line, row)))
            .collect();
        for rows in 1..=8 {
            for (first, from) in all.iter().enumerate() {
                for (caret, target) in all.iter().enumerate() {
                    let g = window(rows, &row_count, Some((target.line, target.row)));
                    let mut layout = resting(*from, true);
                    layout.settle(&g);
                    let lowest = (caret + 1).saturating_sub(rows as usize);
                    let expected = all[first.clamp(lowest, caret)];
                    assert_eq!(
                        layout.first(),
                        expected,
                        "{rows} rows, {from:?}, {target:?}"
                    );
                    assert!(layout.visible(&g).contains(target));
                }
            }
        }
    }

    #[test]
    fn a_window_that_does_not_follow_leaves_the_caret_out_of_sight() {
        let row_count = held(&[1; 20]);
        let mut layout = resting(at(9, 0), false);
        layout.settle(&window(4, &row_count, Some((0, 0))));
        assert_eq!(layout.first(), at(9, 0));
    }

    #[test]
    fn a_caret_that_cannot_be_placed_moves_nothing() {
        let row_count = held(&[1; 5]);
        for (rows, caret) in [(4, None), (4, Some((9, 0))), (0, Some((0, 0)))] {
            let mut layout = resting(at(3, 0), true);
            layout.settle(&window(rows, &row_count, caret));
            assert_eq!(layout.first(), at(3, 0), "{rows} rows, {caret:?}");
        }
    }

    #[test]
    fn a_caret_beyond_lines_that_are_not_held_is_shown() {
        // Lines 3 to 5 are missing, and a window is painted only as far as
        // the first line that is.
        let row_count = |line| (!(3..6).contains(&line)).then_some(1);
        let g = window(5, &row_count, Some((7, 0)));
        let mut layout = resting(at(2, 0), true);
        layout.settle(&g);
        assert_eq!(layout.first(), at(6, 0));
        assert!(layout.visible(&g).contains(&at(7, 0)));
    }

    #[test]
    fn the_wheel_moves_by_rows_and_stops_at_the_lines_held() {
        let counts = [1, 2, 7, 1, 3];
        let row_count = held(&counts);
        let g = window(4, &row_count, None);
        let all: Vec<RowRef> = (0..)
            .zip(counts)
            .flat_map(|(line, count)| (0..count).map(move |row| at(line, row)))
            .collect();
        for (first, from) in (0i64..).zip(&all) {
            for rows in (-20..=20).chain([i64::MIN, i64::MAX]) {
                let mut layout = resting(*from, false);
                let report = layout.wheel(rows, &g);
                let last = all.len() as i64 - 1;
                let expected = all[first.saturating_add(rows).clamp(0, last) as usize];
                assert_eq!(layout.first(), expected, "{rows} rows from {from:?}");
                assert_eq!(report.first_line, expected.line);
            }
        }
    }

    #[test]
    fn a_wheel_that_moves_nothing_still_reports() {
        let row_count = held(&[1; 20]);
        let g = window(4, &row_count, Some((2, 0)));
        let mut layout = resting(at(0, 0), true);
        let report = |serial| Report {
            serial,
            first_line: 0,
            line_count: 4,
            placement: 0,
            by_user: true,
        };
        assert_eq!(layout.wheel(-3, &g), report(1));
        // It ended the following, so a caret that leaves is not followed.
        layout.on_render(0, &place(0, 0, 1));
        let g = window(4, &row_count, Some((9, 0)));
        assert_eq!(layout.wheel(-3, &g), report(2));
        assert_eq!(layout.first(), at(0, 0));
    }

    #[test]
    fn a_wheel_starts_from_where_the_caret_is_shown() {
        let row_count = held(&[1; 20]);
        let g = window(4, &row_count, Some((9, 0)));
        let mut layout = resting(at(0, 0), true);
        let report = layout.wheel(1, &g);
        assert_eq!(layout.first(), at(7, 0));
        assert_eq!((report.serial, report.first_line), (1, 7));
        // Following ends with the turn, before the server has heard of it.
        layout.on_render(
            0,
            &Place {
                following: true,
                ..place(0, 0, 0)
            },
        );
        layout.settle(&g);
        assert_eq!(layout.first(), at(7, 0));
    }

    #[test]
    fn an_unwrapped_view_reports_only_the_wheel() {
        let g = |caret| Geometry {
            reports: false,
            ..window(4, UNWRAPPED, Some((caret, 0)))
        };
        let mut layout = resting(at(0, 0), true);
        assert_eq!(layout.settle(&g(0)), None);
        assert_eq!(layout.settle(&g(9)), None);
        assert_eq!(layout.first(), at(6, 0));
        assert_eq!(
            layout.wheel(3, &g(9)),
            Report {
                serial: 1,
                first_line: 9,
                line_count: 4,
                placement: 0,
                by_user: true,
            }
        );
    }

    #[test]
    fn nothing_changed_means_no_report() {
        let row_count = held(&[1, 3, 2, 1, 1, 1]);
        let g = window(4, &row_count, None);
        let mut layout = resting(at(1, 1), false);
        let first = Report {
            serial: 1,
            first_line: 1,
            line_count: 2,
            placement: 0,
            by_user: false,
        };
        assert_eq!(layout.settle(&g), Some(first));
        assert_eq!(layout.settle(&g), None, "unanswered");
        layout.on_render(0, &place(1, 0, 1));
        assert_eq!(layout.settle(&g), None, "answered");

        // An edit above moves the line on both sides alike.
        layout.on_render(0, &place(2, 0, 1));
        let row_count = held(&[1, 1, 3, 2, 1, 1, 1]);
        assert_eq!(layout.settle(&window(4, &row_count, None)), None);
        // A taller window shows more lines of the same place.
        let taller = window(5, &row_count, None);
        assert_eq!(
            layout.settle(&taller),
            Some(Report {
                serial: 2,
                first_line: 2,
                line_count: 3,
                ..first
            })
        );
    }

    #[test]
    fn a_layout_report_waits_for_the_answer_to_the_last_one() {
        let row_count = held(&[1; 20]);
        let mut layout = resting(at(0, 0), false);
        assert!(layout.settle(&window(4, &row_count, None)).is_some());
        let shorter = window(3, &row_count, None);
        assert_eq!(layout.settle(&shorter), None);
        layout.on_render(0, &place(0, 0, 1));
        let report = layout.settle(&shorter).unwrap();
        assert_eq!((report.serial, report.line_count), (2, 3));
    }

    #[test]
    fn the_caret_is_shown_once_the_last_report_is_answered() {
        let row_count = held(&[1; 20]);
        let mut layout = resting(at(0, 0), true);
        assert!(
            layout
                .settle(&window(9, &row_count, Some((8, 0))))
                .is_some()
        );
        // The answer may name another place, and the caret is shown from there.
        let shorter = window(4, &row_count, Some((8, 0)));
        assert_eq!(layout.settle(&shorter), None);
        assert_eq!(layout.first(), at(0, 0));
        layout.on_render(
            0,
            &Place {
                following: true,
                ..place(0, 0, 1)
            },
        );
        assert!(layout.settle(&shorter).is_some());
        assert_eq!(layout.first(), at(5, 0));
    }

    #[test]
    fn a_moved_place_is_reported_only_when_the_caret_moves_it_on() {
        let row_count = held(&[2; 20]);
        let g = window(4, &row_count, Some((9, 1)));
        let mut layout = resting(at(0, 0), true);
        layout.settle(&g);
        assert_eq!(layout.first(), at(8, 0));
        // The server moved the window to where this client has it.
        layout.on_render(
            0,
            &Place {
                following: true,
                ..place(8, 1, 1)
            },
        );
        assert_eq!(layout.settle(&g), None);
        // It moved the window to where the caret is not in sight.
        layout.on_render(
            0,
            &Place {
                following: true,
                ..place(3, 2, 1)
            },
        );
        let report = layout.settle(&g).unwrap();
        assert_eq!((report.first_line, report.placement), (8, 2));
    }

    #[test]
    fn rows_that_are_gone_are_not_scrolled_off() {
        let mut layout = resting(at(1, 5), false);
        let row_count = held(&[1, 6, 1]);
        layout.settle(&window(2, &row_count, None));
        assert_eq!(layout.first(), at(1, 5));

        // Before it is settled, a wider window already shows the last row.
        let row_count = held(&[1, 3, 1]);
        let g = window(2, &row_count, None);
        assert_eq!(layout.visible(&g), [at(1, 2), at(2, 0)]);
        layout.settle(&g);
        assert_eq!(layout.first(), at(1, 2));
        assert_eq!(layout.visible(&g), [at(1, 2), at(2, 0)]);
    }

    #[test]
    fn a_cell_grid_does_not_wrap() {
        let wrapped = |hints: &[ViewHint]| {
            wraps(&ViewState {
                hints: hints.to_vec(),
                ..ViewState::default()
            })
        };
        assert!(!wrapped(&[]));
        assert!(wrapped(&[ViewHint::NoLineNumbers, ViewHint::Wrap]));
        assert!(!wrapped(&[ViewHint::Wrap, ViewHint::CellGrid]));
    }

    #[test]
    fn an_unwrapped_view_knows_every_line_but_those_past_the_end() {
        let view = |top_line, lines: std::ops::Range<u64>| ViewState {
            place: place(top_line, 0, 0),
            lines: lines.map(|line| (line, vec![])).collect(),
            ..ViewState::default()
        };
        // A full window says nothing of what is below it.
        let row_count = unwrapped_rows(&view(5, 5..9), 4);
        assert!([0, 4, 8, 9, 500].map(row_count).iter().all(Option::is_some));
        // One with room to spare ends where the text does.
        let row_count = unwrapped_rows(&view(5, 5..8), 4);
        assert_eq!(
            [0, 7, 8, 500].map(row_count),
            [Some(1), Some(1), None, None]
        );

        // A view whose lines wrap comes with more around the window, which a
        // client that does not wrap them leaves aside.
        let row_count = unwrapped_rows(&view(5, 1..13), 4);
        assert!(
            [0, 1, 8, 13, 500]
                .map(row_count)
                .iter()
                .all(Option::is_some)
        );
        let row_count = unwrapped_rows(&view(5, 1..8), 4);
        assert_eq!([0, 7, 8].map(row_count), [Some(1), Some(1), None]);

        let row_count = unwrapped_rows(&view(5, 0..0), 4);
        let mut layout = resting(at(5, 0), false);
        layout.wheel(3, &window(4, &row_count, None));
        assert_eq!(layout.first(), at(8, 0));
        layout.wheel(-6, &window(4, &row_count, None));
        assert_eq!(layout.first(), at(2, 0));
    }

    #[test]
    fn visible_stops_at_the_first_line_not_held() {
        let row_count = held(&[1, 2, 3]);
        let layout = resting(at(1, 1), false);
        let visible = |rows| layout.visible(&window(rows, &row_count, None));
        assert_eq!(visible(0), []);
        assert_eq!(visible(1), [at(1, 1)]);
        assert_eq!(visible(3), [at(1, 1), at(2, 0), at(2, 1)]);
        assert_eq!(visible(9), [at(1, 1), at(2, 0), at(2, 1), at(2, 2)]);
    }

    #[test]
    fn a_window_with_no_line_to_show_keeps_its_place() {
        let counts = [1; 3];
        for counts in [&counts[..0], &counts[..]] {
            let row_count = held(counts);
            let g = window(4, &row_count, None);
            let mut layout = resting(at(7, 2), false);
            assert_eq!(layout.visible(&g), []);
            assert_eq!(layout.settle(&g).unwrap().line_count, 0);
            assert_eq!(layout.first(), at(7, 2));
            let report = layout.wheel(5, &g);
            assert_eq!((report.serial, report.first_line), (2, 7));
        }
    }

    #[test]
    fn nothing_is_reported_before_the_first_render() {
        let g = window(4, UNWRAPPED, Some((9, 0)));
        let mut layout = WindowLayout::default();
        assert_eq!(layout.settle(&g), None);
        assert_eq!(layout.first(), at(0, 0));
    }
}
