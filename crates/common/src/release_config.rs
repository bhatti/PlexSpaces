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
// but WITHOUT EVEN THE IMPLIED WARRANTY OF MERCHANTABILITY or
// FITNESS FOR A PARTICULAR PURPOSE. See the GNU Affero General Public
// License for more details.
//
// You should have received a copy of the GNU Affero General Public License
// along with PlexSpaces. If not, see <https://www.gnu.org/licenses/>.

//! Default Release Configuration Generator
//!
//! ## Purpose
//! Generates default ReleaseSpec configuration based on proto/plexspaces/v1/node/release.proto.
//! Provides sensible defaults for development and production deployments.
//!
//! ## Usage
//! ```rust
//! use plexspaces_common::release_config::create_default_release_config;
//!
//! let config = create_default_release_config(
//!     "my-cluster".to_string(),
//!     "1.0.0".to_string(),
//!     "node-1".to_string(),
//!     "0.0.0.0:8000".to_string(),
//! );
//! assert_eq!(config.node.unwrap().id, "node-1");
//! ```

use plexspaces_proto::node::v1::{
    GrpcConfig, HealthConfig, NodeConfig, ReleaseSpec, RuntimeConfig, SecurityConfig,
    ShutdownConfig,
};
use plexspaces_proto::security::v1::{JwtConfig, MtlsConfig};

use crate::config_manager::{get_env_or, ENV_MTLS_CERT_DIR};

/// Default hard bound, in seconds, of the whole node shutdown.
pub const DEFAULT_SHUTDOWN_GLOBAL_TIMEOUT_SECONDS: u64 = 30;
/// Default budget, in seconds, for stopping the applications.
pub const DEFAULT_SHUTDOWN_GRACE_PERIOD_SECONDS: u64 = 25;
/// Default cap, in seconds, on waiting for in-flight requests after NOT_SERVING.
pub const DEFAULT_SHUTDOWN_GRPC_DRAIN_TIMEOUT_SECONDS: u64 = 10;
/// Largest accepted value of any shutdown timeout, in seconds.
pub const MAX_SHUTDOWN_TIMEOUT_SECONDS: u64 = 3600;

/// `limit` capped at [`MAX_SHUTDOWN_TIMEOUT_SECONDS`]: a limit is a ceiling, not a wish to wait
/// for years, and a bounded value can always be added to an `Instant`.
pub fn bounded_shutdown_limit(limit: std::time::Duration) -> std::time::Duration {
    limit.min(std::time::Duration::from_secs(MAX_SHUTDOWN_TIMEOUT_SECONDS))
}

/// The shutdown limit a proto `Duration` states, bounded by [`bounded_shutdown_limit`]; zero stays
/// zero (the caller decides what it means). The one conversion of a declared shutdown limit, so
/// no signed field is ever cast to `u64`.
///
/// Both fields must be non-negative. Not `Duration::try_from`: prost normalizes first, and that
/// negation overflows for `i64::MIN` seconds (a panic on a value a client can send).
///
/// # Errors
/// A message when a field is negative (the proto rule is one sign across both).
pub fn shutdown_limit(limit: &prost_types::Duration) -> Result<std::time::Duration, String> {
    let (Ok(seconds), Ok(nanos)) = (u64::try_from(limit.seconds), u32::try_from(limit.nanos)) else {
        return Err(format!(
            "shutdown limit of {} s {} ns is negative or invalid",
            limit.seconds, limit.nanos
        ));
    };
    // `nanos` above a second carry into the seconds: at most 2 s on top of an `i64`, no overflow.
    Ok(bounded_shutdown_limit(std::time::Duration::new(seconds, nanos)))
}

/// The limit a proto `Duration` states: `None` when it is unset, zero, negative or has nanos of
/// another sign, otherwise bounded as in [`shutdown_limit`]. The one rule for "no limit of its
/// own" shared by the node's shutdown and undeploy.
pub fn positive_duration(limit: Option<&prost_types::Duration>) -> Option<std::time::Duration> {
    limit
        .and_then(|limit| shutdown_limit(limit).ok())
        .filter(|limit| !limit.is_zero())
}

