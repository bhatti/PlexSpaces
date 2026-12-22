// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
//! Virtual actors leave nothing behind: undeploying an application stops every live actor of
//! its namespace (supervised and virtual) and forgets its virtual registrations, and an idle
//! virtual actor is passivated once, not retried on every later pass.

use super::test_helpers::{app_request_with_tenant, deployer, register_noop_class};
use plexspaces_actor::{ActorId, RequestContext, RequestContextExt};
use plexspaces_common::ManualClock;
use plexspaces_journaling::{virtual_actor_facet_to_lifecycle_facet, VirtualActorFacet};
use plexspaces_node::{Node, NodeBuilder};
use plexspaces_proto::actor::v1::ActorSpawnSpec;
use plexspaces_proto::application::v1::{
    application_deploy_service_server::ApplicationDeployService,
    application_service_server::ApplicationService, ApplicationSpec, ApplicationType,
    DeployApplicationRequest, UndeployApplicationRequest,
};
use plexspaces_proto::common::v1::ActorIdentity;
use plexspaces_proto::supervision::v1::{
    ChildSpec, RestartPolicy, SupervisionStrategy, SupervisorSpec,
};
use plexspaces_proto::wasm::v1::WasmModule;
use plexspaces_services::application_service::ApplicationServiceImpl;
use prost_types::Duration as ProstDuration;
use std::sync::Arc;
use std::time::Duration;

/// The tenant [`app_request_with_tenant`] deploys under.
const TENANT: &str = "test-tenant";
const WORKER_CLASS: &str = "test_wasm_actor";
const SESSION_CLASS: &str = "session";

/// A WASM module that does nothing: the actors of these tests are registered Rust classes.
fn noop_wasm() -> Vec<u8> {
    wat::parse_str(
        r#"(module
            (memory (export "memory") 1)
            (func (export "init") (param i32 i32) (result i32) i32.const 0)
            (func (export "handle_message") (param i32 i32 i32 i32 i32 i32) (result i32)
                i32.const 0)
            (func (export "snapshot_state") (result i32 i32) i32.const 0 i32.const 0))"#,
    )
    .expect("the test module is valid WAT")
}

/// An application with one supervised worker.
fn deploy_request(app_id: &str) -> DeployApplicationRequest {
    let seconds = |seconds| Some(ProstDuration { seconds, nanos: 0 });
    let module_bytes = noop_wasm();
    DeployApplicationRequest {
        request_id: ulid::Ulid::new().to_string(),
        application_id: app_id.to_string(),
        version: "1.0.0".to_string(),
        wasm_module: Some(WasmModule {
            name: app_id.to_string(),
            version: "1.0.0".to_string(),
            version_number: 1,
            size_bytes: module_bytes.len() as u64,
            module_bytes,
            ..Default::default()
        }),
        config: Some(ApplicationSpec {
            name: app_id.to_string(),
            version: "1.0.0".to_string(),
            r#type: ApplicationType::ApplicationTypeActive.into(),
            supervisor: Some(SupervisorSpec {
                strategy: SupervisionStrategy::SupervisionStrategyOneForOne.into(),
                max_restarts: 3,
                max_restart_window: seconds(5),
                children: vec![ChildSpec {
                    actor_identity: Some(ActorIdentity {
                        name: "worker-1".to_string(),
                        actor_type: WORKER_CLASS.to_string(),
                    }),
                    role: "worker".to_string(),
                    restart: RestartPolicy::RestartPolicyPermanent.into(),
                    shutdown_timeout: seconds(5),
                    ..Default::default()
                }],
                ..Default::default()
            }),
            enabled: true,
            auto_start: true,
            shutdown_timeout: seconds(60),
            ..Default::default()
        }),
        initial_state: vec![],
    }
}

async fn node_with_clock(clock: &Arc<ManualClock>) -> Arc<Node> {
    let node = Arc::new(
        NodeBuilder::new("test-node")
            .with_listen_addr("127.0.0.1:0")
            .with_in_memory_backends()
            .with_auth_disabled()
            .with_clock(clock.clone())
            .build()
            .await,
    );
    node.application_manager()
        .set_node_context(node.clone() as Arc<dyn plexspaces_application::ApplicationNode>)
        .await;
    node
}

