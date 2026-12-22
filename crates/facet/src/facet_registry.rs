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

//! [`FacetRegistry`] maps a facet type name to a [`FacetFactory`], so facets can be created from
//! declarative config (app specs, WASM actor config). Factories that need node services live in
//! the actor crate, which sees both this crate and the services; the registry stays
//! dependency-free.

use async_trait::async_trait;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;

use crate::facet::{Facet, FacetError, FacetMetadata};
use plexspaces_proto::facets::v1::BuiltInFacetType;

/// Roadmap facet types without a factory. Asking for one is `NotImplemented`, not a typo
/// (`NotFound`); an entry leaves this list when its factory is registered.
const ROADMAP_FACETS: [BuiltInFacetType; 1] = [BuiltInFacetType::Mobility];

/// Registry for available facet implementations
pub struct FacetRegistry {
    factories: HashMap<String, Arc<dyn FacetFactory>>,
}

/// Factory for creating facet instances
#[async_trait]
pub trait FacetFactory: Send + Sync {
    /// Create a new facet instance
    async fn create(&self, config: Value) -> Result<Box<dyn Facet>, FacetError>;

    /// Get facet metadata
    fn metadata(&self) -> FacetMetadata;
}

impl Default for FacetRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl FacetRegistry {
    /// Creates a new empty facet registry
    pub fn new() -> Self {
        FacetRegistry {
            factories: HashMap::new(),
        }
    }

    /// Register a facet factory
    pub fn register(&mut self, facet_type: String, factory: Arc<dyn FacetFactory>) {
        self.factories.insert(facet_type, factory);
    }

    /// Create a facet instance
    pub async fn create_facet(
        &self,
        facet_type: &str,
        config: Value,
    ) -> Result<Box<dyn Facet>, FacetError> {
        let factory =
            self.factories
                .get(facet_type)
                .ok_or_else(|| {
                    match BuiltInFacetType::from_str_name(&facet_type.to_uppercase()) {
                        Some(roadmap) if ROADMAP_FACETS.contains(&roadmap) => {
                            FacetError::NotImplemented(facet_type.to_string())
                        }
                        _ => FacetError::NotFound(facet_type.to_string()),
                    }
                })?;

        factory.create(config).await
    }

    /// List available facet types
    pub fn list_types(&self) -> Vec<String> {
        self.factories.keys().cloned().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::logging_facet::{LoggingFacet, LOGGING_FACET_DEFAULT_PRIORITY};

    struct LoggingFactory;

    #[async_trait]
    impl FacetFactory for LoggingFactory {
        async fn create(&self, config: Value) -> Result<Box<dyn Facet>, FacetError> {
            Ok(Box::new(LoggingFacet::new(
                config,
                LOGGING_FACET_DEFAULT_PRIORITY,
            )))
        }

        fn metadata(&self) -> FacetMetadata {
            FacetMetadata {
                facet_type: "logging".to_string(),
                priority: LOGGING_FACET_DEFAULT_PRIORITY,
                attached_at: std::time::Instant::now(),
                config: Value::Null,
            }
        }
    }

    #[tokio::test]
    async fn a_roadmap_facet_without_a_factory_is_not_implemented_and_a_typo_is_not_found() {
        let registry = FacetRegistry::new();
        for name in ["mobility"] {
            let error = registry
                .create_facet(name, Value::Null)
                .await
                .err()
                .unwrap();
            assert!(
                matches!(&error, FacetError::NotImplemented(n) if n == name),
                "{error:?}"
            );
        }
        let error = registry
            .create_facet("mobilty", Value::Null)
            .await
            .err()
            .unwrap();
        assert!(matches!(error, FacetError::NotFound(_)), "{error:?}");
    }

    #[tokio::test]
    async fn new_registry_has_no_types() {
        assert!(FacetRegistry::new().list_types().is_empty());
    }

    #[tokio::test]
    async fn registered_factory_creates_facet() {
        let mut registry = FacetRegistry::new();
        registry.register("logging".to_string(), Arc::new(LoggingFactory));

        let facet = registry
            .create_facet("logging", serde_json::json!({}))
            .await
            .unwrap();

        assert_eq!(facet.facet_type(), "logging");
        assert_eq!(registry.list_types(), vec!["logging"]);
    }

    #[tokio::test]
    async fn unknown_type_is_not_found() {
        let registry = FacetRegistry::new();

        let err = registry
            .create_facet("nope", Value::Null)
            .await
            .err()
            .expect("unknown type must fail");

        assert!(matches!(err, FacetError::NotFound(t) if t == "nope"));
    }
}
