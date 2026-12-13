use crate::allocator::{BufferAllocator, HeapAllocator};
use crate::invariants::{
    assert_head_not_past_tail, debug_assert_bounded_count, debug_assert_drained,
    debug_assert_initialized_read, debug_assert_monotonic, debug_assert_no_wrap,
    debug_assert_shadow_matches, debug_assert_slot_in_bounds,
};
use crate::sync::{AtomicBool, AtomicU64, SlotTracker, UnsafeCell};
use crate::{Backoff, Config, Metrics, Reservation};
use std::mem::MaybeUninit;
use std::ptr::{self, NonNull};
use std::sync::atomic::Ordering;

/// Publishes the consumer's `head` when a consume loop ends, normally or by
/// unwinding (INV-DROP-03).
///
/// A consume loop moves each item out of its slot before it hands the item
/// to the user's handler. If the handler, or `T::drop`, panics, the items
/// already moved out no longer live in the ring. Were `head` still to point
/// before them, `Ring::drop` (or the next consume) would treat them as live
/// and drop or deliver them a second time.
///
/// The loop calls [`ConsumedHead::advance`] after it moves an item out and
/// before it runs any user code, so `pos` is always one past the last slot
/// whose item has left the ring. Dropping the guard stores `pos` with
/// `Release`, the same store a loop that finishes would make, so the
/// producer may reuse exactly the slots the consumer is done with.
///
/// With `metrics` set, the same drop also counts the items moved out as
/// received (one batch if any moved), so the counters match `head` on
/// unwind too.
///
/// The drop writes the consumer's private copy of `head` first, then the
/// atomic, so the two agree again once it returns (INV-SEQ-05).
pub(crate) struct ConsumedHead<'a> {
    head: &'a AtomicU64,
    shadow: &'a UnsafeCell<u64>,
    start: u64,
    pos: u64,
    metrics: Option<&'a Metrics>,
}

impl<'a> ConsumedHead<'a> {
    /// Starts at `pos`, the `head` this consume read. `shadow` is the
    /// consumer's private copy of `head` (INV-SEQ-05).
    ///
    /// # Safety
    ///
    /// Only the ring's consumer may create one, and no other consumer call
    /// on the ring may run until it is dropped (INV-SW-02): its drop writes
    /// `shadow` without synchronization.
    #[inline]
    pub(crate) unsafe fn new(
        head: &'a AtomicU64,
        shadow: &'a UnsafeCell<u64>,
        pos: u64,
        metrics: Option<&'a Metrics>,
    ) -> Self {
        Self {
            head,
            shadow,
            start: pos,
            pos,
            metrics,
        }
    }

    /// Records that the item at the current position has left the ring.
    #[inline]
    pub(crate) fn advance(&mut self) {
        self.pos = crate::window::advance_seq(self.pos, 1);
    }

    /// One past the last slot whose item has left the ring.
    #[inline]
    pub(crate) fn pos(&self) -> u64 {
        self.pos
    }
}

impl Drop for ConsumedHead<'_> {
    #[inline]
    fn drop(&mut self) {
        let pos = self.pos;
        // Safety: only the consumer writes the shadow head, and `new`'s
        // contract keeps every other consumer call out until this drop
        // (INV-SW-02, INV-SEQ-05).
        self.shadow.with_mut(|p| unsafe { *p = pos });
        self.head.store(pos, Ordering::Release);
        if let Some(metrics) = self.metrics {
            let moved = crate::window::occupancy(self.pos, self.start) as u64;
            if moved > 0 {
                metrics.add_messages_received(moved);
                metrics.add_batches_received(1);
            }
        }
    }
}

/// `tail - head`, read from any thread as one consistent snapshot.
///
/// `head` and `tail` are separate atomics, and both can move between the
/// two loads. A thread that is neither the producer nor the consumer could
/// otherwise pair an old `tail` with a newer `head` (the difference wraps to
/// about 2^64), or a new `tail` with an old `head` (more than the capacity).
///
/// This loads `head`, then `tail`, then `head` again, and retries until the
/// two `head` loads agree. Such a pair is consistent:
///
/// - **`head <= tail`.** The consumer stores `head = h` (Release) only after
///   reading some `tail >= h`. The first, Acquire, load of `head` synchronizes
///   with that store, so the consumer's `tail` read happens-before the `tail`
///   load here, which by read-read coherence returns at least that value.
/// - **`tail <= head + capacity`.** The producer stores `tail = t` (Release)
///   only after reading some `head = h'` with `t <= h' + capacity`. The
///   Acquire load of `tail` synchronizes with that store, so the producer's
///   `head` read happens-before the second `head` load, which therefore
///   returns at least `h'`. If both `head` loads return `h`, then `h' <= h`.
///
/// So the result is exact, with no clamp: while INV-SEQ-01 holds it is in
/// `0..=capacity`, and a violation still shows up as a larger value.
///
/// Lock-free, not wait-free: a retry means the consumer advanced between
/// the loads, so it only repeats while the consumer makes progress. There is
/// deliberately no retry cap: a fallback value would be approximate again.
#[inline]
pub(crate) fn occupancy_snapshot(head: &AtomicU64, tail: &AtomicU64) -> usize {
    loop {
        let h1 = head.load(Ordering::Acquire);
        let t = tail.load(Ordering::Acquire);
        // Relaxed is enough: the upper bound comes from the Acquire on `tail`.
        let h2 = head.load(Ordering::Relaxed);
        if h1 == h2 {
            // The pair is consistent (above), so `t - h1 <= capacity` while
            // INV-SEQ-01 holds: `occupancy`'s precondition, so the result is
            // exact [lean: occupancy_spec].
            return crate::window::occupancy(t, h1);
        }
        // The consumer advanced between the loads. Not backpressure: the
        // retry just re-reads, and each one means the consumer made progress.
        crate::sync::spin_loop();
    }
}

// =============================================================================
// MEMORY ORDERING & SYNCHRONIZATION STRATEGY
// =============================================================================
//
// This SPSC ring buffer uses a classic producer-consumer protocol with the
// following synchronization guarantees:
//
// ## Sequence Numbers (ABA Prevention)
//
// We use unbounded u64 sequence numbers for `head` and `tail` instead of
// wrapped indices. This prevents the ABA problem entirely:
// - With 2^64 possible values, wrap-around is practically impossible
// - At 10 billion messages/second, wrap takes ~58 years
// - Buffer index is computed as `sequence & mask` only when accessing slots
//
// ## Memory Ordering Protocol
//
// **Producer (write path):**
// 1. Read its own copy of `tail` (UnsafeCell, single-writer; INV-SEQ-05).
//    The producer never loads the atomic `tail`, which it alone stores.
// 2. Load `cached_head` with no ordering (UnsafeCell, single-writer)
// 3. If cache insufficient: Load `head` with Acquire (synchronizes with consumer)
// 4. Write data to buffer slots (no ordering needed - protected by protocol)
// 5. Write the copy of `tail`, then store `tail` with Release (publishes
//    writes to consumer)
//
// **Consumer (read path):**
// 1. Read its own copy of `head` (UnsafeCell, single-writer; INV-SEQ-05)
// 2. Load `cached_tail` with no ordering (UnsafeCell, single-writer)
// 3. If cache insufficient: Load `tail` with Acquire (synchronizes with producer)
// 4. Read data from buffer slots (no ordering needed - protected by protocol)
// 5. Write the copy of `head`, then store `head` with Release (publishes
//    consumption to producer)
//
// ## Single-Writer Invariants
//
// The following fields are accessed via UnsafeCell without atomics because
// they have exactly one writer:
// - `cached_head` and the copy of `tail` (`ProducerLocal`): only the
//   producer reads or writes them
// - `cached_tail` and the copy of `head` (`ConsumerLocal`): only the
//   consumer reads or writes them
// - `buffer[idx]`: Written by producer (between tail reservation and commit),
//                  read by consumer (between head load and advance)
//
// These invariants are enforced by the type system. Producer methods need
// `&mut Ring` or a `Producer`: `Producer::reserve` takes `&mut self`, and
// `Producer::push` / `send` take `&self` but `Producer` is neither `Clone`
// nor `Sync`, so they stay on the one thread that owns it. Consumer methods
// need `&mut Ring` or `&mut Consumer`, and a channel hands out at most one
// `Consumer` at a time.
//
// =============================================================================

