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

//! Tests of the spec a virtual actor rebuild uses.

use std::collections::HashMap;

use plexspaces_proto::actor::v1::ActorSpawnSpec;
use plexspaces_proto::common::v1::ActorIdentity;

use crate::actor_factory_impl::activation::{
    ensure_metadata_tenant, rebuild_actor_type, rebuild_spec,
};
use crate::{ActorId, RequestContext, RequestContextExt, VirtualActorMetadata};

fn metadata() -> VirtualActorMetadata {
    VirtualActorMetadata {
        spec: ActorSpawnSpec {
            identity: Some(ActorIdentity {
                name: "ephemeral".to_string(),
                actor_type: "cart".to_string(),
            }),
            role: "ephemeral".to_string(),
            namespace: "shop".to_string(),
            tenant_id: "acme".to_string(),
            args: HashMap::from([("seed".to_string(), "7".to_string())]),
            labels: HashMap::from([("tier".to_string(), "gold".to_string())]),
            ..Default::default()
        },
        facet: None,
    }
}

#[test]
fn rebuild_spec_names_the_instance_and_carries_the_stored_scope_and_args() {
    let actor_id = ActorId::new("cart-1", "cart", "shop", "node1").unwrap();
    let spec = rebuild_spec(&actor_id, "cart", &metadata());
    let identity = spec.identity.unwrap();
    assert_eq!(identity.name, "cart-1");
    assert_eq!(identity.actor_type, "cart");
    assert_eq!(spec.role, "ephemeral");
    assert_eq!(spec.tenant_id, "acme");
    assert_eq!(spec.namespace, "shop");
    assert_eq!(spec.args["seed"], "7");
    assert_eq!(spec.labels["tier"], "gold");
    assert!(spec.facets.is_empty());
    assert!(spec.behavior_kind.is_empty());
}

#[test]
fn rebuild_actor_type_prefers_the_id_over_the_metadata() {
    let actor_id = ActorId::new("cart-1", "cart", "shop", "node1").unwrap();
    assert_eq!(rebuild_actor_type(&actor_id, &metadata()), "cart");
}

#[test]
fn metadata_of_another_tenant_is_never_rebuilt() {
    let mut owned = metadata();
    owned.spec.tenant_id = "tenant-a".to_string();
    let id = ActorId::new("a", "worker", "ns", "node1").unwrap();
    let ctx = |tenant: &str| RequestContext::new_without_auth(tenant.to_string(), "ns".to_string());

    assert!(ensure_metadata_tenant(&ctx("tenant-a"), &id, &owned).is_ok());
    let refused = ensure_metadata_tenant(&ctx("tenant-b"), &id, &owned).unwrap_err();
    assert!(refused.to_string().contains("another tenant"), "{refused}");
}
