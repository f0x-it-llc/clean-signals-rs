//! `ControllerCore<F>` — the framework's orchestration centerpiece.
//!
//! An app controller (view model) *embeds* a [`ControllerCore`] by composition
//! (there is no base class to extend in Rust) and drives its use cases through
//! [`ControllerCore::run`], [`ControllerCore::run_into`], and
//! [`ControllerCore::watch`], which provide:
//!
//! - ref-counted [`is_loading`](ControllerCore::is_loading) across overlapping
//!   operations (via [`crate::activity::ActivityTracker`]);
//! - a dependency-free [`FailureSink`] of failure events (after retries are
//!   exhausted) for global error handling (snackbars, logging, analytics);
//! - per-call [`RetryPolicy`] retries with only the *final* failure emitted,
//!   and a retry loop that stops as soon as the controller is disposed;
//! - latest-wins loading into one signal across overlapping calls, via
//!   [`ControllerCore::run_latest_into`] and a shared [`LatestGate`];
//! - per-operation, single-flight write state via
//!   [`ControllerCore::run_mutation`] and [`MutationState`];
//! - lifecycle cleanup: everything registered with
//!   [`on_dispose`](ControllerCore::on_dispose) or subscribed with
//!   [`watch`](ControllerCore::watch) is torn down (LIFO) by
//!   [`dispose`](ControllerCore::dispose), and
//!   [`is_disposed`](ControllerCore::is_disposed) lets the embedding controller
//!   guard its own post-`await` signal writes.
//!
//! # Design notes
//!
//! - **`U::Params: Clone`** is required on [`run`](ControllerCore::run) and
//!   [`run_into`](ControllerCore::run_into): the retry loop re-invokes the use
//!   case with the same params, and the first call moves them by value, so a
//!   retry needs its own copy. [`crate::use_case::NoParams`] is `Copy`, so the
//!   common case is free — the bound is a mechanical consequence of retries.
//! - **No `auto_effect`.** Per `research/SPIKE_NOTES.md` Q4, `Effect::new`
//!   forces the `effects` feature + a `LocalSet` on every consumer/test. Core
//!   library code therefore uses [`Memo`] + explicit methods only; any
//!   render-glue effect belongs in the `clean-signals-leptos` crate (task 07),
//!   keeping controllers fully testable without the `effects` feature.
//! - **`on_dispose` after `dispose` runs the callback immediately** (see that
//!   method's docs): running it immediately is strictly safer than silently
//!   dropping it, since the resource still gets cleaned up rather than leaked.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};

use any_spawner::Executor;
use futures::future::{AbortHandle, Abortable};
use futures::stream::StreamExt;
use reactive_graph::computed::Memo;
use reactive_graph::owner::Owner;
use reactive_graph::signal::RwSignal;
use reactive_graph::traits::{GetUntracked, Set, Update};

use crate::activity::ActivityTracker;
use crate::async_state::{AsyncState, to_reloading};
use crate::failure::Failure;
use crate::latest::LatestGate;
use crate::mutation::MutationState;
use crate::retry::RetryPolicy;
use crate::use_case::{StreamUseCase, UseCase};
use crate::watch_slot::WatchSlot;

/// A single failure listener. Stored behind an [`Arc`] (not [`Box`]) so
/// [`FailureSink::emit`] can cheaply clone the live set out from under the lock
/// and invoke listeners with no lock held (see [`FailureSink`]'s re-entrancy
/// docs).
type Listener<F> = Arc<dyn Fn(&F) + Send + Sync>;

/// Shared, id-keyed list of a [`FailureSink`]'s listeners.
type Listeners<F> = Arc<Mutex<Vec<(u64, Listener<F>)>>>;

/// The id-keyed registry of live [`ControllerCore::watch`] subscriptions.
///
/// Each entry pairs a monotonic id with the watch's [`AbortHandle`]. Entries
/// are pruned when a watch's stream completes, when it is aborted, or when its
/// [`WatchHandle::cancel`] is called, so a long-lived controller re-watched many
/// times never accumulates dead handles.
type WatchList = Vec<(u64, AbortHandle)>;

/// Locks `m`, recovering the inner guard if the mutex was poisoned.
///
/// Every mutex in this module guards a short, panic-safe critical section (a
/// `Vec` push/retain/drain/snapshot) and no listener or user code runs while a
/// lock is held, so a poisoning panic never leaves a torn invariant behind.
/// Recovering keeps the sink and watch registry fully usable after such a panic
/// instead of cascading `PoisonError` unwraps through the framework.
pub(crate) fn lock_recovering<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Upgrades `registry` and removes the watch entry keyed by `id`.
///
/// Shared by [`WatchHandle::cancel`] and [`RemoveOnDrop::drop`] — the two places
/// a watch prunes itself. A dead `Weak` (the owning controller already dropped,
/// or an inert disposed-controller handle) upgrades to `None` and prunes
/// nothing.
fn prune_watch(registry: &Weak<Mutex<WatchList>>, id: u64) {
    if let Some(registry) = registry.upgrade() {
        lock_recovering(&registry).retain(|(entry_id, _)| *entry_id != id);
    }
}

/// Per-call knobs for [`ControllerCore::run`] / [`ControllerCore::run_into`].
///
/// `Default` is `{ retry: RetryPolicy::none(), track_activity: true,
/// emit_failure: true }` — a single-attempt call that counts towards
/// `is_loading` and emits its failure (if any) on the sink.
pub struct RunOptions<F> {
    /// Retry behavior for this call. Defaults to [`RetryPolicy::none`].
    pub retry: RetryPolicy<F>,
    /// Whether this call counts towards [`ControllerCore::is_loading`].
    /// Disable for background work that should not show a spinner.
    pub track_activity: bool,
    /// Whether the *final* failure (after retries) is emitted on the
    /// [`FailureSink`]. Disable when handling the failure locally.
    pub emit_failure: bool,
}

impl<F> Default for RunOptions<F> {
    fn default() -> Self {
        Self {
            retry: RetryPolicy::none(),
            track_activity: true,
            emit_failure: true,
        }
    }
}

/// A dependency-free registry of failure listeners with RAII unsubscription.
///
/// Listeners are invoked synchronously, in subscription order, each time
/// [`emit`](FailureSink::emit) is called. Cheap to [`Clone`] — all clones
/// share the same listener list and id counter.
///
/// # Re-entrancy and panics
///
/// [`emit`](FailureSink::emit) snapshots the current listeners under its lock
/// and then invokes them with **no lock held**. Consequences:
///
/// - A listener may safely [`subscribe`](FailureSink::subscribe) to or drop a
///   [`Subscription`] of the *same* sink from within its own body — this no
///   longer deadlocks.
/// - Unsubscribing mid-`emit` does *not* retroactively cancel the in-flight
///   pass: a listener removed during an `emit` still fires once for that
///   emission (the snapshot was already taken); only *subsequent* emits skip
///   it. Likewise a listener subscribed mid-`emit` first fires on the next
///   emission.
/// - A panicking listener is **isolated**: each listener is invoked inside
///   [`std::panic::catch_unwind`], so one bad listener neither skips the
///   remaining listeners in the same `emit` nor aborts the driver task that
///   emitted the failure, and never poisons the sink's internal lock — later
///   `subscribe`/`emit`/unsubscribe calls keep working. The panic is swallowed
///   (the default panic hook still prints it); nothing is re-raised out of
///   `emit`. **Caveat:** on `wasm32`, where a panic aborts rather than unwinds,
///   `catch_unwind` cannot intercept it, so a panicking listener there still
///   tears down the whole task.
pub struct FailureSink<F> {
    listeners: Listeners<F>,
    next_id: Arc<AtomicU64>,
}

impl<F: 'static> FailureSink<F> {
    /// Creates an empty sink with no listeners.
    pub fn new() -> Self {
        Self {
            listeners: Arc::new(Mutex::new(Vec::new())),
            next_id: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Registers `f` to be called on every subsequent [`emit`](Self::emit).
    ///
    /// Returns a [`Subscription`] whose `Drop` unsubscribes the listener. Keep
    /// the guard alive for as long as the listener should fire; call
    /// [`Subscription::forget`] to leak it (fire until the sink is dropped).
    pub fn subscribe(&self, f: impl Fn(&F) + Send + Sync + 'static) -> Subscription {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        lock_recovering(&self.listeners).push((id, Arc::new(f)));

        // Type-erase removal so `Subscription` need not be generic over `F`.
        let listeners = Arc::downgrade(&self.listeners);
        Subscription {
            remove: Some(Box::new(move || {
                if let Some(listeners) = listeners.upgrade() {
                    lock_recovering(&listeners).retain(|(lid, _)| *lid != id);
                }
            })),
        }
    }

    /// Invokes every subscribed listener with `failure`, synchronously and in
    /// subscription order. A no-op when there are no listeners.
    ///
    /// Listeners are snapshotted under the lock and invoked with **no lock
    /// held**, so a panicking or re-entrant listener can neither poison nor
    /// deadlock the sink. Each listener is additionally wrapped in
    /// [`std::panic::catch_unwind`], so a panic in one listener does not skip
    /// the rest of this emission (see the caveat about `wasm32` in the
    /// [type docs](FailureSink#re-entrancy-and-panics)). See those docs for the
    /// exact mid-`emit` subscribe/unsubscribe semantics.
    pub fn emit(&self, failure: &F) {
        let snapshot: Vec<Listener<F>> = lock_recovering(&self.listeners)
            .iter()
            .map(|(_, listener)| Arc::clone(listener))
            .collect();
        for listener in &snapshot {
            // Isolate each listener: a panic in one must not skip the remaining
            // listeners nor abort the driver task that called `emit`. The panic
            // is swallowed here (the process-wide panic hook still logs it); we
            // deliberately re-raise nothing. On `wasm32` panics abort rather
            // than unwind, so this guard is ineffective there — see type docs.
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| listener(failure)));
        }
    }
}

impl<F: 'static> Default for FailureSink<F> {
    fn default() -> Self {
        Self::new()
    }
}

impl<F> Clone for FailureSink<F> {
    fn clone(&self) -> Self {
        Self {
            listeners: Arc::clone(&self.listeners),
            next_id: Arc::clone(&self.next_id),
        }
    }
}

/// RAII handle for a [`FailureSink`] listener. Dropping it unsubscribes the
/// listener; [`forget`](Self::forget) detaches it so the listener fires for the
/// lifetime of the sink.
#[must_use = "dropping the Subscription immediately unsubscribes the listener; \
              hold it or call `.forget()`"]
pub struct Subscription {
    remove: Option<Box<dyn FnOnce() + Send + Sync>>,
}

impl Subscription {
    /// Detaches this guard from the listener: the listener keeps firing (until
    /// the sink itself is dropped) and dropping the returned unit has no
    /// effect. Fire-and-forget subscriptions.
    pub fn forget(mut self) {
        self.remove = None;
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        if let Some(remove) = self.remove.take() {
            remove();
        }
    }
}

/// Handle to a running [`ControllerCore::watch`] subscription.
///
/// Dropping the handle does **not** cancel the watch (callers routinely ignore
/// the returned handle); the watch runs until the controller is
/// [`dispose`](ControllerCore::dispose)d or [`cancel`](Self::cancel) is called
/// explicitly.
pub struct WatchHandle {
    abort: AbortHandle,
    /// Set by [`cancel`](Self::cancel) and read by the driver before every
    /// delivery. [`AbortHandle::abort`] is only observed when the driving task
    /// is next polled, so without this flag a cancel issued from inside
    /// `on_data` would let the driver keep delivering items its stream already
    /// had ready within the same poll.
    cancelled: Arc<AtomicBool>,
    /// Back-reference to the owning controller's watch registry, so `cancel`
    /// can prune this watch's entry synchronously. `Weak` avoids keeping the
    /// controller alive; a disposed-controller (inert) handle holds an empty
    /// `Weak` and prunes nothing.
    registry: Weak<Mutex<WatchList>>,
    /// This watch's registry id (see [`WatchList`]).
    id: u64,
}

