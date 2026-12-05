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

Criterion medians from `cargo bench -p ringmpsc-rs` (release build), plus the `bench_final` binary. The numbers depend a lot on how many performance cores the machine has, so each table names its machine and the commit it measured.

### Apple M1 (MacBook Air, 16 GB) — December 2026

Measured at `23f7561` (#68; its library code is the same as at `2b54adc`, on top of `main` at `d72909e`). 4 performance and 4 efficiency cores. Runs with more than 4 busy threads (the 8-producer rows) spill onto the efficiency cores. Each benchmark ran three times, alternating with runs of `d72909e`; the tables give the median of the three #68 runs. Rows whose runs differed by more than 10% show the range below the table.

#### Core Throughput (`--bench throughput`)

| Benchmark | Throughput |
|-----------|-----------|
| SPSC (heap) | 2.99 Gelem/s |
| MPSC 2P (heap) | 2.95 Gelem/s |
| MPSC 4P (heap) | 2.65 Gelem/s |
| MPSC 8P (heap) | 1.77 Gelem/s |
| Batch 256 | 1.57 Gelem/s |
| Batch 1024 | 2.38 Gelem/s |
| Batch 4096 | 2.83 Gelem/s |
| Batch 16384 | 2.97 Gelem/s |
| Zero-copy reserve/commit | 547 Melem/s |
| Contention, 4P small ring | 90 Melem/s |
| Contention, 8P small ring | 62 Melem/s |

Ranges: zero-copy 489–594 Melem/s, contention 4P 78–137 Melem/s. Most rows are within 3% of `d72909e`. Batch 256 and Batch 1024 are 4% and 2.5% lower; for Batch 256 none of the #68 runs (1.48–1.57) reached the slowest `d72909e` run (1.60).

The Batch rows are the only ones that call `consume_all_up_to`, and the loss shrinks as the batch grows, so it is a fixed cost per call. Rerunning only `batch_sizes`, 5 times alternating with `d72909e`, traced it to #68's start-ring rotation: without the rotation the batch rows match `d72909e`. A follow-up commit in #68 makes the rotation cheaper. It compares instead of taking `next % count`, and skips the rotation when only one ring is registered. Before it, Batch 256 measured 4–5% and Batch 1024 2–4% below `d72909e` across these reruns; after it, 1.7% (1.608 vs 1.636 Gelem/s) and 0.6% (2.456 vs 2.470); Batch 4096 and 16384 are within 0.2%. The table above predates that commit.

#### Stack vs Heap (`--features stack-ring --bench stack_vs_heap`)

| Benchmark | Heap | Stack | Stack ÷ Heap | Stack at `d72909e` |
|-----------|------|-------|--------------|--------------------|
| Single-thread | 1.46 Gelem/s | 1.46 Gelem/s | 1.00× | 1.46 Gelem/s |
| SPSC | 6.64 Gelem/s | **6.69 Gelem/s** | 1.01× | 5.40 Gelem/s |
| MPSC 2P | 5.88 Gelem/s | 5.70 Gelem/s | 0.97× | 4.57 Gelem/s |
| MPSC 4P | 7.29 Gelem/s | 7.07 Gelem/s | 0.97× | 5.70 Gelem/s |
| MPSC 8P | **8.55 Gelem/s** | 7.70 Gelem/s | 0.90× | 7.24 Gelem/s |

Ranges: heap SPSC 6.06–7.19, stack 4P 5.76–7.24 Gelem/s.

#68 sped up the stack cases: SPSC by 24% (5.40 → 6.69 Gelem/s), 2P by 25%, 4P by 24% and 8P by 6%, measured against `d72909e` in alternating runs. The heap rows changed by less than their run-to-run spread. On the M1 the stack ring now matches heap from SPSC to 4P, and trails at 8P, where 9 threads share 4 performance and 4 efficiency cores.

The heap and stack cases in this benchmark don't write the same way. The heap ones write with `Reservation::extend`, which the compiler can vectorize; the stack ones still write one slot at a time through a raw pointer. So the table compares write loops as much as ring layouts. On the same M1 at `a2affaf` (April 2026), before the heap cases switched to `extend`, the stack ring was 2.1× faster for SPSC (6.38 vs 2.98 Gelem/s). The 8P rows gained the most from #54, which made this benchmark's threads back off (spin, then yield) instead of spinning: heap 5.80 → 8.68 and stack 4.52 → 7.00 Gelem/s at `93a8199`.

#### Drain (`--features stack-ring --bench drain`)

Single-thread `consume_batch` of a full 4096-slot ring of `u32`, summing the items; only the drain is timed. In the "wraps" rows every batch crosses the end of the buffer. `d72909e` ran the same bench file.

| Ring | Batch | `d72909e` | #68 |
|------|-------|-----------|-----|
| Heap | aligned | 3.27 Gelem/s | 23.62 Gelem/s |
| Heap | wraps | 3.25 Gelem/s | 22.80 Gelem/s |
| Stack | aligned | 23.76 Gelem/s | 23.70 Gelem/s |
| Stack | wraps | 2.27 Gelem/s | 22.98 Gelem/s |

Every run agreed with its median to within 3%. As on the M5 Pro, before #68 only the stack ring's unwrapped batches vectorized; now every case runs at 23–24 Gelem/s, 7–10× faster than the scalar loops.

#### Allocator (`--bench allocator`)

| Benchmark | Heap | Aligned 128 |
|-----------|------|-------------|
| Single-thread | 1.47 Gelem/s | 1.46 Gelem/s |
| SPSC threaded | 2.96 Gelem/s | 2.96 Gelem/s |
| MPSC 4P | 2.78 Gelem/s | 2.72 Gelem/s |

Every row varied by under 8% across runs and is within 4% of `d72909e`. The two allocators perform the same.

#### End-to-End (`bench_final`, 500M msgs/producer, batch 32768, 64K-slot ring)

| Config | Aggregate Throughput |
|--------|---------------------|
| 1P × 1C | 5.67 B msg/s |
| 2P × 2C | 18.71 B msg/s |
| 4P × 4C | 16.28 B msg/s |
| 6P × 6C | **19.30 B msg/s** |
| 8P × 8C | 15.41 B msg/s |

Ranges: 1P × 1C 5.61–6.76, 2P × 2C 15.18–19.08, 4P × 4C 10.98–16.79, 6P × 6C 17.33–20.60, 8P × 8C 14.91–17.88 B msg/s. `bench_final` is noisy on the M1, and `d72909e` was just as noisy (1P × 1C 5.90–7.97, 4P × 4C 10.17–11.79, 6P × 6C 8.72–20.74), so the two can't be told apart. The 1P × 1C median is below the 8.21 measured at `b1a26d8` on both commits, so that drop isn't from #68. Read these as an upper bound on producer write speed, not as a full message pipeline. Each consumer's callback ignores its `u32` items, so the compiler can skip reading them, and the 256 KB ring stays in cache. Scaling stops at 2P × 2C, where the 4 performance cores are all busy.

### Apple M5 Pro (48 GB RAM) — December 2026

Measured at `2b54adc` (#68, on top of `main` at `d72909e`), except the Batch rows, which are at `a75d2b7` (see below). macOS reports 6 "Super" and 12 "Performance" cores, so even the 8P × 8C runs (16 busy threads) fit on cores of their own. Each benchmark ran three times, alternating with runs of `d72909e`; the tables give the median of the three #68 runs. Rows whose runs differed by more than 10% show the range below the table.

#### Core Throughput (`--bench throughput`)

| Benchmark | Throughput | April 2026 (`a2affaf`) |
|-----------|-----------|------------------------|
| SPSC (heap) | 4.15 Gelem/s | 3.77 Gelem/s |
| MPSC 2P (heap) | 4.15 Gelem/s | 3.91 Gelem/s |
| MPSC 4P (heap) | 4.11 Gelem/s | 3.78 Gelem/s |
| MPSC 8P (heap) | 4.09 Gelem/s | 3.39 Gelem/s |
| Batch 256 | 1.97 Gelem/s | 1.91 Gelem/s |
| Batch 1024 | 3.07 Gelem/s | 3.06 Gelem/s |
| Batch 4096 | 3.86 Gelem/s | 3.77 Gelem/s |
| Batch 16384 | 4.13 Gelem/s | 4.00 Gelem/s |
| Zero-copy reserve/commit | 1.58 Gelem/s | 937 Melem/s |
| Contention, 4P small ring | 708 Melem/s | — |
| Contention, 8P small ring | 1.12 Gelem/s | — |

Every row varied by under 10% across runs and is within about 5% of `d72909e`; the consumers in this benchmark do little per item, so #68's drain changes barely show here. The MPSC rows don't fall off as producers are added: 2P, 4P and 8P all measure about 4.1 Gelem/s, where in April 8P was 13% below 2P.

The Batch rows are the only ones that call `consume_all_up_to`, so they are the only ones #68's follow-up commit `a75d2b7`, which makes the start-ring rotation cheaper, can change (see the M1 notes above). They were rerun 5 times, alternating `d72909e`, `2b54adc` and `a75d2b7`, and the table gives the `a75d2b7` medians. At `2b54adc` the rotation cost Batch 256 3.8% (1.911 vs 1.987 Gelem/s) and Batch 1024 1.6% (3.035 vs 3.084); at `a75d2b7` those are 1.0% (1.968) and 0.5% (3.069) below `d72909e`, and Batch 4096 and 16384 are within 0.3%. Every run agreed with its median to within 2%.

#### Stack vs Heap (`--features stack-ring --bench stack_vs_heap`)

| Benchmark | Heap | Stack | Stack ÷ Heap | Stack at `d72909e` |
|-----------|------|-------|--------------|--------------------|
| Single-thread | 1.95 Gelem/s | 1.84 Gelem/s | 0.94× | 1.81 Gelem/s |
| SPSC | 7.47 Gelem/s | **10.98 Gelem/s** | 1.47× | 6.21 Gelem/s |
| MPSC 2P | 7.39 Gelem/s | 7.95 Gelem/s | 1.08× | 6.34 Gelem/s |
| MPSC 4P | **12.90 Gelem/s** | 12.69 Gelem/s | 0.98× | 11.22 Gelem/s |
| MPSC 8P | 11.12 Gelem/s | 10.43 Gelem/s | 0.94× | 9.69 Gelem/s |

Ranges: heap SPSC 7.43–8.81, stack SPSC 9.17–10.99, heap 2P 6.74–7.70 Gelem/s.

#68 sped up the stack cases: SPSC by 77% (6.21 → 10.98 Gelem/s), 2P by 25%, 4P by 13% and 8P by 8%, measured against `d72909e` in alternating runs. The stack ring's drain now vectorizes even when a batch wraps the end of the buffer, and the buffer starts on its own 128-byte line, apart from the consumer's cached tail. The heap rows changed by less than their run-to-run spread. The stack ring is now ahead for SPSC and 2P and level with heap at 4P, although its cases still write one slot at a time while the heap ones write with the vectorizable `Reservation::extend` (see the note under the M1 table). In April the stack ring led everywhere (9.39 vs 3.83 Gelem/s at 4P); in the `17d996b` run heap led in every row.

#### Drain (`--features stack-ring --bench drain`)

Single-thread `consume_batch` of a full 4096-slot ring of `u32`, summing the items; only the drain is timed. In the "wraps" rows every batch crosses the end of the buffer. `d72909e` ran the same bench file.

| Ring | Batch | `d72909e` | #68 |
|------|-------|-----------|-----|
| Heap | aligned | 6.53 Gelem/s | 34.01 Gelem/s |
| Heap | wraps | 6.48 Gelem/s | 32.84 Gelem/s |
| Stack | aligned | 33.73 Gelem/s | 33.62 Gelem/s |
| Stack | wraps | 4.47 Gelem/s | 32.06 Gelem/s |

Before #68 only the stack ring's unwrapped batches vectorized; now every case runs at 32–34 Gelem/s. The other benchmarks hide most of this because their consumers do little with each item.

#### Allocator (`--bench allocator`)

| Benchmark | Heap | Aligned 128 |
|-----------|------|-------------|
| Single-thread | 1.93 Gelem/s | 1.95 Gelem/s |
| SPSC threaded | 4.13 Gelem/s | 4.11 Gelem/s |
| MPSC 4P | 3.93 Gelem/s | 3.93 Gelem/s |

One of the three runs was slow in every threaded row: SPSC about 2.3 and MPSC 4P about 3.4 Gelem/s, for both allocators. The other two runs agreed to within 1%. The two allocators perform the same in every row.

#### End-to-End (`bench_final`, 500M msgs/producer, batch 32768, 64K-slot ring)

| Config | Aggregate Throughput |
|--------|---------------------|
| 1P × 1C | 17.07 B msg/s |
| 2P × 2C | 34.74 B msg/s |
| 4P × 4C | 62.21 B msg/s |
| 6P × 6C | **68.08 B msg/s** |
| 8P × 8C | 67.71 B msg/s |

Ranges: 1P × 1C 11.22–17.35, 2P × 2C 31.11–35.01 B msg/s; the other rows varied by under 4%. 1P × 1C lands near either 11 or 17 B msg/s from run to run, on `d72909e` (13.33–17.27) as well as on #68. That's why its median is above the 11.19 measured at `17d996b`, not anything #68 changed. As with the M1 figures, read these as an upper bound on producer write speed: the consumer callback ignores its items and the 256 KB ring stays in cache. Throughput scales almost linearly up to 4P × 4C and levels off at about 68 B msg/s from 6P × 6C, although 8P × 8C still has a core per thread. This table replaces the April one (2.00–16.85 B msg/s), which measured an earlier version of `bench_final` that `c52e4db` rewrote to give each producer its own channel, so the two can't be compared.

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
