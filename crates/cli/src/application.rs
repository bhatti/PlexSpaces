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

//! Application deployment commands (like AWS Lambda)
//!
//! `deploy` (module, supervisor tree and config in one call), `undeploy` (graceful) and `list`.

use anyhow::{Context, Result};
use plexspaces_proto::application::v1::{
    application_deploy_service_client::ApplicationDeployServiceClient,
    application_service_client::ApplicationServiceClient, ApplicationInfo, ApplicationMetrics,
    ApplicationSpec, DeployApplicationRequest, DeployApplicationResponse, ListApplicationsRequest,
    ListApplicationsResponse, UndeployApplicationRequest,
};
use plexspaces_proto::prost_types;
use plexspaces_proto::wasm::v1::WasmModule;
use prost::Message as _;
use reqwest::multipart;
use std::fs;
use ulid::Ulid;

/// Deploy an application (like AWS Lambda deploy)
///
/// Handles:
/// 1. Parse the application config locally (strict `load_app_spec_file`; no config means the
///    server's default spec)
/// 2. Read the WASM module (if WASM application)
/// 3. Send everything in one gRPC call, or over the HTTP zip route when it does not fit
///
/// `version` is the `--version` flag; see [`resolve_version`] for how it meets the file's.
pub async fn deploy(
    node_addr: &str,
    app_id: &str,
    version: Option<&str>,
    wasm_file: Option<&str>,
    config_file: Option<&str>,
) -> Result<()> {
    if wasm_file.is_none() && config_file.is_none() {
        anyhow::bail!("Either wasm_file or config_file must be provided");
    }
    // Order: parse the config, read the module, choose the route, only then connect. A bad
    // config file or an unreadable module fails before any network I/O.
    let spec = build_app_spec(app_id, version, config_file)?;
    let version = spec.version.clone();

    // OBSERVABILITY: Log deployment attempt
    tracing::info!(
        application_id = %app_id,
        version = %version,
        node_addr = %node_addr,
        has_wasm_file = wasm_file.is_some(),
        has_config_file = config_file.is_some(),
        "Deploying application via CLI"
    );
    println!("📦 Deploying application: {}", app_id);

    let wasm_bytes = wasm_file.map(read_wasm_checked).transpose()?;
    let request = build_deploy_request(app_id, spec, wasm_bytes);
    let encoded_len = request.encoded_len();
    if let Some(wasm_path) = wasm_file {
        if choose_route(encoded_len) == DeployRoute::Http {
            println!("⚠️  Deploy request ({:.2}MB) exceeds gRPC limit (5MB), using HTTP multipart upload",
                encoded_len as f64 / (1024.0 * 1024.0));
            // The HTTP route re-reads the module; release the request's copy first.
            drop(request);
            return deploy_via_http_multipart(node_addr, app_id, &version, wasm_path, config_file)
                .await;
        }
    }

    let mut client = connect_deploy_client(node_addr).await?;
    let response = client
        .deploy_application(tonic::Request::new(request))
        .await
        .context("Failed to deploy application")?
        .into_inner();
    print_deploy_result(&response)
}

/// Prints the outcome of a gRPC deploy, or fails with the node's error.
fn print_deploy_result(response: &DeployApplicationResponse) -> Result<()> {
    if !response.success {
        anyhow::bail!(
            "Deployment failed: {}",
            response
                .error
                .as_deref()
                .unwrap_or("the node gave no reason")
        );
    }

    println!("✅ Application deployed: {}", response.application_id);
    println!("   Status: {}", response.status().as_str_name());

    Ok(())
}

/// Version of an application whose flag and config file name none.
pub(crate) const DEFAULT_APP_VERSION: &str = "1.0.0";

/// Largest gRPC message in either direction; the node's server uses the same limit.
///
/// Design decision: one constant for deploy, undeploy, list and the Firecracker deploy, so no
/// command silently runs on tonic's 4 MiB default. Modules that do not fit travel over the HTTP
/// zip route instead ([`choose_route`]).
pub(crate) const GRPC_MAX_MESSAGE_BYTES: usize = 5 * 1024 * 1024;

/// The client every application command uses.
pub(crate) type AppClient = ApplicationServiceClient<
    tonic::service::interceptor::InterceptedService<
        tonic::transport::Channel,
        crate::node_channel::BearerToken,
    >,
>;

/// The client of the deploy command, which the node serves on its own service.
pub(crate) type DeployClient = ApplicationDeployServiceClient<
    tonic::service::interceptor::InterceptedService<
        tonic::transport::Channel,
        crate::node_channel::BearerToken,
    >,
>;

/// Connects to the node and returns an application client with the 5 MiB message limits.
pub(crate) async fn connect_app_client(node_addr: &str) -> Result<AppClient> {
    let channel = crate::node_channel::connect(node_addr).await?;
    Ok(ApplicationServiceClient::new(channel)
        .max_decoding_message_size(GRPC_MAX_MESSAGE_BYTES)
        .max_encoding_message_size(GRPC_MAX_MESSAGE_BYTES))
}

/// Connects to the node and returns a deploy client with the 5 MiB message limits.
pub(crate) async fn connect_deploy_client(node_addr: &str) -> Result<DeployClient> {
    let channel = crate::node_channel::connect(node_addr).await?;
    Ok(ApplicationDeployServiceClient::new(channel)
        .max_decoding_message_size(GRPC_MAX_MESSAGE_BYTES)
        .max_encoding_message_size(GRPC_MAX_MESSAGE_BYTES))
}

