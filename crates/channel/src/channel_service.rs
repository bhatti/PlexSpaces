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

//! `ChannelServiceImpl` — the node-wide implementation of
//! `plexspaces_common::channel_service::ChannelService` on top of the `Channel` trait, so any provider
//! (InMemory, SQL, Redis, …) can back actor and WASM messaging.
//!
//! Bridges the high-level `ChannelService` trait (used by ActorContext, WASM host, etc.)
//! with the low-level `Channel` trait (pluggable transports defined in this crate).
//!
//! ```text
//! ActorContext / WASM HostFunctions   (each call carries the caller's RequestContext)
//!         │
//!         ▼
//! ChannelServiceImpl  ◄── plexspaces_common::channel_service::ChannelService
//!         │  registry: tenant → namespace → channel name → channel
//!         ▼
//! Arc<dyn Channel>    ◄── InMemoryChannel | SqlChannel | RedisChannel | …
//! ```
//!
//! ## Tenant isolation
//! One service serves every tenant of the node. Each call derives the
//! [`ChannelScope`] (tenant + namespace) from its `RequestContext` and addresses the channel
//! `(scope, name)`. The factory receives the scope, so every backend resource is named under
//! it. Two tenants using the same channel name therefore never share a queue, topic or row.
//! A request without a tenant id is rejected with [`ChannelError::InvalidConfiguration`]: an
//! empty tenant would be a scope shared by every caller that forgot to set one.
//!
//! ## Channel lifecycle
//! * **Created lazily** on first use of `(scope, name)` by the factory (default: bounded
//!   at-most-once InMemory). `receive_from_queue` consumes: it acknowledges the message it
//!   hands out, because the trait has no acknowledgement of its own.
//! * **Bounded queues**: a default channel holds at most [`DEFAULT_CHANNEL_CAPACITY`]
//!   unsettled messages. A sender at capacity waits (backpressure) until a receiver frees a
//!   slot, for at most [`DEFAULT_SEND_TIMEOUT`], then fails with [`ChannelError::Timeout`].
//!   Both limits are overridden with [`ChannelServiceImpl::with_channel_limits`].
//! * **Bounded topics**: every subscriber has a fixed-size buffer. A subscriber that falls
//!   behind by more than that buffer is *disconnected* (its stream ends); it never makes
//!   memory grow and never blocks publishers. Subscribers re-subscribe to resume.
//! * **Bounded per scope and per node**: a guest chooses its channel names, so it must not
//!   be able to use up the registry for everybody. A `(tenant, namespace)` scope holds at most
//!   [`DEFAULT_MAX_CHANNELS_PER_SCOPE`] channels and the whole registry at most
//!   [`DEFAULT_MAX_CHANNELS`]. At either bound, creating a channel first evicts one *idle*
//!   channel (no caller or subscription holds it and it holds no messages), the scope's own
//!   first, and only a scope that is below its own quota may evict another scope's idle
//!   channel. If nothing is idle, creation fails with [`ChannelError::ChannelFull`].
//! * **Bounded messages**: a message larger than [`DEFAULT_MAX_MESSAGE_BYTES`] (encoded size,
//!   including metadata) is rejected with [`ChannelErrorCode::ChannelErrorPayloadTooLarge`].
//! * **Closed** when evicted and on [`ChannelService::shutdown`] (node shutdown), which closes
//!   every channel, empties the registry and makes every later call fail with
//!   [`ChannelError::ChannelClosed`] instead of silently reopening channels.
//!
//! ## Worst-case memory
//! In-memory queues hold at most `capacity × max message bytes` each, so the ceiling of one
//! scope is `scope quota × capacity × max message bytes` and of the node
//! `max channels × capacity × max message bytes`. The defaults (1 000 × 10 000 × 1 MiB per
//! scope) are a safety net against unbounded growth, not a sizing recommendation: a
//! deployment that hosts untrusted guests should lower the capacity, the scope quota and the
//! message size with the builder methods so that the product fits its memory budget.
//!
//! ## Locking
//! The registry is behind a *synchronous* lock that is only ever held for map operations. No
//! backend call (creating, closing or querying a channel) runs under it, which the compiler
//! enforces: a `std` lock guard is not `Send`, so holding one across an `.await` inside these
//! `async_trait` futures would not compile. Eviction therefore costs a bounded in-memory scan
//! (the scope's channels, at most its quota; the whole registry only when it is full and the
//! scope has nothing idle) and never a backend round trip.

use crate::{capabilities, Channel, ChannelError, ChannelResult, ChannelScope, InMemoryChannel};
use async_trait::async_trait;
use futures::stream::BoxStream;
use futures::StreamExt;
use plexspaces_common::channel_service::{ChannelService, ChannelServiceError};
use plexspaces_common::{RequestContext, RequestContextExt};
use plexspaces_proto::channel::v1::{
    channel_config, ChannelConfig, ChannelErrorCode, ChannelProvider, DeliveryGuarantee,
    InMemoryConfig,
};
use plexspaces_proto::common::v1::Message;
use prost::Message as _;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::Duration;

/// Default upper bound on the number of channels one service keeps open.
pub const DEFAULT_MAX_CHANNELS: usize = 10_000;

/// Default upper bound on the number of channels one `(tenant, namespace)` scope keeps open.
pub const DEFAULT_MAX_CHANNELS_PER_SCOPE: usize = 1_000;

/// Default upper bound on the encoded size of one message: 1 MiB.
pub const DEFAULT_MAX_MESSAGE_BYTES: usize = 1024 * 1024;

/// Default number of unsettled messages one default (InMemory) channel holds.
pub const DEFAULT_CHANNEL_CAPACITY: u64 = 10_000;

/// Default time a sender waits for room in a full default (InMemory) channel.
pub const DEFAULT_SEND_TIMEOUT: Duration = Duration::from_secs(5);

/// Queue limits of the channels the default provider builds.
#[derive(Debug, Clone, Copy)]
struct ChannelLimits {
    capacity: u64,
    send_timeout: Duration,
}

/// Where new channels come from.
enum Provider {
    /// Bounded in-memory channels with the service's [`ChannelLimits`].
    InMemory,
    /// A caller-supplied factory, which owns the limits of its channels.
    Custom(ChannelFactory),
}

/// Factory that builds the backend [`Channel`] named `name` in `scope`.
pub type ChannelFactory = Box<
    dyn Fn(
            &ChannelScope,
            &str,
        ) -> futures::future::BoxFuture<'static, Result<Arc<dyn Channel>, ChannelError>>
        + Send
        + Sync,
