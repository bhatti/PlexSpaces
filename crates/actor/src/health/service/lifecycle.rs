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

//! Node lifecycle transitions: startup complete and graceful shutdown with request draining.

use plexspaces_proto::system::v1::ServingStatus;
use tokio::time::{Duration, Instant};

use super::reporter::PlexSpacesHealthReporter;

impl PlexSpacesHealthReporter {
    /// Mark startup complete (NOT_SERVING → SERVING transition)
    ///
    /// ## Purpose
    /// Called by PlexSpacesNode after initialization completes:
    /// - gRPC server started
    /// - TupleSpace backend connected
    /// - Actor registry initialized
    /// - Initial actors spawned
    ///
    /// ## Arguments
    /// * `message` - Optional message explaining what was initialized
    ///
    /// ## Returns
    /// Startup duration
    ///
    /// ## Examples
    /// ```rust,ignore
    /// // After node initialization
    /// let duration = reporter.mark_startup_complete(None).await;
    /// tracing::warn!("Startup took {:?}", duration);
    /// ```
    pub async fn mark_startup_complete(&self, message: Option<String>) -> Duration {
        // SERVING is never published before the dependencies were seen. This waits for one
        // refresh, which a hung checker bounds at its timeout (5 s) plus the evaluator's
        // 1 s backstop.
        self.refresh_dependencies(Duration::ZERO).await;
        let startup_duration = self.started_at.elapsed();

        {
            let mut state = self.state.write().await;
            // Shutdown wins: a node that began shutting down never becomes SERVING again.
            if state.shutdown_in_progress {
                tracing::warn!("Startup completed after shutdown began; staying NOT_SERVING");
                return startup_duration;
            }
            state.serving_status = ServingStatus::ServingStatusServing as i32;
            state.reason = message.unwrap_or_else(|| "Startup complete".to_string());
            state.state_entered_at =
                Some(prost_types::Timestamp::from(std::time::SystemTime::now()));
            state.startup_complete = true;
            state.is_alive = true;
            state.is_ready = true;
        }
        self.set_core_services(ServingStatus::ServingStatusServing)
            .await;

        tracing::info!("Startup complete in {:?}, node SERVING", startup_duration);
        startup_duration
    }

    /// Begin graceful shutdown sequence
    ///
    /// ## Purpose
    /// Initiates graceful shutdown:
    /// 1. Set health to NOT_SERVING (K8s removes from service)
    /// 2. Drain in-flight requests (configurable timeout)
    /// 3. Return when ready for final shutdown
    ///
    /// ## Arguments
    /// * `drain_timeout` - Override default drain timeout (default: 30s from config)
    ///
    /// ## Returns
    /// Tuple of:
    /// - `requests_drained`: Number of requests drained
    /// - `drain_duration`: Time taken to drain
    /// - `drain_completed`: Whether drain completed or timed out
    ///
    /// ## Examples
    /// ```rust,ignore
    /// // On SIGTERM
    /// let (drained, duration, completed) = reporter.begin_shutdown(None).await;
    /// if !completed {
    ///     tracing::warn!("Warning: {} requests still in flight", drained);
    /// }
    /// ```
    pub async fn begin_shutdown(&self, drain_timeout: Option<Duration>) -> (u64, Duration, bool) {
        self.enter_shutdown().await;
        let timeout = drain_timeout.unwrap_or_else(|| self.configured_drain_timeout());
        self.drain_requests(timeout).await
    }

    /// Sets the node NOT_SERVING and raises the shutdown flags, without waiting for anything.
    ///
    /// Design decision: entering shutdown and draining are separate calls so that a caller with
    /// stages of its own (the node's quiesce, then drain) flips the status once and waits once.
    /// Calling it again does nothing; the shutdown hook runs once.
    pub async fn enter_shutdown(&self) {
        let first_call = {
            let mut state = self.state.write().await;
            let first_call = !state.shutdown_in_progress;
            if first_call {
                state.serving_status = ServingStatus::ServingStatusNotServing as i32;
                state.reason = "Graceful shutdown in progress".to_string();
                state.state_entered_at =
                    Some(prost_types::Timestamp::from(std::time::SystemTime::now()));
                state.shutdown_in_progress = true;
            }
            first_call
        };

        // The health service is the source of truth for shutdown: raise its own flag and the
        // node's (through the hook) so no new requests are accepted.
        if first_call {
            *self.shutdown_flag.write().await = true;
            if let Some(on_shutdown) = &self.on_shutdown {
                on_shutdown();
                tracing::info!("Node shutdown flag set via HealthService");
            }

            // NOT_SERVING makes Kubernetes stop routing traffic here immediately.
            self.set_core_services(ServingStatus::ServingStatusNotServing)
                .await;
            tracing::warn!("Graceful shutdown: NOT_SERVING");
        }
    }

