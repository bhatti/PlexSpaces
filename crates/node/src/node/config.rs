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

//! Defaults and derived values of the proto `NodeConfig`.
//!
//! Kept as free functions because they depend on the configuration only, not on a running
//! node, and several node modules (initialization, blob wiring, heartbeats) need them.

use super::error::NodeError;
use std::collections::HashMap;

/// Refuses a full node id inside the thin-node namespace, which the registry reserves for
/// WebSocket clients (`require_may_register`), and one containing `@`, which an actor id cannot
/// carry (it ends the namespace); failing at startup beats a registration or spawn refused later.
pub(super) fn validate_full_node_id(id: &str) -> Result<(), NodeError> {
    if id.contains('@') {
        return Err(NodeError::ConfigError(format!("node id '{id}' must not contain '@'")));
    }
    if plexspaces_common::is_thin_node_id(id) {
        return Err(NodeError::ConfigError(format!(
            "node id '{id}' is in the thin-node namespace reserved for WebSocket clients"
        )));
    }
    Ok(())
}

/// Helper function to create default NodeConfig
/// (Can't implement Default trait for proto-generated types)
pub fn default_node_config() -> plexspaces_proto::node::v1::NodeConfig {
    // heartbeat_interval_ms comes from PLEXSPACES_HEARTBEAT_INTERVAL_MS env var via
    // config_manager::initialize().  Set zero here so initialize() applies the default
    // (or the env override) consistently with all other NodeConfig fields.
    plexspaces_proto::node::v1::NodeConfig {
        grpc_connection_pool_size: 2,
        id: "default-node".to_string(),
        listen_addr: "0.0.0.0:8000".to_string(),
        cluster_seed_nodes: vec![],
        cluster_name: String::new(),
        max_connections: 100,
        heartbeat_interval_ms: 0, // resolved by config_manager::initialize()
        clustering_enabled: true,
        metadata: HashMap::new(),
        node_registry: None, // Use defaults from NodeRegistryRuntimeConfig
        grpc_address: String::new(), // Derived from listen_addr if empty
        blob_http_port: 0,   // 0 = derive as grpc_port + 100
        max_thin_sessions_per_tenant: 0,
        max_thin_sessions: 0,
        actor_quota: None,
        supervision_limits: None,
        scheduling_limits: None,
    }
}

/// Resolve the blob HTTP port from config, defaulting to `grpc_port + 100`.
///
/// Used for both the Axum REST server (non-embedded) and the embedded rustfs
/// subprocess — they share a single `blob_http_port`.
pub(super) fn resolve_blob_http_port(config: &plexspaces_proto::node::v1::NodeConfig) -> u16 {
    if config.blob_http_port != 0 {
        return config.blob_http_port as u16;
    }
    config
        .listen_addr
        .parse::<std::net::SocketAddr>()
        .map(|a| a.port().saturating_add(100))
        .unwrap_or(8100)
}

/// Heartbeat interval of the node in milliseconds.
///
/// Zero means "not set", which happens when `NodeBuilder` is used without a `ReleaseSpec`;
/// the default applies then.
pub(super) fn heartbeat_interval_ms(config: &plexspaces_proto::node::v1::NodeConfig) -> u64 {
    if config.heartbeat_interval_ms > 0 {
        config.heartbeat_interval_ms
    } else {
        plexspaces_common::config_manager::DEFAULT_HEARTBEAT_INTERVAL_MS
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_full_node_id_in_the_thin_namespace_is_refused_at_startup() {
        assert!(validate_full_node_id("node-1").is_ok());
        assert!(
            validate_full_node_id("node@host").is_err(),
            "an `@` would end the namespace of every actor id of the node"
        );
        assert!(
            validate_full_node_id("thinner").is_ok(),
            "only the prefix is reserved"
        );
        let refused = validate_full_node_id(&plexspaces_common::thin_node_id("acme", "c1"));
        assert!(
            matches!(refused, Err(NodeError::ConfigError(_))),
            "{refused:?}"
        );
    }
}
