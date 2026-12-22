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

//! Backend-independent contract tests for `JournalStorage`.
//!
//! Why: SQLite, PostgreSQL and DynamoDB must agree on sequence assignment, event paging,
//! history, stats, purge and reminder semantics. One body runs against every backend; SQLite always, the others
//! only with `-- --ignored` and a live service (see the individual test attributes).

use plexspaces_common::{RequestContext, RequestContextExt};
use plexspaces_journaling::*;
use plexspaces_proto::common::v1::PageRequest;
use plexspaces_proto::prost_types::Timestamp;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

type Storage = Arc<dyn JournalStorage>;

fn scope(tenant: &str, namespace: &str) -> RequestContext {
    RequestContext::new_without_auth(tenant.to_string(), namespace.to_string())
}

fn unique(kind: &str) -> String {
    format!("contract-{kind}-{}", ulid::Ulid::new())
}

fn entry(actor_id: &str, sequence: u64) -> JournalEntry {
    JournalEntry {
        id: ulid::Ulid::new().to_string(),
        actor_id: actor_id.to_string(),
        sequence,
        timestamp: Some(Timestamp {
            seconds: 2_000 + sequence as i64,
            nanos: 0,
        }),
        ..Default::default()
    }
}

fn event(actor_id: &str, sequence: u64) -> ActorEvent {
    ActorEvent {
        id: ulid::Ulid::new().to_string(),
        actor_id: actor_id.to_string(),
        sequence,
        event_type: "Deposited".to_string(),
        event_data: vec![sequence as u8],
        timestamp: Some(Timestamp {
            seconds: 1_000 + sequence as i64,
            nanos: 0,
        }),
        caused_by: String::new(),
        metadata: HashMap::from([("k".to_string(), "v".to_string())]),
    }
}

fn checkpoint(actor_id: &str, sequence: u64, state: u8) -> Checkpoint {
    Checkpoint {
        actor_id: actor_id.to_string(),
        sequence,
        timestamp: Some(Timestamp {
            seconds: 2_002,
            nanos: 0,
        }),
        state_data: vec![state],
        compression: 0,
        metadata: HashMap::new(),
        state_schema_version: 1,
    }
}

fn reminder(actor_id: &str, name: &str, next_fire_ms: i64) -> ReminderState {
    ReminderState {
        registration: Some(ReminderRegistration {
            actor_id: actor_id.to_string(),
            reminder_name: name.to_string(),
            callback_data: vec![1, 2],
            ..Default::default()
        }),
        next_fire_time: Some(Timestamp {
            seconds: next_fire_ms.div_euclid(1000),
            nanos: (next_fire_ms.rem_euclid(1000) * 1_000_000) as i32,
        }),
        is_active: true,
        ..Default::default()
    }
}

fn page(offset: i32, limit: i32) -> PageRequest {
    PageRequest {
        offset,
        limit,
        ..Default::default()
    }
}

fn sequences(entries: &[JournalEntry]) -> Vec<u64> {
    entries.iter().map(|e| e.sequence).collect()
}

async fn exercise_events(ctx: &RequestContext, storage: &Storage) {
    let actor = unique("events");
    let events: Vec<ActorEvent> = (1..=12).map(|s| event(&actor, s)).collect();
    assert_eq!(
        storage.append_events_batch(ctx, &events).await.unwrap(),
        (1, 12, 12)
    );

    let replay = storage.replay_events_from(ctx, &actor, 10).await.unwrap();
    assert_eq!(
        replay.iter().map(|e| e.sequence).collect::<Vec<_>>(),
        vec![10, 11, 12]
    );
    assert_eq!(replay[0].metadata.get("k").map(String::as_str), Some("v"));

    let (first, resp) = storage
        .replay_events_from_paginated(ctx, &actor, 0, &page(0, 5))
        .await
        .unwrap();
    assert_eq!(first.len(), 5);
    assert!(resp.has_next);
    let (second, resp2) = storage
        .replay_events_from_paginated(ctx, &actor, 0, &page(resp.offset, 10))
        .await
        .unwrap();
    assert_eq!(
        second.iter().map(|e| e.sequence).collect::<Vec<_>>(),
        (6..=12).collect::<Vec<_>>()
    );
    assert!(!resp2.has_next);
    let (beyond, resp3) = storage
        .replay_events_from_paginated(ctx, &actor, 0, &page(40, 5))
        .await
        .unwrap();
    assert!(beyond.is_empty() && !resp3.has_next);
    let (default_page, _) = storage
        .replay_events_from_paginated(ctx, &actor, 0, &page(0, 0))
        .await
        .unwrap();
    assert_eq!(default_page.len(), 12);

    let history = storage
        .get_actor_history_paginated(ctx, &actor, &page(0, 3))
        .await
        .unwrap();
    assert_eq!(history.events.len(), 3);
    assert_eq!(history.latest_sequence, 12);
    assert_eq!(history.created_at.unwrap().seconds, 1_001);
    assert_eq!(history.updated_at.unwrap().seconds, 1_012);
    assert!(history.page_response.is_some());
    let full = storage.get_actor_history(ctx, &actor).await.unwrap();
    assert_eq!((full.events.len(), full.latest_sequence), (12, 12));

    let empty = storage
        .get_actor_history_paginated(ctx, &unique("none"), &page(0, 3))
        .await
        .unwrap();
    assert!(empty.events.is_empty() && empty.created_at.is_none() && empty.updated_at.is_none());
}

