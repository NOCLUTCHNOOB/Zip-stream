//! Pure reorder-window state machine. No tokio, no I/O, no clocks of its own.
//!
//! Block `i` covers `range.start + i*block .. min(.., range.end)`. The consumer's `head` is
//! the next block it needs. Only blocks in `[head, head + window_blocks)` may be claimed, so
//! at most `window_blocks` blocks are ever claimed at once: that is the memory bound.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use bytes::Bytes;
use zs_core::{ByteRange, Error};

enum Slot {
    Unclaimed,
    InFlight { since: Instant, copies: u8 },
    Ready(Bytes),
}

/// What the consumer should do next.
#[derive(Debug)]
pub enum Next {
    Block(Bytes),
    /// The head block is not ready yet.
    Pending,
    /// The head block is the one that failed. Reported exactly once.
    Failed(Error),
    /// Everything was delivered (or the failure was already reported).
    Done,
}

pub struct Window {
    range: ByteRange,
    block: u64,
    cap: usize,
    n_blocks: usize,
    head: usize,
    /// `slots[i]` is block `head + i`. Claimed slots always form a prefix, because claims
    /// are made in ascending order and new slots are pushed at the back.
    slots: VecDeque<Slot>,
    claimed_count: usize,
    claimed_bytes: u64,
    peak_claimed: u64,
    /// The failed block with the lowest index, and its error.
    failure: Option<(usize, Error)>,
    failed: bool,
    terminated: bool,
}

impl Window {
    pub fn new(range: ByteRange, block_size: u64, window_blocks: usize) -> Self {
        let block = block_size.max(1);
        let cap = window_blocks.max(1);
        let n_blocks = if range.is_empty() {
            0
        } else {
            range.len().div_ceil(block) as usize
        };
        let mut slots = VecDeque::new();
        for _ in 0..cap.min(n_blocks) {
            slots.push_back(Slot::Unclaimed);
        }
        Self {
            range,
            block,
            cap,
            n_blocks,
            head: 0,
            slots,
            claimed_count: 0,
            claimed_bytes: 0,
            peak_claimed: 0,
            failure: None,
            failed: false,
            terminated: false,
        }
    }

    pub fn n_blocks(&self) -> usize {
        self.n_blocks
    }

    pub fn head(&self) -> usize {
        self.head
    }

    pub fn window_blocks(&self) -> usize {
        self.cap
    }

    /// Byte range of block `idx` (the last block may be short).
    pub fn block_range(&self, idx: usize) -> ByteRange {
        let start = self.range.start.saturating_add(idx as u64 * self.block);
        let end = start.saturating_add(self.block).min(self.range.end);
        ByteRange::new(start.min(end), end)
    }

    pub fn is_failed(&self) -> bool {
        self.failed
    }

    /// True once every block was handed to the consumer.
    pub fn is_done(&self) -> bool {
        self.head >= self.n_blocks
    }

    /// True when no block can ever be claimed again (all claimed, none beyond the window).
    pub fn exhausted(&self) -> bool {
        self.claimed_count == self.slots.len() && self.head + self.slots.len() >= self.n_blocks
    }

    /// Bytes of claimed blocks (in flight or ready): the window's memory upper bound.
    pub fn claimed_bytes(&self) -> u64 {
        self.claimed_bytes
    }

    pub fn peak_claimed_bytes(&self) -> u64 {
        self.peak_claimed
    }

    /// Claims the lowest unclaimed block inside the window.
    pub fn claim_next(&mut self, now: Instant) -> Option<usize> {
        if self.failed || self.terminated || self.claimed_count >= self.slots.len() {
            return None;
        }
        let pos = self.claimed_count;
        let idx = self.head + pos;
        self.slots[pos] = Slot::InFlight {
            since: now,
            copies: 1,
        };
        self.claimed_count += 1;
        self.claimed_bytes += self.block_range(idx).len();
        self.peak_claimed = self.peak_claimed.max(self.claimed_bytes);
        Some(idx)
    }

    /// Stores a fetched block. Returns false (and drops the data) if the block is outside the
    /// window or already ready, e.g. the losing copy of a hedged fetch.
    pub fn complete(&mut self, idx: usize, data: Bytes) -> bool {
        if idx < self.head || idx >= self.head + self.claimed_count {
            return false;
        }
        let pos = idx - self.head;
        match self.slots[pos] {
            Slot::InFlight { .. } => {
                self.slots[pos] = Slot::Ready(data);
                true
            }
            _ => false,
        }
    }