async fn application_service(node: &Node) -> ApplicationServiceImpl {
    ApplicationServiceImpl::new(
        node.service_locator().clone(),
        None,
        std::time::Duration::from_secs(60),
        Arc::new(plexspaces_actor::NoMetricScopes),
    )
    .with_application_manager(node.application_manager())
    .with_wasm_runtime(node.ensure_wasm_runtime().await.unwrap())
}

/// The scope an application runs in: its tenant and its own name as the namespace.
fn app_scope(app_id: &str) -> RequestContext {
    RequestContext::new_without_auth(TENANT.to_string(), app_id.to_string())
}

fn session_id(app_id: &str) -> ActorId {
    ActorId::new("sess-1", SESSION_CLASS, app_id, "test-node").expect("valid actor id")
}

/// Defines the `session` virtual type of `app_id` and registers one instance of it.
async fn register_session(node: &Node, app_id: &str, idle_timeout: &str) -> ActorId {
    let manager = node
        .service_locator()
        .virtual_actor_manager()
        .await
        .expect("virtual actor manager");
    let facet_config = serde_json::json!({
        "idle_timeout": idle_timeout,
        "activation_strategy": "lazy",
    });
    manager
        .register_virtual_actor_definition(plexspaces_test_utils::actors::virtual_actor_type_spec(
            SESSION_CLASS,
            app_id,
            TENANT,
            vec![plexspaces_test_utils::actors::proto_facet(
                "virtual_actor",
                &[
                    ("idle_timeout", idle_timeout),
                    ("activation_strategy", "lazy"),
                ],
            )],
        ))
        .await
        .expect("type registration");
    let actor_id = session_id(app_id);
    manager
        .register(
            &app_scope(app_id),
            actor_id.clone(),
            Arc::new(tokio::sync::RwLock::new(
                virtual_actor_facet_to_lifecycle_facet(
                    VirtualActorFacet::new(facet_config, 100).expect("facet config"),
                ),
            )),
            ActorSpawnSpec {
                identity: Some(ActorIdentity {
                    name: actor_id.name().to_string(),
                    actor_type: SESSION_CLASS.to_string(),
                }),
                tenant_id: TENANT.to_string(),
                namespace: app_id.to_string(),
                ..Default::default()
            },
        )
        .await
        .expect("instance registration");
    actor_id
}

async fn activate(node: &Node, app_id: &str, actor_id: &ActorId) {
    node.service_locator()
        .get_actor_factory()
        .await
        .expect("actor factory")
        .activate_virtual_actor(&app_scope(app_id), actor_id)
        .await
        .expect("activation");
}

/// The live actors of `app_id` in the node's actor registry.
async fn live_actors(node: &Node, app_id: &str) -> Vec<ActorId> {
    node.service_locator()
        .actor_registry()
        .await
        .expect("actor registry")
        .live_actor_entries()
        .await
        .into_iter()
        .filter(|(tenant, namespace, _)| tenant == TENANT && namespace == app_id)
        .map(|(_, _, actor_id)| actor_id)
        .collect()
}

/// The actors of `app_id` the registry counts against the tenant's cap, live or dormant.
async fn registered_actors(node: &Node, app_id: &str) -> Vec<ActorId> {
    node.service_locator()
        .actor_registry()
        .await
        .expect("actor registry")
        .registered_actor_entries()
        .await
        .into_iter()
        .filter(|(tenant, namespace, _)| tenant == TENANT && namespace == app_id)
        .map(|(_, _, actor_id)| actor_id)
        .collect()
}

async fn run_passivation_pass(node: &Node) -> Vec<ActorId> {
    let locator = node.service_locator();
    let manager = locator
        .virtual_actor_manager()
        .await
        .expect("virtual actor manager");
    let factory = locator.get_actor_factory().await.expect("actor factory");
    manager.run_passivation_pass(&factory).await
}

