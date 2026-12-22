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

//! Tests of EXIT handling for linked actors, including that every way of ending the actor from
//! inside its loop runs the shared teardown.

use std::sync::atomic::AtomicUsize;

use tokio::sync::mpsc;

use super::common::*;
use super::recorder::RegistrationRecorder;
use crate::actor_instance::exit_signal::{classify_exit_action, linked_exit_reason};
use crate::actor_instance::message_loop::LoopControl;
use crate::actor_monitor::create_exit_message;
use crate::{ExitAction, ExitReason};

/// Behavior with a scripted answer to `handle_exit`.
struct LinkedBehavior {
    on_exit: Result<ExitAction, ()>,
    handled: mpsc::UnboundedSender<Message>,
    exits: mpsc::UnboundedSender<ActorId>,
    terminated_with: Arc<std::sync::Mutex<Option<ExitReason>>>,
    terminate_calls: Arc<AtomicUsize>,
}

#[async_trait]
impl crate::Actor for LinkedBehavior {
    async fn handle_message(
        &mut self,
        _ctx: &ActorContext,
        message: Message,
    ) -> Result<(), BehaviorError> {
        let _ = self.handled.send(message);
        Ok(())
    }

    fn behavior_type(&self) -> crate::BehaviorType {
        crate::BehaviorType::GenServer
    }

    async fn handle_exit(
        &mut self,
        _ctx: &ActorContext,
        from: &ActorId,
        _reason: &ExitReason,
    ) -> Result<ExitAction, ActorError> {
        let _ = self.exits.send(from.clone());
        self.on_exit
            .clone()
            .map_err(|()| ActorError::BehaviorError("exit handler failed".to_string()))
    }

    async fn terminate(
        &mut self,
        _ctx: &ActorContext,
        reason: &ExitReason,
    ) -> Result<(), ActorError> {
        self.terminate_calls.fetch_add(1, Ordering::SeqCst);
        *self.terminated_with.lock().unwrap() = Some(reason.clone());
        Ok(())
    }
}

struct Linked {
    actor: ActorInstance,
    handle: tokio::task::JoinHandle<()>,
    handled: mpsc::UnboundedReceiver<Message>,
    exits: mpsc::UnboundedReceiver<ActorId>,
    terminated_with: Arc<std::sync::Mutex<Option<ExitReason>>>,
    terminate_calls: Arc<AtomicUsize>,
}

/// Starts an actor with a durability facet (so recorder installation is observable) and a probe
/// facet. The caller installs its metrics recorder first.
async fn started_linked(
    trap_exit: bool,
    on_exit: Result<ExitAction, ()>,
    probe: Option<ProbeFacet>,
) -> Linked {
    let (handled_tx, handled) = mpsc::unbounded_channel();
    let (exits_tx, exits) = mpsc::unbounded_channel();
    let terminated_with = Arc::new(std::sync::Mutex::new(None));
    let terminate_calls = Arc::new(AtomicUsize::new(0));
    let behavior = LinkedBehavior {
        on_exit,
        handled: handled_tx,
        exits: exits_tx,
        terminated_with: terminated_with.clone(),
        terminate_calls: terminate_calls.clone(),
    };
    let id = runtime_actor_id("linked");
    let mailbox = default_mailbox(&id).await;
    let mut context = ActorContext::new(
        "test-node".to_string(),
        TEST_TENANT.to_string(),
        TEST_NAMESPACE.to_string(),
        Arc::new(crate::TestServiceLocatorStub::new()),
        None,
    );
    context.set_trap_exit(trap_exit);
    let mut actor = ActorInstance::new(id, Box::new(behavior), mailbox, context);
    actor.attach_facet(durability_facet().await).await.unwrap();
    if let Some(probe) = probe {
        actor.attach_facet(Box::new(probe)).await.unwrap();
    }
    let handle = actor.start().await.unwrap();
    Linked {
        actor,
        handle,
        handled,
        exits,
        terminated_with,
        terminate_calls,
    }
}

fn exit_from_peer(reason: &str) -> Message {
    create_exit_message(runtime_actor_id("peer").to_string(), reason)
}

