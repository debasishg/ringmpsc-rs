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

#### Metrics (`--bench throughput -- metrics`)

SPSC, 2M `u32` per round, with `enable_metrics` off and on. Medians of three rounds, alternating `main` at `6b46e32` and #60's metrics-layout PR (#71), which gives the producer's and the consumer's counters their own cache lines and counts with a single-writer load and store instead of an atomic read-modify-write.

| Reservation | Metrics | `main` | #71 |
|-------------|---------|--------|-----|
| 32 slots | off | 575 Melem/s | 576 Melem/s |
| 32 slots | on | 449 Melem/s | **571 Melem/s** |
| 1 slot | off | 20.7 Melem/s | 20.7 Melem/s |
| 1 slot | on | 12.8 Melem/s | **35.8 Melem/s** |

Every run agreed with its median to within 8%. With 32-slot reservations, turning metrics on now costs about 1%, down from 22%. With 1-slot reservations, metrics on is now faster than metrics off. That fits #60's observation that a little extra work per commit slows the consumer enough to take larger batches per drain, but it wasn't profiled here. The other `throughput` and `drain` rows moved by less than 3% between the two, except contention (4P +5.9%; 8P −11%, with overlapping ranges), so the tables above stand.

#### Shadow indices (#60)

Each side keeps a private copy of the index it alone writes (INV-SEQ-05): the producer of `tail`, the consumer of `head`. It reads the copy instead of loading its own atomic right after storing it, which is slow on aarch64. Medians of three rounds, alternating `main` at `4283a1b` and the shadow-indices PR, with the first of each pair swapped every round. `main`'s tree ran the PR's `throughput.rs`, which adds `push/single_thread`.

| Benchmark | `main` | Shadow indices | Change |
|-----------|--------|----------------|--------|
| `push`, one thread (push 1024, then drain) | 146 Melem/s | **435 Melem/s** | 2.98× |
| SPSC, 1-slot reservations (`metrics/batch_1/off`) | 20.7 Melem/s | **163 Melem/s** | 7.9× |
| SPSC, 32-slot reservations (`metrics/batch_32/off`) | 574 Melem/s | **827 Melem/s** | 1.44× |
| Contention, 4P small ring | 64 Melem/s | **379 Melem/s** | 5.9× |
| Contention, 8P small ring | 113 Melem/s | **582 Melem/s** | 5.2× |
| SPSC (heap, `throughput`) | 7.37 Gelem/s | 9.78 Gelem/s | 1.33× |
| SPSC heap ring (`stack_vs_heap`) | 6.48 Gelem/s | 8.07 Gelem/s | 1.25× |
| SPSC stack ring (`stack_vs_heap`) | 9.07 Gelem/s | 10.78 Gelem/s | 1.19× |
| MPSC heap 2P / 4P / 8P | 10.04 / 9.68 / 7.38 Gelem/s | 10.87 / 11.30 / 7.57 Gelem/s | 1.08 / 1.17 / 1.03× |
| MPSC stack 2P / 4P / 8P | 16.52 / 12.27 / 7.47 Gelem/s | 19.12 / 12.40 / 7.23 Gelem/s | 1.16 / 1.01 / 0.97× |

Ranges: `main` SPSC (`throughput`) 7.28–8.89, heap ring 6.36–7.29, MPSC heap 2P 8.96–10.15, 4P 9.54–10.73, contention 4P 56.1–66.2, 8P 96.5–114 Melem/s; shadow indices SPSC (`throughput`) 7.96–9.99, heap ring 7.13–8.31. The large-batch SPSC rows overlap between the two, so read their gains as "no worse". Every row with one-item operations gained 3–8×, and its shadow-indices runs stayed within 6% of their median: the cost was per operation, and it is gone. The stack 8P row is within its range (6.90–7.50). The tables above predate this change.

#### Consumer pacing (#60)

