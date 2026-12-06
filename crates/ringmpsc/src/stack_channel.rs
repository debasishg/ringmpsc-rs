//! Stack-allocated Multi-Producer Single-Consumer channel using ring decomposition.
//!
//! This module provides [`StackChannel<T, N, P>`], a fully stack-allocated MPSC channel
//! where each producer gets a dedicated [`StackRing`] to eliminate all producer-producer
//! contention.
//!
//! # Architecture
//!
//! ```text
//! ┌─────────────────────────────────────────────────────────────────────┐
//! │                     StackChannel<T, N, P>                           │
//! ├─────────────────────────────────────────────────────────────────────┤
//! │                                                                     │
//! │  Producer 0 ──► [StackRing 0] ──┐                                   │
//! │  Producer 1 ──► [StackRing 1] ──┼──► ONE Consumer (consume_all)     │
//! │  Producer 2 ──► [StackRing 2] ──┤    polls all rings in sequence    │
//! │      ...                        │                                   │
//! │  Producer P ──► [StackRing P] ──┘                                   │
//! │                                                                     │
//! └─────────────────────────────────────────────────────────────────────┘
//! ```
//!
//! **Key points:**
//! - Each producer has a **dedicated SPSC ring** — zero producer-producer contention
//! - **Single consumer** calls `consume_all()` which iterates through all active rings
//! - This is **MPSC = [SPSC] × P**, NOT P independent pairs
//!
//! # Usage
//!
//! ```
//! use ringmpsc_rs::StackChannel;
//! use std::thread;
//!
//! // 4K slots per ring, max 4 producers
//! let channel: StackChannel<u64, 4096, 4> = StackChannel::new();
//!
//! // Scoped threads borrow the channel, so it needs no 'static lifetime and
//! // is freed normally when it goes out of scope.
//! thread::scope(|s| {
//!     for i in 0..4 {
//!         let producer = channel.register().expect("at most 4 producers");
//!         s.spawn(move || {
//!             producer.push((i * 1000) as u64);
//!         });
//!     }
//! });
//!
//! // Consume on main thread
//! let total = channel
//!     .consumer()
//!     .expect("no other consumer exists")
//!     .consume_all(|v| println!("{}", v));
//! assert_eq!(total, 4);
//! ```
//!
//! # Size Constraints
//!
//! `StackChannel<T, 4096, 16>` with `T = u64` uses ~530KB. For larger configurations,
//! consider the heap-based [`Channel<T>`](crate::Channel) or `Box<StackChannel<T, N, P>>`.

use crate::stack_ring::StackRing;
#[cfg(debug_assertions)]
use crate::invariants::debug_assert_fifo_count;
use std::cell::Cell;
use std::marker::PhantomData;
use crate::registry::{ClaimError, Registry};
use crate::sync::{AtomicBool, AtomicUsize};
use std::sync::atomic::Ordering;
#[cfg(debug_assertions)]
use crate::sync::AtomicU64;
use thiserror::Error;

// =============================================================================
// ERROR TYPES
// =============================================================================

/// Error types for stack channel operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum StackChannelError {
    /// Too many producers registered (exceeds max P).
    #[error("too many producers registered (max: {max})")]
    TooManyProducers {
        /// The configured maximum number of producers.
        max: usize,
    },
    /// Channel is closed.
    #[error("channel is closed")]
    Closed,
    /// A [`StackConsumer`] for this channel already exists.
    #[error("channel already has a consumer")]
    ConsumerTaken,
}

// =============================================================================
// STACK CHANNEL
// =============================================================================

/// Stack-allocated Multi-Producer Single-Consumer channel.
///
/// Uses ring decomposition: each producer gets a dedicated [`StackRing`],
/// eliminating all producer-producer contention.
///
/// # Type Parameters
///
/// - `T`: Element type
/// - `N`: Ring capacity per producer (must be power of 2)
/// - `P`: Maximum number of producers
///
/// # Memory Layout
///
/// ```text
/// ┌────────────────────────────────────────────────────────┐
/// │ Atomic state                                           │
/// │   registry: Registry (count + closed bit)              │
/// │   closed: AtomicBool (set after rings close)           │
/// │   consumer_taken: AtomicBool                           │
/// │   next_start: AtomicUsize (consume_all_up_to rotation) │
/// ├────────────────────────────────────────────────────────┤
/// │ Ring array (inline, P × StackRing<T, N>)               │
/// │   rings[0]: StackRing<T, N>                            │
/// │   rings[1]: StackRing<T, N>                            │
/// │   ...                                                  │
/// │   rings[P-1]: StackRing<T, N>                          │
/// └────────────────────────────────────────────────────────┘
/// ```
#[repr(C)]
pub struct StackChannel<T, const N: usize, const P: usize> {
    /// Producer count and closed bit in one word (INV-CH-04). Its bit stops
    /// registrations; `closed` below is what `is_closed()` reports.
    registry: Registry<AtomicUsize>,
    /// Set by `close()` after every ring is closed (INV-CH-04).
    closed: AtomicBool,
    /// Set while a [`StackConsumer`] exists. At most one can, which is what
    /// makes the rings single-consumer.
    consumer_taken: AtomicBool,
    /// Ring that the next `consume_all_up_to` call drains first. Kept here,
    /// not in [`StackConsumer`], so the rotation carries over when a consumer
    /// is dropped and taken again; see the heap channel's field of the same
    /// name (#60).
    next_start: AtomicUsize,
    /// Array of SPSC rings, one per producer slot
    rings: [StackRing<T, N>; P],
    /// Per-producer consumption count for FIFO verification (debug only)
    #[cfg(debug_assertions)]
    consumed_counts: [AtomicU64; P],
}