#[tokio::test]
async fn an_actor_that_does_not_trap_exits_is_torn_down_with_a_linked_reason() {
    let recorder = RegistrationRecorder::default();
    let _guard = metrics::set_default_local_recorder(&recorder);
    let linked = started_linked(false, Ok(ExitAction::ExitActionHandle), None).await;
    assert_running_with_durability(&linked.actor).await;

    linked.actor.send(exit_from_peer("shutdown")).await.unwrap();

    tokio::time::timeout(EVENT_TIMEOUT, linked.handle)
        .await
        .unwrap()
        .unwrap();
    assert_torn_down(&linked.actor, &recorder, "linked_exit").await;
    assert_eq!(linked.terminate_calls.load(Ordering::SeqCst), 1);
    let expected = linked_exit_reason(runtime_actor_id("peer"), ExitReason::Shutdown);
    assert_eq!(
        *linked.actor.exit_reason().read().await,
        Some(expected.clone())
    );
    assert_eq!(*linked.terminated_with.lock().unwrap(), Some(expected));
    assert_eq!(
        recorder.counter_sum("plexspaces_actor_exit_propagated_total", &[]),
        1
    );
}

#[tokio::test]
async fn an_exit_driven_termination_is_immediate_and_does_not_drain() {
    let recorder = RegistrationRecorder::default();
    let _guard = metrics::set_default_local_recorder(&recorder);
    let linked = started_linked(false, Ok(ExitAction::ExitActionHandle), None).await;

    linked.actor.send(exit_from_peer("shutdown")).await.unwrap();

    tokio::time::timeout(EVENT_TIMEOUT, linked.handle)
        .await
        .unwrap()
        .unwrap();
    assert!(
        !linked.actor.mailbox().is_intake_closed(),
        "only a graceful stop drains and closes the mailbox"
    );
    assert_eq!(
        recorder.counter_sum("plexspaces_actor_drain_dropped_total", &[]),
        0
    );
    assert_eq!(linked.actor.state().await, ActorState::ActorStateTerminated);
}

#[tokio::test]
async fn a_trapping_actor_that_handles_the_exit_keeps_running() {
    let recorder = RegistrationRecorder::default();
    let _guard = metrics::set_default_local_recorder(&recorder);
    let mut linked = started_linked(true, Ok(ExitAction::ExitActionHandle), None).await;

    linked.actor.send(exit_from_peer("normal")).await.unwrap();
    linked
        .actor
        .send(create_test_message(b"still-here".to_vec()))
        .await
        .unwrap();

    assert_eq!(next_event(&mut linked.handled).await.payload, b"still-here");
    assert_eq!(linked.terminate_calls.load(Ordering::SeqCst), 0);
    assert_eq!(*linked.actor.exit_reason().read().await, None);
    assert_running_with_durability(&linked.actor).await;
    assert_eq!(
        recorder.counter_sum(
            "plexspaces_actor_exit_handled_total",
            &[("action", "handle")]
        ),
        1
    );
    linked.actor.stop().await.unwrap();
}

#[tokio::test]
async fn a_trapping_actor_that_propagates_is_torn_down_with_the_original_reason() {
    let recorder = RegistrationRecorder::default();
    let _guard = metrics::set_default_local_recorder(&recorder);
    let linked = started_linked(true, Ok(ExitAction::ExitActionPropagate), None).await;

    linked.actor.send(exit_from_peer("killed")).await.unwrap();

    tokio::time::timeout(EVENT_TIMEOUT, linked.handle)
        .await
        .unwrap()
        .unwrap();
    assert_torn_down(&linked.actor, &recorder, "linked_exit").await;
    assert_eq!(
        *linked.actor.exit_reason().read().await,
        Some(ExitReason::Killed)
    );
    assert_eq!(
        *linked.terminated_with.lock().unwrap(),
        Some(ExitReason::Killed)
    );
}

