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

//! Registration, lookup, discovery, removal and tenant isolation.

use super::*;

#[tokio::test]
async fn test_register_and_lookup() {
    let registry = new_registry().await;

    let ctx =
        RequestContext::new_without_auth("test-tenant".to_string(), "test-namespace".to_string());
    let registration = create_test_registration("test-actor@node1", ObjectType::ObjectTypeActor);
    registry.register(&ctx, registration.clone()).await.unwrap();

    let found = registry
        .lookup(&ctx, ObjectType::ObjectTypeActor, "test-actor@node1")
        .await
        .unwrap();

    assert!(found.is_some());
    let found_reg = found.unwrap();
    assert_eq!(found_reg.object_id, "test-actor@node1");
    assert_eq!(found_reg.grpc_address, "http://test-node:8000");
}

#[tokio::test]
async fn test_register_upsert() {
    let registry = new_registry().await;

    let ctx =
        RequestContext::new_without_auth("test-tenant".to_string(), "test-namespace".to_string());
    let mut registration =
        create_test_registration("test-actor@node1", ObjectType::ObjectTypeActor);
    registry.register(&ctx, registration.clone()).await.unwrap();

    // Re-register with updated address (upsert)
    registration.grpc_address = "http://new-node:9000".to_string();
    registry.register(&ctx, registration).await.unwrap();

    let found = registry
        .lookup(&ctx, ObjectType::ObjectTypeActor, "test-actor@node1")
        .await
        .unwrap()
        .unwrap();

    assert_eq!(found.grpc_address, "http://new-node:9000");
}

#[tokio::test]
async fn test_unregister() {
    let registry = new_registry().await;

    let ctx =
        RequestContext::new_without_auth("test-tenant".to_string(), "test-namespace".to_string());
    let registration = create_test_registration("test-actor@node1", ObjectType::ObjectTypeActor);
    registry.register(&ctx, registration).await.unwrap();

    registry
        .unregister(&ctx, ObjectType::ObjectTypeActor, "test-actor@node1")
        .await
        .unwrap();

    let found = registry
        .lookup(&ctx, ObjectType::ObjectTypeActor, "test-actor@node1")
        .await
        .unwrap();

    assert!(found.is_none());
}

#[tokio::test]
async fn test_register_rejects_duplicate_node_id_for_node_objects() {
    let registry = new_registry().await;

    let ctx = RequestContext::system_admin().with_namespace("test-namespace".to_string());

    let mut reg1 = create_test_registration("node-1", ObjectType::ObjectTypeNode);
    reg1.node_id = "node-1".to_string();
    reg1.object_category = "Node".to_string();
    registry.register(&ctx, reg1).await.unwrap();

    let mut reg2 = create_test_registration("_unknown_1", ObjectType::ObjectTypeNode);
    reg2.node_id = "node-1".to_string();
    reg2.object_category = "Node".to_string();

    let result = registry.register(&ctx, reg2).await;
    assert!(matches!(
        result,
        Err(ObjectRegistryError::InvalidInput(ref text))
            if text == "node_id 'node-1' is already registered to a different node object"
    ));
}

#[tokio::test]
async fn discover_pages_of_a_tenant_are_not_shortened_by_other_tenants() {
    let registry = new_registry().await;
    let (a, b) = (
        RequestContext::new_without_auth("tenant-a".to_string(), "ns".to_string()),
        RequestContext::new_without_auth("tenant-b".to_string(), "ns".to_string()),
    );
    for i in 0..3 {
        for ctx in [&a, &b] {
            let reg = create_test_registration(&format!("actor-{i}"), ObjectType::ObjectTypeActor);
            registry.register(ctx, reg).await.unwrap();
        }
    }
    let page = |offset| DiscoverOptions {
        object_type: Some(ObjectType::ObjectTypeActor),
        offset,
        limit: 2,
        ..Default::default()
    };

    assert_eq!(registry.discover(&a, page(0)).await.unwrap().len(), 2);
    assert_eq!(registry.discover(&a, page(2)).await.unwrap().len(), 1);
}

#[tokio::test]
async fn test_discover_by_type() {
    let registry = new_registry().await;

    let ctx =
        RequestContext::new_without_auth("test-tenant".to_string(), "test-namespace".to_string());

    let reg1 = create_test_registration("actor1@node1", ObjectType::ObjectTypeActor);
    registry.register(&ctx, reg1).await.unwrap();

    let reg2 = create_test_registration("actor2@node1", ObjectType::ObjectTypeActor);
    registry.register(&ctx, reg2).await.unwrap();

    let reg3 = create_test_registration("ts1", ObjectType::ObjectTypeTuplespace);
    registry.register(&ctx, reg3).await.unwrap();

    let actors = registry
        .discover(
            &ctx,
            DiscoverOptions {
                object_type: Some(ObjectType::ObjectTypeActor),
                limit: 100,
                ..Default::default()
            },
        )
        .await
        .unwrap();

    assert_eq!(actors.len(), 2);
}

#[tokio::test]
async fn test_tenant_isolation() {
    let registry = new_registry().await;

    let ctx1 = RequestContext::new_without_auth("tenant-1".to_string(), "namespace-1".to_string());
    let ctx2 = RequestContext::new_without_auth("tenant-2".to_string(), "namespace-1".to_string());

    let reg1 = create_test_registration("actor-1", ObjectType::ObjectTypeActor);
    registry.register(&ctx1, reg1).await.unwrap();

    // Different tenant should not see the registration
    let found = registry
        .lookup(&ctx2, ObjectType::ObjectTypeActor, "actor-1")
        .await
        .unwrap();
    assert!(found.is_none());
}

