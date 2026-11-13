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
//! ## Purpose
//! Launches and controls Firecracker microVMs on the local host: spawn the VMM, configure it
//! over its REST API, boot, pause, stop, and clean up.
//!
//! ## Status
//! Phase 0 (host safety) is done; the VM *product* is not built. Nothing runs a PlexSpaces
//! application inside a VM: there is no guest image, agent or cluster join, and
//! [`ApplicationDeployment::deploy`] boots a bare VM. The node does not expose this crate
//! over gRPC (the `FirecrackerVmService` is built but not registered, and its policy entries
//! deny every caller). The operator entry point is the `plexspaces vm` CLI.
//!
//! ## Key Components
//! - [`config`]: VM configuration types and their validation ([`VmConfig::validate`])
//! - [`error`]: Firecracker-specific errors
//! - [`api_client`]: HTTP client for Firecracker REST API
//! - [`vm`]: VM lifecycle management (create, boot, pause, stop)
//! - [`runtime_dir`]: the per-node 0700 directory that holds every VM's socket, pid and log
//! - [`vm_registry`]: finds and stops the VMs of a runtime directory
//! - [`health`]: polling health monitor that reports status changes
//! - [`network`]: TAP device naming and management
//!
//! ## Design Philosophy
//! This crate focuses **only on VM lifecycle management**. It does NOT handle:
//! - Actor deployment (belongs in application deployment layer)
//! - WASM execution (belongs in `crates/wasm-runtime/`)
//! - Application management (belongs in node/application layer)
//! - Restart policy (belongs to the application supervisor)
//!
//! ## Host safety
//! - VM, drive and interface ids are `^[A-Za-z0-9_-]{1,64}$`; vCPU 1-32 and memory
//!   128-32768 MiB are enforced by [`VmConfig::validate`], called by [`FirecrackerVm::create`]
//! - All files are in the runtime directory ([`runtime_dir::default_root`], never `/tmp`),
//!   mode 0700, and every removal proves it stays inside it
//! - The Firecracker process is killed on drop and on every failed start
//! - Kernel, rootfs and boot arguments are trusted configuration, never caller input
//!
//! ## Usage
//! ```rust,no_run
//! use plexspaces_firecracker::{FirecrackerVm, VmConfig};
//!
//! # async fn example() -> Result<(), Box<dyn std::error::Error>> {
//! // Create VM configuration
//! let config = VmConfig::default();
//!
//! // Create, start the Firecracker process, and boot the VM
//! let mut vm = FirecrackerVm::create(config).await?;
//! vm.start_firecracker().await?;
//! vm.boot().await?;
//!
//! // Stop VM
//! vm.stop().await?;
//! # Ok(())
//! # }
//! ```
//!
//! ## Requirements
//! - Linux kernel 4.14+ with KVM (`/dev/kvm`)
//! - Firecracker binary (`/usr/bin/firecracker`)
//! - Kernel image (`/var/lib/firecracker/vmlinux`)
//! - Rootfs image (`/var/lib/firecracker/rootfs.ext4`)
//! - Root or `CAP_NET_ADMIN` for TAP devices
//!
//! ## Design Targets (not measured guarantees)
//! - Boot time: < 200ms (goal: 125ms)
//! - Memory overhead: < 10MB per VM
//! - Network latency: < 1ms VM-to-VM
//! - Actor instantiation: < 50ms in running VM
//!
//! ## Testing
//! `tests/fake_firecracker` is a stand-in `firecracker` binary that serves the REST API on a
//! unix socket, records the requests and injects failures, so lifecycle, cleanup and timeout
//! behavior are tested without KVM. Tests against a real Firecracker are `#[ignore]`d.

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
