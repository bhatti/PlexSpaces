// SPDX-License-Identifier: AGPL-3.0-or-later
// Tests for virtual actor suspension/passivation and reactivation

use async_trait::async_trait;
use plexspaces_actor::behavior::GenServer;
use plexspaces_actor::ActorBuilder;
use plexspaces_actor::Message;
use plexspaces_actor::{
    Actor as ActorTrait, ActorContext, ActorId, BehaviorError, BehaviorType, RequestContextExt,
};
use plexspaces_journaling::{
    CheckpointStore, DurabilityFacet, SqliteJournalStorage, VirtualActorFacet,
};
use plexspaces_node::NodeBuilder;
use plexspaces_test_utils::test_db::TestDb;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::Duration;

use super::test_helpers::{
    check_virtual_actor_exists_triplet, lookup_actor_ref, registry_ask, registry_tell,
    spawn_actor_helper, test_runtime_actor_id,
};
use plexspaces_test_utils::messages::create_test_message;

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
    Increment,
    GetCount,
    Count(u32),
}

struct CounterActor {
    count: Arc<tokio::sync::Mutex<u32>>,
}

impl CounterActor {
    fn new() -> Self {
        Self {
            count: Arc::new(tokio::sync::Mutex::new(0)),
        }
    }
}

#[async_trait]
impl ActorTrait for CounterActor {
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
impl GenServer for CounterActor {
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
            TestMessage::Increment => {
                let mut count = self.count.lock().await;
                *count += 1;
                create_test_message(
                    serde_json::to_vec(&TestMessage::Pong("incremented".to_string())).unwrap(),
                )
            }
            TestMessage::GetCount => {
                let count = *self.count.lock().await;
                create_test_message(serde_json::to_vec(&TestMessage::Count(count)).unwrap())
            }
            _ => {
                return Err(BehaviorError::ProcessingError(
                    "Unknown message".to_string(),
                ))
            }
        };

