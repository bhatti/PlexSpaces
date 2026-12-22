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

//! Actor resource requirements and the node capacity computed from them.

use super::support::*;

// ============================================================================
// Actor resource requirements
// ============================================================================

/// Helper to create an actor config with resource requirements
fn create_actor_config_with_resources(
    cpu_cores: f64,
    memory_bytes: u64,
    disk_bytes: u64,
    gpu_count: u32,
) -> plexspaces_proto::v1::actor::ActorConfig {
    use plexspaces_proto::{
        common::v1::ResourceSpec,
        v1::actor::{ActorConfig, ActorResourceRequirements, NodePlacement, NodePlacementStrategy},
    };

    let resource_requirements = ActorResourceRequirements {
        placement: Some(NodePlacement {
            strategy: NodePlacementStrategy::NodePlacementStrategyUnspecified as i32,
            cluster: String::new(),
            node_ids: vec![],
            required_labels: std::collections::HashMap::new(),
            avoid_node_ids: vec![],
            resource_requirements: Some(ResourceSpec {
                cpu_cores,
                memory_bytes,
                disk_bytes,
                gpu_count,
                gpu_type: String::new(),
            }),
            affinity_labels: std::collections::HashMap::new(),
        }),
    };

    ActorConfig {
        mailbox_timeout: None,
        mailbox: Some(plexspaces_proto::mailbox::v1::MailboxConfig { capacity: 1000, ..Default::default() }),
        enable_persistence: false,
        checkpoint_interval: None,
        restart_policy: None,
        supervision_strategy: 0,
        properties: std::collections::HashMap::new(),
        stateless_worker_config: None,
        data_parallel_config: None,
        state_management_mode: 0,
        consistency_level: 0,
        resource_requirements: Some(resource_requirements),
        actor_groups: vec![],
        config_schema_version: 1,
    }
}

#[tokio::test]
async fn test_register_actor_with_config() {
    use std::sync::Arc;

    let test_db = TestDb::new();
    let node = NodeBuilder::new("test-node")
        .with_shared_db_connection_string(test_db.url())
        .build()
        .await;

    let (mailbox_inner, _receiver) = Mailbox::new(
        mailbox_config_default(),
        format!("test-mailbox-{}", ulid::Ulid::new()),
        String::new(),
        String::new(),
        None,
        None,
    )
    .await
    .unwrap();
    let mailbox = Arc::new(mailbox_inner);
    let actor_id = test_runtime_actor_id("test-actor", "test-node");
    let actor_ref = ActorRef::local(
        actor_id,
        "".to_string(),
        "".to_string(),
        mailbox.clone(),
        node.service_locator()
            .actor_registry()
            .await
            .expect("actor registry"),
        ActorVisibility::ActorVisibilityPublic,
    );
    // Register actor with MessageSender (mailbox is internal)

    let wrapper = Arc::new(ActorRef::local(
        actor_ref.id().clone(),
        "".to_string(),
        "".to_string(),
        mailbox.clone(),
        node.service_locator()
            .actor_registry()
            .await
            .expect("actor registry"),
        ActorVisibility::ActorVisibilityPublic,
    ));
    let actor_registry = get_actor_registry(&node).await;
    // Test code - registering test actors
    // This is test code, so node.service_locator().request_context_for_system_operations().await is acceptable for test operations
    let internal_ctx = node
        .service_locator()
        .request_context_for_system_operations()
        .await;
    actor_registry
        .register_actor(
            &internal_ctx,
            ActorRegistrationParams {
                actor_id: actor_ref.id().clone(),
                sender: wrapper,
                actor_type: "test_actor".to_string(),
                config: None,
                instance: None,
                behavior_kind: None,
            },
        )
        .await
        .unwrap();

    let config = create_actor_config_with_resources(2.0, 1024 * 1024 * 512, 1024 * 1024 * 1024, 0);

    // Update actor registration with config (idempotent - actor already registered)
    let actor_registry = get_actor_registry(&node).await;
    if let Some(sender) = actor_registry
        .lookup_actor(&empty_scope(), &actor_ref.id().clone())
        .await
    {
        // Tenant comes from auth, not config
        let ctx = RequestContext::new_without_auth(String::new(), String::new());
        actor_registry
            .register_actor(
                &ctx,
                ActorRegistrationParams {
                    actor_id: actor_ref.id().clone(),
                    sender,
                    actor_type: "test_actor".to_string(),
                    config: Some(config.clone()),
                    instance: None,
                    behavior_kind: None,
                },
            )
            .await
            .unwrap();
    }

    // Verify config is stored
    let stored_config = get_actor_registry(&node)
        .await
        .actor_config(&empty_scope(), actor_ref.id())
        .await
        .expect("config is stored");
    assert_eq!(
        stored_config
            .resource_requirements
            .as_ref()
            .unwrap()
            .placement
            .as_ref()
            .unwrap()
            .resource_requirements
            .as_ref()
            .unwrap()
            .cpu_cores,
        2.0
    );
}

