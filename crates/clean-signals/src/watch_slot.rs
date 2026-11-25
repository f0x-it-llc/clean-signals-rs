//! `WatchSlot` — a holder for at most one live stream watch.
//!
//! A controller often follows one stream at a time whose parameter changes
//! (for example a live feed for the currently selected item). Keeping a
//! [`WatchHandle`] and cancelling it by hand on every change is easy to get
//! wrong; [`ControllerCore::watch_in`](crate::ControllerCore::watch_in) with a
//! `WatchSlot` does it atomically: starting a new watch cancels the previous
//! one. Cancelling or replacing the held watch from inside its own `on_data`
//! stops its delivery immediately, including items its stream already had
//! ready.

use std::sync::Mutex;

use crate::controller::{WatchHandle, lock_recovering};

/// Holds at most one live [`WatchHandle`]. `Default` yields an empty slot.
///
/// The slot's internal lock guards only an `Option` swap; no user code (a use
/// case or an `on_data` callback) ever runs while it is held.
#[derive(Default)]
pub struct WatchSlot {
    pub(crate) held: Mutex<Option<WatchHandle>>,
}

impl WatchSlot {
    /// Creates an empty slot.
    pub fn new() -> Self {
        Self::default()
    }

    /// Cancels and clears the held watch, if any. Idempotent; a no-op when the
    /// slot is empty or its watch already ended.
    ///
    /// Safe to call from inside the held watch's own `on_data`: delivery from
    /// that watch stops immediately, and no further `on_data` fires from it,
    /// including for items its stream already had ready.
    ///
    /// # Races
    ///
    /// [`watch_in`](crate::ControllerCore::watch_in) cancels the held watch,
    /// starts the new one, then stores its handle. On a multi-threaded runtime
    /// a `cancel()` from another thread that lands in that window finds the
    /// slot empty and so does not stop the watch being installed. Likewise, a
    /// `cancel()` from another thread can land just after the held watch's
    /// driver has passed its cancellation check, so that watch may deliver one
    /// more item (see [`WatchHandle::cancel`]). Both are exact on
    /// single-threaded targets, including `wasm32`.
    pub fn cancel(&self) {
        let old = self.take();
        if let Some(handle) = old {
            handle.cancel();
        }
    }

    /// Whether the slot holds a watch that is still running.
    ///
    /// Reports `false` once the held watch's stream has ended naturally (after
    /// the driving task has run to completion and pruned itself), after
    /// [`cancel`](Self::cancel), and as soon as the owning controller is
    /// [`dispose`](crate::ControllerCore::dispose)d (dispose aborts and
    /// prunes every watch synchronously). It reads the controller's watch
    /// registry, so the slot may still physically hold the dead handle in those
    /// cases; calling [`cancel`](Self::cancel) on it is a harmless no-op.
    pub fn is_active(&self) -> bool {
        // Lock order: slot, then watch registry (`is_live` locks the registry
        // while the slot guard is held). Nothing may take them in the reverse
        // order, i.e. never touch a slot while holding the registry lock.
        self.lock().as_ref().is_some_and(WatchHandle::is_live)
    }

    /// Stores `handle`, cancelling whatever it displaces (outside the lock).
    pub(crate) fn replace(&self, handle: WatchHandle) {
        let old = self.lock().replace(handle);
        if let Some(old) = old {
            old.cancel();
        }
    }

    fn take(&self) -> Option<WatchHandle> {
        self.lock().take()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Option<WatchHandle>> {
        lock_recovering(&self.held)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slot_is_send_sync_and_starts_empty() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<WatchSlot>();
        let slot = WatchSlot::new();
        assert!(!slot.is_active());
        slot.cancel();
        slot.cancel();
        assert!(!slot.is_active());
    }
}
