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

//! The per-message pipeline of the message loop.
//!
//! Order of steps for one message:
//! 1. begin: received metric, activity timestamp;
//! 2. barrier asks are answered by the runtime and skip everything below;
//! 3. facets run their before-method hooks and may short-circuit, reject or replace the payload;
//! 4. the behavior handles the message;
//! 5. facets run their after-method hook (success) or error hook (failure);
//! 6. the outcome and latency are recorded.
//!
//! No tracing span is created per message: a span guard that outlives the message and is
//! cloned during actor termination panics with "tried to clone a span that already closed".
//! Distributed tracing belongs at a higher level; this path logs events only.

use std::time::Instant;

use plexspaces_facet::{BeforeInterceptOutcome, FacetContainer, FacetError, FacetRejection};
use plexspaces_proto::common::v1::Message;

use super::message_loop::MessageLoop;
use super::metrics::{error_kind, MessageSlot};
use crate::{ActorContext, ActorError, ActorId, BehaviorError, BehaviorType};

/// Failure reason facets see when a facet short-circuited the message and the handler never ran.
const SHORT_CIRCUITED_REASON: &str = "short-circuited by a facet before the handler";

/// Message type of the reply that tells an asker its request failed (the GenServer error reply).
const ERROR_REPLY_TYPE: &str = "error_reply";

/// What the before-method facet hooks decided for a message.
enum Dispatch {
    /// A facet answered the message with this payload; the handler must not run.
    ShortCircuit(Vec<u8>),
    /// A facet refused the message; the handler must not run.
    Reject {
        facet: String,
        rejection: FacetRejection,
    },
    /// Deliver to the handler, with the payload a facet substituted, if any.
    Call { replacement: Option<Vec<u8>> },
}

/// Result of the before-method hooks.
struct Interception {
    dispatch: Dispatch,
    /// Whether any facet was attached when the hooks ran. Without facets the after and error
    /// hooks are no-ops, so they are skipped.
    facets_attached: bool,
}

/// A message that failed, with what the message loop needs to decide how to continue.
pub(super) struct MessageFailure {
    /// Why processing failed.
    pub(super) error: ActorError,
    /// Whether the runtime instance behind the behavior can no longer run, so the actor must end
    /// and be restarted instead of receiving more messages.
    pub(super) poisons_instance: bool,
}

impl MessageFailure {
    /// A failure after which the actor keeps running.
    fn recoverable(error: ActorError) -> Self {
        Self {
            error,
            poisons_instance: false,
        }
    }
}

/// Behavior kind as shown in logs (OTP naming; WASM actors report the kind from their spec).
pub(super) fn behavior_kind_label(kind: &BehaviorType) -> &str {
    match kind {
        BehaviorType::GenServer => "GenServer",
        BehaviorType::GenEvent => "EventHandler",
        BehaviorType::GenStateMachine => "GenStateMachine",
        BehaviorType::Workflow => "Workflow",
        BehaviorType::Custom(name) => name,
    }
}

/// Counts and logs a facet error raised after the handler ran. It cannot change the handler's
/// outcome, but a failing journal write must be visible to operators.
pub(super) fn report_after_method_error(
    actor_id: &ActorId,
    context: &ActorContext,
    method: &str,
    phase: &'static str,
    error: &FacetError,
) {
    metrics::counter!("plexspaces_actor_after_method_errors_total",
        "tenant_id" => context.tenant_id.clone(),
        "namespace" => context.namespace.clone(),
        "phase" => phase
    )
    .increment(1);
    tracing::warn!(
        actor_id = %actor_id,
        tenant_id = %context.tenant_id,
        namespace = %context.namespace,
        method,
        phase,
        error = %error,
        "Facet error after the handler ran"
    );
}

impl MessageLoop {
    /// Processes one message through facets and behavior.
    ///
    /// The caller still needs the message to settle it with the mailbox, which reads its id,
    /// idempotency key, delivery count and type only, so the payload and the sender, receiver
    /// and correlation ids are moved into the handler instead of copied (a batch is the bulk of
    /// a message). The caller must not read them afterwards.
    pub(super) async fn process_message(
        &mut self,
        message: &mut Message,
    ) -> Result<(), MessageFailure> {
        let started = self.metrics.start_clock();
        let slot = self.begin_message(message);

        if crate::parallel::is_barrier_ask(message) {
            return Box::pin(self.acknowledge_barrier(message, slot, started)).await;
        }
        let interception = match self.intercept_before(message).await {
            Ok(interception) => interception,
            Err(error) => {
                // Received must equal processed ok plus error, so a rejected message counts too.
                self.metrics.record_err(slot);
                return Err(MessageFailure::recoverable(error));
            }
        };
        // The reply paths are boxed: they run rarely, and inline they would enlarge the future of
        // every idle actor's message loop, which stays allocated for the actor's whole life.
        match interception.dispatch {
            Dispatch::ShortCircuit(reply) => {
                Box::pin(self.finish_short_circuited(message, reply, slot, started)).await
            }
            Dispatch::Reject { facet, rejection } => {
                Box::pin(self.finish_rejected(message, &facet, &rejection, slot)).await
            }
            Dispatch::Call { replacement } => {
                self.dispatch_to_behavior(
                    message,
                    replacement,
                    interception.facets_attached,
                    slot,
                    started,
                )
                .await
            }
        }
    }

