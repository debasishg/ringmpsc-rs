//! Aggregate throughput of N independent SPSC channels.
//!
//! Each of the N producers has its own one-producer channel and its own
//! consumer thread, so this measures how N SPSC pipes scale side by side,
//! not MPSC: no consumer ever drains more than one ring. The MPSC figures
//! come from `scaling_benchmark` and the criterion benches.
//!
//! Consumers add every item into a checksum that is checked against what the
//! producers sent, so the slot reads can't be optimised away. The clock
//! starts once all 2N threads are running, before any producer writes (see
//! `common::StartGate`), and stops when the last consumer has received its
//! items; spawning and joining are not timed (#60).

// Producer and consumer handles are taken here, before any thread waits at
// the barrier: a thread that panicked before reaching it would leave every
// other thread waiting there forever.

#[path = "../benches/common/mod.rs"]
mod common;

use common::{expected_checksum, Checksum, StartGate};
use ringmpsc_rs::{Channel, Config};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::Instant;

const MSG_PER_PRODUCER: u64 = 500_000_000; // 500M messages per producer
const BATCH_SIZE: usize = 32_768; // 32K batch

fn run_benchmark(num_producers: usize) {
    // One single-producer channel per producer/consumer pair, so each consumer
    // owns its channel's `Consumer` and drains a dedicated ring.
    let config = Config::new(16, 1, false); // 64K ring
    let channels: Vec<Arc<Channel<u32>>> = (0..num_producers)
        .map(|_| Arc::new(Channel::new(config)))
        .collect();

    // Every producer and consumer thread, plus this one.
    let start_line = Arc::new(Barrier::new(2 * num_producers + 1));
    let gate = Arc::new(StartGate::default());

    // N consumer threads, one per channel. Each returns when its last item
    // arrived, how many it received, and their checksum.
    let consumer_handles: Vec<_> = channels
        .iter()
        .map(|ch| {
            let ch = Arc::clone(ch);
            let start_line = Arc::clone(&start_line);
            let mut consumer = ch.consumer().expect("fatal: one consumer per channel");
            thread::spawn(move || {
                let ring = ch.get_ring(0).expect("fatal: channel has one ring");
                let mut consumed = 0u64;
                let mut sum = Checksum::default();
                start_line.wait();

                while consumed < MSG_PER_PRODUCER {
                    let n = consumer.consume_all(|v| sum.add(*v)) as u64;
                    consumed += n;
                    // The producer closes the channel when it is done (or
                    // panics), so an empty closed ring means it stopped early.
                    if n == 0 {
                        if ring.is_closed() && ring.is_empty() {
                            break;
                        }
                        thread::yield_now();
                    }
                }
                (Instant::now(), consumed, sum)
            })
        })
        .collect();

    // N producer threads
    let producer_handles: Vec<_> = channels
        .iter()
        .map(|ch| {
            let ch = Arc::clone(ch);
            let start_line = Arc::clone(&start_line);
            let gate = Arc::clone(&gate);
            let mut producer = ch.register().expect("fatal: register producer");
            thread::spawn(move || {
                // Close on the way out, panicking or not, so the consumer
                // doesn't wait forever.
                struct CloseOnDrop(Arc<Channel<u32>>);
                impl Drop for CloseOnDrop {
                    fn drop(&mut self) {
                        self.0.close();
                    }
                }
                let _close = CloseOnDrop(ch);
                let mut sent = 0u64;
                start_line.wait();
                gate.wait();

                while sent < MSG_PER_PRODUCER {
                    let want = BATCH_SIZE.min((MSG_PER_PRODUCER - sent) as usize);
                    loop {
                        if let Some(mut r) = producer.reserve(want) {
                            let n = r.len();
                            // Write straight into the ring's slots
                            r.extend((0..n).map(|i| (sent + i as u64) as u32));
                            sent += n as u64;
                            r.commit();
                            break;
                        }
                        thread::yield_now();
                    }
                }
            })
        })
        .collect();

    start_line.wait();
    let start = Instant::now();
    gate.open();

    for handle in producer_handles {
        handle.join().expect("fatal: producer thread panicked");
    }
    let results: Vec<_> = consumer_handles
        .into_iter()
        .map(|h| h.join().expect("fatal: consumer thread panicked"))
        .collect();

    let end = results.iter().map(|r| r.0).max().expect("fatal: at least one consumer");
    let duration = end.duration_since(start);
    let total_consumed: u64 = results.iter().map(|r| r.1).sum();
    for (_, consumed, sum) in &results {
        assert_eq!(*consumed, MSG_PER_PRODUCER, "fatal: a producer stopped early");
        assert_eq!(*sum, expected_checksum(MSG_PER_PRODUCER, 1), "fatal: items lost or repeated");
    }

    let throughput = total_consumed as f64 / duration.as_secs_f64();

    println!(
        "| {:9} | {:12.2} | {:8.1} |",
        format!("{num_producers} × SPSC"),
        throughput / 1_000_000_000.0,
        total_consumed as f64 / 1_000_000.0
    );
}

fn main() {
    println!();
    println!("═══════════════════════════════════════════════════════════════════════════════");
    println!("║              RINGMPSC-RS - N INDEPENDENT SPSC CHANNELS                      ║");
    println!("═══════════════════════════════════════════════════════════════════════════════");
    println!("Config:   {}M msgs/producer, batch={}, ring=64K slots", MSG_PER_PRODUCER / 1_000_000, BATCH_SIZE);
    println!("Pattern:  N producers × N consumers, one channel per pair (not MPSC)\n");

    println!("┌───────────┬──────────────┬──────────┐");
    println!("│ Conf      │ Throughput   │ Total M  │");
    println!("├───────────┼──────────────┼──────────┤");

    for n in [1, 2, 4, 6, 8] {
        run_benchmark(n);
    }

    println!("└───────────┴──────────────┴──────────┘");
    println!("\nThroughput in billion messages per second, summed over all channels.");
    println!("═══════════════════════════════════════════════════════════════════════════════\n");
}
