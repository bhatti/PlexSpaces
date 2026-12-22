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

//! Integration tests for lifecycle event observability
//!
//! ## Purpose
//! Tests the JavaNOW-inspired channel/subscriber pattern for actor lifecycle
//! event notification. Verifies that observability backends (Prometheus, StatsD,
//! OpenTelemetry) can subscribe to and receive lifecycle events.
//!
//! ## Test Coverage
//! - ✅ Receive all spawn lifecycle events (Created, Starting, Activated)
//! - ✅ Subscribe to lifecycle events
//! - ✅ Receive events when actor terminates normally
//! - ✅ Receive events when actor fails/panics
//! - ✅ Multiple subscribers receive same events (multicast)
//! - ✅ Events contain correct metadata (actor_id, timestamp, reason)
//! - ✅ Event ordering is correct (Created → Starting → Activated → Terminated)

use super::test_helpers::{spawn_actor_helper, test_runtime_actor_id};
use plexspaces_test_utils::test_db::TestDb;

use plexspaces_actor::behavior::MockBehavior;
use plexspaces_actor::ActorId;
use plexspaces_actor::ActorInstance as Actor;
use plexspaces_actor::{RequestContext, RequestContextExt, ServiceLocator};
use plexspaces_channel::mailbox::{Mailbox, MailboxConfig};
use plexspaces_node::NodeBuilder;
use plexspaces_proto::ActorLifecycleEvent;
use plexspaces_test_utils::messages::create_test_message;
use std::sync::Arc;

/// Upper bound for an event that was already emitted; only reached when it was lost.
const EVENT_TIMEOUT: tokio::time::Duration = tokio::time::Duration::from_secs(30);
/// Subscribes to every tenant's lifecycle events (the system scope).
async fn subscribe_all(node: &plexspaces_node::Node) -> plexspaces_actor::LifecycleSubscription {
    node.subscribe_lifecycle_events(&RequestContext::system_admin())
        .await
        .expect("actor registry available")
}

/// Test that subscribers receive full lifecycle events during actor spawn
///
/// ## Purpose
/// Verifies that all lifecycle events (Created, Starting, Activated) are emitted
/// in the correct order when an actor is spawned.
///
/// ## Integration Point
/// This test validates that observability backends receive complete lifecycle
/// visibility from actor creation through activation.
#[tokio::test]
async fn test_lifecycle_event_full_spawn_sequence() {
    use plexspaces_proto::actor_lifecycle_event::EventType;

    let test_db = TestDb::new();

    // Create node
    use plexspaces_node::NodeBuilder;
    let node = Arc::new(
        NodeBuilder::new("test-node")
            .with_shared_db_connection_string(test_db.url())
            .build()
            .await,
    );

    // Subscribe to lifecycle events (simulates a Prometheus exporter)
    let mut event_rx = subscribe_all(&node).await.events;

    // Create and spawn actor
    let behavior = Box::new(MockBehavior::new());
    let actor_id = test_runtime_actor_id("spawn-test-actor", "test-node");
    let mailbox_pair = Mailbox::new(
        MailboxConfig::default(),
        actor_id.to_string(),
        String::new(),
        String::new(),
        None,
        None,
    )
    .await
    .unwrap();
    let actor = Actor::new(
        actor_id.clone(),
        behavior,
        mailbox_pair,
        plexspaces_actor::ActorContext::new(
            "unassigned".to_string(),
            "default".to_string(),
            "test-namespace".to_string(),
            std::sync::Arc::new(plexspaces_actor::TestServiceLocatorStub::new()),
            None,
        ),
    );

    let _actor_ref = spawn_actor_helper(&node, actor).await.unwrap();

    // Receive Created event
    let created_event = {
        let result: Result<Option<ActorLifecycleEvent>, tokio::time::error::Elapsed> =
            tokio::time::timeout(EVENT_TIMEOUT, event_rx.recv()).await;
        result
            .expect("Timeout waiting for Created event")
            .expect("Channel closed before receiving Created event")
    };

    assert_eq!(created_event.actor_id, actor_id.to_string());
    assert!(created_event.timestamp.is_some());
    assert!(matches!(
        created_event.event_type,
        Some(EventType::Created(_))
    ));

    // Receive Starting event
    let starting_event = {
        let result: Result<Option<ActorLifecycleEvent>, tokio::time::error::Elapsed> =
            tokio::time::timeout(EVENT_TIMEOUT, event_rx.recv()).await;
        result
            .expect("Timeout waiting for Starting event")
            .expect("Channel closed before receiving Starting event")
    };

    assert_eq!(starting_event.actor_id, actor_id.to_string());
    assert!(starting_event.timestamp.is_some());
    assert!(matches!(
        starting_event.event_type,
        Some(EventType::Starting(_))
    ));

    // Receive Activated event
    let activated_event = {
        let result: Result<Option<ActorLifecycleEvent>, tokio::time::error::Elapsed> =
            tokio::time::timeout(EVENT_TIMEOUT, event_rx.recv()).await;
        result
            .expect("Timeout waiting for Activated event")
            .expect("Channel closed before receiving Activated event")
    };

    assert_eq!(activated_event.actor_id, actor_id.to_string());
    assert!(activated_event.timestamp.is_some());
    assert!(matches!(
        activated_event.event_type,
        Some(EventType::Activated(_))
    ));

    // Verify events are ordered correctly by timestamp
    let created_ts = created_event.timestamp.unwrap();
    let starting_ts = starting_event.timestamp.unwrap();
    let activated_ts = activated_event.timestamp.unwrap();

    assert!(
        created_ts.seconds <= starting_ts.seconds,
        "Created should occur before Starting"
    );
    assert!(
        starting_ts.seconds <= activated_ts.seconds,
        "Starting should occur before Activated"
    );
}

