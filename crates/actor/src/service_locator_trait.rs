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

//! The `ServiceLocator` trait: how actor code reaches node-wide services.
//!
//! Actors need many services (registry, key-value store, channels, tuple spaces, ...) that
//! are built by higher crates that depend on this one. To avoid a dependency cycle, this crate
//! only defines the trait. `plexspaces-services` implements it (`ServiceLocatorImpl`); the node
//! creates it, registers services at startup, and hands out `Arc<dyn ServiceLocator>`.
//! Runtime code only reads from the trait and never registers anything.
//!
//! The same file holds the small traits (`NodeRegistryTrait`, `WsRegistryTrait`, ...) that
//! follow the same rule: trait here, implementation in a higher crate.

use crate::ApplicationNode;
use async_trait::async_trait;
use std::sync::Arc;

use crate::actor_context::{ActorService, ChannelService, ObjectRegistry};
use crate::behavior_factory::BehaviorRegistry;
use crate::facet_service_wrapper::{FacetManagerServiceWrapper, FacetRegistryServiceWrapper};
use crate::grpc_connection_manager::GrpcConnectionManager;
use crate::process_groups::ProcessGroupRegistry;
use crate::ActorFactory;
use crate::RequestContext;
use crate::{ActorRegistry, VirtualActorManager};
use plexspaces_common::KeyValueStore;
use plexspaces_service_traits::ScopedPurge;
use plexspaces_tuplespace::TupleSpaceFactory;

/// Read-only access to node services.
///
/// Optional getters default to `None`, meaning "this service is not set up on this node", so an
/// implementation only overrides what it provides. Callers must handle `None`.
///
/// # Examples
///
/// ```ignore
/// // `locator: Arc<dyn ServiceLocator>` comes from the node or from `ActorContext`.
/// if let Some(registry) = locator.actor_registry().await {
///     // use the registry
/// }
/// ```
#[async_trait]
pub trait ServiceLocator: Send + Sync {
    /// Actor messaging service (local and remote delivery).
    async fn get_actor_service(&self) -> Option<Arc<dyn ActorService>> {
        None
    }

    /// The scoped-purge part of the journal, for cleanup that needs nothing else.
    async fn get_scoped_purge(&self) -> Option<Arc<dyn ScopedPurge>> {
        None
    }

    /// Key-value store.
    async fn get_keyvalue_store(&self) -> Option<Arc<dyn KeyValueStore>> {
        None
    }

    /// Distributed lock manager.
    async fn get_lock_manager(
        &self,
    ) -> Option<Arc<dyn plexspaces_keyvalue::locks::LockManager + Send + Sync>> {
        None
    }

    /// Factory for spawning and activating actors.
    async fn get_actor_factory(&self) -> Option<Arc<dyn ActorFactory>> {
        None
    }

    /// The node's concrete actor factory. Spawning an already built actor needs the concrete
    /// type, so the builder reaches the one spawn path through here.
    async fn actor_factory_impl(&self) -> Option<Arc<crate::ActorFactoryImpl>> {
        None
    }

    /// True once a node-level shutdown has been requested.
    fn is_shutdown_requested(&self) -> bool;

    /// `RequestContext` for system-started work such as node heartbeats.
    ///
    /// The context is the cross-tenant admin system scope
    /// ([`RequestContextExt::system_admin`](plexspaces_common::RequestContextExt::system_admin)).
    async fn request_context_for_system_operations(&self) -> RequestContext;

    /// Same as [`request_context_for_system_operations`](Self::request_context_for_system_operations)
    /// but with an explicit namespace.
    async fn request_context_for_system_operations_with_namespace(
        &self,
        namespace: String,
    ) -> RequestContext;

    /// Registry that finds actors by id.
    async fn actor_registry(&self) -> Option<Arc<ActorRegistry>> {
        None
    }

    /// Manager for virtual actors (activated on demand).
    async fn virtual_actor_manager(&self) -> Option<Arc<VirtualActorManager>> {
        None
    }

    /// Channel (queue / pub-sub) service.
    async fn get_channel_service(&self) -> Option<Arc<dyn ChannelService>> {
        None
    }

    /// The node's typed event bus (one per node, over its `ChannelService`). Always present.
    fn event_bus(&self) -> Arc<plexspaces_common::event_bus::EventBus>;

