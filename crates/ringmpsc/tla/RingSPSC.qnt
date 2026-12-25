// Quint specification of the SPSC ring: one producer, one consumer, one
// `Ring` / `StackRing` (#63).
//
// The model follows the Rust code's steps, so each action is one step the
// code takes and each guard is what the code checks:
//
//   - The producer reserves a window (`reserve` / the crate-internal
//     `reserve_up_to`), writes slots into it one at a time, and commits what
//     it wrote. A reservation may hold fewer slots than asked for: it stops
//     at the end of the buffer (`write_window`), and a partial reservation
//     takes what is free. Space is checked against `cached_head` first; only
//     when that says "not enough" does the producer reload `head` (the slow
//     path).
//   - The consumer reads two ways. `recv` (`readable` + `advance`) reads by
//     `cached_tail`, which it refreshes only when that shows the ring empty.
//     `consume_batch` / `consume_up_to` load `tail` directly and leave
//     `cached_tail` alone, so it can fall behind `head` (the state behind
//     #17).
//   - `close` stops new reservations; a reservation already made may still
//     commit.
//
// Each step reads at most one variable the other side writes (`hd` for the
// producer's slow path, `tl` for the consumer), as the code does with one
// atomic load, so interleaving whole steps is faithful.
//
// Invariants (spec.md IDs):
//   - INV-SEQ-01  boundedCount, reservationDisjoint
//   - INV-ORD-03  happensBefore
//   - INV-SEQ-04  cachesLag, cacheBound
//   - INV-INIT-01 initializedRange
//   - INV-RES-01  reservationContiguous, writtenWithinReservation
//   - INV-CH-04   closedNoNewReservations (the ring's part: no reservation
//                 after close)
//   plus noDeadlock. All are conjuncts of safetyInvariant.
//
// Not modelled: u64 wrap. The model uses unbounded `int`; the code assumes
// no sequence passes u64::MAX (INV-SEQ-03), and the index arithmetic is
// proved in Lean (`window.rs`). Several producers, the registry and the
// WakeFlag handshake are in ChannelMPSC.qnt.
//
// Run with:
//   quint test RingSPSC.qnt --main=RingSPSC
//   quint run RingSPSC.qnt --main=RingSPSC --invariant=safetyInvariant
//   quint verify RingSPSC.qnt --main=RingSPSC --invariant=safetyInvariant --backend=tlc
//
// Liveness properties are in RingSPSCLiveness.qnt.
//
// Note: `head`/`tail` are Quint built-in names (list ops), so we use `hd`/`tl`.
// Note: embedded test runs carry a `Test` suffix because `quint test`'s default
// `--match` only selects names containing "Test".

module RingSPSC {
    // =========================================================================
    // CONSTANTS
    // =========================================================================

    /// Ring capacity (a power of two in the code).
    val CAPACITY = 4

    /// Items the producer writes in all; bounds the state space. Six laps of
    /// the buffer, so the MBT traces reuse each slot several times (#62).
    val MAX_ITEMS = 24

    // =========================================================================
    // STATE
    // =========================================================================

    /// Consumer's position (`head`; only the consumer writes it, INV-SW-02).
    var hd: int

    /// Producer's published position (`tail`; only the producer writes it,
    /// INV-SW-01).
    var tl: int

    /// Producer's cached `head`.
    var cached_head: int

    /// Consumer's cached `tail`.
    var cached_tail: int

    /// Length of the producer's outstanding reservation, 0 if none. Its
    /// window is `[tl, tl + reserved)`.
    var reserved: int

    /// Slots written into the reservation so far: `[tl, tl + written)`.
    var written: int

    /// Items written in all (the model's bound).
    var items_produced: int

    /// Buffer indices holding a live item (INV-INIT-01).
    var initialized: Set[int]

    /// The ring's `closed` flag.
    var closed: bool

    /// `tl + reserved` when the ring was closed: the most the producer may
    /// still publish. Meaningless while open.
    var close_bound: int

    // =========================================================================
    // PURE FUNCTIONS (each mirrors one in `window.rs`)
    // =========================================================================

    pure def min(a: int, b: int): int = if (a < b) a else b

    /// Buffer indices of the sequence numbers `[lo, hi)`.
    pure def slotsOf(lo: int, hi: int): Set[int] =
        lo.to(hi - 1).map(s => s % CAPACITY)

