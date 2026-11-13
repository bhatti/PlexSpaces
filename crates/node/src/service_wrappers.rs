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

//! Node-level service helpers.
//!
//! ## Purpose
//! Holds the scope of the node-internal scheduling channels and, with the `firecracker`
//! feature, the adapter that registers the Firecracker VM service in the ServiceLocator.
//! The channel service itself is `plexspaces_channel::ChannelServiceImpl`, owned by the node.

#[cfg(feature = "firecracker")]
use plexspaces_actor::Service;
#[cfg(feature = "firecracker")]
use plexspaces_common::ServiceNameExt;
#[cfg(feature = "firecracker")]
use std::sync::Arc;

/// Scope of the node-internal scheduling channels.
///
/// The scheduler serves every tenant of the node and its requests carry their own tenant, so
/// its queues belong to the node itself rather than to one tenant.
pub(crate) fn scheduler_channel_scope() -> plexspaces_channel::ChannelScope {
    plexspaces_channel::ChannelScope::new("system", "scheduler")
}

/// Wrapper for Firecracker VM Service
///
/// ## Purpose
/// Allows FirecrackerVmServiceImpl to be registered in ServiceLocator
/// and accessed by actors via ctx.service_locator.actor_registry() or other helper methods
#[cfg(feature = "firecracker")]
pub struct FirecrackerVmServiceWrapper {
    #[cfg(feature = "firecracker")]
    inner: Arc<plexspaces_services::firecracker_service::FirecrackerVmServiceImpl>,
}

#[cfg(feature = "firecracker")]
impl Service for FirecrackerVmServiceWrapper {
    fn service_name(&self) -> String {
        plexspaces_actor::ServiceName::ServiceNameFirecrackerVmService
            .as_str()
            .to_string()
    }
}

#[cfg(feature = "firecracker")]
impl FirecrackerVmServiceWrapper {
    /// Create a new wrapper from FirecrackerVmServiceImpl
    pub fn new(
        inner: Arc<plexspaces_services::firecracker_service::FirecrackerVmServiceImpl>,
    ) -> Self {
        Self { inner }
    }

    /// Get a reference to the inner FirecrackerVmServiceImpl
    pub fn inner(
        &self,
    ) -> &Arc<plexspaces_services::firecracker_service::FirecrackerVmServiceImpl> {
        &self.inner
    }
}
