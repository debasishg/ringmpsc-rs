#[cfg(debug_assertions)]
use crate::invariants::debug_assert_fifo_count;
use crate::allocator::{BufferAllocator, HeapAllocator};
use crate::{Config, Reservation, Ring};
use crate::registry::{ClaimError, Registry};
use crate::sync::{AtomicBool, AtomicUsize};
use std::sync::atomic::Ordering;
#[cfg(debug_assertions)]
use crate::sync::AtomicU64;
use std::cell::Cell;
use std::marker::PhantomData;
use std::ptr::NonNull;
use std::sync::Arc;
use thiserror::Error;

/// Error types for channel operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum ChannelError {
    /// Too many producers registered (exceeds `max_producers` config).
    #[error("too many producers registered (max: {max})")]
    TooManyProducers {
        /// The configured maximum number of producers.
        max: usize,
    },
    /// Channel is closed.
    #[error("channel is closed")]
    Closed,
    /// A [`Consumer`] for this channel already exists.
    #[error("channel already has a consumer")]
    ConsumerTaken,
}

/// Multi-Producer Single-Consumer channel using ring decomposition.
///
/// Each producer gets a dedicated SPSC ring, eliminating producer-producer contention.
///
/// The allocator parameter `A` controls how each ring's backing buffer is allocated.
/// The default [`HeapAllocator`] is a zero-sized type that produces identical
/// code to the non-generic version. The channel's own `Vec` and `Arc` always use
/// the global allocator — only the ring buffers (the hot data path) use `A`.
pub struct Channel<T, A: BufferAllocator = HeapAllocator> {
    inner: Arc<ChannelInner<T, A>>,
}

struct ChannelInner<T, A: BufferAllocator = HeapAllocator> {
    rings: Vec<Ring<T, A>>,
    /// Producer count and closed bit in one word (INV-CH-04). Its bit stops
    /// registrations; `closed` below is what `is_closed()` reports.
    registry: Registry<AtomicUsize>,
    /// Set by `close()` after every ring is closed, so `is_closed() == true`
    /// means no ring still accepts new writes (INV-CH-04).
    closed: AtomicBool,
    /// Set while a [`Consumer`] exists. At most one can, which is what makes
    /// the rings single-consumer.
    consumer_taken: AtomicBool,
    /// Ring that the next `consume_all_up_to*` call drains first. It moves
    /// one ring per call, so a busy low-id producer cannot starve the others
    /// when `max_total` runs out (#60). It lives here, not in [`Consumer`], so
    /// the rotation carries over when a consumer is dropped and taken again.
    /// Only the one consumer reads or writes it, and `consumer_taken`'s
    /// Release/Acquire orders each consumer after the last, so `Relaxed`
    /// suffices.
    next_start: AtomicUsize,
    config: Config,
    /// Per-producer consumption count for FIFO verification (debug only)
    #[cfg(debug_assertions)]
    consumed_counts: Vec<AtomicU64>,
}

impl<T> Channel<T, HeapAllocator> {
    /// Creates a new channel with the given configuration.
    ///
    /// Uses the default heap allocator. This is API-compatible with the
    /// pre-allocator version.
    #[must_use] 
    pub fn new(config: Config) -> Self {
        Self::new_in(config, HeapAllocator)
    }
}

#[cfg(feature = "numa")]
impl<T> Channel<T, crate::numa::NumaAllocator> {
    /// Creates a new channel with NUMA-aware ring allocation.
    ///
    /// Convenience constructor equivalent to:
    /// ```ignore
    /// Channel::new_in(config, NumaAllocator::new(policy))
    /// ```
    ///
    /// On Linux, each ring buffer's backing memory is bound to a NUMA node
    /// according to the given [`NumaPolicy`](crate::numa::NumaPolicy).
    /// On non-Linux platforms, falls back to heap allocation.
    #[must_use]
    pub fn new_numa(config: Config, policy: crate::numa::NumaPolicy) -> Self {
        Self::new_in(config, crate::numa::NumaAllocator::new(policy))
    }
}

impl<T, A: BufferAllocator + Clone> Channel<T, A> {
    /// Creates a new channel with the given configuration and allocator.
    ///
    /// The allocator is cloned for each ring buffer (one per `max_producers`).
    /// For the default [`HeapAllocator`] (a ZST), cloning is free.
    pub fn new_in(config: Config, alloc: A) -> Self {
        let mut rings = Vec::with_capacity(config.max_producers);
        for _ in 0..config.max_producers {
            rings.push(Ring::new_in(config, alloc.clone()));
        }

        #[cfg(debug_assertions)]
        let consumed_counts = (0..config.max_producers)
            .map(|_| AtomicU64::new(0))
            .collect();

        Self {
            inner: Arc::new(ChannelInner {
                rings,
                registry: Registry::from_word(AtomicUsize::new(0)),
                closed: AtomicBool::new(false),
                consumer_taken: AtomicBool::new(false),
                next_start: AtomicUsize::new(0),
                config,
                #[cfg(debug_assertions)]
                consumed_counts,
            }),
        }
    }
}

