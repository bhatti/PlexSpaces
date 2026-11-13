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

//! The health reporter: state, construction and the `HealthReporter` trait implementation.

use std::sync::Arc;

use plexspaces_proto::system::v1::{
    DetailedHealthCheck, HealthProbeConfig, NodeHealthState, NodeReadinessStatus, ServingStatus,
};
use tokio::sync::RwLock;
use tokio::time::Instant;
use tonic_health::server::{health_reporter, HealthReporter as TonicHealthReporter};

use super::evaluation::Evaluation;
use super::in_flight::InFlightRequests;
use crate::health_checker::HealthChecker;
use crate::health_reporter::HealthReporter;

// Make PlexSpacesHealthReporter implement Service trait for ServiceLocator registration
impl crate::Service for PlexSpacesHealthReporter {
    fn service_name(&self) -> String {
        "PlexSpacesHealthReporter".to_string()
    }
}

// Implement HealthReporter trait for PlexSpacesHealthReporter
#[async_trait::async_trait]
impl HealthReporter for PlexSpacesHealthReporter {
    async fn is_alive(&self) -> bool {
        PlexSpacesHealthReporter::is_alive(self).await
    }

    async fn check_readiness(&self) -> (bool, Option<String>) {
        let (ready, reason) = PlexSpacesHealthReporter::check_readiness(self).await;
        (
            ready,
            if reason.is_empty() {
                None
            } else {
                Some(reason)
            },
        )
    }

    async fn check_startup(&self) -> (bool, Option<String>) {
        let (complete, reason) = PlexSpacesHealthReporter::check_startup(self).await;
        (
            complete,
            if reason.is_empty() {
                None
            } else {
                Some(reason)
            },
        )
    }

    async fn get_readiness(&self) -> NodeReadinessStatus {
        PlexSpacesHealthReporter::get_readiness(self).await
    }

    async fn get_state(&self) -> NodeHealthState {
        PlexSpacesHealthReporter::get_state(self).await
    }

    async fn get_detailed_health(&self, include_non_critical: bool) -> DetailedHealthCheck {
        PlexSpacesHealthReporter::get_detailed_health(self, include_non_critical).await
    }

    async fn mark_startup_complete(&self, message: Option<String>) -> prost_types::Duration {
        let duration = PlexSpacesHealthReporter::mark_startup_complete(self, message).await;
        prost_types::Duration {
            seconds: duration.as_secs() as i64,
            nanos: duration.subsec_nanos() as i32,
        }
    }

    async fn begin_shutdown(
        &self,
        drain_timeout: Option<prost_types::Duration>,
    ) -> (u64, prost_types::Duration, bool) {
        use std::time::Duration as StdDuration;
        let timeout = drain_timeout.map(|d| {
            StdDuration::from_secs(d.seconds as u64) + StdDuration::from_nanos(d.nanos as u64)
        });
        let (drained, duration, completed) =
            PlexSpacesHealthReporter::begin_shutdown(self, timeout).await;
        (
            drained,
            prost_types::Duration {
                seconds: duration.as_secs() as i64,
                nanos: duration.subsec_nanos() as i32,
            },
            completed,
        )
    }

    async fn set_service_status(&self, service_name: &str, status: ServingStatus) {
        PlexSpacesHealthReporter::set_service_status(self, service_name, status).await
    }

    async fn get_service_status(&self, service_name: &str) -> ServingStatus {
        PlexSpacesHealthReporter::get_service_status(self, service_name).await
    }

    async fn get_all_service_statuses(&self) -> std::collections::HashMap<String, ServingStatus> {
        PlexSpacesHealthReporter::get_all_service_statuses(self).await
    }

    async fn is_shutting_down(&self) -> bool {
        PlexSpacesHealthReporter::is_shutting_down(self).await
    }

    async fn is_ready(&self) -> bool {
        PlexSpacesHealthReporter::is_ready(self).await
    }
}

/// Hook run when graceful shutdown starts.
pub type ShutdownHook = Arc<dyn Fn() + Send + Sync>;

/// PlexSpaces health reporter with K8s probe support
///
/// ## Purpose
/// Manages health state for a PlexSpaces node, implementing:
/// - Standard gRPC Health Checking Protocol (`grpc.health.v1.Health`)
/// - Kubernetes startup/liveness/readiness probe semantics
/// - Graceful shutdown with request draining
///
/// ## Architecture Context
/// This is the primary health tracking component for PlexSpaces nodes.
/// It integrates with:
/// - `grpc.health.v1.Health` service (via `tonic-health`)
/// - PlexSpaces Node (monitors actors, queues, connections)
/// - Kubernetes (health probes for pod lifecycle)
///
/// ## Design Notes
/// - Uses `tonic-health::HealthReporter` for standard gRPC health
/// - Tracks internal state via proto `NodeHealthState` message
/// - Probes (`Check`, the probe RPCs) read a shared cache of the readiness checkers' results
///   and re-run the checkers only when it is older than twice the evaluation interval;
///   [`Self::run_evaluator`] keeps it fresh in the background and statuses are published to
///   [`Self::subscribe`]rs on every change
/// - Graceful shutdown waits for the in-flight requests counted by [`InFlightRequests`], bounded
///   by the drain timeout the caller passes (30 s when it passes none)
///
/// ## Usage
/// ```rust,ignore
/// // Create health reporter
/// let (reporter, service) = PlexSpacesHealthReporter::new();
///
/// // Register with gRPC server
/// Server::builder()
///     .add_service(service)
///     .serve(addr).await?;
///
/// // Mark startup complete
/// reporter.mark_startup_complete().await;
///
/// // Begin graceful shutdown
/// reporter.begin_shutdown(None).await;
/// ```
pub struct PlexSpacesHealthReporter {
    /// tonic-health reporter for standard gRPC health service
    pub(super) reporter: tokio::sync::Mutex<TonicHealthReporter>,

