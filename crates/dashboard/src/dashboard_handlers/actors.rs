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

//! Actor list, detail and stop API endpoints.
//!
//! Owns the actor JSON shapes. The list and detail endpoints deliberately expose different
//! metric subsets, so each has its own serializer.

use axum::{
    extract::{Path, Query},
    http::{HeaderMap, StatusCode},
    response::Json,
};
use std::collections::HashMap;

use plexspaces_actor::ActorId;
use plexspaces_proto::dashboard::v1::{
    dashboard_service_server::DashboardService, ActorInfo, GetActorsRequest,
};
use plexspaces_services::dashboard_service::point_ctx;

use super::request::{
    caller_of, dashboard_request, http_status_of, insert_page, internal_failure, page_request,
    param, timestamp_to_json, ApiError,
};
use super::HttpGatewayState;

/// The identifying fields every actor view starts with.
fn actor_identity_json(actor: &ActorInfo) -> serde_json::Map<String, serde_json::Value> {
    let mut m = serde_json::Map::new();
    m.insert("actor_id".into(), actor.actor_id.clone().into());
    m.insert("actor_type".into(), actor.actor_type.clone().into());
    m.insert("actor_group".into(), actor.actor_group.clone().into());
    m.insert("namespace".into(), actor.namespace.clone().into());
    m.insert("tenant_id".into(), actor.tenant_id.clone().into());
    m.insert("node_id".into(), actor.node_id.clone().into());
    m.insert("status".into(), actor.status.clone().into());
    m.insert("behavior_kind".into(), actor.behavior_kind.clone().into());
    m
}

/// Actor row as shown in actor tables (also embedded in the application detail).
pub(super) fn actor_info_to_json(actor: &ActorInfo) -> serde_json::Value {
    let mut actor_json = actor_identity_json(actor);
    actor_json.insert("current_status".into(), actor.status.clone().into());
    let exit_status = match actor.status.as_str() {
        "failed" | "terminated" => actor.status.clone(),
        _ => String::new(),
    };
    actor_json.insert("exit_status".into(), exit_status.into());
    actor_json.insert(
        "journal_size_bytes".into(),
        serde_json::json!(actor.journal_size_bytes),
    );
    if let Some(checkpoint) = &actor.last_checkpoint {
        actor_json.insert("last_checkpoint".into(), timestamp_to_json(checkpoint));
    }
    if let Some(created_at) = &actor.created_at {
        actor_json.insert("created_at".into(), timestamp_to_json(created_at));
    }
    actor_json.insert(
        "metrics".into(),
        serde_json::json!({
            "messages_routed": actor.metrics.as_ref().map(|m| m.messages_routed).unwrap_or_default(),
            "local_deliveries": actor.metrics.as_ref().map(|m| m.local_deliveries).unwrap_or_default(),
            "remote_deliveries": actor.metrics.as_ref().map(|m| m.remote_deliveries).unwrap_or_default(),
            "failed_deliveries": actor.metrics.as_ref().map(|m| m.failed_deliveries).unwrap_or_default(),
            "error_total": actor.metrics.as_ref().map(|m| m.error_total).unwrap_or_default(),
            "spawn_total": actor.metrics.as_ref().map(|m| m.spawn_total).unwrap_or_default(),
        }),
    );
    serde_json::Value::Object(actor_json)
}