    /// Factory that hands out tuple spaces per tenant and namespace.
    async fn get_tuplespace_factory(&self) -> Option<Arc<TupleSpaceFactory>> {
        None
    }

    /// Registry of named objects (services, actors) for discovery.
    async fn get_object_registry(&self) -> Option<Arc<dyn ObjectRegistry>> {
        None
    }

    /// Facet manager service.
    async fn get_facet_manager(&self) -> Option<Arc<FacetManagerServiceWrapper>> {
        None
    }

    /// Facet registry service.
    async fn get_facet_registry(&self) -> Option<Arc<FacetRegistryServiceWrapper>> {
        None
    }

    /// Creates the default services, using `release_config` when given. A required service that
    /// cannot be created is an error, never an exit of the process.
    async fn initialize_services(
        &self,
        release_config: Option<plexspaces_proto::node::v1::ReleaseSpec>,
    ) -> Result<(), crate::ServiceInitError>;

    /// This node's configuration.
    async fn get_node_config(&self) -> Option<plexspaces_proto::node::v1::NodeConfig> {
        None
    }

    /// Runtime configuration (outbox, tasks, secrets, ...).
    async fn get_runtime_config(&self) -> Option<plexspaces_proto::node::v1::RuntimeConfig> {
        None
    }

    /// True when authentication is turned off for this node.
    async fn is_auth_disabled(&self) -> bool;

    /// Asks the node to shut down.
    fn request_shutdown(&self);

    /// Manager for deployed applications.
    async fn application_manager(&self) -> Option<Arc<dyn ApplicationManager>> {
        None
    }

    /// Registry of behavior factories by actor type.
    async fn get_behavior_registry(&self) -> Option<Arc<BehaviorRegistry>> {
        None
    }

    /// Shared gRPC channels to other nodes.
    async fn get_grpc_connection_manager(&self) -> Option<Arc<GrpcConnectionManager>> {
        None
    }

    /// The node's outbound clients (peer gRPC channels, transport clients, HTTP client).
    async fn get_clients_manager(&self) -> Option<Arc<crate::ClientsManager>> {
        None
    }

    /// WASM runtime.
    async fn get_wasm_runtime(&self) -> Option<std::sync::Arc<dyn WasmRuntimeTrait>> {
        None
    }

    /// The node outbox, or `None` when `runtime.outbox` is not enabled.
    async fn get_outbox_service(
        &self,
    ) -> Option<std::sync::Arc<dyn plexspaces_common::outbox_service::OutboxService>> {
        None
    }

    /// The background task service, or `None` when `runtime.tasks` configures no queues.
    async fn get_task_service(
        &self,
    ) -> Option<std::sync::Arc<dyn plexspaces_common::task_service::BackgroundTaskService>> {
        None
    }

    /// Elastic pool service.
    async fn get_elastic_pool_service(
        &self,
    ) -> Option<std::sync::Arc<dyn plexspaces_service_traits::elastic_pool::ElasticPoolService>>
    {
        None
    }

    /// Blob storage service.
    async fn get_blob_service(&self) -> Option<std::sync::Arc<dyn BlobServiceTrait>> {
        None
    }

    /// The node's secrets provider (already behind the allow-list), if `runtime.secrets` is
    /// configured.
    async fn get_secrets_provider(
        &self,
    ) -> Option<std::sync::Arc<dyn plexspaces_common::secrets::SecretsProvider>> {
        None
    }

    /// Live catalog of service links.
    async fn get_service_link_service(
        &self,
    ) -> Option<std::sync::Arc<dyn plexspaces_service_traits::ServiceLinkAccess>> {
        None
    }

    /// Cluster node registry.
    async fn get_node_registry(&self) -> Option<std::sync::Arc<dyn NodeRegistryTrait>> {
        None
    }

    /// WebSocket session registry (filled in by `Node::start()`).
    async fn get_ws_registry(&self) -> Option<std::sync::Arc<dyn WsRegistryTrait>> {
        None
    }

    /// Process group registry behind the join / leave / broadcast host functions.
    async fn get_process_group_registry(&self) -> Option<Arc<ProcessGroupRegistry>> {
        None
    }

