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

//! Unit tests for DynamoDB item construction and metrics wrapping (no service needed).
//!
//! Why: key formats and attribute names are the on-disk contract; the service-backed
//! behaviour is covered by the ignored DynamoDB Local integration tests.

use super::append::AppendRow;
use super::items::{
    ensure_fits, scope_key, scope_shard, sequence_key, sequence_of, ActorKey, Item, ENTRY_PREFIX,
    EVENT_PREFIX, SCOPE_SHARDS,
};
use super::metrics::DdbMetrics;
use super::reminders::{reminder_item, DUE_BUCKETS};
use crate::storage::support::Scope;
use crate::{ActorEvent, JournalEntry, ReminderRegistration, ReminderState};
use aws_sdk_dynamodb::primitives::Blob;
use aws_sdk_dynamodb::types::AttributeValue;
use plexspaces_proto::prost_types::Timestamp;
use plexspaces_service_traits::JournalError;

const SCOPE: Scope<'static> = Scope {
    tenant: "tenant",
    namespace: "ns",
};

#[test]
fn entry_item_uses_zero_padded_sequence_sort_key() {
    let entry = JournalEntry {
        actor_id: "a1".to_string(),
        ..Default::default()
    };
    let item = entry.item(SCOPE, 12).unwrap();
    assert_eq!(item["pk"].as_s().unwrap(), "6.tenant/2.ns/a1");
    assert_eq!(item["sk"].as_s().unwrap(), "ENTRY#00000000000000000012");
    assert_eq!(item["entry_type"].as_s().unwrap(), "Unknown");
    assert_eq!(sequence_of(&item, ENTRY_PREFIX).unwrap(), 12);
    assert!(matches!(
        sequence_of(&item, EVENT_PREFIX),
        Err(JournalError::Serialization(m))
            if m == format!("stored item has no {EVENT_PREFIX} sort key")
    ));
}

#[test]
fn sort_keys_sort_numerically_as_strings() {
    let mut keys: Vec<String> = [100, 9, 10, 1, u64::MAX]
        .iter()
        .map(|s| sequence_key(ENTRY_PREFIX, *s))
        .collect();
    keys.sort();
    let sequences: Vec<u64> = keys
        .iter()
        .map(|k| k.strip_prefix(ENTRY_PREFIX).unwrap().parse().unwrap())
        .collect();
    assert_eq!(sequences, vec![1, 9, 10, 100, u64::MAX]);
}

#[test]
fn event_item_carries_type_payload_and_millisecond_time() {
    let event = ActorEvent {
        actor_id: "a1".to_string(),
        event_type: "Deposited".to_string(),
        timestamp: Some(Timestamp {
            seconds: 5,
            nanos: 250_000_000,
        }),
        ..Default::default()
    };
    let item = event.item(SCOPE, 3).unwrap();
    assert_eq!(item["sk"].as_s().unwrap(), "EVENT#00000000000000000003");
    assert_eq!(item["event_type"].as_s().unwrap(), "Deposited");
    assert_eq!(item["ts_ms"].as_n().unwrap(), "5250");
    assert!(item["event_data"].as_b().is_ok());
}

#[test]
fn oversized_item_is_rejected_with_the_limit_in_the_message() {
    let item = Item::from([(
        "blob".to_string(),
        AttributeValue::B(Blob::new(vec![0u8; 401 * 1024])),
    )]);
    let error = ensure_fits(&item, "checkpoint").unwrap_err();
    assert!(matches!(error, JournalError::Unsupported(_)));
    assert!(error.to_string().contains("409600"), "{error}");
    let small = Item::from([(
        "blob".to_string(),
        AttributeValue::B(Blob::new(vec![0u8; 1024])),
    )]);
    ensure_fits(&small, "checkpoint").unwrap();
}

fn registration(actor: &str, name: &str) -> Option<ReminderRegistration> {
    Some(ReminderRegistration {
        actor_id: actor.to_string(),
        reminder_name: name.to_string(),
        ..Default::default()
    })
}

#[test]
fn reminder_item_requires_registration() {
    assert!(matches!(
        reminder_item(SCOPE, &ReminderState::default()),
        Err(JournalError::Storage(m)) if m == "ReminderState missing registration"
    ));
}

#[test]
fn only_active_scheduled_reminders_enter_the_sparse_due_index() {
    let scheduled = ReminderState {
        registration: registration("a1", "r"),
        next_fire_time: Some(Timestamp {
            seconds: 7,
            nanos: 123_000_000,
        }),
        is_active: true,
        ..Default::default()
    };
    let item = reminder_item(SCOPE, &scheduled).unwrap();
    assert_eq!(item["sk"].as_s().unwrap(), "REMINDER#r");
    assert_eq!(item["next_fire_ms"].as_n().unwrap(), "7123");
    let bucket: u64 = item["due_bucket"].as_n().unwrap().parse().unwrap();
    assert!(bucket < DUE_BUCKETS);

    let inactive = ReminderState {
        is_active: false,
        ..scheduled.clone()
    };
    let item = reminder_item(SCOPE, &inactive).unwrap();
    assert!(item.contains_key("next_fire_ms") && !item.contains_key("due_bucket"));

    let unscheduled = ReminderState {
        next_fire_time: None,
        ..scheduled
    };
    let item = reminder_item(SCOPE, &unscheduled).unwrap();
    assert!(!item.contains_key("next_fire_ms") && !item.contains_key("due_bucket"));
}

