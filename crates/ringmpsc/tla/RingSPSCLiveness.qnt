// Liveness properties of the SPSC ring model (RingSPSC.qnt).
//
// They live in their own module so the safety module stays loadable by
// toolchains without `leadsTo` (Quint < 0.32.0), such as the quint-connect
// MBT pipeline.
//
// Each property states the fairness it needs. Without fairness either side
// may simply stop, and neither property could hold.
//
// Run with (Quint >= 0.32.0, JDK 21+):
//   quint verify RingSPSCLiveness.qnt --main=RingSPSCLiveness \
//       --temporal=eventuallyConsumed --backend=tlc
//   quint verify RingSPSCLiveness.qnt --main=RingSPSCLiveness \
//       --temporal=producerProgress --backend=tlc

module RingSPSCLiveness {
    import RingSPSC.* from "./RingSPSC"

    /// A consumer that keeps trying to drain does drain: if items stay
    /// available, a `consume_up_to` / `consume_batch` step eventually
    /// happens. `consumerDrain` always moves `hd`.
    temporal consumerFair = weakFair(consumerDrain, hd)

    /// A producer that keeps trying to reserve one slot does: if a
    /// `reserve(1)` that changes something (it reserves, or refreshes a stale
    /// `cached_head`) stays possible, it eventually happens.
    action producerReserveOne = producerReserveN(1, false)
    temporal producerFair = weakFair(producerReserveOne, (cached_head, reserved))

    /// The producer is finished: no reservation outstanding, and it has
    /// written everything or the ring is closed.
    val producerDone: bool = reserved == 0 and (closed or items_produced == MAX_ITEMS)

    /// Once the producer is finished, the consumer drains the ring. Holds
    /// with or without a close.
    temporal eventuallyConsumed =
        consumerFair.implies(producerDone.leadsTo(hd == tl))

    /// A producer waiting for space gets it, even if its `cached_head` is
    /// stale: the consumer drains, and the producer's next attempt reloads
    /// `head` on the slow path. Unless the ring is closed first.
    temporal producerProgress =
        (consumerFair and producerFair).implies(
            (not(closed) and reserved == 0 and items_produced < MAX_ITEMS)
                .leadsTo(reserved > 0 or closed)
        )
}
