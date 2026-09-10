//! Marks: byte positions the core keeps valid as a buffer changes.
//!
//! A [`Mark`](MarkId) is a stable handle whose byte offset the [`MarkStore`]
//! remaps on every applied edit batch (DESIGN §4.3). Marks are the foundation
//! for cursors, saved positions, demoted-coroutine captures, and view scroll
//! anchors — anything that must survive edits made elsewhere in the buffer.
//!
//! Each [`Buffer`](crate::buffer::Buffer) owns one `MarkStore`; remapping is
//! driven from the recorded changes of [`Buffer::apply`](crate::buffer::Buffer::apply).

use slotmap::{SlotMap, new_key_type};

use crate::edit::Edit;

new_key_type! {
    /// Stable identifier for a mark within a buffer's [`MarkStore`].
    pub struct MarkId;
}

/// Gravity of a mark when text is inserted exactly at its position.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Bias {
    /// Left gravity: the mark stays *before* text inserted at its position
    /// (the insertion pushes past it). The default.
    #[default]
    Before,
    /// Right gravity: the mark moves to *after* text inserted at its position
    /// (it rides along with the insertion).
    After,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct MarkData {
    offset: usize,
    bias: Bias,
}

/// A per-buffer collection of marks that remap across applied edits.
#[derive(Debug, Default)]
pub struct MarkStore {
    marks: SlotMap<MarkId, MarkData>,
}

impl MarkStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Create a mark at `offset` with the given gravity.
    ///
    /// Callers (e.g. [`Buffer`](crate::buffer::Buffer)) are responsible for
    /// validating that `offset` is in bounds and on a character boundary.
    pub fn insert(&mut self, offset: usize, bias: Bias) -> MarkId {
        self.marks.insert(MarkData { offset, bias })
    }

    /// The current byte offset of a mark, or `None` if it was removed.
    pub fn offset(&self, id: MarkId) -> Option<usize> {
        self.marks.get(id).map(|m| m.offset)
    }

    /// The gravity of a mark, or `None` if it was removed.
    pub fn bias(&self, id: MarkId) -> Option<Bias> {
        self.marks.get(id).map(|m| m.bias)
    }

    /// Move a mark to a new offset. Returns `false` if the mark was removed.
    pub fn set_offset(&mut self, id: MarkId, offset: usize) -> bool {
        match self.marks.get_mut(id) {
            Some(m) => {
                m.offset = offset;
                true
            }
            None => false,
        }
    }

    /// Remove a mark, returning its last offset.
    pub fn remove(&mut self, id: MarkId) -> Option<usize> {
        self.marks.remove(id).map(|m| m.offset)
    }

    #[allow(clippy::len_without_is_empty)]
    pub fn len(&self) -> usize {
        self.marks.len()
    }

    pub fn is_empty(&self) -> bool {
        self.marks.is_empty()
    }

    /// Remap every mark across a batch of recorded changes.
    ///
    /// `changes` are folded in the order given, each one's offset valid in the
    /// coordinate space the marks are in when it is processed — the contract
    /// [`Buffer::apply`](crate::buffer::Buffer::apply) meets with a
    /// reverse-positional, non-overlapping batch and undo/redo meet by
    /// replaying recorded changes in application order. Both paths below
    /// produce exactly the fold of [`remap_offset`] over the batch; they
    /// differ only in cost.
    ///
    /// A small batch, or a small store, walks every mark per change. A large
    /// batch over many marks — a `replace_all` at `MATCH_CAP` under a full
    /// diagnostic set, and its undo — goes through the sorted index, which is
    /// O((marks + changes) · log² marks) rather than O(marks × changes): at
    /// 10 000 marks × 10 000 changes the walk costs ~160 ms of a synchronous
    /// command, the index a few ms (DESIGN §4.3).
    pub fn remap(&mut self, changes: &[Edit]) {
        if changes.is_empty() || self.marks.is_empty() {
            return;
        }
        let marks = self.marks.len();
        let log = (usize::BITS - marks.leading_zeros()) as usize;
        let walk = marks.saturating_mul(changes.len());
        let indexed = marks
            .saturating_mul(log)
            .saturating_add(changes.len().saturating_mul(log * log));
        // The walk's inner step is a couple of compares on a hot cache line;
        // the index sorts, allocates and probes a tree, so it must win by a
        // wide margin before it is worth building.
        if walk > indexed.saturating_mul(8) {
            self.remap_indexed(changes);
        } else {
            self.remap_walk(changes);
        }
    }

    /// The reference fold: every mark, every change, in order.
    fn remap_walk(&mut self, changes: &[Edit]) {
        for mark in self.marks.values_mut() {
            for change in changes {
                mark.offset = remap_offset(mark.offset, mark.bias, change);
            }
        }
    }

    /// The same fold over marks sorted by offset, with the shifts kept lazy.
    ///
    /// Every change moves marks monotonically — an insertion shifts a whole
    /// suffix by one amount, a deletion collapses an interior run onto its
    /// start and shifts the rest — so marks sorted by offset stay sorted by
    /// offset through the batch, and each change finds the marks it touches
    /// by binary search over *current* offsets: a base offset plus the lazy
    /// shifts a Fenwick tree accumulates per index. Marks sharing an offset
    /// are the one place offset order says nothing: an insertion there moves
    /// only the `After`-biased ones, so that run is partitioned by bias before
    /// the suffix shift so the moved marks are exactly the suffix.
    fn remap_indexed(&mut self, changes: &[Edit]) {
        let mut slots: Vec<Slot> = self
            .marks
            .iter()
            .map(|(id, data)| Slot {
                id,
                bias: data.bias,
                base: data.offset as i64,
            })
            .collect();
        slots.sort_by_key(|slot| slot.base);
        let mut shifts = Fenwick::new(slots.len());
        for change in changes {
            match change {
                Edit::Insert { pos, text } => {
                    let pos = *pos as i64;
                    let len = text.len() as i64;
                    let lo = partition(&slots, &shifts, |current| current < pos);
                    let hi = partition(&slots, &shifts, |current| current <= pos);
                    let mut split = lo;
                    if lo < hi {
                        let (before, after): (Vec<Slot>, Vec<Slot>) = slots[lo..hi]
                            .iter()
                            .copied()
                            .partition(|slot| slot.bias == Bias::Before);
                        split = lo + before.len();
                        for (k, slot) in before.into_iter().chain(after).enumerate() {
                            let k = lo + k;
                            // The lazy shift belongs to the index, so a slot
                            // that moved within the run re-bases against it.
                            slots[k] = Slot {
                                base: pos - shifts.prefix(k),
                                ..slot
                            };
                        }
                    }
                    shifts.add_suffix(split, len);
                }
                Edit::Delete { pos, text } => {
                    let pos = *pos as i64;
                    let len = text.len() as i64;
                    let lo = partition(&slots, &shifts, |current| current <= pos);
                    let hi = partition(&slots, &shifts, |current| current < pos + len);
                    for (k, slot) in slots.iter().enumerate().take(hi).skip(lo) {
                        let current = slot.base + shifts.prefix(k);
                        shifts.add_range(k, k + 1, pos - current);
                    }
                    shifts.add_suffix(hi, -len);
                }
            }
        }
        for (k, slot) in slots.iter().enumerate() {
            let offset = (slot.base + shifts.prefix(k)).max(0) as usize;
            if let Some(mark) = self.marks.get_mut(slot.id) {
                mark.offset = offset;
            }
        }
    }
}

