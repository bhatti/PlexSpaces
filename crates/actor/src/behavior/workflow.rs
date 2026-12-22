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

/// Durable-workflow behavior with three entry points: `run`, `signal` and `query`.
///
/// `run` is the main body, `signal` delivers an outside event that may change state, and
/// `query` reads state without changing it. The actor handles one message at a time, so these
/// never overlap. The trait only routes messages; to survive crashes, attach a durability
/// facet (see `docs/detailed-design.md`). Implement [`Actor::handle_message`] to call
/// [`Self::route_workflow_message`].
///
/// # Examples
/// ```rust,no_run
/// use async_trait::async_trait;
/// use plexspaces_actor::{Actor, ActorContext, BehaviorError, BehaviorType, Workflow};
/// use plexspaces_proto::common::v1::Message;
///
/// struct Approval;
///
/// #[async_trait]
/// impl Actor for Approval {
///     async fn handle_message(&mut self, ctx: &ActorContext, msg: Message) -> Result<(), BehaviorError> {
///         self.route_workflow_message(ctx, msg).await
///     }
///     fn behavior_type(&self) -> BehaviorType {
///         BehaviorType::Workflow
///     }
/// }
///
/// #[async_trait]
/// impl Workflow for Approval {
///     async fn run(&mut self, _ctx: &ActorContext, input: Message) -> Result<Message, BehaviorError> {
///         Ok(input)
///     }
///     async fn signal(&mut self, _ctx: &ActorContext, _name: String, _data: Message) -> Result<(), BehaviorError> {
///         Ok(())
///     }
///     async fn query(&self, _ctx: &ActorContext, _name: String, params: Message) -> Result<Message, BehaviorError> {
///         Ok(params)
///     }
/// }
/// ```
#[async_trait]
pub trait Workflow: Actor {
    /// Main workflow body; the returned message is sent back to the caller.
    async fn run(
        &mut self,
        ctx: &crate::ActorContext,
        input: Message,
    ) -> Result<Message, BehaviorError>;

    /// Handles an outside event named `name`; may change state. No reply is sent.
    async fn signal(
        &mut self,
        ctx: &crate::ActorContext,
        name: String,
        data: Message,
    ) -> Result<(), BehaviorError>;

    /// Answers a read-only question named `name`; takes `&self` so it cannot change state.
    async fn query(
        &self,
        ctx: &crate::ActorContext,
        name: String,
        params: Message,
    ) -> Result<Message, BehaviorError>;

    /// Routes by message type: `workflow_run` to `run`, `workflow_signal:<name>` to `signal`,
    /// `workflow_query:<name>` to `query`. Anything else is `UnsupportedMessage`. Run and query
    /// results are sent back to the message's sender.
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
            BehaviorError::ProcessingError(format!(
                "Failed to send workflow {} reply: {}",
                label, e
            ))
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
