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

//! Typed slots: services stored as trait objects, retrievable without knowing the concrete type.

use super::ServiceLocatorImpl;
use plexspaces_actor::actor_context::{ActorService, ChannelService, ObjectRegistry};
use plexspaces_actor::metrics_renderer::MetricsPrometheusRenderer;
use plexspaces_actor::metrics_service_access::MetricsServiceAccess;
use plexspaces_service_traits::JournalStorage;
use std::sync::Arc;

impl ServiceLocatorImpl {
    /// Register ActorService as a trait object
    ///
    /// ## Purpose
    /// Allows ActorService to be retrieved by trait type when the concrete type is unknown.
    /// This is used by Node to register ActorServiceImpl both as concrete type and as trait object.
    ///
    /// ## Arguments
    /// * `service` - ActorService as a trait object
    ///
    /// ## Example
    /// ```rust,ignore
    /// // Register as concrete type
    /// service_locator.register_service(actor_service_wrapper.clone()).await;
    /// // Also register as trait object
    /// let actor_service: Arc<dyn ActorService> = actor_service_wrapper.clone() as Arc<dyn ActorService>;
    /// service_locator.register_actor_service(actor_service).await;
    /// ```
    pub async fn register_actor_service(&self, service: Arc<dyn ActorService>) {
        let mut actor_service = self.actor_service.write().await;
        *actor_service = Some(service);
    }

    /// Get ActorService
    ///
    /// ## Purpose
    /// Retrieves ActorService that was registered as a trait object.
    /// This allows ActorContext::get_actor_service() to work without unsafe code.
    ///
    /// ## Returns
    /// `Some(Arc<dyn ActorService>)` if registered, `None` otherwise
    pub async fn get_actor_service(&self) -> Option<Arc<dyn ActorService>> {
        let actor_service = self.actor_service.read().await;
        // ActorService already has Send + Sync bounds, so this is safe
        actor_service.clone()
    }

    /// Register ObjectRegistry as a trait object
    ///
    /// ## Purpose
    /// Allows ObjectRegistry to be retrieved by trait type when the concrete type is unknown.
    /// This is used by Node to register ObjectRegistry both as concrete type and as trait object.
    ///
    /// ## Arguments
    /// * `service` - ObjectRegistry as a trait object
    ///
    /// ## Example
    /// ```rust,ignore
    /// // Register as concrete type
    /// service_locator.register_service_by_name(ServiceName::ServiceNameObjectRegistry.as_str(), object_registry.clone()).await;
    /// // Also register as trait object
    /// let object_registry_trait: Arc<dyn ObjectRegistry> = object_registry.clone();
    /// service_locator.register_object_registry(object_registry_trait).await;
    /// ```
    pub async fn register_object_registry(&self, service: Arc<dyn ObjectRegistry>) {
        let mut object_registry = self.object_registry.write().await;
        *object_registry = Some(service);
    }

    /// Register ChannelService as a trait object
    ///
    /// ## Purpose
    /// Allows ChannelService to be retrieved by trait type when the concrete type is unknown.
    /// This is used by Node to register ChannelService implementations as trait objects.
    ///
    /// ## Arguments
    /// * `service` - ChannelService as a trait object
    pub async fn register_channel_service(&self, service: Arc<dyn ChannelService>) {
        let mut channel_service = self.channel_service.write().await;
        *channel_service = Some(service);
    }

    /// Get ChannelService
    ///
    /// ## Purpose
    /// Retrieves ChannelService that was registered as a trait object.
    /// This allows ActorContext::get_channel_service() to work without unsafe code.
    ///
    /// ## Returns
    /// `Some(Arc<dyn ChannelService>)` if registered, `None` otherwise
    pub async fn get_channel_service(&self) -> Option<Arc<dyn ChannelService>> {
        let channel_service = self.channel_service.read().await;
        channel_service.clone()
    }

