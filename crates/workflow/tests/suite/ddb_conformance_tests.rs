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

//! The `WorkflowStorage` conformance scenarios on DynamoDB.
//!
//! Every test is `#[ignore]`d: it needs DynamoDB Local on the endpoint of
//! `plexspaces_test_utils::service_guards::get_dynamodb_endpoint()` (`make test-aws-local`). Run them with
//!
//! ```text
//! cargo test -p plexspaces-workflow --features ddb-backend --test integration_tests \
//!     ddb_conformance -- --include-ignored
//! ```
//!
//! The scenarios share the tables of one prefix and run in parallel; each uses a tenant of its
//! own. These tests have not been run in the session that wrote them (no DynamoDB Local was
//! available); the SQLite run of the same scenarios (`sqlite_conformance_tests.rs`) is the one
//! that has.

use super::storage_scenarios as scenarios;
use super::storage_scenarios::{epoch_now, storage_scenarios, Harness, StorageControl};
use async_trait::async_trait;
use aws_sdk_dynamodb::types::AttributeValue;
use plexspaces_actor::{RequestContext, RequestContextExt};
use plexspaces_test_utils::wait::HANG_GUARD;
use plexspaces_workflow::DynamoDBWorkflowStorage;
use std::sync::Arc;

const TABLE_PREFIX: &str = "plexspaces-workflow-conformance";

/// Rewrites stored heartbeats with a raw DynamoDB client.
struct DynamoControl {
    client: aws_sdk_dynamodb::Client,
}

impl DynamoControl {
    fn key(ctx: &RequestContext, execution_id: &str) -> AttributeValue {
        AttributeValue::S(format!(
            "{}#{}#{}",
            ctx.tenant_id(),
            ctx.namespace(),
            execution_id
        ))
    }
}

#[async_trait]
impl StorageControl for DynamoControl {
    async fn backdate_heartbeat(&self, ctx: &RequestContext, execution_id: &str, seconds_ago: i64) {
        self.client
            .update_item()
            .table_name(format!("{TABLE_PREFIX}-executions"))
            .key("pk", Self::key(ctx, execution_id))
            .key("sk", AttributeValue::S("EXEC".to_string()))
            .update_expression("SET last_heartbeat = :at")
            .expression_attribute_values(
                ":at",
                AttributeValue::N((epoch_now() - seconds_ago).to_string()),
            )
            .send()
            .await
            .expect("backdating the heartbeat");
    }

    async fn set_heartbeat(&self, ctx: &RequestContext, execution_id: &str, epoch_seconds: i64) {
        self.client
            .update_item()
            .table_name(format!("{TABLE_PREFIX}-executions"))
            .key("pk", Self::key(ctx, execution_id))
            .key("sk", AttributeValue::S("EXEC".to_string()))
            .update_expression("SET last_heartbeat = :at")
            .expression_attribute_values(":at", AttributeValue::N(epoch_seconds.to_string()))
            .send()
            .await
            .expect("setting the heartbeat");
    }

    async fn backdate_without_heartbeat(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        seconds_ago: i64,
    ) {
        self.client
            .update_item()
            .table_name(format!("{TABLE_PREFIX}-executions"))
            .key("pk", Self::key(ctx, execution_id))
            .key("sk", AttributeValue::S("EXEC".to_string()))
            .update_expression("SET updated_at = :at REMOVE last_heartbeat")
            .expression_attribute_values(
                ":at",
                AttributeValue::N((epoch_now() - seconds_ago).to_string()),
            )
            .send()
            .await
            .expect("removing the heartbeat");
    }

    async fn age_row(&self, ctx: &RequestContext, execution_id: &str, seconds: i64) {
        let update = |expression: &str| {
            self.client
                .update_item()
                .table_name(format!("{TABLE_PREFIX}-executions"))
                .key("pk", Self::key(ctx, execution_id))
                .key("sk", AttributeValue::S("EXEC".to_string()))
                .update_expression(expression.to_string())
                .expression_attribute_values(":seconds", AttributeValue::N(seconds.to_string()))
        };
        update("SET last_heartbeat = last_heartbeat - :seconds")
            .condition_expression("attribute_exists(last_heartbeat)")
            .send()
            .await
            .expect("aging the heartbeat");
        // An execution that is not backed off has no `not_before` to move
        let moved = update("SET not_before = not_before - :seconds")
            .condition_expression("attribute_exists(not_before)")
            .send()
            .await;
        if let Err(error) = moved {
            let missing = error
                .as_service_error()
                .is_some_and(|e| e.is_conditional_check_failed_exception());
            assert!(missing, "aging the backoff: {error:?}");
        }
    }

    fn position_before_every_row(&self) -> String {
        // DynamoDB keeps the creation time and the heartbeat as epoch numbers
        "0".to_string()
    }

    async fn corrupt_step_output(
        &self,
        ctx: &RequestContext,
        execution_id: &str,
        step_execution_id: &str,
    ) {
        self.client
            .update_item()
            .table_name(format!("{TABLE_PREFIX}-step-executions"))
            .key("pk", Self::key(ctx, execution_id))
            .key("sk", AttributeValue::S(format!("STEP#{step_execution_id}")))
            .update_expression("SET output_json = :broken")
            .expression_attribute_values(":broken", AttributeValue::S("{oops".to_string()))
            .send()
            .await
            .expect("corrupting the step output");
    }
}

async fn open() -> Harness {
    plexspaces_test_utils::env::setup_aws_local_env();
    let endpoint = plexspaces_test_utils::service_guards::get_dynamodb_endpoint();
    let storage = DynamoDBWorkflowStorage::new(
        "us-east-1".to_string(),
        TABLE_PREFIX.to_string(),
        Some(endpoint.clone()),
    )
    .await
    .expect("DynamoDB workflow storage");
    let config = aws_config::defaults(aws_config::BehaviorVersion::latest())
        .region(aws_config::Region::new("us-east-1"))
        .endpoint_url(endpoint)
        .load()
        .await;
    Harness {
        storage: Arc::new(storage),
        control: Arc::new(DynamoControl {
            client: aws_sdk_dynamodb::Client::new(&config),
        }),
    }
}

macro_rules! ddb_tests {
    ($($scenario:ident),* $(,)?) => {
        $(
            #[tokio::test]
            #[ignore = "requires DynamoDB Local on the endpoint of get_dynamodb_endpoint()"]
            async fn $scenario() {
                let harness = open().await;
                tokio::time::timeout(HANG_GUARD, scenarios::$scenario(harness))
                    .await
                    .expect("the scenario hung");
            }
        )*
    };
}

storage_scenarios!(ddb_tests);
