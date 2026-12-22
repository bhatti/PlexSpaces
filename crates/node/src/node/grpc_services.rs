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

//! Construction of the service implementations a node exposes over gRPC.
//!
//! Creating a service is separate from serving it: this module builds the implementations (and
//! does the registrations and lookups that creating them involves, such as the health service
//! being the source of truth for shutdown), while [`super::grpc_server`] registers them on the
//! server. [`GrpcServices`] holds what the server consumes; [`SharedServices`] holds the handles
//! that the HTTP gateway and the later startup steps keep using.

use super::dashboard::DashboardServices;
use super::definition::Node;
use super::error::NodeError;
use plexspaces_actor::{GrpcCompression, PlexSpacesHealthReporter};
use plexspaces_services::actor_service::ActorServiceImpl;
use plexspaces_services::application_service::ApplicationServiceImpl;
use plexspaces_services::keyvalue_service::KeyValueServiceImpl;
use plexspaces_services::metrics_service::MetricsServiceImpl;
use plexspaces_services::node_service::NodeServiceImpl;
use plexspaces_services::pool_service::PoolServiceImpl;
use plexspaces_services::process_group_service::{
    ProcessGroupServiceGrpc, ProcessGroupServiceImpl,
};
use plexspaces_services::system_service::SystemServiceImpl;
use plexspaces_services::task_service::TaskServiceImpl;
use plexspaces_services::tracing_control_service::TracingControlServiceImpl;
use plexspaces_services::tuple_service::TupleSpaceServiceImpl;
use std::sync::Arc;

/// The services that run actors and applications.
pub(super) struct WorkloadServices {
    pub(super) actor: Arc<ActorServiceImpl>,
    pub(super) tuplespace: TupleSpaceServiceImpl,
    pub(super) keyvalue: KeyValueServiceImpl,
    pub(super) pools: PoolServiceImpl,
    pub(super) tasks: TaskServiceImpl,
    pub(super) scheduling: plexspaces_scheduler::SchedulingServiceImpl,
    #[cfg(feature = "wasm")]
    pub(super) wasm_runtime: plexspaces_wasm_runtime::grpc_service::WasmRuntimeServiceImpl,
    pub(super) application: Arc<ApplicationServiceImpl>,
}

/// The services that operate and observe the node.
pub(super) struct PlatformServices {
    pub(super) standard_health: crate::standard_health_service::StandardHealthServiceImpl,
    pub(super) system: SystemServiceImpl,
    pub(super) metrics: Arc<MetricsServiceImpl>,
    pub(super) process_group: ProcessGroupServiceGrpc,
    pub(super) node: Arc<NodeServiceImpl>,
    pub(super) tracing_control: Arc<TracingControlServiceImpl>,
    #[cfg(feature = "dashboard")]
    pub(super) dashboard_grpc: Option<plexspaces_dashboard::DashboardServiceImpl>,
}

/// The service implementations the gRPC server consumes.
pub(super) struct GrpcServices {
    pub(super) workload: WorkloadServices,
    pub(super) platform: PlatformServices,
    /// One setting for every server and the node-to-node clients, so a service cannot be left out.
    pub(super) compression: GrpcCompression,
}

/// Handles that outlive the gRPC server assembly.
pub(super) struct SharedServices {
    pub(super) actor: Arc<ActorServiceImpl>,
    /// The instance the gRPC server hosts; the HTTP deploy routes share it.
    pub(super) application: Arc<ApplicationServiceImpl>,
    pub(super) node: Arc<NodeServiceImpl>,
    /// The node's one metrics service; the HTTP `/metrics` route reads its text.
    pub(super) metrics: Arc<MetricsServiceImpl>,
    pub(super) tracing_control: Arc<TracingControlServiceImpl>,
    /// Dashboard instance behind the HTTP gateway.
    pub(super) dashboard_http:
        Option<Arc<plexspaces_services::dashboard_service::DashboardServiceImpl>>,
    /// Number of dependency health checkers registered at startup.
    pub(super) startup_health_checkers: usize,
}

