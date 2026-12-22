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

//! Heartbeats and health states of registered objects.
//!
//! Health moves HEALTHY -> DEGRADED -> DEAD as heartbeats are missed, and back to HEALTHY on a
//! heartbeat. A node going DEAD cascades: every object hosted on it is marked DEAD in every
//! tenant. Failure counting is atomic in the repository, so a heartbeat racing a failure never
//! gets overwritten.

use super::error::ObjectRegistryError;
use super::metrics::{observe, Operation};
use super::registry::ObjectRegistryImpl;
use super::repository::DiscoverFilter;
use plexspaces_common::{RequestContext, RequestContextExt};
use plexspaces_proto::object_registry::v1::{HealthStatus, ObjectRegistration, ObjectType};
use plexspaces_service_traits::{HeartbeatFailureOutcome, StaleObservation};
use tracing::instrument;

impl ObjectRegistryImpl {
    /// Records a heartbeat: refreshes the timestamp, clears the failure count and restores
    /// HEALTHY.
    ///
    /// # Errors
    /// - [`ObjectRegistryError::ObjectNotFound`]: the object does not exist
    /// - [`ObjectRegistryError::StorageError`]: repository failure
    #[instrument(skip(self, ctx), fields(tenant_id = %ctx.tenant_id(), namespace = %ctx.namespace(), object_id = %object_id))]
    pub async fn heartbeat(
        &self,
        ctx: &RequestContext,
        object_type: ObjectType,
        object_id: &str,
    ) -> Result<(), ObjectRegistryError> {
        observe(ctx, Operation::Heartbeat, async {
            let now = self.now_ms() / 1000;
            Ok(self
                .repository
                .record_heartbeat(ctx, object_type, object_id, now)
                .await?)
        })
        .await
    }

    /// Records a missed heartbeat and returns the resulting health status.
    ///
    /// The first failures move the object to DEGRADED; once the failure count reaches the
    /// registration's `max_heartbeat_failures` (default 3) it becomes DEAD. A DEAD node also
    /// marks the objects hosted on it DEAD, within the scope of `ctx`.
    ///
    /// # Errors
    /// - [`ObjectRegistryError::ObjectNotFound`]: the object does not exist (nothing is created)
    #[instrument(skip(self, ctx), fields(tenant_id = %ctx.tenant_id(), namespace = %ctx.namespace(), object_id = %object_id))]
    pub async fn record_heartbeat_failure(
        &self,
        ctx: &RequestContext,
        object_type: ObjectType,
        object_id: &str,
    ) -> Result<HealthStatus, ObjectRegistryError> {
        observe(ctx, Operation::HeartbeatFailure, async {
            // One repository write counts the failure and picks the status; a read-then-write
            // here could overwrite a heartbeat that raced in between.
            let outcome = self
                .repository
                .record_heartbeat_failure(ctx, object_type.clone(), object_id)
                .await?;

            self.cascade_node_death(&object_type, object_id, &outcome.status)
                .await?;
            Ok(outcome.status)
        })
        .await
    }

    /// Records one missed heartbeat for a registration a scanner found stale, at most once per
    /// (observed heartbeat, interval slot): see [`StaleObservation`]. A second recorder of the
    /// same observation, or one that raced a heartbeat, gets `AlreadyRecorded`, never an error.
    /// Only a recording that makes a node DEAD cascades to the objects it hosted.
    ///
    /// # Errors
    /// - [`ObjectRegistryError::ObjectNotFound`]: the object does not exist (nothing is created)
    #[instrument(skip(self, ctx), fields(tenant_id = %ctx.tenant_id(), namespace = %ctx.namespace(), object_id = %object_id))]
    pub async fn record_stale_heartbeat_failure(
        &self,
        ctx: &RequestContext,
        object_type: ObjectType,
        object_id: &str,
        observed: StaleObservation,
    ) -> Result<HeartbeatFailureOutcome, ObjectRegistryError> {
        observe(ctx, Operation::HeartbeatFailure, async {
            let outcome = self
                .repository
                .record_stale_heartbeat_failure(ctx, object_type.clone(), object_id, observed)
                .await?;
            if let HeartbeatFailureOutcome::Recorded(status) = &outcome {
                self.cascade_node_death(&object_type, object_id, status)
                    .await?;
            }
            Ok(outcome)
        })
        .await
    }