/// Truncating the event log removes one actor's events through a sequence and nothing else:
/// not its journal entries or checkpoints, not another actor's or another scope's events.
async fn exercise_event_truncation(ctx: &RequestContext, storage: &Storage) {
    let actor = unique("truncate-events");
    let neighbour = unique("truncate-neighbour");
    let other_scope = scope(&unique("tenant"), "contract");
    for (scope_ctx, id) in [(ctx, &actor), (ctx, &neighbour), (&other_scope, &actor)] {
        let events: Vec<ActorEvent> = (1..=5).map(|s| event(id, s)).collect();
        storage
            .append_events_batch(scope_ctx, &events)
            .await
            .unwrap();
    }
    storage.append_entry(ctx, &entry(&actor, 0)).await.unwrap();
    storage
        .save_checkpoint(ctx, &checkpoint(&actor, 1, 9))
        .await
        .unwrap();
    let event_sequences =
        |events: Vec<ActorEvent>| -> Vec<u64> { events.iter().map(|e| e.sequence).collect() };

    assert_eq!(storage.last_event_sequence(ctx, &actor).await.unwrap(), 5);
    assert_eq!(
        storage
            .last_event_sequence(&other_scope, &unique("none"))
            .await
            .unwrap(),
        0
    );
    assert_eq!(storage.truncate_events_to(ctx, &actor, 3).await.unwrap(), 3);
    assert_eq!(
        event_sequences(storage.replay_events_from(ctx, &actor, 0).await.unwrap()),
        [4, 5]
    );
    assert_eq!(
        storage.truncate_events_to(ctx, &actor, 3).await.unwrap(),
        0,
        "repeat is a no-op"
    );

    assert_eq!(
        storage
            .replay_events_from(ctx, &neighbour, 0)
            .await
            .unwrap()
            .len(),
        5
    );
    assert_eq!(
        storage
            .replay_events_from(&other_scope, &actor, 0)
            .await
            .unwrap()
            .len(),
        5
    );
    assert_eq!(
        sequences(&storage.replay_from(ctx, &actor, 0).await.unwrap()),
        [1]
    );
    assert_eq!(
        storage
            .get_latest_checkpoint(ctx, &actor)
            .await
            .unwrap()
            .state_data,
        vec![9]
    );

    // Appends continue after the events that remain.
    assert_eq!(storage.last_event_sequence(ctx, &actor).await.unwrap(), 5);
    assert_eq!(
        storage.append_event(ctx, &event(&actor, 0)).await.unwrap(),
        6
    );
    assert_eq!(
        storage
            .truncate_events_to(ctx, &unique("unknown"), 100)
            .await
            .unwrap(),
        0
    );
}

async fn exercise_entries_and_stats(ctx: &RequestContext, storage: &Storage) {
    let actor = unique("entries");
    let entries: Vec<JournalEntry> = (1..=4).map(|s| entry(&actor, s)).collect();
    assert_eq!(
        storage.append_batch(ctx, &entries).await.unwrap(),
        (1, 4, 4)
    );
    storage
        .save_checkpoint(ctx, &checkpoint(&actor, 2, 7))
        .await
        .unwrap();

    let stats = storage.get_stats(ctx, Some(&actor)).await.unwrap();
    assert_eq!((stats.total_entries, stats.total_checkpoints), (4, 1));
    assert_eq!(stats.entries_by_actor, HashMap::from([(actor.clone(), 4)]));
    assert_eq!(stats.oldest_entry.unwrap().seconds, 2_001);
    assert_eq!(stats.newest_entry.unwrap().seconds, 2_004);

    assert_eq!(storage.truncate_to(ctx, &actor, 2).await.unwrap(), 2);
    assert_eq!(
        sequences(&storage.replay_from(ctx, &actor, 0).await.unwrap()),
        vec![3, 4]
    );
    assert_eq!(
        storage
            .get_latest_checkpoint(ctx, &actor)
            .await
            .unwrap()
            .state_data,
        vec![7]
    );
}

