//! Debug assertion macros for ring buffer invariants.
//!
//! These macros provide runtime checks for the invariants documented in `spec.md`.
//! They are only active in debug builds (`#[cfg(debug_assertions)]`), so there is
//! zero overhead in release builds. The one exception is
//! `assert_head_not_past_tail`, which guards memory safety and stays on in
//! release builds.
//!
//! Used by both `Ring<T>` and `StackRing<T, N>`.

// =============================================================================
// INV-SEQ-01: Bounded Count
// =============================================================================

/// Assert that count does not exceed capacity.
///
/// **Invariant**: `0 ≤ (tail - head) ≤ capacity`
///
/// Used in: `commit_internal()` after computing `new_tail`
macro_rules! debug_assert_bounded_count {
    ($count:expr, $capacity:expr) => {
        debug_assert!(
            $count <= $capacity,
            "INV-SEQ-01 violated: count {} exceeds capacity {}",
            $count,
            $capacity
        )
    };
}

// =============================================================================
// INV-SEQ-04: Producer Cache Bound
// =============================================================================

/// Assert that `tail` is at most `capacity` past the producer's cached head.
///
/// **Invariant**: `0 ≤ (tail - cached_head) ≤ capacity`. The producer only
/// reserves what `window::reserve_window` allows for `cached_head`, so `tail`
/// never runs more than `capacity` past its cached view of `head`. This is the
/// `hview` premise of the Lean theorem `reserve_window_disjoint`, and
/// `commit_bound` proves that a commit keeps it.
///
/// Like `assert_head_not_past_tail!`, it does its own `u64` subtraction:
/// it checks a premise of the Lean theorems, so it can't use the functions
/// they prove.
///
/// Used in: the `reserve` fast path of `Ring` and `StackRing`
macro_rules! debug_assert_cached_head_bound {
    ($tail:expr, $cached_head:expr, $capacity:expr) => {
        debug_assert!(
            $tail.wrapping_sub($cached_head) <= $capacity as u64,
            "INV-SEQ-04 violated: tail {} is more than capacity {} past cached_head {}",
            $tail,
            $capacity,
            $cached_head
        )
    };
}

/// Assert that the producer's cached head lags the real head.
///
/// **Invariant**: `cached_head ≤ head` (INV-SEQ-04). The cache is only ever
/// set to a value loaded from `head`, and `head` only moves forward
/// (INV-SEQ-02), so a stale copy is a lower bound. This is the `hlag`
/// premise of the Lean theorem `reserve_window_disjoint`.
///
/// `$head` is only evaluated in debug builds, so passing a load of the
/// consumer's `head` costs nothing in release. A `Relaxed` load is enough:
/// read-read coherence means it sees a value no older than the one the
/// cache was refreshed from.
///
/// Used in: the `reserve` fast path of `Ring` and `StackRing`
macro_rules! debug_assert_cached_head_lags {
    ($cached_head:expr, $head:expr) => {
        debug_assert!(
            $cached_head <= $head,
            "INV-SEQ-04 violated: cached_head {} is ahead of head",
            $cached_head
        )
    };
}

// =============================================================================
// INV-SEQ-05: Shadow Indices
// =============================================================================

/// Assert that an owner's private copy of its index equals the atomic.
///
/// **Invariant**: outside a commit the producer's copy of `tail` equals
/// `tail`, and outside a consume the consumer's copy of `head` equals
/// `head` (INV-SEQ-05). Each side writes its copy, then stores the atomic,
/// and nothing reads the copy in between.
///
/// `$atomic` is only evaluated in debug builds, so passing a load of the
/// atomic costs nothing in release. `Relaxed` is enough: the owner is the
/// atomic's only writer, so by coherence the load returns its last store.
///
/// Used in: `Ring` and `StackRing`, wherever the owner reads its copy
macro_rules! debug_assert_shadow_matches {
    ($name:expr, $shadow:expr, $atomic:expr) => {
        #[cfg(debug_assertions)]
        {
            let atomic = $atomic;
            assert!(
                $shadow == atomic,
                "INV-SEQ-05 violated: the shadow {} is {} but the atomic is {}",
                $name,
                $shadow,
                atomic
            );
        }
    };
}

