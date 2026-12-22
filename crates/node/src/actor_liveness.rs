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

//! Liveness of the actor entries in the object registry.
//!
//! Every actor has one owner: the node it runs on. Each node judges only the actors it owns, and
//! reads only those: the registry filters on the owning node, so a node never pages (or probes
//! over the network) the entries of other nodes. An owned actor is alive when the local
//! `ActorRegistry` says so (no round trip); a live one refreshes its heartbeat and a dead one
//! records a heartbeat failure, which advances its health toward DEAD. Judging from several
//! nodes would count one miss once per node and reach DEAD that many times too fast.
//!
//! The actors of a node that died are nobody's to judge here: the node-death cascade
//! (`mark_objects_dead_by_node`, driven by the stale node registration) marks them DEAD.
//!
//! The sweep pages through the registry with a keyset cursor ([`MAX_PAGE_SIZE`] entries at a time,
//! checked with bounded concurrency), handling the failures of each page before reading the
//! next, so its memory does not grow with the number of actors. The registry filters by owner
//! and health on the server, so other nodes' entries and DEAD, STOPPING and STARTING entries
//! are never read. Recording a failure or a heartbeat changes an entry's health and so moves it
//! out of (or into) the filtered set; a cursor continues after the last key read, so those
//! moves cannot make the sweep skip or repeat the entries that follow.
//!
//! HEALTHY and DEGRADED entries are read in one pass with a multi-status filter. Every entry is
//! therefore read exactly once per sweep: a miss that turns a HEALTHY entry DEGRADED cannot be
//! counted a second time, because the cursor has already moved past its key.

use std::sync::Arc;

use futures::stream::{self, StreamExt};
use plexspaces_actor::object_registry::ObjectRegistryError;
use plexspaces_actor::{
    ActorId, ActorRegistry, BoundedScopes, DiscoverCursor, DiscoverOptions, ObjectRegistration,
    ObjectRegistry, RequestContext, RequestContextExt, ScopeLabels,
};
use plexspaces_proto::object_registry::v1::{HealthStatus, ObjectType};

use plexspaces_common::MAX_PAGE_SIZE;

/// Liveness checks (local lookups, registry updates) in flight at once.
const CHECK_CONCURRENCY: usize = 16;

/// An actor found dead: the scope it is registered in and its canonical id.
type DeadActor = (RequestContext, String);

/// Checks every HEALTHY and DEGRADED actor entry owned by this node (all tenants) and keeps its
/// health in sync with the actor's real state. DEAD, STOPPING and STARTING entries, and the
/// entries of other nodes, are not read.
pub(crate) async fn check_actor_liveness(
    local_node_id: &str,
    actor_registry: &ActorRegistry,
    object_registry: &Arc<dyn ObjectRegistry>,
    unowned_scopes: &BoundedScopes<ScopeLabels>,
) {
    // system-scope: the sweep covers every tenant of this node and serves no request.
    let system = RequestContext::system_admin();
    let mut cursor = DiscoverCursor::First;
    loop {
        let options = DiscoverOptions {
            object_type: Some(ObjectType::ObjectTypeActor),
            node_id: Some(local_node_id.to_string()),
            health_statuses: vec![
                HealthStatus::HealthStatusHealthy,
                HealthStatus::HealthStatusDegraded,
            ],
            cursor: Some(cursor),
            limit: MAX_PAGE_SIZE,
            ..Default::default()
        };
        let page = match object_registry.discover(&system, options).await {
            Ok(page) => page,
            Err(e) => {
                tracing::warn!(node_id = %local_node_id, error = %e, "Actor liveness: discover failed");
                return;
            }
        };
        let Some(last) = page.last() else {
            return;
        };
        let (next, read) = (DiscoverCursor::after(last), page.len());
        let dead = check_page(
            local_node_id,
            actor_registry,
            object_registry,
            unowned_scopes,
            page,
        )
        .await;
        record_failures(object_registry, dead).await;
        if read < MAX_PAGE_SIZE {
            return;
        }
        cursor = next;
    }
}

