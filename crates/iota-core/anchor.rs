//! Scroll anchors: where each view's top line starts, kept on that line as
//! the buffer changes (DESIGN §3.1).
//!
//! An anchor is not a [mark](crate::mark), because a top *line* and a caret
//! want different things of the same edit. A caret at a line's start rides
//! past a newline typed there; the top line of the window doing the typing
//! stays, and only other windows follow their text. And where a mark inside
//! replaced text collapses to one end of the replacement, which for a reload
//! or a whole-document format is an end of the file, an anchor keeps its line
//! number within the replaced lines.
//!
//! Each [`Buffer`](crate::buffer::Buffer) owns one `ScrollAnchors` and steps
//! it through every change on its single mutation path; a
//! [`View`](crate::view::View) holds the id of its own and frees it when it
//! closes, and so does each window that shows the view at a place of its own.

use slotmap::{SlotMap, new_key_type};

use crate::textstore::TextStore;
use crate::view::ViewId;

new_key_type! {
    /// Stable identifier for an anchor within a buffer's [`ScrollAnchors`].
    pub struct AnchorId;
}

/// What the last deletion to reach the anchor took, so the text that takes its
/// place — a replacement, or an undo — can put the anchor back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Cut {
    /// Lines between the start of the deleted text and the anchor, or `None` if
    /// the text ended there and the anchor's own line is still in place.
    lines: Option<usize>,
    /// Bytes and line breaks deleted. An undo or redo that inserts as much at
    /// the same place is the deletion taken back.
    len: usize,
    breaks: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Anchor {
    /// The view whose top line this is.
    view: ViewId,
    /// A line start, except where a deletion joined the anchored line onto
    /// the one before it: there it stays at the join, which is where an undo
    /// splits the two again.
    offset: usize,
    cut: Option<Cut>,
}

/// The scroll anchors of one buffer's views.
#[derive(Debug, Default)]
pub struct ScrollAnchors {
    anchors: SlotMap<AnchorId, Anchor>,
    /// The view making the current edit, if a view is. All its anchors count
    /// as acting: windows that mirror a view are typed in alike.
    acting: Option<ViewId>,
    /// Whether the changes are an undo or a redo. Only then can an insertion be
    /// a deletion taken back: what is typed later can have the size of one too.
    replaying: bool,
}

impl ScrollAnchors {
    pub fn insert(&mut self, view: ViewId, offset: usize) -> AnchorId {
        self.anchors.insert(Anchor {
            view,
            offset,
            cut: None,
        })
    }

    pub fn remove(&mut self, id: AnchorId) {
        self.anchors.remove(id);
    }

    pub fn offset(&self, id: AnchorId) -> Option<usize> {
        self.anchors.get(id).map(|anchor| anchor.offset)
    }

    pub fn set_offset(&mut self, id: AnchorId, offset: usize) {
        if let Some(anchor) = self.anchors.get_mut(id) {
            anchor.offset = offset;
            anchor.cut = None;
        }
    }

    pub fn set_acting(&mut self, view: Option<ViewId>) {
        self.acting = view;
    }

    pub fn set_replaying(&mut self, replaying: bool) {
        self.replaying = replaying;
    }

    pub fn len(&self) -> usize {
        self.anchors.len()
    }

    pub fn is_empty(&self) -> bool {
        self.anchors.is_empty()
    }

    /// Step the anchors across a deletion about to be made in `store`, which
    /// still holds the deleted text.
    pub fn before_delete(&mut self, store: &dyn TextStore, pos: usize, len: usize) {
        let end = pos + len;
        for anchor in self.anchors.values_mut() {
            let offset = anchor.offset;
            if offset < pos {
                continue;
            }
            if offset > end {
                anchor.offset = offset - len;
                continue;
            }
            let first = store.byte_to_line(pos);
            anchor.offset = pos;
            anchor.cut = Some(Cut {
                lines: (offset < end).then(|| store.byte_to_line(offset) - first),
                len,
                breaks: store.byte_to_line(end) - first,
            });
        }
    }

