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

//! Chooses and opens the workflow storage a node's runtime configuration names
//!
//! The node configures storage with `RuntimeConfig.db` (the shared database) and an optional
//! `RuntimeConfig.workflow_provider` ([`StorageProviderConfig`]).
//! [`create_workflow_storage_from_runtime`] turns either into an `Arc<dyn WorkflowStorage>`, so
//! the callers (the dashboard service) never name a backend.
//!
//! The same resolution as the key-value factory (`plexspaces_keyvalue::config`): an unset
//! provider means the shared `db`; `sqlite` and `postgres` use the connection the provider
//! carries, or the shared `db` when it carries none; `dynamodb` needs a build with the
//! `ddb-backend` feature. Choosing the backend ([`resolve_backend`]) is separate from opening
//! it, so the choice is unit-tested without a database or AWS.
//!
//! ## Design decisions
//! - **Redis is refused** with a configuration error: there is no Redis workflow backend, and a
//!   silent fallback to the shared database would store workflows where the operator did not
//!   ask for them.
//! - **DynamoDB without the feature is a configuration error**, not a silent fallback, for the
//!   same reason.
//! - **A provider that carries its own SQL connection is migrated here**; the shared `db` is
//!   migrated once by the node at startup (`service_initialization`), so it is not migrated
//!   again. The migrations are idempotent.
//! - **Each storage opens its own connection pool** on the configured database, as the
//!   key-value and lock stores do; the pool is not shared across crates. A pool is cheap
//!   (SQLite: one connection per workflow storage), and sharing one would couple the workflow
//!   crate to the node's startup order.
//! - **Settings that would do something unintended are refused**:
//!   static DynamoDB credentials in the provider (the project uses the standard AWS credential
//!   chain; the proto fields stay but a value is an error), an empty DynamoDB region, and an
//!   empty `sqlite.database_path` (it would create a database file in the working directory).
//!   An empty `table_prefix` is not an error: it means [`DEFAULT_TABLE_PREFIX`]. A `:memory:`
//!   database of a provider is opened but not migrated (it builds its own schema).
//! - Errors are `WorkflowError::Storage` with a "Workflow storage configuration" message: the
//!   error type has no configuration variant and adding one is a proto change for no caller
//!   that needs the distinction.

use std::sync::Arc;

use plexspaces_common::{effective_storage_provider, resolve_shared_db_backend, SharedDbBackend};
use plexspaces_proto::node::v1::RuntimeConfig;
use plexspaces_proto::storage::v1::{
    storage_provider_config, DynamoDbBackendConfig, SharedDbConfig, StorageProvider,
    StorageProviderConfig,
};

use super::{SqlWorkflowStorage, WorkflowStorage};
use crate::types::WorkflowError;

/// The backend a [`RuntimeConfig`] selects and how to reach it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkflowBackend {
    /// A SQLite database
    Sqlite {
        /// Connection string or path, as `SqlWorkflowStorage::new_sqlite` takes it
        connection_string: String,
        /// Whether the provider names its own database, which then needs the migrations (the
        /// shared database is migrated by the node)
        own_connection: bool,
    },
    /// A PostgreSQL database
    Postgres {
        /// Connection URL
        connection_string: String,
        /// Whether the provider names its own database; see [`WorkflowBackend::Sqlite`]
        own_connection: bool,
    },
    /// DynamoDB tables named `{table_prefix}-definitions`, `-executions`, ...
    DynamoDb {
        /// AWS region
        region: String,
        /// Table name prefix
        table_prefix: String,
        /// Endpoint override (DynamoDB Local)
        endpoint_url: Option<String>,
    },
}

fn configuration_error(message: impl std::fmt::Display) -> WorkflowError {
    WorkflowError::Storage(format!("Workflow storage configuration: {message}"))
}

/// The relational backend of a shared-database config.
fn backend_from_db(
    db: &SharedDbConfig,
    own_connection: bool,
) -> Result<WorkflowBackend, WorkflowError> {
    match resolve_shared_db_backend(db)
        .map_err(|error| configuration_error(format!("invalid database: {error}")))?
    {
        SharedDbBackend::Sqlite {
            connection_string, ..
        } => Ok(WorkflowBackend::Sqlite {
            connection_string,
            own_connection,
        }),
        SharedDbBackend::Postgres { connection_string } => Ok(WorkflowBackend::Postgres {
            connection_string,
            own_connection,
        }),
    }
}

