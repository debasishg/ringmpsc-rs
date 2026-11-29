//! Integration tests for `StackChannel` - Multi-producer MPSC on stack.

#![cfg(feature = "stack-ring")]

use ringmpsc_rs::{Backoff, StackChannel, StackChannelError};
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};

/// Receives until `expected` items have arrived or every producer has
/// finished, backing off while nothing arrives (#41). Then joins the
/// producers, which re-raises a producer's panic instead of waiting forever
/// for its items, and drains once more: `is_finished` doesn't order the
/// producer's last commit, the join does. Returns the number received.
fn receive_all(
    expected: usize,
    producers: Vec<JoinHandle<()>>,
    mut drain: impl FnMut() -> usize,
) -> usize {
    let mut received = 0;
    let mut backoff = Backoff::new();
    while received < expected {
        let n = drain();
        received += n;
        if n > 0 {
            backoff.reset();
        } else if producers.iter().all(JoinHandle::is_finished) {
            break;
        } else {
            backoff.snooze();
        }
    }
    for producer in producers {
        producer.join().expect("producer thread panicked");
    }
    received + drain()
}

/// Test that each producer maintains FIFO ordering in its own stream.
#[test]
fn test_stack_channel_per_producer_fifo() {
    const NUM_PRODUCERS: usize = 4;
    const ITEMS_PER_PRODUCER: usize = 1000;

    // A raw pointer from Box::into_raw, so the channel can be freed through it
    // at the end. Freeing through a pointer cast from the shared reference
    // would be undefined behavior (it only grants read access).
    let channel_ptr: *mut StackChannel<(usize, usize), 4096, 4> =
        Box::into_raw(Box::new(StackChannel::new()));
    // Safety: channel_ptr comes from Box::into_raw, so it is valid and aligned.
    // It is freed only after every producer thread has been joined and the
    // consumer (INV-CH-02) has been dropped: its Drop writes the channel.
    let channel: &'static StackChannel<(usize, usize), 4096, 4> = unsafe { &*channel_ptr };

    let handles: Vec<_> = (0..NUM_PRODUCERS)
        .map(|producer_id| {
            let producer = channel.register().expect("register producer");
            thread::spawn(move || {
                for seq in 0..ITEMS_PER_PRODUCER {
                    // Ring full: back off and retry (CLAUDE.md: never spin).
                    let mut backoff = Backoff::new();
                    while !producer.push((producer_id, seq)) {
                        backoff.snooze();
                    }
                }
            })
        })
        .collect();

    // Track last seen sequence per producer
    let mut last_seq: HashMap<usize, usize> = HashMap::new();
    // FIFO violations, recorded rather than asserted inside the drain: a
    // panic there would skip `receive_all`'s join and leave the producers
    // running for the rest of the test binary.
    let mut violations: Vec<String> = Vec::new();

    // Consume until we have all items
    let total_received = receive_all(NUM_PRODUCERS * ITEMS_PER_PRODUCER, handles, || {
        let mut consumer = channel.consumer().expect("no other consumer exists");
        consumer.consume_all(|(producer_id, seq)| {
            // Verify FIFO order per producer
            let expected = last_seq.get(producer_id).map_or(0, |prev| prev + 1);
            if *seq != expected {
                violations.push(format!(
                    "producer {producer_id}: expected {expected} but got {seq}"
                ));
            }
            last_seq.insert(*producer_id, *seq);
        })
    });
    assert!(violations.is_empty(), "FIFO violations: {violations:?}");
    assert_eq!(total_received, NUM_PRODUCERS * ITEMS_PER_PRODUCER);

    // Verify all producers sent complete sequences
    for producer_id in 0..NUM_PRODUCERS {
        assert_eq!(
            last_seq.get(&producer_id),
            Some(&(ITEMS_PER_PRODUCER - 1)),
            "Producer {} incomplete",
            producer_id
        );
    }

    // Cleanup
    // Safety: channel_ptr came from Box::into_raw. Every producer thread is
    // joined, and the consumer (INV-CH-02) was dropped inside each drain,
    // so nothing borrows the channel and `channel` is not used again.
    unsafe { drop(Box::from_raw(channel_ptr)) };
}

