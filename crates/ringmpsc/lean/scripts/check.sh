#!/usr/bin/env bash
# Phase 0 of RINGLEAN_DESIGN.md: regenerate the Lean model of
# crates/ringmpsc/src/window.rs and check every theorem about it.
#
#   1. Charon extracts ringmpsc_rs::window from the crate to LLBC.
#   2. Aeneas translates the LLBC to Lean in RingmpscRs/ (never edit by hand).
#   3. `lake build` checks the proofs in RingLean/ against it.
#   4. Fails if any theorem depends on an axiom beyond propext, Classical.choice
#      and Quot.sound (scripts/Audit.lean), if the build reports a `sorry`, or
#      if a RingLean/ module isn't imported by scripts/Audit.lean (so it would
#      be built but never audited).
#   5. Fails if a `[lean: thm]` citation in src/ names no theorem in RingLean/,
#      or isn't closed on its line.
#   6. Fails if ring.rs or stack_ring.rs does wrapping arithmetic on sequence
#      numbers itself instead of calling window.rs. The runtime checks in
#      invariants.rs are exempt; they are tested, not proved (see below).
#
# Needs the Aeneas release pinned in lakefile.toml, unpacked at $AENEAS_DIR
# (default ~/tools/aeneas; it bundles `aeneas`, `charon` and `charon-driver`),
# and its Rust toolchain: rustup toolchain install nightly-2026-09-17 \
#   -c rustc-dev -c llvm-tools -c rust-src -c miri
#
# With --check-generated, also fails if regeneration changed RingmpscRs/,
# i.e. window.rs changed but RingmpscRs/ wasn't regenerated. It compares
# against the working tree, not git, so uncommitted regenerated files pass
# (pre-commit /verify). In CI the working tree is the commit, so it also
# catches a window.rs change committed without its generated Lean.
set -euo pipefail

AENEAS_DIR="${AENEAS_DIR:-$HOME/tools/aeneas}"
lean_dir="$(cd "$(dirname "$0")/.." && pwd)"
crate_dir="$(cd "$lean_dir/.." && pwd)"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

echo "==> charon: extracting ringmpsc_rs::window"
# Separate target dir: Charon's nightly + full-MIR sysroot artifacts must not
# mix with normal builds in target/debug.
(cd "$crate_dir" && PATH="$AENEAS_DIR:$PATH" CARGO_TARGET_DIR="$crate_dir/../../target/charon" \
    charon cargo --preset=aeneas \
    --start-from 'ringmpsc_rs::window' \
    --dest-file "$tmp/ringmpsc_rs.llbc" \
    -- -p ringmpsc-rs --lib --quiet)

echo "==> aeneas: generating RingmpscRs/"
# Generate into an empty directory, so a file Aeneas no longer produces can't
# survive from an earlier run (Aeneas writes files but never deletes any).
mkdir -p "$tmp/generated" "$lean_dir/RingmpscRs"
"$AENEAS_DIR/aeneas" -backend lean -split-files -dest "$tmp/generated" \
    "$tmp/ringmpsc_rs.llbc" > "$tmp/aeneas.log" 2>&1 || { cat "$tmp/aeneas.log"; exit 1; }

# `diff -r` reports changed files and files only on one side: new output, or a
# leftover that is no longer generated.
stale=0
diff -r "$lean_dir/RingmpscRs" "$tmp/generated" > "$tmp/generated.diff" || stale=1
# Replace RingmpscRs/ with exactly what Aeneas generated.
if [[ $stale -eq 1 ]]; then
    rm -rf "$lean_dir/RingmpscRs"
    cp -R "$tmp/generated" "$lean_dir/RingmpscRs"
fi
if [[ "${1:-}" == "--check-generated" && $stale -eq 1 ]]; then
    cat "$tmp/generated.diff"
    echo "error: RingmpscRs/ was stale and has now been regenerated; review it, commit it with window.rs, and rerun"
    exit 1
fi

echo "==> lake build"
cd "$lean_dir"
lake build 2>&1 | tee "$tmp/build.log"
# Lean prints ``declaration uses `sorry` `` (backticks; Lean/AddDecl.lean).
# Accept straight quotes too, in case a toolchain changes the quoting.
if grep -qE "declaration uses [\`']sorry[\`']" "$tmp/build.log"; then
    echo "error: a theorem uses sorry"; exit 1
fi