impl<T, A: BufferAllocator> Channel<T, A> {
    /// Register a new producer. Returns an error if too many producers or closed.
    ///
    /// `close()` stops registrations first and sets the flag `is_closed()`
    /// reads last, after every ring is closed. So while a close is under way,
    /// `register()` can already fail with `Closed` although `is_closed()`
    /// still returns `false`: `Err(Closed)` does not imply `is_closed()`
    /// (INV-CH-04).
    pub fn register(&self) -> Result<Producer<T, A>, ChannelError> {
        let max = self.inner.config.max_producers;
        let id = self.inner.registry.claim(max).map_err(|e| match e {
            ClaimError::Closed => ChannelError::Closed,
            ClaimError::Full => ChannelError::TooManyProducers { max },
        })?;

        self.inner.rings[id].set_active(true);

        Ok(Producer {
            channel: Arc::clone(&self.inner),
            ring: NonNull::from(&self.inner.rings[id]),
            id,
            _not_sync: PhantomData,
        })
    }

    /// Claim the channel's consumer handle.
    ///
    /// All consumption goes through the returned [`Consumer`]. Only one can
    /// exist at a time: while it is alive, further calls return
    /// [`ChannelError::ConsumerTaken`]. Dropping it releases the claim, so
    /// another thread can take over consumption.
    ///
    /// Draining after [`close`](Self::close) is allowed, so this does not fail
    /// on a closed channel.
    ///
    /// ```
    /// use ringmpsc_rs::{Channel, ChannelError, Config};
    ///
    /// let channel = Channel::<u64>::new(Config::default());
    /// let consumer = channel.consumer().unwrap();
    /// assert_eq!(channel.consumer().err(), Some(ChannelError::ConsumerTaken));
    ///
    /// drop(consumer);
    /// assert!(channel.consumer().is_ok());
    /// ```
    pub fn consumer(&self) -> Result<Consumer<T, A>, ChannelError> {
        // Acquire pairs with the Release in `Consumer::drop`, so everything the
        // previous consumer did (its cached tail, its slot reads) happens
        // before this one starts.
        if self.inner.consumer_taken.swap(true, Ordering::Acquire) {
            return Err(ChannelError::ConsumerTaken);
        }
        Ok(Consumer {
            inner: Arc::clone(&self.inner),
        })
    }

    /// Close the channel.
    ///
    /// After this returns, `register()` fails with `Closed`, and every
    /// existing producer's ring is closed: a `reserve` / `push` / `send` that
    /// starts after `close()` returns fails. One already in progress on
    /// another thread may still commit, since `close()` doesn't wait for it,
    /// so drain for the last time only after the producers are done (joined
    /// or dropped). `is_closed()` turns true only after every ring is closed
    /// (INV-CH-04). Items committed before the close can still be consumed.
    pub fn close(&self) {
        // Every producer that registered got an id below `count`, and every
        // later `register()` fails (INV-CH-04), so this closes all their rings.
        let count = self.inner.registry.close();
        for ring in &self.inner.rings[..count] {
            ring.close();
        }
        // Release: a thread that sees `is_closed()` also sees every ring
        // closed.
        self.inner.closed.store(true, Ordering::Release);
    }

    /// Returns true if the channel is closed.
    ///
    /// True only once `close()` has closed every ring, so it can lag a
    /// `register()` that already failed with `Closed` (INV-CH-04).
    #[must_use] 
    pub fn is_closed(&self) -> bool {
        self.inner.closed.load(Ordering::Acquire)
    }

    /// Returns the number of registered producers.
    ///
    /// Synchronizes with `register()`: a thread that sees `k` here also sees
    /// everything the first `k` registering threads did before registering.
    #[must_use] 
    pub fn producer_count(&self) -> usize {
        // Acquire: seeing `k` producers means seeing what each of them did
        // before `register()`.
        self.inner.registry.count_acquire()
    }

    /// Get aggregated metrics snapshot from all rings if enabled.
    #[must_use] 
    pub fn metrics(&self) -> crate::MetricsSnapshot {
        let mut m = crate::MetricsSnapshot::default();
        let count = self.inner.registry.count();

        for ring in &self.inner.rings[..count] {
            let rm = ring.metrics();
            m.messages_sent += rm.messages_sent;
            m.messages_received += rm.messages_received;
            m.batches_sent += rm.batches_sent;
            m.batches_received += rm.batches_received;
        }

        m
    }

    /// Get a reference to a specific ring, for inspection.
    ///
    /// A `&Ring` can report `len`, `is_empty`, `is_closed` and metrics, but it
    /// cannot consume: every consumer method needs `&mut Ring`, and the only
    /// route to consume a channel's rings is its [`Consumer`].
    ///
    /// ```compile_fail,E0596
    /// use ringmpsc_rs::{Channel, Config};
    ///
    /// let channel = Channel::<u64>::new(Config::default());
    /// let ring = channel.get_ring(0).unwrap();
    /// ring.consume_batch(|_| {}); // ERROR: cannot borrow as mutable
    /// ```
    ///
    /// For one consumer per producer (the N-producer, N-consumer pattern),
    /// use N channels with one producer each.
    ///
    /// Returns None if the `ring_id` is >= `max_producers`.
    #[must_use] 
    pub fn get_ring(&self, ring_id: usize) -> Option<&Ring<T, A>> {
        if ring_id < self.inner.config.max_producers {
            Some(&self.inner.rings[ring_id])
        } else {
            None
        }
    }
}

impl<T, A: BufferAllocator> Clone for Channel<T, A> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

// Safety: Channel is Send + Sync as long as T is Send.
// BufferAllocator requires Send + Sync.
unsafe impl<T: Send, A: BufferAllocator> Send for Channel<T, A> {}
unsafe impl<T: Send, A: BufferAllocator> Sync for Channel<T, A> {}

