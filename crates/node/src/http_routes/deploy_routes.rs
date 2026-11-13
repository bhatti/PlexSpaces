// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

//! HTTP routes for WASM application deploy and undeploy.
//!
//! Deploy accepts a single `app_file` zip (WAR-style):
//!   app.zip
//!   ├── app.wasm          (required)
//!   ├── app-config.toml   (optional)
//!   └── static/           (optional — served at /apps/<app_id>/ after deploy)
//!
//! The zip is extracted in memory. Static files are written to
//! `{wasm_apps_dir}/{app_id}/static/` on disk so they survive restarts,
//! and the path is registered in the shared StaticRegistry under `app_id`
//! for immediate serving at `/apps/{app_id}/`.
//! Undeploy removes the entry from the registry and deletes the static dir.

use std::io::Read;
use std::path::{Component, PathBuf};
use std::sync::Arc;

use axum::{
    extract::{DefaultBodyLimit, Extension, Path, State},
    http::StatusCode,
    http::header::RETRY_AFTER,
    response::{IntoResponse, Json, Response},
    routing::{delete, post},
    Router,
};
use std::future::Future;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use plexspaces_actor::{NodeConnectivity, ServiceLocator};
use plexspaces_common::validate_application_id;
use plexspaces_services::user_service::TenantRepository;

use crate::http_gateway::{identity_of, scoped_grpc_request};
use crate::http_jwt::JwtClaims;
use crate::http_routes::policy_gate::{self, authorize_caller};
use crate::http_routes::StaticRegistry;
use crate::wasm_apps_loader::MAX_APP_FILE_BYTES;

/// Maximum compressed zip size accepted from clients.
const MAX_APP_BODY_SIZE: usize = 200 * 1024 * 1024;
/// Maximum total decompressed bytes across all used entries (zip-bomb guard).
///
/// Design decision: equal to the upload body limit, so an archive that is accepted at all can at
/// most be stored uncompressed. Deflate reaches about 1000:1, so a larger cap let one 200 MiB
/// upload demand hundreds of MiB of memory per request. Rejected alternative: a 500
/// MiB cap, which sits above anything a legitimate app needs.
const MAX_DECOMPRESSED_STATIC_BYTES: usize = 200 * 1024 * 1024;
/// Maximum number of entries (files and directories) in an uploaded zip.
///
/// Design decision: the count is checked from the central directory before any entry is read,
/// because every entry costs a header parse and a name allocation even when it is never inflated.
/// Rejected alternative: counting while iterating, which does the work before refusing.
const MAX_ZIP_ENTRIES: usize = 10_000;
/// Maximum number of deploys past the upload at the same time (unpacking or deploying).
///
/// Design decision: each such deploy holds its input zip (up to `MAX_APP_BODY_SIZE`) plus its
/// unpacked files (up to `MAX_DECOMPRESSED_STATIC_BYTES`), so the limit bounds that memory to
/// this many times both; uploads in flight are not counted. A request that finds
/// every slot taken is answered `503` with `Retry-After` at once; it does not queue behind long
/// inflates. Rejected alternatives: a `tower` limit layer (the `limit`/`load-shed` features are
/// not enabled for this crate) and a limiter field on `DeployRouteState`.
const MAX_CONCURRENT_DEPLOY_UNPACKS: usize = 4;
/// Seconds a client is told to wait before retrying a deploy refused for lack of a free slot.
const DEPLOY_RETRY_AFTER_SECONDS: &str = "5";

/// State shared across deploy HTTP handlers.
#[derive(Clone)]
pub struct DeployRouteState {
    /// Service locator for accessing node-wide services.
    pub service_locator: Arc<dyn ServiceLocator>,
    /// Node connectivity for inter-node communication.
    pub node_connectivity: Arc<dyn NodeConnectivity>,
    /// When true, authentication checks are skipped.
    pub auth_disabled: bool,
    /// JWT key pair for verifying bearer tokens. None when auth is disabled.
    pub jwt_key_pair: Option<Arc<plexspaces_grpc_middleware::JwtKeyPair>>,
    /// Tenant repository for resolving tenant context from JWT claims. None when auth is disabled.
    pub tenant_repo: Option<Arc<dyn TenantRepository>>,
    /// Shared static file registry — populated on deploy, cleared on undeploy.
    pub static_registry: StaticRegistry,
}

/// Build the deploy/undeploy HTTP router.
pub fn deploy_router(
    service_locator: Arc<dyn ServiceLocator>,
    node_connectivity: Arc<dyn NodeConnectivity>,
    auth_disabled: bool,
    jwt_key_pair: Option<Arc<plexspaces_grpc_middleware::JwtKeyPair>>,
    tenant_repo: Option<Arc<dyn TenantRepository>>,
    static_registry: StaticRegistry,
) -> Router {
    let state = DeployRouteState {
        service_locator,
        node_connectivity,
        auth_disabled,
        jwt_key_pair,
        tenant_repo,
        static_registry,
    };

    // The unpack limiter is created per router and handed to the handler as a request extension:
    // no global, no `DeployRouteState` field.
    let unpack_slots = Arc::new(Semaphore::new(MAX_CONCURRENT_DEPLOY_UNPACKS));

    Router::new()
        .route(policy_gate::DEPLOY.path, post(handle_deploy))
        .route(policy_gate::UNDEPLOY.path, delete(handle_undeploy))
        .layer(Extension(unpack_slots))
        .layer(DefaultBodyLimit::max(MAX_APP_BODY_SIZE))
        .with_state(state)
}

/// Why a deploy request failed: a plain status and message, or no free unpack slot.
#[derive(Debug)]
enum DeployFailure {
    Plain(StatusCode, String),
    Busy,
}

impl From<(StatusCode, String)> for DeployFailure {
    fn from((status, message): (StatusCode, String)) -> Self {
        DeployFailure::Plain(status, message)
    }
}

impl IntoResponse for DeployFailure {
    fn into_response(self) -> Response {
        match self {
            DeployFailure::Plain(status, message) => (status, message).into_response(),
            DeployFailure::Busy => (
                StatusCode::SERVICE_UNAVAILABLE,
                [(RETRY_AFTER, DEPLOY_RETRY_AFTER_SECONDS)],
                "Too many deploys are being unpacked; retry later".to_string(),
            )
                .into_response(),
        }
    }
}

/// Takes one of the `limiter` slots without waiting; `Busy` when none is free.
///
/// Design decision: the slot is an owned permit that the handler keeps (see
/// [`hold_slot_while`]) until the whole deploy ends, not only until the unpack returns: the
/// unpacked module and static files stay in memory through registration and the deploy call, so
/// releasing earlier would let a new unpack start while earlier deploys still hold their
/// buffers. Rejected alternative: moving the permit into the blocking unpack closure, which
/// freed it as soon as the inflate finished.
fn take_slot(limiter: &Arc<Semaphore>) -> Result<OwnedSemaphorePermit, DeployFailure> {
    limiter
        .clone()
        .try_acquire_owned()
        .map_err(|_| DeployFailure::Busy)
}

/// Runs `phase` to completion while owning `slot`, then releases it. The slot is dropped on
/// every exit: success, error, a panic unwinding through `phase`, or the request being dropped.
async fn hold_slot_while<T>(slot: OwnedSemaphorePermit, phase: impl Future<Output = T>) -> T {
    let _slot = slot;
    phase.await
}

/// Runs `work` on the blocking pool, off the async workers.
///
/// A panic or cancelled task is a neutral `500`: only whether it panicked is logged, never the
/// payload, which could echo upload bytes.
async fn run_blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, (StatusCode, String)> + Send + 'static,
) -> Result<T, DeployFailure> {
    let joined = tokio::task::spawn_blocking(work).await;
    match joined {
        Ok(result) => result.map_err(DeployFailure::from),
        Err(e) => {
            tracing::error!(panicked = e.is_panic(), "deploy unpack task did not finish");
            Err(DeployFailure::Plain(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Deploy unpack failed".to_string(),
            ))
        }
    }
}

