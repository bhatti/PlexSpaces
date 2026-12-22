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

//! Tests of the state predicates and transitions, diagnostics and the loop control handle.

use tokio::sync::{mpsc, watch, Notify, RwLock};

use super::common::*;
use super::recorder::RegistrationRecorder;
use crate::actor_instance::message_loop::LoopExitGuard;
use crate::actor_instance::metrics::ActorLabels;
use crate::actor_instance::state::{
    begin_transition, can_start, can_stop, state_label, transition, ActorDiagnostics, LoopHandle,
    LoopStop, ShutdownSignal,
};

const ALL_STATES: [ActorState; 10] = [
    ActorState::ActorStateUnspecified,
    ActorState::ActorStateCreating,
    ActorState::ActorStateActivating,
    ActorState::ActorStateActive,
    ActorState::ActorStateInactive,
    ActorState::ActorStateStopping,
    ActorState::ActorStateDeactivating,
    ActorState::ActorStateMigrating,
    ActorState::ActorStateTerminated,
    ActorState::ActorStateFailed,
];

fn labels() -> ActorLabels {
    let context = ActorContext::new(
        "node".to_string(),
        "tenant".to_string(),
        "ns".to_string(),
        Arc::new(crate::TestServiceLocatorStub::new()),
        None,
    );
    ActorLabels::new(&context)
}

#[test]
fn only_a_created_actor_can_start() {
    for state in ALL_STATES {
        assert_eq!(
            can_start(&state),
            state == ActorState::ActorStateCreating,
            "{state:?}"
        );
    }
}

#[test]
fn only_an_active_or_inactive_actor_can_stop() {
    for state in ALL_STATES {
        let expected = matches!(
            &state,
            ActorState::ActorStateActive | ActorState::ActorStateInactive
        );
        assert_eq!(can_stop(&state), expected, "{state:?}");
    }
}

#[test]
fn every_state_has_its_own_metric_label() {
    let mut names: Vec<&str> = ALL_STATES.iter().map(state_label).collect();
    names.sort_unstable();
    names.dedup();
    assert_eq!(names.len(), ALL_STATES.len());
    assert_eq!(state_label(&ActorState::ActorStateActive), "Active");
}

#[tokio::test]
async fn a_transition_is_recorded_under_the_state_the_actor_was_really_in() {
    let recorder = RegistrationRecorder::default();
    let _guard = metrics::set_default_local_recorder(&recorder);
    let state = RwLock::new(ActorState::ActorStateActive);

    transition(&state, &labels(), ActorState::ActorStateStopping).await;

    assert_eq!(*state.read().await, ActorState::ActorStateStopping);
    assert_eq!(
        recorder.transitions(),
        vec![("Active".to_string(), "Stopping".to_string())]
    );
}

#[tokio::test]
async fn a_refused_transition_changes_nothing_and_reports_the_blocking_state() {
    let recorder = RegistrationRecorder::default();
    let _guard = metrics::set_default_local_recorder(&recorder);
    let state = RwLock::new(ActorState::ActorStateStopping);

    let refused =
        begin_transition(&state, &labels(), can_stop, ActorState::ActorStateStopping).await;
    assert_eq!(refused, Err(ActorState::ActorStateStopping));
    assert!(recorder.transitions().is_empty());

    *state.write().await = ActorState::ActorStateActive;
    let allowed =
        begin_transition(&state, &labels(), can_stop, ActorState::ActorStateStopping).await;
    assert_eq!(allowed, Ok(()));
    assert_eq!(
        recorder.transitions(),
        vec![("Active".to_string(), "Stopping".to_string())]
    );
}

#[test]
fn a_new_actor_is_idle_for_exactly_the_time_since_creation() {
    let epoch = std::time::Instant::now();
    let diagnostics = ActorDiagnostics::new_at(epoch);

    assert_eq!(diagnostics.since_last_message_at(epoch), Duration::ZERO);
    assert_eq!(
        diagnostics.since_last_message_at(epoch + Duration::from_secs(12)),
        Duration::from_secs(12)
    );
}

#[test]
fn a_message_resets_the_idle_time() {
    let epoch = std::time::Instant::now();
    let diagnostics = ActorDiagnostics::new_at(epoch);

    diagnostics.touch_at(epoch + Duration::from_secs(5));

    assert_eq!(
        diagnostics.since_last_message_at(epoch + Duration::from_secs(12)),
        Duration::from_secs(7)
    );
}

#[test]
fn idle_time_never_goes_negative() {
    let epoch = std::time::Instant::now();
    let diagnostics = ActorDiagnostics::new_at(epoch);
    diagnostics.touch_at(epoch + Duration::from_secs(5));

    assert_eq!(
        diagnostics.since_last_message_at(epoch + Duration::from_secs(3)),
        Duration::ZERO
    );
}

