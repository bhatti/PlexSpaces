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

//! Which node ids a context may change: the system scope owns every node, a tenant owns only
//! the thin-node ids built for it. Rule and rejected alternatives: docs/security.md, "Thin node
//! registration".

use plexspaces_actor::{RequestContext, RequestContextExt};
use plexspaces_proto::node::v1::{NodeRegistration, NodeRole};

/// Prefix of every thin-node id; no full node may register an id that starts with it.
pub const THIN_NODE_ID_PREFIX: &str = "thin:";

/// The capability that names the cluster whose namespace a node row is stored under.
pub(super) const CLUSTER_CAPABILITY: &str = "cluster";

/// The id the node assigns to a thin client of `tenant_id` that asked for `client_id`.
pub fn thin_node_id(tenant_id: &str, client_id: &str) -> String {
    format!("{THIN_NODE_ID_PREFIX}{tenant_id}:{client_id}")
}

/// Prefix of the synthesized address of a thin node; the address is never dialed.
const THIN_NODE_ADDRESS_PREFIX: &str = "ws://";

/// The address stored for the thin node `node_id` (it has no inbound gRPC endpoint).
pub fn thin_node_address(node_id: &str) -> String {
    format!("{THIN_NODE_ADDRESS_PREFIX}{node_id}")
}

/// Whether `node_id` is a thin-node id; thin nodes are told apart by id, never by address.
pub fn is_thin_node_id(node_id: &str) -> bool {
    node_id.starts_with(THIN_NODE_ID_PREFIX)
}

/// Whether `ctx` may register, heartbeat or unregister the node `node_id`.
pub(crate) fn context_owns_node(ctx: &RequestContext, node_id: &str) -> bool {
    ctx.is_system_admin() || node_id.starts_with(&thin_node_id(ctx.tenant_id(), ""))
}

/// Refuses a context that does not own `node_id`; the message names neither tenant nor owner.
pub(super) fn require_owner(
    ctx: &RequestContext,
    node_id: &str,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    if context_owns_node(ctx, node_id) {
        return Ok(());
    }
    Err(format!("the request context does not own node '{node_id}'").into())
}

/// Refuses a registration the context may not make: a node id it does not own, a tenant
/// registering anything but a thin node, or a full node taking an id of the thin namespace.
pub(super) fn require_may_register(
    ctx: &RequestContext,
    registration: &NodeRegistration,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    require_owner(ctx, &registration.node_id)?;
    let thin = registration.node_role == NodeRole::NodeRoleThin as i32;
    if !thin && !ctx.is_system_admin() {
        return Err("only the system scope registers a full node".into());
    }
    if !thin && registration.node_id.starts_with(THIN_NODE_ID_PREFIX) {
        return Err(format!(
            "node id '{}' is in the thin-node namespace",
            registration.node_id
        )
        .into());
    }
    Ok(())
}