/// What only the producer reads or writes, on one line (INV-SW-01).
pub(crate) struct ProducerLocal {
    /// The producer's view of `head`; lags it (INV-SEQ-04).
    pub(crate) cached_head: UnsafeCell<u64>,
    /// The producer's copy of `tail`, which it reads instead of the atomic
    /// (INV-SEQ-05).
    pub(crate) tail: UnsafeCell<u64>,
}

impl ProducerLocal {
    pub(crate) fn new() -> Self {
        Self {
            cached_head: UnsafeCell::new(0),
            tail: UnsafeCell::new(0),
        }
    }
}

/// What only the consumer reads or writes, on one line (INV-SW-02).
pub(crate) struct ConsumerLocal {
    /// The consumer's view of `tail`; may trail `head` (see `readable`).
    pub(crate) cached_tail: UnsafeCell<u64>,
    /// The consumer's copy of `head`, which it reads instead of the atomic
    /// (INV-SEQ-05).
    pub(crate) head: UnsafeCell<u64>,
}

impl ConsumerLocal {
    pub(crate) fn new() -> Self {
        Self {
            cached_tail: UnsafeCell::new(0),
            head: UnsafeCell::new(0),
        }
    }
}

/// What [`Ring::mbt_state`] reads. Not part of the public API.
#[cfg(feature = "quint-mbt")]
#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RingMbtState {
    /// The `head` atomic.
    pub head: u64,
    /// The `tail` atomic.
    pub tail: u64,
    /// The producer's cache of `head` (INV-SEQ-04).
    pub cached_head: u64,
    /// The consumer's cache of `tail` (INV-SEQ-04).
    pub cached_tail: u64,
    /// The producer's copy of `tail` (INV-SEQ-05).
    pub producer_tail: u64,
    /// The consumer's copy of `head` (INV-SEQ-05).
    pub consumer_head: u64,
}

/// SPSC ring buffer - the core building block.
///
/// A single-producer single-consumer ring buffer with lock-free operations.
/// Optimized with:
/// - 128-byte alignment to prevent false sharing
/// - Cached sequence numbers to minimize cross-core traffic
/// - Batch operations to amortize atomic overhead
///
/// The allocator parameter `A` controls how the backing buffer is allocated.
/// The default [`HeapAllocator`] is a zero-sized type that produces identical
/// code to the non-generic version.
#[repr(C)]
pub struct Ring<T, A: BufferAllocator = HeapAllocator> {
    // === PRODUCER HOT === (128-byte aligned)
    /// Tail index (written by producer, read by consumer)
    tail: CacheAligned<AtomicU64>,
    /// The producer's own line: its cached view of head and its copy of
    /// tail (INV-SEQ-05)
    producer_local: CacheAligned<ProducerLocal>,

    // === CONSUMER HOT === (128-byte aligned)
    /// Head index (written by consumer, read by producer)
    head: CacheAligned<AtomicU64>,
    /// The consumer's own line: its cached view of tail and its copy of
    /// head (INV-SEQ-05)
    consumer_local: CacheAligned<ConsumerLocal>,

    // === COLD STATE === (rarely accessed)
    /// Whether this ring is active
    active: CacheAligned<AtomicBool>,
    /// Whether this ring is closed. Read by the producer on every `reserve`,
    /// so it gets its own cache line, apart from the metrics lines that
    /// follow it: the producer's counters, then the consumer's (INV-MEM-01).
    closed: CacheAligned<AtomicBool>,
    /// Message and batch counters, counted when `config.enable_metrics` is
    /// set. The producer's and the consumer's counters each have a line of
    /// their own, so counting dirties neither the other side's line nor the
    /// one holding `config` and `base`, which both sides read on every
    /// operation (INV-MEM-01).
    metrics: Metrics,

    // === CONFIG ===
    config: Config,

    // === DATA BUFFER === (64-byte aligned)
    /// Raw pointer to slot 0 of the backing buffer.
    ///
    /// Derived exactly once in [`Ring::new_in`], before the ring is shared with
    /// any other thread, and never re-derived afterwards. Every concurrent
    /// access goes through this pointer instead of through `buffer`'s
    /// `Deref`/`DerefMut`.
    ///
    /// This matters for soundness, not just speed. `A::Buffer<T>` derefs to
    /// `[MaybeUninit<T>]` spanning the *whole* allocation, so `&*self.buffer.get()`
    /// retags every slot in the ring - including the slots the other side of the
    /// SPSC protocol is concurrently writing. A retag counts as an access for the
    /// purposes of the aliasing model, so that races with the producer's write
    /// even though the slots each side actually touches are disjoint. Miri
    /// reports it as a data race under both Stacked and Tree Borrows.
    base: *mut MaybeUninit<T>,

    /// The actual ring buffer storage, allocated via [`BufferAllocator`].
    ///
    /// For the default `HeapAllocator`, this is `Box<[MaybeUninit<T>]>` —
    /// identical layout and behavior to the pre-allocator version.
    ///
    /// Owns the allocation and frees it on drop. Not read on any concurrent
    /// path - use [`Ring::slot`] instead.
    ///
    /// The extra `Box` is load-bearing. Retagging a `Box` asserts uniqueness
    /// over its pointee, so every move of the `Ring` - returning it from
    /// `new_in`, pushing it into `ChannelInner::rings` - would retag a bare
    /// `A::Buffer<T>` held inline and invalidate `base`. Behind this `Box` the
    /// buffer handle has a fixed address and is never moved again, so `base`
    /// stays valid for the ring's whole life. Costs one allocation at
    /// construction and is never touched on a hot path.
    buffer: Box<std::cell::UnsafeCell<A::Buffer<T>>>,

    /// Lets loom see the buffer accesses; zero-sized without the `loom`
    /// feature (`sync.rs`).
    slots: SlotTracker,
}

// Safety: Ring is Send + Sync as long as T is Send.
// The atomic operations ensure proper synchronization.
// BufferAllocator requires Send + Sync, and Buffer<T> requires Send.
unsafe impl<T: Send, A: BufferAllocator> Send for Ring<T, A> {}
unsafe impl<T: Send, A: BufferAllocator> Sync for Ring<T, A> {}

impl<T> Ring<T, HeapAllocator> {
    /// Creates a new ring buffer with the given configuration.
    ///
    /// Uses the default heap allocator (`Box<[MaybeUninit<T>]>`).
    /// This is API-compatible with the pre-allocator version.
    #[must_use] 
    pub fn new(config: Config) -> Self {
        Self::new_in(config, HeapAllocator)
    }
}

impl<T, A: BufferAllocator> Ring<T, A> {
    /// Creates a new ring buffer with the given configuration and allocator.
    ///
    /// The allocator is used to allocate the backing buffer at construction
    /// time. It is not stored in the ring — the buffer type handles its own
    /// deallocation on drop.
    pub fn new_in(config: Config, alloc: A) -> Self {
        let capacity = config.capacity();
        let buffer = Box::new(std::cell::UnsafeCell::new(alloc.allocate::<T>(capacity)));

        // The one and only wide `&mut` over the buffer, taken while the ring is
        // still exclusively ours, so it races with nothing. `buffer` is already
        // in its final heap home, and the outer `Box` keeps it there, so this
        // pointer survives every later move of the `Ring`. See the field docs.
        let base = unsafe { (*buffer.get()).as_mut_ptr() };

        Self {
            base,
            tail: CacheAligned::new(AtomicU64::new(0)),
            producer_local: CacheAligned::new(ProducerLocal::new()),
            head: CacheAligned::new(AtomicU64::new(0)),
            consumer_local: CacheAligned::new(ConsumerLocal::new()),
            active: CacheAligned::new(AtomicBool::new(false)),
            closed: CacheAligned::new(AtomicBool::new(false)),
            metrics: Metrics::new(),
            config,
            buffer,
            slots: SlotTracker::new(capacity),
        }
    }

