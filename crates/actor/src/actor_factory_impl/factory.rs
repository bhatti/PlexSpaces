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

//! The factory type, its service lookups and the `ActorFactory` trait implementation.

use std::sync::Arc;

use async_trait::async_trait;
use plexspaces_common::ServiceNameExt;

use crate::{
    ActorFactory, ActorId, ActorRegistry, MessageSender, RequestContext, Service,
    ServiceLocator as ServiceLocatorTrait, VirtualActorManager,
};

/// Error type of factory operations.
pub(super) type FactoryError = plexspaces_service_traits::ActorFactoryError;

/// The node's [`ActorFactory`]: spawns, activates and stops actors using services from the
/// `ServiceLocator`.
///
/// # Examples
/// ```rust,no_run
/// # use std::sync::Arc;
/// # use plexspaces_actor::{ActorFactory, ActorFactoryImpl, RequestContext, ServiceLocator};
/// # use plexspaces_proto::actor::v1::ActorSpawnSpec;
/// # async fn demo(locator: Arc<dyn ServiceLocator>, ctx: &RequestContext) -> Result<(), Box<dyn std::error::Error>> {
/// let factory = ActorFactoryImpl::new(locator, None);
/// let sender = factory.spawn_actor(ctx, &ActorSpawnSpec::default(), vec![]).await?;
/// # let _ = sender;
/// # Ok(())
/// # }
/// ```
pub struct ActorFactoryImpl {
    pub(super) service_locator: Arc<dyn ServiceLocatorTrait>,
    /// Opens the durable channel of an actor that sets `enable_persistence`; `None` when the
    /// node has no channel repository, which makes such a spawn fail.
    pub(super) channel_repository: Option<Arc<dyn plexspaces_channel::ChannelRepository>>,
    /// The idempotency stores of the actors that opted in to deduplication.
    pub(super) idempotency: super::idempotency::IdempotencyStoreProvider,
}

impl ActorFactoryImpl {
    /// Creates a factory. `channel_repository` is needed only for actors with durable mailboxes.
    pub fn new(
        service_locator: Arc<dyn ServiceLocatorTrait>,
        channel_repository: Option<Arc<dyn plexspaces_channel::ChannelRepository>>,
    ) -> Self {
        Self {
            service_locator,
            channel_repository,
            idempotency: Default::default(),
        }
    }

    /// Like [`Self::new`], wrapped in an `Arc`.
    pub async fn new_arc(
        service_locator: Arc<dyn ServiceLocatorTrait>,
        channel_repository: Option<Arc<dyn plexspaces_channel::ChannelRepository>>,
    ) -> Arc<Self> {
        Arc::new(Self::new(service_locator, channel_repository))
    }

    /// The node's actor registry.
    pub(super) async fn actor_registry(&self) -> Result<Arc<ActorRegistry>, FactoryError> {
        self.service_locator.actor_registry().await.ok_or_else(|| {
            "ActorRegistry not found in ServiceLocator"
                .to_string()
                .into()
        })
    }

    /// The node's virtual actor manager.
    pub(super) async fn virtual_actor_manager(
        &self,
    ) -> Result<Arc<VirtualActorManager>, FactoryError> {
        self.service_locator
            .virtual_actor_manager()
            .await
            .ok_or_else(|| {
                "VirtualActorManager not found in ServiceLocator"
                    .to_string()
                    .into()
            })
    }

    /// The node's facet manager.
    pub(super) async fn facet_manager(
        &self,
    ) -> Result<Arc<plexspaces_facet::FacetManager>, FactoryError> {
        let wrapper = self
            .service_locator
            .get_facet_manager()
            .await
            .ok_or_else(|| "FacetManager not found in ServiceLocator".to_string())?;
        Ok(wrapper.inner_clone())
    }
}

#[async_trait]
impl ActorFactory for ActorFactoryImpl {
    async fn activate_virtual_actor(
        &self,
        ctx: &RequestContext,
        actor_id: &ActorId,
    ) -> Result<(), FactoryError> {
        self.activate_virtual(ctx, actor_id).await
    }

    async fn spawn_actor(
        &self,
        ctx: &RequestContext,
        spawn_spec: &plexspaces_proto::actor::v1::ActorSpawnSpec,
        facets: Vec<Box<dyn plexspaces_facet::Facet>>,
    ) -> Result<Arc<dyn MessageSender>, FactoryError> {
        self.spawn_from_spec(ctx, spawn_spec, facets).await
    }

    async fn stop_actor(
        &self,
        ctx: &RequestContext,
        actor_id: &ActorId,
    ) -> Result<(), FactoryError> {
        self.stop_actor_impl(ctx, actor_id).await
    }
}

impl Service for ActorFactoryImpl {
    fn service_name(&self) -> String {
        crate::ServiceName::ServiceNameActorFactoryImpl
            .as_str()
            .to_string()
    }
}

/// Registry refusals keep their kind; anything else is an unclassified failure whose text is
/// only logged by the caller.
impl From<crate::ActorRegistryError> for FactoryError {
    fn from(error: crate::ActorRegistryError) -> Self {
        use crate::ActorRegistryError as E;
        match error {
            E::LimitReached(text) => Self::LimitReached(text),
            E::ActorNotFound(id) => Self::NotFound(id),
            E::NamespaceNotAllowed => Self::ScopeViolation(error.to_string()),
            other => Self::Other(other.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ActorRegistryError as R;

    #[test]
    fn registry_refusals_keep_their_kind() {
        let cap = FactoryError::from(R::LimitReached("the actor limit of the tenant is reached"));
        assert_eq!(
            cap,
            FactoryError::LimitReached("the actor limit of the tenant is reached")
        );
        assert_eq!(
            FactoryError::from(R::ActorNotFound("a@n".into())),
            FactoryError::NotFound("a@n".into())
        );
        assert!(matches!(
            FactoryError::from(R::NamespaceNotAllowed),
            FactoryError::ScopeViolation(_)
        ));
        assert!(matches!(
            FactoryError::from(R::Timeout),
            FactoryError::Other(_)
        ));
    }
}
