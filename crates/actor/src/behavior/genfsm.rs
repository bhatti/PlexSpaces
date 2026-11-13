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

//! GenStateMachine: finite state machine behavior.

use async_trait::async_trait;
use plexspaces_proto::common::v1::Message;

use crate::{Actor, BehaviorError, BehaviorType};

/// State transition function for `GenStateMachineBehavior`.
type TransitionFn<S, E> = Box<dyn Fn(&S, &E) -> Option<S> + Send + Sync>;

/// GenStateMachine-like FSM behavior
pub struct GenStateMachineBehavior<S, E> {
    current_state: S,
    transition_fn: TransitionFn<S, E>,
    state_handlers: std::collections::HashMap<String, Box<dyn StateHandler<S, E>>>,
}

impl<S, E> GenStateMachineBehavior<S, E>
where
    S: Clone + Send + Sync + 'static,
    E: Clone + Send + Sync + 'static,
{
    /// Create new FSM behavior with initial state and transition function
    pub fn new(initial_state: S, transition_fn: TransitionFn<S, E>) -> Self {
        GenStateMachineBehavior {
            current_state: initial_state,
            transition_fn,
            state_handlers: Default::default(),
        }
    }

    /// Get current state
    pub fn current_state(&self) -> &S {
        &self.current_state
    }

    /// Add state handler for a specific state
    pub fn add_state_handler(&mut self, state_name: String, handler: Box<dyn StateHandler<S, E>>) {
        self.state_handlers.insert(state_name, handler);
    }

    /// Perform state transition
    ///
    /// ## Go-Style Signature
    /// Context is the first parameter (Go convention), followed by the event.
    pub async fn transition(
        &mut self,
        ctx: &crate::ActorContext,
        event: E,
    ) -> Result<(), BehaviorError> {
        // 1. Get next state from transition function
        let next_state = (self.transition_fn)(&self.current_state, &event);

        // 2. If there's a next state, call handler and update
        if let Some(new_state) = next_state {
            // Note: Since we don't know how to convert state to string for lookup,
            // we call the first handler that doesn't return None
            // In practice, users should only add handlers for specific states
            let mut handler_override = None;
            for (_, handler) in self.state_handlers.iter_mut() {
                if let Some(handler_state) = handler.handle(ctx, &new_state, event.clone()).await? {
                    // Handler can override the state
                    handler_override = Some(handler_state);
                    break; // Only call first handler that returns Some
                }
            }

            // Apply handler override or use transition_fn result
            if let Some(override_state) = handler_override {
                self.current_state = override_state;
            } else {
                self.current_state = new_state;
            }
        }

        // No transition occurred (stayed in same state)
        Ok(())
    }
}

// Note: ActorBehavior implementation is limited because we cannot deserialize
// Message into Event E generically without type information
#[async_trait]
impl<S, E> Actor for GenStateMachineBehavior<S, E>
where
    S: Clone + Send + Sync + 'static,
    E: Clone + Send + Sync + 'static,
{
    async fn handle_message(
        &mut self,
        _ctx: &crate::ActorContext,
        _msg: Message,
    ) -> Result<(), BehaviorError> {
        // Note: Generic message -> event deserialization is intentionally not implemented.
        // Users should call transition() directly with typed events for type safety.
        // This follows Rust's philosophy: explicit is better than implicit.
        // Similar frameworks (Erlang gen_event, Akka, Ray) also require explicit deserialization.
        Err(BehaviorError::UnsupportedMessage)
    }

    fn behavior_type(&self) -> BehaviorType {
        BehaviorType::GenStateMachine
    }
}

/// State handler trait
#[async_trait]
pub trait StateHandler<S, E>: Send + Sync {
    /// Handle event in current state
    ///
    /// ## Go-Style Signature
    /// Context is the first parameter (Go convention), followed by state and event.
    async fn handle(
        &mut self,
        ctx: &crate::ActorContext,
        state: &S,
        event: E,
    ) -> Result<Option<S>, BehaviorError>;
}
