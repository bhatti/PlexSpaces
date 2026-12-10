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

//! State store for scheduling requests.
//!
//! ## Purpose
//! Stores scheduling requests and their status for tracking and recovery.
//! Uses SQL database for efficient queries by status (especially PENDING for recovery).
//!
//! ## Design
//! Following the workflow_executions pattern:
//! - SQL table for queryable metadata
//! - Indexed on status for efficient PENDING queries
//! - Atomic updates via SQL transactions
//! - Recovery support via query_pending_requests() (PENDING and lapsed CLAIMED requests)
//! - Schedulers coordinate through claim_request(), one conditional write per request

use async_trait::async_trait;
use plexspaces_actor::RequestContext;
use plexspaces_common::{resolve_shared_db_backend, Clock, SharedDbBackend};
use plexspaces_proto::scheduling::v1::SchedulingRequest;
use plexspaces_proto::storage::v1::SharedDbConfig;
use std::error::Error;
use std::sync::Arc;
use std::time::Duration;

/// A backend failure with the backend's own message.
#[cfg(any(feature = "sqlite-backend", feature = "postgres-backend", feature = "ddb-backend"))]
pub(crate) fn backend_error(error: impl std::fmt::Display) -> SchedulingStoreError {
    SchedulingStoreError::Backend(error.to_string())
}

/// The outcome of a finished request is terminal; a pending or claimed status would re-queue it.
#[cfg(any(feature = "sqlite-backend", feature = "postgres-backend", feature = "ddb-backend"))]
pub(crate) fn check_outcome_status(status: i32) -> Result<(), SchedulingStoreError> {
    use plexspaces_proto::scheduling::v1::SchedulingStatus;
    match SchedulingStatus::try_from(status) {
        Ok(SchedulingStatus::SchedulingStatusScheduled | SchedulingStatus::SchedulingStatusFailed) => {
            Ok(())
        }
        _ => Err(SchedulingStoreError::InvalidRequest(
            "a finished request must be SCHEDULED or FAILED".to_string(),
        )),
    }
}

/// Why a scheduling state store operation failed.
///
/// Decision: a typed error (not backend error text) so the service answers `AlreadyExists`
/// without leaking constraint or table names, and every backend reports each failure the same
/// way. The id is unique per tenant and namespace; another tenant's request of the same id is
/// never revealed (it reads as `NotFound`). Rejected alternative: matching the message text of a
/// boxed error in the caller.
#[derive(Debug, thiserror::Error)]
pub enum SchedulingStoreError {
    /// No request with this id in the caller's tenant and namespace.
    #[error("{0}")]
    NotFound(String),

    /// A request with this id already exists in the caller's tenant and namespace.
    #[error("{0}")]
    AlreadyExists(String),

    /// The request names another tenant or namespace than the caller's context.
    #[error("{0}")]
    ScopeMismatch(String),

    /// The request is malformed (for example without requirements).
    #[error("{0}")]
    InvalidRequest(String),

    /// The backend failed (database or DynamoDB error).
    #[error("{0}")]
    Backend(String),
}

impl SchedulingStoreError {
    /// The proto code of the failure.
    pub fn code(&self) -> plexspaces_proto::scheduling::v1::SchedulingStoreError {
        use plexspaces_proto::scheduling::v1::SchedulingStoreError as Code;
        match self {
            Self::NotFound(_) => Code::SchedulingStoreErrorNotFound,
            Self::AlreadyExists(_) => Code::SchedulingStoreErrorAlreadyExists,
            Self::ScopeMismatch(_) => Code::SchedulingStoreErrorScopeMismatch,
            Self::InvalidRequest(_) => Code::SchedulingStoreErrorInvalidRequest,
            Self::Backend(_) => Code::SchedulingStoreErrorBackend,
        }
    }

    /// The error for a duplicate `request_id` in the caller's scope.
    pub fn already_exists(request_id: &str) -> Self {
        Self::AlreadyExists(format!("Request {} already exists", request_id))
    }

    /// The error for a request that names another tenant or namespace than the context.
    pub fn scope_mismatch(request: &SchedulingRequest, ctx: &RequestContext) -> Self {
        use plexspaces_actor::RequestContextExt;
        Self::ScopeMismatch(format!(
            "Request tenant_id/namespace ({}/{}) does not match context ({}/{})",
            request.tenant_id,
            request.namespace,
            ctx.tenant_id(),
            ctx.namespace()
        ))
    }
}

