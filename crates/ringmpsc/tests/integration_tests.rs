use ringmpsc_rs::{Channel, Config};
use std::sync::Arc;
use std::thread;

#[test]
fn test_fifo_ordering_single_producer() {
    let channel = Channel::<u64>::new(Config::default());
    let producer = channel.register().unwrap();

    const N: u64 = 10_000;

    // Send N items using push() convenience method
    for i in 0..N {
        assert!(producer.push(i), "push failed at item {i}");
    }

    // Verify FIFO order
    let mut expected = 0;
    let consumed = channel.consumer().unwrap().consume_all(|item| {
        assert_eq!(*item, expected, "FIFO violation: expected {expected}, got {item}");
        expected += 1;
    });

    assert_eq!(consumed, N as usize);
    assert_eq!(expected, N);
}

#[test]
fn test_fifo_ordering_multi_producer() {
    const N_PRODUCERS: usize = 4;
    const ITEMS_PER_PRODUCER: u64 = 5_000;

    let channel = Arc::new(Channel::<(usize, u64)>::new(Config::default()));
    let mut handles = vec![];

    // Spawn producers
    for producer_id in 0..N_PRODUCERS {
        let ch = Arc::clone(&channel);
        let handle = thread::spawn(move || {
            let producer = ch.register().unwrap();
            for i in 0..ITEMS_PER_PRODUCER {
                // Use push() convenience method for single-item sends
                assert!(producer.push((producer_id, i)));
            }
        });
        handles.push(handle);
    }

    // Wait for all producers
    for handle in handles {
        handle.join().unwrap();
    }

    // Verify per-producer FIFO
    let mut last_seen = [0u64; N_PRODUCERS];
    let consumed = channel.consumer().unwrap().consume_all(|(producer_id, value)| {
        assert_eq!(
            *value, last_seen[*producer_id],
            "FIFO violation for producer {}: expected {}, got {}",
            producer_id, last_seen[*producer_id], value
        );
        last_seen[*producer_id] += 1;
    });

    assert_eq!(consumed, N_PRODUCERS * ITEMS_PER_PRODUCER as usize);
    for (id, &count) in last_seen.iter().enumerate() {
        assert_eq!(
            count, ITEMS_PER_PRODUCER,
            "Producer {id} sent {count} items instead of {ITEMS_PER_PRODUCER}"
        );
    }
}

#[test]
fn test_concurrent_stress() {
    const N_PRODUCERS: usize = 8;
    const ITEMS_PER_PRODUCER: u64 = 50_000;

    let channel = Arc::new(Channel::<u64>::new(Config::default()));
    let mut handles = vec![];

    // Spawn producers
    for _ in 0..N_PRODUCERS {
        let ch = Arc::clone(&channel);
        let handle = thread::spawn(move || {
            let producer = ch.register().unwrap();
            for i in 0..ITEMS_PER_PRODUCER {
                // Use push() with backpressure handling
                while !producer.push(i) {
                    thread::yield_now();
                }
            }
        });
        handles.push(handle);
    }

    // Consumer thread
    let ch = Arc::clone(&channel);
    let consumer_handle = thread::spawn(move || {
        let mut total = 0;
        let mut sum = 0u64;
        while total < N_PRODUCERS * ITEMS_PER_PRODUCER as usize {
            total += ch.consumer().unwrap().consume_all(|item| sum += item);
            if total < N_PRODUCERS * ITEMS_PER_PRODUCER as usize {
                thread::yield_now();
            }
        }
        (total, sum)
    });

    // Wait for all producers
    for handle in handles {
        handle.join().unwrap();
    }

    // Wait for consumer
    let (total, sum) = consumer_handle.join().unwrap();

    let expected_sum = (0..ITEMS_PER_PRODUCER).sum::<u64>() * N_PRODUCERS as u64;
    assert_eq!(total, N_PRODUCERS * ITEMS_PER_PRODUCER as usize);
    assert_eq!(sum, expected_sum);
}

#[test]
fn test_batch_operations() {
    let channel = Channel::<u64>::new(Config::default());
    let mut producer = channel.register().unwrap();

    // Send in batches
    const BATCH_SIZE: usize = 100;
    const N_BATCHES: usize = 100;

    for batch in 0..N_BATCHES {
        if let Some(mut r) = producer.reserve(BATCH_SIZE) {
            let len = r.len();
            r.extend((0..len).map(|i| (batch * BATCH_SIZE + i) as u64));
            r.commit();
        }
    }

    // Consume in batches
    let mut received = vec![];
    let consumed = channel.consumer().unwrap().consume_all(|item| {
        received.push(*item);
    });

    assert_eq!(consumed, BATCH_SIZE * N_BATCHES);
    assert_eq!(received.len(), BATCH_SIZE * N_BATCHES);

    // Verify order
    for (i, &val) in received.iter().enumerate() {
        assert_eq!(val, i as u64);
    }
}

