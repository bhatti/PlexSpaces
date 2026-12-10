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

//! # Firecracker VM Lifecycle Management
//!
//! ## Purpose
//! Provides high-level VM lifecycle management wrapping the Firecracker API client.
//!
//! ## Architecture Context
//! This module implements the VM abstraction for PlexSpaces, managing the full
//! lifecycle of Firecracker microVMs from creation through shutdown.
//!
//! ## Why This Exists
//! - Higher-level API than FirecrackerApiClient (config → running VM)
//! - Manages Firecracker process lifecycle (spawn, monitor, kill)
//! - Tracks VM state transitions (Created → Ready → Booting → Running → Stopped)
//! - Provides error recovery and cleanup
//!
//! ## Design Decisions
//! - Each `FirecrackerVm` instance manages ONE microVM
//! - The VM id is validated (`^[A-Za-z0-9_-]{1,64}$`) before it is used in any path
//! - Every host file lives in the per-node [`RuntimeDir`] (mode 0700), never in `/tmp`
//! - The Firecracker process is `kill_on_drop` and is killed, with its socket and TAP
//!   devices removed, on every error between spawn and a successful start
//! - `Drop` never waits: it signals the process and removes files; TAP deletion runs as a
//!   detached task when a Tokio runtime is available
//! - Waiting is event driven where the OS allows it (process exit, socket connect) and
//!   bounded by [`VmTimeouts`]
//!
//! ## Usage
//! ```rust,no_run
//! use plexspaces_firecracker::{FirecrackerVm, VmConfig, VmState};
//!
//! # async fn example() -> Result<(), Box<dyn std::error::Error>> {
//! let config = VmConfig::default();
//! let mut vm = FirecrackerVm::create(config).await?;
//!
//! // Spawn Firecracker and configure machine, kernel, drives and interfaces
//! vm.start_firecracker().await?;
//!
//! // Boot VM (< 200ms target)
//! vm.boot().await?;
//! assert_eq!(vm.state(), VmState::Running);
//!
//! // Pause/resume
//! vm.pause().await?;
//! vm.resume().await?;
//!
//! // Stop VM
//! vm.stop().await?;
//! # Ok(())
//! # }
//! ```

use crate::api_client::FirecrackerApiClient;
use crate::config::VmConfig;
use crate::error::{FirecrackerError, FirecrackerResult};
use crate::network::{tap_name_for, IpTapDevices, TapDevices};
use crate::runtime_dir::{RuntimeDir, VmPaths};
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::Arc;
use tokio::net::UnixStream;
use tokio::process::{Child, Command};
use tokio::time::{sleep, timeout, Duration};

/// VM state enumeration
///
/// ## Purpose
/// Tracks the lifecycle state of a Firecracker microVM.
///
/// ## State Transitions
/// ```text
/// Created → Booting → Running → [Paused → Running]
///                              → [Stopping → Stopped]
///                              → [Failed]
/// ```
///
/// ## Design Notes
/// - State machine enforced by FirecrackerVm methods
/// - Invalid transitions return VmOperationFailed error
/// - Failed state is terminal (must create new VM)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VmState {
    /// VM created, Firecracker process not started yet
    Created,

    /// Firecracker process started, API socket available
    Ready,

    /// Kernel booting (InstanceStart called)
    Booting,

    /// VM fully operational
    Running,

    /// Execution paused (can resume)
    Paused,

    /// Shutdown in progress
    Stopping,

    /// Fully stopped, resources released
    Stopped,

    /// Failed to boot or crashed
    Failed,
}

/// Bounds on every wait of the VM lifecycle.
///
/// ## Purpose
/// Each wait ends when its event happens (process exit, socket accepting connections,
/// instance reporting `Running`) or when its bound elapses; the poll interval only says how
/// often the conditions that have no event are re-checked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VmTimeouts {
    /// How long the API socket may take to accept connections after the process starts.
    pub socket_ready: Duration,
    /// How long configuring machine, kernel, drives and interfaces may take in total.
    pub configure: Duration,
    /// How long the instance may take to report `Running` after `InstanceStart`.
    pub boot: Duration,
    /// How long a graceful shutdown may take before the process is killed.
    pub stop_grace: Duration,
    /// Pause between re-checks of the socket and of the instance state.
    pub poll_interval: Duration,
}

