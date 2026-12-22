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

//! Table names and idempotent table creation.
//!
//! ## Why
//! The backend creates its own tables so a fresh AWS account or DynamoDB Local works
//! without provisioning. Creation tolerates concurrent nodes racing to create a table.

use super::items::sdk_err;
use aws_sdk_dynamodb::client::Waiters;
use aws_sdk_dynamodb::types::{
    AttributeDefinition, BillingMode, GlobalSecondaryIndex, KeySchemaElement, KeyType, Projection,
    ProjectionType, ScalarAttributeType,
};
use aws_sdk_dynamodb::Client;
use plexspaces_service_traits::{JournalError, JournalResult};
use std::time::Duration;

/// Name of the reminders GSI used to find due reminders.
pub(super) const DUE_INDEX: &str = "due_index";

/// Name of the GSI on every table that lists a scope's rows (namespace purge).
pub(super) const SCOPE_INDEX: &str = "scope_index";

/// Longest we wait for a new table to become ACTIVE.
const TABLE_ACTIVE_TIMEOUT: Duration = Duration::from_secs(120);

/// Fully qualified names of the four tables.
#[derive(Clone)]
pub(super) struct Tables {
    pub(super) entries: String,
    pub(super) checkpoints: String,
    pub(super) events: String,
    pub(super) reminders: String,
}

impl Tables {
    pub(super) fn new(prefix: &str) -> Self {
        Self {
            entries: format!("{prefix}-entries"),
            checkpoints: format!("{prefix}-checkpoints"),
            events: format!("{prefix}-events"),
            reminders: format!("{prefix}-reminders"),
        }
    }

    /// All four table names.
    pub(super) fn all(&self) -> [&str; 4] {
        [
            &self.entries,
            &self.checkpoints,
            &self.events,
            &self.reminders,
        ]
    }

    /// Create any missing table (each with the scope GSI); the reminders table also gets the
    /// due-time GSI.
    pub(super) async fn ensure_all(&self, client: &Client) -> JournalResult<()> {
        for name in [&self.entries, &self.checkpoints, &self.events] {
            ensure_table(client, name, false).await?;
        }
        ensure_table(client, &self.reminders, true).await
    }
}

fn build_err(what: &str) -> impl FnOnce(aws_sdk_dynamodb::error::BuildError) -> JournalError + '_ {
    move |e| JournalError::Storage(format!("Failed to build {what}: {e}"))
}

fn key_element(name: &str, key_type: KeyType) -> JournalResult<KeySchemaElement> {
    KeySchemaElement::builder()
        .attribute_name(name)
        .key_type(key_type)
        .build()
        .map_err(build_err("key schema"))
}

fn attribute(name: &str, kind: ScalarAttributeType) -> JournalResult<AttributeDefinition> {
    AttributeDefinition::builder()
        .attribute_name(name)
        .attribute_type(kind)
        .build()
        .map_err(build_err("attribute definition"))
}

/// The due-time GSI: active scheduled reminders, per bucket, ordered by fire time. Reminders
/// without a `due_bucket` attribute are not indexed.
fn due_index() -> JournalResult<GlobalSecondaryIndex> {
    GlobalSecondaryIndex::builder()
        .index_name(DUE_INDEX)
        .key_schema(key_element("due_bucket", KeyType::Hash)?)
        .key_schema(key_element("next_fire_ms", KeyType::Range)?)
        .projection(
            Projection::builder()
                .projection_type(ProjectionType::All)
                .build(),
        )
        .build()
        .map_err(build_err("GSI"))
}

/// The scope GSI: every row by `scope_shard`, keys only, so a namespace purge queries the
/// shards instead of scanning the table. Hash-only; the table keys are projected implicitly.
fn scope_index() -> JournalResult<GlobalSecondaryIndex> {
    GlobalSecondaryIndex::builder()
        .index_name(SCOPE_INDEX)
        .key_schema(key_element("scope_shard", KeyType::Hash)?)
        .projection(
            Projection::builder()
                .projection_type(ProjectionType::KeysOnly)
                .build(),
        )
        .build()
        .map_err(build_err("GSI"))
}

async fn table_exists(client: &Client, name: &str) -> JournalResult<bool> {
    match client.describe_table().table_name(name).send().await {
        Ok(_) => Ok(true),
        Err(e)
            if e.as_service_error()
                .is_some_and(|s| s.is_resource_not_found_exception()) =>
        {
            Ok(false)
        }
        Err(e) => Err(sdk_err("describe_table")(e)),
    }
}

/// Create `name` unless it exists, then wait for it to be ACTIVE.
async fn ensure_table(client: &Client, name: &str, with_due_index: bool) -> JournalResult<()> {
    if table_exists(client, name).await? {
        return Ok(());
    }
    tracing::debug!(table_name = %name, with_due_index, "Creating DynamoDB table");

    let mut create = client
        .create_table()
        .table_name(name)
        .billing_mode(BillingMode::PayPerRequest)
        .key_schema(key_element("pk", KeyType::Hash)?)
        .key_schema(key_element("sk", KeyType::Range)?)
        .attribute_definitions(attribute("pk", ScalarAttributeType::S)?)
        .attribute_definitions(attribute("sk", ScalarAttributeType::S)?)
        .attribute_definitions(attribute("scope_shard", ScalarAttributeType::S)?)
        .global_secondary_indexes(scope_index()?);
    if with_due_index {
        create = create
            .attribute_definitions(attribute("due_bucket", ScalarAttributeType::N)?)
            .attribute_definitions(attribute("next_fire_ms", ScalarAttributeType::N)?)
            .global_secondary_indexes(due_index()?);
    }

    match create.send().await {
        Ok(_) => {}
        // Another node created it first; fall through and wait for it.
        Err(e)
            if e.as_service_error()
                .is_some_and(|s| s.is_resource_in_use_exception()) => {}
        Err(e) => return Err(sdk_err("create_table")(e)),
    }
    wait_until_active(client, name).await
}

async fn wait_until_active(client: &Client, name: &str) -> JournalResult<()> {
    client
        .wait_until_table_exists()
        .table_name(name)
        .wait(TABLE_ACTIVE_TIMEOUT)
        .await
        .map(|_| ())
        .map_err(|e| JournalError::Storage(format!("Table {name} did not become active: {e}")))
}
