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

//! Tests of `ActorRef` construction, identity and scope.

use std::sync::Arc;

use plexspaces_channel::mailbox::{Mailbox, MailboxConfig};
use plexspaces_proto::actor::v1::ActorVisibility;

use super::common::{
    create_test_mailbox, create_test_message, create_test_registry, tell_test_ctx, test_actor_id,
    TestStateHandle,
};
use crate::actor_ref::ActorRef;
use crate::{MessageSender, RequestContextExt};

/// A reference holds a thin weak registry pointer and one shared metadata allocation (not a
/// fat `Arc<dyn ServiceLocator>` and three separately locked cells).
#[test]
fn test_actor_ref_size() {
    assert!(
        std::mem::size_of::<ActorRef>() <= 240,
        "ActorRef grew to {}",
        std::mem::size_of::<ActorRef>()
    );
}

/// TEST 1: Can create a local ActorRef
#[tokio::test]
async fn test_create_local_actor_ref() {
    let (mailbox, _receiver) = create_test_mailbox().await;
    let registry = create_test_registry().await;
    let actor_ref = ActorRef::local(
        test_actor_id("test-actor", "test-node"),
        "",
        "test",
        mailbox,
        registry.clone(),
        ActorVisibility::ActorVisibilityPublic,
    );

    assert_eq!(actor_ref.id(), &test_actor_id("test-actor", "test-node"));
    assert!(actor_ref.is_local());
    assert!(!actor_ref.is_remote());
    assert!(Arc::ptr_eq(
        &actor_ref.routing_registry().unwrap(),
        &registry
    ));
}

/// TEST 2: Can create a remote ActorRef
#[tokio::test]
async fn test_create_remote_actor_ref() {
    let registry = create_test_registry().await;
    let actor_ref = ActorRef::remote(
        test_actor_id("remote-actor", "node1"),
        "",
        "test",
        "node1",
        registry,
        ActorVisibility::ActorVisibilityPublic,
    );

    assert_eq!(actor_ref.id(), &test_actor_id("remote-actor", "node1"));
    assert!(!actor_ref.is_local());
    assert!(actor_ref.is_remote());
}

#[tokio::test]
async fn test_actor_ref_exposes_scope_and_local_state_handle_via_message_sender() {
    let (mailbox_inner, _receiver) = Mailbox::new(
        MailboxConfig::default(),
        "test-actor".to_string(),
        String::new(),
        String::new(),
        None,
        None,
    )
    .await
    .unwrap();
    let mailbox = Arc::new(mailbox_inner);
    let registry = create_test_registry().await;
    let actor_ref = ActorRef::local(
        test_actor_id("test-actor", "test-node"),
        "tenant-a",
        "ns-a",
        mailbox,
        registry,
        ActorVisibility::ActorVisibilityPublic,
    );
    actor_ref.set_actor_type(Some("counter".to_string())).await;
    actor_ref
        .set_local_state_handle(Some(Arc::new(TestStateHandle)))
        .await;

    let sender: Arc<dyn MessageSender> = Arc::new(actor_ref);
    assert_eq!(sender.tenant_id(), Some("tenant-a"));
    assert_eq!(sender.namespace(), Some("ns-a"));
    assert_eq!(sender.actor_type(), Some("counter".to_string()));
    let handle = sender
        .local_state_handle()
        .expect("local handle should exist");
    assert_eq!(
        handle.actor_state().await,
        plexspaces_proto::v1::actor::ActorState::ActorStateActive
    );
}

#[tokio::test]
async fn test_remote_actor_ref_does_not_expose_local_state_handle() {
    let registry = create_test_registry().await;
    let actor_ref = ActorRef::remote(
        test_actor_id("test-actor", "test-node-2"),
        "tenant-a",
        "ns-a",
        "test-node-2",
        registry,
        ActorVisibility::ActorVisibilityPublic,
    );
    let sender: Arc<dyn MessageSender> = Arc::new(actor_ref);
    assert_eq!(sender.tenant_id(), Some("tenant-a"));
    assert_eq!(sender.namespace(), Some("ns-a"));
    assert!(sender.local_state_handle().is_none());
}

