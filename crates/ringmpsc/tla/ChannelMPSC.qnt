// Quint specification of the MPSC channel around the rings (#63, item 6):
// producer registration and `close` (INV-CH-04), and the `WakeFlag`
// handshake that lets a consumer park without losing a wake-up (INV-CH-06).
//
// Each ring is reduced to its published `tail` and the consumer's `head`;
// the ring protocol itself is RingSPSC.qnt. What this module adds:
//
//   - Producers register: each claims the next ring id while the registry
//     is open and below MAX_PRODUCERS, or fails.
//   - `close` sets the registry's closed bit (reading the count in the same
//     read-modify-write), closes the rings it counted, one by one, and only
//     then sets the channel's `closed` flag.
//   - After each commit a producer calls `producer_should_wake` (fence, then
//     load the flag) and notifies the consumer if the flag is set.
//   - The consumer runs as `RingReceiver::poll_next` does: mark itself
//     awake, drain every registered ring; if it found nothing, set the flag
//     (`consumer_will_park`: store, then fence), recheck every ring, and
//     park unless the recheck found items. A parked consumer runs again
//     when notified. A notify that comes before it parks is kept, as by
//     `tokio::sync::Notify`'s permit.
//
// Memory. An interleaving model is sequentially consistent, which would
// make the fences meaningless. So the two stores of the handshake, a
// producer's `tail` and the consumer's flag, go into a store buffer first
// and reach memory in a later step (`flushTail`, `flushFlag`). A load by
// another thread reads memory. A fence waits until its own thread's buffer
// is empty. That is the store-buffering reordering the two `SeqCst` fences
// exist to stop: with either fence removed (PRODUCER_FENCE or
// CONSUMER_FENCE = false), both loads can read the old values and the
// consumer parks with an item no one will tell it about.
//
// Run with:
//   quint test ChannelMPSC.qnt --main=ChannelMPSC
//   quint verify ChannelMPSC.qnt --main=ChannelMPSC --invariant=safetyInvariant --backend=tlc
// Liveness: ChannelMPSCLiveness.qnt.

module ChannelMPSC {
    // =========================================================================
    // CONSTANTS
    // =========================================================================

    /// Threads that try to register; one more than the channel takes, so a
    /// registration can fail on the limit.
    val N_PRODUCERS = 3

    /// `max_producers`: rings in the channel.
    val MAX_PRODUCERS = 2

    /// Items each registered producer sends.
    val ITEMS = 2

    /// The fence in `producer_should_wake`, between the commit and the load
    /// of the flag. Set to false to see the lost wake-up.
    val PRODUCER_FENCE = true

    /// The fence in `consumer_will_park`, between setting the flag and the
    /// recheck. Set to false to see the lost wake-up.
    val CONSUMER_FENCE = true

    val PRODUCERS = 0.to(N_PRODUCERS - 1)
    val RINGS = 0.to(MAX_PRODUCERS - 1)

    /// An empty store buffer, or an unregistered producer's ring id.
    val NONE = -1

    // =========================================================================
    // STATE
    // =========================================================================

    // --- Registry (one word: count and closed bit) ---
    var count: int
    var reg_closed: bool

    // --- Producers ---
    /// "unregistered", "ready" (may commit), "checking" (committed, about to
    /// call `producer_should_wake`), "done" (finished, or failed to register
    /// or to push on a closed ring).
    var pc: int -> str
    var pid: int -> int
    var sent: int -> int

    // --- Rings ---
    /// `tail` as other threads see it.
    var tail_mem: int -> int
    /// The ring's producer's store of `tail` not yet visible; NONE if none.
    var tail_buf: int -> int
    var hd: int -> int
    var ring_closed: int -> bool

    // --- close() ---
    /// "idle", "closing" (closing rings), "done".
    var closer: str
    var close_count: int
    var close_next: int
    var chan_closed: bool

