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

//! Chooses and builds a key-value backend from proto configuration.
//!
//! ## Purpose
//! The node configures storage with `RuntimeConfig.db` (a [`SharedDbConfig`]) and an optional
//! `RuntimeConfig.keyvalue_provider` ([`StorageProviderConfig`]). This module turns either into an
//! `Arc<dyn KeyValueStore>`. Environment-variable substitution happens earlier, in
//! `plexspaces_common::config_manager`; only resolved values arrive here.
//!
//! ## Examples
//! ```yaml
//! runtime:
//!   db:
//!     connection_string: sqlite:///tmp/plexspaces.db      # or postgres://user:pass@host/db
//! ```
//! ```yaml
//! runtime:
//!   keyvalue_provider:
//!     provider_type: redis
//!     redis:
//!       url: redis://localhost:6379
//!       key_prefix: myapp:
//! ```

use crate::error::config_error;
use plexspaces_common::{
    resolve_shared_db_backend, KeyValueStore, KeyValueStoreResult, SharedDbBackend,
};
use plexspaces_proto::node::v1::RuntimeConfig;
use plexspaces_proto::storage::v1::{
    storage_provider_config, SharedDbConfig, StorageProvider, StorageProviderConfig,
};
use std::sync::Arc;

/// Which backend to build and how to reach it.
#[derive(Clone)]
pub enum BackendType {
    /// Private in-memory SQLite database (needs `sql-backend`)
    InMemory,
    /// SQLite database file, or `":memory:"` (needs `sql-backend`)
    Sqlite {
        /// Database file path
        path: String,
    },
    /// PostgreSQL (needs `sql-backend`)
    PostgreSQL {
        /// Connection string
        connection_string: String,
        /// Connection pool size
        pool_size: u32,
    },
    /// Redis (needs `redis-backend`)
    Redis {
        /// Server URL
        url: String,
        /// Key prefix
        namespace: String,
    },
    /// DynamoDB (needs `ddb-backend`)
    DynamoDB {
        /// AWS region
        region: String,
        /// Table name prefix; the table is `{prefix}keyvalue`
        table_prefix: String,
        /// Endpoint override (local testing)
        endpoint_url: Option<String>,
    },
    /// Object storage (needs `blob-backend`)
    #[cfg(feature = "blob-backend")]
    Blob {
        /// Object-store settings; see [`crate::blob::blob_config_from_env`]
        config: plexspaces_proto::storage::v1::BlobConfig,
    },
}

fn backend_from_shared_db(config: &SharedDbConfig) -> KeyValueStoreResult<BackendType> {
    match resolve_shared_db_backend(config).map_err(config_error)? {
        SharedDbBackend::Sqlite { database_path, .. } => Ok(BackendType::Sqlite {
            path: database_path,
        }),
        SharedDbBackend::Postgres { connection_string } => Ok(BackendType::PostgreSQL {
            connection_string,
            pool_size: if config.pool_size == 0 {
                10
            } else {
                config.pool_size
            },
        }),
    }
}

fn backend_from_storage_provider(
    provider: &StorageProviderConfig,
    shared_db: Option<&SharedDbConfig>,
) -> KeyValueStoreResult<BackendType> {
    use storage_provider_config::Config;

    let missing =
        |kind: &str| config_error(format!("{kind} keyvalue provider requires {kind} config"));
    match plexspaces_common::effective_storage_provider(provider) {
        StorageProvider::StorageProviderSqlite => match provider.config.as_ref() {
            Some(Config::Sqlite(sqlite)) => Ok(BackendType::Sqlite {
                path: sqlite.database_path.clone(),
            }),
            Some(Config::Postgres(db)) => backend_from_shared_db(db),
            _ => Err(missing("sqlite")),
        },
        StorageProvider::StorageProviderPostgres => match provider.config.as_ref() {
            Some(Config::Postgres(db)) => backend_from_shared_db(db),
            _ => Err(missing("postgres")),
        },
        StorageProvider::StorageProviderRedis => match provider.config.as_ref() {
            Some(Config::Redis(redis)) => Ok(BackendType::Redis {
                url: redis.url.clone(),
                namespace: if redis.key_prefix.is_empty() {
                    "plexspaces:".to_string()
                } else {
                    redis.key_prefix.clone()
                },
            }),
            _ => Err(missing("redis")),
        },
        StorageProvider::StorageProviderDynamodb => match provider.config.as_ref() {
            Some(Config::Dynamodb(ddb)) => Ok(BackendType::DynamoDB {
                region: ddb.region.clone(),
                table_prefix: ddb.table_prefix.clone(),
                endpoint_url: (!ddb.endpoint_url.is_empty()).then(|| ddb.endpoint_url.clone()),
            }),
            _ => Err(missing("dynamodb")),
        },
        StorageProvider::StorageProviderUnspecified => shared_db
            .ok_or_else(|| {
                config_error("keyvalue storage requires the shared db when no provider is set")
            })
            .and_then(backend_from_shared_db),
    }
}

