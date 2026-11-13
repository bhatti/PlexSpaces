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

//! The registration side of the locator as the `InitializableServiceLocator` trait.

use std::sync::Arc;

use plexspaces_actor::actor_context::{ActorService, ChannelService, ObjectRegistry};
use plexspaces_actor::behavior_factory::BehaviorRegistry;
use plexspaces_actor::facet_service_wrapper::{
    FacetManagerServiceWrapper, FacetRegistryServiceWrapper,
};
use plexspaces_actor::metrics_renderer::MetricsPrometheusRenderer;
use plexspaces_actor::metrics_service_access::MetricsServiceAccess;
use plexspaces_actor::process_groups::ProcessGroupRegistry;
use plexspaces_actor::{ActorRegistry, Service};
use plexspaces_service_traits::JournalStorage;
use plexspaces_tuplespace::TupleSpaceFactory;

use super::ServiceLocatorImpl;

#[async_trait::async_trait]
impl plexspaces_actor::InitializableServiceLocator for ServiceLocatorImpl {
    async fn register_service<T: Service + 'static>(&self, service: Arc<T>)
    where
        Self: Sized,
    {
        self.register_service(service).await;
    }

    async fn get_service<T: Service + 'static>(&self) -> Option<Arc<T>>
    where
        Self: Sized,
    {
        self.get_service().await
    }

    async fn register_service_by_name<T: Service + 'static>(&self, name: &str, service: Arc<T>)
    where
        Self: Sized,
    {
        self.register_service_by_name(name, service).await;
    }

    async fn get_service_by_name<T: Service + 'static>(&self, name: &str) -> Option<Arc<T>>
    where
        Self: Sized,
    {
        self.get_service_by_name(name).await
    }

    async fn register_actor_registry(&self, registry: Arc<ActorRegistry>) {
        self.register_actor_registry(registry).await;
    }

    async fn register_actor_factory(&self, factory: Arc<dyn plexspaces_actor::ActorFactory>) {
        self.register_actor_factory(factory).await;
    }

    async fn register_actor_service(&self, service: Arc<dyn ActorService>) {
        self.register_actor_service(service).await;
    }

    async fn register_channel_service(&self, service: Arc<dyn ChannelService>) {
        self.register_channel_service(service).await;
    }

    async fn register_tuplespace_factory(&self, factory: Arc<TupleSpaceFactory>) {
        *self.tuplespace_factory.write().await = Some(factory);
    }

    async fn register_object_registry(&self, service: Arc<dyn ObjectRegistry>) {
        self.register_object_registry(service).await;
    }

    async fn register_journal_storage(&self, service: Arc<dyn JournalStorage + Send + Sync>) {
        let mut storage = self.journal_storage.write().await;
        *storage = Some(service);
    }

    async fn register_lock_manager(
        &self,
        service: Arc<dyn plexspaces_keyvalue::locks::LockManager + Send + Sync>,
    ) {
        let mut manager = self.lock_manager.write().await;
        *manager = Some(service);
    }

    async fn register_metrics_prometheus_renderer(
        &self,
        renderer: Arc<dyn MetricsPrometheusRenderer + Send + Sync>,
    ) {
        ServiceLocatorImpl::register_metrics_prometheus_renderer(self, renderer).await;
    }

    async fn register_metrics_service_access(
        &self,
        service: Arc<dyn MetricsServiceAccess + Send + Sync>,
    ) {
        ServiceLocatorImpl::register_metrics_service_access(self, service).await;
    }

    async fn register_facet_manager(&self, service: Arc<FacetManagerServiceWrapper>) {
        self.register_service(service).await;
    }

    async fn register_facet_registry(&self, service: Arc<FacetRegistryServiceWrapper>) {
        self.register_service(service).await;
    }

    async fn register_node_config(&self, config: plexspaces_proto::node::v1::NodeConfig) {
        let mut config_guard = self.node_config.lock().await;
        *config_guard = Some(config);
    }

