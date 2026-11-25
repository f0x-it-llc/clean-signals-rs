# clean-signals-rs — Code Standards

## Generic-over-`F` failures

Every framework type that touches app errors is generic over `F: Failure +
Clone` rather than a concrete error type — this is how one core crate serves
every downstream app's failure enum. Follow the same pattern in app code:
define one closed `Failure` enum per app and thread it through your own
use cases/controllers as `F`, matching exhaustively rather than
string-matching on messages.

```rust
#[derive(Clone, Debug)]
enum AppFailure { Network(String), Validation(String) }
impl Failure for AppFailure {
    fn is_retryable(&self) -> bool { matches!(self, AppFailure::Network(_)) }
}
```

Map transport/IO errors to your `Failure` enum via `From` impls at the
repository boundary — never let a raw transport error type appear in a use
case or controller signature.

## `try_*` signal writes in framework code

Any write to a signal that a controller (or the type wrapping it) does not
exclusively own for its own stack frame — i.e. any write that could race a
`dispose()` — must use `try_set`/`try_update`, never the infallible
`set`/`update`. `try_update` returns `None` on a disposed target instead of
panicking or logging; treat that as "silently do nothing", not an error to
propagate.

```rust
// BAD: panics/warns if `into` was disposed while this await was in flight
into.set(AsyncState::Data(value));

// GOOD: post-dispose write is an inert no-op
into.try_set(AsyncState::Data(value));
```

RAII `Drop` guards (e.g. an activity guard) follow the same rule: decrement
via `try_update`, and additionally check any owner-level disposed flag before
touching the signal at all.

## No sleeps outside `time::sleep`

Never call `tokio::time::sleep`, `gloo_timers` directly, or
`std::thread::sleep` in framework or app code — always go through
`clean_signals::time::sleep`, cfg-gated to the right backend per target
(`tokio::time` native, `gloo-timers` wasm). This keeps library code portable
to `wasm32`. In tests, never sleep to wait for async work to settle — drive
it deterministically instead (see Testing Patterns).

## `cfg_attr` async_trait pattern

Every async trait in this codebase (`UseCase` and any trait with async
methods) uses the same dual attribute, because `wasm32`'s single-threaded
event loop can't require `Send` futures. Use the `clean_signals::async_trait`
re-export rather than a direct `async-trait` dependency, so downstream crates
never need to pin their own:

```rust
#[cfg_attr(not(target_arch = "wasm32"), clean_signals::async_trait)]
#[cfg_attr(target_arch = "wasm32", clean_signals::async_trait(?Send))]
pub trait UseCase { /* ... */ }
```

Apply the identical pair of attributes to every `impl` block for such a
trait — a mismatch compiles on one target only, easy to miss if you don't
also check wasm.

## Naming conventions

| Element | Convention | Example |
|---------|-----------|---------|
| Use case struct | `<Verb><Object>`, one per file downstream | `GetMembers`, `UpdateMemberName` |
| Controller struct | `<Screen>Controller`, embeds `ControllerCore<F>` as a field | `MembersController` |
| Multi-value params | A small named struct, not a tuple | `struct UpdateNameParams { id: String, name: String }` |
| Parameterless use case | `NoParams` | `uc.execute(NoParams)` |
| Fixture types | `test-fixtures` feature, under a `fixtures` submodule | `crate::failure::fixtures::NetworkFailure` |

## `test-fixtures` feature

`clean-signals` gates its fake use cases and fixture failures (`Doubler`,
`Flaky`, `Slow`, `Ticker`, `NetworkFailure`, `ValidationFailure`, ...) behind
`#[cfg(any(test, feature = "test-fixtures"))]`. Downstream crates that need
them in their own tests enable the feature as a dev-dependency:

```toml
[dev-dependencies]
clean-signals = { workspace = true, features = ["test-fixtures"] }
```

Never duplicate these fixtures downstream — extend the shared `pub mod
fixtures` in `crates/clean-signals` if a new one is needed by more than one
test module.

## Race-safe controller helpers

Route these through `ControllerCore` instead of hand-rolling guards:

- **`run_latest_into` + one shared `LatestGate`** for any load that can be
  re-triggered while in flight: search, pagination, filters, selector-driven
  loads, a poll plus a manual refresh. Only the newest call writes the signal.
  The signal is written before the failure is emitted, and the ticket check
  and write are not atomic on multi-threaded runtimes (exact on single-threaded
  targets including `wasm32`). After `LatestGate::invalidate`, or when the
  newest call is dropped, nothing settles the signal: write a state yourself or
  start another call.
- **`run_mutation` + a controller-owned `MutationState`** for every write
  behind a button. `None` means refused because already `Pending`, not
  success. Write the signal only through `run_mutation`. A dropped call or a
  panicking use case returns it from `Pending` to `Idle` on a live controller
  (the write may still have happened); a dispose mid-flight leaves it
  `Pending`, so a signal belongs to the controller that runs it. A retry
  policy re-sends the write: use one only for idempotent writes.
- **`watch_in` + a `WatchSlot`** for a stream whose parameter changes; the
  previous watch is cancelled. Cancelling or replacing a watch from inside its
  own `on_data` stops delivery immediately. A `WatchSlot::cancel` from another
  thread can miss a watch being installed (exact on single-threaded targets).
- **`use_polling`, not `use_interval`,** for anything that performs a request:
  it awaits each call, so ticks never overlap.

## Anti-patterns

**BAD** — calling a use case directly from a controller method, bypassing
`ControllerCore` (loses retry, activity tracking, failure routing):
```rust
let result = self.get_members.execute(NoParams).await;
```

**GOOD** — always through `run`/`run_into`/`watch`:
```rust
let _ = self.core.run_into(&self.get_members, NoParams, self.members, RunOptions::default()).await;
```

**BAD** — a shared "catch-all" failure variant instead of a typed one per
error mode: `enum AppFailure { Unexpected(String) }`.

## Testing patterns

- Controllers and use cases are tested natively (no DOM); every use case
  gets at least a happy-path and a failure-path test.
- Never sleep to wait for async work to settle in a test; drive it
  deterministically with `clean_signals::testing::pump().await` (a bounded
  number of executor ticks) instead.
- Use `clean_signals::testing` (enable the `testing` feature as a
  dev-dependency; native targets only; implies `test-fixtures`) rather than a
  hand-written recipe: `test_owner()` sets an active `Owner` (keep it alive for
  the test), `run_local(fut)` runs a future on a current-thread runtime +
  `LocalSet` with the executor initialised (so `watch`/`spawn_local` work), and
  `pump().await` lets spawned tasks progress. A `Gated` fixture in
  `test-fixtures` holds a call open until released, for deterministic race
  tests. See `docs/DEVELOPMENT.md` for the commands.

```toml
[dev-dependencies]
clean-signals = { workspace = true, features = ["testing"] }
```
