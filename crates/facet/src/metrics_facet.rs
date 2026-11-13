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

//! Metrics facet
//!
//! ## Purpose
//! Counts completed and failed method calls for the actor it is attached to and exports them
//! through the `metrics` crate.
//!
//! ## Metrics
//! - `plexspaces_facet_metrics_calls_total` (counter, no labels)
//! - `plexspaces_facet_metrics_errors_total` (counter, no labels)
//!
//! The method name is deliberately not a label: method names are caller-controlled and would
//! make the series count unbounded.

use async_trait::async_trait;
use serde_json::Value;
use std::any::Any;
use std::collections::HashMap;

use crate::facet::{ErrorHandling, Facet, FacetError, InterceptResult};

/// Default priority for MetricsFacet
pub const METRICS_FACET_DEFAULT_PRIORITY: i32 = 800;

/// Metrics facet - counts method calls and errors
pub struct MetricsFacet {
    config: Value,
    priority: i32,
}

impl MetricsFacet {
    /// Create a new metrics facet
    pub fn new(config: Value, priority: i32) -> Self {
        MetricsFacet { config, priority }
    }
}

#[async_trait]
impl Facet for MetricsFacet {
    fn facet_type(&self) -> &str {
        "metrics"
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }

    async fn on_attach(&mut self, _actor_id: &str, _config: Value) -> Result<(), FacetError> {
        Ok(())
    }

    async fn on_detach(&mut self, _actor_id: &str) -> Result<(), FacetError> {
        Ok(())
    }

    async fn after_method(
        &self,
        _method: &str,
        _args: &[u8],
        _result: &[u8],
        _headers: &HashMap<String, String>,
    ) -> Result<InterceptResult, FacetError> {
        metrics::counter!("plexspaces_facet_metrics_calls_total").increment(1);
        Ok(InterceptResult::Continue)
    }

    async fn on_error(&self, _method: &str, _error: &str) -> Result<ErrorHandling, FacetError> {
        metrics::counter!("plexspaces_facet_metrics_errors_total").increment(1);
        Ok(ErrorHandling::Propagate)
    }

    fn get_config(&self) -> Value {
        self.config.clone()
    }

    fn get_priority(&self) -> i32 {
        self.priority
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn metrics_facet_observes_without_altering_calls() {
        let mut facet = MetricsFacet::new(Value::Null, METRICS_FACET_DEFAULT_PRIORITY);
        facet.on_attach("a", Value::Null).await.unwrap();

        let before = facet.before_method("m", b"x", &HashMap::new()).await.unwrap();
        let after = facet
            .after_method("m", b"x", b"y", &HashMap::new())
            .await
            .unwrap();
        let handling = facet.on_error("m", "boom").await.unwrap();

        assert!(matches!(before, InterceptResult::Continue));
        assert!(matches!(after, InterceptResult::Continue));
        assert!(matches!(handling, ErrorHandling::Propagate));
        assert_eq!(facet.facet_type(), "metrics");
        assert_eq!(facet.get_priority(), METRICS_FACET_DEFAULT_PRIORITY);
        facet.on_detach("a").await.unwrap();
    }
}
