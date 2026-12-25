//! Stack-allocated SPSC ring buffer with compile-time capacity.
//!
//! This module provides [`StackRing<T, N>`], a lock-free single-producer single-consumer
//! ring buffer where the buffer is embedded directly in the struct (no heap allocation).
//!
//! # Why Stack Allocation?
//!
//! The heap-based [`Ring<T>`] has excellent performance, but incurs:
//! - **Pointer indirection**: Every buffer access dereferences `buffer_ptr`
//! - **Allocation latency**: Initial `alloc()` call during construction
//! - **Cache unpredictability**: Buffer may land anywhere in memory
//!
//! `StackRing<T, N>` eliminates these by embedding the buffer directly, making
//! `buffer[idx]` a simple base+offset calculation the compiler can constant-fold.
//!
//! # Usage
//!
//! ```ignore
//! use ringmpsc_rs::StackRing;
//!
//! // 4K slots, stack-allocated
//! let ring: StackRing<u64, 4096> = StackRing::new();
//!
//! // Producer (unsafe due to raw pointer API)
//! unsafe {
//!     if let Some((ptr, len)) = ring.reserve(10) {
//!         for i in 0..len {
//!             ptr.add(i).write(i as u64);
//!         }
//!         ring.commit(len);
//!     }
//! }
//!
//! // Consumer
//! unsafe {
//!     ring.consume_batch(|value| {
//!         println!("Got: {}", value);
//!     });
//! }
//! ```
//!
//! # Size Constraints
//!
//! `StackRing` lives on the stack (or in a `Box` if you need heap). Be mindful of sizes:
//! - `StackRing<u64, 4096>` ≈ 33KB (safe on all platforms)
//! - `StackRing<u64, 16384>` ≈ 131KB (safe on Linux/macOS, careful on Windows)
//! - `StackRing<u64, 65536>` ≈ 524KB (may overflow default thread stacks)
//!
//! For larger buffers, use the heap-based [`Ring<T>`] or `Box<StackRing<T, N>>`.

use crate::invariants::{
    assert_head_not_past_tail, debug_assert_bounded_count, debug_assert_drained,
    debug_assert_initialized_read, debug_assert_monotonic, debug_assert_no_wrap,
    debug_assert_shadow_matches, debug_assert_slot_in_bounds,
};

use crate::ring::ConsumedHead;
use crate::sync::{AtomicBool, AtomicU64, SlotTracker};
use std::cell::UnsafeCell;
use std::mem::MaybeUninit;
use std::sync::atomic::Ordering;

// =============================================================================
// CACHE LINE ALIGNMENT
// =============================================================================

/// Wrapper type that ensures 128-byte alignment to prevent prefetcher-induced
/// false sharing on Intel/AMD CPUs (which may prefetch adjacent cache lines).
#[repr(C)]
#[repr(align(128))]
struct CacheAligned<T> {
    value: T,
}

impl<T> CacheAligned<T> {
    const fn new(value: T) -> Self {
        Self { value }
    }
}

impl<T> std::ops::Deref for CacheAligned<T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.value
    }
}

impl<T> std::ops::DerefMut for CacheAligned<T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.value
    }
}

// =============================================================================
// STACK RING BUFFER
// =============================================================================

/// A stack-allocated SPSC ring buffer with compile-time capacity.
///
/// Unlike [`Ring<T>`] which uses a heap-allocated buffer via `buffer_ptr`,
/// `StackRing` embeds the buffer directly, making `buffer[idx]` a simple
/// base+offset calculation that the compiler can constant-fold.
///
/// # Type Parameters
///
/// - `T`: The element type
/// - `N`: The buffer capacity (must be a power of 2)
///
/// # Memory Layout
///
/// `tail`, `head` and `buffer` are each 128-byte aligned (`CacheAligned`), so
/// `tail` and `head` fill a 128-byte block each, and the plain fields after
/// them share the next block:
///
/// ```text
/// ┌────────────────────────────────────────────────────────────────────┐
/// │ Bytes 0..128: producer hot                                         │
/// │   tail: AtomicU64          ← Producer writes, Consumer reads       │
/// ├────────────────────────────────────────────────────────────────────┤
/// │ Bytes 128..256: producer side                                      │
/// │   cached_head: u64         ← Producer-local cache                  │
/// │   tail_shadow: u64         ← Producer's copy of tail (INV-SEQ-05)  │
/// │   closed: AtomicBool       ← Producer reads on every reserve       │
/// ├────────────────────────────────────────────────────────────────────┤
/// │ Bytes 256..384: consumer hot                                       │
/// │   head: AtomicU64          ← Consumer writes, Producer reads       │
/// ├────────────────────────────────────────────────────────────────────┤
/// │ Bytes 384..512: consumer side                                      │
/// │   cached_tail: u64         ← Consumer-local cache                  │
/// │   head_shadow: u64         ← Consumer's copy of head (INV-SEQ-05)  │
/// ├────────────────────────────────────────────────────────────────────┤
/// │ Bytes 512..: data buffer (inline, no pointer indirection)          │
/// │   [UnsafeCell<MaybeUninit<T>>; N]                                  │
/// └────────────────────────────────────────────────────────────────────┘
/// ```
///
/// # Consumer contract
///
/// The consumer methods (`peek`, `advance`, `consume_batch`,
/// `consume_batch_owned`, `consume_up_to`) take `&self` and are `unsafe`.
/// Every call to them on one ring must be ordered by happens-before with
/// every other such call on it (INV-SW-02): make them all from one thread,
/// or hand the consumer role to another thread through a Release/Acquire
/// synchronization, as `StackChannel::consumer` does. Not overlapping in
/// time is not enough: without that ordering a call can load a stale `head`
/// and store it after a newer one, moving `head` backwards so the same items
/// are read and dropped twice. For a ring owned by a `StackChannel`, make no
/// such call outside its `StackConsumer` while one exists.
///
/// # Producer contract
///
/// The producer methods (`reserve`, `commit`) take `&self` and are `unsafe`.
/// This is the one statement of their rules; every other producer-side
/// Safety section in the crate points here.
///
/// 1. **Ordering (INV-SW-01).** Every producer call on one ring must be
///    ordered by happens-before with every other: make them all from one
///    thread, or hand the producer role to another thread through a
///    Release/Acquire synchronization. Calls that merely don't overlap in
///    time are not enough: `cached_head` is a plain cell and `tail` is read
///    `Relaxed`, so two unordered writers race on them and fill the same
///    slots. For a ring owned by a `StackChannel`, make no call except through
///    its `StackProducer` while one exists for the ring, and order calls made
///    after that producer is dropped with its last use.
/// 2. **Open reservation.** A `reserve` that returns `Some((ptr, len))` opens
///    a reservation of those `len` slots. It replaces any reservation that was
///    already open, which is abandoned: `tail` hasn't moved, so both start at
///    `tail`. A `reserve` that returns `None` opens nothing and changes
///    nothing, so retrying it is always fine, and so is abandoning a
///    reservation by never committing it.
/// 3. **Commit (INV-INIT-01).** Call `commit(n)` only while a reservation is
///    open, with `n <= len`, after writing the first `n` of its slots. That
///    closes it. With no open reservation (before any `reserve`, or a second
///    `commit` after one `reserve`), don't call `commit`: it would publish
///    slots nobody wrote.
/// 4. **Pointer.** Use `ptr` only while its reservation is open: not after
///    its `commit`, which hands the slots to the consumer, and not after a
///    later successful `reserve` abandons it.
///
/// A `StackProducer::push` that returns `true`, or a `send` that sends at
/// least one item, counts as a successful `reserve` followed by its `commit`,
/// so it closes any reservation that was open. A `push` that returns `false`,
/// or a `send` that returns 0, is a `reserve` that returned `None` and
/// changes nothing (rule 2).
#[repr(C)]
pub struct StackRing<T, const N: usize> {
    // === PRODUCER === `tail` fills bytes 0..128; `cached_head`,
    // `tail_shadow` and `closed` share bytes 128..256.
    /// Tail sequence number (written by producer, read by consumer)
    tail: CacheAligned<AtomicU64>,
    /// Producer's cached view of head (avoids cross-core reads)
    cached_head: crate::sync::UnsafeCell<u64>,
    /// The producer's copy of `tail`, which it reads instead of the atomic
    /// (INV-SEQ-05). Only the producer reads or writes it (INV-SW-01).
    tail_shadow: crate::sync::UnsafeCell<u64>,
    /// Whether the ring is closed. Read by the producer on every `reserve`,
    /// so it shares the producer's block, not the consumer's (#48).
    closed: AtomicBool,

