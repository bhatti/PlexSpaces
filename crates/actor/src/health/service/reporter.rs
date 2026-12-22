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

impl crate::Service for PlexSpacesHealthReporter {
    fn service_name(&self) -> String {
        "PlexSpacesHealthReporter".to_string()
    }
}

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

/// Health state of one node: probes, per-service status and graceful shutdown.
///
/// - Probes (`Check`, the probe RPCs) read a shared cache of the readiness checkers' results and
///   re-run the checkers only when it is older than twice the evaluation interval.
///   [`Self::run_evaluator`] refreshes it in the background; every status change is published to
///   [`Self::subscribe`]rs.
/// - Graceful shutdown waits for the requests counted by [`InFlightRequests`], bounded by the
///   drain timeout the caller passes (30 s when it passes none).
/// - Wraps `tonic-health`'s reporter for the standard `grpc.health.v1` service.
pub struct PlexSpacesHealthReporter {
    /// The standard `grpc.health.v1` reporter; only the core services are mirrored into it.
    pub(super) reporter: tokio::sync::Mutex<TonicHealthReporter>,

    /// Overall state, as in the proto `NodeHealthState`.
    pub(super) state: Arc<RwLock<NodeHealthState>>,

    /// Probe thresholds and timeouts.
    pub(super) config: Arc<HealthProbeConfig>,

    /// When the reporter was created; startup duration is measured from here.
    pub(super) started_at: Instant,

    /// Checkers that must pass before startup counts as complete.
    pub(super) startup_checkers: Arc<RwLock<Vec<Arc<dyn HealthChecker>>>>,

    /// Serving status by gRPC service name.
    pub(super) service_status: Arc<RwLock<std::collections::HashMap<String, ServingStatus>>>,

    /// Raised once when shutdown begins; never lowered.
    pub(super) shutdown_flag: Arc<tokio::sync::RwLock<bool>>,

    /// Runs once when shutdown starts, so the node's flag follows this one (the source of truth).
    pub(super) on_shutdown: Option<ShutdownHook>,

    /// Requests being served; the server layer increments it, readiness and the shutdown drain
    /// read it.
    pub(super) in_flight: Arc<InFlightRequests>,

    /// Dependency cache, refresh task and status channel.
    pub(super) evaluation: Evaluation,
}

impl PlexSpacesHealthReporter {
    /// Creates a reporter with the default config, and the gRPC health service to register on
    /// the server. It starts alive but NOT_SERVING until [`Self::mark_startup_complete`].
    pub fn new() -> (Self, impl tonic::server::NamedService) {
        Self::with_config_and_shutdown_hook(Default::default(), None)
    }

    /// Like [`Self::new`], with `config` for probe thresholds and timeouts.
    pub fn with_config(config: HealthProbeConfig) -> (Self, impl tonic::server::NamedService) {
        Self::with_config_and_shutdown_hook(config, None)
    }

    /// Like [`Self::with_config`]. `on_shutdown` runs once when graceful shutdown starts; the
    /// node uses it to raise its own shutdown flag.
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
            is_alive: true, // alive, not ready yet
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

    /// The current state, with the live in-flight request count filled in.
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
