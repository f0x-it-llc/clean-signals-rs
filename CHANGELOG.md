# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.1.1] - 2026-11-28

### Added

#### `clean-signals`

- `LatestGate` and `LatestTicket`: a shared generation counter that decides
  which of several overlapping operations is the latest.
- `ControllerCore::run_latest_into`: like `run_into`, but latest-wins across
  overlapping calls sharing one `LatestGate`; a superseded call writes nothing
  and emits no failure.
- `MutationState` (`Idle | Pending | Success | Failed`) and `mutation_signal`:
  per-operation state for writes.
- `ControllerCore::run_mutation`: runs a write while tracking it in a
  `MutationState` signal and refuses (returns `None`) a second call while one
  is pending. It is cancel-safe: a call whose future is dropped, or whose use
  case panics, returns the signal from `Pending` to `Idle` on a live
  controller.
- `WatchSlot` and `ControllerCore::watch_in`: hold at most one live stream
  watch; starting a new one cancels the previous. A watch cancelled or
  replaced from inside its own `on_data` stops delivery immediately.
- `testing` module (`test_owner`, `pump`, `run_local`) behind the new, off by
  default `testing` feature (native targets only; implies `test-fixtures`).
- `Gated` fixture in the `test-fixtures` fixtures module: a parameterised use
  case a test releases explicitly.

#### `clean-signals-leptos`

- `use_polling` and `PollOptions` (`immediate()`, `pause_when_hidden()`):
  polling that awaits each call before the next tick, so requests never
  overlap. A no-op on non-wasm targets.
- `dispatch`: runs an async controller call on the client only. A no-op on
  non-wasm targets.
- `use_controller_with_load`: `use_controller` plus a one-shot client-only load
  on mount.
- `AsyncView` prop `stale_on_error`: keeps previous data visible beneath the
  error view when a refresh fails.

### Changed

- `ControllerCore::run` (and the helpers built on it) no longer retries a
  failed use case after the controller is disposed, and no longer emits that
  call's final failure; code that relied on a failure event after dispose must
  not.

## [0.1.0] - 2026-10-02

### Added

- Initial release: `clean-signals` (`Failure`, `UseCase`/`StreamUseCase`,
  `RetryPolicy`, `ActivityTracker`, `AsyncState`, `ControllerCore`) and
  `clean-signals-leptos` (`use_controller`, `AsyncView`, `use_failure_listener`,
  `use_interval`), with CSR and SSR example apps.

[0.1.1]: https://github.com/f0x-it-llc/clean-signals-rs/compare/v0.1.0...v0.1.1
[0.1.0]: https://github.com/f0x-it-llc/clean-signals-rs/releases/tag/v0.1.0