async fn exercise_sequence_assignment(ctx: &RequestContext, storage: &Storage) {
    let actor = unique("sequences");
    assert_eq!(
        storage.append_entry(ctx, &entry(&actor, 0)).await.unwrap(),
        1
    );
    assert_eq!(
        storage.append_entry(ctx, &entry(&actor, 0)).await.unwrap(),
        2
    );
    // The payload was encoded before assignment; replay must report the stored sequence.
    assert_eq!(
        sequences(&storage.replay_from(ctx, &actor, 0).await.unwrap()),
        vec![1, 2]
    );

    assert_eq!(
        storage.append_entry(ctx, &entry(&actor, 10)).await.unwrap(),
        10
    );
    assert_eq!(
        storage.append_entry(ctx, &entry(&actor, 0)).await.unwrap(),
        11
    );
    let batch = [entry(&actor, 0), entry(&actor, 20), entry(&actor, 0)];
    assert_eq!(
        storage.append_batch(ctx, &batch).await.unwrap(),
        (12, 21, 3)
    );

    let original = entry(&actor, 30);
    storage.append_entry(ctx, &original).await.unwrap();
    let duplicate = storage
        .append_entry(ctx, &entry(&actor, 30))
        .await
        .unwrap_err();
    assert!(
        matches!(
            duplicate,
            JournalError::SequenceConflict { sequence: 30, .. }
        ),
        "{duplicate}"
    );
    let stored = storage.replay_from(ctx, &actor, 30).await.unwrap();
    assert_eq!(
        (stored.len(), stored[0].id.as_str()),
        (1, original.id.as_str())
    );

    let failing = [entry(&actor, 40), entry(&actor, 30)];
    let rejected = storage.append_batch(ctx, &failing).await.unwrap_err();
    assert!(
        matches!(
            rejected,
            JournalError::SequenceConflict { sequence: 30, .. }
        ),
        "{rejected}"
    );
    assert_eq!(
        sequences(&storage.replay_from(ctx, &actor, 31).await.unwrap()),
        Vec::<u64>::new()
    );

    let events = unique("event-sequences");
    assert_eq!(
        storage.append_event(ctx, &event(&events, 0)).await.unwrap(),
        1
    );
    assert_eq!(
        storage
            .append_events_batch(ctx, &[event(&events, 0), event(&events, 0)])
            .await
            .unwrap(),
        (2, 3, 2)
    );
    let duplicate = storage
        .append_event(ctx, &event(&events, 2))
        .await
        .unwrap_err();
    assert!(
        matches!(
            duplicate,
            JournalError::SequenceConflict { sequence: 2, .. }
        ),
        "{duplicate}"
    );
}

/// Two storage instances over one database, as two nodes would be.
async fn exercise_concurrent_appenders(ctx: &RequestContext, first: &Storage, second: &Storage) {
    let actor = unique("concurrent");
    let tasks: Vec<_> = (0..20)
        .map(|i| {
            let storage = if i % 2 == 0 {
                first.clone()
            } else {
                second.clone()
            };
            let actor = actor.clone();
            let ctx = ctx.clone();
            tokio::spawn(
                async move { storage.append_entry(&ctx, &entry(&actor, 0)).await.unwrap() },
            )
        })
        .collect();
    let mut assigned = HashSet::new();
    for task in tasks {
        assigned.insert(task.await.unwrap());
    }
    assert_eq!(assigned.len(), 20, "every appender gets its own sequence");
    assert_eq!(assigned.iter().min(), Some(&1));
    assert_eq!(first.replay_from(ctx, &actor, 0).await.unwrap().len(), 20);
}

async fn exercise_checkpoints(ctx: &RequestContext, storage: &Storage) {
    let actor = unique("checkpoints");
    assert!(matches!(
        storage.get_latest_checkpoint(ctx, &actor).await,
        Err(JournalError::CheckpointNotFound(_))
    ));
    storage
        .save_checkpoint(ctx, &checkpoint(&actor, 5, 1))
        .await
        .unwrap();
    storage
        .save_checkpoint(ctx, &checkpoint(&actor, 9, 2))
        .await
        .unwrap();
    // A delayed save of an older snapshot must not become the latest.
    storage
        .save_checkpoint(ctx, &checkpoint(&actor, 7, 3))
        .await
        .unwrap();
    let latest = storage.get_latest_checkpoint(ctx, &actor).await.unwrap();
    assert_eq!((latest.sequence, latest.state_data), (9, vec![2]));
    // Saving the same sequence again replaces it.
    storage
        .save_checkpoint(ctx, &checkpoint(&actor, 9, 4))
        .await
        .unwrap();
    assert_eq!(
        storage
            .get_latest_checkpoint(ctx, &actor)
            .await
            .unwrap()
            .state_data,
        vec![4]
    );
}

