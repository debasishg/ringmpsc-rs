use std::time::{Duration, Instant};

#[derive(Debug, PartialEq, Eq)]
enum PaceAction {
    Continue,
    Spin(Duration),
    Yield,
}

/// Paces a consumer's polling: waits between drains that come back small,
/// and stops waiting while they come back full.
///
/// A consumer that drains again as soon as a drain returns takes one or two
/// items at a time from producers that commit small batches, and each such
/// drain pulls the producer's cache lines away from it. A short wait lets a
/// batch build up, which moves more items per second (#60). [`Backoff`]
/// doesn't help there: it waits only after an *empty* drain.
///
/// Call [`pace`](Self::pace) after every drain, empty ones included, with the
/// number of items it returned. It works with any drain method of
/// [`Consumer`](crate::Consumer), [`Ring`](crate::Ring) or the stack types,
/// because it sees only the count.
///
/// # The trade
///
/// The default spin target is capped at 500 ns. Clock resolution, spin
/// hints and preemption can make the actual delay longer. After sustained
/// inactivity the consumer yields to the scheduler, with no time bound.
/// Use a plain [`Backoff`] to avoid pacing nonempty drains.
///
/// Very small rings can lose throughput too: a 16-slot ring ran 23% slower
/// paced on an M1, because its producer fills it during a wait.
///
/// # Example
///
/// ```
/// use ringmpsc_rs::{Channel, Config, DrainPacer};
///
/// let config = Config::new(12, 1, false);
/// let channel = Channel::<u64>::new(config);
/// let producer = channel.register().expect("first producer");
/// let mut consumer = channel.consumer().expect("only consumer");
///
/// let sender = std::thread::spawn(move || {
///     for i in 0..1000 {
///         assert!(producer.push(i), "the ring holds 4096");
///     }
/// });
///
/// let mut pacer = DrainPacer::new(config.capacity());
/// let mut received = 0;
/// while received < 1000 {
///     let n = consumer.consume_all(|_item| { /* handle it */ });
///     received += n;
///     pacer.pace(n);
/// }
/// sender.join().expect("sender thread");
/// ```
///
/// [`Backoff`]: crate::Backoff
#[derive(Debug, Clone)]
pub struct DrainPacer {
    /// A drain of at least this many items counts as full.
    full_batch: usize,
    /// Upper bound of `wait`.
    max_wait: Duration,
    /// How long the next call to `pace` waits, unless it yields.
    wait: Duration,
    /// Empty drains in a row.
    empty_drains: u32,
}

impl DrainPacer {
    /// Default cap on the full batch. On an M1, 1024 beat 64 and 256 with
    /// 1-slot and 32-slot reservations (#60).
    const MAX_FULL_BATCH: usize = 1024;
    /// Default maximum spin target. On an M1, 1 and 2 µs gained nothing over it.
    const DEFAULT_MAX_WAIT: Duration = Duration::from_nanos(500);
    /// The first wait after running without one; shorter waits become none.
    const MIN_WAIT: Duration = Duration::from_nanos(64);
    /// After this many empty drains in a row, yield to the OS instead of
    /// spinning, so an idle consumer doesn't keep a producer off its core.
    const YIELD_AFTER: u32 = 64;

    /// A pacer for rings of `ring_capacity` slots.
    ///
    /// A drain counts as full at half of `ring_capacity`, but at most at 1024
    /// items. The maximum spin target is 500 ns. Passing a capacity larger
    /// than the real one makes the consumer wait while producers sit blocked
    /// on full rings.
    ///
    /// If each drain is limited, as with `consume_all_up_to(max, ..)`, pass
    /// the smaller of the capacity and `max`. Otherwise a drain that stopped
    /// at `max` could count as small, and the consumer would wait with items
    /// ready.
    #[must_use]
    pub const fn new(ring_capacity: usize) -> Self {
        let half = ring_capacity / 2;
        let full_batch = if half > Self::MAX_FULL_BATCH {
            Self::MAX_FULL_BATCH
        } else if half == 0 {
            1
        } else {
            half
        };
        Self::with_limits(full_batch, Self::DEFAULT_MAX_WAIT)
    }

    /// A pacer that counts a drain of `full_batch` items or more as full, and
    /// caps the spin target at `max_wait`. Keep `full_batch` at or below half the ring
    /// capacity and any limit on a drain (see [`new`](Self::new)).
    ///
    /// A zero `full_batch` or [`Duration::ZERO`] disables timed spinning.
    /// Both still yield after 64 consecutive empty drains. Scheduler delays
    /// and spin overshoot are outside the cap.
    #[must_use]
    pub const fn with_limits(full_batch: usize, max_wait: Duration) -> Self {
        Self {
            full_batch,
            max_wait,
            wait: Duration::ZERO,
            empty_drains: 0,
        }
    }