/// Assert that advancing head by `n` does not move it past tail.
///
/// **Invariant**: `n ≤ tail - head`, so `head ≤ tail` after the advance
///
/// This check enforces INV-ORD-03 (`HappensBefore`: `head ≤ tail`) which is also
/// implied by INV-SEQ-01 (`BoundedCount`: `0 ≤ (tail - head) ≤ capacity`).
///
/// Unlike the other macros here, this is a real `assert!` that stays on in
/// release builds. A head past tail is not just a broken invariant: the next
/// consume walks `[head, tail)` as if it were initialized, and reads unwritten
/// slots (#14). The check compares `n` with the available count rather than
/// `head + n` with `tail`, so an `n` large enough to wrap `head + n` around,
/// which would move head *backwards* and re-read consumed slots, fails too.
///
/// It computes `tail - head` as `u64` itself rather than calling
/// `window::occupancy`. That function assumes INV-SEQ-01, the invariant this
/// check is here to catch broken, and casts to `usize`, which on a 32-bit
/// target could turn a wrapped-around count into a small one that passes.
/// The Lean proofs don't cover this check; `lean/scripts/check.sh` does not
/// scan this file. The `should_panic` tests in `miri_tests.rs` and
/// `stack_ring_tests.rs` do.
///
/// Used in: `advance()` before updating head
macro_rules! assert_head_not_past_tail {
    ($head:expr, $n:expr, $tail:expr) => {{
        let available = $tail.wrapping_sub($head);
        assert!(
            ($n as u64) <= available,
            "INV-ORD-03 violated: advancing head {} by {} past tail {} ({} available)",
            $head,
            $n,
            $tail,
            available
        )
    }};
}

// =============================================================================
// INV-SEQ-02: Monotonic Progress
// =============================================================================

/// Assert that a sequence number only increases (monotonic progress).
///
/// **Invariant**: `new_value ≥ old_value` (using wrapping comparison)
///
/// Used in: `commit_internal()` for tail, `advance()` for head
macro_rules! debug_assert_monotonic {
    ($name:literal, $old:expr, $new:expr) => {
        debug_assert!(
            $new >= $old,
            "INV-SEQ-02 violated: {} decreased from {} to {}",
            $name,
            $old,
            $new
        )
    };
}

// =============================================================================
// INV-SEQ-03: No Wrap-Around (extremely unlikely but detectable)
// =============================================================================

/// Assert that we haven't wrapped around u64 sequence space.
///
/// **Invariant**: At 10B msg/sec, wrap takes ~58 years. This detects bugs where
/// sequence jumps backwards unexpectedly (not due to normal wrapping arithmetic).
///
/// Note: This uses strict `>` rather than `>=` because `new > old` detects
/// wrap-around (where new would be < old due to overflow).
///
/// Used in: `commit_internal()` after incrementing tail
macro_rules! debug_assert_no_wrap {
    ($name:literal, $old:expr, $new:expr) => {
        // In debug mode, detect if we somehow wrapped u64 (should never happen
        // in practice, but catches bugs where sequence jumps incorrectly)
        debug_assert!(
            $new > $old || $old.wrapping_sub($new) > (1u64 << 32),
            "INV-SEQ-03 potential wrap detected: {} went from {} to {} (delta: {})",
            $name,
            $old,
            $new,
            $new.wrapping_sub($old)
        )
    };
}

