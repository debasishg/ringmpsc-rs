//! Pure index and window arithmetic for `Ring` and `StackRing`.
//!
//! Every buffer index and every slice length the rings hand to `unsafe` code
//! is computed here, and so is every new value of `head` and `tail`. That
//! includes the producer's decision how much to reserve (`reserve_window`,
//! #65): `free_space` and `write_window` are private, so the rings can't
//! combine them in their own way. The functions are safe, pure, and free of generics,
//! pointers and atomics, so they can be translated to Lean by Charon and
//! Aeneas and proved for all inputs (see `RINGLEAN_DESIGN.md`, Phase 0).
//!
//! The functions are written for the translation:
//! - `if`/`else` instead of `min` and `saturating_sub`, so the Lean code
//!   needs no trait-method models
//! - no early returns, no loops
//!
//! # Contract
//!
//! Each function states its preconditions under `# Requires`. They are
//! facts the callers already maintain:
//! - `cap` is a power of two, `cap ≥ 1` (INV-MEM-02)
//! - `mask == cap - 1`
//! - `tail - head ≤ cap` (INV-SEQ-01)
//! - sequence numbers never wrap past `u64::MAX` (INV-SEQ-03)
//!
//! `occupancy` and `free_space` use wrapping subtraction, but `read_window`
//! compares `tail <= head` as plain `u64` values. After a wrap, `read_window`
//! would report the ring as empty. INV-SEQ-03 rules that out: at 10⁹ messages
//! per second, a `u64` takes about 584 years to wrap.
//!
//! The Lean theorems for each function are listed under `# Proves`.

/// Buffer index of the slot holding sequence number `seq`.
///
/// # Requires
/// `mask == cap - 1` with `cap` a power of two.
///
/// # Proves
/// `slot_index(seq, mask) < cap`.
#[inline]
#[must_use]
pub(crate) const fn slot_index(seq: u64, mask: usize) -> usize {
    (seq as usize) & mask
}

/// Number of items between `head` and `tail`: `tail - head` in wrapping
/// arithmetic.
///
/// # Requires
/// `tail - head ≤ cap` (INV-SEQ-01), so the result is exact.
#[inline]
#[must_use]
pub(crate) const fn occupancy(tail: u64, head: u64) -> usize {
    tail.wrapping_sub(head) as usize
}

/// Free slots the producer may reserve, given its view of `head`.
///
/// `head` may be the producer's cached copy, which can lag the real `head`.
/// A stale `head` only makes the result smaller, never larger.
///
/// # Requires
/// `cap ≥ 1`.
///
/// # Proves
/// - `free_space(tail, head, cap) ≤ cap`
/// - if `tail - head ≤ cap`: `occupancy(tail, head) + free_space(..) == cap`,
///   so a reservation of `n ≤ free_space` slots at `tail` does not reach `head + cap`
///
/// Private: the rings go through `reserve_window`.
#[inline]
#[must_use]
// Written as `if`/`else`, not `saturating_sub`, so Aeneas needs no model of it.
#[allow(clippy::implicit_saturating_sub)]
const fn free_space(tail: u64, head: u64, cap: usize) -> usize {
    let used = occupancy(tail, head);
    if used >= cap {
        0
    } else {
        cap - used
    }
}

/// Buffer window `(idx, len)` for a reservation of up to `n` slots at `tail`.
///
/// `len` may be less than `n` when the reservation would cross the end of
/// the buffer (the partial-reservation rule, INV-RES-01).
///
/// # Requires
/// `cap` a power of two.
///
/// # Proves
/// - `idx < cap`
/// - `idx + len ≤ cap`
/// - `len ≤ n`
/// - `n ≥ 1 → len ≥ 1`
///
/// Private: the rings go through `reserve_window`.
#[inline]
#[must_use]
const fn write_window(tail: u64, n: usize, cap: usize) -> (usize, usize) {
    let idx = slot_index(tail, cap - 1);
    let room = cap - idx;
    let len = if n < room { n } else { room };
    (idx, len)
}

/// Slots to ask `reserve_window` for when the caller wants `n`. 0 means the
/// request can't be met however empty the ring is.
///
/// All-or-nothing (`partial == false`): `n`, or 0 if `n` exceeds the capacity.
/// Partial: `min(n, cap)`, since a reservation never needs more than the
/// whole buffer.
///
/// # Proves
/// - the value above, exactly
/// - `request_len(n, partial, cap) ≤ cap` and `≤ n`
#[inline]
#[must_use]
pub(crate) const fn request_len(n: usize, partial: bool, cap: usize) -> usize {
    if n > cap {
        if partial {
            cap
        } else {
            0
        }
    } else {
        n
    }
}