    /// Step 1: counts the message received and stamps the activity time. The receiver id was
    /// normalised when the actor was spawned, so it is not re-checked per message.
    fn begin_message(&mut self, message: &Message) -> MessageSlot {
        if tracing::enabled!(tracing::Level::TRACE) {
            tracing::trace!(
                actor_id = %self.actor_id,
                message_id = %message.id,
                message_type = %message.message_type,
                sender_id = %message.sender_id,
                receiver_id = %message.receiver_id,
                correlation_id = %message.correlation_id,
                "Processing message"
            );
        }
        let slot = self.metrics.slot(&message.message_type);
        self.metrics.count_received(slot);
        self.diagnostics.touch();
        slot
    }

    /// Step 2: answers a barrier round.
    ///
    /// Messages are processed in mailbox order, so reaching this point proves every earlier
    /// message was handled. Only asks (with a correlation id and a sender) are acked; a cast
    /// that merely carries the header is handled like any message. Barrier messages bypass facet
    /// interception and journaling: they are control-plane markers, not state transitions.
    async fn acknowledge_barrier(
        &mut self,
        message: &Message,
        slot: MessageSlot,
        started: Option<Instant>,
    ) -> Result<(), MessageFailure> {
        let ack = crate::parallel::barrier_ack(self.actor_id.as_str(), message);
        let result = self
            .context
            .send_reply(
                Some(&message.correlation_id),
                &message.sender_id,
                ActorId::clone(&self.actor_id),
                ack,
            )
            .await
            .map_err(|e| ActorError::BehaviorError(format!("barrier ack failed: {e}")));
        match &result {
            Ok(()) => self.metrics.record_ok(slot, started),
            Err(_) => self.metrics.record_err(slot),
        }
        result.map_err(MessageFailure::recoverable)
    }

    /// Step 3: runs the before-method hooks of all facets.
    ///
    /// The facets read lock is released before any reply is sent: a reply may need
    /// `facets.write()` on this actor (for example registry discovery), which would deadlock.
    async fn intercept_before(&self, message: &Message) -> Result<Interception, ActorError> {
        let facets = self.facets.read().await;
        let facet_count = facets.get_facet_count();
        if facet_count == 0 {
            return Ok(Interception {
                dispatch: Dispatch::Call { replacement: None },
                facets_attached: false,
            });
        }
        if tracing::enabled!(tracing::Level::TRACE) {
            tracing::trace!(actor_id = %self.actor_id, method = %message.message_type, facet_count, "Running before-method facets");
        }
        let outcome = facets
            .intercept_before(&message.message_type, &message.payload, &message.headers)
            .await;
        let dispatch = match outcome {
            Ok(BeforeInterceptOutcome::ShortCircuit(reply)) => Dispatch::ShortCircuit(reply),
            Ok(BeforeInterceptOutcome::Reject { facet, rejection }) => {
                Dispatch::Reject { facet, rejection }
            }
            Ok(BeforeInterceptOutcome::CallActor) => Dispatch::Call { replacement: None },
            Ok(BeforeInterceptOutcome::CallActorWithArgs(args)) => Dispatch::Call {
                replacement: Some(args),
            },
            Err(error) => {
                self.close_after_before_failure(&facets, message, &error)
                    .await;
                return Err(ActorError::FacetError(error));
            }
        };
        Ok(Interception {
            dispatch,
            facets_attached: true,
        })
    }

    /// A before-hook failed. An earlier facet (durability journals `MessageReceived` there) may
    /// already have opened the message; the error path closes it so recovery does not replay a
    /// message that never ran.
    async fn close_after_before_failure(
        &self,
        facets: &FacetContainer,
        message: &Message,
        error: &FacetError,
    ) {
        self.metrics.record_intercept_error(error);
        tracing::error!(actor_id = %self.actor_id, method = %message.message_type, error = %error, "Facet interception error");
        self.close_through_error_path(facets, &message.message_type, &error.to_string())
            .await;
    }