/// Writes one record of every kind for `actor` under `ctx`.
async fn populate(ctx: &RequestContext, storage: &Storage, actor: &str, marker: u8) {
    storage.append_entry(ctx, &entry(actor, 1)).await.unwrap();
    storage.append_event(ctx, &event(actor, 1)).await.unwrap();
    storage
        .save_checkpoint(ctx, &checkpoint(actor, 1, marker))
        .await
        .unwrap();
    storage
        .register_reminder(ctx, &reminder(actor, "r", 4_000_000_000_000))
        .await
        .unwrap();
}

/// How many of the four record kinds `actor` still has under `ctx`.
async fn surviving_kinds(ctx: &RequestContext, storage: &Storage, actor: &str) -> usize {
    let checkpoint = storage.get_latest_checkpoint(ctx, actor).await;
    assert!(matches!(
        &checkpoint,
        Ok(_) | Err(JournalError::CheckpointNotFound(_))
    ));
    usize::from(!storage.replay_from(ctx, actor, 0).await.unwrap().is_empty())
        + usize::from(
            !storage
                .replay_events_from(ctx, actor, 0)
                .await
                .unwrap()
                .is_empty(),
        )
        + usize::from(checkpoint.is_ok())
        + usize::from(!storage.load_reminders(ctx, actor).await.unwrap().is_empty())
}

async fn exercise_purge(storage: &Storage) {
    let tenant = unique("purge-tenant");
    let ctx = scope(&tenant, "docs");
    let [a, b] = [unique("a"), unique("b")];
    for actor in [&a, &b] {
        populate(&ctx, storage, actor, 1).await;
    }

    assert_eq!(storage.purge_actor(&ctx, &a).await.unwrap(), 4);
    assert_eq!(surviving_kinds(&ctx, storage, &a).await, 0);
    assert_eq!(surviving_kinds(&ctx, storage, &b).await, 4);

    assert_eq!(storage.purge_namespace(&ctx).await.unwrap(), 4);
    assert_eq!(surviving_kinds(&ctx, storage, &b).await, 0);
    assert_eq!(storage.purge_namespace(&ctx).await.unwrap(), 0);
}

