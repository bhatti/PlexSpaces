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

//! Probe checks: liveness, readiness, startup and detailed dependency health.

use std::sync::Arc;

use plexspaces_proto::system::v1::{
    DependencyCheck, DetailedHealthCheck, HealthCheck, HealthStatus, NodeReadinessStatus,
    ServingStatus,
};

use super::evaluation::{
    queue_depth_threshold, LIVENESS_PROBE, READINESS_PROBE, STARTUP_PROBE,
};
use super::reporter::PlexSpacesHealthReporter;
use crate::health_checker::{check_within_timeout, HealthCheckContext, HealthChecker};

impl PlexSpacesHealthReporter {
    /// Register a readiness checker
    ///
    /// ## Purpose
    /// Adds a checker for readiness probes. Readiness checks verify critical
    /// dependencies are healthy. Non-critical dependencies can fail without
    /// blocking readiness.
    ///
    /// ## Arguments
    /// * `checker` - Health checker to register
    pub async fn register_readiness_checker(&self, checker: Arc<dyn HealthChecker>) {
        self.add_readiness_checker(checker).await;
    }

    /// Register a startup checker
    ///
    /// ## Purpose
    /// Adds a checker for startup probes. Startup checks verify critical
    /// dependencies required for initialization are healthy.
    ///
    /// ## Arguments
    /// * `checker` - Health checker to register
    pub async fn register_startup_checker(&self, checker: Arc<dyn HealthChecker>) {
        let mut checkers = self.startup_checkers.write().await;
        checkers.push(checker);
    }

    /// Run readiness checks
    ///
    /// ## Returns
    /// Tuple of (is_ready, reason_if_not_ready)
    ///
    /// ## Design Notes
    /// - Critical dependencies must be healthy for readiness
    /// - Non-critical dependencies can fail (degraded mode) but readiness remains true
    /// - Circuit breakers track dependency state transitions
    /// - Dependencies come from the shared cache (see the `evaluation` module)
    pub async fn check_readiness(&self) -> (bool, String) {
        record_probe(Probe::Readiness, Source::Probe);
        self.evaluate_readiness().await
    }

    /// Readiness evaluation without touching the probe counters.
    async fn evaluate_readiness(&self) -> (bool, String) {
        let checks = self.refresh_dependencies(self.max_probe_age()).await;
        self.evaluation.core.evaluate_readiness_with(&checks).await
    }

    /// Run startup checks
    ///
    /// ## Returns
    /// Tuple of (is_complete, reason_if_not_complete)
    ///
    /// ## Design Notes
    /// Holds no lock while a checker runs (each is cut off at the context's timeout), so a
    /// slow startup dependency cannot block state updates or registration of checkers.
    pub async fn check_startup(&self) -> (bool, String) {
        let reason = {
            let state = self.state.read().await;
            if state.startup_complete {
                return (true, String::new());
            }
            state.reason.clone()
        };

        let checkers = self.startup_checkers.read().await.clone();
        let ctx = HealthCheckContext::default();
        for checker in checkers.iter().filter(|checker| checker.is_critical()) {
            if let Err(e) = check_within_timeout(checker.as_ref(), &ctx).await {
                return (
                    false,
                    format!(
                        "Critical startup dependency '{}' unhealthy: {}",
                        checker.name(),
                        e
                    ),
                );
            }
        }

        (false, reason)
    }

