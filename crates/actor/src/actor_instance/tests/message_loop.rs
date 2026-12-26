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

//! Tests of the message loop: dispatch, settlement, control messages and poisoned instances.

use tokio::sync::mpsc;

use super::common::*;
use super::recorder::RegistrationRecorder;
use crate::actor_instance::message_loop::{safe_error_text, YieldBudget};
use crate::ExitReason;

/// Payload that makes [`ScriptedErrors`] report a poisoned runtime instance.
const POISON_PAYLOAD: &[u8] = b"poison";
/// Payload that makes [`ScriptedErrors`] fail with text that merely resembles a trap.
const LOOKALIKE_PAYLOAD: &[u8] = b"lookalike";

/// Behavior that reports handled messages and fails the scripted payloads.
struct ScriptedErrors {
    handled: mpsc::UnboundedSender<Message>,
}

#[async_trait]
impl crate::Actor for ScriptedErrors {
    async fn handle_message(
        &mut self,
        _ctx: &ActorContext,
        message: Message,
    ) -> Result<(), BehaviorError> {
        match message.payload.as_slice() {
            POISON_PAYLOAD => Err(BehaviorError::InstancePoisoned(
                "cannot enter component instance".to_string(),
            )),
            LOOKALIKE_PAYLOAD => Err(BehaviorError::ProcessingError(
                "bootstrap failed: trapezoid out of range, cannot enter component instance"
                    .to_string(),
            )),
            _ => {
                let _ = self.handled.send(message);
                Ok(())
            }
        }
    }

    fn behavior_type(&self) -> crate::BehaviorType {
        crate::BehaviorType::GenServer
    }
}

/// Behavior whose handler panics and whose `terminate` reports that it ran.
struct PanickingHandler {
    terminated: Arc<AtomicBool>,
}

#[async_trait]
impl crate::Actor for PanickingHandler {
    async fn handle_message(
        &mut self,
        _ctx: &ActorContext,
        _message: Message,
    ) -> Result<(), BehaviorError> {
        panic!("handler bug");
    }

    async fn terminate(
        &mut self,
        _ctx: &ActorContext,
        _reason: &ExitReason,
    ) -> Result<(), ActorError> {
        self.terminated.store(true, Ordering::SeqCst);
        Ok(())
    }

    fn behavior_type(&self) -> crate::BehaviorType {
        crate::BehaviorType::GenServer
    }
}

#[tokio::test]
async fn the_loop_hands_a_message_to_the_behavior() {
    let (handled_tx, mut handled_rx) = mpsc::unbounded_channel();
    let mut actor = new_actor(
        "loop-actor",
        Box::new(RecordingBehavior {
            handled: handled_tx,
        }),
    )
    .await;
    actor.start().await.unwrap();
    assert_eq!(actor.state().await, ActorState::ActorStateActive);

    actor
        .send(create_test_message(b"test message".to_vec()))
        .await
        .unwrap();

    assert_eq!(next_event(&mut handled_rx).await.payload, b"test message");
    actor.stop().await.unwrap();
    assert_eq!(actor.state().await, ActorState::ActorStateTerminated);
}

#[tokio::test]
async fn the_loop_skips_a_message_that_outlived_its_ttl() {
    let (handled_tx, mut handled_rx) = mpsc::unbounded_channel();
    let mut actor = new_actor("ttl-actor", Box::new(RecordingBehavior { handled: handled_tx })).await;
    actor.start().await.unwrap();
    let mut stale = create_test_message(b"stale".to_vec());
    stale.ttl = Some(prost_types::Duration { seconds: 1, nanos: 0 });
    stale.timestamp = Some(prost_types::Timestamp::from(
        std::time::SystemTime::now() - std::time::Duration::from_secs(3600),
    ));
    actor.send(stale).await.unwrap();
    actor.send(create_test_message(b"fresh".to_vec())).await.unwrap();

    // Mailbox order is FIFO, so seeing "fresh" first means "stale" never reached the handler.
    assert_eq!(next_event(&mut handled_rx).await.payload, b"fresh");
    actor.stop().await.unwrap();
}

#[tokio::test]
async fn the_loop_keeps_the_sender_of_a_message() {
    let (handled_tx, mut handled_rx) = mpsc::unbounded_channel();
    let mut actor = new_actor(
        "receiver",
        Box::new(RecordingBehavior {
            handled: handled_tx,
        }),
    )
    .await;
    actor.start().await.unwrap();
    let mut message = create_test_message(b"hello".to_vec());
    message.sender_id = "sender-actor".to_string();

    actor.send(message).await.unwrap();

    assert_eq!(next_event(&mut handled_rx).await.sender_id, "sender-actor");
    actor.stop().await.unwrap();
}

