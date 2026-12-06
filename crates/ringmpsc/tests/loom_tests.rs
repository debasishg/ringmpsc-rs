//! Loom-based concurrency tests for ringmpsc-rs.
//!
//! Run with:
//! `cargo test -p ringmpsc-rs --features loom,stack-ring --test loom_tests --release`
//! (`stack-ring` adds the `StackChannel` tests).
//!
//! Loom explores the thread interleavings of each test to find concurrency
//! bugs that only show up under particular schedules.
//!
//! Every test here runs the crate's own code. Under the `loom` feature,
//! `Ring`, `StackRing` and `Channel` use loom's atomics and cells
//! (`src/sync.rs`), and each ring records its buffer accesses in one loom
//! cell per slot. Loom panics with a causality violation when the producer
//! and the consumer touch a slot without a happens-before edge between
//! them, which is what a missing Release or Acquire on `tail` or `head`
//! produces (#61). Other tests assert what `len()`, `is_empty()` and the
//! `closed` flags promise. `scripts/loom-mutation-check.sh` weakens each of
//! those orderings one at a time and checks that a test here fails.

#![cfg(feature = "loom")]

use loom::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use loom::sync::Arc;
use loom::thread;
use ringmpsc_rs::{Channel, Config};

/// A config with one producer and `2^ring_bits` slots.
fn one_producer(ring_bits: u8) -> Config {
    Config::new(ring_bits, 1, false)
}

/// Runs `f` under loom with at most `bound` preemptions. The bound keeps
/// the spin-and-yield loops below from blowing up the search; 2 is enough
/// for every ordering the mutation check removes.
fn model_bounded(bound: usize, f: impl Fn() + Sync + Send + 'static) {
    let mut builder = loom::model::Builder::new();
    builder.preemption_bound = Some(bound);
    builder.check(f);
}

// =============================================================================
// SPSC on the real `Ring`, through `Channel` (INV-SW-01/02, INV-ORD-01..03,
// INV-INIT-01)
// =============================================================================

/// One producer and the consumer, `Box<u64>` items, capacity 2, three items,
/// so the third goes into slot 0 again after the consumer frees it. The
/// items arrive once each and in order. Loom reports a race on the buffer if
/// a commit isn't Release, the consumer's `tail` load isn't Acquire, the
/// consumer's `head` store isn't Release, or the producer's `head` refresh
/// isn't Acquire.
#[test]
fn loom_spsc_box_across_the_wrap() {
    model_bounded(2, || {
        const ITEMS: u64 = 3;
        let channel = Channel::<Box<u64>>::new(one_producer(1));
        let producer = channel.register().expect("one producer");

        let sender = thread::spawn(move || {
            for i in 0..ITEMS {
                while !producer.push(Box::new(i)) {
                    thread::yield_now();
                }
            }
        });

        let mut consumer = channel.consumer().expect("one consumer");
        let mut received = Vec::new();
        while (received.len() as u64) < ITEMS {
            if consumer.consume_all_owned(|item| received.push(*item)) == 0 {
                thread::yield_now();
            }
        }
        sender.join().expect("producer thread");
        assert_eq!(received, (0..ITEMS).collect::<Vec<_>>());
    });
}

/// The producer side of the wrap tests below: `ITEMS` `u64`s, one push at a
/// time, into a ring of 2 slots, so the third reuses slot 0.
const WRAP_ITEMS: u64 = 3;

/// One producer pushes `WRAP_ITEMS` items into a 2-slot ring while the
/// consumer drains with `consume`, which returns how many items it took.
/// Every item arrives once, in order. One test per consume path, so the
/// mutation check can tell which path's `tail` Acquire or `head` Release a
/// test covers.
fn channel_wrap(consume: fn(&mut ringmpsc_rs::Consumer<u64>, &mut Vec<u64>) -> usize) {
    model_bounded(2, move || {
        let channel = Channel::<u64>::new(one_producer(1));
        let producer = channel.register().expect("one producer");

        let sender = thread::spawn(move || {
            for i in 0..WRAP_ITEMS {
                while !producer.push(i) {
                    thread::yield_now();
                }
            }
        });

        let mut consumer = channel.consumer().expect("one consumer");
        let mut received = Vec::new();
        while (received.len() as u64) < WRAP_ITEMS {
            if consume(&mut consumer, &mut received) == 0 {
                thread::yield_now();
            }
        }
        sender.join().expect("producer thread");
        assert_eq!(received, (0..WRAP_ITEMS).collect::<Vec<_>>());
    });
}

