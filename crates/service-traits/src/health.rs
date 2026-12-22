// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.

//! Health checker and reporter traits.

use async_trait::async_trait;
use plexspaces_proto::system::v1::{
    DependencyCheck, DetailedHealthCheck, HealthStatus, NodeHealthState, NodeReadinessStatus,
    ServingStatus,
};
use prost_types::{Duration, Timestamp};
use std::time::SystemTime;
use thiserror::Error;

/// Error type for health checks.
#[derive(Debug, Error)]
pub enum HealthCheckError {
    /// The dependency answered and is unhealthy.
    #[error("Health check failed: {0}")]
    CheckFailed(String),

    /// The checker did not answer in time.
    #[error("Health check timeout: {0}")]
    Timeout(String),

    /// Any other failure inside the checker.
    #[error("Health check error: {0}")]
    Other(#[from] Box<dyn std::error::Error + Send + Sync>),
}

impl HealthCheckError {
    /// Return the proto error code for this error.
    pub fn code(&self) -> plexspaces_proto::node::v1::HealthCheckErrorCode {
        use plexspaces_proto::node::v1::HealthCheckErrorCode;
        match self {
            HealthCheckError::CheckFailed(_) => HealthCheckErrorCode::HealthCheckErrorCheckFailed,
            HealthCheckError::Timeout(_) => HealthCheckErrorCode::HealthCheckErrorTimeout,
            HealthCheckError::Other(_) => HealthCheckErrorCode::HealthCheckErrorOther,
        }
    }
}

/// Result type for health checks.
pub type HealthCheckResult = Result<(), HealthCheckError>;

/// Context for health checks.
#[derive(Debug, Clone)]
pub struct HealthCheckContext {
    /// Timeout for the check.
    pub timeout: Option<std::time::Duration>,
}

impl Default for HealthCheckContext {
    fn default() -> Self {
        Self {
            timeout: Some(std::time::Duration::from_secs(5)),
        }
    }
}

/// Health checker trait for dependencies.
#[async_trait]
pub trait HealthChecker: Send + Sync {
    /// Name of the dependency (e.g., "database", "redis", "external-api").
    fn name(&self) -> &str;

    /// Whether this dependency is critical for readiness/startup.
    fn is_critical(&self) -> bool;

    /// Perform the health check.
    async fn check(&self, ctx: &HealthCheckContext) -> HealthCheckResult;

    /// Get circuit breaker info if this checker is wrapped with a circuit breaker.
    async fn get_circuit_breaker_info(
        &self,
    ) -> Option<plexspaces_proto::system::v1::DependencyCircuitBreakerInfo> {
        None
    }
}

/// Trait for health reporting.
#[async_trait]
pub trait HealthReporter: Send + Sync {
    /// Liveness probe: false only when the process should be restarted.
    async fn is_alive(&self) -> bool;

    /// Readiness probe: whether traffic may be routed here, with the reason when it may not.
    async fn check_readiness(&self) -> (bool, Option<String>);

    /// Startup probe: whether startup finished, with the reason while it has not.
    async fn check_startup(&self) -> (bool, Option<String>);

    /// Readiness as a structured status (ready flag, reason and dependency checks).
    async fn get_readiness(&self) -> NodeReadinessStatus;

    /// The node's current health state and why it entered it.
    async fn get_state(&self) -> NodeHealthState;

    /// Result of every dependency check; `include_non_critical` adds the non-critical ones.
    async fn get_detailed_health(&self, include_non_critical: bool) -> DetailedHealthCheck;

    /// Moves the node to SERVING once startup finished; returns how long startup took. A node
    /// already shutting down stays NOT_SERVING.
    async fn mark_startup_complete(&self, message: Option<String>) -> Duration;

    /// Sets NOT_SERVING, then waits for in-flight requests up to `drain_timeout` (the configured
    /// default when `None`). Returns (requests still in flight, time waited, drain completed).
    async fn begin_shutdown(&self, drain_timeout: Option<Duration>) -> (u64, Duration, bool);

    /// Publishes the serving status of one named gRPC service (standard gRPC health protocol).
    async fn set_service_status(&self, service_name: &str, status: ServingStatus);

    /// Serving status of one named gRPC service.
    async fn get_service_status(&self, service_name: &str) -> ServingStatus;

    /// Serving status of every registered gRPC service, by name.
    async fn get_all_service_statuses(&self) -> std::collections::HashMap<String, ServingStatus>;

    /// True once shutdown has begun; new requests should be refused.
    async fn is_shutting_down(&self) -> bool;

    /// Check if node is ready (readiness probe).
    async fn is_ready(&self) -> bool;
}

/// Run a health check and return a DependencyCheck result.
pub async fn run_health_check(
    checker: &dyn HealthChecker,
    ctx: &HealthCheckContext,
) -> DependencyCheck {
    let start = SystemTime::now();
    let name = checker.name().to_string();
    let is_critical = checker.is_critical();

    let result = checker.check(ctx).await;
    let checked_at = SystemTime::now();
    let response_time = checked_at.duration_since(start).unwrap_or_default();
    let circuit_breaker_info = checker.get_circuit_breaker_info().await;

    match result {
        Ok(()) => DependencyCheck {
            name,
            is_critical,
            status: HealthStatus::HealthStatusHealthy as i32,
            error_message: String::new(),
            checked_at: Some(Timestamp::from(checked_at)),
            response_time: Some(Duration {
                seconds: response_time.as_secs() as i64,
                nanos: response_time.subsec_nanos() as i32,
            }),
            details: std::collections::HashMap::new(),
            circuit_breaker: circuit_breaker_info,
        },
        Err(e) => DependencyCheck {
            name,
            is_critical,
            status: HealthStatus::HealthStatusUnhealthy as i32,
            error_message: e.to_string(),
            checked_at: Some(Timestamp::from(checked_at)),
            response_time: Some(Duration {
                seconds: response_time.as_secs() as i64,
                nanos: response_time.subsec_nanos() as i32,
            }),
            details: std::collections::HashMap::new(),
            circuit_breaker: circuit_breaker_info,
        },
    }
}
