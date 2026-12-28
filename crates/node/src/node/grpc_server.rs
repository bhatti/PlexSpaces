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

//! Assembly of the node's single-port gRPC + HTTP server.
//!
//! Registers every gRPC service on the server builder with the node-wide compression and message
//! size settings, then seals the server: each registered service must have an access policy
//! (`grpc_auth`), and all gRPC routes are wrapped in the authentication guard. The HTTP routes
//! are built by [`super::http_assembly`] and passed in at the end.

use super::definition::Node;
use super::error::NodeError;
use super::grpc_services::{GrpcServices, PlatformServices, WorkloadServices};
use crate::http_routes::AuthRouteState;
use plexspaces_actor::GrpcCompression;
use plexspaces_grpc_middleware::{grpc_web, GrpcHttpServerBuilder, JwtKeyPair};
use plexspaces_proto::{ActorServiceServer, ProcessGroupServiceServer, TupleSpaceServiceServer};
use std::sync::Arc;

/// The message size limit a generated server is registered with: module-sized for the
/// single-purpose module services, 5 MiB for every other (`grpc_auth::service_decode_limit`).
fn message_limit_of<S: tonic::server::NamedService>(_server: &S) -> usize {
    limit_of_type::<S>()
}

/// [`message_limit_of`] for a server type.
fn limit_of_type<S: tonic::server::NamedService>() -> usize {
    crate::grpc_auth::service_decode_limit(S::NAME)
}

/// Registers one generated gRPC server on a builder with the node-wide compression and the
/// message size limit of its service.
///
/// A macro because each generated server is a distinct type with its own
/// `max_*_message_size` methods; a generic function could not name them.
macro_rules! add_service {
    ($builder:expr, $compression:expr, $server:expr) => {{
        let server = $server;
        let limit = message_limit_of(&server);
        $builder.grpc_service(grpc_web(plexspaces_actor::grpc_server!(
            server
                .max_decoding_message_size(limit)
                .max_encoding_message_size(limit),
            $compression
        )))
    }};
}

/// What the user-service registration produces for the HTTP side of the node.
pub(super) struct UserServiceWiring {
    /// State of the HTTP auth routes; `None` when the user database is unavailable.
    pub(super) auth_route_state: Option<AuthRouteState>,
    /// Algorithm and key id of the JWT key, for the startup log.
    pub(super) jwt_summary: String,
    /// Whether OIDC login is mounted.
    pub(super) oidc_enabled: bool,
}

impl Node {
    /// Registers the node's own gRPC services (everything but the user service) on a new builder.
    pub(super) async fn build_grpc_server(
        &self,
        addr: std::net::SocketAddr,
        services: GrpcServices,
        blob_service: Option<&Arc<plexspaces_blob::BlobService>>,
    ) -> GrpcHttpServerBuilder {
        let compression = services.compression.clone();
        let builder = GrpcHttpServerBuilder::new(addr).tcp_backlog(self.tcp_backlog().await);
        let builder = Self::register_core_services(builder, services);
        let builder = Self::register_blob_service(builder, blob_service, &compression);
        let builder = self
            .register_service_link_service(builder, &compression)
            .await;
        self.register_object_registry_service(builder, &compression)
            .await
    }

    /// Registers the services that exist on every node.
    fn register_core_services(
        builder: GrpcHttpServerBuilder,
        services: GrpcServices,
    ) -> GrpcHttpServerBuilder {
        let builder =
            Self::register_workload_services(builder, services.workload, &services.compression);
        Self::register_platform_services(builder, services.platform, &services.compression)
    }

