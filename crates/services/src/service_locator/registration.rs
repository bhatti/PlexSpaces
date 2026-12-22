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

//! The registration side of [`ServiceLocatorImpl`] for services that have no logic of their
//! own: each method stores the service in its typed slot. Node startup and test setup call
//! these on the concrete locator; runtime code reads through the `ServiceLocator` trait.

use std::sync::Arc;

use plexspaces_actor::process_groups::ProcessGroupRegistry;
use plexspaces_tuplespace::TupleSpaceFactory;

use super::ServiceLocatorImpl;

impl ServiceLocatorImpl {
    /// Registers the tuple space factory.
    pub async fn register_tuplespace_factory(&self, factory: Arc<TupleSpaceFactory>) {
        *self.tuplespace_factory.write().await = Some(factory);
    }

    /// Registers the lock manager.
    pub async fn register_lock_manager(
        &self,
        service: Arc<dyn plexspaces_keyvalue::locks::LockManager + Send + Sync>,
    ) {
        *self.lock_manager.write().await = Some(service);
    }

    /// Registers the gRPC connection manager.
    pub async fn register_grpc_connection_manager(
        &self,
        manager: Arc<plexspaces_actor::GrpcConnectionManager>,
    ) {
        *self.grpc_connection_manager.write().await = Some(manager);
    }

    /// Registers the WASM runtime.
    pub async fn register_wasm_runtime(
        &self,
        runtime: Arc<dyn plexspaces_actor::WasmRuntimeTrait>,
    ) {
        *self.wasm_runtime.write().await = Some(runtime);
    }

    /// Registers the elastic pool service.
    pub async fn register_elastic_pool_service(
        &self,
        service: Arc<dyn plexspaces_service_traits::elastic_pool::ElasticPoolService>,
    ) {
        *self.elastic_pool_service.write().await = Some(service);
    }

    /// Registers the blob service.
    pub async fn register_blob_service(
        &self,
        service: Arc<dyn plexspaces_actor::BlobServiceTrait>,
    ) {
        *self.blob_service.write().await = Some(service);
    }

    /// Registers the secrets provider.
    pub async fn register_secrets_provider(
        &self,
        provider: Arc<dyn plexspaces_common::secrets::SecretsProvider>,
    ) {
        *self.secrets_provider.write().await = Some(provider);
    }

    /// Registers the service-link service the dashboard reads live links from.
    pub async fn register_service_link_service(
        &self,
        service: Arc<dyn plexspaces_service_traits::ServiceLinkAccess>,
    ) {
        *self.service_link_service.write().await = Some(service);
    }

    /// Registers the node registry.
    pub async fn register_node_registry(
        &self,
        registry: Arc<dyn plexspaces_actor::NodeRegistryTrait>,
    ) {
        *self.node_registry.write().await = Some(registry);
    }

    /// Registers the key-value store.
    pub async fn register_keyvalue_store(&self, store: Arc<dyn plexspaces_common::KeyValueStore>) {
        *self.keyvalue_store.write().await = Some(store);
    }

    /// Registers the process-group registry.
    pub async fn register_process_group_registry(&self, registry: Arc<ProcessGroupRegistry>) {
        *self.process_group_registry.write().await = Some(registry);
    }

    /// Registers the node's outbound clients.
    pub async fn register_clients_manager(&self, manager: Arc<plexspaces_actor::ClientsManager>) {
        *self.clients_manager.write().await = Some(manager);
    }

    /// Registers the WebSocket session registry.
    pub async fn register_ws_registry(&self, registry: Arc<dyn plexspaces_actor::WsRegistryTrait>) {
        *self.ws_registry.write().await = Some(registry);
    }
}