impl SharedServices {
    /// Collects the handles the later startup steps keep from the created services.
    fn new(
        workload: &WorkloadServices,
        platform: &PlatformServices,
        dashboard_http: Option<Arc<plexspaces_services::dashboard_service::DashboardServiceImpl>>,
        startup_health_checkers: usize,
    ) -> Self {
        SharedServices {
            actor: workload.actor.clone(),
            application: workload.application.clone(),
            node: platform.node.clone(),
            metrics: platform.metrics.clone(),
            tracing_control: platform.tracing_control.clone(),
            dashboard_http,
            startup_health_checkers,
        }
    }
}

impl Node {
    /// Registers the ActorService in the ServiceLocator so `ActorContext::send_reply()` can use it.
    ///
    /// It is already registered during `initialize_services()`; this is idempotent and makes sure
    /// it is available for the gRPC server.
    pub(super) async fn ensure_actor_service_registered(&self) {
        if self.service_locator.get_actor_service().await.is_none() {
            let actor_service_for_context = Arc::new(ActorServiceImpl::new(
                self.service_locator.clone(),
                self.id.as_str().to_string(),
            ));
            self.service_locator
                .register_actor_service(actor_service_for_context.clone()
                    as Arc<dyn plexspaces_actor::ActorService + Send + Sync>)
                .await;
        }
    }

    /// Create and register the HealthService (source of truth for shutdown) and keep its reporter
    /// on the node for shutdown access.
    pub(super) async fn create_health_reporter(&self) -> Arc<PlexSpacesHealthReporter> {
        // This helper ensures consistent creation and registration
        use crate::health::helpers::create_and_register_health_service;
        let (plexspaces_health_reporter, _) = create_and_register_health_service(
            self.service_locator.clone(),
            None, // Use default HealthProbeConfig
        )
        .await;

        // Store health reporter in Node for shutdown access
        {
            let mut health_reporter_guard = self.health_reporter.write().await;
            *health_reporter_guard = Some(plexspaces_health_reporter.clone());
        }
        plexspaces_health_reporter
    }

    /// Creates every gRPC service of the node.
    ///
    /// Must run after the health service exists. Marks startup complete only once every service
    /// is created, so a failed creation never leaves the mark set.
    ///
    /// ## Errors
    /// [`NodeError::ConfigError`] when a service that service initialization should have created
    /// is missing, or the WASM runtime cannot be created.
    pub(super) async fn create_grpc_services(
        &self,
        health_reporter: &Arc<PlexSpacesHealthReporter>,
        scheduling: plexspaces_scheduler::SchedulingServiceImpl,
    ) -> Result<(GrpcServices, SharedServices), NodeError> {
        let actor = Arc::new(ActorServiceImpl::new(
            self.service_locator.clone(),
            self.id.as_str().to_string(),
        ));
        let process_group = self.create_process_group_grpc().await?;
        let standard_health =
            crate::standard_health_service::StandardHealthServiceImpl::new(health_reporter.clone());
        let compression = self.grpc_compression().await;
        let startup_health_checkers = Self::register_startup_dependencies(health_reporter).await;
        // A clone of the node is cheap (shared state) and forms no cycle: the node does not own
        // the gRPC services.
        let system = SystemServiceImpl::new(
            health_reporter.clone(),
            self.host_metrics.clone(),
            Arc::new(self.clone()),
        );
        let metrics = self.lookup_metrics_service().await?;
        let tracing_control = self.create_tracing_control_service().await;

        let (workload, node) = self
            .create_workload_services(actor, scheduling, metrics.clone())
            .await?;
        // Opened once: the runner and the dashboard share the storage
        let workflow_storage = self.start_workflow_runner(health_reporter).await?;
        let node_started_at = self.recorded_start_time().await?;
        let dashboard = DashboardServices::new(
            self.service_locator.clone(),
            health_reporter.clone(),
            self.host_metrics.clone(),
            self.process_sampler.clone(),
            workflow_storage,
            node_started_at,
            metrics.clone(),
        )
        .await;
        health_reporter.mark_startup_complete(None).await;

        let platform = PlatformServices {
            standard_health,
            system,
            metrics,
            process_group,
            node,
            tracing_control,
            #[cfg(feature = "dashboard")]
            dashboard_grpc: dashboard.grpc,
        };
        let shared = SharedServices::new(
            &workload,
            &platform,
            dashboard.http,
            startup_health_checkers,
        );
        Ok((
            GrpcServices {
                workload,
                platform,
                compression,
            },
            shared,
        ))
    }

