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

//! Role requirement of an actor (`rbac` facet) as the registry enforces it on delivery.

use std::sync::Arc;

use plexspaces_proto::common::v1::Message;

use super::{ActorRegistrationParams, ActorRegistry, ActorRegistryError};
use crate::recording_sender::RecordingSender;
use crate::{ActorId, RequestContext, RequestContextExt};

const TENANT: &str = "t1";
const NODE: &str = "test-node";

/// The caller a gRPC or HTTP request gives the registry: auth on, `roles` from the verified token.
fn user(roles: &[&str], admin: bool) -> RequestContext {
    let mut ctx = RequestContext::new_without_auth(TENANT.to_string(), "ns".to_string());
    ctx.auth_enabled = true;
    ctx.user_id = "u1".to_string();
    ctx.admin = admin;
    ctx.allowed_namespaces = vec!["ns".to_string()];
    ctx.roles = roles.iter().map(|r| r.to_string()).collect();
    ctx
}

async fn registry_with_guarded_actor() -> (ActorRegistry, ActorId, tokio::sync::mpsc::UnboundedReceiver<Message>) {
    let registry = ActorRegistry::new(
        NODE.to_string(),
        crate::in_memory_object_registry().await,
        Arc::new(crate::NoMetricScopes),
    );
    let id = ActorId::new("a", "worker", "ns", NODE).unwrap();
    let (sender, deliveries) = RecordingSender::new(TENANT);
    let scope = RequestContext::new_without_auth(TENANT.to_string(), "ns".to_string());
    registry
        .register_actor_requiring(
            &scope,
            ActorRegistrationParams {
                actor_id: id.clone(),
                sender,
                actor_type: "worker".to_string(),
                config: None,
                instance: None,
                behavior_kind: None,
            },
            Some(Arc::from(vec!["operator".to_string()])),
        )
        .await
        .unwrap();
    (registry, id, deliveries)
}

fn message(to: &ActorId) -> Message {
    Message {
        receiver_id: to.to_string(),
        message_type: "call".into(),
        ..Default::default()
    }
}

#[tokio::test]
async fn only_a_user_holding_a_required_role_reaches_the_actor() {
    let (registry, id, mut deliveries) = registry_with_guarded_actor().await;

    let by_role = registry.tell(&user(&["operator"], false), &id, message(&id)).await;
    assert!(by_role.is_ok(), "{by_role:?}");
    assert!(deliveries.recv().await.is_some());

    for caller in [user(&[], false), user(&["viewer"], false), user(&[], true)] {
        let refused = registry.tell(&caller, &id, message(&id)).await;
        assert!(
            matches!(refused, Err(ActorRegistryError::VisibilityDenied(_))),
            "{refused:?}"
        );
    }
    assert!(deliveries.try_recv().is_err(), "a refused message was delivered");
}

#[tokio::test]
async fn guest_code_and_a_peer_nodes_actor_hop_are_not_subject_to_the_roles() {
    let (registry, id, mut deliveries) = registry_with_guarded_actor().await;
    // Both run with authentication on and no verified user, so they carry no roles.
    let guest = RequestContext::deployed_code(TENANT.to_string(), "ns".to_string(), &[]);
    let mut peer_hop = RequestContext::new_without_auth(TENANT.to_string(), "ns".to_string());
    peer_hop.auth_enabled = true;
    peer_hop.allowed_namespaces = vec!["*".to_string()];
    for caller in [guest, peer_hop] {
        registry.tell(&caller, &id, message(&id)).await.unwrap();
        assert!(deliveries.recv().await.is_some());
    }
}

#[tokio::test]
async fn re_registering_an_actor_replaces_its_roles() {
    let (registry, id, _deliveries) = registry_with_guarded_actor().await;
    let scope = RequestContext::new_without_auth(TENANT.to_string(), "ns".to_string());
    let (sender, mut deliveries) = RecordingSender::new(TENANT);
    registry
        .register_actor(
            &scope,
            ActorRegistrationParams {
                actor_id: id.clone(),
                sender,
                actor_type: "worker".to_string(),
                config: None,
                instance: None,
                behavior_kind: None,
            },
        )
        .await
        .unwrap();
    registry.tell(&user(&[], false), &id, message(&id)).await.unwrap();
    assert!(deliveries.recv().await.is_some());
}

#[tokio::test]
async fn framework_internal_and_actor_sends_are_not_subject_to_the_roles() {
    let (registry, id, mut deliveries) = registry_with_guarded_actor().await;
    // An actor sends with its own context, which carries no verified user.
    let actor_ctx = RequestContext::new_without_auth(TENANT.to_string(), "ns".to_string());
    let mut internal = RequestContext::new_without_auth(TENANT.to_string(), "ns".to_string());
    internal.auth_enabled = true;
    internal.internal = true;
    for caller in [actor_ctx, internal] {
        registry.tell(&caller, &id, message(&id)).await.unwrap();
        assert!(deliveries.recv().await.is_some());
    }
}

#[tokio::test]
async fn an_actor_that_left_the_inventory_no_longer_requires_roles() {
    let (registry, id, _deliveries) = registry_with_guarded_actor().await;
    let scope = RequestContext::new_without_auth(TENANT.to_string(), "ns".to_string());
    registry.unregister_with_cleanup(&scope, &id).await.unwrap();
    assert!(registry.actor_roles.read().unwrap().is_empty());
}

#[tokio::test]
async fn stopping_linking_and_monitoring_need_the_roles_too() {
    let (registry, id, _deliveries) = registry_with_guarded_actor().await;
    let denied = registry.authorize_control(&user(&["viewer"], false), &id).await;
    assert!(matches!(denied, Err(ActorRegistryError::VisibilityDenied(_))), "{denied:?}");
    registry.authorize_control(&user(&["operator"], false), &id).await.unwrap();
    // A remote actor is checked by its own node, from the roles the hop forwards.
    let remote = ActorId::new("r", "worker", "ns", "other-node").unwrap();
    registry.authorize_control(&user(&[], false), &remote).await.unwrap();
    // The refusal reaches the public link and monitor calls.
    let other = ActorId::new("b", "worker", "ns", NODE).unwrap();
    let linked = registry.link(&user(&["viewer"], false), &id, &other).await;
    assert!(matches!(linked, Err(ActorRegistryError::VisibilityDenied(_))), "{linked:?}");
    let monitored = registry.monitor(&user(&["viewer"], false), &id, &other).await;
    assert!(matches!(monitored, Err(ActorRegistryError::VisibilityDenied(_))), "{monitored:?}");
}
