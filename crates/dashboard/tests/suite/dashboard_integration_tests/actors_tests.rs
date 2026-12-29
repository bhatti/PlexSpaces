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

//! `GetActors` and the per-type actor counts of the summary and node dashboard.

use super::support::{
    create_dashboard_service, create_test_node, register_noop_behaviors, NoopFsmBehavior,
};
use plexspaces_actor::ActorBuilder;
use plexspaces_actor::{RequestContext, RequestContextExt};
use plexspaces_proto::dashboard::v1::{
    dashboard_service_server::DashboardService, GetActorsRequest, GetNodeDashboardRequest,
    GetSummaryRequest,
};
use tonic::Request;

#[tokio::test]
async fn test_get_actors_empty() {
    // ARRANGE
    let (_db, node) = create_test_node("test-node-actors-empty").await;
    let service = create_dashboard_service(node.clone()).await;

    // ACT
    let request = Request::new(GetActorsRequest {
        request_id: ulid::Ulid::new().to_string(),
        node_id: String::new(),
        tenant_id: String::new(),
        namespace: String::new(),
        actor_id_pattern: String::new(),
        actor_group: String::new(),
        actor_type: String::new(),
        status: String::new(),
        since: None,
        page: None,
        behavior_kind: String::new(),
    });

    let response = service.get_actors(request).await.unwrap();
    let actors_response = response.into_inner();

    // ASSERT
    assert_eq!(
        actors_response.actors.len(),
        0,
        "Should have 0 actors initially"
    );
    assert!(actors_response.page.is_some(), "Should have pagination");
}

#[tokio::test]
async fn test_get_actors_reports_fsm_current_status() {
    let (_db, node) = create_test_node("test-node-fsm-status").await;
    let ctx = RequestContext::new_without_auth("fsm-tenant".to_string(), "fsm".to_string());
    ActorBuilder::new(Box::new(NoopFsmBehavior))
        .with_name("fsm-actor")
        .spawn(&ctx, node.service_locator())
        .await
        .unwrap();

    let service = create_dashboard_service(node.clone()).await;
    let request = Request::new(GetActorsRequest {
        request_id: ulid::Ulid::new().to_string(),
        node_id: node.id().as_str().to_string(),
        tenant_id: "fsm-tenant".to_string(),
        namespace: "fsm".to_string(),
        actor_id_pattern: String::new(),
        actor_group: String::new(),
        actor_type: "gen_state_machine".to_string(),
        status: "active".to_string(),
        since: None,
        page: None,
        behavior_kind: "gen_state_machine".to_string(),
    });

    let response = service.get_actors(request).await.unwrap().into_inner();
    assert_eq!(response.actors.len(), 1);
    assert_eq!(response.actors[0].actor_type, "gen_state_machine");
    assert_eq!(response.actors[0].behavior_kind, "gen_state_machine");
    assert_eq!(response.actors[0].status, "active");
}

#[tokio::test]
async fn test_get_actors_with_all_filters() {
    let (_db, node) = create_test_node("test-node-actors-filter").await;
    let service = create_dashboard_service(node).await;

    let request = Request::new(GetActorsRequest {
        request_id: ulid::Ulid::new().to_string(),
        node_id: "test-node".to_string(),
        tenant_id: "test-tenant".to_string(),
        namespace: "test-namespace".to_string(),
        actor_id_pattern: "test".to_string(),
        actor_group: "test-group".to_string(),
        actor_type: "test-type".to_string(),
        status: "running".to_string(),
        since: None,
        page: Some(plexspaces_proto::common::v1::PageRequest {
            request_id: ulid::Ulid::new().to_string(),
            offset: 0,
            limit: 20,
            filter: String::new(),
            order_by: String::new(),
        }),
        behavior_kind: String::new(),
    });

    let response = DashboardService::get_actors(&service, request).await;
    assert!(response.is_ok());

    let actors_response = response.unwrap().into_inner();
    assert!(actors_response.page.is_some());
}

