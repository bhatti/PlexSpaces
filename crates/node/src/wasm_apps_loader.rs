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

//! WASM Applications Auto-Deploy Loader
//!
//! Provides Tomcat-style auto-deployment for WASM applications. On node startup,
//! scans a configured directory and automatically deploys all valid WASM applications.
//!
//! ## Directory Structure
//! ```text
//! wasm_apps/                    # Configured via wasm_apps_directory
//!   acme/                       # Tenant directory (the tenant that owns the apps below)
//!     bank_account/             # Application directory (name = application id)
//!       app.wasm                # Required: WASM module
//!       app-config.toml         # Optional: ApplicationSpec (supervisor tree, tenant_id, etc.)
//!     feature_flags/
//!       app.wasm
//!       app-config.toml
//! ```
//!
//! **Note**: Only `<tenant>/<application>/` directories with an `app.wasm` are supported.
//! Direct `.wasm` files and the old flat `<application>/` layout are not scanned: move
//! existing applications into their tenant directory or redeploy them. A spec whose
//! `tenant_id` differs from its tenant directory is rejected.
//!
//! - Called during `Node::start()` after WASM runtime is initialized
//! - Uses `WasmDeploymentService` to deploy modules
//! - Uses `ApplicationManager` to register and start applications
//! - Errors are logged but don't prevent node startup (best-effort deployment)

#[cfg(feature = "wasm")]
use plexspaces_actor::ServiceLocator;
use plexspaces_application::ApplicationSpec;
use plexspaces_proto::application::v1::{
    ApplicationRestartPolicy, ApplicationServiceLinkRequirement,
};
use plexspaces_proto::supervision::v1::SupervisorSpec;
#[cfg(feature = "wasm")]
use plexspaces_services::application_service::ApplicationServiceImpl;
use std::path::Path;
#[cfg(feature = "wasm")]
use std::sync::Arc;

#[cfg(feature = "wasm")]
/// Information about a WASM application found in the apps directory
#[derive(Debug)]
pub struct WasmAppInfo {
    /// Owning tenant: the name of the tenant directory the application was found in.
    pub tenant_id: String,
    /// Application id (the application directory name)
    pub name: String,
    /// Application version (from config or "1.0.0")
    pub version: String,
    /// WASM module bytes
    pub wasm_bytes: Vec<u8>,
    /// Parsed ApplicationSpec (if app-config.toml exists)
    pub config: Option<ApplicationSpec>,
}

/// Error type for WASM apps loader
#[derive(Debug, thiserror::Error)]
pub enum WasmAppsLoaderError {
    /// IO error reading files
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
    /// TOML parsing error
    #[error("TOML parse error: {0}")]
    TomlParse(#[from] toml::de::Error),
    /// Deployment error
    #[error("Deployment error: {0}")]
    Deployment(String),
    /// Invalid WASM file
    #[error("Invalid WASM file: {0}")]
    InvalidWasm(String),
}

#[cfg(feature = "wasm")]
/// Scan the wasm_apps_directory for applications
///
/// Supports `apps/<tenant>/<app-name>/app.wasm` + `apps/<tenant>/<app-name>/app-config.toml`.
/// Entries with invalid tenant or application names, and symlinked directories, are skipped.
/// `auth_enabled` is the node's authentication mode: with it off a `default` tenant directory is
/// usable.
///
/// Returns a list of valid WASM applications found
pub fn scan_wasm_apps_directory(
    base_path: &Path,
    auth_enabled: bool,
) -> Result<Vec<WasmAppInfo>, WasmAppsLoaderError> {
    let mut apps = Vec::new();

    if !base_path.exists() {
        tracing::warn!(
            path = %base_path.display(),
            "WASM apps directory does not exist, skipping auto-deploy"
        );
        return Ok(apps);
    }

    if !base_path.is_dir() {
        tracing::warn!(
            path = %base_path.display(),
            "WASM apps path is not a directory, skipping auto-deploy"
        );
        return Ok(apps);
    }

    for (tenant_path, tenant_id) in visible_subdirectories(base_path)? {
        // A reserved tenant name is refused here like at every other door.
        if let Err(e) = plexspaces_common::validate_tenant_name(&tenant_id, auth_enabled) {
            tracing::warn!(
                tenant_dir = %tenant_path.display(),
                error = %e,
                "Skipping directory - not a valid tenant name"
            );
            continue;
        }
        for (path, app_name) in visible_subdirectories(&tenant_path)? {
            apps.extend(scan_app_directory(&path, &tenant_id, &app_name));
        }
    }

    tracing::info!(
        path = %base_path.display(),
        count = apps.len(),
        "WASM apps auto-deploy scan complete"
    );

    Ok(apps)
}

#[cfg(feature = "wasm")]
/// The application in `path` (`<tenant>/<app>/`), or `None` (logged) when the directory is not
/// a valid application: a bad id, no `app.wasm`, or an `app.wasm`/spec that does not load.
fn scan_app_directory(path: &Path, tenant_id: &str, app_name: &str) -> Option<WasmAppInfo> {
    if let Err(e) = plexspaces_common::validate_application_id(app_name) {
        tracing::warn!(
            app_dir = %path.display(),
            error = %e,
            "Skipping directory - not a valid application id"
        );
        return None;
    }
    if !path.join("app.wasm").exists() {
        tracing::debug!(app_dir = %path.display(), "Skipping directory - app.wasm not found");
        return None;
    }
    match load_wasm_app(path, tenant_id, app_name) {
        Ok(app_info) => {
            tracing::info!(
                tenant_id = %app_info.tenant_id,
                app_name = %app_info.name,
                version = %app_info.version,
                wasm_size = app_info.wasm_bytes.len(),
                "Found WASM application"
            );
            Some(app_info)
        }
        Err(e) => {
            tracing::warn!(
                tenant_id = %tenant_id,
                app_name = %app_name,
                error = %e,
                "Skipping WASM application due to error"
            );
            None
        }
    }
}

#[cfg(feature = "wasm")]
/// The non-hidden, non-symlink subdirectories of `dir` with their names. A symlinked directory
/// could place another tenant's files under this one, so it is never followed.
fn visible_subdirectories(
    dir: &Path,
) -> Result<Vec<(std::path::PathBuf, String)>, WasmAppsLoaderError> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        found.push((entry.path(), name));
    }
    Ok(found)
}

#[cfg(feature = "wasm")]
/// Load a WASM application from a directory
///
/// Directory structure:
/// - app.wasm (required)
/// - app-config.toml (optional; hand-written, and also the file the node persists on deploy)
///
/// A spec naming a `tenant_id` other than the directory's tenant is rejected; a spec without one
/// takes the directory's tenant.
fn load_wasm_app(
    app_dir: &Path,
    tenant_id: &str,
    app_name: &str,
) -> Result<WasmAppInfo, WasmAppsLoaderError> {
    let wasm_path = app_dir.join("app.wasm");
    let config_path = app_dir.join("app-config.toml");

    // Check for app.wasm
    if !wasm_path.exists() {
        return Err(WasmAppsLoaderError::InvalidWasm(format!(
            "app.wasm not found in {}",
            app_dir.display()
        )));
    }

    // Read WASM bytes
    let wasm_bytes = std::fs::read(&wasm_path)?;

    // Validate WASM magic number
    if wasm_bytes.len() < 4 || &wasm_bytes[0..4] != b"\0asm" {
        return Err(WasmAppsLoaderError::InvalidWasm(format!(
            "Invalid WASM file (missing magic number): {}",
            wasm_path.display()
        )));
    }

    let (config, version) = match config_path.exists().then_some(&config_path) {
        Some(path) => {
            let config_str = read_app_file_text(path)?;
            let mut parsed = parse_app_config_toml(&config_str, app_name)?;
            if parsed.tenant_id.is_empty() {
                parsed.tenant_id = tenant_id.to_string();
            } else if parsed.tenant_id != tenant_id {
                return Err(WasmAppsLoaderError::Deployment(format!(
                    "spec tenant_id '{}' does not match its tenant directory '{}'",
                    parsed.tenant_id, tenant_id
                )));
            }
            let version = parsed.version.clone();
            (Some(parsed), version)
        }
        None => (None, "1.0.0".to_string()),
    };

    Ok(WasmAppInfo {
        tenant_id: tenant_id.to_string(),
        name: app_name.to_string(),
        version,
        wasm_bytes,
        config,
    })
}

// Design decision: the keys an application file may contain are these constants, and nothing
// else. The parser rejects any other key, naming the key and its table. The key table of
// docs/wasm-deployment.md is kept by hand (no check ties it to these lists). Rejected
// alternatives: serde `deny_unknown_fields` on typed structs (a second model of the spec next to
// the proto, with the same lists to keep in sync) and ignoring unknown keys (a misspelled
// `max_restarts` would silently run with the default).
//
// Design decision: `enabled` and `auto_start` are not keys of this file. A deploy through the API
// or the CLI starts the application immediately, and the apps-directory loader starts every
// application it registers, so neither key could change anything here; they are release-YAML /
// node-boot settings. Rejected alternative: accepting them as inert keys, which is the bug class
// the strict parser removed (a file that says `auto_start = false` and still starts).
const APP_KEYS: &[&str] = &[
    "version",
    "tenant_id",
    "description",
    "seed_nodes",
    "dependencies",
    "start_timeout_seconds",
    "shutdown_timeout_seconds",
    "env",
    "supervisor",
    "restart_policy",
    "static",
    "required_service_links",
    "allowed_namespaces",
];
const SUPERVISOR_KEYS: &[&str] = &[
    "strategy",
    "max_restarts",
    "max_restart_window_seconds",
    "children",
];
const RESTART_POLICY_KEYS: &[&str] = &["max_restarts", "window_seconds", "backoff_seconds"];
const CHILD_KEYS: &[&str] = &[
    "name",
    "actor_type",
    "role",
    "restart",
    "shutdown_timeout_seconds",
    "behavior_kind",
    "args",
    "facets",
];
const FACET_KEYS: &[&str] = &["type", "priority", "config"];
const STATIC_KEYS: &[&str] = &["mount"];
const SERVICE_LINK_KEYS: &[&str] = &["link_name", "policy_template"];
const STRATEGIES: &[&str] = &["one_for_one", "one_for_all", "rest_for_one"];
const RESTART_POLICIES: &[&str] = &["permanent", "transient", "temporary"];

/// Largest application file text accepted anywhere: `load_app_spec_file` and the
/// `app-config.toml` entry of an uploaded zip (the HTTP deploy route) share this one limit.
pub(crate) const MAX_APP_FILE_BYTES: u64 = 1024 * 1024;

/// Whether a `tenant_id` key in the file is the deployment's tenant or an error.
///
/// Design decision: the apps directory is the one place where the file is the tenant authority
/// (a file-copy deploy has no request to take a tenant from); an API deploy takes the tenant
/// from the token, so a `tenant_id` there is refused instead of being ignored. Rejected
/// alternative: ignoring it, which lets one file silently mean different tenants on different
/// paths.
#[derive(Clone, Copy, PartialEq, Eq)]
enum TenantKey {
    Honour,
    Reject,
}

/// Parse an application file of the apps directory into ApplicationSpec.
///
/// The directory loader honours the file's `tenant_id` and defaults an absent version to
/// `1.0.0`. API deploys use [`load_app_spec_file`] or the HTTP route's text variant instead.
/// Unknown keys and invalid values are errors; see `APP_KEYS` and the key table of
/// docs/wasm-deployment.md.
pub fn parse_app_config_toml(
    toml_str: &str,
    app_name: &str,
) -> Result<ApplicationSpec, WasmAppsLoaderError> {
    let mut spec = parse_app_spec(toml_str, app_name, TenantKey::Honour)?;
    if spec.version.is_empty() {
        spec.version = "1.0.0".to_string();
    }
    if spec.tenant_id.is_empty() && tracing::enabled!(tracing::Level::DEBUG) {
        tracing::debug!(app_name = app_name, "app-config.toml has no 'tenant_id'");
    }
    Ok(spec)
}

/// Parse the application file at `path` for an API or CLI deploy.
///
/// A `tenant_id` key is an error (the tenant comes from the token) and the returned spec has an
/// empty `tenant_id`. `version` is empty when the file has none, so the caller can compare it
/// with a version given elsewhere. A file over 1 MiB is refused without being read further.
/// Same strictness and same parser as the HTTP deploy route, so one file yields one spec on
/// every path.
pub fn load_app_spec_file(
    path: &Path,
    app_name: &str,
) -> Result<ApplicationSpec, WasmAppsLoaderError> {
    parse_api_app_config_toml(&read_app_file_text(path)?, app_name)
}

