// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.
//
// PlexSpaces is free software: you can redistribute it and/or modify
// it under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.
//
// PlexSpaces is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
// GNU Affero General Public License for more details.
//
// You should have received a copy of the GNU Affero General Public License
// along with PlexSpaces. If not, see <https://www.gnu.org/licenses/>.

//! Splits storage failures into retryable ones (`WorkflowError::StorageUnavailable`) and
//! permanent ones (`WorkflowError::Storage`) at the one place each backend turns its driver
//! error into a `WorkflowError`.
//!
//! ## Design decisions
//! - Retryable means the same call can succeed unchanged: pool exhausted, connection lost,
//!   SQLite BUSY/LOCKED, Postgres serialization failure/deadlock/lock timeout/too many
//!   connections, DynamoDB throttling/timeouts/5xx. Constraint violations, missing tables and
//!   malformed data are permanent. The gRPC layer answers UNAVAILABLE for the former, which
//!   client libraries already retry with backoff (Google API design guide: UNAVAILABLE =
//!   transient). Rejected: a text prefix on `Storage` (clients would parse text and gRPC would
//!   still say INTERNAL).
//! - The driver error is logged here, before it is flattened to text, with its kind.

use crate::types::WorkflowError;

/// SQLite primary result codes that mean "try again" (SQLITE_BUSY, SQLITE_LOCKED); extended
/// codes carry the primary code in their low byte.
const SQLITE_BUSY: i64 = 5;
const SQLITE_LOCKED: i64 = 6;

/// SQLSTATEs that mean "try again": serialization failure, deadlock detected, lock not
/// available, too many connections, cannot connect now, admin/crash shutdown (restart or
/// failover); the whole class 08 (connection exceptions) is transient too.
const POSTGRES_TRANSIENT: [&str; 7] = [
    "40001", "40P01", "55P03", "53300", "57P03", "57P01", "57P02",
];

/// Whether a SQLite result code (sqlx gives it as a decimal string) is BUSY or LOCKED.
fn sqlite_code_is_transient(code: &str) -> bool {
    code.parse::<i64>()
        .is_ok_and(|n| matches!(n & 0xff, SQLITE_BUSY | SQLITE_LOCKED))
}

/// Whether a Postgres SQLSTATE is a transient condition.
fn postgres_sqlstate_is_transient(code: &str) -> bool {
    POSTGRES_TRANSIENT.contains(&code) || code.starts_with("08")
}

/// Whether `error` is a condition that a retry of the same call can overcome. The code rule
/// follows the driver: a digit-only Postgres SQLSTATE must never be read as a SQLite code.
pub(crate) fn sqlx_is_transient(error: &sqlx::Error) -> bool {
    match error {
        sqlx::Error::PoolTimedOut | sqlx::Error::Io(_) | sqlx::Error::WorkerCrashed => true,
        sqlx::Error::Database(db) => {
            let Some(code) = db.code() else { return false };
            if db.try_downcast_ref::<sqlx::sqlite::SqliteError>().is_some() {
                sqlite_code_is_transient(&code)
            } else if db
                .try_downcast_ref::<sqlx::postgres::PgDatabaseError>()
                .is_some()
            {
                postgres_sqlstate_is_transient(&code)
            } else {
                false
            }
        }
        _ => false,
    }
}

/// The `WorkflowError` of a SQL driver error.
pub(crate) fn storage_error(error: sqlx::Error) -> WorkflowError {
    storage_error_in("", error)
}

/// Like [`storage_error`] with `context` ahead of the driver text (`"{context}: {error}"`).
pub(crate) fn storage_error_in(context: &str, error: sqlx::Error) -> WorkflowError {
    let transient = sqlx_is_transient(&error);
    let text = if context.is_empty() {
        error.to_string()
    } else {
        format!("{context}: {error}")
    };
    classified(text, transient, &error)
}

/// `text` as `StorageUnavailable` when `transient`, else `Storage`; logs the driver error once
/// (transient at warn, permanent at debug: callers decide how loud a permanent failure is).
fn classified(text: String, transient: bool, error: &dyn std::fmt::Display) -> WorkflowError {
    if transient {
        tracing::warn!(%error, "workflow storage operation failed, retryable");
        WorkflowError::StorageUnavailable(text)
    } else {
        tracing::debug!(%error, "workflow storage operation failed");
        WorkflowError::Storage(text)
    }
}

