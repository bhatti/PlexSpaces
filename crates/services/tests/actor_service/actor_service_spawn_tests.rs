// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// Tests for ActorServiceImpl::spawn_actor - local-only design (TDD)

use plexspaces_actor::{
    actor_context::ActorService as CoreActorSpawnService, ActorId, ActorRegistry, RequestContext,
};
use plexspaces_common::RequestContextExt;
use plexspaces_proto::actor::v1::{ActorSpawnSpec, ActorVisibility};
use plexspaces_proto::common::v1::ActorIdentity;
use plexspaces_services::actor_service::ActorServiceImpl;
use std::collections::HashMap;
use std::sync::Arc;

fn spawn_spec_for_test(
    ctx: &RequestContext,
    logical_name: &str,
    actor_type: &str,
    config: Option<plexspaces_proto::v1::actor::ActorConfig>,
    labels: HashMap<String, String>,
) -> ActorSpawnSpec {
    ActorSpawnSpec {
        identity: Some(ActorIdentity {
            name: logical_name.to_string(),
            actor_type: actor_type.to_string(),
        }),
        role: String::new(),
        namespace: ctx.namespace().to_string(),
        tenant_id: ctx.tenant_id().to_string(),
        visibility: ActorVisibility::ActorVisibilityPublic as i32,
        behavior_kind: String::new(),
        args: HashMap::new(),
        facets: vec![],
        config,
        labels,
        ..Default::default()
    }
}

/// Actor that ignores its mail; these tests only observe how spawning names it.
#[derive(Debug, Clone)]
struct IdleActor;

#[async_trait::async_trait]
impl plexspaces_actor::Actor for IdleActor {
    async fn handle_message(
        &mut self,
        _ctx: &plexspaces_actor::ActorContext,
        _msg: plexspaces_actor::Message,
    ) -> Result<(), plexspaces_actor::BehaviorError> {
        Ok(())
    }

    fn behavior_type(&self) -> plexspaces_actor::BehaviorType {
        plexspaces_actor::BehaviorType::GenServer
    }
}

/// Registers an [`IdleActor`] behavior for each of `actor_types` in every scope the tests of this
/// file spawn in (the registry is keyed by tenant and namespace), so spawning them succeeds.
async fn register_idle_behaviors(
    service_locator: &plexspaces_services::ServiceLocatorImpl,
    actor_types: &[&str],
) {
    use plexspaces_actor::ServiceLocator;
    let registry = service_locator.get_behavior_registry().await.unwrap();
    for (tenant, namespace) in [
        ("test-tenant", "test-namespace"),
        ("tenant-a", "ns"),
        ("tenant-b", "ns"),
    ] {
        let scope = RequestContext::new_without_auth(tenant.to_string(), namespace.to_string());
        for actor_type in actor_types {
            registry
                .register(&scope, "test", actor_type.to_string(), |_scope, _| {
                    Box::pin(async { Ok(Box::new(IdleActor) as Box<dyn plexspaces_actor::Actor>) })
                })
                .await
                .unwrap();
        }
    }
}

// Helper to wrap ObjectRegistry for ActorRegistry
fn canonical_actor_id(name: &str, actor_type: &str, namespace: &str, node_id: &str) -> String {
    ActorId::new(name, actor_type, namespace, node_id)
        .expect("valid actor id")
        .to_string()
}

