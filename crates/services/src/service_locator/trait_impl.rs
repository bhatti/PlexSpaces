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

//! The read side of the locator as the `plexspaces_actor::ServiceLocator` trait.

use std::sync::Arc;

use plexspaces_actor::actor_context::{ChannelService, ObjectRegistry};
use plexspaces_actor::behavior_factory::BehaviorRegistry;
use plexspaces_actor::facet_service_wrapper::{
    FacetManagerServiceWrapper, FacetRegistryServiceWrapper,
};
use plexspaces_actor::metrics_renderer::MetricsPrometheusRenderer;
use plexspaces_actor::metrics_service_access::MetricsServiceAccess;
use plexspaces_actor::process_groups::ProcessGroupRegistry;
use plexspaces_actor::{ActorRegistry, VirtualActorManager};
use plexspaces_common::RequestContextExt;
use plexspaces_tuplespace::TupleSpaceFactory;

use super::ServiceLocatorImpl;

#[async_trait::async_trait]
impl plexspaces_actor::ServiceLocator for ServiceLocatorImpl {
    async fn get_actor_service(&self) -> Option<Arc<dyn plexspaces_service_traits::ActorService>> {
        ServiceLocatorImpl::get_actor_service(self).await
    }

    async fn get_journal_storage(
        &self,
    ) -> Option<Arc<dyn plexspaces_service_traits::JournalStorage + Send + Sync>> {
        let storage = self.journal_storage.read().await;
        storage.clone()
    }

    async fn get_keyvalue_store(&self) -> Option<Arc<dyn plexspaces_common::KeyValueStore>> {
        let store = self.keyvalue_store.read().await;
        store.clone()
    }

    async fn get_lock_manager(
        &self,
    ) -> Option<Arc<dyn plexspaces_keyvalue::locks::LockManager + Send + Sync>> {
        let manager = self.lock_manager.read().await;
        manager.clone()
    }

    async fn get_actor_factory(&self) -> Option<Arc<dyn plexspaces_service_traits::ActorFactory>> {
        ServiceLocatorImpl::get_actor_factory(self).await
    }

    async fn get_reminder_wake_handle(&self) -> Option<Arc<tokio::sync::Notify>> {
        ServiceLocatorImpl::get_reminder_wake_handle(self).await
    }