/// The text of the application file at `path`, read the one way every file path reads it: the
/// directory loader on boot and `load_app_spec_file` for the CLI.
///
/// Design decision: only a regular file is opened (a FIFO or device would block or never end
/// before the size cap applies), at most [`MAX_APP_FILE_BYTES`] + 1 bytes are read, and the bytes
/// are converted to UTF-8 afterwards, so a cut inside a multi-byte character at the cap still
/// reports "larger than" and invalid UTF-8 reports as such. One helper, so a file is accepted or
/// refused alike whether it is read at deploy or at reload after a restart. Rejected
/// alternative: `read_to_string`, which has no cap and reports both cases as the same I/O error.
fn read_app_file_text(path: &Path) -> Result<String, WasmAppsLoaderError> {
    use std::io::Read as _;

    if !std::fs::metadata(path)?.is_file() {
        return Err(WasmAppsLoaderError::Deployment(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take(MAX_APP_FILE_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_APP_FILE_BYTES {
        return Err(WasmAppsLoaderError::Deployment(format!(
            "{} is larger than {MAX_APP_FILE_BYTES} bytes",
            path.display()
        )));
    }
    String::from_utf8(bytes).map_err(|_| {
        WasmAppsLoaderError::Deployment(format!("{} is not valid UTF-8", path.display()))
    })
}

/// The API-deploy variant of [`parse_app_config_toml`] for text already in memory (the HTTP
/// route): rejects `tenant_id` and leaves an absent `version` empty.
pub(crate) fn parse_api_app_config_toml(
    toml_str: &str,
    app_name: &str,
) -> Result<ApplicationSpec, WasmAppsLoaderError> {
    parse_app_spec(toml_str, app_name, TenantKey::Reject)
}

/// The one parser behind every entry point.
fn parse_app_spec(
    toml_str: &str,
    app_name: &str,
    tenant_key: TenantKey,
) -> Result<ApplicationSpec, WasmAppsLoaderError> {
    let parsed: toml::Value = toml::from_str(toml_str)?;
    let location = format!("application '{app_name}'");
    let table = checked_table(&parsed, APP_KEYS, &location)?;
    if tenant_key == TenantKey::Reject && table.contains_key("tenant_id") {
        return Err(invalid(
            &location,
            "`tenant_id` is not accepted here: the tenant comes from the token",
        ));
    }
    let required_service_links = parse_required_service_links(table)?;
    let allowed_namespaces = string_list(table, "allowed_namespaces", &location)?;
    // Syntax only: whether the deployer may grant these is decided where the spec is deployed.
    plexspaces_common::validate_explicit_namespaces(&allowed_namespaces)
        .map_err(|e| invalid(&location, &format!("`allowed_namespaces`: {e}")))?;

    Ok(ApplicationSpec {
        name: app_name.to_string(),
        version: optional_str(table, "version", &location)?
            .unwrap_or_default()
            .to_string(),
        tenant_id: optional_str(table, "tenant_id", &location)?
            .unwrap_or_default()
            .to_string(),
        description: optional_str(table, "description", &location)?
            .unwrap_or_default()
            .to_string(),
        seed_nodes: string_list(table, "seed_nodes", &location)?,
        dependencies: parse_dependencies(table, app_name)?,
        start_timeout: parse_seconds(table, "start_timeout_seconds", app_name)?,
        shutdown_timeout: parse_seconds(table, "shutdown_timeout_seconds", app_name)?,
        env: parse_env(table, &location)?,
        supervisor: table
            .get("supervisor")
            .map(parse_supervisor_spec)
            .transpose()?,
        restart_policy: table
            .get("restart_policy")
            .map(|value| parse_restart_policy_table(value, app_name))
            .transpose()?,
        static_mount: parse_static_mount(table)?,
        required_service_links,
        allowed_namespaces,
        ..Default::default()
    })
}

type Table = toml::map::Map<String, toml::Value>;

fn invalid(location: &str, message: &str) -> WasmAppsLoaderError {
    WasmAppsLoaderError::Deployment(format!("{location}: {message}"))
}

/// `value` as a table whose keys are all in `allowed`; otherwise an error naming the offending
/// key and `location`.
fn checked_table<'a>(
    value: &'a toml::Value,
    allowed: &[&str],
    location: &str,
) -> Result<&'a Table, WasmAppsLoaderError> {
    let table = value
        .as_table()
        .ok_or_else(|| invalid(location, "must be a table"))?;
    match table.keys().find(|key| !allowed.contains(&key.as_str())) {
        Some(key) => Err(invalid(
            location,
            &format!("unknown key `{key}`; accepted keys: {}", allowed.join(", ")),
        )),
        None => Ok(table),
    }
}

/// A string value, or `None` when the key is absent; any other type is an error.
fn optional_str<'a>(
    table: &'a Table,
    key: &str,
    location: &str,
) -> Result<Option<&'a str>, WasmAppsLoaderError> {
    match table.get(key) {
        None => Ok(None),
        Some(value) => value
            .as_str()
            .map(Some)
            .ok_or_else(|| invalid(location, &format!("`{key}` must be a string"))),
    }
}

/// An integer within `range`, or `None` when the key is absent. Never cast: a value outside the
/// range is an error, not a wrapped number.
fn optional_int(
    table: &Table,
    key: &str,
    location: &str,
    range: std::ops::RangeInclusive<i64>,
) -> Result<Option<i64>, WasmAppsLoaderError> {
    match table.get(key) {
        None => Ok(None),
        Some(value) => match value.as_integer().filter(|n| range.contains(n)) {
            Some(n) => Ok(Some(n)),
            None => Err(invalid(
                location,
                &format!(
                    "`{key}` must be an integer between {} and {}",
                    range.start(),
                    range.end()
                ),
            )),
        },
    }
}

/// An array of strings, or empty when the key is absent.
fn string_list(
    table: &Table,
    key: &str,
    location: &str,
) -> Result<Vec<String>, WasmAppsLoaderError> {
    let Some(value) = table.get(key) else {
        return Ok(Vec::new());
    };
    value
        .as_array()
        .and_then(|values| {
            values
                .iter()
                .map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .ok_or_else(|| invalid(location, &format!("`{key}` must be an array of strings")))
}

/// `env = { KEY = "value" }`: application-level environment variables, all strings.
fn parse_env(
    table: &Table,
    location: &str,
) -> Result<std::collections::HashMap<String, String>, WasmAppsLoaderError> {
    let Some(value) = table.get("env") else {
        return Ok(Default::default());
    };
    let entries = value
        .as_table()
        .ok_or_else(|| invalid(location, "`env` must be a table of strings"))?;
    entries
        .iter()
        .map(|(name, value)| match value.as_str() {
            Some(text) => Ok((name.clone(), text.to_string())),
            None => Err(invalid(location, &format!("`env.{name}` must be a string"))),
        })
        .collect()
}

/// `[static] mount = "apps/chat"`; empty when there is no `[static]` table.
fn parse_static_mount(table: &Table) -> Result<String, WasmAppsLoaderError> {
    let Some(value) = table.get("static") else {
        return Ok(String::new());
    };
    let table = checked_table(value, STATIC_KEYS, "[static]")?;
    Ok(optional_str(table, "mount", "[static]")?
        .unwrap_or_default()
        .to_string())
}

/// `dependencies = ["db"]`: registered applications of the same tenant that must run first.
/// Anything that is not an array of strings is an error naming the application and the key: a
/// dropped dependency would start the application without what it needs.
fn parse_dependencies(table: &Table, app_name: &str) -> Result<Vec<String>, WasmAppsLoaderError> {
    let Some(value) = table.get("dependencies") else {
        return Ok(Vec::new());
    };
    let names: Option<Vec<String>> = value.as_array().and_then(|values| {
        values
            .iter()
            .map(|v| v.as_str().map(str::to_string))
            .collect()
    });
    names.ok_or_else(|| {
        WasmAppsLoaderError::Deployment(format!(
            "application '{app_name}': `dependencies` must be an array of application names"
        ))
    })
}

/// `start_timeout_seconds = 120` or `shutdown_timeout_seconds = 30`: a limit in seconds. It must
/// be a non-negative integer; the manager checks the upper bound when the application is
/// registered.
fn parse_seconds(
    table: &Table,
    key: &str,
    app_name: &str,
) -> Result<Option<prost_types::Duration>, WasmAppsLoaderError> {
    let Some(value) = table.get(key) else {
        return Ok(None);
    };
    match value.as_integer() {
        Some(seconds) if seconds >= 0 => Ok(Some(prost_types::Duration { seconds, nanos: 0 })),
        _ => Err(WasmAppsLoaderError::Deployment(format!(
            "application '{app_name}': `{key}` must be a non-negative integer"
        ))),
    }
}

/// The `[restart_policy]` table: how often the node restarts the whole application after its
/// tree failed. The manager checks the duration bounds when the application is registered.
fn parse_restart_policy_table(
    value: &toml::Value,
    app_name: &str,
) -> Result<ApplicationRestartPolicy, WasmAppsLoaderError> {
    let location = format!("application '{app_name}' [restart_policy]");
    let table = checked_table(value, RESTART_POLICY_KEYS, &location)?;
    let max_restarts = optional_int(table, "max_restarts", &location, 0..=i64::from(u32::MAX))?;
    Ok(ApplicationRestartPolicy {
        max_restarts: max_restarts.unwrap_or(0) as u32, // within 0..=u32::MAX, checked above
        window: parse_seconds(table, "window_seconds", app_name)?,
        backoff: parse_seconds(table, "backoff_seconds", app_name)?,
    })
}

/// Parses the top-level `[[required_service_links]]` tables of an application TOML.
///
/// Each table names a node-wide service link the application's actors may use through
/// `host-http.http-fetch`: `link_name` and an optional `policy_template`. These are
/// the only links the application's guests can reach, so a malformed entry is an error rather
/// than being skipped.
fn parse_required_service_links(
    parsed: &Table,
) -> Result<Vec<ApplicationServiceLinkRequirement>, WasmAppsLoaderError> {
    let Some(entries) = parsed.get("required_service_links") else {
        return Ok(Vec::new());
    };
    let entries = entries.as_array().ok_or_else(|| {
        WasmAppsLoaderError::Deployment(
            "required_service_links must be an array of tables ([[required_service_links]])"
                .to_string(),
        )
    })?;
    entries
        .iter()
        .enumerate()
        .map(|(index, entry)| {
            let entry = checked_table(
                entry,
                SERVICE_LINK_KEYS,
                &format!("required_service_links[{index}]"),
            )?;
            let link_name = entry
                .get("link_name")
                .and_then(toml::Value::as_str)
                .filter(|name| !name.is_empty())
                .ok_or_else(|| {
                    WasmAppsLoaderError::Deployment(format!(
                        "required_service_links[{index}] needs a non-empty link_name"
                    ))
                })?;
            Ok(ApplicationServiceLinkRequirement {
                link_name: link_name.to_string(),
                policy_template: entry
                    .get("policy_template")
                    .and_then(toml::Value::as_str)
                    .map(str::to_string),
            })
        })
        .collect()
}

/// Parse supervisor specification from TOML
///
/// Converts a TOML supervisor table to proto `SupervisorSpec`, including parsing children with facets.
/// Follows proto-first design: TOML → Proto structures directly.
fn parse_supervisor_spec(value: &toml::Value) -> Result<SupervisorSpec, WasmAppsLoaderError> {
    use plexspaces_proto::supervision::v1::SupervisionStrategy;

    let table = checked_table(value, SUPERVISOR_KEYS, "[supervisor]")?;
    let strategy_str = optional_str(table, "strategy", "[supervisor]")?.unwrap_or("one_for_one");

    let strategy = match strategy_str.to_lowercase().as_str() {
        "one_for_one" => SupervisionStrategy::SupervisionStrategyOneForOne,
        "one_for_all" => SupervisionStrategy::SupervisionStrategyOneForAll,
        "rest_for_one" => SupervisionStrategy::SupervisionStrategyRestForOne,
        _ => {
            return Err(unknown_choice(
                "[supervisor]",
                "strategy",
                strategy_str,
                STRATEGIES,
            ))
        }
    };

    let max_restarts = optional_int(
        table,
        "max_restarts",
        "[supervisor]",
        0..=i64::from(u32::MAX),
    )?
    .unwrap_or(10);

    let max_restart_window_secs = optional_int(
        table,
        "max_restart_window_seconds",
        "[supervisor]",
        0..=i64::from(u32::MAX),
    )?
    .unwrap_or(60);

    Ok(SupervisorSpec {
        strategy: strategy as i32,
        max_restarts: max_restarts as u32, // within 0..=u32::MAX, checked above
        max_restart_window: Some(prost_types::Duration {
            seconds: max_restart_window_secs,
            nanos: 0,
        }),
        children: parse_children(table)?,
        ..Default::default()
    })
}

/// The `[[supervisor.children]]` tables; an error names the index of the one that fails.
fn parse_children(
    supervisor: &Table,
) -> Result<Vec<plexspaces_proto::supervision::v1::ChildSpec>, WasmAppsLoaderError> {
    let Some(children) = supervisor.get("children") else {
        return Ok(Vec::new());
    };
    let children = children
        .as_array()
        .ok_or_else(|| invalid("[supervisor]", "`children` must be an array of tables"))?;
    children
        .iter()
        .enumerate()
        .map(|(idx, child)| {
            parse_child_spec(child).map_err(|e| {
                WasmAppsLoaderError::Deployment(format!(
                    "Failed to parse supervisor.children[{}]: {}. ChildSpec requires `name` and explicit `actor_type`.",
                    idx, e
                ))
            })
        })
        .collect()
}

/// The error for a value that is not one of the `accepted` names.
fn unknown_choice(location: &str, key: &str, got: &str, accepted: &[&str]) -> WasmAppsLoaderError {
    invalid(
        location,
        &format!(
            "unknown {key} `{got}`; accepted values: {}",
            accepted.join(", ")
        ),
    )
}

/// The instance name (`name`) and the behavior class (`actor_type`) of a
/// child. Both are required and non-empty; the actor type is never defaulted to the name.
fn parse_child_identity(value: &toml::Value) -> Result<(String, String), WasmAppsLoaderError> {
    let instance_name = value
        .get("name")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            WasmAppsLoaderError::Deployment(format!(
                "ChildSpec requires `name` in supervisor.children[]. Found in child: {:?}",
                value
            ))
        })?
        .to_string();

    let behavior_class = value
        .get("actor_type")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .ok_or_else(|| {
            WasmAppsLoaderError::Deployment(format!(
                "ChildSpec requires non-empty `actor_type` (behavior-class slug) in supervisor.children[]; instance name is {:?}. The instance name is never used as the actor type.",
                instance_name
            ))
        })?;
    Ok((instance_name, behavior_class))
}

