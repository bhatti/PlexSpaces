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

//! Creates the lock manager selected by `RuntimeConfig`.
//!
//! ## Purpose
//! `locks_provider` picks Redis, DynamoDB or a SQL database; SQL providers (and an unset
//! provider) use `RuntimeConfig.db`. An in-memory SQLite database gets the in-process manager.

use crate::locks::{LockError, LockManager, LockResult, MemoryLockManager};
use plexspaces_common::{resolve_shared_db_backend, SharedDbBackend};
use plexspaces_proto::node::v1::RuntimeConfig;
use plexspaces_proto::storage::v1::{
    storage_provider_config::Config, SharedDbConfig, StorageProvider, StorageProviderConfig,
};
use std::sync::Arc;

/// Creates the lock manager selected by `runtime.locks_provider`, falling back to `runtime.db`.
///
/// # Errors
///
/// Fails when the provider is misconfigured, cannot be reached, or was not compiled in.
pub async fn create_lock_manager_from_runtime(
    runtime: &RuntimeConfig,
) -> LockResult<Arc<dyn LockManager>> {
    let Some(provider) = runtime.locks_provider.as_ref() else {
        return sql_manager(None, runtime.db.as_ref()).await;
    };
    match plexspaces_common::effective_storage_provider(provider) {
        StorageProvider::StorageProviderRedis => redis_manager(provider).await,
        StorageProvider::StorageProviderDynamodb => dynamodb_manager(provider).await,
        StorageProvider::StorageProviderSqlite
        | StorageProvider::StorageProviderPostgres
        | StorageProvider::StorageProviderUnspecified => {
            sql_manager(provider.config.as_ref(), runtime.db.as_ref()).await
        }
    }
}

/// Where SQL locks live.
enum SqlTarget {
    Sqlite {
        path: String,
    },
    Postgres {
        connection_string: String,
        pool_size: u32,
    },
}

/// The provider's own database settings win (a SQLite path, then PostgreSQL); otherwise the
/// shared database.
fn sql_target(
    provider_config: Option<&Config>,
    shared_db: Option<&SharedDbConfig>,
) -> LockResult<SqlTarget> {
    let db = match provider_config {
        Some(Config::Sqlite(sqlite)) if !sqlite.database_path.is_empty() => {
            return Ok(SqlTarget::Sqlite {
                path: sqlite.database_path.clone(),
            });
        }
        Some(Config::Postgres(db)) => db,
        _ => shared_db.ok_or_else(|| {
            LockError::ConfigError(
                "lock manager requires runtime.db when the locks provider names no database"
                    .to_string(),
            )
        })?,
    };
    Ok(
        match resolve_shared_db_backend(db).map_err(LockError::ConfigError)? {
            SharedDbBackend::Sqlite { database_path, .. } => SqlTarget::Sqlite {
                path: database_path,
            },
            SharedDbBackend::Postgres { connection_string } => SqlTarget::Postgres {
                connection_string,
                pool_size: db.pool_size,
            },
        },
    )
}

async fn sql_manager(
    provider_config: Option<&Config>,
    shared_db: Option<&SharedDbConfig>,
) -> LockResult<Arc<dyn LockManager>> {
    match sql_target(provider_config, shared_db)? {
        SqlTarget::Sqlite { path } if path == ":memory:" => {
            tracing::info!(backend = "Memory", "Creating in-memory lock manager");
            Ok(Arc::new(MemoryLockManager::new()))
        }
        SqlTarget::Sqlite { path } => sqlite_manager(&format!("sqlite:{path}")).await,
        SqlTarget::Postgres {
            connection_string,
            pool_size,
        } => postgres_manager(&connection_string, pool_size).await,
    }
}

#[cfg(feature = "sql-backend")]
async fn sqlite_manager(url: &str) -> LockResult<Arc<dyn LockManager>> {
    tracing::info!(backend = "SQLite", "Creating SQLite lock manager");
    Ok(Arc::new(
        crate::locks::sql::SqlLockManager::new_sqlite(url).await?,
    ))
}

#[cfg(feature = "sql-backend")]
async fn postgres_manager(url: &str, pool_size: u32) -> LockResult<Arc<dyn LockManager>> {
    tracing::info!(backend = "PostgreSQL", "Creating PostgreSQL lock manager");
    Ok(Arc::new(
        crate::locks::sql::SqlLockManager::new_postgres(url, pool_size).await?,
    ))
}