/// Two tenants using the same actor id, and namespaces whose names overlap or hold wildcard
/// characters, never see or delete each other's data.
async fn exercise_scope_isolation(storage: &Storage) {
    let actor = unique("shared-actor");
    let tenant_a = unique("tenant-a");
    let tenant_b = unique("tenant-b");
    let (a, b) = (scope(&tenant_a, "ns"), scope(&tenant_b, "ns"));

    storage
        .append_batch(&a, &[entry(&actor, 0), entry(&actor, 0)])
        .await
        .unwrap();
    storage.append_entry(&b, &entry(&actor, 0)).await.unwrap();
    assert_eq!(
        sequences(&storage.replay_from(&a, &actor, 0).await.unwrap()),
        vec![1, 2]
    );
    assert_eq!(
        sequences(&storage.replay_from(&b, &actor, 0).await.unwrap()),
        vec![1]
    );

    storage
        .append_events_batch(&a, &[event(&actor, 0), event(&actor, 0), event(&actor, 0)])
        .await
        .unwrap();
    assert_eq!(
        storage
            .replay_events_from(&a, &actor, 0)
            .await
            .unwrap()
            .len(),
        3
    );
    assert!(storage
        .replay_events_from(&b, &actor, 0)
        .await
        .unwrap()
        .is_empty());
    assert!(storage
        .get_actor_history(&b, &actor)
        .await
        .unwrap()
        .events
        .is_empty());

    storage
        .save_checkpoint(&a, &checkpoint(&actor, 2, 11))
        .await
        .unwrap();
    assert_eq!(
        storage
            .get_latest_checkpoint(&a, &actor)
            .await
            .unwrap()
            .state_data,
        vec![11]
    );
    assert!(matches!(
        storage.get_latest_checkpoint(&b, &actor).await,
        Err(JournalError::CheckpointNotFound(_))
    ));
    storage
        .save_checkpoint(&b, &checkpoint(&actor, 2, 22))
        .await
        .unwrap();
    assert_eq!(
        storage
            .get_latest_checkpoint(&a, &actor)
            .await
            .unwrap()
            .state_data,
        vec![11]
    );

    let (stats_a, stats_b) = (
        storage.get_stats(&a, Some(&actor)).await.unwrap(),
        storage.get_stats(&b, Some(&actor)).await.unwrap(),
    );
    assert_eq!((stats_a.total_entries, stats_a.total_checkpoints), (2, 1));
    assert_eq!((stats_b.total_entries, stats_b.total_checkpoints), (1, 1));

    storage
        .register_reminder(&a, &reminder(&actor, "r", 4_000_000_000_000))
        .await
        .unwrap();
    assert_eq!(storage.load_reminders(&a, &actor).await.unwrap().len(), 1);
    assert!(storage.load_reminders(&b, &actor).await.unwrap().is_empty());
    // Another tenant can neither update nor remove it.
    storage
        .update_reminder(&b, &reminder(&actor, "r", 1))
        .await
        .unwrap();
    storage.unregister_reminder(&b, &actor, "r").await.unwrap();
    assert!(!storage
        .unregister_reminder_if_matches(&b, &actor, "r", 4_000_000_000_000)
        .await
        .unwrap());
    let kept = storage.load_reminders(&a, &actor).await.unwrap();
    assert_eq!(kept.len(), 1);
    let registration = kept[0].registration.as_ref().unwrap();
    assert_eq!(
        (
            registration.tenant_id.as_str(),
            registration.namespace.as_str()
        ),
        (tenant_a.as_str(), "ns")
    );

    // The node-wide due scan has no scope but reports each reminder's own.
    let year_2096 = SystemTime::UNIX_EPOCH + Duration::from_millis(4_000_000_000_001);
    let due: HashSet<(String, String)> = storage
        .query_due_reminders(year_2096, 10_000)
        .await
        .unwrap()
        .into_iter()
        .filter_map(|r| r.registration)
        .filter(|r| r.actor_id == actor)
        .map(|r| (r.tenant_id, r.namespace))
        .collect();
    assert_eq!(due, HashSet::from([(tenant_a.clone(), "ns".to_string())]));

    // A registration that names another scope than the context is refused, not re-homed.
    let mut foreign = reminder(&actor, "foreign", 4_000_000_000_000);
    foreign.registration.as_mut().unwrap().tenant_id = tenant_b.clone();
    assert!(matches!(
        storage.register_reminder(&a, &foreign).await,
        Err(JournalError::Configuration(_))
    ));

    // The same tenant's other namespace is a different scope.
    let other_namespace = scope(&tenant_a, "other");
    assert!(storage
        .replay_from(&other_namespace, &actor, 0)
        .await
        .unwrap()
        .is_empty());
    assert!(storage
        .load_reminders(&other_namespace, &actor)
        .await
        .unwrap()
        .is_empty());

    // Purging one actor or namespace of tenant B touches nothing of tenant A.
    assert_eq!(storage.purge_actor(&b, &actor).await.unwrap(), 2);
    assert_eq!(
        sequences(&storage.replay_from(&a, &actor, 0).await.unwrap()),
        vec![1, 2]
    );
    assert_eq!(storage.purge_namespace(&b).await.unwrap(), 0);
    assert_eq!(surviving_kinds(&a, storage, &actor).await, 4);

    // A scope-wide purge of "b" must not match "a::b", "_", "%" or "B" (SQL wildcards, a
    // separator-bearing name and a case variant are exact-match data, not patterns).
    let tenant = unique("namespaces");
    let names = ["b", "a::b", "_", "%", "B", "b%", "a@b"];
    for (i, name) in names.iter().enumerate() {
        populate(&scope(&tenant, name), storage, &actor, i as u8).await;
    }
    for (purged, name) in names.iter().enumerate() {
        assert_eq!(
            storage
                .purge_namespace(&scope(&tenant, name))
                .await
                .unwrap(),
            4,
            "namespace {name:?}"
        );
        for (i, other) in names.iter().enumerate() {
            let expected = if i <= purged { 0 } else { 4 };
            assert_eq!(
                surviving_kinds(&scope(&tenant, other), storage, &actor).await,
                expected,
                "after purging {name:?}, namespace {other:?}"
            );
        }
    }

    // An empty tenant is rejected on every kind of operation, never pooled into one scope.
    let anonymous = scope("", "ns");
    assert!(matches!(
        storage.append_entry(&anonymous, &entry(&actor, 0)).await,
        Err(JournalError::Configuration(_))
    ));
    assert!(matches!(
        storage.replay_from(&anonymous, &actor, 0).await,
        Err(JournalError::Configuration(_))
    ));
    assert!(matches!(
        storage.load_reminders(&anonymous, &actor).await,
        Err(JournalError::Configuration(_))
    ));
    assert!(matches!(
        storage.purge_namespace(&anonymous).await,
        Err(JournalError::Configuration(_))
    ));
    assert!(matches!(
        storage.get_stats(&anonymous, None).await,
        Err(JournalError::Configuration(_))
    ));
}

