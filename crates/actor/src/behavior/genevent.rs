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

//! GenEvent: fan-out of messages to a list of event handlers.

use async_trait::async_trait;
use plexspaces_proto::common::v1::Message;

use crate::{Actor, BehaviorError, BehaviorType};

/// Event behavior (Erlang `gen_event`): every incoming message is passed to every handler, in
/// the order added. If one handler fails, the rest do not run for that message.
///
/// # Examples
/// ```rust,no_run
/// use async_trait::async_trait;
/// use plexspaces_actor::{ActorContext, BehaviorError, EventHandler, GenEventBehavior};
/// use plexspaces_proto::common::v1::Message;
///
/// struct Logger;
///
/// #[async_trait]
/// impl EventHandler for Logger {
///     async fn handle_event(&mut self, _ctx: &ActorContext, event: Message) -> Result<(), BehaviorError> {
///         tracing::info!(message_id = %event.id, "event received");
///         Ok(())
///     }
/// }
///
/// let mut events = GenEventBehavior::new();
/// events.add_handler(Box::new(Logger));
/// ```
pub struct GenEventBehavior {
    handlers: Vec<Box<dyn EventHandler>>,
}

/// One subscriber of a [`GenEventBehavior`].
#[async_trait]
pub trait EventHandler: Send + Sync {
    /// Handles one event. An error stops the remaining handlers for this message.
    async fn handle_event(
        &mut self,
        ctx: &crate::ActorContext,
        event: Message,
    ) -> Result<(), BehaviorError>;
}

impl Default for GenEventBehavior {
    fn default() -> Self {
        Self::new()
    }
}

impl GenEventBehavior {
    /// Creates a behavior with no handlers.
    pub fn new() -> Self {
        GenEventBehavior {
            handlers: Vec::new(),
        }
    }

    /// Adds a handler after the existing ones.
    pub fn add_handler(&mut self, handler: Box<dyn EventHandler>) {
        self.handlers.push(handler);
    }

    /// Removes all handlers.
    pub fn clear_handlers(&mut self) {
        self.handlers.clear();
    }
}

#[async_trait]
impl Actor for GenEventBehavior {
    async fn handle_message(
        &mut self,
        ctx: &crate::ActorContext,
        msg: Message,
    ) -> Result<(), BehaviorError> {
        for handler in &mut self.handlers {
            handler.handle_event(ctx, msg.clone()).await?;
        }
        Ok(())
    }

    fn behavior_type(&self) -> BehaviorType {
        BehaviorType::GenEvent
    }
}
