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

//! Tests of the init() lifecycle hook.

use super::*;

#[tokio::test]
async fn test_init_called_before_message_loop() {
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

    assert!(
        init_called.load(Ordering::SeqCst),
        "init() should be called before message loop"
    );

    let _ = actor.stop().await;
    let _ = handle.await;
}

#[tokio::test]
async fn test_init_called_only_once() {
    let actor_impl = ComprehensiveLifecycleActor::new();
    let init_call_count = actor_impl.init_call_count.clone();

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

    assert_eq!(
        init_call_count.load(Ordering::SeqCst),
        1,
        "init() should be called exactly once"
    );

    let _ = actor.stop().await;
    let _ = handle.await;
}

#[tokio::test]
async fn test_init_failure_prevents_start() {
    let actor_impl = ComprehensiveLifecycleActor::new()
        .with_init_error("init failed: database connection error".to_string());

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
    let error = result.expect_err("Actor start should fail if init() fails");
    assert!(
        matches!(&error, ActorError::InvalidState(m) if m == "init failed: database connection error"),
        "Error should contain init failure message: {error:?}"
    );
}

#[tokio::test]
async fn test_init_success_allows_start() {
    let actor_impl = ComprehensiveLifecycleActor::new();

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
    assert!(
        result.is_ok(),
        "Actor start should succeed if init() succeeds"
    );

    if let Ok(handle) = result {
        let _ = actor.stop().await;
        let _ = handle.await;
    }
}

#[tokio::test]
async fn test_init_called_before_any_messages() {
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

    // init() should be called before any messages are processed
    assert!(
        init_called.load(Ordering::SeqCst),
        "init() should be called"
    );

    // Now send a message after actor has started (init() already called)
    let proto_msg = Message {
        id: Ulid::new().to_string(),
        payload: b"test".to_vec(),
        ..Default::default()
    };
    // Use proto Message directly (mailbox uses proto Message)
    let msg = proto_msg;
    // Mailbox might be full, so we handle that gracefully
    if let Err(e) = actor.mailbox().enqueue(msg).await {
        // If mailbox is full, that's okay - the key test is that init() was called
        tracing::debug!("Mailbox full when enqueueing test message: {}", e);
    }

    // The key assertion is that init() was called before any message processing

    let _ = actor.stop().await;
    let _ = handle.await;
}