#[cfg(not(feature = "sql-backend"))]
async fn sqlite_manager(_url: &str) -> LockResult<Arc<dyn LockManager>> {
    Err(LockError::BackendError(
        "SQL backend not available. Enable 'sql-backend' feature.".to_string(),
    ))
}

#[cfg(not(feature = "sql-backend"))]
async fn postgres_manager(_url: &str, _pool_size: u32) -> LockResult<Arc<dyn LockManager>> {
    sqlite_manager("").await
}

#[cfg(feature = "redis-backend")]
async fn redis_manager(provider: &StorageProviderConfig) -> LockResult<Arc<dyn LockManager>> {
    let Some(Config::Redis(redis)) = provider.config.as_ref() else {
        return Err(LockError::ConfigError(
            "redis lock provider requires redis config".to_string(),
        ));
    };
    let url = if redis.url.is_empty() {
        "redis://localhost:6379"
    } else {
        redis.url.as_str()
    };
    tracing::info!(backend = "Redis", "Creating Redis lock manager");
    Ok(Arc::new(
        crate::locks::redis::RedisLockManager::new(url).await?,
    ))
}

#[cfg(not(feature = "redis-backend"))]
async fn redis_manager(provider: &StorageProviderConfig) -> LockResult<Arc<dyn LockManager>> {
    if !matches!(provider.config, Some(Config::Redis(_))) {
        return Err(LockError::ConfigError(
            "redis lock provider requires redis config".to_string(),
        ));
    }
    Err(LockError::BackendError(
        "Redis backend not available. Enable 'redis-backend' feature.".to_string(),
    ))
}

#[cfg(feature = "ddb-backend")]
async fn dynamodb_manager(provider: &StorageProviderConfig) -> LockResult<Arc<dyn LockManager>> {
    let Some(Config::Dynamodb(ddb)) = provider.config.as_ref() else {
        return Err(LockError::ConfigError(
            "dynamodb lock provider requires dynamodb config".to_string(),
        ));
    };
    let region = if ddb.region.is_empty() {
        "us-east-1".to_string()
    } else {
        ddb.region.clone()
    };
    let table = if ddb.table_prefix.is_empty() {
        "plexspaces-locks".to_string()
    } else {
        format!("{}locks", ddb.table_prefix)
    };
    let endpoint = (!ddb.endpoint_url.is_empty()).then(|| ddb.endpoint_url.clone());
    tracing::info!(backend = "DynamoDB", region = %region, table = %table, "Creating DynamoDB lock manager");
    Ok(Arc::new(
        crate::locks::ddb::DynamoDBLockManager::new(region, table, endpoint).await?,
    ))
}

#[cfg(not(feature = "ddb-backend"))]
async fn dynamodb_manager(provider: &StorageProviderConfig) -> LockResult<Arc<dyn LockManager>> {
    if !matches!(provider.config, Some(Config::Dynamodb(_))) {
        return Err(LockError::ConfigError(
            "dynamodb lock provider requires dynamodb config".to_string(),
        ));
    }
    Err(LockError::BackendError(
        "DynamoDB backend not available. Enable 'ddb-backend' feature.".to_string(),
    ))
}

#[cfg(test)]
mod tests {
    use super::{create_lock_manager_from_runtime, sql_target, SqlTarget};
    use crate::locks::{AcquireLockOptions, LockError};
    use plexspaces_common::{RequestContext, RequestContextExt};
    use plexspaces_proto::node::v1::RuntimeConfig;
    use plexspaces_proto::storage::v1::storage_provider_config::Config;
    use plexspaces_proto::storage::v1::{SharedDbConfig, StorageProvider, StorageProviderConfig};

