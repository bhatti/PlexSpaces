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

//! Node connectivity (Erlang-style `net_adm:ping` / `erlang:disconnect_node`): the
//! `ConnectNodes` / `DisconnectNodes` RPCs and the seed-node connection logic shared with node
//! startup through [`NodeConnectivity`].

use std::collections::HashMap;
use std::time::{Duration, SystemTime};
// The tokio clock is the real clock in production; tests pause and advance it.
use tokio::time::Instant;

use prost_types::Timestamp;
use tonic::{Request, Response, Status};
use tracing::{debug, info, trace, warn};

use plexspaces_actor::{ConnectNodesResult, NodeConnectivity, NodeRegistryTrait, RequestContext};
use plexspaces_proto::node::v1::{
    node_service_client::NodeServiceClient, ConnectNodesRequest, ConnectNodesResponse,
    DisconnectNodesRequest, DisconnectNodesResponse, NodeRegistration, NodeStatus, PingRequest,
};

use plexspaces_service_traits::NodeTransportClient;

use super::service::NodeServiceImpl;
use crate::node_address::{
    canonical_node_address_key, dialable_node_address, node_addresses_equivalent,
};

/// A seed registered under a placeholder node id, waiting for its reachability probe.
struct PlaceholderSeed {
    /// The entry as the caller wrote it; the key in the `failed` map.
    entry: String,
    node_id: String,
    node_address: String,
}

/// Why a seed's reachability probe failed.
struct ProbeFailure {
    /// Closed `reason` label of `plexspaces_node_connect_failures_total`.
    reason: &'static str,
    /// Text reported to the caller in the `failed` map.
    text: String,
}

impl NodeServiceImpl {
    pub(super) const UNKNOWN_NODE_ID_PREFIX: &'static str = "_unknown_";

    /// Default timeout for connect: 1s per address, min 5s, max 5min.
    const CONNECT_TIMEOUT_MIN_SECS: u64 = 5;
    const CONNECT_TIMEOUT_MAX_SECS: u64 = 300;
    const CONNECT_TIMEOUT_SECS_PER_ADDRESS: u64 = 1;
    /// How much longer than the connect timeout the transport may take for one ping.
    const TRANSPORT_DEADLINE_SLACK: Duration = Duration::from_secs(1);

    /// Connect to remote nodes (Erlang-style net_adm:ping)
    ///
    /// ## Purpose
    /// Establishes connections to remote nodes by address. For each address:
    /// 1. Attempts gRPC Ping to verify node is alive and get node_id
    /// 2. Registers node in NodeRegistry for SWIM protocol membership
    /// 3. SWIM protocol handles ongoing failure detection
    ///
    /// ## Semantics
    /// - Idempotent: connecting to already-connected node succeeds
    /// - Partial success: some connections may succeed while others fail
    /// - Returns map of successful connections (node_id -> address)
    pub(super) async fn connect_nodes_rpc(
        &self,
        request: Request<ConnectNodesRequest>,
    ) -> Result<Response<ConnectNodesResponse>, Status> {
        let _ctx = self.extract_context(&request).await?;
        let req = request.into_inner();
        let start_time = Instant::now();

        info!(
            addresses = ?req.node_addresses,
            cluster = %req.cluster,
            "ConnectNodes request received"
        );

        // Record metrics
        metrics::counter!(
            "plexspaces_node_connect_attempts_total",
            "node_id" => self.local_node_id.clone()
        )
        .increment(req.node_addresses.len() as u64);

        // Validate request
        if req.node_addresses.is_empty() {
            return Err(Status::invalid_argument(
                "At least one node address is required",
            ));
        }

        let timeout_secs = Self::requested_timeout_secs(req.timeout.as_ref());

        let result = self
            .connect_to_nodes_impl(req.node_addresses, timeout_secs)
            .await
            .map_err(Status::internal)?;

        let elapsed = start_time.elapsed();
        metrics::histogram!(
            "plexspaces_node_connect_duration_seconds",
            "node_id" => self.local_node_id.clone()
        )
        .record(elapsed.as_secs_f64());

        info!(
            connected_count = result.connected.len(),
            failed_count = result.failed.len(),
            elapsed_ms = elapsed.as_millis(),
            "ConnectNodes completed"
        );

        Ok(Response::new(ConnectNodesResponse {
            request_id: req.request_id.clone(),
            connected: result.connected,
            failed: result.failed,
            total_time: Some(prost_types::Duration {
                seconds: elapsed.as_secs() as i64,
                nanos: elapsed.subsec_nanos() as i32,
            }),
        }))
    }

