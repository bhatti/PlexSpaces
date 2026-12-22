// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

//! HTTP REST bridge routes for the node crate.
//!
//! Each sub-module owns one domain: actors, nodes, deploy, auth.
//! `all_http_routes()` composes them into a single `axum::Router`.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use axum::Router;
use plexspaces_actor::ServiceLocator;
use plexspaces_services::actor_service::ActorServiceImpl;
use plexspaces_services::application_service::ApplicationServiceImpl;
use tokio::sync::RwLock;
pub mod actor_routes;
pub mod admin_routes;
pub mod auth_routes;
pub mod deploy_routes;
pub mod node_routes;
pub(crate) mod policy_gate;
pub mod ws_routes;

pub use actor_routes::actor_router;
pub use admin_routes::admin_router;
pub use auth_routes::{auth_router, AuthRouteState};
pub use deploy_routes::deploy_router;
pub use node_routes::node_router;
pub use ws_routes::{ws_router, WsRouteState};

/// Shared registry mapping `{tenant_id}/{application_id}` (see `static_mount_key`) → static
/// directory on disk.
///
/// Filled when a deploy's staged files are published and cleared at undeploy; the
/// `/apps/{tenant_id}/{app_id}/{*filepath}` route reads it per request.
pub type StaticRegistry = Arc<RwLock<HashMap<String, PathBuf>>>;

/// The registry key and URL segment of a tenant's application: tenant-qualified, so two tenants
/// can deploy the same application id and neither can take over the other's URL.
pub(crate) fn static_mount_key(tenant_id: &str, application_id: &str) -> String {
    format!("{tenant_id}/{application_id}")
}

/// Compose all HTTP bridge routes into a single router.
///
/// Static files are served through the shared `static_registry`, so a deploy takes effect
/// without a restart.
pub fn all_http_routes(
    actor_service: Arc<ActorServiceImpl>,
    service_locator: Arc<dyn ServiceLocator>,
    node_service: Arc<plexspaces_services::node_service::NodeServiceImpl>,
    metrics: Arc<dyn plexspaces_actor::MetricsServiceAccess>,
    application: &ApplicationServiceImpl,
    auth_disabled: bool,
    jwt_key_pair: Option<Arc<plexspaces_grpc_middleware::JwtKeyPair>>,
    auth_state: Option<AuthRouteState>,
    ws_state: WsRouteState,
    static_registry: StaticRegistry,
    tracing_service: Option<
        Arc<plexspaces_services::tracing_control_service::TracingControlServiceImpl>,
    >,
) -> Router {
    let tenant_repo = auth_state.as_ref().map(|s| s.tenant_repo.clone());
    let key_configured = jwt_key_pair.is_some();
    let mut base = actor_router(actor_service, auth_disabled, jwt_key_pair.clone())
        .merge(node_router(
            node_service,
            service_locator.clone(),
            metrics,
            auth_disabled,
            jwt_key_pair.clone(),
        ))
        .merge(deploy_router(
            service_locator,
            application,
            auth_disabled,
            jwt_key_pair,
            tenant_repo,
            static_registry.clone(),
        ))
        .merge(ws_router(ws_state))
        .merge(static_apps_router(static_registry));

    if let Some(svc) = tracing_service {
        base = base.merge(admin_router(svc, auth_disabled, key_configured));
    }

    if let Some(state) = auth_state {
        base.merge(auth_router(state))
    } else {
        base
    }
}

fn mime_from_path(path: &std::path::Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()) {
        Some("html") | Some("htm") => "text/html; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("js") | Some("mjs") => "application/javascript; charset=utf-8",
        Some("json") => "application/json",
        Some("wasm") => "application/wasm",
        Some("png") => "image/png",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("svg") => "image/svg+xml",
        Some("ico") => "image/x-icon",
        Some("txt") => "text/plain; charset=utf-8",
        Some("woff") => "font/woff",
        Some("woff2") => "font/woff2",
        _ => "application/octet-stream",
    }
}

