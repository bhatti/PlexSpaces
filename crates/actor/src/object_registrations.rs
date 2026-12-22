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

//! Helpers that build the `ObjectRegistration` for service links, applications and actors and
//! call the object registry.
//!
//! They hold no state and read no clock; the registry stamps `created_at` and `updated_at`.
//! An actor's alias is `{actor_type}:{name}:{namespace}:{tenant_id}`, the key for "only one live
//! instance of this identity" (see [`build_actor_alias`]).

use crate::{
    actor_context::{ObjectRegistry as ObjectRegistryTrait, RegisterResult},
    RequestContext, RequestContextExt,
};
use plexspaces_proto::common::v1::Metadata;
use plexspaces_proto::node::v1::{OutboundTransport, ServiceLinkConfig};
use plexspaces_proto::object_registry::v1::{HealthStatus, ObjectRegistration, ObjectType};
use std::collections::HashMap;
use std::sync::Arc;

/// Registers an outbound service link as a service object, so other nodes can discover it.
///
/// Called at node startup when `ServiceLinkConfig.publish_to_registry` is true. The address is
/// `base_url`. Labels `plexspaces.link_name` and `plexspaces.transport` serve discovery filters.
pub async fn register_outbound_service_link<T: ObjectRegistryTrait + ?Sized>(
    object_registry: &Arc<T>,
    ctx: &RequestContext,
    link: &ServiceLinkConfig,
    node_id: &str,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let transport = match link.transport {
        x if x == OutboundTransport::OutboundTransportGrpc as i32 => {
            OutboundTransport::OutboundTransportGrpc
        }
        x if x == OutboundTransport::OutboundTransportChannel as i32 => {
            OutboundTransport::OutboundTransportChannel
        }
        x if x == OutboundTransport::OutboundTransportHttp as i32 => {
            OutboundTransport::OutboundTransportHttp
        }
        _ => OutboundTransport::OutboundTransportUnspecified,
    };
    let cap = match transport {
        OutboundTransport::OutboundTransportGrpc => "grpc",
        OutboundTransport::OutboundTransportChannel => "channel",
        OutboundTransport::OutboundTransportHttp
        | OutboundTransport::OutboundTransportUnspecified => "http",
    };
    let mut labels = HashMap::new();
    labels.insert("plexspaces.link_name".to_string(), link.name.clone());
    labels.insert("plexspaces.transport".to_string(), cap.to_string());

    let registration = ObjectRegistration {
        object_type: ObjectType::ObjectTypeService as i32,
        object_id: format!("service-link:{}@{}", link.name, node_id),
        object_name: link.name.clone(),
        version: "1".to_string(),
        node_id: node_id.to_string(),
        grpc_address: link.base_url.clone(),
        object_category: "outbound-service-link".to_string(),
        tenant_id: ctx.tenant_id().to_string(),
        namespace: ctx.namespace().to_string(),
        capabilities: vec![cap.to_string()],
        health_status: HealthStatus::HealthStatusHealthy as i32,
        metadata: Some(Metadata {
            labels,
            ..Default::default()
        }),
        ..Default::default()
    };

    object_registry.register(ctx, registration).await
}

/// Registers an application deployed on `node_id` under the id `{app_name}@{node_id}`.
pub async fn register_application<T: ObjectRegistryTrait + ?Sized>(
    object_registry: &Arc<T>,
    ctx: &RequestContext,
    app_name: &str,
    version: &str,
    node_id: &str,
    grpc_address: &str,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let registration = ObjectRegistration {
        object_type: ObjectType::ObjectTypeApplication as i32,
        object_id: format!("{}@{}", app_name, node_id),
        object_name: app_name.to_string(),
        version: version.to_string(),
        node_id: node_id.to_string(),
        grpc_address: grpc_address.to_string(),
        object_category: app_name.to_string(),
        tenant_id: ctx.tenant_id().to_string(),
        namespace: ctx.namespace().to_string(),
        health_status: HealthStatus::HealthStatusHealthy as i32,
        ..Default::default()
    };

    object_registry.register(ctx, registration).await
}

