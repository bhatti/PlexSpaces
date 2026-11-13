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

//! Facet extraction helpers for proto configurations
//!
//! ## Purpose
//! Provides helper functions to extract facet configurations from proto Facet messages.
//! Used by WASM applications, Rust applications, and actor factories to consistently
//! extract facet configs and check for specific facet types.
//!
//! ## Design Principles
//! - **Proto-First**: Works with proto Facet messages directly
//! - **Consistent**: Same extraction logic for all facets (virtual_actor, durability, timer, etc.)
//! - **Production-Grade**: Handles errors gracefully, supports all facet types

use crate::{Facet, FacetContainer, FacetError, FacetRegistry};
use plexspaces_proto::common::v1::Facet as ProtoFacet;
use serde_json::Value;
use std::collections::HashMap;

/// Extract facet config from proto facets by type
///
/// ## Purpose
/// Searches through proto facets to find a facet of the specified type and returns its config.
/// Used to extract facet configurations (e.g., virtual_actor config, durability config) from ChildSpec.
///
/// ## Arguments
/// * `facets` - Vector of proto Facet configurations
/// * `facet_type` - Facet type to search for (e.g., "virtual_actor", "durability", "timer")
///
/// ## Returns
/// `Some(Value)` if facet type found, `None` otherwise
///
/// ## Example
/// ```rust,ignore
/// use plexspaces_facet::facet_helpers::extract_facet_config;
///
/// let facets = vec![
///     ProtoFacet {
///         r#type: "virtual_actor".to_string(),
///         config: HashMap::new(),
///         ..
///     },
/// ];
/// let config = extract_facet_config(&facets, "virtual_actor");
/// ```
pub fn extract_facet_config(facets: &[ProtoFacet], facet_type: &str) -> Option<Value> {
    for facet in facets {
        if facet.r#type == facet_type {
            return Some(proto_config_to_value(&facet.config));
        }
    }
    None
}

