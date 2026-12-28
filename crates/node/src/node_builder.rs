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

//! Fluent builder for [`Node`]. Defaults are chosen so `NodeBuilder::new(id).build()` works for
//! local development; production nodes normally come from a release config instead.
//!
//! ```rust,ignore
//! use plexspaces_node::NodeBuilder;
//!
//! let node = NodeBuilder::new("my-node")
//!     .with_listen_addr("0.0.0.0:8000")
//!     .with_max_connections(200)
//!     .build();
//! ```

use crate::{Node, NodeError, NodeId, ReleaseSpec};
use plexspaces_proto::node::v1::NodeConfig;

/// Builder for creating nodes with a fluent API
///
/// Simplifies node creation by providing sensible defaults and a fluent interface.
/// This is the unified way to create nodes in PlexSpaces.
///
/// ## Design
/// - Uses builder pattern for configuration
/// - Provides sensible defaults (listen address, connections, etc.)
/// - Single entry point for all node types
pub struct NodeBuilder {
    node_id: NodeId,
    config: NodeConfig,
    release_spec: Option<ReleaseSpec>,
    disable_auth: bool,
    skip_migrations: bool,
    clock: std::sync::Arc<dyn plexspaces_common::Clock>,
    embedder: crate::embedder::EmbedderExtensions,
}

impl NodeBuilder {
    /// Create a new node builder with the given node ID
    pub fn new(node_id: impl Into<NodeId>) -> Self {
        let node_id = node_id.into();
        let mut config = crate::default_node_config();
        config.id = node_id.as_str().to_string();
        Self {
            node_id,
            config,
            release_spec: None,
            disable_auth: false,
            skip_migrations: false,
            clock: std::sync::Arc::new(plexspaces_common::SystemClock),
            embedder: crate::embedder::EmbedderExtensions::default(),
        }
    }

    /// Set the listen address for this node
    pub fn with_listen_addr(mut self, address: impl Into<String>) -> Self {
        self.config.listen_addr = address.into();
        self
    }

    /// Set the maximum number of connections
    pub fn with_max_connections(mut self, max: usize) -> Self {
        self.config.max_connections = max as u32;
        self
    }

    /// Raises the `/ws` admission caps: concurrent thin-node sessions per tenant and for the node.
    ///
    /// The defaults (256 and 4096) are a denial-of-service control, so only capacity benchmarks
    /// and deployments that size their own fleet should lift them. 0 keeps a default.
    pub fn with_max_thin_sessions(mut self, per_tenant: u32, per_node: u32) -> Self {
        self.config.max_thin_sessions_per_tenant = per_tenant;
        self.config.max_thin_sessions = per_node;
        self
    }

    /// Set the heartbeat interval in milliseconds
    pub fn with_heartbeat_interval_ms(mut self, interval_ms: u64) -> Self {
        self.config.heartbeat_interval_ms = interval_ms;
        self
    }

    /// Enable or disable clustering
    pub fn with_clustering_enabled(mut self, enabled: bool) -> Self {
        self.config.clustering_enabled = enabled;
        self
    }

    /// Set the cluster name for cluster isolation
    ///
    /// Sets the cluster name which is used as namespace for node registration.
    /// Nodes in the same cluster can see each other, nodes in different clusters are isolated.
    pub fn with_cluster_name(mut self, cluster_name: impl Into<String>) -> Self {
        self.config.cluster_name = cluster_name.into();
        self
    }

    /// Add metadata to the node configuration
    pub fn with_metadata(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.config.metadata.insert(key.into(), value.into());
        self
    }

    /// Configure node to use in-memory backends (for testing)
    ///
    /// Configures the node to use in-memory backends for all storage services.
    /// This is the proper way to configure tests - no environment variables needed.
    ///
    /// ## How it works
    /// Sets `RuntimeConfig.db.connection_string = "sqlite::memory:"`
    /// which triggers in-memory backend selection in service initialization.
    pub fn with_in_memory_backends(mut self) -> Self {
        use plexspaces_proto::node::v1::{ReleaseSpec, RuntimeConfig};
        use plexspaces_proto::storage::v1::SharedDbConfig;

        // Create or update release_spec with in-memory database configuration
        let release_spec = self.release_spec.take().unwrap_or_else(|| ReleaseSpec {
            name: "test".to_string(),
            version: "0.0.0".to_string(),
            ..Default::default()
        });

        // Create RuntimeConfig with in-memory database
        let runtime = RuntimeConfig {
            db: Some(SharedDbConfig {
                connection_string: "sqlite::memory:".to_string(),
                pool_size: 1,
                auto_migrate: true,
                ..Default::default()
            }),
            ..release_spec.runtime.unwrap_or_default()
        };

        self.release_spec = Some(ReleaseSpec {
            runtime: Some(runtime),
            ..release_spec
        });

        // Also set metadata for components that read it directly
        self.config
            .metadata
            .insert("backend.channel".to_string(), "in-memory".to_string());
        self.config
            .metadata
            .insert("backend.tuplespace".to_string(), "in-memory".to_string());
        self.config
            .metadata
            .insert("backend.journaling".to_string(), "in-memory".to_string());
        self.config
            .metadata
            .insert("backend.keyvalue".to_string(), "in-memory".to_string());
        self
    }

