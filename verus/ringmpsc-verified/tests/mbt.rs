//! Model-based testing of the **verified** ring against the Quint spec
//! (phase 7, #26).
//!
//! The same traces `crates/ringmpsc/tests/quint_mbt.rs` replays against the
//! production `Ring` are replayed here against the verified `spsc` halves:
//! `quint-connect` runs `quint run --mbt` on `RingSPSC.qnt`, and this driver
//! executes each step and compares its state with the spec's.
//!
//! The verified ring has no `close`, no partial reservation, and no slice,
//! so its windows don't stop at the end of the buffer. So this driver
//! checks what it does implement: a reserve grants the model's length (or
//! nothing when the model's does), writes fit the reservation, a commit
//! publishes what was written, and every consumed item is the next one
//! pushed (FIFO on values, popped one at a time). `hd` and `tl` are read from
//! the ring's halves, and its caches are checked against INV-SEQ-04 (they
//! may reload at other moments than the model's). The production driver
//! checks the exact windows, partial reservations and `close`.
//!
//! Needs the Quint CLI (>= 0.31) on `PATH`:
//!
//! ```text
//! CARGO_TARGET_DIR=target/plain cargo test --test mbt
//! QUINT_SEED=<n> ...   # reproduce a run
//! ```


// Miri can't spawn the Quint CLI, and proptest's case volume is too slow
// under it; these run natively only.
#![cfg(not(miri))]
use quint_connect::*;
use ringmpsc_verified::spsc::{channel, Consumer, Producer};
use serde::Deserialize;
use std::collections::BTreeSet;

/// The spec, relative to this crate's directory (where `cargo test` runs).
const SPEC: &str = "../../crates/ringmpsc/tla/RingSPSC.qnt";

/// `CAPACITY = 4` in `RingSPSC.qnt`: `ring_bits = 2`.
const CAPACITY: u64 = 4;

fn runtime_seed() -> String {
    std::env::var("QUINT_SEED").unwrap_or_else(|_| {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock before epoch")
            .subsec_nanos();
        format!("0x{nanos:x}")
    })
}

/// The Quint state variables, as in the production driver.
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
    initialized: BTreeSet<i64>,
    closed: bool,
    close_bound: i64,
}

impl State<VerifiedDriver> for RingSPSCState {
    fn from_driver(d: &VerifiedDriver) -> quint_connect::Result<Self> {
        d.check_caches();
        Ok(RingSPSCState {
            // The verified ring's own cursors, not the driver's (#62).
            head: d.consumer.head() as i64,
            tail: d.producer.tail() as i64,
            cached_head: d.cached_head as i64,
            cached_tail: d.cached_tail as i64,
            reserved: d.reserved as i64,
            written: d.written as i64,
            items_produced: d.items_produced as i64,
            initialized: d.initialized.iter().map(|&i| i as i64).collect(),
            closed: d.closed,
            close_bound: d.close_bound as i64,
        })
    }
}

