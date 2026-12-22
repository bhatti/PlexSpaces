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

//! Table, key and condition helpers, and table creation and verification.

use super::*;

impl DynamoDBWorkflowStorage {
    /// Name of the definitions table.
    pub(super) fn definitions_table(&self) -> String {
        format!("{}-definitions", self.table_prefix)
    }

    /// Name of the executions table.
    pub(super) fn executions_table(&self) -> String {
        format!("{}-executions", self.table_prefix)
    }

    /// Name of the step executions table.
    pub(super) fn step_executions_table(&self) -> String {
        format!("{}-step-executions", self.table_prefix)
    }

    /// Name of the signals table.
    pub(super) fn signals_table(&self) -> String {
        format!("{}-signals", self.table_prefix)
    }

    /// Create composite partition key for tenant isolation. The scope check
    /// ([`require_scope`]) refuses an empty tenant or namespace and one with the key
    /// delimiter, which is what keeps `{tenant}#{namespace}#` identifying exactly one scope;
    /// every key is built through it. The same rule applies to the SQL backend.
    pub(super) fn composite_key(
        ctx: &RequestContext,
        entity_id: &str,
    ) -> Result<String, WorkflowError> {
        let (tenant_id, namespace) = require_scope(ctx)?;
        Ok(format!("{tenant_id}#{namespace}#{entity_id}"))
    }

    /// Create tenant_namespace key for GSI.
    pub(super) fn tenant_namespace_key(ctx: &RequestContext) -> Result<String, WorkflowError> {
        let (tenant_id, namespace) = require_scope(ctx)?;
        Ok(format!("{tenant_id}#{namespace}"))
    }

    /// Partition key of a definition: all its versions live in this partition.
    pub(super) fn definition_partition(
        ctx: &RequestContext,
        id: &str,
    ) -> Result<String, WorkflowError> {
        require_scope(ctx)?;
        Self::composite_key(ctx, require_definition_part("id", id)?)
    }

    /// Partition of the `definition_index` for one version of a definition:
    /// `{tenant}#{namespace}#{id}#{version}`. Tenant, namespace, id and version are free of
    /// the key delimiter, so the key identifies exactly one version in exactly one scope and
    /// no other tenant's executions can match it.
    pub(super) fn definition_reference_key(
        ctx: &RequestContext,
        id: &str,
        version: &str,
    ) -> Result<String, WorkflowError> {
        let (tenant_id, namespace) = require_scope(ctx)?;
        let id = require_definition_part("id", id)?;
        let version = require_definition_part("version", version)?;
        Ok(format!("{tenant_id}#{namespace}#{id}#{version}"))
    }

    /// Sort key of one version of a definition.
    pub(super) fn definition_sort_key(version: &str) -> Result<String, WorkflowError> {
        let version = require_definition_part("version", version)?;
        Ok(format!("{DEFINITION_SORT_PREFIX}{version}"))
    }

    /// `(partition key, sort key)` of one version of a definition.
    pub(super) fn definition_key(
        ctx: &RequestContext,
        id: &str,
        version: &str,
    ) -> Result<(String, String), WorkflowError> {
        Ok((
            Self::definition_partition(ctx, id)?,
            Self::definition_sort_key(version)?,
        ))
    }

    /// Whether an `update_item` failed because its condition expression was not met.
    pub(super) fn condition_failed(
        error: &aws_sdk_dynamodb::error::SdkError<UpdateItemError>,
    ) -> bool {
        error
            .as_service_error()
            .is_some_and(UpdateItemError::is_conditional_check_failed_exception)
    }

    /// Whether a `delete_item` failed because its condition expression was not met.
    pub(super) fn delete_condition_failed(
        error: &aws_sdk_dynamodb::error::SdkError<DeleteItemError>,
    ) -> bool {
        error
            .as_service_error()
            .is_some_and(DeleteItemError::is_conditional_check_failed_exception)
    }

    /// Whether a transaction was cancelled because its first item, the existence check of the
    /// parent item, failed its condition.
    pub(super) fn first_check_failed(
        error: &aws_sdk_dynamodb::error::SdkError<TransactWriteItemsError>,
    ) -> bool {
        matches!(
            error.as_service_error(),
            Some(TransactWriteItemsError::TransactionCanceledException(cancelled))
                if cancelled
                    .cancellation_reasons()
                    .first()
                    .and_then(|reason| reason.code())
                    == Some("ConditionalCheckFailed")
        )
    }

