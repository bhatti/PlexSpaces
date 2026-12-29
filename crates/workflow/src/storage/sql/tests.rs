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

//! Unit tests of the SQL storage.

use super::super::definition_codec::make_workflow_definition;
use super::*;
use serde_json::json;

fn ctx(tenant: &str, namespace: &str) -> RequestContext {
    RequestContext::new_without_auth(tenant.into(), namespace.into())
}

/// The decision of the first takeover of an execution nobody took over before.
fn first_resume() -> ClaimDecision<'static> {
    ClaimDecision::Resume {
        expected_attempts: 0,
        retry_delay_secs: 60,
    }
}

/// Moves every heartbeat into the past so staleness needs no real waiting.
async fn backdate_heartbeats(storage: &SqlWorkflowStorage) {
    let SqlPool::Sqlite(pool) = &storage.pool else {
        panic!("tests use SQLite");
    };
    sqlx::query("UPDATE workflow_executions SET last_heartbeat = datetime('now', '-1 hour')")
        .execute(pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn test_recovery_scan_takes_over_stale_executions_of_every_tenant() {
    let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();
    let owners = [ctx("tenant-a", "ns1"), ctx("tenant-b", "ns2")];
    let running = vec![ExecutionStatus::ExecutionStatusRunning];
    let mut execution_ids = Vec::new();
    for owner in &owners {
        let def = make_workflow_definition("wf", "Workflow", "1.0", vec![]);
        storage.save_definition(owner, &def).await.unwrap();
        let id = storage
            .create_execution_with_node(
                owner,
                "wf",
                "1.0",
                json!({}),
                HashMap::new(),
                Some("dead-node"),
            )
            .await
            .unwrap();
        storage
            .update_execution_status(owner, &id, ExecutionStatus::ExecutionStatusRunning)
            .await
            .unwrap();
        execution_ids.push(id);
    }
    backdate_heartbeats(&storage).await;

    // Only the system scope yields the cross-tenant proof
    assert!(matches!(
        RecoveryScope::from_system_context(&owners[0]),
        Err(WorkflowError::PermissionDenied)
    ));
    let recovery = RecoveryScope::from_system_context(&RequestContext::system_admin()).unwrap();

    let stale = storage
        .list_stale_executions(
            &recovery,
            None,
            300,
            running.clone(),
            CursorPageRequest::first(100),
        )
        .await
        .unwrap()
        .items;
    assert_eq!(stale.len(), 2);

    // Each takeover runs in the scope the scan returned for that execution
    for (scope, execution) in &stale {
        let index = execution_ids
            .iter()
            .position(|id| *id == execution.execution_id)
            .unwrap();
        assert_eq!(scope.tenant_id(), owners[index].tenant_id());
        assert_eq!(scope.namespace(), owners[index].namespace());
        storage
            .claim_stale_execution(
                scope,
                &execution.execution_id,
                "live-node",
                300,
                first_resume(),
            )
            .await
            .unwrap();
    }
    for (owner, id) in owners.iter().zip(&execution_ids) {
        let execution = storage.get_execution(owner, id).await.unwrap();
        assert_eq!(execution.node_id, "live-node");
    }

    // A takeover refreshes the heartbeat, so nothing is stale any more
    let stale = storage
        .list_stale_executions(&recovery, None, 300, running, CursorPageRequest::first(100))
        .await
        .unwrap()
        .items;
    assert!(stale.is_empty());
}

#[tokio::test]
async fn test_claim_stale_execution_displaces_only_a_stale_owner_within_scope() {
    let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();
    let owner = ctx("tenant-a", "ns1");
    let foreign = ctx("tenant-b", "ns1");
    let def = make_workflow_definition("wf", "Workflow", "1.0", vec![]);
    storage.save_definition(&owner, &def).await.unwrap();
    let id = storage
        .create_execution_with_node(
            &owner,
            "wf",
            "1.0",
            json!({}),
            HashMap::new(),
            Some("node-1"),
        )
        .await
        .unwrap();
    storage
        .update_execution_status(&owner, &id, ExecutionStatus::ExecutionStatusRunning)
        .await
        .unwrap();

    // A live owner (fresh heartbeat) is never displaced
    let live = storage
        .claim_stale_execution(&owner, &id, "node-2", 300, first_resume())
        .await;
    assert!(
        matches!(live, Err(WorkflowError::ConcurrentUpdate(_))),
        "{live:?}"
    );
    assert_eq!(
        storage.get_execution(&owner, &id).await.unwrap().node_id,
        "node-1"
    );

    backdate_heartbeats(&storage).await;

    // A foreign tenant cannot claim, and learns nothing about the execution
    let denied = storage
        .claim_stale_execution(&foreign, &id, "node-2", 300, first_resume())
        .await;
    assert!(
        matches!(denied, Err(WorkflowError::NotFound(_))),
        "{denied:?}"
    );

    let attempts = storage
        .claim_stale_execution(&owner, &id, "node-2", 300, first_resume())
        .await
        .unwrap();
    assert_eq!(attempts, 1);
    assert_eq!(
        storage.get_execution(&owner, &id).await.unwrap().node_id,
        "node-2"
    );

    // The winner's heartbeat is fresh, so a second claimant loses
    let lost = storage
        .claim_stale_execution(&owner, &id, "node-3", 300, first_resume())
        .await;
    assert!(
        matches!(lost, Err(WorkflowError::ConcurrentUpdate(_))),
        "{lost:?}"
    );
    assert_eq!(
        storage.get_execution(&owner, &id).await.unwrap().node_id,
        "node-2"
    );
}

#[tokio::test]
async fn test_claim_stale_execution_ignores_finished_executions() {
    let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();
    let owner = ctx("tenant-a", "ns1");
    let def = make_workflow_definition("wf", "Workflow", "1.0", vec![]);
    storage.save_definition(&owner, &def).await.unwrap();
    let id = storage
        .create_execution_with_node(&owner, "wf", "1.0", json!({}), HashMap::new(), Some("n1"))
        .await
        .unwrap();
    storage
        .update_execution_status(&owner, &id, ExecutionStatus::ExecutionStatusCompleted)
        .await
        .unwrap();
    backdate_heartbeats(&storage).await;

    let result = storage
        .claim_stale_execution(&owner, &id, "n2", 300, first_resume())
        .await;
    assert!(
        matches!(result, Err(WorkflowError::ConcurrentUpdate(_))),
        "{result:?}"
    );
}

#[tokio::test]
async fn test_definitions_of_different_tenants_with_the_same_id_coexist() {
    let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();
    let (a, b) = (ctx("tenant-a", "ns"), ctx("tenant-b", "ns"));
    storage
        .save_definition(
            &a,
            &make_workflow_definition("wf", "A's flow", "1.0", vec![]),
        )
        .await
        .unwrap();
    // Same id and version under another tenant must not touch tenant A's row
    storage
        .save_definition(
            &b,
            &make_workflow_definition("wf", "B's flow", "1.0", vec![]),
        )
        .await
        .unwrap();

    assert_eq!(
        storage.get_definition(&a, "wf", "1.0").await.unwrap().name,
        "A's flow"
    );
    assert_eq!(
        storage.get_definition(&b, "wf", "1.0").await.unwrap().name,
        "B's flow"
    );
    assert_eq!(
        storage
            .list_definitions(&a, None, CursorPageRequest::first(100))
            .await
            .unwrap()
            .items
            .len(),
        1
    );
    assert_eq!(
        storage
            .list_definitions(&b, None, CursorPageRequest::first(100))
            .await
            .unwrap()
            .items
            .len(),
        1
    );

    // Saving again as A replaces only A's definition
    storage
        .save_definition(
            &a,
            &make_workflow_definition("wf", "A's flow v2", "1.0", vec![]),
        )
        .await
        .unwrap();
    assert_eq!(
        storage.get_definition(&a, "wf", "1.0").await.unwrap().name,
        "A's flow v2"
    );
    assert_eq!(
        storage.get_definition(&b, "wf", "1.0").await.unwrap().name,
        "B's flow"
    );

    // The same tenant in another namespace is a separate definition too
    let a_other = ctx("tenant-a", "other-ns");
    storage
        .save_definition(
            &a_other,
            &make_workflow_definition("wf", "A other", "1.0", vec![]),
        )
        .await
        .unwrap();
    assert_eq!(
        storage.get_definition(&a, "wf", "1.0").await.unwrap().name,
        "A's flow v2"
    );

    // Deleting B's definition leaves A's
    storage.delete_definition(&b, "wf", "1.0").await.unwrap();
    assert!(matches!(
        storage.get_definition(&b, "wf", "1.0").await,
        Err(WorkflowError::NotFound(_))
    ));
    assert_eq!(
        storage.get_definition(&a, "wf", "1.0").await.unwrap().name,
        "A's flow v2"
    );
}

#[tokio::test]
async fn test_execution_cannot_reference_another_tenants_definition() {
    let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();
    let (a, b) = (ctx("tenant-a", "ns"), ctx("tenant-b", "ns"));
    storage
        .save_definition(
            &a,
            &make_workflow_definition("wf", "A's flow", "1.0", vec![]),
        )
        .await
        .unwrap();

    let result = storage
        .create_execution(&b, "wf", "1.0", json!({}), HashMap::new())
        .await;
    assert!(
        matches!(result, Err(WorkflowError::NotFound(_))),
        "{result:?}"
    );
}

#[tokio::test]
async fn test_empty_tenant_or_namespace_is_refused_by_every_method() {
    let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();
    let owner = ctx("tenant-a", "ns");
    storage
        .save_definition(
            &owner,
            &make_workflow_definition("wf", "Flow", "1.0", vec![]),
        )
        .await
        .unwrap();
    let exec = storage
        .create_execution(&owner, "wf", "1.0", json!({}), HashMap::new())
        .await
        .unwrap();
    let step = storage
        .create_step_execution(&owner, &exec, "s", json!({}))
        .await
        .unwrap();
    let running = || ExecutionStatus::ExecutionStatusRunning;
    let definition = make_workflow_definition("x", "X", "1", vec![]);

    fn refused<T: std::fmt::Debug>(what: &str, result: Result<T, WorkflowError>) {
        assert!(
            matches!(result, Err(WorkflowError::PermissionDenied)),
            "{what}: {result:?}"
        );
    }

    for scope in [
        ctx("", "ns"),
        ctx("tenant-a", ""),
        ctx("", ""),
        RequestContext::system_admin(),
    ] {
        refused(
            "save_definition",
            storage.save_definition(&scope, &definition).await,
        );
        refused(
            "get_definition",
            storage.get_definition(&scope, "wf", "1.0").await,
        );
        refused(
            "list_definitions",
            storage
                .list_definitions(&scope, None, CursorPageRequest::first(10))
                .await,
        );
        refused(
            "delete_definition",
            storage.delete_definition(&scope, "wf", "1.0").await,
        );
        refused(
            "create_execution",
            storage
                .create_execution(&scope, "wf", "1.0", json!({}), HashMap::new())
                .await,
        );
        refused(
            "create_execution_with_node",
            storage
                .create_execution_with_node(&scope, "wf", "1.0", json!({}), HashMap::new(), None)
                .await,
        );
        refused("get_execution", storage.get_execution(&scope, &exec).await);
        refused(
            "update_execution_status",
            storage
                .update_execution_status(&scope, &exec, running())
                .await,
        );
        refused(
            "update_execution_status_with_version",
            storage
                .update_execution_status_with_version(&scope, &exec, running(), Some(1))
                .await,
        );
        refused(
            "update_heartbeat",
            storage.update_heartbeat(&scope, &exec, "n").await,
        );
        refused(
            "update_execution_output",
            storage
                .update_execution_output(&scope, &exec, json!({}))
                .await,
        );
        refused(
            "update_execution_output_with_version",
            storage
                .update_execution_output_with_version(&scope, &exec, json!({}), Some(1))
                .await,
        );
        refused(
            "create_step_execution",
            storage
                .create_step_execution(&scope, &exec, "s", json!({}))
                .await,
        );
        refused(
            "create_step_execution_with_attempt",
            storage
                .create_step_execution_with_attempt(&scope, &exec, "s", json!({}), 2)
                .await,
        );
        refused(
            "get_step_execution",
            storage.get_step_execution(&scope, &step).await,
        );
        refused(
            "complete_step_execution",
            storage
                .complete_step_execution(&scope, &step, StepStatus::StepStatusCompleted, None, None)
                .await,
        );
        refused(
            "get_step_execution_history",
            storage
                .get_step_execution_history(&scope, &exec, CursorPageRequest::first(10))
                .await,
        );
        refused(
            "send_signal",
            storage.send_signal(&scope, &exec, "go", json!({})).await,
        );
        refused(
            "check_signal",
            storage.check_signal(&scope, &exec, "go").await,
        );
        refused(
            "list_executions_by_status",
            storage
                .list_executions_by_status(
                    &scope,
                    vec![running()],
                    None,
                    None,
                    CursorPageRequest::first(10),
                )
                .await,
        );
        refused(
            "claim_stale_execution",
            storage
                .claim_stale_execution(&scope, &exec, "n", 0, first_resume())
                .await,
        );
    }

    // Nothing was changed by the refused calls
    let untouched = storage.get_execution(&owner, &exec).await.unwrap();
    assert_eq!(
        untouched.execution_status(),
        ExecutionStatus::ExecutionStatusPending
    );
    let history = storage
        .get_step_execution_history(&owner, &exec, CursorPageRequest::first(10))
        .await
        .unwrap();
    assert_eq!(history.items.len(), 1);
}

/// Stores `input_json` as the input of a new execution, bypassing the write-time check, as
/// rows written by an older version could be.
async fn insert_raw_execution(
    storage: &SqlWorkflowStorage,
    owner: &RequestContext,
    input_json: &str,
) -> String {
    let SqlPool::Sqlite(pool) = &storage.pool else {
        panic!("tests use SQLite");
    };
    let id = ulid::Ulid::new().to_string();
    sqlx::query(
        "INSERT INTO workflow_executions
         (execution_id, definition_id, definition_version, status, input_json,
          tenant_id, namespace)
         VALUES (?, 'wf', '1.0', 'RUNNING', ?, ?, ?)",
    )
    .bind(&id)
    .bind(input_json)
    .bind(owner.tenant_id())
    .bind(owner.namespace())
    .execute(pool)
    .await
    .unwrap();
    id
}

#[tokio::test]
async fn test_list_skips_an_unreadable_row_instead_of_failing() {
    let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();
    let owner = ctx("tenant-a", "ns");
    storage
        .save_definition(
            &owner,
            &make_workflow_definition("wf", "Flow", "1.0", vec![]),
        )
        .await
        .unwrap();
    let good = insert_raw_execution(&storage, &owner, r#"{"n": 1}"#).await;
    let inexact = format!(r#"{{"n": {}}}"#, i64::MAX);
    let bad = insert_raw_execution(&storage, &owner, &inexact).await;

    let running = vec![ExecutionStatus::ExecutionStatusRunning];
    let listed = storage
        .list_executions_by_status(
            &owner,
            running.clone(),
            None,
            None,
            CursorPageRequest::first(100),
        )
        .await
        .unwrap();
    let ids: Vec<_> = listed
        .items
        .iter()
        .map(|e| e.execution_id.as_str())
        .collect();
    assert_eq!(ids, vec![good.as_str()]);

    // The unreadable row is still reported when asked for directly
    assert!(matches!(
        storage.get_execution(&owner, &bad).await,
        Err(WorkflowError::Serialization(_))
    ));

    // The stale scan skips it the same way
    backdate_heartbeats(&storage).await;
    let recovery = RecoveryScope::from_system_context(&RequestContext::system_admin()).unwrap();
    let stale = storage
        .list_stale_executions(&recovery, None, 300, running, CursorPageRequest::first(100))
        .await
        .unwrap()
        .items;
    assert_eq!(stale.len(), 1);
    assert_eq!(stale[0].1.execution_id, good);
}

#[tokio::test]
async fn test_list_definitions_skips_an_undecodable_definition() {
    let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();
    let owner = ctx("tenant-a", "ns");
    storage
        .save_definition(
            &owner,
            &make_workflow_definition("good", "Good", "1.0", vec![]),
        )
        .await
        .unwrap();
    let SqlPool::Sqlite(pool) = &storage.pool else {
        panic!("tests use SQLite");
    };
    sqlx::query(
        "INSERT INTO workflow_definitions
         (id, version, name, tenant_id, namespace, definition_proto)
         VALUES ('bad', '1.0', 'Bad', ?, ?, ?)",
    )
    .bind(owner.tenant_id())
    .bind(owner.namespace())
    .bind(vec![0xffu8, 0xff, 0xff])
    .execute(pool)
    .await
    .unwrap();

    let listed = storage
        .list_definitions(&owner, None, CursorPageRequest::first(100))
        .await
        .unwrap()
        .items;
    let ids: Vec<_> = listed.iter().map(|d| d.id.as_str()).collect();
    assert_eq!(ids, vec!["good"]);
    assert!(matches!(
        storage.get_definition(&owner, "bad", "1.0").await,
        Err(WorkflowError::Serialization(_))
    ));
}

#[tokio::test]
async fn test_step_history_fails_on_an_unreadable_row_naming_it() {
    let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();
    let owner = ctx("tenant-a", "ns");
    storage
        .save_definition(
            &owner,
            &make_workflow_definition("wf", "Flow", "1.0", vec![]),
        )
        .await
        .unwrap();
    let exec = storage
        .create_execution(&owner, "wf", "1.0", json!({}), HashMap::new())
        .await
        .unwrap();
    let good = storage
        .create_step_execution(&owner, &exec, "s1", json!({"n": 1}))
        .await
        .unwrap();
    let bad = storage
        .create_step_execution(&owner, &exec, "s2", json!({"n": 1}))
        .await
        .unwrap();
    let SqlPool::Sqlite(pool) = &storage.pool else {
        panic!("tests use SQLite");
    };
    sqlx::query("UPDATE step_executions SET output_json = ? WHERE step_execution_id = ?")
        .bind(format!(r#"{{"n": {}}}"#, i64::MAX))
        .bind(&bad)
        .execute(pool)
        .await
        .unwrap();

    // The history is not returned without the row: a resume must not run from step 0
    let history = storage
        .get_step_execution_history(&owner, &exec, CursorPageRequest::first(100))
        .await;
    match history {
        Err(WorkflowError::Storage(message)) => {
            assert!(message.contains(&bad), "the error names the row: {message}");
            assert!(!message.contains(&good), "{message}");
        }
        other => panic!("expected a Storage error, got {other:?}"),
    }
}

#[tokio::test]
async fn test_inexact_integers_are_rejected_on_every_write() {
    let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();
    let owner = ctx("tenant-a", "ns");
    storage
        .save_definition(
            &owner,
            &make_workflow_definition("wf", "Flow", "1.0", vec![]),
        )
        .await
        .unwrap();
    let bad = json!({"nested": [i64::MAX]});

    let created = storage
        .create_execution(&owner, "wf", "1.0", bad.clone(), HashMap::new())
        .await;
    assert!(
        matches!(created, Err(WorkflowError::Serialization(_))),
        "{created:?}"
    );

    let exec = storage
        .create_execution(&owner, "wf", "1.0", json!({"ok": 1}), HashMap::new())
        .await
        .unwrap();
    let output = storage
        .update_execution_output(&owner, &exec, bad.clone())
        .await;
    assert!(
        matches!(output, Err(WorkflowError::Serialization(_))),
        "{output:?}"
    );
    let step_input = storage
        .create_step_execution(&owner, &exec, "s", bad.clone())
        .await;
    assert!(
        matches!(step_input, Err(WorkflowError::Serialization(_))),
        "{step_input:?}"
    );
    let signal = storage.send_signal(&owner, &exec, "go", bad.clone()).await;
    assert!(
        matches!(signal, Err(WorkflowError::Serialization(_))),
        "{signal:?}"
    );
    let step = storage
        .create_step_execution(&owner, &exec, "s", json!({}))
        .await
        .unwrap();
    let completed = storage
        .complete_step_execution(
            &owner,
            &step,
            StepStatus::StepStatusCompleted,
            Some(bad),
            None,
        )
        .await;
    assert!(
        matches!(completed, Err(WorkflowError::Serialization(_))),
        "{completed:?}"
    );

    // Nothing was stored by the rejected writes, so every read still works
    let execution = storage.get_execution(&owner, &exec).await.unwrap();
    assert!(execution.output.is_none());
    assert_eq!(
        storage.check_signal(&owner, &exec, "go").await.unwrap(),
        None
    );
    let step_execution = storage.get_step_execution(&owner, &step).await.unwrap();
    assert!(step_execution.output.is_none());
}

#[tokio::test]
async fn test_heartbeat_by_a_node_that_does_not_own_the_execution_is_reported() {
    let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();
    let owner = ctx("tenant-a", "ns");
    storage
        .save_definition(
            &owner,
            &make_workflow_definition("wf", "Flow", "1.0", vec![]),
        )
        .await
        .unwrap();
    let exec = storage
        .create_execution_with_node(&owner, "wf", "1.0", json!({}), HashMap::new(), Some("n1"))
        .await
        .unwrap();
    storage.update_heartbeat(&owner, &exec, "n1").await.unwrap();
    let other = storage.update_heartbeat(&owner, &exec, "n2").await;
    assert!(
        matches!(other, Err(WorkflowError::ConcurrentUpdate(_))),
        "{other:?}"
    );
    let missing = storage.update_heartbeat(&owner, "no-such-id", "n1").await;
    assert!(
        matches!(missing, Err(WorkflowError::NotFound(_))),
        "{missing:?}"
    );
}

fn sqlite_pool(storage: &SqlWorkflowStorage) -> &SqlitePool {
    let SqlPool::Sqlite(pool) = &storage.pool else {
        panic!("tests use SQLite");
    };
    pool
}

/// Stores an execution row directly, bypassing the write-time checks, as rows written by
/// an older version or by hand could be. `heartbeat_sql` and `updated_at_sql` are SQL
/// expressions for the two timestamp columns.
async fn insert_raw_row(
    storage: &SqlWorkflowStorage,
    owner: &RequestContext,
    columns: (&str, &str),
    heartbeat_sql: &str,
    updated_at_sql: &str,
) -> String {
    let (status, input_json) = columns;
    let id = ulid::Ulid::new().to_string();
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "INSERT INTO workflow_executions
         (execution_id, definition_id, definition_version, status, input_json,
          tenant_id, namespace, last_heartbeat, updated_at)
         VALUES (?, 'wf', '1.0', ?, ?, ?, ?, {heartbeat_sql}, {updated_at_sql})"
    )))
    .bind(&id)
    .bind(status)
    .bind(input_json)
    .bind(owner.tenant_id())
    .bind(owner.namespace())
    .execute(sqlite_pool(storage))
    .await
    .unwrap();
    id
}

async fn storage_with_definition(owner: &RequestContext) -> SqlWorkflowStorage {
    let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();
    storage
        .save_definition(
            owner,
            &make_workflow_definition("wf", "Flow", "1.0", vec![]),
        )
        .await
        .unwrap();
    storage
}

#[tokio::test]
async fn test_stale_predicate_reads_integer_and_text_timestamps() {
    let owner = ctx("tenant-a", "ns");
    let storage = storage_with_definition(&owner).await;
    const NOW: &str = "CAST(strftime('%s', 'now') AS INTEGER)";
    // No heartbeat and an old update time (the column default is epoch seconds)
    let old_update = insert_raw_row(&storage, &owner, ("RUNNING", "{}"), "NULL", "1000").await;
    // No heartbeat and a fresh update time
    let fresh_update = insert_raw_row(&storage, &owner, ("RUNNING", "{}"), "NULL", NOW).await;
    // An old integer heartbeat wins over a fresh update time
    let old_heartbeat = insert_raw_row(&storage, &owner, ("PENDING", "{}"), "1000", NOW).await;
    // A heartbeat written as CURRENT_TIMESTAMP text, as every write does
    let fresh_text = insert_raw_row(
        &storage,
        &owner,
        ("RUNNING", "{}"),
        "CURRENT_TIMESTAMP",
        "1000",
    )
    .await;
    let old_text = insert_raw_row(
        &storage,
        &owner,
        ("RUNNING", "{}"),
        "datetime('now', '-1 hour')",
        "CURRENT_TIMESTAMP",
    )
    .await;

    let recovery = RecoveryScope::from_system_context(&RequestContext::system_admin()).unwrap();
    let statuses = vec![
        ExecutionStatus::ExecutionStatusRunning,
        ExecutionStatus::ExecutionStatusPending,
    ];
    let stale = storage
        .list_stale_executions(
            &recovery,
            None,
            300,
            statuses,
            CursorPageRequest::first(100),
        )
        .await
        .unwrap()
        .items;
    let mut stale_ids: Vec<_> = stale.iter().map(|(_, e)| e.execution_id.clone()).collect();
    stale_ids.sort();
    let mut expected = vec![old_update.clone(), old_heartbeat, old_text.clone()];
    expected.sort();
    assert_eq!(stale_ids, expected);
    // Oldest first: the 1970 timestamps precede the one-hour-old one
    assert_eq!(stale.last().unwrap().1.execution_id, old_text);

    // The claim applies the same predicate
    storage
        .claim_stale_execution(&owner, &old_update, "n2", 300, first_resume())
        .await
        .unwrap();
    for fresh in [fresh_update, fresh_text] {
        let result = storage
            .claim_stale_execution(&owner, &fresh, "n2", 300, first_resume())
            .await;
        assert!(
            matches!(result, Err(WorkflowError::ConcurrentUpdate(_))),
            "{result:?}"
        );
    }
}

#[tokio::test]
async fn test_rows_that_do_not_parse_are_skipped_in_every_list() {
    let owner = ctx("tenant-a", "ns");
    let storage = storage_with_definition(&owner).await;
    let running = ExecutionStatus::ExecutionStatusRunning;
    let old = "datetime('now', '-1 hour')";
    let good = insert_raw_row(&storage, &owner, ("RUNNING", r#"{"n": 1}"#), old, old).await;
    let bad_json = insert_raw_row(&storage, &owner, ("RUNNING", "{oops"), old, old).await;
    let unknown_status = insert_raw_row(&storage, &owner, ("UNSPECIFIED", "{}"), old, old).await;

    let statuses = vec![running, ExecutionStatus::ExecutionStatusUnspecified];
    let listed = storage
        .list_executions_by_status(
            &owner,
            statuses.clone(),
            None,
            None,
            CursorPageRequest::first(100),
        )
        .await
        .unwrap();
    let ids: Vec<_> = listed
        .items
        .iter()
        .map(|e| e.execution_id.as_str())
        .collect();
    assert_eq!(ids, vec![good.as_str()]);

    let recovery = RecoveryScope::from_system_context(&RequestContext::system_admin()).unwrap();
    let stale = storage
        .list_stale_executions(
            &recovery,
            None,
            300,
            statuses,
            CursorPageRequest::first(100),
        )
        .await
        .unwrap()
        .items;
    assert_eq!(stale.len(), 1);
    assert_eq!(stale[0].1.execution_id, good);

    // A direct read reports the row instead of hiding it or inventing a value
    let direct = storage.get_execution(&owner, &bad_json).await;
    assert!(
        matches!(direct, Err(WorkflowError::Serialization(_))),
        "{direct:?}"
    );
    let direct = storage.get_execution(&owner, &unknown_status).await;
    assert!(
        matches!(direct, Err(WorkflowError::InvalidDefinition(_))),
        "{direct:?}"
    );
}

#[tokio::test]
async fn test_a_resume_log_is_all_or_nothing_when_a_later_page_has_an_unreadable_row() {
    let owner = ctx("tenant-a", "ns");
    let storage = storage_with_definition(&owner).await;
    let exec = storage
        .create_execution(&owner, "wf", "1.0", json!({}), HashMap::new())
        .await
        .unwrap();
    let mut steps = Vec::new();
    for index in 0..5 {
        let step = format!("s{index}");
        steps.push(
            storage
                .create_step_execution(&owner, &exec, &step, json!({}))
                .await
                .unwrap(),
        );
    }
    // Page size 2: the fifth row is on the third page; the first two pages read fine
    sqlx::query("UPDATE step_executions SET output_json = '{oops' WHERE step_execution_id = ?")
        .bind(&steps[4])
        .execute(sqlite_pool(&storage))
        .await
        .unwrap();

    match crate::resume::ResumeLog::load_bounded(&storage, &owner, &exec, 2, 100).await {
        Err(WorkflowError::Storage(message)) => {
            assert!(
                message.contains(&exec),
                "the error names the execution: {message}"
            );
            assert!(message.contains(&steps[4]), "and the row: {message}");
            assert!(!message.contains("oops"), "never the payload: {message}");
        }
        Ok(_) => panic!("a log with an unreadable row must not load, not even partly"),
        Err(other) => panic!("expected a Storage error, got {other:?}"),
    }
}

#[tokio::test]
async fn test_a_token_with_a_bad_time_or_id_never_fails_a_query() {
    // A position that is no timestamp is the shared malformed-token error on both SQL
    // dialects (INVALID_ARGUMENT), never a failed query or a comparison of unlike types
    let (storage, owner, exec) = storage_with_execution().await;
    for position in ["", "not-a-time", "9999999999999999999999"] {
        let key = encode_key(&["tenant-a", "ns", position, "id"]);
        let token = plexspaces_common::paging::encode_token(&key);
        let page = CursorPageRequest::continuing(5, &token);
        let listed = storage
            .list_executions_by_status(
                &owner,
                vec![ExecutionStatus::ExecutionStatusRunning],
                None,
                None,
                page.clone(),
            )
            .await;
        assert!(
            matches!(&listed, Err(WorkflowError::InvalidDefinition(m)) if m.contains("malformed")),
            "{position:?}: {listed:?}"
        );
        // The history key is `[tenant, namespace, step execution id]`
        let key = encode_key(&["tenant-a", "ns", position]);
        let page = CursorPageRequest::continuing(5, &plexspaces_common::paging::encode_token(&key));
        let history = storage
            .get_step_execution_history(&owner, &exec, page)
            .await;
        if position.is_empty() {
            // An empty step id could never have been issued (step 8a-4: the id fields of a
            // token follow the id rule)
            assert!(
                matches!(&history, Err(WorkflowError::InvalidDefinition(m)) if m.contains("malformed")),
                "{history:?}"
            );
        } else {
            assert!(history.unwrap().items.is_empty(), "{position:?}");
        }
    }
    // The stale scan reads its position as a number and says so when it is not one
    let recovery = RecoveryScope::from_system_context(&RequestContext::system_admin()).unwrap();
    let key = encode_key(&["tenant-a", "ns", "soon", "id"]);
    let page = CursorPageRequest::continuing(5, &plexspaces_common::paging::encode_token(&key));
    let scan = storage
        .list_stale_executions(
            &recovery,
            None,
            300,
            vec![ExecutionStatus::ExecutionStatusRunning],
            page,
        )
        .await;
    assert!(
        matches!(scan, Err(WorkflowError::InvalidDefinition(_))),
        "{scan:?}"
    );
}

#[tokio::test]
async fn test_step_rows_with_invalid_json_or_status_fail_the_history_read() {
    let owner = ctx("tenant-a", "ns");
    let storage = storage_with_definition(&owner).await;
    let exec = storage
        .create_execution(&owner, "wf", "1.0", json!({}), HashMap::new())
        .await
        .unwrap();
    storage
        .create_step_execution(&owner, &exec, "good", json!({}))
        .await
        .unwrap();
    let bad_output = storage
        .create_step_execution(&owner, &exec, "bad-output", json!({}))
        .await
        .unwrap();
    let pool = sqlite_pool(&storage);
    sqlx::query("UPDATE step_executions SET output_json = '{oops' WHERE step_execution_id = ?")
        .bind(&bad_output)
        .execute(pool)
        .await
        .unwrap();

    let history = storage
        .get_step_execution_history(&owner, &exec, CursorPageRequest::first(100))
        .await;
    match history {
        Err(WorkflowError::Storage(message)) => assert!(message.contains(&bad_output), "{message}"),
        other => panic!("expected a Storage error, got {other:?}"),
    }
    let direct = storage.get_step_execution(&owner, &bad_output).await;
    assert!(
        matches!(direct, Err(WorkflowError::Serialization(_))),
        "{direct:?}"
    );

    // An unknown status fails the read the same way
    sqlx::query("UPDATE step_executions SET output_json = NULL WHERE step_execution_id = ?")
        .bind(&bad_output)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("UPDATE step_executions SET status = 'MYSTERY' WHERE step_execution_id = ?")
        .bind(&bad_output)
        .execute(pool)
        .await
        .unwrap();
    let history = storage
        .get_step_execution_history(&owner, &exec, CursorPageRequest::first(100))
        .await;
    match history {
        Err(WorkflowError::Storage(message)) => assert!(message.contains(&bad_output), "{message}"),
        other => panic!("expected a Storage error, got {other:?}"),
    }
}

/// Stores a signal directly so that its timestamp and id are chosen by the test.
async fn insert_raw_signal(
    storage: &SqlWorkflowStorage,
    execution_id: &str,
    signal_id: &str,
    payload: &str,
) {
    sqlx::query(
        "INSERT INTO signals (signal_id, execution_id, signal_name, payload, received_at)
         VALUES (?, ?, 'go', ?, 1000)",
    )
    .bind(signal_id)
    .bind(execution_id)
    .bind(payload)
    .execute(sqlite_pool(storage))
    .await
    .unwrap();
}

async fn storage_with_execution() -> (SqlWorkflowStorage, RequestContext, String) {
    let owner = ctx("tenant-a", "ns");
    let storage = storage_with_definition(&owner).await;
    let exec = storage
        .create_execution(&owner, "wf", "1.0", json!({}), HashMap::new())
        .await
        .unwrap();
    (storage, owner, exec)
}

#[tokio::test]
async fn test_signals_of_the_same_second_are_consumed_in_arrival_order() {
    let (storage, owner, exec) = storage_with_execution().await;
    // Same timestamp; the ids are in the opposite order of arrival, as ULIDs of one
    // millisecond can be
    insert_raw_signal(&storage, &exec, "01B", r#"{"n": 1}"#).await;
    insert_raw_signal(&storage, &exec, "01A", r#"{"n": 2}"#).await;

    let first = storage.check_signal(&owner, &exec, "go").await.unwrap();
    let second = storage.check_signal(&owner, &exec, "go").await.unwrap();
    let third = storage.check_signal(&owner, &exec, "go").await.unwrap();
    assert_eq!(
        (first, second, third),
        (Some(json!({"n": 1})), Some(json!({"n": 2})), None)
    );
}

#[tokio::test]
async fn test_earlier_signals_are_consumed_before_later_ones() {
    let (storage, owner, exec) = storage_with_execution().await;
    // Arrived in the later second but inserted first
    sqlx::query(
        "INSERT INTO signals (signal_id, execution_id, signal_name, payload, received_at)
         VALUES ('01A', ?, 'go', '{\"n\": 2}', 2000), ('01B', ?, 'go', '{\"n\": 1}', 1000)",
    )
    .bind(&exec)
    .bind(&exec)
    .execute(sqlite_pool(&storage))
    .await
    .unwrap();

    let first = storage.check_signal(&owner, &exec, "go").await.unwrap();
    let second = storage.check_signal(&owner, &exec, "go").await.unwrap();
    assert_eq!(
        (first, second),
        (Some(json!({"n": 1})), Some(json!({"n": 2})))
    );
}

#[tokio::test]
async fn test_concurrent_consumers_receive_distinct_signals() {
    let (storage, owner, exec) = storage_with_execution().await;
    insert_raw_signal(&storage, &exec, "01A", r#"{"n": 1}"#).await;
    insert_raw_signal(&storage, &exec, "01B", r#"{"n": 2}"#).await;

    let barrier = tokio::sync::Barrier::new(2);
    let consume = || async {
        barrier.wait().await;
        storage.check_signal(&owner, &exec, "go").await.unwrap()
    };
    let (a, b) = tokio::join!(consume(), consume());

    let mut received = vec![a.unwrap(), b.unwrap()];
    received.sort_by_key(|payload| payload["n"].as_i64());
    assert_eq!(received, vec![json!({"n": 1}), json!({"n": 2})]);
    assert_eq!(
        storage.check_signal(&owner, &exec, "go").await.unwrap(),
        None
    );
}

#[tokio::test]
async fn test_a_signal_with_an_unparsable_payload_is_consumed_and_skipped() {
    let (storage, owner, exec) = storage_with_execution().await;
    insert_raw_signal(&storage, &exec, "01A", "{oops").await;
    insert_raw_signal(&storage, &exec, "01B", r#"{"n": 2}"#).await;

    let received = storage.check_signal(&owner, &exec, "go").await.unwrap();
    assert_eq!(received, Some(json!({"n": 2})));
    // The unparsable signal is gone too; it does not come back
    let remaining: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM signals")
        .fetch_one(sqlite_pool(&storage))
        .await
        .unwrap();
    assert_eq!(remaining, 0);
}

/// A migrated SQLite file that is removed with its WAL files when dropped.
struct TempDatabase(std::path::PathBuf);

impl TempDatabase {
    async fn new() -> Self {
        let path = std::env::temp_dir().join(format!("workflow-{}.db", ulid::Ulid::new()));
        plexspaces_db::run_migrations(path.to_str().unwrap())
            .await
            .unwrap();
        Self(path)
    }

    async fn open(&self) -> SqlWorkflowStorage {
        SqlWorkflowStorage::new_sqlite(self.0.to_str().unwrap())
            .await
            .unwrap()
    }
}

impl Drop for TempDatabase {
    fn drop(&mut self) {
        for suffix in ["", "-wal", "-shm"] {
            let mut file = self.0.clone().into_os_string();
            file.push(suffix);
            let _ = std::fs::remove_file(file);
        }
    }
}

#[tokio::test]
async fn test_two_claimants_on_separate_connections_exactly_one_wins() {
    let database = TempDatabase::new().await;
    // Two storages on one file are two connections
    let (first, second) = (database.open().await, database.open().await);
    let owner = ctx("tenant-a", "ns");
    first
        .save_definition(
            &owner,
            &make_workflow_definition("wf", "Flow", "1.0", vec![]),
        )
        .await
        .unwrap();
    let exec = first
        .create_execution_with_node(&owner, "wf", "1.0", json!({}), HashMap::new(), Some("dead"))
        .await
        .unwrap();
    first
        .update_execution_status(&owner, &exec, ExecutionStatus::ExecutionStatusRunning)
        .await
        .unwrap();
    backdate_heartbeats(&first).await;

    let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(2));
    let claim = |storage: SqlWorkflowStorage, node: &'static str| {
        let (owner, exec, barrier) = (owner.clone(), exec.clone(), barrier.clone());
        tokio::spawn(async move {
            barrier.wait().await;
            (
                node,
                storage
                    .claim_stale_execution(&owner, &exec, node, 300, first_resume())
                    .await,
            )
        })
    };
    let (a, b) = tokio::join!(claim(first.clone(), "node-a"), claim(second, "node-b"));
    let results = [a.unwrap(), b.unwrap()];

    // The file runs in WAL mode with a busy timeout, so the connection that waits for the
    // write lock waits instead of failing with "database is locked"; the loser then finds
    // the heartbeat fresh. Anything but ConcurrentUpdate is a failure of the statement.
    let winners: Vec<_> = results.iter().filter(|(_, r)| r.is_ok()).collect();
    assert_eq!(winners.len(), 1, "{results:?}");
    let losers: Vec<_> = results.iter().filter(|(_, r)| r.is_err()).collect();
    assert_eq!(losers.len(), 1, "{results:?}");
    assert!(
        matches!(losers[0].1, Err(WorkflowError::ConcurrentUpdate(_))),
        "{results:?}"
    );
    let owner_now = first.get_execution(&owner, &exec).await.unwrap().node_id;
    assert_eq!(owner_now, winners[0].0);
}

#[tokio::test]
async fn test_delete_definition_without_a_version_deletes_every_version() {
    let owner = ctx("tenant-a", "ns");
    let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();
    for version in ["1.0", "2.0"] {
        let definition = make_workflow_definition("wf", "Flow", version, vec![]);
        storage.save_definition(&owner, &definition).await.unwrap();
    }
    let other = make_workflow_definition("other", "Other", "1.0", vec![]);
    storage.save_definition(&owner, &other).await.unwrap();

    storage.delete_definition(&owner, "wf", "").await.unwrap();

    let left = storage
        .list_definitions(&owner, None, CursorPageRequest::first(100))
        .await
        .unwrap()
        .items;
    let ids: Vec<_> = left.iter().map(|d| d.id.as_str()).collect();
    assert_eq!(ids, vec!["other"]);
}

#[tokio::test]
async fn test_execution_of_a_missing_definition_is_not_found() {
    let owner = ctx("tenant-a", "ns");
    let storage = storage_with_definition(&owner).await;
    for (id, version) in [("nope", "1.0"), ("wf", "9.9")] {
        let result = storage
            .create_execution(&owner, id, version, json!({}), HashMap::new())
            .await;
        assert!(
            matches!(result, Err(WorkflowError::NotFound(_))),
            "{result:?}"
        );
    }
}

#[tokio::test]
async fn test_claim_ignores_a_threshold_too_large_for_the_database() {
    let owner = ctx("tenant-a", "ns");
    let storage = storage_with_definition(&owner).await;
    let old = "datetime('now', '-1 hour')";
    let id = insert_raw_row(&storage, &owner, ("RUNNING", "{}"), old, old).await;

    // u64::MAX must not wrap into a negative threshold that makes everything stale
    let result = storage
        .claim_stale_execution(&owner, &id, "n2", u64::MAX, first_resume())
        .await;
    assert!(
        matches!(result, Err(WorkflowError::ConcurrentUpdate(_))),
        "{result:?}"
    );
}

#[tokio::test]
async fn test_recovery_scan_can_be_limited_to_one_scope() {
    let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();
    let owners = [
        ctx("tenant-a", "ns1"),
        ctx("tenant-a", "ns2"),
        ctx("tenant-b", "ns1"),
    ];
    let mut ids = Vec::new();
    for owner in &owners {
        storage
            .save_definition(
                owner,
                &make_workflow_definition("wf", "Flow", "1.0", vec![]),
            )
            .await
            .unwrap();
        let id = storage
            .create_execution_with_node(owner, "wf", "1.0", json!({}), HashMap::new(), Some("dead"))
            .await
            .unwrap();
        storage
            .update_execution_status(owner, &id, ExecutionStatus::ExecutionStatusRunning)
            .await
            .unwrap();
        ids.push(id);
    }
    backdate_heartbeats(&storage).await;
    let recovery = RecoveryScope::from_system_context(&RequestContext::system_admin()).unwrap();
    let running = vec![ExecutionStatus::ExecutionStatusRunning];

    let only_a1 = storage
        .list_stale_executions(
            &recovery,
            Some(("tenant-a", "ns1")),
            300,
            running.clone(),
            CursorPageRequest::first(100),
        )
        .await
        .unwrap()
        .items;
    let found: Vec<_> = only_a1
        .iter()
        .map(|(_, e)| e.execution_id.as_str())
        .collect();
    assert_eq!(found, vec![ids[0].as_str()]);

    let nobody = storage
        .list_stale_executions(
            &recovery,
            Some(("tenant-c", "ns1")),
            300,
            running.clone(),
            CursorPageRequest::first(100),
        )
        .await
        .unwrap()
        .items;
    assert!(nobody.is_empty());

    // A filter with an empty part would match rows that belong to no tenant
    for filter in [("", "ns1"), ("tenant-a", ""), ("", "")] {
        let refused = storage
            .list_stale_executions(
                &recovery,
                Some(filter),
                300,
                running.clone(),
                CursorPageRequest::first(100),
            )
            .await;
        assert!(
            matches!(refused, Err(WorkflowError::PermissionDenied)),
            "{refused:?}"
        );
    }
}

#[tokio::test]
async fn test_a_failing_query_is_a_storage_error_not_a_missing_row() {
    let (storage, owner, exec) = storage_with_execution().await;
    let step = storage
        .create_step_execution(&owner, &exec, "s", json!({}))
        .await
        .unwrap();
    sqlite_pool(&storage).close().await;

    let definition = storage.get_definition(&owner, "wf", "1.0").await;
    assert!(
        matches!(definition, Err(WorkflowError::Storage(_))),
        "{definition:?}"
    );
    let execution = storage.get_execution(&owner, &exec).await;
    assert!(
        matches!(execution, Err(WorkflowError::Storage(_))),
        "{execution:?}"
    );
    let step_execution = storage.get_step_execution(&owner, &step).await;
    assert!(
        matches!(step_execution, Err(WorkflowError::Storage(_))),
        "{step_execution:?}"
    );
    let signal = storage.check_signal(&owner, &exec, "go").await;
    assert!(
        matches!(signal, Err(WorkflowError::Storage(_))),
        "{signal:?}"
    );
    let versions = storage
        .list_definition_versions(&owner, "wf", CursorPageRequest::first(10))
        .await;
    assert!(
        matches!(versions, Err(WorkflowError::Storage(_))),
        "{versions:?}"
    );
}

#[tokio::test]
async fn test_a_signal_is_not_taken_for_another_tenants_execution() {
    let (storage, owner, exec) = storage_with_execution().await;
    storage
        .send_signal(&owner, &exec, "go", json!({"n": 1}))
        .await
        .unwrap();

    let foreign = storage
        .take_oldest_signal(&exec, "tenant-b", "ns", "go")
        .await
        .unwrap();
    assert_eq!(foreign, None);
    let other_namespace = storage
        .take_oldest_signal(&exec, "tenant-a", "x", "go")
        .await
        .unwrap();
    assert_eq!(other_namespace, None);
    // Nothing was consumed by the foreign attempts
    let received = storage.check_signal(&owner, &exec, "go").await.unwrap();
    assert_eq!(received, Some(json!({"n": 1})));
}

#[tokio::test]
async fn test_step_history_keeps_the_order_of_steps_started_in_the_same_second() {
    let (storage, owner, exec) = storage_with_execution().await;
    let mut created = Vec::new();
    for index in 0..20 {
        let id = storage
            .create_step_execution(&owner, &exec, &format!("s{index}"), json!({}))
            .await
            .unwrap();
        created.push(id);
    }

    let history = storage
        .get_step_execution_history(&owner, &exec, CursorPageRequest::first(100))
        .await
        .unwrap()
        .items;
    let listed: Vec<_> = history
        .iter()
        .map(|s| s.step_execution_id.clone())
        .collect();
    assert_eq!(listed, created);
}

#[tokio::test]
async fn test_definition_id_and_version_must_not_be_empty() {
    let owner = ctx("tenant-a", "ns");
    let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();
    for (id, version) in [("", "1.0"), ("wf", ""), ("", "")] {
        let result = storage
            .save_definition(
                &owner,
                &make_workflow_definition(id, "Flow", version, vec![]),
            )
            .await;
        assert!(
            matches!(result, Err(WorkflowError::InvalidDefinition(_))),
            "{result:?}"
        );
    }
    let listed = storage
        .list_definitions(&owner, None, CursorPageRequest::first(10))
        .await
        .unwrap();
    assert!(listed.items.is_empty());
}

#[tokio::test]
async fn test_definition_versions_are_listed_for_one_definition_in_the_scope() {
    let owner = ctx("tenant-a", "ns");
    let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();
    for (id, version) in [("wf", "1.0"), ("wf", "2.0"), ("other", "9.0")] {
        let definition = make_workflow_definition(id, "Flow", version, vec![]);
        storage.save_definition(&owner, &definition).await.unwrap();
    }
    let foreign = ctx("tenant-b", "ns");
    let theirs = make_workflow_definition("wf", "Flow", "3.0", vec![]);
    storage.save_definition(&foreign, &theirs).await.unwrap();

    let versions = storage
        .list_definition_versions(&owner, "wf", CursorPageRequest::first(10))
        .await
        .unwrap()
        .items;
    assert_eq!(versions, vec!["1.0".to_string(), "2.0".to_string()]);
    let missing = storage
        .list_definition_versions(&owner, "missing", CursorPageRequest::first(10))
        .await
        .unwrap();
    assert!(missing.items.is_empty());
}

#[test]
fn test_postgres_time_positions_are_bounded_to_years_postgres_accepts() {
    for ok in [
        "2026-11-05 10:11:12.123456",
        "0001-01-01 00:00:00.000000",
        "9999-12-31 23:59:59.999999",
    ] {
        assert!(position_is_a_postgres_timestamp(ok), "{ok}");
    }
    for bad in [
        "",
        "0",
        "garbage",
        "0000-01-01 00:00:00.000000",
        "10000-01-01 00:00:00.000000",
        "262143-01-01 00:00:00.000000",
        "2026-02-30 00:00:00.000000",
        "2026-11-05T10:11:12",
    ] {
        assert!(!position_is_a_postgres_timestamp(bad), "{bad}");
    }
}

#[test]
fn test_the_database_file_is_read_from_sqlite_connection_strings_like_sqlx_does() {
    let path = SqlWorkflowStorage::database_path;
    assert_eq!(path("sqlite://workflow.db"), Some("workflow.db"));
    assert_eq!(path("sqlite:workflow.db"), Some("workflow.db"));
    assert_eq!(
        path("sqlite:///var/data/workflow.db"),
        Some("/var/data/workflow.db")
    );
    assert_eq!(
        path("sqlite:/var/data/workflow.db"),
        Some("/var/data/workflow.db")
    );
    assert_eq!(path("sqlite::memory:"), None);
    assert_eq!(path("sqlite://workflow.db?mode=rwc"), Some("workflow.db"));
}

#[test]
fn test_a_connect_option_in_the_connection_string_does_not_name_a_second_file() {
    let directory = plexspaces_test_utils::test_db::TestDb::new();
    let file = directory.dir().join("workflow.db");
    let connection = format!("sqlite://{}?mode=rwc", file.display());

    SqlWorkflowStorage::create_database_file(&connection).unwrap();

    assert!(file.exists());
    assert!(!directory.dir().join("workflow.db?mode=rwc").exists());
}

#[test]
fn test_a_file_database_is_created_with_its_directory() {
    let directory = plexspaces_test_utils::test_db::TestDb::new();
    let file = directory.dir().join("nested").join("workflow.db");
    let connection = format!("sqlite://{}", file.display());

    SqlWorkflowStorage::create_database_file(&connection).unwrap();

    assert!(file.exists());
}

#[test]
fn test_credentials_are_removed_from_connection_strings() {
    assert_eq!(
        redact_credentials("postgres://user:secret@db.example:5432/workflows"),
        "postgres://***@db.example:5432/workflows"
    );
    assert_eq!(
        redact_credentials("postgres://db.example/workflows"),
        "postgres://db.example/workflows"
    );
    // An '@' in a path is not user info
    assert_eq!(
        redact_credentials("sqlite:///tmp/a@b/workflow.db"),
        "sqlite:///tmp/a@b/workflow.db"
    );
    assert_eq!(redact_credentials("sqlite::memory:"), "sqlite::memory:");
}

#[tokio::test]
async fn test_release_ownership_makes_running_executions_of_the_node_claimable_at_once() {
    let storage = SqlWorkflowStorage::new_in_memory().await.unwrap();
    let owner = ctx("tenant-a", "ns");
    let foreign = ctx("tenant-b", "ns");
    for scope in [&owner, &foreign] {
        let def = make_workflow_definition("wf", "Workflow", "1.0", vec![]);
        storage.save_definition(scope, &def).await.unwrap();
    }
    async fn create(storage: &SqlWorkflowStorage, scope: &RequestContext, node: &str) -> String {
        storage
            .create_execution_with_node(scope, "wf", "1.0", json!({}), HashMap::new(), Some(node))
            .await
            .unwrap()
    }
    let running = || ExecutionStatus::ExecutionStatusRunning;
    let mine = create(&storage, &owner, "node-1").await;
    let other_node = create(&storage, &owner, "node-2").await;
    let pending = create(&storage, &owner, "node-1").await;
    let foreign_scope = create(&storage, &foreign, "node-1").await;
    for (scope, id) in [
        (&owner, &mine),
        (&owner, &other_node),
        (&foreign, &foreign_scope),
    ] {
        storage
            .update_execution_status(scope, id, running())
            .await
            .unwrap();
    }
    let version_before = storage
        .get_execution_row_with_tenant(&mine, "tenant-a", "ns")
        .await
        .unwrap()
        ._version;

    // Nothing is stale yet: every heartbeat is fresh
    let recovery = RecoveryScope::from_system_context(&RequestContext::system_admin()).unwrap();
    let statuses = vec![running(), ExecutionStatus::ExecutionStatusPending];
    assert!(storage
        .list_stale_executions(
            &recovery,
            None,
            300,
            statuses.clone(),
            CursorPageRequest::first(100)
        )
        .await
        .unwrap()
        .items
        .is_empty());

    assert_eq!(
        storage.release_ownership(&owner, "node-1").await.unwrap(),
        1
    );

    // Only the RUNNING execution of node-1 in the caller's scope was released: it is
    // stale for any threshold, has no owner and a newer version
    let stale = storage
        .list_stale_executions(
            &recovery,
            None,
            300,
            statuses,
            CursorPageRequest::first(100),
        )
        .await
        .unwrap()
        .items;
    assert_eq!(stale.len(), 1);
    assert_eq!(stale[0].1.execution_id, mine);
    let released = storage.get_execution(&owner, &mine).await.unwrap();
    assert_eq!(released.node_id, "");
    assert_eq!(released.status, running() as i32);
    let row = storage
        .get_execution_row_with_tenant(&mine, "tenant-a", "ns")
        .await
        .unwrap();
    assert_eq!(row._version, version_before + 1);
    for (scope, id, node) in [
        (&owner, &other_node, "node-2"),
        (&owner, &pending, "node-1"),
        (&foreign, &foreign_scope, "node-1"),
    ] {
        assert_eq!(
            storage.get_execution(scope, id).await.unwrap().node_id,
            node
        );
    }

    // The former owner no longer heartbeats it, another node takes it over immediately,
    // and releasing again finds nothing
    let lost = storage.update_heartbeat(&owner, &mine, "node-1").await;
    assert!(
        matches!(lost, Err(WorkflowError::ConcurrentUpdate(_))),
        "{lost:?}"
    );
    storage
        .claim_stale_execution(&owner, &mine, "node-3", 300, first_resume())
        .await
        .unwrap();
    assert_eq!(
        storage.get_execution(&owner, &mine).await.unwrap().node_id,
        "node-3"
    );
    assert_eq!(
        storage.release_ownership(&owner, "node-1").await.unwrap(),
        0
    );
    assert!(matches!(
        storage.release_ownership(&ctx("", "ns"), "node-1").await,
        Err(WorkflowError::PermissionDenied)
    ));
}
