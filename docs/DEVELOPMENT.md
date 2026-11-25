# clean-signals-rs — Development Guide

## Prerequisites

- Rust (stable toolchain, edition 2024) with the `wasm32-unknown-unknown`
  target:
  ```sh
  rustup target add wasm32-unknown-unknown
  ```
- `trunk` if you want to serve `examples/team-demo` in a browser:
  ```sh
  cargo install trunk
  ```

## Build

```sh
# Whole workspace, native
cargo build --workspace

# Core crate only, checked against the wasm target (no leptos/DOM allowed)
cargo check -p clean-signals --target wasm32-unknown-unknown

# Leptos integration crate, checked against wasm too
cargo check -p clean-signals-leptos --target wasm32-unknown-unknown
```

## Test

```sh
# Whole workspace
cargo test --workspace

# One crate
cargo test -p clean-signals

# Core crate's tests plus its shared fixtures (fake use cases/failures) used
# by the controller/leptos test suites
cargo test -p clean-signals --features test-fixtures

# The native test helpers (`clean_signals::testing`) and their doctests
cargo test -p clean-signals --features testing

# The reactive_graph/any_spawner environment-assumption suite
# (kept permanently — re-run if you bump reactive_graph/any_spawner versions)
cargo test -p clean-signals --test spike_reactive_graph
```

## Lint

```sh
cargo clippy --workspace --all-targets -- -D warnings

# test-fixtures feature must also be clippy-clean (it's real code, not test-only)
cargo clippy -p clean-signals --all-targets --features test-fixtures -- -D warnings
```

## Definition-of-done commands

Run all of these before declaring any task in this repo complete:

```sh
cargo build --workspace
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo check -p clean-signals --target wasm32-unknown-unknown
```

CI (`.github/workflows/ci.yml`) runs fmt, clippy, the tests above (including
`--features testing` and the SSR example with `--features ssr`) and three
`wasm32` checks on every push to `master` and every pull request.

## Run the example apps

### `team-demo` (CSR)

```sh
cd examples/team-demo
trunk serve --open
```

This is a CSR (client-side-rendered) Leptos app; there is no backend to run
alongside it.

### `team-demo-ssr` (SSR + hydrate)

This example ships no `cargo-leptos` config, so it is verified by compiling
both feature/target combinations plus native tests, rather than served:

```sh
cargo check -p team-demo-ssr --features ssr
cargo check -p team-demo-ssr --features hydrate --target wasm32-unknown-unknown
cargo test  -p team-demo-ssr --features ssr
```

See `examples/team-demo-ssr/src/lib.rs` rustdoc for what a full
`cargo-leptos` setup (`cargo install cargo-leptos`, a
`[package.metadata.leptos]` table, `cargo leptos watch`) would add to serve
it end to end.

## The `effects` feature gotcha

`reactive_graph::Effect::new` **silently never runs** unless the `effects`
feature is enabled on `reactive_graph` for whoever is running the code. In
this workspace:
- `clean-signals`'s own dev-dependencies enable it (needed for its test
  suite), but the *library* code in `clean-signals` does not use `Effect` at
  all — controllers are testable without the feature.
- An app pulling in `leptos` with `csr`/`hydrate` gets `effects` transitively
  from leptos, so this only bites you in a native test or tool that talks to
  `reactive_graph` directly without going through leptos or without adding
  `features = ["effects"]` itself.

If an `Effect` you created appears to do nothing, check for this first
before suspecting a logic bug.

## Driving `watch`/`spawn_local` in tests

`any_spawner::Executor::spawn_local` (what `ControllerCore::watch` uses)
panics outside a `tokio::task::LocalSet` on a current-thread runtime. Use the
`clean_signals::testing` helpers (feature `testing`) rather than assembling
that by hand — see "Testing patterns" in `docs/CODE_STANDARDS.md`. Never
sleep; `pump().await` is the deterministic wait.

## Workflow locations

- Feature plans and task breakdowns: `workflow/plans/feature/clean-signals-rs/`
  (`PLAN.md`, `TASKS.md`, `tasks/*.md`), with spike/research findings under
  its `research/` subdirectory.
- The downstream project template: `templates/AGENTS.md`.

## Troubleshooting

### `spawn_local` panics in a test
Missing the `LocalSet` + current-thread runtime — wrap the test body in
`clean_signals::testing::run_local`. A plain `#[tokio::test]` (multi-thread
flavor, no `LocalSet`) always panics on `spawn_local`.

### An `Effect` never seems to fire
See "The `effects` feature gotcha" above; also confirm you called
`Executor::tick().await` at least once after creating it.

### `cargo check --target wasm32-unknown-unknown` fails on `clean-signals`
A leptos/DOM dependency leaked into the core crate — a layer-boundary bug,
not a target-support bug. Check `Cargo.toml` and any new leptos `use`.

## Release procedure

Publishing is a manual maintainer step; nothing in CI or in an agent task
publishes or tags.

1. Run the definition-of-done commands above (plus `cargo fmt --all --
   --check`) and make sure the tree is committed.
2. Update `CHANGELOG.md` (Keep a Changelog format) and set the release
   heading's date to the actual publish date.
3. Bump `[workspace.package] version` and the `version` requirement of both
   `clean-signals` and `clean-signals-leptos` under `[workspace.dependencies]`
   in the root `Cargo.toml`.
4. `cargo publish --dry-run -p clean-signals`
5. `cargo publish -p clean-signals`
6. Wait for the crates.io index to show the new version
   (`clean-signals-leptos` cannot be verified until it does).
7. `cargo publish -p clean-signals-leptos`
8. `git tag vX.Y.Z` and `git push origin vX.Y.Z`.
