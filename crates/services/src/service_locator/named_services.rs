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


//! Typed registration and lookup of the node's core services (actor registry, virtual actor
//! manager, facet manager and registry, and the concrete services the node's gRPC layer wraps).

use super::ServiceLocatorImpl;
use plexspaces_actor::actor_factory_impl::ActorFactoryImpl;
use plexspaces_actor::facet_service_wrapper::{
    FacetManagerServiceWrapper, FacetRegistryServiceWrapper,
};
use plexspaces_actor::{ActorRegistry, VirtualActorManager};
use std::sync::Arc;

use crate::metrics_service::MetricsServiceImpl;
use crate::process_group_service::ProcessGroupServiceImpl;

impl ServiceLocatorImpl {
    /// Returns the actor registry, or `None` before it is registered.
    pub async fn actor_registry(&self) -> Option<Arc<ActorRegistry>> {
        self.actor_registry.read().await.clone()
    }

    /// Registers the actor registry.
    pub async fn register_actor_registry(&self, registry: Arc<ActorRegistry>) {
        *self.actor_registry.write().await = Some(registry);
    }

    /// Returns the virtual actor manager, or `None` before it is registered.
    pub async fn virtual_actor_manager(&self) -> Option<Arc<VirtualActorManager>> {
        self.virtual_actor_manager.read().await.clone()
    }

    /// Registers the virtual actor manager.
    pub async fn register_virtual_actor_manager(&self, manager: Arc<VirtualActorManager>) {
        *self.virtual_actor_manager.write().await = Some(manager);
    }

    /// Returns the facet manager wrapper, or `None` before it is registered.
    pub async fn facet_manager(&self) -> Option<Arc<FacetManagerServiceWrapper>> {
        self.facet_manager.read().await.clone()
    }

    /// Registers the facet manager wrapper.
    pub async fn register_facet_manager(&self, service: Arc<FacetManagerServiceWrapper>) {
        *self.facet_manager.write().await = Some(service);
    }

    /// Returns the facet registry wrapper, or `None` before it is registered.
    pub async fn facet_registry(&self) -> Option<Arc<FacetRegistryServiceWrapper>> {
        self.facet_registry.read().await.clone()
    }

    /// Registers the facet registry wrapper.
    pub async fn register_facet_registry(&self, service: Arc<FacetRegistryServiceWrapper>) {
        *self.facet_registry.write().await = Some(service);
    }

    /// Returns the concrete actor factory, for the `ActorFactoryImpl`-only
    /// `spawn_built_actor_impl`. Use `get_actor_factory` everywhere else.
    pub async fn actor_factory_impl(&self) -> Option<Arc<ActorFactoryImpl>> {
        self.actor_factory_impl.read().await.clone()
    }

    /// Registers the concrete actor factory.
    pub async fn register_actor_factory_impl(&self, factory: Arc<ActorFactoryImpl>) {
        *self.actor_factory_impl.write().await = Some(factory);
    }

    /// Returns the process-group service the node's gRPC layer wraps.
    pub async fn process_group_service(&self) -> Option<Arc<ProcessGroupServiceImpl>> {
        self.process_group_service.read().await.clone()
    }

    /// Registers the process-group service.
    pub async fn register_process_group_service(&self, service: Arc<ProcessGroupServiceImpl>) {
        *self.process_group_service.write().await = Some(service);
    }

    /// Returns the node's metrics service the gRPC layer wraps.
    pub async fn metrics_service(&self) -> Option<Arc<MetricsServiceImpl>> {
        self.metrics_service.read().await.clone()
    }

    /// Registers the node's metrics service.
    pub async fn register_metrics_service(&self, service: Arc<MetricsServiceImpl>) {
        *self.metrics_service.write().await = Some(service);
    }
}
