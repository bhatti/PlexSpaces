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

//! Tests of the actor builder.

use std::sync::Arc;

use super::*;
use crate::RequestContextExt;
use crate::{Actor, BehaviorType};
use async_trait::async_trait;

struct TestBehavior;

#[async_trait]
impl Actor for TestBehavior {
    async fn handle_message(
        &mut self,
        _ctx: &crate::ActorContext,
        _msg: plexspaces_proto::common::v1::Message,
    ) -> Result<(), crate::BehaviorError> {
        Ok(())
    }

    fn behavior_type(&self) -> crate::BehaviorType {
        BehaviorType::Custom("test".to_string())
    }
}

fn test_locator() -> Arc<dyn crate::ServiceLocator> {
    Arc::new(crate::TestServiceLocatorStub::new())
}

#[tokio::test]
async fn build_attaches_the_declared_facets() {
    let facet = Box::new(plexspaces_facet::LoggingFacet::new(
        serde_json::json!({}),
        100,
    ));
    let actor = ActorBuilder::new(Box::new(TestBehavior))
        .with_namespace("test".to_string())
        .with_facet(facet)
        .build(test_locator(), "test-node")
        .await
        .expect("build should succeed");

    assert_eq!(actor.list_facets().await, vec!["logging".to_string()]);
}

#[tokio::test]
async fn test_builder_with_defaults() {
    let actor = ActorBuilder::new(Box::new(TestBehavior))
        .with_namespace("test".to_string())
        .build(test_locator(), "unassigned")
        .await
        .expect("build should succeed with namespace");

    assert!(!actor.id().is_empty());
    assert_eq!(actor.context().namespace, "test");
    assert_eq!(actor.context().tenant_id, ""); // Empty if auth disabled
}

#[tokio::test]
async fn test_builder_with_name() {
    let actor = ActorBuilder::new(Box::new(TestBehavior))
        .with_name("test-actor")
        .with_namespace("test".to_string())
        .build(test_locator(), "unassigned")
        .await
        .expect("build should succeed");

    let id = actor.id();
    assert!(id.contains("test-actor"));
}

#[tokio::test]
async fn test_builder_with_namespace() {
    let actor = ActorBuilder::new(Box::new(TestBehavior))
        .with_namespace("production")
        .build(test_locator(), "test-node")
        .await
        .expect("build should succeed");

    // Note: context() method may need to be added to Actor
    // For now, just verify actor was created
    assert!(!actor.id().is_empty());
}

#[tokio::test]
async fn test_builder_to_spawn_spec_uses_actor_config() {
    let spec = ActorBuilder::new(Box::new(TestBehavior))
        .with_name("config-actor")
        .with_namespace("test".to_string())
        .with_config(Some(ActorConfig {
            max_mailbox_size: 500,
            ..Default::default()
        }))
        .to_spawn_spec("test");

    assert_eq!(spec.config.unwrap().max_mailbox_size, 500);
}

#[tokio::test]
async fn test_builder_with_durability() {
    let actor = ActorBuilder::new(Box::new(TestBehavior))
        .with_name("durable-actor")
        .with_durability()
        .with_namespace("test".to_string())
        .build(test_locator(), "unassigned")
        .await
        .expect("build should succeed");

    // Verify actor was created with durability config
    assert!(!actor.id().is_empty());
    // Note: Actual facet attachment happens after build, but config is set
}

#[tokio::test]
async fn test_builder_with_virtual_actor() {
    let actor = ActorBuilder::new(Box::new(TestBehavior))
        .with_name("virtual-actor")
        .with_virtual_actor()
        .with_namespace("test".to_string())
        .build(test_locator(), "unassigned")
        .await
        .expect("build should succeed");

    // Verify actor was created with virtual actor config
    assert!(!actor.id().is_empty());
}

#[tokio::test]
async fn test_builder_with_resource_requirements() {
    use std::collections::HashMap;
    let actor = ActorBuilder::new(Box::new(TestBehavior))
        .with_name("resource-actor")
        .with_resource_requirements(
            2.0,                    // CPU cores
            8 * 1024 * 1024 * 1024, // 8GB memory
            100 * 1024 * 1024,      // 100MB disk
            0,                      // No GPU
            HashMap::from([("workload".to_string(), "cpu-intensive".to_string())]),
            vec!["high-priority".to_string()],
        )
        .with_namespace("test".to_string())
        .build(test_locator(), "unassigned")
        .await
        .expect("build should succeed");

    assert_eq!(actor.id(), "resource-actor//test::test@unassigned");
    assert!(!actor.id().is_empty());
}

#[tokio::test]
async fn test_builder_spawn_error_when_services_not_registered() {
    // The stub provisions no ActorRegistry, which is what a node that has not started looks like.
    let service_locator = test_locator();

    // Attempt to spawn actor - should fail because ActorRegistry is not registered
    use crate::RequestContext;
    let ctx = RequestContext::new_without_auth("test-tenant".to_string(), "test".to_string());
    let result = ActorBuilder::new(Box::new(TestBehavior))
        .with_name("test-actor")
        .with_namespace("test".to_string())
        .spawn(&ctx, service_locator.clone())
        .await;

    assert_eq!(
        result.as_ref().unwrap_err().to_string(),
        "ActorRegistry not found in ServiceLocator. Ensure Node::start() has been called.",
        "Should fail when required services are not in ServiceLocator"
    );
    let error_msg = result.unwrap_err().to_string();
    // Builder directly uses ActorRegistry, so that's the error we get
    assert!(
        error_msg.contains("ActorRegistry not found"),
        "Error message should mention ActorRegistry not found, got: {}",
        error_msg
    );
}
