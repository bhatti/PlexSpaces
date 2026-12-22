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

//! The `WorkflowStorage` conformance scenarios on SQLite.
//!
//! Each scenario gets a migrated database file of its own (`TestDb`, deleted on drop) and
//! the storage opened on it. The file, not `:memory:`, because the harness rewrites heartbeats
//! through a second connection (see `StorageControl`). The same scenarios run against DynamoDB
//! in `ddb_conformance_tests.rs`.

use super::storage_scenarios as scenarios;
use super::storage_scenarios::{epoch_now, storage_scenarios, Harness, StorageControl};
use async_trait::async_trait;
use plexspaces_actor::RequestContext;
use plexspaces_test_utils::test_db::TestDb;
use plexspaces_test_utils::wait::HANG_GUARD;
use plexspaces_workflow::SqlWorkflowStorage;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use sqlx::SqlitePool;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

/// Rewrites stored heartbeats through a second connection to the same database file.
struct SqliteControl {
    pool: SqlitePool,
}

#[async_trait]
impl StorageControl for SqliteControl {
    async fn backdate_heartbeat(
        &self,
        _ctx: &RequestContext,
        execution_id: &str,
        seconds_ago: i64,
    ) {
        sqlx::query("UPDATE workflow_executions SET last_heartbeat = ? WHERE execution_id = ?")
            .bind(epoch_now() - seconds_ago)
            .bind(execution_id)
            .execute(&self.pool)
            .await
            .unwrap();
    }

    async fn set_heartbeat(&self, _ctx: &RequestContext, execution_id: &str, epoch_seconds: i64) {
        sqlx::query("UPDATE workflow_executions SET last_heartbeat = ? WHERE execution_id = ?")
            .bind(epoch_seconds)
            .bind(execution_id)
            .execute(&self.pool)
            .await
            .unwrap();
    }

    async fn backdate_without_heartbeat(
        &self,
        _ctx: &RequestContext,
        execution_id: &str,
        seconds_ago: i64,
    ) {
        sqlx::query(
            "UPDATE workflow_executions SET last_heartbeat = NULL, updated_at = ?
             WHERE execution_id = ?",
        )
        .bind(epoch_now() - seconds_ago)
        .bind(execution_id)
        .execute(&self.pool)
        .await
        .unwrap();
    }

    async fn age_row(&self, _ctx: &RequestContext, execution_id: &str, seconds: i64) {
        // A heartbeat written by the storage is `CURRENT_TIMESTAMP` text, one written by the
        // controls above an epoch integer: convert by the stored type before subtracting
        sqlx::query(
            "UPDATE workflow_executions
             SET last_heartbeat = (CASE typeof(COALESCE(last_heartbeat, updated_at))
                     WHEN 'integer' THEN COALESCE(last_heartbeat, updated_at)
                     ELSE CAST(strftime('%s', COALESCE(last_heartbeat, updated_at)) AS INTEGER)
                 END) - ?,
                 not_before = not_before - ?
             WHERE execution_id = ?",
        )
        .bind(seconds)
        .bind(seconds)
        .bind(execution_id)
        .execute(&self.pool)
        .await
        .unwrap();
    }

    fn position_before_every_row(&self) -> String {
        // SQLite stores `created_at` and the heartbeat as epoch integers
        "0".to_string()
    }

    async fn corrupt_step_output(
        &self,
        _ctx: &RequestContext,
        _execution_id: &str,
        step_execution_id: &str,
    ) {
        sqlx::query("UPDATE step_executions SET output_json = '{oops' WHERE step_execution_id = ?")
            .bind(step_execution_id)
            .execute(&self.pool)
            .await
            .unwrap();
    }
}

/// A migrated database file and a harness over a storage opened on it. Keep the `TestDb`
/// alive for the duration of the scenario.
async fn open() -> (TestDb, Harness) {
    let database = TestDb::new();
    let path = database.path();
    plexspaces_db::run_migrations(path.to_str().unwrap())
        .await
        .unwrap();
    let storage = SqlWorkflowStorage::new_sqlite(path.to_str().unwrap())
        .await
        .unwrap();
    let options = SqliteConnectOptions::from_str(&database.url())
        .unwrap()
        .busy_timeout(Duration::from_secs(30));
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .unwrap();
    let harness = Harness {
        storage: Arc::new(storage),
        control: Arc::new(SqliteControl { pool }),
    };
    (database, harness)
}

macro_rules! sqlite_tests {
    ($($scenario:ident),* $(,)?) => {
        $(
            #[tokio::test]
            async fn $scenario() {
                let (_database, harness) = open().await;
                tokio::time::timeout(HANG_GUARD, scenarios::$scenario(harness))
                    .await
                    .expect("the scenario hung");
            }
        )*
    };
}

storage_scenarios!(sqlite_tests);
