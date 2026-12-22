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

//! Behavioural tests for the SQLite journal backend and the shared SQL helpers.
//!
//! Why: SQLite `:memory:` is hermetic, so it exercises the shared sequence, paging,
//! stats and reminder logic without an external database. The backend-independent
//! contract (also run against PostgreSQL and DynamoDB) is in `tests/suite/storage_contract.rs`.

use super::SqliteJournalStorage;
use crate::{ActorEvent, Checkpoint, JournalEntry, ReminderRegistration, ReminderState};
use plexspaces_common::{RequestContext, RequestContextExt};
use plexspaces_proto::common::v1::PageRequest;
use plexspaces_proto::prost_types::Timestamp;
use plexspaces_service_traits::{
    CheckpointStore, EventStore, JournalEntryStore, JournalError, ReminderStore, ScopedPurge,
};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

fn entry(actor_id: &str, sequence: u64) -> JournalEntry {
    use plexspaces_proto::v1::journaling::{journal_entry, MessageReceived};

    JournalEntry {
        id: ulid::Ulid::new().to_string(),
        actor_id: actor_id.to_string(),
        sequence,
        timestamp: Some(Timestamp {
            seconds: 1000 + sequence as i64,
            nanos: 0,
        }),
        correlation_id: String::new(),
        entry: Some(journal_entry::Entry::MessageReceived(MessageReceived {
            message_id: "msg-1".to_string(),
            sender_id: "sender-1".to_string(),
            message_type: "test".to_string(),
            payload: vec![1, 2, 3],
            metadata: HashMap::new(),
        })),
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
            seconds: 2000 + sequence as i64,
            nanos: 0,
        }),
        caused_by: String::new(),
        metadata: HashMap::new(),
    }
}

fn checkpoint(actor_id: &str, sequence: u64, state: u8) -> Checkpoint {
    Checkpoint {
        actor_id: actor_id.to_string(),
        sequence,
        timestamp: Some(Timestamp {
            seconds: 3000,
            nanos: 0,
        }),
        state_data: vec![state],
        compression: 0,
        metadata: HashMap::from([("version".to_string(), "1.0".to_string())]),
        state_schema_version: 1,
    }
}

fn reminder(
    actor_id: &str,
    name: &str,
    next_fire: Option<(i64, i32)>,
    is_active: bool,
) -> ReminderState {
    ReminderState {
        registration: Some(ReminderRegistration {
            actor_id: actor_id.to_string(),
            reminder_name: name.to_string(),
            ..Default::default()
        }),
        next_fire_time: next_fire.map(|(seconds, nanos)| Timestamp { seconds, nanos }),
        is_active,
        ..Default::default()
    }
}

fn ctx_in(tenant: &str, namespace: &str) -> RequestContext {
    RequestContext::new_without_auth(tenant.to_string(), namespace.to_string())
}

fn ctx() -> RequestContext {
    ctx_in("tenant", "ns")
}

async fn memory() -> SqliteJournalStorage {
    SqliteJournalStorage::new(":memory:").await.unwrap()
}

fn sequences(entries: &[JournalEntry]) -> Vec<u64> {
    entries.iter().map(|e| e.sequence).collect()
}

