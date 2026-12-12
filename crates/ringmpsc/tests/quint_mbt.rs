//! Quint Model-Based Testing Driver
//!
//! Connects the Quint formal specification (RingSPSC.qnt) to the real ring,
//! through a one-producer `Channel<u64>`, using `quint-connect` for **automated trace generation**
//! and conformance checking.
//!
//! # How It Works
//!
//! 1. `quint-connect` invokes the Quint CLI to simulate / run the RingSPSC.qnt spec
//! 2. Generated traces (sequences of named actions + state snapshots in ITF format)
//!    are replayed against a real one-producer `Channel<u64>` (one `Ring`)
//! 3. After each step the framework compares the driver's state with the spec's
//!    expected state, catching any divergence automatically
//!
//! # Prerequisites
//!
//! ```bash
//! # Install Quint CLI (≥ 0.31.0 recommended — Rust backend is default, --mbt supported natively)
//! npm install -g @informalsystems/quint
//!
//! # Verify installation
//! quint --version
//! ```
//!
//! # Running
//!
//! ```bash
//! # Run the random-simulation tests
//! cargo test -p ringmpsc-rs --test quint_mbt --features quint-mbt --release
//!
//! # With verbose trace output (shows actions & state at each step)
//! # NOTE: QUINT_VERBOSE is checked at *runtime* by the test driver (not by
//! # quint-connect, which uses compile-time option_env! and therefore never
//! # sees the variable when installed from crates.io). Pass --nocapture so
//! # the test harness doesn't swallow stderr.
//! QUINT_VERBOSE=1 cargo test -p ringmpsc-rs --test quint_mbt --features quint-mbt --release -- --nocapture
//!
//! # Reproduce a specific trace (e.g., a failing one) with a fixed seed.
//! # NOTE: Like QUINT_VERBOSE, QUINT_SEED is checked at *runtime* by the
//! # test driver. The `simulation` test uses `runtime_seed()` instead of
//! # the library's compile-time `gen_random_seed()`. The other tests
//! # have seeds hardcoded in their `#[quint_run]` attribute.
//! QUINT_SEED=42 cargo test -p ringmpsc-rs --test quint_mbt --features quint-mbt --release
//! ```
//!
//! # Architecture
//!
//! ```text
//! ┌─────────────────┐     ┌─────────────────┐     ┌─────────────────┐
//! │  RingSPSC.qnt   │────▶│  quint-connect  │────▶│ Channel<u64>    │
//! │  (Quint spec)   │     │  (trace driver) │     │  (one Ring)     │
//! └─────────────────┘     └─────────────────┘     └─────────────────┘
//!         │                       │                       │
//!         ▼                       ▼                       ▼
//!    Simulation traces      Execute actions         Verify state
//!    from spec model        on the real ring        matches spec
//! ```
//!
//! # State Mapping
//!
//! | Quint variable   | Where the driver gets it                                    |
//! |------------------|-------------------------------------------------------------|
//! | `hd`, `tl`       | the real ring's `head` and `tail` atomics                   |
//! | `cached_head`    | the real ring's `cached_head`                               |
//! | `cached_tail`    | the real ring's `cached_tail`                               |
//! | `reserved`       | the open reservation's `len()` (0 when there is none)       |
//! | `closed`         | the real `is_closed()`                                      |
//! | `written`        | counted: items pushed into the open reservation             |
//! | `items_produced` | counted: items pushed in all (the model's bound)            |
//! | `initialized`    | tracked: slots pushed into and not yet consumed             |
//! | `close_bound`    | the real `tail` plus `reserved`, saved at the close         |
//!
//! The cursors and caches are read from the ring after every step, through
//! the test-only `Ring::mbt_state` (#62), so a wrong cursor or a cache that
//! is never refreshed fails the step it happens in. That read also checks that
//! the producer's copy of `tail` and the consumer's copy of `head` equal the
//! atomics (INV-SEQ-05). A slot can't be asked whether it holds an item, so
//! `initialized` is tracked by value: item `i` is the value `i`, and every
//! consumed value must be the next one.
//!
//! The driver runs a one-producer `Channel<u64>`, so the producer's
//! reservation (borrowed from the `Producer`) and the `Consumer` are separate
//! handles: a reservation stays open across steps while the consumer acts,
//! and a reservation made before `close` still commits after it, as the model
//! allows. A one-ring `Consumer::recv` is `Ring::recv` (`readable` +
//! `advance`), and `consume_all_up_to` is `consume_up_to`.
//!
//! `reserve_up_to` (the partial reservation) is crate-internal; the
//! `quint-mbt` feature exposes it on `Producer` (hidden from the docs) so a
//! partial step runs the real partial path of `reserve_impl`.