/// The spec the server itself builds for a deploy without a config: the single shared builder
/// of the CLI's default spec, so the CLI never carries a second copy of it.
///
/// Design decision: reuse `create_default_application_spec` of the services crate. Rejected
/// alternative: a minimal literal in each command, which had no supervisor tree and drifted from
/// what the HTTP route deploys.
pub(crate) fn default_app_spec(name: &str, version: &str) -> ApplicationSpec {
    plexspaces_services::create_default_application_spec(name, version, None)
}

/// The version of a deploy: the file's and the flag's must not disagree; either alone is used,
/// and with neither it is `1.0.0`.
fn resolve_version(flag: Option<&str>, file: &str) -> Result<String> {
    match (flag, file.is_empty()) {
        (Some(flag), false) if flag != file => anyhow::bail!(
            "--version {flag} conflicts with version {file} in the config file; \
            give one of them or make them equal"
        ),
        (_, false) => Ok(file.to_string()),
        (Some(flag), true) => Ok(flag.to_string()),
        (None, true) => Ok(DEFAULT_APP_VERSION.to_string()),
    }
}

/// The spec to deploy.
///
/// With a config file, the file is parsed locally by the node crate's strict
/// `load_app_spec_file` (the one parser behind every deploy path) before anything else happens;
/// the spec's `tenant_id` stays empty because the node takes the tenant from the token. Without
/// one, the default spec the server would build.
fn build_app_spec(
    app_id: &str,
    version_flag: Option<&str>,
    config_file: Option<&str>,
) -> Result<ApplicationSpec> {
    let Some(config_path) = config_file else {
        return Ok(default_app_spec(
            app_id,
            version_flag.unwrap_or(DEFAULT_APP_VERSION),
        ));
    };
    let mut spec = plexspaces_node::wasm_apps_loader::load_app_spec_file(
        std::path::Path::new(config_path),
        app_id,
    )
    .with_context(|| format!("Invalid config file {config_path}"))?;
    spec.version = resolve_version(version_flag, &spec.version)?;
    Ok(spec)
}

/// The deploy request: the module (named and versioned like the application) and the spec.
pub(crate) fn build_deploy_request(
    app_id: &str,
    spec: ApplicationSpec,
    wasm_bytes: Option<Vec<u8>>,
) -> DeployApplicationRequest {
    DeployApplicationRequest {
        request_id: Ulid::new().to_string(),
        application_id: app_id.to_string(),
        version: spec.version.clone(),
        wasm_module: wasm_bytes.map(|module_bytes| WasmModule {
            name: spec.name.clone(),
            version: spec.version.clone(),
            module_bytes,
            module_hash: String::new(), // Will be computed by server
            ..Default::default()
        }),
        config: Some(spec),
        initial_state: vec![],
    }
}

/// How a deploy reaches the node.
#[derive(Debug, PartialEq, Eq)]
enum DeployRoute {
    /// One gRPC `DeployApplication` call.
    Grpc,
    /// The HTTP zip route, which takes modules up to 100 MB.
    Http,
}

/// Bytes the gRPC framing adds to a message: a 1-byte compression flag and a 4-byte length.
///
/// Counted against [`GRPC_MAX_MESSAGE_BYTES`] so the route never depends on whether the
/// transport applies its limit to the message alone or to the frame.
const GRPC_FRAME_HEADER_BYTES: usize = 5;

/// gRPC when the encoded `DeployApplicationRequest` (module, spec and ids) plus its frame header
/// fits one message, else HTTP.
///
/// Design decision: decide on the exact `prost` encoded length of the request that would be
/// sent, built before the choice. Rejected alternative: a bound computed from the config file
/// size (2 x file + 4 KiB), which is wrong in both directions: the spec expands when the server
/// defaults are added or numbers in `args` become strings (`1e308` is 309 characters), and a
/// bound loose enough to cover that sends small deploys over HTTP needlessly.
fn choose_route(encoded_len: usize) -> DeployRoute {
    if encoded_len.saturating_add(GRPC_FRAME_HEADER_BYTES) <= GRPC_MAX_MESSAGE_BYTES {
        DeployRoute::Grpc
    } else {
        DeployRoute::Http
    }
}

/// Reads the module, refusing one over the HTTP route's 100 MB limit.
fn read_wasm_checked(wasm_path: &str) -> Result<Vec<u8>> {
    let wasm_bytes =
        fs::read(wasm_path).with_context(|| format!("Failed to read WASM file: {}", wasm_path))?;
    if wasm_bytes.len() > HTTP_MAX_SIZE {
        anyhow::bail!(
            "WASM file size {} bytes exceeds maximum {} bytes. \
            Please optimize the file with wasm-opt or split into smaller modules.",
            wasm_bytes.len(),
            HTTP_MAX_SIZE
        );
    }
    Ok(wasm_bytes)
}

/// Largest WASM module the CLI uploads over HTTP.
const HTTP_MAX_SIZE: usize = 100 * 1024 * 1024; // 100MB

/// Largest app zip the node accepts (`MAX_APP_BODY_SIZE` of the node's deploy route).
const MAX_APP_ZIP_BYTES: usize = 200 * 1024 * 1024;