#[tokio::test]
async fn append_and_replay_return_entries_in_order() {
    let storage = memory().await;
    storage.append_entry(&ctx(), &entry("a", 1)).await.unwrap();
    storage.append_entry(&ctx(), &entry("a", 2)).await.unwrap();
    storage.append_entry(&ctx(), &entry("b", 1)).await.unwrap();

    assert_eq!(
        sequences(&storage.replay_from(&ctx(), "a", 1).await.unwrap()),
        vec![1, 2]
    );
    assert_eq!(
        sequences(&storage.replay_from(&ctx(), "a", 2).await.unwrap()),
        vec![2]
    );
    assert!(storage
        .replay_from(&ctx(), "a", 100)
        .await
        .unwrap()
        .is_empty());
    assert!(storage
        .replay_from(&ctx(), "unknown", 0)
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn batch_returns_bounds_and_is_all_or_none() {
    let storage = memory().await;
    let batch = [entry("a", 1), entry("a", 2), entry("a", 3)];
    assert_eq!(
        storage.append_batch(&ctx(), &batch).await.unwrap(),
        (1, 3, 3)
    );
    assert_eq!(storage.append_batch(&ctx(), &[]).await.unwrap(), (0, 0, 0));

    let failing = [entry("a", 4), entry("a", 5), entry("a", 3)];
    let error = storage.append_batch(&ctx(), &failing).await.unwrap_err();
    assert!(
        matches!(error, JournalError::SequenceConflict { sequence: 3, .. }),
        "{error}"
    );
    assert_eq!(
        sequences(&storage.replay_from(&ctx(), "a", 0).await.unwrap()),
        vec![1, 2, 3]
    );
}

#[tokio::test]
async fn zero_sequence_is_assigned_and_visible_on_replay() {
    let storage = memory().await;
    assert_eq!(
        storage.append_entry(&ctx(), &entry("a", 0)).await.unwrap(),
        1
    );
    assert_eq!(
        storage.append_entry(&ctx(), &entry("a", 0)).await.unwrap(),
        2
    );
    assert_eq!(
        storage.append_entry(&ctx(), &entry("b", 0)).await.unwrap(),
        1
    );
    // The stored payload was encoded before assignment; replay must still report the real sequence.
    assert_eq!(
        sequences(&storage.replay_from(&ctx(), "a", 0).await.unwrap()),
        vec![1, 2]
    );

    assert_eq!(
        storage.append_entry(&ctx(), &entry("a", 10)).await.unwrap(),
        10
    );
    assert_eq!(
        storage.append_entry(&ctx(), &entry("a", 0)).await.unwrap(),
        11
    );
    let batch = [entry("a", 0), entry("a", 20), entry("a", 0)];
    assert_eq!(
        storage.append_batch(&ctx(), &batch).await.unwrap(),
        (12, 21, 3)
    );
}

#[tokio::test]
async fn duplicate_explicit_sequence_is_a_conflict_and_never_overwrites() {
    let storage = memory().await;
    let original = entry("a", 1);
    storage.append_entry(&ctx(), &original).await.unwrap();

    let error = storage
        .append_entry(&ctx(), &entry("a", 1))
        .await
        .unwrap_err();
    assert!(
        matches!(error, JournalError::SequenceConflict { sequence: 1, .. }),
        "{error}"
    );
    let stored = storage.replay_from(&ctx(), "a", 0).await.unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].id, original.id);

    storage.append_event(&ctx(), &event("a", 1)).await.unwrap();
    let error = storage
        .append_event(&ctx(), &event("a", 1))
        .await
        .unwrap_err();
    assert!(
        matches!(error, JournalError::SequenceConflict { sequence: 1, .. }),
        "{error}"
    );
}

#[tokio::test]
async fn concurrent_appends_to_one_actor_get_distinct_sequences() {
    let storage = Arc::new(memory().await);
    let tasks: Vec<_> = (0..20)
        .map(|_| {
            let storage = storage.clone();
            tokio::spawn(async move { storage.append_entry(&ctx(), &entry("a", 0)).await.unwrap() })
        })
        .collect();
    let mut assigned = HashSet::new();
    for task in tasks {
        assigned.insert(task.await.unwrap());
    }
    assert_eq!(assigned, (1..=20).collect::<HashSet<u64>>());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_storages_on_one_database_never_collide() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.db").display().to_string();
    let (first, second) = tokio::join!(
        SqliteJournalStorage::new(&path),
        SqliteJournalStorage::new(&path)
    );
    let writers = [Arc::new(first.unwrap()), Arc::new(second.unwrap())];

    let tasks: Vec<_> = (0..40)
        .map(|i| {
            let storage = writers[i % 2].clone();
            tokio::spawn(async move { storage.append_event(&ctx(), &event("a", 0)).await.unwrap() })
        })
        .collect();
    let mut assigned = HashSet::new();
    for task in tasks {
        assigned.insert(task.await.unwrap());
    }
    assert_eq!(assigned, (1..=40).collect::<HashSet<u64>>());
    assert_eq!(
        writers[0]
            .replay_events_from(&ctx(), "a", 0)
            .await
            .unwrap()
            .len(),
        40
    );
}