/// DynamoDB error codes that mean "try again".
#[cfg(feature = "ddb-backend")]
const DYNAMODB_TRANSIENT: [&str; 7] = [
    "ProvisionedThroughputExceededException",
    "ThrottlingException",
    "RequestLimitExceeded",
    "InternalServerError",
    "ServiceUnavailable",
    "TransactionInProgressException",
    "TransactionConflictException",
];

/// Whether a DynamoDB call failed for a cause a retry can overcome: a timeout, a connection
/// that could not be dispatched, a throttling or conflict code, or any 5xx answer.
#[cfg(feature = "ddb-backend")]
pub(crate) fn sdk_is_transient<E: aws_sdk_dynamodb::error::ProvideErrorMetadata>(
    error: &aws_sdk_dynamodb::error::SdkError<E>,
) -> bool {
    use aws_sdk_dynamodb::error::SdkError;
    match error {
        SdkError::TimeoutError(_) | SdkError::DispatchFailure(_) => true,
        SdkError::ServiceError(context) => dynamodb_answer_is_transient(
            context.err().code(),
            context.raw().status().is_server_error(),
        ),
        _ => false,
    }
}

/// Whether a DynamoDB answer (its error code and whether the HTTP status was 5xx) is transient.
#[cfg(feature = "ddb-backend")]
fn dynamodb_answer_is_transient(code: Option<&str>, server_error: bool) -> bool {
    server_error || code.is_some_and(|code| DYNAMODB_TRANSIENT.contains(&code))
}

/// The `WorkflowError` of a failed DynamoDB call, text `"{context}: {error}"`.
#[cfg(feature = "ddb-backend")]
pub(crate) fn sdk_error<E>(
    context: &str,
    error: &aws_sdk_dynamodb::error::SdkError<E>,
) -> WorkflowError
where
    E: aws_sdk_dynamodb::error::ProvideErrorMetadata + std::error::Error + 'static,
{
    sdk_classified(format!("{context}: {error}"), error)
}

/// `text` as the `WorkflowError` of a failed DynamoDB call, for a call site whose text carries
/// more than the driver's own (the extracted code and message).
#[cfg(feature = "ddb-backend")]
pub(crate) fn sdk_classified<E>(
    text: String,
    error: &aws_sdk_dynamodb::error::SdkError<E>,
) -> WorkflowError
where
    E: aws_sdk_dynamodb::error::ProvideErrorMetadata + std::error::Error + 'static,
{
    // The driver's Display of a service error is only "service error": log the full chain.
    let detail = aws_sdk_dynamodb::error::DisplayErrorContext(error);
    classified(text, sdk_is_transient(error), &detail)
}

/// A cancelled DynamoDB transaction is transient when any cancellation reason is: throttling,
/// a conflicting transaction or exhausted throughput; other failures as [`sdk_error`].
#[cfg(feature = "ddb-backend")]
pub(crate) fn transact_error(
    context: &str,
    error: &aws_sdk_dynamodb::error::SdkError<
        aws_sdk_dynamodb::operation::transact_write_items::TransactWriteItemsError,
    >,
) -> WorkflowError {
    use aws_sdk_dynamodb::operation::transact_write_items::TransactWriteItemsError;
    let cancelled_transiently = matches!(
        error.as_service_error(),
        Some(TransactWriteItemsError::TransactionCanceledException(cancelled))
            if cancelled.cancellation_reasons().iter().any(|reason| {
                reason.code().is_some_and(|code| DYNAMODB_CANCELLATION_TRANSIENT.contains(&code))
            })
    );
    let detail = aws_sdk_dynamodb::error::DisplayErrorContext(error);
    classified(
        format!("{context}: {error}"),
        cancelled_transiently || sdk_is_transient(error),
        &detail,
    )
}

