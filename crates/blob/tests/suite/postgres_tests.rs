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

//! The blob repository and service on PostgreSQL, running the same scenarios as the SQLite
//! suites. Every test is ignored unless a database is available:
//!
//! ```text
//! PLEXSPACES_TEST_POSTGRES_URL=postgres://postgres:pw@localhost:55434/postgres \
//!     cargo test -p plexspaces-blob --all-features -- --include-ignored postgres
//! ```
//!
//! The scenarios share one database (the unified migrations are applied to it), so they take
//! turns and each starts from an empty `blob_metadata` table.

use super::repository_scenarios::{self, repository_scenarios};
use super::service_scenarios::{self, service_scenarios};
use super::service_tests::{build_service, init_sqlx_drivers};
use plexspaces_blob::repository::sql::SqlBlobRepository;
use plexspaces_blob::BlobService;
use sqlx::{Any, Pool};
use std::path::Path;
use std::sync::Arc;
use tempfile::TempDir;

const URL_ENV: &str = "PLEXSPACES_TEST_POSTGRES_URL";

/// Serializes the scenarios, which share one database.
static DATABASE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// A migrated, empty repository over a multi-connection pool, as in production.
async fn empty_repository() -> Arc<SqlBlobRepository> {
    let url = std::env::var(URL_ENV).unwrap_or_else(|_| panic!("{URL_ENV} must be set"));
    init_sqlx_drivers();
    plexspaces_db::run_migrations(&url).await.unwrap();
    let pool: Pool<Any> = sqlx::any::AnyPoolOptions::new()
        .max_connections(8)
        .connect(&url)
        .await
        .unwrap();
    sqlx::query("TRUNCATE blob_metadata")
        .execute(&pool)
        .await
        .unwrap();
    Arc::new(SqlBlobRepository::new(pool).await.unwrap())
}

async fn empty_service() -> (Arc<BlobService>, TempDir) {
    build_service(empty_repository().await)
}

macro_rules! postgres_repository_tests {
    ($($scenario:ident),* $(,)?) => {
        $(
            #[tokio::test]
            #[ignore = "requires PostgreSQL: set PLEXSPACES_TEST_POSTGRES_URL"]
            async fn $scenario() {
                let _turn = DATABASE.lock().await;
                repository_scenarios::$scenario(empty_repository().await).await;
            }
        )*
    };
}

macro_rules! postgres_service_tests {
    ($($scenario:ident),* $(,)?) => {
        $(
            #[tokio::test]
            #[ignore = "requires PostgreSQL: set PLEXSPACES_TEST_POSTGRES_URL"]
            async fn $scenario() {
                let _turn = DATABASE.lock().await;
                let (service, dir) = empty_service().await;
                service_scenarios::$scenario(service, Path::new(dir.path())).await;
            }
        )*
    };
}

mod repository {
    use super::*;
    repository_scenarios!(postgres_repository_tests);
}

mod service {
    use super::*;
    service_scenarios!(postgres_service_tests);

    #[tokio::test]
    #[ignore = "requires PostgreSQL: set PLEXSPACES_TEST_POSTGRES_URL"]
    async fn test_concurrent_uploads_of_one_name_leave_exactly_one_blob() {
        let _turn = DATABASE.lock().await;
        let (service, dir) = empty_service().await;
        service_scenarios::test_concurrent_uploads_of_one_name_leave_exactly_one_blob(
            service,
            dir.path(),
            16,
        )
        .await;
    }
}
