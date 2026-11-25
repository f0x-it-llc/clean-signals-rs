//! clean-signals-leptos — the Leptos 0.8 bridge for `clean-signals`.
//!
//! This is the **only** crate where the framework meets leptos rendering
//! APIs; the core [`clean_signals`] crate stays DOM-free. It supplies the
//! four helpers a presentation layer needs to drive controllers safely from
//! components:
//!
//! - [`use_controller`] — build a controller once, dispose it on unmount.
//! - [`dispatch`] — run an async controller call from an event handler,
//!   client-only (a no-op during server rendering); replaces the client-only
//!   `spawn_local` wrapper pages otherwise repeat.
//! - [`use_controller_with_load`] — [`use_controller`] plus a one-shot
//!   client-only load on mount.
//! - [`AsyncView`] — render an `AsyncState<T, F>` signal declaratively.
//! - [`use_failure_listener`] — surface a controller's failures, scoped to
//!   the component.
//! - [`use_interval`] — poll on a timer that stops when the component
//!   unmounts.
//! - [`use_polling`] — like `use_interval`, but awaits an async callback each
//!   tick so slow requests never overlap, with optional immediate first run
//!   and pause-while-hidden.
//!
//! Together they replace the hand-rolled patterns a raw-leptos page
//! accumulates (for example: raw `RwSignal`s, an inline refetch `Effect`, a
//! bespoke `spawn_local` polling loop with a manual alive-flag, and swallowed
//! errors).
//!
//! # The page-controller pattern, end to end
//!
//! A controller (view model) embeds a [`ControllerCore`](clean_signals::ControllerCore)
//! by composition and exposes its state signals; the page wires it up with the
//! helpers below. This is the "after" shape a page takes once it stops
//! repeating the hand-rolled patterns above:
//!
//! ```rust,ignore
//! use clean_signals::{async_state_signal, AsyncState, ControllerCore, RunOptions};
//! use clean_signals_leptos::{use_controller, use_failure_listener, use_polling, AsyncView, PollOptions};
//! use leptos::prelude::*;
//! use std::rc::Rc;
//! use std::time::Duration;
//!
//! // 1. A controller embedding a ControllerCore, owning its state signal.
//! struct OrdersController {
//!     core: ControllerCore<AppFailure>,
//!     orders: RwSignal<AsyncState<Vec<Order>, AppFailure>>,
//!     repo: Rc<OrdersRepo>,
//! }
//!
//! impl OrdersController {
//!     fn new(repo: Rc<OrdersRepo>) -> Self {
//!         Self { core: ControllerCore::new(), orders: async_state_signal(), repo }
//!     }
//!     async fn reload(self: Rc<Self>) {
//!         let _ = self.core
//!             .run_into(&ListOrders(self.repo.clone()), (), self.orders, RunOptions::default())
//!             .await;
//!     }
//! }
//!
//! // Expose the core so `use_controller` can dispose it.
//! impl AsRef<ControllerCore<AppFailure>> for OrdersController {
//!     fn as_ref(&self) -> &ControllerCore<AppFailure> { &self.core }
//! }
//!
//! // 2. The page: no raw signals, no inline effects, no swallowed errors.
//! #[component]
//! fn OrdersPage(repo: Rc<OrdersRepo>) -> impl IntoView {
//!     let controller = use_controller::<OrdersController, AppFailure>(move || {
//!         OrdersController::new(repo)
//!     });
//!
//!     // Surface failures once, scoped to this page.
//!     controller.with_value(|c| {
//!         use_failure_listener(c.core.failures(), move |f: AppFailure| {
//!             leptos::logging::error!("{}", f.user_message());
//!         });
//!     });
//!
//!     // Poll every 8s, awaiting each reload so slow requests never overlap;
//!     // the loop stops automatically on unmount. `try_get_value` yields `None`
//!     // once the controller is disposed, and the `Rc` is cloned out so no
//!     // borrow is held across the await.
//!     let poll = controller;
//!     use_polling(
//!         Duration::from_secs(8),
//!         PollOptions::default().pause_when_hidden(),
//!         move || {
//!             let c = poll.try_get_value();
//!             async move {
//!                 if let Some(c) = c {
//!                     c.reload().await;
//!                 }
//!             }
//!         },
//!     );
//!
//!     let orders = controller.with_value(|c| c.orders);
//!     view! {
//!         <AsyncView
//!             state=orders
//!             children=move |orders: Vec<Order>| view! { <OrderList orders/> }.into_any()
//!         />
//!     }
//! }
//! ```
//!
//! Everything is torn down deterministically when `OrdersPage` unmounts: the
//! controller is disposed (aborting in-flight work), the failure subscription
//! is dropped, and the polling loop stops.

pub mod async_view;
pub mod failure_listener;
pub mod hooks;
pub mod interval;
pub mod polling;

pub use async_view::{AsyncView, AsyncViewProps, ErrorSlot};
pub use failure_listener::use_failure_listener;
pub use hooks::{
    dispatch, expect_controller, provide_controller, use_controller, use_controller_with_load,
};
pub use interval::use_interval;
pub use polling::{PollOptions, use_polling};
