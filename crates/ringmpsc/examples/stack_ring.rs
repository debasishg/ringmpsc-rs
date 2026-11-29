//! Stack-allocated ring buffer examples.
//!
//! This example demonstrates `StackRing` and `StackChannel` — stack-allocated
//! variants of the lock-free SPSC/MPSC primitives that keep the buffer inline,
//! removing the heap pointer indirection. For measured throughput against the
//! heap ring, see the README's Stack vs Heap table.
//!
//! Run with: cargo run --release --features stack-ring --example `stack_ring`

#[cfg(not(feature = "stack-ring"))]
fn main() {
    eprintln!("This example requires the 'stack-ring' feature.");
    eprintln!("Run with: cargo run --release --features stack-ring --example stack_ring");
}

#[cfg(feature = "stack-ring")]
use ringmpsc_rs::{Backoff, StackChannel, StackRing};
#[cfg(feature = "stack-ring")]
use std::thread::{self, JoinHandle};
#[cfg(feature = "stack-ring")]
use std::time::Instant;

#[cfg(feature = "stack-ring")]
const MSG_COUNT: u64 = 10_000_000;

/// Receives until `expected` items have arrived or every producer has
/// finished, backing off while nothing arrives. Then joins the producers,
/// which re-raises a producer's panic instead of waiting forever for its
/// items, and drains once more: `is_finished` doesn't order the producer's
/// last commit, the join does. Returns the number received.
#[cfg(feature = "stack-ring")]
fn receive_all(expected: u64, producers: Vec<JoinHandle<()>>, mut drain: impl FnMut() -> usize) -> u64 {
    let mut received = 0u64;
    let mut backoff = Backoff::new();
    while received < expected {
        let n = drain();
        received += n as u64;
        if n > 0 {
            backoff.reset();
        } else if producers.iter().all(JoinHandle::is_finished) {
            break;
        } else {
            backoff.snooze();
        }
    }
    for producer in producers {
        producer.join().expect("fatal: producer thread panicked");
    }
    received + drain() as u64
}

#[cfg(feature = "stack-ring")]
fn main() {
    println!("=== Stack-Allocated Ring Buffer Examples ===\n");

    example_spsc_basic();
    example_spsc_throughput();
    example_mpsc_basic();
    example_mpsc_throughput();
}

/// Basic SPSC usage with `StackRing`
#[cfg(feature = "stack-ring")]
fn example_spsc_basic() {
    println!("1. Basic SPSC (StackRing)");
    println!("   ----------------------");

    // Create a stack-allocated ring with 1024 slots
    let ring: StackRing<u64, 1024> = StackRing::new();

    // Producer: write 10 items using reserve/commit, in batches of 5.
    // reserve(n) may return fewer than n slots (at the end of the buffer), so
    // loop until each batch is committed. A full ring returns None; with no
    // consumer running here it would never drain, so treat that as fatal
    // rather than retrying forever.
    let mut produced = 0;
    for batch_start in (0..10).step_by(5) {
        let mut done = 0;
        while done < 5 {
            // Safety: single thread, so this is the ring's only producer
            // (INV-SW-01). Every reserved slot is written before commit(len)
            // (INV-INIT-01).
            unsafe {
                let (ptr, len) = ring
                    .reserve(5 - done)
                    .expect("fatal: ring full, and nothing here consumes from it");
                for i in 0..len {
                    ptr.add(i).write((batch_start + done + i) as u64 * 10);
                }
                ring.commit(len);
                done += len;
            }
        }
        produced += done;
    }

    println!("   Produced {} items", produced);

    // Consumer: read all items
    let mut values = Vec::new();
    // Safety: single thread, so this is the ring's only consumer (INV-SW-02).
    unsafe {
        ring.consume_batch(|v| values.push(*v));
    }

    println!("   Consumed: {:?}", values);
    println!();
}

/// SPSC throughput demonstration
#[cfg(feature = "stack-ring")]
fn example_spsc_throughput() {
    println!("2. SPSC Throughput (StackRing)");
    println!("   ---------------------------");

    // Use Box to put the large ring on heap (but buffer is still inline!)
    let ring = Box::new(StackRing::<u64, 65536>::new());
    let ring_ptr = Box::into_raw(ring);

    // Safety: ring_ptr comes from Box::into_raw, so it is valid and aligned. It
    // is freed only after the producer (INV-SW-01) thread is joined and this
    // thread, the consumer (INV-SW-02), is done with the ring.
    let ring_ref: &'static StackRing<u64, 65536> = unsafe { &*ring_ptr };

    let start = Instant::now();

    // Producer thread
    let producer = thread::spawn(move || {
        let mut sent = 0u64;
        let mut backoff = Backoff::new();
        while sent < MSG_COUNT {
            // Never more than is left, so exactly MSG_COUNT items are sent.
            let want = 1024.min((MSG_COUNT - sent) as usize);
            // Safety: this thread is the ring's only producer (INV-SW-01).
            // Every reserved slot is written before commit(len) (INV-INIT-01).
            unsafe {
                if let Some((ptr, len)) = ring_ref.reserve(want) {
                    for i in 0..len {
                        ptr.add(i).write(sent + i as u64);
                    }
                    ring_ref.commit(len);
                    sent += len as u64;
                    backoff.reset();
                } else {
                    backoff.snooze();
                }
            }
        }
    });

    // Consumer on main thread
    let received = receive_all(MSG_COUNT, vec![producer], || {
        // Safety: this thread is the ring's only consumer (INV-SW-02).
        unsafe {
            ring_ref.consume_batch(|_| {
                // Just count, don't process
            })
        }
    });
    let elapsed = start.elapsed();
    assert_eq!(received, MSG_COUNT, "fatal: producer stopped early");

    // Cleanup
    // Safety: ring_ptr came from Box::into_raw; the producer (INV-SW-01) is
    // joined and the consumer (INV-SW-02) loop has ended, so nothing borrows the
    // ring.
    unsafe {
        drop(Box::from_raw(ring_ptr));
    }

    let throughput = MSG_COUNT as f64 / elapsed.as_secs_f64() / 1e9;
    println!("   {} messages in {:?}", MSG_COUNT, elapsed);
    println!("   Throughput: {:.2} Gelem/s", throughput);
    println!();
}

