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

//! Core actor types: the `Actor` trait plus its error and behavior-kind types.
//!
//! `ActorInstance` (see `actor_instance`) owns one `Box<dyn Actor>` and calls its hooks in a
//! fixed order: `init`, `on_facets_ready`, `handle_message` per message, then
//! `on_facets_detaching` and `terminate`. Most users get an `Actor` from the SDK annotations
//! (`#[gen_server_actor]` etc.) instead of implementing it by hand.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

use crate::actor_context::ActorContext;
use crate::{ExitAction, ExitReason};
use plexspaces_proto::common::v1::Message;
use plexspaces_service_traits::ActorId;
use plexspaces_service_traits::JournalError;
use plexspaces_service_traits::SpawnedActorRef;

/// Everything a behavior sees while handling one message.
pub struct BehaviorContext {
    /// The actor's context.
    pub actor_context: Arc<ActorContext>,
    /// The message being handled.
    pub message: Message,
    /// Who sent the message, if known.
    pub sender: Option<SpawnedActorRef>,
    /// Links a reply to its request; also used for tracing.
    pub correlation_id: Option<String>,
}

/// The behavior of one actor: the hooks the runtime calls on its message loop.
///
/// Only `handle_message` and `behavior_type` are required. The runtime calls the hooks one at
/// a time, so `&mut self` needs no locking. Prefer the SDK annotations over a manual impl.
///
/// # Examples
/// ```rust,ignore
/// use plexspaces_sdk::{gen_server_actor, handler, json, plexspaces_handlers};
///
/// #[gen_server_actor]
/// struct Counter { count: i32 }
///
/// #[plexspaces_handlers]
/// impl Counter {
///     #[handler("increment")]
///     async fn increment(&mut self, _ctx: &ActorContext, _msg: &Message)
///         -> Result<serde_json::Value, BehaviorError> {
///         self.count += 1;
///         Ok(json!({ "count": self.count }))
///     }
/// }
/// ```
#[async_trait]
pub trait Actor: Send + Sync {
    /// Roles of which a verified user must hold one to message this actor; empty means anyone
    /// of the tenant may. The spawn helpers attach the `rbac` facet from it, so the node
    /// enforces it (docs/security.md, "Actor roles"). The SDK macros' `roles = [..]` overrides it.
    fn required_roles(&self) -> &'static [&'static str] {
        &[]
    }

    /// Runs once before the message loop starts; an error leaves the actor `Failed`.
    async fn init(&mut self, _ctx: &ActorContext) -> Result<(), ActorError> {
        Ok(())
    }

    /// Handles one message from the mailbox.
    async fn handle_message(
        &mut self,
        ctx: &ActorContext,
        msg: Message,
    ) -> Result<(), BehaviorError>;

    /// Handles an EXIT signal from a linked actor. Only called when `trap_exit` is true;
    /// the default propagates the exit.
    async fn handle_exit(
        &mut self,
        _ctx: &ActorContext,
        _from: &ActorId,
        _reason: &ExitReason,
    ) -> Result<ExitAction, ActorError> {
        Ok(ExitAction::ExitActionPropagate)
    }

    /// Cleanup hook, run once as the actor stops.
    async fn terminate(
        &mut self,
        _ctx: &ActorContext,
        _reason: &ExitReason,
    ) -> Result<(), ActorError> {
        Ok(())
    }

    /// Serializes state for a durability checkpoint; `None` means nothing to save.
    async fn capture_checkpoint_state(
        &mut self,
        _ctx: &ActorContext,
    ) -> Result<Option<Vec<u8>>, ActorError> {
        Ok(None)
    }

    /// Restores state saved by `capture_checkpoint_state`; returns whether it was applied.
    async fn restore_checkpoint_state(
        &mut self,
        _ctx: &ActorContext,
        _state_data: &[u8],
    ) -> Result<bool, ActorError> {
        Ok(false)
    }

    /// Called once all facets are attached and initialized.
    async fn on_facets_ready(&mut self, _ctx: &ActorContext) -> Result<(), ActorError> {
        Ok(())
    }

    /// Called before facets are detached during shutdown.
    async fn on_facets_detaching(
        &mut self,
        _ctx: &ActorContext,
        _reason: &ExitReason,
    ) -> Result<(), ActorError> {
        Ok(())
    }

    /// Optional flag that is true while the journal is being replayed, so timers and outbound
    /// messages are suppressed. WASM actors return their host `is_replaying` flag.
    fn replay_signal(&self) -> Option<std::sync::Arc<std::sync::atomic::AtomicBool>> {
        None
    }

    /// The OTP-style kind of this actor.
    fn behavior_type(&self) -> BehaviorType;

    /// Kind reported to the registry and logs; defaults to `behavior_type()`.
    fn behavior_kind(&self) -> BehaviorType {
        self.behavior_type()
    }
}

