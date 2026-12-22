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

//! Actor monitors and termination notification (`Node::monitor`, `__DOWN__` delivery).

use super::support::*;

// ============================================================================
// Monitoring Infrastructure Tests (monitor, handle_actor_termination)
// ============================================================================

#[tokio::test]
async fn test_monitor_local_actor() {
    let test_db = TestDb::new();
    let node = Arc::new(
        NodeBuilder::new("test-node")
            .with_shared_db_connection_string(test_db.url())
            .build()
            .await,
    );

    // Register a local actor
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
    let monitored_actor_id = test_runtime_actor_id("monitored-actor", "test-node");
    let supervisor_id = test_runtime_actor_id("supervisor", "test-node");
    let actor_ref = ActorRef::local(
        monitored_actor_id.clone(),
        "".to_string(),
        "".to_string(),
        mailbox.clone(),
        node.service_locator()
            .actor_registry()
            .await
            .expect("actor registry"),
        ActorVisibility::ActorVisibilityPublic,
    );

    // Register with ActorRegistry first (using MessageSender)
    register_actor_for_test(&node, actor_ref.id(), mailbox.clone()).await;

    let actor_registry = get_actor_registry(&node).await;
    let ctx = node
        .service_locator()
        .request_context_for_system_operations()
        .await;
    let actor_id = actor_ref.id().clone();
    let sender: Arc<dyn plexspaces_actor::MessageSender> = Arc::new(actor_ref);
    actor_registry
        .register_actor(
            &ctx,
            ActorRegistrationParams {
                actor_id,
                sender,
                actor_type: "gen_server".to_string(),
                config: None,
                instance: None,
                behavior_kind: None,
            },
        )
        .await
        .unwrap();

    // Register supervisor so it has a mailbox to receive __DOWN__ messages.
    let (sup_mailbox_inner, mut sup_mailbox_receiver) = Mailbox::new(
        mailbox_config_default(),
        format!("sup-mailbox-{}", ulid::Ulid::new()),
        String::new(),
        String::new(),
        None,
        None,
    )
    .await
    .unwrap();
    let sup_mailbox = Arc::new(sup_mailbox_inner);
    register_actor_for_test(&node, &supervisor_id, sup_mailbox.clone()).await;

    // Monitor the actor
    let monitor_ref = node
        .monitor(&ctx, &monitored_actor_id, &supervisor_id)
        .await
        .unwrap();

    // Verify monitor_ref is a ULID (26 characters)
    assert_eq!(monitor_ref.len(), 26);

    // Notify actor down (via ActorRegistry)
    let actor_registry = get_actor_registry(&node).await;
    actor_registry
        .handle_actor_termination(
            &empty_scope(),
            &monitored_actor_id,
            ExitReason::Error("test reason".to_string()),
        )
        .await;

    // Supervisor's mailbox should receive __DOWN__ message.
    let mut down_msg: Option<Message> = None;
    for _ in 0..10 {
        if let Some(msg) = sup_mailbox_receiver
            .dequeue_with_timeout(Some(MAILBOX_WAIT))
            .await
        {
            if msg.message_type == "__DOWN__" {
                down_msg = Some(msg);
                break;
            }
        }
    }
    let msg = down_msg.expect("Supervisor must receive __DOWN__ message");
    assert_eq!(
        msg.headers.get("down_from").map(|s| s.as_str()),
        Some(monitored_actor_id.to_string().as_str())
    );
    assert_eq!(
        msg.headers.get("down_reason").map(|s| s.as_str()),
        Some("test reason")
    );
}

#[tokio::test]
async fn test_monitor_local_actor_not_found() {
    let test_db = TestDb::new();
    let node = Arc::new(
        NodeBuilder::new("test-node")
            .with_shared_db_connection_string(test_db.url())
            .build()
            .await,
    );

    // Initialize services
    node.initialize_services().await.unwrap();

    // Try to monitor non-existent actor
    let ctx = node
        .service_locator()
        .request_context_for_system_operations()
        .await;
    let result = node
        .monitor(
            &ctx,
            &test_runtime_actor_id("nonexistent", "test-node"),
            &test_runtime_actor_id("supervisor", "test-node"),
        )
        .await;

    // Should fail with ActorNotFound
    assert!(matches!(result.unwrap_err(), NodeError::ActorNotFound(_)));
}

#[tokio::test]
async fn test_monitor_remote_actor_node_not_connected() {
    let test_db = TestDb::new();
    let node = Arc::new(
        NodeBuilder::new("monitor-test-local")
            .with_shared_db_connection_string(test_db.url())
            .build()
            .await,
    );

    // Try to monitor actor on a node that was never registered anywhere
    let ctx = node
        .service_locator()
        .request_context_for_system_operations()
        .await;
    let result = node
        .monitor(
            &ctx,
            &test_runtime_actor_id("test-actor", "nonexistent-remote-node"),
            &test_runtime_actor_id("supervisor", "monitor-test-local"),
        )
        .await;

    // Should fail with NodeNotConnected
    assert!(matches!(
        result.unwrap_err(),
        NodeError::NodeNotConnected(_)
    ));
}