#[tokio::test]
async fn test_register_actor_without_config() {
    use std::sync::Arc;

    let test_db = TestDb::new();
    let node = NodeBuilder::new("test-node")
        .with_shared_db_connection_string(test_db.url())
        .build()
        .await;

    let (mailbox_inner, _receiver) = Mailbox::new(
        mailbox_config_default(),
        format!("test-mailbox-{}", ulid::Ulid::new()),
        String::new(),
        String::new(),
        None,
        None,
    )
    .await
    .unwrap();
    let mailbox = Arc::new(mailbox_inner);
    let actor_id = test_runtime_actor_id("test-actor", "test-node");
    let actor_ref = ActorRef::local(
        actor_id,
        "".to_string(),
        "".to_string(),
        mailbox.clone(),
        node.service_locator()
            .actor_registry()
            .await
            .expect("actor registry"),
        ActorVisibility::ActorVisibilityPublic,
    );
    // Register actor with MessageSender (mailbox is internal)

    let wrapper = Arc::new(ActorRef::local(
        actor_ref.id().clone(),
        "".to_string(),
        "".to_string(),
        mailbox.clone(),
        node.service_locator()
            .actor_registry()
            .await
            .expect("actor registry"),
        ActorVisibility::ActorVisibilityPublic,
    ));
    let actor_registry = get_actor_registry(&node).await;
    // Test code - registering test actors
    // This is test code, so node.service_locator().request_context_for_system_operations().await is acceptable for test operations
    let internal_ctx = node
        .service_locator()
        .request_context_for_system_operations()
        .await;
    actor_registry
        .register_actor(
            &internal_ctx,
            ActorRegistrationParams {
                actor_id: actor_ref.id().clone(),
                sender: wrapper,
                actor_type: "test_actor".to_string(),
                config: None,
                instance: None,
                behavior_kind: None,
            },
        )
        .await
        .unwrap();

    // Actor already registered - no need to update config
    let _actor_registry = get_actor_registry(&node).await;

    // Verify config is not stored
    assert!(get_actor_registry(&node)
        .await
        .actor_config(&empty_scope(), actor_ref.id())
        .await
        .is_none());
}

#[tokio::test]
async fn test_unregister_actor_removes_config() {
    use std::sync::Arc;

    let test_db = TestDb::new();
    let node = NodeBuilder::new("test-node")
        .with_shared_db_connection_string(test_db.url())
        .build()
        .await;

    let (mailbox_inner, _receiver) = Mailbox::new(
        mailbox_config_default(),
        format!("test-mailbox-{}", ulid::Ulid::new()),
        String::new(),
        String::new(),
        None,
        None,
    )
    .await
    .unwrap();
    let mailbox = Arc::new(mailbox_inner);
    let actor_id = test_runtime_actor_id("test-actor", "test-node");
    let actor_ref = ActorRef::local(
        actor_id,
        "".to_string(),
        "".to_string(),
        mailbox.clone(),
        node.service_locator()
            .actor_registry()
            .await
            .expect("actor registry"),
        ActorVisibility::ActorVisibilityPublic,
    );
    // Register actor with MessageSender (mailbox is internal)

    let wrapper = Arc::new(ActorRef::local(
        actor_ref.id().clone(),
        "".to_string(),
        "".to_string(),
        mailbox.clone(),
        node.service_locator()
            .actor_registry()
            .await
            .expect("actor registry"),
        ActorVisibility::ActorVisibilityPublic,
    ));
    let actor_registry = get_actor_registry(&node).await;
    // Test code - registering test actors
    // This is test code, so node.service_locator().request_context_for_system_operations().await is acceptable for test operations
    let internal_ctx = node
        .service_locator()
        .request_context_for_system_operations()
        .await;
    actor_registry
        .register_actor(
            &internal_ctx,
            ActorRegistrationParams {
                actor_id: actor_ref.id().clone(),
                sender: wrapper,
                actor_type: "test_actor".to_string(),
                config: None,
                instance: None,
                behavior_kind: None,
            },
        )
        .await
        .unwrap();

    let config = create_actor_config_with_resources(1.0, 1024 * 1024 * 256, 0, 0);

    // Register actor with config
    let actor_registry = get_actor_registry(&node).await;
    if let Some(sender) = actor_registry
        .lookup_actor(&empty_scope(), &actor_ref.id().clone())
        .await
    {
        // Tenant comes from auth, not config
        let ctx = RequestContext::new_without_auth(String::new(), String::new());
        actor_registry
            .register_actor(
                &ctx,
                ActorRegistrationParams {
                    actor_id: actor_ref.id().clone(),
                    sender,
                    actor_type: "test_actor".to_string(),
                    config: Some(config),
                    instance: None,
                    behavior_kind: None,
                },
            )
            .await
            .unwrap();
    }

    // Verify config is stored
    {
        assert!(get_actor_registry(&node)
            .await
            .actor_config(&empty_scope(), actor_ref.id())
            .await
            .is_some());
    }

    // Unregister actor
    let actor_registry = get_actor_registry(&node).await;
    actor_registry
        .unregister_with_cleanup(&empty_scope(), actor_ref.id())
        .await
        .unwrap();

    // Verify config is removed
    assert!(get_actor_registry(&node)
        .await
        .actor_config(&empty_scope(), actor_ref.id())
        .await
        .is_none());
}

