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

//! Process Group Capability Facet
//!
//! ## Purpose
//! Provides distributed pub/sub capabilities to actors as a runtime-attachable facet.
//! This follows the same pattern as KeyValueFacet and LockFacet - actors send messages
//! with specific message types, and the facet intercepts and handles them using the
//! real ProcessGroupRegistry backend.
//!
//! ## Design Pattern
//! - **Message Interception**: Facet intercepts messages with types like `"create_group"`, `"join_group"`, etc.
//! - **Short-Circuit Handling**: Facet handles the operation and returns result without calling the actor
//! - **Works for Rust and WASM**: Both Rust and WASM actors send messages, facet handles them uniformly
//! - **Uses Real Backend**: Wraps ProcessGroupRegistry from ServiceLocator (based on node config)
//!
//! ## Message Types
//! - `"create_group"`: Create a new process group
//! - `"join_group"`: Join a process group (with optional topics)
//! - `"leave_group"`: Leave a process group
//! - `"get_members"`: Get all members (cluster-wide)
//! - `"get_local_members"`: Get local members only
//! - `"list_groups"`: List all groups
//! - `"publish_to_group"`: Publish message to group members
//!
//! ## Tenant scope
//! Every operation runs under the tenant and namespace of the actor the facet is attached to.
//! They arrive in the `on_attach` config as `_tenant_id` / `_namespace` (injected by the
//! actor); attaching without them is rejected.
//!
//! ## Metrics
//! `plexspaces_facet_process_groups_operations_total{operation, outcome, tenant_id, namespace}`
//! where `operation` is one of the seven message types above and `outcome` is `ok` or `error`.

use async_trait::async_trait;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;

use crate::{Facet, FacetError, InterceptResult};
use plexspaces_common::{RequestContext, RequestContextExt};
use tracing::{debug, error, instrument};

/// Default priority for ProcessGroupFacet
pub const PROCESS_GROUP_FACET_DEFAULT_PRIORITY: i32 = 30;

/// Configuration for process group facet
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ProcessGroupConfig {
    /// Default topics if not specified in join
    pub default_topics: Option<Vec<String>>,
}

/// Trait for process group registry implementations (to avoid circular dependency)
#[async_trait]
pub trait ProcessGroupRegistry: Send + Sync {
    /// Create a new process group
    async fn create_group(&self, ctx: &RequestContext, group_name: &str) -> Result<(), String>;

    /// Join a process group
    async fn join_group(
        &self,
        ctx: &RequestContext,
        group_name: &str,
        actor_id: &str,
        topics: Vec<String>,
    ) -> Result<(), String>;

    /// Leave a process group
    async fn leave_group(
        &self,
        ctx: &RequestContext,
        group_name: &str,
        actor_id: &str,
    ) -> Result<(), String>;

    /// Get all members of a group (cluster-wide)
    async fn get_members(
        &self,
        ctx: &RequestContext,
        group_name: &str,
    ) -> Result<Vec<String>, String>;

    /// Get local members of a group (this node only)
    async fn get_local_members(
        &self,
        ctx: &RequestContext,
        group_name: &str,
    ) -> Result<Vec<String>, String>;

    /// List all groups
    async fn list_groups(&self, ctx: &RequestContext) -> Result<Vec<String>, String>;

    /// Publish message to group members
    async fn publish_to_group(
        &self,
        ctx: &RequestContext,
        group_name: &str,
        topic: Option<&str>,
        message: Vec<u8>,
    ) -> Result<Vec<String>, String>; // Returns recipient actor IDs
}

/// Process group operations handled by the facet; also the bounded `operation` metric label.
#[derive(Clone, Copy, Debug)]
enum Operation {
    CreateGroup,
    JoinGroup,
    LeaveGroup,
    GetMembers,
    GetLocalMembers,
    ListGroups,
    PublishToGroup,
}