    async fn register_security_config(&self, config: plexspaces_proto::node::v1::SecurityConfig) {
        self.register_security_config(config).await
    }

    async fn register_runtime_config(&self, config: plexspaces_proto::node::v1::RuntimeConfig) {
        self.register_runtime_config(config).await
    }

    async fn register_application_manager(
        &self,
        manager: Arc<dyn plexspaces_actor::ApplicationManager>,
    ) {
        let mut app_manager = self.application_manager.write().await;
        *app_manager = Some(manager);
    }

    async fn register_behavior_registry(&self, registry: Arc<BehaviorRegistry>) {
        let mut behavior_registry = self.behavior_registry.write().await;
        *behavior_registry = Some(registry);
    }

    async fn register_grpc_connection_manager(
        &self,
        manager: Arc<plexspaces_actor::GrpcConnectionManager>,
    ) {
        let mut grpc_manager = self.grpc_connection_manager.write().await;
        *grpc_manager = Some(manager);
    }

    async fn register_wasm_runtime(
        &self,
        runtime: std::sync::Arc<dyn plexspaces_actor::WasmRuntimeTrait>,
    ) {
        let mut wasm_runtime = self.wasm_runtime.write().await;
        *wasm_runtime = Some(runtime);
    }

    async fn register_elastic_pool_service(
        &self,
        service: std::sync::Arc<dyn plexspaces_service_traits::elastic_pool::ElasticPoolService>,
    ) {
        let mut elastic_pool_service = self.elastic_pool_service.write().await;
        *elastic_pool_service = Some(service);
    }

    async fn register_blob_service(
        &self,
        service: std::sync::Arc<dyn plexspaces_actor::BlobServiceTrait>,
    ) {
        let mut blob_service = self.blob_service.write().await;
        *blob_service = Some(service);
    }

    async fn register_service_link_service(
        &self,
        service: std::sync::Arc<dyn plexspaces_service_traits::ServiceLinkAccess>,
    ) {
        let mut sls = self.service_link_service.write().await;
        *sls = Some(service);
    }

    async fn register_node_registry(
        &self,
        registry: std::sync::Arc<dyn plexspaces_actor::NodeRegistryTrait>,
    ) {
        let mut node_registry = self.node_registry.write().await;
        *node_registry = Some(registry);
    }

    async fn register_keyvalue_store(
        &self,
        store: std::sync::Arc<dyn plexspaces_common::KeyValueStore>,
    ) {
        let mut keyvalue_store = self.keyvalue_store.write().await;
        *keyvalue_store = Some(store);
    }

    async fn register_process_group_registry(&self, registry: Arc<ProcessGroupRegistry>) {
        let mut pg_registry = self.process_group_registry.write().await;
        *pg_registry = Some(registry);
    }

    async fn register_outbound_http_client(
        &self,
        client: std::sync::Arc<dyn plexspaces_actor::OutboundHttpClient>,
    ) {
        ServiceLocatorImpl::register_outbound_http_client(self, client).await;
    }

    async fn unregister_outbound_http_client(&self) {
        ServiceLocatorImpl::unregister_outbound_http_client(self).await;
    }

    async fn register_actor_transport_client(
        &self,
        client: std::sync::Arc<dyn plexspaces_service_traits::ActorTransportClient>,
    ) {
        let mut g = self.actor_transport_client.write().await;
        *g = Some(client);
    }

    async fn register_node_transport_client(
        &self,
        client: std::sync::Arc<dyn plexspaces_service_traits::NodeTransportClient>,
    ) {
        let mut g = self.node_transport_client.write().await;
        *g = Some(client);
    }

    async fn register_ws_registry(
        &self,
        registry: std::sync::Arc<dyn plexspaces_actor::WsRegistryTrait>,
    ) {
        let mut g = self.ws_registry.write().await;
        *g = Some(registry);
    }

    async fn register_channel_repository(
        &self,
        repo: std::sync::Arc<dyn plexspaces_channel::ChannelRepository>,
    ) {
        ServiceLocatorImpl::register_channel_repository(self, repo).await;
    }
}
