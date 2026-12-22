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

//! Factory helper for creating a `ChannelRepository` from node-level shared DB config.
//!
//! ## Pattern
//! Mirrors `create_keyvalue_store_from_runtime` in `plexspaces-keyvalue` and
//! `create_repository_from_shared_db` in `plexspaces-actor` (`object_registry::config`).
//!
//! Call this once during node initialization with the same `SharedDbConfig` used
//! for journals and KV stores.  The resulting `Arc<dyn ChannelRepository>` is
//! registered with `ServiceLocatorImpl` and handed to the actor factory.

use crate::repository::ChannelRepository;
use crate::sql::SqlChannelRepository;
use crate::{ChannelError, ChannelResult};
use plexspaces_common::{resolve_shared_db_backend, SharedDbBackend};
use sqlx::postgres::PgPoolOptions;
use sqlx::sqlite::SqliteConnectOptions;
use std::str::FromStr;
use std::sync::Arc;

/// Create a `ChannelRepository` backed by the node-wide shared SQLite or PostgreSQL pool.
///
/// Opens a pool for the `SharedDbConfig` backend and applies the unified migrations
/// (idempotent when the node already ran them).
///
/// ## Errors
/// - [`ChannelError::BackendError`]: invalid config, connection failure, or migration failure
pub async fn create_channel_repository_from_shared_db(
    shared_db: &plexspaces_proto::storage::v1::SharedDbConfig,
) -> ChannelResult<Arc<dyn ChannelRepository>> {
    let backend = resolve_shared_db_backend(shared_db)
        .map_err(|e| ChannelError::BackendError(format!("Invalid shared DB config: {e}")))?;
    let repository = match backend {
        SharedDbBackend::Sqlite {
            connection_string, ..
        } => {
            let open_error = |e: &dyn std::fmt::Display| {
                ChannelError::BackendError(format!("Failed to open SQLite pool: {e}"))
            };
            let options =
                SqliteConnectOptions::from_str(&connection_string).map_err(|e| open_error(&e))?;
            let pool = plexspaces_db::connect_sqlite_pool(options, 4)
                .await
                .map_err(|e| open_error(&e))?;
            SqlChannelRepository::from_sqlite_pool(pool).await?
        }
        SharedDbBackend::Postgres { connection_string } => {
            let pool = PgPoolOptions::new()
                .max_connections(10)
                .connect(&connection_string)
                .await
                .map_err(|e| {
                    ChannelError::BackendError(format!("Failed to open PostgreSQL pool: {e}"))
                })?;
            SqlChannelRepository::from_postgres_pool(pool).await?
        }
    };
    Ok(Arc::new(repository))
}
