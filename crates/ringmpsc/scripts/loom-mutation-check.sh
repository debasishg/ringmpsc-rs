#!/usr/bin/env bash
# Checks that the loom tests catch a weakened ordering in the real rings (#61).
#
# Each mutation below weakens one Release or Acquire on `tail` or `head`, or
# on a ring's or a channel's `closed` flag, in one named function, to Relaxed, then runs the loom test that should catch
# it. A mutation counts as caught only if loom reports a causality violation
# or the test panics in `tests/loom_tests.rs` (its own assertion); a test
# that fails any other way (loom's branch limit, a build error) is an ERROR. The script exits non-zero if any
# mutation is missed, errors, or no longer matches the source.
#
#   crates/ringmpsc/scripts/loom-mutation-check.sh
#
# It mutates a copy of the workspace in a temporary directory, never the
# working tree, so edits made while it runs are safe. Builds go to
# target/loom-mutation, so later runs are incremental. Takes about a minute.
#
# Each tail/head Release/Acquire in `ring.rs` and `stack_ring.rs` is here
# (`is_empty`'s included), and each `closed` store and `is_closed` load in
# the rings and the channels: 29 mutations.
set -euo pipefail

crate_dir="$(cd "$(dirname "$0")/.." && pwd)"
repo_dir="$(cd "$crate_dir/../.." && pwd)"

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
work="$tmp/ws"
rsync -a --exclude target --exclude .git --exclude 'crates/ringmpsc/lean' "$repo_dir/" "$work/"
export CARGO_TARGET_DIR="$repo_dir/target/loom-mutation"
src="$work/crates/ringmpsc/src"

# file | function | text to weaken (its first occurrence in the function) | test that must catch it
mutations=(
  "ring.rs|commit_internal|self.tail.store(new_tail, Ordering::Release);|loom_spsc_box_across_the_wrap"
  "ring.rs|commit_internal|self.tail.store(new_tail, Ordering::Release);|loom_partial_reservations"
  "ring.rs|reserve_impl|let head = self.head.load(Ordering::Acquire);|loom_spsc_box_across_the_wrap"
  "ring.rs|drop|self.head.store(self.pos, Ordering::Release);|loom_spsc_box_across_the_wrap"
  "ring.rs|consume_batch_shared|let tail = self.tail.load(Ordering::Acquire);|loom_partial_reservations"
  "ring.rs|consume_batch_owned_shared|let tail = self.tail.load(Ordering::Acquire);|loom_spsc_box_across_the_wrap"
  "ring.rs|consume_up_to_shared|let tail = self.tail.load(Ordering::Acquire);|loom_consume_all_up_to_across_the_wrap"
  "ring.rs|consume_up_to_owned_shared|let tail = self.tail.load(Ordering::Acquire);|loom_consume_all_up_to_owned_across_the_wrap"
  "ring.rs|readable_shared|cached_tail = self.tail.load(Ordering::Acquire);|loom_recv_across_the_wrap"
  "ring.rs|advance_shared|self.head.store(new_head, Ordering::Release);|loom_recv_across_the_wrap"
  "ring.rs|occupancy_snapshot|let h1 = head.load(Ordering::Acquire);|loom_len_snapshot_from_observer"
  "ring.rs|occupancy_snapshot|let t = tail.load(Ordering::Acquire);|loom_len_snapshot_from_observer"
  "stack_ring.rs|commit|self.tail.store(new_tail, Ordering::Release);|loom_stack_spsc_box_across_the_wrap"
  "stack_ring.rs|reserve_impl|let head = self.head.load(Ordering::Acquire);|loom_stack_spsc_box_across_the_wrap"
  "stack_ring.rs|consume_batch|let tail = self.tail.load(Ordering::Acquire);|loom_stack_consume_all_across_the_wrap"
  "stack_ring.rs|consume_batch_owned|let tail = self.tail.load(Ordering::Acquire);|loom_stack_spsc_box_across_the_wrap"
  "stack_ring.rs|consume_up_to|let tail = self.tail.load(Ordering::Acquire);|loom_stack_consume_all_up_to_across_the_wrap"
  "stack_ring.rs|peek|cached_tail = self.tail.load(Ordering::Acquire);|loom_stack_peek_advance_across_the_wrap"
  "stack_ring.rs|advance|self.head.store(new_head, Ordering::Release);|loom_stack_peek_advance_across_the_wrap"
  "ring.rs|is_empty|let head = self.head.load(Ordering::Acquire);|loom_is_empty_from_observer"
  "stack_ring.rs|is_empty|let head = self.head.load(Ordering::Acquire);|loom_stack_is_empty_from_observer"
  "ring.rs|close|self.closed.store(true, Ordering::Release);|loom_drain_after_the_producer_closes"
  "ring.rs|is_closed|self.closed.load(Ordering::Acquire)|loom_drain_after_the_producer_closes"
  "stack_ring.rs|close|self.closed.store(true, Ordering::Release);|loom_stack_drain_after_the_producer_closes"
  "stack_ring.rs|is_closed|self.closed.load(Ordering::Acquire)|loom_stack_drain_after_the_producer_closes"
  "channel.rs|close|self.inner.closed.store(true, Ordering::Release);|loom_channel_closed_after_its_rings"
  "channel.rs|is_closed|self.inner.closed.load(Ordering::Acquire)|loom_channel_closed_after_its_rings"
  "stack_channel.rs|close|self.closed.store(true, Ordering::Release);|loom_stack_channel_closed_after_its_rings"
  "stack_channel.rs|is_closed|self.closed.load(Ordering::Acquire)|loom_stack_channel_closed_after_its_rings"
)