/// The 404 every static lookup failure maps to (unknown app, missing or unreadable file).
fn not_found() -> axum::response::Response {
    use axum::response::IntoResponse;
    (axum::http::StatusCode::NOT_FOUND, "Not Found".to_string()).into_response()
}

/// The static directory registered for `app_id`. The registry read lock is released before
/// the caller touches the file system.
async fn lookup_app_dir(
    registry: &StaticRegistry,
    tenant_id: &str,
    app_id: &str,
) -> Option<PathBuf> {
    registry
        .read()
        .await
        .get(&static_mount_key(tenant_id, app_id))
        .cloned()
}

/// Serves `relative` from the static directory `dir` of an app. The one file-serving path of
/// `serve_static` and `serve_index`.
///
/// Decision: canonicalize (`tokio::fs`) the path and the directory, then prefix-check, so `..` and
/// symlinks cannot leave the directory. Rejected: lexical checks (they miss symlinks).
///
/// Decision: a path outside the directory gets the same 404 and body as a missing one (logged at
/// debug). Rejected: 403, an existence oracle for the node's file system.
///
/// Known limit: a symlink swapped in between check and read; only a writer of the app's own
/// directory (the node, at deploy time) can. Rejected: no-follow opens (platform-specific).
async fn serve_file_in(dir: &std::path::Path, relative: &str) -> axum::response::Response {
    use axum::http::StatusCode;
    use axum::response::IntoResponse;

    let Ok(canonical) = tokio::fs::canonicalize(dir.join(relative)).await else {
        return not_found();
    };
    let Ok(canonical_dir) = tokio::fs::canonicalize(dir).await else {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Internal Server Error".to_string(),
        )
            .into_response();
    };
    if !canonical.starts_with(&canonical_dir) {
        tracing::debug!("static path resolves outside the application directory");
        return not_found();
    }
    match tokio::fs::read(&canonical).await {
        Ok(bytes) => {
            let mime = mime_from_path(&canonical);
            ([(axum::http::header::CONTENT_TYPE, mime)], bytes).into_response()
        }
        Err(_) => not_found(),
    }
}

/// Serves one file of an app's static directory (see [`serve_file_in`]).
async fn serve_static(
    axum::extract::State(registry): axum::extract::State<StaticRegistry>,
    axum::extract::Path((tenant_id, app_id, filepath)): axum::extract::Path<(
        String,
        String,
        String,
    )>,
) -> axum::response::Response {
    match lookup_app_dir(&registry, &tenant_id, &app_id).await {
        Some(dir) => serve_file_in(&dir, &filepath).await,
        None => not_found(),
    }
}

/// Serves `index.html` for bare `/apps/{tenant_id}/{app_id}/` requests (with trailing slash), through the
/// same containment check as every other file: an `index.html` that is a symlink out of the
/// directory is refused.
async fn serve_index(
    axum::extract::State(registry): axum::extract::State<StaticRegistry>,
    axum::extract::Path((tenant_id, app_id)): axum::extract::Path<(String, String)>,
) -> axum::response::Response {
    match lookup_app_dir(&registry, &tenant_id, &app_id).await {
        Some(dir) => serve_file_in(&dir, "index.html").await,
        None => not_found(),
    }
}

/// Redirects `/apps/{tenant_id}/{app_id}` (no trailing slash) to its slash form.
async fn redirect_to_slash(
    axum::extract::Path((tenant_id, app_id)): axum::extract::Path<(String, String)>,
) -> axum::response::Response {
    use axum::response::IntoResponse;

    let location = format!("/apps/{}/", static_mount_key(&tenant_id, &app_id));
    (
        axum::http::StatusCode::MOVED_PERMANENTLY,
        [(axum::http::header::LOCATION, location)],
    )
        .into_response()
}

