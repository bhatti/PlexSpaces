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

//! DynamoDB table creation for the blob metadata repository.
//!
//! Creates the `pk`/`sk` table with the `name_index` GSI (`tenant_namespace` hash, `name` range)
//! when it does not exist yet, and waits for it to become active.

use crate::{BlobError, BlobResult};
use aws_sdk_dynamodb::{
    error::ProvideErrorMetadata,
    types::{
        AttributeDefinition, BillingMode, GlobalSecondaryIndex, KeySchemaElement, KeyType,
        Projection, ProjectionType, ScalarAttributeType, TableStatus,
    },
    Client as DynamoDbClient,
};
use std::time::Duration;
use tracing::{debug, error, instrument};

/// GSI listing a scope's blobs ordered by name.
pub(super) const NAME_INDEX: &str = "name_index";

fn build_error<E: std::fmt::Display>(what: &'static str) -> impl FnOnce(E) -> BlobError {
    move |e| BlobError::StorageError(format!("Failed to build {what}: {e}"))
}

fn attribute(name: &str) -> BlobResult<AttributeDefinition> {
    AttributeDefinition::builder()
        .attribute_name(name)
        .attribute_type(ScalarAttributeType::S)
        .build()
        .map_err(build_error("attribute definition"))
}

fn key(name: &str, key_type: KeyType) -> BlobResult<KeySchemaElement> {
    KeySchemaElement::builder()
        .attribute_name(name)
        .key_type(key_type)
        .build()
        .map_err(build_error("key schema"))
}

fn name_index() -> BlobResult<GlobalSecondaryIndex> {
    GlobalSecondaryIndex::builder()
        .index_name(NAME_INDEX)
        .key_schema(key("tenant_namespace", KeyType::Hash)?)
        .key_schema(key("name", KeyType::Range)?)
        .projection(
            Projection::builder()
                .projection_type(ProjectionType::All)
                .build(),
        )
        .build()
        .map_err(build_error("GSI"))
}

/// Ensure the table exists with its GSI.
#[instrument(skip(client), fields(table_name = %table_name))]
pub(super) async fn ensure_table_exists(
    client: &DynamoDbClient,
    table_name: &str,
) -> BlobResult<()> {
    match client.describe_table().table_name(table_name).send().await {
        Ok(_) => {
            debug!(table_name = %table_name, "DynamoDB table already exists");
            return Ok(());
        }
        Err(e) => {
            let code = e.code().unwrap_or("unknown");
            if code != "ResourceNotFoundException" && !e.to_string().contains("ResourceNotFound") {
                error!(error = %e, error_code = %code, "DynamoDB describe_table failed");
                return Err(BlobError::StorageError(format!(
                    "Failed to check table existence: {} (code: {code})",
                    e.message().unwrap_or("no message")
                )));
            }
        }
    }

    debug!(table_name = %table_name, "Creating DynamoDB blob_metadata table");
    let created = client
        .create_table()
        .table_name(table_name)
        .billing_mode(BillingMode::PayPerRequest)
        .key_schema(key("pk", KeyType::Hash)?)
        .key_schema(key("sk", KeyType::Range)?)
        .attribute_definitions(attribute("pk")?)
        .attribute_definitions(attribute("sk")?)
        .attribute_definitions(attribute("tenant_namespace")?)
        .attribute_definitions(attribute("name")?)
        .global_secondary_indexes(name_index()?)
        .send()
        .await;

    match created {
        Ok(_) => wait_for_table_active(client, table_name).await,
        Err(e) if e.to_string().contains("ResourceInUseException") => {
            debug!(table_name = %table_name, "Table created concurrently, waiting for active");
            wait_for_table_active(client, table_name).await
        }
        Err(e) => Err(BlobError::StorageError(format!(
            "Failed to create DynamoDB table: {e}"
        ))),
    }
}

/// Wait for the table to become active.
async fn wait_for_table_active(client: &DynamoDbClient, table_name: &str) -> BlobResult<()> {
    const MAX_ATTEMPTS: u32 = 30;
    for _ in 0..MAX_ATTEMPTS {
        let described = client
            .describe_table()
            .table_name(table_name)
            .send()
            .await
            .map_err(|e| BlobError::StorageError(format!("Failed to describe table: {e}")))?;
        match described.table().and_then(|t| t.table_status()) {
            Some(TableStatus::Active) => return Ok(()),
            Some(TableStatus::Creating) => tokio::time::sleep(Duration::from_secs(1)).await,
            Some(status) => {
                return Err(BlobError::StorageError(format!(
                    "Table in unexpected status: {status:?}"
                )))
            }
            None => {
                return Err(BlobError::StorageError(
                    "Table status not available".to_string(),
                ))
            }
        }
    }
    Err(BlobError::StorageError(format!(
        "Table creation timeout after {MAX_ATTEMPTS} attempts"
    )))
}
