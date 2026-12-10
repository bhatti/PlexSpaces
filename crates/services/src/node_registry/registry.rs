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

//! The [`NodeRegistry`] type and its constructors.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64};
use std::sync::Arc;

use tokio::sync::RwLock;

use plexspaces_actor::{ObjectRegistry, ServiceLocator};
use plexspaces_common::Clock;

use super::cache::CachedNodeRegistration;
use super::config::NodeRegistryRuntimeConfig;
use super::swim::SwimProtocol;

/// NodeRegistry implementation with SWIM protocol and DB fallback
pub struct NodeRegistry {
    /// Underlying ObjectRegistry for persistence (optional)
    pub(super) object_registry: Arc<dyn ObjectRegistry>,
    /// TTL-based cache: node_id -> CachedNodeRegistration
    pub(super) cache: Arc<RwLock<HashMap<String, CachedNodeRegistration>>>,
    /// Configuration
    pub(super) config: NodeRegistryRuntimeConfig,
    /// SWIM protocol instance
    pub(super) swim: Arc<SwimProtocol>,
    /// Protocol running flag (Arc for sharing with spawned tasks)
    pub(super) running: Arc<AtomicBool>,
    /// Cache hits counter (for observability)
    pub(super) cache_hits: AtomicU64,
    /// Cache misses counter (for observability)
    pub(super) cache_misses: AtomicU64,
    /// DB operation failures counter
    pub(super) db_failures: AtomicU64,
    /// ServiceLocator for accessing other services
    pub(super) service_locator: Arc<RwLock<Option<Arc<dyn ServiceLocator>>>>,
    /// Wall clock of every heartbeat this registry stamps and every liveness window it judges.
    /// Decision: injected through the constructors so a test shares one `ManualClock` with the
    /// object registry it persists to; production passes the node's clock. Rejected: reading
    /// `SystemTime` here (the election could not be tested without a real-time workaround) and
    /// a default clock hidden in the constructors.
    pub(super) clock: Arc<dyn Clock>,
}

impl NodeRegistry {
    /// Create a new NodeRegistry.
    ///
    /// `service_locator` should always be `Some(...)` in production so SWIM gossip
    /// can reach remote nodes via gRPC. Pass `None` only in unit tests that do not
    /// exercise the gossip/ping code paths.
    ///
    /// `clock` should be the clock `object_registry` was built with: this registry stamps
    /// heartbeats that the object registry judges.
    pub fn new(
        object_registry: Arc<dyn ObjectRegistry>,
        local_node_id: String,
        local_address: String,
        config: NodeRegistryRuntimeConfig,
        service_locator: Option<Arc<dyn ServiceLocator>>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        let swim = Arc::new(SwimProtocol::new(
            local_node_id.clone(),
            local_address,
            config.swim_config.clone(),
        ));

        Self {
            object_registry,
            cache: Arc::new(RwLock::new(HashMap::new())),
            config,
            swim,
            running: Arc::new(AtomicBool::new(false)),
            cache_hits: AtomicU64::new(0),
            cache_misses: AtomicU64::new(0),
            db_failures: AtomicU64::new(0),
            service_locator: Arc::new(RwLock::new(service_locator)),
            clock,
        }
    }

    /// Create NodeRegistry from NodeConfig proto.
    ///
    /// `service_locator` should be `Some(...)` in production so SWIM gossip can reach
    /// remote nodes. Pass `None` only in unit tests that do not exercise gossip/ping.
    pub fn from_config(
        object_registry: Arc<dyn ObjectRegistry>,
        node_config: &plexspaces_proto::node::v1::NodeConfig,
        service_locator: Option<Arc<dyn ServiceLocator>>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        let config = Self::config_from_proto(node_config.node_registry.as_ref());
        Self::new(
            object_registry,
            node_config.id.clone(),
            plexspaces_common::advertised_grpc_address(node_config),
            config,
            service_locator,
            clock,
        )
    }

    /// Set ServiceLocator (needed for gossip protocol gRPC communication)
    pub async fn set_service_locator(&self, service_locator: Arc<dyn ServiceLocator>) {
        let mut sl = self.service_locator.write().await;
        *sl = Some(service_locator);
    }

    /// Get SWIM protocol reference
    pub fn swim(&self) -> &Arc<SwimProtocol> {
        &self.swim
    }
}