#[test]
fn test_wrap_around() {
    // Small ring to force wrap-around
    let config = Config::new(8, 16, false); // 256 slots
    let channel = Channel::<u64>::new(config);
    let mut producer = channel.register().unwrap();

    const N: usize = 10_000; // Much larger than capacity

    // Interleaved send/receive to force wrapping
    for i in 0..N {
        if let Some(mut r) = producer.reserve(1) {
            assert!(r.push(i as u64).is_ok());
            r.commit();
        }

        if i % 10 == 0 {
            channel.consumer().unwrap().consume_all(|_| {});
        }
    }

    // Consume remaining
    let mut received = 0;
    channel.consumer().unwrap().consume_all(|_| received += 1);

    assert!(received > 0);
}

#[test]
fn test_consume_up_to_limit() {
    let channel = Channel::<u64>::new(Config::default());
    let mut producer = channel.register().unwrap();

    // Send 1000 items
    for i in 0..1000 {
        if let Some(mut r) = producer.reserve(1) {
            assert!(r.push(i).is_ok());
            r.commit();
        }
    }

    // Consume in chunks of 100
    let mut total = 0;
    for _ in 0..10 {
        let consumed = channel.consumer().unwrap().consume_all_up_to(100, |_| {});
        assert!(consumed <= 100);
        total += consumed;
    }

    assert_eq!(total, 1000);
}

/// Metrics (#60): with 4 producers, a consumer and a reader running at once,
/// every counter only grows, and once the run ends the counts are exact.
/// Every counter here has its one legitimate writer, so this checks the
/// single-writer counters under real concurrency; it can't detect a second
/// writer. `loom_counter_two_writers_lose_a_count` covers that case.
#[test]
fn test_metrics_exact_under_concurrency() {
    const PRODUCERS: u64 = 4;
    const PER_PRODUCER: u64 = 200_000;
    const BATCH: usize = 64;
    let channel = Channel::<u64>::new(Config::new(10, PRODUCERS as usize, true));
    let total = PRODUCERS * PER_PRODUCER;
    let done = std::sync::atomic::AtomicBool::new(false);

    thread::scope(|s| {
        for _ in 0..PRODUCERS {
            let producer = channel.register().expect("register producer");
            s.spawn(move || {
                let items = vec![7u64; BATCH];
                let mut sent = 0u64;
                let mut backoff = ringmpsc_rs::Backoff::new();
                while sent < PER_PRODUCER {
                    let n = (PER_PRODUCER - sent).min(BATCH as u64) as usize;
                    // A send that stores anything counts as one batch.
                    let stored = producer.send(&items[..n]);
                    if stored == 0 {
                        backoff.snooze();
                    } else {
                        backoff.reset();
                    }
                    sent += stored as u64;
                }
            });
        }
        s.spawn(|| {
            let mut last = channel.metrics();
            while !done.load(std::sync::atomic::Ordering::Relaxed) {
                let m = channel.metrics();
                assert!(m.messages_sent >= last.messages_sent, "messages_sent went down");
                assert!(m.messages_received >= last.messages_received, "messages_received went down");
                assert!(m.batches_sent >= last.batches_sent, "batches_sent went down");
                assert!(m.batches_received >= last.batches_received, "batches_received went down");
                last = m;
                thread::yield_now();
            }
        });
        let mut consumer = channel.consumer().expect("take the consumer");
        let mut received = 0u64;
        let mut backoff = ringmpsc_rs::Backoff::new();
        while received < total {
            let n = consumer.consume_all(|_| {}) as u64;
            if n == 0 {
                backoff.snooze();
            } else {
                backoff.reset();
            }
            received += n;
        }
        done.store(true, std::sync::atomic::Ordering::Relaxed);
    });

    let m = channel.metrics();
    assert_eq!(m.messages_sent, total);
    assert_eq!(m.messages_received, total);
    assert!(m.batches_sent >= total / BATCH as u64, "at most BATCH items per batch");
    assert!(m.batches_received >= 1 && m.batches_received <= total);
}