/// The table prefix used when a DynamoDB provider leaves `table_prefix` empty.
///
/// Design decision: no trailing hyphen, because the DynamoDB storage joins
/// prefix and table name with its own `-` (`{prefix}-definitions`); with `plexspaces-` the
/// default would name the tables `plexspaces--definitions`. Rejected alternative: keeping
/// `plexspaces-` and making the storage use the prefix verbatim, which would change the table
/// names of everyone who already set a prefix.
pub const DEFAULT_TABLE_PREFIX: &str = "plexspaces";

/// The SQLite backend of a provider's own `database_path`.
///
/// An empty path is refused: handed on, it would become a database file in the working
/// directory of the process, which is never what an empty setting means.
fn sqlite_backend(database_path: &str) -> Result<WorkflowBackend, WorkflowError> {
    if database_path.trim().is_empty() {
        return Err(configuration_error(
            "a sqlite workflow provider requires a non-empty sqlite.database_path",
        ));
    }
    Ok(WorkflowBackend::Sqlite {
        connection_string: database_path.to_string(),
        own_connection: true,
    })
}

/// The DynamoDB backend of a provider's settings.
///
/// Decisions:
/// - **Static credentials are refused.** `access_key_id` / `secret_access_key` in a config
///   file would put a secret in a file and give this one store a credential path the rest of
///   the project does not have (everything else uses the standard AWS credential chain:
///   environment, profile, instance or task role). The proto fields stay (other tools read
///   the message), but a value here is a configuration error, not silently ignored.
/// - **An empty region is refused**: the AWS SDK would otherwise pick one from the
///   environment and the tables could land in a region nobody chose.
/// - **An empty table prefix means [`DEFAULT_TABLE_PREFIX`]**, the default the proto documents.
fn dynamodb_backend(ddb: &DynamoDbBackendConfig) -> Result<WorkflowBackend, WorkflowError> {
    if !ddb.access_key_id.is_empty() || !ddb.secret_access_key.is_empty() {
        return Err(configuration_error(
            "static AWS credentials (access_key_id, secret_access_key) are not accepted in the \
             dynamodb workflow provider; remove them and use the standard AWS credential chain \
             (AWS_ACCESS_KEY_ID / AWS_SECRET_ACCESS_KEY, a profile, or an instance/task role)",
        ));
    }
    if ddb.region.trim().is_empty() {
        return Err(configuration_error(
            "a dynamodb workflow provider requires a non-empty dynamodb.region",
        ));
    }
    let table_prefix = if ddb.table_prefix.is_empty() {
        DEFAULT_TABLE_PREFIX.to_string()
    } else {
        ddb.table_prefix.clone()
    };
    Ok(WorkflowBackend::DynamoDb {
        region: ddb.region.clone(),
        table_prefix,
        endpoint_url: (!ddb.endpoint_url.is_empty()).then(|| ddb.endpoint_url.clone()),
    })
}

fn backend_from_provider(
    provider: &StorageProviderConfig,
    shared_db: Option<&SharedDbConfig>,
) -> Result<WorkflowBackend, WorkflowError> {
    use storage_provider_config::Config;
    let missing = |kind: &str| {
        configuration_error(format!(
            "a {kind} workflow provider requires its {kind} block"
        ))
    };
    match effective_storage_provider(provider) {
        StorageProvider::StorageProviderSqlite => match provider.config.as_ref() {
            Some(Config::Sqlite(sqlite)) => sqlite_backend(&sqlite.database_path),
            Some(Config::Postgres(db)) => backend_from_db(db, true),
            _ => Err(missing("sqlite")),
        },
        StorageProvider::StorageProviderPostgres => match provider.config.as_ref() {
            Some(Config::Postgres(db)) => backend_from_db(db, true),
            _ => Err(missing("postgres")),
        },
        StorageProvider::StorageProviderDynamodb => match provider.config.as_ref() {
            Some(Config::Dynamodb(ddb)) => dynamodb_backend(ddb),
            _ => Err(missing("dynamodb")),
        },
        StorageProvider::StorageProviderRedis => Err(configuration_error(
            "there is no Redis workflow storage; use sqlite, postgres or dynamodb",
        )),
        StorageProvider::StorageProviderUnspecified => shared_db
            .ok_or_else(|| {
                configuration_error("a workflow provider without a type requires runtime.db")
            })
            .and_then(|db| backend_from_db(db, false)),
    }
}

