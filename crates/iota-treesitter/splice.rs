//! An edit batch composed into one coordinate frame.
//!
//! The syntax log describes each edit in the frame its predecessors left
//! behind, so an edit's offsets cannot be compared with a position taken
//! before the batch: a replace-all is recorded last match first, and every
//! record after the first is expressed in a buffer that has already changed.
//! [`Splice`] folds the batch into disjoint, ascending spans, each recording
//! its position both before and after the whole batch. Everything that has to
//! be compared with an edit or carried across the batch goes through it.

use iota_core::syntax::{EditPoint, SyntaxEdit};
use tree_sitter::{InputEdit, Point, Range};

/// A byte offset and the row/column it falls on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Pos {
    byte: usize,
    point: Point,
}

impl Pos {
    fn new(byte: usize, at: EditPoint) -> Self {
        Self {
            byte,
            point: Point {
                row: at.row,
                column: at.col,
            },
        }
    }

    /// Where this position ends up when the text ending at `from` is replaced
    /// by text ending at `to`. This is the delta `Tree::edit` applies to nodes
    /// past an edit. Only meaningful at or past `from`. Saturating, because the
    /// buffer's line model and the edit log's can disagree about a lone
    /// carriage return, and a wrong column must not become a panic.
    fn carry(self, from: Pos, to: Pos) -> Pos {
        let point = if self.point.row == from.point.row {
            Point {
                row: to.point.row,
                column: (self.point.column + to.point.column).saturating_sub(from.point.column),
            }
        } else {
            Point {
                row: (self.point.row + to.point.row).saturating_sub(from.point.row),
                column: self.point.column,
            }
        };
        Pos {
            byte: (self.byte + to.byte).saturating_sub(from.byte),
            point,
        }
    }
}

/// One replaced stretch, in the frame before the batch and the one after it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Span {
    old_start: Pos,
    old_end: Pos,
    new_start: Pos,
    new_end: Pos,
}

impl Span {
    /// The edit that replaces this span alone, in a text where nothing before
    /// it has changed yet. Applying a batch's spans last to first therefore
    /// needs no further adjustment.
    fn input_edit(&self) -> InputEdit {
        replacement(
            self.old_start,
            self.old_end,
            self.new_end.carry(self.new_start, self.old_start),
        )
    }
}

fn replacement(start: Pos, old_end: Pos, new_end: Pos) -> InputEdit {
    InputEdit {
        start_byte: start.byte,
        old_end_byte: old_end.byte,
        new_end_byte: new_end.byte,
        start_position: start.point,
        old_end_position: old_end.point,
        new_end_position: new_end.point,
    }
}

/// What a batch did to one range: see [`Splice::carry_range`].
pub(crate) struct Carried {
    pub(crate) range: Range,
    /// The edits that bring a tree parsed over the range into the new frame,
    /// in the order to apply them.
    pub(crate) edits: Vec<InputEdit>,
    /// Whether any edit reached inside the range, so its text differs.
    pub(crate) touched: bool,
}

/// A batch of edits as disjoint spans, ascending in both frames.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Splice {
    spans: Vec<Span>,
}

impl Splice {
    /// Compose `edits`, given in application order.
    pub(crate) fn compose(edits: &[SyntaxEdit]) -> Self {
        let mut splice = Self::default();
        for edit in edits {
            splice.push(edit);
        }
        splice
    }

