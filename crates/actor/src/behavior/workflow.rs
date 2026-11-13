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

//! Workflow: durable run/signal/query behavior.

use async_trait::async_trait;
use plexspaces_proto::common::v1::Message;

use super::message_type::{MessageType, MessageTypeExt};
use crate::{Actor, BehaviorError, RequestContextExt};

/// Workflow behavior trait (Restate-inspired)
///
/// ## Design Philosophy
/// This trait extends ActorBehavior for durable workflow patterns inspired by:
/// - **Restate**: run/signal/query handlers for workflows
/// - **Temporal**: Workflow execution with signals and queries
/// - **Cloudflare Durable Objects**: Durable state with fetch pattern
///
/// ## Handler Types
/// - `run`: Main workflow execution (exclusive, one at a time)
/// - `signal`: External events that modify workflow state
/// - `query`: Read-only queries (can be concurrent)
///
/// ## Proto-First Design
/// This trait implements the contract defined in proto/plexspaces/v1/behaviors.proto:
/// ```protobuf
/// service WorkflowService {
///   rpc Run(WorkflowRunRequest) returns (WorkflowRunResponse);
///   rpc Signal(WorkflowSignalRequest) returns (google.protobuf.Empty);
///   rpc Query(WorkflowQueryRequest) returns (WorkflowQueryResponse);
/// }
/// ```
///
/// ## Example
/// ```rust,ignore
/// struct MyWorkflow {
///     state: WorkflowState,
/// }
///
/// impl Actor for MyWorkflow {
///     async fn handle_message(&mut self, ctx: BehaviorContext) -> Result<(), BehaviorError> {
///         self.route_workflow_message(ctx).await
///     }
///
///     fn behavior_type(&self) -> BehaviorType {
///         BehaviorType::Workflow
///     }
/// }
///
/// impl Workflow for MyWorkflow {
///     async fn run(&mut self, input: Message, ctx: &BehaviorContext) -> Result<Message, BehaviorError> {
///         // Main workflow execution
///     }
///
///     async fn signal(&mut self, name: String, data: Message, ctx: &BehaviorContext) -> Result<(), BehaviorError> {
///         // Handle external signals
///     }
///
///     async fn query(&self, name: String, params: Message, ctx: &BehaviorContext) -> Result<Message, BehaviorError> {
///         // Read-only queries
///     }
/// }
/// ```
#[async_trait]
/// Workflow trait - OTP-inspired durable workflow behavior
///
/// ## Purpose
/// Trait for implementing workflow-style actors that handle durable execution patterns.
/// This is what you implement to create a Workflow actor.
///
/// ## Note
/// Previously called `WorkflowBehavior` - renamed to `Workflow` for consistency
/// with the Actor trait (removed Behavior suffix).
pub trait Workflow: Actor {
    /// Run the workflow (exclusive, one at a time)
    ///
    /// ## Semantics
    /// - Main workflow execution
    /// - Always exclusive (only one run() at a time)
    /// - Returns workflow result
    ///
    /// ## Similar To
    /// - Restate: `workflow.run()`
    /// - Temporal: Workflow execution function
    /// - Cloudflare: Durable Object main handler
    ///
    /// ## Proto Definition
    /// Workflow behavior is defined in workflow.proto (source of truth).
    /// This trait maps to workflow execution patterns (run/signal/query).
    ///
    /// ## Go-Style Signature
    /// Context is the first parameter (Go convention), followed by the message.
    async fn run(
        &mut self,
        ctx: &crate::ActorContext,
        input: Message,
    ) -> Result<Message, BehaviorError>;

    /// Handle workflow signal (modifies state)
    ///
    /// ## Semantics
    /// - External events that modify workflow state
    /// - Can be called while workflow is running
    /// - Fire-and-forget (no return value)
    ///
    /// ## Similar To
    /// - Restate: `workflow.signal()`
    /// - Temporal: Signal handlers
    /// - Event-driven state modifications
    ///
    /// ## Proto Definition
    /// Workflow behavior is defined in workflow.proto (source of truth).
    /// This maps to SignalExecution RPC in workflow.proto.
    ///
    /// ## Go-Style Signature
    /// Context is the first parameter (Go convention), followed by name and data.
    async fn signal(
        &mut self,
        ctx: &crate::ActorContext,
        name: String,
        data: Message,
    ) -> Result<(), BehaviorError>;

    /// Handle workflow query (read-only)
    ///
    /// ## Semantics
    /// - Read-only queries (does not modify state)
    /// - Can be concurrent (multiple queries at once)
    /// - Returns query result
    ///
    /// ## Similar To
    /// - Restate: `workflow.query()`
    /// - Temporal: Query handlers
    /// - Read-only state inspection
    ///
    /// ## Proto Definition
    /// Workflow behavior is defined in workflow.proto (source of truth).
    /// This maps to QueryExecution RPC in workflow.proto.
    ///
    /// ## Go-Style Signature
    /// Context is the first parameter (Go convention), followed by name and params.
    async fn query(
        &self,
        ctx: &crate::ActorContext,
        name: String,
        params: Message,
    ) -> Result<Message, BehaviorError>;