/// Cancellation reason codes of a DynamoDB transaction that a retry can overcome.
#[cfg(feature = "ddb-backend")]
const DYNAMODB_CANCELLATION_TRANSIENT: [&str; 3] = [
    "ThrottlingError",
    "TransactionConflict",
    "ProvisionedThroughputExceeded",
];

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::error::{DatabaseError, ErrorKind};
    use std::borrow::Cow;
    use std::fmt;

    /// A database error that reports a given SQLSTATE or SQLite code.
    #[derive(Debug)]
    struct Coded(&'static str);

    impl fmt::Display for Coded {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "coded {}", self.0)
        }
    }

    impl std::error::Error for Coded {}

    impl DatabaseError for Coded {
        fn message(&self) -> &str {
            "coded"
        }
        fn code(&self) -> Option<Cow<'_, str>> {
            Some(Cow::Borrowed(self.0))
        }
        fn as_error(&self) -> &(dyn std::error::Error + Send + Sync + 'static) {
            self
        }
        fn as_error_mut(&mut self) -> &mut (dyn std::error::Error + Send + Sync + 'static) {
            self
        }
        fn into_error(self: Box<Self>) -> Box<dyn std::error::Error + Send + Sync + 'static> {
            self
        }
        fn kind(&self) -> ErrorKind {
            ErrorKind::Other
        }
    }

    fn database(code: &'static str) -> sqlx::Error {
        sqlx::Error::Database(Box::new(Coded(code)))
    }

    #[test]
    fn pool_and_io_errors_are_unavailable() {
        for error in [
            sqlx::Error::PoolTimedOut,
            sqlx::Error::Io(std::io::ErrorKind::ConnectionReset.into()),
        ] {
            let text = format!("{error:?}");
            let mapped = storage_error(error);
            assert!(
                matches!(mapped, WorkflowError::StorageUnavailable(_)),
                "{text}: {mapped:?}"
            );
        }
    }

    #[test]
    fn sqlite_busy_and_locked_codes_including_extended_ones_are_transient() {
        for code in ["5", "6", "261", "517", "262"] {
            assert!(sqlite_code_is_transient(code), "{code}");
        }
        for code in ["19", "2067", "1", "not a number"] {
            assert!(!sqlite_code_is_transient(code), "{code}");
        }
    }

    #[test]
    fn postgres_transient_sqlstates_are_listed_and_a_digit_only_state_is_not_misread() {
        for code in [
            "40001", "40P01", "55P03", "53300", "57P03", "57P01", "08006", "08003",
        ] {
            assert!(postgres_sqlstate_is_transient(code), "{code}");
        }
        // 42501 (insufficient_privilege) is 0xA605: read as a SQLite code its low byte is 5.
        for code in ["23505", "42P01", "42501"] {
            assert!(!postgres_sqlstate_is_transient(code), "{code}");
        }
    }

    #[test]
    fn a_database_error_of_an_unknown_driver_is_permanent_whatever_its_code() {
        let mapped = storage_error(database("5"));
        assert!(matches!(mapped, WorkflowError::Storage(_)), "{mapped:?}");
    }

    #[test]
    fn row_not_found_and_a_closed_pool_stay_storage() {
        for error in [sqlx::Error::RowNotFound, sqlx::Error::PoolClosed] {
            let text = format!("{error:?}");
            let mapped = storage_error(error);
            assert!(
                matches!(mapped, WorkflowError::Storage(_)),
                "{text}: {mapped:?}"
            );
        }
    }

    #[cfg(feature = "ddb-backend")]
    mod dynamodb {
        use super::super::*;
        use aws_sdk_dynamodb::error::SdkError;
        use aws_sdk_dynamodb::operation::get_item::GetItemError;

        #[test]
        fn throttling_and_conflict_codes_and_server_errors_are_transient() {
            for code in [
                "ProvisionedThroughputExceededException",
                "ThrottlingException",
            ] {
                assert!(dynamodb_answer_is_transient(Some(code), false), "{code}");
            }
            assert!(dynamodb_answer_is_transient(None, true), "any 5xx");
            assert!(dynamodb_answer_is_transient(Some("Whatever"), true));
        }

        #[test]
        fn a_missing_table_or_a_validation_error_is_permanent() {
            for code in ["ResourceNotFoundException", "ValidationException"] {
                assert!(!dynamodb_answer_is_transient(Some(code), false), "{code}");
            }
            assert!(!dynamodb_answer_is_transient(None, false));
        }

        #[test]
        fn a_timeout_is_unavailable_and_carries_its_context() {
            let error = SdkError::<GetItemError>::timeout_error("slow");
            match sdk_error("DynamoDB get_item failed", &error) {
                WorkflowError::StorageUnavailable(text) => {
                    assert!(text.starts_with("DynamoDB get_item failed: "), "{text}");
                }
                other => panic!("{other:?}"),
            }
        }
    }

    #[test]
    fn the_context_leads_the_driver_text_and_the_kind_survives() {
        let mapped = storage_error_in("Failed to check signal", sqlx::Error::PoolTimedOut);
        match mapped {
            WorkflowError::StorageUnavailable(text) => {
                assert!(text.starts_with("Failed to check signal: "), "{text}");
            }
            other => panic!("{other:?}"),
        }
    }
}
