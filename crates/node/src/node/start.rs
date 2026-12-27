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

//! The startup sequence of a node: [`Node::start`] and the steps it is made of.
//!
//! `start` only fixes the order; each step lives in the module that owns its concern. The order
//! is load-bearing:
//! - the node token source is installed (in `bootstrap_node_auth`) before any outbound call, and
//!   unsafe authentication setups are refused before the node serves;
//! - the node registers in the `NodeRegistry` before heartbeats start;
//! - the health service exists before the gRPC services that report to it;
//! - every gRPC service must have an access policy before the server is built;
//! - WASM applications are deployed only once the server is ready to accept requests;
//! - the node is marked ready (`Node::wait_ready`, see `readiness.rs`) right before the serve
//!   future is awaited, when every listener is bound.

use super::definition::Node;
use super::error::NodeError;
use super::grpc_server::UserServiceWiring;
use super::grpc_services::{GrpcServices, SharedServices};
use super::http_assembly::HttpGatewayInputs;
use crate::http_serve::ServeLimits;
use futures::future::{BoxFuture, FutureExt, Shared};
use plexspaces_actor::ServiceLocator as _;
use plexspaces_grpc_middleware::JwtKeyPair;
use std::future::Future;
use std::sync::Arc;

/// What both public listeners (the main port and the blob REST port) share: when they stop
/// accepting, which counter the shutdown drain reads, and their connection limits.
#[derive(Clone)]
pub(super) struct ListenerControl {
    /// Completes when quiesce stops the listeners.
    pub(super) stop: Shared<BoxFuture<'static, ()>>,
    pub(super) in_flight: Arc<plexspaces_actor::InFlightRequests>,
    pub(super) limits: ServeLimits,
    /// The TLS the listeners terminate (`runtime.security.mtls.inbound_tls_mode`); `None` is
    /// plain TCP.
    pub(super) tls: Option<crate::http_serve::ReloadableAcceptor>,
}

/// What startup resolves before any service exists and later steps keep needing.
struct StartupContext {
    /// Which services this node starts (`runtime.services`).
    services: super::services_profile::ResolvedServices,
    auth_disabled: bool,
    jwt_key_pair: Option<Arc<JwtKeyPair>>,
    addr: std::net::SocketAddr,
    blob_service: Option<Arc<plexspaces_blob::BlobService>>,
    /// The node's one failed-auth limiter, shared by the main and the blob REST listener;
    /// `None` with authentication off.
    failed_auth: Option<crate::failed_auth_limiter::FailedAuthGuard>,
}

/// The bound server, ready to serve.
struct AssembledServer {
    listener: tokio::net::TcpListener,
    app: axum::Router,
    /// Algorithm and key id of the JWT key, for the startup log.
    jwt_summary: String,
    oidc_enabled: bool,
    /// Flushed after the node stopped serving.
    tracer: Option<Arc<super::grpc_tracing::GrpcTracer>>,
}

/// What the serve step needs, ready when the listener is bound.
struct ServingParts {
    listener: tokio::net::TcpListener,
    app: axum::Router,
    control: ListenerControl,
    /// Flushed after the node stopped serving.
    tracer: Option<Arc<super::grpc_tracing::GrpcTracer>>,
}

/// What `prepare_to_serve` readied.
enum Prepared {
    /// A listener is bound: serve until the shutdown.
    Listening(ServingParts),
    /// A node with no listener (`runtime.services`): its one session is up or being redialled, and
    /// there is nothing to serve.
    Worker,
}

