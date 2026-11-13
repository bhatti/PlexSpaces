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

//! Configuration Manager (Viper-style)
//!
//! ## Purpose
//! Centralized configuration management with environment variable overrides.
//! Follows Go's Viper pattern: file config + env var precedence.
//!
//! ## Design Principles
//! 1. **Single source of truth**: ALL env var handling for config is done HERE
//! 2. **Env var precedence**: Environment variables always override file config
//! 3. **Type-safe helpers**: Strongly typed accessors for common config values
//! 4. **Security-first**: Secrets must come from env vars, not config files
//!
//! ## IMPORTANT
//! No other module should read PLEXSPACES_* env vars for configuration.
//! All env var handling is centralized in `initialize()` to ensure consistent
//! precedence and behavior. Other modules should only read from the
//! ReleaseSpec that has been processed by `initialize()`.
//!
//! ## Usage
//! ```rust,ignore
//! use plexspaces_common::config_manager::{get_env, initialize, ENV_NODE_ID};
//!
//! let node_id = get_env(ENV_NODE_ID);
//! initialize(&mut release_spec); // applies env overrides and defaults
//! ```

use std::env;

// ============================================================================
// Environment Variable Names
// ============================================================================

/// Node identity
pub const ENV_NODE_ID: &str = "PLEXSPACES_NODE_ID";

/// gRPC listen address (e.g., "0.0.0.0:8000")
pub const ENV_LISTEN_ADDR: &str = "PLEXSPACES_LISTEN_ADDR";

/// gRPC address advertised to other nodes
pub const ENV_GRPC_ADDRESS: &str = "PLEXSPACES_GRPC_ADDRESS";

/// Logical cluster name for node registry, placement (`from_registry`), and SWIM labels
pub const ENV_CLUSTER_NAME: &str = "PLEXSPACES_CLUSTER_NAME";

/// Default `node.cluster_name` when release config and [`ENV_CLUSTER_NAME`] are unset or empty.
pub const DEFAULT_CLUSTER_NAME: &str = "default";

/// WASM applications directory for auto-deploy
pub const ENV_WASM_APPS_DIR: &str = "PLEXSPACES_WASM_APPS_DIR";

/// Save deployed WASM applications to wasm_apps_directory (for testing only)
pub const ENV_SAVE_WASM_APPS: &str = "PLEXSPACES_SAVE_WASM_APPS";

/// Static file directories to serve over HTTP.
/// Format: "<mount_path>:<fs_path>[:<mount_path2>:<fs_path2>...]"
/// Example: "apps/chat:/opt/plexspaces/static/chat:apps/admin:/opt/plexspaces/static/admin"
pub const ENV_STATIC_DIRS: &str = "PLEXSPACES_STATIC_DIRS";

/// Base directory for PlexSpaces data (default: $HOME/plexspaces)
pub const ENV_BASE_DIR: &str = "PLEXSPACES_BASE_DIR";

/// Path to release config file (YAML)
pub const ENV_RELEASE_CONFIG_PATH: &str = "PLEXSPACES_RELEASE_CONFIG_PATH";

// ============================================================================
// Security Environment Variables
// ============================================================================

/// ES256 JWT private key as inline PEM
pub const ENV_JWT_PRIVATE_KEY: &str = "PLEXSPACES_JWT_PRIVATE_KEY";

/// Path to the ES256 JWT private key file (generated on first start if missing)
pub const ENV_JWT_PRIVATE_KEY_FILE: &str = "PLEXSPACES_JWT_PRIVATE_KEY_FILE";

/// Disable authentication (for testing only) - "1", "true", or "yes"
pub const ENV_DISABLE_AUTH: &str = "PLEXSPACES_DISABLE_AUTH";

/// Allow disabled authentication on a non-loopback bind (isolated development networks and
/// containers only) - "1", "true", or "yes"
pub const ENV_ALLOW_UNAUTHENTICATED_PUBLIC_BIND: &str = "PLEXSPACES_ALLOW_UNAUTHENTICATED_PUBLIC_BIND";

/// mTLS CA certificate path
pub const ENV_MTLS_CA_CERT: &str = "PLEXSPACES_MTLS_CA_CERT";

/// mTLS server certificate path
pub const ENV_MTLS_SERVER_CERT: &str = "PLEXSPACES_MTLS_SERVER_CERT";

/// mTLS server private key path
pub const ENV_MTLS_SERVER_KEY: &str = "PLEXSPACES_MTLS_SERVER_KEY";

/// mTLS certificate directory
pub const ENV_MTLS_CERT_DIR: &str = "PLEXSPACES_MTLS_CERT_DIR";

// ============================================================================
// Database Environment Variables
// ============================================================================

/// Shared database URL (SQLite, PostgreSQL)
pub const ENV_DATABASE_URL: &str = "PLEXSPACES_DATABASE_URL";

/// Journal database path
pub const ENV_JOURNAL_DB: &str = "PLEXSPACES_JOURNAL_DB";

/// PostgreSQL URL (for tuplespace, keyvalue, etc.)
pub const ENV_POSTGRES_URL: &str = "PLEXSPACES_POSTGRES_URL";

/// PostgreSQL table name
pub const ENV_POSTGRES_TABLE: &str = "PLEXSPACES_POSTGRES_TABLE";

/// SQLite path
pub const ENV_SQLITE_PATH: &str = "PLEXSPACES_SQLITE_PATH";

/// Redis URL
pub const ENV_REDIS_URL: &str = "PLEXSPACES_REDIS_URL";

/// Redis namespace prefix
pub const ENV_REDIS_NAMESPACE: &str = "PLEXSPACES_REDIS_NAMESPACE";

/// Connection pool size
pub const ENV_POOL_SIZE: &str = "PLEXSPACES_POOL_SIZE";

/// Node heartbeat interval in milliseconds (default: 10000)
/// Override for load tests: PLEXSPACES_HEARTBEAT_INTERVAL_MS=30000
pub const ENV_HEARTBEAT_INTERVAL_MS: &str = "PLEXSPACES_HEARTBEAT_INTERVAL_MS";

/// Default heartbeat interval in milliseconds (10 seconds)
pub const DEFAULT_HEARTBEAT_INTERVAL_MS: u64 = 10000;

// ============================================================================
// KeyValue-specific Environment Variables
// ============================================================================

/// KeyValue backend type (sqlite, postgres, redis)
/// KeyValue SQLite path
pub const ENV_KV_SQLITE_PATH: &str = "PLEXSPACES_KV_SQLITE_PATH";

/// KeyValue PostgreSQL URL
pub const ENV_KV_POSTGRES_URL: &str = "PLEXSPACES_KV_POSTGRES_URL";

/// KeyValue PostgreSQL pool size
pub const ENV_KV_POSTGRES_POOL_SIZE: &str = "PLEXSPACES_KV_POSTGRES_POOL_SIZE";

/// KeyValue Redis URL
pub const ENV_KV_REDIS_URL: &str = "PLEXSPACES_KV_REDIS_URL";

/// KeyValue Redis namespace
pub const ENV_KV_REDIS_NAMESPACE: &str = "PLEXSPACES_KV_REDIS_NAMESPACE";

// ============================================================================
// TupleSpace-specific Environment Variables
// ============================================================================

/// TupleSpace backend type (in-memory, sqlite, redis, postgres)
pub const ENV_TUPLESPACE_BACKEND: &str = "PLEXSPACES_TUPLESPACE_BACKEND";

/// TupleSpace PostgreSQL URL
pub const ENV_TUPLESPACE_POSTGRES_URL: &str = "PLEXSPACES_TUPLESPACE_POSTGRES_URL";

