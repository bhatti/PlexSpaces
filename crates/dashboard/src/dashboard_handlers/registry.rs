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

//! Object registry, key/value and tuplespace browsing API endpoints.
//!
//! These three views share one shape: a read-only DashboardService query rendered as a table,
//! with no per-resource authorization logic beyond the forwarded scope headers.

use axum::{
    extract::Query,
    http::{HeaderMap, StatusCode},
    response::Json,
};
use std::collections::HashMap;

use plexspaces_proto::dashboard::v1::{
    dashboard_service_server::DashboardService, GetKeyValuesRequest, GetObjectsRequest,
    GetTupleSpacesRequest,
};

use super::request::{
    dashboard_request, http_status_of, insert_page, page_request, param, timestamp_to_json,
    ApiError,
};
use super::HttpGatewayState;

fn object_to_json(
    obj: &plexspaces_proto::object_registry::v1::ObjectRegistration,
) -> serde_json::Value {
    let mut m = serde_json::Map::new();
    m.insert("object_id".into(), obj.object_id.clone().into());
    m.insert("object_type".into(), obj.object_type.into());
    m.insert("object_category".into(), obj.object_category.clone().into());
    m.insert("health_status".into(), obj.health_status.into());
    m.insert("tenant_id".into(), obj.tenant_id.clone().into());
    m.insert("namespace".into(), obj.namespace.clone().into());
    m.insert(
        "labels".into(),
        serde_json::Value::Array(
            obj.labels
                .iter()
                .map(|s| serde_json::Value::String(s.clone()))
                .collect(),
        ),
    );
    if let Some(ts) = &obj.last_heartbeat {
        m.insert("last_heartbeat".into(), timestamp_to_json(ts));
    }
    if let Some(ts) = &obj.created_at {
        m.insert("created_at".into(), timestamp_to_json(ts));
    }
    serde_json::Value::Object(m)
}