impl Node {
    /// Start the node with gRPC server for both ActorService and TupleSpaceService
    ///
    /// Starts all node services:
    /// - gRPC server for ActorService (remote actor messaging)
    /// - gRPC server for TupleSpaceService (distributed TupleSpace)
    /// - Blob service (S3-compatible object storage)
    /// - Heartbeat task for node health monitoring
    /// - Announces node availability in TupleSpace
    /// - Registers SIGTERM/SIGINT handlers for graceful shutdown
    ///
    /// ## Release Config Loading
    /// If release config is not already set (via `set_release_spec()`), this method will:
    /// 1. Check `PLEXSPACES_RELEASE_CONFIG_PATH` environment variable
    /// 2. Check `release.yaml` in current directory
    /// 3. If found, load and set ReleaseSpec on the node
    ///
    /// ## Graceful Shutdown
    /// When SIGTERM or SIGINT is received:
    /// 1. Runs `shutdown()` (see `shutdown.rs`): NOT_SERVING, then the listener stops accepting
    ///    while accepted requests drain
    /// 2. Stops all applications within the grace period (their actors drain their mailboxes)
    /// 3. Unregisters the node and closes channels
    /// 4. Returns once the sequence ended
    ///
    /// ## Readiness and shutdown during startup
    /// [`Node::wait_ready`] resolves once the listeners are bound and the node serves. A
    /// shutdown requested while the node is still starting cancels the startup at its next
    /// `.await` and `start` returns `Ok(())` once the shutdown has finished, without ever
    /// serving; the shutdown sequence itself runs as usual (see `shutdown.rs`).
    ///
    /// Design decision: the startup steps are not undone when they are cancelled. The shutdown
    /// sequence stops what it finds (applications, tasks already spawned, the node
    /// registration at its end), and a step cancelled in the middle leaves nothing the process
    /// exit does not remove. One narrow window remains: a task spawned by the step that was
    /// running when the shutdown began can start just after the shutdown stopped its kind of
    /// task. Rejected alternatives: finishing the startup before honouring the shutdown (the
    /// old behaviour, a node that keeps initializing until it serves, then stops), and a
    /// rollback for every startup step (a second teardown path next to the shutdown stages).
    ///
    /// Runs until a shutdown signal arrives, so it returns only after shutdown or a startup failure.
    pub async fn start(self: Arc<Self>) -> Result<(), NodeError> {
        let _ends_startup = self.startup_guard();
        let prepared = tokio::select! {
            biased;
            () = self.shutdown_begun() => None,
            prepared = self.prepare_to_serve() => Some(prepared),
        };
        let prepared = match prepared {
            Some(Ok(prepared)) => prepared,
            Some(Err(error)) => {
                self.end_startup(&format!("startup failed: {error}"));
                return Err(error);
            }
            None => {
                self.end_startup("a shutdown began before the node was ready");
                // The node is not done before its shutdown is; the result is the caller's to ask
                // (`shutdown_result`).
                let _ = self.wait_until_shut_down().await;
                return Ok(());
            }
        };
        self.mark_ready();
        match prepared {
            Prepared::Listening(serving) => {
                Self::serve(
                    serving.listener,
                    serving.app,
                    serving.control,
                    self.clone().until_shut_down(),
                )
                .await;
                if let Some(tracer) = serving.tracer {
                    tracer.shutdown().await;
                }
            }
            Prepared::Worker => self.clone().until_shut_down().await,
        }
        Ok(())
    }