    // ---------------------------------------------------------------------
    // CONSTANTS & STATUS
    // ---------------------------------------------------------------------

    /// Returns the ring buffer capacity.
    #[inline]
    pub fn capacity(&self) -> usize {
        self.config.capacity()
    }

    /// Raw pointer to slot `idx`.
    ///
    /// Forms no reference, so nothing is retagged beyond the single slot the
    /// caller goes on to touch. This is what keeps producer and consumer from
    /// racing on the buffer as a whole - see the docs on [`Ring::base`].
    ///
    /// # Safety
    ///
    /// `idx` must be less than `capacity()`. The caller must additionally hold
    /// the SPSC protocol's claim to slot `idx` (producer: `[tail, head+capacity)`,
    /// consumer: `[head, tail)`) before reading or writing through the result.
    #[inline]
    unsafe fn slot(&self, idx: usize) -> *mut MaybeUninit<T> {
        debug_assert_slot_in_bounds!(idx, self.capacity());
        // SAFETY: `base` points at `capacity()` contiguous slots and `idx` is
        // in bounds per the precondition.
        unsafe { self.base.add(idx) }
    }

    /// Returns the index mask for wrapping.
    #[inline]
    fn mask(&self) -> usize {
        self.config.mask()
    }

    /// The producer's copy of `tail` (INV-SEQ-05).
    ///
    /// # Safety
    ///
    /// Only the producer may call this, with no other producer call on the
    /// ring running (INV-SW-01).
    #[inline]
    unsafe fn producer_tail(&self) -> u64 {
        // Safety: only the producer reads or writes its copy, and the
        // caller is the producer (INV-SW-01, INV-SEQ-05).
        let tail = self.producer_local.tail.with(|p| unsafe { *p });
        debug_assert_shadow_matches!("tail", tail, self.tail.load(Ordering::Relaxed));
        tail
    }

    /// The consumer's copy of `head` (INV-SEQ-05).
    ///
    /// # Safety
    ///
    /// Only the consumer may call this, with no other consumer call on the
    /// ring running (INV-SW-02).
    #[inline]
    unsafe fn consumer_head(&self) -> u64 {
        // Safety: only the consumer reads or writes its copy, and the
        // caller is the consumer (INV-SW-02, INV-SEQ-05).
        let head = self.consumer_local.head.with(|p| unsafe { *p });
        debug_assert_shadow_matches!("head", head, self.head.load(Ordering::Relaxed));
        head
    }

    /// The ring's own cursors, caches and private copies, read from the
    /// fields themselves, for the Quint model-based tests
    /// (`tests/quint_mbt.rs`, #62). Not part of the public API.
    ///
    /// # Safety
    ///
    /// No producer call and no consumer call on this ring may run during
    /// this one: the caches and copies are plain cells that only the
    /// producer (INV-SW-01) or only the consumer (INV-SW-02) may access.
    /// An open reservation is fine.
    #[cfg(feature = "quint-mbt")]
    #[doc(hidden)]
    #[must_use]
    pub unsafe fn mbt_state(&self) -> RingMbtState {
        // Safety: no producer or consumer call is running (this function's
        // contract), so nothing else accesses the four cells (INV-SW-01,
        // INV-SW-02).
        let read = |cell: &UnsafeCell<u64>| cell.with(|p| unsafe { *p });
        RingMbtState {
            head: self.head.load(Ordering::Acquire),
            tail: self.tail.load(Ordering::Acquire),
            cached_head: read(&self.producer_local.cached_head),
            cached_tail: read(&self.consumer_local.cached_tail),
            producer_tail: read(&self.producer_local.tail),
            consumer_head: read(&self.consumer_local.head),
        }
    }

    /// Returns the current number of items in the ring.
    ///
    /// Safe to call from any thread. Called from a thread other than the
    /// producer or consumer, it is a snapshot that may already be stale, but
    /// it is a consistent one: some `tail - head` the ring actually had, so it
    /// is at most `capacity()` while INV-SEQ-01 holds (see
    /// `occupancy_snapshot` in `ring.rs`).
    ///
    /// It retries if the consumer advances in the middle of reading, so
    /// while the consumer is very busy a call can take several attempts. That
    /// includes calls from the producer. Only the consumer's own calls never
    /// retry, since it is the only thread that moves `head`.
    #[inline]
    pub fn len(&self) -> usize {
        occupancy_snapshot(&self.head, &self.tail)
    }

    /// Returns true if the ring is empty.
    ///
    /// Safe to call from any thread. Called from a thread other than the
    /// producer or consumer, the answer may already be stale. But `true`
    /// never pairs a stale `tail` with a newer `head`: it means the consumer
    /// itself saw `tail == head` when it last moved `head`.
    #[inline]
    pub fn is_empty(&self) -> bool {
        // Load head first, with Acquire, then tail. As in `occupancy_snapshot`,
        // the consumer stores `head = h` only after reading some `tail >= h`.
        // The Acquire load of head synchronizes with that store, so the
        // consumer's tail read happens-before the tail load here, which by
        // read-read coherence returns at least that tail whatever its own
        // ordering: Relaxed is enough for it. So `tail == h` means the consumer
        // saw the ring empty when it stored `h`. Loading tail first, or head
        // with Relaxed, could pair a stale tail with a head that had caught up
        // to it, and report queued items as empty.
        //
        // No retry is needed: a stale answer is fine for an emptiness hint,
        // only a wrong one isn't. Two loads, so it stays cheap for polling.
        let head = self.head.load(Ordering::Acquire);
        self.tail.load(Ordering::Relaxed) == head
    }

    /// Returns true if the ring is full.
    ///
    /// `len() >= capacity()`, so like `len()` it may retry while the
    /// consumer keeps advancing.
    #[inline]
    pub fn is_full(&self) -> bool {
        self.len() >= self.capacity()
    }

    /// Returns true if the ring is closed.
    ///
    /// Acquire, pairing with `close()`'s Release: a thread that sees `true`
    /// also sees everything the closing thread did before `close()`. So once
    /// a producer has closed its own ring after its last commit, a consumer
    /// that sees it closed drains every item.
    #[inline]
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    /// Marks this ring as active.
    pub(crate) fn set_active(&self, active: bool) {
        self.active.store(active, Ordering::Release);
    }

    // ---------------------------------------------------------------------
    // PRODUCER API
    // ---------------------------------------------------------------------