    // === CONSUMER === `head` fills bytes 256..384; `cached_tail` and
    // `head_shadow` are in bytes 384..512.
    /// Head sequence number (written by consumer, read by producer)
    head: CacheAligned<AtomicU64>,
    /// Consumer's cached view of tail (avoids cross-core reads)
    cached_tail: crate::sync::UnsafeCell<u64>,
    /// The consumer's copy of `head`, which it reads instead of the atomic
    /// (INV-SEQ-05). Only the consumer reads or writes it (INV-SW-02).
    head_shadow: crate::sync::UnsafeCell<u64>,

    // === DATA BUFFER === from byte 512 (inline, no heap allocation)
    /// The ring buffer storage, embedded directly in the struct.
    /// Uses `UnsafeCell<MaybeUninit<T>>` for interior mutability without
    /// requiring `T: Default`. Aligned to 128 bytes so it starts on its own
    /// cache line, apart from `cached_tail`, and so vector loads and stores
    /// over the slots don't straddle cache lines (#60, #48).
    buffer: CacheAligned<[UnsafeCell<MaybeUninit<T>>; N]>,

    /// Lets loom see the buffer accesses; zero-sized without the `loom`
    /// feature (`sync.rs`).
    slots: SlotTracker,
}

// Safety: StackRing is Send + Sync as long as T is Send.
// The atomic operations ensure proper synchronization between producer and consumer.
// The SPSC design ensures only one thread writes to producer fields, one to consumer fields.
unsafe impl<T: Send, const N: usize> Send for StackRing<T, N> {}
unsafe impl<T: Send, const N: usize> Sync for StackRing<T, N> {}

impl<T, const N: usize> StackRing<T, N> {
    /// The mask for wrapping indices: `N - 1` (works because N is power of 2)
    const MASK: usize = N - 1;

    /// Compile-time assertion that `N` is a usable capacity.
    ///
    /// This is an associated const rather than a `const fn` call because an
    /// associated const is evaluated when `StackRing<T, N>` is monomorphized,
    /// not when `new()` executes. A bad `N` therefore fails the build at every
    /// call site; a `const fn` assert only fires at compile time when the call
    /// happens to sit in a const context, and panics at runtime otherwise.
    const ASSERT_CAPACITY: () = {
        assert!(N > 0, "StackRing capacity must be > 0");
        assert!(
            N.is_power_of_two(),
            "StackRing capacity must be a power of 2"
        );
    };

    /// Creates a new stack-allocated ring buffer.
    ///
    /// # Compile-time requirements
    ///
    /// `N` must be a non-zero power of 2, otherwise the build fails.
    ///
    /// # Example
    ///
    /// ```ignore
    /// use ringmpsc_rs::StackRing;
    ///
    /// // 4K slots - fits in L1 cache
    /// let ring: StackRing<u64, 4096> = StackRing::new();
    /// ```
    #[cfg(not(feature = "loom"))]
    pub const fn new() -> Self {
        // Force evaluation of the compile-time capacity assertion.
        let () = Self::ASSERT_CAPACITY;

        Self {
            tail: CacheAligned::new(AtomicU64::new(0)),
            cached_head: crate::sync::UnsafeCell::new(0),
            tail_shadow: crate::sync::UnsafeCell::new(0),
            closed: AtomicBool::new(false),
            head: CacheAligned::new(AtomicU64::new(0)),
            cached_tail: crate::sync::UnsafeCell::new(0),
            head_shadow: crate::sync::UnsafeCell::new(0),
            // SAFETY: an array of `MaybeUninit<T>` needs no initialization, and
            // no slot is read before the producer writes and publishes it
            // (INV-INIT-01). The standard way to const-initialize such an array.
            buffer: CacheAligned::new(unsafe { MaybeUninit::uninit().assume_init() }),
            slots: SlotTracker::new(N),
        }
    }