/// The consuming end of a [`Channel`].
///
/// Obtained from [`Channel::consumer`]. A channel has at most one `Consumer`
/// at a time, and every method takes `&mut self`, so exactly one thread can
/// drain the rings. That is the "single consumer" in MPSC: a consume moves
/// items out of the ring before it publishes the new head, and two consumers
/// running at once would move out the same items.
///
/// `Consumer` is not `Clone`:
///
/// ```compile_fail,E0599
/// use ringmpsc_rs::{Channel, Config};
///
/// let channel = Channel::<u64>::new(Config::default());
/// let consumer = channel.consumer().unwrap();
/// let second = consumer.clone(); // ERROR: no method `clone`
/// ```
///
/// and a shared reference to it cannot consume:
///
/// ```compile_fail,E0596
/// use ringmpsc_rs::{Channel, Config};
///
/// let channel = Channel::<u64>::new(Config::default());
/// let consumer = channel.consumer().unwrap();
/// let shared = &consumer;
/// shared.consume_all(|_| {}); // ERROR: cannot borrow as mutable
/// ```
pub struct Consumer<T, A: BufferAllocator = HeapAllocator> {
    inner: Arc<ChannelInner<T, A>>,
}

impl<T, A: BufferAllocator> Consumer<T, A> {
    /// Round-robin receive from all active producers (convenience method).
    pub fn recv(&mut self, out: &mut [T]) -> usize
    where
        T: Copy,
    {
        let mut total = 0;
        let count = self.inner.registry.count();

        for ring in &self.inner.rings[..count] {
            if total >= out.len() {
                break;
            }
            // SAFETY: `&mut self` is exclusive and a channel has at most one
            // `Consumer`, so no other consumer call on this ring can be running.
            total += unsafe { ring.recv_shared(&mut out[total..]) };
        }

        total
    }

    /// Batch consume from all producers - THE FAST PATH.
    ///
    /// Processes all available items from all rings with minimal atomic operations.
    ///
    /// # When to Use
    ///
    /// Use this method when:
    /// - `T` is `Copy` (e.g., `u64`, `i32`) - no clone overhead
    /// - You only need to inspect or log items without storing them
    ///
    /// For types expensive to clone (containing `String`, `HashMap`, `Vec`),
    /// prefer [`consume_all_owned`] which transfers ownership directly.
    pub fn consume_all<F>(&mut self, mut handler: F) -> usize
    where
        F: FnMut(&T),
    {
        let mut total = 0;
        let count = self.inner.registry.count();

        // The index feeds only the debug-build FIFO check (INV-CH-03).
        #[cfg_attr(not(debug_assertions), allow(clippy::unused_enumerate_index))]
        for (_producer_id, ring) in self.inner.rings[..count].iter().enumerate() {
            // SAFETY: `&mut self` is exclusive and a channel has at most one
            // `Consumer`, so no other consumer call on this ring can be running.
            let consumed = unsafe { ring.consume_batch_shared(&mut handler) };

            // INV-CH-03: Verify per-producer FIFO by tracking cumulative count
            #[cfg(debug_assertions)]
            {
                let old_count = self.inner.consumed_counts[_producer_id].load(Ordering::Relaxed);
                let new_count = old_count + consumed as u64;
                debug_assert_fifo_count!(_producer_id, old_count, new_count);
                self.inner.consumed_counts[_producer_id].store(new_count, Ordering::Relaxed);
            }

            total += consumed;
        }

        total
    }

    /// Consume up to `max_total` items from all producers.
    ///
    /// Useful for real-world processing to limit batch size and avoid long pauses.
    /// Each call starts one ring later than the call before (producer 0, then
    /// 1, and so on, wrapping), so when `max_total` runs out before every ring
    /// is drained, no ring is always last. Items from one producer still
    /// arrive in order (INV-CH-03). The channel keeps the position, so it
    /// carries over when a `Consumer` is dropped and taken again. With two or
    /// more producers registered it moves on every call, including one that
    /// consumes nothing because `max_total` is 0 or every ring is empty.
    ///
    /// # When to Use
    ///
    /// Use this method when:
    /// - `T` is `Copy` (e.g., `u64`, `i32`) - no clone overhead
    /// - You only need to inspect or log items without storing them
    ///
    /// For types expensive to clone, prefer [`consume_all_up_to_owned`].
    pub fn consume_all_up_to<F>(&mut self, max_total: usize, mut handler: F) -> usize
    where
        F: FnMut(&T),
    {
        let mut total = 0;
        let count = self.inner.registry.count();
        let inner = &*self.inner;
        let rings = &inner.rings[..count];
        for_each_ring_rotating(rings, &inner.next_start, |_producer_id, ring| {
            if total >= max_total {
                return false;
            }
            let remaining = max_total - total;
            // SAFETY: `&mut self` is exclusive and a channel has at most one
            // `Consumer`, so no other consumer call on this ring can be running.
            let consumed = unsafe { ring.consume_up_to_shared(remaining, &mut handler) };

            // INV-CH-03: Verify per-producer FIFO by tracking cumulative count
            #[cfg(debug_assertions)]
            {
                let old_count = inner.consumed_counts[_producer_id].load(Ordering::Relaxed);
                let new_count = old_count + consumed as u64;
                debug_assert_fifo_count!(_producer_id, old_count, new_count);
                inner.consumed_counts[_producer_id].store(new_count, Ordering::Relaxed);
            }

            total += consumed;
            true
        });

        total
    }