#[tokio::test]
async fn a_failing_message_does_not_stop_the_loop() {
    let (handled_tx, mut handled_rx) = mpsc::unbounded_channel();
    let mut actor = new_actor(
        "failing-actor",
        Box::new(RecordingBehavior {
            handled: handled_tx,
        }),
    )
    .await;
    actor.start().await.unwrap();

    actor
        .send(create_test_message(FAIL_PAYLOAD.to_vec()))
        .await
        .unwrap();
    assert_eq!(next_event(&mut handled_rx).await.payload, FAIL_PAYLOAD);
    // Mailbox order: the second message can only be handled if the loop survived the first.
    actor
        .send(create_test_message(b"after".to_vec()))
        .await
        .unwrap();

    assert_eq!(next_event(&mut handled_rx).await.payload, b"after");
    assert_eq!(actor.state().await, ActorState::ActorStateActive);
    actor.stop().await.unwrap();
}

#[tokio::test]
async fn stop_ends_the_loop_task() {
    let mut actor = new_actor("graceful", Box::new(MockBehavior::new())).await;
    let handle = actor.start().await.unwrap();

    actor.stop().await.unwrap();

    tokio::time::timeout(EVENT_TIMEOUT, handle)
        .await
        .expect("the loop task ends after stop")
        .expect("the loop task did not panic");
    assert_eq!(actor.state().await, ActorState::ActorStateTerminated);
}

#[tokio::test]
async fn a_ping_is_answered_with_a_pong_on_the_callers_correlation_id() {
    let recorder = RegistrationRecorder::default();
    let _guard = metrics::set_default_local_recorder(&recorder);
    let registry = test_registry().await;
    let (handled_tx, mut handled_rx) = mpsc::unbounded_channel();
    let actor = registered_actor(
        "pinged",
        Box::new(RecordingBehavior {
            handled: handled_tx,
        }),
        &registry,
    )
    .await;
    let mut pinged = start_registered(actor, registry).await;

    let pong = pinged.ask_framework(typed_message("__PING__", b"")).await;

    assert_eq!(pong.message_type, "__PONG__");
    assert_eq!(
        pong.headers.get("type").map(String::as_str),
        Some("__PONG__")
    );
    assert_eq!(pong.sender_id, pinged.actor.id().to_string());
    assert!(!pong.correlation_id.is_empty());
    assert!(
        pong.receiver_id.contains(&pong.correlation_id),
        "addressed to the asker's temporary sender"
    );
    assert_eq!(recorder.counter_sum("plexspaces_actor_ping_total", &[]), 1);
    // The behavior never sees the ping: the next message it handles is the data message.
    pinged
        .actor
        .send(create_test_message(b"after-ping".to_vec()))
        .await
        .unwrap();
    assert_eq!(next_event(&mut handled_rx).await.payload, b"after-ping");
    assert_eq!(
        handled_rx.try_recv().unwrap_err(),
        mpsc::error::TryRecvError::Empty,
        "only the data message reaches the behavior"
    );
    pinged.actor.stop().await.unwrap();
    pinged.handle.await.unwrap();
}

#[tokio::test]
async fn a_ping_without_a_sender_is_counted_and_has_nobody_to_answer() {
    let recorder = RegistrationRecorder::default();
    let _guard = metrics::set_default_local_recorder(&recorder);
    let (handled_tx, mut handled_rx) = mpsc::unbounded_channel();
    let mut actor = new_actor(
        "lonely-ping",
        Box::new(RecordingBehavior {
            handled: handled_tx,
        }),
    )
    .await;
    actor.start().await.unwrap();

    actor.send(typed_message("__PING__", b"")).await.unwrap();
    actor
        .send(create_test_message(b"after-ping".to_vec()))
        .await
        .unwrap();

    // Mailbox order: once the data message is handled the ping was dequeued and dropped.
    assert_eq!(next_event(&mut handled_rx).await.payload, b"after-ping");
    assert_eq!(recorder.counter_sum("plexspaces_actor_ping_total", &[]), 1);
    actor.stop().await.unwrap();
}

