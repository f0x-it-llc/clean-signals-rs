//! [`AsyncView`] — a declarative renderer for a controller's
//! [`AsyncState`] signal.
//!
//! Instead of hand-rolling `<Show when=… fallback=…>` plus a manual error
//! branch on every page (the per-page pattern this component replaces), a controller's
//! `RwSignal<AsyncState<T, F>>` is handed to `<AsyncView>` once and the four
//! states — loading, data, reloading, error — are mapped to views in one
//! place:
//!
//! ```rust,ignore
//! view! {
//!     <AsyncView
//!         state=controller.users
//!         children=move |users: Vec<User>| view! { <UserList users/> }.into_any()
//!         // optional overrides (sane defaults provided):
//!         loading=move || view! { <Spinner/> }
//!         error=move |f: AppFailure| view! { <Banner text=f.user_message()/> }.into_any()
//!         reloading_indicator=move || view! { <TopBar/> }
//!         // opt in to keeping stale data visible beneath a refresh error:
//!         stale_on_error=true
//!     />
//! }
//! ```

use clean_signals::{AsyncState, Failure};
use leptos::prelude::*;
use std::sync::Arc;

/// Optional error-slot closure: `Fn(F) -> impl IntoView`.
///
/// Wraps a caller-supplied error renderer so it can be stored as a concrete,
/// non-generic prop field. Constructed via `From`, so callers just pass a
/// closure — `error=move |f: AppFailure| view! { … }` — and never name this
/// type directly.
pub struct ErrorSlot<F>(Arc<dyn Fn(F) -> AnyView + Send + Sync>);

impl<F, Func, V> From<Func> for ErrorSlot<F>
where
    Func: Fn(F) -> V + Send + Sync + 'static,
    V: IntoView + 'static,
{
    fn from(f: Func) -> Self {
        ErrorSlot(Arc::new(move |failure| f(failure).into_any()))
    }
}

impl<F> ErrorSlot<F> {
    /// Renders the slot for `failure`.
    fn run(&self, failure: F) -> AnyView {
        (self.0)(failure)
    }
}

/// Renders a reactive [`AsyncState`] signal, mapping each of its four states
/// to a view.
///
/// - **`Loading`** → the `loading` slot, or a default `Loading…` div.
/// - **`Data(value)`** → `children(value)`.
/// - **`Reloading(value)`** → `children(value)` (stale data stays visible),
///   optionally preceded by the `reloading_indicator` slot.
/// - **`Error { failure, stale }`** → the `error` slot (receives the owned
///   `failure`), or a default div showing [`Failure::user_message`]. With
///   `stale_on_error=true` and `stale: Some(value)`, the error view is
///   followed by `children(value)` so a failed refresh keeps the previous
///   data visible; with `stale: None`, or the default `stale_on_error=false`,
///   only the error view is rendered.
///
/// The whole view is reactive: it re-renders whenever `state` changes.
///
/// # Clone cost
///
/// Each reactive re-render reads the signal with `state.get()`, which **clones**
/// the whole `AsyncState<T, F>` — including the contained value `T` in the
/// `Data`/`Reloading` cases. This is inherent to rendering owned children from a
/// `Signal<AsyncState<T, F>>`: the value is handed to `children(value)` by
/// value. For small `T` this is negligible, but a large `T` (e.g. a big `Vec`)
/// is copied on every re-render — put such payloads behind an `Arc` (`Data<Arc<
/// Big>>`) so each render clones only a pointer.
///
/// # Props
///
/// - `state`: the controller's state signal (accepts `RwSignal`, `Memo`,
///   `Signal`, or a `move || …` closure via `into`).
/// - `children`: `Fn(T) -> AnyView` — the data renderer. Call `.into_any()`
///   on your `view! { … }`.
/// - `loading` *(optional)*: `Fn() -> impl IntoView` shown while first
///   loading.
/// - `error` *(optional)*: `Fn(F) -> impl IntoView` shown on failure; the
///   owned failure is passed so its [`Failure::user_message`] can be shown.
/// - `reloading_indicator` *(optional)*: `Fn() -> impl IntoView` rendered
///   above the still-visible data during a refresh.
/// - `stale_on_error` *(optional, default `false`)*: when `true`, an `Error`
///   state that carries stale data renders the error view followed by
///   `children(stale)` instead of the error view alone.
#[component]
pub fn AsyncView<T, F, Ch>(
    /// The controller's reactive state signal.
    #[prop(into)]
    state: Signal<AsyncState<T, F>>,
    /// Renders the loaded value. Return `view! { … }.into_any()`.
    children: Ch,
    /// Optional override for the first-load placeholder.
    #[prop(optional, into)]
    loading: Option<ViewFn>,
    /// Optional override for the failure view; receives the owned failure.
    #[prop(optional, into)]
    error: Option<ErrorSlot<F>>,
    /// Optional indicator rendered above stale data during a refresh.
    #[prop(optional, into)]
    reloading_indicator: Option<ViewFn>,
    /// When `true`, keep stale data visible below the error on a failed
    /// refresh. Defaults to `false`.
    #[prop(optional)]
    stale_on_error: bool,
) -> impl IntoView
where
    T: Clone + Send + Sync + 'static,
    F: Failure + Clone,
    Ch: Fn(T) -> AnyView + Send + Sync + 'static,
{
    move || {
        render_state(
            state.get(),
            &children,
            loading.as_ref(),
            error.as_ref(),
            reloading_indicator.as_ref(),
            stale_on_error,
        )
    }
}