#[tokio::test]
async fn test_actors_by_type_on_home_page() {
    use plexspaces_actor::ActorId;

    // ARRANGE: Create node and spawn actors with different types
    let (_db, node) = create_test_node("test-node-actors-type").await;
    let service_locator = node.service_locator();

    // Register behavior types so actor spawning works
    let ctx = RequestContext::new_without_auth("internal".to_string(), "system".to_string());
    register_noop_behaviors(&node, &[ctx.clone()], &["counter", "worker"]).await;

    // Spawn actors with different types
    let actor_factory = service_locator
        .get_actor_factory()
        .await
        .expect("ActorFactory should be available");

    // Spawn 3 Counter actors
    for i in 0..3 {
        let actor_id = ActorId::new(
            format!("counter-{}", i),
            "counter",
            "system",
            "test-node-actors-type",
        )
        .expect("valid counter actor id");
        let spec = {
            use plexspaces_actor::ActorSpawnSpec;
            use plexspaces_proto::common::v1::ActorIdentity;
            ActorSpawnSpec {
                identity: Some(ActorIdentity {
                    name: actor_id.name().to_string(),
                    actor_type: "counter".to_string(),
                }),
                role: String::new(),
                namespace: "system".to_string(),
                behavior_kind: String::new(),
                ..Default::default()
            }
        };
        actor_factory
            .spawn_actor(&ctx, &spec, vec![])
            .await
            .expect("Should spawn counter actor");
    }

    // Spawn 2 Worker actors
    for i in 0..2 {
        let actor_id = ActorId::new(
            format!("worker-{}", i),
            "worker",
            "system",
            "test-node-actors-type",
        )
        .expect("valid worker actor id");
        let spec = {
            use plexspaces_actor::ActorSpawnSpec;
            use plexspaces_proto::common::v1::ActorIdentity;
            ActorSpawnSpec {
                identity: Some(ActorIdentity {
                    name: actor_id.name().to_string(),
                    actor_type: "worker".to_string(),
                }),
                role: String::new(),
                namespace: "system".to_string(),
                behavior_kind: String::new(),
                ..Default::default()
            }
        };
        actor_factory
            .spawn_actor(&ctx, &spec, vec![])
            .await
            .expect("Should spawn worker actor");
    }

    // ACT: Get summary from dashboard
    let service = create_dashboard_service(node.clone()).await;
    let request = Request::new(GetSummaryRequest {
        request_id: ulid::Ulid::new().to_string(),
        tenant_id: String::new(),
        node_id: String::new(),
        cluster_id: String::new(),
        since: None,
    });

    let response = DashboardService::get_summary(&service, request).await;
    assert!(response.is_ok(), "get_summary should succeed");

    let summary = response.unwrap().into_inner();

    // ASSERT: Verify actors_by_type is populated
    assert!(
        !summary.actors_by_type.is_empty(),
        "Actors by type should not be empty after spawning actors"
    );

    // Verify specific actor types
    assert_eq!(
        summary.actors_by_type.get("counter"),
        Some(&3u32),
        "Should have 3 counter actors"
    );
    assert_eq!(
        summary.actors_by_type.get("worker"),
        Some(&2u32),
        "Should have 2 worker actors"
    );
}

#[tokio::test]
async fn test_actors_by_type_on_node_page() {
    use plexspaces_actor::ActorId;

    // ARRANGE: Create node and spawn actors
    let (_db, node) = create_test_node("test-node-actors-node-type").await;
    let service_locator = node.service_locator();

    // Register behavior types so actor spawning works
    let ctx = RequestContext::new_without_auth("internal".to_string(), "system".to_string());
    register_noop_behaviors(&node, &[ctx.clone()], &["calculator"]).await;

    // Spawn actors
    let actor_factory = service_locator
        .get_actor_factory()
        .await
        .expect("ActorFactory should be available");

    // Spawn 2 calculator actors
    for i in 0..2 {
        let actor_id = ActorId::new(
            format!("calculator-{}", i),
            "calculator",
            "system",
            "test-node-actors-node-type",
        )
        .expect("valid calculator actor id");
        let spec = {
            use plexspaces_actor::ActorSpawnSpec;
            use plexspaces_proto::common::v1::ActorIdentity;
            ActorSpawnSpec {
                identity: Some(ActorIdentity {
                    name: actor_id.name().to_string(),
                    actor_type: "calculator".to_string(),
                }),
                role: String::new(),
                namespace: "system".to_string(),
                behavior_kind: String::new(),
                ..Default::default()
            }
        };
        actor_factory
            .spawn_actor(&ctx, &spec, vec![])
            .await
            .expect("Should spawn calculator actor");
    }

    // ACT: Get node dashboard
    let service = create_dashboard_service(node.clone()).await;
    let request = Request::new(GetNodeDashboardRequest {
        request_id: ulid::Ulid::new().to_string(),
        node_id: "test-node-actors-node-type".to_string(),
        since: None,
    });

    let response = DashboardService::get_node_dashboard(&service, request).await;
    assert!(response.is_ok(), "get_node_dashboard should succeed");

    let dashboard = response.unwrap().into_inner();

    // ASSERT: Verify summary has actors_by_type
    assert!(
        dashboard.summary.is_some(),
        "Node dashboard should have summary"
    );
    let summary = dashboard.summary.unwrap();

    assert!(
        !summary.actors_by_type.is_empty(),
        "Actors by type should not be empty on node page"
    );
    assert_eq!(
        summary.actors_by_type.get("calculator"),
        Some(&2u32),
        "Should have 2 calculator actors on node page"
    );
}

#[tokio::test]
async fn test_actors_by_type_empty_initially() {
    // ARRANGE: Create empty node (no actors)
    let (_db, node) = create_test_node("test-node-empty-actors-type").await;
    let service = create_dashboard_service(node.clone()).await;

    // ACT: Get summary
    let request = Request::new(GetSummaryRequest {
        request_id: ulid::Ulid::new().to_string(),
        tenant_id: String::new(),
        node_id: String::new(),
        cluster_id: String::new(),
        since: None,
    });

    let response = DashboardService::get_summary(&service, request).await;
    assert!(
        response.is_ok(),
        "get_summary should succeed for empty node"
    );

    let summary = response.unwrap().into_inner();

    // ASSERT: Actors by type should be empty
    assert!(
        summary.actors_by_type.is_empty(),
        "Actors by type should be empty when no actors are spawned"
    );
}
