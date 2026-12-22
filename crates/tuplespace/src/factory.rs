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

//! Creates tuple spaces scoped to a tenant and namespace.
//!
//! One factory per node holds the storage choice; callers ask it for the space that belongs to
//! their `(tenant, namespace)` pair, so tenants never share tuples.

use crate::error::TupleSpaceError;
use crate::space::TupleSpace;
use crate::storage::TupleSpaceStorage;
use plexspaces_proto::node::v1::RuntimeConfig;
use plexspaces_proto::storage::v1::{SharedDbConfig, StorageProvider, StorageProviderConfig};
use std::collections::HashMap;
use std::sync::{Arc, RwLock};

/// Builds the factory selected by `RuntimeConfig.tuplespace_provider`; unset means in-memory.
///
/// # Errors
///
/// Fails when the chosen provider is misconfigured, cannot be reached, or was not compiled in.
pub async fn create_tuplespace_factory_from_runtime(
    runtime: &RuntimeConfig,
) -> Result<TupleSpaceFactory, TupleSpaceError> {
    create_tuplespace_factory_from_storage_config(
        runtime.tuplespace_provider.as_ref(),
        runtime.db.as_ref(),
    )
    .await
}

/// Builds the factory for `provider`, falling back to `shared_db` for SQL providers that do
/// not carry their own connection settings.
pub async fn create_tuplespace_factory_from_storage_config(
    provider: Option<&StorageProviderConfig>,
    shared_db: Option<&SharedDbConfig>,
) -> Result<TupleSpaceFactory, TupleSpaceError> {
    let Some(provider) = provider else {
        return Ok(TupleSpaceFactory::in_memory());
    };
    let storage: Arc<dyn TupleSpaceStorage> =
        match plexspaces_common::effective_storage_provider(provider) {
            StorageProvider::StorageProviderRedis => redis_storage(provider).await?,
            StorageProvider::StorageProviderDynamodb => dynamodb_storage(provider).await?,
            StorageProvider::StorageProviderSqlite
            | StorageProvider::StorageProviderPostgres
            | StorageProvider::StorageProviderUnspecified => {
                sql_storage(provider, shared_db).await?
            }
        };
    Ok(TupleSpaceFactory::with_storage(storage))
}

#[cfg(feature = "sql-backend")]
async fn sql_storage(
    provider: &StorageProviderConfig,
    shared_db: Option<&SharedDbConfig>,
) -> Result<Arc<dyn TupleSpaceStorage>, TupleSpaceError> {
    use crate::storage::sql::{PostgresConfig, SqlStorage, SqliteConfig};
    use plexspaces_proto::storage::v1::storage_provider_config::Config;

    let missing = || {
        TupleSpaceError::InvalidConfiguration(
            "tuplespace SQL provider requires RuntimeConfig.db or provider config".to_string(),
        )
    };
    let (connection_string, pool_size) = match provider.config.as_ref() {
        Some(Config::Postgres(db)) => (db.connection_string.clone(), db.pool_size),
        Some(Config::Sqlite(sqlite)) if !sqlite.database_path.is_empty() => {
            (format!("sqlite:{}", sqlite.database_path), 1)
        }
        _ => {
            let db = shared_db.ok_or_else(missing)?;
            (db.connection_string.clone(), db.pool_size)
        }
    };
    if connection_string.is_empty() {
        return Err(missing());
    }
    if connection_string.starts_with("postgres") {
        let storage = SqlStorage::new_postgres(PostgresConfig {
            connection_string,
            pool_size: if pool_size == 0 { 10 } else { pool_size },
        })
        .await?;
        Ok(Arc::new(storage))
    } else {
        let storage = SqlStorage::new_sqlite(SqliteConfig {
            database_path: plexspaces_common::sqlite_database_path(&connection_string)
                .map_err(TupleSpaceError::InvalidConfiguration)?,
        })
        .await?;
        Ok(Arc::new(storage))
    }
}

#[cfg(not(feature = "sql-backend"))]
async fn sql_storage(
    _provider: &StorageProviderConfig,
    _shared_db: Option<&SharedDbConfig>,
) -> Result<Arc<dyn TupleSpaceStorage>, TupleSpaceError> {
    Err(TupleSpaceError::NotSupported(
        "SQL tuplespace providers require the 'sql-backend' feature".to_string(),
    ))
}

