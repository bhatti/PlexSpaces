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

//! Shared unit-test doubles for the narrow service traits injected into journaling facets.
//!
//! # Purpose
//! `TimerFacet`, `ReminderFacet` and their factories receive `ActorService`,
//! `ActorStateChecker` and `ActorFactory` through their constructors. These minimal
//! doubles let unit tests build them without a node.

use async_trait::async_trait;
use plexspaces_common::RequestContext;
use plexspaces_proto::common::v1::Message;
use plexspaces_service_traits::{
    ActorFactory, ActorId, SpawnedActorRef, ActorService, ActorStateChecker, MessageSender,
};
use std::sync::Arc;

type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// `ActorService` that accepts every message and cannot spawn.
pub(crate) struct MockActorService;

#[async_trait]
impl ActorService for MockActorService {
    async fn spawn_actor(
        &self,
        _ctx: &RequestContext,
        _spec: &plexspaces_proto::actor::v1::ActorSpawnSpec,
    ) -> Result<SpawnedActorRef, BoxError> {
        Err("spawn_actor not implemented for tests".into())
    }

    async fn send(
        &self,
        _ctx: &RequestContext,
        _actor_id: &str,
        _message: Message,
    ) -> Result<String, plexspaces_service_traits::ActorSendError> {
        Ok("message-id".to_string())
    }
}

/// `ActorStateChecker` that reports every actor as active.
pub(crate) struct MockStateChecker;

#[async_trait]
impl ActorStateChecker for MockStateChecker {
    async fn is_actor_state_active(&self, _ctx: &RequestContext, _actor_id: &ActorId) -> bool {
        true
    }
}

/// `ActorFactory` whose activation and stop succeed and whose spawn is unsupported.
pub(crate) struct MockActorFactory;

#[async_trait]
impl ActorFactory for MockActorFactory {
    async fn activate_virtual_actor(
        &self,
        _ctx: &RequestContext,
        _actor_id: &ActorId,
    ) -> Result<(), plexspaces_service_traits::ActorFactoryError> {
        Ok(())
    }

    async fn spawn_actor(
        &self,
        _ctx: &RequestContext,
        _spec: &plexspaces_proto::actor::v1::ActorSpawnSpec,
        _facets: Vec<Box<dyn plexspaces_facet::Facet>>,
    ) -> Result<Arc<dyn MessageSender>, plexspaces_service_traits::ActorFactoryError> {
        Err("spawn_actor not implemented for tests".into())
    }

    async fn stop_actor(
        &self,
        _ctx: &RequestContext,
        _actor_id: &ActorId,
    ) -> Result<(), plexspaces_service_traits::ActorFactoryError> {
        Ok(())
    }
}
