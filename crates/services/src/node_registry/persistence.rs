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

//! The registry's persistence side: reading and writing node registrations in the
//! ObjectRegistry (with backoff against a shared database), the system contexts those
//! operations run under, and the cleanup of nodes found dead or renamed.

use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use tokio::sync::RwLock;
use tracing::{debug, error, warn};

use plexspaces_actor::{
    DiscoverCursor, DiscoverOptions, ObjectRegistry, RequestContext, RequestContextExt, ServiceLocator,
};
use plexspaces_common::Clock;
use plexspaces_proto::node::v1::{NodeCapacity, NodeRegistration};
use plexspaces_proto::object_registry::v1::{HealthStatus, ObjectRegistration, ObjectType};
use prost_types::Timestamp;

use super::cache::CachedNodeRegistration;
use super::config::{SWIM_NODE_TYPE_KEY, SWIM_NODE_TYPE_THIN};
use super::registry::NodeRegistry;
use super::swim::{ExponentialBackoff, SwimMember, SwimProtocol};
use crate::node_address::canonical_node_address_key;

use plexspaces_actor::object_registrations::is_system_node_row;

impl NodeRegistry {
    pub(super) async fn lookup_node_in_object_registry(
        object_registry: &Arc<dyn ObjectRegistry>,
        ctx: &RequestContext,
        target: &str,
    ) -> Result<Option<ObjectRegistration>, Box<dyn std::error::Error + Send + Sync>> {
        if let Ok(Some(found)) = object_registry
            .lookup_full(ctx, ObjectType::ObjectTypeNode, target)
            .await
        {
            if is_system_node_row(&found) {
                return Ok(Some(found));
            }
        }

        if !plexspaces_actor::looks_like_node_address(target) {
            return Ok(None);
        }

        // Address-based lookup: scan ObjectRegistry to find node by gRPC address
        let registrations = object_registry
            .discover(
                ctx,
                DiscoverOptions {
                    object_type: Some(ObjectType::ObjectTypeNode),
                    limit: plexspaces_common::MAX_PAGE_SIZE,
                    ..Default::default()
                },
            )
            .await
            .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> { format!("{}", e).into() })?;
        let target_address_key = canonical_node_address_key(target);
        let mut fallback = None;
        // A full row with a thin id is never a match (the caller refuses it); skipping it here
        // lets a genuine row at the same address still be found.
        for registration in registrations
            .into_iter()
            .filter(is_system_node_row)
            .filter(|registration| !Self::is_full_row_with_thin_id(registration))
        {
            if canonical_node_address_key(&registration.grpc_address) != target_address_key {
                continue;
            }
            if !Self::is_unknown_node_id(&registration.object_id) {
                return Ok(Some(registration));
            }
            if fallback.is_none() {
                fallback = Some(registration);
            }
        }
        Ok(fallback)
    }

    pub(super) async fn recent_node_registrations_from_registry(
        &self,
        cluster: Option<&str>,
    ) -> Result<Vec<NodeRegistration>, Box<dyn std::error::Error + Send + Sync>> {
        let ctx = self.system_registry_context(cluster).await;
        let registrations = self
            .object_registry
            .discover(
                &ctx,
                DiscoverOptions {
                    object_type: Some(ObjectType::ObjectTypeNode),
                    limit: plexspaces_common::MAX_PAGE_SIZE,
                    ..Default::default()
                },
            )
            .await?;

        let mut deduped_by_address: HashMap<String, ObjectRegistration> = HashMap::new();
        for registration in registrations.into_iter().filter(|registration| {
            is_system_node_row(registration)
                && self.object_registration_is_recent(registration, self.config.active_node_window)
        }) {
            let key = canonical_node_address_key(&registration.grpc_address);
            match deduped_by_address.get(&key) {
                Some(existing)
                    if Self::is_unknown_node_id(&existing.object_id)
                        && !Self::is_unknown_node_id(&registration.object_id) =>
                {
                    deduped_by_address.insert(key, registration);
                }
                None => {
                    deduped_by_address.insert(key, registration);
                }
                _ => {}
            }
        }

        Ok(deduped_by_address
            .into_values()
            .map(|registration| Self::to_node_registration(&registration))
            .filter(|registration| {
                cluster.is_none_or(|cluster_name| {
                    registration
                        .capabilities
                        .get("cluster")
                        .map(|value| value == cluster_name)
                        .unwrap_or(false)
                })
            })
            .collect())
    }

    pub(super) async fn persist_node_registration_with_registry(
        object_registry: &Arc<dyn ObjectRegistry>,
        clock: &dyn Clock,
        registry_ctx: &RequestContext,
        registration: &NodeRegistration,
        owner_node_id: &str,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let target_key = canonical_node_address_key(&registration.node_address);
        // Every page is scanned (keyset cursor), so a duplicate past the first page is found and
        // thin rows cannot crowd the full nodes out of the scan.
        let mut cursor = DiscoverCursor::First;
        loop {
            let page = object_registry
                .discover(
                    registry_ctx,
                    DiscoverOptions {
                        object_type: Some(ObjectType::ObjectTypeNode),
                        cursor: Some(cursor),
                        limit: plexspaces_common::MAX_PAGE_SIZE,
                        ..Default::default()
                    },
                )
                .await?;

            // A NODE row of a tenant is not a node, so it cannot make a registration a duplicate.
            for candidate in page.iter().filter(|row| is_system_node_row(row)) {
                if candidate.object_id == registration.node_id {
                    continue;
                }
                if canonical_node_address_key(&candidate.grpc_address) != target_key {
                    continue;
                }

                let candidate_unknown = Self::is_unknown_node_id(&candidate.object_id);
                let registration_unknown = Self::is_unknown_node_id(&registration.node_id);
                match (candidate_unknown, registration_unknown) {
                    (true, false) => {
                        object_registry
                            .unregister(
                                registry_ctx,
                                ObjectType::ObjectTypeNode,
                                &candidate.object_id,
                            )
                            .await?;
                    }
                    (false, true) => {
                        return Ok(());
                    }
                    (true, true) | (false, false) => {
                        // Two node IDs of the same kind share the same canonical address.
                        // Keep the existing registration; silently drop the new one.
                        // This handles eventual-consistency races where the same physical node
                        // re-registers under a slightly different address form.
                        return Ok(());
                    }
                }
            }

            match page.last() {
                Some(last) if page.len() >= plexspaces_common::MAX_PAGE_SIZE => {
                    cursor = DiscoverCursor::after(last);
                }
                _ => break,
            }
        }

        let obj_reg = Self::to_object_registration(clock, registration, registry_ctx, owner_node_id);
        object_registry.register(registry_ctx, obj_reg).await?;
        Ok(())
    }

    /// Update `last_heartbeat`, `updated_at`, and `health_status` for a node in the
    /// ObjectRegistry.  Called on every heartbeat regardless of `use_shared_db` because
    /// `register_node` always writes the initial registration to the ObjectRegistry.
    pub(super) async fn refresh_node_heartbeat_in_registry(
        object_registry: &Arc<dyn ObjectRegistry>,
        ctx: &RequestContext,
        node_id: &str,
        heartbeat_timestamp: Timestamp,
        capacity: Option<NodeCapacity>,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let obj_reg = object_registry
            .lookup_full(ctx, ObjectType::ObjectTypeNode, node_id)
            .await
            .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> { format!("{}", e).into() })?;

        if let Some(mut obj_reg) = obj_reg.filter(is_system_node_row) {
            obj_reg.last_heartbeat = Some(heartbeat_timestamp);
            obj_reg.updated_at = Some(heartbeat_timestamp);
            obj_reg.health_status = HealthStatus::HealthStatusHealthy as i32;

            if let Some(ref cap) = capacity {
                if let Some(ref total) = cap.total {
                    obj_reg
                        .metrics
                        .insert("total_cpu_cores".to_string(), total.cpu_cores);
                    obj_reg
                        .metrics
                        .insert("total_memory_bytes".to_string(), total.memory_bytes as f64);
                }
            }

            object_registry.register(ctx, obj_reg).await.map_err(
                |e| -> Box<dyn std::error::Error + Send + Sync> { format!("{}", e).into() },
            )?;
        }
        Ok(())
    }

    pub(super) async fn system_registry_context_for(
        service_locator: &Arc<RwLock<Option<Arc<dyn ServiceLocator>>>>,
        cluster: Option<&str>,
    ) -> RequestContext {
        let local_cluster = Self::local_cluster_name(service_locator).await;
        let effective_cluster = cluster
            .map(str::to_string)
            .filter(|value| !value.is_empty())
            .or({
                if local_cluster.is_empty() {
                    None
                } else {
                    Some(local_cluster)
                }
            });

        let sl_guard = service_locator.read().await;
        let service_locator = sl_guard.as_ref().cloned();
        drop(sl_guard);

        match service_locator {
            Some(service_locator) => {
                if let Some(cluster) = effective_cluster {
                    service_locator
                        .request_context_for_system_operations_with_namespace(cluster)
                        .await
                } else {
                    service_locator
                        .request_context_for_system_operations()
                        .await
                }
            }
            // system-scope: node registrations are cluster-wide (empty tenant); this is the
            // context for membership writes when no service locator is attached.
            None => RequestContext::new_without_auth(
                String::new(),
                effective_cluster.unwrap_or_default(),
            )
            .with_admin(true),
        }
    }

    /// The namespace under which `node_id` is stored in the ObjectRegistry.
    ///
    /// `register_node` writes nodes via `system_registry_context(cluster)`, which may differ from
    /// the caller's cluster (for example `_unknown_` nodes have no cluster capability and register
    /// under an empty namespace). `discover` with an admin and empty tenant skips namespace
    /// filtering, so the registration is found whatever namespace it was stored under.
    pub(super) async fn stored_namespace_of(
        object_registry: &Arc<dyn ObjectRegistry>,
        node_id: &str,
    ) -> String {
        // system-scope: finds a node registration of any tenant and namespace for membership
        // reconciliation.
        let admin_ctx =
            RequestContext::new_without_auth(String::new(), String::new()).with_admin(true);
        match object_registry
            .discover(
                &admin_ctx,
                DiscoverOptions {
                    object_type: Some(ObjectType::ObjectTypeNode),
                    limit: plexspaces_common::MAX_PAGE_SIZE,
                    ..Default::default()
                },
            )
            .await
        {
            Ok(registrations) => registrations
                .iter()
                .find(|r| {
                    r.object_id == node_id
                        && plexspaces_actor::object_registrations::is_system_node_row(r)
                })
                .map(|r| r.namespace.clone())
                .unwrap_or_default(),
            Err(_) => String::new(),
        }
    }

    pub(super) async fn unregister_discovered_node(
        cache: &Arc<RwLock<HashMap<String, CachedNodeRegistration>>>,
        swim: &Arc<SwimProtocol>,
        object_registry: &Arc<dyn ObjectRegistry>,
        _service_locator: &Arc<RwLock<Option<Arc<dyn ServiceLocator>>>>,
        node_id: &str,
        _cluster_name: Option<&str>,
    ) {
        if Self::is_unknown_node_id(node_id) {
            swim.remove_member_silently(node_id).await;
        } else {
            swim.declare_dead(node_id).await;
        }
        let mut cache_guard = cache.write().await;
        cache_guard.remove(node_id);
        drop(cache_guard);

        // Resolve the actual namespace under which this node was stored in ObjectRegistry.
        let stored_namespace = Self::stored_namespace_of(object_registry, node_id).await;

        // system-scope: node registrations are cluster-wide (empty tenant); the namespace is the
        // row's stored one. Probe reconciliation serves no request.
        let unregister_ctx =
            RequestContext::new_without_auth(String::new(), stored_namespace).with_admin(true);

        Self::cascade_node_death(object_registry, node_id).await;

        if let Err(e) = object_registry
            .unregister(&unregister_ctx, ObjectType::ObjectTypeNode, node_id)
            .await
        {
            let msg = e.to_string().to_lowercase();
            if !msg.contains("not found") && !msg.contains("does not exist") {
                warn!(
                    node_id = %node_id,
                    error = %e,
                    "Failed to unregister node during probe reconciliation"
                );
            }
        }
    }

    /// Cascade: mark all objects on the dead node as DEAD, whatever their tenant or namespace:
    /// a node's death is node-wide, so this runs in the system scope.
    async fn cascade_node_death(object_registry: &Arc<dyn ObjectRegistry>, node_id: &str) {
        match object_registry
            // system-scope: a node's death is node-wide, across tenants and namespaces.
            .mark_objects_dead_by_node(&RequestContext::system_admin(), node_id)
            .await
        {
            Ok(count) if count > 0 => {
                tracing::info!(
                    node_id = %node_id,
                    count = %count,
                    "Cascaded node death to registered objects (probe reconciliation)"
                );
            }
            Err(e) => {
                tracing::warn!(
                    node_id = %node_id,
                    error = %e,
                    "Failed to cascade node death (probe reconciliation)"
                );
            }
            _ => {}
        }
    }

    pub(super) async fn local_cluster_name(
        service_locator: &Arc<RwLock<Option<Arc<dyn ServiceLocator>>>>,
    ) -> String {
        let sl_guard = service_locator.read().await;
        let service_locator = sl_guard.as_ref().cloned();
        drop(sl_guard);

        match service_locator {
            Some(sl) => sl
                .get_node_config()
                .await
                .map(|cfg| cfg.cluster_name)
                .unwrap_or_default(),
            None => String::new(),
        }
    }

    pub(super) async fn system_registry_context(&self, cluster: Option<&str>) -> RequestContext {
        Self::system_registry_context_for(&self.service_locator, cluster).await
    }

    /// Perform DB operation with exponential backoff and jitter
    pub(super) async fn with_db_backoff<T, F, Fut>(
        &self,
        operation_name: &str,
        operation: F,
    ) -> Result<T, Box<dyn std::error::Error + Send + Sync>>
    where
        F: Fn() -> Fut,
        Fut: std::future::Future<Output = Result<T, Box<dyn std::error::Error + Send + Sync>>>,
    {
        let mut backoff = ExponentialBackoff::with_params(
            self.config.db_backoff_base,
            self.config.db_backoff_cap,
            self.config.db_max_attempts,
        );

        loop {
            match operation().await {
                Ok(result) => {
                    if backoff.attempts() > 0 {
                        debug!(
                            "DB operation '{}' succeeded after {} attempts",
                            operation_name,
                            backoff.attempts()
                        );
                    }
                    return Ok(result);
                }
                Err(e) => {
                    self.db_failures.fetch_add(1, Ordering::Relaxed);

                    match backoff.next_backoff() {
                        Some(delay) => {
                            warn!(
                                "DB operation '{}' failed (attempt {}): {}. Retrying in {:?}",
                                operation_name,
                                backoff.attempts(),
                                e,
                                delay
                            );
                            tokio::time::sleep(delay).await;
                        }
                        None => {
                            error!(
                                "DB operation '{}' failed after {} attempts: {}",
                                operation_name,
                                backoff.attempts(),
                                e
                            );
                            metrics::counter!("plexspaces_node_registry_db_exhausted").increment(1);
                            return Err(e);
                        }
                    }
                }
            }
        }
    }

    /// Syncs local state with the database
    pub(super) async fn sync_with_db(
        &self,
        _ctx: &RequestContext,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        if !self.config.use_shared_db {
            return Ok(());
        }

        let object_registry = self.object_registry.clone();
        let system_ctx = self.system_registry_context(None).await;

        let registrations = self
            .with_db_backoff("sync_discover", || {
                let registry = object_registry.clone();
                let ctx = system_ctx.clone();
                async move {
                    registry
                        .discover(
                            &ctx,
                            DiscoverOptions {
                                object_type: Some(ObjectType::ObjectTypeNode),
                                limit: plexspaces_common::MAX_PAGE_SIZE,
                                ..Default::default()
                            },
                        )
                        .await
                        .map_err(|e| format!("{}", e).into())
                }
            })
            .await?;

        // Merge DB state with SWIM state
        // A NODE row of a tenant is not a node (it names no address this node may dial).
        for obj_reg in registrations
            .into_iter()
            .filter(plexspaces_actor::object_registrations::is_system_node_row)
            .filter(|obj_reg| !Self::is_full_row_with_thin_id(obj_reg))
        {
            let node_reg = Self::to_node_registration(&obj_reg);

            // Update cache
            self.update_cache(&node_reg.node_id, node_reg.clone()).await;

            // Update SWIM if node is not already known with higher incarnation
            if let Some(_existing) = self.swim.get_member(&obj_reg.object_id).await {
                // DB doesn't have incarnation, so only update if SWIM doesn't know this node
                continue;
            }

            self.swim
                .upsert_member(Self::swim_member_from_db(&obj_reg, &node_reg))
                .await;
        }

        Ok(())
    }

    pub(super) fn swim_member_from_db(
        obj_reg: &plexspaces_proto::object_registry::v1::ObjectRegistration,
        node_reg: &NodeRegistration,
    ) -> SwimMember {
        let mut member = SwimMember::new(obj_reg.object_id.clone(), obj_reg.grpc_address.clone());
        member.metadata = node_reg.capabilities.clone();
        // Re-apply the thin-node marker so the SWIM intermediary filter survives
        // a reap + re-sync cycle (the marker is not persisted in capabilities).
        if node_reg.node_role == plexspaces_proto::node::v1::NodeRole::NodeRoleThin as i32 {
            member.metadata.insert(
                SWIM_NODE_TYPE_KEY.to_string(),
                SWIM_NODE_TYPE_THIN.to_string(),
            );
        }
        member
    }
}
