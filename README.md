# RingMPSC-RS

A Rust workspace of high-performance, lock-free data structures built around **ring decomposition** — the idea that each producer gets a dedicated SPSC ring buffer, eliminating producer-producer contention entirely.

Originally a port of the [RingMPSC](https://github.com/boonzy00/ringmpsc) Zig implementation, the project has grown into a family of crates that apply the same principle to async streams, write-ahead logs, and distributed tracing.

## Workspace Crates

```
ringmpsc-rs/
└── crates/
    ├── ringmpsc/          Core lock-free SPSC ring + MPSC channel
    ├── ringmpsc-stream/   Async Stream/Sink adapters (depends on ringmpsc)
    ├── ringwal/           Write-Ahead Log engine  (depends on ringmpsc, ringmpsc-stream)
    ├── ringwal-store/     Storage backend trait + recovery-to-store bridge (depends on ringwal)
    ├── ringwal-sim/       Deterministic simulation testing for ringwal (depends on ringwal)
    └── span_collector/    OpenTelemetry span collector example (depends on ringmpsc)
```

### Dependency Graph

```
ringmpsc  ◄── ringmpsc-stream ◄── ringwal ◄── ringwal-store
    ▲                              ▲
    └──────── span_collector       └── ringwal-sim
```

| Crate | Description | Docs |
|-------|-------------|------|
| [ringmpsc](crates/ringmpsc/) | Lock-free SPSC rings and MPSC channel with zero-copy reservation API. Heap and stack-allocated variants. | [README](crates/ringmpsc/README.md) · [spec](crates/ringmpsc/spec.md) |
| [ringmpsc-stream](crates/ringmpsc-stream/) | `futures::Stream` / `futures::Sink` adapters with backpressure, hybrid polling, and graceful shutdown. | [README](crates/ringmpsc-stream/README.md) · [spec](crates/ringmpsc-stream/spec.md) |
| [ringwal](crates/ringwal/) | Write-Ahead Log backed by per-writer SPSC rings. Group commit, segment rotation, CRC32 checksums, crash recovery. | [README](crates/ringwal/README.md) · [spec](crates/ringwal/spec.md) |
| [ringwal-store](crates/ringwal-store/) | Storage backend trait (`WalStore`) and in-memory reference implementation. Bridges WAL recovery to application state. | [spec](crates/ringwal-store/spec.md) |
| [span_collector](crates/span_collector/) | Async OpenTelemetry-compatible span collector with batching, retry, circuit breaker, and rate limiting. | [README](crates/span_collector/README.md) · [spec](crates/span_collector/spec.md) |

## Architecture

The core insight is **ring decomposition**: instead of a single shared queue, each producer owns a dedicated SPSC ring buffer.

```
Producer 1 ──→ [Ring 1] ──┐
Producer 2 ──→ [Ring 2] ──┼──→ Consumer (polls all rings)
Producer 3 ──→ [Ring 3] ──┘
```

- No producer-producer contention (each ring is single-writer)
- Consumer polls all rings sequentially on a single thread
- Per-producer FIFO ordering; no global ordering across producers
- Unbounded `u64` sequences prevent ABA (58 years to wrap at 10B msg/sec)
- 128-byte cache alignment for hot atomics (prevents false sharing)
- Batch consumption — single atomic update for N items (Disruptor pattern)
- Zero-copy reservation API — `reserve()` → write → `commit()`

## Performance

Criterion medians from `cargo bench -p ringmpsc-rs` (release build), plus the `scaling_benchmark` (MPSC) and `bench_final` (N independent SPSC channels) binaries. The numbers depend a lot on how many performance cores the machine has, so each table names its machine and the commit it measured.

### Apple M1 (MacBook Air, 16 GB) — December 2026

Measured on `main` at `cb9cf33` (#68 merged) with the benchmarks as changed by #60's benchmark-methodology PR, including its review fixes. 4 performance and 4 efficiency cores; runs with more than 4 busy threads spill onto the efficiency cores. Each benchmark ran three times, and the tables give the median. Rows whose runs differed by more than 10% show the range below the table.

**How these were measured.** Every consumer adds its items into a checksum, and the count and checksum are checked against what the producers sent, so the slot reads can't be optimised away. Producers send disjoint value ranges, so a lost or repeated item fails the run unless another error cancels it exactly. Threaded cases time only the transfer: the clock starts once every producer thread is running, producers wait at a start gate until it has, and the clock stops when the consumer has the last item (`crates/ringmpsc/benches/common/mod.rs`). The "Old method" columns are the previous README figures, measured at `23f7561` with consumers that ignored their items (or passed each one to `black_box`) and with thread spawn and join inside the timed region. Old and new figures are not comparable row by row; the column shows how far the method moved each one.

**Rerun after review.** These figures replace a first round measured before the start gate existed. In that round a producer could wake from the start barrier before the timing thread and begin writing before the clock started, which inflated the short `stack_vs_heap` MPSC runs: heap 2P, 4P and 8P read 12.49, 10.96 and 9.67 Gelem/s, and stack 8P 9.21. Rows the gate can't raise also moved between the two sessions, by up to 16% either way (Batch 16384 7.10 → 8.20, Contention 8P 138 → 113 Melem/s), so expect about that much variance from session to session on this fanless machine.

**Release profile.** The workspace has no `[profile.release]`. Fat LTO with `codegen-units = 1` was measured against the default in three alternating rounds of every benchmark: 33 of the 35 criterion rows moved by less than 4% either way. Of the other two, Contention 8P lost 5.9%, within its own run-to-run spread, and Batch 1024 gained 7.6%. The binaries moved both ways, by less than their spread. That isn't enough to justify slower builds, so the default stays.

#### Core Throughput (`--bench throughput`)

| Benchmark | Throughput | Old method |
|-----------|-----------|------------|
| SPSC (heap) | 7.79 Gelem/s | 2.99 Gelem/s |
| MPSC 2P (heap) | 18.29 Gelem/s | 2.95 Gelem/s |
| MPSC 4P (heap) | 14.80 Gelem/s | 2.65 Gelem/s |
| MPSC 8P (heap) | 11.36 Gelem/s | 1.77 Gelem/s |
| Batch 256 | 2.80 Gelem/s | 1.57 Gelem/s |
| Batch 1024 | 6.31 Gelem/s | 2.38 Gelem/s |
| Batch 4096 | 7.70 Gelem/s | 2.83 Gelem/s |
| Batch 16384 | 8.20 Gelem/s | 2.97 Gelem/s |
| Zero-copy reserve/commit (64-byte items) | 1.24 Gelem/s | 547 Melem/s |
| Contention, 4P small ring | 64 Melem/s | 90 Melem/s |
| Contention, 8P small ring | 113 Melem/s | 62 Melem/s |

Ranges: Contention 4P 61–69 Melem/s. Most rows rose. Two things changed at once and weren't measured separately: the old consumers passed every item to `black_box`, which forces a store per item, and thread startup is no longer timed. The contention rows push one item per reservation, so they measure per-operation cost, not the drain.

#### Stack vs Heap (`--features stack-ring --bench stack_vs_heap`)

| Benchmark | Heap | Stack | Stack ÷ Heap | Old method (heap / stack) |
|-----------|------|-------|--------------|---------------------------|
| Single-thread | 2.38 Gelem/s | 2.37 Gelem/s | 0.99× | 1.46 / 1.46 Gelem/s |
| SPSC | 6.24 Gelem/s | **8.91 Gelem/s** | 1.43× | 6.64 / 6.69 Gelem/s |
| MPSC 2P | 9.89 Gelem/s | **16.71 Gelem/s** | 1.69× | 5.88 / 5.70 Gelem/s |
| MPSC 4P | 9.56 Gelem/s | **12.29 Gelem/s** | 1.29× | 7.29 / 7.07 Gelem/s |
| MPSC 8P | 7.55 Gelem/s | 7.47 Gelem/s | 0.99× | 8.55 / 7.70 Gelem/s |

Every row varied by under 5% across runs. With the old method the stack ring matched heap from SPSC to 4P; measured this way it leads by 29–69% there. At 8P, where 9 threads share 4 performance and 4 efficiency cores, the two are level.

#### Drain (`--features stack-ring --bench drain`)

Single-thread `consume_batch` of a full 4096-slot ring of `u32`, summing the items; only the drain is timed. In the "wraps" rows every batch crosses the end of the buffer. This bench already summed its items, so the methodology change doesn't affect it.

| Ring | Batch | Throughput |
|------|-------|-----------|
| Heap | aligned | 23.71 Gelem/s |
| Heap | wraps | 22.76 Gelem/s |
| Stack | aligned | 23.75 Gelem/s |
| Stack | wraps | 22.43 Gelem/s |

Every run agreed with its median to within 3%, and with the #68 figures to within 1%. Before #68 only the stack ring's unwrapped batches vectorized (2.3–3.3 Gelem/s for the others).

#### Allocator (`--bench allocator`)

| Benchmark | Heap | Aligned 128 | Old method (heap) |
|-----------|------|-------------|-------------------|
| Single-thread | 2.37 Gelem/s | 2.36 Gelem/s | 1.47 Gelem/s |
| SPSC threaded | 6.66 Gelem/s | 7.68 Gelem/s | 2.96 Gelem/s |
| MPSC 4P | 11.90 Gelem/s | 12.12 Gelem/s | 2.78 Gelem/s |

Ranges: heap SPSC 6.15–6.86 Gelem/s. Aligned 128 led SPSC by 15% in this session; in the first round the two allocators were within 5% of each other in every row (heap 6.28, aligned 6.56), so that gap is unconfirmed.

#### MPSC scaling (`scaling_benchmark`, 500M msgs/producer, drain batch 32768, 64K-slot rings)

N producers into one channel, one consumer.

| Producers | Throughput |
|-----------|-----------|
| 1 | 4.70 B msg/s |
| 2 | 16.75 B msg/s |
| 4 | **16.80 B msg/s** |
| 6 | 13.42 B msg/s |
| 8 | 12.36 B msg/s |

Ranges: 1P 3.37–5.36, 2P 14.09–16.79, 4P 11.27–16.82, 6P 11.42–13.48, 8P 12.10–13.43 B msg/s. One producer reaches less than a third of what two do. That fits #60's consumer-polling finding, that a consumer re-polling a single ring as soon as it empties takes only a few items per drain, but it wasn't profiled here.

#### N independent SPSC channels (`bench_final`, 500M msgs/producer, batch 32768, 64K-slot ring)

Each producer has its own one-producer channel and its own consumer thread; the figure is the sum. This is not MPSC: no consumer drains more than one ring.

| Channels | Aggregate Throughput | Old method |
|----------|---------------------|------------|
| 1 | 4.07 B msg/s | 5.67 B msg/s |
| 2 | 9.64 B msg/s | 18.71 B msg/s |
| 4 | 12.17 B msg/s | 16.28 B msg/s |
| 6 | 12.00 B msg/s | 19.30 B msg/s |
| 8 | **12.65 B msg/s** | 15.41 B msg/s |

Ranges: 1 channel 3.40–4.43, 2 channels 8.64–11.76, 4 channels 10.73–13.00, 6 channels 8.81–13.79, 8 channels 12.08–15.24 B msg/s. `bench_final` is the noisiest benchmark on the M1. With the old method its consumers never read the ring, so it measured producer write speed; now they read every item, and the totals fall.

### Apple M5 Pro (48 GB RAM) — December 2026

Measured at `853aea6` (#60's benchmark-methodology PR on top of `cb9cf33`), the same library code as the M1 run above. That commit predates the review fix that holds producers at a start gate until the clock has started (see "Rerun after review" under the M1 heading), so a producer could start writing early. On the M1 that inflated four of the six `stack_vs_heap` MPSC rows by 13–22%; the MPSC rows below may carry the same bias until this machine is rerun. macOS reports 6 "Super" and 12 "Performance" cores, so even the 8-channel `bench_final` run (16 busy threads) has a core per thread. Each benchmark ran three times, and the tables give the median. Rows whose runs differed by more than 10% show the range below the table.

The method is the one described under the M1 heading. The "Old method" columns are the previous README figures for this machine, measured at `2b54adc` (Batch rows at `a75d2b7`) with consumers that ignored their items (or passed each one to `black_box`) and with thread startup timed. The library also changed in between (`a75d2b7`, `13938c7`), so the column shows how far each figure moved, not what the method change alone did.

#### Core Throughput (`--bench throughput`)

| Benchmark | Throughput | Old method |
|-----------|-----------|------------|
| SPSC (heap) | 13.63 Gelem/s | 4.15 Gelem/s |
| MPSC 2P (heap) | 19.73 Gelem/s | 4.15 Gelem/s |
| MPSC 4P (heap) | 20.39 Gelem/s | 4.11 Gelem/s |
| MPSC 8P (heap) | **22.45 Gelem/s** | 4.09 Gelem/s |
| Batch 256 | 3.11 Gelem/s | 1.97 Gelem/s |
| Batch 1024 | 8.58 Gelem/s | 3.07 Gelem/s |
| Batch 4096 | 13.27 Gelem/s | 3.86 Gelem/s |
| Batch 16384 | 14.80 Gelem/s | 4.13 Gelem/s |
| Zero-copy reserve/commit (64-byte items) | 1.65 Gelem/s | 1.58 Gelem/s |
| Contention, 4P small ring | 358 Melem/s | 708 Melem/s |
| Contention, 8P small ring | 956 Melem/s | 1.12 Gelem/s |

Ranges: Contention 4P 301–384 Melem/s. The SPSC, MPSC and larger Batch rows rose 3.3–5.5×. Unlike the M1, where MPSC peaks at 2P, throughput here keeps rising up to 8P, which still leaves a core per thread. Both contention rows fell, as 4P did on the M1. They push one item per reservation into a 4K-slot ring, so the consumer often finds the rings empty and the producers often find them full. Both sides now back off (spin, then yield) where the old code spun once. That is a possible cause; it wasn't measured separately.

#### Stack vs Heap (`--features stack-ring --bench stack_vs_heap`)

| Benchmark | Heap | Stack | Stack ÷ Heap | Old method (heap / stack) |
|-----------|------|-------|--------------|---------------------------|
| Single-thread | 2.99 Gelem/s | 2.78 Gelem/s | 0.93× | 1.95 / 1.84 Gelem/s |
| SPSC | 8.61 Gelem/s | **9.28 Gelem/s** | 1.08× | 7.47 / 10.98 Gelem/s |
| MPSC 2P | **12.10 Gelem/s** | 11.03 Gelem/s | 0.91× | 7.39 / 7.95 Gelem/s |
| MPSC 4P | **19.23 Gelem/s** | 17.00 Gelem/s | 0.88× | 12.90 / 12.69 Gelem/s |
| MPSC 8P | 18.64 Gelem/s | **19.60 Gelem/s** | 1.05× | 11.12 / 10.43 Gelem/s |

Ranges: heap 4P 18.16–20.41, stack 4P 16.83–19.58 Gelem/s. With the old method the stack ring led SPSC by 47%; measured this way it leads by 8%, the one row where stack went down (10.98 → 9.28) while heap went up. Heap now leads at 2P and 4P, though the 4P ranges overlap, and stack leads at 8P by 5%. This differs from the M1, where stack leads by 29–69% from SPSC to 4P and the two are level at 8P.

#### Drain (`--features stack-ring --bench drain`)

Single-thread `consume_batch` of a full 4096-slot ring of `u32`, summing the items; only the drain is timed. In the "wraps" rows every batch crosses the end of the buffer. This bench already summed its items, so the methodology change doesn't affect it.

| Ring | Batch | Throughput |
|------|-------|-----------|
| Heap | aligned | 32.71 Gelem/s |
| Heap | wraps | 31.41 Gelem/s |
| Stack | aligned | 32.95 Gelem/s |
| Stack | wraps | 31.61 Gelem/s |

Every run agreed with its median to within 1%, and with the #68 figures (32.06–34.01 Gelem/s) to within 5%.

#### Allocator (`--bench allocator`)

| Benchmark | Heap | Aligned 128 | Old method (heap) |
|-----------|------|-------------|-------------------|
| Single-thread | 2.99 Gelem/s | 2.99 Gelem/s | 1.93 Gelem/s |
| SPSC threaded | 8.89 Gelem/s | 9.76 Gelem/s | 4.13 Gelem/s |
| MPSC 4P | 18.80 Gelem/s | 20.63 Gelem/s | 3.93 Gelem/s |

Every row varied by under 8% across runs. Aligned 128 was about 10% ahead in both threaded rows. In SPSC every aligned run beat every heap run, and at 4P the ranges just touch (heap 18.56–19.76, aligned 19.71–20.95). Within each run the heap case always goes first; the order wasn't swapped to rule that out. With the old method the two were level.

#### MPSC scaling (`scaling_benchmark`, 500M msgs/producer, drain batch 32768, 64K-slot rings)

N producers into one channel, one consumer.

| Producers | Throughput |
|-----------|-----------|
| 1 | 15.71 B msg/s |
| 2 | **20.94 B msg/s** |
| 4 | 20.03 B msg/s |
| 6 | 20.08 B msg/s |
| 8 | 19.17 B msg/s |

Every row varied by under 9% across runs. From 2 producers on, throughput stays at 19–21 B msg/s, about what one consumer can drain. One producer reaches 75% of what two do, where on the M1 it reaches under a third, so the consumer-polling effect from #60 is much smaller on this machine.

#### N independent SPSC channels (`bench_final`, 500M msgs/producer, batch 32768, 64K-slot ring)

Each producer has its own one-producer channel and its own consumer thread; the figure is the sum. This is not MPSC: no consumer drains more than one ring.

| Channels | Aggregate Throughput | Old method |
|----------|---------------------|------------|
| 1 | 13.58 B msg/s | 17.07 B msg/s |
| 2 | 28.45 B msg/s | 34.74 B msg/s |
| 4 | 29.88 B msg/s | 62.21 B msg/s |
| 6 | 47.50 B msg/s | 68.08 B msg/s |
| 8 | **51.84 B msg/s** | 67.71 B msg/s |

Ranges: 4 channels 26.07–38.46, 6 channels 38.70–50.98, 8 channels 49.67–61.64 B msg/s. As on the M1, this is the noisiest benchmark. The 4-channel row is the least stable: one run reached 38.46, while the other two landed near the 2-channel figure. With the old method the consumers never read the ring, so it measured producer write speed; now they read every item, and every row fell. The 1-channel row, which used to land near either 11 or 17 B msg/s, now stays within 13.37–14.10.

## Quick Start

```bash
# Build the entire workspace in release mode
cargo build --release

# Run all tests across all crates
cargo test --workspace --release

# Run tests for a specific crate
cargo test -p ringmpsc-rs --release
cargo test -p ringmpsc-stream --release
cargo test -p ringwal --release
cargo test -p span_collector --release
```

See each crate's README for detailed build, test, and usage instructions.

## Formal Verification

The SPSC ring buffer protocol is formally specified in both TLA+ and [Quint](https://quint-lang.org/), with model-based testing bridging the spec to the Rust implementation via [`quint-connect`](https://crates.io/crates/quint-connect).

```bash
cd crates/ringmpsc/tla

# Fast simulation with invariant checking (Rust backend, default since Quint 0.31)
quint run RingSPSC.qnt --main=RingSPSC --invariant=safetyInvariant

# Exhaustive model checking via TLC (requires JDK 21+)
quint verify RingSPSC.qnt --main=RingSPSC --invariant=safetyInvariant --backend=tlc

# Model-based testing — replay spec traces against real Ring<T>
cargo test -p ringmpsc-rs --test quint_mbt --features quint-mbt --release
```

See [FORMAL_VERIFICATION_WORKFLOW.md](docs/FORMAL_VERIFICATION_WORKFLOW.md) and [tla/README.md](crates/ringmpsc/tla/README.md) for details.

### Verus proofs

[`verus/ringmpsc-verified`](verus/ringmpsc-verified/README.md) proves the ring's index and space arithmetic, the SPSC protocol as a [Verus](https://github.com/verus-lang/verus) state machine, and exec rings (with batch reserve/commit and zero-copy reads) and an MPSC channel built on it that are memory-safe and a correct FIFO (per producer) for every input and every interleaving. Where Quint checks the protocol for one small capacity, these proofs hold for all of them. Progress is tracked in [#27](https://github.com/debasishg/ringmpsc-rs/issues/27). It is a standalone workspace with its own pinned toolchain, so the crates above don't depend on it.

```bash
cd verus/ringmpsc-verified
cargo verus focus   # requires a Verus release on PATH; see its README
```

## License

MIT

## Acknowledgments

- Original [RingMPSC Zig implementation](https://github.com/boonzy00/ringmpsc) by boonzy00
- Inspired by the [LMAX Disruptor](https://lmax-exchange.github.io/disruptor/) pattern
