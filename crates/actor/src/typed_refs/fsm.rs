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

//! Typed reference to a state machine actor.

use serde::{de::DeserializeOwned, Serialize};
use std::time::Duration;

use super::errors::FsmError;
use super::timeouts::DEFAULT_FSM_TIMEOUT;
use crate::{ActorRef, Message, RequestContext};

/// High-level FSM actor handle with typed transition/query methods.
///
/// Provides a clean API for state machine operations. Eliminates manual
/// Message construction for FSM events and queries.
///
/// ## Design Philosophy
/// - **Typed transitions**: `fsm.transition("event", &data)` instead of manual Message
/// - **State queries**: `fsm.query_state()` for reading FSM state
/// - **Per-operation timeouts**: Each method has sensible defaults
///
/// ## Example
/// ```ignore
/// use plexspaces_actor::FsmRef;
///
/// // Create from ActorRef
/// let fsm = FsmRef::new(actor_ref);
///
/// // Send transition events
/// fsm.transition("submit", &order_data).await?;
/// fsm.transition("pay", &payment_info).await?;
///
/// // Query current state
/// let state: OrderState = fsm.query_state().await?;
/// ```
pub struct FsmRef {
    inner: ActorRef,
}

impl FsmRef {
    /// Create a new FsmRef from an ActorRef.
    pub fn new(actor_ref: ActorRef) -> Self {
        Self { inner: actor_ref }
    }

    /// Get the FSM actor ID.
    pub fn id(&self) -> &str {
        self.inner.id()
    }

    /// Get the underlying ActorRef for advanced use cases.
    pub fn actor_ref(&self) -> &ActorRef {
        &self.inner
    }

    /// Send a transition event to the FSM (fire-and-forget).
    ///
    /// The FSM will process the event and transition to a new state
    /// based on its transition function.
    ///
    /// ## Example
    /// ```ignore
    /// fsm.transition("submit", &SubmitOrder { items: vec![...] }).await?;
    /// ```
    pub async fn transition<T: Serialize>(
        &self,
        ctx: &RequestContext,
        event: &str,
        data: &T,
    ) -> Result<(), FsmError> {
        let msg = Message {
            id: ulid::Ulid::new().to_string(),
            receiver_id: self.inner.id().to_string(),
            message_type: format!("fsm_event:{}", event),
            payload: serde_json::to_vec(data)
                .map_err(|e| FsmError::Serialization(e.to_string()))?,
            ..Default::default()
        };

        self.inner
            .tell(ctx, msg)
            .await
            .map_err(|e| FsmError::Transition(e.to_string()))
    }

    /// Send a transition event and wait for acknowledgment.
    ///
    /// Unlike `transition()`, this waits for the FSM to process the event.
    /// Returns the new state after the transition.
    ///
    /// ## Example
    /// ```ignore
    /// let new_state: OrderState = fsm.transition_and_wait("submit", &order).await?;
    /// ```
    pub async fn transition_and_wait<T, S>(
        &self,
        ctx: &RequestContext,
        event: &str,
        data: &T,
    ) -> Result<S, FsmError>
    where
        T: Serialize,
        S: DeserializeOwned,
    {
        self.transition_and_wait_with_timeout(ctx, event, data, DEFAULT_FSM_TIMEOUT)
            .await
    }

    /// Send a transition event and wait with custom timeout.
    pub async fn transition_and_wait_with_timeout<T, S>(
        &self,
        ctx: &RequestContext,
        event: &str,
        data: &T,
        timeout: Duration,
    ) -> Result<S, FsmError>
    where
        T: Serialize,
        S: DeserializeOwned,
    {
        let msg = Message {
            id: ulid::Ulid::new().to_string(),
            receiver_id: self.inner.id().to_string(),
            message_type: format!("fsm_event:{}", event),
            payload: serde_json::to_vec(data)
                .map_err(|e| FsmError::Serialization(e.to_string()))?,
            ..Default::default()
        };

        let response = self
            .inner
            .ask(ctx, msg, timeout)
            .await
            .map_err(|e| FsmError::Transition(e.to_string()))?;

        serde_json::from_slice(&response.payload)
            .map_err(|e| FsmError::Serialization(format!("Failed to deserialize state: {}", e)))
    }

    /// Query the current FSM state.
    ///
    /// ## Example
    /// ```ignore
    /// let state: OrderState = fsm.query_state().await?;
    /// ```
    pub async fn query_state<S: DeserializeOwned>(
        &self,
        ctx: &RequestContext,
    ) -> Result<S, FsmError> {
        self.query_state_with_timeout(ctx, DEFAULT_FSM_TIMEOUT)
            .await
    }

    /// Query the current FSM state with custom timeout.
    pub async fn query_state_with_timeout<S: DeserializeOwned>(
        &self,
        ctx: &RequestContext,
        timeout: Duration,
    ) -> Result<S, FsmError> {
        let msg = Message {
            id: ulid::Ulid::new().to_string(),
            receiver_id: self.inner.id().to_string(),
            message_type: "fsm_query:state".to_string(),
            payload: vec![],
            ..Default::default()
        };

        let response = self
            .inner
            .ask(ctx, msg, timeout)
            .await
            .map_err(|e| FsmError::Query(e.to_string()))?;

        serde_json::from_slice(&response.payload)
            .map_err(|e| FsmError::Serialization(format!("Failed to deserialize state: {}", e)))
    }

    /// Query FSM with a named query.
    ///
    /// ## Example
    /// ```ignore
    /// let history: Vec<StateChange> = fsm.query("history").await?;
    /// ```
    pub async fn query<O: DeserializeOwned>(
        &self,
        ctx: &RequestContext,
        name: &str,
    ) -> Result<O, FsmError> {
        self.query_with_timeout(ctx, name, DEFAULT_FSM_TIMEOUT)
            .await
    }

    /// Query FSM with custom timeout.
    pub async fn query_with_timeout<O: DeserializeOwned>(
        &self,
        ctx: &RequestContext,
        name: &str,
        timeout: Duration,
    ) -> Result<O, FsmError> {
        let msg = Message {
            id: ulid::Ulid::new().to_string(),
            receiver_id: self.inner.id().to_string(),
            message_type: format!("fsm_query:{}", name),
            payload: vec![],
            ..Default::default()
        };

        let response = self
            .inner
            .ask(ctx, msg, timeout)
            .await
            .map_err(|e| FsmError::Query(e.to_string()))?;

        serde_json::from_slice(&response.payload)
            .map_err(|e| FsmError::Serialization(format!("Failed to deserialize response: {}", e)))
    }
}