    /// Disconnect from nodes (Erlang-style erlang:disconnect_node)
    ///
    /// ## Purpose
    /// Removes nodes from the local node's membership. The disconnected nodes:
    /// 1. Are marked as 'Left' in SWIM protocol
    /// 2. Are removed from NodeRegistry
    /// 3. Will no longer receive gossip or be probed
    ///
    /// ## Semantics
    /// - Idempotent: disconnecting from unknown node succeeds
    /// - Does NOT notify remote node (they will detect via SWIM timeout)
    /// - Partial success: some disconnections may succeed while others fail
    pub(super) async fn disconnect_nodes_rpc(
        &self,
        request: Request<DisconnectNodesRequest>,
    ) -> Result<Response<DisconnectNodesResponse>, Status> {
        let _caller = self.extract_context(&request).await?;
        let ctx = self.membership_context().await;
        let req = request.into_inner();

        info!(
            node_ids = ?req.node_ids,
            notify_remote = req.notify_remote,
            "DisconnectNodes request received"
        );

        // Record metrics
        metrics::counter!(
            "plexspaces_node_disconnect_attempts_total",
            "node_id" => self.local_node_id.clone()
        )
        .increment(req.node_ids.len() as u64);

        // Validate request
        if req.node_ids.is_empty() {
            return Err(Status::invalid_argument("At least one node_id is required"));
        }

        let node_registry = self.node_registry().await?;

        let mut disconnected: Vec<String> = Vec::new();
        let mut failed: HashMap<String, String> = HashMap::new();

        for node_id in req.node_ids {
            match self
                .disconnect_node(node_registry.as_ref(), &ctx, &node_id, req.notify_remote)
                .await
            {
                Ok(()) => disconnected.push(node_id),
                Err(error) => {
                    failed.insert(node_id, error);
                }
            }
        }

        info!(
            disconnected_count = disconnected.len(),
            failed_count = failed.len(),
            "DisconnectNodes completed"
        );

        Ok(Response::new(DisconnectNodesResponse {
            request_id: req.request_id.clone(),
            disconnected,
            failed,
        }))
    }

    /// Removes one node from the registry (a node that is already gone counts as success), after
    /// a best-effort notification to it when `notify_remote` is set.
    async fn disconnect_node(
        &self,
        node_registry: &dyn NodeRegistryTrait,
        ctx: &RequestContext,
        node_id: &str,
        notify_remote: bool,
    ) -> Result<(), String> {
        // Optionally notify remote node before disconnecting
        if notify_remote {
            // Look up node address first
            if let Ok(Some(node_info)) = node_registry.lookup_node(ctx, node_id).await {
                // Best-effort notification - don't fail if this doesn't work
                if let Err(e) = self.notify_disconnect(node_id, &node_info.node_address).await {
                    debug!(
                        node_id = %node_id,
                        error = %e,
                        "Failed to notify remote node of disconnect (continuing anyway)"
                    );
                }
            }
        }

        // Unregister from NodeRegistry
        match node_registry.unregister_node(ctx, node_id).await {
            Ok(()) => {
                info!(node_id = %node_id, "Successfully disconnected from node");
                self.count_disconnect_success();
                Ok(())
            }
            Err(e) => {
                // Check if it's a "not found" error - treat as success (idempotent)
                let error_str = e.to_string();
                if error_str.contains("not found") || error_str.contains("NotFound") {
                    info!(node_id = %node_id, "Node already disconnected (idempotent success)");
                    self.count_disconnect_success();
                    Ok(())
                } else {
                    warn!(node_id = %node_id, error = %e, "Failed to disconnect from node");
                    metrics::counter!(
                        "plexspaces_node_disconnect_failures_total",
                        "node_id" => self.local_node_id.clone()
                    )
                    .increment(1);
                    Err(e.to_string())
                }
            }
        }
    }

    fn count_disconnect_success(&self) {
        metrics::counter!(
            "plexspaces_node_disconnect_success_total",
            "node_id" => self.local_node_id.clone()
        )
        .increment(1);
    }

