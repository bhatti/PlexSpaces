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

//! [`SystemServiceImpl`] and the gRPC `SystemService` handlers. The handlers delegate to
//! the health reporter or to the builders in the sibling modules.

// Use HealthReporter trait from core - no dependency on node
use plexspaces_actor::HealthReporter;
use plexspaces_proto::system::v1::system_service_server::SystemService;
use plexspaces_proto::system::v1::*;
use plexspaces_service_traits::NodeShutdown;
use regex::Regex;
use std::sync::Arc;
use tonic::{Request, Response, Status};

use super::shutdown_status::build_shutdown_status;
use super::system_info::build_system_info;
use crate::host_metrics::{build_system_metrics, unix_now, HostMetricsSampler};

/// System Service implementation
pub struct SystemServiceImpl {
    /// Health reporter for dependency checks
    pub(super) health_reporter: Arc<dyn HealthReporter>,
    /// The node-wide host sampler behind `GetMetrics`, shared with the dashboard service so the
    /// host is read once per TTL no matter who asks.
    pub(crate) host_metrics: Arc<HostMetricsSampler>,
    /// How `Shutdown` starts the node's shutdown (a trait because this crate is below the node).
    node_shutdown: Arc<dyn NodeShutdown>,
}

impl SystemServiceImpl {
    /// Create new SystemService implementation; `host_metrics` is the node's shared sampler and
    /// `node_shutdown` starts the node's shutdown for the `Shutdown` RPC.
    pub fn new(
        health_reporter: Arc<dyn HealthReporter>,
        host_metrics: Arc<HostMetricsSampler>,
        node_shutdown: Arc<dyn NodeShutdown>,
    ) -> Self {
        Self {
            health_reporter,
            host_metrics,
            node_shutdown,
        }
    }
}

/// Describes a backup request; backup creation is not implemented, so nothing is written and
/// the size is only an estimate.
fn requested_backup(req: &CreateBackupRequest) -> BackupInfo {
    // For now, backup creation is not implemented
    // In the future, we could backup actor state, journal entries, etc.
    let backup_id = format!("backup-{}", ulid::Ulid::new());

    BackupInfo {
        id: backup_id,
        r#type: req.r#type,
        status: 0, // BackupStatus::BackupStatusUnspecified
        created_at: Some(plexspaces_proto::prost_types::Timestamp {
            seconds: chrono::Utc::now().timestamp(),
            nanos: 0,
        }),
        completed_at: None,
        size_bytes: if req.components.is_empty() {
            // Full backup - no size estimate until backup walks real components
            0
        } else {
            // Partial backup - estimate based on component count
            req.components.len() as u64 * 1024 * 1024 // 1MB per component estimate
        },
        location: req.destination.clone(),
        checksum: String::new(),
        components: req.components.clone(),
        error: String::new(),
    }
}

#[async_trait::async_trait]
impl SystemService for SystemServiceImpl {
    async fn get_system_info(
        &self,
        request: Request<GetSystemInfoRequest>,
    ) -> Result<Response<GetSystemInfoResponse>, Status> {
        let req = request.into_inner();
        let include_details = req.include_details;

        // Record metrics
        metrics::counter!("plexspaces_node_system_info_requests_total",
            "include_details" => include_details.to_string()
        )
        .increment(1);
        if tracing::enabled!(tracing::Level::DEBUG) {
            tracing::debug!(
                "System info requested (include_details: {})",
                include_details
            );
        }

        Ok(Response::new(GetSystemInfoResponse {
            request_id: req.request_id.clone(),
            system_info: Some(build_system_info()),
        }))
    }

