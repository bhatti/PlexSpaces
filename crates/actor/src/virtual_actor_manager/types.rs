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

/// Everything needed to recreate a virtual actor after it was passivated.
///
/// Only virtual actors have metadata here. Regular actors live only in `ActorRegistry`.
#[derive(Clone)]
pub struct VirtualActorMetadata {
    /// The spawn spec; the one source for all actor attributes.
    pub spec: ActorSpawnSpec,
    /// Lifecycle facet. `None` for type-level registrations, where it is built from the facet config.
    pub facet: Option<Arc<RwLock<Box<dyn VirtualActorLifecycleFacet>>>>,
}

impl VirtualActorMetadata {
    /// Actor type from the spec identity; empty if the spec has no identity.
    pub fn actor_type(&self) -> &str {
        actor_type_of(&self.spec)
    }

    /// Behavior kind such as "GenServer", or `None` if unset.
    pub fn behavior_kind(&self) -> Option<&str> {
        if self.spec.behavior_kind.is_empty() {
            None
        } else {
            Some(&self.spec.behavior_kind)
        }
    }

    /// Facet config as JSON keyed by facet name; `None` if the spec has no facets or they yield an empty config.
    pub fn facet_config(&self) -> Option<serde_json::Value> {
        facet_config_of(&self.spec)
    }

    /// Activation strategy from the `virtual_actor` facet config; lazy if absent.
    pub fn activation_strategy(&self) -> ActivationStrategy {
        activation_strategy_of(&self.spec)
    }

    /// Namespace of the spec.
    pub fn namespace(&self) -> &str {
        &self.spec.namespace
    }

    /// Tenant that owns the spec.
    pub fn tenant_id(&self) -> &str {
        &self.spec.tenant_id
    }

    /// Actor config such as resource requirements.
    pub fn config(&self) -> Option<&plexspaces_proto::v1::actor::ActorConfig> {
        self.spec.config.as_ref()
    }

    /// Facets declared in the spec.
    pub fn proto_facets(&self) -> &[plexspaces_proto::common::v1::Facet] {
        &self.spec.facets
    }

    /// Labels of the spec.
    pub fn labels(&self) -> &HashMap<String, String> {
        &self.spec.labels
    }
}

/// Actor type from the spec identity; empty if the spec has no identity.
fn actor_type_of(spec: &ActorSpawnSpec) -> &str {
    spec.identity
        .as_ref()
        .map(|id| id.actor_type.as_str())
        .unwrap_or("")
}

/// Facet config as JSON keyed by facet name; `None` if the spec has no facets or they yield an empty config.
fn facet_config_of(spec: &ActorSpawnSpec) -> Option<serde_json::Value> {
    use plexspaces_facet::facet_helpers::extract_facet_config_for_registration;
    if spec.facets.is_empty() {
        return None;
    }
    let cfg = extract_facet_config_for_registration(None, Some(&spec.facets));
    if cfg.as_object().map(|o| o.is_empty()).unwrap_or(true) {
        None
    } else {
        Some(cfg)
    }
}

/// Activation strategy from the `virtual_actor` facet config; lazy if absent.
fn activation_strategy_of(spec: &ActorSpawnSpec) -> ActivationStrategy {
    let facet_config = facet_config_of(spec).unwrap_or(serde_json::Value::Null);
    VirtualActorManager::activation_strategy_from_facet_config(&facet_config)
}

/// What the manager keeps for one registered instance.
///
/// The spec is shared with every instance of the actor type that registered the same one (see
/// `SharedPool`), so a passivated instance costs a few words instead of its own copy of the facets,
/// args and labels. `identity.name` is the one per-instance field: it is blank in the shared spec
/// when the instance name is the actor id's own and is filled in again by [`Self::spec`].
pub(super) struct InstanceRecord {
    body: Arc<ActorSpawnSpec>,
    name_is_instance: bool,
    /// Read on every pool-limit eviction scan, so derived once here instead of from the facets.
    activation_strategy: ActivationStrategy,
    /// Lifecycle facet; `None` for an instance primed from a definition.
    pub(super) facet: Option<Arc<RwLock<Box<dyn VirtualActorLifecycleFacet>>>>,
}

impl InstanceRecord {
    pub(super) fn new(
        mut spec: ActorSpawnSpec,
        actor_id: &ActorId,
        facet: Option<Arc<RwLock<Box<dyn VirtualActorLifecycleFacet>>>>,
        pool: &SpecPool,
    ) -> Self {
        let name_is_instance = spec
            .identity
            .as_ref()
            .is_some_and(|identity| identity.name == actor_id.name());
        if name_is_instance {
            if let Some(identity) = spec.identity.as_mut() {
                identity.name.clear();
            }
        }
        let key = TypeKey::new(&spec.tenant_id, &spec.namespace, actor_type_of(&spec));
        let activation_strategy = activation_strategy_of(&spec);
        Self {
            body: pool.intern(key, spec),
            name_is_instance,
            activation_strategy,
            facet,
        }
    }