/// Where the keys of a child are reported.
const CHILD_LOCATION: &str = "[[supervisor.children]]";

/// The child's `restart` policy, case-insensitive; absent means permanent, any other value that
/// is not a policy name is an error.
fn parse_restart_policy(
    table: &Table,
) -> Result<plexspaces_proto::supervision::v1::RestartPolicy, WasmAppsLoaderError> {
    use plexspaces_proto::supervision::v1::RestartPolicy;

    let name = optional_str(table, "restart", CHILD_LOCATION)?.unwrap_or("permanent");
    match name.to_lowercase().as_str() {
        "permanent" => Ok(RestartPolicy::RestartPolicyPermanent),
        "transient" => Ok(RestartPolicy::RestartPolicyTransient),
        "temporary" => Ok(RestartPolicy::RestartPolicyTemporary),
        _ => Err(unknown_choice(
            CHILD_LOCATION,
            "restart",
            name,
            RESTART_POLICIES,
        )),
    }
}

/// Parse a child spec from TOML
///
/// Converts a TOML child table to proto `ChildSpec`, including parsing facets array.
/// Follows proto-first design: TOML → Proto structures directly.
///
/// ## TOML Structure
/// ```toml
/// [[supervisor.children]]
/// name = "task-queue"
/// actor_type = "task_queue_worker"
/// role = "worker"
/// facets = [{ type = "locks", priority = 50, config = {} }]
/// ```
///
/// ## Error Handling
/// - An unknown key, an unknown `restart` value or a facet that does not parse fails the child
///   (and so the application): a skipped facet would start the actor without what it declared
fn parse_child_spec(
    value: &toml::Value,
) -> Result<plexspaces_proto::supervision::v1::ChildSpec, WasmAppsLoaderError> {
    use plexspaces_proto::common::v1::ActorIdentity;
    use plexspaces_proto::supervision::v1::ChildSpec;

    let table = checked_table(value, CHILD_KEYS, CHILD_LOCATION)?;
    let (instance_name, behavior_class) = parse_child_identity(value)?;

    // `role` is the child's declaration name within the application.
    // Default to "worker" when the config does not specify a role explicitly.
    let role = optional_str(table, "role", CHILD_LOCATION)?
        .unwrap_or("worker")
        .to_string();

    let restart = parse_restart_policy(table)?;

    // Unset stays unset: the supervisor then applies its own maximum.
    let shutdown_timeout = optional_int(
        table,
        "shutdown_timeout_seconds",
        CHILD_LOCATION,
        0..=i64::from(u32::MAX),
    )?
    .map(|seconds| prost_types::Duration { seconds, nanos: 0 });

    let facets = parse_child_facets(table)?;
    let args = parse_child_args(table)?;

    // Optional OTP-style behavior kind (GenServer, GenEvent, Workflow, etc.) for routing and logging
    let behavior_kind = optional_str(table, "behavior_kind", CHILD_LOCATION)?.map(String::from);

    Ok(ChildSpec {
        actor_identity: Some(ActorIdentity {
            name: instance_name,
            actor_type: behavior_class,
        }),
        role,
        restart: restart as i32,
        shutdown_timeout,
        facets,
        args,
        behavior_kind,
        ..Default::default()
    })
}

/// The facets of a child: an array of inline tables,
/// `facets = [{ type = "locks", priority = 50, config = {} }]`. A facet that does not parse is
/// an error naming its index.
fn parse_child_facets(
    child: &Table,
) -> Result<Vec<plexspaces_proto::common::v1::Facet>, WasmAppsLoaderError> {
    let Some(facets) = child.get("facets") else {
        return Ok(Vec::new());
    };
    let facets = facets
        .as_array()
        .ok_or_else(|| invalid(CHILD_LOCATION, "`facets` must be an array of tables"))?;
    facets
        .iter()
        .enumerate()
        .map(|(idx, facet)| {
            parse_facet_from_toml(facet)
                .map_err(|e| invalid(CHILD_LOCATION, &format!("facets[{idx}]: {e}")))
        })
        .collect()
}

/// The `args` table of a child as a string map; non-string values use their TOML text.
fn parse_child_args(
    child: &Table,
) -> Result<std::collections::HashMap<String, String>, WasmAppsLoaderError> {
    let Some(args) = child.get("args") else {
        return Ok(Default::default());
    };
    let table = args
        .as_table()
        .ok_or_else(|| invalid(CHILD_LOCATION, "`args` must be a table"))?;
    Ok(table
        .iter()
        .map(|(key, val)| {
            let text = match val {
                toml::Value::String(s) => s.clone(),
                toml::Value::Integer(i) => i.to_string(),
                toml::Value::Float(f) => f.to_string(),
                toml::Value::Boolean(b) => b.to_string(),
                other => other.to_string(),
            };
            (key.clone(), text)
        })
        .collect())
}

/// Parse a facet from TOML inline table
///
/// Converts a TOML inline table to proto `Facet` structure, matching the proto-first design.
/// This function handles the conversion from TOML's rich value types to proto's `map<string, string>` config.
///
/// ## TOML Structure
/// ```toml
/// { type = "locks", priority = 50, config = { key1 = "value1" } }
/// ```
///
/// ## Proto Alignment
/// Directly creates `plexspaces_proto::common::v1::Facet` matching the proto definition:
/// - `type` (string) → `Facet.r#type`
/// - `priority` (int32) → `Facet.priority`
/// - `config` (table) → `Facet.config` (map<string, string>)
fn parse_facet_from_toml(
    value: &toml::Value,
) -> Result<plexspaces_proto::common::v1::Facet, WasmAppsLoaderError> {
    use plexspaces_proto::common::v1::Facet;
    use std::collections::HashMap;

    let table = checked_table(value, FACET_KEYS, "facet")?;

    // Facet type is required
    let facet_type = optional_str(table, "type", "facet")?
        .ok_or_else(|| WasmAppsLoaderError::Deployment("Facet 'type' is required".to_string()))?
        .to_string();

    // Priority defaults to 50 if not specified
    let priority = optional_int(
        table,
        "priority",
        "facet",
        i64::from(i32::MIN)..=i64::from(i32::MAX),
    )?
    .unwrap_or(50) as i32; // within the i32 range, checked above

    // Parse config map: convert TOML table to proto map<string, string>
    // Proto requires all config values to be strings, so we convert TOML values to strings
    let mut config_map = HashMap::new();
    if let Some(config) = table.get("config") {
        let config_table = config
            .as_table()
            .ok_or_else(|| invalid("facet", "`config` must be a table"))?;
        for (key, val) in config_table {
            // Convert TOML value to string (proto config is map<string, string>)
            let val_str = match val {
                toml::Value::String(s) => s.clone(),
                toml::Value::Integer(i) => i.to_string(),
                toml::Value::Float(f) => f.to_string(),
                toml::Value::Boolean(b) => b.to_string(),
                toml::Value::Array(arr) => {
                    // Convert array to JSON string for complex values
                    serde_json::to_string(arr).unwrap_or_else(|_| "[]".to_string())
                }
                toml::Value::Table(t) => {
                    // Convert nested table to JSON string for complex values
                    serde_json::to_string(t).unwrap_or_else(|_| "{}".to_string())
                }
                toml::Value::Datetime(dt) => dt.to_string(),
            };
            config_map.insert(key.clone(), val_str);
        }
    }

    Ok(Facet {
        r#type: facet_type,
        config: config_map,
        priority,
        ..Default::default()
    })
}

#[cfg(feature = "wasm")]
/// What happened to one application found in the apps directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoadOutcome {
    /// Registering it failed (the text is the cause); it and the dependency group it belongs to
    /// were not started.
    RegisterFailed(String),
    /// Started by this run.
    Started,
    /// Already running (an earlier run, or a concurrent start); left alone.
    SkippedRunning,
    /// Its start failed (the text is the cause); it is cleaned up and `Failed`.
    StartFailed(String),
    /// Started by this run, then stopped again because another application of its dependency
    /// group failed.
    RolledBack,
    /// Started by this run; stopping it again failed (the text says why): it may still run.
    RollbackFailed(String),
    /// Not started; the text says why (an invalid dependency group, a failed group member).
    NotAttempted(String),
}

#[cfg(feature = "wasm")]
impl LoadOutcome {
    /// The value of the `outcome` metric label: a fixed, closed set.
    pub fn label(&self) -> &'static str {
        match self {
            LoadOutcome::RegisterFailed(_) => "register_failed",
            LoadOutcome::Started => "started",
            LoadOutcome::SkippedRunning => "skipped_running",
            LoadOutcome::StartFailed(_) => "start_failed",
            LoadOutcome::RolledBack => "rolled_back",
            LoadOutcome::RollbackFailed(_) => "rollback_failed",
            LoadOutcome::NotAttempted(_) => "not_attempted",
        }
    }

    /// Whether the application is running after the run.
    pub fn is_running(&self) -> bool {
        matches!(self, LoadOutcome::Started | LoadOutcome::SkippedRunning)
    }
}

#[cfg(feature = "wasm")]
/// One application of the apps directory and what happened to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedApp {
    /// Tenant directory the application was found in.
    pub tenant_id: String,
    /// Application id (its directory name).
    pub name: String,
    /// What happened.
    pub outcome: LoadOutcome,
}

#[cfg(feature = "wasm")]
/// The result of a run of the apps-directory loader: one entry per application found.
#[derive(Debug, Default)]
pub struct LoaderReport {
    /// The applications, registration failures first, then the batch start in report order.
    pub apps: Vec<LoadedApp>,
}

#[cfg(feature = "wasm")]
impl LoaderReport {
    /// Whether every application found is running afterwards.
    pub fn is_success(&self) -> bool {
        self.apps.iter().all(|app| app.outcome.is_running())
    }