    async fn get_health(
        &self,
        request: Request<GetHealthRequest>,
    ) -> Result<Response<GetHealthResponse>, Status> {
        let req = request.into_inner();
        let components = req.components;

        // Record metrics
        metrics::counter!("plexspaces_node_health_requests_total").increment(1);
        if tracing::enabled!(tracing::Level::DEBUG) {
            tracing::debug!("Health check requested (components: {:?})", components);
        }

        // Use detailed health check (same as get_detailed_health but simpler response)
        let health = self
            .health_reporter
            .get_detailed_health(true) // Include non-critical for comprehensive health
            .await;

        // Convert to GetHealthResponse (use component_checks, not dependency_checks)
        Ok(Response::new(GetHealthResponse {
            request_id: req.request_id.clone(),
            overall_status: health.overall_status,
            checks: health.component_checks,
        }))
    }

    async fn get_detailed_health(
        &self,
        request: Request<GetDetailedHealthRequest>,
    ) -> Result<Response<GetDetailedHealthResponse>, Status> {
        let req = request.into_inner();
        let include_non_critical = req.include_non_critical;

        let health = self
            .health_reporter
            .get_detailed_health(include_non_critical)
            .await;

        Ok(Response::new(GetDetailedHealthResponse {
            request_id: req.request_id.clone(),
            health: Some(health),
        }))
    }

    async fn liveness_probe(
        &self,
        _request: Request<LivenessProbeRequest>,
    ) -> Result<Response<LivenessProbeResponse>, Status> {
        let is_alive = self.health_reporter.is_alive().await;
        let http_status_code = if is_alive { 200 } else { 503 };

        Ok(Response::new(LivenessProbeResponse {
            request_id: ulid::Ulid::new().to_string(),
            is_alive,
            http_status_code,
        }))
    }

    async fn readiness_probe(
        &self,
        _request: Request<ReadinessProbeRequest>,
    ) -> Result<Response<ReadinessProbeResponse>, Status> {
        let (is_ready, not_ready_reason) = self.health_reporter.check_readiness().await;
        let http_status_code = if is_ready { 200 } else { 503 };

        Ok(Response::new(ReadinessProbeResponse {
            request_id: ulid::Ulid::new().to_string(),
            is_ready,
            http_status_code,
            not_ready_reason: not_ready_reason.unwrap_or_default(),
        }))
    }

    async fn startup_probe(
        &self,
        _request: Request<StartupProbeRequest>,
    ) -> Result<Response<StartupProbeResponse>, Status> {
        let (startup_complete, not_complete_reason) = self.health_reporter.check_startup().await;
        let http_status_code = if startup_complete { 200 } else { 503 };

        Ok(Response::new(StartupProbeResponse {
            request_id: ulid::Ulid::new().to_string(),
            startup_complete,
            http_status_code,
            not_complete_reason: not_complete_reason.unwrap_or_default(),
        }))
    }

    async fn get_node_readiness(
        &self,
        _request: Request<GetNodeReadinessRequest>,
    ) -> Result<Response<GetNodeReadinessResponse>, Status> {
        let readiness = self.health_reporter.get_readiness().await;

        Ok(Response::new(GetNodeReadinessResponse {
            request_id: ulid::Ulid::new().to_string(),
            readiness: Some(readiness),
        }))
    }

    async fn mark_startup_complete(
        &self,
        request: Request<MarkStartupCompleteRequest>,
    ) -> Result<Response<MarkStartupCompleteResponse>, Status> {
        let req = request.into_inner();
        let duration = self
            .health_reporter
            .mark_startup_complete(Some(req.message))
            .await;

        let state = self.health_reporter.get_state().await;
        let status = if state.startup_complete {
            ServingStatus::ServingStatusServing
        } else {
            ServingStatus::ServingStatusNotServing
        };

        Ok(Response::new(MarkStartupCompleteResponse {
            request_id: req.request_id.clone(),
            status: status as i32,
            startup_duration: Some(duration),
        }))
    }

    async fn begin_shutdown(
        &self,
        request: Request<BeginShutdownRequest>,
    ) -> Result<Response<BeginShutdownResponse>, Status> {
        let req = request.into_inner();
        let drain_timeout = req.drain_timeout;

        let (requests_drained, drain_duration, drain_completed) =
            self.health_reporter.begin_shutdown(drain_timeout).await;

        Ok(Response::new(BeginShutdownResponse {
            request_id: req.request_id.clone(),
            requests_drained,
            drain_duration: Some(drain_duration),
            drain_completed,
        }))
    }