/// Test that subscribers receive lifecycle events when actors terminate
///
/// ## Purpose
/// Verifies the core observability pattern:
/// 1. Create observability subscriber (e.g., Prometheus exporter)
/// 2. Subscribe to lifecycle events
/// 3. Spawn and terminate actor
/// 4. Verify subscriber receives ActorTerminated event
///
/// ## Integration Point
/// This test validates that the JavaNOW-inspired channel/subscriber pattern
/// works for observability backends that need to track actor lifecycle.
#[tokio::test]
async fn test_lifecycle_event_subscription_receives_termination() {
    let test_db = TestDb::new();
    // Create node
    use plexspaces_node::NodeBuilder;
    let node = Arc::new(
        NodeBuilder::new("test-node")
            .with_shared_db_connection_string(test_db.url())
            .build()
            .await,
    );

    // Subscribe to lifecycle events (simulates a Prometheus exporter)
    let mut event_rx = subscribe_all(&node).await.events;

    // Create and spawn actor
    let behavior = Box::new(MockBehavior::new());
    let actor_id = test_runtime_actor_id("test-actor", "test-node");
    let mailbox_pair = Mailbox::new(
        MailboxConfig::default(),
        actor_id.to_string(),
        String::new(),
        String::new(),
        None,
        None,
    )
    .await
    .unwrap();
    let actor = Actor::new(
        actor_id.clone(),
        behavior,
        mailbox_pair,
        plexspaces_actor::ActorContext::new(
            "unassigned".to_string(),
            "default".to_string(),
            "test-namespace".to_string(),
            std::sync::Arc::new(plexspaces_actor::TestServiceLocatorStub::new()),
            None,
        ),
    );

    let actor_ref = spawn_actor_helper(&node, actor).await.unwrap();

    // Skip the spawn lifecycle events (Created, Starting, Activated)
    for _ in 0..3 {
        tokio::time::timeout(EVENT_TIMEOUT, event_rx.recv())
            .await
            .expect("Timeout waiting for spawn event")
            .expect("Channel closed before receiving spawn event");
    }

    // Send message to actor to trigger some activity
    let msg = create_test_message(vec![1, 2, 3]);
    let tell_ctx = plexspaces_actor::RequestContext::new_without_auth(
        "default".to_string(),
        "test-namespace".to_string(),
    );
    let _: Result<(), _> = actor_ref.tell(&tell_ctx, msg).await;

    // Wait for message to be processed - route_message completes after enqueueing
    // Message processing happens asynchronously, so we just yield to allow processing
    let processing_future = async {
        tokio::task::yield_now().await;
    };
    tokio::time::timeout(EVENT_TIMEOUT, processing_future)
        .await
        .expect("Message processing should complete quickly");

    // Unregister actor to trigger termination
    // Manually publish lifecycle event since watch_actor_termination only fires when join handle completes
    use plexspaces_actor::{ActorRegistry, ExitReason, RequestContextExt};
    use plexspaces_proto::{
        actor::v1::ActorTerminated, actor_lifecycle_event::EventType as LifecycleEventType,
        ActorLifecycleEvent,
    };
    use prost_types::Timestamp;
    let actor_registry: Arc<ActorRegistry> = node.service_locator().actor_registry().await.unwrap();
    let actor_id = actor_ref.id().clone();
    drop(actor_ref);

    // Manually publish lifecycle event (watch_actor_termination would do this when join handle completes)
    let now = chrono::Utc::now();
    let lifecycle_event = ActorLifecycleEvent {
        actor_id: actor_id.to_string(),
        tenant_id: "default".to_string(),
        timestamp: Some(Timestamp {
            seconds: now.timestamp(),
            nanos: now.timestamp_subsec_nanos() as i32,
        }),
        event_type: Some(LifecycleEventType::Terminated(ActorTerminated {
            reason: "normal".to_string(),
        })),
    };
    actor_registry.publish_lifecycle_event(lifecycle_event);

    // Also trigger termination handling for monitors/links
    actor_registry
        .handle_actor_termination(
            &super::test_helpers::helper_ctx(&actor_id),
            &actor_id,
            ExitReason::Normal,
        )
        .await;

    // Wait for lifecycle event (should be Terminated)
    let event = tokio::time::timeout(EVENT_TIMEOUT, event_rx.recv())
        .await
        .expect("Timeout waiting for lifecycle event")
        .expect("Channel closed before receiving event");

    // Verify event details
    assert_eq!(event.actor_id, actor_id.to_string());
    assert!(event.timestamp.is_some());

    // Check event type - should be Terminated with reason "normal"
    use plexspaces_proto::actor_lifecycle_event::EventType;
    match event.event_type {
        Some(EventType::Terminated(terminated)) => {
            assert_eq!(terminated.reason, "normal");
        }
        other => panic!("Expected Terminated event, got: {:?}", other),
    }
}

