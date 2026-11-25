//! Component-scoped async polling: await each tick before scheduling the next.
//!
//! [`use_interval`](crate::use_interval) takes a synchronous callback, so a
//! page that needs to do async work has to spawn a task per tick, and a slow
//! request can overlap the next tick. [`use_polling`] instead awaits the
//! callback's future before sleeping again, so two invocations never overlap.
//!
//! On non-wasm (SSR / native) targets it is a no-op.

use std::future::Future;
use std::time::Duration;

/// Options for [`use_polling`]. Construct with [`PollOptions::default`] and the
/// builder methods rather than a struct literal.
#[derive(Clone, Copy, Debug, Default)]
pub struct PollOptions {
    /// Run the callback once before the first sleep.
    pub immediate: bool,
    /// Skip ticks while the document is hidden (for example a background tab).
    pub pause_when_hidden: bool,
}

impl PollOptions {
    /// Run the callback once immediately, before the first `period` elapses.
    ///
    /// If [`PollOptions::pause_when_hidden`] is also set and the document is
    /// hidden at that moment, the immediate call is skipped and polling
    /// continues from the first visible tick.
    #[must_use]
    pub fn immediate(mut self) -> Self {
        self.immediate = true;
        self
    }

    /// Skip ticks while the document is hidden. This also applies to the
    /// [`PollOptions::immediate`] call: if the document is hidden at start, the
    /// immediate call is skipped rather than deferred.
    #[must_use]
    pub fn pause_when_hidden(mut self) -> Self {
        self.pause_when_hidden = true;
        self
    }
}

