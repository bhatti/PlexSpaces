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

//! Asking other nodes for the state of their actors, and the stale-monitor GC built on it.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use ulid::Ulid;

use super::ActorMonitor;
use crate::grpc_connection_manager::GrpcConnectionManager;
use crate::{ActorId, RequestContext, RequestContextExt};

/// Answers "what state is this actor in?" for actors hosted on other nodes.
///
/// The stale-monitor GC asks through this seam. Production uses [`GrpcRemoteActorStates`];
/// tests substitute a fake remote.
#[async_trait::async_trait]
pub trait RemoteActorStates: Send + Sync {
    /// The proto state (`ActorState` as `i32`) of each of `actor_ids` on `node_id`, as seen by
    /// the tenant of `ctx`. An actor the remote does not know is reported terminated by the
    /// remote itself. `None` when the node could not be asked (the cause is logged).
    async fn actor_states(
        &self,
        ctx: &RequestContext,
        node_id: &str,
        actor_ids: &[String],
    ) -> Option<HashMap<String, i32>>;
}

/// Most actor ids one `GetActorStates` request may carry; the server answers larger requests
/// with `INVALID_ARGUMENT`, so the client splits its question into requests of this size.
pub const MAX_ACTOR_STATES_PER_REQUEST: usize = 1000;

/// How long one `GetActorStates` request may take before the node counts as not asked, so a
/// hung peer cannot stall the GC pass that is asking it.
pub const ACTOR_STATES_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// [`RemoteActorStates`] over the shared gRPC connection pool (`GetActorStates`).
///
/// The tenant and namespace of the asking scope travel as gRPC metadata, because the remote
/// resolves actors in the tenant of the request. The channel comes from the shared
/// [`GrpcConnectionManager`] (mTLS only when the manager is configured with it); this client
/// adds no credentials of its own beyond what the request context carries. A node that cannot
/// be asked is logged at warn level and counted in
/// `plexspaces_actor_remote_state_failures_total{reason}` (`node_unknown`, `connect`, `rpc`,
/// `timeout`); a remote that rejects the question shows up as `reason="rpc"`.
pub struct GrpcRemoteActorStates {
    node_registry: Arc<dyn crate::NodeRegistryTrait>,
    connections: Arc<GrpcConnectionManager>,
}

impl GrpcRemoteActorStates {
    /// Asks nodes found through `node_registry`, over `connections`.
    pub fn new(
        node_registry: Arc<dyn crate::NodeRegistryTrait>,
        connections: Arc<GrpcConnectionManager>,
    ) -> Self {
        Self {
            node_registry,
            connections,
        }
    }
}

#[async_trait::async_trait]
impl RemoteActorStates for GrpcRemoteActorStates {
    async fn actor_states(
        &self,
        ctx: &RequestContext,
        node_id: &str,
        actor_ids: &[String],
    ) -> Option<HashMap<String, i32>> {
        use plexspaces_proto::v1::actor::GetActorStatesRequest;
        use plexspaces_proto::ActorServiceClient;

        // Node discovery is a system operation; the actor lookup below is tenant-scoped.
        // system-scope: node discovery, no tenant data.
        let system = RequestContext::system_admin();
        let node_address = match self.node_registry.lookup_node(&system, node_id).await {
            Ok(Some(registration)) => registration.node_address,
            _ => return remote_state_failure(node_id, "node_unknown", None),
        };
        let channel = match self
            .connections
            .get_actor_service_connection(node_id, &node_address)
            .await
        {
            Ok(channel) => channel,
            Err(e) => return remote_state_failure(node_id, "connect", Some(&e.to_string())),
        };
        let mut states = HashMap::with_capacity(actor_ids.len());
        for batch in actor_ids.chunks(MAX_ACTOR_STATES_PER_REQUEST) {
            let mut request = tonic::Request::new(GetActorStatesRequest {
                request_id: Ulid::new().to_string(),
                actor_ids: batch.to_vec(),
            });
            request.set_timeout(ACTOR_STATES_REQUEST_TIMEOUT);
            crate::apply_request_context_to_grpc_metadata(ctx, request.metadata_mut());
            match crate::grpc_client!(ActorServiceClient, channel.clone())
                .get_actor_states(request)
                .await
            {
                Ok(response) => states.extend(response.into_inner().states),
                Err(e) if e.code() == tonic::Code::DeadlineExceeded => {
                    return remote_state_failure(node_id, "timeout", Some(&e.to_string()));
                }
                Err(e) => return remote_state_failure(node_id, "rpc", Some(&e.to_string())),
            }
        }
        Some(states)
    }
}