`DrainPacer` is opt-in: called after each drain, it increases the spin target for small drains and reduces it for full drains. The default 500 ns cap applies to the target. Actual delays can be longer due to spin overshoot or scheduling. After 64 consecutive empty drains it yields on each further empty drain, with no time bound. "Backoff" is the same consumer waiting only after empty drains, as in the other benchmarks. Medians of three rounds of `--bench throughput -- '^(polling|idle_latency)/'`.

| Benchmark | Backoff | Paced | Change |
|-----------|---------|-------|--------|
| 1P, 1-slot reservations | 172 Melem/s | **325 Melem/s** | 1.88× |
| 1P, 32-slot reservations | 819 Melem/s | **1.36 Gelem/s** | 1.66× |
| 4P, 1-slot, 4K ring | 425 Melem/s | **653 Melem/s** | 1.54× |
| 8P, 1-slot, 4K ring | 621 Melem/s | **806 Melem/s** | 1.30× |
| 1P, 4096-slot reservations | 7.76 Gelem/s | **9.71 Gelem/s** | 1.25× |
| 2P / 4P / 8P, 4096-slot | 18.30 / 14.98 / 10.83 Gelem/s | 17.73 / 14.58 / 10.77 Gelem/s | 0.97 / 0.97 / 0.99× |
| 1P, 4096-slot, each drain capped at 32 items | **3.53 Gelem/s** | 3.33 Gelem/s | 0.95× |
| 1P, 1-slot, 16-slot ring | **118 Melem/s** | 91 Melem/s | 0.77× |

Every run agreed with its median to within 6%, and the 1-slot and 32-slot rows to within 3%. The 2P, 4P and 8P ranges with 4096-slot reservations overlap, so those rows are level. The last two rows are costs: a 16-slot ring fills during a wait. Why capped drains lose 5% wasn't investigated; a drain that reaches the cap counts as full, so it doesn't lengthen the wait.

Idle latency is the time from the first push until the consumer acknowledges the last item, after a random gap. Percentiles are over single exchanges, including warm-up; each is the median of the three rounds.

| Gap before the push | Backoff p50 / p95 / p99 | Paced p50 / p95 / p99 |
|---------------------|-------------------------|-----------------------|
| 2–10 µs | 208 / 250 / 292 ns | 417 / 667 / 708 ns |
| 50–100 µs | 208 / 250 / 375 ns | 208 / 291 / 333 ns |
| 0.5–2 ms | 208 / 292 / 3417 ns | 208 / 292 / 3417 ns |
| 50–100 µs, then 32 pushes | 250 / 334 / 500 ns | 250 / 792 / 792 ns |

The pacer adds latency when an item arrives soon after the last one, and when a burst arrives after a pause: empty drains have raised the wait to its 500 ns maximum, so if the first drain catches only part of the burst, the rest waits that long. After a longer gap it has no effect on single items: by then both consumers are yielding to the OS between polls.

These figures replace a first set measured with an earlier version of `throughput.rs`. Rewriting its idle benchmarks for #78 lowered the 1-slot and 32-slot rows by 5–20%, with and without the pacer, though the library was as fast as before: the new library with the old benchmark file gave the old figures. So compare these rows only with runs of the same benchmark file.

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

Measured at `1744f89`, #60's benchmark-methodology PR with its review fixes, on top of `cb9cf33`: the same library code and benchmarks as the M1 run above. macOS reports 6 "Super" and 12 "Performance" cores, so even the 8-channel `bench_final` run (16 busy threads) has a core per thread. Each benchmark ran three times, and the tables give the median. Rows whose runs differed by more than 10% show the range below the table.

The method is the one described under the M1 heading. The "Old method" columns are the previous README figures for this machine, measured at `2b54adc` (Batch rows at `a75d2b7`) with consumers that ignored their items (or passed each one to `black_box`) and with thread startup timed. The library also changed in between (`a75d2b7`, `13938c7`), so the column shows how far each figure moved, not what the method change alone did.

