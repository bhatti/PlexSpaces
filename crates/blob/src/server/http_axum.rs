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

//! Axum HTTP handlers for blob file upload/download
//!
//! Provides simple HTTP endpoints for uploading and downloading files:
//! - POST /api/v1/blobs/upload - Upload a file (multipart/form-data, `file` field with a filename)
//! - GET /api/v1/blobs/{blob_id}/download/raw - Stream the raw file
//!
//! ## Authentication
//! This router performs **no authentication of its own**. It derives the caller's
//! `RequestContext` from the `x-tenant-id` / `x-user-id` / `x-admin` / `x-allowed-namespaces`
//! headers (and `x-namespace`) and the `AuthLayerApplied` request extension, exactly as the gRPC
//! server does (see [`super::context`]), so it must only be served behind a layer that **deletes
//! any client-supplied copy of those headers, sets them from verified credentials and inserts the
//! marker**. The node mounts it behind its HTTP auth middleware, which validates the JWT (header
//! or session cookie), checks token revocation, stamps the verified claims into the headers and
//! marks the request; when auth is disabled (`SecurityConfig.disable_auth`) the client-supplied
//! headers are used and the marker says so, as on gRPC. A request without the marker or with a
//! missing or empty `x-tenant-id` is rejected with 401 so that an unauthenticated request can
//! never run against a blank tenant. `x-namespace` is not part of the credentials: absent or
//! empty it selects the empty namespace, a scope of its own that only a wildcard grant or an
//! admin may name; a namespace outside the grant is 403.
//!
//! ## Limits
//! Uploads are buffered in memory and limited to the `max_upload_bytes` passed to
//! [`create_blob_router`] (413 above it).

use super::context::authorized_blob_context;
use crate::{BlobError, BlobResult, BlobService, UploadBlobParams};
use axum::{
    body::Body,
    extract::{multipart::MultipartError, DefaultBodyLimit, Multipart, Path, State},
    http::{header, Extensions, HeaderMap, Method, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use bytes::Bytes;
use plexspaces_common::{attachment_content_disposition, RouteAccess, RouteDecl};
use std::sync::Arc;

/// Upload size limit suited to the node's HTTP gateway.
pub const DEFAULT_MAX_UPLOAD_BYTES: usize = 100 * 1024 * 1024;

/// Every route of [`create_blob_router`].
///
/// Decision: both routes need a token, which the node's authentication layer verifies before the
/// handlers run (see the module documentation). A test compares this table with the
/// registrations in both directions (docs/security.md, "Route tables").
pub static BLOB_HTTP_ROUTES: [RouteDecl; 2] = [
    RouteDecl {
        method: Method::POST,
        path: "/api/v1/blobs/upload",
        access: RouteAccess::Authenticated,
        handler: "handle_upload",
        source: "blob/src/server/http_axum.rs",
    },
    RouteDecl {
        method: Method::GET,
        path: "/api/v1/blobs/{blob_id}/download/raw",
        access: RouteAccess::Authenticated,
        handler: "handle_download_raw",
        source: "blob/src/server/http_axum.rs",
    },
];

/// Create the Axum router for blob HTTP endpoints, accepting uploads up to `max_upload_bytes`.
///
/// The router must be served behind an authentication layer; see the module documentation.
pub fn create_blob_router(blob_service: Arc<BlobService>, max_upload_bytes: usize) -> Router {
    Router::new()
        .route("/api/v1/blobs/upload", post(handle_upload))
        .route(
            "/api/v1/blobs/{blob_id}/download/raw",
            get(handle_download_raw),
        )
        .layer(DefaultBodyLimit::max(max_upload_bytes))
        .with_state(blob_service)
}

/// The parts of an upload form the handler needs.
struct UploadForm {
    file_name: String,
    data: Bytes,
    content_type: Option<String>,
    blob_group: Option<String>,
    kind: Option<String>,
}

fn multipart_error(what: &str, e: MultipartError) -> BlobError {
    if e.status() == StatusCode::PAYLOAD_TOO_LARGE {
        // Fixed text: the framework's own wording is not part of the contract.
        BlobError::PayloadTooLarge("the upload exceeds the size limit".to_string())
    } else {
        BlobError::InvalidInput(format!("Failed to read {what}: {e}"))
    }
}

/// Read the upload form; the tenant is never taken from the body.
async fn read_upload_form(mut multipart: Multipart) -> BlobResult<UploadForm> {
    let mut file: Option<(String, Bytes)> = None;
    let mut content_type: Option<String> = None;
    let mut blob_group = None;
    let mut kind = None;

    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|e| multipart_error("multipart form", e))?
    {
        match field.name().unwrap_or_default() {
            "file" => {
                let file_name = field
                    .file_name()
                    .filter(|n| !n.is_empty())
                    .map(str::to_string)
                    .ok_or_else(|| {
                        BlobError::InvalidInput("file field must have a filename".to_string())
                    })?;
                if let Some(ct) = field.content_type() {
                    content_type.get_or_insert_with(|| ct.to_string());
                }
                let data = field
                    .bytes()
                    .await
                    .map_err(|e| multipart_error("file data", e))?;
                file = Some((file_name, data));
            }
            "content_type" => {
                let value = field
                    .text()
                    .await
                    .map_err(|e| multipart_error("content_type", e))?;
                content_type.get_or_insert(value);
            }
            "blob_group" => {
                blob_group = Some(
                    field
                        .text()
                        .await
                        .map_err(|e| multipart_error("blob_group", e))?,
                );
            }
            "kind" => {
                kind = Some(field.text().await.map_err(|e| multipart_error("kind", e))?);
            }
            _ => {}
        }
    }

    let (file_name, data) =
        file.ok_or_else(|| BlobError::InvalidInput("Missing file field".to_string()))?;
    Ok(UploadForm {
        file_name,
        data,
        content_type,
        blob_group,
        kind,
    })
}

/// Handle file upload (multipart/form-data)
async fn handle_upload(
    State(blob_service): State<Arc<BlobService>>,
    headers: HeaderMap,
    extensions: Extensions,
    multipart: Multipart,
) -> Result<impl IntoResponse, BlobError> {
    let ctx = authorized_blob_context(&headers, &extensions)?;
    let form = read_upload_form(multipart).await?;

    let metadata = blob_service
        .upload_blob(
            &ctx,
            UploadBlobParams {
                name: form.file_name,
                data: form.data,
                content_type: form.content_type,
                blob_group: form.blob_group,
                kind: form.kind,
                ..Default::default()
            },
        )
        .await?;

    Ok(Json(serde_json::json!({
        "blob_id": metadata.blob_id,
        "tenant_id": metadata.tenant_id,
        "namespace": metadata.namespace,
        "name": metadata.name,
        "content_type": metadata.content_type,
        "content_length": metadata.content_length,
        "sha256": metadata.sha256,
        "created_at": metadata.created_at.map(|ts| format!("{}.{:09}Z", ts.seconds, ts.nanos)),
    })))
}

/// Handle raw file download, streaming the object without buffering it whole
async fn handle_download_raw(
    State(blob_service): State<Arc<BlobService>>,
    headers: HeaderMap,
    extensions: Extensions,
    Path(blob_id): Path<String>,
) -> Result<impl IntoResponse, BlobError> {
    let ctx = authorized_blob_context(&headers, &extensions)?;
    let (metadata, object) = blob_service.open_blob(&ctx, &blob_id).await?;

    let content_type = if metadata.content_type.is_empty() {
        "application/octet-stream".to_string()
    } else {
        metadata.content_type.clone()
    };
    let mut response = (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, content_type),
            (
                header::CONTENT_DISPOSITION,
                attachment_content_disposition(&metadata.name),
            ),
            (header::CONTENT_LENGTH, metadata.content_length.to_string()),
        ],
        Body::from_stream(object.into_stream()),
    )
        .into_response();
    // The stored type is the uploader's word: never let a browser run it as a page.
    plexspaces_common::response_headers::insert_hardening_headers(
        response.headers_mut(),
        plexspaces_common::response_headers::DOWNLOAD_POLICY,
    );
    Ok(response)
}