    /// Everything before the serve step: services, the bound listener, the router.
    async fn prepare_to_serve(self: &Arc<Self>) -> Result<Prepared, NodeError> {
        let startup = self.begin_startup().await?;

        self.ensure_actor_service_registered().await;
        self.start_actor_registry_maintenance().await?;
        let scheduling_service = self.start_scheduling().await?;
        self.start_outbox().await?;
        self.start_tasks().await?;

        let listener_stop = self.install_listener_stop().await;

        let health_reporter = self.create_health_reporter().await;
        let reloader = if startup.services.listener {
            self.inbound_tls().await?
        } else {
            None
        };
        let control = ListenerControl {
            stop: listener_stop,
            in_flight: health_reporter.in_flight_requests(),
            limits: self.serve_limits().await,
            tls: reloader.as_ref().map(|(_, acceptor)| acceptor.clone()),
        };
        let (services, shared) = self
            .create_grpc_services(&health_reporter, scheduling_service)
            .await?;
        // After `create_grpc_services` registered every readiness checker, so the first run
        // covers them all and registration never has to wake the evaluator.
        // `mark_startup_complete` (inside) already awaited a refresh of its own.
        self.start_health_evaluator(health_reporter.clone());
        if !startup.services.listener {
            // No port: the node's one link is the session it opens to its leader.
            self.start_ws_transport(&shared.actor, startup.auth_disabled)
                .await?;
            tracing::info!(node_id = %self.id, "node started without a listener; reachable through its gateway session only");
            return Ok(Prepared::Worker);
        }
        let server = self
            .assemble_server(&startup, services, &shared, &control)
            .await?;
        // After assembly: a startup that failed above must not leave a reload task behind.
        if let Some((reloader, _)) = reloader {
            tokio::spawn(reloader.run(control.stop.clone()));
        }

        // What the connection manager really uses, not what the environment asks for: missing
        // certificate files or a load failure leave it on plaintext.
        let mtls_outbound = self
            .service_locator
            .get_grpc_connection_manager()
            .await
            .is_some_and(|connections| connections.has_mtls());
        self.log_initialization_complete(&server, startup.addr, &shared, mtls_outbound);

        if let Some(wasm_apps_dir_str) = self.wasm_apps_directory().await {
            #[cfg(feature = "wasm")]
            self.spawn_wasm_apps_auto_deploy(
                wasm_apps_dir_str,
                shared.node.clone() as Arc<dyn plexspaces_actor::NodeConnectivity>,
            )
            .await?;
            #[cfg(not(feature = "wasm"))]
            tracing::warn!(
                wasm_apps_directory = %wasm_apps_dir_str,
                "wasm_apps_directory is configured but this node is built without the `wasm` \
                 feature; no applications are deployed from it"
            );
        }

        // Every request of the single-port server, gRPC and HTTP, is counted for the shutdown
        // drain and the queue depth readiness input.
        let app = super::in_flight_layer::count_in_flight_requests(
            server.app,
            health_reporter.in_flight_requests(),
        );
        // gRPC server metrics: outside the in-flight layer so a call is measured from the moment
        // the node accepts it, and inside the limiter so a refused call is not a handled call.
        let app = super::grpc_metrics_layer::record_grpc_metrics(
            app,
            crate::grpc_auth::classified_paths().map(String::from),
            crate::grpc_auth::streaming_methods(),
            server.tracer.is_some(),
        );
        // Outside the in-flight count: a request the limiter refuses never reaches a handler
        // that a shutdown would wait for, and it carries no CORS headers (docs/security.md,
        // "Failed-auth limiter").
        let app = match &startup.failed_auth {
            Some(guard) => crate::failed_auth_limiter::limit_failed_auth(app, guard),
            None => app,
        };
        Ok(Prepared::Listening(ServingParts {
            listener: server.listener,
            app,
            control,
            tracer: server.tracer,
        }))
    }

    /// The failed-auth limiter, keyed by the proxies of `SecurityConfig.trusted_proxies`.
    /// Warns once when none are configured: behind a load balancer every client then shares the
    /// balancer's address.
    async fn failed_auth_guard(
        &self,
    ) -> Result<crate::failed_auth_limiter::FailedAuthGuard, NodeError> {
        let entries = self
            .service_locator
            .get_runtime_config()
            .await
            .and_then(|runtime| runtime.security)
            .map(|security| security.trusted_proxies)
            .unwrap_or_default();
        let proxies = plexspaces_common::TrustedProxies::parse(&entries)
            .map_err(|e| NodeError::ConfigError(format!("trusted_proxies: {e}")))?;
        let guard =
            crate::failed_auth_limiter::FailedAuthGuard::new(self.service_locator.clock(), proxies);
        if let Some(warning) = guard.startup_warning() {
            tracing::warn!("{warning}");
        }
        Ok(guard)
    }

    /// Everything that must be in place before any service is created: authentication, release
    /// applications, registration in the node registry, the periodic tasks, and blob storage.
    async fn begin_startup(self: &Arc<Self>) -> Result<StartupContext, NodeError> {
        // Resolve the JWT key once, refuse to run an unsafe auth setup, and give the connection
        // manager its node credentials before anything can call a peer.
        let (auth_disabled, jwt_key_pair) = self.prepare_startup().await?;

        self.auto_start_release_applications().await;

        // Register the node in NodeRegistry before starting heartbeats so it is
        // immediately visible to placement and discovery.
        self.register_in_node_registry().await?;
        // After registering, so this node is itself a live owner; before any thin client connects.
        self.sweep_orphaned_thin_nodes().await;
        let heartbeat_interval = self.spawn_heartbeat_task();
        self.spawn_actor_liveness_task(heartbeat_interval);
        self.start_stale_node_scan(heartbeat_interval);
        // The virtual actor manager and the actor factory exist after `prepare_startup`.
        self.start_idle_timeout_monitor();

        let services = self.resolved_services().await?;
        let addr = self.parse_listen_addr()?;

        // Optional; the node starts without blob storage if init fails, or when `runtime.services`
        // turns it off
        let blob_service = if services.blob {
            self.init_optional_blob_service().await
        } else {
            None
        };
        if let Some(service) = &blob_service {
            self.start_blob_reaper(service.clone());
        }
        let failed_auth = if auth_disabled {
            None
        } else {
            Some(self.failed_auth_guard().await?)
        };
        Ok(StartupContext {
            services,
            auth_disabled,
            jwt_key_pair,
            addr,
            blob_service,
            failed_auth,
        })
    }