#[tokio::test]
async fn test_spawn_actor_always_uses_local_node_id() {
    // Test: spawn_actor should always use local node_id, ignoring any node_id in actor_id
    use plexspaces_node::create_default_service_locator;
    let _object_repo = Arc::new(
        plexspaces_actor::object_registry::SqliteObjectRegistryRepository::new(
            ":memory:",
            Arc::new(plexspaces_common::SystemClock),
        )
        .await
        .unwrap(),
    );
    let actor_registry = Arc::new(ActorRegistry::new(
        "local-node".to_string(),
        plexspaces_actor::in_memory_object_registry().await,
        Arc::new(plexspaces_actor::NoMetricScopes),
    ));

    // Create ServiceLocator and register services
    let service_locator = create_default_service_locator(Some("test-node".to_string()), None).await.expect("default service locator");
    service_locator
        .register_actor_registry(actor_registry.clone())
        .await;

    // Register ActorFactory (required for spawn_actor to work)
    use plexspaces_actor::actor_factory_impl::ActorFactoryImpl;
    use plexspaces_actor::{FacetManager, FacetManagerServiceWrapper, VirtualActorManager};
    let virtual_actor_manager = Arc::new(VirtualActorManager::new(
        actor_registry.clone(),
        Arc::new(plexspaces_common::ManualClock::new()),
    ));
    let facet_manager = Arc::new(FacetManagerServiceWrapper::new(Arc::new(
        FacetManager::new(),
    )));
    service_locator
        .register_virtual_actor_manager(virtual_actor_manager)
        .await;
    service_locator.register_facet_manager(facet_manager).await;
    let actor_factory = ActorFactoryImpl::new_arc(
        service_locator.clone() as Arc<dyn plexspaces_actor::ServiceLocator>,
        None,
    )
    .await;
    service_locator
        .register_actor_factory_impl(actor_factory.clone())
        .await;
    let factory_trait: Arc<dyn plexspaces_actor::ActorFactory> = actor_factory.clone();
    service_locator.register_actor_factory(factory_trait).await;

    register_idle_behaviors(&service_locator, &["test-type"]).await;

    let actor_service = ActorServiceImpl::new(service_locator, "local-node".to_string());

    // Test 1: actor_id without @node should use local node_id
    // Client input is treated as a logical actor name and normalized into a canonical
    // ActorId with the request namespace and local node id.
    let ctx =
        RequestContext::new_without_auth("test-tenant".to_string(), "test-namespace".to_string());
    let spec = spawn_spec_for_test(&ctx, "test-actor", "test-type", None, HashMap::new());
    let actor_ref = CoreActorSpawnService::spawn_actor(&actor_service, &ctx, &spec)
        .await
        .expect("a logical name spawns on the local node");
    assert!(
        actor_ref.id().contains(&canonical_actor_id(
            "test-actor",
            "test-type",
            "test-namespace",
            "local-node"
        )),
        "spawn should normalize a base actor id into a canonical actor id"
    );

    // Test 2: a name that embeds a node id (an `@`) is neither a bare name nor a canonical id,
    // so it is refused (`InvalidArgument`, kept as a `Status`) instead of being spawned on (or
    // re-routed to) the node it names.
    let spec = spawn_spec_for_test(
        &ctx,
        "test-actor@local-node",
        "test-type",
        None,
        HashMap::new(),
    );
    let err = CoreActorSpawnService::spawn_actor(&actor_service, &ctx, &spec)
        .await
        .expect_err("a name with an embedded node id must be refused");
    let status = err
        .downcast_ref::<tonic::Status>()
        .expect("the refusal stays a Status");
    assert_eq!(status.code(), tonic::Code::InvalidArgument, "{err}");

    // Test 3: canonical actor ids should remain canonical after normalization
    let canonical_actor_id =
        canonical_actor_id("explicit-id", "test-type", "test-namespace", "local-node");
    let spec = spawn_spec_for_test(&ctx, &canonical_actor_id, "test-type", None, HashMap::new());
    let actor_ref = CoreActorSpawnService::spawn_actor(&actor_service, &ctx, &spec)
        .await
        .expect("a canonical id spawns on the local node");
    assert_eq!(actor_ref.id(), &canonical_actor_id);
}

#[tokio::test]
async fn test_spawn_actor_rejects_remote_node_id() {
    // Test: spawn_actor should reject actor_id with remote node_id
    use plexspaces_node::create_default_service_locator;
    let _object_repo = Arc::new(
        plexspaces_actor::object_registry::SqliteObjectRegistryRepository::new(
            ":memory:",
            Arc::new(plexspaces_common::SystemClock),
        )
        .await
        .unwrap(),
    );
    let actor_registry = Arc::new(ActorRegistry::new(
        "local-node".to_string(),
        plexspaces_actor::in_memory_object_registry().await,
        Arc::new(plexspaces_actor::NoMetricScopes),
    ));

    // Create ServiceLocator and register services
    let service_locator = create_default_service_locator(Some("test-node".to_string()), None).await.expect("default service locator");
    service_locator
        .register_actor_registry(actor_registry.clone())
        .await;

    let actor_service = ActorServiceImpl::new(service_locator, "local-node".to_string());

    // Should reject remote node_id
    let ctx =
        RequestContext::new_without_auth("test-tenant".to_string(), "test-namespace".to_string());
    let spec = spawn_spec_for_test(
        &ctx,
        "test-actor//test-type::test-namespace@remote-node",
        "test-type",
        None,
        HashMap::new(),
    );
    let result = CoreActorSpawnService::spawn_actor(&actor_service, &ctx, &spec).await;
    let err_msg = result.unwrap_err().to_string();
    assert!(
        err_msg.contains("Cannot spawn actor on remote node"),
        "Should reject remote node"
    );
    assert!(
        err_msg.contains("remote-node"),
        "Should mention the remote node"
    );
    assert!(
        err_msg.contains("call that node's ActorService directly"),
        "Should suggest correct approach"
    );
}