#![cfg(feature = "quint-mbt")]

use quint_connect::*;
use ringmpsc_rs::{Channel, Config, Consumer, Producer, Reservation, Ring, RingMbtState};
use serde::Deserialize;
use std::collections::BTreeSet;
use std::sync::OnceLock;

/// Returns true when `QUINT_VERBOSE` is set to a non-zero value **at runtime**.
///
/// Note: `quint-connect`'s built-in `option_env!("QUINT_VERBOSE")` is evaluated
/// at *compile time* of the library crate, so it is always `None` when the
/// library comes from crates.io. We re-check the variable at runtime here.
fn is_verbose() -> bool {
    static VERBOSE: OnceLock<bool> = OnceLock::new();
    *VERBOSE.get_or_init(|| {
        std::env::var("QUINT_VERBOSE").is_ok_and(|v| v != "0" && !v.is_empty())
    })
}

/// Returns a seed for Quint simulation, checking `QUINT_SEED` **at runtime**.
///
/// Falls back to a timestamp-derived seed when the env var is absent. This
/// works around the same `option_env!` compile-time limitation that affects
/// `QUINT_VERBOSE` in `quint-connect`'s `gen_random_seed()`.
fn runtime_seed() -> String {
    std::env::var("QUINT_SEED").unwrap_or_else(|_| {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock before epoch")
            .subsec_nanos();
        format!("0x{:x}", nanos)
    })
}

// =============================================================================
// STATE — Mirrors Quint's RingSPSC module variables
// =============================================================================

/// The Quint state variables of RingSPSC.qnt, deserialized from each ITF
/// trace state and built from the driver by [`State::from_driver`].
///
/// `head`/`tail` are Quint built-ins, so the spec calls them `hd`/`tl`.
#[derive(Eq, PartialEq, Deserialize, Debug)]
struct RingSPSCState {
    #[serde(rename = "hd")]
    head: i64,
    #[serde(rename = "tl")]
    tail: i64,
    cached_head: i64,
    cached_tail: i64,
    reserved: i64,
    written: i64,
    items_produced: i64,
    /// `BTreeSet`, not `itf::value::Set`: the ITF deserializer presents a
    /// set as a sequence.
    initialized: BTreeSet<i64>,
    closed: bool,
    close_bound: i64,
}

impl State<RingSPSCDriver> for RingSPSCState {
    fn from_driver(driver: &RingSPSCDriver) -> quint_connect::Result<Self> {
        let ring = driver.ring_state();
        // INV-SEQ-05: each side's copy of its own index equals the atomic.
        assert_eq!(ring.producer_tail, ring.tail, "the producer's copy of tail (INV-SEQ-05)");
        assert_eq!(ring.consumer_head, ring.head, "the consumer's copy of head (INV-SEQ-05)");
        Ok(RingSPSCState {
            head: ring.head as i64,
            tail: ring.tail as i64,
            cached_head: ring.cached_head as i64,
            cached_tail: ring.cached_tail as i64,
            reserved: driver.reserved() as i64,
            written: driver.written as i64,
            items_produced: driver.items_produced as i64,
            initialized: driver.initialized.iter().map(|&i| i as i64).collect(),
            closed: driver.is_closed(),
            close_bound: driver.close_bound as i64,
        })
    }
}

// =============================================================================
// DRIVER — Connects Ring<T> to Quint spec actions
// =============================================================================

/// Ring capacity (2^2 = 4), matching CAPACITY = 4 in RingSPSC.qnt
const CAPACITY: u64 = 4;

/// The channel's one producer and its open reservation, if any.
///
/// `Producer::reserve` borrows the producer mutably for as long as the
/// reservation lives, and the driver must keep that reservation across trace
/// steps. So the producer lives in a leaked box that this struct frees in
/// `Drop`, after the reservation.
struct ProducerSide {
    reservation: Option<Reservation<'static, u64>>,
    producer: *mut Producer<u64>,
}

impl ProducerSide {
    fn new(producer: Producer<u64>) -> Self {
        Self {
            reservation: None,
            producer: Box::into_raw(Box::new(producer)),
        }
    }

    /// `Producer::reserve(n)`, or `reserve_up_to(n)` when `partial`; the
    /// reservation is kept in `self`.
    fn reserve(&mut self, n: usize, partial: bool) -> Option<&mut Reservation<'static, u64>> {
        assert!(self.reservation.is_none(), "one reservation at a time");
        // Safety: (INV-SW-01) `producer` came from `Box::into_raw` and is
        // freed only in `Drop`, after `reservation`, so the borrow outlives
        // every use. No reservation is open (asserted above), and the driver
        // touches the producer only here, so this is the only reference.
        let producer: &'static mut Producer<u64> = unsafe { &mut *self.producer };
        self.reservation = if partial {
            producer.reserve_up_to(n)
        } else {
            producer.reserve(n)
        };
        self.reservation.as_mut()
    }
}