/// The multipart field that carries the app zip; the node reads this field only.
const APP_FILE_FIELD: &str = "app_file";

/// Names inside the app zip; the node reads a top-level `*.wasm`, `app-config.toml` and
/// `static/`.
const ZIP_WASM_NAME: &str = "app.wasm";
const ZIP_CONFIG_NAME: &str = "app-config.toml";

/// Builds the zip the node's deploy route expects: the module at the top level and, when
/// given, the application's `app-config.toml`. The configuration travels inside the zip; the
/// node ignores any other form field for it.
fn build_app_zip(wasm_bytes: &[u8], config: Option<&str>) -> Result<Vec<u8>> {
    use std::io::Write;

    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    writer
        .start_file(ZIP_WASM_NAME, options)
        .context("Failed to start the app zip")?;
    writer
        .write_all(wasm_bytes)
        .context("Failed to write the WASM module to the app zip")?;
    if let Some(config) = config {
        writer
            .start_file(ZIP_CONFIG_NAME, options)
            .context("Failed to add the configuration to the app zip")?;
        writer
            .write_all(config.as_bytes())
            .context("Failed to write the configuration to the app zip")?;
    }
    let zip = writer
        .finish()
        .context("Failed to finish the app zip")?
        .into_inner();
    if zip.len() > MAX_APP_ZIP_BYTES {
        anyhow::bail!(
            "app zip is {} bytes, over the node's {} byte limit. \
            Please optimize the file with wasm-opt or split into smaller modules.",
            zip.len(),
            MAX_APP_ZIP_BYTES
        );
    }
    Ok(zip)
}

/// Deploys over the HTTP zip route, for modules that do not fit one gRPC message.
///
/// Sends the same request the node's deploy route reads: a single `app_file` zip plus the
/// `application_id` and `version` fields, authenticated with `PLEXSPACES_TOKEN` and
/// over TLS (`PLEXSPACES_TLS_CA`) like the gRPC calls.
async fn deploy_via_http_multipart(
    node_addr: &str,
    app_id: &str,
    version: &str,
    wasm_path: &str,
    config_file: Option<&str>,
) -> Result<()> {
    let http = crate::node_channel::http_client(node_addr)?;
    upload_app(&http, app_id, version, wasm_path, config_file).await
}

async fn upload_app(
    http: &crate::node_channel::NodeHttp,
    app_id: &str,
    version: &str,
    wasm_path: &str,
    config_file: Option<&str>,
) -> Result<()> {
    // OBSERVABILITY: Log HTTP multipart deployment
    tracing::info!(
        application_id = %app_id,
        version = %version,
        http_url = %http.base_url,
        wasm_path = %wasm_path,
        wasm_size_bytes = fs::metadata(wasm_path).ok().map(|m| m.len()).unwrap_or(0),
        "Deploying application via HTTP multipart"
    );
    println!("📤 Uploading via HTTP multipart (supports files up to 100MB)");

    let wasm_bytes = read_wasm_checked(wasm_path)?;
    let config_str = config_file
        .map(|config_path| {
            fs::read_to_string(config_path)
                .with_context(|| format!("Failed to read config file: {}", config_path))
        })
        .transpose()?;
    let zip = build_app_zip(&wasm_bytes, config_str.as_deref())?;
    let form = build_deploy_form(app_id, version, zip)?;

    let response = http
        .client
        .post(format!("{}/api/v1/applications/deploy", http.base_url))
        .multipart(form)
        .send()
        .await
        .context("Failed to send HTTP request")?;
    let response = check_upload_status(response).await?;

    let json: serde_json::Value = response
        .json()
        .await
        .context("Failed to parse JSON response")?;
    report_upload_result(app_id, version, &json)
}

/// The multipart form of the deploy route: the two text fields and the zip.
fn build_deploy_form(app_id: &str, version: &str, zip: Vec<u8>) -> Result<multipart::Form> {
    Ok(multipart::Form::new()
        .text("application_id", app_id.to_string())
        .text("version", version.to_string())
        .part(
            APP_FILE_FIELD,
            multipart::Part::bytes(zip)
                .file_name("app.zip")
                .mime_str("application/zip")
                .context("Failed to set MIME type")?,
        ))
}

/// Passes a successful response through; otherwise fails with the status and the node's text,
/// and for 401 names the variable that carries the token.
async fn check_upload_status(response: reqwest::Response) -> Result<reqwest::Response> {
    if response.status().is_success() {
        return Ok(response);
    }
    let status = response.status();
    let error_text = response
        .text()
        .await
        .unwrap_or_else(|_| "Unknown error".to_string());
    if status == reqwest::StatusCode::UNAUTHORIZED {
        anyhow::bail!(
            "HTTP deployment failed ({}): {} (set {} to a user token)",
            status,
            error_text,
            crate::node_channel::TOKEN_ENV
        );
    }
    anyhow::bail!("HTTP deployment failed ({}): {}", status, error_text);
}

