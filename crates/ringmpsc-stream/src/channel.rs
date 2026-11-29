//! Channel construction and sender factory.

use crate::config::StreamConfig;
use crate::error::StreamError;
use crate::receiver::RingReceiver;
use crate::sender::RingSender;
use crate::shutdown::ShutdownState;
use ringmpsc_rs::{Channel, ChannelError, Config};
use std::sync::Arc;
use tokio::sync::Notify;

use crate::invariants::debug_assert_explicit_registration;

/// Creates a new async stream channel.
///
/// Returns a `SenderFactory` for creating senders and a `RingReceiver` for consuming items.
///
/// # Arguments
///
/// * `config` - The ringmpsc configuration (ring size, max producers, etc.)
///
/// # Example
///
/// ```ignore
/// use ringmpsc_stream::channel;
/// use ringmpsc_rs::Config;
///
/// let (factory, rx) = channel::<u64>(Config::default());
///
/// // Register senders explicitly
/// let tx1 = factory.register().unwrap();
/// let tx2 = factory.register().unwrap();
/// ```
#[must_use] 
pub fn channel<T: Send + 'static>(config: Config) -> (SenderFactory<T>, RingReceiver<T>) {
    channel_with_stream_config(config, StreamConfig::default())
}

/// Creates a new async stream channel with custom stream configuration.
///
/// # Arguments
///
/// * `config` - The ringmpsc configuration (ring size, max producers, etc.)
/// * `stream_config` - The stream-specific configuration (poll interval, batch hint)
#[must_use] 
pub fn channel_with_stream_config<T: Send + 'static>(
    config: Config,
    stream_config: StreamConfig,
) -> (SenderFactory<T>, RingReceiver<T>) {
    let channel = Arc::new(Channel::new(config));
    let data_notify = Arc::new(Notify::new());
    let backpressure_notify = Arc::new(Notify::new());
    // Weak: a long-lived `ShutdownSignal` must not keep the channel's ring
    // buffers alive. If the channel is already gone there is nothing to
    // close.
    let close_target = Arc::downgrade(&channel);
    // The receiver owns the only writer of its wake flag (INV-CH-06).
    let (receiver_wake, wake_consumer) = ringmpsc_rs::wake_flag();
    let shutdown_state = Arc::new(ShutdownState::new(
        config.max_producers,
        Box::new(move || {
            if let Some(channel) = close_target.upgrade() {
                channel.close();
            }
        }),
        Arc::clone(&data_notify),
        Arc::clone(&backpressure_notify),
        receiver_wake,
    ));

    // A fresh channel has no consumer yet, so this cannot fail.
    let consumer = channel.consumer().expect("a new channel has no consumer");
    let receiver = RingReceiver::new(
        consumer,
        Arc::clone(&data_notify),
        Arc::clone(&backpressure_notify),
        Arc::clone(&shutdown_state),
        wake_consumer,
        stream_config,
    );

    let factory = SenderFactory {
        channel,
        data_notify,
        backpressure_notify,
        shutdown_state,
    };

    (factory, receiver)
}

/// Factory for creating `RingSender` instances.
///
/// Each call to `register()` creates a new sender backed by its own
/// ring buffer within the channel. This preserves the single-producer-per-ring
/// invariant that enables lock-free operation.
///
/// # Note
///
/// `SenderFactory` is `Clone`, allowing it to be shared across threads.
/// Each cloned factory can register its own senders.
#[derive(Clone)]
pub struct SenderFactory<T> {
    channel: Arc<Channel<T>>,
    data_notify: Arc<Notify>,
    backpressure_notify: Arc<Notify>,
    shutdown_state: Arc<ShutdownState>,
}

impl<T: Send + 'static> SenderFactory<T> {
    /// Registers a new sender.
    ///
    /// Each sender gets its own dedicated ring buffer within the channel.
    /// Returns an error if the maximum number of producers has been reached
    /// or if the channel is closed.
    ///
    /// # Example
    ///
    /// ```ignore
    /// let (factory, rx) = channel::<u64>(Config::default());
    ///
    /// // Each producer thread registers its own sender
    /// let tx = factory.register().expect("registration failed");
    /// ```
    pub fn register(&self) -> Result<RingSender<T>, StreamError> {
        if self.shutdown_state.is_closed() {
            return Err(StreamError::Closed);
        }

        // A close can land between the check above and this call; the core
        // channel then reports `ChannelError::Closed`, which is the same
        // terminal condition, so report it as `StreamError::Closed`.
        let producer = self.channel.register().map_err(|e| match e {
            ChannelError::Closed => StreamError::Closed,
            other => StreamError::RegistrationFailed(other),
        })?;
        // A close can also land after the core registration. `close()`
        // closes the gates first, so check this sender's own gate: if it is
        // already closed, report `Closed` instead of handing out a sender
        // that could never send. A close that reaches the gate after this
        // check is the same as for any existing sender: its next send
        // returns `Closed`. Dropping `producer` is enough; its ring is
        // closed with the channel.
        if !self.shutdown_state.is_gate_open(producer.id()) {
            return Err(StreamError::Closed);
        }

        // INV-CH-01: Explicit registration creates unique sender per ring
        debug_assert_explicit_registration!(true);

        Ok(RingSender::new(
            producer,
            Arc::clone(&self.data_notify),
            Arc::clone(&self.backpressure_notify),
            Arc::clone(&self.shutdown_state),
        ))
    }

    /// Closes the channel.
    ///
    /// New calls to `register()` return `StreamError::Closed`, and so does
    /// every existing sender's next send: `close()` closes every sender's
    /// ring, and a sender waiting for space is woken to see that. Every
    /// send that returned `Ok` is still received, even one that raced the
    /// close (INV-SHUT-04).
    pub fn close(&self) {
        // Closes the gates and the core channel, then wakes the receiver and
        // senders waiting for space, which re-check and return `Closed`.
        self.shutdown_state.close();
    }

    /// Returns `true` once `close()` has run.
    #[must_use] 
    pub fn is_closed(&self) -> bool {
        self.shutdown_state.is_closed()
    }

    /// Returns the number of registered producers.
    #[must_use] 
    pub fn producer_count(&self) -> usize {
        self.channel.producer_count()
    }
}

#[cfg(test)]
mod tests {
    use super::channel;
    use ringmpsc_rs::Config;

    /// Receiver-side shutdown closes the core channel too (INV-CH-03), so a
    /// `register()` racing it can't get a sender on a closed channel.
    #[tokio::test]
    async fn receiver_shutdown_closes_the_core_channel() {
        let (factory, mut rx) = channel::<u64>(Config::new(3, 2, false));
        let tx = factory.register().expect("one sender");
        rx.shutdown();
        assert!(factory.channel.is_closed(), "the core channel is closed");
        assert!(tx.is_closed());
        assert!(matches!(
            factory.register(),
            Err(crate::StreamError::Closed)
        ));
    }

    /// `ShutdownSignal::shutdown()` does the same.
    #[tokio::test]
    async fn shutdown_signal_closes_the_core_channel() {
        let (factory, rx) = channel::<u64>(Config::new(3, 2, false));
        rx.shutdown_signal().shutdown();
        assert!(factory.channel.is_closed());
    }
}
