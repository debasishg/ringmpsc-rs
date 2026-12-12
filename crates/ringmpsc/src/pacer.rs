use std::time::{Duration, Instant};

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
/// An item that arrives during a wait is seen only when the wait ends: up to
/// the maximum wait later, 500 ns by default. (The thread may also be
/// descheduled, as with any spin loop.) Use a plain [`Backoff`] where that
/// matters more than throughput.
///
/// Very small rings can lose throughput too: a 16-slot ring ran 16% slower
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
    /// Default longest wait. On an M1, 1 and 2 µs gained nothing over it.
    const DEFAULT_MAX_WAIT: Duration = Duration::from_nanos(500);
    /// The first wait after running without one; shorter waits become none.
    const MIN_WAIT: Duration = Duration::from_nanos(64);
    /// After this many empty drains in a row, yield to the OS instead of
    /// spinning, so an idle consumer doesn't keep a producer off its core.
    const YIELD_AFTER: u32 = 64;

    /// A pacer for rings of `ring_capacity` slots.
    ///
    /// A drain counts as full at half of `ring_capacity`, but at most at 1024
    /// items, and no wait is longer than 500 ns. Passing a capacity larger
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
    /// waits at most `max_wait`. Keep `full_batch` at or below half the ring
    /// capacity and any limit on a drain (see [`new`](Self::new)).
    ///
    /// With `full_batch` 0 every drain is full, so it never waits; it still
    /// yields after many empty drains.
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
        self.record(drained);
        if self.empty_drains > Self::YIELD_AFTER {
            crate::sync::yield_now();
        } else if !self.wait.is_zero() {
            // Timed, not a count of spin hints: one hint takes a few to over
            // a hundred cycles depending on the CPU, and the maximum wait is
            // a promise about time.
            let start = Instant::now();
            while start.elapsed() < self.wait {
                crate::sync::spin_loop();
            }
        }
    }

    /// Updates `wait` and `empty_drains` for a drain of `drained` items.
    #[inline]
    fn record(&mut self, drained: usize) {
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
    fn any_item_restarts_the_count_of_empty_drains() {
        let mut pacer = DrainPacer::new(4096);
        for _ in 0..=DrainPacer::YIELD_AFTER {
            pacer.record(0);
        }
        assert!(pacer.empty_drains > DrainPacer::YIELD_AFTER);
        pacer.record(1);
        assert_eq!(pacer.empty_drains, 0);
    }

    #[test]
    fn the_full_batch_fits_the_ring() {
        for (capacity, full_batch) in [(1, 1), (2, 1), (16, 8), (2048, 1024), (65536, 1024)] {
            assert_eq!(DrainPacer::new(capacity).full_batch, full_batch);
        }
    }
}
