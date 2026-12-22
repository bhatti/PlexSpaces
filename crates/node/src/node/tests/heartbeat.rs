// SPDX-License-Identifier: AGPL-3.0-or-later

//! The stale-heartbeat scan only advances the health of other nodes' node registrations.
//!
//! Every test shares ONE `ManualClock` between the node registry (which stamps heartbeats), the
//! object registry (which judges staleness) and the scan (which judges electability): the clock
//! only moves when a test moves it, so no threshold is ever crossed by accident and nothing
//! depends on how long a test takes.

use super::super::heartbeat::{scan_stale_node_registrations, STALE_THRESHOLD_HEARTBEATS};
use super::support::*;
use plexspaces_common::{Clock as _, ManualClock};
use plexspaces_proto::node::v1::{NodeRegistration, NodeRole};
use plexspaces_proto::object_registry::v1::{HealthStatus, ObjectRegistration, ObjectType};

/// Heartbeat interval of the simulated cluster: a node is stale after
/// `STALE_THRESHOLD_HEARTBEATS` (3) intervals, i.e. 30 s, and electable while its heartbeat is
/// younger than 1.5 intervals, i.e. 15 s. Whole seconds because the registry stores heartbeats
/// in seconds.
const HEARTBEAT_INTERVAL_SECS: i64 = 10;
const HEARTBEAT_INTERVAL_MS: u64 = HEARTBEAT_INTERVAL_SECS as u64 * 1000;

/// Heartbeat age of exactly 1.5 intervals: no longer younger than the electable bound.
const ELECTABLE_BOUND_SECS: i64 = HEARTBEAT_INTERVAL_SECS * 3 / 2;

/// Heartbeat age of exactly 3 intervals: the registry's staleness test is strictly "older than".
const STALE_BOUND_SECS: i64 = HEARTBEAT_INTERVAL_SECS * STALE_THRESHOLD_HEARTBEATS as i64;

/// A node builder whose services (and so both registries and the scan) read `clock`.
fn node_builder(node_id: &str, clock: &Arc<ManualClock>) -> NodeBuilder {
    NodeBuilder::new(node_id)
        .with_in_memory_backends()
        .with_clock(clock.clone())
}

/// A heartbeat `age_secs` old on `clock`.
fn heartbeat_aged(clock: &ManualClock, age_secs: i64) -> Option<prost_types::Timestamp> {
    Some(prost_types::Timestamp {
        seconds: clock.now_ms() / 1000 - age_secs,
        nanos: 0,
    })
}

/// A heartbeat just past the stale threshold.
fn stale_heartbeat(clock: &ManualClock) -> Option<prost_types::Timestamp> {
    heartbeat_aged(clock, STALE_BOUND_SECS + 1)
}

fn registration(
    object_type: ObjectType,
    object_id: &str,
    node_id: &str,
    tenant: &str,
    last_heartbeat: Option<prost_types::Timestamp>,
) -> ObjectRegistration {
    ObjectRegistration {
        object_type: object_type as i32,
        object_id: object_id.to_string(),
        object_name: object_id.to_string(),
        node_id: node_id.to_string(),
        grpc_address: "http://peer:9000".to_string(),
        tenant_id: tenant.to_string(),
        // Node registrations live in the system scope, everything else in the tenant's.
        namespace: if tenant.is_empty() {
            String::new()
        } else {
            "ns".to_string()
        },
        health_status: HealthStatus::HealthStatusHealthy as i32,
        max_heartbeat_failures: 3,
        last_heartbeat,
        ..Default::default()
    }
}

async fn found(
    node: &Node,
    ctx: &RequestContext,
    object_type: ObjectType,
    object_id: &str,
) -> ObjectRegistration {
    let registry = node
        .service_locator()
        .get_object_registry()
        .await
        .expect("object registry");
    registry
        .lookup_full(ctx, object_type, object_id)
        .await
        .unwrap()
        .expect("registration exists")
}

async fn health_of(
    node: &Node,
    ctx: &RequestContext,
    object_type: ObjectType,
    object_id: &str,
) -> HealthStatus {
    HealthStatus::try_from(found(node, ctx, object_type, object_id).await.health_status).unwrap()
}

/// Missed heartbeats recorded against the node registration `node_id`.
async fn failures_of(node: &Node, admin: &RequestContext, node_id: &str) -> u32 {
    found(node, admin, ObjectType::ObjectTypeNode, node_id)
        .await
        .heartbeat_failure_count
}

