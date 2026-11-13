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

//! SQL-based journal storage (SQLite and PostgreSQL).
//!
//! ## Purpose
//! Durable, transactional journal storage on relational databases.
//!
//! ## Architecture Context
//! [`SqliteJournalStorage`] (feature `sqlite-backend`) and [`PostgresJournalStorage`]
//! (feature `postgres-backend`) implement
//! [`JournalStorage`](plexspaces_service_traits::JournalStorage) over the tables
//! `journal_entries`, `checkpoints`, `actor_events` and `reminders`. SQL-dialect-independent
//! logic (append retry, reminder columns, stats gathering, purge scoping) lives in
//! the private `support` module, shared by both. Both schemas come from the unified
//! migrations in `db/migrations`: SQLite applies them when the store connects, PostgreSQL
//! expects the node (or `plexspaces_db::run_migrations`) to have applied them.
//! Storage-assigned sequences are computed by the database inside the `INSERT`, so any
//! number of writers (threads, processes, nodes) can append to one actor safely.
//!
//! ## Performance Characteristics
//! - Append entry: O(1) with index update
//! - Replay: sequential scan on `(actor_id, sequence)`
//! - Checkpoint lookup: index scan on `(actor_id, sequence DESC)`
//! - Truncate: O(m) where m = entries deleted

mod support;

#[cfg(feature = "sqlite-backend")]
mod sqlite;
#[cfg(feature = "sqlite-backend")]
pub use sqlite::SqliteJournalStorage;

#[cfg(feature = "postgres-backend")]
mod postgres;
#[cfg(feature = "postgres-backend")]
pub use postgres::PostgresJournalStorage;

#[cfg(all(test, feature = "sqlite-backend"))]
mod tests;
