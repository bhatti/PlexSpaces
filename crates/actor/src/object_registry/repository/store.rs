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

//! Storage abstraction for object registrations.

use super::types::{DiscoverFilter, HeartbeatFailure, RepositoryResult};
use async_trait::async_trait;
use plexspaces_common::{Clock, RequestContext};
use plexspaces_proto::object_registry::v1::{HealthStatus, ObjectRegistration, ObjectType};
use plexspaces_service_traits::{HeartbeatFailureOutcome, StaleObservation};
use std::fmt::Debug;

/// Storage backend of the object registry (SQLite, PostgreSQL, DynamoDB).
///
/// Primary key is (tenant_id, namespace, object_type, object_id), so a node and an actor with the
/// same id are different objects. Indexed columns (type, node, health, heartbeat, category) serve
/// queries and the full `ObjectRegistration` is kept as a blob. Every call is scoped to the
/// tenant and namespace of the `RequestContext`.
#[async_trait]
pub trait ObjectRegistryRepository: Send + Sync + Debug {
    /// Upserts a registration.
    ///
    /// A non-empty alias is unique within the tenant and namespace: if another object holds it,
    /// the call fails atomically with [`RepositoryError::AlreadyExists`](super::RepositoryError),
    /// so two concurrent registrations cannot both win.
    async fn put(
        &self,
        ctx: &RequestContext,
        registration: &ObjectRegistration,
    ) -> RepositoryResult<()>;

    /// Returns the registration of `object_id`, or `None`. Ids are unique per `object_type` only.
    async fn get(
        &self,
        ctx: &RequestContext,
        object_type: ObjectType,
        object_id: &str,
    ) -> RepositoryResult<Option<ObjectRegistration>>;

    /// Deletes a registration and releases its alias. Succeeds if it does not exist.
    async fn delete(
        &self,
        ctx: &RequestContext,
        object_type: ObjectType,
        object_id: &str,
    ) -> RepositoryResult<()>;

    /// Returns registrations matching `filter`, skipping `offset` and returning at most `limit`.
    /// Served from indexed columns.
    async fn discover(
        &self,
        ctx: &RequestContext,
        filter: &DiscoverFilter,
        offset: usize,
        limit: usize,
    ) -> RepositoryResult<Vec<ObjectRegistration>>;

    /// Records a successful heartbeat in one write: sets the heartbeat time to `timestamp`
    /// (Unix seconds), clears the failure count and marks the object HEALTHY. Updates indexed
    /// columns only, without touching the blob.
    ///
    /// # Errors
    /// `NotFound` if the object does not exist; a heartbeat never creates one.
    async fn record_heartbeat(
        &self,
        ctx: &RequestContext,
        object_type: ObjectType,
        object_id: &str,
        timestamp: i64,
    ) -> RepositoryResult<()>;

    /// Sets the health status.
    ///
    /// # Errors
    /// `NotFound` if the object does not exist.
    async fn update_health_status(
        &self,
        ctx: &RequestContext,
        object_type: ObjectType,
        object_id: &str,
        status: HealthStatus,
    ) -> RepositoryResult<()>;

    /// Counts registrations matching `filter`.
    async fn count(&self, ctx: &RequestContext, filter: &DiscoverFilter)
        -> RepositoryResult<usize>;

    /// Lists distinct tenant ids that have registrations of `object_type`. For admin tenant
    /// discovery; a non-admin caller with auth enabled gets only its own tenant.
    async fn list_tenant_ids_by_object_type(
        &self,
        ctx: &RequestContext,
        object_type: ObjectType,
        offset: usize,
        limit: usize,
    ) -> RepositoryResult<Vec<String>>;

    /// Count distinct tenant ids for registrations of the given object type.
    async fn count_tenant_ids_by_object_type(
        &self,
        ctx: &RequestContext,
        object_type: ObjectType,
    ) -> RepositoryResult<usize>;

    /// Whether the object exists.
    async fn exists(
        &self,
        ctx: &RequestContext,
        object_type: ObjectType,
        object_id: &str,
    ) -> RepositoryResult<bool>;

    /// Returns the registration holding `alias` (for example
    /// `{actor_type}:{name}:{namespace}:{tenant_id}`), or `None`.
    async fn get_by_alias(
        &self,
        ctx: &RequestContext,
        alias: &str,
    ) -> RepositoryResult<Option<ObjectRegistration>>;

    /// Counts a missed heartbeat and moves the object to DEGRADED, or to DEAD once the count
    /// reaches its failure budget.
    ///
    /// Count and transition are one atomic update, so a concurrent
    /// [`record_heartbeat`](Self::record_heartbeat) wins cleanly either way and a stale
    /// read-modify-write cannot overwrite restored health. A missing object is `Err(NotFound)`.
    async fn record_heartbeat_failure(
        &self,
        ctx: &RequestContext,
        object_type: ObjectType,
        object_id: &str,
    ) -> RepositoryResult<HeartbeatFailure>;

    /// [`record_heartbeat_failure`](Self::record_heartbeat_failure) guarded by `observed`: one
    /// atomic compare-and-set that counts the failure only while the object's `last_heartbeat`
    /// still equals `observed.last_heartbeat_secs` and its stored `failure_slot` is empty or
    /// below `observed.slot`, and then stores the slot. Anything else (a duplicate recorder, a
    /// heartbeat in between, an object that is not HEALTHY or DEGRADED) writes nothing and is
    /// `AlreadyRecorded` with the current status. A heartbeat
    /// ([`record_heartbeat`](Self::record_heartbeat)) and a `put` clear the slot. A missing object is
    /// `Err(NotFound)`.
    async fn record_stale_heartbeat_failure(
        &self,
        ctx: &RequestContext,
        object_type: ObjectType,
        object_id: &str,
        observed: StaleObservation,
    ) -> RepositoryResult<HeartbeatFailureOutcome>;

    /// The clock behind every timestamp of this repository (`updated_at`, the staleness cut-off).
    /// `ObjectRegistryImpl` reads time here too, so both agree on "now".
    fn clock(&self) -> &dyn Clock;

    /// Marks every object hosted on `node_id` DEAD and returns how many were updated.
    ///
    /// The system scope (`ctx.is_system_admin()`) cascades across every tenant and, with an empty
    /// namespace, every namespace, because a node's death is a node-wide fact. Any other context
    /// only marks objects of its own tenant and namespace.
    async fn mark_dead_by_node_id(
        &self,
        ctx: &RequestContext,
        node_id: &str,
    ) -> RepositoryResult<u64>;

    /// Finds HEALTHY or DEGRADED registrations whose heartbeat is older than
    /// `now - threshold_seconds`, at most `limit` per scan. `object_type`, if set, is applied in
    /// the query before `limit`.
    ///
    /// Scope: the system scope scans all tenants (used by `HeartbeatMonitor`). Any other context
    /// is limited to its tenant, and to its namespace when it names one. Every backend follows
    /// the same rule as `discover`.
    async fn find_stale_heartbeats(
        &self,
        ctx: &RequestContext,
        threshold_seconds: i64,
        object_type: Option<ObjectType>,
        limit: usize,
    ) -> RepositoryResult<Vec<ObjectRegistration>>;
}
