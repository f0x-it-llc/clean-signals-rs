//! Wire-format DTOs. Unlike the CSR demo's `MemberRow` (a fake in-process
//! row), this DTO actually crosses a process boundary — it is the payload the
//! `#[server]` functions (de)serialize over HTTP — so it derives `serde`. The
//! domain [`Member`] entity still never touches serde or the wire (see
//! `templates/AGENTS.md` data rules).

use crate::features::team::domain::entities::Member;
use leptos::prelude::{FromServerFnError, ServerFnErrorErr};
use leptos::server_fn::codec::JsonEncoding;
use serde::{Deserialize, Serialize};

/// Wire representation of a member, as the server functions hand it back and
/// forth. Never leaves the data layer — the repository converts it to the
/// domain [`Member`] at the boundary.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct MemberDto {
    pub id: String,
    pub name: String,
    pub role: String,
    pub email: String,
}

/// The typed error that crosses the server-function boundary. Each outcome the
/// repository must tell apart is its own variant, so the mapping to
/// `TeamFailure` never inspects message text.
///
/// - [`Self::NotFound`] is the *application* outcome "no such member" — the
///   server returns it deliberately, and it carries no payload.
/// - [`Self::InvalidArgs`] is raised by the framework itself when a request's
///   arguments are missing or fail to deserialize (a malformed or
///   version-skewed request). It is deliberately a different variant from
///   `NotFound`.
/// - [`Self::Transport`] covers every other transport or server failure and is
///   treated as transient.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TeamServerError {
    NotFound,
    InvalidArgs,
    Transport(String),
}

impl FromServerFnError for TeamServerError {
    type Encoder = JsonEncoding;

    fn from_server_fn_error(value: ServerFnErrorErr) -> Self {
        match value {
            ServerFnErrorErr::Args(_) | ServerFnErrorErr::MissingArg(_) => Self::InvalidArgs,
            other => Self::Transport(other.to_string()),
        }
    }
}

impl From<MemberDto> for Member {
    fn from(dto: MemberDto) -> Self {
        Member {
            id: dto.id,
            name: dto.name,
            role: dto.role,
            email: dto.email,
        }
    }
}

impl From<Member> for MemberDto {
    fn from(member: Member) -> Self {
        MemberDto {
            id: member.id,
            name: member.name,
            role: member.role,
            email: member.email,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn member_dto_converts_to_domain_entity() {
        let dto = MemberDto {
            id: "u1".to_string(),
            name: "Ava Chen".to_string(),
            role: "Mobile Engineer".to_string(),
            email: "ava@team.dev".to_string(),
        };
        let member: Member = dto.into();
        assert_eq!(member.id, "u1");
        assert_eq!(member.name, "Ava Chen");
    }

    #[test]
    fn framework_argument_errors_become_invalid_args_not_not_found() {
        let args = TeamServerError::from_server_fn_error(ServerFnErrorErr::Args("bad".into()));
        let missing =
            TeamServerError::from_server_fn_error(ServerFnErrorErr::MissingArg("id".into()));
        assert_eq!(args, TeamServerError::InvalidArgs);
        assert_eq!(missing, TeamServerError::InvalidArgs);
    }

    #[test]
    fn other_framework_errors_become_transport() {
        let err = TeamServerError::from_server_fn_error(ServerFnErrorErr::Request("x".into()));
        assert!(matches!(err, TeamServerError::Transport(_)));
    }

    #[test]
    fn member_round_trips_through_dto() {
        let member = Member {
            id: "u1".to_string(),
            name: "Ava Chen".to_string(),
            role: "Mobile Engineer".to_string(),
            email: "ava@team.dev".to_string(),
        };
        let dto: MemberDto = member.clone().into();
        let back: Member = dto.into();
        assert_eq!(member, back);
    }
}