impl Default for VmTimeouts {
    fn default() -> Self {
        Self {
            socket_ready: Duration::from_secs(5),
            configure: Duration::from_secs(10),
            boot: Duration::from_secs(2),
            stop_grace: Duration::from_secs(5),
            poll_interval: Duration::from_millis(20),
        }
    }
}

/// The runtime directory and files of a started VM.
struct ActiveRuntime {
    dir: RuntimeDir,
    paths: VmPaths,
}

/// Firecracker VM instance
///
/// ## Purpose
/// High-level abstraction for managing a single Firecracker microVM.
///
/// ## Why This Exists
/// - Simplifies VM lifecycle management (no need to manually call API)
/// - Automatically spawns and monitors Firecracker process
/// - Ensures cleanup (kills process on drop)
/// - Provides state machine validation
///
/// ## Design Notes
/// - One instance = one microVM
/// - The runtime directory defaults to [`crate::runtime_dir::default_root`]
/// - Firecracker binary path configurable (default: /usr/bin/firecracker)
///
/// ## Example
/// ```rust,no_run
/// # use plexspaces_firecracker::{FirecrackerVm, VmConfig};
/// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
/// let config = VmConfig {
///     vm_id: ulid::Ulid::new().to_string(),
///     vcpu_count: 2,
///     mem_size_mib: 512,
///     ..Default::default()
/// };
///
/// let mut vm = FirecrackerVm::create(config).await?;
/// vm.start_firecracker().await?;
/// vm.boot().await?;
/// # Ok(())
/// # }
/// ```
pub struct FirecrackerVm {
    /// VM configuration
    config: VmConfig,

    /// Current VM state
    state: VmState,

    /// Firecracker API client
    api_client: Option<FirecrackerApiClient>,

    /// Firecracker process handle
    process: Option<Child>,

    /// Path to Firecracker binary
    firecracker_binary: PathBuf,

    /// Whether to disable seccomp filtering (useful in Docker/emulated environments)
    no_seccomp: bool,

    /// Runtime directory root; the default root when unset
    runtime_root: Option<PathBuf>,

    /// Files of the running process; set between a successful start and stop
    runtime: Option<ActiveRuntime>,

    /// Creates and deletes the TAP devices this VM owns
    tap_devices: Arc<dyn TapDevices>,

    /// TAP devices this VM created (and so deletes)
    owned_taps: Vec<String>,

    /// Bounds on the waits of the lifecycle
    timeouts: VmTimeouts,
}

// Manual Debug implementation (Child doesn't implement Debug)
impl std::fmt::Debug for FirecrackerVm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FirecrackerVm")
            .field("vm_id", &self.config.vm_id)
            .field("state", &self.state)
            .field("vcpu_count", &self.config.vcpu_count)
            .field("mem_size_mib", &self.config.mem_size_mib)
            .field("socket_path", &self.config.socket_path)
            .field("process_running", &self.process.is_some())
            .finish()
    }
}

impl FirecrackerVm {
    /// Create new VM instance (but don't start Firecracker yet)
    ///
    /// ## Arguments
    /// * `config` - VM configuration
    ///
    /// ## Returns
    /// New VM in Created state
    ///
    /// ## Errors
    /// Those of [`VmConfig::validate`]: a bad VM id, vCPU count or memory size.
    ///
    /// ## Design Notes
    /// This is async but returns immediately. No I/O happens until `start_firecracker()`.
    ///
    /// ## Example
    /// ```rust,no_run
    /// # use plexspaces_firecracker::{FirecrackerVm, VmConfig};
    /// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
    /// let config = VmConfig::default();
    /// let vm = FirecrackerVm::create(config).await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn create(config: VmConfig) -> FirecrackerResult<Self> {
        config.validate()?;