/// Checks one page of registrations: live actors refresh their heartbeat now, the dead ones are
/// returned. An entry this node does not own is never judged, even if a registry backend
/// ignored the owner filter: only the owner may record a miss. Each skipped entry is counted in
/// `plexspaces_actor_liveness_unowned_total` under bounded `tenant_id`/`namespace` labels, and
/// a page logs one error however many entries it skipped.
async fn check_page(
    local_node_id: &str,
    actor_registry: &ActorRegistry,
    object_registry: &Arc<dyn ObjectRegistry>,
    unowned_scopes: &BoundedScopes<ScopeLabels>,
    page: Vec<ObjectRegistration>,
) -> Vec<DeadActor> {
    let mut owned = Vec::with_capacity(page.len());
    let mut unowned = 0usize;
    let mut first_unowned = None;
    for registration in page {
        if registration.node_id != local_node_id {
            let scope =
                unowned_scopes.admit_and_get(&registration.tenant_id, &registration.namespace);
            metrics::counter!("plexspaces_actor_liveness_unowned_total",
                "tenant_id" => scope.tenant_id.clone(),
                "namespace" => scope.namespace.clone()
            )
            .increment(1);
            unowned += 1;
            first_unowned.get_or_insert((registration.object_id, registration.tenant_id));
            continue;
        }
        // tenant-source: the tenant and namespace of the registry row being checked; the sweep
        // acts on the row's own scope, there is no caller.
        let ctx = RequestContext::new_without_auth(
            registration.tenant_id.clone(),
            registration.namespace.clone(),
        );
        owned.push((ctx, registration.object_id));
    }
    if let Some((actor_id, tenant_id)) = first_unowned {
        tracing::error!(
            unowned,
            first_actor_id = %actor_id,
            first_tenant_id = %tenant_id,
            "Actor liveness: registry returned entries this node does not own; skipped"
        );
    }
    check_local_actors(actor_registry, object_registry, owned).await
}

/// Refreshes the heartbeat of the local actors that run and returns those that do not.
async fn check_local_actors(
    actor_registry: &ActorRegistry,
    object_registry: &Arc<dyn ObjectRegistry>,
    actors: Vec<(RequestContext, String)>,
) -> Vec<DeadActor> {
    stream::iter(actors)
        .map(|(ctx, object_id)| async move {
            let alive = match ActorId::from_canonical(&object_id) {
                Ok(actor_id) => actor_registry.is_actor_activated(&ctx, &actor_id).await,
                // Not an actor id this node can resolve: nothing to say about it.
                Err(_) => return None,
            };
            refresh_if_alive(object_registry, ctx, object_id, alive).await
        })
        .buffer_unordered(CHECK_CONCURRENCY)
        .filter_map(|dead| async move { dead })
        .collect()
        .await
}

/// Records the heartbeat failure of every dead actor, with bounded concurrency.
pub(crate) async fn record_failures(
    object_registry: &Arc<dyn ObjectRegistry>,
    dead: Vec<DeadActor>,
) {
    stream::iter(dead)
        .for_each_concurrent(CHECK_CONCURRENCY, |(ctx, object_id)| async move {
            record_liveness(object_registry, &ctx, &object_id, false).await;
        })
        .await;
}

/// Refreshes the heartbeat of a live actor; a dead one is returned instead.
async fn refresh_if_alive(
    object_registry: &Arc<dyn ObjectRegistry>,
    ctx: RequestContext,
    object_id: String,
    alive: bool,
) -> Option<DeadActor> {
    if alive {
        record_liveness(object_registry, &ctx, &object_id, true).await;
        None
    } else {
        Some((ctx, object_id))
    }
}