/// Build the dynamic `/apps/{tenant_id}/{app_id}/{*filepath}` router.
///
/// Serves static files of any deployed app that registered a static directory; the registry is
/// read per request, so an add or removal takes effect at once.
fn static_apps_router(registry: StaticRegistry) -> Router {
    Router::new()
        .route(
            policy_gate::APPS_REDIRECT.path,
            axum::routing::get(redirect_to_slash),
        )
        .route(
            policy_gate::APPS_INDEX.path,
            axum::routing::get(serve_index),
        )
        .route(
            policy_gate::APPS_FILE.path,
            axum::routing::get(serve_static),
        )
        .with_state(registry)
        .layer(axum::middleware::map_response(sandbox_headers))
}

/// Gives every `/apps/` response an opaque origin, no framing and no sniffing, so a tenant's
/// HTML or SVG cannot act with the node's cookies (docs/security.md "Deployed app pages").
async fn sandbox_headers(mut response: axum::response::Response) -> axum::response::Response {
    plexspaces_common::response_headers::insert_hardening_headers(
        response.headers_mut(),
        plexspaces_common::response_headers::TENANT_PAGE_POLICY,
    );
    response
}

#[cfg(test)]
mod static_serve_unit_tests {
    use super::*;
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;

    async fn make_registry_with_index(html: &str) -> (StaticRegistry, tempfile::TempDir) {
        let tmp = tempfile::TempDir::new().unwrap();
        let index_path = tmp.path().join("index.html");
        tokio::fs::write(&index_path, html.as_bytes())
            .await
            .unwrap();
        let registry: StaticRegistry = Arc::new(tokio::sync::RwLock::new(HashMap::new()));
        registry
            .write()
            .await
            .insert("t/my-app".to_string(), tmp.path().to_path_buf());
        (registry, tmp)
    }

