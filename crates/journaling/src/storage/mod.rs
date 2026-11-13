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

//! Journal storage backends
//!
//! ## Purpose
//! Re-exports the `JournalStorage` trait and the feature-gated backends that persist
//! journal entries, checkpoints, actor events and reminders.
//!
//! ## Backends
//! - [`SqliteJournalStorage`] (`sqlite-backend`, default): SQLite with WAL mode, schema applied on connect; use `:memory:` for tests
//! - [`PostgresJournalStorage`] (`postgres-backend`): PostgreSQL, schema from `db/migrations/postgres`
//! - `DynamoDBJournalStorage` (`ddb-backend`): DynamoDB, tables created on first use; see its module for key design and limits
//!
//! [`create_journal_storage_from_shared_db`] picks SQLite or PostgreSQL from the node's
//! shared database config.

use plexspaces_common::{resolve_shared_db_backend, SharedDbBackend};
use plexspaces_proto::storage::v1::SharedDbConfig;
use plexspaces_service_traits::{JournalError, JournalResult};
use std::sync::Arc;

// Re-export JournalStorage trait from service-traits
pub use plexspaces_service_traits::JournalStorage;

#[cfg(any(
    feature = "sqlite-backend",
    feature = "postgres-backend",
    feature = "ddb-backend"
))]
pub(crate) mod support;
#[cfg(all(
    test,
    any(
        feature = "sqlite-backend",
        feature = "postgres-backend",
        feature = "ddb-backend"
    )
))]
mod support_tests;

#[cfg(any(feature = "postgres-backend", feature = "sqlite-backend"))]
pub mod sql;

#[cfg(feature = "sqlite-backend")]
pub use sql::SqliteJournalStorage;

#[cfg(feature = "postgres-backend")]
pub use sql::PostgresJournalStorage;

#[cfg(feature = "ddb-backend")]
mod ddb;
#[cfg(feature = "ddb-backend")]
pub use ddb::DynamoDBJournalStorage;

/// Create journal storage from shared database config.
///
/// This is the canonical construction path for journal storage in runtime
/// initialization and application setup. An empty or unrecognised connection string is a
/// configuration error, never a silent in-memory fallback.
pub async fn create_journal_storage_from_shared_db(
    config: &SharedDbConfig,
) -> JournalResult<Arc<dyn JournalStorage>> {
    match resolve_shared_db_backend(config).map_err(JournalError::InvalidConfiguration)? {
        SharedDbBackend::Postgres { connection_string } => {
            postgres_storage(&connection_string, config.pool_size).await
        }
        SharedDbBackend::Sqlite { database_path, .. } => sqlite_storage(&database_path).await,
    }
}

#[cfg(feature = "postgres-backend")]
async fn postgres_storage(
    connection_string: &str,
    pool_size: u32,
) -> JournalResult<Arc<dyn JournalStorage>> {
    Ok(Arc::new(
        PostgresJournalStorage::new(connection_string, pool_size).await?,
    ))
}

#[cfg(not(feature = "postgres-backend"))]
async fn postgres_storage(_: &str, _: u32) -> JournalResult<Arc<dyn JournalStorage>> {
    Err(JournalError::InvalidConfiguration(
        "PostgreSQL backend requires 'postgres-backend' feature".to_string(),
    ))
}

#[cfg(feature = "sqlite-backend")]
async fn sqlite_storage(database_path: &str) -> JournalResult<Arc<dyn JournalStorage>> {
    if database_path != ":memory:" {
        if let Some(parent) = std::path::Path::new(database_path)
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
        {
            tokio::fs::create_dir_all(parent).await.map_err(|e| {
                JournalError::InvalidConfiguration(format!(
                    "Failed to create database directory '{}': {}",
                    parent.display(),
                    e
                ))
            })?;
        }
    }
    Ok(Arc::new(SqliteJournalStorage::new(database_path).await?))
}

#[cfg(not(feature = "sqlite-backend"))]
async fn sqlite_storage(_: &str) -> JournalResult<Arc<dyn JournalStorage>> {
    Err(JournalError::InvalidConfiguration(
        "SQLite backend requires 'sqlite-backend' feature".to_string(),
    ))
}
