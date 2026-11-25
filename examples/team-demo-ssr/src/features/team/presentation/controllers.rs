//! [`TeamController`] — the team list screen's view model. Embeds a
//! [`ControllerCore`] by composition (see `templates/AGENTS.md` controller
//! rules) and owns every signal the page reads.

use crate::failure::TeamFailure;
use crate::features::team::domain::entities::Member;
use crate::features::team::domain::repositories::TeamRepository;
use crate::features::team::domain::use_cases::{LoadTeam, UpdateMember, UpdateMemberParams};
use clean_signals::{
    AsyncState, ControllerCore, FailureSink, MutationState, NoParams, RetryPolicy, RunOptions,
    async_state_signal, mutation_signal,
};
// `reactive_graph` isn't a direct dependency of this crate — its signal
// types and traits are reached the same way the `clean-signals-leptos`
// crate-doc example does, through named (non-wildcard) imports from
// `leptos::prelude`, which re-exports them. Deliberately *not*
// `leptos::prelude::*`: that would also pull in `view!`/`IntoView`
// render-macros, which `templates/AGENTS.md` controller rules forbid here.
use leptos::prelude::{Get, Memo, RwSignal, Update};
use std::sync::Arc;
use std::time::Duration;

/// View model for the team list screen.
///
/// Fine-grained state: [`Self::members`] holds the async list, [`Self::query`]
/// the search text, [`Self::filtered`] is derived from both, and
/// [`Self::rename_state`] tracks the in-flight rename — only widgets reading
/// the signal that actually changed rebuild.
pub struct TeamController {
    core: ControllerCore<TeamFailure>,
    load_team: LoadTeam,
    update_member: UpdateMember,
    /// The member list through its load lifecycle (loading / data / error).
    pub members: RwSignal<AsyncState<Vec<Member>, TeamFailure>>,
    /// Search box text (name or role).
    pub query: RwSignal<String>,
    /// Members matching [`Self::query`]; empty while [`Self::members`] has no
    /// value yet.
    pub filtered: Memo<Vec<Member>>,
    /// Outcome of the rename operation. `Pending` while a rename is in
    /// flight (the page disables its save control on it); owned by this
    /// controller, because a mutation signal must not outlive or be shared
    /// across controllers.
    pub rename_state: RwSignal<MutationState<Member, TeamFailure>>,
}

impl TeamController {
    pub fn new(repo: Arc<dyn TeamRepository + Send + Sync>) -> Self {
        let members = async_state_signal::<Vec<Member>, TeamFailure>();
        let query = RwSignal::new(String::new());
        let filtered = Memo::new(move |_: Option<&Vec<Member>>| {
            let Some(all) = members.get().value().cloned() else {
                return Vec::new();
            };
            let needle = query.get().trim().to_lowercase();
            if needle.is_empty() {
                return all;
            }
            all.into_iter()
                .filter(|m| {
                    m.name.to_lowercase().contains(&needle)
                        || m.role.to_lowercase().contains(&needle)
                })
                .collect()
        });

        Self {
            core: ControllerCore::new(),
            load_team: LoadTeam::new(Arc::clone(&repo)),
            update_member: UpdateMember::new(repo),
            members,
            query,
            filtered,
            rename_state: mutation_signal::<Member, TeamFailure>(),
        }
    }

    /// Loads the member list. The composition root's fake backend fails the
    /// first two calls with a retryable `TeamFailure::Network`; this policy
    /// absorbs them transparently.
    pub async fn load(&self) {
        let _ = self
            .core
            .run_into(
                &self.load_team,
                NoParams,
                self.members,
                RunOptions {
                    retry: RetryPolicy::new(3, Duration::from_millis(200)).with_backoff(2.0),
                    ..Default::default()
                },
            )
            .await;
    }