    /// Configure the shared database connection string used during service initialization.
    ///
    /// Embedded examples that want the same unified migration/bootstrap path as the
    /// full server can set the shared DB here before `build()` initializes services.
    ///
    /// Bare file paths are treated as SQLite database files and normalized to a
    /// `sqlite://...?...` connection string automatically so embedded examples can
    /// pass `workflow.db` without reimplementing server-side config shaping.
    pub fn with_shared_db_connection_string(
        mut self,
        connection_string: impl Into<String>,
    ) -> Self {
        use plexspaces_proto::node::v1::ReleaseSpec;
        use plexspaces_proto::storage::v1::SharedDbConfig;
        let connection_string = normalize_shared_db_connection_string(connection_string.into());

        let release_spec = self.release_spec.take().unwrap_or_else(|| ReleaseSpec {
            name: "embedded".to_string(),
            version: "0.0.0".to_string(),
            ..Default::default()
        });

        let mut runtime = release_spec.runtime.clone().unwrap_or_default();
        let existing_db = runtime.db.clone().unwrap_or_default();

        runtime.db = Some(SharedDbConfig {
            connection_string,
            auto_migrate: true,
            ..existing_db
        });

        self.release_spec = Some(ReleaseSpec {
            runtime: Some(runtime),
            ..release_spec
        });
        self
    }

    /// Gives the node its own database: a SQLite file path, `sqlite://` URL, or `postgres://`
    /// URL. Migrations run when the node is built. Keep it apart from the application's own
    /// database, or on PostgreSQL in its own schema (see
    /// [`with_embedded_db_schema`](Self::with_embedded_db_schema)).
    pub fn with_embedded_db(self, connection_string: impl Into<String>) -> Self {
        self.with_shared_db_connection_string(connection_string)
    }

    /// The PostgreSQL schema that holds PlexSpaces' tables and migration record, so an
    /// application can share one database with the node without its own migrations colliding.
    /// PostgreSQL only: a SQLite database with a schema fails the build.
    pub fn with_embedded_db_schema(mut self, schema: impl Into<String>) -> Self {
        let mut release_spec = self.release_spec.take().unwrap_or_default();
        let runtime = release_spec.runtime.get_or_insert_with(Default::default);
        runtime.db.get_or_insert_with(Default::default).schema = schema.into();
        self.release_spec = Some(release_spec);
        self
    }

    /// Skips the migrations at build time, for an application that ran them in its own deploy
    /// step with [`run_migrations`](crate::run_migrations) or
    /// [`run_migrations_in_schema`](crate::run_migrations_in_schema).
    pub fn without_auto_migrate(mut self) -> Self {
        self.skip_migrations = true;
        self
    }

    /// The application installs the process-wide `metrics` recorder itself: the node installs
    /// none and its series flow to the application's recorder.
    pub fn with_external_metrics_recorder(mut self) -> Self {
        let mut release_spec = self.release_spec.take().unwrap_or_default();
        let runtime = release_spec.runtime.get_or_insert_with(Default::default);
        runtime
            .metrics
            .get_or_insert_with(Default::default)
            .external_recorder = true;
        self.release_spec = Some(release_spec);
        self
    }

    /// Have the node create this admin user at start when it is missing, so an embedder with
    /// no identity provider can mint its first API token (`plexspaces token create`). Same as
    /// `security.bootstrap_admin` in the release config; ignored when authentication is off.
    pub fn with_bootstrap_admin(
        mut self,
        email: impl Into<String>,
        tenant_id: impl Into<String>,
    ) -> Self {
        let mut release_spec = self.release_spec.take().unwrap_or_default();
        let runtime = release_spec.runtime.get_or_insert_with(Default::default);
        runtime
            .security
            .get_or_insert_with(Default::default)
            .bootstrap_admin = Some(plexspaces_proto::node::v1::BootstrapAdmin {
            email: email.into(),
            tenant_id: tenant_id.into(),
        });
        self.release_spec = Some(release_spec);
        self
    }