>;

/// A registered channel plus what eviction needs to know about it without asking the backend.
struct Entry {
    channel: Arc<dyn Channel>,
    /// Messages this service queued and has not yet handed out. Only meaningful for channels
    /// that lose their messages when dropped (not `durable`): it is what makes an idle check a
    /// local read instead of a backend `get_stats` round trip.
    queued: AtomicU64,
    /// Messages survive the handle (SQL, Redis, …), so closing an idle handle loses nothing
    /// whatever `queued` says.
    durable: bool,
}

impl Entry {
    fn new(channel: Arc<dyn Channel>) -> Self {
        let provider = ChannelProvider::try_from(channel.get_config().provider)
            .unwrap_or(ChannelProvider::ChannelProviderInMemory);
        Self {
            durable: capabilities(provider).durable,
            channel,
            queued: AtomicU64::new(0),
        }
    }

    fn enqueued(&self) {
        self.queued.fetch_add(1, Ordering::AcqRel);
    }

    fn dequeued(&self) {
        // Saturating: messages sent by another process (shared durable backend) are received
        // here without having been counted.
        let _ = self
            .queued
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                Some(n.saturating_sub(1))
            });
    }

    /// `entry` is the registry's own `Arc`: a count of one means no caller, subscription
    /// stream or `channel_in_scope` holder has a clone. Called under the registry lock, which
    /// every clone is taken under, so the answer cannot change before the entry is removed.
    fn is_idle(entry: &Arc<Self>) -> bool {
        Arc::strong_count(entry) == 1
            && Arc::strong_count(&entry.channel) == 1
            && (entry.durable || entry.queued.load(Ordering::Acquire) == 0)
    }
}

/// Channels of one namespace by name.
type NamedEntries = HashMap<String, Arc<Entry>>;

/// Open channels, indexed `tenant → namespace → name` so that lookups borrow the context's
/// strings instead of allocating a key per call.
#[derive(Default)]
struct Registry {
    scopes: HashMap<String, HashMap<String, NamedEntries>>,
    len: usize,
    /// Set by `shutdown`; no channel is created afterwards.
    closed: bool,
}

impl Registry {
    fn get(&self, tenant: &str, namespace: &str, name: &str) -> Option<&Arc<Entry>> {
        self.scopes.get(tenant)?.get(namespace)?.get(name)
    }

    fn scope_len(&self, tenant: &str, namespace: &str) -> usize {
        self.scopes
            .get(tenant)
            .and_then(|namespaces| namespaces.get(namespace))
            .map_or(0, HashMap::len)
    }

    fn insert(&mut self, scope: &ChannelScope, name: &str, entry: Arc<Entry>) {
        self.scopes
            .entry(scope.tenant_id().to_string())
            .or_default()
            .entry(scope.namespace().to_string())
            .or_default()
            .insert(name.to_string(), entry);
        self.len += 1;
    }

    fn remove(&mut self, tenant: &str, namespace: &str, name: &str) -> Option<Arc<Entry>> {
        let namespaces = self.scopes.get_mut(tenant)?;
        let names = namespaces.get_mut(namespace)?;
        let removed = names.remove(name)?;
        self.len -= 1;
        if names.is_empty() {
            namespaces.remove(namespace);
            if namespaces.is_empty() {
                self.scopes.remove(tenant);
            }
        }
        Some(removed)
    }

    /// Removes one idle channel of the scope; work is bounded by the scope's quota.
    fn take_idle_in_scope(&mut self, tenant: &str, namespace: &str) -> Option<Arc<Entry>> {
        let victim = self
            .scopes
            .get(tenant)?
            .get(namespace)?
            .iter()
            .find(|(_, entry)| Entry::is_idle(entry))
            .map(|(name, _)| name.clone())?;
        self.remove(tenant, namespace, &victim)
    }

    /// Removes one idle channel of any scope; work is bounded by the registry's bound.
    fn take_idle_anywhere(&mut self) -> Option<Arc<Entry>> {
        let (tenant, namespace, name) = self.scopes.iter().find_map(|(tenant, namespaces)| {
            namespaces.iter().find_map(|(namespace, names)| {
                names
                    .iter()
                    .find(|(_, entry)| Entry::is_idle(entry))
                    .map(|(name, _)| (tenant.clone(), namespace.clone(), name.clone()))
            })
        })?;
        self.remove(&tenant, &namespace, &name)
    }
}

/// Outcome of an admission check for a channel that is not registered yet.
enum Admission {
    /// Another task registered the channel meanwhile.
    Existing(Arc<Entry>),
    /// The scope and the registry have room (after evicting what was pushed to `evicted`).
    Room,
}

/// `ChannelServiceImpl` — registry of the named channels of every scope of a node, backed by
/// pluggable transports. See the module documentation for isolation and lifecycle rules.
///
/// # Examples
/// ```rust,no_run
/// # use plexspaces_channel::{Channel, ChannelServiceImpl, InMemoryChannel};
/// # use plexspaces_proto::channel::v1::ChannelConfig;
/// # use std::sync::Arc;
/// // InMemory (default; bounded, ideal for single-node and testing)
/// let svc = ChannelServiceImpl::new();
///
/// // Smaller queues with a short backpressure window, 100 channels per tenant namespace and
/// // 64 KiB messages
/// let svc = ChannelServiceImpl::new()
///     .with_channel_limits(100, std::time::Duration::from_secs(1))
///     .with_scope_quota(100)
///     .with_max_message_bytes(64 * 1024);
///
/// // Custom provider: every channel is built inside the scope of the calling request
/// let svc = ChannelServiceImpl::new_with_provider(Box::new(|scope, name| {
///     let (scope, name) = (scope.clone(), name.to_string());
///     Box::pin(async move {
///         let config = ChannelConfig { name, ..Default::default() };
///         let channel = InMemoryChannel::new(&scope, config).await?;
///         Ok(Arc::new(channel) as Arc<dyn Channel>)
///     })
/// }));
/// ```
pub struct ChannelServiceImpl {
    channels: RwLock<Registry>,
    provider: Provider,
    limits: ChannelLimits,
    max_channels: usize,
    scope_quota: usize,
    max_message_bytes: usize,
}

impl Default for ChannelServiceImpl {
    fn default() -> Self {
        Self::new()
    }
}

