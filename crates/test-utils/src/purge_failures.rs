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

//! Services whose scoped purge fails, for tests of the cleanup that reports each failure.
//! Everything else they are asked for is an error, so a test that reaches it fails loudly.

use async_trait::async_trait;
use plexspaces_common::RequestContext;
use plexspaces_proto::actor::v1::ActorSpawnSpec;
use plexspaces_proto::common::v1::Message;
use plexspaces_service_traits::{
    ActorSendError, ActorService, JournalError, JournalResult, ScopedPurge, SpawnedActorRef,
};

type Failure = Box<dyn std::error::Error + Send + Sync>;

/// A scoped purge that fails.
#[derive(Debug, Default)]
pub struct PurgeFailingJournal;

#[async_trait]
impl ScopedPurge for PurgeFailingJournal {
    async fn purge_namespace(&self, _: &RequestContext) -> JournalResult<u64> {
        Err(JournalError::Storage("journal unavailable".to_string()))
    }
}

/// An actor service whose `purge_shard_groups_for_namespace` fails; sends and spawns are errors.
#[derive(Debug, Default)]
pub struct PurgeFailingActorService;

#[async_trait]
impl ActorService for PurgeFailingActorService {
    async fn send(
        &self,
        _: &RequestContext,
        _: &str,
        _: Message,
    ) -> Result<String, ActorSendError> {
        Err(ActorSendError::Failed("not used by this stub".to_string()))
    }

    async fn spawn_actor(
        &self,
        _: &RequestContext,
        _: &ActorSpawnSpec,
    ) -> Result<SpawnedActorRef, Failure> {
        Err("not used by this stub".into())
    }

    async fn purge_shard_groups_for_namespace(
        &self,
        _: &RequestContext,
        _: &str,
    ) -> Result<usize, Failure> {
        Err("shard groups unavailable".into())
    }
}
