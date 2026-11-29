Run criterion benchmarks. Optional target is provided as `$ARGUMENTS`. Valid values: `stack-ring`, `ringwal`, `allocator`, or empty (runs all).

**All benchmarks (default, no argument):**
```
cargo bench -p ringmpsc-rs
cargo bench -p ringmpsc-rs --features stack-ring --bench stack_vs_heap
cargo bench -p ringwal
```

**`stack-ring` argument:**
```
cargo bench -p ringmpsc-rs --features stack-ring --bench stack_vs_heap
```

**`ringwal` argument:**
```
cargo bench -p ringwal
```

**`allocator` argument:**
```
cargo bench -p ringmpsc-rs --bench allocator
```

After each run, extract and print the criterion summary table (ns/iter or Melem/s). Also print the path to the generated HTML report under `target/criterion/`.

Reference numbers from the project README (Apple M1 MacBook Air: `throughput` and `allocator` at `b1a26d8`, `stack_vs_heap` at `93a8199`). Each row names the exact criterion benchmark; compare like with like.
| Benchmark (criterion id) | Expected (Apple M1) |
|-----------|-------------------|
| `throughput` `spsc/single_producer_consumer` | ~3.00 Gelem/s |
| `throughput` `mpsc/4P_4C` | ~2.66 Gelem/s |
| `stack_vs_heap` `spsc_throughput/heap_ring` | ~6.72 Gelem/s |
| `stack_vs_heap` `spsc_throughput/stack_ring` | ~5.79 Gelem/s |
| `stack_vs_heap` `mpsc_throughput/stack_channel_4P` | ~5.78 Gelem/s |
| `allocator` `mpsc_allocator/heap_4P` | ~2.83 Gelem/s |

These are only meaningful on a similar machine. On another chip, say which one and compare against that machine's own earlier runs instead. Flag any result more than 20% below the reference as a potential regression.

Noise between runs on M1, from repeated runs:
- `stack_vs_heap` SPSC and MPSC 2P/4P rows, heap and stack: up to ±5%.
- `stack_vs_heap` 8P rows: about 1% (heap) and 3% (stack) apart across two runs, since #54 made the bench back off instead of spinning.
- `throughput`: it still spins while it waits, which made 8-producer rows vary by about ±10% before #54. Treat its 8P rows (`mpsc/8P_8C`, `contention/8P_small_ring`) as noisy.

Confirm any drop with a second run before flagging it.