/// Why [`admit_tenant_registration`] refused a row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegistrationRefusal {
    /// The row is a NODE row; nodes register themselves, a tenant never does.
    NodeRow,
    /// The row is an APPLICATION row naming a node or address other than the receiving node's.
    NamesAnotherNode,
}

impl RegistrationRefusal {
    /// The fixed text a caller sees for the refusal.
    pub fn message(self) -> &'static str {
        match self {
            Self::NodeRow => "node registrations are made by nodes, not by tenants",
            Self::NamesAnotherNode => "application registrations name this node, not another one",
        }
    }
}

/// Checks a row that a tenant registers (gRPC `ObjectRegistry.Register` or the WASM host
/// `register`) and stamps it with the receiving node's id and address.
///
/// A NODE row is refused. An APPLICATION row naming another node or address is refused (empty
/// values are fine). Every admitted row gets the node's own id and address, never the caller's
/// spelling: a tenant-written address could send traffic, and the credentials with it, to a host
/// the tenant picked. System-scope callers do not use this.
///
/// Decision: one check for both entry points, with auth on or off, so they cannot disagree
/// (see docs/security.md).
pub fn admit_tenant_registration(
    registration: &mut ObjectRegistration,
    own_node_id: &str,
    own_grpc_address: &str,
) -> Result<(), RegistrationRefusal> {
    if registration.object_type == ObjectType::ObjectTypeNode as i32 {
        return Err(RegistrationRefusal::NodeRow);
    }
    let names_another_node = registration.object_type == ObjectType::ObjectTypeApplication as i32
        && ((!registration.node_id.is_empty() && registration.node_id != own_node_id)
            || (!registration.grpc_address.is_empty()
                && !plexspaces_common::node_addresses_equivalent(
                    &registration.grpc_address,
                    own_grpc_address,
                )));
    if names_another_node {
        return Err(RegistrationRefusal::NamesAnotherNode);
    }
    registration.node_id = own_node_id.to_string();
    registration.grpc_address = own_grpc_address.to_string();
    Ok(())
}

/// Whether a row belongs to the system tenant (the empty tenant). Only those rows are real
/// nodes; a tenant's NODE row is never read as a node. Every reader of node rows applies this
/// (see docs/security.md).
pub fn is_system_node_row(registration: &ObjectRegistration) -> bool {
    registration.tenant_id.is_empty()
}

/// Removes the application's row. A missing row is fine (an undeploy may have removed it).
pub async fn unregister_application<T: ObjectRegistryTrait + ?Sized>(
    object_registry: &Arc<T>,
    ctx: &RequestContext,
    app_name: &str,
    node_id: &str,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let removed = object_registry
        .unregister(
            ctx,
            ObjectType::ObjectTypeApplication,
            &format!("{app_name}@{node_id}"),
        )
        .await;
    match removed {
        Err(e)
            if matches!(
                e.downcast_ref::<crate::object_registry::ObjectRegistryError>(),
                Some(crate::object_registry::ObjectRegistryError::ObjectNotFound(
                    _
                ))
            ) =>
        {
            Ok(())
        }
        Err(e) => Err(Box::new(std::io::Error::other(e.to_string()))),
        Ok(()) => Ok(()),
    }
}

/// Builds the alias `{actor_type}:{name}:{namespace}:{tenant_id}` of an actor identity.
///
/// Two actors with the same identity share it, so with unique placement enforced only one live
/// instance can hold it at a time.
pub fn build_actor_alias(actor_type: &str, name: &str, namespace: &str, tenant_id: &str) -> String {
    format!("{}:{}:{}:{}", actor_type, name, namespace, tenant_id)
}

