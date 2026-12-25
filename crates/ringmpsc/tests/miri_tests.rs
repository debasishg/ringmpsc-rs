//! Miri-compatible tests for detecting undefined behavior.
//!
//! Run with: `cargo +nightly-2026-09-17 miri test -p ringmpsc-rs --features stack-ring --test miri_tests`
//! (`stack-ring` enables the `StackRing` / `StackChannel` tests at the end of the file.)
//!
//! Miri is an interpreter for Rust's MIR that detects undefined behavior:
//! - Use of uninitialized memory
//! - Out-of-bounds memory access  
//! - Use-after-free
//! - Invalid pointer alignment
//! - Data races (with -Zmiri-check-number-validity)
//!
//! These tests are designed to exercise the unsafe code paths in ringmpsc-rs.

use ringmpsc_rs::{Channel, Config, Ring};


/// Test basic ring buffer operations for UB.
#[test]
fn miri_ring_basic_operations() {
    let config = Config::new(4, 1, false); // Small ring for faster miri execution
    let mut ring = Ring::<u64>::new(config);

    // Reserve and commit
    if let Some(mut reservation) = ring.reserve(2) {
        assert!(reservation.push(100).is_ok());
        assert!(reservation.push(200).is_ok());
        reservation.commit();
    }

    // Consume
    let mut sum = 0u64;
    ring.consume_batch(|item| {
        sum += *item;
    });
    assert_eq!(sum, 300);
}

/// Test wrap-around behavior for UB.
#[test]
fn miri_ring_wrap_around() {
    let config = Config::new(2, 1, false); // capacity = 4
    let mut ring = Ring::<u32>::new(config);

    // Fill and drain multiple times to exercise wrap-around
    for round in 0..3 {
        // Fill
        for i in 0..4 {
            assert!(ring.push(round * 10 + i), "push failed at round {round} item {i}");
        }
        
        // Drain
        let mut count = 0;
        ring.consume_batch(|_item| {
            count += 1;
        });
        assert_eq!(count, 4);
    }
}

/// Test reservation that wraps around buffer boundary.
#[test]
fn miri_ring_partial_reservation() {
    let config = Config::new(2, 1, false); // capacity = 4
    let mut ring = Ring::<u64>::new(config);

    // Fill 3 slots
    for i in 0..3 {
        assert!(ring.push(i));
    }

    // Consume 2 to move head
    let mut consumed = 0;
    ring.consume_up_to(2, |_| consumed += 1);
    assert_eq!(consumed, 2);

    // Now head=2, tail=3. Reserving 3 should give us partial (only 1 slot contiguous before wrap)
    if let Some(mut res) = ring.reserve(3) {
        let len = res.len();
        // Should get 1 or 2, not 3 (depends on internal state)
        assert!(len <= 2, "Expected partial reservation, got {len}");
        let len = res.len();
        res.extend((0..len).map(|_| 999));
        res.commit();
    }
}

/// Test channel with multiple producers for UB.
#[test]
fn miri_channel_multi_producer() {
    let config = Config::new(4, 4, false);
    let channel = Channel::<u64>::new(config);

    // Register multiple producers
    let p1 = channel.register().unwrap();
    let p2 = channel.register().unwrap();

    // Send from both
    assert!(p1.push(1));
    assert!(p1.push(2));
    assert!(p2.push(10));
    assert!(p2.push(20));

    // Consume all
    let mut sum = 0u64;
    channel.consumer().unwrap().consume_all(|item| sum += *item);
    assert_eq!(sum, 33);
}

/// Test Drop behavior with unconsumed items.
#[test]
fn miri_ring_drop_with_items() {
    let config = Config::new(4, 1, false);
    
    {
        let mut ring = Ring::<String>::new(config);
        
        // Push some Strings (have Drop impl)
        if let Some(mut res) = ring.reserve(2) {
            assert!(res.push(String::from("hello")).is_ok());
            assert!(res.push(String::from("world")).is_ok());
            res.commit();
        }
        
        // Consume only one
        let mut received = Vec::new();
        ring.consume_up_to(1, |item| {
            received.push(item.clone());
        });
        assert_eq!(received.len(), 1);
        
        // Ring drops here with one unconsumed String
        // Miri will catch if Drop isn't called properly
    }
}

