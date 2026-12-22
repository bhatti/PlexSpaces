// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// ProcessGroupChannel - Channel implementation using ProcessGroupService
//
// This provides Kafka/NATS-like pub/sub semantics using Erlang pg/pg2-style
// process groups for distributed messaging without external dependencies.

//! Process-group backend: channel pub/sub over a `ProcessGroupService`.
//!
//! Gives actors Erlang `pg`-style fan-out through the [`Channel`] trait without an external
//! broker: `publish` reaches every member of the group, and local subscribers also see
//! the message directly.
//!
//! The group name is resolved by the service under the tenant and namespace of the channel's
//! [`ChannelScope`] (carried in the `RequestContext` of every call), so scopes never share a
//! group. The channel is live fan-out: it retains nothing and has no per-message state, so
//! `ack` and `nack` return [`ChannelError::NotSupported`].

use crate::observability::{ChannelOperation, ChannelTelemetry};
use crate::scope::ChannelScope;
use crate::{Channel, ChannelError, ChannelResult};
use async_trait::async_trait;
use futures::stream::BoxStream;
use plexspaces_common::{RequestContext, RequestContextExt};
use plexspaces_proto::channel::v1::{ChannelConfig, ChannelStats};
use plexspaces_proto::common::v1::Message;
use plexspaces_proto::processgroups::v1::ProcessGroupErrorCode;
use plexspaces_service_traits::{ProcessGroupError, ProcessGroupService};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::broadcast;
use tracing::{debug, warn};

const DEFAULT_BROADCAST_CAPACITY: usize = 1024;
/// How long `receive` waits for the first message before returning an empty batch.
const RECEIVE_WAIT: Duration = Duration::from_secs(5);

/// Channel implementation on top of a [`ProcessGroupService`].
///
/// ## Features
/// - Distributed pub/sub using Erlang pg/pg2-style process groups
/// - No external dependencies (Redis, Kafka, etc.)
/// - Tenant and namespace isolation through the service's `RequestContext`
pub struct ProcessGroupChannel {
    pg_service: Arc<dyn ProcessGroupService>,
    group_name: String,
    ctx: RequestContext,
    config: ChannelConfig,
    broadcast_tx: broadcast::Sender<Message>,
    telemetry: Arc<ChannelTelemetry>,
    closed: AtomicBool,
    actor_id: String,
}

impl ProcessGroupChannel {
    /// Creates the channel and the process group behind it (idempotent).
    ///
    /// ## Errors
    /// - [`ChannelError::BackendError`]: the service failed to create the group
    pub async fn new(
        pg_service: Arc<dyn ProcessGroupService>,
        scope: &ChannelScope,
        group_name: String,
        config: ChannelConfig,
    ) -> ChannelResult<Self> {
        // tenant-source: the channel's own tenant and namespace (`scope`), fixed at construction.
        let ctx = RequestContext::new_without_auth(
            scope.tenant_id().to_string(),
            scope.namespace().to_string(),
        );
        if let Err(e) = pg_service.create_group(&ctx, &group_name).await {
            // Creating an existing group is not an error. Decided by the typed code, never by
            // the message text (docs/detailed-design.md, "Error codes").
            let already_exists = e.downcast_ref::<ProcessGroupError>().is_some_and(|typed| {
                typed.code() == ProcessGroupErrorCode::ProcessGroupErrorGroupAlreadyExists
            });
            if !already_exists {
                return Err(ChannelError::BackendError(format!(
                    "Failed to create process group {group_name}: {e}"
                )));
            }
        }
        let capacity = std::cmp::max(config.capacity as usize, DEFAULT_BROADCAST_CAPACITY);
        Ok(ProcessGroupChannel {
            telemetry: Arc::new(ChannelTelemetry::new(
                config.provider(),
                scope,
                &config.name,
            )),
            actor_id: format!("pg-channel-{group_name}-{}", ulid::Ulid::new()),
            broadcast_tx: broadcast::channel(capacity).0,
            closed: AtomicBool::new(false),
            pg_service,
            group_name,
            ctx,
            config,
        })
    }

