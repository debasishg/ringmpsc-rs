//! Wake flag: let producers skip waking a consumer that is running
//! (INV-CH-06).
//!
//! A consumer that sleeps when its rings are empty needs a wake-up from the
//! producer whose commit ends that. Waking on every commit is correct but
//! expensive: a waker such as `tokio::sync::Notify` is one shared word, and
//! `notify_one()` does a compare-and-swap on it every time, so every producer
//! writes the same cache line, which undoes ring decomposition (#49).
//!
//! A `WakeFlag` is one word, on its own cache line, that only the consumer
//! writes: set (by [`consumer_will_park`](WakeFlag::consumer_will_park))
//! before it registers its waker and rechecks the rings for the last time,
//! cleared (by [`consumer_is_awake`](WakeFlag::consumer_is_awake)) when it
//! runs again. After each commit a producer calls
//! [`producer_should_wake`](WakeFlag::producer_should_wake) and wakes the
//! consumer only if it returns `true`. While the consumer is busy the line
//! stays shared in every producer's cache, so producers only read it.
//!
//! **Why no wake-up is lost.** It is the store-buffering pattern, closed with
//! two `SeqCst` fences:
//!
//! ```text
//! producer: commit (Release store of tail);  fence(SeqCst);  load flag
//! consumer: store flag = 1;                  fence(SeqCst);  recheck rings
//! ```
//!
//! The two fences fall in one total order. If the producer's comes first,
//! the consumer's recheck, after its own fence, sees the commit. If the
//! consumer's comes first, the producer's load, after its fence, sees the
//! flag set (or a later clear, which only happens once the consumer runs
//! again, and it sets the flag again before it next parks). Either the
//! recheck finds the item or the producer wakes the consumer. Without the
//! fences both sides can read the old value; `tests/loom_tests.rs` checks
//! both cases on this code.

use crate::invariants::debug_assert_wake_flag_bit;
use crate::registry::AtomicWord;
use crate::ring::CacheAligned;

/// The wake flag over any atomic word; [`WakeFlag`] is the std version.
/// Exported only for the loom tests, so they run this exact code.
pub struct WakeFlagImpl<W: AtomicWord> {
    word: CacheAligned<W>,
}

impl<W: AtomicWord> WakeFlagImpl<W> {
    /// A flag over `word`, which must start at 0 (consumer not parked).
    pub fn from_word(word: W) -> Self {
        Self {
            word: CacheAligned::new(word),
        }
    }

    /// Producer, after a commit: `true` if the consumer may be parked, so the
    /// producer must wake it.
    #[inline]
    pub fn producer_should_wake(&self) -> bool {
        // Pairs with the fence in `consumer_will_park` (module docs).
        W::fence_seqcst();
        let v = self.word.load_relaxed();
        debug_assert_wake_flag_bit!(v);
        v != 0
    }

    /// Consumer, before it registers its waker and rechecks the rings for
    /// the last time before parking. Never after the recheck: a commit that
    /// lands between the recheck and the flag would be missed.
    #[inline]
    pub fn consumer_will_park(&self) {
        // Write only on a change, so a consumer that parks and wakes often
        // doesn't invalidate the line in every producer's cache needlessly.
        // Relaxed: the fence below orders it.
        if self.word.load_relaxed() == 0 {
            self.word.store_relaxed(1);
        }
        W::fence_seqcst();
    }

    /// Consumer, once it runs again: producers may skip the wake-up. Safe
    /// because the consumer calls `consumer_will_park` again before it
    /// next parks.
    #[inline]
    pub fn consumer_is_awake(&self) {
        if self.word.load_relaxed() != 0 {
            self.word.store_relaxed(0);
        }
    }
}

/// Tells producers whether the consumer may be parked, so they wake it only
/// then (INV-CH-06). See the [module docs](self) for the protocol.
///
/// ```
/// use ringmpsc_rs::WakeFlag;
///
/// let flag = WakeFlag::new();
/// // Consumer running: a producer that just committed needn't wake it.
/// assert!(!flag.producer_should_wake());
/// // Consumer about to park: set the flag, then register and recheck.
/// flag.consumer_will_park();
/// assert!(flag.producer_should_wake());
/// // Consumer woken: running again.
/// flag.consumer_is_awake();
/// assert!(!flag.producer_should_wake());
/// ```
pub struct WakeFlag(WakeFlagImpl<std::sync::atomic::AtomicUsize>);

impl WakeFlag {
    /// A flag with the consumer not parked.
    #[must_use]
    pub fn new() -> Self {
        Self(WakeFlagImpl::from_word(std::sync::atomic::AtomicUsize::new(0)))
    }

    /// Producer, after each commit: `true` if it must wake the consumer.
    #[inline]
    #[must_use = "if this returns true, wake the consumer"]
    pub fn producer_should_wake(&self) -> bool {
        self.0.producer_should_wake()
    }

    /// Consumer, before it registers its waker and rechecks the rings for
    /// the last time before parking.
    #[inline]
    pub fn consumer_will_park(&self) {
        self.0.consumer_will_park();
    }

    /// Consumer, each time it starts running.
    #[inline]
    pub fn consumer_is_awake(&self) {
        self.0.consumer_is_awake();
    }
}

impl Default for WakeFlag {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for WakeFlag {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WakeFlag")
            .field("consumer_may_park", &(self.0.word.load_relaxed() != 0))
            .finish()
    }
}
