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

//! Construction of a supervisor.

use crate::{ActorId, ActorRegistry, RequestContext, RequestContextExt};
use std::time::Duration;

/// Namespace of the default supervisor scope.
const DEFAULT_SCOPE_NAMESPACE: &str = "default";
use std::sync::Arc;

use tokio::sync::{mpsc, RwLock};

use super::super::state::SupervisorState;
use super::super::{SupervisionStrategy, Supervisor, SupervisorEvent};
use indexmap::IndexMap;
use plexspaces_facet::FacetRegistry;
use plexspaces_proto::supervision::v1::SupervisorStats;

impl Supervisor {
    /// Create a new supervisor
    ///
    /// ## Arguments
    /// * `supervisor_id` - The supervisor's own id. The registry hierarchy and links record the
    ///   supervisor under it. It must not be reused as a child's instance `name` or as
    ///   `ActorIdentity.name` in application specs; workers and nested supervisors have their
    ///   own ids via [`crate::ChildSpec::actor_id`].
    /// * `strategy` - Supervision strategy (OneForOne, OneForAll, RestForOne)
    /// * `actor_registry` - The node's registry: children are registered in it and their
    ///   `ActorRef`s route through it
    /// * `facet_registry` - Creates the facets declared on child specs
    ///
    /// ## Returns
    /// Tuple of (Supervisor, event receiver channel)
    pub fn new(
        supervisor_id: ActorId,
        strategy: SupervisionStrategy,
        actor_registry: Arc<ActorRegistry>,
        facet_registry: Arc<FacetRegistry>,
    ) -> (Self, mpsc::Receiver<SupervisorEvent>) {
        let (event_tx, event_rx) = mpsc::channel(100);

        let state = SupervisorState {
            id: supervisor_id,
            strategy: Arc::new(RwLock::new(strategy)),
            children: Arc::new(RwLock::new(IndexMap::new())),
            declared: Arc::new(RwLock::new(IndexMap::new())),
            child_supervisors: Arc::new(RwLock::new(IndexMap::new())),
            parent: std::sync::OnceLock::new(),
            stats: Arc::new(RwLock::new(SupervisorStats::default())),
            event_tx,
            actor_registry,
            facet_registry,
            default_shutdown_timeout_ms: std::sync::atomic::AtomicU64::new(millis(
                crate::actor_instance::MAX_GRACEFUL_STOP,
            )),
            // tenant-source: the default scope of a supervisor; children carry their own.
            scope: std::sync::RwLock::new(RequestContext::new_without_auth(
                plexspaces_common::NO_AUTH_TENANT_ID.to_string(),
                DEFAULT_SCOPE_NAMESPACE.to_string(),
            )),
            restart_turn: Arc::new(tokio::sync::Mutex::new(())),
            next_start_seq: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            shutting_down: Arc::new(tokio::sync::watch::channel(false).0),
            failed: Arc::new(tokio::sync::watch::channel(false).0),
        };

        (Supervisor { inner: Arc::new(state) }, event_rx)
    }

    /// Sets the tenant scope of this supervisor (default: the no-auth tenant). Nested
    /// supervisors are registered in the registry hierarchy under this scope.
    pub fn with_scope(self, scope: RequestContext) -> Self {
        self.set_scope(scope);
        self
    }

    /// Replaces the scope; a poisoned lock still holds a valid scope, so it is reused.
    pub(in crate::supervisor) fn set_scope(&self, scope: RequestContext) {
        *self.scope.write().unwrap_or_else(|e| e.into_inner()) = scope;
    }

    /// The tenant scope of this supervisor.
    pub(in crate::supervisor) fn scope(&self) -> RequestContext {
        self.scope.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Sets the time a child without its own shutdown timeout ("infinity") may take to stop
    /// before the supervisor gives up on it. The default covers a full graceful actor stop.
    pub fn with_default_shutdown_timeout(self, timeout: Duration) -> Self {
        self.default_shutdown_timeout_ms
            .store(millis(timeout), std::sync::atomic::Ordering::Relaxed);
        self
    }

    /// The stop budget of a child without its own shutdown timeout.
    pub(in crate::supervisor) fn default_shutdown_timeout(&self) -> Duration {
        Duration::from_millis(
            self.default_shutdown_timeout_ms.load(std::sync::atomic::Ordering::Relaxed),
        )
    }

    /// The next position in the start order shared by workers and child supervisors.
    pub(in crate::supervisor) fn next_start_seq(&self) -> u64 {
        self.next_start_seq.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    }

    /// Receiver of the failure latch: `true` once a child of this supervisor is gone for good and
    /// no supervisor above could rebuild it. It stays `true` until this subtree is rebuilt.
    pub fn failure(&self) -> tokio::sync::watch::Receiver<bool> {
        self.failed.subscribe()
    }

    /// Latches the failure of this supervisor only: its parent rebuilds it and latches itself
    /// only when that fails or its own budget is spent, so the root answers for the whole tree.
    pub(in crate::supervisor) fn mark_failed(&self) {
        self.failed.send_replace(true);
    }

    /// The parent supervisor, `None` for a root or once the parent was dropped.
    pub(in crate::supervisor) fn parent_supervisor(&self) -> Option<Supervisor> {
        self.parent.get()?.upgrade().map(|inner| Supervisor { inner })
    }

    /// Links this supervisor to `parent`, which it does not keep alive. A fresh supervisor has
    /// no parent yet; a second link is ignored.
    pub fn with_parent(self, parent: &Supervisor) -> Self {
        let _ = self.parent.set(Arc::downgrade(&parent.inner));
        self
    }

    /// This supervisor's id.
    pub fn actor_id(&self) -> &ActorId {
        &self.id
    }
}

/// A duration as whole milliseconds, saturating.
fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}