/// `recv`: `readable`'s Acquire refresh of `cached_tail`, then `advance`'s
/// Release store of `head`.
#[test]
fn loom_recv_across_the_wrap() {
    channel_wrap(|consumer, received| {
        let mut out = [0u64; 2];
        let n = consumer.recv(&mut out);
        received.extend_from_slice(&out[..n]);
        n
    });
}

/// `consume_all_up_to`: `consume_up_to_shared`.
#[test]
fn loom_consume_all_up_to_across_the_wrap() {
    channel_wrap(|consumer, received| consumer.consume_all_up_to(2, |&item| received.push(item)));
}

/// `consume_all_up_to_owned`: `consume_up_to_owned_shared`.
#[test]
fn loom_consume_all_up_to_owned_across_the_wrap() {
    channel_wrap(|consumer, received| {
        consumer.consume_all_up_to_owned(2, |item| received.push(item))
    });
}

/// Partial reservations (INV-RES-01): capacity 4, and the producer writes 5
/// items with `reserve(3)`, looping as `CLAUDE.md` says to, while the
/// consumer drains. A reservation can end at the end of the buffer and
/// hold fewer than 3 slots; it must never overlap slots the consumer holds.
#[test]
fn loom_partial_reservations() {
    model_bounded(2, || {
        const ITEMS: u64 = 5;
        let channel = Channel::<u64>::new(one_producer(2));
        let mut producer = channel.register().expect("one producer");

        let sender = thread::spawn(move || {
            let mut items = 0..ITEMS;
            let mut remaining = ITEMS as usize;
            while remaining > 0 {
                if let Some(mut r) = producer.reserve(remaining.min(3)) {
                    r.extend(items.by_ref());
                    remaining -= r.commit();
                } else {
                    thread::yield_now();
                }
            }
        });

        let mut consumer = channel.consumer().expect("one consumer");
        let mut received = Vec::new();
        while (received.len() as u64) < ITEMS {
            if consumer.consume_all(|&item| received.push(item)) == 0 {
                thread::yield_now();
            }
        }
        sender.join().expect("producer thread");
        assert_eq!(received, (0..ITEMS).collect::<Vec<_>>());
    });
}

/// Batch `send` takes as many slots as are free (`reserve_up_to`, #50):
/// capacity 2, 3 items sent in one batch while the consumer drains.
#[test]
fn loom_batch_send_partial() {
    model_bounded(2, || {
        const ITEMS: u64 = 3;
        let channel = Channel::<u64>::new(one_producer(1));
        let producer = channel.register().expect("one producer");

        let sender = thread::spawn(move || {
            let items: Vec<u64> = (0..ITEMS).collect();
            let mut sent = 0;
            while sent < items.len() {
                let n = producer.send(&items[sent..]);
                if n == 0 {
                    thread::yield_now();
                }
                sent += n;
            }
        });

        let mut consumer = channel.consumer().expect("one consumer");
        let mut received = Vec::new();
        while (received.len() as u64) < ITEMS {
            if consumer.consume_all(|&item| received.push(item)) == 0 {
                thread::yield_now();
            }
        }
        sender.join().expect("producer thread");
        assert_eq!(received, (0..ITEMS).collect::<Vec<_>>());
    });
}