    fn is_shutdown_requested(&self) -> bool {
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread {
                tokio::task::block_in_place(|| {
                    handle.block_on(async { self.is_shutting_down().await })
                })
            } else {
                false
            }
        } else {
            false
        }
    }

    async fn request_context_for_system_operations(&self) -> plexspaces_common::RequestContext {
        // system-scope: this accessor exists to give system tasks (membership, sweeps) the
        // cross-tenant scope; request handlers must not call it.
        plexspaces_common::RequestContext::system_admin()
    }

    async fn request_context_for_system_operations_with_namespace(
        &self,
        namespace: String,
    ) -> plexspaces_common::RequestContext {
        // system-scope: as `request_context_for_system_operations`, in the given namespace.
        plexspaces_common::RequestContext::system_admin()
            .with_namespace(namespace)
    }

    async fn actor_registry(&self) -> Option<Arc<ActorRegistry>> {
        self.actor_registry().await
    }

    async fn virtual_actor_manager(&self) -> Option<Arc<VirtualActorManager>> {
        self.virtual_actor_manager().await
    }

    async fn get_channel_service(&self) -> Option<Arc<dyn ChannelService>> {
        self.get_channel_service().await
    }

    async fn get_tuplespace_factory(&self) -> Option<Arc<TupleSpaceFactory>> {
        self.tuplespace_factory.read().await.clone()
    }

    async fn get_object_registry(&self) -> Option<Arc<dyn ObjectRegistry>> {
        self.object_registry().await
    }

    async fn get_metrics_prometheus_renderer(
        &self,
    ) -> Option<Arc<dyn MetricsPrometheusRenderer + Send + Sync>> {
        ServiceLocatorImpl::get_metrics_prometheus_renderer(self).await
    }

    async fn get_metrics_service_access(
        &self,
    ) -> Option<Arc<dyn MetricsServiceAccess + Send + Sync>> {
        ServiceLocatorImpl::get_metrics_service_access(self).await
    }

    async fn get_facet_manager(&self) -> Option<Arc<FacetManagerServiceWrapper>> {
        self.facet_manager().await
    }

    async fn facet_container_for_actor(
        &self,
        ctx: &plexspaces_actor::RequestContext,
        actor_id: &str,
    ) -> Option<Arc<tokio::sync::RwLock<plexspaces_facet::FacetContainer>>> {
        let wrapper = self.get_facet_manager().await?;
        wrapper.facet_container_for_actor(ctx, actor_id).await
    }

    async fn get_facet_registry(&self) -> Option<Arc<FacetRegistryServiceWrapper>> {
        self.facet_registry().await
    }

    async fn get_node_config(&self) -> Option<plexspaces_proto::node::v1::NodeConfig> {
        let config_guard = self.node_config.lock().await;
        config_guard.clone()
    }

    async fn get_security_config(&self) -> Option<plexspaces_proto::node::v1::SecurityConfig> {
        self.get_security_config().await
    }

    async fn get_runtime_config(&self) -> Option<plexspaces_proto::node::v1::RuntimeConfig> {
        self.get_runtime_config().await
    }

    async fn is_auth_disabled(&self) -> bool {
        self.is_auth_disabled().await
    }

    async fn initialize_services(
        &self,
        release_config: Option<plexspaces_proto::node::v1::ReleaseSpec>,
    ) {
        // Check if already initialized (idempotent)
        if self.actor_registry().await.is_some() {
            // Services already initialized
            return;
        }

        // We can't get Arc from &self, so we need to work differently
        // The helper function needs Arc<ServiceLocatorImpl> for register_service_by_name
        // Since ServiceLocatorImpl contains only Arc fields, cloning is cheap (just clones the Arc pointers)
        // We'll clone self and create a new Arc pointing to the cloned instance
        // This is safe because ServiceLocatorImpl is just a container for services (all fields are Arc)
        let service_locator_impl = Arc::new(self.clone());
        crate::service_initialization::initialize_services_impl(service_locator_impl, release_config)
            .await;
    }

    fn request_shutdown(&self) {
        // Use try_current() to avoid panicking if called from outside runtime
        // If we're in a runtime, spawn a task to set shutdown
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            // We're in an async runtime - spawn task to avoid blocking
            let sl = self.clone();
            handle.spawn(async move {
                sl.set_shutdown(true).await;
            });
        } else {
            // Not in a runtime - can't set shutdown async, log warning
            tracing::warn!("Cannot request shutdown: not in async runtime context");
        }
    }

    async fn application_manager(&self) -> Option<Arc<dyn plexspaces_actor::ApplicationManager>> {
        self.get_application_manager().await
    }

    async fn get_behavior_registry(&self) -> Option<Arc<BehaviorRegistry>> {
        let registry = self.behavior_registry.read().await;
        registry.clone()
    }

    async fn get_grpc_connection_manager(
        &self,
    ) -> Option<Arc<plexspaces_actor::GrpcConnectionManager>> {
        let manager = self.grpc_connection_manager.read().await;
        manager.clone()
    }

    async fn get_actor_service_client(
        &self,
        node_id: &str,
    ) -> Result<plexspaces_actor::NodeChannel, Box<dyn std::error::Error + Send + Sync>> {
        let object_registry = self.get_object_registry().await;
        let node_registry = self.get_node_registry().await;
        let connection_manager = self
            .get_grpc_connection_manager()
            .await
            .ok_or_else(|| "GrpcConnectionManager not found in ServiceLocator".to_string())?;
        plexspaces_actor::actor_service_channel(
            object_registry.as_deref(),
            node_registry.as_deref(),
            &connection_manager,
            node_id,
        )
        .await
    }

    async fn get_application_service_client(
        &self,
        node_id: &str,
    ) -> Result<plexspaces_actor::NodeChannel, Box<dyn std::error::Error + Send + Sync>> {
        let (connection_key, node_address) =
            self.resolve_application_service_target(node_id).await?;

        let connection_manager = self
            .get_grpc_connection_manager()
            .await
            .ok_or_else(|| "GrpcConnectionManager not found in ServiceLocator".to_string())?;

        connection_manager
            .get_application_service_connection(&connection_key, &node_address)
            .await
            .map_err(|e| format!("Connection failed: {}", e).into())
    }

    async fn get_wasm_runtime(
        &self,
    ) -> Option<std::sync::Arc<dyn plexspaces_actor::WasmRuntimeTrait>> {
        let runtime = self.wasm_runtime.read().await;
        runtime.clone()
    }

    async fn get_elastic_pool_service(
        &self,
    ) -> Option<std::sync::Arc<dyn plexspaces_service_traits::elastic_pool::ElasticPoolService>> {
        let service = self.elastic_pool_service.read().await;
        service.clone()
    }

    async fn get_blob_service(
        &self,
    ) -> Option<std::sync::Arc<dyn plexspaces_actor::BlobServiceTrait>> {
        let service = self.blob_service.read().await;
        service.clone()
    }

    async fn get_service_link_service(
        &self,
    ) -> Option<std::sync::Arc<dyn plexspaces_service_traits::ServiceLinkAccess>> {
        let service = self.service_link_service.read().await;
        service.clone()
    }

    async fn get_node_registry(
        &self,
    ) -> Option<std::sync::Arc<dyn plexspaces_actor::NodeRegistryTrait>> {
        let registry = self.node_registry.read().await;
        registry.clone()
    }

    async fn get_ws_registry(
        &self,
    ) -> Option<std::sync::Arc<dyn plexspaces_actor::WsRegistryTrait>> {
        let registry = self.ws_registry.read().await;
        registry.clone()
    }

    async fn get_process_group_registry(&self) -> Option<Arc<ProcessGroupRegistry>> {
        let registry = self.process_group_registry.read().await;
        registry.clone()
    }

    async fn get_actor_transport_client(
        &self,
    ) -> Option<std::sync::Arc<dyn plexspaces_service_traits::ActorTransportClient>> {
        let client = self.actor_transport_client.read().await;
        client.clone()
    }

    async fn get_node_transport_client(
        &self,
    ) -> Option<std::sync::Arc<dyn plexspaces_service_traits::NodeTransportClient>> {
        let client = self.node_transport_client.read().await;
        client.clone()
    }

    async fn get_outbound_http_client(
        &self,
    ) -> Option<std::sync::Arc<dyn plexspaces_actor::OutboundHttpClient>> {
        ServiceLocatorImpl::get_outbound_http_client(self).await
    }

    async fn get_tracing_gate(
        &self,
    ) -> Option<std::sync::Arc<dyn plexspaces_actor::TracingGate>> {
        let g = self.tracing_gate.read().await;
        g.as_ref()
            .map(|arc| arc.clone() as Arc<dyn plexspaces_actor::TracingGate>)
    }

    async fn get_channel_repository(
        &self,
    ) -> Option<std::sync::Arc<dyn plexspaces_channel::ChannelRepository>> {
        let g = self.channel_repository.read().await;
        g.clone()
    }
}
