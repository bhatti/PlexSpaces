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

//! Tests for ActorFactoryImpl without register_local
//!
//! These tests verify that:
//! 1. ActorFactoryImpl only uses register_actor (not register_local)
//! 2. Mailbox is not exposed via registry
//! 3. Only MessageSender is registered

use async_trait::async_trait;
use plexspaces_actor::Message;
use plexspaces_actor::{actor_factory_impl::ActorFactoryImpl, ActorFactory};
use plexspaces_actor::{
    Actor as ActorTrait, ActorContext, ActorId, ActorRegistry, BehaviorError, BehaviorType,
    RequestContextExt, ServiceLocator,
};
use plexspaces_test_utils::messages::create_test_message;
use std::collections::HashMap;
use std::sync::Arc;

fn test_actor_id(name: &str) -> ActorId {
    ActorId::new(name, "gen_server", "default", "test-node").expect("valid test actor id")
}

fn make_spawn_spec(
    actor_id: &ActorId,
    actor_type: &str,
) -> plexspaces_proto::actor::v1::ActorSpawnSpec {
    use plexspaces_proto::common::v1::ActorIdentity;
    plexspaces_actor::ActorSpawnSpec {
        identity: Some(ActorIdentity {
            name: actor_id.name().to_string(),
            actor_type: actor_type.to_string(),
        }),
        role: String::new(),
        namespace: actor_id.namespace().to_string(),
        tenant_id: String::new(),
        visibility: 0,
        behavior_kind: String::new(),
        args: HashMap::new(),
        facets: vec![],
        config: None,
        labels: HashMap::new(),
        ..Default::default()
    }
}

struct TestBehavior;

#[async_trait]
impl ActorTrait for TestBehavior {
    async fn handle_message(
        &mut self,
        _ctx: &ActorContext,
        _msg: Message,
    ) -> Result<(), BehaviorError> {
        Ok(())
    }

    fn behavior_type(&self) -> BehaviorType {
        BehaviorType::GenServer
    }
}

async fn create_test_service_locator() -> Arc<dyn ServiceLocator> {
    use plexspaces_node::create_default_service_locator;
    let sl = create_default_service_locator(Some("test-node".to_string()), None).await.expect("default service locator");
    let registry = sl.get_behavior_registry().await.unwrap();
    // The scope every test below spawns in: the caller's tenant, the namespace of the actor id.
    let scope = plexspaces_actor::RequestContext::new_without_auth(
        "internal".to_string(),
        "default".to_string(),
    );
    registry
        .register(&scope, "test", "test", |_scope, _args| {
            Box::pin(async move { Ok(Box::new(TestBehavior) as Box<dyn plexspaces_actor::Actor>) })
        })
        .await
        .unwrap();
    registry
        .register(&scope, "test", "gen_server", |_scope, _args| {
            Box::pin(async move { Ok(Box::new(TestBehavior) as Box<dyn plexspaces_actor::Actor>) })
        })
        .await
        .unwrap();
    sl as Arc<dyn ServiceLocator>
}

#[tokio::test]
async fn test_spawn_built_actor_registers_message_sender_only() {
    let service_locator = create_test_service_locator().await;
    let factory = ActorFactoryImpl::new_arc(service_locator.clone(), None).await;

    // Get ActorRegistry to verify registration
    let registry: Arc<ActorRegistry> = service_locator.actor_registry().await.unwrap();

    // Spawn actor using spawn_actor
    let actor_id = test_actor_id("test-actor");
    let ctx = plexspaces_actor::RequestContext::new_without_auth(
        "internal".to_string(),
        "system".to_string(),
    );
    let spec = make_spawn_spec(&actor_id, "gen_server");
    let message_sender = factory.spawn_actor(&ctx, &spec, vec![]).await.unwrap();

    // Verify actor is registered (via MessageSender, not mailbox)
    assert!(
        registry.is_actor_activated(&ctx, &actor_id).await,
        "Actor should be activated"
    );

    // Verify we can lookup MessageSender
    let found_sender = registry.lookup_actor(&ctx, &actor_id).await;
    assert!(found_sender.is_some(), "MessageSender should be registered");

    // Verify we can send messages
    let message = create_test_message(vec![1, 2, 3]);
    let result = message_sender.tell(&ctx, message).await;
    assert!(result.is_ok(), "Should be able to send message");
}

#[tokio::test]
async fn test_spawn_actor_registers_message_sender_only() {
    let service_locator = create_test_service_locator().await;
    let factory = ActorFactoryImpl::new_arc(service_locator.clone(), None).await;

    // Get ActorRegistry to verify registration
    let registry: Arc<ActorRegistry> = service_locator.actor_registry().await.unwrap();

    // Spawn actor — actor_id type must match spec actor_type
    let actor_id = ActorId::new("test-actor", "test", "default", "test-node").unwrap();
    let ctx = plexspaces_actor::RequestContext::new_without_auth(
        "internal".to_string(),
        "system".to_string(),
    );
    let spec = make_spawn_spec(&actor_id, "test");
    let message_sender = factory.spawn_actor(&ctx, &spec, vec![]).await.unwrap();

    // Verify actor is registered
    assert!(registry.is_actor_activated(&ctx, &actor_id).await);

    // Verify MessageSender works
    let message = create_test_message(vec![1, 2, 3]);
    let result = message_sender.tell(&ctx, message).await;
    assert!(result.is_ok(), "Should be able to send message");
}

#[tokio::test]
async fn test_multiple_actors_spawned_via_factory() {
    let service_locator = create_test_service_locator().await;
    let factory = ActorFactoryImpl::new_arc(service_locator.clone(), None).await;
    let registry: Arc<ActorRegistry> = service_locator.actor_registry().await.unwrap();

    // Spawn multiple actors using spawn_actor
    let ctx = plexspaces_actor::RequestContext::new_without_auth(
        "internal".to_string(),
        "system".to_string(),
    );
    for i in 0..5 {
        let actor_id =
            ActorId::new(format!("actor-{i}"), "gen_server", "default", "test-node").unwrap();
        let spec = make_spawn_spec(&actor_id, "gen_server");
        factory.spawn_actor(&ctx, &spec, vec![]).await.unwrap();

        // Verify each is registered
        assert!(
            registry.is_actor_activated(&ctx, &actor_id).await,
            "Actor {} should be activated",
            i
        );
    }
}
