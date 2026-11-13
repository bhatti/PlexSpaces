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

//! Changing the membership: registering and unregistering nodes, heartbeats, and starting and
//! stopping the gossip protocol.

use std::sync::atomic::Ordering;

use tracing::{debug, info, trace, warn, Level};

use plexspaces_actor::{RequestContext, RequestContextExt};
use plexspaces_proto::node::v1::{NodeCapacity, NodeRegistration};
use plexspaces_proto::object_registry::v1::ObjectType;

use super::config::{SWIM_NODE_TYPE_KEY, SWIM_NODE_TYPE_THIN};
use super::registry::NodeRegistry;
use super::swim::SwimMember;

type RegistryResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

impl NodeRegistry {
    pub(super) async fn register_node_impl(
        &self,
        registration: NodeRegistration,
    ) -> RegistryResult<()> {
        let node_id = registration.node_id.clone();

        // Thin nodes (WS-only) have no gRPC address; skip address-based deduplication
        // since `canonical_node_address_key("")` would collide all addressless thin nodes.
        let is_thin =
            registration.node_role == plexspaces_proto::node::v1::NodeRole::NodeRoleThin as i32;
        if !is_thin
            && !self
                .reconcile_local_registration_aliases(&registration)
                .await?
        {
            return Ok(());
        }

        // Update SWIM first (immediate local update)
        self.swim
            .upsert_member(Self::swim_member_of(&registration))
            .await;

        // Update cache
        self.update_cache(&node_id, registration.clone()).await;

        self.persist_registration(&registration, is_thin).await;

        if tracing::enabled!(Level::TRACE) {
            trace!(node_id = %node_id, "Registered node");
        }
        metrics::counter!("plexspaces_node_registry_registrations_total").increment(1);

        Ok(())
    }

    /// Writes the registration to the ObjectRegistry; a failure is logged, not propagated.
    async fn persist_registration(&self, registration: &NodeRegistration, is_thin: bool) {
        let node_id = &registration.node_id;
        let registry_ctx = self
            .system_registry_context(
                registration
                    .capabilities
                    .get("cluster")
                    .map(|value| value.as_str()),
            )
            .await;
        // Thin nodes have no real gRPC address; synthesise one so ObjectRegistry's
        // non-empty grpc_address requirement is satisfied.  The address is never dialed.
        let reg_for_persist = if is_thin && registration.node_address.is_empty() {
            let mut r = registration.clone();
            r.node_address = super::thin_node_address(node_id);
            r
        } else {
            registration.clone()
        };
        if let Err(e) = Self::persist_node_registration_with_registry(
            &self.object_registry,
            self.clock.as_ref(),
            &registry_ctx,
            &reg_for_persist,
        )
        .await
        {
            warn!(
                "Failed to register node {} in ObjectRegistry: {}",
                node_id, e
            );
        }
    }

    /// The SWIM member for a registration, with its capabilities as metadata.
    fn swim_member_of(registration: &NodeRegistration) -> SwimMember {
        let mut member = SwimMember::new(
            registration.node_id.clone(),
            registration.node_address.clone(),
        );
        for (k, v) in &registration.capabilities {
            member.metadata.insert(k.clone(), v.clone());
        }
        // Mirror node_role into metadata so SWIM intermediary selection can exclude thin nodes.
        // Thin nodes have no inbound gRPC so they cannot relay indirect pings.
        if registration.node_role == plexspaces_proto::node::v1::NodeRole::NodeRoleThin as i32 {
            member.metadata.insert(
                SWIM_NODE_TYPE_KEY.to_string(),
                SWIM_NODE_TYPE_THIN.to_string(),
            );
        }
        member
    }

    pub(super) async fn unregister_node_impl(&self, node_id: &str) -> RegistryResult<()> {
        // Update SWIM - mark as left
        self.swim.declare_dead(node_id).await;

        // Remove from cache
        self.remove_from_cache(node_id).await;

        // Resolve the namespace under which this node is stored in ObjectRegistry.
        // register_node writes nodes via system_registry_context(cluster), so a clustered node
        // is stored under namespace=<cluster_name> while unclustered/thin nodes use namespace="".
        // The admin scan (empty tenant = cross-tenant) finds the stored namespace without knowing
        // the cluster name at call time. This mirrors the logic in unregister_discovered_node.
        let stored_namespace = Self::stored_namespace_of(&self.object_registry, node_id).await;
        // system-scope: node registrations are cluster-wide (empty tenant) and this runs on
        // membership events, not for a caller; the namespace is the row's stored one.
        let registry_ctx =
            RequestContext::new_without_auth(String::new(), stored_namespace).with_admin(true);

        // Cascade: mark all objects on the dead node as DEAD before removing the node itself,
        // whatever their tenant or namespace.
        match self
            .object_registry
            // system-scope: a node's death is node-wide, across tenants and namespaces.
            .mark_objects_dead_by_node(&RequestContext::system_admin(), node_id)
            .await
        {
            Ok(count) if count > 0 => {
                info!(
                    node_id = %node_id,
                    count = %count,
                    "Cascaded node death to registered objects"
                );
            }
            Err(e) => {
                warn!(
                    node_id = %node_id,
                    error = %e,
                    "Failed to cascade node death to objects"
                );
            }
            _ => {}
        }

        if let Err(e) = self
            .object_registry
            .unregister(&registry_ctx, ObjectType::ObjectTypeNode, node_id)
            .await
        {
            let msg = e.to_string();
            if !msg.contains("not found") && !msg.contains("NotFound") {
                warn!(
                    "Failed to unregister node {} from ObjectRegistry: {}",
                    node_id, e
                );
            }
        }

        info!("Unregistered node: {}", node_id);
        metrics::counter!("plexspaces_node_registry_unregistrations_total").increment(1);

        Ok(())
    }

