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

//! Restart strategy, backoff logic, and escalation policies.
//!
//! ## Module map
//! - `policy`: [`RestartPolicy`] and the exponential backoff delay.
//! - `failure`: reacting to a child failure with the supervision strategy.
//! - `child_exit`: reacting to the exit of a supervised worker (restart, escalation, cleanup).
//! - `child_restart`: restarting a worker (restart budget, policy, replacement actor).
//! - `supervisor_restart`: restarting a failed child supervisor and escalating to the parent.
//!
//! ## Group restarts (one-for-all, rest-for-one)
//! Erlang/OTP semantics. A failure is one restart event: the failing child alone is judged by
//! its restart policy and exit reason and charged against its restart budget, and when it is
//! not restarted the group is left alone. Once it is, every other member of the group is
//! stopped and started again regardless of its own policy and exit reason, without spending its
//! own budget; a temporary member is stopped and removed instead of restarted. A member that
//! cannot be restarted does not keep the others from being tried, and is removed.
//!
//! ## Waiting
//! Failure handling never waits on anything outside the supervisor while it holds the restart
//! turn: backoff delays are served before the turn is taken, supervisor events are published
//! without waiting for room (a full channel drops the event and counts it in
//! `plexspaces_supervisor_events_dropped_total`), and the teardown of a replaced instance is
//! bounded (`plexspaces_supervisor_retire_timeouts_total`).

mod child_exit;
pub(in crate::supervisor) mod child_restart;
mod failure;
mod policy;
mod supervisor_restart;

#[cfg(test)]
mod tests;

pub use policy::RestartPolicy;
#[cfg(test)]
pub(in crate::supervisor) use child_restart::RETIRE_PHASE_TIMEOUT;
