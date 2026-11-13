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

//! Typed reference to a GenEvent actor.

use serde::Serialize;

use super::errors::EventError;
use crate::{ActorRef, Message, RequestContext};

/// High-level GenEvent actor handle for fire-and-forget event emission.
///
/// Provides a clean API for sending events to GenEvent actors without
/// manual Message construction.
///
/// ## Design Philosophy
/// - **Fire-and-forget**: Events are processed asynchronously
/// - **Typed API**: Automatic serialization of event data
/// - **No timeouts**: Events are sent to mailbox and return immediately
///
/// ## Example
/// ```ignore
/// use plexspaces_actor::EventRef;
///
/// // Create from ActorRef
/// let logger = EventRef::new(actor_ref);
///
/// // Emit events (fire-and-forget)
/// logger.emit("user_login", &LoginEvent { user_id: "alice".into() }).await?;
/// logger.emit("document_created", &DocEvent { doc_id: "doc-123".into() }).await?;
/// ```
pub struct EventRef {
    inner: ActorRef,
}

impl EventRef {
    /// Create a new EventRef from an ActorRef.
    pub fn new(actor_ref: ActorRef) -> Self {
        Self { inner: actor_ref }
    }

    /// Get the event actor ID.
    pub fn id(&self) -> &str {
        self.inner.id()
    }

    /// Get the underlying ActorRef for advanced use cases.
    pub fn actor_ref(&self) -> &ActorRef {
        &self.inner
    }

    /// Emit an event (fire-and-forget).
    ///
    /// Events are processed asynchronously - this method returns immediately
    /// after sending the event to the actor's mailbox.
    ///
    /// ## Example
    /// ```ignore
    /// logger.emit("user_login", &LoginEvent { user_id: "alice".into() }).await?;
    /// ```
    pub async fn emit<T: Serialize>(
        &self,
        ctx: &RequestContext,
        event_type: &str,
        data: &T,
    ) -> Result<(), EventError> {
        let msg = Message {
            id: ulid::Ulid::new().to_string(),
            receiver_id: self.inner.id().to_string(),
            message_type: event_type.to_string(),
            payload: serde_json::to_vec(data)
                .map_err(|e| EventError::Serialization(e.to_string()))?,
            ..Default::default()
        };

        self.inner
            .tell(ctx, msg)
            .await
            .map_err(|e| EventError::Emit(e.to_string()))
    }
}