#[test]
fn due_bucket_is_stable_per_actor_and_spreads_actors() {
    let bucket_of = |actor: &str| {
        let state = ReminderState {
            registration: registration(actor, "r"),
            next_fire_time: Some(Timestamp::default()),
            is_active: true,
            ..Default::default()
        };
        reminder_item(SCOPE, &state).unwrap()["due_bucket"]
            .as_n()
            .unwrap()
            .to_string()
    };
    assert_eq!(bucket_of("actor-1"), bucket_of("actor-1"));
    // Pinned so a hash change (which would orphan indexed reminders) fails loudly.
    assert_eq!(bucket_of("actor-1"), "4");
    let buckets: std::collections::HashSet<String> =
        (0..64).map(|i| bucket_of(&format!("actor-{i}"))).collect();
    assert_eq!(buckets.len() as u64, DUE_BUCKETS);
}

#[test]
fn partition_key_encoding_is_injective_across_awkward_scopes() {
    let tenants = ["a", "a/b", "1", "1.a", "a#0", "a.b", "", "10.a"];
    let namespaces = ["b/c", "c", "2", "2.x", "x#1", "1.x/1", ""];
    let actors = ["act", "x/y", "1.a"];
    let mut seen = std::collections::HashMap::new();
    for tenant in tenants {
        for namespace in namespaces {
            for actor in actors {
                let scope = Scope { tenant, namespace };
                let pk = ActorKey::new(scope, actor).pk;
                let previous = seen.insert(pk.clone(), (tenant, namespace, actor));
                assert!(
                    previous.is_none(),
                    "{pk} produced by {previous:?} and {:?}",
                    (tenant, namespace, actor)
                );
            }
        }
    }
    let first = scope_key(Scope {
        tenant: "a",
        namespace: "b/c",
    });
    let second = scope_key(Scope {
        tenant: "a/b",
        namespace: "c",
    });
    assert_eq!(first, "1.a/3.b/c");
    assert_ne!(first, second);
}

#[test]
fn scope_shard_is_stable_and_bounded() {
    let scope = Scope {
        tenant: "t",
        namespace: "n",
    };
    assert_eq!(scope_shard(scope, 3), "1.t/1.n#3");
    assert_eq!(scope_shard(scope, 3), scope_shard(scope, 3));
    let first = entry_item_for("actor-1");
    assert_eq!(first, entry_item_for("actor-1"));
    let shards: std::collections::HashSet<String> = (0..64)
        .map(|i| entry_item_for(&format!("actor-{i}")))
        .collect();
    assert!(shards.len() > 1 && shards.len() as u64 <= SCOPE_SHARDS);
    for shard in &shards {
        assert!(shard.starts_with("6.tenant/2.ns#"), "{shard}");
    }
}

fn entry_item_for(actor: &str) -> String {
    let entry = JournalEntry {
        actor_id: actor.to_string(),
        ..Default::default()
    };
    entry.item(SCOPE, 1).unwrap()["scope_shard"]
        .as_s()
        .unwrap()
        .clone()
}

#[test]
fn items_carry_tenant_namespace_and_scope_shard() {
    let entry = JournalEntry {
        actor_id: "a1".to_string(),
        ..Default::default()
    };
    let event = ActorEvent {
        actor_id: "a1".to_string(),
        ..Default::default()
    };
    let state = ReminderState {
        registration: registration("a1", "r"),
        ..Default::default()
    };
    let items = [
        entry.item(SCOPE, 1).unwrap(),
        event.item(SCOPE, 1).unwrap(),
        reminder_item(SCOPE, &state).unwrap(),
    ];
    for item in items {
        assert_eq!(item["tenant_id"].as_s().unwrap(), "tenant");
        assert_eq!(item["namespace"].as_s().unwrap(), "ns");
        assert!(item["scope_shard"]
            .as_s()
            .unwrap()
            .starts_with("6.tenant/2.ns#"));
        assert!(item["pk"].as_s().unwrap().starts_with("6.tenant/2.ns/"));
    }
}

#[test]
fn reminder_item_rejects_a_registration_from_another_scope() {
    let scoped = |tenant: &str, namespace: &str| ReminderState {
        registration: Some(ReminderRegistration {
            actor_id: "a1".to_string(),
            reminder_name: "r".to_string(),
            tenant_id: tenant.to_string(),
            namespace: namespace.to_string(),
            ..Default::default()
        }),
        ..Default::default()
    };
    for (tenant, namespace) in [("other", "ns"), ("tenant", "other"), ("other", "other")] {
        let error = reminder_item(SCOPE, &scoped(tenant, namespace)).unwrap_err();
        assert!(matches!(error, JournalError::Configuration(_)), "{error}");
    }
    // Matching and unspecified scopes are accepted.
    reminder_item(SCOPE, &scoped("tenant", "ns")).unwrap();
    reminder_item(SCOPE, &scoped("", "")).unwrap();
}

#[tokio::test]
async fn timer_passes_results_through() {
    let metrics = DdbMetrics::new();
    assert_eq!(metrics.append.time(async { Ok(7u64) }).await.unwrap(), 7);
    let err = metrics
        .replay
        .time(async { Err::<(), _>(JournalError::Storage("x".into())) })
        .await;
    assert!(matches!(err, Err(JournalError::Storage(m)) if m == "x"));
}
