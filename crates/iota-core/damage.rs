//! Damaged-line tracking for incremental rendering (DESIGN §6.3).
//!
//! The buffer records which logical lines an edit changed on its single
//! mutation path ([`Buffer::apply`](crate::buffer::Buffer) and undo/redo
//! replay share it), and a renderer drains the accumulated damage with
//! [`Buffer::take_damage`](crate::buffer::Buffer::take_damage) to emit a
//! `ViewDelta` covering only those lines.
//!
//! Non-structural edits damage the single line they touch. A **structural**
//! edit — one that changes the buffer's line count — damages from its line to
//! the end of the buffer, since every following line shifts index. This
//! depends on the line count, not on the edit's text: a lone CR ends a line
//! without a `\n`, and a `\n` typed after one completes a CRLF without ending
//! another. That open tail also keeps accumulation sound within a
//! reverse-positional batch: a specific damaged line recorded at a higher
//! offset stays correct unless a later, lower structural edit shifts it, and
//! in that case the edit's tail covers it.

use std::collections::BTreeSet;

/// Accumulated damaged lines: a sparse set plus an optional open tail.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Damage {
    /// Individually damaged logical lines (non-structural edits).
    pub lines: BTreeSet<usize>,
    /// Everything at or after this line is damaged (structural edits).
    pub from: Option<usize>,
}

impl Damage {
    /// Whether nothing has been damaged since the last drain.
    pub fn is_empty(&self) -> bool {
        self.lines.is_empty() && self.from.is_none()
    }

    /// Whether `line`'s rendered content may have changed.
    pub fn contains(&self, line: usize) -> bool {
        self.from.is_some_and(|from| line >= from) || self.lines.contains(&line)
    }

    /// Record a non-structural edit on `line`.
    pub(crate) fn line(&mut self, line: usize) {
        self.lines.insert(line);
    }

    /// Fold `other` into this damage: the union covers every line either
    /// covered. Used by the renderer to combine buffer damage with highlight
    /// damage (docs/treesitter.org §6, HL-5).
    pub fn merge(&mut self, other: &Damage) {
        self.lines.extend(&other.lines);
        if let Some(from) = other.from {
            self.from = Some(self.from.map_or(from, |mine| mine.min(from)));
        }
    }

    /// Record a structural edit starting on `line`: it and everything after
    /// it are damaged.
    pub(crate) fn structural(&mut self, line: usize) {
        self.from = Some(self.from.map_or(line, |from| from.min(line)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_damage_contains_nothing() {
        let damage = Damage::default();
        assert!(damage.is_empty());
        assert!(!damage.contains(0));
        assert!(!damage.contains(100));
    }

    #[test]
    fn specific_lines_are_contained() {
        let mut damage = Damage::default();
        damage.line(3);
        damage.line(7);
        assert!(!damage.is_empty());
        assert!(damage.contains(3));
        assert!(damage.contains(7));
        assert!(!damage.contains(4));
    }

    #[test]
    fn from_line_is_an_open_tail_and_keeps_the_minimum() {
        let mut damage = Damage::default();
        damage.structural(5);
        damage.structural(9); // later, higher structural edit: tail unchanged
        assert!(damage.contains(5));
        assert!(damage.contains(9000));
        assert!(!damage.contains(4));

        damage.structural(2); // lower structural edit widens the tail
        assert!(damage.contains(2));
        assert!(!damage.contains(1));
    }

    #[test]
    fn tail_covers_previously_recorded_specific_lines() {
        let mut damage = Damage::default();
        damage.line(8);
        damage.structural(3); // shifts line 8's content, but the tail covers it
        assert!(damage.contains(8));
        assert!(damage.contains(3));
    }
}
