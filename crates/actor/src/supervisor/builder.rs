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

//! Supervisor errors, builder, and utility types.

use std::sync::Arc;
use tokio::sync::mpsc;

use crate::ActorId;

use super::{SupervisionStrategy, Supervisor, SupervisorEvent};

/// Errors from supervisor operations. Each carries enough context to act on.
#[derive(Debug, thiserror::Error)]
pub enum SupervisorError {
    /// The child's start function or initialization failed; carries the original error.
    #[error("Actor creation failed: {0}")]
    ActorCreationFailed(String),

    /// No child with this id (to remove or restart).
    #[error("Child not found: {0:?}")]
    ChildNotFound(ActorId),

    /// More than `max_restarts` restarts inside the `within_seconds` window. The supervisor stops
    /// restarting the child and escalates to its parent, if it has one.
    #[error("Max restarts exceeded")]
    MaxRestartsExceeded,

    /// The start function or the start itself failed during a restart; carries the cause.
    #[error("Restart failed: {0}")]
    RestartFailed(String),

    /// The tenant's actor cap refused a new child. Typed (and the text fixed by the registry) so
    /// a deploy can tell the caller why instead of reporting a server fault.
    #[error("{0}")]
    ActorLimitReached(&'static str),

    /// A child names a behavior class that is not registered in the application scope; fix the
    /// spec or register the class, a retry cannot succeed.
    #[error("Behavior class '{0}' is not registered")]
    ActorClassNotRegistered(String),

    /// The supervisor or child spec is invalid (bad enum value, out-of-range window or delay).
    #[error("Configuration error: {0}")]
    ConfigError(String),

    /// A facet declared on a child could not be created or attached (unknown facet type, or the
    /// factory or `on_attach` failed, e.g. durability with its storage down). The child is not
    /// started, or on a restart the replacement counts as failed; it never runs without a facet
    /// it declared.
    #[error("Facet failed: {0}")]
    FacetFailed(String),

    /// A task that stops part of the tree did not finish: a stop task panicked (an actor's own
    /// `terminate` panic is contained and does not count) or a child supervisor stayed locked
    /// past its deadline. The other children are still stopped and the first failure is returned
    /// afterwards. The cause is named, never the panic payload, which may hold tenant text.
    #[error("Shutdown task failed: {0}")]
    ShutdownTaskFailed(StopTaskFailure),
}

/// Why a task that stops part of the supervision tree did not finish.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum StopTaskFailure {
    /// The task panicked.
    #[error("a stop task panicked")]
    Panicked,
    /// The task was cancelled before it finished.
    #[error("a stop task was cancelled")]
    Cancelled,
    /// A child supervisor was still locked at its shutdown deadline, so it was not stopped.
    #[error("a child supervisor was busy at its shutdown deadline")]
    SupervisorBusy,
}

impl SupervisorError {
    /// Whether a replacement start that ended in this error is tried again: a failed start and
    /// the tenant cap are both transient (another actor may stop meanwhile).
    pub(super) fn is_retryable_start(&self) -> bool {
        matches!(self, Self::RestartFailed(_) | Self::ActorLimitReached(_))
    }

    /// Returns the proto error code corresponding to this error variant.
    pub fn code(&self) -> plexspaces_proto::actor::v1::SupervisorErrorCode {
        use plexspaces_proto::actor::v1::SupervisorErrorCode;
        match self {
            SupervisorError::ActorCreationFailed(_) => {
                SupervisorErrorCode::SupervisorErrorChildStartFailed
            }
            SupervisorError::ChildNotFound(_) => SupervisorErrorCode::SupervisorErrorChildNotFound,
            SupervisorError::MaxRestartsExceeded => {
                SupervisorErrorCode::SupervisorErrorMaxRestartsExceeded
            }
            SupervisorError::RestartFailed(_) => {
                SupervisorErrorCode::SupervisorErrorChildStartFailed
            }
            SupervisorError::ConfigError(_) => SupervisorErrorCode::SupervisorErrorConfigError,
            SupervisorError::ActorLimitReached(_) => {
                SupervisorErrorCode::SupervisorErrorChildStartFailed
            }
            SupervisorError::ShutdownTaskFailed(_) => {
                SupervisorErrorCode::SupervisorErrorShutdownTaskFailed
            }
            SupervisorError::FacetFailed(_) => SupervisorErrorCode::SupervisorErrorFacetFailed,
            SupervisorError::ActorClassNotRegistered(_) => {
                SupervisorErrorCode::SupervisorErrorClassNotRegistered
            }
        }
    }
}