    /// Registers the services that run actors and applications.
    fn register_workload_services(
        builder: GrpcHttpServerBuilder,
        workload: WorkloadServices,
        c: &GrpcCompression,
    ) -> GrpcHttpServerBuilder {
        use plexspaces_proto::application::v1::application_deploy_service_server::ApplicationDeployServiceServer;
        use plexspaces_proto::application::v1::application_service_server::ApplicationServiceServer;
        use plexspaces_proto::keyvalue::v1::key_value_service_server::KeyValueServiceServer;
        use plexspaces_proto::pool::v1::pool_service_server::PoolServiceServer;
        use plexspaces_proto::scheduling::v1::scheduling_service_server::SchedulingServiceServer;
        use plexspaces_proto::tasks::v1::task_service_server::TaskServiceServer;
        #[cfg(feature = "wasm")]
        use plexspaces_proto::wasm::v1::wasm_runtime_service_server::WasmRuntimeServiceServer;
        use plexspaces_services::actor_service::ActorServiceWrapper;
        use plexspaces_services::application_service::ApplicationDeployServiceImpl;

        let builder = add_service!(
            builder,
            c,
            ActorServiceServer::new(ActorServiceWrapper::from(workload.actor))
        );
        let builder = add_service!(
            builder,
            c,
            TupleSpaceServiceServer::new(workload.tuplespace)
        );
        let builder = add_service!(builder, c, KeyValueServiceServer::new(workload.keyvalue));
        let builder = add_service!(builder, c, PoolServiceServer::new(workload.pools));
        let builder = add_service!(builder, c, TaskServiceServer::new(workload.tasks));
        let builder = add_service!(
            builder,
            c,
            SchedulingServiceServer::new(workload.scheduling)
        );
        #[cfg(feature = "wasm")]
        let builder = add_service!(
            builder,
            c,
            WasmRuntimeServiceServer::new(workload.wasm_runtime)
        );
        let builder = add_service!(
            builder,
            c,
            ApplicationDeployServiceServer::new(ApplicationDeployServiceImpl::new(
                workload.application.as_ref().clone()
            ))
        );
        add_service!(
            builder,
            c,
            ApplicationServiceServer::new(workload.application.as_ref().clone())
        )
    }

    /// Registers the services that operate and observe the node.
    fn register_platform_services(
        builder: GrpcHttpServerBuilder,
        platform: PlatformServices,
        c: &GrpcCompression,
    ) -> GrpcHttpServerBuilder {
        use plexspaces_proto::admin::v1::tracing_control_service_server::TracingControlServiceServer;
        use plexspaces_proto::metrics::v1::metrics_service_server::MetricsServiceServer;
        use plexspaces_proto::node::v1::node_service_server::NodeServiceServer;
        use plexspaces_proto::system::v1::system_service_server::SystemServiceServer;
        use tonic_health::pb::health_server::HealthServer;

        // The standard health service is registered without the message size limits.
        let standard_health_service =
            plexspaces_actor::grpc_server!(HealthServer::new(platform.standard_health), c);
        let builder = builder.grpc_service(grpc_web(standard_health_service));
        let builder = add_service!(builder, c, SystemServiceServer::new(platform.system));
        let builder = add_service!(builder, c, MetricsServiceServer::from_arc(platform.metrics));
        let builder = add_service!(
            builder,
            c,
            ProcessGroupServiceServer::new(platform.process_group)
        );
        let builder = add_service!(
            builder,
            c,
            NodeServiceServer::new(crate::node_service_handler::NodeServiceHandler(
                platform.node
            ))
        );
        let builder = add_service!(
            builder,
            c,
            TracingControlServiceServer::from_arc(platform.tracing_control)
        );
        #[cfg(feature = "dashboard")]
        let builder = Self::register_dashboard_service(builder, platform.dashboard_grpc, c);
        builder
    }

    /// Add dashboard service if feature enabled
    #[cfg(feature = "dashboard")]
    fn register_dashboard_service(
        builder: GrpcHttpServerBuilder,
        dashboard_service: Option<plexspaces_dashboard::DashboardServiceImpl>,
        compression: &GrpcCompression,
    ) -> GrpcHttpServerBuilder {
        use plexspaces_proto::dashboard::v1::dashboard_service_server::DashboardServiceServer;
        if let Some(dashboard_svc) = dashboard_service {
            add_service!(
                builder,
                compression,
                DashboardServiceServer::new(dashboard_svc)
            )
        } else {
            builder
        }
    }

    /// Add blob gRPC service only when blob service is available
    fn register_blob_service(
        builder: GrpcHttpServerBuilder,
        blob_service: Option<&Arc<plexspaces_blob::BlobService>>,
        compression: &GrpcCompression,
    ) -> GrpcHttpServerBuilder {
        use plexspaces_blob::server::grpc::BlobServiceImpl;
        use plexspaces_proto::storage::v1::blob_service_server::BlobServiceServer;
        if let Some(blob_svc) = blob_service {
            add_service!(
                builder,
                compression,
                BlobServiceServer::new(BlobServiceImpl::new(blob_svc.clone()))
            )
        } else {
            builder
        }
    }

