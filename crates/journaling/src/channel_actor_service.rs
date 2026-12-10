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


//! Test double: an `ActorService` that forwards every sent message to a channel, so tests
//! wait for delivery by receiving instead of sleeping.

use async_trait::async_trait;
use plexspaces_common::RequestContext;
use plexspaces_proto::common::v1::Message;
use plexspaces_service_traits::{SpawnedActorRef, ActorService};
use tokio::sync::mpsc;

type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// `ActorService` that publishes `(context, actor_id, message)` for every send.
pub(crate) struct ChannelActorService {
    sent: mpsc::UnboundedSender<(RequestContext, String, Message)>,
}

impl ChannelActorService {
    /// The service and the receiver observing its deliveries.
    pub(crate) fn new() -> (
        Self,
        mpsc::UnboundedReceiver<(RequestContext, String, Message)>,
    ) {
        let (sent, received) = mpsc::unbounded_channel();
        (Self { sent }, received)
    }
}

#[async_trait]
impl ActorService for ChannelActorService {
    async fn spawn_actor(
        &self,
        _ctx: &RequestContext,
        _spec: &plexspaces_proto::actor::v1::ActorSpawnSpec,
    ) -> Result<SpawnedActorRef, BoxError> {
        Err("spawn_actor not implemented for tests".into())
    }

    async fn send(
        &self,
        ctx: &RequestContext,
        actor_id: &str,
        message: Message,
    ) -> Result<String, plexspaces_service_traits::ActorSendError> {
        let _ = self.sent.send((ctx.clone(), actor_id.to_string(), message));
        Ok("message-id".to_string())
    }
}
