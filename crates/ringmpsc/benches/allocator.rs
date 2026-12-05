//! Benchmarks comparing allocator strategies.
//!
//! Measures throughput for:
//! - `HeapAllocator` (default, Box<[`MaybeUninit`<T>]>)
//! - `AlignedAllocator<128>` (128-byte cache-line alignment)
//!
//! Every consumer adds its items into a checksum that is checked against
//! what the producers sent, and the threaded cases time only the transfer,
//! not spawning or joining threads (see `common/mod.rs`, #60).
//!
//! Run with: `cargo bench -p ringmpsc-rs --bench allocator`

mod common;

use common::{expected_checksum, timed_round, Checksum};
use criterion::{black_box, criterion_group, criterion_main, Criterion, Throughput};
use ringmpsc_rs::{AlignedAllocator, Backoff, BufferAllocator, Channel, Config, HeapAllocator, Ring};
use std::time::Duration;

const MSG_COUNT: u64 = 5_000_000;
const BATCH_SIZE: usize = 1024;

// =============================================================================
// Single-threaded: reserve/commit/consume cycle (no threading overhead)
// =============================================================================

/// One round of the single-threaded cycle on `ring`.
fn single_thread_round<A: BufferAllocator>(ring: &mut Ring<u32, A>) -> u64 {
    let mut sent = 0u64;
    let mut received = 0u64;
    let mut sum = Checksum::default();

    while received < MSG_COUNT {
        while sent < MSG_COUNT && sent - received < 60000 {
            let want = BATCH_SIZE.min((MSG_COUNT - sent) as usize);
            if let Some(mut r) = ring.reserve(want) {
                let len = r.len();
                r.extend((0..len).map(|i| black_box((sent + i as u64) as u32)));
                r.commit();
                sent += len as u64;
            } else {
                break;
            }
        }

        received += ring.consume_batch(|v| sum.add(*v)) as u64;
    }

    assert_eq!(sum, expected_checksum(MSG_COUNT, 1), "items lost or repeated");
    received
}

fn bench_single_thread(c: &mut Criterion) {
    let mut group = c.benchmark_group("single_thread");
    group.throughput(Throughput::Elements(MSG_COUNT));

    // HeapAllocator (default)
    group.bench_function("heap", |b| {
        let mut ring = Ring::<u32>::new(Config::default());
        b.iter(|| single_thread_round(&mut ring));
    });

    // AlignedAllocator<128> (cache-line aligned)
    group.bench_function("aligned_128", |b| {
        let mut ring =
            Ring::<u32, AlignedAllocator<128>>::new_in(Config::default(), AlignedAllocator::<128>);
        b.iter(|| single_thread_round(&mut ring));
    });

    group.finish();
}

// =============================================================================
// Threaded: `producers` producer threads, consumer on the bench thread
// =============================================================================

/// Runs `iters` rounds of `producers` producers sending `per_producer` items
/// each through a channel using `alloc`, and returns the time spent in the
/// transfers.
fn time_rounds<A>(iters: u64, config: Config, alloc: &A, producers: usize, per_producer: u64) -> Duration
where
    A: BufferAllocator + Clone + 'static,
{
    let total = per_producer * producers as u64;
    let mut elapsed = Duration::ZERO;
    for _ in 0..iters {
        let channel = Channel::<u32, A>::new_in(config, alloc.clone());
        let senders: Vec<_> = (0..producers)
            .map(|k| {
                let mut producer = channel.register().expect("register producer");
                // Disjoint value ranges (see `expected_checksum`).
                let base = k as u64 * per_producer;
                move || {
                    let mut sent = 0u64;
                    let mut backoff = Backoff::new();
                    while sent < per_producer {
                        let want = BATCH_SIZE.min((per_producer - sent) as usize);
                        if let Some(mut r) = producer.reserve(want) {
                            let len = r.len();
                            r.extend((0..len).map(|i| (base + sent + i as u64) as u32));
                            r.commit();
                            sent += len as u64;
                            backoff.reset();
                        } else {
                            backoff.snooze();
                        }
                    }
                }
            })
            .collect();

        let mut consumer = channel.consumer().expect("no other consumer exists");
        let mut sum = Checksum::default();
        let (time, received) = timed_round(senders, total, || consumer.consume_all(|v| sum.add(*v)));
        assert_eq!(received, total, "a producer stopped early");
        assert_eq!(
            sum,
            expected_checksum(total, 1),
            "items lost or repeated"
        );
        elapsed += time;
    }
    elapsed
}

fn bench_spsc_threaded(c: &mut Criterion) {
    let mut group = c.benchmark_group("spsc_threaded");
    group.throughput(Throughput::Elements(MSG_COUNT));

    group.bench_function("heap", |b| {
        b.iter_custom(|iters| time_rounds(iters, Config::default(), &HeapAllocator, 1, MSG_COUNT));
    });

    group.bench_function("aligned_128", |b| {
        b.iter_custom(|iters| {
            time_rounds(iters, Config::default(), &AlignedAllocator::<128>, 1, MSG_COUNT)
        });
    });

    group.finish();
}

fn bench_mpsc(c: &mut Criterion) {
    let mut group = c.benchmark_group("mpsc_allocator");
    let per_producer = 1_000_000u64;
    let num_producers = 4;
    group.throughput(Throughput::Elements(per_producer * num_producers as u64));
    let config = Config::new(16, 16, false);

    group.bench_function("heap_4P", |b| {
        b.iter_custom(|iters| time_rounds(iters, config, &HeapAllocator, num_producers, per_producer));
    });

    group.bench_function("aligned_128_4P", |b| {
        b.iter_custom(|iters| {
            time_rounds(iters, config, &AlignedAllocator::<128>, num_producers, per_producer)
        });
    });

    group.finish();
}

criterion_group!(benches, bench_single_thread, bench_spsc_threaded, bench_mpsc);
criterion_main!(benches);
