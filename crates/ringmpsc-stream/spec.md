# Async Stream Pipeline Specification

This document defines the invariants for the `ringmpsc-stream` crate, which provides async `Stream`/`Sink` adapters for ringmpsc channels.

**Rust 2024 Edition**: Uses `futures-core::Stream` and `futures-sink::Sink` traits with `pin_project_lite` for pinning.

## 1. Stream Invariants

> **Note on numbering**: Invariants within each section are grouped by logical relationship, not strictly by number. For example, INV-STREAM-02 (Hybrid Polling) and INV-STREAM-05 (Register-Then-Recheck) are presented together because they describe the two complementary halves of the wakeup mechanism. INV-STREAM-03 and INV-STREAM-04 cover backpressure and shutdown and appear later.

### INV-STREAM-01: Per-Producer FIFO Ordering
```
∀ producer P: items from P are yielded in send order
```
Items from a single producer are received in the order they were sent. No global ordering across producers (inherits from ringmpsc).

**Implementation**: Delegates to `Consumer::consume_all_owned()` (the channel's one consumer handle, owned by `RingReceiver`), which preserves per-ring FIFO.

### INV-STREAM-02: Hybrid Polling
```
wake_condition = data_notify.notified() ∨ poll_interval.tick()
```
The receiver uses event-driven wakeup (via `Notify`) with a configurable poll interval as a safety net for batching and edge cases.

**Rationale**: The register-then-recheck pattern (INV-STREAM-05) closes the in-flight race window (items arriving during `poll_next` execution). The timer is required for waking the task when items arrive between `poll_next` calls, since the `Notified` future is stack-local and dropped on return. The timer also enables batching.

**Configuration**: `StreamConfig::poll_interval` (default: 10ms)

### INV-STREAM-05: Register-Then-Recheck (Notification Race Fix)
```
data_notified.poll(cx) → Pending  →  re-drain ring buffer
```
Before registering, the receiver sets its wake flag (INV-SINK-03), so a
send from then on either is seen by the re-drain or notifies. After
registering the waker via `data_notified.poll(cx)`, the receiver
immediately re-drains the ring buffer. This closes the in-flight race
window where a producer pushes an item and calls `notify_one()` between
the last drain and the waker registration.

**Scope**: This fix covers items arriving *during* `poll_next` execution.
Items arriving *after* `poll_next` returns `Pending` are handled by
the timer (INV-STREAM-02), since the `Notified` future is dropped on
return and `notify_one()` can only store a permit, not wake the task.

**Race sequence (without this fix)**:
1. Consumer drains ring → empty
2. Consumer calls `data_notify.notified()` → creates `Notified` future
3. Producer pushes item → calls `notify_one()` → wakes task
4. Consumer polls `data_notified` → `Pending` (notification consumed by wake)
5. Consumer returns `Poll::Pending` → `data_notified` dropped
6. On re-entry: `data_pending` is false → skips drain → items stuck until timer

**Fix**: Step 4½ — after `Pending`, drain the ring. Any items found were
pushed in the race window.

**Location**: [src/receiver.rs](src/receiver.rs) — register-then-recheck block

**Assertion**: `debug_assert_recheck_after_register!` in [src/invariants.rs](src/invariants.rs)

**Registration that lasts**: the wait on `data_notify` is stored in the receiver (`data_wait`) and kept across polls. A `Notified` dropped while pending leaves the waiter list, so a wait made of a local `Notified` registered nothing once `poll_next` returned `Pending`, and an idle receiver only woke on its poll tick. Tested with a 30 s poll interval by `test_idle_receiver_wakes_for_data_without_tick` and `test_shutdown_signal_wakes_idle_receiver`.

### INV-STREAM-06: Timer Tick Loop (Waker Registration Guarantee)
```
loop { poll_tick(cx) → Ready: drain, continue; Pending: break }
```
`tokio::time::Interval::poll_tick()` only registers the waker when it returns
`Poll::Pending`. If called once and it returns `Ready` (first tick fires
immediately on construction), the waker is never registered and the timer
permanently stops waking the task.

**Bug (without this fix)**:
1. `Interval` created → first tick is immediately `Ready`
2. `poll_tick(cx)` returns `Ready` → drains ring, returns items
3. On next `poll_next` call, `poll_tick(cx)` returns `Ready` again (elapsed)
4. Eventually no ticks are elapsed → `poll_tick` returns `Pending` (registers waker)
5. But if `poll_next` only called `poll_tick` once per invocation, step 4 never happens
6. Timer is dead → receiver relies solely on `Notify` (which drops on return) → stall

**Fix**: Loop over `poll_tick` calls, consuming all elapsed `Ready` ticks,
until `Pending` is returned. The `Pending` return registers the waker for the
next tick, keeping the timer alive.

**Location**: [src/receiver.rs](src/receiver.rs) — timer polling loop

**Assertion**: `debug_assert_timer_pending_reached!` (structural — placed at Pending branch)

### INV-STREAM-03: Backpressure Relief Signaling
```
consume_count > 0 → backpressure_notify.notify_waiters()
```
After draining items, the receiver notifies waiting senders that space is available.

**Location**: [src/receiver.rs](src/receiver.rs)

### INV-STREAM-04: Graceful Shutdown Drain
```
shutdown() → drain_all_remaining → yield_all_buffered → return None
```
Shutdown drains all committed items before terminating the stream.

## 2. Sink Invariants

### INV-SINK-01: No Item Loss on Backpressure
```
try_send(item) returns Err(item) on full ring (item preserved)
send(item).await blocks until space available or closed
```
Items are never lost due to backpressure. Uses `reserve()`/`commit()` internally.

**Implementation**: [src/sender.rs](src/sender.rs) - uses `Producer::reserve()` which returns `None` when full, preserving the item.

### INV-SINK-02: Single Producer Per Ring
```
∀ RingSender: backed by exactly one Producer (one Ring)
RingSender: !Clone
```
Each `RingSender` owns a unique `Producer`. Cloning is not allowed to preserve the single-producer-per-ring invariant.

**Enforcement**: `RingSender` does not implement `Clone`. New senders via `SenderFactory::register()`.

### INV-SINK-03: Data Arrival Notification
```
successful_send ∧ receiver_may_wait → data_notify.notify_one()
```
After a successful send, the sender notifies the receiver if it may be parked. A receiver can be parked in two places:
- **Waiting for data.** It sets a wake flag (`ringmpsc_rs::WakeFlag`, ringmpsc INV-CH-06) before it registers on `data_notify` and rechecks the rings (INV-STREAM-05), and clears it whenever it runs: at the start of each poll, and before it returns items its last recheck found. With a `SeqCst` fence on each side, either that recheck sees the item or the sender sees the flag and notifies, so no wake-up is lost.
- **Ending the stream** (INV-SHUT-04), waiting for open send sections to end. That wait doesn't set the flag, so a sender whose section ends after the close (`SendSection::end` returns `true`) always notifies. Closes are rare, so this costs nothing on the hot path.

Senders don't notify a running receiver because `notify_one()` is a `SeqCst` compare-and-swap on the one `Notify` every sender shares. Calling it on every send made senders contend on that cache line, so four senders were slower in total than one (#49). The flag is on its own cache line, which senders only read while the receiver runs.

## 3. Channel Invariants

### INV-CH-01: Explicit Registration
```
SenderFactory::register() → Result<RingSender, StreamError>
SenderFactory: Clone  (can be shared across threads)
RingSender: !Clone    (one sender per ring)
```
Producers must explicitly register. The factory is cloneable, but each registration returns a unique sender.

**Rationale**: Matches ringmpsc semantics; avoids hidden `Arc<Mutex<Producer>>` overhead.

### INV-CH-02: Shared Notify Pair
```
(SenderFactory, RingReceiver) share:
  - data_notify: Arc<Notify>        // sender → receiver
  - backpressure_notify: Arc<Notify> // receiver → sender
  - shutdown_state: Arc<ShutdownState>
```
The sender factory and receiver share notification handles for bidirectional signaling.

### INV-CH-03: Closure Semantics
```
SenderFactory::close() → new register() calls return Closed
                       → every existing sender's next send returns Closed
                         (its ring is closed), and senders waiting for space
                         are woken to see that
RingReceiver::shutdown() → same close, then drains remaining items → returns None
ShutdownSignal::shutdown() → same close
dropping the RingReceiver → same close (blocked senders return Closed)
```
Every close path goes through `ShutdownState::close()`: it marks shutdown as initiated (so `is_shutdown()` is true after any close), closes the send gates and then the core channel, and wakes the receiver and blocked senders. After a close, a `Sink` `flush` with nothing pending returns `Ok`: everything `start_send` accepted was committed and will be received.
A send that returned `Ok` before the close is always received (INV-SHUT-04). For the `Sink` API, that means `poll_flush` / `flush` returning `Ok`: `start_send` / `feed` returning `Ok` only means the item was accepted, and it may still be pending. If the channel closes before it is flushed, `flush` returns `Closed` and `RingSender::take_pending()` returns the unsent item.

## 4. Shutdown Invariants

### INV-SHUT-01: Oneshot Signal
```
shutdown() → shutdown_tx.send(()) → consumer loop receives signal
```
Shutdown is triggered via oneshot channel, matching span_collector's pattern.

### INV-SHUT-02: Wake Blocked Senders
```
shutdown → backpressure_notify.notify_waiters()
```
During shutdown, blocked senders are woken so they can observe the closed state.

### INV-SHUT-03: Composable with take_until
```
// External cancellation via CancellationToken
let stream = receiver.take_until(token.cancelled());
```
The internal oneshot handles programmatic shutdown; external `take_until` enables hierarchical cancellation.

### INV-SHUT-04: Sent Implies Received
```
send returns Ok  →  the receiver yields the item before it returns None
```
"Send returns `Ok`" means `try_send` / `send` / `send_cloned` returning `Ok`, or `Sink::poll_flush` (`flush`, `SinkExt::send`) returning `Ok`. A `start_send` / `feed` `Ok` is not covered on its own: the item may still be pending, and on a close it is handed back by `take_pending()` instead of being sent.
Every send commits inside a *send section* of its producer's gate (`ringmpsc_rs::SendGates`, ringmpsc INV-CH-05): it opens one before reserving (failing if the channel is closed) and ends it after committing. Each producer has its own gate on its own cache line, so senders don't contend with each other; the only other writer is the close, once. The receiver returns `None` only after it sees the channel closed and every gate quiet (`is_closed_and_quiet()`, Acquire) and drains once more; each section's end is a Release, so that drain sees every commit. Sections are a single non-blocking reserve and commit, never a wait for space. While one is open after the close, the receiver waits on `data_notify` (a sender ending a section after the close calls `notify_one`), in a wait stored across polls, with the poll timer as a fallback; it doesn't spin.

## 5. Memory Ordering

### INV-ORD-01: Notify Synchronization
```
sender: write_to_ring → fence(SeqCst) → if receiver_may_wait { notify_one() }
         ↓ (synchronizes-with)
receiver: set wake flag → fence(SeqCst) → re-drain, or notified().await → read_from_ring
```
Data visibility comes from the ring itself: the commit is a Release store of `tail` and the drain an Acquire load. The two `SeqCst` fences make sure that a send the re-drain misses sees the wake flag and notifies (ringmpsc INV-CH-06).

### INV-ORD-02: Shutdown State
```
shutdown_state (per-producer send gates + closed flag):
  - close(): every gate fetch_or(CLOSED), Release; then closed.store, Release
  - is_closed(): Acquire; is_closed_and_quiet(): Acquire on the flag and each gate
  - begin_send(id): compare_exchange(0, IN_SECTION) on gate id; Relaxed on success, Acquire on failure (pairs with close)
  - end of a send section: fetch_and(!IN_SECTION), Release (publishes its commit)
```
Per gate, every change is a read-modify-write on one word, so each section's Release heads a release sequence that the receiver's Acquire load reads from (INV-SHUT-04, ringmpsc INV-CH-05).

## 6. Configuration

| Parameter | Default | Description |
|-----------|---------|-------------|
| `poll_interval` | 10ms | Safety net poll frequency |
| `batch_hint` | 64 | Target items per drain cycle |

**Presets**:
- `StreamConfig::low_latency()`: 1ms poll, batch 16
- `StreamConfig::high_throughput()`: 50ms poll, batch 256

## 7. Error Handling

### INV-ERR-01: Error Types
```rust
pub enum StreamError {
    Full,                            // Ring buffer full (recoverable)
    Closed,                          // Channel closed (terminal)
    RegistrationFailed(ChannelError), // Too many producers
    ShutDown,                        // Stream shut down
}
```

### INV-ERR-02: Recoverability
```
is_recoverable(Full) = true
is_terminal(Closed | ShutDown) = true
```
`Full` errors can be retried; `Closed`/`ShutDown` are permanent.

---

## Verification

| Invariant | Test Coverage | debug_assert! Location |
|-----------|--------------|------------------------|
| INV-STREAM-01 | FIFO ordering tests | N/A (structural - ring buffer guarantees) |
| INV-STREAM-02 | Timer + notify interaction tests | N/A (behavioral - tokio::select!) |
| INV-STREAM-03 | Backpressure tests | `receiver.rs` → `debug_assert_backpressure_signaled!` |
| INV-STREAM-04 | Shutdown drain tests | `receiver.rs` → `debug_assert_shutdown_drained!` |
| INV-STREAM-05 | Lost-wakeup regression tests (timer disabled) | `receiver.rs` → `debug_assert_recheck_after_register!` |
| INV-STREAM-06 | Burst pattern tests (verify timer stays alive) | `receiver.rs` → `debug_assert_timer_pending_reached!` (structural) |
| INV-SINK-01 | try_send preservation tests | `sender.rs` → `debug_assert_item_preserved!` |
| INV-SINK-02 | Compile-time (no Clone impl) | N/A (compile-time via `!Clone`) |
| INV-SINK-03 | `test_no_lost_wakeup_without_timer` (60 s poll timer, so only a notify can wake a parked receiver), `send_ending_after_shutdown_wakes_the_receiver` (a send ending after `rx.shutdown()`); the wake flag itself: ringmpsc `loom_wake_flag_no_lost_wakeup*` | `sender.rs` → `debug_assert_data_notified!` (structural marker) |
| INV-CH-01 | Registration tests | `channel.rs` → `debug_assert_explicit_registration!` |
| INV-CH-02 | Structural | N/A (structural - shared Arc) |
| INV-CH-03 | Close/shutdown tests (`test_waiting_sender_returns_closed_on_factory_close`, `test_send_after_factory_close_is_closed`) | N/A (behavioral) |
| INV-SHUT-01 | Graceful shutdown tests | `shutdown.rs` → `debug_assert_shutdown_signaled!` |
| INV-SHUT-02 | Graceful shutdown tests | `shutdown.rs` → `debug_assert_senders_woken!` |
| INV-SHUT-04 | `receiver_waits_for_an_open_send_section` (deterministic, `sender.rs`), `test_every_ok_send_is_received_across_close` (concurrent senders vs close); the gates themselves: ringmpsc `loom_gate_section_before_close_is_drained` | `receiver.rs` → `debug_assert_quiet_at_end!`; ringmpsc `invariants.rs` → `gate.rs` (`debug_assert_section_was_open!`) |

## debug_assert! Macros

All runtime invariant checks are in [src/invariants.rs](src/invariants.rs):

| Macro | Invariant | Purpose |
|-------|-----------|---------|
| `debug_assert_backpressure_signaled!` | INV-STREAM-03 | Verify backpressure_notify.notify_waiters() called after drain |
| `debug_assert_shutdown_drained!` | INV-STREAM-04 | Verify all items consumed before returning None |
| `debug_assert_recheck_after_register!` | INV-STREAM-05 | Verify post-registration re-drain caught items in race window |
| `debug_assert_timer_pending_reached!` | INV-STREAM-06 | Structural: placed at Pending branch of timer loop to document waker registration |
| `debug_assert_item_preserved!` | INV-SINK-01 | Verify item returned on reserve failure |
| `debug_assert_data_notified!` | INV-SINK-03 | Structural: marks the notify in `end_send` (the tests check it) |
| `debug_assert_explicit_registration!` | INV-CH-01 | Document explicit registration via factory |
| `debug_assert_shutdown_signaled!` | INV-SHUT-01 | Verify shutdown oneshot sent |
| `debug_assert_senders_woken!` | INV-SHUT-02 | Verify blocked senders woken on shutdown |
| `debug_assert_quiet_at_end!` | INV-SHUT-04 | Verify the stream ends only once closed and every send gate is quiet |

## Related Specifications

- [Ring Buffer Specification](../ringmpsc/spec.md) - Underlying guarantees
- [Span Collector Specification](../span_collector/spec.md) - Similar async patterns
