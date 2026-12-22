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

//! Typed reference to a GenServer actor.

use serde::{de::DeserializeOwned, Serialize};
use std::time::Duration;

use super::errors::GenServerError;
use super::timeouts::DEFAULT_CALL_TIMEOUT;
use crate::{ActorRef, Message, RequestContext};

/// Typed handle for a GenServer actor: `call` waits for a reply, `cast` does not.
/// `message_type` is the operation name; payloads are JSON.
///
/// ```ignore
/// let server = GenServerRef::new(actor_ref);
/// let result: Response = server.call(&ctx, "process", &request).await?;
/// server.cast(&ctx, "log", &log_data).await?;
/// ```
pub struct GenServerRef {
    inner: ActorRef,
}

impl GenServerRef {
    /// Wraps `actor_ref`.
    pub fn new(actor_ref: ActorRef) -> Self {
        Self { inner: actor_ref }
    }

    /// The actor's id.
    pub fn id(&self) -> &str {
        self.inner.id()
    }

    /// The underlying `ActorRef`.
    pub fn actor_ref(&self) -> &ActorRef {
        &self.inner
    }

    /// Sends `request` and waits for the reply, using `DEFAULT_CALL_TIMEOUT`.
    pub async fn call<I, O>(
        &self,
        ctx: &RequestContext,
        operation: &str,
        request: &I,
    ) -> Result<O, GenServerError>
    where
        I: Serialize,
        O: DeserializeOwned,
    {
        self.call_with_timeout(ctx, operation, request, DEFAULT_CALL_TIMEOUT)
            .await
    }

    /// Like [`call`](Self::call) with a custom timeout.
    pub async fn call_with_timeout<I, O>(
        &self,
        ctx: &RequestContext,
        operation: &str,
        request: &I,
        timeout: Duration,
    ) -> Result<O, GenServerError>
    where
        I: Serialize,
        O: DeserializeOwned,
    {
        let msg = Message {
            id: ulid::Ulid::new().to_string(),
            receiver_id: self.inner.id().to_string(),
            message_type: operation.to_string(),
            payload: serde_json::to_vec(request)
                .map_err(|e| GenServerError::Serialization(e.to_string()))?,
            ..Default::default()
        };

        let response = self
            .inner
            .ask(ctx, msg, timeout)
            .await
            .map_err(|e| GenServerError::Call(e.to_string()))?;

        serde_json::from_slice(&response.payload).map_err(|e| {
            GenServerError::Serialization(format!("Failed to deserialize response: {}", e))
        })
    }

    /// Sends `data` without waiting for a reply.
    pub async fn cast<T: Serialize>(
        &self,
        ctx: &RequestContext,
        operation: &str,
        data: &T,
    ) -> Result<(), GenServerError> {
        let msg = Message {
            id: ulid::Ulid::new().to_string(),
            receiver_id: self.inner.id().to_string(),
            message_type: operation.to_string(),
            payload: serde_json::to_vec(data)
                .map_err(|e| GenServerError::Serialization(e.to_string()))?,
            ..Default::default()
        };

        self.inner
            .tell(ctx, msg)
            .await
            .map_err(|e| GenServerError::Cast(e.to_string()))
    }
}
