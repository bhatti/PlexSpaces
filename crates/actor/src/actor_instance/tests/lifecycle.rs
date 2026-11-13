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

//! Start, stop and lifecycle-state tests: which state each hook runs in, which transitions are
//! recorded, and how start and stop interleave.

use std::sync::OnceLock;

use tokio::sync::{mpsc, oneshot, RwLock};

use super::common::*;
use super::recorder::RegistrationRecorder;
use crate::actor_instance::shutdown::ShutdownOutcome;

/// Behavior that reports the lifecycle state each of its hooks runs in.
struct ProbeBehavior {
    /// The instance's state cell, filled in once the instance exists.
    state: Arc<OnceLock<Arc<RwLock<ActorState>>>>,
    hooks: mpsc::UnboundedSender<(&'static str, ActorState)>,
}

impl ProbeBehavior {
    async fn report(&self, hook: &'static str) {
        let state = self.state.get().expect("state cell set before start").read().await.clone();
        let _ = self.hooks.send((hook, state));
    }
}

#[async_trait]
impl crate::Actor for ProbeBehavior {
    async fn init(&mut self, _ctx: &ActorContext) -> Result<(), ActorError> {
        self.report("init").await;
        Ok(())
    }

    async fn on_facets_ready(&mut self, _ctx: &ActorContext) -> Result<(), ActorError> {
        self.report("on_facets_ready").await;
        Ok(())
    }

    async fn handle_message(&mut self, _ctx: &ActorContext, _message: Message) -> Result<(), BehaviorError> {
        self.report("handle_message").await;
        Ok(())
    }

    async fn on_facets_detaching(&mut self, _ctx: &ActorContext, _reason: &crate::ExitReason) -> Result<(), ActorError> {
        self.report("on_facets_detaching").await;
        Ok(())
    }

    async fn terminate(&mut self, _ctx: &ActorContext, _reason: &crate::ExitReason) -> Result<(), ActorError> {
        self.report("terminate").await;
        Ok(())
    }

    fn behavior_type(&self) -> crate::BehaviorType {
        crate::BehaviorType::GenServer
    }
}

/// Behavior whose `init` fails.
struct FailingInit;

#[async_trait]
impl crate::Actor for FailingInit {
    async fn init(&mut self, _ctx: &ActorContext) -> Result<(), ActorError> {
        Err(ActorError::BehaviorError("database unreachable".to_string()))
    }

    async fn handle_message(&mut self, _ctx: &ActorContext, _message: Message) -> Result<(), BehaviorError> {
        Ok(())
    }

    fn behavior_type(&self) -> crate::BehaviorType {
        crate::BehaviorType::GenServer
    }
}

/// Behavior whose `init` reports that it started and then waits for the test to let it finish.
struct GatedInit {
    entered: mpsc::UnboundedSender<()>,
    release: Option<oneshot::Receiver<()>>,
}

#[async_trait]
impl crate::Actor for GatedInit {
    async fn init(&mut self, _ctx: &ActorContext) -> Result<(), ActorError> {
        let _ = self.entered.send(());
        if let Some(release) = self.release.take() {
            let _ = release.await;
        }
        Ok(())
    }

    async fn handle_message(&mut self, _ctx: &ActorContext, _message: Message) -> Result<(), BehaviorError> {
        Ok(())
    }

