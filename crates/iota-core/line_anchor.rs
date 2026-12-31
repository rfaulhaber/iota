//! Line anchors: lines kept by identity as the buffer changes, for what is
//! attached to a whole line (docs/display.org DV-17).
//!
//! No pair of [marks](crate::mark) can hold a line: which of its text is still
//! the line's own depends on where newlines were typed and deleted, and that
//! is known only while each change is made. An anchor sits at its line's
//! start and is stepped through every change. Of a line that is split it keeps
//! the first part. It dies with its line: when the line is deleted together
//! with its newline, and when it is joined onto the text before it.
//!
//! A last line without a newline is held by its text. An empty last line has
//! nothing that could be deleted: its anchor dies when the line is joined onto
//! text, and when nothing is left in the buffer.
//!
//! Each [`Buffer`](crate::buffer::Buffer) owns one `LineAnchors` and steps it
//! on its single mutation path.

use std::ops::RangeInclusive;

use slotmap::{SlotMap, new_key_type};

use crate::textstore::TextStore;

new_key_type! {
    /// Stable identifier for an anchor within a buffer's [`LineAnchors`].
    pub struct LineAnchorId;
}

#[derive(Debug, Clone, Copy)]
struct LineAnchor {
    offset: usize,
    /// `offset` is yet to be moved by [`LineAnchors::shift`].
    behind: bool,
}

/// The line anchors of one buffer.
#[derive(Debug, Default)]
pub struct LineAnchors {
    anchors: SlotMap<LineAnchorId, LineAnchor>,
    /// Every anchor by offset. Lines never pass each other, so no change
    /// disturbs the order.
    order: Vec<LineAnchorId>,
    /// The anchors of `order` from here on are `behind`. A change moves this
    /// to where it is made and then adjusts `shift` alone, so changes near
    /// each other, and a batch that goes through the text in one direction,
    /// do not each visit every anchor after them.
    gap: usize,
    /// What to add to the offsets of anchors that are `behind`. It wraps:
    /// text may have been deleted.
    shift: usize,
}

impl LineAnchors {
    /// Anchor the lines starting at `offsets`.
    pub fn insert(&mut self, offsets: &[usize]) -> Vec<LineAnchorId> {
        self.move_gap(self.order.len());
        let sorted = offsets.is_sorted()
            && match (self.order.last(), offsets.first()) {
                (Some(&last), Some(&first)) => self.at(last) <= first,
                _ => true,
            };
        self.anchors.reserve(offsets.len());
        let ids: Vec<LineAnchorId> = offsets
            .iter()
            .map(|&offset| {
                self.anchors.insert(LineAnchor {
                    offset,
                    behind: false,
                })
            })
            .collect();
        self.order.extend(&ids);
        if !sorted {
            let anchors = &self.anchors;
            self.order
                .sort_by_key(|&id| anchors.get(id).map(|anchor| anchor.offset));
        }
        self.gap = self.order.len();
        ids
    }

    /// Free `ids`; those of dead anchors are passed over.
    pub fn remove(&mut self, ids: impl IntoIterator<Item = LineAnchorId>) {
        self.move_gap(self.order.len());
        for id in ids {
            self.anchors.remove(id);
        }
        let anchors = &self.anchors;
        self.order.retain(|&id| anchors.contains_key(id));
        self.gap = self.order.len();
    }

    /// Where the anchored line starts, or `None` once it is gone.
    pub fn offset(&self, id: LineAnchorId) -> Option<usize> {
        self.anchors.get(id).map(|anchor| {
            if anchor.behind {
                anchor.offset.wrapping_add(self.shift)
            } else {
                anchor.offset
            }
        })
    }

    /// The anchors at `offsets`, in order, each with its own.
    pub fn within(
        &self,
        offsets: RangeInclusive<usize>,
    ) -> impl Iterator<Item = (usize, LineAnchorId)> {
        let from = self.first(|offset| offset < *offsets.start());
        let to = self.first(|offset| offset <= *offsets.end());
        let found = self.order.get(from..to).unwrap_or_default();
        found.iter().map(|&id| (self.at(id), id))
    }

    pub fn len(&self) -> usize {
        self.order.len()
    }

    pub fn is_empty(&self) -> bool {
        self.order.is_empty()
    }