**Rerun after review.** A first round on this machine, at `853aea6`, came before the start gate. Unlike on the M1, the gate made no visible difference here: no `stack_vs_heap` MPSC row fell by more than 4% (heap 2P 12.10 → 11.61 Gelem/s; the others rose or held). The rows that moved most did so in ways the gate can't explain. `bench_final` rose, by 27% at 4 channels (29.88 → 38.02 B msg/s) and 15% at 8 (51.84 → 59.47), and the gate can only lower a figure. The allocator SPSC rows fell 6–10%, while the SPSC rows in `stack_vs_heap` rose slightly. Read those as session-to-session variance.

#### Core Throughput (`--bench throughput`)

| Benchmark | Throughput | Old method |
|-----------|-----------|------------|
| SPSC (heap) | 13.39 Gelem/s | 4.15 Gelem/s |
| MPSC 2P (heap) | 19.72 Gelem/s | 4.15 Gelem/s |
| MPSC 4P (heap) | 20.34 Gelem/s | 4.11 Gelem/s |
| MPSC 8P (heap) | **22.37 Gelem/s** | 4.09 Gelem/s |
| Batch 256 | 3.12 Gelem/s | 1.97 Gelem/s |
| Batch 1024 | 8.88 Gelem/s | 3.07 Gelem/s |
| Batch 4096 | 13.68 Gelem/s | 3.86 Gelem/s |
| Batch 16384 | 14.79 Gelem/s | 4.13 Gelem/s |
| Zero-copy reserve/commit (64-byte items) | 1.70 Gelem/s | 1.58 Gelem/s |
| Contention, 4P small ring | 336 Melem/s | 708 Melem/s |
| Contention, 8P small ring | 931 Melem/s | 1.12 Gelem/s |

Every row varied by under 8% across runs. The SPSC, MPSC and larger Batch rows rose 3.2–5.5×. Unlike the M1, where MPSC peaks at 2P, throughput here keeps rising up to 8P, which still leaves a core per thread. Both contention rows fell, by about half at 4P. They push one item per reservation into a 4K-slot ring, so the consumer often finds the rings empty and the producers often find them full. Both sides now back off (spin, then yield) where the old code spun once. That is a possible cause; it wasn't measured separately.

#### Metrics (`--bench throughput -- metrics`)

The same benchmark as on the M1: SPSC, 2M `u32` per round, with `enable_metrics` off and on. Medians of three rounds, alternating `main` at `6b46e32` and #71 at `54e7ce9` (`main`'s tree ran #71's `throughput.rs`), with the first of each pair swapped every round.

| Reservation | Metrics | `main` | #71 |
|-------------|---------|--------|-----|
| 32 slots | off | 505 Melem/s | 514 Melem/s |
| 32 slots | on | 340 Melem/s | **844 Melem/s** |
| 1 slot | off | 15.7 Melem/s | 16.9 Melem/s |
| 1 slot | on | 10.9 Melem/s | **25.9 Melem/s** |

Ranges: `main` 32 off 499–555, 32 on 301–347, 1 off 15.7–18.0; #71 32 off 503–539, 32 on 784–852, 1 off 16.0–19.6, 1 on 17.4–30.1 Melem/s. On `main`, turning metrics on costs 33% with 32-slot reservations (22% on the M1). With #71, metrics on is faster than metrics off in both rows: by 64% with 32-slot reservations, where every run with metrics on beat every run with it off, and by about half with 1-slot reservations, where the ranges overlap. On the M1 the 32-slot rows came out level. This is the effect the M1 section describes, larger here, and it wasn't profiled here either.

The other `throughput` and `drain` rows moved by less than 6% between the two, except Batch 16384 (+6.3%, 14.44 → 15.34 Gelem/s, ranges not overlapping) and contention 8P (−8.6%, ranges 572–984 and 569–797 Melem/s). Both contention rows fell to about half in the third round on both sides (4P 129 and 139 Melem/s), so they are noisy here too. The `main` medians are within 3% of the tables above, except MPSC 2P (−4%) and contention (4P −7%, 8P −10%), so the tables stand.

#### Shadow indices (#60)