        let no_seccomp = std::env::var("FIRECRACKER_NO_SECCOMP")
            .map(|v| v == "1" || v.to_lowercase() == "true")
            .unwrap_or(false);
        if no_seccomp {
            tracing::warn!(vm_id = %config.vm_id, "FIRECRACKER_NO_SECCOMP is set: seccomp filtering is off");
        }

        Ok(Self {
            config,
            state: VmState::Created,
            api_client: None,
            process: None,
            firecracker_binary: PathBuf::from("/usr/bin/firecracker"),
            no_seccomp,
            runtime_root: None,
            runtime: None,
            tap_devices: Arc::new(IpTapDevices),
            owned_taps: Vec::new(),
            timeouts: VmTimeouts::default(),
        })
    }

    /// Start Firecracker process and configure VM
    ///
    /// ## Returns
    /// `Ok(())` on success, VM state transitions to Ready
    ///
    /// ## Errors
    /// - [`FirecrackerError::VmCreationFailed`]: Firecracker binary not found, exited, or did
    ///   not open its API socket in time
    /// - [`FirecrackerError::ConfigurationError`]: Firecracker rejected the configuration
    /// - [`FirecrackerError::InsecureRuntimeDir`]: the runtime directory is not private
    ///
    /// ## Side Effects
    /// - Creates `<runtime dir>/<vm_id>/` (mode 0700) with the API socket, pid file and log
    /// - Spawns Firecracker (own process group, killed if this future is dropped)
    /// - Creates a TAP device for each interface without a `host_dev_name`
    /// - Configures machine, boot source, drives, network interfaces
    ///
    /// On any error the process is killed and the files and TAP devices created so far are
    /// removed; the VM stays in `Created`.
    ///
    /// ## Example
    /// ```rust,no_run
    /// # use plexspaces_firecracker::{FirecrackerVm, VmConfig};
    /// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
    /// # let mut vm = FirecrackerVm::create(VmConfig::default()).await?;
    /// vm.start_firecracker().await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn start_firecracker(&mut self) -> FirecrackerResult<()> {
        if self.state != VmState::Created {
            return Err(FirecrackerError::VmOperationFailed(format!(
                "Cannot start Firecracker in state {:?}",
                self.state
            )));
        }

        let dir = match &self.runtime_root {
            Some(root) => RuntimeDir::open(root)?,
            None => RuntimeDir::open_default()?,
        };
        // Starting over a live VM would delete the socket it is serving on.
        if let Some(live) = dir.trusted_socket(&self.config.vm_id)? {
            if UnixStream::connect(&live).await.is_ok() {
                return Err(FirecrackerError::VmOperationFailed(format!(
                    "VM {} is already running",
                    self.config.vm_id
                )));
            }
        }
        let paths = dir.prepare_vm_dir(&self.config.vm_id)?;
        let socket = paths.socket.to_string_lossy().into_owned();
        if !self.config.socket_path.is_empty() && self.config.socket_path != socket {
            // A file at a caller-chosen path would be deleted before the spawn, and nothing
            // would prove it is ours to delete.
            self.discard_files(&dir);
            return Err(FirecrackerError::ConfigurationError(format!(
                "socket_path must be empty or {socket}, got {}",
                self.config.socket_path
            )));
        }

        let mut child = match self.spawn(&dir, &paths) {
            Ok(child) => child,
            Err(e) => {
                self.discard_files(&dir);
                return Err(e);
            }
        };

        match self.bring_up(&mut child, &dir, &paths).await {
            Ok(api_client) => {
                self.config.socket_path = socket;
                self.state = VmState::Ready;
                self.api_client = Some(api_client);
                self.process = Some(child);
                self.runtime = Some(ActiveRuntime { dir, paths });
                Ok(())
            }
            Err(e) => {
                // `child` is also `kill_on_drop`, so a cancelled start still ends the process.
                let _ = child.kill().await;
                tracing::warn!(
                    vm_id = %self.config.vm_id,
                    error = %e,
                    firecracker_log = %read_log_tail(&paths.log_file),
                    "Firecracker start failed; cleaning up"
                );
                self.release_host_resources(&dir).await;
                Err(e)
            }
        }
    }

    /// Spawns the Firecracker process with its output going to the VM's log file (a pipe
    /// nobody reads would fill up and stall the guest console).
    fn spawn(&self, dir: &RuntimeDir, paths: &VmPaths) -> FirecrackerResult<Child> {
        dir.remove_file_within(&paths.log_file)?;
        let log = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&paths.log_file)?;
        let stderr = log.try_clone()?;

        let mut cmd = Command::new(&self.firecracker_binary);
        cmd.arg("--api-sock").arg(&paths.socket);

        // Add --no-seccomp flag if requested (needed in Docker/emulated environments)
        if self.no_seccomp {
            cmd.arg("--no-seccomp");
        }

        cmd.stdin(Stdio::null())
            .stdout(Stdio::from(log))
            .stderr(Stdio::from(stderr))
            .kill_on_drop(true)
            // Its own process group: a Ctrl-C at the terminal reaches the CLI, which then
            // shuts the guest down, instead of killing the VMM mid-flight.
            .process_group(0)
            .spawn()
            .map_err(|e| {
                FirecrackerError::VmCreationFailed(format!("Failed to spawn Firecracker: {}", e))
            })
    }

    /// Everything between spawn and a started VM. On error the caller kills `child` and
    /// releases the host resources recorded so far.
    async fn bring_up(
        &mut self,
        child: &mut Child,
        dir: &RuntimeDir,
        paths: &VmPaths,
    ) -> FirecrackerResult<FirecrackerApiClient> {
        let pid = child.id().ok_or_else(|| {
            FirecrackerError::VmCreationFailed("Firecracker exited immediately".to_string())
        })?;
        dir.write_pid(paths, pid)?;

        self.wait_for_api(child, paths).await?;
        let api_client = FirecrackerApiClient::new(&paths.socket);

        self.create_managed_taps(dir).await?;
        timeout(self.timeouts.configure, self.configure(&api_client))
            .await
            .map_err(|_| {
                FirecrackerError::VmCreationFailed(format!(
                    "Configuring Firecracker took longer than {:?}",
                    self.timeouts.configure
                ))
            })??;
        Ok(api_client)
    }

    /// Waits until the API socket accepts connections, the process exits, or the bound
    /// elapses, whichever comes first.
    async fn wait_for_api(&self, child: &mut Child, paths: &VmPaths) -> FirecrackerResult<()> {
        let socket = paths.socket.clone();
        let poll = self.timeouts.poll_interval;
        let ready = async move {
            while UnixStream::connect(&socket).await.is_err() {
                sleep(poll).await;
            }
        };
        tokio::select! {
            status = child.wait() => Err(FirecrackerError::VmCreationFailed(exit_message(
                "before its API socket was ready",
                status?,
                &paths.log_file,
            ))),
            ready = timeout(self.timeouts.socket_ready, ready) => ready.map_err(|_| {
                FirecrackerError::VmCreationFailed(format!(
                    "Firecracker API socket not ready within {:?}",
                    self.timeouts.socket_ready
                ))
            }),
        }
    }

    /// Creates a TAP device for every interface that has no `host_dev_name`, and records it
    /// as owned so that stop (or a failed start) deletes it again.
    async fn create_managed_taps(&mut self, dir: &RuntimeDir) -> FirecrackerResult<()> {
        let devices = Arc::clone(&self.tap_devices);
        for (index, iface) in self.config.network_interfaces.iter_mut().enumerate() {
            if !iface.host_dev_name.is_empty() {
                continue;
            }
            let tap = tap_name_for(&self.config.vm_id, index);
            dir.claim_tap(&tap, &self.config.vm_id)?;
            self.owned_taps.push(tap.clone());
            devices.create(&tap).await?;
            iface.host_dev_name = tap;
        }
        Ok(())
    }

    /// Sends machine, boot source, rootfs and interface configuration to Firecracker.
    async fn configure(&self, api_client: &FirecrackerApiClient) -> FirecrackerResult<()> {
        // Configure machine
        api_client
            .set_machine_config(crate::config::MachineConfig {
                vcpu_count: self.config.vcpu_count,
                mem_size_mib: self.config.mem_size_mib,
                smt: false,
                track_dirty_pages: false,
            })
            .await?;

        // Configure boot source
        api_client
            .set_boot_source(crate::config::BootSource {
                kernel_image_path: self.config.kernel_image_path.clone(),
                boot_args: Some(self.config.boot_args.clone()),
                initrd_path: None,
            })
            .await?;

        // Attach rootfs
        api_client
            .attach_drive(crate::config::Drive {
                drive_id: self.config.rootfs.drive_id.clone(),
                path_on_host: self.config.rootfs.path_on_host.clone(),
                is_root_device: true,
                is_read_only: self.config.rootfs.is_read_only,
                rate_limiter: None,
            })
            .await?;

        // Attach network interfaces
        for iface_config in &self.config.network_interfaces {
            api_client
                .attach_network_interface(crate::config::NetworkInterface {
                    iface_id: iface_config.iface_id.clone(),
                    host_dev_name: iface_config.host_dev_name.clone(),
                    guest_mac: Some(iface_config.guest_mac.clone()),
                    rx_rate_limiter: None,
                    tx_rate_limiter: None,
                })
                .await?;
        }
        Ok(())
    }

    /// Deletes the TAP devices this VM created and their name claims, then the VM's files.
    async fn release_host_resources(&mut self, dir: &RuntimeDir) {
        let taps = std::mem::take(&mut self.owned_taps);
        release_taps_and_files(dir, self.tap_devices.as_ref(), &self.config.vm_id, &taps).await;
    }

    /// Removes the VM's files when nothing else (process, TAP device) was created yet.
    fn discard_files(&self, dir: &RuntimeDir) {
        if let Err(e) = dir.remove_vm_dir(&self.config.vm_id) {
            tracing::warn!(vm_id = %self.config.vm_id, error = %e, "Failed to remove VM runtime files");
        }
    }

    /// Boot VM (start kernel execution)
    ///
    /// ## Returns
    /// `Ok(())` on success, VM state transitions to Running
    ///
    /// ## Errors
    /// - [`FirecrackerError::VmBootFailed`]: Kernel failed to boot, the process exited, or
    ///   the instance did not report `Running` within [`VmTimeouts::boot`]. The VM is then
    ///   `Failed`; call [`FirecrackerVm::stop`] to release it.
    /// - [`FirecrackerError::VmOperationFailed`]: VM not in Ready state
    ///
    /// ## Performance
    /// Target: < 200ms (goal: < 125ms)
    ///
    /// ## Example
    /// ```rust,no_run
    /// # use plexspaces_firecracker::{FirecrackerVm, VmConfig};
    /// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
    /// # let mut vm = FirecrackerVm::create(VmConfig::default()).await?;
    /// # vm.start_firecracker().await?;
    /// vm.boot().await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn boot(&mut self) -> FirecrackerResult<()> {
        if self.state != VmState::Ready {
            return Err(FirecrackerError::VmOperationFailed(format!(
                "Cannot boot VM in state {:?}",
                self.state
            )));
        }

        let api_client = self.api_client.clone().ok_or_else(|| {
            FirecrackerError::VmOperationFailed("API client not initialized".to_string())
        })?;
        let log_file = self
            .runtime
            .as_ref()
            .map(|runtime| runtime.paths.log_file.clone())
            .unwrap_or_default();

        // Transition to Booting
        self.state = VmState::Booting;

        // Start instance
        if let Err(e) = api_client.start_instance().await {
            self.state = VmState::Failed;
            return Err(FirecrackerError::VmBootFailed(format!(
                "Failed to start instance: {}",
                e
            )));
        }

        let poll = self.timeouts.poll_interval;
        let bound = self.timeouts.boot;
        let running = timeout(bound, async {
            loop {
                if matches!(api_client.get_instance_info().await, Ok(info) if info.state == "Running")
                {
                    return;
                }
                sleep(poll).await;
            }
        });

        let outcome = match self.process.as_mut() {
            Some(child) => tokio::select! {
                status = child.wait() => Err(match status {
                    Ok(status) => FirecrackerError::VmBootFailed(exit_message("during boot", status, &log_file)),
                    Err(e) => e.into(),
                }),
                running = running => running.map_err(|_| boot_timeout(bound)),
            },
            None => running.await.map_err(|_| boot_timeout(bound)),
        };

        self.state = if outcome.is_ok() {
            VmState::Running
        } else {
            VmState::Failed
        };
        outcome
    }

    /// Pause VM execution
    ///
    /// ## Returns
    /// `Ok(())` on success, VM state transitions to Paused
    ///
    /// ## Errors
    /// - [`FirecrackerError::VmOperationFailed`]: VM not in Running state
    pub async fn pause(&mut self) -> FirecrackerResult<()> {
        if self.state != VmState::Running {
            return Err(FirecrackerError::VmOperationFailed(format!(
                "Cannot pause VM in state {:?}",
                self.state
            )));
        }

        let api_client = self.api_client.as_ref().ok_or_else(|| {
            FirecrackerError::VmOperationFailed("API client not initialized".to_string())
        })?;

        api_client.pause_instance().await?;
        self.state = VmState::Paused;
        Ok(())
    }

    /// Resume paused VM execution
    ///
    /// ## Returns
    /// `Ok(())` on success, VM state transitions to Running
    ///
    /// ## Errors
    /// - [`FirecrackerError::VmOperationFailed`]: VM not in Paused state
    pub async fn resume(&mut self) -> FirecrackerResult<()> {
        if self.state != VmState::Paused {
            return Err(FirecrackerError::VmOperationFailed(format!(
                "Cannot resume VM in state {:?}",
                self.state
            )));
        }

        let api_client = self.api_client.as_ref().ok_or_else(|| {
            FirecrackerError::VmOperationFailed("API client not initialized".to_string())
        })?;

        api_client.resume_instance().await?;
        self.state = VmState::Running;
        Ok(())
    }

    /// Stop VM (graceful shutdown)
    ///
    /// ## Returns
    /// `Ok(())` on success, VM state transitions to Stopped
    ///
    /// ## Side Effects
    /// - A booted VM gets Ctrl+Alt+Del and up to [`VmTimeouts::stop_grace`] to exit
    /// - A VM that did not boot, or did not exit in time, is killed
    /// - Removes the socket, pid file, log, VM directory and the TAP devices it created
    pub async fn stop(&mut self) -> FirecrackerResult<()> {
        if self.state == VmState::Stopped {
            return Ok(());
        }

        let was_booted = matches!(self.state, VmState::Booting | VmState::Running);
        self.state = VmState::Stopping;

        if let (true, Some(api_client), Some(child)) =
            (was_booted, &self.api_client, self.process.as_mut())
        {
            let shutdown = async {
                let _ = api_client.send_ctrl_alt_del().await;
                let _ = child.wait().await;
            };
            // On timeout the kill below ends the process.
            let _ = timeout(self.timeouts.stop_grace, shutdown).await;
        }

        // Force kill if still running (a no-op once the process has been reaped)
        if let Some(mut child) = self.process.take() {
            let _ = child.kill().await;
        }

        self.finish_stop().await;
        Ok(())
    }

    /// Waits for the Firecracker process to exit (the guest powered off, or it crashed), then
    /// releases the VM's host resources.
    ///
    /// ## Returns
    /// The exit status; the VM is `Stopped` for a clean exit and `Failed` otherwise.
    ///
    /// ## Errors
    /// [`FirecrackerError::VmOperationFailed`] when no process was started.
    pub async fn wait_for_exit(&mut self) -> FirecrackerResult<ExitStatus> {
        let child = self.process.as_mut().ok_or_else(|| {
            FirecrackerError::VmOperationFailed("No Firecracker process is running".to_string())
        })?;
        let status = child.wait().await?;
        self.process = None;
        self.finish_stop().await;
        if !status.success() {
            self.state = VmState::Failed;
        }
        Ok(status)
    }

    async fn finish_stop(&mut self) {
        if let Some(active) = self.runtime.take() {
            self.release_host_resources(&active.dir).await;
        }
        self.state = VmState::Stopped;
        self.api_client = None;
    }

    /// Get current VM state
    pub fn state(&self) -> VmState {
        self.state
    }

    /// Get VM ID
    pub fn vm_id(&self) -> &str {
        &self.config.vm_id
    }

    /// Get VM configuration
    pub fn config(&self) -> &VmConfig {
        &self.config
    }

    /// Process id of the running Firecracker, if any.
    pub fn pid(&self) -> Option<u32> {
        self.process.as_ref().and_then(Child::id)
    }

    /// The runtime files of the VM; `Some` between a successful start and stop.
    pub fn runtime_paths(&self) -> Option<&VmPaths> {
        self.runtime.as_ref().map(|runtime| &runtime.paths)
    }

    /// Set Firecracker binary path (default: /usr/bin/firecracker)
    ///
    /// ## Example
    /// ```rust,no_run
    /// # use plexspaces_firecracker::{FirecrackerVm, VmConfig};
    /// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
    /// let mut vm = FirecrackerVm::create(VmConfig::default()).await?;
    /// vm.set_firecracker_binary("/usr/local/bin/firecracker");
    /// vm.start_firecracker().await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn set_firecracker_binary<P: Into<PathBuf>>(&mut self, path: P) {
        self.firecracker_binary = path.into();
    }

    /// Set the runtime directory root for this VM (default: [`crate::runtime_dir::default_root`]).
    /// The directory is created with mode 0700 on start.
    pub fn set_runtime_dir<P: Into<PathBuf>>(&mut self, root: P) {
        self.runtime_root = Some(root.into());
    }

    /// Replace the TAP device backend (default: [`IpTapDevices`], which needs root on Linux).
    pub fn set_tap_devices(&mut self, devices: Arc<dyn TapDevices>) {
        self.tap_devices = devices;
    }

    /// Replace the bounds on the lifecycle waits.
    pub fn set_timeouts(&mut self, timeouts: VmTimeouts) {
        self.timeouts = timeouts;
    }

    /// Disable seccomp filtering (useful in Docker/emulated environments)
    ///
    /// ## Example
    /// ```rust,no_run
    /// # use plexspaces_firecracker::{FirecrackerVm, VmConfig};
    /// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
    /// let mut vm = FirecrackerVm::create(VmConfig::default()).await?;
    /// vm.disable_seccomp();
    /// vm.start_firecracker().await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn disable_seccomp(&mut self) {
        self.no_seccomp = true;
    }

    /// Enable seccomp filtering (default, recommended for production)
    pub fn enable_seccomp(&mut self) {
        self.no_seccomp = false;
    }
}