#[tokio::test]
async fn an_actor_idle_past_the_threshold_is_reported_stuck_until_it_handles_a_message() {
    let actor = new_actor("idle", Box::new(MockBehavior::new())).await;
    let epoch = actor.diagnostics.epoch();
    assert!(actor.health_at(epoch + Duration::from_secs(1)).is_healthy());

    let stuck = actor.health_at(epoch + Duration::from_secs(3600));
    assert!(!stuck.is_healthy());

    actor
        .diagnostics
        .touch_at(epoch + Duration::from_secs(3600));
    assert!(actor
        .health_at(epoch + Duration::from_secs(3601))
        .is_healthy());
}

fn loop_handle(
    task: tokio::task::AbortHandle,
) -> (
    LoopHandle,
    mpsc::Receiver<ShutdownSignal>,
    watch::Sender<bool>,
) {
    let (shutdown_tx, shutdown_rx) = mpsc::channel(1);
    let (done_tx, done_rx) = watch::channel(false);
    (
        LoopHandle::new(task, shutdown_tx, Arc::new(Notify::new()), done_rx),
        shutdown_rx,
        done_tx,
    )
}

#[tokio::test]
async fn a_loop_that_exits_on_the_signal_is_not_cancelled_or_aborted() {
    let (shutdown_tx, mut shutdown_rx) = mpsc::channel(1);
    let (done_tx, done_rx) = watch::channel(false);
    let exit = LoopExitGuard::new(done_tx);
    let task = tokio::spawn(async move {
        let _exit = exit;
        shutdown_rx.recv().await;
    });
    let handle = LoopHandle::new(
        task.abort_handle(),
        shutdown_tx,
        Arc::new(Notify::new()),
        done_rx,
    );

    handle.signal_shutdown(tokio::time::Instant::now());

    assert_eq!(
        handle.stop(EVENT_TIMEOUT, EVENT_TIMEOUT).await,
        LoopStop::Exited
    );
    task.await.expect("the loop returned on its own");
}

#[tokio::test(start_paused = true)]
async fn a_loop_that_reacts_to_cancellation_after_the_grace_period_is_not_aborted() {
    let (shutdown_tx, _shutdown_rx) = mpsc::channel(1);
    let (done_tx, done_rx) = watch::channel(false);
    let cancel = Arc::new(Notify::new());
    let exit = LoopExitGuard::new(done_tx);
    let task = tokio::spawn({
        let cancel = Arc::clone(&cancel);
        async move {
            let _exit = exit;
            cancel.notified().await;
        }
    });
    let handle = LoopHandle::new(task.abort_handle(), shutdown_tx, cancel, done_rx);

    assert_eq!(
        handle
            .stop(Duration::from_secs(5), Duration::from_secs(5))
            .await,
        LoopStop::Cancelled
    );

    task.await
        .expect("the loop returned on its own after the cancellation");
}

#[tokio::test(start_paused = true)]
async fn a_loop_that_ignores_signal_and_cancellation_is_aborted() {
    let (done_tx, done_rx) = watch::channel(false);
    let (shutdown_tx, _shutdown_rx) = mpsc::channel(1);
    let exit = LoopExitGuard::new(done_tx);
    let task = tokio::spawn(async move {
        let _exit = exit;
        std::future::pending::<()>().await;
    });
    let handle = LoopHandle::new(
        task.abort_handle(),
        shutdown_tx,
        Arc::new(Notify::new()),
        done_rx,
    );

    assert_eq!(
        handle
            .stop(Duration::from_secs(5), Duration::from_secs(5))
            .await,
        LoopStop::Aborted
    );

    assert!(task.await.expect_err("aborted").is_cancelled());
}

#[tokio::test]
async fn a_dropped_completion_sender_counts_as_exited() {
    let task = tokio::spawn(std::future::pending::<()>());
    let (handle, _shutdown_rx, done_tx) = loop_handle(task.abort_handle());
    drop(done_tx);

    assert_eq!(
        handle.stop(EVENT_TIMEOUT, EVENT_TIMEOUT).await,
        LoopStop::Exited
    );
    task.abort();
}

#[tokio::test]
async fn repeated_shutdown_signals_queue_exactly_one() {
    let task = tokio::spawn(std::future::pending::<()>());
    let (handle, mut shutdown_rx, _done_tx) = loop_handle(task.abort_handle());

    let deadline = tokio::time::Instant::now();
    handle.signal_shutdown(deadline);
    handle.signal_shutdown(deadline);
    handle.signal_shutdown(deadline);

    assert!(shutdown_rx.try_recv().is_ok());
    assert_eq!(
        shutdown_rx.try_recv().unwrap_err(),
        tokio::sync::mpsc::error::TryRecvError::Empty,
        "the extra signals were dropped, not queued"
    );
    task.abort();
}

#[tokio::test]
async fn the_exit_guard_reports_completion_when_the_task_is_aborted() {
    let (done_tx, mut done_rx) = watch::channel(false);
    // Captured, not created inside the task: the guard must report even if the task is aborted
    // before it is first polled.
    let exit = LoopExitGuard::new(done_tx);
    let task = tokio::spawn(async move {
        let _exit = exit;
        std::future::pending::<()>().await;
    });
    task.abort();

    tokio::time::timeout(EVENT_TIMEOUT, done_rx.wait_for(|finished| *finished))
        .await
        .expect("completion is reported")
        .expect("sender alive until the guard drops");
}
