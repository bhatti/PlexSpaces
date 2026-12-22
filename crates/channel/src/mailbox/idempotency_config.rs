// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

//! Idempotent admission through the node-wide [`IdempotencyStore`].
//!
//! # Lifecycle of a keyed message
//! 1. **Enqueue**: [`Deduplicator::claim`] atomically records the key as in flight and tells the
//!    mailbox whether it is the first sender. Only the first sender queues the message; retries
//!    and concurrent duplicates are skipped.
//! 2. **Rejected enqueue**: when the queue then refuses or discards the message,
//!    [`Deduplicator::abort`] releases the key so the client's retry is accepted as new.
//! 3. **Processing finished**: [`Deduplicator::complete`] marks the key completed (done off the
//!    enqueue path, from `ack_message`). Later duplicates are recognised at enqueue, and a
//!    redelivery of the same message after a crash is recognised by [`Deduplicator::is_completed`]
//!    (a read-only lookup) and skipped.
//! 4. **Failed, never retried**: an in-memory mailbox has no redelivery, so a failed message
//!    releases its key with [`Deduplicator::abort`].

//! Builds the node's idempotency store from its proto configuration.

use plexspaces_proto::common::v1::{IdempotencyBackend, IdempotencyConfig};
use plexspaces_service_traits::{IdempotencyError, IdempotencyResult, IdempotencyStore};
use std::sync::Arc;
use std::time::Duration;

use super::InMemoryIdempotencyStore;

/// Entries per (tenant, namespace) bucket when the config leaves it unset.
const DEFAULT_CAPACITY_PER_BUCKET: usize = 10_000;
/// Smallest bucket the config accepts; a smaller one would evict keys before a retry arrives.
const MIN_CAPACITY_PER_BUCKET: u32 = 100;
/// How long a processed key is remembered when the config leaves it unset.
const DEFAULT_TTL: Duration = Duration::from_secs(300);

/// Creates the idempotency store an actor's mailbox deduplicates through.
///
/// Deduplication is opt-in: `None` and a config with `enabled = false` both create no store, so
/// the mailbox skips deduplication entirely. An enabled config with a zero `capacity_per_bucket`
/// or `ttl_seconds` gets the default (in-memory, 10,000 entries per bucket, 300 s).
///
/// # Errors
/// [`IdempotencyError::Configuration`] for a capacity below 100, for SQLite without a
/// `connection_string` (or without the `mailbox-sqlite` feature) and for PostgreSQL, which has no
/// store yet; [`IdempotencyError::Storage`] if the SQLite database cannot be opened.
pub async fn create_idempotency_store(
    config: Option<&IdempotencyConfig>,
) -> IdempotencyResult<Option<Arc<dyn IdempotencyStore>>> {
    let Some(config) = config.filter(|c| c.enabled) else {
        return Ok(None);
    };
    if config.capacity_per_bucket != 0 && config.capacity_per_bucket < MIN_CAPACITY_PER_BUCKET {
        return Err(IdempotencyError::Configuration(format!(
            "capacity_per_bucket {} is below the minimum {MIN_CAPACITY_PER_BUCKET}",
            config.capacity_per_bucket
        )));
    }
    let capacity = match config.capacity_per_bucket {
        0 => DEFAULT_CAPACITY_PER_BUCKET,
        n => n as usize,
    };
    let ttl = match config.ttl_seconds {
        0 => DEFAULT_TTL,
        s => Duration::from_secs(u64::from(s)),
    };
    match IdempotencyBackend::try_from(config.backend)
        .unwrap_or(IdempotencyBackend::IdempotencyBackendUnspecified)
    {
        IdempotencyBackend::IdempotencyBackendUnspecified
        | IdempotencyBackend::IdempotencyBackendInMemory => {
            Ok(Some(Arc::new(InMemoryIdempotencyStore::new(capacity, ttl))))
        }
        IdempotencyBackend::IdempotencyBackendSqlite => sqlite_store(config, ttl).await.map(Some),
        IdempotencyBackend::IdempotencyBackendPostgres => Err(IdempotencyError::Configuration(
            "the PostgreSQL idempotency store is not implemented".to_string(),
        )),
    }
}

#[cfg(feature = "mailbox-sqlite")]
async fn sqlite_store(
    config: &IdempotencyConfig,
    ttl: Duration,
) -> IdempotencyResult<Arc<dyn IdempotencyStore>> {
    if config.connection_string.is_empty() {
        return Err(IdempotencyError::Configuration(
            "the SQLite idempotency store needs a connection_string".to_string(),
        ));
    }
    let store = super::SqliteIdempotencyStore::new(&config.connection_string, ttl).await?;
    Ok(Arc::new(store))
}

#[cfg(not(feature = "mailbox-sqlite"))]
async fn sqlite_store(
    _config: &IdempotencyConfig,
    _ttl: Duration,
) -> IdempotencyResult<Arc<dyn IdempotencyStore>> {
    Err(IdempotencyError::Configuration(
        "the SQLite idempotency store needs the mailbox-sqlite feature".to_string(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(backend: IdempotencyBackend) -> IdempotencyConfig {
        IdempotencyConfig {
            enabled: true,
            backend: backend as i32,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn no_config_creates_no_store() {
        assert!(create_idempotency_store(None).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn a_disabled_config_creates_no_store() {
        let disabled = IdempotencyConfig {
            enabled: false,
            ..Default::default()
        };
        assert!(create_idempotency_store(Some(&disabled))
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn unset_capacity_and_ttl_use_the_defaults() {
        let unset = config(IdempotencyBackend::IdempotencyBackendUnspecified);
        assert!(create_idempotency_store(Some(&unset))
            .await
            .unwrap()
            .is_some());
    }

    #[tokio::test]
    async fn a_capacity_below_the_minimum_is_rejected() {
        let tiny = IdempotencyConfig {
            capacity_per_bucket: 5,
            ..config(IdempotencyBackend::IdempotencyBackendInMemory)
        };
        assert!(matches!(
            create_idempotency_store(Some(&tiny)).await,
            Err(IdempotencyError::Configuration(_))
        ));
    }

    #[tokio::test]
    async fn postgres_is_rejected_until_a_store_exists() {
        let postgres = config(IdempotencyBackend::IdempotencyBackendPostgres);
        assert!(matches!(
            create_idempotency_store(Some(&postgres)).await,
            Err(IdempotencyError::Configuration(_))
        ));
    }

    #[tokio::test]
    async fn sqlite_needs_a_connection_string() {
        let sqlite = config(IdempotencyBackend::IdempotencyBackendSqlite);
        assert!(matches!(
            create_idempotency_store(Some(&sqlite)).await,
            Err(IdempotencyError::Configuration(_))
        ));
    }

    #[cfg(feature = "mailbox-sqlite")]
    #[tokio::test]
    async fn sqlite_opens_the_configured_database() {
        let sqlite = IdempotencyConfig {
            connection_string: ":memory:".to_string(),
            ..config(IdempotencyBackend::IdempotencyBackendSqlite)
        };
        assert!(create_idempotency_store(Some(&sqlite))
            .await
            .unwrap()
            .is_some());
    }
}