    fn ensure_open(&self) -> ChannelResult<()> {
        if self.is_closed() {
            return Err(ChannelError::ChannelClosed(self.group_name.clone()));
        }
        Ok(())
    }

    /// Publishes to the group and to local subscribers; returns the group's recipient count.
    async fn fan_out(&self, operation: ChannelOperation, message: Message) -> ChannelResult<u32> {
        self.ensure_open()?;
        let start = Instant::now();
        let topic = message.headers.get("topic").cloned();
        let recipients = self
            .pg_service
            .publish_to_group(
                &self.ctx,
                &self.group_name,
                topic.as_deref(),
                message.clone(),
            )
            .await
            .map_err(|e| {
                self.telemetry.failed(operation);
                ChannelError::BackendError(format!("Failed to publish to group: {e}"))
            })?;
        // The publisher is not necessarily a group member; local subscribers get it directly.
        let _ = self.broadcast_tx.send(message);
        self.telemetry.sent(operation, start);
        Ok(recipients.delivered)
    }
}

#[async_trait]
impl Channel for ProcessGroupChannel {
    async fn send(&self, mut message: Message) -> ChannelResult<String> {
        if message.id.is_empty() {
            message.id = ulid::Ulid::new().to_string();
        }
        let id = message.id.clone();
        self.fan_out(ChannelOperation::Send, message).await?;
        Ok(id)
    }

    /// Waits up to five seconds for a message, then returns it with any others already
    /// delivered; an empty batch means nothing arrived.
    async fn receive(&self, max_messages: u32) -> ChannelResult<Vec<Message>> {
        self.ensure_open()?;
        let mut receiver = self.broadcast_tx.subscribe();
        let mut messages = Vec::new();
        if max_messages == 0 {
            return Ok(messages);
        }
        if let Ok(Ok(first)) = tokio::time::timeout(RECEIVE_WAIT, receiver.recv()).await {
            messages.push(first);
        }
        while messages.len() < max_messages as usize {
            match receiver.try_recv() {
                Ok(msg) => messages.push(msg),
                Err(broadcast::error::TryRecvError::Lagged(_)) => continue,
                Err(_) => break,
            }
        }
        self.telemetry.received(messages.len());
        Ok(messages)
    }

    /// Returns messages delivered since the call began. Each call starts a fresh subscription,
    /// so this is normally empty; use [`Channel::subscribe`] for a continuous feed.
    async fn try_receive(&self, max_messages: u32) -> ChannelResult<Vec<Message>> {
        self.ensure_open()?;
        let mut receiver = self.broadcast_tx.subscribe();
        let mut messages = Vec::new();
        while messages.len() < max_messages as usize {
            match receiver.try_recv() {
                Ok(msg) => messages.push(msg),
                Err(broadcast::error::TryRecvError::Lagged(_)) => continue,
                Err(_) => break,
            }
        }
        self.telemetry.received(messages.len());
        Ok(messages)
    }

    async fn subscribe(
        &self,
        _consumer_group: Option<String>,
    ) -> ChannelResult<BoxStream<'static, Message>> {
        self.ensure_open()?;
        self.pg_service
            .join_group(&self.ctx, &self.group_name, &self.actor_id, vec![])
            .await
            .map_err(|e| ChannelError::BackendError(format!("Failed to join group: {e}")))?;
        let mut receiver = self.broadcast_tx.subscribe();
        let telemetry = self.telemetry.clone();
        let stream = async_stream::stream! {
            loop {
                match receiver.recv().await {
                    Ok(msg) => {
                        telemetry.received(1);
                        yield msg;
                    }
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        warn!(skipped = n, "process group subscriber lagged");
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        };
        Ok(Box::pin(stream))
    }

    async fn publish(&self, message: Message) -> ChannelResult<u32> {
        self.fan_out(ChannelOperation::Publish, message).await
    }

    async fn ack(&self, _message_id: &str) -> ChannelResult<()> {
        Err(ChannelError::NotSupported(
            "process group delivery is fan-out; there is no per-message state to acknowledge"
                .to_string(),
        ))
    }

    async fn nack(
        &self,
        _message_id: &str,
        _requeue: bool,
        _delay: Option<Duration>,
    ) -> ChannelResult<()> {
        Err(ChannelError::NotSupported(
            "process group delivery is fan-out; messages cannot be redelivered".to_string(),
        ))
    }

    /// This backend has no deferral to clear.
    async fn expedite(&self) -> ChannelResult<u64> {
        Err(ChannelError::NotSupported("expedite".to_string()))
    }

    async fn get_stats(&self) -> ChannelResult<ChannelStats> {
        Ok(self.telemetry.snapshot(0))
    }

    async fn close(&self) -> ChannelResult<()> {
        if self.closed.swap(true, Ordering::Relaxed) {
            return Ok(());
        }
        if let Err(e) = self
            .pg_service
            .leave_group(&self.ctx, &self.group_name, &self.actor_id)
            .await
        {
            debug!(group = %self.group_name, error = %e, "leaving process group failed on close");
        }
        Ok(())
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Relaxed)
    }

