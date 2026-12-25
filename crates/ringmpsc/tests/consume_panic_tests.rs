//! A consume handler that panics must not cause a double drop (INV-DROP-03, #58).
//!
//! Every consume loop moves an item out of its slot before it calls the
//! handler. These tests panic in the handler partway through a batch, catch
//! the unwind, and check that each item is dropped exactly once and that the
//! items not yet handed out are still delivered, once, in order.
//!
//! They cover every consume loop: the four on `Ring` (through `Consumer`)
//! and the three on `StackRing` (through `StackConsumer`), plus a batch
//! limit below the items available, a panic in `T::drop` instead of the
//! handler, a batch that wraps the end of the buffer (panicking after the
//! wrap, and before it with the rest of the batch still to come), and the
//! receive metrics after a panic. Items own a `Box`,
//! so under Miri a double drop is also reported as a double free:
//!
//! ```text
//! cargo test -p ringmpsc-rs --features stack-ring --release --test consume_panic_tests
//! cargo +nightly-2026-09-17 miri test -p ringmpsc-rs --features stack-ring --test consume_panic_tests
//! ```

use ringmpsc_rs::{Channel, Config};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

/// Items pushed per test; the handler panics on the item at `PANIC_AT`.
const ITEMS: u64 = 4;
const PANIC_AT: u64 = 2;

/// Slots in every ring these tests build (`ring_bits = 3`, `N = 8`).
const CAPACITY: u64 = 8;

/// Fillers pushed and consumed before the test items, so that the test batch
/// starts at slot 6 and wraps past the end of the buffer. Item `PANIC_AT`
/// lands in slot 0, so the panic comes in the second contiguous run.
const WRAP_SKIP: u64 = CAPACITY - PANIC_AT;

/// As `WRAP_SKIP`, but the batch starts at slot 5: item `PANIC_AT` is in the
/// last slot of the first run, and item 3 waits in slot 0 for a second run
/// that the panic cuts off.
const WRAP_SKIP_PANIC_FIRST_RUN: u64 = CAPACITY - PANIC_AT - 1;

/// An item that owns heap memory and counts its drops.
struct Item {
    value: Box<u64>,
    drops: Arc<AtomicUsize>,
    /// `Drop` panics, after counting the drop.
    panic_on_drop: bool,
}

impl Item {
    fn new(value: u64, drops: &Arc<AtomicUsize>) -> Self {
        Self {
            value: Box::new(value),
            drops: Arc::clone(drops),
            panic_on_drop: false,
        }
    }

    /// Item `value`, whose `Drop` panics if it is `PANIC_AT` and
    /// `drop_panics` is set.
    fn test_item(value: u64, drops: &Arc<AtomicUsize>, drop_panics: bool) -> Self {
        let mut item = Self::new(value, drops);
        item.panic_on_drop = drop_panics && value == PANIC_AT;
        item
    }
}

impl Drop for Item {
    fn drop(&mut self) {
        self.drops.fetch_add(1, Ordering::Relaxed);
        assert!(!self.panic_on_drop, "Item {} panics in drop", self.value);
    }
}

/// The handler's panic: fires on item `PANIC_AT`.
fn panic_at(value: u64) {
    assert_ne!(value, PANIC_AT, "handler panics on item {value}");
}

/// Runs `consume` once, expecting it to panic on item `PANIC_AT`. Returns the
/// values the handler saw.
fn consume_until_panic(consume: impl FnOnce(&mut Vec<u64>)) -> Vec<u64> {
    let mut seen = Vec::new();
    let result = catch_unwind(AssertUnwindSafe(|| consume(&mut seen)));
    assert!(result.is_err(), "the handler should have panicked");
    seen
}

/// Checks the state after the panic: items `0..=PANIC_AT` were handed out and
/// dropped once; the rest are delivered by `drain`, once, in order; dropping
/// the channel then drops nothing more.
fn check_after_panic(seen: &[u64], drops: &AtomicUsize, drain: impl FnOnce() -> Vec<u64>) {
    let handed_out: Vec<u64> = (0..=PANIC_AT).collect();
    assert_eq!(seen, handed_out, "items handed out before the panic");
    assert_eq!(
        drops.load(Ordering::Relaxed),
        handed_out.len(),
        "each item handed out is dropped exactly once"
    );

    let rest: Vec<u64> = (PANIC_AT + 1..ITEMS).collect();
    assert_eq!(
        drain(),
        rest,
        "items after the panic are delivered once, in order"
    );
    assert_eq!(drops.load(Ordering::Relaxed), ITEMS as usize);
}