    /// Reserve n slots for zero-copy writing. Returns None if full/closed.
    ///
    /// **Important:** The returned `Reservation` may contain **fewer than n items**
    /// if the reservation wraps around the ring buffer. The ring buffer is circular,
    /// and reservations only provide contiguous memory regions. Always check
    /// `reservation.len()` to see how many items were actually reserved.
    ///
    /// To send exactly n items, you may need to call `reserve()` multiple times:
    /// ```ignore
    /// let mut sent = 0;
    /// while sent < n {
    ///     if let Some(mut r) = ring.reserve(n - sent) {
    ///         // Writes items[sent..] up to the slots granted.
    ///         r.extend_from_slice(&items[sent..]);
    ///         sent += r.commit();
    ///     }
    /// }
    /// ```
    ///
    /// Fast path uses cached head to avoid cross-core reads.
    /// Slow path refreshes the cache only when needed.
    ///
    /// # Quint action: `producerReserve(n, partial)` (`tla/RingSPSC.qnt`)
    /// - Fast path: space by `cached_head`
    /// - Slow path: reload `head` (Acquire) into `cached_head`
    ///
    /// Takes `&mut self`: a second `reserve` cannot borrow-check while the
    /// first `Reservation` is alive. That is load-bearing, not stylistic. The
    /// cursor does not advance until `commit()`, so two overlapping
    /// reservations would be handed `&mut` slices over the *same* slots.
    #[allow(clippy::cast_possible_truncation)]
    pub fn reserve(&mut self, n: usize) -> Option<Reservation<'_, T, A>> {
        // SAFETY: `&mut self` is exclusive, so no other reservation on this
        // ring can be outstanding.
        unsafe { self.reserve_shared(n) }
    }

    /// Reserve without proving exclusivity through the type system.
    ///
    /// # Safety
    ///
    /// - Every producer call on this ring (`reserve_shared`,
    ///   `reserve_with_backoff_shared`, `push_shared`, `send_shared`, and the
    ///   `&mut self` methods) must be ordered by happens-before with every
    ///   other (INV-SW-01). Calls that merely don't overlap in time are not
    ///   enough: `cached_head` is a plain cell and `tail` is read `Relaxed`.
    /// - No other `Reservation` for this ring may be outstanding when this is
    ///   called, and none may be created until the returned one is committed
    ///   or dropped.
    ///
    /// A caller holding `&mut Ring` or `&mut Producer` discharges both. So
    /// does `&Producer` for `push_shared` / `send_shared`, which leave no
    /// reservation outstanding: `Producer` is the only route to its ring and
    /// is `!Sync`, so its calls stay on one thread.
    pub(crate) unsafe fn reserve_shared(&self, n: usize) -> Option<Reservation<'_, T, A>> {
        // SAFETY: forwarded from this function's own precondition (INV-SW-01).
        unsafe { self.reserve_impl(n, false) }
    }

    /// Reserve up to `n` slots: as many as are free, at most `n` and the
    /// capacity. Returns `None` only if no slot is free, `n` is 0, or the ring
    /// is closed. Like every reservation, the window may also stop at the end
    /// of the buffer (INV-RES-01). Batch `send` uses this, so a batch larger
    /// than the free space sends what fits (#50).
    ///
    /// # Safety
    ///
    /// Same obligation as [`Ring::reserve_shared`].
    pub(crate) unsafe fn reserve_up_to_shared(&self, n: usize) -> Option<Reservation<'_, T, A>> {
        // SAFETY: forwarded from this function's own precondition (INV-SW-01).
        unsafe { self.reserve_impl(n, true) }
    }

    /// The body of `reserve_shared` (`partial = false`: all `n` slots or
    /// `None`) and `reserve_up_to_shared` (`partial = true`: up to `n`).
    ///
    /// `window::reserve_window` makes the whole decision, by the cached head
    /// and then, if that doesn't show enough space, by a fresh one. This
    /// function only supplies the two views.
    ///
    /// # Safety
    ///
    /// Same obligation as [`Ring::reserve_shared`].
    #[allow(clippy::cast_possible_truncation)]
    #[inline]
    unsafe fn reserve_impl(&self, n: usize, partial: bool) -> Option<Reservation<'_, T, A>> {
        let cap = self.capacity();
        let want = crate::window::request_len(n, partial, cap);
        // A closed ring accepts no new writes, as `StackRing::reserve` already
        // does (#45). Relaxed is enough: this only decides whether to write,
        // and no data the closer wrote is read here. A `close()` that races
        // with this call may or may not be seen, as for any concurrent close.
        if want == 0 || self.closed.load(Ordering::Relaxed) {
            return None;
        }

        // SAFETY: the caller is the producer (this function's
        // contract, INV-SW-01): it alone reads and writes its copy of
        // tail (INV-SEQ-05).
        let tail = unsafe { self.producer_tail() };

        // Fast path: check cached head
        // SAFETY: cached_head is only written by the producer (this code path)
        // (INV-SW-01). No other thread writes to it, so this unsynchronized read is safe.
        let cached_head = self.producer_local.cached_head.with(|p| unsafe { *p });
        // INV-SEQ-04: the premises that make a stale cached_head safe to use
        // [lean: reserve_window_disjoint].
        crate::invariants::debug_assert_cached_head_bound!(tail, cached_head, cap);
        crate::invariants::debug_assert_cached_head_lags!(cached_head, self.head.load(Ordering::Relaxed));
        // Not `partial` here: if the cached head can't cover all of `want`,
        // refresh it before settling for less.
        if let Some((idx, len)) = crate::window::reserve_window(tail, cached_head, want, false, cap) {
            // SAFETY: the caller is the producer, with no reservation
            // outstanding (this function's contract, INV-SW-01), and the
            // window is `reserve_window`'s for `tail` and `cached_head`,
            // whose premises are INV-SEQ-04.
            return Some(unsafe { self.make_reservation(idx, len) });
        }

        // Slow path: refresh cache
        let head = self.head.load(Ordering::Acquire);
        // SAFETY: cached_head is only written by the producer (this code path)
        // (INV-SW-01). The Acquire load above synchronizes with the consumer's Release store.
        self.producer_local.cached_head.with_mut(|p| unsafe { *p = head });

        let (idx, len) = crate::window::reserve_window(tail, head, want, partial, cap)?;

        // SAFETY: as above, for the refreshed head: `head ≤ tail` (INV-ORD-03)
        // and `tail - head ≤ capacity` (INV-SEQ-01).
        Some(unsafe { self.make_reservation(idx, len) })
    }

    /// Reserve with adaptive backoff. Spins, yields, then gives up.
    ///
    /// Takes `&mut self` for the same reason as [`Ring::reserve`].
    pub fn reserve_with_backoff(&mut self, n: usize) -> Option<Reservation<'_, T, A>> {
        // SAFETY: `&mut self` is exclusive, so no other reservation on this
        // ring can be outstanding.
        unsafe { self.reserve_with_backoff_shared(n) }
    }

    /// Backoff reserve without proving exclusivity through the type system.
    ///
    /// # Safety
    ///
    /// Same obligation as [`Ring::reserve_shared`].
    pub(crate) unsafe fn reserve_with_backoff_shared(
        &self,
        n: usize,
    ) -> Option<Reservation<'_, T, A>> {
        let mut backoff = Backoff::new();
        while !backoff.is_completed() {
            // SAFETY: forwarded from this function's own precondition.
            if let Some(r) = unsafe { self.reserve_shared(n) } {
                return Some(r);
            }
            if self.is_closed() {
                return None;
            }
            backoff.snooze();
        }
        None
    }

    /// Internal: Create a reservation for writing.
    ///
    /// # Safety
    ///
    /// Only the ring's producer may call this, with no reservation
    /// outstanding (INV-SW-01). `(idx, len)` must come from
    /// `window::reserve_window` for the current `tail` and a view of `head`
    /// with `view ≤ head` and `tail - view ≤ capacity` (INV-SEQ-01,
    /// INV-SEQ-04).
    unsafe fn make_reservation(&self, idx: usize, len: usize) -> Reservation<'_, T, A> {
        self.slots.touch(idx, len);

        // SAFETY: Buffer access is safe because:
        // 1. [idx, idx+len) is within the buffer and disjoint from the
        //    consumer's [head, tail) (INV-MEM-02, INV-SEQ-01, and INV-ORD-03 with
        //    INV-SEQ-03 for `head ≤ tail` without wrap), whether the window
        //    was decided by the refreshed head or by the cached one, which may
        //    lag: `cached_head ≤ head` and `tail - cached_head ≤ capacity`
        //    (INV-SEQ-04).
        //    [lean: reserve_window_spec, reserve_window_disjoint]
        // 2. These slots are not being read by consumer (they're beyond current tail)
        // 3. Only the producer writes to slots between tail and tail+len
        // 4. The Reservation's commit() will publish via Release store to tail
        // 5. The caller is the producer with no reservation outstanding
        //    (this function's contract, INV-SW-01).
        //
        // The pointer is passed on raw: a `&mut` slice held by the reservation
        // would still be live when a commit publishes the slots (INV-RES-04).
        unsafe {
            let slots = NonNull::new_unchecked(self.slot(idx));
            Reservation::new(slots, len, self)
        }
    }

    /// Internal: Commit n slots after writing. Called by Reservation.
    ///
    /// # Quint action: `producerCommit` (`tla/RingSPSC.qnt`)
    /// Pre:  a reservation is open, `n` slots of it written
    /// Post: `tail' = tail + n`, data published via Release store
    ///
    /// # Safety
    ///
    /// Only the ring's producer may call this, with no other producer call
    /// on the ring running (INV-SW-01): it reads and writes the producer's
    /// copy of `tail` without synchronization (INV-SEQ-05). A `Reservation`
    /// discharges this, since only the producer can hold one.
    pub(crate) unsafe fn commit_internal(&self, n: usize, count_batch: bool) {
        // SAFETY: the caller is the producer (this function's contract,
        // INV-SW-01): it alone reads and writes its copy of tail (INV-SEQ-05).
        let tail = unsafe { self.producer_tail() };
        let new_tail = crate::window::advance_seq(tail, n);
        let head = self.head.load(Ordering::Relaxed);

        // INV-SEQ-01: Bounded Count - items in ring never exceed capacity.
        // Proved for `n` up to the open reservation's length [lean: commit_bound].
        debug_assert_bounded_count!(crate::window::occupancy(new_tail, head), self.capacity());

        // INV-SEQ-02: Monotonic Progress - tail only increases
        debug_assert_monotonic!("tail", tail, new_tail);

        // INV-SEQ-03: No wrap-around (detects bugs, not real overflow)
        debug_assert_no_wrap!("tail", tail, new_tail);

        // INV-SEQ-05: the copy first, then the atomic the consumer reads.
        // SAFETY: only the producer writes its copy of tail, and the caller
        // is the producer (INV-SW-01).
        self.producer_local.tail.with_mut(|p| unsafe { *p = new_tail });
        self.tail.store(new_tail, Ordering::Release);

        if self.config.enable_metrics {
            self.metrics.add_messages_sent(n as u64);
            if count_batch {
                self.metrics.add_batches_sent(1);
            }
        }
    }

    // ---------------------------------------------------------------------
    // CONSUMER API
    // ---------------------------------------------------------------------
    //
    // Every consumer method takes `&mut self`, for the same reason `reserve`
    // does. A consume moves items out of `[head, tail)` before it stores the
    // new head, so two consumers running at once would both move out the
    // same slots and own each item twice.
    //
    // `Channel` reaches its rings through a shared `Arc`, so it calls the
    // `*_shared` variants and proves exclusivity with its `Consumer` handle.

    /// Get readable slice. Returns None if empty.
    #[allow(clippy::cast_possible_truncation)]
    pub fn readable(&mut self) -> Option<&[T]> {
        // SAFETY: `&mut self` is exclusive, so no other consumer call on
        // this ring can be running.
        unsafe { self.readable_shared() }
    }

    /// [`Ring::readable`] without proving consumer exclusivity through the
    /// type system.
    ///
    /// # Safety
    ///
    /// No other consumer call on this ring may run while this one does.
    /// Callers holding a unique handle - `&mut Ring`, or `&mut Consumer`,
    /// which is the only route to consume a channel's rings - discharge this.
    unsafe fn readable_shared(&self) -> Option<&[T]> {
        // SAFETY: the caller is the consumer (this function's
        // contract, INV-SW-02): it alone reads and writes its copy of
        // head (INV-SEQ-05).
        let head = unsafe { self.consumer_head() };

        // Fast path: check cached tail
        // SAFETY: cached_tail is only written by the consumer (this code path)
        // (INV-SW-02). No other thread writes to it, so this unsynchronized read is safe.
        let mut cached_tail = self.consumer_local.cached_tail.with(|p| unsafe { *p });

        // `cached_tail` can trail `head`: `consume_batch*`, `consume_up_to*`
        // and `advance` all move `head` without refreshing it. So compare,
        // don't subtract: `cached_tail.wrapping_sub(head)` would wrap to a
        // huge count and hand out unwritten slots (#17).
        if cached_tail <= head {
            // Slow path: refresh cache
            cached_tail = self.tail.load(Ordering::Acquire);
            // SAFETY: cached_tail is only written by the consumer (this code path)
            // (INV-SW-02). The Acquire load above synchronizes with the producer's Release store.
            self.consumer_local.cached_tail.with_mut(|p| unsafe { *p = cached_tail });
        }
        // `read_window` returns None when `cached_tail <= head`. Otherwise
        // head < cached_tail <= tail, and the window lies in [head, cached_tail).
        let (idx, contiguous) = crate::window::read_window(head, cached_tail, self.capacity())?;
        self.slots.touch(idx, contiguous);

        // SAFETY: Buffer access is safe because:
        // 1. [idx, idx+contiguous) is within the buffer and within
        //    [head, cached_tail) (INV-MEM-02, INV-INIT-01) [lean: read_window_spec]
        // 2. Items in [head, tail) were written by producer and published via Release
        // 3. The Acquire load on tail synchronizes with that Release
        // 4. Only consumer reads these slots; producer won't overwrite until head advances
        // 5. The slice spans exactly [idx, idx+contiguous), the consumer's own
        //    region, so its retag cannot overlap slots the producer is writing.
        unsafe {
            Some(std::slice::from_raw_parts(
                self.slot(idx).cast::<T>(),
                contiguous,
            ))
        }
    }

    /// Advance head after reading n items.
    ///
    /// Advancing past items without reading them is allowed: they are
    /// skipped and never dropped (a leak, not UB).
    ///
    /// # Panics
    ///
    /// If `n` is more than the number of published items, in every build
    /// profile. Moving head past tail would make the next consume read
    /// unwritten slots.
    ///
    /// # Quint action: the `advance` half of `consumerRecv(k)` (`tla/RingSPSC.qnt`)
    /// Pre:  `head + n <= tail` (items available)
    /// Post: `head' = head + n`, consumption published via Release store
    #[inline]
    pub fn advance(&mut self, n: usize) {
        // SAFETY: `&mut self` is exclusive, so no other consumer call on
        // this ring can be running.
        unsafe { self.advance_shared(n) }
    }

    /// [`Ring::advance`] without proving consumer exclusivity through the
    /// type system.
    ///
    /// # Safety
    ///
    /// No other consumer call on this ring may run while this one does.
    /// Callers holding a unique handle - `&mut Ring`, or `&mut Consumer`,
    /// which is the only route to consume a channel's rings - discharge this.
    #[inline]
    unsafe fn advance_shared(&self, n: usize) {
        // SAFETY: the caller is the consumer (this function's
        // contract, INV-SW-02): it alone reads and writes its copy of
        // head (INV-SEQ-05).
        let head = unsafe { self.consumer_head() };
        let tail = self.tail.load(Ordering::Relaxed);

        // INV-SEQ-01: Bounded Count - can't consume more than available.
        // Checked in release builds too (#14). A Relaxed load of tail is
        // enough: tail only grows, so a stale value only makes this stricter,
        // and advance never reads the slots it moves past.
        assert_head_not_past_tail!(head, n, tail);
        let new_head = crate::window::advance_seq(head, n);

        // INV-SEQ-02: Monotonic Progress - head only increases
        debug_assert_monotonic!("head", head, new_head);

        // INV-SEQ-05: the copy first, then the atomic the producer reads.
        // SAFETY: only the consumer writes its copy of head, and the caller
        // is the consumer (INV-SW-02).
        self.consumer_local.head.with_mut(|p| unsafe { *p = new_head });
        self.head.store(new_head, Ordering::Release);

        if self.config.enable_metrics {
            self.metrics.add_messages_received(n as u64);
            self.metrics.add_batches_received(1);
        }
    }

    // ---------------------------------------------------------------------
    // BATCH CONSUMPTION (Disruptor Pattern)
    // ---------------------------------------------------------------------
    //
    // Two variants are provided for each consumption method:
    //
    // 1. Reference variant (`consume_batch`, `consume_up_to`):
    //    - Handler receives `&T`
    //    - Use when: T is Copy, or you only need to inspect/log items
    //    - Example: `consume_batch(|item: &u64| sum += item)`
    //
    // 2. Owned variant (`consume_batch_owned`, `consume_up_to_owned`):
    //    - Handler receives `T` (ownership transferred)
    //    - Use when: T is expensive to clone (String, HashMap, Vec), or
    //      you need to move items into a collection
    //    - Example: `consume_batch_owned(|span| batch.push(span))`
    //
    // Both variants properly drop items after consumption. The owned variant
    // is more efficient when you need ownership since it avoids cloning.
    // ---------------------------------------------------------------------

    /// Process ALL available items with a single head update.
    ///
    /// This is the key optimization: amortizes atomic operations by processing
    /// the entire batch before updating the head pointer once.
    ///
    /// # Quint action: `consumerDrain(max)` (`tla/RingSPSC.qnt`)
    /// - Load `tail` (Acquire) directly, leaving `cached_tail` alone
    /// - Publish `head` past the drained items (Release)
    ///
    /// # When to Use
    ///
    /// Use this method when:
    /// - `T` is `Copy` (e.g., `u64`, `i32`) - no clone overhead
    /// - You only need to inspect or log items without storing them
    /// - You want to aggregate values (sum, count, etc.)
    ///
    /// For types expensive to clone (containing `String`, `HashMap`, `Vec`),
    /// prefer [`consume_batch_owned`] which transfers ownership directly.
    ///
    /// # Drop Behavior
    ///
    /// Items are moved out of the buffer using `assume_init_read()` and dropped
    /// after the handler processes them. This ensures proper cleanup for types
    /// that implement `Drop`.
    #[allow(clippy::cast_possible_truncation)]
    pub fn consume_batch<F>(&mut self, handler: F) -> usize
    where
        F: FnMut(&T),
    {
        // SAFETY: `&mut self` is exclusive, so no other consumer call on
        // this ring can be running.
        unsafe { self.consume_batch_shared(handler) }
    }

    /// [`Ring::consume_batch`] without proving consumer exclusivity through the
    /// type system.
    ///
    /// # Safety
    ///
    /// No other consumer call on this ring may run while this one does.
    /// Callers holding a unique handle - `&mut Ring`, or `&mut Consumer`,
    /// which is the only route to consume a channel's rings - discharge this.
    pub(crate) unsafe fn consume_batch_shared<F>(&self, mut handler: F) -> usize
    where
        F: FnMut(&T),
    {
        // SAFETY: the caller is the consumer (this function's
        // contract, INV-SW-02): it alone reads and writes its copy of
        // head (INV-SEQ-05).
        let head = unsafe { self.consumer_head() };
        let tail = self.tail.load(Ordering::Acquire);

        let avail = crate::window::occupancy(tail, head);
        if avail == 0 {
            return 0;
        }

        // SAFETY: the caller upholds consumer exclusivity, and `[head, tail)`
        // was published by the producer: the Acquire load of `tail` above
        // synchronizes with its Release store (INV-INIT-01).
        unsafe { self.drain_shared(head, tail, |item| handler(&item)) };
        avail
    }

    /// Moves the items in `[head, end)` out of the ring, in order, hands each
    /// to `handler`, and publishes `head = end` with one Release store.
    ///
    /// The range wraps the end of the buffer at most once, so it is at most
    /// two contiguous runs: from `head` to the end of the buffer, then from
    /// slot 0. Each run is a counted loop over consecutive slots with no
    /// per-item masking, which lets the compiler vectorize the copy (#60).
    ///
    /// A [`ConsumedHead`] guard tracks progress, so if `handler` or `T::drop`
    /// panics, `head` still moves past every item already moved out
    /// (INV-DROP-03), and the metrics, when enabled, count them.
    ///
    /// # Safety
    ///
    /// No other consumer call on this ring may run while this one does, `head`
    /// must be the ring's current `head`, and `[head, end)` must lie within
    /// `[head, tail)` for a `tail` this thread loaded with Acquire, so every
    /// slot in it holds an item the producer published (INV-INIT-01).
    /// `head <= end` must hold as plain `u64` values, which INV-SEQ-03 (no
    /// sequence wraps past `u64::MAX`) guarantees: `read_window` compares
    /// them unwrapped, so a wrapped range would read as empty.
    #[inline]
    unsafe fn drain_shared<F>(&self, head: u64, end: u64, mut handler: F)
    where
        F: FnMut(T),
    {
        let cap = self.capacity();
        // SAFETY: the caller is the consumer, and no other consumer call on
        // this ring runs until `consumed` drops (this function's contract,
        // INV-SW-02).
        let mut consumed = unsafe {
            ConsumedHead::new(
                &self.head,
                &self.consumer_local.head,
                head,
                self.config.enable_metrics.then_some(&self.metrics),
            )
        };

        // At most two iterations: `read_window` returns the run from
        // `consumed.pos()` to `end` or to the end of the buffer, whichever
        // comes first, and `None` once `consumed.pos() == end`.
        while let Some((idx, len)) = crate::window::read_window(consumed.pos(), end, cap) {
            self.slots.touch(idx, len);
            // SAFETY: `idx + len <= cap` [lean: read_window_spec], so the run
            // `idx..idx + len` lies in the buffer (INV-MEM-02).
            let run = unsafe { self.slot(idx) };
            for k in 0..len {
                // INV-INIT-01: Verify we're reading from initialized range
                debug_assert_initialized_read!(consumed.pos(), head, end);
                // SAFETY:
                // 1. `idx + k < idx + len <= cap`, so `run.add(k)` is a slot
                //    in the buffer (INV-MEM-02) [lean: read_window_spec].
                // 2. The slot's sequence number `consumed.pos()` is in
                //    `[head, end)`, part of `[head, tail)`, so the producer
                //    wrote and published it (INV-INIT-01, per the caller).
                // 3. Reading moves the item out. `consumed` advances past the
                //    slot before any user code runs, so the slot is never
                //    read or dropped again, even on unwind (INV-DROP-03).
                // 4. Reading through the raw slot pointer copies one slot out
                //    without forming a reference that spans slots the
                //    producer owns.
                let item = unsafe { run.add(k).read().assume_init() };
                consumed.advance();
                handler(item);
            }
        }
        // INV-SEQ-03: every item in `[head, end)` was moved out.
        debug_assert_drained!(consumed.pos(), end);

        // Dropping `consumed` stores `head = end` (Release) and counts the
        // batch in the metrics, when enabled.
    }

    /// Process ALL available items with a single head update, transferring ownership.
    ///
    /// Similar to [`consume_batch`], but the handler receives ownership of each item
    /// instead of a reference.
    ///
    /// # When to Use
    ///
    /// Use this method when:
    /// - `T` contains heap allocations (`String`, `HashMap`, `Vec`, `Box<_>`)
    /// - You need to move items into a collection or storage
    /// - You want to avoid clone overhead entirely
    ///
    /// # Example
    ///
    /// ```ignore
    /// // Zero-copy transfer into a Vec
    /// let mut batch = Vec::new();
    /// ring.consume_batch_owned(|item| batch.push(item));
    /// ```
    ///
    /// # Drop Behavior
    ///
    /// The handler receives ownership and is responsible for the item. If the handler
    /// doesn't move or store the item, it will be dropped when the handler returns.
    #[allow(clippy::cast_possible_truncation)]
    pub fn consume_batch_owned<F>(&mut self, handler: F) -> usize
    where
        F: FnMut(T),
    {
        // SAFETY: `&mut self` is exclusive, so no other consumer call on
        // this ring can be running.
        unsafe { self.consume_batch_owned_shared(handler) }
    }

    /// [`Ring::consume_batch_owned`] without proving consumer exclusivity through the
    /// type system.
    ///
    /// # Safety
    ///
    /// No other consumer call on this ring may run while this one does.
    /// Callers holding a unique handle - `&mut Ring`, or `&mut Consumer`,
    /// which is the only route to consume a channel's rings - discharge this.
    pub(crate) unsafe fn consume_batch_owned_shared<F>(&self, mut handler: F) -> usize
    where
        F: FnMut(T),
    {
        // SAFETY: the caller is the consumer (this function's
        // contract, INV-SW-02): it alone reads and writes its copy of
        // head (INV-SEQ-05).
        let head = unsafe { self.consumer_head() };
        let tail = self.tail.load(Ordering::Acquire);

        let avail = crate::window::occupancy(tail, head);
        if avail == 0 {
            return 0;
        }

        // SAFETY: the caller upholds consumer exclusivity, and `[head, tail)`
        // was published by the producer: the Acquire load of `tail` above
        // synchronizes with its Release store (INV-INIT-01).
        unsafe { self.drain_shared(head, tail, &mut handler) };
        avail
    }

    /// Consume up to `max_items` with a single head update.
    ///
    /// Useful for real-world processing where large batches may block too long.
    #[allow(clippy::cast_possible_truncation)]
    pub fn consume_up_to<F>(&mut self, max_items: usize, handler: F) -> usize
    where
        F: FnMut(&T),
    {
        // SAFETY: `&mut self` is exclusive, so no other consumer call on
        // this ring can be running.
        unsafe { self.consume_up_to_shared(max_items, handler) }
    }

    /// [`Ring::consume_up_to`] without proving consumer exclusivity through the
    /// type system.
    ///
    /// # Safety
    ///
    /// No other consumer call on this ring may run while this one does.
    /// Callers holding a unique handle - `&mut Ring`, or `&mut Consumer`,
    /// which is the only route to consume a channel's rings - discharge this.
    pub(crate) unsafe fn consume_up_to_shared<F>(&self, max_items: usize, mut handler: F) -> usize
    where
        F: FnMut(&T),
    {
        if max_items == 0 {
            return 0;
        }

        // SAFETY: the caller is the consumer (this function's
        // contract, INV-SW-02): it alone reads and writes its copy of
        // head (INV-SEQ-05).
        let head = unsafe { self.consumer_head() };
        let tail = self.tail.load(Ordering::Acquire);

        let avail = crate::window::occupancy(tail, head);
        if avail == 0 {
            return 0;
        }

        let to_consume = crate::window::consume_count(avail, max_items);
        let end = crate::window::advance_seq(head, to_consume);
        // SAFETY: the caller upholds consumer exclusivity, and `[head, end)`
        // lies in `[head, tail)` [lean: consume_end_le_tail], which the producer
        // published: the Acquire load of `tail` above synchronizes with its
        // Release store (INV-INIT-01).
        unsafe { self.drain_shared(head, end, |item| handler(&item)) };
        to_consume
    }

    /// Consume up to `max_items` with a single head update, transferring ownership.
    ///
    /// Similar to `consume_up_to`, but the handler receives ownership of each item
    /// instead of a reference. This is more efficient when you need to move items
    /// (e.g., into a collection) since it avoids cloning.
    #[allow(clippy::cast_possible_truncation)]
    pub fn consume_up_to_owned<F>(&mut self, max_items: usize, handler: F) -> usize
    where
        F: FnMut(T),
    {
        // SAFETY: `&mut self` is exclusive, so no other consumer call on
        // this ring can be running.
        unsafe { self.consume_up_to_owned_shared(max_items, handler) }
    }

    /// [`Ring::consume_up_to_owned`] without proving consumer exclusivity through the
    /// type system.
    ///
    /// # Safety
    ///
    /// No other consumer call on this ring may run while this one does.
    /// Callers holding a unique handle - `&mut Ring`, or `&mut Consumer`,
    /// which is the only route to consume a channel's rings - discharge this.
    pub(crate) unsafe fn consume_up_to_owned_shared<F>(&self, max_items: usize, mut handler: F) -> usize
    where
        F: FnMut(T),
    {
        if max_items == 0 {
            return 0;
        }

        // SAFETY: the caller is the consumer (this function's
        // contract, INV-SW-02): it alone reads and writes its copy of
        // head (INV-SEQ-05).
        let head = unsafe { self.consumer_head() };
        let tail = self.tail.load(Ordering::Acquire);

        let avail = crate::window::occupancy(tail, head);
        if avail == 0 {
            return 0;
        }

        let to_consume = crate::window::consume_count(avail, max_items);
        let end = crate::window::advance_seq(head, to_consume);
        // SAFETY: the caller upholds consumer exclusivity, and `[head, end)`
        // lies in `[head, tail)` [lean: consume_end_le_tail], which the producer
        // published: the Acquire load of `tail` above synchronizes with its
        // Release store (INV-INIT-01).
        unsafe { self.drain_shared(head, end, &mut handler) };
        to_consume
    }

    // ---------------------------------------------------------------------
    // CONVENIENCE WRAPPERS
    // ---------------------------------------------------------------------

    /// Send a single item (convenience).
    ///
    /// Returns `true` if the item was successfully enqueued, `false` if the
    /// ring is full or closed. This is the simplest API for single-item sends.
    ///
    /// # Example
    /// ```ignore
    /// if !producer.push(42) {
    ///     // Ring is full, handle backpressure
    /// }
    /// ```
    #[inline]
    pub fn push(&mut self, item: T) -> bool {
        // SAFETY: `&mut self` is exclusive, so no reservation is outstanding.
        unsafe { self.push_shared(item) }
    }

    /// Push without proving exclusivity through the type system.
    ///
    /// # Safety
    ///
    /// Same obligation as [`Ring::reserve_shared`].
    #[inline]
    pub(crate) unsafe fn push_shared(&self, item: T) -> bool {
        // SAFETY: forwarded from this function's own precondition.
        unsafe { self.reserve_shared(1) }.is_some_and(|mut r| {
            // A one-slot reservation always has room, so `push` can't fail.
            let pushed = r.push(item).is_ok();
            debug_assert!(pushed);
            r.commit();
            true
        })
    }

    /// Batch send: copies `items` in order and returns how many it sent.
    ///
    /// It keeps reserving until the whole batch is sent or a reserve finds
    /// the ring full or closed, and never waits for space. So it may send
    /// fewer than `items.len()` (0 if the ring is full or closed): send the
    /// rest later. With a consumer draining at the same time, one call can
    /// send more than was free when it started, up to the whole batch, even
    /// a batch larger than the capacity. Counts as one batch in the metrics.
    pub fn send(&mut self, items: &[T]) -> usize
    where
        T: Copy,
    {
        // SAFETY: `&mut self` is exclusive, so no reservation is outstanding.
        unsafe { self.send_shared(items) }
    }

    /// Batch send without proving exclusivity through the type system.
    ///
    /// # Safety
    ///
    /// Same obligation as [`Ring::reserve_shared`].
    pub(crate) unsafe fn send_shared(&self, items: &[T]) -> usize
    where
        T: Copy,
    {
        // Loop: each pass takes what is free, and a window that stops at the
        // end of the buffer is followed by one from its start (#50).
        let mut sent = 0;
        while sent < items.len() {
            // SAFETY: forwarded from this function's own precondition
            // (INV-SW-01). The previous pass committed its reservation, so
            // none is outstanding.
            let Some(mut reservation) = (unsafe { self.reserve_up_to_shared(items.len() - sent) })
            else {
                break; // full or closed
            };
            let written = reservation.extend_from_slice(&items[sent..]);
            // INV-RES-01: a reservation holds at least one slot and items
            // remain, so every pass makes progress.
            crate::invariants::debug_assert_reservation_progress!(written);
            reservation.commit_uncounted();
            sent += written;
        }
        // One batch per `send` call, however many passes it took.
        if sent > 0 && self.config.enable_metrics {
            self.metrics.add_batches_sent(1);
        }
        sent
    }

    /// Batch receive (convenience).
    pub fn recv(&mut self, out: &mut [T]) -> usize
    where
        T: Copy,
    {
        // SAFETY: `&mut self` is exclusive, so no other consumer call on
        // this ring can be running.
        unsafe { self.recv_shared(out) }
    }

    /// [`Ring::recv`] without proving consumer exclusivity through the
    /// type system.
    ///
    /// # Safety
    ///
    /// No other consumer call on this ring may run while this one does.
    /// Callers holding a unique handle - `&mut Ring`, or `&mut Consumer`,
    /// which is the only route to consume a channel's rings - discharge this.
    pub(crate) unsafe fn recv_shared(&self, out: &mut [T]) -> usize
    where
        T: Copy,
    {
        // SAFETY: forwarded from this function's own precondition.
        let Some(slice) = (unsafe { self.readable_shared() }) else {
            return 0;
        };
        let n = slice.len().min(out.len());
        out[..n].copy_from_slice(&slice[..n]);
        // `advance_shared` hands the slots back to the producer, so `slice`
        // must be dead here (INV-RES-04, #76). It is a local, whose borrow
        // ends at its last use above. As a function or closure argument it
        // would stay protected until that function returned.
        // SAFETY: as above.
        unsafe { self.advance_shared(n) };
        n
    }

    // ---------------------------------------------------------------------
    // LIFECYCLE
    // ---------------------------------------------------------------------

    /// Close the ring, preventing further operations.
    pub fn close(&self) {
        self.closed.store(true, Ordering::Release);
    }

    /// Get a snapshot of metrics if enabled.
    pub fn metrics(&self) -> crate::MetricsSnapshot {
        if self.config.enable_metrics {
            self.metrics.snapshot()
        } else {
            crate::MetricsSnapshot::default()
        }
    }
}

