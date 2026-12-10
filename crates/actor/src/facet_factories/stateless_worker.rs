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

//! Factory for the stateless worker facet.

use std::sync::Arc;

use async_trait::async_trait;
use plexspaces_facet::capabilities::stateless_worker::{
    StatelessWorkerFacet, STATELESS_WORKER_FACET_DEFAULT_PRIORITY,
};
use plexspaces_facet::{Facet, FacetError, FacetFactory, FacetMetadata};
use serde_json::Value;

use super::config::{config_priority, default_metadata};
use crate::ServiceLocator;

/// Factory for creating StatelessWorkerFacet instances.
///
/// ## Purpose
/// Creates facets over the node's elastic pool service, looked up when a facet is created. A node
/// without one answers a configuration error.
pub struct StatelessWorkerFacetFactory {
    service_locator: Arc<dyn ServiceLocator>,
}

impl StatelessWorkerFacetFactory {
    /// Creates the factory over the node's locator.
    pub fn new(service_locator: Arc<dyn ServiceLocator>) -> Self {
        Self { service_locator }
    }
}

#[async_trait]
impl FacetFactory for StatelessWorkerFacetFactory {
    async fn create(&self, config: Value) -> Result<Box<dyn Facet>, FacetError> {
        let service = self
            .service_locator
            .get_elastic_pool_service()
            .await
            .ok_or_else(|| {
                FacetError::ConfigurationError("elastic pools are not configured".into())
            })?;
        let priority = config_priority(&config, STATELESS_WORKER_FACET_DEFAULT_PRIORITY);
        Ok(Box::new(StatelessWorkerFacet::new(
            service, config, priority,
        )?))
    }

    fn metadata(&self) -> FacetMetadata {
        default_metadata("stateless_worker", STATELESS_WORKER_FACET_DEFAULT_PRIORITY)
    }
}
