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

/// High-level GenServer actor handle with typed call/cast methods.
///
/// Provides a clean API for request-reply (call) and fire-and-forget (cast)
/// operations on GenServer actors. Eliminates manual Message construction.
///
/// ## Design Philosophy
/// - **Typed API**: Generic methods with automatic serialization
/// - **Clean Syntax**: `server.call("op", &req)` instead of manual Message
/// - **Per-operation timeouts**: Each method has sensible defaults
///
/// ## Example
/// ```ignore
/// use plexspaces_actor::GenServerRef;
///
/// // Create from ActorRef
/// let server = GenServerRef::new(actor_ref);
///
/// // Request-reply (call)
/// let result: Response = server.call("process", &request).await?;
///
/// // Fire-and-forget (cast)
/// server.cast("log", &log_data).await?;
/// ```
pub struct GenServerRef {
    inner: ActorRef,
}

impl GenServerRef {
    /// Create a new GenServerRef from an ActorRef.
    pub fn new(actor_ref: ActorRef) -> Self {
        Self { inner: actor_ref }
    }

    /// Get the actor ID.
    pub fn id(&self) -> &str {
        self.inner.id()
    }

    /// Get the underlying ActorRef for advanced use cases.
    pub fn actor_ref(&self) -> &ActorRef {
        &self.inner
    }

    /// Call the GenServer (request-reply).
    ///
    /// Sends a request and waits for a response. Uses `DEFAULT_CALL_TIMEOUT`.
    ///
    /// ## Example
    /// ```ignore
    /// let result: ExtractResult = extractor.call("extract", &document).await?;
    /// ```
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

    /// Call the GenServer with custom timeout.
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

    /// Cast to the GenServer (fire-and-forget).
    ///
    /// Sends a message without waiting for a response.
    ///
    /// ## Example
    /// ```ignore
    /// server.cast("update_config", &new_config).await?;
    /// ```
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