/// Trait for scheduling state store.
///
/// ## Purpose
/// Stores scheduling requests and their status for tracking and recovery.
///
/// ## Multi-Tenancy
/// **CRITICAL**: All methods require `RequestContext` for proper tenant/namespace isolation.
/// All operations MUST filter by tenant_id and namespace to prevent data leakage between tenants.
///
/// ## Backend Support
/// - SQL: PostgreSQL/SQLite for persistence (use `:memory:` for in-memory testing)
/// - DynamoDB: AWS DynamoDB for distributed persistence
#[async_trait]
pub trait SchedulingStateStore: Send + Sync {
    /// Store a scheduling request
    ///
    /// ## Arguments
    /// * `ctx` - Request context (REQUIRED for tenant/namespace isolation)
    /// * `request` - Scheduling request to store
    ///
    /// ## Security
    /// The request's tenant_id and namespace MUST match the context's tenant_id and namespace.
    /// The implementation MUST validate this to prevent data leakage.
    ///
    /// ## Errors
    /// `ScopeMismatch`, `InvalidRequest` (no requirements), `AlreadyExists`, `Backend`.
    async fn store_request(
        &self,
        ctx: &RequestContext,
        request: SchedulingRequest,
    ) -> Result<(), SchedulingStoreError>;

    /// Get a scheduling request by ID
    ///
    /// ## Arguments
    /// * `ctx` - Request context (REQUIRED for tenant/namespace isolation)
    /// * `request_id` - Request ID to lookup
    ///
    /// ## Security
    /// MUST only return requests that match the context's tenant_id and namespace.
    /// MUST NOT return requests from other tenants/namespaces.
    async fn get_request(
        &self,
        ctx: &RequestContext,
        request_id: &str,
    ) -> Result<Option<SchedulingRequest>, SchedulingStoreError>;

    /// Update a scheduling request
    ///
    /// ## Arguments
    /// * `ctx` - Request context (REQUIRED for tenant/namespace isolation)
    /// * `request` - Scheduling request to update
    ///
    /// ## Security
    /// The request's tenant_id and namespace MUST match the context's tenant_id and namespace.
    /// The implementation MUST validate this to prevent data leakage.
    ///
    /// The request's claim fields are stored as given: a finished request carries none.
    ///
    /// ## Errors
    /// `ScopeMismatch`, `NotFound` when no request with this id exists in the scope, `Backend`.
    async fn update_request(
        &self,
        ctx: &RequestContext,
        request: SchedulingRequest,
    ) -> Result<(), SchedulingStoreError>;

    /// Query up to `limit` requests that need a scheduler: PENDING ones and CLAIMED ones whose
    /// claim has lapsed (their scheduler died before it finished), oldest first.
    ///
    /// Decision: a plain limit, no cursor. A request the caller claimed leaves the result (its
    /// claim holds until it lapses), so the next call returns the next oldest ones.
    ///
    /// ## Arguments
    /// * `ctx` - Request context (REQUIRED for tenant/namespace isolation)
    ///
    /// ## Security
    /// MUST only return requests that match the context's tenant_id and namespace, except for
    /// the system-admin scope (`RequestContext::system_admin()`), which the background
    /// scheduler uses to discover the work of every tenant. Claiming still takes the request's
    /// own tenant context.
    async fn query_pending_requests(
        &self,
        ctx: &RequestContext,
        limit: u32,
    ) -> Result<Vec<SchedulingRequest>, SchedulingStoreError>;

    /// Claim a request for `claimant`: PENDING (or CLAIMED with a lapsed claim) becomes CLAIMED
    /// until now + `lease`, in one conditional write. `Ok(true)` only for the caller that won;
    /// `Ok(false)` when the request is no longer claimable (taken, finished, claim still held).
    ///
    /// Decision: the claim lives in the request's own row, so the one conditional write is the
    /// whole coordination: no lock service, no per-node lease, and no state outside the store
    /// (a crashed claimant's claim just lapses, like a visibility timeout). The lapse time
    /// comes from the store's injected clock, never from the database's own clock. Rejected
    /// alternatives: a per-request lock key in the KV lock manager (a second system to keep
    /// consistent with the row, and a lock that outlives the row's status) and one lease per
    /// node (it coordinates nothing: every node holds its own key).
    ///
    /// ## Errors
    /// `NotFound` when no request with this id exists in the context's tenant and namespace
    /// (another tenant's request reads the same way), `Backend`.
    async fn claim_request(
        &self,
        ctx: &RequestContext,
        request_id: &str,
        claimant: &str,
        lease: Duration,
    ) -> Result<bool, SchedulingStoreError>;

    /// Writes the outcome of `request` only while it is still CLAIMED by `claimant`: one
    /// conditional write. `Ok(false)` when the claim was lost (nothing written).
    ///
    /// The outcome replaces the claim: status, node, actor, error and completion time are
    /// stored and the claim fields are cleared whatever `request` carries.
    ///
    /// Decision: the condition is part of the write, so a worker whose claim lapsed and was
    /// taken over cannot overwrite the newer claimant's outcome (a read-then-write check
    /// would leave a window between the two). Rejected alternative: lease renewal, which
    /// would keep the claim alive but still needs this guard for a worker that stalls anyway.
    ///
    /// ## Errors
    /// `ScopeMismatch` when `request` is not in the context's scope, `NotFound` when no
    /// request with this id exists in the scope, `Backend`.
    async fn finish_request(
        &self,
        ctx: &RequestContext,
        request: &SchedulingRequest,
        claimant: &str,
    ) -> Result<bool, SchedulingStoreError>;
}