// ---------------------------------------------------------------------------
// Heap `Ring`, through `Channel` / `Consumer`
// ---------------------------------------------------------------------------

fn heap_channel(drops: &Arc<AtomicUsize>) -> Channel<Item> {
    heap_channel_with(drops, false, 0, false)
}

/// Pushes items `0..ITEMS` into a fresh channel. First pushes and consumes
/// `skip` fillers, which moves the batch's start to slot `skip`. With
/// `drop_panics`, item `PANIC_AT` panics in `Drop`.
fn heap_channel_with(
    drops: &Arc<AtomicUsize>,
    metrics: bool,
    skip: u64,
    drop_panics: bool,
) -> Channel<Item> {
    let channel = Channel::new(Config::new(3, 1, metrics));
    let producer = channel.register().expect("register a producer");
    let filler_drops = Arc::new(AtomicUsize::new(0));
    for v in 0..skip {
        assert!(producer.push(Item::new(v, &filler_drops)), "ring has room");
    }
    let mut consumer = channel.consumer().expect("take the consumer");
    assert_eq!(consumer.consume_all(|_| {}), skip as usize);
    drop(consumer);
    for v in 0..ITEMS {
        assert!(
            producer.push(Item::test_item(v, drops, drop_panics)),
            "ring has room"
        );
    }
    channel
}

fn heap_drain(channel: &Channel<Item>) -> Vec<u64> {
    let mut consumer = channel.consumer().expect("take the consumer");
    let mut rest = Vec::new();
    consumer.consume_all(|item| rest.push(*item.value));
    rest
}

#[test]
fn heap_consume_all_panic_drops_once() {
    let drops = Arc::new(AtomicUsize::new(0));
    let channel = heap_channel(&drops);
    let seen = consume_until_panic(|seen| {
        let mut consumer = channel.consumer().expect("take the consumer");
        consumer.consume_all(|item| {
            seen.push(*item.value);
            panic_at(*item.value);
        });
    });
    check_after_panic(&seen, &drops, || heap_drain(&channel));
    drop(channel);
    assert_eq!(drops.load(Ordering::Relaxed), ITEMS as usize);
}

#[test]
fn heap_consume_all_owned_panic_drops_once() {
    let drops = Arc::new(AtomicUsize::new(0));
    let channel = heap_channel(&drops);
    let seen = consume_until_panic(|seen| {
        let mut consumer = channel.consumer().expect("take the consumer");
        consumer.consume_all_owned(|item| {
            seen.push(*item.value);
            panic_at(*item.value);
        });
    });
    check_after_panic(&seen, &drops, || heap_drain(&channel));
    drop(channel);
    assert_eq!(drops.load(Ordering::Relaxed), ITEMS as usize);
}

#[test]
fn heap_consume_all_up_to_panic_drops_once() {
    let drops = Arc::new(AtomicUsize::new(0));
    let channel = heap_channel(&drops);
    let seen = consume_until_panic(|seen| {
        let mut consumer = channel.consumer().expect("take the consumer");
        consumer.consume_all_up_to(ITEMS as usize, |item| {
            seen.push(*item.value);
            panic_at(*item.value);
        });
    });
    check_after_panic(&seen, &drops, || heap_drain(&channel));
    drop(channel);
    assert_eq!(drops.load(Ordering::Relaxed), ITEMS as usize);
}

#[test]
fn heap_consume_all_up_to_owned_panic_drops_once() {
    let drops = Arc::new(AtomicUsize::new(0));
    let channel = heap_channel(&drops);
    let seen = consume_until_panic(|seen| {
        let mut consumer = channel.consumer().expect("take the consumer");
        consumer.consume_all_up_to_owned(ITEMS as usize, |item| {
            seen.push(*item.value);
            panic_at(*item.value);
        });
    });
    check_after_panic(&seen, &drops, || heap_drain(&channel));
    drop(channel);
    assert_eq!(drops.load(Ordering::Relaxed), ITEMS as usize);
}

