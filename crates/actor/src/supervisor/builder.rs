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

/// Supervisor errors
///
/// ## Error Types
/// All errors are returned when supervisor operations fail.
/// Errors are designed to be actionable and include context.
#[derive(Debug, thiserror::Error)]
pub enum SupervisorError {
    /// Actor creation failed
    ///
    /// ## When This Occurs
    /// - Factory function returns an error
    /// - Actor initialization fails
    ///
    /// ## Context
    /// The error message includes the original error from the factory.
    #[error("Actor creation failed: {0}")]
    ActorCreationFailed(String),

    /// Child not found
    ///
    /// ## When This Occurs
    /// - Attempting to remove a child that doesn't exist
    /// - Attempting to restart a child that doesn't exist
    ///
    /// ## Context
    /// The `ActorId` of the missing child is included.
    #[error("Child not found: {0:?}")]
    ChildNotFound(ActorId),

    /// Maximum restarts exceeded
    ///
    /// ## When This Occurs
    /// - Child has been restarted more than `max_restarts` times
    /// - Restarts occurred within the `within_seconds` time window
    ///
    /// ## Behavior
    /// When this error occurs, the supervisor stops attempting to restart
    /// the child and may escalate to the parent supervisor (if present).
    #[error("Max restarts exceeded")]
    MaxRestartsExceeded,

    /// Restart failed
    ///
    /// ## When This Occurs
    /// - Actor factory fails during restart
    /// - Actor start fails during restart
    ///
    /// ## Context
    /// The error message includes the original error from the restart attempt.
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

    /// Configuration error
    ///
    /// ## When This Occurs
    /// - Invalid supervisor configuration from proto/TOML
    /// - Missing required fields
    /// - Invalid enum values
    ///
    /// ## Context
    /// The error message includes details about what is invalid.
    #[error("Configuration error: {0}")]
    ConfigError(String),

    /// A facet declared on a child could not be created or attached
    ///
    /// ## When This Occurs
    /// - The facet type is not in the facet registry
    /// - The facet factory or its `on_attach` fails (for example durability with its storage down)
    ///
    /// ## Behavior
    /// The child is not started (or, on a restart, the replacement counts as failed): it never
    /// runs without a facet it declared. Facets already attached to it are detached.
    #[error("Facet failed: {0}")]
    FacetFailed(String),

    /// A task that stops part of the supervision tree did not finish
    ///
    /// ## When This Occurs
    /// - A stop task panicked (a fault in the supervisor or in registry teardown; an actor's
    ///   own `terminate` panic is contained by its teardown task and is not one)
    /// - A child supervisor could not be locked by its deadline
    ///
    /// ## Behavior
    /// The other children are still stopped; the first failure is returned afterwards. The
    /// error names the cause, never the panic payload (it may hold a tenant's text).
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

/// Supervisor builder for fluent API
///
/// ## Example
/// ```rust,ignore
/// let (supervisor, event_rx) = SupervisorBuilder::new("my-supervisor-label".to_string())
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
    /// Supervision strategy
    strategy: SupervisionStrategy,
    /// Children to add (ChildSpec - proto-first design)
    children: Vec<crate::ChildSpec>,
    /// Parent supervisor (for hierarchical trees)
    parent: Option<Supervisor>,
    /// Tenant scope of the supervisor; the no-auth tenant when unset.
    scope: Option<crate::RequestContext>,
    /// Stop budget of children without their own shutdown timeout; the longest graceful actor
    /// stop when unset.
    default_shutdown_timeout: Option<std::time::Duration>,
}

impl SupervisorBuilder {
    /// Create a new supervisor builder.
    ///
    /// `id` is the supervisor's own id, as for [`Supervisor::new`].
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

    /// Set supervision strategy
    pub fn with_strategy(mut self, strategy: SupervisionStrategy) -> Self {
        self.strategy = strategy;
        self
    }

    /// Add a child specification (ChildSpec - proto-first design)
    ///
    /// ## Example
    /// ```rust,ignore
    /// let child_actor_id = ActorId::new("worker1", "worker", "ns", "node1").unwrap();
    /// builder.add_child(ChildSpec::worker_sync(
    ///     child_actor_id,
    ///     Arc::new(|| Ok(actor)),
    /// ))
    /// ```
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

    /// Set parent supervisor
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

        // Add all children
        for spec in self.children {
            supervisor.add_child(spec).await?;
        }

        Ok((supervisor, event_rx))
    }
}