    /// Register JournalStorage as a trait object
    ///
    /// ## Purpose
    /// Allows JournalStorage to be retrieved by trait type when the concrete type is unknown.
    /// This enables trait-based retrieval without hardcoding concrete storage implementations.
    ///
    /// ## Arguments
    /// * `storage` - JournalStorage as a trait object
    pub async fn register_journal_storage(&self, storage: Arc<dyn JournalStorage + Send + Sync>) {
        let mut journal_storage = self.journal_storage.write().await;
        *journal_storage = Some(storage);
    }

    /// Get JournalStorage
    ///
    /// ## Purpose
    /// Retrieves JournalStorage that was registered as a trait object.
    /// This allows components to retrieve storage without knowing the concrete type.
    ///
    /// ## Returns
    /// `Some(Arc<dyn JournalStorage>)` if registered, `None` otherwise
    pub async fn get_journal_storage(&self) -> Option<Arc<dyn JournalStorage + Send + Sync>> {
        let journal_storage = self.journal_storage.read().await;
        journal_storage.clone()
    }

    /// Register Prometheus exposition renderer (in-process metrics snapshot).
    pub async fn register_metrics_prometheus_renderer(
        &self,
        renderer: Arc<dyn MetricsPrometheusRenderer + Send + Sync>,
    ) {
        let mut g = self.metrics_prometheus_renderer.write().await;
        *g = Some(renderer);
    }

    /// Get registered Prometheus renderer.
    pub async fn get_metrics_prometheus_renderer(
        &self,
    ) -> Option<Arc<dyn MetricsPrometheusRenderer + Send + Sync>> {
        let g = self.metrics_prometheus_renderer.read().await;
        g.clone()
    }

    /// Register in-process metrics service (same backend as gRPC MetricsService).
    pub async fn register_metrics_service_access(
        &self,
        service: Arc<dyn MetricsServiceAccess + Send + Sync>,
    ) {
        let mut g = self.metrics_service_access.write().await;
        *g = Some(service);
    }

    pub async fn get_metrics_service_access(
        &self,
    ) -> Option<Arc<dyn MetricsServiceAccess + Send + Sync>> {
        let g = self.metrics_service_access.read().await;
        g.clone()
    }

    /// Register ApplicationManager as a trait object
    ///
    /// ## Purpose
    /// Allows ApplicationManager to be retrieved by trait type.
    ///
    /// ## Arguments
    /// * `manager` - ApplicationManager as a trait object
    pub async fn register_application_manager(
        &self,
        manager: Arc<dyn plexspaces_actor::ApplicationManager>,
    ) {
        let mut app_manager = self.application_manager.write().await;
        *app_manager = Some(manager);
    }

    /// Get ApplicationManager
    ///
    /// ## Purpose
    /// Retrieves ApplicationManager that was registered as a trait object.
    ///
    /// ## Returns
    /// `Some(Arc<dyn ApplicationManager>)` if registered, `None` otherwise
    pub async fn get_application_manager(
        &self,
    ) -> Option<Arc<dyn plexspaces_actor::ApplicationManager>> {
        let app_manager = self.application_manager.read().await;
        app_manager.clone()
    }

    /// Register ActorFactory (internal method)
    pub async fn register_actor_factory(&self, factory: Arc<dyn plexspaces_actor::ActorFactory>) {
        let mut actor_factory = self.actor_factory.write().await;
        *actor_factory = Some(factory);
    }

    /// Get ActorFactory (internal method)
    pub async fn get_actor_factory(&self) -> Option<Arc<dyn plexspaces_actor::ActorFactory>> {
        let actor_factory = self.actor_factory.read().await;
        actor_factory.clone()
    }