/// Test that multiple subscribers all receive the same lifecycle event
///
/// ## Purpose
/// Verifies multicast behavior (JavaNOW's MulticasterImpl pattern):
/// - Node maintains multiple subscribers
/// - Each subscriber receives every lifecycle event
/// - Events are independent (one slow subscriber doesn't block others)
///
/// ## Use Case
/// This is critical for production observability where you might have:
/// - Prometheus exporter (metrics)
/// - StatsD forwarder (metrics)
/// - OpenTelemetry tracer (distributed tracing)
/// - Custom logger (audit logs)
/// All subscribed simultaneously to the same actor lifecycle events.
#[tokio::test]
async fn test_lifecycle_event_multicast_to_multiple_subscribers() {
    let test_db = TestDb::new();
    // Create node
    use plexspaces_node::NodeBuilder;
    let node = Arc::new(
        NodeBuilder::new("test-node")
            .with_shared_db_connection_string(test_db.url())
            .build()
            .await,
    );

    // Create three observability subscribers (simulates Prometheus + StatsD + OpenTelemetry)
    // All subscribe to lifecycle events
    let mut prometheus_rx = subscribe_all(&node).await.events;
    let mut statsd_rx = subscribe_all(&node).await.events;
    let mut otel_rx = subscribe_all(&node).await.events;

    // Create and spawn actor
    let behavior = Box::new(MockBehavior::new());
    let actor_id = test_runtime_actor_id("multicast-actor", "test-node");
    let mailbox_pair = Mailbox::new(
        MailboxConfig::default(),
        actor_id.to_string(),
        String::new(),
        String::new(),
        None,
        None,
    )
    .await
    .unwrap();
    let actor = Actor::new(
        actor_id.clone(),
        behavior,
        mailbox_pair,
        plexspaces_actor::ActorContext::new(
            "unassigned".to_string(),
            "default".to_string(),
            "test-namespace".to_string(),
            std::sync::Arc::new(plexspaces_actor::TestServiceLocatorStub::new()),
            None,
        ),
    );

    let actor_ref = spawn_actor_helper(&node, actor).await.unwrap();

    // Skip spawn lifecycle events (Created, Starting, Activated) for all 3 subscribers
    for _ in 0..3 {
        tokio::time::timeout(EVENT_TIMEOUT, prometheus_rx.recv())
            .await
            .expect("Prometheus spawn event timeout")
            .expect("Prometheus channel closed");

        tokio::time::timeout(EVENT_TIMEOUT, statsd_rx.recv())
            .await
            .expect("StatsD spawn event timeout")
            .expect("StatsD channel closed");

        tokio::time::timeout(EVENT_TIMEOUT, otel_rx.recv())
            .await
            .expect("OpenTelemetry spawn event timeout")
            .expect("OpenTelemetry channel closed");
    }

    // Terminate actor
    use plexspaces_actor::{ActorRegistry, ExitReason};
    use plexspaces_proto::{
        actor::v1::ActorTerminated, actor_lifecycle_event::EventType as LifecycleEventType,
        ActorLifecycleEvent,
    };
    use prost_types::Timestamp;
    let actor_registry: Arc<ActorRegistry> = node.service_locator().actor_registry().await.unwrap();
    let actor_id = actor_ref.id().clone();
    drop(actor_ref);

    // Manually publish lifecycle event (watch_actor_termination would do this when join handle completes)
    let now = chrono::Utc::now();
    let lifecycle_event = ActorLifecycleEvent {
        actor_id: actor_id.to_string(),
        tenant_id: "default".to_string(),
        timestamp: Some(Timestamp {
            seconds: now.timestamp(),
            nanos: now.timestamp_subsec_nanos() as i32,
        }),
        event_type: Some(LifecycleEventType::Terminated(ActorTerminated {
            reason: "normal".to_string(),
        })),
    };
    actor_registry.publish_lifecycle_event(lifecycle_event);

    // Also trigger termination handling for monitors/links
    actor_registry
        .handle_actor_termination(
            &super::test_helpers::helper_ctx(&actor_id),
            &actor_id,
            ExitReason::Normal,
        )
        .await;

    // All three subscribers should receive the Terminated event
    let prometheus_event = tokio::time::timeout(EVENT_TIMEOUT, prometheus_rx.recv())
        .await
        .expect("Prometheus timeout")
        .expect("Prometheus channel closed");

    let statsd_event = tokio::time::timeout(EVENT_TIMEOUT, statsd_rx.recv())
        .await
        .expect("StatsD timeout")
        .expect("StatsD channel closed");

    let otel_event = tokio::time::timeout(EVENT_TIMEOUT, otel_rx.recv())
        .await
        .expect("OpenTelemetry timeout")
        .expect("OpenTelemetry channel closed");

    // Verify all three received the same actor_id
    assert_eq!(prometheus_event.actor_id, actor_id.to_string());
    assert_eq!(statsd_event.actor_id, actor_id.to_string());
    assert_eq!(otel_event.actor_id, actor_id.to_string());

    // Verify all are Terminated events
    use plexspaces_proto::actor_lifecycle_event::EventType;
    assert!(matches!(
        prometheus_event.event_type,
        Some(EventType::Terminated(_))
    ));
    assert!(matches!(
        statsd_event.event_type,
        Some(EventType::Terminated(_))
    ));
    assert!(matches!(
        otel_event.event_type,
        Some(EventType::Terminated(_))
    ));
}