// ============================================================================
// AWS/Cloud Environment Variables
// ============================================================================

/// AWS region
pub const ENV_AWS_REGION: &str = "AWS_REGION";

/// DynamoDB endpoint URL (for local testing)
pub const ENV_DDB_ENDPOINT_URL: &str = "PLEXSPACES_DDB_ENDPOINT_URL";

/// DynamoDB region
pub const ENV_DDB_REGION: &str = "PLEXSPACES_DYNAMODB_REGION";

/// DynamoDB table name
pub const ENV_DDB_TABLE: &str = "PLEXSPACES_DYNAMODB_TABLE";

/// DynamoDB locks table
pub const ENV_DDB_LOCKS_TABLE: &str = "PLEXSPACES_DDB_LOCKS_TABLE";

/// SQS region
pub const ENV_SQS_REGION: &str = "PLEXSPACES_SQS_REGION";

/// SQS queue URL
pub const ENV_SQS_QUEUE_URL: &str = "PLEXSPACES_SQS_QUEUE_URL";

/// SQS queue prefix
pub const ENV_SQS_QUEUE_PREFIX: &str = "PLEXSPACES_SQS_QUEUE_PREFIX";

/// SQS endpoint URL (for local testing)
pub const ENV_SQS_ENDPOINT_URL: &str = "PLEXSPACES_SQS_ENDPOINT_URL";

/// Kafka brokers
pub const ENV_KAFKA_BROKERS: &str = "PLEXSPACES_KAFKA_BROKERS";

// ============================================================================
// Blob Storage Environment Variables
// ============================================================================

/// Blob storage backend (embedded, s3, gcs, azure)
pub const ENV_BLOB_BACKEND: &str = "BLOB_BACKEND";

/// Blob storage bucket name
pub const ENV_BLOB_BUCKET: &str = "BLOB_BUCKET";

/// Blob storage endpoint URL
pub const ENV_BLOB_ENDPOINT: &str = "BLOB_ENDPOINT";

/// Blob storage region
pub const ENV_BLOB_REGION: &str = "BLOB_REGION";

/// Blob access key ID
pub const ENV_BLOB_ACCESS_KEY_ID: &str = "BLOB_ACCESS_KEY_ID";

/// Blob secret access key
pub const ENV_BLOB_SECRET_ACCESS_KEY: &str = "BLOB_SECRET_ACCESS_KEY";

/// Blob use SSL
pub const ENV_BLOB_USE_SSL: &str = "BLOB_USE_SSL";

/// Blob prefix
pub const ENV_BLOB_PREFIX: &str = "BLOB_PREFIX";

/// GCP service account JSON
pub const ENV_GCP_SERVICE_ACCOUNT_JSON: &str = "GCP_SERVICE_ACCOUNT_JSON";

/// Azure account name
pub const ENV_AZURE_ACCOUNT_NAME: &str = "AZURE_ACCOUNT_NAME";

/// Azure account key
pub const ENV_AZURE_ACCOUNT_KEY: &str = "AZURE_ACCOUNT_KEY";

/// Embedded object store binary override
pub const ENV_EMBEDDED_OBJECT_STORE_BIN: &str = "EMBEDDED_OBJECT_STORE_BIN";

// ============================================================================
// Helper Functions
// ============================================================================

/// Get environment variable value, returning None if not set or empty
///
/// ## Arguments
/// * `key` - Environment variable name
///
/// ## Returns
/// `Some(value)` if set and non-empty, `None` otherwise
///
/// ## Example
/// ```rust,ignore
/// use plexspaces_common::config_manager::{get_env, ENV_NODE_ID};
/// if let Some(node_id) = get_env(ENV_NODE_ID) {
///     println!("Node ID: {}", node_id);
/// }
/// ```
pub fn get_env(key: &str) -> Option<String> {
    env::var(key).ok().filter(|s| !s.is_empty())
}

/// Get environment variable value with default
///
/// ## Arguments
/// * `key` - Environment variable name
/// * `default` - Default value if not set or empty
///
/// ## Returns
/// Environment variable value if set and non-empty, default otherwise
///
/// ## Example
/// ```rust,ignore
/// use plexspaces_common::config_manager::{get_env_or, ENV_LISTEN_ADDR};
/// let addr = get_env_or(ENV_LISTEN_ADDR, "0.0.0.0:8000");
/// ```
pub(crate) fn get_env_or(key: &str, default: &str) -> String {
    get_env(key).unwrap_or_else(|| default.to_string())
}

/// Resolves a setting that may come from the release config or the environment.
///
/// Design decision: a non-blank config value wins and the environment is only the fallback.
/// This is the rule of the JWT key (`resolve_jwt_key_source`) applied to the mTLS paths, so
/// every security input behaves the same way and a stale variable in the shell or image can
/// never silently replace what the release file names. Rejected alternative: environment
/// first, which suits per-deployment overrides but let a leftover variable win over a
/// reviewed file.
///
/// Returns the trimmed value, or an empty string when neither is set.
pub fn config_then_env(config_value: &str, env_var: &str) -> String {
    first_non_blank(config_value, get_env(env_var).as_deref())
}

/// The one implementation of "config first, environment as fallback": the trimmed
/// `config_value` if it has content, else the trimmed `env_value`, else empty. Shared by
/// [`config_then_env`] (reads the variable itself) and [`fill_blank`] (works on values already
/// read), so the two cannot disagree on what counts as blank.
fn first_non_blank(config_value: &str, env_value: Option<&str>) -> String {
    [Some(config_value), env_value]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|value| !value.is_empty())
        .unwrap_or_default()
        .to_string()
}

/// Get environment variable as bool (accepts "1", "true", "yes")
///
/// ## Arguments
/// * `key` - Environment variable name
///
/// ## Returns
/// `true` if set to "1", "true", or "yes" (case-insensitive), `false` otherwise
pub(crate) fn get_env_bool(key: &str) -> bool {
    get_env(key)
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true") || v.eq_ignore_ascii_case("yes"))
        .unwrap_or(false)
}

/// Get environment variable as u64
///
/// ## Arguments
/// * `key` - Environment variable name
/// * `default` - Default value if not set or not parseable
///
/// ## Returns
/// Parsed u64 value, or default if not set/parseable
pub(crate) fn get_env_u64(key: &str, default: u64) -> u64 {
    get_env(key)
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(default)
}

/// Parse PLEXSPACES_STATIC_DIRS env value into (mount_path, fs_path) pairs.
/// Format: "<mount>:<path>[:<mount2>:<path2>...]"
pub(crate) fn parse_static_dirs_env(value: Option<&str>) -> Vec<(String, String)> {
    let Some(s) = value else { return vec![] };
    let parts: Vec<&str> = s.split(':').collect();
    let mut result = Vec::new();
    let mut i = 0;
    while i + 1 < parts.len() {
        let mount = parts[i].trim();
        let path = parts[i + 1].trim();
        if !mount.is_empty() && !path.is_empty() {
            result.push((mount.to_string(), path.to_string()));
        }
        i += 2;
    }
    result
}

// ============================================================================
// EnvConfig - Typed Configuration Access
// ============================================================================

