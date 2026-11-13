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

//! Tests of the WASM init payload.

use std::collections::HashMap;

use plexspaces_proto::actor::v1::ActorSpawnSpec;
use plexspaces_proto::common::v1::ActorIdentity;

use crate::virtual_actor_manager::wasm_init_payload;
use crate::ActorId;

#[test]
fn wasm_init_payload_emits_role_key() {
    let spec = ActorSpawnSpec {
        identity: Some(ActorIdentity {
            name: "ephemeral".to_string(),
            actor_type: "abstractions_wasm".to_string(),
        }),
        role: "ephemeral".to_string(),
        namespace: "ns".to_string(),
        tenant_id: "t1".to_string(),
        behavior_kind: "GenServer".to_string(),
        args: HashMap::from([("workers".to_string(), "4".to_string())]),
        ..Default::default()
    };
    let actor_id = ActorId::new("session-1", "abstractions_wasm", "ns", "node-1").unwrap();
    let payload = wasm_init_payload(&spec, &actor_id);
    let json: serde_json::Value = serde_json::from_slice(&payload).unwrap();

    assert_eq!(json["role"], "ephemeral", "payload must carry 'role' key");
    assert!(
        json.get("declaration_name").is_none(),
        "legacy key must not appear"
    );
    assert_eq!(json["actor_type"], "abstractions_wasm");
    assert_eq!(json["behavior_kind"], "GenServer");
    assert_eq!(json["args"]["workers"], "4");
    // Promoted scalar must also appear at top level for non-WASM factories.
    assert_eq!(json["workers"], 4_i64);
}

#[test]
fn wasm_init_payload_falls_back_to_identity_name_when_role_empty() {
    let spec = ActorSpawnSpec {
        identity: Some(ActorIdentity {
            name: "cart-99".to_string(),
            actor_type: "cart_wasm".to_string(),
        }),
        role: String::new(), // no role set — identity.name is the fallback
        namespace: "shop".to_string(),
        ..Default::default()
    };
    let actor_id = ActorId::new("cart-99", "cart_wasm", "shop", "node-1").unwrap();
    let payload = wasm_init_payload(&spec, &actor_id);
    let json: serde_json::Value = serde_json::from_slice(&payload).unwrap();

    assert_eq!(json["role"], "cart-99");
    assert!(json.get("declaration_name").is_none());
}

#[test]
fn wasm_init_payload_meta_keys_excluded_from_top_level_promotion() {
    // args containing meta-named keys must not overwrite the framework meta fields.
    let spec = ActorSpawnSpec {
        identity: Some(ActorIdentity {
            name: "worker".to_string(),
            actor_type: "worker_wasm".to_string(),
        }),
        role: "worker".to_string(),
        namespace: "ns".to_string(),
        args: HashMap::from([
            ("role".to_string(), "should-not-overwrite".to_string()),
            ("actor_id".to_string(), "should-not-overwrite".to_string()),
            ("custom_key".to_string(), "custom_val".to_string()),
        ]),
        ..Default::default()
    };
    let actor_id = ActorId::new("worker", "worker_wasm", "ns", "node-1").unwrap();
    let payload = wasm_init_payload(&spec, &actor_id);
    let json: serde_json::Value = serde_json::from_slice(&payload).unwrap();

    // Framework field must not be shadowed by user arg.
    assert_eq!(json["role"], "worker");
    assert_eq!(json["actor_id"], actor_id.to_string());
    // Non-meta arg is promoted.
    assert_eq!(json["custom_key"], "custom_val");
}
