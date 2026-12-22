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

//! The [`Facet`] trait and the value types facets exchange with [`crate::FacetContainer`].
//!
//! A facet adds a cross-cutting capability (durability, timers, key-value access) to an actor
//! at runtime. The container orders facets by priority (higher runs first on the way in) and
//! drives their lifecycle hooks and message interception. See `docs/actor-system.md`.

use async_trait::async_trait;
use plexspaces_proto::facets::v1::FacetRejectionCode;
use serde_json::Value;
use std::any::Any;

use crate::exit_reason::ExitReason;

/// A facet that can be dynamically attached to actors
#[async_trait]
pub trait Facet: Send + Sync + Any {
    /// Registry name of this facet type (for example `"timer"`); one per actor.
    fn facet_type(&self) -> &str;

    /// For downcasting to the concrete facet.
    fn as_any(&self) -> &dyn Any;

    /// Mutable form of `as_any`.
    fn as_any_mut(&mut self) -> &mut dyn Any;

    /// Called on attach; `config` includes the injected `_tenant_id` and `_namespace`.
    async fn on_attach(&mut self, actor_id: &str, config: Value) -> Result<(), FacetError>;

    /// Called on detach.
    async fn on_detach(&mut self, actor_id: &str) -> Result<(), FacetError>;

    /// Intercept a method call before it reaches the actor.
    ///
    /// `headers` carries the message headers map (same `headers` field from `Message`).
    /// Facets can read `headers["memo_key"]` for an explicit cache key, `correlation_id`
    /// for idempotency tracking, or any other routing metadata.
    async fn before_method(
        &self,
        _method: &str,
        _args: &[u8],
        _headers: &std::collections::HashMap<String, String>,
    ) -> Result<InterceptResult, FacetError> {
        Ok(InterceptResult::Continue)
    }

    /// Intercept a method call after the actor processes it.
    ///
    /// `result` is the serialized reply when the caller has one; an empty slice means no reply
    /// payload is available (for example the handler answered the sender directly), never
    /// "the reply was empty", so facets that store results must ignore it.
    /// `headers` is the same headers map passed to `before_method`.
    async fn after_method(
        &self,
        _method: &str,
        _args: &[u8],
        _result: &[u8],
        _headers: &std::collections::HashMap<String, String>,
    ) -> Result<InterceptResult, FacetError> {
        Ok(InterceptResult::Continue)
    }

    /// Decide what to do with an actor error; default propagates it.
    async fn on_error(&self, _method: &str, _error: &str) -> Result<ErrorHandling, FacetError> {
        Ok(ErrorHandling::Propagate)
    }

    /// Facet state for persistence or migration; `Null` means stateless.
    fn get_state(&self) -> Result<Value, FacetError> {
        Ok(Value::Null)
    }

    /// Restore state saved by `get_state`.
    fn set_state(&mut self, _state: Value) -> Result<(), FacetError> {
        Ok(())
    }

    /// Configuration given at construction.
    fn get_config(&self) -> Value;

    /// Execution order: higher runs first before the actor and last after it.
    fn get_priority(&self) -> i32;

    /// Called when a linked actor's EXIT signal reaches this actor. Only runs when the actor has
    /// `trap_exit`, after `Actor::handle_exit` and before termination if the action is `Propagate`.
    /// `TimerFacet` cancels timers here; `ReminderFacet` ignores it because reminders outlive the actor.
    async fn on_exit(
        &mut self,
        _actor_id: &str,
        _from: &str,
        _reason: &ExitReason,
    ) -> Result<(), FacetError> {
        Ok(())
    }

    /// Called when a monitored actor goes down. Informational: the actor keeps running.
    async fn on_down(
        &mut self,
        _actor_id: &str,
        _monitored_id: &str,
        _reason: &ExitReason,
    ) -> Result<(), FacetError> {
        Ok(())
    }

    /// Called once `Actor::init` succeeded, before the message loop starts. Use it for setup
    /// that needs initialized actor state.
    async fn on_init_complete(&mut self, _actor_id: &str) -> Result<(), FacetError> {
        Ok(())
    }

    /// Called before `Actor::terminate`, while actor state is still readable. Use it for flushes
    /// (for example the durability journal); plain cleanup belongs in `on_detach`.
    async fn on_terminate_start(
        &mut self,
        _actor_id: &str,
        _reason: &ExitReason,
    ) -> Result<(), FacetError> {
        Ok(())
    }
}