/// The guard must not lose items when the panic leaves them in the ring and
/// the channel is dropped without another consume: `Ring::drop` drops each
/// remaining item exactly once.
#[test]
fn heap_panic_then_drop_channel_drops_each_item_once() {
    let drops = Arc::new(AtomicUsize::new(0));
    let channel = heap_channel(&drops);
    let _ = consume_until_panic(|seen| {
        let mut consumer = channel.consumer().expect("take the consumer");
        consumer.consume_all(|item| {
            seen.push(*item.value);
            panic_at(*item.value);
        });
    });
    drop(channel);
    assert_eq!(drops.load(Ordering::Relaxed), ITEMS as usize);
}

/// A batch limit below the items available: the loop stops at `end`, not
/// `tail`, so the unwind must publish `head` at the panic, and the item past
/// `end` must stay in the ring.
#[test]
fn heap_consume_all_up_to_partial_batch_panic_drops_once() {
    let max = (PANIC_AT + 1) as usize;
    assert!(max < ITEMS as usize);
    let drops = Arc::new(AtomicUsize::new(0));
    let channel = heap_channel(&drops);
    let seen = consume_until_panic(|seen| {
        let mut consumer = channel.consumer().expect("take the consumer");
        consumer.consume_all_up_to(max, |item| {
            seen.push(*item.value);
            panic_at(*item.value);
        });
    });
    check_after_panic(&seen, &drops, || heap_drain(&channel));
    drop(channel);
    assert_eq!(drops.load(Ordering::Relaxed), ITEMS as usize);
}

#[test]
fn heap_consume_all_up_to_owned_partial_batch_panic_drops_once() {
    let max = (PANIC_AT + 1) as usize;
    let drops = Arc::new(AtomicUsize::new(0));
    let channel = heap_channel(&drops);
    let seen = consume_until_panic(|seen| {
        let mut consumer = channel.consumer().expect("take the consumer");
        consumer.consume_all_up_to_owned(max, |item| {
            seen.push(*item.value);
            panic_at(*item.value);
        });
    });
    check_after_panic(&seen, &drops, || heap_drain(&channel));
    drop(channel);
    assert_eq!(drops.load(Ordering::Relaxed), ITEMS as usize);
}

/// `T::drop` panics instead of the handler: in `consume_all` the loop drops
/// the item after the handler returns.
#[test]
fn heap_consume_all_drop_panic_drops_once() {
    let drops = Arc::new(AtomicUsize::new(0));
    let channel = heap_channel_with(&drops, false, 0, true);
    let seen = consume_until_panic(|seen| {
        let mut consumer = channel.consumer().expect("take the consumer");
        consumer.consume_all(|item| seen.push(*item.value));
    });
    check_after_panic(&seen, &drops, || heap_drain(&channel));
    drop(channel);
    assert_eq!(drops.load(Ordering::Relaxed), ITEMS as usize);
}

/// `T::drop` panics inside the handler, which owns the item and drops it.
#[test]
fn heap_consume_all_owned_drop_panic_drops_once() {
    let drops = Arc::new(AtomicUsize::new(0));
    let channel = heap_channel_with(&drops, false, 0, true);
    let seen = consume_until_panic(|seen| {
        let mut consumer = channel.consumer().expect("take the consumer");
        consumer.consume_all_owned(|item| seen.push(*item.value));
    });
    check_after_panic(&seen, &drops, || heap_drain(&channel));
    drop(channel);
    assert_eq!(drops.load(Ordering::Relaxed), ITEMS as usize);
}

/// The batch starts at slot 6 of 8, so the panic lands after the wrap.
#[test]
fn heap_wrapped_batch_panic_drops_once() {
    let drops = Arc::new(AtomicUsize::new(0));
    let channel = heap_channel_with(&drops, false, WRAP_SKIP, false);
    let seen = consume_until_panic(|seen| {
        let mut consumer = channel.consumer().expect("take the consumer");
        consumer.consume_all(|item| {
            seen.push(*item.value);
            panic_at(*item.value);
        });
    });
    check_after_panic(&seen, &drops, || heap_drain(&channel));
    drop(channel);
    assert_eq!(drops.load(Ordering::Relaxed), ITEMS as usize);
}