    /// Builds the single-port server: gRPC services, user service, blob REST, HTTP routes, and
    /// the access policy check over all of them.
    async fn assemble_server(
        &self,
        startup: &StartupContext,
        services: GrpcServices,
        shared: &SharedServices,
        control: &ListenerControl,
    ) -> Result<AssembledServer, NodeError> {
        let StartupContext {
            auth_disabled,
            jwt_key_pair,
            addr,
            blob_service,
            ..
        } = startup;
        let compression = services.compression.clone();
        let builder = self
            .build_grpc_server(*addr, services, blob_service.as_ref())
            .await;
        let (builder, user_wiring) = self
            .register_user_service(builder, &compression, jwt_key_pair)
            .await?;
        let (builder, policies, embedder_routes) = self.mount_embedder_services(builder)?;
        self.wire_dashboard_tenants(shared, &user_wiring).await;

        let token_repo = user_wiring
            .auth_route_state
            .as_ref()
            .map(|s| s.token_repo.clone());
        let grpc_auth = self.grpc_auth_state(startup, token_repo.clone(), policies);

        let node_connectivity = shared.node.clone() as Arc<dyn plexspaces_actor::NodeConnectivity>;
        self.start_peer_and_blob_access(startup, &node_connectivity, token_repo.clone(), control)
            .await;

        let http_routes = self
            .assemble_http_routes(HttpGatewayInputs {
                actor_service: shared.actor.clone(),
                application: shared.application.clone(),
                node_service: shared.node.clone(),
                metrics: shared.metrics.clone(),
                auth_disabled: *auth_disabled,
                jwt_key_pair: jwt_key_pair.clone(),
                auth_route_state: user_wiring.auth_route_state,
                token_repo,
                tracing_control: shared.tracing_control.clone(),
                dashboard_http: shared.dashboard_http.clone(),
                policies: grpc_auth.policies.clone(),
                embedder_routes,
            })
            .await?;

        let cors_allowed_origins = self.cors_allowed_origins().await;
        let rate_limit = self.tenant_rate_limiter().await;
        let tracer = self.grpc_tracer().await?;
        let (listener, app) = Self::seal_grpc_http_server(
            builder,
            http_routes,
            grpc_auth,
            cors_allowed_origins,
            rate_limit,
            tracer.clone(),
        )
        .await?;
        Ok(AssembledServer {
            listener,
            app,
            jwt_summary: user_wiring.jwt_summary,
            oidc_enabled: user_wiring.oidc_enabled,
            tracer,
        })
    }

    /// What the gRPC authentication layer needs to authenticate a call.
    fn grpc_auth_state(
        &self,
        startup: &StartupContext,
        token_repo: Option<Arc<dyn plexspaces_services::user_service::ApiTokenRepository>>,
        policies: crate::grpc_auth::AccessPolicies,
    ) -> crate::grpc_auth::GrpcAuthState {
        crate::grpc_auth::GrpcAuthState {
            policies,
            auth_disabled: startup.auth_disabled,
            jwt_key_pair: startup.jwt_key_pair.clone(),
            token_repo,
            clock: self.service_locator.clock(),
        }
    }