    fn get_config(&self) -> &ChannelConfig {
        &self.config
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conformance::{run_all, Fixture, Options};
    use futures::StreamExt;
    use plexspaces_proto::channel::v1::ChannelProvider;
    use plexspaces_service_traits::PublishOutcome;
    use std::collections::{HashMap, HashSet};
    use std::sync::Mutex;

    type ServiceResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;
    /// `(tenant, namespace, group)`.
    type GroupKey = (String, String, String);

    /// Process-group service that keeps groups per tenant and namespace, like the real one.
    #[derive(Default)]
    struct InMemoryGroups {
        members: Mutex<HashMap<GroupKey, HashSet<String>>>,
    }

    impl InMemoryGroups {
        fn key(ctx: &RequestContext, group: &str) -> GroupKey {
            (
                ctx.tenant_id().to_string(),
                ctx.namespace().to_string(),
                group.to_string(),
            )
        }

        fn members_of(&self, ctx: &RequestContext, group: &str) -> Option<HashSet<String>> {
            self.members
                .lock()
                .unwrap()
                .get(&Self::key(ctx, group))
                .cloned()
        }
    }

    #[async_trait]
    impl ProcessGroupService for InMemoryGroups {
        async fn create_group(&self, ctx: &RequestContext, group: &str) -> ServiceResult<()> {
            self.members
                .lock()
                .unwrap()
                .entry(Self::key(ctx, group))
                .or_default();
            Ok(())
        }
        async fn delete_group(&self, ctx: &RequestContext, group: &str) -> ServiceResult<()> {
            self.members.lock().unwrap().remove(&Self::key(ctx, group));
            Ok(())
        }
        async fn join_group(
            &self,
            ctx: &RequestContext,
            group: &str,
            actor_id: &str,
            _topics: Vec<String>,
        ) -> ServiceResult<()> {
            self.members
                .lock()
                .unwrap()
                .entry(Self::key(ctx, group))
                .or_default()
                .insert(actor_id.to_string());
            Ok(())
        }
        async fn leave_group(
            &self,
            ctx: &RequestContext,
            group: &str,
            actor_id: &str,
        ) -> ServiceResult<()> {
            if let Some(m) = self.members.lock().unwrap().get_mut(&Self::key(ctx, group)) {
                m.remove(actor_id);
            }
            Ok(())
        }
        async fn get_members(
            &self,
            ctx: &RequestContext,
            group: &str,
        ) -> ServiceResult<Vec<String>> {
            Ok(self
                .members_of(ctx, group)
                .unwrap_or_default()
                .into_iter()
                .collect())
        }
        async fn get_local_members(
            &self,
            ctx: &RequestContext,
            group: &str,
        ) -> ServiceResult<Vec<String>> {
            self.get_members(ctx, group).await
        }
        async fn list_groups(&self, ctx: &RequestContext) -> ServiceResult<Vec<String>> {
            let (tenant, namespace) = (ctx.tenant_id(), ctx.namespace());
            let members = self.members.lock().unwrap();
            Ok(members
                .keys()
                .filter(|(t, n, _)| t == tenant && n == namespace)
                .map(|(_, _, g)| g.clone())
                .collect())
        }
        async fn publish_to_group(
            &self,
            ctx: &RequestContext,
            group: &str,
            _topic: Option<&str>,
            _message: Message,
        ) -> ServiceResult<PublishOutcome> {
            let delivered = self.members_of(ctx, group).map_or(0, |m| m.len() as u32);
            Ok(PublishOutcome {
                delivered,
                failed: 0,
            })
        }
    }

    /// A service whose `create_group` fails with the error `fail` builds; nothing else is used.
    struct CreateFails {
        fail: fn() -> Box<dyn std::error::Error + Send + Sync>,
    }

    #[async_trait]
    impl ProcessGroupService for CreateFails {
        async fn create_group(&self, _ctx: &RequestContext, _group: &str) -> ServiceResult<()> {
            Err((self.fail)())
        }
        async fn delete_group(&self, _ctx: &RequestContext, _group: &str) -> ServiceResult<()> {
            Ok(())
        }
        async fn join_group(
            &self,
            _ctx: &RequestContext,
            _group: &str,
            _actor_id: &str,
            _topics: Vec<String>,
        ) -> ServiceResult<()> {
            Ok(())
        }
        async fn leave_group(
            &self,
            _ctx: &RequestContext,
            _group: &str,
            _actor_id: &str,
        ) -> ServiceResult<()> {
            Ok(())
        }
        async fn get_members(
            &self,
            _ctx: &RequestContext,
            _group: &str,
        ) -> ServiceResult<Vec<String>> {
            Ok(Vec::new())
        }
        async fn get_local_members(
            &self,
            _ctx: &RequestContext,
            _group: &str,
        ) -> ServiceResult<Vec<String>> {
            Ok(Vec::new())
        }
        async fn list_groups(&self, _ctx: &RequestContext) -> ServiceResult<Vec<String>> {
            Ok(Vec::new())
        }
        async fn publish_to_group(
            &self,
            _ctx: &RequestContext,
            _group: &str,
            _topic: Option<&str>,
            _message: Message,
        ) -> ServiceResult<PublishOutcome> {
            Ok(PublishOutcome::default())
        }
    }

    async fn open_with_create_failure(
        fail: fn() -> Box<dyn std::error::Error + Send + Sync>,
    ) -> ChannelResult<ProcessGroupChannel> {
        let scope = ChannelScope::new("t1", "ns");
        ProcessGroupChannel::new(
            Arc::new(CreateFails { fail }),
            &scope,
            "g".to_string(),
            config("g"),
        )
        .await
    }

    #[tokio::test]
    async fn a_typed_already_exists_error_is_an_idempotent_create() {
        let opened = open_with_create_failure(|| {
            Box::new(plexspaces_service_traits::ProcessGroupError::GroupAlreadyExists("g".into()))
        })
        .await;

        assert!(opened.is_ok(), "{:?}", opened.err());
    }

    #[tokio::test]
    async fn a_typed_storage_error_that_says_already_exists_is_a_failure() {
        let opened = open_with_create_failure(|| {
            Box::new(plexspaces_service_traits::ProcessGroupError::StorageError(
                "row already exists".into(),
            ))
        })
        .await;

        assert!(matches!(opened, Err(ChannelError::BackendError(_))));
    }

    #[tokio::test]
    async fn an_untyped_error_that_says_already_exists_is_a_failure() {
        let opened = open_with_create_failure(|| "group already exists".into()).await;

        assert!(matches!(opened, Err(ChannelError::BackendError(_))));
    }

    #[tokio::test]
    async fn every_other_typed_error_is_a_failure() {
        use plexspaces_service_traits::ProcessGroupError as E;
        let others: [fn() -> Box<dyn std::error::Error + Send + Sync>; 5] = [
            || Box::new(E::GroupNotFound("g".into())),
            || Box::new(E::PermissionDenied("x".into())),
            || Box::new(E::InvalidGroupName("x".into())),
            || Box::new(E::SerializationError("x".into())),
            || Box::new(E::ShuttingDown),
        ];
        for fail in others {
            let opened = open_with_create_failure(fail).await;

            assert!(matches!(opened, Err(ChannelError::BackendError(_))));
        }
    }

    fn config(name: &str) -> ChannelConfig {
        ChannelConfig {
            name: name.to_string(),
            provider: ChannelProvider::ChannelProviderProcessGroup as i32,
            capacity: 100,
            ..Default::default()
        }
    }

    fn message(id: &str) -> Message {
        Message {
            id: id.to_string(),
            payload: id.as_bytes().to_vec(),
            ..Default::default()
        }
    }

    async fn open(
        service: &Arc<InMemoryGroups>,
        scope: &ChannelScope,
        group: &str,
    ) -> ProcessGroupChannel {
        ProcessGroupChannel::new(service.clone(), scope, group.to_string(), config(group))
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn creates_the_group_in_the_channels_scope_only() {
        let service = Arc::new(InMemoryGroups::default());
        let scope = ChannelScope::new("tenant-1", "ns");
        open(&service, &scope, "feed").await;
        let ctx = |t: &str, n: &str| RequestContext::new_without_auth(t.to_string(), n.to_string());
        assert!(service.members_of(&ctx("tenant-1", "ns"), "feed").is_some());
        assert!(service.members_of(&ctx("tenant-2", "ns"), "feed").is_none());
        assert!(service
            .members_of(&ctx("tenant-1", "other"), "feed")
            .is_none());
    }

    #[tokio::test]
    async fn subscribe_joins_and_close_leaves_the_group() {
        let service = Arc::new(InMemoryGroups::default());
        let scope = ChannelScope::new("t", "ns");
        let channel = open(&service, &scope, "feed").await;
        let ctx = RequestContext::new_without_auth("t".to_string(), "ns".to_string());
        let _stream = channel.subscribe(None).await.unwrap();
        assert_eq!(service.members_of(&ctx, "feed").unwrap().len(), 1);
        channel.close().await.unwrap();
        assert!(service.members_of(&ctx, "feed").unwrap().is_empty());
        channel.close().await.unwrap();
    }

    #[tokio::test]
    async fn publish_returns_group_size_and_reaches_local_subscribers() {
        let service = Arc::new(InMemoryGroups::default());
        let scope = ChannelScope::new("t", "ns");
        let channel = open(&service, &scope, "feed").await;
        let mut stream = channel.subscribe(None).await.unwrap();
        assert_eq!(channel.publish(message("tick")).await.unwrap(), 1);
        assert_eq!(stream.next().await.unwrap().id, "tick");
        assert_eq!(channel.get_stats().await.unwrap().messages_sent, 1);
    }

    #[tokio::test]
    async fn send_assigns_an_id_when_missing() {
        let service = Arc::new(InMemoryGroups::default());
        let channel = open(&service, &ChannelScope::new("t", "ns"), "feed").await;
        let id = channel.send(Message::default()).await.unwrap();
        assert!(!id.is_empty());
    }

    #[tokio::test]
    async fn ack_and_nack_are_not_supported() {
        let service = Arc::new(InMemoryGroups::default());
        let channel = open(&service, &ChannelScope::new("t", "ns"), "feed").await;
        assert!(matches!(
            channel.ack("m").await,
            Err(ChannelError::NotSupported(_))
        ));
        assert!(matches!(
            channel.nack("m", true, None).await,
            Err(ChannelError::NotSupported(_))
        ));
    }

    struct GroupFixture(Arc<InMemoryGroups>);

    #[async_trait]
    impl Fixture for GroupFixture {
        fn provider(&self) -> ChannelProvider {
            ChannelProvider::ChannelProviderProcessGroup
        }

        async fn open(
            &self,
            scope: &ChannelScope,
            name: &str,
            _options: &Options,
        ) -> Arc<dyn Channel> {
            Arc::new(open(&self.0, scope, name).await)
        }

        async fn dead_lettered(&self, _: &ChannelScope, _: &str, _: &dyn Channel) -> usize {
            unreachable!("process groups cannot dead-letter")
        }
    }

    #[tokio::test]
    async fn conformance() {
        run_all(&GroupFixture(Arc::new(InMemoryGroups::default()))).await;
    }
}
