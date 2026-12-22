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

/// Finite state machine behavior (Erlang `gen_statem`) over your own state type `S` and event
/// type `E`.
///
/// The transition function maps `(state, event)` to the next state, or `None` to stay. It is
/// driven by calling [`Self::transition`] with typed events, not by raw messages (see the
/// `Actor` impl below).
///
/// # Examples
/// ```rust,no_run
/// use plexspaces_actor::{ActorContext, BehaviorError, GenStateMachineBehavior};
///
/// #[derive(Clone)]
/// enum Door {
///     Open,
///     Closed,
/// }
///
/// # async fn demo(ctx: &ActorContext) -> Result<(), BehaviorError> {
/// let mut door = GenStateMachineBehavior::<Door, String>::new(
///     Door::Closed,
///     Box::new(|state: &Door, event: &String| match (state, event.as_str()) {
///         (Door::Closed, "open") => Some(Door::Open),
///         (Door::Open, "close") => Some(Door::Closed),
///         _ => None,
///     }),
/// );
/// door.transition(ctx, "open".to_string()).await?;
/// # Ok(())
/// # }
/// ```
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
    /// Creates a machine in `initial_state` that moves according to `transition_fn`.
    pub fn new(initial_state: S, transition_fn: TransitionFn<S, E>) -> Self {
        GenStateMachineBehavior {
            current_state: initial_state,
            transition_fn,
            state_handlers: Default::default(),
        }
    }

    /// The current state.
    pub fn current_state(&self) -> &S {
        &self.current_state
    }

    /// Registers a handler under `state_name`. The name is only a key: [`Self::transition`]
    /// does not look handlers up by state.
    pub fn add_state_handler(&mut self, state_name: String, handler: Box<dyn StateHandler<S, E>>) {
        self.state_handlers.insert(state_name, handler);
    }

    /// Applies `event`: asks the transition function for the next state and, if there is one,
    /// moves to it. Registered handlers are tried in unspecified order (hash map order); the
    /// first one that returns `Some(state)` replaces the next state with its own.
    pub async fn transition(
        &mut self,
        ctx: &crate::ActorContext,
        event: E,
    ) -> Result<(), BehaviorError> {
        let next_state = (self.transition_fn)(&self.current_state, &event);

        if let Some(new_state) = next_state {
            let mut handler_override = None;
            for (_, handler) in self.state_handlers.iter_mut() {
                if let Some(handler_state) = handler.handle(ctx, &new_state, event.clone()).await? {
                    handler_override = Some(handler_state);
                    break;
                }
            }

            if let Some(override_state) = handler_override {
                self.current_state = override_state;
            } else {
                self.current_state = new_state;
            }
        }

        Ok(())
    }
}

// A raw `Message` cannot be turned into the generic event `E`, so this behavior does not
// handle messages; callers use `transition` with typed events.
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
        Err(BehaviorError::UnsupportedMessage)
    }

    fn behavior_type(&self) -> BehaviorType {
        BehaviorType::GenStateMachine
    }
}

/// Optional hook that can replace the state chosen by the transition function.
#[async_trait]
pub trait StateHandler<S, E>: Send + Sync {
    /// Called with the new `state` and the `event`. Return `Some(s)` to move to `s` instead,
    /// or `None` to keep `state`.
    async fn handle(
        &mut self,
        ctx: &crate::ActorContext,
        state: &S,
        event: E,
    ) -> Result<Option<S>, BehaviorError>;
}
