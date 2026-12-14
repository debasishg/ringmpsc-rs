# ringlean: Lean 4 proofs for `window.rs`

Phase 0 of [`RINGLEAN_DESIGN.md`](../../../RINGLEAN_DESIGN.md). It proves, for all inputs, the index and window arithmetic that `Ring` and `StackRing` pass to their `unsafe` code. The proofs are about the production source: Charon and Aeneas translate `crates/ringmpsc/src/window.rs` into Lean, so there is no hand-written model to drift from the code.

| Path | Contents |
|---|---|
| `RingmpscRs/` | **Generated** by Aeneas from `window.rs`. Never edit; rerun `scripts/check.sh`. |
| `RingLean/Window.lean` | Hand-written theorems about the generated definitions. |
| `scripts/check.sh` | Regenerates `RingmpscRs/`, checks the proofs, audits axioms, checks citations. |
| `scripts/Audit.lean` | Axiom audit: every theorem in `RingLean.*` may use only `propext`, `Classical.choice`, `Quot.sound`. |
| `lakefile.toml`, `lake-manifest.json`, `lean-toolchain` | Lean project, pinned to the Aeneas release that generates `RingmpscRs/`. |

## What is proved

| Theorem | Property | Used by |
|---|---|---|
| `slot_index_spec` | `slot_index(seq, cap-1) = seq mod cap < cap` | consume loops |
| `occupancy_spec`, `occupancy_val` | `occupancy` is exact under INV-SEQ-01; truncated to `usize` otherwise | `len`, consume, `Drop` |
| `request_len_spec` | `min(n, cap)` for a partial request; otherwise `n`, or 0 if `n > cap` | `reserve` |
| `reserve_window_spec` | the exact reservation: `None` iff there is nothing to take, else `idx = tail mod cap`, `idx + len ≤ cap`, `1 ≤ len ≤ want`, `len ≤` free space | `reserve`, `make_reservation` |
| `reserve_window_disjoint` | the window shares no buffer slot with the consumer's `[head, tail)`, whether decided by `cached_head` or a fresh `head` | `make_reservation` |
| `advance_seq_spec` | `advance_seq(seq, n) = seq + n` without `u64` wrap | commit, advance, consume |
| `commit_bound` | committing `n ≤ len` slots keeps `tail - cached_head ≤ cap` (INV-SEQ-04) and `tail - head ≤ cap` (INV-SEQ-01) | `commit` |
| `consume_end_le_tail` | a bounded consume ends at or before `tail` | `consume_up_to*` |
| `free_space_spec` | `free_space ≤ cap`; equals `cap - (tail - head)` under INV-SEQ-01 | `reserve_window` |
| `free_space_stale_conservative` | a stale `cached_head` never reports more space than the real `head` | — (the same fact for `free_space` alone) |
| `write_window_spec` | window starts at `tail mod cap`, `idx + len ≤ cap`, `len ≤ n`, `len = min(n, cap - idx)`, non-empty if `n ≥ 1` | `reserve_window` |
| `read_window_spec` | `None` iff `tail ≤ head` (#17); otherwise `idx + len ≤ cap`, `len ≤ tail - head`, non-empty under INV-SEQ-01 | `readable`, `peek` |
| `consume_count_spec` | `consume_count = min(avail, max)` | `consume_up_to*` |
| `windows_disjoint`, `reservation_disjoint` | a reservation `free_space` allows, laid out by `write_window`, maps to no buffer slot in the consumer's `[head, tail)` | `reserve_window_disjoint` uses the first; the second is the fresh-`head` case |

Every `_spec` theorem also proves the function **cannot panic**: Aeneas models overflow as failure, and the specs state the result is `ok`.

**`usize` width.** Aeneas leaves the width of `usize` abstract (32 or 64 bits), so `u64 as usize` is a truncating cast in the model, and every theorem holds on both widths. Two results depend on the premise `tail - head ≤ cap` (INV-SEQ-01) for exactly this reason: on a 32-bit target, without it, a distance of `2^32` would truncate to 0.

**No `u64` wrap-around.** The theorems use real `u64` arithmetic but do not cover sequence numbers wrapping past `u64::MAX`. `read_window` compares `tail <= head` without wrapping, so after a wrap it would report the ring as empty, and `reservation_disjoint` assumes `head ≤ tail`. INV-SEQ-03 rules wrap out (about 584 years at 10⁹ messages per second).

**The rings can't bypass it.** `free_space` and `write_window` are private to `window.rs`, so `reserve_window` is the only way the rings can size a reservation (#65). `check.sh` also fails on `wrapping_add` or `wrapping_sub` in `ring.rs` and `stack_ring.rs`. Neither catches a ring that passes the wrong arguments, such as `tail` and `head` swapped, or a plain `tail + n`.

**Assumed, not proved here.** Premises named after `spec.md` invariants (INV-SEQ-01, INV-SEQ-03, INV-SEQ-04, INV-ORD-03, INV-MEM-02) are maintained by the ring protocol. INV-SEQ-01, INV-SEQ-03, INV-ORD-03 and INV-MEM-02 are covered by Verus, Quint and MBT. INV-SEQ-04 (`cached_head ≤ head` and `tail - cached_head ≤ cap`) gives the `hlag` and `hview` premises of `reserve_window_disjoint`. `commit_bound` proves that a commit keeps the second, if `n` is at most the reservation's length: `Reservation` ensures that, and `StackRing::commit` makes it the caller's duty. Quint checks both (`cachesLag`, `cacheBound`), and `debug_assert_cached_head_lags!` and `debug_assert_cached_head_bound!` check it in the `reserve` fast path, which CI runs with debug assertions on. Memory orderings are covered by loom and Miri.

## Citations

`// Safety:` comments in `crates/ringmpsc/src/` (today `ring.rs` and `stack_ring.rs`) cite theorems as `[lean: reserve_window_spec, ...]`, next to the `INV-*` IDs they rely on. Keep each `[lean: ...]` list on one line. `check.sh` fails if a cited name is not an audited theorem, or if `src/` has no citations at all.

## Running

```bash
crates/ringmpsc/lean/scripts/check.sh                     # regenerate + prove + audit
crates/ringmpsc/lean/scripts/check.sh --check-generated   # also fail if RingmpscRs/ was stale (/verify, CI)
```

`/verify` runs it (step 4). `cargo build` and `cargo test` do not; see the design doc, "When proofs run". CI runs it in `.github/workflows/lean.yml` on pushes and pull requests that touch any file under `crates/ringmpsc/src/` (citations are checked across all of it), the crate manifest, the workspace `Cargo.toml` or `Cargo.lock`, or this directory. When upgrading Aeneas, also update `AENEAS_TAG` and `CHARON_TOOLCHAIN` there.

### One-time setup

```bash
# Lean version manager
brew install elan-init              # or: curl https://elan.lean-lang.org/elan-init.sh -sSf | sh

# Aeneas release (bundles aeneas, charon, charon-driver); must match `rev` in lakefile.toml
mkdir -p ~/tools/aeneas && cd ~/tools/aeneas
gh release download nightly-2026.11.24-fb44cb4 -R AeneasVerif/aeneas -p 'aeneas-macos-aarch64.tar.gz'
tar xzf aeneas-macos-aarch64.tar.gz

# Charon's Rust toolchain (see ~/tools/aeneas/rust-toolchain)
rustup toolchain install nightly-2026-09-17 -c rustc-dev -c llvm-tools -c rust-src -c miri

# Lean dependencies at the versions pinned in lake-manifest.json, plus the
# Mathlib cache (several GB, first time only). Don't run `lake update` here:
# it re-resolves dependencies and rewrites the pinned manifest.
cd crates/ringmpsc/lean && lake exe cache get
```

Set `AENEAS_DIR` if the release is unpacked somewhere other than `~/tools/aeneas`. Charon builds into `target/charon` so its nightly artifacts don't mix with normal builds.

### Upgrading Aeneas

Change the release tag above, `rev` in `lakefile.toml`, and `lean-toolchain` together (`lean-toolchain` must match `backends/lean/lean-toolchain` in that Aeneas commit), then `lake update` and rerun `check.sh`.

## Adding a function

1. Write it in `window.rs`: safe, pure, no generics, `if`/`else` rather than `min`/`saturating_sub`.
2. Run `check.sh` to regenerate `RingmpscRs/Funs.lean`.
3. Add a `_spec` theorem to `RingLean/Window.lean`, stating the postcondition as `f args ⦃ r => ... ⦄`. A new file in `RingLean/` also needs an `import` in `scripts/Audit.lean`.
4. Cite it from the `// Safety:` comment that relies on it.
5. Mutation-check it: break the function in `window.rs` and confirm `check.sh` fails.