    // --- Consumer and wake flag ---
    /// "start", "drain", "willPark", "fence", "recheck", "parked".
    var cpc: str
    /// Registry count read at the start of a pass over the rings.
    var cnt: int
    /// Next ring of the pass.
    var ci: int
    /// The pass found items.
    var found: bool
    /// The flag as producers see it.
    var flag_mem: int
    /// The consumer's store of the flag not yet visible; NONE if none.
    var flag_buf: int
    /// The value the consumer last stored (`WakeConsumerImpl::parked`).
    var cflag: int
    /// A notify the consumer hasn't taken yet (the `Notify` permit).
    var permit: bool

    // =========================================================================
    // HELPERS
    // =========================================================================

    /// `tail` as the ring's producer sees it: its own pending store first.
    def ownTail(i: int): int =
        if (tail_buf.get(i) != NONE) tail_buf.get(i) else tail_mem.get(i)

    /// The registered ring ids.
    def registered: Set[int] = 0.to(count - 1)

    // =========================================================================
    // INVARIANTS
    // =========================================================================

    /// INV-CH-04: never more producers than rings, not even for an instant.
    val registryBound: bool = 0 <= count and count <= MAX_PRODUCERS

    /// INV-CH-01: each registered producer has its own ring.
    val idsUnique: bool = PRODUCERS.forall(p => PRODUCERS.forall(q =>
        (p != q and pid.get(p) != NONE) implies pid.get(p) != pid.get(q)))
        and PRODUCERS.forall(p => pid.get(p) == NONE or pid.get(p) < count)

    /// INV-CH-04: once the registry is closed, no registration succeeds, so
    /// `close` saw every registered producer.
    val noRegistrationAfterClose: bool = reg_closed implies count == close_count

    /// INV-CH-04: the channel reports closed only once every registered
    /// producer's ring is closed.
    val channelClosedAfterRings: bool =
        chan_closed implies registered.forall(i => ring_closed.get(i))

    /// INV-CH-06: no lost wake-up. The consumer is never parked, with no
    /// notify pending, while a committed item waits and no producer is left
    /// to check the flag.
    val noLostWakeup: bool = not(and {
        cpc == "parked",
        not(permit),
        registered.exists(i => ownTail(i) > hd.get(i)),
        PRODUCERS.forall(p => pc.get(p) != "checking"),
    })

    /// The consumer reads only what is published, and only once.
    val consumedPublished: bool = RINGS.forall(i =>
        0 <= hd.get(i) and hd.get(i) <= tail_mem.get(i) and tail_mem.get(i) <= ownTail(i))

    val safetyInvariant: bool = and {
        registryBound,
        idsUnique,
        noRegistrationAfterClose,
        channelClosedAfterRings,
        noLostWakeup,
        consumedPublished,
    }

    // =========================================================================
    // INITIAL STATE
    // =========================================================================

    action init = all {
        count' = 0,
        reg_closed' = false,
        pc' = PRODUCERS.mapBy(_ => "unregistered"),
        pid' = PRODUCERS.mapBy(_ => NONE),
        sent' = PRODUCERS.mapBy(_ => 0),
        tail_mem' = RINGS.mapBy(_ => 0),
        tail_buf' = RINGS.mapBy(_ => NONE),
        hd' = RINGS.mapBy(_ => 0),
        ring_closed' = RINGS.mapBy(_ => false),
        closer' = "idle",
        close_count' = 0,
        close_next' = 0,
        chan_closed' = false,
        cpc' = "start",
        cnt' = 0,
        ci' = 0,
        found' = false,
        flag_mem' = 0,
        flag_buf' = NONE,
        cflag' = 0,
        permit' = false,
    }

    // =========================================================================
    // UNCHANGED GROUPS
    // =========================================================================