/// `close()` racing pushes (INV-CH-04, #45). Every push that returned
/// `true` is delivered once, in order, and no push succeeds once the
/// producer has seen the ring closed. The consumer drains while the close
/// races, and once more after both threads are done.
#[test]
fn loom_close_races_push() {
    model_bounded(2, || {
        let channel = Channel::<Box<u64>>::new(one_producer(1));
        let producer = channel.register().expect("one producer");

        let sender = thread::spawn(move || {
            let mut pushed = Vec::new();
            for i in 0..2 {
                if producer.push(Box::new(i)) {
                    pushed.push(i);
                } else {
                    assert!(producer.is_closed(), "push failed on an empty ring");
                }
            }
            assert!(!producer.is_closed() || !producer.push(Box::new(9)), "a push succeeded after close");
            pushed
        });

        let closer = {
            let channel = channel.clone();
            thread::spawn(move || channel.close())
        };

        let mut consumer = channel.consumer().expect("one consumer");
        let mut received = Vec::new();
        consumer.consume_all_owned(|item| received.push(*item));

        let pushed = sender.join().expect("producer thread");
        closer.join().expect("closer thread");
        consumer.consume_all_owned(|item| received.push(*item));
        assert!(channel.is_closed());
        assert_eq!(received, pushed, "every successful push arrives once, in order");
    });
}

/// `len()` from a third thread while the producer and consumer run is a
/// consistent snapshot: never an old `tail` with a newer `head` (wraps to
/// about 2^64), never a new `tail` with an old `head` (more than the
/// capacity).
///
/// The observer is a spawned thread, not the model's main thread: with the
/// loads on the main thread, loom never interleaved them with the other two
/// threads, and the test passed even with the old, broken `len()`.
#[test]
fn loom_len_snapshot_from_observer() {
    model_bounded(2, || {
        const CAPACITY: usize = 2;
        const ITEMS: u64 = 3;
        let channel = Channel::<u64>::new(one_producer(1));
        let producer = channel.register().expect("one producer");

        let sender = thread::spawn(move || {
            // Bounded retries keep loom's search finite.
            let mut sent = 0;
            for _ in 0..8 {
                if sent == ITEMS {
                    break;
                }
                if producer.push(sent) {
                    sent += 1;
                } else {
                    thread::yield_now();
                }
            }
        });

        let receiver = {
            let channel = channel.clone();
            thread::spawn(move || {
                let mut consumer = channel.consumer().expect("one consumer");
                let mut received = 0;
                for _ in 0..8 {
                    if received == ITEMS {
                        break;
                    }
                    let n = consumer.consume_all_up_to(1, |_| {});
                    if n == 0 {
                        thread::yield_now();
                    }
                    received += n as u64;
                }
            })
        };

        let observer = {
            let channel = channel.clone();
            thread::spawn(move || {
                let ring = channel.get_ring(0).expect("ring 0");
                for _ in 0..2 {
                    let len = ring.len();
                    assert!(len <= CAPACITY, "len() = {len} > capacity {CAPACITY}");
                }
            })
        };

        observer.join().expect("observer: len() out of range");
        sender.join().expect("producer thread");
        receiver.join().expect("consumer thread");
    });
}

/// `is_empty()` from a third thread never pairs a stale `tail` with a newer
/// `head`. One item is in the ring before the threads start, so the
/// observer reads `tail >= 1`. The producer commits a second item (`tail`
/// 1 → 2), and the consumer takes one item only after it has seen both
/// (`head` 0 → 1). Every `(head, tail)` pair the observer may legally see
/// is non-empty; only a `head` load without Acquire can pair `head = 1`
/// with the stale `tail = 1`.
#[test]
fn loom_is_empty_from_observer() {
    model_bounded(2, || {
        let channel = Channel::<u64>::new(one_producer(1));
        let producer = channel.register().expect("one producer");
        assert!(producer.push(0), "an empty ring takes the item");

        let sender = thread::spawn(move || {
            assert!(producer.push(1), "the ring has a free slot");
        });

        let receiver = {
            let channel = channel.clone();
            thread::spawn(move || {
                let mut consumer = channel.consumer().expect("one consumer");
                let ring = channel.get_ring(0).expect("ring 0");
                // Bounded wait for the second item keeps loom's search finite.
                for _ in 0..4 {
                    if ring.len() == 2 {
                        assert_eq!(consumer.consume_all_up_to(1, |_| {}), 1);
                        return;
                    }
                    thread::yield_now();
                }
            })
        };

        let observer = {
            let channel = channel.clone();
            thread::spawn(move || {
                let ring = channel.get_ring(0).expect("ring 0");
                assert!(!ring.is_empty(), "is_empty() with an item in the ring");
            })
        };

        observer.join().expect("observer: is_empty() was wrong");
        sender.join().expect("producer thread");
        receiver.join().expect("consumer thread");
    });
}