    fn runtime_with_db(connection_string: &str) -> RuntimeConfig {
        RuntimeConfig {
            db: Some(SharedDbConfig {
                connection_string: connection_string.to_string(),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn acquire(holder: &str) -> AcquireLockOptions {
        AcquireLockOptions {
            lock_key: "k".to_string(),
            holder_id: holder.to_string(),
            lease_duration_secs: 30,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn in_memory_shared_db_gives_a_working_manager() {
        let manager = create_lock_manager_from_runtime(&runtime_with_db("sqlite::memory:"))
            .await
            .unwrap();
        let ctx = RequestContext::new_without_auth("t".into(), "n".into());
        assert!(manager.acquire_lock(&ctx, acquire("a")).await.is_ok());
    }

    #[cfg(feature = "sql-backend")]
    #[tokio::test]
    async fn sqlite_file_shared_db_persists_locks() {
        let dir = tempfile::tempdir().unwrap();
        let url = format!(
            "sqlite://{}?mode=rwc",
            dir.path().join("locks.db").display()
        );
        let ctx = RequestContext::new_without_auth("t".into(), "n".into());

        let first = create_lock_manager_from_runtime(&runtime_with_db(&url))
            .await
            .unwrap();
        first.acquire_lock(&ctx, acquire("a")).await.unwrap();

        let second = create_lock_manager_from_runtime(&runtime_with_db(&url))
            .await
            .unwrap();
        assert!(matches!(
            second.acquire_lock(&ctx, acquire("b")).await,
            Err(LockError::LockAlreadyHeld(holder)) if holder == "a"
        ));
    }

    #[cfg(feature = "sql-backend")]
    #[tokio::test]
    async fn explicit_sqlite_path_overrides_the_shared_database() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("own.db");
        let runtime = RuntimeConfig {
            locks_provider: Some(StorageProviderConfig {
                provider: StorageProvider::StorageProviderSqlite as i32,
                config: Some(Config::Sqlite(
                    plexspaces_proto::storage::v1::SqliteBackendConfig {
                        database_path: path.display().to_string(),
                        ..Default::default()
                    },
                )),
            }),
            ..runtime_with_db("sqlite::memory:")
        };

        let manager = create_lock_manager_from_runtime(&runtime).await.unwrap();
        let ctx = RequestContext::new_without_auth("t".into(), "n".into());
        manager.acquire_lock(&ctx, acquire("a")).await.unwrap();
        assert!(path.exists(), "locks should live in the explicit file");
    }

    #[tokio::test]
    async fn missing_shared_db_is_a_config_error() {
        assert!(matches!(
            create_lock_manager_from_runtime(&RuntimeConfig::default()).await,
            Err(LockError::ConfigError(_))
        ));
    }

    #[tokio::test]
    async fn redis_provider_requires_redis_config() {
        let runtime = RuntimeConfig {
            locks_provider: Some(StorageProviderConfig {
                provider: StorageProvider::StorageProviderRedis as i32,
                config: None,
            }),
            ..runtime_with_db("sqlite::memory:")
        };
        assert!(matches!(
            create_lock_manager_from_runtime(&runtime).await,
            Err(LockError::ConfigError(message)) if message.contains("requires redis config")
        ));
    }

    #[cfg(not(feature = "redis-backend"))]
    #[tokio::test]
    async fn redis_provider_without_the_feature_is_rejected() {
        let runtime = RuntimeConfig {
            locks_provider: Some(StorageProviderConfig {
                provider: StorageProvider::StorageProviderRedis as i32,
                config: Some(Config::Redis(
                    plexspaces_proto::storage::v1::RedisBackendConfig {
                        url: "redis://localhost:6379".to_string(),
                        ..Default::default()
                    },
                )),
            }),
            ..runtime_with_db("sqlite::memory:")
        };
        assert!(matches!(
            create_lock_manager_from_runtime(&runtime).await,
            Err(LockError::BackendError(message)) if message.contains("Redis backend not available")
        ));
    }

    #[test]
    fn explicit_sqlite_path_beats_a_postgres_shared_db() {
        let provider = Config::Sqlite(plexspaces_proto::storage::v1::SqliteBackendConfig {
            database_path: "/x.db".to_string(),
            ..Default::default()
        });
        let shared = SharedDbConfig {
            connection_string: "postgres://u@h/db".to_string(),
            ..Default::default()
        };
        assert!(matches!(
            sql_target(Some(&provider), Some(&shared)).unwrap(),
            SqlTarget::Sqlite { path } if path == "/x.db"
        ));
        assert!(
            sql_target(Some(&provider), None).is_ok(),
            "no shared db needed"
        );
        assert!(matches!(
            sql_target(None, None),
            Err(LockError::ConfigError(m)) if m
                == "lock manager requires runtime.db when the locks provider names no database"
        ));
    }
}
