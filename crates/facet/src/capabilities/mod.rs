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

//! Capability Provider Facets
//!
//! This module implements WasmCloud-style capability providers as facets,
//! providing a unified extension model for actors.
//!
//! ## Design Note
//! Capabilities are just facets with I/O focus. There's no separate `CapabilityFacet` trait;
//! all capabilities implement the standard `Facet` trait. If namespace/contract information
//! is needed, it can be stored in facet metadata/config.

pub mod blob_storage;
pub mod http_client;
pub mod keyvalue;
pub mod locks;
pub mod process_groups;
pub mod registry;
pub mod secrets;
pub mod stateless_worker;
pub mod streaming;
pub mod transaction;

use serde_json::Value;

use crate::FacetError;

/// Keys the facet container or node adds to a capability facet's config; they are not the
/// actor's settings.
const RESERVED_KEYS: [&str; 3] = ["priority", "_tenant_id", "_namespace"];

/// Whether `key` is one the container or node adds (not a setting of the actor).
pub(crate) fn is_container_key(key: &str) -> bool {
    RESERVED_KEYS.contains(&key)
}

/// Parses the actor's own settings of a capability facet: the container's keys are removed
/// first and any other unknown key is refused (a typo must not silently drop a limit). A null
/// config is the defaults.
///
/// ## Errors
/// [`FacetError::InvalidConfig`] naming `facet`.
pub(crate) fn parse_settings<T>(facet: &str, config: &Value) -> Result<T, FacetError>
where
    T: Default + serde::de::DeserializeOwned,
{
    let mut own = config.clone();
    if let Some(keys) = own.as_object_mut() {
        RESERVED_KEYS.iter().for_each(|key| {
            keys.remove(*key);
        });
    }
    if own.is_null() {
        return Ok(T::default());
    }
    serde_json::from_value(own)
        .map_err(|e| FacetError::InvalidConfig(format!("{facet} config: {e}")))
}

/// Reads the actor's tenant and namespace from a capability facet's attach config.
///
/// `FacetContainer::attach_with_tenant_context` injects `_tenant_id` and `_namespace`. Every
/// capability facet scopes its backend calls with them, so attaching without a tenant is
/// rejected: `_tenant_id` must be present and non-empty, and `_namespace` must be present (the
/// empty namespace is a valid namespace).
///
/// ## Errors
/// [`FacetError::InvalidConfig`] naming `facet` and the missing key.
pub fn attach_scope(facet: &str, config: &Value) -> Result<(String, String), FacetError> {
    let key = |name: &str| {
        config.get(name).and_then(Value::as_str).ok_or_else(|| {
            FacetError::InvalidConfig(format!(
                "{facet} needs {name} in its attach config (set by the actor)"
            ))
        })
    };
    let tenant_id = key("_tenant_id")?;
    if tenant_id.is_empty() {
        return Err(FacetError::InvalidConfig(format!(
            "{facet} needs a non-empty _tenant_id in its attach config"
        )));
    }
    Ok((tenant_id.to_string(), key("_namespace")?.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn scope_requires_non_empty_tenant_and_present_namespace() {
        let ok = attach_scope("F", &json!({"_tenant_id": "t", "_namespace": ""})).unwrap();
        assert_eq!(ok, ("t".to_string(), String::new()));

        for bad in [
            json!({}),
            json!({"_namespace": "ns"}),
            json!({"_tenant_id": "", "_namespace": "ns"}),
            json!({"_tenant_id": "t"}),
            Value::Null,
        ] {
            assert!(
                matches!(attach_scope("F", &bad), Err(FacetError::InvalidConfig(_))),
                "{bad} must be rejected"
            );
        }
    }
}