// Safety: StackChannel is Send + Sync as long as T is Send.
// Each producer has exclusive access to its ring's producer API, and the
// one `StackConsumer` has exclusive access to every ring's consumer API.
unsafe impl<T: Send, const N: usize, const P: usize> Send for StackChannel<T, N, P> {}
unsafe impl<T: Send, const N: usize, const P: usize> Sync for StackChannel<T, N, P> {}

impl<T, const N: usize, const P: usize> StackChannel<T, N, P> {
    /// Compile-time assertion that `N` and `P` are usable.
    ///
    /// An associated const is evaluated when `StackChannel<T, N, P>` is
    /// monomorphized, so an invalid parameter fails the build at every call
    /// site - including `let channel = StackChannel::<_, 3, 4>::new()`, which a
    /// `const fn` assert would only catch at runtime.
    const ASSERT_PARAMS: () = {
        assert!(N > 0, "StackChannel ring capacity must be > 0");
        assert!(
            N.is_power_of_two(),
            "StackChannel ring capacity must be a power of 2"
        );
        assert!(P > 0, "StackChannel must allow at least 1 producer");
        assert!(P <= 128, "StackChannel max producers should not exceed 128");
    };

    /// Creates a new stack-allocated channel.
    ///
    /// # Compile-time requirements
    ///
    /// The build fails if:
    /// - `N` is 0 or not a power of 2
    /// - `P` is 0 or greater than 128
    ///
    /// # Example
    ///
    /// ```ignore
    /// use ringmpsc_rs::StackChannel;
    ///
    /// // 4K slots per ring, max 4 producers
    /// let channel: StackChannel<u64, 4096, 4> = StackChannel::new();
    /// ```
    #[cfg(not(feature = "loom"))]
    pub const fn new() -> Self {
        // Force evaluation of the compile-time parameter assertions.
        let () = Self::ASSERT_PARAMS;

        Self {
            registry: Registry::from_word(AtomicUsize::new(0)),
            closed: AtomicBool::new(false),
            consumer_taken: AtomicBool::new(false),
            next_start: AtomicUsize::new(0),
            // Initialize P rings using const evaluation
            rings: [const { StackRing::new() }; P],
            // Initialize P consumption counters (debug only)
            #[cfg(debug_assertions)]
            consumed_counts: [const { AtomicU64::new(0) }; P],
        }
    }

    /// Creates a new stack-allocated MPSC channel. Not `const` under the
    /// `loom` feature: loom's atomics have no `const` constructor.
    #[cfg(feature = "loom")]
    pub fn new() -> Self {
        let () = Self::ASSERT_PARAMS;

        Self {
            registry: Registry::from_word(AtomicUsize::new(0)),
            closed: AtomicBool::new(false),
            consumer_taken: AtomicBool::new(false),
            next_start: AtomicUsize::new(0),
            rings: std::array::from_fn(|_| StackRing::new()),
            #[cfg(debug_assertions)]
            consumed_counts: std::array::from_fn(|_| AtomicU64::new(0)),
        }
    }

    // =========================================================================
    // STATUS
    // =========================================================================

    /// Returns the ring capacity per producer.
    #[inline]
    pub const fn ring_capacity(&self) -> usize {
        N
    }

    /// Returns the maximum number of producers.
    #[inline]
    pub const fn max_producers(&self) -> usize {
        P
    }

    /// Returns the number of registered producers.
    ///
    /// Synchronizes with `register()`: a thread that sees `k` here also sees
    /// everything the first `k` registering threads did before registering.
    #[inline]
    pub fn producer_count(&self) -> usize {
        // Acquire: seeing `k` producers means seeing what each of them did
        // before `register()`.
        self.registry.count_acquire()
    }

    /// Returns true if the channel is closed.
    ///
    /// True only once `close()` has closed every ring, so it can lag a
    /// `register()` that already failed with `Closed` (INV-CH-04).
    #[inline]
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    // =========================================================================
    // PRODUCER REGISTRATION
    // =========================================================================

