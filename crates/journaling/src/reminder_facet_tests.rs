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

//! Unit tests for `ReminderFacet` and `ReminderFacetFactory`.
//!
//! The facet only validates and persists; delivery is covered by `reminder_service_tests`.

use super::*;
use crate::SqliteJournalStorage;
use plexspaces_common::{RequestContext, RequestContextExt};
use plexspaces_facet::ExitReason;
use plexspaces_service_traits::ActorId;
use std::time::Duration;

fn actor_id() -> String {
    ActorId::new("actor-1", "reminder_actor", "default", "test-node")
        .expect("valid canonical actor id")
        .to_string()
}

/// Attach config carrying the tenant and namespace the facet container would inject.
fn scope_config() -> serde_json::Value {
    serde_json::json!({"_tenant_id": "tenant-a", "_namespace": "ns-a"})
}

/// Request context equal to the scope of [`scope_config`], for inspecting storage.
fn ctx() -> RequestContext {
    RequestContext::new_without_auth("tenant-a".to_string(), "ns-a".to_string())
}

async fn storage() -> Arc<dyn JournalStorage> {
    Arc::new(SqliteJournalStorage::new(":memory:").await.unwrap())
}

fn facet_with(storage: Arc<dyn JournalStorage>, wake: Arc<Notify>) -> ReminderFacet {
    ReminderFacet::new(storage, serde_json::json!({}), 75, wake)
}

async fn attached_facet() -> ReminderFacet {
    let mut facet = facet_with(storage().await, Arc::new(Notify::new()));
    facet.on_attach(&actor_id(), scope_config()).await.unwrap();
    facet
}

fn registration(name: &str, interval_secs: i64, max_occurrences: i32) -> ReminderRegistration {
    ReminderRegistration {
        actor_id: actor_id(),
        reminder_name: name.to_string(),
        interval: Some(prost_types::Duration {
            seconds: interval_secs,
            nanos: 0,
        }),
        first_fire_time: Some(prost_types::Timestamp::from(
            SystemTime::now() + Duration::from_secs(3600),
        )),
        callback_data: vec![],
        max_occurrences,
        ..Default::default()
    }
}

#[tokio::test]
async fn creation_reports_type_and_priority() {
    let facet = facet_with(storage().await, Arc::new(Notify::new()));
    assert_eq!(facet.facet_type(), "reminder");
    assert_eq!(facet.get_priority(), 75);
}

#[tokio::test]
async fn attach_records_actor_id() {
    let facet = attached_facet().await;
    assert_eq!(facet.actor_id, Some(actor_id()));
}