/// Fills the unset (zero) shutdown limits with their defaults and checks the result.
///
/// Design decision: the three limits nest, `global` > `grace` and `drain`: `global` bounds the
/// whole shutdown, `grace` the application stops, `drain` the wait for in-flight requests.
/// A zero means "use the default" because a missing `shutdown:` block and a zero reach the node
/// the same way (protobuf scalars), and a literal zero limit would abandon every application
/// without trying to stop it. An inverted nesting is rejected instead of silently clamped, so
/// the file says what runs. Unset keys are NOT shrunk to fit a short `global_timeout_seconds`:
/// lowering `global` alone is an error naming the key to lower as well. The sum
/// `drain + grace` exceeding `global` is legal (a fast drain leaves time to the applications)
/// and only warned about by the node at startup.
///
/// # Errors
/// A message naming the offending key when a limit exceeds [`MAX_SHUTDOWN_TIMEOUT_SECONDS`],
/// or `grace` or `drain` exceeds `global`.
pub fn normalize_shutdown_config(config: &ShutdownConfig) -> Result<ShutdownConfig, String> {
    let or_default = |value: u64, default: u64| if value == 0 { default } else { value };
    let normalized = ShutdownConfig {
        global_timeout_seconds: or_default(
            config.global_timeout_seconds,
            DEFAULT_SHUTDOWN_GLOBAL_TIMEOUT_SECONDS,
        ),
        grace_period_seconds: or_default(
            config.grace_period_seconds,
            DEFAULT_SHUTDOWN_GRACE_PERIOD_SECONDS,
        ),
        grpc_drain_timeout_seconds: or_default(
            config.grpc_drain_timeout_seconds,
            DEFAULT_SHUTDOWN_GRPC_DRAIN_TIMEOUT_SECONDS,
        ),
    };
    let limits = [
        ("global_timeout_seconds", normalized.global_timeout_seconds),
        ("grace_period_seconds", normalized.grace_period_seconds),
        ("grpc_drain_timeout_seconds", normalized.grpc_drain_timeout_seconds),
    ];
    for (key, value) in limits {
        if value > MAX_SHUTDOWN_TIMEOUT_SECONDS {
            return Err(format!(
                "shutdown.{key} ({value}) exceeds the maximum of {MAX_SHUTDOWN_TIMEOUT_SECONDS} seconds"
            ));
        }
    }
    for (key, value) in &limits[1..] {
        if *value > normalized.global_timeout_seconds {
            return Err(format!(
                "shutdown.{key} ({value}) must not exceed shutdown.global_timeout_seconds ({}); \
                 0 or unset means the default, so lower both keys together",
                normalized.global_timeout_seconds
            ));
        }
    }
    Ok(normalized)
}

/// Create default release configuration
///
/// ## Purpose
/// Generates a ReleaseSpec with sensible defaults for development and production.
/// Includes default security configuration with auto-generated mTLS certificates.
///
/// ## Arguments
/// * `release_name` - Release name (e.g., "plexspaces-cluster")
/// * `release_version` - Release version (e.g., "1.0.0")
/// * `node_id` - Node ID (e.g., "node-1")
/// * `listen_addr` - gRPC listen address (e.g., "0.0.0.0:8000")
///
/// ## Returns
/// ReleaseSpec with default configuration
///
/// ## Defaults
/// - JWT: Enabled (ES256); the private key comes from PLEXSPACES_JWT_PRIVATE_KEY(_FILE)
/// - mTLS: Enabled with auto-generation for development
/// - gRPC: Standard configuration
/// - Health: Default heartbeat intervals
///
/// Paths, database and providers are left unset for `config_manager::initialize()`, which
/// resolves them from the environment.
pub fn create_default_release_config(
    release_name: String,
    release_version: String,
    node_id: String,
    listen_addr: String,
) -> ReleaseSpec {
    ReleaseSpec {
        name: release_name,
        version: release_version,
        description: format!("PlexSpaces release for node {}", node_id),
        node: Some(default_node(node_id, &listen_addr)),
        runtime: Some(default_runtime(listen_addr)),
        shutdown: Some(ShutdownConfig {
            global_timeout_seconds: DEFAULT_SHUTDOWN_GLOBAL_TIMEOUT_SECONDS,
            grace_period_seconds: DEFAULT_SHUTDOWN_GRACE_PERIOD_SECONDS,
            grpc_drain_timeout_seconds: DEFAULT_SHUTDOWN_GRPC_DRAIN_TIMEOUT_SECONDS,
        }),
        ..Default::default()
    }
}

/// Tenant id comes from auth (JWT/mTLS) and namespace from the application, so the node carries
/// neither.
fn default_node(id: String, listen_addr: &str) -> NodeConfig {
    NodeConfig {
        id,
        listen_addr: listen_addr.to_string(),
        max_connections: 100,
        heartbeat_interval_ms: 10000,
        clustering_enabled: false,
        grpc_connection_pool_size: 2,
        grpc_address: crate::dialable_node_address(listen_addr),
        ..Default::default()
    }
}

