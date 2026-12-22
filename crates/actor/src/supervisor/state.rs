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

use indexmap::IndexMap;
use plexspaces_facet::FacetRegistry;
use plexspaces_proto::supervision::v1::SupervisorStats;
use tokio::sync::{mpsc, RwLock};

use super::{RestartPolicy, SupervisionStrategy, SupervisorEvent};
use crate::{ActorId, ActorInstance, ActorRegistry, RequestContext};

/// Starts, watches and restarts child actors and child supervisors.
///
/// Cloning yields another handle to the same supervisor: all state is shared. The per-child
/// task that reacts to a child's exit holds such a handle for as long as that child instance
/// lives (it ends when the instance's termination report arrives, or when the registry drops
/// the report at shutdown), so a supervisor value outlives its owner until its children end.
#[derive(Clone)]
pub struct Supervisor {
    pub(super) inner: Arc<SupervisorState>,
}

impl std::ops::Deref for Supervisor {
    type Target = SupervisorState;

    fn deref(&self) -> &SupervisorState {
        &self.inner
    }
}

/// The shared state behind every handle of one [`Supervisor`]. A child supervisor links to its
/// parent through a `Weak` of this, so a tree dropped without `stop` is freed, not leaked by a
/// parent<->child cycle.
pub struct SupervisorState {
    /// This supervisor's own id.
    pub(super) id: ActorId,
    /// Behind a lock so an adaptive strategy can replace it.
    pub(super) strategy: Arc<RwLock<SupervisionStrategy>>,
    /// Running workers. `IndexMap` keeps start order, which `RestForOne` relies on.
    pub(super) children: Arc<RwLock<IndexMap<ActorId, SupervisedActor>>>,
    /// Specs of the workers added here, in declaration order. A child gone for good leaves
    /// `children` but stays here, so a subtree rebuild can start it again.
    pub(super) declared: Arc<RwLock<IndexMap<ActorId, crate::ChildSpec>>>,
    /// Nested supervisors, in start order like `children`.
    pub(super) child_supervisors: Arc<RwLock<IndexMap<ActorId, SupervisedSupervisor>>>,
    /// Parent supervisor (if any), non-owning. Set once, so the restart watchers of children
    /// started before the link was made still escalate to it.
    pub(super) parent: std::sync::OnceLock<std::sync::Weak<SupervisorState>>,
    /// Restart counters reported by `stats()`.
    pub(super) stats: Arc<RwLock<SupervisorStats>>,
    /// Bounded channel to the event subscriber; a full channel drops events (see `publish`).
    pub(super) event_tx: mpsc::Sender<SupervisorEvent>,
    /// The node's registry: children register in it and their `ActorRef`s route through it
    pub(super) actor_registry: Arc<ActorRegistry>,
    /// Creates the facets declared on child specs
    pub(super) facet_registry: Arc<FacetRegistry>,
    /// Stop budget (milliseconds) of a child without its own shutdown timeout ("infinity"), so a
    /// stuck child cannot deadlock the shutdown. Defaults to the longest graceful actor stop.
    pub(super) default_shutdown_timeout_ms: std::sync::atomic::AtomicU64,
    /// Tenant scope of the supervisor: the scope nested supervisors are registered under in
    /// the registry hierarchy. Worker children are scoped by their own actor context.
    pub(super) scope: std::sync::RwLock<RequestContext>,
    /// Serializes failure handling: one child failure is decided and applied at a time, so
    /// two simultaneous crashes cannot both restart the same group (a one-for-all restart
    /// replaces every instance, which makes the sibling's pending exit report stale).
    pub(super) restart_turn: Arc<tokio::sync::Mutex<()>>,
    /// Source of `start_seq`: workers and nested supervisors live in separate maps, so a shared
    /// counter is what lets shutdown stop them in the reverse of their common start order.
    pub(super) next_start_seq: Arc<std::sync::atomic::AtomicU64>,
    /// Set when a shutdown begins, so a child added meanwhile is refused, not stranded.
    pub(super) shutting_down: Arc<tokio::sync::watch::Sender<bool>>,
    /// Latched when a child is gone for good (restart budget spent, replacement never started).
    /// Set where the failure happens, shared by the whole tree, so health never depends on the
    /// bounded event channel.
    pub(super) failed: Arc<tokio::sync::watch::Sender<bool>>,
}

/// A worker child plus its restart bookkeeping.
pub(super) struct SupervisedActor {
    /// Position in the supervisor's start order (kept across restarts).
    pub(super) start_seq: u64,
    /// The running actor.
    pub(super) actor: Arc<RwLock<ActorInstance>>,
    /// Handle to abort the actor task. The registry's termination watcher owns the task itself;
    /// its id tells the supervisor which instance an exit report is about.
    pub(super) handle: Option<tokio::task::AbortHandle>,
    /// Total restarts so far.
    pub(super) restart_count: u32,
    /// When the last restart happened.
    pub(super) last_restart: Option<tokio::time::Instant>,
    /// One timestamp per restart; those inside the strategy window count against its budget.
    pub(super) restart_timestamps: Vec<tokio::time::Instant>,
    /// Spec used to build each replacement instance (includes its facets).
    pub(super) spec: crate::ChildSpec,
    /// Tenant scope the child is registered under (its own actor context).
    pub(super) scope: RequestContext,
}

/// A child supervisor plus its restart bookkeeping.
///
/// Its events reach the parent through a forwarding task spawned when it is added; the task is
/// not stored here.
pub(super) struct SupervisedSupervisor {
    /// Position in the supervisor's start order (kept across restarts).
    pub(super) start_seq: u64,
    /// The child supervisor instance
    pub(super) supervisor: Arc<RwLock<Supervisor>>,
    /// Task handle, used to watch for termination.
    pub(super) handle: Option<tokio::task::JoinHandle<()>>,
    /// Total restarts so far.
    pub(super) restart_count: u32,
    /// When the last restart happened.
    pub(super) last_restart: Option<tokio::time::Instant>,
    /// One timestamp per restart, for the restart budget.
    pub(super) restart_timestamps: Vec<tokio::time::Instant>,
    /// Restart policy from the spec.
    pub(super) restart: RestartPolicy,
    /// Own stop timeout in ms; `None` uses the supervisor's default stop budget.
    pub(super) shutdown_timeout_ms: Option<u64>,
}

/// Collected info about a child supervisor for batch shutdown, led by its start position.
pub(super) type SupervisorShutdownEntry = (
    u64,
    ActorId,
    Arc<RwLock<Supervisor>>,
    Option<tokio::task::JoinHandle<()>>,
    Option<u64>,
);

pub(super) type SupervisorShutdownInfo = Vec<SupervisorShutdownEntry>;

/// Collected info about a child actor for batch shutdown, led by its start position.
pub(super) type ActorShutdownEntry = (
    u64,
    ActorId,
    Arc<RwLock<ActorInstance>>,
    Option<tokio::task::AbortHandle>,
    Option<u64>,
    RequestContext,
);

pub(super) type ActorShutdownInfo = Vec<ActorShutdownEntry>;