#[cfg(feature = "redis-backend")]
async fn redis_storage(
    provider: &StorageProviderConfig,
) -> Result<Arc<dyn TupleSpaceStorage>, TupleSpaceError> {
    use crate::storage::redis::{RedisConfig, RedisStorage};
    use plexspaces_proto::storage::v1::storage_provider_config::Config;

    let Some(Config::Redis(redis)) = provider.config.as_ref() else {
        return Err(TupleSpaceError::InvalidConfiguration(
            "redis tuplespace provider requires redis config".to_string(),
        ));
    };
    if redis.cluster_mode {
        return Err(TupleSpaceError::InvalidConfiguration(
            "the tuplespace Redis provider does not support cluster_mode".to_string(),
        ));
    }
    let connection_string = if redis.url.is_empty() {
        "redis://localhost:6379".to_string()
    } else {
        redis.url.clone()
    };
    // The connection manager multiplexes one connection, so pool_size does not apply.
    let key_prefix = if redis.key_prefix.is_empty() {
        "plexspaces:".to_string()
    } else {
        redis.key_prefix.clone()
    };
    let storage = RedisStorage::new(RedisConfig {
        connection_string,
        key_prefix,
        enable_pubsub: true,
    })
    .await?;
    Ok(Arc::new(storage))
}

#[cfg(not(feature = "redis-backend"))]
async fn redis_storage(
    _provider: &StorageProviderConfig,
) -> Result<Arc<dyn TupleSpaceStorage>, TupleSpaceError> {
    Err(TupleSpaceError::NotSupported(
        "the Redis tuplespace provider requires the 'redis-backend' feature".to_string(),
    ))
}

#[cfg(feature = "ddb-backend")]
async fn dynamodb_storage(
    provider: &StorageProviderConfig,
) -> Result<Arc<dyn TupleSpaceStorage>, TupleSpaceError> {
    use crate::storage::DynamoDBStorage;
    use plexspaces_proto::storage::v1::storage_provider_config::Config;

    let Some(Config::Dynamodb(ddb)) = provider.config.as_ref() else {
        return Err(TupleSpaceError::InvalidConfiguration(
            "dynamodb tuplespace provider requires dynamodb config".to_string(),
        ));
    };
    let region = if ddb.region.is_empty() {
        "us-east-1".to_string()
    } else {
        ddb.region.clone()
    };
    let table = if ddb.table_prefix.is_empty() {
        "plexspaces-tuples".to_string()
    } else {
        format!("{}tuples", ddb.table_prefix)
    };
    let endpoint = (!ddb.endpoint_url.is_empty()).then(|| ddb.endpoint_url.clone());
    Ok(Arc::new(
        DynamoDBStorage::new(region, table, endpoint).await?,
    ))
}

#[cfg(not(feature = "ddb-backend"))]
async fn dynamodb_storage(
    _provider: &StorageProviderConfig,
) -> Result<Arc<dyn TupleSpaceStorage>, TupleSpaceError> {
    Err(TupleSpaceError::NotSupported(
        "the DynamoDB tuplespace provider requires the 'ddb-backend' feature".to_string(),
    ))
}

/// Hands out one [`TupleSpace`] per `(tenant, namespace)` pair, creating it on first use.
///
/// With storage, every space reads and writes only its own scope of the shared backend.
#[derive(Default)]
pub struct TupleSpaceFactory {
    storage: Option<Arc<dyn TupleSpaceStorage>>,
    spaces: RwLock<HashMap<(String, String), Arc<TupleSpace>>>,
}

impl TupleSpaceFactory {
    /// Factory whose spaces keep tuples in memory.
    pub fn in_memory() -> Self {
        Self::default()
    }

    /// Factory whose spaces persist tuples in `storage`.
    pub fn with_storage(storage: Arc<dyn TupleSpaceStorage>) -> Self {
        Self {
            storage: Some(storage),
            spaces: RwLock::default(),
        }
    }