fn default_runtime(listen_addr: String) -> RuntimeConfig {
    RuntimeConfig {
        grpc: Some(GrpcConfig {
            enabled: true,
            address: listen_addr,
            max_connections: 100,
            keepalive_interval_seconds: 30,
            rate_limit: None,
            tracing: None,
            // Compression stays off until an operator rolls it out cluster-wide.
            compression: None,
            // No CORS headers: only same-origin browser pages may call the node.
            cors_allowed_origins: vec![],
            // Loopback only, and the default backlog.
            served_hosts: vec![],
            tcp_backlog: 0,
        }),
        health: Some(HealthConfig {
            heartbeat_interval_seconds: 5,
            heartbeat_timeout_seconds: 30,
            registry_url: String::new(),
        }),
        security: Some(default_security()),
        ..Default::default()
    }
}

fn default_security() -> SecurityConfig {
    let cert_dir = get_env_or(ENV_MTLS_CERT_DIR, "/app/certs");

    SecurityConfig {
        mtls: Some(MtlsConfig {
            enable_mtls: true,
            ca_certificate_path: format!("{}/ca.crt", cert_dir),
            server_certificate_path: format!("{}/server.crt", cert_dir),
            server_key_path: format!("{}/server.key", cert_dir),
            auto_generate: true,
            cert_dir,
            ..Default::default()
        }),
        jwt: Some(JwtConfig {
            enable_jwt: true,
            allowed_audiences: vec!["plexspaces-api".to_string()],
            auto_generate_key: true,
            ..Default::default()
        }),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_create_default_release_config() {
        let config = create_default_release_config(
            "test-cluster".to_string(),
            "1.0.0".to_string(),
            "test-node".to_string(),
            "0.0.0.0:8000".to_string(),
        );

        assert_eq!(config.name, "test-cluster");
        assert_eq!(config.version, "1.0.0");
        assert!(config.node.is_some());
        assert!(config.runtime.is_some());
        assert!(config.shutdown.is_some());

        let node = config.node.as_ref().unwrap();
        assert_eq!(node.id, "test-node");
        assert_eq!(node.listen_addr, "0.0.0.0:8000");

        let runtime = config.runtime.as_ref().unwrap();
        assert!(runtime.security.is_some());

        let security = runtime.security.as_ref().unwrap();
        assert!(security.mtls.is_some());
        assert!(security.jwt.is_some());

        let mtls = security.mtls.as_ref().unwrap();
        assert!(mtls.enable_mtls);
        assert!(mtls.auto_generate);
    }

    #[test]
    fn test_default_release_config_defaults() {
        let config = create_default_release_config(
            "c".to_string(),
            "2.0.0".to_string(),
            "n1".to_string(),
            "0.0.0.0:8000".to_string(),
        );

        assert_eq!(config.description, "PlexSpaces release for node n1");
        assert!(config.system_applications.is_empty() && config.applications.is_empty());

        let node = config.node.unwrap();
        assert_eq!(node.max_connections, 100);
        assert_eq!(node.heartbeat_interval_ms, 10000);
        assert!(!node.clustering_enabled);
        assert_eq!(node.grpc_connection_pool_size, 2);
        assert_eq!(node.grpc_address, crate::dialable_node_address("0.0.0.0:8000"));

        let runtime = config.runtime.unwrap();
        let grpc = runtime.grpc.unwrap();
        assert!(grpc.enabled);
        assert_eq!(grpc.address, "0.0.0.0:8000");
        assert_eq!(grpc.keepalive_interval_seconds, 30);
        assert!(grpc.compression.is_none(), "compression is opt-in");
        let health = runtime.health.unwrap();
        assert_eq!(
            (health.heartbeat_interval_seconds, health.heartbeat_timeout_seconds),
            (5, 30)
        );
        assert!(!runtime.save_wasm_apps);
        assert!(runtime.base_dir.is_empty() && runtime.db.is_none());

        let security = runtime.security.unwrap();
        assert!(!security.disable_auth);
        let jwt = security.jwt.unwrap();
        assert_eq!(jwt.allowed_audiences, vec!["plexspaces-api".to_string()]);
        assert!(jwt.auto_generate_key);

        let shutdown = config.shutdown.unwrap();
        assert_eq!(
            (
                shutdown.global_timeout_seconds,
                shutdown.grace_period_seconds,
                shutdown.grpc_drain_timeout_seconds
            ),
            (30, 25, 10)
        );
    }

    #[test]
    fn only_a_positive_duration_is_a_limit() {
        let secs = |seconds, nanos| Some(prost_types::Duration { seconds, nanos });
        assert_eq!(positive_duration(None), None);
        assert_eq!(positive_duration(secs(0, 0).as_ref()), None);
        assert_eq!(positive_duration(secs(-3, 0).as_ref()), None);
        assert_eq!(positive_duration(secs(7, 0).as_ref()), Some(std::time::Duration::from_secs(7)));
        assert_eq!(
            positive_duration(secs(0, 500_000_000).as_ref()),
            Some(std::time::Duration::from_millis(500))
        );
        assert_eq!(
            positive_duration(secs(i64::MAX, 0).as_ref()),
            Some(std::time::Duration::from_secs(MAX_SHUTDOWN_TIMEOUT_SECONDS))
        );
    }

    #[test]
    fn a_stated_shutdown_limit_is_exact_zero_stays_zero_and_a_huge_one_is_clamped() {
        let max = std::time::Duration::from_secs(MAX_SHUTDOWN_TIMEOUT_SECONDS);
        let limit = |seconds, nanos| shutdown_limit(&prost_types::Duration { seconds, nanos });
        assert_eq!(limit(7, 500_000_000), Ok(std::time::Duration::new(7, 500_000_000)));
        assert_eq!(limit(0, 0), Ok(std::time::Duration::ZERO));
        assert_eq!(limit(MAX_SHUTDOWN_TIMEOUT_SECONDS as i64, 0), Ok(max));
        assert_eq!(limit(1 << 61, 0), Ok(max));
        assert_eq!(limit(i64::MAX, 999_999_999), Ok(max));
        // Nanos beyond a second carry into the seconds instead of overflowing.
        assert_eq!(limit(i64::MAX, i32::MAX), Ok(max));
    }

    #[test]
    fn a_limit_is_bounded_so_it_can_be_added_to_an_instant() {
        let max = std::time::Duration::from_secs(MAX_SHUTDOWN_TIMEOUT_SECONDS);
        assert_eq!(bounded_shutdown_limit(std::time::Duration::MAX), max);
        assert_eq!(bounded_shutdown_limit(std::time::Duration::from_secs(5)), std::time::Duration::from_secs(5));
        assert!(std::time::Instant::now().checked_add(bounded_shutdown_limit(std::time::Duration::MAX)).is_some());
    }

    #[test]
    fn a_negative_shutdown_limit_is_an_error_not_a_wrapped_value() {
        let limit = |seconds, nanos| shutdown_limit(&prost_types::Duration { seconds, nanos });
        for (seconds, nanos) in [(-1, 0), (i64::MIN, 0), (-1, 5), (0, -1), (1, -5)] {
            let message = limit(seconds, nanos).unwrap_err();
            assert!(message.contains("negative or invalid"), "{seconds} {nanos}: {message}");
        }
    }

    fn shutdown(global: u64, grace: u64, drain: u64) -> ShutdownConfig {
        ShutdownConfig {
            global_timeout_seconds: global,
            grace_period_seconds: grace,
            grpc_drain_timeout_seconds: drain,
        }
    }

    #[test]
    fn zero_shutdown_limits_become_the_defaults() {
        assert_eq!(normalize_shutdown_config(&shutdown(0, 0, 0)).unwrap(), shutdown(30, 25, 10));
        assert_eq!(
            normalize_shutdown_config(&ShutdownConfig::default()).unwrap(),
            normalize_shutdown_config(&shutdown(30, 25, 10)).unwrap()
        );
    }

    #[test]
    fn explicit_shutdown_limits_are_kept() {
        assert_eq!(normalize_shutdown_config(&shutdown(60, 40, 5)).unwrap(), shutdown(60, 40, 5));
        // Equal to the global bound is allowed.
        assert_eq!(normalize_shutdown_config(&shutdown(20, 20, 20)).unwrap(), shutdown(20, 20, 20));
        // Drain plus grace above global only warns elsewhere.
        assert!(normalize_shutdown_config(&shutdown(30, 25, 25)).is_ok());
    }

    #[test]
    fn invalid_shutdown_limits_name_the_key() {
        let grace = normalize_shutdown_config(&shutdown(20, 21, 5)).unwrap_err();
        assert!(grace.contains("grace_period_seconds") && grace.contains("global_timeout_seconds"), "{grace}");
        let drain = normalize_shutdown_config(&shutdown(20, 5, 21)).unwrap_err();
        assert!(drain.contains("grpc_drain_timeout_seconds"), "{drain}");
        let too_big = normalize_shutdown_config(&shutdown(3601, 5, 5)).unwrap_err();
        assert!(too_big.contains("global_timeout_seconds") && too_big.contains("3600"), "{too_big}");
        // Lowering only the global bound collides with the default grace.
        let alone = normalize_shutdown_config(&shutdown(20, 0, 0)).unwrap_err();
        assert!(alone.contains("grace_period_seconds") && alone.contains("(25)"), "{alone}");
    }
}
