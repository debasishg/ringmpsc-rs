#!/usr/bin/env bash
# Compares two commits' benchmarks in alternating rounds, and prints a
# Markdown table of medians (#60).
#
#   crates/ringmpsc/scripts/bench-ab.sh <base> <new> [rounds]
#
# Both commits are checked out in temporary worktrees, so the working tree is
# neither used nor changed. Both run <new>'s `benches/` directory: changing a
# benchmark file can move its figures by 20% with the same library (#79).
# The commit that goes first alternates from round to round.
#
# Runs the push, polling and idle_latency groups of `throughput`, and the
# SPSC and MPSC groups of `stack_vs_heap`. THROUGHPUT_FILTER and
# STACK_FILTER override which benchmarks run. Three rounds (the default)
# take about 35 minutes. Leave the machine idle and on mains power.
set -euo pipefail

if [ $# -lt 2 ] || [ $# -gt 3 ]; then
    echo "usage: $0 <base> <new> [rounds]" >&2
    exit 2
fi
root=$(git rev-parse --show-toplevel)
base=$(git -C "$root" rev-parse --verify "$1^{commit}")
new=$(git -C "$root" rev-parse --verify "$2^{commit}")
rounds=${3:-3}
throughput_filter=${THROUGHPUT_FILTER:-'^(push|polling|idle_latency)/'}
stack_filter=${STACK_FILTER:-'^(spsc|mpsc)_throughput/'}

work=$(mktemp -d)
cleanup() {
    git -C "$root" worktree remove --force "$work/base" 2>/dev/null || true
    git -C "$root" worktree remove --force "$work/new" 2>/dev/null || true
    rm -rf "$work"
}
trap cleanup EXIT

git -C "$root" worktree add -q --detach "$work/base" "$base"
git -C "$root" worktree add -q --detach "$work/new" "$new"
rm -rf "$work/base/crates/ringmpsc/benches"
cp -R "$work/new/crates/ringmpsc/benches" "$work/base/crates/ringmpsc/benches"

# Build both before timing anything.
for tree in base new; do
    echo "building $tree" >&2
    (cd "$work/$tree" && cargo bench -q -p ringmpsc-rs --features stack-ring \
        --bench throughput --bench stack_vs_heap --no-run)
done

run() { # tree round
    echo "round $2/$rounds: $1" >&2
    (
        cd "$work/$1"
        cargo bench -q -p ringmpsc-rs --features stack-ring --bench throughput \
            -- "$throughput_filter" --noplot
        cargo bench -q -p ringmpsc-rs --features stack-ring --bench stack_vs_heap \
            -- "$stack_filter" --noplot
    ) >"$work/$1.$2.txt" 2>&1 || {
        tail -30 "$work/$1.$2.txt" >&2
        echo "benchmark failed: $1, round $2" >&2
        exit 1
    }
}
for ((r = 1; r <= rounds; r++)); do
    if ((r % 2)); then run base "$r"; run new "$r"; else run new "$r"; run base "$r"; fi
done

echo "Machine: $(sysctl -n machdep.cpu.brand_string 2>/dev/null || uname -m)"
echo "Base: $(git -C "$root" log -1 --format='%h %s' "$base")"
echo "New: $(git -C "$root" log -1 --format='%h %s' "$new")"
echo "Rounds: $rounds"
python3 - "$work" "$rounds" <<'PY'
import re
import sys
from statistics import median

work, rounds = sys.argv[1], int(sys.argv[2])
RATE = {"Kelem/s": 1e-3, "Melem/s": 1, "Gelem/s": 1e3}  # to Melem/s
TIME = {"ps": 1e-3, "ns": 1, "µs": 1e3, "us": 1e3, "ms": 1e6, "s": 1e9}  # to ns
NAME = re.compile(r"^((?:push|polling|idle_latency|spsc_throughput|mpsc_throughput)/[^\s:]+)")
VALUE = re.compile(r"(time|thrpt):\s+\[\S+ \S+ (\S+) (\S+) \S+ \S+\]")
TAIL = re.compile(r"^(idle_latency/\S+) \(.*p50 ([\d.]+)(\S+), p95 ([\d.]+)(\S+), p99 ([\d.]+)(\S+)$")

rates, tails = {}, {}
for tree in ("base", "new"):
    for r in range(1, rounds + 1):
        name = None
        with open(f"{work}/{tree}.{r}.txt", encoding="utf-8") as f:
            for line in f:
                if m := TAIL.match(line):
                    g = m.groups()
                    values = [float(g[i]) * TIME[g[i + 1].rstrip(",")] for i in (1, 3, 5)]
                    tails.setdefault(g[0], {}).setdefault(tree, []).append(values)
                    continue
                if m := NAME.match(line):
                    name = m[1]
                if (m := VALUE.search(line)) and m[1] == "thrpt" and m[3] in RATE:
                    rates.setdefault(name, {}).setdefault(tree, []).append(float(m[2]) * RATE[m[3]])

if not rates and not tails:
    sys.exit("no results parsed")

def span(values):
    return f"{min(values):,.0f}–{max(values):,.0f}"

if rates:
    print("\n| Benchmark (Melem/s) | Base | New | Change | Base range | New range |")
    print("|---|---|---|---|---|---|")
for name, v in rates.items():
    b, n = v["base"], v["new"]
    assert len(b) == len(n) == rounds, f"{name}: a round is missing"
    print(f"| `{name}` | {median(b):,.0f} | {median(n):,.0f} | {median(n) / median(b):.2f}× | {span(b)} | {span(n)} |")
if tails:
    print("\n| Idle latency (ns, p50 / p95 / p99) | Base | New |")
    print("|---|---|---|")
for name, v in tails.items():
    cells = []
    for tree in ("base", "new"):
        assert len(v[tree]) == rounds, f"{name}: a round is missing"
        cells.append(" / ".join(f"{median(x):,.0f}" for x in zip(*v[tree])))
    print(f"| `{name}` | {cells[0]} | {cells[1]} |")
PY
