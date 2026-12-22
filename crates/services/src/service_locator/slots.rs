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
    /// Registers `ActorService` as a trait object; the node registers the concrete impl too.
    pub async fn register_actor_service(&self, service: Arc<dyn ActorService>) {
        let mut actor_service = self.actor_service.write().await;
        *actor_service = Some(service);
    }

    /// The registered `ActorService`, if any (backs `ActorContext::get_actor_service`).
    pub async fn get_actor_service(&self) -> Option<Arc<dyn ActorService>> {
        let actor_service = self.actor_service.read().await;
        // ActorService already has Send + Sync bounds, so this is safe
        actor_service.clone()
    }

    /// Registers `ObjectRegistry` as a trait object; the node registers the concrete impl too.
    pub async fn register_object_registry(&self, service: Arc<dyn ObjectRegistry>) {
        let mut object_registry = self.object_registry.write().await;
        *object_registry = Some(service);
    }

    /// Registers the node's `ChannelService` as a trait object.
    pub async fn register_channel_service(&self, service: Arc<dyn ChannelService>) {
        let mut channel_service = self.channel_service.write().await;
        *channel_service = Some(service);
    }

    /// The node's event bus. Always present: the locator builds it over its default channel
    /// service, so there is nothing to register and nothing to check.
    pub fn event_bus(&self) -> Arc<plexspaces_common::event_bus::EventBus> {
        Arc::clone(&self.event_bus)
    }

    /// The registered `ChannelService`, if any (backs `ActorContext::get_channel_service`).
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

    /// Registers `JournalStorage` as a trait object, so callers never name a concrete backend.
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

    /// The registered `JournalStorage`, if any.
    pub async fn get_journal_storage(&self) -> Option<Arc<dyn JournalStorage + Send + Sync>> {
        let journal_storage = self.journal_storage.read().await;
        journal_storage.clone()
    }

    /// Registers `ApplicationManager` as a trait object.
    pub async fn register_application_manager(
        &self,
        manager: Arc<dyn plexspaces_actor::ApplicationManager>,
    ) {
        let mut app_manager = self.application_manager.write().await;
        *app_manager = Some(manager);
    }

    /// The registered `ApplicationManager`, if any.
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

    /// The registered `ObjectRegistry`, if any.
    pub async fn object_registry(&self) -> Option<Arc<dyn ObjectRegistry>> {
        let object_registry_guard = self.object_registry.read().await;
        object_registry_guard.clone()
    }

    /// The `TaskRouter` the node registers when it starts scheduling services, if any.
    pub async fn get_task_router(&self) -> Option<Arc<plexspaces_scheduler::TaskRouter>> {
        let router = self.task_router.read().await;
        router.clone()
    }

    /// Registers the `TaskRouter` used for shard-group management and task routing.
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