    /// `free_space(tail, head, cap)`.
    pure def freeSpace(t: int, h: int): int = CAPACITY - (t - h)

    /// Length from `write_window(tail, n, cap)`: stops at the buffer's end.
    pure def writeWindowLen(t: int, n: int): int = min(n, CAPACITY - t % CAPACITY)

    /// Length from `read_window(head, tail, cap)`: none when `t <= h`
    /// (compare, don't subtract: #17), else up to the buffer's end.
    pure def readWindowLen(h: int, t: int): int =
        if (t <= h) 0 else min(t - h, CAPACITY - h % CAPACITY)

    /// What `reserve_impl(n, partial)` does on an open ring, with its sizes
    /// from `request_len` and `reserve_window` in `window.rs`: the producer's
    /// `cached_head` afterwards, and the reservation's length (0 = `None`).
    pure def reserveOutcome(t: int, ch: int, h: int, n: int, partial: bool): (int, int) = {
        // A partial reservation never asks for more than the whole buffer.
        val want = min(n, CAPACITY)
        if (freeSpace(t, ch) >= want) {
            // Fast path: the cached head shows enough space.
            (ch, writeWindowLen(t, want))
        } else {
            // Slow path: reload head (Acquire) into the cache.
            val space = freeSpace(t, h)
            val take = if (space >= want) want else if (partial and space > 0) space else 0
            (h, if (take > 0) writeWindowLen(t, take) else 0)
        }
    }

    // =========================================================================
    // INVARIANTS
    // =========================================================================

    /// INV-SEQ-01: `0 <= tl - hd <= CAPACITY`.
    val boundedCount: bool = hd <= tl and tl - hd <= CAPACITY

    /// INV-ORD-03: the consumer never passes the producer.
    val happensBefore: bool = hd <= tl

    /// INV-SEQ-04 (lag): each cache is a lower bound of the real cursor.
    /// `cached_tail` may trail `hd` (after a direct consume); only
    /// `cached_tail <= tl` matters for the reads.
    val cachesLag: bool = cached_head <= hd and cached_tail <= tl

    /// INV-SEQ-04 (bound): the producer's window, published and reserved,
    /// never runs more than CAPACITY past its cached head. This is the
    /// `hview` premise of the Lean theorem `reserve_window_disjoint`.
    val cacheBound: bool = tl + reserved - cached_head <= CAPACITY

    /// INV-SEQ-01 for the reservation: the window `[tl, tl + reserved)` never
    /// overlaps the consumer's items `[hd, tl)` (`reservation_disjoint`).
    val reservationDisjoint: bool = tl + reserved - hd <= CAPACITY

    /// INV-RES-01: a reservation is one contiguous run of the buffer.
    val reservationContiguous: bool = reserved >= 0 and tl % CAPACITY + reserved <= CAPACITY

    /// INV-RES-01: writes stay inside the reservation.
    val writtenWithinReservation: bool = 0 <= written and written <= reserved

    /// INV-INIT-01: a slot holds a live item exactly when its sequence number
    /// is published and not yet consumed, `[hd, tl)`, or written into the
    /// reservation and not yet committed, `[tl, tl + written)`.
    val initializedRange: bool = initialized == slotsOf(hd, tl + written)

    /// INV-CH-04 (the ring's part): after `close`, the producer publishes at
    /// most what it had reserved before the close.
    val closedNoNewReservations: bool = closed implies tl + reserved <= close_bound

    /// The run can go on: while the producer still owes items or the ring
    /// still holds some, a step other than `close` changes the state.
    /// Each case asks what that action would actually do, through the same
    /// functions the actions use, so a reserve or a read that wrongly gives
    /// nothing leaves a state where this fails. (`close` is left out: it is
    /// possible on every open ring, so counting it would make this always
    /// true.)
    val noDeadlock: bool = {
        val producerOwes = not(closed) and items_produced < MAX_ITEMS
        val done = hd == tl and reserved == 0 and not(producerOwes)
        // `producerReserveN` changes something for some request.
        val reserveMoves = reserved == 0 and producerOwes and
            1.to(CAPACITY + 1).exists(n => Bool.exists(partial =>
                (partial or n <= CAPACITY) and
                reserveOutcome(tl, cached_head, hd, n, partial) != (cached_head, 0)))
        // `consumerRecvN` reads something or refreshes the cache.
        val recvMoves = {
            val ct = if (cached_tail <= hd) tl else cached_tail
            ct != cached_tail or readWindowLen(hd, ct) > 0
        }
        or {
            done,
            written < reserved and items_produced < MAX_ITEMS,  // producerWrite
            reserved > 0,                                        // producerCommit
            reserveMoves,
            recvMoves,
            hd < tl,                                             // consumerDrain
        }
    }