    async fn local_node_address_keys(&self) -> Vec<String> {
        let mut keys = Vec::new();
        let push_addr = |keys: &mut Vec<String>, addr: &str| {
            if !addr.is_empty() {
                keys.push(canonical_node_address_key(addr));
            }
        };
        if let Some(spec) = self.get_release_spec_internal().await {
            if let Some(node) = spec.node {
                push_addr(&mut keys, &node.listen_addr);
                push_addr(&mut keys, &node.grpc_address);
            }
        }
        if let Some(node_config) = self.service_locator.get_node_config().await {
            push_addr(&mut keys, &node_config.listen_addr);
            push_addr(&mut keys, &node_config.grpc_address);
        }
        keys.sort();
        keys.dedup();
        keys
    }

    fn unknown_node_id() -> String {
        format!("{}{}", Self::UNKNOWN_NODE_ID_PREFIX, ulid::Ulid::new())
    }

    pub(super) fn seeded_node_registration(&self, address: &str, cluster_name: &str) -> NodeRegistration {
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default();
        let mut capabilities = HashMap::new();
        if !cluster_name.is_empty() {
            capabilities.insert("cluster".to_string(), cluster_name.to_string());
        }

        NodeRegistration {
            node_role: 0,
            node_id: Self::unknown_node_id(),
            node_address: dialable_node_address(address),
            capabilities,
            status: NodeStatus::NodeStatusReady as i32,
            last_heartbeat: Some(Timestamp {
                seconds: now.as_secs() as i64,
                nanos: now.subsec_nanos() as i32,
            }),
            actor_count: 0,
            message_count: 0,
            error_count: 0,
            registered_at: Some(Timestamp {
                seconds: now.as_secs() as i64,
                nanos: now.subsec_nanos() as i32,
            }),
            resource_hints: None,
        }
    }

    /// Notify a remote node that we are disconnecting (best-effort)
    pub(super) async fn notify_disconnect(&self, node_id: &str, remote_address: &str) -> Result<(), String> {
        let connections = self
            .service_locator
            .get_grpc_connection_manager()
            .await
            .ok_or_else(|| "GrpcConnectionManager is not initialized".to_string())?;
        let channel = connections
            .get_node_service_connection(node_id, &dialable_node_address(remote_address))
            .await
            .map_err(|e| format!("Connection failed: {}", e))?;

        let mut client = plexspaces_actor::grpc_client!(NodeServiceClient, channel);

        // Send disconnect notification via a ping with special marker
        // In a full implementation, we might have a dedicated "leave" RPC
        let ping_request = PingRequest {
            request_id: ulid::Ulid::new().to_string(),
            source_node_id: self.local_node_id.to_string(),
            sequence_number: 0, // Special sequence number indicating disconnect
            updates: Vec::new(),
        };

        client
            .ping(plexspaces_actor::internal_request(ping_request))
            .await
            .map_err(|e| format!("Notification failed: {}", e))?;

        Ok(())
    }

    /// Helper: connect to a list of node addresses (gRPC addresses e.g. "localhost:8091").
    /// Timeout: 1s per address, min 5s, max 5min. Use for cluster_seed_nodes and ApplicationSpec.seed_nodes.
    pub async fn connect_to_node_addresses(
        &self,
        node_addresses: Vec<String>,
    ) -> Result<ConnectNodesResult, String> {
        let timeout_secs = Self::default_connect_timeout_secs(node_addresses.len());
        self.connect_to_nodes_impl(node_addresses, timeout_secs)
            .await
    }

    /// The connect timeout a request asks for, in whole seconds: 5s when it names none, a partial
    /// second rounded up (a 200ms request must not become a 0s one that fails every seed), a
    /// negative one as 0, and never more than the maximum connect timeout.
    pub(super) fn requested_timeout_secs(requested: Option<&prost_types::Duration>) -> u64 {
        let Some(requested) = requested else {
            return Self::CONNECT_TIMEOUT_MIN_SECS;
        };
        let whole = u64::try_from(requested.seconds).unwrap_or(0);
        let partial = u64::from(requested.seconds >= 0 && requested.nanos > 0);
        (whole + partial).min(Self::CONNECT_TIMEOUT_MAX_SECS)
    }