/// Stress test with concurrent producers and consumer.
#[test]
fn test_stack_channel_stress() {
    const NUM_PRODUCERS: usize = 8;
    const ITEMS_PER_PRODUCER: usize = 50_000;
    const TOTAL_ITEMS: usize = NUM_PRODUCERS * ITEMS_PER_PRODUCER;

    // A raw pointer from Box::into_raw, so the channel can be freed through it
    // at the end. Freeing through a pointer cast from the shared reference
    // would be undefined behavior (it only grants read access).
    let channel_ptr: *mut StackChannel<u64, 8192, 8> =
        Box::into_raw(Box::new(StackChannel::new()));
    // Safety: channel_ptr comes from Box::into_raw, so it is valid and aligned.
    // It is freed only after every producer thread has been joined and the
    // consumer (INV-CH-02) has been dropped: its Drop writes the channel.
    let channel: &'static StackChannel<u64, 8192, 8> = unsafe { &*channel_ptr };

    let sent_count = Arc::new(AtomicUsize::new(0));

    // Spawn producers
    let handles: Vec<_> = (0..NUM_PRODUCERS)
        .map(|i| {
            let producer = channel.register().expect("register producer");
            let sent_count = Arc::clone(&sent_count);
            thread::spawn(move || {
                for j in 0..ITEMS_PER_PRODUCER {
                    let value = (i * ITEMS_PER_PRODUCER + j) as u64;
                    let mut backoff = Backoff::new();
                    while !producer.push(value) {
                        backoff.snooze();
                    }
                    sent_count.fetch_add(1, Ordering::Relaxed);
                }
            })
        })
        .collect();

    // Consumer
    let mut received_sum = 0u64;
    let received_count = receive_all(TOTAL_ITEMS, handles, || {
        channel.consumer().expect("no other consumer exists").consume_all(|v| {
            received_sum += v;
        })
    });

    // Verify: sum of 0..TOTAL_ITEMS = TOTAL_ITEMS * (TOTAL_ITEMS - 1) / 2
    let expected_sum: u64 = (0..TOTAL_ITEMS as u64).sum();
    assert_eq!(received_sum, expected_sum, "Sum mismatch - data loss or corruption");
    assert_eq!(received_count, TOTAL_ITEMS);

    // Cleanup
    // Safety: channel_ptr came from Box::into_raw. Every producer thread is
    // joined, and the consumer (INV-CH-02) was dropped inside each drain,
    // so nothing borrows the channel and `channel` is not used again.
    unsafe { drop(Box::from_raw(channel_ptr)) };
}

/// Test `consume_all_owned` with String (verifies ownership transfer).
#[test]
fn test_stack_channel_owned_strings() {
    // A raw pointer from Box::into_raw, so the channel can be freed through it
    // at the end. Freeing through a pointer cast from the shared reference
    // would be undefined behavior (it only grants read access).
    let channel_ptr: *mut StackChannel<String, 256, 4> =
        Box::into_raw(Box::new(StackChannel::new()));
    // Safety: channel_ptr comes from Box::into_raw, so it is valid and aligned.
    // It is freed only after every producer thread has been joined and the
    // consumer (INV-CH-02) has been dropped: its Drop writes the channel.
    let channel: &'static StackChannel<String, 256, 4> = unsafe { &*channel_ptr };

    let handles: Vec<_> = (0..4)
        .map(|i| {
            let producer = channel.register().expect("register producer");
            thread::spawn(move || {
                for j in 0..100 {
                    let msg = format!("producer_{}_msg_{}", i, j);
                    let mut backoff = Backoff::new();
                    while !producer.push(msg.clone()) {
                        backoff.snooze();
                    }
                }
            })
        })
        .collect();

    let mut owned_messages: Vec<String> = Vec::new();
    let count = receive_all(400, handles, || {
        channel.consumer().expect("no other consumer exists").consume_all_owned(|s| {
            owned_messages.push(s);
        })
    });

    assert_eq!(count, 400);
    assert_eq!(owned_messages.len(), 400);

    // Verify format
    for msg in &owned_messages {
        assert!(msg.starts_with("producer_"));
        assert!(msg.contains("_msg_"));
    }

    // Cleanup
    // Safety: channel_ptr came from Box::into_raw. Every producer thread is
    // joined, and the consumer (INV-CH-02) was dropped inside each drain,
    // so nothing borrows the channel and `channel` is not used again.
    unsafe { drop(Box::from_raw(channel_ptr)) };
}

