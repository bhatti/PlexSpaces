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

//! Integration tests for the DynamoDB WorkflowStorage backend.
//!
//! Every test needs DynamoDB Local and is `#[ignore]`d without it:
//! `docker run -p 8000:8000 amazon/dynamodb-local`, then run with `--ignored`:
//! `cargo test -p plexspaces-workflow --features ddb-backend --test integration_tests ddb`.
//! Staleness is set up by writing timestamps with the raw client, never by waiting.

#[cfg(feature = "ddb-backend")]
mod ddb_tests {
    use super::super::paged::{
        all_definitions, all_executions, all_stale, all_versions, full_history,
    };
    use aws_sdk_dynamodb::types::AttributeValue;
    use plexspaces_actor::RequestContext;
    use plexspaces_common::RequestContextExt;
    use plexspaces_workflow::types::{ExecutionStatus, StepExecutionExt, StepStatus};
    use plexspaces_workflow::*;
    use serde_json::json;
    use std::collections::HashMap;

    /// The decision of the first takeover of an execution.
    fn first_resume() -> ClaimDecision<'static> {
        ClaimDecision::Resume {
            expected_attempts: 0,
            retry_delay_secs: 60,
        }
    }

    const TABLE_PREFIX: &str = "plexspaces-workflow-test";

    /// Helper to create DynamoDB storage for testing
    async fn create_ddb_storage() -> DynamoDBWorkflowStorage {
        plexspaces_test_utils::env::setup_aws_local_env();
        let endpoint = plexspaces_test_utils::service_guards::get_dynamodb_endpoint();

        DynamoDBWorkflowStorage::new(
            "us-east-1".to_string(),
            TABLE_PREFIX.to_string(),
            Some(endpoint),
        )
        .await
        .expect("Failed to create DynamoDB workflow storage")
    }

    /// A raw client for writing items the storage API would not produce.
    async fn raw_client() -> aws_sdk_dynamodb::Client {
        plexspaces_test_utils::env::setup_aws_local_env();
        let config = aws_config::defaults(aws_config::BehaviorVersion::latest())
            .region(aws_config::Region::new("us-east-1"))
            .endpoint_url(plexspaces_test_utils::service_guards::get_dynamodb_endpoint())
            .load()
            .await;
        aws_sdk_dynamodb::Client::new(&config)
    }

    fn execution_pk(ctx: &RequestContext, execution_id: &str) -> String {
        format!("{}#{}#{}", ctx.tenant_id(), ctx.namespace(), execution_id)
    }

    /// Sets the last heartbeat of an execution `seconds_ago` seconds into the past.
    async fn backdate_heartbeat(ctx: &RequestContext, execution_id: &str, seconds_ago: i64) {
        let backdated = chrono::Utc::now().timestamp() - seconds_ago;
        raw_client()
            .await
            .update_item()
            .table_name(format!("{TABLE_PREFIX}-executions"))
            .key("pk", AttributeValue::S(execution_pk(ctx, execution_id)))
            .key("sk", AttributeValue::S("EXEC".to_string()))
            .update_expression("SET last_heartbeat = :ts")
            .expression_attribute_values(":ts", AttributeValue::N(backdated.to_string()))
            .send()
            .await
            .expect("backdating the heartbeat");
    }

    /// Helper to create test RequestContext with unique tenant IDs for test isolation
    fn tenant1_ctx() -> RequestContext {
        use ulid::Ulid;
        let unique_id = Ulid::new().to_string();
        RequestContext::new_without_auth(format!("tenant1-{}", unique_id), "default".to_string())
    }

    fn tenant2_ctx() -> RequestContext {
        use ulid::Ulid;
        let unique_id = Ulid::new().to_string();
        RequestContext::new_without_auth(format!("tenant2-{}", unique_id), "default".to_string())
    }

    fn definition(id: &str, name: &str) -> WorkflowDefinition {
        WorkflowDefinition {
            id: id.to_string(),
            name: name.to_string(),
            version: "1.0".to_string(),
            steps: vec![],
            ..Default::default()
        }
    }

    /// Saves the standard test definition and creates an execution of it, optionally owned
    /// by a node.
    async fn seed_execution(
        storage: &DynamoDBWorkflowStorage,
        ctx: &RequestContext,
        node_id: Option<&str>,
    ) -> String {
        storage
            .save_definition(ctx, &definition("test-workflow", "Test Workflow"))
            .await
            .unwrap();
        storage
            .create_execution_with_node(
                ctx,
                "test-workflow",
                "1.0",
                json!({}),
                HashMap::new(),
                node_id,
            )
            .await
            .unwrap()
    }

    // =========================================================================
    // Workflow Definition Tests
    // =========================================================================

    #[tokio::test]
    #[ignore = "requires DynamoDB Local on the endpoint of get_dynamodb_endpoint()"]
    async fn test_ddb_save_and_get_definition() {
        let storage = create_ddb_storage().await;
        let ctx = tenant1_ctx();

        storage
            .save_definition(&ctx, &definition("test-workflow", "Test Workflow"))
            .await
            .unwrap();

        let retrieved = storage
            .get_definition(&ctx, "test-workflow", "1.0")
            .await
            .unwrap();
        assert_eq!(retrieved.id, "test-workflow");
        assert_eq!(retrieved.name, "Test Workflow");
        assert_eq!(retrieved.version, "1.0");
    }

    #[tokio::test]
    #[ignore = "requires DynamoDB Local on the endpoint of get_dynamodb_endpoint()"]
    async fn test_ddb_save_definition_overwrites() {
        let storage = create_ddb_storage().await;
        let ctx = tenant1_ctx();

        storage
            .save_definition(&ctx, &definition("test-workflow", "Test Workflow"))
            .await
            .unwrap();
        storage
            .save_definition(&ctx, &definition("test-workflow", "Updated Workflow"))
            .await
            .unwrap();

        let retrieved = storage
            .get_definition(&ctx, "test-workflow", "1.0")
            .await
            .unwrap();
        assert_eq!(retrieved.name, "Updated Workflow");
    }

    #[tokio::test]
    #[ignore = "requires DynamoDB Local on the endpoint of get_dynamodb_endpoint()"]
    async fn test_ddb_list_definitions() {
        let storage = create_ddb_storage().await;
        let ctx = tenant1_ctx();

        storage
            .save_definition(&ctx, &definition("workflow-1", "Workflow One"))
            .await
            .unwrap();
        storage
            .save_definition(&ctx, &definition("workflow-2", "Workflow Two"))
            .await
            .unwrap();

        let definitions = all_definitions(&storage, &ctx, None).await.unwrap();
        assert_eq!(definitions.len(), 2);
    }

    #[tokio::test]
    #[ignore = "requires DynamoDB Local on the endpoint of get_dynamodb_endpoint()"]
    async fn test_ddb_list_definitions_with_prefix() {
        let storage = create_ddb_storage().await;
        let ctx = tenant1_ctx();

        storage
            .save_definition(&ctx, &definition("credit-workflow", "Credit Workflow"))
            .await
            .unwrap();
        storage
            .save_definition(&ctx, &definition("payment-workflow", "Payment Workflow"))
            .await
            .unwrap();

        let definitions = all_definitions(&storage, &ctx, Some("Credit"))
            .await
            .unwrap();
        assert_eq!(definitions.len(), 1);
        assert_eq!(definitions[0].name, "Credit Workflow");
    }

    #[tokio::test]
    #[ignore = "requires DynamoDB Local on the endpoint of get_dynamodb_endpoint()"]
    async fn test_ddb_delete_definition() {
        let storage = create_ddb_storage().await;
        let ctx = tenant1_ctx();

        storage
            .save_definition(&ctx, &definition("test-workflow", "Test Workflow"))
            .await
            .unwrap();
        storage
            .delete_definition(&ctx, "test-workflow", "1.0")
            .await
            .unwrap();

        let result = storage.get_definition(&ctx, "test-workflow", "1.0").await;
        assert!(
            matches!(result, Err(WorkflowError::NotFound(_))),
            "{result:?}"
        );
    }

    // =========================================================================
    // Workflow Execution Tests
    // =========================================================================

    #[tokio::test]
    #[ignore = "requires DynamoDB Local on the endpoint of get_dynamodb_endpoint()"]
    async fn test_ddb_create_and_get_execution() {
        let storage = create_ddb_storage().await;
        let ctx = tenant1_ctx();
        storage
            .save_definition(&ctx, &definition("test-workflow", "Test Workflow"))
            .await
            .unwrap();

        let execution_id = storage
            .create_execution(
                &ctx,
                "test-workflow",
                "1.0",
                json!({"input": "test"}),
                HashMap::new(),
            )
            .await
            .unwrap();

        let execution = storage.get_execution(&ctx, &execution_id).await.unwrap();

        assert_eq!(execution.execution_id, execution_id);
        assert_eq!(execution.definition_id, "test-workflow");
        assert_eq!(
            execution.status,
            ExecutionStatus::ExecutionStatusPending as i32
        );
        assert_eq!(execution.input_value(), Some(json!({"input": "test"})));
    }

    #[tokio::test]
    #[ignore = "requires DynamoDB Local on the endpoint of get_dynamodb_endpoint()"]
    async fn test_ddb_update_execution_status_with_version() {
        let storage = create_ddb_storage().await;
        let ctx = tenant1_ctx();
        let execution_id = seed_execution(&storage, &ctx, None).await;

        // Update with correct version
        storage
            .update_execution_status_with_version(
                &ctx,
                &execution_id,
                ExecutionStatus::ExecutionStatusRunning,
                Some(1),
            )
            .await
            .unwrap();

        // Try to update with wrong version (should fail)
        let result = storage
            .update_execution_status_with_version(
                &ctx,
                &execution_id,
                ExecutionStatus::ExecutionStatusCompleted,
                Some(1),
            )
            .await;
        assert!(matches!(result, Err(WorkflowError::ConcurrentUpdate(_))));
    }

    #[tokio::test]
    #[ignore = "requires DynamoDB Local on the endpoint of get_dynamodb_endpoint()"]
    async fn test_ddb_update_status_of_a_missing_execution_is_not_found() {
        let storage = create_ddb_storage().await;
        let ctx = tenant1_ctx();

        // Without an expected version the only failing condition is the missing row; this
        // must be NotFound like the SQL backend, and must not create a phantom row
        let result = storage
            .update_execution_status(&ctx, "missing", ExecutionStatus::ExecutionStatusRunning)
            .await;
        assert!(
            matches!(result, Err(WorkflowError::NotFound(_))),
            "{result:?}"
        );
        let result = storage.get_execution(&ctx, "missing").await;
        assert!(
            matches!(result, Err(WorkflowError::NotFound(_))),
            "{result:?}"
        );
    }

    #[tokio::test]
    #[ignore = "requires DynamoDB Local on the endpoint of get_dynamodb_endpoint()"]
    async fn test_ddb_update_execution_output() {
        let storage = create_ddb_storage().await;
        let ctx = tenant1_ctx();
        let execution_id = seed_execution(&storage, &ctx, None).await;

        storage
            .update_execution_output(&ctx, &execution_id, json!({"result": "success"}))
            .await
            .unwrap();

        let execution = storage.get_execution(&ctx, &execution_id).await.unwrap();
        assert_eq!(execution.output_value(), Some(json!({"result": "success"})));
    }

    #[tokio::test]
    #[ignore = "requires DynamoDB Local on the endpoint of get_dynamodb_endpoint()"]
    async fn test_ddb_update_heartbeat() {
        let storage = create_ddb_storage().await;
        let ctx = tenant1_ctx();
        let execution_id = seed_execution(&storage, &ctx, Some("node-1")).await;

        // A silent hour ago, so the update is visible without waiting for the clock
        backdate_heartbeat(&ctx, &execution_id, 3600).await;
        let before = storage
            .get_execution(&ctx, &execution_id)
            .await
            .unwrap()
            .last_heartbeat
            .expect("heartbeat is set when an execution is created with a node")
            .seconds;

        storage
            .update_heartbeat(&ctx, &execution_id, "node-1")
            .await
            .unwrap();

        let after = storage
            .get_execution(&ctx, &execution_id)
            .await
            .unwrap()
            .last_heartbeat
            .expect("heartbeat stays set")
            .seconds;
        assert!(after >= before + 3000, "before: {before}, after: {after}");
    }

    #[tokio::test]
    #[ignore = "requires DynamoDB Local on the endpoint of get_dynamodb_endpoint()"]
    async fn test_ddb_heartbeat_by_another_node_is_a_conflict() {
        let storage = create_ddb_storage().await;
        let ctx = tenant1_ctx();
        let execution_id = seed_execution(&storage, &ctx, Some("node-1")).await;

        // Same behavior as the SQL backend: reported, and the owner is unchanged
        let other = storage
            .update_heartbeat(&ctx, &execution_id, "node-2")
            .await;
        assert!(
            matches!(other, Err(WorkflowError::ConcurrentUpdate(_))),
            "{other:?}"
        );
        let missing = storage.update_heartbeat(&ctx, "missing", "node-1").await;
        assert!(
            matches!(missing, Err(WorkflowError::NotFound(_))),
            "{missing:?}"
        );
        let execution = storage.get_execution(&ctx, &execution_id).await.unwrap();
        assert_eq!(execution.node_id, "node-1");
    }

    // =========================================================================
    // Step Execution Tests
    // =========================================================================

    #[tokio::test]
    #[ignore = "requires DynamoDB Local on the endpoint of get_dynamodb_endpoint()"]
    async fn test_ddb_create_and_get_step_execution() {
        let storage = create_ddb_storage().await;
        let ctx = tenant1_ctx();
        let execution_id = seed_execution(&storage, &ctx, None).await;

        let step_exec_id = storage
            .create_step_execution(&ctx, &execution_id, "step-1", json!({"input": "test"}))
            .await
            .unwrap();

        let step_exec = storage
            .get_step_execution(&ctx, &step_exec_id)
            .await
            .unwrap();
        assert_eq!(step_exec.step_execution_id, step_exec_id);
        assert_eq!(step_exec.execution_id, execution_id);
        assert_eq!(step_exec.step_id, "step-1");
        assert_eq!(step_exec.status, StepStatus::StepStatusRunning as i32);
        assert_eq!(step_exec.attempt, 1);
    }

    #[tokio::test]
    #[ignore = "requires DynamoDB Local on the endpoint of get_dynamodb_endpoint()"]
    async fn test_ddb_step_lookup_is_by_key_and_scoped() {
        let storage = create_ddb_storage().await;
        let owner = tenant1_ctx();
        let foreign = tenant2_ctx();
        let execution_id = seed_execution(&storage, &owner, None).await;
        let step_exec_id = storage
            .create_step_execution(&owner, &execution_id, "step-1", json!({}))
            .await
            .unwrap();

        // The foreign scope addresses a different key, so the step does not exist for it
        let result = storage.get_step_execution(&foreign, &step_exec_id).await;
        assert!(
            matches!(result, Err(WorkflowError::NotFound(_))),
            "{result:?}"
        );
        // Ids that do not name an execution address no item
        let unknown_ids = [
            "not-a-step-id",
            ":ulid-without-execution",
            "missing:01ARZ3NDEKTSV4RRFFQ69G5FAV",
        ];
        for unknown in unknown_ids {
            let result = storage.get_step_execution(&owner, unknown).await;
            assert!(
                matches!(result, Err(WorkflowError::NotFound(_))),
                "{unknown}: {result:?}"
            );
        }
    }

    #[tokio::test]
    #[ignore = "requires DynamoDB Local on the endpoint of get_dynamodb_endpoint()"]
    async fn test_ddb_complete_step_execution() {
        let storage = create_ddb_storage().await;
        let ctx = tenant1_ctx();
        let execution_id = seed_execution(&storage, &ctx, None).await;

        let step_exec_id = storage
            .create_step_execution(&ctx, &execution_id, "step-1", json!({}))
            .await
            .unwrap();

        storage
            .complete_step_execution(
                &ctx,
                &step_exec_id,
                StepStatus::StepStatusCompleted,
                Some(json!({"result": "success"})),
                None,
            )
            .await
            .unwrap();

        let step_exec = storage
            .get_step_execution(&ctx, &step_exec_id)
            .await
            .unwrap();
        assert_eq!(step_exec.status, StepStatus::StepStatusCompleted as i32);
        let output_val = step_exec.output_value();
        assert_eq!(output_val, Some(json!({"result": "success"})));
    }

    #[tokio::test]
    #[ignore = "requires DynamoDB Local on the endpoint of get_dynamodb_endpoint()"]
    async fn test_ddb_complete_missing_step_is_not_found_and_creates_nothing() {
        let storage = create_ddb_storage().await;
        let ctx = tenant1_ctx();
        let execution_id = seed_execution(&storage, &ctx, None).await;
        let missing = format!("{}:01ARZ3NDEKTSV4RRFFQ69G5FAV", execution_id);

        let result = storage
            .complete_step_execution(&ctx, &missing, StepStatus::StepStatusCompleted, None, None)
            .await;
        assert!(
            matches!(result, Err(WorkflowError::NotFound(_))),
            "{result:?}"
        );

        // update_item without a condition would have created a phantom step row
        let history = full_history(&storage, &ctx, &execution_id).await.unwrap();
        assert!(history.is_empty());
    }

    #[tokio::test]
    #[ignore = "requires DynamoDB Local on the endpoint of get_dynamodb_endpoint()"]
    async fn test_ddb_get_step_execution_history() {
        let storage = create_ddb_storage().await;
        let ctx = tenant1_ctx();
        let execution_id = seed_execution(&storage, &ctx, None).await;

        storage
            .create_step_execution(&ctx, &execution_id, "step-1", json!({}))
            .await
            .unwrap();

        storage
            .create_step_execution(&ctx, &execution_id, "step-2", json!({}))
            .await
            .unwrap();

        let history = full_history(&storage, &ctx, &execution_id).await.unwrap();
        assert_eq!(history.len(), 2);
    }

    // =========================================================================
    // Signal Tests
    // =========================================================================

    #[tokio::test]
    #[ignore = "requires DynamoDB Local on the endpoint of get_dynamodb_endpoint()"]
    async fn test_ddb_send_and_check_signal() {
        let storage = create_ddb_storage().await;
        let ctx = tenant1_ctx();
        let execution_id = seed_execution(&storage, &ctx, None).await;

        storage
            .send_signal(&ctx, &execution_id, "approval", json!({"approved": true}))
            .await
            .unwrap();

        let signal = storage
            .check_signal(&ctx, &execution_id, "approval")
            .await
            .unwrap();
        assert!(signal.is_some());
        assert_eq!(signal.unwrap(), json!({"approved": true}));

        // Signal should be consumed (deleted)
        let signal_again = storage
            .check_signal(&ctx, &execution_id, "approval")
            .await
            .unwrap();
        assert!(signal_again.is_none());
    }

    #[tokio::test]
    #[ignore = "requires DynamoDB Local on the endpoint of get_dynamodb_endpoint()"]
    async fn test_ddb_signals_sent_in_the_same_second_are_all_kept() {
        let storage = create_ddb_storage().await;
        let ctx = tenant1_ctx();
        let execution_id = seed_execution(&storage, &ctx, None).await;

        // Sent back to back, so they share a timestamp
        for id in 1..=3 {
            storage
                .send_signal(&ctx, &execution_id, "approval", json!({"id": id}))
                .await
                .unwrap();
        }

        let mut received = Vec::new();
        while let Some(signal) = storage
            .check_signal(&ctx, &execution_id, "approval")
            .await
            .unwrap()
        {
            received.push(signal["id"].as_i64().unwrap());
        }
        received.sort_unstable();
        assert_eq!(received, vec![1, 2, 3]);
    }

    #[tokio::test]
    #[ignore = "requires DynamoDB Local on the endpoint of get_dynamodb_endpoint()"]
    async fn test_ddb_signal_names_sharing_a_prefix_do_not_mix() {
        let storage = create_ddb_storage().await;
        let ctx = tenant1_ctx();
        let execution_id = seed_execution(&storage, &ctx, None).await;

        storage
            .send_signal(&ctx, &execution_id, "a#b", json!({"for": "a#b"}))
            .await
            .unwrap();

        // The name "a" must not consume the signal named "a#b"
        assert_eq!(
            storage
                .check_signal(&ctx, &execution_id, "a")
                .await
                .unwrap(),
            None
        );
        assert_eq!(
            storage
                .check_signal(&ctx, &execution_id, "a#b")
                .await
                .unwrap(),
            Some(json!({"for": "a#b"}))
        );
    }

    // =========================================================================
    // Query Tests
    // =========================================================================

    #[tokio::test]
    #[ignore = "requires DynamoDB Local on the endpoint of get_dynamodb_endpoint()"]
    async fn test_ddb_list_executions_by_status() {
        let storage = create_ddb_storage().await;
        let ctx = tenant1_ctx();
        let exec1 = seed_execution(&storage, &ctx, None).await;
        let exec2 = seed_execution(&storage, &ctx, None).await;

        storage
            .update_execution_status(&ctx, &exec1, ExecutionStatus::ExecutionStatusRunning)
            .await
            .unwrap();
        storage
            .update_execution_status(&ctx, &exec2, ExecutionStatus::ExecutionStatusCompleted)
            .await
            .unwrap();

        let running = all_executions(
            &storage,
            &ctx,
            vec![ExecutionStatus::ExecutionStatusRunning],
            None,
        )
        .await
        .unwrap();
        assert_eq!(running.len(), 1);
        assert_eq!(running[0].execution_id, exec1);

        let completed = all_executions(
            &storage,
            &ctx,
            vec![ExecutionStatus::ExecutionStatusCompleted],
            None,
        )
        .await
        .unwrap();
        assert_eq!(completed.len(), 1);
        assert_eq!(completed[0].execution_id, exec2);
    }

    #[tokio::test]
    #[ignore = "requires DynamoDB Local on the endpoint of get_dynamodb_endpoint()"]
    async fn test_ddb_list_skips_an_unreadable_execution() {
        let storage = create_ddb_storage().await;
        let ctx = tenant1_ctx();
        let good = seed_execution(&storage, &ctx, None).await;

        // An execution whose input a protobuf number cannot hold, as an older writer could
        // have stored it
        let bad = ulid::Ulid::new().to_string();
        let now = chrono::Utc::now().timestamp().to_string();
        // The index keys of the status index: the status partition and the immutable sort key
        let status_scope = format!("{}#{}#PENDING", ctx.tenant_id(), ctx.namespace());
        let created_key = format!("{now:0>20}#{bad}");
        raw_client()
            .await
            .put_item()
            .table_name(format!("{TABLE_PREFIX}-executions"))
            .item("pk", AttributeValue::S(execution_pk(&ctx, &bad)))
            .item("sk", AttributeValue::S("EXEC".to_string()))
            .item("execution_id", AttributeValue::S(bad.clone()))
            .item(
                "definition_id",
                AttributeValue::S("test-workflow".to_string()),
            )
            .item("definition_version", AttributeValue::S("1.0".to_string()))
            .item("status", AttributeValue::S("PENDING".to_string()))
            .item("status_scope", AttributeValue::S(status_scope))
            .item("created_key", AttributeValue::S(created_key))
            .item(
                "input_json",
                AttributeValue::S(format!("{{\"n\": {}}}", i64::MAX)),
            )
            .item("version", AttributeValue::N("1".to_string()))
            .item("tenant_id", AttributeValue::S(ctx.tenant_id().to_string()))
            .item("namespace", AttributeValue::S(ctx.namespace().to_string()))
            .item("created_at", AttributeValue::N(now.clone()))
            .item("updated_at", AttributeValue::N(now))
            .send()
            .await
            .expect("writing the unreadable execution");

        let pending = all_executions(
            &storage,
            &ctx,
            vec![ExecutionStatus::ExecutionStatusPending],
            None,
        )
        .await
        .unwrap();
        let ids: Vec<_> = pending.iter().map(|e| e.execution_id.as_str()).collect();
        assert_eq!(ids, vec![good.as_str()]);
        assert!(matches!(
            storage.get_execution(&ctx, &bad).await,
            Err(WorkflowError::Serialization(_))
        ));
    }

    #[tokio::test]
    #[ignore = "requires DynamoDB Local on the endpoint of get_dynamodb_endpoint()"]
    async fn test_ddb_inexact_integers_are_rejected_on_every_write() {
        let storage = create_ddb_storage().await;
        let ctx = tenant1_ctx();
        let execution_id = seed_execution(&storage, &ctx, None).await;
        let step_exec_id = storage
            .create_step_execution(&ctx, &execution_id, "step-1", json!({}))
            .await
            .unwrap();
        let bad = json!({"nested": [i64::MAX]});

        let created = storage
            .create_execution(&ctx, "test-workflow", "1.0", bad.clone(), HashMap::new())
            .await;
        assert!(
            matches!(created, Err(WorkflowError::Serialization(_))),
            "{created:?}"
        );
        let output = storage
            .update_execution_output(&ctx, &execution_id, bad.clone())
            .await;
        assert!(
            matches!(output, Err(WorkflowError::Serialization(_))),
            "{output:?}"
        );
        let step = storage
            .create_step_execution(&ctx, &execution_id, "step-2", bad.clone())
            .await;
        assert!(
            matches!(step, Err(WorkflowError::Serialization(_))),
            "{step:?}"
        );
        let signal = storage
            .send_signal(&ctx, &execution_id, "go", bad.clone())
            .await;
        assert!(
            matches!(signal, Err(WorkflowError::Serialization(_))),
            "{signal:?}"
        );
        let completed = storage
            .complete_step_execution(
                &ctx,
                &step_exec_id,
                StepStatus::StepStatusCompleted,
                Some(bad),
                None,
            )
            .await;
        assert!(
            matches!(completed, Err(WorkflowError::Serialization(_))),
            "{completed:?}"
        );

        // Reads still work: nothing unreadable was stored
        assert!(storage.get_execution(&ctx, &execution_id).await.is_ok());
        assert!(storage
            .get_step_execution(&ctx, &step_exec_id)
            .await
            .is_ok());
        assert_eq!(
            storage
                .check_signal(&ctx, &execution_id, "go")
                .await
                .unwrap(),
            None
        );
    }

    #[tokio::test]
    #[ignore = "requires DynamoDB Local on the endpoint of get_dynamodb_endpoint()"]
    async fn test_ddb_list_and_claim_stale_executions() {
        let storage = create_ddb_storage().await;
        let ctx = tenant1_ctx();
        let execution_id = seed_execution(&storage, &ctx, Some("node-1")).await;
        storage
            .update_execution_status(&ctx, &execution_id, ExecutionStatus::ExecutionStatusRunning)
            .await
            .unwrap();
        let running = vec![ExecutionStatus::ExecutionStatusRunning];
        let recovery = RecoveryScope::from_system_context(&RequestContext::system_admin()).unwrap();

        // Just heartbeated: not stale for a one hour threshold. The scan is cross-tenant,
        // so look only for this test's execution.
        let stale = all_stale(&storage, &recovery, None, 3600, running.clone())
            .await
            .unwrap();
        assert!(stale.iter().all(|(_, e)| e.execution_id != execution_id));
        let live = storage
            .claim_stale_execution(&ctx, &execution_id, "node-2", 3600, first_resume())
            .await;
        assert!(
            matches!(live, Err(WorkflowError::ConcurrentUpdate(_))),
            "{live:?}"
        );

        // Silent for two hours: stale, reported with its own tenant and namespace
        backdate_heartbeat(&ctx, &execution_id, 7200).await;
        let stale = all_stale(&storage, &recovery, None, 3600, running.clone())
            .await
            .unwrap();
        let (scope, _) = stale
            .iter()
            .find(|(_, e)| e.execution_id == execution_id)
            .expect("stale execution is listed");
        assert_eq!(scope.tenant_id(), ctx.tenant_id());
        assert_eq!(scope.namespace(), ctx.namespace());

        // Another tenant cannot claim it; the owner's scope can, once
        let foreign = tenant2_ctx();
        let denied = storage
            .claim_stale_execution(&foreign, &execution_id, "node-2", 3600, first_resume())
            .await;
        assert!(
            matches!(denied, Err(WorkflowError::NotFound(_))),
            "{denied:?}"
        );
        storage
            .claim_stale_execution(scope, &execution_id, "node-2", 3600, first_resume())
            .await
            .unwrap();
        assert_eq!(
            storage
                .get_execution(&ctx, &execution_id)
                .await
                .unwrap()
                .node_id,
            "node-2"
        );
        let lost = storage
            .claim_stale_execution(&ctx, &execution_id, "node-3", 3600, first_resume())
            .await;
        assert!(
            matches!(lost, Err(WorkflowError::ConcurrentUpdate(_))),
            "{lost:?}"
        );
    }

    #[tokio::test]
    #[ignore = "requires DynamoDB Local on the endpoint of get_dynamodb_endpoint()"]
    async fn test_ddb_stale_scan_nominates_in_flight_executions_of_every_tenant() {
        let storage = create_ddb_storage().await;
        let (first, second) = (tenant1_ctx(), tenant2_ctx());
        let running = seed_execution(&storage, &first, Some("node-1")).await;
        storage
            .update_execution_status(&first, &running, ExecutionStatus::ExecutionStatusRunning)
            .await
            .unwrap();
        let pending = seed_execution(&storage, &second, Some("node-1")).await;
        let completed = seed_execution(&storage, &second, Some("node-1")).await;
        storage
            .update_execution_status(
                &second,
                &completed,
                ExecutionStatus::ExecutionStatusCompleted,
            )
            .await
            .unwrap();
        for (ctx, id) in [
            (&first, &running),
            (&second, &pending),
            (&second, &completed),
        ] {
            backdate_heartbeat(ctx, id, 7200).await;
        }

        let recovery = RecoveryScope::from_system_context(&RequestContext::system_admin()).unwrap();
        let in_flight = vec![
            ExecutionStatus::ExecutionStatusRunning,
            ExecutionStatus::ExecutionStatusPending,
        ];
        let stale = all_stale(&storage, &recovery, None, 3600, in_flight)
            .await
            .unwrap();

        let ids: Vec<_> = stale.iter().map(|(_, e)| e.execution_id.as_str()).collect();
        assert!(ids.contains(&running.as_str()));
        assert!(ids.contains(&pending.as_str()));
        assert!(!ids.contains(&completed.as_str()), "{ids:?}");
        // Each hit carries the scope of its own tenant
        let scope_of = |id: &str| {
            stale
                .iter()
                .find(|(_, e)| e.execution_id == id)
                .map(|(s, _)| s.tenant_id().to_string())
        };
        assert_eq!(scope_of(&running), Some(first.tenant_id().to_string()));
        assert_eq!(scope_of(&pending), Some(second.tenant_id().to_string()));
    }

    #[tokio::test]
    #[ignore = "requires DynamoDB Local on the endpoint of get_dynamodb_endpoint()"]
    async fn test_ddb_definition_ids_and_versions_cannot_contain_the_key_delimiter() {
        let storage = create_ddb_storage().await;
        let ctx = tenant1_ctx();
        let invalid = |result: Result<_, WorkflowError>| {
            assert!(matches!(result, Err(WorkflowError::InvalidDefinition(_))));
        };

        let mut delimited_id = definition("a#b", "Delimited id");
        invalid(storage.save_definition(&ctx, &delimited_id).await);
        delimited_id.id = String::new();
        invalid(storage.save_definition(&ctx, &delimited_id).await);
        let mut delimited_version = definition("a", "Delimited version");
        delimited_version.version = "1#0".to_string();
        invalid(storage.save_definition(&ctx, &delimited_version).await);
        delimited_version.version = String::new();
        invalid(storage.save_definition(&ctx, &delimited_version).await);

        invalid(storage.get_definition(&ctx, "a#b", "1.0").await.map(|_| ()));
        invalid(storage.get_definition(&ctx, "a", "1#0").await.map(|_| ()));
        invalid(storage.get_definition(&ctx, "", "1.0").await.map(|_| ()));
        invalid(storage.get_definition(&ctx, "a", "").await.map(|_| ()));
        invalid(storage.delete_definition(&ctx, "a#b", "1.0").await);
        invalid(storage.delete_definition(&ctx, "", "1.0").await);
        invalid(storage.delete_definition(&ctx, "a", "1#0").await);
        invalid(
            storage
                .create_execution(&ctx, "a#b", "1.0", json!({}), HashMap::new())
                .await
                .map(|_| ()),
        );
    }

    #[tokio::test]
    #[ignore = "requires DynamoDB Local on the endpoint of get_dynamodb_endpoint()"]
    async fn test_ddb_delete_definition_without_a_version_deletes_every_version() {
        let storage = create_ddb_storage().await;
        let ctx = tenant1_ctx();
        for version in ["1.0", "2.0"] {
            let mut versioned = definition("wf", "Flow");
            versioned.version = version.to_string();
            storage.save_definition(&ctx, &versioned).await.unwrap();
        }
        storage
            .save_definition(&ctx, &definition("other", "Other"))
            .await
            .unwrap();

        storage.delete_definition(&ctx, "wf", "").await.unwrap();

        for version in ["1.0", "2.0"] {
            let result = storage.get_definition(&ctx, "wf", version).await;
            assert!(
                matches!(result, Err(WorkflowError::NotFound(_))),
                "{result:?}"
            );
        }
        storage.get_definition(&ctx, "other", "1.0").await.unwrap();
    }

    /// Saves definition `id` at each of `versions`.
    async fn save_versions(
        storage: &DynamoDBWorkflowStorage,
        ctx: &RequestContext,
        id: &str,
        versions: &[&str],
    ) {
        for version in versions {
            let mut versioned = definition(id, "Flow");
            versioned.version = (*version).to_string();
            storage.save_definition(ctx, &versioned).await.unwrap();
        }
    }

    // DynamoDB Local applies index writes at once; on AWS the lookup is eventually consistent,
    // which these tests cannot exercise.

    #[tokio::test]
    #[ignore = "requires DynamoDB Local on the endpoint of get_dynamodb_endpoint()"]
    async fn test_ddb_delete_definition_is_refused_while_an_execution_references_it() {
        let storage = create_ddb_storage().await;
        let ctx = tenant1_ctx();
        save_versions(&storage, &ctx, "wf", &["1.0", "2.0"]).await;
        storage
            .create_execution(&ctx, "wf", "1.0", json!({}), HashMap::new())
            .await
            .unwrap();

        let refused = storage.delete_definition(&ctx, "wf", "1.0").await;
        assert!(
            matches!(&refused, Err(WorkflowError::InvalidDefinition(m))
                if m.contains("wf:1.0") && m.contains("referenced by executions")),
            "{refused:?}"
        );
        storage.get_definition(&ctx, "wf", "1.0").await.unwrap();

        // The unreferenced version can go
        storage.delete_definition(&ctx, "wf", "2.0").await.unwrap();
        let gone = storage.get_definition(&ctx, "wf", "2.0").await;
        assert!(matches!(gone, Err(WorkflowError::NotFound(_))), "{gone:?}");
    }

    #[tokio::test]
    #[ignore = "requires DynamoDB Local on the endpoint of get_dynamodb_endpoint()"]
    async fn test_ddb_delete_all_versions_is_refused_if_any_version_is_referenced() {
        let storage = create_ddb_storage().await;
        let ctx = tenant1_ctx();
        save_versions(&storage, &ctx, "wf", &["1.0", "2.0"]).await;
        storage
            .create_execution(&ctx, "wf", "2.0", json!({}), HashMap::new())
            .await
            .unwrap();

        let refused = storage.delete_definition(&ctx, "wf", "").await;
        assert!(
            matches!(&refused, Err(WorkflowError::InvalidDefinition(m)) if m.contains("wf:2.0")),
            "{refused:?}"
        );
        // A refused call deletes nothing, not even the unreferenced version
        for version in ["1.0", "2.0"] {
            storage.get_definition(&ctx, "wf", version).await.unwrap();
        }
    }

    #[tokio::test]
    #[ignore = "requires DynamoDB Local on the endpoint of get_dynamodb_endpoint()"]
    async fn test_ddb_delete_definition_is_allowed_without_executions() {
        let storage = create_ddb_storage().await;
        let ctx = tenant1_ctx();
        save_versions(&storage, &ctx, "wf", &["1.0", "2.0"]).await;
        save_versions(&storage, &ctx, "other", &["1.0"]).await;
        // An execution of another definition does not block
        storage
            .create_execution(&ctx, "other", "1.0", json!({}), HashMap::new())
            .await
            .unwrap();

        storage.delete_definition(&ctx, "wf", "").await.unwrap();
        for version in ["1.0", "2.0"] {
            let result = storage.get_definition(&ctx, "wf", version).await;
            assert!(
                matches!(result, Err(WorkflowError::NotFound(_))),
                "{result:?}"
            );
        }
    }

    #[tokio::test]
    #[ignore = "requires DynamoDB Local on the endpoint of get_dynamodb_endpoint()"]
    async fn test_ddb_another_tenants_executions_do_not_block_delete_definition() {
        let storage = create_ddb_storage().await;
        let (owner, other) = (tenant1_ctx(), tenant2_ctx());
        // Both scopes hold the same definition id and version
        for ctx in [&owner, &other] {
            save_versions(&storage, ctx, "wf", &["1.0"]).await;
        }
        storage
            .create_execution(&other, "wf", "1.0", json!({}), HashMap::new())
            .await
            .unwrap();

        storage
            .delete_definition(&owner, "wf", "1.0")
            .await
            .unwrap();

        // The other tenant's definition is untouched and still protected
        storage.get_definition(&other, "wf", "1.0").await.unwrap();
        let refused = storage.delete_definition(&other, "wf", "1.0").await;
        assert!(
            matches!(&refused, Err(WorkflowError::InvalidDefinition(_))),
            "{refused:?}"
        );
    }

    #[tokio::test]
    #[ignore = "requires DynamoDB Local on the endpoint of get_dynamodb_endpoint()"]
    async fn test_ddb_execution_needs_a_definition_in_the_callers_scope() {
        let storage = create_ddb_storage().await;
        let (owner, foreign) = (tenant1_ctx(), tenant2_ctx());
        storage
            .save_definition(&owner, &definition("wf", "Flow"))
            .await
            .unwrap();

        // Same behavior as the SQL backend: a missing or foreign definition is NotFound and
        // no execution is stored
        for (ctx, id, version) in [
            (&owner, "missing", "1.0"),
            (&owner, "wf", "9.9"),
            (&foreign, "wf", "1.0"),
        ] {
            let result = storage
                .create_execution(ctx, id, version, json!({}), HashMap::new())
                .await;
            assert!(
                matches!(result, Err(WorkflowError::NotFound(_))),
                "{result:?}"
            );
        }
        let pending = all_executions(
            &storage,
            &owner,
            vec![ExecutionStatus::ExecutionStatusPending],
            None,
        )
        .await
        .unwrap();
        assert!(pending.is_empty());
        storage
            .create_execution(&owner, "wf", "1.0", json!({}), HashMap::new())
            .await
            .unwrap();
    }

    #[tokio::test]
    #[ignore = "requires DynamoDB Local on the endpoint of get_dynamodb_endpoint()"]
    async fn test_ddb_concurrent_consumers_receive_distinct_signals() {
        let storage = create_ddb_storage().await;
        let ctx = tenant1_ctx();
        let execution_id = seed_execution(&storage, &ctx, None).await;
        for id in 1..=2 {
            storage
                .send_signal(&ctx, &execution_id, "approval", json!({"id": id}))
                .await
                .unwrap();
        }

        let barrier = tokio::sync::Barrier::new(2);
        let consume = || async {
            barrier.wait().await;
            storage
                .check_signal(&ctx, &execution_id, "approval")
                .await
                .unwrap()
        };
        let (a, b) = tokio::join!(consume(), consume());

        let mut received = vec![a.unwrap()["id"].as_i64(), b.unwrap()["id"].as_i64()];
        received.sort_unstable();
        assert_eq!(received, vec![Some(1), Some(2)]);
        assert_eq!(
            storage
                .check_signal(&ctx, &execution_id, "approval")
                .await
                .unwrap(),
            None
        );
    }

    #[tokio::test]
    #[ignore = "requires DynamoDB Local on the endpoint of get_dynamodb_endpoint()"]
    async fn test_ddb_a_signal_with_an_unparsable_payload_is_consumed_and_skipped() {
        let storage = create_ddb_storage().await;
        let ctx = tenant1_ctx();
        let execution_id = seed_execution(&storage, &ctx, None).await;
        let now = chrono::Utc::now().timestamp();
        // Sorts before any signal sent through the API (same name, earlier second)
        raw_client()
            .await
            .put_item()
            .table_name(format!("{TABLE_PREFIX}-signals"))
            .item("pk", AttributeValue::S(execution_pk(&ctx, &execution_id)))
            .item(
                "sk",
                AttributeValue::S(format!("SIGNAL#approval#{}#bad", now - 10)),
            )
            .item("signal_id", AttributeValue::S("bad".to_string()))
            .item("execution_id", AttributeValue::S(execution_id.clone()))
            .item("signal_name", AttributeValue::S("approval".to_string()))
            .item("payload", AttributeValue::S("{oops".to_string()))
            .item("received_at", AttributeValue::N((now - 10).to_string()))
            .send()
            .await
            .expect("writing the unparsable signal");
        storage
            .send_signal(&ctx, &execution_id, "approval", json!({"ok": true}))
            .await
            .unwrap();

        let received = storage
            .check_signal(&ctx, &execution_id, "approval")
            .await
            .unwrap();
        assert_eq!(received, Some(json!({"ok": true})));
        // The unparsable signal was removed with it
        assert_eq!(
            storage
                .check_signal(&ctx, &execution_id, "approval")
                .await
                .unwrap(),
            None
        );
    }

    // =========================================================================
    // Recovery index, labels, versions, table checks
    // =========================================================================

    /// The `recovery_shard` attribute of an execution item, read from the table.
    async fn recovery_shard_of(ctx: &RequestContext, execution_id: &str) -> Option<String> {
        raw_client()
            .await
            .get_item()
            .table_name(format!("{TABLE_PREFIX}-executions"))
            .consistent_read(true)
            .key("pk", AttributeValue::S(execution_pk(ctx, execution_id)))
            .key("sk", AttributeValue::S("EXEC".to_string()))
            .send()
            .await
            .expect("reading the execution item")
            .item()
            .and_then(|item| item.get("recovery_shard"))
            .and_then(|shard| shard.as_s().ok())
            .cloned()
    }

    #[tokio::test]
    #[ignore = "requires DynamoDB Local on the endpoint of get_dynamodb_endpoint()"]
    async fn test_ddb_status_changes_move_an_execution_in_and_out_of_the_recovery_index() {
        let storage = create_ddb_storage().await;
        let ctx = tenant1_ctx();
        let execution_id = seed_execution(&storage, &ctx, None).await;

        // Created PENDING: indexed in a PENDING shard
        let pending = recovery_shard_of(&ctx, &execution_id)
            .await
            .expect("indexed when pending");
        assert!(pending.starts_with("PENDING#"), "{pending}");

        storage
            .update_execution_status(&ctx, &execution_id, ExecutionStatus::ExecutionStatusRunning)
            .await
            .unwrap();
        let execution = storage.get_execution(&ctx, &execution_id).await.unwrap();
        assert_eq!(
            execution.status,
            ExecutionStatus::ExecutionStatusRunning as i32
        );
        let running = recovery_shard_of(&ctx, &execution_id)
            .await
            .expect("indexed when running");
        assert!(running.starts_with("RUNNING#"), "{running}");
        // The shard number of an execution never changes
        assert_eq!(
            pending.split_once('#').unwrap().1,
            running.split_once('#').unwrap().1
        );

        // Every way an execution ends takes it out of the index
        for ending in [
            ExecutionStatus::ExecutionStatusCompleted,
            ExecutionStatus::ExecutionStatusFailed,
            ExecutionStatus::ExecutionStatusCancelled,
            ExecutionStatus::ExecutionStatusTimedOut,
        ] {
            let id = seed_execution(&storage, &ctx, None).await;
            storage
                .update_execution_status(&ctx, &id, ExecutionStatus::ExecutionStatusRunning)
                .await
                .unwrap();
            storage
                .update_execution_status(&ctx, &id, ending)
                .await
                .unwrap();
            assert_eq!(recovery_shard_of(&ctx, &id).await, None);
        }
    }

    #[tokio::test]
    #[ignore = "requires DynamoDB Local on the endpoint of get_dynamodb_endpoint()"]
    async fn test_ddb_stale_scan_can_be_limited_to_one_scope() {
        let storage = create_ddb_storage().await;
        let (first, second) = (tenant1_ctx(), tenant2_ctx());
        let in_first = seed_execution(&storage, &first, Some("node-1")).await;
        let in_second = seed_execution(&storage, &second, Some("node-1")).await;
        for (ctx, id) in [(&first, &in_first), (&second, &in_second)] {
            backdate_heartbeat(ctx, id, 7200).await;
        }
        let recovery = RecoveryScope::from_system_context(&RequestContext::system_admin()).unwrap();
        let pending = vec![ExecutionStatus::ExecutionStatusPending];

        let only_first = all_stale(
            &storage,
            &recovery,
            Some((first.tenant_id(), first.namespace())),
            3600,
            pending.clone(),
        )
        .await
        .unwrap();

        let ids: Vec<_> = only_first
            .iter()
            .map(|(_, e)| e.execution_id.as_str())
            .collect();
        assert_eq!(ids, vec![in_first.as_str()]);
        let refused = all_stale(&storage, &recovery, Some(("", "default")), 3600, pending).await;
        assert!(
            matches!(refused, Err(WorkflowError::PermissionDenied)),
            "{refused:?}"
        );
    }

    #[tokio::test]
    #[ignore = "requires DynamoDB Local on the endpoint of get_dynamodb_endpoint()"]
    async fn test_ddb_execution_labels_are_stored_and_returned() {
        let storage = create_ddb_storage().await;
        let ctx = tenant1_ctx();
        storage
            .save_definition(&ctx, &definition("test-workflow", "Test Workflow"))
            .await
            .unwrap();
        let labels = HashMap::from([
            ("team".to_string(), "genomics".to_string()),
            ("priority".to_string(), "high".to_string()),
        ]);

        let labelled = storage
            .create_execution(&ctx, "test-workflow", "1.0", json!({}), labels.clone())
            .await
            .unwrap();
        let unlabelled = seed_execution(&storage, &ctx, None).await;

        let execution = storage.get_execution(&ctx, &labelled).await.unwrap();
        assert_eq!(execution.labels, labels);
        let execution = storage.get_execution(&ctx, &unlabelled).await.unwrap();
        assert!(execution.labels.is_empty());
    }

    #[tokio::test]
    #[ignore = "requires DynamoDB Local on the endpoint of get_dynamodb_endpoint()"]
    async fn test_ddb_definition_versions_are_listed_right_after_they_are_saved() {
        let storage = create_ddb_storage().await;
        let (owner, foreign) = (tenant1_ctx(), tenant2_ctx());
        for version in ["1.0", "2.0"] {
            let mut versioned = definition("wf", "Flow");
            versioned.version = version.to_string();
            storage.save_definition(&owner, &versioned).await.unwrap();
        }
        let mut theirs = definition("wf", "Flow");
        theirs.version = "3.0".to_string();
        storage.save_definition(&foreign, &theirs).await.unwrap();

        // A strongly consistent read of the definition's partition, not the scope index
        let mut versions = all_versions(&storage, &owner, "wf").await.unwrap();
        versions.sort();
        assert_eq!(versions, vec!["1.0".to_string(), "2.0".to_string()]);
        assert!(all_versions(&storage, &owner, "missing")
            .await
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    #[ignore = "requires DynamoDB Local on the endpoint of get_dynamodb_endpoint()"]
    async fn test_ddb_storage_refuses_a_table_without_the_expected_index() {
        let client = raw_client().await;
        let prefix = format!("plexspaces-workflow-missing-index-{}", ulid::Ulid::new());
        let table = format!("{prefix}-definitions");
        // The definitions table of an earlier build: keys only, no scope index
        let key = |name: &str, key_type| {
            aws_sdk_dynamodb::types::KeySchemaElement::builder()
                .attribute_name(name)
                .key_type(key_type)
                .build()
                .unwrap()
        };
        let attribute = |name: &str| {
            aws_sdk_dynamodb::types::AttributeDefinition::builder()
                .attribute_name(name)
                .attribute_type(aws_sdk_dynamodb::types::ScalarAttributeType::S)
                .build()
                .unwrap()
        };
        client
            .create_table()
            .table_name(&table)
            .billing_mode(aws_sdk_dynamodb::types::BillingMode::PayPerRequest)
            .key_schema(key("pk", aws_sdk_dynamodb::types::KeyType::Hash))
            .key_schema(key("sk", aws_sdk_dynamodb::types::KeyType::Range))
            .attribute_definitions(attribute("pk"))
            .attribute_definitions(attribute("sk"))
            .send()
            .await
            .expect("creating the table of an earlier build");

        plexspaces_test_utils::env::setup_aws_local_env();
        let result = DynamoDBWorkflowStorage::new(
            "us-east-1".to_string(),
            prefix,
            Some(plexspaces_test_utils::service_guards::get_dynamodb_endpoint()),
        )
        .await;
        client
            .delete_table()
            .table_name(&table)
            .send()
            .await
            .expect("deleting the table");

        match result {
            Err(WorkflowError::Storage(message)) => {
                assert!(message.contains("scope_index"), "{message}")
            }
            other => panic!(
                "expected a Storage error naming the index, got {:?}",
                other.map(|_| ())
            ),
        }
    }

    // =========================================================================
    // Tenant Isolation Tests (CRITICAL FOR SECURITY)
    // =========================================================================

    #[tokio::test]
    #[ignore = "requires DynamoDB Local on the endpoint of get_dynamodb_endpoint()"]
    async fn test_ddb_tenant_isolation_definitions() {
        let storage = create_ddb_storage().await;
        let ctx1 = tenant1_ctx();
        let ctx2 = tenant2_ctx();

        storage
            .save_definition(&ctx1, &definition("workflow-1", "Workflow 1"))
            .await
            .unwrap();
        // Same ID
        storage
            .save_definition(&ctx2, &definition("workflow-1", "Workflow 1"))
            .await
            .unwrap();

        // Each tenant should see their own definition
        let def1_retrieved = storage
            .get_definition(&ctx1, "workflow-1", "1.0")
            .await
            .unwrap();
        let def2_retrieved = storage
            .get_definition(&ctx2, "workflow-1", "1.0")
            .await
            .unwrap();

        assert_eq!(def1_retrieved.id, "workflow-1");
        assert_eq!(def2_retrieved.id, "workflow-1");

        // Tenant1 should not see tenant2's definitions
        let all_defs = all_definitions(&storage, &ctx1, None).await.unwrap();
        assert_eq!(all_defs.len(), 1);
    }

    #[tokio::test]
    #[ignore = "requires DynamoDB Local on the endpoint of get_dynamodb_endpoint()"]
    async fn test_ddb_tenant_isolation_executions() {
        let storage = create_ddb_storage().await;
        let ctx1 = tenant1_ctx();
        let ctx2 = tenant2_ctx();
        let exec1 = seed_execution(&storage, &ctx1, None).await;
        let exec2 = seed_execution(&storage, &ctx2, None).await;

        // Each tenant should only see their own executions
        let running1 = all_executions(
            &storage,
            &ctx1,
            vec![ExecutionStatus::ExecutionStatusPending],
            None,
        )
        .await
        .unwrap();
        assert_eq!(running1.len(), 1);
        assert_eq!(running1[0].execution_id, exec1);

        let running2 = all_executions(
            &storage,
            &ctx2,
            vec![ExecutionStatus::ExecutionStatusPending],
            None,
        )
        .await
        .unwrap();
        assert_eq!(running2.len(), 1);
        assert_eq!(running2[0].execution_id, exec2);

        // Tenant1 should not be able to access tenant2's execution
        let result = storage.get_execution(&ctx1, &exec2).await;
        assert!(matches!(result, Err(WorkflowError::NotFound(_))));
    }

    #[tokio::test]
    #[ignore = "requires DynamoDB Local on the endpoint of get_dynamodb_endpoint()"]
    async fn test_ddb_scopes_that_could_collide_in_keys_are_refused() {
        let storage = create_ddb_storage().await;
        let def = definition("workflow-1", "Workflow 1");

        // With '#' in either part, `a`/`b#c` and `a#b`/`c` would share the key prefix `a#b#c#`
        let ambiguous = [
            RequestContext::new_without_auth("a".to_string(), "b#c".to_string()),
            RequestContext::new_without_auth("a#b".to_string(), "c".to_string()),
        ];
        // An empty part would widen or blur the key
        let incomplete = [
            RequestContext::new_without_auth(String::new(), "ns".to_string()),
            RequestContext::new_without_auth("tenant".to_string(), String::new()),
            RequestContext::system_admin(),
        ];
        for scope in ambiguous.iter().chain(incomplete.iter()) {
            let saved = storage.save_definition(scope, &def).await;
            assert!(
                matches!(saved, Err(WorkflowError::PermissionDenied)),
                "{saved:?}"
            );
            let listed = all_definitions(&storage, scope, None).await;
            assert!(
                matches!(listed, Err(WorkflowError::PermissionDenied)),
                "{listed:?}"
            );
            let by_status = all_executions(
                &storage,
                scope,
                vec![ExecutionStatus::ExecutionStatusPending],
                None,
            )
            .await;
            assert!(
                matches!(by_status, Err(WorkflowError::PermissionDenied)),
                "{by_status:?}"
            );
            let execution = storage.get_execution(scope, "any").await;
            assert!(
                matches!(execution, Err(WorkflowError::PermissionDenied)),
                "{execution:?}"
            );
        }
    }

    #[tokio::test]
    #[ignore = "requires DynamoDB Local on the endpoint of get_dynamodb_endpoint()"]
    async fn test_ddb_foreign_context_cannot_cancel_signal_or_read_history() {
        let storage = create_ddb_storage().await;
        let owner = tenant1_ctx();
        let foreign = tenant2_ctx();

        let exec_id = seed_execution(&storage, &owner, None).await;
        storage
            .create_step_execution(&owner, &exec_id, "step-1", json!({}))
            .await
            .unwrap();

        let result = storage
            .update_execution_status(
                &foreign,
                &exec_id,
                ExecutionStatus::ExecutionStatusCancelled,
            )
            .await;
        assert!(matches!(result, Err(WorkflowError::NotFound(_))));
        let result = storage
            .update_execution_status_with_version(
                &foreign,
                &exec_id,
                ExecutionStatus::ExecutionStatusCancelled,
                Some(1),
            )
            .await;
        assert!(matches!(result, Err(WorkflowError::NotFound(_))));
        let result = storage
            .send_signal(&foreign, &exec_id, "approval", json!({}))
            .await;
        assert!(matches!(result, Err(WorkflowError::NotFound(_))));
        let result = full_history(&storage, &foreign, &exec_id).await;
        assert!(matches!(result, Err(WorkflowError::NotFound(_))));

        let result = storage.check_signal(&foreign, &exec_id, "approval").await;
        assert!(matches!(result, Err(WorkflowError::NotFound(_))));
        let result = storage
            .claim_stale_execution(&foreign, &exec_id, "node-2", 3600, first_resume())
            .await;
        assert!(matches!(result, Err(WorkflowError::NotFound(_))));
        let result = storage.update_heartbeat(&foreign, &exec_id, "node-1").await;
        assert!(matches!(result, Err(WorkflowError::NotFound(_))));
        let result = storage
            .update_execution_output(&foreign, &exec_id, json!({"leak": true}))
            .await;
        assert!(matches!(result, Err(WorkflowError::NotFound(_))));
        let result = storage
            .create_step_execution(&foreign, &exec_id, "step-2", json!({}))
            .await;
        assert!(matches!(result, Err(WorkflowError::NotFound(_))));
        let result = RecoveryScope::from_system_context(&foreign);
        assert!(matches!(result, Err(WorkflowError::PermissionDenied)));
        let step_exec_id = full_history(&storage, &owner, &exec_id).await.unwrap()[0]
            .step_execution_id
            .clone();
        let result = storage.get_step_execution(&foreign, &step_exec_id).await;
        assert!(matches!(result, Err(WorkflowError::NotFound(_))));
        let result = storage
            .complete_step_execution(
                &foreign,
                &step_exec_id,
                StepStatus::StepStatusCompleted,
                None,
                None,
            )
            .await;
        assert!(matches!(result, Err(WorkflowError::NotFound(_))));

        // The rejected calls left no trace under either tenant
        assert!(matches!(
            storage.get_execution(&foreign, &exec_id).await,
            Err(WorkflowError::NotFound(m)) if m == format!("Execution {exec_id} not found")
        ));
        let execution = storage.get_execution(&owner, &exec_id).await.unwrap();
        assert_eq!(
            execution.status,
            ExecutionStatus::ExecutionStatusPending as i32
        );

        storage
            .send_signal(&owner, &exec_id, "approval", json!({"ok": true}))
            .await
            .unwrap();
        assert_eq!(
            full_history(&storage, &owner, &exec_id)
                .await
                .unwrap()
                .len(),
            1
        );
    }

    #[tokio::test]
    #[ignore = "requires DynamoDB Local on the endpoint of get_dynamodb_endpoint()"]
    async fn test_ddb_release_ownership_makes_running_executions_of_the_node_claimable_at_once() {
        let storage = create_ddb_storage().await;
        let owner = tenant1_ctx();
        let foreign = tenant2_ctx();
        let running = || ExecutionStatus::ExecutionStatusRunning;

        let mine = seed_execution(&storage, &owner, Some("node-1")).await;
        let other_node = seed_execution(&storage, &owner, Some("node-2")).await;
        let pending = seed_execution(&storage, &owner, Some("node-1")).await;
        let foreign_scope = seed_execution(&storage, &foreign, Some("node-1")).await;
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

        assert_eq!(
            storage.release_ownership(&owner, "node-1").await.unwrap(),
            1
        );

        // The released execution has no owner and counts as stale for any threshold
        let released = storage.get_execution(&owner, &mine).await.unwrap();
        assert_eq!(released.node_id, "");
        assert_eq!(released.status, running() as i32);
        let recovery = RecoveryScope::from_system_context(&RequestContext::system_admin()).unwrap();
        let stale = all_stale(
            &storage,
            &recovery,
            Some((owner.tenant_id(), owner.namespace())),
            300,
            vec![running()],
        )
        .await
        .unwrap();
        assert_eq!(stale.len(), 1);
        assert_eq!(stale[0].1.execution_id, mine);

        // Pending, other-owner and other-scope executions were left alone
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

        // The former owner loses it, another node takes it over at once, releasing again is a no-op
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
    }
}
