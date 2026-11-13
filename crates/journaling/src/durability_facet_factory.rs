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


//! Factory for `DurabilityFacet`.
//!
//! ## Why
//! The facet registry creates facets from JSON config. The factory binds the injected
//! `JournalStorage` to every facet it creates.

use crate::DurabilityFacet;
use async_trait::async_trait;
use plexspaces_facet::{priority_from_config, Facet, FacetError, FacetFactory, FacetMetadata};
use plexspaces_service_traits::JournalStorage;
use serde_json::Value;
use std::sync::Arc;

/// Priority used when the facet config does not set one.
const DURABILITY_FACET_FACTORY_DEFAULT_PRIORITY: i32 = 90;

/// Facet factory for DurabilityFacet
///
/// ## Purpose
/// Creates DurabilityFacet instances backed by the injected JournalStorage.
/// DurabilityFacet enables checkpoint-based state persistence (Restate-inspired).
pub struct DurabilityFacetFactory {
    journal_storage: Arc<dyn JournalStorage>,
}

impl DurabilityFacetFactory {
    /// Create a new DurabilityFacetFactory
    ///
    /// ## Arguments
    /// * `journal_storage` - JournalStorage handed to every created facet
    pub fn new(journal_storage: Arc<dyn JournalStorage>) -> Self {
        Self { journal_storage }
    }
}

#[async_trait]
impl FacetFactory for DurabilityFacetFactory {
    async fn create(&self, config: Value) -> Result<Box<dyn Facet>, FacetError> {
        let priority = priority_from_config(&config, DURABILITY_FACET_FACTORY_DEFAULT_PRIORITY)?;

        Ok(Box::new(DurabilityFacet::new(
            self.journal_storage.clone(),
            config,
            priority,
        )))
    }

    fn metadata(&self) -> FacetMetadata {
        FacetMetadata {
            facet_type: "durability".to_string(),
            attached_at: std::time::Instant::now(),
            config: Value::Null,
            priority: DURABILITY_FACET_FACTORY_DEFAULT_PRIORITY,
        }
    }
}

#[cfg(all(test, feature = "sqlite-backend"))]
mod tests {
    use super::*;
    use crate::SqliteJournalStorage;

    async fn factory() -> DurabilityFacetFactory {
        DurabilityFacetFactory::new(Arc::new(SqliteJournalStorage::new(":memory:").await.unwrap()))
    }

    #[tokio::test]
    async fn creates_durability_facet_with_config_priority() {
        let facet = factory().await.create(serde_json::json!({"priority": 120})).await.unwrap();
        assert_eq!(facet.facet_type(), "durability");
        assert_eq!(facet.get_priority(), 120);
    }

    #[tokio::test]
    async fn uses_default_priority_and_metadata() {
        let factory = factory().await;
        let facet = factory.create(serde_json::json!({})).await.unwrap();
        assert_eq!(facet.get_priority(), 90);

        let metadata = factory.metadata();
        assert_eq!(metadata.facet_type, "durability");
        assert_eq!(metadata.priority, 90);
    }
}