    /// Creates a new stack-allocated ring buffer. Not `const` under the
    /// `loom` feature: loom's atomics have no `const` constructor.
    #[cfg(feature = "loom")]
    pub fn new() -> Self {
        // Force evaluation of the compile-time capacity assertion.
        let () = Self::ASSERT_CAPACITY;

        Self {
            tail: CacheAligned::new(AtomicU64::new(0)),
            cached_head: crate::sync::UnsafeCell::new(0),
            tail_shadow: crate::sync::UnsafeCell::new(0),
            closed: AtomicBool::new(false),
            head: CacheAligned::new(AtomicU64::new(0)),
            cached_tail: crate::sync::UnsafeCell::new(0),
            head_shadow: crate::sync::UnsafeCell::new(0),
            // SAFETY: an array of `MaybeUninit<T>` needs no initialization, and
            // no slot is read before the producer writes and publishes it
            // (INV-INIT-01). The standard way to const-initialize such an array.
            buffer: CacheAligned::new(unsafe { MaybeUninit::uninit().assume_init() }),
            slots: SlotTracker::new(N),
        }
    }

    /// Raw pointer to slot `idx`, with provenance over the whole buffer.
    ///
    /// Forms no reference at all: `&raw const self.buffer` takes the buffer's
    /// address without borrowing it, and `UnsafeCell::raw_get` reaches the
    /// slot's contents without borrowing the cell.
    /// - `(*ptr).get()` would create a reference to the one slot, and a
    ///   pointer derived from it may not reach the slots after it (Stacked
    ///   Borrows). `reserve` and `peek` hand out one pointer for a window of
    ///   several slots, so that is undefined behavior.
    /// - `self.buffer.as_ptr()` would borrow the whole array as a slice on
    ///   every call, so Miri retags all `N` slots per access (once per item in
    ///   the consume loops). See `Ring::base` for why `Ring` avoids the same.
    ///
    /// # Safety
    ///
    /// `idx` must be less than `N`. The caller must additionally hold the SPSC
    /// protocol's claim to slot `idx` (producer: `[tail, head + N)`, consumer:
    /// `[head, tail)`) before reading or writing through the result, and must
    /// read only slots the producer has written and published (INV-INIT-01).
    #[inline]
    unsafe fn slot_ptr(&self, idx: usize) -> *mut T {
        debug_assert_slot_in_bounds!(idx, N);
        let buffer = (&raw const self.buffer.value).cast::<UnsafeCell<MaybeUninit<T>>>();
        // Safety: `idx < N` per the precondition, so `add` stays inside the
        // `N`-element buffer array (INV-MEM-02: indices are masked by N - 1).
        unsafe { UnsafeCell::raw_get(buffer.add(idx)).cast::<T>() }
    }

    // =========================================================================
    // STATUS
    // =========================================================================