The same change and method as under the M1 heading: medians of three rounds, alternating `main` at `4283a1b` and the shadow-indices PR at `bc24807`, with the first of each pair swapped every round. `main`'s tree ran the PR's `throughput.rs`, which adds `push/single_thread`.

| Benchmark | `main` | Shadow indices | Change |
|-----------|--------|----------------|--------|
| `push`, one thread (push 1024, then drain) | 158 Melem/s | **1.09 Gelem/s** | 6.89× |
| SPSC, 1-slot reservations (`metrics/batch_1/off`) | 17.0 Melem/s | 16.1 Melem/s | 0.95× |
| SPSC, 32-slot reservations (`metrics/batch_32/off`) | 516 Melem/s | 514 Melem/s | 1.00× |
| Contention, 4P small ring | 361 Melem/s | 347 Melem/s | 0.96× |
| Contention, 8P small ring | 795 Melem/s | 714 Melem/s | 0.90× |
| SPSC (heap, `throughput`) | 13.46 Gelem/s | 13.96 Gelem/s | 1.04× |
| SPSC heap ring (`stack_vs_heap`) | 8.53 Gelem/s | 8.83 Gelem/s | 1.03× |
| SPSC stack ring (`stack_vs_heap`) | 9.64 Gelem/s | 10.03 Gelem/s | 1.04× |
| MPSC heap 2P / 4P / 8P | 11.22 / 21.35 / 19.40 Gelem/s | 11.48 / 21.66 / 19.17 Gelem/s | 1.02 / 1.01 / 0.99× |
| MPSC stack 2P / 4P / 8P | 10.89 / 19.74 / 19.61 Gelem/s | 11.13 / 20.09 / 19.13 Gelem/s | 1.02 / 1.02 / 0.98× |

Ranges: `main` MPSC stack 4P 16.69–19.99, 8P 15.78–19.88 Gelem/s (one low round each); contention `main` 4P 353.5–362.2, 8P 744.6–814.2, shadow indices 4P 324.5–351.2, 8P 653.9–762.9 Melem/s. Every other row agreed with its median to within 10%.

Only the one-thread `push` row gained here: 6.89× (2.98× on the M1), every run within 1% of its median. Unlike on the M1, the rows where two cores pass one item at a time did not gain. 1-slot SPSC came out level (ranges overlap), and both contention rows fell. Three more alternating rounds of the contention rows alone agreed: `main` 4P 358–364, 8P 794–824; shadow indices 4P 344–357, 8P 695–802 Melem/s. Over all six rounds the 4P ranges don't overlap, so the 4% drop there looks real. The 8P drop (about 10%) is larger but noisier. The large-batch SPSC and MPSC rows moved by 4% or less either way. The tables above predate this change.

