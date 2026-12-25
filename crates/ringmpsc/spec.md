# Ring Buffer Specification

This document defines the invariants that ALL ring buffer implementations (`Ring<T>`, `StackRing<T, N>`) must satisfy. Violations indicate bugs.

## 1. Memory Layout Invariants

### INV-MEM-01: Cache Line Alignment
Hot atomic fields (`tail`, `head`, `cached_head`, `cached_tail`) must be 128-byte aligned to prevent false sharing on Intel/AMD CPUs that prefetch adjacent cache lines.

**Implementation**: `CacheAligned<T>` wrapper with `#[repr(align(128))]`
**Location**: [src/ring.rs#L56-L68](../src/ring.rs#L56-L68)

The `Ring`'s metrics counters follow the same rule: the producer's (`messages_sent`, `batches_sent`) and the consumer's (`messages_received`, `batches_received`) each sit on a 128-byte line of their own, apart from each other and from the line holding `config` and the buffer pointer, which both sides read on every operation (`src/metrics.rs`, #60).

### INV-MEM-02: Power-of-Two Capacity
Buffer capacity must be a power of 2 to enable efficient index wrapping via bitwise AND (`idx & mask`) instead of modulo.

**Enforced by**: `Config::new()` panics if `ring_bits` invalid; `StackRing` uses compile-time assertion
**Test**: Config validation tests

### INV-MEM-03: Fixed-Size Buffer
Buffer size is determined at construction and never changes. No resizing, no reallocation.

**Implementation**: `Box<[MaybeUninit<T>]>` (heap) or `[MaybeUninit<T>; N]` (stack)

### INV-MEM-04: Allocator Safety Contract
Custom allocators (via `BufferAllocator`) must satisfy:
1. `allocate(capacity)` returns a buffer of exactly `capacity` elements.
2. The memory is valid for reads and writes for the buffer's lifetime.
3. The buffer's `Deref`/`DerefMut` targets are contiguous slices.
4. The buffer's `Drop` correctly deallocates the memory.

Violating these invariants causes undefined behavior in the ring buffer's unsafe hot path (depends on INV-INIT-01).

**Enforced by**: `unsafe trait BufferAllocator` — the `unsafe` keyword places the burden of proof on the implementor.
**Location**: [src/allocator.rs](../src/allocator.rs)

### INV-ALLOC-01: Alignment Guarantee
`AlignedAllocator<ALIGN>` must produce buffer pointers aligned to `ALIGN` bytes. `ALIGN` must be a power of two and ≥ `align_of::<T>()`.

**Implementation**: Over-allocates by `ALIGN - 1` bytes, rounds up the interior pointer.
**Verified by**: `debug_assert!` in `AlignedAllocator::allocate()`, runtime test `test_aligned_allocator_buffer_is_actually_aligned`.

### INV-ALLOC-02: Zero Overhead Default
`HeapAllocator` is a zero-sized type. `Ring<T>` and `Ring<T, HeapAllocator>` have identical size and machine code. No indirection or vtable.

**Verified by**: `static_assert!(size_of::<HeapAllocator>() == 0)` (compile-time)

### INV-NUMA-01: Memory Placement
`NumaAllocator::allocate()` must place memory on the requested NUMA node (when `mbind` succeeds). On single-node systems or when `mbind` returns `ENOSYS`/`EINVAL`, pages remain on the default node.

**Verified by**: `/proc/self/numa_maps` inspection in tests (Linux only), `debug_assert_numa_placement!` macro.

### INV-NUMA-02: Fallback Safety
On non-NUMA platforms (macOS, Windows), `NumaAllocator` must produce a valid buffer satisfying INV-MEM-04. The fallback delegates to `HeapAllocator`.

**Verified by**: `test_numa_allocator_fallback` in `tests/numa_tests.rs`.

### INV-NUMA-03: Policy Determinism
`NumaPolicy::RoundRobin` assigns nodes in strictly increasing cyclic order across sequential `allocate()` calls: `0, 1, ..., N-1, 0, 1, ...` where N is the number of NUMA nodes.

**Verified by**: `test_numa_allocator_round_robin` in `tests/numa_tests.rs`, `debug_assert!` on counter monotonicity.

### INV-NUMA-04: Mapping Length
On Linux, a `NumaBuffer`'s mapping length is a multiple of the size of page it was mapped with: the default huge page size (`Hugepagesize` in `/proc/meminfo`) with `MAP_HUGETLB`, the base page size otherwise. It covers the buffer, and `Drop` unmaps exactly that region. A buffer of zero bytes (a zero-sized `T` or zero capacity) maps nothing and unmaps nothing. For a huge-page mapping, `munmap` rejects a length that isn't whole huge pages, so breaking this leaks the mapping (#59).

**Verified by**: `test_numa_huge_page_rings_free_their_pages_on_drop` in `tests/numa_tests.rs` (Linux with huge pages reserved: `HugePages_Free` returns to its starting value), unit tests of `round_up_to_page` and `parse_huge_page_size` in `numa.rs`, `debug_assert_numa_mapping_len!` and `debug_assert_numa_unmapped!`.

## 2. Sequence Number Invariants

### INV-SEQ-01: Bounded Count
```
0 ≤ (tail - head) ≤ capacity
```
The number of items in the ring never exceeds capacity and is never negative.

**Verified by**:
- Lean: `commit_bound` (a commit of up to the open reservation's length keeps `tail - head ≤ capacity`, for any `head` at or past the view the reservation was decided by).
- Quint: `boundedCount`.
- `debug_assert_bounded_count!` in `commit`, and `assert_head_not_past_tail!` (also on in release builds) in `advance`.

### INV-SEQ-02: Monotonic Progress
```
head_new ≥ head_old
tail_new ≥ tail_old
```
Head and tail only increase (using wrapping arithmetic). They never decrease.

**Enforced by**: Only `commit_internal()` advances tail, only `advance()` advances head

### INV-SEQ-03: ABA Prevention via Unbounded Sequences
Using u64 sequences instead of wrapped indices prevents ABA problem. At 10 billion msg/sec, wrap-around takes ~58 years.

**Critical for**: Lock-free correctness without epoch-based reclamation

### INV-SEQ-04: Producer Cache Bound
```
cached_head ≤ head    and    0 ≤ (tail - cached_head) ≤ capacity
```
The producer's cached copy of `head` lags the real `head`, but `tail` never runs more than `capacity` past it. The lag holds because the cache is only ever set to a value loaded from `head`, which only moves forward (INV-SEQ-02). The bound holds because the producer only reserves what `window::reserve_window` allows for `cached_head`, so it never commits past `cached_head + capacity`; and each refresh sets `cached_head` to the real `head`, where INV-SEQ-01 gives the same bound.

These are the `hlag` and `hview` premises of the Lean theorem `reserve_window_disjoint`, which shows that a reservation decided by a stale `cached_head` never touches an unread slot. `free_space_stale_conservative` states the same two (`hlag`, `hstale`) for the free space alone.

**Verified by**:
- Lean: `commit_bound` proves that a commit keeps the bound, given that it held at the `reserve`. The lag is assumed there.
- Quint: `cachesLag` (the lag) and `cacheBound` (the bound), both part of `safetyInvariant` in `tla/RingSPSC.qnt`. Verus's `caches_lag` covers the lag only.
- `debug_assert_cached_head_lags!` and `debug_assert_cached_head_bound!` in the `reserve` fast path of `Ring` and `StackRing`. They are `debug_assert!`s, so a plain `--release` build compiles them out. CI's `test ringmpsc with debug assertions` step runs the ringmpsc tests optimized but with `CARGO_PROFILE_RELEASE_DEBUG_ASSERTIONS=true`, so they are checked on every push; Miri runs them too.

### INV-SEQ-05: Shadow Indices
```
outside a commit:   shadow_tail = tail
outside a consume:  shadow_head = head
```
Each side keeps a private copy of the index it alone writes: the producer of `tail`, the consumer of `head`. Each copy sits on its owner's line, next to `cached_head` or `cached_tail`. The owner reads its index from the copy and only ever stores the atomic, which the other side and observers (`len`, `is_empty`) still read. A commit writes the copy and then stores the atomic with Release; a consume (`advance`, or the `ConsumedHead` guard at the end of a consume loop, also on unwind) does the same for `head`. Between those two writes only the owner runs, and it doesn't read the copy, so outside them the two are equal.

Why: on aarch64, loading an address right after a Release store (`stlr`) to it is slow (#60 measured 3.0–3.6 ns against 1.28 ns), and the producer did that on every `reserve` and `commit`.

The copies are single-writer cells, like the caches (INV-SW-01, INV-SW-02). Nothing else changes: the atomics are stored with the same orderings, and the other side reads them as before.

**Verified by**:
- `debug_assert_shadow_matches!` wherever an owner reads its copy (`Ring` and `StackRing`), against a `Relaxed` load of the atomic. The owner is the atomic's only writer, so by coherence that load returns its last store. Compiled out of plain `--release` builds; CI's debug-assertion step and Miri run it.
- loom (`tests/loom_tests.rs`): the copies are loom cells, so a read of one by the other side, without a happens-before edge, is reported. The existing tests run every producer and consumer path with them.
- Quint: not modelled. Each Quint step is atomic, so `tl` and `hd` already stand for both the copy and the atomic; a separate variable would equal them in every state by construction.

## 3. Memory Initialization Invariants

### INV-INIT-01: Initialized Range
```
buffer[i] is initialized  ⟺  head ≤ sequence(i) < tail
```
Slots in range `[head, tail)` contain valid `T` values written by the producer.

**Enforced by**: only a commit moves `tail`, so every commit must publish written slots only.
- `Ring`: commits go through `Reservation`, which counts the slots written into it (`push`, `extend`, `extend_from_slice`) and publishes only that prefix. There is no safe access to the raw slots, so an unwritten slot can't be published (#32).
- `StackRing` / `StackProducer`: `commit` is an `unsafe fn` whose contract requires the first `n` reserved slots to have been written (#15). It can't be checked, so it can't be safe.

### INV-INIT-02: Uninitialized Range  
```
buffer[i] is uninitialized  ⟺  sequence(i) < head ∨ sequence(i) ≥ tail
```
Slots outside `[head, tail)` are logically empty. `reserve()` returns `&mut [MaybeUninit<T>]` because these slots have no valid data yet.

### INV-INIT-03: Reservation Exclusivity
```
reservation.slice ⊆ buffer[tail..tail+n]  (before commit)
```
A `Reservation` grants exclusive write access to uninitialized slots. The producer must write valid `T` values before calling `commit()`.

**Location**: [src/reservation.rs](../src/reservation.rs)

## 4. Single-Writer Invariants (SPSC Property)

### INV-SW-01: Producer-Owned Fields
| Field | Writer | Reader |
|-------|--------|--------|
| `tail` | Producer only | Consumer (Acquire) |
| `cached_head` | Producer only | Producer only |
| `metrics.messages_sent`, `metrics.batches_sent` | Producer only | Any thread (Relaxed) |

### INV-SW-02: Consumer-Owned Fields
| Field | Writer | Reader |
|-------|--------|--------|
| `head` | Consumer only | Producer (Acquire) |
| `cached_tail` | Consumer only | Consumer only |
| `metrics.messages_received`, `metrics.batches_received` | Consumer only | Any thread (Relaxed) |

**Enforced by**: every consumer method on `Ring` takes `&mut self`, and a `Channel` (or `StackChannel`) hands out at most one `Consumer` (`StackConsumer`) at a time, whose methods also take `&mut self`. See INV-CH-02. `StackRing`'s consumer methods take `&self` (it is `Sync`, and `StackChannel::get_ring` hands out `&StackRing`), so each is an `unsafe fn` (`peek`, `advance`, `consume_batch`, `consume_batch_owned`, `consume_up_to`) whose contract requires every consumer call on the ring to be ordered by happens-before with every other: one thread, or a Release/Acquire hand-off such as `StackChannel::consumer`. Calls that merely do not overlap in time are not enough, since a stale `head` load could then move `head` backwards.

#### Metrics counters (INV-SW-01, INV-SW-02)

The producer's metrics counters are producer-owned fields (INV-SW-01) and the consumer's are consumer-owned (INV-SW-02), enforced as for `tail` (see INV-SW-01's **Enforced by**) and `head` (above). Because each counter has one writer, an add is a `Relaxed` load and a `Relaxed` store, not a read-modify-write. A second writer would lose counts (wrong, but not undefined behavior); `tests/loom_tests.rs` shows both cases (`loom_single_writer_counter`, `loom_counter_two_writers_lose_a_count`).

### INV-SW-03: Buffer Slot Ownership
```
buffer[idx] written by producer  →  head ≤ idx < tail
buffer[idx] read by consumer     →  head ≤ idx < tail
```
Producer and consumer never access the same slot simultaneously because:
- Producer writes to `[tail, tail+n)` then publishes via Release on tail
- Consumer reads from `[head, tail)` after Acquire on tail

## 5. Memory Ordering Invariants

### INV-ORD-01: Producer Publish Protocol
```rust
// Fast path (cached)
tail.load(Relaxed)           // Only producer writes tail
cached_head (UnsafeCell)     // No ordering needed - single writer

// Slow path (refresh cache)
head.load(Acquire)           // Synchronizes with consumer's Release

// Commit
write_data_to_buffer()       // No ordering - protected by protocol
tail.store(new_tail, Release) // PUBLISHES writes to consumer
```

### INV-ORD-02: Consumer Read Protocol
```rust
// Fast path (cached), taken only if cached_tail > head
head.load(Relaxed)           // Only consumer writes head
cached_tail (UnsafeCell)     // No ordering needed - single writer

// Slow path (refresh cache), whenever cached_tail <= head
tail.load(Acquire)           // SYNCHRONIZES with producer's Release

// Advance
read_data_from_buffer()      // No ordering - protected by protocol
head.store(new_head, Release) // Publishes consumption to producer
```

`cached_tail` may trail `head`: `consume_batch*` and `consume_up_to*` advance `head` from a direct Acquire load of `tail`, and `advance` moves it without loading `tail` at all. Neither updates the cache. So the fast path must *compare* `cached_tail > head`, not test `cached_tail.wrapping_sub(head) != 0`, which wraps when the cache trails (#17). The same holds for `StackRing::peek`.

### INV-ORD-03: Happens-Before Chain
```
producer.write(data) → producer.tail.store(Release)
    ↓ (synchronizes-with)
consumer.tail.load(Acquire) → consumer.read(data)
```

Head never passes tail: `advance(n)` requires `n ≤ tail - head`.

**Enforced by**: `assert_head_not_past_tail!` in `Ring::advance` and `StackRing::advance`. Unlike the other invariant macros, it is on in every build profile, because a head past tail makes the next consume read unwritten slots (#14). It compares `n` with the available count, so an `n` that would wrap `head + n` around is rejected too.

## 6. Reservation Invariants

### INV-RES-01: Partial Reservation
`reserve(n)` may return a `Reservation` with `len() < n` due to buffer wrap-around. The ring provides contiguous slices only. Apart from that, `reserve(n)` is all-or-nothing on free space: it returns `None` unless `n` slots are free.

A reservation is never empty: `Some` holds at least one slot.

The crate-internal `reserve_up_to(n)` (`Ring::reserve_up_to_shared`, `StackRing::reserve_up_to`) may also come up short because fewer than `n` slots are free. It reserves `min(n, free space, capacity)` (and still stops at the end of the buffer) and returns `None` only when nothing is free, `n` is 0, or the ring is closed. Batch `send` loops over it, so a batch larger than the free space sends what fits (#50). Both are decided by `window::reserve_window`, which `Ring` and `StackRing` share.

**Verified by**: Lean `request_len_spec` and `reserve_window_spec` (the exact length, when the result is `None`, and that `Some` is never empty) and `reserve_window_disjoint` (the window holds no unread slot); `debug_assert_reservation_progress!` in both batch `send` loops (every pass writes at least one item), and the #50 unit and Miri tests (`send_*`, `reserve_is_still_all_or_nothing`, `miri_*_send_larger_than_free_space_across_the_wrap`).

**Critical Pattern**:
```rust
while remaining > 0 {
    if let Some(mut r) = ring.reserve(remaining) {
        remaining -= r.len(); // MAY BE < remaining!
        // ... write ...
        r.commit();
    }
}
```

### INV-RES-02: Commit-or-Drop
A `Reservation` must either:
1. Call `commit()` to publish writes, OR
2. Be dropped without commit (writes discarded, tail unchanged)

### INV-RES-03: Pointer Validity
The raw `ring_ptr` in `Reservation` is valid for lifetime `'a` because:
1. The reservation borrows the Ring for `'a` (its `_borrow` marker)
2. Producer holds `Arc<Ring<T>>`, ensuring Ring outlives Reservation

**Location**: [src/reservation.rs](src/reservation.rs)

### INV-RES-04: No Borrow Outlives the Hand-Off
Storing `tail` hands the committed slots to the consumer, and storing `head` hands the read slots back to the producer. The other side may access them from that store on, so no reference to them may still be live when it runs.

A reference passed to a function, even inside a struct or to a closure, counts as live until that function returns, whether or not it is used again. So a function must not store the index while one of its arguments holds a reference to the slots (#76):
- `Reservation` holds a raw pointer, because `commit(self)` takes it by value. It borrows the slots only while writing.
- `recv` keeps the readable slice in a local whose last use comes before `advance`.

`StackRing::reserve` and `peek` return raw pointers. Their contracts leave the rule to the caller.

**Verified by**: `commit_holds_no_borrow_of_published_slots` and `recv_holds_no_borrow_of_released_slots` in [tests/miri_overlap_test.rs](tests/miri_overlap_test.rs), under Miri with Stacked Borrows. Both failed before #76 was fixed.

## 7. Drop Safety Invariants

### INV-DROP-01: Ring Cleanup
`Ring::drop()` must drop all items in `[head, tail)` to prevent memory leaks for types that own heap allocations.

**Implementation**: [src/ring.rs#L680-L695](../src/ring.rs#L680-L695)
```rust
fn drop(&mut self) {
    for i in 0..count {
        let idx = ((head as usize).wrapping_add(i)) & mask;
        unsafe { ptr::drop_in_place(buffer[idx].as_mut_ptr()); }
    }
}
```

### INV-DROP-02: Consumption Cleanup
`consume_batch()` transfers ownership via `assume_init_read()`. Items are dropped after the handler returns.

### INV-DROP-03: No Double-Drop
Each item is dropped exactly once:
- Either by `Ring::drop()` (unconsumed items)
- Or by consumption (handler receives ownership)

This must hold when the handler, or `T::drop` of an item being consumed, panics inside a consume loop. A consume loop moves each item out of its slot before it runs user code, so `head` must already be past that slot if the user code unwinds. Otherwise `Ring::drop()` or the next consume treats the moved-out items as live and drops or delivers them again.

The ring destructors give a weaker guarantee. If `T::drop` panics while `Ring::drop()` or `StackRing::drop()` drops the unconsumed items, the items after it are leaked: never dropped twice, but never dropped at all. If that destructor already runs during an unwind, the second panic aborts the process.

**Enforced by**: every consume loop (`Ring::consume_batch*` / `consume_up_to*`, `StackRing::consume_batch*` / `consume_up_to`) tracks its position in a `ConsumedHead` guard (`ring.rs`). The loop advances the guard after it moves an item out and before it calls the handler, and the guard's `Drop` stores `head` with `Release`, on a normal exit and on unwind alike.

## 8. Channel-Level Invariants

### INV-CH-01: One Ring Per Producer
Each `Producer<T>` is assigned a unique `Ring<T>`. No two producers share a ring.

**Enforced by**: `register()` hands out each ring id once. `Producer` and `StackProducer` are not `Clone`, and they are `Send` but not `Sync`, so their `&self` methods (`push`, `send`) can't run on two threads at once (INV-SW-01). Safe code has no other way to write a ring: `Channel::get_ring` hands out `&Ring`, which can't reserve. `StackChannel::get_ring` hands out `&StackRing`, whose `reserve` / `commit` are `unsafe fn`s. Their contract (the producer contract in `StackRing`'s docs) requires every producer call on a ring to be ordered by happens-before with every other, and rules out calls made around a live `StackProducer` for that ring. Calls that merely don't overlap in time are not enough.

### INV-CH-02: Single Consumer
At most one consumer drains a channel's rings at any time. No concurrent consumption of the same ring.

A consume moves items out of `[head, tail)` with `assume_init_read()` before it publishes the new head, so two concurrent consumers would both move out the same items, violating INV-DROP-03.

**Enforced by**:
- `Channel::consumer()` claims a flag with `swap(true, Acquire)` and fails with `ChannelError::ConsumerTaken` while a `Consumer` exists. `Consumer::drop` releases it with `store(false, Release)`, so a later consumer, on any thread, happens-after everything the previous one did.
- `Consumer` is not `Clone`, and its methods take `&mut self`.
- `Channel::get_ring()` hands out `&Ring`, which cannot consume (consumer methods need `&mut Ring`).
- `StackChannel::consumer()` / `StackConsumer` follow the same protocol.

**Verified by**: `tests/miri_double_consumer_test.rs` (Miri, both borrow models), `compile_fail` doctests on `Consumer`, `StackConsumer` and `Channel::get_ring`.

### INV-CH-03: Per-Producer FIFO
Messages from a single producer are received in send order. No global ordering across producers.

### INV-CH-04: Registration Bound and Close
The registered producer count never exceeds `max_producers` (`P` for `StackChannel`), not even for an instant, so `rings[..count]` is always in bounds. Every `register()` that succeeds is ordered before `close()`, which then closes that producer's ring; every `register()` ordered after `close()` fails with `Closed`. A closed ring accepts no new writes: a `reserve` that starts after `close()` returns gets `None`, and `push` / `send` return `false` / `0`, on both `Ring` and `StackRing`. One already in progress may still commit, because `close()` doesn't wait for producers, so a final drain belongs after the producers are done. The channel's `is_closed()` turns true only after every ring is closed, so during a close `register()` can already fail with `Closed` while `is_closed()` is still false. Items committed before the close can still be consumed. A ring's `close()` is Release and its `is_closed()` Acquire, so a consumer that sees a ring closed also sees every item its producer committed before closing it. `producer_count()` synchronizes with `register()`: seeing `k` means seeing what the first `k` registering threads did before registering.

**Enforced by**: the count and a closed bit share one atomic word (`src/registry.rs`). `register()` claims an id with a CAS loop that fails instead of passing the limit, and `close()` sets the bit with one `fetch_or`, which returns the count at that moment, closes those rings, and only then sets the channel flag that `is_closed()` reads (Release / Acquire). All the claims and the `fetch_or` are read-modify-writes on the same word, so they fall in one total order without `SeqCst`. A successful claim is AcqRel and `producer_count()` loads with Acquire. `Ring::reserve_shared` and `StackRing::reserve` check the ring's closed flag.

### INV-CH-05: Lossless Close (send gates)
For code that sends through producers and reports success to its callers: every send that got a section from `SendGates::begin` commits before the consumer's final drain, so that drain sees its item. A send whose `begin` comes after `SendGates::close` gets `None` and sends nothing.

**Enforced by**: `src/gate.rs`. One word per producer id, each on its own cache line, so a send touches only its own producer's line. `begin` is `compare_exchange(0, IN_SECTION)` (Relaxed on success, which reads only the initial 0 or the producer's own earlier end; Acquire on failure, pairing with `close`), the section's end is `fetch_and(!IN_SECTION)` (Release), and `close` is `fetch_or(CLOSED)` (Release) on every gate. These are read-modify-writes on one word per gate, so for each gate the open and the close are ordered: an open after the close fails, and an open before it shows `IN_SECTION` until its end. The consumer's final drain waits for `is_quiet()` (every gate exactly `CLOSED`, Acquire), which reads from a release sequence headed by each section's end, so it sees every commit. Sections are short and never wait for space: one non-blocking reserve and commit, or, for a batch `send`, a run of them that ends when the batch is sent or a reserve finds the ring full or closed.

### INV-CH-06: Wake Flag (no lost consumer wake-up)
For a consumer that parks when its rings are empty and producers that wake it only when it may be parked: after a commit, either the consumer's last recheck before parking sees the item, or the producer sees that the consumer may be parked and wakes it.

```
producer: commit (Release);  fence(SeqCst);  if flag == 1 { wake }
consumer: flag = 1;          fence(SeqCst);  recheck rings;  park
```

**Enforced by**: `src/wake.rs`. `wake_flag()` returns the shared `WakeFlag` for producers and one `WakeConsumer`, the only writer: not `Clone`, with `&mut self` methods. The flag is one word on its own cache line: 1 (`consumer_will_park`) before the consumer registers its waker and rechecks, 0 (`consumer_is_awake`) whenever it runs, each only on a change. The consumer remembers what it last stored, so it never loads the word to decide. Producers only load it (`producer_should_wake`), so it stays shared in their caches and they don't contend. The two `SeqCst` fences fall in one total order: if the producer's is first, the recheck sees the commit; if the consumer's is first, the producer's load sees the flag set, or a later clear, after which the consumer sets it again before it next parks. The flag must be set before the recheck, never after.

---

## Verification

| Invariant | Test Coverage | debug_assert! Location |
|-----------|--------------|------------------------|
| INV-MEM-01 | Manual inspection (no runtime check possible) | N/A (structural) |
| INV-MEM-02 | Compile-time assertions | `config.rs`, `stack_ring.rs` |
| INV-MEM-03 | Structural (no resize API) | N/A (structural) |
| INV-SEQ-01 | Lean `commit_bound`; [tests/integration_tests.rs](tests/integration_tests.rs) | `invariants.rs` → `ring.rs`, `stack_ring.rs` |
| INV-SEQ-02 | [tests/integration_tests.rs](tests/integration_tests.rs) | `invariants.rs` → `ring.rs`, `stack_ring.rs` |
| INV-SEQ-03 | [tests/integration_tests.rs](tests/integration_tests.rs) | `invariants.rs` → `ring.rs`, `stack_ring.rs` |
| INV-SEQ-04 | Lean `commit_bound` (a commit keeps the bound; the lag is a premise); Quint `cachesLag` and `cacheBound`; dynamically in debug builds, under Miri, and in CI's optimized `test ringmpsc with debug assertions` step | `invariants.rs` → `ring.rs`, `stack_ring.rs` (`reserve` fast path) |
| INV-SEQ-05 | `debug_assert_shadow_matches!` (debug builds, Miri, CI's debug-assertion step); loom, whose cells report a copy read by the wrong side | `invariants.rs` → `ring.rs`, `stack_ring.rs` (every read of a copy) |
| INV-INIT-01 | [tests/miri_tests.rs](tests/miri_tests.rs) (UB detection) | `invariants.rs` → `ring.rs`, `stack_ring.rs` |
| INV-INIT-02 | [tests/miri_tests.rs](tests/miri_tests.rs) (UB detection) | N/A (reservation API prevents) |
| INV-INIT-03 | Structural (borrow checker) | N/A (structural) |
| INV-SW-* | [tests/loom_tests.rs](tests/loom_tests.rs) on the real `Ring`, `StackRing` and `Channel` (`src/sync.rs`; interleavings up to 2 preemptions): a wrap test per consume path (`consume_all`, `_owned`, `_up_to`, `_up_to_owned`, `recv`; on `StackChannel` also `peek`/`advance`), partial reservations, partial batch `send`, `close` racing push, `len()` and `is_empty()` from an observer thread, a drain after the producer closes its ring. Each ring records its buffer accesses in one loom cell per slot, so loom reports two sides touching a slot without a happens-before edge | N/A (checked by loom) |
| INV-ORD-* | The same loom tests. `scripts/loom-mutation-check.sh` weakens each Release/Acquire on `tail` and `head` in `ring.rs` and `stack_ring.rs`, and on the rings' and channels' `closed` flags, to Relaxed, one at a time (29), and fails unless the loom test named for it reports a causality violation or fails its own assertion | N/A (checked by loom) |
| INV-RES-01 | Lean `reserve_window_spec`, `reserve_window_disjoint`; [tla/RingSPSC.qnt](tla/RingSPSC.qnt) (`reservationContiguous`, `writtenWithinReservation`, `reservationDisjoint`); `prop_partial_reservation`; #50 tests (`send_*`, `reserve_is_still_all_or_nothing`, `miri_*_send_larger_than_free_space_across_the_wrap`) | `invariants.rs` → `ring.rs`, `stack_channel.rs` (`debug_assert_reservation_progress!` in batch `send`) |
| INV-RES-02 | Structural (Drop impl) | N/A (structural) |
| INV-RES-03 | [tests/miri_tests.rs](tests/miri_tests.rs) | `invariants.rs` → `reservation.rs` |
| INV-RES-04 | [tests/miri_overlap_test.rs](tests/miri_overlap_test.rs) (under Miri) | N/A (a live borrow can't be tested at run time) |
| INV-DROP-01 | [tests/miri_tests.rs](tests/miri_tests.rs) + manual review | `invariants.rs` → `ring.rs`, `stack_ring.rs` `Drop` impls |
| INV-DROP-02 | [tests/miri_tests.rs](tests/miri_tests.rs) | N/A (verified by Miri — `assume_init_read` + RAII) |
| INV-DROP-03 | `DropTracker` unit tests in `ring.rs`, `stack_ring.rs`; [tests/consume_panic_tests.rs](tests/consume_panic_tests.rs) (panicking handler on every consume loop, also under Miri) | N/A (structural: `ConsumedHead` guard) |
| INV-CH-01 | [tla/ChannelMPSC.qnt](tla/ChannelMPSC.qnt) (`idsUnique`); `Registry` unit tests (`claims_up_to_max_then_full`) | `registry.rs` (`Registry::claim` hands out each id once) → `channel.rs` `register()` |
| INV-CH-02 | Structural (single consumer API) | N/A (structural) |
| INV-CH-03 | [tests/integration_tests.rs](tests/integration_tests.rs), [tests/miri_stack_overlap_test.rs](tests/miri_stack_overlap_test.rs) (concurrent, under Miri) | `invariants.rs` → `channel.rs`, `stack_channel.rs` |
| INV-CH-06 | [tla/ChannelMPSC.qnt](tla/ChannelMPSC.qnt) (`noLostWakeup`; liveness `committedItemsConsumed`); [tests/loom_tests.rs](tests/loom_tests.rs) (`loom_wake_flag_no_lost_wakeup`, `loom_wake_flag_no_lost_wakeup_after_clear`, on the real `WakeFlagImpl`); `ringmpsc-stream` `test_no_lost_wakeup_without_timer` | `invariants.rs` → `wake.rs` (`debug_assert_wake_flag_owned!`: the word still holds what the consumer last stored, so nothing else wrote it) |
| INV-CH-05 | [tests/loom_tests.rs](tests/loom_tests.rs) (`loom_gate_section_before_close_is_drained`, on the real gates), `gate.rs` unit tests | `invariants.rs` → `gate.rs` |
| INV-CH-04 | [tla/ChannelMPSC.qnt](tla/ChannelMPSC.qnt) (`registryBound`, `noRegistrationAfterClose`, `channelClosedAfterRings`); [tests/loom_tests.rs](tests/loom_tests.rs) (`loom_register_vs_close`, `loom_register_never_exceeds_max`, on the real `Registry`; `loom_channel_closed_after_its_rings` and its stack twin, on the real channels), [tests/close_register_tests.rs](tests/close_register_tests.rs) | `invariants.rs` → `registry.rs` |
| INV-MEM-04 | `unsafe trait` contract | N/A (proof obligation on implementor) |
| INV-NUMA-02 | Non-Linux fallback path | `invariants.rs` → `numa.rs` non-Linux `allocate()` |
| INV-NUMA-04 | [tests/numa_tests.rs](tests/numa_tests.rs) (huge-page leak test, Linux), `numa.rs` unit tests | `invariants.rs` → `numa.rs` Linux `allocate_numa`, `NumaBuffer::drop` |
| INV-ALLOC-01 | [tests/allocator_tests.rs](tests/allocator_tests.rs) | `allocator.rs` → `AlignedAllocator::allocate()` |
| INV-ALLOC-02 | Compile-time `size_of` | N/A (ZST structural) |
| INV-INIT-01 | [tla/RingSPSC.qnt](tla/RingSPSC.qnt) (`initializedRange`), [tests/miri_tests.rs](tests/miri_tests.rs) | `invariants.rs` → `ring.rs`, `stack_ring.rs` |

---

## 9. Formal Specification (Quint)

The lock-free protocol is formally specified in [Quint](https://quint-lang.org/) for model checking. This complements the runtime `debug_assert!` checks and Loom tests. (The spec originated in TLA+; the `.tla`/`.cfg` pair was retired when Quint 0.32.0 gained the `leadsTo` temporal operator — see [docs/QUINT_0_32_UPGRADE.md](../../docs/QUINT_0_32_UPGRADE.md).)

**Location**: [tla/RingSPSC.qnt](tla/RingSPSC.qnt) and [tla/RingSPSCLiveness.qnt](tla/RingSPSCLiveness.qnt) (one ring), [tla/ChannelMPSC.qnt](tla/ChannelMPSC.qnt) and [tla/ChannelMPSCLiveness.qnt](tla/ChannelMPSCLiveness.qnt) (the channel around the rings)

### What the Model Covers

One producer and one consumer on one ring, step by step as the code runs (#63):

- The producer **reserves** a window (`reserve`, or the crate-internal `reserve_up_to` for a partial reservation), **writes** slots into it one at a time, and **commits** what it wrote. A reservation may hold fewer slots than asked for: it stops at the end of the buffer, and a partial one takes what is free. Space is checked against `cached_head` first, and `head` is reloaded only when that shows too little.
- The consumer reads two ways: **`recv`** (`readable` + `advance`) reads by `cached_tail` and reloads `tail` only when the cache shows nothing past `head`; **`consume_up_to`** / `consume_batch` load `tail` directly and leave `cached_tail` alone, so it can trail `head`. That is the state behind #17, and a `readable` that subtracted instead of comparing (the bug) fails `safetyInvariant` in four steps.
- **`close`** stops new reservations; one made before the close still commits.

Not covered here: `u64` wrap (see below). Several producers, the registry and the `WakeFlag` handshake are in `ChannelMPSC.qnt` (below).

### Invariant Mapping

| Spec Invariant | Quint Element | Description |
|----------------|---------------|-------------|
| INV-SEQ-01 | `boundedCount`, `reservationDisjoint` | `hd <= tl <= hd + CAPACITY`; the reservation never overlaps unconsumed items |
| INV-SEQ-02 | Action constraints | `hd`/`tl` only increase |
| INV-SEQ-04 | `cachesLag`, `cacheBound` | Caches lag the real cursors; `tl + reserved - cached_head <= CAPACITY` |
| INV-ORD-01/02 | `producerCommit`, `consumerRecv`, `consumerDrain`, the reserve slow path | Each step reads at most one variable the other side writes, as one atomic load does |
| INV-ORD-03 | `happensBefore` | `hd <= tl` |
| INV-RES-01 | `reservationContiguous`, `writtenWithinReservation` | One contiguous run; writes stay inside it |
| INV-INIT-01 | `initializedRange` | Live slots are exactly `[hd, tl + written)` |
| INV-CH-04 (ring) | `closedNoNewReservations` | After `close`, at most what was reserved before it is published |
| — | `noDeadlock` | While items are owed or unconsumed, a step other than `close` changes the state; each action's effect is computed with the model's own functions |
| Liveness | `eventuallyConsumed`, `producerProgress` | A finished producer's items are all consumed; a producer waiting on a stale `cached_head` gets space (each under the fairness it states) |

All invariants are conjuncts of `safetyInvariant`.

### Refinement Mapping (Quint → Rust)

| Quint Action | Rust Function |
|--------------|---------------|
| `producerReserve(n, partial)` | `ring.rs: reserve_impl()` (`reserve`, `reserve_up_to`): fast path, slow path, `None` |
| `producerWrite` | `Reservation::push` |
| `producerCommit` | `Reservation::commit` → `commit_internal()` (Release store of `tail`) |
| `close` | `Ring::close` |
| `consumerRecv(k)` | `Ring::recv`: `readable()` (cache, or reload `tail`), then `advance()` |
| `consumerDrain(max)` | `consume_up_to()` / `consume_batch()` |

### Running the Model Checker

```bash
cd crates/ringmpsc/tla

# Exhaustive safety checking via TLC (about 38,000 states, requires Quint ≥ 0.31.0, JDK 21+)
quint verify RingSPSC.qnt --main=RingSPSC --invariant=safetyInvariant --backend=tlc

# Exhaustive liveness checking via TLC (requires Quint ≥ 0.32.0, JDK 21+)
quint verify RingSPSCLiveness.qnt --main=RingSPSCLiveness --temporal=eventuallyConsumed --backend=tlc
quint verify RingSPSCLiveness.qnt --main=RingSPSCLiveness --temporal=producerProgress --backend=tlc

# The channel: registry, close, WakeFlag (about 968,000 states; safety ~10 s, liveness ~40 s)
quint verify ChannelMPSC.qnt --main=ChannelMPSC --invariant=safetyInvariant --backend=tlc
quint verify ChannelMPSCLiveness.qnt --main=ChannelMPSCLiveness --temporal=committedItemsConsumed --backend=tlc

# Symbolic model checking via Apalache (complementary, requires JDK 21+)
quint verify RingSPSC.qnt --main=RingSPSC --invariant=safetyInvariant
```

See [tla/README.md](tla/README.md) for prerequisites and detailed instructions.

### The Channel Model (`ChannelMPSC.qnt`)

Three producers try to register on a channel of two rings, each registered producer sends two items, and one consumer drains. Each ring is reduced to its `tail` and `head`; `RingSPSC.qnt` covers the ring itself.

- **Registration and close (INV-CH-04).** `register` claims the next id with one read-modify-write, or fails when the registry is closed or full. `close` sets the closed bit and reads the count in one `fetch_or`, closes the counted rings one by one, then sets the channel flag.
- **Sending.** A producer sends in two steps, as `push` does: `reserve`, which fails and stops the producer if its ring is closed, then `commit`, which always publishes. So a reservation taken before `close` can commit after it, as INV-CH-04 allows.
- **The wake handshake (INV-CH-06).** After each commit a producer runs `producer_should_wake` (fence, load the flag, notify if set). The consumer follows `RingReceiver::poll_next`: `consumer_is_awake`, drain every registered ring, and if that found nothing, `consumer_will_park` (set the flag, fence), recheck every ring, and park unless the recheck found items. A notify sent before the consumer parks is kept, as `tokio::sync::Notify` keeps a permit.
- **Memory.** An interleaving model is sequentially consistent, so the fences would mean nothing. The two stores of the handshake, a producer's `tail` and the consumer's flag, therefore go into a FIFO store buffer and reach memory one at a time, oldest first, in later steps; a fence waits for its own thread's buffer to drain. That is the reordering the two `SeqCst` fences stop. With either fence removed (`PRODUCER_FENCE` / `CONSUMER_FENCE = false`), TLC finds the lost wake-up: the producer's `tail` store is still buffered when it reads the flag as 0, and the consumer's recheck reads the old `tail` and parks.
- **What the model leaves out of the receiver.** Every pass drains each ring fully; the real `poll_next` gates its first drain on `data_pending` and caps each drain at `batch_hint`. There is no `poll_timer` fallback (the property holds without it), and the consumer never ends the stream on `is_closed()`. Ending the stream after a close, without stranding an item committed late, is INV-CH-05's send gates, which the loom tests cover, not this model.

| Spec Invariant | Quint Element | Description |
|----------------|---------------|-------------|
| INV-CH-04 | `registryBound`, `noRegistrationAfterClose`, `channelClosedAfterRings` | Never more producers than rings; no registration after the close's `fetch_or`; the channel reports closed only after every registered ring is |
| INV-CH-01 | `idsUnique` | Each registered producer has its own ring |
| INV-CH-06 | `noLostWakeup` | The consumer is never parked, with no notify pending, while a committed item waits and no producer is left to check the flag |
| — | `consumedPublished` | The consumer takes only what is published |
| Liveness | `committedItemsConsumed` | Once the producers are done, every committed item is consumed (with fairness for the consumer, the producers and the store buffers; none for `close`) |

Planted bugs that fail it: either fence removed, the flag set after the recheck instead of before, a registration that ignores the closed bit, a channel flag set before the rings are closed, and a close that reads a stale count. Both fence removals also fail `committedItemsConsumed`, and so does dropping the consumer's fairness.

There is no MBT driver for this module: its traces depend on when buffered stores reach memory, which a replay on the real code can't control. The loom tests run the same handshake and registry on the real code (`loom_wake_flag_no_lost_wakeup*`, `loom_commit_then_wake_flag_on_the_real_ring`, `loom_register_*`).

### Design Decision: Unbounded Integers

The Quint spec uses unbounded `int` instead of `u64` wrap-around because:
1. Invariants (bounded count, monotonicity) don't depend on overflow behavior
2. The model checker's state space is bounded by `MAX_ITEMS` anyway
3. Wrap-around correctness is a separate concern: the index arithmetic is proved in Lean (`window.rs`) and Verus checks the real `u64` arithmetic

At 10 billion msg/sec, `u64` wrap-around takes ~58 years—practically infinite.

### Property-Based Testing (Proptest)

The formal invariants are also encoded as proptest properties in [tests/property_tests.rs](tests/property_tests.rs):

| Quint Invariant | Proptest Function | Coverage |
|-----------------|-------------------|----------|
| `boundedCount` | `prop_bounded_count_ring`, `prop_bounded_count_stack_ring` | Ring, StackRing |
| Monotonic (action constraints) | `prop_monotonic_progress`, `prop_monotonic_progress_stack_ring` | Ring, StackRing |
| `happensBefore` | `prop_happens_before`, `prop_happens_before_stack_ring` | Ring, StackRing |
| INV-RES-01 | `prop_partial_reservation` | Ring |

Run with:
```bash
cargo test -p ringmpsc-rs --test property_tests --release
cargo test -p ringmpsc-rs --test property_tests --features stack-ring --release
```

### Quint Model-Based Testing

The [tests/quint_mbt.rs](tests/quint_mbt.rs) driver replays traces generated from [tla/RingSPSC.qnt](tla/RingSPSC.qnt) against both rings: the heap `Ring`, through a real one-producer `Channel<u64>`, and `StackRing<u64, 4>`, driven directly (#82). Each of its four runs has a version for each ring, with the same seed. A reservation stays open across steps while the consumer acts. After every step the driver reads `head`, `tail`, `cached_head` and `cached_tail` from the ring itself, through the test-only `Ring::mbt_state` and `StackRing::mbt_state` (feature `quint-mbt`), and compares them with the model, along with the open reservation's length and the `closed` flag. The same read checks INV-SEQ-05, and every consumed value must be the next one written. Two of the four runs use `stepLateClose`, which closes only after half the items are written, so traces spend longer on an open ring. A third uses `stepProducerHeavy`, which never closes and lets the producer outrun the consumer, so the ring is often full and `reserve` must return `None`.

Independently, the spec embeds 10 `run` scenarios executed by `quint test` (their names carry a `Test` suffix because `quint test`'s default `--match` only selects names containing "Test"):

| Embedded Quint Test | Description |
|---------------------|-------------|
| `initSatisfiesInvariantTest` | Initial state satisfies `safetyInvariant` |
| `sendTest` | Reserve, write and commit three items |
| `commitPublishesWrittenOnlyTest` | A commit publishes only what was written |
| `reserveStopsAtBufferEndTest` | A reservation stops at the end of the buffer |
| `partialReservationTest` | Stale `cached_head`: a full reservation fails, a partial one takes what is free |
| `cachedTailTrailsHeadTest` | After a direct consume, `cached_tail < hd`; `recv` reloads `tail` |
| `readByCachedTailTest` | `recv` reads only up to the cached tail |
| `recvStopsAtBufferEndTest` | `recv` stops at the end of the buffer, then continues from slot 0 |
| `closeLetsOutstandingCommitTest` | A closed ring refuses reservations; one made before still commits |
| `initializedRangeWrapAroundTest` | INV-INIT-01 after the buffer wraps |

Run with:
```bash
# Rust driver tests
cargo test -p ringmpsc-rs --test quint_mbt --features quint-mbt --release

# Quint CLI — embedded tests (Rust backend, default since Quint 0.31.0)
cd crates/ringmpsc/tla
quint test RingSPSC.qnt --main=RingSPSC

# Quint CLI — simulation with invariant checking
quint run RingSPSC.qnt --main=RingSPSC --invariant=safetyInvariant
```