    /// Step the anchors across a deletion about to be made in `store`, which
    /// still holds the deleted text. [`after_delete`](Self::after_delete) has
    /// to follow it.
    pub fn before_delete(&mut self, store: &dyn TextStore, pos: usize, len: usize) {
        if self.is_empty() {
            return;
        }
        let end = pos + len;
        let first = self.first(|offset| offset < pos);
        let after = self.first(|offset| offset <= end);
        self.move_gap(after);
        if first == after {
            self.shift = self.shift.wrapping_sub(len);
            return;
        }

        // Every line that starts in the deleted text also ends in it, except
        // the one the deletion stops in. That one ends in it as well if it is
        // the last and its text is all deleted. An empty last line had none.
        let last = store.line_to_byte(store.byte_to_line(end));
        let ends = last < end && end == store.len_bytes();
        let survivors = if ends {
            after
        } else {
            self.first(|offset| offset < last).max(first)
        };
        self.shift = self.shift.wrapping_sub(len);
        for id in self.order.drain(first..survivors) {
            self.anchors.remove(id);
        }
        self.gap -= survivors - first;
        for &id in &self.order[first..self.gap] {
            if let Some(anchor) = self.anchors.get_mut(id) {
                anchor.offset = pos;
            }
        }
    }

    /// Drop the anchors whose line the deletion at `pos` joined onto the text
    /// before it, and those left in an empty buffer. `store` no longer holds
    /// the deleted text.
    pub fn after_delete(&mut self, store: &dyn TextStore, pos: usize) {
        if self.is_empty() {
            return;
        }
        let starts_line = store.line_to_byte(store.byte_to_line(pos)) == pos;
        if starts_line && store.len_bytes() > 0 {
            return;
        }
        let first = self.first(|offset| offset < pos);
        let after = self.first(|offset| offset <= pos);
        self.move_gap(after);
        for id in self.order.drain(first..after) {
            self.anchors.remove(id);
        }
        self.gap = first;
    }

    /// Step the anchors across `len` bytes just inserted at `pos` of `store`.
    pub fn after_insert(&mut self, store: &dyn TextStore, pos: usize, len: usize) {
        if self.is_empty() {
            return;
        }
        let first = self.first(|offset| offset < pos);
        let after = self.first(|offset| offset <= pos);
        self.move_gap(after);
        self.shift = self.shift.wrapping_add(len);
        if first == after {
            return;
        }
        // The insertion is exactly at the line's start.
        let end = pos + len;
        let start = if end == store.len_bytes() {
            // The empty last line: what arrives is what it was empty for. A
            // line feed can complete a CRLF first, and the line starts past it.
            let line = store.byte_to_line(pos);
            if store.line_to_byte(line) == pos {
                pos
            } else {
                store.line_to_byte(line + 1)
            }
        } else {
            // The line's own text is what comes after the insertion.
            store.line_to_byte(store.byte_to_line(end))
        };
        for &id in &self.order[first..after] {
            if let Some(anchor) = self.anchors.get_mut(id) {
                anchor.offset = start;
            }
        }
    }

    /// The offset of an anchor in `order`, which holds live ones only.
    fn at(&self, id: LineAnchorId) -> usize {
        self.offset(id).unwrap_or_default()
    }

    /// The index in `order` of the first anchor that is not `below`.
    fn first(&self, below: impl Fn(usize) -> bool) -> usize {
        self.order.partition_point(|&id| below(self.at(id)))
    }