/// Unpacks an app zip off the async workers.
async fn unpack_blocking(zip_bytes: Vec<u8>) -> Result<UnpackedApp, DeployFailure> {
    run_blocking(move || unpack_app_zip(&zip_bytes)).await
}

/// The validated fields of the deploy form.
struct DeployUpload {
    application_id: String,
    name: String,
    version: String,
    behavior_kind: Option<String>,
    zip_bytes: Vec<u8>,
}

/// Authorizes the caller of `route` (see [`authorize_caller`]) and returns its tenant: the
/// claims' tenant, or empty when authentication is off.
///
/// Decision: the deploy routes ask the gRPC policy table through the shared gate instead of
/// keeping their own idea of who may deploy, so the two entry points cannot drift. Rejected
/// alternative: a hard-coded `is_admin` test here.
fn authorized_tenant(
    s: &DeployRouteState,
    claims: Option<Extension<JwtClaims>>,
    route: &policy_gate::GatedRoute,
) -> Result<String, (StatusCode, String)> {
    tenant_of_authorized_caller(
        s.auth_disabled,
        s.jwt_key_pair.is_some(),
        claims.map(|Extension(claims)| claims),
        route,
    )
}

fn tenant_of_authorized_caller(
    auth_disabled: bool,
    key_configured: bool,
    claims: Option<JwtClaims>,
    route: &policy_gate::GatedRoute,
) -> Result<String, (StatusCode, String)> {
    authorize_caller(auth_disabled, key_configured, claims.as_ref(), route.grpc_method)?;
    Ok(claims.map(|claims| claims.tenant_id).unwrap_or_default())
}

async fn handle_deploy(
    State(s): State<DeployRouteState>,
    claims: Option<Extension<JwtClaims>>,
    Extension(unpack_slots): Extension<Arc<Semaphore>>,
    multipart: axum::extract::Multipart,
) -> Result<Json<serde_json::Value>, DeployFailure> {
    let identity = identity_of(claims.as_ref().map(|Extension(claims)| claims));
    // Authorize before reading the upload or touching disk.
    let tenant_id = authorized_tenant(&s, claims, &policy_gate::DEPLOY)?;

    let upload = read_deploy_upload(multipart).await?;
    // The slot is taken once the upload is read (a slow uploader must not hold one) and kept
    // until the deploy ends, because the unpacked files stay in memory until then.
    let slot = take_slot(&unpack_slots)?;
    hold_slot_while(slot, deploy_upload(&s, &tenant_id, &identity, upload)).await
}

/// Unpacks `upload` and deploys it for `tenant_id`, forwarding the caller's verified `identity`
/// to the application service; the caller holds the unpack slot meanwhile.
async fn deploy_upload(
    s: &DeployRouteState,
    tenant_id: &str,
    identity: &axum::http::HeaderMap,
    mut upload: DeployUpload,
) -> Result<Json<serde_json::Value>, DeployFailure> {
    use plexspaces_proto::application::v1::application_service_server::ApplicationService;
    use plexspaces_services::application_service::ApplicationServiceImpl;

    let application_id = upload.application_id.clone();
    // The zip moves into the unpack task; the upload keeps only its form fields.
    let zip_bytes = std::mem::take(&mut upload.zip_bytes);
    let (wasm_bytes, config_str, static_files) = unpack_blocking(zip_bytes).await?;
    let config = application_spec(config_str.as_deref(), &upload)?;

    let registered_static =
        register_static_files(&s, &tenant_id, &application_id, &static_files).await?;

    let request = deploy_request(upload, wasm_bytes, config);

    ensure_tenant(&s, &tenant_id).await;

    let app_service =
        ApplicationServiceImpl::new(s.service_locator.clone(), Some(s.node_connectivity.clone()));
    // A scope that is not a valid header value is an `InvalidArgument` (400) like any other
    // refused deploy, and is cleaned up the same way.
    let outcome = match scoped_grpc_request(
        request,
        &tenant_id,
        Some(&application_id),
        identity,
        !s.auth_disabled,
    ) {
        Ok(grpc_request) => app_service.deploy_application(grpc_request).await,
        Err(status) => Err(status),
    };
    let response = outcome
        .map_err(|e| {
            let mapped = map_deploy_error(&application_id, &e);
            // Clean up static files on gRPC failure so we don't leave orphaned state.
            if registered_static {
                discard_static_files(&s, &tenant_id, &application_id);
            }
            DeployFailure::from(mapped)
        })?;

    let inner = response.into_inner();
    Ok(Json(serde_json::json!({
        "success": inner.success,
        "application_id": inner.application_id,
        "status": format!("{:?}", inner.status),
        "error": inner.error
    })))
}

/// The gRPC deploy request for an upload, its unpacked module and its spec.
fn deploy_request(
    upload: DeployUpload,
    wasm_bytes: Vec<u8>,
    config: plexspaces_proto::application::v1::ApplicationSpec,
) -> plexspaces_proto::application::v1::DeployApplicationRequest {
    use plexspaces_proto::application::v1::DeployApplicationRequest;
    use plexspaces_proto::wasm::v1::WasmModule;

    DeployApplicationRequest {
        request_id: ulid::Ulid::new().to_string(),
        application_id: upload.application_id,
        name: upload.name.clone(),
        version: upload.version.clone(),
        wasm_module: Some(WasmModule {
            name: upload.name,
            version: upload.version,
            module_bytes: wasm_bytes,
            module_hash: String::new(),
            ..Default::default()
        }),
        config: Some(config),
        initial_state: vec![],
    }
}

/// Logs a failed deploy and maps it to a client error for `InvalidArgument`, a server error
/// otherwise.
fn map_deploy_error(application_id: &str, e: &tonic::Status) -> (StatusCode, String) {
    tracing::error!(application_id = %application_id, error = %e, "deploy_application failed");
    let status = if e.code() == tonic::Code::InvalidArgument {
        StatusCode::BAD_REQUEST
    } else {
        StatusCode::INTERNAL_SERVER_ERROR
    };
    (status, format!("Deployment failed: {}", e))
}

/// A text field of the deploy form.
async fn read_text_field(
    field: axum::extract::multipart::Field<'_>,
    label: &str,
) -> Result<String, (StatusCode, String)> {
    field.text().await.map_err(|e| {
        (
            StatusCode::BAD_REQUEST,
            format!("Failed to read {}: {}", label, e),
        )
    })
}

/// Reads and validates the deploy form: the application id (checked against path traversal),
/// optional name, version and behavior kind, and the app zip.
async fn read_deploy_upload(
    mut multipart: axum::extract::Multipart,
) -> Result<DeployUpload, (StatusCode, String)> {
    let mut form = DeployForm::default();
    while let Some(field) = multipart.next_field().await.map_err(|e| {
        (
            StatusCode::BAD_REQUEST,
            format!("Failed to parse multipart: {}", e),
        )
    })? {
        form.absorb(field).await?;
    }
    form.finish()
}

/// The `app_file` field: at most `MAX_APP_BODY_SIZE` bytes.
async fn read_app_file(
    field: axum::extract::multipart::Field<'_>,
) -> Result<Vec<u8>, (StatusCode, String)> {
    let bytes = field.bytes().await.map_err(|e| {
        (
            StatusCode::BAD_REQUEST,
            format!("Failed to read app_file: {}", e),
        )
    })?;
    if bytes.len() > MAX_APP_BODY_SIZE {
        return Err((
            StatusCode::PAYLOAD_TOO_LARGE,
            format!(
                "app_file {} bytes exceeds maximum {} bytes",
                bytes.len(),
                MAX_APP_BODY_SIZE
            ),
        ));
    }
    // `From<Bytes> for Vec<u8>` reuses the allocation when the buffer is not shared.
    Ok(Vec::from(bytes))
}

