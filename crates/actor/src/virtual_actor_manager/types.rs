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

//! Data types of virtual actor metadata, tracking and errors.

use std::collections::HashMap;
use std::sync::Arc;

use plexspaces_common::{ActivationStrategy, RequestContext, RequestContextExt};
use plexspaces_proto::actor::v1::ActorSpawnSpec;
use tokio::sync::RwLock;

use super::manager::VirtualActorManager;
use crate::virtual_actor_lifecycle_facet::VirtualActorLifecycleFacet;
use crate::ActorId;

/// Key of per-instance virtual actor state: an actor id within its tenant.
///
/// The namespace is part of the [`ActorId`]. Keying by tenant keeps two tenants that use the
/// same actor id from sharing metadata, queued messages, activation guards or LRU tracking.
#[derive(Clone, Debug)]
pub(super) struct InstanceKey {
    pub(super) tenant_id: String,
    pub(super) actor_id: ActorId,
}

/// The parts of an instance key. It lets a map keyed by [`InstanceKey`] be queried with
/// borrowed parts ([`InstanceKeyRef`]) instead of an owned key: building an `InstanceKey`
/// clones the tenant and every string of the `ActorId`, which a per-message lookup must not pay.
pub(super) trait InstanceKeyParts {
    fn tenant_id(&self) -> &str;
    fn actor_id(&self) -> &ActorId;
}

impl InstanceKeyParts for InstanceKey {
    fn tenant_id(&self) -> &str {
        &self.tenant_id
    }

    fn actor_id(&self) -> &ActorId {
        &self.actor_id
    }
}

/// An [`InstanceKey`] that borrows its parts, for lookups.
pub(super) struct InstanceKeyRef<'a> {
    pub(super) tenant_id: &'a str,
    pub(super) actor_id: &'a ActorId,
}

impl<'a> InstanceKeyRef<'a> {
    /// Key of `actor_id` in the tenant of `ctx`.
    pub(super) fn new(ctx: &'a RequestContext, actor_id: &'a ActorId) -> Self {
        Self {
            tenant_id: ctx.tenant_id(),
            actor_id,
        }
    }
}

impl InstanceKeyParts for InstanceKeyRef<'_> {
    fn tenant_id(&self) -> &str {
        self.tenant_id
    }

    fn actor_id(&self) -> &ActorId {
        self.actor_id
    }
}

// Owned and borrowed keys hash and compare through the same parts, as `Borrow` requires.
impl std::hash::Hash for dyn InstanceKeyParts + '_ {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.tenant_id().hash(state);
        self.actor_id().hash(state);
    }
}

impl PartialEq for dyn InstanceKeyParts + '_ {
    fn eq(&self, other: &Self) -> bool {
        self.tenant_id() == other.tenant_id() && self.actor_id() == other.actor_id()
    }
}

impl Eq for dyn InstanceKeyParts + '_ {}

impl std::hash::Hash for InstanceKey {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        <dyn InstanceKeyParts as std::hash::Hash>::hash(self, state)
    }
}

impl PartialEq for InstanceKey {
    fn eq(&self, other: &Self) -> bool {
        <dyn InstanceKeyParts as PartialEq>::eq(self, other)
    }
}

impl Eq for InstanceKey {}

impl<'a> std::borrow::Borrow<dyn InstanceKeyParts + 'a> for InstanceKey {
    fn borrow(&self) -> &(dyn InstanceKeyParts + 'a) {
        self
    }
}

impl InstanceKey {
    /// Key of `actor_id` in the tenant of `ctx`.
    pub(super) fn new(ctx: &RequestContext, actor_id: &ActorId) -> Self {
        Self::for_tenant(ctx.tenant_id(), actor_id)
    }

    /// Key of `actor_id` in `tenant_id`.
    pub(super) fn for_tenant(tenant_id: &str, actor_id: &ActorId) -> Self {
        Self {
            tenant_id: tenant_id.to_string(),
            actor_id: actor_id.clone(),
        }
    }
}

/// Key of type-level virtual actor state: an actor type within a tenant and namespace.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct TypeKey {
    pub(super) tenant_id: String,
    pub(super) namespace: String,
    pub(super) actor_type: String,
}

impl TypeKey {
    pub(super) fn new(tenant_id: &str, namespace: &str, actor_type: &str) -> Self {
        Self {
            tenant_id: tenant_id.to_string(),
            namespace: namespace.to_string(),
            actor_type: actor_type.to_string(),
        }
    }

    /// Type key of the actor type in `actor_id`, within the tenant of `ctx`.
    pub(super) fn of_actor(ctx: &RequestContext, actor_id: &ActorId) -> Self {
        Self::new(ctx.tenant_id(), actor_id.namespace(), actor_id.actor_type())
    }
}

/// Virtual Actor Metadata
///
/// ## Purpose
/// Stores all metadata needed to recreate a virtual actor after suspension.
/// Per Orleans design: Virtual actors always exist (virtually) - metadata persists
/// even when the actor instance is deactivated.
///
/// ## Design Principles
/// - **Source of Truth**: VirtualActorManager is the ONLY place storing virtual actor metadata
/// - **ActorRegistry Separation**: ActorRegistry only tracks active instances and MessageSenders
/// - **No Memory Leaks**: Regular actors don't have metadata here (only in ActorRegistry)
/// - **Always Rebuildable**: All info needed to rebuild suspended actors is stored here
/// - **Proto-First**: ActorSpawnSpec is the canonical data shape
#[derive(Clone)]
pub struct VirtualActorMetadata {
    /// Canonical spawn specification – single source of truth for all actor attributes.
    pub spec: ActorSpawnSpec,
    /// Virtual actor facet (for lifecycle management)
    /// For type-level registration, this may be None (facet created from facet_config)
    pub facet: Option<Arc<RwLock<Box<dyn VirtualActorLifecycleFacet>>>>,
}

