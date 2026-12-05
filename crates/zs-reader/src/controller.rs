//! AIMD controller for the number of active connections. Pure: it sees one `Sample` per
//! interval and answers with a target. Time is counted in samples, not read from a clock.

/// Samples to stay quiet after a throttling event (10 s at the default 2 s interval).
pub const HOLD_SAMPLES: u32 = 5;
const STEP: usize = 2;
/// Relative gain that justifies another step.
const GROW_GAIN: f64 = 0.10;
/// Below this gain the last step was useless and is taken back.
const USELESS_GAIN: f64 = 0.05;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Sample {
    pub bytes_per_sec: f64,
    /// 429 and 503 answers seen in the interval.
    pub errors_429_503: u32,
    pub timeouts: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Decision {
    pub target_workers: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    /// Next sample sets the baseline and takes a step.
    Probe,
    /// A step was taken; the next sample judges it.
    Judging { before: usize },
    /// Settled; only throttling signals change anything.
    Frozen,
}

#[derive(Clone, Debug)]
pub struct Controller {
    max: usize,
    current: usize,
    baseline: f64,
    phase: Phase,
    hold: u32,
}

impl Controller {
    /// `start` is clamped to `1..=max`.
    pub fn new(max: usize, start: usize) -> Self {
        let max = max.max(1);
        Self {
            max,
            current: start.clamp(1, max),
            baseline: 0.0,
            phase: Phase::Probe,
            hold: 0,
        }
    }

    pub fn target(&self) -> usize {
        self.current
    }

    pub fn on_sample(&mut self, s: Sample) -> Decision {
        let throttled = s.errors_429_503 > 0 || s.timeouts > 0;
        if self.hold > 0 {
            // Errors during the hold are echoes of the overload we already reacted to.
            self.hold -= 1;
            if self.hold == 0 {
                self.phase = Phase::Probe;
            }
            return self.decision();
        }
        if throttled {
            self.current = (self.current / 2).max(1);
            self.hold = HOLD_SAMPLES;
            self.phase = Phase::Probe;
            return self.decision();
        }
        match self.phase {
            Phase::Frozen => {}
            Phase::Probe => {
                self.baseline = s.bytes_per_sec;
                self.step_up();
            }
            Phase::Judging { before } => {
                let gain = if self.baseline > 0.0 {
                    (s.bytes_per_sec - self.baseline) / self.baseline
                } else {
                    1.0
                };
                if gain >= GROW_GAIN {
                    self.baseline = s.bytes_per_sec;
                    self.step_up();
                } else if gain < USELESS_GAIN {
                    self.current = before;
                    self.phase = Phase::Frozen;
                } else {
                    self.phase = Phase::Frozen; // small but real gain: keep the step
                }
            }
        }
        self.decision()
    }

    fn step_up(&mut self) {
        let next = (self.current + STEP).min(self.max);
        if next == self.current {
            self.phase = Phase::Frozen;
        } else {
            self.phase = Phase::Judging {
                before: self.current,
            };
            self.current = next;
        }
    }

    fn decision(&self) -> Decision {
        Decision {
            target_workers: self.current,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const R: f64 = 1_000_000.0;

    /// Runs the controller against a server whose throughput is `curve(workers)`.
    fn run(c: &mut Controller, samples: usize, curve: impl Fn(usize) -> f64) -> Vec<usize> {
        let mut seen = Vec::new();
        for _ in 0..samples {
            let t = curve(c.target());
            seen.push(
                c.on_sample(Sample {
                    bytes_per_sec: t,
                    ..Sample::default()
                })
                .target_workers,
            );
        }
        seen
    }

    #[test]
    fn linear_to_six_then_flat_settles_between_six_and_eight() {
        let mut c = Controller::new(16, 4);
        let seen = run(&mut c, 20, |n| R * n.min(6) as f64);
        let end = *seen.last().unwrap();
        assert!((6..=8).contains(&end), "{seen:?}");
    }

    #[test]
    fn server_capped_at_four_channels_settles_near_four() {
        let mut c = Controller::new(16, 4);
        let seen = run(&mut c, 20, |n| R * n.min(4) as f64);
        let end = *seen.last().unwrap();
        assert!((4..=5).contains(&end), "{seen:?}");
    }

    #[test]
    fn unlimited_server_climbs_to_the_maximum_and_never_beyond() {
        let mut c = Controller::new(10, 4);
        let seen = run(&mut c, 30, |n| R * n as f64);
        assert_eq!(*seen.last().unwrap(), 10, "{seen:?}");
        assert!(seen.iter().all(|&n| (1..=10).contains(&n)));
    }

    #[test]
    fn a_burst_of_429s_halves_holds_and_then_recovers() {
        let mut c = Controller::new(16, 4);
        run(&mut c, 6, |n| R * n as f64);
        let before = c.target();
        assert!(before >= 8, "{before}");
        let d = c.on_sample(Sample {
            bytes_per_sec: R,
            errors_429_503: 3,
            timeouts: 0,
        });
        assert_eq!(d.target_workers, before / 2);
        // Held for HOLD_SAMPLES samples, even with good throughput and more errors.
        for _ in 0..HOLD_SAMPLES {
            let d = c.on_sample(Sample {
                bytes_per_sec: R * 100.0,
                errors_429_503: 1,
                timeouts: 0,
            });
            assert_eq!(d.target_workers, before / 2);
        }
        let seen = run(&mut c, 10, |n| R * n as f64);
        assert!(*seen.last().unwrap() > before / 2, "{seen:?}");
    }

    #[test]
    fn timeouts_count_and_the_floor_is_one() {
        let mut c = Controller::new(16, 3);
        let mut last = 3;
        for _ in 0..40 {
            last = c
                .on_sample(Sample {
                    bytes_per_sec: 0.0,
                    errors_429_503: 0,
                    timeouts: 2,
                })
                .target_workers;
            assert!(last >= 1);
        }
        assert_eq!(last, 1);
    }

    #[test]
    fn start_is_clamped_and_max_one_stays_put() {
        assert_eq!(Controller::new(2, 9).target(), 2);
        let mut c = Controller::new(1, 1);
        let seen = run(&mut c, 5, |n| R * n as f64);
        assert!(seen.iter().all(|&n| n == 1));
    }

    #[test]
    fn a_frozen_controller_does_not_oscillate() {
        let mut c = Controller::new(16, 4);
        run(&mut c, 10, |n| R * n.min(6) as f64);
        let settled = c.target();
        let seen = run(&mut c, 30, |n| R * n.min(6) as f64);
        assert!(seen.iter().all(|&n| n == settled), "{seen:?}");
    }
}