    /// Batch consume from all producers, transferring ownership - THE FAST PATH.
    ///
    /// Similar to [`consume_all`], but the handler receives ownership of each item.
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
    /// // Zero-copy transfer into batch processor
    /// consumer.consume_all_owned(|span| batch_processor.add(span));
    /// ```
    pub fn consume_all_owned<F>(&mut self, mut handler: F) -> usize
    where
        F: FnMut(T),
    {
        let mut total = 0;
        let count = self.inner.registry.count();

        // The index feeds only the debug-build FIFO check (INV-CH-03).
        #[cfg_attr(not(debug_assertions), allow(clippy::unused_enumerate_index))]
        for (_producer_id, ring) in self.inner.rings[..count].iter().enumerate() {
            // SAFETY: `&mut self` is exclusive and a channel has at most one
            // `Consumer`, so no other consumer call on this ring can be running.
            let consumed = unsafe { ring.consume_batch_owned_shared(&mut handler) };

            // INV-CH-03: Verify per-producer FIFO by tracking cumulative count
            #[cfg(debug_assertions)]
            {
                let old_count = self.inner.consumed_counts[_producer_id].load(Ordering::Relaxed);
                let new_count = old_count + consumed as u64;
                debug_assert_fifo_count!(_producer_id, old_count, new_count);
                self.inner.consumed_counts[_producer_id].store(new_count, Ordering::Relaxed);
            }

            total += consumed;
        }

        total
    }

    /// Consume up to `max_total` items from all producers, transferring ownership.
    ///
    /// Similar to `consume_all_up_to`, but the handler receives ownership of each
    /// item instead of a reference. This is more efficient when you need to move
    /// items (e.g., into a collection) since it avoids cloning. Rotates its
    /// starting ring the same way.
    pub fn consume_all_up_to_owned<F>(&mut self, max_total: usize, mut handler: F) -> usize
    where
        F: FnMut(T),
    {
        let mut total = 0;
        let count = self.inner.registry.count();
        let inner = &*self.inner;
        let rings = &inner.rings[..count];
        for_each_ring_rotating(rings, &inner.next_start, |_producer_id, ring| {
            if total >= max_total {
                return false;
            }
            let remaining = max_total - total;
            // SAFETY: `&mut self` is exclusive and a channel has at most one
            // `Consumer`, so no other consumer call on this ring can be running.
            let consumed = unsafe { ring.consume_up_to_owned_shared(remaining, &mut handler) };

            // INV-CH-03: Verify per-producer FIFO by tracking cumulative count
            #[cfg(debug_assertions)]
            {
                let old_count = inner.consumed_counts[_producer_id].load(Ordering::Relaxed);
                let new_count = old_count + consumed as u64;
                debug_assert_fifo_count!(_producer_id, old_count, new_count);
                inner.consumed_counts[_producer_id].store(new_count, Ordering::Relaxed);
            }

            total += consumed;
            true
        });

        total
    }
}

/// Calls `visit(producer_id, ring)` for each ring, starting at the ring
/// [`rotate_start`] picks from `next` and wrapping around, and stops early
/// when `visit` returns `false`. Visits nothing if `rings` is empty.
///
/// `next` moves on before the first visit, so a call that consumes nothing,
/// or whose `visit` panics, still moves the rotation along. Only the single
/// consumer touches `next`, so `Relaxed` loads and stores suffice (see
/// `ChannelInner::next_start`).
///
/// With a single ring there is nothing to rotate, so it is visited directly
/// and `next` is left alone. Rotating costs a few instructions per call. On
/// an M1, at 256-item batches with one producer (`throughput`'s
/// `batch_sizes`), the first version cost 4–5% and one without the division
/// about 3%; skipping it for a lone ring brings that to about 1.7% (#60).
#[inline]
pub(crate) fn for_each_ring_rotating<R>(
    rings: &[R],
    next: &AtomicUsize,
    mut visit: impl FnMut(usize, &R) -> bool,
) {
    if let [ring] = rings {
        visit(0, ring);
        return;
    }
    let len = rings.len();
    let mut cursor = next.load(Ordering::Relaxed);
    let Some(start) = rotate_start(&mut cursor, len) else {
        return;
    };
    next.store(cursor, Ordering::Relaxed);
    let mut id = start;
    while let Some(ring) = rings.get(id) {
        if !visit(id, ring) {
            return;
        }
        id += 1;
        if id == len {
            id = 0;
        }
        if id == start {
            return;
        }
    }
}

/// The ring a `consume_all_up_to*` call drains first, given `count`
/// registered rings, and moves `next` on by one for the following call.
/// `None` when no ring is registered.
///
/// Every call leaves `next < count`, and `count` only grows while a channel
/// is open, so `next` is already in range on the following call. Comparing
/// instead of taking `next % count` keeps an integer division off every
/// call; if `next` were ever out of range, the rotation restarts at ring 0.
#[inline]
pub(crate) fn rotate_start(next: &mut usize, count: usize) -> Option<usize> {
    if count == 0 {
        return None;
    }
    let start = if *next < count { *next } else { 0 };
    *next = if start + 1 == count { 0 } else { start + 1 };
    Some(start)
}

