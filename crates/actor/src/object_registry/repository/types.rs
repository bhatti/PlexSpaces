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

//! Error, result and filter types shared by every object-registry storage backend.

use plexspaces_common::PageTokenError;
use plexspaces_common::RequestContext;
use plexspaces_proto::object_registry::v1::{HealthStatus, ObjectRegistration, ObjectType};
use plexspaces_service_traits::{DiscoverCursor, ObjectKey};
use std::future::Future;

/// Failure budget used when a registration does not set `max_heartbeat_failures`.
const DEFAULT_MAX_HEARTBEAT_FAILURES: u32 = 3;

/// Heartbeat failures after which `registration` is marked DEAD (the default when unset).
pub fn max_heartbeat_failures(registration: &ObjectRegistration) -> u32 {
    match registration.max_heartbeat_failures {
        0 => DEFAULT_MAX_HEARTBEAT_FAILURES,
        configured => configured,
    }
}

/// Result of recording a missed heartbeat: the new failure count and the health status the
/// repository moved the object to in the same write.
///
/// Only HEALTHY and DEGRADED objects take failures (see `counts_heartbeat_failures`); for any
/// other status the object is left untouched and its current count and status are reported, so
/// a late failure can neither revive a DEAD object as DEGRADED nor push a STARTING or STOPPING
/// one through the failure budget.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeartbeatFailure {
    /// Failures counted since the last successful heartbeat, including this one.
    pub failures: u32,
    /// DEAD once `failures` reaches the object's failure budget, DEGRADED before.
    pub status: HealthStatus,
}

/// Whether an object in `status` takes heartbeat failures: it is heartbeating (HEALTHY) or
/// already missing beats (DEGRADED). DEAD and STOPPING are final or leaving, STARTING has not
/// begun heartbeating, and UNKNOWN is unclassified, so none of them is failed by silence.
///
/// The SQL backends state the same set (`health_status IN (1, 2)`) inside their update.
#[cfg(any(feature = "ddb-backend", test))]
pub(crate) fn counts_heartbeat_failures(status: i32) -> bool {
    status == HealthStatus::HealthStatusHealthy as i32
        || status == HealthStatus::HealthStatusDegraded as i32
}

#[cfg(any(feature = "ddb-backend", test))]
impl HeartbeatFailure {
    /// The outcome of counting one more failure on `current`, or its unchanged state when it
    /// takes none. For the backends that cannot compute it inside a single write (DynamoDB).
    ///
    /// The SQL backends do not use it: they compute the same rule inside their UPDATE, which is
    /// why it is compiled only with `ddb-backend`; the tests of each backend assert the same
    /// transitions (HEALTHY to DEGRADED to DEAD, other statuses untouched).
    pub(crate) fn after(current: &ObjectRegistration) -> Self {
        if !counts_heartbeat_failures(current.health_status) {
            return Self {
                failures: current.heartbeat_failure_count,
                status: HealthStatus::try_from(current.health_status)
                    .unwrap_or(HealthStatus::HealthStatusUnknown),
            };
        }
        let failures = current.heartbeat_failure_count + 1;
        let status = if failures >= max_heartbeat_failures(current) {
            HealthStatus::HealthStatusDead
        } else {
            HealthStatus::HealthStatusDegraded
        };
        Self { failures, status }
    }
}

/// Failure of a repository operation; `ObjectRegistryError` wraps each variant one to one.
#[derive(Debug, thiserror::Error)]
pub enum RepositoryError {
    /// The object does not exist.
    #[error("Object not found: {0}")]
    NotFound(String),

    /// Another object holds the unique alias.
    #[error("Object already exists: {0}")]
    AlreadyExists(String),

    /// The database or table operation failed.
    #[error("Storage error: {0}")]
    Storage(String),

    /// A stored blob or page token could not be encoded or decoded.
    #[error("Serialization error: {0}")]
    Serialization(String),

    /// The arguments were invalid (for example a cursor from another scope).
    #[error("Invalid input: {0}")]
    InvalidInput(String),

    /// The backend could not be reached; the registry reports it as a storage error.
    #[error("Connection error: {0}")]
    Connection(String),
}

impl From<PageTokenError> for RepositoryError {
    fn from(err: PageTokenError) -> Self {
        Self::InvalidInput(err.to_string())
    }
}

/// The value stored in each backend's address-key column for `registration`. Decision: stored at
/// write time (not computed per query) so an index can serve the lookup; the canonical form
/// ignores scheme and path, which a plain index on `grpc_address` could not.
pub(crate) fn grpc_address_key(registration: &ObjectRegistration) -> String {
    plexspaces_common::canonical_node_address_key(&registration.grpc_address)
}

