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

//! Wrappers that let facet types act as `Service`s. The facet crate cannot implement this crate's
//! `Service` trait (that would be a dependency cycle), so the wrappers do it here.

use crate::Service;
use plexspaces_common::ServiceNameExt;
use std::sync::Arc;

/// `FacetRegistry` as a `Service`; derefs to the registry.
pub struct FacetRegistryServiceWrapper {
    inner: Arc<plexspaces_facet::FacetRegistry>,
}

/// `FacetManager` as a `Service`.
pub struct FacetManagerServiceWrapper {
    inner: Arc<plexspaces_facet::FacetManager>,
}

impl FacetManagerServiceWrapper {
    /// Wraps `manager`.
    pub fn new(manager: Arc<plexspaces_facet::FacetManager>) -> Self {
        Self { inner: manager }
    }

    /// The wrapped manager.
    pub fn inner(&self) -> &Arc<plexspaces_facet::FacetManager> {
        &self.inner
    }

    /// A cloned handle to the wrapped manager.
    pub fn inner_clone(&self) -> Arc<plexspaces_facet::FacetManager> {
        self.inner.clone()
    }

    /// Returns the facet container of the actor with canonical id `actor_id` in the caller's
    /// tenant, if any. The namespace is the one in the actor id; an id that is not canonical
    /// has no facets.
    pub async fn facet_container_for_actor(
        &self,
        ctx: &crate::RequestContext,
        actor_id: &str,
    ) -> Option<Arc<tokio::sync::RwLock<plexspaces_facet::FacetContainer>>> {
        use crate::RequestContextExt;
        let parsed = crate::ActorId::from_canonical(actor_id).ok()?;
        self.inner
            .get_facets(ctx.tenant_id(), parsed.namespace(), actor_id)
            .await
    }
}

impl Service for FacetManagerServiceWrapper {
    fn service_name(&self) -> String {
        crate::ServiceName::ServiceNameFacetManager
            .as_str()
            .to_string()
    }
}

impl FacetRegistryServiceWrapper {
    /// Wraps `registry`.
    pub fn new(registry: Arc<plexspaces_facet::FacetRegistry>) -> Self {
        Self { inner: registry }
    }

    /// The wrapped registry.
    pub fn inner(&self) -> &Arc<plexspaces_facet::FacetRegistry> {
        &self.inner
    }

    /// A cloned handle to the wrapped registry.
    pub fn inner_clone(&self) -> Arc<plexspaces_facet::FacetRegistry> {
        self.inner.clone()
    }
}

impl std::ops::Deref for FacetRegistryServiceWrapper {
    type Target = plexspaces_facet::FacetRegistry;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl Service for FacetRegistryServiceWrapper {
    fn service_name(&self) -> String {
        crate::ServiceName::ServiceNameFacetRegistry
            .as_str()
            .to_string()
    }
}
