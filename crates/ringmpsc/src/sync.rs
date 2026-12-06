//! The atomics, cells and spin hints the rings and the channel use: std's,
//! or loom's under the `loom` feature, so `tests/loom_tests.rs` runs the
//! real `Ring`, `StackRing` and `Channel` (#61).
//!
//! With the feature on, every ring in the build uses loom's types, and loom
//! types may only be used inside `loom::model`. So build with `loom` only to
//! run the loom tests (`--features loom,stack-ring --test loom_tests`).
//!
//! Without the feature, everything here is std's type or a zero-cost wrapper
//! over it, and [`SlotTracker`] is a zero-sized no-op.

#[cfg(not(feature = "loom"))]
pub(crate) use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize};

#[cfg(feature = "loom")]
pub(crate) use loom::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize};

/// A spin-wait hint. Under loom it is a yield point, so loom can schedule
/// the thread that the spinner waits for.
#[inline]
pub(crate) fn spin_loop() {
    #[cfg(not(feature = "loom"))]
    std::hint::spin_loop();
    #[cfg(feature = "loom")]
    loom::hint::spin_loop();
}

/// Yields the thread, to the OS or to loom's scheduler.
#[inline]
pub(crate) fn yield_now() {
    #[cfg(not(feature = "loom"))]
    std::thread::yield_now();
    #[cfg(feature = "loom")]
    loom::thread::yield_now();
}

/// `std::cell::UnsafeCell` behind loom's closure API, so a single-writer
/// cell (`cached_head`, `cached_tail`) is checked by loom under the `loom`
/// feature. Both closures get the raw pointer and inline to a plain access.
#[cfg(not(feature = "loom"))]
#[repr(transparent)]
pub(crate) struct UnsafeCell<T>(std::cell::UnsafeCell<T>);

#[cfg(not(feature = "loom"))]
impl<T> UnsafeCell<T> {
    #[inline]
    pub(crate) const fn new(value: T) -> Self {
        Self(std::cell::UnsafeCell::new(value))
    }

    /// Runs `f` with a pointer for reading.
    #[inline]
    pub(crate) fn with<R>(&self, f: impl FnOnce(*const T) -> R) -> R {
        f(self.0.get())
    }

    /// Runs `f` with a pointer for writing.
    #[inline]
    pub(crate) fn with_mut<R>(&self, f: impl FnOnce(*mut T) -> R) -> R {
        f(self.0.get())
    }
}

#[cfg(feature = "loom")]
pub(crate) use loom::cell::UnsafeCell;

/// Lets loom see the ring's buffer accesses.
///
/// The buffer itself stays a plain allocation: `Reservation` and `readable`
/// hand out slices over it, which loom's cells can't back. Instead, under
/// the `loom` feature this holds one loom cell per slot, and each side
/// [`touch`](Self::touch)es the slots it takes: the producer the window it
/// reserves, after it has read `head`; the consumer the slots it reads,
/// after it has read `tail`. Loom reports a touch of a slot by one side
/// that does not happen-after the other side's last touch of it, which is
/// what a missing Release or Acquire on `tail` or `head` produces.
///
/// Without the feature it is zero-sized and `touch` does nothing.
pub(crate) struct SlotTracker {
    #[cfg(feature = "loom")]
    slots: Box<[loom::cell::UnsafeCell<()>]>,
}

impl SlotTracker {
    /// A tracker for `capacity` slots.
    #[cfg(not(feature = "loom"))]
    #[inline]
    pub(crate) const fn new(_capacity: usize) -> Self {
        Self {}
    }

    /// A tracker for `capacity` slots.
    #[cfg(feature = "loom")]
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            slots: (0..capacity).map(|_| loom::cell::UnsafeCell::new(())).collect(),
        }
    }

    /// Records an access to slots `idx..idx + len`, which must be in the
    /// buffer.
    #[cfg(not(feature = "loom"))]
    #[inline(always)]
    #[allow(clippy::unused_self)] // the loom version reads `self`
    pub(crate) fn touch(&self, _idx: usize, _len: usize) {}

    /// Records an access to slots `idx..idx + len`, which must be in the
    /// buffer.
    #[cfg(feature = "loom")]
    pub(crate) fn touch(&self, idx: usize, len: usize) {
        for slot in &self.slots[idx..idx + len] {
            slot.with_mut(|_| ());
        }
    }
}