    /// Add ServiceLinkService for runtime management of outbound service links
    async fn register_service_link_service(
        &self,
        builder: GrpcHttpServerBuilder,
        compression: &GrpcCompression,
    ) -> GrpcHttpServerBuilder {
        use plexspaces_proto::node::v1::service_link_service_server::ServiceLinkServiceServer;
        use plexspaces_services::service_link_service::ServiceLinkServiceImpl;
        let sls = ServiceLinkServiceImpl::new(self.service_locator.clone()).await;
        // Register in ServiceLocator so dashboard can query live service links
        self.service_locator
            .register_service_link_service(Arc::new(sls.clone()))
            .await;
        add_service!(builder, compression, ServiceLinkServiceServer::new(sls))
    }

    /// Add ObjectRegistry gRPC service for network-accessible service discovery
    async fn register_object_registry_service(
        &self,
        builder: GrpcHttpServerBuilder,
        compression: &GrpcCompression,
    ) -> GrpcHttpServerBuilder {
        use plexspaces_proto::object_registry::v1::object_registry_server::ObjectRegistryServer;
        use plexspaces_services::object_registry_service::ObjectRegistryServiceImpl;
        use plexspaces_services::ServiceLocatorTrait;
        if let Some(obj_reg) = self.service_locator.get_object_registry().await {
            add_service!(
                builder,
                compression,
                ObjectRegistryServer::new(ObjectRegistryServiceImpl::new(
                    obj_reg,
                    self.service_locator.clone() as Arc<dyn ServiceLocatorTrait>,
                ))
            )
        } else {
            builder
        }
    }

    /// Add UserService for OAuth login flow, tenant management, and API token management.
    /// Also builds the AuthRouteState used by the HTTP auth routes module.
    ///
    /// Without a reachable or migrated user database the service is skipped and the node
    /// continues when authentication is off.
    ///
    /// # Errors
    /// [`NodeError::ConfigError`] when a stored tenant row carries a reserved or invalid name
    /// (the message names the row): the node refuses to start rather than serve a tenant that
    /// no token can legitimately claim (see `refuse_reserved_tenant_rows`); and, with
    /// authentication on, when the user database cannot be opened or migrated.
    pub(super) async fn register_user_service(
        &self,
        builder: GrpcHttpServerBuilder,
        compression: &GrpcCompression,
        jwt_key_pair: &Option<Arc<JwtKeyPair>>,
    ) -> Result<(GrpcHttpServerBuilder, UserServiceWiring), NodeError> {
        let auth_enabled = !self.service_locator.is_auth_disabled().await;
        let shared_db = self.get_shared_database_config().await?;
        let skipped = UserServiceWiring {
            auth_route_state: None,
            jwt_summary: "none".to_string(),
            oidc_enabled: false,
        };
        match open_user_pool(&shared_db.connection_string, shared_db.auto_migrate).await {
            Ok(pool) if user_schema_usable(&pool, auth_enabled).await? => {
                self.ensure_bootstrap_admin(&pool, auth_enabled).await?;
                Ok(self
                    .register_user_service_on_pool(
                        builder,
                        compression,
                        jwt_key_pair,
                        pool,
                        auth_enabled,
                    )
                    .await)
            }
            Ok(_) => Ok((builder, skipped)),
            Err(e) => {
                user_pool_failure(auth_enabled, &e)?;
                Ok((builder, skipped))
            }
        }
    }

    /// Creates the configured bootstrap admin before any request is served. A configured admin
    /// that cannot be created is an error: the operator would otherwise find out only when no
    /// token can be minted.
    async fn ensure_bootstrap_admin(
        &self,
        pool: &sqlx::SqlitePool,
        auth_enabled: bool,
    ) -> Result<(), NodeError> {
        use plexspaces_services::user_service::{
            ensure_bootstrap_admin, SqlTenantRepository, SqlUserRepository,
        };
        let spec = self
            .release_spec
            .read()
            .await
            .as_ref()
            .and_then(|release| release.runtime.as_ref())
            .and_then(|runtime| runtime.security.as_ref())
            .and_then(|security| security.bootstrap_admin.clone());
        let Some(spec) = spec else {
            return Ok(());
        };
        if !auth_enabled {
            tracing::warn!("security.bootstrap_admin ignored: authentication is disabled");
            return Ok(());
        }
        let user = ensure_bootstrap_admin(
            &SqlUserRepository::new(pool.clone()),
            &SqlTenantRepository::new(pool.clone(), auth_enabled),
            &spec,
        )
        .await
        .map_err(|e| NodeError::ConfigError(e.to_string()))?;
        tracing::info!(user_id = %user.user_id, tenant_id = %user.tenant_id, "Bootstrap admin ensured");
        Ok(())
    }

