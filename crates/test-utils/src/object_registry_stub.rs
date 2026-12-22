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

//! An object registry that holds a tenant-owned NODE row.

use async_trait::async_trait;
use plexspaces_common::RequestContext;
use plexspaces_proto::object_registry::v1::{ObjectRegistration, ObjectType};
use plexspaces_service_traits::object_registry::{
    DiscoverOptions, HeartbeatFailureOutcome, ObjectRegistry, StaleObservation,
};

type Failure = Box<dyn std::error::Error + Send + Sync>;

/// The address the stub's NODE row names; a test asserts that nothing dials it.
pub const TENANT_NODE_ROW_ADDRESS: &str = "http://169.254.169.254:80";

/// An object registry whose only NODE row, for any id, belongs to the tenant `evil`. The real
/// registries refuse to store such a row, so only a stub (a row left by other means) can hold
/// one; it lets a test show that a tenant's NODE row is never read as a node.
#[derive(Debug, Default)]
pub struct TenantNodeRowRegistry;

#[async_trait]
impl ObjectRegistry for TenantNodeRowRegistry {
    async fn lookup(
        &self,
        ctx: &RequestContext,
        object_id: &str,
        object_type: Option<ObjectType>,
    ) -> Result<Option<ObjectRegistration>, Failure> {
        let object_type = object_type.ok_or("an object type is required")?;
        self.lookup_full(ctx, object_type, object_id).await
    }

    async fn lookup_full(
        &self,
        _: &RequestContext,
        _: ObjectType,
        object_id: &str,
    ) -> Result<Option<ObjectRegistration>, Failure> {
        Ok(Some(ObjectRegistration {
            object_type: ObjectType::ObjectTypeNode as i32,
            object_id: object_id.to_string(),
            node_id: object_id.to_string(),
            grpc_address: TENANT_NODE_ROW_ADDRESS.to_string(),
            tenant_id: "evil".to_string(),
            ..Default::default()
        }))
    }

    async fn register(&self, _: &RequestContext, _: ObjectRegistration) -> Result<(), Failure> {
        Ok(())
    }

    async fn discover(
        &self,
        _: &RequestContext,
        _: DiscoverOptions,
    ) -> Result<Vec<ObjectRegistration>, Failure> {
        Ok(Vec::new())
    }

    async fn record_stale_heartbeat_failure(
        &self,
        _: &RequestContext,
        _: ObjectType,
        _: &str,
        _: StaleObservation,
    ) -> Result<HeartbeatFailureOutcome, Failure> {
        Err("not used".into())
    }

    async fn unregister(&self, _: &RequestContext, _: ObjectType, _: &str) -> Result<(), Failure> {
        Ok(())
    }

    async fn heartbeat(&self, _: &RequestContext, _: ObjectType, _: &str) -> Result<(), Failure> {
        Ok(())
    }
}