    /// 1s per address, clamped to the minimum and maximum connect timeout.
    fn default_connect_timeout_secs(address_count: usize) -> u64 {
        let n = address_count as u64;
        (n * Self::CONNECT_TIMEOUT_SECS_PER_ADDRESS).clamp(
            Self::CONNECT_TIMEOUT_MIN_SECS,
            Self::CONNECT_TIMEOUT_MAX_SECS,
        )
    }

    /// Lookup a node by address over every registered node (canonical key match: the scheme is
    /// ignored and loopback aliases are equal).
    async fn lookup_node_by_address(
        node_registry: &dyn NodeRegistryTrait,
        ctx: &RequestContext,
        address: &str,
    ) -> Result<Option<NodeRegistration>, Box<dyn std::error::Error + Send + Sync>> {
        let normalized_address = dialable_node_address(address);
        let nodes = plexspaces_actor::list_all_nodes(node_registry, ctx, None).await?;
        for reg in nodes {
            if node_addresses_equivalent(&reg.node_address, &normalized_address) {
                return Ok(Some(reg));
            }
        }
        Ok(None)
    }

    /// The cluster this node belongs to: the release spec's, else the one configured at
    /// construction, else the node config's.
    async fn effective_local_cluster(&self) -> String {
        let mut effective_local_cluster = self
            .release_spec
            .read()
            .await
            .as_ref()
            .and_then(|s| s.node.as_ref())
            .map(|n| n.cluster_name.clone())
            .unwrap_or_else(|| self.local_cluster.clone());
        if effective_local_cluster.is_empty() {
            if let Some(cfg) = self.service_locator.get_node_config().await {
                if !cfg.cluster_name.is_empty() {
                    effective_local_cluster = cfg.cluster_name;
                }
            }
        }
        effective_local_cluster
    }

    /// Internal implementation for connecting to node addresses or node_ids.
    /// - Address entries are registered synchronously so placement can see seeded nodes immediately.
    /// - Every registered placeholder is then pinged (all at once) and must answer within
    ///   `timeout_secs`; one that does not is reported in `failed` (timeout or error text) instead
    ///   of `connected`. It stays registered, so the periodic SWIM probes keep trying it and
    ///   reconcile its placeholder node ID to the identity the remote reports.
    /// - Entries that look like node_ids (no ':') are resolved via node registry; if found, already connected.
    pub async fn connect_to_nodes_impl(
        &self,
        node_addresses: Vec<String>,
        timeout_secs: u64,
    ) -> Result<ConnectNodesResult, String> {
        if node_addresses.is_empty() {
            return Ok(ConnectNodesResult::default());
        }

        let node_registry = self
            .service_locator
            .get_node_registry()
            .await
            .ok_or_else(|| "NodeRegistry not available".to_string())?;

        let ctx = self
            .service_locator
            .request_context_for_system_operations()
            .await;
        let mut connected: HashMap<String, String> = HashMap::new();
        let mut failed: HashMap<String, String> = HashMap::new();

        metrics::counter!(
            "plexspaces_node_connect_attempts_total",
            "node_id" => self.local_node_id.clone()
        )
        .increment(node_addresses.len() as u64);

        let effective_local_cluster = self.effective_local_cluster().await;
        let local_address_keys = self.local_node_address_keys().await;

        // Only connect to nodes not already registered (lookup by address or node_id; node service logic)
        let mut placeholders = Vec::new();
        for entry in node_addresses.iter() {
            if self.is_local_seed_entry(entry, &local_address_keys) {
                continue;
            }
            self.connect_entry(
                node_registry.as_ref(),
                &ctx,
                entry,
                &effective_local_cluster,
                &mut connected,
                &mut failed,
                &mut placeholders,
            )
            .await;
        }
        self.probe_placeholders(
            node_registry.as_ref(),
            placeholders,
            Duration::from_secs(timeout_secs),
            &mut connected,
            &mut failed,
        )
        .await;

        if tracing::enabled!(tracing::Level::TRACE) {
            trace!(
                local_node_id = %self.local_node_id,
                connected_count = connected.len(),
                failed_count = failed.len(),
                "Connect to nodes completed"
            );
        }
        Ok(ConnectNodesResult { connected, failed })
    }