/// Typed configuration from environment variables
///
/// ## Purpose
/// Snapshot of the `PLEXSPACES_*` environment consumed by [`initialize`], so env precedence
/// is resolved in one place rather than through scattered `std::env::var` calls.
#[derive(Debug, Clone)]
pub(crate) struct EnvConfig {
    /// Node ID (from PLEXSPACES_NODE_ID)
    pub node_id: Option<String>,
    /// Listen address (from PLEXSPACES_LISTEN_ADDR)
    pub listen_addr: Option<String>,
    /// gRPC address (from PLEXSPACES_GRPC_ADDRESS)
    pub grpc_address: Option<String>,
    /// Node cluster name (from PLEXSPACES_CLUSTER_NAME)
    pub cluster_name: Option<String>,
    /// WASM apps directory (from PLEXSPACES_WASM_APPS_DIR)
    pub wasm_apps_dir: Option<String>,
    /// Save deployed WASM apps to disk (from PLEXSPACES_SAVE_WASM_APPS)
    pub save_wasm_apps: bool,
    /// Base directory (from PLEXSPACES_BASE_DIR)
    pub base_dir: Option<String>,
    /// Auth disabled flag (from PLEXSPACES_DISABLE_AUTH)
    pub auth_disabled: bool,
    /// Opt-in to disabled auth on a public bind (from PLEXSPACES_ALLOW_UNAUTHENTICATED_PUBLIC_BIND)
    pub allow_unauthenticated_public_bind: bool,
    /// Database URL (from PLEXSPACES_DATABASE_URL)
    pub database_url: Option<String>,
    /// Redis URL (from PLEXSPACES_REDIS_URL)
    pub redis_url: Option<String>,
    /// mTLS cert directory (from PLEXSPACES_MTLS_CERT_DIR)
    pub mtls_cert_dir: Option<String>,
    /// mTLS CA cert path (from PLEXSPACES_MTLS_CA_CERT)
    pub mtls_ca_cert: Option<String>,
    /// mTLS server cert path (from PLEXSPACES_MTLS_SERVER_CERT)
    pub mtls_server_cert: Option<String>,
    /// mTLS server key path (from PLEXSPACES_MTLS_SERVER_KEY)
    pub mtls_server_key: Option<String>,
    /// Static dirs from PLEXSPACES_STATIC_DIRS (parsed into mount/fs pairs)
    pub static_dirs: Vec<(String, String)>,
    /// Node heartbeat interval in milliseconds (from PLEXSPACES_HEARTBEAT_INTERVAL_MS)
    pub heartbeat_interval_ms: u64,
}

impl EnvConfig {
    /// Load configuration from environment variables
    pub fn from_env() -> Self {
        Self {
            node_id: get_env(ENV_NODE_ID),
            listen_addr: get_env(ENV_LISTEN_ADDR),
            grpc_address: get_env(ENV_GRPC_ADDRESS),
            cluster_name: get_env(ENV_CLUSTER_NAME),
            wasm_apps_dir: get_env(ENV_WASM_APPS_DIR),
            save_wasm_apps: get_env_bool(ENV_SAVE_WASM_APPS),
            base_dir: get_env(ENV_BASE_DIR),
            auth_disabled: get_env_bool(ENV_DISABLE_AUTH),
            allow_unauthenticated_public_bind: get_env_bool(ENV_ALLOW_UNAUTHENTICATED_PUBLIC_BIND),
            database_url: get_env(ENV_DATABASE_URL),
            redis_url: get_env(ENV_REDIS_URL),
            mtls_cert_dir: get_env(ENV_MTLS_CERT_DIR),
            mtls_ca_cert: get_env(ENV_MTLS_CA_CERT),
            mtls_server_cert: get_env(ENV_MTLS_SERVER_CERT),
            mtls_server_key: get_env(ENV_MTLS_SERVER_KEY),
            static_dirs: parse_static_dirs_env(get_env(ENV_STATIC_DIRS).as_deref()),
            heartbeat_interval_ms: get_env_u64(ENV_HEARTBEAT_INTERVAL_MS, DEFAULT_HEARTBEAT_INTERVAL_MS),
        }
    }

}

impl Default for EnvConfig {
    fn default() -> Self {
        Self::from_env()
    }
}

// ============================================================================
// ReleaseSpec Initialization and Validation
// ============================================================================

/// Get the default base directory for PlexSpaces data.
/// Priority: env var > home_dir/plexspaces > /tmp/plexspaces
pub fn get_default_base_dir() -> String {
    if let Some(base_dir) = get_env(ENV_BASE_DIR) {
        return base_dir;
    }

    if let Some(home) = dirs::home_dir() {
        return home.join("plexspaces").to_string_lossy().to_string();
    }

    "/tmp/plexspaces".to_string()
}

/// Default shared SQLite database URL rooted under the runtime base directory.
pub fn default_shared_db_url(base_dir: &str) -> String {
    format!("sqlite://{}/db/plexspaces.db?mode=rwc", base_dir)
}

/// Mask sensitive parts of a database URL for logging and error messages
pub fn mask_db_url(url: &str) -> String {
    // Mask password in URLs like postgres://user:password@host/db
    if let Some(at_pos) = url.find('@') {
        if let Some(colon_pos) = url[..at_pos].rfind(':') {
            let scheme_end = url.find("://").map(|p| p + 3).unwrap_or(0);
            if colon_pos > scheme_end {
                return format!("{}****{}", &url[..colon_pos + 1], &url[at_pos..]);
            }
        }
    }
    url.to_string()
}

/// Initialize and validate ReleaseSpec configuration
///
/// ## Purpose
/// This is the ONLY place where PLEXSPACES_* environment variables are read
/// for configuration. All other modules should read from the ReleaseSpec
/// that has been processed by this function.
///
/// ## Priority (highest to lowest)
/// 1. Environment variables (always override)
/// 2. Config file values
/// 3. Defaults
///
/// ## What it does
/// 1. Apply environment variable overrides (env vars take precedence)
/// 2. Set defaults for base_dir, wasm_apps_directory
/// 3. Set defaults for db (shared database config)
/// 4. Set defaults for channel_provider and mailbox_provider
/// 5. Log the resolved configuration
///
/// ## Environment Variable Overrides
/// - `PLEXSPACES_NODE_ID` → `spec.node.id`
/// - `PLEXSPACES_LISTEN_ADDR` → `spec.node.listen_addr`
/// - `PLEXSPACES_CLUSTER_NAME` → `spec.node.cluster_name` (if non-empty)
/// - If `spec.node.cluster_name` is still empty after file + env, it becomes [`DEFAULT_CLUSTER_NAME`]
/// - `PLEXSPACES_GRPC_ADDRESS` → `spec.runtime.grpc.address`
/// - `PLEXSPACES_BASE_DIR` → `spec.runtime.base_dir`
/// - `PLEXSPACES_WASM_APPS_DIR` → `spec.runtime.wasm_apps_directory`
/// - `PLEXSPACES_DATABASE_URL` → `spec.runtime.db.connection_string`
/// - `PLEXSPACES_DISABLE_AUTH` → `spec.runtime.security.disable_auth`
/// - `PLEXSPACES_MTLS_*` → mTLS certificate paths, only where the release config leaves them
///   blank (config first, like the JWT key)
/// - `PLEXSPACES_STATIC_DIRS` → `spec.runtime.static_dirs` (format: `<mount>:<path>[:<mount2>:<path2>...]`)
///
/// ## Arguments
/// * `spec` - ReleaseSpec to initialize in-place
pub fn initialize(spec: &mut plexspaces_proto::node::v1::ReleaseSpec) {
    initialize_with(spec, EnvConfig::from_env());
}

/// Like [`initialize`], but `node_id` (an explicit caller choice such as the CLI `--node-id`
/// flag) takes precedence over `PLEXSPACES_NODE_ID`.
///
/// Design decision: the caller's identity travels as an argument instead of being written back
/// into the process environment, so concurrent or repeated initializations cannot see each
/// other's ids and the environment stays an operator input only.
pub fn initialize_with_node_id(spec: &mut plexspaces_proto::node::v1::ReleaseSpec, node_id: &str) {
    let mut config = EnvConfig::from_env();
    config.node_id = Some(node_id.to_string());
    initialize_with(spec, config);
}

