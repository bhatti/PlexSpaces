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

//! Reading the membership: looking one node up and listing the nodes, from the cache, SWIM,
//! the ObjectRegistry and the connected thin nodes.

use std::collections::HashMap;

use tracing::warn;

use plexspaces_actor::RequestContext;
use plexspaces_proto::node::v1::NodeRegistration;
use plexspaces_proto::object_registry::v1::ObjectRegistration;

use super::registry::NodeRegistry;
use super::swim::SwimMember;
use crate::node_address::canonical_node_address_key;

type RegistryResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// Nodes fetched per page by [`list_registered_nodes`].
const LIST_NODES_PAGE_SIZE: u32 = 1000;

/// Every node `registry` lists for `ctx`, fetched page by page so a large cluster is not
/// silently truncated.
pub async fn list_registered_nodes(
    registry: &dyn plexspaces_actor::NodeRegistryTrait,
    ctx: &RequestContext,
) -> RegistryResult<Vec<NodeRegistration>> {
    list_all_nodes(registry, ctx, LIST_NODES_PAGE_SIZE).await
}

/// [`list_registered_nodes`] with the page size chosen by the caller.
pub(super) async fn list_all_nodes(
    registry: &dyn plexspaces_actor::NodeRegistryTrait,
    ctx: &RequestContext,
    page_size: u32,
) -> RegistryResult<Vec<NodeRegistration>> {
    let mut all = Vec::new();
    let mut page_token = String::new();
    loop {
        let (page, next_page_token) = registry
            .list_nodes(ctx, None, page_size, &page_token)
            .await?;
        all.extend(page);
        if next_page_token.is_empty() {
            return Ok(all);
        }
        page_token = next_page_token;
    }
}

impl NodeRegistry {
    pub(super) async fn lookup_node_impl(
        &self,
        target: &str,
    ) -> RegistryResult<Option<NodeRegistration>> {
        // Check cache by id first (authoritative for heartbeat and metadata). A thin node id
        // contains `:` and so also reads as an address; the id match must win over an address
        // match, which would answer from SWIM state without the registration's role.
        if let Some(registration) = self.get_from_cache(target).await {
            return Ok(Some(registration));
        }

        if Self::looks_like_address(target) {
            if let Some(registration) = self.lookup_cached_or_swim_by_address(target).await {
                return Ok(Some(registration));
            }
        }

        // Check SWIM for liveness. SWIM's last_probe_success reflects probe timing, not the
        // application-level heartbeat.
        let swim_active = self
            .swim
            .get_member(target)
            .await
            .map(|m| m.state.is_active())
            .unwrap_or(false);

        // Cache miss but SWIM knows it's alive — synthesize from SWIM state
        if swim_active {
            if let Some(member) = self.swim.get_member(target).await {
                let node_reg = self.swim_member_to_node_registration(&member);
                return Ok(Some(node_reg));
            }
        }

        // If SWIM explicitly knows this node as dead/left, it was intentionally removed —
        // do not resurrect it from ObjectRegistry. Only catches declare_dead (concrete nodes);
        // remove_member_silently (unknown nodes) deletes the entry entirely — those are cleaned
        // from ObjectRegistry by unregister_discovered_node which resolves the stored namespace.
        if let Some(member) = self.swim.get_member(target).await {
            if !member.state.is_active() {
                return Ok(None);
            }
        }

        self.lookup_node_in_registry_and_adopt(target).await
    }

