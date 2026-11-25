//! `MutationState<T, F>` — per-operation state for writes.
//!
//! A controller's [`is_loading`](crate::controller::ControllerCore::is_loading)
//! is controller-wide: it cannot tell a submit button that *its* write is in
//! flight, or show the outcome of one specific row action. A
//! [`MutationState`] signal fills that gap — one signal per operation, driven
//! by [`ControllerCore::run_mutation`](crate::controller::ControllerCore::run_mutation),
//! which also makes the operation single-flight (a second call while the
//! first is pending is refused rather than executed twice).
//!
//! The four states are `Idle | Pending | Success | Failed`. `Success` and
//! `Failed` are *not* locks: a later call starts the operation again.
//!
//! `run_mutation` returns `None` when it refuses a call because one is already
//! pending; that is not a success. If a call's future is dropped before it
//! settles (a timeout, `select!`, an aborted task) while its controller is
//! still live, the signal is reset from `Pending` to `Idle`, so later calls
//! are not refused forever. Write a mutation signal only through
//! `run_mutation`: the reset replaces whatever `Pending` it finds, so an
//! outside write while a call is in flight can let a dropped earlier call
//! reset a later call's `Pending`.
//!
//! A mutation signal belongs to the controller that runs it: if that
//! controller is disposed mid-flight the signal stays at `Pending`, so do not
//! reuse it from another controller.
//!
//! # Example
//!
//! ```rust
//! use clean_signals::mutation::{mutation_signal, MutationState};
//! use reactive_graph::traits::{GetUntracked, Set};
//!
//! let save = mutation_signal::<u32, String>();
//! assert!(save.get_untracked().is_idle());
//!
//! save.set(MutationState::Pending);
//! assert!(save.get_untracked().is_pending());
//!
//! save.set(MutationState::Success(7));
//! assert_eq!(save.get_untracked().value(), Some(&7));
//! ```

use reactive_graph::signal::RwSignal;

/// The state of one write operation whose outcome is stored reactively.
///
/// `T` is the success value type, `F` the app's [`crate::failure::Failure`]
/// type.
#[derive(Clone, Debug, PartialEq)]
pub enum MutationState<T, F> {
    /// Nothing has been submitted yet.
    Idle,
    /// A submission is in flight.
    Pending,
    /// The last submission succeeded with this value.
    Success(T),
    /// The last submission failed with this failure.
    Failed(F),
}

impl<T, F> MutationState<T, F> {
    /// Whether the state is [`Idle`](Self::Idle).
    pub fn is_idle(&self) -> bool {
        matches!(self, MutationState::Idle)
    }

    /// Whether a submission is currently in flight
    /// ([`Pending`](Self::Pending)).
    pub fn is_pending(&self) -> bool {
        matches!(self, MutationState::Pending)
    }

    /// The success value, if the state is [`Success`](Self::Success).
    pub fn value(&self) -> Option<&T> {
        match self {
            MutationState::Success(value) => Some(value),
            _ => None,
        }
    }

    /// The failure, if the state is [`Failed`](Self::Failed).
    pub fn failure(&self) -> Option<&F> {
        match self {
            MutationState::Failed(failure) => Some(failure),
            _ => None,
        }
    }
}

/// Creates a fresh `RwSignal<MutationState<T, F>>` seeded with
/// [`MutationState::Idle`].
///
/// ```rust
/// use clean_signals::mutation::mutation_signal;
///
/// let rename = mutation_signal::<(), std::convert::Infallible>();
/// ```
pub fn mutation_signal<T, F>() -> RwSignal<MutationState<T, F>>
where
    T: Send + Sync + 'static,
    F: Send + Sync + 'static,
{
    RwSignal::new(MutationState::Idle)
}

#[cfg(test)]
mod tests {
    use super::*;
    use reactive_graph::traits::GetUntracked;

    type State = MutationState<i32, String>;

    #[test]
    fn idle_accessors() {
        let s = State::Idle;
        assert!(s.is_idle());
        assert!(!s.is_pending());
        assert_eq!(s.value(), None);
        assert_eq!(s.failure(), None);
    }

    #[test]
    fn pending_accessors() {
        let s = State::Pending;
        assert!(!s.is_idle());
        assert!(s.is_pending());
        assert_eq!(s.value(), None);
        assert_eq!(s.failure(), None);
    }

    #[test]
    fn success_accessors() {
        let s = State::Success(5);
        assert!(!s.is_idle());
        assert!(!s.is_pending());
        assert_eq!(s.value(), Some(&5));
        assert_eq!(s.failure(), None);
    }

    #[test]
    fn failed_accessors() {
        let s = State::Failed("nope".to_string());
        assert!(!s.is_idle());
        assert!(!s.is_pending());
        assert_eq!(s.value(), None);
        assert_eq!(s.failure(), Some(&"nope".to_string()));
    }

    #[test]
    fn signal_is_seeded_idle() {
        let sig = mutation_signal::<i32, String>();
        assert_eq!(sig.get_untracked(), MutationState::Idle);
    }
}
