Audit atomic memory ordering usage across all crate source files for compliance with the project's minimum-sufficient ordering rules (from CLAUDE.md):

| Pattern | Required ordering |
|---------|------------------|
| Metrics counters (`fetch_add`, etc.) | `Relaxed` |
| Publish data to consumer (`tail.store`) | `Release` |
| Read published data (`tail.load`) | `Acquire` |
| Store-buffering handshake in `WakeFlag` (`crates/ringmpsc/src/wake.rs`, INV-CH-06) | `fence(SeqCst)` on both sides, and the `fence_seqcst()` it calls in `registry.rs` |
| Any other pattern in library code | Never `SeqCst` (test modules and `tests/` may use it for simple flags and counters) |

Search all `.rs` files under `crates/*/src/` for atomic operations: `.load(`, `.store(`, `.fetch_add(`, `.fetch_sub(`, `.compare_exchange(`, `.compare_exchange_weak(`, `.swap(`, and `fence(`.

Flag these violations:
1. **SeqCst anywhere except the `WakeFlag` fences** — always wrong elsewhere in this codebase. Those two fences (`producer_should_wake`, `consumer_will_park`) are required: the store-buffering pattern needs them, and the loom tests `loom_wake_flag_no_lost_wakeup*` fail without them. Don't flag them or suggest `AcqRel`
2. **Metrics store/fetch with non-Relaxed** — look for `metrics`, `count`, `span` variable names paired with non-Relaxed ordering
3. **Consumer `load` with non-Acquire** — look for `tail.load` or `head.load` on the consumer side using Relaxed or Release
4. **Producer `store` with non-Release** — look for `tail.store` on the producer side using Relaxed or Acquire

Report each violation as `file:line — found <Ordering>, expected <Ordering> (<reason>)`.

Note: context matters — some loads on cached local copies correctly use Relaxed. Flag for human review rather than auto-correcting.