    /// The applications that are not running afterwards as `tenant/name`, without causes. For
    /// logs only: the readiness message carries their count, never the names.
    pub fn failed_apps(&self) -> Vec<String> {
        self.apps
            .iter()
            .filter(|app| !app.outcome.is_running())
            .map(|app| format!("{}/{}", app.tenant_id, app.name))
            .collect()
    }

    /// The applications that are not running afterwards, as `tenant/name: cause` texts. For
    /// logs only: causes can carry paths and module details.
    pub fn failures(&self) -> Vec<String> {
        self.apps
            .iter()
            .filter(|app| !app.outcome.is_running())
            .map(|app| {
                let cause = match &app.outcome {
                    LoadOutcome::RegisterFailed(cause)
                    | LoadOutcome::StartFailed(cause)
                    | LoadOutcome::RollbackFailed(cause)
                    | LoadOutcome::NotAttempted(cause) => cause.as_str(),
                    _ => "rolled back",
                };
                format!("{}/{}: {}", app.tenant_id, app.name, cause)
            })
            .collect()
    }
}

#[cfg(feature = "wasm")]
/// Merges the registration failures and the batch start into one report. A group the manager
/// found invalid only because a dependency failed to register is explained by that failure.
fn loader_report(
    register_failures: Vec<(String, String, String)>,
    targets: &[(String, String)],
    start: Option<&plexspaces_application::application_manager::StartReport>,
) -> LoaderReport {
    let failed_to_register: std::collections::HashMap<(&str, &str), &str> = register_failures
        .iter()
        .map(|(tenant, name, cause)| ((tenant.as_str(), name.as_str()), cause.as_str()))
        .collect();
    // Order: registration failures, then the start report's applications in group order, then
    // the fill-ins for applications the report does not mention.
    let mut apps: Vec<LoadedApp> = register_failures
        .iter()
        .map(|(tenant, name, cause)| LoadedApp {
            tenant_id: tenant.clone(),
            name: name.clone(),
            outcome: LoadOutcome::RegisterFailed(cause.clone()),
        })
        .collect();
    for group in start.iter().flat_map(|report| report.groups.iter()) {
        for app in &group.apps {
            apps.push(LoadedApp {
                tenant_id: app.tenant_id.clone(),
                name: app.name.clone(),
                outcome: load_outcome(app, group, &failed_to_register),
            });
        }
    }
    // A batch that ended abnormally has no entry for the applications of the unfinished and
    // later groups; they were not started.
    if let Some(message) = start.and_then(|report| report.abnormal.as_ref()) {
        add_unreported_as_not_attempted(&mut apps, targets, message);
    }
    LoaderReport { apps }
}

#[cfg(feature = "wasm")]
/// The loader outcome of one application of a start report. An application of a group the
/// manager found invalid only because a dependency failed to register is explained by that
/// registration failure (`failed_to_register`, keyed by tenant and name).
fn load_outcome(
    app: &plexspaces_application::application_manager::AppStart,
    group: &plexspaces_application::application_manager::GroupReport,
    failed_to_register: &std::collections::HashMap<(&str, &str), &str>,
) -> LoadOutcome {
    use plexspaces_application::application_manager::{NotAttempted, StartOutcome};
    use plexspaces_application::ApplicationError;

    match &app.outcome {
        StartOutcome::Started => LoadOutcome::Started,
        StartOutcome::SkippedRunning => LoadOutcome::SkippedRunning,
        StartOutcome::Failed(cause) => LoadOutcome::StartFailed(cause.to_string()),
        StartOutcome::RolledBack => LoadOutcome::RolledBack,
        StartOutcome::RollbackFailed(reason) => LoadOutcome::RollbackFailed(reason.clone()),
        StartOutcome::NotAttempted(NotAttempted::GroupFailed { failed }) => {
            LoadOutcome::NotAttempted(format!("its dependency group failed at '{failed}'"))
        }
        StartOutcome::NotAttempted(NotAttempted::ShuttingDown) => {
            LoadOutcome::NotAttempted("the node is shutting down".to_string())
        }
        StartOutcome::NotAttempted(NotAttempted::InvalidGroup) => {
            LoadOutcome::NotAttempted(match &group.invalid {
                Some(ApplicationError::MissingDependency { dependency, .. })
                    if failed_to_register
                        .contains_key(&(app.tenant_id.as_str(), dependency.as_str())) =>
                {
                    format!(
                        "dependency '{dependency}' failed to register: {}",
                        failed_to_register[&(app.tenant_id.as_str(), dependency.as_str())]
                    )
                }
                Some(error) => error.to_string(),
                None => "its dependency group is invalid".to_string(),
            })
        }
    }
}

#[cfg(feature = "wasm")]
/// Adds every target that `apps` does not mention as not attempted, for `message`.
fn add_unreported_as_not_attempted(
    apps: &mut Vec<LoadedApp>,
    targets: &[(String, String)],
    message: &str,
) {
    let reported: std::collections::HashSet<(String, String)> = apps
        .iter()
        .map(|app| (app.tenant_id.clone(), app.name.clone()))
        .collect();
    for (tenant_id, name) in targets {
        if !reported.contains(&(tenant_id.clone(), name.clone())) {
            apps.push(LoadedApp {
                tenant_id: tenant_id.clone(),
                name: name.clone(),
                outcome: LoadOutcome::NotAttempted(message.to_string()),
            });
        }
    }
}

#[cfg(feature = "wasm")]
/// Deploy all WASM applications from a directory
///
/// This is the main entry point called from Node::start()
///
/// Design decision: two phases. Phase 1 registers every application found (one that is already
/// registered, as on a second run, is a start candidate and is not registered again); phase 2
/// starts the registered ones in ONE `start_many`, so the manager orders them by their
/// dependencies and the order of the directory does not matter. Each dependency group starts or
/// rolls back on its own: an application that fails to register, or whose dependency does,
/// takes only its group out of the start set (`NotAttempted` with the reason); every other
/// group starts. The result is the per-application report; the directory scan failing is the
/// only error. Rejected alternatives: deploying and starting one by one (an application can
/// start before the one it depends on) and failing the whole directory for one bad application.
pub async fn deploy_all_from_directory(
    base_path: &Path,
    service_locator: Arc<dyn ServiceLocator>,
    node_connectivity: Option<Arc<dyn plexspaces_actor::NodeConnectivity>>,
    shutdown_grace: std::time::Duration,
    metric_admission: Arc<dyn plexspaces_actor::MetricScopeAdmission>,
    durability: plexspaces_application::GuestDurability,
    wasm_runtime: Arc<plexspaces_wasm_runtime::WasmRuntime>,
    application_manager: Arc<plexspaces_application::ApplicationManagerImpl>,
) -> Result<LoaderReport, WasmAppsLoaderError> {
    let auth_enabled = !service_locator.is_auth_disabled().await;
    let apps = scan_wasm_apps_directory(base_path, auth_enabled)?;
    if apps.is_empty() {
        return Ok(LoaderReport::default());
    }

    let app_service = ApplicationServiceImpl::new(
        service_locator,
        node_connectivity,
        shutdown_grace,
        metric_admission,
    )
    .with_application_manager(application_manager)
    .with_durability(durability)
    .with_wasm_runtime(wasm_runtime);
    let mut targets = Vec::new();
    let mut register_failures = Vec::new();
    for app in apps {
        match register_wasm_app(&app_service, &app).await {
            Ok(target) => targets.push(target),
            Err(e) => {
                tracing::error!(
                    app_name = %app.name,
                    tenant_id = %app.tenant_id,
                    error = %e,
                    "Failed to register WASM application"
                );
                register_failures.push((app.tenant_id.clone(), app.name.clone(), e.to_string()));
            }
        }
    }

    let start = if targets.is_empty() {
        None
    } else {
        // An application whose registration failed is absent from `targets`: the manager sees
        // its dependents' dependency as missing and leaves only their group out.
        Some(
            app_service
                .start_registered(&targets)
                .await
                .map_err(|status| WasmAppsLoaderError::Deployment(status.message().to_string()))?,
        )
    };
    let target_keys: Vec<(String, String)> = targets
        .iter()
        .map(|(ctx, name)| (ctx.tenant_id.to_string(), name.clone()))
        .collect();
    let report = loader_report(register_failures, &target_keys, start.as_ref());
    if let Some(message) = start.as_ref().and_then(|start| start.abnormal.as_ref()) {
        tracing::error!(error = %message, "The start of the WASM applications ended abnormally");
    }
    for app in &report.apps {
        let established = !matches!(app.outcome, LoadOutcome::RegisterFailed(_));
        app_service
            .count_wasm_loader_outcome(&app.tenant_id, &app.name, app.outcome.label(), established)
            .await;
    }
    tracing::info!(
        applications = report.apps.len(),
        running = report
            .apps
            .iter()
            .filter(|app| app.outcome.is_running())
            .count(),
        "Auto-deploy of WASM applications complete"
    );
    Ok(report)
}