/// The deploy form fields read so far; [`DeployForm::finish`] validates them.
#[derive(Default)]
struct DeployForm {
    application_id: Option<String>,
    name: Option<String>,
    version: Option<String>,
    behavior_kind: Option<String>,
    app_zip_data: Option<Vec<u8>>,
}

impl DeployForm {
    /// Reads one multipart field into the form; unknown fields are ignored.
    async fn absorb(
        &mut self,
        field: axum::extract::multipart::Field<'_>,
    ) -> Result<(), (StatusCode, String)> {
        let field_name = field.name().unwrap_or("").to_string();
        match field_name.as_str() {
            "application_id" => {
                self.application_id = Some(read_text_field(field, "application_id").await?)
            }
            "name" => self.name = Some(read_text_field(field, "name").await?),
            "version" => self.version = Some(read_text_field(field, "version").await?),
            "behavior_kind" => {
                self.behavior_kind = Some(read_text_field(field, "behavior_kind").await?)
            }
            "app_file" => self.app_zip_data = Some(read_app_file(field).await?),
            _ => {}
        }
        Ok(())
    }

    /// Requires the application id (checked against path traversal) and the zip; defaults the
    /// name to the id and the version to `1.0.0`.
    fn finish(self) -> Result<DeployUpload, (StatusCode, String)> {
        let application_id = self.application_id.ok_or_else(|| {
            (
                StatusCode::BAD_REQUEST,
                "application_id is required".to_string(),
            )
        })?;

        // The id becomes a namespace and a directory name: the shared validator keeps it from
        // escaping the apps directory.
        validate_application_id(&application_id)
            .map_err(|e| (StatusCode::BAD_REQUEST, format!("application_id is invalid: {e}")))?;

        let name = self.name.unwrap_or_else(|| application_id.clone());
        let version = self.version.unwrap_or_else(|| "1.0.0".to_string());

        let zip_bytes = self.app_zip_data.ok_or_else(|| {
            (
                StatusCode::BAD_REQUEST,
                "app_file (zip) is required".to_string(),
            )
        })?;

        Ok(DeployUpload {
            application_id,
            name,
            version,
            behavior_kind: self.behavior_kind,
            zip_bytes,
        })
    }
}

/// The WASM module, the optional `app-config.toml` text and the static files of an app zip.
type UnpackedApp = (Vec<u8>, Option<String>, Vec<(String, Vec<u8>)>);

/// Extracts the zip in memory and checks it holds a WASM module.
fn unpack_app_zip(zip_bytes: &[u8]) -> Result<UnpackedApp, (StatusCode, String)> {
    let (wasm_bytes, config_str, static_files) = extract_app_zip(zip_bytes)
        .map_err(|e| (StatusCode::BAD_REQUEST, format!("Invalid app zip: {}", e)))?;

    let wasm_bytes = wasm_bytes.ok_or_else(|| {
        (
            StatusCode::BAD_REQUEST,
            "app.zip must contain a .wasm file at the top level".to_string(),
        )
    })?;

    // Validate WASM magic
    if wasm_bytes.len() < 4 || &wasm_bytes[0..4] != b"\0asm" {
        return Err((
            StatusCode::BAD_REQUEST,
            "app.wasm has invalid WASM magic number".to_string(),
        ));
    }

    Ok((wasm_bytes, config_str, static_files))
}

/// The spec to deploy: the uploaded `app-config.toml`, or the default spec when the zip has
/// none. A config that does not parse is a client error: deploying the default spec instead
/// would silently drop what the config declared (supervisor tree, required service links).
/// `static_mount` from the uploaded TOML is intentionally ignored; the serve URL is always
/// `/apps/{application_id}/` to prevent mount hijacking.
fn application_spec(
    config_str: Option<&str>,
    upload: &DeployUpload,
) -> Result<plexspaces_proto::application::v1::ApplicationSpec, (StatusCode, String)> {
    use crate::wasm_apps_loader::parse_api_app_config_toml;
    use plexspaces_services::create_default_application_spec;

    match config_str {
        Some(toml_str) => parse_api_app_config_toml(toml_str, &upload.name)
            .map(|mut spec| {
                // A file without `version` takes the form's version.
                if spec.version.is_empty() {
                    spec.version = upload.version.clone();
                }
                spec
            })
            .map_err(|e| {
                (
                    StatusCode::BAD_REQUEST,
                    format!("Invalid app-config.toml: {e}"),
                )
            }),
        None => Ok(create_default_application_spec(
            &upload.name,
            &upload.version,
            upload.behavior_kind.as_deref(),
        )),
    }
}

/// Persists static files and registers them in the static registry, keyed by `application_id`
/// (the URL segment under /apps/). This happens before the gRPC call so actors can serve files
/// immediately; callers discard them again if the deploy fails. Returns whether anything was
/// registered.
async fn register_static_files(
    s: &DeployRouteState,
    tenant_id: &str,
    application_id: &str,
    static_files: &[(String, Vec<u8>)],
) -> Result<bool, (StatusCode, String)> {
    if static_files.is_empty() {
        return Ok(false);
    }
    let static_dir = static_dir_of(tenant_id, application_id)
        .map_err(|e| (StatusCode::BAD_REQUEST, e))?;
    // The /apps/{application_id}/ URL is node-wide, so another tenant's mount of the same id
    // must not be taken over.
    if let Some(existing) = s.static_registry.read().await.get(application_id) {
        if *existing != static_dir {
            return Err((
                StatusCode::CONFLICT,
                format!("application_id '{application_id}' is served by another tenant"),
            ));
        }
    }
    persist_static_files(&static_dir, static_files)
        .await
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to save static files: {}", e),
            )
        })?;

    s.static_registry
        .write()
        .await
        .insert(application_id.to_string(), static_dir.clone());
    tracing::info!(
        application_id = %application_id,
        url = %format!("/apps/{}/", application_id),
        dir = %static_dir.display(),
        "Static files registered"
    );
    Ok(true)
}

/// Removes the static files of `application_id` in the background.
fn discard_static_files(s: &DeployRouteState, tenant_id: &str, application_id: &str) {
    let registry = s.static_registry.clone();
    let tenant_id = tenant_id.to_string();
    let app_id = application_id.to_string();
    tokio::spawn(async move {
        remove_static_files(&tenant_id, &app_id, &registry).await;
    });
}

/// Makes sure the deploying tenant exists; a failure is logged and does not stop the deploy.
async fn ensure_tenant(s: &DeployRouteState, tenant_id: &str) {
    if let Some(ref tenant_repo) = s.tenant_repo {
        match tenant_repo.get_or_create_by_slug(tenant_id, tenant_id).await {
            Ok(_) => tracing::info!(tenant_id = %tenant_id, "Tenant ensured on deploy"),
            Err(e) => tracing::warn!(tenant_id = %tenant_id, error = %e, "Failed to ensure tenant"),
        }
    }
}

