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

//! Blob listing, presigned-URL and download API endpoints.
//!
//! The list and the presigned link go through DashboardService; the download reads the blob
//! store directly. All three use the one blob scope (verified tenant plus the caller's
//! namespace, `blob_scope`), so the tenant-isolation rules and their tests live next to each
//! other.

use axum::{
    extract::{Path, Query},
    http::{header, HeaderMap, StatusCode},
    response::{Json, Response},
};
use std::collections::HashMap;

use plexspaces_proto::dashboard::v1::{
    dashboard_service_server::DashboardService, GetBlobPresignedUrlRequest, GetBlobsRequest,
};
use plexspaces_services::dashboard_service::{blob_scope, DashboardServiceImpl};

use super::request::{
    caller_of, dashboard_request, http_status_of, insert_page, page_request, param,
    timestamp_to_json, ApiError,
};
use super::HttpGatewayState;

fn blob_to_json(b: &plexspaces_proto::storage::v1::BlobMetadata) -> serde_json::Value {
    let mut m = serde_json::Map::new();
    m.insert("blob_id".into(), b.blob_id.clone().into());
    m.insert("name".into(), b.name.clone().into());
    m.insert("kind".into(), b.kind.clone().into());
    m.insert("size_bytes".into(), serde_json::json!(b.content_length));
    m.insert("content_type".into(), b.content_type.clone().into());
    m.insert("tenant_id".into(), b.tenant_id.clone().into());
    m.insert("namespace".into(), b.namespace.clone().into());
    if let Some(ts) = &b.created_at {
        m.insert("created_at".into(), timestamp_to_json(ts));
    }
    serde_json::Value::Object(m)
}