    val safetyInvariant: bool = and {
        boundedCount,
        happensBefore,
        cachesLag,
        cacheBound,
        reservationDisjoint,
        reservationContiguous,
        writtenWithinReservation,
        initializedRange,
        closedNoNewReservations,
        noDeadlock,
    }

    // =========================================================================
    // INITIAL STATE
    // =========================================================================

    action init = all {
        hd' = 0,
        tl' = 0,
        cached_head' = 0,
        cached_tail' = 0,
        reserved' = 0,
        written' = 0,
        items_produced' = 0,
        initialized' = Set(),
        closed' = false,
        close_bound' = 0,
    }

    // =========================================================================
    // PRODUCER
    // =========================================================================

    /// `reserve(n)` (`partial = false`) or `reserve_up_to(n)` (`partial =
    /// true`). One reservation at a time: `Reservation` borrows the ring.
    /// On a closed ring it returns `None` before looking at space. A
    /// non-partial `reserve(n)` with `n > CAPACITY` returns `None` at once
    /// and changes nothing, so it isn't a step here.
    action producerReserveN(n: int, partial: bool): bool = all {
        reserved == 0,
        items_produced < MAX_ITEMS,
        partial or n <= CAPACITY,
        if (closed) all {
            cached_head' = cached_head,
            reserved' = 0,
        } else {
            val r = reserveOutcome(tl, cached_head, hd, n, partial)
            all {
                cached_head' = r._1,
                reserved' = r._2,
            }
        },
        hd' = hd,
        tl' = tl,
        cached_tail' = cached_tail,
        written' = written,
        items_produced' = items_produced,
        initialized' = initialized,
        closed' = closed,
        close_bound' = close_bound,
    }

    action producerReserve = {
        nondet n = 1.to(CAPACITY + 1).oneOf()
        nondet partial = Bool.oneOf()
        producerReserveN(n, partial)
    }

    /// `Reservation::push`: writes the next slot of the window.
    action producerWrite = all {
        written < reserved,
        items_produced < MAX_ITEMS,
        written' = written + 1,
        items_produced' = items_produced + 1,
        initialized' = initialized.union(Set((tl + written) % CAPACITY)),
        hd' = hd,
        tl' = tl,
        cached_head' = cached_head,
        cached_tail' = cached_tail,
        reserved' = reserved,
        closed' = closed,
        close_bound' = close_bound,
    }

    /// `Reservation::commit`: publishes the slots written (possibly none)
    /// with one Release store of `tail` (INV-ORD-01). It doesn't check
    /// `closed`: a reservation made before a close may still commit.
    action producerCommit = all {
        reserved > 0,
        tl' = tl + written,
        reserved' = 0,
        written' = 0,
        hd' = hd,
        cached_head' = cached_head,
        cached_tail' = cached_tail,
        items_produced' = items_produced,
        initialized' = initialized,
        closed' = closed,
        close_bound' = close_bound,
    }

    /// `close()`, from any thread.
    action close = all {
        not(closed),
        closed' = true,
        close_bound' = tl + reserved,
        hd' = hd,
        tl' = tl,
        cached_head' = cached_head,
        cached_tail' = cached_tail,
        reserved' = reserved,
        written' = written,
        items_produced' = items_produced,
        initialized' = initialized,
    }

    // =========================================================================
    // CONSUMER
    // =========================================================================

