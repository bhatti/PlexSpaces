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

//! The node's outbox: durable store-and-forward of messages to other nodes (`runtime.outbox`).
//!
//! Startup builds the relay service when the release enables it, registers it on the locator
//! (`tell_reliable` and the WASM host find it there) and shutdown stops it. Delivery goes through
//! `ActorRegistry::tell`, so a relayed message takes the same local/remote routing, tenant
//! checks and mailbox-full signalling as a direct send.

use super::definition::Node;
use super::error::NodeError;
use async_trait::async_trait;
use plexspaces_actor::{ActorRegistry, ActorRegistryError, ServiceLocator as _};
use plexspaces_channel::outbox::service::{DeliveryFactory, OutboxRelayService};
use plexspaces_channel::outbox::{DeliveryError, MessageDelivery};
use plexspaces_common::RequestContext;
use plexspaces_proto::common::v1::Message;
use plexspaces_service_traits::ActorId;
use std::sync::Arc;
use std::time::Duration;

/// Delivers relayed messages through the actor registry in the message's scope.
struct RegistryDelivery {
    registry: Arc<ActorRegistry>,
    ctx: RequestContext,
}

#[async_trait]
impl MessageDelivery for RegistryDelivery {
    async fn deliver(&self, message: &Message) -> Result<(), DeliveryError> {
        let target = ActorId::from_canonical(&message.receiver_id)
            .map_err(|e| DeliveryError::Transient(format!("bad receiver id: {e}")))?;
        match self
            .registry
            .tell(&self.ctx, &target, message.clone())
            .await
        {
            Ok(()) => Ok(()),
            Err(error @ ActorRegistryError::MailboxFull { retry_after_ms, .. }) => {
                Err(DeliveryError::Capacity {
                    message: error.to_string(),
                    retry_after_ms,
                })
            }
            Err(error) => Err(DeliveryError::Transient(error.to_string())),
        }
    }
}

impl Node {
    /// Starts the outbox relay service when `runtime.outbox.enabled`; otherwise registers nothing
    /// and `tell_reliable` callers see the outbox as disabled.
    ///
    /// # Errors
    /// [`NodeError::ConfigError`] when the outbox is enabled but the node has no channel
    /// repository (no shared database), names an unsupported `channel_provider`, or the relay
    /// service cannot subscribe to the event bus.
    pub(super) async fn start_outbox(&self) -> Result<(), NodeError> {
        let Some(config) = self
            .service_locator
            .get_runtime_config()
            .await
            .and_then(|runtime| runtime.outbox)
            .filter(|outbox| outbox.enabled)
        else {
            return Ok(());
        };
        if !config.channel_provider.is_empty() {
            return Err(NodeError::ConfigError(
                "runtime.outbox.channel_provider is not supported: the outbox uses the shared database"
                    .to_string(),
            ));
        }
        let repository = self
            .service_locator
            .get_channel_repository()
            .await
            .ok_or_else(|| {
                NodeError::ConfigError(
                    "runtime.outbox needs the shared database's channel repository".to_string(),
                )
            })?;
        let registry = self.actor_registry().await?;
        let delivery: DeliveryFactory = Arc::new(move |ctx, _destination| {
            Arc::new(RegistryDelivery {
                registry: registry.clone(),
                ctx: ctx.clone(),
            })
        });
        let service = OutboxRelayService::start(
            &config,
            repository,
            self.service_locator.event_bus(),
            delivery,
            self.service_locator.clock(),
        )
        .await
        .map_err(|e| NodeError::ConfigError(format!("outbox: {e}")))?;
        self.service_locator.register_outbox_service(service).await;
        Ok(())
    }

    /// Stops the outbox relays; in-flight batches settle within `wait`. Runs with the pools, whose
    /// holders may still enqueue while they stop.
    pub(super) async fn stop_outbox(&self, wait: Duration) {
        if let Some(outbox) = self.service_locator.get_outbox_service().await {
            outbox.shutdown(wait).await;
        }
    }
}
