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

//! Startup and shutdown of the node outbox (`runtime.outbox`).

use super::support::*;
use plexspaces_proto::node::v1::{OutboxRuntimeConfig, RuntimeConfig};

async fn node_with_outbox(outbox: Option<OutboxRuntimeConfig>) -> (TestDb, Arc<Node>) {
    let test_db = TestDb::new();
    let node = NodeBuilder::new("outbox-node")
        .with_shared_db_connection_string(test_db.url())
        .with_listen_addr("127.0.0.1:8000")
        .build()
        .await;
    let mut runtime = node
        .service_locator()
        .get_runtime_config()
        .await
        .unwrap_or_default();
    runtime.outbox = outbox;
    node.service_locator()
        .register_runtime_config(RuntimeConfig { ..runtime })
        .await;
    (test_db, Arc::new(node))
}

#[tokio::test]
async fn a_disabled_outbox_registers_no_service() {
    let (_db, node) = node_with_outbox(None).await;
    node.start_outbox().await.unwrap();
    assert!(node.service_locator().get_outbox_service().await.is_none());
}

#[tokio::test]
async fn an_enabled_outbox_registers_a_service_that_shutdown_stops() {
    let config = OutboxRuntimeConfig {
        enabled: true,
        ..Default::default()
    };
    let (_db, node) = node_with_outbox(Some(config)).await;
    node.start_outbox().await.unwrap();

    let outbox = node
        .service_locator()
        .get_outbox_service()
        .await
        .expect("registered");
    let ctx = RequestContext::new_without_auth("tenant".to_string(), "ns".to_string());
    outbox
        .enqueue(&ctx, "other-node", Message::default())
        .await
        .unwrap();
    assert_eq!(outbox.status(&ctx).await.unwrap().active_destinations, 1);

    node.stop_outbox(std::time::Duration::from_secs(30)).await;
    assert!(matches!(
        outbox.enqueue(&ctx, "other-node", Message::default()).await,
        Err(plexspaces_common::outbox_service::OutboxServiceError::Backend(_))
    ));
}

#[tokio::test]
async fn an_outbox_with_a_foreign_channel_provider_is_refused() {
    let config = OutboxRuntimeConfig {
        enabled: true,
        channel_provider: "kafka".to_string(),
        ..Default::default()
    };
    let (_db, node) = node_with_outbox(Some(config)).await;
    let err = node.start_outbox().await.unwrap_err();
    assert!(err.to_string().contains("channel_provider"), "{err}");
}

/// A queued message goes through the shared database and reaches its actor with every routing
/// field it was sent with: the relay needs `receiver_id` to deliver, and the actor sees the rest.
#[tokio::test]
async fn a_queued_message_reaches_its_actor_with_every_field_intact() {
    let config = OutboxRuntimeConfig {
        enabled: true,
        ..Default::default()
    };
    let (_db, node) = node_with_outbox(Some(config)).await;
    node.start_outbox().await.unwrap();

    let ctx = RequestContext::new_without_auth("tenant".to_string(), "ns".to_string());
    let actor_id = ActorId::new("receiver", "gen_server", "ns", node.id().as_str()).unwrap();
    let (mailbox, mut receiver) = Mailbox::new(
        mailbox_config_default(),
        format!("outbox-receiver-{}", ulid::Ulid::new()),
        String::new(),
        String::new(),
        None,
        None,
    )
    .await
    .unwrap();
    let sender: Arc<dyn plexspaces_actor::MessageSender> = Arc::new(ActorRef::local(
        actor_id.clone(),
        String::new(),
        String::new(),
        Arc::new(mailbox),
        node.service_locator()
            .actor_registry()
            .await
            .expect("actor registry"),
        ActorVisibility::ActorVisibilityPublic,
    ));
    node.service_locator()
        .actor_registry()
        .await
        .expect("actor registry")
        .register_actor(
            &ctx,
            ActorRegistrationParams {
                actor_id: actor_id.clone(),
                sender,
                actor_type: "gen_server".to_string(),
                config: None,
                instance: None,
                behavior_kind: None,
            },
        )
        .await
        .unwrap();

    let sent = Message {
        id: ulid::Ulid::new().to_string(),
        receiver_id: actor_id.to_string(),
        sender_id: "caller@elsewhere".to_string(),
        message_type: "order.created".to_string(),
        correlation_id: "corr-1".to_string(),
        payload: b"payload".to_vec(),
        headers: [("k".to_string(), "v".to_string())].into(),
        ..Default::default()
    };
    let outbox = node
        .service_locator()
        .get_outbox_service()
        .await
        .expect("registered");
    outbox
        .enqueue(&ctx, node.id().as_str(), sent.clone())
        .await
        .unwrap();

    let got = receiver
        .dequeue_with_timeout(Some(MAILBOX_WAIT))
        .await
        .expect("delivered");
    assert_eq!(got.receiver_id, sent.receiver_id);
    assert_eq!(got.sender_id, sent.sender_id);
    assert_eq!(got.message_type, sent.message_type);
    assert_eq!(got.correlation_id, sent.correlation_id);
    assert_eq!(got.payload, sent.payload);
    assert_eq!(got.headers, sent.headers);
    node.stop_outbox(std::time::Duration::from_secs(30)).await;
}
