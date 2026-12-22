// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

//! The one status a service returns when its own backend fails.

use tonic::Status;

// One definition, shared with the scheduler service (a lower crate than this one).
pub(crate) use plexspaces_scheduler::internal_failure;

/// What a caller is told about a scope violation: it never names the other scope.
pub(crate) const SCOPE_VIOLATION_MESSAGE: &str = "actor is not accessible in this scope";

/// The status of a failed [`ActorFactory`](plexspaces_actor::ActorFactory) call: a refusal keeps
/// its own code (cap, missing class, scope, gone), anything else is [`internal_failure`].
///
/// The refusal texts are fixed or name only the caller's own input, so they may be shown.
pub(crate) fn factory_status(
    operation: &str,
    error: &plexspaces_actor::ActorFactoryError,
) -> Status {
    use plexspaces_actor::ActorFactoryError as E;
    match error {
        E::LimitReached(text) => Status::resource_exhausted(*text),
        E::ClassNotRegistered(_) => Status::failed_precondition(error.to_string()),
        E::ScopeViolation(detail) => {
            // The detail can name another namespace of the tenant; only the log gets it.
            tracing::warn!(%detail, operation, "scope violation");
            Status::permission_denied(SCOPE_VIOLATION_MESSAGE)
        }
        E::NotFound(_) => Status::not_found(error.to_string()),
        E::Other(_) => internal_failure(operation, error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_error_text_never_reaches_the_caller() {
        let status = internal_failure("list nodes", &"UNIQUE constraint failed: nodes.id");
        assert_eq!(status.code(), tonic::Code::Internal);
        assert_eq!(status.message(), "list nodes failed");
    }

    #[test]
    fn a_factory_refusal_keeps_its_code_and_other_failures_hide_their_text() {
        use plexspaces_actor::ActorFactoryError as E;
        let code = |e: E| factory_status("spawn actor", &e).code();
        assert_eq!(
            code(E::LimitReached("actor limit")),
            tonic::Code::ResourceExhausted
        );
        assert_eq!(
            code(E::ClassNotRegistered("c".into())),
            tonic::Code::FailedPrecondition
        );
        assert_eq!(
            code(E::ScopeViolation("x".into())),
            tonic::Code::PermissionDenied
        );
        assert_eq!(code(E::NotFound("a".into())), tonic::Code::NotFound);
        let refused = factory_status(
            "spawn actor",
            &E::ScopeViolation("ns 'other' of actor x".into()),
        );
        assert_eq!(refused.message(), SCOPE_VIOLATION_MESSAGE);
        assert!(!refused.message().contains("other"));
        let hidden = factory_status("spawn actor", &E::Other("disk path /x".into()));
        assert_eq!(hidden.code(), tonic::Code::Internal);
        assert_eq!(hidden.message(), "spawn actor failed");
    }
}