    /// Connects one seed entry (a node id or an address): a registered node is adopted, an
    /// unknown address is registered, anything else fails. Entries that end up under a
    /// placeholder id are appended to `placeholders` for [`Self::probe_placeholders`].
    // Why: the three out-maps are the caller's result accumulators; bundling them would only rename the arguments.
    #[allow(clippy::too_many_arguments)]
    async fn connect_entry(
        &self,
        node_registry: &dyn NodeRegistryTrait,
        ctx: &RequestContext,
        entry: &str,
        cluster: &str,
        connected: &mut HashMap<String, String>,
        failed: &mut HashMap<String, String>,
        placeholders: &mut Vec<PlaceholderSeed>,
    ) {
        let already = if plexspaces_actor::looks_like_node_address(entry) {
            Self::lookup_node_by_address(node_registry, ctx, entry).await
        } else {
            node_registry.lookup_node(ctx, entry).await
        };
        match already {
            Ok(Some(reg)) => {
                self.adopt_registered_node(reg, entry, connected, placeholders);
            }
            Ok(None) => {
                self.register_unknown_entry(
                    node_registry,
                    ctx,
                    entry,
                    cluster,
                    connected,
                    failed,
                    placeholders,
                )
                .await;
            }
            Err(e) => {
                failed.insert(entry.to_string(), format!("lookup failed: {}", e));
            }
        }
    }

    /// Whether a seed entry is an address of this node itself, which must not be registered as
    /// a remote seed.
    fn is_local_seed_entry(&self, entry: &str, local_address_keys: &[String]) -> bool {
        if !plexspaces_actor::looks_like_node_address(entry) {
            return false;
        }
        let address_key = canonical_node_address_key(entry);
        if !local_address_keys.iter().any(|key| key == &address_key) {
            return false;
        }
        if tracing::enabled!(tracing::Level::TRACE) {
            tracing::trace!(
                entry = %entry,
                local_node_id = %self.local_node_id,
                "Seed node address resolves to local node, skipping self registration"
            );
        }
        true
    }

    /// Records an already registered node as connected; one still registered under a placeholder
    /// id is also queued for the reachability probe.
    fn adopt_registered_node(
        &self,
        reg: NodeRegistration,
        entry: &str,
        connected: &mut HashMap<String, String>,
        placeholders: &mut Vec<PlaceholderSeed>,
    ) {
        info!(
            node_id = %reg.node_id,
            node_address = %reg.node_address,
            entry = %entry,
            local_node_id = %self.local_node_id,
            "Node already registered, skipping connect"
        );
        if reg.node_id.starts_with(Self::UNKNOWN_NODE_ID_PREFIX) {
            placeholders.push(PlaceholderSeed {
                entry: entry.to_string(),
                node_id: reg.node_id.clone(),
                node_address: reg.node_address.clone(),
            });
        }
        connected.insert(reg.node_id, reg.node_address);
    }

    /// Handles a seed entry the registry does not know: an address is registered under a
    /// placeholder id (the SWIM probe later learns the real one) and queued for the reachability
    /// probe, a node id is a failure.
    // Why: the three out-maps are the caller's result accumulators; bundling them would only rename the arguments.
    #[allow(clippy::too_many_arguments)]
    async fn register_unknown_entry(
        &self,
        node_registry: &dyn NodeRegistryTrait,
        ctx: &RequestContext,
        entry: &str,
        cluster: &str,
        connected: &mut HashMap<String, String>,
        failed: &mut HashMap<String, String>,
        placeholders: &mut Vec<PlaceholderSeed>,
    ) {
        if !plexspaces_actor::looks_like_node_address(entry) {
            failed.insert(entry.to_string(), "node_id not in registry".to_string());
            metrics::counter!(
                "plexspaces_node_connect_failures_total",
                "node_id" => self.local_node_id.clone(),
                "reason" => "node_id_not_in_registry"
            )
            .increment(1);
            return;
        }
        let registration = self.seeded_node_registration(entry, cluster);
        let node_id = registration.node_id.clone();
        let node_address = registration.node_address.clone();
        match node_registry.register_node(ctx, registration).await {
            Ok(()) => {
                if tracing::enabled!(tracing::Level::TRACE) {
                    trace!(
                        node_id = %node_id,
                        node_address = %node_address,
                        entry = %entry,
                        local_node_id = %self.local_node_id,
                        "Registered seed node for reachability probe"
                    );
                }
                placeholders.push(PlaceholderSeed {
                    entry: entry.to_string(),
                    node_id: node_id.clone(),
                    node_address: node_address.clone(),
                });
                connected.insert(node_id, node_address);
            }
            Err(e) => {
                failed.insert(entry.to_string(), format!("registration failed: {}", e));
                metrics::counter!(
                    "plexspaces_node_connect_failures_total",
                    "node_id" => self.local_node_id.clone(),
                    "reason" => "registration_failed"
                )
                .increment(1);
            }
        }
    }
}