    /// Register a new producer.
    ///
    /// Returns a [`StackProducer`] handle that can write to a dedicated ring.
    /// Fails if too many producers are registered or the channel is closed.
    ///
    /// `close()` stops registrations first and sets the flag `is_closed()`
    /// reads last, after every ring is closed. So while a close is under way,
    /// `register()` can already fail with `Closed` although `is_closed()`
    /// still returns `false`: `Err(Closed)` does not imply `is_closed()`
    /// (INV-CH-04).
    ///
    /// # Errors
    ///
    /// - [`StackChannelError::TooManyProducers`] if `P` producers already registered
    /// - [`StackChannelError::Closed`] if the channel is closed
    ///
    /// # Example
    ///
    /// ```ignore
    /// let channel: StackChannel<u64, 4096, 4> = StackChannel::new();
    /// let producer = channel.register().expect("registration failed");
    /// producer.push(42);
    /// ```
    pub fn register(&self) -> Result<StackProducer<'_, T, N, P>, StackChannelError> {
        // Claim an id below P, or fail; the count never passes P (INV-CH-04).
        let id = self.registry.claim(P).map_err(|e| match e {
            ClaimError::Closed => StackChannelError::Closed,
            ClaimError::Full => StackChannelError::TooManyProducers { max: P },
        })?;

        Ok(StackProducer {
            channel: self,
            id,
            _not_sync: PhantomData,
        })
    }

    // =========================================================================
    // CONSUMER
    // =========================================================================

    /// Claim the channel's consumer handle.
    ///
    /// All consumption goes through the returned [`StackConsumer`]. Only one
    /// can exist at a time: while it is alive, further calls return
    /// [`StackChannelError::ConsumerTaken`]. Dropping it releases the claim.
    ///
    /// Draining after [`close`](Self::close) is allowed, so this does not fail
    /// on a closed channel.
    ///
    /// # Errors
    ///
    /// - [`StackChannelError::ConsumerTaken`] if a `StackConsumer` already exists
    pub fn consumer(&self) -> Result<StackConsumer<'_, T, N, P>, StackChannelError> {
        // Acquire pairs with the Release in `StackConsumer::drop`, so everything
        // the previous consumer did happens before this one starts.
        if self.consumer_taken.swap(true, Ordering::Acquire) {
            return Err(StackChannelError::ConsumerTaken);
        }
        Ok(StackConsumer { channel: self })
    }

    /// Get a reference to a specific producer's ring.
    ///
    /// The ring's consumer methods are `unsafe`; see the
    /// [consumer contract](StackRing#consumer-contract). Calling them while
    /// this channel's [`StackConsumer`] exists, or from two threads without a
    /// happens-before ordering between the calls, is undefined behavior.
    ///
    /// Its producer methods (`reserve`, `commit`) are `unsafe` too; see the
    /// [producer contract](StackRing#producer-contract) (INV-SW-01). Calling
    /// them while a [`StackProducer`] for `ring_id` exists, or from two
    /// threads without a happens-before ordering between the calls (including
    /// the last use of a dropped `StackProducer` for that ring), is undefined
    /// behavior: both writers would fill the same slots and store the same
    /// `tail`.
    ///
    /// Returns `None` if `ring_id >= P`.
    #[inline]
    pub fn get_ring(&self, ring_id: usize) -> Option<&StackRing<T, N>> {
        if ring_id < P {
            Some(&self.rings[ring_id])
        } else {
            None
        }
    }

    // =========================================================================
    // LIFECYCLE
    // =========================================================================

    /// Close the channel and all rings.
    ///
    /// After this returns:
    /// - `register()` returns `Err(Closed)`
    /// - an existing producer's `push()` / `send()` / `reserve()` that starts
    ///   now fails. One already in progress on another thread may still
    ///   commit, since `close()` doesn't wait for it, so drain for the last
    ///   time only after the producers are done
    /// - `is_closed()` is true, and only once every ring is closed (INV-CH-04)
    /// - consumers can still drain remaining items
    pub fn close(&self) {
        // Every producer that registered got an id below `count`, and every
        // later `register()` fails (INV-CH-04), so this closes all their rings.
        let count = self.registry.close();
        for ring in &self.rings[..count] {
            ring.close();
        }
        // Release: a thread that sees `is_closed()` also sees every ring
        // closed.
        self.closed.store(true, Ordering::Release);
    }
}

impl<T, const N: usize, const P: usize> Default for StackChannel<T, N, P> {
    fn default() -> Self {
        Self::new()
    }
}

// =============================================================================
// STACK CONSUMER
// =============================================================================

/// The consuming end of a [`StackChannel`].
///
/// Obtained from [`StackChannel::consumer`]. A channel has at most one
/// `StackConsumer` at a time, and every method takes `&mut self`, so exactly
/// one thread can drain the rings. A consume moves items out of the ring
/// before it publishes the new head, and two consumers running at once would
/// move out the same items.
///
/// `StackConsumer` is not `Clone`:
///
/// ```compile_fail,E0599
/// use ringmpsc_rs::StackChannel;
///
/// let channel: StackChannel<u64, 64, 2> = StackChannel::new();
/// let consumer = channel.consumer().unwrap();
/// let second = consumer.clone(); // ERROR: no method `clone`
/// ```
pub struct StackConsumer<'a, T, const N: usize, const P: usize> {
    channel: &'a StackChannel<T, N, P>,
}