/// API: Get blob storage entries
///
/// Lists the blobs of the verified tenant in the caller's current namespace (`x-namespace`
/// header); neither is taken from the query string.
pub(super) async fn api_blobs(
    axum::extract::State((_, auth_disabled, _, _, dashboard_service_opt, _)): axum::extract::State<
        HttpGatewayState,
    >,
    Query(params): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, ApiError> {
    let dashboard_service = dashboard_service_opt.ok_or(StatusCode::SERVICE_UNAVAILABLE)?;

    let request = dashboard_request(
        GetBlobsRequest {
            request_id: ulid::Ulid::new().to_string(),
            node_id: param(&params, "node_id"),
            kind: param(&params, "kind"),
            prefix: param(&params, "prefix"),
            page: Some(page_request(&params)?),
        },
        &headers,
        !auth_disabled,
    );

    let inner = dashboard_service
        .get_blobs(request)
        .await
        .map_err(|status| http_status_of(&status))?
        .into_inner();

    let blobs: Vec<serde_json::Value> = inner.blobs.iter().map(blob_to_json).collect();

    let mut json = serde_json::Map::new();
    json.insert("blobs".into(), serde_json::Value::Array(blobs));
    insert_page(&mut json, inner.page);

    Ok(Json(serde_json::Value::Object(json)))
}

/// API: Generate presigned download URL for a blob in the verified tenant and the caller's
/// current namespace (`x-namespace` header).
pub(super) async fn api_blob_presigned_url(
    axum::extract::State((_, auth_disabled, _, _, dashboard_service_opt, _)): axum::extract::State<
        HttpGatewayState,
    >,
    Path(blob_id): Path<String>,
    Query(params): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let dashboard_service = dashboard_service_opt.ok_or(StatusCode::SERVICE_UNAVAILABLE)?;

    let request = dashboard_request(
        GetBlobPresignedUrlRequest {
            request_id: ulid::Ulid::new().to_string(),
            blob_id,
            node_id: param(&params, "node_id"),
        },
        &headers,
        !auth_disabled,
    );

    let inner = dashboard_service
        .get_blob_presigned_url(request)
        .await
        .map_err(|status| http_status_of(&status))?
        .into_inner();

    Ok(Json(serde_json::json!({
        "url": inner.url,
        "error": inner.error,
    })))
}

/// The caller's blob scope: the tenant the auth layer verified (`x-tenant-id`) and the current
/// namespace (`x-namespace`), authorized against the caller's grant. Neither comes from the query
/// string, and the context is never admin, so a blob of another tenant or namespace is simply
/// not found. With authentication off a request without a tenant belongs to `NO_AUTH_TENANT_ID`.
///
/// Decision: the context is the blob scope of the caller the dashboard service builds
/// ([`blob_scope`]: the caller keeps its grant and is derived into its own namespace, which
/// refuses a restricted token that names none, because blobs live in the exact
/// `(tenant, namespace)` scope and an empty namespace is a scope of its own that only a wildcard
/// or an admin may name). The blob list and the presigned link use the same function, so the
/// list and the download cannot disagree. Rejected alternative: building the scope with
/// `new_without_auth` from the raw headers (unrestricted, so the namespace would not be checked).
///
/// # Errors
/// `UNAUTHORIZED` when authentication is enabled and the request carries no verified tenant,
/// `FORBIDDEN` for a namespace the token does not hold.
async fn blob_request_context(
    service: &DashboardServiceImpl,
    headers: &HeaderMap,
    auth_enabled: bool,
) -> Result<plexspaces_actor::RequestContext, StatusCode> {
    let caller = caller_of(service, headers, auth_enabled).await?;
    blob_scope(&caller).map_err(|status| http_status_of(&status))
}

/// API: Direct blob download - streams blob bytes back to caller.
///
/// Serves only blobs of the verified tenant in the caller's current namespace (`x-namespace`).
pub(super) async fn api_blob_download(
    axum::extract::State((_, auth_disabled, _, service_locator, dashboard_service_opt, _)): axum::extract::State<
        HttpGatewayState,
    >,
    Path(blob_id): Path<String>,
    headers: HeaderMap,
) -> Result<Response, StatusCode> {
    let dashboard_service = dashboard_service_opt.ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let blob_svc = service_locator
        .get_blob_service()
        .await
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let ctx = blob_request_context(&dashboard_service, &headers, !auth_disabled).await?;
    blob_download_response(blob_svc.as_ref(), &ctx, &blob_id).await
}

/// The attachment response carrying blob `blob_id` of `ctx`'s scope; `NOT_FOUND` when the blob
/// does not exist in that scope.
async fn blob_download_response(
    blob_svc: &dyn plexspaces_actor::BlobServiceTrait,
    ctx: &plexspaces_actor::RequestContext,
    blob_id: &str,
) -> Result<Response, StatusCode> {
    use axum::body::Body;

    let bytes = blob_svc
        .download_blob(ctx, blob_id)
        .await
        .map_err(|_| StatusCode::NOT_FOUND)?;

    // RFC 6266: the id is request input, so it goes through the one escaping every download
    // surface shares (sanitised ASCII `filename` plus percent-encoded `filename*`).
    let disposition = plexspaces_common::attachment_content_disposition(blob_id);
    let mut response = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header(header::CONTENT_DISPOSITION, disposition)
        .body(Body::from(bytes))
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    plexspaces_common::response_headers::insert_hardening_headers(
        response.headers_mut(),
        plexspaces_common::response_headers::DOWNLOAD_POLICY,
    );
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::{blob_download_response, blob_request_context, blob_to_json};
    use axum::http::{HeaderMap, StatusCode};
    use plexspaces_actor::{RequestContext, RequestContextExt};
    use plexspaces_common::blob::{BlobServiceError, ListFilters, UploadBlobParams};
    use plexspaces_proto::storage::v1::{BlobErrorCode, BlobMetadata};
    use serde_json::json;

    /// Read-only blob store holding one blob in one `(tenant, namespace)`; every other scope
    /// sees nothing, as with the real service. Writes are refused.
    struct ScopedBlobStore {
        tenant: &'static str,
        namespace: &'static str,
        blob_id: &'static str,
        name: &'static str,
        data: &'static [u8],
    }

    impl ScopedBlobStore {
        fn visible_to(&self, ctx: &RequestContext) -> bool {
            ctx.tenant_id() == self.tenant && ctx.namespace() == self.namespace
        }

        fn metadata(&self) -> BlobMetadata {
            BlobMetadata {
                blob_id: self.blob_id.to_string(),
                name: self.name.to_string(),
                content_length: self.data.len() as i64,
                tenant_id: self.tenant.to_string(),
                namespace: self.namespace.to_string(),
                ..Default::default()
            }
        }
    }

    fn not_found() -> BlobServiceError {
        BlobServiceError::new(BlobErrorCode::BlobErrorNotFound, "not found")
    }

    fn read_only() -> BlobServiceError {
        BlobServiceError::new(
            BlobErrorCode::BlobErrorPermissionDenied,
            "read-only blob store",
        )
    }

    #[async_trait::async_trait]
    impl plexspaces_actor::BlobServiceTrait for ScopedBlobStore {
        async fn upload_blob(
            &self,
            _: &RequestContext,
            _: UploadBlobParams,
        ) -> Result<BlobMetadata, BlobServiceError> {
            Err(read_only())
        }
        async fn download_blob(
            &self,
            ctx: &RequestContext,
            blob_id: &str,
        ) -> Result<Vec<u8>, BlobServiceError> {
            if self.visible_to(ctx) && blob_id == self.blob_id {
                Ok(self.data.to_vec())
            } else {
                Err(not_found())
            }
        }
        async fn get_metadata(
            &self,
            ctx: &RequestContext,
            blob_id: &str,
        ) -> Result<BlobMetadata, BlobServiceError> {
            if self.visible_to(ctx) && blob_id == self.blob_id {
                Ok(self.metadata())
            } else {
                Err(not_found())
            }
        }
        async fn get_metadata_by_name(
            &self,
            ctx: &RequestContext,
            name: &str,
        ) -> Result<Option<BlobMetadata>, BlobServiceError> {
            Ok((self.visible_to(ctx) && name == self.name).then(|| self.metadata()))
        }
        async fn download_blob_by_name(
            &self,
            ctx: &RequestContext,
            name: &str,
        ) -> Result<Vec<u8>, BlobServiceError> {
            if self.visible_to(ctx) && name == self.name {
                Ok(self.data.to_vec())
            } else {
                Err(not_found())
            }
        }
        async fn delete_blob(&self, _: &RequestContext, _: &str) -> Result<(), BlobServiceError> {
            Err(read_only())
        }
        async fn delete_blob_by_name(
            &self,
            _: &RequestContext,
            _: &str,
        ) -> Result<(), BlobServiceError> {
            Err(read_only())
        }
        async fn list_blobs(
            &self,
            ctx: &RequestContext,
            filters: &ListFilters,
            limit: i64,
            offset: i64,
        ) -> Result<(Vec<BlobMetadata>, i64), BlobServiceError> {
            let prefix = filters.name_prefix.as_deref().unwrap_or("");
            let listed =
                self.visible_to(ctx) && self.name.starts_with(prefix) && offset == 0 && limit > 0;
            let rows = if listed {
                vec![self.metadata()]
            } else {
                Vec::new()
            };
            let total = rows.len() as i64;
            Ok((rows, total))
        }
        async fn generate_presigned_url(
            &self,
            _: &RequestContext,
            _: &str,
            _: &str,
            _: chrono::Duration,
        ) -> Result<Option<String>, BlobServiceError> {
            // Like a local-filesystem backend: no presigned URLs.
            Ok(None)
        }
    }

    fn headers(tenant: Option<&str>, namespace: Option<&str>, admin: bool) -> HeaderMap {
        let mut headers = HeaderMap::new();
        if let Some(tenant) = tenant {
            headers.insert("x-tenant-id", tenant.parse().unwrap());
        }
        if let Some(namespace) = namespace {
            headers.insert("x-namespace", namespace.parse().unwrap());
            // The layer stamps the grant of the token; these callers hold the namespace they name.
            headers.insert("x-allowed-namespaces", namespace.parse().unwrap());
        }
        if admin {
            headers.insert("x-admin", "true".parse().unwrap());
        }
        headers
    }

    use crate::dashboard_handlers::request::tests::service_over;

    /// The blob scope of `headers` on a node that authenticates.
    async fn authenticated(headers: &HeaderMap) -> Result<RequestContext, StatusCode> {
        blob_request_context(&service_over(false), headers, true).await
    }

    /// The blob scope of `headers` on a node without authentication.
    async fn open(headers: &HeaderMap) -> Result<RequestContext, StatusCode> {
        blob_request_context(&service_over(true), headers, false).await
    }

    #[tokio::test]
    async fn blob_context_comes_from_the_verified_headers_and_is_never_admin() {
        let ctx = authenticated(&headers(Some("alice"), Some("ns"), true))
            .await
            .unwrap();
        assert_eq!(ctx.tenant_id(), "alice");
        assert_eq!(ctx.namespace(), "ns");
        assert!(!ctx.is_admin());
    }

    #[tokio::test]
    async fn blob_context_requires_a_verified_tenant_when_auth_is_enabled() {
        for h in [
            headers(None, Some("ns"), false),
            headers(Some(""), None, false),
        ] {
            assert_eq!(
                authenticated(&h).await.unwrap_err(),
                StatusCode::UNAUTHORIZED
            );
            assert!(open(&h).await.is_ok());
        }
    }

    #[tokio::test]
    async fn blob_context_refuses_a_namespace_the_token_does_not_hold_or_none_for_a_restricted_token(
    ) {
        // A restricted token that names no namespace is refused (the empty namespace is a scope
        // of its own), whether or not it is an admin flag claimant without a wildcard grant.
        assert_eq!(
            authenticated(&headers(Some("alice"), None, false))
                .await
                .unwrap_err(),
            StatusCode::FORBIDDEN
        );
        // A named namespace outside the grant.
        let mut other = headers(Some("alice"), Some("ns"), false);
        other.insert("x-namespace", "elsewhere".parse().unwrap());
        assert_eq!(
            authenticated(&other).await.unwrap_err(),
            StatusCode::FORBIDDEN
        );
        // A wildcard grant (or an admin token, which is stamped `*`) reaches the empty namespace.
        let mut wildcard = headers(Some("alice"), None, false);
        wildcard.insert("x-allowed-namespaces", "*".parse().unwrap());
        assert_eq!(authenticated(&wildcard).await.unwrap().namespace(), "");
        // Without authentication nothing is restricted.
        assert!(open(&headers(Some("alice"), None, false)).await.is_ok());
    }

    #[tokio::test]
    async fn blob_download_serves_only_the_callers_own_tenant_and_namespace() {
        let store = ScopedBlobStore {
            tenant: "alice",
            namespace: "ns",
            blob_id: "blob-1",
            name: "secret.bin",
            data: b"secret",
        };
        let download = |headers: HeaderMap| {
            let store = &store;
            async move {
                let ctx = authenticated(&headers).await.unwrap();
                blob_download_response(store, &ctx, "blob-1").await
            }
        };

        assert_eq!(
            download(headers(Some("alice"), Some("ns"), false))
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
        // Another tenant, even claiming admin, and another namespace of the same tenant.
        for h in [
            headers(Some("mallory"), Some("ns"), true),
            headers(Some("alice"), Some("other"), true),
        ] {
            assert_eq!(download(h).await.unwrap_err(), StatusCode::NOT_FOUND);
        }
    }

    #[tokio::test]
    async fn the_download_header_cannot_be_broken_by_the_blob_id() {
        // A blob id is request input: quotes, CR/LF and non-ASCII must not reach the header raw.
        let hostile = "a\"b\r\nSet-Cookie: x=1\u{e9}";
        let store = ScopedBlobStore {
            tenant: "alice",
            namespace: "ns",
            blob_id: hostile,
            name: "n",
            data: b"x",
        };
        let ctx = RequestContext::new_without_auth("alice".to_string(), "ns".to_string());

        let response = blob_download_response(&store, &ctx, hostile).await.unwrap();

        let value = response.headers()[axum::http::header::CONTENT_DISPOSITION]
            .to_str()
            .unwrap();
        assert!(value.is_ascii());
        assert!(!value.contains('\r') && !value.contains('\n'), "{value}");
        assert_eq!(
            value.matches('"').count(),
            2,
            "only the delimiting quotes: {value}"
        );
        assert!(
            value.starts_with("attachment; filename=\"a_b__Set-Cookie_ x_1_\""),
            "{value}"
        );
        assert!(value.ends_with("%C3%A9"), "{value}");
        assert!(
            value.contains("filename*=UTF-8''a%22b%0D%0ASet-Cookie%3A%20x%3D1"),
            "{value}"
        );
    }

    #[tokio::test]
    async fn a_download_is_sandboxed_and_not_sniffed() {
        let store = ScopedBlobStore {
            tenant: "alice",
            namespace: "ns",
            blob_id: "blob-1",
            name: "page.html",
            data: b"<script>alert(1)</script>",
        };
        let ctx = RequestContext::new_without_auth("alice".to_string(), "ns".to_string());
        let response = blob_download_response(&store, &ctx, "blob-1")
            .await
            .unwrap();
        assert_eq!(response.headers()["content-security-policy"], "sandbox");
        assert_eq!(response.headers()["x-content-type-options"], "nosniff");
    }

    #[tokio::test]
    async fn blob_scope_without_a_tenant_is_the_no_auth_tenant_or_unauthorized() {
        let mut headers = HeaderMap::new();
        headers.insert("x-namespace", "ns".parse().unwrap());

        let ctx = open(&headers).await.unwrap();
        assert_eq!(ctx.tenant_id(), plexspaces_common::NO_AUTH_TENANT_ID);
        assert_eq!(ctx.namespace(), "ns");
        assert_eq!(
            authenticated(&headers).await.unwrap_err(),
            StatusCode::UNAUTHORIZED
        );

        headers.insert("x-tenant-id", "alice".parse().unwrap());
        headers.insert("x-allowed-namespaces", "ns".parse().unwrap());
        assert_eq!(authenticated(&headers).await.unwrap().tenant_id(), "alice");
    }

    #[test]
    fn blob_metadata_maps_to_the_dashboard_keys() {
        let blob = BlobMetadata {
            blob_id: "blob-1".to_string(),
            name: "test.wasm".to_string(),
            kind: "ARTIFACT".to_string(),
            content_length: 1024,
            content_type: "application/wasm".to_string(),
            tenant_id: "t1".to_string(),
            namespace: "ns1".to_string(),
            ..Default::default()
        };
        assert_eq!(
            blob_to_json(&blob),
            json!({
                "blob_id": "blob-1",
                "name": "test.wasm",
                "kind": "ARTIFACT",
                "size_bytes": 1024,
                "content_type": "application/wasm",
                "tenant_id": "t1",
                "namespace": "ns1",
            })
        );
    }

    #[test]
    fn blob_creation_time_is_included_only_when_known() {
        let created = plexspaces_proto::prost_types::Timestamp {
            seconds: 1_700_000_000,
            nanos: 0,
        };
        let blob = BlobMetadata {
            created_at: Some(created.clone()),
            ..Default::default()
        };
        assert_eq!(
            blob_to_json(&blob)["created_at"],
            super::timestamp_to_json(&created)
        );
        assert!(blob_to_json(&BlobMetadata::default())
            .get("created_at")
            .is_none());
    }
}
