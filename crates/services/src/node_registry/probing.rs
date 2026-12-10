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

//! Failure detection: the SWIM protocol loop of the registry, direct and indirect probes, and
//! the reconciliation of a probed peer's reported identity with what the registry holds.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::RwLock;
use tracing::{info, warn};

use plexspaces_actor::{ObjectRegistry, ServiceLocator};
use plexspaces_common::{is_thin_node_id, Clock};
use plexspaces_proto::node::v1::{NodeRegistration, PingResponse};

use super::cache::CachedNodeRegistration;
use super::config::MAX_PROBE_AGE;
use super::registry::NodeRegistry;
use super::swim::{SwimRuntimeConfig, SwimMember, SwimProtocol, METRIC_PEER_IDENTITY_REJECTED};

/// Result of a probe operation
pub(super) enum ProbeResult {
    Alive,
    Suspect,
    Failed,
}

/// What a round of indirect probes (`PingReq` to intermediaries) established about a target.
#[derive(Debug, PartialEq, Eq)]
enum IndirectProbeOutcome {
    /// An intermediary reached the target.
    Alive,
    /// No intermediary could probe at all (every one answered gRPC `Unimplemented`), so the
    /// round says nothing about the target.
    Unavailable,
    /// At least one intermediary tried or errored for another reason and none reached the target.
    Failed,
}

type IndirectProbeError = Box<dyn std::error::Error + Send + Sync>;

fn classify_indirect_probes(results: &[Result<(), IndirectProbeError>]) -> IndirectProbeOutcome {
    if results.iter().any(Result::is_ok) {
        return IndirectProbeOutcome::Alive;
    }
    let cannot_probe = |error: &IndirectProbeError| {
        error
            .downcast_ref::<tonic::Status>()
            .is_some_and(|status| status.code() == tonic::Code::Unimplemented)
    };
    if results.iter().all(|result| result.as_ref().is_err_and(cannot_probe)) {
        IndirectProbeOutcome::Unavailable
    } else {
        IndirectProbeOutcome::Failed
    }
}

/// The ServiceLocator the registry pings through, shared with spawned probe tasks.
type SharedServiceLocator = Arc<RwLock<Option<Arc<dyn ServiceLocator>>>>;

impl NodeRegistry {
    pub(super) fn should_probe_member(member: &SwimMember) -> bool {
        member
            .last_probe_success
            .map(|instant| instant.elapsed() <= MAX_PROBE_AGE)
            .unwrap_or(true)
    }

    /// Applies a peer's probe answer: drops it on a cluster mismatch, swaps a placeholder
    /// `_unknown_` id for the reported one, and records it in SWIM, the cache and the registry.
    // Why: static helper over the registry's shared handles (cache, SWIM, registry, clock, locator), which are separate fields of the owner.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn reconcile_ping_response(
        cache: &Arc<RwLock<HashMap<String, CachedNodeRegistration>>>,
        swim: &Arc<SwimProtocol>,
        object_registry: &Arc<dyn ObjectRegistry>,
        clock: &Arc<dyn Clock>,
        service_locator: &SharedServiceLocator,
        cache_ttl: Duration,
        target: &SwimMember,
        response: &PingResponse,
        local_cluster: &str,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let remote_cluster = response.cluster_name.clone();
        Self::reject_cluster_mismatch(
            cache,
            swim,
            object_registry,
            service_locator,
            target,
            local_cluster,
            &remote_cluster,
        )
        .await?;

        let known_claimed = if response.node_id.is_empty() {
            None
        } else {
            swim.get_member(&response.node_id).await
        };
        let (resolved_node_id, resolved_address) =
            Self::resolved_identity(target, response, swim.local_node_id(), known_claimed.as_ref());
        let cluster_label = Self::cluster_label_for(&remote_cluster, local_cluster);

        if resolved_node_id != target.node_id && Self::is_unknown_node_id(&target.node_id) {
            Self::unregister_discovered_node(
                cache,
                swim,
                object_registry,
                service_locator,
                &target.node_id,
                Some(cluster_label.as_str()),
            )
            .await;
        }

        let (registration, capabilities) = Self::registration_from_ping(
            clock.as_ref(),
            &resolved_node_id,
            &resolved_address,
            &cluster_label,
            response.last_heartbeat,
        );

