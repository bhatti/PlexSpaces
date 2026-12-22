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

//! Starting a supervised subtree again from its declared specs.

use std::sync::Arc;

use tokio::sync::RwLock;

use super::super::{Supervisor, SupervisorError};
use crate::child_spec::BoxFuture;

impl Supervisor {
    /// Stops what still runs below this supervisor and starts every declared worker again from
    /// its spec, then does the same in each child supervisor, and clears the failure latch.
    ///
    /// This is what a parent does for a child supervisor that spent its restart budget: the
    /// workers it lost for good are declared, not running, so starting the supervisor's own
    /// task again would restore nothing. Boxed because the subtree is walked recursively.
    ///
    /// # Errors
    /// The first worker that cannot start; the ones before it run, every spec stays declared and
    /// the latch stays set.
    pub(in crate::supervisor) fn rebuild_subtree(
        &self,
    ) -> BoxFuture<'_, Result<(), SupervisorError>> {
        Box::pin(async move {
            // A tree that is shutting down is never rebuilt: the children would outlive the stop.
            self.ensure_open()?;
            // Workers only: child supervisors stay registered and rebuild themselves below.
            self.unregister_actor_children().await;
            let running = self.take_child_actors().await;
            self.stop_in_reverse_start_order(Vec::new(), running, self.default_deadline())
                .await?;

            // Cloned, not taken: a spec stays declared until its child runs, so a start that
            // fails here loses no spec for the next rebuild.
            let specs: Vec<crate::ChildSpec> =
                self.declared.read().await.values().cloned().collect();
            for spec in specs {
                self.add_child(spec).await?;
            }

            let nested: Vec<Arc<RwLock<Supervisor>>> = self
                .child_supervisors
                .read()
                .await
                .values()
                .map(|supervised| supervised.supervisor.clone())
                .collect();
            for child in nested {
                child.read().await.rebuild_subtree().await?;
            }
            self.failed.send_replace(false);
            Ok(())
        })
    }
}