    /// `recv(out)` with `out.len() == k`: `readable()`, then `advance` past
    /// what was copied. `readable()` reads by `cached_tail`; only when that
    /// shows nothing past `head` does it reload `tail` (Acquire, INV-ORD-02)
    /// into the cache, in the same call. It then reads up to `k` items of the
    /// window the cache shows, never past the end of the buffer, and
    /// publishes `head` (Release, INV-ORD-02). It may read nothing.
    action consumerRecvN(k: int): bool = {
        val ct = if (cached_tail <= hd) tl else cached_tail
        val n = min(k, readWindowLen(hd, ct))
        all {
            1 <= k,
            cached_tail' = ct,
            hd' = hd + n,
            initialized' = initialized.exclude(slotsOf(hd, hd + n)),
            tl' = tl,
            cached_head' = cached_head,
            reserved' = reserved,
            written' = written,
            items_produced' = items_produced,
            closed' = closed,
            close_bound' = close_bound,
        }
    }

    action consumerRecv = {
        nondet k = 1.to(CAPACITY).oneOf()
        consumerRecvN(k)
    }

    /// `consume_up_to(max)` (and `consume_batch`, `max = CAPACITY`): loads
    /// `tail` (Acquire), drains `min(tl - hd, max)` items, publishes `head`.
    /// Leaves `cached_tail` alone, so it may now trail `hd`.
    action consumerDrainN(max: int): bool = all {
        hd < tl,
        val k = min(tl - hd, max)
        all {
            hd' = hd + k,
            initialized' = initialized.exclude(slotsOf(hd, hd + k)),
        },
        tl' = tl,
        cached_head' = cached_head,
        cached_tail' = cached_tail,
        reserved' = reserved,
        written' = written,
        items_produced' = items_produced,
        closed' = closed,
        close_bound' = close_bound,
    }

    action consumerDrain = {
        nondet max = 1.to(CAPACITY).oneOf()
        consumerDrainN(max)
    }

    // =========================================================================
    // SPECIFICATION
    // =========================================================================

    action step = any {
        producerReserve,
        producerWrite,
        producerCommit,
        close,
        consumerRecv,
        consumerDrain,
    }

    /// `close`, but only once the producer has written half its items.
    action closeLate = all {
        items_produced >= MAX_ITEMS / 2,
        close,
    }

    /// For the MBT traces only: `step` with `closeLate` for `close`. A random
    /// trace picks `close` early otherwise, and spends the rest of its steps
    /// on a closed ring. Model checking uses `step`, which closes anywhere.
    action stepLateClose = any {
        producerReserve,
        producerWrite,
        producerCommit,
        closeLate,
        consumerRecv,
        consumerDrain,
    }

    /// For the MBT traces only: the producer moves more often than the
    /// consumer and nothing closes the ring, so it fills up and the producer
    /// meets a full ring. The consumer may move in one step of four.
    action stepProducerHeavy = {
        nondet turn = 1.to(4).oneOf()
        any {
            producerReserve,
            producerWrite,
            producerCommit,
            all { turn == 1, consumerRecv },
            all { turn == 1, consumerDrain },
        }
    }

    // =========================================================================
    // TESTS (for quint test)
    // =========================================================================

    action stutter = all {
        hd' = hd,
        tl' = tl,
        cached_head' = cached_head,
        cached_tail' = cached_tail,
        reserved' = reserved,
        written' = written,
        items_produced' = items_produced,
        initialized' = initialized,
        closed' = closed,
        close_bound' = close_bound,
    }

    /// Writes and commits `k` items in one reservation of `k` (k <= free, no wrap).
    run sendTest = {
        init
        .then(producerReserveN(3, false))
        .then(producerWrite).then(producerWrite).then(producerWrite)
        .then(producerCommit)
        .then(all {
            assert(tl == 3),
            assert(initialized == Set(0, 1, 2)),
            assert(safetyInvariant),
            stutter,
        })
    }

    run initSatisfiesInvariantTest = init.then(all { assert(safetyInvariant), stutter })

    /// A commit publishes only what was written.
    run commitPublishesWrittenOnlyTest = {
        init
        .then(producerReserveN(3, false))
        .then(producerWrite)
        .then(all { assert(initializedRange), assert(initialized == Set(0)), stutter })
        .then(producerCommit)
        .then(all {
            assert(tl == 1),
            assert(reserved == 0),
            assert(initialized == Set(0)),
            stutter,
        })
    }

    /// The window stops at the end of the buffer: at tl = 2 of 4, a
    /// reservation of 3 holds 2 slots.
    run reserveStopsAtBufferEndTest = {
        init
        .then(producerReserveN(2, false)).then(producerWrite).then(producerWrite).then(producerCommit)
        .then(consumerDrainN(2))
        .then(producerReserveN(3, false))
        .then(all {
            assert(reserved == 2),
            assert(reservationContiguous),
            stutter,
        })
    }

