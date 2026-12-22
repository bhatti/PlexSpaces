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

//! Tests for the REST wrapper: the tenant comes from authenticated headers only, scopes are
//! isolated, and uploads/downloads are bounded and header-safe.

use super::service_tests::create_test_service;
use axum::body::Body;
use axum::http::{header, Request, Response, StatusCode};
use axum::Router;
use plexspaces_blob::server::http_axum::{create_blob_router, DEFAULT_MAX_UPLOAD_BYTES};
use plexspaces_blob::{BlobError, BlobService};
use plexspaces_common::{AuthLayerApplied, RequestContext, RequestContextExt};
use std::sync::Arc;
use tower::ServiceExt;

const BOUNDARY: &str = "xBOUNDARYx";

/// A multipart upload that also tries to name a tenant in a form field.
fn upload_request(
    headers: &[(&str, &str)],
    filename: Option<&str>,
    content: &[u8],
) -> Request<Body> {
    let disposition = match filename {
        Some(name) => format!("form-data; name=\"file\"; filename=\"{name}\""),
        None => "form-data; name=\"file\"".to_string(),
    };
    let mut body = format!(
        "--{b}\r\nContent-Disposition: form-data; name=\"tenant_id\"\r\n\r\nvictim\r\n\
         --{b}\r\nContent-Disposition: {disposition}\r\nContent-Type: text/plain\r\n\r\n",
        b = BOUNDARY
    )
    .into_bytes();
    body.extend_from_slice(content);
    body.extend_from_slice(format!("\r\n--{BOUNDARY}--\r\n").as_bytes());

    let mut request = Request::builder()
        .method("POST")
        .uri("/api/v1/blobs/upload")
        .header(
            "content-type",
            format!("multipart/form-data; boundary={BOUNDARY}"),
        );
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    request.body(Body::from(body)).unwrap()
}

fn download_request(blob_id: &str, headers: &[(&str, &str)]) -> Request<Body> {
    let mut request = Request::builder()
        .method("GET")
        .uri(format!("/api/v1/blobs/{blob_id}/download/raw"));
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    request.body(Body::empty()).unwrap()
}

/// Serves `router` behind a layer that marks every request the way the node's blob middleware
/// does (`auth_enabled` is what that layer reports).
fn behind_layer(router: Router, auth_enabled: bool) -> Router {
    router.layer(axum::middleware::from_fn(
        move |mut req: axum::extract::Request, next: axum::middleware::Next| async move {
            req.extensions_mut()
                .insert(AuthLayerApplied::new(auth_enabled));
            next.run(req).await
        },
    ))
}

/// A router behind an authentication-off layer: the headers of the request are used as sent.
async fn router() -> (Router, Arc<BlobService>, tempfile::TempDir) {
    let (service, dir) = create_test_service().await;
    (
        behind_layer(
            create_blob_router(service.clone(), DEFAULT_MAX_UPLOAD_BYTES),
            false,
        ),
        service,
        dir,
    )
}

async fn json(response: Response<Body>) -> serde_json::Value {
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    serde_json::from_slice(&body).unwrap()
}

/// Uploads `content` as `file.txt` for tenant `alice` / namespace `ns`, returning its blob id.
async fn upload_as_alice(router: &Router, content: &[u8]) -> String {
    let headers = [("x-tenant-id", "alice"), ("x-namespace", "ns")];
    let response = router
        .clone()
        .oneshot(upload_request(&headers, Some("file.txt"), content))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    json(response).await["blob_id"]
        .as_str()
        .unwrap()
        .to_string()
}

#[tokio::test]
async fn a_raw_download_is_sandboxed_and_not_sniffed() {
    let (router, _service, _dir) = router().await;
    let blob_id = upload_as_alice(&router, b"<script>alert(1)</script>").await;
    let headers = [("x-tenant-id", "alice"), ("x-namespace", "ns")];

    let response = router
        .oneshot(download_request(&blob_id, &headers))
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["content-security-policy"], "sandbox");
    assert_eq!(response.headers()["x-content-type-options"], "nosniff");
}

