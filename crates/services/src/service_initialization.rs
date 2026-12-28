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

//! Service initialization for [`ServiceLocatorImpl`].
//!
//! Builds and registers every service a node needs (storage backends, journaling,
//! actor registry/factory/service, facet registry, tuplespace, gRPC connection manager,
//! metrics) from a `ReleaseSpec`. Split out of `service_locator.rs` so each initialization
//! step is a small named function.
//!
//! ## Configuration
//! All configuration comes from `ReleaseSpec.runtime`, which has already been resolved by
//! `config_manager::initialize()` with env overrides applied. Only the mTLS certificate
//! paths and `PLEXSPACES_MAX_VIRTUAL_POOL` are read from the environment here.
//!
//! ## Backend selection
//! - URL contains `:memory:` -> SQLite in-memory backend
//! - Otherwise -> SQLite file-based
//!
//! ## Failure model
//! Failing to create a required backing service is a [`ServiceInitError`]; the caller decides
//! whether that ends the process.
//!
//! ## Ordering
//! Steps run in a fixed order: the facet registry is built after the journal storage,
//! key-value store, actor factory and actor service because its factories receive those
//! services directly. The node's single `ReminderService` is started last, after every service
//! it delivers through is registered, and is stopped by the node's shutdown sequence through
//! `ServiceLocatorImpl::shutdown_reminder_service`. Its wake handle is created up front because
//! the reminder facet factory, built earlier, needs it.

use std::collections::HashMap;
use std::fmt::Display;
use std::sync::Arc;
use tokio::sync::Notify;

use plexspaces_actor::actor_factory_impl::ActorFactoryImpl;
use plexspaces_actor::facet_factories::{
    BlobStorageFacetFactory, EventEmitterFacetFactory, HttpClientFacetFactory,
    KeyValueFacetFactory, LocatorOutboundHttpClient, LockFacetFactory, LoggingFacetFactory,
    MetricsFacetFactory, ProcessGroupFacetFactory, RegistryFacetFactory, SecretsFacetFactory,
    StatelessWorkerFacetFactory, StreamingFacetFactory, TransactionFacetFactory,
};
use plexspaces_actor::facet_service_wrapper::{
    FacetManagerServiceWrapper, FacetRegistryServiceWrapper,
};
use plexspaces_actor::object_registry::ObjectRegistryImpl;
use plexspaces_actor::process_groups::ProcessGroupRegistry;
use plexspaces_actor::{
    ActorFactory, ActorRegistry, ClientsManager, GrpcConnectionManager, ObjectRegistry,
    ServiceLocator, VirtualActorManager,
};
use plexspaces_common::KeyValueStore;
use plexspaces_common::RequestContextExt;
use plexspaces_facet::FacetRegistry;
use plexspaces_journaling::{
    create_journal_storage_from_shared_db, DurabilityFacetFactory, ExecutionTraceFacetFactory,
    JournalStorage, ReminderFacetFactory, ReminderService, SchemaValidationFacetFactory,
    TimerFacetFactory, VirtualActorFacetFactory,
};
use plexspaces_keyvalue::locks::LockManager;
use plexspaces_proto::node::v1::{NodeConfig, ReleaseSpec, RuntimeConfig};
use plexspaces_proto::storage::v1::SharedDbConfig;

use crate::actor_service::ActorServiceImpl;
use crate::node_registry::NodeRegistry;
use crate::process_group_service::ProcessGroupServiceImpl;
use crate::service_locator::ServiceLocatorImpl;
use plexspaces_actor::ServiceInitError;

/// Node and runtime configuration resolved from the optional `ReleaseSpec`.
struct ResolvedConfig {
    node: NodeConfig,
    runtime: RuntimeConfig,
}

/// Storage-backed services created from `RuntimeConfig.db`.
struct Stores {
    kv_store: Arc<dyn KeyValueStore>,
    lock_manager: Arc<dyn LockManager>,
    object_registry: Arc<ObjectRegistryImpl>,
    object_registry_trait: Arc<dyn ObjectRegistry>,
    journal_storage: Arc<dyn JournalStorage + Send + Sync>,
}

/// Actor-layer services shared by the later initialization steps.
struct ActorServices {
    actor_registry: Arc<ActorRegistry>,
    factory: Arc<dyn ActorFactory>,
    actor_service: Arc<ActorServiceImpl>,
    process_groups: Arc<ProcessGroupServiceImpl>,
}

/// The result of one initialization step.
type InitResult<T> = Result<T, ServiceInitError>;

/// `context: error`, the text of every [`ServiceInitError`] built here.
fn failure<E: Display>(context: &str, error: E) -> String {
    format!("{context}: {error}")
}

fn default_node_config(node_id: String) -> NodeConfig {
    NodeConfig {
        id: node_id,
        listen_addr: "127.0.0.1:0".to_string(),
        cluster_seed_nodes: vec![],
        cluster_name: String::new(),
        grpc_connection_pool_size: 2,
        max_connections: 100,
        heartbeat_interval_ms: 5000,
        clustering_enabled: true,
        metadata: HashMap::new(),
        node_registry: None,
        grpc_address: String::new(),
        blob_http_port: 0,
        max_thin_sessions_per_tenant: 0,
        max_thin_sessions: 0,
        actor_quota: None,
        supervision_limits: None,
        scheduling_limits: None,
    }
}