/// The backend `runtime` selects: `workflow_provider` when set (a SQL provider without its
/// own connection uses `db`), otherwise the shared database `db`.
///
/// # Errors
/// `WorkflowError::Storage` ("Workflow storage configuration: ...") for a Redis provider, a
/// provider without its configuration block, an invalid database, or a runtime that names
/// neither `workflow_provider` nor `db`.
pub fn resolve_backend(runtime: &RuntimeConfig) -> Result<WorkflowBackend, WorkflowError> {
    match (runtime.workflow_provider.as_ref(), runtime.db.as_ref()) {
        (Some(provider), db) => backend_from_provider(provider, db),
        (None, Some(db)) => backend_from_db(db, false),
        (None, None) => Err(configuration_error(
            "requires runtime.db or runtime.workflow_provider",
        )),
    }
}

/// Opens the workflow storage `runtime` selects.
///
/// # Errors
/// `WorkflowError::Storage` when the configuration is unusable (see [`resolve_backend`]), when
/// the DynamoDB backend was not compiled in (feature `ddb-backend`), or when the database
/// cannot be reached or migrated.
///
/// # Examples
/// ```
/// use plexspaces_proto::node::v1::RuntimeConfig;
/// use plexspaces_proto::storage::v1::SharedDbConfig;
///
/// # async fn demo() -> Result<(), plexspaces_workflow::WorkflowError> {
/// let runtime = RuntimeConfig {
///     db: Some(SharedDbConfig {
///         connection_string: "sqlite::memory:".to_string(),
///         ..Default::default()
///     }),
///     ..Default::default()
/// };
/// let storage = plexspaces_workflow::create_workflow_storage_from_runtime(&runtime).await?;
/// # let _ = storage;
/// # Ok(())
/// # }
/// ```
pub async fn create_workflow_storage_from_runtime(
    runtime: &RuntimeConfig,
) -> Result<Arc<dyn WorkflowStorage>, WorkflowError> {
    open_backend(resolve_backend(runtime)?).await
}

/// Opens `backend`, running the unified migrations first for a SQL database the provider
/// names itself.
///
/// # Errors
/// `WorkflowError::Storage` if the database cannot be migrated or reached, or if DynamoDB
/// was not compiled in.
pub async fn open_backend(
    backend: WorkflowBackend,
) -> Result<Arc<dyn WorkflowStorage>, WorkflowError> {
    match backend {
        WorkflowBackend::Sqlite {
            connection_string,
            own_connection,
        } => {
            // Opened first: it creates the file and its directory, which the migrator does not
            let storage = SqlWorkflowStorage::new_sqlite(&connection_string).await?;
            // Decision: an in-memory database is NOT migrated. The
            // storage created its own schema when it opened, and the migrator would open a
            // second, unrelated in-memory database and migrate that one (wasted work that
            // looks like it did something). Rejected: refusing `:memory:` for a provider, which
            // is a legitimate setting for a throwaway node.
            if own_connection && !is_in_memory(&connection_string) {
                migrate(&connection_string).await?;
            }
            Ok(Arc::new(storage))
        }
        WorkflowBackend::Postgres {
            connection_string,
            own_connection,
        } => {
            let storage = SqlWorkflowStorage::new_postgres(&connection_string).await?;
            if own_connection {
                migrate(&connection_string).await?;
            }
            Ok(Arc::new(storage))
        }
        WorkflowBackend::DynamoDb {
            region,
            table_prefix,
            endpoint_url,
        } => open_dynamodb(region, table_prefix, endpoint_url).await,
    }
}

/// Whether `connection_string` names an in-memory SQLite database (`:memory:` or
/// `sqlite::memory:`, with or without options).
fn is_in_memory(connection_string: &str) -> bool {
    connection_string == ":memory:" || connection_string.starts_with("sqlite::memory:")
}

