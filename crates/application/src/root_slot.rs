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

//! The root supervisor of a started application tree, shared by both application kinds.
//!
//! A `Supervisor` is a cheap handle onto shared state, so the slot holds a clone and every read
//! (`failure`, `shutdown_by`) takes `&self`: nothing waits for a lock while a stop is running.

use plexspaces_actor::Supervisor;
use tokio::sync::watch;

/// The installed root supervisor, if any.
#[derive(Default)]
pub(crate) struct RootSlot(std::sync::Mutex<Option<Supervisor>>);

impl RootSlot {
    /// Installs `root` and returns the tree it replaces, which the caller must stop.
    pub(crate) fn install(&self, root: Supervisor) -> Option<Supervisor> {
        self.slot().replace(root)
    }

    /// The installed root, if any.
    pub(crate) fn get(&self) -> Option<Supervisor> {
        self.slot().clone()
    }

    /// Forgets the installed root.
    pub(crate) fn clear(&self) {
        *self.slot() = None;
    }

    /// Whether a root is installed.
    pub(crate) fn is_installed(&self) -> bool {
        self.slot().is_some()
    }

    /// The root's failure latch: set once a child is gone for good and no supervisor above can
    /// rebuild it. `None` while no tree is installed.
    pub(crate) fn failure(&self) -> Option<watch::Receiver<bool>> {
        self.get().map(|root| root.failure())
    }

    /// Whether the tree lost a child for good.
    pub(crate) fn has_failed(&self) -> bool {
        self.failure().is_some_and(|failure| *failure.borrow())
    }

    fn slot(&self) -> std::sync::MutexGuard<'_, Option<Supervisor>> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use plexspaces_actor::{ActorId, SupervisionStrategy};

    async fn supervisor(name: &str) -> Supervisor {
        let registry = std::sync::Arc::new(plexspaces_actor::ActorRegistry::new(
            "test-node".to_string(),
            plexspaces_actor::in_memory_object_registry().await,
            std::sync::Arc::new(plexspaces_actor::NoMetricScopes),
        ));
        let id = ActorId::new(name, "supervisor", "ns", "test-node").unwrap();
        Supervisor::new(
            id,
            SupervisionStrategy::OneForOne {
                max_restarts: 1,
                within_seconds: 1,
            },
            registry,
            std::sync::Arc::new(plexspaces_facet::FacetRegistry::new()),
        )
        .0
    }

    #[tokio::test]
    async fn an_empty_slot_has_no_failure_and_is_not_failed() {
        let slot = RootSlot::default();

        assert!(!slot.is_installed());
        assert!(slot.failure().is_none());
        assert!(!slot.has_failed());
    }

    #[tokio::test]
    async fn installing_returns_the_previous_root_and_clearing_forgets_it() {
        let slot = RootSlot::default();
        let first = supervisor("first").await;
        let second = supervisor("second").await;
        assert!(slot.install(first.clone()).is_none());

        let previous = slot.install(second.clone()).expect("the first root");

        assert!(previous.failure().same_channel(&first.failure()));
        assert!(slot
            .failure()
            .expect("installed")
            .same_channel(&second.failure()));
        slot.clear();
        assert!(slot.get().is_none());
    }
}
