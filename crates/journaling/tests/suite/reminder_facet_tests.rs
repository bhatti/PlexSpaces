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

//! ReminderFacet and ReminderService tests through the public API.
//!
//! The facet stores reminders; the node-level `ReminderService` delivers them, also after the
//! facet that registered them is gone. Deliveries are awaited on a channel, never slept for.

use crate::suite::test_ctx;
use async_trait::async_trait;
use plexspaces_actor::{
    ActorFactory, ActorId, ActorService, ActorStateChecker, Message, SpawnedActorRef,
};
use plexspaces_facet::Facet;
use plexspaces_journaling::ReminderStore;
use plexspaces_journaling::{
    JournalStorage, ReminderError, ReminderFacet, ReminderRegistration, ReminderService,
    SqliteJournalStorage,
};
use plexspaces_proto::prost_types;
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use tokio::sync::Notify;

/// Bound for waits that finish at once when the code is right.
const WAIT_BOUND: Duration = Duration::from_secs(30);

/// ActorService that forwards every sent message to a channel.
struct ChannelService {
    sent: tokio::sync::mpsc::UnboundedSender<Message>,
}

#[async_trait]
impl ActorService for ChannelService {
    async fn spawn_actor(
        &self,
        _ctx: &plexspaces_actor::RequestContext,
        _spec: &plexspaces_proto::actor::v1::ActorSpawnSpec,
    ) -> Result<SpawnedActorRef, Box<dyn std::error::Error + Send + Sync>> {
        Err("Not implemented for tests".into())
    }

    async fn send(
        &self,
        _ctx: &plexspaces_actor::RequestContext,
        _actor_id: &str,
        message: Message,
    ) -> Result<String, plexspaces_service_traits::ActorSendError> {
        let _ = self.sent.send(message);
        Ok("message-id".to_string())
    }
}

/// ActorStateChecker that reports every actor as active (no activation needed).
struct AlwaysActive;

#[async_trait]
impl ActorStateChecker for AlwaysActive {
    async fn is_actor_state_active(
        &self,
        _ctx: &plexspaces_actor::RequestContext,
        _actor_id: &ActorId,
    ) -> bool {
        true
    }
}

/// ActorFactory that is never asked to spawn; activation and stop succeed.
struct NoopActorFactory;

#[async_trait]
impl ActorFactory for NoopActorFactory {
    async fn activate_virtual_actor(
        &self,
        _ctx: &plexspaces_actor::RequestContext,
        _actor_id: &ActorId,
    ) -> Result<(), plexspaces_service_traits::ActorFactoryError> {
        Ok(())
    }

    async fn spawn_actor(
        &self,
        _ctx: &plexspaces_actor::RequestContext,
        _spec: &plexspaces_proto::actor::v1::ActorSpawnSpec,
        _facets: Vec<Box<dyn Facet>>,
    ) -> Result<
        Arc<dyn plexspaces_actor::MessageSender>,
        plexspaces_service_traits::ActorFactoryError,
    > {
        Err("spawn_actor not used in reminder tests".into())
    }

    async fn stop_actor(
        &self,
        _ctx: &plexspaces_actor::RequestContext,
        _actor_id: &ActorId,
    ) -> Result<(), plexspaces_service_traits::ActorFactoryError> {
        Ok(())
    }
}

fn reminder_tests_actor_id() -> String {
    ActorId::new("test-actor", "gen_server", "default", "test-node")
        .expect("valid reminder test actor id")
        .to_string()
}

/// A facet over `storage`, attached as the test actor, and its (unused) wake handle.
async fn attached_facet(storage: Arc<dyn JournalStorage>) -> ReminderFacet {
    let mut facet = ReminderFacet::new(storage, serde_json::json!({}), 50, Arc::new(Notify::new()));
    facet
        .on_attach(&reminder_tests_actor_id(), crate::suite::attach_config())
        .await
        .unwrap();
    facet
}

fn registration(name: &str, interval_secs: i64, first_fire: SystemTime) -> ReminderRegistration {
    ReminderRegistration {
        actor_id: reminder_tests_actor_id(),
        reminder_name: name.to_string(),
        interval: Some(prost_types::Duration {
            seconds: interval_secs,
            nanos: 0,
        }),
        first_fire_time: Some(prost_types::Timestamp::from(first_fire)),
        callback_data: b"data".to_vec(),
        max_occurrences: 0,
        tenant_id: crate::suite::TEST_TENANT.to_string(),
        namespace: crate::suite::TEST_NAMESPACE.to_string(),
    }
}