    /// Returns the space for `tenant` and `namespace`, creating it if this is the first request.
    pub fn space(&self, tenant: &str, namespace: &str) -> Arc<TupleSpace> {
        let key = (tenant.to_string(), namespace.to_string());
        if let Some(space) = self
            .spaces
            .read()
            .expect("tuple space map poisoned")
            .get(&key)
        {
            return Arc::clone(space);
        }
        let mut spaces = self.spaces.write().expect("tuple space map poisoned");
        Arc::clone(spaces.entry(key).or_insert_with(|| {
            Arc::new(match &self.storage {
                Some(storage) => TupleSpace::with_storage(Arc::clone(storage), tenant, namespace),
                None => TupleSpace::with_tenant_namespace(tenant, namespace),
            })
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pattern::{Pattern, PatternField};
    use crate::tuple::{Tuple, TupleField};

    fn any_one_field() -> Pattern {
        Pattern::new(vec![PatternField::Wildcard])
    }

    #[cfg(feature = "sql-backend")]
    fn sqlite_provider(path: &str) -> StorageProviderConfig {
        use plexspaces_proto::storage::v1::storage_provider_config::Config;
        StorageProviderConfig {
            provider: StorageProvider::StorageProviderSqlite as i32,
            config: Some(Config::Sqlite(
                plexspaces_proto::storage::v1::SqliteBackendConfig {
                    database_path: path.to_string(),
                    ..Default::default()
                },
            )),
        }
    }

    #[cfg(feature = "sql-backend")]
    #[tokio::test]
    async fn sqlite_provider_builds_persistent_isolated_spaces() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tuples.db").to_string_lossy().to_string();
        let provider = sqlite_provider(&path);

        let factory = create_tuplespace_factory_from_storage_config(Some(&provider), None)
            .await
            .unwrap();
        factory
            .space("tenant-a", "ns")
            .write(Tuple::new(vec![TupleField::from("kept")]))
            .await
            .unwrap();
        assert_eq!(
            factory
                .space("tenant-b", "ns")
                .count(any_one_field())
                .await
                .unwrap(),
            0
        );

        let reopened = create_tuplespace_factory_from_storage_config(Some(&provider), None)
            .await
            .unwrap();
        assert_eq!(
            reopened
                .space("tenant-a", "ns")
                .count(any_one_field())
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            reopened
                .space("tenant-b", "ns")
                .count(any_one_field())
                .await
                .unwrap(),
            0
        );
    }

    #[cfg(feature = "sql-backend")]
    #[tokio::test]
    async fn unspecified_provider_uses_the_shared_database() {
        let provider = StorageProviderConfig {
            provider: StorageProvider::StorageProviderUnspecified as i32,
            config: None,
        };
        let shared = SharedDbConfig {
            connection_string: "sqlite::memory:".to_string(),
            ..Default::default()
        };

        let factory = create_tuplespace_factory_from_storage_config(Some(&provider), Some(&shared))
            .await
            .unwrap();
        let space = factory.space("t", "n");
        space
            .write(Tuple::new(vec![TupleField::from(1_i64)]))
            .await
            .unwrap();
        assert_eq!(space.count(any_one_field()).await.unwrap(), 1);

        assert!(matches!(
            create_tuplespace_factory_from_storage_config(Some(&provider), None).await,
            Err(TupleSpaceError::InvalidConfiguration(_))
        ));
    }

    #[cfg(not(feature = "redis-backend"))]
    #[tokio::test]
    async fn redis_provider_without_the_feature_is_rejected() {
        let provider = StorageProviderConfig {
            provider: StorageProvider::StorageProviderRedis as i32,
            config: None,
        };
        assert!(matches!(
            create_tuplespace_factory_from_storage_config(Some(&provider), None).await,
            Err(TupleSpaceError::NotSupported(_))
        ));
    }

    #[tokio::test]
    async fn unset_provider_builds_in_memory_factory() {
        let factory = create_tuplespace_factory_from_runtime(&RuntimeConfig::default())
            .await
            .unwrap();
        assert!(Arc::ptr_eq(
            &factory.space("t", "n"),
            &factory.space("t", "n")
        ));
    }

    #[test]
    fn concurrent_requests_for_one_scope_share_a_single_space() {
        let factory = Arc::new(TupleSpaceFactory::in_memory());
        let spaces: Vec<_> = (0..8)
            .map(|_| {
                let factory = Arc::clone(&factory);
                std::thread::spawn(move || factory.space("tenant", "ns"))
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|t| t.join().unwrap())
            .collect();
        assert!(spaces.windows(2).all(|w| Arc::ptr_eq(&w[0], &w[1])));
    }

    #[test]
    fn same_scope_returns_same_space() {
        let factory = TupleSpaceFactory::in_memory();
        assert!(Arc::ptr_eq(
            &factory.space("t1", "ns"),
            &factory.space("t1", "ns")
        ));
    }

    #[test]
    fn space_carries_its_scope() {
        use crate::provider::TupleSpaceProvider;
        let space = TupleSpaceFactory::in_memory().space("acme", "prod");
        assert_eq!((space.tenant(), space.namespace()), ("acme", "prod"));
    }

    #[tokio::test]
    async fn tenants_do_not_see_each_others_tuples() {
        let factory = TupleSpaceFactory::in_memory();
        let a = factory.space("tenant-a", "ns");
        let b = factory.space("tenant-b", "ns");

        a.write(Tuple::new(vec![TupleField::from("secret")]))
            .await
            .unwrap();

        assert_eq!(a.count(any_one_field()).await.unwrap(), 1);
        assert_eq!(b.count(any_one_field()).await.unwrap(), 0);
        assert!(b.take(any_one_field()).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn namespaces_do_not_see_each_others_tuples() {
        let factory = TupleSpaceFactory::in_memory();
        let prod = factory.space("t", "prod");
        let staging = factory.space("t", "staging");

        prod.write(Tuple::new(vec![TupleField::from(1_i64)]))
            .await
            .unwrap();

        assert_eq!(staging.count(any_one_field()).await.unwrap(), 0);
    }
}