    async fn get_metrics(
        &self,
        request: Request<GetMetricsRequest>,
    ) -> Result<Response<GetMetricsResponse>, Status> {
        let _req = request.into_inner();

        // Record metrics
        metrics::counter!("plexspaces_node_metrics_requests_total").increment(1);
        if tracing::enabled!(tracing::Level::DEBUG) {
            tracing::debug!("Metrics requested");
        }

        // Host figures describe the whole machine, so `GetMetrics` is a system-only RPC (see the
        // policy table). This service has no view of actors, so `components` stays unset.
        let host = self.host_metrics.snapshot_async().await;
        Ok(Response::new(GetMetricsResponse {
            request_id: ulid::Ulid::new().to_string(),
            metrics: vec![build_system_metrics(host.as_deref(), None, unix_now())],
        }))
    }

    async fn get_config(
        &self,
        request: Request<GetConfigRequest>,
    ) -> Result<Response<GetConfigResponse>, Status> {
        let req = request.into_inner();
        let key_pattern = req.key_pattern;
        let _include_secrets = req.include_secrets;

        // Record metrics
        metrics::counter!("plexspaces_node_config_requests_total").increment(1);
        if tracing::enabled!(tracing::Level::DEBUG) {
            tracing::debug!("Config retrieval requested (pattern: {})", key_pattern);
        }

        // Get node config if available via ServiceLocator::get_node_config()
        let mut settings: Vec<plexspaces_proto::system::v1::ConfigSetting> = vec![];

        // Filter by pattern if provided
        if !key_pattern.is_empty() {
            // Simple glob matching (supports * wildcard)
            let pattern = key_pattern.replace("*", ".*");
            let regex = Regex::new(&format!("^{}$", pattern))
                .map_err(|e| Status::invalid_argument(format!("Invalid key pattern: {}", e)))?;

            settings.retain(|s: &_| regex.is_match(&s.key));
        }

        Ok(Response::new(GetConfigResponse {
            request_id: req.request_id.clone(),
            settings,
        }))
    }

    async fn set_config(
        &self,
        request: Request<SetConfigRequest>,
    ) -> Result<Response<SetConfigResponse>, Status> {
        let req = request.into_inner();

        // Record metrics
        metrics::counter!("plexspaces_node_config_updates_total").increment(1);
        tracing::info!("Config update requested ({} settings)", req.settings.len());

        // For now, config updates are read-only (NodeConfig is immutable after creation)
        // In the future, we could support dynamic config updates
        // For now, return error indicating config is read-only
        Err(Status::failed_precondition(
            "Configuration is read-only. Node configuration must be set at startup.",
        ))
    }

    async fn get_logs(
        &self,
        request: Request<GetLogsRequest>,
    ) -> Result<Response<GetLogsResponse>, Status> {
        let _req = request.into_inner();

        // Record metrics
        metrics::counter!("plexspaces_node_logs_requests_total").increment(1);
        if tracing::enabled!(tracing::Level::DEBUG) {
            tracing::debug!("Log retrieval requested");
        }

        // For now, log retrieval is not implemented
        // In the future, we could integrate with a log aggregation system
        // or return recent logs from memory buffer
        Ok(Response::new(GetLogsResponse {
            request_id: ulid::Ulid::new().to_string(),
            entries: vec![], // Empty for now
            page_response: None,
        }))
    }