async fn handle_undeploy(
    State(s): State<DeployRouteState>,
    claims: Option<Extension<JwtClaims>>,
    Path(application_id): Path<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    use plexspaces_proto::application::v1::{
        application_service_server::ApplicationService, UndeployApplicationRequest,
    };
    use plexspaces_services::application_service::ApplicationServiceImpl;

    let identity = identity_of(claims.as_ref().map(|Extension(claims)| claims));
    let tenant_id = authorized_tenant(&s, claims, &policy_gate::UNDEPLOY)?;

    validate_application_id(&application_id)
        .map_err(|e| (StatusCode::BAD_REQUEST, format!("application_id is invalid: {e}")))?;

    remove_static_files(&tenant_id, &application_id, &s.static_registry).await;

    let app_service = ApplicationServiceImpl::new(s.service_locator.clone(), None);
    let grpc_request = scoped_grpc_request(
        UndeployApplicationRequest {
            request_id: ulid::Ulid::new().to_string(),
            application_id: application_id.clone(),
            timeout: None,
        },
        &tenant_id,
        None,
        &identity,
        !s.auth_disabled,
    )
    .map_err(|e| (StatusCode::BAD_REQUEST, e.message().to_string()))?;

    let response = app_service
        .undeploy_application(grpc_request)
        .await
        .map_err(|e| {
            if e.code() == tonic::Code::NotFound {
                (StatusCode::NOT_FOUND, e.message().to_string())
            } else if e.code() == tonic::Code::InvalidArgument {
                (StatusCode::BAD_REQUEST, e.message().to_string())
            } else {
                tracing::error!(application_id = %application_id, error = %e, "undeploy_application failed");
                (StatusCode::INTERNAL_SERVER_ERROR, format!("Undeployment failed: {}", e))
            }
        })?;

    let inner = response.into_inner();
    Ok(Json(serde_json::json!({
        "success": inner.success,
        "error": inner.error
    })))
}

// ─── Zip extraction ───────────────────────────────────────────────────────────

/// Extract app.wasm, app-config.toml, and static/* from the zip bytes.
/// Returns (wasm_bytes, config_toml_str, static_files: Vec<(relative_path, bytes)>).
///
/// Security: rejects entries with path traversal (`..`, absolute paths) and
/// enforces a total decompressed-size cap to prevent zip-bomb exhaustion.
fn extract_app_zip(
    zip_bytes: &[u8],
) -> Result<(Option<Vec<u8>>, Option<String>, Vec<(String, Vec<u8>)>), String> {
    extract_app_zip_with_cap(zip_bytes, MAX_DECOMPRESSED_STATIC_BYTES)
}

/// `extract_app_zip` with the total decompressed cap as a parameter, so the tests can exercise
/// the cap with kilobyte zips instead of 200 MiB ones.
///
/// Design decision: the cap is charged with the bytes actually inflated, never with the sizes the
/// headers declare. The zip crate does not stop inflating at the declared size, so a header that
/// understates its entry would otherwise let each entry inflate to the per-entry limit while the
/// running total stayed near zero, and `static_files` keeps every buffer. Each read therefore stops
/// one byte past the remaining budget. The declared size is still checked first as an early exit
/// for honest oversized entries. Entries that are not used (see `is_used_entry`) are never
/// inflated; their names are still checked for traversal. Rejected alternative: trusting the
/// declared sizes and bounding only each entry, which left total memory at entries x per-entry
/// limit.
///
/// Memory bound: each entry buffer is allocated up front by `entry_buffer_capacity` (the declared
/// size plus one, never more than the remaining budget plus one), so an honest header costs one
/// exact allocation and a lying one is capped at remaining + 1 before it grows. Held memory is
/// therefore the cap plus allocator slack (a lying entry may still double its buffer once while
/// growing), not the cap alone. Rejected alternative: a growing `Vec::new()`, whose capacity
/// doubling retained up to twice the bytes charged.
fn extract_app_zip_with_cap(
    zip_bytes: &[u8],
    cap: usize,
) -> Result<(Option<Vec<u8>>, Option<String>, Vec<(String, Vec<u8>)>), String> {
    let cursor = std::io::Cursor::new(zip_bytes);
    let mut archive =
        zip::ZipArchive::new(cursor).map_err(|e| format!("Not a valid zip: {}", e))?;
    check_entry_count(archive.len())?;

    let mut wasm: Option<Vec<u8>> = None;
    let mut config: Option<String> = None;
    let mut static_files: Vec<(String, Vec<u8>)> = Vec::new();
    let mut total_decompressed: usize = 0;

    for i in 0..archive.len() {
        let mut entry = archive
            .by_index(i)
            .map_err(|e| format!("Failed to read zip entry {}: {}", i, e))?;

        if entry.is_dir() {
            continue;
        }

        let name = entry.name().to_string();

        // Reject entries with path traversal components, used or not.
        reject_traversal(&name)?;

        if !is_used_entry(&name) {
            continue;
        }

        // Cap decompressed size to prevent zip-bomb OOM.
        let remaining = cap - total_decompressed;
        if entry.size() > remaining as u64 {
            return Err(decompressed_too_large(cap));
        }
        let read_limit = entry_read_limit(&name, entry.size())?.min(remaining as u64 + 1);
        let mut buf = Vec::with_capacity(entry_buffer_capacity(read_limit, entry.size(), remaining));
        entry
            .by_ref()
            .take(read_limit)
            .read_to_end(&mut buf)
            .map_err(|e| format!("Failed to read {}: {}", name, e))?;
        if buf.len() > remaining {
            return Err(decompressed_too_large(cap));
        }
        total_decompressed += buf.len();

        if name.ends_with(".wasm") && !name.contains('/') {
            // Accept any top-level *.wasm (e.g. app.wasm, chat_room_actor.wasm)
            wasm = Some(buf);
        } else if name == "app-config.toml" {
            // `entry_read_limit` read at most one byte past the cap: more means too large.
            if buf.len() as u64 > MAX_APP_FILE_BYTES {
                return Err(config_too_large());
            }
            config = Some(
                String::from_utf8(buf)
                    .map_err(|_| "app-config.toml is not valid UTF-8".to_string())?,
            );
        } else if name.starts_with("static/") {
            let rel = name["static/".len()..].to_string();
            if !rel.is_empty() {
                static_files.push((rel, buf));
            }
        }
    }

    Ok((wasm, config, static_files))
}

/// Refuses a zip of more than `MAX_ZIP_ENTRIES` entries.
fn check_entry_count(count: usize) -> Result<(), String> {
    if count > MAX_ZIP_ENTRIES {
        return Err(format!("Zip has {count} entries; the limit is {MAX_ZIP_ENTRIES}"));
    }
    Ok(())
}

/// The capacity to reserve for an entry buffer: the declared size plus one (the read probes for
/// end of data), bounded by the read limit and by the remaining budget plus one, so a header that
/// declares a huge size cannot force a huge up-front allocation.
fn entry_buffer_capacity(read_limit: u64, declared_size: u64, remaining: usize) -> usize {
    read_limit
        .min(declared_size.saturating_add(1))
        .min(remaining as u64 + 1) as usize
}

/// Whether the deploy path uses the zip entry `name`: a top-level `*.wasm`, the exact
/// `app-config.toml`, or anything under `static/`. Look-alikes (`./app-config.toml`,
/// `x/app-config.toml`, `APP-CONFIG.TOML`) are neither, so they are skipped without inflation and
/// cannot replace the config.
fn is_used_entry(name: &str) -> bool {
    (name.ends_with(".wasm") && !name.contains('/'))
        || name == "app-config.toml"
        || name.starts_with("static/")
}

/// The refusal of a zip whose entries inflate to more than `cap` bytes in total.
fn decompressed_too_large(cap: usize) -> String {
    format!("Zip decompressed content exceeds {} MB limit", cap / (1024 * 1024))
}

