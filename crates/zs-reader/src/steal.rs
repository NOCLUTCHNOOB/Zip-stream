//! Sub-block stealing: when a worker is idle and nothing is left to claim, take the tail of
//! a block that a slow channel is still downloading. Pure decision logic.

use std::time::Duration;

/// Smallest remainder worth splitting.
pub const MIN_REMAINING: u64 = 512 * 1024;
/// Split points are rounded up to this alignment (offset within the block).
pub const ALIGN: u64 = 64 * 1024;
/// A block must have been running this long before its rate is trusted.
pub const MIN_AGE: Duration = Duration::from_millis(200);

/// What the scheduler knows about one in-flight block.
#[derive(Clone, Copy, Debug)]
pub struct Candidate {
    pub block: usize,
    pub len: u64,
    /// Bytes of the block received so far (contiguous from its start).
    pub received: u64,
    pub elapsed: Duration,
    /// False once split, while a hedge copy runs, or after a failure.
    pub stealable: bool,
    /// True while fewer than two copies of the block run (a duplicate is still allowed).
    pub hedgeable: bool,
    /// Where the block would end if it was already cut (`len` otherwise).
    pub limit: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StealPlan {
    pub block: usize,
    /// Offset within the block: the victim keeps `[0, split_at)`, the thief fetches
    /// `[split_at, len)`.
    pub split_at: u64,
}

fn round_up(x: u64, to: u64) -> u64 {
    x.div_ceil(to) * to
}

/// `idle_rate` is the throughput (bytes/s) an idle worker is expected to reach.
pub fn pick_steal(cands: &[Candidate], idle_rate: f64) -> Option<StealPlan> {
    if idle_rate <= 0.0 || !idle_rate.is_finite() {
        return None;
    }
    let mut best: Option<(StealPlan, f64)> = None;
    for c in cands {
        if !c.stealable || c.received == 0 || c.elapsed < MIN_AGE {
            continue;
        }
        let end = c.limit.min(c.len);
        let remaining = end.saturating_sub(c.received);
        if remaining < MIN_REMAINING {
            continue;
        }
        let rate = c.received as f64 / c.elapsed.as_secs_f64();
        let eta = remaining as f64 / rate;
        let idle_eta = remaining as f64 / idle_rate;
        if eta <= 2.0 * idle_eta {
            continue;
        }
        let split_at = round_up(c.received + remaining / 2, ALIGN);
        if split_at >= end || split_at < c.received {
            continue;
        }
        let plan = StealPlan {
            block: c.block,
            split_at,
        };
        if best.is_none_or(|(_, e)| eta > e) {
            best = Some((plan, eta));
        }
    }
    best.map(|(p, _)| p)
}

/// Projected-finish hedging: duplicate the whole block when the idle worker would, on its
/// own, deliver it more than twice as fast as the current fetch can finish what is left.
/// Complements `pick_steal` for blocks that cannot (or should not) be split, such as a
/// victim that is slow but already cut short. Returns the block to duplicate.
pub fn pick_hedge(cands: &[Candidate], idle_rate: f64) -> Option<usize> {
    if idle_rate <= 0.0 || !idle_rate.is_finite() {
        return None;
    }
    let mut best: Option<(usize, f64)> = None;
    for c in cands {
        if !c.hedgeable || c.received == 0 || c.elapsed < MIN_AGE {
            continue;
        }
        let end = c.limit.min(c.len);
        let remaining = end.saturating_sub(c.received);
        if remaining == 0 {
            continue;
        }
        let rate = c.received as f64 / c.elapsed.as_secs_f64();
        let eta = remaining as f64 / rate;
        let duplicate_eta = c.len as f64 / idle_rate;
        if eta > 2.0 * duplicate_eta && best.is_none_or(|(_, e)| eta > e) {
            best = Some((c.block, eta));
        }
    }
    best.map(|(b, _)| b)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: u64 = 1024 * 1024;
    const FAST: f64 = 10.0 * 1024.0 * 1024.0;

    fn cand(block: usize, len: u64, received: u64, secs: f64) -> Candidate {
        Candidate {
            block,
            len,
            received,
            elapsed: Duration::from_secs_f64(secs),
            stealable: true,
            hedgeable: true,
            limit: len,
        }
    }

    #[test]
    fn split_point_is_aligned_and_inside_the_remainder() {
        // 100 KiB received of 4 MiB at 100 KiB/s (slow): remaining ~3.9 MiB.
        let p = pick_steal(&[cand(7, 4 * MIB, 100 * 1024, 1.0)], FAST).unwrap();
        assert_eq!(p.block, 7);
        assert_eq!(p.split_at % ALIGN, 0);
        let remaining = 4 * MIB - 100 * 1024;
        let ideal = 100 * 1024 + remaining / 2;
        assert!(p.split_at >= ideal && p.split_at < ideal + ALIGN, "{p:?}");
    }

    #[test]
    fn nothing_is_stolen_below_the_minimum_remainder() {
        let c = cand(0, MIB, MIB - MIN_REMAINING + 1, 5.0);
        assert_eq!(pick_steal(&[c], FAST), None);
        let c = cand(0, MIB, MIB - MIN_REMAINING, 5.0);
        // exactly the minimum, victim very slow: allowed only if the split stays inside
        assert!(pick_steal(&[c], FAST).is_some());
    }

    #[test]
    fn no_steal_when_the_victim_is_already_fast_enough() {
        // victim at 8 MiB/s vs an idle worker at 10 MiB/s: not more than twice slower
        let c = cand(0, 8 * MIB, MIB, 0.125);
        assert_eq!(pick_steal(&[c], FAST), None);
        // exactly twice slower is still not "more than twice"
        let c = cand(0, 8 * MIB, MIB, 0.2);
        assert_eq!(pick_steal(&[c], FAST * 0.5), None);
    }

    #[test]
    fn young_unstealable_and_idle_blocks_are_skipped() {
        let slow = |c: Candidate| pick_steal(&[c], FAST);
        let mut c = cand(0, 4 * MIB, 10_000, 1.0);
        c.elapsed = Duration::from_millis(100);
        assert_eq!(slow(c), None, "too young");
        let mut c = cand(0, 4 * MIB, 10_000, 1.0);
        c.stealable = false;
        assert_eq!(slow(c), None, "already split or hedged");
        let c = cand(0, 4 * MIB, 0, 1.0);
        assert_eq!(slow(c), None, "no progress yet: that is a job for hedging");
        assert_eq!(pick_steal(&[cand(0, 4 * MIB, 10_000, 1.0)], 0.0), None);
    }

    #[test]
    fn the_slowest_victim_is_chosen_and_a_cut_block_is_not_taken_twice() {
        let a = cand(1, 4 * MIB, 200 * 1024, 1.0);
        let b = cand(2, 4 * MIB, 50 * 1024, 1.0);
        let p = pick_steal(&[a, b], FAST).unwrap();
        assert_eq!(p.block, 2);
        // After the steal the block is no longer stealable, and its limit is the split.
        let mut b2 = b;
        b2.stealable = false;
        b2.limit = p.split_at;
        let p2 = pick_steal(&[a, b2], FAST).unwrap();
        assert_eq!(p2.block, 1, "never the same tail twice");
    }

    #[test]
    fn a_cut_victim_is_measured_against_its_new_end() {
        let mut c = cand(0, 4 * MIB, 100 * 1024, 1.0);
        c.limit = 100 * 1024 + MIN_REMAINING - 1;
        assert_eq!(pick_steal(&[c], FAST), None);
    }

    #[test]
    fn hedge_picks_a_slow_block_even_when_it_cannot_be_split() {
        let mut c = cand(3, 4 * MIB, 100 * 1024, 1.0); // 100 KiB/s
        c.stealable = false; // already cut
        c.limit = 100 * 1024 + 20 * 1024; // little left: not stealable anyway
        assert_eq!(pick_steal(&[c], FAST), None);
        assert_eq!(
            pick_hedge(&[c], FAST),
            None,
            "20 KiB left finishes in 0.2 s: duplicating 4 MiB would be slower"
        );
        let mut c = cand(3, 4 * MIB, 100 * 1024, 1.0);
        c.stealable = false;
        c.limit = 2 * MIB;
        assert_eq!(pick_hedge(&[c], FAST), Some(3));
    }

    #[test]
    fn hedge_skips_fast_young_unhedgeable_and_stalled_blocks() {
        let fast_victim = cand(0, 4 * MIB, 4 * MIB - 1000, 0.5);
        assert_eq!(pick_hedge(&[fast_victim], FAST), None);
        let mut young = cand(0, 4 * MIB, 1000, 1.0);
        young.elapsed = Duration::from_millis(50);
        assert_eq!(pick_hedge(&[young], FAST), None);
        let mut full = cand(0, 4 * MIB, 1000, 1.0);
        full.hedgeable = false;
        assert_eq!(pick_hedge(&[full], FAST), None);
        assert_eq!(
            pick_hedge(&[cand(0, 4 * MIB, 0, 1.0)], FAST),
            None,
            "no data: age rule"
        );
    }
}