#[tokio::test]
async fn test_notify_actor_down_no_monitors() {
    let test_db = TestDb::new();
    let node = Arc::new(
        NodeBuilder::new("test-node")
            .with_shared_db_connection_string(test_db.url())
            .build()
            .await,
    );

    // Notify for actor with no monitors (should not panic)
    let actor_registry = node.actor_registry().await.unwrap();
    actor_registry
        .handle_actor_termination(
            &empty_scope(),
            &test_runtime_actor_id("unmonitored-actor", "test-node"),
            ExitReason::Error("reason".to_string()),
        )
        .await;

    // Should succeed (no-op) - handle_actor_termination doesn't return Result, it's void
}

#[tokio::test]
async fn test_handle_actor_termination_multiple_monitors() {
    let test_db = TestDb::new();
    let node = Arc::new(
        NodeBuilder::new("test-node")
            .with_shared_db_connection_string(test_db.url())
            .build()
            .await,
    );

    // Register a local actor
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
    let watched_actor_id = test_runtime_actor_id("watched-actor", "test-node");
    let actor_ref = ActorRef::local(
        watched_actor_id.clone(),
        "".to_string(),
        "".to_string(),
        mailbox.clone(),
        node.service_locator()
            .actor_registry()
            .await
            .expect("actor registry"),
        ActorVisibility::ActorVisibilityPublic,
    );

    // Register with ActorRegistry first (using MessageSender)
    register_actor_for_test(&node, actor_ref.id(), mailbox.clone()).await;

    let actor_registry = get_actor_registry(&node).await;
    let ctx = node
        .service_locator()
        .request_context_for_system_operations()
        .await;
    let actor_id = actor_ref.id().clone();
    let sender: Arc<dyn plexspaces_actor::MessageSender> = Arc::new(actor_ref);
    actor_registry
        .register_actor(
            &ctx,
            ActorRegistrationParams {
                actor_id,
                sender,
                actor_type: "test_actor".to_string(),
                config: None,
                instance: None,
                behavior_kind: None,
            },
        )
        .await
        .unwrap();

    // Register 3 supervisor actors with mailboxes.
    let sup1_id = test_runtime_actor_id("sup1", "test-node");
    let sup2_id = test_runtime_actor_id("sup2", "test-node");
    let sup3_id = test_runtime_actor_id("sup3", "test-node");

    let (sup1_mbox_inner, mut sup1_mbox_receiver) = Mailbox::new(
        mailbox_config_default(),
        format!("sup1-{}", ulid::Ulid::new()),
        String::new(),
        String::new(),
        None,
        None,
    )
    .await
    .unwrap();
    let sup1_mbox = Arc::new(sup1_mbox_inner);
    let (sup2_mbox_inner, mut sup2_mbox_receiver) = Mailbox::new(
        mailbox_config_default(),
        format!("sup2-{}", ulid::Ulid::new()),
        String::new(),
        String::new(),
        None,
        None,
    )
    .await
    .unwrap();
    let sup2_mbox = Arc::new(sup2_mbox_inner);
    let (sup3_mbox_inner, mut sup3_mbox_receiver) = Mailbox::new(
        mailbox_config_default(),
        format!("sup3-{}", ulid::Ulid::new()),
        String::new(),
        String::new(),
        None,
        None,
    )
    .await
    .unwrap();
    let sup3_mbox = Arc::new(sup3_mbox_inner);
    register_actor_for_test(&node, &sup1_id, sup1_mbox.clone()).await;
    register_actor_for_test(&node, &sup2_id, sup2_mbox.clone()).await;
    register_actor_for_test(&node, &sup3_id, sup3_mbox.clone()).await;

    node.monitor(&ctx, &watched_actor_id, &sup1_id)
        .await
        .unwrap();
    node.monitor(&ctx, &watched_actor_id, &sup2_id)
        .await
        .unwrap();
    node.monitor(&ctx, &watched_actor_id, &sup3_id)
        .await
        .unwrap();

    // Notify actor down
    let actor_registry = node.actor_registry().await.unwrap();
    actor_registry
        .handle_actor_termination(
            &empty_scope(),
            &watched_actor_id,
            ExitReason::Error("crashed".to_string()),
        )
        .await;

    // All 3 supervisor mailboxes should receive __DOWN__ messages.
    for (sup_rx, sup_name) in [
        (&mut sup1_mbox_receiver, "sup1"),
        (&mut sup2_mbox_receiver, "sup2"),
        (&mut sup3_mbox_receiver, "sup3"),
    ] {
        let mut found = false;
        for _ in 0..10 {
            if let Some(msg) = sup_rx.dequeue_with_timeout(Some(MAILBOX_WAIT)).await {
                if msg.message_type == "__DOWN__" {
                    assert_eq!(
                        msg.headers.get("down_reason").map(|s| s.as_str()),
                        Some("crashed"),
                        "{} should get 'crashed' reason",
                        sup_name
                    );
                    found = true;
                    break;
                }
            }
        }
        assert!(found, "{} must receive __DOWN__", sup_name);
    }
}