impl ChannelServiceImpl {
    /// Create a service with the default provider: bounded at-most-once InMemory channels
    /// ([`DEFAULT_CHANNEL_CAPACITY`], [`DEFAULT_SEND_TIMEOUT`]).
    pub fn new() -> Self {
        Self::with_provider(Provider::InMemory)
    }

    /// Create a service with a custom factory that builds the backend channel for a given
    /// scope and name. The factory decides the limits of the channels it builds.
    pub fn new_with_provider(factory: ChannelFactory) -> Self {
        Self::with_provider(Provider::Custom(factory))
    }

    fn with_provider(provider: Provider) -> Self {
        Self {
            channels: RwLock::new(Registry::default()),
            provider,
            limits: ChannelLimits {
                capacity: DEFAULT_CHANNEL_CAPACITY,
                send_timeout: DEFAULT_SEND_TIMEOUT,
            },
            max_channels: DEFAULT_MAX_CHANNELS,
            scope_quota: DEFAULT_MAX_CHANNELS_PER_SCOPE,
            max_message_bytes: DEFAULT_MAX_MESSAGE_BYTES,
        }
    }

    /// Override the per-channel capacity and send timeout of the default provider. A sender
    /// that finds a channel holding `capacity` unsettled messages waits up to `send_timeout`
    /// for a receiver, then fails with [`ChannelError::Timeout`]. A capacity of zero is
    /// raised to one: queues are never unbounded.
    pub fn with_channel_limits(mut self, capacity: u64, send_timeout: Duration) -> Self {
        self.limits = ChannelLimits {
            capacity: capacity.max(1),
            send_timeout,
        };
        self
    }

    /// Bound the number of open channels (see the module documentation for what happens at
    /// the bound). A bound of zero is raised to one.
    pub fn with_max_channels(mut self, max_channels: usize) -> Self {
        self.max_channels = max_channels.max(1);
        self
    }

    /// Bound the number of channels one `(tenant, namespace)` scope keeps open, so that a
    /// guest inventing channel names cannot use up the registry of the other scopes. A bound
    /// of zero is raised to one.
    pub fn with_scope_quota(mut self, scope_quota: usize) -> Self {
        self.scope_quota = scope_quota.max(1);
        self
    }

    /// Bound the encoded size of one sent or published message. A bound of zero is raised to
    /// one.
    pub fn with_max_message_bytes(mut self, max_message_bytes: usize) -> Self {
        self.max_message_bytes = max_message_bytes.max(1);
        self
    }

    async fn build(&self, scope: &ChannelScope, name: &str) -> ChannelResult<Arc<dyn Channel>> {
        match &self.provider {
            Provider::Custom(factory) => factory(scope, name).await,
            Provider::InMemory => {
                let config = ChannelConfig {
                    name: name.to_string(),
                    provider: ChannelProvider::ChannelProviderInMemory as i32,
                    capacity: self.limits.capacity,
                    delivery: DeliveryGuarantee::DeliveryGuaranteeAtMostOnce as i32,
                    backend_config: Some(channel_config::BackendConfig::InMemory(InMemoryConfig {
                        send_timeout: Some(prost_types::Duration {
                            seconds: self.limits.send_timeout.as_secs() as i64,
                            nanos: self.limits.send_timeout.subsec_nanos() as i32,
                        }),
                        ..Default::default()
                    })),
                    ..Default::default()
                };
                Ok(Arc::new(InMemoryChannel::new(scope, config).await?))
            }
        }
    }

    // A poisoned lock only means another task panicked between two map operations, each of
    // which leaves the registry consistent, so the data is still usable.
    fn read(&self) -> RwLockReadGuard<'_, Registry> {
        self.channels.read().unwrap_or_else(|e| e.into_inner())
    }

    fn write(&self) -> RwLockWriteGuard<'_, Registry> {
        self.channels.write().unwrap_or_else(|e| e.into_inner())
    }

    /// Number of channels currently open across all scopes.
    pub fn channel_count(&self) -> usize {
        self.read().len
    }

    /// Get or lazily create the channel `name` of `scope`.
    ///
    /// Used by node components that serve a scope of their own (for example the scheduler's
    /// task router) rather than a request's. The returned handle keeps the channel from being
    /// evicted for as long as it is held.
    ///
    /// # Errors
    /// The factory's error, [`ChannelError::ChannelFull`] when the scope or the registry is
    /// full of busy channels, [`ChannelError::ChannelClosed`] after shutdown, or
    /// [`ChannelError::InvalidConfiguration`] for an empty tenant id.
    pub async fn channel_in_scope(
        &self,
        scope: &ChannelScope,
        name: &str,
    ) -> ChannelResult<Arc<dyn Channel>> {
        Ok(self
            .entry(scope.tenant_id(), scope.namespace(), name)
            .await?
            .channel
            .clone())
    }

    async fn entry(&self, tenant: &str, namespace: &str, name: &str) -> ChannelResult<Arc<Entry>> {
        if tenant.is_empty() {
            return Err(ChannelError::InvalidConfiguration(
                "channel operations require a tenant id".to_string(),
            ));
        }
        {
            let registry = self.read();
            if registry.closed {
                return Err(Self::closed());
            }
            if let Some(entry) = registry.get(tenant, namespace, name) {
                return Ok(entry.clone());
            }
        }
        let scope = ChannelScope::new(tenant, namespace);

        // Admission before the factory runs: a rejected name must not cost a backend round
        // trip (for example a table or queue created for a channel that is then dropped).
        let mut evicted = Vec::new();
        let gate = self.admit(&mut self.write(), &scope, name, &mut evicted);
        Self::close_all(evicted).await;
        if let Admission::Existing(entry) = gate? {
            return Ok(entry);
        }

        let built = Arc::new(Entry::new(self.build(&scope, name).await?));

        // Admit again and register in one critical section: other tasks may have filled the
        // scope or created this very channel while the factory ran.
        let mut evicted = Vec::new();
        let outcome = {
            let mut registry = self.write();
            match self.admit(&mut registry, &scope, name, &mut evicted) {
                Ok(Admission::Room) => {
                    registry.insert(&scope, name, built.clone());
                    Ok(None)
                }
                Ok(Admission::Existing(entry)) => Ok(Some(entry)),
                Err(e) => Err(e),
            }
        };
        Self::close_all(evicted).await;
        match outcome {
            Ok(None) => Ok(built),
            // Keep the first and release ours.
            Ok(Some(existing)) => {
                Self::close(&built.channel).await;
                Ok(existing)
            }
            Err(e) => {
                Self::close(&built.channel).await;
                Err(e)
            }
        }
    }

    /// Decides whether `name` of `scope` may be created, pushing the channels that must be
    /// closed to make room onto `evicted` (the caller closes them after releasing the lock).
    fn admit(
        &self,
        registry: &mut Registry,
        scope: &ChannelScope,
        name: &str,
        evicted: &mut Vec<Arc<Entry>>,
    ) -> ChannelResult<Admission> {
        let (tenant, namespace) = (scope.tenant_id(), scope.namespace());
        if registry.closed {
            return Err(Self::closed());
        }
        if let Some(existing) = registry.get(tenant, namespace, name) {
            return Ok(Admission::Existing(existing.clone()));
        }
        if registry.scope_len(tenant, namespace) >= self.scope_quota {
            // At its own quota a scope may only recycle its own channels.
            let Some(idle) = registry.take_idle_in_scope(tenant, namespace) else {
                return Err(ChannelError::ChannelFull(format!(
                    "scope {tenant}/{namespace} holds {} busy channels; cannot open '{name}'",
                    self.scope_quota
                )));
            };
            evicted.push(idle);
        }
        if registry.len >= self.max_channels {
            let idle = registry
                .take_idle_in_scope(tenant, namespace)
                .or_else(|| registry.take_idle_anywhere());
            let Some(idle) = idle else {
                return Err(ChannelError::ChannelFull(format!(
                    "channel registry holds {} busy channels; cannot open '{name}'",
                    self.max_channels
                )));
            };
            evicted.push(idle);
        }
        Ok(Admission::Room)
    }

    fn closed() -> ChannelError {
        ChannelError::ChannelClosed("channel service is shut down".to_string())
    }

    fn check_size(&self, message: &Message) -> Result<(), ChannelServiceError> {
        let size = message.encoded_len();
        if size > self.max_message_bytes {
            return Err(ChannelServiceError::new(
                ChannelErrorCode::ChannelErrorPayloadTooLarge,
                format!(
                    "message of {size} bytes exceeds the limit of {} bytes",
                    self.max_message_bytes
                ),
            ));
        }
        Ok(())
    }

    async fn close_all(entries: Vec<Arc<Entry>>) {
        for entry in entries {
            Self::close(&entry.channel).await;
        }
    }

    async fn close(channel: &Arc<dyn Channel>) {
        if let Err(e) = channel.close().await {
            tracing::warn!(error = %e, "failed to close channel");
        }
    }
}

