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

/// Typed handle for a state machine actor. Transitions are sent as `fsm_event:<event>`
/// messages and queries as `fsm_query:<name>`; payloads are JSON.
///
/// ```ignore
/// let fsm = FsmRef::new(actor_ref);
/// fsm.transition(&ctx, "submit", &order_data).await?;
/// let state: OrderState = fsm.query_state(&ctx).await?;
/// ```
pub struct FsmRef {
    inner: ActorRef,
}

impl FsmRef {
    /// Wraps `actor_ref`.
    pub fn new(actor_ref: ActorRef) -> Self {
        Self { inner: actor_ref }
    }

    /// The FSM actor's id.
    pub fn id(&self) -> &str {
        self.inner.id()
    }

    /// The underlying `ActorRef`.
    pub fn actor_ref(&self) -> &ActorRef {
        &self.inner
    }

    /// Sends a transition event without waiting; the FSM moves to its next state when it
    /// processes the event.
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

    /// Sends a transition event, waits for the FSM to process it and returns the reply
    /// (the new state), using `DEFAULT_FSM_TIMEOUT`.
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

    /// Like [`transition_and_wait`](Self::transition_and_wait) with a custom timeout.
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

    /// Asks the FSM for its current state.
    pub async fn query_state<S: DeserializeOwned>(
        &self,
        ctx: &RequestContext,
    ) -> Result<S, FsmError> {
        self.query_state_with_timeout(ctx, DEFAULT_FSM_TIMEOUT)
            .await
    }

    /// Like [`query_state`](Self::query_state) with a custom timeout.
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

    /// Asks the FSM a named query (for example `"history"`).
    pub async fn query<O: DeserializeOwned>(
        &self,
        ctx: &RequestContext,
        name: &str,
    ) -> Result<O, FsmError> {
        self.query_with_timeout(ctx, name, DEFAULT_FSM_TIMEOUT)
            .await
    }

    /// Like [`query`](Self::query) with a custom timeout.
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
