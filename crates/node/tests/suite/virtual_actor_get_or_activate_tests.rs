// SPDX-License-Identifier: AGPL-3.0-or-later
// Tests for get_or_activate_actor with VirtualActorFacet

use super::test_helpers::{
    lookup_actor_ref, registry_ask, spawn_actor_helper, test_runtime_actor_id,
};
use async_trait::async_trait;
use plexspaces_actor::behavior::GenServer;
use plexspaces_actor::ActorBuilder;
use plexspaces_actor::Message;
use plexspaces_actor::{
    Actor as ActorTrait, ActorContext, ActorId, BehaviorError, BehaviorType, RequestContextExt,
};
use plexspaces_journaling::VirtualActorFacet;
use plexspaces_node::NodeBuilder;
use plexspaces_test_utils::messages::create_test_message;
use plexspaces_test_utils::test_db::TestDb;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::Duration;

/// Helper to create a test message with message type
fn create_test_message_with_type(
    payload: Vec<u8>,
    message_type: &str,
) -> plexspaces_actor::Message {
    plexspaces_actor::Message {
        id: ulid::Ulid::new().to_string(),
        payload,
        message_type: message_type.to_string(),
        ..Default::default()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
enum TestMessage {
    Ping,
    Pong(String),
}

struct TestActor;

impl TestActor {
    fn new() -> Self {
        Self
    }
}

#[async_trait]
impl ActorTrait for TestActor {
    async fn handle_message(
        &mut self,
        ctx: &ActorContext,
        msg: Message,
    ) -> Result<(), BehaviorError> {
        self.route_message(ctx, msg).await
    }

    fn behavior_type(&self) -> BehaviorType {
        BehaviorType::GenServer
    }
}

#[async_trait]
impl GenServer for TestActor {
    async fn handle_request(
        &mut self,
        ctx: &ActorContext,
        msg: Message,
    ) -> Result<(), BehaviorError> {
        let test_msg: TestMessage = serde_json::from_slice(&msg.payload)
            .map_err(|e| BehaviorError::ProcessingError(format!("Failed to parse: {}", e)))?;

        let reply_msg = match test_msg {
            TestMessage::Ping => create_test_message(
                serde_json::to_vec(&TestMessage::Pong("pong".to_string())).unwrap(),
            ),
            _ => {
                return Err(BehaviorError::ProcessingError(
                    "Unknown message".to_string(),
                ))
            }
        };

        // Send reply using ActorContext
        if !msg.sender_id.is_empty() {
            let correlation_id = if msg.correlation_id.is_empty() {
                None
            } else {
                Some(msg.correlation_id.as_str())
            };
            ctx.send_reply(
                correlation_id,
                &msg.sender_id,
                ActorId::from_canonical(&msg.receiver_id).map_err(|e| {
                    BehaviorError::ProcessingError(format!(
                        "Failed to parse sender actor id for reply: {}",
                        e
                    ))
                })?,
                reply_msg,
            )
            .await
            .map_err(|e| BehaviorError::ProcessingError(format!("Failed to send reply: {}", e)))?;
        }
        Ok(())
    }
}

#[tokio::test]
async fn test_get_or_activate_with_virtual_facet_eager() {
    let test_db = TestDb::new();
    // Test: get_or_activate_actor with VirtualActorFacet (eager activation) should work with ask()
    let node = Arc::new(
        NodeBuilder::new("test-node")
            .with_shared_db_connection_string(test_db.url())
            .build()
            .await,
    );
    let actor_id = test_runtime_actor_id("test-actor", "test-node");

    // Build and spawn actor with VirtualActorFacet (eager)
    let behavior = Box::new(TestActor::new());
    let actor = ActorBuilder::new(behavior)
        .with_name(actor_id.name().to_string())
        .build(
            std::sync::Arc::new(plexspaces_actor::TestServiceLocatorStub::new()),
            "unassigned",
        )
        .await
        .unwrap();

    // Attach VirtualActorFacet with eager activation
    let virtual_facet_config = serde_json::json!({
        "idle_timeout": "5m",
        "activation_strategy": "eager"
    });
    let virtual_facet =
        Box::new(VirtualActorFacet::new(virtual_facet_config.clone(), 100).unwrap());
    actor.attach_facet(virtual_facet).await.unwrap();

    spawn_actor_helper(&node, actor).await.unwrap();

    // Get ActorRef
    let actor_ref = lookup_actor_ref(&node, &actor_id).await.unwrap().unwrap();

    // Test ask() - this should work
    let msg =
        create_test_message_with_type(serde_json::to_vec(&TestMessage::Ping).unwrap(), "call");

    let ctx = plexspaces_actor::RequestContext::new_without_auth(
        "default".to_string(),
        "default".to_string(),
    );
    let result = actor_ref.ask(&ctx, msg, Duration::from_secs(5)).await;

    assert!(
        result.is_ok(),
        "ask() should succeed with VirtualActorFacet (eager)"
    );
    let reply = result.unwrap();
    let reply_msg: TestMessage = serde_json::from_slice(&reply.payload).unwrap();
    assert!(matches!(reply_msg, TestMessage::Pong(_)));
}

#[tokio::test]
async fn test_get_or_activate_with_virtual_facet_lazy() {
    let test_db = TestDb::new();
    // Test: get_or_activate_actor with VirtualActorFacet (lazy activation) should activate on first message
    let node = Arc::new(
        NodeBuilder::new("test-node")
            .with_shared_db_connection_string(test_db.url())
            .build()
            .await,
    );

    // Register BehaviorRegistry so that activate_virtual_actor can rebuild the actor
    // from its stored actor_type ("GenServer") when the lazy actor receives its first message.
    use plexspaces_actor::ServiceLocator;
    let registry = node
        .service_locator()
        .get_behavior_registry()
        .await
        .unwrap();
    registry
        .register_simple(
            &super::test_helpers::default_behavior_scope(),
            "test",
            "gen_server",
            || {
                Box::pin(async move {
                    Ok(Box::new(TestActor::new()) as Box<dyn plexspaces_actor::Actor>)
                })
            },
        )
        .await
        .unwrap();

    let actor_id = test_runtime_actor_id("test-actor-lazy", "test-node");

    // Build and spawn actor with VirtualActorFacet (lazy)
    let behavior = Box::new(TestActor::new());
    let actor = ActorBuilder::new(behavior)
        .with_name(actor_id.name().to_string())
        .build(
            std::sync::Arc::new(plexspaces_actor::TestServiceLocatorStub::new()),
            "unassigned",
        )
        .await
        .unwrap();

    // Attach VirtualActorFacet with lazy activation
    let virtual_facet_config = serde_json::json!({
        "idle_timeout": "5m",
        "activation_strategy": "lazy"
    });
    let virtual_facet =
        Box::new(VirtualActorFacet::new(virtual_facet_config.clone(), 100).unwrap());
    actor.attach_facet(virtual_facet).await.unwrap();

    spawn_actor_helper(&node, actor).await.unwrap();

    // Lazy actor is not in the live registry yet; route through registry so it activates on first message
    let msg =
        create_test_message_with_type(serde_json::to_vec(&TestMessage::Ping).unwrap(), "call");

    let result = registry_ask(&node, &actor_id, msg, Duration::from_secs(5)).await;

    assert!(
        result.is_ok(),
        "ask() should succeed with VirtualActorFacet (lazy) - should activate on first message"
    );
    let reply = result.unwrap();
    let reply_msg: TestMessage = serde_json::from_slice(&reply.payload).unwrap();
    assert!(matches!(reply_msg, TestMessage::Pong(_)));
}