/// The producer's whole reservation decision: the buffer window `(idx, len)`
/// for `want` slots at `tail`, given one view of `head`. `None` if that view
/// doesn't allow it.
///
/// With `partial == false` it takes `want` slots or none. With
/// `partial == true` it takes the free slots if there are fewer than `want`.
/// Either way `len` may be shorter still, where the window meets the end of
/// the buffer (INV-RES-01).
///
/// `head_view` may be the producer's cached copy of `head` or a fresh load.
/// `reserve_impl` calls this once with each, so the fast path never loads the
/// consumer's `head`.
///
/// # Requires
/// - `cap` a power of two
/// - `tail - head_view ≤ cap` (INV-SEQ-01 for a fresh `head`, INV-SEQ-04 for
///   the cached one)
/// - for the disjointness below: `head_view ≤ head ≤ tail` (INV-SEQ-04,
///   INV-ORD-03)
///
/// # Proves
/// - `None` exactly when `want == 0`, or fewer than `want` slots are free by
///   `head_view` and either `partial` is off or none is free
/// - otherwise `idx = tail mod cap`, `idx + len ≤ cap`, `1 ≤ len ≤ want` and
///   `len ≤ cap - (tail - head_view)`
/// - the window shares no slot with the consumer's `[head, tail)`
/// - committing `n ≤ len` slots keeps `tail - head_view ≤ cap`
#[inline]
#[must_use]
pub(crate) const fn reserve_window(
    tail: u64,
    head_view: u64,
    want: usize,
    partial: bool,
    cap: usize,
) -> Option<(usize, usize)> {
    let space = free_space(tail, head_view, cap);
    let take = if space >= want {
        want
    } else if partial {
        space
    } else {
        0
    };
    if take == 0 {
        None
    } else {
        Some(write_window(tail, take, cap))
    }
}

/// The sequence number `n` after `seq`: the new `tail` of a commit, the new
/// `head` of a consume, or the end of a bounded consume.
///
/// # Requires
/// No `u64` wrap (INV-SEQ-03), so the result is exact.
///
/// # Proves
/// - `advance_seq(seq, n) == seq + n`
/// - a commit of `n ≤ len` slots of a `reserve_window` reservation stays
///   within `head + cap` (INV-SEQ-01)
/// - `advance_seq(head, consume_count(occupancy(tail, head), max)) ≤ tail`
#[inline]
#[must_use]
pub(crate) const fn advance_seq(seq: u64, n: usize) -> u64 {
    seq.wrapping_add(n as u64)
}

/// Buffer window `(idx, len)` of the readable items at `head`, given the
/// consumer's view of `tail`. Returns `None` when nothing is readable.
///
/// `tail` may be the consumer's cached copy, which can lag the real `tail`
/// and can even trail `head` after a batch consume (#17). Comparing instead
/// of subtracting makes a trailing cache read as empty, not as a huge count.
///
/// # Requires
/// `cap` a power of two. No `u64` wrap between `head` and `tail` (INV-SEQ-03):
/// a `tail` that has wrapped past 0 reads as `None`.
///
/// # Proves
/// - `None` exactly when `tail ≤ head`
/// - otherwise `idx = head mod cap`, `idx < cap` and `idx + len ≤ cap`
/// - `len ≤ tail - head`, so the window lies in `[head, tail)` (INV-INIT-01)
/// - `len ≥ 1` when also `tail - head ≤ cap` (INV-SEQ-01). Without it, on a
///   32-bit target a distance that is a multiple of `2^32` truncates to an
///   empty window.
#[inline]
#[must_use]
pub(crate) const fn read_window(head: u64, tail: u64, cap: usize) -> Option<(usize, usize)> {
    if tail <= head {
        None
    } else {
        let avail = (tail - head) as usize;
        let idx = slot_index(head, cap - 1);
        let room = cap - idx;
        let len = if avail < room { avail } else { room };
        Some((idx, len))
    }
}

