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

//! Checkpoint restore across restarts of durable and non-durable actors.

use plexspaces_journaling::{DurabilityFacet, JournalStorage, SqliteJournalStorage};
use tokio::sync::RwLock;

use super::common::*;
use crate::BehaviorType;

/// Counter state the actor publishes after every change.
type Observed = Arc<RwLock<i32>>;

async fn journal() -> Arc<dyn JournalStorage> {
    Arc::new(
        SqliteJournalStorage::new(":memory:")
            .await
            .expect("sqlite durability storage"),
    )
}

/// One incarnation of the counting actor `id`, started, with a durability facet over `storage`
/// when one is given.
async fn start_incarnation(
    id: &ActorId,
    kind: &BehaviorType,
    observed: &Observed,
    storage: Option<&Arc<dyn JournalStorage>>,
) -> ActorInstance {
    let behavior = CheckpointTrackingBehavior {
        count: 0,
        observed_count: observed.clone(),
        behavior_type: kind.clone(),
    };
    let mailbox = default_mailbox(id).await;
    let namespace = TEST_NAMESPACE.to_string();
    let mut actor = actor_with_default_service_locator(
        id.clone(),
        Box::new(behavior),
        mailbox,
        TEST_TENANT.to_string(),
        namespace,
    )
    .await;
    if let Some(storage) = storage {
        let config = serde_json::json!({
            "checkpoint_interval": 1,
            "replay_on_activation": true,
            "state_schema_version": 1
        });
        let facet = DurabilityFacet::new(storage.clone(), config, 50);
        actor
            .attach_facet(Box::new(facet))
            .await
            .expect("attach durability facet");
    }
    actor.start().await.unwrap();
    actor
}

/// Sends one increment and waits until the actor published `expected`.
async fn increment_until(actor: &ActorInstance, observed: &Observed, expected: i32) {
    actor
        .send(create_test_message(b"inc".to_vec()))
        .await
        .unwrap();
    wait_for_count(observed, expected).await;
}

/// Counts to two in a first incarnation, stops it, starts a second incarnation of the same actor
/// over the same journal, sends it one increment and waits until it publishes `expected`: 3 when
/// it resumed from the checkpoint, 1 when it started fresh.
async fn assert_count_after_restart(name: &str, kind: BehaviorType, durable: bool, expected: i32) {
    let id = runtime_actor_id(name);
    let observed: Observed = Arc::new(RwLock::new(0));
    let storage = journal().await;
    let journal = durable.then_some(&storage);

    let first = start_incarnation(&id, &kind, &observed, journal).await;
    increment_until(&first, &observed, 1).await;
    increment_until(&first, &observed, 2).await;
    CoreActorStateHandle::stop_actor(&first).await.unwrap();

    *observed.write().await = 0;
    let second = start_incarnation(&id, &kind, &observed, journal).await;
    second
        .send(create_test_message(b"inc".to_vec()))
        .await
        .unwrap();
    wait_for_count(&observed, expected).await;
    CoreActorStateHandle::stop_actor(&second).await.unwrap();
}

#[tokio::test]
async fn a_durable_actor_saves_its_state_as_a_checkpoint_on_stop() {
    let id = runtime_actor_id("durable-checkpoint-actor");
    let observed: Observed = Arc::new(RwLock::new(0));
    let storage = journal().await;
    let actor = start_incarnation(&id, &BehaviorType::GenServer, &observed, Some(&storage)).await;
    increment_until(&actor, &observed, 1).await;
    increment_until(&actor, &observed, 2).await;

    CoreActorStateHandle::stop_actor(&actor).await.unwrap();

    let ctx = <plexspaces_common::RequestContext as plexspaces_common::RequestContextExt>::new_without_auth(
        TEST_TENANT.to_string(),
        TEST_NAMESPACE.to_string(),
    );
    let checkpoint = storage
        .get_latest_checkpoint(&ctx, &id.to_string())
        .await
        .expect("checkpoint should be saved on stop");
    let payload: serde_json::Value =
        serde_json::from_slice(&checkpoint.state_data).expect("checkpoint is JSON");
    assert_eq!(
        payload.get("count").and_then(|count| count.as_i64()),
        Some(2)
    );
}

#[tokio::test]
async fn test_non_virtual_durable_actor_restores_checkpoint_on_restart() {
    assert_count_after_restart("durable-gen-server", BehaviorType::GenServer, true, 3).await;
}

#[tokio::test]
async fn test_non_virtual_non_durable_actor_restarts_from_fresh_state() {
    assert_count_after_restart("plain-gen-server", BehaviorType::GenServer, false, 1).await;
}

#[tokio::test]
async fn test_non_virtual_durable_workflow_actor_restores_checkpoint_on_restart() {
    assert_count_after_restart("durable-workflow", BehaviorType::Workflow, true, 3).await;
}

#[tokio::test]
async fn test_non_virtual_durable_event_actor_restores_checkpoint_on_restart() {
    assert_count_after_restart("durable-event", BehaviorType::GenEvent, true, 3).await;
}
