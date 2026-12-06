#!/usr/bin/env bash
# Checks that the loom tests catch a weakened ordering in the real rings (#61).
#
# For each mutation below, weakens one Release or Acquire on `tail` or `head`
# to Relaxed in src/, runs the loom test that should catch it, and fails if
# that test still passes. Each file is restored after its mutation, and on
# exit, whatever happens.
#
#   crates/ringmpsc/scripts/loom-mutation-check.sh
#
# Takes a few minutes: one release build and one loom run per mutation.
set -euo pipefail

crate_dir="$(cd "$(dirname "$0")/.." && pwd)"
cd "$crate_dir"

backup="$(mktemp -d)"
restore() {
    for f in "$backup"/*; do
        [ -e "$f" ] || continue
        cp "$f" "src/$(basename "$f")"
    done
    rm -rf "$backup"
}
trap restore EXIT
cp src/ring.rs src/stack_ring.rs "$backup/"

# file | text to weaken (every occurrence) | weakened text | test that must fail | what it removes
mutations=(
  "ring.rs|self.tail.store(new_tail, Ordering::Release);|self.tail.store(new_tail, Ordering::Relaxed);|loom_spsc_box_across_the_wrap|Ring commit: Release store of tail"
  "ring.rs|let tail = self.tail.load(Ordering::Acquire);|let tail = self.tail.load(Ordering::Relaxed);|loom_spsc_box_across_the_wrap|Ring consume: Acquire load of tail"
  "ring.rs|self.head.store(self.pos, Ordering::Release);|self.head.store(self.pos, Ordering::Relaxed);|loom_spsc_box_across_the_wrap|consume: Release store of head (ConsumedHead)"
  "ring.rs|let head = self.head.load(Ordering::Acquire);|let head = self.head.load(Ordering::Relaxed);|loom_spsc_box_across_the_wrap|Ring reserve: Acquire refresh of head"
  "ring.rs|self.tail.store(new_tail, Ordering::Release);|self.tail.store(new_tail, Ordering::Relaxed);|loom_partial_reservations|Ring commit, multi-slot reservations"
  "stack_ring.rs|self.tail.store(new_tail, Ordering::Release);|self.tail.store(new_tail, Ordering::Relaxed);|loom_stack_spsc_box_across_the_wrap|StackRing commit: Release store of tail"
  "stack_ring.rs|let tail = self.tail.load(Ordering::Acquire);|let tail = self.tail.load(Ordering::Relaxed);|loom_stack_spsc_box_across_the_wrap|StackRing consume: Acquire load of tail"
  "stack_ring.rs|let head = self.head.load(Ordering::Acquire);|let head = self.head.load(Ordering::Relaxed);|loom_stack_spsc_box_across_the_wrap|StackRing reserve: Acquire refresh of head"
)

failed=0
for m in "${mutations[@]}"; do
    IFS='|' read -r file from to test what <<<"$m"
    if ! grep -qF "$from" "src/$file"; then
        echo "STALE   $what: '$from' not found in src/$file"
        failed=1
        continue
    fi
    FROM="$from" TO="$to" perl -0pi -e 's/\Q$ENV{FROM}\E/$ENV{TO}/g' "src/$file"
    out="$(cargo test -p ringmpsc-rs --features loom,stack-ring --test loom_tests --release \
        -- --exact "$test" 2>&1 || true)"
    if grep -q "test result: ok. 1 passed" <<<"$out"; then
        echo "MISSED  $what: $test still passes"
        failed=1
    elif grep -q "test result: FAILED" <<<"$out"; then
        # The first line of the panic message says what loom found.
        echo "caught  $what ($test): $(grep -m1 -A1 "panicked at" <<<"$out" | tail -1)"
    else
        # Neither ran nor failed: a build error, say. Not a catch.
        echo "ERROR   $what: $test did not run"
        failed=1
    fi
    cp "$backup/$file" "src/$file"
done

exit "$failed"