/// A producer that closes its own ring after its last push: a consumer that
/// sees the ring closed then drains every item (`Ring::close` is Release,
/// `Ring::is_closed` Acquire).
#[test]
fn loom_drain_after_the_producer_closes() {
    model_bounded(2, || {
        let channel = Channel::<u64>::new(one_producer(1));
        let producer = channel.register().expect("one producer");

        let sender = thread::spawn(move || {
            assert!(producer.push(0), "an empty ring takes the item");
            assert!(producer.push(1), "the ring has a free slot");
            producer.close();
        });

        let receiver = {
            let channel = channel.clone();
            thread::spawn(move || {
                let mut consumer = channel.consumer().expect("one consumer");
                let closed = channel.get_ring(0).expect("ring 0").is_closed();
                let mut received = Vec::new();
                consumer.consume_all_owned(|item| received.push(item));
                if closed {
                    assert_eq!(received, [0, 1], "the ring was closed but the drain missed items");
                }
            })
        };

        sender.join().expect("producer thread");
        receiver.join().expect("consumer: drain after close was short");
    });
}

/// A thread that sees the channel closed also sees every ring closed
/// (INV-CH-04: `Channel::close` sets its flag with Release after closing
/// the rings, and `Channel::is_closed` loads it with Acquire).
#[test]
fn loom_channel_closed_after_its_rings() {
    model_bounded(2, || {
        let channel = Channel::<u64>::new(one_producer(1));
        let producer = channel.register().expect("one producer");

        let closer = {
            let channel = channel.clone();
            thread::spawn(move || channel.close())
        };

        let observer = {
            let channel = channel.clone();
            thread::spawn(move || {
                if channel.is_closed() {
                    let ring = channel.get_ring(0).expect("ring 0");
                    assert!(ring.is_closed(), "the channel is closed but its ring isn't");
                }
            })
        };

        closer.join().expect("closer thread");
        observer.join().expect("observer: channel closed before its ring");
        drop(producer);
    });
}

// =============================================================================
// Commit, then the wake flag (INV-CH-06), as `ringmpsc-stream` does it
// =============================================================================

/// The stream's sender commits and then asks `producer_should_wake()`; its
/// receiver sets the flag and then rechecks the rings before it parks. With
/// the real ring's `tail` and the real `wake_flag()`, either the recheck
/// finds the item or the producer wakes the consumer.
#[test]
fn loom_commit_then_wake_flag_on_the_real_ring() {
    model_bounded(3, || {
        let channel = Channel::<u64>::new(one_producer(1));
        let producer = channel.register().expect("one producer");
        let (flag, mut wake) = ringmpsc_rs::wake_flag();

        let sender = thread::spawn(move || {
            assert!(producer.push(7), "an empty ring takes the item");
            flag.producer_should_wake()
        });

        let mut consumer = channel.consumer().expect("one consumer");
        wake.consumer_will_park();
        let recheck_found = consumer.consume_all(|_| {}) > 0;

        let woke = sender.join().expect("producer thread");
        assert!(
            recheck_found || woke,
            "lost wake-up: the recheck missed the commit and the producer didn't wake"
        );
    });
}

// =============================================================================
// `StackRing`, through `StackChannel`
// =============================================================================