/// Test producer registration limits.
#[test]
fn test_stack_channel_registration_limit() {
    let channel: StackChannel<u64, 16, 3> = StackChannel::new();

    let p1 = channel.register();
    let p2 = channel.register();
    let p3 = channel.register();
    let p4 = channel.register();

    assert!(p1.is_ok());
    assert!(p2.is_ok());
    assert!(p3.is_ok());
    assert!(matches!(
        p4,
        Err(StackChannelError::TooManyProducers { max: 3 })
    ));
}

/// Test channel close behavior.
#[test]
fn test_stack_channel_close() {
    let channel: StackChannel<u64, 64, 4> = StackChannel::new();

    let producer = channel.register().expect("register producer");
    producer.push(100);
    producer.push(200);

    channel.close();

    // New registration should fail
    assert!(matches!(
        channel.register(),
        Err(StackChannelError::Closed)
    ));

    // Existing producer can't push new items
    assert!(!producer.push(300));

    // But we can still drain existing items
    let mut values = Vec::new();
    channel.consumer().expect("no other consumer exists").consume_all(|v| values.push(*v));
    assert_eq!(values, vec![100, 200]);
}

/// Test batch reservation and commit.
#[test]
fn test_stack_channel_batch_reserve_commit() {
    let channel: StackChannel<u64, 128, 2> = StackChannel::new();
    let producer = channel.register().expect("register producer");

    // Reserve and write a batch
    // Safety: single thread, and `producer` is the only producer of its ring
    // (INV-CH-01). Every reserved slot is written before commit(len), so
    // commit publishes only initialized slots (INV-INIT-01).
    unsafe {
        if let Some((ptr, len)) = producer.reserve(50) {
            assert!(len > 0 && len <= 50);
            for i in 0..len {
                ptr.add(i).write((i * 10) as u64);
            }
            producer.commit(len);
        }
    }

    let mut values = Vec::new();
    channel.consumer().expect("no other consumer exists").consume_all(|v| values.push(*v));

    // Verify sequential values
    for (i, v) in values.iter().enumerate() {
        assert_eq!(*v, (i * 10) as u64);
    }
}

/// Test that `consume_all_up_to` respects the limit.
#[test]
fn test_stack_channel_consume_up_to_limit() {
    let channel: StackChannel<u64, 128, 2> = StackChannel::new();

    let p1 = channel.register().expect("register producer");
    let p2 = channel.register().expect("register producer");

    // p1 sends 10 items, p2 sends 10 items
    for i in 0..10 {
        p1.push(i);
        p2.push(100 + i);
    }

    // Consume at most 5
    let mut batch1 = Vec::new();
    let consumed1 = channel.consumer().expect("no other consumer exists").consume_all_up_to(5, |v| batch1.push(*v));
    assert_eq!(consumed1, 5);
    assert_eq!(batch1.len(), 5);

    // Consume another 10
    let mut batch2 = Vec::new();
    let consumed2 = channel.consumer().expect("no other consumer exists").consume_all_up_to(10, |v| batch2.push(*v));
    assert_eq!(consumed2, 10);

    // Consume rest
    let mut batch3 = Vec::new();
    let consumed3 = channel.consumer().expect("no other consumer exists").consume_all_up_to(100, |v| batch3.push(*v));
    assert_eq!(consumed3, 5); // 20 total - 5 - 10 = 5 remaining
}