    /// Returns the ring buffer capacity.
    #[inline]
    pub const fn capacity(&self) -> usize {
        N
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
        crate::ring::occupancy_snapshot(&self.head, &self.tail)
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
        self.len() >= N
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

    /// Closes the ring, preventing further writes.
    pub fn close(&self) {
        self.closed.store(true, Ordering::Release);
    }

    // =========================================================================
    // PRODUCER API
    // =========================================================================

    /// Reserve space for writing up to `n` elements.
    ///
    /// Returns `Some((ptr, len))` where:
    /// - `ptr` is a pointer to the first reserved slot
    /// - `len` is the actual number of contiguous slots reserved (may be < n due to wrap)
    ///
    /// Returns `None` if:
    /// - The ring is full
    /// - `n` is 0 or greater than capacity
    /// - The ring is closed
    ///
    /// # Safety
    ///
    /// The caller must follow the [producer contract](StackRing#producer-contract). A `Some` result opens
    /// a reservation (rule 2); `ptr` may be used only while it is open (rule 4).
    ///
    /// # Example
    ///
    /// ```ignore
    /// unsafe {
    ///     if let Some((ptr, len)) = ring.reserve(10) {
    ///         for i in 0..len {
    ///             ptr.add(i).write(i as u64);
    ///         }
    ///         ring.commit(len);
    ///     }
    /// }
    /// ```
    #[inline]
    pub unsafe fn reserve(&self, n: usize) -> Option<(*mut T, usize)> {
        // SAFETY: forwarded from this function's own contract (INV-SW-01).
        unsafe { self.reserve_impl(n, false) }
    }

    /// Reserve up to `n` slots: as many as are free, at most `n` and `N`.
    /// Returns `None` only if no slot is free, `n` is 0, or the ring is
    /// closed. The window may also stop at the end of the buffer
    /// (INV-RES-01). Batch `send` uses this, so a batch larger than the free
    /// space sends what fits (#50).
    ///
    /// # Safety
    ///
    /// Same as [`reserve`](Self::reserve): the caller must follow the
    /// [producer contract](StackRing#producer-contract).
    #[inline]
    pub(crate) unsafe fn reserve_up_to(&self, n: usize) -> Option<(*mut T, usize)> {
        // SAFETY: forwarded from this function's own contract (INV-SW-01).
        unsafe { self.reserve_impl(n, true) }
    }

    /// The producer's copy of `tail` (INV-SEQ-05).
    ///
    /// # Safety
    ///
    /// The caller follows the [producer contract](StackRing#producer-contract).
    #[inline]
    unsafe fn producer_tail(&self) -> u64 {
        // Safety: only the producer reads or writes its copy, and the caller
        // is the producer (INV-SW-01, INV-SEQ-05).
        let tail = self.tail_shadow.with(|p| unsafe { *p });
        debug_assert_shadow_matches!("tail", tail, self.tail.load(Ordering::Relaxed));
        tail
    }

    /// The consumer's copy of `head` (INV-SEQ-05).
    ///
    /// # Safety
    ///
    /// The caller follows the [consumer contract](StackRing#consumer-contract).
    #[inline]
    unsafe fn consumer_head(&self) -> u64 {
        // Safety: only the consumer reads or writes its copy, and the caller
        // is the consumer (INV-SW-02, INV-SEQ-05).
        let head = self.head_shadow.with(|p| unsafe { *p });
        debug_assert_shadow_matches!("head", head, self.head.load(Ordering::Relaxed));
        head
    }

    /// The ring's own cursors, caches and private copies, read from the
    /// fields themselves, for the Quint model-based tests
    /// (`tests/quint_mbt.rs`, #82). Not part of the public API.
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
    pub unsafe fn mbt_state(&self) -> crate::RingMbtState {
        // Safety: no producer or consumer call is running (this function's
        // contract), so nothing else accesses the four cells (INV-SW-01,
        // INV-SW-02).
        let read = |cell: &crate::sync::UnsafeCell<u64>| cell.with(|p| unsafe { *p });
        crate::RingMbtState {
            head: self.head.load(Ordering::Acquire),
            tail: self.tail.load(Ordering::Acquire),
            cached_head: read(&self.cached_head),
            cached_tail: read(&self.cached_tail),
            producer_tail: read(&self.tail_shadow),
            consumer_head: read(&self.head_shadow),
        }
    }

    /// [`reserve_up_to`](Self::reserve_up_to), which batch `send` uses,
    /// exposed only to the Quint model-based tests (`tests/quint_mbt.rs`) so
    /// they drive the real partial path. Not part of the public API.
    ///
    /// # Safety
    ///
    /// Same as [`reserve`](Self::reserve): the caller must follow the
    /// [producer contract](StackRing#producer-contract) (INV-SW-01).
    #[cfg(feature = "quint-mbt")]
    #[doc(hidden)]
    #[inline]
    pub unsafe fn mbt_reserve_up_to(&self, n: usize) -> Option<(*mut T, usize)> {
        // Safety: forwarded from this function's own contract (INV-SW-01).
        unsafe { self.reserve_up_to(n) }
    }

    /// The body of `reserve` (`partial = false`: all `n` slots or `None`)
    /// and `reserve_up_to` (`partial = true`: up to `n`).
    /// `window::reserve_window` makes the whole decision, by the cached head
    /// and then, if that doesn't show enough space, by a fresh one. This
    /// function only supplies the two views.
    ///
    /// # Safety
    ///
    /// Same as [`reserve`](Self::reserve).
    #[inline]
    unsafe fn reserve_impl(&self, n: usize, partial: bool) -> Option<(*mut T, usize)> {
        let want = crate::window::request_len(n, partial, N);
        if want == 0 || self.is_closed() {
            return None;
        }

        // Safety: the caller is the producer (this function's
        // contract, INV-SW-01): it alone reads and writes its copy of
        // tail (INV-SEQ-05).
        let tail = unsafe { self.producer_tail() };

        // Fast path: check cached head
        // SAFETY: cached_head is only written by the producer (this code path)
        // (INV-SW-01).
        let cached_head = self.cached_head.with(|p| *p);
        // INV-SEQ-04: the premises that make a stale cached_head safe to use
        // [lean: reserve_window_disjoint].
        crate::invariants::debug_assert_cached_head_bound!(tail, cached_head, N);
        crate::invariants::debug_assert_cached_head_lags!(cached_head, self.head.load(Ordering::Relaxed));
        // Not `partial` here: if the cached head can't cover all of `want`,
        // refresh it before settling for less.
        if let Some((idx, len)) = crate::window::reserve_window(tail, cached_head, want, false, N) {
            return Some(self.make_reservation(idx, len));
        }

        // Slow path: refresh cache from consumer's head
        let head = self.head.load(Ordering::Acquire);
        // Safety: only the producer writes cached_head (INV-SW-01).
        self.cached_head.with_mut(|p| *p = head);

        let (idx, len) = crate::window::reserve_window(tail, head, want, partial, N)?;

        Some(self.make_reservation(idx, len))
    }

    /// Internal: pointer and length of the reservation `(idx, len)`.
    ///
    /// # Safety
    ///
    /// Only the ring's producer may call this, with no reservation
    /// outstanding (INV-SW-01). `(idx, len)` must come from
    /// `window::reserve_window` for the current `tail` and a view of `head`
    /// with `view ≤ head` and `tail - view ≤ N` (INV-SEQ-01, INV-SEQ-04).
    #[inline]
    unsafe fn make_reservation(&self, idx: usize, len: usize) -> (*mut T, usize) {
        // [idx, idx+len) is within the buffer and disjoint from the consumer's
        // [head, tail) (INV-MEM-02, INV-SEQ-01, and INV-ORD-03 with INV-SEQ-03
        // for `head ≤ tail` without wrap), whether the window was decided by
        // the refreshed head or by the cached one, which may lag:
        // `cached_head ≤ head` and `tail - cached_head ≤ N` (INV-SEQ-04).
        // [lean: reserve_window_spec, reserve_window_disjoint]
        self.slots.touch(idx, len);

        // Safety: idx < N (INV-MEM-02) [lean: reserve_window_spec].
        let ptr = self.slot_ptr(idx);
        (ptr, len)
    }

    /// Commit `n` elements that were written after a successful `reserve()`.
    ///
    /// Committing publishes `[tail, tail + n)` to the consumer, which then
    /// reads those slots as initialized `T`s. Nothing here can check that
    /// they were written, so this is `unsafe`, like `reserve` (#15).
    ///
    /// # Safety
    ///
    /// The caller must follow the [producer contract](StackRing#producer-contract): a reservation must be
    /// open, `n` must be at most its length, and its first `n` slots must be
    /// written (rule 3).
    ///
    /// Calling it without `unsafe` does not compile:
    ///
    /// ```compile_fail,E0133
    /// use ringmpsc_rs::StackRing;
    ///
    /// let ring = StackRing::<u64, 4>::new();
    /// ring.commit(1); // ERROR: call to unsafe function
    /// ```
    #[inline]
    pub unsafe fn commit(&self, n: usize) {
        if n == 0 {
            // Nothing to publish: no tail store, as in `Reservation::commit`.
            // `debug_assert_no_wrap!` would also take an unmoved tail for a
            // wrap (#82).
            return;
        }
        // Safety: the caller is the producer (this function's
        // contract, INV-SW-01): it alone reads and writes its copy of
        // tail (INV-SEQ-05).
        let tail = unsafe { self.producer_tail() };
        let new_tail = crate::window::advance_seq(tail, n);
        let head = self.head.load(Ordering::Relaxed);

        // INV-SEQ-01: Bounded Count - items in ring never exceed capacity.
        // Proved for `n` up to the open reservation's length [lean: commit_bound].
        debug_assert_bounded_count!(crate::window::occupancy(new_tail, head), N);

        // INV-SEQ-02: Monotonic Progress - tail only increases
        debug_assert_monotonic!("tail", tail, new_tail);

        // INV-SEQ-03: No wrap-around (detects bugs, not real overflow)
        debug_assert_no_wrap!("tail", tail, new_tail);

        // INV-SEQ-05: the copy first, then the atomic the consumer reads.
        // Safety: only the producer writes its copy of tail, and the caller
        // is the producer (INV-SW-01).
        self.tail_shadow.with_mut(|p| unsafe { *p = new_tail });
        self.tail.store(new_tail, Ordering::Release);
    }

    // =========================================================================
    // CONSUMER API
    // =========================================================================

    /// Peek at available data for reading.
    ///
    /// Returns `Some((ptr, len))` where:
    /// - `ptr` is a pointer to the first readable slot
    /// - `len` is the number of contiguous readable slots (may be < total available due to wrap)
    ///
    /// Returns `None` if the ring is empty.
    ///
    /// # Safety
    ///
    /// The caller must:
    /// - Follow the [consumer contract](StackRing#consumer-contract)
    /// - Only read from the returned pointer, and only its first `len` slots
    /// - Not read through it after a later `advance` or `consume_*` call, which
    ///   hands the slots back to the producer
    /// - Call `advance(n)` after processing `n` items
    #[inline]
    pub unsafe fn peek(&self) -> Option<(*const T, usize)> {
        // Safety: the caller is the consumer (this function's
        // contract, INV-SW-02): it alone reads and writes its copy of
        // head (INV-SEQ-05).
        let head = unsafe { self.consumer_head() };

        // Fast path: check cached tail
        // Safety: only the consumer reads or writes cached_tail (INV-SW-02).
        let mut cached_tail = self.cached_tail.with(|p| *p);

        // `cached_tail` can trail `head` (`consume_batch*`, `consume_up_to`
        // and `advance` move `head` without refreshing it), so compare rather
        // than subtract: the wrapped difference would hand out unwritten
        // slots (#17).
        if cached_tail <= head {
            // Slow path: refresh cache from producer's tail
            cached_tail = self.tail.load(Ordering::Acquire);
            // Safety: only the consumer writes cached_tail (INV-SW-02).
            self.cached_tail.with_mut(|p| *p = cached_tail);
        }
        // `read_window` returns None when `cached_tail <= head`. Otherwise
        // head < cached_tail <= tail, and the window lies in [head, cached_tail)
        // and within the buffer (INV-MEM-02, INV-INIT-01) [lean: read_window_spec].
        let (idx, contiguous) = crate::window::read_window(head, cached_tail, N)?;
        self.slots.touch(idx, contiguous);

        // Safety: idx is masked by N - 1, so idx < N (INV-MEM-02).
        let ptr = self.slot_ptr(idx).cast_const();
        Some((ptr, contiguous))
    }

    /// Advance the head pointer after reading `n` items.
    ///
    /// Normally `n` is the number of items read (and optionally dropped)
    /// from the slots returned by the preceding `peek()` call. Advancing past
    /// items without reading them skips them without dropping them (a leak,
    /// not UB).
    ///
    /// # Panics
    ///
    /// If `n` is more than the number of published items, in every build
    /// profile. Moving head past tail would make the next consume read
    /// unwritten slots.
    ///
    /// # Safety
    ///
    /// The caller must:
    /// - Follow the [consumer contract](StackRing#consumer-contract) (INV-SW-02)
    /// - Not read through any pointer into the `n` advanced slots after this
    ///   call: the Release store of `head` hands them to the producer, which
    ///   may overwrite them
    ///
    /// Calling it without `unsafe` does not compile:
    ///
    /// ```compile_fail,E0133
    /// use ringmpsc_rs::StackRing;
    ///
    /// let ring = StackRing::<u64, 4>::new();
    /// ring.advance(0); // ERROR: call to unsafe function
    /// ```
    #[inline]
    pub unsafe fn advance(&self, n: usize) {
        // Safety: the caller is the consumer (this function's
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
        // Safety: only the consumer writes its copy of head, and the caller
        // is the consumer (INV-SW-02).
        self.head_shadow.with_mut(|p| unsafe { *p = new_head });
        self.head.store(new_head, Ordering::Release);
    }

    /// Process ALL available items with a single head update.
    ///
    /// This is the key optimization from the LMAX Disruptor pattern: amortizes
    /// atomic operations by processing the entire batch before updating the
    /// head pointer once.
    ///
    /// # Safety
    ///
    /// - The caller must follow the [consumer contract](StackRing#consumer-contract)
    /// - Items are moved out of the buffer and dropped after the handler returns
    ///
    /// # Example
    ///
    /// ```ignore
    /// let mut sum = 0u64;
    /// unsafe {
    ///     ring.consume_batch(|value| {
    ///         sum += value;
    ///     });
    /// }
    /// ```
    #[inline]
    pub unsafe fn consume_batch<F>(&self, mut handler: F) -> usize
    where
        F: FnMut(&T),
    {
        // Safety: the caller is the consumer (this function's
        // contract, INV-SW-02): it alone reads and writes its copy of
        // head (INV-SEQ-05).
        let head = unsafe { self.consumer_head() };
        let tail = self.tail.load(Ordering::Acquire);

        let avail = crate::window::occupancy(tail, head);
        if avail == 0 {
            return 0;
        }

        // Safety: the caller follows the consumer contract, and `[head, tail)`
        // was published by the producer: the Acquire load of `tail` above
        // synchronizes with its Release store (INV-INIT-01).
        unsafe { self.drain(head, tail, |item| handler(&item)) };
        avail
    }

    /// Process ALL available items, transferring ownership to the handler.
    ///
    /// Similar to [`consume_batch`], but the handler receives ownership of each item.
    ///
    /// # Safety
    ///
    /// - The caller must follow the [consumer contract](StackRing#consumer-contract)
    /// - The handler receives ownership and is responsible for dropping the item
    #[inline]
    pub unsafe fn consume_batch_owned<F>(&self, mut handler: F) -> usize
    where
        F: FnMut(T),
    {
        // Safety: the caller is the consumer (this function's
        // contract, INV-SW-02): it alone reads and writes its copy of
        // head (INV-SEQ-05).
        let head = unsafe { self.consumer_head() };
        let tail = self.tail.load(Ordering::Acquire);

        let avail = crate::window::occupancy(tail, head);
        if avail == 0 {
            return 0;
        }

        // Safety: the caller follows the consumer contract, and `[head, tail)`
        // was published by the producer: the Acquire load of `tail` above
        // synchronizes with its Release store (INV-INIT-01).
        unsafe { self.drain(head, tail, &mut handler) };
        avail
    }

    /// Process up to `max` items with a single head update.
    ///
    /// Useful for real-world processing to limit batch size and avoid long pauses.
    ///
    /// # Safety
    ///
    /// The caller must follow the [consumer contract](StackRing#consumer-contract).
    #[inline]
    pub unsafe fn consume_up_to<F>(&self, max: usize, mut handler: F) -> usize
    where
        F: FnMut(&T),
    {
        // Safety: the caller is the consumer (this function's
        // contract, INV-SW-02): it alone reads and writes its copy of
        // head (INV-SEQ-05).
        let head = unsafe { self.consumer_head() };
        let tail = self.tail.load(Ordering::Acquire);

        let avail = crate::window::occupancy(tail, head);
        if avail == 0 {
            return 0;
        }

        let to_consume = crate::window::consume_count(avail, max);
        let end = crate::window::advance_seq(head, to_consume);
        // Safety: the caller follows the consumer contract, and `[head, end)`
        // lies in `[head, tail)` [lean: consume_end_le_tail], which the producer
        // published: the Acquire load of `tail` above synchronizes with its
        // Release store (INV-INIT-01).
        unsafe { self.drain(head, end, |item| handler(&item)) };
        to_consume
    }

    /// Moves the items in `[head, end)` out of the ring, in order, hands each
    /// to `handler`, and publishes `head = end` with one Release store.
    ///
    /// As [`Ring`](crate::Ring)'s drain: the range is at most two contiguous
    /// runs (to the end of the buffer, then from slot 0), each a counted loop
    /// with no per-item masking, so the compiler can vectorize the copy (#60).
    /// A [`ConsumedHead`] guard publishes `head` past every item moved out even
    /// if `handler` or `T::drop` panics (INV-DROP-03).
    ///
    /// # Safety
    ///
    /// The caller follows the [consumer contract](StackRing#consumer-contract),
    /// `head` is the ring's current `head`, and `[head, end)` lies within
    /// `[head, tail)` for a `tail` this thread loaded with Acquire, so every
    /// slot in it holds an item the producer published (INV-INIT-01).
    /// `head <= end` must hold as plain `u64` values, which INV-SEQ-03
    /// guarantees (see `Ring::drain_shared`).
    #[inline]
    unsafe fn drain<F>(&self, head: u64, end: u64, mut handler: F)
    where
        F: FnMut(T),
    {
        // Safety: the caller is the consumer, and no other consumer call on
        // this ring runs until `consumed` drops (consumer contract, INV-SW-02).
        let mut consumed = unsafe { ConsumedHead::new(&self.head, &self.head_shadow, head, None) };

        // At most two iterations: `read_window` returns the run from
        // `consumed.pos()` to `end` or to the end of the buffer, whichever
        // comes first, and `None` once `consumed.pos() == end`.
        while let Some((idx, len)) = crate::window::read_window(consumed.pos(), end, N) {
            self.slots.touch(idx, len);
            // Safety: `idx + len <= N` [lean: read_window_spec], so `idx < N`
            // (INV-MEM-02); this thread is the consumer and `[head, end)` is
            // published, per the caller (INV-INIT-01).
            let run = unsafe { self.slot_ptr(idx) };
            for k in 0..len {
                // INV-INIT-01: Verify we're reading from initialized range
                debug_assert_initialized_read!(consumed.pos(), head, end);
                // Safety: `idx + k < idx + len <= N`, so `run.add(k)` stays in
                // the buffer (INV-MEM-02) [lean: read_window_spec]; the slot's
                // sequence number is in `[head, end)`, written and published
                // by the producer (INV-INIT-01). Reading moves the item out;
                // `consumed` advances past it before any user code runs, so
                // it is never read or dropped again, even on unwind
                // (INV-DROP-03).
                let item = unsafe { run.add(k).read() };
                consumed.advance();
                handler(item);
            }
        }
        // INV-SEQ-03: every item in `[head, end)` was moved out.
        debug_assert_drained!(consumed.pos(), end);

        // Dropping `consumed` stores `head = end` (Release).
    }
}

impl<T, const N: usize> Default for StackRing<T, N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T, const N: usize> Drop for StackRing<T, N> {
    fn drop(&mut self) {
        // Drop any items that haven't been consumed
        // Loads, not `get_mut`: loom's atomics have no `get_mut`. `&mut self`
        // already orders them after every other access.
        let head = self.head.load(Ordering::Relaxed);
        let tail = self.tail.load(Ordering::Relaxed);

        let count = crate::window::occupancy(tail, head);
        let mut pos = head;
        while pos != tail {
            let idx = crate::window::slot_index(pos, Self::MASK);
            // Safety: idx bounded by MASK (INV-MEM-02) [lean: slot_index_spec]; slot in [head, tail)
            // is initialized (INV-INIT-01, INV-DROP-01)
            crate::invariants::debug_assert_drop_bounds!(count, N, idx);
            unsafe {
                let slot = self.buffer[idx].get_mut();
                slot.assume_init_drop();
            }
            pos = crate::window::advance_seq(pos, 1);
        }
    }
}

// =============================================================================
// TYPE ALIASES FOR COMMON CONFIGURATIONS
// =============================================================================

/// 4K slots - fits in L1 cache, ideal for low latency (~33KB for u64)
pub type StackRing4K<T> = StackRing<T, 4096>;

/// 8K slots - fits in L2 cache (~65KB for u64)
pub type StackRing8K<T> = StackRing<T, 8192>;

/// 16K slots - fits in L2 cache (~131KB for u64)
pub type StackRing16K<T> = StackRing<T, 16384>;

/// 64K slots - default capacity, matches heap Ring default (~524KB for u64)
pub type StackRing64K<T> = StackRing<T, 65536>;

// =============================================================================
// TESTS
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    /// The buffer starts on its own 128-byte block, and `closed` sits in the
    /// producer's block, away from the consumer's `cached_tail` (#48, #60).
    /// Also pins the offsets drawn in `StackRing`'s layout diagram.
    #[test]
    fn layout_keeps_buffer_aligned_and_closed_with_producer() {
        use std::mem::offset_of;

        fn check<T, const N: usize>() {
            assert_eq!(offset_of!(StackRing<T, N>, tail), 0);
            assert_eq!(offset_of!(StackRing<T, N>, cached_head), 128);
            assert_eq!(offset_of!(StackRing<T, N>, head), 256);
            assert_eq!(offset_of!(StackRing<T, N>, cached_tail), 384);
            assert_eq!(offset_of!(StackRing<T, N>, buffer), 512);

            let block = |offset: usize| offset / 128;
            let buffer = offset_of!(StackRing<T, N>, buffer);
            assert_eq!(buffer % 128, 0, "buffer is 128-byte aligned");
            assert_eq!(
                block(offset_of!(StackRing<T, N>, closed)),
                block(offset_of!(StackRing<T, N>, cached_head)),
                "closed shares the producer's block"
            );
            assert_ne!(
                block(offset_of!(StackRing<T, N>, cached_tail)),
                block(buffer),
                "the consumer's cached_tail does not share the buffer's first line"
            );
            assert!(offset_of!(StackRing<T, N>, closed) < offset_of!(StackRing<T, N>, head));
            assert_eq!(
                block(offset_of!(StackRing<T, N>, tail_shadow)),
                block(offset_of!(StackRing<T, N>, cached_head)),
                "the producer's copy of tail shares the producer's block (INV-SEQ-05)"
            );
            assert_eq!(
                block(offset_of!(StackRing<T, N>, head_shadow)),
                block(offset_of!(StackRing<T, N>, cached_tail)),
                "the consumer's copy of head shares the consumer's block (INV-SEQ-05)"
            );

            let ring = Box::new(StackRing::<T, N>::new());
            // Safety: `0 < N`, so slot 0 is in the buffer (INV-MEM-02); the
            // pointer is only compared, never dereferenced.
            let first = unsafe { ring.slot_ptr(0) };
            assert_eq!(first as usize % 128, 0, "slot 0 is 128-byte aligned in memory");
        }

        check::<u8, 16>();
        check::<u32, 64>();
        check::<u64, 4096>();
        check::<[u8; 3], 8>();
    }