    /// Records a failed copy. Returns true if another copy of the block is still running
    /// (so the failure is not fatal yet).
    pub fn release_copy(&mut self, idx: usize) -> bool {
        if idx < self.head || idx >= self.head + self.claimed_count {
            return true; // block already consumed: a late loser, nothing to do
        }
        let pos = idx - self.head;
        match &mut self.slots[pos] {
            Slot::InFlight { copies, .. } if *copies > 1 => {
                *copies -= 1;
                true
            }
            Slot::Ready(_) => true,
            _ => false,
        }
    }

    /// Sticky failure of block `idx`. No further claims are made, but every block below
    /// `idx` is still delivered first. If several blocks fail, the lowest index wins.
    pub fn fail(&mut self, idx: usize, err: Error) {
        self.failed = true;
        match &self.failure {
            Some((old, _)) if *old <= idx => {}
            _ => self.failure = Some((idx, err)),
        }
    }

    /// Offers the head block for a duplicate fetch if it has been in flight for at least
    /// `after` and has fewer than 2 copies.
    pub fn claim_hedge(&mut self, now: Instant, after: Duration) -> Option<usize> {
        if self.failed || self.terminated {
            return None;
        }
        if let Some(Slot::InFlight { since, copies }) = self.slots.front_mut() {
            if *copies < 2 && now.saturating_duration_since(*since) >= after {
                *copies += 1;
                return Some(self.head);
            }
        }
        None
    }

    /// End-game duplicate: once every block of the range has been claimed, offers the
    /// in-flight block that has been running the longest (and for at least `min_age`) for a
    /// second fetch. Never more than 2 copies of a block.
    pub fn claim_endgame(&mut self, now: Instant, min_age: Duration) -> Option<usize> {
        if self.failed || self.terminated || !self.exhausted() {
            return None;
        }
        let mut best: Option<(usize, Duration)> = None;
        for (pos, slot) in self.slots.iter().enumerate() {
            if let Slot::InFlight { since, copies } = slot {
                let age = now.saturating_duration_since(*since);
                if *copies < 2 && age >= min_age && best.is_none_or(|(_, a)| age > a) {
                    best = Some((pos, age));
                }
            }
        }
        let (pos, _) = best?;
        if let Slot::InFlight { copies, .. } = &mut self.slots[pos] {
            *copies += 1;
        }
        Some(self.head + pos)
    }