# Weakens the first occurrence of $FROM after `fn $FN` and before the next
# `fn `, in file $1. Exits 1 if there is none.
weaken() {
    FN="$2" FROM="$3" python3 -I - "$1" <<'PY'
import os, re, sys
path = sys.argv[1]
fn, frm = os.environ["FN"], os.environ["FROM"]
src = open(path).read()
start = re.search(r"\bfn " + re.escape(fn) + r"\b", src)
if not start:
    sys.exit(1)
nxt = re.compile(r"\bfn [a-z_]").search(src, start.end())
end = nxt.start() if nxt else len(src)
at = src.find(frm, start.end(), end)
if at < 0:
    sys.exit(1)
weak = frm.replace("Ordering::Release", "Ordering::Relaxed").replace("Ordering::Acquire", "Ordering::Relaxed")
open(path, "w").write(src[:at] + weak + src[at + len(frm):])
PY
}

failed=0
for m in "${mutations[@]}"; do
    IFS='|' read -r file fn from test <<<"$m"
    what="$file $fn: ${from%%(*}"
    cp "$src/$file" "$tmp/orig.rs"
    if ! weaken "$src/$file" "$fn" "$from"; then
        echo "STALE   $what: '$from' not found in fn $fn"
        failed=1
        continue
    fi
    out="$(cd "$work" && cargo test -p ringmpsc-rs --features loom,stack-ring --test loom_tests \
        --release -- --exact "$test" 2>&1 || true)"
    cp "$tmp/orig.rs" "$src/$file"
    if grep -q "test result: ok. 1 passed" <<<"$out"; then
        echo "MISSED  $what: $test still passes"
        failed=1
    elif grep -q "test result: FAILED" <<<"$out" &&
        grep -qE "Causality violation|panicked at [^ ]*tests/loom_tests\.rs" <<<"$out"; then
        if grep -q "Causality violation" <<<"$out"; then
            why="$(grep -m1 -oE "Causality violation[^.]*" <<<"$out")"
        else
            why="$(grep -m1 -A1 -E "panicked at [^ ]*tests/loom_tests\.rs" <<<"$out" | tail -1)"
        fi
        echo "caught  $what ($test): $why"
    else
        echo "ERROR   $what: $test neither passed nor caught it:"
        # No matching line (a renamed test runs nothing) must not stop the
        # script under `set -e` before the remaining mutations run.
        grep -m3 -E "panicked|error|Model exceeded|0 passed" <<<"$out" | sed 's/^/        /' || true
        failed=1
    fi
done

exit "$failed"