/// A panic in the first run of a wrapped batch: `head` stops at the end of the
/// buffer and the item in slot 0 is delivered by the next consume.
#[test]
fn heap_wrapped_batch_panic_before_wrap_drops_once() {
    let drops = Arc::new(AtomicUsize::new(0));
    let channel = heap_channel_with(&drops, false, WRAP_SKIP_PANIC_FIRST_RUN, false);
    let seen = consume_until_panic(|seen| {
        let mut consumer = channel.consumer().expect("take the consumer");
        consumer.consume_all_owned(|item| {
            seen.push(*item.value);
            panic_at(*item.value);
        });
    });
    check_after_panic(&seen, &drops, || heap_drain(&channel));
    drop(channel);
    assert_eq!(drops.load(Ordering::Relaxed), ITEMS as usize);
}

/// The receive metrics count the items moved out before the panic, so they
/// stay in step with `head`.
#[test]
fn heap_panic_keeps_metrics_in_step() {
    let drops = Arc::new(AtomicUsize::new(0));
    let channel = heap_channel_with(&drops, true, 0, false);
    let _ = consume_until_panic(|seen| {
        let mut consumer = channel.consumer().expect("take the consumer");
        consumer.consume_all(|item| {
            seen.push(*item.value);
            panic_at(*item.value);
        });
    });
    let m = channel.metrics();
    assert_eq!(m.messages_sent, ITEMS);
    assert_eq!(
        m.messages_received,
        PANIC_AT + 1,
        "items moved out before the panic"
    );
    assert_eq!(m.batches_received, 1);

    assert_eq!(heap_drain(&channel).len() as u64, ITEMS - PANIC_AT - 1);
    let m = channel.metrics();
    assert_eq!(m.messages_received, m.messages_sent);
    assert_eq!(m.batches_received, 2);
}

// ---------------------------------------------------------------------------
// `StackRing`, through `StackChannel` / `StackConsumer`
// ---------------------------------------------------------------------------

#[cfg(feature = "stack-ring")]
mod stack {
    use super::*;
    use ringmpsc_rs::StackChannel;

    type Stack = StackChannel<Item, 8, 1>;

    fn stack_channel(drops: &Arc<AtomicUsize>) -> Stack {
        stack_channel_with(drops, 0, false)
    }

    /// As [`super::heap_channel_with`], without metrics.
    fn stack_channel_with(drops: &Arc<AtomicUsize>, skip: u64, drop_panics: bool) -> Stack {
        let channel = Stack::new();
        {
            let producer = channel.register().expect("register a producer");
            let filler_drops = Arc::new(AtomicUsize::new(0));
            for v in 0..skip {
                assert!(producer.push(Item::new(v, &filler_drops)), "ring has room");
            }
            let mut consumer = channel.consumer().expect("take the consumer");
            assert_eq!(consumer.consume_all(|_| {}), skip as usize);
            drop(consumer);
            for v in 0..ITEMS {
                assert!(
                    producer.push(Item::test_item(v, drops, drop_panics)),
                    "ring has room"
                );
            }
        }
        channel
    }

    fn stack_drain(channel: &Stack) -> Vec<u64> {
        let mut consumer = channel.consumer().expect("take the consumer");
        let mut rest = Vec::new();
        consumer.consume_all(|item| rest.push(*item.value));
        rest
    }

    #[test]
    fn stack_consume_all_panic_drops_once() {
        let drops = Arc::new(AtomicUsize::new(0));
        let channel = stack_channel(&drops);
        let seen = consume_until_panic(|seen| {
            let mut consumer = channel.consumer().expect("take the consumer");
            consumer.consume_all(|item| {
                seen.push(*item.value);
                panic_at(*item.value);
            });
        });
        check_after_panic(&seen, &drops, || stack_drain(&channel));
        drop(channel);
        assert_eq!(drops.load(Ordering::Relaxed), ITEMS as usize);
    }