    /// Configure node to use Redis backends (common production setup)
    ///
    /// Sets metadata indicating that Redis should be used for channel and TupleSpace.
    /// SQLite will be used for journaling by default.
    ///
    /// ## Note
    /// Actual backend configuration requires:
    /// - Redis URL via `PLEXSPACES_REDIS_URL` environment variable
    /// - Or configuration via ConfigBootstrap
    pub fn with_redis_backends(mut self) -> Self {
        self.config
            .metadata
            .insert("backend.channel".to_string(), "redis".to_string());
        self.config
            .metadata
            .insert("backend.tuplespace".to_string(), "redis".to_string());
        self.config
            .metadata
            .insert("backend.journaling".to_string(), "sqlite".to_string());
        self.config
            .metadata
            .insert("backend.keyvalue".to_string(), "redis".to_string());
        self
    }

    /// Configure node to use PostgreSQL backends (common production setup)
    ///
    /// Sets metadata indicating that PostgreSQL should be used for persistent storage.
    ///
    /// ## Note
    /// Actual backend configuration requires:
    /// - PostgreSQL URL via `PLEXSPACES_POSTGRES_URL` environment variable
    /// - Or configuration via ConfigBootstrap
    pub fn with_postgres_backends(mut self) -> Self {
        self.config
            .metadata
            .insert("backend.channel".to_string(), "postgres".to_string());
        self.config
            .metadata
            .insert("backend.tuplespace".to_string(), "postgres".to_string());
        self.config
            .metadata
            .insert("backend.journaling".to_string(), "postgres".to_string());
        self.config
            .metadata
            .insert("backend.keyvalue".to_string(), "postgres".to_string());
        self
    }

    /// Configure node to use SQLite for journaling (edge deployments)
    ///
    /// Sets metadata indicating that SQLite should be used for journaling.
    /// Useful for edge deployments where a separate database server isn't available.
    pub fn with_sqlite_journaling(mut self) -> Self {
        self.config
            .metadata
            .insert("backend.journaling".to_string(), "sqlite".to_string());
        self
    }

    /// Set the release configuration for this node
    ///
    /// Allows setting release config at node creation time, which will be used
    /// to initialize NodeConfig in ServiceLocator during node.start().
    pub fn with_release_spec(mut self, release_spec: ReleaseSpec) -> Self {
        self.release_spec = Some(release_spec);
        self
    }

    /// Makes this a thin worker of the leader `gateway` names: the node dials out over one
    /// WebSocket, listens on no port and takes the id `thin:{tenant}:{name}` the leader gives its
    /// session (`docs/websocket.md`, "A node behind a firewall"). Sets `runtime.gateway` and the
    /// `THIN_WORKER` services profile of the release spec; call it after
    /// [`with_release_spec`](Self::with_release_spec), which replaces the spec.
    pub fn as_thin_worker(mut self, gateway: plexspaces_proto::node::v1::GatewayConfig) -> Self {
        use plexspaces_proto::node::v1::{ServiceProfile, ServicesConfig};
        let runtime = self
            .release_spec
            .get_or_insert_with(ReleaseSpec::default)
            .runtime
            .get_or_insert_with(Default::default);
        runtime.gateway = Some(gateway);
        runtime.services = Some(ServicesConfig {
            profile: ServiceProfile::ServiceProfileThinWorker as i32,
            ..Default::default()
        });
        self
    }

    /// Disable authentication for this node (useful for tests)
    ///
    /// When set, all gRPC requests are accepted without tenant/auth headers.
    pub fn with_auth_disabled(mut self) -> Self {
        self.disable_auth = true;
        self
    }