#[tokio::test]
async fn a_poisoned_instance_tears_the_actor_down_and_nacks_the_message() {
    let recorder = RegistrationRecorder::default();
    let _guard = metrics::set_default_local_recorder(&recorder);
    let (handled_tx, _handled) = mpsc::unbounded_channel();
    let mut actor = new_actor(
        "poisoned",
        Box::new(ScriptedErrors {
            handled: handled_tx,
        }),
    )
    .await;
    actor.attach_facet(durability_facet().await).await.unwrap();
    let handle = actor.start().await.unwrap();
    assert_running_with_durability(&actor).await;

    actor
        .send(create_test_message(POISON_PAYLOAD.to_vec()))
        .await
        .unwrap();

    tokio::time::timeout(EVENT_TIMEOUT, handle)
        .await
        .unwrap()
        .unwrap();
    assert_torn_down(&actor, &recorder, "poisoned").await;
    let stored = actor.exit_reason().read().await.clone();
    assert!(
        matches!(&stored, Some(ExitReason::Error(text)) if text.contains("cannot enter component instance")),
        "{stored:?}"
    );
    assert_eq!(
        actor.mailbox().get_stats().total_dropped,
        1,
        "the failing message was nacked"
    );
}

#[tokio::test]
async fn errors_that_only_mention_a_trap_do_not_end_the_actor() {
    let recorder = RegistrationRecorder::default();
    let _guard = metrics::set_default_local_recorder(&recorder);
    let (handled_tx, mut handled_rx) = mpsc::unbounded_channel();
    let mut actor = new_actor(
        "lookalike",
        Box::new(ScriptedErrors {
            handled: handled_tx,
        }),
    )
    .await;
    actor.start().await.unwrap();

    actor
        .send(create_test_message(LOOKALIKE_PAYLOAD.to_vec()))
        .await
        .unwrap();
    actor
        .send(create_test_message(b"after".to_vec()))
        .await
        .unwrap();

    assert_eq!(next_event(&mut handled_rx).await.payload, b"after");
    assert_eq!(actor.state().await, ActorState::ActorStateActive);
    assert!(!recorder.registered("plexspaces_actor_terminate_total"));
    actor.stop().await.unwrap();
}

#[tokio::test]
async fn a_panicked_loop_leaves_the_actor_active_until_it_is_stopped() {
    let terminated = Arc::new(AtomicBool::new(false));
    let mut actor = new_actor(
        "panicking",
        Box::new(PanickingHandler {
            terminated: Arc::clone(&terminated),
        }),
    )
    .await;
    let handle = actor.start().await.unwrap();

    actor
        .send(create_test_message(b"boom".to_vec()))
        .await
        .unwrap();

    assert!(handle.await.expect_err("the loop task panicked").is_panic());
    assert_eq!(
        actor.state().await,
        ActorState::ActorStateActive,
        "a panic runs no teardown"
    );
    actor.stop().await.unwrap();
    assert!(
        terminated.load(Ordering::SeqCst),
        "stop still runs terminate"
    );
    assert_eq!(actor.state().await, ActorState::ActorStateTerminated);
}

#[test]
fn the_yield_budget_fires_once_per_window() {
    let mut budget = YieldBudget::default();

    let fired: Vec<bool> = (0..64).map(|_| budget.spend()).collect();

    assert_eq!(fired.iter().filter(|f| **f).count(), 2);
    assert!(fired[31] && fired[63]);
    assert!(fired[..31].iter().all(|f| !f));
}

struct PanickingDisplay;

impl std::fmt::Display for PanickingDisplay {
    fn fmt(&self, _: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        panic!("formatting exploded");
    }
}

struct SpanCloneText;

impl std::fmt::Display for SpanCloneText {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("tried to clone a span that already closed")
    }
}

/// The loop is the one place that keeps a virtual actor from looking idle: every message it
/// handles refreshes the access stamp, however the message reached the mailbox.
#[tokio::test]
async fn handling_a_message_refreshes_the_access_stamp_of_a_virtual_actor() {
    use plexspaces_common::{ManualClock, RequestContextExt};
    use std::sync::atomic::Ordering;

    let registry = test_registry().await;
    let clock = Arc::new(ManualClock::new());
    let manager = Arc::new(crate::VirtualActorManager::new(
        registry.clone(),
        clock.clone(),
    ));
    let id = runtime_actor_id("virtual-loop");
    register_virtual(&manager, &id).await;
    let (handled_tx, mut handled_rx) = mpsc::unbounded_channel();
    let actor = registered_actor_with_manager(
        "virtual-loop",
        Box::new(RecordingBehavior {
            handled: handled_tx,
        }),
        &registry,
        Some(manager.clone()),
    )
    .await;
    let mut started = start_registered(actor, registry).await;
    let ctx = plexspaces_common::RequestContext::new_without_auth(
        TEST_TENANT.to_string(),
        TEST_NAMESPACE.to_string(),
    );
    let stamp = manager
        .access_stamp(&ctx, &id)
        .expect("the loop's handle tracks the actor");
    // Age the stamp, then send straight to the actor's mailbox: no registry dispatch involved.
    stamp.store(1, Ordering::Relaxed);
    clock.advance(Duration::from_secs(5));

    started
        .actor
        .send(create_test_message(b"busy".to_vec()))
        .await
        .unwrap();

    assert_eq!(next_event(&mut handled_rx).await.payload, b"busy");
    assert!(
        stamp.load(Ordering::Relaxed) > 1,
        "the loop touched the stamp for the message"
    );
    started.actor.stop().await.unwrap();
    started.handle.await.unwrap();
}

