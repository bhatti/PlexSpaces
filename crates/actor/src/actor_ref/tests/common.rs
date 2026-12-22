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

//! Shared helpers for `ActorRef` tests.

use std::sync::Arc;

use async_trait::async_trait;
use plexspaces_channel::mailbox::{Mailbox, MailboxReceiver};
use plexspaces_proto::common::v1::Message;
use ulid::Ulid;

use crate::{ActorId, ActorRegistry, ActorStateHandle, RequestContextExt};

/// Helper to create a test message
pub(super) fn create_test_message(payload: Vec<u8>) -> Message {
    Message {
        id: Ulid::new().to_string(),
        payload,
        ..Default::default()
    }
}

pub(super) struct TestStateHandle;

#[async_trait]
impl ActorStateHandle for TestStateHandle {
    async fn actor_state(&self) -> plexspaces_proto::v1::actor::ActorState {
        plexspaces_proto::v1::actor::ActorState::ActorStateActive
    }

    async fn stop_actor(&self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        Ok(())
    }
}

/// Helper to create a test mailbox (returns sender + receiver)
pub(super) async fn create_test_mailbox() -> (Arc<Mailbox>, MailboxReceiver) {
    use plexspaces_channel::mailbox::mailbox_config_default;
    let (mailbox, receiver) = Mailbox::new(
        mailbox_config_default(),
        "test-actor@test-node".to_string(),
        String::new(),
        String::new(),
        None,
        None,
    )
    .await
    .expect("Failed to create mailbox");
    (Arc::new(mailbox), receiver)
}

/// Helper to create the node registry that routes a test reference's traffic
pub(super) async fn create_test_registry() -> Arc<ActorRegistry> {
    Arc::new(ActorRegistry::new(
        "test-node".to_string(),
        crate::in_memory_object_registry().await,
        Arc::new(crate::NoMetricScopes),
    ))
}

pub(super) fn test_actor_id(name: &str, node_id: &str) -> ActorId {
    ActorId::new(name, "worker", "test", node_id).expect("test actor id must be valid")
}

pub(super) fn test_actor_id_string(name: &str, node_id: &str) -> String {
    test_actor_id(name, node_id).to_string()
}

/// Minimal caller scope for `tell`/`ask` in unit tests (auth off; tenant/namespace empty).
pub(super) fn tell_test_ctx() -> crate::RequestContext {
    crate::RequestContext::new_without_auth(String::new(), String::new())
}