/// Whether a registry error says the object does not exist (it vanished since it was read).
pub(crate) fn is_not_found(error: &(dyn std::error::Error + Send + Sync + 'static)) -> bool {
    matches!(
        error.downcast_ref::<ObjectRegistryError>(),
        Some(ObjectRegistryError::ObjectNotFound(_))
    )
}

/// Records one liveness observation. An entry that vanished meanwhile is not an error.
async fn record_liveness(
    object_registry: &Arc<dyn ObjectRegistry>,
    ctx: &RequestContext,
    object_id: &str,
    alive: bool,
) {
    let outcome = if alive {
        object_registry
            .heartbeat(ctx, ObjectType::ObjectTypeActor, object_id)
            .await
    } else {
        object_registry
            .record_heartbeat_failure(ctx, ObjectType::ObjectTypeActor, object_id)
            .await
            .map(|_| ())
    };
    if let Err(e) = outcome {
        if !is_not_found(e.as_ref()) {
            tracing::warn!(actor_id = %object_id, alive, error = %e, "Actor liveness: update failed");
        }
    }
}

#[cfg(test)]
mod tests {
    use async_trait::async_trait;
    use plexspaces_actor::object_registry::{ObjectRegistryImpl, SqliteObjectRegistryRepository};
    use plexspaces_actor::{ActorRegistrationParams, ActorStateHandle, MessageSender};

    use super::*;

    /// Sender of a running test actor; the sweep only asks whether it is registered.
    struct RunningSender(&'static str);

    #[async_trait]
    impl MessageSender for RunningSender {
        async fn tell(
            &self,
            _ctx: &RequestContext,
            _message: plexspaces_proto::common::v1::Message,
        ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
            Ok(())
        }

        fn tenant_id(&self) -> Option<&str> {
            Some(self.0)
        }

        fn local_state_handle(&self) -> Option<Arc<dyn ActorStateHandle>> {
            None
        }

        async fn set_local_state_handle(&self, _handle: Option<Arc<dyn ActorStateHandle>>) {}

        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    fn new_scopes() -> BoundedScopes<ScopeLabels> {
        BoundedScopes::new(ScopeLabels::new)
    }

    /// One sweep of the node "local".
    async fn sweep(actors: &ActorRegistry, registry: &Arc<dyn ObjectRegistry>) {
        check_actor_liveness("local", actors, registry, &new_scopes()).await;
    }

    async fn new_object_registry() -> Arc<dyn ObjectRegistry> {
        let repository = Arc::new(
            SqliteObjectRegistryRepository::new(
                ":memory:",
                Arc::new(plexspaces_common::SystemClock),
            )
            .await
            .unwrap(),
        );
        Arc::new(ObjectRegistryImpl::new(repository))
    }

    /// Registers a HEALTHY actor entry that dies after one missed heartbeat.
    async fn register_actor(
        registry: &Arc<dyn ObjectRegistry>,
        tenant: &str,
        object_id: &str,
        node_id: &str,
    ) {
        register_actor_with(
            registry,
            tenant,
            object_id,
            node_id,
            HealthStatus::HealthStatusHealthy,
            1,
        )
        .await;
    }

    async fn register_actor_with(
        registry: &Arc<dyn ObjectRegistry>,
        tenant: &str,
        object_id: &str,
        node_id: &str,
        health: HealthStatus,
        max_failures: u32,
    ) {
        let ctx = RequestContext::new_without_auth(tenant.to_string(), "ns".to_string());
        registry
            .register(
                &ctx,
                ObjectRegistration {
                    object_id: object_id.to_string(),
                    object_type: ObjectType::ObjectTypeActor as i32,
                    node_id: node_id.to_string(),
                    grpc_address: "http://node:9000".to_string(),
                    health_status: health as i32,
                    max_heartbeat_failures: max_failures,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
    }

    async fn local_actor_registry() -> ActorRegistry {
        ActorRegistry::new(
            "local".to_string(),
            plexspaces_actor::in_memory_object_registry().await,
            Arc::new(plexspaces_actor::NoMetricScopes),
        )
    }

    async fn health_of(registry: &Arc<dyn ObjectRegistry>, tenant: &str, object_id: &str) -> i32 {
        let ctx = RequestContext::new_without_auth(tenant.to_string(), "ns".to_string());
        registry
            .lookup(&ctx, object_id, Some(ObjectType::ObjectTypeActor))
            .await
            .unwrap()
            .expect("registered")
            .health_status
    }

    #[tokio::test]
    async fn an_actor_owned_by_another_node_is_not_read_or_judged() {
        let id = "a@worker::ns@remote-node";
        let registry = new_object_registry().await;
        register_actor(&registry, "tenant-a", id, "remote-node").await;

        sweep(&local_actor_registry().await, &registry).await;

        assert_eq!(
            health_of(&registry, "tenant-a", id).await,
            HealthStatus::HealthStatusHealthy as i32,
            "only the owning node records heartbeat failures"
        );
        assert_eq!(
            failures_of(&registry, id).await,
            0,
            "no miss, not even a refresh"
        );
    }

    #[tokio::test]
    async fn the_sweep_pages_only_this_nodes_actors_among_interleaved_owners() {
        let registry = new_object_registry().await;
        let mut owned = Vec::new();
        let mut foreign = Vec::new();
        for n in 0..2 * MAX_PAGE_SIZE + 10 {
            let (id, node, bucket) = if n % 2 == 0 {
                (format!("a{n}//worker::ns@local"), "local", &mut owned)
            } else {
                (format!("a{n}//worker::ns@other"), "other", &mut foreign)
            };
            register_actor_with(
                &registry,
                "tenant-a",
                &id,
                node,
                HealthStatus::HealthStatusHealthy,
                5,
            )
            .await;
            bucket.push(id);
        }
        assert!(
            owned.len() > MAX_PAGE_SIZE,
            "the owned entries span more than one page"
        );

        sweep(&local_actor_registry().await, &registry).await;

        // Each owned entry took exactly one miss (none skipped or repeated although its health
        // moved mid-sweep); the other node's entries were never touched.
        for id in &owned {
            assert_eq!(failures_of(&registry, id).await, 1, "{id}");
        }
        for id in &foreign {
            assert_eq!(failures_of(&registry, id).await, 0, "{id}");
            assert_eq!(
                health_of(&registry, "tenant-a", id).await,
                HealthStatus::HealthStatusHealthy as i32
            );
        }
    }

    #[tokio::test]
    async fn a_dead_owners_actors_are_handled_by_the_node_death_cascade_not_the_sweep() {
        let id = "a//worker::ns@dead-node";
        let registry = new_object_registry().await;
        register_actor_with(
            &registry,
            "tenant-a",
            id,
            "dead-node",
            HealthStatus::HealthStatusHealthy,
            5,
        )
        .await;

        sweep(&local_actor_registry().await, &registry).await;
        assert_eq!(
            health_of(&registry, "tenant-a", id).await,
            HealthStatus::HealthStatusHealthy as i32,
            "this node's sweep does not judge another node's actors"
        );

        // The cascade a surviving node runs when the owner's node registration goes stale.
        let system = RequestContext::system_admin();
        assert_eq!(
            registry
                .mark_objects_dead_by_node(&system, "dead-node")
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            health_of(&registry, "tenant-a", id).await,
            HealthStatus::HealthStatusDead as i32
        );
    }

    #[tokio::test]
    async fn an_entry_returned_for_another_owner_is_skipped_by_the_check() {
        let registry = new_object_registry().await;
        let page = vec![ObjectRegistration {
            object_id: "a//worker::ns@other".to_string(),
            object_type: ObjectType::ObjectTypeActor as i32,
            tenant_id: "tenant-a".to_string(),
            namespace: "ns".to_string(),
            node_id: "other".to_string(),
            ..Default::default()
        }];

        let dead = check_page(
            "local",
            &local_actor_registry().await,
            &registry,
            &new_scopes(),
            page,
        )
        .await;

        assert!(
            dead.is_empty(),
            "never judge an entry whose owner is another node"
        );
    }

    #[tokio::test]
    async fn unowned_entries_are_labelled_by_a_bounded_set_of_scopes() {
        let registry = new_object_registry().await;
        let scopes = new_scopes();
        let page: Vec<ObjectRegistration> = (0..2 * plexspaces_actor::MAX_SCOPES_PER_TENANT)
            .map(|n| ObjectRegistration {
                object_id: format!("a{n}//worker::ns{n}@other"),
                object_type: ObjectType::ObjectTypeActor as i32,
                tenant_id: "tenant-a".to_string(),
                namespace: format!("ns{n}"),
                node_id: "other".to_string(),
                ..Default::default()
            })
            .collect();

        check_page(
            "local",
            &local_actor_registry().await,
            &registry,
            &scopes,
            page,
        )
        .await;

        assert_eq!(scopes.admitted(), plexspaces_actor::MAX_SCOPES_PER_TENANT);
    }

    #[tokio::test]
    async fn a_local_actor_that_is_gone_is_marked_dead_by_its_owner() {
        let id = "a//worker::ns@local";
        let registry = new_object_registry().await;
        register_actor(&registry, "tenant-a", id, "local").await;

        sweep(&local_actor_registry().await, &registry).await;

        assert_eq!(
            health_of(&registry, "tenant-a", id).await,
            HealthStatus::HealthStatusDead as i32
        );
    }

    #[tokio::test]
    async fn a_running_local_actor_stays_healthy() {
        let id = "a//worker::ns@local";
        let registry = new_object_registry().await;
        register_actor(&registry, "tenant-a", id, "local").await;
        let actors = local_actor_registry().await;
        let scope = RequestContext::new_without_auth("tenant-a".to_string(), "ns".to_string());
        actors
            .register_actor(
                &scope,
                ActorRegistrationParams {
                    actor_id: ActorId::from_canonical(id).unwrap(),
                    sender: Arc::new(RunningSender("tenant-a")),
                    actor_type: "worker".to_string(),
                    config: None,
                    instance: None,
                    behavior_kind: None,
                },
            )
            .await
            .unwrap();

        sweep(&actors, &registry).await;

        assert_eq!(
            health_of(&registry, "tenant-a", id).await,
            HealthStatus::HealthStatusHealthy as i32
        );
    }

    #[tokio::test]
    async fn an_entry_without_an_owning_node_is_not_judged_dead() {
        let id = "a//worker::ns@local";
        let registry = new_object_registry().await;
        register_actor(&registry, "tenant-a", id, "").await;

        sweep(&local_actor_registry().await, &registry).await;

        assert_eq!(
            health_of(&registry, "tenant-a", id).await,
            HealthStatus::HealthStatusHealthy as i32,
            "a missing owner is an error to report, not a death"
        );
    }

    #[tokio::test]
    async fn the_sweep_marks_dead_every_local_actor_across_pages() {
        let registry = new_object_registry().await;
        let ids: Vec<String> = (0..MAX_PAGE_SIZE + 5)
            .map(|n| format!("a{n}//worker::ns@local"))
            .collect();
        for id in &ids {
            register_actor(&registry, "tenant-a", id, "local").await;
        }

        sweep(&local_actor_registry().await, &registry).await;

        // Failures are recorded page by page; none may make the sweep skip the next entries.
        for id in &ids {
            assert_eq!(
                health_of(&registry, "tenant-a", id).await,
                HealthStatus::HealthStatusDead as i32,
                "{id}"
            );
        }
    }

    async fn failures_of(registry: &Arc<dyn ObjectRegistry>, object_id: &str) -> u32 {
        let ctx = RequestContext::new_without_auth("tenant-a".to_string(), "ns".to_string());
        registry
            .lookup(&ctx, object_id, Some(ObjectType::ObjectTypeActor))
            .await
            .unwrap()
            .expect("registered")
            .heartbeat_failure_count
    }

    #[tokio::test]
    async fn entries_that_are_not_healthy_or_degraded_are_not_read() {
        let registry = new_object_registry().await;
        let skipped = [
            ("dead//worker::ns@local", HealthStatus::HealthStatusDead),
            (
                "stopping//worker::ns@local",
                HealthStatus::HealthStatusStopping,
            ),
            (
                "starting//worker::ns@local",
                HealthStatus::HealthStatusStarting,
            ),
        ];
        for (id, health) in &skipped {
            register_actor_with(&registry, "tenant-a", id, "local", health.clone(), 5).await;
        }

        sweep(&local_actor_registry().await, &registry).await;

        for (id, health) in &skipped {
            assert_eq!(
                health_of(&registry, "tenant-a", id).await,
                health.clone() as i32,
                "{id}"
            );
            assert_eq!(failures_of(&registry, id).await, 0, "{id} was judged");
        }
    }

    #[tokio::test]
    async fn a_degraded_entry_is_swept() {
        let id = "a//worker::ns@local";
        let registry = new_object_registry().await;
        register_actor_with(
            &registry,
            "tenant-a",
            id,
            "local",
            HealthStatus::HealthStatusDegraded,
            1,
        )
        .await;

        sweep(&local_actor_registry().await, &registry).await;

        assert_eq!(
            health_of(&registry, "tenant-a", id).await,
            HealthStatus::HealthStatusDead as i32
        );
    }

    #[tokio::test]
    async fn healthy_and_degraded_entries_across_pages_each_count_one_miss() {
        let registry = new_object_registry().await;
        let ids: Vec<String> = (0..MAX_PAGE_SIZE + 5)
            .map(|n| format!("a{n}//worker::ns@local"))
            .collect();
        for (n, id) in ids.iter().enumerate() {
            let health = if n % 2 == 0 {
                HealthStatus::HealthStatusHealthy
            } else {
                HealthStatus::HealthStatusDegraded
            };
            register_actor_with(&registry, "tenant-a", id, "local", health, 5).await;
        }

        sweep(&local_actor_registry().await, &registry).await;

        // A single read of each entry: none skipped, none counted twice after its status moved.
        for id in &ids {
            assert_eq!(failures_of(&registry, id).await, 1, "{id}");
        }
    }

    #[tokio::test]
    async fn one_sweep_counts_one_miss_once() {
        let id = "a//worker::ns@local";
        let registry = new_object_registry().await;
        register_actor_with(
            &registry,
            "tenant-a",
            id,
            "local",
            HealthStatus::HealthStatusHealthy,
            3,
        )
        .await;

        sweep(&local_actor_registry().await, &registry).await;

        // HEALTHY becomes DEGRADED in the sweep; the DEGRADED pass must not see it again.
        assert_eq!(failures_of(&registry, id).await, 1);
        assert_eq!(
            health_of(&registry, "tenant-a", id).await,
            HealthStatus::HealthStatusDegraded as i32
        );
    }
}
