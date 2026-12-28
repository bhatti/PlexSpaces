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

//! `rbac` facet: the roles a user must hold (any one) to message the actor.
//!
//! The facet only declares the requirement; the registry enforces it on delivery for calls made
//! by a verified user, so the check happens before a passivated virtual actor is activated and
//! the same way over gRPC, HTTP and WebSocket. It has no interceptors: a facet sees message
//! headers, never the caller's verified identity.

use async_trait::async_trait;
use serde_json::Value;
use std::any::Any;
use std::sync::Arc;

use crate::facet::{Facet, FacetError};
use crate::facet::FacetMetadata;
use crate::facet_registry::FacetFactory;

/// Facet type name, as used in a spawn spec's `facets`.
pub const RBAC_FACET_TYPE: &str = "rbac";

/// Priority is irrelevant (no interceptors); the container needs a value.
const RBAC_FACET_PRIORITY: i32 = 0;

/// Declares the roles that may message an actor.
pub struct RbacFacet {
    roles: Arc<[String]>,
    config: Value,
}

impl RbacFacet {
    /// Builds the facet from `{"roles": ["operator", ...]}`.
    ///
    /// # Errors
    /// `roles` missing, empty, not strings, or a role the node would not accept in a token
    /// (`plexspaces_common::is_valid_role`): an actor that declares roles nobody can hold must
    /// not start, because it would silently be unreachable.
    pub fn new(config: Value) -> Result<Self, FacetError> {
        let invalid = |why: &str| FacetError::InvalidConfig(format!("rbac: {why}"));
        let list = config
            .get("roles")
            .and_then(Value::as_array)
            .ok_or_else(|| invalid("`roles` must be a list of role names"))?;
        let mut roles = Vec::with_capacity(list.len());
        for role in list {
            match role.as_str() {
                Some(role) if plexspaces_common::is_valid_role(role) => roles.push(role.to_string()),
                _ => return Err(invalid("`roles` holds an invalid role name")),
            }
        }
        if roles.is_empty() {
            return Err(invalid("`roles` must name at least one role"));
        }
        Ok(Self {
            roles: roles.into(),
            config,
        })
    }

    /// The roles of which a caller must hold one.
    pub fn roles(&self) -> &Arc<[String]> {
        &self.roles
    }
}

#[async_trait]
impl Facet for RbacFacet {
    fn facet_type(&self) -> &str {
        RBAC_FACET_TYPE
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

    fn get_config(&self) -> Value {
        self.config.clone()
    }

    fn get_priority(&self) -> i32 {
        RBAC_FACET_PRIORITY
    }
}

/// Creates [`RbacFacet`]s from facet config.
pub struct RbacFacetFactory;

#[async_trait]
impl FacetFactory for RbacFacetFactory {
    async fn create(&self, config: Value) -> Result<Box<dyn Facet>, FacetError> {
        Ok(Box::new(RbacFacet::new(config)?))
    }

    fn metadata(&self) -> FacetMetadata {
        FacetMetadata {
            facet_type: RBAC_FACET_TYPE.to_string(),
            attached_at: std::time::Instant::now(),
            config: Value::Null,
            priority: RBAC_FACET_PRIORITY,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn roles_are_read_from_the_config() {
        let facet = RbacFacet::new(json!({"roles": ["operator", "auditor"]})).unwrap();
        assert_eq!(&**facet.roles(), ["operator", "auditor"]);
        assert_eq!(facet.facet_type(), RBAC_FACET_TYPE);
    }

    #[test]
    fn a_config_that_names_no_usable_role_is_refused() {
        for config in [
            json!({}),
            json!({"roles": []}),
            json!({"roles": "operator"}),
            json!({"roles": [1]}),
            json!({"roles": [""]}),
            json!({"roles": ["a,admin"]}),
            json!({"roles": ["é"]}),
            json!({"roles": ["a".repeat(65)]}),
        ] {
            assert!(RbacFacet::new(config.clone()).is_err(), "{config}");
        }
    }

    #[tokio::test]
    async fn the_factory_builds_the_facet_the_registry_reads_back() {
        let facet = RbacFacetFactory
            .create(json!({"roles": ["operator"]}))
            .await
            .unwrap();
        let rbac = facet.as_any().downcast_ref::<RbacFacet>().unwrap();
        assert_eq!(&**rbac.roles(), ["operator"]);
    }
}
