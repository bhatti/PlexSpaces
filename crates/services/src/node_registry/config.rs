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

//! NodeRegistry configuration: defaults, the config struct and its construction from the proto.

use std::time::Duration;

use super::registry::NodeRegistry;
use super::swim::SwimRuntimeConfig;

/// Default cache TTL in seconds
pub(super) const DEFAULT_CACHE_TTL_SECONDS: u64 = 60;

/// Metadata key written into `SwimMember.metadata` to mark a thin (WS-only) node.
/// Thin nodes have no inbound gRPC so they must be excluded from SWIM indirect ping
/// intermediary selection. The value is compared against `SWIM_NODE_TYPE_THIN`.
pub(crate) const SWIM_NODE_TYPE_KEY: &str = "node_type";

/// Value that identifies a thin (WS-only) node in `SwimMember.metadata`.
pub(crate) const SWIM_NODE_TYPE_THIN: &str = "thin";

pub(super) const UNKNOWN_NODE_ID_PREFIX: &str = "_unknown_";
pub(super) const DEFAULT_ACTIVE_NODE_WINDOW: Duration = Duration::from_secs(24 * 60 * 60);

/// NodeRegistry configuration
#[derive(Debug, Clone)]
pub struct NodeRegistryRuntimeConfig {
    /// Cache TTL for node entries
    pub cache_ttl: Duration,
    /// Enable SWIM gossip protocol
    pub gossip_enabled: bool,
    /// SWIM protocol configuration
    pub swim_config: SwimRuntimeConfig,
    /// Use shared database as source of truth
    pub use_shared_db: bool,
    /// DB operation backoff base delay
    pub db_backoff_base: Duration,
    /// DB operation backoff max delay
    pub db_backoff_cap: Duration,
    /// DB operation max retry attempts
    pub db_max_attempts: u32,
    /// Database sync interval
    pub db_sync_interval: Duration,
    /// Maximum age for registrations considered active
    pub active_node_window: Duration,
}

impl Default for NodeRegistryRuntimeConfig {
    fn default() -> Self {
        Self {
            cache_ttl: Duration::from_secs(DEFAULT_CACHE_TTL_SECONDS),
            gossip_enabled: true,
            swim_config: SwimRuntimeConfig::default(),
            use_shared_db: false,
            db_backoff_base: Duration::from_millis(100),
            db_backoff_cap: Duration::from_secs(30),
            db_max_attempts: 10,
            db_sync_interval: Duration::from_secs(30),
            active_node_window: DEFAULT_ACTIVE_NODE_WINDOW,
        }
    }
}

impl NodeRegistry {
    /// Create the runtime config from the proto config
    ///
    /// Maps the proto `NodeRegistryConfig` to the runtime struct.
    /// Uses default values for any fields not specified.
    pub fn config_from_proto(
        proto_config: Option<&plexspaces_proto::node::v1::NodeRegistryConfig>,
    ) -> NodeRegistryRuntimeConfig {
        let mut config = NodeRegistryRuntimeConfig::default();

        if let Some(proto) = proto_config {
            // Cache configuration
            if proto.cache_ttl_seconds > 0 {
                config.cache_ttl = Duration::from_secs(proto.cache_ttl_seconds as u64);
            }

            // Gossip configuration
            if let Some(gossip_enabled) = proto.gossip_enabled {
                config.gossip_enabled = gossip_enabled;
            }

            // SWIM configuration
            if let Some(swim_proto) = &proto.swim {
                config.swim_config = Self::swim_config_from_proto(swim_proto);
            }

            // DB fallback configuration
            config.use_shared_db = proto.use_shared_db;

            if proto.db_sync_interval_seconds > 0 {
                config.db_sync_interval =
                    Duration::from_secs(proto.db_sync_interval_seconds as u64);
            }

            if proto.active_node_window_seconds > 0 {
                config.active_node_window =
                    Duration::from_secs(proto.active_node_window_seconds as u64);
            }

            Self::apply_db_backoff(&mut config, proto.db_backoff.as_ref());
        }

        config
    }

    /// Applies the proto's DB backoff settings; unset or zero values keep the defaults.
    fn apply_db_backoff(
        config: &mut NodeRegistryRuntimeConfig,
        backoff: Option<&plexspaces_proto::common::v1::RetryPolicy>,
    ) {
        let Some(backoff_proto) = backoff else {
            return;
        };
        if let Some(d) = &backoff_proto.initial_delay {
            let ms = (d.seconds as u64 * 1000) + (d.nanos as u64 / 1_000_000);
            if ms > 0 {
                config.db_backoff_base = Duration::from_millis(ms);
            }
        }
        if let Some(d) = &backoff_proto.max_delay {
            let ms = (d.seconds as u64 * 1000) + (d.nanos as u64 / 1_000_000);
            if ms > 0 {
                config.db_backoff_cap = Duration::from_millis(ms);
            }
        }
        if backoff_proto.max_attempts > 0 {
            config.db_max_attempts = backoff_proto.max_attempts;
        }
    }

    /// Create SwimRuntimeConfig from proto config
    pub(super) fn swim_config_from_proto(
        proto: &plexspaces_proto::node::v1::SwimConfig,
    ) -> SwimRuntimeConfig {
        let mut config = SwimRuntimeConfig::default();

        if proto.protocol_period_ms > 0 {
            config.protocol_period = Duration::from_millis(proto.protocol_period_ms as u64);
        }
        if proto.probe_timeout_ms > 0 {
            config.probe_timeout = Duration::from_millis(proto.probe_timeout_ms as u64);
        }
        if proto.indirect_ping_nodes > 0 {
            config.indirect_ping_nodes = proto.indirect_ping_nodes as usize;
        }
        if proto.suspicion_multiplier > 0 {
            config.suspicion_mult = proto.suspicion_multiplier;
        }
        if proto.suspicion_min_ms > 0 {
            config.suspicion_min = Duration::from_millis(proto.suspicion_min_ms as u64);
        }
        if proto.suspicion_max_ms > 0 {
            config.suspicion_max = Duration::from_millis(proto.suspicion_max_ms as u64);
        }
        if proto.dead_node_reap_seconds > 0 {
            config.dead_node_reap_timeout =
                Duration::from_secs(proto.dead_node_reap_seconds as u64);
        }
        if proto.max_piggyback_updates > 0 {
            config.max_piggyback_updates = proto.max_piggyback_updates as usize;
        }
        if proto.broadcast_limit > 0 {
            config.broadcast_limit = proto.broadcast_limit;
        }
        if proto.probe_interval_ms > 0 {
            config.probe_interval = Duration::from_millis(proto.probe_interval_ms as u64);
        }
        if proto.probe_backoff_max_ms > 0 {
            config.probe_backoff_max = Duration::from_millis(proto.probe_backoff_max_ms as u64);
        }

        config
    }
}