    /// Get detailed health with dependency checks
    ///
    /// ## Arguments
    /// * `include_non_critical` - Whether to include non-critical dependency checks
    ///
    /// ## Returns
    /// `DetailedHealthCheck` with all dependency checks, served from the shared cache; each
    /// check carries the time it was taken (`checked_at`).
    ///
    /// Counts as one readiness probe (`source="probe"`). `check_startup` and `get_readiness`
    /// (the startup probe and the node readiness diagnostics) count nothing.
    pub async fn get_detailed_health(&self, include_non_critical: bool) -> DetailedHealthCheck {
        record_probe(Probe::Readiness, Source::Probe);
        let dependency_checks: Vec<DependencyCheck> = self
            .refresh_dependencies(self.max_probe_age())
            .await
            .iter()
            .filter(|check| include_non_critical || check.is_critical)
            .cloned()
            .collect();

        let (critical_healthy, non_critical_healthy) = dependency_health(&dependency_checks);
        let component_checks = vec![HealthCheck {
            component: "health_reporter".to_string(),
            status: HealthStatus::HealthStatusHealthy as i32,
            message: "Health reporter operational".to_string(),
            checked_at: Some(prost_types::Timestamp {
                seconds: chrono::Utc::now().timestamp(),
                nanos: 0,
            }),
            response_time: None,
            details: std::collections::HashMap::new(),
        }];

        DetailedHealthCheck {
            overall_status: overall_status(critical_healthy, non_critical_healthy) as i32,
            component_checks,
            dependency_checks,
            critical_dependencies_healthy: critical_healthy,
            non_critical_dependencies_healthy: non_critical_healthy,
        }
    }

    /// Get current node readiness status (detailed diagnostics)
    ///
    /// ## Purpose
    /// Returns detailed readiness information beyond simple SERVING/NOT_SERVING.
    /// Useful for debugging why a node is not ready.
    ///
    /// ## Returns
    /// `NodeReadinessStatus` with detailed checks
    ///
    /// ## Examples
    /// ```rust,ignore
    /// let status = reporter.get_readiness().await;
    /// if !status.is_ready {
    ///     tracing::warn!("Not ready: {}", status.not_ready_reason);
    /// }
    /// ```
    pub async fn get_readiness(&self) -> NodeReadinessStatus {
        let state = self.state.read().await;
        let is_ready = state.serving_status == ServingStatus::ServingStatusServing as i32
            && state.is_alive
            && state.is_ready;
        let threshold = self.queue_depth_threshold();
        let in_flight = self.in_flight.count();

        // The reporter has no view of the node's connections, so the node-level fields are
        // fixed to their healthy defaults; the node reports connectivity itself.
        NodeReadinessStatus {
            is_ready,
            not_ready_reason: if is_ready {
                String::new()
            } else {
                state.reason.clone()
            },
            liveness_passing: state.is_alive,
            queue_depth_ok: in_flight < threshold,
            tuplespace_healthy: true,
            required_nodes_connected: true,
            total_queue_depth: in_flight,
            queue_depth_threshold: threshold,
            connected_nodes_count: 0,
            required_nodes: self.config.required_nodes.clone(),
            missing_nodes: Vec::new(),
        }
    }

    /// Check if node is alive (liveness probe)
    ///
    /// ## Purpose
    /// Liveness check for Kubernetes. Returns false if node should be restarted.
    ///
    /// ## Checks
    /// - gRPC server responsive
    /// - Not deadlocked (internal watchdog)
    /// - Core services not crashed
    pub async fn is_alive(&self) -> bool {
        record_probe(Probe::Liveness, Source::Probe);
        self.evaluate_alive().await
    }

    /// Liveness evaluation without touching the probe counters.
    async fn evaluate_alive(&self) -> bool {
        self.evaluation.core.is_alive().await
    }

    /// The `grpc.health.v1` status of the whole node (the empty service name): `NOT_SERVING`
    /// unless the node is alive and ready. This is the only place that rule lives.
    ///
    /// Counts as one liveness and one readiness probe (`source="probe"`), so call it for an
    /// external probe such as `Check`.
    pub async fn overall_serving_status(&self) -> ServingStatus {
        record_probe(Probe::Liveness, Source::Probe);
        record_probe(Probe::Readiness, Source::Probe);
        if self.evaluate_alive().await && self.evaluate_readiness().await.0 {
            ServingStatus::ServingStatusServing
        } else {
            ServingStatus::ServingStatusNotServing
        }
    }

