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

//! Authenticated HTTP server for the blob REST endpoints
//!
//! ## Purpose
//! Serves `plexspaces_blob`'s upload/download router on the node's blob HTTP port, behind the
//! same authentication as the node's other HTTP routes.
//!
//! ## Security
//! The blob router trusts the `x-tenant-id` / `x-user-id` / `x-admin` / `x-allowed-namespaces`
//! headers and the `AuthLayerApplied` marker (see `plexspaces_blob::server::context`, which
//! authorizes the request's namespace against the grant and refuses a request without the
//! marker), so it is only ever served through [`blob_router`], which wraps it in
//! [`authenticate`]; the layer marks every request it processes:
//! - auth enabled: the JWT (bearer header or session cookie) is verified with
//!   [`verify_request_claims`], the same check as the node's HTTP auth middleware including API
//!   token revocation, and the tenant and user headers are **replaced** with the verified claims,
//!   discarding whatever the client sent. A missing, invalid, expired or revoked credential is
//!   rejected with 401 (503 when no JWT key is configured) before the blob handlers run.
//! - CSRF: the session cookie is sent by browsers automatically, so it only authenticates the
//!   safe methods (`GET`, `HEAD`, `OPTIONS`; downloads). Every state-changing method (`POST`,
//!   `PUT`, `PATCH`, `DELETE`; uploads) must carry the `Authorization: Bearer` header, which a
//!   cross-site form or request cannot attach, and is rejected with 401 otherwise.
//! - auth disabled (`SecurityConfig.disable_auth`): requests pass through with their own
//!   headers, exactly like the gRPC path; the blob handlers still reject an empty tenant.
//!
//! The blob REST server is started only for the `s3`, `gcp`, `azure` and `local` backends. With
//! the default `embedded` backend the embedded object store itself owns the blob HTTP port.

use std::sync::Arc;

use axum::{
    extract::{Request, State},
    http::{header, HeaderMap, StatusCode},
    middleware::{from_fn_with_state, Next},
    response::{IntoResponse, Response},
    Json, Router,
};
use plexspaces_actor::AuthLayerApplied;
use plexspaces_blob::server::http_axum::{create_blob_router, DEFAULT_MAX_UPLOAD_BYTES};
use plexspaces_blob::BlobService;
use plexspaces_grpc_middleware::JwtKeyPair;
use plexspaces_services::user_service::ApiTokenRepository;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

use crate::http_gateway::{check_request_namespaces, verify_request_claims};

/// How the blob REST server authenticates its callers; mirrors the node's HTTP auth state.
#[derive(Clone)]
pub struct BlobHttpAuth {
    /// True when `SecurityConfig.disable_auth` is set
    pub auth_disabled: bool,
    /// Key used to verify JWTs (`None` while auth is enabled yields 503)
    pub jwt_key_pair: Option<Arc<JwtKeyPair>>,
    /// Used to reject revoked API tokens
    pub token_repo: Option<Arc<dyn ApiTokenRepository>>,
}

/// True when `headers` carry an `Authorization: Bearer` credential.
fn has_bearer_token(headers: &HeaderMap) -> bool {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("Bearer "))
}

/// Verify the caller and stamp the verified identity into the request headers.
async fn authenticate(State(auth): State<BlobHttpAuth>, mut req: Request, next: Next) -> Response {
    // The blob handlers read the marker and refuse a request without it. Extensions never cross
    // the wire, but a layer placed above this one could have planted one: it is replaced, on the
    // authentication-off path and on the authenticated path alike.
    req.extensions_mut().remove::<AuthLayerApplied>();
    req.extensions_mut().insert(AuthLayerApplied::new(!auth.auth_disabled));
    if auth.auth_disabled {
        return next.run(req).await;
    }
    if !req.method().is_safe() && !has_bearer_token(req.headers()) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({
                "error": "state-changing requests require an Authorization bearer token"
            })),
        )
            .into_response();
    }
    let path = req.uri().path().to_string();
    match verify_request_claims(req.headers(), &path, &auth.jwt_key_pair, &auth.token_repo).await {
        Ok(claims) => {
            // The blob handlers scope by `x-namespace`, so the same tier-1 check as the node's
            // HTTP middleware runs before the identity is stamped.
            if let Err(response) = check_request_namespaces(&claims, &path, req.headers()) {
                return response;
            }
            claims.stamp_identity_headers(req.headers_mut());
            next.run(req).await
        }
        Err(response) => response,
    }
}

/// The blob REST router behind the node's authentication.
pub fn blob_router(blob_service: Arc<BlobService>, auth: BlobHttpAuth) -> Router {
    create_blob_router(blob_service, DEFAULT_MAX_UPLOAD_BYTES)
        .layer(from_fn_with_state(auth, authenticate))
}

