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

//! Tests of the pure parts of spawning from a spec and adopting a built actor.

use plexspaces_proto::actor::v1::{ActorConfig, ActorSpawnSpec};
use plexspaces_proto::common::v1::ActorIdentity;

use crate::actor_factory_impl::built_actor::normalize_actor_id;
use crate::actor_factory_impl::spawn::{
    mailbox_config_for, resolve_spawn_identity, wants_durable_mailbox,
};
use crate::{ActorId, RequestContext, RequestContextExt};

fn spec(name: &str, namespace: &str) -> ActorSpawnSpec {
    ActorSpawnSpec {
        identity: Some(ActorIdentity {
            name: name.to_string(),
            actor_type: "worker".to_string(),
        }),
        namespace: namespace.to_string(),
        ..Default::default()
    }
}

fn caller() -> RequestContext {
    RequestContext::new_without_auth("acme".to_string(), "caller-ns".to_string())
}

#[test]
fn identity_uses_the_spec_name_and_namespace() {
    let (id, namespace) =
        resolve_spawn_identity(&caller(), &spec("w1", "app-ns"), "node1").unwrap();
    assert_eq!(namespace, "app-ns");
    assert_eq!(id, ActorId::new("w1", "worker", "app-ns", "node1").unwrap());
}

#[test]
fn identity_falls_back_to_the_callers_namespace() {
    let (id, namespace) = resolve_spawn_identity(&caller(), &spec("w1", ""), "node1").unwrap();
    assert_eq!(namespace, "caller-ns");
    assert_eq!(id.namespace(), "caller-ns");
}

#[test]
fn an_unnamed_actor_gets_a_unique_ulid_name() {
    let (first, _) = resolve_spawn_identity(&caller(), &spec("", "ns"), "node1").unwrap();
    let (second, _) = resolve_spawn_identity(&caller(), &spec("", "ns"), "node1").unwrap();
    assert_eq!(first.name().len(), 26);
    assert_ne!(first.name(), second.name());
}

#[test]
fn mailbox_capacity_follows_the_spec_only_when_set() {
    let default_capacity = mailbox_config_for(&ActorSpawnSpec::default()).capacity;
    let mut sized = ActorSpawnSpec::default();
    sized.config = Some(ActorConfig {
        max_mailbox_size: 42,
        ..Default::default()
    });
    assert_eq!(mailbox_config_for(&sized).capacity, 42);

    let mut unsized_spec = ActorSpawnSpec::default();
    unsized_spec.config = Some(ActorConfig::default());
    assert_eq!(mailbox_config_for(&unsized_spec).capacity, default_capacity);
}

#[test]
fn a_durable_mailbox_is_requested_by_enable_persistence() {
    assert!(!wants_durable_mailbox(&ActorSpawnSpec::default()));
    let mut durable = ActorSpawnSpec::default();
    durable.config = Some(ActorConfig {
        enable_persistence: true,
        ..Default::default()
    });
    assert!(wants_durable_mailbox(&durable));
}

#[test]
fn an_id_for_another_node_is_moved_to_the_local_node() {
    let placeholder = ActorId::new("a", "worker", "ns", "local").unwrap();
    let normalized = normalize_actor_id(&placeholder, "node1").unwrap();
    assert_eq!(normalized.node_id(), "node1");
    assert_eq!(normalized.name(), "a");
}

#[test]
fn an_id_already_on_the_local_node_is_unchanged() {
    let id = ActorId::new("a", "worker", "ns", "node1").unwrap();
    assert_eq!(normalize_actor_id(&id, "node1").unwrap(), id);
}

mod mailbox_idempotency {
    use super::*;
    use crate::actor_factory_impl::ActorFactoryImpl;
    use crate::test_service_locator::TestServiceLocatorStub;
    use plexspaces_channel::mailbox::InMemoryIdempotencyStore;
    use std::sync::Arc;
    use std::time::Duration;

    fn keyed(key: &str) -> plexspaces_proto::common::v1::Message {
        let mut message = plexspaces_channel::mailbox::new_message(b"payload".to_vec());
        message.idempotency_key = key.to_string();
        message
    }

    async fn delivered(factory: &ActorFactoryImpl, name: &str, key: &str) -> usize {
        let scope = caller();
        let (id, _) = resolve_spawn_identity(&scope, &spec(name, "ns"), "node1").unwrap();
        let (mailbox, mut receiver) =
            factory.create_mailbox(&scope, &spec(name, "ns"), &id).await.unwrap();
        mailbox.enqueue(keyed(key)).await.unwrap();
        mailbox.enqueue(keyed(key)).await.unwrap();
        mailbox.close_intake();
        // The first copy is always delivered, so it gets the generous wait; a second copy would
        // be queued before it, so the short wait only has to cover the pump hand-over.
        assert!(receiver.dequeue_with_timeout(Some(Duration::from_secs(10))).await.is_some());
        let mut count = 1;
        while receiver.dequeue_with_timeout(Some(Duration::from_millis(500))).await.is_some() {
            count += 1;
        }
        count
    }

    #[tokio::test]
    async fn a_message_key_sent_twice_to_an_actor_is_delivered_once() {
        let store = Arc::new(InMemoryIdempotencyStore::new(100, Duration::from_secs(60)));
        let factory = ActorFactoryImpl::new(Arc::new(TestServiceLocatorStub::new()), None, Some(store));
        assert_eq!(delivered(&factory, "w1", "key-1").await, 1);
    }

    #[tokio::test]
    async fn without_a_store_every_copy_is_delivered() {
        let factory = ActorFactoryImpl::new(Arc::new(TestServiceLocatorStub::new()), None, None);
        assert_eq!(delivered(&factory, "w2", "key-1").await, 2);
    }
}
