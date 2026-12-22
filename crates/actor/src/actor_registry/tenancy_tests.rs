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

//! Tenant isolation of the registry: dispatch to virtual actors, teardown, and routing.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use plexspaces_proto::common::v1::Message;
use plexspaces_proto::v1::actor::ActorConfig;
use plexspaces_test_utils::actors::{proto_facet, virtual_actor_type_spec};

use super::{ActorRegistrationParams, ActorRegistry, ActorRegistryError};
use crate::{
    ActorFactory, ActorId, MessageSender, RequestContext, RequestContextExt, VirtualActorManager,
};

type BoxError = Box<dyn std::error::Error + Send + Sync>;

pub(super) const NS: &str = "default";

pub(super) fn ctx(tenant: &str) -> RequestContext {
    RequestContext::new_without_auth(tenant.to_string(), NS.to_string())
}

pub(super) fn counter_id() -> ActorId {
    ActorId::new("c1", "counter", NS, "test-node").unwrap()
}

/// Sender that records the messages it receives and answers asks through the registry.
pub(super) struct RecordingSender {
    tenant: String,
    pub(super) received: Mutex<Vec<String>>,
    registry: Arc<ActorRegistry>,
}

#[async_trait]
impl MessageSender for RecordingSender {
    async fn tell(&self, ctx: &RequestContext, message: Message) -> Result<(), BoxError> {
        self.received.lock().unwrap().push(message.id.clone());
        // An ask carries the correlation id of its temporary sender; reply through the registry.
        if !message.correlation_id.is_empty() {
            let reply_to = ActorId::from_canonical(&message.sender_id)?;
            let reply = Message {
                correlation_id: message.correlation_id,
                ..Default::default()
            };
            self.registry.tell(ctx, &reply_to, reply).await?;
        }
        Ok(())
    }

