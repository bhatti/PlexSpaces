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

//! Tests of virtual actor, type and definition registration and spec merging.

use std::collections::HashMap;

use plexspaces_common::ActivationStrategy;
use plexspaces_proto::actor::v1::ActorSpawnSpec;
use plexspaces_proto::common::v1::{ActorIdentity, Facet as ProtoFacet};

use super::common::scope;
use super::common::{
    create_test_manager, create_test_virtual_actor_facet, test_actor_id, test_ctx, test_spec,
    TEST_TENANT,
};
use crate::virtual_actor_manager::registration::merge_spec_with_registered;
use crate::virtual_actor_manager::VirtualActorError;
use crate::ActorId;

#[tokio::test]
async fn test_register_virtual_actor_type() {
    let manager = create_test_manager().await;
    let ctx = test_ctx();

    let actor_type = "read-state-tracker".to_string();
    let namespace = "orbit-read-state-ts".to_string();

    // Register virtual actor type
    let result = manager
        .register_virtual_actor_definition(plexspaces_test_utils::actors::virtual_actor_type_spec(
            &actor_type.clone(),
            &namespace.clone(),
            &"test-tenant".to_string(),
            vec![plexspaces_test_utils::actors::proto_facet(
                "virtual_actor",
                &[("idle_timeout", "5m"), ("activation_strategy", "lazy")],
            )],
        ))
        .await;

    assert!(result.is_ok());

    // Verify it's registered
    assert!(
        manager
            .is_virtual_actor_type(&ctx, &namespace, &actor_type)
            .await
    );

    // Get metadata
    let metadata = manager
        .get_virtual_actor_type(&ctx, &namespace, &actor_type)
        .await;
    assert!(metadata.is_some());
    let metadata = metadata.unwrap();
    assert_eq!(metadata.actor_type(), actor_type);
    assert_eq!(metadata.spec.namespace, namespace);
    assert_eq!(metadata.spec.tenant_id, "test-tenant");
}

#[tokio::test]
async fn a_virtual_actor_type_cannot_be_registered_without_a_tenant() {
    let manager = create_test_manager().await;
    let ctx = test_ctx();

    let error = manager
        .register_virtual_actor_definition(plexspaces_test_utils::actors::virtual_actor_type_spec(
            &"tenantless".to_string(),
            &"namespace".to_string(),
            &String::new(),
            vec![plexspaces_test_utils::actors::proto_facet(
                "virtual_actor",
                &[("activation_strategy", "lazy")],
            )],
        ))
        .await
        .unwrap_err();

    assert!(
        error.to_string().contains("tenant_id is required"),
        "{error}"
    );
    assert!(
        !manager
            .is_virtual_actor_type(&ctx, "namespace", "tenantless")
            .await
    );
}

#[tokio::test]
async fn test_register_virtual_actor_type_with_config() {
    let manager = create_test_manager().await;
    let ctx = test_ctx();

    let actor_type = "configured-type".to_string();
    let namespace = "namespace".to_string();
    let config = Some(plexspaces_proto::v1::actor::ActorConfig {
        mailbox: Some(plexspaces_proto::mailbox::v1::MailboxConfig { capacity: 1000, ..Default::default() }),
        ..Default::default()
    });

    let result = manager
        .register_virtual_actor_definition({
            let mut spec = plexspaces_test_utils::actors::virtual_actor_type_spec(
                &actor_type.clone(),
                &namespace.clone(),
                &"test-tenant".to_string(),
                vec![plexspaces_test_utils::actors::proto_facet(
                    "virtual_actor",
                    &[("idle_timeout", "5m"), ("activation_strategy", "lazy")],
                )],
            );
            spec.config = config.clone();
            spec
        })
        .await;

    assert!(result.is_ok());

    let metadata = manager
        .get_virtual_actor_type(&ctx, &namespace, &actor_type)
        .await;
    assert!(metadata.is_some());
    let metadata = metadata.unwrap();
    assert_eq!(metadata.spec.config, config);
}