#[cfg(feature = "wasm")]
/// Registers a single WASM application without starting it; returns the context and name to
/// start it under. An application that is already registered (a second run) is returned as it
/// is: it is a start candidate.
async fn register_wasm_app(
    app_service: &ApplicationServiceImpl,
    app: &WasmAppInfo,
) -> Result<(plexspaces_actor::RequestContext, String), WasmAppsLoaderError> {
    use plexspaces_proto::application::v1::DeployApplicationRequest;
    use plexspaces_proto::wasm::v1::WasmModule;

    use plexspaces_actor::RequestContextExt as _;
    // tenant-source: the tenant of the application's own deploy configuration; an application id
    // is a namespace (`application_service/context.rs`), so the name is the namespace. The
    // startup loader serves no request.
    let existing =
        plexspaces_actor::RequestContext::new_without_auth(app.tenant_id.clone(), app.name.clone());
    if app_service
        .is_registered(&existing, &app.name)
        .await
        .map_err(|e| WasmAppsLoaderError::Deployment(e.to_string()))?
    {
        return Ok((existing, app.name.clone()));
    }

    // Create WasmModule
    let wasm_module = WasmModule {
        name: app.name.clone(),
        version: app.version.clone(),
        module_bytes: app.wasm_bytes.clone(),
        module_hash: String::new(), // Will be computed by server
        ..Default::default()
    };

    // Use config from file or create default
    let mut config = app.config.clone().unwrap_or_else(|| {
        plexspaces_services::create_default_application_spec(&app.name, &app.version, None)
    });
    config.tenant_id = app.tenant_id.clone();

    // Create deploy request
    let request = DeployApplicationRequest {
        request_id: ulid::Ulid::new().to_string(),
        application_id: app.name.clone(),
        version: app.version.clone(),
        wasm_module: Some(wasm_module),
        config: Some(config),
        initial_state: vec![],
    };

    // Operator path: the tenant is the directory the scan checked against the spec's tenant_id.
    // No request headers are involved, so a file cannot choose an identity.
    let ctx = app_service
        .register_wasm_deployment(&app.tenant_id, request)
        .await
        .map_err(|e| WasmAppsLoaderError::Deployment(e.to_string()))?;
    Ok((ctx, app.name.clone()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "wasm")]
    const GRACE: std::time::Duration = std::time::Duration::from_secs(25);
    use tempfile::TempDir;

    #[test]
    fn child_restart_is_case_insensitive_and_unknown_is_an_error_listing_the_values() {
        use plexspaces_proto::supervision::v1::RestartPolicy::*;
        let cases = [
            (None, RestartPolicyPermanent),
            (Some("permanent"), RestartPolicyPermanent),
            (Some("Transient"), RestartPolicyTransient),
            (Some("TEMPORARY"), RestartPolicyTemporary),
        ];
        for (restart, expected) in cases {
            let toml = match restart {
                Some(r) => format!("name = \"w\"\nactor_type = \"t\"\nrestart = \"{r}\""),
                None => "name = \"w\"\nactor_type = \"t\"".to_string(),
            };
            let child = parse_child_spec(&toml::from_str::<toml::Value>(&toml).unwrap()).unwrap();
            assert_eq!(child.restart, expected as i32, "restart = {restart:?}");
        }

        let bad = toml::from_str::<toml::Value>(
            "name = \"w\"\nactor_type = \"t\"\nrestart = \"sometimes\"",
        )
        .unwrap();
        let Err(WasmAppsLoaderError::Deployment(message)) = parse_child_spec(&bad) else {
            panic!("expected a Deployment error");
        };
        assert!(message.contains("unknown restart `sometimes`"), "{message}");
        assert!(
            message.contains("permanent, transient, temporary"),
            "{message}"
        );
    }

    #[test]
    fn child_requires_name_and_actor_type() {
        let parse = |toml: &str| parse_child_spec(&toml::from_str::<toml::Value>(toml).unwrap());

        let child = parse("name = \"w\"\nactor_type = \"t\"").unwrap();
        assert_eq!(child.actor_identity.unwrap().name, "w");

        for (toml, expected) in [
            ("actor_type = \"t\"", "requires `name`"),
            ("id = \"legacy\"\nactor_type = \"t\"", "unknown key `id`"),
            ("name = \"w\"", "requires non-empty `actor_type`"),
        ] {
            let Err(WasmAppsLoaderError::Deployment(message)) = parse(toml) else {
                panic!("expected a Deployment error for {toml}");
            };
            assert!(message.contains(expected), "{message}");
        }
    }

    #[cfg(feature = "wasm")]
    #[test]
    fn test_scan_empty_directory() {
        let temp_dir = TempDir::new().unwrap();
        let apps = scan_wasm_apps_directory(temp_dir.path(), true).unwrap();
        assert!(apps.is_empty());
    }

    #[cfg(feature = "wasm")]
    #[test]
    fn test_scan_nonexistent_directory() {
        let apps = scan_wasm_apps_directory(Path::new("/nonexistent/path"), true).unwrap();
        assert!(apps.is_empty());
    }

    #[cfg(feature = "wasm")]
    fn write_app(base: &Path, tenant: &str, app: &str, spec: Option<&str>) {
        let dir = base.join(tenant).join(app);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("app.wasm"), b"\0asm\x01\0\0\0").unwrap();
        if let Some(spec) = spec {
            std::fs::write(dir.join("app-config.toml"), spec).unwrap();
        }
    }

    #[cfg(feature = "wasm")]
    #[test]
    fn scan_tags_each_app_with_its_tenant_directory() {
        let temp_dir = TempDir::new().unwrap();
        write_app(temp_dir.path(), "acme", "chat", None);
        write_app(
            temp_dir.path(),
            "globex",
            "chat",
            Some("version = \"2.0.0\""),
        );

        let mut apps = scan_wasm_apps_directory(temp_dir.path(), true).unwrap();
        apps.sort_by(|a, b| a.tenant_id.cmp(&b.tenant_id));

        assert_eq!(apps.len(), 2);
        assert_eq!(
            (apps[0].tenant_id.as_str(), apps[0].name.as_str()),
            ("acme", "chat")
        );
        assert_eq!(
            (apps[1].tenant_id.as_str(), apps[1].name.as_str()),
            ("globex", "chat")
        );
        assert_eq!(
            apps[1].config.as_ref().unwrap().tenant_id,
            "globex",
            "a spec without tenant_id takes its directory's tenant"
        );
    }

    #[cfg(feature = "wasm")]
    #[test]
    fn scan_reads_only_app_config_toml() {
        let temp_dir = TempDir::new().unwrap();
        write_app(temp_dir.path(), "acme", "chat", Some("version = \"2.0.0\""));
        let other = temp_dir.path().join("acme").join("other");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join("app.wasm"), b"\0asm\x01\0\0\0").unwrap();
        std::fs::write(other.join("application-spec.toml"), "version = \"9.9.9\"").unwrap();

        let mut apps = scan_wasm_apps_directory(temp_dir.path(), true).unwrap();
        apps.sort_by(|a, b| a.name.cmp(&b.name));

        assert_eq!(apps[0].version, "2.0.0");
        assert!(
            apps[1].config.is_none(),
            "any other spec file name is ignored"
        );
    }

    #[cfg(feature = "wasm")]
    #[test]
    fn scan_rejects_a_spec_whose_tenant_disagrees_with_its_directory() {
        let temp_dir = TempDir::new().unwrap();
        write_app(
            temp_dir.path(),
            "acme",
            "chat",
            Some("tenant_id = \"victim\""),
        );
        write_app(temp_dir.path(), "acme", "ok", Some("tenant_id = \"acme\""));

        let apps = scan_wasm_apps_directory(temp_dir.path(), true).unwrap();

        assert_eq!(apps.len(), 1);
        assert_eq!(apps[0].name, "ok");
    }

    #[cfg(feature = "wasm")]
    #[test]
    fn scan_refuses_a_spec_over_the_cap_and_still_loads_the_other_applications() {
        let temp_dir = TempDir::new().unwrap();
        let oversize = format!("{}\n", "#".repeat(MAX_APP_FILE_BYTES as usize));
        write_app(temp_dir.path(), "acme", "big", Some(&oversize));
        write_app(temp_dir.path(), "acme", "ok", Some("version = \"2.0.0\""));

        let apps = scan_wasm_apps_directory(temp_dir.path(), true).unwrap();

        assert_eq!(apps.len(), 1);
        assert_eq!(apps[0].name, "ok");
        let Err(WasmAppsLoaderError::Deployment(message)) =
            load_wasm_app(&temp_dir.path().join("acme").join("big"), "acme", "big")
        else {
            panic!("an oversize spec must be refused");
        };
        assert!(
            message.contains("is larger than 1048576 bytes"),
            "{message}"
        );
    }

    #[cfg(feature = "wasm")]
    #[test]
    fn scan_ignores_the_flat_layout_and_invalid_names() {
        let temp_dir = TempDir::new().unwrap();
        // Old flat layout: `<app>/app.wasm` is read as a tenant directory without applications.
        let flat = temp_dir.path().join("legacy_app");
        std::fs::create_dir_all(&flat).unwrap();
        std::fs::write(flat.join("app.wasm"), b"\0asm\x01\0\0\0").unwrap();
        write_app(temp_dir.path(), "acme", "bad name", None);
        write_app(temp_dir.path(), "has space", "chat", None);

        assert!(scan_wasm_apps_directory(temp_dir.path(), true)
            .unwrap()
            .is_empty());
    }

    #[cfg(feature = "wasm")]
    #[test]
    fn scan_skips_reserved_tenants_ignoring_case_and_default_only_with_auth_on() {
        let temp_dir = TempDir::new().unwrap();
        write_app(temp_dir.path(), "SYSTEM", "chat", None);
        write_app(temp_dir.path(), "default", "chat", None);

        assert!(scan_wasm_apps_directory(temp_dir.path(), true)
            .unwrap()
            .is_empty());
        let apps = scan_wasm_apps_directory(temp_dir.path(), false).unwrap();
        assert_eq!(apps.len(), 1);
        assert_eq!(apps[0].tenant_id, "default");
    }

    #[test]
    fn test_parse_supervisor_spec() {
        use plexspaces_proto::supervision::v1::SupervisionStrategy;

        let toml_str = r#"
[supervisor]
strategy = "one_for_one"
max_restarts = 10
max_restart_window_seconds = 60

[[supervisor.children]]
name = "worker-1"
actor_type = "spec_test_worker"
role = "worker"
restart = "permanent"
"#;
        let parsed: toml::Value = toml::from_str(toml_str).unwrap();
        let supervisor = parse_supervisor_spec(parsed.get("supervisor").unwrap()).unwrap();

        assert_eq!(
            supervisor.strategy,
            SupervisionStrategy::SupervisionStrategyOneForOne as i32
        );
        assert_eq!(supervisor.max_restarts, 10);
        assert_eq!(supervisor.children.len(), 1);
        let aid = supervisor.children[0]
            .actor_identity
            .as_ref()
            .expect("actor_identity");
        assert_eq!(aid.name, "worker-1");
        assert_eq!(aid.actor_type, "spec_test_worker");
    }

    #[test]
    fn test_parse_supervisor_spec_rejects_missing_actor_type() {
        let toml_str = r#"
[supervisor]
strategy = "one_for_one"
max_restarts = 10
max_restart_window_seconds = 60

[[supervisor.children]]
name = "only-name"
role = "worker"
restart = "permanent"
"#;
        let parsed: toml::Value = toml::from_str(toml_str).unwrap();
        let err = parse_supervisor_spec(parsed.get("supervisor").unwrap()).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("actor_type"),
            "expected actor_type error, got: {msg}"
        );
    }

    #[test]
    fn test_parse_supervisor_spec_with_facets() {
        use plexspaces_proto::supervision::v1::SupervisionStrategy;

        let toml_str = r#"
[supervisor]
strategy = "one_for_one"
max_restarts = 10
max_restart_window_seconds = 60

[[supervisor.children]]
name = "task-queue"
actor_type = "task_queue_worker"
role = "worker"
restart = "permanent"
shutdown_timeout_seconds = 5
facets = [
  { type = "locks", priority = 50, config = {} }
]
"#;
        let parsed: toml::Value = toml::from_str(toml_str).unwrap();
        let supervisor = parse_supervisor_spec(parsed.get("supervisor").unwrap()).unwrap();

        assert_eq!(
            supervisor.strategy,
            SupervisionStrategy::SupervisionStrategyOneForOne as i32
        );
        assert_eq!(supervisor.max_restarts, 10);
        assert_eq!(supervisor.children.len(), 1);
        let aid = supervisor.children[0]
            .actor_identity
            .as_ref()
            .expect("actor_identity");
        assert_eq!(aid.name, "task-queue");
        assert_eq!(aid.actor_type, "task_queue_worker");

        // Verify facets were parsed
        assert_eq!(
            supervisor.children[0].facets.len(),
            1,
            "Should have 1 facet"
        );
        assert_eq!(supervisor.children[0].facets[0].r#type, "locks");
        assert_eq!(supervisor.children[0].facets[0].priority, 50);
        assert!(
            supervisor.children[0].facets[0].config.is_empty(),
            "Config should be empty map"
        );
    }

    #[test]
    fn test_parse_app_config_preserves_seed_nodes_and_args() {
        let toml_str = r#"
version = "1.0.0"
seed_nodes = ["localhost:8091", "localhost:8093"]

[supervisor]
strategy = "one_for_one"
max_restarts = 10
max_restart_window_seconds = 60

[[supervisor.children]]
name = "leader"
actor_type = "leader"
role = "leader"
restart = "permanent"
shutdown_timeout_seconds = 10
args = { role = "leader" }

[[supervisor.children]]
name = "worker"
actor_type = "worker"
role = "worker"
restart = "permanent"
shutdown_timeout_seconds = 10
args = { role = "worker" }
"#;

        let spec = parse_app_config_toml(toml_str, "heat-diffusion-rust").unwrap();

        assert_eq!(spec.name, "heat-diffusion-rust");
        assert_eq!(
            spec.seed_nodes,
            vec!["localhost:8091".to_string(), "localhost:8093".to_string()]
        );

        let supervisor = spec.supervisor.expect("supervisor should be parsed");
        assert_eq!(supervisor.children.len(), 2);
        assert_eq!(
            supervisor.children[0].args.get("role"),
            Some(&"leader".to_string())
        );
        assert_eq!(
            supervisor.children[1].args.get("role"),
            Some(&"worker".to_string())
        );
    }

    #[test]
    fn test_parse_app_config_reads_required_service_links() {
        let toml_str = r#"
version = "1.0.0"

[[required_service_links]]
link_name = "weather-api"

[[required_service_links]]
link_name = "payments-api"
policy_template = "strict"
"#;

        let spec = parse_app_config_toml(toml_str, "app").unwrap();

        assert_eq!(
            spec.required_service_links,
            vec![
                ApplicationServiceLinkRequirement {
                    link_name: "weather-api".to_string(),
                    policy_template: None,
                },
                ApplicationServiceLinkRequirement {
                    link_name: "payments-api".to_string(),
                    policy_template: Some("strict".to_string()),
                },
            ]
        );
    }

    #[test]
    fn test_parse_app_config_without_service_links_declares_none() {
        let spec = parse_app_config_toml("version = \"1.0.0\"", "app").unwrap();
        assert!(spec.required_service_links.is_empty());
    }

    #[test]
    fn test_parse_app_config_rejects_malformed_service_links() {
        const NOT_AN_ARRAY: &str =
            "required_service_links must be an array of tables ([[required_service_links]])";
        const NO_NAME: &str = "required_service_links[0] needs a non-empty link_name";
        for (bad, expected) in [
            ("required_service_links = \"weather-api\"", NOT_AN_ARRAY),
            (
                "[[required_service_links]]\ndescription = \"no name\"",
                "required_service_links[0]: unknown key `description`; \
                 accepted keys: link_name, policy_template",
            ),
            ("[[required_service_links]]\nlink_name = \"\"", NO_NAME),
            ("[[required_service_links]]\nlink_name = 7", NO_NAME),
            (
                "[[required_service_links]]\nname = \"weather-api\"",
                "required_service_links[0]: unknown key `name`; \
                 accepted keys: link_name, policy_template",
            ),
        ] {
            let result = parse_app_config_toml(bad, "app");
            assert!(
                matches!(&result, Err(WasmAppsLoaderError::Deployment(m)) if m == expected),
                "{bad:?} must be rejected as {expected:?}: {result:?}"
            );
        }
    }

    #[test]
    fn allowed_namespaces_are_read_and_default_to_none() {
        let spec = parse_app_config_toml("allowed_namespaces = [\"shared\", \"audit.v1\"]", "app")
            .unwrap();
        assert_eq!(
            spec.allowed_namespaces,
            vec!["shared".to_string(), "audit.v1".to_string()]
        );
        assert!(parse_app_config_toml("version = \"1\"", "app")
            .unwrap()
            .allowed_namespaces
            .is_empty());
        let api = parse_api_app_config_toml("allowed_namespaces = [\"shared\"]", "app").unwrap();
        assert_eq!(api.allowed_namespaces, vec!["shared".to_string()]);
    }

    #[test]
    fn a_saved_spec_with_allowed_namespaces_loads_back_with_them() {
        let dir = TempDir::new().unwrap();
        let spec = ApplicationSpec {
            name: "app".to_string(),
            version: "1.0.0".to_string(),
            allowed_namespaces: vec!["shared".to_string(), "audit".to_string()],
            ..Default::default()
        };
        plexspaces_services::wasm_file_saver::save_wasm_app_atomically(
            dir.path().to_str().unwrap(),
            "acme",
            "app",
            b"\0asm",
            &spec,
            true,
        )
        .unwrap();

        let saved = dir.path().join("acme").join("app").join("app-config.toml");
        let loaded =
            parse_app_config_toml(&std::fs::read_to_string(saved).unwrap(), "app").unwrap();

        assert_eq!(loaded.allowed_namespaces, spec.allowed_namespaces);
    }

    #[test]
    fn allowed_namespaces_refuse_the_wildcard_empty_and_bad_names() {
        let bad_name = "application 'app': `allowed_namespaces`: ";
        let bad_shape = "application 'app': `allowed_namespaces` must be an array of strings";
        for (bad, reason) in [
            ("allowed_namespaces = [\"*\"]", bad_name),
            ("allowed_namespaces = [\"\"]", bad_name),
            ("allowed_namespaces = [\"a/b\"]", bad_name),
            ("allowed_namespaces = \"shared\"", bad_shape),
            ("allowed_namespaces = [1]", bad_shape),
        ] {
            let error = parse_app_config_toml(bad, "app").unwrap_err();
            assert!(
                matches!(&error, WasmAppsLoaderError::Deployment(m) if m.starts_with(reason)),
                "{bad:?} must be rejected: {error:?}"
            );
        }
        let unknown = parse_app_config_toml("allowed_namespace = [\"x\"]", "app").unwrap_err();
        assert!(
            matches!(&unknown, WasmAppsLoaderError::Deployment(m)
                if m.starts_with("application 'app': unknown key `allowed_namespace`;")),
            "a misspelled key stays rejected: {unknown:?}"
        );
    }

    #[test]
    fn test_parse_app_config_sets_name_from_app_name() {
        let toml_str = r#"
version = "1.0.0"

[supervisor]
strategy = "one_for_one"
max_restarts = 1
"#;

        let spec = parse_app_config_toml(toml_str, "heat-diffusion-rust").unwrap();
        assert_eq!(spec.name, "heat-diffusion-rust");
    }

    // ---- the loader end to end, over a real directory, a real manager and the real service

    #[cfg(feature = "wasm")]
    struct BootNode(Arc<dyn ServiceLocator>);

    #[cfg(feature = "wasm")]
    #[async_trait::async_trait]
    impl plexspaces_application::ApplicationNode for BootNode {
        fn id(&self) -> &str {
            "boot-node"
        }
        fn listen_addr(&self) -> &str {
            "0.0.0.0:0"
        }
        fn service_locator(&self) -> Option<Arc<dyn ServiceLocator>> {
            Some(self.0.clone())
        }
    }

    /// An application the manager already knows: `deploy_all_from_directory` treats it as a
    /// start candidate (no WASM runtime is needed to register it).
    #[cfg(feature = "wasm")]
    async fn pre_register(
        manager: &plexspaces_application::ApplicationManagerImpl,
        name: &str,
        dependencies: &[&str],
    ) {
        use plexspaces_actor::RequestContextExt as _;
        let spec = ApplicationSpec {
            name: name.to_string(),
            version: "1.0.0".to_string(),
            dependencies: dependencies.iter().map(|d| d.to_string()).collect(),
            ..Default::default()
        };
        let ctx = plexspaces_actor::RequestContext::new_without_auth(
            "acme".to_string(),
            name.to_string(),
        );
        manager
            .register(
                &ctx,
                Box::new(plexspaces_application::SpecApplication::new(spec)),
            )
            .await
            .unwrap();
    }

    /// `acme/` holds a dependency pair (`db`, `web`), a cycle (`cyc-a`, `cyc-b`), an application
    /// that cannot be registered (`bad`: no WASM runtime on this node) and one that depends on it
    /// (`needs-bad`). Returns the directory, the service locator's manager and the locator.
    #[cfg(feature = "wasm")]
    async fn boot_fixture() -> (
        TempDir,
        Arc<plexspaces_application::ApplicationManagerImpl>,
        Arc<dyn ServiceLocator>,
    ) {
        let dir = TempDir::new().unwrap();
        for app in ["db", "web", "cyc-a", "cyc-b", "bad", "needs-bad"] {
            write_app(dir.path(), "acme", app, None);
        }
        // Magic and version, then a section the runtime cannot parse: the module is refused when
        // it is compiled at registration.
        std::fs::write(dir.path().join("acme/bad/app.wasm"), b"\0asm\x01\0\0\0\xff").unwrap();
        let locator = Arc::new(plexspaces_services::ServiceLocatorImpl::new());
        let manager = Arc::new(plexspaces_application::ApplicationManagerImpl::new());
        manager
            .set_node_context(Arc::new(BootNode(locator.clone())))
            .await;
        locator.register_application_manager(manager.clone()).await;
        pre_register(&manager, "db", &[]).await;
        pre_register(&manager, "web", &["db"]).await;
        pre_register(&manager, "cyc-a", &["cyc-b"]).await;
        pre_register(&manager, "cyc-b", &["cyc-a"]).await;
        pre_register(&manager, "needs-bad", &["bad"]).await;
        (dir, manager, locator)
    }

    #[cfg(feature = "wasm")]
    fn outcome_of<'a>(report: &'a LoaderReport, name: &str) -> &'a LoadOutcome {
        &report
            .apps
            .iter()
            .find(|app| app.name == name)
            .unwrap_or_else(|| panic!("{name} is reported"))
            .outcome
    }

    #[cfg(feature = "wasm")]
    #[tokio::test]
    async fn a_run_starts_the_healthy_group_and_a_second_run_changes_nothing() {
        let (dir, manager, locator) = boot_fixture().await;

        let first = deploy_all_from_directory(
            dir.path(),
            locator.clone(),
            None,
            GRACE,
            Arc::new(plexspaces_actor::NoMetricScopes),
            Default::default(),
            Arc::new(plexspaces_wasm_runtime::WasmRuntime::new().await.unwrap()),
            manager.clone(),
        )
        .await
        .unwrap();

        assert_eq!(outcome_of(&first, "db"), &LoadOutcome::Started);
        assert_eq!(outcome_of(&first, "web"), &LoadOutcome::Started);
        // A registration failure removes only its own group, with its cause as the reason.
        assert!(matches!(
            outcome_of(&first, "bad"),
            LoadOutcome::RegisterFailed(_)
        ));
        assert!(
            matches!(outcome_of(&first, "needs-bad"), LoadOutcome::NotAttempted(reason)
                if reason.contains("dependency 'bad' failed to register")),
            "{:?}",
            outcome_of(&first, "needs-bad")
        );
        // A cycle takes out its own group and names the path.
        for name in ["cyc-a", "cyc-b"] {
            assert!(
                matches!(outcome_of(&first, name), LoadOutcome::NotAttempted(reason) if reason.contains("cycle")),
                "{name}: {:?}",
                outcome_of(&first, name)
            );
        }
        assert!(!first.is_success());
        assert_eq!(first.failed_apps().len(), 4, "{:?}", first.failed_apps());

        let second = deploy_all_from_directory(
            dir.path(),
            locator,
            None,
            GRACE,
            Arc::new(plexspaces_actor::NoMetricScopes),
            Default::default(),
            Arc::new(plexspaces_wasm_runtime::WasmRuntime::new().await.unwrap()),
            manager.clone(),
        )
        .await
        .unwrap();

        // Already registered applications are start candidates, not registered again: the
        // running ones are left alone, the failing ones fail the same way.
        assert_eq!(outcome_of(&second, "db"), &LoadOutcome::SkippedRunning);
        assert_eq!(outcome_of(&second, "web"), &LoadOutcome::SkippedRunning);
        assert!(matches!(
            outcome_of(&second, "bad"),
            LoadOutcome::RegisterFailed(_)
        ));
        assert_eq!(second.failed_apps(), first.failed_apps());
        assert_eq!(
            manager.application_count().await,
            5,
            "no application was registered twice"
        );
    }

    /// Run on its own runtime, where the metrics recorder is installed.
    #[cfg(feature = "wasm")]
    #[test]
    fn each_application_is_counted_once_per_run_under_its_outcome() {
        use plexspaces_actor::test_metrics::{counter_sum, counter_totals_async};
        let totals = counter_totals_async(async {
            let (dir, manager, locator) = boot_fixture().await;
            deploy_all_from_directory(
                dir.path(),
                locator.clone(),
                None,
                GRACE,
                Arc::new(plexspaces_actor::NoMetricScopes),
                Default::default(),
                Arc::new(plexspaces_wasm_runtime::WasmRuntime::new().await.unwrap()),
                manager.clone(),
            )
            .await
            .unwrap();
            deploy_all_from_directory(
                dir.path(),
                locator,
                None,
                GRACE,
                Arc::new(plexspaces_actor::NoMetricScopes),
                Default::default(),
                Arc::new(plexspaces_wasm_runtime::WasmRuntime::new().await.unwrap()),
                manager.clone(),
            )
            .await
            .unwrap();
        });
        let count = |outcome: &str| {
            counter_sum(
                &totals,
                "plexspaces_node_wasm_apps_loader_apps_total",
                "outcome",
                outcome,
            )
        };

        assert_eq!(count("started"), 2);
        assert_eq!(count("skipped_running"), 2);
        assert_eq!(count("register_failed"), 2);
        assert_eq!(count("not_attempted"), 6);
    }

    #[cfg(feature = "wasm")]
    #[test]
    fn a_batch_that_ended_abnormally_leaves_the_unreported_applications_not_attempted() {
        use plexspaces_application::application_manager::{GroupReport, StartOutcome, StartReport};
        let report = StartReport {
            groups: vec![GroupReport {
                apps: vec![started("t", "a", StartOutcome::Started)],
                invalid: None,
            }],
            abnormal: Some("panicked".to_string()),
        };
        let targets = [
            ("t".to_string(), "a".to_string()),
            ("t".to_string(), "b".to_string()),
        ];

        let loaded = loader_report(vec![], &targets, Some(&report));

        assert_eq!(
            loaded.apps,
            [
                LoadedApp {
                    tenant_id: "t".into(),
                    name: "a".into(),
                    outcome: LoadOutcome::Started
                },
                LoadedApp {
                    tenant_id: "t".into(),
                    name: "b".into(),
                    outcome: LoadOutcome::NotAttempted("panicked".into())
                },
            ]
        );
        assert_eq!(loaded.failed_apps(), ["t/b"], "the names carry no cause");
        assert_eq!(loaded.failures(), ["t/b: panicked"]);
    }

    #[cfg(feature = "wasm")]
    fn started(
        tenant: &str,
        name: &str,
        outcome: plexspaces_application::application_manager::StartOutcome,
    ) -> plexspaces_application::application_manager::AppStart {
        plexspaces_application::application_manager::AppStart {
            tenant_id: tenant.to_string(),
            name: name.to_string(),
            outcome,
        }
    }

    #[cfg(feature = "wasm")]
    #[test]
    fn a_registration_failure_explains_the_group_that_depended_on_it_and_leaves_the_others() {
        use plexspaces_application::application_manager::{
            GroupReport, NotAttempted, StartOutcome, StartReport,
        };
        use plexspaces_application::ApplicationError;
        let report = StartReport {
            groups: vec![
                GroupReport {
                    apps: vec![started(
                        "t",
                        "web",
                        StartOutcome::NotAttempted(NotAttempted::InvalidGroup),
                    )],
                    invalid: Some(ApplicationError::MissingDependency {
                        application: "web".to_string(),
                        dependency: "db".to_string(),
                    }),
                },
                GroupReport {
                    apps: vec![started("t", "ok", StartOutcome::Started)],
                    invalid: None,
                },
            ],
            ..Default::default()
        };

        let loaded = loader_report(
            vec![("t".into(), "db".into(), "bad module".into())],
            &[],
            Some(&report),
        );

        assert_eq!(
            loaded.apps,
            [
                LoadedApp {
                    tenant_id: "t".into(),
                    name: "db".into(),
                    outcome: LoadOutcome::RegisterFailed("bad module".into())
                },
                LoadedApp {
                    tenant_id: "t".into(),
                    name: "web".into(),
                    outcome: LoadOutcome::NotAttempted(
                        "dependency 'db' failed to register: bad module".into()
                    )
                },
                LoadedApp {
                    tenant_id: "t".into(),
                    name: "ok".into(),
                    outcome: LoadOutcome::Started
                },
            ]
        );
        assert!(!loaded.is_success());
        assert_eq!(
            loaded.failures(),
            [
                "t/db: bad module",
                "t/web: dependency 'db' failed to register: bad module"
            ]
        );
    }

    #[cfg(feature = "wasm")]
    #[test]
    fn every_start_outcome_maps_to_a_loader_outcome_with_a_closed_label() {
        use plexspaces_application::application_manager::{
            GroupReport, NotAttempted, StartOutcome, StartReport,
        };
        use plexspaces_application::ApplicationError;
        let apps = vec![
            started("t", "a", StartOutcome::Started),
            started("t", "b", StartOutcome::SkippedRunning),
            started(
                "t",
                "c",
                StartOutcome::Failed(ApplicationError::StartupFailed("x".into())),
            ),
            started("t", "d", StartOutcome::RolledBack),
            started("t", "e", StartOutcome::RollbackFailed("busy".into())),
            started(
                "t",
                "f",
                StartOutcome::NotAttempted(NotAttempted::GroupFailed { failed: "c".into() }),
            ),
            started(
                "t",
                "g",
                StartOutcome::NotAttempted(NotAttempted::ShuttingDown),
            ),
        ];
        let report = StartReport {
            groups: vec![GroupReport {
                apps,
                invalid: None,
            }],
            ..Default::default()
        };

        let loaded = loader_report(vec![], &[], Some(&report));

        let labels: Vec<&str> = loaded.apps.iter().map(|app| app.outcome.label()).collect();
        assert_eq!(
            labels,
            [
                "started",
                "skipped_running",
                "start_failed",
                "rolled_back",
                "rollback_failed",
                "not_attempted",
                "not_attempted"
            ]
        );
        assert!(!loaded.is_success());
        assert!(LoaderReport {
            apps: vec![loaded.apps[0].clone(), loaded.apps[1].clone()]
        }
        .is_success());
    }

    #[cfg(feature = "wasm")]
    #[test]
    fn load_outcome_explains_each_application_that_was_not_attempted() {
        use plexspaces_application::application_manager::{
            GroupReport, NotAttempted, StartOutcome,
        };
        use plexspaces_application::ApplicationError;
        use std::collections::HashMap;

        let group = |invalid| GroupReport {
            apps: vec![],
            invalid,
        };
        let failed: HashMap<(&str, &str), &str> = HashMap::from([(("t", "db"), "bad module")]);
        let not_attempted = |reason: NotAttempted, group: &GroupReport| {
            load_outcome(
                &started("t", "web", StartOutcome::NotAttempted(reason)),
                group,
                &failed,
            )
        };

        assert_eq!(
            not_attempted(
                NotAttempted::GroupFailed {
                    failed: "db".into()
                },
                &group(None)
            ),
            LoadOutcome::NotAttempted("its dependency group failed at 'db'".into())
        );
        assert_eq!(
            not_attempted(NotAttempted::ShuttingDown, &group(None)),
            LoadOutcome::NotAttempted("the node is shutting down".into())
        );
        // An invalid group: a dependency that failed to register is explained by that failure;
        // another dependency or error keeps the manager's own message; none gets the default.
        let missing = |dependency: &str| {
            group(Some(ApplicationError::MissingDependency {
                application: "web".into(),
                dependency: dependency.into(),
            }))
        };
        assert_eq!(
            not_attempted(NotAttempted::InvalidGroup, &missing("db")),
            LoadOutcome::NotAttempted("dependency 'db' failed to register: bad module".into())
        );
        let other = missing("cache");
        let message = other.invalid.as_ref().unwrap().to_string();
        assert_eq!(
            not_attempted(NotAttempted::InvalidGroup, &other),
            LoadOutcome::NotAttempted(message)
        );
        assert_eq!(
            not_attempted(NotAttempted::InvalidGroup, &group(None)),
            LoadOutcome::NotAttempted("its dependency group is invalid".into())
        );
        // The tenant is part of the key: the same name in another tenant is not explained.
        let foreign = load_outcome(
            &started(
                "other",
                "web",
                StartOutcome::NotAttempted(NotAttempted::InvalidGroup),
            ),
            &missing("db"),
            &failed,
        );
        assert_ne!(
            foreign,
            LoadOutcome::NotAttempted("dependency 'db' failed to register: bad module".into())
        );
        assert_eq!(
            load_outcome(
                &started("t", "web", StartOutcome::RollbackFailed("busy".into())),
                &group(None),
                &failed
            ),
            LoadOutcome::RollbackFailed("busy".into())
        );
    }

    #[cfg(feature = "wasm")]
    #[test]
    fn unreported_targets_are_added_as_not_attempted_and_reported_ones_are_left_alone() {
        let target = |name: &str| ("t".to_string(), name.to_string());
        let reported = |name: &str| LoadedApp {
            tenant_id: "t".into(),
            name: name.into(),
            outcome: LoadOutcome::Started,
        };
        let not_attempted = |name: &str| LoadedApp {
            tenant_id: "t".into(),
            name: name.into(),
            outcome: LoadOutcome::NotAttempted("why".into()),
        };

        let mut none_reported = vec![];
        add_unreported_as_not_attempted(&mut none_reported, &[target("a"), target("b")], "why");
        assert_eq!(none_reported, [not_attempted("a"), not_attempted("b")]);

        let mut all_reported = vec![reported("a")];
        add_unreported_as_not_attempted(&mut all_reported, &[target("a")], "why");
        assert_eq!(all_reported, [reported("a")]);

        // The tenant is part of the identity: the same name in another tenant is still missing.
        let mut other_tenant = vec![reported("a")];
        add_unreported_as_not_attempted(
            &mut other_tenant,
            &[("u".to_string(), "a".to_string())],
            "why",
        );
        assert_eq!(other_tenant.len(), 2);
        assert_eq!(other_tenant[1].tenant_id, "u");
    }

    #[test]
    fn a_wrong_typed_dependencies_or_start_timeout_is_an_error_naming_the_application_and_key() {
        for (toml, key) in [
            ("dependencies = \"db\"\n", "dependencies"),
            ("dependencies = [\"db\", 3]\n", "dependencies"),
            ("dependencies = [[\"db\"]]\n", "dependencies"),
            ("start_timeout_seconds = \"60\"\n", "start_timeout_seconds"),
            ("start_timeout_seconds = -5\n", "start_timeout_seconds"),
            ("start_timeout_seconds = 1.5\n", "start_timeout_seconds"),
        ] {
            let result = parse_app_config_toml(toml, "web");
            assert!(
                matches!(&result, Err(WasmAppsLoaderError::Deployment(message))
                    if message.contains("'web'") && message.contains(key)),
                "{toml}: {result:?}"
            );
        }
        let spec =
            parse_app_config_toml("start_timeout_seconds = 0\ndependencies = []\n", "web").unwrap();
        assert_eq!(spec.start_timeout.map(|limit| limit.seconds), Some(0));
        assert!(spec.dependencies.is_empty());
    }

    #[test]
    fn a_restart_policy_table_is_read_and_its_absence_stays_unset() {
        let toml =
            "[restart_policy]\nmax_restarts = 3\nwindow_seconds = 120\nbackoff_seconds = 2\n";
        let spec = parse_app_config_toml(toml, "web").unwrap();
        let policy = spec.restart_policy.expect("declared");
        assert_eq!(
            (
                policy.max_restarts,
                policy.window.map(|d| d.seconds),
                policy.backoff.map(|d| d.seconds)
            ),
            (3, Some(120), Some(2))
        );
        assert!(parse_app_config_toml("version = \"1.0.0\"\n", "web")
            .unwrap()
            .restart_policy
            .is_none());
    }

    #[test]
    fn a_malformed_restart_policy_is_an_error_naming_the_application_and_key() {
        for (toml, key) in [
            ("[restart_policy]\nmax_restarts = -1\n", "max_restarts"),
            (
                "[restart_policy]\nwindow_seconds = \"60\"\n",
                "window_seconds",
            ),
            (
                "[restart_policy]\nbackoff_seconds = -2\n",
                "backoff_seconds",
            ),
            ("[restart_policy]\nmax_restart = 3\n", "max_restart"),
        ] {
            let result = parse_app_config_toml(toml, "web");
            assert!(
                matches!(&result, Err(WasmAppsLoaderError::Deployment(message))
                    if message.contains("'web'") && message.contains(key)),
                "{toml}: {result:?}"
            );
        }
    }

    #[test]
    fn test_parse_app_config_reads_dependencies() {
        let spec = parse_app_config_toml("dependencies = [\"db\", \"cache\"]\n", "web").unwrap();
        assert_eq!(spec.dependencies, ["db", "cache"]);

        let none = parse_app_config_toml("version = \"1.0.0\"\n", "web").unwrap();
        assert!(none.dependencies.is_empty());
    }

    #[test]
    fn test_parse_facet_from_toml() {
        let toml_str = r#"
type = "locks"
priority = 50
config = { key1 = "value1", key2 = "value2" }
"#;
        let parsed: toml::Value = toml::from_str(toml_str).unwrap();
        let facet = parse_facet_from_toml(&parsed).unwrap();

        assert_eq!(facet.r#type, "locks");
        assert_eq!(facet.priority, 50);
        assert_eq!(facet.config.len(), 2);
        assert_eq!(facet.config.get("key1"), Some(&"value1".to_string()));
        assert_eq!(facet.config.get("key2"), Some(&"value2".to_string()));
    }

    // A guest declares the roles that may message it in app-config.toml, as the `rbac` facet; the
    // TOML list survives the proto string map and the facet accepts it.
    #[test]
    fn an_rbac_facet_in_app_config_carries_its_roles_to_the_facet() {
        let parsed: toml::Value = toml::from_str(
            "type = \"rbac\"\nconfig = { roles = [\"operator\", \"auditor\"] }\n",
        )
        .unwrap();
        let facet = parse_facet_from_toml(&parsed).unwrap();
        let config =
            plexspaces_facet::extract_facet_config(std::slice::from_ref(&facet), "rbac").unwrap();
        let rbac = plexspaces_facet::RbacFacet::new(config).unwrap();
        assert_eq!(&**rbac.roles(), ["operator", "auditor"]);
    }

    const CHILD: &str = "[[supervisor.children]]\nname = \"w\"\nactor_type = \"t\"\n";

    fn error_of(toml: &str) -> String {
        match parse_app_config_toml(toml, "web") {
            Err(WasmAppsLoaderError::Deployment(message)) => message,
            other => panic!("expected a Deployment error for {toml:?}, got {other:?}"),
        }
    }

    #[test]
    fn a_full_file_parses_every_key() {
        let toml = format!(
            "version = \"2.0.0\"\ntenant_id = \"acme\"\ndescription = \"chat\"\n\
             seed_nodes = [\"h:1\"]\ndependencies = [\"db\"]\nstart_timeout_seconds = 120\n\
             shutdown_timeout_seconds = 30\nenv = {{ LOG = \"debug\" }}\n\
             [static]\nmount = \"apps/chat\"\n\
             [[required_service_links]]\nlink_name = \"api\"\npolicy_template = \"strict\"\n\
             [supervisor]\nstrategy = \"rest_for_one\"\nmax_restarts = 3\n\
             max_restart_window_seconds = 30\n\
             {CHILD}role = \"r\"\nrestart = \"temporary\"\nshutdown_timeout_seconds = 7\n\
             behavior_kind = \"GenServer\"\nargs = {{ a = 1 }}\n\
             facets = [{{ type = \"locks\", priority = 60, config = {{ k = \"v\" }} }}]\n"
        );

        let spec = parse_app_config_toml(&toml, "web").unwrap();

        assert_eq!(spec.version, "2.0.0");
        assert_eq!(spec.tenant_id, "acme");
        assert_eq!(spec.description, "chat");
        assert_eq!(spec.seed_nodes, ["h:1"]);
        assert_eq!(spec.dependencies, ["db"]);
        assert_eq!(spec.start_timeout.map(|d| d.seconds), Some(120));
        assert_eq!(spec.shutdown_timeout.map(|d| d.seconds), Some(30));
        assert_eq!(spec.env.get("LOG").map(String::as_str), Some("debug"));
        assert_eq!(spec.static_mount, "apps/chat");
        assert_eq!(spec.required_service_links.len(), 1);
        let supervisor = spec.supervisor.unwrap();
        assert_eq!(supervisor.max_restarts, 3);
        assert_eq!(supervisor.max_restart_window.map(|d| d.seconds), Some(30));
        let child = &supervisor.children[0];
        assert_eq!(child.role, "r");
        assert_eq!(child.shutdown_timeout.map(|d| d.seconds), Some(7));
        assert_eq!(child.behavior_kind.as_deref(), Some("GenServer"));
        assert_eq!(child.args.get("a").map(String::as_str), Some("1"));
        assert_eq!(child.facets[0].priority, 60);
    }

    #[test]
    fn a_child_without_a_shutdown_timeout_keeps_it_unset_and_an_explicit_zero_stays_zero() {
        let unset = parse_app_config_toml(&format!("[supervisor]\n{CHILD}"), "web").unwrap();
        let zero = parse_app_config_toml(
            &format!("[supervisor]\n{CHILD}shutdown_timeout_seconds = 0\n"),
            "web",
        )
        .unwrap();

        assert_eq!(unset.supervisor.unwrap().children[0].shutdown_timeout, None);
        let zero_timeout = zero.supervisor.unwrap().children[0]
            .shutdown_timeout
            .clone();
        assert_eq!(
            zero_timeout,
            Some(prost_types::Duration {
                seconds: 0,
                nanos: 0
            })
        );
    }

    #[test]
    fn an_unknown_key_is_an_error_naming_the_key_and_its_table() {
        for (toml, key, table) in [
            (
                "max_restart = 3\n".to_string(),
                "max_restart",
                "application 'web'",
            ),
            (
                "enabled = true\n".to_string(),
                "enabled",
                "application 'web'",
            ),
            (
                "[supervisor]\nmax_restart = 3\n".to_string(),
                "max_restart",
                "[supervisor]",
            ),
            (
                format!("[supervisor]\n{CHILD}restarts = 1\n"),
                "restarts",
                "[[supervisor.children]]",
            ),
            (
                format!("[supervisor]\n{CHILD}facets = [{{ type = \"a\", prio = 1 }}]\n"),
                "prio",
                "facet",
            ),
            (
                "[static]\nmounts = \"x\"\n".to_string(),
                "mounts",
                "[static]",
            ),
            (
                "[[required_service_links]]\nlink_name = \"a\"\nname = \"b\"\n".to_string(),
                "name",
                "required_service_links[0]",
            ),
        ] {
            let message = error_of(&toml);
            assert!(
                message.contains(&format!("unknown key `{key}`")),
                "{message}"
            );
            assert!(message.contains(table), "{message}");
            assert!(message.contains("accepted keys:"), "{message}");
        }
    }

    #[test]
    fn an_unknown_strategy_or_restart_is_an_error_listing_the_accepted_values() {
        let message = error_of("[supervisor]\nstrategy = \"all\"\n");
        assert!(message.contains("unknown strategy `all`"), "{message}");
        assert!(
            message.contains("one_for_one, one_for_all, rest_for_one"),
            "{message}"
        );

        let message = error_of(&format!("[supervisor]\n{CHILD}restart = \"never\"\n"));
        assert!(message.contains("supervisor.children[0]"), "{message}");
        assert!(message.contains("unknown restart `never`"), "{message}");
        assert!(
            message.contains("permanent, transient, temporary"),
            "{message}"
        );
    }

    #[test]
    fn a_bad_facet_fails_the_application_with_its_index() {
        for facets in [
            "[{ type = \"a\" }, { priority = 5 }]",
            "[{ type = \"a\", priority = \"high\" }]",
            "[{ type = \"a\", config = \"x\" }]",
            "\"locks\"",
            "[\"locks\"]",
        ] {
            let message = error_of(&format!("[supervisor]\n{CHILD}facets = {facets}\n"));
            assert!(
                message.contains("supervisor.children[0]"),
                "{facets}: {message}"
            );
            assert!(message.contains("facet"), "{facets}: {message}");
        }
        let message = error_of(&format!(
            "[supervisor]\n{CHILD}facets = [{{ type = \"a\" }}, {{ priority = 5 }}]\n"
        ));
        assert!(message.contains("facets[1]"), "{message}");
    }

    #[test]
    fn restart_numbers_are_range_checked_not_cast() {
        for (toml, key) in [
            (
                "[supervisor]\nmax_restarts = -1\n".to_string(),
                "max_restarts",
            ),
            (
                "[supervisor]\nmax_restarts = 4294967296\n".to_string(),
                "max_restarts",
            ),
            (
                "[supervisor]\nmax_restarts = \"3\"\n".to_string(),
                "max_restarts",
            ),
            (
                "[supervisor]\nmax_restart_window_seconds = -5\n".to_string(),
                "max_restart_window_seconds",
            ),
            (
                format!("[supervisor]\n{CHILD}shutdown_timeout_seconds = -1\n"),
                "shutdown_timeout_seconds",
            ),
            (
                format!(
                    "[supervisor]\n{CHILD}facets = [{{ type = \"a\", priority = 3000000000 }}]\n"
                ),
                "priority",
            ),
        ] {
            let message = error_of(&toml);
            assert!(
                message.contains(key) && message.contains("must be an integer between"),
                "{toml}: {message}"
            );
        }
        let edge =
            parse_app_config_toml("[supervisor]\nmax_restarts = 4294967295\n", "web").unwrap();
        assert_eq!(edge.supervisor.unwrap().max_restarts, u32::MAX);
    }

    #[test]
    fn description_shutdown_timeout_and_env_must_have_their_types() {
        for toml in [
            "description = 5\n",
            "shutdown_timeout_seconds = -1\n",
            "env = \"A=b\"\n",
            "env = { A = 1 }\n",
            "seed_nodes = [1]\n",
            "version = 1\n",
            "[static]\nmount = 1\n",
        ] {
            error_of(toml);
        }
        let spec =
            parse_app_config_toml("shutdown_timeout_seconds = 0\nenv = {}\n", "web").unwrap();
        assert_eq!(spec.shutdown_timeout.map(|d| d.seconds), Some(0));
        assert!(spec.env.is_empty());
    }

    #[test]
    fn the_api_entry_points_reject_tenant_id_and_the_directory_entry_honours_it() {
        let toml = "tenant_id = \"acme\"\nversion = \"1.2.3\"\n";
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("app-config.toml");
        std::fs::write(&path, toml).unwrap();

        for result in [
            parse_api_app_config_toml(toml, "web"),
            load_app_spec_file(&path, "web"),
        ] {
            let Err(WasmAppsLoaderError::Deployment(message)) = result else {
                panic!("tenant_id must be rejected");
            };
            assert!(
                message.contains("`tenant_id` is not accepted here"),
                "{message}"
            );
        }
        assert_eq!(
            parse_app_config_toml(toml, "web").unwrap().tenant_id,
            "acme"
        );
    }

    #[test]
    fn an_api_spec_has_no_tenant_and_exposes_the_files_version_or_none() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("app-config.toml");

        std::fs::write(&path, "version = \"1.2.3\"\n").unwrap();
        let versioned = load_app_spec_file(&path, "web").unwrap();
        assert_eq!(
            (versioned.tenant_id.as_str(), versioned.version.as_str()),
            ("", "1.2.3")
        );

        std::fs::write(&path, "description = \"x\"\n").unwrap();
        let unversioned = load_app_spec_file(&path, "web").unwrap();
        assert_eq!(
            unversioned.version, "",
            "absent is empty so a caller can tell"
        );
        assert_eq!(
            parse_app_config_toml("description = \"x\"\n", "web")
                .unwrap()
                .version,
            "1.0.0"
        );
    }

    #[test]
    fn the_file_loader_refuses_a_file_over_one_mebibyte_and_a_missing_file() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("app-config.toml");

        let comment = "#".repeat(MAX_APP_FILE_BYTES as usize);
        std::fs::write(&path, format!("{comment}\n")).unwrap();
        let Err(WasmAppsLoaderError::Deployment(message)) = load_app_spec_file(&path, "web") else {
            panic!("an oversize file must be refused");
        };
        assert!(
            message.contains("is larger than 1048576 bytes"),
            "{message}"
        );

        std::fs::write(&path, "#".repeat(MAX_APP_FILE_BYTES as usize)).unwrap();
        assert!(
            load_app_spec_file(&path, "web").is_ok(),
            "exactly the limit is accepted"
        );

        let missing = load_app_spec_file(&dir.path().join("absent.toml"), "web");
        assert!(
            matches!(missing, Err(WasmAppsLoaderError::Io(_))),
            "{missing:?}"
        );
    }

    #[test]
    fn every_table_accepts_each_of_its_keys_and_refuses_any_other() {
        for (table, keys) in [
            ("top level", APP_KEYS),
            ("[supervisor]", SUPERVISOR_KEYS),
            ("[restart_policy]", RESTART_POLICY_KEYS),
            ("[[supervisor.children]]", CHILD_KEYS),
            ("facet", FACET_KEYS),
            ("[static]", STATIC_KEYS),
            ("[[required_service_links]]", SERVICE_LINK_KEYS),
        ] {
            let mut all = toml::value::Table::new();
            for key in keys {
                all.insert((*key).to_string(), toml::Value::Boolean(true));
            }
            let valid = toml::Value::Table(all.clone());
            assert!(
                checked_table(&valid, keys, table).is_ok(),
                "{table} refused its own key"
            );

            all.insert("not_a_key".to_string(), toml::Value::Boolean(true));
            let invalid = toml::Value::Table(all);
            let refused = checked_table(&invalid, keys, table);
            let message = format!("{:?}", refused.expect_err("an unknown key must be refused"));
            assert!(
                message.contains("unknown key `not_a_key`"),
                "{table}: {message}"
            );
        }
    }

    #[test]
    fn the_file_loader_reads_only_regular_files_and_reports_encoding_and_size_distinctly() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("app-config.toml");

        let Err(WasmAppsLoaderError::Deployment(message)) = load_app_spec_file(dir.path(), "web")
        else {
            panic!("a directory must be refused");
        };
        assert!(message.contains("is not a regular file"), "{message}");

        std::fs::write(&path, b"description = \"\xff\"\n").unwrap();
        let Err(WasmAppsLoaderError::Deployment(message)) = load_app_spec_file(&path, "web") else {
            panic!("invalid UTF-8 must be refused");
        };
        assert!(message.contains("is not valid UTF-8"), "{message}");

        // The cap falls inside the two-byte `é`: still reported as too large, not as bad UTF-8.
        let mut cut = vec![b'#'; MAX_APP_FILE_BYTES as usize];
        cut.extend_from_slice("é".as_bytes());
        std::fs::write(&path, cut).unwrap();
        let Err(WasmAppsLoaderError::Deployment(message)) = load_app_spec_file(&path, "web") else {
            panic!("an oversize file must be refused");
        };
        assert!(
            message.contains("is larger than 1048576 bytes"),
            "{message}"
        );
    }
}
