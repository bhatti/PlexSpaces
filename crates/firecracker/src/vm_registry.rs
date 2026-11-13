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

//! # VM registry
//!
//! ## Purpose
//! Finds the Firecracker VMs of this node and stops one by id, also when another process
//! started it (the `plexspaces vm` CLI).
//!
//! ## Design Decisions
//! The registry is fed by the node's [`RuntimeDir`] and nothing else. It does not scan
//! `/tmp` or any other shared location, and it trusts an entry only when the VM directory is
//! private to this user and the API socket in it is a real socket owned by this user (see
//! [`RuntimeDir::trusted_socket`]). A socket another user drops into the directory tree, or
//! a symlink to a socket elsewhere, is never connected to.

use crate::api_client::FirecrackerApiClient;
use crate::error::{FirecrackerError, FirecrackerResult};
use crate::runtime_dir::RuntimeDir;
use crate::vm::VmState;
use std::path::Path;
use tokio::net::UnixStream;
use tokio::time::{sleep, timeout, Duration};

/// How long one state query may take before the VM counts as not responding.
const STATE_QUERY_TIMEOUT: Duration = Duration::from_secs(2);

/// Pause between checks of whether a VM's socket still accepts connections.
const EXIT_POLL_INTERVAL: Duration = Duration::from_millis(20);

/// VM registry entry
#[derive(Debug, Clone)]
pub struct VmRegistryEntry {
    /// VM ID
    pub vm_id: String,

    /// Socket path
    pub socket_path: String,

    /// Current VM state
    pub state: VmState,

    /// VM configuration (if available)
    pub config: Option<crate::config::VmConfig>,
}

/// VM Registry for discovering and tracking the VMs of one runtime directory
#[derive(Debug, Clone)]
pub struct VmRegistry {
    runtime: RuntimeDir,
}

impl VmRegistry {
    /// A registry over `runtime`.
    pub fn new(runtime: RuntimeDir) -> Self {
        Self { runtime }
    }

    /// A registry over the default runtime directory ([`RuntimeDir::open_default`]).
    ///
    /// # Errors
    /// Those of [`RuntimeDir::open_default`].
    pub fn open_default() -> FirecrackerResult<Self> {
        Ok(Self::new(RuntimeDir::open_default()?))
    }

    /// Discover the VMs in the runtime directory
    ///
    /// ## Returns
    /// One entry per VM directory that holds a trusted API socket. A VM that does not answer
    /// on its socket is listed as `Stopped`.
    pub async fn discover_vms(&self) -> FirecrackerResult<Vec<VmRegistryEntry>> {
        let mut vms = Vec::new();
        for vm_id in self.runtime.list_vm_ids()? {
            if let Some(entry) = self.entry_for(&vm_id).await? {
                vms.push(entry);
            }
        }
        Ok(vms)
    }

    async fn entry_for(&self, vm_id: &str) -> FirecrackerResult<Option<VmRegistryEntry>> {
        let Some(socket) = self.runtime.trusted_socket(vm_id)? else {
            return Ok(None);
        };
        let state = Self::get_vm_state(&socket).await;
        Ok(Some(VmRegistryEntry {
            vm_id: vm_id.to_string(),
            socket_path: socket.to_string_lossy().into_owned(),
            state,
            config: None,
        }))
    }

    /// Get VM state by connecting to socket
    async fn get_vm_state(socket_path: &Path) -> VmState {
        let client = FirecrackerApiClient::new(socket_path);
        match timeout(STATE_QUERY_TIMEOUT, client.get_instance_info()).await {
            // Map Firecracker state string to VmState
            Ok(Ok(info)) => match info.state.as_str() {
                "Running" => VmState::Running,
                "Paused" => VmState::Paused,
                _ => VmState::Ready, // Default to Ready for other states
            },
            // Socket exists but the VM is not answering
            Ok(Err(_)) | Err(_) => VmState::Stopped,
        }
    }

    /// Find VM by ID
    ///
    /// ## Arguments
    /// * `vm_id` - VM identifier
    ///
    /// ## Returns
    /// VM registry entry if found
    ///
    /// ## Errors
    /// [`FirecrackerError::InvalidId`] for an id that is not `[A-Za-z0-9_-]{1,64}`.
    pub async fn find_vm(&self, vm_id: &str) -> FirecrackerResult<Option<VmRegistryEntry>> {
        self.entry_for(vm_id).await
    }

    /// Get VM socket path from VM ID
    ///
    /// ## Arguments
    /// * `vm_id` - VM identifier
    ///
    /// ## Returns
    /// Socket path if VM is running
    pub async fn get_vm_socket_path(&self, vm_id: &str) -> FirecrackerResult<Option<String>> {
        Ok(self.find_vm(vm_id).await?.map(|entry| entry.socket_path))
    }

