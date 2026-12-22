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

//! Forwarding dashboard reads to peer nodes: deciding whether a node is local, pooled gRPC
//! channels to a peer, and the identity metadata a peer receives.

use tonic::Status;

use plexspaces_actor::RequestContext;
use plexspaces_common::MAX_PAGE_SIZE;
use plexspaces_proto::node::v1::NodeRegistration;

use super::service::DashboardServiceImpl;

impl DashboardServiceImpl {
    /// Metadata for forwarding a dashboard read made for `caller` to a peer: a delegated
    /// node-to-node call (an internal call for the system scope), never the inbound metadata.
    /// The namespace is authorized before forwarding (docs/services.md, "Peer calls, node table
    /// and scan caps").
    pub(super) fn remote_metadata(caller: &RequestContext) -> tonic::metadata::MetadataMap {
        let mut outbound = tonic::metadata::MetadataMap::new();
        plexspaces_actor::apply_request_context_to_grpc_metadata(caller, &mut outbound);
        outbound
    }

    /// The status a caller sees when a peer's answer fails: fixed text naming `operation`, the
    /// peer's message only in the log; actionable codes are kept, every other becomes `Internal`
    /// (docs/services.md, "Peer calls, node table and scan caps").
    pub(super) fn peer_failure(&self, operation: &str, node_id: &str, error: &Status) -> Status {
        let message = format!("{operation} failed");
        let status = match error.code() {
            code @ (tonic::Code::PermissionDenied
            | tonic::Code::NotFound
            | tonic::Code::Unavailable
            | tonic::Code::DeadlineExceeded
            | tonic::Code::ResourceExhausted) => Status::new(code, message),
            // Every other code (Unknown, Internal, ...) is `Internal`: the peer's choice of a
            // code is not part of this node's contract, so a new `Code` needs no entry here.
            _ => Status::internal(message),
        };
        // Only a failure that says the peer cannot be used opens its breaker: the other codes
        // answer one request (a missing row, a refused tenant, a storage error on the peer), and
        // the breaker is shared by every caller.
        let peer_level = matches!(
            error.code(),
            tonic::Code::Unavailable | tonic::Code::DeadlineExceeded | tonic::Code::Unauthenticated
        );
        if !peer_level {
            self.note_peer_answered(node_id);
            tracing::warn!(%error, operation, node_id, "peer call failed");
        } else if self.peer_health.record_failure(node_id, status.code()) {
            tracing::warn!(%error, operation, node_id, "peer call failed");
        } else {
            tracing::debug!(%error, operation, node_id, "peer call failed again");
        }
        status
    }

    /// The status of a call that is not made because the breaker of `node_id` is open (see
    /// [`PeerHealth`](super::peer_health::PeerHealth)); `None` when the call may go ahead.
    fn refused_peer(&self, operation: &str, node_id: &str) -> Option<Status> {
        self.peer_health
            .refused(node_id)
            .map(|code| Status::new(code, format!("{operation} failed")))
    }

    /// Runs one RPC to a peer under [`PEER_CALL_TIMEOUT`]; a failure or the deadline is mapped
    /// by [`Self::peer_failure`]. Every dashboard peer call uses it, so a silent peer cannot hold
    /// a request (docs/services.md, "Peer calls, node table and scan caps").
    pub(super) async fn peer_call<T>(
        &self,
        operation: &str,
        node_id: &str,
        call: impl std::future::Future<Output = Result<T, Status>>,
    ) -> Result<T, Status> {
        if let Some(refused) = self.refused_peer(operation, node_id) {
            return Err(refused);
        }
        match tokio::time::timeout(PEER_CALL_TIMEOUT, call).await {
            Ok(Ok(answer)) => {
                self.note_peer_answered(node_id);
                Ok(answer)
            }
            Ok(Err(e)) => Err(self.peer_failure(operation, node_id, &e)),
            Err(_) => Err(self.peer_failure(
                operation,
                node_id,
                &Status::deadline_exceeded("peer call timed out"),
            )),
        }
    }