impl<T, A: BufferAllocator> Drop for Consumer<T, A> {
    fn drop(&mut self) {
        // Release pairs with the Acquire in `Channel::consumer`.
        self.inner.consumer_taken.store(false, Ordering::Release);
    }
}

/// Producer handle for sending to the channel.
///
/// Each producer has a dedicated ring buffer, eliminating contention.
///
/// A `Producer` is `Send` but not `Sync`: it can move to another thread,
/// but it can't be shared between threads (INV-SW-01, INV-CH-01). `push`
/// and `send` take `&self`, so a shared `&Producer` would let two threads
/// write the same slot and store the same `tail`.
///
/// ```compile_fail,E0277
/// use ringmpsc_rs::{Channel, Config};
///
/// let channel = Channel::<u64>::new(Config::new(3, 1, false));
/// let producer = channel.register().expect("one producer");
/// std::thread::scope(|s| {
///     s.spawn(|| producer.push(1)); // ERROR: `Producer` is not `Sync`
///     s.spawn(|| producer.push(2));
/// });
/// ```
///
/// Moving it to another thread is fine:
///
/// ```
/// use ringmpsc_rs::{Channel, Config};
///
/// let channel = Channel::<u64>::new(Config::new(3, 1, false));
/// let producer = channel.register().expect("one producer");
/// std::thread::spawn(move || assert!(producer.push(1)))
///     .join()
///     .expect("producer thread");
/// ```
pub struct Producer<T, A: BufferAllocator = HeapAllocator> {
    /// Owns a share of the channel, which keeps `ring` valid.
    #[expect(dead_code, reason = "keeps the channel, and so `ring`, alive")]
    channel: Arc<ChannelInner<T, A>>,
    /// `&channel.rings[id]`, resolved once at registration so each producer
    /// call skips the `Arc` → `Vec` → bounds check → index chain (#60).
    /// Valid for as long as `channel` is: `rings` is filled in `new_in` and
    /// never pushed to, resized or moved afterwards (INV-MEM-03), and the
    /// `Arc` above keeps it alive.
    ring: NonNull<Ring<T, A>>,
    id: usize,
    /// `Cell<()>` is `!Sync`, which makes `Producer` `!Sync` (INV-SW-01).
    _not_sync: PhantomData<Cell<()>>,
}

impl<T, A: BufferAllocator> Producer<T, A> {
    /// This producer's ring.
    #[inline]
    fn ring(&self) -> &Ring<T, A> {
        // Safety: `ring` points into `self.channel.rings`, which this
        // producer's `Arc` keeps alive and which never reallocates after
        // construction (INV-MEM-03). Only shared references to it exist.
        unsafe { self.ring.as_ref() }
    }

    /// Get the producer's ID.
    #[inline]
    #[must_use] 
    pub fn id(&self) -> usize {
        self.id
    }