/// Prints a `success: true` answer of the deploy route; any other answer is an error.
fn report_upload_result(app_id: &str, version: &str, json: &serde_json::Value) -> Result<()> {
    if json
        .get("success")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        // OBSERVABILITY: Log successful HTTP deployment
        tracing::info!(
            application_id = %app_id,
            version = %version,
            "Application deployed successfully via HTTP multipart"
        );
        println!("✅ Application deployed: {}", app_id);
        if let Some(status) = json.get("status").and_then(|v| v.as_str()) {
            println!("   Status: {}", status);
        }
        Ok(())
    } else {
        let error = json
            .get("error")
            .and_then(|v| v.as_str())
            .unwrap_or("Unknown error");
        // OBSERVABILITY: Log failed HTTP deployment
        tracing::error!(
            application_id = %app_id,
            error = %error,
            "Application deployment failed via HTTP multipart"
        );
        anyhow::bail!("Deployment failed: {}", error);
    }
}

/// Undeploy an application (graceful shutdown)
pub async fn undeploy(node_addr: &str, app_id: &str) -> Result<()> {
    let mut client = connect_app_client(node_addr).await?;

    // OBSERVABILITY: Log undeployment attempt
    tracing::info!(
        application_id = %app_id,
        node_addr = %node_addr,
        "Undeploying application via CLI"
    );
    println!("🛑 Undeploying application: {}", app_id);

    let request = UndeployApplicationRequest {
        request_id: Ulid::new().to_string(),
        application_id: app_id.to_string(),
        timeout: None, // Use default timeout
    };

    let response = client
        .undeploy_application(tonic::Request::new(request))
        .await
        .context("Failed to undeploy application")?
        .into_inner();

    if !response.success {
        // OBSERVABILITY: Log failed undeployment
        tracing::error!(
            application_id = %app_id,
            error = ?response.error,
            "Application undeployment failed via CLI"
        );
        anyhow::bail!("Undeployment failed: {:?}", response.error);
    }

    // OBSERVABILITY: Log successful undeployment
    tracing::info!(
        application_id = %app_id,
        "Application undeployed successfully via CLI"
    );
    println!("✅ Application undeployed: {}", app_id);

    Ok(())
}

/// List deployed applications (gRPC `ApplicationService::list_applications`).
pub async fn list(node_addr: &str, json_output: bool) -> Result<()> {
    let mut client = connect_app_client(node_addr).await?;

    let request = ListApplicationsRequest {
        request_id: Ulid::new().to_string(),
        status_filter: None,
    };

    let response = client
        .list_applications(tonic::Request::new(request))
        .await
        .context("Failed to list applications")?
        .into_inner();

    if json_output {
        let s = list_applications_response_to_json_string(&response)
            .context("Failed to serialize list response to JSON")?;
        println!("{}", s);
        return Ok(());
    }

    println!("📋 Listing applications on node: {}", node_addr);

    if response.applications.is_empty() {
        println!("   No applications deployed");
    } else {
        for app in response.applications {
            println!(
                "   - {} (v{}) - Status: {}",
                app.name,
                app.version,
                app.status().as_str_name()
            );
        }
    }

    Ok(())
}

fn list_applications_response_to_json_string(
    resp: &ListApplicationsResponse,
) -> serde_json::Result<String> {
    let apps: Vec<serde_json::Value> = resp
        .applications
        .iter()
        .map(application_info_to_json)
        .collect();
    serde_json::to_string(&serde_json::json!({ "applications": apps }))
}

fn application_info_to_json(a: &ApplicationInfo) -> serde_json::Value {
    serde_json::json!({
        "application_id": a.application_id,
        "name": a.name,
        "version": a.version,
        "status": a.status().as_str_name(),
        "deployed_at": a.deployed_at.as_ref().map(timestamp_to_rfc3339),
        "metrics": a.metrics.as_ref().map(application_metrics_to_json),
    })
}

fn application_metrics_to_json(m: &ApplicationMetrics) -> serde_json::Value {
    serde_json::json!({
        "actor_counts": m.actor_counts,
        "supervisor_count": m.supervisor_count,
        "uptime_seconds": m.uptime_seconds,
        "message_count": m.message_count,
        "error_count": m.error_count,
        "counter_metrics": m.counter_metrics,
        "latency_totals_ms": m.latency_totals_ms,
        "latency_max_ms": m.latency_max_ms,
        "latency_samples": m.latency_samples,
    })
}

fn timestamp_to_rfc3339(t: &prost_types::Timestamp) -> String {
    use chrono::{TimeZone, Utc};
    let nanos = t.nanos.clamp(0, 999_999_999) as u32;
    match Utc.timestamp_opt(t.seconds, nanos).single() {
        Some(dt) => dt.to_rfc3339(),
        None => format!("{}.{:09}Z", t.seconds, nanos),
    }
}

#[cfg(test)]
mod upload_tests {
    use super::*;
    use crate::node_channel::{http_client_with, ConnectSettings};
    use axum::extract::{Multipart, State};
    use axum::http::{HeaderMap, StatusCode};
    use axum::response::{IntoResponse, Redirect};
    use axum::routing::post;
    use axum::{Json, Router};
    use std::io::Read;
    use std::sync::{Arc, Mutex};

    const WASM: &[u8] = b"\0asm\x01\0\0\0 body";

    /// What the fake node saw of the last request.
    #[derive(Default)]
    struct Seen {
        fields: Vec<(String, Vec<u8>)>,
        authorization: Option<String>,
        requests: usize,
    }

    type Shared = Arc<Mutex<Seen>>;