echo "==> audit coverage"
# Audit.lean audits only the RingLean modules it imports, but `lake build`
# builds every RingLean/*.lean. Require an import for each one, so a new proof
# file can't be built without being audited.
missing=0
while IFS= read -r file; do
    module="RingLean.$(echo "${file#RingLean/}" | sed -E 's/\.lean$//; s#/#.#g')"
    if ! grep -qxE "import ${module//./\\.}" scripts/Audit.lean; then
        echo "error: $file ($module) is built but not imported by scripts/Audit.lean, so it is never audited"
        missing=1
    fi
done < <(find RingLean -name '*.lean' | sort)
[[ $missing -eq 0 ]] || exit 1

echo "==> axioms"
# scripts/Audit.lean walks every theorem in RingLean.* and fails on any axiom
# other than propext, Classical.choice and Quot.sound (sorry, user axioms,
# native_decide). It prints `THEOREM <name>` for each one it audited.
lake env lean scripts/Audit.lean > "$tmp/audit.log" 2>&1 || { cat "$tmp/audit.log"; exit 1; }
theorems="$(sed -n 's/^THEOREM //p' "$tmp/audit.log")"
# Lean generates equation lemmas for a `match` in a theorem
# (`read_window_spec.match_1.eq_1`); the audit checks them too, but they are
# not hand-written theorems, so report them separately.
total="$(echo "$theorems" | wc -l | tr -d ' ')"
generated="$(echo "$theorems" | grep -cE '\.match_[0-9]+\.eq_[0-9]+$' || true)"
echo "    $total theorems use only standard axioms ($((total - generated)) hand-written, $generated generated match lemmas)"

echo "==> citations"
# A citation must open and close on one line; otherwise the extraction below
# would miss it, and an uncited or misnamed theorem would go unchecked.
if unclosed="$(grep -rnE '\[lean:[^]]*$' "$crate_dir/src")"; then
    echo "error: [lean: ...] citation not closed on the same line:"
    echo "$unclosed"
    exit 1
fi
# Every `[lean: thm, ...]` cited in src/ must name an audited theorem.
# `[lean:` with any spacing after the colon, so `[lean:foo]` is checked too,
# and `[^]]*` so an empty `[lean: ]` is caught rather than skipped.
# Written to a file, not captured with $(...), which would strip a trailing
# empty name.
{ grep -rhoE '\[lean:[^]]*\]' "$crate_dir/src" || true; } \
    | sed -E 's/\[lean:(.*)\]/\1/' \
    | tr ',' '\n' | tr -d '[:blank:]' > "$tmp/cited.txt"
if awk '$0 == "" { f = 1 } END { exit !f }' "$tmp/cited.txt"; then
    echo "error: a [lean: ...] citation in $crate_dir/src has an empty name (e.g. \`[lean: ]\` or a stray comma)"
    exit 1
fi
cited="$(sort -u "$tmp/cited.txt")"
# Generated match lemmas (`read_window_spec.match_1.eq_1`) are audited but are
# not citable: a bare `eq_1` would otherwise match one by its last component.
citable="$(grep -vE '\.match_[0-9]+\.eq_[0-9]+$' <<< "$theorems" || true)"
if [[ -z "$cited" ]]; then
    echo "error: no [lean: ...] citations found in $crate_dir/src; the Safety comments should cite the theorems they rely on"
    exit 1
fi
status=0
# Compare names literally (no regex, no globbing), so a citation like
# `[lean: .*]` cannot match every theorem.
while IFS= read -r thm; do
    [[ -z "$thm" ]] && continue
    # Match the full name or its last component (citations omit the namespace).
    if ! awk -v t="$thm" '{ n = split($0, p, "."); if ($0 == t || p[n] == t) { found = 1; exit } }
                          END { exit !found }' <<< "$citable"; then
        echo "error: src/ cites [lean: $thm], but no audited theorem has that name"; status=1
    fi
done <<< "$cited"
[[ $status -eq 0 ]] || exit 1
echo "    $(echo "$cited" | wc -w | tr -d ' ') cited theorems found"

echo "==> index arithmetic"
# The rings must take every index and sequence number from window.rs, where it
# is proved (#65). `free_space` and `write_window` are private there, so the
# compiler enforces that for the reserve decision; this catches the rest, as
# long as it is written with `wrapping_add` or `wrapping_sub`. A plain `tail + n`
# gets past it. Comment lines are skipped.
#
# invariants.rs is not scanned. Its macros check the invariants that window.rs
# assumes, so they can't call window.rs, whose results are only exact when those
# invariants hold. `assert_head_not_past_tail!`, the release-mode guard in
# `advance`, does its own `u64` subtraction for that reason. No index it computes
# reaches `unsafe` code, and the `should_panic` tests in miri_tests.rs and
# stack_ring_tests.rs, not Lean, cover it.
if raw="$(cd "$crate_dir/src" && grep -nE 'wrapping_(add|sub)' ring.rs stack_ring.rs \
    | grep -vE '^[^:]+:[0-9]+:[[:space:]]*//')"; then
    echo "error: index arithmetic outside window.rs; use window::advance_seq or window::occupancy:"
    echo "$raw"
    exit 1
fi
echo "==> all window theorems proved"