/// Result of a repository operation.
pub type RepositoryResult<T> = Result<T, RepositoryError>;

/// Filter criteria for discover queries.
#[derive(Debug, Clone, Default)]
pub struct DiscoverFilter {
    /// Only this object type.
    pub object_type: Option<ObjectType>,
    /// Only this category (for actors, the actor type).
    pub object_category: Option<String>,
    /// Only objects hosted on this node.
    pub node_id: Option<String>,
    /// Filter by canonical gRPC address key (see `DiscoverOptions::grpc_address_key`)
    pub grpc_address_key: Option<String>,
    /// Restrict to rows of these namespaces, applied in the query itself so keyset paging,
    /// `has_next` and counts stay exact. `None` filters nothing; `Some(empty)` matches no row
    /// and every backend answers `discover` and `count` with nothing, without querying
    /// (`matches_no_namespace`), while its clause builders keep a fail-closed condition.
    pub namespaces: Option<Vec<String>>,
    /// One health status; shorthand for a one-element `health_statuses`.
    pub health_status: Option<HealthStatus>,
    /// Any of these health statuses, together with `health_status`.
    pub health_statuses: Vec<HealthStatus>,
    /// Only objects whose last heartbeat is before this time (Unix seconds), or never heartbeated.
    /// Finds stale registrations.
    pub last_heartbeat_before: Option<i64>,
    /// Only objects whose last heartbeat is after this time (Unix seconds).
    pub last_heartbeat_after: Option<i64>,
    /// Labels that must all match.
    pub labels: Option<Vec<String>>,
    /// Capabilities that must all match.
    pub capabilities: Option<Vec<String>>,
    /// Keyset position. When set, `discover` orders by registry key and starts strictly after
    /// the cursor; the `offset` argument must then be 0. Ignored by `count`.
    pub cursor: Option<DiscoverCursor>,
}

impl DiscoverFilter {
    /// Whether the namespace restriction is the empty set, which no row satisfies. Backends
    /// check it first and answer with an empty result instead of building a query whose
    /// `IN ()` clause is invalid SQL.
    pub(crate) fn matches_no_namespace(&self) -> bool {
        self.namespaces.as_ref().is_some_and(Vec::is_empty)
    }

    /// The health statuses to match as proto numbers, sorted and without duplicates: the union
    /// of `health_status` and `health_statuses`. Empty means no health filter.
    pub fn health_codes(&self) -> Vec<i32> {
        let mut codes: Vec<i32> = self
            .health_status
            .iter()
            .chain(self.health_statuses.iter())
            .map(|status| status.clone() as i32)
            .collect();
        codes.sort_unstable();
        codes.dedup();
        codes
    }

    /// Returns true when `registration` carries every required label and capability.
    ///
    /// Labels and capabilities live in the registration blob, so every backend applies
    /// this check after the indexed columns have narrowed the candidate set.
    pub fn matches_blob_fields(
        &self,
        registration: &plexspaces_proto::object_registry::v1::ObjectRegistration,
    ) -> bool {
        let labels_ok = self
            .labels
            .as_ref()
            .is_none_or(|required| required.iter().all(|l| registration.labels.contains(l)));
        let caps_ok = self.capabilities.as_ref().is_none_or(|required| {
            required
                .iter()
                .all(|c| registration.capabilities.contains(c))
        });
        labels_ok && caps_ok
    }
}

/// One batch of a keyset read, in registry key order.
pub(super) struct KeysetBatch {
    /// Registrations of the batch; a stored row that is not a registration is left out.
    pub registrations: Vec<ObjectRegistration>,
    /// Key of the last row read, whether or not it produced a registration.
    pub last_key: Option<ObjectKey>,
    /// Rows read, before the label and capability check.
    pub fetched: usize,
}

/// Validated keyset cursor of a discover: `None` when the filter pages by offset.
///
/// Fails closed: a cursor outside the scope of `ctx`, or combined with an offset, is rejected.
pub(super) fn keyset_cursor<'a>(
    ctx: &RequestContext,
    filter: &'a DiscoverFilter,
    offset: usize,
) -> RepositoryResult<Option<&'a DiscoverCursor>> {
    let Some(cursor) = &filter.cursor else {
        return Ok(None);
    };
    if offset != 0 {
        return Err(RepositoryError::InvalidInput(
            "offset and cursor are mutually exclusive".to_string(),
        ));
    }
    cursor.check_scope(ctx)?;
    Ok(Some(cursor))
}