/// Assert that a drain moved out every item in `[head, end)`.
///
/// **Invariant**: sequences never wrap past `u64::MAX` (INV-SEQ-03). The drain
/// helpers walk `[head, end)` with `window::read_window`, which compares
/// sequences as plain `u64`, so a range that did wrap would read as empty:
/// the drain would stop short while its caller reports the whole batch.
///
/// Used in: `Ring::drain_shared()`, `StackRing::drain()` after the loop
macro_rules! debug_assert_drained {
    ($pos:expr, $end:expr) => {
        debug_assert_eq!(
            $pos, $end,
            "INV-SEQ-03 violated: drain stopped at seq {} short of {} (sequence wrapped?)",
            $pos, $end
        )
    };
}

// =============================================================================
// INV-INIT-01: Initialized Range Check
// =============================================================================

/// Assert that we're reading from an initialized slot.
///
/// **Invariant**: `buffer[i] is initialized ⟺ head ≤ sequence(i) < tail`
///
/// Used in: `consume_batch()` before `assume_init_read()`
macro_rules! debug_assert_initialized_read {
    ($pos:expr, $head:expr, $tail:expr) => {
        debug_assert!(
            $pos >= $head && $pos < $tail,
            "INV-INIT-01 violated: reading slot at seq {} outside initialized range [{}, {})",
            $pos,
            $head,
            $tail
        )
    };
}

// =============================================================================
// INV-RES-03: Pointer Validity
// =============================================================================

// INV-RES-03 (ring pointer validity) no longer has a runtime assertion.
//
// It used to be a `debug_assert_valid_ring_ptr!` null check in
// `Reservation::commit_n_unchecked()`. `Reservation` now stores its ring as
// `NonNull<Ring<T, A>>`, so a null pointer is unrepresentable and the check
// was provably dead - rustc said as much: "returned pointer of `as_ptr` call
// is never null, so checking it for null will always return false".
//
// The invariant is unchanged; only its enforcement moved, from a check that
// ran in debug builds to one the type system makes at compile time. Listed
// here so an audit against the spec still finds INV-RES-03.

// =============================================================================
// INV-RES-04: No Borrow Outlives the Hand-Off
// =============================================================================

// INV-RES-04 has no runtime assertion: whether a reference is still live can't
// be tested from inside the program. `Reservation` stores a raw pointer to its
// slots and `recv` ends its borrow before it stores `head`. Miri checks both
// in `tests/miri_overlap_test.rs`. Listed here so an audit against the spec
// finds it.

// =============================================================================
// INV-CH-03: Per-Producer FIFO (consumption count tracking)
// =============================================================================

/// Assert monotonic consumption count for FIFO verification.
///
/// **Invariant**: Messages from a single producer are received in send order.
/// We verify this by tracking consumption count per producer.
///
/// Used in: `Channel::consume_all()` with `#[cfg(debug_assertions)]`
#[allow(unused_macros)]
macro_rules! debug_assert_fifo_count {
    ($producer_id:expr, $old_count:expr, $new_count:expr) => {
        debug_assert!(
            $new_count >= $old_count,
            "INV-CH-03 violated: producer {} consumption count went from {} to {}",
            $producer_id,
            $old_count,
            $new_count
        )
    };
}

// =============================================================================
// INV-CH-04: Registration Bound and Close
// =============================================================================

/// Assert that the registered producer count is within the limit.
///
/// **Invariant**: the count never exceeds `max_producers`, not even for an
/// instant, so `rings[..count]` is always in bounds.
///
/// Used in: `Registry::claim()`
macro_rules! debug_assert_registered_bound {
    ($count:expr, $max:expr) => {
        debug_assert!(
            $count <= $max,
            "INV-CH-04 violated: {} producers registered, limit {}",
            $count,
            $max
        )
    };
}

/// Assert that `max_producers` leaves the registry's CLOSED bit free.
///
/// **Invariant (INV-CH-04)**: the count shares a word with the CLOSED bit, so
/// it must stay below that bit or a full registry would read as closed.
///
/// Used in: `Registry::claim()`
macro_rules! debug_assert_max_fits {
    ($max:expr, $closed_bit:expr) => {
        debug_assert!(
            $max < $closed_bit,
            "INV-CH-04 violated: max_producers {} reaches the CLOSED bit",
            $max
        )
    };
}

