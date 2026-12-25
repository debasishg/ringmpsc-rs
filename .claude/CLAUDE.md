# RingMPSC-RS — Claude Project Context

Lock-free Rust workspace built on **ring decomposition** (each producer owns a dedicated SPSC ring, eliminating producer-producer contention). On an Apple M1, one channel moves 12–17 billion `u32` messages/second from 2 to 8 producers, with a consumer that reads every item (README, #60).

## Workspace Crates

| Crate | Pkg name (`-p`) | Purpose | Spec |
|-------|-----------------|---------|------|
| `crates/ringmpsc` | `ringmpsc-rs` | Core SPSC/MPSC channel, heap + stack variants | `spec.md` |
| `crates/ringmpsc-stream` | `ringmpsc-stream` | Async `Stream`/`Sink` with backpressure | `spec.md` |
| `crates/ringwal` | `ringwal` | WAL with per-writer rings, group commit, crash recovery | `spec.md` |
| `crates/ringwal-store` | `ringwal-store` | Storage backend trait + recovery bridge | `spec.md` |
| `crates/ringwal-sim` | `ringwal-sim` | Deterministic simulation testing for ringwal | — |
| `crates/span_collector` | `span_collector` | OpenTelemetry span batching/export | `spec.md` |

`ringmpsc` is the **default workspace member** — `cargo test` without `-p` only runs ringmpsc tests.

**Edition**: 2021 (most crates). **Resolver**: 2. **Toolchain**: Rust 1.100.0, pinned in `rust-toolchain.toml` (Verus, Charon and Miri use their own).

### Key Source Files (ringmpsc)
`ring.rs` (core SPSC), `channel.rs` (MPSC), `stack_ring.rs` / `stack_channel.rs` (stack variants), `numa.rs`, `allocator.rs`, `invariants.rs`, `reservation.rs`, `pacer.rs` (opt-in consumer pacing), `window.rs` (pure index/window arithmetic, proved in Lean; rerun `crates/ringmpsc/lean/scripts/check.sh` after changing it).

## Development Commands

```bash
# Always --release: debug builds break lock-free code
cargo build --release && cargo test --workspace --release

# Crate-specific
cargo test -p ringmpsc-rs --features stack-ring --release
cargo test -p ringmpsc-stream --release
cargo test -p ringwal --release

# Concurrency verification. CI runs all of it on every pull request
# (verify.yml), as required checks on main; run it locally before pushing
# changes to atomics, ordering or unsafe
cargo test -p ringmpsc-rs --features loom,stack-ring --test loom_tests --release
crates/ringmpsc/scripts/loom-mutation-check.sh   # each tail/head and closed-flag Release/Acquire (29) is caught by a loom test
# Miri: the nightly CI pins (MIRI_TOOLCHAIN in .github/workflows/verify.yml)
cargo +nightly-2026-09-17 miri test -p ringmpsc-rs --features stack-ring --test miri_tests
cargo +nightly-2026-09-17 miri test -p ringmpsc-rs --features stack-ring --test consume_panic_tests
MIRIFLAGS="-Zmiri-preemption-rate=0.1" cargo +nightly-2026-09-17 miri test -p ringmpsc-rs --test miri_overlap_test
MIRIFLAGS="-Zmiri-preemption-rate=0.1" cargo +nightly-2026-09-17 miri test -p ringmpsc-rs --features stack-ring --test miri_stack_overlap_test
MIRIFLAGS="-Zmiri-preemption-rate=0.1" cargo +nightly-2026-09-17 miri test -p ringmpsc-rs --test miri_double_consumer_test
# Tree Borrows: the same five with -Zmiri-tree-borrows added to MIRIFLAGS

# Model-based testing (Quint spec → ITF traces → Rust assertions)
cargo test -p ringmpsc-rs --features quint-mbt --release

# Lean 4 proofs of window.rs (Charon + Aeneas; setup in crates/ringmpsc/lean/README.md)
crates/ringmpsc/lean/scripts/check.sh

# Benchmarks
cargo bench -p ringmpsc-rs
cargo bench -p ringmpsc-rs --features stack-ring --bench stack_vs_heap
cargo bench -p ringwal

# Formal model checking (Quint >= 0.32.0, JDK 21+)
cd crates/ringmpsc/tla && quint verify RingSPSC.qnt --main=RingSPSC --invariant=safetyInvariant --backend=tlc
cd crates/ringmpsc/tla && quint verify RingSPSCLiveness.qnt --main=RingSPSCLiveness --temporal=eventuallyConsumed --backend=tlc
cd crates/ringmpsc/tla && quint verify RingSPSCLiveness.qnt --main=RingSPSCLiveness --temporal=producerProgress --backend=tlc
cd crates/ringmpsc/tla && quint verify ChannelMPSC.qnt --main=ChannelMPSC --invariant=safetyInvariant --backend=tlc
cd crates/ringmpsc/tla && quint verify ChannelMPSCLiveness.qnt --main=ChannelMPSCLiveness --temporal=committedItemsConsumed --backend=tlc
```

## Critical Rules

### `--release` is Required for Correctness
Lock-free algorithms rely on optimized codegen. Never run correctness or concurrency tests in debug mode. Exception: Miri, which interprets MIR instead of running compiled code, so `--release` does not apply to it.

### Unsafe — Mandatory `// Safety:` Comment
Every `unsafe` block must cite which invariant (`INV-*`) makes it sound:
```rust
// Safety: idx bounded by mask, slot initialized (head ≤ idx < tail per INV-INIT-01)
unsafe { buffer[idx].assume_init_read() }
```

### Invariants Module
Each crate has `src/invariants.rs` with `debug_assert!` macros keyed to `INV-*` IDs from `spec.md`. When adding invariant checks, add the macro there and reference the spec ID.

### Memory Ordering (Minimum Sufficient)
| Pattern | Ordering |
|---------|----------|
| Metrics counters | `Relaxed` |
| Single-writer cache (`UnsafeCell`) | n/a |
| Publish data to consumer | `Release` |
| Read published data | `Acquire` |
| Store-buffering handshake: `WakeFlag` (`ringmpsc/src/wake.rs`, INV-CH-06) | `fence(SeqCst)` on both sides |

Library code uses `SeqCst` nowhere else (tests may, for simple flags and counters). The `WakeFlag` fences are the one exception: each side stores, then loads the other side's word (commit then flag; flag then tail), and only two `SeqCst` fences stop both loads from reading the old values. Weakening them to `AcqRel` brings back the lost wake-up; the loom tests `loom_wake_flag_no_lost_wakeup*` fail without them.

### Reservation API — Critical Footgun
`reserve(n)` **may return fewer slots than `n`** due to ring wrap-around. Always loop:
```rust
while remaining > 0 {
    if let Some(mut r) = ring.reserve(remaining) {
        // The reservation may hold fewer than `remaining` slots, and a commit
        // publishes only what was written into it.
        r.extend(items.by_ref());
        remaining -= r.commit();
    }
}
```

### `MaybeUninit` Writes
Use `slot.write(value)` — never `*slot = value` (drops an uninitialized value → UB).

### Cache Line Alignment
Hot atomics need `#[repr(align(128))]` — Intel prefetches 2 × 64-byte lines.

### Backpressure
Ring full → `reserve()` returns `None`. Retry with backoff; never spin.

### Async Trait Objects (`span_collector`)
`impl Future` in traits is not object-safe. Pattern: native trait + boxed companion trait + blanket impl. See `span_collector/src/exporter.rs`.

## Error Handling

| Context | Rule |
|---------|------|
| Library | `Result`/`Option` — never `.unwrap()` |
| Tests | `.expect("reason")` |
| Binary entry | `.expect("fatal: reason")` |

## Clippy

Pedantic baseline. Workspace `Cargo.toml` allows: `cast_possible_truncation`, `cast_possible_wrap`, `cast_sign_loss`, `too_many_lines`, `module_name_repetitions`, and several formatting lints. Check root `Cargo.toml` `[workspace.lints.clippy]` before adding new allows.

## Feature Flags

| Flag | Crate | Effect |
|------|-------|--------|
| `stack-ring` | ringmpsc-rs | `StackRing`/`StackChannel` — inline buffer, compile-time capacity. Was 2.1× faster than heap for SPSC on M1 (`a2affaf`). With #60's benchmark method (checksummed consumers, untimed startup), stack leads SPSC on both machines (M1 1.43×, M5 Pro 1.08×). On M1 it also leads at 2P and 4P; on M5 Pro heap leads there by 6–8%. Both machines are level at 8P (README) |
| `loom` | ringmpsc-rs | `Ring`, `StackRing`, `Channel` and the metrics use loom's atomics and cells (`src/sync.rs`), so the loom tests run the real code. Loom types only work inside `loom::model`: use it with `--test loom_tests` only |
| `quint-mbt` | ringmpsc-rs | Model-based tests: Quint ITF traces replayed against `Ring` and `StackRing`. Turns on `stack-ring` |
| `allocator-api` | ringmpsc-rs | Nightly custom allocator API (`cargo +nightly test ... --features allocator-api`; the pinned stable toolchain rejects it) |
| `numa` | ringmpsc-rs | NUMA-aware allocation via `libc` |

## Adding New Crates

1. `crates/<name>/Cargo.toml` + `src/lib.rs`; add to `[workspace.members]`
2. Create `spec.md` with `INV-*` invariants
3. Create `src/invariants.rs` with `debug_assert!` macros per spec
4. Use `workspace = true` for all shared deps

## Skills (Slash Commands)

See `SKILLS.md` at the workspace root for the full hierarchy. Quick reference:

| Command | Purpose |
|---------|---------|
| `/verify` | Full pre-merge suite (the three below, then the Lean proofs via `crates/ringmpsc/lean/scripts/check.sh`) |
| `/verify-concurrency` | Loom + Miri for `ringmpsc` |
| `/verify-spec` | TLA+/Quint model check + ITF trace replay |
| `/verify-invariants` | spec.md ↔ invariants.rs INV-* cross-check (all crates) |
| `/test-workspace` | Full test matrix, all crates + feature flags |
| `/test-crate <pkg>` | Single crate, all feature combos |
| `/audit-unsafe` | Unsafe blocks missing `// Safety:` or INV-* citation |
| `/audit-ordering` | Atomic ordering correctness (no SeqCst outside the `WakeFlag` fences, correct Acquire/Release) |
| `/new-crate <name>` | Scaffold Cargo.toml, spec.md, invariants.rs, SKILLS.md |
| `/spec-sync` | Diff INV-* IDs between spec.md and invariants.rs |
| `/bench [target]` | Criterion benchmarks with results summary |
| `/docreview` | Documentation quality review |

Per-crate `SKILLS.md` files: `crates/ringmpsc/SKILLS.md`, `crates/ringwal/SKILLS.md`, `crates/ringmpsc-stream/SKILLS.md`, `crates/span_collector/SKILLS.md`.

## Key Documentation

| Path | Content |
|------|---------|
| `crates/ringmpsc/spec.md` | Canonical invariant spec — source of all `INV-*` IDs |
| `crates/ringmpsc/FAQ.md` | Design rationale |
| `crates/ringmpsc/PERFORMANCE.md` | Benchmark analysis |
| `crates/ringmpsc/tla/` | TLA+ and Quint formal specs |
| `docs/CUSTOM_ALLOCATORS.md` | Allocator integration guide |
| `docs/FORMAL_VERIFICATION_WORKFLOW.md` | TLA+/Quint workflow |
| `docs/model-based-testing-in-agentic-development.md` | MBT + ITF trace methodology |
| `docs/self-verified-pipeline.md` | End-to-end verification pipeline |