/// Check if a facet type is present in proto facets
///
/// ## Purpose
/// Checks if a specific facet type exists in the proto facets list.
/// Used to determine if an actor has a particular facet (e.g., virtual_actor, durability).
///
/// ## Arguments
/// * `facets` - Vector of proto Facet configurations
/// * `facet_type` - Facet type to check for
///
/// ## Returns
/// `true` if facet type is present, `false` otherwise
pub fn has_facet_type(facets: &[ProtoFacet], facet_type: &str) -> bool {
    facets.iter().any(|f| f.r#type == facet_type)
}

/// Extract all facet configs by type
///
/// ## Purpose
/// Extracts configs for all facets matching the specified type.
/// Returns a vector since some facet types may appear multiple times (though rare).
///
/// ## Arguments
/// * `facets` - Vector of proto Facet configurations
/// * `facet_type` - Facet type to extract
///
/// ## Returns
/// Vector of facet configs (Value) for the specified facet type
pub fn extract_all_facet_configs(facets: &[ProtoFacet], facet_type: &str) -> Vec<Value> {
    facets
        .iter()
        .filter(|f| f.r#type == facet_type)
        .map(|f| proto_config_to_value(&f.config))
        .collect()
}

/// Create facet from JSON config (for VirtualActorMetadata and other JSON-based configs)
///
/// ## Purpose
/// Creates a facet instance from JSON config using FacetRegistry.
/// Used when facet config comes from JSON (e.g., VirtualActorMetadata.facet_config)
/// rather than proto Facet message.
///
/// ## Arguments
/// * `facet_type` - Facet type (e.g., "virtual_actor", "durability", "timer", "reminder")
/// * `config` - JSON config value
/// * `facet_registry` - FacetRegistry to create facet instances
///
/// ## Returns
/// `Ok(Box<dyn Facet>)` if facet was created successfully
/// `Err(FacetError)` if facet type not found or creation failed
///
/// ## Example
/// ```rust,ignore
/// use plexspaces_facet::facet_helpers::create_facet_from_json;
///
/// let config = serde_json::json!({
///     "idle_timeout": "5m",
///     "activation_strategy": "lazy"
/// });
/// let facet = create_facet_from_json("virtual_actor", config, &facet_registry).await?;
/// ```
pub async fn create_facet_from_json(
    facet_type: &str,
    config: Value,
    facet_registry: &FacetRegistry,
) -> Result<Box<dyn Facet>, FacetError> {
    let facet = facet_registry.create_facet(facet_type, config).await?;

    Ok(facet)
}

/// Create facets from facet config JSON (for virtual actor type activation)
///
/// ## Purpose
/// Creates facets from the keyed `facet_config` JSON stored for a virtual actor type or
/// declared in an application spec, e.g. `{"virtual_actor": {...}, "durability": {...}}`.
///
/// ## Arguments
/// * `facet_config` - JSON object: each key is a facet type registered in `facet_registry`,
///   each value that facet's config. Anything that is not an object yields no facets.
/// * `facet_registry` - FacetRegistry to create facet instances
///
/// ## Returns
/// The facets that could be created, in the object's key order. A facet that cannot be created
/// (unknown type, invalid config, missing dependency such as a journal storage) is logged at
/// error level and skipped, so one bad entry does not prevent the others.
///
/// There is no flat/legacy format: a bare `{"idle_timeout": ...}` object is read as facet types
/// named `idle_timeout`, which are unknown and skipped.
pub async fn create_facets_from_config(
    facet_config: &Value,
    facet_registry: &FacetRegistry,
) -> Vec<Box<dyn Facet>> {
    let Some(config_obj) = facet_config.as_object() else {
        return Vec::new();
    };

    let mut facets = Vec::with_capacity(config_obj.len());
    for (facet_type, config_value) in config_obj {
        match create_facet_from_json(facet_type, config_value.clone(), facet_registry).await {
            Ok(facet) => facets.push(facet),
            Err(e) => tracing::error!(
                facet_type = %facet_type,
                error = %e,
                "Failed to create facet from config (skipping)"
            ),
        }
    }
    if tracing::enabled!(tracing::Level::DEBUG) && !facets.is_empty() {
        tracing::debug!(created = facets.len(), "Created facets from JSON config");
    }
    facets
}

/// Check if a facet type is attached to an actor
///
/// ## Purpose
/// Checks if a specific facet type is attached to an actor by examining its FacetContainer.
/// Used to verify facet attachment after actor creation (e.g., virtual_actor, durability, timer).
///
/// ## Arguments
/// * `facet_container` - Actor's facet container (from `actor.facets()`)
/// * `facet_type` - Facet type to check for (e.g., "virtual_actor", "durability", "timer")
///
/// ## Returns
/// `true` if facet type is attached, `false` otherwise
///
/// ## Example
/// ```rust,ignore
/// use plexspaces_facet::facet_helpers::has_facet_attached;
///
/// let facets_container = actor.facets();
/// let has_virtual = has_facet_attached(&facets_container, "virtual_actor").await;
/// ```
pub async fn has_facet_attached(
    facet_container: &std::sync::Arc<tokio::sync::RwLock<FacetContainer>>,
    facet_type: &str,
) -> bool {
    let facets_guard = facet_container.read().await;
    facets_guard.list_facets().contains(&facet_type.to_string())
}

/// Extract facet_config from facets for virtual actor type registration
///
/// ## Purpose
/// Extracts facet configurations from facets (either Vec<Box<dyn Facet>> or proto facets)
/// and builds a keyed JSON object suitable for virtual actor registration.
/// This ensures consistent facet_config format across SDK, WASM applications, and app-config.toml.
///
/// ## Arguments
/// * `facets` - Optional vector of facet trait objects (from SDK spawn_with_facets)
/// * `proto_facets` - Optional vector of proto facets (from WASM app-config.toml)
///
/// ## Returns
/// JSON object with facet configs keyed by facet type (e.g., `{"virtual_actor": {...}, "durability": {...}}`)
///
/// ## Design
/// - Extracts config from all facets (virtual_actor, durability, timer, etc.)
/// - Uses the keyed format virtual actor registration requires
/// - Falls back to defaults for virtual_actor if not present
/// - Consistent across SDK annotations and app-config.toml
pub fn extract_facet_config_for_registration(
    facets: Option<&[Box<dyn Facet>]>,
    proto_facets: Option<&[ProtoFacet]>,
) -> serde_json::Value {
    use plexspaces_common::to_config_str;
    use plexspaces_common::virtual_actor_config::{
        format_duration, DEFAULT_ACTIVATION_STRATEGY, DEFAULT_IDLE_TIMEOUT_SECONDS,
    };
    use std::time::Duration;

    let mut facet_configs = serde_json::Map::new();

    // Extract from proto facets (WASM app-config.toml)
    if let Some(proto_facets) = proto_facets {
        let mut extracted_types = Vec::new();
        for facet in proto_facets {
            let facet_type = &facet.r#type;
            let config = proto_config_to_value(&facet.config);
            facet_configs.insert(facet_type.clone(), config);
            extracted_types.push(facet_type.clone());
        }
    }

    // Extract from facet trait objects (SDK annotations)
    if let Some(facets) = facets {
        for facet in facets {
            let facet_type = facet.facet_type();
            // Get config from facet (if it exposes it)
            // For VirtualActorFacet, we can extract config
            // Get config from facet (get_config() returns Value directly)
            let config = facet.get_config();
            facet_configs.insert(facet_type.to_string(), config);
        }
    }

    // If no facets found, provide default virtual_actor config
    if facet_configs.is_empty() {
        facet_configs.insert(
            "virtual_actor".to_string(),
            serde_json::json!({
                "idle_timeout": format_duration(Duration::from_secs(DEFAULT_IDLE_TIMEOUT_SECONDS)),
                "activation_strategy": to_config_str(&DEFAULT_ACTIVATION_STRATEGY)
            }),
        );
    }

    serde_json::Value::Object(facet_configs)
}

/// Convert proto config map to serde_json::Value
///
/// ## Purpose
/// Converts proto's `map<string, string>` to `serde_json::Value` for facet configuration.
/// This is a simple, straightforward conversion that preserves all key-value pairs.
///
/// ## Arguments
/// * `config_map` - Proto config map (string -> string)
///
/// ## Returns
/// `serde_json::Value::Object` with all config key-value pairs
fn proto_config_to_value(config_map: &HashMap<String, String>) -> Value {
    let mut map = serde_json::Map::new();
    for (key, value) in config_map {
        // Try to parse value as JSON, fallback to string if not valid JSON
        match serde_json::from_str::<Value>(value) {
            Ok(json_value) => {
                map.insert(key.clone(), json_value);
            }
            Err(_) => {
                // Not valid JSON, treat as string
                map.insert(key.clone(), Value::String(value.clone()));
            }
        }
    }
    Value::Object(map)
}

/// Reads the optional `priority` key of a facet config.
///
/// Returns `default` when the key is absent. A present value that is not an integer within
/// `i32` range is a configuration error rather than being silently wrapped.
pub fn priority_from_config(config: &Value, default: i32) -> Result<i32, FacetError> {
    match config.get("priority") {
        None | Some(Value::Null) => Ok(default),
        Some(value) => value
            .as_i64()
            .and_then(|priority| i32::try_from(priority).ok())
            .ok_or_else(|| {
                FacetError::InvalidConfig(format!(
                    "priority must be an integer within i32 range, got {value}"
                ))
            }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn priority_from_config_defaults_and_validates() {
        assert_eq!(priority_from_config(&serde_json::json!({}), 50).unwrap(), 50);
        assert_eq!(priority_from_config(&serde_json::json!({"priority": 75}), 50).unwrap(), 75);
        assert_eq!(priority_from_config(&serde_json::json!({"priority": -5}), 50).unwrap(), -5);
        for bad in [
            serde_json::json!({"priority": 4294967296i64}),
            serde_json::json!({"priority": "high"}),
            serde_json::json!({"priority": 1.5}),
        ] {
            assert!(matches!(priority_from_config(&bad, 50), Err(FacetError::InvalidConfig(_))));
        }
    }

    #[test]
    fn test_extract_facet_config() {
        let mut config = HashMap::new();
        config.insert("idle_timeout".to_string(), "5m".to_string());

        let facets = vec![
            ProtoFacet {
                r#type: "virtual_actor".to_string(),
                config: config.clone(),
                priority: 100,
                state: HashMap::new(),
                metadata: None,
            },
            ProtoFacet {
                r#type: "durability".to_string(),
                config: HashMap::new(),
                priority: 90,
                state: HashMap::new(),
                metadata: None,
            },
        ];

        let config = extract_facet_config(&facets, "virtual_actor");
        assert!(config.is_some());
        let config_value = config.unwrap();
        let config_obj = config_value.as_object().unwrap();
        assert_eq!(
            config_obj.get("idle_timeout").unwrap().as_str().unwrap(),
            "5m"
        );
    }

    #[test]
    fn test_has_facet_type() {
        let facets = vec![ProtoFacet {
            r#type: "virtual_actor".to_string(),
            config: HashMap::new(),
            priority: 100,
            state: HashMap::new(),
            metadata: None,
        }];

        assert!(has_facet_type(&facets, "virtual_actor"));
        assert!(!has_facet_type(&facets, "durability"));
    }

    #[test]
    fn test_extract_facet_config_not_found() {
        let facets = vec![ProtoFacet {
            r#type: "durability".to_string(),
            config: HashMap::new(),
            priority: 90,
            state: HashMap::new(),
            metadata: None,
        }];

        let config = extract_facet_config(&facets, "virtual_actor");
        assert!(config.is_none());
    }

    #[test]
    fn test_extract_all_facet_configs() {
        let mut config1 = HashMap::new();
        config1.insert("idle_timeout".to_string(), "5m".to_string());

        let mut config2 = HashMap::new();
        config2.insert("idle_timeout".to_string(), "10m".to_string());

        let facets = vec![
            ProtoFacet {
                r#type: "virtual_actor".to_string(),
                config: config1,
                priority: 100,
                state: HashMap::new(),
                metadata: None,
            },
            ProtoFacet {
                r#type: "virtual_actor".to_string(),
                config: config2,
                priority: 100,
                state: HashMap::new(),
                metadata: None,
            },
            ProtoFacet {
                r#type: "durability".to_string(),
                config: HashMap::new(),
                priority: 90,
                state: HashMap::new(),
                metadata: None,
            },
        ];

        let configs = extract_all_facet_configs(&facets, "virtual_actor");
        assert_eq!(configs.len(), 2);

        let configs = extract_all_facet_configs(&facets, "durability");
        assert_eq!(configs.len(), 1);

        let configs = extract_all_facet_configs(&facets, "nonexistent");
        assert_eq!(configs.len(), 0);
    }

    #[test]
    fn test_extract_facet_config_empty_facets() {
        let facets = vec![];

        let config = extract_facet_config(&facets, "virtual_actor");
        assert!(config.is_none());

        assert!(!has_facet_type(&facets, "virtual_actor"));
    }

    struct NamedFacetFactory(&'static str);

    #[async_trait::async_trait]
    impl crate::FacetFactory for NamedFacetFactory {
        async fn create(&self, config: Value) -> Result<Box<dyn Facet>, FacetError> {
            if config.get("fail").is_some() {
                return Err(FacetError::InvalidConfig("asked to fail".to_string()));
            }
            Ok(Box::new(crate::LoggingFacet::new(config, 1)))
        }

        fn metadata(&self) -> crate::FacetMetadata {
            crate::FacetMetadata {
                facet_type: self.0.to_string(),
                priority: 1,
                attached_at: std::time::Instant::now(),
                config: Value::Null,
            }
        }
    }

    fn registry_with_logging() -> FacetRegistry {
        let mut registry = FacetRegistry::new();
        registry.register("logging".to_string(), std::sync::Arc::new(NamedFacetFactory("logging")));
        registry
    }

    #[tokio::test]
    async fn keyed_config_creates_each_registered_facet() {
        let registry = registry_with_logging();

        let facets = create_facets_from_config(&serde_json::json!({"logging": {}}), &registry).await;

        assert_eq!(facets.len(), 1);
        assert_eq!(facets[0].facet_type(), "logging");
    }

    #[tokio::test]
    async fn unknown_failing_and_flat_entries_are_skipped_without_blocking_others() {
        let registry = registry_with_logging();
        let config = serde_json::json!({
            "unregistered": {},
            "logging": {"fail": true},
        });
        assert!(create_facets_from_config(&config, &registry).await.is_empty());

        // No flat/legacy format: bare keys are facet types, and none of these is registered.
        let flat = serde_json::json!({"idle_timeout": "5m", "activation_strategy": "lazy"});
        assert!(create_facets_from_config(&flat, &registry).await.is_empty());

        let mixed = serde_json::json!({"unregistered": {}, "logging": {}});
        assert_eq!(create_facets_from_config(&mixed, &registry).await.len(), 1);
    }

    #[tokio::test]
    async fn non_object_and_empty_config_create_nothing() {
        let registry = registry_with_logging();

        for config in [Value::Null, serde_json::json!({}), serde_json::json!("logging")] {
            assert!(create_facets_from_config(&config, &registry).await.is_empty());
        }
    }

    #[test]
    fn test_proto_config_to_value_json_parsing() {
        use super::proto_config_to_value;

        let mut config = HashMap::new();
        config.insert("string_val".to_string(), "hello".to_string());
        config.insert("number_val".to_string(), "123".to_string());
        config.insert("json_val".to_string(), r#"{"nested": "value"}"#.to_string());

        let value = proto_config_to_value(&config);
        assert!(value.is_object());
        let obj = value.as_object().unwrap();

        assert_eq!(obj.get("string_val").unwrap().as_str().unwrap(), "hello");
        assert_eq!(obj.get("number_val").unwrap().as_u64().unwrap(), 123);
        assert!(obj.get("json_val").unwrap().is_object());
    }
}
