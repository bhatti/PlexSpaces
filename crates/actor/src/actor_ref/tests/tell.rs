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

//! Tests of `tell`.

use std::sync::Arc;

use plexspaces_channel::mailbox::{Mailbox, MailboxConfig};
use plexspaces_proto::actor::v1::ActorVisibility;
use plexspaces_proto::common::v1::Message;
use ulid::Ulid;

use super::common::{
    create_test_mailbox, create_test_message, create_test_registry, tell_test_ctx, test_actor_id,
    test_actor_id_string,
};
use crate::actor_ref::ActorRef;
use crate::RequestContextExt;

/// TEST 3: Can send message via tell() with context (local actor)
#[tokio::test]
async fn test_tell_sends_message_local() {
    let (mailbox, mut receiver) = create_test_mailbox().await;
    let registry = create_test_registry().await;
    let actor_ref = ActorRef::local(
        test_actor_id("test-actor", "node1"),
        "",
        "test",
        mailbox.clone(),
        registry.clone(),
        ActorVisibility::ActorVisibilityPublic,
    );

    // Register actor before calling tell()
    use crate::RequestContext;
    {
        // Tenant comes from auth, not config
        let ctx = RequestContext::new_without_auth(String::new(), String::new()).with_admin(true);
        let sender: Arc<dyn crate::MessageSender> = Arc::new(actor_ref.clone());
        registry
            .register_actor(
                &ctx,
                crate::ActorRegistrationParams {
                    actor_id: test_actor_id("test-actor", "node1"),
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

    let message = create_test_message(b"hello".to_vec());

    // Send message
    let message_id = message.id.clone();
    let ctx = tell_test_ctx();
    actor_ref.tell(&ctx, message).await.unwrap();

    // Verify received
    let received = receiver.dequeue().await.unwrap();
    assert_eq!(received.id, format!("req-{}", message_id));
}

/// TEST 11: tell() with context - local actor (same node)
#[tokio::test]
async fn test_tell_with_context_local() {
    let (mailbox, mut receiver) = create_test_mailbox().await;
    let registry = create_test_registry().await;
    let actor_ref = ActorRef::local(
        test_actor_id("target-actor", "node1"),
        "",
        "test",
        mailbox.clone(),
        registry.clone(),
        ActorVisibility::ActorVisibilityPublic,
    );

    // Register actor before calling tell()
    use crate::RequestContext;
    {
        // Tenant comes from auth, not config
        let ctx = RequestContext::new_without_auth(String::new(), String::new()).with_admin(true);
        let sender: Arc<dyn crate::MessageSender> = Arc::new(actor_ref.clone());
        registry
            .register_actor(
                &ctx,
                crate::ActorRegistrationParams {
                    actor_id: test_actor_id("target-actor", "node1"),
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

    let message = create_test_message(b"hello".to_vec());
    let message_id = message.id.clone();

    let ctx = tell_test_ctx();
    actor_ref.tell(&ctx, message).await.unwrap();

    let received = receiver.dequeue().await.unwrap();
    assert_eq!(received.id, format!("req-{}", message_id));
}

/// The grant of a restricted (guest) context decides before the mailbox is touched: a foreign
/// namespace, a declared extra and a claimed sender outside the grant.
#[tokio::test]
async fn a_local_tell_is_refused_outside_the_grant_and_for_a_forged_sender() {
    use crate::{ActorRefError, RequestContext};
    let (mailbox, mut receiver) = create_test_mailbox().await;
    let registry = create_test_registry().await;
    // The ref lives in namespace `test`.
    let actor_ref = ActorRef::local(
        test_actor_id("target-actor", "node1"),
        "t1",
        "test",
        mailbox,
        registry,
        ActorVisibility::ActorVisibilityPublic,
    );
    let foreign_guest = RequestContext::deployed_code("t1".to_string(), "other".to_string(), &[]);
    let extra_guest =
        RequestContext::deployed_code("t1".to_string(), "other".to_string(), &["test".to_string()]);

    let refused = actor_ref
        .tell(&foreign_guest, create_test_message(b"x".to_vec()))
        .await;
    assert!(
        matches!(refused, Err(ActorRefError::NamespaceNotAllowed)),
        "{refused:?}"
    );

    let victim = crate::ActorId::new("victim", "worker", "secret", "node1").unwrap();
    let forged = Message {
        sender_id: victim.to_string(),
        ..create_test_message(b"y".to_vec())
    };
    let refused = actor_ref.tell(&extra_guest, forged).await;
    assert!(
        matches!(refused, Err(ActorRefError::NamespaceNotAllowed)),
        "{refused:?}"
    );

    actor_ref
        .tell(&extra_guest, create_test_message(b"z".to_vec()))
        .await
        .unwrap();
    // The first delivery is the allowed one: the refused messages never reached the mailbox.
    assert_eq!(receiver.dequeue().await.unwrap().payload, b"z");
}

/// A remote ref refuses outside the grant before any hop (the remote path shares the check).
#[tokio::test]
async fn a_remote_tell_is_refused_outside_the_grant() {
    use crate::{ActorRefError, RequestContext};
    // A reference does not keep the registry alive, so the test does.
    let registry = create_test_registry().await;
    let actor_ref = ActorRef::remote(
        test_actor_id("target-actor", "node2"),
        "t1".to_string(),
        "test".to_string(),
        "node2".to_string(),
        registry.clone(),
        ActorVisibility::ActorVisibilityPublic,
    );
    let guest = RequestContext::deployed_code("t1".to_string(), "other".to_string(), &[]);

    let refused = actor_ref
        .tell(&guest, create_test_message(b"x".to_vec()))
        .await;
    assert!(
        matches!(refused, Err(ActorRefError::NamespaceNotAllowed)),
        "{refused:?}"
    );
}

/// TEST 12: tell() - remote actor (different node) using unified API
#[tokio::test]
async fn test_tell_remote() {
    // Create a mock actor service that tracks sent messages
    let sent_messages: Arc<std::sync::Mutex<Vec<(String, Message)>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let _sent_messages_clone = sent_messages.clone();

    // Create remote ActorRef backed by the registry

    let registry = create_test_registry().await;
    // Use actor crate's ActorRef for remote actors
    let actor_ref = ActorRef::remote(
        test_actor_id("target-actor", "node2"),
        "test".to_string(), // tenant_id
        "test".to_string(), // namespace
        "node2".to_string(),
        // A reference does not keep the registry alive, so the test does.
        registry.clone(),
        ActorVisibility::ActorVisibilityPublic,
    );

    let message = create_test_message(b"remote hello".to_vec());
    // Remote tell will fail (no server), but that's expected in unit test
    // The caller is in the tenant of the reference, so the visibility check passes and the
    // failure is the remote hop itself.
    let ctx = crate::RequestContext::new_without_auth("test".to_string(), "test".to_string());
    let result = actor_ref.tell(&ctx, message.clone()).await;
    // No ActorService is wired, so the remote hop fails with the one fixed text.
    match result {
        Err(crate::ActorRefError::SendFailed(text)) => {
            assert_eq!(text, "Send failed: remote node is unavailable")
        }
        other => panic!("expected the fixed remote-hop failure, got {other:?}"),
    }
}

/// Helper to create test ActorContext with custom ActorService
/// TEST 13: tell() - reply routing (correlation_id) using unified API
#[tokio::test]
async fn test_tell_reply_routing() {
    // Test that messages with correlation_id can be routed as replies via PendingAsks.
    let correlation_id = "test-corr-123".to_string();
    let reply_mailbox_id = format!("reply-mailbox-{}", Ulid::new());
    let (_reply_mailbox, _reply_receiver) = Mailbox::new(
        MailboxConfig::default(),
        reply_mailbox_id,
        String::new(),
        String::new(),
        None,
        None,
    )
    .await
    .expect("Failed to create reply mailbox");
    let _reply_mailbox = Arc::new(_reply_mailbox);
    let _reply_actor_id = test_actor_id_string(&format!("reply-{}", correlation_id), "node1");

    // Create a local ActorRef that will receive the reply
    let (target_mailbox_arc, mut target_receiver) = create_test_mailbox().await;
    let registry = create_test_registry().await;
    let target_ref = ActorRef::local(
        test_actor_id("target", "node1"),
        "".to_string(),
        "test".to_string(),
        Arc::clone(&target_mailbox_arc),
        registry.clone(),
        ActorVisibility::ActorVisibilityPublic,
    );

    // Register actor before calling tell()
    use crate::RequestContext;
    {
        // Tenant comes from auth, not config
        let ctx = RequestContext::new_without_auth(String::new(), String::new()).with_admin(true);
        let sender: Arc<dyn crate::MessageSender> = Arc::new(target_ref.clone());
        registry
            .register_actor(
                &ctx,
                crate::ActorRegistrationParams {
                    actor_id: test_actor_id("target", "node1"),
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

    // Send reply message with correlation_id (simulating reply from another actor)
    let mut reply_message = create_test_message(b"reply".to_vec());
    reply_message.correlation_id = correlation_id.clone();
    reply_message.sender_id = test_actor_id_string("other-actor", "node1"); // Different sender to avoid self-messaging check

    // Send via ActorRef — PendingAsks would intercept if there's a pending ask.
    // For this test, we just verify the message can be sent to the mailbox.
    let ctx = tell_test_ctx();
    target_ref.tell(&ctx, reply_message.clone()).await.unwrap();

    // Verify message was received
    let received = target_receiver.dequeue().await.unwrap();
    assert_eq!(received.correlation_id, correlation_id);
    assert_eq!(received.payload, b"reply");
}

/// TEST 19: tell() with context - node_id comparison (local vs remote)
#[tokio::test]
async fn test_tell_node_id_comparison() {
    // Test local (same node)
    let (mailbox1, mut receiver1) = create_test_mailbox().await;
    let registry = create_test_registry().await;
    let actor_ref1 = ActorRef::local(
        test_actor_id("actor", "node1"),
        "",
        "test",
        mailbox1.clone(),
        registry.clone(),
        ActorVisibility::ActorVisibilityPublic,
    );

    // Register actor before calling tell()
    use crate::RequestContext;
    {
        // Tenant comes from auth, not config
        let ctx = RequestContext::new_without_auth(String::new(), String::new()).with_admin(true);
        let sender: Arc<dyn crate::MessageSender> = Arc::new(actor_ref1.clone());
        registry
            .register_actor(
                &ctx,
                crate::ActorRegistrationParams {
                    actor_id: test_actor_id("actor", "node1"),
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

    let ctx = tell_test_ctx();
    actor_ref1
        .tell(&ctx, create_test_message(b"local".to_vec()))
        .await
        .unwrap();
    assert!(receiver1.dequeue().await.is_some());

    // Test remote (different node)
    let sent_messages: Arc<std::sync::Mutex<Vec<(String, Message)>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let _sent_messages_clone = sent_messages.clone();

    // Remote actor testing is now done in integration tests
    // For unit tests, we verify local behavior
    let (mailbox2, mut receiver2) = create_test_mailbox().await;
    let actor_ref2 = ActorRef::local(
        test_actor_id("actor", "node1"),
        "",
        "test",
        mailbox2,
        registry,
        ActorVisibility::ActorVisibilityPublic,
    );
    actor_ref2
        .tell(&ctx, create_test_message(b"remote".to_vec()))
        .await
        .unwrap();
    assert!(receiver2.dequeue().await.is_some());
}

/// Routing series are labelled by the caller's tenant and namespace plus a closed failure
/// reason; the actor id, the message type and the error text are never labels.
#[test]
fn routing_series_carry_exactly_tenant_namespace_and_closed_reasons() {
    use crate::test_metrics::{keys, series_label_keys_async};

    let series = series_label_keys_async(async {
        let (mailbox, _receiver) = create_test_mailbox().await;
        let registry = create_test_registry().await;
        let local = ActorRef::local(
            test_actor_id("target-actor", "node1"),
            "",
            "test",
            mailbox,
            registry.clone(),
            ActorVisibility::ActorVisibilityPublic,
        );
        let ctx = tell_test_ctx();
        local
            .tell(&ctx, create_test_message(b"ok".to_vec()))
            .await
            .unwrap();

        // A reference to another node with no route to it fails in the registry.
        let remote = ActorRef::remote(
            test_actor_id("far-actor", "node-2"),
            "",
            "test",
            "node-2",
            registry.clone(),
            ActorVisibility::ActorVisibilityPublic,
        );
        let told = remote
            .tell(&ctx, create_test_message(b"fails".to_vec()))
            .await;
        assert!(
            matches!(told, Err(crate::ActorRefError::SendFailed(_))),
            "{told:?}"
        );
        // An ask names the caller's namespace in its reply address, so it needs a non-empty one.
        let ask_ctx = crate::RequestContext::new_without_auth("t1".to_string(), "test".to_string());
        let asked = remote
            .ask(
                &ask_ctx,
                create_test_message(b"unanswered".to_vec()),
                std::time::Duration::from_millis(1),
            )
            .await;
        assert!(
            matches!(asked, Err(crate::ActorRefError::SendFailed(_))),
            "{asked:?}"
        );
    });

    let scope = keys(&["tenant_id", "namespace"]);
    let with = |extra: &str| keys(&["tenant_id", "namespace", extra]);
    let expected = [
        ("plexspaces_actor_messages_routed_total", scope.clone()),
        ("plexspaces_actor_message_routing_duration_seconds", scope),
        ("plexspaces_actor_messages_failed_total", with("reason")),
        ("plexspaces_actor_ref_ask_total", with("outcome")),
        ("plexspaces_actor_ref_ask_errors_total", with("reason")),
        ("plexspaces_actor_registry_tell_total", with("outcome")),
    ];
    for (name, key_set) in expected {
        let found = series
            .get(name)
            .unwrap_or_else(|| panic!("{name} missing in {:?}", series.keys()));
        assert_eq!(found, &[key_set], "{name}");
    }
}
