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

//! Tests of namespace cleanup.

use std::collections::HashMap;
use std::sync::Arc;

use super::common::MockLifecycleFacet;
use crate::virtual_actor_manager::namespace::remove_where;
use tokio::sync::RwLock;

use plexspaces_proto::actor::v1::ActorSpawnSpec;
use plexspaces_proto::common::v1::{ActorIdentity, Facet as ProtoFacet};

use super::common::{create_test_manager, test_ctx, TEST_TENANT};
use crate::virtual_actor_lifecycle_facet::VirtualActorLifecycleFacet;
use crate::ActorId;

#[tokio::test]
async fn test_unregister_namespace_removes_virtual_types_and_instances() {
    let manager = create_test_manager().await;
    let ctx = test_ctx();
    let actor_id = ActorId::new("cart-1", "abstractions", "demo", "test-node").unwrap();

    manager
        .register(
            &ctx,
            actor_id.clone(),
            Arc::new(RwLock::new(
                Box::new(MockLifecycleFacet) as Box<dyn VirtualActorLifecycleFacet>
            )),
            ActorSpawnSpec {
                identity: Some(ActorIdentity {
                    name: "cart-1".to_string(),
                    actor_type: "abstractions".to_string(),
                }),
                role: String::new(),
                namespace: "demo".to_string(),
                tenant_id: TEST_TENANT.to_string(),
                behavior_kind: String::new(),
                args: HashMap::new(),
                facets: vec![],
                ..Default::default()
            },
        )
        .await
        .expect("virtual actor instance should register");

    manager
        .register_virtual_actor_definition(ActorSpawnSpec {
            identity: Some(ActorIdentity {
                name: String::new(),
                actor_type: "abstractions".to_string(),
            }),
            role: String::new(),
            namespace: "demo".to_string(),
            tenant_id: TEST_TENANT.to_string(),
            behavior_kind: "GenServer".to_string(),
            args: HashMap::new(),
            facets: vec![ProtoFacet {
                r#type: "virtual_actor".to_string(),
                config: HashMap::from([
                    ("idle_timeout".to_string(), "5m".to_string()),
                    ("activation_strategy".to_string(), "lazy".to_string()),
                ]),
                priority: 0,
                state: HashMap::new(),
                metadata: None,
            }],
            ..Default::default()
        })
        .await
        .expect("virtual actor type should register");

    let cleanup = manager.unregister_namespace(TEST_TENANT, "demo").await;
    assert_eq!(cleanup.actor_ids, vec![actor_id.clone()]);
    assert_eq!(cleanup.actor_types, vec!["abstractions".to_string()]);
    assert!(manager.get_metadata(&ctx, &actor_id).await.is_none());
    assert!(
        !manager
            .is_virtual_actor_type(&ctx, "demo", "abstractions")
            .await
    );
}

#[test]
fn remove_where_removes_only_matching_entries_and_returns_their_keys() {
    let mut map: HashMap<String, u32> = HashMap::from([
        ("a".to_string(), 1),
        ("b".to_string(), 2),
        ("c".to_string(), 3),
    ]);
    let mut removed = remove_where(&mut map, |_, v| *v >= 2);
    removed.sort();
    assert_eq!(removed, vec!["b".to_string(), "c".to_string()]);
    assert_eq!(map.len(), 1);
    assert!(map.contains_key("a"));
}

#[test]
fn remove_where_with_no_match_leaves_the_map_untouched() {
    let mut map: HashMap<String, u32> = HashMap::from([("a".to_string(), 1)]);
    assert!(remove_where(&mut map, |_, _| false).is_empty());
    assert_eq!(map.len(), 1);
}
