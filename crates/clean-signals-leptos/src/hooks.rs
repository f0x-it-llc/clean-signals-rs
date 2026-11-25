//! Component-scoped controller lifecycle.
//!
//! [`use_controller`] ties an app controller's lifetime to the current
//! reactive owner: it is built once when the component mounts and
//! [`ControllerCore::dispose`]d exactly once when the component unmounts —
//! replacing the manual `StoredValue` + `on_cleanup` juggling pages
//! otherwise hand-roll.
//!
//! [`provide_controller`] / [`expect_controller`] are thin context wrappers
//! for *app-scoped* controllers that outlive any single page. Controllers
//! placed in context are **never** disposed by the pages that read them; the
//! provider owns their lifecycle.

use std::future::Future;
use std::rc::Rc;

use clean_signals::{ControllerCore, Failure};
use leptos::prelude::*;

/// Constructs an app controller once and disposes it on owner cleanup.
///
/// `factory` runs a single time (when the owning component mounts). The
/// controller is stored in a component-scoped [`StoredValue`] and its
/// embedded [`ControllerCore`] is [`dispose`](ControllerCore::dispose)d via
/// [`on_cleanup`] when the component unmounts — aborting in-flight `watch`es,
/// running registered teardowns, and releasing owned signals.
///
/// The controller is wrapped in an [`Rc`] so it can be read out of the
/// [`StoredValue`] as a cheap `Clone` handle. Read it in `view!` closures with
/// `.get_value()` (yields an `Rc<C>`, which derefs to `C`) or
/// `.with_value(|c| …)`. The cleanup closure captures the `StoredValue` handle
/// (which is `Send + Sync`, as [`on_cleanup`] requires) and disposes through
/// it; reactive cleanups run before stored values are torn down, so the
/// handle is still live at that point.
///
/// # Type parameters
///
/// - `C`: the app controller, which must expose its [`ControllerCore`] via
///   `AsRef` (`impl AsRef<ControllerCore<F>> for MyController`).
/// - `F`: the app's [`Failure`] type.
///
/// # Example
///
/// ```rust,ignore
/// let controller = use_controller::<UsersController, AppFailure>(|| {
///     UsersController::new(repo)
/// });
/// // in view: controller.with_value(|c| c.load());
/// ```
pub fn use_controller<C, F>(factory: impl FnOnce() -> C) -> StoredValue<Rc<C>, LocalStorage>
where
    C: AsRef<ControllerCore<F>> + 'static,
    F: Failure + Clone,
{
    let stored = StoredValue::new_local(Rc::new(factory()));
    on_cleanup(move || {
        // Cleanups run before stored values are disposed, so the handle is
        // still live here; `try_with_value` is a belt-and-braces guard.
        let _ = stored.try_with_value(|controller| (**controller).as_ref().dispose());
    });
    stored
}

/// Runs an async controller call on the client only, once.
///
/// Pages that call an async controller method from an event handler or on
/// mount otherwise repeat the same client-only `spawn_local` wrapper that
/// reads the controller handle and bails out if the component is gone.
/// `dispatch` provides that wrapper once.
///
/// On `wasm32` it spawns a local task that reads `controller` with
/// `try_get_value` (the borrow is not held across an await). If the
/// component has already been disposed the task does nothing; otherwise it
/// awaits `f(controller)`.
///
/// On non-wasm targets it is a **no-op**: `f` is never invoked, so nothing
/// fires during server rendering.
///
/// # Example
///
/// ```rust,ignore
/// let controller = use_controller::<UsersController, AppFailure>(|| {
///     UsersController::new(repo)
/// });
/// let on_click = move |_| dispatch(controller, |c| async move { c.reload().await });
/// ```
#[cfg(target_arch = "wasm32")]
pub fn dispatch<C, Fut>(
    controller: StoredValue<Rc<C>, LocalStorage>,
    f: impl FnOnce(Rc<C>) -> Fut + 'static,
) where
    C: 'static,
    Fut: Future<Output = ()> + 'static,
{
    leptos::task::spawn_local(async move {
        if let Some(c) = controller.try_get_value() {
            f(c).await;
        }
    });
}

/// Runs an async controller call on the client only, once.
///
/// Non-wasm build: a no-op that never invokes `f`, so nothing fires during
/// server rendering. See the `wasm32` build for the full behaviour.
#[cfg(not(target_arch = "wasm32"))]
pub fn dispatch<C, Fut>(
    _controller: StoredValue<Rc<C>, LocalStorage>,
    _f: impl FnOnce(Rc<C>) -> Fut + 'static,
) where
    C: 'static,
    Fut: Future<Output = ()> + 'static,
{
}

