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

//! Cluster summary and node API endpoints.
//!
//! Owns the node/summary JSON shapes and the rule that node addresses (cluster topology) are
//! only revealed on a node without authentication.

use axum::{
    extract::{Path, Query},
    http::{HeaderMap, StatusCode},
    response::Json,
};
use std::collections::HashMap;

use plexspaces_proto::dashboard::v1::{
    dashboard_service_server::DashboardService, GetNodeDashboardRequest, GetNodesRequest,
    GetSummaryRequest,
};

use super::request::{
    dashboard_request, http_status_of, insert_page, page_request, param, timestamp_to_json,
    ApiError,
};
use super::HttpGatewayState;

fn node_metrics_to_json(metrics: &plexspaces_proto::node::v1::NodeMetrics) -> serde_json::Value {
    serde_json::json!({
        "node_id": metrics.node_id,
        "cluster_name": metrics.cluster_name,
        "memory_used_bytes": metrics.memory_used_bytes,
        "memory_available_bytes": metrics.memory_available_bytes,
        "cpu_usage_percent": metrics.cpu_usage_percent,
        "uptime_seconds": metrics.uptime_seconds,
        "messages_routed": metrics.messages_routed,
        "local_deliveries": metrics.local_deliveries,
        "remote_deliveries": metrics.remote_deliveries,
        "failed_deliveries": metrics.failed_deliveries,
        "active_actors": metrics.active_actors,
        "connected_nodes": metrics.connected_nodes,
        "shard_groups_created": metrics.shard_groups_created,
        "shard_messages_sent": metrics.shard_messages_sent,
        "shard_messages_received": metrics.shard_messages_received,
        "shard_operations_total": metrics.shard_operations_total,
        "shard_operations_failed": metrics.shard_operations_failed,
    })
}

fn node_to_json(node: &plexspaces_proto::node::v1::Node) -> serde_json::Value {
    let mut node_json = serde_json::Map::new();
    node_json.insert("id".to_string(), serde_json::Value::String(node.id.clone()));
    node_json.insert(
        "cluster_name".to_string(),
        serde_json::Value::String(node.cluster_name.clone()),
    );
    node_json.insert(
        "node_address".to_string(),
        serde_json::Value::String(node.node_address.clone()),
    );
    node_json.insert(
        "status".to_string(),
        serde_json::Value::Number(node.status.into()),
    );
    if let Some(last_heartbeat) = &node.last_heartbeat {
        node_json.insert("last_heartbeat".to_string(), timestamp_to_json(last_heartbeat));
    }
    if let Some(created_at) = &node.created_at {
        node_json.insert("created_at".to_string(), timestamp_to_json(created_at));
    }
    if let Some(metrics) = &node.metrics {
        node_json.insert("metrics".to_string(), node_metrics_to_json(metrics));
    }
    serde_json::Value::Object(node_json)
}

/// `actors_by_type` counts as a JSON object.
fn actors_by_type_to_json(
    actors_by_type: HashMap<String, impl Into<serde_json::Number>>,
) -> serde_json::Value {
    serde_json::Value::Object(
        actors_by_type
            .into_iter()
            .map(|(k, v)| (k, serde_json::Value::Number(v.into())))
            .collect(),
    )
}

/// API: Get summary
pub(super) async fn api_summary(
    axum::extract::State((_, auth_disabled, _, _, dashboard_service_opt, _)): axum::extract::State<
        HttpGatewayState,
    >,
    Query(params): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let dashboard_service = dashboard_service_opt.ok_or(StatusCode::SERVICE_UNAVAILABLE)?;

    let request = dashboard_request(
        GetSummaryRequest {
            request_id: ulid::Ulid::new().to_string(),
            tenant_id: param(&params, "tenant_id"),
            node_id: param(&params, "node_id"),
            cluster_id: param(&params, "cluster_id"),
            since: None,
        },
        &headers,
        !auth_disabled,
    );

    let summary = DashboardService::get_summary(dashboard_service.as_ref(), request)
        .await
        .map_err(|status| http_status_of(&status))?
        .into_inner();

    // Proto types don't implement Serialize, so the JSON is assembled by hand.
    let mut json = serde_json::Map::new();
    json.insert(
        "total_clusters".to_string(),
        serde_json::Value::Number(summary.total_clusters.into()),
    );
    json.insert(
        "total_nodes".to_string(),
        serde_json::Value::Number(summary.total_nodes.into()),
    );
    json.insert(
        "total_tenants".to_string(),
        serde_json::Value::Number(summary.total_tenants.into()),
    );
    json.insert(
        "total_applications".to_string(),
        serde_json::Value::Number(summary.total_applications.into()),
    );
    json.insert(
        "actors_by_type".to_string(),
        actors_by_type_to_json(summary.actors_by_type),
    );
    if let Some(since) = summary.since {
        json.insert("since".to_string(), timestamp_to_json(&since));
    }
    if let Some(until) = summary.until {
        json.insert("until".to_string(), timestamp_to_json(&until));
    }

    Ok(Json(serde_json::Value::Object(json)))
}