    /// Runs the facets' error hook for `method` and reports hook failures.
    async fn close_through_error_path(&self, facets: &FacetContainer, method: &str, reason: &str) {
        for close_error in facets.intercept_error(method, reason).await {
            report_after_method_error(
                &self.actor_id,
                &self.context,
                method,
                "on_error",
                &close_error,
            );
        }
    }

    /// Step 3 outcome: a facet answered the message, so the handler does not run.
    ///
    /// The message was not processed by the actor, so it is closed through the error path, not
    /// as a success: facets that opened it (durability journals `MessageReceived` in
    /// `before_method`) must not leave it in flight, and recovery must not replay into the
    /// handler a message it never handled (for example one a schema facet rejected). Metrics
    /// still count it as processed, since the sender got an answer.
    async fn finish_short_circuited(
        &mut self,
        message: &Message,
        reply: Vec<u8>,
        slot: MessageSlot,
        started: Option<Instant>,
    ) -> Result<(), MessageFailure> {
        {
            let facets = self.facets.read().await;
            self.close_through_error_path(&facets, &message.message_type, SHORT_CIRCUITED_REASON)
                .await;
        }
        self.metrics.record_ok(slot, started);
        self.metrics.record_short_circuit(slot);
        if tracing::enabled!(tracing::Level::DEBUG) {
            tracing::debug!(actor_id = %self.actor_id, method = %message.message_type, "Message answered by a facet; handler skipped");
        }
        // Only an ask (correlation id) from a known sender can receive the facet's answer.
        if !message.correlation_id.is_empty() && !message.sender_id.is_empty() {
            self.send_facet_reply(message, reply).await;
        }
        Ok(())
    }

    /// Step 3 outcome: a facet refused the message, so the handler does not run.
    ///
    /// Closed through the error path like a short-circuit (an opened message must not stay in
    /// flight or be replayed into the handler) but counted as rejected, not ok. An ask gets an
    /// `error_reply` carrying the code and text; a cast is logged and counted, and the actor
    /// keeps running.
    async fn finish_rejected(
        &mut self,
        message: &Message,
        facet: &str,
        rejection: &FacetRejection,
        slot: MessageSlot,
    ) -> Result<(), MessageFailure> {
        {
            let facets = self.facets.read().await;
            self.close_through_error_path(&facets, &message.message_type, &rejection.to_string())
                .await;
        }
        self.metrics
            .record_rejected(slot, facet, rejection.code_label());
        let is_ask = !message.correlation_id.is_empty() && !message.sender_id.is_empty();
        if is_ask {
            let payload = serde_json::json!({
                "error": rejection.message,
                "success": false,
                "code": rejection.code_label(),
            });
            self.send_facet_reply_of_type(
                message,
                ERROR_REPLY_TYPE.to_string(),
                payload.to_string().into_bytes(),
            )
            .await;
        } else if tracing::enabled!(tracing::Level::WARN) {
            tracing::warn!(
                actor_id = %self.actor_id,
                method = %message.message_type,
                message_id = %message.id,
                facet,
                code = rejection.code_label(),
                reason = %rejection.message,
                "Facet rejected a cast; handler skipped"
            );
        }
        Ok(())
    }

    /// Sends the payload a facet produced back to the asking actor.
    async fn send_facet_reply(&self, message: &Message, payload: Vec<u8>) {
        let message_type = format!("{}_reply", message.message_type);
        self.send_facet_reply_of_type(message, message_type, payload)
            .await;
    }

    /// Sends `payload` as a `message_type` reply to the asking actor.
    async fn send_facet_reply_of_type(
        &self,
        message: &Message,
        message_type: String,
        payload: Vec<u8>,
    ) {
        let reply = Message {
            id: crate::actor_ref::prefixed_ulid("res-"),
            payload,
            message_type,
            sender_id: self.actor_id.to_string(),
            receiver_id: message.sender_id.clone(),
            correlation_id: message.correlation_id.clone(),
            timestamp: Some(prost_types::Timestamp::from(std::time::SystemTime::now())),
            ..Default::default()
        };
        let sent = self
            .context
            .send_reply(
                Some(&message.correlation_id),
                &message.sender_id,
                ActorId::clone(&self.actor_id),
                reply,
            )
            .await;
        match sent {
            Ok(()) => {
                if tracing::enabled!(tracing::Level::DEBUG) {
                    tracing::debug!(
                        actor_id = %self.actor_id,
                        method = %message.message_type,
                        message_id = %message.id,
                        correlation_id = %message.correlation_id,
                        "Sent facet reply"
                    );
                }
            }
            Err(error) => tracing::error!(
                actor_id = %self.actor_id,
                method = %message.message_type,
                message_id = %message.id,
                correlation_id = %message.correlation_id,
                sender_id = %message.sender_id,
                error = %error,
                "Failed to send facet reply"
            ),
        }
    }

