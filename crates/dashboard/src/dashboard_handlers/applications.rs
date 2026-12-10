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

//! Application list and detail API endpoints.
//!
//! Owns the application JSON shape and the per-application node count, which is derived from the
//! same `GetApplications` answer as the detail itself.

use axum::{
    extract::{Path, Query},
    http::{HeaderMap, StatusCode},
    response::Json,
};
use std::collections::HashMap;

use plexspaces_proto::application::v1::{ApplicationInfo, ApplicationMetrics};
use plexspaces_proto::dashboard::v1::{
    dashboard_service_server::DashboardService, GetActorsRequest, GetApplicationsRequest,
};
use plexspaces_services::dashboard_service::DashboardServiceImpl;

use super::actors::actor_info_to_json;
use super::request::{
    dashboard_request, http_status_of, insert_page, page_request, param, timestamp_to_json,
    ApiError,
};
use super::HttpGatewayState;

/// Serialize [`ApplicationMetrics`] for HTTP JSON (matches WASM host / `application_metrics_add` shape).
fn application_metrics_to_json(metrics: &ApplicationMetrics) -> serde_json::Value {
    serde_json::json!({
        "actor_counts": metrics.actor_counts,
        "supervisor_count": metrics.supervisor_count,
        "uptime_seconds": metrics.uptime_seconds,
        "message_count": metrics.message_count,
        "error_count": metrics.error_count,
        "counter_metrics": metrics.counter_metrics,
        "latency_totals_ms": metrics.latency_totals_ms,
        "latency_max_ms": metrics.latency_max_ms,
        "latency_samples": metrics.latency_samples,
    })
}

/// Fields common to the list and detail shapes. The list reports the deploy time as
/// `created_at`, the detail as `deployed_at`, so the caller names the timestamp key.
fn application_to_json(
    app: &ApplicationInfo,
    deployed_at_key: &str,
) -> serde_json::Map<String, serde_json::Value> {
    let mut app_json = serde_json::Map::new();
    app_json.insert(
        "application_id".to_string(),
        serde_json::Value::String(app.application_id.clone()),
    );
    app_json.insert(
        "name".to_string(),
        serde_json::Value::String(app.name.clone()),
    );
    app_json.insert(
        "version".to_string(),
        serde_json::Value::String(app.version.clone()),
    );
    app_json.insert(
        "status".to_string(),
        serde_json::Value::Number(app.status.into()),
    );
    // The namespace the application is registered under, which need not equal its name.
    app_json.insert(
        "namespace".to_string(),
        serde_json::Value::String(app.namespace.clone()),
    );
    app_json.insert(
        "tenant_id".to_string(),
        serde_json::Value::String(app.tenant_id.clone()),
    );
    if let Some(deployed_at) = &app.deployed_at {
        app_json.insert(deployed_at_key.to_string(), timestamp_to_json(deployed_at));
    }
    if let Some(m) = &app.metrics {
        app_json.insert("metrics".to_string(), application_metrics_to_json(m));
    }
    app_json
}