    /// Internal health state (proto-defined)
    pub(super) state: Arc<RwLock<NodeHealthState>>,

    /// Configuration for health probes
    pub(super) config: Arc<HealthProbeConfig>,

    /// Startup timestamp
    pub(super) started_at: Instant,

    /// Startup checkers (critical dependencies for startup)
    pub(super) startup_checkers: Arc<RwLock<Vec<Arc<dyn HealthChecker>>>>,

    /// Service-specific health status tracking
    /// Key: Service name (e.g., "plexspaces.actor.v1.ActorService")
    /// Value: ServingStatus
    pub(super) service_status: Arc<RwLock<std::collections::HashMap<String, ServingStatus>>>,

    /// Shutdown flag to prevent new requests
    pub(super) shutdown_flag: Arc<tokio::sync::RwLock<bool>>,

    /// Called once when graceful shutdown starts, so the node's own shutdown flag follows the
    /// health service (the source of truth for shutdown)
    pub(super) on_shutdown: Option<ShutdownHook>,

    /// Requests being served; the server layer increments it, readiness and the shutdown drain
    /// read it.
    pub(super) in_flight: Arc<InFlightRequests>,

    /// Dependency cache, refresh task and status channel.
    pub(super) evaluation: Evaluation,
}

impl PlexSpacesHealthReporter {
    /// Create new health reporter with default configuration
    ///
    /// ## Returns
    /// Tuple of:
    /// - `PlexSpacesHealthReporter`: Health state tracker
    /// - gRPC health service to register with server
    ///
    /// ## Examples
    /// ```rust,ignore
    /// let (reporter, service) = PlexSpacesHealthReporter::new();
    ///
    /// Server::builder()
    ///     .add_service(service)
    ///     .serve(addr).await?;
    /// ```
    pub fn new() -> (Self, impl tonic::server::NamedService) {
        Self::with_config_and_shutdown_hook(Default::default(), None)
    }

    /// Create health reporter with custom configuration
    ///
    /// ## Arguments
    /// * `config` - Health probe configuration (thresholds, timeouts, etc.)
    ///
    /// ## Returns
    /// Tuple of health reporter and gRPC service
    pub fn with_config(config: HealthProbeConfig) -> (Self, impl tonic::server::NamedService) {
        Self::with_config_and_shutdown_hook(config, None)
    }

    /// Create health reporter with custom configuration and a shutdown hook
    ///
    /// ## Arguments
    /// * `config` - Health probe configuration (thresholds, timeouts, etc.)
    /// * `on_shutdown` - Optional hook run when graceful shutdown starts (the node uses it to
    ///   raise its own shutdown flag)
    ///
    /// ## Returns
    /// Tuple of health reporter and gRPC service
    pub fn with_config_and_shutdown_hook(
        config: HealthProbeConfig,
        on_shutdown: Option<ShutdownHook>,
    ) -> (Self, impl tonic::server::NamedService) {
        let (reporter, service) = health_reporter();

        let initial_state = NodeHealthState {
            serving_status: ServingStatus::ServingStatusNotServing as i32,
            reason: "Startup in progress".to_string(),
            state_entered_at: Some(prost_types::Timestamp::from(std::time::SystemTime::now())),
            startup_complete: false,
            is_alive: true, // Alive but not ready yet
            is_ready: false,
            shutdown_in_progress: false,
            in_flight_requests: 0,
        };

        let state = Arc::new(RwLock::new(initial_state));
        let config = Arc::new(config);
        let service_status = Arc::new(RwLock::new(std::collections::HashMap::new()));
        let in_flight = Arc::new(InFlightRequests::default());
        let health_reporter = Self {
            reporter: tokio::sync::Mutex::new(reporter),
            // The evaluation owns the readiness checkers (critical dependencies) and the
            // refresh task reads them without the reporter.
            evaluation: Evaluation::new(
                Arc::clone(&state),
                Arc::clone(&service_status),
                Arc::new(RwLock::new(Vec::new())),
                Arc::clone(&config),
                Arc::clone(&in_flight),
            ),
            state,
            config,
            started_at: Instant::now(),
            startup_checkers: Arc::new(RwLock::new(Vec::new())),
            service_status,
            shutdown_flag: Arc::new(tokio::sync::RwLock::new(false)),
            on_shutdown,
            in_flight,
        };

        (health_reporter, service)
    }

    /// The request counter the server layer feeds (see [`InFlightRequests::begin`]). The node
    /// counts each request there; the queue depth readiness input and the shutdown drain read it.
    pub fn in_flight_requests(&self) -> Arc<InFlightRequests> {
        Arc::clone(&self.in_flight)
    }

    /// Get current health state (internal)
    pub async fn get_state(&self) -> NodeHealthState {
        let mut state = self.state.read().await.clone();
        state.in_flight_requests = self.in_flight.count();
        state
    }
}

impl Default for PlexSpacesHealthReporter {
    fn default() -> Self {
        Self::new().0
    }
}
