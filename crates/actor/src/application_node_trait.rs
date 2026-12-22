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

//! `ApplicationNode`: the narrow view of the node that applications are given.

use crate::BlobServiceTrait;
use async_trait::async_trait;
use std::sync::Arc;

/// What an application may ask of its node. Keeps applications off node internals and lets
/// tests use a mock. Other services (such as the actor factory) come from `service_locator()`.
#[async_trait]
pub trait ApplicationNode: Send + Sync {
    /// Node id.
    fn id(&self) -> &str;

    /// gRPC listen address of the node.
    fn listen_addr(&self) -> &str;

    /// The node's `ServiceLocator`. Real nodes return `Some`; mocks return `None`.
    fn service_locator(&self) -> Option<Arc<dyn crate::ServiceLocator>> {
        None
    }

    /// Blob service, which WASM actors need for blob upload/download/list. `None` on mocks.
    async fn blob_service(&self) -> Option<Arc<dyn BlobServiceTrait>> {
        None
    }
}