    action registryUnchanged = all { count' = count, reg_closed' = reg_closed }
    action producersUnchanged = all { pc' = pc, pid' = pid, sent' = sent }
    action ringsUnchanged = all {
        tail_mem' = tail_mem, tail_buf' = tail_buf, hd' = hd, ring_closed' = ring_closed,
    }
    action closerUnchanged = all {
        closer' = closer, close_count' = close_count, close_next' = close_next, chan_closed' = chan_closed,
    }
    action consumerUnchanged = all {
        cpc' = cpc, cnt' = cnt, ci' = ci, found' = found,
        flag_mem' = flag_mem, flag_buf' = flag_buf, cflag' = cflag, permit' = permit,
    }

    // =========================================================================
    // PRODUCERS
    // =========================================================================

    /// `Channel::register`: one CAS on the registry word. Claims the next id
    /// unless the registry is closed or full.
    action register(p: int): bool = all {
        pc.get(p) == "unregistered",
        if (reg_closed or count == MAX_PRODUCERS) all {
            pc' = pc.set(p, "done"),
            pid' = pid,
            count' = count,
        } else all {
            pc' = pc.set(p, "ready"),
            pid' = pid.set(p, count),
            count' = count + 1,
        },
        sent' = sent,
        reg_closed' = reg_closed,
        ringsUnchanged,
        closerUnchanged,
        consumerUnchanged,
    }

    /// `push`: on a closed ring it fails and the producer stops; otherwise
    /// the commit's Release store of `tail` enters the store buffer.
    action commit(p: int): bool = all {
        pc.get(p) == "ready",
        sent.get(p) < ITEMS,
        val i = pid.get(p)
        if (ring_closed.get(i)) all {
            pc' = pc.set(p, "done"),
            sent' = sent,
            tail_buf' = tail_buf,
        } else all {
            pc' = pc.set(p, "checking"),
            sent' = sent.set(p, sent.get(p) + 1),
            tail_buf' = tail_buf.set(i, ownTail(i) + 1),
        },
        pid' = pid,
        tail_mem' = tail_mem,
        hd' = hd,
        ring_closed' = ring_closed,
        registryUnchanged,
        closerUnchanged,
        consumerUnchanged,
    }

    /// `producer_should_wake`: fence (wait for this producer's store to
    /// reach memory), load the flag, notify if it is set.
    action check(p: int): bool = all {
        pc.get(p) == "checking",
        PRODUCER_FENCE implies tail_buf.get(pid.get(p)) == NONE,
        pc' = pc.set(p, if (sent.get(p) == ITEMS) "done" else "ready"),
        permit' = (permit or flag_mem == 1),
        pid' = pid,
        sent' = sent,
        registryUnchanged,
        ringsUnchanged,
        closerUnchanged,
        cpc' = cpc, cnt' = cnt, ci' = ci, found' = found,
        flag_mem' = flag_mem, flag_buf' = flag_buf, cflag' = cflag,
    }

    action producerStep = {
        nondet p = PRODUCERS.oneOf()
        any { register(p), commit(p), check(p) }
    }

    // =========================================================================
    // MEMORY
    // =========================================================================

    /// A producer's pending `tail` store reaches memory.
    action flushTail(i: int): bool = all {
        tail_buf.get(i) != NONE,
        tail_mem' = tail_mem.set(i, tail_buf.get(i)),
        tail_buf' = tail_buf.set(i, NONE),
        hd' = hd,
        ring_closed' = ring_closed,
        registryUnchanged,
        producersUnchanged,
        closerUnchanged,
        consumerUnchanged,
    }

    /// The consumer's pending flag store reaches memory.
    action flushFlag = all {
        flag_buf != NONE,
        flag_mem' = flag_buf,
        flag_buf' = NONE,
        cpc' = cpc, cnt' = cnt, ci' = ci, found' = found, cflag' = cflag, permit' = permit,
        registryUnchanged,
        producersUnchanged,
        ringsUnchanged,
        closerUnchanged,
    }

    action flushStep = {
        nondet i = RINGS.oneOf()
        any { flushTail(i), flushFlag }
    }

    // =========================================================================
    // close()
    // =========================================================================

    /// `registry.close()`: one `fetch_or` sets the closed bit and returns the
    /// count, so every producer that registered is counted and every later
    /// registration fails.
    action closeStart = all {
        closer == "idle",
        reg_closed' = true,
        close_count' = count,
        close_next' = 0,
        closer' = "closing",
        count' = count,
        chan_closed' = chan_closed,
        producersUnchanged,
        ringsUnchanged,
        consumerUnchanged,
    }

    /// Close the counted rings one at a time, then set the channel flag.
    action closeNext = all {
        closer == "closing",
        if (close_next < close_count) all {
            ring_closed' = ring_closed.set(close_next, true),
            close_next' = close_next + 1,
            closer' = closer,
            chan_closed' = chan_closed,
        } else all {
            ring_closed' = ring_closed,
            close_next' = close_next,
            closer' = "done",
            chan_closed' = true,
        },
        close_count' = close_count,
        tail_mem' = tail_mem,
        tail_buf' = tail_buf,
        hd' = hd,
        registryUnchanged,
        producersUnchanged,
        consumerUnchanged,
    }

    action closeStep = any { closeStart, closeNext }

    // =========================================================================
    // CONSUMER
    // =========================================================================

    /// The consumer's store of the flag (`WakeConsumerImpl` writes only on a
    /// change).
    def storeFlag(v: int): (int, int) =
        if (cflag != v) (v, v) else (flag_buf, cflag)

    /// Start of `poll_next`: `consumer_is_awake`, then a pass over the rings
    /// registered now.
    action consumerStart = all {
        cpc == "start",
        val s = storeFlag(0)
        all { flag_buf' = s._1, cflag' = s._2 },
        cpc' = "drain",
        cnt' = count,
        ci' = 0,
        found' = false,
        flag_mem' = flag_mem,
        permit' = permit,
        registryUnchanged,
        producersUnchanged,
        ringsUnchanged,
        closerUnchanged,
    }

    /// Drain (or, after the fence, recheck) one ring: take every item whose
    /// `tail` store is visible.
    action consumerVisit = all {
        cpc == "drain" or cpc == "recheck",
        ci < cnt,
        val v = tail_mem.get(ci)
        all {
            hd' = hd.set(ci, v),
            found' = (found or v > hd.get(ci)),
        },
        ci' = ci + 1,
        cpc' = cpc,
        cnt' = cnt,
        flag_mem' = flag_mem, flag_buf' = flag_buf, cflag' = cflag, permit' = permit,
        tail_mem' = tail_mem,
        tail_buf' = tail_buf,
        ring_closed' = ring_closed,
        registryUnchanged,
        producersUnchanged,
        closerUnchanged,
    }

    /// End of a pass. After a drain: run again if it found items, else get
    /// ready to park. After the recheck: run again (`consumer_is_awake`, at
    /// the next start) if it found items, else park.
    action consumerPassDone = all {
        cpc == "drain" or cpc == "recheck",
        ci == cnt,
        cpc' = if (found) "start" else if (cpc == "drain") "willPark" else "parked",
        cnt' = cnt, ci' = ci, found' = found,
        flag_mem' = flag_mem, flag_buf' = flag_buf, cflag' = cflag, permit' = permit,
        registryUnchanged,
        producersUnchanged,
        ringsUnchanged,
        closerUnchanged,
    }

    /// `consumer_will_park`: set the flag (into the store buffer).
    action consumerWillPark = all {
        cpc == "willPark",
        val s = storeFlag(1)
        all { flag_buf' = s._1, cflag' = s._2 },
        cpc' = "fence",
        cnt' = cnt, ci' = ci, found' = found,
        flag_mem' = flag_mem, permit' = permit,
        registryUnchanged,
        producersUnchanged,
        ringsUnchanged,
        closerUnchanged,
    }

    /// The fence in `consumer_will_park` (wait for the flag store to reach
    /// memory), then start the recheck over the rings registered now.
    action consumerFence = all {
        cpc == "fence",
        CONSUMER_FENCE implies flag_buf == NONE,
        cpc' = "recheck",
        cnt' = count,
        ci' = 0,
        found' = false,
        flag_mem' = flag_mem, flag_buf' = flag_buf, cflag' = cflag, permit' = permit,
        registryUnchanged,
        producersUnchanged,
        ringsUnchanged,
        closerUnchanged,
    }

    /// A parked consumer takes a notify and runs again.
    action consumerWake = all {
        cpc == "parked",
        permit,
        permit' = false,
        cpc' = "start",
        cnt' = cnt, ci' = ci, found' = found,
        flag_mem' = flag_mem, flag_buf' = flag_buf, cflag' = cflag,
        registryUnchanged,
        producersUnchanged,
        ringsUnchanged,
        closerUnchanged,
    }

    action consumerStep = any {
        consumerStart,
        consumerVisit,
        consumerPassDone,
        consumerWillPark,
        consumerFence,
        consumerWake,
    }

    // =========================================================================
    // SPECIFICATION
    // =========================================================================

    action step = any {
        producerStep,
        flushStep,
        closeStep,
        consumerStep,
    }

    // =========================================================================
    // TESTS (for quint test)
    // =========================================================================

    action stutter = all {
        registryUnchanged,
        producersUnchanged,
        ringsUnchanged,
        closerUnchanged,
        consumerUnchanged,
    }

    run initSatisfiesInvariantTest = init.then(all { assert(safetyInvariant), stutter })

    /// The third producer finds the registry full.
    run registerFailsWhenFullTest = {
        init
        .then(register(0)).then(register(1)).then(register(2))
        .then(all {
            assert(count == 2),
            assert(pid.get(0) == 0 and pid.get(1) == 1 and pid.get(2) == NONE),
            assert(pc.get(2) == "done"),
            stutter,
        })
    }

    /// A registration after `close` fails; `close` closes the rings it
    /// counted before the channel reports closed.
    run closeTest = {
        init
        .then(register(0))
        .then(closeStart)
        .then(register(1))
        .then(all { assert(pc.get(1) == "done"), assert(count == 1), assert(not(chan_closed)), stutter })
        .then(closeNext)
        .then(all { assert(ring_closed.get(0)), assert(not(chan_closed)), stutter })
        .then(closeNext)
        .then(all { assert(chan_closed), assert(channelClosedAfterRings), stutter })
        .then(commit(0))
        .then(all { assert(pc.get(0) == "done"), assert(sent.get(0) == 0), stutter })
    }

    /// The consumer's flag reaches memory before its recheck; a producer
    /// whose commit the recheck missed sees the flag and notifies.
    run wakeAfterParkTest = {
        init
        .then(register(0))
        .then(consumerStart)
        .then(consumerVisit).then(consumerPassDone)   // drained ring 0: empty
        .then(consumerWillPark).then(flushFlag).then(consumerFence)
        .then(consumerVisit).then(consumerPassDone)   // recheck: empty
        .then(all { assert(cpc == "parked"), stutter })
        .then(commit(0)).then(flushTail(0)).then(check(0))
        .then(all { assert(permit), assert(noLostWakeup), stutter })
        .then(consumerWake)
        .then(consumerStart).then(consumerVisit)
        .then(all { assert(hd.get(0) == 1), stutter })
    }

    /// A commit visible before the consumer's fence is found by the recheck,
    /// so the consumer doesn't park.
    run recheckFindsCommitTest = {
        init
        .then(register(0))
        .then(consumerStart).then(consumerVisit).then(consumerPassDone)
        .then(commit(0)).then(flushTail(0))
        .then(consumerWillPark).then(flushFlag).then(consumerFence)
        .then(consumerVisit).then(consumerPassDone)
        .then(all { assert(cpc == "start"), assert(hd.get(0) == 1), stutter })
    }
}
