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

use std::collections::HashMap;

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
        node_registry: None,         // Use defaults from NodeRegistryConfig
        grpc_address: String::new(), // Derived from listen_addr if empty
        blob_http_port: 0,           // 0 = derive as grpc_port + 100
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