/// Why a facet refused a message: a closed code plus text, so an asker can tell a refusal from
/// an answer and branch on the code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FacetRejection {
    /// Machine-readable reason class.
    pub code: FacetRejectionCode,
    /// Detail for the sender and the logs (for example the validation error text).
    pub message: String,
}

impl FacetRejection {
    /// A rejection with `code` and `message`.
    pub fn new(code: FacetRejectionCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    /// The proto code of the rejection.
    pub fn code(&self) -> FacetRejectionCode {
        self.code.clone()
    }

    /// Lowercase code name for metric labels and wire payloads (`invalid_argument`).
    pub fn code_label(&self) -> &'static str {
        match self.code {
            FacetRejectionCode::FacetRejectionCodeUnspecified => "unspecified",
            FacetRejectionCode::FacetRejectionCodeInvalidArgument => "invalid_argument",
            FacetRejectionCode::FacetRejectionCodeFailedPrecondition => "failed_precondition",
            FacetRejectionCode::FacetRejectionCodePermissionDenied => "permission_denied",
            FacetRejectionCode::FacetRejectionCodeResourceExhausted => "resource_exhausted",
            FacetRejectionCode::FacetRejectionCodeAborted => "aborted",
        }
    }
}

impl std::fmt::Display for FacetRejection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code_label(), self.message)
    }
}

/// A facet's verdict on one interception step.
#[derive(Debug)]
pub enum InterceptResult {
    /// Pass to the next facet, then the actor.
    Continue,
    /// Replace the arguments
    ReplaceArgs(Vec<u8>),
    /// Replace the result
    ReplaceResult(Vec<u8>),
    /// Stop processing and answer the sender with these bytes as a normal reply (a cache hit).
    ShortCircuit(Vec<u8>),
    /// Stop processing and refuse the message.
    ///
    /// Decision: a refusal is its own variant, not a `ShortCircuit` carrying error JSON, because
    /// the runtime must tell a refusal from an answer to count it, close it through the error
    /// path and give the asker a typed error. A per-facet error type was rejected: the runtime
    /// could not map it to a reply or a metric label without knowing every facet.
    Reject(FacetRejection),
}

/// What the caller does after `before_method` interception. `CallActor` carries no data, so the
/// common path allocates nothing.
#[derive(Debug, Clone)]
pub enum BeforeInterceptOutcome {
    /// Call the actor with the unmodified arguments
    CallActor,
    /// Call the actor with arguments replaced by a facet
    CallActorWithArgs(Vec<u8>),
    /// Don't call the actor, return this result directly (facet handled the message)
    ShortCircuit(Vec<u8>),
    /// Don't call the actor: a facet refused the message
    Reject {
        /// Facet type of the rejecting facet (the `facet` metric label).
        facet: String,
        /// Why the facet refused.
        rejection: FacetRejection,
    },
}

/// What to do with an actor error (`Facet::on_error`).
#[derive(Debug)]
pub enum ErrorHandling {
    /// Propagate the error
    Propagate,
    /// Retry the operation with maximum attempts
    Retry {
        /// Maximum number of retry attempts
        max_attempts: u32,
    },
    /// Replace with default value
    Default(Vec<u8>),
    /// Transform the error
    Transform(String),
}

/// Error type for facet operations
#[derive(Debug, thiserror::Error)]
pub enum FacetError {
    /// Facet with given type not found
    #[error("Facet not found: {0}")]
    NotFound(String),

    /// Configuration error (e.g., failed to downcast types)
    #[error("Configuration error: {0}")]
    ConfigurationError(String),

    /// Facet of this type already attached
    #[error("Facet already attached: {0}")]
    AlreadyAttached(String),

    /// Invalid facet configuration provided
    #[error("Invalid configuration: {0}")]
    InvalidConfig(String),

    /// Failed to attach facet to actor
    #[error("Attachment failed: {0}")]
    AttachmentFailed(String),

    /// Failed to detach facet from actor
    #[error("Detachment failed: {0}")]
    DetachmentFailed(String),

    /// Message interception processing failed
    #[error("Interception failed: {0}")]
    InterceptionFailed(String),

    /// A facet type the roadmap lists (`BuiltInFacetType`) but the node does not provide yet.
    #[error("Facet type not implemented: {0}")]
    NotImplemented(String),
}

/// Metadata about a facet attached to an actor
#[derive(Clone, Debug)]
pub struct FacetMetadata {
    /// Type identifier of the facet (e.g., "durability", "timer")
    pub facet_type: String,
    /// Priority for facet execution order (higher = earlier)
    pub priority: i32,
    /// When the facet was attached
    pub attached_at: std::time::Instant,
    /// Configuration for the facet
    pub config: Value,
}
