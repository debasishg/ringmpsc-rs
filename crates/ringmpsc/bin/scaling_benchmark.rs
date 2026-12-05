//! MPSC scaling: N producers into one channel, drained by one consumer.
//!
//! The consumer adds every item into a checksum that is checked against what
//! the producers sent, so the slot reads can't be optimised away, and only
//! the transfer is timed, not spawning or joining threads (#60).

#[path = "../benches/common/mod.rs"]
mod common;

use common::{expected_checksum, timed_round, Checksum};
use ringmpsc_rs::{Backoff, Channel, Config};

const MSG_PER_PRODUCER: u64 = 500_000_000;
const BATCH_SIZE: usize = 32_768;

fn benchmark_config(num_producers: usize) {
    println!("\n{num_producers} Producer(s) × 1 Consumer");
    println!("{}", "=".repeat(50));

    let config = Config::new(16, num_producers, false);
    let channel = Channel::<u32>::new(config);

    let producers: Vec<_> = (0..num_producers)
        .map(|k| {
            let mut producer = channel.register().expect("fatal: register producer");
            // Disjoint value ranges (see `expected_checksum`).
            let base = k as u64 * MSG_PER_PRODUCER;
            move || {
                let mut sent = 0u64;
                let mut backoff = Backoff::new();
                while sent < MSG_PER_PRODUCER {
                    let want = BATCH_SIZE.min((MSG_PER_PRODUCER - sent) as usize);
                    if let Some(mut r) = producer.reserve(want) {
                        let len = r.len();
                        r.extend((0..len).map(|i| (base + sent + i as u64) as u32));
                        sent += len as u64;
                        r.commit();
                        backoff.reset();
                    } else {
                        backoff.snooze();
                    }
                }
            }
        })
        .collect();

    let total_messages = (num_producers as u64) * MSG_PER_PRODUCER;
    let mut consumer = channel.consumer().expect("fatal: no other consumer exists");
    let mut sum = Checksum::default();
    let (duration, total) = timed_round(producers, total_messages, || {
        consumer.consume_all_up_to(BATCH_SIZE, |v| sum.add(*v))
    });
    assert_eq!(total, total_messages, "fatal: a producer stopped early");
    assert_eq!(sum, expected_checksum(total_messages, 1), "fatal: items lost or repeated");

    let throughput = total_messages as f64 / duration.as_secs_f64();
    let per_producer = throughput / num_producers as f64;

    println!("  Total messages:   {total_messages}");
    println!("  Duration:         {duration:.2?}");
    println!("  Total throughput: {:.2} B/s ({:.2} M/s)",
             throughput / 1_000_000_000.0,
             throughput / 1_000_000.0);
    println!("  Per producer:     {:.2} M/s", per_producer / 1_000_000.0);
}

fn main() {
    println!("\nRingMPSC Scaling Benchmark");
    println!("==========================");
    println!("Messages per producer: {MSG_PER_PRODUCER}");
    println!("Batch size: {BATCH_SIZE}");
    println!("Ring capacity: 65536 slots");

    for num_producers in [1, 2, 4, 6, 8] {
        benchmark_config(num_producers);
    }

    println!("\n{}", "=".repeat(50));
    println!("Benchmark complete!");
}