/// Input of [`register_actor`].
pub struct RegisterActorParams<'a> {
    /// Canonical actor id string (e.g. `"name@type@ns@node"`).
    pub actor_id: &'a str,
    /// Actor type (e.g. `"counter"`); stored as the object category.
    pub actor_type: &'a str,
    /// Actor instance name.
    pub actor_name: &'a str,
    /// Node where the actor runs.
    pub node_id: &'a str,
    /// gRPC address of that node.
    pub grpc_address: &'a str,
    /// If true, refuse when another live instance already holds the identity alias.
    pub enforce_unique: bool,
}

/// Registers an actor with its identity alias.
///
/// Returns `RegisterResult::AlreadyExists { grpc_address, object_id }` when
/// `enforce_unique` is set and another live instance holds the alias, else `Registered`.
pub async fn register_actor<T: ObjectRegistryTrait + ?Sized>(
    object_registry: &Arc<T>,
    ctx: &RequestContext,
    params: RegisterActorParams<'_>,
) -> Result<RegisterResult, Box<dyn std::error::Error + Send + Sync>> {
    let RegisterActorParams {
        actor_id,
        actor_type,
        actor_name,
        node_id,
        grpc_address,
        enforce_unique,
    } = params;
    let alias = build_actor_alias(actor_type, actor_name, ctx.namespace(), ctx.tenant_id());

    let registration = ObjectRegistration {
        object_type: ObjectType::ObjectTypeActor as i32,
        object_id: actor_id.to_string(),
        object_name: format!("{}/{}", actor_type, actor_name),
        object_category: actor_type.to_string(),
        node_id: node_id.to_string(),
        grpc_address: grpc_address.to_string(),
        tenant_id: ctx.tenant_id().to_string(),
        namespace: ctx.namespace().to_string(),
        health_status: HealthStatus::HealthStatusHealthy as i32,
        alias,
        max_heartbeat_failures: 3,
        ..Default::default()
    };

    object_registry
        .register_with_unique_alias(ctx, registration, enforce_unique)
        .await
}

/// Removes the actor's registration.
pub async fn unregister_actor<T: ObjectRegistryTrait + ?Sized>(
    object_registry: &Arc<T>,
    ctx: &RequestContext,
    actor_id: &str,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    object_registry
        .unregister(ctx, ObjectType::ObjectTypeActor, actor_id)
        .await
        .map_err(|e| {
            Box::new(std::io::Error::other(e.to_string()))
                as Box<dyn std::error::Error + Send + Sync>
        })
}

/// Returns up to 10,000 actor registrations of `actor_type` in the caller's tenant and
/// namespace. No health filter is applied, so DEAD entries are included.
///
/// Not cached here: a process-local cache would miss registrations made by other nodes.
pub async fn discover_actors_by_type<T: ObjectRegistryTrait + ?Sized>(
    object_registry: &Arc<T>,
    ctx: &RequestContext,
    actor_type: &str,
) -> Result<Vec<ObjectRegistration>, Box<dyn std::error::Error + Send + Sync>> {
    object_registry
        .discover(
            ctx,
            crate::DiscoverOptions {
                object_type: Some(ObjectType::ObjectTypeActor),
                object_category: Some(actor_type.to_string()),
                limit: 10_000,
                ..Default::default()
            },
        )
        .await
}