// =============================================================================
// INV-CH-05: Lossless Close (send gates)
// =============================================================================

/// Assert that a failed `begin` failed because the gates are closed.
///
/// **Invariant**: at most one section per producer id at a time. Opening a
/// second one would fail like a closed gate and be reported as a spurious
/// `Closed` on an open channel, so catch that misuse here.
///
/// Used in: `GatesImpl::begin()` (`gate.rs`)
macro_rules! debug_assert_gate_not_reentered {
    ($prev:expr, $closed_bit:expr, $in_section_bit:expr) => {
        debug_assert!(
            $prev & $closed_bit != 0 && $prev & $in_section_bit == 0,
            "INV-CH-05 violated: a second send section opened for one producer id"
        )
    };
}

/// Assert that ending a send section matches one that was open.
///
/// **Invariant**: a gate shows a section from its open until its end, and the
/// consumer's final drain waits for every gate to show none. Ending a section
/// that wasn't open would mean a double end, which could let the consumer
/// drain before a commit.
///
/// Used in: `SectionImpl::release()` (`gate.rs`)
macro_rules! debug_assert_section_was_open {
    ($in_section_bit:expr) => {
        debug_assert!(
            $in_section_bit != 0,
            "INV-CH-05 violated: a send section ended while none was open"
        )
    };
}

// =============================================================================
// INV-ALLOC-01: Alignment Guarantee
// =============================================================================

/// Assert that a buffer pointer is aligned to the expected boundary.
///
/// **Invariant**: `AlignedAllocator<ALIGN>` produces pointers where
/// `ptr as usize % ALIGN == 0`.
///
/// Used in: `AlignedAllocator::allocate()` after computing the aligned pointer
#[allow(unused_macros)]
macro_rules! debug_assert_aligned {
    ($ptr:expr, $align:expr) => {
        debug_assert!(
            ($ptr as usize) % $align == 0,
            "INV-ALLOC-01 violated: pointer {:p} not aligned to {} bytes",
            $ptr,
            $align
        )
    };
}

// =============================================================================
// INV-ALLOC-02: Zero Overhead Default
// =============================================================================

/// Compile-time assertion that `HeapAllocator` is a zero-sized type.
///
/// **Invariant**: `Ring<T>` and `Ring<T, HeapAllocator>` have identical
/// layout. The allocator adds zero bytes.
///
/// This is a compile-time check, not a runtime assertion.
#[allow(unused_macros)]
macro_rules! static_assert_zst {
    ($ty:ty) => {
        const _: () = assert!(
            std::mem::size_of::<$ty>() == 0,
            "INV-ALLOC-02 violated: HeapAllocator is not a ZST"
        );
    };
}

// =============================================================================
// INV-MEM-02: Power-of-Two Capacity (slot index in bounds)
// =============================================================================

/// Assert that a buffer slot index is in bounds.
///
/// **Invariant**: indices are `seq & (capacity - 1)` with `capacity` a power
/// of two, so every index is `< capacity`.
///
/// Used in: `Ring::slot()`, `StackRing::slot_ptr()`
macro_rules! debug_assert_slot_in_bounds {
    ($idx:expr, $capacity:expr) => {
        debug_assert!(
            $idx < $capacity,
            "INV-MEM-02 violated: slot index {} out of bounds for capacity {}",
            $idx,
            $capacity
        )
    };
}

// =============================================================================
// INV-CH-06: Wake Flag (no lost consumer wake-up)
// =============================================================================