/// A local reference reports the messages queued in its mailbox; a remote one has none to read.
#[tokio::test]
async fn test_queue_depth_counts_queued_messages_and_is_none_for_a_remote_ref() {
    let (mailbox, mut receiver) = create_test_mailbox().await;
    let registry = create_test_registry().await;
    let local = ActorRef::local(
        test_actor_id("depth-actor", "test-node"),
        "",
        "test",
        mailbox,
        registry.clone(),
        ActorVisibility::ActorVisibilityPublic,
    );
    assert_eq!(local.queue_depth(), Some(0));

    let ctx = tell_test_ctx();
    local
        .tell(&ctx, create_test_message(b"a".to_vec()))
        .await
        .unwrap();
    local
        .tell(&ctx, create_test_message(b"b".to_vec()))
        .await
        .unwrap();
    let sender: Arc<dyn MessageSender> = Arc::new(local);
    assert_eq!(sender.queue_depth(), Some(2));

    receiver.dequeue().await.expect("a queued message");
    assert_eq!(sender.queue_depth(), Some(1));

    let remote = ActorRef::remote(
        test_actor_id("depth-remote", "node-2"),
        "",
        "test",
        "node-2",
        registry,
        ActorVisibility::ActorVisibilityPublic,
    );
    assert_eq!(remote.queue_depth(), None);
}