impl<T, const N: usize, const P: usize> StackConsumer<'_, T, N, P> {
    /// Consume from all producers - THE FAST PATH.
    ///
    /// Iterates through all registered producers' rings and processes all
    /// available items. Each ring is batch-consumed with a single atomic
    /// head update.
    ///
    /// # Safety Note
    ///
    /// This method is safe because it wraps the unsafe ring operations
    /// internally. The SPSC invariant is maintained: only the registered
    /// producer writes to each ring, and only this `StackConsumer` reads,
    /// through `&mut self`.
    ///
    /// # Example
    ///
    /// ```ignore
    /// let mut sum = 0u64;
    /// let consumed = consumer.consume_all(|value| sum += value);
    /// println!("Consumed {} items, sum = {}", consumed, sum);
    /// ```
    pub fn consume_all<F>(&mut self, mut handler: F) -> usize
    where
        F: FnMut(&T),
    {
        let count = self.channel.registry.count();
        let mut total = 0;

        // The index feeds only the debug-build FIFO check (INV-CH-03).
        #[cfg_attr(not(debug_assertions), allow(clippy::unused_enumerate_index, unused_variables))]
        for (producer_id, ring) in self.channel.rings[..count].iter().enumerate() {
            // SAFETY: `&mut self` is exclusive and a channel has at most one
            // `StackConsumer`, so this is the ring's only consumer. Producer
            // writes are synchronized via Release on tail, Acquire on consume.
            let consumed = unsafe { ring.consume_batch(&mut handler) };

            // INV-CH-03: Verify per-producer FIFO by tracking cumulative count
            #[cfg(debug_assertions)]
            {
                let old_count = self.channel.consumed_counts[producer_id].load(Ordering::Relaxed);
                let new_count = old_count + consumed as u64;
                debug_assert_fifo_count!(producer_id, old_count, new_count);
                self.channel.consumed_counts[producer_id].store(new_count, Ordering::Relaxed);
            }

            total += consumed;
        }

        total
    }

    /// Consume from all producers, transferring ownership.
    ///
    /// Similar to [`consume_all`], but the handler receives ownership of each item.
    /// More efficient for types expensive to clone.
    ///
    /// # Example
    ///
    /// ```ignore
    /// let mut items = Vec::new();
    /// consumer.consume_all_owned(|item| items.push(item));
    /// ```
    pub fn consume_all_owned<F>(&mut self, mut handler: F) -> usize
    where
        F: FnMut(T),
    {
        let count = self.channel.registry.count();
        let mut total = 0;

        // The index feeds only the debug-build FIFO check (INV-CH-03).
        #[cfg_attr(not(debug_assertions), allow(clippy::unused_enumerate_index, unused_variables))]
        for (producer_id, ring) in self.channel.rings[..count].iter().enumerate() {
            // SAFETY: as in `consume_all`.
            let consumed = unsafe { ring.consume_batch_owned(&mut handler) };

            // INV-CH-03: Verify per-producer FIFO by tracking cumulative count
            #[cfg(debug_assertions)]
            {
                let old_count = self.channel.consumed_counts[producer_id].load(Ordering::Relaxed);
                let new_count = old_count + consumed as u64;
                debug_assert_fifo_count!(producer_id, old_count, new_count);
                self.channel.consumed_counts[producer_id].store(new_count, Ordering::Relaxed);
            }

            total += consumed;
        }

        total
    }

    /// Consume up to `max_total` items from all producers.
    ///
    /// Useful for real-world processing to limit batch size and avoid
    /// long pauses. Each call starts one ring later than the call before
    /// (ring 0, then 1, and so on, wrapping), so when `max_total` runs out
    /// before every ring is drained, no ring is always last. Items from one
    /// producer still arrive in order (INV-CH-03). The channel keeps the
    /// position, so it carries over when a `StackConsumer` is dropped and
    /// taken again. With two or more producers registered it moves on every
    /// call, including one that consumes nothing because `max_total` is 0 or
    /// every ring is empty.
    ///
    /// # Example
    ///
    /// ```ignore
    /// // Process at most 1000 items per iteration
    /// while !channel.is_closed() {
    ///     consumer.consume_all_up_to(1000, |item| process(item));
    ///     std::thread::yield_now();
    /// }
    /// ```
    pub fn consume_all_up_to<F>(&mut self, max_total: usize, mut handler: F) -> usize
    where
        F: FnMut(&T),
    {
        let count = self.channel.registry.count();
        let mut total = 0;

        let channel = self.channel;
        let rings = &channel.rings[..count];
        crate::channel::for_each_ring_rotating(rings, &channel.next_start, |_producer_id, ring| {
            if total >= max_total {
                return false;
            }
            let remaining = max_total - total;
            // SAFETY: as in `consume_all`.
            let consumed = unsafe { ring.consume_up_to(remaining, &mut handler) };

            // INV-CH-03: Verify per-producer FIFO by tracking cumulative count
            #[cfg(debug_assertions)]
            {
                let old_count = channel.consumed_counts[_producer_id].load(Ordering::Relaxed);
                let new_count = old_count + consumed as u64;
                debug_assert_fifo_count!(_producer_id, old_count, new_count);
                channel.consumed_counts[_producer_id].store(new_count, Ordering::Relaxed);
            }

            total += consumed;
            true
        });

        total
    }
}