        let member = SwimMember::new(resolved_node_id, resolved_address);
        Self::record_in_swim_and_cache(cache, swim, cache_ttl, member, capabilities, &registration)
            .await;

        // The cache write lock is released before the (slow) persist.
        Self::persist_reconciled_peer(
            object_registry,
            clock.as_ref(),
            service_locator,
            &registration,
            &cluster_label,
        )
        .await
    }

    /// The cluster a probed peer is recorded under: the one it reports, else ours.
    ///
    /// Peers often omit `cluster_name` in `PingResponse` even when their `NodeConfig` sets it.
    /// Without a label, `list_nodes` (and `from_registry` placement) filters them out when this
    /// node has a cluster, so "same deployment" is treated as the local cluster.
    pub(super) fn cluster_label_for(remote_cluster: &str, local_cluster: &str) -> String {
        if remote_cluster.is_empty() {
            local_cluster.to_string()
        } else {
            remote_cluster.to_string()
        }
    }

    /// Records the peer as a SWIM member (carrying `capabilities`) and in the registration
    /// cache. The cache write lock is held only for the insert.
    async fn record_in_swim_and_cache(
        cache: &Arc<RwLock<HashMap<String, CachedNodeRegistration>>>,
        swim: &Arc<SwimProtocol>,
        cache_ttl: Duration,
        mut member: SwimMember,
        capabilities: HashMap<String, String>,
        registration: &NodeRegistration,
    ) {
        let node_id = member.node_id.clone();
        member.metadata = capabilities;
        swim.upsert_member(member).await;

        cache.write().await.insert(
            node_id,
            CachedNodeRegistration::new(registration.clone(), cache_ttl),
        );
        // After the cache insert, so a woken waiter sees the peer in every read path.
        swim.notify_changed();
    }

    /// Writes the reconciled peer into the ObjectRegistry under the system context of its cluster.
    async fn persist_reconciled_peer(
        object_registry: &Arc<dyn ObjectRegistry>,
        clock: &dyn Clock,
        service_locator: &SharedServiceLocator,
        registration: &NodeRegistration,
        cluster_label: &str,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        // A thin row's owner is the node holding its socket; a probe does not know it, and
        // writing "" would hand the row to the next startup sweep.
        if is_thin_node_id(&registration.node_id) {
            return Ok(());
        }
        let system_ctx = Self::system_registry_context_for(
            service_locator,
            if cluster_label.is_empty() {
                None
            } else {
                Some(cluster_label)
            },
        )
        .await;
        Self::persist_node_registration_with_registry(
            object_registry,
            clock,
            &system_ctx,
            registration,
            "",
        )
        .await
    }

    /// Unregisters `target` and fails when the peer reports a cluster other than ours.
    async fn reject_cluster_mismatch(
        cache: &Arc<RwLock<HashMap<String, CachedNodeRegistration>>>,
        swim: &Arc<SwimProtocol>,
        object_registry: &Arc<dyn ObjectRegistry>,
        service_locator: &SharedServiceLocator,
        target: &SwimMember,
        local_cluster: &str,
        remote_cluster: &str,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let cluster_mismatch = !local_cluster.is_empty()
            && !remote_cluster.is_empty()
            && local_cluster != remote_cluster;

        if cluster_mismatch {
            Self::unregister_discovered_node(
                cache,
                swim,
                object_registry,
                service_locator,
                &target.node_id,
                Some(local_cluster),
            )
            .await;
            return Err(format!(
                "cluster mismatch for {}: local={}, remote={}",
                target.address, local_cluster, remote_cluster
            )
            .into());
        }
        Ok(())
    }

    /// The node id a peer reports for itself, with the address that was probed.
    ///
    /// A peer may only name itself when the probe had no id (an `_unknown_` placeholder), and
    /// never as a thin client, this node, or an id `known_claimed` already has at another
    /// address: otherwise a peer could take over another member's row. The address is never
    /// taken from the response, so a peer cannot redirect its row. A refused report keeps the
    /// probed identity and is counted.
    pub(super) fn resolved_identity(
        target: &SwimMember,
        response: &PingResponse,
        local_node_id: &str,
        known_claimed: Option<&SwimMember>,
    ) -> (String, String) {
        let reported = response.node_id.as_str();
        let acceptable = reported.is_empty()
            || reported == target.node_id
            || (Self::is_unknown_node_id(&target.node_id)
                && !is_thin_node_id(reported)
                && reported != local_node_id
                && known_claimed.is_none_or(|known| known.address == target.address));
        if !acceptable {
            warn!(
                probed = %target.node_id,
                reported = %reported,
                "ping response names a node id the probe does not allow; keeping the probed identity"
            );
            metrics::counter!(METRIC_PEER_IDENTITY_REJECTED).increment(1);
            return (target.node_id.clone(), target.address.clone());
        }
        let resolved_node_id = if reported.is_empty() { &target.node_id } else { reported };
        (resolved_node_id.to_string(), target.address.clone())
    }

    /// The registration of a peer that answered a probe, and its capabilities (the cluster
    /// label, when it has one).
    pub(super) fn registration_from_ping(
        clock: &dyn Clock,
        node_id: &str,
        node_address: &str,
        cluster_label: &str,
        last_heartbeat: Option<prost_types::Timestamp>,
    ) -> (NodeRegistration, HashMap<String, String>) {
        let mut capabilities = HashMap::new();
        if !cluster_label.is_empty() {
            capabilities.insert("cluster".to_string(), cluster_label.to_string());
        }

        let heartbeat = last_heartbeat.unwrap_or_else(|| Self::now_timestamp(clock));

        let registration = NodeRegistration {
            node_role: 0,
            node_id: node_id.to_string(),
            node_address: node_address.to_string(),
            capabilities: capabilities.clone(),
            status: plexspaces_proto::node::v1::NodeStatus::NodeStatusReady as i32,
            last_heartbeat: Some(heartbeat),
            actor_count: 0,
            message_count: 0,
            error_count: 0,
            registered_at: Some(heartbeat),
            resource_hints: None,
        };
        (registration, capabilities)
    }

    /// Run the SWIM protocol loop
    pub(super) async fn run_swim_loop(
        swim: Arc<SwimProtocol>,
        cache: Arc<RwLock<HashMap<String, CachedNodeRegistration>>>,
        cache_ttl: Duration,
        object_registry: Arc<dyn ObjectRegistry>,
        clock: Arc<dyn Clock>,
        service_locator: SharedServiceLocator,
        running: Arc<AtomicBool>,
        config: SwimRuntimeConfig,
    ) {
        let mut protocol_interval = tokio::time::interval(config.protocol_period);

        info!(
            "Starting SWIM protocol loop: period={:?}, indirect_nodes={}",
            config.protocol_period, config.indirect_ping_nodes
        );

        loop {
            protocol_interval.tick().await;
            if !running.load(Ordering::Relaxed) {
                info!("SWIM protocol loop stopping");
                break;
            }

            Self::protocol_round(
                &swim,
                &cache,
                cache_ttl,
                &object_registry,
                &clock,
                &service_locator,
                &config,
            )
            .await;
        }
    }

    /// One protocol period: probe a random member, then expire suspects and reap the dead.
    async fn protocol_round(
        swim: &Arc<SwimProtocol>,
        cache: &Arc<RwLock<HashMap<String, CachedNodeRegistration>>>,
        cache_ttl: Duration,
        object_registry: &Arc<dyn ObjectRegistry>,
        clock: &Arc<dyn Clock>,
        service_locator: &SharedServiceLocator,
        config: &SwimRuntimeConfig,
    ) {
        // Select and probe a random node
        if let Some(target) = swim.select_probe_target().await {
            if Self::should_probe_member(&target) {
                let local_cluster = Self::local_cluster_name(service_locator).await;
                let probe_result = Self::probe_node(
                    swim,
                    cache,
                    object_registry,
                    clock,
                    cache_ttl,
                    &target,
                    service_locator,
                    &local_cluster,
                    config,
                )
                .await;

                match probe_result {
                    ProbeResult::Alive => {}
                    ProbeResult::Suspect => {
                        swim.suspect_member(&target.node_id).await;
                    }
                    ProbeResult::Failed => {
                        // Already handled in probe_node
                    }
                }
            }
        }

        // Check suspect timeouts
        swim.check_suspect_timeouts().await;

        // Reap dead nodes
        swim.reap_dead_nodes().await;
    }

    /// Probe a node (direct ping, then indirect if needed)
    // Why: static helper over the registry's shared handles (cache, SWIM, registry, clock, locator), which are separate fields of the owner.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn probe_node(
        swim: &Arc<SwimProtocol>,
        cache: &Arc<RwLock<HashMap<String, CachedNodeRegistration>>>,
        object_registry: &Arc<dyn ObjectRegistry>,
        clock: &Arc<dyn Clock>,
        cache_ttl: Duration,
        target: &SwimMember,
        service_locator: &SharedServiceLocator,
        local_cluster: &str,
        config: &SwimRuntimeConfig,
    ) -> ProbeResult {
        // Try direct ping first
        match Self::direct_ping(target, service_locator, config.probe_timeout).await {
            Ok(response) => {
                if let Err(e) = Self::reconcile_ping_response(
                    cache,
                    swim,
                    object_registry,
                    clock,
                    service_locator,
                    cache_ttl,
                    target,
                    &response,
                    local_cluster,
                )
                .await
                {
                    warn!(
                        node_id = %target.node_id,
                        address = %target.address,
                        error = %e,
                        "Failed to reconcile successful node ping"
                    );
                    return ProbeResult::Failed;
                }
                metrics::counter!("plexspaces_swim_direct_ping_success").increment(1);
                return ProbeResult::Alive;
            }
            Err(_e) => {
                metrics::counter!("plexspaces_swim_direct_ping_failed").increment(1);
            }
        }

        Self::probe_indirectly(swim, target, service_locator, config).await
    }

    /// Asks other members to ping `target` after its direct ping failed.
    async fn probe_indirectly(
        swim: &Arc<SwimProtocol>,
        target: &SwimMember,
        service_locator: &SharedServiceLocator,
        config: &SwimRuntimeConfig,
    ) -> ProbeResult {
        // Direct ping failed - try indirect ping through other nodes
        let indirect_targets = swim.select_indirect_targets(&target.node_id).await;

        if indirect_targets.is_empty() {
            // No indirect nodes available - mark as suspect immediately
            swim.suspect_member(&target.node_id).await;
            return ProbeResult::Suspect;
        }

        // Try indirect pings in parallel
        let mut indirect_futures = Vec::new();
        for intermediary in &indirect_targets {
            indirect_futures.push(Self::indirect_ping(
                intermediary,
                target,
                service_locator,
                config.probe_timeout,
            ));
        }

        let results = futures::future::join_all(indirect_futures).await;

        match classify_indirect_probes(&results) {
            IndirectProbeOutcome::Alive => {
                swim.process_alive(&target.node_id, target.incarnation, &target.address)
                    .await;
                metrics::counter!("plexspaces_swim_indirect_ping_success").increment(1);
                ProbeResult::Alive
            }
            IndirectProbeOutcome::Unavailable => {
                // Design decision: no intermediary could probe, so the indirect round says
                // nothing about the target. The failed direct ping stands alone, exactly as
                // when there are no intermediaries; the suspicion timeout decides. It is not
                // counted as a failed probe, which would suggest the target was tested.
                swim.suspect_member(&target.node_id).await;
                metrics::counter!("plexspaces_swim_indirect_ping_unavailable").increment(1);
                ProbeResult::Suspect
            }
            IndirectProbeOutcome::Failed => {
                swim.suspect_member(&target.node_id).await;
                metrics::counter!("plexspaces_swim_indirect_ping_failed").increment(1);
                ProbeResult::Suspect
            }
        }
    }

    /// The node transport client and this node's id, for sending a probe.
    async fn probe_transport(
        service_locator: &SharedServiceLocator,
    ) -> Result<
        (Arc<dyn plexspaces_service_traits::NodeTransportClient>, String),
        Box<dyn std::error::Error + Send + Sync>,
    > {
        let sl_guard = service_locator.read().await;
        let sl = sl_guard
            .as_ref()
            .ok_or_else(|| "ServiceLocator not available".to_string())?;

        let transport = match sl.get_clients_manager().await {
            Some(clients) => clients.node_transport_client().await,
            None => None,
        }
        .ok_or_else(|| "NodeTransportClient not available".to_string())?;

        let source_node_id = sl
            .get_node_config()
            .await
            .map(|cfg| cfg.id)
            .unwrap_or_default();
        Ok((transport, source_node_id))
    }

    /// Direct ping to a node
    pub(super) async fn direct_ping(
        target: &SwimMember,
        service_locator: &SharedServiceLocator,
        timeout: Duration,
    ) -> Result<PingResponse, Box<dyn std::error::Error + Send + Sync>> {
        use plexspaces_proto::node::v1::PingRequest;

        let (transport, source_node_id) = Self::probe_transport(service_locator).await?;

        let request = PingRequest {
            request_id: ulid::Ulid::new().to_string(),
            source_node_id,
            sequence_number: 0,
            updates: Vec::new(),
        };

        transport
            .ping(&target.node_id, &target.address, request, timeout)
            .await
    }

    /// Indirect ping (ask intermediary to ping target)
    pub(super) async fn indirect_ping(
        intermediary: &SwimMember,
        target: &SwimMember,
        service_locator: &SharedServiceLocator,
        timeout: Duration,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        use plexspaces_proto::node::v1::PingReqRequest;

        let (transport, source_node_id) = Self::probe_transport(service_locator).await?;

        let request = PingReqRequest {
            request_id: ulid::Ulid::new().to_string(),
            source_node_id,
            target_node_id: target.node_id.clone(),
            target_address: target.address.clone(),
            sequence_number: 0,
        };

        transport
            .ping_req(
                &intermediary.node_id,
                &intermediary.address,
                request,
                timeout,
            )
            .await?;

        Ok(())
    }

    /// Spawns [`Self::probe_node`] in a background task so a newly registered seed placeholder
    /// reconciles its `_unknown_` node ID to the remote's real identity asynchronously.
    ///
    /// DESIGN NOTE: This is intentionally fire-and-forget (async background). Callers (e.g.
    /// `connect_to_nodes_impl`, which only awaits a timeout-bounded reachability ping of its own
    /// before calling this) must NOT await reconciliation inline — the SWIM protocol is
    /// designed for eventual consistency and callers that need fully-resolved node IDs must
    /// poll the node registry (e.g. via `GET /api/v1/nodes`) until convergence.
    pub(super) fn kickoff_seed_reconcile_ping_background(
        &self,
        node_id: String,
        node_address: String,
    ) {
        let swim = self.swim.clone();
        let cache = self.cache.clone();
        let cache_ttl = self.config.cache_ttl;
        let object_registry = self.object_registry.clone();
        let clock = self.clock.clone();
        let service_locator = self.service_locator.clone();
        let config = self.config.swim_config.clone();

        tokio::spawn(async move {
            let target = SwimMember::new(node_id, node_address);
            if !Self::should_probe_member(&target) {
                return;
            }
            if tracing::enabled!(tracing::Level::TRACE) {
                tracing::trace!(
                    node_id = %target.node_id,
                    address = %target.address,
                    "Immediate seed reconcile ping (async)"
                );
            }
            let local_cluster = Self::local_cluster_name(&service_locator).await;
            let _ = Self::probe_node(
                &swim,
                &cache,
                &object_registry,
                &clock,
                cache_ttl,
                &target,
                &service_locator,
                &local_cluster,
                &config,
            )
            .await;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(code: tonic::Code) -> Result<(), IndirectProbeError> {
        Err(Box::new(tonic::Status::new(code, "probe")))
    }

    #[test]
    fn one_intermediary_reaching_the_target_makes_it_alive() {
        let results = [status(tonic::Code::Unimplemented), Ok(())];
        assert_eq!(classify_indirect_probes(&results), IndirectProbeOutcome::Alive);
    }

    #[test]
    fn intermediaries_that_cannot_probe_say_nothing_about_the_target() {
        let results = [status(tonic::Code::Unimplemented), status(tonic::Code::Unimplemented)];
        assert_eq!(classify_indirect_probes(&results), IndirectProbeOutcome::Unavailable);
    }

    #[test]
    fn any_other_failure_is_a_failed_probe_even_next_to_unimplemented() {
        let unreachable: Result<(), IndirectProbeError> = Err("timeout".into());
        let results = [status(tonic::Code::Unimplemented), unreachable];
        assert_eq!(classify_indirect_probes(&results), IndirectProbeOutcome::Failed);
        let results = [status(tonic::Code::Unavailable)];
        assert_eq!(classify_indirect_probes(&results), IndirectProbeOutcome::Failed);
    }
}
