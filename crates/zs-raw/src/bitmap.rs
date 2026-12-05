//! Fixed-size bitmap of finished blocks.

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlockBitmap {
    blocks: usize,
    bits: Vec<u8>,
}

impl BlockBitmap {
    pub fn new(blocks: usize) -> Self {
        Self {
            blocks,
            bits: vec![0; blocks.div_ceil(8)],
        }
    }

    pub fn blocks(&self) -> usize {
        self.blocks
    }

    pub fn set(&mut self, i: usize) {
        if i < self.blocks {
            self.bits[i / 8] |= 1 << (i % 8);
        }
    }

    pub fn get(&self, i: usize) -> bool {
        i < self.blocks && self.bits[i / 8] & (1 << (i % 8)) != 0
    }

    pub fn count(&self) -> usize {
        self.bits.iter().map(|b| b.count_ones() as usize).sum()
    }

    /// First unset block at or after `from`.
    pub fn next_unset(&self, from: usize) -> Option<usize> {
        (from..self.blocks).find(|&i| !self.get(i))
    }

    pub fn serialize(&self) -> Vec<u8> {
        self.bits.clone()
    }

    /// Fails when the length does not fit `blocks` or padding bits are set.
    pub fn parse(blocks: usize, bytes: &[u8]) -> Option<Self> {
        if bytes.len() != blocks.div_ceil(8) {
            return None;
        }
        let tail = blocks % 8;
        if tail != 0 && bytes.last().is_some_and(|b| b >> tail != 0) {
            return None;
        }
        Some(Self {
            blocks,
            bits: bytes.to_vec(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_get_count_and_next_unset() {
        let mut b = BlockBitmap::new(10);
        assert_eq!(b.count(), 0);
        b.set(0);
        b.set(1);
        b.set(9);
        assert!(b.get(9) && !b.get(8) && !b.get(10));
        assert_eq!(b.count(), 3);
        assert_eq!(b.next_unset(0), Some(2));
        assert_eq!(b.next_unset(9), None);
        b.set(100); // out of range is ignored
        assert_eq!(b.count(), 3);
    }

    #[test]
    fn last_partial_byte_round_trips_and_rejects_padding() {
        let mut b = BlockBitmap::new(11);
        b.set(10);
        let s = b.serialize();
        assert_eq!(s.len(), 2);
        assert_eq!(BlockBitmap::parse(11, &s), Some(b));
        assert!(BlockBitmap::parse(11, &[0, 0b1000_0000]).is_none());
        assert!(BlockBitmap::parse(11, &[0]).is_none());
    }

    #[test]
    fn handles_262144_blocks() {
        let n = 262_144;
        let mut b = BlockBitmap::new(n);
        for i in (0..n).step_by(3) {
            b.set(i);
        }
        assert_eq!(b.count(), n.div_ceil(3));
        assert_eq!(b.next_unset(0), Some(1));
        let p = BlockBitmap::parse(n, &b.serialize()).unwrap();
        assert_eq!(p, b);
        let mut full = BlockBitmap::new(n);
        (0..n).for_each(|i| full.set(i));
        assert_eq!(full.next_unset(0), None);
    }
}
