# RingMPSC-RS Workspace Instructions

Lock-free data structures built on **ring decomposition** (each producer gets a dedicated SPSC ring). The workspace contains six crates with the following dependency graph:

```
ringmpsc  ◄── ringmpsc-stream ◄── ringwal ◄── ringwal-store
    ▲                              ▲
    └──────── span_collector       └── ringwal-sim
```

## Architecture

| Crate | Purpose | Spec |
|-------|---------|------|
| `ringmpsc` | Core lock-free SPSC rings + MPSC channel (heap & stack variants) | [spec.md](../crates/ringmpsc/spec.md) |
| `ringmpsc-stream` | Async `Stream`/`Sink` adapters with backpressure | [spec.md](../crates/ringmpsc-stream/spec.md) |
| `ringwal` | Write-Ahead Log with per-writer SPSC rings, group commit, crash recovery | [spec.md](../crates/ringwal/spec.md) |
| `ringwal-store` | Storage backend trait and recovery-to-store bridge for ringwal | [spec.md](../crates/ringwal-store/spec.md) |
| `ringwal-sim` | Deterministic simulation testing framework for ringwal | — |
| `span_collector` | OpenTelemetry collector example (async batching, resilience) | [spec.md](../crates/span_collector/spec.md) |

**Key design**: Ring decomposition eliminates producer-producer contention. Each `Producer` owns one `Ring<T>`. Channel polls all rings sequentially on single consumer thread.

## Critical Patterns

### Invariants Module Pattern
Each crate has `src/invariants.rs` with `debug_assert!` macros referencing spec IDs:
```rust
// In invariants.rs
macro_rules! debug_assert_bounded_count {
    ($count:expr, $capacity:expr) => {
        debug_assert!($count <= $capacity, "INV-SEQ-01 violated: count {} > capacity {}", $count, $capacity)
    };
}
// Usage in ring.rs:
debug_assert_bounded_count!(count, self.capacity());
```

### Unsafe Code - Always Document
Every `unsafe` block requires `// Safety:` comment explaining why invariants hold:
```rust
// Safety: idx bounded by mask, slot initialized (head ≤ idx < tail per INV-INIT-01)
unsafe { buffer[idx].assume_init_read() }
```

### Memory Ordering (Minimum Required)
| Pattern | Ordering | Example |
|---------|----------|---------|
| Metrics | `Relaxed` | `spans_submitted.fetch_add(1, Relaxed)` |
| Single-writer cache | `UnsafeCell` | `cached_head` (producer-only) |
| Publish data | `Release` | `tail.store(new_tail, Release)` |
| Read published | `Acquire` | `tail.load(Acquire)` |

### Reservation API (Zero-Copy)
**Critical**: `reserve(n)` may return `len() < n` due to wrap-around. Always loop:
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

### Async Traits (span_collector pattern)
Native async traits (`impl Future`) aren't object-safe. Use boxed trait pattern:
```rust
trait SpanExporter { fn export(&self, batch: SpanBatch) -> impl Future<...> + Send; }
trait SpanExporterBoxed { fn export_boxed(&self, batch: SpanBatch) -> Pin<Box<dyn Future<...>>>; }
impl<T: SpanExporter> SpanExporterBoxed for T { ... }  // Blanket impl
```

## Development Commands

```bash
# Full workspace
cargo build --release && cargo test --workspace --release

# Crate-specific
cargo test -p ringmpsc-rs --features stack-ring --release
cargo test -p ringmpsc-stream --release
cargo test -p ringwal --release
cargo test -p span_collector --release

# Concurrency verification (ringmpsc only)
cargo test -p ringmpsc-rs --features loom,stack-ring --test loom_tests --release
crates/ringmpsc/scripts/loom-mutation-check.sh
cargo +nightly-2026-09-17 miri test -p ringmpsc-rs --features stack-ring --test miri_tests

# Benchmarks
cargo bench -p ringmpsc-rs
cargo bench -p ringmpsc-rs --features stack-ring --bench stack_vs_heap
cargo bench -p ringwal
```

### Concurrency Testing Requirements
- **Run loom tests** whenever changing atomic operations, memory ordering, or synchronization logic
- **Run miri tests** when modifying `unsafe` code or `MaybeUninit` handling
- Both loom and miri tests are **mandatory in CI/CD** before merge

### Formal Model Checking (ringmpsc only)
Quint specs in `crates/ringmpsc/tla/` verify lock-free invariants (requires Quint >= 0.32.0, JDK 21+):
```bash
cd crates/ringmpsc/tla && quint verify RingSPSC.qnt --main=RingSPSC --invariant=safetyInvariant --backend=tlc
cd crates/ringmpsc/tla && quint verify RingSPSCLiveness.qnt --main=RingSPSCLiveness --temporal=eventuallyConsumed --backend=tlc
cd crates/ringmpsc/tla && quint verify RingSPSCLiveness.qnt --main=RingSPSCLiveness --temporal=producerProgress --backend=tlc
cd crates/ringmpsc/tla && quint verify ChannelMPSC.qnt --main=ChannelMPSC --invariant=safetyInvariant --backend=tlc
cd crates/ringmpsc/tla && quint verify ChannelMPSCLiveness.qnt --main=ChannelMPSCLiveness --temporal=committedItemsConsumed --backend=tlc
```

## Error Handling Rules

| Context | Rule |
|---------|------|
| Library code | Return `Result`/`Option`, never `.unwrap()` |
| Tests | `.expect("reason")` acceptable |
| Binary entry | `.expect("fatal: reason")` for unrecoverable |

## Adding New Crates

1. Create `crates/<name>/` with `Cargo.toml`, `src/lib.rs`
2. Add to `[workspace.members]` in root `Cargo.toml`
3. **Create `spec.md`** documenting invariants with `INV-*` naming
4. **Create `src/invariants.rs`** with `debug_assert!` macros per spec
5. Use `workspace = true` for shared deps

## Gotchas

- **Debug builds break lock-free code** - always `--release` for correctness
- **128-byte alignment** required for hot atomics (cache line = 64B, Intel prefetches 2)
- **`MaybeUninit` writes** - use `slot.write(value)` not `*slot = value`
- **Backpressure** - ring full returns `None`, caller must retry with backoff
- **Stack rings** (`StackRing<T, N>`) are 2-3× faster but require compile-time capacity