        if !msg.sender_id.is_empty() {
            // send_reply(correlation_id, sender_id, current_actor_id, reply):
            //   sender_id      = where the reply goes TO  = msg.sender_id (the asker / temporary_sender)
            //   current_actor_id = the actor replying FROM = msg.receiver_id (this counter actor)
            let reply_to = &msg.sender_id;
            let current_actor_id = &msg.receiver_id;
            ctx.send_reply(
                if msg.correlation_id.is_empty() {
                    None
                } else {
                    Some(msg.correlation_id.as_str())
                },
                reply_to, // WHERE reply goes TO (the original sender / temporary_sender)
                ActorId::from_canonical(current_actor_id).map_err(|e| {
                    BehaviorError::ProcessingError(format!(
                        "Failed to parse current actor id for reply: {}",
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

// ============================================================================
// SUSPENSION/PASSIVATION TESTS
// ============================================================================

#[tokio::test]
async fn test_suspend_active_virtual_actor_then_ask() {
    let test_db = TestDb::new();
    // Test: Suspend an active virtual actor, then call ask() - should reactivate
    // Orleans: Suspended actors are reactivated on next message (same as lazy activation)
    let node = Arc::new(
        NodeBuilder::new("test-node")
            .with_shared_db_connection_string(test_db.url())
            .build()
            .await,
    );

    // CRITICAL: Register CounterActor in BehaviorRegistry so it can be rebuilt after suspension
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
                    Ok(Box::new(CounterActor::new()) as Box<dyn plexspaces_actor::Actor>)
                })
            },
        )
        .await
        .unwrap();

    let actor_id = test_runtime_actor_id("counter-suspend-ask", "test-node");

    // Create shared storage for DurabilityFacet (needed to create checkpoint manually)
    let storage = Arc::new(SqliteJournalStorage::new(":memory:").await.unwrap());
    let storage_for_checkpoint = storage.clone();

    // Register eager virtual actor with DurabilityFacet
    let behavior = Box::new(CounterActor::new());
    let actor = ActorBuilder::new(behavior)
        .with_name(actor_id.name().to_string())
        .with_tenant_id("default")
        .with_namespace("default")
        .build(
            std::sync::Arc::new(plexspaces_actor::TestServiceLocatorStub::new()),
            "unassigned",
        )
        .await
        .unwrap();

    // Attach VirtualActorFacet
    let virtual_facet_config = serde_json::json!({
        "idle_timeout": "5m",
        "activation_strategy": "eager"
    });
    let virtual_facet =
        Box::new(VirtualActorFacet::new(virtual_facet_config.clone(), 100).unwrap());
    actor.attach_facet(virtual_facet).await.unwrap();

    // Attach DurabilityFacet (StateLoader will be set after actor is created and we have access to it)
    let durability_config = serde_json::json!({
        "checkpoint_interval": 100, // Don't auto-checkpoint (we'll do it manually)
        "replay_on_activation": true, // Restore state on reactivation
    });
    let durability_facet = Box::new(DurabilityFacet::new(storage.clone(), durability_config, 50));

    actor.attach_facet(durability_facet).await.unwrap();

    let _actor_ref = spawn_actor_helper(&node, actor).await.unwrap();

    // Verify actor is active
    let (exists, is_active, is_virtual) =
        check_virtual_actor_exists_triplet(node.as_ref(), &actor_id).await;
    assert!(exists, "Actor should exist");
    assert!(is_virtual, "Actor should be virtual");
    assert!(is_active, "Eager actor should be active immediately");

    // Use the actor - increment count
    let actor_ref = lookup_actor_ref(&node, &actor_id).await.unwrap().unwrap();

    let increment_msg =
        create_test_message_with_type(serde_json::to_vec(&TestMessage::Increment).unwrap(), "call");
    let ctx = plexspaces_actor::RequestContext::new_without_auth(
        "default".to_string(),
        "default".to_string(),
    );
    let _ = actor_ref
        .ask(&ctx, increment_msg, Duration::from_secs(5))
        .await
        .unwrap();

    // Verify count is 1
    let get_msg =
        create_test_message_with_type(serde_json::to_vec(&TestMessage::GetCount).unwrap(), "call");
    let result = actor_ref
        .ask(&ctx, get_msg, Duration::from_secs(5))
        .await
        .unwrap();
    let reply: TestMessage = serde_json::from_slice(&result.payload).unwrap();
    assert!(matches!(reply, TestMessage::Count(1)));

    // NOTE: State preservation is not yet fully implemented
    // See docs/state-preservation-design.md for the design plan
    // For now, we create a checkpoint to demonstrate the infrastructure,
    // but state restoration to new actor instance is not yet implemented
    use plexspaces_proto::prost_types::Timestamp;
    use plexspaces_proto::v1::journaling::{Checkpoint, CompressionType};
    use std::time::SystemTime;

    let count_value: u32 = 1; // Current count after increment
    let state_data = count_value.to_le_bytes().to_vec();

    let checkpoint = Checkpoint {
        actor_id: actor_id.to_string(),
        sequence: 2, // After processing increment message
        timestamp: Some(Timestamp::from(SystemTime::now())),
        state_data,
        compression: CompressionType::CompressionTypeNone as i32,
        metadata: std::collections::HashMap::new(),
        state_schema_version: 1,
    };
    // Use JournalStorage trait method
    CheckpointStore::save_checkpoint(&*storage_for_checkpoint, &ctx, &checkpoint)
        .await
        .unwrap();
    tracing::debug!("checkpoint saved");

    // Suspend/passivate the actor
    let stop_ctx = node
        .service_locator()
        .request_context_for_system_operations()
        .await;
    node.service_locator()
        .get_actor_factory()
        .await
        .unwrap()
        .stop_actor(&stop_ctx, &actor_id)
        .await
        .unwrap();

    // Verify actor is suspended (not active but still registered as virtual)
    let (exists_after, is_active_after, is_virtual_after) =
        check_virtual_actor_exists_triplet(node.as_ref(), &actor_id).await;
    assert!(exists_after, "Actor should still exist after suspension");
    assert!(
        is_virtual_after,
        "Actor should still be virtual after suspension"
    );
    assert!(
        !is_active_after,
        "Actor should not be active after suspension"
    );

    // Call ask() on suspended actor - should reactivate automatically via registry routing
    let ask_msg =
        create_test_message_with_type(serde_json::to_vec(&TestMessage::GetCount).unwrap(), "call");
    let result = registry_ask(&node, &actor_id, ask_msg, Duration::from_secs(5))
        .await
        .unwrap();
    let reply: TestMessage = serde_json::from_slice(&result.payload).unwrap();

    // NOTE: State preservation is not yet fully implemented
    // See docs/state-preservation-design.md for the design plan
    // Currently, when actor is reactivated, a new CounterActor instance is created with count=0
    // The DurabilityFacet checkpoint exists, but StateLoader restoration to new actor instance is not yet implemented
    assert!(matches!(reply, TestMessage::Count(0)), "State preservation not yet implemented - new actor instance starts with count=0. See docs/state-preservation-design.md");

    // Verify actor is active again
    let (_, is_active_final, _) =
        check_virtual_actor_exists_triplet(node.as_ref(), &actor_id).await;
    assert!(is_active_final, "Actor should be active again after ask()");
}

#[tokio::test]
async fn test_suspend_active_virtual_actor_then_tell() {
    let test_db = TestDb::new();
    // Test: Suspend an active virtual actor, then call tell() - should reactivate
    let node = Arc::new(
        NodeBuilder::new("test-node")
            .with_shared_db_connection_string(test_db.url())
            .build()
            .await,
    );

    use plexspaces_actor::ServiceLocator;
    // actor_type is "GenServer" (extracted from behavior.behavior_type())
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
                    Ok(Box::new(CounterActor::new()) as Box<dyn plexspaces_actor::Actor>)
                })
            },
        )
        .await
        .unwrap();
    let actor_id = test_runtime_actor_id("counter-suspend-tell", "test-node");

    // Register eager virtual actor
    let behavior = Box::new(CounterActor::new());
    let actor = ActorBuilder::new(behavior)
        .with_name(actor_id.name().to_string())
        .build(
            std::sync::Arc::new(plexspaces_actor::TestServiceLocatorStub::new()),
            "unassigned",
        )
        .await
        .unwrap();

    let virtual_facet_config = serde_json::json!({
        "idle_timeout": "5m",
        "activation_strategy": "eager"
    });
    let virtual_facet =
        Box::new(VirtualActorFacet::new(virtual_facet_config.clone(), 100).unwrap());
    actor.attach_facet(virtual_facet).await.unwrap();

    spawn_actor_helper(&node, actor).await.unwrap();

    // Verify actor is active immediately (spawn_built_actor is synchronous)
    let (exists, is_active, is_virtual) =
        check_virtual_actor_exists_triplet(node.as_ref(), &actor_id).await;
    assert!(exists, "Actor should exist after registration");
    assert!(is_virtual, "Actor should be virtual");
    assert!(
        is_active,
        "Eager actor should be active immediately (synchronous activation)"
    );

    // Suspend the actor
    let stop_ctx = node
        .service_locator()
        .request_context_for_system_operations()
        .await;
    node.service_locator()
        .get_actor_factory()
        .await
        .unwrap()
        .stop_actor(&stop_ctx, &actor_id)
        .await
        .unwrap();

    // Verify actor is suspended after stop_actor passivates the virtual actor.
    let (exists_after, is_active_after, is_virtual_after) =
        check_virtual_actor_exists_triplet(node.as_ref(), &actor_id).await;
    assert!(
        exists_after,
        "Actor should still exist after suspension (virtual actors are always addressable)"
    );
    assert!(
        is_virtual_after,
        "Actor should still be virtual after suspension"
    );
    assert!(
        !is_active_after,
        "Actor should not be active after suspension"
    );

    // Call tell() on suspended actor - should reactivate automatically via registry routing
    // Use "call" message type for GenServer (tell() can be used with call messages too)
    let tell_msg =
        create_test_message_with_type(serde_json::to_vec(&TestMessage::Increment).unwrap(), "call");
    registry_tell(&node, &actor_id, tell_msg).await.unwrap();

    // Verify actor is active again after registry-owned reactivation
    let (exists_final, is_active_final, is_virtual_final) =
        check_virtual_actor_exists_triplet(node.as_ref(), &actor_id).await;
    assert!(exists_final, "Actor should still exist after tell()");
    assert!(
        is_virtual_final,
        "Actor should still be virtual after tell()"
    );
    assert!(
        is_active_final,
        "Actor should be active again after tell() (synchronous activation)"
    );

    // Verify message was processed
    let get_msg =
        create_test_message_with_type(serde_json::to_vec(&TestMessage::GetCount).unwrap(), "call");
    let result = registry_ask(&node, &actor_id, get_msg, Duration::from_secs(5))
        .await
        .unwrap();
    let reply: TestMessage = serde_json::from_slice(&result.payload).unwrap();
    assert!(matches!(reply, TestMessage::Count(1)));
}

