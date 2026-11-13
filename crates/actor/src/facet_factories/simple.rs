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

//! Factories for facets that need no injected service.

use async_trait::async_trait;
use plexspaces_facet::{Facet, FacetError, FacetFactory, FacetMetadata};
use serde_json::Value;

use super::config::{config_priority, default_metadata};

/// Factory for creating KeyValueFacet instances
///
/// ## Purpose
/// Creates `KeyValueFacet` instances backed by in-memory store.
/// Pass config with `"type": "redis"` or similar to use an external store.
pub struct KeyValueFacetFactory;

#[async_trait]
impl FacetFactory for KeyValueFacetFactory {
    async fn create(&self, config: Value) -> Result<Box<dyn Facet>, FacetError> {
        use plexspaces_facet::capabilities::keyvalue::{
            KeyValueFacet, KEYVALUE_FACET_DEFAULT_PRIORITY,
        };

        let priority = config_priority(&config, KEYVALUE_FACET_DEFAULT_PRIORITY);

        Ok(Box::new(KeyValueFacet::new(config, priority)?))
    }

    fn metadata(&self) -> FacetMetadata {
        default_metadata(
            "keyvalue",
            plexspaces_facet::capabilities::keyvalue::KEYVALUE_FACET_DEFAULT_PRIORITY,
        )
    }
}

/// Factory for creating HttpClientFacet instances
///
/// ## Purpose
/// Creates HttpClientFacet instances. HttpClientFacet is simple and has no dependencies.
pub struct HttpClientFacetFactory;

#[async_trait]
impl FacetFactory for HttpClientFacetFactory {
    async fn create(&self, config: Value) -> Result<Box<dyn Facet>, FacetError> {
        use plexspaces_facet::capabilities::http_client::{
            HttpClientFacet, HTTP_CLIENT_FACET_DEFAULT_PRIORITY,
        };

        let priority = config_priority(&config, HTTP_CLIENT_FACET_DEFAULT_PRIORITY);

        Ok(Box::new(HttpClientFacet::new(config, priority)))
    }

    fn metadata(&self) -> FacetMetadata {
        FacetMetadata {
            facet_type: "http_client".to_string(),
            attached_at: std::time::Instant::now(),
            config: serde_json::Value::Null,
            priority:
                plexspaces_facet::capabilities::http_client::HTTP_CLIENT_FACET_DEFAULT_PRIORITY,
        }
    }
}

/// Factory for creating EventEmitterFacet instances
///
/// ## Purpose
/// Creates EventEmitterFacet instances. EventEmitterFacet is simple and has no dependencies.
pub struct EventEmitterFacetFactory;

#[async_trait]
impl FacetFactory for EventEmitterFacetFactory {
    async fn create(&self, config: Value) -> Result<Box<dyn Facet>, FacetError> {
        use plexspaces_facet::{EventEmitterFacet, EVENT_EMITTER_FACET_DEFAULT_PRIORITY};

        let priority = config_priority(&config, EVENT_EMITTER_FACET_DEFAULT_PRIORITY);

        Ok(Box::new(EventEmitterFacet::new(config, priority)))
    }

    fn metadata(&self) -> FacetMetadata {
        default_metadata(
            "event_emitter",
            plexspaces_facet::EVENT_EMITTER_FACET_DEFAULT_PRIORITY,
        )
    }
}

/// Factory for creating LoggingFacet instances
///
/// ## Purpose
/// Creates LoggingFacet instances. LoggingFacet is simple and has no dependencies.
pub struct LoggingFacetFactory;

#[async_trait]
impl FacetFactory for LoggingFacetFactory {
    async fn create(&self, config: Value) -> Result<Box<dyn Facet>, FacetError> {
        use plexspaces_facet::{LoggingFacet, LOGGING_FACET_DEFAULT_PRIORITY};

        let priority = config_priority(&config, LOGGING_FACET_DEFAULT_PRIORITY);

        Ok(Box::new(LoggingFacet::new(config, priority)))
    }

    fn metadata(&self) -> FacetMetadata {
        default_metadata("logging", plexspaces_facet::LOGGING_FACET_DEFAULT_PRIORITY)
    }
}

/// Factory for creating MetricsFacet instances
///
/// ## Purpose
/// Creates MetricsFacet instances. MetricsFacet is simple and has no dependencies.
pub struct MetricsFacetFactory;

#[async_trait]
impl FacetFactory for MetricsFacetFactory {
    async fn create(&self, config: Value) -> Result<Box<dyn Facet>, FacetError> {
        use plexspaces_facet::{MetricsFacet, METRICS_FACET_DEFAULT_PRIORITY};

        let priority = config_priority(&config, METRICS_FACET_DEFAULT_PRIORITY);

        Ok(Box::new(MetricsFacet::new(config, priority)))
    }

    fn metadata(&self) -> FacetMetadata {
        default_metadata("metrics", plexspaces_facet::METRICS_FACET_DEFAULT_PRIORITY)
    }
}