    #[tokio::test]
    async fn test_index_html_served_with_correct_content_type() {
        let (registry, _tmp) = make_registry_with_index("<html>ok</html>").await;
        let router = static_apps_router(registry);

        let resp = router
            .oneshot(
                Request::get("/apps/t/my-app/")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
        let ct = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(ct.contains("text/html"), "expected text/html, got: {}", ct);

        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(body.as_ref(), b"<html>ok</html>");
    }

    #[tokio::test]
    async fn test_no_trailing_slash_redirects_to_slash() {
        let (registry, _tmp) = make_registry_with_index("<html>redirect</html>").await;
        let router = static_apps_router(registry);

        let resp = router
            .oneshot(
                Request::get("/apps/t/my-app")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::MOVED_PERMANENTLY);
        let location = resp
            .headers()
            .get("location")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert_eq!(location, "/apps/t/my-app/");
    }

    #[tokio::test]
    async fn apps_responses_carry_the_sandbox_headers() {
        let (registry, _tmp) = make_registry_with_index("<html>ok</html>").await;
        let requests = [
            ("GET", "/apps/t/my-app/"),
            ("GET", "/apps/t/my-app"),
            ("GET", "/apps/t/my-app/missing.txt"),
            ("GET", "/apps/t/none/"),
            ("HEAD", "/apps/t/my-app/"),
            ("POST", "/apps/t/my-app/"),
        ];
        for (method, path) in requests {
            let request = Request::builder()
                .method(method)
                .uri(path)
                .body(axum::body::Body::empty())
                .unwrap();
            let resp = static_apps_router(registry.clone())
                .oneshot(request)
                .await
                .unwrap();
            let header = |name: &str| resp.headers().get(name).and_then(|v| v.to_str().ok());
            assert_eq!(
                header("content-security-policy"),
                Some("sandbox allow-scripts; frame-ancestors 'none'"),
                "{method} {path}"
            );
            assert_eq!(
                header("x-content-type-options"),
                Some("nosniff"),
                "{method} {path}"
            );
            assert_eq!(
                header("referrer-policy"),
                Some("no-referrer"),
                "{method} {path}"
            );
        }
    }

    #[tokio::test]
    async fn test_missing_file_returns_404() {
        let (registry, _tmp) = make_registry_with_index("<html>test</html>").await;
        let router = static_apps_router(registry);

        let resp = router
            .oneshot(
                Request::get("/apps/t/my-app/missing.txt")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn test_unknown_app_returns_404() {
        let registry: StaticRegistry = Arc::new(tokio::sync::RwLock::new(HashMap::new()));
        let router = static_apps_router(registry);

        let resp = router
            .oneshot(
                Request::get("/apps/t/not-deployed/")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn test_js_file_served_with_js_content_type() {
        let tmp = tempfile::TempDir::new().unwrap();
        tokio::fs::write(tmp.path().join("client.js"), b"console.log('hi')")
            .await
            .unwrap();
        let registry: StaticRegistry = Arc::new(tokio::sync::RwLock::new(HashMap::new()));
        registry
            .write()
            .await
            .insert("t/my-app".to_string(), tmp.path().to_path_buf());
        let router = static_apps_router(registry);

        let resp = router
            .oneshot(
                Request::get("/apps/t/my-app/client.js")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::OK);
        let ct = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(
            ct.contains("javascript"),
            "expected javascript, got: {}",
            ct
        );
    }

    /// Status and body of `GET uri` against a registry whose "my-app" directory holds
    /// `inside.txt`, a symlink `escape.txt` to `secret.txt`, which sits next to (outside) the
    /// directory.
    #[cfg(unix)]
    async fn response_of(uri: &str) -> (StatusCode, Vec<u8>) {
        let tmp = tempfile::TempDir::new().unwrap();
        let app_dir = tmp.path().join("app");
        tokio::fs::create_dir(&app_dir).await.unwrap();
        tokio::fs::write(app_dir.join("inside.txt"), b"in")
            .await
            .unwrap();
        tokio::fs::write(tmp.path().join("secret.txt"), b"secret")
            .await
            .unwrap();
        std::os::unix::fs::symlink(tmp.path().join("secret.txt"), app_dir.join("escape.txt"))
            .unwrap();
        let registry: StaticRegistry = Arc::new(tokio::sync::RwLock::new(HashMap::new()));
        registry
            .write()
            .await
            .insert("t/my-app".to_string(), app_dir);
        let resp = static_apps_router(registry)
            .oneshot(Request::get(uri).body(axum::body::Body::empty()).unwrap())
            .await
            .unwrap();
        let status = resp.status();
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, body.to_vec())
    }

    /// Path checks of `serve_static`: a file inside is served, and a missing path, a symlink
    /// and a `..` that resolve outside the directory (the target existing or not) all get the
    /// same 404 with the same body, so the status is no oracle for files outside the directory.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_static_path_checks() {
        let (status, body) = response_of("/apps/t/my-app/inside.txt").await;
        assert_eq!(
            (status, body.as_slice()),
            (StatusCode::OK, b"in".as_slice())
        );

        let missing = response_of("/apps/t/my-app/missing.txt").await;
        assert_eq!(missing, (StatusCode::NOT_FOUND, b"Not Found".to_vec()));
        for uri in [
            "/apps/t/my-app/escape.txt",
            "/apps/t/my-app/..%2Fsecret.txt",
            "/apps/t/my-app/..%2Fno-such.txt",
        ] {
            assert_eq!(response_of(uri).await, missing, "{uri}");
        }
    }

    /// An `index.html` that is a symlink to a file outside the app directory is the same 404 as
    /// a missing one (the file exists, so canonicalization succeeds and the prefix check refuses
    /// it), never its content.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_symlinked_index_html_cannot_escape_the_app_directory() {
        let tmp = tempfile::TempDir::new().unwrap();
        let app_dir = tmp.path().join("app");
        tokio::fs::create_dir(&app_dir).await.unwrap();
        tokio::fs::write(tmp.path().join("secret.txt"), b"secret")
            .await
            .unwrap();
        std::os::unix::fs::symlink(tmp.path().join("secret.txt"), app_dir.join("index.html"))
            .unwrap();
        let registry: StaticRegistry = Arc::new(tokio::sync::RwLock::new(HashMap::new()));
        registry
            .write()
            .await
            .insert("t/my-app".to_string(), app_dir);

        let resp = static_apps_router(registry)
            .oneshot(
                Request::get("/apps/t/my-app/")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(body.as_ref(), b"Not Found");
    }
}