    /// The deploy route as the node implements it: `application_id` and `app_file` are
    /// required, `app_file` is a zip with a top-level `.wasm` of valid magic, and the
    /// optional configuration is read from `app-config.toml` inside the zip. A request
    /// without `Authorization` is refused like a node with authentication enabled.
    async fn deploy(
        State(seen): State<Shared>,
        headers: HeaderMap,
        mut multipart: Multipart,
    ) -> axum::response::Response {
        let mut fields = Vec::new();
        while let Some(field) = multipart.next_field().await.unwrap() {
            let name = field.name().unwrap_or("").to_string();
            fields.push((name, field.bytes().await.unwrap().to_vec()));
        }
        let authorization = headers
            .get("authorization")
            .map(|v| v.to_str().unwrap().to_string());
        let mut seen = seen.lock().unwrap();
        seen.requests += 1;
        seen.authorization = authorization.clone();
        seen.fields = fields.clone();
        drop(seen);

        if authorization.is_none() {
            return (StatusCode::UNAUTHORIZED, "missing bearer token").into_response();
        }
        let field = |name: &str| {
            fields
                .iter()
                .find(|(n, _)| n == name)
                .map(|(_, v)| v.clone())
        };
        let Some(application_id) = field("application_id") else {
            return (StatusCode::BAD_REQUEST, "application_id is required").into_response();
        };
        let Some(zip) = field("app_file") else {
            return (StatusCode::BAD_REQUEST, "app_file (zip) is required").into_response();
        };
        let mut archive = zip::ZipArchive::new(std::io::Cursor::new(zip)).unwrap();
        let mut wasm = None;
        for i in 0..archive.len() {
            let mut entry = archive.by_index(i).unwrap();
            let name = entry.name().unwrap().to_string();
            if name.ends_with(".wasm") && !name.contains('/') {
                let mut bytes = Vec::new();
                entry.read_to_end(&mut bytes).unwrap();
                wasm = Some(bytes);
            }
        }
        match wasm {
            Some(bytes) if bytes.starts_with(b"\0asm") => Json(serde_json::json!({
                "success": true,
                "application_id": String::from_utf8(application_id).unwrap(),
                "status": "Running",
            }))
            .into_response(),
            _ => (StatusCode::BAD_REQUEST, "app.zip must contain a .wasm file").into_response(),
        }
    }

