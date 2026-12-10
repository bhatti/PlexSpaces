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
//
//! Leader-worker helpers for multi-node: first node is leader, splits work across workers
//! on same or other nodes. Prefer virtual actors: they are created lazily on first message
//! receive, so the leader just sends to the canonical actor ID with no explicit ensure or spawn.
//! Use spawn_actor_on_node only for non-virtual workers.

use anyhow::{Context, Result};
use std::sync::Arc;

use plexspaces_actor::{RequestContext, ServiceLocator};

/// List node IDs that can run workers (peers + self). Excludes none; filter by cluster if needed.
///
/// Use from the **leader** node to get the set of nodes for distributing work. After
/// [ConnectNodes](crate::NodeClient::connect_nodes), the registry contains peer nodes.
///
/// ## Returns
/// Vector of node_id strings (node registrations from the registry). Include the local
/// node if you want the leader to also run workers locally.
pub async fn list_worker_node_ids(
    ctx: &RequestContext,
    service_locator: Arc<dyn ServiceLocator>,
    cluster: Option<&str>,
    page_size: u32,
) -> Result<Vec<String>> {
    let registry = service_locator
        .get_node_registry()
        .await
        .ok_or_else(|| anyhow::anyhow!("NodeRegistry not registered"))?;
    // Every page: stopping at the first would silently drop the nodes past `page_size`.
    let nodes = plexspaces_actor::list_all_nodes_paged(registry.as_ref(), ctx, cluster, page_size)
        .await
        .map_err(|e| anyhow::anyhow!("list_nodes failed: {}", e))?;
    Ok(nodes.into_iter().map(|n| n.node_id).collect())
}

/// Spawn a (non-virtual) actor on a specific node by calling that node's SpawnActor.
///
/// Use when you need an explicit worker on a remote node and are not using virtual
/// actors. The **leader** calls this, then sends work to the returned actor ref.
///
/// ## Arguments
/// - `node_id`: Target node ID (must be in registry after ConnectNodes).
/// - `spec`: The full spawn spec (identity, role, args, facets, config, labels). An empty
///   `namespace` is taken from `ctx`; the server refuses a spec that names another tenant than
///   the caller's.
///
/// ## Returns
/// The canonical actor ref string for messaging.
#[cfg(feature = "grpc")]
pub async fn spawn_actor_on_node(
    ctx: &RequestContext,
    service_locator: Arc<dyn ServiceLocator>,
    node_id: &str,
    spec: plexspaces_proto::actor::v1::ActorSpawnSpec,
) -> Result<String> {
    use plexspaces_proto::actor::v1::{actor_service_client::ActorServiceClient, SpawnActorResponse};

    let clients = service_locator
        .get_clients_manager()
        .await
        .ok_or_else(|| anyhow::anyhow!("ClientsManager is not initialized"))?;
    let channel = clients
        .actor_service_client(node_id)
        .await
        .map_err(|e| anyhow::anyhow!("actor_service_client failed: {}", e))?;
    let mut client = ActorServiceClient::new(channel);

    let resp: SpawnActorResponse = client
        .spawn_actor(spawn_grpc_request(ctx, spec))
        .await
        .context("SpawnActor RPC failed")?
        .into_inner();

    if resp.actor_ref.is_empty() {
        anyhow::bail!("SpawnActor returned empty actor_ref")
    }
    Ok(resp.actor_ref)
}

/// The SpawnActor call for one instance of `spec`: the caller's tenant and namespace travel as
/// metadata (the peer authorizes the spawn against them), not only in the body.
#[cfg(feature = "grpc")]
fn spawn_grpc_request(
    ctx: &RequestContext,
    spec: plexspaces_proto::actor::v1::ActorSpawnSpec,
) -> tonic::Request<plexspaces_proto::actor::v1::SpawnActorRequest> {
    plexspaces_actor::scoped_request(ctx, spawn_request(ctx, spec))
}

/// The SpawnActor request for one instance of `spec`, scoped to `ctx`'s namespace unless the
/// spec names its own.
#[cfg(feature = "grpc")]
fn spawn_request(
    ctx: &RequestContext,
    mut spec: plexspaces_proto::actor::v1::ActorSpawnSpec,
) -> plexspaces_proto::actor::v1::SpawnActorRequest {
    use plexspaces_actor::RequestContextExt;
    if spec.namespace.is_empty() {
        spec.namespace = ctx.namespace().to_string();
    }
    plexspaces_proto::actor::v1::SpawnActorRequest {
        request_id: ulid::Ulid::new().to_string(),
        namespace: spec.namespace.clone(),
        spec: Some(spec),
        instances_count: 1,
    }
}

#[cfg(all(test, feature = "grpc"))]
mod tests {
    use super::*;
    use plexspaces_actor::RequestContextExt;
    use plexspaces_proto::actor::v1::ActorSpawnSpec;

    #[test]
    fn the_request_carries_the_whole_spec_in_the_callers_namespace() {
        let ctx = RequestContext::new_without_auth("t".into(), "ns-a".into());
        let spec = ActorSpawnSpec {
            role: "worker".into(),
            args: [("k".to_string(), "v".to_string())].into(),
            ..Default::default()
        };

        let req = spawn_request(&ctx, spec);

        let spec = req.spec.expect("spec");
        assert_eq!((spec.role.as_str(), spec.namespace.as_str()), ("worker", "ns-a"));
        assert_eq!(spec.args.get("k").map(String::as_str), Some("v"));
        assert_eq!((req.namespace.as_str(), req.instances_count), ("ns-a", 1));
    }

    #[test]
    fn the_call_carries_the_callers_tenant_and_namespace_as_metadata() {
        let ctx = RequestContext::new_without_auth("tenant-a".into(), "ns-a".into());

        let call = spawn_grpc_request(&ctx, ActorSpawnSpec::default());

        let read = plexspaces_actor::request_context_from_grpc_metadata(
            call.metadata(),
            &Default::default(),
            false,
        )
        .expect("the metadata names a scope");
        assert_eq!((read.tenant_id(), read.namespace()), ("tenant-a", "ns-a"));
    }

    #[test]
    fn a_namespace_in_the_spec_is_kept() {
        let ctx = RequestContext::new_without_auth("t".into(), "ns-a".into());
        let spec = ActorSpawnSpec { namespace: "ns-b".into(), ..Default::default() };

        assert_eq!(spawn_request(&ctx, spec).namespace, "ns-b");
    }
}