    /// Stops the VM `vm_id` of this runtime directory, whichever process started it.
    ///
    /// Sends Ctrl+Alt+Del, waits up to `grace` for the API socket to stop accepting
    /// connections (the Firecracker process has exited), and otherwise sends SIGKILL to the
    /// pid recorded when the VM was started and waits up to `grace` again. The VM's files
    /// are removed once it is gone.
    ///
    /// The pid file lives in the private VM directory and the kill is sent only while the
    /// socket still answers, so a recycled pid is not signalled.
    ///
    /// ## Errors
    /// - [`FirecrackerError::VmNotFound`]: no trusted socket for `vm_id`
    /// - [`FirecrackerError::VmOperationFailed`]: the process is still alive after the kill
    ///   or no pid was recorded to kill
    pub async fn stop_vm(&self, vm_id: &str, grace: Duration) -> FirecrackerResult<()> {
        let socket = self
            .runtime
            .trusted_socket(vm_id)?
            .ok_or_else(|| FirecrackerError::VmNotFound(vm_id.to_string()))?;

        let client = FirecrackerApiClient::new(&socket);
        if let Err(e) = timeout(grace, client.send_ctrl_alt_del()).await.unwrap_or_else(|_| {
            Err(FirecrackerError::VmOperationFailed(
                "Ctrl+Alt+Del timed out".to_string(),
            ))
        }) {
            tracing::warn!(vm_id = %vm_id, error = %e, "Graceful shutdown request failed; will kill");
        }

        if !wait_until_unreachable(&socket, grace).await {
            self.kill(vm_id, &socket, grace).await?;
        }
        self.runtime.remove_vm_dir(vm_id)
    }

    async fn kill(&self, vm_id: &str, socket: &Path, grace: Duration) -> FirecrackerResult<()> {
        let pid = self.runtime.read_pid(vm_id)?.ok_or_else(|| {
            FirecrackerError::VmOperationFailed(format!(
                "VM {vm_id} did not exit and no pid was recorded to kill"
            ))
        })?;
        let raw = i32::try_from(pid).map_err(|_| {
            FirecrackerError::VmOperationFailed(format!("Invalid pid {pid} recorded for VM {vm_id}"))
        })?;
        tracing::warn!(vm_id = %vm_id, pid, "VM did not exit gracefully; sending SIGKILL");
        nix::sys::signal::kill(nix::unistd::Pid::from_raw(raw), nix::sys::signal::Signal::SIGKILL)
            .map_err(|e| {
                FirecrackerError::VmOperationFailed(format!("Failed to kill pid {pid}: {e}"))
            })?;
        if wait_until_unreachable(socket, grace).await {
            Ok(())
        } else {
            Err(FirecrackerError::VmOperationFailed(format!(
                "VM {vm_id} is still running after SIGKILL"
            )))
        }
    }

    /// Register VM in ObjectRegistry
    ///
    /// ## Arguments
    /// * `ctx` - RequestContext for tenant isolation (first parameter)
    /// * `registry` - ObjectRegistry instance
    /// * `vm_entry` - VM registry entry to register
    ///
    /// ## Returns
    /// `Ok(())` on success
    ///
    /// ## Design Notes
    /// Registers VM with ObjectTypeVm in the unified object registry.
    /// This enables VM discovery alongside actors, tuplespaces, and services.
    pub async fn register_in_object_registry(
        ctx: &plexspaces_actor::RequestContext,
        registry: &plexspaces_actor::object_registry::ObjectRegistryImpl,
        vm_entry: &VmRegistryEntry,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        use plexspaces_proto::object_registry::v1::{HealthStatus, ObjectRegistration, ObjectType};

        // Map VM state to health status
        let health_status = match vm_entry.state {
            crate::vm::VmState::Running => HealthStatus::HealthStatusHealthy,
            crate::vm::VmState::Paused => HealthStatus::HealthStatusDegraded,
            crate::vm::VmState::Booting | crate::vm::VmState::Ready => {
                HealthStatus::HealthStatusStarting
            }
            crate::vm::VmState::Stopping => HealthStatus::HealthStatusStopping,
            crate::vm::VmState::Stopped | crate::vm::VmState::Failed => {
                HealthStatus::HealthStatusDead
            }
            crate::vm::VmState::Created => HealthStatus::HealthStatusStarting,
        };

        let registration = ObjectRegistration {
            object_id: vm_entry.vm_id.clone(),
            object_type: ObjectType::ObjectTypeVm as i32,
            object_category: "firecracker".to_string(),
            grpc_address: vm_entry.socket_path.clone(),
            // tenant_id and namespace come from RequestContext, not registration
            health_status: health_status as i32,
            labels: vec!["firecracker".to_string(), "microvm".to_string()],
            ..Default::default()
        };

        registry.register(ctx, registration).await?;
        Ok(())
    }
}

/// True once `socket` refuses connections (its process is gone) within `bound`.
async fn wait_until_unreachable(socket: &Path, bound: Duration) -> bool {
    let gone = async {
        while UnixStream::connect(socket).await.is_ok() {
            sleep(EXIT_POLL_INTERVAL).await;
        }
    };
    timeout(bound, gone).await.is_ok()
}