    /// Fold in one more edit, expressed in the frame the earlier ones left.
    /// Spans it touches merge with it.
    fn push(&mut self, edit: &SyntaxEdit) {
        let start = Pos::new(edit.start_byte, edit.start_point);
        let old_end = Pos::new(edit.old_end_byte, edit.old_end_point);
        let new_end = Pos::new(edit.new_end_byte, edit.new_end_point);

        let first = self
            .spans
            .partition_point(|span| span.new_end.byte < start.byte);
        let last =
            first + self.spans[first..].partition_point(|span| span.new_start.byte <= old_end.byte);
        // Text between spans is untouched, so a position there maps back
        // through the span before it.
        let back = |at: Pos, before: Option<&Span>| match before {
            Some(span) => at.carry(span.new_end, span.old_end),
            None => at,
        };
        let before = first.checked_sub(1).and_then(|index| self.spans.get(index));
        let group = &self.spans[first..last];
        let (merged_old_start, merged_new_start) = match group.first() {
            Some(span) if span.new_start.byte <= start.byte => (span.old_start, span.new_start),
            _ => (back(start, before), start),
        };
        let (merged_old_end, merged_new_end) = match group.last() {
            Some(span) if span.new_end.byte >= old_end.byte => {
                (span.old_end, span.new_end.carry(old_end, new_end))
            }
            reached => (back(old_end, reached.or(before)), new_end),
        };
        for span in &mut self.spans[last..] {
            span.new_start = span.new_start.carry(old_end, new_end);
            span.new_end = span.new_end.carry(old_end, new_end);
        }
        self.spans.splice(
            first..last,
            [Span {
                old_start: merged_old_start,
                old_end: merged_old_end,
                new_start: merged_new_start,
                new_end: merged_new_end,
            }],
        );
    }

    /// The stretches of new text, in the frame after the batch. A deletion is
    /// an empty range where the text used to be.
    pub(crate) fn new_ranges(&self) -> impl Iterator<Item = Range> + '_ {
        self.spans
            .iter()
            .map(|span| range(span.new_start, span.new_end))
    }

    /// The first byte the batch changed, in the frame before it.
    pub(crate) fn first_byte(&self) -> Option<usize> {
        self.spans.first().map(|span| span.old_start.byte)
    }

    /// Whether the whole batch lies before `byte`, without touching it.
    pub(crate) fn is_before(&self, byte: usize) -> bool {
        self.spans
            .last()
            .is_none_or(|span| span.old_end.byte < byte)
    }

    /// The batch as one edit, for a tree that lies wholly after it.
    pub(crate) fn whole(&self) -> Option<InputEdit> {
        let (head, tail) = (self.spans.first()?, self.spans.last()?);
        Some(replacement(head.old_start, tail.old_end, tail.new_end))
    }

    /// Carry a range the batch [is before](Self::is_before).
    pub(crate) fn shift(&self, at: Range) -> Range {
        let (start, end) = ends(at);
        let count = self.spans.len();
        range(self.past(start, count), self.past(end, count))
    }

    /// Carry a region's range across the batch. Text inserted exactly at a
    /// boundary stays outside; a boundary inside replaced text moves to the
    /// edge of what survived.
    pub(crate) fn carry_range(&self, at: Range) -> Carried {
        let (start, end) = ends(at);
        let first = self
            .spans
            .partition_point(|span| span.old_end.byte <= start.byte);
        let last =
            first + self.spans[first..].partition_point(|span| span.old_start.byte < end.byte);
        let inside = &self.spans[first..last];

        let new_start = match inside.first() {
            Some(span) if span.old_start.byte < start.byte => span.new_end,
            _ => self.past(start, first),
        };
        let new_end = match inside.last() {
            Some(span) if span.old_end.byte > end.byte => {
                if span.new_start.byte > new_start.byte {
                    span.new_start
                } else {
                    new_start
                }
            }
            _ => self.past(end, last),
        };

        let mut edits: Vec<InputEdit> = inside.iter().rev().map(Span::input_edit).collect();
        // Everything before the range moves it by one combined delta, so one
        // edit stands in for all of it.
        if let (Some(head), Some(tail)) = (self.spans.first(), self.spans[..first].last()) {
            edits.push(replacement(head.old_start, tail.old_end, tail.new_end));
        }
        Carried {
            range: range(new_start, new_end),
            edits,
            touched: !inside.is_empty(),
        }
    }

    /// Carry a range that must keep covering whatever it covered, growing over
    /// any replaced text it meets, boundaries included.
    pub(crate) fn carry_window(&self, at: Range) -> Range {
        let (start, end) = ends(at);
        let first = self
            .spans
            .partition_point(|span| span.old_end.byte < start.byte);
        let last =
            first + self.spans[first..].partition_point(|span| span.old_start.byte <= end.byte);
        let met = &self.spans[first..last];
        let new_start = match met.first() {
            Some(span) if span.old_start.byte <= start.byte => span.new_start,
            _ => self.past(start, first),
        };
        let new_end = match met.last() {
            Some(span) if span.old_end.byte >= end.byte => span.new_end,
            _ => self.past(end, last),
        };
        range(new_start, new_end)
    }

    /// The new position of `at`, which lies past the first `count` spans and
    /// before the rest.
    fn past(&self, at: Pos, count: usize) -> Pos {
        match self.spans[..count].last() {
            Some(span) => at.carry(span.old_end, span.new_end),
            None => at,
        }
    }
}