    async fn register_user_service_on_pool(
        &self,
        builder: GrpcHttpServerBuilder,
        compression: &GrpcCompression,
        jwt_key_pair: &Option<Arc<JwtKeyPair>>,
        pool: sqlx::SqlitePool,
        auth_enabled: bool,
    ) -> (GrpcHttpServerBuilder, UserServiceWiring) {
        use plexspaces_proto::security::v1::user_service_server::UserServiceServer;
        use plexspaces_services::user_service::{
            RevocationCachingTokenRepository, SqlApiTokenRepository, SqlTenantRepository,
            SqlUserRepository, UserServiceImpl, DEFAULT_REVOCATION_CACHE_CAPACITY,
            DEFAULT_REVOCATION_CACHE_TTL,
        };

        let user_repo = Arc::new(SqlUserRepository::new(pool.clone()))
            as Arc<dyn plexspaces_services::user_service::UserRepository>;
        let tenant_repo = Arc::new(SqlTenantRepository::new(pool.clone(), auth_enabled))
            as Arc<dyn plexspaces_services::user_service::TenantRepository>;
        // Revocations made through this node are seen at once; those made elsewhere within the TTL.
        let token_repo = Arc::new(RevocationCachingTokenRepository::new(
            Arc::new(SqlApiTokenRepository::new(pool)),
            self.service_locator.clock(),
            DEFAULT_REVOCATION_CACHE_TTL,
            DEFAULT_REVOCATION_CACHE_CAPACITY,
        ))
            as Arc<dyn plexspaces_services::user_service::ApiTokenRepository>;

        let user_service = UserServiceImpl::new(
            user_repo.clone(),
            tenant_repo.clone(),
            token_repo.clone(),
            self.service_locator.clone() as Arc<dyn plexspaces_actor::ServiceLocator>,
        );
        let builder = add_service!(builder, compression, UserServiceServer::new(user_service));

        // The key resolved once at startup signs OIDC session tokens and verifies requests.
        let auth_jwt_key_pair = jwt_key_pair.clone();
        let oidc_state = self
            .build_oidc(&user_repo, &tenant_repo, auth_jwt_key_pair.clone())
            .await;

        let jwt_summary = auth_jwt_key_pair
            .as_ref()
            .map(|kp| format!("{:?}:{}", kp.algorithm(), kp.kid()))
            .unwrap_or_else(|| "none".into());
        let oidc_enabled = oidc_state.is_some();

        let auth_state = AuthRouteState {
            user_repo,
            tenant_repo,
            token_repo,
            service_locator: self.service_locator.clone()
                as Arc<dyn plexspaces_actor::ServiceLocator>,
            oidc: oidc_state,
            jwt_key_pair: auth_jwt_key_pair,
        };
        (
            builder,
            UserServiceWiring {
                auth_route_state: Some(auth_state),
                jwt_summary,
                oidc_enabled,
            },
        )
    }

    /// Build OidcState — uses the same key pair for signing session JWTs.
    async fn build_oidc(
        &self,
        user_repo: &Arc<dyn plexspaces_services::user_service::UserRepository>,
        tenant_repo: &Arc<dyn plexspaces_services::user_service::TenantRepository>,
        key_pair: Option<Arc<JwtKeyPair>>,
    ) -> Option<Arc<plexspaces_services::user_service::oidc::OidcState>> {
        use plexspaces_services::user_service::oidc::build_oidc_state;

        let oidc_cfg = self
            .service_locator
            .get_runtime_config()
            .await
            .and_then(|runtime| runtime.security)
            .and_then(|sc| sc.oidc);
        if let (Some(cfg), Some(kp)) = (oidc_cfg, key_pair) {
            match build_oidc_state(&cfg, user_repo.clone(), tenant_repo.clone(), kp).await {
                Ok(state) => Some(state),
                Err(e) => {
                    tracing::info!(reason = %e, "OIDC not mounted");
                    None
                }
            }
        } else {
            None
        }
    }