#[tokio::test]
async fn test_calculate_node_capacity_with_actors() {
    use std::sync::Arc;

    let test_db = TestDb::new();

    let node = NodeBuilder::new("test-node")
        .with_shared_db_connection_string(test_db.url())
        .build()
        .await;

    // Register first actor with resources
    let (mailbox1_inner, _receiver) = Mailbox::new(
        mailbox_config_default(),
        format!("test-mailbox-1-{}", ulid::Ulid::new()),
        String::new(),
        String::new(),
        None,
        None,
    )
    .await
    .unwrap();
    let mailbox1 = Arc::new(mailbox1_inner);
    let actor1_id = test_runtime_actor_id("actor-1", "test-node");
    let actor1_ref = ActorRef::local(
        actor1_id,
        "".to_string(),
        "".to_string(),
        mailbox1.clone(),
        node.service_locator()
            .actor_registry()
            .await
            .expect("actor registry"),
        ActorVisibility::ActorVisibilityPublic,
    );
    // Register actor with MessageSender (mailbox is internal)

    let wrapper1 = Arc::new(ActorRef::local(
        actor1_ref.id().clone(),
        "".to_string(),
        "".to_string(),
        mailbox1.clone(),
        node.service_locator()
            .actor_registry()
            .await
            .expect("actor registry"),
        ActorVisibility::ActorVisibilityPublic,
    ));
    let actor_registry = get_actor_registry(&node).await;
    let internal_ctx = node
        .service_locator()
        .request_context_for_system_operations()
        .await;
    actor_registry
        .register_actor(
            &internal_ctx,
            ActorRegistrationParams {
                actor_id: actor1_ref.id().clone(),
                sender: wrapper1,
                actor_type: "test_actor".to_string(),
                config: None,
                instance: None,
                behavior_kind: None,
            },
        )
        .await
        .unwrap();
    let config1 = create_actor_config_with_resources(2.0, 1024 * 1024 * 512, 1024 * 1024 * 1024, 0);
    let actor_registry = get_actor_registry(&node).await;
    if let Some(sender1) = actor_registry
        .lookup_actor(&empty_scope(), &actor1_ref.id().clone())
        .await
    {
        // Tenant comes from auth, not config
        let ctx = RequestContext::new_without_auth(String::new(), String::new());
        actor_registry
            .register_actor(
                &ctx,
                ActorRegistrationParams {
                    actor_id: actor1_ref.id().clone(),
                    sender: sender1,
                    actor_type: "test_actor".to_string(),
                    config: Some(config1),
                    instance: None,
                    behavior_kind: None,
                },
            )
            .await
            .unwrap();
    }

    // Register second actor with resources
    let (mailbox2_inner, _receiver) = Mailbox::new(
        mailbox_config_default(),
        format!("test-mailbox-2-{}", ulid::Ulid::new()),
        String::new(),
        String::new(),
        None,
        None,
    )
    .await
    .unwrap();
    let mailbox2 = Arc::new(mailbox2_inner);
    let actor2_id = test_runtime_actor_id("actor-2", "test-node");
    let actor2_ref = ActorRef::local(
        actor2_id,
        "".to_string(),
        "".to_string(),
        mailbox2.clone(),
        node.service_locator()
            .actor_registry()
            .await
            .expect("actor registry"),
        ActorVisibility::ActorVisibilityPublic,
    );
    let config2 = create_actor_config_with_resources(1.5, 1024 * 1024 * 256, 512 * 1024 * 1024, 1);
    // Register actor2 with MessageSender first
    let wrapper2 = Arc::new(ActorRef::local(
        actor2_ref.id().clone(),
        "".to_string(),
        "".to_string(),
        mailbox2.clone(),
        node.service_locator()
            .actor_registry()
            .await
            .expect("actor registry"),
        ActorVisibility::ActorVisibilityPublic,
    ));
    let actor_registry = get_actor_registry(&node).await;
    let internal_ctx = node
        .service_locator()
        .request_context_for_system_operations()
        .await;
    actor_registry
        .register_actor(
            &internal_ctx,
            ActorRegistrationParams {
                actor_id: actor2_ref.id().clone(),
                sender: wrapper2,
                actor_type: "test_actor".to_string(),
                config: None,
                instance: None,
                behavior_kind: None,
            },
        )
        .await
        .unwrap();
    let actor_registry = get_actor_registry(&node).await;
    if let Some(sender2) = actor_registry
        .lookup_actor(&empty_scope(), &actor2_ref.id().clone())
        .await
    {
        // Tenant comes from auth, not config
        let ctx = RequestContext::new_without_auth(String::new(), String::new());
        actor_registry
            .register_actor(
                &ctx,
                ActorRegistrationParams {
                    actor_id: actor2_ref.id().clone(),
                    sender: sender2,
                    actor_type: "test_actor".to_string(),
                    config: Some(config2),
                    instance: None,
                    behavior_kind: None,
                },
            )
            .await
            .unwrap();
    }

    // Calculate capacity
    let capacity = node.calculate_node_capacity().await;

    // Verify allocated resources are summed correctly
    let allocated = capacity.allocated.as_ref().unwrap();
    assert_eq!(allocated.cpu_cores, 3.5); // 2.0 + 1.5
    assert_eq!(
        allocated.memory_bytes,
        1024 * 1024 * 512 + 1024 * 1024 * 256
    ); // 512MB + 256MB
    assert_eq!(allocated.disk_bytes, 1024 * 1024 * 1024 + 512 * 1024 * 1024); // 1GB + 512MB
    assert_eq!(allocated.gpu_count, 1); // 0 + 1

    // Verify available resources are calculated correctly
    let available = capacity.available.as_ref().unwrap();
    let total = capacity.total.as_ref().unwrap();
    assert_eq!(available.cpu_cores, total.cpu_cores - allocated.cpu_cores);
    assert_eq!(
        available.memory_bytes,
        total.memory_bytes - allocated.memory_bytes
    );
}

