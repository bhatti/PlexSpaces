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

//! Helpers shared by every dashboard API handler.
//!
//! One place for request scope forwarding, query-string pagination and the JSON shapes (page
//! metadata, timestamps) that all list endpoints return, so the per-area modules only describe
//! what is specific to their own resource.

use axum::http::{HeaderMap, StatusCode};
use plexspaces_grpc_middleware::http_status::http_status_of_code;
use plexspaces_grpc_middleware::jwt::forward_identity;
use plexspaces_proto::common::v1::{PageRequest, PageResponse};
use plexspaces_services::dashboard_service::DashboardServiceImpl;
use std::collections::HashMap;
use tonic::Request;

/// Wrap `payload` in a gRPC request carrying only the identity/scope headers the dashboard
/// service understands; every other inbound header is dropped so it cannot be forged through.
///
/// The identity (tenant, user, admin flag, namespace grant) and the `x-namespace` scope (which
/// the auth middleware already checked against the token) are forwarded, with one validation,
/// by the helper shared with the actor bridge, `forward_identity`.
///
/// The request carries the [`AuthLayerApplied`] marker the gRPC auth layer would have stamped:
/// the HTTP auth middleware has processed the request by the time a dashboard handler runs, and
/// `auth_enabled` says what it did (verified the token, or was switched off). The dashboard
/// service reads the marker, never the node's switch.
///
/// Decision: the marker is stamped here, in the one function every dashboard handler builds its
/// request with, so a handler cannot forget it; a request built any other way carries no marker
/// and the service refuses it as unauthenticated (fail closed). Rejected alternative: each
/// handler inserting the extension itself.
pub(super) fn dashboard_request<T>(
    payload: T,
    headers: &HeaderMap,
    auth_enabled: bool,
) -> Request<T> {
    let mut request = Request::new(payload);
    request
        .extensions_mut()
        .insert(plexspaces_actor::AuthLayerApplied::new(auth_enabled));
    forward_identity(headers, request.metadata_mut());
    request
}

/// The caller of an HTTP request that a handler reads a store with directly (instead of through a
/// dashboard RPC): the very caller the dashboard service builds for the same request, because it
/// is built BY the service ([`DashboardServiceImpl::dashboard_caller`]) from the same forwarded
/// identity and marker as [`dashboard_request`].
///
/// Decision: one construction of the caller, owned by the service, so the open-node rule and the
/// marker handling cannot differ between an RPC and a direct read. Rejected alternative: a
/// second builder in this crate (the two could give a direct read a different scope than the
/// list next to it).
///
/// # Errors
/// The mapped status of the service's refusal (403 for a namespace header the token does not
/// hold, 401 for a missing tenant or marker under authentication).
pub(super) async fn caller_of(
    service: &DashboardServiceImpl,
    headers: &HeaderMap,
    auth_enabled: bool,
) -> Result<plexspaces_actor::RequestContext, StatusCode> {
    let request = dashboard_request((), headers, auth_enabled);
    service
        .dashboard_caller(request.metadata(), request.extensions())
        .await
        .map_err(|status| http_status_of(&status))
}

/// The HTTP status of a failed dashboard service call, from the one shared table
/// ([`http_status_of_code`]): a refusal stays a 403 or 401 (a page must not report a denial as a
/// server fault).
pub(super) fn http_status_of(status: &tonic::Status) -> StatusCode {
    http_status_of_code(status.code())
}

