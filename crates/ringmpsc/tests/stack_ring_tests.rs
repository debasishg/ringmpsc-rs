//! Integration tests for `StackRing`
//!
//! These tests verify the `StackRing` implementation under realistic conditions
//! including multi-threaded access and stress testing.

#![cfg(feature = "stack-ring")]

use ringmpsc_rs::{Backoff, StackRing};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;

const MSG_COUNT: u64 = 100_000;

/// Closes the ring when the producer thread exits, by return or by panic
/// (#41). The consumer stops once the ring is closed and empty, so a
/// producer panic ends the test with that panic (re-raised by `join`)
/// instead of a consumer waiting forever.
struct CloseOnDrop<'a, T, const N: usize>(&'a StackRing<T, N>);

impl<T, const N: usize> Drop for CloseOnDrop<'_, T, N> {
    fn drop(&mut self) {
        self.0.close();
    }
}

/// Test basic SPSC pattern with separate producer and consumer threads.
#[test]
fn test_stack_ring_spsc_threads() {
    // A raw pointer from Box::into_raw, so the ring can be freed through it at
    // the end. Box::leak would never free it.
    let ring_ptr: *mut StackRing<u64, 4096> = Box::into_raw(Box::new(StackRing::new()));
    // Safety: ring_ptr comes from Box::into_raw, so it is valid and aligned. It
    // is freed only after the one producer (INV-SW-01) and the one consumer
    // (INV-SW-02) thread have both been joined.
    let ring: &'static StackRing<u64, 4096> = unsafe { &*ring_ptr };
    let received = Arc::new(AtomicU64::new(0));
    let received_clone = Arc::clone(&received);

    // Producer thread
    let producer = thread::spawn(move || {
        let _close = CloseOnDrop(ring);
        let mut sent = 0u64;
        let mut backoff = Backoff::new();
        while sent < MSG_COUNT {
            // Safety: this thread is the ring's only producer (INV-SW-01). It
            // writes every reserved slot before commit(len), so commit publishes
            // only initialized slots (INV-INIT-01).
            unsafe {
                if let Some((ptr, len)) = ring.reserve(1) {
                    ptr.write(sent);
                    ring.commit(len);
                    sent += 1;
                    backoff.reset();
                } else {
                    backoff.snooze();
                }
            }
        }
    });

    // Consumer thread
    let consumer = thread::spawn(move || {
        let mut sum = 0u64;
        let mut count = 0u64;
        let mut backoff = Backoff::new();
        loop {
            // Safety: this thread is the ring's only consumer (INV-SW-02).
            unsafe {
                let consumed = ring.consume_batch(|v| {
                    sum += v;
                });
                count += consumed as u64;
                if consumed > 0 {
                    backoff.reset();
                } else if ring.is_closed() && ring.is_empty() {
                    break;
                } else {
                    backoff.snooze();
                }
            }
        }
        received_clone.store(count, Ordering::Release);
        sum
    });

    producer.join().expect("producer thread panicked");
    let sum = consumer.join().expect("consumer thread panicked");
    // Safety: ring_ptr came from Box::into_raw, and the producer (INV-SW-01) and
    // consumer (INV-SW-02) threads are joined, so nothing borrows the ring.
    unsafe { drop(Box::from_raw(ring_ptr)) };

    assert_eq!(received.load(Ordering::Acquire), MSG_COUNT);
    // Sum of 0..MSG_COUNT = MSG_COUNT * (MSG_COUNT - 1) / 2
    let expected_sum = MSG_COUNT * (MSG_COUNT - 1) / 2;
    assert_eq!(sum, expected_sum);
}

/// Test FIFO ordering is preserved.
#[test]
fn test_stack_ring_fifo_order() {
    // A raw pointer from Box::into_raw, so the ring can be freed through it at
    // the end. Box::leak would never free it.
    let ring_ptr: *mut StackRing<u64, 1024> = Box::into_raw(Box::new(StackRing::new()));
    // Safety: ring_ptr comes from Box::into_raw, so it is valid and aligned. It
    // is freed only after the one producer (INV-SW-01) and the one consumer
    // (INV-SW-02) thread have both been joined.
    let ring: &'static StackRing<u64, 1024> = unsafe { &*ring_ptr };

    let producer = thread::spawn(move || {
        let _close = CloseOnDrop(ring);
        for i in 0..10_000u64 {
            let mut backoff = Backoff::new();
            loop {
                // Safety: this thread is the ring's only producer (INV-SW-01). It
                // writes every reserved slot before commit(len), so commit publishes
                // only initialized slots (INV-INIT-01).
                unsafe {
                    if let Some((ptr, len)) = ring.reserve(1) {
                        ptr.write(i);
                        ring.commit(len);
                        break;
                    }
                }
                backoff.snooze();
            }
        }
    });

    let consumer = thread::spawn(move || {
        let mut expected = 0u64;
        let mut violations = 0u64;
        let mut backoff = Backoff::new();

        loop {
            // Safety: this thread is the ring's only consumer (INV-SW-02).
            unsafe {
                let consumed = ring.consume_batch(|v| {
                    if *v != expected {
                        violations += 1;
                    }
                    expected += 1;
                });
                if consumed > 0 {
                    backoff.reset();
                } else if ring.is_closed() && ring.is_empty() {
                    break;
                } else {
                    backoff.snooze();
                }
            }
        }
        violations
    });

    producer.join().expect("producer thread panicked");
    let violations = consumer.join().expect("consumer thread panicked");
    // Safety: ring_ptr came from Box::into_raw, and the producer (INV-SW-01) and
    // consumer (INV-SW-02) threads are joined, so nothing borrows the ring.
    unsafe { drop(Box::from_raw(ring_ptr)) };
    assert_eq!(violations, 0, "FIFO order violated");
}