/// Maps one [`AsyncState`] snapshot to a view; the body of [`AsyncView`]'s
/// reactive closure, separated so the state mapping can be unit-tested
/// without a renderer.
fn render_state<T, F, Ch>(
    state: AsyncState<T, F>,
    children: &Ch,
    loading: Option<&ViewFn>,
    error: Option<&ErrorSlot<F>>,
    reloading_indicator: Option<&ViewFn>,
    stale_on_error: bool,
) -> AnyView
where
    F: Failure,
    Ch: Fn(T) -> AnyView,
{
    match state {
        AsyncState::Loading => match loading {
            Some(slot) => slot.run(),
            None => default_loading().into_any(),
        },
        AsyncState::Data(value) => children(value),
        AsyncState::Reloading(value) => {
            let content = children(value);
            match reloading_indicator {
                Some(slot) => (slot.run(), content).into_any(),
                None => content,
            }
        }
        AsyncState::Error { failure, stale } => {
            let error_view = match error {
                Some(slot) => slot.run(failure),
                None => default_error(&failure).into_any(),
            };
            match stale {
                Some(value) if stale_on_error => (error_view, children(value)).into_any(),
                _ => error_view,
            }
        }
    }
}

/// Default first-load placeholder (overridable via the `loading` prop).
fn default_loading() -> impl IntoView {
    view! { <div class="cs-async-loading">"Loading…"</div> }
}

/// Default failure view (overridable via the `error` prop): shows the
/// failure's user-facing message.
fn default_error<F: Failure>(failure: &F) -> impl IntoView {
    view! { <div class="cs-async-error">{failure.user_message()}</div> }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clean_signals::failure::fixtures::NetworkFailure;

    /// Compile-test: exercises every `AsyncView` prop (required + all three
    /// optional slots) so the generic `#[component]` type-checks end to end.
    /// Rendering assertions require a DOM and are out of scope (task 07).
    #[test]
    fn async_view_type_checks_with_all_slots() {
        let owner = Owner::new();
        owner.with(|| {
            let state = RwSignal::new(AsyncState::<i32, NetworkFailure>::Loading);
            let _view = view! {
                <AsyncView
                    state=state
                    children=move |n: i32| view! { <span>{n}</span> }.into_any()
                    loading=move || view! { <p>"loading"</p> }
                    error=move |f: NetworkFailure| {
                        view! { <p>{f.user_message()}</p> }.into_any()
                    }
                    reloading_indicator=move || view! { <span>"↻"</span> }
                />
            };
        });
        owner.cleanup();
    }

    /// Compile-test the minimal form: only the required `state`/`children`
    /// props, relying on the default loading/error slots.
    #[test]
    fn async_view_type_checks_with_defaults() {
        let owner = Owner::new();
        owner.with(|| {
            let state = RwSignal::new(AsyncState::<String, NetworkFailure>::Loading);
            let _view = view! {
                <AsyncView
                    state=state
                    children=move |s: String| view! { <span>{s}</span> }.into_any()
                />
            };
        });
        owner.cleanup();
    }

    /// Runs the state mapping and reports `(error slot ran, children ran
    /// with this value)`; rendering to HTML needs the `ssr` feature, so the
    /// slots record their invocations instead.
    fn run(state: AsyncState<i32, NetworkFailure>, stale_on_error: bool) -> (bool, Option<i32>) {
        use std::sync::Mutex;
        let owner = Owner::new();
        let seen = owner.with(|| {
            let error_ran = Arc::new(Mutex::new(false));
            let error_flag = Arc::clone(&error_ran);
            let data_seen = Mutex::new(None);
            let children = |n: i32| {
                *data_seen.lock().unwrap() = Some(n);
                view! { <span>{n}</span> }.into_any()
            };
            let error: ErrorSlot<NetworkFailure> = ErrorSlot::from(move |_f: NetworkFailure| {
                *error_flag.lock().unwrap() = true;
                view! { <p>"boom"</p> }
            });
            let _view = render_state(state, &children, None, Some(&error), None, stale_on_error);
            let error_ran = *error_ran.lock().unwrap();
            let data_seen = *data_seen.lock().unwrap();
            (error_ran, data_seen)
        });
        owner.cleanup();
        seen
    }

    fn error_state(stale: Option<i32>) -> AsyncState<i32, NetworkFailure> {
        AsyncState::Error {
            failure: NetworkFailure::new("net"),
            stale,
        }
    }

    #[test]
    fn stale_on_error_true_with_stale_renders_error_and_data() {
        assert_eq!(run(error_state(Some(7)), true), (true, Some(7)));
    }

    #[test]
    fn stale_on_error_true_without_stale_renders_only_error() {
        assert_eq!(run(error_state(None), true), (true, None));
    }

    #[test]
    fn stale_on_error_false_with_stale_renders_only_error() {
        assert_eq!(run(error_state(Some(7)), false), (true, None));
    }
}
