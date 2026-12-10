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

//! Factory for the secrets facet.

use std::sync::Arc;

use async_trait::async_trait;
use plexspaces_facet::capabilities::secrets::{SecretsFacet, SECRETS_FACET_DEFAULT_PRIORITY};
use plexspaces_facet::{Facet, FacetError, FacetFactory, FacetMetadata};
use serde_json::Value;

use super::config::{config_priority, default_metadata};
use crate::ServiceLocator;

/// Factory for creating SecretsFacet instances.
///
/// ## Purpose
/// Creates facets over the node's secrets provider (already behind the allow-list). It is
/// looked up when a facet is created, not when the factory is built, and a node without
/// `runtime.secrets` has none: creating the facet is then a configuration error.
pub struct SecretsFacetFactory {
    service_locator: Arc<dyn ServiceLocator>,
}

impl SecretsFacetFactory {
    /// Creates the factory over the node's locator.
    pub fn new(service_locator: Arc<dyn ServiceLocator>) -> Self {
        Self { service_locator }
    }
}

#[async_trait]
impl FacetFactory for SecretsFacetFactory {
    async fn create(&self, config: Value) -> Result<Box<dyn Facet>, FacetError> {
        let service = self
            .service_locator
            .get_secrets_provider()
            .await
            .ok_or_else(|| {
                FacetError::ConfigurationError("secrets are not configured on this node".into())
            })?;
        let priority = config_priority(&config, SECRETS_FACET_DEFAULT_PRIORITY);
        Ok(Box::new(SecretsFacet::new(service, config, priority)?))
    }

    fn metadata(&self) -> FacetMetadata {
        default_metadata("secrets", SECRETS_FACET_DEFAULT_PRIORITY)
    }
}