/// Deletes `taps` and releases their name claims, then removes the VM's runtime files.
/// Failures are logged: cleanup continues with the remaining resources.
async fn release_taps_and_files(
    dir: &RuntimeDir,
    devices: &dyn TapDevices,
    vm_id: &str,
    taps: &[String],
) {
    for tap in taps {
        if let Err(e) = devices.delete(tap).await {
            tracing::warn!(vm_id = %vm_id, tap = %tap, error = %e, "Failed to delete TAP device");
        }
        if let Err(e) = dir.release_tap(tap, vm_id) {
            tracing::warn!(vm_id = %vm_id, tap = %tap, error = %e, "Failed to release TAP name claim");
        }
    }
    if let Err(e) = dir.remove_vm_dir(vm_id) {
        tracing::warn!(vm_id = %vm_id, error = %e, "Failed to remove VM runtime files");
    }
}

fn boot_timeout(bound: Duration) -> FirecrackerError {
    FirecrackerError::VmBootFailed(format!("Boot timeout ({bound:?})"))
}

/// "Firecracker process exited with status ..." plus the end of its log, when there is one.
fn exit_message(when: &str, status: ExitStatus, log_file: &Path) -> String {
    let log = read_log_tail(log_file);
    if log.is_empty() {
        format!("Firecracker process exited with status: {status} {when}")
    } else {
        format!("Firecracker process exited with status: {status} {when}. Log: {log}")
    }
}