    #[test]
    fn stack_consume_all_owned_panic_drops_once() {
        let drops = Arc::new(AtomicUsize::new(0));
        let channel = stack_channel(&drops);
        let seen = consume_until_panic(|seen| {
            let mut consumer = channel.consumer().expect("take the consumer");
            consumer.consume_all_owned(|item| {
                seen.push(*item.value);
                panic_at(*item.value);
            });
        });
        check_after_panic(&seen, &drops, || stack_drain(&channel));
        drop(channel);
        assert_eq!(drops.load(Ordering::Relaxed), ITEMS as usize);
    }

    #[test]
    fn stack_consume_all_up_to_panic_drops_once() {
        let drops = Arc::new(AtomicUsize::new(0));
        let channel = stack_channel(&drops);
        let seen = consume_until_panic(|seen| {
            let mut consumer = channel.consumer().expect("take the consumer");
            consumer.consume_all_up_to(ITEMS as usize, |item| {
                seen.push(*item.value);
                panic_at(*item.value);
            });
        });
        check_after_panic(&seen, &drops, || stack_drain(&channel));
        drop(channel);
        assert_eq!(drops.load(Ordering::Relaxed), ITEMS as usize);
    }

    #[test]
    fn stack_panic_then_drop_channel_drops_each_item_once() {
        let drops = Arc::new(AtomicUsize::new(0));
        let channel = stack_channel(&drops);
        let _ = consume_until_panic(|seen| {
            let mut consumer = channel.consumer().expect("take the consumer");
            consumer.consume_all(|item| {
                seen.push(*item.value);
                panic_at(*item.value);
            });
        });
        drop(channel);
        assert_eq!(drops.load(Ordering::Relaxed), ITEMS as usize);
    }

    #[test]
    fn stack_consume_all_up_to_partial_batch_panic_drops_once() {
        let max = (PANIC_AT + 1) as usize;
        let drops = Arc::new(AtomicUsize::new(0));
        let channel = stack_channel(&drops);
        let seen = consume_until_panic(|seen| {
            let mut consumer = channel.consumer().expect("take the consumer");
            consumer.consume_all_up_to(max, |item| {
                seen.push(*item.value);
                panic_at(*item.value);
            });
        });
        check_after_panic(&seen, &drops, || stack_drain(&channel));
        drop(channel);
        assert_eq!(drops.load(Ordering::Relaxed), ITEMS as usize);
    }

    #[test]
    fn stack_consume_all_drop_panic_drops_once() {
        let drops = Arc::new(AtomicUsize::new(0));
        let channel = stack_channel_with(&drops, 0, true);
        let seen = consume_until_panic(|seen| {
            let mut consumer = channel.consumer().expect("take the consumer");
            consumer.consume_all(|item| seen.push(*item.value));
        });
        check_after_panic(&seen, &drops, || stack_drain(&channel));
        drop(channel);
        assert_eq!(drops.load(Ordering::Relaxed), ITEMS as usize);
    }

    #[test]
    fn stack_wrapped_batch_panic_drops_once() {
        let drops = Arc::new(AtomicUsize::new(0));
        let channel = stack_channel_with(&drops, WRAP_SKIP, false);
        let seen = consume_until_panic(|seen| {
            let mut consumer = channel.consumer().expect("take the consumer");
            consumer.consume_all(|item| {
                seen.push(*item.value);
                panic_at(*item.value);
            });
        });
        check_after_panic(&seen, &drops, || stack_drain(&channel));
        drop(channel);
        assert_eq!(drops.load(Ordering::Relaxed), ITEMS as usize);
    }

    /// As [`super::heap_wrapped_batch_panic_before_wrap_drops_once`].
    #[test]
    fn stack_wrapped_batch_panic_before_wrap_drops_once() {
        let drops = Arc::new(AtomicUsize::new(0));
        let channel = stack_channel_with(&drops, WRAP_SKIP_PANIC_FIRST_RUN, false);
        let seen = consume_until_panic(|seen| {
            let mut consumer = channel.consumer().expect("take the consumer");
            consumer.consume_all_owned(|item| {
                seen.push(*item.value);
                panic_at(*item.value);
            });
        });
        check_after_panic(&seen, &drops, || stack_drain(&channel));
        drop(channel);
        assert_eq!(drops.load(Ordering::Relaxed), ITEMS as usize);
    }
}