fn initialize_with(spec: &mut plexspaces_proto::node::v1::ReleaseSpec, config: EnvConfig) {
    let has_seed_nodes = spec
        .node
        .as_ref()
        .is_some_and(|node| !node.cluster_seed_nodes.is_empty());
    let runtime = spec
        .runtime
        .get_or_insert_with(plexspaces_proto::node::v1::RuntimeConfig::default);
    let paths = apply_storage_paths(runtime, &config);
    create_directories(&paths);
    apply_runtime_overrides(runtime, &config);
    apply_provider_defaults(runtime, &config, &paths.db_url);
    warn_on_node_local_stores(runtime, has_seed_nodes);

    if let Some(node) = spec.node.as_mut() {
        apply_node_overrides(node, &config);
    }

    if let Some(security) = runtime.security.as_mut() {
        apply_security_overrides(security, &config);
    }

    log_resolved(runtime, &paths);
}

/// Directories and database URL every other setting is derived from.
struct StoragePaths {
    base_dir: String,
    wasm_apps_dir: String,
    db_url: String,
}

impl StoragePaths {
    fn db_dir(&self) -> String {
        format!("{}/db", self.base_dir)
    }
}

/// Precedence shared by path and URL settings: non-empty env value, then non-empty spec value,
/// then the computed default.
fn env_then_spec(
    env_value: Option<&str>,
    spec_value: &str,
    default: impl FnOnce() -> String,
) -> String {
    env_value
        .filter(|v| !v.is_empty())
        .or(Some(spec_value).filter(|v| !v.is_empty()))
        .map(str::to_string)
        .unwrap_or_else(default)
}

/// Resolves base_dir, wasm_apps_directory and the shared database config, writing them back to
/// `runtime`.
fn apply_storage_paths(
    runtime: &mut plexspaces_proto::node::v1::RuntimeConfig,
    config: &EnvConfig,
) -> StoragePaths {
    let base_dir = env_then_spec(
        config.base_dir.as_deref(),
        &runtime.base_dir,
        get_default_base_dir,
    );
    runtime.base_dir = base_dir.clone();

    let wasm_apps_dir = env_then_spec(
        config.wasm_apps_dir.as_deref(),
        &runtime.wasm_apps_directory,
        || format!("{}/apps", base_dir),
    );
    runtime.wasm_apps_directory = wasm_apps_dir.clone();

    let spec_db_url = runtime
        .db
        .as_ref()
        .map_or("", |db| db.connection_string.as_str());
    let db_url = env_then_spec(config.database_url.as_deref(), spec_db_url, || {
        default_shared_db_url(&base_dir)
    });
    let db = runtime.db.get_or_insert_with(Default::default);
    db.connection_string = db_url.clone();
    if db.pool_size == 0 {
        db.pool_size = 10;
    }

    StoragePaths {
        base_dir,
        wasm_apps_dir,
        db_url,
    }
}

fn create_directories(paths: &StoragePaths) {
    if let Err(e) = std::fs::create_dir_all(&paths.base_dir) {
        tracing::warn!(base_dir = %paths.base_dir, error = %e, "Failed to create base directory");
    }
    let db_dir = paths.db_dir();
    if let Err(e) = std::fs::create_dir_all(&db_dir) {
        tracing::warn!(db_dir = %db_dir, error = %e, "Failed to create database directory");
    }
    if let Err(e) = std::fs::create_dir_all(&paths.wasm_apps_dir) {
        tracing::warn!(wasm_apps_dir = %paths.wasm_apps_dir, error = %e, "Failed to create WASM apps directory");
    }
}

/// Env overrides for runtime settings. An env value replaces the file value entirely.
fn apply_runtime_overrides(
    runtime: &mut plexspaces_proto::node::v1::RuntimeConfig,
    config: &EnvConfig,
) {
    // Saving deployed apps to disk is for testing only, so env can enable it but never clear it.
    if config.save_wasm_apps {
        runtime.save_wasm_apps = true;
    }

    if !config.static_dirs.is_empty() {
        runtime.static_dirs = config
            .static_dirs
            .iter()
            .map(|(mount, path)| plexspaces_proto::node::v1::StaticDirMount {
                mount_path: mount.clone(),
                fs_path: path.clone(),
            })
            .collect();
    }

    if let (Some(grpc_addr), Some(grpc)) = (config.grpc_address.as_ref(), runtime.grpc.as_mut()) {
        grpc.address = grpc_addr.clone();
    }
}

/// Storage families that keep their data in a node-local SQLite file.
///
/// Design decision: locks, key-value and tuplespace storage are configured separately from the
/// shared database (`*_provider` blocks), so a deployment that points `db` at a server database
/// can still leave them on SQLite files. On more than one node those files are not shared:
/// locks stop excluding across nodes and key-value and tuplespace data diverge. The node cannot
/// tell a deliberate single-node setup from a forgotten block, so a node with seed nodes (a
/// cluster) gets a warning at startup instead of a refusal, and a node without them only an
/// info note. Rejected alternative: failing the start, which would break the supported
/// "shared Postgres, one node" layout.
///
/// Empty when the shared database is itself a SQLite file (everything is node-local anyway).
fn node_local_store_families(runtime: &plexspaces_proto::node::v1::RuntimeConfig) -> Vec<&'static str> {
    use plexspaces_proto::storage::v1::storage_provider_config::Config;

    let shared_is_server_db = runtime
        .db
        .as_ref()
        .is_some_and(|db| !db.connection_string.is_empty() && !db.connection_string.starts_with("sqlite"));
    if !shared_is_server_db {
        return Vec::new();
    }
    let is_file = |location: &str| !location.is_empty() && !location.contains(":memory:");
    // The shipped config/release.yaml writes SQLite locations under the `postgres:` key (the
    // connection-string form, whose scheme picks the engine), so both shapes count.
    let sqlite_file = |provider: &Option<plexspaces_proto::storage::v1::StorageProviderConfig>| {
        match provider.as_ref().and_then(|p| p.config.as_ref()) {
            Some(Config::Sqlite(sqlite)) => is_file(&sqlite.database_path),
            Some(Config::Postgres(db)) => {
                db.connection_string.starts_with("sqlite") && is_file(&db.connection_string)
            }
            _ => false,
        }
    };
    [
        ("locks", &runtime.locks_provider),
        ("keyvalue", &runtime.keyvalue_provider),
        ("tuplespace", &runtime.tuplespace_provider),
    ]
    .into_iter()
    .filter(|(_, provider)| sqlite_file(provider))
    .map(|(family, _)| family)
    .collect()
}

/// Warns when this node belongs to a cluster (it has seed nodes) and a storage family is
/// node-local. A node without seed nodes is a single node, where node-local files are the
/// supported layout, so it only gets a neutral note (an operator who adds nodes later learns
/// what to change).
fn warn_on_node_local_stores(
    runtime: &plexspaces_proto::node::v1::RuntimeConfig,
    has_seed_nodes: bool,
) {
    let families = node_local_store_families(runtime);
    if families.is_empty() {
        return;
    }
    let families = families.join(",");
    if has_seed_nodes {
        tracing::warn!(
            families = %families,
            "Shared database is a server database but these storage families use node-local SQLite files; they are not shared with the other nodes of the cluster"
        );
    } else {
        tracing::info!(
            families = %families,
            "These storage families use node-local SQLite files next to a server shared database; they will not be shared if more nodes join"
        );
    }
}