    #[test]
    fn test_capacity_must_be_power_of_two() {
        // These should compile fine
        let _ring: StackRing<u64, 4> = StackRing::new();
        let _ring: StackRing<u64, 16> = StackRing::new();
        let _ring: StackRing<u64, 1024> = StackRing::new();
        let _ring: StackRing<u64, 4096> = StackRing::new();
    }

    #[test]
    fn test_basic_reserve_commit_consume() {
        let ring: StackRing<u64, 16> = StackRing::new();

        // Write 4 items
        // Safety: single thread, so this is the ring's only producer
        // (INV-SW-01) and consumer (INV-SW-02); every reserved slot is
        // written before it is committed (INV-INIT-01).
        unsafe {
            let (ptr, len) = ring.reserve(4).expect("reserve failed");
            assert_eq!(len, 4);
            for i in 0..len {
                ptr.add(i).write((i * 100) as u64);
            }
            ring.commit(len);
        }

        assert_eq!(ring.len(), 4);
        assert!(!ring.is_empty());
        assert!(!ring.is_full());

        // Consume and verify
        let mut values = Vec::new();
        // Safety: single thread, so this is the ring's only producer
        // (INV-SW-01) and consumer (INV-SW-02); every reserved slot is
        // written before it is committed (INV-INIT-01).
        unsafe {
            ring.consume_batch(|v| values.push(*v));
        }

        assert_eq!(values, vec![0, 100, 200, 300]);
        assert!(ring.is_empty());
    }