#[test]
fn error_text_survives_a_formatting_panic() {
    assert_eq!(safe_error_text(&"plain failure"), "plain failure");
    assert!(safe_error_text(&PanickingDisplay).contains("panic during error formatting"));
}

#[test]
fn error_text_never_carries_the_span_cloning_panic_message() {
    let text = safe_error_text(&SpanCloneText);

    assert!(!text.contains("tried to clone a span"));
    assert!(text.contains("span cloning issue"));
}

/// The context of an actor running in `tenant`.
fn actor_context_in(tenant: &str) -> Arc<crate::ActorContext> {
    Arc::new(crate::ActorContext::new(
        "node".to_string(),
        tenant.to_string(),
        "ns".to_string(),
        Arc::new(crate::TestServiceLocatorStub::new()),
        None,
    ))
}

/// A message that carries the correlation id of a pending ask.
fn ask_message(correlation_id: &str) -> Message {
    Message {
        correlation_id: correlation_id.to_string(),
        ..create_test_message(b"ask".to_vec())
    }
}

#[tokio::test]
async fn dropping_an_in_flight_message_fails_its_ask_and_ends_its_count() {
    use crate::actor_instance::message_loop::InFlight;
    use crate::pending_asks::PendingAsks;
    let (mailbox, _receiver) = default_mailbox(&runtime_actor_id("in-flight-dropped")).await;
    let mailbox = Arc::new(mailbox);
    let asks = Arc::new(PendingAsks::new(Duration::from_secs(60)));
    let mut reply = asks
        .register("c1".to_string(), "tenant", Duration::from_secs(60))
        .unwrap();

    let in_flight = InFlight::begin(&mailbox, Some(&asks), &actor_context_in("tenant"), &ask_message("c1"));
    assert_eq!(mailbox.in_flight(), 1);
    drop(in_flight);

    assert_eq!(mailbox.in_flight(), 0);
    assert!(
        matches!(
            reply.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Closed)
        ),
        "the asker's channel is closed without a reply"
    );
}

#[tokio::test]
async fn ending_an_in_flight_message_leaves_its_ask_to_the_reply() {
    use crate::actor_instance::message_loop::InFlight;
    use crate::pending_asks::PendingAsks;
    let (mailbox, _receiver) = default_mailbox(&runtime_actor_id("in-flight-ended")).await;
    let mailbox = Arc::new(mailbox);
    let asks = Arc::new(PendingAsks::new(Duration::from_secs(60)));
    let mut reply = asks
        .register("c1".to_string(), "tenant", Duration::from_secs(60))
        .unwrap();

    InFlight::begin(&mailbox, Some(&asks), &actor_context_in("tenant"), &ask_message("c1")).end();

    assert_eq!(mailbox.in_flight(), 0);
    assert!(matches!(
        reply.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
    ));
}

#[tokio::test]
async fn dropping_an_in_flight_message_does_not_fail_another_tenants_ask() {
    use crate::actor_instance::message_loop::InFlight;
    use crate::pending_asks::PendingAsks;
    let (mailbox, _receiver) = default_mailbox(&runtime_actor_id("in-flight-foreign")).await;
    let mailbox = Arc::new(mailbox);
    let asks = Arc::new(PendingAsks::new(Duration::from_secs(60)));
    let mut victim = asks
        .register("c1".to_string(), "victim", Duration::from_secs(60))
        .unwrap();

    // The message names the victim's correlation id but is handled in another tenant.
    drop(InFlight::begin(
        &mailbox,
        Some(&asks),
        &actor_context_in("attacker"),
        &ask_message("c1"),
    ));

    assert!(matches!(
        victim.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
    ));
}

#[tokio::test]
async fn the_actor_scope_is_its_tenant_and_namespace() {
    let context = actor_context_in("tenant-a");
    assert_eq!(context.scope().tenant_id, "tenant-a");
    assert_eq!(context.scope().namespace, "ns");
}