    /// When a node goes DEAD, marks everything it hosts DEAD in every tenant, whatever scope the
    /// node's own row lives in.
    async fn cascade_node_death(
        &self,
        object_type: &ObjectType,
        object_id: &str,
        status: &HealthStatus,
    ) -> Result<(), ObjectRegistryError> {
        if *status == HealthStatus::HealthStatusDead && *object_type == ObjectType::ObjectTypeNode {
            // system-scope: the cascade must cross tenants.
            self.repository
                .mark_dead_by_node_id(&RequestContext::system_admin(), object_id)
                .await?;
        }
        Ok(())
    }

    /// Sets the health status of an object.
    #[instrument(skip(self, ctx), fields(tenant_id = %ctx.tenant_id(), namespace = %ctx.namespace(), object_id = %object_id, status = ?status))]
    pub async fn update_health_status(
        &self,
        ctx: &RequestContext,
        object_type: ObjectType,
        object_id: &str,
        status: HealthStatus,
    ) -> Result<(), ObjectRegistryError> {
        observe(ctx, Operation::UpdateHealth, async {
            Ok(self
                .repository
                .update_health_status(ctx, object_type, object_id, status)
                .await?)
        })
        .await
    }

    /// Marks every HEALTHY, DEGRADED or STARTING object on `node_id` DEAD and returns how many
    /// were updated.
    ///
    /// Called when SWIM (cluster membership gossip) reports a node gone for good. The system
    /// scope cascades across tenants; any other context only its own tenant and namespace.
    #[instrument(skip(self, ctx), fields(tenant_id = %ctx.tenant_id(), namespace = %ctx.namespace(), node_id = %node_id))]
    pub async fn mark_objects_dead_by_node(
        &self,
        ctx: &RequestContext,
        node_id: &str,
    ) -> Result<u64, ObjectRegistryError> {
        observe(ctx, Operation::MarkDeadByNode, async {
            Ok(self.repository.mark_dead_by_node_id(ctx, node_id).await?)
        })
        .await
    }

    /// Returns HEALTHY or DEGRADED registrations (of `object_type`, any type when `None`)
    /// whose last heartbeat is older than `threshold_seconds`, at most `limit`.
    ///
    /// Used by the heartbeat monitor. The system scope scans every tenant, any other context its
    /// own tenant and namespace. The type filter runs before `limit`.
    #[instrument(skip(self, ctx), fields(tenant_id = %ctx.tenant_id(), namespace = %ctx.namespace(), threshold_seconds = %threshold_seconds, object_type = ?object_type, limit = %limit))]
    pub async fn find_stale_heartbeats(
        &self,
        ctx: &RequestContext,
        threshold_seconds: i64,
        object_type: Option<ObjectType>,
        limit: usize,
    ) -> Result<Vec<ObjectRegistration>, ObjectRegistryError> {
        observe(ctx, Operation::FindStale, async {
            Ok(self
                .repository
                .find_stale_heartbeats(ctx, threshold_seconds, object_type, limit)
                .await?)
        })
        .await
    }

    /// Returns registrations of `object_type` (any type when `None`) whose last heartbeat is
    /// older than `threshold_seconds`, at most `limit`. Unlike [`Self::find_stale_heartbeats`] it
    /// does not filter by health status.
    #[instrument(skip(self, ctx), fields(tenant_id = %ctx.tenant_id(), namespace = %ctx.namespace(), threshold_seconds = %threshold_seconds, object_type = ?object_type))]
    pub async fn find_stale(
        &self,
        ctx: &RequestContext,
        threshold_seconds: i64,
        object_type: Option<ObjectType>,
        limit: usize,
    ) -> Result<Vec<ObjectRegistration>, ObjectRegistryError> {
        observe(ctx, Operation::FindStale, async {
            let filter = DiscoverFilter {
                object_type,
                last_heartbeat_before: Some(self.now_ms() / 1000 - threshold_seconds),
                ..Default::default()
            };
            Ok(self.repository.discover(ctx, &filter, 0, limit).await?)
        })
        .await
    }
}