/// Fluent builder for a [`Supervisor`] and its initial children.
///
/// # Examples
/// ```rust,ignore
/// let (supervisor, event_rx) = SupervisorBuilder::new(supervisor_id)
///     .with_strategy(SupervisionStrategy::OneForOne { max_restarts: 3, within_seconds: 60 })
///     .add_child(ChildSpec::worker_sync(
///         child_actor_id,
///         Arc::new(|| Ok(actor)),
///     ))
///     .build(actor_registry, facet_registry)
///     .await?;
/// ```
pub struct SupervisorBuilder {
    /// Opaque supervisor label (same semantics as [`Supervisor::new`] first argument).
    id: ActorId,
    /// Restart strategy; one-for-one, 3 restarts per 60 s by default.
    strategy: SupervisionStrategy,
    /// Children to start, in order, when built.
    children: Vec<crate::ChildSpec>,
    /// Parent to escalate to, if any.
    parent: Option<Supervisor>,
    /// Tenant scope of the supervisor; the no-auth tenant when unset.
    scope: Option<crate::RequestContext>,
    /// Stop budget of children without their own shutdown timeout; the longest graceful actor
    /// stop when unset.
    default_shutdown_timeout: Option<std::time::Duration>,
}

impl SupervisorBuilder {
    /// Starts a builder; `id` is the supervisor's own id, as for [`Supervisor::new`].
    pub fn new(id: ActorId) -> Self {
        SupervisorBuilder {
            id,
            strategy: SupervisionStrategy::OneForOne {
                max_restarts: 3,
                within_seconds: 60,
            },
            children: Vec::new(),
            parent: None,
            scope: None,
            default_shutdown_timeout: None,
        }
    }

    /// Sets the restart strategy.
    pub fn with_strategy(mut self, strategy: SupervisionStrategy) -> Self {
        self.strategy = strategy;
        self
    }

    /// Queues a child spec; it is started by [`Self::build`].
    pub fn add_child(mut self, spec: crate::ChildSpec) -> Self {
        self.children.push(spec);
        self
    }

    /// Sets the tenant scope of the supervisor (see [`Supervisor::with_scope`]).
    pub fn with_scope(mut self, scope: crate::RequestContext) -> Self {
        self.scope = Some(scope);
        self
    }

    /// Sets the stop budget of children without their own shutdown timeout (see
    /// [`Supervisor::with_default_shutdown_timeout`]).
    pub fn with_default_shutdown_timeout(mut self, timeout: std::time::Duration) -> Self {
        self.default_shutdown_timeout = Some(timeout);
        self
    }

    /// Links this supervisor under `parent`, so failures it cannot handle escalate there.
    pub fn with_parent(mut self, parent: Supervisor) -> Self {
        self.parent = Some(parent);
        self
    }

    /// Build the supervisor on the node's registries: started children register in
    /// `actor_registry`, and `facet_registry` creates the facets declared on child specs when
    /// they start and restart.
    pub async fn build(
        self,
        actor_registry: Arc<crate::ActorRegistry>,
        facet_registry: Arc<plexspaces_facet::FacetRegistry>,
    ) -> Result<(Supervisor, mpsc::Receiver<SupervisorEvent>), SupervisorError> {
        let (mut supervisor, event_rx) =
            Supervisor::new(self.id, self.strategy, actor_registry, facet_registry);

        if let Some(parent) = self.parent {
            supervisor = supervisor.with_parent(&parent);
        }
        if let Some(scope) = self.scope {
            supervisor = supervisor.with_scope(scope);
        }
        if let Some(timeout) = self.default_shutdown_timeout {
            supervisor = supervisor.with_default_shutdown_timeout(timeout);
        }

        for spec in self.children {
            supervisor.add_child(spec).await?;
        }

        Ok((supervisor, event_rx))
    }
}