    /// The full spec of `actor_id`'s registration.
    pub(super) fn spec(&self, actor_id: &ActorId) -> ActorSpawnSpec {
        let mut spec = ActorSpawnSpec::clone(&self.body);
        if self.name_is_instance {
            if let Some(identity) = spec.identity.as_mut() {
                identity.name = actor_id.name().to_string();
            }
        }
        spec
    }

    /// The metadata of `actor_id`, as handed to activation and callers.
    pub(super) fn metadata(&self, actor_id: &ActorId) -> VirtualActorMetadata {
        VirtualActorMetadata {
            spec: self.spec(actor_id),
            facet: self.facet.clone(),
        }
    }

    /// Actor type of the registration.
    pub(super) fn actor_type(&self) -> &str {
        actor_type_of(&self.body)
    }

    /// The shared spec, for tests of the sharing.
    #[cfg(test)]
    pub(super) fn shared_body(&self) -> Arc<ActorSpawnSpec> {
        Arc::clone(&self.body)
    }

    /// Activation strategy of the registration; lazy if absent.
    pub(super) fn activation_strategy(&self) -> ActivationStrategy {
        self.activation_strategy.clone()
    }
}

/// Most distinct values kept per actor type for sharing; instances beyond it keep their own copy.
/// Bounded so registering never scans more than this many values.
const MAX_SHARED_PER_TYPE: usize = 8;

/// Values (specs, facet configs) shared between the instances of an actor type, so identical
/// registrations (the usual case: one behavior, many instances) hold one copy.
pub(super) struct SharedPool<T> {
    by_type: std::sync::Mutex<HashMap<TypeKey, Vec<Arc<T>>>>,
}

impl<T> Default for SharedPool<T> {
    fn default() -> Self {
        Self {
            by_type: std::sync::Mutex::default(),
        }
    }
}

/// Specs shared between instances.
pub(super) type SpecPool = SharedPool<ActorSpawnSpec>;

impl<T: PartialEq> SharedPool<T> {
    /// The shared copy equal to `value`, adding `value` when the type has no equal one yet.
    pub(super) fn intern(&self, key: TypeKey, value: T) -> Arc<T> {
        let mut by_type = self
            .by_type
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let shared = by_type.entry(key).or_default();
        // A value only the pool holds belongs to no instance any more.
        shared.retain(|held| Arc::strong_count(held) > 1);
        if let Some(equal) = shared.iter().find(|held| ***held == value) {
            return Arc::clone(equal);
        }
        let value = Arc::new(value);
        if shared.len() < MAX_SHARED_PER_TYPE {
            shared.push(Arc::clone(&value));
        }
        value
    }
}

impl<T> SharedPool<T> {
    /// Number of values held for sharing, for tests of the bound.
    #[cfg(test)]
    pub(super) fn shared_count(&self) -> usize {
        self.by_type
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .values()
            .map(Vec::len)
            .sum()
    }

    /// Forgets the values of an undeployed namespace of `tenant_id`.
    pub(super) fn remove_namespace(&self, tenant_id: &str, namespace: &str) {
        self.by_type
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .retain(|key, _| !(key.tenant_id == tenant_id && key.namespace == namespace));
    }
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

/// Errors of virtual actor activation and lookup.
#[derive(Debug, Clone, thiserror::Error)]
pub enum VirtualActorError {
    /// No registration exists for the actor in the caller's tenant.
    #[error("Actor not found: {0}")]
    ActorNotFound(String),

    /// Spawning or initializing the instance failed.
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
        let ctx =
            |tenant: &str| RequestContext::new_without_auth(tenant.to_string(), String::new());
        let actor = ActorId::new("a", "worker", "ns", "node").unwrap();
        let other = ActorId::new("b", "worker", "ns", "node").unwrap();
        let map = HashMap::from([(InstanceKey::new(&ctx("t1"), &actor), 1)]);

        let lookup = |tenant: &str, actor: &ActorId| {
            let ctx = ctx(tenant);
            let key = InstanceKeyRef::new(&ctx, actor);
            map.get(&key as &dyn InstanceKeyParts).copied()
        };

        assert_eq!(lookup("t1", &actor), Some(1));
        assert_eq!(
            lookup("t2", &actor),
            None,
            "another tenant's key is another key"
        );
        assert_eq!(lookup("t1", &other), None);
    }
}
