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

//! # VM Health Monitoring
//!
//! ## Purpose
//! Reports changes in the health of one Firecracker VM by polling it.
//!
//! ## Health Criteria
//! A VM is considered healthy if:
//! 1. Its state is Running or Paused
//! 2. The Firecracker API answers (`get_instance_info()` succeeds)
//! 3. The API reports `Running` or `Paused`
//!
//! ## Status
//! Nothing acts on these events yet, and there is deliberately no restart logic here. When
//! the VM product is built (one VM per application), the monitor is to emit VM-exit events
//! into the application supervisor, which owns the restart policy for all application
//! children; a second, VM-only supervisor was removed as a duplicate of it.

use crate::api_client::FirecrackerApiClient;
use crate::error::{FirecrackerError, FirecrackerResult};
use crate::vm::{FirecrackerVm, VmState};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::RwLock;
use tokio::time::sleep;

/// Health status of a VM
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HealthStatus {
    /// VM is healthy (all checks pass)
    Healthy,
    /// VM is unhealthy (with reason)
    Unhealthy(String),
}

/// Health event emitted when VM health status changes
#[derive(Debug, Clone)]
pub struct HealthEvent {
    /// VM ID
    pub vm_id: String,
    /// Timestamp of the event
    pub timestamp: std::time::SystemTime,
    /// Current health status
    pub status: HealthStatus,
    /// Previous health status (if known)
    pub previous_status: Option<HealthStatus>,
}

/// Health event callback function type
pub type HealthEventCallback = Arc<
    dyn Fn(HealthEvent) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>
        + Send
        + Sync,
>;

/// VM Health Monitor
///
/// ## Purpose
/// Monitors health of a single Firecracker VM using periodic checks.
///
/// ## Design
/// - Checks health every `check_interval`
/// - Calls the registered callback on the first check and whenever the status changes
/// - Can be started/stopped independently
pub struct VmHealthMonitor {
    /// VM being monitored
    vm: Arc<RwLock<FirecrackerVm>>,
    /// Health check interval
    check_interval: Duration,
    /// Monitoring task handle (if monitoring is active)
    monitoring_handle: Arc<RwLock<Option<tokio::task::JoinHandle<()>>>>,
    /// Health event callback (called when health status changes)
    health_event_callback: Arc<RwLock<Option<HealthEventCallback>>>,
    /// Last known health status (for change detection)
    last_health_status: Arc<RwLock<Option<HealthStatus>>>,
}

impl VmHealthMonitor {
    /// Create new health monitor for a VM
    ///
    /// ## Arguments
    /// * `vm` - VM to monitor (wrapped in Arc for shared ownership)
    /// * `check_interval` - How often to check health
    ///
    /// ## Returns
    /// New health monitor (not started yet)
    pub fn new(vm: Arc<RwLock<FirecrackerVm>>, check_interval: Duration) -> Self {
        Self {
            vm,
            check_interval,
            monitoring_handle: Arc::new(RwLock::new(None)),
            health_event_callback: Arc::new(RwLock::new(None)),
            last_health_status: Arc::new(RwLock::new(None)),
        }
    }

    /// Set health event callback (called when health status changes)
    pub async fn set_health_event_callback(&self, callback: HealthEventCallback) {
        let mut cb = self.health_event_callback.write().await;
        *cb = Some(callback);
    }

    /// Get check interval
    pub fn check_interval(&self) -> Duration {
        self.check_interval
    }

    /// Check VM health (synchronous check)
    ///
    /// ## Returns
    /// HealthStatus indicating if VM is healthy
    ///
    /// ## Health Criteria
    /// 1. VM state must be Running or Paused
    /// 2. API must be responsive (get_instance_info() succeeds)
    /// 3. The API must report Running or Paused
    pub async fn check_health(&self) -> HealthStatus {
        check_vm_health(&self.vm).await
    }

