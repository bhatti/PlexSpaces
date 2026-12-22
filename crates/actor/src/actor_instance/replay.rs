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

//! Adapters that connect an actor's behavior to the durability facet: journal replay goes
//! through `handle_message`, checkpoints through the behavior's checkpoint hooks.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use plexspaces_journaling::{CheckpointStateAdapter, JournalError, JournalResult, ReplayHandler};
use plexspaces_proto::common::v1::Message;
use tokio::sync::RwLock;

use crate::{Actor as ActorTrait, ActorContext};

/// [`ReplayHandler`] that replays journaled messages through the actor's `handle_message`, so
/// state recovery runs the same code as live processing.
pub(super) struct ActorReplayHandler {
    pub(super) behavior: Arc<RwLock<Box<dyn ActorTrait>>>,
    pub(super) context: Arc<ActorContext>,
    /// Set while a replay is running so the behavior can suppress external side effects.
    pub(super) replay_signal: Option<Arc<AtomicBool>>,
}

#[async_trait]
impl ReplayHandler for ActorReplayHandler {
    async fn on_replay_start(&self) {
        if let Some(signal) = &self.replay_signal {
            signal.store(true, Ordering::Release);
        }
    }

    async fn on_replay_end(&self) {
        if let Some(signal) = &self.replay_signal {
            signal.store(false, Ordering::Release);
        }
    }

    async fn replay_message(
        &self,
        message: Message,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let mut behavior = self.behavior.write().await;
        behavior
            .handle_message(&self.context, message)
            .await
            .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>)
    }
}

/// [`CheckpointStateAdapter`] that captures and restores state through the behavior's
/// checkpoint hooks.
pub(super) struct ActorCheckpointStateAdapter {
    pub(super) behavior: Arc<RwLock<Box<dyn ActorTrait>>>,
    pub(super) context: Arc<ActorContext>,
}

#[async_trait]
impl CheckpointStateAdapter for ActorCheckpointStateAdapter {
    async fn capture_state(&self) -> JournalResult<Option<Vec<u8>>> {
        let mut behavior = self.behavior.write().await;
        behavior
            .capture_checkpoint_state(&self.context)
            .await
            .map_err(|e| {
                JournalError::Serialization(format!("Failed to capture checkpoint state: {e}"))
            })
    }

    async fn restore_state(&self, state_data: &[u8]) -> JournalResult<bool> {
        let mut behavior = self.behavior.write().await;
        behavior
            .restore_checkpoint_state(&self.context, state_data)
            .await
            .map_err(|e| {
                JournalError::Serialization(format!("Failed to restore checkpoint state: {e}"))
            })
    }
}
