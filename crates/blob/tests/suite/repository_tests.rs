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

//! Repository tests for blob metadata storage on SQLite; the scenarios are shared with the
//! PostgreSQL suite (see `repository_scenarios`).

use super::repository_scenarios::{self, repository_scenarios};
use super::service_tests::init_sqlx_drivers;
use plexspaces_blob::repository::sql::SqlBlobRepository;
use std::sync::Arc;

async fn create_test_repository() -> Arc<SqlBlobRepository> {
    init_sqlx_drivers();

    // An in-memory SQLite database lives on one connection, so the pool is limited to it.
    let any_pool = sqlx::any::AnyPoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();

    // Migrations are auto-applied in new()
    Arc::new(SqlBlobRepository::new(any_pool).await.unwrap())
}

macro_rules! sqlite_tests {
    ($($scenario:ident),* $(,)?) => {
        $(
            #[tokio::test]
            async fn $scenario() {
                repository_scenarios::$scenario(create_test_repository().await).await;
            }
        )*
    };
}

repository_scenarios!(sqlite_tests);
