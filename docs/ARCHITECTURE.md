# clean-signals-rs — Architecture

## Overview

`clean-signals-rs` is a clean-architecture framework for Leptos 0.8 apps. It
gives use cases that return `Result`, and presentation-layer controllers that
orchestrate them with ref-counted loading, per-call retry, and
failures-as-events — built on Leptos's own reactive primitives
(`reactive_graph`), not a bespoke signals library.

## Workspace / Crate Structure

| Crate | Responsibility |
|-------|---------------|
| `crates/clean-signals` | Core framework: `Failure`, `UseCase`/`StreamUseCase`, `RetryPolicy`, `time::sleep`, `ActivityTracker`, `AsyncState`, `ControllerCore`, `LatestGate`, `MutationState`, `WatchSlot`, and the opt-in `testing` module. Reactivity-aware but DOM-free — depends on `reactive_graph`, `any_spawner`, `async-trait`, `futures`, `thiserror`, plus `tokio` (`time` feature) on non-wasm32 targets and `gloo-timers` on wasm32. The opt-in `testing` feature additionally enables `tokio/rt` and `any_spawner/tokio`; it is native-only and must not be enabled for wasm32 builds. Never imports leptos. |
| `crates/clean-signals-leptos` | Leptos 0.8 integration: component-scoped controller lifecycle (`use_controller`), `AsyncView`, failure listening, `use_polling`/`use_interval`, `dispatch`, `use_controller_with_load`. `AsyncView` takes an opt-in `stale_on_error` prop that keeps previous data visible under a failed refresh. The only crate permitted to depend on `leptos`. |
| `examples/team-demo` | CSR Leptos app exercising both crates end to end: a small team-roster feature slice. |
| `examples/team-demo-ssr` | The same team-roster feature slice as an SSR + hydrate (axum) Leptos app — demonstrates the architecture is render-mode-agnostic; see "SSR Applications" below. |

## Layer Dependencies

```
examples/team-demo
      └── crates/clean-signals-leptos
              └── crates/clean-signals
                      └── reactive_graph, any_spawner
```

Compile-time enforced: `clean-signals` has no `leptos` dependency in its
`Cargo.toml`, so any accidental leptos import fails to build. `cargo check -p
clean-signals --target wasm32-unknown-unknown` additionally proves the core
crate is portable to the browser target without pulling in DOM APIs.

## Core Abstractions

- **`Failure`** — trait every app-specific failure enum implements
  (`Debug + Display + Send + Sync + 'static`, `user_message()`,
  `is_retryable()`). Apps define one closed enum per app; there is no shared
  "unexpected failure" catch-all type (see Design Rationale).
- **`UseCase` / `StreamUseCase`** — the single-call and streaming execution
  contracts. `execute` returns `Result<Output, Failure>` directly (single-call)
  or a boxed stream of `Result` items (streaming). Async trait methods are
  `Send` on native targets and `?Send` on `wasm32` (single-threaded event
  loop) via a dual `cfg_attr`.
- **`RetryPolicy<F>`** — declarative, per-call retry: max attempts, delay,
  backoff factor, and an optional custom retry predicate (defaults to
  `Failure::is_retryable`). Pure policy math; the retry loop itself lives in
  `ControllerCore::run`.
- **`ActivityTracker`** — ref-counted "is something loading" state exposed as
  a `Memo<bool>`, incremented/decremented via an RAII `ActivityGuard` so
  overlapping operations don't cause loading-state flicker.
- **`AsyncState<T, F>`** — `Loading | Data(T) | Reloading(T) | Error{failure,
  stale}`, the signal-friendly shape controllers drive UI-bound state through.
  `Reloading` keeps the previous value visible during a refresh.
