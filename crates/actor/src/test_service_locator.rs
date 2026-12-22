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

//! Service locator for tests that need an [`ActorContext`](crate::ActorContext) but no services.
//!
//! Compiled for this crate's own tests and, through the `test-support` feature, for the
//! dev-dependencies of crates that build contexts in their tests. Production code never links it.

use crate::ServiceLocator;
use async_trait::async_trait;
use plexspaces_common::{RequestContext, RequestContextExt};

/// Locator that provisions no service: every optional getter returns `None`, except the event
/// bus, which always exists (over an in-process channel service). Shutdown is never requested and
/// authentication is enabled.
#[derive(Clone)]
pub struct TestServiceLocatorStub {
    bus: std::sync::Arc<plexspaces_common::event_bus::EventBus>,
}

impl Default for TestServiceLocatorStub {
    fn default() -> Self {
        Self::new()
    }
}

impl TestServiceLocatorStub {
    /// Creates the stub.
    pub fn new() -> Self {
        let channels = std::sync::Arc::new(plexspaces_channel::ChannelServiceImpl::new());
        Self {
            bus: std::sync::Arc::new(plexspaces_common::event_bus::EventBus::new(channels)),
        }
    }
}

#[async_trait]
impl ServiceLocator for TestServiceLocatorStub {
    fn is_shutdown_requested(&self) -> bool {
        false
    }

    fn event_bus(&self) -> std::sync::Arc<plexspaces_common::event_bus::EventBus> {
        self.bus.clone()
    }

    async fn request_context_for_system_operations(&self) -> RequestContext {
        RequestContext::new_without_auth("default".to_string(), "default".to_string())
    }

    async fn request_context_for_system_operations_with_namespace(
        &self,
        namespace: String,
    ) -> RequestContext {
        RequestContext::new_without_auth("default".to_string(), namespace)
    }

    async fn initialize_services(
        &self,
        _release_config: Option<plexspaces_proto::node::v1::ReleaseSpec>,
    ) -> Result<(), crate::ServiceInitError> {
        Ok(())
    }

    async fn is_auth_disabled(&self) -> bool {
        false
    }

    fn request_shutdown(&self) {}
}