fn default_runtime_config() -> RuntimeConfig {
    let mut spec = ReleaseSpec::default();
    plexspaces_common::config_manager::initialize(&mut spec);
    spec.runtime.unwrap_or_else(|| RuntimeConfig {
        db: Some(SharedDbConfig {
            connection_string: plexspaces_common::config_manager::default_shared_db_url(
                &plexspaces_common::config_manager::get_default_base_dir(),
            ),
            auto_migrate: true,
            ..Default::default()
        }),
        ..Default::default()
    })
}

/// Resolves node and runtime config, defaulting the node id to `test-node`.
fn resolve_config(release_config: Option<ReleaseSpec>) -> ResolvedConfig {
    let mut node = release_config
        .as_ref()
        .and_then(|release| release.node.clone())
        .unwrap_or_else(|| default_node_config("test-node".to_string()));
    if node.id.is_empty() {
        node.id = "test-node".to_string();
    }
    let runtime = release_config
        .as_ref()
        .and_then(|r| r.runtime.clone())
        .unwrap_or_else(default_runtime_config);
    ResolvedConfig { node, runtime }
}

/// Runs database migrations for file-based databases when `auto_migrate` is set, inside
/// `shared_db.schema` when one is configured.
async fn run_migrations(shared_db: &SharedDbConfig) -> InitResult<()> {
    if shared_db.auto_migrate && !shared_db.connection_string.contains(":memory:") {
        let migrated = if shared_db.schema.is_empty() {
            plexspaces_db::run_migrations(&shared_db.connection_string).await
        } else {
            plexspaces_db::run_migrations_in_schema(
                &shared_db.connection_string,
                &shared_db.schema,
            )
            .await
            .map(|_| ())
        };
        migrated.map_err(|e| {
            ServiceInitError::MigrationFailed(failure(
                &format!(
                    "'{}'",
                    plexspaces_common::config_manager::mask_db_url(&shared_db.connection_string)
                ),
                e,
            ))
        })?;
    }
    Ok(())
}

/// `db` with its connection string scoped to `db.schema`: the one definition of where stores
/// open their pools, shared by service initialization and the node's own pools.
///
/// # Errors
/// [`ServiceInitError::ConfigInvalid`] when the schema is invalid or the database is not
/// PostgreSQL.
pub fn scoped_shared_db(db: &SharedDbConfig) -> InitResult<SharedDbConfig> {
    let mut scoped = db.clone();
    scope_to_schema(&mut scoped)?;
    Ok(scoped)
}

/// Points the database connection string at `db.schema` so every store that opens a pool from
/// it lands in that schema. A no-op without a schema.
fn scope_to_schema(db: &mut SharedDbConfig) -> InitResult<()> {
    if db.schema.is_empty() {
        return Ok(());
    }
    db.connection_string =
        plexspaces_db::connection_string_in_schema(&db.connection_string, &db.schema)
            .map_err(|e| ServiceInitError::ConfigInvalid(failure("RuntimeConfig.db.schema", e)))?;
    Ok(())
}

/// Creates the key-value store, lock manager, object registry, process groups and journal
/// storage, and registers the ones that live in typed locator fields.
async fn init_stores(
    locator: &Arc<ServiceLocatorImpl>,
    runtime: &RuntimeConfig,
    shared_db: &SharedDbConfig,
    node_id: &str,
) -> InitResult<Stores> {
    let init = locator.as_ref();

    let kv_store = plexspaces_keyvalue::create_keyvalue_store_from_runtime(runtime)
        .await
        .map_err(|e| {
            ServiceInitError::StoreInitFailed(failure(
                "KeyValue store from RuntimeConfig.db",
                e,
            ))
        })?;

    // The repository owns the locator's clock; the registry reads time through it.
    let repo = plexspaces_actor::object_registry::create_repository_from_shared_db(
        shared_db,
        locator.clock(),
    )
    .await
    .map_err(|e| {
        ServiceInitError::StoreInitFailed(failure("Object Registry from RuntimeConfig.db", e))
    })?;
    let object_registry = Arc::new(ObjectRegistryImpl::new(repo));
    let object_registry_trait: Arc<dyn ObjectRegistry> = object_registry.clone();

    let process_group_registry = Arc::new(ProcessGroupRegistry::new(
        node_id.to_string(),
        kv_store.clone(),
    ));

    let lock_manager: Arc<dyn LockManager> =
        plexspaces_keyvalue::locks::create_lock_manager_from_runtime(runtime)
            .await
            .map_err(|e| {
                ServiceInitError::StoreInitFailed(failure("LockManager from RuntimeConfig", e))
            })?;
    init.register_lock_manager(lock_manager.clone()).await;
    init.register_keyvalue_store(kv_store.clone()).await;
    init.register_process_group_registry(process_group_registry.clone())
        .await;

    let journal_storage = create_journal_storage_from_shared_db(shared_db)
        .await
        .map_err(|e| {
            ServiceInitError::StoreInitFailed(failure(
                &format!(
                    "journal storage from RuntimeConfig.db '{}' \
                     (journal storage is required for durability facets)",
                    plexspaces_common::config_manager::mask_db_url(&shared_db.connection_string)
                ),
                e,
            ))
        })?;
    init.register_journal_storage(journal_storage.clone()).await;
    tracing::trace!("JournalStorage registered for durability facets");

    Ok(Stores {
        kv_store,
        lock_manager,
        object_registry,
        object_registry_trait,
        journal_storage,
    })
}

