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

//! The node's outbox relay service: one durable relay per destination node and scope.
//!
//! # Purpose
//! Implements [`OutboxService`]. `enqueue` stores the message in the channel `outbox/<node_id>` of
//! the caller's scope and wakes that destination's relay; the relay delivers with AIMD pacing and
//! backoff ([`OutboxRelay`]).
//!
//! # Who runs what
//! A supervisor task owns the relay set. It is driven by, in order of latency:
//! * `OutboxPendingEvent` — another enqueue path asks for a relay to exist;
//! * `NodeReachableEvent` — a destination was seen alive, so its deferred (backing-off) messages
//!   become deliverable now (`Channel::expedite`) and its relay is woken;
//! * a `poll_interval` sweep — seeds relays from the database (`pending_channels`), so messages
//!   that survived a restart, or that overflowed `max_destinations`, are still delivered.
//!
//! Backoff stays the fallback: events only cut latency (SWIM is not perfectly reliable).
//!
//! # Retiring relays
//! A relay is stopped after [`RETIRE_AFTER_IDLE_TICKS`] consecutive sweeps in which its channel
//! holds no messages at all. Deferred messages keep their relay alive so that a reachability
//! event can expedite them. After a restart the relay set is rebuilt only from *due* rows, so a
//! message still deferred at that moment waits for its own `visible_at` (backoff fallback).
//!
//! # Delivery contract
//! At least once; see [`OutboxService`].

use crate::outbox::concurrency_limiter::ConcurrencyLimiter;
use crate::outbox::outbox_relay::{MessageDelivery, OutboxRelay};
use crate::{Channel, ChannelError, ChannelRepository, ClaimOptions, DEFAULT_VISIBILITY_TIMEOUT};
use async_trait::async_trait;
use futures::StreamExt;
use plexspaces_common::event_bus::EventBus;
use plexspaces_common::outbox_service::{OutboxService, OutboxServiceError};
use plexspaces_common::{Clock, RequestContext, RequestContextExt};
use plexspaces_proto::common::v1::Message;
use plexspaces_proto::events::v1::{NodeReachableEvent, OutboxPendingEvent};
use plexspaces_proto::node::v1::OutboxRuntimeConfig;
use plexspaces_proto::outbox::v1::{OutboxConfig, OutboxStatus};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::watch;
use tokio::task::JoinHandle;

/// Prefix of every outbox channel name; the rest is the destination node id.
pub const OUTBOX_CHANNEL_PREFIX: &str = "outbox/";
/// Sweeps with an empty channel before its relay is retired.
pub const RETIRE_AFTER_IDLE_TICKS: u32 = 3;
/// Minimum gap between two expedites of the same destination (flapping links).
pub const EXPEDITE_MIN_INTERVAL: Duration = Duration::from_secs(1);

const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(5);
const DEFAULT_MAX_DESTINATIONS: usize = 1024;

/// Builds the delivery of one destination in one scope (the transport to that node).
pub type DeliveryFactory =
    Arc<dyn Fn(&RequestContext, &str) -> Arc<dyn MessageDelivery> + Send + Sync>;