/// Registers `node_id` through the node registry, which stamps the heartbeat from the clock.
async fn register_live_node(node: &Node, admin: &RequestContext, node_id: &str) {
    let node_registry = node
        .service_locator()
        .get_node_registry()
        .await
        .expect("node registry");
    node_registry
        .register_node(
            admin,
            NodeRegistration {
                node_id: node_id.to_string(),
                node_address: format!("http://{node_id}:9000"),
                node_role: NodeRole::NodeRoleFull as i32,
                ..Default::default()
            },
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn only_peer_node_registrations_are_driven_dead() {
    let clock = Arc::new(ManualClock::new());
    let node = node_builder("local", &clock).build().await;
    node.initialize_services().await.unwrap();
    let registry = node
        .service_locator()
        .get_object_registry()
        .await
        .expect("object registry");
    let admin = node
        .service_locator()
        .request_context_for_system_operations()
        .await;
    let tenant = RequestContext::new_without_auth("t1".to_string(), "ns".to_string());

    registry
        .register(
            &admin,
            registration(
                ObjectType::ObjectTypeNode,
                "peer",
                "peer",
                "",
                stale_heartbeat(&clock),
            ),
        )
        .await
        .unwrap();
    // Registrations of a node nobody tracks as dead: never heartbeated (process group member)
    // or failed by their own owner's liveness sweep (actor), so the scan leaves them alone.
    registry
        .register(
            &tenant,
            registration(
                ObjectType::ObjectTypeProcessGroup,
                "group-1",
                "other",
                "t1",
                stale_heartbeat(&clock),
            ),
        )
        .await
        .unwrap();
    registry
        .register(
            &tenant,
            registration(
                ObjectType::ObjectTypeActor,
                "worker@other",
                "other",
                "t1",
                stale_heartbeat(&clock),
            ),
        )
        .await
        .unwrap();

    // One scan per heartbeat interval, as the periodic task runs it; a repeat within the same
    // interval would be a no-op.
    for _ in 0..5 {
        scan_stale_node_registrations("local", &node.service_locator(), HEARTBEAT_INTERVAL_MS)
            .await;
        clock.advance(std::time::Duration::from_millis(HEARTBEAT_INTERVAL_MS));
    }

    assert_eq!(
        health_of(&node, &admin, ObjectType::ObjectTypeNode, "peer").await,
        HealthStatus::HealthStatusDead
    );
    assert_eq!(
        health_of(
            &node,
            &tenant,
            ObjectType::ObjectTypeProcessGroup,
            "group-1"
        )
        .await,
        HealthStatus::HealthStatusHealthy
    );
    assert_eq!(
        health_of(&node, &tenant, ObjectType::ObjectTypeActor, "worker@other").await,
        HealthStatus::HealthStatusHealthy
    );
}

/// `node_count` nodes share one registry and every one of them runs a scan per round, as the
/// periodic tasks of a real cluster do. A stale peer must collect one failure per round, not
/// one per node, so it is DEGRADED until the last of its `max_heartbeat_failures` rounds.
async fn assert_one_failure_per_round(node_count: usize) {
    const MAX_HEARTBEAT_FAILURES: usize = 3;
    let clock = Arc::new(ManualClock::new());
    let node_ids: Vec<String> = (1..=node_count).map(|n| format!("n{n}")).collect();
    let node = node_builder(node_ids[0].as_str(), &clock).build().await;
    node.initialize_services().await.unwrap();
    let admin = node
        .service_locator()
        .request_context_for_system_operations()
        .await;
    for node_id in &node_ids {
        register_live_node(&node, &admin, node_id).await;
    }
    let registry = node
        .service_locator()
        .get_object_registry()
        .await
        .expect("object registry");
    registry
        .register(
            &admin,
            registration(
                ObjectType::ObjectTypeNode,
                "peer",
                "peer",
                "",
                stale_heartbeat(&clock),
            ),
        )
        .await
        .unwrap();

    for round in 1..=MAX_HEARTBEAT_FAILURES {
        for node_id in &node_ids {
            scan_stale_node_registrations(node_id, &node.service_locator(), HEARTBEAT_INTERVAL_MS)
                .await;
        }
        let expected = if round < MAX_HEARTBEAT_FAILURES {
            HealthStatus::HealthStatusDegraded
        } else {
            HealthStatus::HealthStatusDead
        };
        assert_eq!(
            health_of(&node, &admin, ObjectType::ObjectTypeNode, "peer").await,
            expected,
            "{node_count} nodes, round {round}"
        );

        // The next interval: every live node heartbeats again, the stale peer stays silent.
        clock.advance(std::time::Duration::from_millis(HEARTBEAT_INTERVAL_MS));
        for node_id in &node_ids {
            register_live_node(&node, &admin, node_id).await;
        }
    }
}

/// A node whose own registration is stale is not live, so it is neither elected for a peer nor
/// does it record a failure against itself.
#[tokio::test]
async fn a_node_never_records_failures_for_its_own_stale_registration() {
    let clock = Arc::new(ManualClock::new());
    let node = node_builder("local", &clock).build().await;
    node.initialize_services().await.unwrap();
    let admin = node
        .service_locator()
        .request_context_for_system_operations()
        .await;
    let registry = node
        .service_locator()
        .get_object_registry()
        .await
        .expect("object registry");
    for node_id in ["local", "peer"] {
        registry
            .register(
                &admin,
                registration(
                    ObjectType::ObjectTypeNode,
                    node_id,
                    node_id,
                    "",
                    stale_heartbeat(&clock),
                ),
            )
            .await
            .unwrap();
    }

    for _ in 0..5 {
        scan_stale_node_registrations("local", &node.service_locator(), HEARTBEAT_INTERVAL_MS)
            .await;
    }

    for node_id in ["local", "peer"] {
        assert_eq!(
            health_of(&node, &admin, ObjectType::ObjectTypeNode, node_id).await,
            HealthStatus::HealthStatusHealthy,
            "{node_id}"
        );
    }
}

#[tokio::test]
async fn a_single_node_marks_a_stale_peer_dead_after_max_failures_rounds() {
    assert_one_failure_per_round(1).await;
}

#[tokio::test]
async fn three_nodes_record_one_failure_per_round_for_a_stale_peer() {
    assert_one_failure_per_round(3).await;
}

#[tokio::test]
async fn five_nodes_record_one_failure_per_round_for_a_stale_peer() {
    assert_one_failure_per_round(5).await;
}

#[tokio::test]
async fn a_heartbeat_tick_does_not_scan_for_stale_peers() {
    let clock = Arc::new(ManualClock::new());
    let node = node_builder("local", &clock).build().await;
    node.initialize_services().await.unwrap();
    let admin = node
        .service_locator()
        .request_context_for_system_operations()
        .await;
    let registry = node
        .service_locator()
        .get_object_registry()
        .await
        .expect("object registry");
    registry
        .register(
            &admin,
            registration(
                ObjectType::ObjectTypeNode,
                "peer",
                "peer",
                "",
                stale_heartbeat(&clock),
            ),
        )
        .await
        .unwrap();
    register_live_node(&node, &admin, "local").await;

    node.send_heartbeat_with_capacity().await.unwrap();

    assert_eq!(
        health_of(&node, &admin, ObjectType::ObjectTypeNode, "peer").await,
        HealthStatus::HealthStatusHealthy
    );
}

/// One scan by "a1" of a registry holding the peers `at_3` and `past_3`, whose heartbeats are
/// exactly 3 intervals and 3 intervals plus one second old.
#[tokio::test]
async fn a_peer_is_stale_only_when_older_than_three_heartbeat_intervals() {
    let clock = Arc::new(ManualClock::new());
    let node = node_builder("a1", &clock).build().await;
    node.initialize_services().await.unwrap();
    let admin = node
        .service_locator()
        .request_context_for_system_operations()
        .await;
    let registry = node
        .service_locator()
        .get_object_registry()
        .await
        .expect("object registry");
    register_live_node(&node, &admin, "a1").await;
    for (id, age) in [("at-3", STALE_BOUND_SECS), ("past-3", STALE_BOUND_SECS + 1)] {
        registry
            .register(
                &admin,
                registration(
                    ObjectType::ObjectTypeNode,
                    id,
                    id,
                    "",
                    heartbeat_aged(&clock, age),
                ),
            )
            .await
            .unwrap();
    }

    scan_stale_node_registrations("a1", &node.service_locator(), HEARTBEAT_INTERVAL_MS).await;

    assert_eq!(
        failures_of(&node, &admin, "at-3").await,
        0,
        "exactly 3 intervals old is live"
    );
    assert_eq!(
        failures_of(&node, &admin, "past-3").await,
        1,
        "older than 3 intervals is stale"
    );
}

/// The failures recorded for the stale peer "a15" after nodes "a1" and "a3" each scanned once,
/// while node "a2" (the next node on the ring after "a15", so elected if it counts) is HEALTHY
/// with a heartbeat `candidate_age_secs` old. "a2" runs no scan, so it records only if it is
/// wrongly left in the ring and nobody else is elected.
async fn failures_of_stale_peer_with_candidate_aged(candidate_age_secs: i64) -> u32 {
    let clock = Arc::new(ManualClock::new());
    let node = node_builder("a1", &clock).build().await;
    node.initialize_services().await.unwrap();
    let admin = node
        .service_locator()
        .request_context_for_system_operations()
        .await;
    let registry = node
        .service_locator()
        .get_object_registry()
        .await
        .expect("object registry");
    register_live_node(&node, &admin, "a1").await;
    register_live_node(&node, &admin, "a3").await;
    for (id, last_heartbeat) in [
        ("a2", heartbeat_aged(&clock, candidate_age_secs)),
        ("a15", stale_heartbeat(&clock)),
    ] {
        registry
            .register(
                &admin,
                registration(ObjectType::ObjectTypeNode, id, id, "", last_heartbeat),
            )
            .await
            .unwrap();
    }

    for scanner in ["a1", "a3"] {
        scan_stale_node_registrations(scanner, &node.service_locator(), HEARTBEAT_INTERVAL_MS)
            .await;
    }
    failures_of(&node, &admin, "a15").await
}

#[tokio::test]
async fn a_candidate_younger_than_one_and_a_half_intervals_is_elected() {
    assert_eq!(
        failures_of_stale_peer_with_candidate_aged(ELECTABLE_BOUND_SECS - 1).await,
        0
    );
}

#[tokio::test]
async fn a_candidate_exactly_one_and_a_half_intervals_old_is_not_elected() {
    assert_eq!(
        failures_of_stale_peer_with_candidate_aged(ELECTABLE_BOUND_SECS).await,
        1
    );
}

/// The rings of two scanners can differ (a scanner always counts itself, even when its own
/// heartbeat is already past the electable bound), so both can be elected for the same stale
/// peer in one interval. The second record is then a no-op; the next interval records again.
///
/// Peer "a15" is followed on the ring by "a2" for the silent scanner "a2" (it counts itself)
/// and by "a3" for scanner "a3" (it leaves the silent "a2" out).
#[tokio::test]
async fn two_scanners_electing_themselves_for_one_interval_record_one_failure() {
    let clock = Arc::new(ManualClock::new());
    let node = node_builder("a1", &clock).build().await;
    node.initialize_services().await.unwrap();
    let admin = node
        .service_locator()
        .request_context_for_system_operations()
        .await;
    let registry = node
        .service_locator()
        .get_object_registry()
        .await
        .expect("object registry");
    register_live_node(&node, &admin, "a1").await;
    register_live_node(&node, &admin, "a3").await;
    for (id, last_heartbeat) in [
        ("a2", heartbeat_aged(&clock, ELECTABLE_BOUND_SECS + 1)),
        ("a15", stale_heartbeat(&clock)),
    ] {
        registry
            .register(
                &admin,
                registration(ObjectType::ObjectTypeNode, id, id, "", last_heartbeat),
            )
            .await
            .unwrap();
    }

    for scanner in ["a2", "a3"] {
        scan_stale_node_registrations(scanner, &node.service_locator(), HEARTBEAT_INTERVAL_MS)
            .await;
    }
    assert_eq!(
        failures_of(&node, &admin, "a15").await,
        1,
        "one failure for one interval"
    );

    // The same interval again changes nothing.
    scan_stale_node_registrations("a3", &node.service_locator(), HEARTBEAT_INTERVAL_MS).await;
    assert_eq!(
        failures_of(&node, &admin, "a15").await,
        1,
        "a repeated scan is a no-op"
    );

    // One interval later the silence has lasted one slot longer: recorded again, once.
    clock.advance(std::time::Duration::from_secs(
        HEARTBEAT_INTERVAL_SECS as u64,
    ));
    for scanner in ["a2", "a3"] {
        scan_stale_node_registrations(scanner, &node.service_locator(), HEARTBEAT_INTERVAL_MS)
            .await;
    }
    assert_eq!(
        failures_of(&node, &admin, "a15").await,
        2,
        "the next interval records again"
    );
}

/// Moving the shared clock ages every heartbeat at once: a peer that is live now is stale once
/// the clock passed 3 intervals, and the node that scans keeps its own (re-stamped) liveness.
#[tokio::test]
async fn advancing_the_shared_clock_turns_a_silent_peer_stale() {
    let clock = Arc::new(ManualClock::new());
    let node = node_builder("a1", &clock).build().await;
    node.initialize_services().await.unwrap();
    let admin = node
        .service_locator()
        .request_context_for_system_operations()
        .await;
    register_live_node(&node, &admin, "a1").await;
    register_live_node(&node, &admin, "peer").await;

    scan_stale_node_registrations("a1", &node.service_locator(), HEARTBEAT_INTERVAL_MS).await;
    assert_eq!(failures_of(&node, &admin, "peer").await, 0, "fresh peer");

    clock.advance(std::time::Duration::from_secs(STALE_BOUND_SECS as u64 + 1));
    node.send_heartbeat_with_capacity().await.unwrap();
    scan_stale_node_registrations("a1", &node.service_locator(), HEARTBEAT_INTERVAL_MS).await;

    assert_eq!(failures_of(&node, &admin, "peer").await, 1, "silent peer");
    assert_eq!(
        failures_of(&node, &admin, "a1").await,
        0,
        "scanning node heartbeated"
    );
}
