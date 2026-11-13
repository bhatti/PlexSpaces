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

//! Tests for the process group registry, split by concern.

use super::*;
use crate::ActorId;
use plexspaces_keyvalue::sql::SqlKVStore;

// Test constants
pub(super) const TEST_TENANT: &str = "test-tenant";
pub(super) const TEST_NAMESPACE: &str = "test";
pub(super) const TEST_NODE_ID: &str = "test-node-1";

/// Helper function to create test RequestContext
pub(super) fn test_ctx() -> RequestContext {
    RequestContext::new_without_auth(TEST_TENANT.to_string(), TEST_NAMESPACE.to_string())
}

pub(super) fn test_actor_id(name: &str) -> ActorId {
    ActorId::new(name, "gen_server", TEST_NAMESPACE, TEST_NODE_ID)
        .expect("test actor IDs must be valid")
}

/// Helper function to create test registry (async because SqlKVStore::new_sqlite is async)
pub(super) async fn create_test_registry() -> ProcessGroupRegistry {
    let kv_store = Arc::new(SqlKVStore::new_sqlite("sqlite::memory:").await.unwrap());
    ProcessGroupRegistry::new(TEST_NODE_ID, kv_store)
}

mod authorization;
mod groups;
mod membership;
mod pubsub;
