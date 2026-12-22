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

//! The node table: rows from the node registry merged with the local node's live metrics, and
//! the `GetNodes` RPC.

use chrono::Utc;
use futures::StreamExt;
use prost_types::Timestamp;
use std::collections::{HashMap, HashSet};
use tonic::{Request, Response, Status};

use plexspaces_proto::dashboard::v1::{GetNodesRequest, GetNodesResponse};
use plexspaces_proto::node::v1::{
    Node as ProtoNode, NodeMetrics as ProtoNodeMetrics, NodeRegistration, NodeStatus, NodeType,
};

use super::remote::PEER_CALL_CONCURRENCY;
use super::scope::{tenant_view_of_node_metrics, RequestScope};
use super::service::DashboardServiceImpl;

/// A registry registration as a dashboard row (no live metrics).
fn node_from_registration(reg: NodeRegistration) -> ProtoNode {
    ProtoNode {
        id: reg.node_id.clone(),
        node_type: NodeType::NodeTypeProcess as i32,
        status: reg.status,
        capabilities: None,
        metadata: None,
        created_at: reg.registered_at,
        last_heartbeat: reg.last_heartbeat,
        metrics: None,
        mtls_identity: None,
        public_certificate: vec![],
        auto_generate_certs: false,
        cluster_name: reg.capabilities.get("cluster").cloned().unwrap_or_default(),
        node_address: reg.node_address.clone(),
        actor_ids: vec![],
    }
}

impl DashboardServiceImpl {
    pub(super) async fn get_nodes_impl(
        &self,
        request: Request<GetNodesRequest>,
    ) -> Result<Response<GetNodesResponse>, Status> {
        let (metadata, extensions, req) = request.into_parts();
        let scope = self
            .scope_of_request(&metadata, &extensions, &req.tenant_id)
            .await?;
        let system_scope = scope.system_scope;
        let cluster_id = if req.cluster_id.is_empty() {
            None
        } else {
            Some(req.cluster_id.clone())
        };
        let page_request = req.page;

        let (all_nodes, registrations) = self
            .node_rows_with_registrations(cluster_id, &scope)
            .await?;
        let (mut paginated_nodes, page_response) = Self::apply_pagination(all_nodes, page_request)?;
        let local_id = self.local_node_id_string().await;
        self.attach_peer_metrics(&mut paginated_nodes, &registrations, &local_id)
            .await;
        if !system_scope {
            for node in &mut paginated_nodes {
                node.metrics = node.metrics.take().map(tenant_view_of_node_metrics);
                node.cluster_name.clear();
                node.node_address.clear();
            }
        }

        Ok(Response::new(GetNodesResponse {
            request_id: req.request_id.clone(),
            nodes: paginated_nodes,
            page: Some(page_response),
        }))
    }

    /// Convert local node to proto (sysinfo + unified Prometheus counters).
    pub(super) async fn node_to_proto(&self) -> Result<ProtoNode, Status> {
        let cfg = self
            .service_locator
            .get_node_config()
            .await
            .filter(|c| !c.id.is_empty())
            .ok_or_else(|| Status::internal("NodeConfig not registered in ServiceLocator"))?;

        let metrics = crate::node_service::snapshot_local_node_metrics(
            self.service_locator.clone(),
            cfg.id.clone(),
            self.started_at.elapsed().as_secs(),
            crate::node_service::host_memory_available_bytes(&self.host_metrics).await,
            self.process_sampler.clone(),
            self.metrics.as_ref(),
        )
        .await;

        let now = Utc::now();
        Ok(ProtoNode {
            id: metrics.node_id.clone(),
            node_type: NodeType::NodeTypeProcess as i32,
            status: NodeStatus::NodeStatusReady as i32,
            capabilities: None,
            metadata: None,
            created_at: None,
            last_heartbeat: Some(Timestamp {
                seconds: now.timestamp(),
                nanos: now.timestamp_subsec_nanos() as i32,
            }),
            actor_ids: vec![],
            metrics: Some(metrics.clone()),
            mtls_identity: None,
            public_certificate: vec![],
            auto_generate_certs: false,
            cluster_name: metrics.cluster_name.clone(),
            node_address: plexspaces_common::dialable_node_address(
                if cfg.grpc_address.is_empty() {
                    &cfg.listen_addr
                } else {
                    &cfg.grpc_address
                },
            ),
        })
    }

    /// Dashboard node table rows, sorted by id: rows come only from
    /// [`NodeRegistry::list_nodes`], without the metrics of peers (see
    /// [`Self::attach_peer_metrics`]).
    ///
    /// If this process has a node id, live metrics and heartbeat are merged into that row when it
    /// appears in the registry. If the local node is not registered yet but matches the cluster
    /// filter, a single row is appended so the UI is not empty during bootstrap.
    pub(super) async fn nodes_from_registry_for_dashboard(
        &self,
        cluster_id: Option<String>,
        scope: &RequestScope,
    ) -> Result<Vec<ProtoNode>, Status> {
        Ok(self
            .node_rows_with_registrations(cluster_id, scope)
            .await?
            .0)
    }