/// OTP-inspired actor kinds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum BehaviorType {
    /// Request/reply server.
    GenServer,
    /// Fire-and-forget event handler.
    GenEvent,
    /// Finite state machine.
    GenStateMachine,
    /// Durable workflow orchestration.
    Workflow,
    /// User-defined kind; the string is its type name.
    Custom(String),
}

impl BehaviorType {
    /// Canonical `actor_type` segment for ActorId and BehaviorRegistry keys.
    pub fn actor_type_slug(&self) -> std::borrow::Cow<'_, str> {
        use std::borrow::Cow;
        match self {
            BehaviorType::GenServer => Cow::Borrowed("gen_server"),
            BehaviorType::GenEvent => Cow::Borrowed("gen_event"),
            BehaviorType::GenStateMachine => Cow::Borrowed("gen_state_machine"),
            BehaviorType::Workflow => Cow::Borrowed("workflow"),
            BehaviorType::Custom(s) => Cow::Borrowed(s.as_str()),
        }
    }
}

/// Errors a behavior returns from message handling.
#[derive(Debug, thiserror::Error)]
pub enum BehaviorError {
    /// No handler registered for the message's operation.
    #[error("Handler not found: {0}")]
    HandlerNotFound(String),
    /// The behavior cannot handle this kind of message.
    #[error("Unsupported message type")]
    UnsupportedMessage,
    /// An FSM transition was rejected.
    #[error("State transition failed: {0}")]
    TransitionFailed(String),
    /// The handler failed.
    #[error("Processing error: {0}")]
    ProcessingError(String),
    /// The runtime instance behind the behavior can no longer run (for example a WASM component
    /// instance that trapped). The actor terminates so a supervisor can restart it with a fresh
    /// instance instead of feeding more messages to a dead one.
    #[error("Instance poisoned: {0}")]
    InstancePoisoned(String),
}

impl BehaviorError {
    /// Returns the proto error code corresponding to this error variant.
    pub fn code(&self) -> plexspaces_proto::actor::v1::BehaviorErrorCode {
        use plexspaces_proto::actor::v1::BehaviorErrorCode;
        match self {
            BehaviorError::HandlerNotFound(_) => BehaviorErrorCode::BehaviorErrorHandlerNotFound,
            BehaviorError::UnsupportedMessage => BehaviorErrorCode::BehaviorErrorUnsupportedMessage,
            BehaviorError::TransitionFailed(_) => BehaviorErrorCode::BehaviorErrorTransitionFailed,
            BehaviorError::ProcessingError(_) => BehaviorErrorCode::BehaviorErrorProcessingError,
            BehaviorError::InstancePoisoned(_) => BehaviorErrorCode::BehaviorErrorInstancePoisoned,
        }
    }
}