/// Test batch reservations and wrap-around handling.
#[test]
fn test_stack_ring_batch_wrap() {
    let ring: StackRing<u64, 64> = StackRing::new();
    let mut total_sent = 0u64;
    let mut total_received = 0u64;

    // Multiple rounds of write-read to exercise wrap-around
    for round in 0..100 {
        // Write a batch
        let batch_size = (round % 30) + 1;
        let mut sent_this_batch = 0;

        while sent_this_batch < batch_size {
            // Safety: single thread, so this is the ring's only producer
            // (INV-SW-01). Every reserved slot is written before commit(len)
            // (INV-INIT-01).
            unsafe {
                if let Some((ptr, len)) = ring.reserve(batch_size - sent_this_batch) {
                    for i in 0..len {
                        ptr.add(i).write(total_sent + i as u64);
                    }
                    ring.commit(len);
                    sent_this_batch += len;
                    total_sent += len as u64;
                }
            }
        }

        // Read all
        // Safety: single thread, so this is the ring's only consumer (INV-SW-02).
        unsafe {
            ring.consume_batch(|_| {
                total_received += 1;
            });
        }
    }

    assert_eq!(total_sent, total_received);
}

/// Stress test with rapid producer/consumer cycling.
#[test]
fn test_stack_ring_stress() {
    // A raw pointer from Box::into_raw, so the ring can be freed through it at
    // the end. Box::leak would never free it.
    let ring_ptr: *mut StackRing<u64, 8192> = Box::into_raw(Box::new(StackRing::new()));
    // Safety: ring_ptr comes from Box::into_raw, so it is valid and aligned. It
    // is freed only after the one producer (INV-SW-01) and the one consumer
    // (INV-SW-02) thread have both been joined.
    let ring: &'static StackRing<u64, 8192> = unsafe { &*ring_ptr };
    let messages = 500_000u64;

    let producer = thread::spawn(move || {
        let _close = CloseOnDrop(ring);
        let mut sent = 0u64;
        let mut backoff = Backoff::new();
        while sent < messages {
            let batch = ((messages - sent) as usize).min(64);
            // Safety: this thread is the ring's only producer (INV-SW-01). It
            // writes every reserved slot before commit(len), so commit publishes
            // only initialized slots (INV-INIT-01).
            unsafe {
                if let Some((ptr, len)) = ring.reserve(batch) {
                    for i in 0..len {
                        ptr.add(i).write(sent + i as u64);
                    }
                    ring.commit(len);
                    sent += len as u64;
                    backoff.reset();
                } else {
                    backoff.snooze();
                }
            }
        }
        sent
    });

    let consumer = thread::spawn(move || {
        let mut received = 0u64;
        let mut backoff = Backoff::new();
        loop {
            // Safety: this thread is the ring's only consumer (INV-SW-02).
            unsafe {
                let count = ring.consume_batch(|_| {});
                received += count as u64;
                if count > 0 {
                    backoff.reset();
                } else if ring.is_closed() && ring.is_empty() {
                    break;
                } else {
                    backoff.snooze();
                }
            }
        }
        received
    });

    let sent = producer.join().expect("producer thread panicked");
    let received = consumer.join().expect("consumer thread panicked");
    // Safety: ring_ptr came from Box::into_raw, and the producer (INV-SW-01) and
    // consumer (INV-SW-02) threads are joined, so nothing borrows the ring.
    unsafe { drop(Box::from_raw(ring_ptr)) };

    assert_eq!(sent, messages);
    assert_eq!(received, messages);
}

