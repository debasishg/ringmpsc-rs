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

Reference numbers from the project README (Apple M1 MacBook Air, `main` at `b1a26d8`). Each row names the exact criterion benchmark; compare like with like.
| Benchmark (criterion id) | Expected (Apple M1) |
|-----------|-------------------|
| `throughput` `spsc/single_producer_consumer` | ~3.00 Gelem/s |
| `throughput` `mpsc/4P_4C` | ~2.66 Gelem/s |
| `stack_vs_heap` `spsc_throughput/heap_ring` | ~7.00 Gelem/s |
| `stack_vs_heap` `spsc_throughput/stack_ring` | ~6.16 Gelem/s |
| `stack_vs_heap` `mpsc_throughput/stack_channel_4P` | ~6.17 Gelem/s |
| `allocator` `mpsc_allocator/heap_4P` | ~2.83 Gelem/s |

These are only meaningful on a similar machine. On another chip, say which one and compare against that machine's own earlier runs instead. Flag any result more than 20% below the reference as a potential regression. The 8-producer rows vary by about ±10% between runs on M1, so don't flag those on a single run.