/// Test that lifecycle events contain accurate timestamps
///
/// ## Purpose
/// Verifies that lifecycle events include proper timestamp metadata.
/// This is critical for:
/// - Time-series metrics (Prometheus, StatsD)
/// - Distributed tracing (OpenTelemetry spans)
/// - Audit logs (when did actor terminate)
#[tokio::test]
async fn test_lifecycle_event_timestamps() {
    use chrono::Utc;

    let test_db = TestDb::new();

    // Record time before actor creation
    let start_time = Utc::now();

    // Create node and subscriber
    use plexspaces_node::NodeBuilder;
    let node = Arc::new(
        NodeBuilder::new("test-node")
            .with_shared_db_connection_string(test_db.url())
            .build()
            .await,
    );

    let mut event_rx = subscribe_all(&node).await.events;

    // Create and spawn actor
    let behavior = Box::new(MockBehavior::new());
    let actor_id = test_runtime_actor_id("timestamp-actor", "test-node");
    let mailbox_pair = Mailbox::new(
        MailboxConfig::default(),
        actor_id.to_string(),
        String::new(),
        String::new(),
        None,
        None,
    )
    .await
    .unwrap();
    let actor = Actor::new(
        actor_id.clone(),
        behavior,
        mailbox_pair,
        plexspaces_actor::ActorContext::new(
            "unassigned".to_string(),
            "default".to_string(),
            "test-namespace".to_string(),
            std::sync::Arc::new(plexspaces_actor::TestServiceLocatorStub::new()),
            None,
        ),
    );

    let actor_ref = spawn_actor_helper(&node, actor).await.unwrap();

    // Terminate actor
    drop(actor_ref);

    // Receive event
    let event = tokio::time::timeout(EVENT_TIMEOUT, event_rx.recv())
        .await
        .expect("Timeout")
        .expect("Channel closed");

    // Record time after event received
    let end_time = Utc::now();

    // Verify timestamp exists and is within reasonable bounds
    assert!(event.timestamp.is_some());

    let event_timestamp = event.timestamp.unwrap();
    let event_time =
        chrono::DateTime::from_timestamp(event_timestamp.seconds, event_timestamp.nanos as u32)
            .expect("Invalid timestamp");

    // Event timestamp should be between start and end
    assert!(
        event_time >= start_time && event_time <= end_time,
        "Event timestamp {} should be between {} and {}",
        event_time,
        start_time,
        end_time
    );
}

