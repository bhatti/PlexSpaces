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

//! # SQL object-registry repositories
//!
//! ## Purpose
//! Persistent, transactional storage for object registrations in SQLite (embedded) and
//! PostgreSQL (production), enabled by the `sql-backend` feature.
//!
//! ## Design
//! - Indexed columns (`object_type`, `node_id`, `health_status`, `last_heartbeat`, ...) serve
//!   queries; the full `ObjectRegistration` is preserved in `registration_blob`.
//! - Every query filters by `tenant_id` and `namespace` from the caller's `RequestContext`.
//! - `schema` owns the SQLite DDL, `common` the helpers both backends share.

mod common;
mod postgres;
mod schema;
mod sqlite;
#[cfg(test)]
mod tests;

pub use postgres::PostgresObjectRegistryRepository;
pub use sqlite::SqliteObjectRegistryRepository;