impl<T, A: BufferAllocator> Drop for Ring<T, A> {
    fn drop(&mut self) {
        // Drop all initialized items in the ring
        let head = self.head.load(Ordering::Relaxed);
        let tail = self.tail.load(Ordering::Relaxed);
        let count = crate::window::occupancy(tail, head);

        if count > 0 {
            let capacity = self.capacity();
            let mask = self.mask();

            for i in 0..count {
                let idx = crate::window::slot_index(crate::window::advance_seq(head, i), mask);
                // Safety: idx bounded by mask (INV-MEM-02) [lean: slot_index_spec]; slot in
                // [head, tail) is initialized (INV-INIT-01, INV-DROP-01).
                // We hold `&mut self`, so there is no concurrent access, but we still
                // go through `slot()` rather than deref the buffer: a wide retag here
                // would be pointless and `base` is exactly the right pointer.
                crate::invariants::debug_assert_drop_bounds!(count, capacity, idx);
                unsafe {
                    ptr::drop_in_place((*self.slot(idx)).as_mut_ptr());
                }
            }
        }
    }
}

// ---------------------------------------------------------------------
// HELPER: 128-byte cache-aligned wrapper
// ---------------------------------------------------------------------

/// Wrapper type that ensures 128-byte alignment to prevent prefetcher-induced
/// false sharing on Intel/AMD CPUs (which may prefetch adjacent cache lines).
#[repr(align(128))]
pub(crate) struct CacheAligned<T> {
    value: T,
}