    /// Cache miss and SWIM doesn't know about this node — check ObjectRegistry.
    /// This keeps lookup_node consistent with list_nodes which also consults ObjectRegistry
    /// regardless of shared-db mode. In shared-db mode use backoff for transient DB errors;
    /// in non-shared-db mode the ObjectRegistry is local so a single attempt suffices.
    /// A node found there is cached and added to SWIM.
    async fn lookup_node_in_registry_and_adopt(
        &self,
        target: &str,
    ) -> RegistryResult<Option<NodeRegistration>> {
        let system_ctx = self.system_registry_context(None).await;
        let result: RegistryResult<Option<ObjectRegistration>> = if self.config.use_shared_db {
            let object_registry = self.object_registry.clone();
            let target_owned = target.to_string();
            let ctx_clone = system_ctx.clone();

            self.with_db_backoff("lookup", || {
                let registry = object_registry.clone();
                let ctx = ctx_clone.clone();
                let lookup_target = target_owned.clone();
                async move {
                    Self::lookup_node_in_object_registry(&registry, &ctx, &lookup_target).await
                }
            })
            .await
        } else {
            Self::lookup_node_in_object_registry(&self.object_registry, &system_ctx, target).await
        };

        match result {
            Ok(Some(obj_reg)) => {
                let node_reg = Self::to_node_registration(&obj_reg);
                self.update_cache(node_reg.node_id.as_str(), node_reg.clone())
                    .await;

                let mut member =
                    SwimMember::new(obj_reg.object_id.clone(), obj_reg.grpc_address.clone());
                member.metadata = node_reg.capabilities.clone();
                self.swim.upsert_member(member).await;

                Ok(Some(node_reg))
            }
            Ok(None) => Ok(None),
            Err(e) => {
                warn!(
                    "ObjectRegistry lookup failed, returning cache-only result: {}",
                    e
                );
                Ok(None)
            }
        }
    }

    pub(super) async fn list_nodes_impl(
        &self,
        ctx: &RequestContext,
        cluster: Option<&str>,
        page_size: u32,
        page_token: &str,
    ) -> RegistryResult<(Vec<NodeRegistration>, String)> {
        let local_cluster = Self::local_cluster_name(&self.service_locator).await;
        let cluster_filter = cluster.or({
            if local_cluster.is_empty() {
                None
            } else {
                Some(local_cluster.as_str())
            }
        });

        let mut nodes_by_id: HashMap<String, NodeRegistration> = HashMap::new();
        if self.config.use_shared_db {
            self.sync_with_db(ctx).await?;
            // In shared-DB mode the object registry is the authoritative membership view.
            // SWIM still drives liveness reconciliation, but list_nodes must not surface
            // nodes that are absent or stale in the backing registry.
            for registration in self
                .recent_node_registrations_from_registry(cluster_filter)
                .await?
            {
                nodes_by_id
                    .entry(registration.node_id.clone())
                    .or_insert(registration);
            }
        } else {
            self.collect_local_nodes(cluster_filter, &mut nodes_by_id).await;
        }

        self.merge_connected_thin_nodes(&mut nodes_by_id).await;

        let mut nodes: Vec<NodeRegistration> = Self::dedupe_by_address(nodes_by_id);
        nodes.sort_by(|left, right| left.node_id.cmp(&right.node_id));

        // The token is the last node id of the previous page: ids are sorted, so the next page
        // starts after it and stays stable while nodes join or leave between pages.
        if !page_token.is_empty() {
            nodes.retain(|node| node.node_id.as_str() > page_token);
        }
        let limit = if page_size > 0 {
            page_size as usize
        } else {
            nodes.len()
        };
        let has_more = nodes.len() > limit;
        let result: Vec<NodeRegistration> = nodes.into_iter().take(limit).collect();
        let next_page_token = match result.last() {
            Some(last) if has_more => last.node_id.clone(),
            _ => String::new(),
        };

        Ok((result, next_page_token))
    }