impl NodeServiceImpl {
    /// Pings every placeholder at once, each bounded by `timeout`, so the whole call takes at most
    /// one timeout however many seeds there are.
    ///
    /// An answering seed stays in `connected` and gets its SWIM reconcile probe (which learns its
    /// real node id). One that does not answer in time, answers with an error, or cannot be
    /// pinged at all moves from `connected` to `failed` with the reason; it stays registered, and
    /// the periodic SWIM probes keep trying it.
    async fn probe_placeholders(
        &self,
        node_registry: &dyn NodeRegistryTrait,
        placeholders: Vec<PlaceholderSeed>,
        timeout: Duration,
        connected: &mut HashMap<String, String>,
        failed: &mut HashMap<String, String>,
    ) {
        if placeholders.is_empty() {
            return;
        }
        let transport = match self.service_locator.get_clients_manager().await {
            Some(clients) => clients.node_transport_client().await,
            None => None,
        };
        let probes = placeholders
            .iter()
            .map(|seed| self.ping_seed(transport.as_deref(), seed, timeout));
        let outcomes = futures::future::join_all(probes).await;

        for (seed, outcome) in placeholders.into_iter().zip(outcomes) {
            match outcome {
                Ok(()) => {
                    let _ = node_registry
                        .kickoff_seed_reconcile_ping(seed.node_id, seed.node_address)
                        .await;
                    metrics::counter!(
                        "plexspaces_node_connect_success_total",
                        "node_id" => self.local_node_id.clone()
                    )
                    .increment(1);
                }
                Err(failure) => {
                    warn!(
                        entry = %seed.entry,
                        node_id = %seed.node_id,
                        reason = failure.reason,
                        error = %failure.text,
                        "Seed node did not answer the connect probe"
                    );
                    connected.remove(&seed.node_id);
                    failed.insert(seed.entry, failure.text);
                    metrics::counter!(
                        "plexspaces_node_connect_failures_total",
                        "node_id" => self.local_node_id.clone(),
                        "reason" => failure.reason
                    )
                    .increment(1);
                }
            }
        }
    }

    /// One direct ping of `seed`, abandoned after `timeout` even when the transport is still
    /// connecting (the transport's own deadline only covers the call, not the connection).
    async fn ping_seed(
        &self,
        transport: Option<&dyn NodeTransportClient>,
        seed: &PlaceholderSeed,
        timeout: Duration,
    ) -> Result<(), ProbeFailure> {
        let transport = transport.ok_or_else(|| ProbeFailure {
            reason: "transport_unavailable",
            text: "NodeTransportClient not available".to_string(),
        })?;
        let request = PingRequest {
            request_id: ulid::Ulid::new().to_string(),
            source_node_id: self.local_node_id.clone(),
            sequence_number: 0,
            updates: Vec::new(),
        };
        // The transport gets a deadline of its own that is never the first to expire, so a seed
        // that hangs is always reported by the one timeout this call owns.
        let transport_deadline = timeout.saturating_add(Self::TRANSPORT_DEADLINE_SLACK);
        match tokio::time::timeout(
            timeout,
            transport.ping(&seed.node_id, &seed.node_address, request, transport_deadline),
        )
        .await
        {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(e)) => Err(ProbeFailure {
                reason: "probe_failed",
                text: format!("probe failed: {e}"),
            }),
            Err(_) => Err(ProbeFailure {
                reason: "probe_timeout",
                text: format!("timed out after {timeout:?}"),
            }),
        }
    }
}

#[async_trait::async_trait]
impl NodeConnectivity for NodeServiceImpl {
    async fn connect_to_nodes(
        &self,
        node_addresses: Vec<String>,
        timeout_secs: Option<u64>,
    ) -> Result<ConnectNodesResult, String> {
        let timeout = timeout_secs
            .unwrap_or_else(|| Self::default_connect_timeout_secs(node_addresses.len()));
        self.connect_to_nodes_impl(node_addresses, timeout).await
    }
}