/// Undeploy stops the supervised workers and the live virtual actors of the application and
/// forgets its virtual registrations; redeploying the same application starts from scratch.
#[tokio::test]
async fn undeploy_leaves_no_live_or_registered_actor_of_the_application() {
    let app_id = "cleanup-app";
    let node = node_with_clock(&Arc::new(ManualClock::new())).await;
    register_noop_class(&node, app_id, WORKER_CLASS).await;
    register_noop_class(&node, app_id, SESSION_CLASS).await;
    let service = application_service(&node).await;
    deployer(&service)
        .deploy_application(app_request_with_tenant(deploy_request(app_id)))
        .await
        .expect("deploy");

    let actor_id = register_session(&node, app_id, "10m").await;
    activate(&node, app_id, &actor_id).await;
    let manager = node
        .service_locator()
        .virtual_actor_manager()
        .await
        .unwrap();
    assert!(manager.is_active(&app_scope(app_id), &actor_id).await);
    let live = live_actors(&node, app_id).await;
    assert!(
        live.contains(&actor_id),
        "the virtual actor is live: {live:?}"
    );
    assert!(
        live.len() >= 2,
        "the supervised worker is live too: {live:?}"
    );

    service
        .undeploy_application(app_request_with_tenant(UndeployApplicationRequest {
            request_id: ulid::Ulid::new().to_string(),
            application_id: app_id.to_string(),
            timeout: None,
        }))
        .await
        .expect("undeploy");

    assert!(
        live_actors(&node, app_id).await.is_empty(),
        "no live actor survives undeploy"
    );
    assert!(
        registered_actors(&node, app_id).await.is_empty(),
        "no registration keeps counting against the tenant's actor cap: {:?}",
        registered_actors(&node, app_id).await
    );
    assert!(!manager.is_active(&app_scope(app_id), &actor_id).await);
    assert!(!manager.is_virtual(&app_scope(app_id), &actor_id).await);
    assert!(manager
        .get_metadata(&app_scope(app_id), &actor_id)
        .await
        .is_none());

    // The same application deployed again does not find the old actor.
    deployer(&service)
        .deploy_application(app_request_with_tenant(deploy_request(app_id)))
        .await
        .expect("redeploy");
    assert!(
        !live_actors(&node, app_id).await.contains(&actor_id),
        "a redeploy must not resurrect an undeployed virtual actor"
    );
    assert!(!manager.is_virtual(&app_scope(app_id), &actor_id).await);
}

/// An idle virtual actor is passivated by exactly one pass: it stays addressable but not live,
/// no later pass tries to stop it again, and it can be activated and idle out once more.
#[tokio::test]
async fn an_idle_virtual_actor_is_passivated_once_and_not_retried() {
    let app_id = "idle-app";
    let clock = Arc::new(ManualClock::new());
    let node = node_with_clock(&clock).await;
    register_noop_class(&node, app_id, SESSION_CLASS).await;
    let actor_id = register_session(&node, app_id, "2s").await;
    let manager = node
        .service_locator()
        .virtual_actor_manager()
        .await
        .unwrap();

    activate(&node, app_id, &actor_id).await;
    clock.advance(Duration::from_millis(1999));
    assert!(
        run_passivation_pass(&node).await.is_empty(),
        "not idle long enough yet"
    );
    clock.advance(Duration::from_millis(1));
    assert_eq!(run_passivation_pass(&node).await, vec![actor_id.clone()]);

    assert!(!manager.is_active(&app_scope(app_id), &actor_id).await);
    assert!(
        manager.is_virtual(&app_scope(app_id), &actor_id).await,
        "still addressable"
    );
    assert!(!live_actors(&node, app_id).await.contains(&actor_id));
    clock.advance(Duration::from_secs(60));
    assert!(
        run_passivation_pass(&node).await.is_empty(),
        "a passivated actor is not stopped again by the passes that follow"
    );

    activate(&node, app_id, &actor_id).await;
    assert!(manager.is_active(&app_scope(app_id), &actor_id).await);
    clock.advance(Duration::from_secs(2));
    assert_eq!(run_passivation_pass(&node).await, vec![actor_id]);
}