/// Creates the tenant-isolated durable mailbox channel repository (optional).
async fn init_channel_repository(
    shared_db: &SharedDbConfig,
) -> Option<Arc<dyn plexspaces_channel::ChannelRepository>> {
    match plexspaces_channel::create_channel_repository_from_shared_db(shared_db).await {
        Ok(repo) => {
            tracing::trace!("ChannelRepository created for durable mailboxes");
            Some(repo)
        }
        Err(e) => {
            tracing::warn!(
                "ChannelRepository unavailable (mailbox persistence disabled): {}",
                e
            );
            None
        }
    }
}

/// The actor caps of the release config. A zero cap is refused: starting with the protection
/// silently off (or a cap nobody meant) is worse than not starting.
fn actor_quota_limits(
    actor_quota: Option<&plexspaces_proto::node::v1::ActorQuota>,
) -> InitResult<plexspaces_actor::ActorQuotaLimits> {
    plexspaces_actor::ActorQuotaLimits::from_config(actor_quota)
        .map_err(|e| ServiceInitError::ConfigInvalid(failure("NodeConfig.actor_quota", e)))
}

/// Creates the actor registry and virtual actor manager and registers them, together with
/// the object registry and process group registry, in the generic service map.
async fn init_actor_registry(
    locator: &Arc<ServiceLocatorImpl>,
    stores: &Stores,
    node_id: &str,
    metrics_service: Arc<crate::metrics_service::MetricsServiceImpl>,
    actor_quota: Option<&plexspaces_proto::node::v1::ActorQuota>,
    delivery_policy: Option<&plexspaces_proto::outbox::v1::DeliveryPolicy>,
) -> InitResult<Arc<ActorRegistry>> {
    let limits = actor_quota_limits(actor_quota)?;
    let actor_registry = Arc::new(
        ActorRegistry::new(
            node_id.to_string(),
            stores.object_registry_trait.clone(),
            metrics_service,
        )
        .with_actor_quota(limits)
        .with_delivery_policy(delivery_policy.cloned().unwrap_or_default()),
    );
    let virtual_actor_manager = Arc::new(VirtualActorManager::new(
        actor_registry.clone(),
        locator.clock(),
    ));
    let facet_manager = actor_registry.facet_manager().clone();
    actor_registry
        .set_virtual_actor_manager(virtual_actor_manager.clone())
        .await;
    let facet_manager_wrapper = Arc::new(FacetManagerServiceWrapper::new(facet_manager));

    locator
        .register_object_registry(stores.object_registry_trait.clone())
        .await;
    locator
        .register_actor_registry(actor_registry.clone())
        .await;
    locator
        .register_virtual_actor_manager(virtual_actor_manager)
        .await;
    locator.register_facet_manager(facet_manager_wrapper).await;
    Ok(actor_registry)
}

/// Creates and registers the node registry (node discovery and SWIM protocol).
///
/// The locator is passed so SWIM gossip can make gRPC calls without a post-construction setter.
async fn init_node_registry(
    locator: &Arc<ServiceLocatorImpl>,
    stores: &Stores,
    node_config: &NodeConfig,
) {
    let locator_trait: Arc<dyn ServiceLocator> = locator.clone();
    let node_registry = Arc::new(NodeRegistry::from_config(
        stores.object_registry.clone(),
        node_config,
        Some(locator_trait),
        locator.clock(),
    ));
    node_registry.swim().set_reachability(
        plexspaces_common::reachability::ReachabilitySink::spawn(locator.event_bus()),
    );
    locator.register_node_registry(node_registry).await;
    tracing::info!("NodeRegistry initialized for node discovery and SWIM protocol");
}

/// Creates the actor factory and actor service and wires them into the actor registry.
async fn init_actor_services(
    locator: &Arc<ServiceLocatorImpl>,
    actor_registry: Arc<ActorRegistry>,
    node_id: &str,
    node_config: &NodeConfig,
    channel_repository: Option<Arc<dyn plexspaces_channel::ChannelRepository>>,
    metrics_service: Arc<crate::metrics_service::MetricsServiceImpl>,
) -> ActorServices {
    let locator_trait: Arc<dyn ServiceLocator> = locator.clone();
    let actor_factory_impl = ActorFactoryImpl::new_arc(locator_trait, channel_repository).await;
    locator
        .register_actor_factory_impl(actor_factory_impl.clone())
        .await;
    let factory: Arc<dyn ActorFactory> = actor_factory_impl;
    locator.register_actor_factory(factory.clone()).await;
    // Lets local ask/tell activate virtual actors and create temporary senders.
    actor_registry.set_actor_factory(factory.clone()).await;

    let actor_service = Arc::new(ActorServiceImpl::new(locator.clone(), node_id.to_string()));
    // `ActorRegistry::tell` routes remote IDs through the embedded `ActorService`, forwarding
    // the caller `RequestContext` on gRPC metadata. Wiring the same instance used by the
    // locator makes registry-initiated delivery work without `Node::start()`.
    actor_registry
        .set_actor_service(actor_service.clone())
        .await;
    locator.register_actor_service(actor_service.clone()).await;
    tracing::trace!(node_id = %node_id, "ActorServiceImpl registered for message routing");

    // Created here, not by the node, because the process-group facet factory needs it when the
    // facet registry is built; the node's gRPC layer fetches the same instance from the locator.
    let process_groups = Arc::new(ProcessGroupServiceImpl::new(
        locator.clone(),
        node_id.to_string(),
        plexspaces_common::advertised_grpc_address(node_config),
        metrics_service,
    ));
    locator
        .register_process_group_service(process_groups.clone())
        .await;

    ActorServices {
        actor_registry,
        factory,
        actor_service,
        process_groups,
    }
}

