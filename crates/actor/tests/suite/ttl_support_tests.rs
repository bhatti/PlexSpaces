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

//! TTL (Time-To-Live) Support Tests
//!
//! Tests for message TTL functionality to prevent stale messages
//! from accumulating in mailboxes.

use plexspaces_actor::ActorId;
use plexspaces_actor::ActorRef;
use plexspaces_actor::{Message, RequestContextExt};
use plexspaces_channel::mailbox::{Mailbox, MailboxConfig};
use std::sync::Arc;
use std::time::Duration;
use ulid::Ulid;

/// Helper to create a test message
fn create_test_message(payload: Vec<u8>) -> Message {
    Message {
        id: Ulid::new().to_string(),
        payload,
        timestamp: Some(prost_types::Timestamp::from(std::time::SystemTime::now())),
        ..Default::default()
    }
}

/// Helper to create a test message with TTL
fn create_test_message_with_ttl(payload: Vec<u8>, ttl: Duration) -> Message {
    let mut msg = create_test_message(payload);
    msg.ttl = Some(prost_types::Duration {
        seconds: ttl.as_secs() as i64,
        nanos: ttl.subsec_nanos() as i32,
    });
    msg
}

/// The creation time recorded in the message timestamp.
fn created_at(message: &Message) -> std::time::SystemTime {
    let timestamp = message.timestamp.as_ref().unwrap();
    std::time::UNIX_EPOCH + Duration::new(timestamp.seconds as u64, timestamp.nanos as u32)
}

/// Helper to check if a message is expired at `now`, based on timestamp and TTL. The caller
/// supplies the instant so tests need not wait for real time to pass.
fn is_message_expired(message: &Message, now: std::time::SystemTime) -> bool {
    if message.ttl.is_none() || message.timestamp.is_none() {
        return false;
    }

    let ttl = message.ttl.as_ref().unwrap();
    let timestamp = message.timestamp.as_ref().unwrap();

    let ttl_duration = Duration::new(ttl.seconds as u64, ttl.nanos as u32);
    let created_at =
        std::time::UNIX_EPOCH + Duration::new(timestamp.seconds as u64, timestamp.nanos as u32);
    let expiry = created_at + ttl_duration;

    now > expiry
}

#[tokio::test]
async fn test_message_with_ttl_is_expired_after_ttl() {
    // Create a message with a very short TTL (10ms)
    let message = create_test_message_with_ttl(b"test".to_vec(), Duration::from_millis(10));

    // Message should be expired once the TTL has elapsed
    assert!(is_message_expired(
        &message,
        created_at(&message) + Duration::from_millis(20)
    ));
}

#[tokio::test]
async fn test_message_without_ttl_is_not_expired() {
    // Create a message without TTL
    let message = create_test_message(b"test".to_vec());

    // Message should not be expired (no TTL means never expires)
    assert!(!is_message_expired(
        &message,
        created_at(&message) + Duration::from_secs(3600)
    ));
}

#[tokio::test]
async fn test_message_with_ttl_not_expired_before_ttl() {
    // Create a message with TTL (100ms)
    let message = create_test_message_with_ttl(b"test".to_vec(), Duration::from_millis(100));

    // Message should not be expired before the TTL has elapsed
    assert!(!is_message_expired(
        &message,
        created_at(&message) + Duration::from_millis(50)
    ));
}

#[tokio::test]
async fn test_message_ttl_preserved_in_proto() {
    // Create a message with TTL
    let ttl = Duration::from_secs(60);
    let message = create_test_message_with_ttl(b"test".to_vec(), ttl);

    // TTL should be set
    assert!(message.ttl.is_some());
    let proto_ttl = message.ttl.as_ref().unwrap();
    assert_eq!(proto_ttl.seconds, 60);
    assert_eq!(proto_ttl.nanos, 0);
}

#[tokio::test]
async fn test_actor_ref_tell_with_ttl_message() {
    // Create actor ref and mailbox with sufficient capacity
    let mut mailbox_config = MailboxConfig::default();
    mailbox_config.capacity = 1000; // Large capacity to prevent "Mailbox is full" errors
    let actor_id = ActorId::new(
        "test".to_string(),
        "gen_server".to_string(),
        "test".to_string(),
        "node1".to_string(),
    )
    .expect("ttl test actor id should be valid");
    let (mailbox_inner, mut mailbox_receiver) = Mailbox::new(
        mailbox_config,
        actor_id.to_string(),
        String::new(),
        String::new(),
        None,
        None,
    )
    .await
    .unwrap();
    let mailbox = Arc::new(mailbox_inner);
    use plexspaces_node::create_default_service_locator;
    let service_locator = create_default_service_locator(Some("test-node".to_string()), None).await.expect("default service locator");
    let actor_ref = ActorRef::local(
        actor_id,
        "test".to_string(),
        "test".to_string(),
        Arc::clone(&mailbox),
        service_locator
            .actor_registry()
            .await
            .expect("actor registry"),
        plexspaces_proto::actor::v1::ActorVisibility::ActorVisibilityPublic,
    );

    // Register actor before calling tell()
    use plexspaces_actor::{ActorRegistrationParams, RequestContext};
    let tell_ctx = RequestContext::new_without_auth("test".to_string(), "default".to_string());
    if let Some(registry) = service_locator.actor_registry().await {
        let actor_id = actor_ref.id().clone();
        let sender: Arc<dyn plexspaces_actor::MessageSender> = Arc::new(actor_ref.clone());
        registry
            .register_actor(
                &tell_ctx,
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
    }

    // Create message with TTL
    let message = create_test_message_with_ttl(b"test".to_vec(), Duration::from_secs(1));
    let message_id = message.id.clone();

    // Send message
    actor_ref.tell(&tell_ctx, message).await.unwrap();

    // Message should be in mailbox
    let received = mailbox_receiver.dequeue().await;
    assert!(received.is_some());
    let received_msg = received.unwrap();
    // ActorRef::tell adds "req-" prefix to message IDs for request tracking
    assert_eq!(received_msg.id, format!("req-{}", message_id));

    // TTL should be preserved (ttl is an Option field in proto Message)
    assert!(received_msg.ttl.is_some());
}

#[tokio::test]
async fn test_expired_message_detected_by_helper() {
    // Create message with very short TTL
    let message = create_test_message_with_ttl(b"test".to_vec(), Duration::from_millis(1));

    // Message should not be expired at its creation time
    assert!(!is_message_expired(&message, created_at(&message)));

    // Message should be expired once the TTL has elapsed
    assert!(is_message_expired(
        &message,
        created_at(&message) + Duration::from_millis(10)
    ));
}

#[tokio::test]
async fn test_message_ttl_direct_access() {
    let message = create_test_message(b"test".to_vec());

    // Initially no TTL
    assert!(message.ttl.is_none());

    // Create message with TTL
    let ttl = Duration::from_secs(30);
    let message_with_ttl = create_test_message_with_ttl(b"test".to_vec(), ttl);

    // TTL should be set
    assert!(message_with_ttl.ttl.is_some());
    let proto_ttl = message_with_ttl.ttl.as_ref().unwrap();
    assert_eq!(proto_ttl.seconds, 30);
}