    #[test]
    fn test_wrap_around() {
        let ring: StackRing<u64, 8> = StackRing::new();

        // Fill to near capacity
        for i in 0..6 {
            // Safety: single thread, so this is the ring's only producer
            // (INV-SW-01) and consumer (INV-SW-02); every reserved slot is
            // written before it is committed (INV-INIT-01).
            unsafe {
                let (ptr, len) = ring.reserve(1).expect("ring has room");
                ptr.write(i);
                ring.commit(len);
            }
        }

        // Consume some
        let mut sum = 0u64;
        // Safety: single thread, so this is the ring's only producer
        // (INV-SW-01) and consumer (INV-SW-02); every reserved slot is
        // written before it is committed (INV-INIT-01).
        unsafe {
            ring.consume_up_to(4, |v| sum += v);
        }
        assert_eq!(sum, 6); // 0 + 1 + 2 + 3

        // Add more (should wrap around)
        for i in 10..14 {
            // Safety: single thread, so this is the ring's only producer
            // (INV-SW-01) and consumer (INV-SW-02); every reserved slot is
            // written before it is committed (INV-INIT-01).
            unsafe {
                let (ptr, len) = ring.reserve(1).expect("ring has room");
                ptr.write(i);
                ring.commit(len);
            }
        }

        // Consume all remaining
        let mut values = Vec::new();
        // Safety: single thread, so this is the ring's only producer
        // (INV-SW-01) and consumer (INV-SW-02); every reserved slot is
        // written before it is committed (INV-INIT-01).
        unsafe {
            ring.consume_batch(|v| values.push(*v));
        }
        assert_eq!(values, vec![4, 5, 10, 11, 12, 13]);
    }