impl WatchHandle {
    /// Cancels just this watch immediately and prunes its registry entry
    /// synchronously. Idempotent.
    ///
    /// The driver checks for cancellation before every delivery, and its task
    /// is aborted at the next poll. So a `cancel` made from inside this
    /// watch's own `on_data` stops delivery immediately, even when its stream
    /// already has further items ready.
    ///
    /// # Races
    ///
    /// On a multi-threaded runtime, a `cancel` from another thread can land
    /// just after the driver has passed its check, so one more item may be
    /// delivered after `cancel` returns. On single-threaded targets
    /// (including `wasm32`), and for a cancel made from inside `on_data`, no
    /// `on_data` fires after `cancel` returns.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        self.abort.abort();
        prune_watch(&self.registry, self.id);
    }

    /// Whether this watch's registry entry is still present, i.e. the watch
    /// has not completed, been cancelled, or been aborted by `dispose`, and
    /// its controller is still alive. An inert handle (from a disposed
    /// controller) is never live.
    pub(crate) fn is_live(&self) -> bool {
        self.registry.upgrade().is_some_and(|registry| {
            lock_recovering(&registry)
                .iter()
                .any(|(entry_id, _)| *entry_id == self.id)
        })
    }
}

/// RAII guard that prunes a watch's registry entry when the guard is dropped.
///
/// The guard lives inside the driver's async frame, so it is dropped exactly
/// when that future is:
///
/// - **normal completion** — the stream ends and the async frame returns
///   (scope exit), dropping the guard along with it;
/// - **abort** — whenever the executor drops the aborted task,
///   [`futures::future::Abortable`] drops the wrapped future in place, taking
///   the guard's frame with it. This path is *redundant* with the proactive
///   prune [`WatchHandle::cancel`] (and [`ControllerCore::dispose`]) already
///   performs — both are idempotent, so pruning twice is harmless.
struct RemoveOnDrop {
    registry: Weak<Mutex<WatchList>>,
    id: u64,
}

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        prune_watch(&self.registry, self.id);
    }
}

/// The orchestration core an app controller embeds by composition.
///
/// Generic over the app's failure type `F`. See the module docs for the full
/// contract and its design notes.
pub struct ControllerCore<F: Failure + Clone> {
    /// Owns the activity signals so `dispose` can release them.
    owner: Owner,
    activity: ActivityTracker,
    failures: FailureSink<F>,
    cleanups: Mutex<Vec<Box<dyn FnOnce() + Send>>>,
    /// Id-keyed registry of live watches, shared (`Arc`) so driver tasks and
    /// [`WatchHandle`]s can prune their own entries via a [`Weak`] back-ref.
    watches: Arc<Mutex<WatchList>>,
    /// Monotonic id source for watch registry entries.
    next_watch_id: AtomicU64,
    disposed: Arc<AtomicBool>,
}