    /// Use `clock` as the node's time source (default: the system clock).
    ///
    /// Tests inject a `ManualClock` to move virtual actor idle time without waiting.
    pub fn with_clock(mut self, clock: std::sync::Arc<dyn plexspaces_common::Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// Serves an application's gRPC service on the node's port, behind the node's authentication.
    ///
    /// `descriptor_set` is the encoded `FileDescriptorSet` of the service's protos. Every method
    /// declares who may call it with the `plexspaces.security.v1.access` option (user level and
    /// optional roles); `start` fails when a method does not, so a service never goes live
    /// unclassified. `mount` adds the service, normally
    /// `|mount| mount.service(grpc_web(MyServiceServer::new(service)))`.
    ///
    /// # Examples
    /// ```rust,ignore
    /// let node = NodeBuilder::new("node-1")
    ///     .with_grpc_service(MY_DESCRIPTOR_SET.to_vec(), |mount| {
    ///         mount.service(grpc_web(MyServiceServer::new(MyService)))
    ///     })
    ///     .build()
    ///     .await;
    /// ```
    pub fn with_grpc_service(
        mut self,
        descriptor_set: Vec<u8>,
        mount: impl FnOnce(crate::embedder::ServiceMount) -> crate::embedder::ServiceMount
            + Send
            + 'static,
    ) -> Self {
        self.embedder.descriptor_sets.push(descriptor_set);
        self.embedder.mounts.push(Box::new(mount));
        self
    }

    /// Serves `routes` (an axum router) on the node's port. They stand for the gRPC method
    /// `grpc_method` (`/package.Service/Method`, declared by a service added with
    /// [`with_grpc_service`](Self::with_grpc_service)): a caller needs a verified token and the
    /// access that method declares, the same rule the gRPC call has. `start` fails when no
    /// service added with `with_grpc_service` declares the method, or it is public. Route paths
    /// must not overlap the node's own or each other (axum panics on a conflict at start), and a
    /// fallback of `routes` is not supported.
    pub fn with_http_route(
        mut self,
        grpc_method: impl Into<String>,
        routes: axum::Router,
    ) -> Self {
        self.embedder.http_routes.push((grpc_method.into(), routes));
        self
    }

    /// Build the node with the configured options
    ///
    /// ## Defaults
    /// - Listen address: "0.0.0.0:8000" if not provided
    /// - Max connections: 100 if not provided
    /// - Heartbeat interval: 10000ms if not provided
    /// - Clustering: enabled if not provided
    ///
    /// ## Services Initialization
    /// This method automatically initializes all services using `create_default_service_locator`,
    /// so the node is ready to use immediately after building. No need to call `start()` for
    /// basic operations (though `start()` is still needed for gRPC server).
    ///
    /// ## Release Config
    /// If release_spec is provided, it will be set on the node and used during initialization.
    /// Otherwise a release file is looked up (`PLEXSPACES_RELEASE_CONFIG_PATH`, else
    /// `release.yaml` in the working directory) and, failing that, defaults are used.
    ///
    /// # Panics
    /// When a required service cannot be created. Applications embedding a node use
    /// [`try_build`](Self::try_build), which reports that as an error instead.
    pub async fn build(self) -> Node {
        self.build_node(true)
            .await
            .unwrap_or_else(|e| panic!("Failed to build the node: {e}"))
    }

    /// Builds the node for an application that embeds it: nothing is read from the working
    /// directory or the environment, and a failure is an error, never an exit of the process.
    ///
    /// The release comes only from [`with_release_spec`](Self::with_release_spec) and the
    /// builder's own options, and it must name a database
    /// ([`with_embedded_db`](Self::with_embedded_db) or
    /// [`with_in_memory_backends`](Self::with_in_memory_backends)): a node never picks a
    /// database file in the home directory on an application's behalf.
    ///
    /// # Errors
    /// [`NodeError::ConfigError`] when no database is configured, or a
    /// [`NodeError::ServiceInit`] when a required service cannot be created.
    pub async fn try_build(self) -> Result<Node, NodeError> {
        let has_db = self
            .release_spec
            .as_ref()
            .and_then(|spec| spec.runtime.as_ref())
            .is_some_and(|runtime| {
                runtime
                    .db
                    .as_ref()
                    .is_some_and(|db| !db.connection_string.is_empty())
            });
        if !has_db {
            return Err(NodeError::ConfigError(
                "an embedded node needs a database: call with_embedded_db or with_in_memory_backends"
                    .to_string(),
            ));
        }
        self.build_node(false).await
    }

    /// The one build path. `discover_release` lets a node without an explicit release look one
    /// up from the environment and the working directory; test builds never do.
    async fn build_node(self, discover_release: bool) -> Result<Node, NodeError> {
        let disable_auth = self.disable_auth;
        let skip_migrations = self.skip_migrations;
        let (node_id, mut config) = (self.node_id, self.config);
        let with_auth_choice = |spec| apply_builder_choices(spec, disable_auth, skip_migrations);
        // The release spec is settled before the node exists, because a `runtime.gateway` in it
        // fixes the node's id. Test builds must remain independent from the caller's current
        // working directory, so they skip implicit release file discovery here; production
        // startup also supports auto-loading in `Node::start()`.
        //
        // A builder that turned authentication off puts that into the spec's runtime config:
        // the security settings live there, and `Node::start()` registers the spec's runtime
        // config again, which would otherwise replace them. `without_auto_migrate` is kept apart
        // from the database setting so it holds whatever order the builder methods were called in.
        let release_spec = match self.release_spec {
            Some(spec) => Some(with_auth_choice(spec)),
            None if discover_release && !cfg!(test) => Node::load_release_config()
                .await
                .ok()
                .map(with_auth_choice),
            None => None,
        };
        // A node that dials out to a leader is addressed by the id the leader gives its session.
        if let Some(gateway) = release_spec
            .as_ref()
            .and_then(|spec| spec.runtime.as_ref())
            .and_then(|runtime| runtime.gateway.as_ref())
        {
            config.id = plexspaces_common::thin_node_id(&gateway.tenant_id, node_id.as_str());
        }
        let node_id = NodeId::new(config.id.clone());
        let node = Node::new_with_clock(node_id, config, self.clock);
        node.set_embedder_extensions(self.embedder);
        if let Some(spec) = release_spec {
            node.set_release_spec(spec).await;
        }

        // Initialize all services immediately
        node.initialize_services().await?;

        // Register security config after services are initialized
        if disable_auth {
            let sl = node.service_locator();
            // Keeps the rest of the registered security settings (mTLS, proxies, ...).
            let mut security = sl
                .get_runtime_config()
                .await
                .and_then(|runtime| runtime.security)
                .unwrap_or_default();
            security.disable_auth = true;
            security.oidc = None;
            sl.register_security_config(security).await?;
        }

        // Remote monitor/link RPCs need a non-empty dialable base on this node's registry
        // (`Node::start` also sets this from config). `NodeBuilder::build` skips `start`, so set
        // it here from `listen_addr` for tests and embedded nodes.
        if let Some(registry) = node.service_locator().actor_registry().await {
            registry
                .set_local_listen_addr(plexspaces_common::advertised_grpc_address(node.config()))
                .await;
        }

        // Register gRPC transport clients so that remote actor messaging works without
        // calling `Node::start()`.  `start()` registers WS-wrapping clients on top of
        // these; here we register the plain gRPC clients which are sufficient for tests
        // and embedded nodes that do not need WebSocket thin-client support.
        {
            use plexspaces_actor::ServiceLocator as _;
            let clients = node
                .service_locator()
                .get_clients_manager()
                .await
                .ok_or_else(|| {
                    NodeError::ConfigError(
                        "gRPC transport needs the services created by initialize_services"
                            .to_string(),
                    )
                })?;
            let (grpc_actor, grpc_node) = clients.grpc_transport_clients();
            clients
                .register_actor_transport_client(
                    grpc_actor
                        as std::sync::Arc<dyn plexspaces_service_traits::ActorTransportClient>,
                )
                .await;
            clients
                .register_node_transport_client(
                    grpc_node as std::sync::Arc<dyn plexspaces_service_traits::NodeTransportClient>,
                )
                .await;
        }

        Ok(node)
    }

    /// Build the node, then start the full runtime in a background task.
    ///
    /// Embedded examples often need the same startup path as the server:
    /// release config loading, unified migrations, service initialization,
    /// and the running node runtime. This helper provides that with one call.
    ///
    /// # Panics
    /// As [`build`](Self::build); embedding applications use
    /// [`try_build_started`](Self::try_build_started).
    pub async fn build_started(self) -> std::sync::Arc<Node> {
        Self::start_in_background(std::sync::Arc::new(self.build().await))
    }

    /// [`try_build`](Self::try_build), then the full runtime in a background task.
    ///
    /// # Errors
    /// See [`try_build`](Self::try_build).
    pub async fn try_build_started(self) -> Result<std::sync::Arc<Node>, NodeError> {
        Ok(Self::start_in_background(std::sync::Arc::new(
            self.try_build().await?,
        )))
    }

    fn start_in_background(node: std::sync::Arc<Node>) -> std::sync::Arc<Node> {
        let node_for_start = node.clone();
        tokio::spawn(async move {
            if let Err(error) = node_for_start.start().await {
                tracing::error!(error = %error, "Embedded node runtime exited with error");
            }
        });
        node
    }
}

/// The choices made on the builder itself, applied to the spec the node starts with.
fn apply_builder_choices(
    mut spec: ReleaseSpec,
    disable_auth: bool,
    skip_migrations: bool,
) -> ReleaseSpec {
    if skip_migrations {
        if let Some(db) = spec.runtime.as_mut().and_then(|r| r.db.as_mut()) {
            db.auto_migrate = false;
        }
    }
    if disable_auth {
        let security = spec
            .runtime
            .get_or_insert_with(Default::default)
            .security
            .get_or_insert_with(Default::default);
        security.disable_auth = true;
        security.oidc = None;
    }
    spec
}

fn normalize_shared_db_connection_string(connection_string: String) -> String {
    let trimmed = connection_string.trim();
    if trimmed.starts_with("sqlite://")
        || trimmed.starts_with("sqlite::memory:")
        || trimmed.starts_with("postgres://")
        || trimmed.starts_with("postgresql://")
        || trimmed.is_empty()
        || trimmed.contains("://")
    {
        return trimmed.to_string();
    }

    format!("sqlite://{}?mode=rwc", trimmed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn with_bootstrap_admin_sets_the_release_security_setting() {
        let spec = NodeBuilder::new("n")
            .with_bootstrap_admin("ops@example.com", "acme")
            .release_spec
            .unwrap();
        let admin = spec.runtime.unwrap().security.unwrap().bootstrap_admin.unwrap();
        assert_eq!((admin.email.as_str(), admin.tenant_id.as_str()), ("ops@example.com", "acme"));
    }

    use plexspaces_test_utils::test_db::TestDb;

    #[tokio::test]
    async fn a_node_with_a_gateway_takes_the_thin_id_the_leader_names_its_session_by() {
        let test_db = TestDb::new();
        let spec = ReleaseSpec {
            runtime: Some(plexspaces_proto::node::v1::RuntimeConfig {
                gateway: Some(plexspaces_proto::node::v1::GatewayConfig {
                    ws_url: "ws://leader/ws".into(),
                    tenant_id: "acme".into(),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };

        let node = NodeBuilder::new("worker-1")
            .with_release_spec(spec)
            .with_shared_db_connection_string(test_db.url())
            .build()
            .await;

        assert_eq!(node.id().as_str(), "thin:acme:worker-1");
        assert_eq!(node.config().id, "thin:acme:worker-1");
    }

    #[tokio::test]
    async fn as_thin_worker_sets_the_gateway_the_profile_and_the_thin_id() {
        let test_db = TestDb::new();
        let node = NodeBuilder::new("worker-2")
            .as_thin_worker(plexspaces_proto::node::v1::GatewayConfig {
                ws_url: "ws://leader/ws".into(),
                tenant_id: "acme".into(),
                ..Default::default()
            })
            .with_shared_db_connection_string(test_db.url())
            .build()
            .await;

        assert_eq!(node.id().as_str(), "thin:acme:worker-2");
        let services = node
            .service_locator()
            .get_runtime_config()
            .await
            .and_then(|runtime| runtime.services)
            .expect("the services profile is registered with the runtime config");
        assert_eq!(
            services.profile,
            plexspaces_proto::node::v1::ServiceProfile::ServiceProfileThinWorker as i32
        );
    }

    #[tokio::test]
    async fn test_node_builder_with_defaults() {
        let test_db = TestDb::new();
        let node = NodeBuilder::new(NodeId::new("test-node"))
            .with_shared_db_connection_string(test_db.url())
            .build()
            .await;

        assert_eq!(node.id().as_str(), "test-node");
        // Verify default config.  heartbeat_interval_ms is 0 until config_manager::initialize()
        // resolves it; that resolution only happens during Node::start() (not build()).
        let config = node.config();
        assert_eq!(config.listen_addr, "0.0.0.0:8000");
        assert_eq!(config.max_connections, 100);
        assert_eq!(config.heartbeat_interval_ms, 0);
        assert!(config.clustering_enabled);
    }

    #[tokio::test]
    async fn test_node_builder_with_listen_addr() {
        let test_db = TestDb::new();
        let node = NodeBuilder::new("test-node")
            .with_shared_db_connection_string(test_db.url())
            .with_listen_addr("127.0.0.1:8080")
            .build()
            .await;

        assert_eq!(node.config().listen_addr, "127.0.0.1:8080");
    }

    #[tokio::test]
    async fn test_node_builder_with_max_connections() {
        let test_db = TestDb::new();
        let node = NodeBuilder::new("test-node")
            .with_shared_db_connection_string(test_db.url())
            .with_max_connections(200)
            .build()
            .await;

        assert_eq!(node.config().max_connections, 200);
    }

    #[tokio::test]
    async fn test_node_builder_with_max_thin_sessions() {
        let test_db = TestDb::new();
        let node = NodeBuilder::new("test-node")
            .with_shared_db_connection_string(test_db.url())
            .with_max_thin_sessions(1000, 50_000)
            .build()
            .await;

        assert_eq!(node.config().max_thin_sessions_per_tenant, 1000);
        assert_eq!(node.config().max_thin_sessions, 50_000);
    }

    #[tokio::test]
    async fn test_node_builder_with_heartbeat_interval() {
        let test_db = TestDb::new();
        let node = NodeBuilder::new("test-node")
            .with_shared_db_connection_string(test_db.url())
            .with_heartbeat_interval_ms(10000)
            .build()
            .await;

        assert_eq!(node.config().heartbeat_interval_ms, 10000);
    }

    #[tokio::test]
    async fn test_node_builder_with_clustering() {
        let test_db = TestDb::new();
        let node = NodeBuilder::new("test-node")
            .with_shared_db_connection_string(test_db.url())
            .with_clustering_enabled(false)
            .build()
            .await;

        assert!(!node.config().clustering_enabled);
    }

    #[tokio::test]
    async fn test_node_builder_with_metadata() {
        let test_db = TestDb::new();
        let node = NodeBuilder::new("test-node")
            .with_shared_db_connection_string(test_db.url())
            .with_metadata("environment", "production")
            .with_metadata("region", "us-east-1")
            .build()
            .await;

        let metadata = &node.config().metadata;
        assert_eq!(metadata.get("environment"), Some(&"production".to_string()));
        assert_eq!(metadata.get("region"), Some(&"us-east-1".to_string()));
    }

    #[tokio::test]
    async fn test_node_builder_fluent_api() {
        let test_db = TestDb::new();
        let node = NodeBuilder::new("test-node")
            .with_shared_db_connection_string(test_db.url())
            .with_listen_addr("0.0.0.0:8000")
            .with_max_connections(150)
            .with_heartbeat_interval_ms(7500)
            .with_clustering_enabled(true)
            .with_metadata("env", "test")
            .build()
            .await;

        assert_eq!(node.id().as_str(), "test-node");
        assert_eq!(node.config().listen_addr, "0.0.0.0:8000");
        assert_eq!(node.config().max_connections, 150);
        assert_eq!(node.config().heartbeat_interval_ms, 7500);
        assert!(node.config().clustering_enabled);
        assert_eq!(node.config().metadata.get("env"), Some(&"test".to_string()));
    }

    #[tokio::test]
    async fn test_node_builder_with_node_id() {
        let test_db = TestDb::new();
        let node_id = NodeId::new("custom-node-id");
        let node = NodeBuilder::new(node_id)
            .with_shared_db_connection_string(test_db.url())
            .build()
            .await;

        assert_eq!(node.id().as_str(), "custom-node-id");
    }

    #[tokio::test]
    async fn test_node_builder_with_in_memory_backends() {
        let node = NodeBuilder::new("test-node")
            .with_in_memory_backends()
            .build()
            .await;

        let metadata = &node.config().metadata;
        assert_eq!(
            metadata.get("backend.channel"),
            Some(&"in-memory".to_string())
        );
        assert_eq!(
            metadata.get("backend.tuplespace"),
            Some(&"in-memory".to_string())
        );
        assert_eq!(
            metadata.get("backend.journaling"),
            Some(&"in-memory".to_string())
        );
        assert_eq!(
            metadata.get("backend.keyvalue"),
            Some(&"in-memory".to_string())
        );
    }

    #[test]
    fn test_normalize_shared_db_connection_string_file_path() {
        assert_eq!(
            normalize_shared_db_connection_string("workflow.db".to_string()),
            "sqlite://workflow.db?mode=rwc"
        );
    }

    #[test]
    fn test_normalize_shared_db_connection_string_absolute_path() {
        assert_eq!(
            normalize_shared_db_connection_string("/tmp/workflow.db".to_string()),
            "sqlite:///tmp/workflow.db?mode=rwc"
        );
    }

    #[test]
    fn test_normalize_shared_db_connection_string_preserves_explicit_urls() {
        assert_eq!(
            normalize_shared_db_connection_string("postgres://localhost/test".to_string()),
            "postgres://localhost/test"
        );
        assert_eq!(
            normalize_shared_db_connection_string("sqlite://workflow.db?mode=rwc".to_string()),
            "sqlite://workflow.db?mode=rwc"
        );
    }

    #[tokio::test]
    async fn test_node_builder_with_redis_backends() {
        let test_db = TestDb::new();
        let node = NodeBuilder::new("test-node")
            .with_shared_db_connection_string(test_db.url())
            .with_redis_backends()
            .build()
            .await;

        let metadata = &node.config().metadata;
        assert_eq!(metadata.get("backend.channel"), Some(&"redis".to_string()));
        assert_eq!(
            metadata.get("backend.tuplespace"),
            Some(&"redis".to_string())
        );
        assert_eq!(
            metadata.get("backend.journaling"),
            Some(&"sqlite".to_string())
        );
        assert_eq!(metadata.get("backend.keyvalue"), Some(&"redis".to_string()));
    }

    #[tokio::test]
    async fn test_node_builder_with_postgres_backends() {
        let test_db = TestDb::new();
        let node = NodeBuilder::new("test-node")
            .with_shared_db_connection_string(test_db.url())
            .with_postgres_backends()
            .build()
            .await;

        let metadata = &node.config().metadata;
        assert_eq!(
            metadata.get("backend.channel"),
            Some(&"postgres".to_string())
        );
        assert_eq!(
            metadata.get("backend.tuplespace"),
            Some(&"postgres".to_string())
        );
        assert_eq!(
            metadata.get("backend.journaling"),
            Some(&"postgres".to_string())
        );
        assert_eq!(
            metadata.get("backend.keyvalue"),
            Some(&"postgres".to_string())
        );
    }

    #[tokio::test]
    async fn test_node_builder_with_sqlite_journaling() {
        let test_db = TestDb::new();
        let node = NodeBuilder::new("test-node")
            .with_shared_db_connection_string(test_db.url())
            .with_sqlite_journaling()
            .build()
            .await;

        let metadata = &node.config().metadata;
        assert_eq!(
            metadata.get("backend.journaling"),
            Some(&"sqlite".to_string())
        );
    }

    #[tokio::test]
    async fn try_build_without_a_database_is_a_config_error_not_a_panic() {
        let err = NodeBuilder::new(NodeId::new("no-db"))
            .try_build()
            .await
            .map(|_| ())
            .unwrap_err();
        assert!(matches!(err, NodeError::ConfigError(m) if m.contains("needs a database")));
    }

    #[tokio::test]
    async fn try_build_with_an_unreachable_database_returns_the_typed_error() {
        let dir = tempfile::tempdir().unwrap();
        // A directory nested under a regular file cannot be created, so the store cannot open.
        let blocker = dir.path().join("file");
        std::fs::write(&blocker, b"x").unwrap();
        let url = format!("sqlite:{}/sub/pxs.db", blocker.display());
        let err = NodeBuilder::new(NodeId::new("bad-db"))
            .with_embedded_db(url)
            .with_external_metrics_recorder()
            .try_build()
            .await
            .map(|_| ())
            .unwrap_err();
        assert!(matches!(err, NodeError::ServiceInit(_)), "{err:?}");
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn try_build_ignores_a_release_file_in_the_working_directory() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("release.yaml"), "name: [unterminated").unwrap();
        let previous = std::env::current_dir().unwrap();
        std::env::set_current_dir(dir.path()).unwrap();
        let built = NodeBuilder::new(NodeId::new("cwd"))
            .with_in_memory_backends()
            .with_external_metrics_recorder()
            .try_build()
            .await;
        std::env::set_current_dir(previous).unwrap();
        assert!(built.is_ok(), "{:?}", built.err());
    }

    #[test]
    fn without_auto_migrate_holds_in_either_call_order() {
        for skip_first in [true, false] {
            let builder = NodeBuilder::new(NodeId::new("n"));
            let builder = if skip_first {
                builder.without_auto_migrate().with_embedded_db("/tmp/x.db")
            } else {
                builder.with_embedded_db("/tmp/x.db").without_auto_migrate()
            };
            let spec = apply_builder_choices(
                builder.release_spec.expect("db set"),
                builder.disable_auth,
                builder.skip_migrations,
            );
            assert!(!spec.runtime.unwrap().db.unwrap().auto_migrate, "{skip_first}");
        }
    }

    #[tokio::test]
    async fn a_schema_or_recorder_setting_alone_is_not_a_database() {
        for builder in [
            NodeBuilder::new(NodeId::new("s")).with_embedded_db_schema("px"),
            NodeBuilder::new(NodeId::new("m")).with_external_metrics_recorder(),
        ] {
            let err = builder.try_build().await.map(|_| ()).unwrap_err();
            assert!(matches!(err, NodeError::ConfigError(m) if m.contains("needs a database")));
        }
    }
}