/// Name of the outbox channel for `destination_node_id`.
pub fn channel_name(destination_node_id: &str) -> String {
    format!("{OUTBOX_CHANNEL_PREFIX}{destination_node_id}")
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct RelayKey {
    tenant: String,
    namespace: String,
    destination: String,
}

struct Entry {
    relay: Arc<OutboxRelay>,
    channel: Arc<dyn Channel>,
    task: JoinHandle<()>,
    empty_ticks: u32,
}

struct Inner {
    repository: Arc<dyn ChannelRepository>,
    bus: Arc<EventBus>,
    delivery: DeliveryFactory,
    clock: Arc<dyn Clock>,
    relay_config: OutboxConfig,
    /// Claim lease and delivery budget every outbox channel is opened with.
    claim: ClaimOptions,
    poll_interval: Duration,
    idle_ceiling: Option<Duration>,
    max_destinations: usize,
    relays: Mutex<HashMap<RelayKey, Entry>>,
    /// Held while a relay is started: recovering a predecessor's claims (`release_claims`) must
    /// not run beside another start of the same relay, which would take the live relay's claims.
    starting: tokio::sync::Mutex<()>,
    /// Tasks of relays that were told to stop (retired or evicted) and may still be finishing a
    /// batch. A start for the same key awaits its predecessor here, so `release_claims` never
    /// takes back a message the old relay is delivering.
    stopping: std::sync::Mutex<HashMap<RelayKey, JoinHandle<()>>>,
    last_expedite_ms: Mutex<HashMap<String, i64>>,
    stopped: AtomicBool,
    stop: watch::Sender<bool>,
}

/// See the module docs.
pub struct OutboxRelayService {
    inner: Arc<Inner>,
    supervisor: Mutex<Option<JoinHandle<()>>>,
}

impl OutboxRelayService {
    /// Create the service and start its supervisor.
    ///
    /// # Errors
    /// The event bus refused a subscription (the channel service is gone).
    pub async fn start(
        config: &OutboxRuntimeConfig,
        repository: Arc<dyn ChannelRepository>,
        bus: Arc<EventBus>,
        delivery: DeliveryFactory,
        clock: Arc<dyn Clock>,
    ) -> Result<Arc<Self>, OutboxServiceError> {
        let poll_interval = match config.poll_interval_ms {
            0 => DEFAULT_POLL_INTERVAL,
            ms => Duration::from_millis(ms),
        };
        let max_destinations = match config.max_destinations {
            0 => DEFAULT_MAX_DESTINATIONS,
            n => n as usize,
        };
        let idle_ceiling = match config.idle_ceiling_ms {
            0 => None,
            ms => Some(Duration::from_millis(ms)),
        };
        let attempts = config
            .retry_policy
            .clone()
            .unwrap_or_else(plexspaces_common::retry::default_outbox_retry_policy)
            .max_attempts;
        let claim = ClaimOptions {
            lease: DEFAULT_VISIBILITY_TIMEOUT,
            max_deliveries: attempts.max(1),
            keep_dead_letters: true,
        };
        let relay_config = OutboxConfig {
            concurrency: config.concurrency.clone(),
            retry_policy: config.retry_policy.clone(),
            relay_batch_size: u64::from(config.batch_size),
            ..Default::default()
        };
        let pending = bus.subscribe_system::<OutboxPendingEvent>().await;
        let reachable = bus.subscribe_system::<NodeReachableEvent>().await;
        let (pending, reachable) = match (pending, reachable) {
            (Ok(p), Ok(r)) => (p, r),
            (Err(e), _) | (_, Err(e)) => return Err(OutboxServiceError::Backend(e.to_string())),
        };
        let inner = Arc::new(Inner {
            repository,
            bus,
            delivery,
            clock,
            relay_config,
            claim,
            poll_interval,
            idle_ceiling,
            max_destinations,
            relays: Mutex::new(HashMap::new()),
            starting: tokio::sync::Mutex::new(()),
            stopping: std::sync::Mutex::new(HashMap::new()),
            last_expedite_ms: Mutex::new(HashMap::new()),
            stopped: AtomicBool::new(false),
            stop: watch::Sender::new(false),
        });
        let task = tokio::spawn(Self::supervise(inner.clone(), pending, reachable));
        Ok(Arc::new(Self {
            inner,
            supervisor: Mutex::new(Some(task)),
        }))
    }

    async fn supervise(
        inner: Arc<Inner>,
        mut pending: futures::stream::BoxStream<'static, OutboxPendingEvent>,
        mut reachable: futures::stream::BoxStream<'static, NodeReachableEvent>,
    ) {
        let mut stop = inner.stop.subscribe();
        let mut ticker = tokio::time::interval(inner.poll_interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = stop.changed() => break,
                event = pending.next() => match event {
                    Some(event) => inner.on_pending(event).await,
                    // The bus ends a stream that fell too far behind; the sweep covered the gap.
                    None => pending = resubscribe(&inner.bus).await,
                },
                event = reachable.next() => match event {
                    Some(event) => inner.on_reachable(&event.node_id).await,
                    None => reachable = resubscribe(&inner.bus).await,
                },
                _ = ticker.tick() => inner.sweep().await,
            }
        }
    }

    /// Number of live destination relays (all scopes).
    pub fn active_destinations(&self) -> usize {
        self.inner.relays.lock().expect("relay map poisoned").len()
    }
}

/// Pause before a stream is resubscribed, so a closed bus cannot make the loop spin.
const RESUBSCRIBE_DELAY: Duration = Duration::from_secs(1);