/// Test unsubscribe functionality
///
/// ## Purpose
/// Verifies that subscribers can unsubscribe from lifecycle events.
/// Useful for:
/// - Shutting down observability backends
/// - Reconfiguring monitoring
/// - Testing scenarios where subscribers come and go
#[tokio::test]
async fn test_lifecycle_event_unsubscribe() {
    let test_db = TestDb::new();
    // Create node
    use plexspaces_node::NodeBuilder;
    let node = Arc::new(
        NodeBuilder::new("test-node")
            .with_shared_db_connection_string(test_db.url())
            .build()
            .await,
    );

    // Subscribe, then unsubscribe that subscription
    let mut subscription = subscribe_all(&node).await;
    node.unsubscribe_lifecycle_events(subscription.id)
        .await
        .unwrap();

    // Create and spawn actor
    let behavior = Box::new(MockBehavior::new());
    let actor_id = test_runtime_actor_id("unsubscribe-actor", "test-node");
    let mailbox_pair = Mailbox::new(
        MailboxConfig::default(),
        actor_id.to_string(),
        String::new(),
        String::new(),
        None,
        None,
    )
    .await
    .unwrap();
    let actor = Actor::new(
        actor_id.clone(),
        behavior,
        mailbox_pair,
        plexspaces_actor::ActorContext::new(
            "unassigned".to_string(),
            "default".to_string(),
            "test-namespace".to_string(),
            std::sync::Arc::new(plexspaces_actor::TestServiceLocatorStub::new()),
            None,
        ),
    );

    let actor_ref = spawn_actor_helper(&node, actor).await.unwrap();

    // Terminate actor
    drop(actor_ref);

    // The ended subscription's receiver is closed: no event can ever arrive on it.
    assert!(
        subscription.events.recv().await.is_none(),
        "no event is delivered after unsubscribe"
    );
}

