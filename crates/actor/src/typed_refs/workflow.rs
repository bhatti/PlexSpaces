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

//! Typed reference to a workflow actor.

use serde::{de::DeserializeOwned, Serialize};
use std::time::Duration;

use super::errors::WorkflowRefError;
use super::timeouts::{DEFAULT_OPERATION_TIMEOUT, DEFAULT_RUN_TIMEOUT};
use crate::{ActorRef, Message, RequestContext};

/// Typed handle for a durable workflow actor, modelled on Temporal's workflow handle.
/// `run` starts it (`workflow_run`), `signal` changes its state (`workflow_signal:<name>`) and
/// `query` reads it (`workflow_query:<name>`). The handle has no timeout of its own: only each
/// call does, so a workflow may outlive any single call.
///
/// ```ignore
/// let workflow = WorkflowRef::new(actor_ref);
/// let result: ApprovalResult = workflow.run(&ctx, &approval_request).await?;
/// workflow.signal(&ctx, "approve", &ApprovePayload { approver_id: "alice".into() }).await?;
/// let status: WorkflowStatus = workflow.query(&ctx, "status").await?;
/// ```
pub struct WorkflowRef {
    inner: ActorRef,
}

impl WorkflowRef {
    /// Wraps `actor_ref`.
    pub fn new(actor_ref: ActorRef) -> Self {
        Self { inner: actor_ref }
    }

    /// The workflow's id.
    pub fn id(&self) -> &str {
        self.inner.id()
    }

    /// The underlying `ActorRef`.
    pub fn actor_ref(&self) -> &ActorRef {
        &self.inner
    }

    /// Starts the workflow with `input` and waits for its result, using `DEFAULT_RUN_TIMEOUT`.
    pub async fn run<I, O>(&self, ctx: &RequestContext, input: &I) -> Result<O, WorkflowRefError>
    where
        I: Serialize,
        O: DeserializeOwned,
    {
        self.run_with_timeout(ctx, input, DEFAULT_RUN_TIMEOUT).await
    }

    /// Like [`run`](Self::run) with a custom timeout, for workflows that take longer.
    pub async fn run_with_timeout<I, O>(
        &self,
        ctx: &RequestContext,
        input: &I,
        timeout: Duration,
    ) -> Result<O, WorkflowRefError>
    where
        I: Serialize,
        O: DeserializeOwned,
    {
        let msg = Message {
            id: ulid::Ulid::new().to_string(),
            receiver_id: self.inner.id().to_string(),
            message_type: "workflow_run".to_string(),
            payload: serde_json::to_vec(input)
                .map_err(|e| WorkflowRefError::Serialization(e.to_string()))?,
            ..Default::default()
        };

        let response = self
            .inner
            .ask(ctx, msg, timeout)
            .await
            .map_err(|e| WorkflowRefError::Execution(e.to_string()))?;

        serde_json::from_slice(&response.payload).map_err(|e| {
            WorkflowRefError::Serialization(format!("Failed to deserialize response: {}", e))
        })
    }

    /// Sends a signal (an input that can change workflow state) without waiting.
    pub async fn signal<T: Serialize>(
        &self,
        ctx: &RequestContext,
        name: &str,
        data: &T,
    ) -> Result<(), WorkflowRefError> {
        let msg = Message {
            id: ulid::Ulid::new().to_string(),
            receiver_id: self.inner.id().to_string(),
            message_type: format!("workflow_signal:{}", name),
            payload: serde_json::to_vec(data)
                .map_err(|e| WorkflowRefError::Serialization(e.to_string()))?,
            ..Default::default()
        };

        self.inner
            .tell(ctx, msg)
            .await
            .map_err(|e| WorkflowRefError::Execution(e.to_string()))
    }

    /// Reads workflow state without changing it, using `DEFAULT_OPERATION_TIMEOUT`.
    pub async fn query<O: DeserializeOwned>(
        &self,
        ctx: &RequestContext,
        name: &str,
    ) -> Result<O, WorkflowRefError> {
        self.query_with_params_and_timeout(ctx, name, &(), DEFAULT_OPERATION_TIMEOUT)
            .await
    }

    /// Like [`query`](Self::query) with a custom timeout.
    pub async fn query_with_timeout<O: DeserializeOwned>(
        &self,
        ctx: &RequestContext,
        name: &str,
        timeout: Duration,
    ) -> Result<O, WorkflowRefError> {
        self.query_with_params_and_timeout(ctx, name, &(), timeout)
            .await
    }

    /// Query with JSON `params` and a custom timeout.
    pub async fn query_with_params_and_timeout<I, O>(
        &self,
        ctx: &RequestContext,
        name: &str,
        params: &I,
        timeout: Duration,
    ) -> Result<O, WorkflowRefError>
    where
        I: Serialize,
        O: DeserializeOwned,
    {
        let msg = Message {
            id: ulid::Ulid::new().to_string(),
            receiver_id: self.inner.id().to_string(),
            message_type: format!("workflow_query:{}", name),
            payload: serde_json::to_vec(params)
                .map_err(|e| WorkflowRefError::Serialization(e.to_string()))?,
            ..Default::default()
        };

        let response = self
            .inner
            .ask(ctx, msg, timeout)
            .await
            .map_err(|e| WorkflowRefError::Execution(e.to_string()))?;

        serde_json::from_slice(&response.payload).map_err(|e| {
            WorkflowRefError::Serialization(format!("Failed to deserialize response: {}", e))
        })
    }

    /// Like [`signal`](Self::signal) but waits for the workflow to reply, using
    /// `DEFAULT_OPERATION_TIMEOUT`.
    pub async fn signal_and_wait<T: Serialize>(
        &self,
        ctx: &RequestContext,
        name: &str,
        data: &T,
    ) -> Result<(), WorkflowRefError> {
        self.signal_and_wait_with_timeout(ctx, name, data, DEFAULT_OPERATION_TIMEOUT)
            .await
    }

    /// Like [`signal_and_wait`](Self::signal_and_wait) with a custom timeout.
    pub async fn signal_and_wait_with_timeout<T: Serialize>(
        &self,
        ctx: &RequestContext,
        name: &str,
        data: &T,
        timeout: Duration,
    ) -> Result<(), WorkflowRefError> {
        let msg = Message {
            id: ulid::Ulid::new().to_string(),
            receiver_id: self.inner.id().to_string(),
            message_type: format!("workflow_signal:{}", name),
            payload: serde_json::to_vec(data)
                .map_err(|e| WorkflowRefError::Serialization(e.to_string()))?,
            ..Default::default()
        };

        self.inner
            .ask(ctx, msg, timeout)
            .await
            .map_err(|e| WorkflowRefError::Execution(e.to_string()))?;

        Ok(())
    }
}
