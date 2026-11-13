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

//! The shutdown status derived from the node's health state, for `GetShutdownStatus`.

use plexspaces_proto::prost_types;
use plexspaces_proto::system::v1::{
    NodeHealthState, ShutdownPhase, ShutdownSignal, ShutdownStatus,
};
use std::time::SystemTime;

/// Time since the shutdown began, when one is in progress and its start is known.
fn shutdown_elapsed(state: &NodeHealthState) -> Option<prost_types::Duration> {
    let started_at = state.state_entered_at.as_ref()?;
    if !state.shutdown_in_progress {
        return None;
    }
    // Calculate elapsed from shutdown start time
    let start_time = SystemTime::UNIX_EPOCH
        + std::time::Duration::from_secs(started_at.seconds as u64)
        + std::time::Duration::from_nanos(started_at.nanos as u64);
    let now = SystemTime::now();
    now.duration_since(start_time)
        .ok()
        .map(|duration| prost_types::Duration {
            seconds: duration.as_secs() as i64,
            nanos: duration.subsec_nanos() as i32,
        })
}

/// The shutdown phase and progress implied by `state`.
pub(super) fn build_shutdown_status(state: NodeHealthState) -> ShutdownStatus {
    let phase = if state.shutdown_in_progress {
        ShutdownPhase::ShutdownPhaseDraining as i32
    } else {
        ShutdownPhase::ShutdownPhaseRunning as i32
    };

    // Calculate elapsed time if shutdown has started
    let elapsed = shutdown_elapsed(&state);

    ShutdownStatus {
        phase,
        signal: ShutdownSignal::ShutdownSignalUnspecified as i32,
        shutdown_started_at: state.state_entered_at,
        elapsed,
        health_not_serving_status: None,
        draining_status: None,
        stopping_actors_status: None,
        closing_connections_status: None,
        shutting_down_tuplespace_status: None,
        final_cleanup_status: None,
        completed: !state.shutdown_in_progress, // Completed if not in progress
        error: String::new(),
    }
}