/// A fresh subscription to a framework event type, after a short pause. If the bus refuses, the
/// returned stream is empty, so the loop tries again after another pause; the periodic sweep
/// delivers in the meantime.
async fn resubscribe<E: plexspaces_common::event_bus::BusEvent>(
    bus: &EventBus,
) -> futures::stream::BoxStream<'static, E> {
    tracing::warn!(
        topic = E::TOPIC,
        "outbox: event stream ended, resubscribing"
    );
    tokio::time::sleep(RESUBSCRIBE_DELAY).await;
    match bus.subscribe_system::<E>().await {
        Ok(stream) => stream,
        Err(e) => {
            tracing::error!(error = %e, "outbox: resubscribe failed");
            futures::stream::empty().boxed()
        }
    }
}

impl Inner {
    /// The outbox channel of `destination`. Its delivery budget is the relay's retry policy, so
    /// the channel never dead-letters a message the relay would still retry (the channel's own
    /// default budget is three deliveries); the lease is the channel default.
    async fn open_channel(
        &self,
        ctx: &RequestContext,
        destination: &str,
    ) -> Result<Arc<dyn Channel>, ChannelError> {
        self.repository
            .get_or_create_with_claim(ctx, &channel_name(destination), self.claim)
            .await
    }

    /// The relay for `key`, started if absent and below the cap. `None` at the cap: the sweep
    /// delivers that destination's messages once a slot frees up.
    async fn ensure_relay(
        &self,
        ctx: &RequestContext,
        destination: &str,
    ) -> Option<Arc<OutboxRelay>> {
        let key = RelayKey {
            tenant: ctx.tenant_id().to_string(),
            namespace: ctx.namespace().to_string(),
            destination: destination.to_string(),
        };
        if let Some(entry) = self.relays.lock().expect("relay map poisoned").get(&key) {
            return Some(entry.relay.clone());
        }
        let _starting = self.starting.lock().await;
        // A concurrent start may have finished while this one waited for its turn.
        if let Some(entry) = self.relays.lock().expect("relay map poisoned").get(&key) {
            return Some(entry.relay.clone());
        }
        if self.relays.lock().expect("relay map poisoned").len() >= self.max_destinations {
            return None;
        }
        let channel = match self.open_channel(ctx, destination).await {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(error = %e, destination, "outbox: cannot open channel");
                return None;
            }
        };
        let predecessor = self.stopping.lock().expect("stopping map poisoned").remove(&key);
        if let Some(task) = predecessor {
            // It finishes the batch in hand first; its result is of no interest (a panic of the
            // old relay is already logged by the runtime).
            let _ = task.await;
        }
        // Whatever a relay finds when it starts, its dead predecessor left: claims it never
        // settled, and messages it deferred with a retry delay (each its own, so the later
        // ones would be due first and overtake the head). Take the claims back and make
        // everything due, so the first claim is the oldest message and send order holds.
        match channel.release_claims().await {
            Ok(0) => {}
            Ok(n) => tracing::info!(destination, released = n, "outbox: released the claims of a previous run"),
            Err(e) => tracing::warn!(error = %e, destination, "outbox: cannot release old claims"),
        }
        match channel.expedite().await {
            Ok(_) | Err(ChannelError::NotSupported(_)) => {}
            Err(e) => tracing::warn!(error = %e, destination, "outbox: cannot expedite old messages"),
        }
        let built = ConcurrencyLimiter::new(
            ctx,
            &self.relay_config.concurrency.clone().unwrap_or_default(),
        )
        .and_then(|limiter| {
            OutboxRelay::new(
                ctx,
                &self.relay_config,
                channel.clone(),
                Arc::new(limiter),
                (self.delivery)(ctx, destination),
            )
        });
        let mut relay = match built {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!(error = %e, destination, "outbox: cannot build relay");
                return None;
            }
        };
        if let Some(ceiling) = self.idle_ceiling {
            relay = relay.with_idle_ceiling(ceiling);
        }
        let relay = Arc::new(relay);
        let mut relays = self.relays.lock().expect("relay map poisoned");
        // A concurrent caller may have won the race while this one opened the channel.
        if let Some(entry) = relays.get(&key) {
            return Some(entry.relay.clone());
        }
        if self.stopped.load(Ordering::Acquire) || relays.len() >= self.max_destinations {
            return None;
        }
        let task = tokio::spawn({
            let relay = relay.clone();
            async move { relay.run().await }
        });
        relays.insert(
            key,
            Entry {
                relay: relay.clone(),
                channel,
                task,
                empty_ticks: 0,
            },
        );
        Some(relay)
    }

    async fn on_pending(&self, event: OutboxPendingEvent) {
        // tenant-source: the scope of the enqueue that published this event.
        let ctx = RequestContext::new_without_auth(event.tenant_id, event.namespace);
        if let Some(relay) = self.ensure_relay(&ctx, &event.destination_node_id).await {
            relay.wake();
        }
    }

    /// A destination was seen reachable: make its deferred messages due and wake its relays.
    async fn on_reachable(&self, node_id: &str) {
        let now = self.clock.now_ms();
        {
            let mut last = self.last_expedite_ms.lock().expect("debounce map poisoned");
            let min = EXPEDITE_MIN_INTERVAL.as_millis() as i64;
            if last
                .get(node_id)
                .is_some_and(|&t| now.saturating_sub(t) < min)
            {
                return;
            }
            last.insert(node_id.to_string(), now);
        }
        if let Err(e) = self.expedite_matching(|key| key.destination == node_id).await {
            tracing::warn!(error = %e, node_id, "outbox: expedite failed");
        }
    }

    /// Expedites the relays whose key passes `keep`: their deferred messages become due now and
    /// the relay is released from its hold and woken.
    async fn expedite_matching(
        &self,
        keep: impl Fn(&RelayKey) -> bool,
    ) -> Result<u64, OutboxServiceError> {
        let targets: Vec<(Arc<dyn Channel>, Arc<OutboxRelay>)> = self
            .relays
            .lock()
            .expect("relay map poisoned")
            .iter()
            .filter(|(key, _)| keep(key))
            .map(|(_, e)| (e.channel.clone(), e.relay.clone()))
            .collect();
        let mut moved = 0;
        for (channel, relay) in targets {
            moved += channel.expedite().await.map_err(backend)?;
            relay.release_hold();
            relay.wake();
        }
        metrics::counter!("plexspaces_outbox_expedited_total").increment(moved);
        Ok(moved)
    }

    /// Seed relays from the database, then retire relays whose channel stayed empty.
    async fn sweep(&self) {
        let limit = self.max_destinations.min(u32::MAX as usize) as u32;
        match self
            .repository
            .pending_channels(OUTBOX_CHANNEL_PREFIX, limit)
            .await
        {
            Ok(due) => {
                let due_keys: std::collections::HashSet<RelayKey> = due
                    .iter()
                    .filter_map(|found| {
                        let destination = found.channel_name.strip_prefix(OUTBOX_CHANNEL_PREFIX)?;
                        Some(RelayKey {
                            tenant: found.tenant_id.clone(),
                            namespace: found.namespace.clone(),
                            destination: destination.to_string(),
                        })
                    })
                    .collect();
                for key in &due_keys {
                    // tenant-source: the scope stored on the pending channel row.
                    let ctx =
                        RequestContext::new_without_auth(key.tenant.clone(), key.namespace.clone());
                    let mut relay = self.ensure_relay(&ctx, &key.destination).await;
                    if relay.is_none() && self.evict_one_without_due_work(&due_keys) {
                        relay = self.ensure_relay(&ctx, &key.destination).await;
                    }
                    if let Some(relay) = relay {
                        relay.wake();
                    }
                }
            }
            Err(e) => tracing::warn!(error = %e, "outbox: sweep failed"),
        }
        self.retire_idle().await;
    }

    /// At the relay cap, frees a slot held by a destination with nothing deliverable now (for
    /// example one whose messages are all backed off), so due work is never starved by idle
    /// relays. Its deferred messages are picked up again by a later sweep once they are due.
    fn evict_one_without_due_work(&self, due: &std::collections::HashSet<RelayKey>) -> bool {
        let mut relays = self.relays.lock().expect("relay map poisoned");
        let Some(key) = relays.keys().find(|k| !due.contains(*k)).cloned() else {
            return false;
        };
        if let Some(entry) = relays.remove(&key) {
            self.stop_entry(key, entry);
        }
        true
    }

    async fn retire_idle(&self) {
        let channels: Vec<(RelayKey, Arc<dyn Channel>)> = self
            .relays
            .lock()
            .expect("relay map poisoned")
            .iter()
            .map(|(k, e)| (k.clone(), e.channel.clone()))
            .collect();
        for (key, channel) in channels {
            let empty = matches!(channel.get_stats().await, Ok(s) if s.messages_pending == 0);
            let mut relays = self.relays.lock().expect("relay map poisoned");
            let Some(entry) = relays.get_mut(&key) else {
                continue;
            };
            entry.empty_ticks = if empty { entry.empty_ticks + 1 } else { 0 };
            if entry.empty_ticks >= RETIRE_AFTER_IDLE_TICKS {
                if let Some(entry) = relays.remove(&key) {
                    self.stop_entry(key, entry);
                }
            }
        }
    }

    /// Signals the relay of `entry` to stop and keeps its task, so a later start for `key` can
    /// wait for it. Finished tasks of other keys are dropped here, which bounds the map.
    fn stop_entry(&self, key: RelayKey, entry: Entry) {
        entry.relay.stop();
        let mut stopping = self.stopping.lock().expect("stopping map poisoned");
        stopping.retain(|_, task| !task.is_finished());
        stopping.insert(key, entry.task);
    }
}