#[tokio::test]
async fn test_calculate_node_capacity_without_actors() {
    let test_db = TestDb::new();
    let node = NodeBuilder::new("test-node")
        .with_shared_db_connection_string(test_db.url())
        .build()
        .await;

    // Calculate capacity with no actors
    let capacity = node.calculate_node_capacity().await;

    // Verify allocated resources are zero
    let allocated = capacity.allocated.as_ref().unwrap();
    assert_eq!(allocated.cpu_cores, 0.0);
    assert_eq!(allocated.memory_bytes, 0);
    assert_eq!(allocated.disk_bytes, 0);
    assert_eq!(allocated.gpu_count, 0);

    // Verify available equals total
    let available = capacity.available.as_ref().unwrap();
    let total = capacity.total.as_ref().unwrap();
    assert_eq!(available.cpu_cores, total.cpu_cores);
    assert_eq!(available.memory_bytes, total.memory_bytes);
}

#[tokio::test]
async fn test_calculate_node_capacity_with_actor_without_resources() {
    let test_db = TestDb::new();
    let node = NodeBuilder::new("test-node")
        .with_shared_db_connection_string(test_db.url())
        .build()
        .await;

    // Register actor without resource requirements
    let (mailbox_inner, _receiver) = Mailbox::new(
        plexspaces_channel::mailbox::mailbox_config_default(),
        format!("test-mailbox-{}", ulid::Ulid::new()),
        String::new(),
        String::new(),
        None,
        None,
    )
    .await
    .unwrap();
    let mailbox = Arc::new(mailbox_inner);
    let actor_id = test_runtime_actor_id("actor-1", "test-node");
    let actor_ref = ActorRef::local(
        actor_id,
        "".to_string(),
        "".to_string(),
        mailbox.clone(),
        node.service_locator()
            .actor_registry()
            .await
            .expect("actor registry"),
        ActorVisibility::ActorVisibilityPublic,
    );
    // Register actor with MessageSender (mailbox is internal)

    let wrapper = Arc::new(ActorRef::local(
        actor_ref.id().clone(),
        "".to_string(),
        "".to_string(),
        mailbox.clone(),
        node.service_locator()
            .actor_registry()
            .await
            .expect("actor registry"),
        ActorVisibility::ActorVisibilityPublic,
    ));
    let actor_registry = get_actor_registry(&node).await;
    // Test code - registering test actors
    // This is test code, so node.service_locator().request_context_for_system_operations().await is acceptable for test operations
    let internal_ctx = node
        .service_locator()
        .request_context_for_system_operations()
        .await;
    actor_registry
        .register_actor(
            &internal_ctx,
            ActorRegistrationParams {
                actor_id: actor_ref.id().clone(),
                sender: wrapper,
                actor_type: "test_actor".to_string(),
                config: None,
                instance: None,
                behavior_kind: None,
            },
        )
        .await
        .unwrap();
    let mut config = plexspaces_proto::v1::actor::ActorConfig::default();
    config.resource_requirements = None; // No resource requirements
    config.config_schema_version = 1;
    let actor_registry = get_actor_registry(&node).await;
    if let Some(sender) = actor_registry
        .lookup_actor(&empty_scope(), &actor_ref.id().clone())
        .await
    {
        // Tenant comes from auth, not config
        let ctx = RequestContext::new_without_auth(String::new(), String::new());
        actor_registry
            .register_actor(
                &ctx,
                ActorRegistrationParams {
                    actor_id: actor_ref.id().clone(),
                    sender,
                    actor_type: "test_actor".to_string(),
                    config: Some(config),
                    instance: None,
                    behavior_kind: None,
                },
            )
            .await
            .unwrap();
    }

    // Calculate capacity
    let capacity = node.calculate_node_capacity().await;

    // Verify allocated resources are still zero (actor has no requirements)
    let allocated = capacity.allocated.as_ref().unwrap();
    assert_eq!(allocated.cpu_cores, 0.0);
    assert_eq!(allocated.memory_bytes, 0);
}