    pub(super) async fn send_heartbeat_impl(
        &self,
        node_id: &str,
        capacity: Option<NodeCapacity>,
    ) -> RegistryResult<()> {
        let heartbeat_timestamp = Self::now_timestamp(self.clock.as_ref());

        // Update SWIM member status
        if let Some(mut member) = self.swim.get_member(node_id).await {
            member.record_probe_success();
            self.swim.upsert_member(member).await;
        }

        {
            let mut cache = self.cache.write().await;
            if let Some(entry) = cache.get_mut(node_id) {
                entry.registration.last_heartbeat = Some(heartbeat_timestamp);
            }
        }

        // Thin nodes (WS-only) must not write SQLite on every heartbeat.
        //
        // At 100k thin-node connections × 1 heartbeat/5 s = 20k SQLite writes/s, all
        // serialised through a pool of max_connections=1.  Thin-node liveness is
        // authoritatively tracked by WsRegistry (open socket ↔ alive); the ObjectRegistry
        // heartbeat timestamp is only used by the node's stale-registration scan to evict *full*
        // nodes that silently disappear.  Thin nodes are cleaned up when their WS socket
        // closes (unregister_node is called from ws_routes.rs on every disconnect), so
        // the SQLite heartbeat path adds no safety for them — only throughput cost.
        let is_thin_node = self
            .swim
            .get_member(node_id)
            .await
            .map(|m| {
                m.metadata.get(SWIM_NODE_TYPE_KEY).map(|s| s.as_str())
                    == Some(SWIM_NODE_TYPE_THIN)
            })
            .unwrap_or(false);

        if !is_thin_node {
            // Full nodes: always refresh the ObjectRegistry heartbeat so
            // the stale-registration scan does not mark them Dead.
            self.refresh_registry_heartbeat(node_id, heartbeat_timestamp, capacity)
                .await;
        }

        metrics::counter!("plexspaces_node_registry_heartbeats_total").increment(1);
        Ok(())
    }

    /// Refreshes the node's ObjectRegistry heartbeat (with backoff against a shared database);
    /// a failure is not critical, the next heartbeat tries again.
    async fn refresh_registry_heartbeat(
        &self,
        node_id: &str,
        heartbeat_timestamp: prost_types::Timestamp,
        capacity: Option<NodeCapacity>,
    ) {
        let object_registry = self.object_registry.clone();
        let node_id_owned = node_id.to_string();
        let capacity_clone = capacity.clone();
        let heartbeat_timestamp_clone = heartbeat_timestamp;
        let system_ctx = self.system_registry_context(None).await;

        let refresh_result = if self.config.use_shared_db {
            self.with_db_backoff("heartbeat", || {
                let registry = object_registry.clone();
                let ctx = system_ctx.clone();
                let nid = node_id_owned.clone();
                let cap = capacity_clone.clone();
                let ts = heartbeat_timestamp_clone;
                async move {
                    Self::refresh_node_heartbeat_in_registry(&registry, &ctx, &nid, ts, cap).await
                }
            })
            .await
        } else {
            Self::refresh_node_heartbeat_in_registry(
                &object_registry,
                &system_ctx,
                &node_id_owned,
                heartbeat_timestamp_clone,
                capacity_clone,
            )
            .await
        };

        if let Err(e) = refresh_result {
            if tracing::enabled!(tracing::Level::DEBUG) {
                debug!(
                    "Heartbeat ObjectRegistry update failed (non-critical): {}",
                    e
                );
            }
        }
    }

    pub(super) fn start_gossip_protocol_impl(&self) {
        if !self.config.gossip_enabled {
            info!("SWIM gossip protocol is disabled");
            return;
        }

        if self.running.swap(true, Ordering::SeqCst) {
            warn!("SWIM gossip protocol already running");
            return;
        }

        let swim = self.swim.clone();
        let cache = self.cache.clone();
        let cache_ttl = self.config.cache_ttl;
        let object_registry = self.object_registry.clone();
        let clock = self.clock.clone();
        let service_locator = self.service_locator.clone();
        let running = self.running.clone();
        let config = self.config.swim_config.clone();

        tokio::spawn(async move {
            Self::run_swim_loop(
                swim,
                cache,
                cache_ttl,
                object_registry,
                clock,
                service_locator,
                running,
                config,
            )
            .await;
        });
    }

    pub(super) fn stop_gossip_protocol_impl(&self) {
        if self.running.swap(false, Ordering::SeqCst) {
            info!("Stopping SWIM gossip protocol");
            self.swim.stop();
        }
    }
}
