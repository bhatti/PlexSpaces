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

//! [`NodeRegistryTrait`] for [`NodeRegistry`]: a routing table over the `lookup` and `lifecycle`
//! modules.

use std::sync::atomic::Ordering;
use std::time::Duration;

use async_trait::async_trait;

use plexspaces_actor::{NodeRegistryTrait, RequestContext, RequestContextExt};
use plexspaces_common::is_thin_node_id;
use plexspaces_proto::node::v1::{NodeCapacity, NodeRegistration};

use super::ownership::{
    context_owns_node, require_may_register, require_owner, CLUSTER_CAPABILITY,
};
use super::registry::NodeRegistry;

#[async_trait]
impl NodeRegistryTrait for NodeRegistry {
    async fn lookup_node(
        &self,
        ctx: &RequestContext,
        target: &str,
    ) -> Result<Option<NodeRegistration>, Box<dyn std::error::Error + Send + Sync>> {
        // Another tenant's thin node is not found, whether named by id or by its address (an
        // address-form target resolves to the row, so the row's id is checked too).
        if is_thin_node_id(target) && !context_owns_node(ctx, target) {
            return Ok(None);
        }
        let found = self.lookup_node_impl(target).await?;
        Ok(found
            .filter(|row| !is_thin_node_id(&row.node_id) || context_owns_node(ctx, &row.node_id)))
    }

    async fn register_node(
        &self,
        ctx: &RequestContext,
        mut registration: NodeRegistration,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        require_may_register(ctx, &registration)?;
        if !ctx.is_system_admin() {
            // A tenant's node never names the cluster whose namespace it is stored under.
            registration.capabilities.remove(CLUSTER_CAPABILITY);
        }
        self.register_node_impl(registration).await
    }

    async fn unregister_node(
        &self,
        ctx: &RequestContext,
        node_id: &str,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        require_owner(ctx, node_id)?;
        self.unregister_node_impl(node_id).await
    }

    async fn list_nodes(
        &self,
        ctx: &RequestContext,
        cluster: Option<&str>,
        page_size: u32,
        page_token: &str,
    ) -> Result<(Vec<NodeRegistration>, String), Box<dyn std::error::Error + Send + Sync>> {
        self.list_nodes_impl(ctx, cluster, page_size, page_token)
            .await
    }

    async fn send_heartbeat(
        &self,
        ctx: &RequestContext,
        node_id: &str,
        capacity: Option<NodeCapacity>,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        require_owner(ctx, node_id)?;
        self.send_heartbeat_impl(node_id, capacity).await
    }

    fn start_gossip_protocol(&self) {
        self.start_gossip_protocol_impl();
    }

    async fn stop_gossip_protocol(&self) {
        self.stop_gossip_protocol_impl().await;
    }

    fn is_gossip_running(&self) -> bool {
        self.gossip_loop
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
            .is_some_and(|running| !running.task.is_finished())
    }

    async fn kickoff_seed_reconcile_ping(
        &self,
        node_id: String,
        node_address: String,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.track_seed_target(&node_id, &node_address).await;
        self.kickoff_seed_reconcile_ping_background(node_id, node_address);
        Ok(())
    }

    async fn cache_stats(&self) -> (usize, usize, Duration) {
        let cache = self.cache.read().await;
        let cache_size = cache.len();
        let hits = self.cache_hits.load(Ordering::Relaxed) as usize;
        (cache_size, hits, self.config.cache_ttl)
    }
}