#[tokio::test]
async fn test_spawn_actor_design_principle() {
    // Test: Verify design principle - ActorService always creates locally
    // This test documents the design: to spawn on remote node, call that node's ActorService
    use plexspaces_node::create_default_service_locator;
    let _object_repo = Arc::new(
        plexspaces_actor::object_registry::SqliteObjectRegistryRepository::new(
            ":memory:",
            Arc::new(plexspaces_common::SystemClock),
        )
        .await
        .unwrap(),
    );
    let actor_registry = Arc::new(ActorRegistry::new(
        "node1".to_string(),
        plexspaces_actor::in_memory_object_registry().await,
        Arc::new(plexspaces_actor::NoMetricScopes),
    ));

    // Create ServiceLocator and register services
    let service_locator = create_default_service_locator(Some("test-node".to_string()), None).await.expect("default service locator");
    service_locator
        .register_actor_registry(actor_registry.clone())
        .await;

    // Register ActorFactory (required for spawn_actor to work)
    use plexspaces_actor::actor_factory_impl::ActorFactoryImpl;
    use plexspaces_actor::{FacetManager, FacetManagerServiceWrapper, VirtualActorManager};
    let virtual_actor_manager = Arc::new(VirtualActorManager::new(
        actor_registry.clone(),
        Arc::new(plexspaces_common::ManualClock::new()),
    ));
    let facet_manager = Arc::new(FacetManagerServiceWrapper::new(Arc::new(
        FacetManager::new(),
    )));
    service_locator
        .register_virtual_actor_manager(virtual_actor_manager)
        .await;
    service_locator.register_facet_manager(facet_manager).await;
    let actor_factory = ActorFactoryImpl::new_arc(
        service_locator.clone() as Arc<dyn plexspaces_actor::ServiceLocator>,
        None,
    )
    .await;
    service_locator
        .register_actor_factory_impl(actor_factory.clone())
        .await;
    let factory_trait: Arc<dyn plexspaces_actor::ActorFactory> = actor_factory.clone();
    service_locator.register_actor_factory(factory_trait).await;

    register_idle_behaviors(&service_locator, &["type1"]).await;

    let actor_service = ActorServiceImpl::new(service_locator, "node1".to_string());

    // ActorService on node1 should only create actors on node1
    let ctx =
        RequestContext::new_without_auth("test-tenant".to_string(), "test-namespace".to_string());
    let spec = spawn_spec_for_test(&ctx, "actor1", "type1", None, HashMap::new());
    let actor_ref = CoreActorSpawnService::spawn_actor(&actor_service, &ctx, &spec)
        .await
        .expect("spawn on the local node");
    assert!(
        actor_ref.id().contains("@node1"),
        "Should use node1 as local node"
    );
}

#[tokio::test]
async fn test_spawn_actor_with_callback() {
    // Test: spawn_actor should work when callback is set
    use std::sync::Arc;

    let _object_repo = Arc::new(
        plexspaces_actor::object_registry::SqliteObjectRegistryRepository::new(
            ":memory:",
            Arc::new(plexspaces_common::SystemClock),
        )
        .await
        .unwrap(),
    );
    let actor_registry = Arc::new(ActorRegistry::new(
        "test-node".to_string(),
        plexspaces_actor::in_memory_object_registry().await,
        Arc::new(plexspaces_actor::NoMetricScopes),
    ));

    use plexspaces_node::create_default_service_locator;
    let service_locator = create_default_service_locator(Some("test-node".to_string()), None).await.expect("default service locator");
    service_locator
        .register_actor_registry(actor_registry.clone())
        .await;

    // Register ActorFactory (required for spawn_actor)
    use plexspaces_actor::actor_factory_impl::ActorFactoryImpl;
    let actor_factory = ActorFactoryImpl::new_arc(
        service_locator.clone() as Arc<dyn plexspaces_actor::ServiceLocator>,
        None,
    )
    .await;
    service_locator
        .register_actor_factory_impl(actor_factory.clone())
        .await;
    let factory_trait: Arc<dyn plexspaces_actor::ActorFactory> = actor_factory.clone();
    service_locator.register_actor_factory(factory_trait).await;

    // Without the class in the registry the factory is found but cannot build the actor.
    let actor_service = ActorServiceImpl::new(service_locator.clone(), "test-node".to_string());
    let ctx =
        RequestContext::new_without_auth("test-tenant".to_string(), "test-namespace".to_string());
    let spec = spawn_spec_for_test(&ctx, "test-actor", "test-type", None, HashMap::new());
    let err = CoreActorSpawnService::spawn_actor(&actor_service, &ctx, &spec)
        .await
        .expect_err("no behavior is registered for the actor type");
    assert!(
        err.to_string()
            .contains("Behavior class 'test-type' is not registered"),
        "the factory was reached, so the failure is the missing behavior: {err}"
    );

    // With the behavior registered the same spawn succeeds.
    register_idle_behaviors(&service_locator, &["test-type"]).await;
    let actor_ref = CoreActorSpawnService::spawn_actor(&actor_service, &ctx, &spec)
        .await
        .expect("spawn succeeds once the behavior is registered");
    assert!(actor_ref.id().contains("@test-node"));
}

