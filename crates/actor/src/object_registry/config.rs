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

//! Builds the object registry repository from node configuration.
//!
//! Backends are chosen from `SharedDbConfig` / `StorageProviderConfig`; a backend whose cargo
//! feature is disabled yields a `Storage` error naming the feature.

use super::repository::{ObjectRegistryRepository, RepositoryError, RepositoryResult};
use plexspaces_common::{resolve_shared_db_backend, Clock, SharedDbBackend};
use plexspaces_proto::storage::v1::{
    storage_provider_config, SharedDbConfig, StorageProvider, StorageProviderConfig,
};
use std::sync::Arc;

/// Shared handle to a storage backend.
type SharedRepository = Arc<dyn ObjectRegistryRepository>;

#[cfg(feature = "sql-backend")]
async fn sqlite_repository(
    path: &str,
    clock: Arc<dyn Clock>,
) -> RepositoryResult<SharedRepository> {
    Ok(Arc::new(
        super::repository::SqliteObjectRegistryRepository::new(path, clock).await?,
    ))
}

#[cfg(not(feature = "sql-backend"))]
async fn sqlite_repository(
    _path: &str,
    _clock: Arc<dyn Clock>,
) -> RepositoryResult<SharedRepository> {
    Err(feature_disabled("sqlite", "sql-backend"))
}

#[cfg(feature = "sql-backend")]
async fn postgres_repository(
    connection_string: &str,
    clock: Arc<dyn Clock>,
) -> RepositoryResult<SharedRepository> {
    Ok(Arc::new(
        super::repository::PostgresObjectRegistryRepository::new(connection_string, clock).await?,
    ))
}

#[cfg(not(feature = "sql-backend"))]
async fn postgres_repository(
    _connection_string: &str,
    _clock: Arc<dyn Clock>,
) -> RepositoryResult<SharedRepository> {
    Err(feature_disabled("postgres", "sql-backend"))
}

#[cfg(feature = "ddb-backend")]
async fn dynamodb_repository(
    config: &plexspaces_proto::storage::v1::DynamoDbBackendConfig,
    clock: Arc<dyn Clock>,
) -> RepositoryResult<SharedRepository> {
    let table_name = if config.table_prefix.is_empty() {
        "plexspaces-object-registry".to_string()
    } else {
        format!("{}object-registry", config.table_prefix)
    };
    let endpoint = (!config.endpoint_url.is_empty()).then(|| config.endpoint_url.clone());
    Ok(Arc::new(
        super::repository::DynamoDBObjectRegistryRepository::new(
            config.region.clone(),
            table_name,
            endpoint,
            clock,
        )
        .await?,
    ))
}

#[cfg(not(feature = "ddb-backend"))]
async fn dynamodb_repository(
    _config: &plexspaces_proto::storage::v1::DynamoDbBackendConfig,
    _clock: Arc<dyn Clock>,
) -> RepositoryResult<SharedRepository> {
    Err(feature_disabled("dynamodb", "ddb-backend"))
}

#[cfg(any(not(feature = "sql-backend"), not(feature = "ddb-backend")))]
fn feature_disabled(backend: &str, feature: &str) -> RepositoryError {
    RepositoryError::Storage(format!(
        "{backend} object-registry backend requires '{feature}' feature"
    ))
}

/// Creates an object-registry repository from the shared database configuration; the
/// repository stamps and compares times with `clock`.
pub async fn create_repository_from_shared_db(
    config: &SharedDbConfig,
    clock: Arc<dyn Clock>,
) -> RepositoryResult<SharedRepository> {
    match resolve_shared_db_backend(config).map_err(RepositoryError::InvalidInput)? {
        SharedDbBackend::Sqlite { database_path, .. } => {
            sqlite_repository(&database_path, clock).await
        }
        SharedDbBackend::Postgres { connection_string } => {
            postgres_repository(&connection_string, clock).await
        }
    }
}

/// Creates an object-registry repository from provider config, with shared-db fallback; the
/// repository stamps and compares times with `clock`.
pub async fn create_repository_from_storage_config(
    provider_config: &StorageProviderConfig,
    shared_db: Option<&SharedDbConfig>,
    clock: Arc<dyn Clock>,
) -> RepositoryResult<SharedRepository> {
    let missing_config = |provider: &str| {
        RepositoryError::InvalidInput(format!(
            "{provider} object-registry provider requires {provider} config"
        ))
    };

    match StorageProvider::try_from(provider_config.provider)
        .unwrap_or(StorageProvider::StorageProviderUnspecified)
    {
        StorageProvider::StorageProviderUnspecified | StorageProvider::StorageProviderRedis => {
            let shared_db = shared_db.ok_or_else(|| {
                RepositoryError::InvalidInput(
                    "object registry requires shared db when provider is unspecified".to_string(),
                )
            })?;
            create_repository_from_shared_db(shared_db, clock).await
        }
        StorageProvider::StorageProviderSqlite => match provider_config.config.as_ref() {
            Some(storage_provider_config::Config::Sqlite(sqlite)) => {
                sqlite_repository(&sqlite.database_path, clock).await
            }
            _ => Err(missing_config("sqlite")),
        },
        StorageProvider::StorageProviderPostgres => match provider_config.config.as_ref() {
            Some(storage_provider_config::Config::Postgres(postgres)) => {
                create_repository_from_shared_db(postgres, clock).await
            }
            _ => Err(missing_config("postgres")),
        },
        StorageProvider::StorageProviderDynamodb => match provider_config.config.as_ref() {
            Some(storage_provider_config::Config::Dynamodb(dynamodb)) => {
                dynamodb_repository(dynamodb, clock).await
            }
            _ => Err(missing_config("dynamodb")),
        },
    }
}