    /// Waits as long as the recent drains call for. Call it after every
    /// drain, with the number of items that drain returned.
    ///
    /// The wait doubles after each drain smaller than a full batch, up to the
    /// maximum, and halves after each full one, down to none. It spins; after
    /// 64 empty drains in a row it yields to the OS instead.
    #[inline]
    pub fn pace(&mut self, drained: usize) {
        match self.record(drained) {
            PaceAction::Continue => {}
            PaceAction::Yield => crate::sync::yield_now(),
            PaceAction::Spin(target) => {
                let start = Instant::now();
                while start.elapsed() < target {
                    crate::sync::spin_loop();
                }
            }
        }
    }

    /// Decide separately from executing so tests need no wall clock.
    #[inline]
    fn record(&mut self, drained: usize) -> PaceAction {
        self.empty_drains = if drained == 0 {
            self.empty_drains.saturating_add(1)
        } else {
            0
        };
        self.wait = if drained >= self.full_batch {
            let halved = self.wait / 2;
            if halved < Self::MIN_WAIT {
                Duration::ZERO
            } else {
                halved
            }
        } else {
            self.wait
                .saturating_mul(2)
                .max(Self::MIN_WAIT)
                .min(self.max_wait)
        };
        if self.empty_drains > Self::YIELD_AFTER {
            PaceAction::Yield
        } else if self.wait.is_zero() {
            PaceAction::Continue
        } else {
            PaceAction::Spin(self.wait)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_drains_raise_the_wait_to_the_maximum_only() {
        let mut pacer = DrainPacer::with_limits(8, Duration::from_nanos(500));
        let waits: Vec<u128> = (0..6)
            .map(|_| {
                pacer.record(7);
                pacer.wait.as_nanos()
            })
            .collect();
        assert_eq!(waits, [64, 128, 256, 500, 500, 500]);
    }

    #[test]
    fn full_drains_bring_the_wait_back_to_none() {
        let mut pacer = DrainPacer::with_limits(8, Duration::from_nanos(500));
        for _ in 0..4 {
            pacer.record(1);
        }
        let waits: Vec<u128> = (0..4)
            .map(|_| {
                pacer.record(8);
                pacer.wait.as_nanos()
            })
            .collect();
        assert_eq!(waits, [250, 125, 0, 0]);
    }

    #[test]
    fn a_maximum_below_the_first_wait_is_respected() {
        let mut pacer = DrainPacer::with_limits(8, Duration::from_nanos(10));
        pacer.record(0);
        assert_eq!(pacer.wait, Duration::from_nanos(10));
        let mut never = DrainPacer::with_limits(8, Duration::ZERO);
        never.record(0);
        assert_eq!(never.wait, Duration::ZERO);
    }

    #[test]
    fn yields_on_the_65th_empty_drain_and_resumes_on_progress() {
        for (mut pacer, last) in [
            (
                DrainPacer::new(4096),
                PaceAction::Spin(Duration::from_nanos(500)),
            ),
            (
                DrainPacer::with_limits(0, Duration::MAX),
                PaceAction::Continue,
            ),
            (
                DrainPacer::with_limits(8, Duration::ZERO),
                PaceAction::Continue,
            ),
        ] {
            for _ in 0..63 {
                pacer.record(0);
            }
            assert_eq!(pacer.record(0), last);
            assert_eq!(pacer.record(0), PaceAction::Yield);
            assert_eq!(pacer.record(0), PaceAction::Yield);
            assert_eq!(pacer.record(1), last);
            assert_eq!(pacer.record(0), last);
        }
    }

    #[test]
    fn doubling_saturates_even_at_duration_max() {
        let mut pacer = DrainPacer::with_limits(2, Duration::MAX);
        for _ in 0..100 {
            pacer.record(1);
        }
        assert_eq!(pacer.record(1), PaceAction::Spin(Duration::MAX));
    }

    #[test]
    fn alternating_small_and_full_drains_recover_immediately() {
        let mut pacer = DrainPacer::new(16);
        for _ in 0..4 {
            assert_eq!(pacer.record(7), PaceAction::Spin(Duration::from_nanos(64)));
            assert_eq!(pacer.record(8), PaceAction::Continue);
        }
    }

    #[test]
    fn bounded_drains_stop_spinning_with_a_backlog() {
        use crate::{Channel, Config};
        let config = Config::new(12, 1, false);
        let channel = Channel::<u32>::new(config);
        let producer = channel.register().expect("first producer");
        let mut consumer = channel.consumer().expect("only consumer");
        let limit = 32;
        let mut pacer = DrainPacer::new(config.capacity().min(limit));
        for _ in 0..4 {
            pacer.record(consumer.consume_all_up_to(limit, |_| unreachable!()));
        }
        for i in 0..128 {
            assert!(producer.push(i));
        }
        for target in [250, 125, 0, 0] {
            let n = consumer.consume_all_up_to(limit, |_| {});
            assert_eq!(n, limit);
            let expected = if target == 0 {
                PaceAction::Continue
            } else {
                PaceAction::Spin(Duration::from_nanos(target))
            };
            assert_eq!(pacer.record(n), expected);
        }
    }

    #[test]
    fn the_full_batch_fits_the_ring() {
        for (capacity, full_batch) in [(1, 1), (2, 1), (16, 8), (2048, 1024), (65536, 1024)] {
            assert_eq!(DrainPacer::new(capacity).full_batch, full_batch);
        }
    }
}
