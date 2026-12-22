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

//! Tests of activation bookkeeping.

use std::collections::HashMap;

use plexspaces_proto::actor::v1::ActorSpawnSpec;
use plexspaces_proto::common::v1::{ActorIdentity, Message};

use super::common::{
    create_test_manager, create_test_virtual_actor_facet, test_actor_id, test_ctx, test_spec,
    TEST_TENANT,
};
use crate::virtual_actor_manager::VirtualActorError;
use crate::ActorId;

fn queued(id: &str) -> Message {
    Message {
        id: id.to_string(),
        ..Default::default()
    }
}

#[tokio::test]
async fn test_take_pending_messages() {
    let manager = create_test_manager().await;
    let ctx = test_ctx();

    let actor_id = test_actor_id("test-actor");

    // Initially no pending messages
    assert!(manager.take_pending_messages(&ctx, &actor_id).is_empty());

    let handles: Vec<_> = ["msg1", "msg2"]
        .into_iter()
        .map(|id| manager.queue_message(&ctx, &actor_id, queued(id)).unwrap())
        .collect();

    let messages = manager.take_pending_messages(&ctx, &actor_id);
    assert_eq!(messages.len(), 2);

    // Verify messages are removed
    assert!(manager.take_pending_messages(&ctx, &actor_id).is_empty());
    // Withdrawing a message that an activation already took is a no-op.
    drop(handles);
    assert!(manager.take_pending_messages(&ctx, &actor_id).is_empty());
}

#[tokio::test]
async fn test_queue_message() {
    let manager = create_test_manager().await;
    let ctx = test_ctx();

    let actor_id = test_actor_id("test-actor");
    let _queued = manager
        .queue_message(&ctx, &actor_id, queued("msg1"))
        .unwrap();

    let messages = manager.take_pending_messages(&ctx, &actor_id);
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].0.id, "msg1");
}

#[tokio::test]
async fn dropping_the_queue_handle_withdraws_only_its_message() {
    let manager = create_test_manager().await;
    let ctx = test_ctx();
    let actor_id = test_actor_id("test-actor");

    let kept = manager
        .queue_message(&ctx, &actor_id, queued("kept"))
        .unwrap();
    let withdrawn = manager
        .queue_message(&ctx, &actor_id, queued("withdrawn"))
        .unwrap();
    drop(withdrawn);

    let messages = manager.take_pending_messages(&ctx, &actor_id);
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].0.id, "kept");
    drop(kept);
}

#[tokio::test]
async fn messages_with_the_same_or_no_id_are_withdrawn_one_each() {
    let manager = create_test_manager().await;
    let ctx = test_ctx();
    let actor_id = test_actor_id("test-actor");

    let mut first = queued("");
    first.payload = b"first".to_vec();
    let mut second = queued("");
    second.payload = b"second".to_vec();
    let kept = manager.queue_message(&ctx, &actor_id, first).unwrap();
    let withdrawn = manager.queue_message(&ctx, &actor_id, second).unwrap();
    drop(withdrawn);

    let messages = manager.take_pending_messages(&ctx, &actor_id);
    assert_eq!(messages.len(), 1);
    assert_eq!(
        messages[0].0.payload, b"first",
        "the other empty-id message is untouched"
    );
    drop(kept);
}

#[tokio::test]
async fn the_activation_queue_of_an_instance_is_bounded() {
    use crate::virtual_actor_manager::MAX_PENDING_MESSAGES_PER_INSTANCE;
    let manager = create_test_manager().await;
    let ctx = test_ctx();
    let actor_id = test_actor_id("test-actor");

    let handles: Vec<_> = (0..MAX_PENDING_MESSAGES_PER_INSTANCE)
        .map(|n| {
            manager
                .queue_message(&ctx, &actor_id, queued(&format!("m{n}")))
                .unwrap()
        })
        .collect();
    let overflow = manager.queue_message(&ctx, &actor_id, queued("overflow"));

    assert!(
        matches!(overflow, Err(VirtualActorError::ActivationFailed(m)) if m.contains("already queued"))
    );
    // Another instance has a queue of its own.
    let other = manager.queue_message(&ctx, &test_actor_id("other-actor"), queued("fits"));
    assert!(other.is_ok());
    drop(handles);
    assert!(manager.take_pending_messages(&ctx, &actor_id).is_empty());
}

#[tokio::test]
async fn test_get_facet() {
    let manager = create_test_manager().await;
    let ctx = test_ctx();

    let actor_id = test_actor_id("test-actor");
    let facet = create_test_virtual_actor_facet();

    manager
        .register(
            &ctx,
            actor_id.clone(),
            facet.clone(),
            test_spec("gen_server", "namespace", TEST_TENANT),
        )
        .await
        .unwrap();

    // Get facet
    let retrieved_facet = manager.get_facet(&ctx, &actor_id).await;
    assert!(retrieved_facet.is_ok());
}

