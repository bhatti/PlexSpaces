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

//! Tests for the object registry service layer, run against an in-memory SQLite repository.

use super::*;
use crate::{DiscoverOptions, RegisterResult};
use plexspaces_common::{RequestContext, RequestContextExt};
use plexspaces_proto::object_registry::v1::{HealthStatus, ObjectRegistration, ObjectType};
use std::sync::Arc;

mod alias_tests;
mod config_tests;
mod error_tests;
mod health_tests;
mod metrics_tests;
mod registry_tests;
mod scope_tests;

/// Registry over a fresh in-memory SQLite repository.
async fn new_registry() -> ObjectRegistryImpl {
    let repo = Arc::new(
        SqliteObjectRegistryRepository::new(":memory:", Arc::new(plexspaces_common::SystemClock))
            .await
            .unwrap(),
    );
    ObjectRegistryImpl::new(repo)
}

fn create_test_registration(object_id: &str, object_type: ObjectType) -> ObjectRegistration {
    ObjectRegistration {
        object_id: object_id.to_string(),
        object_type: object_type as i32,
        grpc_address: "http://test-node:8000".to_string(),
        object_category: "GenServer".to_string(),
        health_status: HealthStatus::HealthStatusHealthy as i32,
        ..Default::default()
    }
}
