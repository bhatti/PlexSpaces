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

//! WASM init payload derived from an `ActorSpawnSpec`, rebuilt on every activation.

use plexspaces_proto::actor::v1::ActorSpawnSpec;

use crate::ActorId;

/// Compute the WASM init payload bytes for a virtual actor activation.
///
/// ## Purpose
/// Replaces `materialize_init_config_template` for the new `ActorSpawnSpec`-first world.
/// The payload is always fresh (actor_id injected at call time) so the spec can be stored
/// without a placeholder actor_id.
pub fn wasm_init_payload(spec: &ActorSpawnSpec, actor_id: &ActorId) -> Vec<u8> {
    let identity = spec.identity.as_ref();
    let actor_type = identity.map(|id| id.actor_type.as_str()).unwrap_or("");
    // For named virtual actors, spec.identity.name is the instance name (e.g. "session-1"),
    // but BehaviorRegistry dispatch requires the role (e.g. "ephemeral"), which spec.role
    // carries from registration time. Type-level actors fall back to identity.name.
    let role = if spec.role.is_empty() {
        identity.map(|id| id.name.as_str()).unwrap_or("")
    } else {
        spec.role.as_str()
    };

    // Meta-fields plus a nested "args" map (WASM SDK canonical form).
    let mut payload = serde_json::json!({
        "actor_id": actor_id.to_string(),
        "actor_type": actor_type,
        "role": role,
        "behavior_kind": spec.behavior_kind,
        "args": spec
            .args
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect::<std::collections::HashMap<_, _>>(),
    });
    // Args are also merged flat so non-WASM behavior factories that read top-level fields
    // (e.g. `initial_count`) work without modification.
    if let serde_json::Value::Object(obj) = &mut payload {
        for (key, value) in &spec.args {
            if !is_reserved_key(key) {
                obj.insert(key.clone(), typed_arg(value));
            }
        }
    }

    serde_json::to_vec(&payload).unwrap_or_default()
}

/// Meta keys and internal framework keys (`__` prefix) are never overwritten by user args.
fn is_reserved_key(key: &str) -> bool {
    matches!(
        key,
        "actor_id" | "actor_type" | "role" | "behavior_kind" | "args"
    ) || key.starts_with("__")
}

/// Promotes a string arg to a number or boolean so factories using `as_i64()`/`as_f64()` work.
fn typed_arg(value: &str) -> serde_json::Value {
    if let Ok(n) = value.parse::<i64>() {
        serde_json::Value::Number(n.into())
    } else if let Ok(f) = value.parse::<f64>() {
        serde_json::json!(f)
    } else if value == "true" {
        serde_json::Value::Bool(true)
    } else if value == "false" {
        serde_json::Value::Bool(false)
    } else {
        serde_json::Value::String(value.to_string())
    }
}