#[tokio::test]
async fn test_calculate_node_capacity_after_unregister() {
    use std::sync::Arc;

    let test_db = TestDb::new();
    let node = NodeBuilder::new("test-node")
        .with_shared_db_connection_string(test_db.url())
        .build()
        .await;

    // Register actor with resources
    let (mailbox_inner, _receiver) = Mailbox::new(
        mailbox_config_default(),
        format!("test-mailbox-{}", ulid::Ulid::new()),
        String::new(),
        String::new(),
        None,
        None,
    )
    .await
    .unwrap();
    let mailbox = Arc::new(mailbox_inner);
    let actor_id = test_runtime_actor_id("actor-1", "test-node");
    let actor_ref = ActorRef::local(
        actor_id,
        "".to_string(),
        "".to_string(),
        mailbox.clone(),
        node.service_locator()
            .actor_registry()
            .await
            .expect("actor registry"),
        ActorVisibility::ActorVisibilityPublic,
    );
    let config = create_actor_config_with_resources(2.0, 1024 * 1024 * 512, 0, 0);
    let actor_registry = get_actor_registry(&node).await;

    // Register actor first
    // Tenant comes from auth, not config
    let ctx = RequestContext::new_without_auth(String::new(), String::new());
    let actor_id = actor_ref.id().clone();
    let sender: Arc<dyn plexspaces_actor::MessageSender> = Arc::new(actor_ref.clone());
    actor_registry
        .register_actor(
            &ctx,
            ActorRegistrationParams {
                actor_id: actor_id.clone(),
                sender: sender.clone(),
                actor_type: "test_actor".to_string(),
                config: Some(config),
                instance: None,
                behavior_kind: None,
            },
        )
        .await
        .unwrap();

    // Verify allocated resources
    let capacity = node.calculate_node_capacity().await;
    let allocated = capacity.allocated.as_ref().unwrap();
    assert_eq!(allocated.cpu_cores, 2.0);

    // Unregister actor
    let actor_registry = get_actor_registry(&node).await;
    actor_registry
        .unregister_with_cleanup(&empty_scope(), actor_ref.id())
        .await
        .unwrap();

    // Verify allocated resources are back to zero
    let capacity = node.calculate_node_capacity().await;
    let allocated = capacity.allocated.as_ref().unwrap();
    assert_eq!(allocated.cpu_cores, 0.0);
    assert_eq!(allocated.memory_bytes, 0);
}