/// Finds the registration holding the identity alias of (`actor_type`, `actor_name`), or `None`.
/// The holder's health is not checked.
///
/// The alias cache inside `ObjectRegistryImpl` answers repeated lookups without a database read.
pub async fn lookup_actor_by_identity<T: ObjectRegistryTrait + ?Sized>(
    object_registry: &Arc<T>,
    ctx: &RequestContext,
    actor_type: &str,
    actor_name: &str,
) -> Result<Option<ObjectRegistration>, Box<dyn std::error::Error + Send + Sync>> {
    let alias = build_actor_alias(actor_type, actor_name, ctx.namespace(), ctx.tenant_id());
    object_registry.lookup_by_alias(ctx, &alias).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object_registry::{ObjectRegistryImpl, SqliteObjectRegistryRepository};

    async fn make_registry() -> Arc<ObjectRegistryImpl> {
        let repo = Arc::new(
            SqliteObjectRegistryRepository::new(
                ":memory:",
                Arc::new(plexspaces_common::SystemClock),
            )
            .await
            .unwrap(),
        );
        Arc::new(ObjectRegistryImpl::new(repo))
    }

    fn ctx(tenant: &str, ns: &str) -> RequestContext {
        RequestContext::new_without_auth(tenant.into(), ns.into())
    }

    fn row(object_type: ObjectType, node_id: &str, address: &str) -> ObjectRegistration {
        ObjectRegistration {
            object_type: object_type as i32,
            node_id: node_id.to_string(),
            grpc_address: address.to_string(),
            ..Default::default()
        }
    }

    const OWN: (&str, &str) = ("node1", "http://node1:8000");

    fn admit(registration: &mut ObjectRegistration) -> Result<(), RegistrationRefusal> {
        admit_tenant_registration(registration, OWN.0, OWN.1)
    }

    #[test]
    fn an_application_row_naming_another_node_or_address_is_refused() {
        let app = |node: &str, addr: &str| row(ObjectType::ObjectTypeApplication, node, addr);
        assert_eq!(admit(&mut app("node1", "http://node1:8000")), Ok(()));
        // Left out: the receiving node fills its own.
        assert_eq!(admit(&mut app("", "")), Ok(()));
        for (node, addr) in [
            ("node2", "http://node1:8000"),
            ("node1", "http://evil:9"),
            ("", "http://evil:9"),
        ] {
            assert_eq!(
                admit(&mut app(node, addr)),
                Err(RegistrationRefusal::NamesAnotherNode)
            );
        }
    }

    #[test]
    fn only_a_row_of_the_system_tenant_is_a_node_row() {
        let mut node_row = row(ObjectType::ObjectTypeNode, "node1", "http://node1:8000");
        assert!(is_system_node_row(&node_row));
        node_row.tenant_id = "t1".to_string();
        assert!(!is_system_node_row(&node_row));
    }

    #[test]
    fn a_tenant_never_registers_a_node_row() {
        for (node, addr) in [
            ("", ""),
            ("node1", "http://node1:8000"),
            ("node2", "http://evil:9"),
        ] {
            let mut node_row = row(ObjectType::ObjectTypeNode, node, addr);
            assert_eq!(admit(&mut node_row), Err(RegistrationRefusal::NodeRow));
        }
    }

    #[test]
    fn an_admitted_row_is_stored_with_the_nodes_own_values() {
        // Equivalent to the node's address by host and port, but not equal: a path or a query.
        for spelled in [
            "http://node1:8000/path?x=1",
            "https://NODE1:8000/",
            "node1:8000/@evil",
        ] {
            let mut app = row(ObjectType::ObjectTypeApplication, "node1", spelled);
            assert_eq!(admit(&mut app), Ok(()), "{spelled}");
            assert_eq!(
                (app.node_id.as_str(), app.grpc_address.as_str()),
                OWN,
                "{spelled}"
            );
        }
        for object_type in [ObjectType::ObjectTypeActor, ObjectType::ObjectTypeService] {
            let label = format!("{object_type:?}");
            let mut other = row(object_type, "node2", "http://elsewhere:1");
            assert_eq!(admit(&mut other), Ok(()), "{label}");
            assert_eq!((other.node_id.as_str(), other.grpc_address.as_str()), OWN);
        }
    }

    #[tokio::test]
    async fn test_discover_actors_by_type_returns_registered() {
        let reg = make_registry().await;
        let ctx = ctx("t1", "ns1");

        register_actor(
            &(reg.clone() as Arc<dyn ObjectRegistryTrait>),
            &ctx,
            RegisterActorParams {
                actor_id: "actor-1@node1",
                actor_type: "Counter",
                actor_name: "worker-1",
                node_id: "node1",
                grpc_address: "http://node1:8000",
                enforce_unique: false,
            },
        )
        .await
        .unwrap();

        let actors = discover_actors_by_type(
            &(reg.clone() as Arc<dyn ObjectRegistryTrait>),
            &ctx,
            "Counter",
        )
        .await
        .unwrap();

        assert_eq!(actors.len(), 1);
        assert_eq!(actors[0].object_id, "actor-1@node1");
    }

    #[tokio::test]
    async fn test_discover_actors_by_type_is_tenant_scoped() {
        let reg = make_registry().await;
        let registry = reg.clone() as Arc<dyn ObjectRegistryTrait>;
        let owner = ctx("t2", "ns2");
        let other = ctx("t2-other", "ns2");

        register_actor(
            &registry,
            &owner,
            RegisterActorParams {
                actor_id: "actor-2@node1",
                actor_type: "Counter",
                actor_name: "worker-2",
                node_id: "node1",
                grpc_address: "http://node1:8000",
                enforce_unique: false,
            },
        )
        .await
        .unwrap();

        let seen = discover_actors_by_type(&registry, &owner, "Counter")
            .await
            .unwrap();
        assert_eq!(seen.len(), 1);
        let hidden = discover_actors_by_type(&registry, &other, "Counter")
            .await
            .unwrap();
        assert!(hidden.is_empty());
    }

    #[tokio::test]
    async fn test_lookup_actor_by_identity_found() {
        let reg = make_registry().await;
        let ctx = ctx("t3", "ns3");

        register_actor(
            &(reg.clone() as Arc<dyn ObjectRegistryTrait>),
            &ctx,
            RegisterActorParams {
                actor_id: "actor-3@node1",
                actor_type: "Counter",
                actor_name: "worker-3",
                node_id: "node1",
                grpc_address: "http://node1:8000",
                enforce_unique: false,
            },
        )
        .await
        .unwrap();

        let found = lookup_actor_by_identity(
            &(reg.clone() as Arc<dyn ObjectRegistryTrait>),
            &ctx,
            "Counter",
            "worker-3",
        )
        .await
        .unwrap();

        assert!(found.is_some());
        assert_eq!(found.unwrap().object_id, "actor-3@node1");
    }

    #[tokio::test]
    async fn test_lookup_actor_by_identity_not_found() {
        let reg = make_registry().await;
        let ctx = ctx("t4", "ns4");

        let found = lookup_actor_by_identity(
            &(reg.clone() as Arc<dyn ObjectRegistryTrait>),
            &ctx,
            "Counter",
            "nonexistent",
        )
        .await
        .unwrap();

        assert!(found.is_none());
    }

    #[tokio::test]
    async fn test_discover_actors_reflects_unregister() {
        let reg = make_registry().await;
        let ctx = ctx("t5", "ns5");

        register_actor(
            &(reg.clone() as Arc<dyn ObjectRegistryTrait>),
            &ctx,
            RegisterActorParams {
                actor_id: "actor-5@node1",
                actor_type: "Counter",
                actor_name: "worker-5",
                node_id: "node1",
                grpc_address: "http://node1:8000",
                enforce_unique: false,
            },
        )
        .await
        .unwrap();

        let before = discover_actors_by_type(
            &(reg.clone() as Arc<dyn ObjectRegistryTrait>),
            &ctx,
            "Counter",
        )
        .await
        .unwrap();
        assert_eq!(before.len(), 1);

        unregister_actor(
            &(reg.clone() as Arc<dyn ObjectRegistryTrait>),
            &ctx,
            "actor-5@node1",
        )
        .await
        .unwrap();

        let after = discover_actors_by_type(
            &(reg.clone() as Arc<dyn ObjectRegistryTrait>),
            &ctx,
            "Counter",
        )
        .await
        .unwrap();
        assert!(after.is_empty());
    }
}