    /// Get ObjectRegistry service as trait object
    ///
    /// ## Returns
    /// `Some(Arc<dyn ObjectRegistry>)` if registered, `None` otherwise
    ///
    /// ## Example
    /// ```rust,ignore
    /// let registry: Arc<dyn ObjectRegistry> = service_locator.object_registry().await?;
    /// ```
    /// Get ObjectRegistry service as trait object
    ///
    /// ## Returns
    /// `Some(Arc<dyn ObjectRegistry>)` if registered, `None` otherwise
    ///
    /// ## Note
    /// This method requires the service to be registered. Callers that need the concrete
    /// type (`plexspaces_actor::object_registry::ObjectRegistryImpl`) can use
    /// `get_service_by_name`, then cast to `Arc<dyn ObjectRegistry>`:
    /// ```rust,ignore
    /// let registry: Arc<plexspaces_actor::object_registry::ObjectRegistryImpl> =
    ///     service_locator.get_service_by_name(ServiceName::ServiceNameObjectRegistry.as_str()).await?;
    /// let registry_trait: Arc<dyn ObjectRegistry> = registry;
    /// ```
    ///
    /// ## Example
    /// ```rust,ignore
    /// let registry: Arc<dyn ObjectRegistry> = service_locator.object_registry().await?;
    /// ```
    /// Get ObjectRegistry service as trait object
    ///
    /// ## Returns
    /// `Some(Arc<dyn ObjectRegistry>)` if registered, `None` otherwise
    ///
    /// ## Example
    /// ```rust,ignore
    /// let registry: Arc<dyn ObjectRegistry> = service_locator.object_registry().await?;
    /// ```
    pub async fn object_registry(&self) -> Option<Arc<dyn ObjectRegistry>> {
        let object_registry_guard = self.object_registry.read().await;
        object_registry_guard.clone()
    }

    /// Get TaskRouter
    ///
    /// ## Purpose
    /// Retrieves TaskRouter for registering actor groups and routing tasks.
    /// TaskRouter is registered by Node when it initializes scheduling services.
    ///
    /// ## Returns
    /// `Some(Arc<TaskRouter>)` if registered, `None` otherwise
    pub async fn get_task_router(&self) -> Option<Arc<plexspaces_scheduler::TaskRouter>> {
        let router = self.task_router.read().await;
        router.clone()
    }

    /// Register TaskRouter
    ///
    /// ## Purpose
    /// Registers TaskRouter for shard group management and task routing.
    /// Called by Node when initializing scheduling services.
    ///
    /// ## Arguments
    /// * `router` - TaskRouter to register
    pub async fn register_task_router(&self, router: Arc<plexspaces_scheduler::TaskRouter>) {
        let mut task_router = self.task_router.write().await;
        *task_router = Some(router);
    }

    /// Outbound HTTP client for configured service links.
    pub async fn get_outbound_http_client(
        &self,
    ) -> Option<Arc<dyn plexspaces_actor::OutboundHttpClient>> {
        let g = self.outbound_http_client.read().await;
        g.clone()
    }

    /// Register outbound HTTP client (normally from `RuntimeConfig.service_links`).
    pub async fn register_outbound_http_client(
        &self,
        client: Arc<dyn plexspaces_actor::OutboundHttpClient>,
    ) {
        let mut g = self.outbound_http_client.write().await;
        *g = Some(client);
    }

    /// Unregister the outbound HTTP client (called when all service links are removed).
    pub async fn unregister_outbound_http_client(&self) {
        let mut g = self.outbound_http_client.write().await;
        *g = None;
    }

    /// Register the TracingControlService (called once at node startup).
    pub async fn register_tracing_gate(
        &self,
        gate: Arc<crate::tracing_control_service::TracingControlServiceImpl>,
    ) {
        let mut g = self.tracing_gate.write().await;
        *g = Some(gate);
    }

    /// Register ChannelRepository for tenant-isolated durable mailbox channels.
    pub async fn register_channel_repository(
        &self,
        repo: Arc<dyn plexspaces_channel::ChannelRepository>,
    ) {
        let mut g = self.channel_repository.write().await;
        *g = Some(repo);
    }
}