/// As `loom_spsc_box_across_the_wrap`, on the stack ring.
#[cfg(feature = "stack-ring")]
#[test]
fn loom_stack_spsc_box_across_the_wrap() {
    model_bounded(2, || {
        const ITEMS: u64 = 3;
        let channel = Arc::new(ringmpsc_rs::StackChannel::<Box<u64>, 2, 1>::new());

        let sender = {
            let channel = Arc::clone(&channel);
            thread::spawn(move || {
                let producer = channel.register().expect("one producer");
                for i in 0..ITEMS {
                    while !producer.push(Box::new(i)) {
                        thread::yield_now();
                    }
                }
            })
        };

        let mut consumer = channel.consumer().expect("one consumer");
        let mut received = Vec::new();
        while (received.len() as u64) < ITEMS {
            if consumer.consume_all_owned(|item| received.push(*item)) == 0 {
                thread::yield_now();
            }
        }
        drop(consumer);
        sender.join().expect("producer thread");
        assert_eq!(received, (0..ITEMS).collect::<Vec<_>>());
    });
}

#[cfg(feature = "stack-ring")]
type StackChannel2 = ringmpsc_rs::StackChannel<u64, 2, 1>;

/// As `channel_wrap`, on the stack ring. `consume` gets the channel too, for
/// the `peek`/`advance` test.
#[cfg(feature = "stack-ring")]
fn stack_wrap(
    consume: for<'a> fn(&'a StackChannel2, &mut ringmpsc_rs::StackConsumer<'a, u64, 2, 1>, &mut Vec<u64>) -> usize,
) {
    model_bounded(2, move || {
        let channel = Arc::new(StackChannel2::new());

        let sender = {
            let channel = Arc::clone(&channel);
            thread::spawn(move || {
                let producer = channel.register().expect("one producer");
                for i in 0..WRAP_ITEMS {
                    while !producer.push(i) {
                        thread::yield_now();
                    }
                }
            })
        };

        let mut consumer = channel.consumer().expect("one consumer");
        let mut received = Vec::new();
        while (received.len() as u64) < WRAP_ITEMS {
            if consume(&channel, &mut consumer, &mut received) == 0 {
                thread::yield_now();
            }
        }
        drop(consumer);
        sender.join().expect("producer thread");
        assert_eq!(received, (0..WRAP_ITEMS).collect::<Vec<_>>());
    });
}

/// `StackChannel::consume_all`: `StackRing::consume_batch`.
#[cfg(feature = "stack-ring")]
#[test]
fn loom_stack_consume_all_across_the_wrap() {
    stack_wrap(|_, consumer, received| consumer.consume_all(|&item| received.push(item)));
}

/// `StackChannel::consume_all_up_to`: `StackRing::consume_up_to`.
#[cfg(feature = "stack-ring")]
#[test]
fn loom_stack_consume_all_up_to_across_the_wrap() {
    stack_wrap(|_, consumer, received| consumer.consume_all_up_to(2, |&item| received.push(item)));
}

/// `StackRing::peek` (Acquire refresh of `cached_tail`) and `advance`
/// (Release store of `head`), called directly while the test holds the
/// channel's one consumer handle.
#[cfg(feature = "stack-ring")]
#[test]
fn loom_stack_peek_advance_across_the_wrap() {
    stack_wrap(|channel, _consumer, received| {
        let ring = channel.get_ring(0).expect("ring 0");
        // Safety: (INV-SW-02) this thread holds the channel's only consumer
        // handle, so it is the ring's one consumer; it reads only the `len`
        // published slots `peek` returned (INV-INIT-01), and none after
        // `advance` hands them back.
        unsafe {
            let Some((ptr, len)) = ring.peek() else {
                return 0;
            };
            for k in 0..len {
                received.push(*ptr.add(k));
            }
            ring.advance(len);
            len
        }
    });
}