    /// Connects to the cluster seed nodes (non-blocking; the node is already listening) and
    /// serves the blob REST endpoints behind the node's HTTP authentication.
    async fn start_peer_and_blob_access(
        &self,
        startup: &StartupContext,
        node_connectivity: &Arc<dyn plexspaces_actor::NodeConnectivity>,
        token_repo: Option<Arc<dyn plexspaces_services::user_service::ApiTokenRepository>>,
        control: &ListenerControl,
    ) {
        if startup.services.swim {
            self.spawn_seed_node_connection(node_connectivity.clone());
            self.start_swim_probing().await;
        }

        let _blob_http_handle = self
            .start_blob_http_server(
                startup.blob_service.as_ref(),
                crate::blob_http_router::BlobHttpAuth {
                    auth_disabled: startup.auth_disabled,
                    jwt_key_pair: startup.jwt_key_pair.clone(),
                    token_repo,
                },
                startup.failed_auth.as_ref(),
                control,
            )
            .await;
    }

    /// Prepares the node for startup: database drivers, start time, services, the application
    /// manager's node context, the release config, and the authentication setup.
    async fn prepare_startup(self: &Arc<Self>) -> Result<super::auth::AuthSnapshot, NodeError> {
        // A thin worker's id is the thin id its leader gives the session, by construction
        // (`NodeBuilder`); any other node must stay out of that namespace.
        if self.gateway_config().await.is_none() {
            super::config::validate_full_node_id(self.id.as_str())?;
        }
        // Install sqlx::any default drivers before any database operations
        sqlx::any::install_default_drivers();

        // Record start time for uptime calculation
        {
            let mut start_time = self.start_time.write().await;
            *start_time = Some(tokio::time::Instant::now());
        }

        // Initialize services if not already done (idempotent)
        self.initialize_services().await?;

        // Set node context for application manager
        self.application_manager
            .set_node_context(self.clone())
            .await;

        self.load_release_config_if_unset().await;
        self.warn_on_risky_shutdown_limits().await;
        // The security config must be final before the authentication snapshot is taken from it.
        self.register_runtime_and_security_config().await?;
        self.bootstrap_node_auth().await
    }

    fn parse_listen_addr(&self) -> Result<std::net::SocketAddr, NodeError> {
        self.config
            .listen_addr
            .parse()
            .map_err(|e| NodeError::ConfigError(format!("Invalid listen address: {}", e)))
    }

    /// Wire tenant_repo into the dashboard service for accurate tenant count.
    async fn wire_dashboard_tenants(
        &self,
        shared: &SharedServices,
        user_wiring: &UserServiceWiring,
    ) {
        if let (Some(auth_state), Some(http_dash)) =
            (&user_wiring.auth_route_state, &shared.dashboard_http)
        {
            http_dash
                .set_tenant_repo(auth_state.tenant_repo.clone())
                .await;
        }
    }

    fn log_initialization_complete(
        &self,
        server: &AssembledServer,
        configured_addr: std::net::SocketAddr,
        shared: &SharedServices,
        mtls_outbound: bool,
    ) {
        let effective_addr = server.listener.local_addr().unwrap_or(configured_addr);
        let jwt_summary = &server.jwt_summary;
        let oidc_enabled = server.oidc_enabled;
        let blob_port = super::config::resolve_blob_http_port(&self.config);
        tracing::info!(
            node = %self.id.as_str(),
            addr = %effective_addr,
            blob_http_port = blob_port,
            mtls_outbound = mtls_outbound,
            jwt = %jwt_summary,
            oidc = oidc_enabled,
            health_checkers = shared.startup_health_checkers,
            "Node initialization complete"
        );
    }

