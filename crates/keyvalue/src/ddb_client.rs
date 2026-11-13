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

//! AWS client and table setup shared by the DynamoDB key-value store and lock manager.
//!
//! Both backends use the same table shape (string `pk` hash key, string `sk` range key, on-demand
//! billing, a `ttl` attribute for DynamoDB's expiry sweep), so the connection and provisioning
//! code lives here once instead of being copied per backend. Functions report failures as plain
//! messages; each backend wraps them in its own error type.

use aws_sdk_dynamodb::{
    error::{DisplayErrorContext, ProvideErrorMetadata, SdkError},
    operation::create_table::CreateTableError,
    types::{
        AttributeDefinition, BillingMode, KeySchemaElement, KeyType, ScalarAttributeType,
        TableStatus, TimeToLiveSpecification,
    },
    Client,
};
use std::time::Duration;

/// Name of the attribute DynamoDB's TTL sweep watches (epoch seconds).
pub(crate) const TTL_ATTRIBUTE: &str = "ttl";

/// Maximum number of 200ms polls while waiting for a new table to become active.
const MAX_TABLE_POLLS: u32 = 150;

/// Builds a client for `region`, optionally against a custom endpoint (DynamoDB Local).
///
/// Credentials come from the standard AWS provider chain.
pub(crate) async fn connect(region: &str, endpoint_url: Option<String>) -> Client {
    let mut loader = aws_config::defaults(aws_config::BehaviorVersion::latest())
        .region(aws_config::Region::new(region.to_string()));
    if let Some(endpoint) = endpoint_url {
        loader = loader.endpoint_url(endpoint);
    }
    Client::new(&loader.load().await)
}

/// Whether a DynamoDB error is a failed condition expression (the write lost a race or its
/// precondition did not hold).
pub(crate) fn condition_failed<E: ProvideErrorMetadata>(error: &SdkError<E>) -> bool {
    error.code() == Some("ConditionalCheckFailedException")
}

/// Creates `table_name` if missing and enables the [`TTL_ATTRIBUTE`] sweep. Idempotent.
pub(crate) async fn prepare_table(client: &Client, table_name: &str) -> Result<(), String> {
    ensure_table(client, table_name).await?;
    enable_ttl(client, table_name).await
}

async fn ensure_table(client: &Client, table_name: &str) -> Result<(), String> {
    match client.describe_table().table_name(table_name).send().await {
        Ok(_) => return Ok(()),
        Err(e) if e.code() == Some("ResourceNotFoundException") => {}
        Err(e) => return Err(format!("check table: {}", DisplayErrorContext(e))),
    }
    match create_table(client, table_name).await {
        Ok(()) => {}
        // Another node created it between our check and create.
        Err(e) if e.code() == Some("ResourceInUseException") => {}
        Err(e) => return Err(format!("create table: {}", DisplayErrorContext(e))),
    }
    wait_for_table_active(client, table_name).await
}

async fn create_table(
    client: &Client,
    table_name: &str,
) -> Result<(), SdkError<CreateTableError>> {
    let key = |name: &str, key_type: KeyType| {
        KeySchemaElement::builder()
            .attribute_name(name)
            .key_type(key_type)
            .build()
            .expect("key schema has name and type")
    };
    let attribute = |name: &str| {
        AttributeDefinition::builder()
            .attribute_name(name)
            .attribute_type(ScalarAttributeType::S)
            .build()
            .expect("attribute definition has name and type")
    };
    client
        .create_table()
        .table_name(table_name)
        .billing_mode(BillingMode::PayPerRequest)
        .key_schema(key("pk", KeyType::Hash))
        .key_schema(key("sk", KeyType::Range))
        .attribute_definitions(attribute("pk"))
        .attribute_definitions(attribute("sk"))
        .send()
        .await
        .map(|_| ())
}

async fn wait_for_table_active(client: &Client, table_name: &str) -> Result<(), String> {
    for _ in 0..MAX_TABLE_POLLS {
        let output = client
            .describe_table()
            .table_name(table_name)
            .send()
            .await
            .map_err(|e| format!("describe table: {}", DisplayErrorContext(e)))?;
        match output.table().and_then(|t| t.table_status()) {
            Some(TableStatus::Active) => return Ok(()),
            Some(TableStatus::Creating) => tokio::time::sleep(Duration::from_millis(200)).await,
            other => return Err(format!("table in unexpected status: {other:?}")),
        }
    }
    Err(format!("table {table_name} did not become active in time"))
}

async fn enable_ttl(client: &Client, table_name: &str) -> Result<(), String> {
    let spec = TimeToLiveSpecification::builder()
        .enabled(true)
        .attribute_name(TTL_ATTRIBUTE)
        .build()
        .map_err(|e| format!("build ttl specification: {e}"))?;
    match client
        .update_time_to_live()
        .table_name(table_name)
        .time_to_live_specification(spec)
        .send()
        .await
    {
        Ok(_) => Ok(()),
        // Re-enabling on an existing table is not an error.
        Err(e) if e.to_string().contains("TimeToLive is already enabled") => Ok(()),
        Err(e) => Err(format!("enable ttl: {}", DisplayErrorContext(e))),
    }
}
