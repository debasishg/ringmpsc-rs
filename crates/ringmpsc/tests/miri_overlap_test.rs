//! Minimal two-thread tests whose producer and consumer are live at the *same
//! time*, sized to be tractable under Miri.
//!
//! The existing concurrent tests don't serve this purpose: `test_concurrent_stress`
//! overlaps but pushes 400k items, and `test_fifo_ordering_multi_producer` joins
//! every producer before it consumes, so nothing ever overlaps.
//!
//! Run with:
//!
//! ```text
//! MIRIFLAGS="-Zmiri-preemption-rate=0.1" \
//!   cargo +nightly-2026-09-17 miri test --test miri_overlap_test
//!
//! MIRIFLAGS="-Zmiri-tree-borrows -Zmiri-preemption-rate=0.1" \
//!   cargo +nightly-2026-09-17 miri test --test miri_overlap_test
//! ```

use ringmpsc_rs::{Channel, Config, Consumer};
use std::sync::Arc;
use std::thread;

#[test]
fn spsc_producer_and_consumer_overlap() {
    const ITEMS: u64 = 24;

    // 8 slots against 24 items: the producer must block and wait for the
    // consumer to drain, which is what forces the two to be live together.
    let config = Config::new(3, 1, false);
    let channel = Arc::new(Channel::<u64>::new(config));

    let ch = Arc::clone(&channel);
    let producer = thread::spawn(move || {
        let p = ch.register().unwrap();
        for i in 0..ITEMS {
            while !p.push(i) {
                thread::yield_now();
            }
        }
    });

    let ch = Arc::clone(&channel);
    let consumer = thread::spawn(move || {
        let mut total = 0usize;
        let mut sum = 0u64;
        while total < ITEMS as usize {
            total += ch.consumer().unwrap().consume_all(|item| sum += item);
            if total < ITEMS as usize {
                thread::yield_now();
            }
        }
        sum
    });

    producer.join().unwrap();
    let sum = consumer.join().unwrap();
    assert_eq!(sum, (0..ITEMS).sum::<u64>());
}

/// Sends `0..ITEMS` through an 8-slot channel ring in batches of three, with
/// `receive` collecting them on another thread, for a few rounds. Metrics are
/// on because the counters add steps after the `tail` and `head` stores, in
/// which Miri can switch to the other thread.
fn overlap_batches(receive: impl Fn(&mut Consumer<u64>, &mut Vec<u64>) -> usize + Sync) {
    const ITEMS: u64 = 24;
    const ROUNDS: usize = 96;

    for _ in 0..ROUNDS {
        let channel = Channel::<u64>::new(Config::new(3, 1, true));
        let mut producer = channel.register().expect("first producer");
        let mut consumer = channel.consumer().expect("only consumer");

        thread::scope(|s| {
            s.spawn(move || {
                let items: Vec<u64> = (0..ITEMS).collect();
                let mut sent = 0;
                while sent < items.len() {
                    let want = 3.min(items.len() - sent);
                    if let Some(mut r) = producer.reserve(want) {
                        r.extend_from_slice(&items[sent..]);
                        sent += r.commit();
                    } else {
                        thread::yield_now(); // full: let the consumer drain
                    }
                }
            });

            let mut seen = Vec::new();
            while seen.len() < ITEMS as usize {
                if receive(&mut consumer, &mut seen) == 0 {
                    thread::yield_now();
                }
            }
            assert_eq!(seen, (0..ITEMS).collect::<Vec<_>>(), "FIFO order");
        });
    }
}

/// A commit hands its slots to the consumer before it returns, so no borrow
/// of them may still be live by then (INV-RES-04). `Reservation` used to hold
/// a `&mut` slice, which stayed protected as an argument of `commit`.
#[test]
fn commit_holds_no_borrow_of_published_slots() {
    overlap_batches(|consumer, seen| consumer.consume_all(|v| seen.push(*v)));
}

/// The consumer's side of the same rule: `recv` hands its slots back when it
/// stores `head`, so its `&[T]` over them must be dead by then (INV-RES-04).
/// It used to be a closure argument, protected until the closure returned.
#[test]
fn recv_holds_no_borrow_of_released_slots() {
    overlap_batches(|consumer, seen| {
        let mut buf = [0u64; 5];
        let n = consumer.recv(&mut buf);
        seen.extend_from_slice(&buf[..n]);
        n
    });
}
