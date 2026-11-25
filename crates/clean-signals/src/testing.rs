//! Native test helpers for code built on this crate (feature `testing`).
//!
//! Testing a controller natively needs three small recipes: an active reactive
//! [`Owner`], an executor that spawned-local tasks run on, and a way to let
//! those tasks make progress. This module packages them.
//!
//! Compiled only with the `testing` cargo feature on non-wasm targets.

use std::future::Future;

use reactive_graph::owner::Owner;

/// Creates an [`Owner`] and makes it the current one.
///
/// Keep the returned value alive for the whole test, otherwise its arena is
/// torn down early. Required when `reactive_graph`'s `sandboxed-arenas`
/// feature is active (as in server-rendering feature graphs) and harmless
/// otherwise. The owner is thread-local, so use it with a current-thread
/// runtime.
///
/// ```rust
/// use clean_signals::testing::test_owner;
/// use reactive_graph::signal::RwSignal;
/// use reactive_graph::traits::{GetUntracked, Set};
///
/// let _owner = test_owner();
/// let count = RwSignal::new(0);
/// count.set(3);
/// assert_eq!(count.get_untracked(), 3);
/// ```
pub fn test_owner() -> Owner {
    let owner = Owner::new();
    owner.set();
    owner
}

/// Yields to the executor a bounded number of times so spawned-local tasks
/// (such as those driving a `watch`) make progress.
///
/// The `any_spawner` executor must already be initialised; [`run_local`] does
/// that for you.
///
/// ```rust
/// use clean_signals::testing::{pump, run_local};
///
/// run_local(async {
///     any_spawner::Executor::spawn_local(async {});
///     pump().await;
/// });
/// ```
pub async fn pump() {
    for _ in 0..8 {
        any_spawner::Executor::tick().await;
    }
}

/// Runs `fut` to completion on a fresh current-thread tokio runtime inside a
/// `LocalSet`, with the `any_spawner` executor initialised for tokio and a
/// [`test_owner`] set.
///
/// This is the one-call setup for anything that spawns local tasks, such as
/// `ControllerCore::watch`. An already-initialised executor is not an error.
///
/// ```rust
/// use clean_signals::testing::run_local;
///
/// let out = run_local(async { 1 + 1 });
/// assert_eq!(out, 2);
/// ```
pub fn run_local<Fut: Future>(fut: Fut) -> Fut::Output {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("failed to build current-thread tokio runtime");
    let local = tokio::task::LocalSet::new();
    let _ = any_spawner::Executor::init_tokio();
    let _owner = test_owner();
    local.block_on(&runtime, fut)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ControllerCore, Failure, StreamUseCase, UseCaseStream};
    use reactive_graph::signal::RwSignal;
    use reactive_graph::traits::{GetUntracked, Set};
    use std::cell::RefCell;
    use std::fmt;
    use std::rc::Rc;

    #[derive(Clone, Debug, PartialEq)]
    struct Oops;
    impl fmt::Display for Oops {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("oops")
        }
    }
    impl Failure for Oops {}

    struct Three;
    impl StreamUseCase for Three {
        type Params = ();
        type Output = u32;
        type Failure = Oops;
        fn execute(&self, _p: ()) -> UseCaseStream<u32, Oops> {
            Box::pin(futures::stream::iter(vec![Ok(1), Ok(2), Ok(3)]))
        }
    }

    #[test]
    fn signal_created_after_test_owner_works() {
        let _owner = test_owner();
        let s = RwSignal::new(1u32);
        s.set(2);
        assert_eq!(s.get_untracked(), 2);
    }

    #[test]
    fn run_local_drives_a_watch_to_completion() {
        let values = run_local(async {
            let controller = ControllerCore::<Oops>::new();
            let values = Rc::new(RefCell::new(Vec::<u32>::new()));
            let sink = Rc::clone(&values);
            let _watch = controller.watch(&Three, (), move |v| sink.borrow_mut().push(v));
            pump().await;
            controller.dispose();
            values.take()
        });
        assert_eq!(values, vec![1, 2, 3]);
    }
}
