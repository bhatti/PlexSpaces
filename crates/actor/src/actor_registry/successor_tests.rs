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

//! Mail refused by a draining virtual actor: the sender does not wait for the teardown, and the
//! message reaches the next incarnation in order.

use std::sync::atomic::Ordering;
use std::sync::Arc;

use async_trait::async_trait;
use metrics_util::debugging::{DebugValue, DebuggingRecorder};
use plexspaces_proto::common::v1::Message;
use plexspaces_test_utils::wait::{wait_until, HANG_GUARD};
use tokio::sync::{oneshot, RwLock};

use super::tenancy_tests::{
    counter_id, ctx, fixture, message, register_counter_type, Fixture, RecordingSender,
};
use super::termination_watch::WatchedActor;
use super::{ActorRegistrationParams, ActorRegistryError};
use crate::virtual_actor_manager::MAX_PENDING_MESSAGES_PER_INSTANCE;
use crate::{ActorRefError, MessageSender, RequestContext};

const TENANT: &str = "tenant-a";

/// Sender of an incarnation that is draining for a graceful stop: it hands every message back.
struct DrainingSender;

#[async_trait]
impl MessageSender for DrainingSender {
    async fn tell(
        &self,
        _ctx: &RequestContext,
        message: Message,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        Err(Box::new(ActorRefError::ActorStopping(Box::new(message))))
    }

    fn tenant_id(&self) -> Option<&str> {
        Some(TENANT)
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// A fixture whose virtual actor has a draining incarnation registered.
async fn draining_actor() -> Fixture {
    let f = fixture().await;
    register_counter_type(&f.manager, TENANT, "1").await;
    f.registry
        .register_actor(
            &ctx(TENANT),
            ActorRegistrationParams {
                actor_id: counter_id(),
                sender: Arc::new(DrainingSender),
                actor_type: "counter".to_string(),
                config: None,
                instance: None,
                behavior_kind: None,
            },
        )
        .await
        .unwrap();
    f
}

/// Arms the termination watcher of the draining incarnation on `task`: the teardown (which
/// unregisters the incarnation) runs when `task` ends.
async fn watch_incarnation(f: &Fixture, task: tokio::task::JoinHandle<()>) {
    f.registry
        .watch_actor_termination(WatchedActor {
            scope: ctx(TENANT),
            actor_id: counter_id(),
            join_handle: task,
            exit_reason: Arc::new(RwLock::new(None)),
        })
        .await;
}

/// The messages the next incarnation (the factory's sender) received, in order; empty while
/// the old incarnation is still the registered one.
async fn received_by_live_incarnation(f: &Fixture) -> Vec<String> {
    let Some(sender) = f.registry.lookup_actor(&ctx(TENANT), &counter_id()).await else {
        return Vec::new();
    };
    let received = match sender.as_any().downcast_ref::<RecordingSender>() {
        Some(recording) => recording.received.lock().unwrap().clone(),
        None => Vec::new(),
    };
    received
}

#[tokio::test]
async fn a_refused_sender_returns_at_once_and_the_mail_reaches_the_next_incarnation_in_order() {
    let f = draining_actor().await;
    let (finish_drain, drained) = oneshot::channel::<()>();
    watch_incarnation(
        &f,
        tokio::spawn(async move {
            drained.await.ok();
        }),
    )
    .await;

    // The old incarnation is still draining: none of these may wait for its teardown.
    for id in ["m1", "m2", "m3"] {
        f.registry
            .tell(&ctx(TENANT), &counter_id(), message(id))
            .await
            .unwrap();
    }
    assert!(
        f.factory.activations.lock().unwrap().is_empty(),
        "no new incarnation before the old one is gone"
    );

    finish_drain.send(()).unwrap();
    assert!(
        wait_until(HANG_GUARD, || async {
            f.factory.activations.lock().unwrap().len() == 1
        })
        .await,
        "the next incarnation is activated once the old one is gone"
    );
    assert!(
        wait_until(HANG_GUARD, || async {
            received_by_live_incarnation(&f).await.len() == 3
        })
        .await,
        "no message is lost"
    );
    assert_eq!(received_by_live_incarnation(&f).await, ["m1", "m2", "m3"]);
}

#[tokio::test]
async fn a_handler_of_the_draining_actor_that_sends_to_itself_does_not_wait_for_its_own_teardown() {
    let f = draining_actor().await;
    // The teardown of the old incarnation waits for this handler, which sends to the actor it
    // belongs to. Were the send to wait for the teardown, neither would ever finish.
    let handler = {
        let registry = Arc::clone(&f.registry);
        tokio::spawn(async move {
            registry
                .tell(&ctx(TENANT), &counter_id(), message("self-tell"))
                .await
                .unwrap();
        })
    };
    watch_incarnation(&f, handler).await;

    assert!(
        wait_until(HANG_GUARD, || async {
            f.factory.pending_delivered.load(Ordering::SeqCst) == 1
        })
        .await,
        "the self-sent message was delivered to the new incarnation"
    );
    assert_eq!(received_by_live_incarnation(&f).await, ["self-tell"]);
}

#[tokio::test]
async fn the_mail_waiting_for_a_successor_is_bounded_per_actor() {
    let f = draining_actor().await;
    let (finish_drain, drained) = oneshot::channel::<()>();
    watch_incarnation(
        &f,
        tokio::spawn(async move {
            drained.await.ok();
        }),
    )
    .await;

    for n in 0..MAX_PENDING_MESSAGES_PER_INSTANCE {
        f.registry
            .tell(&ctx(TENANT), &counter_id(), message(&format!("m{n}")))
            .await
            .unwrap();
    }
    let overflow = f
        .registry
        .tell(&ctx(TENANT), &counter_id(), message("one-too-many"))
        .await
        .unwrap_err();
    assert!(
        matches!(overflow, ActorRegistryError::SendFailed(_)),
        "{overflow}"
    );

    finish_drain.send(()).unwrap();
    assert!(
        wait_until(HANG_GUARD, || async {
            received_by_live_incarnation(&f).await.len() == MAX_PENDING_MESSAGES_PER_INSTANCE
        })
        .await,
        "every message that was accepted is delivered"
    );
    let received = received_by_live_incarnation(&f).await;
    assert_eq!(received.first().map(String::as_str), Some("m0"));
    assert_eq!(received.last().map(String::as_str), Some("m999"));
    assert!(!received.iter().any(|id| id == "one-too-many"));
}

#[tokio::test]
async fn mail_for_an_actor_that_never_stops_refusing_is_dropped_and_counted() {
    let recorder = DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    let _guard = metrics::set_default_local_recorder(&recorder);
    // No termination watcher: the old incarnation never leaves, so the hand-over cannot make
    // progress.
    let f = draining_actor().await;

    f.registry
        .tell(&ctx(TENANT), &counter_id(), message("stuck"))
        .await
        .unwrap();

    let abandoned = || {
        snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .filter(|(key, ..)| {
                key.key().name() == "plexspaces_actor_messages_failed_total"
                    && key
                        .key()
                        .labels()
                        .any(|l| l.key() == "reason" && l.value() == "successor_abandoned")
            })
            .map(|(_, _, _, value)| match value {
                DebugValue::Counter(count) => count,
                _ => 0,
            })
            .sum::<u64>()
    };
    assert!(
        wait_until(HANG_GUARD, || async { abandoned() == 1 }).await,
        "the stuck message is counted"
    );
    assert!(!f.manager.has_pending_messages(&ctx(TENANT), &counter_id()));
    assert!(f.factory.activations.lock().unwrap().is_empty());
}