    /// Installs the channel `signal_server_shutdown` uses at quiesce, and returns the future that
    /// completes then: the server stops accepting connections when it does. The sender being
    /// dropped completes it too, so a node that is gone does not keep a listener.
    async fn install_listener_stop(self: &Arc<Self>) -> Shared<BoxFuture<'static, ()>> {
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel();
        *self.shutdown_tx.write().await = Some(stop_tx);
        async move {
            let _ = stop_rx.await;
        }
        .boxed()
        .shared()
    }

    /// Completes when the node has been shut down, whoever started it: a SIGTERM/SIGINT starts
    /// the sequence here with the limits of the release config; a programmatic `shutdown()` has
    /// already started it and this only waits (its caller gets the result).
    ///
    /// The signal handlers are registered when the future is first polled, i.e. when the server
    /// starts serving.
    async fn until_shut_down(self: Arc<Self>) {
        tokio::select! {
            _ = Self::wait_for_signal(self.id.as_str()) => {
                tracing::warn!("Node {}: Initiating graceful shutdown...", self.id.as_str());
                if let Err(e) = self.shutdown_with_configured_limits().await {
                    tracing::warn!("Node {}: Shutdown error: {}", self.id.as_str(), e);
                }
            }
            _ = self.wait_until_shut_down() => {}
        }
    }

    /// Waits for SIGTERM or SIGINT.
    #[cfg(unix)]
    async fn wait_for_signal(node_id: &str) {
        let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("Failed to register SIGTERM handler");
        let mut sigint = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
            .expect("Failed to register SIGINT handler");

        tokio::select! {
            _ = sigterm.recv() => {
                tracing::warn!("Node {}: Received SIGTERM", node_id);
            }
            _ = sigint.recv() => {
                tracing::warn!("Node {}: Received SIGINT (Ctrl+C)", node_id);
            }
        }
    }

    /// Windows: Only support Ctrl+C
    #[cfg(not(unix))]
    async fn wait_for_signal(node_id: &str) {
        let _ = tokio::signal::ctrl_c().await;
        tracing::warn!("Node {}: Received Ctrl+C", node_id);
    }

    /// Serves HTTP and gRPC on the listener until `shut_down` completes.
    ///
    /// `control.stop` completing (at quiesce) only stops the accepting: connections already
    /// open, with the requests in them, run on and are waited for by the drain stage. The serve
    /// future ends when `shut_down` completes, the end of the whole sequence, which bounds the
    /// wait for connections that never close (streams). Design decision: graceful shutdown of the
    /// accept loop, not dropping the serve future at quiesce, so the in-flight requests are not
    /// cut off while the drain stage waits for them. Rejected alternative: ending `serve` at
    /// the signal, which closed every connection before the drain and left it nothing to wait
    /// for.
    ///
    /// The listener is plain TCP unless `runtime.security.mtls.inbound_tls_mode` is TLS or mutual
    /// TLS (`control.tls`): then the accept loop terminates it (docs/security.md). Outbound mTLS to
    /// peer nodes is separate (`GrpcConnectionManager::with_mtls`).
    async fn serve(
        listener: tokio::net::TcpListener,
        app: axum::Router,
        control: ListenerControl,
        shut_down: impl Future<Output = ()>,
    ) {
        let serving = crate::http_serve::serve_connections(
            listener,
            app,
            control.limits,
            control.tls,
            control.stop,
        );
        tokio::pin!(serving, shut_down);
        tokio::select! {
            () = &mut serving => {
                // The listener is closed and every connection finished: only the rest of the
                // sequence (applications, teardown) is left, and the node is not done before it.
                shut_down.await;
            }
            _ = &mut shut_down => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use plexspaces_test_utils::wait::HANG_GUARD;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;
    use tokio::sync::{oneshot, Notify};

    /// A server whose only route holds its request until `release` is notified, and the handles
    /// to drive it: stop the listener, end the sequence, learn that the handler started.
    struct Harness {
        addr: std::net::SocketAddr,
        started: Arc<Notify>,
        release: Arc<Notify>,
        stop_listener: oneshot::Sender<()>,
        end_sequence: oneshot::Sender<()>,
        server: tokio::task::JoinHandle<()>,
    }

    /// The listener control of a test server: it stops when `stop_rx` completes.
    fn control(stop_rx: oneshot::Receiver<()>) -> ListenerControl {
        ListenerControl {
            stop: async move {
                let _ = stop_rx.await;
            }
            .boxed()
            .shared(),
            in_flight: Arc::default(),
            limits: ServeLimits::default(),
            tls: None,
        }
    }

    async fn harness() -> Harness {
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let app = axum::Router::new().route(
            "/",
            axum::routing::get({
                let (started, release) = (started.clone(), release.clone());
                move || async move {
                    started.notify_one();
                    release.notified().await;
                    "done"
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop_listener, stop_rx) = oneshot::channel::<()>();
        let (end_sequence, end_rx) = oneshot::channel::<()>();
        let server = tokio::spawn(Node::serve(listener, app, control(stop_rx), async move {
            let _ = end_rx.await;
        }));
        Harness {
            addr,
            started,
            release,
            stop_listener,
            end_sequence,
            server,
        }
    }

    /// Sends a request whose handler has started when this returns; the connection is returned
    /// so the response can be read later.
    async fn request_in_flight(harness: &Harness) -> TcpStream {
        let mut client = TcpStream::connect(harness.addr).await.unwrap();
        client
            .write_all(b"GET / HTTP/1.1\r\nHost: node\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        tokio::time::timeout(HANG_GUARD, harness.started.notified())
            .await
            .expect("the handler must start");
        client
    }

    /// Connects until the listener refuses. The listener closes some time after the stop signal,
    /// and a connection made before is only dropped, so this loops on the outcome, not a delay.
    async fn wait_until_refused(addr: std::net::SocketAddr) {
        tokio::time::timeout(HANG_GUARD, async {
            while TcpStream::connect(addr).await.is_ok() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the listener must stop accepting");
    }

    #[tokio::test]
    async fn stopping_the_listener_refuses_new_connections_and_lets_the_request_in_flight_finish() {
        let (harness, mut client) = request_in_flight_harness().await;

        harness.stop_listener.send(()).unwrap();
        wait_until_refused(harness.addr).await;
        assert!(
            !harness.server.is_finished(),
            "the request in flight keeps the server up"
        );

        harness.release.notify_one();
        let mut response = String::new();
        tokio::time::timeout(HANG_GUARD, client.read_to_string(&mut response))
            .await
            .expect("the response must arrive")
            .unwrap();
        assert!(
            response.starts_with("HTTP/1.1 200") && response.ends_with("done"),
            "{response}"
        );

        // Connections are closed; only the end of the sequence is awaited.
        harness.end_sequence.send(()).unwrap();
        tokio::time::timeout(HANG_GUARD, harness.server)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn the_server_ends_with_the_sequence_even_when_a_request_never_finishes() {
        let (harness, _client) = request_in_flight_harness().await;

        harness.stop_listener.send(()).unwrap();
        wait_until_refused(harness.addr).await;
        harness.end_sequence.send(()).unwrap();

        tokio::time::timeout(HANG_GUARD, harness.server)
            .await
            .unwrap()
            .unwrap();
    }

    async fn request_in_flight_harness() -> (Harness, TcpStream) {
        let harness = harness().await;
        let client = request_in_flight(&harness).await;
        (harness, client)
    }

    /// The plain-TCP serve branch hands the limiter the peer address: a loopback peer that is a
    /// trusted proxy is keyed by its forwarded client, which the layer can only know with the
    /// connection's peer address.
    /// A route that answers 401 with the counted marker, behind the limiter that trusts the
    /// loopback proxy.
    fn limited_bad_token_app() -> axum::Router {
        let bad_token = axum::Router::new().route(
            "/",
            axum::routing::get(|| async {
                let mut response = axum::response::Response::new(axum::body::Body::empty());
                *response.status_mut() = axum::http::StatusCode::UNAUTHORIZED;
                response
                    .extensions_mut()
                    .insert(plexspaces_common::CountedAuthFailure);
                response
            }),
        );
        let proxies = plexspaces_common::TrustedProxies::parse(&["127.0.0.1".to_string()]).unwrap();
        let guard = crate::failed_auth_limiter::FailedAuthGuard::new(
            Arc::new(plexspaces_common::ManualClock::new()),
            proxies,
        );
        crate::failed_auth_limiter::limit_failed_auth(bad_token, &guard)
    }

    #[tokio::test]
    async fn the_serve_step_gives_the_failed_auth_limiter_the_peer_address() {
        let app = limited_bad_token_app();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop, stop_rx) = oneshot::channel::<()>();
        let (end, end_rx) = oneshot::channel::<()>();
        let server = tokio::spawn(Node::serve(listener, app, control(stop_rx), async move {
            let _ = end_rx.await;
        }));

        let client = reqwest::Client::new();
        let get = || {
            client
                .get(format!("http://{addr}/"))
                .header("x-forwarded-for", "203.0.113.9")
        };
        for _ in 0..crate::failed_auth_limiter::FAILED_AUTH_MAX {
            assert_eq!(get().send().await.unwrap().status(), 401);
        }
        assert_eq!(get().send().await.unwrap().status(), 429);

        stop.send(()).unwrap();
        end.send(()).unwrap();
        tokio::time::timeout(HANG_GUARD, server)
            .await
            .unwrap()
            .unwrap();
    }
}