    /// Reserve n slots for zero-copy writing. Returns None if full/closed.
    ///
    /// **Important:** The returned `Reservation` may contain **fewer than n items**
    /// if the reservation wraps around the ring buffer. Always check the slice length.
    /// See [`Ring::reserve`] for details and examples.
    ///
    /// Takes `&mut self`, which is what makes "one outstanding reservation per
    /// producer" a compile-time property: a second `reserve` cannot borrow-check
    /// while the first `Reservation` is alive. Without it, both calls would see
    /// the same un-advanced cursor and alias `&mut` over the same slots.
    ///
    /// Two overlapping reservations are rejected by the compiler:
    ///
    /// ```compile_fail
    /// use ringmpsc_rs::{Channel, Config};
    ///
    /// let channel = Channel::<u64>::new(Config::new(3, 1, false));
    /// let mut producer = channel.register().unwrap();
    ///
    /// let r1 = producer.reserve(2).unwrap();
    /// let r2 = producer.reserve(2).unwrap(); // ERROR: second mutable borrow
    /// drop((r1, r2));
    /// ```
    ///
    /// Sequential reserve/commit is fine:
    ///
    /// ```
    /// use ringmpsc_rs::{Channel, Config};
    /// use std::mem::MaybeUninit;
    ///
    /// let channel = Channel::<u64>::new(Config::new(3, 1, false));
    /// let mut producer = channel.register().unwrap();
    ///
    /// let mut r = producer.reserve(2).unwrap();
    /// assert!(r.push(7).is_ok());
    /// assert!(r.push(8).is_ok());
    /// r.commit();
    ///
    /// let mut seen = Vec::new();
    /// channel.consumer().unwrap().consume_all(|v| seen.push(*v));
    /// assert_eq!(seen, vec![7, 8]);
    /// ```
    #[inline]
    #[must_use]
    pub fn reserve(&mut self, n: usize) -> Option<Reservation<'_, T, A>> {
        // SAFETY: `&mut self` is exclusive and a `Producer` is the only route
        // to its ring (ids are unique per `register()` and `Producer` is not
        // `Clone`; INV-CH-01), so no other reservation on that ring can be
        // outstanding. `Producer` is not `Sync`, so every producer call on the
        // ring stays on the thread that owns it (INV-SW-01).
        unsafe { self.ring().reserve_shared(n) }
    }

    /// Reserves up to `n` slots: as many as are free, if fewer than `n`
    /// (INV-RES-01). Crate-internal behavior that batch `send` uses, exposed
    /// only to the Quint model-based tests (`tests/quint_mbt.rs`) so they
    /// drive the real partial path. Not part of the public API.
    #[cfg(feature = "quint-mbt")]
    #[doc(hidden)]
    #[inline]
    #[must_use]
    pub fn reserve_up_to(&mut self, n: usize) -> Option<Reservation<'_, T, A>> {
        // SAFETY: as in `reserve`: `&mut self` is exclusive, this is the
        // ring's only producer (INV-CH-01), and its calls stay on one thread
        // (INV-SW-01).
        unsafe { self.ring().reserve_up_to_shared(n) }
    }

    /// Reserve with adaptive backoff. Spins, yields, then gives up.
    ///
    /// Takes `&mut self` for the same reason as [`Producer::reserve`].
    #[inline]
    #[must_use]
    pub fn reserve_with_backoff(&mut self, n: usize) -> Option<Reservation<'_, T, A>> {
        // SAFETY: as in `reserve`: `&mut self` is exclusive, this is the
        // ring's only producer (INV-CH-01), and its calls stay on one thread
        // (INV-SW-01).
        unsafe { self.ring().reserve_with_backoff_shared(n) }
    }

    /// Send a single item (convenience).
    ///
    /// Returns `true` if the item was successfully enqueued, `false` if the
    /// ring is full or closed. This is the simplest API for single-item sends.
    ///
    /// # Example
    /// ```ignore
    /// let producer = channel.register().unwrap();
    /// if !producer.push(42) {
    ///     // Ring is full, handle backpressure
    /// }
    /// ```
    #[inline]
    pub fn push(&self, item: T) -> bool {
        // SAFETY: `&self` suffices here because a `Reservation` can only be
        // obtained through `reserve(&mut self)`, and while one is alive it
        // holds that `&mut` borrow - so this method cannot be called. No
        // other thread can call it at the same time: `Producer` is not `Sync`,
        // so `&self` stays on one thread (INV-SW-01). No other route reaches
        // this ring: ids are unique per `register()`, `Producer` is not
        // `Clone`, and `Channel::get_ring` hands out `&Ring`, which can
        // neither reserve nor consume (INV-CH-01).
        unsafe { self.ring().push_shared(item) }
    }

    /// Batch send: copies `items` in order and returns how many it sent.
    ///
    /// It keeps reserving until the whole batch is sent or a reserve finds
    /// the ring full or closed, and never waits for space. So it may send
    /// fewer than `items.len()` (0 if the ring is full or closed): send the
    /// rest later. With a consumer draining at the same time, one call can
    /// send more than was free when it started, up to the whole batch, even
    /// a batch larger than the capacity. Counts as one batch in the metrics.
    #[inline]
    pub fn send(&self, items: &[T]) -> usize
    where
        T: Copy,
    {
        // SAFETY: as in `push`: no `Reservation` can be alive while `&self` is
        // usable, this is the ring's only producer (INV-CH-01), and `Producer`
        // is not `Sync`, so its calls stay on one thread (INV-SW-01).
        unsafe { self.ring().send_shared(items) }
    }

    /// Close the producer's ring.
    #[inline]
    pub fn close(&self) {
        self.ring().close();
    }

    /// Returns true if the producer's ring is closed.
    #[inline]
    #[must_use] 
    pub fn is_closed(&self) -> bool {
        self.ring().is_closed()
    }
}

// Note: Producer intentionally does NOT implement Clone or Sync.
// Either would let two threads write to the same Ring, breaking the
// single-producer invariant that enables lock-free operation.

// Safety: moving a Producer to another thread moves its exclusive claim on
// its ring with it, so the ring still has one producer (INV-SW-01,
// INV-CH-01). Items of type T cross threads, so T must be Send.
// BufferAllocator requires Send + Sync. Producer is deliberately not Sync.
// The cached `ring` pointer points into the `Arc`-owned channel, which is
// shared across threads already, so it stays valid after the move.
unsafe impl<T: Send, A: BufferAllocator> Send for Producer<T, A> {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotate_start_cycles_and_tracks_growth() {
        let mut next = 0;
        assert_eq!(rotate_start(&mut next, 0), None);
        let starts: Vec<usize> = (0..5).filter_map(|_| rotate_start(&mut next, 3)).collect();
        assert_eq!(starts, vec![0, 1, 2, 0, 1]);
        // More rings registered: the rotation continues from where it was.
        assert_eq!(rotate_start(&mut next, 4), Some(2));
        assert_eq!(rotate_start(&mut next, 4), Some(3));
        assert_eq!(rotate_start(&mut next, 4), Some(0));
    }

    /// Every call visits each ring once, starting one ring later than the
    /// call before; a lone ring is visited without moving `next` (#60).
    #[test]
    fn for_each_ring_rotating_visits_each_ring_once() {
        for len in 0..=4usize {
            let rings: Vec<usize> = (0..len).collect();
            let next = AtomicUsize::new(0);
            for call in 0..=2 * len {
                let mut seen = Vec::new();
                for_each_ring_rotating(&rings, &next, |id, &ring| {
                    assert_eq!(id, ring, "the id is the ring's index");
                    seen.push(id);
                    true
                });
                let expected: Vec<usize> = match len {
                    0 => Vec::new(),
                    1 => vec![0],
                    _ => {
                        let start = call % len;
                        (start..len).chain(0..start).collect()
                    }
                };
                assert_eq!(seen, expected, "len {len}, call {call}");
            }
            if len <= 1 {
                assert_eq!(next.load(Ordering::Relaxed), 0, "nothing to rotate");
            }
        }
    }