/// Defaults for locks and channel providers: Redis when `PLEXSPACES_REDIS_URL` is set, otherwise
/// the shared database (locks) or in-memory (channels). Explicit settings are kept.
fn apply_provider_defaults(
    runtime: &mut plexspaces_proto::node::v1::RuntimeConfig,
    config: &EnvConfig,
    db_url: &str,
) {
    use plexspaces_proto::channel::v1::ChannelProvider;
    use plexspaces_proto::storage::v1::{
        storage_provider_config::Config, RedisBackendConfig, StorageProvider,
        StorageProviderConfig,
    };

    if runtime.locks_provider.is_none() {
        runtime.locks_provider = Some(if let Some(redis_url) = config.redis_url.as_ref() {
            tracing::info!(
                locks_provider = "Redis",
                "Locks provider set to Redis (from PLEXSPACES_REDIS_URL)"
            );
            StorageProviderConfig {
                provider: StorageProvider::StorageProviderRedis as i32,
                config: Some(Config::Redis(RedisBackendConfig {
                    url: redis_url.clone(),
                    ..Default::default()
                })),
            }
        } else {
            let provider = if db_url.starts_with("postgres") {
                StorageProvider::StorageProviderPostgres
            } else {
                StorageProvider::StorageProviderSqlite
            };
            tracing::info!(locks_provider = ?provider, "Locks provider set to shared database");
            StorageProviderConfig {
                provider: provider as i32,
                config: None,
            }
        });
    }

    if runtime.channel_provider == ChannelProvider::ChannelProviderInMemory as i32
        && config.redis_url.is_some()
    {
        runtime.channel_provider = ChannelProvider::ChannelProviderRedis as i32;
    }
}

fn apply_node_overrides(node: &mut plexspaces_proto::node::v1::NodeConfig, config: &EnvConfig) {
    if let Some(node_id) = config.node_id.as_ref() {
        node.id = node_id.clone();
    }
    if let Some(listen_addr) = config.listen_addr.as_ref() {
        node.listen_addr = listen_addr.clone();
    }
    if let Some(grpc_addr) = config.grpc_address.as_ref() {
        node.grpc_address = grpc_addr.clone();
    }
    if let Some(name) = config.cluster_name.as_ref().filter(|n| !n.is_empty()) {
        node.cluster_name = name.clone();
    }
    if node.cluster_name.is_empty() {
        node.cluster_name = DEFAULT_CLUSTER_NAME.to_string();
    }
    // Precedence: explicit env value, then a non-zero file value, then the default.
    if config.heartbeat_interval_ms != DEFAULT_HEARTBEAT_INTERVAL_MS {
        node.heartbeat_interval_ms = config.heartbeat_interval_ms;
    } else if node.heartbeat_interval_ms == 0 {
        node.heartbeat_interval_ms = DEFAULT_HEARTBEAT_INTERVAL_MS;
    }
}

fn apply_security_overrides(
    security: &mut plexspaces_proto::node::v1::SecurityConfig,
    config: &EnvConfig,
) {
    if config.auth_disabled {
        security.disable_auth = true;
    }
    if config.allow_unauthenticated_public_bind {
        security.allow_unauthenticated_public_bind = true;
    }

    // Config first, environment only fills blanks (see `config_then_env`).
    if let Some(mtls) = security.mtls.as_mut() {
        fill_blank(&mut mtls.ca_certificate_path, &config.mtls_ca_cert);
        fill_blank(&mut mtls.server_certificate_path, &config.mtls_server_cert);
        fill_blank(&mut mtls.server_key_path, &config.mtls_server_key);
        fill_blank(&mut mtls.cert_dir, &config.mtls_cert_dir);
    }
}

fn fill_blank(target: &mut String, env_value: &Option<String>) {
    *target = first_non_blank(target, env_value.as_deref());
}

fn channel_provider_name(provider: i32) -> &'static str {
    use plexspaces_proto::channel::v1::ChannelProvider;
    match ChannelProvider::try_from(provider) {
        Ok(ChannelProvider::ChannelProviderInMemory) => "IN_MEMORY",
        Ok(ChannelProvider::ChannelProviderRedis) => "REDIS",
        Ok(ChannelProvider::ChannelProviderKafka) => "KAFKA",
        Ok(ChannelProvider::ChannelProviderSqlite) => "SQLITE",
        Ok(ChannelProvider::ChannelProviderNats) => "NATS",
        Ok(ChannelProvider::ChannelProviderPostgres) => "POSTGRES",
        Ok(ChannelProvider::ChannelProviderProcessGroup) => "PROCESS_GROUP",
        Ok(ChannelProvider::ChannelProviderSqs) => "SQS",
        Ok(ChannelProvider::ChannelProviderUdp) => "UDP",
        Ok(ChannelProvider::ChannelProviderCustom) => "CUSTOM",
        Err(_) => "UNKNOWN",
    }
}

fn mailbox_provider_name(provider: i32) -> &'static str {
    use plexspaces_proto::channel::v1::ChannelProvider;
    match ChannelProvider::try_from(provider) {
        Ok(ChannelProvider::ChannelProviderInMemory) => "IN_MEMORY",
        Ok(ChannelProvider::ChannelProviderRedis) => "REDIS",
        Ok(ChannelProvider::ChannelProviderSqlite) => "SQLITE",
        Ok(ChannelProvider::ChannelProviderPostgres) => "POSTGRES",
        Ok(_) => "OTHER",
        Err(_) => "UNKNOWN",
    }
}