/// As `loom_is_empty_from_observer`, on the stack ring. The model's main
/// thread is the producer, since a `StackProducer` borrows the channel.
#[cfg(feature = "stack-ring")]
#[test]
fn loom_stack_is_empty_from_observer() {
    model_bounded(2, || {
        let channel = Arc::new(StackChannel2::new());
        let producer = channel.register().expect("one producer");
        assert!(producer.push(0), "an empty ring takes the item");

        let receiver = {
            let channel = Arc::clone(&channel);
            thread::spawn(move || {
                let mut consumer = channel.consumer().expect("one consumer");
                let ring = channel.get_ring(0).expect("ring 0");
                for _ in 0..4 {
                    if ring.len() == 2 {
                        assert_eq!(consumer.consume_all_up_to(1, |_| {}), 1);
                        return;
                    }
                    thread::yield_now();
                }
            })
        };

        let observer = {
            let channel = Arc::clone(&channel);
            thread::spawn(move || {
                assert!(!channel.get_ring(0).expect("ring 0").is_empty(), "is_empty() with an item in the ring");
            })
        };

        assert!(producer.push(1), "the ring has a free slot");
        observer.join().expect("observer: is_empty() was wrong");
        receiver.join().expect("consumer thread");
    });
}

/// As `loom_drain_after_the_producer_closes`, on the stack ring.
#[cfg(feature = "stack-ring")]
#[test]
fn loom_stack_drain_after_the_producer_closes() {
    model_bounded(2, || {
        let channel = Arc::new(StackChannel2::new());
        let producer = channel.register().expect("one producer");

        let receiver = {
            let channel = Arc::clone(&channel);
            thread::spawn(move || {
                let mut consumer = channel.consumer().expect("one consumer");
                let closed = channel.get_ring(0).expect("ring 0").is_closed();
                let mut received = Vec::new();
                consumer.consume_all(|&item| received.push(item));
                if closed {
                    assert_eq!(received, [0, 1], "the ring was closed but the drain missed items");
                }
            })
        };

        assert!(producer.push(0), "an empty ring takes the item");
        assert!(producer.push(1), "the ring has a free slot");
        producer.close();
        receiver.join().expect("consumer: drain after close was short");
    });
}

/// As `loom_channel_closed_after_its_rings`, on `StackChannel`.
#[cfg(feature = "stack-ring")]
#[test]
fn loom_stack_channel_closed_after_its_rings() {
    model_bounded(2, || {
        let channel = Arc::new(StackChannel2::new());
        let _producer = channel.register().expect("one producer");

        let closer = {
            let channel = Arc::clone(&channel);
            thread::spawn(move || channel.close())
        };

        let observer = {
            let channel = Arc::clone(&channel);
            thread::spawn(move || {
                if channel.is_closed() {
                    let ring = channel.get_ring(0).expect("ring 0");
                    assert!(ring.is_closed(), "the channel is closed but its ring isn't");
                }
            })
        };

        closer.join().expect("closer thread");
        observer.join().expect("observer: channel closed before its ring");
    });
}

// =============================================================================
// Registration vs close (#45, INV-CH-04)
//
// These run the real `Registry` from `src/registry.rs` over loom's atomic,
// not a copy, so a change to its orderings or its CAS loop is what loom sees.
// =============================================================================

type LoomRegistry = ringmpsc_rs::Registry<AtomicUsize>;

fn loom_registry() -> LoomRegistry {
    ringmpsc_rs::Registry::from_word(AtomicUsize::new(0))
}

/// A `register()` racing `close()` either gets an id that `close()` counted,
/// so its ring is closed, or fails with `Closed`. It never gets an id that
/// `close()` missed (bug 3 of #45).
#[test]
fn loom_register_vs_close() {
    loom::model(|| {
        let registry = Arc::new(loom_registry());
        let r = Arc::clone(&registry);
        let registrar = thread::spawn(move || r.claim(2));

        let closed_count = registry.close();
        let claimed = registrar.join().expect("registrar thread");

        match claimed {
            Ok(id) => assert!(
                id < closed_count,
                "id {id} registered but close() only saw {closed_count}"
            ),
            Err(e) => assert_eq!(e, ringmpsc_rs::ClaimError::Closed),
        }
        assert!(registry.is_closed());
        assert_eq!(registry.claim(2), Err(ringmpsc_rs::ClaimError::Closed));
    });
}

