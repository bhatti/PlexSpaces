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

//! The `SupervisedChild` implementation: starting and stopping a supervisor as a child.

use std::time::Duration;

use tracing::{debug, error, info, warn};

use super::super::Supervisor;
use crate::ActorId;
use async_trait::async_trait;
use plexspaces_proto::supervision::v1::SupervisionError as ProtoError;

use super::child_trait::SupervisedChild;

/// Implementation of SupervisedChild trait for Supervisor
///
/// This enables supervisors to be children of other supervisors, creating
/// hierarchical supervision trees (Erlang/OTP-style supervision hierarchies).
#[async_trait]
impl SupervisedChild for Supervisor {
    /// Start the supervisor and all its children
    ///
    /// ## Behavior
    /// - Starts all child actors/supervisors in order (bottom-up)
    /// - Each child must complete init() before next starts
    /// - If any child fails, rollback already-started children in reverse order
    /// - Spawns monitoring task for child health
    /// - Returns JoinHandle for supervisor termination
    ///
    /// ## Bottom-up startup with rollback
    /// This method implements proper bottom-up startup:
    /// 1. Start children in spec order
    /// 2. Wait for each child's init() to complete before starting next
    /// 3. If any child fails, rollback all previously started children
    ///
    /// ## Returns
    /// JoinHandle that completes when supervisor stops
    async fn start(&mut self) -> Result<tokio::task::JoinHandle<()>, ProtoError> {
        if tracing::enabled!(tracing::Level::INFO) {
            info!(
                supervisor_id = %self.id,
                "Starting supervisor (bottom-up startup with rollback)"
            );
        }

        // Nested supervisors start first, then the actors (already started by `add_child`) are
        // verified. Any failure rolls back everything started so far.
        let mut progress = StartupProgress::default();
        self.start_nested_supervisors(&mut progress).await;
        if progress.failed_child.is_none() {
            self.verify_actors_started(&mut progress).await;
        }
        if let Some(failed_child) = progress.failed_child.clone() {
            return Err(self.roll_back_startup(progress, failed_child).await);
        }

        // The lifetime task parks with `pending()` and consumes no CPU; `shutdown()` aborts it.
        // Worker health monitoring is event-driven (callers invoke handle_failure() when an
        // actor task exits), so nothing is polled here.
        Ok(tokio::spawn(std::future::pending::<()>()))
    }

    /// Stop the supervisor and all its children gracefully
    ///
    /// ## Arguments
    /// * `timeout` - Maximum time to wait for graceful shutdown
    ///   - None = wait indefinitely (Erlang/OTP infinity)
    ///   - Some(Duration::ZERO) = brutal_kill
    ///   - Some(duration) = graceful with timeout
    ///
    /// ## Top-down shutdown
    /// This method implements proper top-down shutdown:
    /// 1. Stop child supervisors first (they shutdown their children recursively)
    /// 2. Stop child actors, newest first, one at a time
    /// 3. Enforce shutdown specs (BrutalKill, Timeout, Infinity) for each child
    ///
    /// ## Behavior
    /// - Stops child supervisors one at a time, newest first (Erlang/OTP convention)
    /// - Stops actor children newest first, one at a time (see `shutdown`)
    /// - Enforces timeout for each child according to its shutdown spec
    async fn stop(&mut self, timeout: Option<Duration>) -> Result<(), ProtoError> {
        // Top-down shutdown is implemented in shutdown_by() which handles the child
        // supervisors first, the actors newest first and each child's shutdown spec; `None`
        // (infinity) is bounded by the supervisor's default timeout.
        let deadline = match timeout {
            Some(limit) => tokio::time::Instant::now() + limit,
            None => self.default_deadline(),
        };
        self.shutdown_by(deadline).await.map_err(|e| ProtoError {
            code: plexspaces_proto::supervision::v1::SupervisionErrorCode::ChildStopFailed as i32,
            message: format!("Supervisor shutdown failed: {}", e),
            context: Default::default(),
            timestamp: None,
        })
    }