/// Number of items a bounded consume takes: `min(avail, max)`.
///
/// # Proves
/// `consume_count(avail, max) ≤ avail` and `≤ max`.
#[inline]
#[must_use]
pub(crate) const fn consume_count(avail: usize, max: usize) -> usize {
    if avail < max {
        avail
    } else {
        max
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CAPS: [usize; 6] = [1, 2, 4, 8, 16, 64];

    /// Sequence numbers around 0, around the capacity, and around the u64
    /// wrap point.
    fn seqs(cap: usize) -> Vec<u64> {
        let c = cap as u64;
        let mut v = Vec::new();
        for base in [0, c, 3 * c + 1, u64::MAX - 2 * c, u64::MAX - c, u64::MAX] {
            for d in 0..=2 * c {
                v.push(base.wrapping_add(d));
            }
        }
        v
    }

    #[test]
    fn slot_index_in_bounds() {
        for cap in CAPS {
            for seq in seqs(cap) {
                let idx = slot_index(seq, cap - 1);
                assert!(idx < cap);
                assert_eq!(idx, (seq % cap as u64) as usize);
            }
        }
    }

    #[test]
    fn free_space_complements_occupancy() {
        for cap in CAPS {
            for head in seqs(cap) {
                for used in 0..=cap as u64 {
                    let tail = head.wrapping_add(used);
                    let free = free_space(tail, head, cap);
                    assert!(free <= cap);
                    assert_eq!(occupancy(tail, head) + free, cap);
                }
            }
        }
    }

    #[test]
    fn free_space_stale_head_is_conservative() {
        for cap in CAPS {
            for head in seqs(cap) {
                for used in 0..=cap as u64 {
                    let tail = head.wrapping_add(used);
                    for lag in 0..=used {
                        let stale = head.wrapping_sub(lag);
                        assert!(free_space(tail, stale, cap) <= free_space(tail, head, cap));
                    }
                }
            }
        }
    }

    #[test]
    fn write_window_in_bounds() {
        for cap in CAPS {
            for tail in seqs(cap) {
                for n in 0..=cap + 1 {
                    let (idx, len) = write_window(tail, n, cap);
                    assert!(idx < cap);
                    assert!(idx + len <= cap);
                    assert!(len <= n);
                    if n >= 1 {
                        assert!(len >= 1);
                    }
                }
            }
        }
    }

    #[test]
    fn request_len_clamps_or_refuses() {
        for cap in CAPS {
            for n in 0..=2 * cap + 1 {
                assert_eq!(request_len(n, true, cap), n.min(cap));
                assert_eq!(request_len(n, false, cap), if n <= cap { n } else { 0 });
            }
        }
    }

    #[test]
    fn reserve_window_takes_what_the_view_allows() {
        for cap in CAPS {
            for view in seqs(cap) {
                for used in 0..=cap {
                    let tail = view.wrapping_add(used as u64);
                    let space = cap - used;
                    for want in 0..=cap + 1 {
                        for partial in [false, true] {
                            let take = match (space >= want, partial) {
                                (true, _) => want,
                                (false, true) => space,
                                (false, false) => 0,
                            };
                            let idx = (tail % cap as u64) as usize;
                            let expected = (take > 0).then(|| (idx, take.min(cap - idx)));
                            assert_eq!(
                                reserve_window(tail, view, want, partial, cap),
                                expected,
                                "tail {tail} view {view} want {want} partial {partial} cap {cap}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn reserve_window_misses_unread_slots_and_commit_stays_bounded() {
        for cap in [1usize, 2, 4, 8] {
            let c = cap as u64;
            for view in 0..=2 * c {
                for tail in view..=view + c {
                    for head in view..=tail {
                        let Some((idx, len)) = reserve_window(tail, view, cap, true, cap) else {
                            continue;
                        };
                        for seq in head..tail {
                            let slot = slot_index(seq, cap - 1);
                            assert!(slot < idx || slot >= idx + len, "unread slot reserved");
                        }
                        let new_tail = advance_seq(tail, len);
                        assert!(new_tail - view <= c);
                        assert!(occupancy(new_tail, head) <= cap);
                    }
                }
            }
        }
    }

    #[test]
    fn bounded_consume_ends_by_tail() {
        for cap in CAPS {
            for head in 0..=2 * cap as u64 {
                for used in 0..=cap as u64 {
                    let tail = head + used;
                    for max in 0..=cap + 1 {
                        let n = consume_count(occupancy(tail, head), max);
                        assert!(advance_seq(head, n) <= tail);
                    }
                }
            }
        }
    }

    #[test]
    fn read_window_in_bounds_and_published() {
        for cap in CAPS {
            for head in seqs(cap) {
                for d in 0..=cap as u64 {
                    let tail = head.wrapping_add(d);
                    let got = read_window(head, tail, cap);
                    if d == 0 {
                        assert_eq!(got, None, "nothing published");
                    } else if tail < head {
                        // `tail` wrapped past u64::MAX. Ruled out by INV-SEQ-03;
                        // pin the documented behavior: the ring reads as empty.
                        assert_eq!(got, None, "wrapped tail reads as empty");
                    } else {
                        // Items are published and must be returned.
                        let (idx, len) = got.expect("published items are readable");
                        let c = cap as u64;
                        assert_eq!(idx as u64, head % c);
                        assert!(idx + len <= cap);
                        assert_eq!(len as u64, d.min(c - head % c), "window is min(avail, room)");
                    }
                }
            }
        }
    }

    #[test]
    fn read_window_trailing_cache_is_empty() {
        // #17: a cached tail behind head must read as empty.
        for cap in CAPS {
            for head in seqs(cap) {
                if head == 0 {
                    continue;
                }
                assert_eq!(read_window(head, head - 1, cap), None);
                assert_eq!(read_window(head, head, cap), None);
            }
        }
    }

    #[test]
    fn consume_count_is_min() {
        for avail in 0..10 {
            for max in 0..10 {
                assert_eq!(consume_count(avail, max), avail.min(max));
            }
        }
    }
}
