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

//! Building an actor from the builder's configuration, without spawning it.

use std::sync::Arc;

use plexspaces_channel::mailbox::Mailbox;

use super::ActorBuilder;
use crate::ActorId;
use crate::ActorInstance as ActorStruct;

impl ActorBuilder {
    /// Builds the actor without starting or registering it. Use [`Self::spawn`] to run it.
    ///
    /// Defaults: a ULID name if none was set, namespace `default`, and a mailbox sized from
    /// `config.mailbox` when set. Facets are attached after the actor exists.
    ///
    /// # Errors
    /// The actor id is invalid, the mailbox cannot be created, or a facet fails to attach.
    ///
    /// # Examples
    /// ```rust,ignore
    /// let actor = ActorBuilder::new(Box::new(MyBehavior::new()))
    ///     .with_name("my-actor")
    ///     .with_namespace("production")
    ///     .build(service_locator, node_id)
    ///     .await?;
    /// ```
    pub async fn build(
        self,
        service_locator: Arc<dyn crate::ServiceLocator>,
        node_id: &str,
    ) -> Result<ActorStruct, std::io::Error> {
        let (actor, facets) = self.build_without_facets(service_locator, node_id).await?;
        Self::attach_facets(&actor, facets).await?;
        Ok(actor)
    }

    /// Attaches `facets` to `actor`; a facet reads the actor id, tenant and namespace when it is
    /// attached, so the actor must already carry its final ones.
    pub(super) async fn attach_facets(
        actor: &ActorStruct,
        facets: Vec<Box<dyn plexspaces_facet::Facet>>,
    ) -> Result<(), std::io::Error> {
        for facet in facets {
            actor
                .attach_facet(facet)
                .await
                .map_err(|e| std::io::Error::other(format!("Failed to attach facet: {e}")))?;
        }
        Ok(())
    }

    /// [`build`](Self::build) without attaching the facets, which are returned for `spawn` to
    /// attach once the actor's node-level services (facet manager) are in place.
    pub(super) async fn build_without_facets(
        self,
        service_locator: Arc<dyn crate::ServiceLocator>,
        node_id: &str,
    ) -> Result<(ActorStruct, Vec<Box<dyn plexspaces_facet::Facet>>), std::io::Error> {
        let behavior_type = self.behavior.behavior_type();
        let mut spawn_spec = self.spawn_spec;
        let identity = spawn_spec.identity.take().unwrap_or_default();
        let actor_type = if identity.actor_type.is_empty() {
            behavior_type.actor_type_slug().into_owned()
        } else {
            identity.actor_type
        };
        let actor_name = if identity.name.is_empty() {
            ulid::Ulid::new().to_string()
        } else {
            identity.name
        };
        let namespace = if spawn_spec.namespace.is_empty() {
            "default".to_string()
        } else {
            spawn_spec.namespace.clone()
        };
        let actor_id =
            ActorId::new(actor_name, actor_type, namespace.clone(), node_id).map_err(|e| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("failed to construct actor id: {e}"),
                )
            })?;
        let tenant_id = spawn_spec.tenant_id.clone();

        let mailbox_config = crate::actor_factory_impl::mailbox_config_for(&spawn_spec);
        // The builder's mailbox is in-memory with no deduplication store; a setting it cannot
        // honor is an error, not a silent no-op.
        let unsupported = if mailbox_config.idempotency.is_some() {
            Some("mailbox.idempotency")
        } else if spawn_spec.config.as_ref().is_some_and(|c| c.enable_persistence) {
            Some("enable_persistence")
        } else {
            None
        };
        if let Some(setting) = unsupported {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("ActorBuilder does not support `{setting}`; spawn through the node's actor service"),
            ));
        }
        let mailbox_id = format!("mailbox_{actor_id}");
        let mailbox_pair = Mailbox::new(
            mailbox_config,
            mailbox_id,
            String::new(),
            String::new(),
            None,
            None,
        )
        .await
        .map_err(|e| std::io::Error::other(format!("Failed to create mailbox: {e}")))?;

        let context = crate::ActorContext::new(
            node_id.to_string(),
            tenant_id,
            namespace,
            service_locator,
            spawn_spec.config.map(Arc::new),
        );
        let actor = ActorStruct::new(actor_id, self.behavior, mailbox_pair, context);

        Ok((actor, self.facets))
    }
}
