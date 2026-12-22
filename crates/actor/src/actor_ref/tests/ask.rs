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

//! Tests of `ask`.

use std::time::Duration;

use plexspaces_proto::actor::v1::ActorVisibility;

use super::common::{
    create_test_mailbox, create_test_message, create_test_registry, test_actor_id,
};
use crate::actor_ref::ActorRef;
use crate::{ActorRefError, RequestContextExt};

/// Caller scope of an ask. Unlike a tell, an ask names the caller's namespace in its temporary
/// reply address, so the namespace must be non-empty; the tenant is the one the actors register in.
fn ask_test_ctx() -> crate::RequestContext {
    crate::RequestContext::new_without_auth("t1".to_string(), "test".to_string())
}

/// TEST 14: ask() - local actor using unified API
#[tokio::test]
async fn test_ask_local() {
    let (mailbox, mut receiver) = create_test_mailbox().await;
    let registry = create_test_registry().await;
    // Paused after the SQLite-backed registry is built (its pool needs the real clock): the
    // 100 ms timeout below elapses virtually.
    tokio::time::pause();
    let actor_ref = ActorRef::local(
        test_actor_id("test-actor", "node1"),
        "t1".to_string(),
        "test".to_string(),
        mailbox,
        registry.clone(),
        ActorVisibility::ActorVisibilityPublic,
    );

    // Registered, so the registry delivers into the mailbox; nobody replies.
    register(&registry, &actor_ref).await;
    let request = create_test_message(b"request".to_vec());
    let ctx = ask_test_ctx();
    let result = actor_ref
        .ask(&ctx, request, Duration::from_millis(100))
        .await;

    assert!(matches!(result, Err(ActorRefError::Timeout)), "{result:?}");
    // The request did reach the mailbox before the timeout.
    let delivered = receiver.dequeue().await.unwrap();
    assert_eq!(delivered.payload, b"request");
}

