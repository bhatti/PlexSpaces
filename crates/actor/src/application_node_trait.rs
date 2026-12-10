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

//! ApplicationNode trait - the Node interface for Applications

use crate::BlobServiceTrait;
use async_trait::async_trait;
use std::sync::Arc;

/// Node interface needed by Applications
///
/// ## Purpose
/// Defines the infrastructure services that Applications need from the Node.
/// This trait allows applications to be tested with mock implementations.
///
/// ## Design Notes
/// - Applications should NOT access Node internals directly
/// - This trait provides a stable interface for application development
/// - Mock implementations can be used for testing applications in isolation
/// - `ActorFactory` and other services are accessed via `service_locator().get_actor_factory()`,
///   not as a direct method on `ApplicationNode`
#[async_trait]
pub trait ApplicationNode: Send + Sync {
    /// Get node ID
    fn id(&self) -> &str;

    /// Get node listen address (gRPC server address)
    fn listen_addr(&self) -> &str;

    /// Get ServiceLocator (optional - only Node implements this)
    ///
    /// ## Purpose
    /// Allows applications to access ServiceLocator for other services.
    /// Node implementations return Some(service_locator), mocks return None.
    ///
    /// ## Returns
    /// Some(ServiceLocator) if available, None otherwise
    fn service_locator(&self) -> Option<Arc<dyn crate::ServiceLocator>> {
        None
    }

    /// Get BlobService if available.
    ///
    /// ## Purpose
    /// WASM actors need BlobService for blob_upload, blob_download, blob_list, etc.
    /// Node implementations return Some(blob_service), mocks return None.
    ///
    /// ## Returns
    /// Some(BlobServiceTrait) if available, None otherwise
    async fn blob_service(&self) -> Option<Arc<dyn BlobServiceTrait>> {
        None
    }
}