    /// Runtime switch deciding whether spans are created for a given actor.
    ///
    /// `None` (default) means no tracing control is registered, so actor tracing stays off.
    async fn get_tracing_gate(&self) -> Option<std::sync::Arc<dyn crate::TracingGate>> {
        None
    }
}

/// WASM runtime trait, defined in the service-traits crate.
pub use plexspaces_service_traits::wasm_runtime::WasmRuntimeTrait;

/// Lifecycle and introspection interface for deployed WASM applications.
///
/// Application names are unique per tenant, so every method that names an application takes the
/// caller's `RequestContext` and only sees the applications of its tenant: another tenant's
/// application reads as absent.
#[async_trait]
pub trait ApplicationManager: Send + Sync {
    /// Get the current state of a named application of the caller's tenant.
    async fn get_state(
        &self,
        ctx: &RequestContext,
        name: &str,
    ) -> Option<plexspaces_proto::v1::application::ApplicationState>;
    /// List the names of the applications deployed by the caller's tenant.
    async fn list_applications(&self, ctx: &RequestContext) -> Vec<String>;
    /// Returns true if the node has been asked to shut down.
    async fn is_shutdown_requested(&self) -> bool;
    /// Get detailed ApplicationInfo for a named application of the caller's tenant.
    async fn get_application_info(
        &self,
        ctx: &RequestContext,
        name: &str,
    ) -> Option<plexspaces_proto::application::v1::ApplicationInfo>;
    /// Get runtime metrics for a named application of the caller's tenant.
    async fn get_application_metrics(
        &self,
        ctx: &RequestContext,
        name: &str,
    ) -> Option<plexspaces_proto::application::v1::ApplicationMetrics>;
    /// Merge (accumulate) metrics for a named application of the caller's tenant.
    async fn merge_application_metrics(
        &self,
        ctx: &RequestContext,
        name: &str,
        metrics: plexspaces_proto::application::v1::ApplicationMetrics,
    ) -> Result<(), String>;
    /// Get the node execution context associated with this manager.
    async fn get_node_context(&self) -> Option<std::sync::Arc<dyn ApplicationNode>>;
}

pub use plexspaces_service_traits::blob_service::BlobServiceTrait;

