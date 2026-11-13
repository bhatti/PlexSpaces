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

//! Trait implementations that let other crates use a [`Node`] through abstractions:
//! `ApplicationNode` for applications and `Service` for registration in the `ServiceLocator`.

use super::definition::Node;
use plexspaces_actor::{
    InitializableServiceLocator, ServiceLocator as ServiceLocatorTrait,
};
use plexspaces_application::ApplicationNode;
use std::sync::Arc;

/// Implement ApplicationNode trait to provide infrastructure access to applications
#[async_trait::async_trait]
impl ApplicationNode for Node {
    /// Get node identifier
    fn id(&self) -> &str {
        self.id.as_str()
    }

    /// Get node's gRPC listen address
    fn listen_addr(&self) -> &str {
        &self.config.listen_addr
    }

    /// Get ServiceLocator
    fn service_locator(&self) -> Option<Arc<dyn ServiceLocatorTrait>> {
        Some(self.service_locator().clone() as Arc<dyn ServiceLocatorTrait>)
    }

    /// Get InitializableServiceLocator for startup/initialization code
    fn initializable_service_locator(&self) -> Option<Arc<dyn InitializableServiceLocator>> {
        Some(self.service_locator().clone() as Arc<dyn InitializableServiceLocator>)
    }

    /// Get BlobService for WASM actors
    async fn blob_service(&self) -> Option<Arc<dyn plexspaces_actor::BlobServiceTrait>> {
        let guard = self.blob_service.read().await;
        guard
            .clone()
            .map(|bs| bs as Arc<dyn plexspaces_actor::BlobServiceTrait>)
    }
}

/// Lets `SystemService.Shutdown` start the node's shutdown (see `NodeShutdown`). It joins the
/// single-flight sequence with the configured limits and does not wait for it: the caller is a
/// request handler whose own connection the sequence closes.
impl plexspaces_service_traits::NodeShutdown for Node {
    fn shutdown_in_background(&self) -> bool {
        self.start_shutdown(None)
    }
}

// Make Node implement Service trait for ServiceLocator
impl plexspaces_actor::Service for Node {
    fn service_name(&self) -> String {
        use plexspaces_common::ServiceNameExt;
        plexspaces_actor::ServiceName::ServiceNameNode
            .as_str()
            .to_string()
    }
}
