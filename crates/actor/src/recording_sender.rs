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

//! A [`MessageSender`] for tests that reports every delivered message on a channel, so a test
//! waits for a delivery (a `__DOWN__`, an `__EXIT__`) instead of sleeping.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use plexspaces_proto::common::v1::Message;
use tokio::sync::mpsc;

use crate::{ActorStateHandle, MessageSender, RequestContext};

/// Sender of a registered test actor that forwards each delivered message to a channel.
pub(crate) struct RecordingSender {
    tenant: String,
    state: Mutex<Option<Arc<dyn ActorStateHandle>>>,
    delivered: mpsc::UnboundedSender<Message>,
}

impl RecordingSender {
    /// A sender for an actor of `tenant`, and the receiver of the messages delivered to it.
    pub(crate) fn new(tenant: &str) -> (Arc<Self>, mpsc::UnboundedReceiver<Message>) {
        let (delivered, receiver) = mpsc::unbounded_channel();
        let sender = Arc::new(Self {
            tenant: tenant.to_string(),
            state: Mutex::default(),
            delivered,
        });
        (sender, receiver)
    }
}

#[async_trait]
impl MessageSender for RecordingSender {
    async fn tell(
        &self,
        _ctx: &RequestContext,
        message: Message,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        // A receiver that was dropped means the test is not interested in deliveries.
        self.delivered.send(message).ok();
        Ok(())
    }

    fn tenant_id(&self) -> Option<&str> {
        Some(&self.tenant)
    }

    fn local_state_handle(&self) -> Option<Arc<dyn ActorStateHandle>> {
        self.state.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    async fn set_local_state_handle(&self, handle: Option<Arc<dyn ActorStateHandle>>) {
        *self.state.lock().unwrap_or_else(|p| p.into_inner()) = handle;
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}
