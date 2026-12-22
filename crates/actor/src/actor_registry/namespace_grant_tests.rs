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

//! Sender-side namespace grant of the registry: deployed (guest) code reaches its own namespace
//! and the declared extras, and nothing else, decided before any local or remote hop.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use plexspaces_proto::common::v1::Message;
use tokio::sync::mpsc::UnboundedReceiver;

use super::{ActorRegistrationParams, ActorRegistry, ActorRegistryError};
use crate::recording_sender::RecordingSender;
use crate::{ActorId, ActorService, RequestContext, RequestContextExt};

type BoxError = Box<dyn std::error::Error + Send + Sync>;

const TENANT: &str = "t1";
const LOCAL_NODE: &str = "test-node";

/// Transport stub that counts every call a registry makes toward another node.
#[derive(Default)]
struct HopCounter {
    hops: AtomicUsize,
    refuse_link: AtomicBool,
    refuse_unlink: AtomicBool,
    fail_hops: AtomicBool,
    link_calls: AtomicUsize,
    unlink_calls: AtomicUsize,
    /// The 1-based link call the peer refuses; 0 refuses none.
    refuse_link_call: AtomicUsize,
    /// (supervisor, actor, reason, monitor ref, is link signal) of every `notify_actor_down`.
    signals: std::sync::Mutex<Vec<(String, String, String, String, bool)>>,
}

#[async_trait]
impl ActorService for HopCounter {
    async fn send(
        &self,
        _: &RequestContext,
        _: &str,
        _: Message,
    ) -> Result<String, plexspaces_service_traits::ActorSendError> {
        self.hops.fetch_add(1, Ordering::SeqCst);
        if self.fail_hops.load(Ordering::SeqCst) {
            return Err("Node not found: other-node".into());
        }
        Ok(String::new())
    }

    async fn send_and_wait(
        &self,
        _: &RequestContext,
        _: &str,
        message: Message,
        _: Option<Duration>,
    ) -> Result<Message, BoxError> {
        self.hop()?;
        Ok(message)
    }

    async fn spawn_actor(
        &self,
        _: &RequestContext,
        _: &plexspaces_proto::actor::v1::ActorSpawnSpec,
    ) -> Result<crate::SpawnedActorRef, BoxError> {
        Err("spawn is not used by these tests".into())
    }

    async fn monitor_actor(
        &self,
        _: &RequestContext,
        _: &str,
        _: &str,
        _: &str,
    ) -> Result<String, BoxError> {
        self.hop()?;
        Ok("monitor-ref".to_string())
    }

    async fn demonitor_actor(
        &self,
        _: &RequestContext,
        _: &str,
        _: &str,
        _: &str,
    ) -> Result<(), BoxError> {
        self.hop()
    }

    async fn peer_link_actor(&self, _: &RequestContext, _: &str, _: &str) -> Result<(), BoxError> {
        let call = self.link_calls.fetch_add(1, Ordering::SeqCst) + 1;
        self.hop()?;
        if self.refuse_link.load(Ordering::SeqCst)
            || self.refuse_link_call.load(Ordering::SeqCst) == call
        {
            return Err("the peer refused the link".into());
        }
        Ok(())
    }

    async fn notify_actor_down(
        &self,
        _: &RequestContext,
        supervisor: &str,
        actor: &str,
        reason: &str,
        monitor_ref: &str,
        is_link_signal: bool,
    ) -> Result<(), BoxError> {
        self.hop()?;
        self.signals.lock().unwrap().push((
            supervisor.to_string(),
            actor.to_string(),
            reason.to_string(),
            monitor_ref.to_string(),
            is_link_signal,
        ));
        Ok(())
    }

    async fn peer_unlink_actor(
        &self,
        _: &RequestContext,
        _: &str,
        _: &str,
    ) -> Result<(), BoxError> {
        self.unlink_calls.fetch_add(1, Ordering::SeqCst);
        self.hop()?;
        if self.refuse_unlink.load(Ordering::SeqCst) {
            return Err("the peer refused the unlink".into());
        }
        Ok(())
    }
}

impl HopCounter {
    /// Counts one hop; fails it with a transport text that names the node when `fail_hops`.
    fn hop(&self) -> Result<(), BoxError> {
        self.hops.fetch_add(1, Ordering::SeqCst);
        if self.fail_hops.load(Ordering::SeqCst) {
            return Err("Node not found: other-node".into());
        }
        Ok(())
    }
}

/// Transport whose `monitor_actor` reports that it was entered and then waits to be released, so a
/// test decides when the reply arrives; every `demonitor_actor` is recorded and signalled.
struct GatedMonitor {
    entered: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    release: std::sync::Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
    /// Sent after each recorded demonitor, so a test awaits it instead of sleeping.
    demonitored: tokio::sync::mpsc::UnboundedSender<()>,
    /// (target, watcher, reference) of every demonitor the peer received.
    demonitors: std::sync::Mutex<Vec<(String, String, String)>>,
    /// Makes `demonitor_actor` wait forever after it was recorded.
    hang_demonitor: std::sync::atomic::AtomicBool,
    /// Sent with the name of the call whose future was dropped (finished or cancelled).
    dropped: tokio::sync::mpsc::UnboundedSender<&'static str>,
}

/// Reports the drop of the future that holds it.
struct DropSignal(
    tokio::sync::mpsc::UnboundedSender<&'static str>,
    &'static str,
);

impl Drop for DropSignal {
    fn drop(&mut self) {
        self.0.send(self.1).ok();
    }
}

#[async_trait]
impl ActorService for GatedMonitor {
    async fn send(
        &self,
        _: &RequestContext,
        _: &str,
        _: Message,
    ) -> Result<String, plexspaces_service_traits::ActorSendError> {
        Err("send is not used by these tests".into())
    }

    async fn send_and_wait(
        &self,
        _: &RequestContext,
        _: &str,
        _: Message,
        _: Option<Duration>,
    ) -> Result<Message, BoxError> {
        Err("ask is not used by these tests".into())
    }

    async fn spawn_actor(
        &self,
        _: &RequestContext,
        _: &plexspaces_proto::actor::v1::ActorSpawnSpec,
    ) -> Result<crate::SpawnedActorRef, BoxError> {
        Err("spawn is not used by these tests".into())
    }