    #[test]
    fn test_full_ring() {
        let ring: StackRing<u64, 8> = StackRing::new();

        // Fill completely
        for i in 0..8 {
            // Safety: single thread, so this is the ring's only producer
            // (INV-SW-01) and consumer (INV-SW-02); every reserved slot is
            // written before it is committed (INV-INIT-01).
            unsafe {
                let (ptr, len) = ring.reserve(1).expect("ring has room");
                ptr.write(i);
                ring.commit(len);
            }
        }

        assert!(ring.is_full());
        assert_eq!(ring.len(), 8);

        // Reserve should fail when full
        // Safety: single thread, so this is the ring's only producer
        // (INV-SW-01) and consumer (INV-SW-02); every reserved slot is
        // written before it is committed (INV-INIT-01).
        unsafe {
            assert!(ring.reserve(1).is_none());
        }
    }

    #[test]
    fn test_close() {
        let ring: StackRing<u64, 8> = StackRing::new();

        assert!(!ring.is_closed());
        ring.close();
        assert!(ring.is_closed());

        // Reserve should fail when closed
        // Safety: single thread, so this is the ring's only producer
        // (INV-SW-01) and consumer (INV-SW-02); every reserved slot is
        // written before it is committed (INV-INIT-01).
        unsafe {
            assert!(ring.reserve(1).is_none());
        }
    }