// Helper struct for testing - need to make it accessible
/// Helper to create test ActorContext
/// TEST 4: ActorRef is cloneable
#[tokio::test]
async fn test_actor_ref_is_cloneable() {
    let (mailbox, mut receiver) = create_test_mailbox().await;
    let registry = create_test_registry().await;
    let actor_ref1 = ActorRef::local(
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
        let sender: Arc<dyn crate::MessageSender> = Arc::new(actor_ref1.clone());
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

    // Clone it
    let actor_ref2 = actor_ref1.clone();

    // Both can send messages
    let msg1 = create_test_message(b"from ref1".to_vec());
    let msg2 = create_test_message(b"from ref2".to_vec());

    // tell_impl adds "req-" prefix to IDs that don't already have it
    let msg1_id = format!("req-{}", msg1.id);
    let msg2_id = format!("req-{}", msg2.id);

    let ctx = tell_test_ctx();
    actor_ref1.tell(&ctx, msg1).await.unwrap();
    actor_ref2.tell(&ctx, msg2).await.unwrap();

    // Both messages received
    let received1 = receiver.dequeue().await.unwrap();
    let received2 = receiver.dequeue().await.unwrap();

    assert_eq!(received1.id, msg1_id);
    assert_eq!(received2.id, msg2_id);
}

/// TEST 7: ActorRef equality based on ID and location
#[tokio::test]
async fn test_actor_ref_equality() {
    let (mailbox1, _receiver1) = create_test_mailbox().await;
    let (mailbox2, _receiver2) = create_test_mailbox().await;
    let registry = create_test_registry().await;

    let ref1 = ActorRef::local(
        test_actor_id("actor-1", "test-node"),
        "",
        "test",
        mailbox1.clone(),
        registry.clone(),
        ActorVisibility::ActorVisibilityPublic,
    );
    let ref2 = ActorRef::local(
        test_actor_id("actor-1", "test-node"),
        "",
        "test",
        mailbox1.clone(),
        registry.clone(),
        ActorVisibility::ActorVisibilityPublic,
    );
    let ref3 = ActorRef::local(
        test_actor_id("actor-2", "test-node"),
        "",
        "test",
        mailbox2,
        registry.clone(),
        ActorVisibility::ActorVisibilityPublic,
    );

    assert_eq!(ref1, ref2); // Same ID and location
    assert_ne!(ref1, ref3); // Different ID
}

/// References to the same actor id in different tenants (or namespaces) are different actors.
#[tokio::test]
async fn test_equality_includes_tenant_and_namespace() {
    let (mailbox, _receiver) = create_test_mailbox().await;
    let registry = create_test_registry().await;
    let make = |tenant: &str, namespace: &str| {
        ActorRef::local(
            test_actor_id("actor-1", "test-node"),
            tenant,
            namespace,
            mailbox.clone(),
            registry.clone(),
            ActorVisibility::ActorVisibilityPublic,
        )
    };

    assert_eq!(make("t1", "test"), make("t1", "test"));
    assert_ne!(make("t1", "test"), make("t2", "test"), "other tenant");
    assert_ne!(make("t1", "test"), make("t1", "other"), "other namespace");
}

/// TEST 8: Debug formatting
#[tokio::test]
async fn test_debug_formatting() {
    let (mailbox, _receiver) = create_test_mailbox().await;
    let registry = create_test_registry().await;
    let actor_ref = ActorRef::local(
        test_actor_id("test-actor", "test-node"),
        "",
        "test",
        mailbox,
        registry,
        ActorVisibility::ActorVisibilityPublic,
    );

    let debug_str = format!("{:?}", actor_ref);
    assert!(debug_str.contains("test-actor//worker::test@test-node"));
    assert!(debug_str.contains("Local"));
}

/// TEST 18: structured ActorId exposes routing identity fields
#[test]
fn test_actor_id_fields_for_routing() {
    let actor_id =
        crate::ActorId::new("complex-actor-name", "worker", "default", "node-123").unwrap();
    assert_eq!(actor_id.name(), "complex-actor-name");
    assert_eq!(actor_id.node_id(), "node-123");
}

/// The registry owns its senders (including references), so a reference that held it strongly
/// would keep it alive forever.
#[tokio::test]
async fn a_reference_does_not_keep_the_registry_alive() {
    let registry = create_test_registry().await;
    let weak = Arc::downgrade(&registry);
    let actor_ref = ActorRef::routed(
        test_actor_id("lazy", "test-node"),
        "t",
        "test",
        registry.clone(),
        ActorVisibility::ActorVisibilityPublic,
    );

    drop(registry);

    assert!(weak.upgrade().is_none(), "the registry must be freed");
    let Err(error) = actor_ref.routing_registry() else {
        panic!("the registry is gone, routing must fail");
    };
    assert!(
        matches!(&error, crate::ActorRefError::SendFailed(text)
            if *text == format!("the actor registry of '{}' no longer exists", actor_ref.id())),
        "{error:?}"
    );
}

#[tokio::test]
async fn sending_through_a_dropped_registry_fails_cleanly() {
    let registry = create_test_registry().await;
    let actor_ref = ActorRef::routed(
        test_actor_id("lazy", "test-node"),
        "t",
        "test",
        registry.clone(),
        ActorVisibility::ActorVisibilityPublic,
    );
    drop(registry);

    let ctx = crate::RequestContext::new_without_auth("t".to_string(), "test".to_string());
    let error = actor_ref
        .tell(&ctx, create_test_message(b"x".to_vec()))
        .await
        .unwrap_err();

    assert!(
        matches!(&error, crate::ActorRefError::SendFailed(text)
            if *text == format!("the actor registry of '{}' no longer exists", actor_ref.id())),
        "{error:?}"
    );
}

#[tokio::test]
async fn clones_share_the_registration_metadata() {
    let (mailbox, _receiver) = create_test_mailbox().await;
    let original = ActorRef::local(
        test_actor_id("shared", "test-node"),
        "t",
        "test",
        mailbox,
        create_test_registry().await,
        ActorVisibility::ActorVisibilityPublic,
    );
    let clone = original.clone();

    clone.set_actor_type(Some("counter".to_string())).await;
    clone
        .set_behavior_kind(Some("gen_server".to_string()))
        .await;

    assert_eq!(original.actor_type().await.as_deref(), Some("counter"));
    assert_eq!(
        original.behavior_kind().await.as_deref(),
        Some("gen_server")
    );
}