    /// Runs `work`, all the calls one request makes to the node `node_id`, under one overall
    /// `budget`; the failure is mapped by [`Self::peer_failure`]. Results `work` stored before
    /// the budget ran out stay with the caller (docs/services.md, "Peer calls, node table and
    /// scan caps").
    pub(super) async fn within_node_budget(
        &self,
        operation: &str,
        node_id: &str,
        budget: std::time::Duration,
        work: impl std::future::Future<Output = Result<(), Status>>,
    ) -> Result<(), Status> {
        match tokio::time::timeout(budget, work).await {
            Ok(outcome) => outcome,
            Err(_) => Err(self.peer_failure(
                operation,
                node_id,
                &Status::deadline_exceeded("node budget exhausted"),
            )),
        }
    }

    /// The status a caller sees when THIS node's own store fails: fixed text naming the
    /// `operation`, the detail only in the log (a store error can carry paths, SQL or another
    /// tenant's names), the same rule as [`Self::peer_failure`].
    pub(super) fn local_failure(operation: &str, error: &dyn std::fmt::Display) -> Status {
        crate::internal_failure::internal_failure(operation, error)
    }

    /// The one status for a node the caller cannot target (unknown, not in its node table, or
    /// unreachable), so the answer does not reveal whether a hidden node exists.
    pub(super) fn node_not_found() -> Status {
        Status::not_found("Node not found")
    }

    /// [`Self::node_not_found`] for a peer that is in the node table but cannot be connected to;
    /// the cause goes to the log only.
    pub(super) fn peer_unreachable(&self, node_id: &str, error: &dyn std::fmt::Display) -> Status {
        if self
            .peer_health
            .record_failure(node_id, tonic::Code::NotFound)
        {
            tracing::warn!(%error, node_id, "cannot reach the peer node");
        } else {
            tracing::debug!(%error, node_id, "still cannot reach the peer node");
        }
        Self::node_not_found()
    }

    /// Records that `node_id` answered; the first answer after a failure is logged.
    pub(super) fn note_peer_answered(&self, node_id: &str) {
        if self.peer_health.record_success(node_id) {
            tracing::info!(node_id, "peer node answers again");
        }
    }

    /// The registration of `node_id` in the cluster node table (the rows of `GetNodes`), or
    /// [`Self::node_not_found`].
    ///
    /// Decision: every node-targeted dashboard view resolves its node here, so only a registered
    /// node can be dialled. Full nodes are infrastructure, not tenant-filtered; thin nodes are
    /// never resolved (docs/services.md, "Peer calls, node table and scan caps").
    pub(super) async fn registered_node(&self, node_id: &str) -> Result<NodeRegistration, Status> {
        // "local" and "" name this node, like on every other node-targeted view.
        let local_id = self.local_node_id_string().await;
        let node_id = if Self::is_local_node_id(&local_id, node_id) {
            local_id.as_str()
        } else {
            node_id
        };
        self.registered_nodes()
            .await?
            .into_iter()
            .find(|node| node.node_id == node_id)
            .ok_or_else(Self::node_not_found)
    }

    /// The cluster node table without thin nodes: the registrations [`Self::registered_node`]
    /// searches, read once for callers that resolve many nodes (one application scan).
    ///
    /// Decision: a thin node serves no gRPC, so it is never resolved for a peer call
    /// (docs/services.md, "Peer calls, node table and scan caps").
    pub(super) async fn registered_nodes(&self) -> Result<Vec<NodeRegistration>, Status> {
        let mut nodes = self
            .read_node_table(&Self::node_topology_context(), None)
            .await?;
        nodes.retain(|node| !plexspaces_common::is_thin_node_id(&node.node_id));
        Ok(nodes)
    }