#[tokio::test]
async fn test_register_virtual_actor_type_with_tenant_id() {
    let manager = create_test_manager().await;

    let actor_type = "tenant-type".to_string();
    let namespace = "namespace".to_string();
    let tenant_id = "tenant-123".to_string();
    let ctx = scope(&tenant_id);

    let result = manager
        .register_virtual_actor_definition(plexspaces_test_utils::actors::virtual_actor_type_spec(
            &actor_type.clone(),
            &namespace.clone(),
            &tenant_id.clone(),
            vec![plexspaces_test_utils::actors::proto_facet(
                "virtual_actor",
                &[("idle_timeout", "5m"), ("activation_strategy", "lazy")],
            )],
        ))
        .await;

    assert!(result.is_ok());

    let metadata = manager
        .get_virtual_actor_type(&ctx, &namespace, &actor_type)
        .await;
    assert!(metadata.is_some());
    let metadata = metadata.unwrap();
    assert_eq!(metadata.spec.tenant_id, tenant_id);
}

#[tokio::test]
async fn test_register_virtual_actor_definition_preserves_behavior_and_proto_facets() {
    let manager = create_test_manager().await;
    let ctx = scope("tenant-123");

    let actor_type = "workflow-type".to_string();
    let namespace = "namespace".to_string();

    let result = manager
        .register_virtual_actor_definition(ActorSpawnSpec {
            identity: Some(ActorIdentity {
                name: String::new(),
                actor_type: actor_type.clone(),
            }),
            role: String::new(),
            namespace: namespace.clone(),
            tenant_id: "tenant-123".to_string(),
            behavior_kind: "Workflow".to_string(),
            args: HashMap::new(),
            facets: vec![
                ProtoFacet {
                    r#type: "virtual_actor".to_string(),
                    config: HashMap::from([
                        ("idle_timeout".to_string(), "5m".to_string()),
                        ("activation_strategy".to_string(), "lazy".to_string()),
                    ]),
                    priority: 100,
                    state: HashMap::new(),
                    metadata: None,
                },
                ProtoFacet {
                    r#type: "durability".to_string(),
                    config: HashMap::from([("checkpoint_interval".to_string(), "100".to_string())]),
                    priority: 90,
                    state: HashMap::new(),
                    metadata: None,
                },
            ],
            ..Default::default()
        })
        .await;

    assert!(result.is_ok());

    let metadata = manager
        .get_virtual_actor_type(&ctx, &namespace, &actor_type)
        .await
        .expect("metadata should exist");
    assert_eq!(metadata.actor_type(), actor_type);
    assert_eq!(metadata.spec.namespace, namespace);
    assert_eq!(metadata.behavior_kind(), Some("Workflow"));
    assert_eq!(metadata.spec.tenant_id, "tenant-123");
    assert_eq!(metadata.spec.facets.len(), 2);
    assert_eq!(metadata.spec.facets[0].r#type, "virtual_actor");
    assert_eq!(metadata.spec.facets[1].r#type, "durability");
}

#[tokio::test]
async fn test_register_virtual_actor_type_empty_actor_type() {
    let manager = create_test_manager().await;

    let result = manager
        .register_virtual_actor_definition(plexspaces_test_utils::actors::virtual_actor_type_spec(
            &String::new(),
            &"namespace".to_string(),
            &"test-tenant".to_string(),
            vec![],
        ))
        .await;

    match result.unwrap_err() {
        VirtualActorError::ActivationFailed(_) => {}
        _ => panic!("Expected ActivationFailed error"),
    }
}

#[tokio::test]
async fn test_register_virtual_actor_with_required_actor_type() {
    let manager = create_test_manager().await;
    let ctx = test_ctx();

    let actor_id = test_actor_id("test-actor");
    let facet = create_test_virtual_actor_facet();

    // Register with required actor_type
    let result = manager
        .register(
            &ctx,
            actor_id.clone(),
            facet,
            test_spec("gen_server", "namespace", TEST_TENANT),
        )
        .await;

    assert!(result.is_ok());

    // Verify actor is virtual
    assert!(manager.is_virtual(&ctx, &actor_id).await);
}

#[tokio::test]
async fn test_register_virtual_actor_with_config() {
    let manager = create_test_manager().await;
    let ctx = test_ctx();

    let actor_id = test_actor_id("configured-actor");
    let facet = create_test_virtual_actor_facet();
    let config = Some(plexspaces_proto::v1::actor::ActorConfig {
        mailbox: Some(plexspaces_proto::mailbox::v1::MailboxConfig { capacity: 500, ..Default::default() }),
        ..Default::default()
    });

    let spec = ActorSpawnSpec {
        identity: Some(ActorIdentity {
            name: "configured-actor".to_string(),
            actor_type: "gen_server".to_string(),
        }),
        role: String::new(),
        namespace: "namespace".to_string(),
        tenant_id: TEST_TENANT.to_string(),
        behavior_kind: String::new(),
        args: HashMap::new(),
        facets: vec![],
        labels: HashMap::new(),
        config: config.clone(),
        ..Default::default()
    };

    let result = manager.register(&ctx, actor_id.clone(), facet, spec).await;

    assert!(result.is_ok());

    // Verify metadata
    let metadata = manager.get_metadata(&ctx, &actor_id).await;
    assert!(metadata.is_some());
    let metadata = metadata.unwrap();
    assert_eq!(metadata.spec.config, config);
    assert_eq!(metadata.spec.tenant_id, TEST_TENANT);
    assert_eq!(metadata.spec.namespace, "namespace");
    assert_eq!(metadata.actor_type(), "gen_server");
}

#[tokio::test]
async fn test_register_virtual_actor_preserves_reactivation_metadata() {
    let manager = create_test_manager().await;
    let ctx = test_ctx();

    let actor_id = test_actor_id("configured-actor");
    let facet = create_test_virtual_actor_facet();
    let mut labels = HashMap::new();
    labels.insert("role".to_string(), "primary".to_string());

    let spec = ActorSpawnSpec {
        identity: Some(ActorIdentity {
            name: "configured-actor".to_string(),
            actor_type: "gen_server".to_string(),
        }),
        role: String::new(),
        namespace: "namespace".to_string(),
        tenant_id: TEST_TENANT.to_string(),
        behavior_kind: String::new(),
        args: HashMap::new(),
        facets: vec![],
        labels: labels.clone(),
        ..Default::default()
    };

    manager
        .register(&ctx, actor_id.clone(), facet, spec)
        .await
        .unwrap();

    let metadata = manager.get_metadata(&ctx, &actor_id).await.unwrap();
    assert_eq!(metadata.actor_type(), "gen_server");
    assert_eq!(metadata.spec.labels, labels);
}

#[tokio::test]
async fn test_register_virtual_actor_empty_actor_type() {
    let manager = create_test_manager().await;
    let ctx = test_ctx();

    let actor_id = test_actor_id("test-actor");
    let facet = create_test_virtual_actor_facet();

    // Try to register with empty actor_type - should fail
    let result = manager
        .register(
            &ctx,
            actor_id.clone(),
            facet,
            ActorSpawnSpec {
                identity: Some(ActorIdentity {
                    name: "test-actor".to_string(),
                    actor_type: String::new(), // Empty actor_type
                }),
                role: String::new(),
                namespace: "namespace".to_string(),
                tenant_id: TEST_TENANT.to_string(),
                behavior_kind: String::new(),
                args: HashMap::new(),
                facets: vec![],
                ..Default::default()
            },
        )
        .await;

    match result.unwrap_err() {
        VirtualActorError::ActivationFailed(_) => {}
        _ => panic!("Expected ActivationFailed error"),
    }
}

#[tokio::test]
async fn test_register_virtual_actor_type_preserves_eager_strategy() {
    let manager = create_test_manager().await;
    let ctx = test_ctx();

    manager
        .register_virtual_actor_definition(plexspaces_test_utils::actors::virtual_actor_type_spec(
            &"eager-type".to_string(),
            &"namespace".to_string(),
            &"test-tenant".to_string(),
            vec![plexspaces_test_utils::actors::proto_facet(
                "virtual_actor",
                &[("idle_timeout", "5m"), ("activation_strategy", "eager")],
            )],
        ))
        .await
        .unwrap();

    let metadata = manager
        .get_virtual_actor_type(&ctx, "namespace", "eager-type")
        .await
        .unwrap();
    assert_eq!(
        metadata.activation_strategy(),
        ActivationStrategy::ActivationStrategyEager
    );
}

#[tokio::test]
async fn test_instance_registration_inherits_type_level_rebuild_metadata() {
    let manager = create_test_manager().await;
    let ctx = test_ctx();

    let actor_type = "durable-counter".to_string();

    manager
        .register_virtual_actor_definition(ActorSpawnSpec {
            identity: Some(ActorIdentity {
                name: String::new(),
                actor_type: actor_type.clone(),
            }),
            role: String::new(),
            namespace: "test-ns".to_string(),
            tenant_id: TEST_TENANT.to_string(),
            behavior_kind: "GenServer".to_string(),
            args: HashMap::from([("role".to_string(), "abstractions".to_string())]),
            facets: vec![
                ProtoFacet {
                    r#type: "virtual_actor".to_string(),
                    config: HashMap::from([
                        ("idle_timeout".to_string(), "5m".to_string()),
                        ("activation_strategy".to_string(), "lazy".to_string()),
                    ]),
                    priority: 100,
                    state: HashMap::new(),
                    metadata: None,
                },
                ProtoFacet {
                    r#type: "durability".to_string(),
                    config: HashMap::from([("checkpoint_interval".to_string(), "5".to_string())]),
                    priority: 90,
                    state: HashMap::new(),
                    metadata: None,
                },
            ],
            ..Default::default()
        })
        .await
        .unwrap();

    // Register instance with empty facets — should inherit from type-level
    manager
        .register(
            &ctx,
            ActorId::new("cart-1", "durable-counter", "test-ns", "test-node").unwrap(),
            create_test_virtual_actor_facet(),
            ActorSpawnSpec {
                identity: Some(ActorIdentity {
                    name: "cart-1".to_string(),
                    actor_type: "durable-counter".to_string(),
                }),
                role: String::new(),
                namespace: "test-ns".to_string(),
                tenant_id: TEST_TENANT.to_string(),
                behavior_kind: String::new(), // empty — should inherit "GenServer"
                args: HashMap::new(),
                facets: vec![], // empty — should inherit from type
                ..Default::default()
            },
        )
        .await
        .unwrap();

    let metadata = manager
        .get_metadata(
            &ctx,
            &ActorId::new("cart-1", "durable-counter", "test-ns", "test-node").unwrap(),
        )
        .await
        .expect("instance metadata should exist");
    assert_eq!(metadata.behavior_kind(), Some("GenServer"));
    assert_eq!(metadata.spec.facets.len(), 2);
}

/// Verifies that `register()` merge logic correctly inherits `args` from an instance spec
/// that was primed via `prime_instance_from_definition` (a named definition stored in
/// `named_virtual_actor_definitions`, not in `virtual_actor_types`).
///
/// This covers the Step-8 reactivation bug: when an actor's behavior class is registered
/// only under a named definition (name ≠ actor_type), `get_virtual_actor_type(actor_type)`
/// returns None and `args` must be inherited from the existing instance spec instead.
#[tokio::test]
async fn test_register_merge_inherits_args_from_named_definition_instance() {
    let manager = create_test_manager().await;
    let ctx = test_ctx();

    let actor_type = "abstractions_wasm";
    let instance_name = "ephemeral"; // name != actor_type → goes to named_virtual_actor_definitions
    let namespace = "test-ns";

    // Register via register_virtual_actor_definition (name != actor_type path)
    let def_spec = ActorSpawnSpec {
        identity: Some(ActorIdentity {
            name: instance_name.to_string(),
            actor_type: actor_type.to_string(),
        }),
        role: String::new(),
        namespace: namespace.to_string(),
        tenant_id: TEST_TENANT.to_string(),
        behavior_kind: "GenServer".to_string(),
        args: HashMap::from([("initial_count".to_string(), "5".to_string())]),
        facets: vec![],
        ..Default::default()
    };
    manager
        .register_virtual_actor_definition(def_spec.clone())
        .await
        .unwrap();

    // Verify it went to named_virtual_actor_definitions (not virtual_actor_types)
    assert!(
        manager
            .get_virtual_actor_type(&ctx, namespace, actor_type)
            .await
            .is_none(),
        "should NOT be in virtual_actor_types when name != actor_type"
    );
    let def = manager
        .get_virtual_actor_definition(&ctx, namespace, instance_name)
        .await;
    assert!(
        def.is_some(),
        "should be in named_virtual_actor_definitions"
    );
    assert_eq!(def.unwrap().spec.args.get("initial_count").unwrap(), "5");

    // Simulate prime_instance_from_definition (called by actor_service before first activation)
    let actor_id = ActorId::new(instance_name, actor_type, namespace, "node-1").unwrap();
    let definition_meta = manager
        .get_virtual_actor_definition(&ctx, namespace, instance_name)
        .await
        .unwrap();
    manager
        .prime_instance_from_definition(&ctx, &actor_id, &definition_meta)
        .await;

    // Instance is now in virtual_actors with the correct args from the definition
    let instance = manager.get_metadata(&ctx, &actor_id).await.unwrap();
    assert_eq!(instance.spec.args.get("initial_count").unwrap(), "5");
    assert!(instance.facet.is_none(), "primed instance has no facet yet");

    // Simulate spawn_built_actor_impl registering the instance (first activation).
    // The merge logic must pick up args from instance_metadata when get_virtual_actor_type returns None.
    let facet = create_test_virtual_actor_facet();
    let update_spec = ActorSpawnSpec {
        identity: Some(ActorIdentity {
            name: instance_name.to_string(),
            actor_type: actor_type.to_string(),
        }),
        role: String::new(),
        namespace: namespace.to_string(),
        tenant_id: TEST_TENANT.to_string(),
        behavior_kind: String::new(), // intentionally empty — merge must fill from existing
        args: HashMap::new(),         // intentionally empty — merge must fill from existing
        facets: vec![],
        ..Default::default()
    };
    manager
        .register(&ctx, actor_id.clone(), facet, update_spec)
        .await
        .unwrap();

    // After register() merge, args should be preserved
    let registered = manager.get_metadata(&ctx, &actor_id).await.unwrap();
    assert_eq!(
        registered.spec.args.get("initial_count").unwrap(),
        "5",
        "args must survive register() merge — required for correct wasm_init_payload on reactivation"
    );
    assert_eq!(registered.spec.behavior_kind, "GenServer");
}

fn spec_with(behavior_kind: &str, arg: Option<(&str, &str)>) -> ActorSpawnSpec {
    ActorSpawnSpec {
        behavior_kind: behavior_kind.to_string(),
        args: arg
            .map(|(k, v)| HashMap::from([(k.to_string(), v.to_string())]))
            .unwrap_or_default(),
        facets: vec![],
        ..Default::default()
    }
}

#[test]
fn merge_keeps_provided_fields() {
    let provided = spec_with("gen_server", Some(("a", "1")));
    let existing = spec_with("workflow", Some(("a", "2")));
    let merged = merge_spec_with_registered(provided, Some(&existing), None);
    assert_eq!(merged.behavior_kind, "gen_server");
    assert_eq!(merged.args["a"], "1");
}

#[test]
fn merge_prefers_existing_instance_over_type_level() {
    let existing = spec_with("workflow", Some(("a", "instance")));
    let type_level = spec_with("gen_server", Some(("a", "type")));
    let merged =
        merge_spec_with_registered(spec_with("", None), Some(&existing), Some(&type_level));
    assert_eq!(merged.behavior_kind, "workflow");
    assert_eq!(merged.args["a"], "instance");
}

#[test]
fn merge_falls_back_to_type_level_when_instance_field_is_empty() {
    let existing = spec_with("", None);
    let type_level = spec_with("gen_server", Some(("a", "type")));
    let merged =
        merge_spec_with_registered(spec_with("", None), Some(&existing), Some(&type_level));
    assert_eq!(merged.behavior_kind, "gen_server");
    assert_eq!(merged.args["a"], "type");
}

#[test]
fn merge_leaves_fields_empty_when_nothing_is_registered() {
    let merged = merge_spec_with_registered(spec_with("", None), None, None);
    assert!(merged.behavior_kind.is_empty());
    assert!(merged.args.is_empty());
    assert!(merged.facets.is_empty());
}

#[tokio::test]
async fn registering_in_another_tenant_is_refused_without_naming_it() {
    let manager = create_test_manager().await;
    let caller = scope("caller-tenant");

    let error = manager
        .register(
            &caller,
            test_actor_id("a"),
            create_test_virtual_actor_facet(),
            test_spec("kind", "namespace", "victim-tenant"),
        )
        .await
        .unwrap_err();

    let text = error.to_string();
    assert!(text.contains("Tenant isolation violation"), "{text}");
    assert!(!text.contains("victim-tenant"), "{text}");
}

/// Registers `name` with the spec of `spec_for(name)` and returns the shared copy it holds.
async fn register_named(
    manager: &crate::VirtualActorManager,
    tenant: &str,
    name: &str,
    mut spec: ActorSpawnSpec,
) {
    spec.identity = Some(ActorIdentity {
        name: name.to_string(),
        actor_type: "gen_server".to_string(),
    });
    manager
        .register(
            &scope(tenant),
            test_actor_id(name),
            create_test_virtual_actor_facet(),
            spec,
        )
        .await
        .unwrap();
}

fn body_of(
    manager: &crate::VirtualActorManager,
    tenant: &str,
    name: &str,
) -> std::sync::Arc<ActorSpawnSpec> {
    let instances = manager.registry.instances.try_read().unwrap();
    instances
        .get(&crate::virtual_actor_manager::types::InstanceKey::for_tenant(
            tenant,
            &test_actor_id(name),
        ))
        .unwrap()
        .shared_body()
}

#[tokio::test]
async fn instances_registered_with_the_same_spec_share_one_copy_and_keep_their_own_name() {
    let manager = create_test_manager().await;
    let spec = ActorSpawnSpec {
        namespace: "namespace".to_string(),
        tenant_id: TEST_TENANT.to_string(),
        behavior_kind: "GenServer".to_string(),
        labels: HashMap::from([("tier".to_string(), "edge".to_string())]),
        ..Default::default()
    };
    for name in ["node-1", "node-2", "node-3"] {
        register_named(&manager, TEST_TENANT, name, spec.clone()).await;
    }

    assert!(std::sync::Arc::ptr_eq(
        &body_of(&manager, TEST_TENANT, "node-1"),
        &body_of(&manager, TEST_TENANT, "node-3"),
    ));
    for name in ["node-1", "node-2", "node-3"] {
        let metadata = manager
            .get_metadata(&test_ctx(), &test_actor_id(name))
            .await
            .unwrap();
        assert_eq!(metadata.spec.identity.unwrap().name, name);
        assert_eq!(metadata.spec.labels["tier"], "edge");
        assert_eq!(metadata.spec.behavior_kind, "GenServer");
    }
}

#[tokio::test]
async fn instances_with_different_specs_do_not_share() {
    let manager = create_test_manager().await;
    let base = ActorSpawnSpec {
        namespace: "namespace".to_string(),
        tenant_id: TEST_TENANT.to_string(),
        ..Default::default()
    };
    let mut other = base.clone();
    other.args.insert("mode".to_string(), "fast".to_string());
    register_named(&manager, TEST_TENANT, "a", base).await;
    register_named(&manager, TEST_TENANT, "b", other).await;

    assert!(!std::sync::Arc::ptr_eq(
        &body_of(&manager, TEST_TENANT, "a"),
        &body_of(&manager, TEST_TENANT, "b"),
    ));
    let b = manager
        .get_metadata(&test_ctx(), &test_actor_id("b"))
        .await
        .unwrap();
    assert_eq!(b.spec.args["mode"], "fast");
    let a = manager
        .get_metadata(&test_ctx(), &test_actor_id("a"))
        .await
        .unwrap();
    assert!(a.spec.args.is_empty());
}

#[tokio::test]
async fn a_type_keeps_at_most_a_bounded_number_of_shared_specs() {
    let manager = create_test_manager().await;
    for i in 0..20 {
        let mut spec = ActorSpawnSpec {
            namespace: "namespace".to_string(),
            tenant_id: TEST_TENANT.to_string(),
            ..Default::default()
        };
        spec.args.insert("i".to_string(), i.to_string());
        register_named(&manager, TEST_TENANT, &format!("n{i}"), spec).await;
    }
    for i in 0..20 {
        let metadata = manager
            .get_metadata(&test_ctx(), &test_actor_id(&format!("n{i}")))
            .await
            .unwrap();
        assert_eq!(metadata.spec.args["i"], i.to_string(), "every spec reads back whole");
    }
    assert!(manager.registry.spec_pool.shared_count() <= 8);
}

#[tokio::test]
async fn tenants_never_share_a_spec() {
    let manager = create_test_manager().await;
    for tenant in ["tenant-a", "tenant-b"] {
        let spec = ActorSpawnSpec {
            namespace: "namespace".to_string(),
            tenant_id: tenant.to_string(),
            ..Default::default()
        };
        register_named(&manager, tenant, "same", spec).await;
    }
    assert!(!std::sync::Arc::ptr_eq(
        &body_of(&manager, "tenant-a", "same"),
        &body_of(&manager, "tenant-b", "same"),
    ));
}

#[tokio::test]
async fn equal_facet_configs_of_a_type_share_one_copy_and_tenants_never_do() {
    let manager = create_test_manager().await;
    let config = || serde_json::json!({ "idle_timeout": "5m", "activation_strategy": "lazy" });
    let share = |tenant: &str, config| manager.share_facet_config(&scope(tenant), "namespace", "gen_server", config);

    let first = share(TEST_TENANT, config());
    let second = share(TEST_TENANT, config());
    let other_tenant = share("tenant-b", config());
    let different = share(TEST_TENANT, serde_json::json!({ "idle_timeout": "1h" }));

    assert!(std::sync::Arc::ptr_eq(&first, &second));
    assert!(!std::sync::Arc::ptr_eq(&first, &other_tenant));
    assert!(!std::sync::Arc::ptr_eq(&first, &different));
    assert_eq!(*different, serde_json::json!({ "idle_timeout": "1h" }));
}

#[tokio::test]
async fn a_declaration_name_that_differs_from_the_actor_id_survives_sharing_and_priming() {
    let manager = create_test_manager().await;
    let ctx = test_ctx();
    let mut definition = test_spec("gen_server", "namespace", TEST_TENANT);
    definition.identity.as_mut().unwrap().name = "ephemeral".to_string();
    definition.args.insert("k".to_string(), "v".to_string());
    manager
        .register_virtual_actor_definition(definition)
        .await
        .unwrap();
    let definition = manager
        .get_virtual_actor_definition(&ctx, "namespace", "ephemeral")
        .await
        .unwrap();

    let facet = create_test_virtual_actor_facet();
    let id = test_actor_id("cart-1");
    manager
        .register(&ctx, id.clone(), facet.clone(), definition.spec.clone())
        .await
        .unwrap();
    manager
        .prime_instance_from_definition(&ctx, &id, &definition)
        .await;

    let metadata = manager.get_metadata(&ctx, &id).await.unwrap();
    assert_eq!(metadata.spec.identity.unwrap().name, "ephemeral");
    assert_eq!(metadata.spec.args["k"], "v");
    assert!(
        std::sync::Arc::ptr_eq(&metadata.facet.expect("priming keeps the facet"), &facet),
        "priming keeps the registered facet"
    );
}

#[tokio::test]
async fn the_shared_pools_drop_values_no_instance_holds_and_forget_an_undeployed_namespace() {
    let manager = create_test_manager().await;
    let ctx = test_ctx();
    let spec = ActorSpawnSpec {
        namespace: "namespace".to_string(),
        tenant_id: TEST_TENANT.to_string(),
        ..Default::default()
    };
    register_named(&manager, TEST_TENANT, "a", spec.clone()).await;
    let held = manager.share_facet_config(&ctx, "namespace", "gen_server", serde_json::json!({"x": 1}));
    assert_eq!(manager.registry.spec_pool.shared_count(), 1);
    assert_eq!(manager.registry.facet_config_pool.shared_count(), 1);

    // A different spec replaces the unreferenced one only after the first is no longer held.
    let mut other = spec.clone();
    other.args.insert("m".to_string(), "1".to_string());
    manager.registry.instances.write().await.clear();
    register_named(&manager, TEST_TENANT, "b", other).await;
    assert_eq!(manager.registry.spec_pool.shared_count(), 1, "the dropped spec was pruned");
    drop(held);

    manager.unregister_namespace(TEST_TENANT, "namespace").await;
    assert_eq!(manager.registry.spec_pool.shared_count(), 0);
    assert_eq!(manager.registry.facet_config_pool.shared_count(), 0);
}