    fn tenant_id(&self) -> Option<&str> {
        Some(&self.tenant)
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// Factory whose activation registers a [`RecordingSender`] for the activating tenant.
pub(super) struct FakeFactory {
    registry: Arc<ActorRegistry>,
    pub(super) activations: Mutex<Vec<(String, ActorId)>>,
    pub(super) pending_delivered: AtomicUsize,
    /// Makes activations fail.
    fail: AtomicBool,
    /// Makes activations start and then never finish, after signalling `entered`.
    hang: AtomicBool,
    /// Makes activations pause after signalling `entered` until `release` is notified, so
    /// concurrent callers meet the running activation instead of racing past it.
    hold: AtomicBool,
    release: tokio::sync::Notify,
    entered: tokio::sync::Notify,
}

#[async_trait]
impl ActorFactory for FakeFactory {
    async fn activate_virtual_actor(
        &self,
        ctx: &RequestContext,
        actor_id: &ActorId,
    ) -> Result<(), plexspaces_service_traits::ActorFactoryError> {
        self.activations
            .lock()
            .unwrap()
            .push((ctx.tenant_id().to_string(), actor_id.clone()));
        if self.fail.load(Ordering::SeqCst) {
            return Err("activation failed".into());
        }
        if self.hang.load(Ordering::SeqCst) {
            self.entered.notify_one();
            std::future::pending::<()>().await;
        }
        if self.hold.load(Ordering::SeqCst) {
            self.entered.notify_one();
            self.release.notified().await;
        }
        let sender = Arc::new(RecordingSender {
            tenant: ctx.tenant_id().to_string(),
            received: Mutex::new(Vec::new()),
            registry: Arc::clone(&self.registry),
        });
        self.registry
            .register_actor(ctx, params(actor_id, sender.clone()))
            .await
            .unwrap();
        // Deliver what was queued while the activation ran, as the real factory does.
        let manager = self.registry.virtual_manager().unwrap();
        for (message, pending_ctx) in manager.take_pending_messages(ctx, actor_id) {
            sender
                .tell(&pending_ctx, message)
                .await
                .map_err(|e| plexspaces_service_traits::ActorFactoryError::Other(e.to_string()))?;
            self.pending_delivered.fetch_add(1, Ordering::SeqCst);
        }
        Ok(())
    }

    async fn spawn_actor(
        &self,
        _ctx: &RequestContext,
        _spec: &plexspaces_proto::actor::v1::ActorSpawnSpec,
        _facets: Vec<Box<dyn plexspaces_facet::Facet>>,
    ) -> Result<Arc<dyn MessageSender>, plexspaces_service_traits::ActorFactoryError> {
        Err("spawn is not used by these tests".into())
    }

    async fn stop_actor(
        &self,
        _ctx: &RequestContext,
        _actor_id: &ActorId,
    ) -> Result<(), plexspaces_service_traits::ActorFactoryError> {
        Ok(())
    }
}

fn params(actor_id: &ActorId, sender: Arc<RecordingSender>) -> ActorRegistrationParams {
    ActorRegistrationParams {
        actor_id: actor_id.clone(),
        sender,
        actor_type: actor_id.actor_type().to_string(),
        config: None,
        instance: None,
        behavior_kind: None,
    }
}

pub(super) struct Fixture {
    pub(super) registry: Arc<ActorRegistry>,
    pub(super) manager: Arc<VirtualActorManager>,
    pub(super) factory: Arc<FakeFactory>,
}

pub(super) async fn fixture() -> Fixture {
    let registry = Arc::new(ActorRegistry::new(
        "test-node".to_string(),
        crate::in_memory_object_registry().await,
        Arc::new(crate::NoMetricScopes),
    ));
    let manager = Arc::new(VirtualActorManager::new(
        Arc::clone(&registry),
        Arc::new(plexspaces_common::ManualClock::new()),
    ));
    let factory = Arc::new(FakeFactory {
        registry: Arc::clone(&registry),
        activations: Mutex::new(Vec::new()),
        pending_delivered: AtomicUsize::new(0),
        fail: AtomicBool::new(false),
        hang: AtomicBool::new(false),
        hold: AtomicBool::new(false),
        release: tokio::sync::Notify::new(),
        entered: tokio::sync::Notify::new(),
    });
    registry
        .set_virtual_actor_manager(Arc::clone(&manager))
        .await;
    registry
        .set_actor_factory(Arc::clone(&factory) as Arc<dyn ActorFactory>)
        .await;
    Fixture {
        registry,
        manager,
        factory,
    }
}

pub(super) async fn register_counter_type(
    manager: &VirtualActorManager,
    tenant: &str,
    initial: &str,
) {
    let mut spec = virtual_actor_type_spec(
        "counter",
        NS,
        tenant,
        vec![proto_facet(
            "virtual_actor",
            &[("activation_strategy", "lazy")],
        )],
    );
    spec.args.insert("initial".to_string(), initial.to_string());
    manager
        .register_virtual_actor_definition(spec)
        .await
        .unwrap();
}

pub(super) fn message(id: &str) -> Message {
    Message {
        id: id.to_string(),
        message_type: "cast".to_string(),
        ..Default::default()
    }
}

#[tokio::test]
async fn another_tenant_cannot_send_to_a_type_registered_virtual_actor() {
    let f = fixture().await;
    register_counter_type(&f.manager, "tenant-a", "1").await;

    let error = f
        .registry
        .tell(&ctx("tenant-b"), &counter_id(), message("m1"))
        .await
        .unwrap_err();

    assert!(
        matches!(error, ActorRegistryError::ActorNotFound(_)),
        "{error}"
    );
    assert!(
        f.factory.activations.lock().unwrap().is_empty(),
        "tenant B must not trigger an activation from tenant A's registration"
    );
    assert!(f
        .manager
        .get_metadata(&ctx("tenant-b"), &counter_id())
        .await
        .is_none());
}

#[tokio::test]
async fn the_owner_tenant_activates_its_own_type_registered_virtual_actor() {
    let f = fixture().await;
    register_counter_type(&f.manager, "tenant-a", "1").await;

    f.registry
        .tell(&ctx("tenant-a"), &counter_id(), message("m1"))
        .await
        .unwrap();

    let activations = f.factory.activations.lock().unwrap().clone();
    assert_eq!(activations.len(), 1);
    assert_eq!(activations[0].0, "tenant-a");
    assert_eq!(f.factory.pending_delivered.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn the_same_type_name_in_two_tenants_keeps_two_independent_specs() {
    let f = fixture().await;
    register_counter_type(&f.manager, "tenant-a", "1").await;
    register_counter_type(&f.manager, "tenant-b", "2").await;

    let a = f
        .manager
        .get_virtual_actor_type(&ctx("tenant-a"), NS, "counter")
        .await
        .unwrap();
    let b = f
        .manager
        .get_virtual_actor_type(&ctx("tenant-b"), NS, "counter")
        .await
        .unwrap();
    assert_eq!(a.spec.args["initial"], "1");
    assert_eq!(b.spec.args["initial"], "2");
    assert_eq!(a.tenant_id(), "tenant-a");
    assert_eq!(b.tenant_id(), "tenant-b");

    // Each tenant activates its own actor under the same id.
    f.registry
        .tell(&ctx("tenant-a"), &counter_id(), message("ma"))
        .await
        .unwrap();
    f.registry
        .tell(&ctx("tenant-b"), &counter_id(), message("mb"))
        .await
        .unwrap();

    let tenants: Vec<String> = f
        .factory
        .activations
        .lock()
        .unwrap()
        .iter()
        .map(|(tenant, _)| tenant.clone())
        .collect();
    assert_eq!(
        tenants,
        vec!["tenant-a".to_string(), "tenant-b".to_string()]
    );
    let sender_a = f
        .registry
        .lookup_actor(&ctx("tenant-a"), &counter_id())
        .await
        .unwrap();
    let sender_b = f
        .registry
        .lookup_actor(&ctx("tenant-b"), &counter_id())
        .await
        .unwrap();
    assert_eq!(sender_a.tenant_id(), Some("tenant-a"));
    assert_eq!(sender_b.tenant_id(), Some("tenant-b"));
    assert_eq!(f.registry.live_actor_count().await, 2);
}

#[tokio::test]
async fn unregistering_a_namespace_leaves_other_tenants_registrations() {
    let f = fixture().await;
    register_counter_type(&f.manager, "tenant-a", "1").await;
    register_counter_type(&f.manager, "tenant-b", "2").await;

    let cleanup = f.manager.unregister_namespace("tenant-a", NS).await;

    assert_eq!(cleanup.actor_types, vec!["counter".to_string()]);
    assert!(!f.manager.is_virtual(&ctx("tenant-a"), &counter_id()).await);
    assert!(f.manager.is_virtual(&ctx("tenant-b"), &counter_id()).await);
}

/// An actor activated on demand from a type-level definition has an inventory slot but no
/// instance metadata; the undeploy of its namespace must still free the slot, and only for the
/// tenant that undeploys.
#[tokio::test]
async fn unregistering_a_namespace_frees_inventory_slots_of_that_tenant_only() {
    let f = fixture().await;
    for tenant in ["tenant-a", "tenant-b"] {
        f.registry
            .register_virtual_actor_index(&ctx(tenant), counter_id(), "counter".to_string())
            .await
            .unwrap();
    }

    f.manager.unregister_namespace("tenant-a", NS).await;

    let remaining: Vec<String> = f
        .registry
        .registered_actor_entries()
        .await
        .into_iter()
        .map(|(tenant, _, _)| tenant)
        .collect();
    assert_eq!(remaining, vec!["tenant-b".to_string()]);
}

/// Registers `counter_id()` for `tenant` with a config, type index entry, parent and facets.
async fn populate(f: &Fixture, tenant: &str) -> Arc<RecordingSender> {
    let scope = ctx(tenant);
    let id = counter_id();
    let sender = Arc::new(RecordingSender {
        tenant: tenant.to_string(),
        received: Mutex::new(Vec::new()),
        registry: Arc::clone(&f.registry),
    });
    let mut registration = params(&id, sender.clone());
    registration.config = Some(ActorConfig {
        mailbox: Some(plexspaces_proto::mailbox::v1::MailboxConfig { capacity: 7, ..Default::default() }),
        ..Default::default()
    });
    f.registry
        .register_actor(&scope, registration)
        .await
        .unwrap();

    let parent = ActorId::new("sup", "supervisor", NS, "test-node").unwrap();
    f.registry.register_parent_child(&scope, &parent, &id).await;
    f.registry
        .facet_manager()
        .store_facets(
            tenant,
            NS,
            id.to_string(),
            Arc::new(tokio::sync::RwLock::new(
                plexspaces_facet::FacetContainer::new(),
            )),
        )
        .await;
    sender
}

#[tokio::test]
async fn stopping_one_tenants_actor_leaves_the_same_id_of_another_tenant_intact() {
    let f = fixture().await;
    populate(&f, "tenant-a").await;
    populate(&f, "tenant-b").await;
    let id = counter_id();
    let parent = ActorId::new("sup", "supervisor", NS, "test-node").unwrap();

    f.registry
        .unregister_with_cleanup(&ctx("tenant-a"), &id)
        .await
        .unwrap();

    // Tenant A is gone everywhere.
    let a = ctx("tenant-a");
    assert!(f.registry.lookup_actor(&a, &id).await.is_none());
    assert!(!f.registry.is_actor_registered(&a, &id).await);
    assert!(f
        .registry
        .discover_actors_by_type(&a, "counter")
        .await
        .is_empty());
    assert!(f.registry.actor_config(&a, &id).await.is_none());
    assert!(f.registry.get_children(&a, &parent).await.is_empty());
    assert!(f.registry.get_parent(&a, &id).await.is_none());
    assert!(f
        .registry
        .facet_manager()
        .get_facets("tenant-a", NS, id.to_string())
        .await
        .is_none());

    // Tenant B keeps its sender, inventory, index, config, hierarchy and facets.
    let b = ctx("tenant-b");
    assert!(f.registry.lookup_actor(&b, &id).await.is_some());
    assert!(f.registry.is_actor_registered(&b, &id).await);
    assert_eq!(
        f.registry.discover_actors_by_type(&b, "counter").await,
        vec![id.clone()]
    );
    assert_eq!(
        f.registry
            .actor_config(&b, &id)
            .await
            .unwrap()
            .mailbox
            .unwrap()
            .capacity,
        7
    );
    assert_eq!(f.registry.get_children(&b, &parent).await, vec![id.clone()]);
    assert_eq!(f.registry.get_parent(&b, &id).await, Some(parent));
    assert!(f
        .registry
        .facet_manager()
        .get_facets("tenant-b", NS, id.to_string())
        .await
        .is_some());
    assert_eq!(f.registry.live_actor_count().await, 1);
}

#[tokio::test]
async fn unregistering_twice_removes_the_actor_only_once() {
    let f = fixture().await;
    populate(&f, "tenant-a").await;
    let a = ctx("tenant-a");

    f.registry
        .unregister_with_cleanup(&a, &counter_id())
        .await
        .unwrap();
    f.registry
        .unregister_with_cleanup(&a, &counter_id())
        .await
        .unwrap();

    assert_eq!(f.registry.live_actor_count().await, 0);
    assert!(f.registry.registered_actor_entries().await.is_empty());
}

#[tokio::test]
async fn ask_to_an_aliased_local_actor_with_a_foreign_node_id_is_delivered_locally() {
    // `tell` and `ask` share one routing rule: an actor with a local sender is local even if
    // its id names another node.
    let f = fixture().await;
    let aliased = ActorId::new("c1", "counter", NS, "other-node").unwrap();
    let sender = Arc::new(RecordingSender {
        tenant: "tenant-a".to_string(),
        received: Mutex::new(Vec::new()),
        registry: Arc::clone(&f.registry),
    });
    f.registry
        .register_actor(&ctx("tenant-a"), params(&aliased, sender.clone()))
        .await
        .unwrap();

    f.registry
        .ask(
            &ctx("tenant-a"),
            &aliased,
            message("q1"),
            Duration::from_secs(5),
        )
        .await
        .unwrap();

    assert_eq!(
        sender.received.lock().unwrap().as_slice(),
        ["q1".to_string()]
    );
}

/// The live-actor gauges move only when a live sender is registered or removed: a concurrent
/// double unregister of one actor must not decrement twice, and the other tenant's actor with
/// the same id keeps counting.
#[test]
fn concurrent_unregisters_decrement_the_active_gauges_once() {
    use metrics_util::debugging::{DebugValue, DebuggingRecorder};

    let recorder = DebuggingRecorder::new();
    let snapshotter = recorder.snapshotter();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .expect("runtime");
    metrics::with_local_recorder(&recorder, || {
        runtime.block_on(async {
            let f = fixture().await;
            populate(&f, "tenant-a").await;
            populate(&f, "tenant-b").await;
            let a = ctx("tenant-a");
            let id = counter_id();
            let (first, second) = tokio::join!(
                f.registry.unregister_with_cleanup(&a, &id),
                f.registry.unregister_with_cleanup(&a, &id)
            );
            first.unwrap();
            second.unwrap();
        });
    });

    let gauges: std::collections::HashMap<String, f64> = snapshotter
        .snapshot()
        .into_vec()
        .into_iter()
        .filter_map(|(key, _, _, value)| match value {
            DebugValue::Gauge(v) => Some((key.key().name().to_string(), v.into_inner())),
            _ => None,
        })
        .collect();
    assert_eq!(gauges["plexspaces_actor_active"], 1.0);
}

/// Many concurrent first messages activate the actor once and none is lost or left waiting.
#[tokio::test]
async fn concurrent_first_messages_activate_once_and_all_arrive() {
    const CALLERS: usize = 16;
    let f = fixture().await;
    register_counter_type(&f.manager, "tenant-a", "1").await;
    f.factory.hold.store(true, Ordering::SeqCst);

    let mut callers = Vec::new();
    for n in 0..CALLERS {
        let registry = Arc::clone(&f.registry);
        callers.push(tokio::spawn(async move {
            registry
                .tell(&ctx("tenant-a"), &counter_id(), message(&format!("m{n}")))
                .await
        }));
    }
    // While the one activation is held, a further caller finds it in flight.
    f.factory.entered.notified().await;
    assert!(
        matches!(
            f.manager
                .try_acquire_activation(&ctx("tenant-a"), &counter_id()),
            crate::virtual_actor_manager::ActivationAttempt::InFlight(_)
        ),
        "a caller arriving during the activation must wait for it"
    );
    f.factory.release.notify_one();
    for caller in callers {
        caller.await.unwrap().expect("every caller is delivered");
    }

    assert_eq!(f.factory.activations.lock().unwrap().len(), 1);
    let sender = f
        .registry
        .lookup_actor(&ctx("tenant-a"), &counter_id())
        .await
        .unwrap();
    let recording = sender.as_any().downcast_ref::<RecordingSender>().unwrap();
    assert_eq!(recording.received.lock().unwrap().len(), CALLERS);
}

/// Registry series are labelled by tenant and namespace plus closed enums; actor ids, parent
/// ids and monitored ids never appear as labels.
#[test]
fn registry_series_carry_exactly_tenant_namespace_and_closed_labels() {
    use crate::test_metrics::{keys, series_label_keys_async};

    let series = series_label_keys_async(async {
        let f = fixture().await;
        populate(&f, "tenant-a").await;
        let a = ctx("tenant-a");
        let id = counter_id();
        f.registry.tell(&a, &id, message("m1")).await.unwrap();
        f.registry
            .ask(&a, &id, message("m2"), Duration::from_secs(5))
            .await
            .unwrap();
        let missing = ActorId::new("missing", "counter", NS, "test-node").unwrap();
        f.registry
            .ask(&a, &missing, message("m3"), Duration::from_secs(1))
            .await
            .unwrap_err();
        f.registry.unregister_with_cleanup(&a, &id).await.unwrap();
    });

    let scope = keys(&["tenant_id", "namespace"]);
    let expected = [
        ("plexspaces_actor_spawn_total", scope.clone()),
        ("plexspaces_actor_active", scope.clone()),
        (
            "plexspaces_actor_parent_child_registered_total",
            scope.clone(),
        ),
        (
            "plexspaces_actor_registry_tell_total",
            keys(&["tenant_id", "namespace", "outcome"]),
        ),
        (
            "plexspaces_actor_ask_errors_total",
            keys(&["tenant_id", "namespace", "reason"]),
        ),
        (
            "plexspaces_actor_tell_reliable_total",
            keys(&["tenant_id", "namespace", "outcome"]),
        ),
        // Handles of a scope are resolved together on its first message.
        ("plexspaces_actor_messages_routed_total", scope.clone()),
        (
            "plexspaces_actor_deferred_to_successor_total",
            scope.clone(),
        ),
        (
            "plexspaces_actor_message_routing_duration_seconds",
            scope.clone(),
        ),
        (
            "plexspaces_actor_ref_ask_total",
            keys(&["tenant_id", "namespace", "outcome"]),
        ),
    ];
    assert_eq!(
        series.keys().map(String::as_str).collect::<Vec<_>>(),
        expected
            .iter()
            .map(|(name, _)| *name)
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>(),
    );
    for (name, key_set) in expected {
        assert_eq!(series[name], [key_set], "{name}");
    }
}

fn watcher_id() -> ActorId {
    ActorId::new("watcher", "supervisor", NS, "test-node").unwrap()
}

async fn register_watcher(f: &Fixture, tenant: &str) -> Arc<RecordingSender> {
    let sender = Arc::new(RecordingSender {
        tenant: tenant.to_string(),
        received: Mutex::new(Vec::new()),
        registry: Arc::clone(&f.registry),
    });
    f.registry
        .register_actor(&ctx(tenant), params(&watcher_id(), sender.clone()))
        .await
        .unwrap();
    sender
}

/// Two tenants run actors with identical ids. The death of tenant A's actor must notify only
/// tenant A's monitors and links, and must not remove tenant B's monitor and link state.
#[tokio::test]
async fn monitors_and_links_are_scoped_to_the_tenant_of_the_dying_actor() {
    let f = fixture().await;
    let target = counter_id();
    let (watcher_a, watcher_b) = {
        populate(&f, "tenant-a").await;
        populate(&f, "tenant-b").await;
        (
            register_watcher(&f, "tenant-a").await,
            register_watcher(&f, "tenant-b").await,
        )
    };
    for tenant in ["tenant-a", "tenant-b"] {
        let scope = ctx(tenant);
        f.registry
            .monitor(&scope, &target, &watcher_id())
            .await
            .unwrap();
        f.registry
            .link(&scope, &target, &watcher_id())
            .await
            .unwrap();
    }
    watcher_a.received.lock().unwrap().clear();
    watcher_b.received.lock().unwrap().clear();

    f.registry
        .handle_actor_termination(
            &ctx("tenant-a"),
            &target,
            crate::ExitReason::Error("boom".to_string()),
        )
        .await;

    // DOWN and EXIT both reach the watcher of the dying actor's tenant.
    assert_eq!(watcher_a.received.lock().unwrap().len(), 2);
    assert!(watcher_b.received.lock().unwrap().is_empty());
    // The other tenant keeps its monitor and link.
    assert_eq!(
        f.registry
            .actor_monitor()
            .get_monitors(&ctx("tenant-b"), &target)
            .await
            .len(),
        1
    );
    assert_eq!(
        f.registry.get_links(&ctx("tenant-b"), &target).await,
        vec![watcher_id()]
    );
    assert!(f
        .registry
        .actor_monitor()
        .get_monitors(&ctx("tenant-a"), &target)
        .await
        .is_empty());
    assert!(f
        .registry
        .get_links(&ctx("tenant-a"), &target)
        .await
        .is_empty());
}

#[tokio::test]
async fn a_failed_activation_withdraws_the_message_and_the_next_send_activates_again() {
    let f = fixture().await;
    register_counter_type(&f.manager, "tenant-a", "1").await;
    f.factory.fail.store(true, Ordering::SeqCst);

    let error = f
        .registry
        .tell(&ctx("tenant-a"), &counter_id(), message("lost"))
        .await
        .unwrap_err();

    assert!(
        matches!(error, ActorRegistryError::SendFailed(_)),
        "{error}"
    );
    assert!(
        f.manager
            .take_pending_messages(&ctx("tenant-a"), &counter_id())
            .is_empty(),
        "the caller got the error, so its message must not be delivered later"
    );

    f.factory.fail.store(false, Ordering::SeqCst);
    f.registry
        .tell(&ctx("tenant-a"), &counter_id(), message("delivered"))
        .await
        .unwrap();
    assert_eq!(
        f.factory.activations.lock().unwrap().len(),
        2,
        "retried, not wedged"
    );
    assert_eq!(
        f.factory.pending_delivered.load(Ordering::SeqCst),
        1,
        "only the second message reached the actor"
    );
}

#[tokio::test]
async fn a_cancelled_activation_leaves_no_message_and_releases_the_activation() {
    let f = fixture().await;
    register_counter_type(&f.manager, "tenant-a", "1").await;
    f.factory.hang.store(true, Ordering::SeqCst);
    let registry = Arc::clone(&f.registry);
    let caller = tokio::spawn(async move {
        registry
            .tell(&ctx("tenant-a"), &counter_id(), message("cancelled"))
            .await
    });
    f.factory.entered.notified().await;

    caller.abort();
    assert!(caller.await.unwrap_err().is_cancelled());

    assert!(f
        .manager
        .take_pending_messages(&ctx("tenant-a"), &counter_id())
        .is_empty());
    f.factory.hang.store(false, Ordering::SeqCst);
    f.registry
        .tell(&ctx("tenant-a"), &counter_id(), message("next"))
        .await
        .expect("the guard was released by the cancelled caller");
    assert_eq!(f.factory.pending_delivered.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_full_activation_queue_is_an_error_for_the_caller() {
    use crate::virtual_actor_manager::MAX_PENDING_MESSAGES_PER_INSTANCE;
    let f = fixture().await;
    register_counter_type(&f.manager, "tenant-a", "1").await;
    let backlog: Vec<_> = (0..MAX_PENDING_MESSAGES_PER_INSTANCE)
        .map(|n| {
            f.manager
                .queue_message(
                    &ctx("tenant-a"),
                    &counter_id(),
                    message(&format!("backlog-{n}")),
                )
                .unwrap()
        })
        .collect();

    let error = f
        .registry
        .tell(&ctx("tenant-a"), &counter_id(), message("one-too-many"))
        .await
        .unwrap_err();

    assert!(
        matches!(&error, ActorRegistryError::SendFailed(m) if m.contains("already queued")),
        "{error}"
    );
    assert!(
        f.factory.activations.lock().unwrap().is_empty(),
        "no activation for a full queue"
    );
    drop(backlog);
}