    fn behavior_type(&self) -> crate::BehaviorType {
        crate::BehaviorType::GenServer
    }
}

#[tokio::test]
async fn each_hook_runs_in_its_documented_state() {
    let (hooks_tx, mut hooks) = mpsc::unbounded_channel();
    let state_cell = Arc::new(OnceLock::new());
    let behavior = ProbeBehavior { state: Arc::clone(&state_cell), hooks: hooks_tx };
    let mut actor = new_actor("probed", Box::new(behavior)).await;
    assert!(state_cell.set(Arc::clone(&actor.state)).is_ok());
    assert_eq!(actor.state().await, ActorState::ActorStateCreating);

    actor.start().await.unwrap();
    actor.send(create_test_message(b"work".to_vec())).await.unwrap();
    // Mailbox order: the message is handled before the shutdown signal can win.
    let mut seen = Vec::new();
    for _ in 0..3 {
        seen.push(next_event(&mut hooks).await);
    }
    actor.stop().await.unwrap();
    for _ in 0..2 {
        seen.push(next_event(&mut hooks).await);
    }

    assert_eq!(
        seen,
        vec![
            ("init", ActorState::ActorStateActivating),
            ("on_facets_ready", ActorState::ActorStateActivating),
            ("handle_message", ActorState::ActorStateActive),
            ("on_facets_detaching", ActorState::ActorStateStopping),
            ("terminate", ActorState::ActorStateStopping),
        ]
    );
    assert_eq!(actor.state().await, ActorState::ActorStateTerminated);
}

#[tokio::test]
async fn a_full_lifecycle_records_each_transition_once_with_its_real_states() {
    let recorder = RegistrationRecorder::default();
    let _guard = metrics::set_default_local_recorder(&recorder);
    let mut actor = new_actor("metered-lifecycle", Box::new(MockBehavior::new())).await;

    actor.start().await.unwrap();
    actor.stop().await.unwrap();

    let expected: Vec<(String, String)> = [
        ("Creating", "Activating"),
        ("Activating", "Active"),
        ("Active", "Stopping"),
        ("Stopping", "Deactivating"),
        ("Deactivating", "Terminated"),
    ]
    .into_iter()
    .map(|(from, to)| (from.to_string(), to.to_string()))
    .collect();
    assert_eq!(recorder.transitions(), expected);
}

#[tokio::test]
async fn a_failing_init_leaves_the_actor_failed_with_the_cause() {
    let recorder = RegistrationRecorder::default();
    let _guard = metrics::set_default_local_recorder(&recorder);
    let mut actor = new_actor("failing-init", Box::new(FailingInit)).await;

    let started = actor.start().await;

    assert!(matches!(started, Err(ActorError::BehaviorError(_))));
    assert_eq!(actor.state().await, ActorState::ActorStateFailed);
    assert!(actor.error_message().await.contains("database unreachable"));
    let expected = vec![
        ("Creating".to_string(), "Activating".to_string()),
        ("Activating".to_string(), "Failed".to_string()),
    ];
    assert_eq!(recorder.transitions(), expected);
    assert_eq!(recorder.counter_sum("plexspaces_actor_init_total", &[("outcome", "failure")]), 1);
    assert_eq!(recorder.counter_sum("plexspaces_actor_init_errors_total", &[("reason", "BehaviorError")]), 1);
    // A failed actor has nothing to stop.
    actor.stop().await.unwrap();
    assert_eq!(actor.state().await, ActorState::ActorStateFailed);
}

#[tokio::test]
async fn a_stop_that_arrives_while_the_actor_is_starting_does_nothing() {
    let (entered_tx, mut entered) = mpsc::unbounded_channel();
    let (release_tx, release_rx) = oneshot::channel();
    let behavior = GatedInit { entered: entered_tx, release: Some(release_rx) };
    let mut actor = new_actor("starting", Box::new(behavior)).await;
    let early_stop = actor.runtime_handle();
    let starting = tokio::spawn(async move {
        actor.start().await.expect("start");
        actor
    });
    next_event(&mut entered).await;

    assert_eq!(early_stop.shutdown().await, ShutdownOutcome::Skipped);
    release_tx.send(()).unwrap();
    let actor = starting.await.unwrap();

    assert_eq!(actor.state().await, ActorState::ActorStateActive, "the skipped stop left the start alone");
    CoreActorStateHandle::stop_actor(&actor).await.unwrap();
    assert_eq!(actor.state().await, ActorState::ActorStateTerminated);
}

#[tokio::test]
async fn test_actor_handle_stop_actor_runs_terminate() {
    let terminated = Arc::new(AtomicBool::new(false));
    let mut actor = new_actor("test-stop-handle", Box::new(TerminateTrackingBehavior { terminated: terminated.clone() })).await;
    actor.start().await.unwrap();

    CoreActorStateHandle::stop_actor(&actor).await.unwrap();

    assert!(terminated.load(Ordering::SeqCst));
    assert_eq!(actor.state().await, ActorState::ActorStateTerminated);
}

#[tokio::test]
async fn test_start_already_active_error() {
    let mut actor = new_actor("started-twice", Box::new(MockBehavior::new())).await;
    actor.start().await.unwrap();

    let result = actor.start().await;

    assert!(matches!(result, Err(ActorError::InvalidState(_))));
    assert_eq!(actor.state().await, ActorState::ActorStateActive, "the refused start changed nothing");
}

#[tokio::test]
async fn test_stop_already_stopped() {
    let terminated = Arc::new(AtomicBool::new(false));
    let mut actor = new_actor("stopped-twice", Box::new(TerminateTrackingBehavior { terminated: terminated.clone() })).await;
    actor.start().await.unwrap();
    actor.stop().await.unwrap();
    terminated.store(false, Ordering::SeqCst);

    actor.stop().await.unwrap();

    assert!(!terminated.load(Ordering::SeqCst), "the second stop ran no hook");
    assert_eq!(actor.runtime_handle().shutdown().await, ShutdownOutcome::Skipped);
    assert_eq!(actor.state().await, ActorState::ActorStateTerminated);
}

#[tokio::test]
async fn test_send_message() {
    let actor = new_actor("test-actor", Box::new(MockBehavior::new())).await;

    actor.send(create_test_message(b"test message".to_vec())).await.unwrap();

    assert_eq!(actor.mailbox().size(), 1);
}

#[tokio::test]
async fn test_actor_id_getter() {
    let actor = new_actor("test-actor-123", Box::new(MockBehavior::new())).await;

    assert_eq!(actor.id(), &runtime_actor_id("test-actor-123"));
}