    /// A full ring by the cached head: the producer refreshes, and a
    /// non-partial reservation larger than the free space fails while a
    /// partial one takes what is free.
    run partialReservationTest = {
        init
        .then(producerReserveN(4, false))
        .then(producerWrite).then(producerWrite).then(producerWrite).then(producerWrite)
        .then(producerCommit)
        .then(consumerDrainN(1))
        // cached_head is still 0, so the ring looks full; head is 1.
        .then(producerReserveN(2, false))
        .then(all {
            assert(reserved == 0),
            assert(cached_head == 1),
            stutter,
        })
        .then(producerReserveN(2, true))
        .then(all {
            assert(reserved == 1),
            assert(reservationDisjoint),
            stutter,
        })
    }

    /// After a direct consume, `cached_tail` trails `head` (#17's state);
    /// `recv` then reloads `tail` instead of reading by the stale cache.
    run cachedTailTrailsHeadTest = {
        init
        .then(producerReserveN(1, false)).then(producerWrite).then(producerCommit)
        .then(consumerRecvN(1))
        .then(all { assert(cached_tail == 1), assert(hd == 1), stutter })
        .then(producerReserveN(2, false)).then(producerWrite).then(producerWrite).then(producerCommit)
        .then(consumerDrainN(4))
        .then(all {
            assert(hd == 3),
            assert(cached_tail < hd),
            assert(readWindowLen(hd, cached_tail) == 0),
            stutter,
        })
        .then(producerReserveN(1, false)).then(producerWrite).then(producerCommit)
        .then(consumerRecvN(4))
        .then(all { assert(cached_tail == 4), assert(hd == 4), stutter })
    }

    /// `recv` reads only up to the cached tail, even when more is published.
    run readByCachedTailTest = {
        init
        .then(producerReserveN(2, false)).then(producerWrite).then(producerWrite).then(producerCommit)
        .then(consumerRecvN(1))
        .then(all { assert(cached_tail == 2), assert(hd == 1), stutter })
        .then(producerReserveN(1, false)).then(producerWrite).then(producerCommit)
        .then(consumerRecvN(4))
        .then(all {
            assert(tl == 3),
            assert(hd == 2),
            assert(cached_tail == 2),
            assert(initialized == Set(2)),
            stutter,
        })
    }

    /// `recv` stops at the end of the buffer, then continues from slot 0.
    run recvStopsAtBufferEndTest = {
        init
        .then(producerReserveN(3, false)).then(producerWrite).then(producerWrite).then(producerWrite).then(producerCommit)
        .then(consumerDrainN(3))
        .then(producerReserveN(4, true)).then(producerWrite).then(producerCommit)
        .then(producerReserveN(2, false)).then(producerWrite).then(producerWrite).then(producerCommit)
        .then(consumerRecvN(4))
        .then(all { assert(hd == 4), assert(cached_tail == 6), stutter })
        .then(consumerRecvN(4))
        .then(all { assert(hd == 6), assert(initialized == Set()), stutter })
    }

    /// A closed ring refuses new reservations, but one made before the close
    /// still commits.
    run closeLetsOutstandingCommitTest = {
        init
        .then(producerReserveN(2, false))
        .then(producerWrite)
        .then(close)
        .then(producerWrite)
        .then(producerCommit)
        .then(all { assert(tl == 2), assert(closedNoNewReservations), stutter })
        .then(producerReserveN(1, false))
        .then(all { assert(reserved == 0), stutter })
    }

    /// Wrap-around: slots are reused after the consumer frees them.
    run initializedRangeWrapAroundTest = {
        init
        .then(producerReserveN(4, false))
        .then(producerWrite).then(producerWrite).then(producerWrite).then(producerWrite)
        .then(producerCommit)
        .then(consumerDrainN(2))
        .then(producerReserveN(2, false))
        .then(producerWrite).then(producerWrite)
        .then(producerCommit)
        .then(all {
            assert(initialized == Set(0, 1, 2, 3)),
            assert(tl == 6),
            assert(hd == 2),
            assert(safetyInvariant),
            stutter,
        })
    }
}