#[async_trait]
impl ChannelService for ChannelServiceImpl {
    async fn send_to_queue(
        &self,
        ctx: &RequestContext,
        queue_name: &str,
        message: Message,
    ) -> Result<String, ChannelServiceError> {
        self.check_size(&message)?;
        let entry = self
            .entry(ctx.tenant_id(), ctx.namespace(), queue_name)
            .await?;
        let id = entry.channel.send(message).await?;
        entry.enqueued();
        Ok(id)
    }

    async fn publish_to_topic(
        &self,
        ctx: &RequestContext,
        topic_name: &str,
        message: Message,
    ) -> Result<String, ChannelServiceError> {
        self.check_size(&message)?;
        let entry = self
            .entry(ctx.tenant_id(), ctx.namespace(), topic_name)
            .await?;
        // The subscriber count is returned as the "message id"; callers that need an id use
        // `message.id`.
        Ok(entry.channel.publish(message).await?.to_string())
    }

    async fn subscribe_to_topic(
        &self,
        ctx: &RequestContext,
        topic_name: &str,
    ) -> Result<BoxStream<'static, Message>, ChannelServiceError> {
        let entry = self
            .entry(ctx.tenant_id(), ctx.namespace(), topic_name)
            .await?;
        let stream = entry.channel.subscribe(None).await?;
        // The stream keeps its entry referenced, so a subscribed channel is never idle.
        Ok(stream
            .map(move |message| {
                let _keep_open = &entry;
                message
            })
            .boxed())
    }

    async fn receive_from_queue(
        &self,
        ctx: &RequestContext,
        queue_name: &str,
        timeout: Option<Duration>,
    ) -> Result<Option<Message>, ChannelServiceError> {
        let entry = self
            .entry(ctx.tenant_id(), ctx.namespace(), queue_name)
            .await?;
        let received = match timeout {
            // A zero timeout is a poll: never wait for a sender.
            Some(limit) if limit.is_zero() => entry.channel.try_receive(1).await?,
            // A timeout is "nothing arrived", not an error.
            Some(limit) => match tokio::time::timeout(limit, entry.channel.receive(1)).await {
                Ok(Err(ChannelError::Timeout(_))) | Err(_) => return Ok(None),
                Ok(result) => result?,
            },
            None => match entry.channel.receive(1).await {
                Err(ChannelError::Timeout(_)) => return Ok(None),
                result => result?,
            },
        };
        let message = received.into_iter().next();
        if let Some(message) = &message {
            entry.dequeued();
            // The trait has no acknowledgement: a received message is consumed, so settle the
            // claim that claiming backends took (a no-op for at-most-once channels).
            if let Err(e) = entry.channel.ack(&message.id).await {
                tracing::warn!(error = %e, message_id = %message.id, "failed to settle received message");
            }
        }
        Ok(message)
    }

    async fn shutdown(&self) {
        // Mark closed in the same critical section that empties the registry, so no call can
        // register a channel between the two.
        let registry = std::mem::replace(
            &mut *self.write(),
            Registry {
                closed: true,
                ..Registry::default()
            },
        );
        let entries = registry
            .scopes
            .into_values()
            .flat_map(|namespaces| namespaces.into_values())
            .flat_map(|names| names.into_values())
            .collect();
        Self::close_all(entries).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn ctx(tenant: &str, namespace: &str) -> RequestContext {
        RequestContext::new_without_auth(tenant.to_string(), namespace.to_string())
    }

    fn make_msg(payload: &[u8]) -> Message {
        Message {
            id: ulid::Ulid::new().to_string(),
            payload: payload.to_vec(),
            message_type: "test".to_string(),
            ..Default::default()
        }
    }

    async fn receive(
        svc: &ChannelServiceImpl,
        ctx: &RequestContext,
        queue: &str,
    ) -> Option<Message> {
        svc.receive_from_queue(ctx, queue, Some(Duration::from_secs(60)))
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn send_then_receive_round_trips() {
        let (svc, c) = (ChannelServiceImpl::new(), ctx("tenant", "ns"));
        let msg = make_msg(b"hello");
        let id = msg.id.clone();
        svc.send_to_queue(&c, "q1", msg).await.unwrap();
        let got = receive(&svc, &c, "q1").await.expect("message");
        assert_eq!((got.id, got.payload), (id, b"hello".to_vec()));
    }

    #[tokio::test(start_paused = true)]
    async fn receive_timeout_returns_none() {
        let svc = ChannelServiceImpl::new();
        let got = svc
            .receive_from_queue(&ctx("tenant", "ns"), "empty", Some(Duration::from_secs(1)))
            .await
            .unwrap();
        assert!(got.is_none());
    }

    #[tokio::test]
    async fn queues_are_isolated_from_each_other() {
        let (svc, c) = (ChannelServiceImpl::new(), ctx("tenant", "ns"));
        svc.send_to_queue(&c, "q-a", make_msg(b"a")).await.unwrap();
        svc.send_to_queue(&c, "q-b", make_msg(b"b")).await.unwrap();
        assert_eq!(receive(&svc, &c, "q-a").await.unwrap().payload, b"a");
        assert_eq!(receive(&svc, &c, "q-b").await.unwrap().payload, b"b");
    }

    #[tokio::test]
    async fn fifo_order_is_preserved() {
        let (svc, c) = (ChannelServiceImpl::new(), ctx("tenant", "ns"));
        for i in 0u8..5 {
            svc.send_to_queue(&c, "ordered", make_msg(&[i]))
                .await
                .unwrap();
        }
        for i in 0u8..5 {
            assert_eq!(receive(&svc, &c, "ordered").await.unwrap().payload[0], i);
        }
    }

    #[tokio::test]
    async fn topic_publish_reaches_subscriber() {
        use futures::StreamExt;
        let (svc, c) = (ChannelServiceImpl::new(), ctx("tenant", "ns"));
        let mut stream = svc.subscribe_to_topic(&c, "events").await.unwrap();
        let count = svc
            .publish_to_topic(&c, "events", make_msg(b"event"))
            .await
            .unwrap();
        assert_eq!(count, "1");
        assert_eq!(stream.next().await.unwrap().payload, b"event");
    }

    #[tokio::test]
    async fn tenants_with_the_same_queue_name_do_not_share_messages() {
        let svc = ChannelServiceImpl::new();
        let (a, b) = (ctx("tenant-a", "ns"), ctx("tenant-b", "ns"));
        svc.send_to_queue(&b, "q", make_msg(b"for-b"))
            .await
            .unwrap();
        svc.send_to_queue(&a, "q", make_msg(b"for-a"))
            .await
            .unwrap();
        // A shared queue would hand tenant A the older message of tenant B.
        assert_eq!(receive(&svc, &a, "q").await.unwrap().payload, b"for-a");
        assert_eq!(receive(&svc, &b, "q").await.unwrap().payload, b"for-b");
        assert_eq!(svc.channel_count(), 2);
    }

    #[tokio::test]
    async fn namespaces_of_one_tenant_do_not_share_messages() {
        let svc = ChannelServiceImpl::new();
        let (one, two) = (ctx("tenant", "ns-1"), ctx("tenant", "ns-2"));
        svc.send_to_queue(&two, "q", make_msg(b"for-2"))
            .await
            .unwrap();
        svc.send_to_queue(&one, "q", make_msg(b"for-1"))
            .await
            .unwrap();
        assert_eq!(receive(&svc, &one, "q").await.unwrap().payload, b"for-1");
        assert_eq!(receive(&svc, &two, "q").await.unwrap().payload, b"for-2");
    }

    #[tokio::test]
    async fn tenants_do_not_share_topics() {
        use futures::StreamExt;
        let svc = ChannelServiceImpl::new();
        let (a, b) = (ctx("tenant-a", "ns"), ctx("tenant-b", "ns"));
        let mut stream_a = svc.subscribe_to_topic(&a, "events").await.unwrap();
        // Tenant B has no subscriber, and tenant A's subscriber must not see B's event.
        assert_eq!(
            svc.publish_to_topic(&b, "events", make_msg(b"from-b"))
                .await
                .unwrap(),
            "0"
        );
        svc.publish_to_topic(&a, "events", make_msg(b"from-a"))
            .await
            .unwrap();
        assert_eq!(stream_a.next().await.unwrap().payload, b"from-a");
    }

    #[tokio::test]
    async fn factory_receives_the_callers_scope_and_runs_once_per_scope_and_name() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let recorded = seen.clone();
        let svc = ChannelServiceImpl::new_with_provider(Box::new(move |scope, name| {
            recorded
                .lock()
                .unwrap()
                .push((scope.clone(), name.to_string()));
            let (scope, name) = (scope.clone(), name.to_string());
            Box::pin(async move {
                let config = ChannelConfig {
                    name,
                    provider: ChannelProvider::ChannelProviderInMemory as i32,
                    ..Default::default()
                };
                Ok(Arc::new(InMemoryChannel::new(&scope, config).await?) as Arc<dyn Channel>)
            })
        }));
        let c = ctx("t-1", "ns-1");
        svc.send_to_queue(&c, "q", make_msg(b"1")).await.unwrap();
        svc.send_to_queue(&c, "q", make_msg(b"2")).await.unwrap();
        svc.send_to_queue(&ctx("t-2", "ns-1"), "q", make_msg(b"3"))
            .await
            .unwrap();
        assert_eq!(
            *seen.lock().unwrap(),
            [
                (ChannelScope::new("t-1", "ns-1"), "q".to_string()),
                (ChannelScope::new("t-2", "ns-1"), "q".to_string()),
            ]
        );
    }

    #[tokio::test]
    async fn factory_errors_surface_to_the_caller() {
        let svc = ChannelServiceImpl::new_with_provider(Box::new(|_, _| {
            Box::pin(async { Err(ChannelError::BackendError("down".to_string())) })
        }));
        let err = svc
            .send_to_queue(&ctx("t", "ns"), "q", make_msg(b"x"))
            .await
            .unwrap_err();
        // Backend detail is logged, not returned to the caller.
        assert_eq!(
            err,
            ChannelServiceError::new(ChannelErrorCode::ChannelErrorInternal, "Internal error")
        );
        assert_eq!(svc.channel_count(), 0);
    }

    #[tokio::test]
    async fn default_channels_are_bounded() {
        let svc = ChannelServiceImpl::new();
        let channel = svc
            .channel_in_scope(&ChannelScope::new("t", "ns"), "q")
            .await
            .unwrap();
        assert_eq!(channel.get_config().capacity, DEFAULT_CHANNEL_CAPACITY);
    }

    #[tokio::test]
    async fn zero_capacity_is_raised_to_one() {
        let svc = ChannelServiceImpl::new().with_channel_limits(0, DEFAULT_SEND_TIMEOUT);
        let channel = svc
            .channel_in_scope(&ChannelScope::new("t", "ns"), "q")
            .await
            .unwrap();
        assert_eq!(channel.get_config().capacity, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn full_queue_applies_backpressure_until_a_receive_frees_a_slot() {
        let svc = ChannelServiceImpl::new().with_channel_limits(2, Duration::from_secs(5));
        let c = ctx("t", "ns");
        svc.send_to_queue(&c, "q", make_msg(b"1")).await.unwrap();
        svc.send_to_queue(&c, "q", make_msg(b"2")).await.unwrap();

        let blocked = svc.send_to_queue(&c, "q", make_msg(b"3"));
        tokio::pin!(blocked);
        assert!(
            futures::poll!(&mut blocked).is_pending(),
            "send must wait at capacity"
        );

        // Receiving frees capacity: the waiting sender completes, in order.
        assert_eq!(receive(&svc, &c, "q").await.unwrap().payload, b"1");
        blocked.await.unwrap();
        assert_eq!(receive(&svc, &c, "q").await.unwrap().payload, b"2");
        assert_eq!(receive(&svc, &c, "q").await.unwrap().payload, b"3");
    }

    #[tokio::test(start_paused = true)]
    async fn send_to_a_full_queue_times_out_with_a_typed_error() {
        let svc = ChannelServiceImpl::new().with_channel_limits(1, Duration::from_secs(5));
        let c = ctx("t", "ns");
        svc.send_to_queue(&c, "q", make_msg(b"1")).await.unwrap();
        let err = svc
            .send_to_queue(&c, "q", make_msg(b"2"))
            .await
            .unwrap_err();
        assert_eq!(err.code, ChannelErrorCode::ChannelErrorTimeout, "{err}");
        // The rejected message was not queued and the queue still works.
        assert_eq!(receive(&svc, &c, "q").await.unwrap().payload, b"1");
        svc.send_to_queue(&c, "q", make_msg(b"3")).await.unwrap();
    }

    #[tokio::test]
    async fn eviction_works_with_bounded_channels() {
        let svc = ChannelServiceImpl::new()
            .with_channel_limits(1, Duration::from_secs(5))
            .with_max_channels(1);
        let c = ctx("t", "ns");
        svc.send_to_queue(&c, "q1", make_msg(b"x")).await.unwrap();
        receive(&svc, &c, "q1").await.unwrap();
        svc.send_to_queue(&c, "q2", make_msg(b"y")).await.unwrap();
        assert_eq!(svc.channel_count(), 1);
    }

    #[tokio::test]
    async fn slow_subscriber_is_disconnected_instead_of_buffering_without_bound() {
        use futures::StreamExt;
        let (svc, c) = (ChannelServiceImpl::new(), ctx("t", "ns"));
        let mut slow = svc.subscribe_to_topic(&c, "events").await.unwrap();
        // Far more than any per-subscriber buffer, while the subscriber reads nothing.
        for i in 0..4096u32 {
            svc.publish_to_topic(&c, "events", make_msg(&i.to_le_bytes()))
                .await
                .unwrap();
        }
        assert!(
            slow.next().await.is_none(),
            "lagging subscriber must be disconnected"
        );
        // Publishers were never blocked and a fresh subscription works.
        let mut fresh = svc.subscribe_to_topic(&c, "events").await.unwrap();
        svc.publish_to_topic(&c, "events", make_msg(b"new"))
            .await
            .unwrap();
        assert_eq!(fresh.next().await.unwrap().payload, b"new");
    }

    #[tokio::test]
    async fn full_registry_evicts_an_idle_channel() {
        let (svc, c) = (
            ChannelServiceImpl::new().with_max_channels(1),
            ctx("t", "ns"),
        );
        svc.send_to_queue(&c, "q1", make_msg(b"x")).await.unwrap();
        receive(&svc, &c, "q1").await.unwrap();
        svc.send_to_queue(&c, "q2", make_msg(b"y")).await.unwrap();
        assert_eq!(svc.channel_count(), 1);
        assert_eq!(receive(&svc, &c, "q2").await.unwrap().payload, b"y");
    }

    #[tokio::test]
    async fn full_registry_never_drops_pending_messages() {
        let (svc, c) = (
            ChannelServiceImpl::new().with_max_channels(1),
            ctx("t", "ns"),
        );
        svc.send_to_queue(&c, "q1", make_msg(b"keep"))
            .await
            .unwrap();
        let err = svc
            .send_to_queue(&c, "q2", make_msg(b"y"))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("busy channels"), "{err}");
        assert_eq!(receive(&svc, &c, "q1").await.unwrap().payload, b"keep");
    }

    #[tokio::test]
    async fn full_registry_never_evicts_a_subscribed_topic() {
        let (svc, c) = (
            ChannelServiceImpl::new().with_max_channels(1),
            ctx("t", "ns"),
        );
        let stream = svc.subscribe_to_topic(&c, "events").await.unwrap();
        let err = svc
            .send_to_queue(&c, "q", make_msg(b"x"))
            .await
            .unwrap_err();
        assert_eq!(err.code, ChannelErrorCode::ChannelErrorFull, "{err}");
        assert!(
            err.message
                .starts_with("Channel full: channel registry holds 1 busy"),
            "{err}"
        );
        drop(stream);
        svc.send_to_queue(&c, "q", make_msg(b"x")).await.unwrap();
        assert_eq!(svc.channel_count(), 1);
    }

    #[tokio::test]
    async fn shutdown_closes_every_channel_and_empties_the_registry() {
        let svc = ChannelServiceImpl::new();
        let c = ctx("t", "ns");
        let open = svc
            .channel_in_scope(&ChannelScope::new("t", "ns"), "q")
            .await
            .unwrap();
        svc.send_to_queue(&c, "q", make_msg(b"x")).await.unwrap();
        svc.shutdown().await;
        assert!(open.is_closed());
        assert_eq!(svc.channel_count(), 0);
    }

    #[tokio::test]
    async fn calls_after_shutdown_fail_with_a_closed_error_and_open_no_channel() {
        let (svc, c) = (ChannelServiceImpl::new(), ctx("t", "ns"));
        svc.shutdown().await;
        let is_closed =
            |err: &ChannelServiceError| err.code == ChannelErrorCode::ChannelErrorClosed;
        assert!(is_closed(
            &svc.send_to_queue(&c, "q", make_msg(b"x"))
                .await
                .unwrap_err()
        ));
        assert!(is_closed(
            &svc.publish_to_topic(&c, "q", make_msg(b"x"))
                .await
                .unwrap_err()
        ));
        assert!(is_closed(
            &svc.subscribe_to_topic(&c, "q")
                .await
                .map(|_| ())
                .unwrap_err()
        ));
        assert!(is_closed(
            &svc.receive_from_queue(&c, "q", Some(Duration::ZERO))
                .await
                .unwrap_err()
        ));
        assert!(matches!(
            svc.channel_in_scope(&ChannelScope::new("t", "ns"), "q")
                .await,
            Err(ChannelError::ChannelClosed(_))
        ));
        assert_eq!(svc.channel_count(), 0);
        // Shutting down twice is harmless.
        svc.shutdown().await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_receive_blocked_without_timeout_returns_when_the_service_shuts_down() {
        let svc = Arc::new(ChannelServiceImpl::new());
        let c = ctx("t", "ns");
        let waiting = {
            let (svc, c) = (svc.clone(), c.clone());
            tokio::spawn(async move { svc.receive_from_queue(&c, "q", None).await })
        };
        // Let the receiver reach its wait before the service closes.
        while svc.channel_count() == 0 {
            tokio::task::yield_now().await;
        }
        tokio::task::yield_now().await;
        svc.shutdown().await;
        let outcome = tokio::time::timeout(Duration::from_secs(60), waiting)
            .await
            .expect("shutdown must wake a blocked receiver")
            .unwrap();
        let err =
            outcome.expect_err("a receive interrupted by shutdown is an error, not a message");
        assert_eq!(err.code, ChannelErrorCode::ChannelErrorClosed, "{err}");
    }

    #[tokio::test(start_paused = true)]
    async fn zero_timeout_polls_an_empty_queue_without_waiting() {
        let (svc, c) = (ChannelServiceImpl::new(), ctx("t", "ns"));
        // With paused time a blocking receive would let this outer timeout fire first.
        let polled = tokio::time::timeout(
            Duration::from_secs(3600),
            svc.receive_from_queue(&c, "empty", Some(Duration::ZERO)),
        )
        .await
        .expect("a zero timeout must not block")
        .unwrap();
        assert!(polled.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn zero_timeout_returns_a_queued_message() {
        let (svc, c) = (ChannelServiceImpl::new(), ctx("t", "ns"));
        svc.send_to_queue(&c, "q", make_msg(b"ready"))
            .await
            .unwrap();
        let got = svc
            .receive_from_queue(&c, "q", Some(Duration::ZERO))
            .await
            .unwrap();
        assert_eq!(got.unwrap().payload, b"ready");
        assert!(svc
            .receive_from_queue(&c, "q", Some(Duration::ZERO))
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn a_timed_receive_waits_for_a_late_message_within_its_timeout() {
        let svc = Arc::new(ChannelServiceImpl::new());
        let c = ctx("t", "ns");
        let sender = {
            let (svc, c) = (svc.clone(), c.clone());
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(1)).await;
                svc.send_to_queue(&c, "q", make_msg(b"late")).await.unwrap();
            })
        };
        let got = svc
            .receive_from_queue(&c, "q", Some(Duration::from_secs(5)))
            .await
            .unwrap();
        assert_eq!(got.unwrap().payload, b"late");
        sender.await.unwrap();
    }

    fn is_full(err: &ChannelServiceError) -> bool {
        err.code == ChannelErrorCode::ChannelErrorFull
    }

    #[tokio::test]
    async fn a_scope_at_its_quota_cannot_open_more_channels_but_other_scopes_can() {
        let svc = ChannelServiceImpl::new().with_scope_quota(2);
        let (a, b) = (ctx("tenant-a", "ns"), ctx("tenant-b", "ns"));
        // Busy channels: each holds a message, so none is evictable.
        svc.send_to_queue(&a, "q1", make_msg(b"1")).await.unwrap();
        svc.send_to_queue(&a, "q2", make_msg(b"2")).await.unwrap();
        let err = svc
            .send_to_queue(&a, "q3", make_msg(b"3"))
            .await
            .unwrap_err();
        assert!(is_full(&err), "{err}");
        assert!(err.to_string().contains("tenant-a/ns"), "{err}");
        // Tenant B, and tenant A's other namespace, are unaffected.
        svc.send_to_queue(&b, "q1", make_msg(b"b")).await.unwrap();
        svc.send_to_queue(&ctx("tenant-a", "other"), "q1", make_msg(b"o"))
            .await
            .unwrap();
        // Existing channels of the exhausted scope keep working.
        assert_eq!(receive(&svc, &a, "q1").await.unwrap().payload, b"1");
        // A drained channel is idle, so the scope can recycle it for a new name.
        svc.send_to_queue(&a, "q3", make_msg(b"3")).await.unwrap();
        assert_eq!(svc.channel_count(), 4);
    }

    #[tokio::test]
    async fn a_scope_at_its_quota_never_evicts_another_scopes_idle_channel() {
        let created = Arc::new(Mutex::new(Vec::new()));
        let log = created.clone();
        let svc = ChannelServiceImpl::new_with_provider(Box::new(move |scope, name| {
            log.lock()
                .unwrap()
                .push((scope.tenant_id().to_string(), name.to_string()));
            let (scope, name) = (scope.clone(), name.to_string());
            Box::pin(async move {
                let config = ChannelConfig {
                    name,
                    ..Default::default()
                };
                Ok(Arc::new(InMemoryChannel::new(&scope, config).await?) as Arc<dyn Channel>)
            })
        }))
        .with_scope_quota(1)
        .with_max_channels(2);
        let (a, b) = (ctx("tenant-a", "ns"), ctx("tenant-b", "ns"));
        svc.send_to_queue(&b, "q", make_msg(b"x")).await.unwrap();
        receive(&svc, &b, "q").await.unwrap();
        svc.send_to_queue(&a, "q1", make_msg(b"x")).await.unwrap();
        receive(&svc, &a, "q1").await.unwrap();
        // Tenant A is at its quota of one: the new channel replaces A's own idle one, and the
        // registry (two channels) never needs to touch B.
        svc.send_to_queue(&a, "q2", make_msg(b"y")).await.unwrap();
        svc.send_to_queue(&b, "q", make_msg(b"again"))
            .await
            .unwrap();
        let created = created.lock().unwrap();
        assert_eq!(
            created
                .iter()
                .filter(|(tenant, _)| tenant == "tenant-b")
                .count(),
            1,
            "{created:?}"
        );
    }

    #[tokio::test]
    async fn a_full_registry_recycles_the_requesting_scopes_idle_channel_before_anyones_else() {
        let created = Arc::new(Mutex::new(Vec::new()));
        let log = created.clone();
        let svc = ChannelServiceImpl::new_with_provider(Box::new(move |scope, name| {
            log.lock()
                .unwrap()
                .push((scope.tenant_id().to_string(), name.to_string()));
            let (scope, name) = (scope.clone(), name.to_string());
            Box::pin(async move {
                let config = ChannelConfig {
                    name,
                    ..Default::default()
                };
                Ok(Arc::new(InMemoryChannel::new(&scope, config).await?) as Arc<dyn Channel>)
            })
        }))
        .with_max_channels(2);
        let (a, b) = (ctx("tenant-a", "ns"), ctx("tenant-b", "ns"));
        for c in [&b, &a] {
            svc.send_to_queue(c, "q", make_msg(b"x")).await.unwrap();
            receive(&svc, c, "q").await.unwrap();
        }
        svc.send_to_queue(&a, "q2", make_msg(b"y")).await.unwrap();
        svc.send_to_queue(&b, "q", make_msg(b"again"))
            .await
            .unwrap();
        let created = created.lock().unwrap();
        assert_eq!(
            created
                .iter()
                .filter(|(tenant, _)| tenant == "tenant-b")
                .count(),
            1,
            "{created:?}"
        );
    }

    #[tokio::test]
    async fn a_rejected_channel_does_not_run_the_factory() {
        let calls = Arc::new(Mutex::new(0usize));
        let counter = calls.clone();
        let svc = ChannelServiceImpl::new_with_provider(Box::new(move |scope, name| {
            *counter.lock().unwrap() += 1;
            let (scope, name) = (scope.clone(), name.to_string());
            Box::pin(async move {
                let config = ChannelConfig {
                    name,
                    ..Default::default()
                };
                Ok(Arc::new(InMemoryChannel::new(&scope, config).await?) as Arc<dyn Channel>)
            })
        }))
        .with_scope_quota(1);
        let c = ctx("t", "ns");
        svc.send_to_queue(&c, "q1", make_msg(b"x")).await.unwrap();
        let err = svc
            .send_to_queue(&c, "q2", make_msg(b"x"))
            .await
            .unwrap_err();
        assert_eq!(err.code, ChannelErrorCode::ChannelErrorFull, "{err}");
        assert!(err.message.contains("scope t/ns holds 1 busy"), "{err}");
        assert_eq!(
            *calls.lock().unwrap(),
            1,
            "admission is checked before the backend is touched"
        );
    }

    #[tokio::test]
    async fn oversized_messages_are_rejected_with_a_typed_error() {
        let (svc, c) = (
            ChannelServiceImpl::new().with_max_message_bytes(64),
            ctx("t", "ns"),
        );
        let too_big = |err: ChannelServiceError| {
            err.code == ChannelErrorCode::ChannelErrorPayloadTooLarge
                && err.message.contains("64 bytes")
        };
        assert!(too_big(
            svc.send_to_queue(&c, "q", make_msg(&[0; 128]))
                .await
                .unwrap_err()
        ));
        assert!(too_big(
            svc.publish_to_topic(&c, "q", make_msg(&[0; 128]))
                .await
                .unwrap_err()
        ));
        // Rejection happens before a channel is opened, and a small message still passes.
        assert_eq!(svc.channel_count(), 0);
        svc.send_to_queue(&c, "q", make_msg(&[0; 8])).await.unwrap();
    }

    #[tokio::test]
    async fn requests_without_a_tenant_are_rejected() {
        let svc = ChannelServiceImpl::new();
        let c = ctx("", "ns");
        let err = svc
            .send_to_queue(&c, "q", make_msg(b"x"))
            .await
            .unwrap_err();
        assert_eq!(
            err.code,
            ChannelErrorCode::ChannelErrorInvalidConfiguration,
            "{err}"
        );
        let err = svc
            .receive_from_queue(&c, "q", Some(Duration::ZERO))
            .await
            .unwrap_err();
        assert_eq!(
            err.code,
            ChannelErrorCode::ChannelErrorInvalidConfiguration,
            "{err}"
        );
        assert!(matches!(
            svc.channel_in_scope(&ChannelScope::new("", "ns"), "q").await,
            Err(ChannelError::InvalidConfiguration(m))
                if m == "channel operations require a tenant id"
        ));
        assert_eq!(svc.channel_count(), 0);
    }

    #[cfg(feature = "sqlite-backend")]
    #[tokio::test]
    async fn tenants_do_not_share_messages_of_a_shared_sqlite_database() {
        use plexspaces_proto::channel::v1::{channel_config, SqliteConfig};
        let dir = tempfile::tempdir().unwrap();
        let database_path = dir
            .path()
            .join("channels.db")
            .to_string_lossy()
            .into_owned();
        let svc = ChannelServiceImpl::new_with_provider(Box::new(move |scope, name| {
            let (scope, name, database_path) =
                (scope.clone(), name.to_string(), database_path.clone());
            Box::pin(async move {
                let config = ChannelConfig {
                    name,
                    provider: ChannelProvider::ChannelProviderSqlite as i32,
                    backend_config: Some(channel_config::BackendConfig::Sqlite(SqliteConfig {
                        database_path,
                        ..Default::default()
                    })),
                    ..Default::default()
                };
                Ok(
                    Arc::new(crate::SqlChannel::open_sqlite(&scope, config).await?)
                        as Arc<dyn Channel>,
                )
            })
        }));
        let (a, b) = (ctx("tenant-a", "ns"), ctx("tenant-b", "ns"));
        svc.send_to_queue(&b, "q", make_msg(b"for-b"))
            .await
            .unwrap();
        svc.send_to_queue(&a, "q", make_msg(b"for-a"))
            .await
            .unwrap();
        assert_eq!(receive(&svc, &a, "q").await.unwrap().payload, b"for-a");
        assert_eq!(receive(&svc, &b, "q").await.unwrap().payload, b"for-b");
    }
}
