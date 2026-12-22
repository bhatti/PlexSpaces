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

//! `ObjectRegistry`: the trait through which actors, services and applications register
//! themselves and discover each other.
//!
//! One storage-neutral contract for registering objects (actors, tuple spaces, services,
//! applications, nodes), looking them up by id or alias, discovering them with filters and
//! keyset pages, and keeping them alive with heartbeats.
//!
//! Every operation takes the caller's `RequestContext`: rows are keyed by tenant and namespace,
//! and [`DiscoverOptions::namespaces`] narrows a tenant-wide read to the namespaces a caller may
//! list, inside the storage query. Implementations live in the actor crate (SQLite, PostgreSQL,
//! DynamoDB repositories behind one service); the gRPC handler is in the services crate.

use crate::discover_cursor::DiscoverCursor;
use async_trait::async_trait;
use plexspaces_common::RequestContext;

/// One registered object (actor, node, workflow, ...), as stored in the registry.
pub type ObjectRegistration = plexspaces_proto::object_registry::v1::ObjectRegistration;
/// Health of a registered object.
pub type HealthStatus = plexspaces_proto::object_registry::v1::HealthStatus;
/// Kind of registered object; ids are unique per kind.
pub type ObjectType = plexspaces_proto::object_registry::v1::ObjectType;

/// Parameters for object discovery queries
#[derive(Debug, Default)]
pub struct DiscoverOptions {
    /// Filter by object type
    pub object_type: Option<ObjectType>,
    /// Filter by object category
    pub object_category: Option<String>,
    /// Filter by owning node. Lets a node page only the entries it owns (the actor liveness
    /// sweep), so nobody judges an entry whose owner is another node.
    pub node_id: Option<String>,
    /// Filter by the canonical form of the row's gRPC address (`canonical_node_address_key`:
    /// host and port, scheme ignored). Served by an index, so finding the node that owns an
    /// address does not read every node row (SQL backends; DynamoDB filters server-side, so it still
    /// reads the node items of the type).
    pub grpc_address_key: Option<String>,
    /// Restrict to rows of these namespaces, in the storage query itself, so keyset paging and
    /// totals stay exact (a service-side filter would shorten pages). `None` filters nothing;
    /// `Some(empty)` matches NO row and every backend answers it with an empty page without
    /// querying. Decision: the absence of a restriction and a restriction to nothing are two
    /// types of value, so a caller allowed no namespace fails closed by construction. Rejected:
    /// `Vec<String>` where empty meant "no filter" (a caller with an empty grant would see every
    /// namespace the moment one call site forgot the special case). Combines with the namespace
    /// of the `RequestContext` (both must hold).
    pub namespaces: Option<Vec<String>>,
    /// Filter by required capabilities
    pub capabilities: Option<Vec<String>>,
    /// Filter by required labels
    pub labels: Option<Vec<String>>,
    /// Filter by health status; shorthand for a one-element `health_statuses`
    pub health_status: Option<HealthStatus>,
    /// Filter by any of these health statuses, together with `health_status`. Lets one read
    /// cover several statuses so an entry is visited once, whatever its status becomes midway.
    pub health_statuses: Vec<HealthStatus>,
    /// Pagination offset; mutually exclusive with `cursor`
    pub offset: usize,
    /// Keyset position. When set, results are ordered by registry key
    /// `(tenant_id, namespace, object_type, object_id)` and start strictly after the cursor, so
    /// entries changing between pages are never skipped or repeated. `offset` must be 0.
    pub cursor: Option<DiscoverCursor>,
    /// Page size limit
    pub limit: usize,
}

/// What a scanner saw when it judged a registration stale: the key of an idempotent failure
/// record (`ObjectRegistry::record_stale_heartbeat_failure`).
///
/// Decision: the key is (the heartbeat the scanner observed, the interval slot it is in), not a
/// failure count. Every node scans each interval and one is elected to record, but two nodes
/// can briefly disagree about the election; a count compare-and-set would not stop the second
/// one when it reads after the first wrote, the slot does. Kept out of the proto: it is an
/// internal write guard, not part of the registration contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StaleObservation {
    /// `last_heartbeat` (Unix seconds) of the registration as the scanner read it; `None` when
    /// it had none.
    pub last_heartbeat_secs: Option<i64>,
    /// Heartbeat intervals elapsed since that heartbeat when the scanner looked,
    /// `(now - observed heartbeat) / interval`: one value per interval of silence.
    pub slot: i64,
}

