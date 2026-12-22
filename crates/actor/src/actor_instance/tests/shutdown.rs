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

//! Tests of the shared teardown as seen from an explicit stop.

use std::sync::atomic::AtomicUsize;

use tokio::sync::{mpsc, oneshot};

use super::common::*;
use super::recorder::RegistrationRecorder;
use crate::actor_instance::shutdown::{ShutdownOutcome, MESSAGE_DRAIN_TIMEOUT};

/// Behavior that counts `terminate` calls.
struct CountingBehavior {
    terminated: Arc<AtomicUsize>,
}

#[async_trait]
impl crate::Actor for CountingBehavior {
    async fn handle_message(
        &mut self,
        _ctx: &ActorContext,
        _message: Message,
    ) -> Result<(), BehaviorError> {
        Ok(())
    }

    fn behavior_type(&self) -> crate::BehaviorType {
        crate::BehaviorType::GenServer
    }

    async fn terminate(
        &mut self,
        _ctx: &ActorContext,
        _reason: &crate::ExitReason,
    ) -> Result<(), ActorError> {
        self.terminated.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

/// Behavior whose `terminate` reports that it started and then waits for the test.
struct GatedTerminate {
    entered: mpsc::UnboundedSender<()>,
    release: Option<oneshot::Receiver<()>>,
}

#[async_trait]
impl crate::Actor for GatedTerminate {
    async fn handle_message(
        &mut self,
        _ctx: &ActorContext,
        _message: Message,
    ) -> Result<(), BehaviorError> {
        Ok(())
    }

    fn behavior_type(&self) -> crate::BehaviorType {
        crate::BehaviorType::GenServer
    }

    async fn terminate(
        &mut self,
        _ctx: &ActorContext,
        _reason: &crate::ExitReason,
    ) -> Result<(), ActorError> {
        let _ = self.entered.send(());
        if let Some(release) = self.release.take() {
            let _ = release.await;
        }
        Ok(())
    }
}

/// Behavior whose `terminate` fails.
struct FailingTerminate;

#[async_trait]
impl crate::Actor for FailingTerminate {
    async fn handle_message(
        &mut self,
        _ctx: &ActorContext,
        _message: Message,
    ) -> Result<(), BehaviorError> {
        Ok(())
    }

    fn behavior_type(&self) -> crate::BehaviorType {
        crate::BehaviorType::GenServer
    }

    async fn terminate(
        &mut self,
        _ctx: &ActorContext,
        _reason: &crate::ExitReason,
    ) -> Result<(), ActorError> {
        Err(ActorError::BehaviorError("cleanup failed".to_string()))
    }
}

/// Behavior whose handler reports that it started and then waits for the test, or forever.
struct HoldingHandler {
    entered: mpsc::UnboundedSender<()>,
    release: Option<oneshot::Receiver<()>>,
    finished: Arc<AtomicBool>,
}

#[async_trait]
impl crate::Actor for HoldingHandler {
    async fn handle_message(
        &mut self,
        _ctx: &ActorContext,
        _message: Message,
    ) -> Result<(), BehaviorError> {
        let _ = self.entered.send(());
        match self.release.take() {
            Some(release) => {
                let _ = release.await;
            }
            None => std::future::pending::<()>().await,
        }
        self.finished.store(true, Ordering::SeqCst);
        Ok(())
    }

    fn behavior_type(&self) -> crate::BehaviorType {
        crate::BehaviorType::GenServer
    }
}

/// Behavior that holds its first message until the test releases it, then counts every message
/// it handles (including the first).
struct HoldFirst {
    entered: mpsc::UnboundedSender<()>,
    release: Option<oneshot::Receiver<()>>,
    handled: Arc<AtomicUsize>,
}

#[async_trait]
impl crate::Actor for HoldFirst {
    async fn handle_message(
        &mut self,
        _ctx: &ActorContext,
        _message: Message,
    ) -> Result<(), BehaviorError> {
        if let Some(release) = self.release.take() {
            let _ = self.entered.send(());
            let _ = release.await;
        }
        self.handled.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn behavior_type(&self) -> crate::BehaviorType {
        crate::BehaviorType::GenServer
    }
}

/// A started actor whose first message is being handled (and held) with `queued` more messages
/// waiting behind it.
struct HeldActor {
    actor: Arc<ActorInstance>,
    release: oneshot::Sender<()>,
    handled: Arc<AtomicUsize>,
}

async fn held_actor_with_backlog(name: &str, queued: usize) -> HeldActor {
    let (entered_tx, mut entered) = mpsc::unbounded_channel();
    let (release, release_rx) = oneshot::channel();
    let handled = Arc::new(AtomicUsize::new(0));
    let behavior = HoldFirst {
        entered: entered_tx,
        release: Some(release_rx),
        handled: Arc::clone(&handled),
    };
    let mut actor = new_actor(name, Box::new(behavior)).await;
    actor.start().await.unwrap();
    actor
        .send(create_test_message(b"first".to_vec()))
        .await
        .unwrap();
    next_event(&mut entered).await;
    for _ in 0..queued {
        actor
            .send(create_test_message(b"queued".to_vec()))
            .await
            .unwrap();
    }
    HeldActor {
        actor: Arc::new(actor),
        release,
        handled,
    }
}

/// Starts a graceful stop of `actor` in the background and returns once it has closed the
/// mailbox to new messages (the stop is then underway and its drain deadline is set).
async fn begin_stop(actor: &Arc<ActorInstance>) -> tokio::task::JoinHandle<()> {
    let stopping = {
        let actor = Arc::clone(actor);
        tokio::spawn(async move { CoreActorStateHandle::stop_actor(&*actor).await.unwrap() })
    };
    while !actor.mailbox().is_intake_closed() {
        tokio::task::yield_now().await;
    }
    stopping
}

#[tokio::test]
async fn a_graceful_stop_handles_every_queued_message_before_terminating() {
    let recorder = RegistrationRecorder::default();
    let _guard = metrics::set_default_local_recorder(&recorder);
    let held = held_actor_with_backlog("drained", 3).await;
    let stopping = begin_stop(&held.actor).await;

    held.release.send(()).unwrap();
    stopping.await.unwrap();

    assert_eq!(
        held.handled.load(Ordering::SeqCst),
        4,
        "the in-flight message and the backlog were all handled"
    );
    assert_eq!(
        recorder.counter_sum("plexspaces_actor_drain_dropped_total", &[]),
        0
    );
    assert_eq!(held.actor.state().await, ActorState::ActorStateTerminated);
}

#[tokio::test(start_paused = true)]
async fn messages_still_queued_after_the_drain_deadline_are_dropped_and_counted() {
    let recorder = RegistrationRecorder::default();
    let _guard = metrics::set_default_local_recorder(&recorder);
    let held = held_actor_with_backlog("deadline", 3).await;
    let stopping = begin_stop(&held.actor).await;

    // The handler finishes only after the drain deadline: the backlog is no longer worked off.
    tokio::time::advance(MESSAGE_DRAIN_TIMEOUT + Duration::from_secs(1)).await;
    held.release.send(()).unwrap();
    stopping.await.unwrap();

    assert_eq!(
        held.handled.load(Ordering::SeqCst),
        1,
        "only the in-flight message was handled"
    );
    assert_eq!(
        recorder.counter_sum(
            "plexspaces_actor_drain_dropped_total",
            &[("tenant_id", "test-tenant")]
        ),
        3
    );
    assert_eq!(held.actor.state().await, ActorState::ActorStateTerminated);
}

#[tokio::test]
async fn asks_queued_behind_a_stuck_handler_fail_at_once_when_the_drain_deadline_cuts_them_off() {
    use tokio::sync::oneshot::error::TryRecvError;
    // The registry's SQLite pool needs the real clock; time is paused only once it exists.
    let registry = test_registry().await;
    tokio::time::pause();
    let asks = registry.pending_asks_handle();
    let (entered_tx, mut entered) = mpsc::unbounded_channel();
    let (release, release_rx) = oneshot::channel();
    let behavior = HoldFirst {
        entered: entered_tx,
        release: Some(release_rx),
        handled: Arc::new(AtomicUsize::new(0)),
    };
    let mut actor = registered_actor("queued-asks", Box::new(behavior), &registry).await;
    actor.start().await.unwrap();
    actor
        .send(create_test_message(b"first".to_vec()))
        .await
        .unwrap();
    next_event(&mut entered).await;
    let mut replies = Vec::new();
    for id in ["q1", "q2"] {
        replies.push(
            asks.register(id.to_string(), TEST_TENANT, Duration::from_secs(600))
                .unwrap(),
        );
        let queued = Message {
            correlation_id: id.to_string(),
            ..create_test_message(b"ask".to_vec())
        };
        actor.send(queued).await.unwrap();
    }
    let actor = Arc::new(actor);
    let stopping = begin_stop(&actor).await;

    tokio::time::advance(MESSAGE_DRAIN_TIMEOUT + Duration::from_secs(1)).await;
    release.send(()).unwrap();
    stopping.await.unwrap();

    for mut reply in replies {
        assert_eq!(
            reply.try_recv().unwrap_err(),
            TryRecvError::Closed,
            "failed now, not at its timeout"
        );
    }
    assert!(asks.is_empty());
}

#[tokio::test(start_paused = true)]
async fn the_backlog_behind_a_cancelled_handler_is_counted_as_dropped() {
    let recorder = RegistrationRecorder::default();
    let _guard = metrics::set_default_local_recorder(&recorder);
    let held = held_actor_with_backlog("cancelled", 2).await;

    // The handler never returns: the stop cancels it after the drain plus the grace period.
    tokio::time::timeout(
        Duration::from_secs(60),
        CoreActorStateHandle::stop_actor(&*held.actor),
    )
    .await
    .expect("the stop completes although the handler never returns")
    .unwrap();

    // The two queued messages and the cancelled in-flight one, which an in-memory mailbox
    // cannot redeliver.
    assert_eq!(
        recorder.counter_sum("plexspaces_actor_drain_dropped_total", &[]),
        3
    );
    drop(held.release);
}

#[tokio::test]
async fn a_stopping_actor_hands_new_messages_back_instead_of_queueing_them() {
    let held = held_actor_with_backlog("refusing", 1).await;
    let stopping = begin_stop(&held.actor).await;

    let refused = held
        .actor
        .mailbox()
        .enqueue(create_test_message(b"late".to_vec()))
        .await;
    match refused {
        Err(plexspaces_channel::mailbox::MailboxError::Closed(returned)) => {
            assert_eq!(returned.payload, b"late")
        }
        other => panic!("expected the message back in MailboxError::Closed, got {other:?}"),
    }
    held.release.send(()).unwrap();
    stopping.await.unwrap();

    assert_eq!(
        held.handled.load(Ordering::SeqCst),
        2,
        "the refused message never reached the actor"
    );
}

#[tokio::test]
async fn terminate_runs_once_when_stops_race() {
    let terminated = Arc::new(AtomicUsize::new(0));
    let mut actor = new_actor(
        "racing",
        Box::new(CountingBehavior {
            terminated: terminated.clone(),
        }),
    )
    .await;
    actor.start().await.unwrap();

    let (first, second) = tokio::join!(
        CoreActorStateHandle::stop_actor(&actor),
        CoreActorStateHandle::stop_actor(&actor)
    );

    first.unwrap();
    second.unwrap();
    assert_eq!(terminated.load(Ordering::SeqCst), 1);
    assert_eq!(actor.state().await, ActorState::ActorStateTerminated);
}

#[tokio::test]
async fn the_state_stays_stopping_until_terminate_returns() {
    let (entered_tx, mut entered) = mpsc::unbounded_channel();
    let (release_tx, release_rx) = oneshot::channel();
    let behavior = GatedTerminate {
        entered: entered_tx,
        release: Some(release_rx),
    };
    let mut actor = new_actor("gated-stop", Box::new(behavior)).await;
    actor.start().await.unwrap();
    let actor = Arc::new(actor);
    let stopping = {
        let actor = Arc::clone(&actor);
        tokio::spawn(async move { CoreActorStateHandle::stop_actor(&*actor).await })
    };
    // The message loop has left by the time `terminate` runs; it must not have ended the
    // lifecycle on its way out.
    next_event(&mut entered).await;

    assert_eq!(actor.state().await, ActorState::ActorStateStopping);
    // A second stop does not start another teardown: it waits for the running one.
    let second = actor.runtime_handle();
    let mut joining = Box::pin(async move { second.shutdown().await });
    assert!(
        poll_once(&mut joining).await.is_none(),
        "the join waits for the held teardown"
    );
    release_tx.send(()).unwrap();
    stopping.await.unwrap().unwrap();

    assert_eq!(joining.await, ShutdownOutcome::Joined);
    assert_eq!(actor.state().await, ActorState::ActorStateTerminated);
}

/// Polls `future` once; `None` while it is pending.
async fn poll_once<F: std::future::Future + Unpin>(future: &mut F) -> Option<F::Output> {
    std::future::poll_fn(|cx| match std::pin::Pin::new(&mut *future).poll(cx) {
        std::task::Poll::Ready(output) => std::task::Poll::Ready(Some(output)),
        std::task::Poll::Pending => std::task::Poll::Ready(None),
    })
    .await
}

#[tokio::test(start_paused = true)]
async fn a_caller_that_gives_up_waiting_does_not_cut_the_teardown_short() {
    let (entered_tx, mut entered) = mpsc::unbounded_channel();
    let (release_tx, release_rx) = oneshot::channel();
    let behavior = GatedTerminate {
        entered: entered_tx,
        release: Some(release_rx),
    };
    let mut actor = new_actor("impatient", Box::new(behavior)).await;
    actor.start().await.unwrap();
    let actor = Arc::new(actor);

    // The caller's budget is shorter than the held `terminate` hook; its future is dropped.
    let gave_up = tokio::time::timeout(
        Duration::from_secs(1),
        CoreActorStateHandle::stop_actor(&*actor),
    )
    .await;
    let _elapsed: tokio::time::error::Elapsed = gave_up.expect_err("the caller timed out");
    next_event(&mut entered).await;
    assert_eq!(
        actor.state().await,
        ActorState::ActorStateStopping,
        "the teardown is still running"
    );

    let second = actor.runtime_handle();
    let mut joining = Box::pin(async move { second.shutdown().await });
    assert!(poll_once(&mut joining).await.is_none());
    release_tx.send(()).unwrap();

    assert_eq!(joining.await, ShutdownOutcome::Joined);
    assert_eq!(
        actor.state().await,
        ActorState::ActorStateTerminated,
        "the hooks after `terminate` ran and the actor ended Terminated although the first caller left"
    );
}

#[tokio::test]
async fn an_actor_whose_owner_is_dropped_without_a_stop_still_runs_its_teardown() {
    let terminated = Arc::new(AtomicUsize::new(0));
    let mut actor = new_actor(
        "orphaned",
        Box::new(CountingBehavior {
            terminated: terminated.clone(),
        }),
    )
    .await;
    let handle = actor.start().await.unwrap();

    // The only sender of the loop's shutdown channel goes with the instance.
    drop(actor);

    tokio::time::timeout(Duration::from_secs(10), handle)
        .await
        .expect("the loop ends once nothing can stop it")
        .expect("the loop returned normally");
    assert_eq!(
        terminated.load(Ordering::SeqCst),
        1,
        "the terminate hook ran"
    );
}

#[tokio::test]
async fn asks_queued_when_the_owner_is_dropped_fail_at_once() {
    use tokio::sync::oneshot::error::TryRecvError;
    let registry = test_registry().await;
    let asks = registry.pending_asks_handle();
    let terminated = Arc::new(AtomicUsize::new(0));
    let mut actor = registered_actor(
        "orphaned-asks",
        Box::new(CountingBehavior { terminated }),
        &registry,
    )
    .await;
    let handle = actor.start().await.unwrap();
    // The loop task has not run yet (single-threaded runtime), so these stay queued.
    let mut reply = asks
        .register("o1".to_string(), TEST_TENANT, Duration::from_secs(600))
        .unwrap();
    actor
        .send(Message {
            correlation_id: "o1".to_string(),
            ..create_test_message(b"ask".to_vec())
        })
        .await
        .unwrap();

    drop(actor);
    tokio::time::timeout(Duration::from_secs(10), handle)
        .await
        .unwrap()
        .unwrap();

    assert_eq!(reply.try_recv().unwrap_err(), TryRecvError::Closed);
    assert!(asks.is_empty());
}

#[tokio::test]
async fn links_hear_an_error_not_a_shutdown_when_the_owner_is_dropped() {
    let terminated = Arc::new(AtomicUsize::new(0));
    let mut actor = new_actor("orphaned-reason", Box::new(CountingBehavior { terminated })).await;
    let handle = actor.start().await.unwrap();
    let exit_reason = actor.exit_reason();

    drop(actor);
    tokio::time::timeout(Duration::from_secs(10), handle)
        .await
        .unwrap()
        .unwrap();

    assert_eq!(
        *exit_reason.read().await,
        Some(crate::ExitReason::Error("owner dropped".to_string()))
    );
}

#[tokio::test]
async fn stop_before_start_does_nothing() {
    let terminated = Arc::new(AtomicUsize::new(0));
    let mut actor = new_actor(
        "never-started",
        Box::new(CountingBehavior {
            terminated: terminated.clone(),
        }),
    )
    .await;

    actor.stop().await.unwrap();

    assert_eq!(terminated.load(Ordering::SeqCst), 0);
    assert_eq!(
        actor.runtime_handle().shutdown().await,
        ShutdownOutcome::Skipped
    );
    assert_eq!(actor.state().await, ActorState::ActorStateCreating);
}

#[tokio::test(start_paused = true)]
async fn a_handler_that_outlives_the_grace_period_is_cancelled_and_its_message_nacked() {
    let (entered_tx, mut entered) = mpsc::unbounded_channel();
    let finished = Arc::new(AtomicBool::new(false));
    let behavior = HoldingHandler {
        entered: entered_tx,
        release: None,
        finished: Arc::clone(&finished),
    };
    let mut actor = new_actor("stuck", Box::new(behavior)).await;
    let handle = actor.start().await.unwrap();
    actor
        .send(create_test_message(b"block".to_vec()))
        .await
        .unwrap();
    next_event(&mut entered).await;

    // Virtual time: the five second grace costs nothing.
    tokio::time::timeout(Duration::from_secs(60), actor.stop())
        .await
        .expect("stop completes even though the handler never returns")
        .unwrap();

    assert_eq!(actor.state().await, ActorState::ActorStateTerminated);
    handle
        .await
        .expect("the loop returned on its own after cancelling the handler");
    assert!(
        !finished.load(Ordering::SeqCst),
        "the handler was cancelled, not completed"
    );
    assert_eq!(
        actor.mailbox().get_stats().total_dropped,
        1,
        "the in-flight message was nacked"
    );
}

#[tokio::test]
async fn an_aborted_loop_does_not_leave_its_message_counted_as_in_flight() {
    let (entered_tx, mut entered) = mpsc::unbounded_channel();
    let finished = Arc::new(AtomicBool::new(false));
    let behavior = HoldingHandler {
        entered: entered_tx,
        release: None,
        finished,
    };
    let mut actor = new_actor("aborted", Box::new(behavior)).await;
    let handle = actor.start().await.unwrap();
    actor
        .send(create_test_message(b"block".to_vec()))
        .await
        .unwrap();
    next_event(&mut entered).await;
    assert_eq!(actor.mailbox().in_flight(), 1, "the handler is running");

    handle.abort();
    assert!(handle.await.expect_err("aborted").is_cancelled());

    assert_eq!(
        actor.mailbox().in_flight(),
        0,
        "the abort ended the count the flush waits for"
    );
}

#[tokio::test]
async fn a_handler_that_finishes_inside_the_grace_period_completes_and_is_not_nacked() {
    let (entered_tx, mut entered) = mpsc::unbounded_channel();
    let (release_tx, release_rx) = oneshot::channel();
    let finished = Arc::new(AtomicBool::new(false));
    let behavior = HoldingHandler {
        entered: entered_tx,
        release: Some(release_rx),
        finished: Arc::clone(&finished),
    };
    let mut actor = new_actor("slow", Box::new(behavior)).await;
    actor.start().await.unwrap();
    actor
        .send(create_test_message(b"work".to_vec()))
        .await
        .unwrap();
    next_event(&mut entered).await;
    let actor = Arc::new(actor);
    let stopping = {
        let actor = Arc::clone(&actor);
        tokio::spawn(async move { CoreActorStateHandle::stop_actor(&*actor).await })
    };

    release_tx.send(()).unwrap();
    stopping.await.unwrap().unwrap();

    assert!(
        finished.load(Ordering::SeqCst),
        "the handler ran to completion"
    );
    assert_eq!(actor.mailbox().get_stats().total_dropped, 0);
    assert_eq!(actor.state().await, ActorState::ActorStateTerminated);
}

#[tokio::test]
async fn the_registry_stop_path_runs_the_whole_teardown() {
    let recorder = RegistrationRecorder::default();
    let _guard = metrics::set_default_local_recorder(&recorder);
    let mut actor = new_actor("metered", Box::new(MockBehavior::new())).await;
    actor.attach_facet(durability_facet().await).await.unwrap();
    actor.start().await.unwrap();
    assert_running_with_durability(&actor).await;

    CoreActorStateHandle::stop_actor(&actor).await.unwrap();

    assert_torn_down(&actor, &recorder, "shutdown").await;
}

#[tokio::test]
async fn a_failing_terminate_is_counted_and_the_teardown_continues() {
    let recorder = RegistrationRecorder::default();
    let _guard = metrics::set_default_local_recorder(&recorder);
    let mut actor = new_actor("failing-terminate", Box::new(FailingTerminate)).await;
    actor.attach_facet(durability_facet().await).await.unwrap();
    actor.start().await.unwrap();

    actor.stop().await.unwrap();

    assert_eq!(
        recorder.counter_sum(
            "plexspaces_actor_terminate_errors_total",
            &[("reason", "BehaviorError")]
        ),
        1
    );
    assert_torn_down(&actor, &recorder, "shutdown").await;
}

#[tokio::test]
async fn stopping_flushes_a_durable_mailbox() {
    let id = runtime_actor_id("durable-stop");
    let mut actor = actor_with_mailbox(
        "durable-stop",
        Box::new(MockBehavior::new()),
        durable_mailbox(&id).await,
    )
    .await;
    actor.start().await.unwrap();

    actor.stop().await.unwrap();

    let refused = actor.send(create_test_message(b"late".to_vec())).await;
    assert!(
        matches!(refused, Err(ActorError::MailboxError(_))),
        "a stopped durable actor accepts no more messages"
    );
}

#[tokio::test]
async fn an_actor_cannot_be_started_twice() {
    let mut actor = new_actor("twice", Box::new(MockBehavior::new())).await;
    actor.start().await.unwrap();
    actor.stop().await.unwrap();

    let restarted = actor.start().await;

    assert!(matches!(restarted, Err(ActorError::InvalidState(_))));
}