    /// The workload services, and the node service the application service connects through.
    /// The WASM runtime is created first: it fails when the runtime cannot be built.
    async fn create_workload_services(
        &self,
        actor: Arc<ActorServiceImpl>,
        scheduling: plexspaces_scheduler::SchedulingServiceImpl,
        metrics: Arc<MetricsServiceImpl>,
    ) -> Result<(WorkloadServices, Arc<NodeServiceImpl>), NodeError> {
        #[cfg(feature = "wasm")]
        let wasm_runtime = self.create_wasm_runtime_service().await?;
        let node = self.create_node_service(metrics.clone()).await?;
        let application = ApplicationServiceImpl::new(
            self.service_locator(),
            Some(node.clone() as Arc<dyn plexspaces_actor::NodeConnectivity>),
            self.configured_shutdown_grace().await,
            metrics.clone(),
        )
        .with_application_manager(self.application_manager());
        #[cfg(feature = "wasm")]
        let application = application
            .with_durability(self.guest_durability().await)
            .with_wasm_runtime(self.ensure_wasm_runtime().await?);
        let application = Arc::new(application);
        let workload = WorkloadServices {
            actor,
            tuplespace: TupleSpaceServiceImpl::new(self.service_locator.clone(), metrics),
            keyvalue: KeyValueServiceImpl::new(
                self.service_locator.clone() as Arc<dyn plexspaces_actor::ServiceLocator>
            ),
            pools: PoolServiceImpl::new(
                self.service_locator.clone() as Arc<dyn plexspaces_actor::ServiceLocator>
            ),
            tasks: TaskServiceImpl::new(
                self.service_locator.clone() as Arc<dyn plexspaces_actor::ServiceLocator>
            ),
            scheduling,
            #[cfg(feature = "wasm")]
            wasm_runtime,
            application,
        };
        Ok((workload, node))
    }

    /// The process-group service is created by service initialization (the facet registry
    /// needs it); the gRPC layer wraps the same instance.
    async fn create_process_group_grpc(&self) -> Result<ProcessGroupServiceGrpc, NodeError> {
        let process_group_impl: Arc<ProcessGroupServiceImpl> = self
            .service_locator
            .process_group_service()
            .await
            .ok_or_else(|| {
                NodeError::ConfigError("ProcessGroupService is not initialized".to_string())
            })?;

        Ok(ProcessGroupServiceGrpc::new(
            process_group_impl,
            self.service_locator.clone(),
        ))
    }

    /// The same settings configure every server and the node-to-node clients
    /// (`GrpcConnectionManager`), so a service cannot be left out by accident.
    async fn grpc_compression(&self) -> GrpcCompression {
        GrpcCompression::from_config(
            self.service_locator
                .get_runtime_config()
                .await
                .and_then(|runtime| runtime.grpc)
                .and_then(|grpc| grpc.compression)
                .as_ref(),
        )
    }

    /// Browser origins from `runtime.grpc.cors_allowed_origins`; empty means same-origin only.
    pub(super) async fn cors_allowed_origins(&self) -> Vec<String> {
        self.service_locator
            .get_runtime_config()
            .await
            .and_then(|runtime| runtime.grpc)
            .map(|grpc| grpc.cors_allowed_origins)
            .unwrap_or_default()
    }

    /// Hosts from `runtime.grpc.served_hosts`; empty means loopback only (WebSocket origins).
    pub(super) async fn served_hosts(&self) -> Vec<String> {
        self.service_locator
            .get_runtime_config()
            .await
            .and_then(|runtime| runtime.grpc)
            .map(|grpc| grpc.served_hosts)
            .unwrap_or_default()
    }

    /// Connection limits of `runtime.grpc` for the node's listeners (defaults when it is unset).
    pub(super) async fn serve_limits(&self) -> crate::http_serve::ServeLimits {
        self.service_locator
            .get_runtime_config()
            .await
            .and_then(|runtime| runtime.grpc)
            .map_or_else(Default::default, |grpc| {
                crate::http_serve::ServeLimits::new(
                    grpc.max_connections,
                    grpc.keepalive_interval_seconds,
                )
            })
    }