    /// Step the anchors across `len` bytes just inserted at `pos` of `store`.
    ///
    /// `replacing` says that the change before this one, in the same batch,
    /// was a deletion at `pos`: the two are one replacement.
    pub fn after_insert(&mut self, store: &dyn TextStore, pos: usize, len: usize, replacing: bool) {
        let end = pos + len;
        for anchor in self.anchors.values_mut() {
            if anchor.offset < pos {
                continue;
            }
            if anchor.offset > pos {
                anchor.offset += len;
                continue;
            }
            // The insertion is exactly at the anchor.
            let (first, last) = (store.byte_to_line(pos), store.byte_to_line(end));
            if let Some(cut) = anchor.cut.take() {
                let undone = self.replaying && cut.len == len && cut.breaks == last - first;
                let back = match cut.lines {
                    Some(lines) if replacing || undone => {
                        Some(store.line_to_byte((first + lines).min(last)))
                    }
                    None if undone && !replacing => Some(end),
                    _ => None,
                };
                if let Some(offset) = back {
                    anchor.offset = offset;
                    continue;
                }
            }
            // Text put above the top line, which starts wherever its own text
            // went: by another window, or as the replacement of what ended
            // there. The exceptions are the window doing the typing, whose top
            // line stays where it is, and the two ends of the buffer: at its
            // end the top line has no text to keep and what arrives is what it
            // was empty for, and a window at the very top shows the top.
            let inside = pos > 0 && end < store.len_bytes();
            let above = replacing || (self.acting != Some(anchor.view) && inside);
            if above {
                let at_start = store.line_to_byte(first) == pos;
                anchor.offset = if at_start {
                    store.line_to_byte(last)
                } else {
                    end
                };
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use crate::buffer::BufferId;
    use crate::edit::EditOp;
    use crate::editor::Editor;
    use crate::view::ViewId;

    /// Two views on ten numbered lines, the second scrolled to line `top`.
    fn two_windows(top: usize) -> (Editor, BufferId, ViewId, ViewId) {
        let text: String = (0..10).map(|i| format!("line {i}\n")).collect();
        let mut ed = Editor::new();
        let b = ed.create_buffer_from_text(&text);
        let typing = ed.open_view(b).unwrap();
        let watching = ed.open_view(b).unwrap();
        scroll_to(&mut ed, watching, top);
        (ed, b, typing, watching)
    }

    fn scroll_to(ed: &mut Editor, view: ViewId, line: usize) {
        let (view, buffer) = ed.view_and_buffer_mut(view).unwrap();
        let offset = buffer.line_to_byte(line).unwrap();
        let rows = view.viewport_height();
        view.set_visible(buffer, offset, rows, false);
    }

    /// The text of the view's top line, and its number.
    fn top(ed: &Editor, view: ViewId) -> (String, usize) {
        let view = ed.view(view).unwrap();
        let buffer = ed.buffer(view.buffer_id()).unwrap();
        let line = buffer.byte_to_line(view.scroll_top(buffer)).unwrap();
        (buffer.line(line).unwrap().trim_end().to_owned(), line)
    }

    fn at_line(ed: &Editor, buffer: BufferId, line: usize) -> usize {
        ed.buffer(buffer).unwrap().line_to_byte(line).unwrap()
    }

    fn insert(at: usize, text: &str) -> EditOp {
        EditOp::Insert {
            at,
            text: text.to_owned(),
        }
    }

    fn delete(from: usize, to: usize) -> EditOp {
        EditOp::Delete { range: from..to }
    }

    #[test]
    fn an_edit_above_keeps_the_text_at_the_top() {
        let (mut ed, b, typing, watching) = two_windows(5);
        ed.edit(typing, &[insert(0, "one\ntwo\n")]).unwrap();
        assert_eq!(top(&ed, watching), ("line 5".into(), 7));
        let (from, to) = (at_line(&ed, b, 0), at_line(&ed, b, 4));
        ed.edit(typing, &[delete(from, to)]).unwrap();
        assert_eq!(top(&ed, watching), ("line 5".into(), 3));
        ed.undo(typing).unwrap();
        ed.undo(typing).unwrap();
        assert_eq!(top(&ed, watching), ("line 5".into(), 5));
    }

    #[test]
    fn an_edit_at_or_below_the_top_line_does_not_scroll() {
        let (mut ed, b, typing, watching) = two_windows(5);
        let start = at_line(&ed, b, 5);
        ed.edit(typing, &[insert(start, "abc")]).unwrap();
        assert_eq!(top(&ed, watching), ("abcline 5".into(), 5));
        // Splitting the line past its start leaves its first half on top.
        ed.edit(typing, &[insert(start + 3, "\n")]).unwrap();
        assert_eq!(top(&ed, watching), ("abc".into(), 5));
        ed.edit(typing, &[insert(start + 4, "x\ny\n")]).unwrap();
        assert_eq!(top(&ed, watching), ("abc".into(), 5));
    }

    #[test]
    fn a_line_opened_on_the_top_line_goes_above_it_for_the_other_window_only() {
        for text in ["\n", "new\n", "new\nhalf "] {
            let (mut ed, b, typing, watching) = two_windows(5);
            scroll_to(&mut ed, typing, 5);
            let start = at_line(&ed, b, 5);
            ed.edit(typing, &[insert(start, text)]).unwrap();
            assert!(top(&ed, watching).0.ends_with("line 5"), "{text:?}");
            assert_eq!(top(&ed, watching).1, 6, "{text:?}");
            assert_eq!(top(&ed, typing).1, 5, "{text:?}: typed there");
            ed.undo(typing).unwrap();
            assert_eq!(top(&ed, watching), ("line 5".into(), 5), "{text:?}");
            assert_eq!(top(&ed, typing), ("line 5".into(), 5), "{text:?}");
        }
    }

    #[test]
    fn deleting_the_top_line_and_undoing_it_returns_the_window() {
        // The first case deletes lines 3 to 7, around the top line. The second
        // deletes only line 5, the top line itself.
        for (first, after, left) in [(3, 8, "line 8"), (5, 6, "line 6")] {
            let (mut ed, b, typing, watching) = two_windows(5);
            let (from, to) = (at_line(&ed, b, first), at_line(&ed, b, after));
            ed.edit(typing, &[delete(from, to)]).unwrap();
            assert_eq!(top(&ed, watching), (left.into(), first));
            ed.undo(typing).unwrap();
            assert_eq!(top(&ed, watching), ("line 5".into(), 5));
            ed.redo(typing).unwrap();
            assert_eq!(top(&ed, watching), (left.into(), first));
            ed.undo(typing).unwrap();
            assert_eq!(top(&ed, watching), ("line 5".into(), 5));
        }
    }

    #[test]
    fn undoing_a_deletion_that_ended_at_the_top_line_returns_the_window() {
        // Up to the top line from the start of the text, and from further down.
        for first in [0, 3] {
            let (mut ed, b, typing, watching) = two_windows(5);
            scroll_to(&mut ed, typing, 5);
            let (from, to) = (at_line(&ed, b, first), at_line(&ed, b, 5));
            for _ in 0..2 {
                ed.edit(typing, &[delete(from, to)]).unwrap();
                assert_eq!(top(&ed, watching), ("line 5".into(), first));
                assert_eq!(top(&ed, typing), ("line 5".into(), first));
                ed.undo(typing).unwrap();
                assert_eq!(top(&ed, watching), ("line 5".into(), 5));
                assert_eq!(top(&ed, typing), ("line 5".into(), 5));
            }
        }
    }

    #[test]
    fn other_text_where_the_lines_above_were_deleted_is_not_an_undo() {
        let (mut ed, b, typing, watching) = two_windows(5);
        let end = at_line(&ed, b, 5);
        ed.edit(typing, &[delete(0, end)]).unwrap();
        ed.edit(typing, &[insert(0, "head\n")]).unwrap();
        assert_eq!(top(&ed, watching), ("head".into(), 0));
        // Nor does what was deleted before it count any longer.
        ed.undo(typing).unwrap();
        assert_eq!(top(&ed, watching), ("line 5".into(), 0));
    }

    #[test]
    fn a_line_typed_long_after_one_like_it_was_deleted_is_not_an_undo() {
        let (mut ed, b, typing, watching) = two_windows(5);
        let start = at_line(&ed, b, 5);
        ed.edit(typing, &[insert(start, "\n")]).unwrap();
        scroll_to(&mut ed, typing, 6);
        scroll_to(&mut ed, watching, 6);
        ed.edit(typing, &[delete(start, start + 1)]).unwrap();
        for view in [typing, watching] {
            assert_eq!(top(&ed, view), ("line 5".into(), 5));
        }
        // The same bytes at the same place: a new line, where it is typed.
        ed.edit(typing, &[insert(start, "\n")]).unwrap();
        assert_eq!(top(&ed, typing), (String::new(), 5));
        assert_eq!(top(&ed, watching), ("line 5".into(), 6));
    }

    #[test]
    fn a_line_put_where_the_top_one_was_deleted_goes_above() {
        // Deletes one byte and inserts one byte, which must not count as an
        // undo of the deletion.
        let (mut ed, b, typing, watching) = two_windows(5);
        let start = at_line(&ed, b, 5);
        ed.edit(typing, &[delete(start, start + 1)]).unwrap();
        ed.edit(typing, &[insert(start, "\n")]).unwrap();
        assert_eq!(top(&ed, watching), ("ine 5".into(), 6));
    }

    #[test]
    fn joining_the_top_line_and_undoing_it_returns_the_window() {
        let (mut ed, b, typing, watching) = two_windows(5);
        let start = at_line(&ed, b, 5);
        ed.edit(typing, &[delete(start - 1, start)]).unwrap();
        assert_eq!(top(&ed, watching), ("line 4line 5".into(), 4));
        ed.undo(typing).unwrap();
        assert_eq!(top(&ed, watching), ("line 5".into(), 5));
    }

    #[test]
    fn replaced_text_keeps_the_line_number() {
        // A reload or a whole-document format, by no window in particular.
        let (mut ed, b, typing, watching) = two_windows(5);
        let len = ed.buffer(b).unwrap().len_bytes();
        let text: String = (0..10).map(|i| format!("    row {i}\n")).collect();
        ed.transact_buffer(b, |buffer| {
            buffer.apply(&[delete(0, len), insert(0, &text)])?;
            Ok(())
        })
        .unwrap();
        assert_eq!(top(&ed, watching), ("    row 5".into(), 5));
        ed.undo(typing).unwrap();
        assert_eq!(top(&ed, watching), ("line 5".into(), 5));

        // Shorter text leaves the window on its last line.
        let len = ed.buffer(b).unwrap().len_bytes();
        ed.transact_buffer(b, |buffer| {
            buffer.apply(&[delete(0, len), insert(0, "a\nb")])?;
            Ok(())
        })
        .unwrap();
        assert_eq!(top(&ed, watching), ("b".into(), 1));
    }

    #[test]
    fn replacing_the_line_above_keeps_the_top_line() {
        let (mut ed, b, typing, watching) = two_windows(5);
        scroll_to(&mut ed, typing, 5);
        let (from, to) = (at_line(&ed, b, 4), at_line(&ed, b, 5));
        ed.edit(typing, &[delete(from, to), insert(from, "p\nq\n")])
            .unwrap();
        assert_eq!(top(&ed, watching), ("line 5".into(), 6));
        assert_eq!(top(&ed, typing), ("line 5".into(), 6));
    }

    #[test]
    fn text_appended_at_the_top_line_of_an_empty_tail_shows() {
        // A results buffer filled after its window opened.
        let mut ed = Editor::new();
        let b = ed.create_buffer_from_text("");
        let v = ed.open_view(b).unwrap();
        ed.buffer_mut(b).unwrap().insert(0, "head\nrow\n").unwrap();
        assert_eq!(top(&ed, v), ("head".into(), 0));
    }

    #[test]
    fn text_put_at_the_very_top_shows() {
        let (mut ed, _, typing, watching) = two_windows(0);
        ed.edit(typing, &[insert(0, "head\n")]).unwrap();
        assert_eq!(top(&ed, watching), ("head".into(), 0));

        // Replacing the lines above the top one still leaves it on top.
        let (mut ed, b, typing, watching) = two_windows(5);
        let end = at_line(&ed, b, 5);
        ed.edit(typing, &[delete(0, end), insert(0, "head\n")])
            .unwrap();
        assert_eq!(top(&ed, watching), ("line 5".into(), 1));
    }

    #[test]
    fn every_anchor_of_the_typing_view_stays() {
        let (mut ed, b, typing, watching) = two_windows(5);
        let start = at_line(&ed, b, 5);
        let buffer = ed.buffer_mut(b).unwrap();
        let [mirror, other] = [typing, watching].map(|view| {
            let anchor = buffer.create_scroll_anchor(view);
            buffer.set_scroll_anchor(anchor, start);
            anchor
        });
        ed.edit(typing, &[insert(start, "new\n")]).unwrap();
        let buffer = ed.buffer(b).unwrap();
        assert_eq!(buffer.scroll_anchor(mirror), Some(start));
        assert_eq!(buffer.scroll_anchor(other), Some(start + 4));
    }

    #[test]
    fn a_failed_edit_leaves_no_window_acting() {
        let (mut ed, b, typing, watching) = two_windows(5);
        scroll_to(&mut ed, typing, 5);
        assert!(ed.edit(typing, &[insert(10_000, "x")]).is_err());
        let start = at_line(&ed, b, 5);
        ed.edit(watching, &[insert(start, "new\n")]).unwrap();
        assert_eq!(top(&ed, typing), ("line 5".into(), 6));
    }

    #[test]
    fn anchors_live_and_die_with_their_views() {
        let (mut ed, b, typing, watching) = two_windows(5);
        // For what is on screen, for what a command asks to be there, and for
        // what will be.
        assert_eq!(ed.buffer(b).unwrap().scroll_anchor_count(), 6);
        ed.close_view(watching).unwrap();
        assert_eq!(ed.buffer(b).unwrap().scroll_anchor_count(), 3);
        ed.close_view(typing).unwrap();
        assert_eq!(ed.buffer(b).unwrap().scroll_anchor_count(), 0);
    }

    /// Whatever is edited, undone and redone, an anchor is a usable position.
    #[test]
    fn anchors_stay_valid_under_random_edits() {
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = |bound: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state % bound as u64) as usize
        };
        for round in 0..300 {
            let (mut ed, b, typing, watching) = two_windows(next(10));
            for step in 0..40 {
                let len = ed.buffer(b).unwrap().len_bytes();
                let from = next(len + 1);
                let to = (from + next(20)).min(len);
                let text = ["\n", "é\r\n", "word", "\r", "a\nb\n"][next(5)];
                let view = [typing, watching][next(2)];
                let snap = |ed: &Editor, at: usize| {
                    ed.buffer(b)
                        .unwrap()
                        .snap_to_boundary(at, crate::unit::TextUnit::Char)
                };
                let (from, to) = (snap(&ed, from), snap(&ed, to));
                match next(6) {
                    0 | 1 => ed.edit(view, &[insert(from, text)]).unwrap(),
                    2 => ed.edit(view, &[delete(from, to)]).unwrap(),
                    3 => ed
                        .edit(view, &[delete(from, to), insert(from, text)])
                        .unwrap(),
                    4 => drop(ed.undo(view).unwrap()),
                    _ => drop(ed.redo(view).unwrap()),
                }
                let buffer = ed.buffer(b).unwrap();
                for view in [typing, watching] {
                    let at = ed.view(view).unwrap().scroll_top(buffer);
                    assert!(at <= buffer.len_bytes(), "round {round} step {step}");
                    assert!(buffer.is_char_boundary(at), "round {round} step {step}");
                }
            }
        }
    }
}
