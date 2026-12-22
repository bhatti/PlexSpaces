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

//! Tests of lifecycle edge cases.

use super::*;

#[tokio::test]
async fn test_init_called_even_if_actor_stopped_immediately() {
    let actor_impl = ComprehensiveLifecycleActor::new();
    let init_called = actor_impl.init_called.clone();

    let mailbox_pair = Mailbox::new(
        MailboxConfig::default(),
        format!("mailbox-{}", Ulid::new()),
        String::new(),
        String::new(),
        None,
        None,
    )
    .await
    .unwrap();
    let mut actor = actor_with_default_service_locator(
        "test-actor".to_string(),
        Box::new(actor_impl),
        mailbox_pair,
        "tenant".to_string(),
        "namespace".to_string(),
    )
    .await;

    let handle = actor.start().await.expect("Actor should start");
    // Stop immediately
    let _ = actor.stop().await;

    // init() should still be called
    assert!(
        init_called.load(Ordering::SeqCst),
        "init() should be called even if actor stopped immediately"
    );

    let _ = handle.await;
}

#[tokio::test]
async fn test_terminate_not_called_if_init_fails() {
    let actor_impl = ComprehensiveLifecycleActor::new().with_init_error("init failed".to_string());
    let terminate_called = actor_impl.terminate_called.clone();

    let mailbox_pair = Mailbox::new(
        MailboxConfig::default(),
        format!("mailbox-{}", Ulid::new()),
        String::new(),
        String::new(),
        None,
        None,
    )
    .await
    .unwrap();
    let mut actor = actor_with_default_service_locator(
        "test-actor".to_string(),
        Box::new(actor_impl),
        mailbox_pair,
        "tenant".to_string(),
        "namespace".to_string(),
    )
    .await;

    let result = actor.start().await;
    let error = result.expect_err("Actor start should fail");
    assert!(
        matches!(&error, ActorError::InvalidState(m) if m == "init failed"),
        "{error:?}"
    );

    // terminate() should NOT be called if init() fails
    assert!(
        !terminate_called.load(Ordering::SeqCst),
        "terminate() should not be called if init() fails"
    );
}

#[tokio::test]
async fn test_multiple_exit_messages_handled_correctly() {
    // Note: Since we can't modify context.trap_exit directly (it's private),
    // we test handle_exit() directly by calling it multiple times

    let service_locator =
        plexspaces_node::create_default_service_locator(Some("test-node".to_string()), None).await.expect("default service locator");
    let mut ctx = ActorContext::new(
        "node-1".to_string(),
        "tenant".to_string(),
        "namespace".to_string(),
        service_locator,
        None,
    );
    ctx.trap_exit = true;
    let ctx = Arc::new(ctx);

    // Use the same actor_impl that's in the actor, but we can't access it directly
    // So we test handle_exit() directly on a new instance with the same configuration
    let mut actor_impl_test =
        ComprehensiveLifecycleActor::new().with_handle_exit_action(ExitAction::ExitActionHandle);
    let handle_exit_call_count_test = actor_impl_test.handle_exit_call_count.clone();

    // Call handle_exit() multiple times
    for i in 0..5 {
        let from = linked_actor_id(&format!("linked-actor-{}", i));
        let reason = ExitReason::Error(format!("crashed-{}", i));
        let _ = actor_impl_test.handle_exit(&ctx, &from, &reason).await;
    }

    // handle_exit() should be called for each call
    assert_eq!(
        handle_exit_call_count_test.load(Ordering::SeqCst),
        5,
        "handle_exit() should be called for each EXIT"
    );
}

#[tokio::test]
async fn test_exit_message_with_linked_reason() {
    // Test handle_exit() with Linked reason directly (no need to create actor)

    let service_locator =
        plexspaces_node::create_default_service_locator(Some("test-node".to_string()), None).await.expect("default service locator");
    let mut ctx = ActorContext::new(
        "node-1".to_string(),
        "tenant".to_string(),
        "namespace".to_string(),
        service_locator,
        None,
    );
    ctx.trap_exit = true;
    let ctx = Arc::new(ctx);

    let mut actor_impl_test = ComprehensiveLifecycleActor::new();
    let handle_exit_reason_test = actor_impl_test.handle_exit_reason.clone();
    let linked_reason = ExitReason::Error("nested error".to_string());
    let exit_reason = ExitReason::Linked {
        actor_id: linked_actor_id("linked-actor").to_string(),
        reason: Box::new(linked_reason.clone()),
    };
    let from = linked_actor_id("linked-actor");

    let _ = actor_impl_test.handle_exit(&ctx, &from, &exit_reason).await;

    // Check that handle_exit received the Linked reason
    let received_reason = handle_exit_reason_test.lock().unwrap().clone();
    assert_eq!(
        received_reason,
        Some(exit_reason),
        "handle_exit() should receive Linked reason"
    );
}
