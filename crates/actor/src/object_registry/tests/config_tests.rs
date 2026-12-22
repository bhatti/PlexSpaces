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

//! Repository factory selection from shared-database and storage-provider config.

use super::*;
use plexspaces_proto::storage::v1::{
    storage_provider_config, SharedDbConfig, SqliteBackendConfig, StorageProvider,
    StorageProviderConfig,
};

#[tokio::test]
async fn shared_db_sqlite_memory_creates_a_repository() {
    let config = SharedDbConfig {
        connection_string: "sqlite::memory:".to_string(),
        ..Default::default()
    };

    let repo = create_repository_from_shared_db(&config, Arc::new(plexspaces_common::SystemClock))
        .await
        .unwrap();
    assert!(Arc::strong_count(&repo) >= 1);
}

#[tokio::test]
async fn storage_config_sqlite_creates_a_repository() {
    let provider = StorageProviderConfig {
        provider: StorageProvider::StorageProviderSqlite as i32,
        config: Some(storage_provider_config::Config::Sqlite(
            SqliteBackendConfig {
                database_path: ":memory:".to_string(),
                ..Default::default()
            },
        )),
    };

    let repo = create_repository_from_storage_config(
        &provider,
        None,
        Arc::new(plexspaces_common::SystemClock),
    )
    .await
    .unwrap();
    assert!(Arc::strong_count(&repo) >= 1);
}

#[tokio::test]
async fn storage_config_unspecified_provider_requires_shared_db() {
    let provider = StorageProviderConfig::default();
    let err = create_repository_from_storage_config(
        &provider,
        None,
        Arc::new(plexspaces_common::SystemClock),
    )
    .await
    .err()
    .unwrap();
    assert!(matches!(err, RepositoryError::InvalidInput(_)));
}

#[tokio::test]
async fn storage_config_sqlite_provider_requires_sqlite_config() {
    let provider = StorageProviderConfig {
        provider: StorageProvider::StorageProviderSqlite as i32,
        config: None,
    };
    let err = create_repository_from_storage_config(
        &provider,
        None,
        Arc::new(plexspaces_common::SystemClock),
    )
    .await
    .err()
    .unwrap();
    assert!(matches!(err, RepositoryError::InvalidInput(_)));
}

#[tokio::test]
async fn storage_config_postgres_provider_requires_postgres_config() {
    let provider = StorageProviderConfig {
        provider: StorageProvider::StorageProviderPostgres as i32,
        config: None,
    };
    let err = create_repository_from_storage_config(
        &provider,
        None,
        Arc::new(plexspaces_common::SystemClock),
    )
    .await
    .err()
    .unwrap();
    assert!(matches!(err, RepositoryError::InvalidInput(_)));
}

#[tokio::test]
async fn storage_config_dynamodb_provider_requires_dynamodb_config() {
    let provider = StorageProviderConfig {
        provider: StorageProvider::StorageProviderDynamodb as i32,
        config: None,
    };
    let err = create_repository_from_storage_config(
        &provider,
        None,
        Arc::new(plexspaces_common::SystemClock),
    )
    .await
    .err()
    .unwrap();
    assert!(matches!(err, RepositoryError::InvalidInput(_)));
}
