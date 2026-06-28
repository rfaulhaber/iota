/// A normalized range of byte offsets in a buffer.
///
/// `start` is always `<= end`. To represent directionality (e.g. which end the
/// cursor sits on), use [`Cursor`](crate::cursor::Cursor) with a selection anchor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Region {
    start: usize,
    end: usize,
}

impl Region {
    /// Create a region from two byte offsets. If `a > b`, they are swapped
    /// so that `start <= end`.
    pub fn new(a: usize, b: usize) -> Self {
        if a <= b {
            Self { start: a, end: b }
        } else {
            Self { start: b, end: a }
        }
    }

    /// Create a zero-width region (cursor position with no selection).
    pub fn point(offset: usize) -> Self {
        Self {
            start: offset,
            end: offset,
        }
    }

    pub fn start(&self) -> usize {
        self.start
    }

    pub fn end(&self) -> usize {
        self.end
    }

    pub fn len(&self) -> usize {
        self.end - self.start
    }

    pub fn is_empty(&self) -> bool {
        self.start == self.end
    }

    /// Whether the given byte offset falls within `start..end` (exclusive end).
    pub fn contains(&self, offset: usize) -> bool {
        offset >= self.start && offset < self.end
    }

    /// Whether this region overlaps with `other` (non-empty intersection).
    pub fn overlaps(&self, other: &Region) -> bool {
        self.start < other.end && other.start < self.end
    }

    /// Whether this region fully contains `other`.
    pub fn encloses(&self, other: &Region) -> bool {
        self.start <= other.start && other.end <= self.end
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_normalizes_order() {
        let r = Region::new(10, 5);
        assert_eq!(r.start(), 5);
        assert_eq!(r.end(), 10);
    }

    #[test]
    fn new_preserves_order_when_correct() {
        let r = Region::new(3, 7);
        assert_eq!(r.start(), 3);
        assert_eq!(r.end(), 7);
    }

    #[test]
    fn point_creates_empty_region() {
        let r = Region::point(5);
        assert!(r.is_empty());
        assert_eq!(r.len(), 0);
        assert_eq!(r.start(), 5);
        assert_eq!(r.end(), 5);
    }

    #[test]
    fn len_and_is_empty() {
        assert_eq!(Region::new(3, 8).len(), 5);
        assert!(Region::new(4, 4).is_empty());
        assert!(!Region::new(4, 5).is_empty());
    }

    #[test]
    fn contains() {
        let r = Region::new(5, 10);
        assert!(!r.contains(4));
        assert!(r.contains(5));
        assert!(r.contains(7));
        assert!(r.contains(9));
        assert!(!r.contains(10)); // exclusive end
    }

    #[test]
    fn contains_empty_region() {
        let r = Region::point(5);
        assert!(!r.contains(5)); // empty region contains nothing
    }

    #[test]
    fn overlaps() {
        let a = Region::new(5, 10);
        let b = Region::new(8, 15);
        assert!(a.overlaps(&b));
        assert!(b.overlaps(&a));
    }

    #[test]
    fn no_overlap_adjacent() {
        let a = Region::new(5, 10);
        let b = Region::new(10, 15);
        assert!(!a.overlaps(&b)); // touching at boundary is not overlapping
        assert!(!b.overlaps(&a));
    }

    #[test]
    fn no_overlap_disjoint() {
        let a = Region::new(1, 3);
        let b = Region::new(5, 8);
        assert!(!a.overlaps(&b));
    }

    #[test]
    fn empty_regions_do_not_overlap() {
        let a = Region::point(5);
        let b = Region::point(5);
        assert!(!a.overlaps(&b));
    }

    #[test]
    fn encloses() {
        let outer = Region::new(2, 10);
        let inner = Region::new(4, 8);
        assert!(outer.encloses(&inner));
        assert!(!inner.encloses(&outer));
    }

    #[test]
    fn encloses_same_region() {
        let r = Region::new(3, 7);
        assert!(r.encloses(&r));
    }

    #[test]
    fn encloses_at_boundary() {
        let outer = Region::new(5, 10);
        let inner = Region::new(5, 10);
        assert!(outer.encloses(&inner));
    }
}
