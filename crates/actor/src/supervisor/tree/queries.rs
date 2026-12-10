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

//! Read-only views of a supervisor: statistics and its children.

use super::super::{ChildCount, ChildInfo};
use std::sync::Arc;

use super::super::Supervisor;
use crate::{ActorError, ActorId};
use plexspaces_proto::supervision::v1::SupervisorStats;

impl Supervisor {
    /// Get supervisor statistics
    pub async fn stats(&self) -> SupervisorStats {
        let guard = self.stats.read().await;
        guard.clone()
    }

    /// List all children
    ///
    /// ## Purpose
    /// Returns information about all children managed by this supervisor.
    /// This is the Erlang/OTP `supervisor:which_children/1` equivalent.
    ///
    /// ## Returns
    /// Vector of child information (ID, type, status)
    pub async fn which_children(&self) -> Vec<ChildInfo> {
        use plexspaces_proto::supervision::v1::ChildStatus;

        let mut result = Vec::new();

        // Get actor children
        let children = self.children.read().await;
        for (id, child) in children.iter() {
            let status = if child.handle.is_some() {
                ChildStatus::ChildStatusRunning
            } else {
                ChildStatus::ChildStatusStopped
            };

            result.push(ChildInfo {
                child_id: id.to_string(),
                role: child.spec.role().to_string(),
                status: status as i32,
                restart_count: child.restart_count,
            });
        }
        drop(children);

        // Get supervisor children
        let child_supervisors = self.child_supervisors.read().await;
        for (id, supervised) in child_supervisors.iter() {
            let status = if supervised.handle.is_some() {
                ChildStatus::ChildStatusRunning
            } else {
                ChildStatus::ChildStatusStopped
            };

            result.push(ChildInfo {
                child_id: id.to_string(),
                role: "supervisor".to_string(),
                status: status as i32,
                restart_count: supervised.restart_count,
            });
        }

        result
    }

    /// The types of the facets attached to the live instance of worker `id`, or `None` when
    /// there is no such worker. Shows what the supervisor attached from the child spec.
    pub async fn child_facet_types(&self, id: &ActorId) -> Option<Vec<String>> {
        let actor = self.children.read().await.get(id)?.actor.clone();
        let facets = actor.read().await.list_facets().await;
        Some(facets)
    }

    /// Count children by type
    ///
    /// ## Purpose
    /// Returns counts of children grouped by type.
    /// This is the Erlang/OTP `supervisor:count_children/1` equivalent.
    ///
    /// ## Returns
    /// ChildCount with actor and supervisor counts
    pub async fn count_children(&self) -> ChildCount {
        let children = self.children.read().await;
        let child_supervisors = self.child_supervisors.read().await;

        ChildCount {
            actors: children.len() as u32,
            supervisors: child_supervisors.len() as u32,
            total: (children.len() + child_supervisors.len()) as u32,
        }
    }

    /// Get child specification
    ///
    /// ## Purpose
    /// Returns the ChildSpec for a given child ID.
    /// This is the Erlang/OTP `supervisor:get_childspec/2` equivalent.
    ///
    /// ## Arguments
    /// * `child_id` - ID of the child
    ///
    /// ## Returns
    /// Some(ChildSpec) if child exists, None otherwise
    pub async fn get_childspec(&self, child_id: &str) -> Option<crate::child_spec::ChildSpec> {
        // An id that is not canonical names no child.
        let actor_id = ActorId::from_canonical(child_id).ok()?;

        if let Some(child) = self.children.read().await.get(&actor_id) {
            return Some(child.spec.clone());
        }

        // A nested supervisor keeps no spec of its own: a read-only one carries its id.
        if self.child_supervisors.read().await.contains_key(&actor_id) {
            return Some(crate::child_spec::ChildSpec::supervisor(
                actor_id,
                Arc::new(|| {
                    Box::pin(async move {
                        Err(ActorError::InvalidState(
                            "get_childspec() returns read-only spec".to_string(),
                        ))
                    })
                }),
            ));
        }

        None
    }
}
