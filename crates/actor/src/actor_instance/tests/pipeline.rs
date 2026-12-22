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

//! Tests of the per-message pipeline: facet hooks, short-circuit, payload replacement and the
//! behavior-kind label.

use plexspaces_facet::{
    ErrorHandling, Facet, FacetError, FacetRejection, FacetRejectionCode, InterceptResult,
};
use tokio::sync::mpsc;

use super::common::*;
use super::recorder::RegistrationRecorder;
use crate::actor_instance::process_message::behavior_kind_label;
use crate::BehaviorType;

/// Facet event reported to the test: (hook, method, detail).
type FacetEvent = (&'static str, String, String);

/// Facet that answers `short` itself, rewrites `rewrite` to `rewritten`, rejects `reject`, and
/// reports every hook it sees.
struct ScriptedFacet {
    events: mpsc::UnboundedSender<FacetEvent>,
}

#[async_trait]
impl Facet for ScriptedFacet {
    fn facet_type(&self) -> &str {
        "scripted"
    }

    fn get_config(&self) -> serde_json::Value {
        serde_json::json!({})
    }

    fn get_priority(&self) -> i32 {
        50
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }

    async fn on_attach(
        &mut self,
        _actor_id: &str,
        _config: serde_json::Value,
    ) -> Result<(), FacetError> {
        Ok(())
    }

    async fn on_detach(&mut self, _actor_id: &str) -> Result<(), FacetError> {
        Ok(())
    }

    async fn before_method(
        &self,
        method: &str,
        args: &[u8],
        _headers: &std::collections::HashMap<String, String>,
    ) -> Result<InterceptResult, FacetError> {
        let _ = self.events.send((
            "before",
            method.to_string(),
            String::from_utf8_lossy(args).into_owned(),
        ));
        match method {
            "short" => Ok(InterceptResult::ShortCircuit(b"cached".to_vec())),
            "rewrite" => Ok(InterceptResult::ReplaceArgs(b"rewritten".to_vec())),
            "reject" => Err(FacetError::InterceptionFailed("rejected".to_string())),
            "refuse" => Ok(InterceptResult::Reject(FacetRejection::new(
                FacetRejectionCode::FacetRejectionCodeInvalidArgument,
                "schema says no",
            ))),
            "misuse" => Ok(InterceptResult::ReplaceResult(b"nope".to_vec())),
            _ => Ok(InterceptResult::Continue),
        }
    }

    async fn after_method(
        &self,
        method: &str,
        args: &[u8],
        _result: &[u8],
        _headers: &std::collections::HashMap<String, String>,
    ) -> Result<InterceptResult, FacetError> {
        let _ = self.events.send((
            "after",
            method.to_string(),
            String::from_utf8_lossy(args).into_owned(),
        ));
        Ok(InterceptResult::Continue)
    }

    async fn on_error(&self, method: &str, error: &str) -> Result<ErrorHandling, FacetError> {
        let _ = self
            .events
            .send(("error", method.to_string(), error.to_string()));
        Ok(ErrorHandling::Propagate)
    }
}

struct Harness {
    actor: ActorInstance,
    handled: mpsc::UnboundedReceiver<Message>,
    facet_events: mpsc::UnboundedReceiver<FacetEvent>,
}

async fn started_with_facet() -> Harness {
    let (handled_tx, handled) = mpsc::unbounded_channel();
    let (events_tx, facet_events) = mpsc::unbounded_channel();
    let mut actor = new_actor(
        "piped",
        Box::new(RecordingBehavior {
            handled: handled_tx,
        }),
    )
    .await;
    actor
        .attach_facet(Box::new(ScriptedFacet { events: events_tx }))
        .await
        .unwrap();
    actor.start().await.unwrap();
    Harness {
        actor,
        handled,
        facet_events,
    }
}

#[tokio::test]
async fn a_short_circuited_message_skips_the_handler_and_closes_through_the_error_path() {
    let recorder = RegistrationRecorder::default();
    let _guard = metrics::set_default_local_recorder(&recorder);
    let mut h = started_with_facet().await;

    h.actor.send(typed_message("short", b"q")).await.unwrap();
    h.actor.send(typed_message("plain", b"next")).await.unwrap();

    // Mailbox order: the handler sees `plain` only, and the facet saw `short` fail first.
    assert_eq!(next_event(&mut h.handled).await.message_type, "plain");
    let mut seen = Vec::new();
    while let Ok(event) = h.facet_events.try_recv() {
        seen.push(event);
    }
    assert!(seen.contains(&("before", "short".to_string(), "q".to_string())));
    assert!(seen.iter().any(|(hook, method, reason)| {
        *hook == "error" && method == "short" && reason.contains("short-circuited")
    }));
    assert_eq!(
        recorder.counter_sum("plexspaces_actor_messages_short_circuited_total", &[]),
        1
    );
    assert_eq!(
        recorder.counter_sum(
            "plexspaces_actor_messages_processed_total",
            &[("outcome", "success"), ("message_type", "short")]
        ),
        1,
        "the sender got an answer, so the message counts as processed"
    );
    h.actor.stop().await.unwrap();
}

#[tokio::test]
async fn a_replaced_payload_reaches_the_handler_and_the_after_hook() {
    let mut h = started_with_facet().await;

    h.actor
        .send(typed_message("rewrite", b"original"))
        .await
        .unwrap();

    assert_eq!(next_event(&mut h.handled).await.payload, b"rewritten");
    loop {
        let (hook, method, args) = next_event(&mut h.facet_events).await;
        if hook == "after" {
            assert_eq!((method.as_str(), args.as_str()), ("rewrite", "rewritten"));
            break;
        }
    }
    h.actor.stop().await.unwrap();
}

#[tokio::test]
async fn a_failing_handler_goes_through_the_facet_error_path() {
    let mut h = started_with_facet().await;

    h.actor
        .send(typed_message("work", FAIL_PAYLOAD))
        .await
        .unwrap();

    next_event(&mut h.handled).await;
    loop {
        let (hook, method, detail) = next_event(&mut h.facet_events).await;
        assert_ne!(
            hook, "after",
            "a failed handler must not run the after hook"
        );
        if hook == "error" {
            assert_eq!(method, "work");
            assert!(detail.contains("Intentional failure"), "{detail}");
            break;
        }
    }
    h.actor.stop().await.unwrap();
}

#[tokio::test]
async fn a_rejecting_before_hook_never_reaches_the_handler_and_is_counted_as_a_failed_message() {
    let recorder = RegistrationRecorder::default();
    let _guard = metrics::set_default_local_recorder(&recorder);
    let mut h = started_with_facet().await;

    h.actor.send(typed_message("reject", b"x")).await.unwrap();
    h.actor.send(typed_message("plain", b"next")).await.unwrap();

    assert_eq!(next_event(&mut h.handled).await.message_type, "plain");
    assert_eq!(
        recorder.counter_sum("plexspaces_actor_facet_intercept_errors_total", &[]),
        1
    );
    // Every received message is processed, as success or error.
    let received = recorder.counter_sum("plexspaces_actor_messages_received_total", &[]);
    let succeeded = recorder.counter_sum(
        "plexspaces_actor_messages_processed_total",
        &[("outcome", "success")],
    );
    let failed = recorder.counter_sum(
        "plexspaces_actor_messages_processed_total",
        &[("outcome", "error")],
    );
    assert_eq!((received, succeeded, failed), (2, 1, 1));
    assert_eq!(
        recorder.counter_sum(
            "plexspaces_actor_messages_processed_total",
            &[("outcome", "error"), ("message_type", "reject")]
        ),
        1
    );
    h.actor.stop().await.unwrap();
}

#[tokio::test]
async fn a_rejected_ask_gets_a_coded_error_reply_and_is_counted_as_rejected_not_ok() {
    let recorder = RegistrationRecorder::default();
    let _guard = metrics::set_default_local_recorder(&recorder);
    let (mut r, mut handled, mut facet_events) = registered_with_facet().await;

    let reply = r.ask(typed_message("refuse", b"x")).await;

    assert_eq!(reply.message_type, "error_reply");
    let body: serde_json::Value = serde_json::from_slice(&reply.payload).unwrap();
    assert_eq!(body["error"], "schema says no");
    assert_eq!(body["code"], "invalid_argument");
    assert_eq!(body["success"], false);
    assert_eq!(
        handled.try_recv().unwrap_err(),
        mpsc::error::TryRecvError::Empty
    );
    // The facet that saw the message open gets the error-path close.
    loop {
        let (hook, method, reason) = next_event(&mut facet_events).await;
        if hook == "error" {
            assert_eq!(method, "refuse");
            assert!(reason.contains("schema says no"), "{reason}");
            break;
        }
    }
    let rejected = &[("facet", "scripted"), ("code", "invalid_argument")];
    assert_eq!(
        recorder.counter_sum("plexspaces_actor_messages_rejected_total", rejected),
        1
    );
    assert_eq!(
        recorder.counter_sum(
            "plexspaces_actor_messages_processed_total",
            &[("outcome", "rejected")]
        ),
        1
    );
    assert_eq!(
        recorder.counter_sum(
            "plexspaces_actor_messages_processed_total",
            &[("outcome", "success")]
        ),
        0
    );
    assert_eq!(
        recorder.counter_sum("plexspaces_actor_messages_short_circuited_total", &[]),
        0
    );
    r.actor.stop().await.unwrap();
    r.handle.await.unwrap();
}

#[tokio::test]
async fn a_rejected_cast_is_counted_and_the_actor_keeps_processing() {
    let recorder = RegistrationRecorder::default();
    let _guard = metrics::set_default_local_recorder(&recorder);
    let mut h = started_with_facet().await;

    h.actor.send(typed_message("refuse", b"x")).await.unwrap();
    h.actor.send(typed_message("plain", b"next")).await.unwrap();

    // Mailbox order: the handler sees `plain` only, so the loop survived the rejection.
    assert_eq!(next_event(&mut h.handled).await.message_type, "plain");
    let rejected = &[("facet", "scripted"), ("code", "invalid_argument")];
    assert_eq!(
        recorder.counter_sum("plexspaces_actor_messages_rejected_total", rejected),
        1
    );
    assert_eq!(
        recorder.counter_sum(
            "plexspaces_actor_messages_processed_total",
            &[("outcome", "success")]
        ),
        1
    );
    assert_eq!(
        recorder.counter_sum(
            "plexspaces_actor_messages_processed_total",
            &[("outcome", "error")]
        ),
        0
    );
    h.actor.stop().await.unwrap();
}

#[tokio::test]
async fn a_facet_returning_replace_result_before_the_handler_is_a_counted_facet_error() {
    let recorder = RegistrationRecorder::default();
    let _guard = metrics::set_default_local_recorder(&recorder);
    let mut h = started_with_facet().await;

    h.actor.send(typed_message("misuse", b"x")).await.unwrap();
    h.actor.send(typed_message("plain", b"next")).await.unwrap();

    assert_eq!(next_event(&mut h.handled).await.message_type, "plain");
    assert_eq!(
        recorder.counter_sum(
            "plexspaces_actor_facet_intercept_errors_total",
            &[("reason", "interception_failed")]
        ),
        1
    );
    h.actor.stop().await.unwrap();
}

/// Registered actor with a scripted facet: the facet reports every hook it sees.
async fn registered_with_facet() -> (
    Registered,
    mpsc::UnboundedReceiver<Message>,
    mpsc::UnboundedReceiver<FacetEvent>,
) {
    let registry = test_registry().await;
    let (handled_tx, handled) = mpsc::unbounded_channel();
    let (events_tx, facet_events) = mpsc::unbounded_channel();
    let actor = registered_actor(
        "barrier",
        Box::new(RecordingBehavior {
            handled: handled_tx,
        }),
        &registry,
    )
    .await;
    actor
        .attach_facet(Box::new(ScriptedFacet { events: events_tx }))
        .await
        .unwrap();
    (
        start_registered(actor, registry).await,
        handled,
        facet_events,
    )
}

#[tokio::test]
async fn a_barrier_ask_is_acked_by_the_runtime_without_facets_or_handler() {
    let (mut r, mut handled, mut facet_events) = registered_with_facet().await;
    let request = crate::parallel::barrier_message("sync", 1);

    let ack = r.ask(request.clone()).await;

    assert_eq!(ack.message_type, "barrier_reply");
    assert_eq!(
        ack.payload, request.payload,
        "the ack echoes barrier id and round"
    );
    assert_eq!(ack.sender_id, r.actor.id().to_string());
    assert!(!ack.correlation_id.is_empty());
    assert_eq!(
        handled.try_recv().unwrap_err(),
        mpsc::error::TryRecvError::Empty,
        "the handler never sees a barrier"
    );
    assert_eq!(
        facet_events.try_recv().unwrap_err(),
        mpsc::error::TryRecvError::Empty,
        "facets do not intercept a barrier"
    );
    r.actor.stop().await.unwrap();
    r.handle.await.unwrap();
}

#[tokio::test]
async fn a_barrier_message_without_a_sender_and_correlation_id_is_an_ordinary_message() {
    let (mut r, mut handled, _facet_events) = registered_with_facet().await;
    let request = crate::parallel::barrier_message("sync", 1);

    r.actor.send(request.clone()).await.unwrap();

    assert_eq!(next_event(&mut handled).await.payload, request.payload);
    r.actor.stop().await.unwrap();
    r.handle.await.unwrap();
}

#[tokio::test]
async fn a_barrier_ack_that_cannot_be_delivered_is_counted_as_a_failed_message() {
    let recorder = RegistrationRecorder::default();
    let _guard = metrics::set_default_local_recorder(&recorder);
    let (mut r, mut handled, _facet_events) = registered_with_facet().await;
    let mut request = crate::parallel::barrier_message("sync", 1);
    request.sender_id = "not-a-canonical-actor-id".to_string();
    request.correlation_id = "round-1".to_string();

    r.actor.send(request).await.unwrap();
    r.actor
        .send(typed_message("plain", b"after"))
        .await
        .unwrap();

    // Mailbox order: the loop survived the failed ack.
    assert_eq!(next_event(&mut handled).await.payload, b"after");
    assert_eq!(
        recorder.counter_sum(
            "plexspaces_actor_messages_processed_total",
            &[("outcome", "error")]
        ),
        1
    );
    r.actor.stop().await.unwrap();
    r.handle.await.unwrap();
}

#[tokio::test]
async fn an_actor_without_facets_runs_no_hooks() {
    let (handled_tx, mut handled_rx) = mpsc::unbounded_channel();
    let mut actor = new_actor(
        "bare",
        Box::new(RecordingBehavior {
            handled: handled_tx,
        }),
    )
    .await;
    actor.start().await.unwrap();

    actor
        .send(typed_message("plain", b"payload"))
        .await
        .unwrap();

    let delivered = next_event(&mut handled_rx).await;
    assert_eq!(
        (
            delivered.message_type.as_str(),
            delivered.payload.as_slice()
        ),
        ("plain", &b"payload"[..])
    );
    actor.stop().await.unwrap();
}

#[test]
fn behavior_kinds_have_stable_log_labels() {
    assert_eq!(behavior_kind_label(&BehaviorType::GenServer), "GenServer");
    assert_eq!(behavior_kind_label(&BehaviorType::GenEvent), "EventHandler");
    assert_eq!(
        behavior_kind_label(&BehaviorType::GenStateMachine),
        "GenStateMachine"
    );
    assert_eq!(behavior_kind_label(&BehaviorType::Workflow), "Workflow");
    assert_eq!(
        behavior_kind_label(&BehaviorType::Custom("Wasm".to_string())),
        "Wasm"
    );
}