/// Counts and logs that `node_id` could not be asked for actor states; `reason` is a closed
/// set (`node_unknown`, `connect`, `rpc`, `timeout`). Always `None`, the answer of the failed question.
fn remote_state_failure(
    node_id: &str,
    reason: &'static str,
    error: Option<&str>,
) -> Option<HashMap<String, i32>> {
    // Deliberately without tenant or namespace labels: the failure belongs to the peer node
    // (unknown, unreachable, slow), whichever scope asked, and the GC asks for every tenant,
    // so a scope label would multiply series without locating the fault.
    metrics::counter!("plexspaces_actor_remote_state_failures_total", "reason" => reason)
        .increment(1);
    if tracing::enabled!(tracing::Level::WARN) {
        tracing::warn!(node_id = %node_id, reason, error = error.unwrap_or(""), "Remote actor states: node not asked");
    }
    None
}

/// One `GetActorStates` question: the actors of one tenant scope hosted on one node.
#[derive(Debug)]
pub struct ActorStateQuery {
    /// Node that hosts the actors.
    pub node_id: String,
    /// Scope to ask in (tenant and namespace of the actors).
    pub ctx: RequestContext,
    /// Canonical ids of the actors.
    pub actor_ids: Vec<String>,
}

/// Groups `(node_id, ctx, actor_id)` triples into one query per node, tenant and namespace, so
/// every remote lookup runs in the scope the actor lives in.
pub fn group_state_queries(
    actors: impl IntoIterator<Item = (String, RequestContext, String)>,
) -> Vec<ActorStateQuery> {
    let mut groups: HashMap<(String, String, String), ActorStateQuery> = HashMap::new();
    for (node_id, ctx, actor_id) in actors {
        let key = (
            node_id.clone(),
            ctx.tenant_id().to_string(),
            ctx.namespace().to_string(),
        );
        groups
            .entry(key)
            .or_insert_with(|| ActorStateQuery {
                node_id,
                ctx,
                actor_ids: Vec::new(),
            })
            .actor_ids
            .push(actor_id);
    }
    groups.into_values().collect()
}

/// Spawns a background task that periodically removes monitors on remote actors that no longer
/// exist. Fire-and-forget: it runs until the process exits.
///
/// # Algorithm
/// 1. Every `interval_secs` seconds, collect all monitor entries.
/// 2. Group the monitored remote actors by node, tenant and namespace (skip local actors).
/// 3. For each group, ask the node for the actors' states in that tenant scope.
/// 4. Remove the group's monitors on actors that are not ACTIVE, in that tenant only.
pub fn start_monitor_gc_task(
    monitor: Arc<ActorMonitor>,
    local_node_id: String,
    remote: Arc<dyn RemoteActorStates>,
    interval_secs: u64,
) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(interval_secs));
        loop {
            interval.tick().await;
            run_gc_pass(monitor.as_ref(), &local_node_id, remote.as_ref()).await;
        }
    });
}

async fn run_gc_pass(monitor: &ActorMonitor, local_node_id: &str, remote: &dyn RemoteActorStates) {
    let queries = group_state_queries(
        monitor
            .all_monitor_entries()
            .await
            .into_iter()
            .filter(|entry| !entry.target_id.is_on_node(local_node_id))
            .map(|entry| {
                (
                    entry.target_id.node_id().to_string(),
                    entry.monitoring_context,
                    entry.target_id.to_string(),
                )
            }),
    );
    for query in queries {
        let Some(states) = remote
            .actor_states(&query.ctx, &query.node_id, &query.actor_ids)
            .await
        else {
            continue;
        };
        let stale: Vec<ActorId> = inactive_actors(&query.actor_ids, &states)
            .into_iter()
            .filter_map(|id| ActorId::from_canonical(&id).ok())
            .collect();
        if !stale.is_empty() {
            tracing::info!(
                node_id = %query.node_id,
                stale_count = stale.len(),
                "Monitor GC: removing stale monitor entries"
            );
            monitor
                .remove_monitors_for_targets(query.ctx.tenant_id(), &stale)
                .await;
        }
    }
}

