//! `Channel` throughput: single-thread `push`, and threaded SPSC, MPSC,
//! consumer batch sizes, 64-byte items, and single-item pushes into a small
//! ring, plus a paced consumer (`DrainPacer`) against one that only backs off,
//! and its latency when idle.
//!
//! Throughput consumers add their items into a checksum that is checked against
//! what the producers sent, and only the transfer is timed, not spawning or
//! joining threads (see `common/mod.rs`, #60). Waiting threads back off
//! (spin, then yield) instead of spinning. Figures recorded before those
//! changes are not directly comparable with later runs.
//!
//! Run with: `cargo bench -p ringmpsc-rs --bench throughput`

mod common;

use common::{expected_checksum, timed_round, timed_round_with, Checksum};
use criterion::{criterion_group, criterion_main, BenchmarkId, Criterion, Throughput};
use ringmpsc_rs::{Backoff, Channel, Config, DrainPacer, Producer};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

const MSG_PER_PRODUCER: u64 = 10_000_000; // 10M messages per producer
const BATCH_SIZE: usize = 4096; // Batch size for zero-copy operations

/// Sends `base..base + count` as `u32` in reservations of up to `batch`
/// slots.
fn produce_u32(mut producer: Producer<u32>, base: u64, count: u64, batch: usize) {
    let mut sent = 0u64;
    let mut backoff = Backoff::new();
    while sent < count {
        let want = batch.min((count - sent) as usize);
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

/// Runs `iters` rounds of `producers` producers sending `per_producer` items
/// each in batches of `batch`, drained with `consume_all_up_to(drain_max)`
/// (`None`: `consume_all`), and returns the time spent in the transfers.
/// The consumer backs off after empty drains only.
fn time_u32_rounds(
    iters: u64,
    config: Config,
    producers: usize,
    per_producer: u64,
    batch: usize,
    drain_max: Option<usize>,
) -> Duration {
    time_u32_rounds_with(iters, config, producers, per_producer, batch, drain_max, false)
}

/// [`time_u32_rounds`]; with `paced`, the consumer waits with a
/// [`DrainPacer`] instead of backing off.
fn time_u32_rounds_with(
    iters: u64,
    config: Config,
    producers: usize,
    per_producer: u64,
    batch: usize,
    drain_max: Option<usize>,
    paced: bool,
) -> Duration {
    let total = per_producer * producers as u64;
    let mut elapsed = Duration::ZERO;
    for _ in 0..iters {
        let channel = Channel::<u32>::new(config);
        let senders: Vec<_> = (0..producers)
            .map(|k| {
                let producer = channel.register().expect("register producer");
                // Disjoint value ranges (see `expected_checksum`).
                let base = k as u64 * per_producer;
                move || produce_u32(producer, base, per_producer, batch)
            })
            .collect();

        let mut consumer = channel.consumer().expect("no other consumer exists");
        let mut sum = Checksum::default();
        let drain = || match drain_max {
            Some(max) => consumer.consume_all_up_to(max, |v| sum.add(*v)),
            None => consumer.consume_all(|v| sum.add(*v)),
        };
        let (time, received) = if paced {
            let largest = drain_max.unwrap_or(usize::MAX);
            let mut pacer = DrainPacer::new(config.capacity().min(largest));
            timed_round_with(senders, total, drain, |n| pacer.pace(n))
        } else {
            timed_round(senders, total, drain)
        };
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

fn bench_spsc(c: &mut Criterion) {
    let mut group = c.benchmark_group("spsc");
    group.throughput(Throughput::Elements(MSG_PER_PRODUCER));

    group.bench_function("single_producer_consumer", |b| {
        b.iter_custom(|iters| {
            time_u32_rounds(iters, Config::default(), 1, MSG_PER_PRODUCER, BATCH_SIZE, None)
        });
    });

    group.finish();
}

fn bench_mpsc(c: &mut Criterion) {
    let mut group = c.benchmark_group("mpsc");

    for num_producers in [2usize, 4, 8] {
        let total_msgs = MSG_PER_PRODUCER * num_producers as u64;
        group.throughput(Throughput::Elements(total_msgs));

        // The id keeps its historical `{n}P_{n}C` name so criterion's saved
        // baselines still line up, but there is one consumer.
        group.bench_with_input(
            BenchmarkId::from_parameter(format!("{num_producers}P_{num_producers}C")),
            &num_producers,
            |b, &n| {
                let config = Config::new(16, n.max(16), false);
                b.iter_custom(|iters| {
                    time_u32_rounds(iters, config, n, MSG_PER_PRODUCER, BATCH_SIZE, None)
                });
            },
        );
    }

    group.finish();
}

fn bench_batch_sizes(c: &mut Criterion) {
    let mut group = c.benchmark_group("batch_sizes");
    group.throughput(Throughput::Elements(MSG_PER_PRODUCER));

    for batch_size in [256usize, 1024, 4096, 16384] {
        group.bench_with_input(
            BenchmarkId::from_parameter(format!("batch_{batch_size}")),
            &batch_size,
            |b, &batch| {
                b.iter_custom(|iters| {
                    time_u32_rounds(iters, Config::default(), 1, MSG_PER_PRODUCER, batch, Some(batch))
                });
            },
        );
    }

    group.finish();
}

fn bench_zero_copy(c: &mut Criterion) {
    let mut group = c.benchmark_group("zero_copy");

    let msgs = 1_000_000u64;
    group.throughput(Throughput::Elements(msgs));

    // Zero-copy reserve/commit pattern
    group.bench_function("reserve_commit", |b| {
        b.iter_custom(|iters| {
            let mut elapsed = Duration::ZERO;
            for _ in 0..iters {
                let channel = Channel::<[u64; 8]>::new(Config::default());
                let mut producer = channel.register().expect("register producer");

                let sender = move || {
                    let mut sent = 0u64;
                    let mut backoff = Backoff::new();
                    while sent < msgs {
                        let want = 1024.min((msgs - sent) as usize);
                        if let Some(mut r) = producer.reserve(want) {
                            let len = r.len();
                            r.extend((0..len).map(|i| [(sent + i as u64); 8]));
                            r.commit();
                            sent += len as u64;
                            backoff.reset();
                        } else {
                            backoff.snooze();
                        }
                    }
                };

                let mut consumer = channel.consumer().expect("no other consumer exists");
                let mut sum = Checksum::default();
                let (time, received) =
                    timed_round(vec![sender], msgs, || consumer.consume_all(|v| sum.add_lanes(v)));
                assert_eq!(received, msgs, "producer stopped early");
                assert_eq!(sum, expected_checksum(msgs, 8), "items lost or repeated");
                elapsed += time;
            }
            elapsed
        });
    });

    group.finish();
}

fn bench_contention(c: &mut Criterion) {
    let mut group = c.benchmark_group("contention");

    // Test with high contention: many producers, small ring
    let config = Config::new(12, 16, false); // 4K slots
    let msgs = 100_000u64;

    for num_producers in [4usize, 8] {
        let total = msgs * num_producers as u64;
        group.throughput(Throughput::Elements(total));

        group.bench_with_input(
            BenchmarkId::from_parameter(format!("{num_producers}P_small_ring")),
            &num_producers,
            |b, &n| {
                // One item per reservation.
                b.iter_custom(|iters| time_u32_rounds(iters, config, n, msgs, 1, None));
            },
        );
    }

    group.finish();
}

/// What counting costs (#60): SPSC with small reservations, where the
/// per-commit and per-drain counter updates are a large share of the work,
/// with `enable_metrics` off and on.
fn bench_metrics(c: &mut Criterion) {
    let mut group = c.benchmark_group("metrics");
    let msgs = 2_000_000u64;
    group.throughput(Throughput::Elements(msgs));

    for batch in [32usize, 1] {
        for enabled in [false, true] {
            let id = format!("batch_{batch}/{}", if enabled { "on" } else { "off" });
            group.bench_function(id, |b| {
                let config = Config::new(16, 1, enabled);
                b.iter_custom(|iters| time_u32_rounds(iters, config, 1, msgs, batch, None));
            });
        }
    }

    group.finish();
}

/// Single-item `push` on one thread, then a drain of what was pushed: the
/// producer's own path with no other core touching its lines, so each
/// push's `reserve` and `commit` are the whole cost (#60, shadow indices).
fn bench_push(c: &mut Criterion) {
    const ROUND: u32 = 1024;
    let mut group = c.benchmark_group("push");
    group.throughput(Throughput::Elements(u64::from(ROUND)));

    group.bench_function("single_thread", |b| {
        let channel = Channel::<u32>::new(Config::new(12, 1, false));
        let producer = channel.register().expect("register producer");
        let mut consumer = channel.consumer().expect("no other consumer exists");
        let expected = expected_checksum(u64::from(ROUND), 1);
        b.iter(|| {
            for v in 0..ROUND {
                assert!(producer.push(std::hint::black_box(v)), "ring full or closed");
            }
            let mut sum = Checksum::default();
            let drained = consumer.consume_all(|v| sum.add(*v));
            assert_eq!(drained, ROUND as usize, "items lost");
            assert_eq!(sum, expected, "items lost or repeated");
        });
    });

    group.finish();
}

/// [`DrainPacer`] against backing off after empty drains only (#60), over
/// small and large reservations, and a 16-slot ring, where a full batch is
/// far below the pacer's usual 1024.
fn bench_polling(c: &mut Criterion) {
    let mut group = c.benchmark_group("polling");

    // (name, config, producers, items per producer, slots per reservation)
    let cases = [
        ("1P_batch_1", Config::new(16, 1, false), 1usize, 2_000_000u64, 1usize),
        ("1P_batch_32", Config::new(16, 1, false), 1, 2_000_000, 32),
        ("4P_batch_1", Config::new(12, 16, false), 4, 100_000, 1),
        ("8P_batch_1", Config::new(12, 16, false), 8, 100_000, 1),
        ("1P_batch_4096", Config::new(16, 1, false), 1, MSG_PER_PRODUCER, BATCH_SIZE),
        ("2P_batch_4096", Config::new(16, 16, false), 2, MSG_PER_PRODUCER, BATCH_SIZE),
        ("4P_batch_4096", Config::new(16, 16, false), 4, MSG_PER_PRODUCER, BATCH_SIZE),
        ("8P_batch_4096", Config::new(16, 16, false), 8, MSG_PER_PRODUCER, BATCH_SIZE),
        ("16_slot_ring", Config::new(4, 1, false), 1, 1_000_000, 1),
    ];
    for (name, config, producers, per_producer, batch) in cases {
        group.throughput(Throughput::Elements(per_producer * producers as u64));
        for paced in [false, true] {
            let id = format!("{name}/{}", if paced { "paced" } else { "backoff" });
            group.bench_function(id, |b| {
                b.iter_custom(|iters| {
                    time_u32_rounds_with(iters, config, producers, per_producer, batch, None, paced)
                });
            });
        }
    }

    let count = 2_000_000;
    group.throughput(Throughput::Elements(count));
    for paced in [false, true] {
        let policy = if paced { "paced" } else { "backoff" };
        group.bench_function(BenchmarkId::new("1P_drain_limit_32", policy), |b| {
            b.iter_custom(|iters| {
                time_u32_rounds_with(
                    iters,
                    Config::new(16, 1, false),
                    1,
                    count,
                    4096,
                    Some(32),
                    paced,
                )
            });
        });
    }
    group.finish();
}

/// Signal shutdown even if the producer panics inside Criterion.
struct StopOnDrop(Arc<AtomicBool>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

const ACK_TIMEOUT: Duration = Duration::from_secs(5);

fn wait_for_ack(acked: &AtomicU64, sent: u64, start: Instant, handle: &thread::JoinHandle<()>) {
    let mut spins = 0u32;
    while acked.load(Ordering::Acquire) < sent {
        std::hint::spin_loop();
        spins = spins.wrapping_add(1);
        // Keep clock and thread checks off the usual acknowledgement path.
        if spins.is_multiple_of(4096) {
            assert!(
                !handle.is_finished(),
                "consumer exited before acknowledging item {sent}"
            );
            assert!(
                start.elapsed() < ACK_TIMEOUT,
                "timed out waiting for item {sent}"
            );
        }
    }
}

/// Time from the first push through acknowledgement of the entire burst.
/// Random gaps keep pushes from falling into step with the consumer's polls.
fn bench_idle_latency(c: &mut Criterion) {
    let mut group = c.benchmark_group("idle_latency");
    // (case, minimum gap in ns, gap range in ns, pushes per exchange)
    for (case, min_gap, spread, burst) in [
        ("short", 2_000, 8_000u32, 1),
        ("sustained", 50_000, 50_000, 1),
        ("sparse", 500_000, 1_500_000, 1),
        ("burst_32", 50_000, 50_000, 32),
    ] {
        for paced in [false, true] {
            let policy = if paced { "paced" } else { "backoff" };
            let mut samples = Vec::new();
            group.bench_function(BenchmarkId::new(case, policy), |b| {
                let config = Config::new(12, 1, false);
                let channel = Channel::<u32>::new(config);
                let producer = channel.register().expect("register producer");
                let mut consumer = channel.consumer().expect("no other consumer exists");
                let acked = Arc::new(AtomicU64::new(0));
                let stop = StopOnDrop(Arc::new(AtomicBool::new(false)));
                let (ready, started) = std::sync::mpsc::sync_channel(1);
                let handle = {
                    let (acked, stop) = (Arc::clone(&acked), Arc::clone(&stop.0));
                    thread::spawn(move || {
                        let mut received = 0u64;
                        let mut backoff = Backoff::new();
                        let mut pacer = DrainPacer::new(config.capacity());
                        ready.send(()).expect("producer still waiting");
                        while !stop.load(Ordering::Relaxed) {
                            let n = consumer.consume_all(|v| {
                                std::hint::black_box(*v);
                            });
                            if n > 0 {
                                received += n as u64;
                                acked.store(received, Ordering::Release);
                            }
                            if paced {
                                pacer.pace(n);
                            } else if n > 0 {
                                backoff.reset();
                            } else {
                                backoff.snooze();
                            }
                        }
                    })
                };
                started
                    .recv_timeout(ACK_TIMEOUT)
                    .expect("consumer failed to start");
                let mut sent = 0u64;
                let mut seed = 1u32;
                b.iter_custom(|iters| {
                    let mut elapsed = Duration::ZERO;
                    for _ in 0..iters {
                        // xorshift32
                        seed ^= seed << 13;
                        seed ^= seed >> 17;
                        seed ^= seed << 5;
                        let gap = Duration::from_nanos(min_gap + u64::from(seed % spread));
                        let idle = Instant::now();
                        while idle.elapsed() < gap {
                            std::hint::spin_loop();
                        }
                        let start = Instant::now();
                        for _ in 0..burst {
                            assert!(producer.push(1), "ring full or closed");
                        }
                        sent += burst;
                        wait_for_ack(&acked, sent, start, &handle);
                        let latency = start.elapsed();
                        elapsed += latency;
                        samples.push(latency);
                    }
                    elapsed
                });
                drop(stop);
                handle.join().expect("consumer thread");
            });
            // Criterion also calls the routine during warm-up. Skip filtered
            // cases and single-exchange smoke tests.
            if samples.len() >= 100 {
                samples.sort_unstable();
                let percentile = |p: usize| samples[(samples.len() * p).div_ceil(100) - 1];
                println!(
                    "idle_latency/{case}/{policy} ({} exchanges including warm-up): p50 {:?}, p95 {:?}, p99 {:?}",
                    samples.len(), percentile(50), percentile(95), percentile(99)
                );
            }
        }
    }
    group.finish();
}

criterion_group!(
    benches,
    bench_push,
    bench_spsc,
    bench_mpsc,
    bench_batch_sizes,
    bench_zero_copy,
    bench_contention,
    bench_metrics,
    bench_polling,
    bench_idle_latency
);
criterion_main!(benches);
