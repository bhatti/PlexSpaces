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

//! The state of a node's process groups: the per-node membership cache, the object-registry key
//! formats and the registrations written for groups and memberships.

use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::RwLock;

use plexspaces_actor::actor_context::ObjectRegistry;
use plexspaces_actor::process_groups::ProcessGroupError;
use plexspaces_actor::{
    BoundedScopes, RequestContext, RequestContextExt, ScopeLabels,
    ServiceLocator as ServiceLocatorTrait,
};
use plexspaces_proto::object_registry::v1::{HealthStatus, ObjectRegistration, ObjectType};

use crate::metrics_service::admit_established_scope;

/// Local membership entry (per-node in-memory cache)
///
/// ## Purpose
/// Tracks local membership for fast get_local_members queries.
/// Follows industry standard: each node maintains local view, syncs via ObjectRegistry.
#[derive(Clone, Debug)]
pub(super) struct LocalMembership {
    /// Actor ID
    pub(super) _actor_id: String,
    /// Join count (Erlang pg2 semantics)
    pub(super) join_count: i32,
    /// Topics subscribed to
    pub(super) topics: Vec<String>,
    /// Timestamp when joined
    pub(super) _joined_at: i64,
}

/// Local group state (per-node in-memory cache)
#[derive(Clone, Debug, Default)]
pub(super) struct LocalGroupState {
    /// Local members (actor_id -> membership)
    pub(super) members: HashMap<String, LocalMembership>,
}

/// ProcessGroupServiceImpl - Core implementation
///
/// ## Architecture
///
/// ```text
/// ┌─────────────────────────────────────────────────────────────┐
/// │                    ProcessGroupServiceImpl                   │
/// │  ┌─────────────────┐  ┌──────────────────────────────────┐ │
/// │  │ Local Cache     │  │ ObjectRegistry                   │ │
/// │  │ (fast queries)  │  │ (distributed state)              │ │
/// │  │                 │  │                                  │ │
/// │  │ get_local_      │  │ - Group metadata                 │ │
/// │  │ members()       │  │ - Membership (cluster-wide)      │ │
/// │  │                 │  │ - OBJECT_TYPE_PROCESS_GROUP      │ │
/// │  └─────────────────┘  └──────────────────────────────────┘ │
/// └─────────────────────────────────────────────────────────────┘
/// ```
///
/// ## Design Decisions
///
/// 1. **Local Cache**: Each node caches its local memberships for O(1) get_local_members
/// 2. **ObjectRegistry**: Distributed state via OBJECT_TYPE_PROCESS_GROUP
/// 3. **Eventual Consistency**: Local cache may lag slightly behind ObjectRegistry
/// 4. **Join Count**: Tracked locally, synced to ObjectRegistry on changes
pub struct ProcessGroupServiceImpl {
    /// ServiceLocator for accessing ObjectRegistry and other services
    pub(super) service_locator: Arc<dyn ServiceLocatorTrait>,

    /// Local node ID
    pub(super) local_node_id: String,

    /// Advertised gRPC address of the local node. Groups and memberships are owned by this
    /// node, and the object registry rejects registrations without an address.
    local_grpc_address: String,

    /// Local group state cache (group_name -> LocalGroupState)
    /// Key format: "{tenant_id}:{namespace}:{group_name}"
    pub(super) local_state: RwLock<HashMap<String, LocalGroupState>>,

    /// Bounded `tenant_id`/`namespace` metric labels: a scope gets its own series only once a
    /// group operation in it succeeded, so request headers cannot mint series.
    pub(super) metric_scopes: BoundedScopes<ScopeLabels>,

    /// The metrics service a scope is admitted to after a successful group operation.
    metric_admission: Arc<dyn plexspaces_actor::MetricScopeAdmission>,
}

impl ProcessGroupServiceImpl {
    /// Create new ProcessGroupServiceImpl
    ///
    /// # Arguments
    /// * `service_locator` - ServiceLocator for accessing ObjectRegistry
    /// * `local_node_id` - ID of this node
    /// * `local_grpc_address` - the node's advertised gRPC address
    ///   (`plexspaces_common::advertised_grpc_address`)
    /// * `metric_admission` - the metrics service that gives an established scope its own series
    pub fn new(
        service_locator: Arc<dyn ServiceLocatorTrait>,
        local_node_id: String,
        local_grpc_address: String,
        metric_admission: Arc<dyn plexspaces_actor::MetricScopeAdmission>,
    ) -> Self {
        ProcessGroupServiceImpl {
            service_locator,
            local_node_id,
            local_grpc_address,
            local_state: RwLock::new(HashMap::new()),
            metric_scopes: BoundedScopes::new(ScopeLabels::new),
            metric_admission,
        }
    }

    /// Counts one successful group operation in the bounded scope of `ctx`. Group names are
    /// caller-chosen, so they are never labels.
    ///
    /// Called only after the operation succeeded for an authenticated tenant, so this is where
    /// the scope is established: it gets its own series here and in the metrics service. A
    /// refused or failed request never reaches it, so a caller cannot take slots with them.
    pub(super) async fn count_operation(&self, name: &'static str, ctx: &RequestContext) {
        admit_established_scope(
            &self.metric_scopes,
            self.metric_admission.as_ref(),
            ctx.tenant_id(),
            ctx.namespace(),
        );
        let scope = self.metric_scopes.get(ctx.tenant_id(), ctx.namespace());
        metrics::counter!(name,
            "tenant_id" => scope.tenant_id.clone(),
            "namespace" => scope.namespace.clone()
        )
        .increment(1);
    }

