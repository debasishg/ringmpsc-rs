//! Single-thread drain throughput: how fast `consume_batch` moves items out
//! of a full ring (#60, #68).
//!
//! The other benches pass items to a no-op or `black_box` consumer and fold
//! the drain into a producer-consumer round trip, so they barely see the
//! drain loop. Here each iteration fills `RINGS` rings of `CAP` `u32` without
//! timing it, then times draining all of them with a summing handler, so
//! only the consume path is measured.
//!
//! Cases, for the heap `Ring` and, with `--features stack-ring`, `StackRing`:
//! - `aligned`: `head` starts at slot 0, so a batch never wraps.
//! - `wraps`: `head` starts at slot `CAP / 2`, so every batch crosses the
//!   end of the buffer and the drain takes two runs.
//!
//! One timed region covers `RINGS` drains so the timer's own cost (about
//! 14 ns per `Instant` pair on an M5 Pro, against about 125 ns to drain one
//! ring) is spread across them. The rings total 64 KB, which fits in L1 on
//! Apple cores but not on most x86 cores, where these figures include L2
//! reads.
//!
//! Run with: `cargo bench -p ringmpsc-rs --features stack-ring --bench drain`

use criterion::{black_box, criterion_group, criterion_main, Criterion, Throughput};
use ringmpsc_rs::{Config, Ring};
use std::time::{Duration, Instant};

/// log2 of each ring's capacity.
const CAP_BITS: u8 = 12;
/// Slots per ring, and the number of items one drain moves: the ring is full.
const CAP: usize = 1 << CAP_BITS;
/// Rings drained in one timed region.
const RINGS: usize = 4;

/// `head` offset for each case: 0 never wraps; `CAP / 2` always wraps.
const CASES: [(&str, usize); 2] = [("aligned", 0), ("wraps", CAP / 2)];

fn bench_heap(c: &mut Criterion) {
    let mut group = c.benchmark_group("drain/heap");
    group.throughput(Throughput::Elements((CAP * RINGS) as u64));
    let items: Vec<u32> = (0..CAP as u32).collect();

    for (name, offset) in CASES {
        group.bench_function(name, |b| {
            let mut rings: Vec<Ring<u32>> = (0..RINGS)
                .map(|_| Ring::new(Config::new(CAP_BITS, 1, false)))
                .collect();
            for ring in &mut rings {
                fill_heap(ring, &items[..offset]);
                ring.consume_batch(|_| {});
            }

            b.iter_custom(|iters| {
                let mut elapsed = Duration::ZERO;
                let mut sum = 0u32;
                for _ in 0..iters {
                    for ring in &mut rings {
                        fill_heap(ring, &items);
                    }
                    let start = Instant::now();
                    for ring in &mut rings {
                        let n = ring.consume_batch(|x| sum = sum.wrapping_add(*x));
                        debug_assert_eq!(n, CAP);
                    }
                    elapsed += start.elapsed();
                }
                black_box(sum);
                elapsed
            });
        });
    }
    group.finish();
}

/// Sends all of `items`, which must fit in the free space.
fn fill_heap(ring: &mut Ring<u32>, items: &[u32]) {
    let mut sent = 0;
    while sent < items.len() {
        let n = ring.send(&items[sent..]);
        assert!(n > 0, "the ring has room for the whole batch");
        sent += n;
    }
}

#[cfg(feature = "stack-ring")]
fn bench_stack(c: &mut Criterion) {
    use ringmpsc_rs::StackRing;

    /// Commits `count` items, which must fit in the free space.
    fn fill(ring: &StackRing<u32, CAP>, count: usize) {
        let mut done = 0;
        while done < count {
            // Safety: the bench thread makes every producer call on each
            // ring, so they are ordered (INV-SW-01), and it writes only the
            // `len` slots the reservation returned, which may be fewer than
            // asked for (INV-RES-01) and are free, so no item is overwritten
            // (INV-INIT-02).
            unsafe {
                let (ptr, len) = ring
                    .reserve(count - done)
                    .expect("the ring has room for the whole batch");
                for i in 0..len {
                    ptr.add(i).write((done + i) as u32);
                }
                ring.commit(len);
                done += len;
            }
        }
    }

    let mut group = c.benchmark_group("drain/stack");
    group.throughput(Throughput::Elements((CAP * RINGS) as u64));

    for (name, offset) in CASES {
        group.bench_function(name, |b| {
            let rings: Vec<Box<StackRing<u32, CAP>>> =
                (0..RINGS).map(|_| Box::new(StackRing::new())).collect();
            for ring in &rings {
                fill(ring, offset);
                // Safety: the bench thread makes every consumer call on the
                // ring (INV-SW-02), and the slots consumed were committed by
                // `fill` (INV-INIT-01).
                unsafe { ring.consume_batch(|_| {}) };
            }

            b.iter_custom(|iters| {
                let mut elapsed = Duration::ZERO;
                let mut sum = 0u32;
                for _ in 0..iters {
                    for ring in &rings {
                        fill(ring, CAP);
                    }
                    let start = Instant::now();
                    for ring in &rings {
                        // Safety: as above, the bench thread is the ring's
                        // only consumer (INV-SW-02), and `fill` committed
                        // every slot consumed (INV-INIT-01).
                        let n = unsafe { ring.consume_batch(|x| sum = sum.wrapping_add(*x)) };
                        debug_assert_eq!(n, CAP);
                    }
                    elapsed += start.elapsed();
                }
                black_box(sum);
                elapsed
            });
        });
    }
    group.finish();
}

#[cfg(feature = "stack-ring")]
criterion_group!(benches, bench_heap, bench_stack);
#[cfg(not(feature = "stack-ring"))]
criterion_group!(benches, bench_heap);
criterion_main!(benches);