#[tokio::test]
async fn latest_checkpoint_is_the_highest_sequence_and_stale_saves_do_not_shadow_it() {
    let storage = memory().await;
    assert!(matches!(
        storage.get_latest_checkpoint(&ctx(), "a").await,
        Err(JournalError::CheckpointNotFound(id)) if id == "a"
    ));
    for (sequence, state) in [(10, 1), (50, 5), (30, 3)] {
        storage
            .save_checkpoint(&ctx(), &checkpoint("a", sequence, state))
            .await
            .unwrap();
    }
    let latest = storage.get_latest_checkpoint(&ctx(), "a").await.unwrap();
    assert_eq!((latest.sequence, latest.state_data), (50, vec![5]));
    assert_eq!(
        latest.metadata.get("version").map(String::as_str),
        Some("1.0")
    );
    assert_eq!(latest.timestamp.unwrap().seconds, 3000);

    assert_eq!(storage.prune_checkpoints(&ctx(), "a", 1).await.unwrap(), 2);
    assert_eq!(
        storage
            .get_stats(&ctx(), Some("a"))
            .await
            .unwrap()
            .total_checkpoints,
        1
    );
}

#[tokio::test]
async fn truncate_removes_exactly_the_requested_prefix() {
    let storage = memory().await;
    for sequence in 1..=10 {
        storage
            .append_entry(&ctx(), &entry("a", sequence))
            .await
            .unwrap();
        storage
            .append_entry(&ctx(), &entry("b", sequence))
            .await
            .unwrap();
    }
    assert_eq!(storage.truncate_to(&ctx(), "a", 5).await.unwrap(), 5);
    assert_eq!(
        sequences(&storage.replay_from(&ctx(), "a", 0).await.unwrap()),
        (6..=10).collect::<Vec<_>>()
    );
    assert_eq!(storage.replay_from(&ctx(), "b", 0).await.unwrap().len(), 10);
    assert_eq!(
        storage.truncate_to(&ctx(), "unknown", 100).await.unwrap(),
        0
    );
}

#[tokio::test]
async fn stats_are_exact_per_actor_and_global() {
    let storage = memory().await;
    for sequence in 1..=5 {
        storage
            .append_entry(&ctx(), &entry("a", sequence))
            .await
            .unwrap();
    }
    for sequence in 1..=3 {
        storage
            .append_entry(&ctx(), &entry("b", sequence))
            .await
            .unwrap();
    }
    storage
        .save_checkpoint(&ctx(), &checkpoint("a", 2, 1))
        .await
        .unwrap();

    let global = storage.get_stats(&ctx(), None).await.unwrap();
    assert_eq!((global.total_entries, global.total_checkpoints), (8, 1));
    assert_eq!(
        global.entries_by_actor,
        HashMap::from([("a".to_string(), 5), ("b".to_string(), 3)])
    );
    assert_eq!(global.oldest_entry.unwrap().seconds, 1001);
    assert_eq!(global.newest_entry.unwrap().seconds, 1005);

    let one = storage.get_stats(&ctx(), Some("a")).await.unwrap();
    assert_eq!((one.total_entries, one.total_checkpoints), (5, 1));
    assert_eq!(one.entries_by_actor, HashMap::from([("a".to_string(), 5)]));

    let none = storage.get_stats(&ctx(), Some("unknown")).await.unwrap();
    assert_eq!((none.total_entries, none.total_checkpoints), (0, 0));
    assert!(none.oldest_entry.is_none() && none.newest_entry.is_none());
}

#[tokio::test]
async fn global_stats_list_at_most_the_busiest_thousand_actors() {
    let storage = memory().await;
    let batch: Vec<JournalEntry> = (0..1_005)
        .map(|i| entry(&format!("actor-{i:04}"), 1))
        .collect();
    storage.append_batch(&ctx(), &batch).await.unwrap();
    storage
        .append_entry(&ctx(), &entry("actor-1004", 2))
        .await
        .unwrap();

    let stats = storage.get_stats(&ctx(), None).await.unwrap();
    assert_eq!(stats.total_entries, 1_006);
    assert_eq!(stats.entries_by_actor.len(), 1_000);
    assert_eq!(stats.entries_by_actor["actor-1004"], 2);
}