/// One mark's place in the sorted index of [`MarkStore::remap_indexed`]:
/// its offset when the index was built (`base`), before the lazy shifts.
#[derive(Clone, Copy)]
struct Slot {
    id: MarkId,
    bias: Bias,
    base: i64,
}

/// The first index whose current offset fails `below` — the boundary of a
/// suffix, given that current offsets are sorted.
fn partition(slots: &[Slot], shifts: &Fenwick, below: impl Fn(i64) -> bool) -> usize {
    let (mut lo, mut hi) = (0, slots.len());
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if below(slots[mid].base + shifts.prefix(mid)) {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    lo
}

/// Range-add / point-query Fenwick tree over index positions: the lazy
/// shifts of [`MarkStore::remap_indexed`], so a change that moves a suffix
/// of marks costs two updates rather than one per mark.
struct Fenwick {
    /// 1-based; `tree[0]` is unused.
    tree: Vec<i64>,
}

impl Fenwick {
    fn new(len: usize) -> Self {
        Self {
            tree: vec![0; len + 1],
        }
    }

    /// Add `delta` to every index from `lo` on.
    fn add_suffix(&mut self, lo: usize, delta: i64) {
        self.add(lo, delta);
    }

    /// Add `delta` to every index in `lo..hi`.
    fn add_range(&mut self, lo: usize, hi: usize, delta: i64) {
        self.add(lo, delta);
        self.add(hi, -delta);
    }

    fn add(&mut self, index: usize, delta: i64) {
        let mut i = index + 1;
        while i < self.tree.len() {
            self.tree[i] += delta;
            i += i.isolate_lowest_one();
        }
    }

    /// The accumulated shift at `index`.
    fn prefix(&self, index: usize) -> i64 {
        let mut i = index + 1;
        let mut sum = 0;
        while i > 0 {
            sum += self.tree[i];
            i &= i - 1;
        }
        sum
    }
}

/// Transform a single byte offset across one recorded change.
fn remap_offset(p: usize, bias: Bias, change: &Edit) -> usize {
    match change {
        Edit::Insert { pos, text } => {
            let len = text.len();
            // Equal-position behaviour is the only place bias matters.
            if p > *pos || (p == *pos && bias == Bias::After) {
                p + len
            } else {
                p
            }
        }
        Edit::Delete { pos, text } => {
            let len = text.len();
            let end = pos + len;
            if p <= *pos {
                p
            } else if p >= end {
                p - len
            } else {
                // The deletion swallowed the mark; clamp it to the cut point.
                *pos
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn store_with(offset: usize, bias: Bias) -> (MarkStore, MarkId) {
        let mut s = MarkStore::new();
        let id = s.insert(offset, bias);
        (s, id)
    }

    #[test]
    fn create_and_resolve() {
        let (s, id) = store_with(5, Bias::Before);
        assert_eq!(s.offset(id), Some(5));
        assert_eq!(s.bias(id), Some(Bias::Before));
        assert_eq!(s.len(), 1);
    }

    #[test]
    fn remove_returns_last_offset() {
        let (mut s, id) = store_with(5, Bias::Before);
        assert_eq!(s.remove(id), Some(5));
        assert_eq!(s.offset(id), None);
        assert!(s.is_empty());
    }

    #[test]
    fn insert_before_shifts_right() {
        let (mut s, id) = store_with(5, Bias::Before);
        s.remap(&[Edit::Insert {
            pos: 2,
            text: "abc".into(),
        }]);
        assert_eq!(s.offset(id), Some(8));
    }

    #[test]
    fn insert_after_does_not_move() {
        let (mut s, id) = store_with(5, Bias::Before);
        s.remap(&[Edit::Insert {
            pos: 7,
            text: "abc".into(),
        }]);
        assert_eq!(s.offset(id), Some(5));
    }

    #[test]
    fn insert_at_mark_respects_bias() {
        let (mut before, b) = store_with(5, Bias::Before);
        let (mut after, a) = store_with(5, Bias::After);
        let edit = Edit::Insert {
            pos: 5,
            text: "XY".into(),
        };
        before.remap(std::slice::from_ref(&edit));
        after.remap(std::slice::from_ref(&edit));
        assert_eq!(before.offset(b), Some(5)); // left gravity: stays
        assert_eq!(after.offset(a), Some(7)); // right gravity: rides along
    }

    #[test]
    fn delete_before_shifts_left() {
        let (mut s, id) = store_with(10, Bias::Before);
        s.remap(&[Edit::Delete {
            pos: 2,
            text: "abc".into(),
        }]);
        assert_eq!(s.offset(id), Some(7));
    }

    #[test]
    fn delete_after_does_not_move() {
        let (mut s, id) = store_with(3, Bias::Before);
        s.remap(&[Edit::Delete {
            pos: 5,
            text: "abc".into(),
        }]);
        assert_eq!(s.offset(id), Some(3));
    }

    #[test]
    fn delete_covering_mark_clamps_to_start() {
        let (mut s, id) = store_with(6, Bias::Before);
        // delete [4, 9) — the mark at 6 is inside it
        s.remap(&[Edit::Delete {
            pos: 4,
            text: "abcde".into(),
        }]);
        assert_eq!(s.offset(id), Some(4));
    }

    #[test]
    fn delete_boundary_endpoints_unchanged() {
        let (mut at_start, a) = store_with(4, Bias::Before);
        let (mut at_end, b) = store_with(9, Bias::Before);
        let edit = Edit::Delete {
            pos: 4,
            text: "abcde".into(),
        };
        at_start.remap(std::slice::from_ref(&edit));
        at_end.remap(std::slice::from_ref(&edit));
        assert_eq!(at_start.offset(a), Some(4)); // p == pos: unchanged
        assert_eq!(at_end.offset(b), Some(4)); // p == end: shifts left by len
    }

    #[test]
    fn batch_of_changes_composes() {
        // Mirrors a reverse-positional batch: higher offset first.
        let (mut s, id) = store_with(5, Bias::Before);
        s.remap(&[
            Edit::Insert {
                pos: 8,
                text: "ZZ".into(),
            },
            Edit::Insert {
                pos: 2,
                text: "YY".into(),
            },
        ]);
        // Only the insert at 2 is before the mark.
        assert_eq!(s.offset(id), Some(7));
    }

    #[test]
    fn empty_batch_is_noop() {
        let (mut s, id) = store_with(5, Bias::Before);
        s.remap(&[]);
        assert_eq!(s.offset(id), Some(5));
    }

    /// A deterministic generator (an LCG): the differential test wants
    /// thousands of batches, not a shrinking framework.
    struct Lcg(u64);

    impl Lcg {
        fn next(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            self.0 >> 33
        }

        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
    }

    /// Three batch shapes: what `Buffer::apply` records (reverse-positional,
    /// disjoint, with the ties the drop rule keeps), what undo replays (the
    /// inverses of such a batch, reversed), and arbitrary sequences — the
    /// fold is defined over any sequence, so the index must match it on any.
    fn random_batch(rng: &mut Lcg, len: usize) -> Vec<Edit> {
        let shape = rng.below(3);
        let count = 1 + rng.below(24) as usize;
        if shape == 2 {
            return (0..count)
                .map(|_| {
                    let pos = rng.below(len as u64 + 1) as usize;
                    let text = "q".repeat(1 + rng.below(6) as usize);
                    if rng.below(2) == 0 {
                        Edit::Insert { pos, text }
                    } else {
                        Edit::Delete { pos, text }
                    }
                })
                .collect();
        }
        let mut points: Vec<usize> = (0..count * 2)
            .map(|_| rng.below(len as u64 + 1) as usize)
            .collect();
        points.sort_unstable();
        let mut batch = Vec::new();
        for pair in points.chunks(2).rev() {
            let (start, end) = (pair[0], pair[1]);
            if end > start && rng.below(2) == 0 {
                batch.push(Edit::Delete {
                    pos: start,
                    text: "x".repeat(end - start),
                });
                // The drop rule keeps an insertion at a kept deletion's
                // start, in that order.
                if rng.below(3) == 0 {
                    batch.push(Edit::Insert {
                        pos: start,
                        text: "ab".to_owned(),
                    });
                }
            } else {
                batch.push(Edit::Insert {
                    pos: start,
                    text: "y".repeat(1 + rng.below(5) as usize),
                });
                if rng.below(4) == 0 {
                    batch.push(Edit::Insert {
                        pos: start,
                        text: "z".to_owned(),
                    });
                }
            }
        }
        if shape == 1 {
            batch.iter().rev().map(Edit::inverse).collect()
        } else {
            batch
        }
    }

    #[test]
    fn indexed_path_matches_the_walk() {
        let mut rng = Lcg(0x5eed);
        for _ in 0..4000 {
            let len = 1 + rng.below(200) as usize;
            let batch = random_batch(&mut rng, len);
            let mut offsets: Vec<usize> = (0..rng.below(40))
                .map(|_| rng.below(len as u64 + 1) as usize)
                .collect();
            // Marks on every change boundary, in both biases: the tie cases.
            for change in &batch {
                offsets.push(change.pos());
                offsets.push(change.pos() + change.text().len());
            }
            let mut walk = MarkStore::new();
            let mut indexed = MarkStore::new();
            let mut ids = Vec::new();
            for offset in offsets {
                let bias = if rng.below(2) == 0 {
                    Bias::Before
                } else {
                    Bias::After
                };
                let id = walk.insert(offset, bias);
                assert_eq!(indexed.insert(offset, bias), id);
                ids.push(id);
            }
            walk.remap_walk(&batch);
            indexed.remap_indexed(&batch);
            for id in ids {
                assert_eq!(walk.offset(id), indexed.offset(id), "batch {batch:?}");
            }
        }
    }

    #[test]
    fn indexed_path_partitions_a_shared_offset_by_bias() {
        // Two marks meet at 5 in After-then-Before order (the second one
        // collapsed there by the deletion), so the insertion at 5 must move
        // only the After-biased one — the case offset order alone cannot
        // resolve.
        let mut store = MarkStore::new();
        let after = store.insert(5, Bias::After);
        let before = store.insert(8, Bias::Before);
        let far = store.insert(20, Bias::Before);
        let batch = vec![
            Edit::Delete {
                pos: 5,
                text: "abcde".to_owned(),
            },
            Edit::Insert {
                pos: 5,
                text: "XY".to_owned(),
            },
        ];
        store.remap_indexed(&batch);
        assert_eq!(store.offset(after), Some(7));
        assert_eq!(store.offset(before), Some(5));
        assert_eq!(store.offset(far), Some(17));
    }

    #[test]
    fn a_large_batch_takes_the_index_and_agrees_with_the_walk() {
        let mut rng = Lcg(7);
        let mut walk = MarkStore::new();
        let mut chosen = MarkStore::new();
        let ids: Vec<MarkId> = (0..3000)
            .map(|_| {
                let offset = rng.below(100_000) as usize;
                let bias = if rng.below(2) == 0 {
                    Bias::Before
                } else {
                    Bias::After
                };
                let id = walk.insert(offset, bias);
                assert_eq!(chosen.insert(offset, bias), id);
                id
            })
            .collect();
        let batch: Vec<Edit> = (0..3000)
            .rev()
            .map(|i| Edit::Delete {
                pos: i * 30,
                text: "x".repeat(10),
            })
            .collect();
        walk.remap_walk(&batch);
        chosen.remap(&batch);
        for id in ids {
            assert_eq!(walk.offset(id), chosen.offset(id));
        }
    }
}