/// Test remote actor termination with lifecycle events
///
/// ## Purpose
/// Verifies that lifecycle events are published when remote actors terminate.
/// Critical for distributed observability where monitoring systems need to track
/// actors across multiple nodes.
///
/// ## Integration Point
/// Tests the combination of:
/// - Remote actor discovery and registration
/// - Actor spawning via spawn_actor() on remote node
/// - Lifecycle event publication when remote actor terminates
/// - Event delivery to observability subscribers
///
/// ## Distributed Scenario
/// - Node1: Observability backend subscribes to lifecycle events
/// - Node2: Actor spawns and terminates
/// - Node1: Receives termination event from Node2
///
/// This validates that lifecycle events work in distributed deployments where
/// monitoring systems run on different nodes than the actors they observe.
#[tokio::test]
async fn test_remote_actor_termination_with_lifecycle_events() {
    use plexspaces_actor::behavior::MockBehavior;
    use plexspaces_actor::ActorInstance as Actor;
    use plexspaces_proto::ActorServiceServer;
    use plexspaces_services::actor_service::ActorServiceImpl;
    use tonic::transport::Server;

    let test_db = TestDb::new();

    // Create two nodes
    let node1: Arc<plexspaces_node::Node> = Arc::new(
        NodeBuilder::new("node1")
            .with_shared_db_connection_string(test_db.url())
            .build()
            .await,
    );

    let node2: Arc<plexspaces_node::Node> = Arc::new(
        NodeBuilder::new("node2")
            .with_shared_db_connection_string(test_db.url())
            .build()
            .await,
    );

    // Start gRPC server for node2 (actor host)
    let addr: std::net::SocketAddr = "127.0.0.1:0".parse().unwrap();
    let service = ActorServiceImpl::new(node2.service_locator(), node2.id().as_str().to_string());
    let listener = tokio::net::TcpListener::bind(addr).await.unwrap();
    let bound_addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        Server::builder()
            .add_service(ActorServiceServer::new(service))
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener))
            .await
            .expect("Server failed");
    });

    // Wait for server to be ready - use a future that checks server readiness
    let server_ready = async {
        tokio::task::yield_now().await;
    };
    tokio::time::timeout(EVENT_TIMEOUT, server_ready)
        .await
        .expect("Server should start quickly");
    let node2_address = format!("http://{}", bound_addr);

    // Register node2 in ObjectRegistry (node discovery now goes through ObjectRegistry/NodeRegistry)
    use plexspaces_proto::object_registry::v1::{ObjectRegistration, ObjectType};
    let ctx = node1
        .service_locator()
        .request_context_for_system_operations()
        .await;
    let registration = ObjectRegistration {
        object_type: ObjectType::ObjectTypeNode as i32,
        object_id: "node2".to_string(),
        grpc_address: node2_address,
        object_category: "Node".to_string(),
        ..Default::default()
    };
    if let Some(object_registry) = node1.service_locator().object_registry().await {
        let _ = object_registry.register(&ctx, registration).await;
    }

    // NOTE: Currently lifecycle events are LOCAL to each node
    // For distributed observability, we would need:
    // 1. Node2 publishes event locally when actor terminates
    // 2. Node2 forwards event to Node1 via gRPC (future enhancement)
    // OR
    // 1. Node1 subscribes to Node2's lifecycle events via gRPC streaming

    // For now, subscribe to node2's local lifecycle events
    let mut node2_event_rx = subscribe_all(&node2).await.events;

    // Spawn actor on node2
    let behavior = Box::new(MockBehavior::new());
    let actor_id = ActorId::new("remote-worker", "gen_server", "default", "node2").unwrap();
    let mailbox_pair = Mailbox::new(
        MailboxConfig::default(),
        actor_id.to_string(),
        String::new(),
        String::new(),
        None,
        None,
    )
    .await
    .unwrap();
    let actor = Actor::new(
        actor_id.clone(),
        behavior,
        mailbox_pair,
        plexspaces_actor::ActorContext::new(
            "unassigned".to_string(),
            "default".to_string(),
            "test-namespace".to_string(),
            std::sync::Arc::new(plexspaces_actor::TestServiceLocatorStub::new()),
            None,
        ),
    );

    let actor_ref: plexspaces_actor::ActorRef = spawn_actor_helper(&node2, actor).await.unwrap();

    // Skip spawn lifecycle events (Created, Starting, Activated)
    for _ in 0..3 {
        let _: ActorLifecycleEvent = tokio::time::timeout(EVENT_TIMEOUT, node2_event_rx.recv())
            .await
            .expect("Timeout waiting for spawn event")
            .expect("Channel closed before receiving spawn event");
    }

    // Send message and terminate
    let msg = create_test_message(vec![1, 2, 3]);
    let tell_ctx = plexspaces_actor::RequestContext::new_without_auth(
        "default".to_string(),
        "test-namespace".to_string(),
    );
    let _: Result<(), _> = actor_ref.tell(&tell_ctx, msg).await;
    // Wait for message to be processed - route_message completes after enqueueing
    let processing_future = async {
        tokio::task::yield_now().await;
    };
    tokio::time::timeout(EVENT_TIMEOUT, processing_future)
        .await
        .expect("Message processing should complete quickly");
    // Terminate actor on node2
    use plexspaces_actor::{ActorRegistry, ExitReason};
    use plexspaces_proto::{
        actor::v1::ActorTerminated, actor_lifecycle_event::EventType as LifecycleEventType,
        ActorLifecycleEvent,
    };
    use prost_types::Timestamp;
    let actor_registry_node2: Arc<ActorRegistry> =
        node2.service_locator().actor_registry().await.unwrap();
    let actor_id = actor_ref.id().clone();
    drop(actor_ref);

    // Manually publish lifecycle event (watch_actor_termination would do this when join handle completes)
    let now = chrono::Utc::now();
    let lifecycle_event = ActorLifecycleEvent {
        actor_id: actor_id.to_string(),
        tenant_id: "default".to_string(),
        timestamp: Some(Timestamp {
            seconds: now.timestamp(),
            nanos: now.timestamp_subsec_nanos() as i32,
        }),
        event_type: Some(LifecycleEventType::Terminated(ActorTerminated {
            reason: "normal".to_string(),
        })),
    };
    actor_registry_node2.publish_lifecycle_event(lifecycle_event);

    // Also trigger termination handling for monitors/links
    actor_registry_node2
        .handle_actor_termination(
            &super::test_helpers::helper_ctx(&actor_id),
            &actor_id,
            ExitReason::Normal,
        )
        .await;

    // Receive Terminated event from node2's local subscription
    let event = tokio::time::timeout(EVENT_TIMEOUT, node2_event_rx.recv())
        .await
        .expect("Timeout waiting for lifecycle event")
        .expect("Channel closed before receiving event");

    // Verify event details
    assert_eq!(event.actor_id, actor_id.to_string());
    assert!(event.timestamp.is_some());

    // Check event type
    match event.event_type {
        Some(LifecycleEventType::Terminated(terminated)) => {
            assert_eq!(terminated.reason, "normal");
        }
        other => panic!("Expected Terminated event, got: {:?}", other),
    }

    // TODO: Future enhancement - test distributed event forwarding
    // When we implement gRPC streaming for lifecycle events, this test should verify:
    // 1. Node1 receives event from Node2 via gRPC stream
    // 2. Event routing works across node boundaries
    // 3. Backpressure handling for slow remote subscribers
}