    async fn serve(router: Router) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        format!("127.0.0.1:{}", addr.port())
    }

    async fn fake_node() -> (String, Shared) {
        let seen = Shared::default();
        let router = Router::new()
            .route("/api/v1/applications/deploy", post(deploy))
            .with_state(seen.clone());
        (serve(router).await, seen)
    }

    fn files(wasm: &[u8], config: Option<&str>) -> (tempfile::TempDir, String, Option<String>) {
        let dir = tempfile::tempdir().unwrap();
        let wasm_path = dir.path().join("actor.wasm");
        fs::write(&wasm_path, wasm).unwrap();
        let config_path = config.map(|text| {
            let path = dir.path().join("my-config.toml");
            fs::write(&path, text).unwrap();
            path.to_string_lossy().into_owned()
        });
        (dir, wasm_path.to_string_lossy().into_owned(), config_path)
    }

    fn with_token(token: &str) -> ConnectSettings {
        ConnectSettings {
            token: Some(token.to_string()),
            ..Default::default()
        }
    }

    fn zip_entries(zip: &[u8]) -> Vec<(String, Vec<u8>)> {
        let mut archive = zip::ZipArchive::new(std::io::Cursor::new(zip)).unwrap();
        (0..archive.len())
            .map(|i| {
                let mut entry = archive.by_index(i).unwrap();
                let mut bytes = Vec::new();
                entry.read_to_end(&mut bytes).unwrap();
                (entry.name().unwrap().to_string(), bytes)
            })
            .collect()
    }

    #[test]
    fn the_app_zip_has_the_module_at_the_top_level_and_the_config_inside() {
        let zip = build_app_zip(WASM, Some("version = \"1.0.0\"\n")).unwrap();
        assert_eq!(
            zip_entries(&zip),
            vec![
                ("app.wasm".to_string(), WASM.to_vec()),
                (
                    "app-config.toml".to_string(),
                    b"version = \"1.0.0\"\n".to_vec()
                ),
            ]
        );
        let without_config = build_app_zip(WASM, None).unwrap();
        assert_eq!(zip_entries(&without_config).len(), 1);
    }

    #[tokio::test]
    async fn the_upload_is_the_request_the_node_route_reads() {
        let (addr, seen) = fake_node().await;
        let (_dir, wasm_path, config_path) = files(WASM, Some("version = \"1.0.0\"\n"));
        let http = http_client_with(&addr, &with_token("tok-1")).unwrap();

        upload_app(&http, "app-1", "2.0.0", &wasm_path, config_path.as_deref())
            .await
            .unwrap();

        let seen = seen.lock().unwrap();
        assert_eq!(seen.authorization.as_deref(), Some("Bearer tok-1"));
        let names: Vec<&str> = seen.fields.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["application_id", "version", "app_file"]);
        let field = |name: &str| {
            seen.fields
                .iter()
                .find(|(n, _)| n == name)
                .unwrap()
                .1
                .clone()
        };
        assert_eq!(field("application_id"), b"app-1");
        assert_eq!(field("version"), b"2.0.0");
        let entries = zip_entries(&field("app_file"));
        assert_eq!(entries[0], ("app.wasm".to_string(), WASM.to_vec()));
        assert_eq!(
            entries[1],
            (
                "app-config.toml".to_string(),
                b"version = \"1.0.0\"\n".to_vec()
            )
        );
    }

    #[tokio::test]
    async fn without_a_token_no_authorization_is_sent_and_the_hint_names_the_variable() {
        let (addr, seen) = fake_node().await;
        let (_dir, wasm_path, _) = files(WASM, None);
        let http = http_client_with(&addr, &ConnectSettings::default()).unwrap();

        let error = upload_app(&http, "app-1", "1.0.0", &wasm_path, None)
            .await
            .unwrap_err()
            .to_string();

        assert!(
            error.contains("401") && error.contains("PLEXSPACES_TOKEN"),
            "{error}"
        );
        assert_eq!(seen.lock().unwrap().authorization, None);
    }

    #[tokio::test]
    async fn a_refusal_from_the_node_is_reported_with_its_reason() {
        let (addr, _seen) = fake_node().await;
        let (_dir, wasm_path, _) = files(b"not wasm", None);
        let http = http_client_with(&addr, &with_token("tok")).unwrap();

        let error = upload_app(&http, "app-1", "1.0.0", &wasm_path, None)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("400") && error.contains(".wasm"), "{error}");
    }

    #[tokio::test]
    async fn a_node_that_answers_success_false_is_an_error() {
        let router = Router::new().route(
            "/api/v1/applications/deploy",
            post(|| async { Json(serde_json::json!({ "success": false, "error": "boom" })) }),
        );
        let addr = serve(router).await;
        let (_dir, wasm_path, _) = files(WASM, None);
        let http = http_client_with(&addr, &with_token("tok")).unwrap();

        let error = upload_app(&http, "app-1", "1.0.0", &wasm_path, None)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("boom"), "{error}");
    }

    #[tokio::test]
    async fn a_redirect_is_not_followed_so_the_token_stays_with_the_node() {
        let (elsewhere_addr, elsewhere) = fake_node().await;
        let target = format!("http://{elsewhere_addr}/api/v1/applications/deploy");
        let router = Router::new().route(
            "/api/v1/applications/deploy",
            post(move || {
                let target = target.clone();
                async move { Redirect::temporary(&target) }
            }),
        );
        let addr = serve(router).await;
        let (_dir, wasm_path, _) = files(WASM, None);
        let http = http_client_with(&addr, &with_token("tok")).unwrap();

        let error = upload_app(&http, "app-1", "1.0.0", &wasm_path, None)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("307"), "{error}");
        assert_eq!(elsewhere.lock().unwrap().requests, 0);
    }

    #[tokio::test]
    async fn an_unreadable_module_or_config_fails_before_anything_is_sent() {
        let (addr, seen) = fake_node().await;
        let (_dir, wasm_path, _) = files(WASM, None);
        let http = http_client_with(&addr, &with_token("tok")).unwrap();

        let error = upload_app(&http, "a", "1", "/nonexistent/x.wasm", None)
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "Failed to read WASM file: /nonexistent/x.wasm"
        );
        let error = upload_app(&http, "a", "1", &wasm_path, Some("/nonexistent/c.toml"))
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "Failed to read config file: /nonexistent/c.toml"
        );
        assert_eq!(seen.lock().unwrap().requests, 0);
    }
}

#[cfg(test)]
mod deploy_request_tests {
    use super::*;

    /// An address nothing listens on: connecting would fail with "Failed to connect", so an
    /// error about the config or the module proves no connection was attempted first.
    const UNREACHABLE: &str = "127.0.0.1:1";

