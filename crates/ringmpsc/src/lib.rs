#![cfg_attr(feature = "allocator-api", feature(allocator_api))]

//! `RingMPSC` - Lock-Free Multi-Producer Single-Consumer Channel
//!
//! A ring-decomposed MPSC implementation where each producer has a dedicated
//! SPSC ring buffer. This eliminates producer-producer contention entirely.
//!
//! This is a Rust port of the [RingMPSC Zig implementation](https://github.com/boonzy00/ringmpsc).
//!
//! # Key Features
//!
//! - 128-byte alignment (prefetcher false sharing elimination)
//! - Batch consumption API (single head update for N items)
//! - Adaptive backoff (spin → yield → park)
//! - Zero-copy reserve/commit API
//!
//! On an Apple M1, one channel moves 12–17 billion `u32` messages per second
//! from 2 to 8 producers, with a consumer that reads every item (the
//! `scaling_benchmark` binary; see the workspace README for other machines
//! and benchmarks).
//!
//! # Example
//!
//! ```
//! use ringmpsc_rs::{Channel, Config};
//! use std::mem::MaybeUninit;
//!
//! let channel = Channel::<u64>::new(Config::default());
//! let mut producer = channel.register().unwrap();
//!
//! // Simple API: push() for single items
//! producer.push(42);
//!
//! // Zero-copy API: reserve() + MaybeUninit for maximum performance
//! if let Some(mut reservation) = producer.reserve(1) {
//!     assert!(reservation.push(43).is_ok());
//!     reservation.commit();
//! }
//!
//! // Batch consume, through the channel's one consumer handle
//! let mut consumer = channel.consumer().unwrap();
//! let consumed = consumer.consume_all(|item: &u64| {
//!     println!("Received: {}", item);
//! });
//! ```

pub mod allocator;
mod backoff;
mod channel;
mod config;
mod gate;
mod invariants;
mod metrics;
mod pacer;
mod registry;
mod wake;
mod reservation;
mod ring;
mod sync;
mod window;

#[cfg(feature = "stack-ring")]
mod stack_ring;

#[cfg(feature = "stack-ring")]
mod stack_channel;

#[cfg(feature = "numa")]
pub mod numa;

pub use allocator::{AlignedAllocator, BufferAllocator, HeapAllocator};
#[cfg(feature = "numa")]
pub use numa::{NumaAllocator, NumaPolicy};
#[cfg(feature = "allocator-api")]
pub use allocator::StdAllocator;
pub use backoff::Backoff;
pub use channel::{Channel, ChannelError, Consumer, Producer};
pub use config::{Config, HIGH_THROUGHPUT_CONFIG, LOW_LATENCY_CONFIG};
pub(crate) use metrics::Metrics;
pub use metrics::MetricsSnapshot;
pub use pacer::DrainPacer;
pub use reservation::{CommitError, Reservation};
pub use ring::Ring;
#[cfg(feature = "quint-mbt")]
#[doc(hidden)]
pub use ring::RingMbtState;
pub use gate::{SendGates, SendSection};
pub use wake::{wake_flag, WakeConsumer, WakeFlag};

/// The registration/close word, exported only for the loom tests so they run
/// the real code (`tests/loom_tests.rs`). Not part of the public API.
#[cfg(feature = "loom")]
#[doc(hidden)]
pub use registry::{AtomicWord, ClaimError, Registry};
/// The send gates over any atomic word, for the loom tests. Not public API.
#[cfg(feature = "loom")]
#[doc(hidden)]
pub use gate::{GatesImpl, SectionImpl};
/// The wake flag over any atomic word, for the loom tests. Not public API.
#[cfg(feature = "loom")]
#[doc(hidden)]
pub use wake::{WakeConsumerImpl, WakeFlagImpl};
/// The single-writer metrics counter over any atomic word, for the loom
/// tests. Not public API.
#[cfg(feature = "loom")]
#[doc(hidden)]
pub use metrics::{CounterImpl, CounterWord};

#[cfg(feature = "stack-ring")]
pub use stack_ring::{StackRing, StackRing4K, StackRing8K, StackRing16K, StackRing64K};

#[cfg(feature = "stack-ring")]
pub use stack_channel::{
    StackChannel, StackChannel4K4P, StackChannel4K8P, StackChannel4K16P, StackChannel8K4P,
    StackChannel16K4P, StackChannelError, StackConsumer, StackProducer,
};