#[tokio::test]
async fn upload_without_a_tenant_header_is_unauthenticated() {
    let (router, _service, _dir) = router().await;
    let response = router
        .oneshot(upload_request(&[], Some("file.txt"), b"hello"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn empty_tenant_header_is_unauthenticated_for_upload_and_download() {
    let (router, _service, _dir) = router().await;
    let response = router
        .clone()
        .oneshot(upload_request(
            &[("x-tenant-id", "")],
            Some("file.txt"),
            b"hello",
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    let response = router
        .oneshot(download_request("any", &[("x-tenant-id", "")]))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn upload_is_stored_under_the_header_tenant_not_a_form_field() {
    let (router, service, _dir) = router().await;
    let blob_id = upload_as_alice(&router, b"hello").await;

    let victim = RequestContext::new_without_auth("victim".into(), "ns".into());
    assert!(
        matches!(
            service.download_blob(&victim, &blob_id).await,
            Err(BlobError::NotFound(id)) if id == blob_id
        ),
        "the victim tenant must not see the upload"
    );
    let alice = RequestContext::new_without_auth("alice".into(), "ns".into());
    assert_eq!(
        service.download_blob(&alice, &blob_id).await.unwrap(),
        b"hello"
    );
}

#[tokio::test]
async fn download_returns_the_blob_to_its_own_scope_only() {
    let (router, _service, _dir) = router().await;
    let blob_id = upload_as_alice(&router, b"secret").await;

    let own = router
        .clone()
        .oneshot(download_request(
            &blob_id,
            &[("x-tenant-id", "alice"), ("x-namespace", "ns")],
        ))
        .await
        .unwrap();
    assert_eq!(own.status(), StatusCode::OK);
    assert_eq!(own.headers()[header::CONTENT_LENGTH], "6");
    let bytes = axum::body::to_bytes(own.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(&bytes[..], b"secret");

    for headers in [
        [("x-tenant-id", "mallory"), ("x-namespace", "ns")],
        [("x-tenant-id", "alice"), ("x-namespace", "other")],
        [("x-tenant-id", "alice"), ("x-namespace", "")],
    ] {
        let response = router
            .clone()
            .oneshot(download_request(&blob_id, &headers))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{headers:?}");
    }
}

#[tokio::test]
async fn missing_namespace_header_selects_the_empty_namespace_scope() {
    let (router, _service, _dir) = router().await;
    let response = router
        .clone()
        .oneshot(upload_request(
            &[("x-tenant-id", "alice")],
            Some("file.txt"),
            b"hello",
        ))
        .await
        .unwrap();
    let reply = json(response).await;
    assert_eq!(reply["namespace"], "");
    let blob_id = reply["blob_id"].as_str().unwrap();

    let in_named = router
        .clone()
        .oneshot(download_request(
            blob_id,
            &[("x-tenant-id", "alice"), ("x-namespace", "ns")],
        ))
        .await
        .unwrap();
    assert_eq!(in_named.status(), StatusCode::NOT_FOUND);
    let in_empty = router
        .oneshot(download_request(blob_id, &[("x-tenant-id", "alice")]))
        .await
        .unwrap();
    assert_eq!(in_empty.status(), StatusCode::OK);
}

#[tokio::test]
async fn upload_without_a_filename_is_rejected() {
    let (router, _service, _dir) = router().await;
    for filename in [None, Some("")] {
        let response = router
            .clone()
            .oneshot(upload_request(
                &[("x-tenant-id", "alice")],
                filename,
                b"hello",
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{filename:?}");
    }
}

#[tokio::test]
async fn upload_larger_than_the_configured_limit_is_rejected() {
    let (service, _dir) = create_test_service().await;
    let router = behind_layer(create_blob_router(service, 1024), false);
    let response = router
        .oneshot(upload_request(
            &[("x-tenant-id", "alice")],
            Some("big.bin"),
            &[1u8; 4096],
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    let body = json(response).await;
    let message = body["error"].as_str().expect("error is a string");
    assert_eq!(
        message,
        "Payload too large: the upload exceeds the size limit"
    );
}

#[tokio::test]
async fn upload_beyond_axums_two_megabyte_default_is_accepted() {
    let (router, _service, _dir) = router().await;
    let response = router
        .oneshot(upload_request(
            &[("x-tenant-id", "alice")],
            Some("big.bin"),
            &vec![1u8; 3 * 1024 * 1024],
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn content_disposition_cannot_be_broken_out_of_by_the_blob_name() {
    let (router, _service, _dir) = router().await;
    let headers = [("x-tenant-id", "alice")];
    let response = router
        .clone()
        .oneshot(upload_request(&headers, Some("a\\\".txt"), b"hello"))
        .await
        .unwrap();
    let reply = json(response).await;

    let response = router
        .oneshot(download_request(
            reply["blob_id"].as_str().unwrap(),
            &headers,
        ))
        .await
        .unwrap();
    let disposition = response.headers()[header::CONTENT_DISPOSITION]
        .to_str()
        .unwrap();
    assert_eq!(disposition.matches('"').count(), 2, "{disposition}");
    assert!(disposition.contains("filename*=UTF-8''"));
}

/// A request of the authenticated tenant `alice` carrying the grant header the node's layer
/// would stamp (`x-allowed-namespaces`) and the namespace it names ("" = none).
async fn status_for_grant(grant: &str, namespace: &str, admin: bool) -> StatusCode {
    let (service, _dir) = create_test_service().await;
    let router = behind_layer(create_blob_router(service, DEFAULT_MAX_UPLOAD_BYTES), true);
    let mut headers = vec![("x-tenant-id", "alice"), ("x-allowed-namespaces", grant)];
    if !namespace.is_empty() {
        headers.push(("x-namespace", namespace));
    }
    if admin {
        headers.push(("x-admin", "true"));
    }
    router
        .oneshot(upload_request(&headers, Some("file.txt"), b"hello"))
        .await
        .unwrap()
        .status()
}

#[tokio::test]
async fn an_authenticated_caller_reaches_only_the_namespaces_of_its_grant() {
    assert_eq!(status_for_grant("ns", "ns", false).await, StatusCode::OK);
    assert_eq!(
        status_for_grant("ns", "other", false).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        status_for_grant("", "ns", false).await,
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn the_empty_namespace_needs_a_wildcard_or_an_admin() {
    assert_eq!(
        status_for_grant("ns", "", false).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(status_for_grant("*", "", false).await, StatusCode::OK);
    assert_eq!(status_for_grant("*", "any", false).await, StatusCode::OK);
    assert_eq!(status_for_grant("", "", true).await, StatusCode::OK);
}

#[tokio::test]
async fn a_request_that_skipped_the_auth_layer_is_unauthenticated_whatever_it_sends() {
    let (service, _dir) = create_test_service().await;
    let router = create_blob_router(service, DEFAULT_MAX_UPLOAD_BYTES);
    let headers = [("x-tenant-id", "alice"), ("x-allowed-namespaces", "*")];
    let response = router
        .clone()
        .oneshot(upload_request(&headers, Some("file.txt"), b"hello"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let response = router
        .oneshot(download_request("any", &headers))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn with_authentication_off_the_grant_header_is_ignored() {
    let (router, _service, _dir) = router().await;
    let headers = [
        ("x-tenant-id", "alice"),
        ("x-namespace", "ns"),
        ("x-allowed-namespaces", "other"),
    ];
    let response = router
        .oneshot(upload_request(&headers, Some("file.txt"), b"hello"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn every_error_code_has_its_http_status_and_internal_detail_stays_hidden() {
    use axum::response::IntoResponse;
    use plexspaces_blob::BlobError;
    let cases = [
        (
            BlobError::NotFound("b".into()),
            StatusCode::NOT_FOUND,
            "Blob not found: b",
        ),
        (
            BlobError::InvalidInput("b".into()),
            StatusCode::BAD_REQUEST,
            "Invalid input: b",
        ),
        (
            BlobError::PayloadTooLarge("b".into()),
            StatusCode::PAYLOAD_TOO_LARGE,
            "Payload too large: b",
        ),
        (
            BlobError::Unauthenticated("b".into()),
            StatusCode::UNAUTHORIZED,
            "Unauthenticated: b",
        ),
        (
            BlobError::PermissionDenied("b".into()),
            StatusCode::FORBIDDEN,
            "Permission denied: b",
        ),
        (
            BlobError::StorageError("secret".into()),
            StatusCode::INTERNAL_SERVER_ERROR,
            "Internal error",
        ),
        (
            BlobError::InternalError("secret".into()),
            StatusCode::INTERNAL_SERVER_ERROR,
            "Internal error",
        ),
    ];
    for (error, status, message) in cases {
        let label = format!("{error:?}");
        let response = error.into_response();
        assert_eq!(response.status(), status, "{label}");
        assert_eq!(json(response).await["error"], message, "{label}");
    }
}