/// Registers the facet factories that do not depend on journaling. Each receives the one
/// service its facet needs; `auth_enabled` is fixed for the node's lifetime by its security
/// config.
fn register_core_facet_factories(
    registry: &mut FacetRegistry,
    locator: &Arc<ServiceLocatorImpl>,
    stores: &Stores,
    actors: &ActorServices,
    auth_enabled: bool,
) {
    registry.register(
        "locks".into(),
        Arc::new(LockFacetFactory::new(stores.lock_manager.clone())),
    );
    registry.register(
        "registry".into(),
        Arc::new(RegistryFacetFactory::new(
            stores.object_registry_trait.clone(),
            auth_enabled,
        )),
    );
    registry.register(
        "process_group".into(),
        Arc::new(ProcessGroupFacetFactory::new(actors.process_groups.clone())),
    );
    registry.register("keyvalue".into(), Arc::new(KeyValueFacetFactory));
    registry.register(
        "http_client".into(),
        Arc::new(HttpClientFacetFactory::new(Arc::new(
            LocatorOutboundHttpClient::new(
                locator.clone() as Arc<dyn plexspaces_actor::ServiceLocator>
            ),
        ))),
    );
    registry.register(
        "blob_storage".into(),
        Arc::new(BlobStorageFacetFactory::new(
            locator.clone() as Arc<dyn plexspaces_actor::ServiceLocator>
        )),
    );
    registry.register(
        "secrets".into(),
        Arc::new(SecretsFacetFactory::new(
            locator.clone() as Arc<dyn plexspaces_actor::ServiceLocator>
        )),
    );
    registry.register(
        "transaction".into(),
        Arc::new(TransactionFacetFactory::new(
            locator.clone() as Arc<dyn plexspaces_actor::ServiceLocator>
        )),
    );
    registry.register(
        "streaming".into(),
        Arc::new(StreamingFacetFactory::new(
            locator.clone() as Arc<dyn plexspaces_actor::ServiceLocator>
        )),
    );
    registry.register(
        "stateless_worker".into(),
        Arc::new(StatelessWorkerFacetFactory::new(
            locator.clone() as Arc<dyn plexspaces_actor::ServiceLocator>
        )),
    );
    registry.register(
        "event_emitter".into(),
        Arc::new(EventEmitterFacetFactory::new(
            locator.clone() as Arc<dyn plexspaces_actor::ServiceLocator>
        )),
    );
    registry.register("logging".into(), Arc::new(LoggingFacetFactory));
    registry.register("metrics".into(), Arc::new(MetricsFacetFactory));
}

/// Starts the node's one reminder dispatcher and registers it in the locator so the node's
/// shutdown sequence stops it. Reminders are owned by the node, not by the facets that
/// register them. Runs last, once everything the dispatcher delivers through exists.
async fn init_reminder_service(
    locator: &Arc<ServiceLocatorImpl>,
    stores: &Stores,
    actors: &ActorServices,
    wake: Arc<Notify>,
) -> InitResult<()> {
    let service = ReminderService::start(
        stores.journal_storage.clone(),
        actors.actor_service.clone(),
        actors.actor_registry.clone(),
        actors.factory.clone(),
        wake,
    );
    if let Err(e) = locator.register_reminder_service(service.clone()).await {
        service.shutdown().await;
        return Err(ServiceInitError::StoreInitFailed(failure(
            "registering the reminder service",
            e,
        )));
    }
    tracing::trace!("ReminderService started");
    Ok(())
}

/// Registers the journaling-related facet factories (kept apart from the core factories to
/// avoid circular crate dependencies).
fn register_journaling_facet_factories(
    registry: &mut FacetRegistry,
    stores: &Stores,
    actors: &ActorServices,
    reminder_wake: Arc<Notify>,
) {
    registry.register("virtual_actor".into(), Arc::new(VirtualActorFacetFactory));
    registry.register(
        plexspaces_facet::RBAC_FACET_TYPE.into(),
        Arc::new(plexspaces_facet::RbacFacetFactory),
    );
    registry.register(
        "durability".into(),
        Arc::new(DurabilityFacetFactory::new(stores.journal_storage.clone())),
    );
    registry.register(
        "timer".into(),
        Arc::new(TimerFacetFactory::new(actors.actor_service.clone())),
    );
    registry.register(
        "reminder".into(),
        Arc::new(ReminderFacetFactory::new(
            stores.journal_storage.clone(),
            reminder_wake,
        )),
    );
    registry.register(
        "schema_validation".into(),
        Arc::new(SchemaValidationFacetFactory),
    );
    registry.register(
        "execution_trace".into(),
        Arc::new(ExecutionTraceFacetFactory::new(stores.kv_store.clone())),
    );
}