#[tokio::test]
async fn test_count() {
    let registry = new_registry().await;

    let ctx =
        RequestContext::new_without_auth("test-tenant".to_string(), "test-namespace".to_string());

    let reg1 = create_test_registration("actor1@node1", ObjectType::ObjectTypeActor);
    registry.register(&ctx, reg1).await.unwrap();

    let reg2 = create_test_registration("actor2@node1", ObjectType::ObjectTypeActor);
    registry.register(&ctx, reg2).await.unwrap();

    let count = registry
        .count(&ctx, Some(ObjectType::ObjectTypeActor))
        .await
        .unwrap();
    assert_eq!(count, 2);

    let total = registry.count(&ctx, None).await.unwrap();
    assert_eq!(total, 2);
}

#[tokio::test]
async fn test_list_tenant_ids_by_object_type_for_admin_reads_distinct_application_tenants() {
    let registry = new_registry().await;

    let tenant_a_ns1 = RequestContext::new_without_auth("tenant-a".to_string(), "ns-1".to_string());
    let tenant_a_ns2 = RequestContext::new_without_auth("tenant-a".to_string(), "ns-2".to_string());
    let tenant_b_ns1 = RequestContext::new_without_auth("tenant-b".to_string(), "ns-1".to_string());
    let admin_ctx = RequestContext::new_without_auth(String::new(), String::new()).with_admin(true);

    registry
        .register(
            &tenant_a_ns1,
            create_test_registration("app-a-1", ObjectType::ObjectTypeApplication),
        )
        .await
        .unwrap();
    registry
        .register(
            &tenant_a_ns2,
            create_test_registration("app-a-2", ObjectType::ObjectTypeApplication),
        )
        .await
        .unwrap();
    registry
        .register(
            &tenant_b_ns1,
            create_test_registration("app-b-1", ObjectType::ObjectTypeApplication),
        )
        .await
        .unwrap();
    registry
        .register(
            &tenant_b_ns1,
            create_test_registration("actor-b-1", ObjectType::ObjectTypeActor),
        )
        .await
        .unwrap();

    let tenant_ids = registry
        .list_tenant_ids_by_object_type(&admin_ctx, ObjectType::ObjectTypeApplication, 0, 10)
        .await
        .unwrap();

    assert_eq!(
        tenant_ids,
        vec!["tenant-a".to_string(), "tenant-b".to_string()]
    );
    assert_eq!(
        registry
            .count_tenant_ids_by_object_type(&admin_ctx, ObjectType::ObjectTypeApplication)
            .await
            .unwrap(),
        2
    );
}

#[tokio::test]
async fn test_list_tenant_ids_by_object_type_for_authenticated_non_admin_returns_request_tenant() {
    let registry = new_registry().await;

    let tenant_a_ctx = RequestContext::new("tenant-a".to_string(), String::new(), true).unwrap();
    let tenant_b_ctx = RequestContext::new_without_auth("tenant-b".to_string(), "ns-1".to_string());

    registry
        .register(
            &tenant_b_ctx,
            create_test_registration("app-b-1", ObjectType::ObjectTypeApplication),
        )
        .await
        .unwrap();

    let tenant_ids = registry
        .list_tenant_ids_by_object_type(&tenant_a_ctx, ObjectType::ObjectTypeApplication, 0, 10)
        .await
        .unwrap();

    assert_eq!(tenant_ids, vec!["tenant-a".to_string()]);
    assert_eq!(
        registry
            .count_tenant_ids_by_object_type(&tenant_a_ctx, ObjectType::ObjectTypeApplication)
            .await
            .unwrap(),
        1
    );
}

// ----- Health lifecycle tests -----

// ----- Key length (page token bound) -----

#[tokio::test]
async fn register_accepts_maximum_length_keys_and_rejects_longer_ones() {
    let registry = new_registry().await;
    let longest = "k".repeat(crate::MAX_KEY_FIELD_LEN);
    let ctx = RequestContext::new_without_auth(longest.clone(), longest.clone());

    registry
        .register(
            &ctx,
            create_test_registration(&longest, ObjectType::ObjectTypeActor),
        )
        .await
        .unwrap();

    let too_long = format!("{longest}k");
    let long_id = create_test_registration(&too_long, ObjectType::ObjectTypeActor);
    let long_tenant = RequestContext::new_without_auth(too_long.clone(), "ns".to_string());
    let long_namespace = RequestContext::new_without_auth("t".to_string(), too_long.clone());
    for (ctx, registration) in [
        (&ctx, long_id),
        (
            &long_tenant,
            create_test_registration("a", ObjectType::ObjectTypeActor),
        ),
        (
            &long_namespace,
            create_test_registration("a", ObjectType::ObjectTypeActor),
        ),
    ] {
        assert!(matches!(
            registry.register(ctx, registration).await,
            Err(ObjectRegistryError::InvalidInput(_))
        ));
    }
}

#[tokio::test]
async fn register_rejects_nul_in_tenant_namespace_and_object_id() {
    let registry = new_registry().await;
    let plain = RequestContext::new_without_auth("t".to_string(), "ns".to_string());
    let nul_tenant = RequestContext::new_without_auth("t\0x".to_string(), "ns".to_string());
    let nul_namespace = RequestContext::new_without_auth("t".to_string(), "n\0s".to_string());
    for (ctx, id) in [(&plain, "a\0b"), (&nul_tenant, "a"), (&nul_namespace, "a")] {
        assert!(matches!(
            registry
                .register(
                    ctx,
                    create_test_registration(id, ObjectType::ObjectTypeActor)
                )
                .await,
            Err(ObjectRegistryError::InvalidInput(_))
        ));
    }
    registry
        .register(
            &plain,
            create_test_registration("a", ObjectType::ObjectTypeActor),
        )
        .await
        .unwrap();
}
