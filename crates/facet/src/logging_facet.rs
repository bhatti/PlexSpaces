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

//! Logging facet
//!
//! ## Purpose
//! Emits a debug log line before and after each intercepted method call. Logging is gated on
//! `tracing::enabled!` so the disabled path costs nothing.

use async_trait::async_trait;
use serde_json::Value;
use std::any::Any;
use std::collections::HashMap;

use crate::facet::{Facet, FacetError, InterceptResult};

/// Logging facet - logs all method calls
pub struct LoggingFacet {
    config: Value,
    priority: i32,
    level: String,
}

/// Default priority for LoggingFacet
pub const LOGGING_FACET_DEFAULT_PRIORITY: i32 = 900;

impl LoggingFacet {
    /// Create a new logging facet
    pub fn new(config: Value, priority: i32) -> Self {
        let level = config
            .get("level")
            .and_then(|v| v.as_str())
            .unwrap_or("INFO")
            .to_string();
        LoggingFacet {
            config,
            priority,
            level,
        }
    }
}

#[async_trait]
impl Facet for LoggingFacet {
    fn facet_type(&self) -> &str {
        "logging"
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }

    async fn on_attach(&mut self, actor_id: &str, _config: Value) -> Result<(), FacetError> {
        tracing::debug!(actor_id = %actor_id, "Logging facet attached to actor");
        Ok(())
    }

    async fn on_detach(&mut self, actor_id: &str) -> Result<(), FacetError> {
        tracing::debug!(actor_id = %actor_id, "Logging facet detached from actor");
        Ok(())
    }

    async fn before_method(
        &self,
        method: &str,
        args: &[u8],
        _headers: &HashMap<String, String>,
    ) -> Result<InterceptResult, FacetError> {
        tracing::debug!(level = %self.level, method = %method, args_bytes = args.len(), "Calling method");
        Ok(InterceptResult::Continue)
    }

    async fn after_method(
        &self,
        method: &str,
        _args: &[u8],
        result: &[u8],
        _headers: &HashMap<String, String>,
    ) -> Result<InterceptResult, FacetError> {
        tracing::debug!(level = %self.level, method = %method, result_bytes = result.len(), "Method returned");
        Ok(InterceptResult::Continue)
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
    async fn logging_facet_never_intercepts() {
        let mut facet = LoggingFacet::new(serde_json::json!({"level": "DEBUG"}), 10);
        facet.on_attach("a", Value::Null).await.unwrap();

        let before = facet.before_method("m", b"x", &HashMap::new()).await.unwrap();
        let after = facet
            .after_method("m", b"x", b"y", &HashMap::new())
            .await
            .unwrap();

        assert!(matches!(before, InterceptResult::Continue));
        assert!(matches!(after, InterceptResult::Continue));
        assert_eq!(facet.facet_type(), "logging");
        assert_eq!(facet.get_priority(), 10);
        assert_eq!(facet.get_config()["level"], "DEBUG");
        facet.on_detach("a").await.unwrap();
    }

    #[test]
    fn level_defaults_to_info() {
        assert_eq!(LoggingFacet::new(Value::Null, 1).level, "INFO");
    }
}