#[tokio::test]
async fn registered_reminder_carries_the_facet_scope_and_owner() {
    let facet = attached_facet().await;
    let mut input = registration("scoped", 1, 0);
    input.actor_id = String::new();
    assert!(input.tenant_id.is_empty() && input.namespace.is_empty());

    facet.register_reminder(input).await.unwrap();

    let stored = facet
        .storage
        .load_reminders(&ctx(), &actor_id())
        .await
        .unwrap();
    let stored = stored[0].registration.as_ref().unwrap();
    assert_eq!(stored.actor_id, actor_id());
    assert_eq!(
        (stored.tenant_id.as_str(), stored.namespace.as_str()),
        ("tenant-a", "ns-a")
    );
    let other = RequestContext::new_without_auth("tenant-b".to_string(), "ns-a".to_string());
    assert!(facet
        .storage
        .load_reminders(&other, &actor_id())
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn registering_for_another_owner_is_rejected() {
    let facet = attached_facet().await;

    let mut other_actor = registration("r", 1, 0);
    other_actor.actor_id = ActorId::new("actor-2", "reminder_actor", "default", "test-node")
        .unwrap()
        .to_string();
    let mut other_tenant = registration("r", 1, 0);
    other_tenant.tenant_id = "tenant-b".to_string();
    let mut other_namespace = registration("r", 1, 0);
    other_namespace.namespace = "ns-b".to_string();

    for foreign in [other_actor, other_tenant, other_namespace] {
        let result = facet.register_reminder(foreign).await;
        assert!(
            matches!(result, Err(ReminderError::InvalidRegistration(_))),
            "{result:?}"
        );
    }
    assert!(facet.list_reminders().await.unwrap().is_empty());

    let mut matching = registration("r", 1, 0);
    matching.tenant_id = "tenant-a".to_string();
    matching.namespace = "ns-a".to_string();
    facet.register_reminder(matching).await.unwrap();
}

#[tokio::test]
async fn operations_before_attach_fail() {
    let facet = facet_with(storage().await, Arc::new(Notify::new()));
    assert!(matches!(
        facet.register_reminder(registration("r", 1, 0)).await,
        Err(ReminderError::NotAttached)
    ));
    assert!(matches!(
        facet.unregister_reminder("r").await,
        Err(ReminderError::NotAttached)
    ));
    assert!(matches!(
        facet.list_reminders().await,
        Err(ReminderError::NotAttached)
    ));
}

#[tokio::test]
async fn register_lists_and_unregisters() {
    let facet = attached_facet().await;
    assert_eq!(
        facet
            .register_reminder(registration("r1", 1, 0))
            .await
            .unwrap(),
        "r1"
    );
    let reminders = facet.list_reminders().await.unwrap();
    assert_eq!(reminders.len(), 1);
    assert_eq!(
        reminders[0].registration.as_ref().unwrap().reminder_name,
        "r1"
    );

    facet.unregister_reminder("r1").await.unwrap();
    assert!(facet.list_reminders().await.unwrap().is_empty());
    assert!(facet
        .storage
        .load_reminders(&ctx(), &actor_id())
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn duplicate_and_unknown_names_are_rejected() {
    let facet = attached_facet().await;
    facet
        .register_reminder(registration("r", 1, 0))
        .await
        .unwrap();

    let duplicate = facet.register_reminder(registration("r", 2, 0)).await;
    assert!(matches!(duplicate, Err(ReminderError::ReminderExists(name)) if name == "r"));
    assert_eq!(facet.list_reminders().await.unwrap().len(), 1);

    let unknown = facet.unregister_reminder("missing").await;
    assert!(matches!(unknown, Err(ReminderError::ReminderNotFound(name)) if name == "missing"));
}

#[tokio::test]
async fn invalid_registrations_are_rejected() {
    let facet = attached_facet().await;
    let rejected = |result: Result<String, ReminderError>| {
        assert!(
            matches!(result, Err(ReminderError::InvalidRegistration(_))),
            "{result:?}"
        );
    };

    rejected(facet.register_reminder(registration("r", 0, 0)).await);
    rejected(facet.register_reminder(registration("r", -1, 0)).await);
    rejected(facet.register_reminder(registration("", 1, 0)).await);
    rejected(facet.register_reminder(registration("r", 1, -1)).await);
    // Above the proto Duration maximum a later `now + interval` could overflow the clock.
    rejected(
        facet
            .register_reminder(registration("r", 315_576_000_001, 0))
            .await,
    );
    rejected(
        facet
            .register_reminder(registration("r", i64::MAX, 0))
            .await,
    );
    let mut missing_interval = registration("r", 1, 0);
    missing_interval.interval = None;
    rejected(facet.register_reminder(missing_interval).await);
    let mut far_future = registration("r", 1, 0);
    far_future.first_fire_time = Some(prost_types::Timestamp {
        seconds: i64::MAX,
        nanos: 0,
    });
    rejected(facet.register_reminder(far_future).await);

    assert!(facet.list_reminders().await.unwrap().is_empty());
    // The largest legal interval is accepted.
    facet
        .register_reminder(registration("max", 315_576_000_000, 0))
        .await
        .unwrap();
}

#[tokio::test]
async fn registration_wakes_the_dispatcher() {
    let wake = Arc::new(Notify::new());
    let mut facet = facet_with(storage().await, wake.clone());
    facet.on_attach(&actor_id(), scope_config()).await.unwrap();

    facet
        .register_reminder(registration("r", 1, 0))
        .await
        .unwrap();

    // The wake-up is stored as a permit, so waiting for it completes without any delay.
    tokio::time::timeout(Duration::ZERO, wake.notified())
        .await
        .expect("registration must notify the dispatcher");
}

#[tokio::test]
async fn failed_registration_does_not_wake_the_dispatcher() {
    let wake = Arc::new(Notify::new());
    let mut facet = facet_with(storage().await, wake.clone());
    facet.on_attach(&actor_id(), scope_config()).await.unwrap();

    let refused = facet.register_reminder(registration("r", 0, 0)).await;
    assert!(
        matches!(
            &refused,
            Err(ReminderError::InvalidRegistration(reason)) if reason == "interval must be > 0"
        ),
        "{refused:?}"
    );

    let waited = tokio::time::timeout(Duration::ZERO, wake.notified()).await;
    assert_eq!(
        waited.unwrap_err().to_string(),
        "deadline has elapsed",
        "a rejected registration must not leave a wake-up behind"
    );
}

#[tokio::test]
async fn multiple_reminders_are_independent() {
    let facet = attached_facet().await;
    for i in 0..3 {
        facet
            .register_reminder(registration(&format!("r{i}"), 1 + i, 0))
            .await
            .unwrap();
    }
    assert_eq!(facet.list_reminders().await.unwrap().len(), 3);
}

#[tokio::test]
async fn detach_keeps_reminders_stored() {
    let mut facet = attached_facet().await;
    facet
        .register_reminder(registration("r", 1, 0))
        .await
        .unwrap();

    facet.on_detach(&actor_id()).await.unwrap();

    assert!(facet.actor_id.is_none());
    assert_eq!(
        facet
            .storage
            .load_reminders(&ctx(), &actor_id())
            .await
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn attach_sees_reminders_stored_by_an_earlier_activation() {
    let storage = storage().await;
    let mut first = facet_with(storage.clone(), Arc::new(Notify::new()));
    first.on_attach(&actor_id(), scope_config()).await.unwrap();
    first
        .register_reminder(registration("kept", 1, 0))
        .await
        .unwrap();
    first.on_detach(&actor_id()).await.unwrap();

    let mut second = facet_with(storage, Arc::new(Notify::new()));
    second.on_attach(&actor_id(), scope_config()).await.unwrap();

    let reminders = second.list_reminders().await.unwrap();
    assert_eq!(reminders.len(), 1);
    assert_eq!(
        reminders[0].registration.as_ref().unwrap().reminder_name,
        "kept"
    );
}

#[tokio::test]
async fn exit_and_down_notifications_leave_reminders_firing() {
    let mut facet = attached_facet().await;
    facet
        .register_reminder(registration("r", 1, 0))
        .await
        .unwrap();

    facet
        .on_exit(&actor_id(), "peer", &ExitReason::Normal)
        .await
        .unwrap();
    facet
        .on_down(&actor_id(), "peer", &ExitReason::Normal)
        .await
        .unwrap();

    let stored = facet
        .storage
        .load_reminders(&ctx(), &actor_id())
        .await
        .unwrap();
    assert_eq!(stored.len(), 1);
    assert!(stored[0].is_active);
}

#[tokio::test]
async fn factory_applies_config_priority_and_default() {
    let factory = ReminderFacetFactory::new(storage().await, Arc::new(Notify::new()));

    let facet = factory
        .create(serde_json::json!({"priority": 80}))
        .await
        .unwrap();
    assert_eq!(facet.facet_type(), "reminder");
    assert_eq!(facet.get_priority(), 80);

    let facet = factory.create(serde_json::json!({})).await.unwrap();
    assert_eq!(facet.get_priority(), REMINDER_FACET_DEFAULT_PRIORITY);

    let metadata = factory.metadata();
    assert_eq!(metadata.facet_type, "reminder");
    assert_eq!(metadata.priority, REMINDER_FACET_DEFAULT_PRIORITY);
}