/// Drives the verified producer and consumer halves, and tracks the spec's
/// abstract variables alongside.
struct VerifiedDriver {
    producer: Producer<u64>,
    consumer: Consumer<u64>,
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

impl Default for VerifiedDriver {
    fn default() -> Self {
        let (producer, consumer) = channel::<u64>(2);
        Self {
            producer,
            consumer,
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

fn min(a: u64, b: u64) -> u64 {
    a.min(b)
}

/// `write_window`'s length, as in the model: stops at the buffer's end.
fn write_window_len(t: u64, n: u64) -> u64 {
    min(n, CAPACITY - t % CAPACITY)
}

/// `read_window`'s length, as in the model: none when `t <= h`.
fn read_window_len(h: u64, t: u64) -> u64 {
    if t <= h {
        0
    } else {
        min(t - h, CAPACITY - h % CAPACITY)
    }
}

impl VerifiedDriver {
    /// The model's `reserveOutcome`: the new `cached_head` and the length.
    fn reserve_outcome(&self, n: u64, partial: bool) -> (u64, u64) {
        let want = min(n, CAPACITY);
        if CAPACITY - (self.tail - self.cached_head) >= want {
            return (self.cached_head, write_window_len(self.tail, want));
        }
        let space = CAPACITY - (self.tail - self.head);
        let take = if space >= want {
            want
        } else if partial && space > 0 {
            space
        } else {
            0
        };
        (self.head, if take > 0 { write_window_len(self.tail, take) } else { 0 })
    }

    /// The verified ring's caches needn't equal the model's: it pops one item
    /// at a time and has no partial reservation or buffer-end cut, so it
    /// reloads at other moments. They must still keep INV-SEQ-04: each cache
    /// lags its cursor, and the producer's window stays within `CAPACITY` of
    /// its cached head.
    fn check_caches(&self) {
        let (head, tail) = (self.consumer.head(), self.producer.tail());
        let (cached_head, cached_tail) = (self.producer.cached_head(), self.consumer.cached_tail());
        assert!(cached_head <= head, "cached_head {cached_head} is past head {head}");
        assert!(cached_tail <= tail, "cached_tail {cached_tail} is past tail {tail}");
        assert!(
            tail + self.reserved <= cached_head + CAPACITY,
            "tail {tail} + {} runs more than a lap past cached_head {cached_head}",
            self.reserved
        );
    }

    /// Pops `k` items, checking each is the next one pushed.
    fn pop(&mut self, k: u64) {
        for _ in 0..k {
            assert_eq!(
                self.consumer.pop(),
                Some(self.head),
                "verified pop returned the wrong item"
            );
            self.initialized.remove(&(self.head % CAPACITY));
            self.head += 1;
        }
    }

    fn close(&mut self) {
        // The verified ring has no close; only the model's state changes.
        self.closed = true;
        self.close_bound = self.tail + self.reserved;
    }
}

impl Driver for VerifiedDriver {
    type State = RingSPSCState;

    fn step(&mut self, step: &Step) -> quint_connect::Result {
        switch!(step {
            init => {
                *self = Self::default();
            },
            producerReserve(n: i64, partial: bool) => {
                if !self.closed {
                    let (n, want) = (n as u64, min(n as u64, CAPACITY));
                    let (cached_head, len) = self.reserve_outcome(n, partial);
                    // The verified reserve is all or nothing, with no
                    // buffer-end cut: it must grant the model's window, or
                    // refuse what the model refuses.
                    let ask = if len > 0 { len } else if partial { 1 } else { want };
                    assert_eq!(
                        self.producer.reserve(ask as usize) as u64,
                        len,
                        "verified reserve({ask}) disagrees with the spec"
                    );
                    self.cached_head = cached_head;
                    self.reserved = len;
                }
            },
            producerWrite => {
                let seq = self.tail + self.written;
                self.producer.write_next(seq);
                self.initialized.insert(seq % CAPACITY);
                self.written += 1;
                self.items_produced += 1;
            },
            producerCommit => {
                assert_eq!(
                    self.producer.commit() as u64,
                    self.written,
                    "verified commit publishes what was written"
                );
                self.tail += self.written;
                self.reserved = 0;
                self.written = 0;
            },
            close => self.close(),
            closeLate => self.close(),
            consumerRecv(k: i64) => {
                if self.cached_tail <= self.head {
                    self.cached_tail = self.tail;
                }
                let n = min(k as u64, read_window_len(self.head, self.cached_tail));
                self.pop(n);
            },
            consumerDrain(max: i64) => {
                let k = min(self.tail - self.head, max as u64);
                self.pop(k);
            },
        })
    }
}

/// Random simulation traces, as the production `simulation` test.
#[test]
fn simulation() {
    let config = quint_connect::runner::Config {
        test_name: "simulation".to_string(),
        gen_config: quint_connect::runner::RunConfig {
            spec: SPEC.to_string(),
            main: Some("RingSPSC".to_string()),
            init: None,
            step: None,
            max_samples: None,
            max_steps: None,
            seed: runtime_seed(),
        },
    };
    if let Err(err) = quint_connect::runner::run_test(VerifiedDriver::default(), config) {
        panic!("{}", err);
    }
}

/// The production driver's fixed seeds, so both rings see the same traces.
#[quint_run(
    spec = "../../crates/ringmpsc/tla/RingSPSC.qnt",
    main = "RingSPSC",
    step = "stepLateClose",
    seed = "1729",
    max_samples = 20,
    max_steps = 150
)]
fn simulation_deep() -> impl Driver {
    VerifiedDriver::default()
}

#[quint_run(
    spec = "../../crates/ringmpsc/tla/RingSPSC.qnt",
    main = "RingSPSC",
    step = "stepLateClose",
    seed = "314159",
    max_steps = 150
)]
fn simulation_seed_variation() -> impl Driver {
    VerifiedDriver::default()
}

/// The production driver's full-ring traces.
#[quint_run(
    spec = "../../crates/ringmpsc/tla/RingSPSC.qnt",
    main = "RingSPSC",
    step = "stepProducerHeavy",
    seed = "2718",
    max_steps = 150
)]
fn simulation_full_ring() -> impl Driver {
    VerifiedDriver::default()
}