- **`ControllerCore<F: Failure + Clone>`** — the framework's centerpiece.
  Presentation-layer controllers embed one (composition, not inheritance) and
  drive their use cases exclusively through it:
  - `run` — execute a `UseCase`, apply retry, track activity, route the final
    failure (only) to the failure sink.
  - `run_into` — same, driving an `AsyncState` signal through
    Loading/Reloading → Data/Error.
  - `run_latest_into` — `run_into` guarded by a `LatestGate`: a call whose
    ticket was superseded (or invalidated) writes nothing and emits nothing,
    so overlapping loads end at the one started last. The signal is written
    before the failure is emitted. After `LatestGate::invalidate`, or when the
    newest call is dropped, nothing settles the signal: the caller writes a
    state or starts another call.
  - `run_mutation` — single-flight write tracked in a `MutationState` signal;
    returns `None` (use case not run, subscribers not notified) if the signal
    is already `Pending`, else `Some(result)`; `None` means refused, not
    success. The signal is written only through `run_mutation`. A call whose
    future is dropped, or whose use case panics, returns the signal from
    `Pending` to `Idle` on a live controller. A retry policy re-sends the
    write, so use one only for idempotent writes.
  - `watch` — subscribe a `StreamUseCase`, forwarding items to a callback;
    aborted immediately on dispose.
  - `watch_in` — `watch` into a `WatchSlot` holding at most one live watch;
    starting a new one cancels the previous. Cancelling or replacing a watch
    from inside its own `on_data` stops delivery immediately (exact on
    single-threaded targets; a cross-thread cancel may let one more item
    through).
  - `dispose` — idempotent; runs registered cleanups LIFO, aborts all watches,
    disposes the activity tracker; all framework signal writes after dispose
    are inert (see Data Flow).
- **`LatestGate` / `LatestTicket`** — shared generation counter: `begin`
  issues a ticket and stales all earlier ones, `invalidate` stales all;
  `is_current` is checked when an operation finishes. Reactive-system-agnostic.
- **`MutationState<T, F>`** — `Idle | Pending | Success(T) | Failed(F)` per
  operation (created with `mutation_signal`). `Success`/`Failed` are not locks.
  A dispose mid-flight (unlike a dropped call) leaves it `Pending`, so a
  signal belongs to the controller that runs it.
- **`WatchSlot`** — holder for at most one live `WatchHandle`.
- **`testing`** (feature `testing`, native targets only, implies
  `test-fixtures`) — `test_owner`, `pump`, `run_local`: owner, executor and
  deterministic pump for native controller tests.
- **`FailureSink<F>`** — dependency-free callback registry (no broadcast
  channel); `subscribe` returns an RAII `Subscription` that removes itself on
  drop.

## Data Flow

1. A repository (app-owned, outside this framework) performs I/O and maps
   transport errors to the app's `Failure` enum via `From` at the boundary.
2. A `UseCase`/`StreamUseCase` calls the repository and returns
   `Result<Output, Failure>` (or a stream of them) — no exceptions cross this
   line.
3. A controller's `ControllerCore` calls the use case through `run`/`run_into`/
   `watch`, which layers on activity tracking, retry, and failure routing.
4. `run_into` drives an `AsyncState<T, F>` signal that UI code reads
   reactively (`run_latest_into` latest-wins, `run_mutation` into a
   `MutationState`); `watch`/`watch_in` drive an arbitrary callback per stream
   item.
5. Post-dispose: `ControllerCore` and the signals it owns use `try_set`/
   `try_update` so any write racing a teardown (an in-flight `.await`
   completing after `dispose()`) becomes a silent no-op instead of a panic.
   The retry loop in `run` also stops once the controller is disposed, rather
   than sleeping and re-executing, and a disposed controller emits no final
   failure.

## Design Rationale

- **App-defined failure types, not a shared catch-all.** Every framework type
  is generic over `F: Failure` rather than one built-in error type, so apps
  get a single closed, exhaustively-matchable `Failure` enum instead of
  falling back to string-matching an "unexpected failure" variant.
- **`std::result::Result` everywhere.** No custom result/success/failure
  union type; `ResultExt::to_async_state()` bridges a `Result` straight into
  `AsyncState`.
- **Composition, not inheritance, for controllers.** App controllers *embed*
  a `ControllerCore<F>` field; Rust has no base-class mechanism for this
  shape.