/// Two `register()`s race for the last slot while a reader checks the count.
/// The count never passes the limit, not even for an instant, so a reader
/// slicing `rings[..count]` stays in bounds (bug 2 of #45).
#[test]
fn loom_register_never_exceeds_max() {
    loom::model(|| {
        let registry = Arc::new(loom_registry());
        let claimers: Vec<_> = (0..2)
            .map(|_| {
                let r = Arc::clone(&registry);
                thread::spawn(move || r.claim(1))
            })
            .collect();

        for _ in 0..2 {
            let count = registry.count();
            assert!(count <= 1, "count {count} passed the limit 1");
        }

        let results: Vec<_> = claimers
            .into_iter()
            .map(|h| h.join().expect("claimer thread"))
            .collect();
        let won = results.iter().filter(|r| r.is_ok()).count();
        assert_eq!(won, 1, "exactly one claim gets the one slot: {results:?}");
        assert!(results.contains(&Ok(0)));
        assert!(results.contains(&Err(ringmpsc_rs::ClaimError::Full)));
        assert_eq!(registry.count(), 1);
    });
}

/// `producer_count()` synchronizes with `register()`: a thread that sees the
/// new count also sees what the registering thread wrote before registering.
/// The write is to a loom `UnsafeCell`, so loom reports a data race if the
/// claim's Release or the count's Acquire is missing.
#[test]
fn loom_producer_count_synchronizes_with_register() {
    loom::model(|| {
        let registry = Arc::new(loom_registry());
        let config = Arc::new(loom::cell::UnsafeCell::new(0u64));

        let (r, c) = (Arc::clone(&registry), Arc::clone(&config));
        let registrar = thread::spawn(move || {
            // Safety: only this thread writes, and only before its claim, which
            // publishes it (INV-CH-04: producer_count() synchronizes with
            // register()); loom checks the access.
            c.with_mut(|p| unsafe { *p = 42 });
            r.claim(1).expect("the only claim");
        });

        // Wait to see the registration, as a coordinator polling
        // `producer_count()` would. Without the wait, loom may never schedule
        // the read after the claim, and the test would check nothing.
        while registry.count_acquire() == 0 {
            thread::yield_now();
        }
        // Safety: (INV-CH-04) ordered after the write by the claim's Release and the
        // count's Acquire; loom checks that.
        let seen = config.with(|p| unsafe { *p });
        assert_eq!(seen, 42);
        registrar.join().expect("registrar thread");
    });
}

// =============================================================================
// Send gates (INV-CH-05), on the real `GatesImpl` over loom's AtomicUsize.
// =============================================================================

/// A send that opened its section before the close commits before the
/// consumer's final drain; one that opens after the close sends nothing.
/// The "commit" is a write to a loom `UnsafeCell`, and the final drain reads
/// it once the gates are quiet, so loom reports a race if the drain could run
/// before an open section's commit.
#[test]
fn loom_gate_section_before_close_is_drained() {
    loom::model(|| {
        let gates = Arc::new(ringmpsc_rs::GatesImpl::from_words([AtomicUsize::new(0)]));
        let slot = Arc::new(loom::cell::UnsafeCell::new(0u64));

        let (g, s) = (Arc::clone(&gates), Arc::clone(&slot));
        let sender = thread::spawn(move || {
            if let Some(section) = g.begin(0) {
                // Safety: (INV-CH-05) written only inside the section, which
                // the consumer waits for before reading.
                s.with_mut(|p| unsafe { *p = 42 });
                let _ = section.end();
                true
            } else {
                false
            }
        });

        gates.close();
        // Wait for quiet, as the consumer's final drain does.
        while !gates.is_quiet() {
            thread::yield_now();
        }
        // Safety: (INV-CH-05) every section that wrote has ended, and
        // `is_quiet()`'s Acquire orders that write before this read; loom
        // checks it.
        let seen = slot.with(|p| unsafe { *p });

        let sent = sender.join().expect("sender thread");
        assert_eq!(seen, if sent { 42 } else { 0 }, "a sent item was missed");
        assert!(gates.begin(0).is_none(), "closed gates refuse sections");
    });
}