    fn move_gap(&mut self, to: usize) {
        let (range, behind, by) = if to < self.gap {
            (to..self.gap, true, self.shift.wrapping_neg())
        } else {
            (self.gap..to, false, self.shift)
        };
        for &id in &self.order[range] {
            if let Some(anchor) = self.anchors.get_mut(id) {
                anchor.offset = anchor.offset.wrapping_add(by);
                anchor.behind = behind;
            }
        }
        self.gap = to;
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::buffer::Buffer;
    use crate::edit::EditOp;

    /// A text, a change to it, and the line each of its lines is on after.
    type Case<C> = (&'static str, C, &'static [Option<usize>]);

    /// Every line of `text` anchored.
    fn anchored(text: &str) -> (Buffer, Vec<LineAnchorId>) {
        let mut buffer = Buffer::from(text);
        let lines: Vec<usize> = (0..buffer.len_lines()).collect();
        let ids = buffer.create_line_anchors(&lines).unwrap();
        (buffer, ids)
    }

    /// The line each of `ids` is on.
    fn lines(buffer: &Buffer, ids: &[LineAnchorId]) -> Vec<Option<usize>> {
        let line = |offset| buffer.byte_to_line(offset).unwrap();
        ids.iter()
            .map(|&id| buffer.line_anchor(id).map(line))
            .collect()
    }

    #[test]
    fn a_deletion_drops_the_lines_it_takes_whole_or_joins() {
        let cases: [Case<(usize, usize)>; 19] = [
            // A line with its newline, two, and the text before the newline.
            ("a\nb\nc\n", (2, 4), &[Some(0), None, Some(1), Some(2)]),
            ("a\nb\nc\n", (0, 4), &[None, None, Some(0), Some(1)]),
            ("a\nb\nc", (2, 3), &[Some(0), Some(1), Some(2)]),
            // A line's newline: the line below joins it.
            ("a\nb\nc", (1, 2), &[Some(0), None, Some(1)]),
            // The start of a line, from its own and from another's.
            ("ab\ncd\nef", (0, 1), &[Some(0), Some(1), Some(2)]),
            ("ab\ncd\nef", (0, 4), &[None, Some(0), Some(1)]),
            ("ab\ncd\nef", (1, 4), &[Some(0), None, Some(1)]),
            // An empty line leaves the one below it whole.
            ("\nb", (0, 1), &[None, Some(0)]),
            // The last line's text, and part of it.
            ("a\nbc", (2, 4), &[Some(0), None]),
            ("a\nbc", (2, 3), &[Some(0), Some(1)]),
            // An empty last line is joined onto text like any other, and
            // stays when the lines above it go, but not in an empty buffer.
            ("a\n", (1, 2), &[Some(0), None]),
            ("a\n\n", (1, 3), &[Some(0), None, None]),
            ("a\nb\n", (2, 4), &[Some(0), None, Some(1)]),
            ("a\n", (0, 2), &[None, None]),
            ("a\nb\n", (2, 3), &[Some(0), Some(1), Some(2)]),
            // Half of a CRLF ends the line as well as all of it.
            ("a\r\nb", (2, 3), &[Some(0), Some(1)]),
            ("a\r\n", (2, 3), &[Some(0), Some(1)]),
            ("a\r\nb", (1, 3), &[Some(0), None]),
            // What is left of the line is the end of the CRLF before it.
            ("a\rb\nc", (2, 3), &[Some(0), None, Some(1)]),
        ];
        for (text, (from, to), expected) in cases {
            let (mut buffer, ids) = anchored(text);
            buffer.delete(from, to).unwrap();
            assert_eq!(lines(&buffer, &ids), expected, "{text:?} {from}..{to}");
            let alive = expected.iter().flatten().count();
            assert_eq!(buffer.line_anchor_count(), alive, "{text:?} {from}..{to}");
        }
    }

    #[test]
    fn an_insertion_moves_a_line_with_its_text() {
        let cases: [Case<(usize, &str)>; 13] = [
            ("a\nb\n", (0, "x\n"), &[Some(1), Some(2), Some(3)]),
            ("a\nb\n", (2, "x"), &[Some(0), Some(1), Some(2)]),
            ("a\nb\n", (2, "x\n"), &[Some(0), Some(2), Some(3)]),
            ("a\nb\n", (2, "x\ny"), &[Some(0), Some(2), Some(3)]),
            // An empty line's text is its newline.
            ("a\n\nb", (2, "x\n"), &[Some(0), Some(2), Some(3)]),
            // Splitting a line leaves the first part anchored.
            ("ab\nc", (1, "\n"), &[Some(0), Some(2)]),
            ("a\nb", (1, "\nx"), &[Some(0), Some(2)]),
            ("a\nb", (3, "\n"), &[Some(0), Some(1)]),
            // The empty last line is where the text arrives.
            ("a\n", (2, "x"), &[Some(0), Some(1)]),
            ("a\n", (2, "x\ny"), &[Some(0), Some(1)]),
            // A line feed completes the CRLF before it.
            ("a\rb", (2, "\n"), &[Some(0), Some(1)]),
            ("a\r", (2, "\n"), &[Some(0), Some(1)]),
            ("a\r", (2, "\nx\n"), &[Some(0), Some(1)]),
        ];
        for (text, (at, inserted), expected) in cases {
            let (mut buffer, ids) = anchored(text);
            buffer.insert(at, inserted).unwrap();
            assert_eq!(lines(&buffer, &ids), expected, "{text:?} {inserted:?} {at}");
        }
    }

    #[test]
    fn anchors_are_made_all_or_none_and_freed_by_id() {
        let mut buffer = Buffer::from("a\nb\nc\n");
        assert!(buffer.create_line_anchors(&[0, 4]).is_err());
        assert_eq!(buffer.line_anchor_count(), 0);
        // In any order, and more than one on a line.
        let ids = buffer.create_line_anchors(&[2, 0, 2]).unwrap();
        let more = buffer.create_line_anchors(&[1, 3]).unwrap();
        buffer.insert(0, "x\n").unwrap();
        assert_eq!(lines(&buffer, &ids), [Some(3), Some(1), Some(3)]);
        assert_eq!(lines(&buffer, &more), [Some(2), Some(4)]);
        let found: Vec<usize> = buffer.line_anchors_within(4..=6).map(|a| a.0).collect();
        assert_eq!(found, [4, 6, 6]);
        buffer.delete(2, 4).unwrap();
        buffer.remove_line_anchors(ids.iter().copied());
        assert_eq!(lines(&buffer, &ids), [None, None, None]);
        assert_eq!(lines(&buffer, &more), [Some(1), Some(3)]);
        assert_eq!(buffer.line_anchor_count(), 2);
    }

    /// Whatever is edited, an anchor is at a line's start, the order holds,
    /// and where `gap` was left by earlier changes makes no difference.
    #[test]
    fn anchors_stay_on_line_starts_under_random_edits() {
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = |bound: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state % bound as u64) as usize
        };
        for round in 0..400 {
            let (mut buffer, _) = anchored(["a\nb\r\nc\rd\n\ne", "\r\n\n\r", "a\nb\n"][next(3)]);
            for step in 0..60 {
                let context = format!("round {round} step {step}");
                let len = buffer.len_bytes();
                let from = next(len + 1);
                let to = (from + next(6)).min(len);
                let insert = EditOp::Insert {
                    at: from,
                    text: ["\n", "\r", "\r\n", "x", "a\nb", "x\r"][next(6)].into(),
                };
                let delete = EditOp::Delete { range: from..to };
                // The same change, from anchors that saw no other.
                let mut fresh = LineAnchors::default();
                let offsets: Vec<usize> =
                    buffer.line_anchors_within(0..=len).map(|a| a.0).collect();
                fresh.insert(&offsets);
                let before = buffer.snapshot_store();
                match next(5) {
                    0 | 1 => {
                        buffer.apply(&[insert]).unwrap();
                        let len = buffer.len_bytes() - len;
                        fresh.after_insert(buffer.store(), from, len);
                    }
                    2 | 3 if from < to => {
                        buffer.apply(&[delete]).unwrap();
                        fresh.before_delete(&*before, from, to - from);
                        fresh.after_delete(buffer.store(), from);
                    }
                    _ => {
                        let line = next(buffer.len_lines());
                        buffer.create_line_anchors(&[line]).unwrap();
                        let at = buffer.line_to_byte(line).unwrap();
                        fresh.insert(&[at]);
                    }
                }
                let end = buffer.len_bytes();
                let held: Vec<usize> = buffer.line_anchors_within(0..=end).map(|a| a.0).collect();
                let expected: Vec<usize> = fresh.within(0..=end).map(|a| a.0).collect();
                assert_eq!(held, expected, "{context}");
                assert_eq!(held.len(), buffer.line_anchor_count(), "{context}");
                assert!(held.is_sorted(), "{context}");
                for at in held {
                    let line = buffer.byte_to_line(at).unwrap();
                    assert_eq!(buffer.line_to_byte(line).unwrap(), at, "{context}");
                }
            }
        }
    }
}