fn backend(e: ChannelError) -> OutboxServiceError {
    OutboxServiceError::Backend(e.to_string())
}

#[async_trait]
impl OutboxService for OutboxRelayService {
    async fn enqueue(
        &self,
        ctx: &RequestContext,
        destination_node_id: &str,
        message: Message,
    ) -> Result<String, OutboxServiceError> {
        if self.inner.stopped.load(Ordering::Acquire) {
            return Err(OutboxServiceError::Backend(
                "the outbox is shut down".to_string(),
            ));
        }
        if destination_node_id.is_empty() {
            return Err(OutboxServiceError::UnknownDestination(String::new()));
        }
        if ctx.tenant_id().is_empty() {
            return Err(OutboxServiceError::ScopeInvalid("empty tenant".to_string()));
        }
        let channel = self
            .inner
            .open_channel(ctx, destination_node_id)
            .await
            .map_err(backend)?;
        let id = channel.send(message).await.map_err(backend)?;
        metrics::counter!(
            "plexspaces_outbox_enqueued_total",
            "tenant_id" => ctx.tenant_id().to_string(), "namespace" => ctx.namespace().to_string()
        )
        .increment(1);
        if let Some(relay) = self.inner.ensure_relay(ctx, destination_node_id).await {
            relay.wake();
        }
        let event = OutboxPendingEvent {
            destination_node_id: destination_node_id.to_string(),
            tenant_id: ctx.tenant_id().to_string(),
            namespace: ctx.namespace().to_string(),
        };
        if let Err(e) = self.inner.bus.publish_system(&event).await {
            tracing::debug!(error = %e, "outbox: pending event not published");
        }
        Ok(id)
    }