    /// Renames a member. Single-flight: while a rename is pending
    /// ([`Self::rename_state`]), a further call is refused and does nothing.
    /// Validation failures (empty/too-short name) are non-retryable and
    /// surface on [`Self::failures`] like any other failure — the caller never
    /// needs to inspect a `Result`, only to read [`Self::rename_state`].
    pub async fn rename(&self, id: String, name: String) {
        let result = self
            .core
            .run_mutation(
                &self.update_member,
                UpdateMemberParams { id, name },
                self.rename_state,
                RunOptions::default(),
            )
            .await;

        // The failure path was already routed to the failure sink by
        // `run_mutation`; here we only react to success by patching the
        // already-loaded list in place. `None` means the call was refused.
        if let Some(Ok(updated)) = result {
            self.members.try_update(|state| {
                if let AsyncState::Data(all) | AsyncState::Reloading(all) = state
                    && let Some(existing) = all.iter_mut().find(|m| m.id == updated.id)
                {
                    *existing = updated;
                }
            });
        }
    }

    /// The controller's failure event sink. The page subscribes once, near
    /// the feature's UI root, to surface failures (see
    /// `clean_signals_leptos::use_failure_listener`).
    pub fn failures(&self) -> &FailureSink<TeamFailure> {
        self.core.failures()
    }
}

impl AsRef<ControllerCore<TeamFailure>> for TeamController {
    fn as_ref(&self) -> &ControllerCore<TeamFailure> {
        &self.core
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use clean_signals::Failure;
    use clean_signals::testing::{pump, run_local};
    use leptos::prelude::{GetUntracked, Set};
    use std::rc::Rc;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU32, Ordering};
    use tokio::sync::Notify;

    /// A fake repository whose `list_members` fails a configurable number of
    /// times before succeeding — proves the controller's retry policy
    /// absorbs exactly that many failures. `update_member_name` counts its
    /// calls and waits on `gate` so a test can hold a rename in flight.
    struct FlakyRepo {
        fail_times: u32,
        attempts: AtomicU32,
        updates: AtomicU32,
        gate: Option<Notify>,
        members: Vec<Member>,
    }

    fn member(id: &str, name: &str) -> Member {
        Member {
            id: id.to_string(),
            name: name.to_string(),
            role: "Mobile Engineer".to_string(),
            email: format!("{id}@team.dev"),
        }
    }

    impl FlakyRepo {
        fn new(fail_times: u32) -> Self {
            Self {
                fail_times,
                attempts: AtomicU32::new(0),
                updates: AtomicU32::new(0),
                gate: None,
                members: vec![
                    member("u1", "Ava Chen"),
                    member("u2", "Bruno Costa"),
                    member("u3", "Chidi Okafor"),
                ],
            }
        }

        /// A repo whose renames block until the gate is notified.
        fn gated() -> Self {
            Self {
                gate: Some(Notify::new()),
                ..Self::new(0)
            }
        }
    }

    #[cfg_attr(not(target_arch = "wasm32"), clean_signals::async_trait)]
    #[cfg_attr(target_arch = "wasm32", clean_signals::async_trait(?Send))]
    impl TeamRepository for FlakyRepo {
        async fn list_members(&self) -> Result<Vec<Member>, TeamFailure> {
            let attempt = self.attempts.fetch_add(1, Ordering::SeqCst) + 1;
            if attempt <= self.fail_times {
                Err(TeamFailure::Network("temporary upstream error".to_string()))
            } else {
                Ok(self.members.clone())
            }
        }

        async fn update_member_name(
            &self,
            id: String,
            name: String,
        ) -> Result<Member, TeamFailure> {
            self.updates.fetch_add(1, Ordering::SeqCst);
            if let Some(gate) = &self.gate {
                gate.notified().await;
            }
            Ok(member(&id, &name))
        }
    }

    #[test]
    fn load_absorbs_two_flaky_failures_then_succeeds() {
        run_local(async {
            let repo = Arc::new(FlakyRepo::new(2));
            let controller =
                TeamController::new(Arc::clone(&repo) as Arc<dyn TeamRepository + Send + Sync>);

            controller.load().await;

            assert_eq!(
                repo.attempts.load(Ordering::SeqCst),
                3,
                "retry absorbed exactly 2 failures"
            );
            assert!(controller.members.get_untracked().has_value());
            controller.core.dispose();
        });
    }

