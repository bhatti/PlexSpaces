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

/// Locator that provisions no service: every optional getter returns `None` and the gRPC
/// client getter fails. Shutdown is never requested and authentication is enabled.
#[derive(Clone, Copy, Debug, Default)]
pub struct TestServiceLocatorStub;

impl TestServiceLocatorStub {
    /// Creates the stub.
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl ServiceLocator for TestServiceLocatorStub {
    fn is_shutdown_requested(&self) -> bool {
        false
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
    ) {
    }

    async fn is_auth_disabled(&self) -> bool {
        false
    }

    fn request_shutdown(&self) {}

    async fn get_actor_service_client(
        &self,
        _node_id: &str,
    ) -> Result<crate::NodeChannel, Box<dyn std::error::Error + Send + Sync>> {
        Err("TestServiceLocatorStub provisions no gRPC client".into())
    }

    async fn get_application_service_client(
        &self,
        _node_id: &str,
    ) -> Result<crate::NodeChannel, Box<dyn std::error::Error + Send + Sync>> {
        Err("TestServiceLocatorStub provisions no gRPC client".into())
    }
}
