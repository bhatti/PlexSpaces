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

//! `ChannelService` and `ProcessGroupService` traits — defined here, below both
//! `plexspaces-actor` and `plexspaces-channel`, so that the implementations in the channel
//! crate and the consumers in the actor and WASM runtime crates all depend on this small crate
//! instead of on each other (the actor crate depends on the channel crate for mailboxes, so
//! the traits cannot live in the actor crate).
//!
//! `plexspaces-channel` implements them and `plexspaces-actor` re-exports them from here.

use async_trait::async_trait;
use futures::stream::BoxStream;
use plexspaces_common::RequestContext;
use plexspaces_proto::common::v1::Message;

/// Stream of messages delivered to a topic subscriber.
///
/// Each subscriber has a fixed-size buffer; a subscriber that falls too far behind is
/// disconnected (its stream ends) rather than buffering without bound.
pub type MessageStream = BoxStream<'static, Message>;

/// Trait for channel operations (queue and topic patterns)
///
/// ## Purpose
/// Provides unified interface for channel operations (queue and topic patterns).
/// This is a Rust trait (not in proto), following proto-first principle.
///
/// ## Design
/// Channels provide two main patterns:
/// - **Queue**: Load-balanced to one consumer (work distribution)
/// - **Topic**: All subscribers receive (pub/sub)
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
    ) -> Result<String, Box<dyn std::error::Error + Send + Sync>>;

    /// Publish message to topic (all subscribers receive)
    async fn publish_to_topic(
        &self,
        ctx: &RequestContext,
        topic_name: &str,
        message: Message,
    ) -> Result<String, Box<dyn std::error::Error + Send + Sync>>;

    /// Subscribe to topic (returns stream of messages)
    async fn subscribe_to_topic(
        &self,
        ctx: &RequestContext,
        topic_name: &str,
    ) -> Result<MessageStream, Box<dyn std::error::Error + Send + Sync>>;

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
    ) -> Result<Option<Message>, Box<dyn std::error::Error + Send + Sync>>;

    /// Close every channel of every scope (node shutdown). The service is closed for good:
    /// later calls fail instead of opening fresh channels.
    async fn shutdown(&self);
}

/// Trait for process group operations (Erlang pg/pg2-style pub/sub)
///
/// ## Purpose
/// Defined here (see the module documentation) so that `plexspaces-channel` can implement it
/// without depending on `plexspaces-actor`, which re-exports it.
///
/// ## Errors
/// Implementations return a [`ProcessGroupError`](crate::ProcessGroupError) inside the boxed
/// error, so a caller reads the failure by downcasting and matching its code, never by the
/// message text (docs/detailed-design.md, "Error codes").
#[async_trait]
pub trait ProcessGroupService: Send + Sync {
    /// Create a new process group
    async fn create_group(
        &self,
        ctx: &RequestContext,
        group_name: &str,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>>;

    /// Delete a process group
    async fn delete_group(
        &self,
        ctx: &RequestContext,
        group_name: &str,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>>;

    /// Join a process group
    async fn join_group(
        &self,
        ctx: &RequestContext,
        group_name: &str,
        actor_id: &str,
        topics: Vec<String>,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>>;

    /// Leave a process group
    async fn leave_group(
        &self,
        ctx: &RequestContext,
        group_name: &str,
        actor_id: &str,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>>;

    /// Get all members of a group (cluster-wide)
    async fn get_members(
        &self,
        ctx: &RequestContext,
        group_name: &str,
    ) -> Result<Vec<String>, Box<dyn std::error::Error + Send + Sync>>;

    /// Get local members of a group (this node only)
    async fn get_local_members(
        &self,
        ctx: &RequestContext,
        group_name: &str,
    ) -> Result<Vec<String>, Box<dyn std::error::Error + Send + Sync>>;

    /// List all groups for tenant
    async fn list_groups(
        &self,
        ctx: &RequestContext,
    ) -> Result<Vec<String>, Box<dyn std::error::Error + Send + Sync>>;

    /// Publish message to group members
    async fn publish_to_group(
        &self,
        ctx: &RequestContext,
        group_name: &str,
        topic: Option<&str>,
        message: Message,
    ) -> Result<u32, Box<dyn std::error::Error + Send + Sync>>;
}
