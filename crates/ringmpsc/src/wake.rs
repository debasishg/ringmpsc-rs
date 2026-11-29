//! Wake flag: let producers skip waking a consumer that is running
//! (INV-CH-06).
//!
//! A consumer that sleeps when its rings are empty needs a wake-up from the
//! producer whose commit ends that. Waking on every commit is correct but
//! expensive: a waker such as `tokio::sync::Notify` is one shared word, and
//! `notify_one()` does a compare-and-swap on it every time, so every producer
//! writes the same cache line, which undoes ring decomposition (#49).
//!
//! The flag is one word, on its own cache line, with one writer: the
//! [`WakeConsumer`]. It sets the flag
//! ([`consumer_will_park`](WakeConsumer::consumer_will_park)) before it
//! registers its waker and rechecks the rings for the last time, and clears
//! it ([`consumer_is_awake`](WakeConsumer::consumer_is_awake)) whenever it
//! runs. After each commit a producer calls
//! [`producer_should_wake`](WakeFlag::producer_should_wake) on the shared
//! [`WakeFlag`] and wakes the consumer only if it returns `true`. While the
//! consumer is busy the line stays shared in every producer's cache, so
//! producers only read it.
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
//!
//! **One writer, by type.** The argument needs every write to come from the
//! consumer. [`wake_flag`] returns one [`WakeConsumer`], which is not `Clone`
//! and whose methods take `&mut self`, so two threads can't write the flag.
//! Because it is the only writer, it remembers the value it last stored and
//! writes only on a change, with no load on the hot path; debug builds check
//! that the word still holds that value.

use crate::invariants::debug_assert_wake_flag_owned;
use crate::registry::AtomicWord;
use crate::ring::CacheAligned;
use std::sync::Arc;

/// The shared flag word over any atomic word; [`WakeFlag`] is the std
/// version. Exported only for the loom tests, so they run this exact code.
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
        self.word.load_relaxed() != 0
    }
}

/// The consumer's side of the flag: the value it last stored. Exported only
/// for the loom tests. Pass it the same flag on every call; only one may
/// exist per flag.
pub struct WakeConsumerImpl {
    parked: bool,
}

impl WakeConsumerImpl {
    /// The consumer's state for a new flag (0, not parked).
    #[must_use]
    pub fn new() -> Self {
        Self { parked: false }
    }

    /// Before the consumer registers its waker and rechecks the rings for
    /// the last time before parking. Never after the recheck: a commit that
    /// lands between the recheck and the flag would be missed.
    #[inline]
    pub fn consumer_will_park<W: AtomicWord>(&mut self, flag: &WakeFlagImpl<W>) {
        debug_assert_wake_flag_owned!(flag.word.load_relaxed(), usize::from(self.parked));
        // Write only on a change, so a consumer that parks and wakes often
        // doesn't invalidate the line in every producer's cache needlessly.
        // Relaxed: the fence below orders it.
        if !self.parked {
            flag.word.store_relaxed(1);
            self.parked = true;
        }
        W::fence_seqcst();
    }

    /// Whenever the consumer runs: producers may skip the wake-up. Safe
    /// because the consumer calls `consumer_will_park` again before it
    /// next parks.
    #[inline]
    pub fn consumer_is_awake<W: AtomicWord>(&mut self, flag: &WakeFlagImpl<W>) {
        debug_assert_wake_flag_owned!(flag.word.load_relaxed(), usize::from(self.parked));
        if self.parked {
            flag.word.store_relaxed(0);
            self.parked = false;
        }
    }
}

impl Default for WakeConsumerImpl {
    fn default() -> Self {
        Self::new()
    }
}

/// The producers' side of the wake flag: tells them whether the consumer may
/// be parked, so they wake it only then (INV-CH-06). Shared by all
/// producers; only [`WakeConsumer`] writes it. See the [module docs](self).
pub struct WakeFlag(WakeFlagImpl<std::sync::atomic::AtomicUsize>);

impl WakeFlag {
    /// Producer, after each commit: `true` if it must wake the consumer.
    #[inline]
    #[must_use = "if this returns true, wake the consumer"]
    pub fn producer_should_wake(&self) -> bool {
        self.0.producer_should_wake()
    }
}

impl std::fmt::Debug for WakeFlag {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WakeFlag")
            .field("consumer_may_park", &(self.0.word.load_relaxed() != 0))
            .finish()
    }
}

/// The consumer's side of the wake flag: the only writer (INV-CH-06). Not
/// `Clone`, and its methods take `&mut self`, so the flag has one writer.
pub struct WakeConsumer {
    flag: Arc<WakeFlag>,
    state: WakeConsumerImpl,
}

impl WakeConsumer {
    /// Before registering the waker and rechecking the rings for the last
    /// time before parking. Never after the recheck.
    #[inline]
    pub fn consumer_will_park(&mut self) {
        self.state.consumer_will_park(&self.flag.0);
    }

    /// Whenever the consumer runs, including before it returns items it
    /// found on that last recheck.
    #[inline]
    pub fn consumer_is_awake(&mut self) {
        self.state.consumer_is_awake(&self.flag.0);
    }
}

impl std::fmt::Debug for WakeConsumer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WakeConsumer")
            .field("flag", &self.flag)
            .field("parked", &self.state.parked)
            .finish()
    }
}

/// A new wake flag, consumer not parked: the shared side for producers and
/// the consumer's handle, the only writer (INV-CH-06).
///
/// ```
/// let (flag, mut consumer) = ringmpsc_rs::wake_flag();
/// // Consumer running: a producer that just committed needn't wake it.
/// assert!(!flag.producer_should_wake());
/// // Consumer about to park: set the flag, then register and recheck.
/// consumer.consumer_will_park();
/// assert!(flag.producer_should_wake());
/// // Consumer woken: running again.
/// consumer.consumer_is_awake();
/// assert!(!flag.producer_should_wake());
/// ```
#[must_use]
pub fn wake_flag() -> (Arc<WakeFlag>, WakeConsumer) {
    let flag = Arc::new(WakeFlag(WakeFlagImpl::from_word(
        std::sync::atomic::AtomicUsize::new(0),
    )));
    let consumer = WakeConsumer {
        flag: Arc::clone(&flag),
        state: WakeConsumerImpl::new(),
    };
    (flag, consumer)
}

#[cfg(test)]
mod tests {
    use super::wake_flag;

    #[test]
    fn producers_see_the_consumer_park_and_wake() {
        let (flag, mut consumer) = wake_flag();
        assert!(!flag.producer_should_wake());
        consumer.consumer_will_park();
        consumer.consumer_will_park(); // already set: no second store
        assert!(flag.producer_should_wake());
        consumer.consumer_is_awake();
        assert!(!flag.producer_should_wake());
    }

    /// INV-CH-06's debug check fires when something other than the consumer
    /// writes the flag, so it is a real check, not a marker.
    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "INV-CH-06 violated")]
    fn a_second_writer_trips_the_check() {
        // Imported here: the test is debug-only, so module-level imports
        // would be unused in release builds.
        use super::{WakeConsumerImpl, WakeFlagImpl};
        use crate::registry::AtomicWord;
        use std::sync::atomic::AtomicUsize;

        let flag = WakeFlagImpl::from_word(AtomicUsize::new(0));
        let mut consumer = WakeConsumerImpl::new();
        flag.word.store_relaxed(1); // not the consumer
        consumer.consumer_is_awake(&flag);
    }
}
