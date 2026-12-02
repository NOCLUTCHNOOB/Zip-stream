//! Half-open byte ranges. Internal code never uses inclusive ends.

/// Half-open byte range `[start, end)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ByteRange {
    pub start: u64,
    pub end: u64,
}

impl ByteRange {
    /// Creates a range. `start <= end` is checked in debug builds only.
    pub fn new(start: u64, end: u64) -> Self {
        debug_assert!(start <= end, "ByteRange start must be <= end");
        Self { start, end }
    }

    pub fn len(&self) -> u64 {
        self.end.saturating_sub(self.start)
    }

    pub fn is_empty(&self) -> bool {
        self.end <= self.start
    }

    /// Splits into consecutive blocks of `block` bytes; the last block may be short.
    /// An empty range gives an empty vec. A `block` of 0 returns the range whole.
    pub fn split_blocks(&self, block: u64) -> Vec<ByteRange> {
        if self.is_empty() {
            return Vec::new();
        }
        if block == 0 {
            return vec![*self];
        }
        let mut out = Vec::new();
        let mut pos = self.start;
        while pos < self.end {
            let next = pos.saturating_add(block).min(self.end);
            out.push(ByteRange {
                start: pos,
                end: next,
            });
            pos = next;
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(a: u64, b: u64) -> ByteRange {
        ByteRange::new(a, b)
    }

    #[test]
    fn split_uneven() {
        assert_eq!(r(0, 10).split_blocks(4), vec![r(0, 4), r(4, 8), r(8, 10)]);
    }

    #[test]
    fn split_exact_multiple() {
        assert_eq!(r(0, 8).split_blocks(4), vec![r(0, 4), r(4, 8)]);
    }

    #[test]
    fn split_empty() {
        assert!(r(5, 5).split_blocks(4).is_empty());
    }

    #[test]
    fn split_block_larger_than_range() {
        assert_eq!(r(2, 5).split_blocks(100), vec![r(2, 5)]);
    }

    #[test]
    fn split_block_zero_returns_whole() {
        assert_eq!(r(3, 9).split_blocks(0), vec![r(3, 9)]);
    }

    #[test]
    fn split_nonzero_start() {
        assert_eq!(
            r(10, 15).split_blocks(2),
            vec![r(10, 12), r(12, 14), r(14, 15)]
        );
    }

    #[test]
    fn split_near_u64_max_does_not_overflow() {
        let top = u64::MAX;
        let blocks = r(top - 5, top).split_blocks(4);
        assert_eq!(blocks, vec![r(top - 5, top - 1), r(top - 1, top)]);
    }

    #[test]
    fn len_and_empty() {
        assert_eq!(r(3, 7).len(), 4);
        assert!(!r(3, 7).is_empty());
        assert!(r(7, 7).is_empty());
    }
}