/// Cluster membership and gossip protocol interface for node discovery and heartbeats.
#[async_trait]
pub trait NodeRegistryTrait: Send + Sync {
    /// Look up a node registration by node ID.
    async fn lookup_node(
        &self,
        ctx: &RequestContext,
        node_id: &str,
    ) -> Result<
        Option<plexspaces_proto::node::v1::NodeRegistration>,
        Box<dyn std::error::Error + Send + Sync>,
    >;
    /// Register a node with the cluster.
    async fn register_node(
        &self,
        ctx: &RequestContext,
        registration: plexspaces_proto::node::v1::NodeRegistration,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>>;
    /// Remove a node from the cluster registry.
    async fn unregister_node(
        &self,
        ctx: &RequestContext,
        node_id: &str,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>>;
    /// List registered nodes, optionally filtered by cluster, with pagination.
    async fn list_nodes(
        &self,
        ctx: &RequestContext,
        cluster: Option<&str>,
        page_size: u32,
        page_token: &str,
    ) -> Result<
        (Vec<plexspaces_proto::node::v1::NodeRegistration>, String),
        Box<dyn std::error::Error + Send + Sync>,
    >;
    /// Send a liveness heartbeat for a node with optional capacity update.
    async fn send_heartbeat(
        &self,
        ctx: &RequestContext,
        node_id: &str,
        capacity: Option<plexspaces_proto::node::v1::NodeCapacity>,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>>;
    /// Trigger a reconciliation ping to seed nodes.
    async fn kickoff_seed_reconcile_ping(
        &self,
        node_id: String,
        node_address: String,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>>;
    /// Start the gossip protocol loop.
    fn start_gossip_protocol(&self);
    /// Stops the gossip protocol loop and waits (bounded) until its task has ended, so nothing
    /// it was doing touches the registry once this returns.
    async fn stop_gossip_protocol(&self);
    /// Returns true if gossip is currently running.
    fn is_gossip_running(&self) -> bool;
    /// Returns (total_entries, active_entries, oldest_entry_age) for the node cache.
    async fn cache_stats(&self) -> (usize, usize, std::time::Duration);
}

/// Every node `registry` lists for `ctx` (of one cluster, or of all when `cluster` is `None`),
/// read page by page to the end.
///
/// Decision: the one "list all nodes" reader, next to the trait every caller (services,
/// dashboard, application) already reaches. A single page of [`plexspaces_common::MAX_PAGE_SIZE`]
/// would drop the rest of a large cluster without a sign. Rejected: a copy per crate.
///
/// A registry whose next token does not advance, or that returns more than `MAX_NODE_PAGES`
/// pages, is an error: a broken registry must not hold the caller in an endless read.
pub async fn list_all_nodes(
    registry: &dyn NodeRegistryTrait,
    ctx: &RequestContext,
    cluster: Option<&str>,
) -> Result<
    Vec<plexspaces_proto::node::v1::NodeRegistration>,
    Box<dyn std::error::Error + Send + Sync>,
> {
    list_all_nodes_paged(
        registry,
        ctx,
        cluster,
        plexspaces_common::MAX_PAGE_SIZE as u32,
    )
    .await
}

/// [`list_all_nodes`] with the caller's page size (for callers that expose it, like the SDKs).
pub async fn list_all_nodes_paged(
    registry: &dyn NodeRegistryTrait,
    ctx: &RequestContext,
    cluster: Option<&str>,
    page_size: u32,
) -> Result<
    Vec<plexspaces_proto::node::v1::NodeRegistration>,
    Box<dyn std::error::Error + Send + Sync>,
> {
    let mut all = Vec::new();
    let mut page_token = String::new();
    for _ in 0..MAX_NODE_PAGES {
        let (page, next_page_token) = registry
            .list_nodes(ctx, cluster, page_size, &page_token)
            .await?;
        all.extend(page);
        if next_page_token.is_empty() {
            return Ok(all);
        }
        if next_page_token == page_token {
            return Err(
                format!("node listing did not advance past page token '{page_token}'").into(),
            );
        }
        page_token = next_page_token;
    }
    Err(format!("node listing exceeded {MAX_NODE_PAGES} pages").into())
}

/// Most pages [`list_all_nodes`] reads (1,000,000 nodes at the maximum page size).
const MAX_NODE_PAGES: usize = 1000;

/// Whether `target` reads like a node address (a scheme, a host:port, or `localhost`) rather
/// than a node id.
pub fn looks_like_node_address(target: &str) -> bool {
    let trimmed = target.trim();
    trimmed.starts_with("http://")
        || trimmed.starts_with("https://")
        || trimmed.contains(':')
        || trimmed == "localhost"
}

/// The registration `target` names, by node id or by address. Addresses match by canonical key
/// (the scheme is ignored and loopback aliases are equal, see
/// [`plexspaces_common::canonical_node_address_key`]).
pub fn matching_node_registration<'a>(
    target: &str,
    registrations: &'a [plexspaces_proto::node::v1::NodeRegistration],
) -> Option<&'a plexspaces_proto::node::v1::NodeRegistration> {
    let target_key = plexspaces_common::canonical_node_address_key(target);
    registrations.iter().find(|registration| {
        registration.node_id == target
            || plexspaces_common::canonical_node_address_key(&registration.node_address)
                == target_key
    })
}

/// Read access to WebSocket sessions. The implementation (`WsRegistry`) lives in the node crate;
/// the trait is here so other crates can use it without a dependency cycle.
#[async_trait]
pub trait WsRegistryTrait: Send + Sync {
    /// Node ids of active thin-node sessions.
    async fn list_thin_nodes(&self) -> Vec<String>;
    /// Node ids of all active sessions, whatever their role.
    async fn list_all_nodes(&self) -> Vec<String>;
    /// True if a session for `node_id` is open.
    async fn is_connected(&self, node_id: &str) -> bool;
    /// Number of active sessions.
    async fn session_count(&self) -> usize;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::RequestContextExt;
    use plexspaces_proto::node::v1::{NodeCapacity, NodeRegistration};
    use std::sync::Mutex;

    type Failure = Box<dyn std::error::Error + Send + Sync>;

    /// A registry whose pages are scripted: call `n` returns `pages[n]` as (rows, next token).
    struct ScriptedRegistry {
        pages: Vec<(usize, String)>,
        calls: Mutex<usize>,
        page_sizes: Mutex<Vec<u32>>,
    }

    impl ScriptedRegistry {
        fn new(pages: Vec<(usize, String)>) -> Self {
            Self {
                pages,
                calls: Mutex::new(0),
                page_sizes: Mutex::new(Vec::new()),
            }
        }

        fn page_sizes(&self) -> Vec<u32> {
            self.page_sizes.lock().unwrap().clone()
        }

        fn calls(&self) -> usize {
            *self.calls.lock().unwrap()
        }
    }

    #[async_trait]
    impl NodeRegistryTrait for ScriptedRegistry {
        async fn lookup_node(
            &self,
            _: &RequestContext,
            _: &str,
        ) -> Result<Option<NodeRegistration>, Failure> {
            Ok(None)
        }
        async fn register_node(
            &self,
            _: &RequestContext,
            _: NodeRegistration,
        ) -> Result<(), Failure> {
            Ok(())
        }
        async fn unregister_node(&self, _: &RequestContext, _: &str) -> Result<(), Failure> {
            Ok(())
        }
        async fn list_nodes(
            &self,
            _: &RequestContext,
            _: Option<&str>,
            page_size: u32,
            _: &str,
        ) -> Result<(Vec<NodeRegistration>, String), Failure> {
            self.page_sizes.lock().unwrap().push(page_size);
            let mut calls = self.calls.lock().unwrap();
            let (rows, next) = self.pages[(*calls).min(self.pages.len() - 1)].clone();
            *calls += 1;
            Ok((vec![NodeRegistration::default(); rows], next))
        }
        async fn send_heartbeat(
            &self,
            _: &RequestContext,
            _: &str,
            _: Option<NodeCapacity>,
        ) -> Result<(), Failure> {
            Ok(())
        }
        async fn kickoff_seed_reconcile_ping(&self, _: String, _: String) -> Result<(), Failure> {
            Ok(())
        }
        fn start_gossip_protocol(&self) {}
        async fn stop_gossip_protocol(&self) {}
        fn is_gossip_running(&self) -> bool {
            false
        }
        async fn cache_stats(&self) -> (usize, usize, std::time::Duration) {
            (0, 0, std::time::Duration::ZERO)
        }
    }

    fn ctx() -> RequestContext {
        RequestContext::new_without_auth("tenant".to_string(), "ns".to_string())
    }

    #[tokio::test]
    async fn the_callers_page_size_is_asked_for_on_every_page() {
        let registry = ScriptedRegistry::new(vec![(2, "p2".into()), (1, String::new())]);

        let all = list_all_nodes_paged(&registry, &ctx(), None, 7)
            .await
            .unwrap();

        assert_eq!(all.len(), 3);
        assert_eq!(registry.page_sizes(), [7, 7]);
    }

    #[tokio::test]
    async fn every_page_is_read_to_the_end() {
        let registry =
            ScriptedRegistry::new(vec![(2, "p2".into()), (3, "p3".into()), (1, String::new())]);
        let all = list_all_nodes(&registry, &ctx(), None).await.unwrap();
        assert_eq!(all.len(), 6);
        assert_eq!(registry.calls(), 3);
    }

    #[tokio::test]
    async fn a_token_that_does_not_advance_is_an_error() {
        let registry = ScriptedRegistry::new(vec![(1, "same".into())]);
        let error = list_all_nodes(&registry, &ctx(), None).await.unwrap_err();
        assert!(error.to_string().contains("did not advance"), "{error}");
        assert_eq!(registry.calls(), 2, "stops at the repeated token");
    }

    #[tokio::test]
    async fn the_page_count_is_capped() {
        let tokens: Vec<(usize, String)> =
            (0..=MAX_NODE_PAGES).map(|n| (0, format!("t{n}"))).collect();
        let registry = ScriptedRegistry::new(tokens);
        let error = list_all_nodes(&registry, &ctx(), None).await.unwrap_err();
        assert!(error.to_string().contains("exceeded"), "{error}");
        assert_eq!(registry.calls(), MAX_NODE_PAGES);
    }
}
