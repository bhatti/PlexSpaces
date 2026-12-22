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

//! In-memory object registry for tests that construct an [`ActorRegistry`](crate::ActorRegistry).
//!
//! Compiled for this crate's own tests and, through the `test-support` feature, for the
//! dev-dependencies of other crates. Production code never links it.

use crate::actor_context::ObjectRegistry;
use crate::object_registry::{ObjectRegistryImpl, SqliteObjectRegistryRepository};
use plexspaces_common::{Clock, SystemClock};
use std::sync::Arc;

/// Builds an object registry backed by a private in-memory SQLite database that reads the
/// system clock. For tests that do not depend on registry time (most of them); a test that
/// compares heartbeats uses [`in_memory_object_registry_with_clock`].
pub async fn in_memory_object_registry() -> Arc<dyn ObjectRegistry> {
    in_memory_object_registry_with_clock(Arc::new(SystemClock)).await
}

/// Builds an object registry backed by a private in-memory SQLite database that reads `clock`
/// (the registry takes its time from its repository).
pub async fn in_memory_object_registry_with_clock(
    clock: Arc<dyn Clock>,
) -> Arc<dyn ObjectRegistry> {
    let repo = Arc::new(
        SqliteObjectRegistryRepository::new(":memory:", clock)
            .await
            .expect("in-memory object registry repository"),
    );
    Arc::new(ObjectRegistryImpl::new(repo))
}
