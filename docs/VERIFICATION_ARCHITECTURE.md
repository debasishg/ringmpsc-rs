# Verification Architecture

How the verification tools in this workspace divide the work: what each one checks, what it checks it *against*, and where the gaps between them are.

No single tool covers everything. Quint checks the design but not the code. Miri checks the code but only on the inputs a test gives it. Verus proves properties for all inputs, but only of what it has a model of. Lean proves properties of the production `window.rs` itself, for all inputs, but only of that pure arithmetic. Each layer below covers part of what the others miss.

## The layers

```mermaid
flowchart TB
    subgraph DESIGN["1 · Design: is the protocol right?"]
        direction LR
        QS["<b>Quint</b> · RingSPSC.qnt<br/>safety invariants<br/><i>quint run, TLC, Apalache</i><br/>bounded: CAPACITY = 4"]
        QL["<b>Quint</b> · RingSPSCLiveness.qnt<br/>leadsTo, weakFair<br/><i>TLC</i><br/>bounded"]
        QC["<b>Quint</b> · ChannelMPSC.qnt (+ Liveness)<br/>registry, close, WakeFlag<br/>with store buffers<br/><i>TLC</i>, bounded"]
        VP["<b>Verus</b> · protocol.rs, slots.rs<br/>VerusSync state machines<br/><i>Z3</i><br/>every capacity"]
    end

    subgraph BRIDGE["2 · Bridge: does the code follow the design?"]
        direction LR
        MBT["<b>quint-connect</b> · quint_mbt.rs<br/>replays spec traces on a<br/>one-producer Channel's Ring<br/>and on a StackRing"]
        PT["<b>proptest</b> · property_tests.rs<br/>spec invariants, random inputs"]
        VA["<b>Verus</b> · arith.rs<br/>same bodies as ring.rs<br/>proven for every input"]
        LN["<b>Lean 4</b> · ringlean<br/>window.rs via Charon + Aeneas<br/>proven for every input"]
    end

    CODE[["<b>crates/ringmpsc</b><br/>Ring · Reservation · Channel · Consumer · Producer<br/>StackRing · StackChannel"]]

    subgraph STATIC["3 · Compile time: can misuse even be written?"]
        direction LR
        BC["<b>borrow checker</b><br/>&mut Producer, &mut Consumer"]
        CF["<b>compile_fail doctests</b><br/>pin each exclusivity rule"]
    end

    subgraph DYNAMIC["4 · Run time: does the code misbehave?"]
        direction LR
        MIRI["<b>Miri</b><br/>UB, aliasing, data races"]
        DA["<b>debug_assert!</b><br/>20 INV-* macros"]
        ST["<b>stress tests</b><br/>integration_tests.rs"]
        LOOM["<b>loom</b><br/>bounded interleavings<br/>of the real rings"]
    end

    QS -- "traces (ITF)" --> MBT
    QS -- "invariants" --> PT
    MBT --> CODE
    PT --> CODE
    VA -. "mirrors" .-> CODE
    LN -- "translates window.rs,<br/>which Ring and StackRing call" --> CODE
    VP -. "proves its own rings and channel<br/>(ring.rs, spsc.rs, channel.rs),<br/>not the production code" .-> CODE
    STATIC --> CODE
    DYNAMIC --> CODE
```

