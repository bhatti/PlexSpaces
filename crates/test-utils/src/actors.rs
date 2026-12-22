// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.

//! Test actor ids, request contexts and facet specs.

use plexspaces_common::{RequestContext, RequestContextExt};
use plexspaces_proto::actor::v1::ActorSpawnSpec;
use plexspaces_proto::common::v1::{ActorIdentity, Facet};
use plexspaces_service_traits::ActorId;
use ulid::Ulid;

/// Creates an ActorId suitable for tests.
///
/// Uses a fresh ULID as the actor name to guarantee uniqueness across parallel tests.
pub fn create_test_actor_id(actor_type: &str, namespace: &str, node_id: &str) -> ActorId {
    ActorId::new(&Ulid::new().to_string(), actor_type, namespace, node_id)
        .expect("test actor id construction must not fail")
}

/// Creates a named ActorId (stable name, useful for lookup tests).
pub fn create_named_actor_id(
    name: &str,
    actor_type: &str,
    namespace: &str,
    node_id: &str,
) -> ActorId {
    ActorId::new(name, actor_type, namespace, node_id)
        .expect("test actor id construction must not fail")
}

/// Creates a RequestContext for tests with the given tenant and namespace.
///
/// Never uses `RequestContext::internal()` — always creates a properly scoped context
/// per CLAUDE.md Rule #6.
pub fn create_test_request_context(tenant_id: &str, namespace: &str) -> RequestContext {
    RequestContext::new_without_auth(tenant_id.to_string(), namespace.to_string())
}

/// Creates a RequestContext with default test tenant/namespace values.
pub fn default_test_context() -> RequestContext {
    create_test_request_context("test-tenant", "test-namespace")
}

/// Builds a proto facet from string key/value config pairs.
pub fn proto_facet(facet_type: &str, config: &[(&str, &str)]) -> Facet {
    Facet {
        r#type: facet_type.to_string(),
        config: config
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
        ..Default::default()
    }
}

/// Builds the spec of a type-level virtual actor definition (no instance name) with the
/// given facets, ready for `register_virtual_actor_definition`.
pub fn virtual_actor_type_spec(
    actor_type: &str,
    namespace: &str,
    tenant_id: &str,
    facets: Vec<Facet>,
) -> ActorSpawnSpec {
    ActorSpawnSpec {
        identity: Some(ActorIdentity {
            name: String::new(),
            actor_type: actor_type.to_string(),
        }),
        namespace: namespace.to_string(),
        tenant_id: tenant_id.to_string(),
        facets,
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn virtual_actor_type_spec_has_type_identity_and_facets() {
        let spec = virtual_actor_type_spec(
            "counter",
            "ns",
            "tenant",
            vec![proto_facet(
                "virtual_actor",
                &[("activation_strategy", "lazy")],
            )],
        );
        let identity = spec.identity.unwrap();
        assert_eq!(identity.actor_type, "counter");
        assert!(identity.name.is_empty());
        assert_eq!(
            (spec.namespace.as_str(), spec.tenant_id.as_str()),
            ("ns", "tenant")
        );
        assert_eq!(spec.facets[0].config["activation_strategy"], "lazy");
    }

    #[test]
    fn test_create_test_actor_id_unique() {
        let a1 = create_test_actor_id("counter", "ns", "node1");
        let a2 = create_test_actor_id("counter", "ns", "node1");
        assert_ne!(
            a1.name(),
            a2.name(),
            "each call must produce a unique actor id"
        );
    }

    #[test]
    fn test_named_actor_id_stable() {
        let a1 = create_named_actor_id("my-actor", "counter", "ns", "node1");
        let a2 = create_named_actor_id("my-actor", "counter", "ns", "node1");
        assert_eq!(a1.name(), a2.name());
    }

    #[test]
    fn test_request_context_tenant() {
        use plexspaces_common::RequestContextExt;
        let ctx = create_test_request_context("tenant-abc", "ns-xyz");
        assert_eq!(ctx.tenant_id(), "tenant-abc");
        assert_eq!(ctx.namespace(), "ns-xyz");
    }
}