impl<T, const N: usize, const P: usize> Drop for StackConsumer<'_, T, N, P> {
    fn drop(&mut self) {
        // Release pairs with the Acquire in `StackChannel::consumer`.
        self.channel.consumer_taken.store(false, Ordering::Release);
    }
}

// =============================================================================
// STACK PRODUCER
// =============================================================================

/// Producer handle for a [`StackChannel`].
///
/// Each producer has exclusive write access to its dedicated ring.
/// The lifetime parameter ties the producer to its channel.
///
/// # Note
///
/// `StackProducer` does NOT implement `Clone` or `Sync`. Either would let
/// two threads write to the same ring, breaking the SPSC invariant
/// (INV-SW-01): `push` and `send` take `&self`.
///
/// ```compile_fail,E0277
/// use ringmpsc_rs::StackChannel;
///
/// let channel: StackChannel<u64, 8, 1> = StackChannel::new();
/// let producer = channel.register().expect("one producer");
/// std::thread::scope(|s| {
///     s.spawn(|| producer.push(1)); // ERROR: `StackProducer` is not `Sync`
///     s.spawn(|| producer.push(2));
/// });
/// ```
///
/// Moving it to another thread is fine:
///
/// ```
/// use ringmpsc_rs::StackChannel;
///
/// let channel: StackChannel<u64, 8, 1> = StackChannel::new();
/// std::thread::scope(|s| {
///     let producer = channel.register().expect("one producer");
///     s.spawn(move || assert!(producer.push(1)));
/// });
/// ```
pub struct StackProducer<'a, T, const N: usize, const P: usize> {
    channel: &'a StackChannel<T, N, P>,
    id: usize,
    /// `Cell<()>` is `!Sync`, which makes `StackProducer` `!Sync` (INV-SW-01).
    _not_sync: PhantomData<Cell<()>>,
}

// Safety: moving a StackProducer to another thread moves its exclusive claim
// on its ring with it, so the ring still has one producer (INV-SW-01,
// INV-CH-01). Only this producer writes to its ring; the consumer reads.
// StackProducer is deliberately not Sync.
unsafe impl<T: Send, const N: usize, const P: usize> Send for StackProducer<'_, T, N, P> {}