async fn migrate(connection_string: &str) -> Result<(), WorkflowError> {
    plexspaces_db::run_migrations(connection_string)
        .await
        .map_err(|error| {
            WorkflowError::Storage(format!("Workflow storage migration failed: {error}"))
        })
}

#[cfg(feature = "ddb-backend")]
async fn open_dynamodb(
    region: String,
    table_prefix: String,
    endpoint_url: Option<String>,
) -> Result<Arc<dyn WorkflowStorage>, WorkflowError> {
    Ok(Arc::new(
        super::DynamoDBWorkflowStorage::new(region, table_prefix, endpoint_url).await?,
    ))
}

#[cfg(not(feature = "ddb-backend"))]
async fn open_dynamodb(
    _region: String,
    _table_prefix: String,
    _endpoint_url: Option<String>,
) -> Result<Arc<dyn WorkflowStorage>, WorkflowError> {
    Err(configuration_error(
        "the DynamoDB workflow backend requires a build with the 'ddb-backend' feature",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use plexspaces_proto::storage::v1::{
        DynamoDbBackendConfig, RedisBackendConfig, SqliteBackendConfig,
    };

    fn shared(connection_string: &str) -> SharedDbConfig {
        SharedDbConfig {
            connection_string: connection_string.to_string(),
            ..Default::default()
        }
    }

    fn provider(
        kind: StorageProvider,
        config: Option<storage_provider_config::Config>,
    ) -> StorageProviderConfig {
        StorageProviderConfig {
            provider: kind as i32,
            config,
        }
    }

    fn dynamodb() -> StorageProviderConfig {
        provider(
            StorageProvider::StorageProviderDynamodb,
            Some(storage_provider_config::Config::Dynamodb(
                DynamoDbBackendConfig {
                    region: "us-east-1".to_string(),
                    table_prefix: "wf".to_string(),
                    endpoint_url: "http://localhost:8000".to_string(),
                    ..Default::default()
                },
            )),
        )
    }

    fn message(error: WorkflowError) -> String {
        match error {
            WorkflowError::Storage(message) => message,
            other => panic!("expected a configuration error, got {other:?}"),
        }
    }

    #[test]
    fn an_unset_provider_selects_the_shared_database() {
        let runtime = RuntimeConfig {
            db: Some(shared("sqlite:///tmp/x.db")),
            ..Default::default()
        };
        assert_eq!(
            resolve_backend(&runtime).unwrap(),
            WorkflowBackend::Sqlite {
                connection_string: "sqlite:///tmp/x.db".to_string(),
                own_connection: false
            }
        );
        let runtime = RuntimeConfig {
            db: Some(shared("postgres://u@h/db")),
            ..Default::default()
        };
        assert!(matches!(
            resolve_backend(&runtime).unwrap(),
            WorkflowBackend::Postgres {
                own_connection: false,
                ..
            }
        ));
        let error = message(resolve_backend(&RuntimeConfig::default()).unwrap_err());
        assert!(
            error.contains("requires runtime.db or runtime.workflow_provider"),
            "{error}"
        );
    }

    #[test]
    fn a_sqlite_provider_uses_its_own_file_and_is_migrated() {
        let runtime = RuntimeConfig {
            db: Some(shared("sqlite:///tmp/shared.db")),
            workflow_provider: Some(provider(
                StorageProvider::StorageProviderSqlite,
                Some(storage_provider_config::Config::Sqlite(
                    SqliteBackendConfig {
                        database_path: "/tmp/workflow.db".to_string(),
                        ..Default::default()
                    },
                )),
            )),
            ..Default::default()
        };
        assert_eq!(
            resolve_backend(&runtime).unwrap(),
            WorkflowBackend::Sqlite {
                connection_string: "/tmp/workflow.db".to_string(),
                own_connection: true
            }
        );
    }

    #[test]
    fn a_provider_without_a_type_or_block_uses_the_shared_database_or_fails() {
        let untyped = StorageProviderConfig::default();
        let with_db = RuntimeConfig {
            db: Some(shared("sqlite::memory:")),
            workflow_provider: Some(untyped.clone()),
            ..Default::default()
        };
        assert!(matches!(
            resolve_backend(&with_db).unwrap(),
            WorkflowBackend::Sqlite {
                own_connection: false,
                ..
            }
        ));
        let without_db = RuntimeConfig {
            workflow_provider: Some(untyped),
            ..Default::default()
        };
        assert!(message(resolve_backend(&without_db).unwrap_err()).contains("requires runtime.db"));

        let no_block = RuntimeConfig {
            workflow_provider: Some(provider(StorageProvider::StorageProviderDynamodb, None)),
            ..Default::default()
        };
        assert!(message(resolve_backend(&no_block).unwrap_err()).contains("dynamodb block"));
    }

    #[test]
    fn a_dynamodb_provider_selects_dynamodb_with_its_settings() {
        let runtime = RuntimeConfig {
            workflow_provider: Some(dynamodb()),
            ..Default::default()
        };
        assert_eq!(
            resolve_backend(&runtime).unwrap(),
            WorkflowBackend::DynamoDb {
                region: "us-east-1".to_string(),
                table_prefix: "wf".to_string(),
                endpoint_url: Some("http://localhost:8000".to_string()),
            }
        );
    }

    #[test]
    fn a_redis_provider_is_refused() {
        let runtime = RuntimeConfig {
            db: Some(shared("sqlite::memory:")),
            workflow_provider: Some(provider(
                StorageProvider::StorageProviderRedis,
                Some(storage_provider_config::Config::Redis(RedisBackendConfig {
                    url: "redis://h".to_string(),
                    ..Default::default()
                })),
            )),
            ..Default::default()
        };
        let error = message(resolve_backend(&runtime).unwrap_err());
        assert!(error.contains("no Redis workflow storage"), "{error}");
    }

    #[cfg(not(feature = "ddb-backend"))]
    #[tokio::test]
    async fn dynamodb_without_the_feature_is_a_configuration_error() {
        let runtime = RuntimeConfig {
            workflow_provider: Some(dynamodb()),
            ..Default::default()
        };
        let error = create_workflow_storage_from_runtime(&runtime)
            .await
            .err()
            .unwrap();
        assert!(message(error).contains("ddb-backend"));
    }

    #[tokio::test]
    async fn the_shared_database_opens_a_working_storage() {
        use plexspaces_actor::{RequestContext, RequestContextExt};
        let runtime = RuntimeConfig {
            db: Some(shared("sqlite::memory:")),
            ..Default::default()
        };
        let storage = create_workflow_storage_from_runtime(&runtime)
            .await
            .unwrap();
        let ctx = RequestContext::new_without_auth("t".to_string(), "ns".to_string());
        assert!(storage
            .list_definitions(&ctx, None, crate::CursorPageRequest::first(10))
            .await
            .unwrap()
            .items
            .is_empty());
        let nothing = create_workflow_storage_from_runtime(&RuntimeConfig::default()).await;
        assert!(message(nothing.err().unwrap()).contains("requires runtime.db"));
    }

    fn dynamodb_with(config: DynamoDbBackendConfig) -> RuntimeConfig {
        RuntimeConfig {
            workflow_provider: Some(provider(
                StorageProvider::StorageProviderDynamodb,
                Some(storage_provider_config::Config::Dynamodb(config)),
            )),
            ..Default::default()
        }
    }

    #[test]
    fn static_dynamodb_credentials_are_refused() {
        let (key, secret) = ("AKIAEXAMPLE", "s3cr3t-value");
        for (access_key_id, secret_access_key) in [(key, ""), ("", secret), (key, secret)] {
            let runtime = dynamodb_with(DynamoDbBackendConfig {
                region: "us-east-1".to_string(),
                access_key_id: access_key_id.to_string(),
                secret_access_key: secret_access_key.to_string(),
                ..Default::default()
            });
            let error = message(resolve_backend(&runtime).unwrap_err());
            assert!(error.contains("Workflow storage configuration"), "{error}");
            assert!(error.contains("static AWS credentials"), "{error}");
            assert!(
                !error.contains(key) && !error.contains(secret),
                "the error must not echo a configured value: {error}"
            );
        }
    }

    #[test]
    fn an_empty_dynamodb_region_is_refused() {
        let runtime = dynamodb_with(DynamoDbBackendConfig {
            region: String::new(),
            table_prefix: "wf".to_string(),
            ..Default::default()
        });
        let error = message(resolve_backend(&runtime).unwrap_err());
        assert!(error.contains("dynamodb.region"), "{error}");
    }

    #[test]
    fn an_empty_dynamodb_table_prefix_gets_the_documented_default() {
        let runtime = dynamodb_with(DynamoDbBackendConfig {
            region: "us-east-1".to_string(),
            ..Default::default()
        });
        assert_eq!(
            resolve_backend(&runtime).unwrap(),
            WorkflowBackend::DynamoDb {
                region: "us-east-1".to_string(),
                table_prefix: "plexspaces".to_string(),
                endpoint_url: None,
            }
        );
        assert_eq!(DEFAULT_TABLE_PREFIX, "plexspaces");
    }

    #[test]
    fn an_empty_sqlite_database_path_is_refused() {
        for path in ["", "   "] {
            let runtime = RuntimeConfig {
                db: Some(shared("sqlite::memory:")),
                workflow_provider: Some(provider(
                    StorageProvider::StorageProviderSqlite,
                    Some(storage_provider_config::Config::Sqlite(
                        SqliteBackendConfig {
                            database_path: path.to_string(),
                            ..Default::default()
                        },
                    )),
                )),
                ..Default::default()
            };
            let error = message(resolve_backend(&runtime).unwrap_err());
            assert!(error.contains("sqlite.database_path"), "{path:?}: {error}");
        }
    }

    #[test]
    fn in_memory_connection_strings_are_recognized() {
        assert!(is_in_memory(":memory:"));
        assert!(is_in_memory("sqlite::memory:"));
        assert!(is_in_memory("sqlite::memory:?cache=shared"));
        assert!(!is_in_memory("/tmp/workflow.db"));
        assert!(!is_in_memory("sqlite:///tmp/memory.db"));
    }

    #[tokio::test]
    async fn an_in_memory_provider_database_opens_without_a_second_migration() {
        use plexspaces_actor::{RequestContext, RequestContextExt};
        let runtime = RuntimeConfig {
            workflow_provider: Some(provider(
                StorageProvider::StorageProviderSqlite,
                Some(storage_provider_config::Config::Sqlite(
                    SqliteBackendConfig {
                        database_path: ":memory:".to_string(),
                        ..Default::default()
                    },
                )),
            )),
            ..Default::default()
        };
        // `own_connection` is true; the storage works on the schema it built itself
        assert!(matches!(
            resolve_backend(&runtime).unwrap(),
            WorkflowBackend::Sqlite {
                own_connection: true,
                ..
            }
        ));
        let storage = create_workflow_storage_from_runtime(&runtime)
            .await
            .unwrap();
        let ctx = RequestContext::new_without_auth("t".to_string(), "ns".to_string());
        assert!(storage
            .list_definitions(&ctx, None, crate::CursorPageRequest::first(10))
            .await
            .unwrap()
            .items
            .is_empty());
    }

    #[tokio::test]
    async fn a_provider_with_its_own_file_creates_and_migrates_it() {
        use plexspaces_actor::{RequestContext, RequestContextExt};
        let directory = plexspaces_test_utils::test_db::TestDb::new();
        let file = directory.dir().join("workflow.db");
        let runtime = RuntimeConfig {
            workflow_provider: Some(provider(
                StorageProvider::StorageProviderSqlite,
                Some(storage_provider_config::Config::Sqlite(
                    SqliteBackendConfig {
                        database_path: file.display().to_string(),
                        ..Default::default()
                    },
                )),
            )),
            ..Default::default()
        };
        let storage = create_workflow_storage_from_runtime(&runtime)
            .await
            .unwrap();
        let ctx = RequestContext::new_without_auth("t".to_string(), "ns".to_string());
        // The tables exist: the workflow tables come from the migrations, not the in-memory schema
        assert!(storage
            .list_definitions(&ctx, None, crate::CursorPageRequest::first(10))
            .await
            .unwrap()
            .items
            .is_empty());
        assert!(file.exists());
    }
}
