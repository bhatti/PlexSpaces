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

/// Object Registry Repository trait
///
/// ## Purpose
/// Provides storage abstraction for object registrations with indexed columns
/// for efficient queries.
///
/// ## Design
/// - **Primary key**: (tenant_id, namespace, object_type, object_id), so a node and an actor
///   with the same id are different objects
/// - **Indexed columns**: object_type, node_id, health_status, last_heartbeat, object_category
/// - **Blob storage**: Full ObjectRegistration preserved for complete data
///
/// ## Multi-tenancy
/// All operations are scoped to tenant_id and namespace from RequestContext.
#[async_trait]
pub trait ObjectRegistryRepository: Send + Sync + Debug {
    /// Store or update an object registration
    ///
    /// ## Arguments
    /// * `ctx` - RequestContext with tenant_id and namespace
    /// * `registration` - ObjectRegistration to store
    ///
    /// ## Behavior
    /// - Upsert: creates if not exists, updates if exists
    /// - Extracts indexed fields from registration for fast queries
    /// - Stores full registration as blob
    /// - A non-empty alias is unique within the tenant and namespace: another object holding
    ///   it fails the call with [`RepositoryError::AlreadyExists`](super::RepositoryError)
    ///   atomically, so two concurrent registrations can never both win
    async fn put(
        &self,
        ctx: &RequestContext,
        registration: &ObjectRegistration,
    ) -> RepositoryResult<()>;

    /// Get an object registration by ID
    ///
    /// ## Arguments
    /// * `ctx` - RequestContext with tenant_id and namespace
    /// * `object_type` - Kind of object; ids are unique per kind only
    /// * `object_id` - Object identifier
    ///
    /// ## Returns
    /// - `Ok(Some(registration))` if found
    /// - `Ok(None)` if not found
    async fn get(
        &self,
        ctx: &RequestContext,
        object_type: ObjectType,
        object_id: &str,
    ) -> RepositoryResult<Option<ObjectRegistration>>;

    /// Delete an object registration
    ///
    /// ## Arguments
    /// * `ctx` - RequestContext with tenant_id and namespace
    /// * `object_type` - Kind of object
    /// * `object_id` - Object identifier
    ///
    /// ## Returns
    /// - `Ok(())` on success (idempotent - succeeds even if not found); the object's alias, if
    ///   any, is released with it
    async fn delete(
        &self,
        ctx: &RequestContext,
        object_type: ObjectType,
        object_id: &str,
    ) -> RepositoryResult<()>;

    /// Discover objects matching filter criteria
    ///
    /// ## Arguments
    /// * `ctx` - RequestContext with tenant_id and namespace
    /// * `filter` - Filter criteria (object_type, health_status, etc.)
    /// * `offset` - Number of results to skip
    /// * `limit` - Maximum number of results to return
    ///
    /// ## Returns
    /// Vector of matching ObjectRegistrations
    ///
    /// ## Performance
    /// Uses indexed columns for efficient filtering. O(log n + k) where k = results.
    async fn discover(
        &self,
        ctx: &RequestContext,
        filter: &DiscoverFilter,
        offset: usize,
        limit: usize,
    ) -> RepositoryResult<Vec<ObjectRegistration>>;

    /// Record a successful heartbeat: set the heartbeat timestamp, clear the failure count and
    /// mark the object HEALTHY, in one write.
    ///
    /// ## Arguments
    /// * `ctx` - RequestContext with tenant_id and namespace
    /// * `object_type` - Kind of object
    /// * `object_id` - Object identifier
    /// * `timestamp` - New heartbeat timestamp (Unix seconds)
    ///
    /// ## Returns
    /// - `Ok(())` on success
    /// - `Err(NotFound)` if object doesn't exist; a heartbeat never creates an object
    ///
    /// ## Performance
    /// Single update on indexed columns - no blob read/write required.
    async fn record_heartbeat(
        &self,
        ctx: &RequestContext,
        object_type: ObjectType,
        object_id: &str,
        timestamp: i64,
    ) -> RepositoryResult<()>;

    /// Update health status for an object
    ///
    /// ## Arguments
    /// * `ctx` - RequestContext with tenant_id and namespace
    /// * `object_type` - Kind of object
    /// * `object_id` - Object identifier
    /// * `status` - New health status
    ///
    /// ## Returns
    /// - `Ok(())` on success
    /// - `Err(NotFound)` if object doesn't exist
    async fn update_health_status(
        &self,
        ctx: &RequestContext,
        object_type: ObjectType,
        object_id: &str,
        status: HealthStatus,
    ) -> RepositoryResult<()>;