    /// `visit` returning `false` stops the walk, and the next call still
    /// starts one ring later, even after a call that visited nothing useful.
    #[test]
    fn for_each_ring_rotating_stops_early() {
        let rings = [0usize, 1, 2];
        let next = AtomicUsize::new(0);
        let walk = |stop_after: usize| {
            let mut seen = Vec::new();
            for_each_ring_rotating(&rings, &next, |id, _| {
                seen.push(id);
                seen.len() < stop_after
            });
            seen
        };
        assert_eq!(walk(1), vec![0]);
        assert_eq!(walk(2), vec![1, 2]);
        assert_eq!(walk(1), vec![2]);
        assert_eq!(walk(3), vec![0, 1, 2]);
        assert_eq!(walk(5), vec![1, 2, 0], "a ring is visited once per call");
    }

    /// The rotation follows producers registered between calls, and survives
    /// the consumer being dropped and taken again (#60).
    #[test]
    fn consume_all_up_to_rotation_tracks_growth_and_consumer_retake() {
        let ch = Channel::<u64>::new(Config::new(4, 3, false));
        let p0 = ch.register().expect("producer 0");
        let p1 = ch.register().expect("producer 1");
        assert_eq!(p0.send(&[0, 1, 2, 3]), 4);
        assert_eq!(p1.send(&[100, 101, 102, 103]), 4);

        let take_one = || {
            let mut got = Vec::new();
            let mut consumer = ch.consumer().expect("take the consumer");
            assert_eq!(consumer.consume_all_up_to(1, |v| got.push(*v)), 1);
            got[0]
        };
        assert_eq!(take_one(), 0, "starts at ring 0");

        let p2 = ch.register().expect("producer 2");
        assert_eq!(p2.send(&[200, 201]), 2);
        assert_eq!(take_one(), 100, "a new consumer continues at ring 1");
        assert_eq!(take_one(), 200, "then the newly registered ring 2");
        assert_eq!(take_one(), 1, "then back to ring 0");

        let mut consumer = ch.consumer().expect("take the consumer");
        assert_eq!(consumer.consume_all_up_to(0, |_| {}), 0);
        let mut got = Vec::new();
        assert_eq!(consumer.consume_all_up_to(1, |v| got.push(*v)), 1);
        assert_eq!(got, vec![201], "a call that took nothing still moved on");
    }

    /// With `max_total` smaller than the backlog, a busy producer 0 must not
    /// starve producer 1: successive calls start at successive rings (#60).
    #[test]
    fn consume_all_up_to_rotates_start_ring() {
        let ch = Channel::<u64>::new(Config::new(4, 2, false));
        let p0 = ch.register().expect("producer 0");
        let p1 = ch.register().expect("producer 1");
        assert_eq!(p0.send(&[0, 1, 2, 3, 4, 5, 6, 7]), 8);
        assert_eq!(p1.send(&[100, 101, 102, 103]), 4);

        let mut consumer = ch.consumer().expect("take the consumer");
        let mut first = Vec::new();
        assert_eq!(consumer.consume_all_up_to(2, |v| first.push(*v)), 2);
        assert_eq!(first, vec![0, 1]);

        let mut second = Vec::new();
        assert_eq!(consumer.consume_all_up_to_owned(2, |v| second.push(v)), 2);
        assert_eq!(second, vec![100, 101], "the second call starts at ring 1");

        let mut third = Vec::new();
        assert_eq!(consumer.consume_all_up_to(3, |v| third.push(*v)), 3);
        assert_eq!(third, vec![2, 3, 4], "back to ring 0, still in order");

        // Ring 1 then ring 0: per-producer order holds across calls.
        let mut rest = Vec::new();
        assert_eq!(consumer.consume_all_up_to(100, |v| rest.push(*v)), 5);
        assert_eq!(rest, vec![102, 103, 5, 6, 7]);
    }

    #[test]
    fn test_channel_multi_producer() {
        let ch = Channel::<u64>::new(Config::default());

        let p1 = ch.register().unwrap();
        let p2 = ch.register().unwrap();

        assert_eq!(p1.send(&[10, 11]), 2);
        assert_eq!(p2.send(&[20, 21]), 2);

        let mut out = [0u64; 10];
        let n = ch.consumer().unwrap().recv(&mut out);
        assert_eq!(n, 4);
    }

    #[test]
    fn test_channel_consume_all() {
        let ch = Channel::<u64>::new(Config::default());

        let p1 = ch.register().unwrap();
        let p2 = ch.register().unwrap();

        assert_eq!(p1.send(&[1, 2, 3]), 3);
        assert_eq!(p2.send(&[4, 5, 6]), 3);

        let mut sum = 0u64;
        let consumed = ch.consumer().unwrap().consume_all(|item| sum += item);

        assert_eq!(consumed, 6);
        assert_eq!(sum, 21);
    }

    #[test]
    fn test_channel_consume_up_to() {
        let ch = Channel::<u64>::new(Config::default());

        let p1 = ch.register().unwrap();
        let p2 = ch.register().unwrap();

        assert_eq!(p1.send(&[1, 2, 3]), 3);
        assert_eq!(p2.send(&[4, 5, 6]), 3);

        let mut sum = 0u64;
        let consumed = ch.consumer().unwrap().consume_all_up_to(4, |item| sum += item);

        assert_eq!(consumed, 4);
        // Depending on order, but since p1 first: 1+2+3+4=10
        assert!(sum >= 10);
    }