/// Convert BlobError to HTTP response; server-side failures do not leak their details.
impl IntoResponse for BlobError {
    fn into_response(self) -> Response {
        let (_, status, message) = self.transport();
        (status, Json(serde_json::json!({ "error": message }))).into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use plexspaces_test_utils::route_scan::{RegistrationKind, RouteScan};
    use plexspaces_test_utils::source_scan::parse_source;

    const SOURCE: &str = "blob/src/server/http_axum.rs";

    #[test]
    fn the_table_lists_exactly_the_registered_routes() {
        let scan = RouteScan::of_file(&parse_source(SOURCE));
        assert!(
            scan.unreadable_macros.is_empty(),
            "{SOURCE}: unreadable macro registers a route"
        );
        assert_eq!(
            scan.dynamic_paths().count(),
            0,
            "{SOURCE}: a route path is not a literal"
        );
        let other: Vec<_> = scan
            .outside(&[RegistrationKind::Route])
            .map(|r| r.kind)
            .collect();
        assert!(
            other.is_empty(),
            "{SOURCE}: registrations the table cannot list: {other:?}"
        );
        let mut registered: Vec<(String, String, String)> = scan
            .routes()
            .flat_map(|route| {
                let path = route
                    .path
                    .as_ref()
                    .and_then(|p| p.literal())
                    .expect("a literal path");
                route.handlers.iter().map(move |h| {
                    let method = h.method.clone().expect("a known method");
                    (method, path.to_string(), h.handler.clone())
                })
            })
            .collect();
        let mut declared: Vec<(String, String, String)> = BLOB_HTTP_ROUTES
            .iter()
            .map(|r| {
                (
                    r.method.to_string(),
                    r.path.to_string(),
                    r.handler.to_string(),
                )
            })
            .collect();
        registered.sort();
        declared.sort();
        assert_eq!(registered, declared);
    }

    #[test]
    fn the_rows_are_unique_name_this_source_and_need_a_token() {
        plexspaces_common::assert_unique(&BLOB_HTTP_ROUTES);
        for route in &BLOB_HTTP_ROUTES {
            assert_eq!(route.source, SOURCE);
            assert!(route.requires_token(), "{} serves tenant data", route.path);
            assert!(route.path.starts_with("/api/"), "{}", route.path);
        }
    }
}
