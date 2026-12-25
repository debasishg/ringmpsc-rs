Run concurrency verification for the `ringmpsc-rs` crate. This covers two complementary tools, in five steps:

**Step 1 — Loom (exhaustive state-space exploration)**
```
cargo test -p ringmpsc-rs --features loom,stack-ring --test loom_tests --release
```
Under the `loom` feature, `Ring`, `StackRing` and `Channel` run on loom's atomics (`src/sync.rs`), and loom explores their thread interleavings up to the tests' preemption bound. It takes about three and a half minutes on an M1; do not interrupt it. If it finds a violation it prints the failing schedule. `stack-ring` adds the `StackChannel` tests.

**Step 1b — Loom mutation check**
```
crates/ringmpsc/scripts/loom-mutation-check.sh
```
Weakens each Release/Acquire on `tail` and `head` in `ring.rs` and `stack_ring.rs`, and on the rings' and channels' `closed` flags, to Relaxed, one at a time (29 in all, each in a named function), on a temporary copy of the workspace. Fails unless the loom test named for each mutation fails with a causality violation or its own assertion. About a minute.

**Step 2 — Miri (undefined behaviour detection)**
```
cargo +nightly-2026-09-17 miri test -p ringmpsc-rs --features stack-ring --test miri_tests
cargo +nightly-2026-09-17 miri test -p ringmpsc-rs --features stack-ring --test consume_panic_tests
```
Miri interprets Rust MIR to detect use-after-free, out-of-bounds reads, invalid `MaybeUninit` access, and data races. Use the nightly CI pins (`MIRI_TOOLCHAIN` in `.github/workflows/verify.yml`), so a newer or older Miri doesn't give a different result. `consume_panic_tests` panics inside consume handlers over `Box`-owning items, so a double drop on unwind (INV-DROP-03) shows up as a double free.

**Step 3 — Miri, threads overlapping**
```
MIRIFLAGS="-Zmiri-preemption-rate=0.1" \
  cargo +nightly-2026-09-17 miri test -p ringmpsc-rs --test miri_overlap_test
MIRIFLAGS="-Zmiri-preemption-rate=0.1" \
  cargo +nightly-2026-09-17 miri test -p ringmpsc-rs --features stack-ring --test miri_stack_overlap_test
MIRIFLAGS="-Zmiri-preemption-rate=0.1" \
  cargo +nightly-2026-09-17 miri test -p ringmpsc-rs --test miri_double_consumer_test
```
Runs a `Channel`, a `StackRing` and a `StackChannel` producer concurrently with their consumer (about half a minute under Miri). `miri_overlap_test` checks that neither side still borrows slots it has handed over (INV-RES-04). `miri_double_consumer_test` races two threads for the one consumer (INV-CH-02). The preemption rate makes Miri switch threads often enough for them to overlap.

**Step 4 — Miri under Tree Borrows**

Steps 2 and 3 again, with `-Zmiri-tree-borrows` added to `MIRIFLAGS`. Stacked and Tree Borrows are different aliasing models, and each rejects programs the other accepts. CI runs both, and the threaded tests there with several seeds (`-Zmiri-many-seeds`).

Run every step even if one fails, and report each step's exit status separately. If any fails, show its full error output and identify which invariant (`INV-*`) the failure relates to if determinable.

Note: loom runs with `--release` — debug builds break lock-free algorithms by changing code layout and disabling optimisations the safety proofs rely on. Miri takes no `--release`: it interprets MIR rather than running compiled code.
