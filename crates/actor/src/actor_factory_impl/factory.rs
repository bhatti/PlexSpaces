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

//! The factory type, its service lookups and the `ActorFactory` trait implementation.

use std::sync::Arc;

use async_trait::async_trait;
use plexspaces_common::ServiceNameExt;

use crate::{
    ActorFactory, ActorId, ActorRegistry, MessageSender, RequestContext, Service,
    ServiceLocator as ServiceLocatorTrait, VirtualActorManager,
};

/// Error type of factory operations.
pub(super) type FactoryError = Box<dyn std::error::Error + Send + Sync>;

/// ActorFactory implementation
///
/// ## Design
/// Uses ServiceLocator to access ActorRegistry, VirtualActorManager, and other services
/// needed for spawning actors. This decouples ActorFactory from Node directly.
pub struct ActorFactoryImpl {
    pub(super) service_locator: Arc<dyn ServiceLocatorTrait>,
}

impl ActorFactoryImpl {
    /// Create a new `ActorFactoryImpl` backed by the given service locator.
    pub fn new(service_locator: Arc<dyn ServiceLocatorTrait>) -> Self {
        Self { service_locator }
    }

    /// Create a new `ActorFactoryImpl` wrapped in an `Arc`.
    pub async fn new_arc(service_locator: Arc<dyn ServiceLocatorTrait>) -> Arc<Self> {
        Arc::new(Self::new(service_locator))
    }

    /// The node's actor registry.
    pub(super) async fn actor_registry(&self) -> Result<Arc<ActorRegistry>, FactoryError> {
        self.service_locator.actor_registry().await.ok_or_else(|| {
            "ActorRegistry not found in ServiceLocator"
                .to_string()
                .into()
        })
    }

    /// The node's virtual actor manager.
    pub(super) async fn virtual_actor_manager(
        &self,
    ) -> Result<Arc<VirtualActorManager>, FactoryError> {
        self.service_locator
            .virtual_actor_manager()
            .await
            .ok_or_else(|| {
                "VirtualActorManager not found in ServiceLocator"
                    .to_string()
                    .into()
            })
    }

    /// The node's facet manager.
    pub(super) async fn facet_manager(
        &self,
    ) -> Result<Arc<plexspaces_facet::FacetManager>, FactoryError> {
        let wrapper = self
            .service_locator
            .get_facet_manager()
            .await
            .ok_or_else(|| "FacetManager not found in ServiceLocator".to_string())?;
        Ok(wrapper.inner_clone())
    }
}

#[async_trait]
impl ActorFactory for ActorFactoryImpl {
    async fn activate_virtual_actor(
        &self,
        ctx: &RequestContext,
        actor_id: &ActorId,
    ) -> Result<(), FactoryError> {
        self.activate_virtual(ctx, actor_id).await
    }

    async fn spawn_actor(
        &self,
        ctx: &RequestContext,
        spawn_spec: &plexspaces_proto::actor::v1::ActorSpawnSpec,
        facets: Vec<Box<dyn plexspaces_facet::Facet>>,
    ) -> Result<Arc<dyn MessageSender>, FactoryError> {
        self.spawn_from_spec(ctx, spawn_spec, facets).await
    }

    async fn stop_actor(
        &self,
        ctx: &RequestContext,
        actor_id: &ActorId,
    ) -> Result<(), FactoryError> {
        self.stop_actor_impl(ctx, actor_id).await
    }
}

// Registered in the ServiceLocator under its own name.
impl Service for ActorFactoryImpl {
    fn service_name(&self) -> String {
        crate::ServiceName::ServiceNameActorFactoryImpl
            .as_str()
            .to_string()
    }
}
