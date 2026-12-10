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

//! Schema validation facet — validates handler input against JSON Schema (draft-7).
//!
//! ## Purpose
//! Intercepts actor method calls **before** they reach the actor and validates the
//! input bytes against a registered JSON Schema for that method.  Invalid inputs are
//! rejected at the infrastructure layer; the actor never sees them.
//!
//! This is a **general-purpose** primitive.  It works for any actor handler:
//! payment transfers, API gateways, tool registries, order processors, etc.
//! There is no coupling to agent/LLM semantics.
//!
//! ## Priority
//! Default priority is **95** — runs after `VirtualActorFacet` (100) and before
//! `DurabilityFacet` (90), so invalid messages are never journaled.
//!
//! ## Configuration (app-config.toml)
//! ```toml
//! { type = "schema_validation", priority = 95, config = {
//!   validation_mode = "strict",
//!   method_schemas = {
//!     "transfer"   = "{\"type\":\"object\",\"required\":[\"to\",\"amount\"]}",
//!     "web_search" = "{\"type\":\"object\",\"required\":[\"query\"],\"properties\":{\"query\":{\"type\":\"string\",\"minLength\":1}}}",
//!   }
//! }}
//! ```
//!
//! ## Validation modes
//! - `strict` (default) — invalid input → `Reject(INVALID_ARGUMENT)` whose message names the
//!   method and carries the violation text; an ask fails with that code and a cast is counted
//!   in `plexspaces_actor_messages_rejected_total{facet="schema_validation"}`. A `ShortCircuit`
//!   with error JSON was rejected: the sender could not tell it from a normal answer.
//! - `warn` — invalid input → log warning, continue to actor
//! - `permissive` — always continue (schema is informational only)
//!
//! ## Schema registration
//! Schemas come only from the config map and are compiled when the facet is created, so a
//! bad schema fails deployment instead of the first message.
//!
//! ## Logging
//! A rejection logs the method and the number of violations at `warn`. The violation text can
//! echo the offending input value, so it is returned to the caller and logged at `debug` only.

use async_trait::async_trait;
use jsonschema::JSONSchema;
use plexspaces_facet::{
    priority_from_config, Facet, FacetError, FacetFactory, FacetMetadata, FacetRejection,
    FacetRejectionCode, InterceptResult,
};
use serde_json::Value;
use std::collections::HashMap;
use std::str::FromStr;

use crate::tenant_scope::TenantScope;

/// Default facet priority — after VirtualActorFacet (100), before DurabilityFacet (90).
pub const SCHEMA_VALIDATION_FACET_DEFAULT_PRIORITY: i32 = 95;

/// How the facet behaves when schema validation fails.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ValidationMode {
    /// Reject the message — return a structured error JSON to the caller.
    Strict,
    /// Log a warning and allow the message to continue to the actor.
    Warn,
    /// Always allow the message (schema is informational).
    Permissive,
}

impl FromStr for ValidationMode {
    type Err = FacetError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "strict" => Ok(ValidationMode::Strict),
            "warn" => Ok(ValidationMode::Warn),
            "permissive" => Ok(ValidationMode::Permissive),
            other => Err(FacetError::InvalidConfig(format!(
                "schema_validation: unknown validation_mode '{other}' \
                 (expected strict, warn or permissive)"
            ))),
        }
    }
}

/// Why an input failed its schema.
struct Violation {
    /// Number of schema errors, or 1 when the input was not JSON at all.
    error_count: usize,
    /// Human-readable detail; may quote the offending value.
    detail: String,
}

/// Schema validation facet.
///
/// Validates handler inputs against registered JSON Schemas (draft-7) using the
/// `jsonschema` crate.  Compiled validators are cached at construction time so
/// hot-path validation has no parsing overhead.
pub struct SchemaValidationFacet {
    /// Raw config stored for `get_config()`.
    config_value: Value,
    /// Facet priority.
    priority: i32,
    /// Actor this facet is attached to (set on `on_attach`, cleared on `on_detach`).
    actor_id: Option<String>,
    /// Validation mode.
    validation_mode: ValidationMode,
    /// Compiled schemas keyed by method name.
    schemas: HashMap<String, JSONSchema>,
    /// Rejection / warning counters, re-resolved with the tenant scope on `on_attach`.
    counters: ValidationCounters,
}