    #[test]
    fn test_channel_too_many_producers() {
        let config = Config::new(16, 2, false); // max 2 producers
        let ch = Channel::<u64>::new(config);

        let _p1 = ch.register().unwrap();
        let _p2 = ch.register().unwrap();

        // Should fail
        assert!(matches!(ch.register(), Err(ChannelError::TooManyProducers { max: 2 })));
    }

    #[test]
    fn test_consumer_is_exclusive() {
        let ch = Channel::<u64>::new(Config::default());
        let clone = ch.clone();

        let consumer = ch.consumer().unwrap();
        // A second claim fails, through the same handle or a clone of it.
        assert_eq!(ch.consumer().err(), Some(ChannelError::ConsumerTaken));
        assert_eq!(clone.consumer().err(), Some(ChannelError::ConsumerTaken));

        // Dropping the consumer releases the claim.
        drop(consumer);
        assert!(clone.consumer().is_ok());
    }

    #[test]
    fn test_consumer_hands_off_across_threads() {
        let ch = Channel::<String>::new(Config::new(4, 1, false));
        let p = ch.register().unwrap();
        for i in 0..3 {
            assert!(p.push(i.to_string()));
        }

        // The first consumer drains one item on another thread, then drops.
        let mut first = ch.consumer().unwrap();
        let taken = std::thread::spawn(move || {
            let mut got = Vec::new();
            first.consume_all_up_to_owned(1, |s| got.push(s));
            got
        })
        .join()
        .unwrap();
        assert_eq!(taken, vec!["0".to_string()]);

        // The next consumer resumes where it stopped: nothing is seen twice.
        let mut rest = Vec::new();
        ch.consumer().unwrap().consume_all_owned(|s| rest.push(s));
        assert_eq!(rest, vec!["1".to_string(), "2".to_string()]);
    }

    #[test]
    fn test_channel_closed() {
        let ch = Channel::<u64>::new(Config::default());
        ch.close();

        assert!(matches!(ch.register(), Err(ChannelError::Closed)));
    }

    // #50: a batch send sends what fits, not all-or-nothing. 16-slot rings.

    /// Collects every item the consumer can take now.
    fn drain(ch: &Channel<u64>) -> Vec<u64> {
        let mut out = Vec::new();
        ch.consumer().expect("no other consumer exists").consume_all(|v| out.push(*v));
        out
    }

    #[test]
    fn send_larger_than_capacity_fills_the_ring() {
        let ch = Channel::<u64>::new(Config::new(4, 1, false));
        let p = ch.register().expect("register producer");
        let items: Vec<u64> = (0..20).collect();
        assert_eq!(p.send(&items), 16, "sends up to the capacity");
        assert_eq!(drain(&ch), (0..16).collect::<Vec<u64>>());
        assert_eq!(p.send(&items[16..]), 4, "the rest goes on the next call");
        assert_eq!(drain(&ch), (16..20).collect::<Vec<u64>>());
    }

    #[test]
    fn send_into_partly_full_ring_sends_what_fits() {
        let ch = Channel::<u64>::new(Config::new(4, 1, false));
        let p = ch.register().expect("register producer");
        assert_eq!(p.send(&(0..10).collect::<Vec<u64>>()), 10);
        assert_eq!(p.send(&(10..20).collect::<Vec<u64>>()), 6, "6 of 16 slots are free");
        assert_eq!(p.send(&[99]), 0, "a full ring sends nothing");
        assert_eq!(drain(&ch), (0..16).collect::<Vec<u64>>());
    }

    #[test]
    fn send_across_the_end_of_the_buffer_sends_the_whole_batch() {
        let ch = Channel::<u64>::new(Config::new(4, 1, false));
        let p = ch.register().expect("register producer");
        assert_eq!(p.send(&[0; 12]), 12);
        assert_eq!(drain(&ch).len(), 12);
        // 16 slots free, but only 4 before the end of the buffer.
        let items: Vec<u64> = (100..110).collect();
        assert_eq!(p.send(&items), 10, "continues from the start of the buffer");
        assert_eq!(drain(&ch), items);
    }

    #[test]
    fn reserve_is_still_all_or_nothing() {
        let ch = Channel::<u64>::new(Config::new(4, 1, false));
        let mut p = ch.register().expect("register producer");
        assert_eq!(p.send(&[0; 10]), 10);
        assert!(p.reserve(7).is_none(), "6 free: reserve(7) must not shrink to fit");
        assert!(p.reserve(17).is_none(), "more than the capacity");
        assert_eq!(p.reserve(6).expect("6 slots are free").len(), 6);
    }

    #[test]
    fn send_across_the_wrap_counts_one_batch() {
        // 8 slots, metrics on.
        let ch = Channel::<u64>::new(Config::new(3, 1, true));
        let p = ch.register().expect("register producer");
        assert_eq!(p.send(&[0; 6]), 6);
        assert_eq!(drain(&ch).len(), 6);
        // Tail at 6: this send commits twice (2 slots, then 6).
        assert_eq!(p.send(&[0; 8]), 8);
        let m = ch.metrics();
        assert_eq!(m.messages_sent, 14);
        assert_eq!(m.batches_sent, 2, "one batch per send call, not per commit");
    }
}