    /// Creates `table_name` (keys `pk`/`sk`, on-demand billing) with the given global
    /// secondary indexes if it does not exist yet. An existing table is left as it is, but
    /// must have the indexes with the expected keys and projection, and it is waited for while
    /// another node is still creating it.
    ///
    /// Every index key other than `pk`/`sk` must be listed in `key_attributes` with its type.
    ///
    /// # Errors
    /// `Storage` if the table exists without one of the indexes or with one of another shape:
    /// a table created by an earlier build must be recreated, since queries on a missing index
    /// would fail later and obscurely.
    #[instrument(skip(client, key_attributes, indexes), fields(table_name = %table_name))]
    pub(super) async fn ensure_table_exists(
        client: &DynamoDbClient,
        table_name: &str,
        key_attributes: &[(&str, ScalarAttributeType)],
        indexes: &[IndexSpec],
    ) -> Result<(), WorkflowError> {
        if let Some(existing) = Self::describe_table(client, table_name).await? {
            if tracing::enabled!(tracing::Level::DEBUG) {
                debug!(table_name = %table_name, "DynamoDB table already exists");
            }
            Self::check_indexes(table_name, existing.global_secondary_indexes(), indexes)?;
            return Self::wait_for_table_active(client, table_name).await;
        }
        if tracing::enabled!(tracing::Level::DEBUG) {
            debug!(table_name = %table_name, "Creating DynamoDB table");
        }

        let create = Self::create_table_request(client, table_name, key_attributes, indexes)?;
        match create.send().await {
            Ok(_) => {}
            // Another node created it first; wait for it below
            Err(e)
                if e.as_service_error()
                    .is_some_and(|s| s.is_resource_in_use_exception()) => {}
            Err(e) => {
                return Err(super::super::transient::sdk_error(
                    "Failed to create DynamoDB table",
                    &e,
                ));
            }
        }
        Self::wait_for_table_active(client, table_name).await
    }

    /// The request that creates `table_name` with its indexes.
    pub(super) fn create_table_request(
        client: &DynamoDbClient,
        table_name: &str,
        key_attributes: &[(&str, ScalarAttributeType)],
        indexes: &[IndexSpec],
    ) -> Result<CreateTableFluentBuilder, WorkflowError> {
        let mut create = client
            .create_table()
            .table_name(table_name)
            .billing_mode(BillingMode::PayPerRequest)
            .key_schema(Self::key_schema("pk", KeyType::Hash)?)
            .key_schema(Self::key_schema("sk", KeyType::Range)?)
            .attribute_definitions(Self::attribute("pk", ScalarAttributeType::S)?)
            .attribute_definitions(Self::attribute("sk", ScalarAttributeType::S)?);
        for (name, attribute_type) in key_attributes {
            create = create.attribute_definitions(Self::attribute(name, attribute_type.clone())?);
        }
        for spec in indexes {
            create = create.global_secondary_indexes(Self::global_index(spec)?);
        }
        Ok(create)
    }

    /// The index definition for `spec`.
    pub(super) fn global_index(spec: &IndexSpec) -> Result<GlobalSecondaryIndex, WorkflowError> {
        GlobalSecondaryIndex::builder()
            .index_name(spec.name)
            .key_schema(Self::key_schema(spec.partition_key, KeyType::Hash)?)
            .key_schema(Self::key_schema(spec.sort_key, KeyType::Range)?)
            .projection(
                Projection::builder()
                    .projection_type(spec.projection.clone())
                    .set_non_key_attributes(
                        (!spec.included.is_empty())
                            .then(|| spec.included.iter().map(|name| name.to_string()).collect()),
                    )
                    .build(),
            )
            .build()
            .map_err(|e| WorkflowError::Storage(format!("Failed to build GSI: {}", e)))
    }

    /// Checks that `existing` has every index of `expected` with the same keys and projection.
    pub(super) fn check_indexes(
        table_name: &str,
        existing: &[GlobalSecondaryIndexDescription],
        expected: &[IndexSpec],
    ) -> Result<(), WorkflowError> {
        for spec in expected {
            let Some(index) = existing
                .iter()
                .find(|index| index.index_name() == Some(spec.name))
            else {
                return Err(WorkflowError::Storage(format!(
                    "Table {} has no index {}; recreate tables created by an earlier version",
                    table_name, spec.name
                )));
            };
            let keys: Vec<(&str, &KeyType)> = index
                .key_schema()
                .iter()
                .map(|key| (key.attribute_name(), key.key_type()))
                .collect();
            let projection = index.projection().and_then(|p| p.projection_type());
            let mut included: Vec<&str> = index
                .projection()
                .map(|p| p.non_key_attributes().iter().map(String::as_str).collect())
                .unwrap_or_default();
            included.sort_unstable();
            if keys
                != [
                    (spec.partition_key, &KeyType::Hash),
                    (spec.sort_key, &KeyType::Range),
                ]
                || projection != Some(&spec.projection)
                || included != spec.included
            {
                return Err(WorkflowError::Storage(format!(
                    "Table {} has index {} with other keys or projection than expected; \
                     recreate tables created by an earlier version",
                    table_name, spec.name
                )));
            }
        }
        Ok(())
    }

