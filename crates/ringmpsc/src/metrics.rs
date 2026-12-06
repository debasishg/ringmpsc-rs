//! Per-ring counters, laid out so that counting costs the hot path as little
//! as possible (#60).
//!
//! Each counter has exactly one writer. The producer's counters are written
//! only by the ring's producer (INV-SW-01) and the consumer's only by its
//! consumer (INV-SW-02), so an add is a `Relaxed` load and a `Relaxed` store,
//! not an atomic read-modify-write (`ldadd` on aarch64, `lock xadd` on x86).
//! Any thread may read them for a [`MetricsSnapshot`].
//!
//! The producer's and the consumer's counters each sit on their own 128-byte
//! line (INV-MEM-01). Before #60 they shared a line with the ring's `config`
//! and buffer pointer, which both sides read on every operation, so every
//! count by one side evicted that line from the other side's cache.

use crate::ring::CacheAligned;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};

/// The atomic a [`CounterImpl`] is built on: `std`'s `AtomicU64`, or loom's
/// in the loom tests.
#[doc(hidden)]
pub trait CounterWord {
    /// A word holding zero.
    fn zero() -> Self;
    fn load_relaxed(&self) -> u64;
    fn store_relaxed(&self, v: u64);
}

macro_rules! impl_counter_word {
    ($t:ty) => {
        impl CounterWord for $t {
            #[inline]
            fn zero() -> Self {
                <$t>::new(0)
            }
            #[inline]
            fn load_relaxed(&self) -> u64 {
                self.load(Ordering::Relaxed)
            }
            #[inline]
            fn store_relaxed(&self, v: u64) {
                self.store(v, Ordering::Relaxed);
            }
        }
    };
}

impl_counter_word!(AtomicU64);
#[cfg(feature = "loom")]
impl_counter_word!(loom::sync::atomic::AtomicU64);

/// A counter with a single writer and any number of readers.
///
/// [`CounterImpl::add`] reads the counter and stores the sum, two plain
/// `Relaxed` accesses. That is only correct while one thread at a time
/// calls it: two concurrent adds could both read the same value, and one
/// of them would be lost. A lost count is wrong but not unsound, which is
/// why `add` is not `unsafe`. Readers see some value the writer stored,
/// never a torn one, and the counters order nothing else, so `Relaxed` is
/// enough on both sides.
#[doc(hidden)]
pub struct CounterImpl<W: CounterWord = AtomicU64>(W);

impl<W: CounterWord> CounterImpl<W> {
    #[must_use]
    pub fn new() -> Self {
        Self(W::zero())
    }

    /// Adds `n`. Only the counter's single writer may call this.
    #[inline]
    pub fn add(&self, n: u64) {
        self.0.store_relaxed(self.0.load_relaxed().wrapping_add(n));
    }

    /// The counter's current value, from any thread.
    #[inline]
    pub fn get(&self) -> u64 {
        self.0.load_relaxed()
    }
}

impl<W: CounterWord> Default for CounterImpl<W> {
    fn default() -> Self {
        Self::new()
    }
}

type Counter = CounterImpl<crate::sync::AtomicU64>;

/// Counters written by the producer only (INV-SW-01).
#[derive(Default)]
struct ProducerCounters {
    messages_sent: Counter,
    batches_sent: Counter,
}

/// Counters written by the consumer only (INV-SW-02).
#[derive(Default)]
struct ConsumerCounters {
    messages_received: Counter,
    batches_received: Counter,
}

/// A ring's message and batch counters.
///
/// Counting is enabled per ring with [`Config::enable_metrics`](crate::Config);
/// read the counters with [`Ring::metrics`](crate::Ring::metrics) or
/// [`Channel::metrics`](crate::Channel::metrics), which return a
/// [`MetricsSnapshot`]. Crate-private since #60: only the ring's own producer
/// and consumer may count (INV-SW-01, INV-SW-02).
pub(crate) struct Metrics {
    producer: CacheAligned<ProducerCounters>,
    consumer: CacheAligned<ConsumerCounters>,
}

impl Metrics {
    #[must_use]
    pub(crate) fn new() -> Self {
        Self {
            producer: CacheAligned::new(ProducerCounters::default()),
            consumer: CacheAligned::new(ConsumerCounters::default()),
        }
    }

    /// Counts `n` messages sent. Producer only (INV-SW-01).
    #[inline]
    pub(crate) fn add_messages_sent(&self, n: u64) {
        self.producer.messages_sent.add(n);
    }

    /// Counts `n` batches sent. Producer only (INV-SW-01).
    #[inline]
    pub(crate) fn add_batches_sent(&self, n: u64) {
        self.producer.batches_sent.add(n);
    }

    /// Counts `n` messages received. Consumer only (INV-SW-02).
    #[inline]
    pub(crate) fn add_messages_received(&self, n: u64) {
        self.consumer.messages_received.add(n);
    }

    /// Counts `n` batches received. Consumer only (INV-SW-02).
    #[inline]
    pub(crate) fn add_batches_received(&self, n: u64) {
        self.consumer.batches_received.add(n);
    }

    /// Take a snapshot of current metrics values.
    ///
    /// Returns a plain struct with `u64` values that can be copied and compared.
    /// Each value is read on its own, so while the ring is in use the four
    /// need not come from the same instant.
    pub(crate) fn snapshot(&self) -> MetricsSnapshot {
        MetricsSnapshot {
            messages_sent: self.producer.messages_sent.get(),
            messages_received: self.consumer.messages_received.get(),
            batches_sent: self.producer.batches_sent.get(),
            batches_received: self.consumer.batches_received.get(),
        }
    }
}

impl Default for Metrics {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for Metrics {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Metrics").field(&self.snapshot()).finish()
    }
}

/// A point-in-time snapshot of metrics values.
///
/// This is a plain data struct (Copy, Clone) for easy use in aggregation and display.
#[derive(Debug, Clone, Copy, Default)]
pub struct MetricsSnapshot {
    pub messages_sent: u64,
    pub messages_received: u64,
    pub batches_sent: u64,
    pub batches_received: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counters_add_and_snapshot() {
        let m = Metrics::new();
        m.add_messages_sent(5);
        m.add_messages_sent(3);
        m.add_batches_sent(2);
        m.add_messages_received(7);
        m.add_batches_received(1);
        let s = m.snapshot();
        assert_eq!(
            (s.messages_sent, s.batches_sent, s.messages_received, s.batches_received),
            (8, 2, 7, 1)
        );
    }

    /// The producer's and the consumer's counters are on lines of their own
    /// (INV-MEM-01).
    #[test]
    fn producer_and_consumer_counters_on_separate_lines() {
        let m = Metrics::new();
        let base = std::ptr::addr_of!(m) as usize;
        let producer = std::ptr::addr_of!(m.producer) as usize;
        let consumer = std::ptr::addr_of!(m.consumer) as usize;
        assert_eq!(std::mem::align_of::<Metrics>(), 128);
        assert_eq!(producer % 128, 0);
        assert_eq!(consumer % 128, 0);
        assert_ne!(producer, consumer);
        assert!(std::mem::size_of::<Metrics>() >= 256);
        assert!(producer >= base && consumer >= base);
    }
}