    /// The TLS the node's listeners terminate, from `runtime.security.mtls.inbound_tls_mode`;
    /// `None` is plain TCP. The certificate, key and CA come from the same paths as the outbound
    /// connections (config first, then `PLEXSPACES_MTLS_*`), so a node has one identity. The
    /// reloader re-reads the files on an interval and feeds the acceptor the listeners share.
    ///
    /// # Errors
    /// [`NodeError::ConfigError`] naming the key when TLS is requested without a certificate or
    /// key (and, for mutual TLS, a CA), or when a file cannot be read or is not valid PEM.
    pub(super) async fn inbound_tls(
        &self,
    ) -> Result<
        Option<(
            super::tls_reload::TlsReloader,
            crate::http_serve::ReloadableAcceptor,
        )>,
        NodeError,
    > {
        use plexspaces_common::security_validator::MtlsFilePaths;
        use plexspaces_proto::security::v1::InboundTlsMode;

        let mtls = self
            .service_locator
            .get_runtime_config()
            .await
            .and_then(|runtime| runtime.security)
            .and_then(|security| security.mtls);
        let Some(mtls) = mtls else { return Ok(None) };
        let mode = InboundTlsMode::try_from(mtls.inbound_tls_mode).map_err(|_| {
            NodeError::ConfigError(format!(
                "runtime.security.mtls.inbound_tls_mode {} is unknown",
                mtls.inbound_tls_mode
            ))
        })?;
        if mode == InboundTlsMode::InboundTlsModeOff {
            return Ok(None);
        }
        let paths = MtlsFilePaths::resolve(&mtls);
        let need = |value: &str, what: &str| {
            if value.is_empty() {
                Err(NodeError::ConfigError(format!(
                    "inbound TLS ({}) needs {what}: set it under runtime.security.mtls or in the \
                     PLEXSPACES_MTLS_* environment",
                    mode.as_str_name()
                )))
            } else {
                Ok(())
            }
        };
        need(&paths.certificate, "server_certificate_path")?;
        need(&paths.private_key, "server_key_path")?;
        let client_ca =
            (mode == InboundTlsMode::InboundTlsModeMtls).then_some(paths.ca_certificate.as_str());
        if let Some(ca) = client_ca {
            need(ca, "ca_certificate_path")?;
        }
        if client_ca.is_none() && !mtls.crl_paths.is_empty() {
            return Err(NodeError::ConfigError(
                "inbound TLS: crl_paths only apply to mode mtls (clients present certificates); \
                 remove them or set inbound_tls to mtls"
                    .to_string(),
            ));
        }
        let source = super::tls_reload::TlsSource {
            cert: paths.certificate.clone(),
            key: paths.private_key.clone(),
            client_ca: client_ca.map(str::to_string),
            crls: mtls.crl_paths.clone(),
        };
        let interval = super::tls_reload::interval_of(mtls.certificate_rotation_interval.as_ref());
        super::tls_reload::TlsReloader::start(source, interval)
            .map(Some)
            .map_err(|e| {
                NodeError::ConfigError(format!("inbound TLS ({}): {e}", mode.as_str_name()))
            })
    }

    /// `runtime.grpc.tcp_backlog`; 0 selects the server default.
    pub(super) async fn tcp_backlog(&self) -> u32 {
        self.service_locator
            .get_runtime_config()
            .await
            .and_then(|runtime| runtime.grpc)
            .map_or(0, |grpc| grpc.tcp_backlog)
    }

    /// The per-tenant call limiter of `runtime.grpc.rate_limit`; `None` when it is not set.
    pub(super) async fn tenant_rate_limiter(
        &self,
    ) -> Option<Arc<super::grpc_rate_limit_layer::TenantRateLimiter>> {
        let config = self
            .service_locator
            .get_runtime_config()
            .await
            .and_then(|runtime| runtime.grpc)
            .and_then(|grpc| grpc.rate_limit)?;
        Some(Arc::new(
            super::grpc_rate_limit_layer::TenantRateLimiter::new(
                &config,
                self.service_locator.clock(),
            ),
        ))
    }