    /// The description of `table_name`, or `None` if it does not exist; any failure other than
    /// "not found" is an error.
    pub(super) async fn describe_table(
        client: &DynamoDbClient,
        table_name: &str,
    ) -> Result<Option<TableDescription>, WorkflowError> {
        let e = match client.describe_table().table_name(table_name).send().await {
            Ok(described) => return Ok(described.table().cloned()),
            Err(e) => e,
        };
        if e.as_service_error()
            .is_some_and(|s| s.is_resource_not_found_exception())
        {
            return Ok(None);
        }
        let error_code = e.code().unwrap_or("unknown").to_string();
        let error_message = e.message().map_or_else(|| e.to_string(), str::to_string);
        error!(
            error = %e,
            error_code = %error_code,
            error_message = %error_message,
            "DynamoDB describe_table failed"
        );
        Err(super::super::transient::sdk_classified(
            format!(
                "Failed to check table existence: {} (code: {})",
                error_message, error_code
            ),
            &e,
        ))
    }

    /// A key schema element for `attribute_name`.
    pub(super) fn key_schema(
        attribute_name: &str,
        key_type: KeyType,
    ) -> Result<KeySchemaElement, WorkflowError> {
        KeySchemaElement::builder()
            .attribute_name(attribute_name)
            .key_type(key_type)
            .build()
            .map_err(|e| WorkflowError::Storage(format!("Failed to build key schema: {}", e)))
    }

    /// An attribute definition for a key attribute.
    pub(super) fn attribute(
        attribute_name: &str,
        attribute_type: ScalarAttributeType,
    ) -> Result<AttributeDefinition, WorkflowError> {
        AttributeDefinition::builder()
            .attribute_name(attribute_name)
            .attribute_type(attribute_type)
            .build()
            .map_err(|e| {
                WorkflowError::Storage(format!("Failed to build attribute definition: {}", e))
            })
    }

    /// Ensure the definitions table exists with its scope index.
    pub(super) async fn ensure_definitions_table_exists(
        client: &DynamoDbClient,
        table_name: &str,
    ) -> Result<(), WorkflowError> {
        Self::ensure_table_exists(
            client,
            table_name,
            &[
                ("tenant_namespace", ScalarAttributeType::S),
                ("definition_order", ScalarAttributeType::S),
            ],
            &[SCOPE_INDEX_SPEC],
        )
        .await
    }

    /// Ensure the executions table exists with its status, node, recovery and definition
    /// indexes.
    pub(super) async fn ensure_executions_table_exists(
        client: &DynamoDbClient,
        table_name: &str,
    ) -> Result<(), WorkflowError> {
        Self::ensure_table_exists(
            client,
            table_name,
            &[
                ("status_scope", ScalarAttributeType::S),
                ("node_owner", ScalarAttributeType::S),
                ("created_key", ScalarAttributeType::S),
                ("recovery_shard", ScalarAttributeType::S),
                ("last_heartbeat", ScalarAttributeType::N),
                ("definition_ref", ScalarAttributeType::S),
            ],
            &[
                STATUS_INDEX_SPEC,
                NODE_INDEX_SPEC,
                RECOVERY_INDEX_SPEC,
                DEFINITION_INDEX_SPEC,
            ],
        )
        .await
    }

    /// Ensure the step executions table exists.
    pub(super) async fn ensure_step_executions_table_exists(
        client: &DynamoDbClient,
        table_name: &str,
    ) -> Result<(), WorkflowError> {
        Self::ensure_table_exists(client, table_name, &[], &[]).await
    }

    /// Ensure the signals table exists.
    pub(super) async fn ensure_signals_table_exists(
        client: &DynamoDbClient,
        table_name: &str,
    ) -> Result<(), WorkflowError> {
        Self::ensure_table_exists(client, table_name, &[], &[]).await
    }

    /// Waits until `table_name` is ACTIVE (it may still be CREATING, started by this node or
    /// another one).
    pub(super) async fn wait_for_table_active(
        client: &DynamoDbClient,
        table_name: &str,
    ) -> Result<(), WorkflowError> {
        client
            .wait_until_table_exists()
            .table_name(table_name)
            .wait(TABLE_ACTIVE_TIMEOUT)
            .await
            .map(|_| ())
            .map_err(|e| {
                WorkflowError::Storage(format!("Table {} did not become active: {}", table_name, e))
            })
    }
}