    /// Hands the node what its embedding application registered (see `crate::embedder`).
    pub(crate) fn set_embedder_extensions(&self, extensions: crate::embedder::EmbedderExtensions) {
        *self
            .embedder
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = extensions;
    }

    /// Mounts the embedder's gRPC services on `builder` and returns the node's access policies,
    /// which now include the methods those services declare, with the embedder's HTTP routes.
    ///
    /// ## Errors
    /// [`NodeError::ConfigError`] when a mounted service does not declare access on every
    /// method, collides with an existing method, or an HTTP route names an unclassified method.
    pub(super) fn mount_embedder_services(
        &self,
        mut builder: GrpcHttpServerBuilder,
    ) -> Result<
        (
            GrpcHttpServerBuilder,
            crate::grpc_auth::AccessPolicies,
            Vec<(String, axum::Router)>,
        ),
        NodeError,
    > {
        let extensions = std::mem::take(
            &mut *self
                .embedder
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        );
        let before = builder.service_names().len();
        for mount in extensions.mounts {
            builder = mount(crate::embedder::ServiceMount { builder }).builder;
        }
        let mounted: Vec<&str> = builder.service_names()[before..].to_vec();
        let policies = crate::grpc_auth::AccessPolicies::default()
            .with_embedder_services(&extensions.descriptor_sets, &mounted)
            .map_err(|e| NodeError::ConfigError(format!("embedder gRPC services: {e}")))?;
        for (method, _) in &extensions.http_routes {
            if !policies.declared_by_embedder(method) {
                return Err(NodeError::ConfigError(format!(
                    "embedder HTTP route names {method}, which no service added with \
                     with_grpc_service declares"
                )));
            }
            // An HTTP route is always authenticated and a public method admits no caller there.
            if policies.lookup(method).is_some_and(|p| p.user == crate::grpc_auth::UserAccess::Public) {
                return Err(NodeError::ConfigError(format!(
                    "embedder HTTP route names the public method {method}; a route needs a \
                     method that requires a user"
                )));
            }
        }
        Ok((builder, policies, extensions.http_routes))
    }

    /// Seals the server: every registered gRPC service must have an access policy, all gRPC
    /// routes are wrapped in the authentication guard, and the HTTP routes are mounted.
    ///
    /// ## Errors
    /// [`NodeError::ConfigError`] when a registered gRPC service has no access policy;
    /// [`NodeError::NetworkError`] when the listener cannot be bound.
    pub(super) async fn seal_grpc_http_server(
        builder: GrpcHttpServerBuilder,
        http_routes: axum::Router,
        grpc_auth: crate::grpc_auth::GrpcAuthState,
        cors_allowed_origins: Vec<String>,
        rate_limit: Option<Arc<super::grpc_rate_limit_layer::TenantRateLimiter>>,
        tracer: Option<Arc<super::grpc_tracing::GrpcTracer>>,
    ) -> Result<(tokio::net::TcpListener, axum::Router), NodeError> {
        grpc_auth
            .policies
            .ensure_services_classified(builder.service_names())
            .map_err(
            |missing| {
                NodeError::ConfigError(format!(
                    "gRPC services without an access policy (declare `plexspaces.security.v1.access` on every rpc): {}",
                    missing.join(", ")
                ))
            },
        )?;
        builder
            .cors_allowed_origins(cors_allowed_origins)
            .wrap_grpc_routes(move |routes| {
                // Both go on first so the auth layer wraps them: they then see the verified
                // caller (the tenant to limit, the callers whose trace context is trusted).
                let routes = match rate_limit {
                    Some(limiter) => super::grpc_rate_limit_layer::limit_tenant_calls(
                        routes,
                        limiter,
                        grpc_auth.policies.clone(),
                    ),
                    None => routes,
                };
                let routes = match tracer {
                    Some(tracer) => super::grpc_tracing::trace_authenticated_calls(
                        routes,
                        tracer,
                        grpc_auth.policies.clone(),
                    ),
                    None => routes,
                };
                crate::grpc_auth::guard_grpc_routes(routes, grpc_auth)
            })
            .http_routes(http_routes)
            .build()
            .await
            .map_err(|e| NodeError::NetworkError(e.to_string()))
    }
}