fn in_a_minute() -> SystemTime {
    SystemTime::now() + Duration::from_secs(60)
}

#[tokio::test]
async fn test_reminder_facet_lifecycle() {
    let storage = Arc::new(SqliteJournalStorage::new(":memory:").await.unwrap());
    let mut facet = ReminderFacet::new(storage, serde_json::json!({}), 50, Arc::new(Notify::new()));
    assert_eq!(facet.facet_type(), "reminder");
    facet
        .on_attach(&reminder_tests_actor_id(), crate::suite::attach_config())
        .await
        .unwrap();
    facet.on_detach(&reminder_tests_actor_id()).await.unwrap();
}

#[tokio::test]
async fn test_register_and_unregister_reminder() {
    let storage = Arc::new(SqliteJournalStorage::new(":memory:").await.unwrap());
    let facet = attached_facet(storage.clone()).await;

    let name = facet
        .register_reminder(registration("test-reminder", 60, in_a_minute()))
        .await
        .unwrap();
    assert_eq!(name, "test-reminder");
    assert_eq!(facet.list_reminders().await.unwrap().len(), 1);

    facet.unregister_reminder("test-reminder").await.unwrap();
    assert!(facet.list_reminders().await.unwrap().is_empty());
}

#[tokio::test]
async fn test_register_duplicate_reminder_fails() {
    let storage = Arc::new(SqliteJournalStorage::new(":memory:").await.unwrap());
    let facet = attached_facet(storage).await;

    facet
        .register_reminder(registration("duplicate-reminder", 60, in_a_minute()))
        .await
        .unwrap();
    let again = facet
        .register_reminder(registration("duplicate-reminder", 60, in_a_minute()))
        .await;

    assert!(matches!(again, Err(ReminderError::ReminderExists(_))));
}

#[tokio::test]
async fn test_unregister_nonexistent_reminder_fails() {
    let storage = Arc::new(SqliteJournalStorage::new(":memory:").await.unwrap());
    let facet = attached_facet(storage).await;

    let result = facet.unregister_reminder("nonexistent").await;

    assert!(matches!(result, Err(ReminderError::ReminderNotFound(_))));
}

#[tokio::test]
async fn test_reminders_outlive_the_facet() {
    let storage = Arc::new(SqliteJournalStorage::new(":memory:").await.unwrap());
    let mut first = attached_facet(storage.clone()).await;
    for i in 0..3 {
        first
            .register_reminder(registration(&format!("reminder-{i}"), 60, in_a_minute()))
            .await
            .unwrap();
    }

    // Detach (actor deactivation): the reminders stay stored.
    first.on_detach(&reminder_tests_actor_id()).await.unwrap();
    let stored = storage
        .load_reminders(&test_ctx(), &reminder_tests_actor_id())
        .await
        .unwrap();
    assert_eq!(stored.len(), 3);

    // A facet of the reactivated actor sees them again.
    let second = attached_facet(storage).await;
    assert_eq!(second.list_reminders().await.unwrap().len(), 3);
}

#[tokio::test]
async fn test_service_delivers_reminder_registered_by_a_detached_facet() {
    let storage: Arc<dyn JournalStorage> =
        Arc::new(SqliteJournalStorage::new(":memory:").await.unwrap());
    let (sent, mut delivered) = tokio::sync::mpsc::unbounded_channel();
    let wake = Arc::new(tokio::sync::Notify::new());
    let service = ReminderService::start(
        storage.clone(),
        Arc::new(ChannelService { sent }),
        Arc::new(AlwaysActive),
        Arc::new(NoopActorFactory),
        wake.clone(),
    );
    let mut facet = ReminderFacet::new(storage.clone(), serde_json::json!({}), 50, wake);
    facet
        .on_attach(&reminder_tests_actor_id(), crate::suite::attach_config())
        .await
        .unwrap();

    facet
        .register_reminder(registration("due-reminder", 3600, SystemTime::now()))
        .await
        .unwrap();
    // Nothing from the facet is needed for delivery: it may already be gone.
    facet.on_detach(&reminder_tests_actor_id()).await.unwrap();

    let message = tokio::time::timeout(WAIT_BOUND, delivered.recv())
        .await
        .expect("the node-level service must deliver the due reminder")
        .unwrap();
    assert_eq!(message.message_type, "ReminderFired");
    assert_eq!(
        message.headers.get("reminder_name").unwrap(),
        "due-reminder"
    );
    service.shutdown().await;
}
