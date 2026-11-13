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

use crate::{ActorRegistry, RequestContext, RequestContextExt};
use std::time::Duration;

/// Namespace of the default supervisor scope.
const DEFAULT_SCOPE_NAMESPACE: &str = "default";
use std::sync::Arc;

use tokio::sync::{mpsc, RwLock};

use super::super::{SupervisionStrategy, Supervisor, SupervisorEvent};
use indexmap::IndexMap;
use plexspaces_facet::FacetRegistry;
use plexspaces_proto::supervision::v1::SupervisorStats;

impl Supervisor {
    /// Create a new supervisor
    ///
    /// ## Arguments
    /// * `supervisor_label` - The supervisor's own id: the canonical string form of an
    ///   [`ActorId`](crate::ActorId). The registry hierarchy and links record the supervisor
    ///   under it (a label that is not canonical panics when first read as an id). It must not be
    ///   reused as a child's instance `name` or as `ActorIdentity.name` in application specs;
    ///   workers and nested supervisors have their own canonical ids via
    ///   [`crate::ChildSpec::actor_id`].
    /// * `strategy` - Supervision strategy (OneForOne, OneForAll, RestForOne)
    /// * `actor_registry` - The node's registry: children are registered in it and their
    ///   `ActorRef`s route through it
    /// * `facet_registry` - Creates the facets declared on child specs
    ///
    /// ## Returns
    /// Tuple of (Supervisor, event receiver channel)
    pub fn new(
        supervisor_label: String,
        strategy: SupervisionStrategy,
        actor_registry: Arc<ActorRegistry>,
        facet_registry: Arc<FacetRegistry>,
    ) -> (Self, mpsc::Receiver<SupervisorEvent>) {
        let (event_tx, event_rx) = mpsc::channel(100);

        let supervisor = Supervisor {
            id: supervisor_label,
            strategy: Arc::new(RwLock::new(strategy)),
            children: Arc::new(RwLock::new(IndexMap::new())),
            child_supervisors: Arc::new(RwLock::new(IndexMap::new())),
            parent: None,
            stats: Arc::new(RwLock::new(SupervisorStats::default())),
            event_tx,
            actor_registry,
            facet_registry,
            default_shutdown_timeout: crate::actor_instance::MAX_GRACEFUL_STOP,
            // tenant-source: the default scope of a supervisor; children carry their own.
            scope: RequestContext::new_without_auth(
                plexspaces_common::NO_AUTH_TENANT_ID.to_string(),
                DEFAULT_SCOPE_NAMESPACE.to_string(),
            ),
            restart_turn: Arc::new(tokio::sync::Mutex::new(())),
        };

        (supervisor, event_rx)
    }

    /// Sets the tenant scope of this supervisor (default: the no-auth tenant). Nested
    /// supervisors are registered in the registry hierarchy under this scope.
    pub fn with_scope(mut self, scope: RequestContext) -> Self {
        self.scope = scope;
        self
    }

    /// Sets the time a child without its own shutdown timeout ("infinity") may take to stop
    /// before the supervisor gives up on it. The default covers a full graceful actor stop.
    pub fn with_default_shutdown_timeout(mut self, timeout: Duration) -> Self {
        self.default_shutdown_timeout = timeout;
        self
    }

    /// Set parent supervisor (for supervision trees)
    pub fn with_parent(mut self, parent: Arc<Supervisor>) -> Self {
        self.parent = Some(parent);
        self
    }
}