impl Drop for ProducerSide {
    fn drop(&mut self) {
        self.reservation = None;
        // Safety: (INV-SW-01) `producer` came from `Box::into_raw` in `new`
        // and is freed only here, after the reservation borrowing it.
        drop(unsafe { Box::from_raw(self.producer) });
    }
}

/// Runs each trace step on a real one-producer `Channel<u64>`. What the ring
/// can report is read from it ([`RingSPSCDriver::ring_state`]); the fields
/// here are only what it can't. Item `i` is the value `i`, so every consume
/// also checks FIFO order.
struct RingSPSCDriver {
    // Field order is drop order: the reservation goes before the channel.
    producer: ProducerSide,
    consumer: Consumer<u64>,
    channel: Channel<u64>,
    /// Items pushed into the open reservation.
    written: u64,
    /// Items pushed in all: the value of the next one.
    items_produced: u64,
    /// Items consumed in all: the value expected next.
    items_consumed: u64,
    initialized: BTreeSet<u64>,
    close_bound: u64,
}

impl Default for RingSPSCDriver {
    fn default() -> Self {
        let channel = Channel::new(Config::new(2, 1, false));
        let producer = ProducerSide::new(channel.register().expect("one producer"));
        let consumer = channel.consumer().expect("one consumer");
        Self {
            producer,
            consumer,
            channel,
            written: 0,
            items_produced: 0,
            items_consumed: 0,
            initialized: BTreeSet::new(),
            close_bound: 0,
        }
    }
}

impl RingSPSCDriver {
    fn ring(&self) -> &Ring<u64> {
        self.channel.get_ring(0).expect("ring 0")
    }

    /// The real ring's cursors, caches and private copies.
    fn ring_state(&self) -> RingMbtState {
        // Safety: (INV-SW-01, INV-SW-02) the driver owns the channel's only
        // producer and consumer and runs on one thread, so no producer or
        // consumer call is running now. An open reservation is allowed.
        unsafe { self.ring().mbt_state() }
    }

    /// The open reservation's length, 0 if there is none.
    fn reserved(&self) -> u64 {
        self.producer.reservation.as_ref().map_or(0, |r| r.len() as u64)
    }

    fn is_closed(&self) -> bool {
        self.ring().is_closed()
    }

    /// The ring's `close()` (what `Producer::close` calls).
    fn close(&mut self) {
        self.ring().close();
        self.close_bound = self.ring_state().tail + self.reserved();
    }

    /// Checks that `items` are the next ones pushed, in order.
    fn consumed(&mut self, items: &[u64]) {
        for &item in items {
            assert_eq!(item, self.items_consumed, "items arrive in order");
            assert!(self.initialized.remove(&(item % CAPACITY)), "item {item} was in the ring");
            self.items_consumed += 1;
        }
    }
}

impl Driver for RingSPSCDriver {
    type State = RingSPSCState;

    fn step(&mut self, step: &Step) -> quint_connect::Result {
        self.apply(step)?;
        if is_verbose() {
            let ring = self.ring_state();
            eprintln!(
                "  [{}] hd={} tl={} cached_head={} cached_tail={} reserved={} written={} closed={}",
                step.action_taken,
                ring.head,
                ring.tail,
                ring.cached_head,
                ring.cached_tail,
                self.reserved(),
                self.written,
                self.is_closed()
            );
        }
        Ok(())
    }
}