/// Metric handles resolved once so rejecting a message does not allocate labels.
struct ValidationCounters {
    rejections: metrics::Counter,
    warnings: metrics::Counter,
}

impl ValidationCounters {
    fn new(scope: &TenantScope) -> Self {
        Self {
            rejections: scope.counter("plexspaces_journaling_schema_validation_rejections_total"),
            warnings: scope.counter("plexspaces_journaling_schema_validation_warnings_total"),
        }
    }
}

impl std::fmt::Debug for SchemaValidationFacet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SchemaValidationFacet")
            .field("priority", &self.priority)
            .field("actor_id", &self.actor_id)
            .field("validation_mode", &self.validation_mode)
            .finish()
    }
}

impl SchemaValidationFacet {
    /// Create a new `SchemaValidationFacet`.
    ///
    /// ## Arguments
    /// * `config` — JSON configuration (see module-level docs for shape).
    /// * `priority` — Facet priority; use `SCHEMA_VALIDATION_FACET_DEFAULT_PRIORITY`.
    ///
    /// ## Errors
    /// Returns `Err(FacetError::InvalidConfig)` if any schema string in
    /// `method_schemas` is not valid JSON or cannot be compiled as JSON Schema.
    /// **Schema errors fail loudly — they are never silently swallowed.**
    pub fn new(config: Value, priority: i32) -> Result<Self, FacetError> {
        let validation_mode = match config.get("validation_mode") {
            None | Some(Value::Null) => ValidationMode::Strict,
            Some(Value::String(mode)) => mode.parse()?,
            Some(other) => {
                return Err(FacetError::InvalidConfig(format!(
                    "schema_validation: validation_mode must be a string, got {other}"
                )))
            }
        };

        let mut compiled: HashMap<String, JSONSchema> = HashMap::new();

        if let Some(schemas_obj) = config.get("method_schemas").and_then(|v| v.as_object()) {
            for (method, schema_val) in schemas_obj {
                // Parse the schema — it may be an inline JSON object or a JSON string.
                let schema_json: Value = match schema_val {
                    Value::String(s) => serde_json::from_str(s).map_err(|e| {
                        FacetError::InvalidConfig(format!(
                            "schema_validation: method '{}' has invalid JSON schema string: {}",
                            method, e
                        ))
                    })?,
                    other => other.clone(),
                };

                // Compile — full draft-7 validation via jsonschema crate.
                let validator = JSONSchema::compile(&schema_json).map_err(|e| {
                    FacetError::InvalidConfig(format!(
                        "schema_validation: method '{}' schema failed to compile: {}",
                        method, e
                    ))
                })?;

                compiled.insert(method.clone(), validator);
            }
        }

        Ok(Self {
            config_value: config,
            priority,
            actor_id: None,
            validation_mode,
            schemas: compiled,
            counters: ValidationCounters::new(&TenantScope::default()),
        })
    }

    /// Validate `input_bytes` against the schema registered for `method`.
    ///
    /// Returns `Ok(())` if valid or no schema is registered for the method.
    fn validate(&self, method: &str, input_bytes: &[u8]) -> Result<(), Violation> {
        let Some(validator) = self.schemas.get(method) else {
            return Ok(());
        };

        let instance: Value = serde_json::from_slice(input_bytes).map_err(|e| Violation {
            error_count: 1,
            detail: format!(
                "schema_validation: method '{}' — input is not valid JSON: {}",
                method, e
            ),
        })?;

        if let Err(errors) = validator.validate(&instance) {
            let messages: Vec<String> = errors
                .map(|e| format!("{} at {}", e, e.instance_path))
                .collect();
            return Err(Violation {
                error_count: messages.len(),
                detail: format!(
                    "schema_validation: method '{}' failed ({} error(s)): {}",
                    method,
                    messages.len(),
                    messages.join("; ")
                ),
            });
        }

        Ok(())
    }