/// Builds the facet registry with all default factories and registers it in the locator.
/// Applications use it to instantiate facets from proto configurations.
async fn init_facet_registry(
    locator: &Arc<ServiceLocatorImpl>,
    stores: &Stores,
    actors: &ActorServices,
    reminder_wake: Arc<Notify>,
    auth_enabled: bool,
) {
    let mut facet_registry = FacetRegistry::new();
    register_core_facet_factories(&mut facet_registry, locator, stores, actors, auth_enabled);
    register_journaling_facet_factories(&mut facet_registry, stores, actors, reminder_wake);

    let facet_registry = Arc::new(facet_registry);
    locator
        .register_facet_registry(Arc::new(FacetRegistryServiceWrapper::new(
            facet_registry.clone(),
        )))
        .await;
    tracing::info!(
        registered_types = ?facet_registry.list_types(),
        "FacetRegistry initialized with {} facet types",
        facet_registry.list_types().len()
    );
}

async fn init_tuplespace(
    locator: &Arc<ServiceLocatorImpl>,
    runtime: &RuntimeConfig,
) -> InitResult<()> {
    let factory = plexspaces_tuplespace::create_tuplespace_factory_from_runtime(runtime)
        .await
        .map_err(|e| ServiceInitError::StoreInitFailed(failure("TupleSpace factory", e)))?;
    locator.register_tuplespace_factory(Arc::new(factory)).await;
    tracing::trace!("TupleSpaceFactory registered");
    Ok(())
}

/// Registers the elastic pool service: the pool templates of `RuntimeConfig.pools` and the
/// per-scope quota, over the node's actor factory (which spawns every worker). Registered
/// even without templates, so a pool call answers `POOL_NOT_FOUND` rather than "not configured".
async fn init_elastic_pool(
    locator: &Arc<ServiceLocatorImpl>,
    actors: &ActorServices,
    runtime: &RuntimeConfig,
) -> InitResult<()> {
    let templates = runtime
        .pools
        .iter()
        .filter_map(|t| t.pool.clone())
        .collect();
    let quota = plexspaces_elastic_pool::PoolQuota::from_config(runtime.pool_quota.as_ref());
    let registry =
        plexspaces_elastic_pool::PoolRegistry::new(actors.factory.clone(), templates, quota)
            .map_err(|e| ServiceInitError::ConfigInvalid(failure("RuntimeConfig.pools", e)))?;
    locator
        .register_elastic_pool_service(Arc::new(registry))
        .await;
    Ok(())
}

/// Registers the secrets provider of `RuntimeConfig.secrets` (behind the allow-list); a node
/// without the block has none and the SECRETS facet cannot be created.
async fn init_secrets(
    locator: &Arc<ServiceLocatorImpl>,
    runtime: &RuntimeConfig,
) -> InitResult<()> {
    let Some(config) = runtime.secrets.as_ref() else {
        return Ok(());
    };
    let provider = plexspaces_common::secrets::provider_from_config(config)
        .map_err(|e| ServiceInitError::ConfigInvalid(failure("RuntimeConfig.secrets", e)))?;
    locator.register_secrets_provider(provider).await;
    Ok(())
}

/// Registers the outbound HTTP client built from `RuntimeConfig.service_links`.
async fn init_outbound_http_client(
    clients: &ClientsManager,
    runtime: &RuntimeConfig,
) -> InitResult<()> {
    if runtime.service_links.is_empty() {
        return Ok(());
    }
    let client = plexspaces_http_client::ResilientOutboundHttpClient::from_runtime_config(runtime)
        .map_err(|e| {
            ServiceInitError::ConfigInvalid(failure(
                "RuntimeConfig.service_links for the outbound HTTP client",
                e,
            ))
        })?;
    if !client.is_empty() {
        clients
            .register_outbound_http_client(Arc::new(client))
            .await;
        tracing::info!(
            count = runtime.service_links.len(),
            "Registered outbound HTTP client from RuntimeConfig.service_links"
        );
    }
    Ok(())
}

/// Publishes service links with `publish_to_registry` to the object registry so they can be
/// discovered by link name.
async fn publish_service_links(stores: &Stores, runtime: &RuntimeConfig, node_id: &str) {
    // system-scope: startup publication under the reserved internal tenant
    // `INTERNAL_PUBLICATION_TENANT` (see `RESERVED_TENANT_NAMES`), which no caller can hold.
    let ctx = plexspaces_actor::RequestContext::new_without_auth(
        plexspaces_common::INTERNAL_PUBLICATION_TENANT.to_string(),
        "runtime".to_string(),
    );
    for link in runtime
        .service_links
        .iter()
        .filter(|l| l.publish_to_registry)
    {
        if link.name.is_empty() || link.base_url.is_empty() {
            tracing::warn!("service_links: skip object-registry publish (empty name or base_url)");
            continue;
        }
        match plexspaces_actor::object_registrations::register_outbound_service_link(
            &stores.object_registry_trait,
            &ctx,
            link,
            node_id,
        )
        .await
        {
            Ok(()) => {
                tracing::info!(link = %link.name, "Published service link to object-registry")
            }
            Err(e) => tracing::warn!(
                link = %link.name,
                error = %e,
                "Failed to publish service link to object-registry"
            ),
        }
    }
}

