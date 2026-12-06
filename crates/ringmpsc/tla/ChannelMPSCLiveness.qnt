// Liveness of the MPSC channel model (ChannelMPSC.qnt): every committed
// item is consumed, even though the consumer parks when it finds nothing
// and producers skip the wake-up while it runs (INV-CH-06).
//
// In its own module, as RingSPSCLiveness.qnt, so the safety module stays
// loadable without `leadsTo`.
//
// Run with (Quint >= 0.32.0, JDK 21+):
//   quint verify ChannelMPSCLiveness.qnt --main=ChannelMPSCLiveness \
//       --temporal=committedItemsConsumed --backend=tlc

module ChannelMPSCLiveness {
    import ChannelMPSC.* from "./ChannelMPSC"

    val vars = (
        count, reg_closed, pc, pid, sent, tail_mem, tail_buf, hd, ring_closed,
        closer, close_count, close_next, chan_closed,
        cpc, cnt, ci, found, flag_mem, flag_buf, cflag, permit,
    )

    /// A consumer that can run does: if some consumer step stays possible,
    /// one happens. A parked consumer with no notify pending has no step,
    /// so this doesn't wake it; only a notify does.
    temporal consumerFair = weakFair(consumerStep, vars)

    /// Producers keep going until they finish, so each calls
    /// `producer_should_wake` after its commit.
    temporal producersFair = weakFair(producerStep, vars)

    /// Stores reach memory eventually.
    temporal flushFair = weakFair(flushStep, vars)

    /// Every producer has finished: registered and sent all, or failed.
    val producersDone: bool = PRODUCERS.forall(p => pc.get(p) == "done")

    /// The consumer has taken every committed item.
    val allConsumed: bool = registered.forall(i => hd.get(i) == ownTail(i))

    /// Once the producers are done, the consumer takes every item they
    /// committed. A lost wake-up breaks this: the consumer stays parked with
    /// items in a ring and no notify coming. `close` needs no fairness: the
    /// property holds whether or not the channel is ever closed.
    temporal committedItemsConsumed =
        (consumerFair and producersFair and flushFair).implies(
            producersDone.leadsTo(allConsumed)
        )
}