impl VirtualActorMetadata {
    /// Actor type (e.g., "GenServer", "read-state-tracker") – from spec identity.
    pub fn actor_type(&self) -> &str {
        self.spec
            .identity
            .as_ref()
            .map(|id| id.actor_type.as_str())
            .unwrap_or("")
    }

    /// Behavior kind, if set (e.g. "GenServer", "GenEvent").
    pub fn behavior_kind(&self) -> Option<&str> {
        if self.spec.behavior_kind.is_empty() {
            None
        } else {
            Some(&self.spec.behavior_kind)
        }
    }

    /// Canonical keyed facet config derived from proto facets.
    ///
    /// Returns `None` when the spec has no facets or all facets produce an empty config.
    pub fn facet_config(&self) -> Option<serde_json::Value> {
        use plexspaces_facet::facet_helpers::extract_facet_config_for_registration;
        if self.spec.facets.is_empty() {
            return None;
        }
        let cfg = extract_facet_config_for_registration(None, Some(&self.spec.facets));
        if cfg.as_object().map(|o| o.is_empty()).unwrap_or(true) {
            None
        } else {
            Some(cfg)
        }
    }

    /// Activation strategy derived from the virtual_actor facet config.
    pub fn activation_strategy(&self) -> ActivationStrategy {
        let facet_config = self.facet_config().unwrap_or(serde_json::Value::Null);
        VirtualActorManager::activation_strategy_from_facet_config(&facet_config)
    }

    /// Namespace for tenant isolation.
    pub fn namespace(&self) -> &str {
        &self.spec.namespace
    }

    /// Tenant ID.
    pub fn tenant_id(&self) -> &str {
        &self.spec.tenant_id
    }

    /// Actor config (resource requirements, etc.).
    pub fn config(&self) -> Option<&plexspaces_proto::v1::actor::ActorConfig> {
        self.spec.config.as_ref()
    }

    /// Proto-first facets.
    pub fn proto_facets(&self) -> &[plexspaces_proto::common::v1::Facet] {
        &self.spec.facets
    }

    /// Labels.
    pub fn labels(&self) -> &HashMap<String, String> {
        &self.spec.labels
    }
}

/// Active instance tracking for LRU eviction
/// Tracks active instances per actor_type with last_access time
#[derive(Clone)]
pub struct ActiveInstance {
    /// The actor ID of the active instance.
    pub actor_id: ActorId,
    /// Timestamp of the last message processed by this instance.
    pub last_access: std::time::SystemTime,
}

/// Composite key for looking up a named virtual actor definition by tenant, namespace and name.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct VirtualActorDefinitionKey {
    pub(super) tenant_id: String,
    pub(super) namespace: String,
    pub(super) name: String,
}

/// Result of removing all virtual actor metadata owned by an application namespace.
#[derive(Debug, Default, Clone)]
pub struct VirtualActorNamespaceCleanup {
    /// Removed virtual actor instance IDs.
    pub actor_ids: Vec<ActorId>,
    /// Removed type registrations.
    pub actor_types: Vec<String>,
}

/// Virtual Actor Error
#[derive(Debug, Clone, thiserror::Error)]
pub enum VirtualActorError {
    /// Actor not found
    #[error("Actor not found: {0}")]
    ActorNotFound(String),

    /// Activation failed
    #[error("Activation failed: {0}")]
    ActivationFailed(String),
}

impl VirtualActorError {
    /// Returns the proto error code for this error variant.
    pub fn code(&self) -> plexspaces_proto::actor::v1::VirtualActorErrorCode {
        use plexspaces_proto::actor::v1::VirtualActorErrorCode;
        match self {
            VirtualActorError::ActorNotFound(_) => VirtualActorErrorCode::VirtualActorErrorNotFound,
            VirtualActorError::ActivationFailed(_) => {
                VirtualActorErrorCode::VirtualActorErrorActivationFailed
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn a_borrowed_key_finds_the_owned_key_of_the_same_tenant_and_actor_only() {
        let ctx = |tenant: &str| RequestContext::new_without_auth(tenant.to_string(), String::new());
        let actor = ActorId::new("a", "worker", "ns", "node").unwrap();
        let other = ActorId::new("b", "worker", "ns", "node").unwrap();
        let map = HashMap::from([(InstanceKey::new(&ctx("t1"), &actor), 1)]);

        let lookup = |tenant: &str, actor: &ActorId| {
            let ctx = ctx(tenant);
            let key = InstanceKeyRef::new(&ctx, actor);
            map.get(&key as &dyn InstanceKeyParts).copied()
        };

        assert_eq!(lookup("t1", &actor), Some(1));
        assert_eq!(lookup("t2", &actor), None, "another tenant's key is another key");
        assert_eq!(lookup("t1", &other), None);
    }
}