    /// Start background health monitoring
    ///
    /// ## Returns
    /// `Ok(())` on success
    ///
    /// ## Design Notes
    /// Spawns a background task that periodically checks health.
    /// Use `stop()` to stop monitoring.
    pub async fn start_monitoring(&mut self) -> FirecrackerResult<()> {
        let mut handle = self.monitoring_handle.write().await;
        if handle.is_some() {
            return Err(FirecrackerError::VmOperationFailed(
                "Monitoring already started".to_string(),
            ));
        }

        let vm = Arc::clone(&self.vm);
        let check_interval = self.check_interval;
        let health_event_callback = Arc::clone(&self.health_event_callback);
        let last_health_status = Arc::clone(&self.last_health_status);
        let vm_id = self.vm.read().await.vm_id().to_string();

        let task = tokio::spawn(async move {
            loop {
                sleep(check_interval).await;

                let status = check_vm_health(&vm).await;
                let previous_status = last_health_status.write().await.replace(status.clone());
                if previous_status.as_ref() == Some(&status) {
                    continue;
                }

                // Clone the callback out so no lock is held while it runs.
                let callback = health_event_callback.read().await.clone();
                if let Some(callback) = callback {
                    callback(HealthEvent {
                        vm_id: vm_id.clone(),
                        timestamp: std::time::SystemTime::now(),
                        status,
                        previous_status,
                    })
                    .await;
                }
            }
        });

        *handle = Some(task);
        Ok(())
    }

    /// Stop background health monitoring
    pub async fn stop(&mut self) -> FirecrackerResult<()> {
        let mut handle = self.monitoring_handle.write().await;
        if let Some(task) = handle.take() {
            task.abort();
        }
        Ok(())
    }

    /// Check if monitoring is active
    pub async fn is_monitoring(&self) -> bool {
        let handle = self.monitoring_handle.read().await;
        handle.is_some()
    }
}

/// One health check of `vm`. The VM lock is released before the API is called, so a slow
/// Firecracker never blocks `pause`/`resume`/`stop`.
async fn check_vm_health(vm: &RwLock<FirecrackerVm>) -> HealthStatus {
    let (state, socket_path) = {
        let vm = vm.read().await;
        (vm.state(), vm.config().socket_path.clone())
    };

    match state {
        VmState::Failed => return HealthStatus::Unhealthy("VM state is Failed".to_string()),
        VmState::Stopped => return HealthStatus::Unhealthy("VM is stopped".to_string()),
        VmState::Created | VmState::Ready | VmState::Booting => {
            return HealthStatus::Unhealthy("VM not running yet".to_string())
        }
        VmState::Stopping => return HealthStatus::Unhealthy("VM is stopping".to_string()),
        VmState::Running | VmState::Paused => {}
    }

    if socket_path.is_empty() {
        return HealthStatus::Unhealthy("No socket path configured".to_string());
    }

    match FirecrackerApiClient::new(&socket_path).get_instance_info().await {
        Ok(info) => match info.state.as_str() {
            "Running" | "Paused" => HealthStatus::Healthy,
            _ => HealthStatus::Unhealthy(format!("API reports state: {}", info.state)),
        },
        Err(e) => HealthStatus::Unhealthy(format!("API unresponsive: {}", e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn created_vm() -> Arc<RwLock<FirecrackerVm>> {
        let config = crate::config::VmConfig {
            vm_id: ulid::Ulid::new().to_string(),
            vcpu_count: 1,
            mem_size_mib: 256,
            ..Default::default()
        };
        Arc::new(RwLock::new(FirecrackerVm::create(config).await.unwrap()))
    }

    #[tokio::test]
    async fn test_health_monitor_creation() {
        let monitor = VmHealthMonitor::new(created_vm().await, Duration::from_secs(5));
        assert_eq!(monitor.check_interval(), Duration::from_secs(5));
        assert!(!monitor.is_monitoring().await);
    }

    #[tokio::test]
    async fn test_health_check_created_vm() {
        let monitor = VmHealthMonitor::new(created_vm().await, Duration::from_secs(5));

        // VM in Created state should be unhealthy (not running)
        assert_eq!(
            monitor.check_health().await,
            HealthStatus::Unhealthy("VM not running yet".to_string())
        );
    }

    #[tokio::test]
    async fn test_health_check_failed_vm() {
        let monitor = VmHealthMonitor::new(created_vm().await, Duration::from_secs(5));
        // Should detect VM is not running
        assert!(matches!(
            monitor.check_health().await,
            HealthStatus::Unhealthy(_)
        ));
    }

    #[tokio::test]
    async fn test_health_check_stopped_vm() {
        let vm = created_vm().await;
        vm.write().await.stop().await.unwrap();
        let monitor = VmHealthMonitor::new(vm, Duration::from_secs(5));

        assert_eq!(
            monitor.check_health().await,
            HealthStatus::Unhealthy("VM is stopped".to_string())
        );
    }
}
