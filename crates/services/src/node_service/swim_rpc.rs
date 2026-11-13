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

//! SWIM protocol RPCs (`Ping`, `PingReq`, `SyncMembership`) as served by the node service.

use tonic::{Request, Response, Status};
use tracing::debug;

use plexspaces_proto::node::v1::{
    NodeResourceHints, PingReqRequest, PingReqResponse, PingRequest, PingResponse,
    SyncMembershipRequest, SyncMembershipResponse,
};

use super::service::NodeServiceImpl;
use crate::node_address::dialable_node_address;

/// Resource hints for work-aware scheduling (thin-node clients use these).
///
/// Blocks on `sysinfo` (OS calls that take milliseconds), so an async caller must run it in
/// `spawn_blocking`, as the WebSocket ping path does through its cache.
pub fn local_resource_hints() -> NodeResourceHints {
    // Only the CPU and memory readings are used: `new_all` would also enumerate every process.
    let mut sys = sysinfo::System::new();
    sys.refresh_cpu();
    sys.refresh_memory();
    resource_hints(
        std::thread::available_parallelism().ok().map(usize::from),
        sys.global_cpu_info().cpu_usage(),
        sys.available_memory(),
    )
}

/// The hints for readings already taken: the core count when the host reports one (0 when it
/// does not), the CPU load, and the available memory in bytes (reported in whole megabytes).
fn resource_hints(
    available_cores: Option<usize>,
    cpu_percent: f32,
    available_memory_bytes: u64,
) -> NodeResourceHints {
    NodeResourceHints {
        cpu_percent,
        memory_available_mb: available_memory_bytes / (1024 * 1024),
        available_cores: available_cores.map_or(0, |cores| cores as u32),
    }
}

impl NodeServiceImpl {
    pub(super) async fn ping_rpc(
        &self,
        request: Request<PingRequest>,
    ) -> Result<Response<PingResponse>, Status> {
        let req = request.into_inner();
        let request_id = req.request_id.clone();

        if tracing::enabled!(tracing::Level::DEBUG) {
            debug!(source_node_id = %req.source_node_id, "Received ping");
        }
        metrics::counter!("plexspaces_swim_pings_received").increment(1);

        // Get cluster name for same-cluster check (ConnectNodes)
        let node_config = self.service_locator.get_node_config().await;
        let cluster_name = node_config
            .as_ref()
            .map(|c| c.cluster_name.clone())
            .unwrap_or_default();
        let node_address = node_config
            .as_ref()
            .map(|c| {
                let addr = if !c.grpc_address.is_empty() {
                    &c.grpc_address
                } else {
                    &c.listen_addr
                };
                dialable_node_address(addr)
            })
            .unwrap_or_default();
        let last_heartbeat = self.local_last_heartbeat().await;

        // `sysinfo` makes OS calls that take milliseconds: keep them off the async workers.
        let resources = tokio::task::spawn_blocking(local_resource_hints)
            .await
            .map_err(|e| Status::internal(format!("resource sampling failed: {e}")))?;

        // Design decision: `incarnation` and `updates` are reported as 0 / empty because this
        // node does not serve its SWIM state over RPC yet (the in-process SWIM engine is not
        // wired to this service). Callers only use a ping as a liveness, cluster-name, address
        // and resource probe. Rejected alternative: fabricating values per request, which
        // would look like real SWIM state to a peer. Real SWIM is tracked in PROJECT_TRACKER.md.
        Ok(Response::new(PingResponse {
            request_id,
            node_id: self.local_node_id.clone(),
            sequence_number: req.sequence_number,
            incarnation: 0,
            updates: Vec::new(),
            cluster_name,
            node_address,
            last_heartbeat,
            resources: Some(resources),
        }))
    }

    /// The last heartbeat the node registry holds for this node.
    async fn local_last_heartbeat(&self) -> Option<prost_types::Timestamp> {
        let registry = self.service_locator.get_node_registry().await?;
        let ctx = self
            .service_locator
            .request_context_for_system_operations()
            .await;
        registry
            .lookup_node(&ctx, &self.local_node_id)
            .await
            .ok()
            .flatten()
            .and_then(|registration| registration.last_heartbeat)
    }