    /// The OTLP tracer of `runtime.grpc.tracing`; `None` when it is not set.
    ///
    /// ## Errors
    /// [`NodeError::ConfigError`] when the exporter cannot be built.
    pub(super) async fn grpc_tracer(
        &self,
    ) -> Result<Option<Arc<super::grpc_tracing::GrpcTracer>>, NodeError> {
        let Some(config) = self
            .service_locator
            .get_runtime_config()
            .await
            .and_then(|runtime| runtime.grpc)
            .and_then(|grpc| grpc.tracing)
        else {
            return Ok(None);
        };
        super::grpc_tracing::GrpcTracer::start(&config).map(|tracer| Some(Arc::new(tracer)))
    }

    /// Register built-in dependencies (Redis, PostgreSQL, Kafka) if enabled.
    /// These are automatically detected from environment variables.
    ///
    /// Health config (dependency registration) is configured via HealthProbeConfig, which is part
    /// of the health reporter, not NodeConfig.
    async fn register_startup_dependencies(
        health_reporter: &Arc<PlexSpacesHealthReporter>,
    ) -> usize {
        use crate::dependency_registration::register_builtin_dependencies;
        register_builtin_dependencies(health_reporter.clone())
            .await
            .unwrap_or_else(|e| {
                tracing::warn!("Warning: Failed to register built-in dependencies: {}", e);
                0
            })
    }

    /// The metrics service is created by service initialization (the actor registry admits
    /// scopes into it as actors register); the gRPC layer wraps the same instance.
    pub(super) async fn lookup_metrics_service(
        &self,
    ) -> Result<Arc<MetricsServiceImpl>, NodeError> {
        self.service_locator
            .metrics_service()
            .await
            .ok_or_else(|| NodeError::ConfigError("MetricsService is not initialized".to_string()))
    }

    /// TracingControlService: runtime per-actor tracing toggle (JMX-equivalent).
    /// Default: all tracing disabled — zero span overhead until explicitly enabled via
    /// POST /api/v1/admin/tracing/enable or the gRPC TracingControlService RPC.
    async fn create_tracing_control_service(&self) -> Arc<TracingControlServiceImpl> {
        let tracing_control_service = Arc::new(TracingControlServiceImpl::new());
        self.service_locator
            .register_tracing_gate(tracing_control_service.clone())
            .await;
        tracing_control_service
    }

    /// WASM runtime service for dynamic actor deployment (the runtime itself is created by
    /// `initialize_services()` unless that was skipped).
    #[cfg(feature = "wasm")]
    async fn create_wasm_runtime_service(
        &self,
    ) -> Result<plexspaces_wasm_runtime::grpc_service::WasmRuntimeServiceImpl, NodeError> {
        let runtime = self.ensure_wasm_runtime().await?;
        Ok(plexspaces_wasm_runtime::grpc_service::WasmRuntimeServiceImpl::new(runtime))
    }

    /// Create NodeService first so we can inject it into ApplicationService for seed_nodes on deploy.
    async fn create_node_service(
        &self,
        metrics: Arc<MetricsServiceImpl>,
    ) -> Result<Arc<NodeServiceImpl>, NodeError> {
        let mut effective_spec = self.release_spec.read().await.clone().unwrap_or_default();
        if let Some(node_config) = self.service_locator.get_node_config().await {
            effective_spec.node = Some(node_config);
        }
        let started_at = self.recorded_start_time().await?;
        let node_service = Arc::new(NodeServiceImpl::with_release_spec(
            self.service_locator.clone(),
            self.id.as_str().to_string(),
            effective_spec,
            started_at,
            self.host_metrics.clone(),
            self.process_sampler.clone(),
            metrics,
        ));
        node_service
            .register_node_connectivity(
                node_service.clone() as Arc<dyn plexspaces_actor::NodeConnectivity>
            )
            .await;
        Ok(node_service)
    }

    /// The journal storage and reminder wake handle the guests of deployed WASM applications
    /// share; read once service initialization has created them.
    #[cfg(feature = "wasm")]
    pub(super) async fn guest_durability(&self) -> plexspaces_application::GuestDurability {
        plexspaces_application::GuestDurability {
            journal_storage: self.service_locator.get_journal_storage().await,
            reminder_wake: self.service_locator.get_reminder_wake_handle().await,
        }
    }

    /// The instant `start()` recorded; the services of the node all take their uptime from it.
    async fn recorded_start_time(&self) -> Result<tokio::time::Instant, NodeError> {
        (*self.start_time.read().await).ok_or_else(|| {
            NodeError::ConfigError("node start time is recorded before the services".to_string())
        })
    }
}