fn log_resolved(runtime: &plexspaces_proto::node::v1::RuntimeConfig, paths: &StoragePaths) {
    let auth_status = if runtime.security.as_ref().is_some_and(|s| s.disable_auth) {
        "disabled"
    } else {
        "enabled"
    };

    tracing::info!(
        base_dir = %paths.base_dir,
        wasm_apps_directory = %paths.wasm_apps_dir,
        db_url = %mask_db_url(&paths.db_url),
        channel_provider = %channel_provider_name(runtime.channel_provider),
        mailbox_provider = %mailbox_provider_name(runtime.mailbox_provider),
        auth = %auth_status,
        "Configuration initialized"
    );
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use serial_test::serial;
    use std::env;

    #[test]
    fn env_then_spec_prefers_env_then_spec_then_default() {
        let default = || "default".to_string();
        assert_eq!(env_then_spec(Some("env"), "spec", default), "env");
        assert_eq!(env_then_spec(Some(""), "spec", default), "spec");
        assert_eq!(env_then_spec(None, "spec", default), "spec");
        assert_eq!(env_then_spec(None, "", default), "default");
        assert_eq!(env_then_spec(Some(""), "", default), "default");
    }

    fn env_config(heartbeat_ms: u64) -> EnvConfig {
        EnvConfig {
            node_id: None,
            listen_addr: None,
            grpc_address: None,
            cluster_name: None,
            wasm_apps_dir: None,
            save_wasm_apps: false,
            base_dir: None,
            auth_disabled: false,
            allow_unauthenticated_public_bind: false,
            database_url: None,
            redis_url: None,
            mtls_cert_dir: None,
            mtls_ca_cert: None,
            mtls_server_cert: None,
            mtls_server_key: None,
            static_dirs: vec![],
            heartbeat_interval_ms: heartbeat_ms,
        }
    }

    #[test]
    fn node_heartbeat_env_wins_then_file_then_default() {
        use plexspaces_proto::node::v1::NodeConfig;
        let node = |ms| NodeConfig {
            heartbeat_interval_ms: ms,
            ..Default::default()
        };

        let mut n = node(7_000);
        apply_node_overrides(&mut n, &env_config(2_000));
        assert_eq!(n.heartbeat_interval_ms, 2_000, "explicit env wins");

        let mut n = node(7_000);
        apply_node_overrides(&mut n, &env_config(DEFAULT_HEARTBEAT_INTERVAL_MS));
        assert_eq!(n.heartbeat_interval_ms, 7_000, "file value kept when env is default");

        let mut n = node(0);
        apply_node_overrides(&mut n, &env_config(DEFAULT_HEARTBEAT_INTERVAL_MS));
        assert_eq!(n.heartbeat_interval_ms, DEFAULT_HEARTBEAT_INTERVAL_MS, "zero gets default");
    }

    #[test]
    fn node_overrides_apply_env_identity_and_default_cluster_name() {
        use plexspaces_proto::node::v1::NodeConfig;
        let mut n = NodeConfig::default();
        let config = EnvConfig {
            node_id: Some("env-node".into()),
            listen_addr: Some("0.0.0.0:9".into()),
            grpc_address: Some("grpc:9".into()),
            ..env_config(DEFAULT_HEARTBEAT_INTERVAL_MS)
        };
        apply_node_overrides(&mut n, &config);
        assert_eq!(
            (n.id.as_str(), n.listen_addr.as_str(), n.grpc_address.as_str()),
            ("env-node", "0.0.0.0:9", "grpc:9")
        );
        assert_eq!(n.cluster_name, DEFAULT_CLUSTER_NAME);

        let named = EnvConfig {
            cluster_name: Some("prod".into()),
            ..env_config(DEFAULT_HEARTBEAT_INTERVAL_MS)
        };
        apply_node_overrides(&mut n, &named);
        assert_eq!(n.cluster_name, "prod");
    }

    #[test]
    fn mailbox_provider_name_reports_other_for_unlisted_providers() {
        use plexspaces_proto::channel::v1::ChannelProvider;
        assert_eq!(mailbox_provider_name(ChannelProvider::ChannelProviderKafka as i32), "OTHER");
        assert_eq!(mailbox_provider_name(ChannelProvider::ChannelProviderRedis as i32), "REDIS");
        assert_eq!(mailbox_provider_name(9_999), "UNKNOWN");
    }

    #[test]
    fn test_get_env_missing() {
        env::remove_var("TEST_MISSING_VAR_12345");
        assert!(get_env("TEST_MISSING_VAR_12345").is_none());
    }

    #[test]
    fn test_get_env_empty() {
        env::set_var("TEST_EMPTY_VAR", "");
        assert!(get_env("TEST_EMPTY_VAR").is_none());
        env::remove_var("TEST_EMPTY_VAR");
    }

    #[test]
    fn test_get_env_present() {
        env::set_var("TEST_PRESENT_VAR", "test-value");
        assert_eq!(get_env("TEST_PRESENT_VAR"), Some("test-value".to_string()));
        env::remove_var("TEST_PRESENT_VAR");
    }

    #[test]
    fn test_get_env_or_missing() {
        env::remove_var("TEST_OR_MISSING_VAR");
        assert_eq!(get_env_or("TEST_OR_MISSING_VAR", "default"), "default");
    }

    #[test]
    fn test_get_env_or_present() {
        env::set_var("TEST_OR_PRESENT_VAR", "custom");
        assert_eq!(get_env_or("TEST_OR_PRESENT_VAR", "default"), "custom");
        env::remove_var("TEST_OR_PRESENT_VAR");
    }

    #[test]
    fn test_get_env_bool() {
        env::set_var("TEST_BOOL_1", "1");
        env::set_var("TEST_BOOL_TRUE", "true");
        env::set_var("TEST_BOOL_YES", "YES");
        env::set_var("TEST_BOOL_FALSE", "false");
        env::set_var("TEST_BOOL_NO", "no");

        assert!(get_env_bool("TEST_BOOL_1"));
        assert!(get_env_bool("TEST_BOOL_TRUE"));
        assert!(get_env_bool("TEST_BOOL_YES"));
        assert!(!get_env_bool("TEST_BOOL_FALSE"));
        assert!(!get_env_bool("TEST_BOOL_NO"));
        assert!(!get_env_bool("TEST_BOOL_MISSING"));

        env::remove_var("TEST_BOOL_1");
        env::remove_var("TEST_BOOL_TRUE");
        env::remove_var("TEST_BOOL_YES");
        env::remove_var("TEST_BOOL_FALSE");
        env::remove_var("TEST_BOOL_NO");
    }

    #[test]
    #[serial]
    fn test_env_config_from_env() {
        env::set_var("PLEXSPACES_NODE_ID", "test-node");
        env::set_var("PLEXSPACES_DISABLE_AUTH", "1");

        let config = EnvConfig::from_env();
        assert_eq!(config.node_id, Some("test-node".to_string()));
        assert!(config.auth_disabled);

        env::remove_var("PLEXSPACES_NODE_ID");
        env::remove_var("PLEXSPACES_DISABLE_AUTH");
    }

    #[test]
    #[serial]
    fn the_public_bind_opt_in_comes_from_the_environment() {
        env::set_var("PLEXSPACES_ALLOW_UNAUTHENTICATED_PUBLIC_BIND", "true");
        let from_env = EnvConfig::from_env();
        env::remove_var("PLEXSPACES_ALLOW_UNAUTHENTICATED_PUBLIC_BIND");
        assert!(from_env.allow_unauthenticated_public_bind);

        let mut security = plexspaces_proto::node::v1::SecurityConfig::default();
        apply_security_overrides(&mut security, &from_env);
        assert!(security.allow_unauthenticated_public_bind);

        let mut untouched = plexspaces_proto::node::v1::SecurityConfig::default();
        apply_security_overrides(&mut untouched, &env_config(0));
        assert!(!untouched.allow_unauthenticated_public_bind);
    }

    fn sqlite_provider(path: &str) -> plexspaces_proto::storage::v1::StorageProviderConfig {
        use plexspaces_proto::storage::v1::{
            storage_provider_config::Config, SqliteBackendConfig, StorageProvider,
            StorageProviderConfig,
        };
        StorageProviderConfig {
            provider: StorageProvider::StorageProviderSqlite as i32,
            config: Some(Config::Sqlite(SqliteBackendConfig {
                database_path: path.to_string(),
                ..Default::default()
            })),
        }
    }

    fn runtime_with_db(url: &str) -> plexspaces_proto::node::v1::RuntimeConfig {
        plexspaces_proto::node::v1::RuntimeConfig {
            db: Some(plexspaces_proto::storage::v1::SharedDbConfig {
                connection_string: url.to_string(),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn a_server_shared_db_names_each_family_left_on_a_sqlite_file() {
        let mut runtime = runtime_with_db("postgres://db/plex");
        runtime.locks_provider = Some(sqlite_provider("/app/data/locks.db"));
        runtime.keyvalue_provider = Some(sqlite_provider("/app/data/keyvalue.db"));
        runtime.tuplespace_provider = Some(sqlite_provider("/app/data/tuplespace.db"));
        assert_eq!(
            node_local_store_families(&runtime),
            vec!["locks", "keyvalue", "tuplespace"]
        );

        runtime.keyvalue_provider = None;
        runtime.tuplespace_provider = Some(sqlite_provider(":memory:"));
        assert_eq!(node_local_store_families(&runtime), vec!["locks"]);
    }

    /// The shipped config/release.yaml spells its SQLite files as connection strings under
    /// `postgres:`; they are node-local all the same.
    #[test]
    fn a_sqlite_connection_string_under_the_postgres_key_counts_as_a_file() {
        use plexspaces_proto::storage::v1::{
            storage_provider_config::Config, SharedDbConfig, StorageProvider,
            StorageProviderConfig,
        };
        let by_url = |url: &str| StorageProviderConfig {
            provider: StorageProvider::StorageProviderSqlite as i32,
            config: Some(Config::Postgres(SharedDbConfig {
                connection_string: url.to_string(),
                ..Default::default()
            })),
        };
        let mut runtime = runtime_with_db("postgres://db/plex");
        runtime.locks_provider = Some(by_url("sqlite:///app/data/locks.db"));
        runtime.keyvalue_provider = Some(by_url("postgres://db/kv"));
        runtime.tuplespace_provider = Some(by_url("sqlite::memory:"));

        assert_eq!(node_local_store_families(&runtime), vec!["locks"]);
    }

    #[test]
    fn no_warning_when_the_shared_db_is_sqlite_or_no_family_uses_a_file() {
        let mut sqlite_shared = runtime_with_db("sqlite:///app/data/plexspaces.db");
        sqlite_shared.locks_provider = Some(sqlite_provider("/app/data/locks.db"));
        assert!(node_local_store_families(&sqlite_shared).is_empty());

        assert!(node_local_store_families(&runtime_with_db("postgres://db/plex")).is_empty());
        assert!(node_local_store_families(&Default::default()).is_empty());
    }

    #[test]
    fn mtls_paths_from_the_environment_only_fill_blank_config_values() {
        use plexspaces_proto::node::v1::SecurityConfig;
        use plexspaces_proto::security::v1::MtlsConfig;
        let env = EnvConfig {
            mtls_ca_cert: Some("/env/ca.crt".into()),
            mtls_server_cert: Some("/env/server.crt".into()),
            mtls_server_key: Some("/env/server.key".into()),
            mtls_cert_dir: Some("/env/certs".into()),
            ..env_config(0)
        };
        let mut security = SecurityConfig {
            mtls: Some(MtlsConfig {
                ca_certificate_path: "/config/ca.crt".into(),
                server_certificate_path: "  ".into(),
                ..Default::default()
            }),
            ..Default::default()
        };

        apply_security_overrides(&mut security, &env);

        let mtls = security.mtls.unwrap();
        assert_eq!(mtls.ca_certificate_path, "/config/ca.crt");
        assert_eq!(mtls.server_certificate_path, "/env/server.crt");
        assert_eq!(mtls.server_key_path, "/env/server.key");
        assert_eq!(mtls.cert_dir, "/env/certs");
    }

    #[test]
    #[serial]
    fn config_then_env_prefers_a_non_blank_config_value() {
        env::set_var("TEST_CONFIG_THEN_ENV", "from-env");
        let configured = config_then_env("from-config", "TEST_CONFIG_THEN_ENV");
        let blank = config_then_env("  ", "TEST_CONFIG_THEN_ENV");
        env::remove_var("TEST_CONFIG_THEN_ENV");

        assert_eq!(configured, "from-config");
        assert_eq!(blank, "from-env");
        assert_eq!(config_then_env("", "TEST_CONFIG_THEN_ENV"), "");
    }

    #[test]
    #[serial]
    fn config_then_env_returns_trimmed_values_from_either_source() {
        env::set_var("TEST_CONFIG_THEN_ENV_TRIM", "  /from/env  ");
        let from_config = config_then_env("  /from/config\n", "TEST_CONFIG_THEN_ENV_TRIM");
        let from_env = config_then_env("", "TEST_CONFIG_THEN_ENV_TRIM");
        env::set_var("TEST_CONFIG_THEN_ENV_TRIM", "   ");
        let blank_env = config_then_env("", "TEST_CONFIG_THEN_ENV_TRIM");
        env::remove_var("TEST_CONFIG_THEN_ENV_TRIM");

        assert_eq!(from_config, "/from/config");
        assert_eq!(from_env, "/from/env");
        assert_eq!(blank_env, "", "a whitespace-only variable is not a value");
    }

    #[test]
    fn fill_blank_uses_the_same_rule_as_config_then_env() {
        let env_value = Some("  /from/env ".to_string());
        let mut blank = " ".to_string();
        fill_blank(&mut blank, &env_value);
        let mut configured = " /from/config ".to_string();
        fill_blank(&mut configured, &env_value);
        let mut unset = String::new();
        fill_blank(&mut unset, &None);

        assert_eq!(blank, "/from/env");
        assert_eq!(configured, "/from/config");
        assert_eq!(unset, "");
    }

    #[test]
    #[serial]
    fn test_initialize_sets_defaults() {
        use plexspaces_proto::node::v1::ReleaseSpec;

        // Clean environment for test
        env::remove_var("PLEXSPACES_BASE_DIR");
        env::remove_var("PLEXSPACES_WASM_APPS_DIR");
        env::remove_var("PLEXSPACES_DATABASE_URL");
        env::remove_var("PLEXSPACES_NODE_ID");

        let mut spec = ReleaseSpec::default();
        initialize(&mut spec);

        // Verify runtime was created
        assert!(spec.runtime.is_some());
        let runtime = spec.runtime.as_ref().unwrap();

        // Verify base_dir is set to default (home_dir/plexspaces)
        assert!(!runtime.base_dir.is_empty());
        assert!(
            runtime.base_dir.ends_with("plexspaces") || runtime.base_dir.contains("plexspaces")
        );

        // Verify wasm_apps_directory is set
        assert!(!runtime.wasm_apps_directory.is_empty());
        assert!(runtime.wasm_apps_directory.ends_with("/apps"));

        // Verify db is configured
        assert!(runtime.db.is_some());
        let db = runtime.db.as_ref().unwrap();
        assert!(!db.connection_string.is_empty());
        assert!(db.connection_string.contains("sqlite"));
        assert!(db.pool_size > 0);
    }

    // Tests that set/remove PLEXSPACES_* env vars use #[serial] — env is process-global.

    #[test]
    #[serial]
    fn test_initialize_with_env_config() {
        use plexspaces_proto::node::v1::{NodeConfig, ReleaseSpec, RuntimeConfig};
        use plexspaces_proto::storage::v1::SharedDbConfig;

        env::remove_var(ENV_CLUSTER_NAME);

        let mut spec = ReleaseSpec {
            name: "test".to_string(),
            version: "1.0.0".to_string(),
            description: "test".to_string(),
            node: Some(NodeConfig {
                id: "config-node-id".to_string(),
                ..Default::default()
            }),
            runtime: Some(RuntimeConfig {
                base_dir: "/config/base/dir".to_string(),
                db: Some(SharedDbConfig {
                    connection_string: "postgres://localhost/test".to_string(),
                    pool_size: 5,
                    ..Default::default()
                }),
                ..Default::default()
            }),
            applications: vec![],
            env: std::collections::HashMap::new(),
            shutdown: None,
            system_applications: vec![],
        };

        // Test that initialize preserves config values when no env overrides
        // (This is safe because we don't set env vars)
        initialize(&mut spec);

        let runtime = spec.runtime.as_ref().unwrap();

        // Config file values should be preserved (no env overrides in this test)
        assert_eq!(runtime.base_dir, "/config/base/dir");
        assert_eq!(
            runtime.db.as_ref().unwrap().connection_string,
            "postgres://localhost/test"
        );
        assert_eq!(spec.node.as_ref().unwrap().id, "config-node-id");
        assert_eq!(
            spec.node.as_ref().unwrap().cluster_name,
            DEFAULT_CLUSTER_NAME,
            "empty cluster_name in file and env should default"
        );

        env::remove_var(ENV_CLUSTER_NAME);
    }

    #[test]
    #[serial]
    fn test_initialize_applies_cluster_name_from_env() {
        use plexspaces_proto::node::v1::{NodeConfig, ReleaseSpec};

        env::set_var(ENV_CLUSTER_NAME, "heat");

        let mut spec = ReleaseSpec {
            node: Some(NodeConfig {
                id: "n1".into(),
                cluster_name: String::new(),
                ..Default::default()
            }),
            ..Default::default()
        };

        initialize(&mut spec);

        assert_eq!(
            spec.node.as_ref().unwrap().cluster_name,
            "heat",
            "PLEXSPACES_CLUSTER_NAME should override spec.node.cluster_name"
        );

        env::remove_var(ENV_CLUSTER_NAME);
    }

    #[test]
    #[serial]
    fn test_initialize_creates_directories() {
        use plexspaces_proto::node::v1::ReleaseSpec;
        use std::path::Path;

        // Unique path that does not exist yet (process env is shared; #[serial] avoids races).
        let parent = tempfile::tempdir().expect("temp parent dir");
        let test_base_dir = parent.path().join("plexspaces-base");
        let test_base_str = test_base_dir.to_string_lossy().to_string();
        env::set_var("PLEXSPACES_BASE_DIR", &test_base_str);

        let mut spec = ReleaseSpec::default();
        initialize(&mut spec);

        // Verify directories were created
        assert!(Path::new(&test_base_str).exists(), "base_dir should exist");
        assert!(test_base_dir.join("db").exists(), "db dir should exist");
        assert!(test_base_dir.join("apps").exists(), "apps dir should exist");

        env::remove_var("PLEXSPACES_BASE_DIR");
    }

    #[test]
    #[serial]
    fn test_initialize_security_overrides() {
        use plexspaces_proto::node::v1::{ReleaseSpec, RuntimeConfig, SecurityConfig};
        use plexspaces_proto::security::v1::JwtConfig;

        env::set_var("PLEXSPACES_DISABLE_AUTH", "1");

        let mut spec = ReleaseSpec {
            runtime: Some(RuntimeConfig {
                security: Some(SecurityConfig {
                    disable_auth: false,
                    oidc: None,
                    jwt: Some(JwtConfig {
                        enable_jwt: true,
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };

        initialize(&mut spec);

        let security = spec.runtime.as_ref().unwrap().security.as_ref().unwrap();

        // Auth should be disabled via env var
        assert!(security.disable_auth);

        // Cleanup
        env::remove_var("PLEXSPACES_DISABLE_AUTH");
    }

    #[test]
    #[serial]
    fn test_initialize_locks_provider_uses_redis_when_available() {
        use plexspaces_proto::node::v1::ReleaseSpec;
        use plexspaces_proto::storage::v1::StorageProvider;

        // Set Redis URL
        env::set_var("PLEXSPACES_REDIS_URL", "redis://localhost:6379");

        let mut spec = ReleaseSpec::default();
        initialize(&mut spec);

        // Verify locks_provider uses Redis
        let runtime = spec.runtime.as_ref().unwrap();
        assert!(
            runtime.locks_provider.is_some(),
            "locks_provider should be set"
        );

        let locks_provider = runtime.locks_provider.as_ref().unwrap();
        assert_eq!(
            locks_provider.provider,
            StorageProvider::StorageProviderRedis as i32,
            "locks_provider should use Redis when PLEXSPACES_REDIS_URL is set"
        );

        // Verify Redis config is populated
        if let Some(plexspaces_proto::storage::v1::storage_provider_config::Config::Redis(
            redis_config,
        )) = &locks_provider.config
        {
            assert_eq!(redis_config.url, "redis://localhost:6379");
        } else {
            panic!("locks_provider config should be Redis");
        }

        // Cleanup
        env::remove_var("PLEXSPACES_REDIS_URL");
    }

    #[test]
    #[serial]
    fn test_initialize_preserves_explicit_locks_provider() {
        use plexspaces_proto::node::v1::{ReleaseSpec, RuntimeConfig};
        use plexspaces_proto::storage::v1::{
            DynamoDbBackendConfig, StorageProvider, StorageProviderConfig,
        };

        // Set Redis URL (should be ignored since locks_provider is explicit)
        env::set_var("PLEXSPACES_REDIS_URL", "redis://localhost:6379");

        // Create spec with explicit DynamoDB locks_provider
        let mut spec = ReleaseSpec {
            runtime: Some(RuntimeConfig {
                locks_provider: Some(StorageProviderConfig {
                    provider: StorageProvider::StorageProviderDynamodb as i32,
                    config: Some(
                        plexspaces_proto::storage::v1::storage_provider_config::Config::Dynamodb(
                            DynamoDbBackendConfig {
                                table_prefix: "my-locks".to_string(),
                                ..Default::default()
                            },
                        ),
                    ),
                }),
                ..Default::default()
            }),
            ..Default::default()
        };

        initialize(&mut spec);

        // Verify locks_provider was NOT overridden (explicit config preserved)
        let runtime = spec.runtime.as_ref().unwrap();
        let locks_provider = runtime.locks_provider.as_ref().unwrap();
        assert_eq!(
            locks_provider.provider,
            StorageProvider::StorageProviderDynamodb as i32,
            "Explicit locks_provider should be preserved"
        );

        // Cleanup
        env::remove_var("PLEXSPACES_REDIS_URL");
    }

    #[test]
    #[serial]
    fn test_initialize_heartbeat_interval_from_env() {
        use plexspaces_proto::node::v1::{NodeConfig, ReleaseSpec};

        env::set_var(ENV_HEARTBEAT_INTERVAL_MS, "15000");

        let mut spec = ReleaseSpec {
            node: Some(NodeConfig {
                id: "n1".into(),
                heartbeat_interval_ms: 0, // unset — should be overridden by env
                ..Default::default()
            }),
            ..Default::default()
        };
        initialize(&mut spec);

        assert_eq!(
            spec.node.as_ref().unwrap().heartbeat_interval_ms,
            15000,
            "PLEXSPACES_HEARTBEAT_INTERVAL_MS should override heartbeat_interval_ms"
        );

        env::remove_var(ENV_HEARTBEAT_INTERVAL_MS);
    }

    #[test]
    #[serial]
    fn test_initialize_heartbeat_interval_default_when_unset() {
        use plexspaces_proto::node::v1::{NodeConfig, ReleaseSpec};

        env::remove_var(ENV_HEARTBEAT_INTERVAL_MS);

        let mut spec = ReleaseSpec {
            node: Some(NodeConfig {
                id: "n1".into(),
                heartbeat_interval_ms: 0, // unset
                ..Default::default()
            }),
            ..Default::default()
        };
        initialize(&mut spec);

        assert_eq!(
            spec.node.as_ref().unwrap().heartbeat_interval_ms,
            DEFAULT_HEARTBEAT_INTERVAL_MS,
            "heartbeat_interval_ms should default to DEFAULT_HEARTBEAT_INTERVAL_MS when unset"
        );
    }

    #[test]
    #[serial]
    fn test_initialize_heartbeat_interval_preserves_proto_file_value() {
        use plexspaces_proto::node::v1::{NodeConfig, ReleaseSpec};

        env::remove_var(ENV_HEARTBEAT_INTERVAL_MS);

        let mut spec = ReleaseSpec {
            node: Some(NodeConfig {
                id: "n1".into(),
                heartbeat_interval_ms: 10000, // set in proto / config file
                ..Default::default()
            }),
            ..Default::default()
        };
        initialize(&mut spec);

        assert_eq!(
            spec.node.as_ref().unwrap().heartbeat_interval_ms,
            10000,
            "heartbeat_interval_ms from proto file should be preserved when env var is unset"
        );
    }
}
