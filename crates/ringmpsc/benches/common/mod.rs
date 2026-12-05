//! Timing and checksum helpers shared by the threaded benches and the
//! `bench_final` and `scaling_benchmark` binaries (#60).
//!
//! Two problems with the earlier benches:
//! - A consumer that ignores its items (`consume_all(|_| {})`) lets the
//!   compiler drop the slot reads, so a drain of `u32` became a single
//!   `head = tail` store. A `black_box(item)` per item reads them, but an
//!   A/A run of identical code differed by 34%. The consumers here add every
//!   item into a [`Checksum`] instead, and the checksum is compared with
//!   the sum the producers sent, which also catches lost or repeated items.
//! - Spawning and joining threads inside the timed region added 64–75 µs to
//!   runs of about 200 µs. [`timed_round`] starts the clock only once every
//!   producer thread is running, and stops it before joining them.
//!
//! Each bench target compiles this module on its own and uses only part of
//! it, hence the `dead_code` allowance.

#![allow(dead_code)]

use ringmpsc_rs::Backoff;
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

/// Checksum of `producers` producers that each sent `(0..per_producer)` as
/// `u32`, each value `lanes` times.
#[must_use]
pub fn expected_checksum(per_producer: u64, producers: u64, lanes: u64) -> Checksum {
    // Every bench sends fewer than 2^32 items per producer, so `i as u32`
    // never wraps and the sum of 0..n is n(n-1)/2.
    assert!(per_producer <= 1 << 32, "items would wrap as u32");
    let one = per_producer * per_producer.saturating_sub(1) / 2;
    Checksum(one.wrapping_mul(producers).wrapping_mul(lanes))
}

/// Runs one round of `producers` against a consumer on the calling thread
/// and returns the time it took and the number of items received.
///
/// Each producer closure gets its own thread. The clock starts once every
/// one of them is running and stops as soon as `drain` has returned
/// `expected` items in total, so neither spawning nor joining is timed.
/// The consumer backs off (spin, then yield) while nothing arrives.
///
/// If every producer had finished before a drain that found nothing, the
/// loop stops waiting. Checking `is_finished` before the drain, not after,
/// matters: otherwise a producer could commit its last items and exit
/// between an empty drain and the check, and the loop would stop with those
/// items still in the ring. The producers are then joined, which re-raises
/// a producer's panic, and drained until empty, because `is_finished`
/// doesn't order a producer's last commit but the join does, and `drain`
/// may take only part of what is left (`consume_all_up_to`). If the count
/// returned is still below `expected`, a producer stopped early, and the
/// caller's assertion reports it.
pub fn timed_round<P>(producers: Vec<P>, expected: u64, mut drain: impl FnMut() -> usize) -> (Duration, u64)
where
    P: FnOnce() + Send + 'static,
{
    let start_line = Arc::new(Barrier::new(producers.len() + 1));
    let handles: Vec<JoinHandle<()>> = producers
        .into_iter()
        .map(|produce| {
            let start_line = Arc::clone(&start_line);
            thread::spawn(move || {
                start_line.wait();
                produce();
            })
        })
        .collect();

    start_line.wait();
    let start = Instant::now();
    let mut received = 0u64;
    let mut backoff = Backoff::new();
    while received < expected {
        let finished = handles.iter().all(JoinHandle::is_finished);
        let n = drain();
        received += n as u64;
        if n > 0 {
            backoff.reset();
        } else if finished {
            break;
        } else {
            backoff.snooze();
        }
    }
    let elapsed = start.elapsed();

    for handle in handles {
        handle.join().expect("producer thread panicked");
    }
    while received < expected {
        let n = drain();
        if n == 0 {
            break;
        }
        received += n as u64;
    }
    (elapsed, received)
}