/// API: Get actors
pub(super) async fn api_actors(
    axum::extract::State((_, auth_disabled, _, _, dashboard_service_opt, _)): axum::extract::State<
        HttpGatewayState,
    >,
    Query(params): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, ApiError> {
    let dashboard_service = dashboard_service_opt.ok_or(StatusCode::SERVICE_UNAVAILABLE)?;

    let request = dashboard_request(
        GetActorsRequest {
            request_id: ulid::Ulid::new().to_string(),
            node_id: param(&params, "node_id"),
            tenant_id: param(&params, "tenant_id"),
            namespace: param(&params, "namespace"),
            actor_id_pattern: param(&params, "actor_id_pattern"),
            actor_group: param(&params, "actor_group"),
            actor_type: param(&params, "actor_type"),
            status: param(&params, "status"),
            since: None,
            page: Some(page_request(&params)?),
            behavior_kind: param(&params, "behavior_kind"),
        },
        &headers,
        !auth_disabled,
    );

    // A namespace the token does not hold is denied by the service (403), not an empty list.
    let actors_response = dashboard_service
        .get_actors(request)
        .await
        .map_err(|status| http_status_of(&status))?
        .into_inner();

    let actors: Vec<serde_json::Value> = actors_response
        .actors
        .iter()
        .map(actor_info_to_json)
        .collect();

    let mut json = serde_json::Map::new();
    json.insert("actors".to_string(), serde_json::Value::Array(actors));
    insert_page(&mut json, actors_response.page);

    Ok(Json(serde_json::Value::Object(json)))
}

/// Actor detail including the full per-actor metric set (adds `active`).
fn actor_detail_to_json(actor: &ActorInfo) -> serde_json::Value {
    let mut actor_json = actor_identity_json(actor);

    if let Some(metrics) = &actor.metrics {
        actor_json.insert(
            "metrics".into(),
            serde_json::json!({
                "spawn_total": metrics.spawn_total,
                "active": metrics.active,
                "messages_routed": metrics.messages_routed,
                "local_deliveries": metrics.local_deliveries,
                "remote_deliveries": metrics.remote_deliveries,
                "failed_deliveries": metrics.failed_deliveries,
                "error_total": metrics.error_total,
            }),
        );
    }

    if let Some(ts) = &actor.created_at {
        actor_json.insert("created_at".into(), timestamp_to_json(ts));
    }

    serde_json::Value::Object(actor_json)
}

/// API: Get actor detail
pub(super) async fn api_actor_detail(
    axum::extract::State((_, auth_disabled, _, _, dashboard_service_opt, _)): axum::extract::State<
        HttpGatewayState,
    >,
    Path(actor_id): Path<String>,
    Query(_params): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let dashboard_service = dashboard_service_opt.ok_or(StatusCode::SERVICE_UNAVAILABLE)?;

    // The service lists only the actors of namespaces the caller may see, so an id of another
    // namespace is `NOT_FOUND` here, never disclosed.
    let request = dashboard_request(
        GetActorsRequest {
            request_id: ulid::Ulid::new().to_string(),
            node_id: String::new(),
            tenant_id: String::new(),
            namespace: String::new(),
            actor_id_pattern: actor_id.clone(),
            actor_group: String::new(),
            actor_type: String::new(),
            status: String::new(),
            since: None,
            page: None,
            behavior_kind: String::new(),
        },
        &headers,
        !auth_disabled,
    );

    let actors_response = dashboard_service
        .get_actors(request)
        .await
        .map_err(|status| http_status_of(&status))?
        .into_inner();

    let actor = actors_response
        .actors
        .iter()
        .find(|a| a.actor_id == actor_id)
        .ok_or(StatusCode::NOT_FOUND)?;

    let mut json = serde_json::Map::new();
    json.insert("actor".to_string(), actor_detail_to_json(actor));

    Ok(Json(serde_json::Value::Object(json)))
}

/// API: Stop actor
pub(super) async fn api_actor_stop(
    axum::extract::State((_, auth_disabled, _, service_locator, dashboard_service_opt, _)): axum::extract::State<
        HttpGatewayState,
    >,
    Path(actor_id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let dashboard_service = dashboard_service_opt.ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let parsed_actor_id =
        ActorId::from_canonical(&actor_id).map_err(|_| StatusCode::BAD_REQUEST)?;
    let actor_factory = service_locator
        .get_actor_factory()
        .await
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    // The namespace the id names is authorized against the caller's grant before the stop: the
    // context keeps the grant, so a token holding ["a"] cannot stop an actor of "b". The caller
    // is the one the dashboard service builds for every dashboard request (forwarded identity
    // and the HTTP auth middleware's marker), and the context is its point scope in that
    // namespace, so a node without authentication acts in the no-auth tenant.
    let caller = caller_of(&dashboard_service, &headers, !auth_disabled).await?;
    let ctx = point_ctx(&caller, parsed_actor_id.namespace())
        .map_err(|status| http_status_of(&status))?;

    actor_factory
        .stop_actor(&ctx, &parsed_actor_id)
        .await
        .map_err(|error| internal_failure("stop actor", &error))?;

    Ok(Json(serde_json::json!({
        "actor_id": actor_id,
        "stopped": true
    })))
}

#[cfg(test)]
mod tests {
    use super::{actor_detail_to_json, actor_info_to_json};
    use plexspaces_proto::dashboard::v1::ActorInfo;
    use plexspaces_proto::metrics::v1::ActorMetrics;
    use serde_json::json;

    fn actor(status: &str) -> ActorInfo {
        ActorInfo {
            actor_id: "a@node".into(),
            actor_type: "Counter".into(),
            actor_group: "g".into(),
            namespace: "ns".into(),
            tenant_id: "t".into(),
            node_id: "node".into(),
            status: status.into(),
            behavior_kind: "gen_server".into(),
            journal_size_bytes: 7,
            metrics: Some(ActorMetrics {
                messages_routed: 5,
                active: 1,
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn list_and_detail_share_the_identity_fields() {
        let (list, detail) = (
            actor_info_to_json(&actor("running")),
            actor_detail_to_json(&actor("running")),
        );
        for key in [
            "actor_id",
            "actor_type",
            "actor_group",
            "namespace",
            "tenant_id",
            "node_id",
            "status",
            "behavior_kind",
        ] {
            assert_eq!(list[key], detail[key], "{key}");
        }
        assert_eq!(list["actor_id"], "a@node");
    }

    #[test]
    fn list_row_reports_exit_status_only_for_finished_actors() {
        assert_eq!(actor_info_to_json(&actor("running"))["exit_status"], "");
        assert_eq!(
            actor_info_to_json(&actor("failed"))["exit_status"],
            "failed"
        );
        assert_eq!(
            actor_info_to_json(&actor("terminated"))["exit_status"],
            "terminated"
        );
        assert_eq!(
            actor_info_to_json(&actor("running"))["current_status"],
            "running"
        );
        assert_eq!(
            actor_info_to_json(&actor("running"))["journal_size_bytes"],
            7
        );
    }

    #[test]
    fn list_and_detail_expose_different_metric_subsets() {
        let list = actor_info_to_json(&actor("running"));
        assert_eq!(list["metrics"]["messages_routed"], 5);
        assert!(list["metrics"].get("active").is_none());

        let detail = actor_detail_to_json(&actor("running"));
        assert_eq!(detail["metrics"]["messages_routed"], 5);
        assert_eq!(detail["metrics"]["active"], json!(1));
    }
}