    async fn monitor_actor(
        &self,
        _: &RequestContext,
        _: &str,
        _: &str,
        _: &str,
    ) -> Result<String, BoxError> {
        let _dropped = DropSignal(self.dropped.clone(), "monitor_actor");
        let entered = self.entered.lock().unwrap().take();
        let release = self.release.lock().unwrap().take();
        if let Some(entered) = entered {
            entered.send(()).ok();
        }
        if let Some(release) = release {
            if release.await.is_err() {
                return Err("the peer failed".into());
            }
        }
        Ok(PEER_REFERENCE.to_string())
    }

    async fn demonitor_actor(
        &self,
        _: &RequestContext,
        target: &str,
        watcher: &str,
        monitor_ref: &str,
    ) -> Result<(), BoxError> {
        self.demonitors.lock().unwrap().push((
            target.to_string(),
            watcher.to_string(),
            monitor_ref.to_string(),
        ));
        let _dropped = DropSignal(self.dropped.clone(), "demonitor_actor");
        self.demonitored.send(()).ok();
        if self.hang_demonitor.load(Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        Ok(())
    }
}

const PEER_REFERENCE: &str = "peer-ref";

/// A registry with a registered local watcher, a gated monitor transport, and the handles to
/// observe and release it.
struct GatedMonitorFixture {
    registry: ActorRegistry,
    transport: Arc<GatedMonitor>,
    guest: RequestContext,
    watcher: ActorId,
    target: ActorId,
    entered: tokio::sync::oneshot::Receiver<()>,
    release: tokio::sync::oneshot::Sender<()>,
    demonitored: UnboundedReceiver<()>,
    dropped: UnboundedReceiver<&'static str>,
    /// Keeps the watcher's mailbox open.
    _deliveries: UnboundedReceiver<Message>,
}

async fn gated_monitor_fixture() -> GatedMonitorFixture {
    let f = fixture().await;
    let (watcher, deliveries) = register(&f, "a", "own").await;
    let (entered_tx, entered) = tokio::sync::oneshot::channel();
    let (release, release_rx) = tokio::sync::oneshot::channel();
    let (demonitored_tx, demonitored) = tokio::sync::mpsc::unbounded_channel();
    let (dropped_tx, dropped) = tokio::sync::mpsc::unbounded_channel();
    let transport = Arc::new(GatedMonitor {
        entered: std::sync::Mutex::new(Some(entered_tx)),
        release: std::sync::Mutex::new(Some(release_rx)),
        demonitored: demonitored_tx,
        demonitors: std::sync::Mutex::new(Vec::new()),
        hang_demonitor: std::sync::atomic::AtomicBool::new(false),
        dropped: dropped_tx,
    });
    f.registry.set_actor_service(transport.clone()).await;
    f.registry
        .set_local_listen_addr("127.0.0.1:1".to_string())
        .await;
    GatedMonitorFixture {
        registry: f.registry,
        transport,
        guest: f.guest,
        watcher,
        target: remote_id("r", "own"),
        entered,
        release,
        demonitored,
        dropped,
        _deliveries: deliveries,
    }
}

struct Fixture {
    registry: ActorRegistry,
    transport: Arc<HopCounter>,
    guest: RequestContext,
}

async fn fixture() -> Fixture {
    let registry = ActorRegistry::new(
        LOCAL_NODE.to_string(),
        crate::in_memory_object_registry().await,
        Arc::new(crate::NoMetricScopes),
    );
    let transport = Arc::new(HopCounter::default());
    registry.set_actor_service(transport.clone()).await;
    Fixture {
        registry,
        transport,
        guest: RequestContext::deployed_code(TENANT.into(), "own".into(), &["extra".to_string()]),
    }
}

fn local_id(name: &str, namespace: &str) -> ActorId {
    ActorId::new(name, "worker", namespace, LOCAL_NODE).unwrap()
}

fn remote_id(name: &str, namespace: &str) -> ActorId {
    ActorId::new(name, "worker", namespace, "other-node").unwrap()
}

/// Registers a local actor in `namespace`; the receiver sees what is delivered to it.
async fn register(
    f: &Fixture,
    name: &str,
    namespace: &str,
) -> (ActorId, UnboundedReceiver<Message>) {
    let id = local_id(name, namespace);
    let (sender, deliveries) = RecordingSender::new(TENANT);
    // system-scope: test setup registers actors of every namespace on behalf of the node.
    let node_ctx = RequestContext::new_without_auth(TENANT.to_string(), namespace.to_string());
    f.registry
        .register_actor(
            &node_ctx,
            ActorRegistrationParams {
                actor_id: id.clone(),
                sender,
                actor_type: "worker".to_string(),
                config: None,
                instance: None,
                behavior_kind: None,
            },
        )
        .await
        .unwrap();
    (id, deliveries)
}

fn denied<T: std::fmt::Debug>(result: Result<T, ActorRegistryError>) -> String {
    match result {
        Err(error @ ActorRegistryError::NamespaceNotAllowed) => error.to_string(),
        other => panic!("expected NamespaceNotAllowed, got {other:?}"),
    }
}

#[tokio::test]
async fn tell_reaches_the_own_namespace_and_the_declared_extras_only() {
    let f = fixture().await;
    let (own, mut own_rx) = register(&f, "a", "own").await;
    let (extra, mut extra_rx) = register(&f, "b", "extra").await;
    let (other, mut other_rx) = register(&f, "c", "other").await;

    f.registry
        .tell(&f.guest, &own, Message::default())
        .await
        .unwrap();
    f.registry
        .tell(&f.guest, &extra, Message::default())
        .await
        .unwrap();
    denied(f.registry.tell(&f.guest, &other, Message::default()).await);

    own_rx.recv().await.unwrap();
    extra_rx.recv().await.unwrap();
    assert_eq!(
        other_rx.try_recv().unwrap_err(),
        tokio::sync::mpsc::error::TryRecvError::Empty,
        "a refused message is never delivered"
    );
}

#[tokio::test]
async fn an_existing_and_a_missing_foreign_target_get_the_identical_typed_error() {
    let f = fixture().await;
    let (existing, _rx) = register(&f, "a", "other").await;
    let missing = local_id("nobody", "other");
    let remote = remote_id("r", "other");

    let for_existing = denied(
        f.registry
            .tell(&f.guest, &existing, Message::default())
            .await,
    );
    let for_missing = denied(
        f.registry
            .tell(&f.guest, &missing, Message::default())
            .await,
    );
    let for_remote = denied(f.registry.tell(&f.guest, &remote, Message::default()).await);
    assert_eq!(for_existing, for_missing);
    assert_eq!(for_existing, for_remote);
    assert_eq!(
        for_existing,
        plexspaces_common::RequestContextError::NamespaceNotAllowed.to_string()
    );

    let timeout = Duration::from_secs(1);
    let ask_existing = denied(
        f.registry
            .ask(&f.guest, &existing, Message::default(), timeout)
            .await,
    );
    let ask_missing = denied(
        f.registry
            .ask(&f.guest, &missing, Message::default(), timeout)
            .await,
    );
    assert_eq!(ask_existing, for_existing);
    assert_eq!(ask_missing, for_existing);
}

#[tokio::test]
async fn ask_with_sender_passes_the_grant_for_own_and_extra_and_refuses_the_rest() {
    let f = fixture().await;
    let (own, _own_rx) = register(&f, "a", "own").await;
    let (extra, _extra_rx) = register(&f, "b", "extra").await;
    let (other, _other_rx) = register(&f, "c", "other").await;
    let timeout = Duration::from_secs(1);
    // The database-backed registry is set up on the real clock; only the ask timeout is paused.
    tokio::time::pause();

    // The recording actors never reply, so a granted ask ends in the (paused-clock) timeout:
    // it got past the grant and was dispatched.
    for id in [&own, &extra] {
        let result = f
            .registry
            .ask_with_sender(
                &f.guest,
                id,
                Message::default(),
                timeout,
                "corr-1".to_string(),
            )
            .await;
        assert!(
            matches!(result, Err(ActorRegistryError::Timeout)),
            "{result:?}"
        );
    }
    denied(
        f.registry
            .ask_with_sender(
                &f.guest,
                &other,
                Message::default(),
                timeout,
                "corr-2".to_string(),
            )
            .await,
    );
}

#[tokio::test]
async fn an_ask_whose_entry_is_dropped_without_a_reply_reports_the_actor_stopped() {
    let f = fixture().await;
    let (own, _own_rx) = register(&f, "a", "own").await;
    let asks = f.registry.pending_asks_handle();
    let ask = f.registry.ask_with_sender(
        &f.guest,
        &own,
        Message::default(),
        Duration::from_secs(60),
        "corr-stopped".to_string(),
    );
    // The loop of the asked actor fails the ask of a message it will never answer.
    let stop = async {
        loop {
            asks.cancel("corr-stopped");
            tokio::task::yield_now().await;
        }
    };

    let result = tokio::select! { result = ask => result, _ = stop => unreachable!() };

    assert!(
        matches!(result, Err(ActorRegistryError::ActorStopped)),
        "{result:?}"
    );
}

#[tokio::test]
async fn a_remote_target_outside_the_grant_is_refused_before_the_hop() {
    let f = fixture().await;
    denied(
        f.registry
            .tell(&f.guest, &remote_id("r", "other"), Message::default())
            .await,
    );
    denied(
        f.registry
            .ask(
                &f.guest,
                &remote_id("r", "other"),
                Message::default(),
                Duration::from_secs(1),
            )
            .await,
    );
    assert_eq!(
        f.transport.hops.load(Ordering::SeqCst),
        0,
        "the foreign node never saw it"
    );

    f.registry
        .tell(&f.guest, &remote_id("r", "extra"), Message::default())
        .await
        .unwrap();
    assert_eq!(f.transport.hops.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_forged_sender_in_a_foreign_namespace_is_refused() {
    let f = fixture().await;
    let (own, mut own_rx) = register(&f, "a", "own").await;
    let (victim, _victim_rx) = register(&f, "victim", "other").await;

    // The recipient answers the claimed sender with an unrestricted `send_reply`, so the origin
    // refuses a claim outside the grant instead.
    let forged = Message {
        sender_id: victim.to_string(),
        ..Default::default()
    };
    denied(f.registry.tell(&f.guest, &own, forged).await);
    assert!(matches!(
        own_rx.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));

    let honest = Message {
        sender_id: local_id("me", "own").to_string(),
        ..Default::default()
    };
    f.registry.tell(&f.guest, &own, honest).await.unwrap();
    own_rx.recv().await.unwrap();
}

#[tokio::test]
async fn link_monitor_and_unlink_operands_are_authorized_at_the_origin_before_forwarding() {
    let f = fixture().await;
    let (own, _rx) = register(&f, "a", "own").await;
    let foreign_remote = remote_id("r", "other");

    denied(f.registry.link(&f.guest, &own, &foreign_remote).await);
    denied(f.registry.link(&f.guest, &foreign_remote, &own).await);
    denied(f.registry.unlink(&f.guest, &own, &foreign_remote).await);
    denied(f.registry.monitor(&f.guest, &foreign_remote, &own).await);
    denied(f.registry.monitor(&f.guest, &own, &foreign_remote).await);
    denied(
        f.registry
            .demonitor(&f.guest, &foreign_remote, &own, "ref")
            .await,
    );
    assert_eq!(
        f.transport.hops.load(Ordering::SeqCst),
        0,
        "nothing was forwarded"
    );
}

#[tokio::test]
async fn link_and_monitor_stay_in_the_own_namespace_even_for_a_declared_extra() {
    let f = fixture().await;
    let (own, _rx) = register(&f, "a", "own").await;
    let (local_extra, _extra_rx) = register(&f, "b", "extra").await;
    let remote_extra = remote_id("r", "extra");

    let own_only = |result: Result<(), ActorRegistryError>| match result {
        Err(ActorRegistryError::LinkMonitorDenied(why)) => {
            assert_eq!(why, super::links_monitors::OWN_NAMESPACE_ONLY)
        }
        other => panic!("expected the own-namespace refusal, got {other:?}"),
    };
    own_only(f.registry.link(&f.guest, &own, &remote_extra).await);
    own_only(f.registry.link(&f.guest, &remote_extra, &own).await);
    own_only(f.registry.unlink(&f.guest, &own, &remote_extra).await);
    own_only(
        f.registry
            .monitor(&f.guest, &remote_extra, &own)
            .await
            .map(|_| ()),
    );
    own_only(
        f.registry
            .demonitor(&f.guest, &remote_extra, &own, "ref")
            .await,
    );
    own_only(f.registry.link(&f.guest, &own, &local_extra).await);
    assert_eq!(
        f.transport.hops.load(Ordering::SeqCst),
        0,
        "nothing was forwarded"
    );
}

#[tokio::test]
async fn a_failed_hop_tells_no_caller_anything_about_the_node() {
    let f = fixture().await;
    f.transport.fail_hops.store(true, Ordering::SeqCst);
    let remote = remote_id("r", "own");
    let fixed = format!("Send failed: {}", super::messaging::REMOTE_HOP_FAILED);

    let guest = f
        .registry
        .tell(&f.guest, &remote, Message::default())
        .await
        .unwrap_err();
    assert_eq!(guest.to_string(), fixed);

    let node_ctx = RequestContext::new_without_auth(TENANT.to_string(), "own".to_string());
    let node = f
        .registry
        .tell(&node_ctx, &remote, Message::default())
        .await
        .unwrap_err();
    assert_eq!(node.to_string(), fixed);
}

#[tokio::test]
async fn every_failed_remote_hop_gets_the_fixed_text_for_a_restricted_caller_and_for_an_admin() {
    let f = fixture().await;
    f.transport.fail_hops.store(true, Ordering::SeqCst);
    let (own, _rx) = register(&f, "a", "own").await;
    let remote = remote_id("r", "own");
    let other_remote = ActorId::new("s", "worker", "own", "third-node").unwrap();
    let admin = f.guest.clone().with_admin(true);
    let ask = Duration::from_secs(1);

    let failures = |ctx: &RequestContext| {
        let (registry, own, remote, other_remote) = (&f.registry, &own, &remote, &other_remote);
        let ctx = ctx.clone();
        async move {
            vec![
                registry
                    .ask(&ctx, remote, Message::default(), ask)
                    .await
                    .map(|_| ()),
                registry.link(&ctx, own, remote).await,
                registry.link(&ctx, remote, other_remote).await,
                registry.unlink(&ctx, remote, other_remote).await,
                registry.monitor(&ctx, remote, own).await.map(|_| ()),
                registry.demonitor(&ctx, remote, own, "ref").await,
            ]
        }
    };
    // The monitor hop needs a callback address.
    f.registry
        .set_local_listen_addr("127.0.0.1:1".to_string())
        .await;

    for caller in [&f.guest, &admin] {
        for (index, failure) in failures(caller).await.into_iter().enumerate() {
            let text = failure.expect_err("the hop fails").to_string();
            assert_eq!(
                text,
                format!("Send failed: {}", super::messaging::REMOTE_HOP_FAILED),
                "{index}"
            );
        }
    }
}

#[tokio::test]
async fn a_link_refused_by_the_peer_leaves_no_local_link() {
    let f = fixture().await;
    let (own, _rx) = register(&f, "a", "own").await;
    let remote = remote_id("r", "own");
    f.transport.refuse_link.store(true, Ordering::SeqCst);

    let result = f.registry.link(&f.guest, &own, &remote).await;
    assert!(
        matches!(result, Err(ActorRegistryError::RemoteNodeUnavailable)),
        "{result:?}"
    );
    assert!(f.registry.get_links(&f.guest, &own).await.is_empty());
}

#[tokio::test]
async fn a_refused_repeat_link_keeps_the_local_half_it_did_not_create() {
    let f = fixture().await;
    let (own, _rx) = register(&f, "a", "own").await;
    let remote = remote_id("r", "own");
    f.registry.link(&f.guest, &own, &remote).await.unwrap();

    f.transport.refuse_link.store(true, Ordering::SeqCst);
    f.registry.link(&f.guest, &own, &remote).await.unwrap_err();
    assert_eq!(f.registry.get_links(&f.guest, &own).await, [remote.clone()]);
}

#[tokio::test]
async fn a_refused_unlink_restores_the_local_half_this_call_removed_and_reports_the_peer_error() {
    let f = fixture().await;
    let (own, _rx) = register(&f, "a", "own").await;
    let remote = remote_id("r", "own");
    f.registry.link(&f.guest, &own, &remote).await.unwrap();

    f.transport.refuse_unlink.store(true, Ordering::SeqCst);
    let result = f.registry.unlink(&f.guest, &own, &remote).await;
    assert!(
        matches!(result, Err(ActorRegistryError::RemoteNodeUnavailable)),
        "{result:?}"
    );
    assert_eq!(f.registry.get_links(&f.guest, &own).await, [remote.clone()]);

    // Nothing to restore when there was no link: the refusal leaves no link behind.
    f.transport.refuse_unlink.store(false, Ordering::SeqCst);
    f.registry.unlink(&f.guest, &own, &remote).await.unwrap();
    f.transport.refuse_unlink.store(true, Ordering::SeqCst);
    f.registry
        .unlink(&f.guest, &own, &remote)
        .await
        .unwrap_err();
    assert!(f.registry.get_links(&f.guest, &own).await.is_empty());
}

#[tokio::test]
async fn a_peer_half_holds_the_pair_and_a_concurrent_duplicate_is_retryable() {
    let (registry, entered, release) = gated_registry().await;
    let f = Fixture {
        registry,
        transport: Arc::new(HopCounter::default()),
        guest: fixture().await.guest,
    };
    let (own, _rx) = register(&f, "a", "own").await;
    let remote = remote_id("r", "own");

    let first = f.registry.link(&f.guest, &own, &remote);
    tokio::pin!(first);
    tokio::select! {
        done = &mut first => panic!("the first link ended before it was released: {done:?}"),
        _ = entered => {}
    }
    let from_peer = f.registry.link_from_peer(&f.guest, &own, &remote).await;
    assert!(
        matches!(from_peer, Err(ActorRegistryError::OperationInProgress)),
        "{from_peer:?}"
    );
    let unlink_from_peer = f.registry.unlink_from_peer(&f.guest, &own, &remote).await;
    assert!(
        matches!(
            unlink_from_peer,
            Err(ActorRegistryError::OperationInProgress)
        ),
        "{unlink_from_peer:?}"
    );

    release.send(()).unwrap();
    first.await.unwrap();
    f.registry
        .link_from_peer(&f.guest, &own, &remote)
        .await
        .expect("the pair is free again");
}

#[tokio::test]
async fn a_remote_monitor_needs_a_registered_local_watcher() {
    let f = fixture().await;
    let ghost = local_id("ghost", "own");
    let remote = remote_id("r", "own");
    let foreign_watcher = remote_id("w", "own");
    f.registry
        .set_local_listen_addr("127.0.0.1:1".to_string())
        .await;

    for watcher in [&ghost, &foreign_watcher] {
        let result = f.registry.monitor(&f.guest, &remote, watcher).await;
        assert!(
            matches!(result, Err(ActorRegistryError::LinkMonitorDenied(_))),
            "{result:?}"
        );
    }
    assert_eq!(
        f.transport.hops.load(Ordering::SeqCst),
        0,
        "nothing was forwarded"
    );
}

#[tokio::test]
async fn a_failed_remote_monitor_leaves_no_announcement_and_the_watcher_stays_bounded() {
    let f = fixture().await;
    let (own, _rx) = register(&f, "a", "own").await;
    let remote = remote_id("r", "own");
    f.registry
        .set_local_listen_addr("127.0.0.1:1".to_string())
        .await;

    f.transport.fail_hops.store(true, Ordering::SeqCst);
    f.registry
        .monitor(&f.guest, &remote, &own)
        .await
        .unwrap_err();
    f.transport.fail_hops.store(false, Ordering::SeqCst);
    // A DOWN for a monitor whose call failed is refused.
    let monitor = f.registry.actor_monitor();
    assert!(!monitor.forget_outgoing_monitor(&f.guest, &own, &remote, "monitor-ref"));
}

#[tokio::test]
async fn a_remote_monitor_dropped_before_the_reply_is_demonitored_on_the_peer_and_records_nothing()
{
    let mut f = gated_monitor_fixture().await;
    {
        let call = f.registry.monitor(&f.guest, &f.target, &f.watcher);
        tokio::pin!(call);
        tokio::select! {
            done = &mut call => panic!("the call ended before the peer answered: {done:?}"),
            _ = &mut f.entered => {}
        }
    }
    f.release.send(()).unwrap();
    f.demonitored.recv().await.unwrap();

    let demonitors = f.transport.demonitors.lock().unwrap().clone();
    assert_eq!(
        demonitors,
        vec![(
            f.target.to_string(),
            f.watcher.to_string(),
            PEER_REFERENCE.to_string()
        )],
        "exactly one demonitor, with the peer's reference"
    );
    let monitor = f.registry.actor_monitor();
    for reference in [PEER_REFERENCE, "any"] {
        assert!(!monitor.forget_outgoing_monitor(&f.guest, &f.watcher, &f.target, reference));
    }
}

#[tokio::test]
async fn a_remote_monitor_answered_while_the_caller_waits_is_recorded_and_not_demonitored() {
    let mut f = gated_monitor_fixture().await;
    let call = f.registry.monitor(&f.guest, &f.target, &f.watcher);
    tokio::pin!(call);
    tokio::select! {
        done = &mut call => panic!("the call ended before the peer answered: {done:?}"),
        _ = &mut f.entered => {}
    }
    f.release.send(()).unwrap();

    assert_eq!(call.await.unwrap(), PEER_REFERENCE);
    assert!(f.transport.demonitors.lock().unwrap().is_empty());
    let monitor = f.registry.actor_monitor();
    assert!(monitor.forget_outgoing_monitor(&f.guest, &f.watcher, &f.target, PEER_REFERENCE));
}

#[tokio::test]
async fn a_remote_monitor_the_peer_failed_leaves_nothing_and_demonitors_nothing() {
    let mut f = gated_monitor_fixture().await;
    let call = f.registry.monitor(&f.guest, &f.target, &f.watcher);
    tokio::pin!(call);
    tokio::select! {
        done = &mut call => panic!("the call ended before the peer answered: {done:?}"),
        _ = &mut f.entered => {}
    }
    // Dropping the release handle makes the peer fail the call.
    drop(f.release);

    call.await.unwrap_err();
    assert!(f.transport.demonitors.lock().unwrap().is_empty());
    let monitor = f.registry.actor_monitor();
    assert!(!monitor.forget_outgoing_monitor(&f.guest, &f.watcher, &f.target, PEER_REFERENCE));
}

#[tokio::test]
async fn a_remote_monitor_the_peer_never_answers_fails_at_the_timeout_and_closes_its_announcement()
{
    let mut f = gated_monitor_fixture().await;
    let call = f.registry.monitor(&f.guest, &f.target, &f.watcher);
    tokio::pin!(call);
    tokio::select! {
        done = &mut call => panic!("the call ended before the peer answered: {done:?}"),
        _ = &mut f.entered => {}
    }
    // The registry is set up on the real clock; only the peer's silence is on paused time.
    tokio::time::pause();
    tokio::time::advance(super::links_monitors::REMOTE_MONITOR_TIMEOUT).await;

    let outcome = tokio::time::timeout(Duration::from_secs(1), call)
        .await
        .expect("the call outlived the timeout");
    assert_eq!(
        outcome.unwrap_err().to_string(),
        format!("Send failed: {}", super::messaging::REMOTE_HOP_FAILED)
    );
    let monitor = f.registry.actor_monitor();
    assert!(!monitor.forget_outgoing_monitor(&f.guest, &f.watcher, &f.target, PEER_REFERENCE));
    assert!(f.transport.demonitors.lock().unwrap().is_empty());
    let dropped = tokio::time::timeout(Duration::from_secs(1), f.dropped.recv())
        .await
        .expect("the timed-out peer call was left running instead of aborted");
    assert_eq!(dropped, Some("monitor_actor"));
    drop(f.release);
}

#[tokio::test]
async fn the_cleanup_demonitor_of_a_dropped_monitor_ends_at_its_bound() {
    let mut f = gated_monitor_fixture().await;
    f.transport.hang_demonitor.store(true, Ordering::SeqCst);
    {
        let call = f.registry.monitor(&f.guest, &f.target, &f.watcher);
        tokio::pin!(call);
        tokio::select! {
            done = &mut call => panic!("the call ended before the peer answered: {done:?}"),
            _ = &mut f.entered => {}
        }
    }
    f.release.send(()).unwrap();
    f.demonitored.recv().await.unwrap();

    tokio::time::pause();
    tokio::time::advance(super::links_monitors::ORPHAN_DEMONITOR_TIMEOUT).await;
    let mut ended = Vec::new();
    while !ended.contains(&"demonitor_actor") {
        let name = tokio::time::timeout(Duration::from_secs(1), f.dropped.recv())
            .await
            .expect("the hung cleanup demonitor was never ended")
            .unwrap();
        ended.push(name);
    }
}

#[tokio::test]
async fn an_announcement_dropped_while_armed_is_closed_and_a_disarmed_one_is_left_to_its_owner() {
    let f = fixture().await;
    let (own, _rx) = register(&f, "a", "own").await;
    let remote = remote_id("r", "own");
    let monitor = f.registry.actor_monitor();
    let open = |monitor: &Arc<crate::actor_monitor::ActorMonitor>| {
        super::links_monitors::OpenAnnouncement::new(
            monitor.clone(),
            f.guest.clone(),
            own.clone(),
            remote.clone(),
        )
    };

    monitor
        .begin_outgoing_monitor(&f.guest, &own, &remote)
        .unwrap();
    drop(open(&monitor));
    assert!(
        !monitor.forget_outgoing_monitor(&f.guest, &own, &remote, "any"),
        "closed by the drop"
    );

    monitor
        .begin_outgoing_monitor(&f.guest, &own, &remote)
        .unwrap();
    let mut disarmed = open(&monitor);
    disarmed.disarm();
    drop(disarmed);
    assert!(
        monitor.forget_outgoing_monitor(&f.guest, &own, &remote, "any"),
        "still announced"
    );
}

/// Transport whose `monitor_actor` panics.
struct PanickingMonitor;

#[async_trait]
impl ActorService for PanickingMonitor {
    async fn send(
        &self,
        _: &RequestContext,
        _: &str,
        _: Message,
    ) -> Result<String, plexspaces_service_traits::ActorSendError> {
        Err("send is not used by these tests".into())
    }

    async fn send_and_wait(
        &self,
        _: &RequestContext,
        _: &str,
        _: Message,
        _: Option<Duration>,
    ) -> Result<Message, BoxError> {
        Err("ask is not used by these tests".into())
    }

    async fn spawn_actor(
        &self,
        _: &RequestContext,
        _: &plexspaces_proto::actor::v1::ActorSpawnSpec,
    ) -> Result<crate::SpawnedActorRef, BoxError> {
        Err("spawn is not used by these tests".into())
    }

    async fn monitor_actor(
        &self,
        _: &RequestContext,
        _: &str,
        _: &str,
        _: &str,
    ) -> Result<String, BoxError> {
        panic!("the transport panicked");
    }
}

#[tokio::test]
async fn a_panic_in_the_remote_monitor_call_fails_the_call_and_closes_its_announcement() {
    let f = fixture().await;
    let (own, _rx) = register(&f, "a", "own").await;
    let remote = remote_id("r", "own");
    f.registry
        .set_actor_service(Arc::new(PanickingMonitor))
        .await;
    f.registry
        .set_local_listen_addr("127.0.0.1:1".to_string())
        .await;

    let error = f
        .registry
        .monitor(&f.guest, &remote, &own)
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        format!("Send failed: {}", super::messaging::REMOTE_HOP_FAILED)
    );
    let monitor = f.registry.actor_monitor();
    assert!(!monitor.forget_outgoing_monitor(&f.guest, &own, &remote, "any"));
}

#[tokio::test]
async fn a_down_that_overtakes_the_reply_is_accepted_once_through_the_registry() {
    let mut f = gated_monitor_fixture().await;
    let monitor = f.registry.actor_monitor();
    let call = f.registry.monitor(&f.guest, &f.target, &f.watcher);
    tokio::pin!(call);
    tokio::select! {
        done = &mut call => panic!("the call ended before the peer answered: {done:?}"),
        _ = &mut f.entered => {}
    }
    assert!(monitor.forget_outgoing_monitor(&f.guest, &f.watcher, &f.target, PEER_REFERENCE));
    f.release.send(()).unwrap();

    assert_eq!(call.await.unwrap(), PEER_REFERENCE);
    assert!(!monitor.forget_outgoing_monitor(&f.guest, &f.watcher, &f.target, PEER_REFERENCE));
    assert!(f.transport.demonitors.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_remote_monitor_is_recorded_until_it_is_cancelled() {
    let f = fixture().await;
    let (own, _rx) = register(&f, "a", "own").await;
    let remote = remote_id("r", "own");
    let other = remote_id("s", "own");
    f.registry
        .set_local_listen_addr("127.0.0.1:1".to_string())
        .await;
    let monitor = f.registry.actor_monitor();

    let reference = f.registry.monitor(&f.guest, &remote, &own).await.unwrap();
    f.registry.monitor(&f.guest, &other, &own).await.unwrap();
    f.registry
        .demonitor(&f.guest, &other, &own, &reference)
        .await
        .unwrap();
    assert!(!monitor.forget_outgoing_monitor(&f.guest, &own, &other, &reference));

    assert!(monitor.forget_outgoing_monitor(&f.guest, &own, &remote, &reference));
    assert!(
        !monitor.forget_outgoing_monitor(&f.guest, &own, &remote, &reference),
        "consumed once"
    );
}

#[tokio::test]
async fn a_link_to_an_unregistered_local_operand_is_refused_before_any_hop_whatever_the_order() {
    let f = fixture().await;
    let ghost = local_id("ghost", "own");
    let remote = remote_id("r", "own");

    for result in [
        f.registry.link(&f.guest, &ghost, &remote).await,
        f.registry.link(&f.guest, &remote, &ghost).await,
        f.registry.unlink(&f.guest, &ghost, &remote).await,
        f.registry.unlink(&f.guest, &remote, &ghost).await,
    ] {
        assert!(
            matches!(result, Err(ActorRegistryError::LinkMonitorDenied(_))),
            "{result:?}"
        );
    }
    assert_eq!(
        f.transport.hops.load(Ordering::SeqCst),
        0,
        "nothing was forwarded"
    );
}

#[tokio::test]
async fn a_link_with_the_remote_actor_first_is_rolled_back_when_the_peer_refuses() {
    let f = fixture().await;
    let (own, _rx) = register(&f, "a", "own").await;
    let remote = remote_id("r", "own");
    f.transport.refuse_link.store(true, Ordering::SeqCst);

    let result = f.registry.link(&f.guest, &remote, &own).await;
    assert!(
        matches!(result, Err(ActorRegistryError::RemoteNodeUnavailable)),
        "{result:?}"
    );
    assert!(f.registry.get_links(&f.guest, &own).await.is_empty());

    f.transport.refuse_link.store(false, Ordering::SeqCst);
    f.registry.link(&f.guest, &remote, &own).await.unwrap();
    assert_eq!(f.registry.get_links(&f.guest, &own).await, [remote.clone()]);
    f.registry.unlink(&f.guest, &remote, &own).await.unwrap();
    assert!(f.registry.get_links(&f.guest, &own).await.is_empty());
    assert_eq!(
        f.transport.unlink_calls.load(Ordering::SeqCst),
        1,
        "the peer was told once"
    );
}

#[tokio::test]
async fn a_link_between_two_remote_actors_is_undone_when_the_second_peer_refuses() {
    let f = fixture().await;
    let first = remote_id("r", "own");
    let second = ActorId::new("s", "worker", "own", "third-node").unwrap();
    f.transport.refuse_link_call.store(2, Ordering::SeqCst);

    let result = f.registry.link(&f.guest, &first, &second).await;
    assert!(
        matches!(result, Err(ActorRegistryError::RemoteNodeUnavailable)),
        "{result:?}"
    );
    assert_eq!(f.transport.link_calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        f.transport.unlink_calls.load(Ordering::SeqCst),
        1,
        "the first half was rolled back"
    );

    f.transport.refuse_link_call.store(0, Ordering::SeqCst);
    f.registry.link(&f.guest, &first, &second).await.unwrap();
    assert_eq!(
        f.transport.unlink_calls.load(Ordering::SeqCst),
        1,
        "no rollback on success"
    );
}

/// Transport whose `peer_link_actor` reports that it was entered and then waits to be released, so a
/// test decides when the first call of a pair ends.
struct GatedLink {
    entered: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    release: std::sync::Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
}

#[async_trait]
impl ActorService for GatedLink {
    async fn send(
        &self,
        _: &RequestContext,
        _: &str,
        _: Message,
    ) -> Result<String, plexspaces_service_traits::ActorSendError> {
        Err("send is not used by these tests".into())
    }

    async fn send_and_wait(
        &self,
        _: &RequestContext,
        _: &str,
        _: Message,
        _: Option<Duration>,
    ) -> Result<Message, BoxError> {
        Err("ask is not used by these tests".into())
    }

    async fn spawn_actor(
        &self,
        _: &RequestContext,
        _: &plexspaces_proto::actor::v1::ActorSpawnSpec,
    ) -> Result<crate::SpawnedActorRef, BoxError> {
        Err("spawn is not used by these tests".into())
    }

    async fn peer_link_actor(&self, _: &RequestContext, _: &str, _: &str) -> Result<(), BoxError> {
        let entered = self.entered.lock().unwrap().take();
        let release = self.release.lock().unwrap().take();
        if let Some(entered) = entered {
            entered.send(()).ok();
        }
        if let Some(release) = release {
            release.await.ok();
        }
        Ok(())
    }

    async fn peer_unlink_actor(
        &self,
        _: &RequestContext,
        _: &str,
        _: &str,
    ) -> Result<(), BoxError> {
        Ok(())
    }
}

/// A registry whose first remote link parks in the transport until `release` is sent.
async fn gated_registry() -> (
    ActorRegistry,
    tokio::sync::oneshot::Receiver<()>,
    tokio::sync::oneshot::Sender<()>,
) {
    let registry = ActorRegistry::new(
        LOCAL_NODE.to_string(),
        crate::in_memory_object_registry().await,
        Arc::new(crate::NoMetricScopes),
    );
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    registry
        .set_actor_service(Arc::new(GatedLink {
            entered: std::sync::Mutex::new(Some(entered_tx)),
            release: std::sync::Mutex::new(Some(release_rx)),
        }))
        .await;
    (registry, entered_rx, release_tx)
}

#[tokio::test]
async fn a_second_link_or_unlink_of_a_pair_in_flight_is_refused_until_the_first_ends() {
    let (registry, entered, release) = gated_registry().await;
    let f = Fixture {
        registry,
        transport: Arc::new(HopCounter::default()),
        guest: fixture().await.guest,
    };
    let (own, _rx) = register(&f, "a", "own").await;
    let remote = remote_id("r", "own");

    let first = f.registry.link(&f.guest, &own, &remote);
    tokio::pin!(first);
    tokio::select! {
        done = &mut first => panic!("the first link ended before it was released: {done:?}"),
        _ = entered => {}
    }

    // Either order of the operands, and an unlink, name the same pair.
    for duplicate in [
        f.registry.link(&f.guest, &own, &remote).await,
        f.registry.link(&f.guest, &remote, &own).await,
        f.registry.unlink(&f.guest, &own, &remote).await,
    ] {
        assert!(
            matches!(&duplicate, Err(ActorRegistryError::OperationInProgress)),
            "{duplicate:?}"
        );
    }
    let other_pair = remote_id("s", "own");
    f.registry
        .link(&f.guest, &own, &other_pair)
        .await
        .expect("another pair is not blocked");

    release.send(()).unwrap();
    first.await.unwrap();
    f.registry
        .link(&f.guest, &own, &remote)
        .await
        .expect("the pair is free again");
    f.registry.unlink(&f.guest, &own, &remote).await.unwrap();
}

#[tokio::test]
async fn a_pair_is_free_again_after_the_call_that_held_it_failed_or_was_dropped() {
    let f = fixture().await;
    let (own, _rx) = register(&f, "a", "own").await;
    let remote = remote_id("r", "own");
    f.transport.refuse_link.store(true, Ordering::SeqCst);
    f.registry.link(&f.guest, &own, &remote).await.unwrap_err();
    f.transport.refuse_link.store(false, Ordering::SeqCst);
    f.registry
        .link(&f.guest, &own, &remote)
        .await
        .expect("a refusal releases the pair");
    f.registry.unlink(&f.guest, &own, &remote).await.unwrap();

    let (registry, entered, release) = gated_registry().await;
    let g = Fixture {
        registry,
        transport: f.transport.clone(),
        guest: f.guest.clone(),
    };
    let (own, _rx) = register(&g, "a", "own").await;
    {
        let abandoned = g.registry.link(&g.guest, &own, &remote);
        tokio::pin!(abandoned);
        tokio::select! {
            done = &mut abandoned => panic!("ended early: {done:?}"),
            _ = entered => {}
        }
    }
    drop(release);
    g.registry
        .unlink(&g.guest, &own, &remote)
        .await
        .expect("a dropped call releases the pair");
}

#[tokio::test]
async fn a_remote_link_and_unlink_make_one_hop_each() {
    let f = fixture().await;
    let (own, _rx) = register(&f, "a", "own").await;
    let remote = remote_id("r", "own");

    f.registry.link(&f.guest, &own, &remote).await.unwrap();
    assert_eq!(f.transport.link_calls.load(Ordering::SeqCst), 1);
    f.registry.unlink(&f.guest, &own, &remote).await.unwrap();
    assert_eq!(f.transport.unlink_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        f.transport.hops.load(Ordering::SeqCst),
        2,
        "no return call is awaited"
    );
}

#[tokio::test]
async fn a_link_from_a_peer_records_only_the_local_half_and_makes_no_hop() {
    let f = fixture().await;
    let (own, _rx) = register(&f, "a", "own").await;
    let remote = remote_id("r", "own");

    f.registry
        .link_from_peer(&f.guest, &own, &remote)
        .await
        .unwrap();
    assert_eq!(f.registry.get_links(&f.guest, &own).await, [remote.clone()]);
    assert_eq!(
        f.transport.hops.load(Ordering::SeqCst),
        0,
        "a peer's half is never echoed back"
    );

    f.registry
        .unlink_from_peer(&f.guest, &own, &remote)
        .await
        .unwrap();
    assert!(f.registry.get_links(&f.guest, &own).await.is_empty());
    assert_eq!(f.transport.hops.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_peer_half_is_authorized_like_any_link_and_names_an_actor_of_this_node() {
    let f = fixture().await;
    let (own, _rx) = register(&f, "a", "own").await;
    let (extra, _extra_rx) = register(&f, "b", "extra").await;
    let foreign_remote = remote_id("r", "other");
    let remote = remote_id("r", "own");
    let ghost = local_id("ghost", "own");

    denied(
        f.registry
            .link_from_peer(&f.guest, &own, &foreign_remote)
            .await,
    );
    denied(
        f.registry
            .unlink_from_peer(&f.guest, &own, &foreign_remote)
            .await,
    );
    for result in [
        f.registry.link_from_peer(&f.guest, &extra, &remote).await,
        f.registry.link_from_peer(&f.guest, &ghost, &remote).await,
        // The actor the peer names must live here: a peer half is never relayed.
        f.registry.link_from_peer(&f.guest, &remote, &own).await,
        f.registry.unlink_from_peer(&f.guest, &remote, &own).await,
    ] {
        assert!(
            matches!(result, Err(ActorRegistryError::LinkMonitorDenied(_))),
            "{result:?}"
        );
    }
    assert!(f.registry.get_links(&f.guest, &own).await.is_empty());
    assert_eq!(f.transport.hops.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_peer_half_is_recorded_for_the_delegated_tenant_only_and_never_for_the_system_scope() {
    let f = fixture().await;
    let (own, _rx) = register(&f, "a", "own").await;
    let remote = remote_id("r", "own");
    let other_tenant = RequestContext::deployed_code("t2".into(), "own".into(), &[]);
    let system = RequestContext::system_admin();

    for ctx in [&other_tenant, &system] {
        let link = f.registry.link_from_peer(ctx, &own, &remote).await;
        let unlink = f.registry.unlink_from_peer(ctx, &own, &remote).await;
        for result in [link, unlink] {
            assert!(
                matches!(result, Err(ActorRegistryError::LinkMonitorDenied(_))),
                "{result:?}"
            );
        }
    }
    for ctx in [&f.guest, &other_tenant, &system] {
        assert!(f.registry.get_links(ctx, &own).await.is_empty());
    }
    f.registry
        .link_from_peer(&f.guest, &own, &remote)
        .await
        .unwrap();
    assert!(
        f.registry.get_links(&other_tenant, &own).await.is_empty(),
        "the half belongs to t1 only"
    );
}

#[tokio::test]
async fn local_operand_scope_under_auth_enabled_needs_the_own_namespace_and_a_registration() {
    let f = fixture().await;
    let (own, _own_rx) = register(&f, "a", "own").await;
    let (extra, _extra_rx) = register(&f, "b", "extra").await;
    let unregistered = local_id("ghost", "own");

    f.registry
        .validate_link_monitor_operand_scope(&f.guest, &[&own])
        .await
        .unwrap();
    // Links and monitors stay inside the own namespace even for a declared extra.
    for operand in [&extra, &unregistered] {
        let result = f
            .registry
            .validate_link_monitor_operand_scope(&f.guest, &[operand])
            .await;
        assert!(
            matches!(result, Err(ActorRegistryError::LinkMonitorDenied(_))),
            "{result:?}"
        );
    }
}

#[tokio::test]
async fn contexts_without_a_grant_restriction_are_unaffected() {
    let f = fixture().await;
    let (other, mut other_rx) = register(&f, "c", "other").await;
    let unrestricted = RequestContext::new_without_auth(TENANT.to_string(), "own".to_string());
    f.registry
        .tell(&unrestricted, &other, Message::default())
        .await
        .unwrap();
    other_rx.recv().await.unwrap();
}

#[tokio::test]
async fn a_remote_link_exit_goes_through_the_peer_call_not_the_public_send() {
    let f = fixture().await;
    let (own, _rx) = register(&f, "a", "own").await;
    let remote = remote_id("r", "own");
    f.registry.link(&f.guest, &own, &remote).await.unwrap();
    let sends_before = f.transport.hops.load(Ordering::SeqCst);

    f.registry
        .handle_actor_termination(&f.guest, &own, crate::ExitReason::Error("boom".to_string()))
        .await;

    let signals = f.transport.signals.lock().unwrap().clone();
    assert_eq!(
        signals,
        vec![(
            remote.to_string(),
            own.to_string(),
            "boom".to_string(),
            String::new(),
            true
        )]
    );
    assert_eq!(
        f.transport.hops.load(Ordering::SeqCst),
        sends_before + 1,
        "one hop, no send"
    );
}