    /// The node table of `ctx` (optionally of one cluster), the one read behind every node view.
    /// Every row is read (thin rows included), but only full nodes count against the
    /// [`MAX_PAGE_SIZE`] limit.
    ///
    /// Decision: thin rows are read to the end and left out of the count, so a tenant's sessions
    /// cannot push the table over the limit and blind the dashboard. Rejected: counting the page
    /// as listed, where 1001 thin rows alone would fail every node view.
    ///
    /// # Errors
    /// `ResourceExhausted` when the table has more full nodes than the limit: a truncated table
    /// would make a registered node unreachable from the dashboard without telling anyone (see
    /// docs/services.md, "Peer calls, node table and scan caps").
    pub(super) async fn read_node_table(
        &self,
        ctx: &RequestContext,
        cluster: Option<&str>,
    ) -> Result<Vec<NodeRegistration>, Status> {
        let node_registry = self
            .service_locator
            .get_node_registry()
            .await
            .ok_or_else(|| Status::internal("NodeRegistry not available"))?;
        let nodes = plexspaces_actor::list_all_nodes(node_registry.as_ref(), ctx, cluster)
            .await
            .map_err(|e| Self::local_failure("Node list", &e))?;
        let full_nodes = nodes
            .iter()
            .filter(|node| !plexspaces_common::is_thin_node_id(&node.node_id));
        if full_nodes.count() > MAX_PAGE_SIZE {
            return Err(Status::resource_exhausted(NODE_TABLE_TOO_LARGE_MESSAGE));
        }
        Ok(nodes)
    }

    pub(super) async fn local_node_id_string(&self) -> String {
        self.service_locator
            .get_node_config()
            .await
            .map(|c| c.id)
            .unwrap_or_default()
    }

    /// Whether `node_id` names this node: empty, `"local"` or the node's own id.
    pub(crate) fn is_local_node_id(local_id: &str, node_id: &str) -> bool {
        node_id.is_empty() || node_id == "local" || node_id == local_id
    }

    /// Resolve the gRPC address of a remote node registered in the node table
    /// ([`Self::registered_node`]) and return a pooled channel.
    ///
    /// # Errors
    /// [`Self::node_not_found`] for an unregistered or unreachable node.
    pub(super) async fn get_remote_channel(
        &self,
        node_id: &str,
        service_type: plexspaces_actor::grpc_connection_manager::ServiceType,
    ) -> Result<plexspaces_actor::NodeChannel, Status> {
        let reg = self.registered_node(node_id).await?;
        self.connect_to_node(&reg, service_type).await
    }

    /// A pooled channel to the node `reg` registers, set up under [`PEER_CALL_TIMEOUT`].
    ///
    /// # Errors
    /// [`Self::node_not_found`] when the channel cannot be set up.
    pub(super) async fn connect_to_node(
        &self,
        reg: &NodeRegistration,
        service_type: plexspaces_actor::grpc_connection_manager::ServiceType,
    ) -> Result<plexspaces_actor::NodeChannel, Status> {
        let addr = plexspaces_common::dialable_node_address(&reg.node_address);
        let conn_mgr = self
            .service_locator
            .get_grpc_connection_manager()
            .await
            .ok_or_else(|| Status::internal("GrpcConnectionManager not available"))?;
        self.peer_connect(
            &reg.node_id,
            conn_mgr.get_connection(service_type, &reg.node_id, &addr),
        )
        .await
    }

    /// Runs a channel setup to a peer under [`PEER_CALL_TIMEOUT`]; a failure or an expired
    /// deadline is [`Self::peer_unreachable`].
    pub(super) async fn peer_connect<T, E: std::fmt::Display>(
        &self,
        node_id: &str,
        connect: impl std::future::Future<Output = Result<T, E>>,
    ) -> Result<T, Status> {
        if self.peer_health.refused(node_id).is_some() {
            return Err(Self::node_not_found());
        }
        match tokio::time::timeout(PEER_CALL_TIMEOUT, connect).await {
            Ok(Ok(channel)) => Ok(channel),
            Ok(Err(error)) => Err(self.peer_unreachable(node_id, &error)),
            Err(_) => Err(self.peer_unreachable(node_id, &"connection setup timed out")),
        }
    }
}

/// The text of the status returned when the node table has more rows than one page.
const NODE_TABLE_TOO_LARGE_MESSAGE: &str = "the node table is too large to list";

/// The most peer nodes one dashboard read talks to at the same time.
pub(super) const PEER_CALL_CONCURRENCY: usize = 8;

/// The longest one RPC to a peer node, or the setup of its channel, may take before the
/// dashboard gives up on it.
pub(super) const PEER_CALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// The longest the forwarded `GetObjects` and `GetServiceLinks` spend on one node in all: the
/// setup of its channel plus every call, so a node that is slow at each step cannot hold the
/// request for more than this (docs/services.md, "Peer calls, node table and scan caps").
pub(super) const PEER_NODE_BUDGET: std::time::Duration = std::time::Duration::from_secs(10);