    /// Membership without a shared database: the active SWIM members, then the cache, then the
    /// ObjectRegistry for nodes gossip has not reached yet.
    async fn collect_local_nodes(
        &self,
        cluster_filter: Option<&str>,
        nodes_by_id: &mut HashMap<String, NodeRegistration>,
    ) {
        nodes_by_id.extend(
            self.swim
                .active_members()
                .await
                .into_iter()
                .filter_map(|member| {
                    if let Some(cluster_name) = cluster_filter {
                        if member.metadata.get("cluster") != Some(&cluster_name.to_string()) {
                            return None;
                        }
                    }
                    let registration = self.swim_member_to_node_registration(&member);
                    Some((registration.node_id.clone(), registration))
                }),
        );

        self.evict_expired().await;
        let cache = self.cache.read().await;
        for entry in cache
            .values()
            .filter(|entry| !entry.is_expired())
            .filter(|entry| {
                cluster_filter.is_none_or(|cluster_name| {
                    entry.registration.capabilities.get("cluster")
                        == Some(&cluster_name.to_string())
                })
            })
        {
            nodes_by_id
                .entry(entry.registration.node_id.clone())
                .or_insert_with(|| entry.registration.clone());
        }
        drop(cache);

        // ObjectRegistry is the authoritative membership record: every node writes itself
        // there at startup. Merge those registrations so nodes that are not yet reachable
        // via SWIM gossip (e.g. during bootstrap or network partition recovery) still appear
        // in the dashboard. Cache entries take precedence; ObjectRegistry fills the gaps.
        if let Ok(registry_nodes) = self
            .recent_node_registrations_from_registry(cluster_filter)
            .await
        {
            for registration in registry_nodes {
                nodes_by_id
                    .entry(registration.node_id.clone())
                    .or_insert(registration);
            }
        }
    }

    /// Merge currently-connected thin nodes from WsRegistry.
    ///
    /// Thin nodes skip the SQLite heartbeat path (see send_heartbeat), so their
    /// ObjectRegistry entries are never updated after initial registration and will
    /// eventually fall below the recent_node_registrations_from_registry recency
    /// window. SWIM entries persist until gossip declares them Dead, but a
    /// standalone (non-clustered) node has gossip disabled so SWIM entries live
    /// forever — the correct liveness signal is the open WS socket.
    ///
    /// WsRegistry.list_thin_nodes() returns only currently-connected node IDs.
    /// We synthesise a minimal NodeRegistration for each and insert it into
    /// nodes_by_id so the result is always authoritative for thin clients.
    /// Any richer registration data already in the map (from SWIM/cache/ObjectRegistry)
    /// takes precedence via `or_insert` semantics.
    async fn merge_connected_thin_nodes(
        &self,
        nodes_by_id: &mut HashMap<String, NodeRegistration>,
    ) {
        let sl_guard = self.service_locator.read().await;
        if let Some(ref sl) = *sl_guard {
            if let Some(ws_reg) = sl.get_ws_registry().await {
                for node_id in ws_reg.list_thin_nodes().await {
                    nodes_by_id.entry(node_id.clone()).or_insert_with(|| {
                        NodeRegistration {
                            node_id: node_id.clone(),
                            // Thin nodes have no inbound gRPC address; use the ws:// URI
                            // that register_node writes so address-dedup logic stays consistent.
                            node_address: super::thin_node_address(&node_id),
                            node_role: plexspaces_proto::node::v1::NodeRole::NodeRoleThin as i32,
                            ..Default::default()
                        }
                    });
                }
            }
        }
    }

    /// One registration per canonical address; a placeholder `_unknown_` id gives way to a real id.
    fn dedupe_by_address(
        nodes_by_id: HashMap<String, NodeRegistration>,
    ) -> Vec<NodeRegistration> {
        let mut nodes_by_address: HashMap<String, NodeRegistration> = HashMap::new();
        for registration in nodes_by_id.into_values() {
            let address_key = canonical_node_address_key(&registration.node_address);
            match nodes_by_address.get_mut(&address_key) {
                Some(existing) => {
                    let existing_unknown = Self::is_unknown_node_id(&existing.node_id);
                    let registration_unknown = Self::is_unknown_node_id(&registration.node_id);
                    if existing_unknown && !registration_unknown {
                        *existing = registration;
                    }
                }
                None => {
                    nodes_by_address.insert(address_key, registration);
                }
            }
        }
        nodes_by_address.into_values().collect()
    }
}