/// Assert that the wake flag still holds the value its consumer last stored.
///
/// **Invariant**: the consumer is the flag's only writer (INV-CH-06), so the
/// word always equals the consumer's own record of it. A mismatch means
/// something else wrote the flag, and a producer could then skip a needed
/// wake-up.
///
/// Used in: `WakeConsumerImpl::consumer_will_park()` and `consumer_is_awake()`
/// (`wake.rs`)
macro_rules! debug_assert_wake_flag_owned {
    ($actual:expr, $expected:expr) => {
        debug_assert!(
            $actual == $expected,
            "INV-CH-06 violated: wake flag holds {} but its consumer last stored {}",
            $actual,
            $expected
        )
    };
}

// =============================================================================
// INV-RES-01: Partial Reservation (batch send progress)
// =============================================================================

/// Assert that a pass of a batch `send` loop wrote at least one item.
///
/// **Invariant**: a reservation holds at least one slot (INV-RES-01), and the
/// loop only runs while items remain, so every pass writes something. A pass
/// that wrote nothing would mean the loop could spin without sending.
///
/// Used in: `Ring::send_shared()` (`ring.rs`), `StackProducer::send()`
/// (`stack_channel.rs`)
macro_rules! debug_assert_reservation_progress {
    ($written:expr) => {
        debug_assert!(
            $written > 0,
            "INV-RES-01 violated: a batch send pass wrote nothing"
        )
    };
}

// =============================================================================
// Re-exports for crate-internal use
// =============================================================================

pub(crate) use debug_assert_bounded_count;
pub(crate) use debug_assert_cached_head_bound;
pub(crate) use debug_assert_cached_head_lags;
pub(crate) use debug_assert_shadow_matches;
pub(crate) use debug_assert_wake_flag_owned;
pub(crate) use debug_assert_reservation_progress;
#[allow(unused_imports)]
pub(crate) use debug_assert_fifo_count;
pub(crate) use assert_head_not_past_tail;
pub(crate) use debug_assert_initialized_read;
pub(crate) use debug_assert_monotonic;
pub(crate) use debug_assert_no_wrap;
pub(crate) use debug_assert_drained;
pub(crate) use debug_assert_registered_bound;
pub(crate) use debug_assert_section_was_open;
pub(crate) use debug_assert_gate_not_reentered;
pub(crate) use debug_assert_max_fits;
pub(crate) use debug_assert_slot_in_bounds;
#[allow(unused_imports)]
pub(crate) use debug_assert_aligned;
#[allow(unused_imports)]
pub(crate) use static_assert_zst;

// =============================================================================
// INV-NUMA-01: Memory Placement (Linux only)
// =============================================================================

/// Assert that a buffer was placed on the expected NUMA node.
///
/// **Invariant**: `NumaAllocator::allocate()` places memory on the requested
/// NUMA node (INV-NUMA-01). On Linux, reads `/proc/self/numa_maps` to verify.
/// No-op on non-Linux platforms.
///
/// Used in: `numa.rs` allocate path (debug builds only)
#[allow(unused_macros)]
macro_rules! debug_assert_numa_placement {
    ($ptr:expr, $node:expr) => {
        #[cfg(all(debug_assertions, target_os = "linux"))]
        {
            // Best-effort verification — read /proc/self/numa_maps and look
            // for the page containing $ptr. If found, verify it maps to $node.
            let addr = $ptr as usize;
            if let Ok(contents) = std::fs::read_to_string("/proc/self/numa_maps") {
                for line in contents.lines() {
                    // Lines: "<hex_addr> <policy> <details>..."
                    if let Some(hex) = line.split_whitespace().next() {
                        if let Ok(map_addr) = usize::from_str_radix(
                            hex.trim_start_matches("0x"),
                            16,
                        ) {
                            if map_addr == (addr & !0xFFF) {
                                // Look for "N<node>=<pages>" in the line
                                let expected = format!("N{}=", $node);
                                debug_assert!(
                                    line.contains(&expected),
                                    "INV-NUMA-01 violated: ptr {:p} expected on node {}, \
                                     but numa_maps says: {}",
                                    $ptr as *const u8,
                                    $node,
                                    line
                                );
                                break;
                            }
                        }
                    }
                }
            }
        }
    };
}