/// Opens the shared database for the user, tenant and API token repositories. The pool applies
/// the unified migrations itself (idempotent) when `auto_migrate` is set or the database is in
/// memory, since an in-memory database exists only on the pool that created it; otherwise the
/// schema is the operator's (docs/detailed-design.md, "Unified Migrations").
async fn open_user_pool(
    connection_string: &str,
    auto_migrate: bool,
) -> Result<sqlx::SqlitePool, UserPoolError> {
    let options = open_options(connection_string)?;

    // An in-memory database lives on one connection, so it is migrated whatever `auto_migrate`
    // says. Decided from the parsed options, like the pool does (db/src/sql_pool.rs).
    let pool = if auto_migrate || plexspaces_db::is_in_memory(&options) {
        plexspaces_db::open_sqlite_pool_with(options, USER_POOL_CONNECTIONS).await
    } else {
        plexspaces_db::connect_sqlite_pool(options, USER_POOL_CONNECTIONS).await
    };
    Ok(pool?)
}

/// Connections of the user database pool (an in-memory database always gets one).
const USER_POOL_CONNECTIONS: u32 = 5;

/// Parses the connection string. The error carries no part of the string: it may hold
/// credentials (docs/security.md, "Reserved tenant names").
fn open_options(
    connection_string: &str,
) -> Result<sqlx::sqlite::SqliteConnectOptions, UserPoolError> {
    use std::str::FromStr;

    // The sqlx parser takes any other text as a file name, so the scheme is checked first.
    if !connection_string.starts_with("sqlite:") {
        return Err(UserPoolError::NotSqlite);
    }
    sqlx::sqlite::SqliteConnectOptions::from_str(connection_string)
        .map_err(|_| UserPoolError::NotSqlite)
}