#[cfg(any(feature = "sqlite-backend", feature = "postgres-backend"))]
pub mod sql;

#[cfg(feature = "ddb-backend")]
pub mod ddb;

/// The connection string without its `user:password@` part, safe for errors and logs.
fn redact_credentials(connection_string: &str) -> String {
    match (connection_string.find("//"), connection_string.rfind('@')) {
        (Some(scheme_end), Some(at)) if scheme_end + 2 < at => {
            format!("{}***{}", &connection_string[..scheme_end + 2], &connection_string[at..])
        }
        _ => connection_string.to_string(),
    }
}

/// Create scheduling state store from shared database config.
///
/// `clock` times claim expiry; production passes the node's clock.
pub async fn create_state_store_from_shared_db(
    config: &SharedDbConfig,
    clock: Arc<dyn Clock>,
) -> Result<Arc<dyn SchedulingStateStore>, Box<dyn Error + Send + Sync>> {
    match resolve_shared_db_backend(config)? {
        SharedDbBackend::Sqlite { database_path, .. } => {
            #[cfg(feature = "sqlite-backend")]
            {
                use sql::SqliteSchedulingStateStore;
                let store = SqliteSchedulingStateStore::new(&database_path, clock).await?;
                Ok(Arc::new(store))
            }
            #[cfg(not(feature = "sqlite-backend"))]
            {
                Err("SQLite backend not enabled. Enable 'sqlite-backend' feature.".into())
            }
        }
        SharedDbBackend::Postgres { connection_string } => Err(format!(
            "PostgreSQL scheduler state store is not implemented for shared db '{}'",
            redact_credentials(&connection_string)
        )
        .into()),
    }
}

#[cfg(test)]
mod tests {
    use super::{create_state_store_from_shared_db, SchedulingStoreError};
    use plexspaces_common::SystemClock;
    use plexspaces_proto::scheduling::v1::SchedulingStoreError as Code;
    use plexspaces_proto::storage::v1::SharedDbConfig;
    use std::sync::Arc;

    #[test]
    fn every_store_error_maps_to_its_proto_code() {
        let cases = [
            (SchedulingStoreError::NotFound(String::new()), Code::SchedulingStoreErrorNotFound),
            (SchedulingStoreError::already_exists("r"), Code::SchedulingStoreErrorAlreadyExists),
            (
                SchedulingStoreError::ScopeMismatch(String::new()),
                Code::SchedulingStoreErrorScopeMismatch,
            ),
            (
                SchedulingStoreError::InvalidRequest(String::new()),
                Code::SchedulingStoreErrorInvalidRequest,
            ),
            (SchedulingStoreError::Backend(String::new()), Code::SchedulingStoreErrorBackend),
        ];
        for (error, code) in cases {
            assert_eq!(error.code(), code, "{error}");
        }
    }

    #[test]
    fn credentials_never_reach_an_error_text() {
        assert_eq!(
            super::redact_credentials("postgres://app:s3cret@db.internal:5432/plex"),
            "postgres://***@db.internal:5432/plex"
        );
        assert_eq!(super::redact_credentials("postgres://localhost/plex"), "postgres://localhost/plex");
    }

    #[tokio::test]
    async fn test_create_state_store_from_shared_db_sqlite_memory() {
        let config = SharedDbConfig {
            connection_string: "sqlite::memory:".to_string(),
            ..Default::default()
        };

        let store = create_state_store_from_shared_db(&config, Arc::new(SystemClock))
            .await
            .unwrap();
        assert!(Arc::strong_count(&store) >= 1);
    }

    #[tokio::test]
    async fn test_create_state_store_from_shared_db_rejects_postgres_until_supported() {
        let config = SharedDbConfig {
            connection_string: "postgres://localhost/plexspaces".to_string(),
            ..Default::default()
        };

        let result = create_state_store_from_shared_db(&config, Arc::new(SystemClock)).await;
        assert_eq!(
            result.as_ref().err().map(|e| e.to_string()).as_deref(),
            Some(
                "PostgreSQL scheduler state store is not implemented for shared db \
                 'postgres://localhost/plexspaces'"
            ),
            "postgres scheduler state store should fail fast"
        );
        assert!(
            result
                .err()
                .unwrap()
                .to_string()
                .contains("not implemented"),
            "error should explain that postgres support is not implemented"
        );
    }
}
