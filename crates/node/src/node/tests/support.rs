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

//! Helpers shared by the node tests, and the imports they all start from.

pub(super) use crate::cluster::{ClusterConfig, ClusterManager};
pub(super) use crate::node::{Node, NodeError, NodeId};
pub(super) use crate::NodeBuilder;
pub(super) use plexspaces_actor::ActorId;
pub(super) use plexspaces_actor::ActorRef;
pub(super) use plexspaces_actor::ActorRegistrationParams;
pub(super) use plexspaces_actor::ExitReason;
pub(super) use plexspaces_actor::{
    ActorRegistry, ApplicationManager as ApplicationManagerTrait, RequestContext,
    RequestContextExt, ServiceLocator as ServiceLocatorTrait,
};
pub(super) use plexspaces_channel::mailbox::{mailbox_config_default, Mailbox};
pub(super) use plexspaces_proto::actor::v1::ActorVisibility;
pub(super) use plexspaces_proto::common::v1::Message;
pub(super) use plexspaces_test_utils::test_db::TestDb;
pub(super) use std::sync::Arc;
pub(super) use tokio::sync::RwLock;

/// Upper bound for a mailbox delivery that has already happened; only reached when it was lost.
pub(super) const MAILBOX_WAIT: tokio::time::Duration = tokio::time::Duration::from_secs(30);

pub(super) fn test_runtime_actor_id(name: &str, node_id: &str) -> ActorId {
    ActorId::new(name, "gen_server", "default", node_id).expect("test actor IDs must be valid")
}

/// Scope of the actors these tests register: they register through the system-operations
/// context, which has no tenant.
pub(super) fn empty_scope() -> RequestContext {
    RequestContext::new_without_auth(String::new(), String::new())
}

// Helper functions for tests (defined inline since we can't import from tests/ directory)
pub(super) async fn lookup_actor_ref_helper(
    node: &Node,
    actor_id: &ActorId,
) -> Result<Option<ActorRef>, NodeError> {
    use plexspaces_actor::ActorRegistry;
    use std::sync::Arc;

    // Get ActorRegistry
    let actor_registry: Arc<ActorRegistry> = node
        .service_locator()
        .actor_registry()
        .await
        .ok_or_else(|| NodeError::ConfigError("ActorRegistry not found".to_string()))?;

    // Check if actor exists
    if let Some(_actor_trait) = actor_registry.lookup_actor(&empty_scope(), actor_id).await {
        Ok(Some(ActorRef::remote(
            actor_id.clone(),
            "".to_string(),
            "".to_string(),
            node.id().as_str().to_string(),
            node.service_locator()
                .actor_registry()
                .await
                .expect("actor registry"),
            ActorVisibility::ActorVisibilityPublic,
        )))
    } else {
        if actor_id.node_id() != node.id().as_str() {
            Ok(Some(ActorRef::remote(
                actor_id.clone(),
                "".to_string(),
                "".to_string(),
                actor_id.node_id().to_string(),
                node.service_locator()
                    .actor_registry()
                    .await
                    .expect("actor registry"),
                ActorVisibility::ActorVisibilityPublic,
            )))
        } else {
            Ok(None)
        }
    }
}

// Alias for consistency with test files
pub(super) use lookup_actor_ref_helper as lookup_actor_ref;

// Helper to get ActorRegistry from service_locator
pub(super) async fn get_actor_registry(node: &Node) -> Arc<ActorRegistry> {
    // Ensure services are initialized
    node.initialize_services().await.unwrap();
    node.actor_registry().await.unwrap()
}

// Helper to register actor with MessageSender (replaces register_local)
// Test helper function - registering test actors
// This is test code, so node.service_locator().request_context_for_system_operations().await is acceptable for test operations
pub(super) async fn register_actor_for_test(
    node: &Node,
    actor_id: &ActorId,
    mailbox: Arc<Mailbox>,
) {
    let wrapper = Arc::new(ActorRef::local(
        actor_id.clone(),
        "".to_string(),
        "".to_string(),
        mailbox,
        node.service_locator()
            .actor_registry()
            .await
            .expect("actor registry"),
        ActorVisibility::ActorVisibilityPublic,
    ));
    let actor_registry = get_actor_registry(node).await;
    let internal_ctx = node
        .service_locator()
        .request_context_for_system_operations()
        .await;
    actor_registry
        .register_actor(
            &internal_ctx,
            ActorRegistrationParams {
                actor_id: actor_id.clone(),
                sender: wrapper,
                actor_type: actor_id.actor_type().to_string(),
                config: None,
                instance: None,
                behavior_kind: None,
            },
        )
        .await
        .unwrap();
}
