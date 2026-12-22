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

//! `become` / `unbecome` tests.

use super::common::*;

#[tokio::test]
async fn test_become_changes_behavior() {
    let behavior1 = Box::new(MockBehavior::new());
    let mailbox_pair = Mailbox::new(
        MailboxConfig::default(),
        "test-actor".to_string(),
        String::new(),
        String::new(),
        None,
        None,
    )
    .await
    .unwrap();

    let actor = ActorInstance::new(
        runtime_actor_id("test-actor"),
        behavior1,
        mailbox_pair,
        crate::ActorContext::new(
            "unassigned".to_string(),
            "test-tenant".to_string(),
            "test-namespace".to_string(),
            std::sync::Arc::new(crate::TestServiceLocatorStub::new()),
            None,
        ),
    );

    // Change behavior (using raw identifier since "become" is reserved)
    let behavior2 = Box::new(MockBehavior::new());
    let result = actor.r#become(behavior2).await;
    assert!(result.is_ok());
}

#[tokio::test]
async fn test_unbecome_restores_previous_behavior() {
    let behavior1 = Box::new(MockBehavior::new());
    let mailbox_pair = Mailbox::new(
        MailboxConfig::default(),
        "test-actor".to_string(),
        String::new(),
        String::new(),
        None,
        None,
    )
    .await
    .unwrap();

    let actor = ActorInstance::new(
        runtime_actor_id("test-actor"),
        behavior1,
        mailbox_pair,
        crate::ActorContext::new(
            "unassigned".to_string(),
            "test-tenant".to_string(),
            "test-namespace".to_string(),
            std::sync::Arc::new(crate::TestServiceLocatorStub::new()),
            None,
        ),
    );

    // Change behavior (using raw identifier since "become" is reserved)
    let behavior2 = Box::new(MockBehavior::new());
    actor.r#become(behavior2).await.unwrap();

    // Restore previous behavior
    let result = actor.unbecome().await;
    assert!(result.is_ok());
}

#[tokio::test]
async fn test_unbecome_error_when_no_previous_behavior() {
    let behavior = Box::new(MockBehavior::new());
    let mailbox_pair = Mailbox::new(
        MailboxConfig::default(),
        "test-actor@test-node".to_string(),
        String::new(),
        String::new(),
        None,
        None,
    )
    .await
    .unwrap();

    let actor = ActorInstance::new(
        runtime_actor_id("test-actor"),
        behavior,
        mailbox_pair,
        crate::ActorContext::new(
            "unassigned".to_string(),
            String::new(),
            "test-namespace".to_string(),
            std::sync::Arc::new(crate::TestServiceLocatorStub::new()),
            None,
        ),
    );

    // Try to unbecome without become (should fail)
    let result = actor.unbecome().await;
    assert!(matches!(
        result.unwrap_err(),
        ActorError::NoBehaviorToRestore
    ));
}
