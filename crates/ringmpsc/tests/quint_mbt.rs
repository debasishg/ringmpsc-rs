//! Quint Model-Based Testing Driver
//!
//! Connects the Quint formal specification (RingSPSC.qnt) to the actual Rust
//! Ring<T> implementation using `quint-connect` for **automated trace generation**
//! and conformance checking.
//!
//! # How It Works
//!
//! 1. `quint-connect` invokes the Quint CLI to simulate / run the RingSPSC.qnt spec
//! 2. Generated traces (sequences of named actions + state snapshots in ITF format)
//!    are replayed against the real `Ring<T>` implementation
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
//! # Run all quint-connected tests (spec-defined + random simulation)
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
//! # the library's compile-time `gen_random_seed()`. The other two tests
//! # have seeds hardcoded in their `#[quint_run]` attribute.
//! QUINT_SEED=42 cargo test -p ringmpsc-rs --test quint_mbt --features quint-mbt --release
//! ```
//!
//! # Architecture
//!
//! ```text
//! ┌─────────────────┐     ┌─────────────────┐     ┌─────────────────┐
//! │  RingSPSC.qnt   │────▶│  quint-connect  │────▶│    Ring<T>      │
//! │  (Quint spec)   │     │  (trace driver) │     │  (Rust impl)    │
//! └─────────────────┘     └─────────────────┘     └─────────────────┘
//!         │                       │                       │
//!         ▼                       ▼                       ▼
//!    Simulation traces      Execute actions         Verify state
//!    from spec model        on real Ring            matches spec
//! ```
//!
//! # State Mapping
//!
//! | Quint variable   | Driver field      | Checked against the real `Ring<u64>`             |
//! |------------------|-------------------|--------------------------------------------------|
//! | `hd`             | `head`            | items consumed, counted from real consume calls  |
//! | `tl`             | `tail`            | items the real commits published                 |
//! | `cached_head`    | `cached_head`     | mirrors the model (the real one is private)      |
//! | `cached_tail`    | `cached_tail`     | the real `readable()` window must match it       |
//! | `reserved`       | `reserved`        | the real `reserve` result's length (0 = `None`)  |
//! | `written`        | `written`         | items pushed into the open reservation           |
//! | `items_produced` | `items_produced`  | (the model's bound)                              |
//! | `initialized`    | `initialized`     | slots of `[head, tail + written)` (INV-INIT-01)  |
//! | `closed`         | `closed`          | the real `is_closed()`                           |
//! | `close_bound`    | `close_bound`     | `tail + reserved` at the close                   |
//!
//! The driver runs a one-producer `Channel<u64>`, so the producer's
//! reservation (borrowed from the `Producer`) and the `Consumer` are separate
//! handles: a reservation stays open across steps while the consumer acts,
//! and a reservation made before `close` still commits after it, as the model
//! allows. A one-ring `Consumer::recv` is `Ring::recv` (`readable` +
//! `advance`), and `consume_all_up_to` is `consume_up_to`.
//!
//! `reserve_up_to` (the partial reservation) is crate-internal. For a partial
//! step the driver calls `reserve(n)` and, if that fails, `reserve(free)` for
//! the space the failed call's slow path saw, which is the window
//! `reserve_up_to` would return.

#![cfg(feature = "quint-mbt")]

use quint_connect::*;
use ringmpsc_rs::{Channel, Config, Consumer, Producer, Reservation};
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
        Ok(RingSPSCState {
            head: driver.head as i64,
            tail: driver.tail as i64,
            cached_head: driver.cached_head as i64,
            cached_tail: driver.cached_tail as i64,
            reserved: driver.reserved as i64,
            written: driver.written as i64,
            items_produced: driver.items_produced as i64,
            initialized: driver.initialized.iter().map(|&i| i as i64).collect(),
            closed: driver.closed,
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

    /// `Producer::reserve(n)`; the reservation is kept in `self`.
    fn reserve(&mut self, n: usize) -> Option<&mut Reservation<'static, u64>> {
        assert!(self.reservation.is_none(), "one reservation at a time");
        // Safety: (INV-SW-01) `producer` came from `Box::into_raw` and is
        // freed only in `Drop`, after `reservation`, so the borrow outlives
        // every use. No reservation is open (asserted above), and the driver
        // touches the producer only here, so this is the only reference.
        let producer: &'static mut Producer<u64> = unsafe { &mut *self.producer };
        self.reservation = producer.reserve(n);
        self.reservation.as_mut()
    }

    /// Drops the open reservation unwritten and uncommitted.
    fn release(&mut self) {
        self.reservation = None;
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

/// Runs each trace step on a real one-producer `Channel<u64>` and keeps the
/// model's state beside it. Item `i` is the value `i`, so every consume also
/// checks FIFO order.
struct RingSPSCDriver {
    // Field order is drop order: the reservation goes before the channel.
    producer: ProducerSide,
    consumer: Consumer<u64>,
    channel: Channel<u64>,
    head: u64,
    tail: u64,
    cached_head: u64,
    cached_tail: u64,
    reserved: u64,
    written: u64,
    items_produced: u64,
    initialized: BTreeSet<u64>,
    closed: bool,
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
            head: 0,
            tail: 0,
            cached_head: 0,
            cached_tail: 0,
            reserved: 0,
            written: 0,
            items_produced: 0,
            initialized: BTreeSet::new(),
            closed: false,
            close_bound: 0,
        }
    }
}