/// Applies the virtual actor pool limit. `PLEXSPACES_MAX_VIRTUAL_POOL` overrides the
/// release config (0 = unlimited).
async fn configure_virtual_actor_pool(locator: &Arc<ServiceLocatorImpl>, runtime: &RuntimeConfig) {
    use plexspaces_common::virtual_actor_config::{
        get_max_pool_per_actor_type, DEFAULT_MAX_POOL_PER_ACTOR_TYPE,
    };
    let config_pool = runtime
        .default_virtual_actor_config
        .as_ref()
        .map(|c| get_max_pool_per_actor_type(Some(c)))
        .unwrap_or(DEFAULT_MAX_POOL_PER_ACTOR_TYPE);
    let max_pool = match std::env::var("PLEXSPACES_MAX_VIRTUAL_POOL")
        .ok()
        .and_then(|s| s.parse::<u32>().ok())
    {
        Some(0) => u32::MAX,
        Some(n) => n,
        None => config_pool,
    };
    if let Some(manager) = locator.virtual_actor_manager().await {
        manager.set_max_pool_per_actor_type(max_pool).await;
        tracing::info!(
            max_pool_per_actor_type = max_pool,
            "VirtualActorManager max_pool_per_actor_type set"
        );
    }
}

/// The certificate files outbound node-to-node TLS loads, or `None` when it is not enabled.
///
/// Design decision: outbound TLS turns on only when the security config explicitly sets
/// `mtls.enable_mtls`; the paths then come from the config first and from
/// `PLEXSPACES_MTLS_{CA_CERT,SERVER_CERT,SERVER_KEY}` where the config leaves them blank (the
/// rule of the JWT key). Certificate defaults alone (for example auto-generated certificates
/// without `enable_mtls`) and leftover variables never change the transport. Rejected
/// alternative: enabling TLS whenever three existing files are found, which let an
/// environment variable switch a node's transport without any reviewed setting saying so.
fn outbound_mtls_paths(
    security: Option<&plexspaces_proto::node::v1::SecurityConfig>,
) -> Option<plexspaces_common::security_validator::MtlsFilePaths> {
    security?
        .mtls
        .as_ref()
        .filter(|mtls| mtls.enable_mtls)
        .map(plexspaces_common::security_validator::MtlsFilePaths::resolve)
}

/// Builds the node-to-node gRPC connection manager, using mTLS when `security` enables it and
/// the certificate files exist (see [`outbound_mtls_paths`]); otherwise plain gRPC.
fn build_connection_manager(
    pool_size: u32,
    compression: plexspaces_actor::GrpcCompression,
    security: Option<&plexspaces_proto::node::v1::SecurityConfig>,
) -> Arc<GrpcConnectionManager> {
    let new_manager = || {
        GrpcConnectionManager::new((pool_size > 0).then_some(pool_size))
            .with_compression(compression.clone())
    };
    let Some(paths) = outbound_mtls_paths(security) else {
        tracing::debug!("mTLS is not enabled, using plain gRPC for node-to-node");
        return Arc::new(new_manager());
    };
    if !paths.all_exist() {
        // The shipped development configs set enable_mtls with auto-generated certificates and
        // name no paths; that is not a misconfiguration worth a warning at every start.
        if paths.any_named() {
            tracing::warn!(
                "mtls.enable_mtls is set but the CA certificate, certificate or key file is missing, using plain gRPC for node-to-node"
            );
        } else {
            tracing::info!(
                "mtls.enable_mtls is set but no certificate paths are named, using plain gRPC for node-to-node"
            );
        }
        return Arc::new(new_manager());
    }
    match new_manager().with_mtls(
        &paths.ca_certificate,
        &paths.certificate,
        &paths.private_key,
    ) {
        Ok(manager) => Arc::new(manager),
        Err(e) => {
            tracing::warn!(error = %e, "mTLS cert load failed, using plain gRPC");
            Arc::new(new_manager())
        }
    }
}

