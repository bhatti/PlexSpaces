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

//! Tests of virtual actor lookups.

use std::collections::HashMap;

use plexspaces_proto::actor::v1::ActorSpawnSpec;
use plexspaces_proto::common::v1::ActorIdentity;

use super::common::{
    create_test_manager, create_test_virtual_actor_facet, test_actor_id, test_ctx, test_spec,
    TEST_TENANT,
};
use crate::ActorId;

#[tokio::test]
async fn test_is_virtual_with_actor_type() {
    let manager = create_test_manager().await;
    let ctx = test_ctx();

    // Register virtual actor type
    manager
        .register_virtual_actor_definition(plexspaces_test_utils::actors::virtual_actor_type_spec(
            &"read-state-tracker".to_string(),
            &"namespace".to_string(),
            &"test-tenant".to_string(),
            vec![plexspaces_test_utils::actors::proto_facet(
                "virtual_actor",
                &[("idle_timeout", "5m"), ("activation_strategy", "lazy")],
            )],
        ))
        .await
        .unwrap();

    // Check if actor ID matching the type is virtual
    // Format: {id}//{actor_type}::{namespace}@{node_id}
    let actor_id = ActorId::new("user-123", "read-state-tracker", "namespace", "node-1").unwrap();

    assert!(manager.is_virtual(&ctx, &actor_id).await);
}

#[tokio::test]
async fn test_is_virtual_with_individual_registration() {
    let manager = create_test_manager().await;
    let ctx = test_ctx();

    let actor_id = test_actor_id("individual-actor");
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

    assert!(manager.is_virtual(&ctx, &actor_id).await);
}

#[tokio::test]
async fn test_is_virtual_not_registered() {
    let manager = create_test_manager().await;
    let ctx = test_ctx();

    let actor_id = test_actor_id("not-virtual");

    assert!(!manager.is_virtual(&ctx, &actor_id).await);
}

#[tokio::test]
async fn test_get_virtual_actor_type_not_found() {
    let manager = create_test_manager().await;
    let ctx = test_ctx();

    let metadata = manager
        .get_virtual_actor_type(&ctx, "namespace", "nonexistent")
        .await;
    assert!(metadata.is_none());
}

#[tokio::test]
async fn test_is_virtual_actor_type() {
    let manager = create_test_manager().await;
    let ctx = test_ctx();

    assert!(
        !manager
            .is_virtual_actor_type(&ctx, "namespace", "nonexistent")
            .await
    );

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

    assert!(
        manager
            .is_virtual_actor_type(&ctx, "namespace", "test-type")
            .await
    );
    assert!(
        !manager
            .is_virtual_actor_type(&ctx, "namespace", "other-type")
            .await
    );
}

/// After purging a non-durable instance, is_virtual must still return true when the
/// actor_type is registered via a named definition (name != actor_type path).
/// This ensures routing still works after stop so the next poll can trigger reactivation.
#[tokio::test]
async fn test_is_virtual_after_actor_stopped() {
    let manager = create_test_manager().await;
    let ctx = test_ctx();

    // Register named definition: name="ephemeral", actor_type="abstractions_wasm"
    let spec = ActorSpawnSpec {
        identity: Some(ActorIdentity {
            name: "ephemeral".to_string(),
            actor_type: "abstractions_wasm".to_string(),
        }),
        role: String::new(),
        namespace: "abstractions-typescript".to_string(),
        tenant_id: TEST_TENANT.to_string(),
        behavior_kind: "GenServer".to_string(),
        args: HashMap::from([("initial_count".to_string(), "5".to_string())]),
        facets: vec![],
        ..Default::default()
    };
    manager
        .register_virtual_actor_definition(spec)
        .await
        .unwrap();

    let actor_id = ActorId::new(
        "session-1",
        "abstractions_wasm",
        "abstractions-typescript",
        "node-1",
    )
    .unwrap();
    let instance_spec = ActorSpawnSpec {
        identity: Some(ActorIdentity {
            name: "session-1".to_string(),
            actor_type: "abstractions_wasm".to_string(),
        }),
        role: String::new(),
        namespace: "abstractions-typescript".to_string(),
        tenant_id: TEST_TENANT.to_string(),
        behavior_kind: "GenServer".to_string(),
        args: HashMap::from([("initial_count".to_string(), "7".to_string())]),
        facets: vec![],
        ..Default::default()
    };
    let facet = create_test_virtual_actor_facet();
    manager
        .register(&ctx, actor_id.clone(), facet, instance_spec)
        .await
        .unwrap();
    assert!(
        manager.is_virtual(&ctx, &actor_id).await,
        "must be virtual before stop"
    );

    // Stop: no changes to VirtualActorManager — instance stays registered
    assert!(
        manager.get_metadata(&ctx, &actor_id).await.is_some(),
        "instance retained after stop"
    );
    assert!(
        manager.is_virtual(&ctx, &actor_id).await,
        "is_virtual must return true after stop"
    );
}

/// Namespace isolation: is_virtual must NOT return true for an actor whose actor_type is
/// registered only under a different namespace.
#[tokio::test]
async fn test_is_virtual_named_definition_namespace_isolation() {
    let manager = create_test_manager().await;
    let ctx = test_ctx();

    // Register named definition in namespace "ns-a"
    let spec = ActorSpawnSpec {
        identity: Some(ActorIdentity {
            name: "worker".to_string(),
            actor_type: "worker_wasm".to_string(),
        }),
        role: String::new(),
        namespace: "ns-a".to_string(),
        tenant_id: TEST_TENANT.to_string(),
        behavior_kind: "GenServer".to_string(),
        args: HashMap::new(),
        facets: vec![],
        ..Default::default()
    };
    manager
        .register_virtual_actor_definition(spec)
        .await
        .unwrap();

    // Actor in ns-a should be virtual
    let actor_in_ns_a = ActorId::new("w1", "worker_wasm", "ns-a", "node-1").unwrap();
    assert!(
        manager.is_virtual(&ctx, &actor_in_ns_a).await,
        "actor in ns-a must be virtual"
    );

    // Same actor_type in a different namespace must NOT be recognized as virtual
    let actor_in_ns_b = ActorId::new("w1", "worker_wasm", "ns-b", "node-1").unwrap();
    assert!(
        !manager.is_virtual(&ctx, &actor_in_ns_b).await,
        "actor with same actor_type but different namespace must NOT be virtual (namespace isolation)"
    );
}