/// Outcome of an idempotent failure record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeartbeatFailureOutcome {
    /// This call counted the failure; carries the resulting health.
    Recorded(HealthStatus),
    /// Nothing was written: the failure of this heartbeat and slot was already counted (or the
    /// object heartbeated, or is not live); carries the current health.
    AlreadyRecorded(HealthStatus),
}

/// Result of a `register_with_unique_alias` call.
#[derive(Debug, Clone)]
pub enum RegisterResult {
    /// Registration succeeded.
    Registered,
    /// Alias conflict with an active instance; contains routing info for forwarding.
    AlreadyExists {
        /// gRPC address of the existing active instance.
        grpc_address: String,
        /// object_id of the existing active instance.
        object_id: String,
    },
}

/// Trait for object registry (service discovery).
#[async_trait]
pub trait ObjectRegistry: Send + Sync {
    /// Looks up an object by id. Ids are unique per object type, so the type is required:
    /// `None` is an invalid-input error, never a search across types. Prefer
    /// [`Self::lookup_full`], which cannot omit it.
    async fn lookup(
        &self,
        ctx: &RequestContext,
        object_id: &str,
        object_type: Option<plexspaces_proto::object_registry::v1::ObjectType>,
    ) -> Result<Option<ObjectRegistration>, Box<dyn std::error::Error + Send + Sync>>;

    /// Looks up the object of `object_type` with `object_id` in the scope of `ctx`.
    async fn lookup_full(
        &self,
        ctx: &RequestContext,
        object_type: plexspaces_proto::object_registry::v1::ObjectType,
        object_id: &str,
    ) -> Result<Option<ObjectRegistration>, Box<dyn std::error::Error + Send + Sync>>;

