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

//! `MessageSender` implementation, which lets the registry hold `ActorRef`s as senders.

use std::sync::Arc;

use async_trait::async_trait;
use plexspaces_proto::common::v1::Message;

use super::reference::ActorRef;
use crate::{ActorStateHandle, MessageSender};

#[async_trait]
impl MessageSender for ActorRef {
    async fn tell(
        &self,
        ctx: &crate::RequestContext,
        message: Message,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.tell_impl(ctx, message)
            .await
            .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>)
    }

    async fn ask(
        &self,
        ctx: &crate::RequestContext,
        message: Message,
        timeout: std::time::Duration,
    ) -> Result<Message, Box<dyn std::error::Error + Send + Sync>> {
        ActorRef::ask(self, ctx, message, timeout)
            .await
            .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>)
    }

    fn actor_id(&self) -> Option<String> {
        Some(self.id().to_string())
    }

    fn tenant_id(&self) -> Option<&str> {
        Some(&self.tenant_id)
    }

    fn namespace(&self) -> Option<&str> {
        Some(&self.namespace)
    }

    fn actor_type(&self) -> Option<String> {
        self.read_metadata(|m| m.actor_type.clone())
    }

    fn behavior_kind(&self) -> Option<String> {
        self.read_metadata(|m| m.behavior_kind.clone())
    }

    fn local_state_handle(&self) -> Option<Arc<dyn ActorStateHandle>> {
        self.read_metadata(|m| m.local_state_handle.clone())
    }

    async fn set_actor_type(&self, actor_type: Option<String>) {
        ActorRef::set_actor_type(self, actor_type).await;
    }

    async fn set_behavior_kind(&self, behavior_kind: Option<String>) {
        ActorRef::set_behavior_kind(self, behavior_kind).await;
    }

    async fn set_local_state_handle(&self, handle: Option<Arc<dyn ActorStateHandle>>) {
        ActorRef::set_local_state_handle(self, handle).await;
    }

    fn queue_depth(&self) -> Option<usize> {
        ActorRef::queue_depth(self)
    }

    fn created_at(&self) -> Option<prost_types::Timestamp> {
        self.created_at
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}
