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

//! Factory for the blob storage facet.

use std::sync::Arc;

use async_trait::async_trait;
use plexspaces_facet::capabilities::blob_storage::{
    BlobStorageFacet, BLOB_STORAGE_FACET_DEFAULT_PRIORITY,
};
use plexspaces_facet::{Facet, FacetError, FacetFactory, FacetMetadata};
use serde_json::Value;

use super::config::{config_priority, default_metadata};
use crate::ServiceLocator;

/// Factory for creating BlobStorageFacet instances.
///
/// ## Purpose
/// Creates facets over the node's blob service. The blob service is registered after the
/// facet factories at node start, so it is looked up when a facet is created (an actor
/// attaches only after start), not when the factory is built.
pub struct BlobStorageFacetFactory {
    service_locator: Arc<dyn ServiceLocator>,
}

impl BlobStorageFacetFactory {
    /// Creates the factory over the node's locator.
    pub fn new(service_locator: Arc<dyn ServiceLocator>) -> Self {
        Self { service_locator }
    }
}

#[async_trait]
impl FacetFactory for BlobStorageFacetFactory {
    async fn create(&self, config: Value) -> Result<Box<dyn Facet>, FacetError> {
        let service = self
            .service_locator
            .get_blob_service()
            .await
            .ok_or_else(|| {
                FacetError::ConfigurationError("blob storage is not configured on this node".into())
            })?;
        let priority = config_priority(&config, BLOB_STORAGE_FACET_DEFAULT_PRIORITY);
        Ok(Box::new(BlobStorageFacet::new(service, config, priority)?))
    }

    fn metadata(&self) -> FacetMetadata {
        default_metadata("blob_storage", BLOB_STORAGE_FACET_DEFAULT_PRIORITY)
    }
}