    /// Waits until no request is in flight or `timeout` passes.
    ///
    /// ## Arguments
    /// * `timeout` - Maximum time to wait for draining
    ///
    /// ## Returns
    /// Tuple of (requests still in flight, time waited, whether the drain completed). Requests
    /// that finish exactly at the deadline count as drained.
    pub async fn drain_requests(&self, timeout: Duration) -> (u64, Duration, bool) {
        let start = Instant::now();
        let deadline = start + timeout;

        let (remaining, completed) = loop {
            // Registered before the count is read, so a drain that completes in between is
            // not missed.
            let drained = self.in_flight.drained();
            tokio::pin!(drained);
            drained.as_mut().enable();

            if self.in_flight.count() == 0 {
                break (0, true);
            }
            if tokio::time::timeout_at(deadline, drained).await.is_err() {
                let remaining = self.in_flight.count();
                break (remaining, remaining == 0);
            }
        };
        let waited = start.elapsed();
        if completed {
            tracing::info!(waited = ?waited, "In-flight requests drained");
        } else {
            tracing::warn!(
                "Drain timeout, {} requests still in flight after {:?}",
                remaining,
                waited
            );
        }
        (remaining, waited, completed)
    }

    /// Check if shutdown is in progress
    ///
    /// ## Returns
    /// `true` if shutdown is in progress, `false` otherwise
    pub async fn is_shutting_down(&self) -> bool {
        let flag = self.shutdown_flag.read().await;
        *flag
    }

    /// The drain timeout from the probe config, 30 seconds when unset.
    fn configured_drain_timeout(&self) -> Duration {
        Duration::from_secs(
            self.config
                .drain_timeout
                .as_ref()
                .map(|d| d.seconds as u64)
                .unwrap_or(DEFAULT_DRAIN_TIMEOUT_SECS),
        )
    }

    /// Sets the overall health and the core services to `status`, both in the reporter's own
    /// table and in the standard gRPC health service, and publishes the change.
    ///
    /// Shutdown wins: `SERVING` is skipped once shutdown began. The shutdown flag is checked
    /// under the state lock that the tables are written under, and `begin_shutdown` sets the
    /// flag under the write side of it, so a `SERVING` update either completes before the flag
    /// is raised (and the shutdown's `NOT_SERVING` follows it) or sees the flag and is skipped.
    pub(super) async fn set_core_services(&self, status: ServingStatus) {
        {
            let state = self.state.read().await;
            if state.shutdown_in_progress && status == ServingStatus::ServingStatusServing {
                return;
            }
            let mut service_status = self.service_status.write().await;
            for service in CORE_SERVICES {
                service_status.insert(service.to_string(), status.clone());
            }
            drop(service_status);

            let grpc_status = match status {
                ServingStatus::ServingStatusServing => tonic_health::ServingStatus::Serving,
                _ => tonic_health::ServingStatus::NotServing,
            };
            let mut reporter = self.reporter.lock().await;
            for service in CORE_SERVICES {
                reporter.set_service_status(service, grpc_status).await;
            }
        }
        self.publish().await;
    }
}

/// Drain timeout applied when the probe config does not set one.
const DEFAULT_DRAIN_TIMEOUT_SECS: u64 = 30;

/// The overall health entry (empty name) and the services whose status follows the node's
/// startup and shutdown.
const CORE_SERVICES: [&str; 4] = [
    "",
    "plexspaces.actor.v1.ActorService",
    "plexspaces.tuplespace.v1.TupleSpaceService",
    "plexspaces.supervisor.v1.SupervisorService",
];