    async fn create_backup(
        &self,
        request: Request<CreateBackupRequest>,
    ) -> Result<Response<CreateBackupResponse>, Status> {
        let req = request.into_inner();

        // Record metrics
        // The enum value is caller input: unknown values share one label.
        let backup_type = BackupType::try_from(req.r#type)
            .map_or("unknown", |backup_type| backup_type.as_str_name());
        metrics::counter!("plexspaces_node_backup_requests_total", "backup_type" => backup_type)
            .increment(1);
        tracing::info!("Backup creation requested (type: {})", req.r#type);

        Ok(Response::new(CreateBackupResponse {
            request_id: req.request_id.clone(),
            backup: Some(requested_backup(&req)),
        }))
    }

    async fn list_backups(
        &self,
        _request: Request<ListBackupsRequest>,
    ) -> Result<Response<ListBackupsResponse>, Status> {
        // Record metrics
        metrics::counter!("plexspaces_node_backup_list_requests_total").increment(1);
        if tracing::enabled!(tracing::Level::DEBUG) {
            tracing::debug!("Backup listing requested");
        }

        // For now, return empty list (no backups implemented yet)
        use plexspaces_proto::common::v1::PageResponse;
        Ok(Response::new(ListBackupsResponse {
            request_id: ulid::Ulid::new().to_string(),
            backups: vec![],
            page_response: Some(PageResponse {
                request_id: ulid::Ulid::new().to_string(),
                offset: 0,
                limit: 0,
                has_next: false,
                total_size: 0,
                total_size_known: true,
            }),
        }))
    }

    async fn get_shutdown_status(
        &self,
        _request: Request<GetShutdownStatusRequest>,
    ) -> Result<Response<GetShutdownStatusResponse>, Status> {
        // Record metrics
        metrics::counter!("plexspaces_node_shutdown_status_requests_total").increment(1);
        if tracing::enabled!(tracing::Level::DEBUG) {
            tracing::debug!("Shutdown status requested");
        }

        // Get shutdown state from health reporter
        let state = self.health_reporter.get_state().await;

        Ok(Response::new(GetShutdownStatusResponse {
            request_id: ulid::Ulid::new().to_string(),
            status: Some(build_shutdown_status(state)),
        }))
    }

    async fn restore_backup(
        &self,
        request: Request<RestoreBackupRequest>,
    ) -> Result<Response<RestoreBackupResponse>, Status> {
        let req = request.into_inner();

        // Record metrics
        metrics::counter!("plexspaces_node_backup_restore_requests_total").increment(1);
        tracing::info!(
            "Backup restoration requested (backup_id: {})",
            req.backup_id
        );

        // For now, backup restoration is not implemented
        // In the future, we could restore actor state, journal entries, etc.
        Err(Status::unimplemented(
            "Backup restoration not yet implemented",
        ))
    }

    async fn shutdown(
        &self,
        request: Request<ShutdownRequest>,
    ) -> Result<Response<ShutdownResponse>, Status> {
        let req = request.into_inner();

        // Unlabelled on purpose: the request has no field that could vary the sequence, so
        // there is nothing to split the count by.
        metrics::counter!("plexspaces_node_shutdown_requests_total").increment(1);
        tracing::info!(reason = %req.reason, "Shutdown requested");

        // Design decision: this RPC starts the node's full
        // single-flight shutdown in the background and answers "accepted" at once, as Envoy's
        // /quitquitquit and Consul's `leave` do. The sequence stops the node and drops the
        // connection this very request arrived on, so a handler that waited for it could never
        // report the outcome anyway; callers follow `GetShutdownStatus` or the health status.
        // The limits are the node's configured ones (release config `shutdown` budget); the
        // request deliberately has no `graceful` flag or `timeout` (the RPC ignored them, and a
        // per-call timeout would be a hidden way around the operator's budget). `BeginShutdown` stays drain-only. Rejected: awaiting the sequence in the
        // handler (the response is cut off by the listener stopping, and the shutdown would
        // depend on the caller's connection), and draining here as before (applications kept
        // running and the node stayed registered).
        let started = self.node_shutdown.shutdown_in_background();

        Ok(Response::new(ShutdownResponse {
            request_id: req.request_id,
            accepted: true,
            message: if started {
                "Shutdown accepted; the node is shutting down in the background".to_string()
            } else {
                "Shutdown accepted; a shutdown is already in progress or finished, nothing was started"
                    .to_string()
            },
        }))
    }
}