    async fn expedite(&self, destination_node_id: &str) -> Result<u64, OutboxServiceError> {
        self.inner
            .expedite_matching(|key| key.destination == destination_node_id)
            .await
    }

    async fn expedite_all(&self) -> Result<u64, OutboxServiceError> {
        self.inner.expedite_matching(|_| true).await
    }

    async fn backlog(
        &self,
        ctx: &RequestContext,
        destination_node_id: &str,
    ) -> Result<u64, OutboxServiceError> {
        let key = RelayKey {
            tenant: ctx.tenant_id().to_string(),
            namespace: ctx.namespace().to_string(),
            destination: destination_node_id.to_string(),
        };
        let relay = self
            .inner
            .relays
            .lock()
            .expect("relay map poisoned")
            .get(&key)
            .map(|e| e.channel.clone());
        let Some(channel) = relay else {
            return Ok(0);
        };
        let stats = channel.get_stats().await.map_err(backend)?;
        // Stored rows include the ones a relay has claimed, so nothing is added for in flight.
        Ok(stats.messages_pending)
    }

    async fn status(&self, ctx: &RequestContext) -> Result<OutboxStatus, OutboxServiceError> {
        let (scoped, active) = {
            let relays = self.inner.relays.lock().expect("relay map poisoned");
            let scoped: Vec<(Arc<dyn Channel>, u32)> = relays
                .iter()
                .filter(|(k, _)| k.tenant == ctx.tenant_id() && k.namespace == ctx.namespace())
                .map(|(_, e)| (e.channel.clone(), e.relay.limiter().in_flight()))
                .collect();
            let active = scoped.len() as u32;
            (scoped, active)
        };
        let mut status = OutboxStatus {
            active_destinations: active,
            ..Default::default()
        };
        for (channel, in_flight) in scoped {
            let stats = channel.get_stats().await.map_err(backend)?;
            status.pending_count += stats.messages_pending;
            status.in_flight_count += u64::from(in_flight);
            status.dead_letter_count += stats
                .backend_stats
                .get("dead_lettered")
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(0);
        }
        Ok(status)
    }

