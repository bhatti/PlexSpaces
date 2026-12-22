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

//! Parent-child (supervision hierarchy) bookkeeping.
//!
//! Invariant: a child has at most one parent, and both maps change under one pair of locks.

use super::registry::ScopedActorKey;
use super::ActorRegistry;
use crate::{ActorId, RequestContext, RequestContextExt};

impl ActorRegistry {
    /// Records that `child_id` is supervised by `parent_id`, within the tenant of `ctx`.
    ///
    /// A child has at most one parent: registering it under a new parent first removes it
    /// from the old parent's children list. Supervisors use this to enumerate children for
    /// graceful shutdown and subtree operations.
    pub async fn register_parent_child(
        &self,
        ctx: &RequestContext,
        parent_id: &ActorId,
        child_id: &ActorId,
    ) {
        let parent_key = ScopedActorKey::new(ctx, parent_id);
        let child_key = ScopedActorKey::new(ctx, child_id);

        // Both maps are updated under the same pair of locks (parent_to_children first) so a
        // concurrent reader never sees a child listed under two parents.
        let mut parent_to_children = self.parent_to_children.write().await;
        let mut child_to_parent = self.child_to_parent.write().await;
        if let Some(old_parent) = child_to_parent.insert(child_key, parent_id.clone()) {
            let old_key = ScopedActorKey::for_tenant(ctx.tenant_id(), &old_parent);
            if let Some(old_children) = parent_to_children.get_mut(&old_key) {
                old_children.retain(|id| id != child_id);
                if old_children.is_empty() {
                    parent_to_children.remove(&old_key);
                }
            }
        }
        parent_to_children
            .entry(parent_key)
            .or_default()
            .push(child_id.clone());
        drop(child_to_parent);
        drop(parent_to_children);

        metrics::counter!("plexspaces_actor_parent_child_registered_total",
            "tenant_id" => ctx.tenant_id().to_string(),
            "namespace" => ctx.namespace().to_string()
        )
        .increment(1);
        if tracing::enabled!(tracing::Level::TRACE) {
            tracing::trace!("Registered parent-child relationship");
        }
    }

    /// Removes the parent-child relationship when a child is terminated or removed.
    pub async fn unregister_parent_child(
        &self,
        ctx: &RequestContext,
        parent_id: &ActorId,
        child_id: &ActorId,
    ) {
        let parent_key = ScopedActorKey::new(ctx, parent_id);
        let child_key = ScopedActorKey::new(ctx, child_id);

        let mut parent_to_children = self.parent_to_children.write().await;
        let mut child_to_parent = self.child_to_parent.write().await;
        child_to_parent.remove(&child_key);
        if let Some(children) = parent_to_children.get_mut(&parent_key) {
            children.retain(|id| id != child_id);
            if children.is_empty() {
                parent_to_children.remove(&parent_key);
            }
        }
        drop(child_to_parent);
        drop(parent_to_children);

        metrics::counter!("plexspaces_actor_parent_child_unregistered_total",
            "tenant_id" => ctx.tenant_id().to_string(),
            "namespace" => ctx.namespace().to_string()
        )
        .increment(1);
        if tracing::enabled!(tracing::Level::TRACE) {
            tracing::trace!("Unregistered parent-child relationship");
        }
    }

    /// Returns the direct children of `parent_id` in the tenant of `ctx` (tests inspect the
    /// hierarchy through it).
    #[cfg(test)]
    pub(crate) async fn get_children(
        &self,
        ctx: &RequestContext,
        parent_id: &ActorId,
    ) -> Vec<ActorId> {
        let key = ScopedActorKey::new(ctx, parent_id);
        let map = self.parent_to_children.read().await;
        map.get(&key).cloned().unwrap_or_default()
    }

    /// Returns the parent of `child_id` in the tenant of `ctx`, if it has one (tests inspect the
    /// hierarchy through it).
    #[cfg(test)]
    pub(crate) async fn get_parent(
        &self,
        ctx: &RequestContext,
        child_id: &ActorId,
    ) -> Option<ActorId> {
        let key = ScopedActorKey::new(ctx, child_id);
        self.child_to_parent.read().await.get(&key).cloned()
    }
}