    /// Advances the consumer: returns the head block if ready, otherwise the failure (once)
    /// or `Pending`.
    pub fn advance(&mut self) -> Next {
        if self.terminated || self.is_done() {
            return Next::Done;
        }
        if matches!(self.slots.front(), Some(Slot::Ready(_))) {
            let Some(Slot::Ready(data)) = self.slots.pop_front() else {
                return Next::Pending; // unreachable: checked just above
            };
            self.claimed_count -= 1;
            self.claimed_bytes = self.claimed_bytes.saturating_sub(data.len() as u64);
            self.head += 1;
            if self.head + self.slots.len() < self.n_blocks {
                self.slots.push_back(Slot::Unclaimed);
            }
            return Next::Block(data);
        }
        if matches!(&self.failure, Some((fidx, _)) if *fidx <= self.head) {
            if let Some((_, e)) = self.failure.take() {
                self.terminated = true;
                return Next::Failed(e);
            }
        }
        Next::Pending
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn win(len: u64, block: u64, cap: usize) -> Window {
        Window::new(ByteRange::new(0, len), block, cap)
    }

    fn data(w: &Window, idx: usize) -> Bytes {
        Bytes::from(vec![idx as u8; w.block_range(idx).len() as usize])
    }

    fn expect_block(w: &mut Window) -> Bytes {
        match w.advance() {
            Next::Block(b) => b,
            other => panic!("expected block, got {other:?}"),
        }
    }

    #[test]
    fn claims_are_ascending() {
        let mut w = win(100, 10, 4);
        let now = Instant::now();
        assert_eq!(
            (0..4).map(|_| w.claim_next(now)).collect::<Vec<_>>(),
            vec![Some(0), Some(1), Some(2), Some(3)]
        );
    }

    #[test]
    fn never_claims_beyond_window() {
        let mut w = win(100, 10, 3);
        let now = Instant::now();
        for _ in 0..3 {
            assert!(w.claim_next(now).is_some());
        }
        assert_eq!(w.claim_next(now), None);
        assert!(!w.exhausted(), "blocks remain beyond the window");
    }

    #[test]
    fn take_head_pending_until_ready() {
        let mut w = win(30, 10, 3);
        assert!(matches!(w.advance(), Next::Pending));
        let i = w.claim_next(Instant::now()).unwrap();
        assert!(matches!(w.advance(), Next::Pending));
        assert!(w.complete(i, data(&w, i)));
        assert_eq!(expect_block(&mut w).len(), 10);
    }

    #[test]
    fn out_of_order_completion_drains_in_order() {
        let mut w = win(40, 10, 4);
        let now = Instant::now();
        for _ in 0..4 {
            w.claim_next(now);
        }
        for i in [2usize, 0, 3, 1] {
            assert!(w.complete(i, data(&w, i)));
        }
        let got: Vec<u8> = (0..4).map(|_| expect_block(&mut w)[0]).collect();
        assert_eq!(got, vec![0, 1, 2, 3]);
        assert!(matches!(w.advance(), Next::Done));
    }

    #[test]
    fn window_slides_after_take() {
        let mut w = win(60, 10, 2);
        let now = Instant::now();
        assert_eq!(w.claim_next(now), Some(0));
        assert_eq!(w.claim_next(now), Some(1));
        assert_eq!(w.claim_next(now), None);
        w.complete(0, data(&w, 0));
        expect_block(&mut w);
        assert_eq!(w.claim_next(now), Some(2));
        assert_eq!(w.claim_next(now), None);
    }

    #[test]
    fn hedge_only_for_head_and_after_threshold() {
        let mut w = win(30, 10, 3);
        let t0 = Instant::now();
        w.claim_next(t0);
        w.claim_next(t0);
        let after = Duration::from_millis(100);
        assert_eq!(
            w.claim_hedge(t0 + Duration::from_millis(50), after),
            None,
            "too early"
        );
        assert_eq!(
            w.claim_hedge(t0 + Duration::from_millis(150), after),
            Some(0)
        );
        assert_eq!(
            w.claim_hedge(t0 + Duration::from_millis(900), after),
            None,
            "max 2 copies"
        );
        // Block 1 is never offered while it is not the head, even if very old.
        w.complete(0, data(&w, 0));
        assert_eq!(
            w.claim_hedge(t0 + Duration::from_secs(9), after),
            None,
            "head is ready"
        );
    }

    #[test]
    fn endgame_needs_everything_claimed_and_picks_the_oldest() {
        let mut w = win(40, 10, 8); // 4 blocks
        let t0 = Instant::now();
        let min = Duration::from_millis(100);
        w.claim_next(t0 + Duration::from_millis(30)); // block 0, newest
        w.claim_next(t0); // block 1, oldest
        w.claim_next(t0 + Duration::from_millis(10)); // block 2
        let late = t0 + Duration::from_secs(1);
        assert_eq!(
            w.claim_endgame(late, min),
            None,
            "block 3 is still unclaimed"
        );
        w.claim_next(t0 + Duration::from_millis(20)); // block 3
        assert_eq!(w.claim_endgame(late, min), Some(1), "oldest first");
        assert_eq!(w.claim_endgame(late, min), Some(2));
        assert_eq!(w.claim_endgame(late, min), Some(3));
        assert_eq!(w.claim_endgame(late, min), Some(0));
        assert_eq!(w.claim_endgame(late, min), None, "max two copies each");
    }

    #[test]
    fn endgame_respects_min_age_and_skips_ready_blocks() {
        let mut w = win(20, 10, 4);
        let t0 = Instant::now();
        w.claim_next(t0);
        w.claim_next(t0);
        let min = Duration::from_millis(100);
        assert_eq!(w.claim_endgame(t0 + Duration::from_millis(50), min), None);
        w.complete(0, data(&w, 0));
        assert_eq!(w.claim_endgame(t0 + Duration::from_secs(1), min), Some(1));
        assert_eq!(w.claim_endgame(t0 + Duration::from_secs(1), min), None);
    }

    #[test]
    fn duplicate_completion_is_ignored() {
        let mut w = win(20, 10, 2);
        w.claim_next(Instant::now());
        assert!(w.complete(0, Bytes::from_static(b"first_bytes")));
        assert!(!w.complete(0, Bytes::from_static(b"second_bytes")));
        assert_eq!(&expect_block(&mut w)[..], b"first_bytes");
        // Late loser for an already consumed block.
        assert!(!w.complete(0, Bytes::from_static(b"late")));
    }

    #[test]
    fn failure_is_sticky_and_delivered_after_ready_blocks() {
        let mut w = win(60, 10, 6);
        let now = Instant::now();
        for _ in 0..4 {
            w.claim_next(now);
        }
        for i in 0..2 {
            w.complete(i, data(&w, i));
        }
        w.fail(2, Error::Corrupt("boom".into()));
        w.fail(3, Error::Corrupt("second".into())); // higher index: ignored
        assert_eq!(w.claim_next(now), None, "no claims after failure");
        expect_block(&mut w);
        expect_block(&mut w);
        match w.advance() {
            Next::Failed(Error::Corrupt(m)) => assert_eq!(m, "boom"),
            other => panic!("expected failure, got {other:?}"),
        }
        assert!(
            matches!(w.advance(), Next::Done),
            "reported once, then done"
        );
    }

    #[test]
    fn lower_blocks_are_delivered_before_a_later_failure() {
        let mut w = win(60, 10, 6);
        let now = Instant::now();
        for _ in 0..4 {
            w.claim_next(now);
        }
        w.complete(0, data(&w, 0));
        w.fail(3, Error::Corrupt("late".into()));
        expect_block(&mut w);
        assert!(
            matches!(w.advance(), Next::Pending),
            "block 1 is still in flight"
        );
        w.complete(1, data(&w, 1));
        w.complete(2, data(&w, 2));
        expect_block(&mut w);
        expect_block(&mut w);
        assert!(matches!(w.advance(), Next::Failed(_)));
    }

    #[test]
    fn lowest_failing_index_wins() {
        let mut w = win(60, 10, 6);
        w.fail(4, Error::Corrupt("four".into()));
        w.fail(1, Error::Corrupt("one".into()));
        let now = Instant::now();
        assert_eq!(w.claim_next(now), None);
        let mut w2 = win(60, 10, 6);
        w2.claim_next(now);
        w2.claim_next(now);
        w2.fail(1, Error::Corrupt("one".into()));
        w2.fail(0, Error::Corrupt("zero".into()));
        match w2.advance() {
            Next::Failed(Error::Corrupt(m)) => assert_eq!(m, "zero"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn one_block_range() {
        let mut w = win(5, 10, 4);
        assert_eq!(w.n_blocks(), 1);
        assert_eq!(w.block_range(0), ByteRange::new(0, 5));
        assert_eq!(w.claim_next(Instant::now()), Some(0));
        assert_eq!(w.claim_next(Instant::now()), None);
        assert!(w.exhausted());
    }

    #[test]
    fn empty_range_is_done_at_once() {
        let mut w = Window::new(ByteRange::new(7, 7), 10, 4);
        assert_eq!(w.n_blocks(), 0);
        assert!(w.is_done());
        assert_eq!(w.claim_next(Instant::now()), None);
        assert!(matches!(w.advance(), Next::Done));
    }

    #[test]
    fn peak_accounting_tracks_claimed_bytes() {
        let mut w = win(100, 10, 3);
        let now = Instant::now();
        for _ in 0..3 {
            w.claim_next(now);
        }
        assert_eq!(w.claimed_bytes(), 30);
        w.complete(0, data(&w, 0));
        expect_block(&mut w);
        assert_eq!(w.claimed_bytes(), 20);
        w.claim_next(now);
        assert_eq!(w.peak_claimed_bytes(), 30);
        assert!(w.peak_claimed_bytes() <= 3 * 10);
    }

    #[test]
    fn last_block_is_short_and_offsets_respected() {
        let w = Window::new(ByteRange::new(1000, 1025), 10, 4);
        assert_eq!(w.n_blocks(), 3);
        assert_eq!(w.block_range(0), ByteRange::new(1000, 1010));
        assert_eq!(w.block_range(2), ByteRange::new(1020, 1025));
    }

    #[test]
    fn release_copy_distinguishes_hedged_and_sole_failures() {
        let mut w = win(20, 10, 2);
        let t0 = Instant::now();
        w.claim_next(t0);
        assert!(!w.release_copy(0), "sole copy failing is fatal");
        let mut w = win(20, 10, 2);
        w.claim_next(t0);
        w.claim_hedge(t0 + Duration::from_secs(1), Duration::from_millis(1));
        assert!(w.release_copy(0), "one copy remains");
        assert!(!w.release_copy(0), "now the last copy");
    }
}