/// Polls `f` every `period` for as long as the current component is mounted,
/// awaiting each call before the next sleep begins.
///
/// On `wasm32`, spawns one local task tied to the current component. With
/// [`PollOptions::immediate`] the callback runs first, unless the component has
/// already unmounted or [`PollOptions::pause_when_hidden`] is set and the
/// document is hidden (the immediate call is then skipped, not deferred);
/// then the task loops:
/// sleep `period`, stop if the component has unmounted, skip the tick if
/// [`PollOptions::pause_when_hidden`] is set and the document is hidden,
/// otherwise await `f()`. The unmount flag is re-checked after every await.
///
/// On non-wasm targets this is a no-op.
///
/// Each tick awaits `f()` with no timeout, so a call that never returns stalls
/// polling and keeps the task alive after unmount until it returns; callers
/// put their own timeout inside `f`.
///
/// # Example
///
/// ```rust,ignore
/// let options = PollOptions::default().immediate().pause_when_hidden();
/// use_polling(Duration::from_secs(8), options, move || {
///     let c = controller.get_value();
///     async move { c.reload().await }
/// });
/// ```
#[cfg(target_arch = "wasm32")]
pub fn use_polling<Fut>(period: Duration, options: PollOptions, f: impl Fn() -> Fut + 'static)
where
    Fut: Future<Output = ()> + 'static,
{
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    // `Arc<AtomicBool>`: `on_cleanup` requires a `Send + Sync` closure.
    let alive = Arc::new(AtomicBool::new(true));
    let flag = Arc::clone(&alive);
    leptos::prelude::on_cleanup(move || flag.store(false, Ordering::SeqCst));

    leptos::task::spawn_local(run_polling(
        period,
        options,
        move || alive.load(Ordering::SeqCst),
        document_hidden,
        f,
    ));
}

/// No-op on SSR / native targets (no client-side scope to poll).
#[cfg(not(target_arch = "wasm32"))]
pub fn use_polling<Fut>(_period: Duration, _options: PollOptions, _f: impl Fn() -> Fut + 'static)
where
    Fut: Future<Output = ()> + 'static,
{
}

/// Whether the browser document is currently hidden.
#[cfg(target_arch = "wasm32")]
fn document_hidden() -> bool {
    leptos::prelude::document().hidden()
}

/// The polling loop, factored out of [`use_polling`] so it is testable natively.
#[cfg(any(target_arch = "wasm32", test))]
async fn run_polling<A, H, F, Fut>(
    period: Duration,
    options: PollOptions,
    alive: A,
    hidden: H,
    f: F,
) where
    A: Fn() -> bool,
    H: Fn() -> bool,
    F: Fn() -> Fut,
    Fut: Future<Output = ()>,
{
    // A component that unmounted before the task was first polled gets no
    // callback at all, and a hidden document skips the immediate call (polling
    // then proceeds from the next tick).
    if options.immediate && alive() && !(options.pause_when_hidden && hidden()) {
        f().await;
    }
    loop {
        if !alive() {
            break;
        }
        clean_signals::time::sleep(period).await;
        if !alive() {
            break;
        }
        if options.pause_when_hidden && hidden() {
            continue;
        }
        f().await;
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::rc::Rc;

    const P: Duration = Duration::from_millis(1);

    /// Runs the loop with options passed through unchanged. The callback
    /// counts calls and clears `alive` after the first one. Returns
    /// `(calls, alive_checks_seen_by_first_call)`: the alive check runs once
    /// before an immediate call, but twice (loop top, after sleep) before a
    /// call that follows a sleep, so the second value reveals whether a sleep
    /// preceded the first call.
    async fn run_once(options: PollOptions, start_alive: bool, hidden: bool) -> (u32, u32) {
        let alive = Rc::new(Cell::new(start_alive));
        let calls = Rc::new(Cell::new(0u32));
        let checks = Rc::new(Cell::new(0u32));
        let checks_at_call = Rc::new(Cell::new(0u32));

        let (a_chk, k) = (alive.clone(), checks.clone());
        let (a, c, k2, kc) = (
            alive.clone(),
            calls.clone(),
            checks.clone(),
            checks_at_call.clone(),
        );
        run_polling(
            P,
            options,
            move || {
                k.set(k.get() + 1);
                a_chk.get()
            },
            move || hidden,
            move || {
                let (a, c, k2, kc) = (a.clone(), c.clone(), k2.clone(), kc.clone());
                async move {
                    if c.get() == 0 {
                        kc.set(k2.get());
                    }
                    c.set(c.get() + 1);
                    a.set(false);
                }
            },
        )
        .await;
        (calls.get(), checks_at_call.get())
    }

    #[tokio::test]
    async fn immediate_runs_before_first_sleep() {
        let (calls, checks) = run_once(PollOptions::default().immediate(), true, false).await;
        assert_eq!(calls, 1, "immediate callback ran");
        assert_eq!(checks, 1, "ran after only the pre-check, before any sleep");
    }

    #[tokio::test]
    async fn without_immediate_callback_waits_for_first_sleep() {
        let (calls, checks) = run_once(PollOptions::default(), true, false).await;
        assert_eq!(calls, 1, "callback ran after the first sleep");
        assert_eq!(
            checks, 2,
            "loop-top and post-sleep checks preceded the call"
        );
    }

    #[tokio::test]
    async fn dead_at_start_means_no_calls_even_with_immediate() {
        let (calls, _) = run_once(PollOptions::default().immediate(), false, false).await;
        assert_eq!(calls, 0);
    }

    #[tokio::test]
    async fn immediate_is_skipped_when_hidden_and_pause_when_hidden() {
        let alive = Rc::new(Cell::new(true));
        let calls = Rc::new(Cell::new(0u32));
        let hidden_polls = Rc::new(Cell::new(0u32));
        let (al, a, c, hp) = (
            alive.clone(),
            alive.clone(),
            calls.clone(),
            hidden_polls.clone(),
        );
        run_polling(
            P,
            PollOptions::default().immediate().pause_when_hidden(),
            move || al.get(),
            // Hidden for the immediate check only, visible afterwards.
            move || {
                hp.set(hp.get() + 1);
                hp.get() == 1
            },
            move || {
                let (a, c) = (a.clone(), c.clone());
                async move {
                    c.set(c.get() + 1);
                    a.set(false);
                }
            },
        )
        .await;
        assert_eq!(
            calls.get(),
            1,
            "only the first visible tick ran the callback"
        );
        assert_eq!(
            hidden_polls.get(),
            2,
            "immediate check skipped, then one tick"
        );
    }

    #[tokio::test]
    async fn callback_is_never_reentered_while_pending() {
        let alive = Rc::new(Cell::new(true));
        let active = Rc::new(Cell::new(0u32));
        let max_active = Rc::new(Cell::new(0u32));
        let calls = Rc::new(Cell::new(0u32));
        let (a, ac, mx, c) = (
            alive.clone(),
            active.clone(),
            max_active.clone(),
            calls.clone(),
        );
        let al = alive.clone();
        run_polling(
            P,
            PollOptions::default(),
            move || al.get(),
            || false,
            move || {
                let (a, ac, mx, c) = (a.clone(), ac.clone(), mx.clone(), c.clone());
                async move {
                    ac.set(ac.get() + 1);
                    mx.set(mx.get().max(ac.get()));
                    // Awaiting several sleeps spans several periods.
                    for _ in 0..3 {
                        clean_signals::time::sleep(P).await;
                    }
                    ac.set(ac.get() - 1);
                    c.set(c.get() + 1);
                    if c.get() >= 3 {
                        a.set(false);
                    }
                }
            },
        )
        .await;
        assert_eq!(calls.get(), 3);
        assert_eq!(max_active.get(), 1, "never re-entered");
    }

    #[tokio::test]
    async fn exits_when_alive_clears_during_awaited_callback() {
        let alive = Rc::new(Cell::new(true));
        let calls = Rc::new(Cell::new(0u32));
        let (a, c) = (alive.clone(), calls.clone());
        let al = alive.clone();
        run_polling(
            P,
            PollOptions::default().immediate(),
            move || al.get(),
            || false,
            move || {
                let (a, c) = (a.clone(), c.clone());
                async move {
                    c.set(c.get() + 1);
                    clean_signals::time::sleep(P).await;
                    a.set(false);
                }
            },
        )
        .await;
        assert_eq!(calls.get(), 1, "no further call after alive cleared");
    }

    #[tokio::test]
    async fn skips_while_hidden_and_resumes() {
        let alive = Rc::new(Cell::new(true));
        let hidden_polls = Rc::new(Cell::new(0u32));
        let calls = Rc::new(Cell::new(0u32));
        let (hp, c, a) = (hidden_polls.clone(), calls.clone(), alive.clone());
        let al = alive.clone();
        run_polling(
            P,
            PollOptions::default().pause_when_hidden(),
            move || al.get(),
            // Hidden for the first three ticks, then visible.
            move || {
                hp.set(hp.get() + 1);
                hp.get() <= 3
            },
            move || {
                let (c, a) = (c.clone(), a.clone());
                async move {
                    c.set(c.get() + 1);
                    a.set(false);
                }
            },
        )
        .await;
        assert_eq!(hidden_polls.get(), 4, "three skipped ticks then one run");
        assert_eq!(calls.get(), 1);
    }
}