/// A service on "test-node" that can spawn "test-type" actors, and the registry they appear in.
async fn spawnable_service() -> (Arc<ActorServiceImpl>, Arc<ActorRegistry>) {
    let (service_locator, actor_registry) = locator_with_factory().await;
    register_idle_behaviors(&service_locator, &["test-type"]).await;
    (
        Arc::new(ActorServiceImpl::new(
            service_locator,
            "test-node".to_string(),
        )),
        actor_registry,
    )
}

/// A locator on "test-node" with an actor registry and the actor factory, but no behaviors.
async fn locator_with_factory() -> (
    Arc<plexspaces_services::ServiceLocatorImpl>,
    Arc<ActorRegistry>,
) {
    use plexspaces_actor::actor_factory_impl::ActorFactoryImpl;
    use plexspaces_node::create_default_service_locator;

    let actor_registry = Arc::new(ActorRegistry::new(
        "test-node".to_string(),
        plexspaces_actor::in_memory_object_registry().await,
        Arc::new(plexspaces_actor::NoMetricScopes),
    ));
    let service_locator = create_default_service_locator(Some("test-node".to_string()), None).await.expect("default service locator");
    service_locator
        .register_actor_registry(actor_registry.clone())
        .await;
    let actor_factory = ActorFactoryImpl::new_arc(
        service_locator.clone() as Arc<dyn plexspaces_actor::ServiceLocator>,
        None,
    )
    .await;
    service_locator
        .register_actor_factory_impl(actor_factory.clone())
        .await;
    let factory_trait: Arc<dyn plexspaces_actor::ActorFactory> = actor_factory.clone();
    service_locator.register_actor_factory(factory_trait).await;
    (service_locator, actor_registry)
}

/// A `SpawnActorRequest` in namespace "ns" whose spec claims `spec_tenant`.
fn spawn_request_claiming_tenant(
    name: &str,
    spec_tenant: &str,
) -> plexspaces_proto::v1::actor::SpawnActorRequest {
    plexspaces_proto::v1::actor::SpawnActorRequest {
        request_id: ulid::Ulid::new().to_string(),
        spec: Some(ActorSpawnSpec {
            identity: Some(ActorIdentity {
                name: name.to_string(),
                actor_type: "test-type".to_string(),
            }),
            tenant_id: spec_tenant.to_string(),
            ..Default::default()
        }),
        namespace: "ns".to_string(),
        instances_count: 1,
    }
}

/// `message` authenticated as the caller of tenant `tenant`, in namespace "ns", with a token that
/// reaches every namespace (the stamp the gRPC auth layer would add).
fn as_tenant<T>(message: T, tenant: &str) -> tonic::Request<T> {
    let mut request = tonic::Request::new(message);
    request
        .metadata_mut()
        .insert("x-tenant-id", tenant.parse().unwrap());
    request
        .metadata_mut()
        .insert("x-namespace", "ns".parse().unwrap());
    request
        .metadata_mut()
        .insert("x-allowed-namespaces", "*".parse().unwrap());
    request
        .extensions_mut()
        .insert(plexspaces_actor::AuthLayerApplied::new(true));
    request
}

/// Whether `name` is registered as a live actor of tenant `tenant`.
async fn exists_under(registry: &ActorRegistry, tenant: &str, name: &str) -> bool {
    let ctx = RequestContext::new_without_auth(tenant.to_string(), "ns".to_string());
    let id = ActorId::new(name, "test-type", "ns", "test-node").expect("valid actor id");
    registry.lookup_actor(&ctx, &id).await.is_some()
}