impl Operation {
    fn from_method(method: &str) -> Option<Self> {
        match method {
            "create_group" => Some(Operation::CreateGroup),
            "join_group" => Some(Operation::JoinGroup),
            "leave_group" => Some(Operation::LeaveGroup),
            "get_members" => Some(Operation::GetMembers),
            "get_local_members" => Some(Operation::GetLocalMembers),
            "list_groups" => Some(Operation::ListGroups),
            "publish_to_group" => Some(Operation::PublishToGroup),
            _ => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Operation::CreateGroup => "create_group",
            Operation::JoinGroup => "join_group",
            Operation::LeaveGroup => "leave_group",
            Operation::GetMembers => "get_members",
            Operation::GetLocalMembers => "get_local_members",
            Operation::ListGroups => "list_groups",
            Operation::PublishToGroup => "publish_to_group",
        }
    }
}

#[derive(Deserialize)]
struct JoinArgs {
    group_name: String,
    actor_id: String,
    topics: Option<Vec<String>>,
}

#[derive(Deserialize)]
struct LeaveArgs {
    group_name: String,
    actor_id: String,
}

#[derive(Deserialize)]
struct PublishArgs {
    group_name: String,
    topic: Option<String>,
    /// Message text; sent to members as its UTF-8 bytes
    message: String,
}

/// Process group capability facet
///
/// ## Purpose
/// Provides distributed pub/sub to actors via message interception.
/// Actors send messages with process group operation types, facet handles them using ProcessGroupRegistry.
pub struct ProcessGroupFacet {
    /// Facet configuration as Value (immutable, for Facet trait)
    config_value: Value,
    /// Facet priority (immutable)
    priority: i32,
    /// Process group registry implementation
    process_group_registry: Arc<dyn ProcessGroupRegistry>,
    /// Configuration (parsed from config_value)
    config: ProcessGroupConfig,
    /// Tenant/namespace scope of the actor this facet is attached to (set in `on_attach`)
    ctx: Option<RequestContext>,
}

impl ProcessGroupFacet {
    /// Create a new process group facet
    ///
    /// ## Arguments
    /// * `process_group_registry` - Process group registry backend (implements ProcessGroupRegistry trait)
    /// * `config` - Facet configuration JSON
    /// * `priority` - Facet priority
    pub fn new(
        process_group_registry: Arc<dyn ProcessGroupRegistry>,
        config: Value,
        priority: i32,
    ) -> Self {
        let pg_config = serde_json::from_value::<ProcessGroupConfig>(config.clone())
            .unwrap_or_else(|_| ProcessGroupConfig::default());

        ProcessGroupFacet {
            config_value: config,
            priority,
            process_group_registry,
            config: pg_config,
            ctx: None,
        }
    }

    fn parse<T: DeserializeOwned>(args: &[u8]) -> Result<T, FacetError> {
        serde_json::from_slice(args).map_err(|e| FacetError::InvalidConfig(e.to_string()))
    }

    fn encode(value: &Value) -> Result<Vec<u8>, FacetError> {
        serde_json::to_vec(value).map_err(|e| FacetError::InterceptionFailed(e.to_string()))
    }

    fn backend_error(e: String) -> FacetError {
        FacetError::InterceptionFailed(e)
    }

    async fn create_group(&self, ctx: &RequestContext, args: &[u8]) -> Result<Vec<u8>, FacetError> {
        let group_name: String = Self::parse(args)?;
        self.process_group_registry
            .create_group(ctx, &group_name)
            .await
            .map_err(Self::backend_error)?;
        debug!(group_name = %group_name, "Process group created");
        Self::encode(&json!({"status": "ok"}))
    }

    async fn join_group(&self, ctx: &RequestContext, args: &[u8]) -> Result<Vec<u8>, FacetError> {
        let args: JoinArgs = Self::parse(args)?;
        let topics = args
            .topics
            .or_else(|| self.config.default_topics.clone())
            .unwrap_or_default();
        self.process_group_registry
            .join_group(ctx, &args.group_name, &args.actor_id, topics)
            .await
            .map_err(Self::backend_error)?;
        debug!(group_name = %args.group_name, actor_id = %args.actor_id, "Actor joined process group");
        Self::encode(&json!({"status": "ok"}))
    }

