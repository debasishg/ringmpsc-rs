#!/usr/bin/env bash
# Checks that the loom tests catch a weakened ordering in the real rings (#61).
#
# Each mutation below weakens one Release or Acquire on `tail` or `head`, in
# one named function, to Relaxed, then runs the loom test that should catch
# it. A mutation counts as caught only if loom reports a causality violation
# or the test's own assertion fails; a test that fails any other way (loom's
# branch limit, a build error) is an ERROR. The script exits non-zero if any
# mutation is missed, errors, or no longer matches the source.
#
#   crates/ringmpsc/scripts/loom-mutation-check.sh
#
# It mutates a copy of the workspace in a temporary directory, never the
# working tree, so edits made while it runs are safe. Builds go to
# target/loom-mutation, so later runs are incremental. Takes a few minutes.
#
# Not covered: `is_empty`'s Acquire load of `head`, and the `closed` flag's
# Release/Acquire. No loom test checks them.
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
        grep -qE "Causality violation|assertion .*failed|len\(\) = [0-9]+ > capacity" <<<"$out"; then
        echo "caught  $what ($test): $(grep -m1 -oE "Causality violation[^.]*|assertion .*failed.*|len\(\) = [0-9]+ > capacity [0-9]+" <<<"$out")"
    else
        echo "ERROR   $what: $test neither passed nor caught it:"
        grep -m3 -E "panicked|error|Model exceeded" <<<"$out" | sed 's/^/        /'
        failed=1
    fi
done

exit "$failed"