/// Test reservation dropped without commit.
#[test]
fn miri_reservation_drop_without_commit() {
    let config = Config::new(4, 1, false);
    let mut ring = Ring::<u64>::new(config);

    // Reserve but don't commit
    {
        let reservation = ring.reserve(2);
        assert!(reservation.is_some());
        // Reservation drops without commit - should not publish anything
    }

    // Ring should still be empty (nothing was committed)
    assert!(ring.is_empty());
}

/// Test `consume_up_to` boundary conditions.
#[test]
fn miri_consume_up_to_limits() {
    let config = Config::new(4, 1, false);
    let mut ring = Ring::<u64>::new(config);

    // Push 3 items
    for i in 0..3 {
        assert!(ring.push(i));
    }

    // Consume 0 (edge case)
    let count = ring.consume_up_to(0, |_| {});
    assert_eq!(count, 0);

    // Consume more than available
    let mut items = Vec::new();
    let count = ring.consume_up_to(100, |item| items.push(*item));
    assert_eq!(count, 3);
    assert_eq!(items, vec![0, 1, 2]);
}

/// Test the `push()` convenience method for UB.
#[test]
fn miri_push_convenience() {
    let config = Config::new(2, 1, false); // capacity = 4
    let mut ring = Ring::<u64>::new(config);

    // Push until full
    assert!(ring.push(1));
    assert!(ring.push(2));
    assert!(ring.push(3));
    assert!(ring.push(4));
    
    // Should fail when full
    assert!(!ring.push(5));

    // Verify all items
    let mut sum = 0;
    ring.consume_batch(|item| sum += *item);
    assert_eq!(sum, 10);
}

// =============================================================================
// #17: `cached_tail` can trail `head`
//
// `consume_batch*`, `consume_up_to*` and a bare `advance` move `head` without
// refreshing the consumer's `cached_tail`. `readable` (and `recv`, which uses
// it) used to compute `cached_tail.wrapping_sub(head)`, which wraps to a huge
// count when `cached_tail < head`, and then returned a slice over unwritten
// slots. Each test below leaves `cached_tail < head` and checks that the next
// read sees exactly what was published.
// =============================================================================

/// After `consume_batch` drains the ring, `readable` must see it empty.
#[test]
fn miri_readable_after_consume_batch() {
    let mut ring = Ring::<u64>::new(Config::new(2, 1, false)); // capacity = 4
    assert!(ring.push(7));
    assert_eq!(ring.consume_batch(|_| {}), 1); // head = 1, cached_tail = 0

    assert!(ring.readable().is_none(), "empty ring must have nothing readable");

    // Newly published items are seen, and only those.
    assert!(ring.push(8));
    assert!(ring.push(9));
    assert_eq!(ring.readable(), Some(&[8u64, 9][..]));
}

/// `consume_up_to` leaves items behind; `readable` must see only those.
#[test]
fn miri_readable_after_consume_up_to() {
    let mut ring = Ring::<u64>::new(Config::new(2, 1, false));
    for v in [1, 2, 3] {
        assert!(ring.push(v));
    }
    assert_eq!(ring.consume_up_to(2, |_| {}), 2); // head = 2, cached_tail = 0

    assert_eq!(ring.readable(), Some(&[3u64][..]));
}

/// `advance` can skip published items without the consumer ever loading
/// `tail`; `readable` must still see the ring as empty afterwards.
#[test]
fn miri_readable_after_bare_advance() {
    let mut ring = Ring::<u64>::new(Config::new(2, 1, false));
    assert!(ring.push(1));
    assert!(ring.push(2));
    ring.advance(2); // head = 2, cached_tail = 0

    assert!(ring.readable().is_none());
}

/// `recv` goes through `readable`, so it hit the same bug.
#[test]
fn miri_recv_after_consume_batch() {
    let mut ring = Ring::<u64>::new(Config::new(2, 1, false));
    assert!(ring.push(7));
    ring.consume_batch(|_| {});

    let mut out = [0u64; 4];
    assert_eq!(ring.recv(&mut out), 0);

    assert!(ring.push(8));
    assert_eq!(ring.recv(&mut out), 1);
    assert_eq!(out[0], 8);
}

// =============================================================================
// #14: `advance(n)` must never move head past tail
//
// The bound used to be a `debug_assert!`, so in release builds an oversized
// `advance` moved head past tail and the next consume read unwritten slots.
// It is now an `assert!` in every profile. These tests run in both.
// =============================================================================

/// Advancing an empty ring panics, where release builds used to move head
/// past tail and let the next consume read an unwritten `Box`.
#[test]
#[should_panic(expected = "INV-ORD-03 violated")]
fn miri_advance_past_tail_panics() {
    let mut ring = Ring::<Box<u64>>::new(Config::new(2, 1, false));
    ring.advance(1);
}

