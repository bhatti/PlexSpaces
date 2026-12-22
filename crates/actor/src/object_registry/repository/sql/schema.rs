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

//! SQLite schema for the object registry.

use super::common::storage_err;
use crate::object_registry::repository::RepositoryResult;
use sqlx::{Pool, Sqlite};
use tracing::debug;

/// Table definition; `object_type = 7` in the node index is `OBJECT_TYPE_NODE`.
const TABLE: &str = r#"CREATE TABLE IF NOT EXISTS object_registrations (
    tenant_id TEXT NOT NULL, namespace TEXT NOT NULL, object_id TEXT NOT NULL,
    object_type INTEGER NOT NULL, object_name TEXT, version TEXT, node_id TEXT,
    grpc_address TEXT NOT NULL, object_category TEXT, health_status INTEGER NOT NULL DEFAULT 0,
    last_heartbeat BIGINT, created_at BIGINT NOT NULL, updated_at BIGINT NOT NULL,
    alias TEXT, max_heartbeat_failures INTEGER NOT NULL DEFAULT 3,
    heartbeat_failure_count INTEGER NOT NULL DEFAULT 0, failure_slot BIGINT,
    registration_blob BLOB NOT NULL, grpc_address_key TEXT NOT NULL, PRIMARY KEY (tenant_id, namespace, object_type, object_id))"#;

/// Indexes, in creation order.
const INDEXES: [&str; 11] = [
    "CREATE INDEX IF NOT EXISTS idx_object_registrations_type ON object_registrations(tenant_id, namespace, object_type)",
    "CREATE INDEX IF NOT EXISTS idx_object_registrations_node ON object_registrations(tenant_id, namespace, node_id)",
    "CREATE INDEX IF NOT EXISTS idx_object_registrations_address_key ON object_registrations(object_type, grpc_address_key, tenant_id, namespace)",
    "CREATE UNIQUE INDEX IF NOT EXISTS idx_object_registrations_unique_node_registration ON object_registrations(tenant_id, namespace, node_id) WHERE object_type = 7 AND node_id IS NOT NULL AND node_id <> ''",
    "CREATE INDEX IF NOT EXISTS idx_object_registrations_heartbeat ON object_registrations(tenant_id, namespace, last_heartbeat)",
    "CREATE INDEX IF NOT EXISTS idx_object_registrations_health ON object_registrations(tenant_id, namespace, health_status)",
    "CREATE INDEX IF NOT EXISTS idx_object_registrations_category ON object_registrations(tenant_id, namespace, object_category)",
    "CREATE INDEX IF NOT EXISTS idx_object_registrations_type_health ON object_registrations(tenant_id, namespace, object_type, health_status)",
    "CREATE UNIQUE INDEX IF NOT EXISTS idx_object_registrations_alias ON object_registrations(tenant_id, namespace, alias) WHERE alias IS NOT NULL AND alias != ''",
    // Node first, then the registry key: a node pages the entries it owns across tenants in key
    // order (the actor liveness sweep) without reading other nodes' rows.
    "CREATE INDEX IF NOT EXISTS idx_object_registrations_owner_key ON object_registrations(node_id, tenant_id, namespace, object_type, object_id)",
    // Cross-tenant stale scan of one type (the node-death scan): the tenant-leading indexes
    // cannot serve it.
    "CREATE INDEX IF NOT EXISTS idx_object_registrations_stale ON object_registrations(object_type, health_status, last_heartbeat)",
];

/// Creates the table and indexes if they do not exist (idempotent).
pub(super) async fn ensure_schema(pool: &Pool<Sqlite>) -> RepositoryResult<()> {
    sqlx::query(TABLE)
        .execute(pool)
        .await
        .map_err(storage_err)?;
    for index in INDEXES {
        sqlx::query(sqlx::AssertSqlSafe(index))
            .execute(pool)
            .await
            .map_err(storage_err)?;
    }
    debug!("Object registry SQLite schema created");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::Row;

    async fn plan(pool: &Pool<Sqlite>, filter: &str) -> String {
        let sql = format!(
            "EXPLAIN QUERY PLAN SELECT registration_blob FROM object_registrations WHERE {filter}"
        );
        let rows = sqlx::query(sqlx::AssertSqlSafe(&*sql))
            .fetch_all(pool)
            .await
            .unwrap();
        rows.iter()
            .map(|r| r.get::<String, _>("detail"))
            .collect::<Vec<_>>()
            .join(";")
    }

    /// The address lookup must seek on the index for tenant scope AND system scope (no tenant
    /// predicate); a tenant-leading index would scan the node rows of every tenant.
    #[tokio::test]
    async fn address_lookup_uses_the_address_index_in_both_scopes() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .connect(":memory:")
            .await
            .unwrap();
        ensure_schema(&pool).await.unwrap();
        for filter in [
            "object_type = 7 AND grpc_address_key = 'h:1'",
            "tenant_id = 't' AND namespace = 'n' AND object_type = 7 AND grpc_address_key = 'h:1'",
        ] {
            let plan = plan(&pool, filter).await;
            assert!(
                plan.contains("idx_object_registrations_address_key"),
                "{filter}: {plan}"
            );
        }
    }
}