/// Builds the store `RuntimeConfig` selects: `keyvalue_provider` when set (SQL providers fall
/// back to `db`), otherwise the shared database `db`.
///
/// # Errors
/// Fails when neither is configured, or the chosen backend cannot be reached or was not compiled
/// in.
pub async fn create_keyvalue_store_from_runtime(
    runtime: &RuntimeConfig,
) -> KeyValueStoreResult<Arc<dyn KeyValueStore>> {
    match (runtime.keyvalue_provider.as_ref(), runtime.db.as_ref()) {
        (Some(provider), db) => create_keyvalue_store_from_storage_config(provider, db).await,
        (None, Some(db)) => create_keyvalue_store(backend_from_shared_db(db)?).await,
        (None, None) => Err(config_error(
            "keyvalue storage requires runtime.db or runtime.keyvalue_provider",
        )),
    }
}

/// Builds the store a [`StorageProviderConfig`] selects, using `shared_db` when it names none.
pub async fn create_keyvalue_store_from_storage_config(
    provider: &StorageProviderConfig,
    shared_db: Option<&SharedDbConfig>,
) -> KeyValueStoreResult<Arc<dyn KeyValueStore>> {
    create_keyvalue_store(backend_from_storage_provider(provider, shared_db)?).await
}

/// Builds the store for `backend`.
///
/// # Errors
/// Fails when the backend cannot be reached or was not compiled in (its feature is off).
pub async fn create_keyvalue_store(
    backend: BackendType,
) -> KeyValueStoreResult<Arc<dyn KeyValueStore>> {
    match backend {
        BackendType::InMemory => sql_store("sqlite::memory:").await,
        BackendType::Sqlite { path } => {
            let url = if path == ":memory:" {
                "sqlite::memory:".to_string()
            } else {
                format!("sqlite:{path}")
            };
            sql_store(&url).await
        }
        BackendType::PostgreSQL {
            connection_string,
            pool_size,
        } => postgres_store(&connection_string, pool_size).await,
        BackendType::Redis { url, namespace } => redis_store(&url, &namespace).await,
        BackendType::DynamoDB {
            region,
            table_prefix,
            endpoint_url,
        } => dynamodb_store(region, format!("{table_prefix}keyvalue"), endpoint_url).await,
        #[cfg(feature = "blob-backend")]
        BackendType::Blob { config } => Ok(Arc::new(crate::blob::BlobKVStore::new(&config).await?)),
    }
}

#[cfg(feature = "sql-backend")]
async fn sql_store(url: &str) -> KeyValueStoreResult<Arc<dyn KeyValueStore>> {
    Ok(Arc::new(crate::sql::SqlKVStore::new_sqlite(url).await?))
}

#[cfg(feature = "sql-backend")]
async fn postgres_store(url: &str, pool_size: u32) -> KeyValueStoreResult<Arc<dyn KeyValueStore>> {
    Ok(Arc::new(
        crate::sql::SqlKVStore::new_postgres(url, pool_size).await?,
    ))
}

#[cfg(not(feature = "sql-backend"))]
async fn sql_store(_url: &str) -> KeyValueStoreResult<Arc<dyn KeyValueStore>> {
    Err(config_error(
        "the SQLite backend requires the 'sql-backend' feature",
    ))
}

#[cfg(not(feature = "sql-backend"))]
async fn postgres_store(
    _url: &str,
    _pool_size: u32,
) -> KeyValueStoreResult<Arc<dyn KeyValueStore>> {
    Err(config_error(
        "the PostgreSQL backend requires the 'sql-backend' feature",
    ))
}

