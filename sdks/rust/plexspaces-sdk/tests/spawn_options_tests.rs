// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.

//! `spawn_with_options` carries the per-actor mailbox config through the node's spawn path.

use std::sync::Arc;
use std::time::Duration;

use plexspaces_actor::{RequestContext, RequestContextExt};
use plexspaces_node::NodeBuilder;
use plexspaces_proto::common::v1::BackpressureStrategy;
use plexspaces_proto::mailbox::v1::{MailboxConfig, OrderingStrategy};
use plexspaces_sdk::{
    call_message, gen_server_actor, json, plexspaces_handlers, spawn_with_options, ActorContext,
    BehaviorError, Message, SpawnOptions, Value,
};

#[gen_server_actor]
struct Echo;

#[plexspaces_handlers]
impl Echo {
    #[handler("ping")]
    async fn ping(&mut self, _ctx: &ActorContext, _msg: &Message) -> Result<Value, BehaviorError> {
        Ok(json!({ "pong": true }))
    }
}

#[tokio::test]
async fn an_actor_spawned_with_options_runs_and_answers() {
    let node = Arc::new(
        NodeBuilder::new("spawn-options-node")
            .with_in_memory_backends()
            .with_external_metrics_recorder()
            .try_build()
            .await
            .expect("node"),
    );
    let ctx = RequestContext::new_without_auth("tenant".into(), "ns".into());
    let options = SpawnOptions::new().with_mailbox(MailboxConfig {
        capacity: 64,
        ordering_strategy: OrderingStrategy::OrderingPriority as i32,
        backpressure_strategy: BackpressureStrategy::BackpressureStrategyDropOldest as i32,
        ..Default::default()
    });
    let actor = spawn_with_options(&ctx, node.service_locator(), "echo", "ns", Echo, options)
        .await
        .expect("spawn with options");
    let reply = actor
        .ask(
            &ctx,
            call_message(json!({ "action": "ping" })),
            Duration::from_secs(5),
        )
        .await
        .expect("ask");
    assert!(!reply.payload.is_empty());

    // The mailbox settings reached the node's record of the actor; the mailbox's own behavior
    // under them is covered by the actor crate's builder tests.
    let registry = node
        .service_locator()
        .actor_registry()
        .await
        .expect("registry");
    let recorded = registry
        .actor_config(&ctx, actor.id())
        .await
        .expect("a config is recorded for the actor")
        .mailbox
        .expect("with its mailbox");
    assert_eq!(recorded.capacity, 64);
    assert_eq!(
        recorded.ordering_strategy,
        OrderingStrategy::OrderingPriority as i32
    );
}
