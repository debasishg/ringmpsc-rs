//! A consume handler that panics must not cause a double drop (INV-DROP-03, #58).
//!
//! Every consume loop moves an item out of its slot before it calls the
//! handler. These tests panic in the handler partway through a batch, catch
//! the unwind, and check that each item is dropped exactly once and that the
//! items not yet handed out are still delivered, once, in order.
//!
//! They cover every consume loop: the four on `Ring` (through `Consumer`)
//! and the three on `StackRing` (through `StackConsumer`). Items own a `Box`,
//! so under Miri a double drop is also reported as a double free:
//!
//! ```text
//! cargo test -p ringmpsc-rs --features stack-ring --release --test consume_panic_tests
//! cargo +nightly miri test -p ringmpsc-rs --features stack-ring --test consume_panic_tests
//! ```

use ringmpsc_rs::{Channel, Config};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

/// Items pushed per test; the handler panics on the item at `PANIC_AT`.
const ITEMS: u64 = 4;
const PANIC_AT: u64 = 2;

/// An item that owns heap memory and counts its drops.
struct Item {
    value: Box<u64>,
    drops: Arc<AtomicUsize>,
}

impl Item {
    fn new(value: u64, drops: &Arc<AtomicUsize>) -> Self {
        Self {
            value: Box::new(value),
            drops: Arc::clone(drops),
        }
    }
}

impl Drop for Item {
    fn drop(&mut self) {
        self.drops.fetch_add(1, Ordering::Relaxed);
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
    assert_eq!(drain(), rest, "items after the panic are delivered once, in order");
    assert_eq!(drops.load(Ordering::Relaxed), ITEMS as usize);
}

// ---------------------------------------------------------------------------
// Heap `Ring`, through `Channel` / `Consumer`
// ---------------------------------------------------------------------------

fn heap_channel(drops: &Arc<AtomicUsize>) -> Channel<Item> {
    let channel = Channel::new(Config::new(3, 1, false));
    let producer = channel.register().expect("register a producer");
    for v in 0..ITEMS {
        assert!(producer.push(Item::new(v, drops)), "ring has room");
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

// ---------------------------------------------------------------------------
// `StackRing`, through `StackChannel` / `StackConsumer`
// ---------------------------------------------------------------------------

#[cfg(feature = "stack-ring")]
mod stack {
    use super::*;
    use ringmpsc_rs::StackChannel;

    type Stack = StackChannel<Item, 8, 1>;

    fn stack_channel(drops: &Arc<AtomicUsize>) -> Stack {
        let channel = Stack::new();
        {
            let producer = channel.register().expect("register a producer");
            for v in 0..ITEMS {
                assert!(producer.push(Item::new(v, drops)), "ring has room");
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
}