/// Test with non-Copy types to verify Drop behavior.
#[test]
fn test_stack_ring_string_type() {
    use std::sync::atomic::AtomicUsize;

    static DROP_COUNT: AtomicUsize = AtomicUsize::new(0);

    struct TrackedString(#[allow(dead_code)] String);

    impl Drop for TrackedString {
        fn drop(&mut self) {
            DROP_COUNT.fetch_add(1, Ordering::SeqCst);
        }
    }

    DROP_COUNT.store(0, Ordering::SeqCst);

    {
        let ring: StackRing<TrackedString, 64> = StackRing::new();

        // Write 20 items
        for i in 0..20 {
            // Safety: single thread, so this is the ring's only producer
            // (INV-SW-01); the one reserved slot is written before commit(1)
            // (INV-INIT-01).
            unsafe {
                let (ptr, _) = ring.reserve(1).expect("ring has room for 20 items");
                std::ptr::write(ptr, TrackedString(format!("item_{}", i)));
                ring.commit(1);
            }
        }

        // Consume 10
        // Safety: single thread, so this is the ring's only consumer (INV-SW-02).
        unsafe {
            ring.consume_up_to(10, |_| {});
        }
        assert_eq!(DROP_COUNT.load(Ordering::SeqCst), 10);

        // Ring drops with 10 remaining
    }

    assert_eq!(DROP_COUNT.load(Ordering::SeqCst), 20);
}

/// #17: `peek` after `consume_batch` must see an empty ring.
///
/// `consume_batch` moves `head` without refreshing `cached_tail`, and `peek`
/// used to compute `cached_tail.wrapping_sub(head)`, which wraps to a huge
/// count when `cached_tail < head`.
#[test]
fn test_stack_ring_peek_after_consume_batch() {
    let ring = StackRing::<u64, 4>::new();
    // SAFETY: single thread, so this is the only producer (INV-SW-01) and
    // consumer (INV-SW-02); each reserve is followed by writing exactly the
    // reserved slot (INV-INIT-01) and committing.
    unsafe {
        let (ptr, len) = ring.reserve(1).expect("empty ring has room");
        assert_eq!(len, 1);
        ptr.write(7);
        ring.commit(1);

        assert_eq!(ring.consume_batch(|_| {}), 1); // head = 1, cached_tail = 0
        assert!(ring.peek().is_none(), "empty ring must have nothing to peek");

        let (ptr, _) = ring.reserve(1).expect("ring has room");
        ptr.write(8);
        ring.commit(1);
        let (ptr, len) = ring.peek().expect("one item to peek");
        assert_eq!(len, 1);
        assert_eq!(*ptr, 8);
    }
}

/// #14: `StackRing::advance` past tail panics in every build profile.
#[test]
#[should_panic(expected = "INV-ORD-03 violated")]
fn test_stack_ring_advance_past_tail_panics() {
    let ring = StackRing::<u64, 4>::new();
    // Safety: single thread, so this is the ring's only consumer (INV-SW-02).
    unsafe { ring.advance(1) };
}

/// #14: a wrapping `n` would move head backwards; it panics too.
#[test]
#[should_panic(expected = "INV-ORD-03 violated")]
fn test_stack_ring_advance_wrapping_n_panics() {
    let ring = StackRing::<u64, 4>::new();
    // SAFETY: single thread, so this is the only producer (INV-SW-01) and
    // consumer (INV-SW-02); each reserve returns at least the one slot asked
    // for (INV-RES-01), which is written before it is committed (INV-INIT-01).
    unsafe {
        let (ptr, _) = ring.reserve(1).expect("empty ring has room");
        ptr.write(1);
        ring.commit(1);
        ring.consume_batch(|_| {}); // head = 1
        let (ptr, _) = ring.reserve(1).expect("ring has room");
        ptr.write(2);
        ring.commit(1); // tail = 2
    }
    // Safety: single thread, so this is the ring's only consumer (INV-SW-02).
    unsafe { ring.advance(usize::MAX) }; // 1 + MAX wraps to 0
}


/// Committing nothing from an open reservation publishes nothing and, in a
/// debug build, must not trip INV-SEQ-03's wrap check on an unmoved tail
/// (#82, found by the Quint model-based tests).
#[test]
fn test_stack_ring_commit_zero_publishes_nothing() {
    let ring = StackRing::<u64, 4>::new();
    // Safety: single-threaded, so this is the ring's only producer and
    // consumer (INV-SW-01, INV-SW-02). commit(0) needs no written slots, and
    // the item committed later is written first (INV-INIT-01).
    unsafe {
        let (_, len) = ring.reserve(2).expect("an empty ring has room");
        assert_eq!(len, 2);
        ring.commit(0);
        assert!(ring.is_empty(), "commit(0) publishes nothing");

        let (ptr, _) = ring.reserve(1).expect("still room");
        ptr.write(7);
        ring.commit(1);
        let mut got = Vec::new();
        assert_eq!(ring.consume_batch(|&x| got.push(x)), 1);
        assert_eq!(got, [7]);
    }
}
