//! [`ServerFnTeamRepo`] — the [`TeamRepository`] implementation this SSR demo
//! wires up. It is the SSR counterpart of the CSR demo's `InMemoryTeamRepo`:
//! same job (own the translation boundary), different transport. Where the CSR
//! repo called an in-process source and mapped `TransportError`, this one calls
//! the `#[server]` functions and maps [`ServerFnError`] → [`TeamFailure`] at
//! exactly one site ([`map_server_fn_error`]) — nothing above this layer knows
//! `ServerFnError` or [`MemberDto`] exist (see `templates/AGENTS.md` data
//! rules).
//!
//! The repo is stateless: the transport is the globally-registered server
//! functions, and (on the server) the store lives in Leptos context, so there
//! is nothing to inject here. The client composition root (`App` in `lib.rs`)
//! constructs it with [`ServerFnTeamRepo::new`].

use crate::failure::TeamFailure;
use crate::features::team::data::models::TeamServerError;
use crate::features::team::data::server_fns::{fetch_team, rename_member};
use crate::features::team::domain::entities::Member;
use crate::features::team::domain::repositories::TeamRepository;

/// [`TeamRepository`] backed by the `#[server]` transport in
/// [`super::server_fns`].
#[derive(Default)]
pub struct ServerFnTeamRepo;

impl ServerFnTeamRepo {
    pub fn new() -> Self {
        Self
    }
}

#[cfg_attr(not(target_arch = "wasm32"), clean_signals::async_trait)]
#[cfg_attr(target_arch = "wasm32", clean_signals::async_trait(?Send))]
impl TeamRepository for ServerFnTeamRepo {
    async fn list_members(&self) -> Result<Vec<Member>, TeamFailure> {
        let dtos = fetch_team().await.map_err(map_server_fn_error)?;
        Ok(dtos.into_iter().map(Into::into).collect())
    }

    async fn update_member_name(&self, id: String, name: String) -> Result<Member, TeamFailure> {
        let dto = rename_member(id, name).await.map_err(map_server_fn_error)?;
        Ok(dto.into())
    }
}

/// The single conversion site from the transport error to the app's failure
/// type — per `docs/CODE_STANDARDS.md`, no raw transport error may cross the
/// repository boundary.
///
/// The mapping keys off the [`TeamServerError`] *variant*, never message text
/// (per the "never string-match on error text" rule). The server reports an
/// unknown member id as the dedicated [`TeamServerError::NotFound`] outcome —
/// the SSR analogue of the CSR demo's HTTP 404 — which becomes the
/// payload-free [`TeamFailure::NotFound`]. A framework argument error
/// ([`TeamServerError::InvalidArgs`]) is a different thing — a malformed or
/// version-skewed request — and becomes a non-retryable
/// [`TeamFailure::Validation`] with fixed text. Every other transport error is
/// a transient, retryable [`TeamFailure::Network`].
fn map_server_fn_error(err: TeamServerError) -> TeamFailure {
    match err {
        TeamServerError::NotFound => TeamFailure::NotFound,
        TeamServerError::InvalidArgs => {
            TeamFailure::Validation("The request could not be understood.".to_string())
        }
        TeamServerError::Transport(msg) => TeamFailure::Network(msg),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn not_found_maps_to_non_retryable_not_found_without_id_or_server_text() {
        use clean_signals::Failure;
        let failure = map_server_fn_error(TeamServerError::NotFound);
        assert_eq!(failure, TeamFailure::NotFound);
        assert!(!failure.is_retryable());
        assert!(!failure.user_message().contains("u9"));
        assert!(!failure.to_string().contains("u9"));
    }

    #[test]
    fn argument_deserialization_error_maps_to_non_retryable_validation() {
        use clean_signals::Failure;
        use leptos::prelude::{FromServerFnError, ServerFnErrorErr};
        let err = TeamServerError::from_server_fn_error(ServerFnErrorErr::Args(
            "invalid type: expected string".to_string(),
        ));
        let failure = map_server_fn_error(err);
        assert!(matches!(failure, TeamFailure::Validation(_)));
        assert_ne!(failure, TeamFailure::NotFound);
        assert!(!failure.is_retryable());
        assert!(!failure.user_message().contains("expected string"));
    }

    #[test]
    fn missing_arg_error_maps_to_validation() {
        use leptos::prelude::{FromServerFnError, ServerFnErrorErr};
        let err =
            TeamServerError::from_server_fn_error(ServerFnErrorErr::MissingArg("id".to_string()));
        assert!(matches!(
            map_server_fn_error(err),
            TeamFailure::Validation(_)
        ));
    }

    #[test]
    fn server_error_maps_to_retryable_network() {
        use clean_signals::Failure;
        let failure = map_server_fn_error(TeamServerError::Transport(
            "temporary upstream error".to_string(),
        ));
        assert!(matches!(failure, TeamFailure::Network(_)));
        assert!(failure.is_retryable());
    }

    #[test]
    fn transport_response_error_maps_to_retryable_network() {
        use clean_signals::Failure;
        let failure =
            map_server_fn_error(TeamServerError::Transport("connection reset".to_string()));
        assert!(matches!(failure, TeamFailure::Network(_)));
        assert!(failure.is_retryable());
    }
}
