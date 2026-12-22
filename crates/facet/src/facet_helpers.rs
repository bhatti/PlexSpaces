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

//! Helpers that read facet config out of proto `Facet` messages (app specs, `ChildSpec`, WASM
//! `app-config.toml`) and build facets from keyed JSON, so every entry point parses facet config
//! the same way.

use crate::{Facet, FacetContainer, FacetError, FacetRegistry};
use plexspaces_proto::common::v1::Facet as ProtoFacet;
use serde_json::Value;
use std::collections::HashMap;

/// Config of the first proto facet of `facet_type`, or `None`.
pub fn extract_facet_config(facets: &[ProtoFacet], facet_type: &str) -> Option<Value> {
    for facet in facets {
        if facet.r#type == facet_type {
            return Some(proto_config_to_value(&facet.config));
        }
    }
    None
}

/// Whether `facets` contains `facet_type`.
pub fn has_facet_type(facets: &[ProtoFacet], facet_type: &str) -> bool {
    facets.iter().any(|f| f.r#type == facet_type)
}

/// Configs of every proto facet of `facet_type` (a type may repeat, though rarely).
pub fn extract_all_facet_configs(facets: &[ProtoFacet], facet_type: &str) -> Vec<Value> {
    facets
        .iter()
        .filter(|f| f.r#type == facet_type)
        .map(|f| proto_config_to_value(&f.config))
        .collect()
}

/// Builds one facet from JSON config through the registry (for configs that are JSON, such as
/// `VirtualActorMetadata.facet_config`, rather than proto).
pub async fn create_facet_from_json(
    facet_type: &str,
    config: Value,
    facet_registry: &FacetRegistry,
) -> Result<Box<dyn Facet>, FacetError> {
    let facet = facet_registry.create_facet(facet_type, config).await?;

    Ok(facet)
}

/// Builds facets from keyed JSON, `{"<facet_type>": {...}}`, in key order.
///
/// A facet that cannot be built (unknown type, bad config, missing dependency such as a journal
/// storage) is logged at error level and skipped so one bad entry does not block the rest. A
/// non-object yields none. There is no flat format: `{"idle_timeout": ...}` reads as an unknown
/// facet type `idle_timeout`.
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

/// Whether the actor's container has a facet of `facet_type` attached.
pub async fn has_facet_attached(
    facet_container: &std::sync::Arc<tokio::sync::RwLock<FacetContainer>>,
    facet_type: &str,
) -> bool {
    let facets_guard = facet_container.read().await;
    facets_guard.list_facets().contains(&facet_type.to_string())
}

/// Keyed facet config for virtual-actor type registration, from SDK facet objects and/or proto
/// facets. Trait-object facets win over proto facets of the same type. With neither, it returns
/// the default `virtual_actor` config so a registered type is always activatable.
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

    if let Some(proto_facets) = proto_facets {
        for facet in proto_facets {
            let facet_type = &facet.r#type;
            let config = proto_config_to_value(&facet.config);
            facet_configs.insert(facet_type.clone(), config);
        }
    }

    if let Some(facets) = facets {
        for facet in facets {
            let facet_type = facet.facet_type();
            let config = facet.get_config();
            facet_configs.insert(facet_type.to_string(), config);
        }
    }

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

/// Proto `map<string,string>` to a JSON object; values that parse as JSON keep their type, the
/// rest stay strings.
fn proto_config_to_value(config_map: &HashMap<String, String>) -> Value {
    let mut map = serde_json::Map::new();
    for (key, value) in config_map {
        match serde_json::from_str::<Value>(value) {
            Ok(json_value) => {
                map.insert(key.clone(), json_value);
            }
            Err(_) => {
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
        assert_eq!(
            priority_from_config(&serde_json::json!({}), 50).unwrap(),
            50
        );
        assert_eq!(
            priority_from_config(&serde_json::json!({"priority": 75}), 50).unwrap(),
            75
        );
        assert_eq!(
            priority_from_config(&serde_json::json!({"priority": -5}), 50).unwrap(),
            -5
        );
        for bad in [
            serde_json::json!({"priority": 4294967296i64}),
            serde_json::json!({"priority": "high"}),
            serde_json::json!({"priority": 1.5}),
        ] {
            assert!(matches!(
                priority_from_config(&bad, 50),
                Err(FacetError::InvalidConfig(_))
            ));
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
        registry.register(
            "logging".to_string(),
            std::sync::Arc::new(NamedFacetFactory("logging")),
        );
        registry
    }

    #[tokio::test]
    async fn keyed_config_creates_each_registered_facet() {
        let registry = registry_with_logging();

        let facets =
            create_facets_from_config(&serde_json::json!({"logging": {}}), &registry).await;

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
        assert!(create_facets_from_config(&config, &registry)
            .await
            .is_empty());

        // No flat/legacy format: bare keys are facet types, and none of these is registered.
        let flat = serde_json::json!({"idle_timeout": "5m", "activation_strategy": "lazy"});
        assert!(create_facets_from_config(&flat, &registry).await.is_empty());

        let mixed = serde_json::json!({"unregistered": {}, "logging": {}});
        assert_eq!(create_facets_from_config(&mixed, &registry).await.len(), 1);
    }

    #[tokio::test]
    async fn non_object_and_empty_config_create_nothing() {
        let registry = registry_with_logging();

        for config in [
            Value::Null,
            serde_json::json!({}),
            serde_json::json!("logging"),
        ] {
            assert!(create_facets_from_config(&config, &registry)
                .await
                .is_empty());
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
