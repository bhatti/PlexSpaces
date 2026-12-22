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
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{watch, RwLock};
use tracing::{info, warn};

use plexspaces_actor::{ObjectRegistry, ServiceLocator};
use plexspaces_common::{is_thin_node_id, Clock};
use plexspaces_proto::node::v1::{NodeRegistration, PingResponse};
use plexspaces_proto::object_registry::v1::ObjectType;

use super::cache::CachedNodeRegistration;
use super::registry::NodeRegistry;
use futures::stream::{FuturesUnordered, StreamExt};

use super::swim::{
    NodeState, SwimMember, SwimProtocol, SwimRuntimeConfig, METRIC_PEER_IDENTITY_REJECTED,
};

/// Most probes of one protocol period that run at the same time: the due members are probed
/// through a sliding window of this size, so one slow peer holds back one slot, not a batch.
const MAX_CONCURRENT_PROBES: usize = 32;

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
    if results
        .iter()
        .all(|result| result.as_ref().is_err_and(cannot_probe))
    {
        IndirectProbeOutcome::Unavailable
    } else {
        IndirectProbeOutcome::Failed
    }
}

/// The ServiceLocator the registry pings through, shared with spawned probe tasks.
type SharedServiceLocator = Arc<RwLock<Option<Arc<dyn ServiceLocator>>>>;

impl NodeRegistry {
    /// Applies a peer's probe answer: drops it on a cluster mismatch, swaps a placeholder
    /// `_unknown_` id for the reported one, and records it in SWIM, the cache and the registry.
    /// Returns whether the answer was applied: `false` when the peer left on purpose while the
    /// probe was in flight, so the answer proves nothing and is dropped.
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
    ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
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
        let (resolved_node_id, resolved_address) = Self::resolved_identity(
            target,
            response,
            swim.local_node_id(),
            known_claimed.as_ref(),
        );
        if !response.node_id.is_empty()
            && resolved_node_id == target.node_id
            && response.node_id != target.node_id
        {
            // Another node (or a refused claim) answered at the probed address: the probed
            // member did not answer, so it must not be confirmed alive or have its row refreshed.
            return Err(format!(
                "{} answered as {}, not as the probed node {}",
                target.address, response.node_id, target.node_id
            )
            .into());
        }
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

        // The state the probe started from is the resolved member's own when it is not the
        // probed one (a placeholder that answered as a node already known).
        let observed_since = if resolved_node_id == target.node_id {
            target.state_changed_at
        } else {
            swim.get_member(&resolved_node_id)
                .await
                .map_or(target.state_changed_at, |known| known.state_changed_at)
        };
        let member = SwimMember::new(resolved_node_id.clone(), resolved_address);
        if !Self::record_in_swim_and_cache(
            cache,
            swim,
            cache_ttl,
            member,
            observed_since,
            capabilities,
            &registration,
        )
        .await
        {
            return Ok(false);
        }