#[tokio::test]
async fn spawn_actor_rpc_refuses_a_spec_naming_another_tenant() {
    use plexspaces_proto::v1::actor::actor_service_server::ActorService as ActorServiceTrait;

    let (service, registry) = spawnable_service().await;
    let wrapper = plexspaces_services::actor_service::ActorServiceWrapper::new(service);

    let status = wrapper
        .spawn_actor(as_tenant(
            spawn_request_claiming_tenant("rpc-actor", "tenant-b"),
            "tenant-a",
        ))
        .await
        .expect_err("a spec for another tenant is refused");

    assert_eq!(status.code(), tonic::Code::PermissionDenied, "{status}");
    assert!(
        status.message().contains("Tenant isolation violation"),
        "{status}"
    );
    assert!(!exists_under(&registry, "tenant-a", "rpc-actor").await);
    assert!(!exists_under(&registry, "tenant-b", "rpc-actor").await);
}

#[tokio::test]
async fn spawn_from_spec_refuses_a_spec_naming_another_tenant() {
    let (service, registry) = spawnable_service().await;
    let ctx = RequestContext::new_without_auth("tenant-a".to_string(), "ns".to_string());
    let mut spec = spawn_spec_for_test(&ctx, "direct-actor", "test-type", None, HashMap::new());
    spec.tenant_id = "tenant-b".to_string();

    let error = service
        .spawn_actor_local_from_spec(&ctx, &spec)
        .await
        .err()
        .expect("a spec for another tenant is refused");

    assert!(
        error.to_string().contains("Tenant isolation violation"),
        "{error}"
    );
    assert!(!exists_under(&registry, "tenant-a", "direct-actor").await);
    assert!(!exists_under(&registry, "tenant-b", "direct-actor").await);
}

/// A spec the caller may not spawn is refused before its behavior is created, so a
/// cross-tenant spec never instantiates a behavior (possibly a WASM module). The same spec
/// naming the caller's own tenant creates exactly one.
#[tokio::test]
async fn a_refused_spec_never_calls_the_behavior_factory() {
    use plexspaces_actor::ServiceLocator;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let (service_locator, _registry) = locator_with_factory().await;
    let created = Arc::new(AtomicUsize::new(0));
    let behaviors = service_locator.get_behavior_registry().await.unwrap();
    let counter = created.clone();
    let ctx = RequestContext::new_without_auth("tenant-a".to_string(), "ns".to_string());
    behaviors
        .register(&ctx, "test", "test-type".to_string(), move |_scope, _| {
            counter.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok(Box::new(IdleActor) as Box<dyn plexspaces_actor::Actor>) })
        })
        .await
        .unwrap();
    let service = ActorServiceImpl::new(service_locator, "test-node".to_string());

    let mut foreign = spawn_spec_for_test(&ctx, "foreign-actor", "test-type", None, HashMap::new());
    foreign.tenant_id = "tenant-b".to_string();
    let error = service
        .spawn_actor_local_from_spec(&ctx, &foreign)
        .await
        .err()
        .expect("a spec for another tenant is refused");
    assert!(
        error.to_string().contains("Tenant isolation violation"),
        "{error}"
    );
    assert_eq!(
        created.load(Ordering::SeqCst),
        0,
        "the behavior factory was called"
    );

    let mut own = spawn_spec_for_test(&ctx, "own-actor", "test-type", None, HashMap::new());
    own.tenant_id = "tenant-a".to_string();
    service
        .spawn_actor_local_from_spec(&ctx, &own)
        .await
        .expect("a spec for the caller's own tenant is spawned");
    assert_eq!(created.load(Ordering::SeqCst), 1);
}

/// SpawnActors refuses a spec naming another tenant, as SpawnActor does: that request fails
/// (the batch call itself succeeds) and nothing is spawned in either tenant.
#[tokio::test]
async fn spawn_actors_refuses_a_spec_naming_another_tenant() {
    use plexspaces_proto::v1::actor::actor_service_server::ActorService as ActorServiceTrait;

    let (service, registry) = spawnable_service().await;
    let wrapper = plexspaces_services::actor_service::ActorServiceWrapper::new(service);
    let request = plexspaces_proto::v1::actor::SpawnActorsRequest {
        request_id: ulid::Ulid::new().to_string(),
        requests: vec![spawn_request_claiming_tenant("batch-actor", "tenant-b")],
    };

    let response = wrapper
        .spawn_actors(as_tenant(request, "tenant-a"))
        .await
        .expect("the batch call itself succeeds")
        .into_inner();

    assert!(!response.results[0].success);
    assert!(
        response.results[0]
            .error
            .contains("Tenant isolation violation"),
        "{}",
        response.results[0].error
    );
    assert!(!exists_under(&registry, "tenant-a", "batch-actor").await);
    assert!(!exists_under(&registry, "tenant-b", "batch-actor").await);
}

// Note: Integration test with real Node requires plexspaces-node dependency
// This test is commented out to avoid circular dependency in test-only code
// The callback mechanism is tested in test_spawn_actor_with_callback above
// Full integration testing should be done in node crate tests
