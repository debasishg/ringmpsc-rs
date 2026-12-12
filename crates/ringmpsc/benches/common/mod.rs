//! Timing and checksum helpers shared by the threaded benches and the
//! `bench_final` and `scaling_benchmark` binaries (#60).
//!
//! Two problems with the earlier benches:
//! - A consumer that ignores its items (`consume_all(|_| {})`) lets the
//!   compiler drop the slot reads, so a drain of `u32` became a single
//!   `head = tail` store. A `black_box(item)` per item reads them, but an
//!   A/A run of identical code differed by 34%. The consumers here add every
//!   item into a [`Checksum`] instead, and the count and checksum are
//!   compared with what the producers sent (see [`expected_checksum`] for
//!   what that catches).
//! - Spawning and joining threads inside the timed region added 64–75 µs to
//!   runs of about 200 µs. [`timed_round`] starts the clock only once every
//!   producer thread is running, holds the producers at a [`StartGate`]
//!   until it has, and stops it before joining them.
//!
//! Each bench target compiles this module on its own and uses only part of
//! it, hence the `dead_code` allowance.

#![allow(dead_code)]

use ringmpsc_rs::Backoff;
use std::hint;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Wrapping sum of every item a consumer received.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Checksum(pub u64);

impl Checksum {
    /// Adds one `u32` item.
    #[inline]
    pub fn add(&mut self, x: u32) {
        self.0 = self.0.wrapping_add(u64::from(x));
    }

    /// Adds every lane of a `[u64; N]` item.
    #[inline]
    pub fn add_lanes<const N: usize>(&mut self, x: &[u64; N]) {
        for lane in x {
            self.0 = self.0.wrapping_add(*lane);
        }
    }
}

/// Checksum of the values `0..total`, each sent `lanes` times.
///
/// Producer `k` of a round sends `k * per_producer ..` so that the producers'
/// value ranges are disjoint and together cover `0..total`. With the item
/// count checked as well, a lost or repeated item fails the run unless
/// another error cancels it exactly, and a repeat in one ring can't cancel
/// a loss at the same position in another, as it could if every producer
/// sent `0..per_producer`.
#[must_use]
pub fn expected_checksum(total: u64, lanes: u64) -> Checksum {
    // Every value must fit in a `u32` without wrapping, so the sum of
    // 0..total is total(total-1)/2, which fits in a u64.
    assert!(total <= 1 << 32, "values would wrap as u32");
    let sum = total * total.saturating_sub(1) / 2;
    Checksum(sum.wrapping_mul(lanes))
}

/// Holds threads that passed a [`Barrier`] until the timing thread has read
/// the clock.
///
/// `Barrier::wait` releases its waiters in no fixed order, so a producer
/// could wake first and fill its ring before the timing thread took
/// `Instant::now()`, which made a short run look faster. Producers call
/// [`StartGate::wait`] after the barrier; the timing thread reads the clock
/// and then calls [`StartGate::open`]. The wait spins, but only for the few
/// nanoseconds between the barrier and the clock read.
#[derive(Debug, Default)]
pub struct StartGate(AtomicBool);

impl StartGate {
    /// Lets every waiting thread through.
    pub fn open(&self) {
        self.0.store(true, Ordering::Release);
    }

    /// Returns once [`StartGate::open`] has been called.
    pub fn wait(&self) {
        while !self.0.load(Ordering::Acquire) {
            hint::spin_loop();
        }
    }
}

/// Runs one round of `producers` against a consumer on the calling thread
/// and returns the time it took and the number of items received.
///
/// Each producer closure gets its own thread. The clock starts once every
/// one of them is running, and they start producing only after that (see
/// [`StartGate`]). It stops as soon as `drain` has returned `expected` items
/// in total, so neither spawning nor joining is timed. The consumer backs
/// off (spin, then yield) while nothing arrives.
///
/// If every producer had finished before a drain that found nothing, the
/// loop stops waiting. Checking `is_finished` before the drain, not after,
/// matters: otherwise a producer could commit its last items and exit
/// between an empty drain and the check, and the loop would stop with those
/// items still in the ring. The producers are then joined, which re-raises
/// a producer's panic, and drained until empty, because `is_finished`
/// doesn't order a producer's last commit but the join does, and `drain`
/// may take only part of what is left (`consume_all_up_to`). On that path
/// the clock runs until the last drain, so items drained after the join are
/// timed too (along with the join, which is the lesser error). If the count
/// returned is still below `expected`, a producer stopped early, and the
/// caller's assertion reports it.
pub fn timed_round<P>(producers: Vec<P>, expected: u64, drain: impl FnMut() -> usize) -> (Duration, u64)
where
    P: FnOnce() + Send + 'static,
{
    let mut backoff = Backoff::new();
    timed_round_with(producers, expected, drain, |n| {
        if n > 0 {
            backoff.reset();
        } else {
            backoff.snooze();
        }
    })
}

/// [`timed_round`] with the consumer's waiting replaced: `wait(n)` runs after
/// each drain that returned `n` items and left the round unfinished.
pub fn timed_round_with<P>(
    producers: Vec<P>,
    expected: u64,
    mut drain: impl FnMut() -> usize,
    mut wait: impl FnMut(usize),
) -> (Duration, u64)
where
    P: FnOnce() + Send + 'static,
{
    let start_line = Arc::new(Barrier::new(producers.len() + 1));
    let gate = Arc::new(StartGate::default());
    let handles: Vec<JoinHandle<()>> = producers
        .into_iter()
        .map(|produce| {
            let start_line = Arc::clone(&start_line);
            let gate = Arc::clone(&gate);
            thread::spawn(move || {
                start_line.wait();
                gate.wait();
                produce();
            })
        })
        .collect();

    start_line.wait();
    let start = Instant::now();
    gate.open();
    let mut received = 0u64;
    let mut elapsed = None;
    while received < expected {
        let finished = handles.iter().all(JoinHandle::is_finished);
        let n = drain();
        received += n as u64;
        if received >= expected {
            elapsed = Some(start.elapsed());
        } else if n == 0 && finished {
            break;
        } else {
            wait(n);
        }
    }

    for handle in handles {
        handle.join().expect("fatal: producer thread panicked");
    }
    while received < expected {
        let n = drain();
        if n == 0 {
            break;
        }
        received += n as u64;
    }
    (elapsed.unwrap_or_else(|| start.elapsed()), received)
}