**Why contention fell here.** These rows don't measure backoff: at 4P, under 10 of 400k pushes per round find the ring full. What limits them is the consumer, which polls every ring without pausing and takes the producers' `tail` and buffer lines each time. Make it poll less often and both trees get faster, by up to 3×. With the polling period fixed, this PR is 7% slower than `main` at 300 ns, level at 500 ns and 3–11% faster at 1–3 µs. So the PR doesn't make the work slower; it changes the timing of the consumer's polls. One cause is a load the producer still does on every commit in release builds: `commit_internal` loads `head` (#60 item 6), only a `debug_assert` uses the value, and the compiler keeps the load anyway (`ldr xzr` in the disassembly). Removing that load on top of this PR made contention level with `main` (4P 357 against 361, 8P 846 against 846 Melem/s) and 1-slot SPSC 4.4× faster (78.6 Melem/s). But MPSC 2P fell 10–12%: heap 11.49 → 10.11 and stack 11.08 → 10.02 Gelem/s, four alternating rounds each, ranges not overlapping. Removing the same load from `main` drops contention 4P to 66 Melem/s, the collapse #60 saw. So the load stays. Measured again on top of `DrainPacer` ([#80](https://github.com/debasishg/ringmpsc-rs/pull/80)), removing it left paced 1-slot SPSC level and still cost MPSC 2P 5% (heap) and 9% (stack), so #60 dropped item 6, and item 7 with it. The full-ring count, the polling figures and the 66 come from a separate probe benchmark with its own counters; the figures with the load removed from this PR are criterion medians. How the load paces the consumer is inferred, not measured.

**Why the M1 differs.** With one thread, `main`'s push costs about the same on both machines (6.85 ns per item on the M1, 6.31 here). Under contention, `main` on the M1 ran 5–7× slower than here (4P 64 against 361, 8P 113 against 795 Melem/s), and this PR brought the M1 up to about this machine's level. So on the M1 the owner's reload was the bottleneck under contention, and on this machine it wasn't. A likely reason, not measured: the M1 can't answer the reload until its Release store has completed, and under contention each such store first has to win the line back from the consumer's core. The M1 also has only 4 performance cores, so the 4P and 8P runs put threads on efficiency cores, and the 8P run has more threads than cores.

#### Consumer pacing (#60)

The same benchmarks as under the M1 heading. Medians of three rounds at `dd5ed66`, the Base column of a `crates/ringmpsc/scripts/bench-ab.sh` run ([#80](https://github.com/debasishg/ringmpsc-rs/pull/80)).

| Benchmark | Backoff | Paced | Change |
|-----------|---------|-------|--------|
| 1P, 1-slot reservations | 18 Melem/s | **444 Melem/s** | 25× |
| 1P, 32-slot reservations | 524 Melem/s | **1.01 Gelem/s** | 1.92× |
| 4P, 1-slot, 4K ring | 359 Melem/s | **1.20 Gelem/s** | 3.33× |
| 8P, 1-slot, 4K ring | 744 Melem/s | **1.10 Gelem/s** | 1.48× |
| 1P, 4096-slot reservations | 12.67 Gelem/s | 12.68 Gelem/s | 1.00× |
| 2P / 4P / 8P, 4096-slot | 19.56 / 21.58 / 22.43 Gelem/s | 19.62 / 21.48 / 22.40 Gelem/s | 1.00 / 1.00 / 1.00× |
| 1P, 4096-slot, each drain capped at 32 items | 4.70 Gelem/s | 4.55 Gelem/s | 0.97× |
| 1P, 1-slot, 16-slot ring | 26 Melem/s | **76 Melem/s** | 2.92× |

Every paced run was within 5% of its median. Without the pacer the 1-slot rows vary more: 17–19 (1P), 346–390 (4P), 728–808 (8P) and 23–26 Melem/s (16-slot ring). The capped-drain ranges overlap (4.61–4.76 and 4.45–4.67 Gelem/s). The pacer gains more here than on the M1 with 1-slot reservations, and the 16-slot ring, which it slows by 23% there, runs 2.9× faster here.

| Gap before the push | Backoff p50 / p95 / p99 | Paced p50 / p95 / p99 |
|---------------------|-------------------------|-----------------------|
| 2–10 µs | 208 / 250 / 291 ns | 375 / 625 / 666 ns |
| 50–100 µs | 208 / 250 / 500 ns | 208 / 250 / 375 ns |
| 0.5–2 ms | 208 / 250 / 375 ns | 208 / 250 / 584 ns |
| 50–100 µs, then 32 pushes | 167 / 708 / 1125 ns | 208 / 750 / 792 ns |

As on the M1, the pacer's clearest latency cost is for items that arrive 2–10 µs apart.

#### Stack vs Heap (`--features stack-ring --bench stack_vs_heap`)

| Benchmark | Heap | Stack | Stack ÷ Heap | Old method (heap / stack) |
|-----------|------|-------|--------------|---------------------------|
| Single-thread | 2.99 Gelem/s | 2.77 Gelem/s | 0.93× | 1.95 / 1.84 Gelem/s |
| SPSC | 8.73 Gelem/s | **9.46 Gelem/s** | 1.08× | 7.47 / 10.98 Gelem/s |
| MPSC 2P | **11.61 Gelem/s** | 10.90 Gelem/s | 0.94× | 7.39 / 7.95 Gelem/s |
| MPSC 4P | **20.91 Gelem/s** | 19.34 Gelem/s | 0.92× | 12.90 / 12.69 Gelem/s |
| MPSC 8P | 19.54 Gelem/s | 19.52 Gelem/s | 1.00× | 11.12 / 10.43 Gelem/s |

Ranges: heap 4P 17.67–20.93, stack 4P 15.13–19.81, stack 8P 17.84–19.90 Gelem/s. With the old method the stack ring led SPSC by 47%; measured this way it leads by 8%, the one row where stack went down (10.98 → 9.46) while heap went up. Heap leads by 6% at 2P and 8% at 4P, though the 4P ranges overlap, and the two are level at 8P. On the M1 the stack ring leads by 29–69% from SPSC to 4P.

#### Drain (`--features stack-ring --bench drain`)

Single-thread `consume_batch` of a full 4096-slot ring of `u32`, summing the items; only the drain is timed. In the "wraps" rows every batch crosses the end of the buffer. This bench already summed its items, so the methodology change doesn't affect it.

| Ring | Batch | Throughput |
|------|-------|-----------|
| Heap | aligned | 32.57 Gelem/s |
| Heap | wraps | 31.33 Gelem/s |
| Stack | aligned | 32.64 Gelem/s |
| Stack | wraps | 31.57 Gelem/s |

Every run agreed with its median to within 3%, and with the #68 figures (32.06–34.01 Gelem/s) to within 5%.

#### Allocator (`--bench allocator`)

| Benchmark | Heap | Aligned 128 | Old method (heap) |
|-----------|------|-------------|-------------------|
| Single-thread | 2.99 Gelem/s | 2.99 Gelem/s | 1.93 Gelem/s |
| SPSC threaded | 8.31 Gelem/s | 8.77 Gelem/s | 4.13 Gelem/s |
| MPSC 4P | 20.75 Gelem/s | 20.86 Gelem/s | 3.93 Gelem/s |

Ranges: heap 4P 18.58–20.80 Gelem/s. Aligned 128 is 6% ahead in SPSC, with overlapping ranges (heap 8.14–8.54, aligned 8.46–8.94), and level at 4P. In the first round it led both threaded rows by about 10%, so the gap isn't stable from session to session. Within each run the heap case always goes first.

#### MPSC scaling (`scaling_benchmark`, 500M msgs/producer, drain batch 32768, 64K-slot rings)

N producers into one channel, one consumer.

| Producers | Throughput |
|-----------|-----------|
| 1 | 15.17 B msg/s |
| 2 | **21.21 B msg/s** |
| 4 | 20.97 B msg/s |
| 6 | 20.59 B msg/s |
| 8 | 20.20 B msg/s |

Every row varied by under 7% across runs. From 2 producers on, throughput stays at 20–21 B msg/s, about what one consumer can drain. One producer reaches 72% of what two do, where on the M1 it reaches under a third, so the consumer-polling effect from #60 is much smaller on this machine.

#### N independent SPSC channels (`bench_final`, 500M msgs/producer, batch 32768, 64K-slot ring)

Each producer has its own one-producer channel and its own consumer thread; the figure is the sum. This is not MPSC: no consumer drains more than one ring.

| Channels | Aggregate Throughput | Old method |
|----------|---------------------|------------|
| 1 | 14.64 B msg/s | 17.07 B msg/s |
| 2 | 28.09 B msg/s | 34.74 B msg/s |
| 4 | 38.02 B msg/s | 62.21 B msg/s |
| 6 | 50.83 B msg/s | 68.08 B msg/s |
| 8 | **59.47 B msg/s** | 67.71 B msg/s |

Ranges: 1 channel 12.94–15.55 B msg/s; the other rows varied by under 10%. With the old method the consumers never read the ring, so it measured producer write speed; now they read every item, and every row fell. Throughput still grows with every channel added, about 2× from 1 to 2 channels and 1.2–1.4× per step after that.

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

# Model-based testing — replay spec traces against the real Ring and StackRing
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