/// The most bytes to inflate from the zip entry `name`, whose header declares `declared_size`.
///
/// Design decision: the `app-config.toml` entry is held to the same 1 MiB limit as
/// `load_app_spec_file`, so one file is accepted or refused alike on every deploy path. A
/// declared size over the cap is refused before anything is inflated, and the read stops one byte
/// past the cap, so a header that understates the size cannot make the node inflate more than
/// cap + 1 bytes. Every other entry is bounded by `MAX_DECOMPRESSED_STATIC_BYTES`, which only
/// guards memory. Rejected alternative: bounding the config entry by that 200 MiB cap and
/// checking the size after inflating, which parsed (and held) up to 200 MiB of TOML.
fn entry_read_limit(name: &str, declared_size: u64) -> Result<u64, String> {
    if name != "app-config.toml" {
        return Ok(MAX_DECOMPRESSED_STATIC_BYTES as u64);
    }
    if declared_size > MAX_APP_FILE_BYTES {
        return Err(config_too_large());
    }
    Ok(MAX_APP_FILE_BYTES + 1)
}

/// The refusal of an `app-config.toml` entry over the shared cap.
fn config_too_large() -> String {
    format!("app-config.toml is larger than {MAX_APP_FILE_BYTES} bytes")
}

/// Reject a zip entry name that contains path traversal components.
fn reject_traversal(name: &str) -> Result<(), String> {
    for component in std::path::Path::new(name).components() {
        match component {
            Component::ParentDir => {
                return Err(format!("Path traversal in zip entry: '{}'", name));
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(format!("Absolute path in zip entry: '{}'", name));
            }
            _ => {}
        }
    }
    // Reject null bytes (zip slip via null-terminated string confusion)
    if name.contains('\0') {
        return Err(format!("Null byte in zip entry name: '{}'", name));
    }
    Ok(())
}

// ─── Static file persistence ──────────────────────────────────────────────────

/// `<wasm_apps_dir>/<tenant>/<application_id>/static`, built from validated names.
fn static_dir_of(tenant_id: &str, application_id: &str) -> Result<PathBuf, String> {
    let base_dir = get_wasm_apps_dir();
    plexspaces_common::app_storage_dir(std::path::Path::new(&base_dir), tenant_id, application_id)
        .map(|dir| dir.join("static"))
        .map_err(|e| format!("invalid tenant or application id: {e}"))
}

async fn persist_static_files(
    static_dir: &std::path::Path,
    files: &[(String, Vec<u8>)],
) -> Result<(), String> {
    tokio::fs::create_dir_all(static_dir)
        .await
        .map_err(|e| format!("create_dir_all {:?}: {}", static_dir, e))?;

    for (rel_path, bytes) in files {
        // Reject traversal in relative paths extracted from zip (double-check after extraction).
        reject_traversal(rel_path).map_err(|e| format!("Static file {}", e))?;

        let dest = static_dir.join(rel_path);
        if let Some(parent) = dest.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| format!("create_dir {:?}: {}", parent, e))?;
        }
        tokio::fs::write(&dest, bytes)
            .await
            .map_err(|e| format!("write {:?}: {}", dest, e))?;
    }

    tracing::debug!(
        dir = %static_dir.display(),
        file_count = files.len(),
        "Static files written to disk"
    );
    Ok(())
}

/// Unregisters the tenant's static mount of `application_id` and deletes its files. A mount
/// registered by another tenant under the same id is left alone.
async fn remove_static_files(tenant_id: &str, application_id: &str, registry: &StaticRegistry) {
    let static_dir = match static_dir_of(tenant_id, application_id) {
        Ok(dir) => dir,
        Err(e) => {
            tracing::warn!(application_id = %application_id, error = %e, "Not removing static files");
            return;
        }
    };

    {
        let mut map = registry.write().await;
        if map.get(application_id) == Some(&static_dir) {
            map.remove(application_id);
            tracing::info!(
                application_id = %application_id,
                "Static file mount unregistered"
            );
        }
    }

    // The files are removed even without a registry entry: the node may have restarted and lost
    // its in-memory registry.
    if static_dir.exists() {
        if let Err(e) = tokio::fs::remove_dir_all(&static_dir).await {
            tracing::warn!(
                application_id = %application_id,
                dir = %static_dir.display(),
                error = %e,
                "Failed to remove static directory"
            );
        }
    }
}

fn get_wasm_apps_dir() -> String {
    use plexspaces_common::config_manager::{get_default_base_dir, get_env, ENV_WASM_APPS_DIR};
    get_env(ENV_WASM_APPS_DIR)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("{}/apps", get_default_base_dir()))
}