    fn config_file(text: &str) -> (tempfile::TempDir, String) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app-config.toml");
        fs::write(&path, text).unwrap();
        (dir, path.to_string_lossy().into_owned())
    }

    fn chain(error: &anyhow::Error) -> String {
        format!("{error:#}")
    }

    #[test]
    fn the_config_file_is_parsed_into_the_request_with_an_empty_tenant() {
        let (_dir, path) = config_file(
            "version = \"2.0.0\"\ndescription = \"Shop\"\ndependencies = [\"db\"]\n\
            start_timeout_seconds = 30\n[env]\nREGION = \"eu\"\n",
        );

        let spec = build_app_spec("web", None, Some(&path)).unwrap();
        let request = build_deploy_request("app-1", spec, Some(vec![1, 2, 3]));

        assert_eq!(
            (request.application_id.as_str(), request.version.as_str()),
            ("app-1", "2.0.0")
        );
        let module = request.wasm_module.unwrap();
        assert_eq!(
            (module.name.as_str(), module.version.as_str()),
            ("web", "2.0.0")
        );
        assert_eq!(module.module_bytes, [1, 2, 3]);
        let config = request.config.unwrap();
        assert_eq!(
            config.tenant_id, "",
            "the tenant comes from the token, never from the CLI"
        );
        assert_eq!(
            (config.name.as_str(), config.version.as_str()),
            ("web", "2.0.0")
        );
        assert_eq!(config.description, "Shop");
        assert_eq!(config.dependencies, ["db"]);
        assert_eq!(config.start_timeout.map(|limit| limit.seconds), Some(30));
        assert_eq!(config.env.get("REGION").map(String::as_str), Some("eu"));
    }

    #[test]
    fn without_a_config_the_request_carries_the_servers_default_spec() {
        let spec = build_app_spec("web", Some("3.1.0"), None).unwrap();
        assert_eq!(
            spec,
            plexspaces_services::create_default_application_spec("web", "3.1.0", None)
        );
        let defaulted = build_app_spec("web", None, None).unwrap();
        assert_eq!(defaulted.version, "1.0.0");

        let request = build_deploy_request("app-1", spec.clone(), None);
        assert!(request.wasm_module.is_none());
        assert_eq!(request.config, Some(spec));
    }

    #[test]
    fn the_version_is_the_files_or_the_flags_and_they_may_not_disagree() {
        let (_dir, with_version) = config_file("version = \"2.0.0\"\n");
        let (_dir2, without_version) = config_file("description = \"x\"\n");

        let version = |flag, path| build_app_spec("web", flag, Some(path)).map(|spec| spec.version);
        assert_eq!(version(None, &with_version).unwrap(), "2.0.0");
        assert_eq!(version(Some("2.0.0"), &with_version).unwrap(), "2.0.0");
        assert_eq!(version(Some("9.9.9"), &without_version).unwrap(), "9.9.9");
        assert_eq!(version(None, &without_version).unwrap(), "1.0.0");

        let conflict = chain(&version(Some("9.9.9"), &with_version).unwrap_err());
        assert!(
            conflict.contains("9.9.9") && conflict.contains("2.0.0"),
            "{conflict}"
        );
    }

    #[tokio::test]
    async fn a_bad_config_file_fails_with_the_parse_error_before_any_connection() {
        let (_dir, unknown_key) = config_file("namespace = \"x\"\n");
        let (_dir2, tenant_key) = config_file("tenant_id = \"acme\"\n");
        let (_dir3, bad_toml) = config_file("version = \n");

        for (path, expected) in [
            (unknown_key, "unknown key `namespace`"),
            (tenant_key, "`tenant_id` is not accepted here"),
            (bad_toml, "TOML parse error"),
        ] {
            let error = deploy(UNREACHABLE, "app-1", None, None, Some(&path))
                .await
                .unwrap_err();
            let message = chain(&error);
            assert!(
                message.contains(&format!("Invalid config file {path}")),
                "{message}"
            );
            assert!(message.contains(expected), "{message}");
            assert!(!message.contains("Failed to connect"), "{message}");
        }
        let missing = deploy(UNREACHABLE, "a", None, None, Some("/nonexistent/c.toml"))
            .await
            .unwrap_err();
        assert!(chain(&missing).contains("Invalid config file /nonexistent/c.toml"));
    }

    #[tokio::test]
    async fn an_unreadable_module_or_no_input_fails_before_any_connection() {
        let (_dir, path) = config_file("version = \"1.0.0\"\n");
        let unreadable = deploy(
            UNREACHABLE,
            "a",
            None,
            Some("/nonexistent/x.wasm"),
            Some(&path),
        )
        .await
        .unwrap_err();
        let message = chain(&unreadable);
        assert!(message.contains("Failed to read WASM file"), "{message}");

        let nothing = deploy(UNREACHABLE, "a", None, None, None)
            .await
            .unwrap_err();
        assert_eq!(
            nothing.to_string(),
            "Either wasm_file or config_file must be provided"
        );
    }

    #[test]
    fn the_route_is_grpc_while_the_frame_fits_the_limit_else_http() {
        assert_eq!(GRPC_MAX_MESSAGE_BYTES, 5 * 1024 * 1024);
        assert_eq!(choose_route(0), DeployRoute::Grpc);
        let largest = GRPC_MAX_MESSAGE_BYTES - GRPC_FRAME_HEADER_BYTES;
        assert_eq!(choose_route(largest), DeployRoute::Grpc);
        assert_eq!(choose_route(largest + 1), DeployRoute::Http);
        assert_eq!(choose_route(usize::MAX), DeployRoute::Http);
    }

    /// The request `deploy` would send with a module of `module_len` bytes.
    fn request_with_module(spec: ApplicationSpec, module_len: usize) -> DeployApplicationRequest {
        build_deploy_request("app-1", spec, Some(vec![0; module_len]))
    }

    #[test]
    fn the_default_spec_with_a_small_module_goes_over_grpc() {
        let request = request_with_module(default_app_spec("web", "1.0.0"), 1024);
        assert_eq!(request.encoded_len(), request.encode_to_vec().len());
        assert!(request.encoded_len() > 1024);
        assert_eq!(choose_route(request.encoded_len()), DeployRoute::Grpc);
    }

    #[test]
    fn an_args_heavy_spec_is_sized_by_what_is_sent_not_by_the_file() {
        // `1e308` is 5 bytes in TOML and 309 characters once parse_child_args stringifies it.
        let args: String = (0..40).map(|i| format!("a{i} = 1e308\n")).collect();
        let (_dir, path) = config_file(&format!(
            "version = \"1.0.0\"\n[supervisor]\nstrategy = \"one_for_one\"\n\
            [[supervisor.children]]\nname = \"w\"\nactor_type = \"w\"\n\
            [supervisor.children.args]\n{args}"
        ));
        let file_len = fs::metadata(&path).unwrap().len() as usize;
        let spec = build_app_spec("web", None, Some(&path)).unwrap();

        let spec_len = request_with_module(spec.clone(), 0).encoded_len();
        assert!(file_len < 1024, "the file stays small: {file_len}");
        assert!(
            spec_len > 2 * file_len + 4096,
            "the spec ({spec_len}) outgrows the old 2 x file + 4 KiB bound ({file_len})"
        );

        // A module that fits next to the default spec but not next to this one.
        let default_len = request_with_module(default_app_spec("web", "1.0.0"), 0).encoded_len();
        let largest = GRPC_MAX_MESSAGE_BYTES - GRPC_FRAME_HEADER_BYTES;
        let module_len = largest - default_len - 16;
        assert_eq!(
            choose_route(
                request_with_module(default_app_spec("web", "1.0.0"), module_len).encoded_len()
            ),
            DeployRoute::Grpc
        );
        assert_eq!(
            choose_route(request_with_module(spec, module_len).encoded_len()),
            DeployRoute::Http
        );
    }

    #[test]
    fn a_module_within_a_few_bytes_of_the_limit_flips_the_route_at_the_exact_length() {
        let spec = default_app_spec("web", "1.0.0");
        let overhead = request_with_module(spec.clone(), 0).encoded_len();
        let largest = GRPC_MAX_MESSAGE_BYTES - GRPC_FRAME_HEADER_BYTES;
        // `overhead` (empty module) undercounts the module's tag and length prefixes by under
        // 16 bytes, so this window straddles the limit.
        let mut request = request_with_module(spec, largest - overhead - 32);
        let mut routes = Vec::new();
        for module_len in (largest - overhead - 32)..=(largest - overhead + 8) {
            request
                .wasm_module
                .as_mut()
                .unwrap()
                .module_bytes
                .resize(module_len, 0);
            routes.push((request.encoded_len(), choose_route(request.encoded_len())));
        }
        let first_http = routes
            .iter()
            .position(|(_, route)| *route == DeployRoute::Http)
            .unwrap();
        assert!(first_http > 0, "the shortest module fits");
        assert!(routes[..first_http]
            .iter()
            .all(|(_, route)| *route == DeployRoute::Grpc));
        assert!(routes[first_http..]
            .iter()
            .all(|(_, route)| *route == DeployRoute::Http));
        assert_eq!(
            routes[first_http - 1].0,
            largest,
            "the last gRPC request is exactly the limit"
        );
        assert_eq!(routes[first_http].0, largest + 1);
    }
}

