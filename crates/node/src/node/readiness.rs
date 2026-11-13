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

//! When a node is ready: [`Node::wait_ready`] and the startup state behind it.
//!
//! The node is ready when every listener is bound and the node is about to serve on it: the
//! single-port gRPC/HTTP listener and the optional blob HTTP listener are bound (the kernel queues
//! connections from then on), every gRPC service is registered, and startup is complete. It never
//! becomes ready after it ended or after a shutdown began.
//!
//! Design decision: the startup state is a `tokio::sync::watch` channel of its own
//! (`Starting`, `Ready`, `Ended(reason)`) and not a variant of the shutdown state. Startup and
//! shutdown are two independent lifecycles that overlap (a shutdown may begin while the node is
//! still starting), so one state machine for both needs combined states and every transition
//! rule twice. `wait_ready` waits on both channels instead. Rejected alternatives: reusing
//! `shutdown_state` (it cannot say "serving"), polling the port or the health probe (a timing
//! loop, and a port that accepts says nothing about a failed start), and a fixed pause after
//! spawning `start` (the old CLI behaviour: too short on a slow machine, wasted time on a fast
//! one, and it reported success for a start that had already failed).
//!
//! Design decision: the state changes happen in `Node::start` and nowhere else. `Ready` is set
//! right before the serve future is awaited, `Ended` when startup fails, when it observes a
//! shutdown, and, through [`StartupGuard`], when the `start` future is dropped or panics, so a
//! waiter is released in every case and never hangs. Rejected alternative: the caller reporting
//! failure from the task's result (a task that is aborted or panics reports nothing).

use super::definition::Node;
use super::error::NodeError;

/// Where a node's startup stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum StartupState {
    /// `start` has not reached the serve step.
    Starting,
    /// Every listener is bound and the node serves.
    Ready,
    /// The node will not become ready; the text says why.
    Ended(String),
}

/// Ends the startup of a node, as `Ended`, when it is dropped while the node is still starting:
/// the `start` future was cancelled, panicked or returned early.
pub(super) struct StartupGuard(Node);

impl Drop for StartupGuard {
    fn drop(&mut self) {
        self.0.end_startup("start() ended before the node was serving");
    }
}

impl Node {
    /// Waits until the node is ready to serve requests.
    ///
    /// ## Purpose
    /// A deterministic readiness signal for a process that hosts the node (the CLI, a test):
    /// it replaces a fixed pause after spawning [`Node::start`]. It resolves when every listener
    /// is bound and the node serves, see the module documentation.
    ///
    /// ## Returns
    /// * `Ok(())` - the node is ready (also when called after it became ready)
    /// * `Err(NodeError::NotReady)` - startup failed or ended, or a shutdown began before the
    ///   node became ready; the error names which. It never waits for a node that will not
    ///   become ready.
    ///
    /// Cancel-safe; any number of callers may wait.
    ///
    /// ## Example
    /// ```ignore
    /// let task = tokio::spawn({ let node = node.clone(); async move { node.start().await } });
    /// node.wait_ready().await?;
    /// ```
    pub async fn wait_ready(&self) -> Result<(), NodeError> {
        let mut startup = self.startup_state.subscribe();
        // Biased: a node that is ready is ready, even if a shutdown began right after.
        tokio::select! {
            biased;
            state = startup.wait_for(|state| *state != StartupState::Starting) => {
                let state = state
                    .map(|state| state.clone())
                    .map_err(|_| NodeError::NotReady("the startup state was dropped".to_string()))?;
                match state {
                    StartupState::Ready => Ok(()),
                    StartupState::Ended(reason) => Err(NodeError::NotReady(reason)),
                    StartupState::Starting => Err(NodeError::NotReady("still starting".to_string())),
                }
            }
            () = self.shutdown_begun() => {
                Err(NodeError::NotReady("a shutdown began before the node was ready".to_string()))
            }
        }
    }

    /// Completes when a shutdown has begun, whoever started it.
    pub(super) async fn shutdown_begun(&self) {
        let mut state = self.shutdown_state.subscribe();
        // Only fails when the sender is dropped, which cannot happen while `self` exists.
        let _ = state
            .wait_for(|state| *state != super::shutdown::ShutdownState::NotStarted)
            .await;
    }

    /// The node serves: releases every `wait_ready`. Only a node still starting becomes ready.
    pub(super) fn mark_ready(&self) {
        self.startup_state.send_if_modified(|state| {
            let starting = *state == StartupState::Starting;
            if starting {
                *state = StartupState::Ready;
            }
            starting
        });
    }

    /// The node will not become ready; releases every `wait_ready` with `reason`. A node that
    /// already became ready or ended keeps that state.
    pub(super) fn end_startup(&self, reason: &str) {
        self.startup_state.send_if_modified(|state| {
            let starting = *state == StartupState::Starting;
            if starting {
                *state = StartupState::Ended(reason.to_string());
            }
            starting
        });
    }

    /// A guard that ends the startup if `start` is left before the node is serving.
    pub(super) fn startup_guard(&self) -> StartupGuard {
        StartupGuard(self.clone())
    }
}
