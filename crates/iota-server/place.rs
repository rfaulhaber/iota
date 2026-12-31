//! Where each window is scrolled to, as the server keeps it
//! (docs/display.org DV-13, DV-15). A window is one client's view of a buffer.
//! The server counts logical lines and keeps the first one by an anchor in the
//! text; the rows of a line are the client's affair, in `iota_client::layout`.

use iota_core::anchor::AnchorId;
use iota_core::buffer::{Buffer, BufferId};
use iota_core::error::Result;
use iota_core::mark::{Bias, MarkId};
use iota_core::view::{ScrollRequest, ViewId as CoreViewId};
use iota_protocol::Place;

/// What a client says of its window: the fields of
/// [`ViewportMoved`](iota_protocol::ClientNotification::ViewportMoved).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ViewportMoved {
    pub serial: u64,
    pub version: u64,
    pub placement: u64,
    pub first_line: u64,
    pub line_count: u64,
    pub by_user: bool,
}

/// What came of a [`ViewportMoved`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reported {
    /// It was laid out from something the server has since changed.
    Ignored,
    /// The window is where the client laid it out.
    Moved,
    /// The user scrolled to this line. Every other window showing the view is
    /// to [`jump`](WindowPlace::jump) there.
    UserScroll(u64),
}

/// One window's place in its buffer.
#[derive(Debug)]
pub(crate) struct WindowPlace {
    buffer: BufferId,
    /// Kept on the first visible line. An anchor and not a mark, because it
    /// stays on that line through a replacement and comes back on an undo.
    top: AnchorId,
    /// Where the caret was last seen, with a caret's own gravity: edits made
    /// elsewhere carry the two alike, so a caret still on it was not moved.
    /// Each window has its own, or the first of two mirrors to look would hide
    /// the move from the second.
    witness: MarkId,
    /// The line and byte column the caret was last seen at.
    caret: (usize, usize),
    /// The view's count of its own edits when the caret was last seen, `None`
    /// before the first time.
    own_edits: Option<u64>,
    /// The number of the last request to scroll that was seen.
    request: u64,
    /// Counts the times the server moved the window.
    placement: u64,
    /// Whether the window must show the caret.
    following: bool,
    /// The highest report serial handled.
    report: u64,
    /// The line count last reported, `0` before the first.
    line_count: u64,
}

impl WindowPlace {
    /// A place for a window that shows `view` on `buffer`, whose id is `id`.
    /// The first line is the one the byte offset `top` is on, and the window
    /// follows the caret, which is at the offset `caret`. It carries out the
    /// [requests](iota_core::view::View::show_from) after number `asked`.
    pub fn new(
        view: CoreViewId,
        id: BufferId,
        buffer: &mut Buffer,
        top: usize,
        caret: usize,
        asked: u64,
    ) -> Result<Self> {
        let caret_at = buffer.byte_to_line_col(caret)?;
        let top = buffer.line_to_byte(buffer.byte_to_line(top)?)?;
        let witness = buffer.create_mark(caret, Bias::After)?;
        let anchor = buffer.create_scroll_anchor(view);
        buffer.set_scroll_anchor(anchor, top);
        Ok(Self {
            buffer: id,
            top: anchor,
            witness,
            caret: caret_at,
            own_edits: None,
            request: asked,
            placement: 0,
            following: true,
            report: 0,
            line_count: 0,
        })
    }

    /// Free what the place holds in its buffer. The place of a buffer that is
    /// closed is dropped instead.
    pub fn release(self, buffer: &mut Buffer) {
        buffer.remove_scroll_anchor(self.top);
        buffer.remove_mark(self.witness);
    }

    /// The buffer the place is in, which is the one to
    /// [`release`](WindowPlace::release) it from once its view is closed.
    pub fn buffer(&self) -> BufferId {
        self.buffer
    }

    /// How many lines the client last said it shows: `0` before its first
    /// report, and for a window without room for any.
    pub fn line_count(&self) -> u64 {
        self.line_count
    }