impl<T, const N: usize, const P: usize> StackProducer<'_, T, N, P> {
    /// Returns this producer's ID (ring index).
    #[inline]
    pub fn id(&self) -> usize {
        self.id
    }

    /// Returns the ring capacity.
    #[inline]
    pub fn capacity(&self) -> usize {
        N
    }

    /// Reserve space for writing up to `n` elements.
    ///
    /// Returns `Some((ptr, len))` where `len` may be less than `n` due to
    /// wrap-around. Returns `None` if full or closed.
    ///
    /// # Safety
    ///
    /// The caller must follow `StackRing`'s [producer contract](StackRing#producer-contract), which
    /// applies to this producer's ring: a `Some` result opens a reservation
    /// (rule 2), and `ptr` may be used only while it is open (rule 4). A `push`
    /// that returns `true`, or a `send` that sends anything, closes it: after
    /// one, the pointer is dead and `commit` must not be called for it.
    ///
    /// # Example
    ///
    /// ```ignore
    /// unsafe {
    ///     if let Some((ptr, len)) = producer.reserve(10) {
    ///         for i in 0..len {
    ///             ptr.add(i).write(i as u64);
    ///         }
    ///         producer.commit(len);
    ///     }
    /// }
    /// ```
    #[inline]
    pub unsafe fn reserve(&self, n: usize) -> Option<(*mut T, usize)> {
        // SAFETY: rules 2-4 of the producer contract are forwarded to the
        // caller. Rule 1 holds because this `StackProducer` is the ring's only
        // producer (INV-SW-01, INV-CH-01): ids are unique per `register()`,
        // and it is neither `Clone` nor `Sync`.
        unsafe { self.channel.rings[self.id].reserve(n) }
    }

    /// Commit `n` elements that were written after `reserve()`.
    ///
    /// # Safety
    ///
    /// The caller must follow `StackRing`'s [producer contract](StackRing#producer-contract): a
    /// reservation from this producer's `reserve` must be open (no `commit`,
    /// and no successful `push` or `send`, since), `n` must be at most its
    /// length, and its first `n` slots must be written (rule 3).
    ///
    /// Without that, the consumer would read unwritten slots as `T`s (#15).
    /// Calling it without `unsafe` does not compile:
    ///
    /// ```compile_fail,E0133
    /// use ringmpsc_rs::StackChannel;
    ///
    /// let channel: StackChannel<u64, 4, 1> = StackChannel::new();
    /// let producer = channel.register().unwrap();
    /// producer.commit(1); // ERROR: call to unsafe function
    /// ```
    #[inline]
    pub unsafe fn commit(&self, n: usize) {
        // SAFETY: the written-slots requirement is forwarded from this
        // function's own contract (INV-INIT-01). A `StackProducer` is its
        // ring's only producer (INV-SW-01, INV-CH-01): ids are unique per
        // `register()`, `StackProducer` is not `Clone`, and it is not `Sync`,
        // so its `&self` methods never run on two threads at once.
        unsafe { self.channel.rings[self.id].commit(n) }
    }

    /// Push a single item. Returns `true` if successful.
    ///
    /// Returns `false` if the ring is full or closed.
    ///
    /// # Example
    ///
    /// ```ignore
    /// if !producer.push(42) {
    ///     // Handle backpressure
    /// }
    /// ```
    #[inline]
    pub fn push(&self, item: T) -> bool {
        // SAFETY: this `StackProducer` is the ring's only producer and is not
        // `Sync`, so no other thread reserves or commits on it (INV-SW-01,
        // INV-CH-01). `reserve(1)` returns at least the one slot asked for,
        // which is written before `commit(1)` publishes it (INV-INIT-01).
        unsafe {
            if let Some((ptr, len)) = self.reserve(1) {
                debug_assert!(len >= 1);
                ptr.write(item);
                self.commit(1);
                true
            } else {
                false
            }
        }
    }

    /// Batch send: copies `items` in order and returns how many it sent.
    ///
    /// It keeps reserving until the whole batch is sent or a reserve finds
    /// the ring full or closed, and never waits for space. So it may send
    /// fewer than `items.len()` (0 if the ring is full or closed): send the
    /// rest later. With a consumer draining at the same time, one call can
    /// send more than was free when it started, up to the whole batch, even
    /// a batch larger than the capacity.
    #[inline]
    pub fn send(&self, items: &[T]) -> usize
    where
        T: Copy,
    {
        let mut sent = 0;
        while sent < items.len() {
            // SAFETY: only producer, not `Sync` (INV-SW-01, INV-CH-01), as in
            // `push`. `to_copy <= len`, so the copy stays inside the reserved
            // window, and `sent + to_copy <= items.len()` keeps the source in
            // bounds. All `to_copy` slots are written before `commit(to_copy)`
            // publishes them (INV-INIT-01). `T: Copy`, so the copy can't
            // double-drop.
            //
            // `reserve_up_to`, not `reserve`: it takes what is free instead of
            // failing when the rest of the batch doesn't fit (#50). The next
            // pass picks up the slots after the end of the buffer.
            unsafe {
                if let Some((ptr, len)) = self.channel.rings[self.id].reserve_up_to(items.len() - sent) {
                    let to_copy = len.min(items.len() - sent);
                    // INV-RES-01: at least one slot reserved, items remain.
                    crate::invariants::debug_assert_reservation_progress!(to_copy);
                    std::ptr::copy_nonoverlapping(items.as_ptr().add(sent), ptr, to_copy);
                    self.commit(to_copy);
                    sent += to_copy;
                } else {
                    break; // full or closed
                }
            }
        }
        sent
    }

    /// Close this producer's ring.
    #[inline]
    pub fn close(&self) {
        self.channel.rings[self.id].close();
    }

    /// Returns true if this producer's ring is closed.
    #[inline]
    pub fn is_closed(&self) -> bool {
        self.channel.rings[self.id].is_closed()
    }

    /// Returns the number of items currently in this producer's ring.
    #[inline]
    pub fn len(&self) -> usize {
        self.channel.rings[self.id].len()
    }

    /// Returns true if this producer's ring is empty.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.channel.rings[self.id].is_empty()
    }
}

// =============================================================================
// TYPE ALIASES FOR COMMON CONFIGURATIONS
// =============================================================================

/// 4K slots per ring, 4 producers (~135KB total for u64)
pub type StackChannel4K4P<T> = StackChannel<T, 4096, 4>;

/// 4K slots per ring, 8 producers (~270KB total for u64)
pub type StackChannel4K8P<T> = StackChannel<T, 4096, 8>;

/// 4K slots per ring, 16 producers (~530KB total for u64)
pub type StackChannel4K16P<T> = StackChannel<T, 4096, 16>;