    /// Indirect probe: not implemented yet, so it says so instead of answering "alive".
    ///
    /// Design decision: the earlier stub claimed every target with an address was alive, which
    /// would make a peer's failure detector miss a dead node. `Unimplemented` lets a caller
    /// treat the intermediary as unable to probe. Real indirect probing (ping the target,
    /// report its incarnation) is tracked in PROJECT_TRACKER.md.
    pub(super) async fn ping_req_rpc(
        &self,
        request: Request<PingReqRequest>,
    ) -> Result<Response<PingReqResponse>, Status> {
        let req = request.into_inner();
        if tracing::enabled!(tracing::Level::DEBUG) {
            debug!(
                source_node_id = %req.source_node_id,
                target_node_id = %req.target_node_id,
                "Rejected ping_req: SWIM indirect probes are not implemented"
            );
        }
        Err(Status::unimplemented(
            "SWIM indirect probes (PingReq) are not implemented",
        ))
    }

    /// Membership exchange: not implemented yet, so it never reports updates as applied.
    ///
    /// Design decision: the earlier stub acknowledged `updates_applied = members.len()` while
    /// merging nothing, so a peer believed its state had been absorbed. Real merging is
    /// tracked in PROJECT_TRACKER.md.
    pub(super) async fn sync_membership_rpc(
        &self,
        request: Request<SyncMembershipRequest>,
    ) -> Result<Response<SyncMembershipResponse>, Status> {
        let req = request.into_inner();
        if tracing::enabled!(tracing::Level::DEBUG) {
            debug!(
                source_node_id = %req.source_node_id,
                "Rejected sync_membership: SWIM membership sync is not implemented"
            );
        }
        Err(Status::unimplemented(
            "SWIM membership sync (SyncMembership) is not implemented",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_hints_map_the_readings_they_are_given() {
        let hints = resource_hints(Some(8), 12.5, 3 * 1024 * 1024 * 1024 + 1023);
        assert_eq!(hints.available_cores, 8);
        assert_eq!(hints.cpu_percent, 12.5);
        assert_eq!(hints.memory_available_mb, 3072, "megabytes are rounded down");
    }

    #[test]
    fn a_host_that_reports_no_core_count_or_memory_yields_zeros() {
        let hints = resource_hints(None, 0.0, 0);
        assert_eq!((hints.available_cores, hints.memory_available_mb), (0, 0));
    }

    fn service() -> NodeServiceImpl {
        let locator = std::sync::Arc::new(crate::service_locator::ServiceLocatorImpl::new());
        crate::node_service::tests::new_service(locator, "swim-node".to_string())
    }

    #[tokio::test]
    async fn ping_req_answers_unimplemented_instead_of_claiming_the_target_is_alive() {
        let request = Request::new(PingReqRequest {
            source_node_id: "a".to_string(),
            target_node_id: "b".to_string(),
            target_address: "http://b:9000".to_string(),
            ..Default::default()
        });
        let status = service().ping_req_rpc(request).await.unwrap_err();
        assert_eq!(status.code(), tonic::Code::Unimplemented);
    }

    #[tokio::test]
    async fn sync_membership_answers_unimplemented_instead_of_acknowledging_updates() {
        let request = Request::new(SyncMembershipRequest {
            source_node_id: "a".to_string(),
            members: vec![Default::default(), Default::default()],
            ..Default::default()
        });
        let status = service().sync_membership_rpc(request).await.unwrap_err();
        assert_eq!(status.code(), tonic::Code::Unimplemented);
    }

    #[tokio::test]
    async fn ping_echoes_the_sequence_and_reports_resources_with_untracked_swim_state() {
        let request = Request::new(PingRequest {
            request_id: "r1".to_string(),
            source_node_id: "a".to_string(),
            sequence_number: 7,
            ..Default::default()
        });
        let reply = service().ping_rpc(request).await.unwrap().into_inner();
        assert_eq!(
            (reply.node_id.as_str(), reply.request_id.as_str(), reply.sequence_number),
            ("swim-node", "r1", 7)
        );
        assert!(reply.resources.is_some());
        assert_eq!((reply.incarnation, reply.updates.len()), (0, 0), "not yet tracked");
    }

    #[test]
    fn the_local_hints_report_a_finite_cpu_load() {
        // Only what every host guarantees: the reading is a number. Core count and memory are
        // machine-dependent (`available_parallelism` can fail, `sysinfo` reports 0 available
        // memory on some hosts) and are covered by the fixed-reading tests above.
        assert!(local_resource_hints().cpu_percent.is_finite());
    }
}