#[cfg(test)]
mod list_json_tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn list_applications_json_empty_applications() {
        let r = ListApplicationsResponse {
            request_id: ulid::Ulid::new().to_string(),
            applications: vec![],
        };
        let s = list_applications_response_to_json_string(&r).unwrap();
        assert_eq!(s, r#"{"applications":[]}"#);
    }

    #[test]
    fn list_applications_json_names_the_status_instead_of_its_number() {
        let info = ApplicationInfo {
            status: plexspaces_proto::application::v1::ApplicationStatus::ApplicationStatusRunning
                as i32,
            ..Default::default()
        };
        assert_eq!(
            application_info_to_json(&info)["status"],
            "APPLICATION_STATUS_RUNNING"
        );
    }

    #[test]
    fn list_applications_json_includes_metrics_maps() {
        let mut counter = HashMap::new();
        counter.insert("tuple_operations".to_string(), 42u64);
        let m = ApplicationMetrics {
            actor_counts: HashMap::new(),
            supervisor_count: 1,
            uptime_seconds: 10,
            message_count: 5,
            error_count: 0,
            counter_metrics: counter,
            latency_totals_ms: HashMap::new(),
            latency_max_ms: HashMap::new(),
            latency_samples: HashMap::new(),
        };
        let r = ListApplicationsResponse {
            request_id: ulid::Ulid::new().to_string(),
            applications: vec![ApplicationInfo {
                application_id: "app-1".into(),
                name: "my-app".into(),
                tenant_id: "tenant-a".into(),
                version: "1.0.0".into(),
                status: 0,
                deployed_at: None,
                metrics: Some(m),
                namespace: String::new(),
            }],
        };
        let v: serde_json::Value =
            serde_json::from_str(&list_applications_response_to_json_string(&r).unwrap()).unwrap();
        assert_eq!(v["applications"][0]["application_id"], "app-1");
        assert_eq!(
            v["applications"][0]["metrics"]["counter_metrics"]["tuple_operations"],
            42
        );
    }

    #[test]
    fn list_applications_json_serializes_deployed_at() {
        let r = ListApplicationsResponse {
            request_id: ulid::Ulid::new().to_string(),
            applications: vec![ApplicationInfo {
                application_id: "a".into(),
                name: "n".into(),
                tenant_id: "tenant-a".into(),
                version: "1".into(),
                status: 0,
                deployed_at: Some(prost_types::Timestamp {
                    seconds: 1_700_000_000,
                    nanos: 123_456_789,
                }),
                metrics: None,
                namespace: String::new(),
            }],
        };
        let v: serde_json::Value =
            serde_json::from_str(&list_applications_response_to_json_string(&r).unwrap()).unwrap();
        let s = v["applications"][0]["deployed_at"]
            .as_str()
            .expect("deployed_at string");
        assert!(s.contains('T'), "RFC 3339 shape: {s}");
    }
}