    /// The rejection the sender sees: the failed method and the violation text.
    fn rejection(method: &str, error_detail: &str) -> FacetRejection {
        FacetRejection::new(
            FacetRejectionCode::FacetRejectionCodeInvalidArgument,
            format!("schema validation failed for method {method}: {error_detail}"),
        )
    }
}

#[async_trait]
impl Facet for SchemaValidationFacet {
    fn facet_type(&self) -> &str {
        "schema_validation"
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }

    async fn on_attach(&mut self, actor_id: &str, config: Value) -> Result<(), FacetError> {
        self.counters = ValidationCounters::new(&TenantScope::from_attach_config(&config));
        self.actor_id = Some(actor_id.to_string());
        if tracing::enabled!(tracing::Level::DEBUG) {
            tracing::debug!(
                actor_id = actor_id,
                mode = ?self.validation_mode,
                "SchemaValidationFacet attached"
            );
        }
        Ok(())
    }

    async fn on_detach(&mut self, _actor_id: &str) -> Result<(), FacetError> {
        self.actor_id = None;
        Ok(())
    }

    /// Validate the input before the actor processes it.
    ///
    /// - `strict` mode: invalid → `Reject` with `INVALID_ARGUMENT` (actor never called)
    /// - `warn` mode: invalid → log warning, return `Continue`
    /// - `permissive` mode: always `Continue`
    async fn before_method(
        &self,
        method: &str,
        args: &[u8],
        _headers: &HashMap<String, String>,
    ) -> Result<InterceptResult, FacetError> {
        if self.validation_mode == ValidationMode::Permissive {
            return Ok(InterceptResult::Continue);
        }

        let Err(violation) = self.validate(method, args) else {
            return Ok(InterceptResult::Continue);
        };
        let actor_id = self.actor_id.as_deref().unwrap_or("<unknown>");
        if tracing::enabled!(tracing::Level::DEBUG) {
            tracing::debug!(actor_id, method, detail = %violation.detail, "Schema violation detail");
        }
        match self.validation_mode {
            ValidationMode::Strict => {
                tracing::warn!(
                    actor_id,
                    method,
                    errors = violation.error_count,
                    "SchemaValidationFacet: rejecting invalid input"
                );
                self.counters.rejections.increment(1);
                Ok(InterceptResult::Reject(Self::rejection(method, &violation.detail)))
            }
            ValidationMode::Warn => {
                tracing::warn!(
                    actor_id,
                    method,
                    errors = violation.error_count,
                    "SchemaValidationFacet: validation warning (warn mode, continuing)"
                );
                self.counters.warnings.increment(1);
                Ok(InterceptResult::Continue)
            }
            ValidationMode::Permissive => Ok(InterceptResult::Continue),
        }
    }

    fn get_config(&self) -> Value {
        self.config_value.clone()
    }

    fn get_priority(&self) -> i32 {
        self.priority
    }
}

/// Factory for creating `SchemaValidationFacet` instances.
///
/// ## Purpose
/// Creates `SchemaValidationFacet` instances for method-keyed JSON Schema validation.
/// No external runtime dependencies — schemas are compiled from config at construction
/// time and fail loudly on invalid JSON or bad schema syntax.
pub struct SchemaValidationFacetFactory;

#[async_trait]
impl FacetFactory for SchemaValidationFacetFactory {
    async fn create(&self, config: Value) -> Result<Box<dyn Facet>, FacetError> {
        let priority = priority_from_config(&config, SCHEMA_VALIDATION_FACET_DEFAULT_PRIORITY)?;

        // SchemaValidationFacet::new fails on invalid schemas — surfaces at deploy time.
        Ok(Box::new(SchemaValidationFacet::new(config, priority)?))
    }

    fn metadata(&self) -> FacetMetadata {
        FacetMetadata {
            facet_type: "schema_validation".to_string(),
            attached_at: std::time::Instant::now(),
            config: Value::Null,
            priority: SCHEMA_VALIDATION_FACET_DEFAULT_PRIORITY,
        }
    }
}

#[cfg(test)]
#[path = "schema_validation_facet_tests.rs"]
mod tests;