// ─── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn upload() -> DeployUpload {
        DeployUpload {
            application_id: "chat".to_string(),
            name: "chat".to_string(),
            version: "1.0.0".to_string(),
            behavior_kind: None,
            zip_bytes: Vec::new(),
        }
    }

    fn claims(is_admin: bool) -> JwtClaims {
        JwtClaims {
            sub: "user-1".to_string(),
            exp: 0,
            iat: 0,
            iss: "test".to_string(),
            aud: vec![],
            tenant_id: "tenant-a".to_string(),
            roles: vec![],
            groups: vec![],
            is_admin,
            ..Default::default()
        }
    }

    const ROUTES: [&policy_gate::GatedRoute; 2] = [&policy_gate::DEPLOY, &policy_gate::UNDEPLOY];

    #[test]
    fn the_deploy_routes_need_the_class_of_their_grpc_policy_row() {
        use crate::grpc_auth::{policy_for, UserAccess};

        for route in ROUTES {
            let method = route.grpc_method;
            assert_eq!(policy_for(method).map(|p| p.user), Some(UserAccess::TenantAdmin), "{method}");
        }
    }

    #[test]
    fn a_non_admin_member_may_neither_deploy_nor_undeploy() {
        for route in ROUTES {
            let (status, _) =
                tenant_of_authorized_caller(false, true, Some(claims(false)), route).unwrap_err();
            assert_eq!(status, StatusCode::FORBIDDEN, "{}", route.path);
        }
    }

    #[test]
    fn an_admin_passes_the_gate_with_its_own_tenant() {
        for route in ROUTES {
            let tenant = tenant_of_authorized_caller(false, true, Some(claims(true)), route).unwrap();
            assert_eq!(tenant, "tenant-a", "{}", route.path);
        }
    }

    #[test]
    fn an_unauthenticated_caller_is_unauthorized_and_a_missing_key_is_unavailable() {
        let (status, _) = tenant_of_authorized_caller(false, true, None, &policy_gate::DEPLOY).unwrap_err();
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, _) =
            tenant_of_authorized_caller(false, false, Some(claims(true)), &policy_gate::DEPLOY).unwrap_err();
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    }

    #[test]
    fn disabled_auth_is_unscoped() {
        let tenant = tenant_of_authorized_caller(true, false, None, &policy_gate::DEPLOY).unwrap();
        assert_eq!(tenant, "");
    }

    /// The deploy routes over a locator that provisions nothing (the gate runs first), behind
    /// the HTTP auth middleware when `with_layer`.
    fn deploy_stack(key: &Arc<plexspaces_grpc_middleware::JwtKeyPair>, with_layer: bool) -> Router {
        use crate::http_gateway::test_support::{behind_auth, gateway_state};

        struct NoConnectivity;
        #[async_trait::async_trait]
        impl NodeConnectivity for NoConnectivity {
            async fn connect_to_nodes(
                &self,
                _: Vec<String>,
                _: Option<u64>,
            ) -> Result<plexspaces_actor::ConnectNodesResult, String> {
                Err("not connected in this test".to_string())
            }
        }

        let router = deploy_router(
            Arc::new(plexspaces_actor::TestServiceLocatorStub::new()),
            Arc::new(NoConnectivity),
            false,
            Some(key.clone()),
            None,
            Arc::new(tokio::sync::RwLock::new(std::collections::HashMap::new())),
        );
        if with_layer {
            behind_auth(router, gateway_state(Some(key.clone()), Ok(false)))
        } else {
            router
        }
    }

    const MULTIPART: &str = "multipart/form-data; boundary=x";

    /// Statuses of a deploy and an undeploy request carrying `authorization`.
    async fn deploy_statuses(router: &Router, authorization: Option<&str>) -> Vec<StatusCode> {
        use crate::http_gateway::test_support::{request, status_of};
        let deploy = request("POST", policy_gate::DEPLOY.path, authorization, Some(MULTIPART));
        let undeploy = request("DELETE", "/api/v1/applications/chat", authorization, None);
        vec![
            status_of(router.clone(), deploy).await,
            status_of(router.clone(), undeploy).await,
        ]
    }

    #[tokio::test]
    async fn behind_the_middleware_a_member_cannot_deploy_or_undeploy_and_no_token_is_unauthorized() {
        use crate::http_gateway::test_support::{bearer, test_key};
        let key = test_key();
        let router = deploy_stack(&key, true);

        assert_eq!(deploy_statuses(&router, None).await, vec![StatusCode::UNAUTHORIZED; 2]);
        let member = bearer(&key, false);
        assert_eq!(deploy_statuses(&router, Some(&member)).await, vec![StatusCode::FORBIDDEN; 2]);
    }

    #[tokio::test]
    async fn behind_the_middleware_an_admin_passes_the_gate() {
        use crate::http_gateway::test_support::{bearer, test_key};
        let key = test_key();
        let router = deploy_stack(&key, true);
        let admin = bearer(&key, true);

        // The empty upload then fails as a client error; what matters is that it got past 401/403.
        // Undeploy is not sent: past the gate it removes files under the applications directory.
        let deploy = crate::http_gateway::test_support::request(
            "POST",
            policy_gate::DEPLOY.path,
            Some(&admin),
            Some(MULTIPART),
        );
        let status = crate::http_gateway::test_support::status_of(router, deploy).await;
        assert!(status != StatusCode::UNAUTHORIZED && status != StatusCode::FORBIDDEN, "{status}");
    }

    /// A router built without the middleware layer fails closed: the handlers see no verified
    /// claims, so even a request with a valid admin token is 401.
    #[tokio::test]
    async fn without_the_layer_the_deploy_routes_fail_closed() {
        use crate::http_gateway::test_support::{bearer, test_key};
        let key = test_key();
        let router = deploy_stack(&key, false);
        let admin = bearer(&key, true);

        assert_eq!(deploy_statuses(&router, Some(&admin)).await, vec![StatusCode::UNAUTHORIZED; 2]);
    }

    #[test]
    fn a_malformed_app_config_is_a_client_error_not_a_silent_default() {
        for bad in [
            "version = ",
            "[[required_service_links]]\nlink_name = \"\"",
            "required_service_links = \"weather-api\"",
            "max_restart = 3",
            "tenant_id = \"acme\"",
            "[supervisor]\nstrategy = \"sometimes\"",
        ] {
            let (status, message) = application_spec(Some(bad), &upload()).unwrap_err();
            assert_eq!(status, StatusCode::BAD_REQUEST, "{bad:?}");
            assert!(message.contains("app-config.toml"), "{message}");
        }
    }

    #[test]
    fn the_route_and_the_file_loader_yield_the_same_spec_for_one_file() {
        let text = "version = \"2.1.0\"\ndescription = \"d\"\nseed_nodes = [\"a:1\"]\n\
                    [env]\nK = \"v\"\n[supervisor]\nstrategy = \"one_for_all\"\n\
                    [[supervisor.children]]\nname = \"w\"\nactor_type = \"t\"\n";
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("app-config.toml");
        std::fs::write(&path, text).unwrap();

        let from_file = crate::wasm_apps_loader::load_app_spec_file(&path, "chat").unwrap();
        let from_route = application_spec(Some(text), &upload()).unwrap();

        assert_eq!(from_route, from_file);
    }

    #[test]
    fn a_valid_or_absent_app_config_yields_a_spec() {
        let parsed = application_spec(
            Some("[[required_service_links]]\nlink_name = \"weather-api\""),
            &upload(),
        )
        .unwrap();
        assert_eq!(parsed.required_service_links.len(), 1);
        assert!(application_spec(None, &upload()).unwrap().supervisor.is_some());
    }

    #[test]
    fn static_files_live_under_the_tenants_application_directory() {
        let acme = static_dir_of("acme", "chat").unwrap();
        let globex = static_dir_of("globex", "chat").unwrap();
        assert_ne!(acme, globex);
        assert!(acme.ends_with("acme/chat/static"));
        assert!(static_dir_of("acme", "../chat").is_err());
        assert!(static_dir_of("..", "chat").is_err());
    }

    #[test]
    fn test_reject_traversal_in_zip() {
        assert!(reject_traversal("static/index.html").is_ok());
        assert!(reject_traversal("app.wasm").is_ok());
        assert!(reject_traversal("static/js/app.js").is_ok());

        assert!(reject_traversal("../etc/passwd").is_err());
        assert!(reject_traversal("static/../../etc").is_err());
        assert!(reject_traversal("/absolute/path").is_err());
        assert!(reject_traversal("null\0byte").is_err());
    }

    #[test]
    fn test_extract_app_zip_valid() {
        use std::io::Write;
        let buf = Vec::new();
        let cursor = std::io::Cursor::new(buf);
        let mut zip = zip::ZipWriter::new(cursor);
        let opts = zip::write::FileOptions::<()>::default()
            .compression_method(zip::CompressionMethod::Stored);

        zip.start_file("app.wasm", opts).unwrap();
        zip.write_all(b"\0asm\x01\0\0\0").unwrap();
        zip.start_file("app-config.toml", opts).unwrap();
        zip.write_all(b"name = \"test\"\nversion = \"1.0.0\"\n")
            .unwrap();
        zip.start_file("static/index.html", opts).unwrap();
        zip.write_all(b"<html></html>").unwrap();

        let zip_bytes = zip.finish().unwrap().into_inner();
        let (wasm, config, statics) = extract_app_zip(&zip_bytes).unwrap();

        assert!(wasm.is_some());
        assert_eq!(&wasm.unwrap()[..4], b"\0asm");
        assert!(config.is_some());
        assert_eq!(statics.len(), 1);
        assert_eq!(statics[0].0, "index.html");
    }

    /// A deflated zip with a module and an `app-config.toml` of `config_len` comment bytes.
    fn zip_with_config(config_len: usize) -> Vec<u8> {
        use std::io::Write;
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        let opts = zip::write::FileOptions::<()>::default()
            .compression_method(zip::CompressionMethod::Deflated);
        zip.start_file("app.wasm", opts).unwrap();
        zip.write_all(b"\0asm\x01\0\0\0").unwrap();
        zip.start_file("app-config.toml", opts).unwrap();
        zip.write_all(&vec![b'#'; config_len]).unwrap();
        zip.finish().unwrap().into_inner()
    }

    /// Rewrites the uncompressed size the central directory declares for `entry_name`, which
    /// the zip writer cannot produce: a header that understates what the entry inflates to.
    fn declare_size(mut zip: Vec<u8>, entry_name: &str, size: u32) -> Vec<u8> {
        const CENTRAL_HEADER: [u8; 4] = [0x50, 0x4b, 0x01, 0x02];
        const NAME_OFFSET: usize = 46;
        const UNCOMPRESSED_SIZE_OFFSET: usize = 24;
        let header = (0..zip.len() - NAME_OFFSET)
            .find(|&at| {
                zip[at..at + 4] == CENTRAL_HEADER
                    && zip[at + NAME_OFFSET..].starts_with(entry_name.as_bytes())
            })
            .expect("central directory header of the entry");
        zip[header + UNCOMPRESSED_SIZE_OFFSET..header + UNCOMPRESSED_SIZE_OFFSET + 4]
            .copy_from_slice(&size.to_le_bytes());
        zip
    }

    #[test]
    fn the_config_entry_is_read_one_byte_past_the_cap_and_refused_by_declared_size_first() {
        let name = "app-config.toml";
        assert_eq!(entry_read_limit(name, 0), Ok(MAX_APP_FILE_BYTES + 1));
        assert_eq!(entry_read_limit(name, MAX_APP_FILE_BYTES), Ok(MAX_APP_FILE_BYTES + 1));
        assert_eq!(
            entry_read_limit(name, MAX_APP_FILE_BYTES + 1),
            Err("app-config.toml is larger than 1048576 bytes".to_string())
        );
        assert_eq!(
            entry_read_limit("static/big.bin", u64::MAX),
            Ok(MAX_DECOMPRESSED_STATIC_BYTES as u64)
        );
    }

    #[test]
    fn a_config_entry_whose_header_understates_its_size_is_cut_off_at_the_cap() {
        // The header says 10 bytes; the entry inflates to cap + 2. Without the bounded read this
        // would inflate everything; with it the node reads cap + 1 bytes and refuses.
        let lying = declare_size(zip_with_config(MAX_APP_FILE_BYTES as usize + 2), "app-config.toml", 10);
        assert_eq!(
            extract_app_zip(&lying).unwrap_err(),
            "app-config.toml is larger than 1048576 bytes"
        );
        let honest = declare_size(zip_with_config(100), "app-config.toml", 100);
        assert_eq!(extract_app_zip(&honest).unwrap().1.map(|c| c.len()), Some(100));
    }

    #[test]
    fn test_extract_app_zip_limits_the_config_text_to_the_shared_cap() {
        let build = zip_with_config;

        let at_cap = extract_app_zip(&build(MAX_APP_FILE_BYTES as usize)).unwrap();
        assert_eq!(at_cap.1.map(|c| c.len() as u64), Some(MAX_APP_FILE_BYTES));

        let error = extract_app_zip(&build(MAX_APP_FILE_BYTES as usize + 1)).unwrap_err();
        assert_eq!(error, "app-config.toml is larger than 1048576 bytes");
        // The route reports it as a 400 with the zip prefix.
        let (status, message) = unpack_app_zip(&build(MAX_APP_FILE_BYTES as usize + 1)).unwrap_err();
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(message.contains("app-config.toml is larger than"), "{message}");
    }

    #[test]
    fn test_extract_app_zip_rejects_traversal() {
        use std::io::Write;
        let buf = Vec::new();
        let cursor = std::io::Cursor::new(buf);
        let mut zip = zip::ZipWriter::new(cursor);
        let opts = zip::write::FileOptions::<()>::default()
            .compression_method(zip::CompressionMethod::Stored);

        zip.start_file("app.wasm", opts).unwrap();
        zip.write_all(b"\0asm\x01\0\0\0").unwrap();
        // zip crate won't allow literal ".." in names, so use a surrogate path
        // that would bypass a naive string check but not a component check.
        // Test the static/ prefix stripping path with a safe name.
        zip.start_file("static/safe.html", opts).unwrap();
        zip.write_all(b"<html></html>").unwrap();

        let zip_bytes = zip.finish().unwrap().into_inner();
        let (wasm, _config, statics) = extract_app_zip(&zip_bytes).unwrap();
        assert!(wasm.is_some());
        assert_eq!(statics[0].0, "safe.html");
    }

    /// A deflated zip of `(name, content)` entries.
    fn zip_of(entries: &[(&str, &[u8])]) -> Vec<u8> {
        use std::io::Write;
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        let opts = zip::write::FileOptions::<()>::default()
            .compression_method(zip::CompressionMethod::Deflated);
        for (name, content) in entries {
            zip.start_file(*name, opts).unwrap();
            zip.write_all(content).unwrap();
        }
        zip.finish().unwrap().into_inner()
    }

    /// Replaces `from` by the equally long `to` everywhere in `zip` (local and central headers),
    /// to build entry names the zip writer refuses to write.
    fn rename_entry(mut zip: Vec<u8>, from: &str, to: &str) -> Vec<u8> {
        assert_eq!(from.len(), to.len());
        for at in 0..zip.len() - from.len() {
            if zip[at..].starts_with(from.as_bytes()) {
                zip[at..at + from.len()].copy_from_slice(to.as_bytes());
            }
        }
        zip
    }

    const TOO_LARGE: &str = "Zip decompressed content exceeds 0 MB limit";

    #[test]
    fn a_static_entry_whose_header_understates_its_size_is_cut_off_at_the_remaining_budget() {
        let lying = declare_size(zip_of(&[("static/a.bin", &[7u8; 5000])]), "static/a.bin", 10);
        assert_eq!(extract_app_zip_with_cap(&lying, 1000).unwrap_err(), TOO_LARGE);
        // The same zip is fine under a cap that fits what it really holds.
        let statics = extract_app_zip_with_cap(&lying, 5000).unwrap().2;
        assert_eq!(statics[0].1.len(), 5000);
    }

    #[test]
    fn a_wasm_entry_whose_header_understates_its_size_is_cut_off_at_the_remaining_budget() {
        let lying = declare_size(zip_of(&[("app.wasm", &[7u8; 5000])]), "app.wasm", 10);
        assert_eq!(extract_app_zip_with_cap(&lying, 1000).unwrap_err(), TOO_LARGE);
    }

    #[test]
    fn a_lying_static_entry_inflating_to_exactly_the_remaining_budget_passes() {
        let lying = declare_size(zip_of(&[("static/a.bin", &[7u8; 1000])]), "static/a.bin", 10);
        let statics = extract_app_zip_with_cap(&lying, 1000).unwrap().2;
        assert_eq!(statics[0].1.len(), 1000);
    }

    #[test]
    fn a_lying_static_entry_inflating_one_byte_past_the_remaining_budget_is_refused() {
        let lying = declare_size(zip_of(&[("static/a.bin", &[7u8; 1001])]), "static/a.bin", 10);
        assert_eq!(extract_app_zip_with_cap(&lying, 1000).unwrap_err(), TOO_LARGE);
    }

    #[test]
    fn the_entry_buffer_capacity_never_exceeds_the_remaining_budget_plus_one() {
        // (read_limit, declared, remaining, expected)
        let table: [(u64, u64, usize, usize); 6] = [
            (101, 100, 100, 101),            // honest header: one exact allocation
            (101, 0, 100, 1),                // understated header: grows from the declared size
            (101, 4 << 30, 100, 101),        // 4 GiB header: clamped to remaining + 1
            (50, 100, 100, 50),              // the read limit bounds it too
            (u64::MAX, u64::MAX, 7, 8),      // saturating declared size
            (1_048_577, 10, 1 << 30, 11),    // config entry: declared + 1
        ];
        for (read_limit, declared, remaining, expected) in table {
            assert_eq!(entry_buffer_capacity(read_limit, declared, remaining), expected);
        }
    }

    #[test]
    fn the_budget_is_shared_across_entries() {
        // Each lying entry fits alone; together they pass the cap.
        let zip = zip_of(&[("app.wasm", &[7u8; 600]), ("static/a.bin", &[7u8; 600])]);
        let lying = declare_size(declare_size(zip, "app.wasm", 1), "static/a.bin", 1);
        assert_eq!(extract_app_zip_with_cap(&lying, 1000).unwrap_err(), TOO_LARGE);
    }

    #[test]
    fn honest_entries_totalling_the_cap_pass_and_one_byte_more_fails() {
        let at_cap = zip_of(&[("app.wasm", &[1u8; 8]), ("static/a.bin", &[2u8; 12])]);
        let (wasm, _, statics) = extract_app_zip_with_cap(&at_cap, 20).unwrap();
        assert_eq!(wasm.map(|w| w.len()), Some(8));
        assert_eq!(statics[0].1.len(), 12);

        let over = zip_of(&[("app.wasm", &[1u8; 8]), ("static/a.bin", &[2u8; 13])]);
        assert_eq!(extract_app_zip_with_cap(&over, 20).unwrap_err(), TOO_LARGE);
    }

    #[test]
    fn look_alike_entries_are_skipped_without_inflation_and_never_replace_the_config() {
        // Each decoy holds more than the whole cap, so inflating or charging any of them would
        // refuse the zip; the config and module that are used still come through intact.
        let big = [b'#'; 5000];
        let zip = zip_of(&[
            ("./app-config.toml", &big),
            ("x/app-config.toml", &big),
            ("APP-CONFIG.TOML", &big),
            ("x/app.wasm", &big),
            ("app-config.toml", b"name = \"real\"\n"),
            ("app.wasm", b"\0asm"),
        ]);
        let (wasm, config, statics) = extract_app_zip_with_cap(&zip, 100).unwrap();
        assert_eq!(config.as_deref(), Some("name = \"real\"\n"));
        assert_eq!(wasm.as_deref(), Some(&b"\0asm"[..]));
        assert!(statics.is_empty());
    }

    #[test]
    fn traversal_names_are_rejected_whether_or_not_the_entry_is_used() {
        let used = rename_entry(zip_of(&[("static/aa/x", b"x")]), "static/aa/x", "static/../x");
        assert_eq!(
            extract_app_zip(&used).unwrap_err(),
            "Path traversal in zip entry: 'static/../x'"
        );
        let skipped = rename_entry(zip_of(&[("zz/app-config.toml", b"x")]), "zz/", "../");
        assert_eq!(
            extract_app_zip(&skipped).unwrap_err(),
            "Path traversal in zip entry: '../app-config.toml'"
        );
        let absolute = rename_entry(zip_of(&[("xdecoy.txt", b"x")]), "xdecoy.txt", "/decoy.txt");
        assert_eq!(
            extract_app_zip(&absolute).unwrap_err(),
            "Absolute path in zip entry: '/decoy.txt'"
        );
    }

    /// A zip of `count` empty entries outside the used paths.
    fn zip_of_empty_entries(count: usize) -> Vec<u8> {
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        let opts = zip::write::FileOptions::<()>::default()
            .compression_method(zip::CompressionMethod::Stored);
        for i in 0..count {
            zip.start_file(format!("e{i}"), opts).unwrap();
        }
        zip.finish().unwrap().into_inner()
    }

    #[test]
    fn the_production_limits_are_the_approved_values() {
        assert_eq!(MAX_ZIP_ENTRIES, 10_000);
        assert_eq!(MAX_DECOMPRESSED_STATIC_BYTES, 200 * 1024 * 1024);
        assert_eq!(MAX_DECOMPRESSED_STATIC_BYTES, MAX_APP_BODY_SIZE);
        assert_eq!(MAX_CONCURRENT_DEPLOY_UNPACKS, 4);
        assert_eq!(decompressed_too_large(MAX_DECOMPRESSED_STATIC_BYTES), "Zip decompressed content exceeds 200 MB limit");
    }

    #[test]
    fn a_zip_with_exactly_the_entry_limit_passes_and_one_more_is_refused() {
        let at_limit = extract_app_zip(&zip_of_empty_entries(MAX_ZIP_ENTRIES)).unwrap();
        assert!(at_limit.0.is_none() && at_limit.2.is_empty());

        let over = zip_of_empty_entries(MAX_ZIP_ENTRIES + 1);
        assert_eq!(
            extract_app_zip(&over).unwrap_err(),
            "Zip has 10001 entries; the limit is 10000"
        );
        let (status, message) = unpack_app_zip(&over).unwrap_err();
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(message.contains("the limit is 10000"), "{message}");
    }

    fn slots() -> Arc<Semaphore> {
        Arc::new(Semaphore::new(MAX_CONCURRENT_DEPLOY_UNPACKS))
    }

    #[tokio::test]
    async fn a_full_limiter_answers_503_with_retry_after_and_works_again_after_release() {
        let limiter = slots();
        let held = limiter
            .clone()
            .try_acquire_many_owned(MAX_CONCURRENT_DEPLOY_UNPACKS as u32)
            .unwrap();

        let busy = take_slot(&limiter).unwrap_err();
        let response = busy.into_response();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(response.headers().get(RETRY_AFTER).unwrap(), DEPLOY_RETRY_AFTER_SECONDS);

        drop(held);
        assert!(take_slot(&limiter).is_ok());
    }

    /// The phase stands for everything after the unpack (registration, the deploy call): the
    /// slot stays taken while it is pending and is freed when it returns, on success or error.
    #[tokio::test]
    async fn a_slot_stays_taken_until_the_phase_after_the_unpack_ends() {
        for outcome in [Ok(()), Err(())] {
            let limiter = slots();
            let slot = take_slot(&limiter).unwrap();
            let (started_tx, started_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
            let phase = async move {
                started_tx.send(()).unwrap();
                release_rx.await.unwrap();
                outcome
            };
            let task = tokio::spawn(hold_slot_while(slot, phase));

            started_rx.await.unwrap();
            assert_eq!(limiter.available_permits(), MAX_CONCURRENT_DEPLOY_UNPACKS - 1);
            release_tx.send(()).unwrap();
            assert_eq!(task.await.unwrap(), outcome);
            assert_eq!(limiter.available_permits(), MAX_CONCURRENT_DEPLOY_UNPACKS);
        }
    }

    #[tokio::test]
    async fn a_slot_is_freed_when_the_phase_panics() {
        let limiter = slots();
        let slot = take_slot(&limiter).unwrap();
        let task = tokio::spawn(hold_slot_while(slot, async { panic!("phase failed") }));
        assert!(task.await.unwrap_err().is_panic());
        assert_eq!(limiter.available_permits(), MAX_CONCURRENT_DEPLOY_UNPACKS);
    }

    #[tokio::test]
    async fn a_panic_in_the_unpack_is_a_neutral_500() {
        let failure = run_blocking::<()>(|| panic!("secret upload bytes"))
            .await
            .unwrap_err();
        match failure {
            DeployFailure::Plain(status, message) => {
                assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
                assert_eq!(message, "Deploy unpack failed");
            }
            DeployFailure::Busy => panic!("expected a plain failure"),
        }
    }

    #[tokio::test]
    async fn unpack_blocking_unpacks_a_valid_zip_and_maps_a_bad_one_to_400() {
        let valid = zip_of(&[("app.wasm", b"\0asm\x01\0\0\0")]);
        let (wasm, config, statics) = unpack_blocking(valid).await.unwrap();
        assert_eq!(&wasm[..4], b"\0asm");
        assert!(config.is_none() && statics.is_empty());

        match unpack_blocking(b"not a zip".to_vec()).await.unwrap_err() {
            DeployFailure::Plain(status, message) => {
                assert_eq!(status, StatusCode::BAD_REQUEST);
                assert!(message.starts_with("Invalid app zip"), "{message}");
            }
            DeployFailure::Busy => panic!("expected a plain failure"),
        }
    }

    /// A deploy past the gate still reaches the handler, which then finds the empty upload
    /// invalid: exactly 400, not the 500 of a missing limiter or the 503 of a full one.
    #[tokio::test]
    async fn a_deploy_through_the_router_reaches_the_handler() {
        use crate::http_gateway::test_support::{bearer, request, status_of, test_key};
        let key = test_key();
        let router = deploy_stack(&key, true);
        let admin = bearer(&key, true);

        let deploy = request("POST", policy_gate::DEPLOY.path, Some(&admin), Some(MULTIPART));
        assert_eq!(status_of(router, deploy).await, StatusCode::BAD_REQUEST);
    }
}
