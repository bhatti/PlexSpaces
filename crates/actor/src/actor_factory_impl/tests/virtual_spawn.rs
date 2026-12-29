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

//! Tests of the metadata a virtual actor spawn records.

use std::collections::HashMap;

use plexspaces_proto::actor::v1::ActorSpawnSpec;
use plexspaces_proto::common::v1::{ActorIdentity, Facet as ProtoFacet};

use crate::actor_factory_impl::built_actor::SpawnInfo;
use crate::actor_factory_impl::virtual_spawn::{
    binding_update_spec, facet_config_to_strings, fresh_registration_spec,
};
use crate::{ActorId, RequestContext, RequestContextExt};

fn info() -> SpawnInfo {
    SpawnInfo {
        id: ActorId::new("cart-1", "cart", "shop", "node1").unwrap(),
        scope: RequestContext::new_without_auth("acme".to_string(), "shop".to_string()),
        actor_type: "cart".to_string(),
        labels: HashMap::from([("tier".to_string(), "gold".to_string())]),
        visibility: plexspaces_proto::actor::v1::ActorVisibility::ActorVisibilityPublic,
        config: None,
    }
}

fn type_spec() -> ActorSpawnSpec {
    ActorSpawnSpec {
        identity: Some(ActorIdentity {
            name: "ephemeral".to_string(),
            actor_type: "cart".to_string(),
        }),
        role: "ephemeral".to_string(),
        visibility: 2,
        args: HashMap::from([("seed".to_string(), "7".to_string())]),
        facets: vec![ProtoFacet {
            r#type: "timer".to_string(),
            ..Default::default()
        }],
        ..Default::default()
    }
}

fn proto_facet(facet_type: &str) -> ProtoFacet {
    ProtoFacet {
        r#type: facet_type.to_string(),
        ..Default::default()
    }
}

#[test]
fn fresh_spec_without_a_type_spec_uses_the_instance_identity() {
    let spec = fresh_registration_spec(&info(), None, Some("GenServer".to_string()), vec![]);
    let identity = spec.identity.unwrap();
    assert_eq!(identity.name, "cart-1");
    assert_eq!(identity.actor_type, "cart");
    assert_eq!(spec.tenant_id, "acme");
    assert_eq!(spec.namespace, "shop");
    assert_eq!(spec.behavior_kind, "GenServer");
    assert_eq!(spec.labels["tier"], "gold");
    assert!(spec.args.is_empty() && spec.facets.is_empty());
}

#[test]
fn fresh_spec_inherits_name_role_args_and_visibility_from_the_type_spec() {
    let spec = fresh_registration_spec(&info(), Some(&type_spec()), None, vec![]);
    assert_eq!(spec.identity.unwrap().name, "ephemeral");
    assert_eq!(spec.role, "ephemeral");
    assert_eq!(spec.visibility, 2);
    assert_eq!(spec.args["seed"], "7");
    assert_eq!(spec.facets.len(), 1);
    assert!(spec.behavior_kind.is_empty());
}

#[test]
fn fresh_spec_prefers_the_actors_own_facets() {
    let spec =
        fresh_registration_spec(&info(), Some(&type_spec()), None, vec![proto_facet("lock")]);
    assert_eq!(spec.facets.len(), 1);
    assert_eq!(spec.facets[0].r#type, "lock");
}

#[test]
fn update_spec_leaves_merged_fields_empty_and_keeps_instance_role() {
    let spec = binding_update_spec(&info(), Some(&type_spec()));
    assert_eq!(spec.identity.unwrap().name, "cart-1");
    assert_eq!(spec.role, "ephemeral");
    assert_eq!(spec.visibility, 2);
    assert!(spec.behavior_kind.is_empty());
    assert!(spec.args.is_empty());
    assert!(spec.facets.is_empty());
}

#[test]
fn facet_config_strings_stay_plain_and_other_values_become_json() {
    let config = serde_json::json!({ "name": "t", "interval": 5, "nested": { "a": true } });
    let flat = facet_config_to_strings(config);
    assert_eq!(flat["name"], "t");
    assert_eq!(flat["interval"], "5");
    assert_eq!(flat["nested"], "{\"a\":true}");
}

#[test]
fn a_non_object_facet_config_flattens_to_nothing() {
    assert!(facet_config_to_strings(serde_json::json!("x")).is_empty());
    assert!(facet_config_to_strings(serde_json::Value::Null).is_empty());
}