/// Initializes all services and registers them in `locator`.
///
/// Installs the process-wide Prometheus `metrics` recorder as soon as the runtime config is
/// resolved (its `metrics` section configures the recorder), so all later `metrics::`
/// emissions and `MetricsServiceImpl` share one handle.
///
/// The node's histogram upkeep starts with the recorder, unless the application owns the
/// recorder (`MetricsConfig.external_recorder`).
///
/// # Errors
/// A [`ServiceInitError`] when a required backing service cannot be created; services created
/// before the failure stay registered, so the locator is not reused after an error.
pub(crate) async fn initialize_services_impl(
    locator: Arc<ServiceLocatorImpl>,
    release_config: Option<ReleaseSpec>,
) -> InitResult<()> {
    let mut config = resolve_config(release_config);
    let node_id = config.node.id.clone();
    let prometheus_handle = crate::metrics_service::install_metrics_recorder(
        &config.runtime.metrics.clone().unwrap_or_default(),
    )?;

    let shared_db = config.runtime.db.as_mut().ok_or_else(|| {
        ServiceInitError::ConfigInvalid(
            "RuntimeConfig.db is required for storage-backed service initialization".to_string(),
        )
    })?;
    run_migrations(shared_db).await?;
    scope_to_schema(shared_db)?;
    let shared_db = shared_db.clone();

    let stores = init_stores(&locator, &config.runtime, &shared_db, &node_id).await?;
    let channel_repository = init_channel_repository(&shared_db).await;
    if let Some(repository) = &channel_repository {
        locator
            .register_channel_repository(repository.clone())
            .await;
    }

    // Built before the actor registry, which admits the scope of every registering actor.
    let metrics_service = Arc::new(match &prometheus_handle {
        Some(handle) => crate::metrics_service::MetricsServiceImpl::new(handle.clone()),
        None => crate::metrics_service::MetricsServiceImpl::without_recorder(),
    });
    let actor_registry = init_actor_registry(
        &locator,
        &stores,
        &node_id,
        metrics_service.clone(),
        config.node.actor_quota.as_ref(),
        config.runtime.outbox.as_ref().and_then(|o| o.delivery.as_ref()),
    )
    .await?;
    init_node_registry(&locator, &stores, &config.node).await;
    let actors = init_actor_services(
        &locator,
        actor_registry,
        &node_id,
        &config.node,
        channel_repository,
        metrics_service.clone(),
    )
    .await;
    // Shared by the reminder facets (which raise it on registration) and the dispatcher started
    // last; a wake raised before the dispatcher exists is kept and polls at once.
    let reminder_wake = Arc::new(Notify::new());
    let init = locator.as_ref();
    // Registered before the facet registry: the registry facet needs to know whether the node
    // authenticates requests.
    if let Some(security) = config.runtime.security.clone() {
        init.register_security_config(security).await?;
    }
    let auth_enabled = !locator.is_auth_disabled().await;
    init_facet_registry(
        &locator,
        &stores,
        &actors,
        reminder_wake.clone(),
        auth_enabled,
    )
    .await;
    init_tuplespace(&locator, &config.runtime).await?;

    init.register_node_config(config.node.clone()).await;
    init.register_runtime_config(config.runtime.clone()).await;
    init_elastic_pool(&locator, &actors, &config.runtime).await?;
    init_secrets(&locator, &config.runtime).await?;
    publish_service_links(&stores, &config.runtime, &node_id).await;
    configure_virtual_actor_pool(&locator, &config.runtime).await;

    let compression = plexspaces_actor::GrpcCompression::from_config(
        config
            .runtime
            .grpc
            .as_ref()
            .and_then(|grpc| grpc.compression.as_ref()),
    );
    let connection_manager = build_connection_manager(
        config.node.grpc_connection_pool_size,
        compression,
        config.runtime.security.as_ref(),
    );
    init.register_grpc_connection_manager(connection_manager.clone())
        .await;
    let clients = Arc::new(ClientsManager::new(
        stores.object_registry_trait.clone(),
        locator
            .get_node_registry()
            .await
            .ok_or_else(|| {
                ServiceInitError::StoreInitFailed(
                    "ClientsManager needs the NodeRegistry, which is not registered".to_string(),
                )
            })?,
        connection_manager,
    ));
    init_outbound_http_client(&clients, &config.runtime).await?;
    init.register_clients_manager(clients).await;
    // The one metrics service of the node; the gRPC server shares it (and its admitted scopes)
    // instead of building a second one.
    locator.register_metrics_service(metrics_service).await;
    init_reminder_service(&locator, &stores, &actors, reminder_wake).await?;
    // Started last: a failed step above must not leave a detached task behind.
    if let Some(handle) = prometheus_handle {
        locator
            .register_metrics_upkeep(crate::metrics_service::spawn_upkeep(handle))
            .await;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use plexspaces_proto::node::v1::SecurityConfig;
    use plexspaces_proto::security::v1::MtlsConfig;

    /// A CA and a certificate/key pair on disk, valid for the name the manager verifies.
    struct Certs {
        _dir: tempfile::TempDir,
        ca: String,
        cert: String,
        key: String,
    }

    fn certs() -> Certs {
        let dir = tempfile::tempdir().unwrap();
        let generated = plexspaces_grpc_middleware::CertificateGenerator::new(dir.path())
            .unwrap()
            .generate_server_cert(
                "plexspaces.local",
                vec!["plexspaces.local".to_string()],
                None,
            )
            .unwrap();
        let path = |p: &std::path::Path| p.to_str().unwrap().to_string();
        Certs {
            ca: path(&generated.ca_cert),
            cert: path(&generated.server_cert),
            key: path(&generated.server_key),
            _dir: dir,
        }
    }

    fn security(enable_mtls: bool, certs: &Certs) -> SecurityConfig {
        SecurityConfig {
            mtls: Some(MtlsConfig {
                enable_mtls,
                ca_certificate_path: certs.ca.clone(),
                server_certificate_path: certs.cert.clone(),
                server_key_path: certs.key.clone(),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn manager(security: Option<&SecurityConfig>) -> Arc<GrpcConnectionManager> {
        build_connection_manager(1, plexspaces_actor::GrpcCompression::default(), security)
    }

    fn quota(
        default_max_actors: u32,
        overrides: &[(&str, u32)],
    ) -> plexspaces_proto::node::v1::ActorQuota {
        plexspaces_proto::node::v1::ActorQuota {
            default_max_actors,
            tenant_overrides: overrides
                .iter()
                .map(|(tenant, max)| (tenant.to_string(), *max))
                .collect(),
        }
    }

    #[tokio::test]
    async fn the_secrets_block_registers_the_allow_listed_provider_and_no_block_registers_none() {
        use plexspaces_actor::ServiceLocator as _;
        use plexspaces_common::{RequestContext, RequestContextExt as _};
        use plexspaces_proto::node::v1::{
            secrets_config::Provider, DirectorySecrets, SecretGrant, SecretsConfig,
        };
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("acme")).unwrap();
        std::fs::write(dir.path().join("acme/granted"), "yes").unwrap();
        std::fs::write(dir.path().join("acme/hidden"), "no").unwrap();
        let locator = Arc::new(ServiceLocatorImpl::new());

        let mut runtime = RuntimeConfig::default();
        init_secrets(&locator, &runtime).await.unwrap();
        assert!(locator.get_secrets_provider().await.is_none());

        runtime.secrets = Some(SecretsConfig {
            provider: Some(Provider::Directory(DirectorySecrets {
                path: dir.path().display().to_string(),
            })),
            grants: vec![SecretGrant {
                tenant_id: "acme".into(),
                names: vec!["granted".into()],
            }],
        });
        init_secrets(&locator, &runtime).await.unwrap();
        let provider = locator.get_secrets_provider().await.unwrap();
        let ctx = RequestContext::new_without_auth("acme".into(), "ns".into());
        assert_eq!(
            provider.get(&ctx, "granted").await.unwrap().expose(),
            b"yes"
        );
        let hidden = provider.get(&ctx, "hidden").await.unwrap_err();
        assert!(
            matches!(
                hidden,
                plexspaces_common::secrets::SecretsError::NotFound(_)
            ),
            "the allow-list wraps the provider: {hidden:?}"
        );
    }

    #[test]
    fn a_zero_default_actor_cap_is_refused_at_startup() {
        let error = actor_quota_limits(Some(&quota(0, &[]))).unwrap_err();
        assert!(matches!(error, ServiceInitError::ConfigInvalid(_)));
        assert!(
            error
                .to_string()
                .contains("actor_quota.default_max_actors must be positive"),
            "{error}"
        );
    }

    #[test]
    fn a_zero_tenant_override_is_refused_at_startup() {
        let error = actor_quota_limits(Some(&quota(5, &[("t", 0)]))).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("actor_quota.tenant_overrides['t'] must be positive"),
            "{error}"
        );
    }

    fn db(connection_string: &str, schema: &str) -> SharedDbConfig {
        SharedDbConfig {
            connection_string: connection_string.to_string(),
            schema: schema.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn a_schema_scopes_the_connection_string_every_store_opens() {
        let scoped = {
            let mut config = db("postgres://u:p@h/app", "plexspaces");
            scope_to_schema(&mut config).unwrap();
            config.connection_string
        };
        assert_eq!(
            scoped,
            "postgres://u:p@h/app?options=-c%20search_path%3Dplexspaces"
        );
    }

    #[test]
    fn without_a_schema_the_connection_string_is_untouched() {
        let mut config = db("sqlite:///tmp/a.db", "");
        scope_to_schema(&mut config).unwrap();
        assert_eq!(config.connection_string, "sqlite:///tmp/a.db");
    }

    #[test]
    fn a_schema_on_a_sqlite_database_is_refused_at_startup() {
        let error = scope_to_schema(&mut db("sqlite:///tmp/a.db", "plexspaces")).unwrap_err();
        assert!(matches!(error, ServiceInitError::ConfigInvalid(_)), "{error}");
    }

    #[test]
    fn a_valid_or_absent_actor_quota_does_not_stop_the_node() {
        actor_quota_limits(Some(&quota(5, &[("t", 9)]))).unwrap();
        actor_quota_limits(None).unwrap();
    }

    #[test]
    fn enabled_mtls_with_configured_files_gives_the_manager_tls() {
        let certs = certs();
        assert!(manager(Some(&security(true, &certs))).has_mtls());
    }

    #[test]
    fn certificates_without_the_explicit_enable_stay_plaintext() {
        let certs = certs();
        assert!(!manager(Some(&security(false, &certs))).has_mtls());
        assert!(!manager(Some(&SecurityConfig::default())).has_mtls());
        assert!(!manager(None).has_mtls());
    }

    /// Auto-generated certificates are a default for the validator; they do not switch the
    /// transport on by themselves.
    #[test]
    fn auto_generated_certificate_defaults_without_enable_mtls_stay_plaintext() {
        let security = SecurityConfig {
            mtls: Some(MtlsConfig {
                enable_mtls: false,
                auto_generate: true,
                cert_dir: "/nonexistent".to_string(),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(outbound_mtls_paths(Some(&security)).is_none());
        assert!(!manager(Some(&security)).has_mtls());
    }

    #[test]
    fn enabled_mtls_without_named_paths_stays_plaintext() {
        let security = SecurityConfig {
            mtls: Some(MtlsConfig {
                enable_mtls: true,
                auto_generate: true,
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(!manager(Some(&security)).has_mtls());
    }

    #[test]
    fn enabled_mtls_with_a_missing_file_falls_back_to_plaintext() {
        let mut certs = certs();
        certs.key = "/no/such/server.key".to_string();
        assert!(!manager(Some(&security(true, &certs))).has_mtls());
    }

    #[test]
    fn enabled_mtls_takes_its_paths_from_the_config() {
        let certs = certs();
        let paths = outbound_mtls_paths(Some(&security(true, &certs))).unwrap();
        assert_eq!(paths.ca_certificate, certs.ca);
        assert_eq!(paths.certificate, certs.cert);
        assert_eq!(paths.private_key, certs.key);
    }
}
