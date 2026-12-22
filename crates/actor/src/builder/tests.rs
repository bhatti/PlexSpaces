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
            mailbox: Some(plexspaces_proto::mailbox::v1::MailboxConfig { capacity: 500, ..Default::default() }),
            ..Default::default()
        }))
        .to_spawn_spec("test");

    assert_eq!(spec.config.unwrap().mailbox.unwrap().capacity, 500);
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

/// Reports the priority of every message it handles; the first message holds the actor until the
/// test opens the gate, so the mailbox fills while the actor is busy.
struct GatedRecorder {
    entered: Option<tokio::sync::oneshot::Sender<()>>,
    gate: Option<tokio::sync::oneshot::Receiver<()>>,
    handled: tokio::sync::mpsc::UnboundedSender<i32>,
}

#[async_trait]
impl Actor for GatedRecorder {
    async fn handle_message(
        &mut self,
        _ctx: &crate::ActorContext,
        msg: plexspaces_proto::common::v1::Message,
    ) -> Result<(), crate::BehaviorError> {
        if let (Some(entered), Some(gate)) = (self.entered.take(), self.gate.take()) {
            let _ = entered.send(());
            let _ = gate.await;
            return Ok(());
        }
        let _ = self.handled.send(msg.priority);
        Ok(())
    }

    fn behavior_type(&self) -> crate::BehaviorType {
        BehaviorType::Custom("gated".to_string())
    }
}

fn message_with_priority(priority: i32) -> plexspaces_proto::common::v1::Message {
    plexspaces_proto::common::v1::Message {
        id: ulid::Ulid::new().to_string(),
        priority,
        ..Default::default()
    }
}

/// A burst of low-priority traffic must not push out the few messages that matter: with
/// priority ordering and drop-oldest backpressure the actor's mailbox keeps the critical ones.
#[tokio::test]
async fn a_built_actor_honors_its_mailbox_ordering_and_backpressure() {
    use plexspaces_proto::common::v1::BackpressureStrategy;
    use plexspaces_proto::mailbox::v1::{MailboxConfig, OrderingStrategy};

    const CAPACITY: usize = 64;
    const DEBUG: usize = 20_000;
    const CRITICAL: usize = 200;

    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (gate_tx, gate_rx) = tokio::sync::oneshot::channel();
    let (handled_tx, mut handled) = tokio::sync::mpsc::unbounded_channel();
    let config = plexspaces_proto::actor::v1::ActorConfig {
        mailbox: Some(MailboxConfig {
            capacity: CAPACITY as u32,
            ordering_strategy: OrderingStrategy::OrderingPriority as i32,
            backpressure_strategy: BackpressureStrategy::BackpressureStrategyDropOldest as i32,
            ..Default::default()
        }),
        ..Default::default()
    };
    let mut actor = ActorBuilder::new(Box::new(GatedRecorder {
        entered: Some(entered_tx),
        gate: Some(gate_rx),
        handled: handled_tx,
    }))
    .with_namespace("test".to_string())
    .with_config(Some(config))
    .build(test_locator(), "test-node")
    .await
    .expect("build");
    actor.start().await.expect("start");

    actor.send(message_with_priority(0)).await.expect("gate message");
    entered_rx.await.expect("actor holds the gate");

    for _ in 0..DEBUG {
        actor.send(message_with_priority(0)).await.expect("debug");
    }
    for _ in 0..CRITICAL {
        actor.send(message_with_priority(100)).await.expect("critical");
    }
    let queued = actor.mailbox().size();
    assert!(queued <= CAPACITY, "capacity {CAPACITY} holds, queued {queued}");

    gate_tx.send(()).expect("open the gate");
    let mut critical = 0;
    for _ in 0..queued {
        if handled.recv().await.expect("handled") == 100 {
            critical += 1;
        }
    }
    assert!(
        critical >= CAPACITY - 1,
        "critical messages kept: {critical} of {CRITICAL}"
    );
    actor.stop().await.expect("stop");
}

#[tokio::test]
async fn a_mailbox_setting_the_builder_cannot_honor_is_refused() {
    use plexspaces_proto::actor::v1::ActorConfig;
    for config in [
        ActorConfig {
            enable_persistence: true,
            ..Default::default()
        },
        ActorConfig {
            mailbox: Some(plexspaces_proto::mailbox::v1::MailboxConfig {
                idempotency: Some(Default::default()),
                ..Default::default()
            }),
            ..Default::default()
        },
    ] {
        let err = ActorBuilder::new(Box::new(TestBehavior))
            .with_namespace("test".to_string())
            .with_config(Some(config))
            .build(test_locator(), "test-node")
            .await
            .map(|_| ())
            .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput, "{err}");
    }
}