impl<T> CacheAligned<T> {
    pub(crate) const fn new(value: T) -> Self {
        Self { value }
    }
}

impl<T> std::ops::Deref for CacheAligned<T> {
    type Target = T;
    
    fn deref(&self) -> &Self::Target {
        &self.value
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ring_basic_reserve_commit() {
        let mut ring = Ring::<u64>::new(Config::default());

        // Write
        if let Some(mut r) = ring.reserve(4) {
            assert!(r.push(100).is_ok());
            assert!(r.push(200).is_ok());
            assert!(r.push(300).is_ok());
            assert!(r.push(400).is_ok());
            r.commit();
        }

        assert_eq!(ring.len(), 4);

        // Read
        if let Some(slice) = ring.readable() {
            assert_eq!(slice[0], 100);
            assert_eq!(slice[3], 400);
            ring.advance(4);
        }

        assert!(ring.is_empty());
    }

    #[test]
    fn test_ring_batch_consumption() {
        let mut ring = Ring::<u64>::new(Config::default());

        // Write 10 items
        for i in 0..10 {
            if let Some(mut r) = ring.reserve(1) {
                assert!(r.push(i * 10).is_ok());
                r.commit();
            }
        }

        // Consume all at once
        let mut sum = 0u64;
        let consumed = ring.consume_batch(|item| sum += item);

        assert_eq!(consumed, 10);
        assert_eq!(sum, 10 + 20 + 30 + 40 + 50 + 60 + 70 + 80 + 90);
        assert!(ring.is_empty());
    }

    #[test]
    fn test_ring_consume_up_to() {
        let mut ring = Ring::<u64>::new(Config::default());

        // Write 10 items
        for i in 0..10 {
            if let Some(mut r) = ring.reserve(1) {
                assert!(r.push(i * 10).is_ok());
                r.commit();
            }
        }

        // Consume up to 5
        let mut sum = 0u64;
        let consumed = ring.consume_up_to(5, |item| sum += item);

        assert_eq!(consumed, 5);
        assert_eq!(sum, 10 + 20 + 30 + 40);
        assert_eq!(ring.len(), 5); // 5 left

        // Consume remaining
        sum = 0;
        let consumed2 = ring.consume_up_to(10, |item| sum += item);
        assert_eq!(consumed2, 5);
        assert_eq!(sum, 50 + 60 + 70 + 80 + 90);
        assert!(ring.is_empty());
    }

    #[test]
    fn test_ring_full() {
        let config = Config::new(4, 16, false); // 16 slots
        let mut ring = Ring::<u64>::new(config);

        // Fill it
        for i in 0..16 {
            if let Some(mut r) = ring.reserve(1) {
                assert!(r.push(i).is_ok());
                r.commit();
            }
        }

        // Should fail
        assert!(ring.reserve(1).is_none());
    }

    #[test]
    fn test_consume_batch_drops_items() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        // Counter for tracking drops
        static DROP_COUNT: AtomicUsize = AtomicUsize::new(0);

        #[derive(Clone)]
        struct DropTracker {
            _id: u64,
        }

        impl Drop for DropTracker {
            fn drop(&mut self) {
                DROP_COUNT.fetch_add(1, Ordering::SeqCst);
            }
        }

        DROP_COUNT.store(0, Ordering::SeqCst);

        let mut ring = Ring::<DropTracker>::new(Config::default());

        // Write 5 items
        for i in 0..5 {
            if let Some(mut r) = ring.reserve(1) {
                assert!(r.push(DropTracker { _id: i }).is_ok());
                r.commit();
            }
        }

        assert_eq!(DROP_COUNT.load(Ordering::SeqCst), 0);

        // Consume all - should drop each item after handler
        let consumed = ring.consume_batch(|_item| {
            // Item is still alive here
        });

        assert_eq!(consumed, 5);
        // All 5 items should have been dropped
        assert_eq!(DROP_COUNT.load(Ordering::SeqCst), 5);
    }

    #[test]
    fn test_consume_up_to_drops_items() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        static DROP_COUNT: AtomicUsize = AtomicUsize::new(0);

        struct DropTracker {
            _id: u64,
        }

        impl Drop for DropTracker {
            fn drop(&mut self) {
                DROP_COUNT.fetch_add(1, Ordering::SeqCst);
            }
        }

        DROP_COUNT.store(0, Ordering::SeqCst);

        let mut ring = Ring::<DropTracker>::new(Config::default());

        // Write 10 items
        for i in 0..10 {
            if let Some(mut r) = ring.reserve(1) {
                assert!(r.push(DropTracker { _id: i }).is_ok());
                r.commit();
            }
        }

        // Consume 5 - should drop those 5
        let consumed = ring.consume_up_to(5, |_item| {});
        assert_eq!(consumed, 5);
        assert_eq!(DROP_COUNT.load(Ordering::SeqCst), 5);

        // Consume remaining 5
        let consumed = ring.consume_up_to(10, |_item| {});
        assert_eq!(consumed, 5);
        assert_eq!(DROP_COUNT.load(Ordering::SeqCst), 10);
    }
}