/// API: Get applications
pub(super) async fn api_applications(
    axum::extract::State((_, auth_disabled, _, _, dashboard_service_opt, _)): axum::extract::State<
        HttpGatewayState,
    >,
    Query(params): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, ApiError> {
    let dashboard_service = dashboard_service_opt.ok_or(StatusCode::SERVICE_UNAVAILABLE)?;

    let request = dashboard_request(
        GetApplicationsRequest {
            request_id: ulid::Ulid::new().to_string(),
            node_id: param(&params, "node_id"),
            tenant_id: param(&params, "tenant_id"),
            namespace: param(&params, "namespace"),
            name_pattern: param(&params, "name_pattern"),
            page: Some(page_request(&params)?),
        },
        &headers,
        !auth_disabled,
    );

    // A namespace the token does not hold is denied by the service (403), not an empty list.
    let apps_response = dashboard_service
        .get_applications(request)
        .await
        .map_err(|status| http_status_of(&status))?
        .into_inner();

    let apps: Vec<serde_json::Value> = apps_response
        .applications
        .iter()
        .map(|app| serde_json::Value::Object(application_to_json(app, "created_at")))
        .collect();

    let mut json = serde_json::Map::new();
    json.insert("applications".to_string(), serde_json::Value::Array(apps));
    insert_page(&mut json, apps_response.page);

    Ok(Json(serde_json::Value::Object(json)))
}

/// The application `name` (canonical id or display name) and the number of nodes it runs on, or
/// `NOT_FOUND`.
///
/// Decision: the node count is the number of rows of the SAME `GetApplications` answer that
/// share the application's name and tenant (the registry holds one row per node), so the detail
/// page needs one registry scan and the count follows the caller's visibility by construction.
/// Rejected alternative: a second direct registry query for the count (a second scan and a
/// second place to get the caller's scope right).
async fn find_application(
    dashboard_service: &DashboardServiceImpl,
    headers: &HeaderMap,
    auth_enabled: bool,
    name: &str,
) -> Result<(ApplicationInfo, u32), StatusCode> {
    let request = dashboard_request(
        GetApplicationsRequest {
            request_id: ulid::Ulid::new().to_string(),
            node_id: String::new(),
            tenant_id: String::new(),
            namespace: String::new(),
            name_pattern: name.to_string(),
            page: None,
        },
        headers,
        auth_enabled,
    );

    let apps_response = dashboard_service
        .get_applications(request)
        .await
        .map_err(|status| http_status_of(&status))?
        .into_inner();

    application_with_node_count(apps_response.applications, name).ok_or(StatusCode::NOT_FOUND)
}

/// The row of `name` (canonical id or display name) among `applications` and the number of rows
/// that share its name and tenant, one per node it runs on.
fn application_with_node_count(
    applications: Vec<ApplicationInfo>,
    name: &str,
) -> Option<(ApplicationInfo, u32)> {
    let app = applications
        .iter()
        .find(|a| a.application_id == name || a.name == name)
        .cloned()?;
    let node_count = applications
        .iter()
        .filter(|a| a.name == app.name && a.tenant_id == app.tenant_id)
        .count() as u32;
    Some((app, node_count))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(application_id: &str, name: &str, tenant: &str) -> ApplicationInfo {
        ApplicationInfo {
            application_id: application_id.to_string(),
            name: name.to_string(),
            tenant_id: tenant.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn the_node_count_is_the_rows_of_the_same_name_and_tenant() {
        let rows = vec![
            row("billing@n1", "billing", "acme"),
            row("billing@n2", "billing", "acme"),
            row("billing@n3", "billing", "globex"),
            row("ledger@n1", "ledger", "acme"),
        ];

        let (app, nodes) = application_with_node_count(rows.clone(), "billing").unwrap();
        assert_eq!((app.application_id.as_str(), nodes), ("billing@n1", 2));

        // The canonical id finds the same application; one row is one node.
        let (app, nodes) = application_with_node_count(rows.clone(), "ledger@n1").unwrap();
        assert_eq!((app.name.as_str(), nodes), ("ledger", 1));

        assert!(application_with_node_count(rows, "missing").is_none());
    }
}

/// API: Get application detail
pub(super) async fn api_application_detail(
    axum::extract::State((_, auth_disabled, _, _, dashboard_service_opt, _)): axum::extract::State<
        HttpGatewayState,
    >,
    Path(name): Path<String>,
    Query(_params): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let dashboard_service = dashboard_service_opt.ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let auth_enabled = !auth_disabled;

    let (app, node_count) =
        find_application(dashboard_service.as_ref(), &headers, auth_enabled, &name).await?;

    // The actors of the application are those of its REGISTERED namespace, which need not equal
    // its name; an application registered without one has no namespace to list.
    let actors = if app.namespace.is_empty() {
        Vec::new()
    } else {
        let actors_request = dashboard_request(
            GetActorsRequest {
                request_id: ulid::Ulid::new().to_string(),
                node_id: String::new(),
                tenant_id: app.tenant_id.clone(),
                namespace: app.namespace.clone(),
                actor_id_pattern: String::new(),
                actor_group: String::new(),
                actor_type: String::new(),
                status: String::new(),
                since: None,
                page: None,
                behavior_kind: String::new(),
            },
            &headers,
            auth_enabled,
        );
        dashboard_service
            .get_actors(actors_request)
            .await
            .map_err(|status| http_status_of(&status))?
            .into_inner()
            .actors
    };

    let mut app_json = application_to_json(&app, "deployed_at");
    app_json.insert(
        "node_count".to_string(),
        serde_json::Value::Number(node_count.into()),
    );

    let actors_json: Vec<serde_json::Value> = actors.iter().map(actor_info_to_json).collect();

    let mut json = serde_json::Map::new();
    json.insert(
        "application".to_string(),
        serde_json::Value::Object(app_json),
    );
    json.insert("actors".to_string(), serde_json::Value::Array(actors_json));

    Ok(Json(serde_json::Value::Object(json)))
}