/// The actors that are not ACTIVE according to `states` (an actor missing from the answer is
/// not active either).
pub fn inactive_actors(actor_ids: &[String], states: &HashMap<String, i32>) -> Vec<String> {
    use plexspaces_proto::v1::actor::ActorState;
    actor_ids
        .iter()
        .filter(|id| {
            let raw = states
                .get(*id)
                .copied()
                .unwrap_or(ActorState::ActorStateUnspecified as i32);
            raw != ActorState::ActorStateActive as i32
        })
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::super::tests::{actor, scope};
    use super::*;

    #[test]
    fn a_node_that_cannot_be_asked_is_counted_by_closed_reason() {
        use metrics_util::debugging::{DebugValue, DebuggingRecorder};
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        metrics::with_local_recorder(&recorder, || {
            assert!(remote_state_failure("node-1", "connect", Some("refused")).is_none());
            assert!(remote_state_failure("node-2", "connect", None).is_none());
            assert!(remote_state_failure("node-3", "rpc", Some("denied")).is_none());
        });

        let mut counted: Vec<(String, u64)> = snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .map(|(key, _, _, value)| {
                let reason = key.key().labels().find(|l| l.key() == "reason").unwrap();
                let DebugValue::Counter(count) = value else {
                    panic!("not a counter")
                };
                (reason.value().to_string(), count)
            })
            .collect();
        counted.sort();
        assert_eq!(
            counted,
            [("connect".to_string(), 2), ("rpc".to_string(), 1)]
        );
    }

    #[test]
    fn queries_are_grouped_by_node_tenant_and_namespace() {
        let queries = group_state_queries([
            ("node2".to_string(), scope("t1"), "a".to_string()),
            ("node2".to_string(), scope("t1"), "b".to_string()),
            ("node2".to_string(), scope("t2"), "c".to_string()),
            ("node3".to_string(), scope("t1"), "d".to_string()),
        ]);
        let mut shape: Vec<_> = queries
            .iter()
            .map(|q| {
                (
                    q.node_id.clone(),
                    q.ctx.tenant_id().to_string(),
                    q.actor_ids.clone(),
                )
            })
            .collect();
        shape.sort();
        assert_eq!(
            shape,
            vec![
                (
                    "node2".to_string(),
                    "t1".to_string(),
                    vec!["a".to_string(), "b".to_string()]
                ),
                ("node2".to_string(), "t2".to_string(), vec!["c".to_string()]),
                ("node3".to_string(), "t1".to_string(), vec!["d".to_string()]),
            ]
        );
        assert!(group_state_queries([]).is_empty());
    }

    #[test]
    fn only_actors_that_are_not_active_are_stale() {
        use plexspaces_proto::v1::actor::ActorState;
        let states = HashMap::from([
            ("alive".to_string(), ActorState::ActorStateActive as i32),
            (
                "stopped".to_string(),
                ActorState::ActorStateTerminated as i32,
            ),
        ]);
        let ids = ["alive", "stopped", "unknown"].map(String::from);
        assert_eq!(inactive_actors(&ids, &states), vec!["stopped", "unknown"]);
    }

    /// A remote that records every question and answers from a per-tenant table.
    struct FakeRemote {
        asked: std::sync::Mutex<Vec<(String, String, Vec<String>)>>,
        active: HashMap<String, Vec<String>>,
    }

    #[async_trait::async_trait]
    impl RemoteActorStates for FakeRemote {
        async fn actor_states(
            &self,
            ctx: &RequestContext,
            node_id: &str,
            actor_ids: &[String],
        ) -> Option<HashMap<String, i32>> {
            use plexspaces_proto::v1::actor::ActorState;
            self.asked.lock().unwrap().push((
                ctx.tenant_id().to_string(),
                node_id.to_string(),
                actor_ids.to_vec(),
            ));
            let active = self
                .active
                .get(ctx.tenant_id())
                .cloned()
                .unwrap_or_default();
            Some(
                actor_ids
                    .iter()
                    .map(|id| {
                        let state = if active.contains(id) {
                            ActorState::ActorStateActive
                        } else {
                            ActorState::ActorStateTerminated
                        };
                        (id.clone(), state as i32)
                    })
                    .collect(),
            )
        }
    }

    #[tokio::test]
    async fn the_gc_asks_each_tenant_in_its_own_scope_and_removes_only_that_tenants_stale_monitors()
    {
        let monitor = ActorMonitor::new();
        let target = actor("shared", "node2");
        let watcher = actor("watcher", "node1");
        // The same remote actor id is watched in two tenants; only tenant t1 has it alive.
        monitor
            .add_monitor(&target, &watcher, "r1".into(), scope("t1"))
            .await
            .unwrap();
        monitor
            .add_monitor(&target, &watcher, "r2".into(), scope("t2"))
            .await
            .unwrap();
        let remote = FakeRemote {
            asked: Default::default(),
            active: HashMap::from([("t1".to_string(), vec![target.to_string()])]),
        };

        run_gc_pass(&monitor, "node1", &remote).await;

        let mut asked: Vec<_> = remote
            .asked
            .lock()
            .unwrap()
            .iter()
            .map(|(t, n, _)| (t.clone(), n.clone()))
            .collect();
        asked.sort();
        assert_eq!(
            asked,
            vec![
                ("t1".to_string(), "node2".to_string()),
                ("t2".to_string(), "node2".to_string())
            ],
            "one question per tenant scope"
        );
        assert_eq!(
            monitor.get_monitors(&scope("t1"), &target).await.len(),
            1,
            "alive in t1"
        );
        assert!(
            monitor.get_monitors(&scope("t2"), &target).await.is_empty(),
            "stale in t2"
        );
    }

    #[tokio::test]
    async fn the_gc_leaves_local_targets_alone() {
        let monitor = ActorMonitor::new();
        monitor
            .add_monitor(
                &actor("local", "node1"),
                &actor("watcher", "node1"),
                "r".into(),
                scope("t1"),
            )
            .await
            .unwrap();
        let remote = FakeRemote {
            asked: Default::default(),
            active: HashMap::new(),
        };

        run_gc_pass(&monitor, "node1", &remote).await;

        assert!(remote.asked.lock().unwrap().is_empty());
        assert_eq!(
            monitor
                .get_monitors(&scope("t1"), &actor("local", "node1"))
                .await
                .len(),
            1
        );
    }
}