/// API: Get nodes
pub(super) async fn api_nodes(
    axum::extract::State((_, auth_disabled, _, _, dashboard_service_opt, _)): axum::extract::State<
        HttpGatewayState,
    >,
    Query(params): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, ApiError> {
    let dashboard_service = dashboard_service_opt.ok_or(StatusCode::SERVICE_UNAVAILABLE)?;

    let request = dashboard_request(
        GetNodesRequest {
            request_id: ulid::Ulid::new().to_string(),
            tenant_id: param(&params, "tenant_id"),
            cluster_id: param(&params, "cluster_id"),
            page: Some(page_request(&params)?),
        },
        &headers,
        !auth_disabled,
    );

    let nodes_response = DashboardService::get_nodes(dashboard_service.as_ref(), request)
        .await
        .map_err(|status| http_status_of(&status))?
        .into_inner();

    let nodes: Vec<serde_json::Value> = nodes_response
        .nodes
        .iter()
        .map(node_to_json)
        .collect();

    let mut json = serde_json::Map::new();
    json.insert("nodes".to_string(), serde_json::Value::Array(nodes));
    insert_page(&mut json, nodes_response.page);

    Ok(Json(serde_json::Value::Object(json)))
}

/// API: Get node dashboard
pub(super) async fn api_node_dashboard(
    axum::extract::State((_, auth_disabled, _, _, dashboard_service_opt, _)): axum::extract::State<
        HttpGatewayState,
    >,
    Path(node_id): Path<String>,
    Query(_params): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let dashboard_service = dashboard_service_opt.ok_or(StatusCode::SERVICE_UNAVAILABLE)?;

    let request = dashboard_request(
        GetNodeDashboardRequest {
            request_id: ulid::Ulid::new().to_string(),
            node_id,
            since: None,
        },
        &headers,
        !auth_disabled,
    );

    let dashboard = DashboardService::get_node_dashboard(dashboard_service.as_ref(), request)
        .await
        .map_err(|status| http_status_of(&status))?
        .into_inner();

    // Proto types don't implement Serialize, so the JSON is assembled by hand.
    let mut json = serde_json::Map::new();

    if let Some(node) = &dashboard.node {
        json.insert("node".to_string(), node_to_json(node));
    }

    if let Some(metrics) = dashboard.node_metrics {
        json.insert("node_metrics".to_string(), node_metrics_to_json(&metrics));
    }

    if let Some(summary) = dashboard.summary {
        let mut summary_json = serde_json::Map::new();
        summary_json.insert(
            "total_tenants".to_string(),
            serde_json::Value::Number(summary.total_tenants.into()),
        );
        summary_json.insert(
            "total_applications".to_string(),
            serde_json::Value::Number(summary.total_applications.into()),
        );
        summary_json.insert(
            "actors_by_type".to_string(),
            actors_by_type_to_json(summary.actors_by_type),
        );
        json.insert(
            "summary".to_string(),
            serde_json::Value::Object(summary_json),
        );
    }

    Ok(Json(serde_json::Value::Object(json)))
}

#[cfg(test)]
mod tests {
    use super::node_to_json;
    use plexspaces_proto::node::v1::{Node, NodeMetrics};

    #[test]
    fn node_to_json_includes_metrics_used_by_dashboard_tables() {
        let node = Node {
            id: "node-a".to_string(),
            cluster_name: "cluster-a".to_string(),
            node_address: "http://node-a:9000".to_string(),
            status: 1,
            metrics: Some(NodeMetrics {
                node_id: "node-a".to_string(),
                cluster_name: "cluster-a".to_string(),
                cpu_usage_percent: 37.5,
                memory_used_bytes: 256,
                memory_available_bytes: 768,
                messages_routed: 42,
                failed_deliveries: 3,
                active_actors: 9,
                ..Default::default()
            }),
            ..Default::default()
        };

        let value = node_to_json(&node);

        assert_eq!(value["id"], "node-a");
        assert_eq!(value["cluster_name"], "cluster-a");
        assert_eq!(value["node_address"], "http://node-a:9000");
        assert_eq!(value["metrics"]["messages_routed"], 42);
        assert_eq!(value["metrics"]["active_actors"], 9);
        assert_eq!(value["metrics"]["failed_deliveries"], 3);
        assert_eq!(value["metrics"]["cpu_usage_percent"], 37.5);
    }
}