/// Bind `http_addr` and serve [`blob_router`] on a background task.
///
/// # Errors
/// The bind error when the address cannot be listened on.
pub async fn start_blob_http_server(
    blob_service: Arc<BlobService>,
    auth: BlobHttpAuth,
    http_addr: std::net::SocketAddr,
) -> std::io::Result<JoinHandle<()>> {
    let listener = TcpListener::bind(http_addr).await?;
    let router = blob_router(blob_service, auth);
    Ok(tokio::spawn(async move {
        if let Err(e) = axum::serve(listener, router).await {
            tracing::error!(error = %e, "Blob HTTP server error");
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{header, Request as HttpRequest, StatusCode};
    use plexspaces_actor::RequestContextExt;
    use plexspaces_blob::repository::sql::SqlBlobRepository;
    use plexspaces_grpc_middleware::jwt::{sign_jwt_with_keypair, JwtClaims};
    use plexspaces_proto::storage::v1::BlobConfig;
    use sqlx::any::AnyPoolOptions;
    use tower::ServiceExt;

    const BOUNDARY: &str = "xBOUNDARYx";

    fn token(kp: &JwtKeyPair, tenant: &str) -> String {
        let now = chrono::Utc::now().timestamp();
        let claims = JwtClaims {
            sub: format!("user-of-{tenant}"),
            exp: now + 3600,
            iat: now,
            iss: String::new(),
            aud: vec![],
            tenant_id: tenant.to_string(),
            roles: vec![],
            groups: vec![],
            is_admin: false,
            // A wildcard grant: these tokens name no namespace, and the empty namespace of a
            // blob is a scope that only a wildcard grant or an admin may name.
            namespaces: vec!["*".to_string()],
            ..Default::default()
        };
        sign_jwt_with_keypair(kp, &claims).unwrap()
    }

    async fn service() -> (Arc<BlobService>, tempfile::TempDir) {
        sqlx::any::install_default_drivers();
        let pool = AnyPoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let config = BlobConfig {
            backend: "local".into(),
            prefix: dir.path().to_string_lossy().into_owned(),
            ..Default::default()
        };
        let repository = Arc::new(SqlBlobRepository::new(pool).await.unwrap());
        let service = BlobService::new(config, repository).await.unwrap();
        (Arc::new(service), dir)
    }

    fn enabled(kp: &Arc<JwtKeyPair>) -> BlobHttpAuth {
        BlobHttpAuth {
            auth_disabled: false,
            jwt_key_pair: Some(kp.clone()),
            token_repo: None,
        }
    }

    fn upload(headers: &[(&str, String)]) -> HttpRequest<Body> {
        let body = format!(
            "--{b}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"f.txt\"\r\n\r\n\
             hello\r\n--{b}--\r\n",
            b = BOUNDARY
        );
        let mut request = HttpRequest::builder()
            .method("POST")
            .uri("/api/v1/blobs/upload")
            .header(
                header::CONTENT_TYPE,
                format!("multipart/form-data; boundary={BOUNDARY}"),
            );
        for (name, value) in headers {
            request = request.header(*name, value);
        }
        request.body(Body::from(body)).unwrap()
    }

    fn download(blob_id: &str, headers: &[(&str, String)]) -> HttpRequest<Body> {
        let mut request =
            HttpRequest::builder().uri(format!("/api/v1/blobs/{blob_id}/download/raw"));
        for (name, value) in headers {
            request = request.header(*name, value);
        }
        request.body(Body::empty()).unwrap()
    }

    fn bearer(kp: &JwtKeyPair, tenant: &str) -> (&'static str, String) {
        ("authorization", format!("Bearer {}", token(kp, tenant)))
    }

    async fn blob_id_of(response: Response) -> String {
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let reply: serde_json::Value = serde_json::from_slice(&body).unwrap();
        reply["blob_id"].as_str().unwrap().to_string()
    }

    #[tokio::test]
    async fn forged_tenant_header_without_credentials_is_rejected() {
        let kp = Arc::new(JwtKeyPair::generate_es256().unwrap());
        let (service, _dir) = service().await;
        let router = blob_router(service, enabled(&kp));

        let forged = [("x-tenant-id", "victim".to_string())];
        let response = router.clone().oneshot(upload(&forged)).await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let response = router.oneshot(download("any", &forged)).await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn a_namespace_header_outside_the_token_grant_is_forbidden() {
        let kp = Arc::new(JwtKeyPair::generate_es256().unwrap());
        let (service, _dir) = service().await;
        let router = blob_router(service, enabled(&kp));
        let now = chrono::Utc::now().timestamp();
        let restricted = sign_jwt_with_keypair(
            &kp,
            &JwtClaims {
                sub: "u".into(),
                exp: now + 3600,
                iat: now,
                tenant_id: "alice".into(),
                namespaces: vec!["a".into()],
                ..Default::default()
            },
        )
        .unwrap();
        let auth = ("authorization", format!("Bearer {restricted}"));

        let outside = [auth.clone(), ("x-namespace", "zzz".to_string())];
        let response = router.clone().oneshot(upload(&outside)).await.unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert!(!String::from_utf8_lossy(&body).contains("\"a\""), "the grant is not listed");

        let inside = [auth, ("x-namespace", "a".to_string())];
        let response = router.oneshot(upload(&inside)).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn a_restricted_token_cannot_reach_the_empty_namespace_even_with_a_forged_grant() {
        let kp = Arc::new(JwtKeyPair::generate_es256().unwrap());
        let (service, _dir) = service().await;
        let router = blob_router(service, enabled(&kp));
        let now = chrono::Utc::now().timestamp();
        let restricted = sign_jwt_with_keypair(
            &kp,
            &JwtClaims {
                sub: "u".into(),
                exp: now + 3600,
                iat: now,
                tenant_id: "alice".into(),
                namespaces: vec!["a".into()],
                ..Default::default()
            },
        )
        .unwrap();
        let auth = ("authorization", format!("Bearer {restricted}"));

        // No namespace named is the empty namespace: refused. A client-supplied grant header is
        // replaced by the layer with the one from the verified claims.
        let forged = [auth.clone(), ("x-allowed-namespaces", "*".to_string())];
        let response = router.clone().oneshot(upload(&forged)).await.unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let response = router.oneshot(upload(&[auth])).await.unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn token_signed_with_another_key_is_rejected() {
        let kp = Arc::new(JwtKeyPair::generate_es256().unwrap());
        let other = JwtKeyPair::generate_es256().unwrap();
        let (service, _dir) = service().await;
        let router = blob_router(service, enabled(&kp));

        let response = router
            .oneshot(upload(&[bearer(&other, "alice")]))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn verified_tenant_overrides_a_forged_header_and_cannot_reach_another_tenant() {
        let kp = Arc::new(JwtKeyPair::generate_es256().unwrap());
        let (service, _dir) = service().await;
        let router = blob_router(service.clone(), enabled(&kp));

        // alice's valid token plus a forged x-tenant-id naming bob
        let response = router
            .clone()
            .oneshot(upload(&[
                bearer(&kp, "alice"),
                ("x-tenant-id", "bob".to_string()),
            ]))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let blob_id = blob_id_of(response).await;

        let alice =
            plexspaces_common::RequestContext::new_without_auth("alice".into(), String::new());
        let bob = plexspaces_common::RequestContext::new_without_auth("bob".into(), String::new());
        assert!(
            service.get_metadata(&alice, &blob_id).await.is_ok(),
            "stored under the verified tenant"
        );
        assert!(
            service.get_metadata(&bob, &blob_id).await.is_err(),
            "the forged tenant got nothing"
        );

        // bob, authenticated, cannot download alice's blob even while forging alice's header
        let response = router
            .clone()
            .oneshot(download(
                &blob_id,
                &[bearer(&kp, "bob"), ("x-tenant-id", "alice".to_string())],
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let response = router
            .oneshot(download(&blob_id, &[bearer(&kp, "alice")]))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn session_cookie_authenticates_downloads_but_not_uploads() {
        let kp = Arc::new(JwtKeyPair::generate_es256().unwrap());
        let (service, _dir) = service().await;
        let router = blob_router(service, enabled(&kp));
        let cookie = ("cookie", format!("plexspaces_token={}", token(&kp, "alice")));

        // A cross-site form post carries the cookie automatically but never the bearer header.
        let response = router.clone().oneshot(upload(&[cookie.clone()])).await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        let response = router.clone().oneshot(upload(&[bearer(&kp, "alice")])).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let blob_id = blob_id_of(response).await;

        let response = router.oneshot(download(&blob_id, &[cookie])).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn bearer_header_is_required_for_every_state_changing_method() {
        let kp = Arc::new(JwtKeyPair::generate_es256().unwrap());
        let (service, _dir) = service().await;
        let router = blob_router(service, enabled(&kp));
        let cookie = format!("plexspaces_token={}", token(&kp, "alice"));

        for method in ["POST", "PUT", "PATCH", "DELETE"] {
            let request = HttpRequest::builder()
                .method(method)
                .uri("/api/v1/blobs/any/download/raw")
                .header("cookie", &cookie)
                .body(Body::empty())
                .unwrap();
            let response = router.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{method}");
        }
    }

    #[tokio::test]
    async fn auth_enabled_without_a_jwt_key_is_unavailable() {
        let auth = BlobHttpAuth {
            auth_disabled: false,
            jwt_key_pair: None,
            token_repo: None,
        };
        let (service, _dir) = service().await;
        let router = blob_router(service, auth);
        let kp = JwtKeyPair::generate_es256().unwrap();
        let response = router
            .oneshot(upload(&[bearer(&kp, "alice")]))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn disabled_auth_uses_the_client_headers_but_still_rejects_an_empty_tenant() {
        let auth = BlobHttpAuth {
            auth_disabled: true,
            jwt_key_pair: None,
            token_repo: None,
        };
        let (service, _dir) = service().await;
        let router = blob_router(service, auth);

        let ok = router
            .clone()
            .oneshot(upload(&[("x-tenant-id", "local".to_string())]))
            .await
            .unwrap();
        assert_eq!(ok.status(), StatusCode::OK);
        let empty = router
            .clone()
            .oneshot(upload(&[("x-tenant-id", String::new())]))
            .await
            .unwrap();
        assert_eq!(empty.status(), StatusCode::UNAUTHORIZED);
        let missing = router.oneshot(upload(&[])).await.unwrap();
        assert_eq!(missing.status(), StatusCode::UNAUTHORIZED);
    }
}
