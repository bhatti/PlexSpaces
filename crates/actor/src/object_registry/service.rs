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

//! `Service` and `ObjectRegistry` trait implementations for [`ObjectRegistryImpl`].
//!
//! The trait methods adapt the inherent methods (which return [`ObjectRegistryError`]) to the
//! boxed-error signatures of the service-locator contract.

use super::error::ObjectRegistryError;
use super::registry::ObjectRegistryImpl;
use crate::{
    DiscoverOptions, HeartbeatFailureOutcome, ObjectRegistration, ObjectRegistry, RegisterResult,
    Service, StaleObservation,
};
use async_trait::async_trait;
use plexspaces_common::RequestContext;
use plexspaces_proto::object_registry::v1::{HealthStatus, ObjectType};

/// Error type of the `ObjectRegistry` trait.
type BoxedError = Box<dyn std::error::Error + Send + Sync>;

fn boxed(err: ObjectRegistryError) -> BoxedError {
    Box::new(err)
}

impl Service for ObjectRegistryImpl {
    fn service_name(&self) -> String {
        "ObjectRegistry".to_string()
    }
}

#[async_trait]
impl ObjectRegistry for ObjectRegistryImpl {
    async fn lookup(
        &self,
        ctx: &RequestContext,
        object_id: &str,
        object_type: Option<ObjectType>,
    ) -> Result<Option<ObjectRegistration>, BoxedError> {
        // Ids are unique per object type, so a lookup names its type; `None` is rejected as
        // an unspecified type.
        let object_type = object_type.unwrap_or(ObjectType::ObjectTypeUnspecified);
        self.lookup(ctx, object_type, object_id)
            .await
            .map_err(boxed)
    }

    async fn lookup_full(
        &self,
        ctx: &RequestContext,
        object_type: ObjectType,
        object_id: &str,
    ) -> Result<Option<ObjectRegistration>, BoxedError> {
        self.lookup(ctx, object_type, object_id)
            .await
            .map_err(boxed)
    }

    async fn register(
        &self,
        ctx: &RequestContext,
        registration: ObjectRegistration,
    ) -> Result<(), BoxedError> {
        self.register(ctx, registration).await.map_err(boxed)
    }

    async fn discover(
        &self,
        ctx: &RequestContext,
        opts: DiscoverOptions,
    ) -> Result<Vec<ObjectRegistration>, BoxedError> {
        self.discover(ctx, opts).await.map_err(boxed)
    }

    async fn unregister(
        &self,
        ctx: &RequestContext,
        object_type: ObjectType,
        object_id: &str,
    ) -> Result<(), BoxedError> {
        self.unregister(ctx, object_type, object_id)
            .await
            .map_err(boxed)
    }

    async fn list_tenant_ids_by_object_type(
        &self,
        ctx: &RequestContext,
        object_type: ObjectType,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<String>, BoxedError> {
        self.list_tenant_ids_by_object_type(ctx, object_type, offset, limit)
            .await
            .map_err(boxed)
    }

    async fn count_tenant_ids_by_object_type(
        &self,
        ctx: &RequestContext,
        object_type: ObjectType,
    ) -> Result<usize, BoxedError> {
        self.count_tenant_ids_by_object_type(ctx, object_type)
            .await
            .map_err(boxed)
    }

    async fn heartbeat(
        &self,
        ctx: &RequestContext,
        object_type: ObjectType,
        object_id: &str,
    ) -> Result<(), BoxedError> {
        self.heartbeat(ctx, object_type, object_id)
            .await
            .map_err(boxed)
    }

    async fn lookup_by_alias(
        &self,
        ctx: &RequestContext,
        alias: &str,
    ) -> Result<Option<ObjectRegistration>, BoxedError> {
        self.lookup_by_alias(ctx, alias).await.map_err(boxed)
    }

    async fn register_with_unique_alias(
        &self,
        ctx: &RequestContext,
        registration: ObjectRegistration,
        enforce_unique: bool,
    ) -> Result<RegisterResult, BoxedError> {
        self.register_with_unique_alias(ctx, registration, enforce_unique)
            .await
            .map_err(boxed)
    }

    async fn record_heartbeat_failure(
        &self,
        ctx: &RequestContext,
        object_type: ObjectType,
        object_id: &str,
    ) -> Result<HealthStatus, BoxedError> {
        self.record_heartbeat_failure(ctx, object_type, object_id)
            .await
            .map_err(boxed)
    }

    async fn record_stale_heartbeat_failure(
        &self,
        ctx: &RequestContext,
        object_type: ObjectType,
        object_id: &str,
        observed: StaleObservation,
    ) -> Result<HeartbeatFailureOutcome, BoxedError> {
        self.record_stale_heartbeat_failure(ctx, object_type, object_id, observed)
            .await
            .map_err(boxed)
    }

    async fn mark_objects_dead_by_node(
        &self,
        ctx: &RequestContext,
        node_id: &str,
    ) -> Result<u64, BoxedError> {
        self.mark_objects_dead_by_node(ctx, node_id)
            .await
            .map_err(boxed)
    }

    async fn find_stale_heartbeats(
        &self,
        ctx: &RequestContext,
        threshold_seconds: i64,
        object_type: Option<ObjectType>,
        limit: usize,
    ) -> Result<Vec<ObjectRegistration>, BoxedError> {
        self.find_stale_heartbeats(ctx, threshold_seconds, object_type, limit)
            .await
            .map_err(boxed)
    }
}