    /// Route workflow message to appropriate handler
    ///
    /// Default implementation routes based on MessageType:
    /// - `MessageType::WorkflowRun` → `run()`
    /// - `MessageType::WorkflowSignal(name)` → `signal(name, ...)`
    /// - `MessageType::WorkflowQuery(name)` → `query(name, ...)`
    /// ## Go-Style Signature
    /// Context is the first parameter (Go convention), followed by the message.
    async fn route_workflow_message(
        &mut self,
        ctx: &crate::ActorContext,
        msg: Message,
    ) -> Result<(), BehaviorError> {
        match msg.message_type() {
            MessageType::WorkflowRun => {
                let span = tracing::span!(tracing::Level::DEBUG, "workflow.run");
                let _enter = span.enter();

                let result = self.run(ctx, msg.clone()).await?;

                send_workflow_reply(ctx, &msg, result, ReplyKind::Run).await
            }
            MessageType::WorkflowSignal(name) => {
                let span =
                    tracing::span!(tracing::Level::DEBUG, "workflow.signal", signal_name = %name);
                let _enter = span.enter();

                self.signal(ctx, name.clone(), msg.clone()).await?;

                if tracing::enabled!(tracing::Level::DEBUG) {
                    tracing::debug!(signal_name = %name, "Workflow signal processed");
                }
                Ok(())
            }
            MessageType::WorkflowQuery(name) => {
                let span =
                    tracing::span!(tracing::Level::DEBUG, "workflow.query", query_name = %name);
                let _enter = span.enter();

                let result = self.query(ctx, name.clone(), msg.clone()).await?;

                send_workflow_reply(ctx, &msg, result, ReplyKind::Query(&name)).await
            }
            _ => Err(BehaviorError::UnsupportedMessage),
        }
    }
}

/// Counts a workflow reply that could not be sent; `kind` is `run` or `query`, `reason` a
/// closed cause.
fn count_reply_error(ctx: &crate::ActorContext, kind: &'static str, reason: &'static str) {
    metrics::counter!("plexspaces_actor_workflow_reply_errors_total",
        "tenant_id" => ctx.tenant_id.clone(),
        "namespace" => ctx.namespace.clone(),
        "kind" => kind,
        "reason" => reason
    )
    .increment(1);
}

/// Which handler produced a workflow reply.
pub(super) enum ReplyKind<'a> {
    Run,
    Query(&'a str),
}

impl ReplyKind<'_> {
    /// Label of the `kind` metric dimension.
    fn label(&self) -> &'static str {
        match self {
            ReplyKind::Run => "run",
            ReplyKind::Query(_) => "query",
        }
    }
}

/// The reply message for `request`, addressed back to its sender.
///
/// `ask()` sets the request's `sender_id` to the temporary sender that awaits the reply; the
/// reply is correlated to it. A query reply without a `res-`/`req-` id gets a `res-` id.
pub(super) fn build_workflow_reply(
    request: &Message,
    mut reply: Message,
    kind: &ReplyKind<'_>,
) -> Message {
    reply.correlation_id = request.correlation_id.clone();
    reply.receiver_id = request.sender_id.clone();
    reply.sender_id = request.receiver_id.clone();
    if matches!(kind, ReplyKind::Query(_))
        && (reply.id.is_empty() || (!reply.id.starts_with("res-") && !reply.id.starts_with("req-")))
    {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        reply.id = format!("res-{:x}", nanos);
    }
    reply
}

/// Sends the result of a run or query back to the caller through the actor service, which
/// routes locally or remotely. A request without a sender cannot be answered; that is counted
/// and logged, not an error.
async fn send_workflow_reply(
    ctx: &crate::ActorContext,
    request: &Message,
    result: Message,
    kind: ReplyKind<'_>,
) -> Result<(), BehaviorError> {
    let label = kind.label();
    if request.sender_id.is_empty() {
        tracing::warn!(
            reply_type = label,
            "Workflow request has no sender_id, reply not sent"
        );
        count_reply_error(ctx, label, "no_sender");
        return Ok(());
    }

    let actor_service = ctx.get_actor_service().await.ok_or_else(|| {
        BehaviorError::ProcessingError("ActorService not available in ServiceLocator".to_string())
    })?;
    let reply = build_workflow_reply(request, result, &kind);
    // tenant-source: the workflow actor's own tenant and namespace; the reply is sent as the actor.
    let reply_ctx =
        crate::RequestContext::new_without_auth(ctx.tenant_id.clone(), ctx.namespace.clone());
    let target_id = request.sender_id.as_str();
    actor_service
        .send(&reply_ctx, target_id.as_ref(), reply)
        .await
        .map_err(|e| {
            count_reply_error(ctx, label, "send_failed");
            tracing::error!(error = %e, reply_type = label, "Failed to send workflow reply");
            BehaviorError::ProcessingError(format!("Failed to send workflow {} reply: {}", label, e))
        })?;
    if tracing::enabled!(tracing::Level::DEBUG) {
        match kind {
            ReplyKind::Run => tracing::debug!(target_id = %target_id, "Workflow run reply sent"),
            ReplyKind::Query(name) => {
                tracing::debug!(target_id = %target_id, query_name = %name, "Workflow query reply sent")
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod metrics_tests {
    use super::*;
    use crate::test_metrics::{keys, series_label_keys};

    #[test]
    fn reply_errors_are_labelled_by_scope_kind_and_reason_only() {
        let context = crate::ActorContext::new(
            "node".to_string(),
            "tenant".to_string(),
            "ns".to_string(),
            std::sync::Arc::new(crate::TestServiceLocatorStub::new()),
            None,
        );
        let series = series_label_keys(|| {
            count_reply_error(&context, ReplyKind::Run.label(), "no_sender");
            count_reply_error(&context, ReplyKind::Query("status").label(), "send_failed");
        });

        assert_eq!(series.len(), 1);
        assert_eq!(
            series["plexspaces_actor_workflow_reply_errors_total"],
            [keys(&["tenant_id", "namespace", "kind", "reason"])]
        );
    }
}