    async fn shutdown(&self, timeout: Duration) {
        self.inner.stopped.store(true, Ordering::Release);
        self.inner.stop.send_replace(true);
        let supervisor = self.supervisor.lock().expect("supervisor poisoned").take();
        let tasks: Vec<JoinHandle<()>> = {
            let mut relays = self.inner.relays.lock().expect("relay map poisoned");
            relays
                .drain()
                .map(|(_, e)| {
                    e.relay.stop();
                    e.task
                })
                .collect()
        };
        let settle = async {
            if let Some(s) = supervisor {
                let _ = s.await;
            }
            for t in tasks {
                let _ = t.await;
            }
        };
        if tokio::time::timeout(timeout, settle).await.is_err() {
            tracing::warn!("outbox: relays did not settle within the shutdown timeout");
        }
    }
}

#[cfg(all(test, feature = "channel-service", feature = "sqlite-backend"))]
mod tests {
    use super::*;
    use crate::outbox::outbox_relay::DeliveryError;
    use crate::{ChannelServiceImpl, SqlChannelRepository};
    use plexspaces_common::ManualClock;
    use plexspaces_proto::common::v1::RetryPolicy;
    use plexspaces_proto::events::v1::NodeReachableSource;
    use std::sync::atomic::AtomicU64;
    use tokio::sync::mpsc;

    /// Long enough to outlive any clock advance in these tests, so a deferral ends only through
    /// an expedite.
    const DAY: i64 = 86_400;

    /// Records each delivery attempt as `(destination, message id)`; fails the first
    /// `failures` attempts transiently.
    struct Recorder {
        destination: String,
        attempts: mpsc::UnboundedSender<(String, String)>,
        failures: AtomicU64,
    }

    #[async_trait]
    impl MessageDelivery for Recorder {
        async fn deliver(&self, message: &Message) -> Result<(), DeliveryError> {
            self.attempts
                .send((self.destination.clone(), message.id.clone()))
                .ok();
            let failed = self
                .failures
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                .is_ok();
            if failed {
                Err(DeliveryError::Transient("destination down".to_string()))
            } else {
                Ok(())
            }
        }
    }

    struct Fixture {
        service: Arc<OutboxRelayService>,
        repository: Arc<SqlChannelRepository>,
        bus: Arc<EventBus>,
        clock: Arc<ManualClock>,
        attempts: mpsc::UnboundedReceiver<(String, String)>,
    }

    fn ctx() -> RequestContext {
        RequestContext::new_without_auth("tenant".to_string(), "ns".to_string())
    }

    fn message(id: &str) -> Message {
        Message {
            id: id.to_string(),
            payload: b"x".to_vec(),
            ..Default::default()
        }
    }