async fn exercise_reminders(ctx: &RequestContext, storage: &Storage) {
    let actor = unique("reminders");
    let now_ms = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    // Fire times a few hours apart from "now" stay clear of other tests' reminders.
    let due_ms = now_ms - 60_000 + 123;
    storage
        .register_reminder(ctx, &reminder(&actor, "due", due_ms))
        .await
        .unwrap();
    storage
        .register_reminder(ctx, &reminder(&actor, "later", now_ms + 3_600_000))
        .await
        .unwrap();
    let mut inactive = reminder(&actor, "inactive", due_ms);
    inactive.is_active = false;
    storage.register_reminder(ctx, &inactive).await.unwrap();
    let mut unscheduled = reminder(&actor, "unscheduled", 0);
    unscheduled.next_fire_time = None;
    storage.register_reminder(ctx, &unscheduled).await.unwrap();

    let names = |reminders: Vec<ReminderState>| -> Vec<String> {
        reminders
            .into_iter()
            .filter_map(|r| r.registration)
            .filter(|r| r.actor_id == actor)
            .map(|r| r.reminder_name)
            .collect()
    };
    let mut active = names(storage.load_reminders(ctx, &actor).await.unwrap());
    active.sort();
    assert_eq!(active, vec!["due", "later", "unscheduled"]);

    let at = |ms: i64| SystemTime::UNIX_EPOCH + Duration::from_millis(ms as u64);
    let due = storage
        .query_due_reminders(at(now_ms + 1_000), 10_000)
        .await
        .unwrap();
    assert_eq!(names(due), vec!["due"]);
    assert!(names(
        storage
            .query_due_reminders(at(due_ms - 1), 10_000)
            .await
            .unwrap()
    )
    .is_empty());
    assert_eq!(
        names(
            storage
                .query_due_reminders(at(due_ms), 10_000)
                .await
                .unwrap()
        ),
        vec!["due"]
    );
    assert!(
        storage
            .query_due_reminders(at(now_ms + 1_000), 1)
            .await
            .unwrap()
            .len()
            <= 1
    );
    assert!(storage
        .query_due_reminders(at(now_ms + 1_000), 0)
        .await
        .unwrap()
        .is_empty());

    // A backlog larger than one round of the DynamoDB bucket reads is still returned up to the limit.
    for i in 0..20 {
        storage
            .register_reminder(ctx, &reminder(&actor, &format!("backlog-{i}"), due_ms + i))
            .await
            .unwrap();
    }
    assert_eq!(
        storage
            .query_due_reminders(at(now_ms + 1_000), 16)
            .await
            .unwrap()
            .len(),
        16
    );
    for i in 0..20 {
        storage
            .unregister_reminder(ctx, &actor, &format!("backlog-{i}"))
            .await
            .unwrap();
    }

    let mut updated = reminder(&actor, "later", now_ms + 7_200_000);
    updated.fire_count = 3;
    storage.update_reminder(ctx, &updated).await.unwrap();
    let all = storage.load_reminders(ctx, &actor).await.unwrap();
    let later = all
        .iter()
        .find(|r| r.registration.as_ref().unwrap().reminder_name == "later")
        .unwrap();
    assert_eq!(later.fire_count, 3);
    // Updating a reminder that is not registered does not create it.
    storage
        .update_reminder(ctx, &reminder(&actor, "ghost", due_ms))
        .await
        .unwrap();
    assert!(
        !names(storage.load_reminders(ctx, &actor).await.unwrap()).contains(&"ghost".to_string())
    );

    // A fire time that does not fit the stored range is an error, not a lookup that matches nothing.
    assert!(matches!(
        storage
            .unregister_reminder_if_matches(ctx, &actor, "due", u64::MAX)
            .await,
        Err(JournalError::Configuration(_))
    ));
    let mut beyond_year_9999 = reminder(&actor, "far", 0);
    beyond_year_9999.next_fire_time = Some(Timestamp {
        seconds: i64::MAX,
        nanos: 0,
    });
    assert!(matches!(
        storage.register_reminder(ctx, &beyond_year_9999).await,
        Err(JournalError::Configuration(_))
    ));
    // A deactivated reminder is not deleted by a lease-style delete, even at its own fire time.
    assert!(!storage
        .unregister_reminder_if_matches(ctx, &actor, "inactive", due_ms as u64)
        .await
        .unwrap());

    assert!(!storage
        .unregister_reminder_if_matches(ctx, &actor, "due", due_ms as u64 + 5)
        .await
        .unwrap());
    assert!(!storage
        .unregister_reminder_if_matches(ctx, &actor, "due", due_ms as u64 - 123)
        .await
        .unwrap());
    assert!(storage
        .unregister_reminder_if_matches(ctx, &actor, "due", due_ms as u64)
        .await
        .unwrap());
    storage
        .unregister_reminder(ctx, &actor, "later")
        .await
        .unwrap();
    storage
        .unregister_reminder(ctx, &actor, "inactive")
        .await
        .unwrap();
    storage
        .unregister_reminder(ctx, &actor, "unscheduled")
        .await
        .unwrap();
    assert!(storage
        .load_reminders(ctx, &actor)
        .await
        .unwrap()
        .is_empty());
}