    /// [`Self::nodes_from_registry_for_dashboard`] plus the registrations the rows came from,
    /// so one request reads the node table once.
    ///
    /// Decision: a caller that is not the system scope sees only the thin nodes of its own tenant
    /// (`context_owns_node`); full nodes are infrastructure (docs/services.md, "Peer calls, node
    /// table and scan caps").
    async fn node_rows_with_registrations(
        &self,
        cluster_id: Option<String>,
        scope: &RequestScope,
    ) -> Result<(Vec<ProtoNode>, Vec<NodeRegistration>), Status> {
        let mut registrations = self
            .read_node_table(&Self::node_topology_context(), cluster_id.as_deref())
            .await?;
        registrations.retain(|reg| {
            !plexspaces_common::is_thin_node_id(&reg.node_id)
                || scope.system_scope
                || crate::node_registry::context_owns_node(&scope.caller, &reg.node_id)
        });
        self.peer_health.retain_known(
            &registrations
                .iter()
                .map(|reg| reg.node_id.as_str())
                .collect(),
        );
        let mut nodes: Vec<ProtoNode> = registrations
            .iter()
            .cloned()
            .map(node_from_registration)
            .collect();

        if let Some(cfg) = self
            .service_locator
            .get_node_config()
            .await
            .filter(|c| !c.id.is_empty())
        {
            let matches_cluster = cluster_id
                .as_ref()
                .is_none_or(|cid| !cfg.cluster_name.is_empty() && cfg.cluster_name == *cid);
            self.merge_local_node_row(&mut nodes, &cfg.id, matches_cluster)
                .await;
        }

        let mut seen = HashSet::new();
        nodes.retain(|node| seen.insert(node.id.clone()));
        nodes.sort_by(|a, b| a.id.cmp(&b.id));
        Ok((nodes, registrations))
    }

    /// Fills in the metrics of the peer rows of `page` (the rows of one page of the node table
    /// whose `table` registrations are given).
    ///
    /// Decision: paging comes first, so a page view makes at most one bounded peer call per page
    /// row; a peer that fails keeps a row without metrics (docs/services.md, "Peer calls, node
    /// table and scan caps").
    async fn attach_peer_metrics(
        &self,
        page: &mut [ProtoNode],
        table: &[NodeRegistration],
        local_id: &str,
    ) {
        let registrations: Vec<NodeRegistration> = page
            .iter()
            .filter(|node| node.metrics.is_none() && !Self::is_local_node_id(local_id, &node.id))
            .filter_map(|node| {
                table
                    .iter()
                    .find(|reg| {
                        reg.node_id == node.id && !plexspaces_common::is_thin_node_id(&reg.node_id)
                    })
                    .cloned()
            })
            .collect();
        let mut answers: HashMap<String, ProtoNodeMetrics> = futures::stream::iter(registrations)
            .map(|reg| async move {
                let answer = self.query_remote_node_metrics(&reg).await;
                (reg.node_id, answer)
            })
            .buffer_unordered(PEER_CALL_CONCURRENCY)
            .filter_map(|(id, answer)| async move { answer.ok().map(|metrics| (id, metrics)) })
            .collect()
            .await;
        for node in page {
            if let Some(metrics) = answers.remove(&node.id) {
                node.metrics = Some(metrics);
            }
        }
    }

    /// Merges the live local node into its registry row, or appends it when it is not
    /// registered yet and matches the cluster filter.
    async fn merge_local_node_row(
        &self,
        nodes: &mut Vec<ProtoNode>,
        local_id: &str,
        matches_cluster: bool,
    ) {
        if let Ok(mut local) = self.node_to_proto().await {
            if let Some(n) = nodes.iter_mut().find(|n| n.id == local_id) {
                n.metrics = local.metrics.take();
                if local.last_heartbeat.is_some() {
                    n.last_heartbeat = local.last_heartbeat.take();
                }
            } else if matches_cluster {
                nodes.push(local);
            }
        }
    }

    /// The row of a registered peer, with its live metrics when the peer answers (`None`
    /// otherwise).
    pub(super) async fn remote_node_with_metrics(
        &self,
        node_id: &str,
    ) -> Result<(ProtoNode, Option<ProtoNodeMetrics>), Status> {
        let reg = self.registered_node(node_id).await?;
        let metrics = self.query_remote_node_metrics(&reg).await.ok();
        Ok((node_from_registration(reg), metrics))
    }

    /// Remote `GetMetrics` of the node `reg` registers, over a pooled channel to its registered
    /// address; the same shape as `node_service::snapshot_local_node_metrics`.
    async fn query_remote_node_metrics(
        &self,
        reg: &NodeRegistration,
    ) -> Result<ProtoNodeMetrics, Status> {
        use plexspaces_actor::grpc_connection_manager::ServiceType;
        use plexspaces_proto::node::v1::node_service_client::NodeServiceClient;
        use plexspaces_proto::node::v1::GetMetricsRequest;

        let channel = self
            .connect_to_node(reg, ServiceType::ServiceNameNodeService)
            .await?;
        let mut client = plexspaces_actor::grpc_client!(NodeServiceClient, channel);
        self.peer_call(
            "Remote node metrics",
            &reg.node_id,
            client.get_metrics(plexspaces_actor::internal_request(GetMetricsRequest {
                request_id: ulid::Ulid::new().to_string(),
                node_id: reg.node_id.clone(),
                include_extended: false,
            })),
        )
        .await
        .map(|r| r.into_inner())
    }
}