    async fn leave_group(&self, ctx: &RequestContext, args: &[u8]) -> Result<Vec<u8>, FacetError> {
        let args: LeaveArgs = Self::parse(args)?;
        self.process_group_registry
            .leave_group(ctx, &args.group_name, &args.actor_id)
            .await
            .map_err(Self::backend_error)?;
        debug!(group_name = %args.group_name, actor_id = %args.actor_id, "Actor left process group");
        Self::encode(&json!({"status": "ok"}))
    }

    async fn members(
        &self,
        ctx: &RequestContext,
        args: &[u8],
        local_only: bool,
    ) -> Result<Vec<u8>, FacetError> {
        let group_name: String = Self::parse(args)?;
        let members = if local_only {
            self.process_group_registry
                .get_local_members(ctx, &group_name)
                .await
        } else {
            self.process_group_registry.get_members(ctx, &group_name).await
        }
        .map_err(Self::backend_error)?;
        debug!(group_name = %group_name, member_count = members.len(), local_only, "Retrieved process group members");
        Self::encode(&json!({"members": members}))
    }

    async fn list_groups(&self, ctx: &RequestContext) -> Result<Vec<u8>, FacetError> {
        let groups = self
            .process_group_registry
            .list_groups(ctx)
            .await
            .map_err(Self::backend_error)?;
        debug!(group_count = groups.len(), "Listed process groups");
        Self::encode(&json!({"groups": groups}))
    }

    async fn publish(&self, ctx: &RequestContext, args: &[u8]) -> Result<Vec<u8>, FacetError> {
        let args: PublishArgs = Self::parse(args)?;
        let recipients = self
            .process_group_registry
            .publish_to_group(
                ctx,
                &args.group_name,
                args.topic.as_deref(),
                args.message.into_bytes(),
            )
            .await
            .map_err(Self::backend_error)?;
        debug!(group_name = %args.group_name, recipient_count = recipients.len(), topic = ?args.topic, "Message published to process group");
        Self::encode(&json!({
            "status": "ok",
            "recipient_count": recipients.len(),
            "recipients": recipients
        }))
    }

    /// Runs one process group operation and records its outcome, labelled with the actor's scope.
    #[instrument(skip(self, args), fields(
        operation = op.as_str(),
        tenant_id = self.ctx.as_ref().map(|c| c.tenant_id()).unwrap_or_default(),
        namespace = self.ctx.as_ref().map(|c| c.namespace()).unwrap_or_default(),
    ))]
    async fn handle_process_group_operation(
        &self,
        op: Operation,
        args: &[u8],
    ) -> Result<Vec<u8>, FacetError> {
        let ctx = self.ctx.as_ref().ok_or_else(|| {
            FacetError::InvalidConfig("ProcessGroupFacet used before it was attached".to_string())
        })?;
        let result = match op {
            Operation::CreateGroup => self.create_group(ctx, args).await,
            Operation::JoinGroup => self.join_group(ctx, args).await,
            Operation::LeaveGroup => self.leave_group(ctx, args).await,
            Operation::GetMembers => self.members(ctx, args, false).await,
            Operation::GetLocalMembers => self.members(ctx, args, true).await,
            Operation::ListGroups => self.list_groups(ctx).await,
            Operation::PublishToGroup => self.publish(ctx, args).await,
        };
        let outcome = if result.is_ok() { "ok" } else { "error" };
        metrics::counter!(
            "plexspaces_facet_process_groups_operations_total",
            "operation" => op.as_str(),
            "outcome" => outcome,
            "tenant_id" => ctx.tenant_id().to_string(),
            "namespace" => ctx.namespace().to_string(),
        )
        .increment(1);
        if let Err(e) = &result {
            error!(error = %e, "process group operation failed");
        }
        result
    }
}

#[async_trait]
impl Facet for ProcessGroupFacet {
    fn facet_type(&self) -> &str {
        "process_group"
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }

    async fn on_attach(&mut self, actor_id: &str, config: Value) -> Result<(), FacetError> {
        let (tenant_id, namespace) = super::attach_scope("ProcessGroupFacet", &config)?;
        let ctx = RequestContext::new_without_auth(tenant_id, namespace);
        debug!(actor_id = %actor_id, tenant_id = %ctx.tenant_id(), namespace = %ctx.namespace(), "ProcessGroupFacet attached");
        self.ctx = Some(ctx);
        Ok(())
    }

