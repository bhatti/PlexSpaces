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

//! # PlexSpaces Firecracker Integration
//!
//! Starts and controls Firecracker microVMs on the local host: spawn the VMM, configure it over
//! its REST API, boot, pause, stop, clean up.
//!
//! **Status: partial.** Only host-side VM lifecycle exists. Nothing runs a PlexSpaces
//! application inside a VM (no guest image, agent or cluster join), and
//! [`ApplicationDeployment::deploy`] boots a bare VM. The node does not expose this crate over
//! gRPC (`FirecrackerVmService` is not registered and its policy entries deny every caller).
//! The operator entry point is the `plexspaces vm` CLI.
//!
//! Scope: VM lifecycle only. Actor deployment, WASM execution and restart policy belong to
//! the application layer, `crates/wasm-runtime` and the application supervisor.
//!
//! ## Modules
//! - [`config`]: VM configuration and validation ([`VmConfig::validate`])
//! - [`api_client`]: HTTP client for the Firecracker REST API over a Unix socket
//! - [`vm`]: VM lifecycle (create, boot, pause, stop)
//! - [`runtime_dir`]: per-node 0700 directory for every VM's socket, pid and log
//! - [`vm_registry`]: finds and stops the VMs of a runtime directory
//! - [`health`]: polling health monitor
//! - [`network`]: TAP device naming and management
//!
//! ## Host safety
//! - VM, drive and interface ids match `^[A-Za-z0-9_-]{1,64}$`; vCPU 1-32 and memory
//!   128-32768 MiB; both enforced by [`VmConfig::validate`], which [`FirecrackerVm::create`] calls.
//! - Files live only in the runtime directory ([`runtime_dir::default_root`], never `/tmp`),
//!   mode 0700; every removal proves it stays inside it.
//! - The Firecracker process is killed on drop and on every failed start.
//! - Kernel, rootfs and boot arguments are trusted configuration, never caller input.
//!
//! ## Example
//! ```rust,no_run
//! use plexspaces_firecracker::{FirecrackerVm, VmConfig};
//!
//! # async fn example() -> Result<(), Box<dyn std::error::Error>> {
//! let mut vm = FirecrackerVm::create(VmConfig::default()).await?;
//! vm.start_firecracker().await?;
//! vm.boot().await?;
//! vm.stop().await?;
//! # Ok(())
//! # }
//! ```
//!
//! Needs Linux with `/dev/kvm`, the `firecracker` binary, a kernel and rootfs image, and root
//! or `CAP_NET_ADMIN` for TAP devices. `tests/fake_firecracker` stands in for the binary so
//! lifecycle, cleanup and timeout tests run without KVM; tests against a real Firecracker are
//! `#[ignore]`d.

#![warn(missing_docs)]
#![warn(clippy::all)]

pub mod api_client;
pub mod application_deployment;
pub mod config;
pub mod error;
pub mod health;
pub mod network;
pub mod runtime_dir;
pub mod vm;
pub mod vm_registry;

pub use application_deployment::ApplicationDeployment;

// Re-exports
pub use api_client::{FirecrackerApiClient, InstanceInfo};
pub use config::{
    validate_vm_id, BootSource, Drive, DriveConfig, MachineConfig, NetworkInterface,
    NetworkInterfaceConfig, RateLimiter, TokenBucket, VmConfig,
};
pub use error::{FirecrackerError, FirecrackerResult};
pub use health::{HealthStatus, VmHealthMonitor};
pub use network::{
    create_tap_device, delete_tap_device, generate_tap_name, tap_name_for, IpTapDevices,
    NoopTapDevices, TapDevices,
};
pub use runtime_dir::{RuntimeDir, VmPaths};
pub use vm::{FirecrackerVm, VmState, VmTimeouts};
pub use vm_registry::{VmRegistry, VmRegistryEntry};