/// An `n` large enough to wrap `head + n` around would move head *backwards*
/// and re-read slots already moved out (a double free). The old debug check,
/// `head + n <= tail`, passed for it even in debug builds.
#[test]
#[should_panic(expected = "INV-ORD-03 violated")]
fn miri_advance_wrapping_n_panics() {
    let mut ring = Ring::<Box<u64>>::new(Config::new(2, 1, false));
    assert!(ring.push(Box::new(1)));
    assert_eq!(ring.consume_batch_owned(drop), 1); // head = 1
    assert!(ring.push(Box::new(2)));               // tail = 2
    ring.advance(usize::MAX);                      // 1 + MAX wraps to 0
}

/// Advancing by exactly what is available is fine, and skips without reading.
#[test]
fn miri_advance_up_to_available() {
    let mut ring = Ring::<u64>::new(Config::new(2, 1, false));
    assert!(ring.push(1));
    assert!(ring.push(2));
    ring.advance(2);
    assert!(ring.is_empty());
    assert!(ring.readable().is_none());
}

// =============================================================================
// #32: a commit publishes only the slots that were written
//
// `Reservation::as_mut_slice()` used to hand out `&mut [MaybeUninit<T>]`,
// and `commit()` published every reserved slot whether or not it was
// written, so the consumer could read uninitialized memory from safe code.
// The reservation now counts writes (`push`, `extend`, `extend_from_slice`)
// and a commit publishes only that prefix.
// =============================================================================

/// The #32 repro: commit without writing. It used to be UB; now nothing is
/// published.
#[test]
fn miri_commit_without_writing_publishes_nothing() {
    let channel = Channel::<Box<u64>>::new(Config::new(2, 1, false));
    let mut producer = channel.register().unwrap();
    assert_eq!(producer.reserve(1).unwrap().commit(), 0);
    let mut consumer = channel.consumer().unwrap();
    assert_eq!(consumer.consume_all_owned(drop), 0);

    // The slot is still usable afterwards.
    let mut r = producer.reserve(1).unwrap();
    assert!(r.push(Box::new(7)).is_ok());
    assert_eq!(r.commit(), 1);
    let mut got = Vec::new();
    consumer.consume_all_owned(|b| got.push(*b));
    assert_eq!(got, vec![7]);
}

/// Counts drops.
struct Counted(u64, std::sync::Arc<std::sync::atomic::AtomicUsize>);