    #[test]
    fn test_contiguous_reservation() {
        let ring: StackRing<u64, 8> = StackRing::new();

        // Position at index 6
        for i in 0..6 {
            // Safety: single thread, so this is the ring's only producer
            // (INV-SW-01) and consumer (INV-SW-02); every reserved slot is
            // written before it is committed (INV-INIT-01).
            unsafe {
                let (ptr, len) = ring.reserve(1).expect("ring has room");
                ptr.write(i);
                ring.commit(len);
            }
        }
        // Safety: single thread, so this is the ring's only producer
        // (INV-SW-01) and consumer (INV-SW-02); every reserved slot is
        // written before it is committed (INV-INIT-01).
        unsafe {
            ring.consume_batch(|_| {});
        }

        // Now head and tail are at 6. Reserve 4 should return 2 (wrap).
        // Safety: single thread, so this is the ring's only producer
        // (INV-SW-01) and consumer (INV-SW-02); every reserved slot is
        // written before it is committed (INV-INIT-01).
        unsafe {
            let (ptr, len) = ring.reserve(4).expect("ring has room");
            assert_eq!(len, 2); // Only 2 contiguous slots before wrap
            ptr.write(100);
            ptr.add(1).write(101);
            ring.commit(len);
        }

        // Reserve remaining 2
        // Safety: single thread, so this is the ring's only producer
        // (INV-SW-01) and consumer (INV-SW-02); every reserved slot is
        // written before it is committed (INV-INIT-01).
        unsafe {
            let (ptr, len) = ring.reserve(2).expect("ring has room");
            assert_eq!(len, 2);
            ptr.write(102);
            ptr.add(1).write(103);
            ring.commit(len);
        }

        // Verify all values
        let mut values = Vec::new();
        // Safety: single thread, so this is the ring's only producer
        // (INV-SW-01) and consumer (INV-SW-02); every reserved slot is
        // written before it is committed (INV-INIT-01).
        unsafe {
            ring.consume_batch(|v| values.push(*v));
        }
        assert_eq!(values, vec![100, 101, 102, 103]);
    }

    #[test]
    fn test_drop_unconsumed_items() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        static DROP_COUNT: AtomicUsize = AtomicUsize::new(0);

        struct DropTracker(#[allow(dead_code)] u64);

        impl Drop for DropTracker {
            fn drop(&mut self) {
                DROP_COUNT.fetch_add(1, Ordering::SeqCst);
            }
        }

        DROP_COUNT.store(0, Ordering::SeqCst);

        {
            let ring: StackRing<DropTracker, 16> = StackRing::new();

            // Write 5 items
            for i in 0..5 {
                // Safety: single thread, so this is the ring's only producer
                // (INV-SW-01) and consumer (INV-SW-02); every reserved slot is
                // written before it is committed (INV-INIT-01).
                unsafe {
                    let (ptr, _) = ring.reserve(1).expect("ring has room");
                    std::ptr::write(ptr, DropTracker(i));
                    ring.commit(1);
                }
            }

            // Consume only 2
            // Safety: single thread, so this is the ring's only producer
            // (INV-SW-01) and consumer (INV-SW-02); every reserved slot is
            // written before it is committed (INV-INIT-01).
            unsafe {
                ring.consume_up_to(2, |_| {});
            }
            assert_eq!(DROP_COUNT.load(Ordering::SeqCst), 2);

            // Ring drops with 3 unconsumed items
        }

        // All 5 should be dropped now
        assert_eq!(DROP_COUNT.load(Ordering::SeqCst), 5);
    }

    #[test]
    fn test_peek_and_advance() {
        let ring: StackRing<u64, 8> = StackRing::new();

        // Write items
        for i in 0..4 {
            // Safety: single thread, so this is the only producer (INV-SW-01);
            // the one reserved slot is written before it is committed
            // (INV-INIT-01).
            unsafe {
                let (ptr, len) = ring.reserve(1).expect("ring has room");
                ptr.write(i * 10);
                ring.commit(len);
            }
        }

        // Peek should show items
        // Safety: single thread, so this is the only consumer (INV-SW-02); the
        // pointer is read only within the published range (INV-INIT-01).
        unsafe {
            let (ptr, len) = ring.peek().expect("ring has items");
            assert!(len >= 1);
            assert_eq!(*ptr, 0);
        }

        // Advance by 2
        // Safety: single thread, so this is the ring's only consumer (INV-SW-02).
        unsafe { ring.advance(2) };
        assert_eq!(ring.len(), 2);

        // Peek again
        // Safety: single thread, so this is the only consumer (INV-SW-02); the
        // pointer is read only within the published range (INV-INIT-01).
        unsafe {
            let (ptr, _) = ring.peek().expect("ring has items");
            assert_eq!(*ptr, 20);
        }
    }

    #[test]
    fn test_consume_batch_owned() {
        let ring: StackRing<String, 8> = StackRing::new();

        // Write strings
        for i in 0..3 {
            // Safety: single thread, so this is the ring's only producer
            // (INV-SW-01) and consumer (INV-SW-02); every reserved slot is
            // written before it is committed (INV-INIT-01).
            unsafe {
                let (ptr, _) = ring.reserve(1).expect("ring has room");
                std::ptr::write(ptr, format!("item_{}", i));
                ring.commit(1);
            }
        }

        // Consume with ownership transfer
        let mut collected = Vec::new();
        // Safety: single thread, so this is the ring's only producer
        // (INV-SW-01) and consumer (INV-SW-02); every reserved slot is
        // written before it is committed (INV-INIT-01).
        unsafe {
            ring.consume_batch_owned(|s| collected.push(s));
        }

        assert_eq!(collected, vec!["item_0", "item_1", "item_2"]);
        assert!(ring.is_empty());
    }
}