    /// The byte offset the first line starts at, and how many lines the window
    /// shows: its `rows`, unless a line that `wraps` can take several of them.
    /// Then it is for the client to say, once it has laid them out. Until it has
    /// done so again after the window shrank, no more than fit.
    pub fn visible(&self, buffer: &Buffer, rows: u64, wraps: bool) -> (usize, u64) {
        let lines = match self.line_count() {
            count if wraps && count > 0 => count.min(rows),
            _ => rows,
        };
        (buffer.scroll_anchor(self.top).unwrap_or(0), lines)
    }

    /// Look at the caret, and follow it from here on if it moved. `own_edits`
    /// is [`View::own_edits`](iota_core::view::View::own_edits): typing carries
    /// the witness along with the caret, so after an edit of the view's own it
    /// is the line and column that tell.
    pub fn caret(&mut self, buffer: &mut Buffer, caret: usize, own_edits: u64) {
        let Ok(at) = buffer.byte_to_line_col(caret) else {
            return;
        };
        let edited = self
            .own_edits
            .replace(own_edits)
            .is_some_and(|seen| seen != own_edits);
        let carried = buffer.mark_offset(self.witness) == Some(caret);
        if !carried || (edited && at != self.caret) {
            self.following = true;
        }
        self.caret = at;
        // A caret is always where a mark can be.
        let _ = buffer.set_mark(self.witness, caret);
    }

    /// Whether `request` is one the window has yet to carry out.
    pub fn awaits(&self, request: Option<ScrollRequest>) -> bool {
        request.is_some_and(|last| last.number != self.request)
    }

    /// Begin at the line `request` asks for, unless that was seen before, and
    /// follow the caret from there. `None` is a view no request was made of.
    pub fn requested(&mut self, buffer: &mut Buffer, request: Option<ScrollRequest>) {
        let Some(request) = request.filter(|_| self.awaits(request)) else {
            return;
        };
        self.request = request.number;
        // A deletion can have joined the line onto the one before.
        let line = buffer.byte_to_line(request.top).unwrap_or(0);
        self.following = true;
        self.go_to(buffer, line as u64);
        self.placement += 1;
    }

    /// Leave `request` undone, because the user has scrolled since it was made.
    pub fn scrolled_since(&mut self, request: Option<ScrollRequest>) {
        if let Some(request) = request {
            self.request = request.number;
        }
    }

    /// Bring the line the caret was last seen on within `rows` lines of the
    /// first one, by the shortest way, if the window follows it.
    pub fn follow(&mut self, buffer: &mut Buffer, rows: u64) {
        if !self.following {
            return;
        }
        let top = self.top_line(buffer);
        let caret = self.caret.0 as u64;
        let lowest = caret.saturating_sub(rows.saturating_sub(1));
        let line = top.max(lowest).min(caret);
        if line != top {
            self.go_to(buffer, line);
            self.placement += 1;
        }
    }

    /// Take in the client's report `m`, which the next
    /// [`wire`](WindowPlace::wire) acknowledges whatever came of it.
    pub fn reported(&mut self, buffer: &mut Buffer, m: &ViewportMoved) -> Reported {
        // A later report has spoken for the window.
        if m.serial <= self.report {
            return Reported::Ignored;
        }
        self.report = m.serial;
        // The client counts this as known to both sides, and does not send it
        // again because the rest of the report was out of date.
        self.line_count = m.line_count;
        if m.by_user {
            self.following = false;
            return Reported::UserScroll(self.go_to(buffer, m.first_line));
        }
        if m.version != buffer.version() || m.placement != self.placement {
            return Reported::Ignored;
        }
        // Putting the anchor where it is would lose what an undo needs to bring
        // a deleted line back.
        if m.first_line != self.top_line(buffer) {
            self.go_to(buffer, m.first_line);
        }
        Reported::Moved
    }

