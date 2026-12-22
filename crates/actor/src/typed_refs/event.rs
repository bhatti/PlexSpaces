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

/// Typed handle for emitting events to a GenEvent actor. Fire-and-forget: no reply, no timeout.
pub struct EventRef {
    inner: ActorRef,
}

impl EventRef {
    /// Wraps `actor_ref`.
    pub fn new(actor_ref: ActorRef) -> Self {
        Self { inner: actor_ref }
    }

    /// The event actor's id.
    pub fn id(&self) -> &str {
        self.inner.id()
    }

    /// The underlying `ActorRef`.
    pub fn actor_ref(&self) -> &ActorRef {
        &self.inner
    }

    /// Sends `data` as JSON with `message_type = event_type`; returns once it is queued.
    ///
    /// ```ignore
    /// logger.emit(&ctx, "user_login", &LoginEvent { user_id: "alice".into() }).await?;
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