/// [`use_controller`] plus a one-shot client-only load on mount.
///
/// Builds the controller exactly as [`use_controller`] does (same bounds,
/// same disposal on owner cleanup), then calls [`dispatch`] once with
/// `load`. On the server `load` never runs.
///
/// # Example
///
/// ```rust,ignore
/// let controller = use_controller_with_load::<UsersController, AppFailure, _>(
///     || UsersController::new(repo),
///     |c| async move { c.reload().await },
/// );
/// ```
pub fn use_controller_with_load<C, F, Fut>(
    factory: impl FnOnce() -> C,
    load: impl FnOnce(Rc<C>) -> Fut + 'static,
) -> StoredValue<Rc<C>, LocalStorage>
where
    C: AsRef<ControllerCore<F>> + 'static,
    F: Failure + Clone,
    Fut: Future<Output = ()> + 'static,
{
    let stored = use_controller::<C, F>(factory);
    dispatch(stored, load);
    stored
}

/// Provides an app-scoped controller through leptos context.
///
/// Use this for controllers whose lifetime spans the whole app (or a large
/// subtree) rather than a single page. The provider is responsible for
/// disposal; pages that [`expect_controller`] must **not** dispose it.
///
/// Controllers are typically shared as `Arc<C>` (leptos context requires
/// `Send + Sync`, so use `Arc`, not `Rc`, for app-scoped controllers) so
/// [`expect_controller`] can hand out cheap clones.
pub fn provide_controller<C: Send + Sync + 'static>(controller: C) {
    provide_context(controller);
}

/// Retrieves an app-scoped controller previously supplied by
/// [`provide_controller`].
///
/// Panics if no controller of type `C` is in context (the same contract as
/// leptos [`expect_context`]). Pages must **not** dispose the returned
/// controller — the provider owns its lifecycle.
pub fn expect_controller<C: Clone + 'static>() -> C {
    expect_context::<C>()
}

#[cfg(test)]
mod tests {
    use super::*;
    use clean_signals::failure::fixtures::NetworkFailure;

    /// A minimal app controller embedding a [`ControllerCore`] by composition.
    struct TestController {
        core: ControllerCore<NetworkFailure>,
    }

    impl TestController {
        fn new() -> Self {
            Self {
                core: ControllerCore::new(),
            }
        }
    }

    impl AsRef<ControllerCore<NetworkFailure>> for TestController {
        fn as_ref(&self) -> &ControllerCore<NetworkFailure> {
            &self.core
        }
    }

    #[test]
    fn use_controller_disposes_on_owner_cleanup() {
        let owner = Owner::new();
        // Build under the owner and keep an Rc handle to observe disposal
        // after the owner is torn down.
        let handle = owner.with(|| {
            let stored = use_controller::<TestController, NetworkFailure>(TestController::new);
            stored.get_value()
        });

        assert!(
            !handle.core.is_disposed(),
            "controller is live while the owner is alive"
        );

        owner.cleanup();

        assert!(
            handle.core.is_disposed(),
            "owner cleanup disposes the controller"
        );
    }

    #[test]
    fn use_controller_with_load_builds_once_and_disposes() {
        use std::cell::Cell;
        let built = Rc::new(Cell::new(0u32));
        let owner = Owner::new();
        let b = Rc::clone(&built);
        let handle = owner.with(|| {
            let stored = use_controller_with_load::<TestController, NetworkFailure, _>(
                move || {
                    b.set(b.get() + 1);
                    TestController::new()
                },
                |_c| async {},
            );
            stored.get_value()
        });

        assert_eq!(built.get(), 1, "factory runs exactly once");
        assert!(!handle.core.is_disposed(), "live while owner is alive");
        owner.cleanup();
        assert!(handle.core.is_disposed(), "owner cleanup disposes it");
    }

    #[test]
    fn dispatch_is_noop_on_non_wasm() {
        use std::cell::Cell;
        let called = Rc::new(Cell::new(false));
        let owner = Owner::new();
        let c = Rc::clone(&called);
        owner.with(|| {
            let stored = StoredValue::new_local(Rc::new(TestController::new()));
            dispatch(stored, move |_c| async move {
                c.set(true);
            });
        });
        assert!(!called.get(), "closure is not invoked off wasm32");
        owner.cleanup();
    }

    #[test]
    fn provide_and_expect_controller_round_trip() {
        use std::sync::Arc;

        let owner = Owner::new();
        owner.with(|| {
            // App-scoped controllers go through leptos context, which requires
            // `Send + Sync` — so `Arc`, not `Rc`.
            let controller = Arc::new(TestController::new());
            provide_controller(Arc::clone(&controller));

            let fetched = expect_controller::<Arc<TestController>>();
            assert!(!fetched.core.is_disposed());
            // Context hands out a clone of the same Arc.
            assert!(Arc::ptr_eq(&controller, &fetched));
        });
        owner.cleanup();
    }
}