/// Collects up to `limit` registrations passing the label and capability filter, reading
/// `limit`-sized batches in key order after `after`.
///
/// The blob-held filters run after the database limit, so one batch can yield fewer matches
/// than `limit` while more rows exist; reading on until `limit` matched (or the rows ended) is
/// what lets the last returned registration serve as the next cursor.
pub(super) async fn fill_keyset_page<F, Fut>(
    filter: &DiscoverFilter,
    limit: usize,
    mut after: Option<ObjectKey>,
    mut fetch: F,
) -> RepositoryResult<Vec<ObjectRegistration>>
where
    F: FnMut(Option<ObjectKey>, usize) -> Fut,
    Fut: Future<Output = RepositoryResult<KeysetBatch>>,
{
    let mut results = Vec::with_capacity(limit.min(1024));
    while results.len() < limit {
        let batch = fetch(after.take(), limit).await?;
        results.extend(
            batch
                .registrations
                .into_iter()
                .filter(|registration| filter.matches_blob_fields(registration)),
        );
        if batch.fetched < limit || batch.last_key.is_none() {
            break;
        }
        after = batch.last_key;
    }
    results.truncate(limit);
    Ok(results)
}

#[cfg(test)]
mod keyset_tests {
    use super::*;
    use plexspaces_common::RequestContextExt;
    use std::cell::Cell;

    fn registration(id: &str, label: bool) -> ObjectRegistration {
        ObjectRegistration {
            object_id: id.to_string(),
            labels: if label {
                vec!["x".to_string()]
            } else {
                Vec::new()
            },
            ..Default::default()
        }
    }

    fn key(id: &str) -> ObjectKey {
        ObjectKey {
            tenant_id: String::new(),
            namespace: String::new(),
            object_type: 0,
            object_id: id.to_string(),
        }
    }

    #[tokio::test]
    async fn fill_reads_on_until_enough_rows_match_the_blob_filter() {
        let filter = DiscoverFilter {
            labels: Some(vec!["x".to_string()]),
            ..Default::default()
        };
        let calls = Cell::new(0);
        // Rows a..f, only c and f match; batches of 2.
        let rows = [
            ("a", false),
            ("b", false),
            ("c", true),
            ("d", false),
            ("e", false),
            ("f", true),
        ];
        let page = fill_keyset_page(&filter, 2, None, |after, size| {
            calls.set(calls.get() + 1);
            let start = after.map_or(0, |k| {
                rows.iter().position(|r| r.0 == k.object_id).unwrap() + 1
            });
            let batch: Vec<_> = rows.iter().skip(start).take(size).collect();
            let registrations = batch.iter().map(|(id, l)| registration(id, *l)).collect();
            let last_key = batch.last().map(|(id, _)| key(id));
            let fetched = batch.len();
            async move {
                Ok(KeysetBatch {
                    registrations,
                    last_key,
                    fetched,
                })
            }
        })
        .await
        .unwrap();
        let ids: Vec<_> = page.iter().map(|r| r.object_id.as_str()).collect();
        assert_eq!(ids, ["c", "f"]);
        assert_eq!(calls.get(), 3);
    }

    #[test]
    fn only_the_empty_namespace_set_matches_no_namespace() {
        let with = |namespaces| DiscoverFilter {
            namespaces,
            ..Default::default()
        };
        assert!(with(Some(Vec::new())).matches_no_namespace());
        assert!(!with(Some(vec!["ns".to_string()])).matches_no_namespace());
        assert!(
            !with(None).matches_no_namespace(),
            "no restriction is not the empty one"
        );
    }

    #[test]
    fn keyset_cursor_rejects_offset_and_foreign_cursors() {
        let ctx = RequestContext::new_without_auth("t".into(), "ns".into());
        let mut filter = DiscoverFilter::default();
        assert_eq!(keyset_cursor(&ctx, &filter, 5).unwrap(), None);
        filter.cursor = Some(DiscoverCursor::First);
        assert_eq!(
            keyset_cursor(&ctx, &filter, 0).unwrap(),
            Some(&DiscoverCursor::First)
        );
        assert!(matches!(
            keyset_cursor(&ctx, &filter, 1),
            Err(RepositoryError::InvalidInput(m)) if m == "offset and cursor are mutually exclusive"
        ));
        filter.cursor = Some(DiscoverCursor::After(ObjectKey {
            tenant_id: "other".into(),
            namespace: "ns".into(),
            object_type: 1,
            object_id: "a".into(),
        }));
        assert!(matches!(
            keyset_cursor(&ctx, &filter, 0),
            Err(RepositoryError::InvalidInput(_))
        ));
    }
}