#[tokio::test]
async fn test_get_facet_not_found() {
    let manager = create_test_manager().await;
    let ctx = test_ctx();

    let result = manager.get_facet(&ctx, &test_actor_id("nonexistent")).await;
    match result.unwrap_err() {
        VirtualActorError::ActorNotFound(_) => {}
        _ => panic!("Expected ActorNotFound error"),
    }
}

#[tokio::test]
async fn test_get_facet_type_level_registration() {
    let manager = create_test_manager().await;
    let ctx = test_ctx();

    // Register virtual actor type (no facet instance)
    manager
        .register_virtual_actor_definition(plexspaces_test_utils::actors::virtual_actor_type_spec(
            &"test-type".to_string(),
            &"namespace".to_string(),
            &"test-tenant".to_string(),
            vec![plexspaces_test_utils::actors::proto_facet(
                "virtual_actor",
                &[("idle_timeout", "5m"), ("activation_strategy", "lazy")],
            )],
        ))
        .await
        .unwrap();

    // Try to get facet for type-level registration - should fail
    // (type-level registrations don't have facet instances, only config)
    let actor_id = ActorId::new("instance-1", "test-type", "namespace", "node-1").unwrap();

    // This actor_id is virtual (type-level) but has no facet instance
    assert!(manager.is_virtual(&ctx, &actor_id).await);

    // get_facet() should fail for type-level registrations — no facet instance exists yet,
    // only type-level config. The registry returns ActorNotFound (not ActivationFailed).
    let result = manager.get_facet(&ctx, &actor_id).await;
    match result.unwrap_err() {
        VirtualActorError::ActorNotFound(_) => {}
        _ => panic!(
            "Expected ActorNotFound error for type-level registration (no instance spawned yet)"
        ),
    }
}

#[tokio::test]
async fn test_mark_activated() {
    let manager = create_test_manager().await;
    let ctx = test_ctx();

    let actor_id = test_actor_id("test-actor");
    let facet = create_test_virtual_actor_facet();

    manager
        .register(
            &ctx,
            actor_id.clone(),
            facet,
            test_spec("gen_server", "namespace", TEST_TENANT),
        )
        .await
        .unwrap();

    // Mark as activated
    let result = manager.mark_activated(&ctx, &actor_id).await;
    assert!(result.is_ok());
}

#[tokio::test]
async fn test_mark_activated_not_virtual() {
    let manager = create_test_manager().await;
    let ctx = test_ctx();

    let actor_id = ActorId::new("not-virtual", "gen_server", "namespace", "node-1").unwrap();

    let result = manager.mark_activated(&ctx, &actor_id).await;
    match result.unwrap_err() {
        VirtualActorError::ActorNotFound(_) => {}
        _ => panic!("Expected ActorNotFound error"),
    }
}

#[tokio::test]
async fn test_is_active() {
    let manager = create_test_manager().await;
    let ctx = test_ctx();

    let actor_id = ActorId::new("test-actor", "gen_server", "namespace", "node-1").unwrap();

    // Not registered, should return false
    assert!(!manager.is_active(&ctx, &actor_id).await);

    // Register as virtual
    let facet = create_test_virtual_actor_facet();

    manager
        .register(
            &ctx,
            actor_id.clone(),
            facet,
            test_spec("gen_server", "namespace", TEST_TENANT),
        )
        .await
        .unwrap();

    // Registered but not active (ActorRegistry doesn't have it)
    // is_active() checks ActorRegistry.is_actor_state_active() which will return false
    assert!(!manager.is_active(&ctx, &actor_id).await);
}

/// Virtual actors are never removed from registry on explicit stop.
/// prime_instance_from_definition always refreshes spec from definition args.
#[tokio::test]
async fn test_virtual_actor_retained_after_stop() {
    let manager = create_test_manager().await;
    let ctx = test_ctx();
    let actor_id = ActorId::new("session-1", "abstractions_wasm", "ns", "node-1").unwrap();
    let facet = create_test_virtual_actor_facet();

    let spec = ActorSpawnSpec {
        identity: Some(ActorIdentity {
            name: "session-1".to_string(),
            actor_type: "abstractions_wasm".to_string(),
        }),
        role: String::new(),
        namespace: "ns".to_string(),
        tenant_id: TEST_TENANT.to_string(),
        behavior_kind: "GenServer".to_string(),
        args: HashMap::from([("initial_count".to_string(), "7".to_string())]),
        facets: vec![],
        ..Default::default()
    };
    manager
        .register(&ctx, actor_id.clone(), facet, spec)
        .await
        .unwrap();
    // Simulate stop: no changes to VirtualActorManager — instance stays registered
    assert!(
        manager.get_metadata(&ctx, &actor_id).await.is_some(),
        "instance must be retained after stop"
    );
    assert!(
        manager.is_virtual(&ctx, &actor_id).await,
        "is_virtual must remain true after stop"
    );
}