/// The status of a failed direct read or write that has no gRPC status to map (the stores
/// return boxed errors): a 500 with the cause in the log, never in the response, because storage
/// errors can carry host and query details.
pub(super) fn internal_failure(
    operation: &str,
    error: &(dyn std::error::Error + 'static),
) -> StatusCode {
    tracing::error!(%error, operation, "dashboard request failed");
    http_status_of(&tonic::Status::internal(operation))
}

/// Query-string value `key`, or the empty string (the proto "unset" value) when absent.
pub(super) fn param(params: &HashMap<String, String>, key: &str) -> String {
    params.get(key).cloned().unwrap_or_default()
}

/// The integer query parameter `key`: `None` when absent, 400 when it is not an integer.
pub(super) fn int_param(
    params: &HashMap<String, String>,
    key: &str,
) -> Result<Option<i32>, StatusCode> {
    params
        .get(key)
        .map(|value| value.parse::<i32>().map_err(|_| StatusCode::BAD_REQUEST))
        .transpose()
}

/// The page size of the `limit` query parameter by the common rule of
/// `plexspaces_common::requested_page_size`; 400 for a negative or non-integer value.
pub(super) fn limit_param(params: &HashMap<String, String>) -> Result<usize, StatusCode> {
    plexspaces_common::requested_page_size(int_param(params, "limit")?)
        .map_err(|_| StatusCode::BAD_REQUEST)
}

/// Build the `PageRequest` from the `offset` (default 0) and `limit` query parameters (see
/// [`limit_param`]).
pub(super) fn page_request(params: &HashMap<String, String>) -> Result<PageRequest, StatusCode> {
    let offset = int_param(params, "offset")?.unwrap_or(0);
    Ok(PageRequest {
        request_id: ulid::Ulid::new().to_string(),
        offset,
        limit: limit_param(params)? as i32,
        filter: String::new(),
        order_by: String::new(),
    })
}

/// JSON for the `page` member of list responses. `total_size_known` is false when the listing
/// does not count its rows; a client then shows "N+" instead of `total_size`.
pub(super) fn page_to_json(page: &PageResponse) -> serde_json::Value {
    serde_json::json!({
        "total_size": page.total_size,
        "total_size_known": page.total_size_known,
        "offset": page.offset,
        "limit": page.limit,
        "has_next": page.has_next,
    })
}

/// Insert `page` into `json` when the service returned pagination metadata.
pub(super) fn insert_page(
    json: &mut serde_json::Map<String, serde_json::Value>,
    page: Option<PageResponse>,
) {
    if let Some(page) = page {
        json.insert("page".to_string(), page_to_json(&page));
    }
}

/// JSON for a protobuf timestamp (`{seconds, nanos}`), the shape the dashboard JS expects.
pub(super) fn timestamp_to_json(ts: &prost_types::Timestamp) -> serde_json::Value {
    serde_json::json!({
        "seconds": ts.seconds,
        "nanos": ts.nanos,
    })
}

#[cfg(test)]
pub(super) mod tests {
    use super::{dashboard_request, page_request};
    use axum::http::HeaderMap;
    use std::collections::HashMap;

    #[test]
    fn dashboard_request_forwards_identity_and_scope_metadata() {
        let mut headers = HeaderMap::new();
        headers.insert("x-tenant-id", "tenant-a".parse().unwrap());
        headers.insert("x-namespace", "ns-a".parse().unwrap());
        headers.insert("x-admin", "true".parse().unwrap());
        headers.insert("x-user-id", "user-a".parse().unwrap());
        headers.insert("x-allowed-namespaces", "ns-a,ns-b".parse().unwrap());
        // Roles are not an authorization input of the dashboard service: not forwarded.
        headers.insert("x-user-roles", "admin,developer".parse().unwrap());
        // Never stamped by the auth layer, so a client could forge it: must not be forwarded.
        headers.insert("x-user-role", "admin".parse().unwrap());

        let request = dashboard_request((), &headers, true);

        // The marker the service reads instead of the node's switch.
        assert_eq!(
            plexspaces_actor::AuthLayerApplied::of(request.extensions()),
            Some(plexspaces_actor::AuthLayerApplied::new(true))
        );
        let without_auth = dashboard_request((), &headers, false);
        assert_eq!(
            plexspaces_actor::AuthLayerApplied::of(without_auth.extensions()),
            Some(plexspaces_actor::AuthLayerApplied::new(false))
        );
        assert_eq!(
            request
                .metadata()
                .get("x-tenant-id")
                .unwrap()
                .to_str()
                .unwrap(),
            "tenant-a"
        );
        assert_eq!(
            request
                .metadata()
                .get("x-namespace")
                .unwrap()
                .to_str()
                .unwrap(),
            "ns-a"
        );
        assert_eq!(
            request.metadata().get("x-admin").unwrap().to_str().unwrap(),
            "true"
        );
        assert_eq!(request.metadata().get("x-user-id").unwrap(), "user-a");
        assert_eq!(
            request.metadata().get("x-allowed-namespaces").unwrap(),
            "ns-a,ns-b"
        );
        assert!(request.metadata().get("x-user-role").is_none());
        assert!(request.metadata().get("x-user-roles").is_none());
    }

    #[test]
    fn a_service_status_maps_through_the_shared_table() {
        use super::http_status_of;
        use axum::http::StatusCode;
        use tonic::Status;
        // The table itself is tested next to it (`http_status`); this checks the delegation on
        // the refusals a dashboard page must keep distinct from a server fault.
        assert_eq!(http_status_of(&Status::permission_denied("no")), StatusCode::FORBIDDEN);
        assert_eq!(http_status_of(&Status::unauthenticated("no")), StatusCode::UNAUTHORIZED);
        assert_eq!(http_status_of(&Status::failed_precondition("no")), StatusCode::BAD_REQUEST);
    }

    #[test]
    fn an_unexpected_direct_failure_is_a_500_that_leaks_no_cause() {
        use super::internal_failure;
        use axum::http::StatusCode;
        let cause = std::io::Error::other("postgres://user:secret@db/host");
        assert_eq!(internal_failure("tenant list", &cause), StatusCode::INTERNAL_SERVER_ERROR);
    }

    /// A health reporter with nothing to report.
    struct NoHealth;

    #[async_trait::async_trait]
    impl plexspaces_services::dashboard_service::HealthReporterAccess for NoHealth {
        async fn get_detailed_health(
            &self,
            _include_non_critical: bool,
        ) -> plexspaces_proto::system::v1::DetailedHealthCheck {
            plexspaces_proto::system::v1::DetailedHealthCheck::default()
        }
    }

    /// A dashboard over a locator whose authentication switch is frozen to `auth_disabled`, with
    /// samplers of its own as a node would inject them.
    pub(in crate::dashboard_handlers) fn service_over(
        auth_disabled: bool,
    ) -> super::DashboardServiceImpl {
        let locator = std::sync::Arc::new(plexspaces_services::ServiceLocatorImpl::new());
        locator.freeze_auth_disabled(auth_disabled).unwrap();
        super::DashboardServiceImpl::with_health_reporter(
            locator,
            std::sync::Arc::new(NoHealth),
            std::sync::Arc::new(plexspaces_services::host_metrics::HostMetricsSampler::new()),
            std::sync::Arc::new(std::sync::Mutex::new(
                plexspaces_actor::ProcessResourceSampler::new().expect("current process"),
            )),
            None,
            tokio::time::Instant::now(),
        )
    }

    #[tokio::test]
    async fn the_caller_follows_the_forwarded_identity_and_the_marker() {
        use super::caller_of;
        use axum::http::StatusCode;
        use plexspaces_actor::RequestContextExt;
        let service = service_over(false);
        let mut headers = HeaderMap::new();
        headers.insert("x-tenant-id", "t1".parse().unwrap());
        headers.insert("x-namespace", "ns-a".parse().unwrap());
        headers.insert("x-allowed-namespaces", "ns-a".parse().unwrap());

        let caller = caller_of(&service, &headers, true).await.unwrap();
        assert_eq!(caller.tenant_id(), "t1");
        assert!(caller.can_see_namespace("ns-a") && !caller.can_see_namespace("ns-b"));

        // Authentication on and no tenant: 401; a namespace outside the grant: 403.
        assert_eq!(
            caller_of(&service, &HeaderMap::new(), true).await.unwrap_err(),
            StatusCode::UNAUTHORIZED
        );
        headers.insert("x-namespace", "ns-b".parse().unwrap());
        assert_eq!(caller_of(&service, &headers, true).await.unwrap_err(), StatusCode::FORBIDDEN);

        // A node without authentication: the caller is unrestricted.
        let open = service_over(true);
        assert!(caller_of(&open, &headers, false).await.unwrap().can_see_namespace("ns-b"));
    }

    #[test]
    fn page_request_follows_the_common_page_size_rule() {
        use axum::http::StatusCode;
        let with = |limit: &str| {
            page_request(&HashMap::from([
                ("offset".to_string(), "7".to_string()),
                ("limit".to_string(), limit.to_string()),
            ]))
        };
        let default_limit = plexspaces_common::DEFAULT_PAGE_SIZE as i32;
        let max_limit = plexspaces_common::MAX_PAGE_SIZE as i32;

        let page = page_request(&HashMap::new()).unwrap();
        assert_eq!((page.offset, page.limit), (0, default_limit));
        assert_eq!(with("0").unwrap().limit, default_limit);
        assert_eq!(with("5").map(|p| (p.offset, p.limit)), Ok((7, 5)));
        assert_eq!(with(&(max_limit + 1).to_string()).unwrap().limit, max_limit);
        assert_eq!(with("-1"), Err(StatusCode::BAD_REQUEST));
        assert_eq!(with("oops"), Err(StatusCode::BAD_REQUEST));
    }
}