/// Registers `actor_ref` (its own sender) in `registry` so asks to it are delivered locally.
async fn register(registry: &std::sync::Arc<crate::ActorRegistry>, actor_ref: &ActorRef) {
    let ctx = ask_test_ctx().with_admin(true);
    let sender: std::sync::Arc<dyn crate::MessageSender> = std::sync::Arc::new(actor_ref.clone());
    registry
        .register_actor(
            &ctx,
            crate::ActorRegistrationParams {
                actor_id: actor_ref.id().clone(),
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

/// A grant refusal of an ask is counted under the closed reason `namespace_not_allowed`.
#[test]
fn an_ask_outside_the_grant_is_counted_with_the_namespace_not_allowed_reason() {
    use crate::test_metrics::{counter_sum, counter_totals_async};
    use crate::{ActorRefError, RequestContext, RequestContextExt};

    let totals = counter_totals_async(async {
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
        let result = actor_ref
            .ask(
                &guest,
                create_test_message(b"q".to_vec()),
                Duration::from_secs(1),
            )
            .await;
        assert!(
            matches!(result, Err(ActorRefError::NamespaceNotAllowed)),
            "{result:?}"
        );
    });
    assert_eq!(
        counter_sum(
            &totals,
            "plexspaces_actor_ref_ask_errors_total",
            "reason",
            "namespace_not_allowed"
        ),
        1
    );
}

/// TEST 15: ask() - remote actor using unified API
/// Note: Full remote ask() testing is done in integration tests
#[tokio::test]
async fn test_ask_remote() {
    let registry = create_test_registry().await;
    let actor_ref = ActorRef::remote(
        test_actor_id("target-actor", "node2"),
        "test".to_string(), // tenant_id
        "test".to_string(), // namespace
        "node2".to_string(),
        // A reference does not keep the registry alive, so the test does.
        registry.clone(),
        ActorVisibility::ActorVisibilityPublic,
    );

    let request = create_test_message(b"remote request".to_vec());
    let ctx = ask_test_ctx();
    let result = actor_ref.ask(&ctx, request, Duration::from_secs(1)).await;
    // No ActorService is wired to the registry, so the remote hop cannot be made: the caller
    // sees the one fixed text, never the transport detail.
    match result {
        Err(ActorRefError::SendFailed(text)) => {
            assert_eq!(text, "Send failed: remote node is unavailable")
        }
        other => panic!("expected the fixed remote-hop failure, got {other:?}"),
    }
}

/// An ask whose receiver is not a canonical actor id is refused before any routing.
#[tokio::test]
async fn an_ask_to_a_malformed_receiver_is_refused_with_the_id_named() {
    let registry = create_test_registry().await;
    let actor_ref = ActorRef::remote(
        test_actor_id("target-actor", "node2"),
        "test".to_string(),
        "test".to_string(),
        "node2".to_string(),
        registry.clone(),
        ActorVisibility::ActorVisibilityPublic,
    );
    let mut request = create_test_message(b"q".to_vec());
    request.receiver_id = "not-canonical".to_string();
    let result = actor_ref
        .ask(&ask_test_ctx(), request, Duration::from_secs(1))
        .await;
    match result {
        Err(ActorRefError::SendFailed(text)) => {
            assert!(
                text.starts_with("Invalid canonical ActorId 'not-canonical': "),
                "{text}"
            )
        }
        other => panic!("expected SendFailed, got {other:?}"),
    }
}

/// An actor asking itself could never be answered, so the ask is refused with a fixed reason.
#[tokio::test]
async fn an_actor_asking_itself_is_refused() {
    let (mailbox, _receiver) = create_test_mailbox().await;
    let registry = create_test_registry().await;
    let id = test_actor_id("self-asker", "node1");
    let actor_ref = ActorRef::local(
        id.clone(),
        "",
        "test",
        mailbox,
        registry.clone(),
        ActorVisibility::ActorVisibilityPublic,
    );
    let mut request = create_test_message(b"q".to_vec());
    request.sender_id = id.to_string();
    let message_id = request.id.clone();
    let result = actor_ref
        .ask(&ask_test_ctx(), request, Duration::from_secs(1))
        .await;
    match result {
        Err(ActorRefError::SendFailed(text)) => assert_eq!(
            text,
            // `ask` stamps the request id (`req-` prefix) before it checks the addressing.
            format!(
                "Self-ask detected: actor {id} cannot ask itself (message_id=req-{message_id})"
            )
        ),
        other => panic!("expected SendFailed, got {other:?}"),
    }
}

/// TEST 17: ask() with context - actor terminated
/// Note: With Mailbox abstraction, we can't easily simulate termination by dropping receiver
/// This test verifies timeout behavior instead
#[test]
fn an_unanswered_ask_times_out_and_is_counted_with_the_timeout_reason() {
    use crate::test_metrics::{counter_sum, counter_totals_async};

    let totals = counter_totals_async(async {
        let (mailbox, _receiver) = create_test_mailbox().await;
        let registry = create_test_registry().await;
        // Paused after the SQLite-backed registry is built (its pool needs the real clock).
        tokio::time::pause();
        let actor_ref = ActorRef::local(
            test_actor_id("target-actor", "node1"),
            "t1",
            "test",
            mailbox,
            registry.clone(),
            ActorVisibility::ActorVisibilityPublic,
        );
        register(&registry, &actor_ref).await;
        // The 10 ms timeout elapses on the paused clock.
        let result = actor_ref
            .ask(
                &ask_test_ctx(),
                create_test_message(b"request".to_vec()),
                Duration::from_millis(10),
            )
            .await;
        assert!(matches!(result, Err(ActorRefError::Timeout)), "{result:?}");
    });
    assert_eq!(
        counter_sum(
            &totals,
            "plexspaces_actor_ref_ask_errors_total",
            "reason",
            "timeout"
        ),
        1
    );
}

/// TEST 20: ask() with context - node_id comparison (local vs remote)
#[tokio::test]
async fn test_ask_node_id_comparison() {
    // Test local (same node) - already tested in test_ask_with_context_local
    // Test remote (different node) - already tested in test_ask_with_context_remote
    // This test verifies the node_id comparison logic works correctly
    let actor1 = crate::ActorId::new("actor", "worker", "default", "node1").unwrap();
    let actor2 = crate::ActorId::new("actor", "worker", "default", "node2").unwrap();

    assert_eq!(actor1.name(), actor2.name());
    assert_ne!(actor1.node_id(), actor2.node_id());

    // Verify node_id comparison logic via actor_id
    assert_ne!(actor1.node_id(), actor2.node_id());
}
