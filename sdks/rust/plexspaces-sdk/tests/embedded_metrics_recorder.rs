// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.

//! An application that owns the process-wide `metrics` recorder embeds a node. This test is its
//! own process so it can install that recorder first.

use std::sync::Arc;
use std::time::Duration;

use metrics_util::debugging::DebuggingRecorder;
use plexspaces_actor::{RequestContext, RequestContextExt};
use plexspaces_node::NodeBuilder;
use plexspaces_sdk::{
    call_message, gen_server_actor, json, plexspaces_handlers, spawn, ActorContext, BehaviorError,
    Message, Value,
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
async fn the_applications_recorder_sees_the_nodes_series_and_nothing_panics() {
    let recorder = DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    recorder.install().expect("first recorder in this process");

    let node = Arc::new(
        NodeBuilder::new("embedded-recorder-node")
            .with_in_memory_backends()
            .with_external_metrics_recorder()
            .try_build()
            .await
            .expect("a node builds next to the application's recorder"),
    );
    let ctx = RequestContext::new_without_auth("tenant".into(), "ns".into());
    let actor = spawn(&ctx, node.service_locator(), "echo", "ns", Echo)
        .await
        .expect("spawn");
    let reply = actor
        .ask(
            &ctx,
            call_message(json!({ "action": "ping" })),
            Duration::from_secs(5),
        )
        .await
        .expect("ask");
    assert!(!reply.payload.is_empty());

    let seen = snapshotter
        .snapshot()
        .into_vec()
        .into_iter()
        .any(|(key, _, _, _)| {
            key.key().name() == "plexspaces_actor_message_routing_duration_seconds"
        });
    assert!(
        seen,
        "the application's recorder received the routing histogram"
    );
}