async fn exercise_reminder_claims(ctx: &RequestContext, first: &Storage, second: &Storage) {
    let actor = unique("claims");
    let now_ms = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let due_ms = (now_ms - 60_000) as u64;
    let lease_ms = due_ms + 30_000_000;
    let mut original = reminder(&actor, "claimed", due_ms as i64);
    original.fire_count = 2;
    original.delivery_attempts = 4;
    first.register_reminder(ctx, &original).await.unwrap();
    assert_eq!(
        first.load_reminders(ctx, &actor).await.unwrap()[0].delivery_attempts,
        4,
        "counter round-trips"
    );

    // Concurrent claimers on two storage handles: exactly one wins.
    let claimers: Vec<_> = (0..8)
        .map(|i| {
            let storage = if i % 2 == 0 {
                first.clone()
            } else {
                second.clone()
            };
            let (ctx, actor) = (ctx.clone(), actor.clone());
            tokio::spawn(async move {
                storage
                    .claim_due_reminder(&ctx, &actor, "claimed", due_ms, lease_ms)
                    .await
                    .unwrap()
            })
        })
        .collect();
    let mut winners = 0;
    for claimer in claimers {
        winners += usize::from(claimer.await.unwrap());
    }
    assert_eq!(winners, 1, "exactly one claimer wins");

    // The claim moved only the fire time, and the leased reminder is no longer due.
    let stored = first.load_reminders(ctx, &actor).await.unwrap();
    assert_eq!(stored.len(), 1);
    let next = stored[0].next_fire_time.as_ref().unwrap();
    assert_eq!(
        next.seconds * 1000 + i64::from(next.nanos) / 1_000_000,
        lease_ms as i64
    );
    assert_eq!(stored[0].fire_count, 2);
    assert_eq!(
        stored[0].delivery_attempts, 5,
        "the winning claim counted exactly one attempt"
    );
    assert_eq!(
        stored[0].registration.as_ref().unwrap().callback_data,
        vec![1, 2]
    );
    let past_lease = SystemTime::UNIX_EPOCH + Duration::from_millis(lease_ms - 1);
    let still_due = first.query_due_reminders(past_lease, 10_000).await.unwrap();
    assert!(still_due
        .iter()
        .all(|r| r.registration.as_ref().unwrap().actor_id != actor));

    // Stale expectations, other scopes and unknown reminders lose.
    assert!(!first
        .claim_due_reminder(ctx, &actor, "claimed", due_ms, lease_ms + 1)
        .await
        .unwrap());
    assert!(!first
        .claim_due_reminder(ctx, &actor, "ghost", due_ms, lease_ms)
        .await
        .unwrap());
    assert!(matches!(
        first
            .claim_due_reminder(ctx, &actor, "claimed", due_ms, u64::MAX)
            .await,
        Err(JournalError::Configuration(_))
    ));
    let other = scope(&unique("other-tenant"), "contract");
    assert!(!first
        .claim_due_reminder(&other, &actor, "claimed", lease_ms, lease_ms + 1)
        .await
        .unwrap());
    assert_eq!(
        first.load_reminders(ctx, &actor).await.unwrap()[0].delivery_attempts,
        5,
        "lost claims count nothing"
    );

    // Advancing is a compare-and-set on the lease: a stale lease value changes nothing.
    let mut advanced = stored[0].clone();
    advanced.fire_count = 3;
    advanced.delivery_attempts = 0;
    advanced.next_fire_time = Some(Timestamp {
        seconds: 4_000_000_000,
        nanos: 0,
    });
    assert!(!first
        .update_reminder_if_matches(ctx, &advanced, due_ms)
        .await
        .unwrap());
    assert_eq!(
        first.load_reminders(ctx, &actor).await.unwrap()[0].fire_count,
        2
    );
    assert!(first
        .update_reminder_if_matches(ctx, &advanced, lease_ms)
        .await
        .unwrap());
    let after = first.load_reminders(ctx, &actor).await.unwrap();
    assert_eq!(after[0].fire_count, 3);
    assert_eq!(
        after[0].delivery_attempts, 0,
        "a successful advance resets the counter"
    );
    assert_eq!(
        after[0].next_fire_time.as_ref().unwrap().seconds,
        4_000_000_000
    );
    // The lease value is gone, so a second advance with it loses.
    assert!(!first
        .update_reminder_if_matches(ctx, &advanced, lease_ms)
        .await
        .unwrap());

    // Inactive reminders cannot be claimed; sub-millisecond fire times stay claimable.
    let mut inactive = reminder(&actor, "inactive", due_ms as i64);
    inactive.is_active = false;
    first.register_reminder(ctx, &inactive).await.unwrap();
    assert!(!first
        .claim_due_reminder(ctx, &actor, "inactive", due_ms, lease_ms)
        .await
        .unwrap());
    let mut precise = reminder(&actor, "precise", due_ms as i64);
    precise.next_fire_time.as_mut().unwrap().nanos += 456_789;
    first.register_reminder(ctx, &precise).await.unwrap();
    assert!(first
        .claim_due_reminder(ctx, &actor, "precise", due_ms, lease_ms)
        .await
        .unwrap());

    for name in ["claimed", "inactive", "precise"] {
        first.unregister_reminder(ctx, &actor, name).await.unwrap();
    }
}

