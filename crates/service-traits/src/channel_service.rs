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

//! `ProcessGroupService` trait (the `ChannelService` contract is in `plexspaces-common`),
//! defined here, below both `plexspaces-actor` and `plexspaces-channel`, so that the
//! implementations in the channel crate and the consumers in the actor and WASM runtime crates all depend on this small crate
//! instead of on each other (the actor crate depends on the channel crate for mailboxes, so
//! the traits cannot live in the actor crate).
//!
//! `plexspaces-channel` implements them and `plexspaces-actor` re-exports them from here.

use async_trait::async_trait;
use plexspaces_common::RequestContext;
use plexspaces_proto::common::v1::Message;

/// What a publish to a process group did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PublishOutcome {
    /// Members the message was handed to.
    pub delivered: u32,
    /// Members it could not be handed to (not found, mailbox refused, node unreachable).
    pub failed: u32,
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

    /// Publish message to group members; the outcome counts the members it reached and the
    /// ones it could not.
    async fn publish_to_group(
        &self,
        ctx: &RequestContext,
        group_name: &str,
        topic: Option<&str>,
        message: Message,
    ) -> Result<PublishOutcome, Box<dyn std::error::Error + Send + Sync>>;
}