    fn config(max_destinations: u32) -> OutboxRuntimeConfig {
        let day = prost_types::Duration {
            seconds: DAY,
            nanos: 0,
        };
        OutboxRuntimeConfig {
            enabled: true,
            // The supervisor's own ticks are not under test: sweeps are driven by hand.
            poll_interval_ms: 3_600_000,
            max_destinations,
            retry_policy: Some(RetryPolicy {
                max_attempts: 5,
                backoff_multiplier: 1.0,
                initial_delay: Some(day.clone()),
                max_delay: Some(day),
                jitter_ratio: 0.0,
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    async fn fixture(max_destinations: u32, failures: u64) -> Fixture {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        let clock = Arc::new(ManualClock::new());
        let repository = Arc::new(
            SqlChannelRepository::from_sqlite_pool(pool)
                .await
                .unwrap()
                .with_clock(clock.clone()),
        );
        let bus = Arc::new(EventBus::new(Arc::new(ChannelServiceImpl::new())));
        let (tx, attempts) = mpsc::unbounded_channel();
        let failures = Arc::new(AtomicU64::new(failures));
        let delivery: DeliveryFactory = Arc::new(move |_, destination| {
            Arc::new(Recorder {
                destination: destination.to_string(),
                attempts: tx.clone(),
                failures: AtomicU64::new(failures.load(Ordering::SeqCst)),
            })
        });
        let service = OutboxRelayService::start(
            &config(max_destinations),
            repository.clone(),
            bus.clone(),
            delivery,
            clock.clone(),
        )
        .await
        .unwrap();
        Fixture {
            service,
            repository,
            bus,
            clock,
            attempts,
        }
    }

    async fn next_attempt(f: &mut Fixture) -> (String, String) {
        tokio::time::timeout(Duration::from_secs(30), f.attempts.recv())
            .await
            .expect("no delivery attempt")
            .expect("recorder dropped")
    }

    async fn sweeps_until(f: &Fixture, mut done: impl FnMut() -> bool) {
        for _ in 0..200 {
            if done() {
                return;
            }
            f.service.inner.sweep().await;
            tokio::task::yield_now().await;
        }
        panic!("condition not reached within 200 sweeps");
    }

    #[tokio::test]
    async fn an_enqueued_message_is_delivered_and_its_idle_relay_retires() {
        let mut f = fixture(8, 0).await;
        let id = f
            .service
            .enqueue(&ctx(), "node-b", message("m1"))
            .await
            .unwrap();
        assert_eq!(next_attempt(&mut f).await, ("node-b".to_string(), id));
        assert_eq!(f.service.active_destinations(), 1);
        sweeps_until(&f, || f.service.active_destinations() == 0).await;
    }

    #[tokio::test]
    async fn a_reachability_event_redelivers_a_backed_off_message() {
        let mut f = fixture(8, 1).await;
        f.service
            .enqueue(&ctx(), "node-b", message("m1"))
            .await
            .unwrap();
        assert_eq!(
            next_attempt(&mut f).await.1,
            "m1",
            "first attempt fails and backs off a day"
        );

        // Each round is a fresh event; the clock step lets it pass the debounce. The nack may not
        // have settled when a round runs (a claimed message is not expedited), so rounds repeat
        // until the redelivery arrives; the backoff outlasts every clock step.
        let event = NodeReachableEvent {
            node_id: "node-b".to_string(),
            source: NodeReachableSource::NodeReachableSourceSwimProbe as i32,
            observed_at: None,
        };
        for _ in 0..30 {
            f.bus.publish_system(&event).await.unwrap();
            f.clock.advance(EXPEDITE_MIN_INTERVAL * 2);
            if let Ok(Some(attempt)) =
                tokio::time::timeout(Duration::from_secs(1), f.attempts.recv()).await
            {
                assert_eq!(attempt.1, "m1");
                return;
            }
        }
        panic!("the backed-off message was never redelivered");
    }

    #[tokio::test]
    async fn expedite_skips_other_destinations_and_reports_how_many_moved() {
        let mut f = fixture(8, 2).await;
        f.service
            .enqueue(&ctx(), "node-b", message("m1"))
            .await
            .unwrap();
        next_attempt(&mut f).await;
        let mut moved = 0;
        for _ in 0..200 {
            assert_eq!(
                f.service.expedite("node-c").await.unwrap(),
                0,
                "no relay for node-c"
            );
            moved = f.service.expedite("node-b").await.unwrap();
            if moved > 0 {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(moved, 1);
    }

    #[tokio::test]
    async fn expedite_all_moves_the_deferred_messages_of_every_destination() {
        let mut f = fixture(8, 2).await;
        for destination in ["node-b", "node-c"] {
            f.service
                .enqueue(&ctx(), destination, message("m"))
                .await
                .unwrap();
            next_attempt(&mut f).await;
        }
        let mut moved = 0;
        for _ in 0..400 {
            moved += f.service.expedite_all().await.unwrap();
            if moved >= 2 {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(moved, 2, "one deferred message per destination");
    }

    #[tokio::test]
    async fn the_destination_cap_bounds_relays_but_never_an_enqueue() {
        let mut f = fixture(1, 0).await;
        f.service
            .enqueue(&ctx(), "node-a", message("a1"))
            .await
            .unwrap();
        f.service
            .enqueue(&ctx(), "node-b", message("b1"))
            .await
            .unwrap();
        assert_eq!(
            f.service.active_destinations(),
            1,
            "second destination has no relay yet"
        );
        let mut delivered = std::collections::BTreeSet::new();
        delivered.insert(next_attempt(&mut f).await.1);
        // The idle relay retires after a few sweeps and frees the slot for the overflow.
        for _ in 0..200 {
            f.service.inner.sweep().await;
            tokio::task::yield_now().await;
            while let Ok(attempt) = f.attempts.try_recv() {
                delivered.insert(attempt.1);
            }
            if delivered.len() == 2 {
                return;
            }
        }
        panic!("the overflow destination was never delivered: {delivered:?}");
    }

    #[tokio::test]
    async fn a_relay_with_nothing_due_gives_up_its_slot_to_a_destination_that_has_work() {
        let mut f = fixture(1, 1).await;
        f.service
            .enqueue(&ctx(), "node-a", message("a1"))
            .await
            .unwrap();
        assert_eq!(
            next_attempt(&mut f).await.1,
            "a1",
            "node-a fails and backs off a day"
        );
        let channel = f
            .repository
            .get_or_create_with_claim(&ctx(), "outbox/node-b", f.service.inner.claim)
            .await
            .unwrap();
        channel.send(message("b1")).await.unwrap();
        for _ in 0..200 {
            f.service.inner.sweep().await;
            tokio::task::yield_now().await;
            if let Ok(attempt) = f.attempts.try_recv() {
                assert_eq!(attempt, ("node-b".to_string(), "b1".to_string()));
                return;
            }
        }
        panic!("node-b starved behind the idle relay of node-a");
    }

    #[tokio::test]
    async fn a_retired_relay_is_awaited_before_its_destination_starts_again() {
        let mut f = fixture(8, 0).await;
        f.service.enqueue(&ctx(), "node-b", message("m1")).await.unwrap();
        next_attempt(&mut f).await;
        sweeps_until(&f, || f.service.active_destinations() == 0).await;
        let key = RelayKey {
            tenant: ctx().tenant_id().to_string(),
            namespace: ctx().namespace().to_string(),
            destination: "node-b".to_string(),
        };
        assert!(
            f.service.inner.stopping.lock().unwrap().contains_key(&key),
            "the retired relay's task is kept for its successor"
        );

        let id = f.service.enqueue(&ctx(), "node-b", message("m2")).await.unwrap();
        assert!(
            !f.service.inner.stopping.lock().unwrap().contains_key(&key),
            "the successor took over the predecessor's task"
        );
        assert_eq!(next_attempt(&mut f).await, ("node-b".to_string(), id));
    }

    #[tokio::test]
    async fn rows_found_in_the_database_are_delivered_without_any_enqueue() {
        let mut f = fixture(8, 0).await;
        let channel = f
            .repository
            .get_or_create_with_claim(&ctx(), "outbox/node-z", f.service.inner.claim)
            .await
            .unwrap();
        channel.send(message("left-over")).await.unwrap();
        f.service.inner.sweep().await;
        assert_eq!(
            next_attempt(&mut f).await,
            ("node-z".to_string(), "left-over".to_string())
        );
    }

    #[tokio::test]
    async fn status_reports_the_callers_scope_and_shutdown_refuses_enqueues() {
        let mut f = fixture(8, 0).await;
        f.service
            .enqueue(&ctx(), "node-b", message("m1"))
            .await
            .unwrap();
        next_attempt(&mut f).await;
        let other = RequestContext::new_without_auth("other".to_string(), "ns".to_string());
        assert_eq!(f.service.status(&other).await.unwrap().pending_count, 0);
        assert_eq!(
            f.service.status(&ctx()).await.unwrap().active_destinations,
            1
        );

        f.service.shutdown(Duration::from_secs(30)).await;
        assert_eq!(f.service.active_destinations(), 0);
        let err = f
            .service
            .enqueue(&ctx(), "node-b", message("m2"))
            .await
            .unwrap_err();
        assert!(matches!(err, OutboxServiceError::Backend(_)));
    }

    #[tokio::test]
    async fn backlog_counts_one_destination_in_the_callers_scope() {
        // The first delivery fails, so the message stays stored (claimed or backed off).
        let mut f = fixture(8, 1).await;
        f.service
            .enqueue(&ctx(), "node-b", message("m1"))
            .await
            .unwrap();
        next_attempt(&mut f).await;
        let other = RequestContext::new_without_auth("other".to_string(), "ns".to_string());

        assert_eq!(f.service.backlog(&ctx(), "node-b").await.unwrap(), 1);
        assert_eq!(f.service.backlog(&ctx(), "node-z").await.unwrap(), 0);
        assert_eq!(f.service.backlog(&other, "node-b").await.unwrap(), 0);
    }

    #[tokio::test]
    async fn enqueue_validates_destination_and_tenant() {
        let f = fixture(8, 0).await;
        let empty_tenant = RequestContext::new_without_auth(String::new(), "ns".to_string());
        assert!(matches!(
            f.service.enqueue(&ctx(), "", message("m")).await,
            Err(OutboxServiceError::UnknownDestination(_))
        ));
        assert!(matches!(
            f.service
                .enqueue(&empty_tenant, "node-b", message("m"))
                .await,
            Err(OutboxServiceError::ScopeInvalid(_))
        ));
    }
}