fn ends(range: Range) -> (Pos, Pos) {
    (
        Pos {
            byte: range.start_byte,
            point: range.start_point,
        },
        Pos {
            byte: range.end_byte,
            point: range.end_point,
        },
    )
}

fn range(start: Pos, end: Pos) -> Range {
    Range {
        start_byte: start.byte,
        end_byte: end.byte,
        start_point: start.point,
        end_point: end.point,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use iota_core::buffer::Buffer;
    use iota_core::syntax::SyntaxDrain;

    use super::*;

    fn point_at(text: &str, byte: usize) -> Point {
        let before = &text[..byte];
        Point {
            row: before.matches('\n').count(),
            column: byte - before.rfind('\n').map_or(0, |at| at + 1),
        }
    }

    fn range_of(text: &str, start: usize, end: usize) -> Range {
        Range {
            start_byte: start,
            end_byte: end,
            start_point: point_at(text, start),
            end_point: point_at(text, end),
        }
    }

    /// Against text: whatever the order the edits came in, an untouched
    /// stretch lands on the same characters, every carried point matches its
    /// byte, and applying the spans alone rebuilds the new text.
    #[test]
    fn a_composed_batch_agrees_with_the_text() {
        let mut seed: u64 = 7;
        let mut below = |bound: usize| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            ((seed >> 33) as usize) % bound.max(1)
        };
        for _ in 0..400 {
            let mut buf = Buffer::from("one two\nthree four\n\nfive six seven\neight\nnine ten");
            buf.take_syntax_edits();
            let old = buf.text();
            for _ in 0..1 + below(8) {
                let len = buf.len_bytes();
                let at = below(len + 1);
                if below(2) == 0 && at < len {
                    buf.delete(at, (at + 1 + below(9)).min(len)).unwrap();
                } else {
                    buf.insert(at, ["A", "\n", "BC\nD", "\n\n"][below(4)])
                        .unwrap();
                }
            }
            let new = buf.text();
            let SyntaxDrain::Edits(edits) = buf.take_syntax_edits() else {
                unreachable!("a short log does not overflow");
            };
            let splice = Splice::compose(&edits);

            let mut rebuilt = old.to_string();
            for span in splice.spans.iter().rev() {
                rebuilt.replace_range(
                    span.old_start.byte..span.old_end.byte,
                    &new[span.new_start.byte..span.new_end.byte],
                );
            }
            assert_eq!(rebuilt, new.to_string());
            for range in splice.new_ranges() {
                assert_eq!(range, range_of(&new, range.start_byte, range.end_byte));
            }

            for start in 0..old.len() {
                for end in start + 1..=old.len() {
                    let before = range_of(&old, start, end);
                    let carried = splice.carry_range(before);
                    let after = carried.range;
                    assert_eq!(after, range_of(&new, after.start_byte, after.end_byte));
                    if !carried.touched {
                        assert_eq!(new[after.start_byte..after.end_byte], old[start..end]);
                    }
                    let window = splice.carry_window(before);
                    assert_eq!(window, range_of(&new, window.start_byte, window.end_byte));
                    assert!(window.start_byte <= after.start_byte);
                    assert!(window.end_byte >= after.end_byte);
                }
            }
        }
    }
}
