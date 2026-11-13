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

//! The supervisor's state: the supervisor itself and the wrappers around its children.

use std::sync::Arc;
use std::time::Duration;

use indexmap::IndexMap;
use plexspaces_facet::FacetRegistry;
use plexspaces_proto::supervision::v1::SupervisorStats;
use tokio::sync::{mpsc, RwLock};

use super::{RestartPolicy, SupervisionStrategy, SupervisorEvent};
use crate::{ActorId, ActorInstance, ActorRegistry, RequestContext};

/// Supervisor for managing actor lifecycle and fault tolerance
///
/// Cloning yields another handle to the same supervisor: all state is shared. The per-child
/// task that reacts to a child's exit holds such a handle for as long as that child instance
/// lives (it ends when the instance's termination report arrives, or when the registry drops
/// the report at shutdown), so a supervisor value outlives its owner until its children end.
#[derive(Clone)]
pub struct Supervisor {
    /// Supervisor ID
    pub(super) id: String,
    /// Supervision strategy (shared and lockable so adaptive strategies can replace it)
    pub(super) strategy: Arc<RwLock<SupervisionStrategy>>,
    /// Child actors (IndexMap preserves insertion order for RestForOne)
    pub(super) children: Arc<RwLock<IndexMap<ActorId, SupervisedActor>>>,
    /// Child supervisors (for hierarchical supervision trees)
    /// IndexMap preserves insertion order for RestForOne strategy
    pub(super) child_supervisors: Arc<RwLock<IndexMap<String, SupervisedSupervisor>>>,
    /// Parent supervisor (if any)
    pub(super) parent: Option<Arc<Supervisor>>,
    /// Restart statistics
    pub(super) stats: Arc<RwLock<SupervisorStats>>,
    /// Event channel for notifications
    pub(super) event_tx: mpsc::Sender<SupervisorEvent>,
    /// The node's registry: children register in it and their `ActorRef`s route through it
    pub(super) actor_registry: Arc<ActorRegistry>,
    /// Creates the facets declared on child specs
    pub(super) facet_registry: Arc<FacetRegistry>,
    /// Stop budget of a child without its own shutdown timeout ("infinity"), so a stuck child
    /// cannot deadlock the shutdown. Defaults to the longest graceful actor stop.
    pub(super) default_shutdown_timeout: Duration,
    /// Tenant scope of the supervisor: the scope nested supervisors are registered under in
    /// the registry hierarchy. Worker children are scoped by their own actor context.
    pub(super) scope: RequestContext,
    /// Serializes failure handling: one child failure is decided and applied at a time, so
    /// two simultaneous crashes cannot both restart the same group (a one-for-all restart
    /// replaces every instance, which makes the sibling's pending exit report stale).
    pub(super) restart_turn: Arc<tokio::sync::Mutex<()>>,
}

/// Supervised actor wrapper
pub(super) struct SupervisedActor {
    /// The actual actor instance
    pub(super) actor: Arc<RwLock<ActorInstance>>,
    /// Handle to abort the actor task. The registry's termination watcher owns the task itself;
    /// its id tells the supervisor which instance an exit report is about.
    pub(super) handle: Option<tokio::task::AbortHandle>,
    /// Restart count (total)
    pub(super) restart_count: u32,
    /// Last restart time
    pub(super) last_restart: Option<tokio::time::Instant>,
    /// Restart history for intensity tracking (timestamp of each restart)
    pub(super) restart_timestamps: Vec<tokio::time::Instant>,
    /// Child specification for restarts (proto-first, includes facets)
    pub(super) spec: crate::ChildSpec,
    /// Tenant scope the child is registered under (its own actor context).
    pub(super) scope: RequestContext,
}

/// Supervised supervisor wrapper (for hierarchical supervision trees)
///
/// ## Purpose
/// Wraps a child supervisor with restart tracking and lifecycle management,
/// enabling supervisors to supervise other supervisors (Erlang/OTP-style).
///
/// ## Design (Proto-First Event Forwarding)
/// Event propagation is handled behaviorally (spawned task during add_child),
/// not stored as state. This enables:
/// - Future channel abstraction (no refactoring needed)
/// - Proto-first design (event propagation defined in proto)
/// - Clean separation (receiver is implementation detail)
///
/// ## Event Flow
/// ```text
/// ChildSupervisor -> ForwardingTask -> ParentSupervisor
/// ```
/// Event forwarding task is spawned when child supervisor is added,
/// not stored in this struct.
pub(super) struct SupervisedSupervisor {
    /// The child supervisor instance
    pub(super) supervisor: Arc<RwLock<Supervisor>>,
    /// Supervisor task handle (for monitoring termination)
    pub(super) handle: Option<tokio::task::JoinHandle<()>>,
    /// Restart count (total)
    pub(super) restart_count: u32,
    /// Last restart time
    pub(super) last_restart: Option<tokio::time::Instant>,
    /// Restart history for intensity tracking
    pub(super) restart_timestamps: Vec<tokio::time::Instant>,
    /// Restart policy (from spec)
    pub(super) restart: RestartPolicy,
    /// Shutdown timeout in milliseconds
    pub(super) shutdown_timeout_ms: Option<u64>,
}

/// Collected info about a child supervisor for batch shutdown.
pub(super) type SupervisorShutdownInfo = Vec<(
    String,
    Arc<RwLock<Supervisor>>,
    Option<tokio::task::JoinHandle<()>>,
    Option<u64>,
)>;

/// Collected info about a child actor for batch shutdown.
pub(super) type ActorShutdownInfo = Vec<(
    ActorId,
    Arc<RwLock<ActorInstance>>,
    Option<tokio::task::AbortHandle>,
    Option<u64>,
    RequestContext,
)>;
