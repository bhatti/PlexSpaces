// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.

//! `roles = [..]` on an actor annotation is the `rbac` facet: the node refuses a verified user
//! who holds none of the roles.

use std::sync::Arc;
use std::time::Duration;

use plexspaces_actor::{ActorRegistryError, RequestContext, RequestContextExt};
use plexspaces_node::NodeBuilder;
use plexspaces_sdk::{
    call_message, gen_server_actor, json, plexspaces_handlers, spawn, spawn_with_facets,
    ActorContext, BehaviorError, DeclaredFacets, Message, Value,
};

#[gen_server_actor(roles = ["operator", "auditor"])]
struct Console;

#[gen_server_actor(facets = ["timer"], roles = ["operator"])]
struct TimedConsole;

#[plexspaces_handlers]
impl Console {
    #[handler("ping")]
    async fn ping(&mut self, _ctx: &ActorContext, _msg: &Message) -> Result<Value, BehaviorError> {
        Ok(json!({ "pong": true }))
    }
}

#[plexspaces_handlers]
impl TimedConsole {
    #[handler("ping")]
    async fn ping(&mut self, _ctx: &ActorContext, _msg: &Message) -> Result<Value, BehaviorError> {
        Ok(json!({ "pong": true }))
    }
}

fn user(roles: &[&str]) -> RequestContext {
    let mut ctx = RequestContext::new_without_auth("tenant".into(), "ns".into());
    ctx.auth_enabled = true;
    ctx.user_id = "u1".into();
    ctx.allowed_namespaces = vec!["ns".into()];
    ctx.roles = roles.iter().map(|r| r.to_string()).collect();
    ctx
}

#[test]
fn roles_become_the_actors_required_roles() {
    use plexspaces_sdk::Actor as _;
    assert_eq!(Console.required_roles(), &["operator", "auditor"]);
    assert_eq!(TimedConsole.required_roles(), &["operator"]);
    assert_eq!(TimedConsole::declared_facets(), &["timer"]);
}

#[tokio::test]
async fn a_user_without_a_declared_role_is_refused_and_a_holder_is_served() {
    let node = Arc::new(
        NodeBuilder::new("rbac-node")
            .with_in_memory_backends()
            .with_external_metrics_recorder()
            .try_build()
            .await
            .expect("node"),
    );
    let spawner = RequestContext::new_without_auth("tenant".into(), "ns".into());
    let actor = spawn(&spawner, node.service_locator(), "console", "ns", Console)
        .await
        .expect("spawn");
    let registry = node.service_locator().actor_registry().await.expect("registry");

    let denied = registry
        .ask(
            &user(&["viewer"]),
            actor.id(),
            call_message(json!({ "action": "ping" })),
            Duration::from_secs(5),
        )
        .await;
    assert!(
        matches!(denied, Err(ActorRegistryError::VisibilityDenied(_))),
        "{denied:?}"
    );
    let served = registry
        .ask(
            &user(&["auditor"]),
            actor.id(),
            call_message(json!({ "action": "ping" })),
            Duration::from_secs(5),
        )
        .await
        .expect("a holder of one declared role is served");
    assert!(!served.payload.is_empty());
}

#[tokio::test]
async fn an_explicit_facet_list_does_not_drop_the_declared_roles() {
    let node = Arc::new(
        NodeBuilder::new("rbac-explicit-node")
            .with_in_memory_backends()
            .with_external_metrics_recorder()
            .try_build()
            .await
            .expect("node"),
    );
    let spawner = RequestContext::new_without_auth("tenant".into(), "ns".into());
    let actor = spawn_with_facets(&spawner, node.service_locator(), "console", "ns", Console, vec![])
        .await
        .expect("spawn");
    let registry = node.service_locator().actor_registry().await.expect("registry");
    let denied = registry
        .tell(&user(&["viewer"]), actor.id(), call_message(json!({ "action": "ping" })))
        .await;
    assert!(
        matches!(denied, Err(ActorRegistryError::VisibilityDenied(_))),
        "{denied:?}"
    );
}