    /// Check if supervisor is alive
    ///
    /// ## Returns
    /// true if supervisor has active children, false otherwise
    fn is_alive(&self) -> bool {
        // Supervisor is alive if it has any children
        // Use try_read to avoid blocking
        if let Ok(children) = self.children.try_read() {
            !children.is_empty()
        } else {
            // If we can't acquire lock, assume alive (conservative)
            true
        }
    }

    /// Get supervisor identifier
    fn id(&self) -> &str {
        &self.id
    }
}

/// What a supervisor start has accomplished, so a failure can be rolled back.
#[derive(Default)]
struct StartupProgress {
    started_supervisors: Vec<ActorId>,
    started_actors: Vec<ActorId>,
    /// The first child that failed to start, formatted for the error message.
    failed_child: Option<String>,
}

impl Supervisor {
    /// Starts the nested supervisors that are not running yet, in registration order. Stops at
    /// the first failure and records it in `progress`.
    async fn start_nested_supervisors(&self, progress: &mut StartupProgress) {
        let supervisor_ids: Vec<ActorId> = self
            .child_supervisors
            .read()
            .await
            .keys()
            .cloned()
            .collect();
        if tracing::enabled!(tracing::Level::DEBUG) {
            debug!(
                supervisor_id = %self.id,
                child_supervisor_count = supervisor_ids.len(),
                "Starting nested supervisors in bottom-up order"
            );
        }

        for supervisor_id in supervisor_ids {
            let to_start = {
                let child_supervisors = self.child_supervisors.read().await;
                child_supervisors
                    .get(&supervisor_id)
                    .map(|s| (s.handle.is_none(), s.supervisor.clone()))
            };
            // A supervisor that is already running, or was removed meanwhile, needs no start.
            let Some((true, supervisor_arc)) = to_start else {
                progress.started_supervisors.push(supervisor_id);
                continue;
            };

            // No map lock is held across the recursive start.
            let start_result = supervisor_arc.write().await.start().await;
            match start_result {
                Ok(handle) => {
                    if let Some(supervised) =
                        self.child_supervisors.write().await.get_mut(&supervisor_id)
                    {
                        supervised.handle = Some(handle);
                    }
                    progress.started_supervisors.push(supervisor_id);
                }
                Err(e) => {
                    error!(
                        supervisor_id = %self.id,
                        child_supervisor_id = %supervisor_id,
                        error = %e.message,
                        "Failed to start nested supervisor"
                    );
                    progress.failed_child = Some(format!("supervisor:{}", supervisor_id));
                    return;
                }
            }
        }
    }

    /// Checks that every actor child is running; `add_child` starts actors, so a child without
    /// a task handle never started.
    async fn verify_actors_started(&self, progress: &mut StartupProgress) {
        for (id, child) in self.children.read().await.iter() {
            if child.handle.is_none() {
                progress.failed_child = Some(format!("actor:{}", id));
                return;
            }
            progress.started_actors.push(id.clone());
        }
    }

    /// Removes everything that started, actors first and in reverse order, and builds the
    /// error that reports the failed child.
    async fn roll_back_startup(
        &self,
        progress: StartupProgress,
        failed_child: String,
    ) -> ProtoError {
        for child_id in progress.started_actors.iter().rev() {
            if let Err(e) = self.remove_child(child_id).await {
                warn!(
                    supervisor_id = %self.id,
                    child_id = %child_id,
                    error = %e,
                    "Failed to rollback child actor during startup"
                );
            }
        }
        for supervisor_id in progress.started_supervisors.iter().rev() {
            if let Err(e) = self.remove_supervisor_child(supervisor_id).await {
                warn!(
                    supervisor_id = %self.id,
                    child_supervisor_id = %supervisor_id,
                    error = %e,
                    "Failed to rollback child supervisor during startup"
                );
            }
        }
        ProtoError {
            code: plexspaces_proto::supervision::v1::SupervisionErrorCode::ChildStartFailed as i32,
            message: format!(
                "Child {:?} not started, rolled back {} supervisors and {} actors",
                Some(failed_child),
                progress.started_supervisors.len(),
                progress.started_actors.len()
            ),
            context: Default::default(),
            timestamp: None,
        }
    }
}