    /// Steps 4 to 6: handler, after-method or error hooks, outcome metrics.
    ///
    /// `replacement` is the payload a facet substituted; the after-method hook sees it too, like
    /// the handler does.
    async fn dispatch_to_behavior(
        &mut self,
        message: &mut Message,
        replacement: Option<Vec<u8>>,
        facets_attached: bool,
        slot: MessageSlot,
        started: Option<Instant>,
    ) -> Result<(), MessageFailure> {
        // After-hooks read the original message, so it is copied when facets are attached. Without
        // facets the handler takes the payload and the three routing ids; the loop keeps what it
        // settles the message with (id, idempotency key, delivery count, type).
        let delivered = if facets_attached {
            let mut delivered = message.clone();
            if let Some(payload) = &replacement {
                delivered.payload.clone_from(payload);
            }
            delivered
        } else {
            // The base expression is evaluated after the fields above, so it does not copy them.
            Message {
                payload: std::mem::take(&mut message.payload),
                sender_id: std::mem::take(&mut message.sender_id),
                receiver_id: std::mem::take(&mut message.receiver_id),
                correlation_id: std::mem::take(&mut message.correlation_id),
                ..message.clone()
            }
        };
        let result = self.call_handler(delivered).await;

        if facets_attached {
            let payload = replacement.as_deref().unwrap_or(&message.payload);
            self.run_after_hooks(message, payload, &result).await;
        }
        self.record_outcome(slot, started, &result);
        result.map_err(|error| MessageFailure {
            poisons_instance: matches!(error, BehaviorError::InstancePoisoned(_)),
            error: ActorError::BehaviorError(error.to_string()),
        })
    }

    /// Step 4: hands `delivered` to the behavior. The behavior write lock is released on return,
    /// before any after-method hook runs.
    async fn call_handler(&self, delivered: Message) -> Result<(), BehaviorError> {
        let mut behavior = self.behavior.write().await;
        let debug = tracing::enabled!(tracing::Level::DEBUG);
        let logged = debug.then(|| (delivered.message_type.clone(), delivered.id.clone()));
        if debug {
            let kind = behavior.behavior_kind();
            tracing::debug!(
                actor_id = %self.actor_id,
                behavior = behavior_kind_label(&kind),
                method = %delivered.message_type,
                message_id = %delivered.id,
                sender_id = %delivered.sender_id,
                correlation_id = %delivered.correlation_id,
                "Calling handle_message"
            );
        }
        let result = behavior.handle_message(&self.context, delivered).await;
        if let Some((method, message_id)) = logged {
            tracing::debug!(
                actor_id = %self.actor_id,
                method = %method,
                message_id = %message_id,
                succeeded = result.is_ok(),
                "handle_message completed"
            );
        }
        result
    }

    /// Step 5: after-method hooks on success, error hooks on failure.
    ///
    /// Handlers answer the sender themselves (`handle_message` returns no reply value), so
    /// facets receive an empty result and must not rely on it. A failed handler goes through the
    /// error path so durability can journal the failure and recovery does not re-run the
    /// message. Facet errors in either path cannot change the handler's outcome; they are
    /// counted and logged.
    async fn run_after_hooks(
        &self,
        message: &Message,
        payload: &[u8],
        result: &Result<(), BehaviorError>,
    ) {
        let facets = self.facets.read().await;
        let method = message.message_type.as_str();
        match result {
            Ok(()) => {
                if let Err(error) = facets
                    .intercept_after(method, payload, &[], &message.headers)
                    .await
                {
                    report_after_method_error(
                        &self.actor_id,
                        &self.context,
                        method,
                        "after_method",
                        &error,
                    );
                }
            }
            Err(handler_error) => {
                self.close_through_error_path(&facets, method, &handler_error.to_string())
                    .await;
            }
        }
    }

    /// Step 6: records the handler outcome and latency through the cached handles.
    fn record_outcome(
        &mut self,
        slot: MessageSlot,
        started: Option<Instant>,
        result: &Result<(), BehaviorError>,
    ) {
        match result {
            Ok(()) => self.metrics.record_ok(slot, started),
            Err(error) => {
                self.metrics.record_err(slot);
                // Error path only: labelled by the error variant, never its payload text.
                self.metrics
                    .record_processing_error(slot, error_kind(error));
            }
        }
    }
}
