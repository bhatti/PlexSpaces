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
use plexspaces_service_traits::{JournalStorage, ScopedPurge};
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
    /// // Register as trait object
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
    /// // Register as trait object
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

    /// The node's event bus. Always present: the locator builds it over its default channel
    /// service, so there is nothing to register and nothing to check.
    pub fn event_bus(&self) -> Arc<plexspaces_common::event_bus::EventBus> {
        Arc::clone(&self.event_bus)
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

    /// Register the SQL channel store shared by durable mailboxes and the outbox.
    pub async fn register_channel_repository(
        &self,
        repository: Arc<dyn plexspaces_channel::ChannelRepository>,
    ) {
        *self.channel_repository.write().await = Some(repository);
    }

    /// The registered channel repository, if the shared database provides one.
    pub async fn get_channel_repository(
        &self,
    ) -> Option<Arc<dyn plexspaces_channel::ChannelRepository>> {
        self.channel_repository.read().await.clone()
    }

    /// Register the node outbox (done by the node when `runtime.outbox` is enabled).
    pub async fn register_outbox_service(
        &self,
        service: Arc<dyn plexspaces_common::outbox_service::OutboxService>,
    ) {
        *self.outbox_service.write().await = Some(service);
    }

    /// Register the background task service (done by the node when `runtime.tasks` is set).
    pub async fn register_task_service(
        &self,
        service: Arc<dyn plexspaces_common::task_service::BackgroundTaskService>,
    ) {
        *self.task_service.write().await = Some(service);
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
        self.register_scoped_purge(storage.clone()).await;
        let mut journal_storage = self.journal_storage.write().await;
        *journal_storage = Some(storage);
    }

    /// Register the scoped-purge part of the journal (set by `register_journal_storage` too).
    pub async fn register_scoped_purge(&self, purge: Arc<dyn ScopedPurge>) {
        *self.scoped_purge.write().await = Some(purge);
    }

    /// Get the scoped-purge part of the journal, if registered.
    pub async fn get_scoped_purge(&self) -> Option<Arc<dyn ScopedPurge>> {
        self.scoped_purge.read().await.clone()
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
    /// This method requires the service to be registered.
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

    /// Register the TracingControlService (called once at node startup).
    pub async fn register_tracing_gate(
        &self,
        gate: Arc<crate::tracing_control_service::TracingControlServiceImpl>,
    ) {
        let mut g = self.tracing_gate.write().await;
        *g = Some(gate);
    }

}