/// Why the user database cannot be opened.
#[derive(Debug, thiserror::Error)]
enum UserPoolError {
    /// The shared database connection string is not a SQLite URL.
    #[error("the shared database connection string is not a SQLite URL")]
    NotSqlite,
    /// The database was reachable in form but could not be opened or migrated.
    #[error("the shared database cannot be opened or migrated: {0}")]
    Open(#[from] plexspaces_db::PoolError),
}

/// The outcome of a user database that cannot be opened: fatal with authentication on, since
/// tokens and tenants cannot be checked without it; a warning with authentication off
/// (docs/security.md, "Reserved tenant names").
fn user_pool_failure(auth_enabled: bool, error: &UserPoolError) -> Result<(), NodeError> {
    if auth_enabled {
        tracing::error!(%error, "UserService database unavailable with authentication enabled");
        return Err(NodeError::ConfigError(format!(
            "authentication is enabled but the user database cannot be opened: {error}"
        )));
    }
    tracing::warn!(%error, "UserService unavailable: failed to connect to database");
    Ok(())
}

/// Whether the user service can run on `pool`. A stored tenant row with a reserved or invalid
/// name stops the node start whatever the authentication mode. A schema that cannot be read
/// (the operator did not migrate) stops it only with authentication on; with it off the user
/// service is skipped with a warning (docs/security.md, "Reserved tenant names").
async fn user_schema_usable(
    pool: &sqlx::SqlitePool,
    auth_enabled: bool,
) -> Result<bool, NodeError> {
    use plexspaces_services::user_service::{refuse_reserved_tenant_rows, TenantRepositoryError};

    let checked = match probe_user_tables(pool).await {
        Ok(()) => refuse_reserved_tenant_rows(pool.clone(), auth_enabled).await,
        Err(error) => Err(TenantRepositoryError::Database(error.to_string())),
    };
    match checked {
        Ok(()) => Ok(true),
        Err(TenantRepositoryError::Database(error)) if !auth_enabled => {
            tracing::warn!(%error, "UserService skipped: the user database schema is not readable");
            Ok(false)
        }
        Err(e) => Err(NodeError::ConfigError(e.to_string())),
    }
}

/// Reads one row of each table the user service uses (`users`, `tenants`, `api_tokens`), so a
/// partly migrated database is found at start instead of at the first request.
async fn probe_user_tables(pool: &sqlx::SqlitePool) -> Result<(), sqlx::Error> {
    for probe in [
        "SELECT 1 FROM users LIMIT 1",
        "SELECT 1 FROM tenants LIMIT 1",
        "SELECT 1 FROM api_tokens LIMIT 1",
    ] {
        sqlx::query(probe).fetch_optional(pool).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::StatusCode;

    #[test]
    fn only_the_module_services_are_registered_with_a_module_sized_limit() {
        use plexspaces_proto::application::v1::application_deploy_service_server::ApplicationDeployServiceServer;
        use plexspaces_proto::application::v1::application_service_server::ApplicationServiceServer;
        #[cfg(feature = "wasm")]
        use plexspaces_proto::wasm::v1::wasm_runtime_service_server::WasmRuntimeServiceServer;
        use plexspaces_services::application_service::{
            ApplicationDeployServiceImpl, ApplicationServiceImpl,
        };

        let module = crate::grpc_auth::policy_for(
            "/plexspaces.application.v1.ApplicationDeployService/DeployApplication",
        )
        .expect("deploy is classified")
        .max_request_bytes;
        assert_eq!(
            limit_of_type::<ApplicationDeployServiceServer<ApplicationDeployServiceImpl>>(),
            module
        );
        #[cfg(feature = "wasm")]
        assert_eq!(
            limit_of_type::<
                WasmRuntimeServiceServer<
                    plexspaces_wasm_runtime::grpc_service::WasmRuntimeServiceImpl,
                >,
            >(),
            module
        );
        assert_eq!(
            limit_of_type::<ApplicationServiceServer<ApplicationServiceImpl>>(),
            5 * 1024 * 1024
        );
    }

    async fn has_tenants_table(pool: &sqlx::SqlitePool) -> bool {
        sqlx::query("SELECT 1 FROM tenants LIMIT 1")
            .fetch_optional(pool)
            .await
            .is_ok()
    }

    fn file_url(dir: &tempfile::TempDir) -> String {
        format!("sqlite:{}", dir.path().join("users.db").display())
    }

    #[tokio::test]
    async fn auto_migrate_creates_the_schema() {
        let dir = tempfile::tempdir().unwrap();
        let pool = open_user_pool(&file_url(&dir), true).await.unwrap();
        assert!(has_tenants_table(&pool).await);
    }

    #[tokio::test]
    async fn without_auto_migrate_the_schema_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let pool = open_user_pool(&file_url(&dir), false).await.unwrap();
        assert!(!has_tenants_table(&pool).await);
    }

    #[tokio::test]
    async fn an_in_memory_database_always_migrates() {
        let pool = open_user_pool("sqlite::memory:", false).await.unwrap();
        assert!(has_tenants_table(&pool).await);
    }

    #[tokio::test]
    async fn a_connection_string_that_is_not_sqlite_is_an_error() {
        let error = open_user_pool("postgres://localhost/db", true)
            .await
            .unwrap_err();
        assert!(matches!(error, UserPoolError::NotSqlite), "{error:?}");
    }

    /// The status and `grpc-status` of `GET path` on the sealed server (a tonic health service
    /// and no HTTP routes), with `authorization` when given and the gRPC content type when `grpc`.
    async fn sealed_answer(
        key: &Arc<JwtKeyPair>,
        path: &str,
        authorization: Option<&str>,
        grpc: bool,
    ) -> (StatusCode, String) {
        use crate::http_gateway::test_support::request;
        use tower::ServiceExt;

        let (_reporter, health) = tonic_health::server::health_reporter();
        let builder =
            GrpcHttpServerBuilder::new("127.0.0.1:0".parse().unwrap()).grpc_service(health);
        let state = crate::grpc_auth::GrpcAuthState {
            policies: crate::grpc_auth::AccessPolicies::default(),
            auth_disabled: false,
            jwt_key_pair: Some(key.clone()),
            token_repo: None,
            clock: Arc::new(plexspaces_common::SystemClock),
        };
        let (_listener, router) = Node::seal_grpc_http_server(
            builder,
            axum::Router::new(),
            state,
            Vec::new(),
            None,
            None,
        )
        .await
        .unwrap();
        let mut request = request("GET", path, authorization, None);
        if grpc {
            request.headers_mut().insert(
                axum::http::header::CONTENT_TYPE,
                axum::http::HeaderValue::from_static("application/grpc"),
            );
        }
        let response = router.oneshot(request).await.unwrap();
        let grpc_status = response
            .headers()
            .get("grpc-status")
            .and_then(|value| value.to_str().ok())
            .unwrap_or("-")
            .to_string();
        (response.status(), grpc_status)
    }

    /// A plain HTTP request to an unknown URL is a 404 whatever its credential; a gRPC request
    /// to an unclassified method is refused by the guard before the credential is looked at
    /// (docs/security.md, "HTTP gateway").
    #[tokio::test]
    async fn an_unknown_path_is_a_404_for_http_and_the_grpc_guard_for_grpc() {
        use crate::http_gateway::test_support::{bearer, test_key};

        let key = test_key();
        let valid = bearer(&key, false);
        for authorization in [None, Some("Bearer not-a-token"), Some(valid.as_str())] {
            let plain = sealed_answer(&key, "/no/such/route", authorization, false).await;
            assert_eq!(
                plain,
                (StatusCode::NOT_FOUND, "-".to_string()),
                "{authorization:?}"
            );
            // A gRPC refusal is HTTP 200 with the status in `grpc-status` (7: permission denied),
            // the same with no token, a bad one and a valid one: no credential oracle.
            let grpc = sealed_answer(&key, "/no/such/route", authorization, true).await;
            assert_eq!(grpc, (StatusCode::OK, "7".to_string()), "{authorization:?}");
        }
    }

    #[tokio::test]
    async fn an_unmigrated_database_without_authentication_does_not_stop_the_node_start() {
        let dir = tempfile::tempdir().unwrap();
        let pool = open_user_pool(&file_url(&dir), false).await.unwrap();

        let usable = user_schema_usable(&pool, false).await;

        assert!(matches!(usable, Ok(false)), "{usable:?}");
    }

    #[tokio::test]
    async fn an_unmigrated_database_with_authentication_stops_the_node_start() {
        let dir = tempfile::tempdir().unwrap();
        let pool = open_user_pool(&file_url(&dir), false).await.unwrap();

        let usable = user_schema_usable(&pool, true).await;

        assert!(
            matches!(usable, Err(NodeError::ConfigError(_))),
            "{usable:?}"
        );
    }

    #[tokio::test]
    async fn a_migrated_database_is_usable_with_or_without_authentication() {
        let pool = open_user_pool("sqlite::memory:", false).await.unwrap();

        assert!(matches!(user_schema_usable(&pool, true).await, Ok(true)));
        assert!(matches!(user_schema_usable(&pool, false).await, Ok(true)));
    }

    /// A database that has the `tenants` table only: the `users` and `api_tokens` reads would fail.
    async fn tenants_only_pool() -> sqlx::SqlitePool {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::query(
            "CREATE TABLE tenants (tenant_id TEXT PRIMARY KEY, slug TEXT, display_name TEXT, \
             created_at INTEGER)",
        )
        .execute(&pool)
        .await
        .unwrap();
        pool
    }

    #[tokio::test]
    async fn a_database_missing_the_users_or_token_table_is_not_usable() {
        let pool = tenants_only_pool().await;

        let without_auth = user_schema_usable(&pool, false).await;
        let with_auth = user_schema_usable(&pool, true).await;

        assert!(matches!(without_auth, Ok(false)), "{without_auth:?}");
        assert!(
            matches!(with_auth, Err(NodeError::ConfigError(_))),
            "{with_auth:?}"
        );
    }

    #[tokio::test]
    async fn a_reserved_tenant_row_stops_the_node_start_even_without_authentication() {
        let pool = open_user_pool("sqlite::memory:", false).await.unwrap();
        sqlx::query(
            "INSERT INTO tenants (tenant_id, slug, display_name, created_at) \
             VALUES ('t1', 'system', 'System', 0)",
        )
        .execute(&pool)
        .await
        .unwrap();

        let usable = user_schema_usable(&pool, false).await;

        assert!(
            matches!(usable, Err(NodeError::ConfigError(_))),
            "{usable:?}"
        );
    }

    #[test]
    fn a_failed_user_database_is_fatal_only_with_authentication_on() {
        assert!(matches!(
            user_pool_failure(true, &UserPoolError::NotSqlite),
            Err(NodeError::ConfigError(_))
        ));
        assert!(user_pool_failure(false, &UserPoolError::NotSqlite).is_ok());
    }

    #[tokio::test]
    async fn a_rejected_connection_string_is_not_echoed_in_the_error() {
        for secret in [
            "postgres://admin:hunter2@db.internal/users",
            "sqlite://admin:hunter2@db.internal:notaport/users",
        ] {
            let error = open_user_pool(secret, true).await.unwrap_err();

            assert!(!error.to_string().contains("hunter2"), "{error}");
            assert!(!format!("{error:?}").contains("hunter2"), "{error:?}");
        }
    }
}
