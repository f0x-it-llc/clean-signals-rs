//! `LatestGate` — a latest-wins guard for overlapping loads into one target.
//!
//! When the same piece of state can be (re)loaded more than once while an
//! earlier load is still in flight — a search box firing on every keystroke,
//! a filter changed twice in quick succession, a manual refresh racing an
//! automatic one — the loads may complete out of order. Without a guard, a
//! slow, superseded load that finishes last overwrites the newer result.
//!
//! A [`LatestGate`] is a shared generation counter. Each load takes a
//! [`LatestTicket`] with [`LatestGate::begin`] before it starts, and checks
//! [`LatestTicket::is_current`] when it finishes: only the most recently
//! issued ticket is current, so only the newest load is allowed to publish its
//! result. [`LatestGate::invalidate`] retires every outstanding ticket without
//! issuing a new one (e.g. when the view that wanted the result goes away, or
//! the state is reset by other means).
//!
//! The gate decides who may publish; it cancels nothing. A superseded load
//! still runs to completion — including any retries and backoff waits — since
//! its ticket is only checked when it finishes. And once no current ticket is
//! left (after `invalidate`, or when the newest load's future is dropped),
//! nothing will publish: a target left in a loading state stays there until
//! the caller writes it or starts another load.
//!
//! [`ControllerCore::run_latest_into`](crate::controller::ControllerCore::run_latest_into)
//! applies the gate to an [`AsyncState`](crate::async_state::AsyncState)
//! signal; the gate itself is reactive-system-agnostic and can guard any
//! write.
//!
//! ```rust
//! use clean_signals::LatestGate;
//!
//! let gate = LatestGate::new();
//! let first = gate.begin();
//! let second = gate.begin();
//! assert!(!first.is_current(), "superseded by the second load");
//! assert!(second.is_current());
//!
//! gate.invalidate();
//! assert!(!second.is_current(), "invalidate retires every ticket");
//! ```

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// A shared generation counter that decides which of several overlapping
/// operations is the latest.
///
/// Cheap to [`Clone`]: all clones share one generation, so a ticket issued by
/// any clone is superseded by a [`begin`](Self::begin) or
/// [`invalidate`](Self::invalidate) on any other. `Send + Sync`, so it can be
/// stored in a controller that is shared across threads.
#[derive(Clone, Debug, Default)]
pub struct LatestGate {
    generation: Arc<AtomicU64>,
}

impl LatestGate {
    /// Creates a gate with no outstanding tickets.
    pub fn new() -> Self {
        Self::default()
    }

    /// Starts a new operation: advances the generation and returns a ticket
    /// for it. Every ticket issued earlier becomes stale.
    #[must_use = "a ticket is only useful if it is checked with `is_current`"]
    pub fn begin(&self) -> LatestTicket {
        let issued = self
            .generation
            .fetch_add(1, Ordering::SeqCst)
            .wrapping_add(1);
        LatestTicket {
            generation: Arc::clone(&self.generation),
            issued,
        }
    }

    /// Advances the generation without issuing a ticket, making every
    /// outstanding ticket stale.
    ///
    /// Invalidation stops nothing from running: in-flight operations still run
    /// to completion, including their retries and backoff, and are only
    /// refused when they check their ticket at the end. Since no ticket is
    /// current afterwards, nothing will settle the guarded target either — with
    /// [`ControllerCore::run_latest_into`](crate::controller::ControllerCore::run_latest_into)
    /// the signal stays at `Loading` / `Reloading` until the caller writes a
    /// state or starts another call through the gate.
    pub fn invalidate(&self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
    }
}

/// Proof that an operation was started by [`LatestGate::begin`], used to ask
/// whether it is still the latest one when it finishes.
#[derive(Debug)]
pub struct LatestTicket {
    generation: Arc<AtomicU64>,
    issued: u64,
}

impl LatestTicket {
    /// Whether no [`LatestGate::begin`] or [`LatestGate::invalidate`] has
    /// happened on the issuing gate (or any of its clones) since this ticket
    /// was issued.
    pub fn is_current(&self) -> bool {
        self.generation.load(Ordering::SeqCst) == self.issued
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fresh_ticket_is_current() {
        let gate = LatestGate::new();
        let ticket = gate.begin();
        assert!(ticket.is_current());
    }

    #[test]
    fn begin_makes_every_earlier_ticket_stale() {
        let gate = LatestGate::new();
        let first = gate.begin();
        let second = gate.begin();
        let third = gate.begin();
        assert!(!first.is_current());
        assert!(!second.is_current());
        assert!(third.is_current());
    }

    #[test]
    fn invalidate_makes_every_ticket_stale_without_issuing_one() {
        let gate = LatestGate::new();
        let ticket = gate.begin();
        gate.invalidate();
        assert!(!ticket.is_current());

        let next = gate.begin();
        assert!(next.is_current(), "begin after invalidate is current again");
    }

    #[test]
    fn clones_share_one_generation() {
        let gate = LatestGate::new();
        let other = gate.clone();
        let ticket = gate.begin();
        let _newer = other.begin();
        assert!(
            !ticket.is_current(),
            "a clone's begin supersedes the ticket"
        );

        let ticket = other.begin();
        gate.invalidate();
        assert!(!ticket.is_current(), "a clone's invalidate retires it too");
    }

    #[test]
    fn gate_and_ticket_are_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<LatestGate>();
        assert_send_sync::<LatestTicket>();
    }
}