    /// Generate cache key for local state
    pub(super) fn cache_key(tenant_id: &str, namespace: &str, group_name: &str) -> String {
        format!("{}:{}:{}", tenant_id, namespace, group_name)
    }

    /// Generate ObjectRegistry object_id for group metadata
    pub(super) fn group_object_id(tenant_id: &str, namespace: &str, group_name: &str) -> String {
        format!("pg:{}:{}:{}", tenant_id, namespace, group_name)
    }

    /// Generate ObjectRegistry object_id for membership
    pub(super) fn membership_object_id(
        tenant_id: &str,
        namespace: &str,
        group_name: &str,
        actor_id: &str,
        node_id: &str,
    ) -> String {
        format!(
            "pg:{}:{}:{}:member:{}@{}",
            tenant_id, namespace, group_name, actor_id, node_id
        )
    }

    /// Get ObjectRegistry from ServiceLocator
    pub(super) async fn get_object_registry(
        &self,
    ) -> Result<Arc<dyn ObjectRegistry>, Box<dyn std::error::Error + Send + Sync>> {
        self.service_locator
            .get_object_registry()
            .await
            .ok_or_else(|| {
                ProcessGroupError::StorageError("ObjectRegistry not available".to_string()).into()
            })
    }

    /// Check if service should accept requests (not shutting down)
    pub(super) fn check_accepting_requests(
        &self,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        if self.service_locator.is_shutdown_requested() {
            return Err(ProcessGroupError::ShuttingDown.into());
        }
        Ok(())
    }

    /// Create ObjectRegistration for group metadata
    pub(super) fn create_group_registration(
        &self,
        ctx: &RequestContext,
        group_name: &str,
    ) -> ObjectRegistration {
        ObjectRegistration {
            object_id: Self::group_object_id(ctx.tenant_id(), ctx.namespace(), group_name),
            object_name: group_name.to_string(),
            object_type: ObjectType::ObjectTypeProcessGroup as i32,
            version: "1.0".to_string(),
            tenant_id: ctx.tenant_id().to_string(),
            namespace: ctx.namespace().to_string(),
            node_id: self.local_node_id.clone(),
            grpc_address: self.local_grpc_address.clone(),
            object_category: "pubsub".to_string(),
            capabilities: vec!["topic-filtering".to_string(), "multiple-joins".to_string()],
            metadata: None,
            health_status: HealthStatus::HealthStatusHealthy as i32,
            labels: vec![],
            metrics: HashMap::new(),
            last_heartbeat: Some(prost_types::Timestamp {
                seconds: chrono::Utc::now().timestamp(),
                nanos: 0,
            }),
            created_at: Some(prost_types::Timestamp {
                seconds: chrono::Utc::now().timestamp(),
                nanos: 0,
            }),
            updated_at: Some(prost_types::Timestamp {
                seconds: chrono::Utc::now().timestamp(),
                nanos: 0,
            }),
            alias: String::new(),
            max_heartbeat_failures: 3,
            heartbeat_failure_count: 0,
            owner_node_id: String::new(),
        }
    }

    /// Create ObjectRegistration for membership
    pub(super) fn create_membership_registration(
        &self,
        ctx: &RequestContext,
        group_name: &str,
        actor_id: &str,
        topics: &[String],
        join_count: i32,
    ) -> ObjectRegistration {
        let mut labels = topics.to_vec();
        labels.push(format!("join_count:{}", join_count));

        ObjectRegistration {
            object_id: Self::membership_object_id(
                ctx.tenant_id(),
                ctx.namespace(),
                group_name,
                actor_id,
                &self.local_node_id,
            ),
            object_name: format!("{}@{}", actor_id, group_name),
            object_type: ObjectType::ObjectTypeProcessGroup as i32,
            version: "1.0".to_string(),
            tenant_id: ctx.tenant_id().to_string(),
            namespace: ctx.namespace().to_string(),
            node_id: self.local_node_id.clone(),
            grpc_address: self.local_grpc_address.clone(),
            object_category: "membership".to_string(),
            capabilities: topics.to_vec(),
            metadata: None,
            health_status: HealthStatus::HealthStatusHealthy as i32,
            labels,
            metrics: HashMap::new(),
            last_heartbeat: Some(prost_types::Timestamp {
                seconds: chrono::Utc::now().timestamp(),
                nanos: 0,
            }),
            created_at: Some(prost_types::Timestamp {
                seconds: chrono::Utc::now().timestamp(),
                nanos: 0,
            }),
            updated_at: Some(prost_types::Timestamp {
                seconds: chrono::Utc::now().timestamp(),
                nanos: 0,
            }),
            alias: String::new(),
            max_heartbeat_failures: 3,
            heartbeat_failure_count: 0,
            owner_node_id: String::new(),
        }
    }
}
