// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.

// Integration tests for ProcessGroupFacet with real actors.
// Tests verify that ProcessGroupFacet intercepts process group operations and uses
// an in-memory ProcessGroupRegistry.

use super::test_helpers::{build_facet_test_node, json_message, spawn_facet_actor};
use plexspaces_actor::{RequestContext, RequestContextExt};
use plexspaces_facet::capabilities::process_groups::{ProcessGroupFacet, ProcessGroupRegistry};
use plexspaces_node::Node;
use serde_json::json;
use std::collections::HashMap;
use std::sync::Arc;

const ASK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

struct TestProcessGroupRegistry {
    groups: Arc<tokio::sync::RwLock<HashMap<String, Vec<String>>>>,
}

impl TestProcessGroupRegistry {
    fn new() -> Self {
        Self {
            groups: Arc::new(tokio::sync::RwLock::new(HashMap::new())),
        }
    }
}

#[async_trait::async_trait]
impl ProcessGroupRegistry for TestProcessGroupRegistry {
    async fn create_group(&self, _ctx: &RequestContext, group_name: &str) -> Result<(), String> {
        let mut groups = self.groups.write().await;
        if groups.contains_key(group_name) {
            return Err(format!("Group already exists: {}", group_name));
        }
        groups.insert(group_name.to_string(), vec![]);
        Ok(())
    }

    async fn join_group(
        &self,
        _ctx: &RequestContext,
        group_name: &str,
        actor_id: &str,
        _topics: Vec<String>,
    ) -> Result<(), String> {
        let mut groups = self.groups.write().await;
        let members = groups
            .get_mut(group_name)
            .ok_or_else(|| format!("Group not found: {}", group_name))?;
        if !members.contains(&actor_id.to_string()) {
            members.push(actor_id.to_string());
        }
        Ok(())
    }

    async fn leave_group(
        &self,
        _ctx: &RequestContext,
        group_name: &str,
        actor_id: &str,
    ) -> Result<(), String> {
        let mut groups = self.groups.write().await;
        let members = groups
            .get_mut(group_name)
            .ok_or_else(|| format!("Group not found: {}", group_name))?;
        members.retain(|id| id != actor_id);
        Ok(())
    }

    async fn get_members(
        &self,
        _ctx: &RequestContext,
        group_name: &str,
    ) -> Result<Vec<String>, String> {
        let groups = self.groups.read().await;
        Ok(groups.get(group_name).cloned().unwrap_or_default())
    }

    async fn get_local_members(
        &self,
        ctx: &RequestContext,
        group_name: &str,
    ) -> Result<Vec<String>, String> {
        self.get_members(ctx, group_name).await
    }

    async fn list_groups(&self, _ctx: &RequestContext) -> Result<Vec<String>, String> {
        let groups = self.groups.read().await;
        Ok(groups.keys().cloned().collect())
    }

    async fn publish_to_group(
        &self,
        ctx: &RequestContext,
        group_name: &str,
        _topic: Option<&str>,
        _message: Vec<u8>,
    ) -> Result<Vec<String>, String> {
        self.get_members(ctx, group_name).await
    }
}

#[derive(Clone, Copy)]
enum ProcessGroupCase {
    CreateJoinAndMembers,
    Publish,
}

async fn run_process_group_case(node: &Arc<Node>, case: ProcessGroupCase, run_id: &str) {
    let process_group_facet =
        ProcessGroupFacet::new(Arc::new(TestProcessGroupRegistry::new()), json!({}), 50);

    let ctx = RequestContext::new_without_auth(
        "test-tenant".to_string(),
        "test-namespace".to_string(),
    );
    let actor_name = format!("pg-tbl-{}", ulid::Ulid::new());
    let (actor_ref, actor_id) = spawn_facet_actor(
        node,
        &ctx,
        &actor_name,
        vec![Box::new(process_group_facet) as Box<dyn plexspaces_facet::Facet>],
    )
    .await;
    let actor_id_str = actor_id.to_string();

    match case {
        ProcessGroupCase::CreateJoinAndMembers => {
            let group_name = format!("tbl-{run_id}-g1");
            let reply = actor_ref
                .ask(
                    &ctx,
                    json_message(&json!(group_name), "create_group"),
                    ASK_TIMEOUT,
                )
                .await
                .expect("Failed to create group");
            let response: serde_json::Value =
                serde_json::from_slice(&reply.payload).expect("Failed to parse response");
            assert_eq!(response["status"], "ok");

            let join_msg = json_message(
                &json!({
                    "group_name": group_name,
                    "actor_id": actor_id_str.clone(),
                    "topics": ["topic-1", "topic-2"]
                }),
                "join_group",
            );
            let reply = actor_ref
                .ask(&ctx, join_msg, ASK_TIMEOUT)
                .await
                .expect("Failed to join group");
            let response: serde_json::Value =
                serde_json::from_slice(&reply.payload).expect("Failed to parse response");
            assert_eq!(response["status"], "ok");

            let get_members_msg = json_message(&json!(group_name), "get_members");
            let reply = actor_ref
                .ask(&ctx, get_members_msg, ASK_TIMEOUT)
                .await
                .expect("Failed to get members");
            let response: serde_json::Value =
                serde_json::from_slice(&reply.payload).expect("Failed to parse response");
            let members: Vec<String> =
                serde_json::from_value(response["members"].clone()).expect("parse members");
            assert!(
                members.contains(&actor_id_str),
                "Actor {} should be in members list: {:?}",
                actor_id_str,
                members
            );
        }
        ProcessGroupCase::Publish => {
            let group_name = format!("tbl-{run_id}-g2");
            actor_ref
                .ask(
                    &ctx,
                    json_message(&json!(group_name), "create_group"),
                    ASK_TIMEOUT,
                )
                .await
                .expect("Failed to create group");

            let join_msg = json_message(
                &json!({
                    "group_name": group_name,
                    "actor_id": actor_id_str.clone(),
                    "topics": ["news"]
                }),
                "join_group",
            );
            actor_ref
                .ask(&ctx, join_msg, ASK_TIMEOUT)
                .await
                .expect("Failed to join group");

            let publish_msg = json_message(
                &json!({
                    "group_name": group_name,
                    "topic": "news",
                    "message": "Hello, group!"
                }),
                "publish_to_group",
            );
            let reply = actor_ref
                .ask(&ctx, publish_msg, ASK_TIMEOUT)
                .await
                .expect("Failed to publish");
            let response: serde_json::Value =
                serde_json::from_slice(&reply.payload).expect("Failed to parse response");
            assert_eq!(response["status"], "ok");
        }
    }
}

/// Single node; per-case isolated registry, actor, and group names.
#[tokio::test]
async fn process_group_facet_integration_table() {
    let node = build_facet_test_node("test-node-process-group").await;
    for case in [
        ProcessGroupCase::CreateJoinAndMembers,
        ProcessGroupCase::Publish,
    ] {
        let run_id = ulid::Ulid::new().to_string();
        run_process_group_case(&node, case, &run_id).await;
    }
}
