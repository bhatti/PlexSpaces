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

//! Tests for service wrappers
//!
//! These tests verify that service wrappers correctly adapt Node's services
//! to the traits defined in plexspaces_actor::actor_context.

use plexspaces_actor::RequestContextExt;
use plexspaces_node::NodeBuilder;
use plexspaces_test_utils::messages::create_test_message;
use plexspaces_test_utils::test_db::TestDb;
use std::sync::Arc;

#[tokio::test]
async fn test_actor_service_wrapper_send_message_remote_not_implemented() {
    let test_db = TestDb::new();
    let node: Arc<plexspaces_node::Node> = Arc::new(
        NodeBuilder::new("test-node")
            .with_shared_db_connection_string(test_db.url())
            .with_listen_addr("127.0.0.1:8000")
            .build()
            .await,
    );

    use plexspaces_services::actor_service::ActorServiceImpl;
    let actor_service = Arc::new(ActorServiceImpl::new(
        node.service_locator(),
        node.id().as_str().to_string(),
    ));

    // Try to send to remote actor (will fail because actor doesn't exist or remote not implemented)
    let message = create_test_message(b"hello".to_vec());
    let ctx = plexspaces_actor::RequestContext::new_without_auth(
        "default".to_string(),
        "default".to_string(),
    );
    let result = actor_service
        .send(
            ctx,
            "remote-actor//gen_server::default@remote-node",
            message,
            false,
            None,
        )
        .await;

    // A failed remote hop is the one fixed text for every caller, whatever the transport said.
    let error_msg = result.unwrap_err().to_string();
    assert!(
        error_msg.contains("Send failed: remote node is unavailable"),
        "Expected the fixed remote-hop text, got: {}",
        error_msg
    );
}

#[tokio::test]
async fn test_object_registry_wrapper() {
    use plexspaces_actor::object_registry::{ObjectRegistryImpl, SqliteObjectRegistryRepository};
    use plexspaces_proto::object_registry::v1::{ObjectRegistration, ObjectType};
    use std::sync::Arc;

    // Create ObjectRegistryImpl with SQLite :memory: backend
    let object_repo = Arc::new(
        SqliteObjectRegistryRepository::new(":memory:", Arc::new(plexspaces_common::SystemClock))
            .await
            .unwrap(),
    );
    let registry = Arc::new(ObjectRegistryImpl::new(object_repo));

    // Register an actor
    use plexspaces_actor::{RequestContext, RequestContextExt};
    let ctx = RequestContext::new_without_auth("default".to_string(), "default".to_string());
    let registration = ObjectRegistration {
        object_id: "test-actor//gen_server::default@node1".to_string(),
        object_type: ObjectType::ObjectTypeActor as i32,
        object_category: "GenServer".to_string(),
        grpc_address: "http://node1:8000".to_string(),
        tenant_id: "default".to_string(),
        namespace: "default".to_string(),
        ..Default::default()
    };
    registry.register(&ctx, registration).await.unwrap();

    // Test lookup using trait method signature: lookup(ctx, object_type, object_id)
    let result = registry
        .lookup(
            &ctx,
            ObjectType::ObjectTypeActor,
            "test-actor//gen_server::default@node1",
        )
        .await;
    assert!(result.is_ok());
    let found = result.unwrap();
    assert!(found.is_some());
    let reg = found.unwrap();
    assert_eq!(reg.object_id, "test-actor//gen_server::default@node1");
    assert_eq!(reg.grpc_address, "http://node1:8000");
}

#[tokio::test]
async fn test_node_registers_a_tenant_scoped_channel_service() {
    use plexspaces_actor::{RequestContext, RequestContextExt};

    let test_db = TestDb::new();

    let node = NodeBuilder::new("channel-node")
        .with_shared_db_connection_string(test_db.url())
        .with_listen_addr("127.0.0.1:8000")
        .build()
        .await;
    let channels = node
        .service_locator()
        .get_channel_service()
        .await
        .expect("node registers its ChannelService");

    let tenant_a = RequestContext::new_without_auth("tenant-a".to_string(), "ns".to_string());
    let tenant_b = RequestContext::new_without_auth("tenant-b".to_string(), "ns".to_string());
    channels
        .send_to_queue(&tenant_b, "jobs", create_test_message(b"for-b".to_vec()))
        .await
        .unwrap();
    channels
        .send_to_queue(&tenant_a, "jobs", create_test_message(b"for-a".to_vec()))
        .await
        .unwrap();

    let timeout = Some(std::time::Duration::from_secs(30));
    let got_a = channels
        .receive_from_queue(&tenant_a, "jobs", timeout)
        .await
        .unwrap();
    let got_b = channels
        .receive_from_queue(&tenant_b, "jobs", timeout)
        .await
        .unwrap();
    assert_eq!(got_a.unwrap().payload, b"for-a");
    assert_eq!(got_b.unwrap().payload, b"for-b");
}

#[tokio::test]
async fn test_node_has_one_event_bus_over_its_channel_service() {
    use futures::StreamExt;
    use plexspaces_proto::events::v1::NodeReachableEvent;

    let test_db = TestDb::new();
    let node = NodeBuilder::new("bus-node")
        .with_shared_db_connection_string(test_db.url())
        .with_listen_addr("127.0.0.1:8000")
        .build()
        .await;
    let bus = node.service_locator().event_bus();
    let again = node.service_locator().event_bus();
    assert!(
        std::sync::Arc::ptr_eq(&bus, &again),
        "exactly one bus per node"
    );

    let mut events = bus.subscribe_system::<NodeReachableEvent>().await.unwrap();
    bus.publish_system(&NodeReachableEvent {
        node_id: "peer".into(),
        ..Default::default()
    })
    .await
    .unwrap();
    assert_eq!(events.next().await.unwrap().node_id, "peer");
}
