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

//! Tenant listing API endpoint.
//!
//! Kept separate because it reads the object registry under the caller's verified request
//! context rather than calling DashboardService, with its own (clamped) pagination.

use axum::{
    extract::Query,
    http::{HeaderMap, StatusCode},
    response::Json,
};
use std::collections::HashMap;

use plexspaces_proto::object_registry::v1::ObjectType;

use super::request::{caller_of, int_param, internal_failure, limit_param};
use super::HttpGatewayState;

/// `offset` (>= 0, default 0) and `limit` (see [`limit_param`]) of the tenant list; 400 for a
/// value that is not an integer or a negative limit.
fn tenant_page_bounds(params: &HashMap<String, String>) -> Result<(usize, usize), StatusCode> {
    let offset = int_param(params, "offset")?.unwrap_or(0).max(0) as usize;
    Ok((offset, limit_param(params)?))
}

/// API: List tenants visible to the current caller.
pub(super) async fn api_tenants(
    axum::extract::State((_, auth_disabled, _, service_locator, dashboard_service_opt, _)): axum::extract::State<
        HttpGatewayState,
    >,
    Query(params): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let dashboard_service = dashboard_service_opt.ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let object_registry = service_locator
        .get_object_registry()
        .await
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let (offset, limit) = tenant_page_bounds(&params)?;
    // The caller is the one the dashboard service builds for every dashboard request, from the
    // forwarded identity and the HTTP auth middleware's marker (`!auth_disabled`).
    let ctx = caller_of(&dashboard_service, &headers, !auth_disabled).await?;

    let total_size = object_registry
        .count_tenant_ids_by_object_type(&ctx, ObjectType::ObjectTypeApplication)
        .await
        .map_err(|error| internal_failure("tenant count", error.as_ref()))?;
    let tenants = object_registry
        .list_tenant_ids_by_object_type(&ctx, ObjectType::ObjectTypeApplication, offset, limit)
        .await
        .map_err(|error| internal_failure("tenant list", error.as_ref()))?
        .into_iter()
        .filter(|tenant_id| !tenant_id.is_empty())
        .map(|tenant_id| serde_json::json!({ "tenant_id": tenant_id }))
        .collect::<Vec<_>>();

    Ok(Json(serde_json::json!({
        "tenants": tenants,
        "page": {
            "total_size": total_size,
            "total_size_known": true,
            "offset": offset,
            "limit": limit,
            "has_next": offset + limit < total_size,
        }
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bounds(offset: Option<&str>, limit: Option<&str>) -> Result<(usize, usize), StatusCode> {
        let mut params = HashMap::new();
        for (key, value) in [("offset", offset), ("limit", limit)] {
            if let Some(value) = value {
                params.insert(key.to_string(), value.to_string());
            }
        }
        tenant_page_bounds(&params)
    }

    #[test]
    fn the_tenant_limit_follows_the_common_rule() {
        let default = plexspaces_common::DEFAULT_PAGE_SIZE;
        let max = plexspaces_common::MAX_PAGE_SIZE;
        assert_eq!(bounds(None, None), Ok((0, default)));
        assert_eq!(bounds(Some("-4"), Some("0")), Ok((0, default)));
        assert_eq!(bounds(Some("2"), Some("5")), Ok((2, 5)));
        assert_eq!(bounds(None, Some(&(max + 1).to_string())), Ok((0, max)));
        assert_eq!(bounds(None, Some("-1")), Err(StatusCode::BAD_REQUEST));
        assert_eq!(bounds(None, Some("x")), Err(StatusCode::BAD_REQUEST));
    }
}
