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

//! Firecracker VM Service gRPC implementation
//!
//! Manages Firecracker VMs over gRPC. Firecracker support is partial: see the `plexspaces-firecracker`
//! README for what works.
//!
//! ## Layout
//! - `service`: [`FirecrackerVmServiceImpl`], the VM registry and the RPC handlers.
//! - `vm_state`: the mapping from the Firecracker crate's VM states to the proto enum.

// Reaches node functionality through ServiceLocator, never Node (avoids a cycle).

#[cfg(feature = "firecracker")]
mod service;
#[cfg(feature = "firecracker")]
mod vm_state;

#[cfg(feature = "firecracker")]
pub use service::FirecrackerVmServiceImpl;
