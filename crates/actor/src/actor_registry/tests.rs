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

//! Tests for registry messaging fallbacks.

use super::dispatch::check_virtual_actor_tenant;
use super::{ActorRegistry, ActorRegistryError};
use crate::{ActorId, RequestContext, RequestContextExt};
use plexspaces_channel::{Channel, InMemoryChannel};
use plexspaces_proto::channel::v1::ChannelConfig;
use plexspaces_proto::common::v1::Message;
use ulid::Ulid;

async fn test_registry() -> ActorRegistry {
    ActorRegistry::new(
        "test-node".to_string(),
        crate::in_memory_object_registry().await,
        std::sync::Arc::new(crate::NoMetricScopes),
    )
}

fn test_ctx() -> RequestContext {
    RequestContext::new_without_auth("test-tenant".to_string(), "test-ns".to_string())
}

fn test_message() -> Message {
    Message {
        id: Ulid::new().to_string(),
        message_type: "cast".to_string(),
        payload: b"test-payload".to_vec(),
        ..Default::default()
    }
}

#[tokio::test]
async fn tell_reliable_falls_back_to_outbox_when_actor_not_found() {
    let registry = test_registry().await;
    registry.set_actor_service(std::sync::Arc::new(UnreachableNodes)).await;
    let ctx = test_ctx();
    let actor_id = ActorId::new("nonexistent", "GenServer", "test-ns", "node-b").unwrap();
    let channel = InMemoryChannel::new(
        &plexspaces_channel::ChannelScope::new("test-tenant", "test-ns"),
        ChannelConfig {
            name: "test-outbox".to_string(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let msg = test_message();

    let result = registry.tell_reliable(&ctx, &actor_id, msg, &channel).await;

    assert!(result.is_ok());
    assert!(!result.unwrap(), "should return false (outbox path)");

    let stats = channel.get_stats().await.unwrap();
    assert_eq!(
        stats.messages_sent, 1,
        "message should be in outbox channel"
    );
}

#[tokio::test]
async fn tell_reliable_sets_receiver_id_on_fallback() {
    let registry = test_registry().await;
    registry.set_actor_service(std::sync::Arc::new(UnreachableNodes)).await;
    let ctx = test_ctx();
    let actor_id = ActorId::new("target-actor", "GenServer", "test-ns", "node-b").unwrap();
    let channel = InMemoryChannel::new(
        &plexspaces_channel::ChannelScope::new("test-tenant", "test-ns"),
        ChannelConfig {
            name: "test-outbox".to_string(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let msg = test_message();

    let result = registry.tell_reliable(&ctx, &actor_id, msg, &channel).await;
    assert!(result.is_ok());

    let received = channel.try_receive(1).await.unwrap();
    assert_eq!(received.len(), 1);
    assert_eq!(received[0].receiver_id, actor_id.to_string());
}

/// A transport that cannot reach any node.
struct UnreachableNodes;

#[async_trait::async_trait]
impl crate::ActorService for UnreachableNodes {
    async fn send(
        &self,
        _: &RequestContext,
        _: &str,
        _: Message,
    ) -> Result<String, crate::actor_context::ActorSendError> {
        Err(crate::actor_context::ActorSendError::Unavailable("unreachable".into()))
    }

    async fn spawn_actor(
        &self,
        _: &RequestContext,
        _: &plexspaces_proto::actor::v1::ActorSpawnSpec,
    ) -> Result<crate::SpawnedActorRef, Box<dyn std::error::Error + Send + Sync>> {
        Err("spawn is not used by these tests".into())
    }
}

/// Records enqueues as `(destination, receiver_id)`; fails every call when `fail` is set.
struct RecordingOutbox {
    enqueued: std::sync::Mutex<Vec<(String, String)>>,
    fail: bool,
}

#[async_trait::async_trait]
impl plexspaces_common::outbox_service::OutboxService for RecordingOutbox {
    async fn enqueue(
        &self,
        _ctx: &RequestContext,
        destination_node_id: &str,
        message: Message,
    ) -> Result<String, plexspaces_common::outbox_service::OutboxServiceError> {
        if self.fail {
            return Err(plexspaces_common::outbox_service::OutboxServiceError::Disabled);
        }
        self.enqueued
            .lock()
            .unwrap()
            .push((destination_node_id.to_string(), message.receiver_id));
        Ok("id".to_string())
    }

    async fn expedite(
        &self,
        _node: &str,
    ) -> Result<u64, plexspaces_common::outbox_service::OutboxServiceError> {
        Ok(0)
    }

    async fn expedite_all(
        &self,
    ) -> Result<u64, plexspaces_common::outbox_service::OutboxServiceError> {
        Ok(0)
    }

    async fn backlog(
        &self,
        _ctx: &RequestContext,
        _destination: &str,
    ) -> Result<u64, plexspaces_common::outbox_service::OutboxServiceError> {
        Ok(0)
    }

    async fn status(
        &self,
        _ctx: &RequestContext,
    ) -> Result<
        plexspaces_proto::outbox::v1::OutboxStatus,
        plexspaces_common::outbox_service::OutboxServiceError,
    > {
        Ok(Default::default())
    }

    async fn shutdown(&self, _timeout: std::time::Duration) {}
}

#[tokio::test]
async fn tell_reliable_via_service_enqueues_for_the_actors_node_on_failure() {
    let registry = test_registry().await;
    registry.set_actor_service(std::sync::Arc::new(UnreachableNodes)).await;
    let actor_id = ActorId::new("ghost", "GenServer", "test-ns", "node-b").unwrap();
    let outbox = RecordingOutbox {
        enqueued: Default::default(),
        fail: false,
    };

    let direct = registry
        .tell_reliable_via_service(&test_ctx(), &actor_id, test_message(), &outbox)
        .await
        .unwrap();

    assert!(!direct, "stored in the outbox, not delivered directly");
    assert_eq!(
        *outbox.enqueued.lock().unwrap(),
        [("node-b".to_string(), actor_id.to_string())],
        "destination is the actor's node; receiver id is filled in"
    );
}

#[tokio::test]
async fn tell_reliable_via_service_fails_when_the_outbox_refuses() {
    let registry = test_registry().await;
    registry.set_actor_service(std::sync::Arc::new(UnreachableNodes)).await;
    let actor_id = ActorId::new("ghost", "GenServer", "test-ns", "node-b").unwrap();
    let outbox = RecordingOutbox {
        enqueued: Default::default(),
        fail: true,
    };

    let err = registry
        .tell_reliable_via_service(&test_ctx(), &actor_id, test_message(), &outbox)
        .await
        .unwrap_err();

    assert!(
        err.to_string().contains("outbox fallback also failed"),
        "{err}"
    );
}

#[tokio::test]
async fn tell_reliable_via_service_does_not_queue_a_permanent_failure() {
    let registry = test_registry().await;
    let actor_id = worker_id("ghost", "test-ns");
    let outbox = RecordingOutbox {
        enqueued: Default::default(),
        fail: false,
    };

    let err = registry
        .tell_reliable_via_service(&test_ctx(), &actor_id, test_message(), &outbox)
        .await
        .unwrap_err();

    assert!(matches!(err, ActorRegistryError::ActorNotFound(_)), "{err}");
    assert!(outbox.enqueued.lock().unwrap().is_empty());
}

#[tokio::test]
async fn tell_refuses_control_messages_from_callers() {
    let registry = test_registry().await;
    let mut message = test_message();
    message.message_type = "__EXIT__".to_string();

    let err = registry
        .tell(&test_ctx(), &worker_id("w", "test-ns"), message)
        .await
        .unwrap_err();

    assert!(
        matches!(err, ActorRegistryError::InvalidOperation(_)),
        "{err}"
    );
}

#[tokio::test]
async fn ask_refuses_control_messages_from_callers() {
    let registry = test_registry().await;
    let mut message = test_message();
    message.message_type = "__PING__".to_string();

    let err = registry
        .ask(
            &test_ctx(),
            &worker_id("w", "test-ns"),
            message,
            std::time::Duration::from_secs(1),
        )
        .await
        .unwrap_err();

    assert!(
        matches!(err, ActorRegistryError::InvalidOperation(_)),
        "{err}"
    );
}

fn worker_id(name: &str, ns: &str) -> ActorId {
    ActorId::new(name, "worker", ns, "test-node").unwrap()
}

async fn register_worker(registry: &ActorRegistry, ctx: &RequestContext, name: &str) {
    use super::ActorRegistrationParams;
    let (sender, _deliveries) = crate::recording_sender::RecordingSender::new(ctx.tenant_id());
    registry
        .register_actor(
            ctx,
            ActorRegistrationParams {
                actor_id: worker_id(name, ctx.namespace()),
                sender,
                actor_type: "worker".to_string(),
                config: None,
                instance: None,
                behavior_kind: None,
            },
        )
        .await
        .unwrap();
}

/// Sender of an actor that is draining for a graceful stop: it hands every message back.
struct DrainingSender;

#[async_trait::async_trait]
impl crate::MessageSender for DrainingSender {
    async fn tell(
        &self,
        _ctx: &RequestContext,
        message: Message,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        Err(Box::new(crate::ActorRefError::ActorStopping(Box::new(
            message,
        ))))
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[tokio::test]
async fn a_message_refused_by_a_draining_actor_that_cannot_be_reactivated_fails_loudly() {
    use super::ActorRegistrationParams;
    let registry = test_registry().await;
    let ctx = test_ctx();
    let actor_id = worker_id("draining", ctx.namespace());
    registry
        .register_actor(
            &ctx,
            ActorRegistrationParams {
                actor_id: actor_id.clone(),
                sender: std::sync::Arc::new(DrainingSender),
                actor_type: "worker".to_string(),
                config: None,
                instance: None,
                behavior_kind: None,
            },
        )
        .await
        .unwrap();

    // No virtual actor manager: there is no next incarnation to take the message, so the sender
    // is told instead of the message being dropped.
    let error = registry
        .tell(&ctx, &actor_id, test_message())
        .await
        .unwrap_err();

    assert!(
        matches!(&error, ActorRegistryError::SendFailed(text) if text.contains("stopping")),
        "{error}"
    );
}

#[tokio::test]
async fn the_type_index_picks_and_finds_actors_and_forgets_the_removed_ones() {
    let registry = test_registry().await;
    let ctx = RequestContext::new_without_auth("t1".to_string(), "ns".to_string());
    for name in ["a", "b", "c"] {
        register_worker(&registry, &ctx, name).await;
    }
    // Registering again does not duplicate the entry.
    register_worker(&registry, &ctx, "a").await;
    assert_eq!(
        registry.discover_actors_by_type(&ctx, "worker").await.len(),
        3
    );

    assert_eq!(
        registry
            .find_actor_of_type_by_name(&ctx, "worker", "b")
            .await,
        Some(worker_id("b", "ns"))
    );
    assert_eq!(
        registry
            .find_actor_of_type_by_name(&ctx, "worker", "zzz")
            .await,
        None
    );
    let picked = registry
        .pick_actor_of_type(&ctx, "worker")
        .await
        .expect("one of three");
    assert_eq!(picked.namespace(), "ns");

    // The index is per tenant and namespace.
    let other_tenant = RequestContext::new_without_auth("t2".to_string(), "ns".to_string());
    assert_eq!(
        registry.pick_actor_of_type(&other_tenant, "worker").await,
        None
    );

    for name in ["a", "b", "c"] {
        registry
            .unregister_with_cleanup(&ctx, &worker_id(name, "ns"))
            .await
            .unwrap();
    }
    assert_eq!(registry.pick_actor_of_type(&ctx, "worker").await, None);
    assert!(
        registry.actor_type_entries().await.is_empty(),
        "empty type entries are dropped"
    );
}

#[test]
fn virtual_actor_tenant_check_allows_matching_and_system_actors() {
    let ctx = RequestContext::new_without_auth("t1".to_string(), "ns".to_string());
    assert!(check_virtual_actor_tenant(&ctx, "t1").is_ok());
    assert!(check_virtual_actor_tenant(&ctx, "").is_ok());
}

#[test]
fn virtual_actor_tenant_check_rejects_cross_tenant_access() {
    let ctx = RequestContext::new_without_auth("t1".to_string(), "ns".to_string());
    let err = check_virtual_actor_tenant(&ctx, "t2").unwrap_err();
    assert!(matches!(err, ActorRegistryError::SendFailed(m) if m.contains("Tenant isolation")));
}

#[test]
fn virtual_actor_tenant_check_rejects_tenantless_caller_for_tenant_actor() {
    let ctx = RequestContext::new_without_auth(String::new(), "ns".to_string());
    let err = check_virtual_actor_tenant(&ctx, "t2").unwrap_err();
    assert!(matches!(
        err,
        ActorRegistryError::SendFailed(m) if m.contains("unauthenticated caller")
    ));
    assert!(check_virtual_actor_tenant(&ctx, "").is_ok());
}

/// Records the scopes admitted to it.
#[derive(Default)]
struct RecordingAdmission(std::sync::Mutex<Vec<(String, String)>>);

impl crate::MetricScopeAdmission for RecordingAdmission {
    fn admit_scope(&self, tenant_id: &str, namespace: &str) {
        self.0
            .lock()
            .unwrap()
            .push((tenant_id.to_string(), namespace.to_string()));
    }
}

#[tokio::test]
async fn registering_an_actor_admits_its_scope_to_the_metrics_service() {
    let admission = std::sync::Arc::new(RecordingAdmission::default());
    let registry = ActorRegistry::new(
        "test-node".to_string(),
        crate::in_memory_object_registry().await,
        admission.clone(),
    );
    let ctx = RequestContext::new_without_auth("t1".to_string(), "ns".to_string());

    register_worker(&registry, &ctx, "a").await;
    registry
        .register_virtual_actor_index(&ctx, worker_id("v", "virtual-ns"), "worker".to_string())
        .await
        .unwrap();

    assert_eq!(
        *admission.0.lock().unwrap(),
        [
            ("t1".to_string(), "ns".to_string()),
            ("t1".to_string(), "virtual-ns".to_string())
        ]
    );
}

#[test]
fn a_borrowed_key_finds_the_entry_its_owned_key_inserted_and_only_in_its_tenant() {
    use super::registry::{BorrowedKey, ScopedActorKey, ScopedKeyView};
    let id = worker_id("w", "test-ns");
    let mut map = std::collections::HashMap::new();
    map.insert(ScopedActorKey::for_tenant("t1", &id), 1);

    let hit = BorrowedKey { tenant_id: "t1", actor_id: &id };
    let other_tenant = BorrowedKey { tenant_id: "t2", actor_id: &id };
    let other_actor = worker_id("w2", "test-ns");
    let other_id = BorrowedKey { tenant_id: "t1", actor_id: &other_actor };

    assert_eq!(map.get(&hit as &dyn ScopedKeyView), Some(&1));
    assert_eq!(map.get(&other_tenant as &dyn ScopedKeyView), None);
    assert_eq!(map.get(&other_id as &dyn ScopedKeyView), None);
}

#[tokio::test]
async fn the_framework_entry_points_accept_control_messages_that_callers_may_not_send() {
    let registry = test_registry().await;
    let mut message = test_message();
    message.message_type = "__EXIT__".to_string();

    // No such actor: the refusal for a caller is `InvalidOperation`, the framework's own send
    // gets past that check and fails on the missing target instead.
    let err = registry
        .tell_framework(&test_ctx(), &worker_id("w", "test-ns"), message)
        .await
        .unwrap_err();

    assert!(!matches!(err, ActorRegistryError::InvalidOperation(_)), "{err}");
}