    /// Count objects matching filter criteria
    ///
    /// ## Arguments
    /// * `ctx` - RequestContext with tenant_id and namespace
    /// * `filter` - Filter criteria
    ///
    /// ## Returns
    /// Count of matching objects
    async fn count(&self, ctx: &RequestContext, filter: &DiscoverFilter)
        -> RepositoryResult<usize>;

    /// List distinct tenant ids for registrations of the given object type.
    ///
    /// ## Purpose
    /// Provides a storage-backed source of truth for administrative tenant discovery.
    /// When auth is enabled for a non-admin caller, the current tenant is returned
    /// directly instead of querying cross-tenant state.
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

    /// Check if an object exists
    ///
    /// ## Arguments
    /// * `ctx` - RequestContext with tenant_id and namespace
    /// * `object_type` - Kind of object
    /// * `object_id` - Object identifier
    ///
    /// ## Returns
    /// true if exists, false otherwise
    async fn exists(
        &self,
        ctx: &RequestContext,
        object_type: ObjectType,
        object_id: &str,
    ) -> RepositoryResult<bool>;

    /// Lookup an object registration by alias (identity-based placement key).
    ///
    /// ## Arguments
    /// * `ctx` - RequestContext with tenant_id and namespace
    /// * `alias` - Alias string (e.g. "{actor_type}:{name}:{namespace}:{tenant_id}")
    ///
    /// ## Returns
    /// - `Ok(Some(registration))` if alias is registered
    /// - `Ok(None)` if not found
    async fn get_by_alias(
        &self,
        ctx: &RequestContext,
        alias: &str,
    ) -> RepositoryResult<Option<ObjectRegistration>>;

    /// Record a missed heartbeat: count the failure and move the object to DEGRADED, or to DEAD
    /// once the count reaches its failure budget.
    ///
    /// The count and the transition are one atomic update, so a concurrent
    /// [`record_heartbeat`](Self::record_heartbeat) is either applied before it (the failure
    /// counts from zero) or after it (the object ends HEALTHY); a stale read-modify-write can
    /// never overwrite the restored health. A missing object is `Err(NotFound)`; the call never
    /// creates one.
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

    /// The clock every timestamp of this repository comes from (`updated_at`, the staleness
    /// cut-off). `ObjectRegistryImpl` reads time through this accessor, so a registry and its
    /// repository cannot disagree about "now".
    fn clock(&self) -> &dyn Clock;

    /// Mark all objects hosted on a given node as DEAD (cascading health on node failure).
    ///
    /// ## Scope
    /// - The system scope (`ctx.is_system_admin()`) cascades across every tenant and, when
    ///   its namespace is empty, every namespace: a node's death is a node-wide fact.
    /// - Any other context only marks the objects of its own tenant and namespace.
    ///
    /// ## Arguments
    /// * `ctx` - RequestContext
    /// * `node_id` - The node that went DEAD
    ///
    /// ## Returns
    /// Number of objects that were updated.
    async fn mark_dead_by_node_id(
        &self,
        ctx: &RequestContext,
        node_id: &str,
    ) -> RepositoryResult<u64>;

    /// Find registrations with stale heartbeats (last_heartbeat older than threshold).
    ///
    /// Only returns objects in HEALTHY or DEGRADED state (not already DEAD/STOPPING).
    ///
    /// ## Multi-tenancy contract
    /// - `ctx.is_system_admin()` (admin with an empty tenant) → cross-tenant scan, returns
    ///   stale entries across all tenants. Used by `HeartbeatMonitor`.
    /// - Any other context → scoped to its tenant, and to its namespace when it names one (an
    ///   empty namespace covers every namespace of the tenant). Every backend applies this
    ///   rule, the same one `discover` uses.
    ///
    /// ## Arguments
    /// * `ctx` - RequestContext; the system scope for a cross-tenant scan
    /// * `threshold_seconds` - Heartbeat older than (now - threshold_seconds) is stale
    /// * `object_type` - Only this type when set; applied in the query, before `limit`
    /// * `limit` - Maximum objects to return per scan
    async fn find_stale_heartbeats(
        &self,
        ctx: &RequestContext,
        threshold_seconds: i64,
        object_type: Option<ObjectType>,
        limit: usize,
    ) -> RepositoryResult<Vec<ObjectRegistration>>;
}