    async fn on_detach(&mut self, actor_id: &str) -> Result<(), FacetError> {
        debug!(actor_id = %actor_id, "Process group capability detached from actor");
        self.ctx = None;
        Ok(())
    }

    async fn before_method(
        &self,
        method: &str,
        args: &[u8],
        _headers: &HashMap<String, String>,
    ) -> Result<InterceptResult, FacetError> {
        match Operation::from_method(method) {
            Some(op) => {
                let result = self.handle_process_group_operation(op, args).await?;
                Ok(InterceptResult::ShortCircuit(result))
            }
            None => Ok(InterceptResult::Continue),
        }
    }

    fn get_state(&self) -> Result<Value, FacetError> {
        Ok(serde_json::json!({}))
    }

    fn get_config(&self) -> Value {
        self.config_value.clone()
    }

    fn get_priority(&self) -> i32 {
        self.priority
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // In-memory process group registry for testing
    struct TestProcessGroupRegistry {
        groups: Arc<tokio::sync::RwLock<std::collections::HashMap<String, Vec<String>>>>,
        /// Tenant of the most recent `create_group` call
        last_tenant: std::sync::Mutex<Option<(String, String)>>,
    }

    impl TestProcessGroupRegistry {
        fn new() -> Self {
            Self {
                groups: Arc::new(tokio::sync::RwLock::new(std::collections::HashMap::new())),
                last_tenant: std::sync::Mutex::new(None),
            }
        }
    }

    #[async_trait]
    impl ProcessGroupRegistry for TestProcessGroupRegistry {
        async fn create_group(
            &self,
            ctx: &RequestContext,
            group_name: &str,
        ) -> Result<(), String> {
            *self.last_tenant.lock().unwrap() =
                Some((ctx.tenant_id().to_string(), ctx.namespace().to_string()));
            let mut groups = self.groups.write().await;
            if groups.contains_key(group_name) {
                return Err("Group already exists".to_string());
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
                .ok_or_else(|| "Group not found".to_string())?;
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
                .ok_or_else(|| "Group not found".to_string())?;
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
            // For test, same as get_members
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
            // Return members as recipients
            self.get_members(ctx, group_name).await
        }
    }

    fn scope() -> Value {
        serde_json::json!({"_tenant_id": "tenant-a", "_namespace": "ns-a"})
    }

    async fn attached_facet(registry: Arc<TestProcessGroupRegistry>) -> ProcessGroupFacet {
        let mut facet = ProcessGroupFacet::new(registry, serde_json::json!({}), 50);
        facet.on_attach("test-actor", scope()).await.unwrap();
        facet
    }

    async fn call(facet: &ProcessGroupFacet, method: &str, args: Value) -> Value {
        let bytes = serde_json::to_vec(&args).unwrap();
        match facet
            .before_method(method, &bytes, &HashMap::new())
            .await
            .unwrap()
        {
            InterceptResult::ShortCircuit(data) => serde_json::from_slice(&data).unwrap(),
            _ => panic!("Expected short circuit"),
        }
    }

    #[tokio::test]
    async fn test_process_group_facet_create_join() {
        let facet = attached_facet(Arc::new(TestProcessGroupRegistry::new())).await;

        let created = call(&facet, "create_group", serde_json::json!("test-group-1")).await;
        assert_eq!(created["status"], "ok");

        let joined = call(
            &facet,
            "join_group",
            serde_json::json!({"group_name": "test-group-1", "actor_id": "actor-1", "topics": ["topic-1"]}),
        )
        .await;
        assert_eq!(joined["status"], "ok");

        let members = call(&facet, "get_members", serde_json::json!("test-group-1")).await;
        assert_eq!(members["members"], serde_json::json!(["actor-1"]));
        let local = call(&facet, "get_local_members", serde_json::json!("test-group-1")).await;
        assert_eq!(local["members"], serde_json::json!(["actor-1"]));
    }

    #[tokio::test]
    async fn test_process_group_facet_publish() {
        let facet = attached_facet(Arc::new(TestProcessGroupRegistry::new())).await;
        call(&facet, "create_group", serde_json::json!("test-group-2")).await;
        call(
            &facet,
            "join_group",
            serde_json::json!({"group_name": "test-group-2", "actor_id": "actor-2", "topics": []}),
        )
        .await;

        let published = call(
            &facet,
            "publish_to_group",
            serde_json::json!({"group_name": "test-group-2", "topic": null, "message": "Hello, group!"}),
        )
        .await;

        assert_eq!(published["status"], "ok");
        assert_eq!(published["recipient_count"], 1);
    }

    #[tokio::test]
    async fn leave_and_list_groups() {
        let facet = attached_facet(Arc::new(TestProcessGroupRegistry::new())).await;
        call(&facet, "create_group", serde_json::json!("g")).await;
        call(
            &facet,
            "join_group",
            serde_json::json!({"group_name": "g", "actor_id": "a1"}),
        )
        .await;

        let left = call(
            &facet,
            "leave_group",
            serde_json::json!({"group_name": "g", "actor_id": "a1"}),
        )
        .await;
        let groups = call(&facet, "list_groups", Value::Null).await;
        let members = call(&facet, "get_members", serde_json::json!("g")).await;

        assert_eq!(left["status"], "ok");
        assert_eq!(groups["groups"], serde_json::json!(["g"]));
        assert_eq!(members["members"], serde_json::json!([]));
    }

    #[tokio::test]
    async fn operations_use_the_attached_tenant_scope() {
        let registry = Arc::new(TestProcessGroupRegistry::new());
        let facet = attached_facet(registry.clone()).await;

        call(&facet, "create_group", serde_json::json!("g")).await;

        assert_eq!(
            registry.last_tenant.lock().unwrap().clone(),
            Some(("tenant-a".to_string(), "ns-a".to_string()))
        );
    }

    #[tokio::test]
    async fn attach_without_scope_is_rejected() {
        let mut facet = ProcessGroupFacet::new(
            Arc::new(TestProcessGroupRegistry::new()),
            serde_json::json!({}),
            50,
        );

        let err = facet.on_attach("a", Value::Null).await.unwrap_err();
        assert!(matches!(err, FacetError::InvalidConfig(_)));

        let empty_tenant = serde_json::json!({"_tenant_id": "", "_namespace": "ns"});
        let err = facet.on_attach("a", empty_tenant).await.unwrap_err();
        assert!(matches!(err, FacetError::InvalidConfig(_)));
    }

    #[tokio::test]
    async fn operation_before_attach_is_rejected() {
        let facet = ProcessGroupFacet::new(
            Arc::new(TestProcessGroupRegistry::new()),
            serde_json::json!({}),
            50,
        );

        let err = facet
            .before_method("list_groups", b"null", &HashMap::new())
            .await
            .unwrap_err();

        assert!(matches!(err, FacetError::InvalidConfig(_)));
    }

    #[tokio::test]
    async fn backend_and_parse_errors_surface_as_facet_errors() {
        let facet = attached_facet(Arc::new(TestProcessGroupRegistry::new())).await;
        call(&facet, "create_group", serde_json::json!("dup")).await;

        let dup = facet
            .before_method("create_group", b"\"dup\"", &HashMap::new())
            .await
            .unwrap_err();
        let bad = facet
            .before_method("join_group", b"not json", &HashMap::new())
            .await
            .unwrap_err();

        assert!(matches!(dup, FacetError::InterceptionFailed(_)));
        assert!(matches!(bad, FacetError::InvalidConfig(_)));
    }

    #[tokio::test]
    async fn other_methods_pass_through() {
        let facet = attached_facet(Arc::new(TestProcessGroupRegistry::new())).await;

        let result = facet
            .before_method("something_else", b"", &HashMap::new())
            .await
            .unwrap();

        assert!(matches!(result, InterceptResult::Continue));
    }

    #[tokio::test]
    async fn test_facet_type() {
        let registry = Arc::new(TestProcessGroupRegistry::new());
        let facet = ProcessGroupFacet::new(registry, serde_json::json!({}), 50);
        assert_eq!(facet.facet_type(), "process_group");
    }
}
