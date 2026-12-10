// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.

//! The node's channel service contract: tenant-scoped queues and topics.
//!
//! ## Purpose
//! Lives in `plexspaces-common` so the implementation (`plexspaces-channel`), the consumers
//! (actors, the WASM host) and the STREAMING facet, which sits below the actor crate, share
//! one typed contract.
//!
//! ## Errors
//! [`ChannelServiceError`] carries the proto [`ChannelErrorCode`] and a caller-safe message:
//! a backend failure is logged where it happens and reaches the caller as "Internal error".

use crate::RequestContext;
use async_trait::async_trait;
use futures::stream::BoxStream;
use plexspaces_proto::channel::v1::ChannelErrorCode;
use plexspaces_proto::common::v1::Message;

/// Stream of messages delivered to a topic subscriber.
///
/// Each subscriber has a fixed-size buffer; a subscriber that falls too far behind is
/// disconnected (its stream ends) rather than buffering without bound.
pub type MessageStream = BoxStream<'static, Message>;

/// A failed channel service call.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct ChannelServiceError {
    /// What failed.
    pub code: ChannelErrorCode,
    /// Safe to show to the caller.
    pub message: String,
}

impl ChannelServiceError {
    /// An error of `code` with a caller-safe `message`.
    pub fn new(code: ChannelErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

/// Channel operations: the queue pattern and the topic pattern.
///
/// ## Design
/// - **Queue**: load-balanced to one consumer (work distribution)
/// - **Topic**: every subscriber receives (pub/sub)
///
/// ## Tenant isolation
/// Every operation takes the caller's [`RequestContext`]. A channel is identified by the
/// caller's `(tenant_id, namespace)` plus its name, so two tenants using the same name always
/// address two different channels and can neither read nor write each other's messages.
#[async_trait]
pub trait ChannelService: Send + Sync {
    /// Send message to queue (load-balanced to one consumer)
    async fn send_to_queue(
        &self,
        ctx: &RequestContext,
        queue_name: &str,
        message: Message,
    ) -> Result<String, ChannelServiceError>;

    /// Publish message to topic (all subscribers receive)
    async fn publish_to_topic(
        &self,
        ctx: &RequestContext,
        topic_name: &str,
        message: Message,
    ) -> Result<String, ChannelServiceError>;

    /// Subscribe to topic (returns stream of messages)
    async fn subscribe_to_topic(
        &self,
        ctx: &RequestContext,
        topic_name: &str,
    ) -> Result<MessageStream, ChannelServiceError>;

    /// Receive one message from a queue.
    ///
    /// * `timeout = None`: wait until a message arrives (or the service shuts down, which fails
    ///   the call).
    /// * `timeout = Some(Duration::ZERO)`: a poll; returns `Ok(None)` at once when the queue is
    ///   empty.
    /// * `timeout = Some(d)`: wait at most `d`, then `Ok(None)`.
    ///
    /// The returned message is *consumed*: the trait has no acknowledgement, so delivery
    /// through this trait is at-most-once whatever the backend supports.
    async fn receive_from_queue(
        &self,
        ctx: &RequestContext,
        queue_name: &str,
        timeout: Option<std::time::Duration>,
    ) -> Result<Option<Message>, ChannelServiceError>;

    /// Close every channel of every scope (node shutdown). The service is closed for good:
    /// later calls fail instead of opening fresh channels.
    async fn shutdown(&self);
}