/// 8K slots per ring, 4 producers (~265KB total for u64)
pub type StackChannel8K4P<T> = StackChannel<T, 8192, 4>;

/// 16K slots per ring, 4 producers (~530KB total for u64)
pub type StackChannel16K4P<T> = StackChannel<T, 16384, 4>;

// =============================================================================
// TESTS
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    /// As the heap channel's test: successive `consume_all_up_to` calls start
    /// at successive rings, so producer 1 is served while producer 0 is
    /// still backed up (#60).
    #[test]
    fn consume_all_up_to_rotates_start_ring() {
        let channel = StackChannel::<u64, 16, 2>::new();
        let p0 = channel.register().expect("producer 0");
        let p1 = channel.register().expect("producer 1");
        for v in 0..8 {
            assert!(p0.push(v));
        }
        for v in 100..104 {
            assert!(p1.push(v));
        }

        let mut consumer = channel.consumer().expect("take the consumer");
        let mut seen = Vec::new();
        assert_eq!(consumer.consume_all_up_to(2, |v| seen.push(*v)), 2);
        assert_eq!(seen, vec![0, 1]);
        seen.clear();
        assert_eq!(consumer.consume_all_up_to(2, |v| seen.push(*v)), 2);
        assert_eq!(seen, vec![100, 101], "the second call starts at ring 1");
        seen.clear();
        assert_eq!(consumer.consume_all_up_to(100, |v| seen.push(*v)), 8);
        assert_eq!(seen, vec![2, 3, 4, 5, 6, 7, 102, 103]);
    }

    /// The rotation survives the consumer being dropped and taken again: it
    /// lives in the channel, not in the `StackConsumer` (#60).
    #[test]
    fn consume_all_up_to_rotation_survives_consumer_retake() {
        let channel = StackChannel::<u64, 16, 2>::new();
        let p0 = channel.register().expect("producer 0");
        let p1 = channel.register().expect("producer 1");
        for v in 0..4 {
            assert!(p0.push(v));
        }
        for v in 100..104 {
            assert!(p1.push(v));
        }

        let take_two = || {
            let mut seen = Vec::new();
            let mut consumer = channel.consumer().expect("take the consumer");
            assert_eq!(consumer.consume_all_up_to(2, |v| seen.push(*v)), 2);
            seen
        };
        assert_eq!(take_two(), vec![0, 1]);
        assert_eq!(take_two(), vec![100, 101], "a new consumer starts at ring 1");
        assert_eq!(take_two(), vec![2, 3]);
        assert_eq!(take_two(), vec![102, 103]);
    }

    #[test]
    fn test_basic_single_producer() {
        let channel: StackChannel<u64, 16, 4> = StackChannel::new();
        let producer = channel.register().unwrap();

        assert!(producer.push(10));
        assert!(producer.push(20));
        assert!(producer.push(30));

        let mut values = Vec::new();
        let consumed = channel.consumer().unwrap().consume_all(|v| values.push(*v));

        assert_eq!(consumed, 3);
        assert_eq!(values, vec![10, 20, 30]);
    }

    #[test]
    fn test_multi_producer() {
        let channel: StackChannel<u64, 16, 4> = StackChannel::new();

        let p1 = channel.register().unwrap();
        let p2 = channel.register().unwrap();
        let p3 = channel.register().unwrap();

        assert_eq!(p1.id(), 0);
        assert_eq!(p2.id(), 1);
        assert_eq!(p3.id(), 2);

        p1.push(100);
        p2.push(200);
        p3.push(300);

        let mut sum = 0u64;
        let consumed = channel.consumer().unwrap().consume_all(|v| sum += v);

        assert_eq!(consumed, 3);
        assert_eq!(sum, 600);
    }

    #[test]
    fn test_too_many_producers() {
        let channel: StackChannel<u64, 16, 2> = StackChannel::new();

        let _p1 = channel.register().unwrap();
        let _p2 = channel.register().unwrap();

        // Third should fail
        let result = channel.register();
        assert!(matches!(
            result,
            Err(StackChannelError::TooManyProducers { max: 2 })
        ));
    }

    #[test]
    fn test_closed_channel() {
        let channel: StackChannel<u64, 16, 4> = StackChannel::new();

        let producer = channel.register().unwrap();
        assert!(producer.push(42));

        channel.close();

        // New registration should fail
        assert!(matches!(
            channel.register(),
            Err(StackChannelError::Closed)
        ));

        // Existing producer can't push
        assert!(!producer.push(99));

        // But we can still consume existing items
        let mut values = Vec::new();
        channel.consumer().unwrap().consume_all(|v| values.push(*v));
        assert_eq!(values, vec![42]);
    }

    #[test]
    fn test_batch_send() {
        let channel: StackChannel<u64, 16, 4> = StackChannel::new();
        let producer = channel.register().unwrap();

        let items = [1, 2, 3, 4, 5];
        let sent = producer.send(&items);
        assert_eq!(sent, 5);

        let mut received = Vec::new();
        channel.consumer().unwrap().consume_all(|v| received.push(*v));
        assert_eq!(received, vec![1, 2, 3, 4, 5]);
    }

    #[test]
    fn test_consume_all_owned() {
        let channel: StackChannel<String, 16, 4> = StackChannel::new();
        let producer = channel.register().unwrap();

        producer.push("hello".to_string());
        producer.push("world".to_string());

        let mut owned: Vec<String> = Vec::new();
        channel.consumer().unwrap().consume_all_owned(|s| owned.push(s));

        assert_eq!(owned, vec!["hello".to_string(), "world".to_string()]);
    }

    #[test]
    fn test_consume_up_to() {
        let channel: StackChannel<u64, 16, 4> = StackChannel::new();

        let p1 = channel.register().unwrap();
        let p2 = channel.register().unwrap();

        // p1 sends 3, p2 sends 3
        p1.send(&[1, 2, 3]);
        p2.send(&[4, 5, 6]);

        // Consume at most 4
        let mut sum = 0u64;
        let consumed = channel.consumer().unwrap().consume_all_up_to(4, |v| sum += v);

        assert_eq!(consumed, 4);
        // Should get all 3 from p1 (1+2+3=6) + 1 from p2 (4) = 10
        assert_eq!(sum, 10);
    }

    #[test]
    fn test_producer_count() {
        let channel: StackChannel<u64, 16, 4> = StackChannel::new();

        assert_eq!(channel.producer_count(), 0);

        let _p1 = channel.register().unwrap();
        assert_eq!(channel.producer_count(), 1);

        let _p2 = channel.register().unwrap();
        assert_eq!(channel.producer_count(), 2);
    }

    #[test]
    fn test_get_ring() {
        let channel: StackChannel<u64, 16, 4> = StackChannel::new();

        // All rings accessible even before registration
        assert!(channel.get_ring(0).is_some());
        assert!(channel.get_ring(3).is_some());
        assert!(channel.get_ring(4).is_none()); // Out of bounds
    }

    // #50: a batch send sends what fits, not all-or-nothing. 16-slot rings.

    fn drain(ch: &StackChannel<u64, 16, 1>) -> Vec<u64> {
        let mut out = Vec::new();
        ch.consumer().expect("no other consumer exists").consume_all(|v| out.push(*v));
        out
    }

    #[test]
    fn send_larger_than_capacity_fills_the_ring() {
        let ch: StackChannel<u64, 16, 1> = StackChannel::new();
        let p = ch.register().expect("register producer");
        let items: Vec<u64> = (0..20).collect();
        assert_eq!(p.send(&items), 16, "sends up to the capacity");
        assert_eq!(drain(&ch), (0..16).collect::<Vec<u64>>());
        assert_eq!(p.send(&items[16..]), 4, "the rest goes on the next call");
        assert_eq!(drain(&ch), (16..20).collect::<Vec<u64>>());
    }

    #[test]
    fn send_into_partly_full_ring_sends_what_fits() {
        let ch: StackChannel<u64, 16, 1> = StackChannel::new();
        let p = ch.register().expect("register producer");
        assert_eq!(p.send(&(0..10).collect::<Vec<u64>>()), 10);
        assert_eq!(p.send(&(10..20).collect::<Vec<u64>>()), 6, "6 of 16 slots are free");
        assert_eq!(p.send(&[99]), 0, "a full ring sends nothing");
        assert_eq!(drain(&ch), (0..16).collect::<Vec<u64>>());
    }

    #[test]
    fn send_across_the_end_of_the_buffer_sends_the_whole_batch() {
        let ch: StackChannel<u64, 16, 1> = StackChannel::new();
        let p = ch.register().expect("register producer");
        assert_eq!(p.send(&[0; 12]), 12);
        assert_eq!(drain(&ch).len(), 12);
        let items: Vec<u64> = (100..110).collect();
        assert_eq!(p.send(&items), 10, "continues from the start of the buffer");
        assert_eq!(drain(&ch), items);
    }

    #[test]
    fn send_on_closed_ring_sends_nothing() {
        let ch: StackChannel<u64, 16, 1> = StackChannel::new();
        let p = ch.register().expect("register producer");
        p.close();
        assert_eq!(p.send(&[1, 2, 3]), 0);
    }

    #[test]
    fn reserve_is_still_all_or_nothing() {
        let ch: StackChannel<u64, 16, 1> = StackChannel::new();
        let p = ch.register().expect("register producer");
        assert_eq!(p.send(&[0; 10]), 10);
        // Safety: single thread, so `p` is the ring's only producer
        // (INV-CH-01); no slot is written or committed.
        unsafe {
            assert!(p.reserve(7).is_none(), "6 free: reserve(7) must not shrink to fit");
            assert!(p.reserve(17).is_none(), "more than the capacity");
            assert_eq!(p.reserve(6).expect("6 slots are free").1, 6);
        }
    }
}