/// INV-CH-06: a producer that commits and checks the wake flag, racing a
/// consumer that sets the flag and rechecks before parking. Either the
/// recheck sees the commit or the producer wakes the consumer. Runs the real
/// `WakeFlagImpl`; the commit is a Release store, like `Ring`'s tail.
#[test]
fn loom_wake_flag_no_lost_wakeup() {
    loom::model(|| {
        let flag = Arc::new(ringmpsc_rs::WakeFlagImpl::from_word(AtomicUsize::new(0)));
        let tail = Arc::new(AtomicU64::new(0));

        let (f, t) = (Arc::clone(&flag), Arc::clone(&tail));
        let producer = thread::spawn(move || {
            t.store(1, Ordering::Release);
            f.producer_should_wake()
        });

        let mut consumer = ringmpsc_rs::WakeConsumerImpl::new();
        consumer.consumer_will_park(&flag);
        let recheck_saw = tail.load(Ordering::Acquire) == 1;

        let woke = producer.join().expect("producer thread");
        assert!(recheck_saw || woke, "lost wake-up: recheck missed the commit and the producer didn't wake");
    });
}

/// INV-CH-06 across a clear: the consumer parks, runs again (clearing the
/// flag), and parks a second time, while one commit races all of it. A
/// producer that reads the clear must be caught by the second recheck.
#[test]
fn loom_wake_flag_no_lost_wakeup_after_clear() {
    loom::model(|| {
        let flag = Arc::new(ringmpsc_rs::WakeFlagImpl::from_word(AtomicUsize::new(0)));
        let tail = Arc::new(AtomicU64::new(0));

        let (f, t) = (Arc::clone(&flag), Arc::clone(&tail));
        let producer = thread::spawn(move || {
            t.store(1, Ordering::Release);
            f.producer_should_wake()
        });

        let mut consumer = ringmpsc_rs::WakeConsumerImpl::new();
        consumer.consumer_will_park(&flag);
        let first = tail.load(Ordering::Acquire) == 1;
        consumer.consumer_is_awake(&flag);
        consumer.consumer_will_park(&flag);
        let second = tail.load(Ordering::Acquire) == 1;

        let woke = producer.join().expect("producer thread");
        assert!(first || second || woke, "lost wake-up after the consumer cleared the flag");
    });
}

/// The metrics counters' load+store add (#60), on the real `CounterImpl`:
/// with one writer and a concurrent reader, no count is lost, and the reader
/// only ever sees a value the writer stored.
#[test]
fn loom_single_writer_counter() {
    loom::model(|| {
        let counter = Arc::new(ringmpsc_rs::CounterImpl::<AtomicU64>::new());
        let writer = {
            let counter = Arc::clone(&counter);
            thread::spawn(move || {
                counter.add(1);
                counter.add(2);
            })
        };
        let seen = counter.get();
        assert!(matches!(seen, 0 | 1 | 3), "reader saw {seen}, which the writer never stored");
        writer.join().expect("writer thread");
        assert_eq!(counter.get(), 3, "a count was lost");
    });
}

/// Why the counters need a single writer: with two, loom finds the
/// interleaving where both read 0 and one add is lost.
#[test]
#[should_panic(expected = "a count was lost")]
fn loom_counter_two_writers_lose_a_count() {
    loom::model(|| {
        let counter = Arc::new(ringmpsc_rs::CounterImpl::<AtomicU64>::new());
        let other = {
            let counter = Arc::clone(&counter);
            thread::spawn(move || counter.add(1))
        };
        counter.add(1);
        other.join().expect("writer thread");
        assert_eq!(counter.get(), 2, "a count was lost");
    });
}