    /// The `grpc.health.v1` status for a `Check` of `name`, see `HealthSnapshot::status_of`
    /// for what each name means.
    ///
    /// Counts what the name probes (`source="probe"`): the empty name one liveness and one
    /// readiness probe, `liveness` and `readiness` one of their own kind, `startup` and
    /// service names none (no counter exists for them). `readiness` reads the same cached
    /// dependency view as the overall rule.
    pub async fn serving_status_of(&self, name: &str) -> ServingStatus {
        match name {
            "" => return self.overall_serving_status().await,
            LIVENESS_PROBE => record_probe(Probe::Liveness, Source::Probe),
            READINESS_PROBE => {
                record_probe(Probe::Readiness, Source::Probe);
                self.refresh_dependencies(self.max_probe_age()).await;
            }
            STARTUP_PROBE => {}
            service => return self.get_service_status(service).await,
        }
        self.evaluation.core.current_snapshot().await.status_of(name)
    }

    /// Check if node is ready (readiness probe)
    ///
    /// ## Purpose
    /// Readiness check for Kubernetes. Returns false if node should not receive requests.
    ///
    /// ## Checks
    /// - Liveness checks pass
    /// - Not overloaded (queue depth < threshold)
    /// - Critical dependencies healthy (via readiness checkers)
    /// - TupleSpace backend healthy
    /// - Required nodes connected
    ///
    /// An internal convenience: it does not count as a probe.
    pub async fn is_ready(&self) -> bool {
        // Must be alive first
        if !self.evaluate_alive().await {
            return false;
        }

        // Check readiness (includes critical dependencies)
        let (is_ready, _reason) = self.evaluate_readiness().await;
        is_ready
    }

    /// Queue depth above which the node reports not ready (the config's, or the default when
    /// the config leaves it unset).
    pub(super) fn queue_depth_threshold(&self) -> u64 {
        queue_depth_threshold(&self.config)
    }
}

/// A failing critical dependency (the first in registration order) fails the check with its
/// reason; failing non-critical ones are returned by name (degraded mode).
pub(super) fn dependency_failures(checks: &[DependencyCheck]) -> Result<Vec<String>, String> {
    let healthy = HealthStatus::HealthStatusHealthy as i32;
    let mut degraded = Vec::new();
    for check in checks.iter().filter(|check| check.status != healthy) {
        if check.is_critical {
            return Err(format!(
                "Critical dependency '{}' unhealthy: {}",
                check.name, check.error_message
            ));
        }
        degraded.push(check.name.clone());
    }
    Ok(degraded)
}

/// Which probe counter a probe feeds.
#[derive(Clone, Copy)]
pub(super) enum Probe {
    Liveness,
    Readiness,
}

/// Who asked for the evaluation: an external probe or the background evaluator. Closed set, so
/// the `source` label stays bounded.
#[derive(Clone, Copy)]
pub(super) enum Source {
    Probe,
    Background,
}

impl Source {
    fn label(self) -> &'static str {
        match self {
            Source::Probe => "probe",
            Source::Background => "background",
        }
    }
}

/// The single emission point of `plexspaces_node_liveness_checks_total` and
/// `plexspaces_node_readiness_checks_total`: one count per external probe or per background
/// evaluator run, never per internal call, publish or read-through refresh.
pub(super) fn record_probe(probe: Probe, source: Source) {
    let source = source.label();
    match probe {
        Probe::Liveness => {
            metrics::counter!("plexspaces_node_liveness_checks_total", "source" => source)
                .increment(1)
        }
        Probe::Readiness => {
            metrics::counter!("plexspaces_node_readiness_checks_total", "source" => source)
                .increment(1)
        }
    }
}

/// Whether all critical and all non-critical dependency checks are healthy.
pub(super) fn dependency_health(checks: &[DependencyCheck]) -> (bool, bool) {
    let healthy = HealthStatus::HealthStatusHealthy as i32;
    let all_healthy = |critical: bool| {
        checks
            .iter()
            .filter(|c| c.is_critical == critical)
            .all(|c| c.status == healthy)
    };
    (all_healthy(true), all_healthy(false))
}

/// The overall status: unhealthy when a critical dependency is, degraded when only
/// non-critical ones are, healthy otherwise.
pub(super) fn overall_status(critical_healthy: bool, non_critical_healthy: bool) -> HealthStatus {
    match (critical_healthy, non_critical_healthy) {
        (false, _) => HealthStatus::HealthStatusUnhealthy,
        (true, false) => HealthStatus::HealthStatusDegraded,
        (true, true) => HealthStatus::HealthStatusHealthy,
    }
}