/// API: Get object registry entries
pub(super) async fn api_objects(
    axum::extract::State((_, auth_disabled, _, _, dashboard_service_opt, _)): axum::extract::State<
        HttpGatewayState,
    >,
    Query(params): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, ApiError> {
    let dashboard_service = dashboard_service_opt.ok_or(StatusCode::SERVICE_UNAVAILABLE)?;

    let request = dashboard_request(
        GetObjectsRequest {
            request_id: ulid::Ulid::new().to_string(),
            node_id: param(&params, "node_id"),
            tenant_id: param(&params, "tenant_id"),
            namespace: param(&params, "namespace"),
            object_type: param(&params, "object_type"),
            health_status: param(&params, "health_status"),
            id_pattern: param(&params, "id_pattern"),
            page: Some(page_request(&params)?),
        },
        &headers,
        !auth_disabled,
    );

    // A namespace the token does not hold is denied by the service (403), not an empty list.
    let inner = dashboard_service
        .get_objects(request)
        .await
        .map_err(|status| http_status_of(&status))?
        .into_inner();

    let objects: Vec<serde_json::Value> = inner.objects.iter().map(object_to_json).collect();

    let mut json = serde_json::Map::new();
    json.insert("objects".into(), serde_json::Value::Array(objects));
    insert_page(&mut json, inner.page);

    Ok(Json(serde_json::Value::Object(json)))
}

/// API: Get key/value store entries
pub(super) async fn api_keyvalues(
    axum::extract::State((_, auth_disabled, _, _, dashboard_service_opt, _)): axum::extract::State<
        HttpGatewayState,
    >,
    Query(params): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, ApiError> {
    let dashboard_service = dashboard_service_opt.ok_or(StatusCode::SERVICE_UNAVAILABLE)?;

    let request = dashboard_request(
        GetKeyValuesRequest {
            request_id: ulid::Ulid::new().to_string(),
            node_id: param(&params, "node_id"),
            tenant_id: param(&params, "tenant_id"),
            namespace: param(&params, "namespace"),
            prefix: param(&params, "prefix"),
            page: Some(page_request(&params)?),
        },
        &headers,
        !auth_disabled,
    );

    // A namespace the token does not hold is denied by the service (403).
    let inner = dashboard_service
        .get_key_values(request)
        .await
        .map_err(|status| http_status_of(&status))?
        .into_inner();

    let entries: Vec<serde_json::Value> = inner
        .entries
        .iter()
        .map(|e| {
            serde_json::json!({
                "key": e.key,
                "value_preview": e.value_preview,
                "size_bytes": e.size_bytes,
            })
        })
        .collect();

    let mut json = serde_json::Map::new();
    json.insert("entries".into(), serde_json::Value::Array(entries));
    insert_page(&mut json, inner.page);

    Ok(Json(serde_json::Value::Object(json)))
}

/// One tuple field as plain JSON; binary payloads are summarised, not inlined.
fn tuple_field_to_json(f: &plexspaces_proto::tuplespace::v1::TupleField) -> serde_json::Value {
    use plexspaces_proto::tuplespace::v1::tuple_field::Value as TFV;
    match &f.value {
        Some(TFV::String(sv)) => serde_json::Value::String(sv.clone()),
        Some(TFV::Integer(iv)) => serde_json::json!(iv),
        Some(TFV::Float(fv)) => serde_json::json!(fv),
        Some(TFV::Boolean(bv)) => serde_json::Value::Bool(*bv),
        Some(TFV::Binary(bts)) => serde_json::Value::String(format!("<bytes:{}>", bts.len())),
        Some(TFV::Null(_)) | Some(TFV::Wildcard(_)) | None => serde_json::Value::Null,
    }
}

fn tuple_space_to_json(
    s: &plexspaces_proto::dashboard::v1::TupleSpaceSummary,
) -> serde_json::Value {
    let samples: Vec<serde_json::Value> = s
        .sample_tuples
        .iter()
        .map(|t| {
            let fields: Vec<serde_json::Value> = t.fields.iter().map(tuple_field_to_json).collect();
            serde_json::json!({"fields": fields})
        })
        .collect();
    serde_json::json!({
        "namespace": s.namespace,
        "pattern": s.pattern,
        "tuple_count": s.tuple_count,
        "sample_tuples": samples,
    })
}

/// API: Get tuplespace stats and sample tuples
pub(super) async fn api_tuplespaces(
    axum::extract::State((_, auth_disabled, _, _, dashboard_service_opt, _)): axum::extract::State<
        HttpGatewayState,
    >,
    Query(params): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let dashboard_service = dashboard_service_opt.ok_or(StatusCode::SERVICE_UNAVAILABLE)?;

    let request = dashboard_request(
        GetTupleSpacesRequest {
            request_id: ulid::Ulid::new().to_string(),
            node_id: param(&params, "node_id"),
            tenant_id: param(&params, "tenant_id"),
            namespace: param(&params, "namespace"),
            pattern: param(&params, "pattern"),
        },
        &headers,
        !auth_disabled,
    );

    // A namespace the token does not hold is denied by the service (403).
    let inner = dashboard_service
        .get_tuple_spaces(request)
        .await
        .map_err(|status| http_status_of(&status))?
        .into_inner();

    let spaces: Vec<serde_json::Value> = inner.spaces.iter().map(tuple_space_to_json).collect();

    Ok(Json(serde_json::json!({ "spaces": spaces })))
}

#[cfg(test)]
mod tests {
    use super::{object_to_json, tuple_field_to_json};
    use plexspaces_proto::object_registry::v1::ObjectRegistration;
    use plexspaces_proto::tuplespace::v1::{tuple_field::Value as TFV, TupleField};
    use serde_json::json;

    fn field(value: Option<TFV>) -> serde_json::Value {
        tuple_field_to_json(&TupleField { value })
    }

    #[test]
    fn tuple_fields_render_as_plain_json_values() {
        assert_eq!(field(Some(TFV::String("hello".into()))), json!("hello"));
        assert_eq!(field(Some(TFV::Integer(42))), json!(42));
        assert_eq!(field(Some(TFV::Float(1.5))), json!(1.5));
        assert_eq!(field(Some(TFV::Boolean(true))), json!(true));
        assert_eq!(field(None), serde_json::Value::Null);
    }

    #[test]
    fn binary_tuple_fields_are_summarised_by_length() {
        assert_eq!(field(Some(TFV::Binary(vec![0; 3]))), json!("<bytes:3>"));
    }

    #[test]
    fn object_registration_maps_to_the_dashboard_keys() {
        let object = ObjectRegistration {
            object_id: "obj-1".into(),
            object_type: 1,
            object_category: "worker".into(),
            health_status: 2,
            tenant_id: "t1".into(),
            namespace: "ns1".into(),
            labels: vec!["a".into(), "b".into()],
            ..Default::default()
        };
        assert_eq!(
            object_to_json(&object),
            json!({
                "object_id": "obj-1",
                "object_type": 1,
                "object_category": "worker",
                "health_status": 2,
                "tenant_id": "t1",
                "namespace": "ns1",
                "labels": ["a", "b"],
            })
        );
    }
}