Solid arrows mean the tool checks that artifact directly. Dashed arrows mean the connection goes through a model or a manual mirror. That is where a gap can hide (see [Gaps](#gaps-between-the-layers)).

## What each tool answers

| Tool | Question it answers | Checks against | Scope | Proof or evidence? |
|---|---|---|---|---|
| **Quint**, `quint run` | Does a random walk of the protocol ever break an invariant? | `RingSPSC.qnt` | the model | evidence |
| **Quint** + TLC / Apalache | Does *any* reachable state break it? | `RingSPSC.qnt` | the model, `CAPACITY = 4`, `MAX_ITEMS = 24` | proof, for that bound |
| **Quint** liveness | If the consumer keeps running, does every item get consumed, and does a producer waiting on a stale cache get space? | `RingSPSCLiveness.qnt` | the model, bounded | proof, for that bound |
| **Quint**, channel | Can registration race `close`, or can a parked consumer miss a wake-up, even with stores delayed in a store buffer? | `ChannelMPSC.qnt`, `ChannelMPSCLiveness.qnt` | the model, 3 producers, 2 rings, 2 items each | proof, for that bound |
| **Verus** protocol | Are the invariants inductive, so they hold for every capacity and history? | `protocol.rs` | the model, unbounded | proof |
| **Verus** arithmetic | Are masking, `len`, `space` and `contiguous` right for every input? | `arith.rs` (same bodies as `ring.rs`) | a copy of the code, unbounded | proof |
| **Lean 4** (`crates/ringmpsc/lean/`) | Is the index and window arithmetic that `Ring` and `StackRing` hand to their `unsafe` code right, and panic-free, for every input? | `window.rs`, translated to Lean by Charon + Aeneas (no hand-written model) | the production arithmetic, unbounded; protocol premises (INV-SEQ-01/03/04, INV-MEM-02) assumed | proof |
| **Verus** exec rings | Is a ring with the production design memory-safe and a correct FIFO for every input, and for every interleaving of a producer and a consumer thread? | `verus/.../ring.rs` (single-threaded), `spsc.rs` (two threads, SeqCst atomics, batches) and `channel.rs` (MPSC: registration and the consumer claim), on `slots.rs` | verified rings and channel, not the production ones | proof |
| **quint-connect** | Does the real `Ring` do what the spec says, step by step? | spec traces replayed on a one-producer `Channel<u64>`, i.e. one real `Ring` | the real code | evidence |
| **proptest** | Do the spec's invariants hold on random operation sequences? | `Ring<T>`, `StackRing` | the real code | evidence |
| **borrow checker** | Can two producers, or two consumers, reach one ring at once? | the public API's signatures | the real code, all programs | proof, of exclusivity only |
| **compile_fail doctests** | Does each exclusivity rule stay enforced? | programs that must not compile | the real API | regression guard |
| **Miri** | Does this execution have UB: aliasing, uninitialized reads, data races? | the real code, per test | the real code, the inputs tested | evidence, precise |
| **loom** | Is there a thread interleaving where the orderings break? | the real `Ring`, `StackRing` and `Channel`, on loom's atomics under the `loom` feature (`src/sync.rs`) | the real code, small rings, up to 2 preemptions (3 for the commit-then-wake-flag test) | proof, for a small bound |
| **debug_assert!** | Did an invariant break in this run? | the real code, debug builds | the real code, the runs observed | evidence |
| **stress tests** | Does it survive many threads and many items? | `Channel` | the real code | evidence |
| **ringwal-sim** | Does the WAL keep acknowledged commits through faults and crashes? | `ringwal`, with simulated I/O | the WAL layer | evidence, reproducible |

## Coverage by concern

✅ covered · 🟡 partly covered · ⬜ not covered

| Concern | Quint | Verus | Lean | MBT / proptest | Borrow checker | Miri | loom | debug_assert |
|---|---|---|---|---|---|---|---|---|
| Protocol invariants (INV-SEQ, INV-INIT) | ✅ bounded | ✅ unbounded | ⬜ assumed | ✅ | ⬜ | 🟡 | 🟡 | ✅ |
| Cache soundness (`cached_head`, `cached_tail`) | ✅ bounded ¹ | ✅ | 🟡 ⁵ | 🟡 | ⬜ | 🟡 | ✅ | 🟡 ⁷ |
| Index arithmetic, wrap-around | ⬜ | ✅ | ✅ ⁶ | 🟡 | ⬜ | 🟡 | ⬜ | 🟡 |
| Liveness (no stuck items) | ✅ bounded | ⬜ | ⬜ | ⬜ | ⬜ | ⬜ | ⬜ | ⬜ |
| One producer, one consumer per ring | 🟡 one ring per producer (`idsUnique`); one consumer assumed | ✅ verified ring ⁴ | ⬜ | ⬜ | ✅ | ✅ repro | ⬜ | ⬜ |
| Memory orderings (`Acquire`/`Release`) | ⬜ | ⬜ ² | ⬜ | ⬜ | ⬜ | ✅ | ✅ replica | ⬜ |
| `SeqCst` fences (`WakeFlag` handshake) | ✅ bounded ⁸ | ⬜ ² | ⬜ | ⬜ | ⬜ | ⬜ | ✅ | ⬜ |
| Aliasing (`&mut` uniqueness, retags) | ⬜ | ⬜ | ⬜ | ⬜ | 🟡 | ✅ | ⬜ | ⬜ |
| Uninitialized reads, double free | ⬜ | 🟡 ³ | ⬜ | ⬜ | ⬜ | ✅ | ⬜ | ⬜ |

1. Both models guard the producer by `cached_head`, which is what the code reads on the fast path, and carry the invariant `cached_head <= hd` (`cachesLag` in Quint, `caches_lag` in Verus). Quint checks it at the bound; Verus proves it for every capacity.
2. Verus treats atomics as sequentially consistent. That rules out reasoning about weaker orderings.
3. Proven for the verified rings in `verus/ringmpsc-verified`: `ring.rs` (#22, single-threaded) and `spsc.rs` (#23, a producer and a consumer thread). Their slots are `PCell`s whose `PointsTo` tokens live in the protocol, so every read needs an initialized token. Not the production `Ring`.
4. In `spsc.rs`, each side's protocol tokens exist once and the halves aren't `Clone`, so a second producer or consumer can't be created. In `channel.rs`, `register` hands each ring out at most once (a compare-and-swap withdraws its permission), and the consumer claim admits at most one `ChannelConsumer` (#25). The production crate enforces the same rules with `&mut` and the runtime `Consumer` claim (#12).
5. `reserve_window_disjoint`: a reservation decided by a stale `cached_head` touches no unread slot, given INV-SEQ-04 (`cached_head ≤ head`, `tail - cached_head ≤ cap`) as premises. `commit_bound` proves that a commit keeps the second one.
6. On the production `window.rs`, every input: `slot_index`, `occupancy`, `free_space`, `write_window`, `request_len`, `reserve_window` (the producer's whole decision how much to reserve), `advance_seq`, `read_window` and `consume_count`, plus `reserve_window_disjoint` (a reservation never maps to a slot in `[head, tail)`), `commit_bound` (a commit stays within `head + cap`) and `consume_end_le_tail`. Real `u64` arithmetic and both `usize` widths; sequence wrap past `u64::MAX` is excluded by INV-SEQ-03.
7. Producer cache only: `debug_assert_cached_head_lags!` and `debug_assert_cached_head_bound!` check INV-SEQ-04 (`cached_head ≤ head`, `tail - cached_head ≤ cap`) in the `reserve` fast path of `Ring` and `StackRing`. CI runs them in an optimized build with debug assertions on. Nothing checks `cached_tail` at runtime.
8. `ChannelMPSC.qnt` gives the handshake's two stores a FIFO store buffer, so removing either `SeqCst` fence produces a lost wake-up. It models no other ordering: the rings' Release/Acquire pairs are loom's (row above).

## Quint and Verus: the overlap

Both model the same SPSC protocol. They share the four cursors (`hd`/`head`, `tl`/`tail`, both caches) and the reserve / write / commit split, guard the producer by `cached_head`, and carry the same safety invariants: bounded count, head never passes tail, and both caches lag. That is the only layer where they overlap, and there Verus is strictly stronger: it proves for every capacity what Quint checks at `CAPACITY = 4`.

| Only Quint | Only Verus |
|---|---|
| Liveness (`RingSPSCLiveness.qnt`) | The real `u64` arithmetic, with its wrap-around (`arith.rs`) |
| Conformance of the real code: `quint-connect` replays its traces on `Ring` | Abandoned reservations |
| Fast, readable counterexample traces from `quint run` | Slot disjointness and distinctness as proven properties |
| `close`, partial reservations, and windows that stop at the end of the buffer | |

Both models are maintained by hand, so they can drift. When they disagree on safety, the Verus proof is the authority.

## Gaps between the layers

```mermaid
flowchart LR
    Q["Quint model"] -->|"quint-connect<br/>replays traces"| R["real Ring"]
    VP["Verus protocol + ring.rs"] -.->|"gap: verifies its own ring,<br/>not the production one"| R
    VA["Verus arith.rs"] -.->|"gap: bodies copied by hand"| R
    LN["Lean ringlean"] -->|"translates the real window.rs;<br/>gap: protocol premises assumed"| R
    L["loom"] -->|"runs the real Ring;<br/>gap: small bound"| R
    M["Miri"] -->|"runs the real code,<br/>but only tested inputs"| R
```

| Gap | Risk | Mitigation |
|---|---|---|
| Verus verifies its own exec ring (`ring.rs`, `spsc.rs`), not the production `Ring` | the production code drifts from the verified design | phase 7 (#26): the same Quint traces (`verus/.../tests/mbt.rs`) and a differential property test (`tests/differential.rs`) run on both rings and a model at once. The differential test already found two places the verified ring behaved differently (`consume_up_to`, `reserve`), now aligned. Whether the verified ring replaces production is still open in #26. |
| `arith.rs` copies `ring.rs` bodies by hand | the two drift apart | review both together; once the exec ring is verified, it calls the verified functions directly. The Lean proofs have no such copy: they are generated from `window.rs`, which `Ring` and `StackRing` call, and `check.sh --check-generated` fails if the generated Lean is stale |
| Lean proves `window.rs` given its premises (INV-SEQ-01/03/04, INV-MEM-02), not the premises themselves | a premise the ring doesn't actually keep would void a theorem | INV-SEQ-01/03 and INV-MEM-02 are protocol invariants covered by Verus, Quint and MBT. INV-SEQ-04's bound is proved to survive a commit (`commit_bound`), and both its parts are checked by Quint (`cachesLag`, `cacheBound`; Verus covers only the lag) and by `debug_assert!` macros, which CI runs in an optimized build with debug assertions on. `// Safety:` comments cite the theorems they use, and `check.sh` checks each citation names a proved theorem |
| loom explores small rings (2–4 slots, 3–5 items) and at most 2 preemptions (3 for the commit-then-wake-flag test) | an ordering bug that needs a longer schedule | `scripts/loom-mutation-check.sh` checks that each Release/Acquire on `tail`, `head` and the `closed` flags (29) is needed by some test at this bound; Quint covers the protocol unbounded |
| Miri sees only the executions a test drives | a bug on an untested path | Miri runs targeted repros, and Verus covers the paths no test reaches |
| Quint compares unbounded integers | wrap-around bugs are invisible to it | Verus `arith.rs` checks the real `u64` arithmetic |

## Which tool caught which bug

| Issue | Bug | Surfaced by | Confirmed by | Guarded by |
|---|---|---|---|---|
| #5 | producer/consumer data race from whole-buffer retags | Miri (Tree Borrows) | Miri | `miri_overlap_test.rs` |
| #7 | one producer, two overlapping reservations | code review | Miri | `compile_fail` doctest on `Producer::reserve` |
| #13 | two consumers drain one ring: double free | code review, while planning the Verus model | Miri (both borrow models) | `Consumer` handle, `miri_double_consumer_test.rs`, `compile_fail` doctests |
| #14 | `Ring::advance(n)` past `tail` in release (and a wrapping `n` that moved `head` backwards in every build) | code review | Miri `--release` | `assert_head_not_past_tail!`, on in every profile; `should_panic` tests for `Ring` and `StackRing` |
| #15 | `StackRing::commit` publishes unwritten slots | code review | Miri | `commit` is `unsafe fn` on `StackRing` and `StackProducer`; `compile_fail` doctests |
| #17 | `readable()` returns unwritten slots after `consume_batch*` | **Verus**: the protocol needs `head < cached_tail` | Miri | Miri regression tests, a mixed-API property test against a FIFO model, and `arith::readable_avail` (the old logic fails its proof) |
| #32 | `Reservation::commit` publishes slots the caller never wrote (heap ring, safe code) | **Verus**: the batch protocol's `produce_end` needs an initialized token per published slot | Miri | `Reservation` counts writes and commits only that prefix (the verified design); Miri regression tests; a doctest that commit-without-write publishes nothing; a `compile_fail` doctest that the raw slots aren't reachable |
| #76 | `commit` and `recv` still borrow slots they have handed to the other thread | Miri (Stacked Borrows), in a metrics test | Miri | `Reservation` holds a raw pointer (INV-RES-04); `miri_overlap_test.rs` |

Every bug that reached code so far was UB that only Miri could *confirm*. But most were *found* by asking what the type system or the model would need to hold. #17 is the clearest case: no test reached it, the Quint model of the time couldn't express it (it can since #63), and it surfaced only because the Verus proof wouldn't go through without an assumption the code didn't make. Once it was known, a property test that mixes the consumer APIs against a FIFO model found it in its first cases. That test is the guard now.

## Running each layer

| Layer | Command |
|---|---|
| Quint simulation | `quint run crates/ringmpsc/tla/RingSPSC.qnt --main=RingSPSC --invariant=safetyInvariant` |
| Quint exhaustive | `quint verify crates/ringmpsc/tla/RingSPSC.qnt --main=RingSPSC --invariant=safetyInvariant --backend=tlc` |
| Quint liveness | `quint verify crates/ringmpsc/tla/RingSPSCLiveness.qnt --main=RingSPSCLiveness --temporal=eventuallyConsumed --backend=tlc` (and `--temporal=producerProgress`) |
| Quint channel model | `quint verify crates/ringmpsc/tla/ChannelMPSC.qnt --main=ChannelMPSC --invariant=safetyInvariant --backend=tlc`; `quint verify crates/ringmpsc/tla/ChannelMPSCLiveness.qnt --main=ChannelMPSCLiveness --temporal=committedItemsConsumed --backend=tlc` |
| Model-based testing | `cargo test -p ringmpsc-rs --test quint_mbt --features quint-mbt --release` |
| proptest, stress, unit, doctests | `cargo test --workspace --release` |
| Miri | `cargo +nightly-2026-09-17 miri test -p ringmpsc-rs --features stack-ring --test miri_tests` (also `consume_panic_tests`, and `miri_overlap_test`, `miri_double_consumer_test` and `miri_stack_overlap_test`, which need `MIRIFLAGS="-Zmiri-preemption-rate=0.1"`; for Tree Borrows add `-Zmiri-tree-borrows` to the same `MIRIFLAGS`) |
| loom | `cargo test -p ringmpsc-rs --features loom,stack-ring --test loom_tests --release` |
| Verus | `cd verus/ringmpsc-verified && cargo verus focus` (needs a Verus release on `PATH`; see its README) |
| Lean 4 (`window.rs`) | `crates/ringmpsc/lean/scripts/check.sh --check-generated` (needs the pinned Aeneas release; see `crates/ringmpsc/lean/README.md`) |
| WAL simulation | `cargo test -p ringwal-sim` |

CI runs every layer above on each pull request and push to `main` except Quint simulation and Verus (#26), and each of its jobs is a required check on `main`:

| Workflow | Job | Runs |
|---|---|---|
| `ci.yml` | `rust` | clippy; workspace tests; ringmpsc with `stack-ring`, with `numa` (huge pages reserved) and with debug assertions |
| `verify.yml` | `loom` | loom tests and the loom mutation check |
| `verify.yml` | `miri (stacked borrows)`, `miri (tree borrows)` | all five Miri test files; the threaded ones with several seeds |
| `verify.yml` | `quint` | the five `quint verify` checks and the model-based tests, also with debug assertions on |
| `lean.yml` | `proofs` | `check.sh --check-generated` |