/// Basic MPSC usage with `StackChannel`
#[cfg(feature = "stack-ring")]
fn example_mpsc_basic() {
    println!("3. Basic MPSC (StackChannel)");
    println!("   -------------------------");

    // 256 slots per ring, max 4 producers
    let channel: StackChannel<String, 256, 4> = StackChannel::new();

    // Register 3 producers
    let p1 = channel.register().expect("fatal: too many producers");
    let p2 = channel.register().expect("fatal: too many producers");
    let p3 = channel.register().expect("fatal: too many producers");

    println!("   Registered {} producers", channel.producer_count());

    // Each producer sends a message
    p1.push("Hello from producer 1".to_string());
    p2.push("Hello from producer 2".to_string());
    p3.push("Hello from producer 3".to_string());

    // Consume all messages
    let mut messages = Vec::new();
    channel
        .consumer()
        .expect("fatal: consumer already taken")
        .consume_all_owned(|msg| messages.push(msg));

    for msg in &messages {
        println!("   Received: {}", msg);
    }
    println!();
}

/// MPSC throughput with multiple producer threads
#[cfg(feature = "stack-ring")]
fn example_mpsc_throughput() {
    println!("4. MPSC Throughput (StackChannel, 4 producers)");
    println!("   -------------------------------------------");

    const NUM_PRODUCERS: usize = 4;
    let msg_per_producer = MSG_COUNT / NUM_PRODUCERS as u64;

    // Put channel on heap for 'static lifetime, but rings are still inline
    let channel = Box::new(StackChannel::<u64, 65536, 4>::new());
    let channel_ptr = Box::into_raw(channel);
    // Safety: channel_ptr comes from Box::into_raw, so it is valid and aligned.
    // It is freed only after every producer thread is joined and the
    // consumer (INV-CH-02) is dropped: its Drop writes the channel.
    let channel_ref: &'static StackChannel<u64, 65536, 4> = unsafe { &*channel_ptr };

    let start = Instant::now();

    // Spawn producer threads
    let handles: Vec<_> = (0..NUM_PRODUCERS)
        .map(|id| {
            let producer = channel_ref.register().expect("fatal: too many producers");
            thread::spawn(move || {
                let base = id as u64 * msg_per_producer;
                let mut sent = 0u64;
                let mut backoff = Backoff::new();
                while sent < msg_per_producer {
                    // Never more than is left, so each producer sends exactly
                    // msg_per_producer items.
                    let want = 512.min((msg_per_producer - sent) as usize);
                    // Safety: `producer` is its ring's only producer
                    // (INV-CH-01), owned by this thread. Every reserved slot is
                    // written before commit(len) (INV-INIT-01).
                    unsafe {
                        if let Some((ptr, len)) = producer.reserve(want) {
                            for i in 0..len {
                                ptr.add(i).write(base + sent + i as u64);
                            }
                            producer.commit(len);
                            sent += len as u64;
                            backoff.reset();
                        } else {
                            backoff.snooze();
                        }
                    }
                }
            })
        })
        .collect();

    // Consumer on main thread
    let mut consumer = channel_ref.consumer().expect("fatal: consumer already taken");
    let received = receive_all(MSG_COUNT, handles, || consumer.consume_all(|_| {}));
    let elapsed = start.elapsed();
    assert_eq!(received, MSG_COUNT, "fatal: a producer stopped early");

    // Cleanup. The consumer's Drop writes to the channel (it releases the
    // INV-CH-02 consumer flag), so it must run before the free.
    drop(consumer);
    // Safety: channel_ptr came from Box::into_raw; the producer threads
    // are joined and the consumer (INV-CH-02) is dropped, so nothing borrows
    // the channel any more.
    unsafe {
        drop(Box::from_raw(channel_ptr));
    }

    let throughput = MSG_COUNT as f64 / elapsed.as_secs_f64() / 1e9;
    println!("   {} messages in {:?}", MSG_COUNT, elapsed);
    println!("   Throughput: {:.2} Gelem/s ({} producers)", throughput, NUM_PRODUCERS);
    println!();
}