        // The cache write lock is released before the (slow) persist. The peer answered, so a
        // registry that cannot be written is logged and counted, never held against the peer.
        if let Err(error) = Self::persist_reconciled_peer(
            swim,
            object_registry,
            clock.as_ref(),
            service_locator,
            &registration,
            &cluster_label,
        )
        .await
        {
            warn!(node_id = %registration.node_id, error = %error, "Could not record a probe answer in the registry");
            metrics::counter!("plexspaces_swim_registry_write_failures_total").increment(1);
        }
        Ok(true)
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
        observed_since: std::time::Instant,
        capabilities: HashMap<String, String>,
        registration: &NodeRegistration,
    ) -> bool {
        let node_id = member.node_id.clone();
        member.metadata = capabilities;
        // A direct probe was answered: that is a reachability transition only when the peer was
        // unknown or not alive, so a healthy peer does not publish once per probe round.
        let was_alive = swim
            .get_member(&node_id)
            .await
            .is_some_and(|known| known.state == NodeState::Alive);
        if !swim.confirm_probe_success(member, observed_since).await {
            return false;
        }

        {
            // A peer already cached keeps its registered capabilities and counters: the
            // answer only carries its heartbeat and cluster label.
            let mut cache = cache.write().await;
            let refreshed = match cache.get(&node_id) {
                Some(entry) => {
                    let mut known = entry.registration.clone();
                    known.last_heartbeat = registration.last_heartbeat;
                    known.status = registration.status;
                    known
                }
                None => registration.clone(),
            };
            cache.insert(
                node_id.clone(),
                CachedNodeRegistration::new(refreshed, cache_ttl),
            );
        }
        // Unregistration marks the member `Left` before it clears the cache: a peer that left
        // since the answer was confirmed must not stay cached.
        if swim
            .get_member(&node_id)
            .await
            .is_some_and(|known| known.state == NodeState::Left)
        {
            cache.write().await.remove(&node_id);
            return false;
        }
        // After the cache insert, so a woken waiter sees the peer in every read path.
        swim.notify_changed();
        if !was_alive {
            swim.publish_probe_reachable(&node_id);
        }
        true
    }

    /// Writes the reconciled peer into the ObjectRegistry under the system context of its cluster.
    ///
    /// A peer that already has its row only gets a heartbeat: one targeted update by id (the
    /// registry's `heartbeat`, stamped with this node's clock: this node judges the row by when
    /// it last heard from the peer, not by the peer's clock). The row keeps the capabilities its
    /// registration gave it, no table scan is made per peer per probe, and the update cannot
    /// create a row (a read-modify-write could bring back the row of a peer that was
    /// unregistered in between). A peer without a row gets its full registration, which also
    /// settles a row of the same address under another id.
    ///
    /// That first write can still race an unregistration (unregister marks the member `Left`,
    /// then deletes the row): the member is checked again after the write and a row written
    /// for a member that left is removed. Either the delete came after this write, or `Left` was
    /// set before the delete and is seen here.
    pub(super) async fn persist_reconciled_peer(
        swim: &Arc<SwimProtocol>,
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
        match object_registry
            .heartbeat(
                &system_ctx,
                ObjectType::ObjectTypeNode,
                &registration.node_id,
            )
            .await
        {
            Ok(()) => return Ok(()),
            Err(error) if Self::is_registry_not_found(error.as_ref()) => {}
            Err(error) => return Err(error),
        }
        Self::persist_node_registration_with_registry(
            object_registry,
            clock,
            &system_ctx,
            registration,
            "",
        )
        .await?;
        let left = swim
            .get_member(&registration.node_id)
            .await
            .is_some_and(|member| member.state == NodeState::Left);
        if left {
            if let Err(error) = object_registry
                .unregister(
                    &system_ctx,
                    ObjectType::ObjectTypeNode,
                    &registration.node_id,
                )
                .await
            {
                if !Self::is_registry_not_found(error.as_ref()) {
                    return Err(error);
                }
            }
        }
        Ok(())
    }

    /// Whether a registry error says the object does not exist.
    fn is_registry_not_found(error: &(dyn std::error::Error + Send + Sync + 'static)) -> bool {
        matches!(
            error.downcast_ref::<plexspaces_actor::object_registry::ObjectRegistryError>(),
            Some(plexspaces_actor::object_registry::ObjectRegistryError::ObjectNotFound(_))
        )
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
                && known_claimed
                    .is_none_or(|known| Self::addresses_match(&known.address, &target.address)));
        if !acceptable {
            warn!(
                probed = %target.node_id,
                reported = %reported,
                "ping response names a node id the probe does not allow; keeping the probed identity"
            );
            metrics::counter!(METRIC_PEER_IDENTITY_REJECTED).increment(1);
            return (target.node_id.clone(), target.address.clone());
        }
        let resolved_node_id = if reported.is_empty() {
            &target.node_id
        } else {
            reported
        };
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

    /// Run the SWIM protocol loop until `shutdown` is signalled or its sender is dropped.
    // Why: static helper over the registry's shared handles (cache, SWIM, registry, clock, locator), which are separate fields of the owner.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn run_swim_loop(
        swim: Arc<SwimProtocol>,
        cache: Arc<RwLock<HashMap<String, CachedNodeRegistration>>>,
        cache_ttl: Duration,
        object_registry: Arc<dyn ObjectRegistry>,
        clock: Arc<dyn Clock>,
        service_locator: SharedServiceLocator,
        mut shutdown: watch::Receiver<bool>,
        config: SwimRuntimeConfig,
    ) {
        info!(
            period = ?config.protocol_period,
            indirect_nodes = config.indirect_ping_nodes,
            "Starting SWIM protocol loop"
        );

        loop {
            // Jittered, so the nodes of a cluster do not probe in lockstep.
            tokio::select! {
                () = tokio::time::sleep(SwimRuntimeConfig::jittered(config.protocol_period)) => {}
                // A stop, or the registry going away (the sender dropped), ends the loop.
                _ = shutdown.changed() => {}
            }
            if *shutdown.borrow() || shutdown.has_changed().is_err() {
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
                &shutdown,
            )
            .await;
        }
    }

    /// One protocol period: expire suspects and reap the dead, then probe every member whose
    /// next probe is due (at most [`MAX_CONCURRENT_PROBES`] at a time) and expire and reap again.
    /// A stop signalled meanwhile ends the round once the probes in flight are done (each is
    /// bounded by the probe timeouts), so a stop never has to cancel a registry write.
    // Why: static helper over the registry's shared handles (cache, SWIM, registry, clock, locator), which are separate fields of the owner.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn protocol_round(
        swim: &Arc<SwimProtocol>,
        cache: &Arc<RwLock<HashMap<String, CachedNodeRegistration>>>,
        cache_ttl: Duration,
        object_registry: &Arc<dyn ObjectRegistry>,
        clock: &Arc<dyn Clock>,
        service_locator: &SharedServiceLocator,
        config: &SwimRuntimeConfig,
        shutdown: &watch::Receiver<bool>,
    ) {
        // A suspicion that ran out during the previous round is acted on before this one's
        // probes can take their time.
        swim.check_suspect_timeouts().await;
        swim.reap_dead_nodes().await;

        let due = swim.due_probe_targets().await;
        if !due.is_empty() {
            let local_cluster = Self::local_cluster_name(service_locator).await;
            // Each probe records its own outcome (success reschedules, failure backs off), so
            // the probes carry nothing back.
            let mut pending = due.iter();
            let mut in_flight = FuturesUnordered::new();
            loop {
                while in_flight.len() < MAX_CONCURRENT_PROBES && !*shutdown.borrow() {
                    let Some(target) = pending.next() else {
                        break;
                    };
                    in_flight.push(Self::probe_node(
                        swim,
                        cache,
                        object_registry,
                        clock,
                        cache_ttl,
                        target,
                        service_locator,
                        &local_cluster,
                        config,
                    ));
                }
                if in_flight.next().await.is_none() {
                    break;
                }
            }
        }

        swim.check_suspect_timeouts().await;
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
    ) {
        // Try direct ping first
        match Self::direct_ping(target, service_locator, config.probe_timeout).await {
            Ok(response) => {
                match Self::reconcile_ping_response(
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
                    Ok(true) => {}
                    // The peer left on purpose while the probe was in flight: the answer was
                    // dropped, so it is neither a success nor a failure of the member.
                    Ok(false) => return,
                    Err(e) => {
                        warn!(
                            node_id = %target.node_id,
                            address = %target.address,
                            error = %e,
                            "Failed to reconcile successful node ping"
                        );
                        // The probed member did not answer as itself (or left the cluster): it
                        // backs off like any other failed probe.
                        swim.suspect_member(&target.node_id).await;
                        swim.record_probe_failure(&target.node_id).await;
                        return;
                    }
                }
                metrics::counter!("plexspaces_swim_direct_ping_success").increment(1);
                return;
            }
            Err(_e) => {
                metrics::counter!("plexspaces_swim_direct_ping_failed").increment(1);
            }
        }

        if Self::probe_indirectly(swim, target, service_locator, config).await {
            swim.record_probe_failure(&target.node_id).await;
        }
    }

    /// Asks other members to ping `target` after its direct ping failed. Returns whether the
    /// probe failed (the caller schedules the failure); a target reached through an
    /// intermediary is alive again, and one that left meanwhile needs nothing recorded.
    async fn probe_indirectly(
        swim: &Arc<SwimProtocol>,
        target: &SwimMember,
        service_locator: &SharedServiceLocator,
        config: &SwimRuntimeConfig,
    ) -> bool {
        // Direct ping failed - try indirect ping through other nodes
        let indirect_targets = swim.select_indirect_targets(&target.node_id).await;

        if indirect_targets.is_empty() {
            // No indirect nodes available - mark as suspect immediately
            swim.suspect_member(&target.node_id).await;
            return true;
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
                // Reached through an intermediary: alive, and due again after the interval.
                let was_alive = swim
                    .get_member(&target.node_id)
                    .await
                    .is_some_and(|known| known.state == NodeState::Alive);
                if swim
                    .confirm_probe_success(target.clone(), target.state_changed_at)
                    .await
                {
                    metrics::counter!("plexspaces_swim_indirect_ping_success").increment(1);
                    swim.notify_changed();
                    if !was_alive {
                        swim.publish_probe_reachable(&target.node_id);
                    }
                }
                false
            }
            IndirectProbeOutcome::Unavailable => {
                // Design decision: no intermediary could probe, so the indirect round says
                // nothing about the target. The failed direct ping stands alone, exactly as
                // when there are no intermediaries; the suspicion timeout decides. The
                // indirect-failed metric is not counted, which would suggest the target was
                // tested; the probe still counts as failed for the schedule (`probe_node`).
                swim.suspect_member(&target.node_id).await;
                metrics::counter!("plexspaces_swim_indirect_ping_unavailable").increment(1);
                true
            }
            IndirectProbeOutcome::Failed => {
                swim.suspect_member(&target.node_id).await;
                metrics::counter!("plexspaces_swim_indirect_ping_failed").increment(1);
                true
            }
        }
    }

    /// The node transport client and this node's id, for sending a probe.
    async fn probe_transport(
        service_locator: &SharedServiceLocator,
    ) -> Result<
        (
            Arc<dyn plexspaces_service_traits::NodeTransportClient>,
            String,
        ),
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

    /// Makes a seed address a SWIM probe target: SWIM keeps probing it (at the backoff cap)
    /// until it answers with its real id, and only that answer registers a node in the cache
    /// and the ObjectRegistry. A seed is not a node, so it is never listed or looked up. One
    /// target per canonical address, however often the seed is connected.
    pub(super) async fn track_seed_target(&self, node_id: &str, node_address: &str) {
        self.swim
            .add_probe_target(SwimMember::new(
                node_id.to_string(),
                node_address.to_string(),
            ))
            .await;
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
            if tracing::enabled!(tracing::Level::TRACE) {
                tracing::trace!(
                    node_id = %target.node_id,
                    address = %target.address,
                    "Immediate seed reconcile ping (async)"
                );
            }
            let local_cluster = Self::local_cluster_name(&service_locator).await;
            Self::probe_node(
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
        assert_eq!(
            classify_indirect_probes(&results),
            IndirectProbeOutcome::Alive
        );
    }

    #[test]
    fn intermediaries_that_cannot_probe_say_nothing_about_the_target() {
        let results = [
            status(tonic::Code::Unimplemented),
            status(tonic::Code::Unimplemented),
        ];
        assert_eq!(
            classify_indirect_probes(&results),
            IndirectProbeOutcome::Unavailable
        );
    }

    #[test]
    fn any_other_failure_is_a_failed_probe_even_next_to_unimplemented() {
        let unreachable: Result<(), IndirectProbeError> = Err("timeout".into());
        let results = [status(tonic::Code::Unimplemented), unreachable];
        assert_eq!(
            classify_indirect_probes(&results),
            IndirectProbeOutcome::Failed
        );
        let results = [status(tonic::Code::Unavailable)];
        assert_eq!(
            classify_indirect_probes(&results),
            IndirectProbeOutcome::Failed
        );
    }
}