#[cfg(feature = "redis-backend")]
async fn redis_store(url: &str, prefix: &str) -> KeyValueStoreResult<Arc<dyn KeyValueStore>> {
    Ok(Arc::new(
        crate::redis::RedisKVStore::new(url, prefix).await?,
    ))
}

#[cfg(not(feature = "redis-backend"))]
async fn redis_store(_url: &str, _prefix: &str) -> KeyValueStoreResult<Arc<dyn KeyValueStore>> {
    Err(config_error(
        "the Redis backend requires the 'redis-backend' feature",
    ))
}

#[cfg(feature = "ddb-backend")]
async fn dynamodb_store(
    region: String,
    table: String,
    endpoint: Option<String>,
) -> KeyValueStoreResult<Arc<dyn KeyValueStore>> {
    Ok(Arc::new(
        crate::ddb::DynamoDBKVStore::new(region, table, endpoint).await?,
    ))
}

#[cfg(not(feature = "ddb-backend"))]
async fn dynamodb_store(
    _region: String,
    _table: String,
    _endpoint: Option<String>,
) -> KeyValueStoreResult<Arc<dyn KeyValueStore>> {
    Err(config_error(
        "the DynamoDB backend requires the 'ddb-backend' feature",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use plexspaces_proto::storage::v1::RedisBackendConfig;

    fn shared(connection_string: &str) -> SharedDbConfig {
        SharedDbConfig {
            connection_string: connection_string.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn shared_db_selects_sqlite_or_postgres() {
        assert!(matches!(
            backend_from_shared_db(&shared("sqlite:///tmp/x.db")).unwrap(),
            BackendType::Sqlite { path } if path == "/tmp/x.db"
        ));
        let postgres = backend_from_shared_db(&shared("postgres://u@h/db")).unwrap();
        assert!(matches!(
            postgres,
            BackendType::PostgreSQL { pool_size: 10, .. }
        ));
        assert!(matches!(
            backend_from_shared_db(&shared("mysql://nope")),
            Err(plexspaces_common::KeyValueStoreError::StorageError(m)) if m == "configuration: unsupported shared database \
                connection string 'mysql://nope': expected sqlite:// or postgres://"
        ));
    }

    #[test]
    fn providers_need_their_config_block() {
        let redis = StorageProviderConfig {
            provider: StorageProvider::StorageProviderRedis as i32,
            config: None,
        };
        assert!(matches!(
            backend_from_storage_provider(&redis, None),
            Err(plexspaces_common::KeyValueStoreError::StorageError(m))
                if m == "configuration: redis keyvalue provider requires redis config"
        ));

        let inferred = StorageProviderConfig {
            provider: StorageProvider::StorageProviderUnspecified as i32,
            config: Some(storage_provider_config::Config::Redis(RedisBackendConfig {
                url: "redis://h".to_string(),
                ..Default::default()
            })),
        };
        assert!(matches!(
            backend_from_storage_provider(&inferred, None).unwrap(),
            BackendType::Redis { namespace, .. } if namespace == "plexspaces:"
        ));

        let nothing = StorageProviderConfig::default();
        assert!(matches!(
            backend_from_storage_provider(&nothing, None),
            Err(plexspaces_common::KeyValueStoreError::StorageError(m))
                if m == "configuration: keyvalue storage requires the shared db when no \
                         provider is set"
        ));
        assert!(backend_from_storage_provider(&nothing, Some(&shared("sqlite::memory:"))).is_ok());
    }

    #[cfg(feature = "sql-backend")]
    #[tokio::test]
    async fn runtime_db_builds_a_working_store() {
        use plexspaces_common::{RequestContext, RequestContextExt};
        let runtime = RuntimeConfig {
            db: Some(shared("sqlite::memory:")),
            ..Default::default()
        };
        let store = create_keyvalue_store_from_runtime(&runtime).await.unwrap();
        let ctx = RequestContext::new_without_auth("t".to_string(), "ns".to_string());
        store.put(&ctx, "k", b"v".to_vec()).await.unwrap();
        assert_eq!(store.get(&ctx, "k").await.unwrap(), Some(b"v".to_vec()));
    }

    #[cfg(not(feature = "sql-backend"))]
    #[tokio::test]
    async fn sql_without_the_feature_is_a_config_error() {
        let result = create_keyvalue_store(BackendType::InMemory).await;
        assert!(result.err().unwrap().to_string().contains("sql-backend"));
    }
}
