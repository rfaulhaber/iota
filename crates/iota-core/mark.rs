//! Marks: byte positions the core keeps valid as a buffer changes.
//!
//! A [`Mark`](MarkId) is a stable handle whose byte offset the [`MarkStore`]
//! remaps on every applied edit batch (DESIGN §4.3). Marks are the foundation
//! for cursors, saved positions and demoted-coroutine captures: anything that
//! must survive edits made elsewhere in the buffer. A window's top line is
//! held by a [scroll anchor](crate::anchor) instead.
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
    /// (it moves with the insertion).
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

    /// Make room for `additional` more marks.
    pub fn reserve(&mut self, additional: usize) {
        self.marks.reserve(additional);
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
    /// coordinate space the marks are in when it is processed.
    /// [`Buffer::apply`](crate::buffer::Buffer::apply) meets this contract
    /// with a reverse-positional, non-overlapping batch, and undo/redo meet
    /// it by replaying recorded changes in application order. Both paths below
    /// produce exactly the fold of [`remap_offset`] over the batch and differ
    /// only in cost.
    ///
    /// A small batch, or a small store, walks every mark per change. A large
    /// batch over many marks (a `replace_all` at `MATCH_CAP` under a full
    /// diagnostic set, and its undo) goes through the sorted index. That is
    /// O((marks + changes) · log² marks) rather than O(marks × changes),
    /// provided each mark collapses at most once. A reverse-positional
    /// disjoint batch and an undo replay both guarantee this, because a
    /// collapsed mark is at the cut point and every later deletion is disjoint
    /// from it. At 10 000 marks × 10 000 changes the walk costs 60–80 ms in
    /// isolation (~180 ms inside a `:replace` with its undo records) and the
    /// index 2–3 ms.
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
        // margin before it is worth building. Measured: at 10 000 marks the
        // index is already ahead at 100 changes, which this factor puts on the
        // index side of the crossover.
        if walk > indexed.saturating_mul(4) {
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
    /// shifts a Fenwick tree accumulates per index. Marks that share an offset
    /// are the one case offset order cannot separate. An insertion there
    /// moves only the `After`-biased ones, so that run is partitioned by bias
    /// before the suffix shift, which makes the moved marks exactly the
    /// suffix.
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
                        let run = &mut slots[lo..hi];
                        run.sort_by_key(|slot| slot.bias == Bias::After);
                        split = lo + run.partition_point(|slot| slot.bias == Bias::Before);
                        // The lazy shift is attached to the index position, so
                        // a slot that moved within the run re-bases against
                        // its new position.
                        for (k, slot) in slots.iter_mut().enumerate().take(hi).skip(lo) {
                            slot.base = pos - shifts.prefix(k);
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
            let shifted = slot.base + shifts.prefix(k);
            // A deletion only moves marks at or beyond its end, by its own
            // length, so no fold can drive an offset negative. The clamp is a
            // safeguard for release builds, and the assertion reports the
            // failure in debug builds.
            debug_assert!(shifted >= 0, "mark remapped below zero: {shifted}");
            if let Some(mark) = self.marks.get_mut(slot.id) {
                mark.offset = shifted.max(0) as usize;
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

/// The first index whose current offset fails `below`.
///
/// Given that current offsets are sorted, this is the boundary of a suffix.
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
/// of marks costs one tree update rather than one per mark.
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
            // Equal-position behavior is the only place bias matters.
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
                // The mark was inside the deleted range; clamp it to the cut
                // point.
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
        assert_eq!(after.offset(a), Some(7)); // right gravity: moves with it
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

    /// A deterministic generator (an LCG): the differential test needs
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
    /// inverses of such a batch, reversed), and arbitrary sequences. The fold
    /// is defined over any sequence, so the index must match it on any.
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
        // only the After-biased one. Offset order alone cannot resolve this
        // case.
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

    // ---------------------------------------------------------------
    // Adversarial tests of the index against the walk
    // ---------------------------------------------------------------

    /// A generator independent of `Lcg`: xorshift64*.
    struct Xs(u64);

    impl Xs {
        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            self.0 = x;
            x.wrapping_mul(0x2545_f491_4f6c_dd1d)
        }

        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
    }

    /// Build the two stores with an identical mark population.
    fn twin_stores(offsets: &[(usize, Bias)]) -> (MarkStore, MarkStore, Vec<MarkId>) {
        let mut walk = MarkStore::new();
        let mut indexed = MarkStore::new();
        let mut ids = Vec::with_capacity(offsets.len());
        for &(offset, bias) in offsets {
            let id = walk.insert(offset, bias);
            assert_eq!(indexed.insert(offset, bias), id);
            ids.push(id);
        }
        (walk, indexed, ids)
    }

    fn check_batch(offsets: &[(usize, Bias)], batch: &[Edit]) {
        let (mut walk, mut indexed, ids) = twin_stores(offsets);
        walk.remap_walk(batch);
        indexed.remap_indexed(batch);
        for &id in &ids {
            assert_eq!(
                walk.offset(id),
                indexed.offset(id),
                "mark {:?} diverged\n  population {offsets:?}\n  batch {batch:?}",
                id,
            );
        }
    }

    /// Every (offset, bias) in a small span, three copies of each, so the
    /// index has nontrivial depth and every tie group is populated in both
    /// biases.
    fn dense_population(span: usize, copies: usize) -> Vec<(usize, Bias)> {
        let mut out = Vec::new();
        for _ in 0..copies {
            for offset in 0..=span {
                out.push((offset, Bias::Before));
                out.push((offset, Bias::After));
            }
        }
        out
    }

    /// The alphabet of single changes an exhaustive search draws from:
    /// every position in `0..=span`, every length in `0..=maxlen`
    /// (**including zero**), both kinds.
    fn change_alphabet(span: usize, maxlen: usize) -> Vec<Edit> {
        let mut out = Vec::new();
        for pos in 0..=span {
            for len in 0..=maxlen {
                out.push(Edit::Insert {
                    pos,
                    text: "w".repeat(len),
                });
                out.push(Edit::Delete {
                    pos,
                    text: "w".repeat(len),
                });
            }
        }
        out
    }

    fn exhaustive(depth: usize, span: usize, maxlen: usize) {
        let alphabet = change_alphabet(span, maxlen);
        let population = dense_population(span + maxlen, 3);
        let n = alphabet.len();
        let total = n.pow(depth as u32);
        let mut batch: Vec<Edit> = Vec::with_capacity(depth);
        for code in 0..total {
            batch.clear();
            let mut rest = code;
            for _ in 0..depth {
                batch.push(alphabet[rest % n].clone());
                rest /= n;
            }
            check_batch(&population, &batch);
        }
    }

    /// Exhaustive over every batch of `depth` changes drawn from a tiny
    /// alphabet, against a population holding both biases at every offset.
    #[test]
    fn exhaustive_depth_three() {
        exhaustive(3, 4, 2);
    }

    /// Randomized differential. `adaptive` draws each change's position from
    /// a *live* mark offset (tracked through the fold), so changes land
    /// exactly on marks, including marks a previous deletion collapsed.
    fn differential(
        cases: usize,
        marks: usize,
        changes: usize,
        span: u64,
        seed: u64,
        adaptive: bool,
    ) {
        let mut rng = Xs(seed);
        for case in 0..cases {
            let mut population: Vec<(usize, Bias)> = Vec::with_capacity(marks);
            for _ in 0..marks {
                let offset = rng.below(span) as usize;
                let bias = if rng.below(2) == 0 {
                    Bias::Before
                } else {
                    Bias::After
                };
                population.push((offset, bias));
            }
            let mut shadow = population.clone();
            let mut batch: Vec<Edit> = Vec::with_capacity(changes);
            for _ in 0..changes {
                let pos = if adaptive && !shadow.is_empty() {
                    let anchor = shadow[rng.below(shadow.len() as u64) as usize].0 as i64;
                    (anchor + rng.below(5) as i64 - 2).max(0) as usize
                } else {
                    rng.below(span) as usize
                };
                let text = "w".repeat(rng.below(5) as usize);
                let change = if rng.below(2) == 0 {
                    Edit::Insert { pos, text }
                } else {
                    Edit::Delete { pos, text }
                };
                for entry in shadow.iter_mut() {
                    entry.0 = remap_offset(entry.0, entry.1, &change);
                }
                batch.push(change);
            }
            let (mut walk, mut indexed, ids) = twin_stores(&population);
            walk.remap_walk(&batch);
            indexed.remap_indexed(&batch);
            for &id in &ids {
                assert_eq!(
                    walk.offset(id),
                    indexed.offset(id),
                    "case {case} seed {seed}\n  population {population:?}\n  batch {batch:?}"
                );
            }
        }
    }

    #[test]
    fn differential_small() {
        differential(400, 40, 60, 12, 0x1234_5678_9abc_def1, false);
        differential(400, 40, 60, 12, 0x0fed_cba9_8765_4321, true);
    }

    /// The heuristic must not change the answer: for the same batch, whatever
    /// `remap` picks equals the walk.
    #[test]
    fn remap_agrees_with_walk_across_the_heuristic() {
        let mut rng = Xs(0xa5a5_0000_1111_2222);
        for marks in [1usize, 2, 7, 64, 300, 2000] {
            for changes in [1usize, 3, 17, 200, 3000] {
                let mut population = Vec::with_capacity(marks);
                for _ in 0..marks {
                    let offset = rng.below(40) as usize;
                    let bias = if rng.below(2) == 0 {
                        Bias::Before
                    } else {
                        Bias::After
                    };
                    population.push((offset, bias));
                }
                let batch: Vec<Edit> = (0..changes)
                    .map(|_| {
                        let pos = rng.below(40) as usize;
                        let text = "w".repeat(rng.below(4) as usize);
                        if rng.below(2) == 0 {
                            Edit::Insert { pos, text }
                        } else {
                            Edit::Delete { pos, text }
                        }
                    })
                    .collect();
                let (mut walk, mut chosen, ids) = twin_stores(&population);
                walk.remap_walk(&batch);
                chosen.remap(&batch);
                for &id in &ids {
                    assert_eq!(
                        walk.offset(id),
                        chosen.offset(id),
                        "marks {marks} changes {changes}"
                    );
                }
            }
        }
    }

    /// Named edge cases the generators would only hit by luck.
    #[test]
    fn named_edge_cases() {
        let pop_at_zero = vec![
            (0, Bias::Before),
            (0, Bias::After),
            (0, Bias::Before),
            (1, Bias::After),
        ];
        // Zero-length edits, at 0 and elsewhere.
        check_batch(
            &pop_at_zero,
            &[
                Edit::Insert {
                    pos: 0,
                    text: String::new(),
                },
                Edit::Delete {
                    pos: 0,
                    text: String::new(),
                },
                Edit::Delete {
                    pos: 1,
                    text: String::new(),
                },
                Edit::Insert {
                    pos: 0,
                    text: "ab".to_owned(),
                },
            ],
        );
        // Every change strictly above every mark: the Fenwick add at
        // index == len.
        check_batch(
            &pop_at_zero,
            &[
                Edit::Insert {
                    pos: 50,
                    text: "abc".to_owned(),
                },
                Edit::Delete {
                    pos: 50,
                    text: "abc".to_owned(),
                },
            ],
        );
        // Insert then delete at the same position, and the reverse, over a
        // run that already shares an offset in both biases.
        let shared = vec![
            (5, Bias::After),
            (5, Bias::Before),
            (5, Bias::After),
            (5, Bias::Before),
        ];
        check_batch(
            &shared,
            &[
                Edit::Insert {
                    pos: 5,
                    text: "XY".to_owned(),
                },
                Edit::Delete {
                    pos: 5,
                    text: "XY".to_owned(),
                },
                Edit::Insert {
                    pos: 5,
                    text: "Z".to_owned(),
                },
            ],
        );
        check_batch(
            &shared,
            &[
                Edit::Delete {
                    pos: 4,
                    text: "ab".to_owned(),
                },
                Edit::Insert {
                    pos: 4,
                    text: "cd".to_owned(),
                },
                Edit::Insert {
                    pos: 4,
                    text: "e".to_owned(),
                },
                Edit::Delete {
                    pos: 3,
                    text: "fghi".to_owned(),
                },
            ],
        );
        // A deletion whose end lands exactly on a mark, then an insertion
        // there: the collapsed run and the survivor now share an offset with
        // different lazy shifts.
        let mixed = vec![
            (2, Bias::After),
            (4, Bias::Before),
            (6, Bias::After),
            (8, Bias::Before),
            (8, Bias::After),
        ];
        check_batch(
            &mixed,
            &[
                Edit::Delete {
                    pos: 2,
                    text: "abcdef".to_owned(),
                },
                Edit::Insert {
                    pos: 2,
                    text: "Q".to_owned(),
                },
                Edit::Insert {
                    pos: 2,
                    text: "R".to_owned(),
                },
                Edit::Delete {
                    pos: 0,
                    text: "z".to_owned(),
                },
            ],
        );
    }

    /// The two premises the index rests on, checked step by step against the
    /// reference `remap_offset` alone:
    ///
    /// 1. each single change is a *weakly* monotone map on current offsets:
    ///    if two marks are strictly ordered before a change they are ordered
    ///    or equal after it, so an array sorted by current offset stays
    ///    sorted;
    /// 2. the one thing offset alone does not determine — two marks sharing
    ///    a current offset — can only separate `Before` first, `After`
    ///    second, which is what the bias partition assumes.
    fn assert_step_premises(population: &[(usize, Bias)], batch: &[Edit]) {
        let mut cur: Vec<usize> = population.iter().map(|p| p.0).collect();
        for (step, change) in batch.iter().enumerate() {
            let next: Vec<usize> = population
                .iter()
                .zip(&cur)
                .map(|(p, &o)| remap_offset(o, p.1, change))
                .collect();
            for a in 0..population.len() {
                for b in 0..population.len() {
                    if cur[a] < cur[b] {
                        assert!(
                            next[a] <= next[b],
                            "step {step} broke monotonicity: {} -> {} vs {} -> {}\n  \
                             change {change:?}\n  batch {batch:?}",
                            cur[a],
                            next[a],
                            cur[b],
                            next[b],
                        );
                    } else if cur[a] == cur[b]
                        && population[a].1 == Bias::Before
                        && population[b].1 == Bias::After
                    {
                        assert!(
                            next[a] <= next[b],
                            "step {step} separated a tie the wrong way: \
                             Before {} -> {}, After {} -> {}\n  \
                             change {change:?}\n  batch {batch:?}",
                            cur[a],
                            next[a],
                            cur[b],
                            next[b],
                        );
                    }
                }
            }
            cur = next;
        }
    }

    #[test]
    fn walk_is_monotone_exhaustively() {
        let alphabet = change_alphabet(4, 2);
        let population = dense_population(6, 2);
        let n = alphabet.len();
        let mut batch: Vec<Edit> = Vec::with_capacity(3);
        for code in 0..n.pow(3) {
            batch.clear();
            let mut rest = code;
            for _ in 0..3 {
                batch.push(alphabet[rest % n].clone());
                rest /= n;
            }
            assert_step_premises(&population, &batch);
        }
    }

    #[test]
    fn walk_is_monotone_randomly() {
        let mut rng = Xs(0x7777_1111_2222_3333);
        for _ in 0..150 {
            let mut population = Vec::new();
            for _ in 0..60 {
                let offset = rng.below(14) as usize;
                let bias = if rng.below(2) == 0 {
                    Bias::Before
                } else {
                    Bias::After
                };
                population.push((offset, bias));
            }
            let batch: Vec<Edit> = (0..80)
                .map(|_| {
                    let pos = rng.below(14) as usize;
                    let text = "w".repeat(rng.below(5) as usize);
                    if rng.below(2) == 0 {
                        Edit::Insert { pos, text }
                    } else {
                        Edit::Delete { pos, text }
                    }
                })
                .collect();
            assert_step_premises(&population, &batch);
        }
    }
}