impl RingSPSCDriver {
    /// Runs one trace step on the real ring. The framework then compares
    /// [`RingSPSCState::from_driver`] with the model's next state, which is
    /// what checks the windows, counts, cursors and caches.
    fn apply(&mut self, step: &Step) -> quint_connect::Result {
        switch!(step {
            init => {
                *self = Self::default();
            },

            // -----------------------------------------------------------------
            // PRODUCER
            // -----------------------------------------------------------------

            producerReserve(n: i64, partial: bool) => {
                // The result is compared as `reserved`: the model's 0 means
                // the real call must return `None`.
                if let Some(r) = self.producer.reserve(n as usize, partial) {
                    assert!(!r.is_empty(), "a granted reservation has at least one slot");
                }
            },

            producerWrite => {
                let seq = self.items_produced;
                let r = self.producer.reservation.as_mut().expect("a reservation is open");
                assert!(r.push(seq).is_ok(), "the reservation has room for the write");
                assert!(self.initialized.insert(seq % CAPACITY), "the slot for item {seq} was free");
                self.written += 1;
                self.items_produced += 1;
            },

            producerCommit => {
                let r = self.producer.reservation.take().expect("a reservation is open");
                assert_eq!(r.commit() as u64, self.written, "commit publishes what was written");
                self.written = 0;
            },

            close => self.close(),

            closeLate => self.close(),

            // -----------------------------------------------------------------
            // CONSUMER
            // -----------------------------------------------------------------

            consumerRecv(k: i64) => {
                let mut out = vec![u64::MAX; k as usize];
                let got = self.consumer.recv(&mut out);
                self.consumed(&out[..got]);
                assert_eq!(self.ring_state().head, self.items_consumed, "head moves by recv's count");
            },

            consumerDrain(max: i64) => {
                let mut out = Vec::new();
                let got = self.consumer.consume_all_up_to(max as usize, |&item| out.push(item));
                assert_eq!(got, out.len(), "consume_all_up_to returns what it handled");
                self.consumed(&out);
                assert_eq!(self.ring_state().head, self.items_consumed, "head moves by the drain's count");
            },
        })
    }
}

// =============================================================================
// SIMULATION-BASED TESTS (automated trace generation)
//
// `#[quint_run]` invokes `quint run --mbt` to generate random simulation traces
// covering diverse action interleavings, then replays each trace against the
// real Ring<T> implementation with state comparison at every step.
//
// Since Quint 0.31.0 (2026-02-27), the Rust backend is the default for
// `quint run` and supports `--mbt` natively, giving ~10× faster trace
// generation compared to the TypeScript backend.
//
// NOTE: We use `#[quint_run]` exclusively because `quint test` does not support
// the `--mbt` flag needed to embed `mbt::actionTaken` metadata in traces.
// The Quint spec's `run` declarations (initSatisfiesInvariantTest, etc.) remain
// useful for standalone `quint test` verification of the spec itself. (They
// carry a `Test` suffix because `quint test`'s default `--match` only selects
// names containing "Test".)
//
// This is the key capability enabled by quint-connect: traces are generated
// automatically from the formal spec rather than hand-crafted.
//
// Set QUINT_SEED=<n> to reproduce a specific trace (checked at runtime).
// =============================================================================

/// Default random simulation — broad coverage of action interleavings.
///
/// Generates multiple traces with varying step lengths. Verifies that
/// every reachable action sequence produces matching state in the real Ring.
///
/// Uses [`runtime_seed()`] so `QUINT_SEED` is honoured at runtime (unlike
/// `#[quint_run]` without `seed =`, which would call `gen_random_seed()`
/// and hit the compile-time `option_env!` bug).
#[test]
fn simulation() {
    let driver = RingSPSCDriver::default();
    let seed = runtime_seed();
    let config = quint_connect::runner::Config {
        test_name: "simulation".to_string(),
        gen_config: quint_connect::runner::RunConfig {
            spec: "tla/RingSPSC.qnt".to_string(),
            main: Some("RingSPSC".to_string()),
            init: None,
            step: None,
            max_samples: None,
            max_steps: None,
            seed,
        },
    };
    if let Err(err) = quint_connect::runner::run_test(driver, config) {
        panic!("{}", err);
    }
}

/// 20 traces of up to 150 steps from `stepLateClose`, which closes only after
/// half the items are written, so traces spend longer on an open ring. Fixed
/// seed (`1729`), so the traces are reproducible.
#[quint_run(
    spec = "tla/RingSPSC.qnt",
    main = "RingSPSC",
    step = "stepLateClose",
    seed = "1729",
    max_samples = 20,
    max_steps = 150
)]
fn simulation_deep() -> impl Driver {
    RingSPSCDriver::default()
}

/// As `simulation_deep`, with the default number of traces and another seed.
#[quint_run(
    spec = "tla/RingSPSC.qnt",
    main = "RingSPSC",
    step = "stepLateClose",
    seed = "314159",
    max_steps = 150
)]
fn simulation_seed_variation() -> impl Driver {
    RingSPSCDriver::default()
}

/// Traces from `stepProducerHeavy`: the producer outruns the consumer and
/// nothing closes the ring, so it is often full. Every refused `reserve` must
/// return `None`, and most traces write all `MAX_ITEMS` items, reusing every
/// slot several times.
#[quint_run(
    spec = "tla/RingSPSC.qnt",
    main = "RingSPSC",
    step = "stepProducerHeavy",
    seed = "2718",
    max_steps = 150
)]
fn simulation_full_ring() -> impl Driver {
    RingSPSCDriver::default()
}