/// Errors from actor lifecycle and messaging operations.
#[derive(Debug, thiserror::Error)]
pub enum ActorError {
    /// Enqueue or dequeue failed.
    #[error("Mailbox error: {0}")]
    MailboxError(String),
    /// The behavior failed (message text only).
    #[error("Behavior error: {0}")]
    BehaviorError(String),
    /// The durability journal failed.
    #[error("Journal error: {0}")]
    JournalError(String),
    /// No such actor.
    #[error("Actor not found: {0}. Hint: Verify the actor ID is correct and the actor has been spawned.")]
    NotFound(String),
    /// An actor with this id is already registered.
    #[error("Actor already exists: {0}")]
    AlreadyExists(String),
    /// Operation not allowed in the actor's current state.
    #[error("Invalid state: {0}")]
    InvalidState(String),
    /// `unbecome` was called with an empty behavior stack.
    #[error("No behavior to restore")]
    NoBehaviorToRestore,
    /// A request got no reply in time.
    #[error("Request timeout. Hint: The actor may be overloaded or unreachable. Consider increasing the timeout or checking actor health.")]
    Timeout,
    /// The target actor has terminated.
    #[error("Actor terminated")]
    ActorTerminated,
    /// A facet refused or failed; the typed error stays matchable (for example `NotImplemented`).
    #[error("Facet error: {0}")]
    FacetError(plexspaces_facet::FacetError),
    /// The tenant's actor cap refused a new actor (fixed text, safe to show the caller).
    #[error("{0}")]
    LimitReached(&'static str),
    /// The behavior class the child names is not registered in the scope; a retry cannot succeed.
    #[error("Behavior class '{0}' is not registered")]
    ClassNotRegistered(String),
}

impl ActorError {
    /// Returns the proto error code corresponding to this error variant.
    pub fn code(&self) -> plexspaces_proto::actor::v1::ActorErrorCode {
        use plexspaces_proto::actor::v1::ActorErrorCode;
        match self {
            ActorError::MailboxError(_) => ActorErrorCode::ActorErrorMailboxError,
            ActorError::BehaviorError(_) => ActorErrorCode::ActorErrorBehaviorError,
            ActorError::JournalError(_) => ActorErrorCode::ActorErrorJournalError,
            ActorError::NotFound(_) => ActorErrorCode::ActorErrorNotFound,
            ActorError::AlreadyExists(_) => ActorErrorCode::ActorErrorAlreadyExists,
            ActorError::InvalidState(_) => ActorErrorCode::ActorErrorInvalidState,
            ActorError::NoBehaviorToRestore => ActorErrorCode::ActorErrorInvalidState,
            ActorError::Timeout => ActorErrorCode::ActorErrorTimeout,
            ActorError::ActorTerminated => ActorErrorCode::ActorErrorTerminated,
            ActorError::FacetError(_) => ActorErrorCode::ActorErrorFacetError,
            ActorError::LimitReached(_) => ActorErrorCode::ActorErrorLimitReached,
            ActorError::ClassNotRegistered(_) => ActorErrorCode::ActorErrorClassNotRegistered,
        }
    }
}

impl From<JournalError> for ActorError {
    fn from(e: JournalError) -> Self {
        ActorError::JournalError(e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use plexspaces_proto::actor::v1::BehaviorErrorCode;

    #[test]
    fn every_behavior_error_maps_to_its_own_proto_code() {
        let cases = [
            (
                BehaviorError::HandlerNotFound("x".into()),
                BehaviorErrorCode::BehaviorErrorHandlerNotFound,
            ),
            (
                BehaviorError::UnsupportedMessage,
                BehaviorErrorCode::BehaviorErrorUnsupportedMessage,
            ),
            (
                BehaviorError::TransitionFailed("x".into()),
                BehaviorErrorCode::BehaviorErrorTransitionFailed,
            ),
            (
                BehaviorError::ProcessingError("x".into()),
                BehaviorErrorCode::BehaviorErrorProcessingError,
            ),
            (
                BehaviorError::InstancePoisoned("x".into()),
                BehaviorErrorCode::BehaviorErrorInstancePoisoned,
            ),
        ];
        for (error, code) in cases {
            assert_eq!(error.code(), code, "{error}");
        }
    }
}