#[tokio::test]
async fn zero_page_limit_uses_the_default_page_size() {
    let storage = memory().await;
    let default = plexspaces_common::DEFAULT_PAGE_SIZE;
    let events: Vec<ActorEvent> = (1..=default as u64 + 10).map(|s| event("a", s)).collect();
    storage.append_events_batch(&ctx(), &events).await.unwrap();

    let request = PageRequest {
        offset: 0,
        limit: 0,
        ..Default::default()
    };
    let (page, response) = storage
        .replay_events_from_paginated(&ctx(), "a", 0, &request)
        .await
        .unwrap();
    assert_eq!(page.len(), default);
    assert!(response.has_next);
    assert_eq!(
        (response.offset, response.limit),
        (default as i32, default as i32)
    );
}

#[tokio::test]
async fn a_negative_page_offset_or_limit_is_refused() {
    let storage = memory().await;
    for (offset, limit, reason) in [
        (-1, 10, "page offset must not be negative (got -1)"),
        (0, -1, "page size must not be negative (got -1)"),
    ] {
        let request = PageRequest {
            offset,
            limit,
            ..Default::default()
        };
        let result = storage
            .replay_events_from_paginated(&ctx(), "a", 0, &request)
            .await;
        assert!(
            matches!(&result, Err(JournalError::Configuration(message)) if message == reason),
            "offset {offset}, limit {limit}: {result:?}"
        );
    }
}

#[tokio::test]
async fn history_of_an_actor_without_events_has_no_timestamps() {
    let storage = memory().await;
    let request = PageRequest {
        offset: 0,
        limit: 10,
        ..Default::default()
    };
    let history = storage
        .get_actor_history_paginated(&ctx(), "unknown", &request)
        .await
        .unwrap();
    assert!(history.events.is_empty());
    assert_eq!(history.latest_sequence, 0);
    assert!(history.created_at.is_none() && history.updated_at.is_none());
}

#[tokio::test]
async fn purge_actor_removes_every_kind_of_state_of_that_actor_only() {
    let storage = memory().await;
    for actor in ["a", "b"] {
        storage
            .append_entry(&ctx(), &entry(actor, 1))
            .await
            .unwrap();
        storage
            .append_event(&ctx(), &event(actor, 1))
            .await
            .unwrap();
        storage
            .save_checkpoint(&ctx(), &checkpoint(actor, 1, 1))
            .await
            .unwrap();
        storage
            .register_reminder(&ctx(), &reminder(actor, "r", Some((10, 0)), true))
            .await
            .unwrap();
    }
    assert_eq!(storage.purge_actor(&ctx(), "a").await.unwrap(), 4);
    assert!(storage
        .replay_from(&ctx(), "a", 0)
        .await
        .unwrap()
        .is_empty());
    assert!(storage
        .load_reminders(&ctx(), "a")
        .await
        .unwrap()
        .is_empty());
    assert_eq!(storage.replay_from(&ctx(), "b", 0).await.unwrap().len(), 1);
    assert_eq!(storage.load_reminders(&ctx(), "b").await.unwrap().len(), 1);
    assert_eq!(storage.purge_actor(&ctx(), "a").await.unwrap(), 0);
}