async fn exercise_all(storage: Storage, second: Storage) {
    // A fresh tenant per run keeps repeated runs against a persistent database independent.
    let ctx = scope(&unique("tenant"), "contract");
    exercise_events(&ctx, &storage).await;
    exercise_event_truncation(&ctx, &storage).await;
    exercise_entries_and_stats(&ctx, &storage).await;
    exercise_sequence_assignment(&ctx, &storage).await;
    exercise_concurrent_appenders(&ctx, &storage, &second).await;
    exercise_checkpoints(&ctx, &storage).await;
    exercise_purge(&storage).await;
    exercise_scope_isolation(&storage).await;
    exercise_reminders(&ctx, &storage).await;
    exercise_reminder_claims(&ctx, &storage, &second).await;
}

#[cfg(feature = "sqlite-backend")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_satisfies_storage_contract() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("contract.db").display().to_string();
    let first: Storage = Arc::new(SqliteJournalStorage::new(&path).await.unwrap());
    let second: Storage = Arc::new(SqliteJournalStorage::new(&path).await.unwrap());
    exercise_all(first, second).await;
}

#[cfg(feature = "postgres-backend")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires PostgreSQL; set TEST_POSTGRES_URL (default postgresql://postgres:postgres@localhost/plexspaces_test) and run with --ignored"]
async fn postgres_satisfies_storage_contract() {
    let url = std::env::var("TEST_POSTGRES_URL")
        .unwrap_or_else(|_| "postgresql://postgres:postgres@localhost/plexspaces_test".to_string());
    plexspaces_db::run_migrations(&url).await.unwrap();
    let first: Storage = Arc::new(PostgresJournalStorage::new(&url, 5).await.unwrap());
    let second: Storage = Arc::new(PostgresJournalStorage::new(&url, 5).await.unwrap());
    exercise_all(first, second).await;
}

#[cfg(feature = "ddb-backend")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires DynamoDB Local (docker run -p 8000:8000 amazon/dynamodb-local); run with --ignored"]
async fn dynamodb_satisfies_storage_contract() {
    plexspaces_test_utils::env::setup_aws_local_env();
    let connect = || async {
        let storage: Storage = Arc::new(
            DynamoDBJournalStorage::new(
                "us-east-1".to_string(),
                "plexspaces-journaling-contract".to_string(),
                Some(plexspaces_test_utils::service_guards::get_dynamodb_endpoint()),
            )
            .await
            .unwrap(),
        );
        storage
    };
    let (first, second) = (connect().await, connect().await);
    exercise_all(first, second).await;
}

#[cfg(feature = "ddb-backend")]
#[tokio::test]
#[ignore = "requires DynamoDB Local (docker run -p 8000:8000 amazon/dynamodb-local); run with --ignored"]
async fn dynamodb_reports_its_limits_as_unsupported() {
    plexspaces_test_utils::env::setup_aws_local_env();
    let storage = DynamoDBJournalStorage::new(
        "us-east-1".to_string(),
        "plexspaces-journaling-contract".to_string(),
        Some(plexspaces_test_utils::service_guards::get_dynamodb_endpoint()),
    )
    .await
    .unwrap();
    let actor = unique("limits");
    let ctx = &scope(&unique("tenant"), "limits");

    let too_many: Vec<JournalEntry> = (1..=101).map(|s| entry(&actor, s)).collect();
    assert!(matches!(
        storage.append_batch(ctx, &too_many).await,
        Err(JournalError::Unsupported(_))
    ));
    assert!(storage
        .replay_from(ctx, &actor, 0)
        .await
        .unwrap()
        .is_empty());

    let mut huge = checkpoint(&actor, 1, 0);
    huge.state_data = vec![0; 401 * 1024];
    assert!(matches!(
        storage.save_checkpoint(ctx, &huge).await,
        Err(JournalError::Unsupported(_))
    ));
    assert!(matches!(
        storage.get_latest_checkpoint(ctx, &actor).await,
        Err(JournalError::CheckpointNotFound(_))
    ));

    assert!(matches!(
        storage.get_stats(ctx, None).await,
        Err(JournalError::Unsupported(_))
    ));
}