    #[test]
    fn filtered_memo_narrows_on_query_change() {
        run_local(async {
            let repo: Arc<dyn TeamRepository + Send + Sync> = Arc::new(FlakyRepo::new(0));
            let controller = TeamController::new(repo);
            controller.load().await;

            assert_eq!(
                controller.filtered.get_untracked().len(),
                3,
                "unfiltered shows all"
            );

            controller.query.set("bruno".to_string());
            let filtered = controller.filtered.get_untracked();
            assert_eq!(filtered.len(), 1);
            assert_eq!(filtered[0].id, "u2");

            controller.query.set("nonexistent".to_string());
            assert!(controller.filtered.get_untracked().is_empty());

            controller.core.dispose();
        });
    }

    #[test]
    fn rename_with_empty_name_surfaces_validation_failure_via_sink() {
        run_local(async {
            let repo: Arc<dyn TeamRepository + Send + Sync> = Arc::new(FlakyRepo::new(0));
            let controller = TeamController::new(repo);

            let failures = Arc::new(Mutex::new(Vec::<TeamFailure>::new()));
            let sink = Arc::clone(&failures);
            controller
                .failures()
                .subscribe(move |f: &TeamFailure| sink.lock().unwrap().push(f.clone()))
                .forget();

            controller.rename("u1".to_string(), "   ".to_string()).await;

            {
                let captured = failures.lock().unwrap();
                assert_eq!(captured.len(), 1);
                assert_eq!(
                    captured[0],
                    TeamFailure::Validation("Name cannot be empty.".to_string())
                );
                assert!(!captured[0].is_retryable());
            }
            assert_eq!(
                controller.rename_state.get_untracked().failure(),
                Some(&TeamFailure::Validation(
                    "Name cannot be empty.".to_string()
                ))
            );

            controller.core.dispose();
        });
    }

    #[test]
    fn rename_success_patches_the_loaded_list_in_place() {
        run_local(async {
            let repo = Arc::new(FlakyRepo::new(0));
            let controller =
                TeamController::new(Arc::clone(&repo) as Arc<dyn TeamRepository + Send + Sync>);
            controller.load().await;

            controller
                .rename("u2".to_string(), "New Name".to_string())
                .await;

            let members = controller.members.get_untracked();
            let updated = members
                .value()
                .unwrap()
                .iter()
                .find(|m| m.id == "u2")
                .unwrap();
            assert_eq!(updated.name, "New Name");
            assert!(controller.rename_state.get_untracked().value().is_some());
            controller.core.dispose();
        });
    }

    #[test]
    fn second_rename_while_pending_does_not_call_the_repository() {
        run_local(async {
            let repo = Arc::new(FlakyRepo::gated());
            let controller = Rc::new(TeamController::new(
                Arc::clone(&repo) as Arc<dyn TeamRepository + Send + Sync>
            ));
            controller.load().await;

            let first = {
                let c = Rc::clone(&controller);
                tokio::task::spawn_local(async move {
                    c.rename("u1".to_string(), "First Name".to_string()).await;
                })
            };
            pump().await;
            assert!(controller.rename_state.get_untracked().is_pending());
            assert_eq!(repo.updates.load(Ordering::SeqCst), 1);

            // Refused: resolves immediately and never reaches the repository.
            controller
                .rename("u2".to_string(), "Second Name".to_string())
                .await;
            assert_eq!(repo.updates.load(Ordering::SeqCst), 1);
            assert!(controller.rename_state.get_untracked().is_pending());

            repo.gate.as_ref().unwrap().notify_one();
            first.await.unwrap();

            assert_eq!(repo.updates.load(Ordering::SeqCst), 1);
            assert!(controller.rename_state.get_untracked().value().is_some());
            let members = controller.members.get_untracked();
            let all = members.value().unwrap();
            assert_eq!(
                all.iter().find(|m| m.id == "u1").unwrap().name,
                "First Name"
            );
            assert_eq!(
                all.iter().find(|m| m.id == "u2").unwrap().name,
                "Bruno Costa"
            );
            controller.core.dispose();
        });
    }
}