impl<F: Failure + Clone> ControllerCore<F> {
    /// Creates a fresh controller core: not loading, no listeners, not
    /// disposed.
    pub fn new() -> Self {
        let owner = Owner::new();
        // Create the activity signals under this controller's `Owner` so
        // `dispose` (which calls `owner.cleanup()`) releases them rather than
        // leaking arena slots (SPIKE_NOTES Q1/Q2).
        let activity = owner.with(ActivityTracker::new);
        Self {
            owner,
            activity,
            failures: FailureSink::new(),
            cleanups: Mutex::new(Vec::new()),
            watches: Arc::new(Mutex::new(Vec::new())),
            next_watch_id: AtomicU64::new(0),
            disposed: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Executes `uc` with `params`, applying `opts` (retry / activity /
    /// failure-emission), returning the use case's `Result`.
    ///
    /// While running, [`is_loading`](Self::is_loading) is `true` (across retry
    /// waits too) unless `opts.track_activity` is `false`. On a retryable
    /// failure (per `opts.retry`), the call is re-attempted up to
    /// `opts.retry.max_attempts` *total* attempts with backoff. Only the final
    /// failure is emitted on the [`FailureSink`] (never intermediate ones), and
    /// only when `opts.emit_failure` is `true` and the controller is not
    /// disposed.
    ///
    /// # Dispose stops the retry loop
    ///
    /// After every failed attempt the loop checks
    /// [`is_disposed`](Self::is_disposed) first: if the controller has been
    /// disposed, that attempt's `Err` is returned immediately — no backoff
    /// sleep, no further attempt, and nothing emitted on the [`FailureSink`].
    /// The flag is checked again after each backoff sleep, before the next
    /// attempt, so a `dispose()` that lands during a retry wait also ends the
    /// loop with the last failure. An attempt that is already executing when
    /// `dispose()` lands is not cancelled; it runs to completion, and on
    /// success its value is returned as usual. A live controller's behaviour
    /// is unaffected.
    ///
    /// # Dispose race (narrow, accepted)
    ///
    /// Every `is_disposed()` check above is an unsynchronized read, not a
    /// lock: a `dispose()` on another thread that lands *between* the final
    /// check and the `emit` can still deliver one final failure to listeners
    /// that were live when the check ran, and one that lands between the
    /// post-sleep check and the next `execute` lets that one attempt start.
    /// This is a deliberately accepted limitation — the hot path takes no lock
    /// to coordinate with disposal. Signal writes never race this way: every
    /// `run_into` write to the caller's signal goes through `try_*`, so a
    /// post-dispose write is an inert no-op regardless of ordering.
    pub async fn run<U>(
        &self,
        uc: &U,
        params: U::Params,
        opts: RunOptions<F>,
    ) -> Result<U::Output, F>
    where
        U: UseCase<Failure = F>,
        U::Params: Clone,
    {
        // Begin activity once around the whole loop (retries included), so
        // `is_loading` stays true across retry waits. Held until `run` returns.
        let _guard = if opts.track_activity {
            Some(self.activity.begin())
        } else {
            None
        };

        let mut attempt: u32 = 1;
        loop {
            match uc.execute(params.clone()).await {
                Ok(value) => return Ok(value),
                Err(failure) => {
                    // A disposed controller neither waits, retries nor emits.
                    if self.is_disposed() {
                        return Err(failure);
                    }
                    if attempt < opts.retry.max_attempts && opts.retry.should_retry(&failure) {
                        crate::time::sleep(opts.retry.delay_for(attempt)).await;
                        // Disposed during the backoff wait: stop before the
                        // next attempt.
                        if self.is_disposed() {
                            return Err(failure);
                        }
                        attempt += 1;
                        continue;
                    }
                    if opts.emit_failure && !self.is_disposed() {
                        self.failures.emit(&failure);
                    }
                    return Err(failure);
                }
            }
        }
    }

    /// Like [`run`](Self::run), but additionally drives `into` through the
    /// operation's lifecycle:
    ///
    /// - before running: [`AsyncState::Reloading`] if `into` already holds a
    ///   value (existing content stays visible during the refresh), otherwise
    ///   [`AsyncState::Loading`];
    /// - after running: [`AsyncState::Data`] on success, or
    ///   [`AsyncState::Error`] carrying the previous value as `stale` on
    ///   failure.
    ///
    /// Every write to `into` goes through `try_*` and is additionally gated on
    /// `!is_disposed()`, so a controller disposed while an `await` is in flight
    /// never mutates the (possibly still-live, caller-owned) signal.
    pub async fn run_into<U>(
        &self,
        uc: &U,
        params: U::Params,
        into: RwSignal<AsyncState<U::Output, F>>,
        opts: RunOptions<F>,
    ) -> Result<U::Output, F>
    where
        U: UseCase<Failure = F>,
        U::Params: Clone,
        U::Output: Clone + Send + Sync + 'static,
    {
        let prev_value = self.enter_loading(into);
        let result = self.run(uc, params, opts).await;
        if !self.is_disposed() {
            settle(into, &result, prev_value);
        }
        result
    }

    /// Like [`run_into`](Self::run_into), but latest-wins across overlapping
    /// calls that share `gate`: only the most recently started call may write
    /// its outcome into `into`.
    ///
    /// When several loads target the same signal and can overlap (a query
    /// re-issued before the previous one returned, a refresh racing another
    /// refresh), they may complete out of order. Routing all of them through
    /// this method with one shared [`LatestGate`] guarantees the signal ends
    /// at the result of the call that was started last, no matter which
    /// finishes last.
    ///
    /// Each call:
    ///
    /// 1. takes a ticket from `gate` (making every earlier call's ticket
    ///    stale), then flips `into` to [`AsyncState::Reloading`] /
    ///    [`AsyncState::Loading`] exactly as `run_into` does;
    /// 2. runs `uc` through [`run`](Self::run) — activity tracking and retry
    ///    (including the dispose-aware retry loop) behave exactly as there —
    ///    with failure emission suppressed internally;
    /// 3. when the use case finishes, if its ticket is still current and the
    ///    controller is not disposed, writes [`AsyncState::Data`] or
    ///    [`AsyncState::Error`] (carrying the pre-call value as `stale`)
    ///    exactly as `run_into` does, and on failure emits it on the
    ///    [`FailureSink`] only if `opts.emit_failure` is `true`;
    /// 4. if the ticket is stale — a newer call started, or
    ///    [`LatestGate::invalidate`] was called — writes nothing to `into`
    ///    and emits nothing.
    ///
    /// In every case the use case's own `Result` is returned to the caller,
    /// so a superseded call can still be observed directly.
    ///
    /// Unlike `run_into`, where the final failure is emitted before `into` is
    /// written, here `into` is written first and the failure emitted after.
    ///
    /// # A signal nothing settles
    ///
    /// Only the newest call writes the outcome. After
    /// [`LatestGate::invalidate`], or when the newest call's future is dropped
    /// before it finishes (a timeout, `select!`, an aborted task), nothing will
    /// settle `into`: it stays at [`AsyncState::Loading`] /
    /// [`AsyncState::Reloading`] until the caller writes a state itself or
    /// starts another call through the gate.
    ///
    /// # Superseded calls still run
    ///
    /// Supersession does not cancel anything. A superseded call still runs to
    /// completion — including its retries and backoff waits — because its
    /// ticket is checked only when it finishes; only its write and emission
    /// are suppressed. Drop the call's future to stop it early.
    ///
    /// # Races (narrow, accepted)
    ///
    /// The ticket check and the following write are not one atomic step. On a
    /// multi-threaded runtime, a newer call that both starts *and* completes
    /// between an older call's successful ticket check and its write can be
    /// overwritten by that older result. On single-threaded targets (including
    /// `wasm32`) no other call can run in that window, so the guarantee is
    /// exact. The dispose gate on emission has the same narrow race described
    /// on [`run`](Self::run).
    pub async fn run_latest_into<U>(
        &self,
        uc: &U,
        params: U::Params,
        into: RwSignal<AsyncState<U::Output, F>>,
        gate: &LatestGate,
        opts: RunOptions<F>,
    ) -> Result<U::Output, F>
    where
        U: UseCase<Failure = F>,
        U::Params: Clone,
        U::Output: Clone + Send + Sync + 'static,
    {
        let ticket = gate.begin();
        let prev_value = self.enter_loading(into);

        // Emission is decided here, after the ticket check, so a superseded
        // call never reaches the sink.
        let emit_failure = opts.emit_failure;
        let opts = RunOptions {
            emit_failure: false,
            ..opts
        };
        let result = self.run(uc, params, opts).await;

        if ticket.is_current() && !self.is_disposed() {
            settle(into, &result, prev_value);
            if let (Err(failure), true) = (&result, emit_failure) {
                self.failures.emit(failure);
            }
        }
        result
    }

    /// Runs a write through `uc`, tracking its lifecycle in `into` and
    /// refusing to start a second one while the first is still in flight.
    ///
    /// - If `into` is currently [`MutationState::Pending`], returns `None`
    ///   immediately: the use case is not executed and nothing is written.
    /// - Otherwise sets `Pending`, runs `uc` through [`run`](Self::run) —
    ///   so retry, activity tracking and failure emission behave exactly as
    ///   configured by `opts` — then sets [`MutationState::Success`] or
    ///   [`MutationState::Failed`] and returns `Some(result)`.
    ///
    /// `Success` and `Failed` are not locks: a later call starts again.
    ///
    /// `None` means the call was **refused** because a mutation was already
    /// pending on `into`: the use case did not run and the write was not
    /// sent. It must not be treated as success.
    ///
    /// A refused call (`None`) does not notify subscribers of `into`: the
    /// check-and-set is a single atomic update that only marks the signal
    /// changed when it actually writes `Pending`.
    ///
    /// Every write to `into` goes through `try_*` and is skipped once the
    /// controller is disposed, so a controller disposed mid-flight leaves
    /// the (possibly still-live, caller-owned) signal untouched. On a
    /// disposed controller the use case still runs and its result is
    /// returned, as with [`run_into`](Self::run_into).
    ///
    /// # Retries re-send the write
    ///
    /// A retry policy in `opts.retry` re-executes `uc`, which sends the write
    /// again. A failure such as a timeout can be reported after the write was
    /// already applied, so a retry may apply it twice. Configure a retry
    /// policy only for idempotent writes.
    ///
    /// # Cancellation
    ///
    /// If the future returned by this call ends without settling after it
    /// has set `Pending` — it is dropped because the caller wrapped it in a
    /// timeout or `select!` or its task was aborted, or the use case panicked
    /// on a target that unwinds — `into` is reset from `Pending` to
    /// [`MutationState::Idle`], so later calls are not refused forever. The
    /// reset happens only when the controller is not disposed, goes through
    /// `try_*` (a disposed signal is left alone), and never overwrites a
    /// settled `Success` or `Failed`. A refused call never resets anything.
    /// `Idle` after a cancellation does not mean the write did not happen:
    /// the use case may already have applied it.
    ///
    /// Write the mutation signal only through `run_mutation`. The reset
    /// replaces whatever `Pending` it finds, so if other code writes `into`
    /// while a call is in flight (for example sets it back to `Idle`), a
    /// later call can set `Pending` again, and dropping the earlier call
    /// would then reset the later call's `Pending`.
    ///
    /// # Dispose
    ///
    /// - A dispose that lands while the mutation is in flight leaves `into`
    ///   at `Pending`, because no write follows a dispose — neither the
    ///   completion write nor the cancellation reset. A mutation signal
    ///   therefore belongs to the controller that runs it and should not be
    ///   reused by another controller.
    /// - On a disposed controller a `Pending` left from before the dispose is
    ///   still honoured: the call returns `None` without running. Calls made
    ///   after the dispose are not serialised, though — they never write
    ///   `Pending`, so several of them can run at the same time.
    /// - If the signal itself has been disposed, single-flight cannot apply:
    ///   the use case runs and its result is returned.
    /// - The disposed check and the `Pending` write are two steps, so on a
    ///   multi-threaded runtime a dispose landing between them can leave
    ///   `Pending` written. On single-threaded targets (including `wasm32`)
    ///   no dispose can run in that window, so the behaviour is exact. The
    ///   dispose gate on the completion write has the same narrow race
    ///   described on [`run`](Self::run).
    pub async fn run_mutation<U>(
        &self,
        uc: &U,
        params: U::Params,
        into: RwSignal<MutationState<U::Output, F>>,
        opts: RunOptions<F>,
    ) -> Option<Result<U::Output, F>>
    where
        U: UseCase<Failure = F>,
        U::Params: Clone,
        U::Output: Clone + Send + Sync + 'static,
    {
        // Armed only once this call has itself written `Pending`; a refused
        // call returns before one exists, so it can never reset anything.
        let mut reset_guard = None;
        if !self.is_disposed() {
            // Check-and-set in one update so two callers cannot both pass.
            // The conditional-notify form keeps a refused call silent.
            let started = into.try_maybe_update(|state| {
                if state.is_pending() {
                    (false, false)
                } else {
                    *state = MutationState::Pending;
                    (true, true)
                }
            });
            match started {
                Some(false) => return None,
                Some(true) => reset_guard = Some(ResetPendingOnDrop::arm(into, &self.disposed)),
                // The signal is disposed: nothing was written, nothing to reset.
                None => {}
            }
        } else if into.try_get_untracked().is_some_and(|s| s.is_pending()) {
            // Disposed: never write. A `Pending` left from before the dispose
            // is still honoured, but calls made after it are not serialised.
            return None;
        }

        let result = self.run(uc, params, opts).await;
        if !self.is_disposed() {
            into.try_set(match &result {
                Ok(value) => MutationState::Success(value.clone()),
                Err(failure) => MutationState::Failed(failure.clone()),
            });
        }
        // Settled (or, on a controller disposed mid-flight, deliberately left
        // `Pending`): the guard must not touch the signal any more.
        if let Some(guard) = reset_guard {
            guard.disarm();
        }
        Some(result)
    }

    /// The pre-run half of [`run_into`](Self::run_into) /
    /// [`run_latest_into`](Self::run_latest_into): snapshots the value `into`
    /// currently holds (to carry as `stale` on failure), then flips `into` to
    /// the reloading/loading state. Both steps are skipped once disposed.
    fn enter_loading<T>(&self, into: RwSignal<AsyncState<T, F>>) -> Option<T>
    where
        T: Clone + Send + Sync + 'static,
    {
        if self.is_disposed() {
            return None;
        }
        let prev_value = into
            .try_get_untracked()
            .and_then(|state| state.value().cloned());
        if !self.is_disposed() {
            into.try_update(|state| *state = to_reloading(state));
        }
        prev_value
    }

    /// Subscribes to the stream `uc` produces for `params`, forwarding each
    /// `Ok(value)` to `on_data` and each `Err(failure)` to the
    /// [`FailureSink`]. The driving task is spawned via
    /// [`any_spawner::Executor::spawn_local`] (per SPIKE_NOTES Q5) and is
    /// aborted immediately by [`dispose`](Self::dispose) — no `on_data` fires
    /// after disposal.
    ///
    /// The watch registers itself in an id-keyed registry and removes its own
    /// entry when its stream completes, when it is aborted, or when
    /// [`WatchHandle::cancel`] is called — so a long-lived controller that is
    /// re-watched many times never accumulates dead handles.
    ///
    /// Registration is performed under the same lock [`dispose`](Self::dispose)
    /// takes, so a `watch` racing a concurrent `dispose` is strictly ordered:
    /// either it registers in time to be aborted by that `dispose`, or it
    /// observes the controller already disposed and returns an **inert**
    /// [`WatchHandle`] without spawning a driver — the stream is never polled
    /// and no `on_data` ever fires. (The stream value is still *constructed* via
    /// `uc.execute`, but constructing it is side-effect-free; only polling
    /// drives it.)
    ///
    /// The returned [`WatchHandle`] can cancel this single watch early; dropping
    /// it does not. Before every delivery the driver checks whether the
    /// controller was disposed or this watch was cancelled, so a cancel (or a
    /// dispose) issued from inside `on_data` stops delivery immediately — no
    /// further `on_data` call and no further failure emitted — even for items
    /// the stream already had ready. No lock is held while `on_data` runs. A
    /// cancel from another thread on a multi-threaded runtime can still let
    /// one more item through (see the races note on [`WatchHandle::cancel`]).
    pub fn watch<S>(
        &self,
        uc: &S,
        params: S::Params,
        on_data: impl Fn(S::Output) + 'static,
    ) -> WatchHandle
    where
        S: StreamUseCase<Failure = F>,
        S::Output: 'static,
    {
        let mut stream = uc.execute(params);
        let failures = self.failures.clone();
        let disposed = Arc::clone(&self.disposed);
        let cancelled = Arc::new(AtomicBool::new(false));

        let (abort_handle, abort_reg) = AbortHandle::new_pair();

        // Register (or refuse, if disposed) under the watches lock so this call
        // is strictly ordered against `dispose`'s flag-flip + drain. Only the
        // `is_disposed` read, id allocation and push happen under the lock — no
        // user code (`uc.execute`, `on_data`, the spawn) runs while it is held.
        let id = {
            let mut watches = lock_recovering(&self.watches);
            if self.is_disposed() {
                // Already disposed: never spawn a driver. Return an inert handle
                // (already aborted, holds no registry entry) whose `cancel` is a
                // no-op.
                abort_handle.abort();
                cancelled.store(true, Ordering::SeqCst);
                return WatchHandle {
                    abort: abort_handle,
                    cancelled,
                    registry: Weak::new(),
                    id: 0,
                };
            }
            let id = self.next_watch_id.fetch_add(1, Ordering::SeqCst);
            watches.push((id, abort_handle.clone()));
            id
        };

        let driver = {
            let registry = Arc::downgrade(&self.watches);
            let cancelled = Arc::clone(&cancelled);
            async move {
                // Prune this watch's registry entry on normal completion or
                // abort (the guard is dropped in both cases).
                let _guard = RemoveOnDrop { registry, id };
                while let Some(item) = stream.next().await {
                    // Checked before every delivery, with no lock held. The
                    // abort only takes effect at the next poll, and a stream
                    // with items already ready yields them all within one
                    // poll, so a cancel (or `watch_in` replacement) issued
                    // from inside `on_data` is observed here.
                    if disposed.load(Ordering::SeqCst) || cancelled.load(Ordering::SeqCst) {
                        break;
                    }
                    match item {
                        Ok(value) => on_data(value),
                        Err(failure) => failures.emit(&failure),
                    }
                }
            }
        };
        let driver = Abortable::new(driver, abort_reg);
        Executor::spawn_local(async move {
            let _ = driver.await;
        });

        WatchHandle {
            abort: abort_handle,
            cancelled,
            registry: Arc::downgrade(&self.watches),
            id,
        }
    }

    /// Like [`watch`](Self::watch), but the subscription lives in `slot`,
    /// which holds at most one live watch.
    ///
    /// Any watch the slot already holds is cancelled first (its entry is pruned
    /// synchronously and, except for the race noted below, no further
    /// `on_data` fires from it), then a new watch
    /// is started and stored in the slot. Safe when the previous watch already
    /// finished or was aborted by [`dispose`](Self::dispose): cancelling a
    /// dead watch is a no-op. The slot's internal lock is never held while
    /// `uc.execute` or any user code runs.
    ///
    /// On a disposed controller this behaves like `watch` (inert: nothing is
    /// spawned or delivered) and leaves the slot empty. Concurrent `watch_in`
    /// calls on one slot each cancel whatever they displace, so at most one of
    /// them stays live.
    ///
    /// # Cancelling from inside `on_data`
    ///
    /// A watch may cancel or replace itself from its own `on_data`, by calling
    /// [`WatchSlot::cancel`] or `watch_in` on the same slot. Delivery from the
    /// cancelled watch stops immediately: no further `on_data` fires from it,
    /// including for items its stream already had ready. A replacement watch
    /// started this way delivers its own items as usual.
    ///
    /// # Races
    ///
    /// `watch_in` cancels the held watch, starts the new one, then stores its
    /// handle. On a multi-threaded runtime a [`WatchSlot::cancel`] from another
    /// thread that lands in that window finds the slot empty and so does not
    /// stop the watch being installed. Likewise, when the displaced watch's
    /// driver runs on another thread, it may already have passed its
    /// cancellation check and deliver one more item (see
    /// [`WatchHandle::cancel`]). Both are exact on single-threaded targets,
    /// including `wasm32`.
    pub fn watch_in<S>(
        &self,
        slot: &WatchSlot,
        uc: &S,
        params: S::Params,
        on_data: impl Fn(S::Output) + 'static,
    ) where
        S: StreamUseCase<Failure = F>,
        S::Output: 'static,
    {
        slot.cancel();
        let handle = self.watch(uc, params, on_data);
        if !handle.is_live() {
            // Disposed controller (inert handle): keep the slot empty.
            return;
        }
        slot.replace(handle);
    }

    /// Registers `cleanup` to run when the controller is
    /// [`dispose`](Self::dispose)d. Cleanups run in **reverse** registration
    /// order (LIFO).
    ///
    /// If the controller is already disposed, `cleanup` runs **immediately** —
    /// registering a teardown against an already-torn-down controller still
    /// releases the resource rather than silently dropping it (see module docs).
    pub fn on_dispose(&self, cleanup: impl FnOnce() + Send + 'static) {
        if self.is_disposed() {
            cleanup();
        } else {
            lock_recovering(&self.cleanups).push(Box::new(cleanup));
        }
    }

    /// Whether [`dispose`](Self::dispose) has run. Use this to guard the
    /// embedding controller's own post-`await` signal writes.
    pub fn is_disposed(&self) -> bool {
        self.disposed.load(Ordering::SeqCst)
    }

    /// Reactive handle: `true` while at least one activity-tracked operation is
    /// in flight.
    pub fn is_loading(&self) -> Memo<bool> {
        self.activity.is_loading()
    }

    /// The controller's failure event sink. Subscribe near the feature's UI
    /// root to surface failures.
    pub fn failures(&self) -> &FailureSink<F> {
        &self.failures
    }

    /// Releases everything the controller owns. Idempotent (safe to call more
    /// than once).
    ///
    /// Aborts all [`watch`](Self::watch) subscriptions immediately, marks the
    /// activity tracker disposed, runs registered cleanups **LIFO**, and
    /// releases the owned activity signals.
    ///
    /// The `disposed` flag is flipped **while holding the same lock**
    /// [`watch`](Self::watch) takes to register, then all live watches are
    /// drained and aborted under that lock. This makes `watch`/`dispose` races
    /// (the type is `Send + Sync` for app-scoped `provide_controller` use)
    /// strictly ordered — a concurrent `watch` either registers in time to be
    /// aborted here or observes `disposed` and never spawns, so no watch can
    /// leak past disposal. User cleanups run *after* the lock is released, since
    /// they may call back into the controller.
    pub fn dispose(&self) {
        // Flip `disposed` and drain+abort watches under the watches lock, so a
        // concurrent `watch` cannot interleave its register between the two.
        {
            let mut watches = lock_recovering(&self.watches);
            if self.disposed.swap(true, Ordering::SeqCst) {
                return; // already disposed
            }
            for (_, handle) in watches.drain(..) {
                handle.abort();
            }
        }

        // Suppress any in-flight activity guard decrements.
        self.activity.dispose();

        // Run cleanups in reverse registration order.
        let mut cleanups = std::mem::take(&mut *lock_recovering(&self.cleanups));
        while let Some(cleanup) = cleanups.pop() {
            cleanup();
        }

        // Release the activity signals owned by this controller.
        self.owner.cleanup();
    }
}

/// The post-run half of [`ControllerCore::run_into`] /
/// [`ControllerCore::run_latest_into`]: writes `Data` on success or
/// `Error { stale: prev_value }` on failure into `into`, via `try_set` so a
/// disposed signal is an inert no-op. Callers gate it on liveness (and, for
/// `run_latest_into`, on the ticket).
fn settle<T, F>(into: RwSignal<AsyncState<T, F>>, result: &Result<T, F>, prev_value: Option<T>)
where
    T: Clone + Send + Sync + 'static,
    F: Failure + Clone,
{
    let next = match result {
        Ok(value) => AsyncState::Data(value.clone()),
        Err(failure) => AsyncState::Error {
            failure: failure.clone(),
            stale: prev_value,
        },
    };
    into.try_set(next);
}

/// RAII guard that makes [`ControllerCore::run_mutation`] cancel-safe.
///
/// Armed only after the call has itself written [`MutationState::Pending`].
/// If the call's future then ends without settling — it is dropped mid-flight,
/// or the use case panics on a target that unwinds — the guard's `Drop`
/// resets `into` to [`MutationState::Idle`], so the signal does not stay
/// `Pending` and refuse every later call. The completion path
/// [`disarm`](Self::disarm)s it once the outcome has been handled.
///
/// Per the `try_*` rule for framework writes, the reset is skipped entirely
/// once the owning controller is disposed (preserving the
/// Pending-after-dispose contract), goes through `try_maybe_update` so a
/// disposed signal is an inert no-op, only replaces a state that is still
/// `Pending`, and holds no controller lock while it writes.
struct ResetPendingOnDrop<'a, T, F>
where
    T: Send + Sync + 'static,
    F: Send + Sync + 'static,
{
    into: RwSignal<MutationState<T, F>>,
    disposed: &'a AtomicBool,
    armed: bool,
}

impl<'a, T, F> ResetPendingOnDrop<'a, T, F>
where
    T: Send + Sync + 'static,
    F: Send + Sync + 'static,
{
    /// Arms a guard for a call that has just written `Pending` into `into`.
    fn arm(into: RwSignal<MutationState<T, F>>, disposed: &'a AtomicBool) -> Self {
        Self {
            into,
            disposed,
            armed: true,
        }
    }

    /// Consumes the guard without touching the signal.
    fn disarm(mut self) {
        self.armed = false;
    }
}

impl<T, F> Drop for ResetPendingOnDrop<'_, T, F>
where
    T: Send + Sync + 'static,
    F: Send + Sync + 'static,
{
    fn drop(&mut self) {
        if !self.armed || self.disposed.load(Ordering::SeqCst) {
            return;
        }
        // Notify subscribers only when the state actually changes.
        self.into.try_maybe_update(|state| {
            if state.is_pending() {
                *state = MutationState::Idle;
                (true, ())
            } else {
                (false, ())
            }
        });
    }
}

impl<F: Failure + Clone> Default for ControllerCore<F> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::async_state::async_state_signal;
    use crate::failure::fixtures::{NetworkFailure, ValidationFailure};
    use crate::mutation::mutation_signal;
    use crate::use_case::fixtures::{Doubler, Failing, Flaky, Gated, Slow, Ticker};
    use crate::use_case::{NoParams, UseCaseStream};
    use futures::stream::{self, StreamExt};
    use reactive_graph::traits::GetUntracked;
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::Duration;

    // ---- helpers ------------------------------------------------------------

    fn collector() -> (
        Arc<Mutex<Vec<NetworkFailure>>>,
        impl Fn(&NetworkFailure) + Send + Sync,
    ) {
        let store = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&store);
        (store, move |f: &NetworkFailure| {
            sink.lock().unwrap().push(f.clone())
        })
    }

    fn ensure_executor() {
        let _ = any_spawner::Executor::init_tokio();
    }

    /// Pump the executor a few times so spawned-local watch tasks make progress.
    async fn pump() {
        for _ in 0..8 {
            any_spawner::Executor::tick().await;
        }
    }

    /// A use case that always fails with the given failure, counting attempts —
    /// used to prove retry/no-retry attempt counts for arbitrary failures.
    struct CountingFail<F> {
        failure: F,
        attempts: AtomicU32,
    }
    impl<F> CountingFail<F> {
        fn new(failure: F) -> Self {
            Self {
                failure,
                attempts: AtomicU32::new(0),
            }
        }
        fn attempts(&self) -> u32 {
            self.attempts.load(Ordering::SeqCst)
        }
    }
    #[async_trait::async_trait]
    impl<F: Failure + Clone> UseCase for CountingFail<F> {
        type Params = NoParams;
        type Output = i32;
        type Failure = F;
        async fn execute(&self, _p: NoParams) -> Result<i32, F> {
            self.attempts.fetch_add(1, Ordering::SeqCst);
            Err(self.failure.clone())
        }
    }

    /// A bounded two-item stream: yields `Ok(1)` immediately, then parks on a
    /// test-controlled gate before yielding `Ok(2)` and terminating (no
    /// unbounded tail to keep polling). Using a gate instead of an internal
    /// sleep lets `dispose` tests prove a driver task is aborted while
    /// genuinely parked mid-stream, with no wall-clock wait involved. Each
    /// `execute()` call stashes a fresh gate `Sender` in a thread-local slot,
    /// retrievable via [`SlowTicker::take_gate`]; tests that never poll the
    /// stream past item 1 (e.g. the registry/dispose-all tests) never touch it.
    struct SlowTicker;

    thread_local! {
        static SLOW_TICKER_GATE: RefCell<Option<futures::channel::oneshot::Sender<()>>> =
            const { RefCell::new(None) };
    }

    impl SlowTicker {
        /// Takes the gate `Sender` created by the most recent `execute()`
        /// call on this thread, so a test can release it deterministically
        /// instead of sleeping. Tests using this run single-threaded
        /// (`flavor = "current_thread"` + `LocalSet`), so the thread-local is
        /// race-free within one test body.
        fn take_gate() -> futures::channel::oneshot::Sender<()> {
            SLOW_TICKER_GATE
                .with(|cell| cell.borrow_mut().take())
                .expect("SlowTicker::execute must run before take_gate")
        }
    }

    impl StreamUseCase for SlowTicker {
        type Params = ();
        type Output = u32;
        type Failure = NetworkFailure;
        fn execute(&self, _p: ()) -> UseCaseStream<u32, NetworkFailure> {
            let (tx, rx) = futures::channel::oneshot::channel();
            SLOW_TICKER_GATE.with(|cell| *cell.borrow_mut() = Some(tx));
            // Bounded: item 1 is immediate, item 2 parks on the gate, then the
            // stream ends. No tail beyond item 2 that a driver could keep
            // polling.
            stream::unfold((1u32, Some(rx)), |(n, rx)| async move {
                match n {
                    1 => Some((Ok(1), (2, rx))),
                    2 => {
                        // The gate `Receiver` stashed by `execute` must have
                        // been carried through to the park point; a missing gate
                        // here means it was silently dropped rather than taken —
                        // fail fast in debug builds instead of ticking on.
                        debug_assert!(rx.is_some(), "SlowTicker gate lost before item 2");
                        if let Some(rx) = rx {
                            let _ = rx.await;
                        }
                        Some((Ok(2), (3, None)))
                    }
                    _ => None,
                }
            })
            .boxed()
        }
    }

    fn opts_retry(max: u32) -> RunOptions<NetworkFailure> {
        RunOptions {
            retry: RetryPolicy::new(max, Duration::from_millis(1)),
            ..Default::default()
        }
    }

    // ---- run ----------------------------------------------------------------

    #[tokio::test]
    async fn run_success_emits_no_failure() {
        let controller = ControllerCore::<NetworkFailure>::new();
        let (failures, listener) = collector();
        controller.failures().subscribe(listener).forget();

        let result = controller
            .run(&Flaky::new(0), NoParams, RunOptions::default())
            .await;
        assert_eq!(result, Ok(5));
        assert!(failures.lock().unwrap().is_empty());
        controller.dispose();
    }

    #[tokio::test]
    async fn run_retries_retryable_failures_up_to_max_and_succeeds() {
        let controller = ControllerCore::<NetworkFailure>::new();
        let uc = Flaky::new(2);

        let result = controller.run(&uc, NoParams, opts_retry(3)).await;
        assert_eq!(result, Ok(5));
        assert_eq!(uc.attempts(), 3);
        controller.dispose();
    }

    #[tokio::test]
    async fn run_exhausts_attempts_and_emits_exactly_one_failure() {
        let controller = ControllerCore::<NetworkFailure>::new();
        let uc = Flaky::new(5);
        let (failures, listener) = collector();
        controller.failures().subscribe(listener).forget();

        let result = controller.run(&uc, NoParams, opts_retry(2)).await;
        assert!(result.is_err());
        assert_eq!(uc.attempts(), 2, "max_attempts counts total attempts");
        assert_eq!(
            failures.lock().unwrap().len(),
            1,
            "only the final failure is emitted"
        );
        controller.dispose();
    }

    #[tokio::test]
    async fn run_does_not_retry_non_retryable_failure() {
        let controller = ControllerCore::<ValidationFailure>::new();
        let uc = CountingFail::new(ValidationFailure::new("bad input"));

        let opts = RunOptions {
            retry: RetryPolicy::new(3, Duration::from_millis(1)),
            ..Default::default()
        };
        let result = controller.run(&uc, NoParams, opts).await;
        assert!(result.is_err());
        assert_eq!(uc.attempts(), 1, "non-retryable failure must not retry");
        controller.dispose();
    }

    #[tokio::test]
    async fn run_emit_failure_false_keeps_failure_local() {
        let controller = ControllerCore::<NetworkFailure>::new();
        let (failures, listener) = collector();
        controller.failures().subscribe(listener).forget();

        let opts = RunOptions {
            emit_failure: false,
            ..Default::default()
        };
        let result = controller
            .run(&Failing::new(NetworkFailure::new("boom")), NoParams, opts)
            .await;
        assert!(result.is_err());
        assert!(failures.lock().unwrap().is_empty());
        controller.dispose();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn run_tracks_is_loading_across_the_operation() {
        let controller = Arc::new(ControllerCore::<NetworkFailure>::new());
        let (slow, gate, started_rx) = Slow::with_started_signal();
        let slow = Arc::new(slow);

        let c = Arc::clone(&controller);
        let s = Arc::clone(&slow);
        let handle = tokio::spawn(async move { c.run(&*s, NoParams, RunOptions::default()).await });

        // `run` flips activity to loading synchronously before calling
        // `execute`, so observing 'started' is race-free proof the state has
        // already changed — no wall-clock wait needed.
        started_rx.await.unwrap();
        assert!(
            controller.is_loading().get_untracked(),
            "loading while gated"
        );

        gate.send(()).unwrap();
        assert_eq!(handle.await.unwrap(), Ok(5));
        assert!(
            !controller.is_loading().get_untracked(),
            "not loading after"
        );
        controller.dispose();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn run_dispose_during_first_attempt_stops_retry_and_emits_nothing() {
        let controller = Arc::new(ControllerCore::<NetworkFailure>::new());
        let (failures, listener) = collector();
        controller.failures().subscribe(listener).forget();
        let (uc, release, started) = Gated::new();
        let uc = Arc::new(uc);

        let c = Arc::clone(&controller);
        let u = Arc::clone(&uc);
        let handle = tokio::spawn(async move { c.run(&*u, 7, opts_retry(5)).await });

        // The first attempt is parked on the gate: dispose now, then let that
        // attempt fail with a retryable failure.
        started.await.unwrap();
        controller.dispose();
        release.send(Err(NetworkFailure::new("down"))).unwrap();

        assert_eq!(handle.await.unwrap(), Err(NetworkFailure::new("down")));
        assert_eq!(uc.attempts(), 1, "no retry attempt after dispose");
        assert!(
            failures.lock().unwrap().is_empty(),
            "no failure emitted after dispose"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn run_dispose_during_attempt_still_returns_its_success() {
        let controller = Arc::new(ControllerCore::<NetworkFailure>::new());
        let (uc, release, started) = Gated::new();
        let uc = Arc::new(uc);

        let c = Arc::clone(&controller);
        let u = Arc::clone(&uc);
        let handle = tokio::spawn(async move { c.run(&*u, 7, opts_retry(5)).await });

        started.await.unwrap();
        controller.dispose();
        release.send(Ok(())).unwrap();

        assert_eq!(handle.await.unwrap(), Ok(7), "in-flight attempt completes");
        assert_eq!(uc.attempts(), 1);
    }

    #[tokio::test]
    async fn run_live_controller_retries_to_max_and_emits_one_final_failure() {
        let controller = ControllerCore::<NetworkFailure>::new();
        let (failures, listener) = collector();
        controller.failures().subscribe(listener).forget();
        let uc = CountingFail::new(NetworkFailure::new("down"));

        let result = controller.run(&uc, NoParams, opts_retry(5)).await;
        assert_eq!(result, Err(NetworkFailure::new("down")));
        assert_eq!(uc.attempts(), 5, "live controller uses every attempt");
        assert_eq!(
            failures.lock().unwrap().len(),
            1,
            "exactly one final failure emitted"
        );
        controller.dispose();
    }

    // ---- run_into -----------------------------------------------------------

    #[tokio::test(flavor = "multi_thread")]
    async fn run_into_drives_loading_to_data() {
        let controller = Arc::new(ControllerCore::<NetworkFailure>::new());
        let state = async_state_signal::<i32, NetworkFailure>();
        let (slow, gate, started_rx) = Slow::with_started_signal();
        let slow = Arc::new(slow);

        let c = Arc::clone(&controller);
        let s = Arc::clone(&slow);
        let handle = tokio::spawn(async move {
            c.run_into(&*s, NoParams, state, RunOptions::default())
                .await
        });

        // `run_into` flips the signal to `Loading` synchronously before
        // calling `execute`, so 'started' is race-free proof of the change.
        started_rx.await.unwrap();
        assert_eq!(state.get_untracked(), AsyncState::Loading);

        gate.send(()).unwrap();
        handle.await.unwrap().unwrap();
        assert_eq!(state.get_untracked(), AsyncState::Data(5));
        controller.dispose();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn run_into_keeps_stale_data_visible_while_reloading() {
        let controller = Arc::new(ControllerCore::<NetworkFailure>::new());
        let state = async_state_signal::<i32, NetworkFailure>();

        // First load: Doubler(3) -> Data(6).
        controller
            .run_into(&Doubler, 3, state, RunOptions::default())
            .await
            .unwrap();
        assert_eq!(state.get_untracked(), AsyncState::Data(6));

        // Second load via a gated Slow use case: stale 6 stays visible.
        let (slow, gate, started_rx) = Slow::with_started_signal();
        let slow = Arc::new(slow);
        let c = Arc::clone(&controller);
        let s = Arc::clone(&slow);
        let handle = tokio::spawn(async move {
            c.run_into(&*s, NoParams, state, RunOptions::default())
                .await
        });

        // `run_into` flips the signal to `Reloading` synchronously before
        // calling `execute`, so 'started' is race-free proof of the change.
        started_rx.await.unwrap();
        let mid = state.get_untracked();
        assert!(mid.is_loading(), "reloading");
        assert!(mid.has_value(), "stale data stays visible");
        assert_eq!(mid.value(), Some(&6));

        gate.send(()).unwrap();
        handle.await.unwrap().unwrap();
        assert_eq!(state.get_untracked(), AsyncState::Data(5));
        controller.dispose();
    }

    #[tokio::test]
    async fn run_into_failure_sets_error_carrying_stale() {
        let controller = ControllerCore::<NetworkFailure>::new();
        let state = async_state_signal::<i32, NetworkFailure>();

        // Seed a value first.
        controller
            .run_into(&Doubler, 3, state, RunOptions::default())
            .await
            .unwrap();
        assert_eq!(state.get_untracked(), AsyncState::Data(6));

        // Now a failure (single attempt): Error preserves the stale 6.
        let result = controller
            .run_into(&Flaky::new(99), NoParams, state, RunOptions::default())
            .await;
        assert!(result.is_err());
        match state.get_untracked() {
            AsyncState::Error { stale, .. } => assert_eq!(stale, Some(6)),
            other => panic!("expected Error with stale, got {other:?}"),
        }
        controller.dispose();
    }

    #[tokio::test]
    async fn run_into_failure_from_fresh_has_no_stale() {
        let controller = ControllerCore::<NetworkFailure>::new();
        let state = async_state_signal::<i32, NetworkFailure>();

        let result = controller
            .run_into(&Flaky::new(99), NoParams, state, RunOptions::default())
            .await;
        assert!(result.is_err());
        match state.get_untracked() {
            AsyncState::Error { stale, .. } => assert_eq!(stale, None),
            other => panic!("expected Error without stale, got {other:?}"),
        }
        controller.dispose();
    }

    // ---- run_latest_into ----------------------------------------------------

    type IntState = RwSignal<AsyncState<i32, NetworkFailure>>;

    /// Spawns one `run_latest_into` call of `uc` with `param` onto the
    /// multi-threaded test runtime.
    fn spawn_latest(
        controller: &Arc<ControllerCore<NetworkFailure>>,
        uc: &Arc<Gated>,
        param: i32,
        state: IntState,
        gate: &LatestGate,
        opts: RunOptions<NetworkFailure>,
    ) -> tokio::task::JoinHandle<Result<i32, NetworkFailure>> {
        let c = Arc::clone(controller);
        let u = Arc::clone(uc);
        let g = gate.clone();
        tokio::spawn(async move { c.run_latest_into(&*u, param, state, &g, opts).await })
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn run_latest_into_newest_call_wins_when_completing_first() {
        let controller = Arc::new(ControllerCore::<NetworkFailure>::new());
        let state = async_state_signal::<i32, NetworkFailure>();
        let gate = LatestGate::new();
        let (uc1, release1, started1) = Gated::new();
        let (uc2, release2, started2) = Gated::new();
        let (uc1, uc2) = (Arc::new(uc1), Arc::new(uc2));

        let h1 = spawn_latest(&controller, &uc1, 1, state, &gate, RunOptions::default());
        started1.await.unwrap();
        let h2 = spawn_latest(&controller, &uc2, 2, state, &gate, RunOptions::default());
        started2.await.unwrap();
        assert_eq!(state.get_untracked(), AsyncState::Loading);

        // Call 2 completes first and publishes.
        release2.send(Ok(())).unwrap();
        assert_eq!(h2.await.unwrap(), Ok(2));
        assert_eq!(state.get_untracked(), AsyncState::Data(2));

        // Call 1 completes last: its result is returned but not published.
        release1.send(Ok(())).unwrap();
        assert_eq!(h1.await.unwrap(), Ok(1), "caller still sees its own result");
        assert_eq!(
            state.get_untracked(),
            AsyncState::Data(2),
            "superseded call must not overwrite the newer result"
        );
        assert!(!controller.is_loading().get_untracked());
        controller.dispose();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn run_latest_into_superseded_failure_is_neither_written_nor_emitted() {
        let controller = Arc::new(ControllerCore::<NetworkFailure>::new());
        let (failures, listener) = collector();
        controller.failures().subscribe(listener).forget();
        let state = async_state_signal::<i32, NetworkFailure>();
        let gate = LatestGate::new();
        let (uc1, release1, started1) = Gated::new();
        let (uc2, release2, started2) = Gated::new();
        let (uc1, uc2) = (Arc::new(uc1), Arc::new(uc2));

        let h1 = spawn_latest(&controller, &uc1, 1, state, &gate, RunOptions::default());
        started1.await.unwrap();
        let h2 = spawn_latest(&controller, &uc2, 2, state, &gate, RunOptions::default());
        started2.await.unwrap();

        release2.send(Ok(())).unwrap();
        assert_eq!(h2.await.unwrap(), Ok(2));
        assert_eq!(state.get_untracked(), AsyncState::Data(2));

        release1.send(Err(NetworkFailure::new("late"))).unwrap();
        assert_eq!(h1.await.unwrap(), Err(NetworkFailure::new("late")));
        assert_eq!(
            state.get_untracked(),
            AsyncState::Data(2),
            "superseded failure leaves the signal untouched"
        );
        assert!(
            failures.lock().unwrap().is_empty(),
            "superseded failure is not emitted"
        );
        controller.dispose();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn run_latest_into_invalidate_makes_in_flight_completion_a_no_op() {
        let controller = Arc::new(ControllerCore::<NetworkFailure>::new());
        let state = async_state_signal::<i32, NetworkFailure>();
        let gate = LatestGate::new();
        let (uc, release, started) = Gated::new();
        let uc = Arc::new(uc);

        let handle = spawn_latest(&controller, &uc, 7, state, &gate, RunOptions::default());
        started.await.unwrap();
        gate.invalidate();
        release.send(Ok(())).unwrap();

        assert_eq!(handle.await.unwrap(), Ok(7));
        assert_eq!(
            state.get_untracked(),
            AsyncState::Loading,
            "invalidated completion writes nothing"
        );
        controller.dispose();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn run_latest_into_invalidated_failure_is_not_emitted() {
        let controller = Arc::new(ControllerCore::<NetworkFailure>::new());
        let (failures, listener) = collector();
        controller.failures().subscribe(listener).forget();
        let state = async_state_signal::<i32, NetworkFailure>();
        let gate = LatestGate::new();
        let (uc, release, started) = Gated::new();
        let uc = Arc::new(uc);

        let handle = spawn_latest(&controller, &uc, 7, state, &gate, RunOptions::default());
        started.await.unwrap();
        gate.invalidate();
        release.send(Err(NetworkFailure::new("down"))).unwrap();

        assert!(handle.await.unwrap().is_err());
        assert_eq!(state.get_untracked(), AsyncState::Loading);
        assert!(failures.lock().unwrap().is_empty());
        controller.dispose();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn run_latest_into_single_call_drives_loading_to_data() {
        let controller = Arc::new(ControllerCore::<NetworkFailure>::new());
        let state = async_state_signal::<i32, NetworkFailure>();
        let gate = LatestGate::new();
        let (uc, release, started) = Gated::new();
        let uc = Arc::new(uc);

        let handle = spawn_latest(&controller, &uc, 7, state, &gate, RunOptions::default());
        started.await.unwrap();
        assert_eq!(state.get_untracked(), AsyncState::Loading);
        assert!(controller.is_loading().get_untracked(), "activity tracked");

        release.send(Ok(())).unwrap();
        assert_eq!(handle.await.unwrap(), Ok(7));
        assert_eq!(state.get_untracked(), AsyncState::Data(7));
        assert!(!controller.is_loading().get_untracked());
        controller.dispose();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn run_latest_into_single_call_reloads_with_stale_data_visible() {
        let controller = Arc::new(ControllerCore::<NetworkFailure>::new());
        let state = async_state_signal::<i32, NetworkFailure>();
        let gate = LatestGate::new();

        controller
            .run_latest_into(&Doubler, 3, state, &gate, RunOptions::default())
            .await
            .unwrap();
        assert_eq!(state.get_untracked(), AsyncState::Data(6));

        let (uc, release, started) = Gated::new();
        let uc = Arc::new(uc);
        let handle = spawn_latest(&controller, &uc, 7, state, &gate, RunOptions::default());
        started.await.unwrap();
        assert_eq!(state.get_untracked(), AsyncState::Reloading(6));

        release.send(Ok(())).unwrap();
        assert_eq!(handle.await.unwrap(), Ok(7));
        assert_eq!(state.get_untracked(), AsyncState::Data(7));
        controller.dispose();
    }

    #[tokio::test]
    async fn run_latest_into_single_failure_carries_stale_and_emits() {
        let controller = ControllerCore::<NetworkFailure>::new();
        let (failures, listener) = collector();
        controller.failures().subscribe(listener).forget();
        let state = async_state_signal::<i32, NetworkFailure>();
        let gate = LatestGate::new();

        controller
            .run_latest_into(&Doubler, 3, state, &gate, RunOptions::default())
            .await
            .unwrap();

        let result = controller
            .run_latest_into(
                &Flaky::new(99),
                NoParams,
                state,
                &gate,
                RunOptions::default(),
            )
            .await;
        assert!(result.is_err());
        match state.get_untracked() {
            AsyncState::Error { stale, .. } => assert_eq!(stale, Some(6)),
            other => panic!("expected Error with stale, got {other:?}"),
        }
        assert_eq!(
            failures.lock().unwrap().len(),
            1,
            "current failure is emitted once"
        );
        controller.dispose();
    }

    #[tokio::test]
    async fn run_latest_into_emit_failure_false_keeps_failure_local() {
        let controller = ControllerCore::<NetworkFailure>::new();
        let (failures, listener) = collector();
        controller.failures().subscribe(listener).forget();
        let state = async_state_signal::<i32, NetworkFailure>();
        let gate = LatestGate::new();

        let opts = RunOptions {
            emit_failure: false,
            ..Default::default()
        };
        let result = controller
            .run_latest_into(&Flaky::new(99), NoParams, state, &gate, opts)
            .await;
        assert!(result.is_err());
        match state.get_untracked() {
            AsyncState::Error { stale, .. } => assert_eq!(stale, None),
            other => panic!("expected Error without stale, got {other:?}"),
        }
        assert!(failures.lock().unwrap().is_empty());
        controller.dispose();
    }

    #[tokio::test]
    async fn run_latest_into_retries_like_run() {
        let controller = ControllerCore::<NetworkFailure>::new();
        let (failures, listener) = collector();
        controller.failures().subscribe(listener).forget();
        let state = async_state_signal::<i32, NetworkFailure>();
        let gate = LatestGate::new();
        let uc = Flaky::new(2);

        let result = controller
            .run_latest_into(&uc, NoParams, state, &gate, opts_retry(3))
            .await;
        assert_eq!(result, Ok(5));
        assert_eq!(uc.attempts(), 3);
        assert_eq!(state.get_untracked(), AsyncState::Data(5));
        assert!(failures.lock().unwrap().is_empty());
        assert!(!controller.is_loading().get_untracked());
        controller.dispose();
    }

    #[tokio::test]
    async fn run_latest_into_after_dispose_leaves_signal_untouched() {
        let controller = ControllerCore::<NetworkFailure>::new();
        let (failures, listener) = collector();
        controller.failures().subscribe(listener).forget();
        let state = async_state_signal::<i32, NetworkFailure>();
        let gate = LatestGate::new();
        controller.dispose();

        let result = controller
            .run_latest_into(&Doubler, 3, state, &gate, RunOptions::default())
            .await;
        assert_eq!(result, Ok(6), "the use case still runs");
        assert_eq!(state.get_untracked(), AsyncState::Loading);

        let result = controller
            .run_latest_into(
                &Flaky::new(99),
                NoParams,
                state,
                &gate,
                RunOptions::default(),
            )
            .await;
        assert!(result.is_err());
        assert_eq!(
            state.get_untracked(),
            AsyncState::Loading,
            "signal untouched after dispose"
        );
        assert!(failures.lock().unwrap().is_empty());
    }

    // ---- run_mutation -------------------------------------------------------

    type MutState = RwSignal<MutationState<i32, NetworkFailure>>;

    fn spawn_mutation(
        controller: &Arc<ControllerCore<NetworkFailure>>,
        uc: &Arc<Gated>,
        param: i32,
        state: MutState,
        opts: RunOptions<NetworkFailure>,
    ) -> tokio::task::JoinHandle<Option<Result<i32, NetworkFailure>>> {
        let c = Arc::clone(controller);
        let u = Arc::clone(uc);
        tokio::spawn(async move { c.run_mutation(&*u, param, state, opts).await })
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn run_mutation_drives_idle_pending_success() {
        let controller = Arc::new(ControllerCore::<NetworkFailure>::new());
        let state = mutation_signal::<i32, NetworkFailure>();
        let (uc, release, started) = Gated::new();
        let uc = Arc::new(uc);
        assert!(state.get_untracked().is_idle());

        let h = spawn_mutation(&controller, &uc, 4, state, RunOptions::default());
        started.await.unwrap();
        assert!(state.get_untracked().is_pending());

        release.send(Ok(())).unwrap();
        assert_eq!(h.await.unwrap(), Some(Ok(4)));
        assert_eq!(state.get_untracked(), MutationState::Success(4));
        controller.dispose();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn run_mutation_drives_idle_pending_failed_and_emits_once() {
        let controller = Arc::new(ControllerCore::<NetworkFailure>::new());
        let (failures, listener) = collector();
        controller.failures().subscribe(listener).forget();
        let state = mutation_signal::<i32, NetworkFailure>();
        let (uc, release, started) = Gated::new();
        let uc = Arc::new(uc);

        let h = spawn_mutation(&controller, &uc, 4, state, RunOptions::default());
        started.await.unwrap();
        assert!(state.get_untracked().is_pending());

        release.send(Err(NetworkFailure::new("boom"))).unwrap();
        assert_eq!(h.await.unwrap(), Some(Err(NetworkFailure::new("boom"))));
        assert_eq!(
            state.get_untracked(),
            MutationState::Failed(NetworkFailure::new("boom"))
        );
        assert_eq!(*failures.lock().unwrap(), vec![NetworkFailure::new("boom")]);
        controller.dispose();
    }

    #[tokio::test]
    async fn run_mutation_emit_failure_false_keeps_failure_local() {
        let controller = ControllerCore::<NetworkFailure>::new();
        let (failures, listener) = collector();
        controller.failures().subscribe(listener).forget();
        let state = mutation_signal::<i32, NetworkFailure>();
        let uc = Flaky::new(99);

        let result = controller
            .run_mutation(
                &uc,
                NoParams,
                state,
                RunOptions {
                    emit_failure: false,
                    ..RunOptions::default()
                },
            )
            .await;
        assert!(matches!(result, Some(Err(_))));
        assert!(state.get_untracked().failure().is_some());
        assert!(failures.lock().unwrap().is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn run_mutation_second_call_while_pending_is_refused() {
        let controller = Arc::new(ControllerCore::<NetworkFailure>::new());
        let state = mutation_signal::<i32, NetworkFailure>();
        let (uc, release, started) = Gated::new();
        let uc = Arc::new(uc);

        let h = spawn_mutation(&controller, &uc, 1, state, RunOptions::default());
        started.await.unwrap();

        let second = controller
            .run_mutation(&*uc, 2, state, RunOptions::default())
            .await;
        assert_eq!(second, None);
        assert!(state.get_untracked().is_pending(), "state left pending");
        assert_eq!(
            uc.attempts(),
            1,
            "second call must not execute the use case"
        );

        release.send(Ok(())).unwrap();
        assert_eq!(h.await.unwrap(), Some(Ok(1)));
        assert_eq!(uc.attempts(), 1);
        assert_eq!(state.get_untracked(), MutationState::Success(1));
        controller.dispose();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn run_mutation_refused_call_leaves_signal_value_unchanged() {
        let controller = Arc::new(ControllerCore::<NetworkFailure>::new());
        let state = mutation_signal::<i32, NetworkFailure>();
        let (uc, release, started) = Gated::new();
        let uc = Arc::new(uc);

        let h = spawn_mutation(&controller, &uc, 1, state, RunOptions::default());
        started.await.unwrap();
        let before = state.get_untracked();

        let refused = controller
            .run_mutation(&*uc, 2, state, RunOptions::default())
            .await;
        assert_eq!(refused, None);
        assert_eq!(state.get_untracked(), before);
        assert_eq!(before, MutationState::Pending);

        release.send(Ok(())).unwrap();
        assert_eq!(h.await.unwrap(), Some(Ok(1)));
        controller.dispose();
    }

    #[tokio::test]
    async fn run_mutation_after_completion_runs_again() {
        let controller = ControllerCore::<NetworkFailure>::new();
        let state = mutation_signal::<i32, NetworkFailure>();

        let r = controller
            .run_mutation(&Doubler, 2, state, RunOptions::default())
            .await;
        assert_eq!(r, Some(Ok(4)));
        assert_eq!(state.get_untracked(), MutationState::Success(4));

        // Success is not a lock.
        let r = controller
            .run_mutation(&Doubler, 5, state, RunOptions::default())
            .await;
        assert_eq!(r, Some(Ok(10)));
        assert_eq!(state.get_untracked(), MutationState::Success(10));

        // Neither is Failed.
        let failed = mutation_signal::<i32, NetworkFailure>();
        let flaky = Flaky::new(1);
        let r = controller
            .run_mutation(&flaky, NoParams, failed, RunOptions::default())
            .await;
        assert!(matches!(r, Some(Err(_))));
        assert!(failed.get_untracked().failure().is_some());
        let r = controller
            .run_mutation(&flaky, NoParams, failed, RunOptions::default())
            .await;
        assert!(matches!(r, Some(Ok(_))));
        assert!(failed.get_untracked().value().is_some());
    }

    #[tokio::test]
    async fn run_mutation_after_dispose_leaves_signal_untouched() {
        let controller = ControllerCore::<NetworkFailure>::new();
        let (failures, listener) = collector();
        controller.failures().subscribe(listener).forget();
        let state = mutation_signal::<i32, NetworkFailure>();
        controller.dispose();

        let r = controller
            .run_mutation(&Doubler, 3, state, RunOptions::default())
            .await;
        assert_eq!(r, Some(Ok(6)), "the use case still runs");
        assert_eq!(state.get_untracked(), MutationState::Idle);

        let r = controller
            .run_mutation(&Flaky::new(99), NoParams, state, RunOptions::default())
            .await;
        assert!(matches!(r, Some(Err(_))));
        assert_eq!(state.get_untracked(), MutationState::Idle);
        assert!(failures.lock().unwrap().is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn run_mutation_dispose_mid_flight_leaves_pending_untouched() {
        let controller = Arc::new(ControllerCore::<NetworkFailure>::new());
        let state = mutation_signal::<i32, NetworkFailure>();
        let (uc, release, started) = Gated::new();
        let uc = Arc::new(uc);

        let h = spawn_mutation(&controller, &uc, 8, state, RunOptions::default());
        started.await.unwrap();
        controller.dispose();
        release.send(Ok(())).unwrap();
        assert_eq!(h.await.unwrap(), Some(Ok(8)));
        assert!(
            state.get_untracked().is_pending(),
            "no completion write after dispose"
        );
    }

    /// A use case that panics when executed, for the unwinding-cancellation
    /// path of `run_mutation`.
    struct Panicking;
    #[async_trait::async_trait]
    impl UseCase for Panicking {
        type Params = i32;
        type Output = i32;
        type Failure = NetworkFailure;
        async fn execute(&self, _p: i32) -> Result<i32, NetworkFailure> {
            panic!("use case panicked");
        }
    }

    #[tokio::test]
    async fn run_mutation_dropped_mid_flight_resets_pending_to_idle() {
        let controller = ControllerCore::<NetworkFailure>::new();
        let state = mutation_signal::<i32, NetworkFailure>();
        let (uc, release, mut started) = Gated::new();

        let mut call = Box::pin(controller.run_mutation(&uc, 1, state, RunOptions::default()));
        assert!(
            futures::poll!(call.as_mut()).is_pending(),
            "parked on the gate"
        );
        assert_eq!(started.try_recv(), Ok(Some(())), "use case entered");
        assert!(state.get_untracked().is_pending());
        assert!(controller.is_loading().get_untracked());

        // Dropped before the gate is released, e.g. by a timeout.
        drop(call);
        drop(release);
        assert_eq!(state.get_untracked(), MutationState::Idle);
        assert!(!controller.is_loading().get_untracked());

        // The signal is usable again: the next call runs.
        let next = controller
            .run_mutation(&Doubler, 3, state, RunOptions::default())
            .await;
        assert_eq!(next, Some(Ok(6)));
        assert_eq!(state.get_untracked(), MutationState::Success(6));
        controller.dispose();
    }

    #[tokio::test]
    async fn run_mutation_dropped_refused_call_keeps_first_call_pending() {
        let controller = ControllerCore::<NetworkFailure>::new();
        let state = mutation_signal::<i32, NetworkFailure>();
        let (uc, release, _started) = Gated::new();

        let mut first = Box::pin(controller.run_mutation(&uc, 1, state, RunOptions::default()));
        assert!(futures::poll!(first.as_mut()).is_pending());
        assert!(state.get_untracked().is_pending());

        let mut second = Box::pin(controller.run_mutation(&uc, 2, state, RunOptions::default()));
        assert_eq!(
            futures::poll!(second.as_mut()),
            std::task::Poll::Ready(None),
            "refused while pending"
        );
        drop(second);
        assert!(
            state.get_untracked().is_pending(),
            "a refused call must not reset the first call's Pending"
        );

        release.send(Ok(())).unwrap();
        assert_eq!(first.await, Some(Ok(1)));
        assert_eq!(state.get_untracked(), MutationState::Success(1));
        assert_eq!(uc.attempts(), 1);
        controller.dispose();
    }

    #[tokio::test]
    async fn run_mutation_dropped_after_dispose_leaves_pending_untouched() {
        let controller = ControllerCore::<NetworkFailure>::new();
        let state = mutation_signal::<i32, NetworkFailure>();
        let (uc, release, _started) = Gated::new();

        let mut call = Box::pin(controller.run_mutation(&uc, 1, state, RunOptions::default()));
        assert!(futures::poll!(call.as_mut()).is_pending());
        assert!(state.get_untracked().is_pending());

        controller.dispose();
        drop(call);
        drop(release);
        assert!(
            state.get_untracked().is_pending(),
            "no reset write after dispose"
        );

        // The Pending left from before the dispose is still honoured.
        let refused = controller
            .run_mutation(&Doubler, 3, state, RunOptions::default())
            .await;
        assert_eq!(refused, None);
        assert!(state.get_untracked().is_pending());
    }

    #[tokio::test]
    async fn run_mutation_completed_call_dropped_keeps_its_outcome() {
        let controller = ControllerCore::<NetworkFailure>::new();
        let state = mutation_signal::<i32, NetworkFailure>();

        let mut ok = Box::pin(controller.run_mutation(&Doubler, 2, state, RunOptions::default()));
        assert_eq!(
            futures::poll!(ok.as_mut()),
            std::task::Poll::Ready(Some(Ok(4)))
        );
        drop(ok);
        assert_eq!(state.get_untracked(), MutationState::Success(4));

        let failing = CountingFail::new(NetworkFailure::new("boom"));
        let mut failed = Box::pin(controller.run_mutation(
            &failing,
            NoParams,
            state,
            RunOptions {
                emit_failure: false,
                ..RunOptions::default()
            },
        ));
        assert!(matches!(
            futures::poll!(failed.as_mut()),
            std::task::Poll::Ready(Some(Err(_)))
        ));
        drop(failed);
        assert_eq!(
            state.get_untracked(),
            MutationState::Failed(NetworkFailure::new("boom"))
        );
        controller.dispose();
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[tokio::test]
    async fn run_mutation_use_case_panic_resets_pending_to_idle() {
        let controller = ControllerCore::<NetworkFailure>::new();
        let state = mutation_signal::<i32, NetworkFailure>();

        let call = controller.run_mutation(&Panicking, 1, state, RunOptions::default());
        let outcome = futures::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(call)).await;
        assert!(outcome.is_err(), "the panic propagates to the caller");
        assert_eq!(state.get_untracked(), MutationState::Idle);

        let next = controller
            .run_mutation(&Doubler, 3, state, RunOptions::default())
            .await;
        assert_eq!(next, Some(Ok(6)));
        controller.dispose();
    }

    // ---- watch --------------------------------------------------------------

    #[tokio::test(flavor = "current_thread")]
    async fn watch_routes_data_and_final_failure() {
        tokio::task::LocalSet::new()
            .run_until(async {
                ensure_executor();
                let controller = ControllerCore::<NetworkFailure>::new();
                let (failures, listener) = collector();
                controller.failures().subscribe(listener).forget();

                let values = Rc::new(RefCell::new(Vec::<u32>::new()));
                let sink = Rc::clone(&values);
                let _watch = controller.watch(&Ticker, 3, move |v| sink.borrow_mut().push(v));

                pump().await;

                assert_eq!(*values.borrow(), vec![1, 2, 3]);
                assert_eq!(failures.lock().unwrap().len(), 1, "trailing 'tick lost'");
                controller.dispose();
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn watch_dispose_stops_further_on_data() {
        tokio::task::LocalSet::new()
            .run_until(async {
                ensure_executor();
                let controller = ControllerCore::<NetworkFailure>::new();

                let values = Rc::new(RefCell::new(Vec::<u32>::new()));
                let sink = Rc::clone(&values);
                let _watch = controller.watch(&SlowTicker, (), move |v| sink.borrow_mut().push(v));
                let gate = SlowTicker::take_gate();

                // Deliver the first (immediate) item; the driver then parks
                // on the gate, genuinely mid-stream.
                pump().await;
                assert_eq!(*values.borrow(), vec![1]);

                controller.dispose();

                // Release the gate: had the driver not been aborted, item 2
                // would now be free to arrive. It must not, since dispose
                // aborts the driver task immediately.
                let _ = gate.send(());
                pump().await;
                assert_eq!(*values.borrow(), vec![1], "no on_data after dispose");
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn watch_registry_empties_after_stream_completes() {
        tokio::task::LocalSet::new()
            .run_until(async {
                ensure_executor();
                let controller = ControllerCore::<NetworkFailure>::new();

                let _watch = controller.watch(&Ticker, 3, |_v| {});
                assert_eq!(
                    controller.watches.lock().unwrap().len(),
                    1,
                    "registered synchronously"
                );

                // Drive the finite stream to exhaustion; the driver's
                // RemoveOnDrop guard then prunes the entry.
                pump().await;
                assert_eq!(
                    controller.watches.lock().unwrap().len(),
                    0,
                    "pruned once the stream completes"
                );
                controller.dispose();
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn watch_registry_empties_after_cancel() {
        tokio::task::LocalSet::new()
            .run_until(async {
                ensure_executor();
                let controller = ControllerCore::<NetworkFailure>::new();

                let handle = controller.watch(&SlowTicker, (), |_v| {});
                assert_eq!(controller.watches.lock().unwrap().len(), 1);

                // `cancel` prunes synchronously — without pumping the executor,
                // proving it doesn't rely on the aborted task being re-polled.
                handle.cancel();
                assert_eq!(
                    controller.watches.lock().unwrap().len(),
                    0,
                    "cancel prunes synchronously"
                );

                // Re-navigation: repeated watch()+cancel() never grows the vec
                // past the number of currently-live watches.
                for _ in 0..5 {
                    let h = controller.watch(&SlowTicker, (), |_v| {});
                    assert_eq!(controller.watches.lock().unwrap().len(), 1);
                    h.cancel();
                    assert_eq!(controller.watches.lock().unwrap().len(), 0);
                }
                controller.dispose();
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn watch_dispose_aborts_all_live_watches() {
        tokio::task::LocalSet::new()
            .run_until(async {
                ensure_executor();
                let controller = ControllerCore::<NetworkFailure>::new();

                let _a = controller.watch(&SlowTicker, (), |_v| {});
                let _b = controller.watch(&SlowTicker, (), |_v| {});
                assert_eq!(controller.watches.lock().unwrap().len(), 2);

                controller.dispose();
                assert_eq!(
                    controller.watches.lock().unwrap().len(),
                    0,
                    "dispose drains and aborts all live watches"
                );
            })
            .await;
    }

    // ---- watch_in / WatchSlot -----------------------------------------------

    fn sink() -> (Rc<RefCell<Vec<u32>>>, impl Fn(u32) + 'static) {
        let store = Rc::new(RefCell::new(Vec::<u32>::new()));
        let s = Rc::clone(&store);
        (store, move |v| s.borrow_mut().push(v))
    }

    #[tokio::test(flavor = "current_thread")]
    async fn watch_in_switch_silences_old_stream_and_keeps_one_entry() {
        tokio::task::LocalSet::new()
            .run_until(async {
                ensure_executor();
                let controller = ControllerCore::<NetworkFailure>::new();
                let slot = WatchSlot::new();

                let (a_vals, a_cb) = sink();
                controller.watch_in(&slot, &SlowTicker, (), a_cb);
                let gate_a = SlowTicker::take_gate();
                pump().await;
                assert_eq!(*a_vals.borrow(), vec![1]);
                assert!(slot.is_active());

                let (b_vals, b_cb) = sink();
                controller.watch_in(&slot, &SlowTicker, (), b_cb);
                let gate_b = SlowTicker::take_gate();
                assert_eq!(controller.watches.lock().unwrap().len(), 1);

                let _ = gate_a.send(());
                pump().await;
                assert_eq!(*a_vals.borrow(), vec![1], "nothing more from A");
                assert_eq!(*b_vals.borrow(), vec![1]);

                let _ = gate_b.send(());
                pump().await;
                assert_eq!(*b_vals.borrow(), vec![1, 2], "B's items arrive");
                controller.dispose();
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn watch_in_repeated_switching_never_grows_registry() {
        tokio::task::LocalSet::new()
            .run_until(async {
                ensure_executor();
                let controller = ControllerCore::<NetworkFailure>::new();
                let slot = WatchSlot::new();
                for _ in 0..5 {
                    controller.watch_in(&slot, &SlowTicker, (), |_v| {});
                    assert_eq!(controller.watches.lock().unwrap().len(), 1);
                    assert!(slot.is_active());
                }
                slot.cancel();
                assert_eq!(controller.watches.lock().unwrap().len(), 0);
                controller.dispose();
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn slot_cancel_stops_delivery_and_is_idempotent() {
        tokio::task::LocalSet::new()
            .run_until(async {
                ensure_executor();
                let controller = ControllerCore::<NetworkFailure>::new();
                let slot = WatchSlot::new();
                let (vals, cb) = sink();
                controller.watch_in(&slot, &SlowTicker, (), cb);
                let gate = SlowTicker::take_gate();
                pump().await;
                assert_eq!(*vals.borrow(), vec![1]);

                slot.cancel();
                slot.cancel();
                assert!(!slot.is_active());
                let _ = gate.send(());
                pump().await;
                assert_eq!(*vals.borrow(), vec![1]);
                controller.dispose();
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn slot_cancel_from_on_data_stops_items_already_ready() {
        tokio::task::LocalSet::new()
            .run_until(async {
                ensure_executor();
                let controller = ControllerCore::<NetworkFailure>::new();
                let (failures, listener) = collector();
                controller.failures().subscribe(listener).forget();
                let slot = Rc::new(WatchSlot::new());
                let values = Rc::new(RefCell::new(Vec::<u32>::new()));

                // `Ticker` has every item ready at once: 1..=5, then a failure.
                let (s, v) = (Rc::clone(&slot), Rc::clone(&values));
                controller.watch_in(&slot, &Ticker, 5, move |x| {
                    v.borrow_mut().push(x);
                    s.cancel();
                });
                pump().await;

                assert_eq!(*values.borrow(), vec![1], "exactly one item delivered");
                assert!(
                    failures.lock().unwrap().is_empty(),
                    "the cancelled watch emits no later failure either"
                );
                assert!(!slot.is_active());
                assert_eq!(controller.watches.lock().unwrap().len(), 0);
                controller.dispose();
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn watch_in_switch_from_on_data_silences_old_stream() {
        tokio::task::LocalSet::new()
            .run_until(async {
                ensure_executor();
                let controller = Rc::new(ControllerCore::<NetworkFailure>::new());
                let (failures, listener) = collector();
                controller.failures().subscribe(listener).forget();
                let slot = Rc::new(WatchSlot::new());
                let a_vals = Rc::new(RefCell::new(Vec::<u32>::new()));
                let b_vals = Rc::new(RefCell::new(Vec::<u32>::new()));
                let switched = Rc::new(std::cell::Cell::new(false));

                let (c, s, a, b, sw) = (
                    Rc::clone(&controller),
                    Rc::clone(&slot),
                    Rc::clone(&a_vals),
                    Rc::clone(&b_vals),
                    Rc::clone(&switched),
                );
                controller.watch_in(&slot, &Ticker, 5, move |x| {
                    a.borrow_mut().push(x);
                    if !sw.replace(true) {
                        let b = Rc::clone(&b);
                        c.watch_in(&s, &Ticker, 2, move |y| b.borrow_mut().push(y));
                    }
                });
                pump().await;

                assert_eq!(*a_vals.borrow(), vec![1], "nothing further from A");
                assert_eq!(*b_vals.borrow(), vec![1, 2], "B's items arrive");
                assert_eq!(
                    *failures.lock().unwrap(),
                    vec![NetworkFailure::new("tick lost")],
                    "only B's trailing failure is emitted"
                );
                controller.dispose();
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn watch_handle_cancel_from_on_data_stops_items_already_ready() {
        tokio::task::LocalSet::new()
            .run_until(async {
                ensure_executor();
                let controller = ControllerCore::<NetworkFailure>::new();
                let (failures, listener) = collector();
                controller.failures().subscribe(listener).forget();
                let values = Rc::new(RefCell::new(Vec::<u32>::new()));
                let holder = Rc::new(RefCell::new(None::<WatchHandle>));

                let (v, h) = (Rc::clone(&values), Rc::clone(&holder));
                let handle = controller.watch(&Ticker, 5, move |x| {
                    v.borrow_mut().push(x);
                    if let Some(handle) = h.borrow().as_ref() {
                        handle.cancel();
                    }
                });
                // The driver is not polled until the executor is pumped, so the
                // handle is in place before the first `on_data`.
                *holder.borrow_mut() = Some(handle);
                pump().await;

                assert_eq!(*values.borrow(), vec![1], "exactly one item delivered");
                assert!(failures.lock().unwrap().is_empty());
                assert_eq!(controller.watches.lock().unwrap().len(), 0);
                controller.dispose();
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn watch_in_on_disposed_controller_is_inert_and_slot_empty() {
        tokio::task::LocalSet::new()
            .run_until(async {
                ensure_executor();
                let controller = ControllerCore::<NetworkFailure>::new();
                controller.dispose();
                let slot = WatchSlot::new();
                let (vals, cb) = sink();
                controller.watch_in(&slot, &Ticker, 3, cb);
                assert_eq!(controller.watches.lock().unwrap().len(), 0);
                assert!(!slot.is_active());
                assert!(slot.held.lock().unwrap().is_none(), "slot left empty");
                pump().await;
                assert!(vals.borrow().is_empty());
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn slot_is_inactive_after_natural_end_and_watch_in_still_works() {
        tokio::task::LocalSet::new()
            .run_until(async {
                ensure_executor();
                let controller = ControllerCore::<NetworkFailure>::new();
                let slot = WatchSlot::new();
                let (vals, cb) = sink();
                controller.watch_in(&slot, &Ticker, 2, cb);
                assert!(slot.is_active(), "active until the driver finishes");
                pump().await;
                assert_eq!(*vals.borrow(), vec![1, 2]);
                assert!(!slot.is_active(), "stream ended naturally");
                slot.cancel(); // no-op on a finished watch

                // Re-using the slot after the previous watch finished is fine.
                let (vals2, cb2) = sink();
                controller.watch_in(&slot, &Ticker, 1, cb2);
                assert!(slot.is_active());
                pump().await;
                assert_eq!(*vals2.borrow(), vec![1]);
                controller.dispose();
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn slot_is_inactive_after_dispose_and_cancel_is_noop() {
        tokio::task::LocalSet::new()
            .run_until(async {
                ensure_executor();
                let controller = ControllerCore::<NetworkFailure>::new();
                let slot = WatchSlot::new();
                controller.watch_in(&slot, &SlowTicker, (), |_v| {});
                assert!(slot.is_active());
                controller.dispose();
                assert!(!slot.is_active(), "dispose aborts the held watch");
                slot.cancel();
                slot.cancel();
                assert!(!slot.is_active());

                // Switching on the disposed controller stays inert.
                controller.watch_in(&slot, &SlowTicker, (), |_v| {});
                assert!(!slot.is_active());
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn watch_after_dispose_is_inert() {
        tokio::task::LocalSet::new()
            .run_until(async {
                ensure_executor();
                let controller = ControllerCore::<NetworkFailure>::new();
                controller.dispose();

                let values = Rc::new(RefCell::new(Vec::<u32>::new()));
                let sink = Rc::clone(&values);
                let handle = controller.watch(&Ticker, 3, move |v| sink.borrow_mut().push(v));

                // Registers nothing: the disposed-controller path never spawns.
                assert_eq!(
                    controller.watches.lock().unwrap().len(),
                    0,
                    "watch on a disposed controller registers nothing"
                );

                // Delivers nothing, even after pumping the executor.
                pump().await;
                assert!(
                    values.borrow().is_empty(),
                    "no on_data after watch on a disposed controller"
                );

                // The inert handle's cancel is a harmless no-op.
                handle.cancel();
                assert_eq!(controller.watches.lock().unwrap().len(), 0);
            })
            .await;
    }

    // ---- dispose ------------------------------------------------------------

    #[test]
    fn dispose_runs_cleanups_lifo_and_is_idempotent() {
        let controller = ControllerCore::<NetworkFailure>::new();
        let order = Arc::new(Mutex::new(Vec::<i32>::new()));

        for n in [1, 2, 3] {
            let order = Arc::clone(&order);
            controller.on_dispose(move || order.lock().unwrap().push(n));
        }

        controller.dispose();
        controller.dispose(); // idempotent: cleanups run once

        assert_eq!(*order.lock().unwrap(), vec![3, 2, 1]);
    }

    #[test]
    fn is_disposed_flips_on_dispose() {
        let controller = ControllerCore::<NetworkFailure>::new();
        assert!(!controller.is_disposed());
        controller.dispose();
        assert!(controller.is_disposed());
    }

    #[test]
    fn on_dispose_after_dispose_runs_immediately() {
        let controller = ControllerCore::<NetworkFailure>::new();
        controller.dispose();

        let ran = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&ran);
        controller.on_dispose(move || flag.store(true, Ordering::SeqCst));
        assert!(ran.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn run_into_after_dispose_leaves_signal_untouched() {
        let controller = ControllerCore::<NetworkFailure>::new();
        let state = async_state_signal::<i32, NetworkFailure>();
        controller.dispose();

        let result = controller
            .run_into(&Doubler, 3, state, RunOptions::default())
            .await;
        assert_eq!(result, Ok(6), "the use case still runs");
        assert_eq!(
            state.get_untracked(),
            AsyncState::Loading,
            "signal untouched after dispose"
        );
    }

    // ---- FailureSink --------------------------------------------------------

    #[test]
    fn failure_sink_fans_out_to_all_subscribers() {
        let sink = FailureSink::<NetworkFailure>::new();
        let (a, la) = collector();
        let (b, lb) = collector();
        let _sa = sink.subscribe(la);
        let _sb = sink.subscribe(lb);

        sink.emit(&NetworkFailure::new("x"));
        assert_eq!(a.lock().unwrap().len(), 1);
        assert_eq!(b.lock().unwrap().len(), 1);
    }

    #[test]
    fn failure_sink_dropped_subscription_stops_firing() {
        let sink = FailureSink::<NetworkFailure>::new();
        let (store, listener) = collector();
        let sub = sink.subscribe(listener);

        sink.emit(&NetworkFailure::new("first"));
        assert_eq!(store.lock().unwrap().len(), 1);

        drop(sub);
        sink.emit(&NetworkFailure::new("second"));
        assert_eq!(store.lock().unwrap().len(), 1, "no fire after unsubscribe");
    }

    #[test]
    fn failure_sink_panicking_listener_is_isolated_and_does_not_poison() {
        let sink = FailureSink::<NetworkFailure>::new();

        // A panicking listener, then a well-behaved one subscribed AFTER it so
        // the good listener sits later in the same emission's snapshot order.
        let panicking = sink.subscribe(|_| panic!("listener boom"));
        let (store, listener) = collector();
        sink.subscribe(listener).forget();

        // `emit` isolates each listener via `catch_unwind`: the panic is
        // swallowed (never propagates out of `emit`) AND the listener that
        // follows the panicking one still fires in the SAME emission.
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            sink.emit(&NetworkFailure::new("x"));
        }));
        assert!(
            caught.is_ok(),
            "a panicking listener must not propagate out of emit"
        );
        assert_eq!(
            store.lock().unwrap().len(),
            1,
            "a listener after a panicking one still fires in the same emit"
        );

        // Unsubscribing the panicking listener still works (would panic on a
        // PoisonError if the mutex had been poisoned).
        drop(panicking);

        // And a further emit still delivers — the sink remains fully usable.
        sink.emit(&NetworkFailure::new("y"));
        assert_eq!(
            store.lock().unwrap().len(),
            2,
            "sink still delivers after a listener panicked"
        );
    }

    #[test]
    fn failure_sink_forgotten_subscription_keeps_firing() {
        let sink = FailureSink::<NetworkFailure>::new();
        let (store, listener) = collector();
        sink.subscribe(listener).forget();

        sink.emit(&NetworkFailure::new("a"));
        sink.emit(&NetworkFailure::new("b"));
        assert_eq!(store.lock().unwrap().len(), 2);
    }
}