#[allow(unused_imports)]
pub(crate) use debug_assert_numa_placement;

// =============================================================================
// INV-NUMA-04: Mapping Length (Linux only)
// =============================================================================

/// Assert that a NUMA mapping's length is whole pages of the size mapped.
///
/// **Invariant**: `mmap_len` is a multiple of the page size used for the
/// mapping (the huge page size with `MAP_HUGETLB`) and covers the buffer
/// (INV-NUMA-04). `munmap` rejects any other length for a huge-page mapping.
///
/// Used in: `numa.rs` Linux `allocate_numa`
#[allow(unused_macros)]
macro_rules! debug_assert_numa_mapping_len {
    ($mmap_len:expr, $page_size:expr, $total_bytes:expr) => {
        debug_assert!(
            $mmap_len % $page_size == 0 && $mmap_len >= $total_bytes,
            "INV-NUMA-04 violated: mapping length {} is not whole {}-byte pages covering {} bytes",
            $mmap_len,
            $page_size,
            $total_bytes
        );
    };
}
#[allow(unused_imports)]
pub(crate) use debug_assert_numa_mapping_len;

/// Assert that `munmap` released a NUMA buffer's mapping.
///
/// **Invariant**: `NumaBuffer::drop` unmaps exactly the region `mmap`
/// returned (INV-NUMA-04). A failed `munmap` means the mapping leaked (#59).
///
/// Used in: `numa.rs` Linux `NumaBuffer::drop`
#[allow(unused_macros)]
macro_rules! debug_assert_numa_unmapped {
    ($ret:expr, $mmap_len:expr) => {
        debug_assert!(
            $ret == 0,
            "INV-NUMA-04 violated: munmap of {} bytes failed: {}",
            $mmap_len,
            std::io::Error::last_os_error()
        );
    };
}
#[allow(unused_imports)]
pub(crate) use debug_assert_numa_unmapped;

// =============================================================================
// INV-DROP-01: Ring Cleanup
// =============================================================================

/// Assert that the drop loop stays within `[head, tail)` and capacity.
///
/// **Invariant**: `Ring::drop()` and `StackRing::drop()` iterate exactly
/// `count = tail - head` slots, each index bounded by the capacity mask.
///
/// Used in: `ring.rs` and `stack_ring.rs` `Drop` impls
macro_rules! debug_assert_drop_bounds {
    ($count:expr, $capacity:expr, $idx:expr) => {
        debug_assert!(
            $count <= $capacity,
            "INV-DROP-01 violated: drop count {} exceeds capacity {}",
            $count,
            $capacity
        );
        debug_assert!(
            $idx < $capacity,
            "INV-DROP-01 violated: drop index {} out of bounds (capacity {})",
            $idx,
            $capacity
        );
    };
}
pub(crate) use debug_assert_drop_bounds;

// =============================================================================
// INV-NUMA-02: Fallback Safety
// =============================================================================

/// Assert that the non-Linux `NumaAllocator` fallback returns a valid buffer.
///
/// **Invariant**: On non-NUMA platforms, `NumaAllocator::allocate()` delegates
/// to `HeapAllocator` and must return a buffer of exactly `capacity` slots.
///
/// Used in: `numa.rs` non-Linux `allocate()` path
#[allow(unused_macros)]
macro_rules! debug_assert_numa_fallback {
    ($buf:expr, $capacity:expr) => {
        debug_assert!(
            $buf.len() == $capacity,
            "INV-NUMA-02 violated: fallback buffer length {} != capacity {}",
            $buf.len(),
            $capacity
        );
    };
}
#[allow(unused_imports)]
pub(crate) use debug_assert_numa_fallback;