    /// Another window showing the view was scrolled to `line`.
    pub fn jump(&mut self, buffer: &mut Buffer, line: u64) {
        self.following = false;
        self.go_to(buffer, line);
        self.placement += 1;
    }

    /// The place as a render carries it.
    pub fn wire(&self, buffer: &Buffer) -> Place {
        Place {
            top_line: self.top_line(buffer),
            placement: self.placement,
            following: self.following,
            report: self.report,
        }
    }

    /// The line the anchor is on. A deletion can leave it inside one.
    fn top_line(&self, buffer: &Buffer) -> u64 {
        buffer
            .scroll_anchor(self.top)
            .and_then(|offset| buffer.byte_to_line(offset).ok())
            .unwrap_or(0) as u64
    }

    /// Put `line` first, or the last line when there is no such line: a turn of
    /// the wheel can ask for one past the end. Returns the line it is.
    fn go_to(&mut self, buffer: &mut Buffer, line: u64) -> u64 {
        let line = line.min(buffer.len_lines().saturating_sub(1) as u64);
        if let Ok(offset) = buffer.line_to_byte(line as usize) {
            buffer.set_scroll_anchor(self.top, offset);
        }
        line
    }
}

#[cfg(test)]
#[path = "place_model.rs"]
mod model;

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use iota_core::edit::EditOp;
    use iota_core::editor::Editor;

    const ROWS: u64 = 10;

    /// A view and a place for each of its windows, and a second view to edit
    /// from.
    struct Windows {
        editor: Editor,
        buffer: BufferId,
        view: CoreViewId,
        elsewhere: CoreViewId,
        places: Vec<WindowPlace>,
    }

    impl Windows {
        /// `count` windows on lines `line 0` up to `line {lines - 1}`, with
        /// their caret at the start.
        fn new(lines: usize, count: usize) -> Self {
            let text: String = (0..lines).map(|line| format!("line {line}\n")).collect();
            let mut editor = Editor::new();
            let buffer = editor.create_buffer_from_text(&text);
            let view = editor.open_view(buffer).unwrap();
            let elsewhere = editor.open_view(buffer).unwrap();
            let places = (0..count)
                .map(|_| {
                    let text = editor.buffer_mut(buffer).unwrap();
                    WindowPlace::new(view, buffer, text, 0, 0, 0).unwrap()
                })
                .collect();
            let mut windows = Self {
                editor,
                buffer,
                view,
                elsewhere,
                places,
            };
            windows.render();
            windows
        }

        fn text(&mut self) -> &mut Buffer {
            self.editor.buffer_mut(self.buffer).unwrap()
        }

        fn at_line(&mut self, line: usize) -> usize {
            self.text().line_to_byte(line).unwrap()
        }

        /// What every render does first.
        fn render_in(&mut self, rows: u64) {
            let (view, buffer) = self.editor.view_and_buffer_mut(self.view).unwrap();
            let caret = view.primary().head_offset(buffer).unwrap();
            for place in &mut self.places {
                place.caret(buffer, caret, view.own_edits());
                place.requested(buffer, view.scroll_request(buffer));
                view.rendered(buffer);
                place.follow(buffer, rows);
            }
        }

        fn render(&mut self) {
            self.render_in(ROWS);
        }

        fn move_caret(&mut self, line: usize) {
            let offset = self.at_line(line);
            let (view, buffer) = self.editor.view_and_buffer_mut(self.view).unwrap();
            view.primary().move_to(buffer, offset).unwrap();
            self.render();
        }

        fn show_from(&mut self, line: usize) {
            let (view, buffer) = self.editor.view_and_buffer_mut(self.view).unwrap();
            view.show_from(buffer, line).unwrap();
        }

        fn insert(&mut self, through: CoreViewId, at: usize, text: &str) {
            let text = text.to_owned();
            self.editor
                .edit(through, &[EditOp::Insert { at, text }])
                .unwrap();
            self.render();
        }

        fn delete_lines(&mut self, through: CoreViewId, from: usize, to: usize) {
            let range = self.at_line(from)..self.at_line(to);
            self.editor
                .edit(through, &[EditOp::Delete { range }])
                .unwrap();
            self.render();
        }

        /// A report of the first window that is up to date.
        fn report(&mut self, first_line: u64) -> ViewportMoved {
            let place = self.wire(0);
            ViewportMoved {
                serial: place.report + 1,
                version: self.text().version(),
                placement: place.placement,
                first_line,
                line_count: ROWS,
                by_user: false,
            }
        }

        fn send(&mut self, m: &ViewportMoved) -> Reported {
            let buffer = self.editor.buffer_mut(self.buffer).unwrap();
            self.places[0].reported(buffer, m)
        }

        /// The user scrolls the first window to `line`.
        fn scroll(&mut self, line: u64) {
            let m = ViewportMoved {
                by_user: true,
                ..self.report(line)
            };
            assert_eq!(self.send(&m), Reported::UserScroll(line));
        }

        fn wire(&mut self, window: usize) -> Place {
            let buffer = self.editor.buffer(self.buffer).unwrap();
            self.places[window].wire(buffer)
        }

        /// The number and text of a window's first line.
        fn top(&mut self, window: usize) -> (u64, String) {
            let line = self.wire(window).top_line;
            let text = self.text().line(line as usize).unwrap();
            (line, text.trim_end().to_owned())
        }
    }

    #[test]
    fn a_window_opens_where_the_caret_is_shown() {
        let mut w = Windows::new(40, 1);
        let (top, caret) = (w.at_line(3) + 2, w.at_line(30));
        let (view, buffer) = (w.view, w.buffer);
        let mut place = WindowPlace::new(view, buffer, w.text(), top, caret, 0).unwrap();
        assert_eq!(place.buffer(), buffer);
        let opened = Place {
            top_line: 3,
            placement: 0,
            following: true,
            report: 0,
        };
        assert_eq!(place.wire(w.text()), opened);
        place.caret(w.text(), caret, 7);
        place.follow(w.text(), ROWS);
        let shown = Place {
            top_line: 21,
            placement: 1,
            ..opened
        };
        assert_eq!(place.wire(w.text()), shown);
    }

    #[test]
    fn a_place_leaves_nothing_in_the_buffer() {
        let mut w = Windows::new(40, 0);
        let held = |w: &mut Windows| (w.text().mark_count(), w.text().scroll_anchor_count());
        let before = held(&mut w);
        let (view, buffer) = (w.view, w.buffer);
        let place = WindowPlace::new(view, buffer, w.text(), 0, 0, 0).unwrap();
        assert_ne!(held(&mut w), before);
        place.release(w.text());
        assert_eq!(held(&mut w), before);
        assert!(WindowPlace::new(view, buffer, w.text(), 0, 100_000, 0).is_err());
        assert!(WindowPlace::new(view, buffer, w.text(), 100_000, 0, 0).is_err());
        assert_eq!(held(&mut w), before);
    }

    #[test]
    fn an_edit_elsewhere_is_not_a_caret_move() {
        let mut w = Windows::new(40, 1);
        w.move_caret(5);
        w.scroll(20);
        let elsewhere = w.elsewhere;
        // Above the caret, right at it, and around it.
        w.insert(elsewhere, 0, "one\ntwo\n");
        let caret = w.at_line(7);
        w.insert(elsewhere, caret, "three\nfour ");
        w.delete_lines(elsewhere, 6, 12);
        assert!(!w.wire(0).following);
        assert_eq!(w.top(0).1, "line 20");
        // A program's edit has no view at all.
        w.text().insert(0, "five\n").unwrap();
        w.render();
        assert!(!w.wire(0).following);
    }

    #[test]
    fn typing_is() {
        for motion in [false, true] {
            let mut w = Windows::new(40, 2);
            w.move_caret(5);
            for place in &mut w.places {
                place.jump(w.editor.buffer_mut(w.buffer).unwrap(), 20);
            }
            if motion {
                w.move_caret(6);
            } else {
                let (view, caret) = (w.view, w.at_line(5));
                w.insert(view, caret, "x");
            }
            for window in 0..2 {
                assert!(w.wire(window).following, "motion {motion}");
                assert_eq!(w.top(window).0, 5 + u64::from(motion));
            }
        }
    }

    #[test]
    fn an_edit_of_its_own_that_leaves_the_caret_is_not_a_caret_move() {
        let mut w = Windows::new(40, 1);
        w.move_caret(5);
        w.scroll(20);
        w.delete_lines(w.view, 5, 6);
        assert!(!w.wire(0).following);
        // Nor does an edit elsewhere become one for coming after it.
        w.insert(w.elsewhere, 0, "one\n");
        assert!(!w.wire(0).following);
    }

    #[test]
    fn a_deleted_first_line_falls_to_the_line_with_its_number() {
        let mut w = Windows::new(40, 1);
        w.scroll(20);
        let placement = w.wire(0).placement;
        w.delete_lines(w.elsewhere, 20, 22);
        assert_eq!(w.top(0), (20, "line 22".into()));
        // Or to the last one, when no line has the number any more.
        w.delete_lines(w.elsewhere, 10, 38);
        assert_eq!(w.top(0), (10, String::new()));
        assert_eq!(w.wire(0).placement, placement);
    }

    #[test]
    fn an_undone_deletion_brings_the_top_back() {
        let mut w = Windows::new(40, 1);
        w.scroll(20);
        w.delete_lines(w.elsewhere, 18, 25);
        assert_eq!(w.top(0), (18, "line 25".into()));
        // The client lays out what it is shown and says so.
        let m = w.report(18);
        assert_eq!(w.send(&m), Reported::Moved);
        w.editor.undo(w.elsewhere).unwrap();
        w.render();
        assert_eq!(w.top(0), (20, "line 20".into()));
    }

    #[test]
    fn a_layout_report_moves_the_window_and_nothing_else() {
        let mut w = Windows::new(40, 1);
        let m = ViewportMoved {
            line_count: 4,
            ..w.report(6)
        };
        assert_eq!(w.send(&m), Reported::Moved);
        let expected = Place {
            top_line: 6,
            placement: 0,
            following: true,
            report: 1,
        };
        assert_eq!(w.wire(0), expected);
        assert_eq!(w.places[0].line_count(), 4);
    }

    #[test]
    fn a_stale_version_or_placement_is_ignored_and_acknowledged() {
        let mut w = Windows::new(40, 1);
        w.move_caret(20);
        w.insert(w.elsewhere, 0, "one\n");
        let before = w.wire(0);
        let current = w.report(5);
        let stale = [
            ViewportMoved {
                version: current.version - 1,
                ..current
            },
            ViewportMoved {
                placement: current.placement - 1,
                ..current
            },
        ];
        for (sent, m) in (1..).zip(stale) {
            let m = ViewportMoved {
                serial: before.report + sent,
                line_count: 2 + sent,
                ..m
            };
            assert_eq!(w.send(&m), Reported::Ignored);
            let expected = Place {
                report: m.serial,
                ..before
            };
            assert_eq!(w.wire(0), expected);
            assert_eq!(w.places[0].line_count(), m.line_count);
        }
    }

    #[test]
    fn a_scroll_counts_however_old_what_it_saw() {
        let mut w = Windows::new(40, 1);
        w.move_caret(20);
        w.insert(w.elsewhere, 0, "one\n");
        let before = w.wire(0);
        let m = ViewportMoved {
            serial: before.report + 1,
            version: 0,
            placement: 0,
            first_line: 5,
            line_count: ROWS,
            by_user: true,
        };
        assert_eq!(w.send(&m), Reported::UserScroll(5));
        let expected = Place {
            top_line: 5,
            following: false,
            report: m.serial,
            ..before
        };
        assert_eq!(w.wire(0), expected);
    }

    #[test]
    fn a_report_overtaken_by_a_later_one_changes_nothing() {
        let mut w = Windows::new(40, 1);
        let m = ViewportMoved {
            serial: 5,
            ..w.report(6)
        };
        w.send(&m);
        let before = w.wire(0);
        for serial in [3, 5] {
            for by_user in [false, true] {
                let late = ViewportMoved {
                    serial,
                    by_user,
                    line_count: 1,
                    first_line: 9,
                    ..m
                };
                assert_eq!(w.send(&late), Reported::Ignored);
                assert_eq!(w.wire(0), before);
                assert_eq!(w.places[0].line_count(), ROWS);
            }
        }
    }

    #[test]
    fn a_scroll_past_the_end_stops_at_the_last_line() {
        let mut w = Windows::new(40, 2);
        let m = ViewportMoved {
            by_user: true,
            ..w.report(u64::MAX)
        };
        assert_eq!(w.send(&m), Reported::UserScroll(40));
        assert_eq!(w.top(0), (40, String::new()));
        w.places[1].jump(w.editor.buffer_mut(w.buffer).unwrap(), 41);
        assert_eq!(w.top(1), (40, String::new()));
    }

    #[test]
    fn a_jump_is_another_placement_and_ends_the_following() {
        let mut w = Windows::new(40, 1);
        w.places[0].jump(w.editor.buffer_mut(w.buffer).unwrap(), 20);
        w.render();
        let expected = Place {
            top_line: 20,
            placement: 1,
            following: false,
            report: 0,
        };
        assert_eq!(w.wire(0), expected);
    }

    #[test]
    fn a_request_moves_every_window_of_the_view_once() {
        let mut w = Windows::new(40, 2);
        w.move_caret(9);
        w.scroll(2);
        w.show_from(5);
        w.render();
        for window in 0..2 {
            let place = w.wire(window);
            assert_eq!((place.top_line, place.following), (5, true));
            assert_eq!(place.placement, 1);
        }
        w.scroll(20);
        w.render();
        assert_eq!((w.top(0).0, w.top(1).0), (20, 5));
        // The same line again is another request.
        w.show_from(5);
        w.render();
        assert_eq!((w.top(0).0, w.wire(1).placement), (5, 2));
    }

    #[test]
    fn a_requested_window_shows_the_caret_wherever_it_is() {
        for (caret, line, top) in [(20, 3, 11), (20, 0, 11), (20, 30, 20), (20, 99, 20)] {
            let mut w = Windows::new(40, 1);
            w.move_caret(caret);
            w.show_from(line);
            w.render();
            assert_eq!(w.top(0).0, top, "from {line}");
            assert!(w.wire(0).following);
        }
    }

    #[test]
    fn a_requested_line_is_the_same_after_an_edit() {
        let mut w = Windows::new(40, 1);
        w.move_caret(9);
        w.show_from(5);
        w.insert(w.elsewhere, 0, "one\ntwo\n");
        assert_eq!(w.top(0), (7, "line 5".into()));
        w.show_from(8);
        w.delete_lines(w.elsewhere, 7, 10);
        assert_eq!(w.top(0), (7, "line 8".into()));
    }

    /// It opens at the line it is given, which is where the window it joins is.
    #[test]
    fn a_window_opened_later_is_not_asked() {
        let mut w = Windows::new(40, 1);
        w.move_caret(9);
        w.show_from(5);
        w.render();
        w.scroll(2);
        for (asked, top) in [(false, 2), (true, 8)] {
            let (view, id, start) = (w.view, w.buffer, w.at_line(2));
            let (at, caret) = (w.at_line(9), start);
            if asked {
                w.show_from(8);
            }
            let seen = w.editor.view(view).unwrap().scroll_requests_taken();
            let place = WindowPlace::new(view, id, w.text(), caret, at, seen).unwrap();
            w.places.push(place);
            w.render();
            assert_eq!(w.top(w.places.len() - 1).0, top, "asked {asked}");
        }
    }

    #[test]
    fn a_window_follows_by_the_shortest_way() {
        let mut w = Windows::new(40, 1);
        // Down past the last row, up within the window, up above it.
        for (caret, top, placement) in [(9, 0, 0), (10, 1, 1), (3, 1, 1), (0, 0, 2)] {
            w.move_caret(caret);
            let place = w.wire(0);
            assert_eq!((place.top_line, place.placement), (top, placement));
        }
    }

    #[test]
    fn a_shrinking_window_that_follows_shows_the_caret() {
        let mut w = Windows::new(40, 1);
        w.move_caret(9);
        // No room for a line counts as room for one.
        for (rows, top) in [(4, 6), (1, 9), (0, 9)] {
            w.render_in(rows);
            assert_eq!(w.top(0).0, top, "{rows} rows");
        }
    }

    #[test]
    fn one_that_does_not_follow_stays() {
        let mut w = Windows::new(40, 1);
        w.move_caret(9);
        w.scroll(2);
        let before = w.wire(0);
        w.render_in(4);
        assert_eq!(w.wire(0), before);
    }

    #[test]
    fn five_lines_pasted_into_an_empty_buffer_are_all_shown() {
        for own in [true, false] {
            let mut w = Windows::new(0, 1);
            let through = if own { w.view } else { w.elsewhere };
            w.insert(through, 0, "1\n2\n3\n4\n5\n");
            assert_eq!(w.top(0), (0, "1".into()), "own {own}");
        }
    }

    #[test]
    fn lines_another_window_puts_at_the_very_top_of_the_file_are_shown() {
        let mut w = Windows::new(40, 1);
        w.move_caret(5);
        w.insert(w.elsewhere, 0, "one\ntwo\n");
        assert_eq!(w.top(0), (0, "one".into()));
        assert_eq!(w.wire(0).placement, 0);
    }

    #[test]
    fn lines_inserted_right_at_a_scrolled_top_go_above_it() {
        let mut w = Windows::new(40, 1);
        w.scroll(20);
        let top = w.at_line(20);
        w.insert(w.elsewhere, top, "one\ntwo\n");
        assert_eq!(w.top(0), (22, "line 20".into()));
        w.text().insert(0, "three\n").unwrap();
        w.render();
        assert_eq!(w.top(0), (23, "line 20".into()));
    }

    #[test]
    fn both_mirrors_of_the_typing_view_keep_their_top() {
        let mut w = Windows::new(40, 2);
        w.move_caret(20);
        for place in &mut w.places {
            place.jump(w.editor.buffer_mut(w.buffer).unwrap(), 20);
        }
        let caret = w.at_line(20);
        w.insert(w.view, caret, "one\n");
        assert_eq!(w.top(0), (20, "one".into()));
        assert_eq!(w.top(1), (20, "one".into()));
    }

    #[test]
    fn text_appended_below_a_scrolled_window_moves_nothing() {
        let mut w = Windows::new(40, 1);
        w.move_caret(40);
        w.scroll(12);
        let before = w.wire(0);
        for line in 0..500 {
            let end = w.text().len_bytes();
            w.text().insert(end, &format!("output {line}\n")).unwrap();
            w.render();
        }
        assert_eq!(w.wire(0), before);
        assert_eq!(w.top(0), (12, "line 12".into()));
        // A window at the end of the same output keeps up with it.
        w.move_caret(0);
        w.move_caret(540);
        let end = w.text().len_bytes();
        w.text().insert(end, "output 500\n").unwrap();
        w.render();
        assert_eq!(w.top(0).0, 541 + 1 - ROWS);
    }
}