#[tokio::test]
async fn test_calculate_node_capacity_with_partial_resource_spec() {
    let test_db = TestDb::new();
    let node = NodeBuilder::new("test-node")
        .with_shared_db_connection_string(test_db.url())
        .build()
        .await;

    // Create config with only CPU specified (no memory/disk)
    use plexspaces_proto::{
        common::v1::ResourceSpec,
        v1::actor::{ActorConfig, ActorResourceRequirements},
    };

    let resources = ResourceSpec {
        cpu_cores: 1.0,
        memory_bytes: 0,
        disk_bytes: 0,
        gpu_count: 0,
        gpu_type: String::new(),
    };

    let resource_requirements = ActorResourceRequirements {
        placement: Some(plexspaces_proto::v1::actor::NodePlacement {
            strategy:
                plexspaces_proto::v1::actor::NodePlacementStrategy::NodePlacementStrategyUnspecified
                    as i32,
            cluster: String::new(),
            node_ids: vec![],
            required_labels: std::collections::HashMap::new(),
            avoid_node_ids: vec![],
            resource_requirements: Some(resources),
            affinity_labels: std::collections::HashMap::new(),
        }),
    };

    let mut config = ActorConfig::default();
    config.resource_requirements = Some(resource_requirements);
    config.config_schema_version = 1;

    use std::sync::Arc;
    let (mailbox_inner, _receiver) = Mailbox::new(
        mailbox_config_default(),
        format!("test-mailbox-{}", ulid::Ulid::new()),
        String::new(),
        String::new(),
        None,
        None,
    )
    .await
    .unwrap();
    let mailbox = Arc::new(mailbox_inner);
    let actor_id = test_runtime_actor_id("actor-1", "test-node");
    let actor_ref = ActorRef::local(
        actor_id,
        "".to_string(),
        "".to_string(),
        mailbox.clone(),
        node.service_locator()
            .actor_registry()
            .await
            .expect("actor registry"),
        ActorVisibility::ActorVisibilityPublic,
    );
    // Register actor with MessageSender (mailbox is internal)

    let wrapper = Arc::new(ActorRef::local(
        actor_ref.id().clone(),
        "".to_string(),
        "".to_string(),
        mailbox.clone(),
        node.service_locator()
            .actor_registry()
            .await
            .expect("actor registry"),
        ActorVisibility::ActorVisibilityPublic,
    ));
    let actor_registry = get_actor_registry(&node).await;
    // Test code - registering test actors
    // This is test code, so node.service_locator().request_context_for_system_operations().await is acceptable for test operations
    let internal_ctx = node
        .service_locator()
        .request_context_for_system_operations()
        .await;
    actor_registry
        .register_actor(
            &internal_ctx,
            ActorRegistrationParams {
                actor_id: actor_ref.id().clone(),
                sender: wrapper,
                actor_type: "test_actor".to_string(),
                config: None,
                instance: None,
                behavior_kind: None,
            },
        )
        .await
        .unwrap();
    let actor_registry = get_actor_registry(&node).await;
    if let Some(sender) = actor_registry
        .lookup_actor(&empty_scope(), &actor_ref.id().clone())
        .await
    {
        // Tenant comes from auth, not config
        let ctx = RequestContext::new_without_auth(String::new(), String::new());
        actor_registry
            .register_actor(
                &ctx,
                ActorRegistrationParams {
                    actor_id: actor_ref.id().clone(),
                    sender,
                    actor_type: "test_actor".to_string(),
                    config: Some(config),
                    instance: None,
                    behavior_kind: None,
                },
            )
            .await
            .unwrap();
    }

    // Calculate capacity
    let capacity = node.calculate_node_capacity().await;
    let allocated = capacity.allocated.as_ref().unwrap();

    // Verify only CPU is allocated
    assert_eq!(allocated.cpu_cores, 1.0);
    assert_eq!(allocated.memory_bytes, 0);
    assert_eq!(allocated.disk_bytes, 0);
}