#[tokio::test]
async fn a_failing_exit_handler_tears_the_actor_down_with_an_error_reason() {
    let recorder = RegistrationRecorder::default();
    let _guard = metrics::set_default_local_recorder(&recorder);
    let linked = started_linked(true, Err(()), None).await;

    linked.actor.send(exit_from_peer("killed")).await.unwrap();

    tokio::time::timeout(EVENT_TIMEOUT, linked.handle)
        .await
        .unwrap()
        .unwrap();
    assert_torn_down(&linked.actor, &recorder, "exit_handler_failed").await;
    assert_eq!(linked.terminate_calls.load(Ordering::SeqCst), 1);
    let stored = linked.actor.exit_reason().read().await.clone();
    assert!(
        matches!(&stored, Some(ExitReason::Error(text)) if text.contains("exit handler failed")),
        "links must learn the actor died of the handler failure, got {stored:?}"
    );
    assert_eq!(
        recorder.counter_sum(
            "plexspaces_actor_exit_handle_errors_total",
            &[("reason", "BehaviorError")]
        ),
        1
    );
}

#[tokio::test]
async fn an_exit_from_a_non_canonical_sender_reaches_the_handler_under_the_fallback_identity() {
    let mut linked = started_linked(true, Ok(ExitAction::ExitActionHandle), None).await;

    linked
        .actor
        .send(create_exit_message(
            "not-a-canonical-id".to_string(),
            "normal",
        ))
        .await
        .unwrap();

    let fallback = ActorId::new("unknown", "system", "default", "unknown")
        .expect("the fallback identity is a valid id");
    assert_eq!(next_event(&mut linked.exits).await, fallback);
    linked.actor.stop().await.unwrap();
}

#[tokio::test]
async fn a_failing_facet_exit_hook_is_counted_without_a_per_count_label() {
    let recorder = RegistrationRecorder::default();
    let _guard = metrics::set_default_local_recorder(&recorder);
    let (events_tx, _events) = mpsc::unbounded_channel();
    let probe = ProbeFacet::new("probe", 10, events_tx).failing_on_exit();
    let mut linked = started_linked(true, Ok(ExitAction::ExitActionHandle), Some(probe)).await;

    linked.actor.send(exit_from_peer("normal")).await.unwrap();
    linked
        .actor
        .send(create_test_message(b"after".to_vec()))
        .await
        .unwrap();

    assert_eq!(next_event(&mut linked.handled).await.payload, b"after");
    assert_eq!(
        recorder.counter_sum("plexspaces_actor_facet_exit_errors_total", &[]),
        1
    );
    let series: Vec<_> = recorder
        .counters()
        .into_iter()
        .filter(|(name, _)| name == "plexspaces_actor_facet_exit_errors_total")
        .collect();
    let keys: Vec<&str> = series[0].1.iter().map(|(k, _)| k.as_str()).collect();
    assert_eq!(keys, ["tenant_id", "namespace"]);
    linked.actor.stop().await.unwrap();
}

#[test]
fn exit_actions_map_to_metric_labels_and_loop_control() {
    assert_eq!(
        classify_exit_action(&Ok(ExitAction::ExitActionPropagate)),
        ("propagate", LoopControl::Exit)
    );
    assert_eq!(
        classify_exit_action(&Ok(ExitAction::ExitActionUnspecified)),
        ("propagate", LoopControl::Exit)
    );
    assert_eq!(
        classify_exit_action(&Ok(ExitAction::ExitActionHandle)),
        ("handle", LoopControl::Continue)
    );
    let failed = Err(ActorError::BehaviorError("boom".to_string()));
    assert_eq!(classify_exit_action(&failed), ("error", LoopControl::Exit));
}

#[test]
fn a_linked_reason_wraps_the_peer_and_its_reason() {
    let peer = runtime_actor_id("peer");

    let reason = linked_exit_reason(peer.clone(), ExitReason::Killed);

    match reason {
        ExitReason::Linked { actor_id, reason } => {
            assert_eq!(actor_id, peer.to_string());
            assert_eq!(*reason, ExitReason::Killed);
        }
        other => panic!("expected a linked reason, got {other:?}"),
    }
}