impl Drop for Counted {
    fn drop(&mut self) {
        self.1.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// A partial commit publishes the written prefix and drops the written
/// items past it, exactly once each.
#[test]
fn miri_partial_commit_drops_unpublished_writes() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let drops = std::sync::Arc::new(AtomicUsize::new(0));
    let mut ring = Ring::<Counted>::new(Config::new(3, 1, false));

    let mut r = ring.reserve(4).unwrap();
    for v in 0..3 {
        assert!(r.push(Counted(v, drops.clone())).is_ok());
    }
    assert_eq!(r.filled(), 3);
    assert_eq!(r.remaining(), 1);
    assert_eq!(r.commit_up_to(2), 2);
    assert_eq!(drops.load(Ordering::SeqCst), 1, "the third write is dropped");

    let mut seen = Vec::new();
    ring.consume_batch_owned(|c| seen.push(c.0));
    assert_eq!(seen, vec![0, 1]);
    assert_eq!(drops.load(Ordering::SeqCst), 3, "each item dropped exactly once");
}

/// `try_commit_n` can't publish more than was written.
#[test]
fn miri_try_commit_n_past_the_written_prefix_fails() {
    let mut ring = Ring::<u64>::new(Config::new(3, 1, false));
    let mut r = ring.reserve(4).unwrap();
    assert_eq!(r.extend_from_slice(&[1, 2]), 2);
    let err = r.try_commit_n(3).unwrap_err();
    assert_eq!((err.attempted, err.available), (3, 2));
    // Nothing was published.
    assert!(ring.is_empty());
}

/// `push` hands the value back once the reservation is full, and `extend`
/// takes no more items from the iterator than fit.
#[test]
fn miri_writes_stop_at_the_reservation() {
    let mut ring = Ring::<u64>::new(Config::new(2, 1, false)); // capacity 4
    let mut r = ring.reserve(2).unwrap();
    let mut source = 10..;
    assert_eq!(r.extend(&mut source), 2);
    assert_eq!(source.next(), Some(12), "extend took only what fit");
    assert_eq!(r.push(99), Err(99));
    assert_eq!(r.commit(), 2);
    let mut seen = Vec::new();
    ring.consume_batch(|v| seen.push(*v));
    assert_eq!(seen, vec![10, 11]);
}

// =============================================================================
// StackRing: multi-slot windows (run with `--features stack-ring`)
// =============================================================================

/// `StackRing::reserve` returns one pointer for a window of several slots.
/// Writing past the first slot must stay inside the pointer's provenance:
/// the pointer must be derived from the whole buffer, not from a reference
/// to the first slot.
#[cfg(feature = "stack-ring")]
#[test]
fn miri_stack_ring_reserve_writes_whole_window() {
    use ringmpsc_rs::StackRing;
    let ring: StackRing<u64, 8> = StackRing::new();
    // Safety: single thread, so this is the ring's only producer and consumer;
    // writes stay within the returned `len` (INV-RES-01).
    unsafe {
        let (ptr, len) = ring.reserve(4).expect("empty ring has room");
        assert_eq!(len, 4);
        for i in 0..len {
            ptr.add(i).write(i as u64 + 1);
        }
        ring.commit(len);
    }
    let mut seen = Vec::new();
    // Safety: as above; consume reads only committed slots (INV-INIT-01).
    unsafe { ring.consume_batch(|v| seen.push(*v)) };
    assert_eq!(seen, vec![1, 2, 3, 4]);
}

/// `StackRing::peek` returns one pointer for several readable slots; reading
/// past the first slot must stay inside the pointer's provenance.
#[cfg(feature = "stack-ring")]
#[test]
fn miri_stack_ring_peek_reads_whole_window() {
    use ringmpsc_rs::StackRing;
    let ring: StackRing<u64, 8> = StackRing::new();
    // Safety: single thread; writes stay within `len` (INV-RES-01), and peek
    // reads only committed slots (INV-INIT-01).
    unsafe {
        let (ptr, len) = ring.reserve(3).expect("empty ring has room");
        for i in 0..len {
            ptr.add(i).write(10 + i as u64);
        }
        ring.commit(len);

        let (ptr, len) = ring.peek().expect("three items committed");
        assert_eq!(len, 3);
        let read: Vec<u64> = (0..len).map(|i| ptr.add(i).read()).collect();
        assert_eq!(read, vec![10, 11, 12]);
        ring.advance(len);
    }
}

/// A window that starts mid-buffer and is cut short by the end of the buffer,
/// then the wrapped remainder from slot 0: both the reserve pointer and the
/// peek pointer must reach every slot of their window.
#[cfg(feature = "stack-ring")]
#[test]
fn miri_stack_ring_windows_at_offset_and_after_wrap() {
    use ringmpsc_rs::StackRing;
    let ring: StackRing<u64, 8> = StackRing::new();
    // Safety: single thread, so this is the ring's only producer and consumer.
    // Writes stay within each returned `len` (INV-RES-01); reads stay within
    // the committed, published window returned by `peek` (INV-INIT-01).
    unsafe {
        // Move head and tail to 5, so the next window starts mid-buffer.
        let (ptr, len) = ring.reserve(5).expect("empty ring has room");
        for i in 0..len {
            ptr.add(i).write(0);
        }
        ring.commit(len);
        ring.advance(5);

        // Ask for 6: only slots 5..8 are contiguous, so `len` is 3.
        let (ptr, len) = ring.reserve(6).expect("ring has room");
        assert_eq!(len, 3, "window is cut at the end of the buffer");
        for i in 0..len {
            ptr.add(i).write(100 + i as u64);
        }
        ring.commit(len);

        // The wrapped remainder starts at slot 0.
        let (ptr, len) = ring.reserve(3).expect("ring has room");
        assert_eq!(len, 3);
        for i in 0..len {
            ptr.add(i).write(103 + i as u64);
        }
        ring.commit(len);

        // peek returns the window up to the end of the buffer, then the rest.
        let mut seen = Vec::new();
        while let Some((ptr, len)) = ring.peek() {
            seen.extend((0..len).map(|i| ptr.add(i).read()));
            ring.advance(len);
        }
        assert_eq!(seen, vec![100, 101, 102, 103, 104, 105]);
    }
}

/// `StackProducer::send` copies several items through one reserve pointer
/// with `copy_nonoverlapping`, including across the wrap point.
#[cfg(feature = "stack-ring")]
#[test]
fn miri_stack_channel_send_copies_whole_window() {
    use ringmpsc_rs::StackChannel;
    let channel: StackChannel<u64, 8, 2> = StackChannel::new();
    let producer = channel.register().expect("a producer slot is free");
    let mut consumer = channel.consumer().expect("first consumer");

    assert_eq!(producer.send(&[1, 2, 3, 4, 5, 6]), 6);
    let mut seen = Vec::new();
    consumer.consume_all(|v| seen.push(*v));
    // The next send wraps: slots 6..8, then 0..3.
    assert_eq!(producer.send(&[7, 8, 9, 10, 11]), 5);
    consumer.consume_all(|v| seen.push(*v));
    assert_eq!(seen, (1..=11).collect::<Vec<u64>>());
}

/// #50: a batch larger than the free space sends what fits, across the end
/// of the buffer, on both rings. Miri checks every slot the copy writes is
/// inside a reserved window and every slot read was written.
#[test]
fn miri_heap_send_larger_than_free_space_across_the_wrap() {
    use ringmpsc_rs::{Channel, Config};
    let channel = Channel::<u64>::new(Config::new(3, 1, false)); // 8 slots
    let producer = channel.register().expect("a producer slot is free");
    let mut consumer = channel.consumer().expect("first consumer");
    let mut seen = Vec::new();

    assert_eq!(producer.send(&[1, 2, 3, 4, 5, 6]), 6);
    consumer.consume_all(|v| seen.push(*v));
    // 8 free, 2 before the end of the buffer, 12 asked for: sends 8.
    let items: Vec<u64> = (7..=18).collect();
    assert_eq!(producer.send(&items), 8);
    consumer.consume_all(|v| seen.push(*v));
    assert_eq!(producer.send(&items[8..]), 4);
    consumer.consume_all(|v| seen.push(*v));
    assert_eq!(seen, (1..=18).collect::<Vec<u64>>());
}

/// #50 on the stack ring; see `miri_heap_send_larger_than_free_space_across_the_wrap`.
#[cfg(feature = "stack-ring")]
#[test]
fn miri_stack_send_larger_than_free_space_across_the_wrap() {
    use ringmpsc_rs::StackChannel;
    let channel: StackChannel<u64, 8, 1> = StackChannel::new();
    let producer = channel.register().expect("a producer slot is free");
    let mut consumer = channel.consumer().expect("first consumer");
    let mut seen = Vec::new();

    assert_eq!(producer.send(&[1, 2, 3, 4, 5, 6]), 6);
    consumer.consume_all(|v| seen.push(*v));
    let items: Vec<u64> = (7..=18).collect();
    assert_eq!(producer.send(&items), 8);
    consumer.consume_all(|v| seen.push(*v));
    assert_eq!(producer.send(&items[8..]), 4);
    consumer.consume_all(|v| seen.push(*v));
    assert_eq!(seen, (1..=18).collect::<Vec<u64>>());
}

/// Metrics counters (#60) under concurrency: two producers count sends, the
/// consumer counts receives, and a third thread reads snapshots meanwhile.
/// Each counter has one writer and is read with plain `Relaxed` loads, so
/// Miri checks that no access to them races.
#[test]
fn miri_metrics_counted_concurrently() {
    const PER_PRODUCER: u64 = 12;
    let channel = Channel::<u64>::new(Config::new(3, 2, true));
    let total = 2 * PER_PRODUCER;

    std::thread::scope(|s| {
        for _ in 0..2 {
            let producer = channel.register().expect("register producer");
            s.spawn(move || {
                let items: Vec<u64> = (0..PER_PRODUCER).collect();
                let mut sent = 0;
                while sent < items.len() {
                    sent += producer.send(&items[sent..(sent + 3).min(items.len())]);
                    std::thread::yield_now();
                }
            });
        }
        s.spawn(|| {
            for _ in 0..4 {
                let m = channel.metrics();
                assert!(m.messages_sent <= total && m.messages_received <= total);
                std::thread::yield_now();
            }
        });
        let mut consumer = channel.consumer().expect("take the consumer");
        let mut received = 0;
        while received < total {
            received += consumer.consume_all(|_| {}) as u64;
            std::thread::yield_now();
        }
    });

    let m = channel.metrics();
    assert_eq!(m.messages_sent, total);
    assert_eq!(m.messages_received, total);
    assert!(m.batches_sent >= total / 3, "one batch per successful send");
    assert!(m.batches_received >= 1);
}