    /// Registers the object, replacing any registration with the same id (upsert), in the scope
    /// of `ctx`.
    async fn register(
        &self,
        ctx: &RequestContext,
        registration: ObjectRegistration,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>>;

    /// Returns the registrations matching `opts`, within the scope of `ctx`.
    async fn discover(
        &self,
        ctx: &RequestContext,
        opts: DiscoverOptions,
    ) -> Result<Vec<ObjectRegistration>, Box<dyn std::error::Error + Send + Sync>>;

    /// Sorted distinct tenant ids that have an object of `object_type`, paged by `offset`/`limit`.
    /// Default implementation scans up to 10,000 registrations.
    async fn list_tenant_ids_by_object_type(
        &self,
        ctx: &RequestContext,
        object_type: plexspaces_proto::object_registry::v1::ObjectType,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<String>, Box<dyn std::error::Error + Send + Sync>> {
        let registrations = self
            .discover(
                ctx,
                DiscoverOptions {
                    object_type: Some(object_type),
                    limit: 10_000,
                    ..Default::default()
                },
            )
            .await?;
        let mut tenant_ids = std::collections::BTreeSet::new();
        for registration in registrations {
            if !registration.tenant_id.is_empty() {
                tenant_ids.insert(registration.tenant_id);
            }
        }
        Ok(tenant_ids.into_iter().skip(offset).take(limit).collect())
    }

    /// Number of distinct tenant ids that have an object of `object_type` (same 10,000-row scan
    /// as [`Self::list_tenant_ids_by_object_type`]).
    async fn count_tenant_ids_by_object_type(
        &self,
        ctx: &RequestContext,
        object_type: plexspaces_proto::object_registry::v1::ObjectType,
    ) -> Result<usize, Box<dyn std::error::Error + Send + Sync>> {
        let registrations = self
            .discover(
                ctx,
                DiscoverOptions {
                    object_type: Some(object_type),
                    limit: 10_000,
                    ..Default::default()
                },
            )
            .await?;
        let mut tenant_ids = std::collections::BTreeSet::new();
        for registration in registrations {
            if !registration.tenant_id.is_empty() {
                tenant_ids.insert(registration.tenant_id);
            }
        }
        Ok(tenant_ids.len())
    }

    /// Removes one registration; a missing one is an `ObjectNotFound` error.
    async fn unregister(
        &self,
        ctx: &RequestContext,
        object_type: plexspaces_proto::object_registry::v1::ObjectType,
        object_id: &str,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>>;

    /// Removes every registration visible to `ctx` (up to 10,000); returns how many were removed.
    async fn unregister_all(
        &self,
        ctx: &RequestContext,
    ) -> Result<u64, Box<dyn std::error::Error + Send + Sync>> {
        let registrations = self
            .discover(
                ctx,
                DiscoverOptions {
                    limit: 10_000,
                    ..Default::default()
                },
            )
            .await?;
        let mut removed = 0_u64;
        for registration in registrations {
            let object_type = plexspaces_proto::object_registry::v1::ObjectType::try_from(
                registration.object_type,
            )
            .unwrap_or(plexspaces_proto::object_registry::v1::ObjectType::ObjectTypeActor);
            self.unregister(ctx, object_type, &registration.object_id)
                .await?;
            removed += 1;
        }
        Ok(removed)
    }

    /// Refreshes the heartbeat timestamp, clears the failure count and restores HEALTHY.
    async fn heartbeat(
        &self,
        ctx: &RequestContext,
        object_type: plexspaces_proto::object_registry::v1::ObjectType,
        object_id: &str,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>>;

    /// Lookup an object by alias (identity-based placement key).
    ///
    /// Returns `Ok(None)` if no registration holds the alias.
    /// Default implementation returns `Ok(None)` for adapters that do not support alias lookup.
    async fn lookup_by_alias(
        &self,
        _ctx: &RequestContext,
        _alias: &str,
    ) -> Result<Option<ObjectRegistration>, Box<dyn std::error::Error + Send + Sync>> {
        Ok(None)
    }

    /// Register with unique alias enforcement (Orleans grain directory pattern).
    ///
    /// If `enforce_unique` is true, an active registration with the same alias blocks
    /// the call and returns `RegisterResult::AlreadyExists` with routing info.
    /// Default implementation ignores alias and delegates to `register()`.
    async fn register_with_unique_alias(
        &self,
        ctx: &RequestContext,
        registration: ObjectRegistration,
        _enforce_unique: bool,
    ) -> Result<RegisterResult, Box<dyn std::error::Error + Send + Sync>> {
        self.register(ctx, registration).await?;
        Ok(RegisterResult::Registered)
    }

    /// Record a missed heartbeat for an object.
    ///
    /// Increments the failure count and transitions health:
    /// - count < max → DEGRADED
    /// - count >= max → DEAD (cascades to node objects when the object is a NODE)
    /// Default implementation returns DEGRADED without persisting (for adapters that lack this).
    async fn record_heartbeat_failure(
        &self,
        _ctx: &RequestContext,
        _object_type: plexspaces_proto::object_registry::v1::ObjectType,
        _object_id: &str,
    ) -> Result<HealthStatus, Box<dyn std::error::Error + Send + Sync>> {
        Ok(HealthStatus::HealthStatusDegraded)
    }

    /// Records one missed heartbeat for an object found stale, at most once per
    /// (observed heartbeat, slot) of `observed`.
    ///
    /// The write is one atomic compare-and-set: it counts the failure only while the object's
    /// `last_heartbeat` still equals the observed one and no failure of this or a later slot is
    /// stored; a heartbeat clears the stored slot. A second recorder of the same observation,
    /// or one that lost a race with a heartbeat, gets `AlreadyRecorded`, which is not an error.
    /// A missing object is an error (`NotFound`), as for `record_heartbeat_failure`. Use the
    /// plain `record_heartbeat_failure` when a single recorder is guaranteed by construction
    /// (a node judging its own actors).
    async fn record_stale_heartbeat_failure(
        &self,
        ctx: &RequestContext,
        object_type: plexspaces_proto::object_registry::v1::ObjectType,
        object_id: &str,
        observed: StaleObservation,
    ) -> Result<HeartbeatFailureOutcome, Box<dyn std::error::Error + Send + Sync>>;

    /// Mark all HEALTHY/DEGRADED/STARTING objects on `node_id` as DEAD.
    ///
    /// Called when SWIM detects that a node has permanently left the cluster.
    /// Default implementation is a no-op for adapters that do not support this.
    async fn mark_objects_dead_by_node(
        &self,
        _ctx: &RequestContext,
        _node_id: &str,
    ) -> Result<u64, Box<dyn std::error::Error + Send + Sync>> {
        Ok(0)
    }

    /// Find registrations whose `last_heartbeat` is older than `threshold_seconds` ago.
    ///
    /// Only returns objects in HEALTHY or DEGRADED state (not already DEAD/STOPPING).
    /// An empty `ctx.tenant_id()` with `is_admin=true` performs a cross-tenant scan.
    /// `object_type` restricts the scan to one type inside the query, before `limit`, so a
    /// caller that wants one type is never crowded out by stale entries of other types.
    /// Default implementation returns an empty list for adapters that do not persist heartbeats.
    async fn find_stale_heartbeats(
        &self,
        _ctx: &RequestContext,
        _threshold_seconds: i64,
        _object_type: Option<ObjectType>,
        _limit: usize,
    ) -> Result<Vec<ObjectRegistration>, Box<dyn std::error::Error + Send + Sync>> {
        Ok(vec![])
    }
}
