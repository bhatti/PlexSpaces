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

//! Factory for the registry facet and the adapter that exposes the node object registry to it.

use std::sync::Arc;

use async_trait::async_trait;
use plexspaces_facet::{Facet, FacetError, FacetFactory, FacetMetadata};
use serde_json::Value;

use super::config::{config_priority, default_metadata};
use plexspaces_common::parse_object_type;
use plexspaces_proto::object_registry::v1::{ObjectRegistration, ObjectType};

use crate::{ObjectRegistry, RequestContext};

/// Factory for creating RegistryFacet instances
///
/// ## Purpose
/// Creates RegistryFacet instances over the node's ObjectRegistry (configured in the runtime
/// config).
pub struct RegistryFacetFactory {
    object_registry: Arc<dyn ObjectRegistry>,
    auth_enabled: bool,
}

impl RegistryFacetFactory {
    /// Create a new RegistryFacetFactory
    ///
    /// ## Arguments
    /// * `object_registry` - The node's object registry
    /// * `auth_enabled` - Whether the node authenticates requests; the facet's request context
    ///   then requires a tenant
    pub fn new(object_registry: Arc<dyn ObjectRegistry>, auth_enabled: bool) -> Self {
        Self {
            object_registry,
            auth_enabled,
        }
    }
}

#[async_trait]
impl FacetFactory for RegistryFacetFactory {
    async fn create(&self, config: Value) -> Result<Box<dyn Facet>, FacetError> {
        use plexspaces_facet::capabilities::registry::{
            RegistryFacet, REGISTRY_FACET_DEFAULT_PRIORITY,
        };

        let priority = config_priority(&config, REGISTRY_FACET_DEFAULT_PRIORITY);

        Ok(Box::new(RegistryFacet::new(
            Arc::new(ObjectRegistryAdapter {
                inner: Arc::clone(&self.object_registry),
            }),
            config,
            priority,
            self.auth_enabled,
        )))
    }

    fn metadata(&self) -> FacetMetadata {
        default_metadata(
            "registry",
            plexspaces_facet::capabilities::registry::REGISTRY_FACET_DEFAULT_PRIORITY,
        )
    }
}

/// Adapter that converts core::ObjectRegistry to facet::RegistryBackend trait
struct ObjectRegistryAdapter {
    inner: Arc<dyn ObjectRegistry>,
}

#[async_trait]
impl plexspaces_facet::capabilities::registry::RegistryBackend for ObjectRegistryAdapter {
    async fn register(
        &self,
        ctx: &RequestContext,
        registration: ObjectRegistration,
    ) -> Result<(), String> {
        self.inner
            .register(ctx, registration)
            .await
            .map_err(|e| e.to_string())
    }

    async fn unregister(
        &self,
        ctx: &RequestContext,
        object_id: &str,
        object_type: Option<String>,
    ) -> Result<(), String> {
        // An unregister names the object type it removes; an absent one means an actor.
        let object_type_enum = object_type
            .as_deref()
            .map(parse_object_type)
            .transpose()?
            .unwrap_or(ObjectType::ObjectTypeActor);

        self.inner
            .unregister(ctx, object_type_enum, object_id)
            .await
            .map_err(|e| e.to_string())
    }

    async fn lookup(
        &self,
        ctx: &RequestContext,
        object_id: &str,
        object_type: Option<String>,
    ) -> Result<Option<ObjectRegistration>, String> {
        // Ids are unique per object type, so a lookup names its type; an absent one means an
        // actor, like for `unregister`.
        let object_type_enum = object_type
            .as_deref()
            .map(parse_object_type)
            .transpose()?
            .unwrap_or(ObjectType::ObjectTypeActor);

        self.inner
            .lookup(ctx, object_id, Some(object_type_enum))
            .await
            .map_err(|e| e.to_string())
    }

    async fn discover(
        &self,
        ctx: &RequestContext,
        object_type: Option<String>,
        name: Option<String>,
        labels: Option<Vec<String>>,
        health_status: Option<String>,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<ObjectRegistration>, String> {
        let object_type_enum = object_type
            .as_deref()
            .map(parse_object_type)
            .transpose()?;

        let health_status_enum = health_status.as_ref().map(|s| match s.as_str() {
            "Healthy" | "healthy" => {
                plexspaces_proto::object_registry::v1::HealthStatus::HealthStatusHealthy
            }
            "Unhealthy" | "unhealthy" | "Dead" | "dead" => {
                plexspaces_proto::object_registry::v1::HealthStatus::HealthStatusDead
            }
            "Unknown" | "unknown" => {
                plexspaces_proto::object_registry::v1::HealthStatus::HealthStatusUnknown
            }
            _ => plexspaces_proto::object_registry::v1::HealthStatus::HealthStatusUnknown,
        });

        self.inner
            .discover(
                ctx,
                crate::DiscoverOptions {
                    object_type: object_type_enum,
                    object_category: name,
                    labels,
                    health_status: health_status_enum,
                    offset,
                    limit,
                    ..Default::default()
                },
            )
            .await
            .map_err(|e| e.to_string())
    }
}
