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

//! Operation counters for the object registry.
//!
//! One counter, `plexspaces_object_registry_operations_total`, labelled with the caller's
//! `tenant_id` and `namespace` plus the closed enums [`Operation`] and [`Outcome`]. Object ids,
//! aliases, node ids and error strings are never labels (they appear in span fields). There is
//! no duration histogram because nothing consumes one; repository latency is visible in the
//! `#[instrument]` spans.

use super::error::ObjectRegistryError;
use plexspaces_common::{RequestContext, RequestContextExt};
use std::future::Future;

/// Metric name of the operations counter.
pub(super) const OPERATIONS_TOTAL: &str = "plexspaces_object_registry_operations_total";

/// Registry operation, the `operation` label value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Operation {
    Register,
    RegisterUniqueAlias,
    Unregister,
    Lookup,
    LookupByAlias,
    Discover,
    Count,
    Heartbeat,
    HeartbeatFailure,
    UpdateHealth,
    FindStale,
    ListTenants,
    CountTenants,
    MarkDeadByNode,
}

impl Operation {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Register => "register",
            Self::RegisterUniqueAlias => "register_unique_alias",
            Self::Unregister => "unregister",
            Self::Lookup => "lookup",
            Self::LookupByAlias => "lookup_by_alias",
            Self::Discover => "discover",
            Self::Count => "count",
            Self::Heartbeat => "heartbeat",
            Self::HeartbeatFailure => "heartbeat_failure",
            Self::UpdateHealth => "update_health",
            Self::FindStale => "find_stale",
            Self::ListTenants => "list_tenants",
            Self::CountTenants => "count_tenants",
            Self::MarkDeadByNode => "mark_dead_by_node",
        }
    }
}

/// Result class, the `outcome` label value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Outcome {
    /// The operation succeeded.
    Ok,
    /// The target object does not exist (error or empty lookup).
    NotFound,
    /// An active registration already holds the requested alias.
    Conflict,
    /// The request was rejected before reaching storage.
    InvalidInput,
    /// Storage or serialization failed.
    Error,
}

impl Outcome {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::NotFound => "not_found",
            Self::Conflict => "conflict",
            Self::InvalidInput => "invalid_input",
            Self::Error => "error",
        }
    }

    fn of_error(err: &ObjectRegistryError) -> Self {
        match err {
            ObjectRegistryError::ObjectNotFound(_) => Self::NotFound,
            ObjectRegistryError::ObjectAlreadyRegistered(_) => Self::Conflict,
            ObjectRegistryError::InvalidInput(_) => Self::InvalidInput,
            ObjectRegistryError::StorageError(_) | ObjectRegistryError::SerializationError(_) => {
                Self::Error
            }
        }
    }
}

/// Increments the operations counter for the caller's tenant and namespace.
pub(super) fn record(ctx: &RequestContext, operation: Operation, outcome: Outcome) {
    metrics::counter!(
        OPERATIONS_TOTAL,
        "tenant_id" => ctx.tenant_id().to_string(),
        "namespace" => ctx.namespace().to_string(),
        "operation" => operation.as_str(),
        "outcome" => outcome.as_str()
    )
    .increment(1);
}

/// Awaits `operation_future` and counts it; a successful result counts as `ok`.
pub(super) async fn observe<T>(
    ctx: &RequestContext,
    operation: Operation,
    operation_future: impl Future<Output = Result<T, ObjectRegistryError>>,
) -> Result<T, ObjectRegistryError> {
    observe_with(ctx, operation, |_| Outcome::Ok, operation_future).await
}

/// Like [`observe`], with `classify` choosing the outcome of a successful result (for example
/// an empty lookup or an alias conflict).
pub(super) async fn observe_with<T>(
    ctx: &RequestContext,
    operation: Operation,
    classify: impl FnOnce(&T) -> Outcome,
    operation_future: impl Future<Output = Result<T, ObjectRegistryError>>,
) -> Result<T, ObjectRegistryError> {
    let result = operation_future.await;
    let outcome = match &result {
        Ok(value) => classify(value),
        Err(err) => Outcome::of_error(err),
    };
    record(ctx, operation, outcome);
    result
}