/// The last 4 KiB of `path`, or an empty string when it cannot be read.
fn read_log_tail(path: &Path) -> String {
    const MAX_BYTES: u64 = 4096;
    let Ok(mut file) = std::fs::File::open(path) else {
        return String::new();
    };
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    if len > MAX_BYTES && file.seek(SeekFrom::Start(len - MAX_BYTES)).is_err() {
        return String::new();
    }
    let mut buf = Vec::new();
    let _ = file.take(MAX_BYTES).read_to_end(&mut buf);
    String::from_utf8_lossy(&buf).trim().to_string()
}

// Cleanup on drop
impl Drop for FirecrackerVm {
    fn drop(&mut self) {
        // Must not block: signal the process (`kill_on_drop` does the same), remove files, and
        // leave TAP deletion, which runs a command, to a detached task.
        if let Some(mut child) = self.process.take() {
            let _ = child.start_kill();
        }
        let Some(active) = self.runtime.take() else {
            return;
        };
        let taps = std::mem::take(&mut self.owned_taps);
        let vm_id = self.config.vm_id.clone();
        if taps.is_empty() {
            if let Err(e) = active.dir.remove_vm_dir(&vm_id) {
                tracing::warn!(vm_id = %vm_id, error = %e, "Failed to remove VM runtime files");
            }
            return;
        }
        let devices = Arc::clone(&self.tap_devices);
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                handle.spawn(async move {
                    release_taps_and_files(&active.dir, devices.as_ref(), &vm_id, &taps).await;
                });
            }
            Err(_) => tracing::warn!(
                vm_id = %vm_id,
                taps = ?taps,
                "VM dropped outside a Tokio runtime: its TAP devices were not deleted"
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_vm_creation() {
        let config = VmConfig {
            vm_id: ulid::Ulid::new().to_string(),
            vcpu_count: 2,
            mem_size_mib: 512,
            ..Default::default()
        };

        let vm = FirecrackerVm::create(config).await.unwrap();
        assert_eq!(vm.state(), VmState::Created);
        assert_eq!(vm.vm_id().len(), 26); // ULID length
    }

    #[tokio::test]
    async fn test_vm_invalid_config() {
        let config = VmConfig {
            vcpu_count: 0, // Invalid
            ..Default::default()
        };

        let result = FirecrackerVm::create(config).await;
        assert!(matches!(
            result.unwrap_err(),
            FirecrackerError::ConfigurationError(_)
        ));
    }

    #[tokio::test]
    async fn test_vm_create_rejects_a_path_like_id() {
        let config = VmConfig {
            vm_id: "../../etc/x".to_string(),
            ..Default::default()
        };
        assert!(matches!(
            FirecrackerVm::create(config).await.unwrap_err(),
            FirecrackerError::InvalidId { .. }
        ));
    }

    #[tokio::test]
    async fn test_vm_state_transitions() {
        let config = VmConfig::default();
        let mut vm = FirecrackerVm::create(config).await.unwrap();

        assert_eq!(vm.state(), VmState::Created);

        // Cannot boot before starting Firecracker
        let result = vm.boot().await;
        assert_eq!(
            result.unwrap_err().to_string(),
            "VM operation failed: Cannot boot VM in state Created"
        );
    }

    #[tokio::test]
    async fn test_vm_set_firecracker_binary() {
        let config = VmConfig::default();
        let mut vm = FirecrackerVm::create(config).await.unwrap();

        vm.set_firecracker_binary("/custom/path/firecracker");
        assert_eq!(
            vm.firecracker_binary,
            PathBuf::from("/custom/path/firecracker")
        );
    }

    #[test]
    fn test_read_log_tail_is_bounded_and_missing_files_are_empty() {
        let tmp = tempfile::tempdir().unwrap();
        let log = tmp.path().join("log");
        std::fs::write(&log, format!("{}END", "x".repeat(10_000))).unwrap();
        let tail = read_log_tail(&log);
        assert_eq!(tail.len(), 4096);
        assert!(tail.ends_with("END"));
        assert_eq!(read_log_tail(&tmp.path().join("missing")), "");
    }
}
