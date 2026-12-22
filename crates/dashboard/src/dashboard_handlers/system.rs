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

//! Node-level configuration API endpoints: dependency health, service links, system info.
//!
//! Grouped because each reports how this node is wired up (external dependencies, outbound
//! service links, build and security posture) rather than runtime resources.

use axum::{
    extract::Query,
    http::{HeaderMap, StatusCode},
    response::Json,
};
use std::collections::HashMap;

use plexspaces_proto::dashboard::v1::{
    dashboard_service_server::DashboardService, GetDependencyHealthRequest, GetServiceLinksRequest,
};

use super::request::{dashboard_request, http_status_of, param};
use super::HttpGatewayState;

/// API: Get dependencies
pub(super) async fn api_dependencies(
    axum::extract::State((_, auth_disabled, _, _, dashboard_service_opt, _)): axum::extract::State<
        HttpGatewayState,
    >,
    Query(params): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let dashboard_service = dashboard_service_opt.ok_or(StatusCode::SERVICE_UNAVAILABLE)?;

    let include_non_critical = params
        .get("include_non_critical")
        .and_then(|s| s.parse().ok())
        .unwrap_or(true);

    let request = dashboard_request(
        GetDependencyHealthRequest {
            request_id: ulid::Ulid::new().to_string(),
            node_id: param(&params, "node_id"),
            include_non_critical,
        },
        &headers,
        !auth_disabled,
    );

    let deps_response =
        DashboardService::get_dependency_health(dashboard_service.as_ref(), request)
            .await
            .map_err(|status| http_status_of(&status))?
            .into_inner();

    let mut json = serde_json::Map::new();
    if let Some(health_check) = deps_response.health_check {
        let deps: Vec<serde_json::Value> = health_check
            .dependency_checks
            .iter()
            .map(|dep| serde_json::json!({ "name": dep.name, "status": dep.status }))
            .collect();
        json.insert(
            "health_check".to_string(),
            serde_json::json!({
                "overall_status": health_check.overall_status,
                "dependency_checks": deps,
            }),
        );
    }

    Ok(Json(serde_json::Value::Object(json)))
}

/// API: Get service links
pub(super) async fn api_service_links(
    axum::extract::State((_, auth_disabled, _, _, dashboard_service_opt, _)): axum::extract::State<
        HttpGatewayState,
    >,
    Query(params): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let dashboard_service = dashboard_service_opt.ok_or(StatusCode::SERVICE_UNAVAILABLE)?;

    let request = dashboard_request(
        GetServiceLinksRequest {
            request_id: ulid::Ulid::new().to_string(),
            node_id: param(&params, "node_id"),
            tenant_id: param(&params, "tenant_id"),
        },
        &headers,
        !auth_disabled,
    );

    let inner = dashboard_service
        .get_service_links(request)
        .await
        .map_err(|status| http_status_of(&status))?
        .into_inner();

    let links: Vec<serde_json::Value> = inner
        .service_links
        .iter()
        .map(service_link_to_json)
        .collect();

    Ok(Json(serde_json::json!({ "service_links": links })))
}

/// One service link as the dashboard shows it; credentials sources (env var names, default
/// headers) are deliberately not exposed.
fn service_link_to_json(l: &plexspaces_proto::node::v1::ServiceLinkConfig) -> serde_json::Value {
    serde_json::json!({
        "name": l.name,
        "transport": l.transport,
        "base_url": l.base_url,
        "policy_template": l.policy_template,
        "api_key_header_name": l.api_key_header_name,
    })
}

/// API: Get system info (version, build date, git commit, security status)
/// Uses build-time constants from build.rs and runtime security config.
pub(super) async fn api_system_info(
    axum::extract::State((_, auth_disabled, _, service_locator, _, _)): axum::extract::State<
        HttpGatewayState,
    >,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let security_config = service_locator
        .get_runtime_config()
        .await
        .and_then(|runtime| runtime.security);
    let mtls_enabled = security_config
        .as_ref()
        .and_then(|sc| sc.mtls.as_ref())
        .map(|m| m.enable_mtls)
        .unwrap_or(false);
    let auth_enabled = !auth_disabled;
    let oidc_enabled = security_config
        .as_ref()
        .and_then(|sc| sc.oidc.as_ref())
        .map(|o| o.enabled)
        .unwrap_or(false);

    Ok(Json(serde_json::json!({
        "version": env!("CARGO_PKG_VERSION"),
        "build_date": option_env!("PLEXSPACES_BUILD_DATE").unwrap_or("unknown"),
        "git_commit": option_env!("PLEXSPACES_GIT_COMMIT").unwrap_or("unknown"),
        "mtls_enabled": mtls_enabled,
        "auth_enabled": auth_enabled,
        "oidc_enabled": oidc_enabled,
    })))
}

#[cfg(test)]
mod tests {
    use super::service_link_to_json;
    use plexspaces_proto::node::v1::ServiceLinkConfig;
    use serde_json::json;

    #[test]
    fn service_link_maps_to_the_dashboard_keys_without_credential_sources() {
        let link = ServiceLinkConfig {
            name: "payments-api".to_string(),
            transport: 1,
            base_url: "https://api.example.com".to_string(),
            policy_template: Some("strict".to_string()),
            api_key_header_name: Some("X-API-Key".to_string()),
            api_key_env_var: Some("PAYMENTS_KEY".to_string()),
            bearer_token_env_var: Some("PAYMENTS_TOKEN".to_string()),
            ..Default::default()
        };
        assert_eq!(
            service_link_to_json(&link),
            json!({
                "name": "payments-api",
                "transport": 1,
                "base_url": "https://api.example.com",
                "policy_template": "strict",
                "api_key_header_name": "X-API-Key",
            })
        );
    }

    #[test]
    fn unset_optional_link_settings_are_null() {
        let rendered = service_link_to_json(&ServiceLinkConfig::default());
        assert_eq!(rendered["policy_template"], serde_json::Value::Null);
        assert_eq!(rendered["api_key_header_name"], serde_json::Value::Null);
    }
}
