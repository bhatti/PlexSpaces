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

//! Tests of the terminate() lifecycle hook.

use super::*;

#[tokio::test]
async fn test_terminate_called_on_graceful_shutdown() {
    let actor_impl = ComprehensiveLifecycleActor::new();
    let terminate_called = actor_impl.terminate_called.clone();
    let terminate_reason = actor_impl.terminate_reason.clone();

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

    actor.stop().await.expect("Actor should stop");

    assert!(
        terminate_called.load(Ordering::SeqCst),
        "terminate() should be called on stop"
    );
    assert_eq!(
        terminate_reason.lock().unwrap().as_ref(),
        Some(&ExitReason::Shutdown),
        "terminate() should be called with Shutdown reason"
    );

    let _ = handle.await;
}

#[tokio::test]
async fn test_terminate_called_only_once() {
    let actor_impl = ComprehensiveLifecycleActor::new();
    let terminate_call_count = actor_impl.terminate_call_count.clone();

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

    // Call stop() multiple times - terminate() should only be called once
    let _ = actor.stop().await;
    let _ = actor.stop().await;
    let _ = actor.stop().await;

    assert_eq!(
        terminate_call_count.load(Ordering::SeqCst),
        1,
        "terminate() should be called exactly once"
    );

    let _ = handle.await;
}

#[tokio::test]
async fn test_terminate_called_with_correct_reason() {
    let actor_impl = ComprehensiveLifecycleActor::new();
    let terminate_reason = actor_impl.terminate_reason.clone();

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

    actor.stop().await.expect("Actor should stop");

    let reason = terminate_reason.lock().unwrap().clone();
    assert_eq!(
        reason,
        Some(ExitReason::Shutdown),
        "terminate() should receive Shutdown reason"
    );

    let _ = handle.await;
}

#[tokio::test]
async fn test_terminate_called_before_state_terminated() {
    let actor_impl = ComprehensiveLifecycleActor::new();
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

    let handle = actor.start().await.expect("Actor should start");

    // Check state before stop
    let state_before = actor.state().await;
    assert_ne!(
        state_before,
        plexspaces_actor::ActorState::ActorStateTerminated,
        "State should not be Terminated before stop"
    );

    actor.stop().await.expect("Actor should stop");

    // terminate() should be called
    assert!(
        terminate_called.load(Ordering::SeqCst),
        "terminate() should be called"
    );

    let _ = handle.await;
}