- **`Memo`-based core, `Effect` kept out.** `reactive_graph::Effect` requires
  the `effects` feature plus a `LocalSet`-driven executor; core uses `Memo`
  and explicit methods so controllers stay testable without that feature.
  Effect-style render glue lives in `clean-signals-leptos` instead.
- **Failure fan-out without a channel dependency.** `FailureSink` (see Core
  Abstractions) is a plain callback registry, not a broadcast channel —
  keeps the core crate free of an async-channel dependency.
- **Cancellation is explicit, not token-based.** A watch ends through
  `WatchHandle::cancel`, replacement or `WatchSlot::cancel` (`watch_in`), or
  the owning controller's `dispose`; dropping a `WatchHandle` does not cancel
  it. There is no cancellation-token type to thread through call sites.

## SSR Applications

`examples/team-demo-ssr` ports `examples/team-demo`'s team-roster feature
slice to a Leptos SSR + hydrate (axum) app. The domain and presentation
layers — entities, repository trait, use cases, controller, pages — are
identical to the CSR version; only the composition roots and the data
layer's transport change.

- **Two cfg-gated composition roots.** A server root (`#[cfg(feature =
  "ssr")]`, axum + `leptos_axum`) constructs server-side infra (an in-memory
  store, here) and serves the app; a client root (a plain component,
  rendered inside the server's HTML shell and hydrated via `#[cfg(feature =
  "hydrate")]`) constructs the repository and mounts the same page component
  used by both server render and client hydration.
- **Repository transport.** The data layer's repository implementation calls
  Leptos server functions (`#[server]`) instead of an in-process source; on
  the client build the macro compiles them to an HTTP call, on the server
  build to an in-process call. Exactly one conversion site maps
  `ServerFnError` to the app's `Failure` type — the same transport-error
  boundary discipline as the CSR demo.
- **Initial-load strategy (SSR-shell).** The controller's initial load fires
  on the client only through `use_controller_with_load` (`dispatch` is a
  no-op on non-wasm targets, so it needs no feature gate) —
  the server renders the `AsyncState::Loading` shell and never touches the
  transport, since effects/loads don't run during a synchronous SSR render.
  That keeps the server-rendered HTML identical to what the
  freshly-hydrated client produces, so there is no hydration mismatch.
- **Non-goal:** bridging first-paint server data into the initial
  `AsyncState` via a `Resource` (so the server-rendered HTML already carries
  real data instead of the loading shell) is deliberately out of scope until
  an app needs it — YAGNI.

See `examples/team-demo` (CSR) and `examples/team-demo-ssr` (SSR + hydrate)
for the concrete diff.

## Key Types

| Type | Purpose |
|------|---------|
| `Failure` (trait) | App failure contract: message + retryability |
| `UseCase` / `StreamUseCase` (traits) | Single-call / streaming execution contract |
| `RetryPolicy<F>` | Declarative per-call retry policy |
| `ActivityTracker` / `ActivityGuard` | Ref-counted loading state |
| `AsyncState<T, F>` | UI-bound async data enum |
| `ControllerCore<F>` | Owns activity, failures, cleanups; exposes `run`/`run_into`/`run_latest_into`/`run_mutation`/`watch`/`watch_in`/`dispose` |
| `LatestGate` / `LatestTicket` | Latest-wins guard for overlapping loads |
| `MutationState<T, F>` | Per-write `Idle`/`Pending`/`Success`/`Failed` state |
| `WatchSlot` | Holds at most one live stream watch |
| `testing` (`test_owner`, `pump`, `run_local`) | Native test helpers behind the `testing` feature |
| `PollOptions` / `use_polling` | Leptos: awaited, non-overlapping polling |
| `dispatch` / `use_controller_with_load` | Leptos: client-only controller call / load on mount |
| `FailureSink<F>` / `Subscription` | Failure event fan-out with RAII unsubscribe |
| `RunOptions<F>` | Per-call knobs: retry policy, activity tracking, failure emission |

See `docs/CODE_STANDARDS.md` for conventions and `docs/DEVELOPMENT.md` for
build/test commands.
