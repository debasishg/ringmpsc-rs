# ringmpsc

A high-performance lock-free Multi-Producer Single-Consumer (MPSC) channel implementation in Rust. On an Apple M1, one channel moves **12–17 billion `u32` messages per second** from 2 to 8 producers, with a consumer that reads every item (see [Performance](../../README.md#performance)).

This is a Rust port of the [RingMPSC](https://github.com/boonzy00/ringmpsc) Zig implementation. Each producer gets a dedicated SPSC ring buffer (ring decomposition), eliminating producer-producer contention.

> **Part of the [ringmpsc-rs](../../README.md) workspace.** This is the foundational crate — all other crates in the workspace depend on it.

## Usage

Add this to your `Cargo.toml`:

```toml
[dependencies]
ringmpsc-rs = "0.1"
```

### Basic Example

```rust
use ringmpsc_rs::{Channel, Config};

// Create channel with default config (64K slots, 16 max producers)
let channel = Channel::<u64>::new(Config::default());

// Register producer
let producer = channel.register().unwrap();

// Send (zero-copy)
if let Some(mut reservation) = producer.reserve(1) {
    assert!(reservation.push(42).is_ok());
    reservation.commit();
}

// Receive (batch), through the channel's one consumer handle
let mut consumer = channel.consumer().unwrap();
let consumed = consumer.consume_all(|item: &u64| {
    println!("Received: {}", item);
});
```

### One Consumer per Channel

Consumption goes through a `Consumer`, claimed with `channel.consumer()`. A
channel has at most one at a time (a second claim returns
`ChannelError::ConsumerTaken` until the first is dropped), and its methods take
`&mut self`. That is what keeps the rings single-consumer: a consume moves items
out before it publishes the new head, so two consumers on one ring would both
take the same items. `Channel` itself stays `Clone`, so any thread can still
register producers.

### Batch Processing Example

```rust
use ringmpsc_rs::{Channel, Config};

let channel = Channel::<u64>::new(Config::default());
let producer = channel.register().unwrap();

// Send multiple items
for i in 0..1000 {
    if let Some(mut r) = producer.reserve(1) {
        assert!(r.push(i).is_ok());
        r.commit();
    }
}

// Process all available items with single atomic update
let mut consumer = channel.consumer().unwrap();
let mut sum = 0u64;
let consumed = consumer.consume_all(|item| {
    sum += item;
});
println!("Consumed {} items, sum = {}", consumed, sum);
```

### Limited Batch for Real-World Processing

```rust
// Consume up to 1000 items at a time to avoid long pauses
let consumed = consumer.consume_all_up_to(1000, |item| {
    // Do some work with item
    process_item(item);
});
```

### Multi-Producer Example

```rust
use std::thread;
use ringmpsc_rs::{Channel, Config};

let channel = Channel::<u64>::new(Config::default());
let channel2 = channel.clone();

// Producer 1
let p1 = channel.register().unwrap();
thread::spawn(move || {
    for i in 0..1000 {
        if let Some(mut r) = p1.reserve(1) {
            assert!(r.push(i).is_ok());
            r.commit();
        }
    }
});

// Producer 2
let p2 = channel2.register().unwrap();
thread::spawn(move || {
    for i in 1000..2000 {
        if let Some(mut r) = p2.reserve(1) {
            assert!(r.push(i).is_ok());
            r.commit();
        }
    }
});

// Consumer polls all rings
let mut consumer = channel.consumer().unwrap();
let consumed = consumer.consume_all(|item| {
    println!("{}", item);
});
```

### Pacing a busy consumer

When producers commit a few items at a time, a consumer that drains in a tight loop gets one or two items per drain and keeps taking the producers' cache lines. `DrainPacer` waits between drains while they come back small, so batches build up:

```rust
use ringmpsc_rs::DrainPacer;

let mut pacer = DrainPacer::new(config.capacity());
while !done {
    let n = consumer.consume_all(|item| handle(item));
    pacer.pace(n); // after every drain, empty ones included
}
```

This moved 1-slot SPSC from 172 to 325 Melem/s on an M1, and from 18 to 444 Melem/s on an M5 Pro. On the M1 it has costs: a 16-slot ring ran 23% slower (2.9× faster on the M5 Pro), and draining at most 32 items at a time ran 5% slower. The default 500 ns cap applies to the spin target. Actual delays can be longer due to clock resolution, spin hints, or scheduling. After 64 consecutive empty drains, the pacer yields on each further empty drain, even with a zero spin target. For `consume_all_up_to(max, ..)`, use `DrainPacer::new(config.capacity().min(max))`. See "Consumer pacing" in the [workspace README](../../README.md) for the figures.

## Configuration

```rust
use ringmpsc_rs::{Config, LOW_LATENCY_CONFIG, HIGH_THROUGHPUT_CONFIG};

// Default configuration
let config = Config::default(); // 64K slots, 16 max producers

// Low latency (4K slots, fits in L1)
let config = LOW_LATENCY_CONFIG;

// High throughput (256K slots, 32 max producers)
let config = HIGH_THROUGHPUT_CONFIG;

// Custom configuration
let config = Config::new(
    14,    // ring_bits: 2^14 = 16K slots
    8,     // max_producers
    true,  // enable_metrics
);
```

## Correctness Properties

RingMPSC guarantees the following properties:

1. **Per-Producer FIFO**: Messages from a single producer are received in send order
2. **No Data Loss**: Every sent message is eventually received (assuming consumer runs)
3. **Thread Safety**: No data races under concurrent access
4. **Memory Safety**: Proper Drop implementation for cleanup

## Differences from Zig Implementation

While maintaining the same algorithm and design principles, this Rust implementation has some differences:

1. **Memory Safety**: Uses `MaybeUninit<T>` for uninitialized buffer slots with proper Drop handling
2. **Type Safety**: Strongly typed `Result` for error handling instead of Zig's error unions
3. **Lifetime Management**: Explicit lifetime annotations for `Reservation` references
4. **Trait System**: `Channel` is `Send + Sync`. `Producer` is `Send` but neither `Sync` nor `Clone`: move it to the thread that uses it, and call `register()` once per producer thread. Sharing one producer between threads (`&Producer`, `Arc<Producer>`) doesn't compile, since two threads writing one ring would race
5. **Arc-based Sharing**: Uses `Arc` for cloning channels (and producers hold one to the channel) instead of raw pointers
6. **Compile-Time Capacity**: `StackRing<T, N>` provides compile-time capacity (analogous to Zig's comptime generics); heap `Ring<T>` uses runtime configuration

## Building

```bash
# Build (always use release for lock-free correctness)
cargo build -p ringmpsc-rs --release

# Build with stack-ring feature
cargo build -p ringmpsc-rs --features stack-ring --release
```

## Testing

```bash
# Unit and integration tests
cargo test -p ringmpsc-rs --release

# Stack-ring tests
cargo test -p ringmpsc-rs --features stack-ring --release

# Property-based tests (proptest)
cargo test -p ringmpsc-rs --release --test property_tests

# Concurrency verification (loom — exhaustive state exploration)
cargo test -p ringmpsc-rs --features loom,stack-ring --test loom_tests --release

# Undefined behavior detection (miri)
cargo +nightly-2026-09-17 miri test -p ringmpsc-rs --features stack-ring --test miri_tests

# Model-based testing (Quint spec traces replayed against Ring and StackRing)
cargo test -p ringmpsc-rs --test quint_mbt --features quint-mbt --release
```

## Benchmarks

```bash
# Throughput benchmarks (criterion)
cargo bench -p ringmpsc-rs

# Stack vs heap comparison
cargo bench -p ringmpsc-rs --features stack-ring --bench stack_vs_heap

# Custom allocator benchmarks
cargo bench -p ringmpsc-rs --bench allocator

# Standalone benchmark binaries
cargo run -p ringmpsc-rs --release --bin bench_final
cargo run -p ringmpsc-rs --release --bin scaling_benchmark
```

## Examples

```bash
cargo run -p ringmpsc-rs --release --example basic
cargo run -p ringmpsc-rs --release --example zero_copy
cargo run -p ringmpsc-rs --release --example custom_allocator
cargo run -p ringmpsc-rs --release --features stack-ring --example stack_ring
```

## Related Work

- [LMAX Disruptor](https://github.com/LMAX-Exchange/disruptor) - The original batch-consumption pattern
- [rigtorp/SPSCQueue](https://github.com/rigtorp/SPSCQueue) - High-performance C++ SPSC queue
- [crossbeam-channel](https://github.com/crossbeam-rs/crossbeam) - Rust concurrent channels
- [moodycamel::ConcurrentQueue](https://github.com/cameron314/concurrentqueue) - C++ lock-free queue
- [Original Zig Implementation](https://github.com/boonzy00/ringmpsc) - The source of this port

## TODO

### Future Optimizations

- [x] **NUMA-aware ring allocation** - `NumaAllocator` binds ring buffer memory to NUMA nodes via the `mbind` system call on Linux with graceful fallback on other platforms. Supports `Fixed(node)`, `RoundRobin`, and `ProducerLocal` policies. See [numa-aware-allocation.md](numa-aware-allocation.md) for design details.
- [x] **Custom allocator integration** - `BufferAllocator` trait allows custom allocators (arena, aligned, huge pages, etc.) without modifying core ring logic. Includes `AlignedAllocator<ALIGN>` and nightly `StdAllocator` bridge. See examples below.
- [x] **Stack-allocated ring variant** - `StackRing<T, N>` and `StackChannel<T, N, P>` for latency-critical expert use. See [STACK_RING_IMPL.md](STACK_RING_IMPL.md) for design details.

## Feature Flags

```toml
[dependencies]
ringmpsc-rs = { version = "0.1", features = ["stack-ring"] }
```

| Feature | Description |
|---------|-------------|
| `stack-ring` | Enables `StackRing<T, N>` and `StackChannel<T, N, P>` — stack-allocated variants with **2-4x higher throughput** |
| `allocator-api` | **(nightly only)** Enables `StdAllocator<A>` adapter to bridge any `std::alloc::Allocator` to `BufferAllocator` |
| `numa` | Enables `NumaAllocator` for NUMA-aware ring allocation (Linux: `mbind`, others: heap fallback) |

### NUMA-Aware Allocation Example

```rust
use ringmpsc_rs::{Channel, Config, NumaAllocator, NumaPolicy};

// Round-robin: distribute ring buffers across NUMA nodes
let channel = Channel::<u64, NumaAllocator>::new_in(
    Config::default(),
    NumaAllocator::new(NumaPolicy::RoundRobin),
);

// Or use the convenience constructor
let channel = Channel::<u64, NumaAllocator>::new_numa(
    Config::default(),
    NumaPolicy::Fixed(0), // Pin all rings to NUMA node 0
);

// Usage is identical to any other Channel
let producer = channel.register().unwrap();
producer.push(42);
channel.consumer().unwrap().consume_all(|item: &u64| println!("Got: {}", item));
```

### Custom Allocator Example

The `BufferAllocator` trait controls how ring buffers allocate their backing memory. The default `HeapAllocator` is a zero-sized type that adds zero overhead.

```rust
use ringmpsc_rs::{AlignedAllocator, Channel, Config, Ring};

// 128-byte cache-line aligned (eliminates false sharing)
let mut ring = Ring::<u64, AlignedAllocator<128>>::new_in(
    Config::default(),
    AlignedAllocator::<128>,
);
ring.push(42);
let mut val = 0u64;
ring.consume_batch(|item| val = *item);
assert_eq!(val, 42);

// Works with Channel too — each ring uses the aligned allocator
let ch = Channel::<u64, AlignedAllocator<128>>::new_in(
    Config::default(),
    AlignedAllocator::<128>,
);
let producer = ch.register().unwrap();
producer.push(99);
ch.consumer().unwrap().consume_all(|item| println!("Got: {}", item));
```

#### Implementing a Custom Allocator

```rust
use ringmpsc_rs::BufferAllocator;
use std::mem::MaybeUninit;
use std::ops::{Deref, DerefMut};

struct MyBuffer<T> { inner: Vec<MaybeUninit<T>> }

impl<T> Deref for MyBuffer<T> {
    type Target = [MaybeUninit<T>];
    fn deref(&self) -> &[MaybeUninit<T>] { &self.inner }
}
impl<T> DerefMut for MyBuffer<T> {
    fn deref_mut(&mut self) -> &mut [MaybeUninit<T>] { &mut self.inner }
}

#[derive(Clone, Copy)]
struct MyAllocator;

// Safety: MyBuffer has exactly `capacity` elements, is contiguous, and
// Vec handles deallocation.
unsafe impl BufferAllocator for MyAllocator {
    type Buffer<T> = MyBuffer<T>;
    fn allocate<T>(&self, capacity: usize) -> MyBuffer<T> {
        let mut inner = Vec::with_capacity(capacity);
        inner.resize_with(capacity, MaybeUninit::uninit);
        MyBuffer { inner }
    }
}
```

See `examples/custom_allocator.rs` for a full working example.

### Stack-Allocated Example

```rust
use ringmpsc_rs::{StackChannel, StackRing};

// SPSC: 4K slots, stack-allocated
let ring: StackRing<u64, 4096> = StackRing::new();

unsafe {
    // Producer
    if let Some((ptr, len)) = ring.reserve(10) {
        for i in 0..len {
            ptr.add(i).write(i as u64);
        }
        ring.commit(len);
    }
    
    // Consumer
    ring.consume_batch(|value| println!("Got: {}", value));
}

// MPSC: 4K slots per ring, max 4 producers
let channel: StackChannel<u64, 4096, 4> = StackChannel::new();
let producer = channel.register().unwrap();
producer.push(42);

channel.consumer().unwrap().consume_all(|v| println!("Received: {}", v));
```

See `examples/stack_ring.rs` for more examples.

## License

MIT