/// `read_window`'s length, as in the model: none when `t <= h`.
fn read_window_len(h: u64, t: u64) -> u64 {
    if t <= h {
        0
    } else {
        (t - h).min(CAPACITY - h % CAPACITY)
    }
}

impl RingSPSCDriver {
    /// Items in the real ring.
    fn real_len(&self) -> u64 {
        self.channel.get_ring(0).expect("ring 0").len() as u64
    }

    /// `reserve(n)`, or for a partial step what `reserve_up_to(n)` returns;
    /// the reservation stays open. Returns its length, 0 for `None`.
    fn real_reserve(&mut self, n: u64, partial: bool) -> u64 {
        let want = if partial { n.min(CAPACITY) } else { n };
        if let Some(r) = self.producer.reserve(want as usize) {
            return r.len() as u64;
        }
        if !partial || self.closed {
            return 0;
        }
        // The failed reserve took the slow path and loaded head, so the free
        // space it saw is the real free space now.
        let free = CAPACITY - self.real_len();
        if free == 0 {
            return 0;
        }
        let r = self
            .producer
            .reserve(free as usize)
            .expect("reserve(free) succeeds right after the slow path saw that much free");
        r.len() as u64
    }

    /// The ring's `close()` (what `Producer::close` calls).
    fn close(&mut self) {
        let ring = self.channel.get_ring(0).expect("ring 0");
        ring.close();
        assert!(ring.is_closed());
        self.closed = true;
        self.close_bound = self.tail + self.reserved;
    }

    fn consume(&mut self, k: u64) {
        for seq in self.head..self.head + k {
            self.initialized.remove(&(seq % CAPACITY));
        }
        self.head += k;
    }
}

impl Driver for RingSPSCDriver {
    type State = RingSPSCState;

    fn step(&mut self, step: &Step) -> quint_connect::Result {
        self.apply(step)?;
        if is_verbose() {
            eprintln!(
                "  [{}] hd={} tl={} cached_head={} cached_tail={} reserved={} written={} closed={}",
                step.action_taken,
                self.head,
                self.tail,
                self.cached_head,
                self.cached_tail,
                self.reserved,
                self.written,
                self.closed
            );
        }
        Ok(())
    }
}

impl RingSPSCDriver {
    /// Runs one trace step on the real ring and the mirrored state.
    fn apply(&mut self, step: &Step) -> quint_connect::Result {
        switch!(step {
            init => {
                *self = Self::default();
            },

            // -----------------------------------------------------------------
            // PRODUCER
            // -----------------------------------------------------------------

            producerReserve(n: i64, partial: bool) => {
                let (n, want) = (n as u64, (n as u64).min(CAPACITY));
                let len = self.real_reserve(n, partial);
                if !self.closed {
                    // The model's cache: kept on the fast path, reloaded on
                    // the slow one.
                    let fast_space = CAPACITY - (self.tail - self.cached_head);
                    if fast_space < want {
                        self.cached_head = self.head;
                    }
                }
                self.reserved = len;
            },

            producerWrite => {
                let seq = self.tail + self.written;
                let r = self.producer.reservation.as_mut().expect("a reservation is open");
                assert!(r.push(seq).is_ok(), "the reservation has room for the write");
                self.initialized.insert(seq % CAPACITY);
                self.written += 1;
                self.items_produced += 1;
            },

            producerCommit => {
                let r = self.producer.reservation.take().expect("a reservation is open");
                assert_eq!(r.commit() as u64, self.written, "commit publishes what was written");
                self.producer.release();
                self.tail += self.written;
                self.reserved = 0;
                self.written = 0;
            },

            close => self.close(),

            closeLate => self.close(),

            // -----------------------------------------------------------------
            // CONSUMER
            // -----------------------------------------------------------------

            consumerRecv(k: i64) => {
                let k = k as u64;
                // recv reloads tail only when its cache shows nothing past head.
                if self.cached_tail <= self.head {
                    self.cached_tail = self.tail;
                }
                let expected = k.min(read_window_len(self.head, self.cached_tail));
                let mut out = vec![u64::MAX; k as usize];
                let got = self.consumer.recv(&mut out) as u64;
                assert_eq!(got, expected, "recv count: the window the cached tail shows");
                for (i, &item) in out[..got as usize].iter().enumerate() {
                    assert_eq!(item, self.head + i as u64, "items arrive in order");
                }
                self.consume(got);
            },

            consumerDrain(max: i64) => {
                let head = self.head;
                let mut next = head;
                let got = self.consumer.consume_all_up_to(max as usize, |&item| {
                    assert_eq!(item, next, "items arrive in order");
                    next += 1;
                }) as u64;
                assert_eq!(got, (self.tail - head).min(max as u64), "consume_up_to count");
                self.consume(got);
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

/// 20 traces of up to 40 steps from `stepLateClose`, which closes only after
/// half the items are written, so traces spend longer on an open ring. Fixed
/// seed (`1729`), so the traces are reproducible.
#[quint_run(
    spec = "tla/RingSPSC.qnt",
    main = "RingSPSC",
    step = "stepLateClose",
    seed = "1729",
    max_samples = 20,
    max_steps = 40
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
    max_steps = 40
)]
fn simulation_seed_variation() -> impl Driver {
    RingSPSCDriver::default()
}