#[tokio::test]
async fn purge_namespace_matches_the_namespace_exactly() {
    let storage = memory().await;
    // `_` and `%` are LIKE wildcards, `:` is common in names, and case must matter.
    let namespaces = ["app", "a_p", "a%", "a:b", "App", "apple"];
    for namespace in namespaces {
        let ctx = ctx_in("tenant", namespace);
        storage
            .append_entry(&ctx, &entry("worker", 1))
            .await
            .unwrap();
        storage
            .save_checkpoint(&ctx, &checkpoint("worker", 1, 1))
            .await
            .unwrap();
    }
    let len_in = |namespace: &'static str| {
        let storage = &storage;
        async move {
            storage
                .replay_from(&ctx_in("tenant", namespace), "worker", 0)
                .await
                .unwrap()
                .len()
        }
    };

    assert_eq!(
        storage
            .purge_namespace(&ctx_in("tenant", "a_p"))
            .await
            .unwrap(),
        2
    );
    assert_eq!(len_in("a_p").await, 0);
    for kept in ["app", "a%", "a:b", "App", "apple"] {
        assert_eq!(len_in(kept).await, 1, "{kept}");
    }

    assert_eq!(
        storage
            .purge_namespace(&ctx_in("tenant", "a%"))
            .await
            .unwrap(),
        2
    );
    assert_eq!(
        storage
            .purge_namespace(&ctx_in("tenant", "a:b"))
            .await
            .unwrap(),
        2
    );
    assert_eq!(
        storage
            .purge_namespace(&ctx_in("tenant", "app"))
            .await
            .unwrap(),
        2
    );
    for kept in ["App", "apple"] {
        assert_eq!(len_in(kept).await, 1, "{kept}");
    }
    assert_eq!(
        storage
            .purge_namespace(&ctx_in("tenant", "missing"))
            .await
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn data_is_isolated_by_tenant_and_namespace() {
    let storage = memory().await;
    let scopes = [("t1", "ns"), ("t2", "ns"), ("t1", "other")];
    for (tenant, namespace) in scopes {
        storage
            .append_entry(&ctx_in(tenant, namespace), &entry("a", 1))
            .await
            .unwrap();
    }
    for (tenant, namespace) in scopes {
        let entries = storage
            .replay_from(&ctx_in(tenant, namespace), "a", 0)
            .await
            .unwrap();
        assert_eq!(entries.len(), 1, "{tenant}/{namespace}");
    }
    assert!(storage
        .replay_from(&ctx_in("t3", "ns"), "a", 0)
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        storage.purge_namespace(&ctx_in("t1", "ns")).await.unwrap(),
        1
    );
    assert_eq!(
        storage
            .replay_from(&ctx_in("t2", "ns"), "a", 0)
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        storage
            .replay_from(&ctx_in("t1", "other"), "a", 0)
            .await
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn empty_tenant_is_rejected() {
    let storage = memory().await;
    let error = storage
        .append_entry(&ctx_in("", "ns"), &entry("a", 1))
        .await
        .unwrap_err();
    assert!(matches!(error, JournalError::Configuration(_)), "{error}");
}

#[tokio::test]
async fn reminders_match_at_millisecond_precision_and_unscheduled_ones_are_never_due() {
    let storage = memory().await;
    storage
        .register_reminder(
            &ctx(),
            &reminder("a", "early", Some((100, 500_000_000)), true),
        )
        .await
        .unwrap();
    storage
        .register_reminder(&ctx(), &reminder("a", "late", Some((200, 0)), true))
        .await
        .unwrap();
    storage
        .register_reminder(&ctx(), &reminder("a", "inactive", Some((50, 0)), false))
        .await
        .unwrap();
    storage
        .register_reminder(&ctx(), &reminder("a", "unscheduled", None, true))
        .await
        .unwrap();

    let at = |ms: u64| UNIX_EPOCH + Duration::from_millis(ms);
    let names = |due: Vec<ReminderState>| -> Vec<String> {
        due.into_iter()
            .map(|r| r.registration.unwrap().reminder_name)
            .collect()
    };
    assert!(storage
        .query_due_reminders(at(100_499), 10)
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        names(storage.query_due_reminders(at(100_500), 10).await.unwrap()),
        vec!["early"]
    );
    assert_eq!(
        names(storage.query_due_reminders(at(300_000), 10).await.unwrap()),
        vec!["early", "late"]
    );
    assert_eq!(
        names(storage.query_due_reminders(at(300_000), 1).await.unwrap()),
        vec!["early"]
    );

    assert!(!storage
        .unregister_reminder_if_matches(&ctx(), "a", "early", 100_000)
        .await
        .unwrap());
    assert!(storage
        .unregister_reminder_if_matches(&ctx(), "a", "early", 100_500)
        .await
        .unwrap());
    assert!(!storage
        .unregister_reminder_if_matches(&ctx(), "a", "early", 100_500)
        .await
        .unwrap());
}

#[tokio::test]
async fn update_reminder_changes_an_existing_reminder_only() {
    let storage = memory().await;
    storage
        .register_reminder(&ctx(), &reminder("a", "r", Some((10, 0)), true))
        .await
        .unwrap();
    let mut fired = reminder("a", "r", Some((20, 0)), true);
    fired.fire_count = 3;
    storage.update_reminder(&ctx(), &fired).await.unwrap();
    let stored = storage.load_reminders(&ctx(), "a").await.unwrap();
    assert_eq!((stored.len(), stored[0].fire_count), (1, 3));

    storage
        .update_reminder(&ctx(), &reminder("a", "ghost", Some((20, 0)), true))
        .await
        .unwrap();
    assert_eq!(storage.load_reminders(&ctx(), "a").await.unwrap().len(), 1);
}

#[tokio::test]
async fn reregistering_a_reminder_keeps_its_creation_time_and_refreshes_the_rest() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("reminders.db").display().to_string();
    let storage = SqliteJournalStorage::new(&path).await.unwrap();
    storage
        .register_reminder(&ctx(), &reminder("a", "r", Some((10, 0)), true))
        .await
        .unwrap();
    // A second connection backdates the row, so a rewritten `created_at` cannot go unnoticed.
    let raw = sqlx::SqlitePool::connect(&format!("sqlite:{path}"))
        .await
        .unwrap();
    sqlx::query("UPDATE reminders SET created_at = 1, updated_at = 1")
        .execute(&raw)
        .await
        .unwrap();

    let mut again = reminder("a", "r", Some((20, 0)), true);
    again.fire_count = 4;
    storage.register_reminder(&ctx(), &again).await.unwrap();

    let (created, updated): (i64, i64) =
        sqlx::query_as("SELECT created_at, updated_at FROM reminders")
            .fetch_one(&raw)
            .await
            .unwrap();
    assert_eq!(created, 1, "the upsert must not reset created_at");
    assert!(updated > 1, "the upsert refreshes updated_at");
    let stored = storage.load_reminders(&ctx(), "a").await.unwrap();
    assert_eq!((stored.len(), stored[0].fire_count), (1, 4));
}

#[tokio::test]
async fn out_of_range_fire_times_are_rejected_not_wrapped() {
    let storage = memory().await;
    let far = reminder("a", "far", Some((i64::MAX, 0)), true);
    assert!(matches!(
        storage.register_reminder(&ctx(), &far).await,
        Err(JournalError::Configuration(_))
    ));
    storage
        .register_reminder(&ctx(), &reminder("a", "r", Some((10, 0)), true))
        .await
        .unwrap();
    assert!(matches!(
        storage
            .unregister_reminder_if_matches(&ctx(), "a", "r", u64::MAX)
            .await,
        Err(JournalError::Configuration(_))
    ));
    assert!(matches!(
        storage
            .claim_due_reminder(&ctx(), "a", "r", 10_000, u64::MAX)
            .await,
        Err(JournalError::Configuration(_))
    ));
}

#[tokio::test]
async fn only_an_active_reminder_is_deleted_by_a_compare_and_set() {
    let storage = memory().await;
    storage
        .register_reminder(&ctx(), &reminder("a", "off", Some((10, 0)), false))
        .await
        .unwrap();
    assert!(!storage
        .unregister_reminder_if_matches(&ctx(), "a", "off", 10_000)
        .await
        .unwrap());
}

#[tokio::test]
async fn flush_checkpoints_the_wal_of_a_file_database() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("journal.db").display().to_string();
    let storage = SqliteJournalStorage::new(&path).await.unwrap();
    storage.append_entry(&ctx(), &entry("a", 1)).await.unwrap();
    storage.flush().await.unwrap();
    memory().await.flush().await.unwrap();

    let reopened = SqliteJournalStorage::new(&path).await.unwrap();
    assert_eq!(reopened.replay_from(&ctx(), "a", 0).await.unwrap().len(), 1);
}