#[tokio::test]
async fn an_explicit_stop_of_a_virtual_actor_waits_for_the_activation_guard() {
    use plexspaces_actor::virtual_actor_manager::ActivationAttempt;

    let test_db = TestDb::new();
    let node = Arc::new(
        NodeBuilder::new("test-node")
            .with_shared_db_connection_string(test_db.url())
            .build()
            .await,
    );
    let actor_id = test_runtime_actor_id("counter-guarded-stop", "test-node");
    let actor = ActorBuilder::new(Box::new(CounterActor::new()))
        .with_name(actor_id.name().to_string())
        .with_tenant_id("default")
        .with_namespace("default")
        .build(
            std::sync::Arc::new(plexspaces_actor::TestServiceLocatorStub::new()),
            "unassigned",
        )
        .await
        .unwrap();
    let virtual_facet = VirtualActorFacet::new(
        serde_json::json!({ "idle_timeout": "5m", "activation_strategy": "eager" }),
        100,
    )
    .unwrap();
    actor.attach_facet(Box::new(virtual_facet)).await.unwrap();
    let _actor_ref = spawn_actor_helper(&node, actor).await.unwrap();
    let ctx = plexspaces_actor::RequestContext::new_without_auth(
        "default".to_string(),
        "default".to_string(),
    );

    // Somebody else holds the activation guard of the actor (an activation, or another stop).
    let manager = node
        .service_locator()
        .virtual_actor_manager()
        .await
        .unwrap();
    let ActivationAttempt::Winner(guard) = manager.try_acquire_activation(&ctx, &actor_id) else {
        panic!("nobody else holds the guard yet");
    };
    let factory = node.service_locator().get_actor_factory().await.unwrap();
    let stop = {
        let (ctx, actor_id) = (ctx.clone(), actor_id.clone());
        tokio::spawn(async move { factory.stop_actor(&ctx, &actor_id).await })
    };
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
    assert!(
        !stop.is_finished(),
        "the stop waits for the guard instead of racing the holder"
    );
    let (_, is_active, _) = check_virtual_actor_exists_triplet(node.as_ref(), &actor_id).await;
    assert!(is_active, "the actor keeps running while the guard is held");

    drop(guard);
    stop.await.unwrap().unwrap();
    let (exists, is_active, _) = check_virtual_actor_exists_triplet(node.as_ref(), &actor_id).await;
    assert!(exists && !is_active, "the stop ran once the guard was free");
}
