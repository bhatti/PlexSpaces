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

//! Mapping between the Firecracker crate's VM states and the proto enum.

use plexspaces_firecracker::VmState;

/// Map Firecracker VmState to proto VmState
pub(super) fn map_vm_state_to_proto(state: VmState) -> i32 {
    use plexspaces_proto::firecracker::v1::VmState as ProtoVmState;
    match state {
        VmState::Created => ProtoVmState::VmStateCreated as i32,
        VmState::Ready => ProtoVmState::VmStateCreated as i32, // Ready maps to Created in proto
        VmState::Booting => ProtoVmState::VmStateBooting as i32,
        VmState::Running => ProtoVmState::VmStateRunning as i32,
        VmState::Paused => ProtoVmState::VmStatePaused as i32,
        VmState::Stopping => ProtoVmState::VmStateStopping as i32,
        VmState::Stopped => ProtoVmState::VmStateStopped as i32,
        VmState::Failed => ProtoVmState::VmStateFailed as i32,
    }
}
