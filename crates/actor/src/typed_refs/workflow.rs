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

/// High-level workflow handle with typed signal/query methods.
///
/// Inspired by Temporal's WorkflowHandle and Cloudflare's Durable Object stubs.
/// Eliminates manual Message construction and message_type strings.
///
/// ## Design Philosophy (Temporal-inspired)
/// - **Workflow lifetime**: Workflows can run for days, months, or years
/// - **Operation timeouts**: Per-call timeouts with sensible defaults
/// - **No global timeout**: The handle itself has no timeout - only operations do
///
/// ## Key Features
/// - **Typed API**: Generic methods for run/signal/query with automatic serialization
/// - **Clean Syntax**: `workflow.signal("approve", &data)` instead of manual Message construction
/// - **Per-operation timeouts**: Each method has a `*_with_timeout` variant for custom timeouts
///
/// ## Example
/// ```ignore
/// use plexspaces_actor::WorkflowRef;
///
/// // Create workflow ref from ActorRef
/// let workflow = WorkflowRef::new(actor_ref);
///
/// // Start workflow with typed input (uses DEFAULT_RUN_TIMEOUT)
/// let result: ApprovalResult = workflow.run(&approval_request).await?;
///
/// // Send typed signal (fire-and-forget, no timeout)
/// workflow.signal("approve", &ApprovePayload { approver_id: "alice".into() }).await?;
///
/// // Query workflow state (uses DEFAULT_OPERATION_TIMEOUT)
/// let status: WorkflowStatus = workflow.query("status").await?;
/// ```
pub struct WorkflowRef {
    inner: ActorRef,
}

impl WorkflowRef {
    /// Create a new WorkflowRef from an ActorRef.
    ///
    /// ## Note
    /// The WorkflowRef has no global timeout. Instead, each operation
    /// (run, query, signal_and_wait) has its own timeout with sensible defaults.
    /// Use `*_with_timeout` variants for custom timeouts.
    pub fn new(actor_ref: ActorRef) -> Self {
        Self { inner: actor_ref }
    }

    /// Get the workflow ID.
    pub fn id(&self) -> &str {
        self.inner.id()
    }

    /// Get the underlying ActorRef for advanced use cases.
    pub fn actor_ref(&self) -> &ActorRef {
        &self.inner
    }

    /// Run the workflow with typed input and output.
    ///
    /// Uses `DEFAULT_RUN_TIMEOUT` (5 minutes). For longer workflows,
    /// use `run_with_timeout()`.
    ///
    /// This is the main entry point - equivalent to Temporal's workflow execution.
    /// The workflow's `run()` method will be invoked.
    ///
    /// ## Example
    /// ```ignore
    /// let result: ApprovalResult = workflow.run(&ApprovalRequest {
    ///     document_id: "doc-123".into(),
    ///     approvers: vec!["alice", "bob"],
    /// }).await?;
    /// ```
    pub async fn run<I, O>(&self, ctx: &RequestContext, input: &I) -> Result<O, WorkflowRefError>
    where
        I: Serialize,
        O: DeserializeOwned,
    {
        self.run_with_timeout(ctx, input, DEFAULT_RUN_TIMEOUT).await
    }

    /// Run the workflow with a custom timeout.
    ///
    /// Use this for long-running workflows that may take hours or days.
    ///
    /// ## Example
    /// ```ignore
    /// let result: BatchResult = workflow.run_with_timeout(
    ///     &BatchRequest { items: large_dataset },
    ///     Duration::from_secs(3600), // 1 hour timeout
    /// ).await?;
    /// ```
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

    /// Send a signal to the workflow (fire-and-forget).
    ///
    /// Signals modify workflow state but don't return a value.
    /// This is a fire-and-forget operation with no timeout.
    ///
    /// Equivalent to Temporal's `workflowHandle.signal()`.
    ///
    /// ## Example
    /// ```ignore
    /// workflow.signal("approve", &ApprovePayload {
    ///     approver_id: "alice".into(),
    ///     comment: Some("Looks good!".into()),
    /// }).await?;
    /// ```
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

    /// Query the workflow state (read-only).
    ///
    /// Uses `DEFAULT_OPERATION_TIMEOUT` (30 seconds). For slow queries,
    /// use `query_with_timeout()`.
    ///
    /// Queries don't modify state and return a typed result.
    /// Equivalent to Temporal's `workflowHandle.query()`.
    ///
    /// ## Example
    /// ```ignore
    /// let status: WorkflowStatus = workflow.query("status").await?;
    /// ```
    pub async fn query<O: DeserializeOwned>(
        &self,
        ctx: &RequestContext,
        name: &str,
    ) -> Result<O, WorkflowRefError> {
        self.query_with_params_and_timeout(ctx, name, &(), DEFAULT_OPERATION_TIMEOUT)
            .await
    }

    /// Query the workflow state with a custom timeout.
    pub async fn query_with_timeout<O: DeserializeOwned>(
        &self,
        ctx: &RequestContext,
        name: &str,
        timeout: Duration,
    ) -> Result<O, WorkflowRefError> {
        self.query_with_params_and_timeout(ctx, name, &(), timeout)
            .await
    }

    /// Query the workflow state with parameters and custom timeout.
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

    /// Signal and wait for acknowledgment.
    ///
    /// Uses `DEFAULT_OPERATION_TIMEOUT` (30 seconds).
    /// Unlike `signal()`, this waits for the signal to be processed.
    pub async fn signal_and_wait<T: Serialize>(
        &self,
        ctx: &RequestContext,
        name: &str,
        data: &T,
    ) -> Result<(), WorkflowRefError> {
        self.signal_and_wait_with_timeout(ctx, name, data, DEFAULT_OPERATION_TIMEOUT)
            .await
    }

    /// Signal and wait for acknowledgment with custom timeout.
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

        // Use ask instead of tell to wait for processing
        self.inner
            .ask(ctx, msg, timeout)
            .await
            .map_err(|e| WorkflowRefError::Execution(e.to_string()))?;

        Ok(())
    }
}
