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

//! Core facet abstractions
//!
//! ## Purpose
//! Defines the [`Facet`] trait that every dynamically attachable capability implements,
//! together with the value types exchanged between facets and the [`crate::FacetContainer`]:
//! [`InterceptResult`], [`BeforeInterceptOutcome`], [`ErrorHandling`], [`FacetError`] and
//! [`FacetMetadata`].
//!
//! ## Architecture Context
//! Facets let actors gain cross-cutting behavior (durability, timers, key-value access, ...)
//! at runtime without inheritance. The container in `facet_container.rs` orders facets by
//! priority and drives their lifecycle hooks and message interception.

use async_trait::async_trait;
use plexspaces_proto::facets::v1::FacetRejectionCode;
use serde_json::Value;
use std::any::Any;

use crate::exit_reason::ExitReason;

/// A facet that can be dynamically attached to actors
#[async_trait]
pub trait Facet: Send + Sync + Any {
    /// Unique identifier for this facet type
    fn facet_type(&self) -> &str;

    /// Get reference to self as Any (for downcasting)
    fn as_any(&self) -> &dyn Any;

    /// Get mutable reference to self as Any (for downcasting)
    fn as_any_mut(&mut self) -> &mut dyn Any;

    /// Called when facet is attached to an actor
    async fn on_attach(&mut self, actor_id: &str, config: Value) -> Result<(), FacetError>;

    /// Called when facet is detached from an actor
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

    /// Handle errors from the actor
    async fn on_error(&self, _method: &str, _error: &str) -> Result<ErrorHandling, FacetError> {
        Ok(ErrorHandling::Propagate)
    }

    /// Get current facet state (for persistence/migration)
    fn get_state(&self) -> Result<Value, FacetError> {
        Ok(Value::Null)
    }

    /// Restore facet state
    fn set_state(&mut self, _state: Value) -> Result<(), FacetError> {
        Ok(())
    }

    /// Get facet configuration (immutable)
    fn get_config(&self) -> Value;

    /// Get facet priority
    fn get_priority(&self) -> i32;

    /// Called when actor receives EXIT signal from linked actor
    /// Only called if actor has trap_exit=true
    ///
    /// ## Purpose
    /// Allows facets to handle EXIT signals from linked actors.
    /// For example, TimerFacet may cancel its timers. Reminders are durable and outlive the actor, so ReminderFacet ignores EXIT.
    ///
    /// ## When Called
    /// - Only if `ActorContext.trap_exit = true`
    /// - After `Actor::handle_exit()` is called
    /// - Before actor terminates (if ExitAction::Propagate)
    ///
    /// ## Default
    /// Does nothing - most facets don't need to handle EXIT signals
    async fn on_exit(
        &mut self,
        _actor_id: &str,
        _from: &str,
        _reason: &ExitReason,
    ) -> Result<(), FacetError> {
        Ok(())
    }

    /// Called when actor receives DOWN notification from monitored actor
    ///
    /// ## Purpose
    /// Allows facets to handle DOWN notifications from monitored actors.
    /// For example, facets may update state or trigger cleanup.
    ///
    /// ## When Called
    /// - After actor receives DOWN notification
    /// - Actor continues running (DOWN is informational, not fatal)
    ///
    /// ## Default
    /// Does nothing - most facets don't need to handle DOWN notifications
    async fn on_down(
        &mut self,
        _actor_id: &str,
        _monitored_id: &str,
        _reason: &ExitReason,
    ) -> Result<(), FacetError> {
        Ok(())
    }

    /// Called after actor.init() completes (for post-init setup)
    ///
    /// ## Purpose
    /// Allows facets to perform setup that requires actor to be initialized.
    /// For example, facets may need to access actor state after init().
    ///
    /// ## When Called
    /// - After `Actor::init()` completes successfully
    /// - Before actor enters message loop
    ///
    /// ## Default
    /// Does nothing - most facets don't need post-init setup
    async fn on_init_complete(&mut self, _actor_id: &str) -> Result<(), FacetError> {
        Ok(())
    }

    /// Called before actor.terminate() (for pre-terminate cleanup)
    ///
    /// ## Purpose
    /// Allows facets to perform cleanup before actor terminates.
    /// For example, TimerFacet may cancel timers, DurabilityFacet may flush journal.
    ///
    /// ## When Called
    /// - Before `Actor::terminate()` is called
    /// - Actor is still active (can access state)
    ///
    /// ## Default
    /// Does nothing - most facets clean up in on_detach()
    async fn on_terminate_start(
        &mut self,
        _actor_id: &str,
        _reason: &ExitReason,
    ) -> Result<(), FacetError> {
        Ok(())
    }
}

/// Why a facet refused to let a message reach the actor's handler.
///
/// ## Purpose
/// Carries a closed [`FacetRejectionCode`] and a human-readable message, so the sender of an
/// ask can tell a refusal from a normal answer and branch on the code.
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
        Self { code, message: message.into() }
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

/// Result of intercepting a method
#[derive(Debug)]
pub enum InterceptResult {
    /// Continue to next facet or actor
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

/// Outcome of before-method interception
///
/// ## Purpose
/// Clearly indicates what the caller should do after interception. The common case
/// (`CallActor`) carries no data, so interception allocates nothing unless a facet replaced
/// the arguments or short-circuited.
///
/// ## Design
/// - `CallActor`: call the actor's handle_message with the original arguments
/// - `CallActorWithArgs(args)`: call it with these replacement arguments (a facet returned `ReplaceArgs`)
/// - `ShortCircuit(result)`: Don't call the actor, return this result directly
/// - `Reject`: Don't call the actor, the facet refused the message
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

/// How to handle errors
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
